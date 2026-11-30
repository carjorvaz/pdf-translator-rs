use std::collections::{BTreeMap, BTreeSet, HashMap};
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
pub const MAX_SUBSET_MERGE_INPUTS: usize = 2_000;
pub const MAX_MERGED_GLYPHS: usize = 65_535;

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

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct SubsetTag([u8; 6]);

impl SubsetTag {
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
        Self::from_digest_bytes(&digest)
    }

    #[must_use]
    pub fn derive_from_digest(font_name: &str, content_digest: &[u8; 32]) -> Self {
        let mut hasher = Sha256::new();
        hasher.update(b"pdf-translator-merged-subset-tag-v1");
        hasher.update(
            u64::try_from(font_name.len())
                .unwrap_or(u64::MAX)
                .to_be_bytes(),
        );
        hasher.update(font_name.as_bytes());
        hasher.update(content_digest);
        let digest = hasher.finalize();
        Self::from_digest_bytes(&digest)
    }

    fn from_digest_bytes(digest: &[u8]) -> Self {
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

// ISO 32000-1 §9.6.4: 6 uppercase ASCII letters followed by '+'.
#[must_use]
pub fn strip_subset_prefix(name: &[u8]) -> &[u8] {
    if name.len() > 7 && name[6] == b'+' && name[..6].iter().all(u8::is_ascii_uppercase) {
        &name[7..]
    } else {
        name
    }
}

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
    max_height: HashMap<u16, usize>,
    retained: BTreeSet<u16>,
}

impl CompositeClosureContext<'_> {
    fn visit(&mut self, gid: u16, depth: usize) -> Result<usize> {
        if self.active_stack.contains(&gid) {
            return Err(Error::PdfOverlay(format!(
                "cyclic composite glyph reference involving gid {gid}"
            )));
        }
        // Memoize subtree height so bottom-up DAG expansion still enforces MAX_COMPOSITE_DEPTH.
        if let Some(&subtree_height) = self.max_height.get(&gid) {
            if depth.saturating_add(subtree_height) > MAX_COMPOSITE_DEPTH {
                return Err(Error::PdfOverlay(format!(
                    "composite glyph nesting exceeds maximum depth ({MAX_COMPOSITE_DEPTH})"
                )));
            }
            return Ok(subtree_height);
        }
        if depth > MAX_COMPOSITE_DEPTH {
            return Err(Error::PdfOverlay(format!(
                "composite glyph nesting exceeds maximum depth ({MAX_COMPOSITE_DEPTH})"
            )));
        }
        self.retained.insert(gid);
        let glyph = glyph_slice(self.glyf, self.loca, self.loca_format, gid)?;
        let components = parse_composite_components(glyph, self.num_glyphs)?;
        let height = if components.is_empty() {
            0
        } else {
            self.active_stack.insert(gid);
            let mut max_child_height = 0_usize;
            for (_, component_gid) in components {
                let child_height = self.visit(component_gid, depth + 1)?;
                max_child_height = max_child_height.max(child_height);
            }
            self.active_stack.remove(&gid);
            max_child_height + 1
        };
        debug_assert!(depth.saturating_add(height) <= MAX_COMPOSITE_DEPTH);
        self.max_height.insert(gid, height);
        Ok(height)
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
        max_height: HashMap::new(),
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

    debug_assert_eq!(loca_out.len(), (new_to_old.len() + 1) * 4);
    Ok((glyf_out, loca_out))
}

fn validate_hmtx_layout(orig_hhea: &[u8], orig_hmtx: &[u8], orig_num_glyphs: u16) -> Result<u16> {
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
    Ok(orig_num_hmetrics)
}

fn read_hmtx_metric(
    orig_hmtx: &[u8],
    orig_num_hmetrics: u16,
    last_advance: u16,
    gid: u16,
) -> Result<(u16, i16)> {
    if gid < orig_num_hmetrics {
        let base = usize::from(gid) * 4;
        Ok((
            read_u16_be(orig_hmtx, base, "hmtx advanceWidth")?,
            read_i16_be(orig_hmtx, base + 2, "hmtx lsb")?,
        ))
    } else {
        let long_metrics_bytes = usize::from(orig_num_hmetrics) * 4;
        let tail_offset = long_metrics_bytes + usize::from(gid - orig_num_hmetrics) * 2;
        Ok((
            last_advance,
            read_i16_be(orig_hmtx, tail_offset, "hmtx tail lsb")?,
        ))
    }
}

