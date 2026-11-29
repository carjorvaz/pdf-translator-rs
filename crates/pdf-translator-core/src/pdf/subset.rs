//! Pure-Rust TrueType (`glyf`/`loca`) font subsetter for compact PDF embedding.
//!
//! Computes the transitive closure of retained glyph IDs (always preserving
//! `.notdef` at GID 0 and all recursive composite glyph components), compacts
//! glyph indices monotonically into `0..M`, rewrites `glyf`, `loca` (format 1),
//! `hmtx`, `hhea`, `maxp`, `head`, `post` (format 3.0), and `cmap` (format 4/12),
//! and preserves hinting tables (`cvt `, `fpgm`, `prep`, `gasp`) verbatim so
//! FreeType/MuPDF/Poppler render pixel-identical outlines.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::{self, Write as _};
use std::num::NonZeroU16;

use sha2::{Digest, Sha256};
use skrifa::{
    MetadataProvider,
    prelude::FontRef,
    raw::{TableProvider, types::Tag},
};
use tracing::info_span;

use crate::error::{Error, Result};

const MAX_FONT_BYTES: usize = 32 * 1024 * 1024;
const MAX_TABLE_COUNT: usize = 128;
const MAX_COMPOSITE_DEPTH: usize = 32;
const MAX_COMPOSITE_COMPONENTS: usize = 512;

const FS_TYPE_NO_SUBSETTING: u16 = 0x0100;

const HEAD_LEN: usize = 54;
const HEAD_MAGIC: u32 = 0x5F0F_3CF5;
const HEAD_CHECKSUM_MAGIC: u32 = 0xB1B0_AFBA;
const HHEA_LEN: usize = 36;
const MAXP_V1_LEN: usize = 32;
const POST_HEADER_LEN: usize = 32;
const GLYF_HEADER_LEN: usize = 10;

const COMPOSITE_ARG_1_AND_2_ARE_WORDS: u16 = 0x0001;
const COMPOSITE_WE_HAVE_A_SCALE: u16 = 0x0008;
const COMPOSITE_MORE_COMPONENTS: u16 = 0x0020;
const COMPOSITE_WE_HAVE_AN_X_AND_Y_SCALE: u16 = 0x0040;
const COMPOSITE_WE_HAVE_A_TWO_BY_TWO: u16 = 0x0080;

/// Six uppercase ASCII letters identifying a PDF font subset per ISO 32000-1 §9.6.4.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct SubsetTag([u8; 6]);

impl SubsetTag {
    /// Deterministically derive a 6-uppercase-letter tag from SHA-256 of
    /// `(font_family, sorted_used_gids)`.
    #[must_use]
    pub fn derive(font_family: &str, used_gids: &BTreeSet<u16>) -> Self {
        let mut hasher = Sha256::new();
        hasher.update(b"pdf-translator-subset-tag-v1");
        hasher.update(
            u64::try_from(font_family.len())
                .unwrap_or(u64::MAX)
                .to_be_bytes(),
        );
        hasher.update(font_family.as_bytes());
        hasher.update(
            u64::try_from(used_gids.len())
                .unwrap_or(u64::MAX)
                .to_be_bytes(),
        );
        for &gid in used_gids {
            hasher.update(gid.to_be_bytes());
        }
        let digest = hasher.finalize();
        let mut bytes = [b'A'; 6];
        for (index, slot) in bytes.iter_mut().enumerate() {
            let word = u16::from_be_bytes([digest[index * 2], digest[index * 2 + 1]]);
            let letter_offset = u8::try_from(word % 26).unwrap_or(0);
            *slot = b'A' + letter_offset;
        }
        Self(bytes)
    }

    #[must_use]
    pub const fn as_bytes(&self) -> &[u8; 6] {
        &self.0
    }

    /// Format `ABCDEF+<postscript_name>` for PDF `BaseFont` and `FontName` entries.
    #[must_use]
    pub fn prefixed_font_name(&self, postscript_name: &str) -> String {
        let mut out = String::with_capacity(7 + postscript_name.len());
        for byte in self.0 {
            out.push(char::from(byte));
        }
        out.push('+');
        out.push_str(postscript_name);
        out
    }
}

impl fmt::Display for SubsetTag {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        for byte in self.0 {
            f.write_char(char::from(byte))?;
        }
        Ok(())
    }
}

/// Strip a valid ISO 32000-1 §9.6.4 6-uppercase-letter `+` subset prefix if present.
#[must_use]
pub fn strip_subset_prefix(name: &[u8]) -> &[u8] {
    if name.len() > 7 && name[6] == b'+' && name[..6].iter().all(u8::is_ascii_uppercase) {
        &name[7..]
    } else {
        name
    }
}

/// Self-validated subsetted TrueType SFNT program plus its monotonic GID map.
#[derive(Debug, Clone)]
pub struct SubsetFont {
    bytes: Vec<u8>,
    orig_num_glyphs: u16,
    new_num_glyphs: u16,
    old_to_new: BTreeMap<u16, u16>,
    new_to_old: Vec<u16>,
}

impl SubsetFont {
    #[must_use]
    pub fn bytes(&self) -> &[u8] {
        &self.bytes
    }

