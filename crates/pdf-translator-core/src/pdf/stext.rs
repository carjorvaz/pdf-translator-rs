use std::collections::HashMap;
use std::time::Instant;

use hayro_interpret::font::{Glyph, GlyphRun};
use hayro_interpret::hayro_cmap::BfString;
use hayro_interpret::hayro_syntax::object::{Dict, Name, String as PdfString};
use hayro_interpret::hayro_syntax::page::Page;
use hayro_interpret::kurbo::{Affine, BezPath, Point, Rect};
use hayro_interpret::{
    BlendMode, ClipPath, Context, Device, DrawMode, DrawProps, Image, ImageDrawProps,
    InterpreterCache, InterpreterSettings, RenderContent, SoftMask, TransformExt, interpret_page,
};
use skrifa::raw::TableProvider as _;
use tracing::info_span;

use super::geometry::BoundingBox;
use super::subset::strip_subset_prefix;
use super::text::{SourceLineStructure, TextAlignment, TextBlock};

const MAX_EXTRACTED_GLYPHS: usize = 200_000;
const MAX_PAGE_FONTS_INSPECTED: usize = 512;
const MAX_MARKED_CONTENT_DEPTH: usize = 128;
const MAX_ACTUAL_TEXT_SPANS: usize = 10_000;
const MAX_ACTUAL_TEXT_STRING_BYTES: usize = 1024 * 1024;
const MAX_PAGE_LINES: usize = 20_000;
const MAX_PAGE_BLOCKS: usize = 10_000;

const DEFAULT_ASCENDER_1000: f32 = 800.0;
const DEFAULT_DESCENDER_1000: f32 = -200.0;
const DEFAULT_ADVANCE_1000: f32 = 500.0;
const MIN_GLYPH_FONT_SIZE: f32 = 0.5;
const MAX_GLYPH_FONT_SIZE: f32 = 1_000.0;

#[derive(Debug, Clone)]
pub(super) struct ExtractedLine {
    pub text: String,
    pub bbox: BoundingBox,
    pub baseline_y: f32,
    pub font_size: f32,
}

#[derive(Debug, Clone)]
pub(super) struct ExtractedBlock {
    pub lines: Vec<ExtractedLine>,
    pub bbox: BoundingBox,
    pub font_size: f32,
}

pub(super) struct PageTextExtraction {
    pub page_bbox: BoundingBox,
    pub blocks: Vec<ExtractedBlock>,
    pub semantic_spans: Vec<TextBlock>,
    pub glyph_count: usize,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum GlyphText {
    Empty,
    Single(char),
    Multi(Box<str>),
}

impl GlyphText {
    const fn is_empty(&self) -> bool {
        matches!(self, Self::Empty)
    }

    fn is_all_whitespace(&self) -> bool {
        match self {
            Self::Empty => true,
            Self::Single(ch) => ch.is_whitespace(),
            Self::Multi(s) => s.chars().all(char::is_whitespace),
        }
    }

    fn push_to(&self, out: &mut String) {
        match self {
            Self::Empty => {}
            Self::Single(ch) => out.push(*ch),
            Self::Multi(s) => out.push_str(s),
        }
    }

