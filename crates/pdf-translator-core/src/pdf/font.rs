use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fmt::{self, Write as _};
use std::fs::{File, OpenOptions};
use std::io::{self, Read};
use std::path::Path;
use std::sync::{Arc, LazyLock, OnceLock};

use harfrust::{
    BufferClusterLevel, Direction, Language, Script as OpenTypeScript, ShapeOptions, Shaper,
    ShaperData, UnicodeBuffer,
};
use sha2::{Digest, Sha256};
use skrifa::{
    MetadataProvider,
    charmap::MappingIndex,
    prelude::FontRef,
    raw::{TableProvider, types::Tag},
    string::StringId,
};
use unicode_script::Script;

use super::layout::GlyphUnicode;
use super::subset::{SubsetFont, SubsetOutcome, SubsetTag, subset_truetype_font_with_cmap};
use super::writer::{PdfDict, PdfDoc, PdfStream, PdfVal, flate_compress};
use crate::config::{FontPackConfig, FontPackKind};
use crate::error::{Error, Result};

const NOTO_SERIF: &[u8] = include_bytes!("../../assets/NotoSerif-Regular.ttf");
const NOTO_NASKH_ARABIC: &[u8] = include_bytes!("../../assets/NotoNaskhArabic-Regular.ttf");
const NOTO_SANS_HEBREW: &[u8] = include_bytes!("../../assets/NotoSansHebrew-Regular.ttf");
const NOTO_SANS_SYMBOLS_2: &[u8] = include_bytes!("../../assets/NotoSansSymbols2-Regular.ttf");

const MAX_FONT_PACKS: usize = 8;
const MAX_FONT_FILE_BYTES: u64 = 32 * 1024 * 1024;
const MAX_TOTAL_FONT_BYTES: u64 = 64 * 1024 * 1024;

#[allow(clippy::expect_used)] // Bundled fonts are build-time invariants.
static GLOBAL_FONTS: LazyLock<Arc<FontCollection>> = LazyLock::new(|| {
    Arc::new(FontCollection::new(&[]).expect("failed to parse bundled translation fonts"))
});

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub(super) enum FontId {
    Latin,
    Arabic,
    Hebrew,
    Symbols,
    User(u8),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum ScriptResolution {
    Explicit,
    Inherited,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FontOrigin {
    Bundled,
    UserPack,
}

#[derive(Debug, Clone)]
enum FontBytes {
    Bundled(&'static [u8]),
    User(Arc<[u8]>),
}

impl FontBytes {
    fn as_slice(&self) -> &[u8] {
        match self {
            Self::Bundled(bytes) => bytes,
            Self::User(bytes) => bytes,
        }
    }
}

#[derive(Debug)]
pub struct FontCollection {
    faces: Vec<EmbeddedFont>,
    advertised_languages: BTreeSet<&'static str>,
    render_identity: Option<[u8; 32]>,
}

pub(super) struct ShapingSession<'a> {
    fonts: &'a FontCollection,
    faces: Vec<Option<FontRef<'a>>>,
    shapers: Vec<Option<Shaper<'a>>>,
    buffer: Option<UnicodeBuffer>,
}

impl<'a> ShapingSession<'a> {
    pub(super) fn face(&self, id: FontId) -> &'a EmbeddedFont {
        self.fonts.face(id)
    }

    fn ensure_face(&mut self, idx: usize) -> Result<&FontRef<'a>> {
        if self.faces[idx].is_none() {
            let parsed = FontRef::new(self.fonts.faces[idx].bytes.as_slice()).map_err(|error| {
                Error::PdfOverlay(format!("failed to parse validated font: {error}"))
            })?;
            self.faces[idx] = Some(parsed);
        }
        self.faces[idx]
            .as_ref()
            .ok_or_else(|| Error::PdfOverlay("font face missing after initialization".to_string()))
    }

    fn ensure_shaper(&mut self, idx: usize) -> Result<()> {
        if self.shapers[idx].is_none() {
            let face = self.ensure_face(idx)?.clone();
            let shaper = self.fonts.faces[idx].shaper_data.shaper(&face).build();
            self.shapers[idx] = Some(shaper);
        }
        Ok(())
    }

    pub(super) fn select_font(
        &mut self,
        text: &str,
        script: Script,
        resolution: ScriptResolution,
    ) -> Result<FontId> {
        let count = self.fonts.faces.len();
        for idx in 0..count {
            if !self.fonts.faces[idx].supports_script(script) {
                continue;
            }
            if self.covers_at(idx, text)? {
                return Ok(self.fonts.faces[idx].id);
            }
        }
        if resolution == ScriptResolution::Inherited {
            for idx in 0..count {
                if self.fonts.faces[idx].supports_script(script) {
                    continue;
                }
                if self.covers_at(idx, text)? {
                    return Ok(self.fonts.faces[idx].id);
                }
            }
        }

        let codepoints = text
            .chars()
            .map(|character| format!("U+{:04X}", u32::from(character)))
            .collect::<Vec<_>>()
            .join(" ");
        Err(Error::PdfOverlay(format!(
            "configured translation fonts do not cover grapheme {text:?} ({codepoints}) with complete {} shaping coverage",
            script.full_name()
        )))
    }

    fn covers_at(&mut self, idx: usize, text: &str) -> Result<bool> {
        let font = &self.fonts.faces[idx];
        if text.is_ascii() {
            return Ok(text
                .bytes()
                .all(|byte| (font.ascii_coverage >> byte) & 1 != 0));
        }
        let fonts = self.fonts;
        let face = self.ensure_face(idx)?;
        Ok(fonts.faces[idx].covers_with_face(text, face))
    }

    pub(super) fn shape_prepared(
        &mut self,
        id: FontId,
        text: &str,
        rtl: bool,
        ot_script: OpenTypeScript,
        ot_lang: Option<&Language>,
    ) -> Result<Vec<RawGlyph>> {
        let idx = FontCollection::face_index(id);
        self.ensure_shaper(idx)?;
        let buffer = self.prepare_buffer(text, rtl, ot_script, ot_lang);
        let shaper = self.shapers[idx]
            .as_ref()
            .ok_or_else(|| Error::PdfOverlay("shaper missing after initialization".to_string()))?;
        let glyph_buffer = shaper.shape(buffer, ShapeOptions::default());
        let font = &self.fonts.faces[idx];
        let result = extract_raw_glyphs(font, text, &glyph_buffer);
        self.buffer = Some(glyph_buffer.clear());
        result
    }

    pub(super) fn measure_advance_prepared(
        &mut self,
        id: FontId,
        text: &str,
        rtl: bool,
        ot_script: OpenTypeScript,
        ot_lang: Option<&Language>,
    ) -> Result<i32> {
        let idx = FontCollection::face_index(id);
        self.ensure_shaper(idx)?;
        let buffer = self.prepare_buffer(text, rtl, ot_script, ot_lang);
        let shaper = self.shapers[idx]
            .as_ref()
            .ok_or_else(|| Error::PdfOverlay("shaper missing after initialization".to_string()))?;
        let glyph_buffer = shaper.shape(buffer, ShapeOptions::default());
        let font = &self.fonts.faces[idx];
        let result = sum_glyph_advances(font, text, &glyph_buffer);
        self.buffer = Some(glyph_buffer.clear());
        result
    }

    pub(super) fn shape_run_cluster_advances(
        &mut self,
        id: FontId,
        text: &str,
        rtl: bool,
        ot_script: OpenTypeScript,
        ot_lang: Option<&Language>,
        out: &mut Vec<(usize, i32)>,
    ) -> Result<()> {
        let idx = FontCollection::face_index(id);
        self.ensure_shaper(idx)?;
        let buffer = self.prepare_buffer(text, rtl, ot_script, ot_lang);
        let shaper = self.shapers[idx]
            .as_ref()
            .ok_or_else(|| Error::PdfOverlay("shaper missing after initialization".to_string()))?;
        let glyph_buffer = shaper.shape(buffer, ShapeOptions::default());
        let font = &self.fonts.faces[idx];
        out.clear();
        out.reserve(glyph_buffer.len());
        let mut status = Ok(());
        for (info, position) in glyph_buffer
            .glyph_infos()
            .iter()
            .zip(glyph_buffer.glyph_positions())
        {
            if info.glyph_id == 0 || u16::try_from(info.glyph_id).is_err() {
                status = Err(Error::PdfOverlay(format!(
                    "font {} shaped missing or out-of-range glyph for {text:?}",
                    font.postscript_name
                )));
                break;
            }
            let Ok(cluster) = usize::try_from(info.cluster) else {
                status = Err(Error::PdfOverlay(
                    "shaper cluster index overflow".to_string(),
                ));
                break;
            };
            out.push((cluster, position.x_advance));
        }
        self.buffer = Some(glyph_buffer.clear());
        status
    }

    fn prepare_buffer(
        &mut self,
        text: &str,
        rtl: bool,
        ot_script: OpenTypeScript,
        ot_lang: Option<&Language>,
    ) -> UnicodeBuffer {
        let mut buffer = self.buffer.take().unwrap_or_default();
        buffer.push_str(text);
        buffer.set_direction(if rtl {
            Direction::RightToLeft
        } else {
            Direction::LeftToRight
        });
        buffer.set_script(ot_script);
        if let Some(lang) = ot_lang {
            buffer.set_language(lang.clone());
        }
        buffer.set_cluster_level(BufferClusterLevel::MonotoneGraphemes);
        buffer
    }
}