    #[must_use]
    pub fn into_bytes(self) -> Vec<u8> {
        self.bytes
    }

    #[must_use]
    pub const fn orig_num_glyphs(&self) -> u16 {
        self.orig_num_glyphs
    }

    #[must_use]
    pub const fn new_num_glyphs(&self) -> u16 {
        self.new_num_glyphs
    }

    #[must_use]
    pub fn remap_gid(&self, old_gid: u16) -> Option<u16> {
        self.old_to_new.get(&old_gid).copied()
    }

    #[must_use]
    pub const fn old_to_new(&self) -> &BTreeMap<u16, u16> {
        &self.old_to_new
    }

    #[must_use]
    pub fn new_to_old(&self) -> &[u16] {
        &self.new_to_old
    }
}

/// Outcome of attempting to subset a TrueType font according to its `OS/2 fsType`.
#[derive(Debug, Clone)]
pub enum SubsetOutcome {
    Subsetted(SubsetFont),
    FullEmbeddingRequired,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LocaFormat {
    Short,
    Long,
}

fn read_u16_be(bytes: &[u8], offset: usize, context: &str) -> Result<u16> {
    let end = offset
        .checked_add(2)
        .ok_or_else(|| Error::PdfOverlay(format!("offset overflow reading {context}")))?;
    match bytes.get(offset..end) {
        Some(&[b0, b1]) => Ok(u16::from_be_bytes([b0, b1])),
        _ => Err(Error::PdfOverlay(format!(
            "truncated TrueType table while reading {context}"
        ))),
    }
}

fn read_i16_be(bytes: &[u8], offset: usize, context: &str) -> Result<i16> {
    read_u16_be(bytes, offset, context).map(|bits| i16::from_be_bytes(bits.to_be_bytes()))
}

fn read_u32_be(bytes: &[u8], offset: usize, context: &str) -> Result<u32> {
    let end = offset
        .checked_add(4)
        .ok_or_else(|| Error::PdfOverlay(format!("offset overflow reading {context}")))?;
    match bytes.get(offset..end) {
        Some(&[b0, b1, b2, b3]) => Ok(u32::from_be_bytes([b0, b1, b2, b3])),
        _ => Err(Error::PdfOverlay(format!(
            "truncated TrueType table while reading {context}"
        ))),
    }
}

fn required_table<'a>(face: &FontRef<'a>, tag: [u8; 4]) -> Result<&'a [u8]> {
    face.table_data(Tag::new(&tag))
        .map(|data| data.as_bytes())
        .ok_or_else(|| {
            Error::PdfOverlay(format!(
                "TrueType subsetter missing required table {}",
                String::from_utf8_lossy(&tag)
            ))
        })
}

fn loca_offset(loca: &[u8], format: LocaFormat, index: usize) -> Result<usize> {
    match format {
        LocaFormat::Short => {
            let byte_pos = index
                .checked_mul(2)
                .ok_or_else(|| Error::PdfOverlay("loca short offset overflow".to_string()))?;
            let raw = read_u16_be(loca, byte_pos, "loca short entry")?;
            usize::from(raw)
                .checked_mul(2)
                .ok_or_else(|| Error::PdfOverlay("loca short byte offset overflow".to_string()))
        }
        LocaFormat::Long => {
            let byte_pos = index
                .checked_mul(4)
                .ok_or_else(|| Error::PdfOverlay("loca long offset overflow".to_string()))?;
            let raw = read_u32_be(loca, byte_pos, "loca long entry")?;
            usize::try_from(raw)
                .map_err(|_| Error::PdfOverlay("loca long offset exceeds usize".to_string()))
        }
    }
}

fn glyph_slice<'a>(glyf: &'a [u8], loca: &[u8], format: LocaFormat, gid: u16) -> Result<&'a [u8]> {
    let start = loca_offset(loca, format, usize::from(gid))?;
    let end = loca_offset(loca, format, usize::from(gid) + 1)?;
    if start > end || end > glyf.len() {
        return Err(Error::PdfOverlay(format!(
            "invalid loca range {start}..{end} for gid {gid} (glyf len {})",
            glyf.len()
        )));
    }
    glyf.get(start..end)
        .ok_or_else(|| Error::PdfOverlay(format!("glyf slice {start}..{end} out of bounds")))
}

