//! Embedded OpenType fonts and shaped-glyph PDF encodings.

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::fmt::Write as _;
use std::fs::File;
use std::io::Read;
use std::sync::{Arc, LazyLock};

use harfrust::{
    BufferClusterLevel, Direction, Language, Script as OpenTypeScript, ShapeOptions, ShaperData,
    UnicodeBuffer,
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

#[derive(Debug)]
pub(super) struct EmbeddedFont {
    id: FontId,
    bytes: FontBytes,
    units_per_em: u16,
    bounding_box: [i16; 4],
    ascender: i16,
    descender: i16,
    capital_height: i16,
    postscript_name: String,
    family_name: String,
    resource_name: String,
    supported_scripts: Vec<Script>,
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

    #[cfg(test)]
    pub(super) fn global() -> &'static Self {
        GLOBAL_FONTS.as_ref()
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
        match id {
            FontId::Latin => &self.faces[0],
            FontId::Arabic => &self.faces[1],
            FontId::Hebrew => &self.faces[2],
            FontId::Symbols => &self.faces[3],
            FontId::User(index) => &self.faces[4 + usize::from(index)],
        }
    }
    pub(super) fn resource_name(&self, id: FontId) -> &str {
        &self.face(id).resource_name
    }

    pub(super) fn select_font(
        &self,
        text: &str,
        script: Script,
        explicit_script: bool,
    ) -> Result<FontId> {
        let all = self.faces.iter().map(|font| font.id);
        let matching_script = all
            .clone()
            .filter(|&id| self.face(id).supports_script(script));
        let common_fallback =
            all.filter(|&id| !explicit_script && !self.face(id).supports_script(script));
        if let Some(id) = matching_script
            .chain(common_fallback)
            .find(|&id| self.face(id).covers(text))
        {
            return Ok(id);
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
        if maxp.num_glyphs() < 2 {
            return Err(invalid_font(
                user,
                "font must contain glyph 0 plus at least one renderable glyph",
            ));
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
            || postscript_name.len() > 127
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
        Ok(Self {
            id,
            bytes,
            units_per_em,
            bounding_box,
            ascender,
            descender,
            capital_height,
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

    pub fn has_glyph(&self, character: char) -> bool {
        let Ok(face) = FontRef::new(self.bytes.as_slice()) else {
            return false;
        };
        MappingIndex::new(&face)
            .charmap(&face)
            .map(character)
            .is_some_and(|glyph| glyph.to_u32() != 0)
    }

    fn covers(&self, text: &str) -> bool {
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
                || self.has_glyph(character)
        })
    }

    pub fn shape(
        &self,
        text: &str,
        rtl: bool,
        script: Script,
        language: Option<&str>,
    ) -> Result<Vec<RawGlyph>> {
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
        let face = FontRef::new(self.bytes.as_slice()).map_err(|error| {
            Error::PdfOverlay(format!("failed to parse validated font: {error}"))
        })?;
        let shaper_data = ShaperData::new(&face);
        let shaper = shaper_data.shaper(&face).build();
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

    /// Look up the advance width (font units) of a shaped glyph from the
    /// font's hmtx table, with the standard monospaced-tail fallback to the
    /// last hMetric entry.
    ///
    /// Failures are loud: an unparsable font, a missing hmtx/maxp table, or
    /// an out-of-range glyph id is malformed font data and must never
    /// silently degrade to a zero-width `W` entry, which would collapse the
    /// embedded text's metrics to zero. A genuinely missing glyph maps to
    /// .notdef (gid 0), which `shape` rejects before embedding, so every
    /// glyph that reaches this lookup must have a real advance.
    fn glyph_width(&self, glyph_id: u16) -> Result<u16> {
        let face = FontRef::new(self.bytes.as_slice()).map_err(|error| {
            Error::PdfOverlay(format!(
                "font {}: cannot parse font for glyph-width lookup of gid {glyph_id}: {error}",
                self.postscript_name
            ))
        })?;
        let maxp = face.maxp().map_err(|error| {
            Error::PdfOverlay(format!(
                "font {}: cannot read maxp for glyph-width lookup of gid {glyph_id}: {error}",
                self.postscript_name
            ))
        })?;
        if u32::from(glyph_id) >= u32::from(maxp.num_glyphs()) {
            return Err(Error::PdfOverlay(format!(
                "font {}: shaped glyph id {glyph_id} is outside the font's {} glyphs",
                self.postscript_name,
                maxp.num_glyphs()
            )));
        }
        let hmtx = face.hmtx().map_err(|error| {
            Error::PdfOverlay(format!(
                "font {}: cannot read hmtx for glyph-width lookup of gid {glyph_id}: {error}",
                self.postscript_name
            ))
        })?;
        let metrics = hmtx.h_metrics();
        metrics
            .get(usize::from(glyph_id))
            .or_else(|| metrics.last())
            .map(|metric| metric.advance.get())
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
        let font_file_id = Self::create_font_file(doc, self.bytes.as_slice().to_vec());
        let font_descriptor_id = self.create_font_descriptor(doc, font_file_id);
        let cid_to_gid_id = Self::create_cid_to_gid_map(doc, encoding);
        let cid_font_id = self.create_cid_font(doc, font_descriptor_id, cid_to_gid_id, encoding)?;
        let to_unicode_id = Self::create_to_unicode_cmap(doc, encoding);
        let type0_font_id = self.create_type0_font(doc, cid_font_id, to_unicode_id);
        Self::add_font_to_page(doc, page_id, &self.resource_name, type0_font_id)
    }

    fn create_font_file(doc: &mut Document, bytes: Vec<u8>) -> ObjectId {
        let mut dictionary = lopdf::Dictionary::new();
        dictionary.set(
            "Length1",
            Object::Integer(i64::try_from(bytes.len()).unwrap_or(i64::MAX)),
        );
        doc.add_object(Object::Stream(
            Stream::new(dictionary, bytes).with_compression(true),
        ))
    }

    fn create_font_descriptor(&self, doc: &mut Document, font_file_id: ObjectId) -> ObjectId {
        let [x_min, y_min, x_max, y_max] = self.bounding_box;
        let font_name = &self.postscript_name;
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
    ) -> Result<ObjectId> {
        // Width-source note: glyphs are positioned with the HarfBuzz-shaped
        // advances (layout.rs accumulates `RawGlyph.x_advance`, which
        // includes GPOS adjustments such as pair kerning and mark
        // positioning), while the `W` array below is per-CID and can only
        // hold one width per glyph. GPOS adjustments are context-dependent —
        // the same gid advances differently next to different neighbors — so
        // a single "shaped" advance per CID does not exist, and the two
        // sources cannot be made identical (threading per-occurrence shaped
        // advances through the layout/encoding path would still lose the
        // shaping context). The divergence is explicit and intentional:
        // overlay drawing never consumes `W` — every glyph is emitted with
        // an explicit text matrix (`Tm`) at its shaped position — so
        // rendered spacing always matches the shaped layout. `W` only
        // informs viewer-side metrics (selection, extraction, reflow), for
        // which the embedded font's own hmtx advances are the spec-correct
        // per-glyph widths. The `shaped_pair_advance_differs_from_hmtx`
        // test pins the observable difference on a kerned pair.
        let widths = encoding
            .glyphs
            .iter()
            .map(|glyph| {
                self.glyph_width(glyph.gid)
                    .map(|width| Object::Integer(self.scale_width(width)))
            })
            .collect::<Result<Vec<_>>>()?;
        let font_name = &self.postscript_name;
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

    fn create_cid_to_gid_map(doc: &mut Document, encoding: &FontEncoding) -> ObjectId {
        let mut map = vec![0_u8; (encoding.glyphs.len() + 1) * 2];
        for glyph in &encoding.glyphs {
            let offset = usize::from(glyph.cid) * 2;
            map[offset..offset + 2].copy_from_slice(&glyph.gid.to_be_bytes());
        }
        doc.add_object(Object::Stream(
            Stream::new(lopdf::Dictionary::new(), map).with_compression(true),
        ))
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
        &self,
        doc: &mut Document,
        cid_font_id: ObjectId,
        to_unicode_id: ObjectId,
    ) -> ObjectId {
        let font_name = &self.postscript_name;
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

#[cfg(test)]
#[allow(clippy::expect_used)]
mod tests {
    use super::*;

    #[test]
    fn bundled_arabic_font_has_arabic_and_shapes_marks() {
        let font = FontCollection::global().face(FontId::Arabic);
        assert!(font.has_glyph('س'));
        let glyphs = font
            .shape("السَّلَامُ", true, Script::Arabic, Some("ar"))
            .expect("Arabic shaping");
        assert!(glyphs.iter().all(|glyph| glyph.gid != 0));
        assert!(
            glyphs.iter().any(|glyph| {
                glyph.x_offset != 0 || glyph.y_offset != 0 || glyph.x_advance == 0
            })
        );
    }

    #[test]
    fn joined_arabic_differs_from_explicitly_disconnected_shaping() {
        let font = FontCollection::global().face(FontId::Arabic);
        let joined = font
            .shape("سلام", true, Script::Arabic, Some("ar"))
            .expect("joined Arabic shaping");
        let disconnected = font
            .shape(
                "س\u{200c}ل\u{200c}ا\u{200c}م",
                true,
                Script::Arabic,
                Some("ar"),
            )
            .expect("disconnected Arabic shaping");
        let joined_signature: Vec<_> = joined
            .iter()
            .map(|glyph| (glyph.gid, glyph.x_advance))
            .collect();
        let disconnected_signature: Vec<_> = disconnected
            .iter()
            .map(|glyph| (glyph.gid, glyph.x_advance))
            .collect();
        assert_ne!(joined_signature, disconnected_signature);
    }

    #[test]
    fn shaped_pair_advance_differs_from_hmtx() {
        // Positioning uses HarfBuzz GPOS-shaped advances, while the embedded
        // font's `W` array is built from hmtx advances (see the comment in
        // create_cid_font). The bundled Noto Serif kerns "Av" by -60 font
        // units (GPOS PairPos, XAdvance on the first glyph), so the shaped
        // advance of 'A' must differ from its hmtx width; this pins that the
        // documented mismatch is real for the embedded subset.
        let font = FontCollection::global().face(FontId::Latin);
        let glyphs = font
            .shape("Av", false, Script::Latin, None)
            .expect("Latin shaping");
        assert_eq!(glyphs.len(), 2);
        let a = &glyphs[0];
        let v = &glyphs[1];
        assert_eq!(
            i32::from(font.glyph_width(a.gid).expect("hmtx width of A")),
            705
        );
        assert_eq!(a.x_advance, 645, "A is kerned by -60 inside 'Av'");
        assert_ne!(
            a.x_advance,
            i32::from(font.glyph_width(a.gid).expect("hmtx width of A")),
            "shaped advance of a kerned glyph must differ from its hmtx width"
        );
        assert_eq!(
            v.x_advance,
            i32::from(font.glyph_width(v.gid).expect("hmtx width of v"))
        );
    }

    #[test]
    fn uncovered_grapheme_and_missing_gid_are_errors() {
        let fonts = FontCollection::global();
        let error = fonts
            .select_font("💩", Script::Common, false)
            .expect_err("neither bundled font covers emoji");
        let message = error.to_string();
        assert!(message.contains("do not cover grapheme"));
        assert!(message.contains("U+1F4A9"));
        assert!(message.contains("Common"));
        assert!(message.contains("shaping coverage"));

        let error = fonts
            .face(FontId::Latin)
            .shape("💩", false, Script::Common, None)
            .expect_err("gid zero must not be emitted");
        assert!(error.to_string().contains("missing glyph"));
    }

    #[test]
    fn cid_identity_includes_full_logical_cluster_without_duplication() {
        let encodings = FontCollection::encodings_for([
            (FontId::Arabic, 42, Some("ا")),
            (FontId::Arabic, 42, Some("لا")),
            (FontId::Arabic, 42, Some("لا")),
        ])
        .expect("encodings");
        let encoding = encodings.get(&FontId::Arabic).expect("Arabic encoding");
        assert_eq!(encoding.glyphs.len(), 2);
        let alef =
            FontCollection::cid_for(&encodings, FontId::Arabic, 42, Some("ا")).expect("alef CID");
        let lam_alef = FontCollection::cid_for(&encodings, FontId::Arabic, 42, Some("لا"))
            .expect("lam-alef CID");
        assert_ne!(alef, lam_alef);
        assert_eq!(
            encoding
                .glyphs
                .iter()
                .find(|glyph| glyph.cid == lam_alef)
                .and_then(|glyph| glyph.unicode.as_deref()),
            Some("لا")
        );
    }

    #[test]
    fn embedded_font_objects_have_matching_names_and_valid_semantic_maps() {
        let fonts = FontCollection::global();
        let font = fonts.face(FontId::Arabic);
        let encodings = FontCollection::encodings_for([
            (FontId::Arabic, 17, Some("سَ")),
            (FontId::Arabic, 88, Some("لام")),
        ])
        .expect("encodings");
        let encoding = encodings.get(&FontId::Arabic).expect("Arabic encoding");
        let mut document = Document::with_version("1.7");
        let placeholder_font_file = document.add_object(Object::Null);
        let descriptor_id = font.create_font_descriptor(&mut document, placeholder_font_file);
        let cid_to_gid_id = EmbeddedFont::create_cid_to_gid_map(&mut document, encoding);
        let cid_font_id = font
            .create_cid_font(&mut document, descriptor_id, cid_to_gid_id, encoding)
            .expect("CID font");
        let to_unicode_id = EmbeddedFont::create_to_unicode_cmap(&mut document, encoding);
        let type0_id = font.create_type0_font(&mut document, cid_font_id, to_unicode_id);

        let expected_name = Object::Name(b"NotoNaskhArabic-Regular".to_vec());
        let descriptor = document
            .get_object(descriptor_id)
            .expect("descriptor")
            .as_dict()
            .expect("descriptor dictionary");
        assert_eq!(
            descriptor.get(b"FontName").expect("FontName"),
            &expected_name
        );
        let cid_font = document
            .get_object(cid_font_id)
            .expect("CID font")
            .as_dict()
            .expect("CID dictionary");
        assert_eq!(
            cid_font.get(b"BaseFont").expect("CID BaseFont"),
            &expected_name
        );
        let type0 = document
            .get_object(type0_id)
            .expect("Type0 font")
            .as_dict()
            .expect("Type0 dictionary");
        assert_eq!(
            type0.get(b"BaseFont").expect("Type0 BaseFont"),
            &expected_name
        );

        let cid_map = document
            .get_object(cid_to_gid_id)
            .expect("CIDToGID")
            .as_stream()
            .expect("CIDToGID stream")
            .decompressed_content()
            .expect("CIDToGID bytes");
        assert_eq!(cid_map.len(), (encoding.glyphs.len() + 1) * 2);
        assert_eq!(&cid_map[0..2], &[0, 0]);
        for glyph in &encoding.glyphs {
            let offset = usize::from(glyph.cid) * 2;
            assert_eq!(&cid_map[offset..offset + 2], &glyph.gid.to_be_bytes());
            assert_ne!(glyph.gid, 0);
        }

        let cmap = document
            .get_object(to_unicode_id)
            .expect("ToUnicode")
            .as_stream()
            .expect("ToUnicode stream")
            .decompressed_content()
            .expect("ToUnicode bytes");
        let cmap = String::from_utf8(cmap).expect("ASCII CMap");
        assert!(cmap.contains("<0633064E>"));
        assert!(cmap.contains("<064406270645>"));
    }
    fn with_fs_type(value: u16) -> Vec<u8> {
        let mut bytes = NOTO_SERIF.to_vec();
        let table_count = usize::from(u16::from_be_bytes([bytes[4], bytes[5]]));
        let record = (0..table_count)
            .map(|index| 12 + index * 16)
            .find(|&offset| &bytes[offset..offset + 4] == b"OS/2")
            .expect("OS/2 table");
        let table_offset = usize::try_from(u32::from_be_bytes([
            bytes[record + 8],
            bytes[record + 9],
            bytes[record + 10],
            bytes[record + 11],
        ]))
        .expect("table offset");
        bytes[table_offset + 8..table_offset + 10].copy_from_slice(&value.to_be_bytes());
        bytes
    }

    fn validate_user_bytes(bytes: Vec<u8>) -> Result<EmbeddedFont> {
        EmbeddedFont::new(
            FontId::User(0),
            FontBytes::User(bytes.into()),
            "PDFTranslator-Test-001122".to_string(),
            "Noto Serif".to_string(),
            "FTransPack0_001122".to_string(),
            vec![Script::Latin],
            true,
        )
    }

    #[test]
    fn optional_fonts_reject_collections_cff_and_web_font_containers() {
        for (signature, expected) in [
            (*b"ttcf", "collections"),
            (*b"OTTO", "CFF/PostScript"),
            (*b"wOF2", "compressed web fonts"),
        ] {
            let mut bytes = NOTO_SERIF.to_vec();
            bytes[..4].copy_from_slice(&signature);
            let error = validate_user_bytes(bytes).expect_err("container must be rejected");
            assert!(error.to_string().contains(expected));
        }
    }

    #[test]
    fn optional_fonts_enforce_os2_embedding_permissions() {
        let restricted = validate_user_bytes(with_fs_type(0x0002))
            .expect_err("restricted-license embedding must be rejected");
        assert!(restricted.to_string().contains("restricted-license"));

        let bitmap_only = validate_user_bytes(with_fs_type(0x0200))
            .expect_err("bitmap-only embedding must be rejected");
        assert!(bitmap_only.to_string().contains("bitmap embedding only"));

        validate_user_bytes(with_fs_type(0x0100))
            .expect("no-subsetting is compatible with current full-font embedding");
    }

    #[test]
    fn optional_pack_limits_and_claimed_coverage_are_enforced_without_path_disclosure() {
        let excessive = vec![
            FontPackConfig {
                kind: FontPackKind::NotoSansThai,
                path: "unused".into(),
            };
            MAX_FONT_PACKS + 1
        ];
        let error = FontCollection::new(&excessive).expect_err("pack count must be bounded");
        assert!(error.to_string().contains("at most 8"));

        let oversized = tempfile::NamedTempFile::new().expect("oversized temporary font");
        oversized
            .as_file()
            .set_len(MAX_FONT_FILE_BYTES + 1)
            .expect("create sparse oversized file");
        let error = FontCollection::new(&[FontPackConfig {
            kind: FontPackKind::NotoCjkSc,
            path: oversized.path().to_path_buf(),
        }])
        .expect_err("font size must be bounded before reading");
        assert!(error.to_string().contains("per-file limit"));

        let mut file = tempfile::NamedTempFile::new().expect("temporary font");
        std::io::Write::write_all(&mut file, NOTO_SERIF).expect("write fixture font");
        let path_text = file.path().display().to_string();
        let error = FontCollection::new(&[FontPackConfig {
            kind: FontPackKind::NotoSansThai,
            path: file.path().to_path_buf(),
        }])
        .expect_err("Latin fixture cannot advertise Thai");
        assert!(error.to_string().contains("expected family"));
        assert!(!error.to_string().contains(&path_text));
    }
}