pub(super) fn parse_open_type_script(script: Script) -> Result<OpenTypeScript> {
    script
        .short_name()
        .parse::<OpenTypeScript>()
        .map_err(|error| Error::PdfOverlay(format!("invalid shaping script: {error}")))
}

pub(super) fn parse_language(language: Option<&str>) -> Option<Language> {
    language.and_then(|value| value.parse::<Language>().ok())
}

fn extract_raw_glyphs(
    font: &EmbeddedFont,
    text: &str,
    glyph_buffer: &harfrust::GlyphBuffer,
) -> Result<Vec<RawGlyph>> {
    glyph_buffer
        .glyph_infos()
        .iter()
        .zip(glyph_buffer.glyph_positions())
        .map(|(info, position)| {
            let gid = u16::try_from(info.glyph_id).map_err(|_| {
                Error::PdfOverlay(format!(
                    "font {} returned out-of-range glyph {}",
                    font.postscript_name, info.glyph_id
                ))
            })?;
            if gid == 0 {
                return Err(Error::PdfOverlay(format!(
                    "font {} shaped missing glyph for {text:?}",
                    font.postscript_name
                )));
            }
            Ok(RawGlyph {
                gid,
                cluster: usize::try_from(info.cluster)
                    .map_err(|_| Error::PdfOverlay("shaper cluster index overflow".to_string()))?,
                x_advance: position.x_advance,
                y_advance: position.y_advance,
                x_offset: position.x_offset,
                y_offset: position.y_offset,
            })
        })
        .collect()
}

fn sum_glyph_advances(
    font: &EmbeddedFont,
    text: &str,
    glyph_buffer: &harfrust::GlyphBuffer,
) -> Result<i32> {
    let mut total_advance = 0_i32;
    for (info, position) in glyph_buffer
        .glyph_infos()
        .iter()
        .zip(glyph_buffer.glyph_positions())
    {
        let gid = u16::try_from(info.glyph_id).map_err(|_| {
            Error::PdfOverlay(format!(
                "font {} returned out-of-range glyph {}",
                font.postscript_name, info.glyph_id
            ))
        })?;
        if gid == 0 {
            return Err(Error::PdfOverlay(format!(
                "font {} shaped missing glyph for {text:?}",
                font.postscript_name
            )));
        }
        total_advance += position.x_advance;
    }
    Ok(total_advance)
}

enum EncodedFontStream {
    FlateCompressed(Arc<[u8]>),
    Raw(Arc<[u8]>),
}

enum FontEmbeddingMode {
    Subsettable,
    FullOnly(EncodedFontStream),
}

pub(super) struct EmbeddedFont {
    id: FontId,
    bytes: FontBytes,
    units_per_em: u16,
    bounding_box: [i16; 4],
    ascender: i16,
    descender: i16,
    capital_height: i16,
    num_glyphs: u16,
    hmtx_advances: Vec<u16>,
    gid_to_codepoints: OnceLock<Vec<(u16, u32)>>,
    ascii_coverage: u128,
    mapping_index: MappingIndex,
    shaper_data: ShaperData,
    embedding_mode: FontEmbeddingMode,
    postscript_name: String,
    family_name: String,
    resource_name: String,
    supported_scripts: Vec<Script>,
}