fn parse_composite_components(glyph: &[u8], num_glyphs: u16) -> Result<Vec<(usize, u16)>> {
    if glyph.is_empty() {
        return Ok(Vec::new());
    }
    if glyph.len() < GLYF_HEADER_LEN {
        return Err(Error::PdfOverlay(
            "non-empty glyf record is shorter than 10-byte header".to_string(),
        ));
    }
    let contours = read_i16_be(glyph, 0, "glyf numberOfContours")?;
    if contours >= 0 {
        return Ok(Vec::new());
    }

    let mut pos = GLYF_HEADER_LEN;
    let mut components = Vec::new();
    for _ in 0..MAX_COMPOSITE_COMPONENTS {
        let flags = read_u16_be(glyph, pos, "composite glyph flags")?;
        let gid_offset = pos
            .checked_add(2)
            .ok_or_else(|| Error::PdfOverlay("composite glyph offset overflow".to_string()))?;
        let component_gid = read_u16_be(glyph, gid_offset, "composite component gid")?;
        if component_gid >= num_glyphs {
            return Err(Error::PdfOverlay(format!(
                "composite glyph references out-of-range gid {component_gid} (numGlyphs={num_glyphs})"
            )));
        }
        components.push((gid_offset, component_gid));
        pos = pos
            .checked_add(4)
            .ok_or_else(|| Error::PdfOverlay("composite glyph offset overflow".to_string()))?;

        let arg_bytes = if flags & COMPOSITE_ARG_1_AND_2_ARE_WORDS != 0 {
            4_usize
        } else {
            2_usize
        };
        pos = pos
            .checked_add(arg_bytes)
            .ok_or_else(|| Error::PdfOverlay("composite glyph offset overflow".to_string()))?;

        let scale_bits = flags
            & (COMPOSITE_WE_HAVE_A_SCALE
                | COMPOSITE_WE_HAVE_AN_X_AND_Y_SCALE
                | COMPOSITE_WE_HAVE_A_TWO_BY_TWO);
        let transform_bytes = match scale_bits {
            0 => 0_usize,
            COMPOSITE_WE_HAVE_A_SCALE => 2,
            COMPOSITE_WE_HAVE_AN_X_AND_Y_SCALE => 4,
            COMPOSITE_WE_HAVE_A_TWO_BY_TWO => 8,
            _ => {
                return Err(Error::PdfOverlay(format!(
                    "composite glyph has conflicting transform flags 0x{scale_bits:04X}"
                )));
            }
        };
        pos = pos
            .checked_add(transform_bytes)
            .ok_or_else(|| Error::PdfOverlay("composite glyph offset overflow".to_string()))?;
        if pos > glyph.len() {
            return Err(Error::PdfOverlay(
                "composite glyph component extends past glyf record".to_string(),
            ));
        }
        if flags & COMPOSITE_MORE_COMPONENTS == 0 {
            return Ok(components);
        }
    }

    Err(Error::PdfOverlay(format!(
        "composite glyph exceeds maximum component count ({MAX_COMPOSITE_COMPONENTS})"
    )))
}

struct CompositeClosureContext<'a> {
    glyf: &'a [u8],
    loca: &'a [u8],
    loca_format: LocaFormat,
    num_glyphs: u16,
    active_stack: BTreeSet<u16>,
    fully_expanded: BTreeSet<u16>,
    retained: BTreeSet<u16>,
}

impl CompositeClosureContext<'_> {
    fn visit(&mut self, gid: u16, depth: usize) -> Result<()> {
        if self.active_stack.contains(&gid) {
            return Err(Error::PdfOverlay(format!(
                "cyclic composite glyph reference involving gid {gid}"
            )));
        }
        if self.fully_expanded.contains(&gid) {
            return Ok(());
        }
        if depth > MAX_COMPOSITE_DEPTH {
            return Err(Error::PdfOverlay(format!(
                "composite glyph nesting exceeds maximum depth ({MAX_COMPOSITE_DEPTH})"
            )));
        }
        self.retained.insert(gid);
        let glyph = glyph_slice(self.glyf, self.loca, self.loca_format, gid)?;
        let components = parse_composite_components(glyph, self.num_glyphs)?;
        if !components.is_empty() {
            self.active_stack.insert(gid);
            for (_, component_gid) in components {
                self.visit(component_gid, depth + 1)?;
            }
            self.active_stack.remove(&gid);
        }
        self.fully_expanded.insert(gid);
        Ok(())
    }
}

fn compute_retained_gids(
    glyf: &[u8],
    loca: &[u8],
    loca_format: LocaFormat,
    num_glyphs: u16,
    used_gids: &BTreeSet<u16>,
) -> Result<BTreeSet<u16>> {
    for &gid in used_gids {
        if gid >= num_glyphs {
            return Err(Error::PdfOverlay(format!(
                "requested subset gid {gid} exceeds font numGlyphs ({num_glyphs})"
            )));
        }
    }
    let mut ctx = CompositeClosureContext {
        glyf,
        loca,
        loca_format,
        num_glyphs,
        active_stack: BTreeSet::new(),
        fully_expanded: BTreeSet::new(),
        retained: BTreeSet::new(),
    };
    ctx.visit(0, 0)?;
    for &gid in used_gids {
        ctx.visit(gid, 0)?;
    }
    Ok(ctx.retained)
}

