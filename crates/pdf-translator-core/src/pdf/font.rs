//! Embedded OpenType fonts, cached HarfRust shaping tables, and shaped-glyph
//! PDF CID encodings.

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::fmt::{self, Write as _};
use std::fs::File;
use std::io::Read;
use std::sync::{Arc, LazyLock};

use harfrust::{
    BufferClusterLevel, Direction, Language, Script as OpenTypeScript, ShapeOptions, Shaper,
    ShaperData, UnicodeBuffer,
};
use lopdf::{Document, Object, ObjectId, Stream};
use sha2::{Digest, Sha256};
use skrifa::{
    MetadataProvider,
    charmap::MappingIndex,
    prelude::FontRef,
    raw::{TableProvider, types::Tag},
    string::StringId,
};
use unicode_script::Script;

use super::subset::{SubsetFont, SubsetOutcome, SubsetTag, subset_truetype_font};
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

/// Per-page shaping context caching parsed `FontRef`s and built HarfRust
/// `Shaper`s across all layout/wrapping probes.
pub(super) struct ShapingSession<'a> {
    fonts: &'a FontCollection,
    faces: Vec<FontRef<'a>>,
    shapers: Vec<Shaper<'a>>,
}

impl<'a> ShapingSession<'a> {
    pub(super) fn face(&self, id: FontId) -> &'a EmbeddedFont {
        self.fonts.face(id)
    }

    pub(super) fn select_font(
        &self,
        text: &str,
        script: Script,
        explicit_script: bool,
    ) -> Result<FontId> {
        let all = self.fonts.faces.iter().enumerate();
        let matching_script = all.clone().filter(|(_, font)| font.supports_script(script));
        let common_fallback =
            all.filter(|(_, font)| !explicit_script && !font.supports_script(script));
        if let Some((_, font)) = matching_script
            .chain(common_fallback)
            .find(|&(idx, font)| font.covers_with_face(text, &self.faces[idx]))
        {
            return Ok(font.id);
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

    pub(super) fn shape(
        &self,
        id: FontId,
        text: &str,
        rtl: bool,
        script: Script,
        language: Option<&str>,
    ) -> Result<Vec<RawGlyph>> {
        let idx = FontCollection::face_index(id);
        self.fonts.faces[idx].shape_with_shaper(&self.shapers[idx], text, rtl, script, language)
    }

    pub(super) fn measure_advance(
        &self,
        id: FontId,
        text: &str,
        rtl: bool,
        script: Script,
        language: Option<&str>,
    ) -> Result<i32> {
        let idx = FontCollection::face_index(id);
        self.fonts.faces[idx].measure_advance_with_shaper(
            &self.shapers[idx],
            text,
            rtl,
            script,
            language,
        )
    }
}

enum FontEmbeddingMode {
    Subsettable,
    FullOnly {
        compressed_stream: Arc<[u8]>,
        stream_is_compressed: bool,
    },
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

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
struct GlyphKey {
    gid: u16,
    unicode: Option<String>,
}

#[derive(Debug)]
struct EncodedGlyph {
    cid: u16,
    gid: u16,
    unicode: Option<String>,
}

#[derive(Debug)]
pub(super) struct FontEncoding {
    by_glyph: BTreeMap<GlyphKey, u16>,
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

fn read_user_font(config: &FontPackConfig, total: &mut u64) -> Result<Arc<[u8]>> {
    let label = config.kind.spec().family_name;
    let file = File::open(&config.path)
        .map_err(|error| Error::ConfigLoad(format!("cannot open {label} font pack: {error}")))?;
    let declared = file
        .metadata()
        .map_err(|error| Error::ConfigLoad(format!("cannot inspect {label} font pack: {error}")))?
        .len();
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
                false,
            )?,
            EmbeddedFont::new(
                FontId::Arabic,
                FontBytes::Bundled(NOTO_NASKH_ARABIC),
                "NotoNaskhArabic-Regular".to_string(),
                "Noto Naskh Arabic".to_string(),
                "FTransArabic".to_string(),
                vec![Script::Arabic, Script::Common],
                false,
            )?,
            EmbeddedFont::new(
                FontId::Hebrew,
                FontBytes::Bundled(NOTO_SANS_HEBREW),
                "NotoSansHebrew-Regular".to_string(),
                "Noto Sans Hebrew".to_string(),
                "FTransHebrew".to_string(),
                vec![Script::Hebrew, Script::Common],
                false,
            )?,
            EmbeddedFont::new(
                FontId::Symbols,
                FontBytes::Bundled(NOTO_SANS_SYMBOLS_2),
                "NotoSansSymbols2-Regular".to_string(),
                "Noto Sans Symbols 2".to_string(),
                "FTransSymbols".to_string(),
                vec![Script::Common],
                false,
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
                true,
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

    pub(super) fn shaping_session(&self) -> Result<ShapingSession<'_>> {
        let mut faces = Vec::with_capacity(self.faces.len());
        let mut shapers = Vec::with_capacity(self.faces.len());
        for font in &self.faces {
            let face = FontRef::new(font.bytes.as_slice()).map_err(|error| {
                Error::PdfOverlay(format!("failed to parse validated font: {error}"))
            })?;
            let shaper = font.shaper_data.shaper(&face).build();
            faces.push(face);
            shapers.push(shaper);
        }
        Ok(ShapingSession {
            fonts: self,
            faces,
            shapers,
        })
    }

    pub(super) fn resource_name(&self, id: FontId) -> &str {
        &self.face(id).resource_name
    }

    pub(super) fn encodings_for<'a, I>(glyphs: I) -> Result<BTreeMap<FontId, FontEncoding>>
    where
        I: IntoIterator<Item = (FontId, u16, Option<&'a str>)>,
    {
        let mut grouped: BTreeMap<FontId, BTreeSet<GlyphKey>> = BTreeMap::new();
        for (font_id, gid, unicode) in glyphs {
            grouped.entry(font_id).or_default().insert(GlyphKey {
                gid,
                unicode: unicode.map(ToOwned::to_owned),
            });
        }
        grouped
            .into_iter()
            .map(|(font_id, keys)| {
                if keys.len() > usize::from(u16::MAX) {
                    return Err(Error::PdfOverlay(format!(
                        "font {font_id:?} uses too many shaped CIDs"
                    )));
                }
                let mut by_glyph = BTreeMap::new();
                let mut glyphs = Vec::with_capacity(keys.len());
                for (index, key) in keys.into_iter().enumerate() {
                    let cid = u16::try_from(index + 1).map_err(|_| {
                        Error::PdfOverlay("too many shaped glyphs for a PDF CID font".to_string())
                    })?;
                    by_glyph.insert(key.clone(), cid);
                    glyphs.push(EncodedGlyph {
                        cid,
                        gid: key.gid,
                        unicode: key.unicode,
                    });
                }
                Ok((font_id, FontEncoding { by_glyph, glyphs }))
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
        doc: &mut Document,
        page_id: ObjectId,
        encodings: &BTreeMap<FontId, FontEncoding>,
    ) -> Result<()> {
        for (font_id, encoding) in encodings {
            self.face(*font_id)
                .embed_in_document(doc, page_id, encoding)?;
        }
        Ok(())
    }
}

fn invalid_font(user: bool, message: impl Into<String>) -> Error {
    let message = message.into();
    if user {
        Error::ConfigLoad(format!("invalid optional font pack: {message}"))
    } else {
        Error::PdfOverlay(format!("invalid bundled font: {message}"))
    }
}

fn has_table(face: &FontRef<'_>, tag: [u8; 4]) -> bool {
    face.table_data(Tag::new(&tag)).is_some()
}

fn precompress_font_bytes(raw: &[u8]) -> (Arc<[u8]>, bool) {
    let mut stream = Stream::new(lopdf::Dictionary::new(), raw.to_vec());
    if stream.compress().is_ok() && stream.dict.get(b"Filter").is_ok() {
        (Arc::from(stream.content), true)
    } else {
        (Arc::from(raw.to_vec()), false)
    }
}

impl EmbeddedFont {
    fn new(
        id: FontId,
        bytes: FontBytes,
        postscript_name: String,
        family_name: String,
        resource_name: String,
        supported_scripts: Vec<Script>,
        user: bool,
    ) -> Result<Self> {
        let raw = bytes.as_slice();
        if raw.len() < 12 {
            return Err(invalid_font(user, "file is truncated"));
        }
        match &raw[..4] {
            b"\0\x01\0\0" | b"true" => {}
            b"ttcf" => {
                return Err(invalid_font(
                    user,
                    "TrueType/OpenType collections (TTC/OTC) are not supported",
                ));
            }
            b"OTTO" => {
                return Err(invalid_font(
                    user,
                    "CFF/PostScript outlines are not supported; supply a static TrueType font",
                ));
            }
            b"wOFF" | b"wOF2" => {
                return Err(invalid_font(
                    user,
                    "compressed web fonts are not supported; supply an unpacked TrueType font",
                ));
            }
            _ => return Err(invalid_font(user, "unsupported sfnt signature")),
        }
        let face = FontRef::new(raw)
            .map_err(|error| invalid_font(user, format!("cannot parse sfnt: {error}")))?;
        for required in [
            b"head", b"hhea", b"maxp", b"hmtx", b"cmap", b"glyf", b"loca",
        ] {
            if !has_table(&face, *required) {
                return Err(invalid_font(
                    user,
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
                    user,
                    format!(
                        "unsupported variable, CFF, or color table {} is present",
                        String::from_utf8_lossy(forbidden)
                    ),
                ));
            }
        }
        if user {
            for required in [b"GSUB", b"GPOS"] {
                if !has_table(&face, *required) {
                    return Err(invalid_font(
                        true,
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
                .ok_or_else(|| invalid_font(true, "font family name is missing"))?;
            if actual_family != family_name {
                return Err(invalid_font(
                    true,
                    format!("expected family {family_name:?}, found {actual_family:?}"),
                ));
            }
            let subfamily = face
                .localized_strings(StringId::SUBFAMILY_NAME)
                .english_or_first()
                .map(|name| name.to_string())
                .ok_or_else(|| invalid_font(true, "font subfamily name is missing"))?;
            if subfamily != "Regular" {
                return Err(invalid_font(
                    true,
                    format!("expected static Regular subfamily, found {subfamily:?}"),
                ));
            }
        }
        let head = face
            .head()
            .map_err(|error| invalid_font(user, format!("cannot read head metrics: {error}")))?;
        let units_per_em = head.units_per_em();
        if !(16..=16_384).contains(&units_per_em) {
            return Err(invalid_font(
                user,
                "unitsPerEm is outside the TrueType range",
            ));
        }
        let bounding_box = [head.x_min(), head.y_min(), head.x_max(), head.y_max()];
        if bounding_box[0] >= bounding_box[2] || bounding_box[1] >= bounding_box[3] {
            return Err(invalid_font(user, "font bounding box is empty or inverted"));
        }
        let hhea = face.hhea().map_err(|error| {
            invalid_font(user, format!("cannot read horizontal metrics: {error}"))
        })?;
        let ascender = hhea.ascender().to_i16();
        let descender = hhea.descender().to_i16();
        if ascender <= descender {
            return Err(invalid_font(
                user,
                "ascender must be greater than descender",
            ));
        }
        let maxp = face
            .maxp()
            .map_err(|error| invalid_font(user, format!("cannot read glyph count: {error}")))?;
        let num_glyphs = maxp.num_glyphs();
        if num_glyphs < 2 {
            return Err(invalid_font(
                user,
                "font must contain glyph 0 plus at least one renderable glyph",
            ));
        }
        let hmtx = face
            .hmtx()
            .map_err(|error| invalid_font(user, format!("cannot read hmtx metrics: {error}")))?;
        let hmtx_advances: Vec<u16> = hmtx
            .h_metrics()
            .iter()
            .map(|metric| metric.advance.get())
            .collect();
        if hmtx_advances.is_empty() {
            return Err(invalid_font(user, "hmtx table contains no advance metrics"));
        }
        let os2 = face
            .os2()
            .map_err(|error| invalid_font(user, format!("OS/2 table is required: {error}")))?;
        if user && (os2.us_weight_class() != 400 || os2.us_width_class() != 5) {
            return Err(invalid_font(
                true,
                "expected a Regular weight (400), normal-width (5) static family face",
            ));
        }
        let fs_type = os2.fs_type();
        if fs_type & 0x0002 != 0 {
            return Err(invalid_font(
                user,
                "OS/2 fsType forbids embedding (restricted-license embedding bit is set)",
            ));
        }
        if fs_type & 0x0200 != 0 {
            return Err(invalid_font(
                user,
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
            return Err(invalid_font(user, "unsafe PDF PostScript name"));
        }
        if resource_name.is_empty()
            || resource_name.len() > 127
            || !resource_name
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
        {
            return Err(invalid_font(user, "unsafe PDF resource name"));
        }

        // Precompute cmap subtable index, ASCII coverage mask, and HarfRust
        // GSUB/GPOS shaping caches once at load time. Only pre-compress the
        // full TTF stream when OS/2 fsType forbids subsetting (bit 0x0100).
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
            let (compressed_stream, stream_is_compressed) = precompress_font_bytes(raw);
            FontEmbeddingMode::FullOnly {
                compressed_stream,
                stream_is_compressed,
            }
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

    pub const fn units_per_em(&self) -> u16 {
        self.units_per_em
    }

    pub const fn ascender(&self) -> i16 {
        self.ascender
    }

    pub const fn descender(&self) -> i16 {
        self.descender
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

    fn build_buffer(
        text: &str,
        rtl: bool,
        script: Script,
        language: Option<&str>,
    ) -> Result<UnicodeBuffer> {
        let mut buffer = UnicodeBuffer::new();
        buffer.push_str(text);
        buffer.set_direction(if rtl {
            Direction::RightToLeft
        } else {
            Direction::LeftToRight
        });
        let open_type_script = script
            .short_name()
            .parse::<OpenTypeScript>()
            .map_err(|error| Error::PdfOverlay(format!("invalid shaping script: {error}")))?;
        buffer.set_script(open_type_script);
        if let Some(language) = language.and_then(|value| value.parse::<Language>().ok()) {
            buffer.set_language(language);
        }
        buffer.set_cluster_level(BufferClusterLevel::MonotoneGraphemes);
        Ok(buffer)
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
        self.shape_with_shaper(&shaper, text, rtl, script, language)
    }

    fn shape_with_shaper(
        &self,
        shaper: &Shaper<'_>,
        text: &str,
        rtl: bool,
        script: Script,
        language: Option<&str>,
    ) -> Result<Vec<RawGlyph>> {
        let buffer = Self::build_buffer(text, rtl, script, language)?;
        let glyph_buffer = shaper.shape(buffer, ShapeOptions::default());
        glyph_buffer
            .glyph_infos()
            .iter()
            .zip(glyph_buffer.glyph_positions())
            .map(|(info, position)| {
                let gid = u16::try_from(info.glyph_id).map_err(|_| {
                    Error::PdfOverlay(format!(
                        "font {} returned out-of-range glyph {}",
                        self.postscript_name, info.glyph_id
                    ))
                })?;
                if gid == 0 {
                    return Err(Error::PdfOverlay(format!(
                        "font {} shaped missing glyph for {text:?}",
                        self.postscript_name
                    )));
                }
                Ok(RawGlyph {
                    gid,
                    cluster: usize::try_from(info.cluster).map_err(|_| {
                        Error::PdfOverlay("shaper cluster index overflow".to_string())
                    })?,
                    x_advance: position.x_advance,
                    y_advance: position.y_advance,
                    x_offset: position.x_offset,
                    y_offset: position.y_offset,
                })
            })
            .collect()
    }

    fn measure_advance_with_shaper(
        &self,
        shaper: &Shaper<'_>,
        text: &str,
        rtl: bool,
        script: Script,
        language: Option<&str>,
    ) -> Result<i32> {
        let buffer = Self::build_buffer(text, rtl, script, language)?;
        let glyph_buffer = shaper.shape(buffer, ShapeOptions::default());
        let mut total_advance = 0_i32;
        for (info, position) in glyph_buffer
            .glyph_infos()
            .iter()
            .zip(glyph_buffer.glyph_positions())
        {
            let gid = u16::try_from(info.glyph_id).map_err(|_| {
                Error::PdfOverlay(format!(
                    "font {} returned out-of-range glyph {}",
                    self.postscript_name, info.glyph_id
                ))
            })?;
            if gid == 0 {
                return Err(Error::PdfOverlay(format!(
                    "font {} shaped missing glyph for {text:?}",
                    self.postscript_name
                )));
            }
            total_advance += position.x_advance;
        }
        Ok(total_advance)
    }

    pub(super) fn cid_for(encoding: &FontEncoding, gid: u16, unicode: Option<&str>) -> Result<u16> {
        encoding
            .by_glyph
            .get(&GlyphKey {
                gid,
                unicode: unicode.map(ToOwned::to_owned),
            })
            .copied()
            .ok_or_else(|| Error::PdfOverlay(format!("no CID assigned for shaped glyph {gid}")))
    }

    /// Look up the `hmtx` advance width (font units) from the pre-extracted
    /// advance table, with the TrueType monospaced-tail fallback to the final
    /// `hMetric` entry. Fails loudly for out-of-range glyph ids instead of
    /// silently degrading to zero-width PDF `W` entries.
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
        doc: &mut Document,
        page_id: ObjectId,
        encoding: &FontEncoding,
    ) -> Result<()> {
        let used_gids: BTreeSet<u16> = encoding.glyphs.iter().map(|glyph| glyph.gid).collect();
        let (font_name, font_file_id, cid_to_gid_id) = match &self.embedding_mode {
            FontEmbeddingMode::Subsettable => {
                match subset_truetype_font(self.bytes.as_slice(), &used_gids)? {
                    SubsetOutcome::Subsetted(subset) => {
                        let tag = SubsetTag::derive(&self.family_name, &used_gids);
                        let prefixed_name = tag.prefixed_font_name(&self.postscript_name);
                        let font_file_id = Self::create_subset_font_file(doc, subset.bytes());
                        let cid_to_gid_id =
                            Self::create_remapped_cid_to_gid_map(doc, encoding, &subset)?;
                        (prefixed_name, font_file_id, cid_to_gid_id)
                    }
                    SubsetOutcome::FullEmbeddingRequired => {
                        let (compressed, is_compressed) =
                            precompress_font_bytes(self.bytes.as_slice());
                        let font_file_id = Self::create_precompressed_font_file(
                            doc,
                            self.bytes.as_slice().len(),
                            &compressed,
                            is_compressed,
                        );
                        let cid_to_gid_id = Self::create_cid_to_gid_map(doc, encoding);
                        (self.postscript_name.clone(), font_file_id, cid_to_gid_id)
                    }
                }
            }
            FontEmbeddingMode::FullOnly {
                compressed_stream,
                stream_is_compressed,
            } => {
                let font_file_id = Self::create_precompressed_font_file(
                    doc,
                    self.bytes.as_slice().len(),
                    compressed_stream,
                    *stream_is_compressed,
                );
                let cid_to_gid_id = Self::create_cid_to_gid_map(doc, encoding);
                (self.postscript_name.clone(), font_file_id, cid_to_gid_id)
            }
        };
        let font_descriptor_id = self.create_font_descriptor(doc, font_file_id, &font_name);
        let cid_font_id =
            self.create_cid_font(doc, font_descriptor_id, cid_to_gid_id, encoding, &font_name)?;
        let to_unicode_id = Self::create_to_unicode_cmap(doc, encoding);
        let type0_font_id = Self::create_type0_font(doc, cid_font_id, to_unicode_id, &font_name);
        Self::add_font_to_page(doc, page_id, &self.resource_name, type0_font_id)
    }

    fn create_subset_font_file(doc: &mut Document, raw_bytes: &[u8]) -> ObjectId {
        let mut dictionary = lopdf::Dictionary::new();
        dictionary.set(
            "Length1",
            Object::Integer(i64::try_from(raw_bytes.len()).unwrap_or(i64::MAX)),
        );
        let mut stream = Stream::new(dictionary, raw_bytes.to_vec());
        let compressed = stream.compress().is_ok() && stream.dict.get(b"Filter").is_ok();
        doc.add_object(Object::Stream(stream.with_compression(!compressed)))
    }

    fn create_precompressed_font_file(
        doc: &mut Document,
        raw_len: usize,
        compressed_stream: &[u8],
        stream_is_compressed: bool,
    ) -> ObjectId {
        let mut dictionary = lopdf::Dictionary::new();
        dictionary.set(
            "Length1",
            Object::Integer(i64::try_from(raw_len).unwrap_or(i64::MAX)),
        );
        if stream_is_compressed {
            dictionary.set("Filter", Object::Name(b"FlateDecode".to_vec()));
        }
        doc.add_object(Object::Stream(
            Stream::new(dictionary, compressed_stream.to_vec())
                .with_compression(!stream_is_compressed),
        ))
    }

    fn create_font_descriptor(
        &self,
        doc: &mut Document,
        font_file_id: ObjectId,
        font_name: &str,
    ) -> ObjectId {
        let [x_min, y_min, x_max, y_max] = self.bounding_box;
        let dictionary = lopdf::Dictionary::from_iter([
            ("Type", Object::Name(b"FontDescriptor".to_vec())),
            ("FontName", Object::Name(font_name.as_bytes().to_vec())),
            (
                "FontFamily",
                Object::String(
                    self.family_name.as_bytes().to_vec(),
                    lopdf::StringFormat::Literal,
                ),
            ),
            ("Flags", Object::Integer(32)),
            (
                "FontBBox",
                Object::Array(vec![
                    i64::from(x_min).into(),
                    i64::from(y_min).into(),
                    i64::from(x_max).into(),
                    i64::from(y_max).into(),
                ]),
            ),
            ("ItalicAngle", Object::Integer(0)),
            ("Ascent", Object::Integer(i64::from(self.ascender))),
            ("Descent", Object::Integer(i64::from(self.descender))),
            ("CapHeight", Object::Integer(i64::from(self.capital_height))),
            ("StemV", Object::Integer(90)),
            ("FontFile2", Object::Reference(font_file_id)),
        ]);
        doc.add_object(Object::Dictionary(dictionary))
    }

    fn scale_width(&self, width: u16) -> i64 {
        (i64::from(width) * 1000) / i64::from(self.units_per_em)
    }

    fn create_cid_font(
        &self,
        doc: &mut Document,
        descriptor_id: ObjectId,
        cid_to_gid_id: ObjectId,
        encoding: &FontEncoding,
        font_name: &str,
    ) -> Result<ObjectId> {
        // Rendered glyphs use explicit `Tm` positions from HarfRust GPOS
        // shaping (which is context-dependent per pair/mark), whereas the
        // per-CID PDF `W` array can store only one static width per CID and
        // uses spec-correct `hmtx` advances for viewer selection/reflow.
        let widths = encoding
            .glyphs
            .iter()
            .map(|glyph| {
                self.glyph_width(glyph.gid)
                    .map(|width| Object::Integer(self.scale_width(width)))
            })
            .collect::<Result<Vec<_>>>()?;
        let dictionary = lopdf::Dictionary::from_iter([
            ("Type", Object::Name(b"Font".to_vec())),
            ("Subtype", Object::Name(b"CIDFontType2".to_vec())),
            ("BaseFont", Object::Name(font_name.as_bytes().to_vec())),
            (
                "CIDSystemInfo",
                Object::Dictionary(lopdf::Dictionary::from_iter([
                    (
                        "Registry",
                        Object::String(b"Adobe".to_vec(), lopdf::StringFormat::Literal),
                    ),
                    (
                        "Ordering",
                        Object::String(b"Identity".to_vec(), lopdf::StringFormat::Literal),
                    ),
                    ("Supplement", Object::Integer(0)),
                ])),
            ),
            ("FontDescriptor", Object::Reference(descriptor_id)),
            ("DW", Object::Integer(1000)),
            (
                "W",
                Object::Array(vec![Object::Integer(1), Object::Array(widths)]),
            ),
            ("CIDToGIDMap", Object::Reference(cid_to_gid_id)),
        ]);
        Ok(doc.add_object(Object::Dictionary(dictionary)))
    }

    fn create_remapped_cid_to_gid_map(
        doc: &mut Document,
        encoding: &FontEncoding,
        subset: &SubsetFont,
    ) -> Result<ObjectId> {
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
        let mut stream = Stream::new(lopdf::Dictionary::new(), map);
        let _ = stream.compress();
        Ok(doc.add_object(Object::Stream(stream)))
    }

    fn create_cid_to_gid_map(doc: &mut Document, encoding: &FontEncoding) -> ObjectId {
        let mut map = vec![0_u8; (encoding.glyphs.len() + 1) * 2];
        for glyph in &encoding.glyphs {
            let offset = usize::from(glyph.cid) * 2;
            map[offset..offset + 2].copy_from_slice(&glyph.gid.to_be_bytes());
        }
        let mut stream = Stream::new(lopdf::Dictionary::new(), map);
        let _ = stream.compress();
        doc.add_object(Object::Stream(stream))
    }

    fn create_to_unicode_cmap(doc: &mut Document, encoding: &FontEncoding) -> ObjectId {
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
        doc.add_object(Object::Stream(Stream::new(
            lopdf::Dictionary::new(),
            cmap.into_bytes(),
        )))
    }

    fn create_type0_font(
        doc: &mut Document,
        cid_font_id: ObjectId,
        to_unicode_id: ObjectId,
        font_name: &str,
    ) -> ObjectId {
        doc.add_object(Object::Dictionary(lopdf::Dictionary::from_iter([
            ("Type", Object::Name(b"Font".to_vec())),
            ("Subtype", Object::Name(b"Type0".to_vec())),
            ("BaseFont", Object::Name(font_name.as_bytes().to_vec())),
            ("Encoding", Object::Name(b"Identity-H".to_vec())),
            (
                "DescendantFonts",
                Object::Array(vec![Object::Reference(cid_font_id)]),
            ),
            ("ToUnicode", Object::Reference(to_unicode_id)),
        ])))
    }

    fn add_font_to_page(
        doc: &mut Document,
        page_id: ObjectId,
        resource_name: &str,
        font_id: ObjectId,
    ) -> Result<()> {
        let mut resources = Self::resolve_resources(doc, page_id)?;
        let mut fonts = match resources.get(b"Font").ok() {
            Some(Object::Dictionary(dictionary)) => dictionary.clone(),
            Some(Object::Reference(object_id)) => doc
                .get_object(*object_id)
                .map_err(|error| Error::Lopdf(format!("failed to resolve fonts: {error}")))?
                .as_dict()
                .map_err(|_| Error::Lopdf("Resources Font is not a dictionary".to_string()))?
                .clone(),
            Some(_) => {
                return Err(Error::Lopdf(
                    "Resources Font entry is not a dictionary".to_string(),
                ));
            }
            None => lopdf::Dictionary::new(),
        };
        fonts.set(resource_name, Object::Reference(font_id));
        resources.set("Font", Object::Dictionary(fonts));
        let page = doc
            .get_object_mut(page_id)
            .map_err(|error| Error::Lopdf(format!("failed to get page: {error}")))?;
        let Object::Dictionary(page) = page else {
            return Err(Error::Lopdf("page object is not a dictionary".to_string()));
        };
        page.set("Resources", Object::Dictionary(resources));
        Ok(())
    }

    fn resolve_resources(doc: &Document, page_id: ObjectId) -> Result<lopdf::Dictionary> {
        let page = doc
            .get_object(page_id)
            .map_err(|error| Error::Lopdf(format!("failed to get page: {error}")))?;
        let Object::Dictionary(page) = page else {
            return Err(Error::Lopdf("page object is not a dictionary".to_string()));
        };
        if let Ok(resources) = page.get(b"Resources") {
            return Self::resolve_dict_object(doc, resources)?
                .ok_or_else(|| Error::Lopdf("Page Resources is not a dictionary".to_string()));
        }
        let Some(Object::Reference(parent_id)) = page.get(b"Parent").ok() else {
            return Ok(lopdf::Dictionary::new());
        };
        Self::resolve_inherited_resources(doc, *parent_id)?
            .map_or_else(|| Ok(lopdf::Dictionary::new()), Ok)
    }

    fn resolve_dict_object(doc: &Document, object: &Object) -> Result<Option<lopdf::Dictionary>> {
        match object {
            Object::Dictionary(dictionary) => Ok(Some(dictionary.clone())),
            Object::Reference(object_id) => match doc.get_object(*object_id) {
                Ok(Object::Dictionary(dictionary)) => Ok(Some(dictionary.clone())),
                Ok(_) => Ok(None),
                Err(error) => Err(Error::Lopdf(format!(
                    "failed to resolve dictionary {object_id:?}: {error}"
                ))),
            },
            _ => Ok(None),
        }
    }

    fn resolve_inherited_resources(
        doc: &Document,
        mut parent_id: ObjectId,
    ) -> Result<Option<lopdf::Dictionary>> {
        let mut visited = HashSet::new();
        loop {
            if !visited.insert(parent_id) {
                return Err(Error::Lopdf("cycle in page Parent chain".to_string()));
            }
            let parent = doc
                .get_object(parent_id)
                .map_err(|error| Error::Lopdf(format!("failed to get Pages node: {error}")))?;
            let Object::Dictionary(parent) = parent else {
                return Err(Error::Lopdf("Pages node is not a dictionary".to_string()));
            };
            if let Ok(resources) = parent.get(b"Resources") {
                return Self::resolve_dict_object(doc, resources)?.map_or_else(
                    || {
                        Err(Error::Lopdf(
                            "inherited Resources is not a dictionary".to_string(),
                        ))
                    },
                    |dictionary| Ok(Some(dictionary)),
                );
            }
            match parent.get(b"Parent").ok() {
                Some(Object::Reference(next)) => parent_id = *next,
                Some(_) => {
                    return Err(Error::Lopdf(
                        "Pages Parent is not an indirect reference".to_string(),
                    ));
                }
                None => return Ok(None),
            }
        }
    }
}