impl fmt::Debug for EmbeddedFont {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("EmbeddedFont")
            .field("id", &self.id)
            .field("units_per_em", &self.units_per_em)
            .field("num_glyphs", &self.num_glyphs)
            .field("postscript_name", &self.postscript_name)
            .field("resource_name", &self.resource_name)
            .field(
                "subsettable",
                &matches!(self.embedding_mode, FontEmbeddingMode::Subsettable),
            )
            .finish_non_exhaustive()
    }
}

#[derive(Debug, Clone)]
pub(super) struct RawGlyph {
    pub gid: u16,
    pub cluster: usize,
    pub x_advance: i32,
    pub y_advance: i32,
    pub x_offset: i32,
    pub y_offset: i32,
}

#[derive(Debug)]
enum CidSlot {
    Single { unicode: Option<Box<str>>, cid: u16 },
    Multi(Vec<(Option<Box<str>>, u16)>),
}

impl CidSlot {
    fn find(&self, unicode: Option<&str>) -> Option<u16> {
        match self {
            Self::Single { unicode: slot, cid } => (slot.as_deref() == unicode).then_some(*cid),
            Self::Multi(entries) => entries
                .iter()
                .find_map(|(slot, cid)| (slot.as_deref() == unicode).then_some(*cid)),
        }
    }
}

#[derive(Debug)]
struct EncodedGlyph {
    cid: u16,
    gid: u16,
    unicode: Option<Box<str>>,
}

#[derive(Debug)]
pub(super) struct FontEncoding {
    by_gid: HashMap<u16, CidSlot>,
    glyphs: Vec<EncodedGlyph>,
}

struct PackSpec {
    language: &'static str,
    script: Script,
    coverage_probe: &'static str,
    family_name: &'static str,
    pdf_name: &'static str,
}

impl FontPackKind {
    const fn spec(self) -> PackSpec {
        match self {
            Self::NotoCjkSc => PackSpec {
                language: "zh-CN",
                script: Script::Han,
                coverage_probe: "中文汉字，。",
                family_name: "Noto Sans SC",
                pdf_name: "NotoSansSC",
            },
            Self::NotoSansDevanagari => PackSpec {
                language: "hi",
                script: Script::Devanagari,
                coverage_probe: "हिन्दी भाषा",
                family_name: "Noto Sans Devanagari",
                pdf_name: "NotoSansDevanagari",
            },
            Self::NotoSansThai => PackSpec {
                language: "th",
                script: Script::Thai,
                coverage_probe: "ภาษาไทย",
                family_name: "Noto Sans Thai",
                pdf_name: "NotoSansThai",
            },
        }
    }
}

#[cfg(unix)]
fn open_font_no_follow(path: &Path) -> io::Result<File> {
    use std::os::unix::fs::OpenOptionsExt;
    OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW)
        .open(path)
}

#[cfg(not(unix))]
fn open_font_no_follow(path: &Path) -> io::Result<File> {
    OpenOptions::new().read(true).open(path)
}

fn read_user_font(config: &FontPackConfig, total: &mut u64) -> Result<Arc<[u8]>> {
    let label = config.kind.spec().family_name;
    let file = open_font_no_follow(&config.path)
        .map_err(|error| Error::ConfigLoad(format!("cannot open {label} font pack: {error}")))?;
    let metadata = file
        .metadata()
        .map_err(|error| Error::ConfigLoad(format!("cannot inspect {label} font pack: {error}")))?;
    if !metadata.is_file() {
        return Err(Error::ConfigLoad(format!(
            "{label} font pack path is not a regular file"
        )));
    }
    let declared = metadata.len();
    if declared > MAX_FONT_FILE_BYTES {
        return Err(Error::ConfigLoad(format!(
            "{label} font pack exceeds the {} MiB per-file limit",
            MAX_FONT_FILE_BYTES / (1024 * 1024)
        )));
    }
    let remaining = MAX_TOTAL_FONT_BYTES.saturating_sub(*total);
    let limit = MAX_FONT_FILE_BYTES.min(remaining);
    let capacity = usize::try_from(declared.min(limit)).unwrap_or(0);
    let mut bytes = Vec::with_capacity(capacity);
    file.take(limit.saturating_add(1))
        .read_to_end(&mut bytes)
        .map_err(|error| Error::ConfigLoad(format!("cannot read {label} font pack: {error}")))?;
    if u64::try_from(bytes.len()).unwrap_or(u64::MAX) > limit {
        return Err(Error::ConfigLoad(format!(
            "configured font packs exceed the {} MiB total limit",
            MAX_TOTAL_FONT_BYTES / (1024 * 1024)
        )));
    }
    *total = total.saturating_add(u64::try_from(bytes.len()).unwrap_or(u64::MAX));
    Ok(bytes.into())
}