fn build_glyf_and_loca(
    glyf: &[u8],
    loca: &[u8],
    loca_format: LocaFormat,
    orig_num_glyphs: u16,
    new_to_old: &[u16],
    old_to_new: &BTreeMap<u16, u16>,
) -> Result<(Vec<u8>, Vec<u8>)> {
    let mut glyf_out = Vec::new();
    let mut loca_out = Vec::with_capacity((new_to_old.len() + 1) * 4);

    for &old_gid in new_to_old {
        let offset = u32::try_from(glyf_out.len())
            .map_err(|_| Error::PdfOverlay("subset glyf table exceeds 4 GiB".to_string()))?;
        loca_out.extend_from_slice(&offset.to_be_bytes());

        let glyph = glyph_slice(glyf, loca, loca_format, old_gid)?;
        if glyph.is_empty() {
            continue;
        }
        let components = parse_composite_components(glyph, orig_num_glyphs)?;
        if components.is_empty() {
            glyf_out.extend_from_slice(glyph);
        } else {
            let mut rewritten = glyph.to_vec();
            for (gid_offset, component_gid) in components {
                let new_component_gid =
                    old_to_new.get(&component_gid).copied().ok_or_else(|| {
                        Error::PdfOverlay(format!(
                            "missing remapped composite component gid {component_gid}"
                        ))
                    })?;
                let end = gid_offset + 2;
                let slot = rewritten.get_mut(gid_offset..end).ok_or_else(|| {
                    Error::PdfOverlay("composite gid patch offset out of bounds".to_string())
                })?;
                slot.copy_from_slice(&new_component_gid.to_be_bytes());
            }
            glyf_out.extend_from_slice(&rewritten);
        }
        while glyf_out.len() % 4 != 0 {
            glyf_out.push(0);
        }
    }

    let final_offset = u32::try_from(glyf_out.len())
        .map_err(|_| Error::PdfOverlay("subset glyf table exceeds 4 GiB".to_string()))?;
    loca_out.extend_from_slice(&final_offset.to_be_bytes());

    // Keep glyf non-empty even when every retained glyph is empty (e.g. .notdef + space)
    // so strict SFNT parsers do not reject a 0-length glyf table.
    if glyf_out.is_empty() {
        glyf_out.extend_from_slice(&[0_u8; 4]);
    }

    Ok((glyf_out, loca_out))
}

fn build_hmtx_and_hhea(
    orig_hhea: &[u8],
    orig_hmtx: &[u8],
    orig_num_glyphs: u16,
    new_to_old: &[u16],
) -> Result<(Vec<u8>, Vec<u8>)> {
    if orig_hhea.len() < HHEA_LEN {
        return Err(Error::PdfOverlay("hhea table is truncated".to_string()));
    }
    let orig_num_hmetrics = read_u16_be(orig_hhea, 34, "hhea numberOfHMetrics")?;
    if orig_num_hmetrics == 0 || orig_num_hmetrics > orig_num_glyphs {
        return Err(Error::PdfOverlay(format!(
            "invalid hhea numberOfHMetrics {orig_num_hmetrics} (numGlyphs={orig_num_glyphs})"
        )));
    }
    let long_metrics_bytes = usize::from(orig_num_hmetrics) * 4;
    let tail_glyphs = usize::from(orig_num_glyphs - orig_num_hmetrics);
    let required_hmtx_len = long_metrics_bytes + tail_glyphs * 2;
    if orig_hmtx.len() < required_hmtx_len {
        return Err(Error::PdfOverlay("hmtx table is truncated".to_string()));
    }
    let last_advance = read_u16_be(
        orig_hmtx,
        usize::from(orig_num_hmetrics - 1) * 4,
        "hmtx final advanceWidth",
    )?;

    let mut hmtx_out = Vec::with_capacity(new_to_old.len() * 4);
    for &old_gid in new_to_old {
        let (advance, lsb) = if old_gid < orig_num_hmetrics {
            let base = usize::from(old_gid) * 4;
            (
                read_u16_be(orig_hmtx, base, "hmtx advanceWidth")?,
                read_i16_be(orig_hmtx, base + 2, "hmtx lsb")?,
            )
        } else {
            let tail_offset = long_metrics_bytes + usize::from(old_gid - orig_num_hmetrics) * 2;
            (
                last_advance,
                read_i16_be(orig_hmtx, tail_offset, "hmtx tail lsb")?,
            )
        };
        hmtx_out.extend_from_slice(&advance.to_be_bytes());
        hmtx_out.extend_from_slice(&lsb.to_be_bytes());
    }

    let new_num_glyphs = u16::try_from(new_to_old.len())
        .map_err(|_| Error::PdfOverlay("subset glyph count exceeds u16".to_string()))?;
    let mut hhea_out = orig_hhea[..HHEA_LEN].to_vec();
    hhea_out[34..36].copy_from_slice(&new_num_glyphs.to_be_bytes());

    Ok((hmtx_out, hhea_out))
}

fn build_post_format_3(orig_post: Option<&[u8]>) -> Vec<u8> {
    let mut post_out = match orig_post {
        Some(bytes) if bytes.len() >= POST_HEADER_LEN => bytes[..POST_HEADER_LEN].to_vec(),
        _ => vec![0_u8; POST_HEADER_LEN],
    };
    post_out[0..4].copy_from_slice(&0x0003_0000_u32.to_be_bytes());
    post_out
}