    fn count_directional_chars(&self) -> (usize, usize) {
        match self {
            Self::Empty => (0, 0),
            Self::Single(ch) => {
                if is_rtl_char(*ch) {
                    (1, 1)
                } else if ch.is_alphabetic() {
                    (0, 1)
                } else {
                    (0, 0)
                }
            }
            Self::Multi(s) => {
                let mut rtl = 0;
                let mut strong = 0;
                for ch in s.chars() {
                    if is_rtl_char(ch) {
                        rtl += 1;
                        strong += 1;
                    } else if ch.is_alphabetic() {
                        strong += 1;
                    }
                }
                (rtl, strong)
            }
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BaselineAngle {
    Horizontal,
    Rotated90,
    Rotated180,
    Rotated270,
    Oblique,
}

#[derive(Debug, Clone)]
struct RawGlyph {
    text: GlyphText,
    origin_x: f32,
    origin_y: f32,
    advance_x: f32,
    bbox: BoundingBox,
    font_size: f32,
    em_x: f32,
    angle: BaselineAngle,
    seq: usize,
    is_whitespace: bool,
}

#[derive(Debug, Clone, Copy)]
struct PrevGlyphSpan {
    origin: f32,
    end: f32,
    em_width: f32,
}

#[derive(Debug, Clone, Copy)]
struct FillRunSignature {
    glyph_count: usize,
    first_code: u32,
    last_code: u32,
    first_x: i32,
    first_y: i32,
    last_x: i32,
    last_y: i32,
}

impl FillRunSignature {
    fn from_run(glyph_run: &GlyphRun<'_, '_>, props_transform: Affine) -> Option<Self> {
        let glyphs = glyph_run.glyphs();
        let first = glyphs.first()?;
        let last = glyphs.last()?;
        let first_pt = (props_transform * first.transform()) * Point::ZERO;
        let last_pt = (props_transform * last.transform()) * Point::ZERO;
        if !(first_pt.x.is_finite()
            && first_pt.y.is_finite()
            && last_pt.x.is_finite()
            && last_pt.y.is_finite())
        {
            return None;
        }
        #[allow(clippy::cast_possible_truncation)]
        Some(Self {
            glyph_count: glyphs.len(),
            first_code: first.char_code(),
            last_code: last.char_code(),
            first_x: (first_pt.x * 100.0).round() as i32,
            first_y: (first_pt.y * 100.0).round() as i32,
            last_x: (last_pt.x * 100.0).round() as i32,
            last_y: (last_pt.y * 100.0).round() as i32,
        })
    }

    const fn matches(self, other: Self) -> bool {
        self.glyph_count == other.glyph_count
            && self.first_code == other.first_code
            && self.last_code == other.last_code
            && self.first_x.abs_diff(other.first_x) <= 5
            && self.first_y.abs_diff(other.first_y) <= 5
            && self.last_x.abs_diff(other.last_x) <= 5
            && self.last_y.abs_diff(other.last_y) <= 5
    }
}

enum SpanAccum {
    Unverified {
        bbox: Option<BoundingBox>,
        font_size: f32,
        fallback_glyphs: Vec<RawGlyph>,
    },
    Verified {
        bbox: BoundingBox,
        font_size: f32,
    },
}

struct ActiveTranslationSpan {
    text: String,
    accum: SpanAccum,
}

impl ActiveTranslationSpan {
    fn record_glyph(&mut self, raw_glyph: RawGlyph, uses_translation_font: bool) {
        let next_bbox = raw_glyph.bbox;
        let next_size = raw_glyph.font_size;
        let prev = std::mem::replace(
            &mut self.accum,
            SpanAccum::Verified {
                bbox: next_bbox,
                font_size: next_size,
            },
        );
        self.accum = match prev {
            SpanAccum::Verified { bbox, font_size } => SpanAccum::Verified {
                bbox: union_bbox(Some(bbox), next_bbox),
                font_size: font_size.max(next_size),
            },
            SpanAccum::Unverified {
                bbox,
                font_size,
                mut fallback_glyphs,
            } => {
                let merged_bbox = union_bbox(bbox, next_bbox);
                let merged_size = font_size.max(next_size);
                if uses_translation_font {
                    SpanAccum::Verified {
                        bbox: merged_bbox,
                        font_size: merged_size,
                    }
                } else {
                    if !raw_glyph.text.is_empty() && fallback_glyphs.len() < MAX_EXTRACTED_GLYPHS {
                        fallback_glyphs.push(raw_glyph);
                    }
                    SpanAccum::Unverified {
                        bbox: Some(merged_bbox),
                        font_size: merged_size,
                        fallback_glyphs,
                    }
                }
            }
        };
    }
}

enum MarkedContentState {
    Outside,
    InTranslationSpan {
        span: ActiveTranslationSpan,
        outer_depth: usize,
        nested_depth: usize,
    },
    InOtherMarked {
        depth: usize,
    },
}

struct TextExtractDevice {
    allow_translation_spans: bool,
    page_bbox: BoundingBox,
    font_metrics_cache: HashMap<u128, (f32, f32)>,
    marked: MarkedContentState,
    last_fill_run: Option<FillRunSignature>,
    glyphs: Vec<RawGlyph>,
    semantic_spans: Vec<TextBlock>,
    next_seq: usize,
}

impl TextExtractDevice {
    fn new(page_bbox: BoundingBox, allow_translation_spans: bool) -> Self {
        Self {
            allow_translation_spans,
            page_bbox,
            font_metrics_cache: HashMap::new(),
            marked: MarkedContentState::Outside,
            last_fill_run: None,
            glyphs: Vec::new(),
            semantic_spans: Vec::new(),
            next_seq: 0,
        }
    }

    fn font_vertical_metrics(&mut self, glyph: &Glyph<'_>) -> (f32, f32) {
        let Glyph::Outline(outline) = glyph else {
            return (DEFAULT_ASCENDER_1000, DEFAULT_DESCENDER_1000);
        };
        let Some(font_data) = outline.font_data() else {
            return (DEFAULT_ASCENDER_1000, DEFAULT_DESCENDER_1000);
        };
        if let Some(&metrics) = self.font_metrics_cache.get(&font_data.cache_key) {
            return metrics;
        }

        let computed = skrifa::FontRef::new(font_data.data.as_ref().as_ref())
            .ok()
            .and_then(|face| {
                let upem = f32::from(face.head().ok()?.units_per_em());
                if upem <= 0.0 {
                    return None;
                }
                let hhea = face.hhea().ok()?;
                let asc = f32::from(hhea.ascender().to_i16()) / upem * 1000.0;
                let desc = f32::from(hhea.descender().to_i16()) / upem * 1000.0;
                if asc <= 100.0 || asc - desc < 200.0 {
                    return None;
                }
                Some((asc.clamp(500.0, 1200.0), desc.clamp(-400.0, 0.0)))
            })
            .unwrap_or((DEFAULT_ASCENDER_1000, DEFAULT_DESCENDER_1000));

        if self.font_metrics_cache.len() < MAX_PAGE_FONTS_INSPECTED {
            self.font_metrics_cache
                .insert(font_data.cache_key, computed);
        }
        computed
    }

    fn extract_glyph(
        &mut self,
        glyph: &hayro_interpret::font::PositionedGlyph<'_>,
        props_transform: Affine,
        allow_unmapped: bool,
    ) -> Option<(RawGlyph, bool)> {
        let text = match glyph.as_unicode() {
            Some(BfString::Char(ch)) => {
                if ch == '\0' {
                    if allow_unmapped {
                        GlyphText::Empty
                    } else {
                        return None;
                    }
                } else {
                    GlyphText::Single(ch)
                }
            }
            Some(BfString::String(s)) => {
                let mut iter = s.chars().filter(|&ch| ch != '\0');
                match (iter.next(), iter.next()) {
                    (None, _) => {
                        if allow_unmapped {
                            GlyphText::Empty
                        } else {
                            return None;
                        }
                    }
                    (Some(ch), None) => GlyphText::Single(ch),
                    (Some(first), Some(second)) => {
                        let mut buf = String::with_capacity(s.len());
                        buf.push(first);
                        buf.push(second);
                        buf.extend(iter);
                        GlyphText::Multi(buf.into_boxed_str())
                    }
                }
            }
            None => {
                if glyph.char_code() == 32 {
                    GlyphText::Single(' ')
                } else if allow_unmapped {
                    GlyphText::Empty
                } else {
                    return None;
                }
            }
        };

        let full = props_transform * glyph.transform();
        let [xx, xy, yx, yy, tx, ty] = full.as_coeffs();
        if ![xx, xy, yx, yy, tx, ty].iter().all(|v| v.is_finite()) {
            return None;
        }

        #[allow(clippy::cast_possible_truncation)]
        let font_size = (yx.hypot(yy) * 1000.0) as f32;
        if !font_size.is_finite()
            || !(MIN_GLYPH_FONT_SIZE..=MAX_GLYPH_FONT_SIZE).contains(&font_size)
        {
            return None;
        }

        #[allow(clippy::cast_possible_truncation)]
        let em_x_raw = (xx.hypot(xy) * 1000.0) as f32;
        let em_x = if em_x_raw.is_finite() && em_x_raw >= MIN_GLYPH_FONT_SIZE {
            em_x_raw
        } else {
            font_size
        };

        let (asc, desc) = self.font_vertical_metrics(glyph);
        let raw_adv = match &**glyph {
            Glyph::Outline(outline) => outline.advance_width().unwrap_or(DEFAULT_ADVANCE_1000),
            Glyph::Type3(type3) => type3.advance_width().unwrap_or(DEFAULT_ADVANCE_1000),
        };
        let adv = if raw_adv.is_finite() && raw_adv >= 0.0 {
            raw_adv.min(4000.0)
        } else {
            DEFAULT_ADVANCE_1000
        };

        let p0 = full * Point::new(0.0, f64::from(desc));
        let p1 = full * Point::new(f64::from(adv), f64::from(desc));
        let p2 = full * Point::new(f64::from(adv), f64::from(asc));
        let p3 = full * Point::new(0.0, f64::from(asc));
        let adv_end = full * Point::new(f64::from(adv), 0.0);

        #[allow(clippy::cast_possible_truncation)]
        let min_x = p0.x.min(p1.x).min(p2.x).min(p3.x) as f32;
        #[allow(clippy::cast_possible_truncation)]
        let min_y = p0.y.min(p1.y).min(p2.y).min(p3.y) as f32;
        #[allow(clippy::cast_possible_truncation)]
        let max_x = p0.x.max(p1.x).max(p2.x).max(p3.x) as f32;
        #[allow(clippy::cast_possible_truncation)]
        let max_y = p0.y.max(p1.y).max(p2.y).max(p3.y) as f32;

        if ![min_x, min_y, max_x, max_y].iter().all(|v| v.is_finite()) {
            return None;
        }

        #[allow(clippy::cast_possible_truncation)]
        let origin_x = tx as f32;
        #[allow(clippy::cast_possible_truncation)]
        let origin_y = ty as f32;
        #[allow(clippy::cast_possible_truncation)]
        let advance_x = (adv_end.x - tx) as f32;

        let angle = quantize_baseline_angle(xx, xy);
        let is_whitespace = text.is_all_whitespace();
        let seq = self.next_seq;
        self.next_seq = self.next_seq.saturating_add(1);

        let uses_translation_font = glyph_uses_translation_font(glyph);

        Some((
            RawGlyph {
                text,
                origin_x,
                origin_y,
                advance_x,
                bbox: BoundingBox::new(min_x, min_y, max_x, max_y),
                font_size,
                em_x,
                angle,
                seq,
                is_whitespace,
            },
            uses_translation_font,
        ))
    }

    fn parse_translation_span(
        &self,
        tag: &[u8],
        properties: Option<&Dict<'_>>,
    ) -> Option<ActiveTranslationSpan> {
        if !self.allow_translation_spans || tag != b"Span" {
            return None;
        }
        let props = properties?;
        if props.get::<bool>(b"PDFTranslator") != Some(true) {
            return None;
        }
        let raw_text = props.get::<PdfString<'_>>(b"ActualText")?;
        if raw_text.as_bytes().len() > MAX_ACTUAL_TEXT_STRING_BYTES {
            return None;
        }
        let text = decode_utf16_pdf_string(raw_text.as_bytes())?;
        Some(ActiveTranslationSpan {
            text,
            accum: SpanAccum::Unverified {
                bbox: None,
                font_size: 0.0,
                fallback_glyphs: Vec::new(),
            },
        })
    }

    fn finish_translation_span(&mut self, span: ActiveTranslationSpan) {
        let (raw_bbox, font_size) = match span.accum {
            SpanAccum::Unverified {
                fallback_glyphs, ..
            } => {
                for glyph in fallback_glyphs {
                    if self.glyphs.len() < MAX_EXTRACTED_GLYPHS {
                        self.glyphs.push(glyph);
                    }
                }
                return;
            }
            SpanAccum::Verified { bbox, font_size } => (bbox, font_size),
        };
        if span.text.is_empty()
            || self.semantic_spans.len() >= MAX_ACTUAL_TEXT_SPANS
            || font_size <= 0.0
        {
            return;
        }
        let bbox = BoundingBox::new(
            raw_bbox.x0.clamp(self.page_bbox.x0, self.page_bbox.x1),
            raw_bbox.y0.clamp(self.page_bbox.y0, self.page_bbox.y1),
            raw_bbox.x1.clamp(self.page_bbox.x0, self.page_bbox.x1),
            raw_bbox.y1.clamp(self.page_bbox.y0, self.page_bbox.y1),
        );
        if bbox.x0 >= bbox.x1 || bbox.y0 >= bbox.y1 {
            return;
        }
        let line_count = span.text.lines().count().max(1);
        self.semantic_spans.push(TextBlock {
            text: span.text,
            bbox,
            font_size: font_size.clamp(6.0, 36.0),
            line_count,
            line_bboxes: vec![bbox],
            alignment: TextAlignment::Left,
            line_structure: SourceLineStructure::Visual,
        });
    }
}

impl Device<'_> for TextExtractDevice {
    fn draw_path(&mut self, _: &BezPath, _: DrawProps<'_>, _: &DrawMode) {}

    fn push_clip_path(&mut self, _: &ClipPath) {}

    fn push_transparency_group(&mut self, _: f32, _: Option<SoftMask<'_>>, _: BlendMode) {}

    fn pop_clip(&mut self) {}

    fn pop_transparency_group(&mut self) {}

    fn draw_image(&mut self, _: Image<'_, '_>, _: ImageDrawProps<'_>) {}

    fn begin_marked_content(&mut self, tag: &[u8], properties: Option<&Dict<'_>>) {
        let current = std::mem::replace(&mut self.marked, MarkedContentState::Outside);
        self.marked = match current {
            MarkedContentState::Outside => self.parse_translation_span(tag, properties).map_or(
                MarkedContentState::InOtherMarked { depth: 1 },
                |span| MarkedContentState::InTranslationSpan {
                    span,
                    outer_depth: 0,
                    nested_depth: 0,
                },
            ),
            MarkedContentState::InTranslationSpan {
                span,
                outer_depth,
                nested_depth,
            } => MarkedContentState::InTranslationSpan {
                span,
                outer_depth,
                nested_depth: nested_depth.saturating_add(1).min(MAX_MARKED_CONTENT_DEPTH),
            },
            MarkedContentState::InOtherMarked { depth } => {
                self.parse_translation_span(tag, properties).map_or_else(
                    || MarkedContentState::InOtherMarked {
                        depth: depth.saturating_add(1).min(MAX_MARKED_CONTENT_DEPTH),
                    },
                    |span| MarkedContentState::InTranslationSpan {
                        span,
                        outer_depth: depth,
                        nested_depth: 0,
                    },
                )
            }
        };
    }

    fn end_marked_content(&mut self) {
        let previous = std::mem::replace(&mut self.marked, MarkedContentState::Outside);
        match previous {
            MarkedContentState::Outside => {}
            MarkedContentState::InOtherMarked { depth } => {
                if depth > 1 {
                    self.marked = MarkedContentState::InOtherMarked { depth: depth - 1 };
                }
            }
            MarkedContentState::InTranslationSpan {
                span,
                outer_depth,
                nested_depth,
            } => {
                if nested_depth > 0 {
                    self.marked = MarkedContentState::InTranslationSpan {
                        span,
                        outer_depth,
                        nested_depth: nested_depth - 1,
                    };
                } else {
                    self.finish_translation_span(span);
                    if outer_depth > 0 {
                        self.marked = MarkedContentState::InOtherMarked { depth: outer_depth };
                    }
                }
            }
        }
    }

    fn draw_glyph_run(
        &mut self,
        glyph_run: &GlyphRun<'_, '_>,
        props: DrawProps<'_>,
        draw_mode: &DrawMode,
    ) {
        let signature = FillRunSignature::from_run(glyph_run, props.transform);
        match draw_mode {
            DrawMode::Fill(_) => {
                self.last_fill_run = signature;
            }
            DrawMode::Stroke(_) => {
                if let (Some(prev), Some(curr)) = (self.last_fill_run, signature)
                    && prev.matches(curr)
                {
                    self.last_fill_run = None;
                    return;
                }
                self.last_fill_run = None;
            }
            DrawMode::FillAndStroke(_, _) | DrawMode::Invisible => {
                self.last_fill_run = None;
            }
        }

        let in_translation_span =
            matches!(self.marked, MarkedContentState::InTranslationSpan { .. });
        for glyph in glyph_run.glyphs() {
            if self.glyphs.len() >= MAX_EXTRACTED_GLYPHS {
                break;
            }
            let Some((raw_glyph, uses_translation_font)) =
                self.extract_glyph(glyph, props.transform, in_translation_span)
            else {
                continue;
            };

            if let MarkedContentState::InTranslationSpan { span, .. } = &mut self.marked {
                span.record_glyph(raw_glyph, uses_translation_font);
            } else {
                self.glyphs.push(raw_glyph);
            }
        }
    }
}

pub(super) fn extract_structured_page(page: &Page<'_>) -> PageTextExtraction {
    let (page_w, page_h) = page.render_dimensions();
    let page_bbox = BoundingBox::new(0.0, 0.0, page_w, page_h);
    let allow_translation_spans = page_has_valid_translation_fonts(page);

    let mut device = TextExtractDevice::new(page_bbox, allow_translation_spans);
    {
        let span = info_span!(
            "stext_interpret",
            glyph_count = tracing::field::Empty,
            semantic_spans = tracing::field::Empty,
            duration_ms = tracing::field::Empty,
        );
        let _guard = span.enter();
        let started = Instant::now();

        let initial_transform = page.initial_transform(true).to_kurbo();
        let target = Rect::new(0.0, 0.0, f64::from(page_w), f64::from(page_h));
        let cache = InterpreterCache::new();
        let settings = InterpreterSettings {
            render_content: RenderContent::PAGE,
            ..InterpreterSettings::default()
        };
        let mut context = Context::new(initial_transform, target, &cache, page.xref(), settings);
        interpret_page(page, &mut context, &mut device);

        if let MarkedContentState::InTranslationSpan { span: active, .. } =
            std::mem::replace(&mut device.marked, MarkedContentState::Outside)
        {
            device.finish_translation_span(active);
        }

        span.record("glyph_count", device.glyphs.len());
        span.record("semantic_spans", device.semantic_spans.len());
        span.record("duration_ms", started.elapsed().as_secs_f64() * 1_000.0);
    }

    let glyph_count = device.glyphs.len();
    let blocks = {
        let span = info_span!(
            "stext_cluster",
            glyphs = glyph_count,
            lines = tracing::field::Empty,
            blocks = tracing::field::Empty,
            duration_ms = tracing::field::Empty,
        );
        let _guard = span.enter();
        let started = Instant::now();

        let lines = cluster_glyphs_into_lines(device.glyphs, page_bbox);
        let blocks = cluster_lines_into_blocks(&lines);

        span.record("lines", lines.len());
        span.record("blocks", blocks.len());
        span.record("duration_ms", started.elapsed().as_secs_f64() * 1_000.0);
        blocks
    };

    PageTextExtraction {
        page_bbox,
        blocks,
        semantic_spans: device.semantic_spans,
        glyph_count,
    }
}

fn page_has_valid_translation_fonts(page: &Page<'_>) -> bool {
    let fonts = &page.resources().fonts;
    for key in fonts.keys().take(MAX_PAGE_FONTS_INSPECTED) {
        let Some(font_dict) = fonts.get::<Dict<'_>>(key.as_ref()) else {
            continue;
        };
        let is_type0 = font_dict
            .get::<Name<'_>>(b"Subtype")
            .is_some_and(|subtype| subtype.as_ref() == b"Type0");
        if !is_type0 || !font_dict.contains_key(b"ToUnicode") {
            continue;
        }
        let Some(base_font) = font_dict.get::<Name<'_>>(b"BaseFont") else {
            continue;
        };
        let stripped = strip_subset_prefix(base_font.as_ref());
        let resource = key.as_ref();
        let built_in = matches!(
            (resource, stripped),
            (b"FTransLatin", b"NotoSerif-Regular")
                | (b"FTransArabic", b"NotoNaskhArabic-Regular")
                | (b"FTransHebrew", b"NotoSansHebrew-Regular")
                | (b"FTransSymbols", b"NotoSansSymbols2-Regular")
        );
        let optional =
            resource.starts_with(b"FTransPack") && stripped.starts_with(b"PDFTranslator-");
        if built_in || optional {
            return true;
        }
    }
    false
}

fn glyph_uses_translation_font(glyph: &Glyph<'_>) -> bool {
    let Glyph::Outline(outline) = glyph else {
        return false;
    };
    let Some(data) = outline.font_data() else {
        return false;
    };
    let Some(ps_name) = data.postscript_name.as_deref() else {
        return false;
    };
    let stripped = strip_subset_prefix(ps_name.as_bytes());
    matches!(
        stripped,
        b"NotoSerif-Regular"
            | b"NotoNaskhArabic-Regular"
            | b"NotoSansHebrew-Regular"
            | b"NotoSansSymbols2-Regular"
    ) || stripped.starts_with(b"PDFTranslator-")
}

fn quantize_baseline_angle(a: f64, b: f64) -> BaselineAngle {
    let angle = b.atan2(a).to_degrees();
    if angle.abs() <= 15.0 {
        BaselineAngle::Horizontal
    } else if (angle - 90.0).abs() <= 15.0 {
        BaselineAngle::Rotated90
    } else if angle.abs() >= 165.0 {
        BaselineAngle::Rotated180
    } else if (angle + 90.0).abs() <= 15.0 {
        BaselineAngle::Rotated270
    } else {
        BaselineAngle::Oblique
    }
}

const fn union_bbox(existing: Option<BoundingBox>, next: BoundingBox) -> BoundingBox {
    match existing {
        Some(prev) => BoundingBox {
            x0: prev.x0.min(next.x0),
            y0: prev.y0.min(next.y0),
            x1: prev.x1.max(next.x1),
            y1: prev.y1.max(next.y1),
        },
        None => next,
    }
}

fn glyph_visible_on_page(glyph: &RawGlyph, page: BoundingBox) -> bool {
    let margin = glyph.font_size.max(5.0);
    glyph.bbox.x1 >= page.x0 - margin
        && glyph.bbox.x0 <= page.x1 + margin
        && glyph.bbox.y1 >= page.y0 - margin
        && glyph.bbox.y0 <= page.y1 + margin
}

fn cluster_glyphs_into_lines(glyphs: Vec<RawGlyph>, page_bbox: BoundingBox) -> Vec<ExtractedLine> {
    struct BaselineRow {
        baseline_y: f32,
        ref_font_size: f32,
        glyphs: Vec<RawGlyph>,
    }

    let mut horizontal: Vec<RawGlyph> = glyphs
        .into_iter()
        .filter(|glyph| {
            glyph.angle == BaselineAngle::Horizontal && glyph_visible_on_page(glyph, page_bbox)
        })
        .collect();
    if horizontal.is_empty() {
        return Vec::new();
    }

    horizontal.sort_by(|left, right| {
        left.origin_y
            .total_cmp(&right.origin_y)
            .then_with(|| left.origin_x.total_cmp(&right.origin_x))
            .then_with(|| left.seq.cmp(&right.seq))
    });

    let mut rows: Vec<BaselineRow> = Vec::new();
    for glyph in horizontal {
        let best_row = rows
            .iter()
            .enumerate()
            .rev()
            .take(8)
            .filter_map(|(idx, row)| {
                let tol = 0.35 * glyph.font_size.min(row.ref_font_size);
                let dy = (glyph.origin_y - row.baseline_y).abs();
                (dy <= tol).then_some((idx, dy))
            })
            .min_by(|(_, left_dy), (_, right_dy)| left_dy.total_cmp(right_dy))
            .map(|(idx, _)| idx);

        if let Some(idx) = best_row {
            let row = &mut rows[idx];
            row.glyphs.push(glyph);
        } else if rows.len() < MAX_PAGE_LINES {
            rows.push(BaselineRow {
                baseline_y: glyph.origin_y,
                ref_font_size: glyph.font_size,
                glyphs: vec![glyph],
            });
        }
    }

    let mut lines = Vec::with_capacity(rows.len());
    for mut row in rows {
        row.glyphs.sort_by(|left, right| {
            left.origin_x
                .total_cmp(&right.origin_x)
                .then_with(|| left.seq.cmp(&right.seq))
        });

        // Deduplicate faux-bold / overprint duplicate glyphs at near-identical origins.
        let mut deduped: Vec<RawGlyph> = Vec::with_capacity(row.glyphs.len());
        for glyph in row.glyphs {
            let is_duplicate = !glyph.is_whitespace
                && deduped.iter().rev().take(4).any(|prev| {
                    !prev.is_whitespace
                        && prev.text == glyph.text
                        && (glyph.origin_x - prev.origin_x).abs()
                            <= 0.20 * glyph.em_x.min(prev.em_x)
                        && (glyph.origin_y - prev.origin_y).abs()
                            <= 0.20 * glyph.font_size.min(prev.font_size)
                });
            if !is_duplicate {
                deduped.push(glyph);
            }
        }

        let mut segments: Vec<Vec<RawGlyph>> = Vec::new();
        let mut current_segment: Vec<RawGlyph> = Vec::new();
        let mut last_non_ws_end_x: Option<f32> = None;
        let mut last_non_ws_em_x: f32 = 0.0;

        for glyph in deduped {
            if !glyph.is_whitespace
                && let Some(prev_end_x) = last_non_ws_end_x
            {
                let ref_em_x = last_non_ws_em_x.min(glyph.em_x);
                let gutter = glyph.origin_x - prev_end_x;
                let column_threshold = (2.5 * ref_em_x).max(18.0);
                if gutter > column_threshold && !current_segment.is_empty() {
                    segments.push(std::mem::take(&mut current_segment));
                }
            }
            if !glyph.is_whitespace {
                let end_x = (glyph.origin_x + glyph.advance_x.max(0.0)).max(glyph.bbox.x1);
                last_non_ws_end_x = Some(end_x);
                last_non_ws_em_x = glyph.em_x;
            }
            current_segment.push(glyph);
        }
        if !current_segment.is_empty() {
            segments.push(current_segment);
        }

        for segment in segments {
            if lines.len() >= MAX_PAGE_LINES {
                break;
            }
            if let Some(line) = assemble_line(segment) {
                lines.push(line);
            }
        }
    }

    lines.sort_by(|left, right| {
        left.bbox
            .y0
            .total_cmp(&right.bbox.y0)
            .then_with(|| left.bbox.x0.total_cmp(&right.bbox.x0))
    });
    lines
}

fn assemble_line(mut glyphs: Vec<RawGlyph>) -> Option<ExtractedLine> {
    let mut non_ws_count = 0_usize;
    let mut rtl_chars = 0_usize;
    let mut strong_chars = 0_usize;
    let mut rtl_stream_pairs = 0_usize;
    let mut ltr_stream_pairs = 0_usize;

    let mut prev_non_ws_seq: Option<usize> = None;
    for glyph in &glyphs {
        if glyph.is_whitespace {
            continue;
        }
        non_ws_count += 1;
        if let Some(prev_seq) = prev_non_ws_seq {
            if glyph.seq < prev_seq {
                rtl_stream_pairs += 1;
            } else {
                ltr_stream_pairs += 1;
            }
        }
        prev_non_ws_seq = Some(glyph.seq);
        let (rtl, strong) = glyph.text.count_directional_chars();
        rtl_chars += rtl;
        strong_chars += strong;
    }

    if non_ws_count == 0 {
        return None;
    }

    // Restore logical order when a predominantly RTL line was emitted in
    // right-to-left visual stream order.
    let reverse_rtl_order =
        strong_chars > 0 && rtl_chars * 2 >= strong_chars && rtl_stream_pairs > ltr_stream_pairs;
    if reverse_rtl_order {
        glyphs.reverse();
    }

    let mut text = String::with_capacity(non_ws_count.saturating_mul(2));
    let mut bbox: Option<BoundingBox> = None;
    let mut font_sizes: Vec<f32> = Vec::with_capacity(non_ws_count);
    let mut baselines: Vec<f32> = Vec::with_capacity(non_ws_count);
    let mut prev_non_ws: Option<PrevGlyphSpan> = None;
    let mut pending_space = false;

    for glyph in &glyphs {
        if glyph.is_whitespace {
            if prev_non_ws.is_some() {
                pending_space = true;
            }
            continue;
        }

        let end_x = (glyph.origin_x + glyph.advance_x.max(0.0)).max(glyph.bbox.x1);
        if let Some(prev) = prev_non_ws {
            let ref_em_x = prev.em_width.min(glyph.em_x);
            let gap = if reverse_rtl_order {
                prev.origin - end_x
            } else {
                glyph.origin_x - prev.end
            };
            let needs_space = pending_space || gap > 0.18 * ref_em_x;
            if needs_space && !text.ends_with(' ') {
                text.push(' ');
            }
        }
        pending_space = false;
        glyph.text.push_to(&mut text);
        bbox = Some(union_bbox(bbox, glyph.bbox));
        font_sizes.push(glyph.font_size);
        baselines.push(glyph.origin_y);
        prev_non_ws = Some(PrevGlyphSpan {
            origin: glyph.origin_x,
            end: end_x,
            em_width: glyph.em_x,
        });
    }

    let trimmed = text.trim();
    if trimmed.is_empty() {
        return None;
    }

    let bbox = bbox?;
    let font_size = median_f32(&mut font_sizes).unwrap_or_else(|| bbox.height());
    let baseline_y = median_f32(&mut baselines).unwrap_or(bbox.y1);

    Some(ExtractedLine {
        text: trimmed.to_string(),
        bbox,
        baseline_y,
        font_size,
    })
}

fn cluster_lines_into_blocks(lines: &[ExtractedLine]) -> Vec<ExtractedBlock> {
    struct OpenBlock {
        lines: Vec<ExtractedLine>,
        bbox: BoundingBox,
        font_sizes: Vec<f32>,
    }

    if lines.is_empty() {
        return Vec::new();
    }

    let mut by_baseline: Vec<usize> = (0..lines.len()).collect();
    by_baseline.sort_by(|&left, &right| lines[left].baseline_y.total_cmp(&lines[right].baseline_y));
    let mut rank_by_line = vec![0_usize; lines.len()];
    for (rank, &line_idx) in by_baseline.iter().enumerate() {
        rank_by_line[line_idx] = rank;
    }

    let mut blocks: Vec<OpenBlock> = Vec::new();
    let mut row_siblings: Vec<BoundingBox> = Vec::new();

    for (line_idx, line) in lines.iter().enumerate() {
        row_siblings.clear();
        let max_band = 0.5 * line.font_size;
        let rank = rank_by_line[line_idx];
        let mut cursor = rank;
        while cursor > 0 {
            cursor -= 1;
            let other_idx = by_baseline[cursor];
            let other = &lines[other_idx];
            let dy = (other.baseline_y - line.baseline_y).abs();
            if dy > max_band {
                break;
            }
            if dy <= 0.5 * other.font_size.min(line.font_size) {
                row_siblings.push(other.bbox);
            }
        }
        let mut cursor = rank + 1;
        while cursor < by_baseline.len() {
            let other_idx = by_baseline[cursor];
            let other = &lines[other_idx];
            let dy = (other.baseline_y - line.baseline_y).abs();
            if dy > max_band {
                break;
            }
            if dy <= 0.5 * other.font_size.min(line.font_size) {
                row_siblings.push(other.bbox);
            }
            cursor += 1;
        }

        let has_same_row_sibling = |candidate_bbox: BoundingBox| {
            row_siblings
                .iter()
                .any(|other| other.x0 < candidate_bbox.x1 && candidate_bbox.x0 < other.x1)
        };

        let matching_block = blocks
            .iter()
            .enumerate()
            .filter_map(|(idx, block)| {
                let prev = block.lines.last()?;
                let max_fs = line.font_size.max(prev.font_size);
                let min_fs = line.font_size.min(prev.font_size);
                if min_fs <= 0.0 || max_fs / min_fs > 1.25 {
                    return None;
                }

                let baseline_step = line.baseline_y - prev.baseline_y;
                if baseline_step <= 0.2 * max_fs || baseline_step > 1.72 * max_fs {
                    return None;
                }

                let overlaps_x = line.bbox.x0 < block.bbox.x1 && block.bbox.x0 < line.bbox.x1;
                if !overlaps_x {
                    return None;
                }

                // Do not bridge across a horizontal column split when a sibling line
                // on the same baseline also overlaps the candidate block.
                if has_same_row_sibling(block.bbox) {
                    return None;
                }

                Some((idx, baseline_step))
            })
            .min_by(|(_, left_step), (_, right_step)| left_step.total_cmp(right_step))
            .map(|(idx, _)| idx);

        if let Some(idx) = matching_block {
            let block = &mut blocks[idx];
            block.bbox = union_bbox(Some(block.bbox), line.bbox);
            block.font_sizes.push(line.font_size);
            block.lines.push(line.clone());
        } else if blocks.len() < MAX_PAGE_BLOCKS {
            blocks.push(OpenBlock {
                bbox: line.bbox,
                font_sizes: vec![line.font_size],
                lines: vec![line.clone()],
            });
        }
    }

    blocks
        .into_iter()
        .map(|mut block| {
            let font_size = median_f32(&mut block.font_sizes)
                .unwrap_or_else(|| block.bbox.height())
                .clamp(6.0, 36.0);
            ExtractedBlock {
                lines: block.lines,
                bbox: block.bbox,
                font_size,
            }
        })
        .collect()
}

fn median_f32(values: &mut [f32]) -> Option<f32> {
    if values.is_empty() {
        return None;
    }
    let mid = values.len() / 2;
    let (_, median, _) = values.select_nth_unstable_by(mid, f32::total_cmp);
    Some(*median)
}

const fn is_rtl_char(ch: char) -> bool {
    matches!(
        ch as u32,
        0x0590..=0x05FF
            | 0x0600..=0x06FF
            | 0x0750..=0x077F
            | 0x08A0..=0x08FF
            | 0xFB50..=0xFDFF
            | 0xFE70..=0xFEFF
    )
}

fn decode_utf16_pdf_string(bytes: &[u8]) -> Option<String> {
    let (payload, little_endian) = match bytes {
        [0xFE, 0xFF, payload @ ..] => (payload, false),
        [0xFF, 0xFE, payload @ ..] => (payload, true),
        _ => return None,
    };
    if !payload.len().is_multiple_of(2) {
        return None;
    }
    let units = payload.chunks_exact(2).map(|pair| {
        if little_endian {
            u16::from_le_bytes([pair[0], pair[1]])
        } else {
            u16::from_be_bytes([pair[0], pair[1]])
        }
    });
    char::decode_utf16(units)
        .collect::<std::result::Result<String, _>>()
        .ok()
}