impl FontCollection {
    pub(crate) fn new(configs: &[FontPackConfig]) -> Result<Self> {
        if configs.len() > MAX_FONT_PACKS {
            return Err(Error::ConfigLoad(format!(
                "at most {MAX_FONT_PACKS} optional font packs may be configured"
            )));
        }
        let mut faces = vec![
            EmbeddedFont::new(
                FontId::Latin,
                FontBytes::Bundled(NOTO_SERIF),
                "NotoSerif-Regular".to_string(),
                "Noto Serif".to_string(),
                "FTransLatin".to_string(),
                vec![
                    Script::Latin,
                    Script::Greek,
                    Script::Cyrillic,
                    Script::Common,
                ],
                FontOrigin::Bundled,
            )?,
            EmbeddedFont::new(
                FontId::Arabic,
                FontBytes::Bundled(NOTO_NASKH_ARABIC),
                "NotoNaskhArabic-Regular".to_string(),
                "Noto Naskh Arabic".to_string(),
                "FTransArabic".to_string(),
                vec![Script::Arabic, Script::Common],
                FontOrigin::Bundled,
            )?,
            EmbeddedFont::new(
                FontId::Hebrew,
                FontBytes::Bundled(NOTO_SANS_HEBREW),
                "NotoSansHebrew-Regular".to_string(),
                "Noto Sans Hebrew".to_string(),
                "FTransHebrew".to_string(),
                vec![Script::Hebrew, Script::Common],
                FontOrigin::Bundled,
            )?,
            EmbeddedFont::new(
                FontId::Symbols,
                FontBytes::Bundled(NOTO_SANS_SYMBOLS_2),
                "NotoSansSymbols2-Regular".to_string(),
                "Noto Sans Symbols 2".to_string(),
                "FTransSymbols".to_string(),
                vec![Script::Common],
                FontOrigin::Bundled,
            )?,
        ];
        let mut advertised_languages = BTreeSet::new();
        let mut configured_kinds = HashSet::new();
        let mut total_bytes = 0_u64;
        let mut render_identity = Sha256::new();
        for (index, config) in configs.iter().enumerate() {
            if !configured_kinds.insert(config.kind) {
                return Err(Error::ConfigLoad(format!(
                    "font pack {:?} is configured more than once",
                    config.kind
                )));
            }
            let spec = config.kind.spec();
            let bytes = read_user_font(config, &mut total_bytes)?;
            let digest = Sha256::digest(bytes.as_ref());
            let suffix = digest[..6]
                .iter()
                .fold(String::with_capacity(12), |mut value, byte| {
                    let _ = write!(value, "{byte:02X}");
                    value
                });
            render_identity.update(spec.pdf_name.as_bytes());
            render_identity.update(digest);
            let user_index = u8::try_from(index)
                .map_err(|_| Error::ConfigLoad("too many optional font packs".to_string()))?;
            let font = EmbeddedFont::new(
                FontId::User(user_index),
                FontBytes::User(bytes),
                format!("PDFTranslator-{}-{suffix}", spec.pdf_name),
                spec.family_name.to_string(),
                format!("FTransPack{user_index}_{suffix}"),
                vec![spec.script],
                FontOrigin::UserPack,
            )?;
            if !font.covers(spec.coverage_probe) {
                return Err(Error::ConfigLoad(format!(
                    "{} font pack does not cover the required {} probe text",
                    spec.family_name,
                    spec.script.full_name()
                )));
            }
            font.shape(spec.coverage_probe, false, spec.script, Some(spec.language))
                .map_err(|error| {
                    Error::ConfigLoad(format!(
                        "{} font pack failed its shaping probe: {error}",
                        spec.family_name
                    ))
                })?;
            advertised_languages.insert(spec.language);
            faces.push(font);
        }
        Ok(Self {
            faces,
            advertised_languages,
            render_identity: (!configs.is_empty()).then(|| render_identity.finalize().into()),
        })
    }

    pub(super) fn global_arc() -> Arc<Self> {
        Arc::clone(&GLOBAL_FONTS)
    }

    pub(crate) fn supports_language(&self, language: &str) -> bool {
        self.advertised_languages.contains(language)
    }

    pub(crate) fn advertised_languages(&self) -> impl Iterator<Item = &'static str> + '_ {
        self.advertised_languages.iter().copied()
    }

    pub(crate) const fn render_identity(&self) -> Option<&[u8; 32]> {
        self.render_identity.as_ref()
    }

    pub(super) fn face(&self, id: FontId) -> &EmbeddedFont {
        &self.faces[Self::face_index(id)]
    }

    const fn face_index(id: FontId) -> usize {
        match id {
            FontId::Latin => 0,
            FontId::Arabic => 1,
            FontId::Hebrew => 2,
            FontId::Symbols => 3,
            FontId::User(index) => 4 + index as usize,
        }
    }