fn build_cmap_format_4(segments: &[(u16, u16, u16)]) -> Result<Vec<u8>> {
    let seg_count = segments.len() + 1;
    let seg_count_u16 = u16::try_from(seg_count)
        .map_err(|_| Error::PdfOverlay("cmap format 4 segment count overflow".to_string()))?;
    let seg_count_x2 = seg_count_u16
        .checked_mul(2)
        .ok_or_else(|| Error::PdfOverlay("cmap format 4 segCountX2 overflow".to_string()))?;
    let length = 16_usize
        .checked_add(seg_count.saturating_mul(8))
        .ok_or_else(|| Error::PdfOverlay("cmap format 4 length overflow".to_string()))?;
    let length_u16 = u16::try_from(length)
        .map_err(|_| Error::PdfOverlay("cmap format 4 exceeds u16 length".to_string()))?;
    let entry_selector = u16::try_from(seg_count_u16.ilog2())
        .map_err(|_| Error::PdfOverlay("cmap format 4 entrySelector overflow".to_string()))?;
    let search_range = 2_u16 << entry_selector;
    let range_shift = seg_count_x2.saturating_sub(search_range);

    let mut out = Vec::with_capacity(length);
    out.extend_from_slice(&4_u16.to_be_bytes());
    out.extend_from_slice(&length_u16.to_be_bytes());
    out.extend_from_slice(&0_u16.to_be_bytes());
    out.extend_from_slice(&seg_count_x2.to_be_bytes());
    out.extend_from_slice(&search_range.to_be_bytes());
    out.extend_from_slice(&entry_selector.to_be_bytes());
    out.extend_from_slice(&range_shift.to_be_bytes());

    for &(_, end_cp, _) in segments {
        out.extend_from_slice(&end_cp.to_be_bytes());
    }
    out.extend_from_slice(&0xFFFF_u16.to_be_bytes());
    out.extend_from_slice(&0_u16.to_be_bytes());

    for &(start_cp, _, _) in segments {
        out.extend_from_slice(&start_cp.to_be_bytes());
    }
    out.extend_from_slice(&0xFFFF_u16.to_be_bytes());

    for &(start_cp, _, start_gid) in segments {
        let id_delta = start_gid.wrapping_sub(start_cp);
        out.extend_from_slice(&id_delta.to_be_bytes());
    }
    out.extend_from_slice(&1_u16.to_be_bytes());

    for _ in 0..seg_count {
        out.extend_from_slice(&0_u16.to_be_bytes());
    }

    debug_assert_eq!(out.len(), length);
    Ok(out)
}

fn build_cmap_format_12(mappings: &[(u32, u16)]) -> Result<Vec<u8>> {
    let mut groups: Vec<(u32, u32, u32)> = Vec::new();
    for &(cp, gid) in mappings {
        let gid_u32 = u32::from(gid);
        if let Some(last) = groups.last_mut() {
            let expected_cp = last.1.checked_add(1);
            let run_len = last.1 - last.0;
            let expected_gid = last.2.checked_add(run_len).and_then(|v| v.checked_add(1));
            if expected_cp == Some(cp) && expected_gid == Some(gid_u32) {
                last.1 = cp;
                continue;
            }
        }
        groups.push((cp, cp, gid_u32));
    }

    let num_groups = u32::try_from(groups.len())
        .map_err(|_| Error::PdfOverlay("cmap format 12 group count overflow".to_string()))?;
    let length = 16_u32
        .checked_add(num_groups.saturating_mul(12))
        .ok_or_else(|| Error::PdfOverlay("cmap format 12 length overflow".to_string()))?;
    let cap = usize::try_from(length)
        .map_err(|_| Error::PdfOverlay("cmap format 12 length exceeds usize".to_string()))?;

    let mut out = Vec::with_capacity(cap);
    out.extend_from_slice(&12_u16.to_be_bytes());
    out.extend_from_slice(&0_u16.to_be_bytes());
    out.extend_from_slice(&length.to_be_bytes());
    out.extend_from_slice(&0_u32.to_be_bytes());
    out.extend_from_slice(&num_groups.to_be_bytes());
    for (start_cp, end_cp, start_gid) in groups {
        out.extend_from_slice(&start_cp.to_be_bytes());
        out.extend_from_slice(&end_cp.to_be_bytes());
        out.extend_from_slice(&start_gid.to_be_bytes());
    }
    Ok(out)
}