fn build_hmtx_and_hhea(
    orig_hhea: &[u8],
    orig_hmtx: &[u8],
    orig_num_glyphs: u16,
    new_to_old: &[u16],
) -> Result<(Vec<u8>, Vec<u8>)> {
    let orig_num_hmetrics = validate_hmtx_layout(orig_hhea, orig_hmtx, orig_num_glyphs)?;
    let last_advance = read_u16_be(
        orig_hmtx,
        usize::from(orig_num_hmetrics - 1) * 4,
        "hmtx final advanceWidth",
    )?;

    let mut hmtx_out = Vec::with_capacity(new_to_old.len() * 4);
    for &old_gid in new_to_old {
        let (advance, lsb) = read_hmtx_metric(orig_hmtx, orig_num_hmetrics, last_advance, old_gid)?;
        hmtx_out.extend_from_slice(&advance.to_be_bytes());
        hmtx_out.extend_from_slice(&lsb.to_be_bytes());
    }

    let new_num_glyphs = u16::try_from(new_to_old.len())
        .map_err(|_| Error::PdfOverlay("subset glyph count exceeds u16".to_string()))?;
    let mut hhea_out = orig_hhea[..HHEA_LEN].to_vec();
    hhea_out[34..36].copy_from_slice(&new_num_glyphs.to_be_bytes());

    debug_assert_eq!(hmtx_out.len(), new_to_old.len() * 4);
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

fn encode_cmap_mappings(mut mappings: Vec<(u32, u16)>) -> Result<Vec<u8>> {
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

        // OpenType cmap encoding records must be sorted by (platformID, encodingID).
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

fn build_cmap_table(
    face: &FontRef<'_>,
    new_to_old: &[u16],
    old_to_new: &[Option<NonZeroU16>],
    gid_to_codepoints: Option<&[(u16, u32)]>,
) -> Result<Vec<u8>> {
    let mut mappings: Vec<(u32, u16)> = Vec::with_capacity(new_to_old.len());
    if let Some(index) = gid_to_codepoints {
        for (new_idx, &old_gid) in new_to_old.iter().enumerate().skip(1) {
            let Ok(new_gid) = u16::try_from(new_idx) else {
                continue;
            };
            let pos = index.partition_point(|&(gid, _)| gid < old_gid);
            for &(gid, cp) in &index[pos..] {
                if gid != old_gid {
                    break;
                }
                mappings.push((cp, new_gid));
            }
        }
    } else {
        for (cp, glyph_id) in face.charmap().mappings() {
            let Ok(old_gid) = u16::try_from(glyph_id.to_u32()) else {
                continue;
            };
            if let Some(Some(new_gid)) = old_to_new.get(usize::from(old_gid)) {
                mappings.push((cp, new_gid.get()));
            }
        }
    }
    encode_cmap_mappings(mappings)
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

pub fn subset_truetype_font(raw_font: &[u8], used_gids: &BTreeSet<u16>) -> Result<SubsetOutcome> {
    subset_truetype_font_with_cmap(raw_font, used_gids, None)
}

pub fn subset_truetype_font_with_cmap(
    raw_font: &[u8],
    used_gids: &BTreeSet<u16>,
    gid_to_codepoints: Option<&[(u16, u32)]>,
) -> Result<SubsetOutcome> {
    if let Some(index) = gid_to_codepoints
        && !index.is_sorted_by_key(|&(gid, _)| gid)
    {
        return Err(Error::PdfOverlay(
            "gid_to_codepoints index must be sorted by glyph id".to_string(),
        ));
    }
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
    let mut old_to_new_lookup = if gid_to_codepoints.is_some() {
        Vec::new()
    } else {
        vec![None; usize::from(orig_num_glyphs)]
    };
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
    debug_assert_eq!(new_to_old.len(), usize::from(new_num_glyphs));
    debug_assert_eq!(new_to_old.first().copied(), Some(0));
    debug_assert_eq!(old_to_new.get(&0).copied(), Some(0));
    debug_assert!(new_to_old.windows(2).all(|pair| pair[0] < pair[1]));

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
    let cmap_out = build_cmap_table(&face, &new_to_old, &old_to_new_lookup, gid_to_codepoints)?;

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
    // outlines match full fonts across FreeType/Poppler and hayro.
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

const VERBATIM_OPTIONAL_TABLES: [[u8; 4]; 5] = [*b"name", *b"cvt ", *b"fpgm", *b"prep", *b"gasp"];

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct SubsetMergeFingerprint([u8; 32]);

impl SubsetMergeFingerprint {
    #[must_use]
    pub const fn as_bytes(&self) -> &[u8; 32] {
        &self.0
    }
}

#[derive(Debug, Clone)]
pub struct MergedTruetypeSubset {
    pub bytes: Vec<u8>,
    pub tag: SubsetTag,
    pub num_glyphs: u16,
    pub gid_maps: Vec<Vec<Option<u16>>>,
}

impl MergedTruetypeSubset {
    #[must_use]
    pub fn bytes(&self) -> &[u8] {
        &self.bytes
    }

    #[must_use]
    pub const fn tag(&self) -> SubsetTag {
        self.tag
    }

    #[must_use]
    pub const fn num_glyphs(&self) -> u16 {
        self.num_glyphs
    }

    #[must_use]
    pub fn remap_gid(&self, subset_index: usize, old_gid: u16) -> Option<u16> {
        self.gid_maps
            .get(subset_index)?
            .get(usize::from(old_gid))
            .copied()
            .flatten()
    }
}

struct ParsedMergeInput<'a> {
    face: FontRef<'a>,
    os2: &'a [u8],
    head: &'a [u8],
    hhea: &'a [u8],
    maxp: &'a [u8],
    hmtx: &'a [u8],
    loca: &'a [u8],
    glyf: &'a [u8],
    post: Option<&'a [u8]>,
    loca_format: LocaFormat,
    num_glyphs: u16,
    num_hmetrics: u16,
    last_advance: u16,
}

fn parse_merge_input(raw_font: &[u8]) -> Result<Option<ParsedMergeInput<'_>>> {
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
        return Ok(None);
    }

    let head = required_table(&face, *b"head")?;
    if head.len() < HEAD_LEN {
        return Err(Error::PdfOverlay("head table is truncated".to_string()));
    }
    if read_u32_be(head, 12, "head magicNumber")? != HEAD_MAGIC {
        return Err(Error::PdfOverlay(
            "head table has invalid magicNumber".to_string(),
        ));
    }
    let loca_format = match read_i16_be(head, 50, "head indexToLocFormat")? {
        0 => LocaFormat::Short,
        1 => LocaFormat::Long,
        other => {
            return Err(Error::PdfOverlay(format!(
                "unsupported head indexToLocFormat {other}"
            )));
        }
    };

    let maxp = required_table(&face, *b"maxp")?;
    if maxp.len() < MAXP_V1_LEN || read_u32_be(maxp, 0, "maxp version")? != 0x0001_0000 {
        return Err(Error::PdfOverlay(
            "TrueType subset merging requires maxp version 1.0 (32 bytes)".to_string(),
        ));
    }
    let num_glyphs = read_u16_be(maxp, 4, "maxp numGlyphs")?;
    if num_glyphs == 0 {
        return Err(Error::PdfOverlay("font contains zero glyphs".to_string()));
    }

    let hhea = required_table(&face, *b"hhea")?;
    let hmtx = required_table(&face, *b"hmtx")?;
    let num_hmetrics = validate_hmtx_layout(hhea, hmtx, num_glyphs)?;
    let last_advance = read_u16_be(
        hmtx,
        usize::from(num_hmetrics - 1) * 4,
        "hmtx final advanceWidth",
    )?;

    let loca = required_table(&face, *b"loca")?;
    let loca_entry_bytes = match loca_format {
        LocaFormat::Short => 2_usize,
        LocaFormat::Long => 4_usize,
    };
    let required_loca_len = (usize::from(num_glyphs) + 1).saturating_mul(loca_entry_bytes);
    if loca.len() < required_loca_len {
        return Err(Error::PdfOverlay("loca table is truncated".to_string()));
    }
    let glyf = required_table(&face, *b"glyf")?;
    let _ = required_table(&face, *b"cmap")?;
    let post = face.table_data(Tag::new(b"post")).map(|d| d.as_bytes());

    Ok(Some(ParsedMergeInput {
        face,
        os2,
        head,
        hhea,
        maxp,
        hmtx,
        loca,
        glyf,
        post,
        loca_format,
        num_glyphs,
        num_hmetrics,
        last_advance,
    }))
}

fn update_fingerprint_table(hasher: &mut Sha256, tag: [u8; 4], bytes: Option<&[u8]>) {
    hasher.update(tag);
    match bytes {
        Some(data) => {
            hasher.update([1_u8]);
            hasher.update(u64::try_from(data.len()).unwrap_or(u64::MAX).to_be_bytes());
            hasher.update(data);
        }
        None => {
            hasher.update([0_u8]);
        }
    }
}

fn compute_merge_fingerprint(input: &ParsedMergeInput<'_>) -> SubsetMergeFingerprint {
    let mut hasher = Sha256::new();
    hasher.update(b"pdf-translator-subset-merge-fp-v1");

    update_fingerprint_table(&mut hasher, *b"OS/2", Some(input.os2));

    let mut head_norm = [0_u8; HEAD_LEN];
    head_norm.copy_from_slice(&input.head[..HEAD_LEN]);
    head_norm[8..12].copy_from_slice(&[0_u8; 4]);
    head_norm[50..52].copy_from_slice(&1_i16.to_be_bytes());
    update_fingerprint_table(&mut hasher, *b"head", Some(&head_norm));

    let mut hhea_norm = [0_u8; HHEA_LEN];
    hhea_norm.copy_from_slice(&input.hhea[..HHEA_LEN]);
    hhea_norm[34..36].copy_from_slice(&[0_u8; 2]);
    update_fingerprint_table(&mut hasher, *b"hhea", Some(&hhea_norm));

    let mut maxp_norm = [0_u8; MAXP_V1_LEN];
    maxp_norm.copy_from_slice(&input.maxp[..MAXP_V1_LEN]);
    maxp_norm[4..6].copy_from_slice(&[0_u8; 2]);
    update_fingerprint_table(&mut hasher, *b"maxp", Some(&maxp_norm));

    update_fingerprint_table(&mut hasher, *b"post", input.post);

    for optional_tag in VERBATIM_OPTIONAL_TABLES {
        let data = input
            .face
            .table_data(Tag::new(&optional_tag))
            .map(|d| d.as_bytes());
        update_fingerprint_table(&mut hasher, optional_tag, data);
    }

    SubsetMergeFingerprint(hasher.finalize().into())
}

pub fn subset_merge_fingerprint(sfnt: &[u8]) -> Result<Option<SubsetMergeFingerprint>> {
    let Some(parsed) = parse_merge_input(sfnt)? else {
        return Ok(None);
    };
    Ok(Some(compute_merge_fingerprint(&parsed)))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum ComponentTarget {
    Notdef,
    NonZero([u8; 32], usize),
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct CanonicalGlyph {
    template_glyf: Vec<u8>,
    advance: u16,
    lsb: i16,
    components: Vec<(usize, ComponentTarget)>,
}

struct SubsetMergeBuilder {
    unique_buckets: BTreeMap<[u8; 32], Vec<CanonicalGlyph>>,
    unique_count: usize,
    notdef: Option<([u8; 32], CanonicalGlyph)>,
}

impl SubsetMergeBuilder {
    const fn new() -> Self {
        Self {
            unique_buckets: BTreeMap::new(),
            unique_count: 0,
            notdef: None,
        }
    }

    fn canonicalize_glyph(
        &mut self,
        input: &ParsedMergeInput<'_>,
        sub_gid: u16,
        depth: usize,
        active_stack: &mut BTreeSet<u16>,
        memo: &mut [Option<(ComponentTarget, [u8; 32], usize)>],
    ) -> Result<(ComponentTarget, [u8; 32], usize)> {
        if active_stack.contains(&sub_gid) {
            return Err(Error::PdfOverlay(format!(
                "cyclic composite glyph reference involving gid {sub_gid}"
            )));
        }
        if let Some(Some(cached)) = memo.get(usize::from(sub_gid)).copied() {
            if depth.saturating_add(cached.2) > MAX_COMPOSITE_DEPTH {
                return Err(Error::PdfOverlay(format!(
                    "composite glyph nesting exceeds maximum depth ({MAX_COMPOSITE_DEPTH})"
                )));
            }
            return Ok(cached);
        }
        if depth > MAX_COMPOSITE_DEPTH {
            return Err(Error::PdfOverlay(format!(
                "composite glyph nesting exceeds maximum depth ({MAX_COMPOSITE_DEPTH})"
            )));
        }

        let glyf_bytes = glyph_slice(input.glyf, input.loca, input.loca_format, sub_gid)?;
        let (advance, lsb) =
            read_hmtx_metric(input.hmtx, input.num_hmetrics, input.last_advance, sub_gid)?;
        let raw_components = parse_composite_components(glyf_bytes, input.num_glyphs)?;

        // Pad non-empty glyf records to 4-byte alignment so 2-byte short-loca and
        // 4-byte long-loca subsets of the same glyph hash identically.
        let mut padded_glyf = glyf_bytes.to_vec();
        while !padded_glyf.len().is_multiple_of(4) {
            padded_glyf.push(0);
        }

        let (canonical, merkle_hash, height) = if raw_components.is_empty() {
            let mut hasher = Sha256::new();
            hasher.update(b"pdf-translator-glyph-leaf-v1");
            hasher.update(advance.to_be_bytes());
            hasher.update(lsb.to_be_bytes());
            hasher.update(
                u64::try_from(padded_glyf.len())
                    .unwrap_or(u64::MAX)
                    .to_be_bytes(),
            );
            hasher.update(&padded_glyf);
            let hash: [u8; 32] = hasher.finalize().into();
            (
                CanonicalGlyph {
                    template_glyf: padded_glyf,
                    advance,
                    lsb,
                    components: Vec::new(),
                },
                hash,
                0_usize,
            )
        } else {
            active_stack.insert(sub_gid);
            let mut template_glyf = padded_glyf;
            let mut components = Vec::with_capacity(raw_components.len());
            let mut comp_hashes = Vec::with_capacity(raw_components.len());
            let mut max_child_height = 0_usize;

            for &(gid_offset, comp_gid) in &raw_components {
                let slot = template_glyf
                    .get_mut(gid_offset..gid_offset + 2)
                    .ok_or_else(|| {
                        Error::PdfOverlay("composite gid patch offset out of bounds".to_string())
                    })?;
                slot.copy_from_slice(&0_u16.to_be_bytes());
                let (comp_target, comp_hash, comp_height) =
                    self.canonicalize_glyph(input, comp_gid, depth + 1, active_stack, memo)?;
                max_child_height = max_child_height.max(comp_height);
                components.push((gid_offset, comp_target));
                comp_hashes.push(comp_hash);
            }
            active_stack.remove(&sub_gid);

            let mut hasher = Sha256::new();
            hasher.update(b"pdf-translator-glyph-comp-v1");
            hasher.update(advance.to_be_bytes());
            hasher.update(lsb.to_be_bytes());
            hasher.update(
                u64::try_from(template_glyf.len())
                    .unwrap_or(u64::MAX)
                    .to_be_bytes(),
            );
            hasher.update(&template_glyf);
            hasher.update(
                u64::try_from(comp_hashes.len())
                    .unwrap_or(u64::MAX)
                    .to_be_bytes(),
            );
            for comp_hash in &comp_hashes {
                hasher.update(comp_hash);
            }
            let hash: [u8; 32] = hasher.finalize().into();
            (
                CanonicalGlyph {
                    template_glyf,
                    advance,
                    lsb,
                    components,
                },
                hash,
                max_child_height + 1,
            )
        };

        debug_assert!(depth.saturating_add(height) <= MAX_COMPOSITE_DEPTH);

        let target = if sub_gid == 0 {
            if let Some((expected_hash, expected_glyph)) = &self.notdef {
                if *expected_hash != merkle_hash || *expected_glyph != canonical {
                    return Err(Error::PdfOverlay(
                        "cannot merge TrueType subsets with mismatched .notdef glyph".to_string(),
                    ));
                }
            } else {
                self.notdef = Some((merkle_hash, canonical));
            }
            ComponentTarget::Notdef
        } else {
            let bucket = self.unique_buckets.entry(merkle_hash).or_default();
            if let Some(bucket_idx) = bucket.iter().position(|existing| *existing == canonical) {
                ComponentTarget::NonZero(merkle_hash, bucket_idx)
            } else {
                if self.unique_count + 1 >= MAX_MERGED_GLYPHS {
                    return Err(Error::PdfOverlay(format!(
                        "merged TrueType subset exceeds maximum glyph count ({MAX_MERGED_GLYPHS})"
                    )));
                }
                let bucket_idx = bucket.len();
                bucket.push(canonical);
                self.unique_count += 1;
                ComponentTarget::NonZero(merkle_hash, bucket_idx)
            }
        };

        let result = (target, merkle_hash, height);
        if let Some(slot) = memo.get_mut(usize::from(sub_gid)) {
            *slot = Some(result);
        }
        Ok(result)
    }
}

fn append_merged_glyph(
    glyph: &CanonicalGlyph,
    target_to_gid: &HashMap<([u8; 32], usize), u16>,
    glyf_out: &mut Vec<u8>,
    loca_out: &mut Vec<u8>,
    hmtx_out: &mut Vec<u8>,
) -> Result<()> {
    let offset = u32::try_from(glyf_out.len())
        .map_err(|_| Error::PdfOverlay("merged glyf table exceeds 4 GiB".to_string()))?;
    loca_out.extend_from_slice(&offset.to_be_bytes());
    hmtx_out.extend_from_slice(&glyph.advance.to_be_bytes());
    hmtx_out.extend_from_slice(&glyph.lsb.to_be_bytes());

    if glyph.template_glyf.is_empty() {
        return Ok(());
    }
    if glyph.components.is_empty() {
        glyf_out.extend_from_slice(&glyph.template_glyf);
    } else {
        let mut rewritten = glyph.template_glyf.clone();
        for &(gid_offset, target) in &glyph.components {
            let new_gid = match target {
                ComponentTarget::Notdef => 0_u16,
                ComponentTarget::NonZero(hash, bucket_idx) => target_to_gid
                    .get(&(hash, bucket_idx))
                    .copied()
                    .ok_or_else(|| {
                        Error::PdfOverlay("missing merged composite component gid".to_string())
                    })?,
            };
            let slot = rewritten
                .get_mut(gid_offset..gid_offset + 2)
                .ok_or_else(|| {
                    Error::PdfOverlay("composite gid patch offset out of bounds".to_string())
                })?;
            slot.copy_from_slice(&new_gid.to_be_bytes());
        }
        glyf_out.extend_from_slice(&rewritten);
    }
    while !glyf_out.len().is_multiple_of(4) {
        glyf_out.push(0);
    }
    if glyf_out.len() > MAX_FONT_BYTES {
        return Err(Error::PdfOverlay(format!(
            "merged glyf table exceeds limit ({MAX_FONT_BYTES} bytes)"
        )));
    }
    Ok(())
}

pub fn merge_truetype_subsets(
    subsets: &[&[u8]],
    base_ps_name: &str,
) -> Result<MergedTruetypeSubset> {
    if subsets.len() < 2 {
        return Err(Error::PdfOverlay(
            "merging TrueType subsets requires at least 2 input fonts".to_string(),
        ));
    }
    if subsets.len() > MAX_SUBSET_MERGE_INPUTS {
        return Err(Error::PdfOverlay(format!(
            "cannot merge {} TrueType subsets (maximum is {MAX_SUBSET_MERGE_INPUTS})",
            subsets.len()
        )));
    }
    if base_ps_name.is_empty() {
        return Err(Error::PdfOverlay(
            "base PostScript name must not be empty".to_string(),
        ));
    }

    let span = info_span!(
        "font_subset_merge",
        inputs = subsets.len(),
        glyphs_in = tracing::field::Empty,
        glyphs_out = tracing::field::Empty,
        out_bytes = tracing::field::Empty,
    );
    let _guard = span.enter();

    let mut parsed_inputs = Vec::with_capacity(subsets.len());
    let mut expected_fingerprint: Option<SubsetMergeFingerprint> = None;
    let mut total_glyphs_in = 0_usize;

    for &raw in subsets {
        let parsed = parse_merge_input(raw)?.ok_or_else(|| {
            Error::PdfOverlay(
                "cannot merge TrueType subset with OS/2 fsType no-subsetting flag set".to_string(),
            )
        })?;
        let fingerprint = compute_merge_fingerprint(&parsed);
        if let Some(expected) = expected_fingerprint {
            if fingerprint != expected {
                return Err(Error::PdfOverlay(
                    "cannot merge TrueType subsets with mismatched global font tables".to_string(),
                ));
            }
        } else {
            expected_fingerprint = Some(fingerprint);
        }
        total_glyphs_in = total_glyphs_in.saturating_add(usize::from(parsed.num_glyphs));
        parsed_inputs.push(parsed);
    }

    let mut builder = SubsetMergeBuilder::new();
    let mut per_input_targets: Vec<Vec<ComponentTarget>> = Vec::with_capacity(parsed_inputs.len());

    for input in &parsed_inputs {
        let mut active_stack = BTreeSet::new();
        let mut memo = vec![None; usize::from(input.num_glyphs)];
        let mut targets = Vec::with_capacity(usize::from(input.num_glyphs));
        for sub_gid in 0..input.num_glyphs {
            let (target, _, _) =
                builder.canonicalize_glyph(input, sub_gid, 0, &mut active_stack, &mut memo)?;
            targets.push(target);
        }
        per_input_targets.push(targets);
    }

    let (_, notdef_glyph) = builder
        .notdef
        .ok_or_else(|| Error::PdfOverlay("merged TrueType subset missing .notdef".to_string()))?;

    let merged_num_glyphs_usize = 1_usize.saturating_add(builder.unique_count);
    let merged_num_glyphs = u16::try_from(merged_num_glyphs_usize).map_err(|_| {
        Error::PdfOverlay(format!(
            "merged TrueType subset exceeds maximum glyph count ({MAX_MERGED_GLYPHS})"
        ))
    })?;

    // Assign non-zero merged GIDs in canonical Merkle-hash order so output SFNT
    // bytes and SubsetTag are invariant to input subset ordering and partitioning.
    let mut target_to_gid: HashMap<([u8; 32], usize), u16> =
        HashMap::with_capacity(builder.unique_count);
    let mut ordered_glyphs: Vec<&CanonicalGlyph> = Vec::with_capacity(builder.unique_count);
    let mut next_gid = 1_u16;
    for (hash, bucket) in &builder.unique_buckets {
        for (bucket_idx, glyph) in bucket.iter().enumerate() {
            target_to_gid.insert((*hash, bucket_idx), next_gid);
            ordered_glyphs.push(glyph);
            next_gid = next_gid.wrapping_add(1);
        }
    }
    debug_assert_eq!(ordered_glyphs.len(), builder.unique_count);

    let mut gid_maps: Vec<Vec<Option<u16>>> = Vec::with_capacity(per_input_targets.len());
    for targets in &per_input_targets {
        let mut map = Vec::with_capacity(targets.len());
        for &target in targets {
            let mapped = match target {
                ComponentTarget::Notdef => 0_u16,
                ComponentTarget::NonZero(hash, bucket_idx) => target_to_gid
                    .get(&(hash, bucket_idx))
                    .copied()
                    .ok_or_else(|| {
                        Error::PdfOverlay("missing merged gid mapping for input glyph".to_string())
                    })?,
            };
            map.push(Some(mapped));
        }
        debug_assert_eq!(map.first().copied().flatten(), Some(0));
        gid_maps.push(map);
    }

    let mut glyf_out = Vec::new();
    let mut loca_out = Vec::with_capacity((merged_num_glyphs_usize + 1) * 4);
    let mut hmtx_out = Vec::with_capacity(merged_num_glyphs_usize * 4);

    append_merged_glyph(
        &notdef_glyph,
        &target_to_gid,
        &mut glyf_out,
        &mut loca_out,
        &mut hmtx_out,
    )?;
    for glyph in &ordered_glyphs {
        append_merged_glyph(
            glyph,
            &target_to_gid,
            &mut glyf_out,
            &mut loca_out,
            &mut hmtx_out,
        )?;
    }
    let final_offset = u32::try_from(glyf_out.len())
        .map_err(|_| Error::PdfOverlay("merged glyf table exceeds 4 GiB".to_string()))?;
    loca_out.extend_from_slice(&final_offset.to_be_bytes());
    if glyf_out.is_empty() {
        glyf_out.extend_from_slice(&[0_u8; 4]);
    }
    debug_assert_eq!(loca_out.len(), (merged_num_glyphs_usize + 1) * 4);
    debug_assert_eq!(hmtx_out.len(), merged_num_glyphs_usize * 4);

    let mut cmap_by_cp: BTreeMap<u32, u16> = BTreeMap::new();
    for (input_idx, input) in parsed_inputs.iter().enumerate() {
        for (cp, glyph_id) in input.face.charmap().mappings() {
            let Ok(sub_gid) = u16::try_from(glyph_id.to_u32()) else {
                continue;
            };
            if sub_gid == 0 {
                continue;
            }
            let merged_gid = gid_maps
                .get(input_idx)
                .and_then(|map| map.get(usize::from(sub_gid)))
                .copied()
                .flatten()
                .ok_or_else(|| {
                    Error::PdfOverlay(format!("subset cmap references out-of-range gid {sub_gid}"))
                })?;
            if let Some(&existing) = cmap_by_cp.get(&cp) {
                if existing != merged_gid {
                    return Err(Error::PdfOverlay(format!(
                        "conflicting cmap mapping for U+{cp:04X} while merging TrueType subsets"
                    )));
                }
            } else {
                cmap_by_cp.insert(cp, merged_gid);
            }
        }
    }
    let cmap_out = encode_cmap_mappings(cmap_by_cp.into_iter().collect())?;

    let first = &parsed_inputs[0];
    let mut hhea_out = first.hhea[..HHEA_LEN].to_vec();
    hhea_out[34..36].copy_from_slice(&merged_num_glyphs.to_be_bytes());

    let mut maxp_out = first.maxp[..MAXP_V1_LEN].to_vec();
    maxp_out[4..6].copy_from_slice(&merged_num_glyphs.to_be_bytes());

    let mut head_out = first.head[..HEAD_LEN].to_vec();
    head_out[8..12].copy_from_slice(&0_u32.to_be_bytes());
    head_out[50..52].copy_from_slice(&1_i16.to_be_bytes());

    let post_out = build_post_format_3(first.post);

    let mut tag_hasher = Sha256::new();
    tag_hasher.update(b"pdf-translator-merged-glyph-digest-v1");
    tag_hasher.update(
        u64::try_from(glyf_out.len())
            .unwrap_or(u64::MAX)
            .to_be_bytes(),
    );
    tag_hasher.update(&glyf_out);
    tag_hasher.update(
        u64::try_from(hmtx_out.len())
            .unwrap_or(u64::MAX)
            .to_be_bytes(),
    );
    tag_hasher.update(&hmtx_out);
    let content_digest: [u8; 32] = tag_hasher.finalize().into();
    let tag = SubsetTag::derive_from_digest(base_ps_name, &content_digest);

    let mut tables: Vec<([u8; 4], Vec<u8>)> = vec![
        (*b"OS/2", first.os2.to_vec()),
        (*b"cmap", cmap_out),
        (*b"glyf", glyf_out),
        (*b"head", head_out),
        (*b"hhea", hhea_out),
        (*b"hmtx", hmtx_out),
        (*b"loca", loca_out),
        (*b"maxp", maxp_out),
        (*b"post", post_out),
    ];
    for optional_tag in VERBATIM_OPTIONAL_TABLES {
        if let Some(data) = first.face.table_data(Tag::new(&optional_tag)) {
            tables.push((optional_tag, data.as_bytes().to_vec()));
        }
    }

    let sfnt = assemble_sfnt(tables)?;
    validate_subset_sfnt(&sfnt, merged_num_glyphs)?;

    span.record("glyphs_in", total_glyphs_in);
    span.record("glyphs_out", merged_num_glyphs);
    span.record("out_bytes", sfnt.len());

    Ok(MergedTruetypeSubset {
        bytes: sfnt,
        tag,
        num_glyphs: merged_num_glyphs,
        gid_maps,
    })
}