    pub(super) fn shaping_session(&self) -> ShapingSession<'_> {
        let count = self.faces.len();
        ShapingSession {
            fonts: self,
            faces: vec![None; count],
            shapers: (0..count).map(|_| None).collect(),
            buffer: Some(UnicodeBuffer::new()),
        }
    }

    pub(super) fn resource_name(&self, id: FontId) -> &str {
        &self.face(id).resource_name
    }

    pub(super) fn encodings_for<'a, I>(glyphs: I) -> Result<BTreeMap<FontId, FontEncoding>>
    where
        I: IntoIterator<Item = (FontId, u16, &'a GlyphUnicode)>,
    {
        let mut grouped: BTreeMap<FontId, BTreeSet<(u16, &'a GlyphUnicode)>> = BTreeMap::new();
        for (font_id, gid, unicode) in glyphs {
            grouped.entry(font_id).or_default().insert((gid, unicode));
        }
        grouped
            .into_iter()
            .map(|(font_id, keys)| {
                if keys.len() > usize::from(u16::MAX) {
                    return Err(Error::PdfOverlay(format!(
                        "font {font_id:?} uses too many shaped CIDs"
                    )));
                }
                let mut by_gid: HashMap<u16, CidSlot> = HashMap::with_capacity(keys.len());
                let mut encoded_glyphs = Vec::with_capacity(keys.len());
                for (index, (gid, unicode)) in keys.into_iter().enumerate() {
                    let cid = u16::try_from(index + 1).map_err(|_| {
                        Error::PdfOverlay("too many shaped glyphs for a PDF CID font".to_string())
                    })?;
                    let unicode_box = unicode.to_boxed_str();
                    let unicode_for_slot = unicode_box.clone();
                    by_gid
                        .entry(gid)
                        .and_modify(|slot| match slot {
                            CidSlot::Single {
                                unicode: existing,
                                cid: existing_cid,
                            } => {
                                let prev = existing.take();
                                let prev_cid = *existing_cid;
                                *slot = CidSlot::Multi(vec![
                                    (prev, prev_cid),
                                    (unicode_for_slot.clone(), cid),
                                ]);
                            }
                            CidSlot::Multi(entries) => {
                                entries.push((unicode_for_slot.clone(), cid));
                            }
                        })
                        .or_insert(CidSlot::Single {
                            unicode: unicode_for_slot,
                            cid,
                        });
                    encoded_glyphs.push(EncodedGlyph {
                        cid,
                        gid,
                        unicode: unicode_box,
                    });
                }
                Ok((
                    font_id,
                    FontEncoding {
                        by_gid,
                        glyphs: encoded_glyphs,
                    },
                ))
            })
            .collect()
    }

    pub(super) fn cid_for(
        encodings: &BTreeMap<FontId, FontEncoding>,
        font_id: FontId,
        gid: u16,
        unicode: Option<&str>,
    ) -> Result<u16> {
        let encoding = encodings
            .get(&font_id)
            .ok_or_else(|| Error::PdfOverlay(format!("no PDF encoding for font {font_id:?}")))?;
        EmbeddedFont::cid_for(encoding, gid, unicode)
    }

    pub(super) fn embed_encodings(
        &self,
        doc: &mut PdfDoc,
        page_id: u32,
        encodings: &BTreeMap<FontId, FontEncoding>,
    ) -> Result<()> {
        for (font_id, encoding) in encodings {
            self.face(*font_id)
                .embed_in_document(doc, page_id, encoding)?;
        }
        Ok(())
    }
}

fn invalid_font(origin: FontOrigin, message: impl Into<String>) -> Error {
    let message = message.into();
    match origin {
        FontOrigin::UserPack => Error::ConfigLoad(format!("invalid optional font pack: {message}")),
        FontOrigin::Bundled => Error::PdfOverlay(format!("invalid bundled font: {message}")),
    }
}

fn has_table(face: &FontRef<'_>, tag: [u8; 4]) -> bool {
    face.table_data(Tag::new(&tag)).is_some()
}

fn precompress_font_bytes(raw: &[u8]) -> EncodedFontStream {
    flate_compress(raw).map_or_else(
        |_| EncodedFontStream::Raw(Arc::from(raw.to_vec())),
        |compressed| EncodedFontStream::FlateCompressed(Arc::from(compressed)),
    )
}

impl EmbeddedFont {
    fn new(
        id: FontId,
        bytes: FontBytes,
        postscript_name: String,
        family_name: String,
        resource_name: String,
        supported_scripts: Vec<Script>,
        origin: FontOrigin,
    ) -> Result<Self> {
        let raw = bytes.as_slice();
        if raw.len() < 12 {
            return Err(invalid_font(origin, "file is truncated"));
        }
        match &raw[..4] {
            b"\0\x01\0\0" | b"true" => {}
            b"ttcf" => {
                return Err(invalid_font(
                    origin,
                    "TrueType/OpenType collections (TTC/OTC) are not supported",
                ));
            }
            b"OTTO" => {
                return Err(invalid_font(
                    origin,
                    "CFF/PostScript outlines are not supported; supply a static TrueType font",
                ));
            }
            b"wOFF" | b"wOF2" => {
                return Err(invalid_font(
                    origin,
                    "compressed web fonts are not supported; supply an unpacked TrueType font",
                ));
            }
            _ => return Err(invalid_font(origin, "unsupported sfnt signature")),
        }
        let face = FontRef::new(raw)
            .map_err(|error| invalid_font(origin, format!("cannot parse sfnt: {error}")))?;
        for required in [
            b"head", b"hhea", b"maxp", b"hmtx", b"cmap", b"glyf", b"loca",
        ] {
            if !has_table(&face, *required) {
                return Err(invalid_font(
                    origin,
                    format!(
                        "required TrueType table {} is missing",
                        String::from_utf8_lossy(required)
                    ),
                ));
            }
        }
        for forbidden in [
            b"fvar", b"gvar", b"CFF ", b"CFF2", b"COLR", b"CPAL", b"CBDT", b"CBLC", b"sbix",
            b"SVG ",
        ] {
            if has_table(&face, *forbidden) {
                return Err(invalid_font(
                    origin,
                    format!(
                        "unsupported variable, CFF, or color table {} is present",
                        String::from_utf8_lossy(forbidden)
                    ),
                ));
            }
        }
        if origin == FontOrigin::UserPack {
            for required in [b"GSUB", b"GPOS"] {
                if !has_table(&face, *required) {
                    return Err(invalid_font(
                        origin,
                        format!(
                            "required shaping table {} is missing",
                            String::from_utf8_lossy(required)
                        ),
                    ));
                }
            }
            let actual_family = face
                .localized_strings(StringId::FAMILY_NAME)
                .english_or_first()
                .map(|name| name.to_string())
                .ok_or_else(|| invalid_font(origin, "font family name is missing"))?;
            if actual_family != family_name {
                return Err(invalid_font(
                    origin,
                    format!("expected family {family_name:?}, found {actual_family:?}"),
                ));
            }
            let subfamily = face
                .localized_strings(StringId::SUBFAMILY_NAME)
                .english_or_first()
                .map(|name| name.to_string())
                .ok_or_else(|| invalid_font(origin, "font subfamily name is missing"))?;
            if subfamily != "Regular" {
                return Err(invalid_font(
                    origin,
                    format!("expected static Regular subfamily, found {subfamily:?}"),
                ));
            }
        }
        let head = face
            .head()
            .map_err(|error| invalid_font(origin, format!("cannot read head metrics: {error}")))?;
        let units_per_em = head.units_per_em();
        if !(16..=16_384).contains(&units_per_em) {
            return Err(invalid_font(
                origin,
                "unitsPerEm is outside the TrueType range",
            ));
        }
        let bounding_box = [head.x_min(), head.y_min(), head.x_max(), head.y_max()];
        if bounding_box[0] >= bounding_box[2] || bounding_box[1] >= bounding_box[3] {
            return Err(invalid_font(
                origin,
                "font bounding box is empty or inverted",
            ));
        }
        let hhea = face.hhea().map_err(|error| {
            invalid_font(origin, format!("cannot read horizontal metrics: {error}"))
        })?;
        let ascender = hhea.ascender().to_i16();
        let descender = hhea.descender().to_i16();
        if ascender <= descender {
            return Err(invalid_font(
                origin,
                "ascender must be greater than descender",
            ));
        }
        let maxp = face
            .maxp()
            .map_err(|error| invalid_font(origin, format!("cannot read glyph count: {error}")))?;
        let num_glyphs = maxp.num_glyphs();
        if num_glyphs < 2 {
            return Err(invalid_font(
                origin,
                "font must contain glyph 0 plus at least one renderable glyph",
            ));
        }
        let hmtx = face
            .hmtx()
            .map_err(|error| invalid_font(origin, format!("cannot read hmtx metrics: {error}")))?;
        let hmtx_advances: Vec<u16> = hmtx
            .h_metrics()
            .iter()
            .map(|metric| metric.advance.get())
            .collect();
        if hmtx_advances.is_empty() {
            return Err(invalid_font(
                origin,
                "hmtx table contains no advance metrics",
            ));
        }
        let os2 = face
            .os2()
            .map_err(|error| invalid_font(origin, format!("OS/2 table is required: {error}")))?;
        if origin == FontOrigin::UserPack
            && (os2.us_weight_class() != 400 || os2.us_width_class() != 5)
        {
            return Err(invalid_font(
                origin,
                "expected a Regular weight (400), normal-width (5) static family face",
            ));
        }
        let fs_type = os2.fs_type();
        if fs_type & 0x0002 != 0 {
            return Err(invalid_font(
                origin,
                "OS/2 fsType forbids embedding (restricted-license embedding bit is set)",
            ));
        }
        if fs_type & 0x0200 != 0 {
            return Err(invalid_font(
                origin,
                "OS/2 fsType permits bitmap embedding only, but PDF output embeds outlines",
            ));
        }
        let capital_height = os2.s_cap_height().unwrap_or(ascender);
        if postscript_name.is_empty()
            || postscript_name.len() > 120
            || !postscript_name
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
        {
            return Err(invalid_font(origin, "unsafe PDF PostScript name"));
        }
        if resource_name.is_empty()
            || resource_name.len() > 127
            || !resource_name
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
        {
            return Err(invalid_font(origin, "unsafe PDF resource name"));
        }

        let mapping_index = MappingIndex::new(&face);
        let charmap = mapping_index.charmap(&face);
        let mut ascii_coverage = 0_u128;
        for code in 0_u8..128 {
            let ch = char::from(code);
            if ch.is_whitespace() || charmap.map(ch).is_some_and(|glyph| glyph.to_u32() != 0) {
                ascii_coverage |= 1_u128 << code;
            }
        }
        let shaper_data = ShaperData::new(&face);
        let embedding_mode = if fs_type & 0x0100 != 0 {
            FontEmbeddingMode::FullOnly(precompress_font_bytes(raw))
        } else {
            FontEmbeddingMode::Subsettable
        };

        Ok(Self {
            id,
            bytes,
            units_per_em,
            bounding_box,
            ascender,
            descender,
            capital_height,
            num_glyphs,
            hmtx_advances,
            gid_to_codepoints: OnceLock::new(),
            ascii_coverage,
            mapping_index,
            shaper_data,
            embedding_mode,
            postscript_name,
            family_name,
            resource_name,
            supported_scripts,
        })
    }

    fn gid_to_codepoints(&self) -> Option<&[(u16, u32)]> {
        let index = self.gid_to_codepoints.get_or_init(|| {
            let Ok(face) = FontRef::new(self.bytes.as_slice()) else {
                return Vec::new();
            };
            let charmap = self.mapping_index.charmap(&face);
            let mut entries: Vec<(u16, u32)> = charmap
                .mappings()
                .filter_map(|(cp, glyph_id)| {
                    u16::try_from(glyph_id.to_u32()).ok().map(|gid| (gid, cp))
                })
                .collect();
            entries.sort_unstable();
            entries
        });
        (!index.is_empty()).then_some(index.as_slice())
    }

    pub(super) fn covers_ascii_str(&self, text: &str) -> bool {
        text.bytes()
            .all(|byte| (self.ascii_coverage >> byte) & 1 != 0)
    }

    pub const fn units_per_em(&self) -> u16 {
        self.units_per_em
    }

    pub const fn ascender(&self) -> i16 {
        self.ascender
    }

    pub const fn descender(&self) -> i16 {
        self.descender
    }

    pub(super) fn glyph_pdf_width_1000(&self, gid: u16) -> Result<i64> {
        self.glyph_width(gid).map(|width| self.scale_width(width))
    }

    fn supports_script(&self, script: Script) -> bool {
        self.supported_scripts.contains(&script)
    }

    fn covers(&self, text: &str) -> bool {
        if text.is_ascii() {
            return text
                .bytes()
                .all(|byte| (self.ascii_coverage >> byte) & 1 != 0);
        }
        let Ok(face) = FontRef::new(self.bytes.as_slice()) else {
            return false;
        };
        self.covers_with_face(text, &face)
    }

    fn covers_with_face(&self, text: &str, face: &FontRef<'_>) -> bool {
        if text.is_ascii() {
            return text
                .bytes()
                .all(|byte| (self.ascii_coverage >> byte) & 1 != 0);
        }
        let charmap = self.mapping_index.charmap(face);
        text.chars().all(|character| {
            character.is_whitespace()
                || matches!(
                    character,
                    '\u{200c}'
                        | '\u{200d}'
                        | '\u{2060}'
                        | '\u{feff}'
                        | '\u{fe00}'..='\u{fe0f}'
                        | '\u{e0100}'..='\u{e01ef}'
                )
                || charmap
                    .map(character)
                    .is_some_and(|glyph| glyph.to_u32() != 0)
        })
    }

    fn shape(
        &self,
        text: &str,
        rtl: bool,
        script: Script,
        language: Option<&str>,
    ) -> Result<Vec<RawGlyph>> {
        let face = FontRef::new(self.bytes.as_slice()).map_err(|error| {
            Error::PdfOverlay(format!("failed to parse validated font: {error}"))
        })?;
        let shaper = self.shaper_data.shaper(&face).build();
        let ot_script = parse_open_type_script(script)?;
        let ot_lang = parse_language(language);
        let mut buffer = UnicodeBuffer::new();
        buffer.push_str(text);
        buffer.set_direction(if rtl {
            Direction::RightToLeft
        } else {
            Direction::LeftToRight
        });
        buffer.set_script(ot_script);
        if let Some(lang) = ot_lang {
            buffer.set_language(lang);
        }
        buffer.set_cluster_level(BufferClusterLevel::MonotoneGraphemes);
        let glyph_buffer = shaper.shape(buffer, ShapeOptions::default());
        extract_raw_glyphs(self, text, &glyph_buffer)
    }

    pub(super) fn cid_for(encoding: &FontEncoding, gid: u16, unicode: Option<&str>) -> Result<u16> {
        encoding
            .by_gid
            .get(&gid)
            .and_then(|slot| slot.find(unicode))
            .ok_or_else(|| Error::PdfOverlay(format!("no CID assigned for shaped glyph {gid}")))
    }

    fn glyph_width(&self, glyph_id: u16) -> Result<u16> {
        if glyph_id >= self.num_glyphs {
            return Err(Error::PdfOverlay(format!(
                "font {}: shaped glyph id {glyph_id} is outside the font's {} glyphs",
                self.postscript_name, self.num_glyphs
            )));
        }
        self.hmtx_advances
            .get(usize::from(glyph_id))
            .or_else(|| self.hmtx_advances.last())
            .copied()
            .ok_or_else(|| {
                Error::PdfOverlay(format!(
                    "font {}: hmtx has no advance entry for gid {glyph_id}",
                    self.postscript_name
                ))
            })
    }

    fn embed_in_document(
        &self,
        doc: &mut PdfDoc,
        page_id: u32,
        encoding: &FontEncoding,
    ) -> Result<()> {
        let used_gids: BTreeSet<u16> = encoding.glyphs.iter().map(|glyph| glyph.gid).collect();
        let (font_name, font_file_id, cid_to_gid_id) = match &self.embedding_mode {
            FontEmbeddingMode::Subsettable => {
                match subset_truetype_font_with_cmap(
                    self.bytes.as_slice(),
                    &used_gids,
                    self.gid_to_codepoints(),
                )? {
                    SubsetOutcome::Subsetted(subset) => {
                        let tag = SubsetTag::derive(&self.family_name, &used_gids);
                        let prefixed_name = tag.prefixed_font_name(&self.postscript_name);
                        let font_file_id = Self::create_subset_font_file(doc, subset.bytes())?;
                        let cid_to_gid_id =
                            Self::create_remapped_cid_to_gid_map(doc, encoding, &subset)?;
                        (prefixed_name, font_file_id, cid_to_gid_id)
                    }
                    SubsetOutcome::FullEmbeddingRequired => {
                        let encoded = precompress_font_bytes(self.bytes.as_slice());
                        let font_file_id = Self::create_precompressed_font_file(
                            doc,
                            self.bytes.as_slice().len(),
                            &encoded,
                        )?;
                        let cid_to_gid_id = Self::create_cid_to_gid_map(doc, encoding)?;
                        (self.postscript_name.clone(), font_file_id, cid_to_gid_id)
                    }
                }
            }
            FontEmbeddingMode::FullOnly(encoded) => {
                let font_file_id = Self::create_precompressed_font_file(
                    doc,
                    self.bytes.as_slice().len(),
                    encoded,
                )?;
                let cid_to_gid_id = Self::create_cid_to_gid_map(doc, encoding)?;
                (self.postscript_name.clone(), font_file_id, cid_to_gid_id)
            }
        };
        let font_descriptor_id = self.create_font_descriptor(doc, font_file_id, &font_name)?;
        let cid_font_id =
            self.create_cid_font(doc, font_descriptor_id, cid_to_gid_id, encoding, &font_name)?;
        let to_unicode_id = Self::create_to_unicode_cmap(doc, encoding)?;
        let type0_font_id = Self::create_type0_font(doc, cid_font_id, to_unicode_id, &font_name)?;
        Self::add_font_to_page(doc, page_id, &self.resource_name, type0_font_id)
    }

    fn create_subset_font_file(doc: &mut PdfDoc, raw_bytes: &[u8]) -> Result<u32> {
        let mut dictionary = PdfDict::new();
        dictionary.set(
            b"Length1",
            PdfVal::Int(i64::try_from(raw_bytes.len()).unwrap_or(i64::MAX)),
        );
        doc.add_object(PdfVal::Stream(PdfStream::compressed(dictionary, raw_bytes)))
    }

    fn create_precompressed_font_file(
        doc: &mut PdfDoc,
        raw_len: usize,
        encoded: &EncodedFontStream,
    ) -> Result<u32> {
        let mut dictionary = PdfDict::new();
        dictionary.set(
            b"Length1",
            PdfVal::Int(i64::try_from(raw_len).unwrap_or(i64::MAX)),
        );
        let stream = match encoded {
            EncodedFontStream::FlateCompressed(data) => {
                dictionary.set(b"Filter", PdfVal::name(b"FlateDecode"));
                PdfStream::raw(dictionary, data.to_vec())
            }
            EncodedFontStream::Raw(data) => PdfStream::new(dictionary, data.to_vec()),
        };
        doc.add_object(PdfVal::Stream(stream))
    }

    fn create_font_descriptor(
        &self,
        doc: &mut PdfDoc,
        font_file_id: u32,
        font_name: &str,
    ) -> Result<u32> {
        let [x_min, y_min, x_max, y_max] = self.bounding_box;
        let dictionary = PdfDict::from_iter([
            (b"Type".as_slice(), PdfVal::name(b"FontDescriptor")),
            (b"FontName".as_slice(), PdfVal::name(font_name.as_bytes())),
            (
                b"FontFamily".as_slice(),
                PdfVal::lit_str(self.family_name.as_bytes()),
            ),
            (b"Flags".as_slice(), PdfVal::Int(32)),
            (
                b"FontBBox".as_slice(),
                PdfVal::Array(vec![
                    PdfVal::Int(i64::from(x_min)),
                    PdfVal::Int(i64::from(y_min)),
                    PdfVal::Int(i64::from(x_max)),
                    PdfVal::Int(i64::from(y_max)),
                ]),
            ),
            (b"ItalicAngle".as_slice(), PdfVal::Int(0)),
            (b"Ascent".as_slice(), PdfVal::Int(i64::from(self.ascender))),
            (
                b"Descent".as_slice(),
                PdfVal::Int(i64::from(self.descender)),
            ),
            (
                b"CapHeight".as_slice(),
                PdfVal::Int(i64::from(self.capital_height)),
            ),
            (b"StemV".as_slice(), PdfVal::Int(90)),
            (b"FontFile2".as_slice(), PdfVal::Ref(font_file_id)),
        ]);
        doc.add_object(PdfVal::Dict(dictionary))
    }

    fn scale_width(&self, width: u16) -> i64 {
        (i64::from(width) * 1000) / i64::from(self.units_per_em)
    }

    fn create_cid_font(
        &self,
        doc: &mut PdfDoc,
        descriptor_id: u32,
        cid_to_gid_id: u32,
        encoding: &FontEncoding,
        font_name: &str,
    ) -> Result<u32> {
        // Per-CID PDF W entries store static hmtx advances for viewer selection
        // and TJ cursor accounting while GPOS adjustments are emitted explicitly.
        let widths = encoding
            .glyphs
            .iter()
            .map(|glyph| {
                self.glyph_width(glyph.gid)
                    .map(|width| PdfVal::Int(self.scale_width(width)))
            })
            .collect::<Result<Vec<_>>>()?;
        let dictionary = PdfDict::from_iter([
            (b"Type".as_slice(), PdfVal::name(b"Font")),
            (b"Subtype".as_slice(), PdfVal::name(b"CIDFontType2")),
            (b"BaseFont".as_slice(), PdfVal::name(font_name.as_bytes())),
            (
                b"CIDSystemInfo".as_slice(),
                PdfVal::Dict(PdfDict::from_iter([
                    (b"Registry".as_slice(), PdfVal::lit_str(b"Adobe")),
                    (b"Ordering".as_slice(), PdfVal::lit_str(b"Identity")),
                    (b"Supplement".as_slice(), PdfVal::Int(0)),
                ])),
            ),
            (b"FontDescriptor".as_slice(), PdfVal::Ref(descriptor_id)),
            (b"DW".as_slice(), PdfVal::Int(1000)),
            (
                b"W".as_slice(),
                PdfVal::Array(vec![PdfVal::Int(1), PdfVal::Array(widths)]),
            ),
            (b"CIDToGIDMap".as_slice(), PdfVal::Ref(cid_to_gid_id)),
        ]);
        doc.add_object(PdfVal::Dict(dictionary))
    }

    fn create_remapped_cid_to_gid_map(
        doc: &mut PdfDoc,
        encoding: &FontEncoding,
        subset: &SubsetFont,
    ) -> Result<u32> {
        let mut map = vec![0_u8; (encoding.glyphs.len() + 1) * 2];
        for glyph in &encoding.glyphs {
            let remapped_gid = subset.remap_gid(glyph.gid).ok_or_else(|| {
                Error::PdfOverlay(format!(
                    "subset missing remapped glyph id for original gid {}",
                    glyph.gid
                ))
            })?;
            let offset = usize::from(glyph.cid) * 2;
            map[offset..offset + 2].copy_from_slice(&remapped_gid.to_be_bytes());
        }
        doc.add_object(PdfVal::Stream(PdfStream::compressed(PdfDict::new(), &map)))
    }

    fn create_cid_to_gid_map(doc: &mut PdfDoc, encoding: &FontEncoding) -> Result<u32> {
        let mut map = vec![0_u8; (encoding.glyphs.len() + 1) * 2];
        for glyph in &encoding.glyphs {
            let offset = usize::from(glyph.cid) * 2;
            map[offset..offset + 2].copy_from_slice(&glyph.gid.to_be_bytes());
        }
        doc.add_object(PdfVal::Stream(PdfStream::compressed(PdfDict::new(), &map)))
    }

    fn create_to_unicode_cmap(doc: &mut PdfDoc, encoding: &FontEncoding) -> Result<u32> {
        let mut cmap = String::from(
            "/CIDInit /ProcSet findresource begin\n12 dict begin\nbegincmap\n\
             /CIDSystemInfo << /Registry (Adobe) /Ordering (UCS) /Supplement 0 >> def\n\
             /CMapName /Adobe-Identity-UCS def\n/CMapType 2 def\n\
             1 begincodespacerange\n<0000> <FFFF>\nendcodespacerange\n",
        );
        let mappings: Vec<_> = encoding
            .glyphs
            .iter()
            .filter_map(|glyph| glyph.unicode.as_deref().map(|text| (glyph.cid, text)))
            .collect();
        for chunk in mappings.chunks(100) {
            let _ = writeln!(cmap, "{} beginbfchar", chunk.len());
            for (cid, text) in chunk {
                let _ = write!(cmap, "<{cid:04X}> <");
                for unit in text.encode_utf16() {
                    let _ = write!(cmap, "{unit:04X}");
                }
                cmap.push_str(">\n");
            }
            cmap.push_str("endbfchar\n");
        }
        cmap.push_str("endcmap\nCMapName currentdict /CMap defineresource pop\nend\nend");
        doc.add_object(PdfVal::Stream(PdfStream::compressed(
            PdfDict::new(),
            cmap.as_bytes(),
        )))
    }

    fn create_type0_font(
        doc: &mut PdfDoc,
        cid_font_id: u32,
        to_unicode_id: u32,
        font_name: &str,
    ) -> Result<u32> {
        doc.add_object(PdfVal::Dict(PdfDict::from_iter([
            (b"Type".as_slice(), PdfVal::name(b"Font")),
            (b"Subtype".as_slice(), PdfVal::name(b"Type0")),
            (b"BaseFont".as_slice(), PdfVal::name(font_name.as_bytes())),
            (b"Encoding".as_slice(), PdfVal::name(b"Identity-H")),
            (
                b"DescendantFonts".as_slice(),
                PdfVal::Array(vec![PdfVal::Ref(cid_font_id)]),
            ),
            (b"ToUnicode".as_slice(), PdfVal::Ref(to_unicode_id)),
        ])))
    }

    fn add_font_to_page(
        doc: &mut PdfDoc,
        page_id: u32,
        resource_name: &str,
        font_id: u32,
    ) -> Result<()> {
        let mut resources = Self::resolve_resources(doc, page_id)?;
        let mut fonts = match resources.get(b"Font") {
            Some(object) => match doc.resolve_val(object, "Resources Font")? {
                PdfVal::Dict(dictionary) => dictionary.clone(),
                PdfVal::Null => PdfDict::new(),
                _ => {
                    return Err(Error::PdfStructure(
                        "Resources Font is not a dictionary".to_string(),
                    ));
                }
            },
            None => PdfDict::new(),
        };
        fonts.set(resource_name.as_bytes(), PdfVal::Ref(font_id));
        resources.set(b"Font", PdfVal::Dict(fonts));

        let resolved_page_id = doc.resolve_indirect_id(page_id, "Page")?;
        let page = doc.get_mut(resolved_page_id).ok_or_else(|| {
            Error::PdfStructure(format!("failed to get page ({resolved_page_id}, 0)"))
        })?;
        let PdfVal::Dict(page) = page else {
            return Err(Error::PdfStructure(
                "page object is not a dictionary".to_string(),
            ));
        };
        page.set(b"Resources", PdfVal::Dict(resources));
        Ok(())
    }

    fn resolve_resources(doc: &PdfDoc, page_id: u32) -> Result<PdfDict> {
        let page = doc.resolve_object(page_id, "Page")?;
        let PdfVal::Dict(page) = page else {
            return Err(Error::PdfStructure(
                "page object is not a dictionary".to_string(),
            ));
        };
        match page.get(b"Resources") {
            Some(resources) => match doc.resolve_val(resources, "Resources")? {
                PdfVal::Dict(dictionary) => Ok(dictionary.clone()),
                PdfVal::Null => Ok(PdfDict::new()),
                _ => Err(Error::PdfStructure(
                    "Page Resources is not a dictionary".to_string(),
                )),
            },
            None => Ok(PdfDict::new()),
        }
    }
}