fn build_cmap_table(face: &FontRef<'_>, old_to_new: &[Option<NonZeroU16>]) -> Result<Vec<u8>> {
    let mut mappings: Vec<(u32, u16)> = Vec::new();
    for (cp, glyph_id) in face.charmap().mappings() {
        let Ok(old_gid) = u16::try_from(glyph_id.to_u32()) else {
            continue;
        };
        if let Some(Some(new_gid)) = old_to_new.get(usize::from(old_gid)) {
            mappings.push((cp, new_gid.get()));
        }
    }
    mappings.sort_unstable_by_key(|&(cp, _)| cp);
    mappings.dedup_by_key(|entry| entry.0);

    let mut bmp_segments: Vec<(u16, u16, u16)> = Vec::new();
    let mut has_non_bmp = false;
    for &(cp, gid) in &mappings {
        if cp >= 0xFFFF {
            has_non_bmp = true;
            continue;
        }
        let Ok(cp16) = u16::try_from(cp) else {
            continue;
        };
        if let Some(last) = bmp_segments.last_mut() {
            let expected_cp = last.1.checked_add(1);
            let run_len = last.1 - last.0;
            let expected_gid = last.2.checked_add(run_len).and_then(|v| v.checked_add(1));
            if expected_cp == Some(cp16) && expected_gid == Some(gid) {
                last.1 = cp16;
                continue;
            }
        }
        bmp_segments.push((cp16, cp16, gid));
    }

    let format4_fits = 16_usize
        .checked_add((bmp_segments.len() + 1).saturating_mul(8))
        .is_some_and(|len| u16::try_from(len).is_ok());
    let need_format12 = has_non_bmp || !format4_fits;
    if !format4_fits {
        bmp_segments.clear();
    }

    let format4 = build_cmap_format_4(&bmp_segments)?;
    let format12 = if need_format12 {
        Some(build_cmap_format_12(&mappings)?)
    } else {
        None
    };

    let mut out = Vec::new();
    if let Some(format12) = format12 {
        let f4_offset = 4_u32 + 4 * 8;
        let f4_padded = (format4.len() + 3) & !3;
        let f12_offset = f4_offset
            .checked_add(
                u32::try_from(f4_padded)
                    .map_err(|_| Error::PdfOverlay("cmap offset overflow".to_string()))?,
            )
            .ok_or_else(|| Error::PdfOverlay("cmap offset overflow".to_string()))?;

        // Encoding records sorted by (platformID, encodingID).
        out.extend_from_slice(&0_u16.to_be_bytes());
        out.extend_from_slice(&4_u16.to_be_bytes());
        for (platform, encoding, offset) in [
            (0_u16, 3_u16, f4_offset),
            (0_u16, 4_u16, f12_offset),
            (3_u16, 1_u16, f4_offset),
            (3_u16, 10_u16, f12_offset),
        ] {
            out.extend_from_slice(&platform.to_be_bytes());
            out.extend_from_slice(&encoding.to_be_bytes());
            out.extend_from_slice(&offset.to_be_bytes());
        }
        out.extend_from_slice(&format4);
        while out.len() % 4 != 0 {
            out.push(0);
        }
        out.extend_from_slice(&format12);
    } else {
        let f4_offset = 4_u32 + 2 * 8;
        out.extend_from_slice(&0_u16.to_be_bytes());
        out.extend_from_slice(&2_u16.to_be_bytes());
        for (platform, encoding) in [(0_u16, 3_u16), (3_u16, 1_u16)] {
            out.extend_from_slice(&platform.to_be_bytes());
            out.extend_from_slice(&encoding.to_be_bytes());
            out.extend_from_slice(&f4_offset.to_be_bytes());
        }
        out.extend_from_slice(&format4);
    }

    Ok(out)
}

fn sfnt_table_checksum(data: &[u8]) -> u32 {
    let mut sum = 0_u32;
    let mut chunks = data.chunks_exact(4);
    for chunk in &mut chunks {
        if let &[b0, b1, b2, b3] = chunk {
            sum = sum.wrapping_add(u32::from_be_bytes([b0, b1, b2, b3]));
        }
    }
    let rem = chunks.remainder();
    if !rem.is_empty() {
        let mut tail = [0_u8; 4];
        tail[..rem.len()].copy_from_slice(rem);
        sum = sum.wrapping_add(u32::from_be_bytes(tail));
    }
    sum
}

fn assemble_sfnt(mut tables: Vec<([u8; 4], Vec<u8>)>) -> Result<Vec<u8>> {
    if tables.is_empty() || tables.len() > MAX_TABLE_COUNT {
        return Err(Error::PdfOverlay(format!(
            "subset SFNT table count {} out of bounds",
            tables.len()
        )));
    }
    tables.sort_by_key(|(tag, _)| *tag);
    for pair in tables.windows(2) {
        if pair[0].0 == pair[1].0 {
            return Err(Error::PdfOverlay(format!(
                "duplicate SFNT table tag {}",
                String::from_utf8_lossy(&pair[0].0)
            )));
        }
    }

    let num_tables = u16::try_from(tables.len())
        .map_err(|_| Error::PdfOverlay("SFNT table count exceeds u16".to_string()))?;
    let entry_selector = u16::try_from(num_tables.ilog2())
        .map_err(|_| Error::PdfOverlay("SFNT entrySelector overflow".to_string()))?;
    let search_range = (1_u16 << entry_selector) * 16;
    let range_shift = num_tables * 16 - search_range;

    let header_len = 12_usize + usize::from(num_tables) * 16;
    let total_len = tables.iter().try_fold(header_len, |acc, (_, data)| {
        let padded = (data.len().checked_add(3)?) & !3;
        acc.checked_add(padded)
    });
    let total_len = total_len
        .ok_or_else(|| Error::PdfOverlay("subset SFNT output length overflow".to_string()))?;
    if total_len > MAX_FONT_BYTES {
        return Err(Error::PdfOverlay(format!(
            "subset SFNT output ({total_len} bytes) exceeds limit ({MAX_FONT_BYTES} bytes)"
        )));
    }

    let mut out = Vec::with_capacity(total_len);
    out.extend_from_slice(&0x0001_0000_u32.to_be_bytes());
    out.extend_from_slice(&num_tables.to_be_bytes());
    out.extend_from_slice(&search_range.to_be_bytes());
    out.extend_from_slice(&entry_selector.to_be_bytes());
    out.extend_from_slice(&range_shift.to_be_bytes());

    let mut next_offset = header_len;
    let mut head_file_offset: Option<usize> = None;
    for (tag, data) in &tables {
        let checksum = sfnt_table_checksum(data);
        let offset_u32 = u32::try_from(next_offset)
            .map_err(|_| Error::PdfOverlay("SFNT table offset exceeds u32".to_string()))?;
        let length_u32 = u32::try_from(data.len())
            .map_err(|_| Error::PdfOverlay("SFNT table length exceeds u32".to_string()))?;
        if *tag == *b"head" {
            head_file_offset = Some(next_offset);
        }
        out.extend_from_slice(tag);
        out.extend_from_slice(&checksum.to_be_bytes());
        out.extend_from_slice(&offset_u32.to_be_bytes());
        out.extend_from_slice(&length_u32.to_be_bytes());
        let padded = (data.len() + 3) & !3;
        next_offset += padded;
    }

    for (_, data) in &tables {
        out.extend_from_slice(data);
        while out.len() % 4 != 0 {
            out.push(0);
        }
    }
    debug_assert_eq!(out.len(), total_len);

    let head_offset = head_file_offset
        .ok_or_else(|| Error::PdfOverlay("subset SFNT missing head table".to_string()))?;
    let whole_checksum = sfnt_table_checksum(&out);
    let adjustment = HEAD_CHECKSUM_MAGIC.wrapping_sub(whole_checksum);
    let adj_slot = out
        .get_mut(head_offset + 8..head_offset + 12)
        .ok_or_else(|| {
            Error::PdfOverlay("head checkSumAdjustment offset out of bounds".to_string())
        })?;
    adj_slot.copy_from_slice(&adjustment.to_be_bytes());

    Ok(out)
}

fn validate_subset_sfnt(sfnt: &[u8], expected_num_glyphs: u16) -> Result<()> {
    let parsed = FontRef::new(sfnt).map_err(|error| {
        Error::PdfOverlay(format!("subset SFNT failed self-validation: {error}"))
    })?;
    let maxp = parsed.maxp().map_err(|error| {
        Error::PdfOverlay(format!("subset maxp failed self-validation: {error}"))
    })?;
    if maxp.num_glyphs() != expected_num_glyphs {
        return Err(Error::PdfOverlay(format!(
            "subset maxp numGlyphs mismatch: expected {expected_num_glyphs}, got {}",
            maxp.num_glyphs()
        )));
    }
    let head = parsed.head().map_err(|error| {
        Error::PdfOverlay(format!("subset head failed self-validation: {error}"))
    })?;
    if head.index_to_loc_format() != 1 {
        return Err(Error::PdfOverlay(
            "subset head indexToLocFormat must be 1".to_string(),
        ));
    }
    let _ = parsed.loca(None).map_err(|error| {
        Error::PdfOverlay(format!("subset loca failed self-validation: {error}"))
    })?;
    let _ = parsed.glyf().map_err(|error| {
        Error::PdfOverlay(format!("subset glyf failed self-validation: {error}"))
    })?;
    let _ = parsed.hmtx().map_err(|error| {
        Error::PdfOverlay(format!("subset hmtx failed self-validation: {error}"))
    })?;
    let _ = parsed.cmap().map_err(|error| {
        Error::PdfOverlay(format!("subset cmap failed self-validation: {error}"))
    })?;
    Ok(())
}

/// Subset a TrueType (`glyf`/`loca`) SFNT binary to `{0} ∪ used_gids` plus all
/// transitive composite glyph components.
///
/// Returns [`SubsetOutcome::FullEmbeddingRequired`] when the font's `OS/2`
/// `fsType` no-subsetting bit (`0x0100`) is set.
///
/// # Errors
///
/// Returns [`Error::PdfOverlay`] if `raw_font` is malformed, exceeds size
/// bounds, references out-of-range or cyclic composite glyphs, or produces an
/// SFNT binary that fails `skrifa::FontRef` self-validation.
pub fn subset_truetype_font(raw_font: &[u8], used_gids: &BTreeSet<u16>) -> Result<SubsetOutcome> {
    if raw_font.len() < 12 || raw_font.len() > MAX_FONT_BYTES {
        return Err(Error::PdfOverlay(format!(
            "TrueType font size {} is out of bounds",
            raw_font.len()
        )));
    }
    let face = FontRef::new(raw_font)
        .map_err(|error| Error::PdfOverlay(format!("cannot parse TrueType font: {error}")))?;

    let os2 = required_table(&face, *b"OS/2")?;
    let fs_type = read_u16_be(os2, 8, "OS/2 fsType")?;
    if fs_type & FS_TYPE_NO_SUBSETTING != 0 {
        return Ok(SubsetOutcome::FullEmbeddingRequired);
    }

    let orig_head = required_table(&face, *b"head")?;
    if orig_head.len() < HEAD_LEN {
        return Err(Error::PdfOverlay("head table is truncated".to_string()));
    }
    if read_u32_be(orig_head, 12, "head magicNumber")? != HEAD_MAGIC {
        return Err(Error::PdfOverlay(
            "head table has invalid magicNumber".to_string(),
        ));
    }
    let loca_format = match read_i16_be(orig_head, 50, "head indexToLocFormat")? {
        0 => LocaFormat::Short,
        1 => LocaFormat::Long,
        other => {
            return Err(Error::PdfOverlay(format!(
                "unsupported head indexToLocFormat {other}"
            )));
        }
    };

    let orig_maxp = required_table(&face, *b"maxp")?;
    if orig_maxp.len() < MAXP_V1_LEN || read_u32_be(orig_maxp, 0, "maxp version")? != 0x0001_0000 {
        return Err(Error::PdfOverlay(
            "TrueType subsetting requires maxp version 1.0 (32 bytes)".to_string(),
        ));
    }
    let orig_num_glyphs = read_u16_be(orig_maxp, 4, "maxp numGlyphs")?;
    if orig_num_glyphs == 0 {
        return Err(Error::PdfOverlay("font contains zero glyphs".to_string()));
    }

    let span = info_span!(
        "font_subset",
        glyphs_in = orig_num_glyphs,
        glyphs_out = tracing::field::Empty,
        raw_bytes = raw_font.len(),
        subset_bytes = tracing::field::Empty,
    );
    let _guard = span.enter();

    let orig_hhea = required_table(&face, *b"hhea")?;
    let orig_hmtx = required_table(&face, *b"hmtx")?;
    let orig_loca = required_table(&face, *b"loca")?;
    let orig_glyf = required_table(&face, *b"glyf")?;

    let retained = compute_retained_gids(
        orig_glyf,
        orig_loca,
        loca_format,
        orig_num_glyphs,
        used_gids,
    )?;
    let new_num_glyphs = u16::try_from(retained.len())
        .map_err(|_| Error::PdfOverlay("retained glyph count exceeds u16".to_string()))?;

    let mut new_to_old = Vec::with_capacity(retained.len());
    let mut old_to_new = BTreeMap::new();
    let mut old_to_new_lookup = vec![None; usize::from(orig_num_glyphs)];
    for (index, &old_gid) in retained.iter().enumerate() {
        let new_gid = u16::try_from(index)
            .map_err(|_| Error::PdfOverlay("remapped glyph id exceeds u16".to_string()))?;
        new_to_old.push(old_gid);
        old_to_new.insert(old_gid, new_gid);
        if let Some(non_zero) = NonZeroU16::new(new_gid)
            && let Some(slot) = old_to_new_lookup.get_mut(usize::from(old_gid))
        {
            *slot = Some(non_zero);
        }
    }
    debug_assert_eq!(new_to_old.first().copied(), Some(0));
    debug_assert_eq!(old_to_new.get(&0).copied(), Some(0));

    let (glyf_out, loca_out) = build_glyf_and_loca(
        orig_glyf,
        orig_loca,
        loca_format,
        orig_num_glyphs,
        &new_to_old,
        &old_to_new,
    )?;
    let (hmtx_out, hhea_out) =
        build_hmtx_and_hhea(orig_hhea, orig_hmtx, orig_num_glyphs, &new_to_old)?;

    let mut maxp_out = orig_maxp[..MAXP_V1_LEN].to_vec();
    maxp_out[4..6].copy_from_slice(&new_num_glyphs.to_be_bytes());

    let mut head_out = orig_head[..HEAD_LEN].to_vec();
    head_out[8..12].copy_from_slice(&0_u32.to_be_bytes());
    head_out[50..52].copy_from_slice(&1_i16.to_be_bytes());

    let post_out = build_post_format_3(face.table_data(Tag::new(b"post")).map(|d| d.as_bytes()));
    let cmap_out = build_cmap_table(&face, &old_to_new_lookup)?;

    let mut tables: Vec<([u8; 4], Vec<u8>)> = vec![
        (*b"OS/2", os2.to_vec()),
        (*b"cmap", cmap_out),
        (*b"glyf", glyf_out),
        (*b"head", head_out),
        (*b"hhea", hhea_out),
        (*b"hmtx", hmtx_out),
        (*b"loca", loca_out),
        (*b"maxp", maxp_out),
        (*b"post", post_out),
    ];

    // Preserve name metadata and TrueType hinting tables verbatim so rasterized
    // outlines match the full font pixel-for-pixel.
    for optional_tag in [*b"name", *b"cvt ", *b"fpgm", *b"prep", *b"gasp"] {
        if let Some(data) = face.table_data(Tag::new(&optional_tag)) {
            tables.push((optional_tag, data.as_bytes().to_vec()));
        }
    }

    let sfnt = assemble_sfnt(tables)?;
    validate_subset_sfnt(&sfnt, new_num_glyphs)?;

    span.record("glyphs_out", new_num_glyphs);
    span.record("subset_bytes", sfnt.len());

    Ok(SubsetOutcome::Subsetted(SubsetFont {
        bytes: sfnt,
        orig_num_glyphs,
        new_num_glyphs,
        old_to_new,
        new_to_old,
    }))
}
