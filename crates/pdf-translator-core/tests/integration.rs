#![allow(clippy::expect_used, clippy::similar_names, clippy::unwrap_used)]

//! Integration tests for pdf-translator-core
//!
//! These tests verify the end-to-end workflow:
//! - PDF loading and text extraction
//! - Translation with mock backend
//! - Cache hits and misses
//! - PDF overlay creation

use async_trait::async_trait;
use lopdf::{Dictionary, Document as LoDocument, Object, Stream};
use pdf_translator_core::{
    AppConfig, Error, FontPackConfig, FontPackKind, Lang, OverlayOptions, PageIndex, PdfDocument,
    PdfOverlay, PdfTranslator, Result, TextColor, Translator, TranslatorCacheIdentity,
    pdf::{BoundingBox, PageRenderer, SourceLineStructure, TextAlignment, TranslationOverlay},
    translator::TranslatorInfo,
};
use sha2::{Digest, Sha256};
use std::{fmt::Write as _, sync::Arc};

// =============================================================================
// Mock Translator for Testing
// =============================================================================

/// A mock translator that returns predictable translations without network calls.
/// Useful for testing the translation pipeline in isolation.
struct MockTranslator {
    /// Prefix to add to translations for verification
    prefix: String,
    /// Simulate failure if true
    should_fail: bool,
}

impl MockTranslator {
    fn new() -> Self {
        Self {
            prefix: "[TRANSLATED]".to_string(),
            should_fail: false,
        }
    }

    const fn failing() -> Self {
        Self {
            prefix: String::new(),
            should_fail: true,
        }
    }
}

#[async_trait]
impl Translator for MockTranslator {
    fn cache_identity(&self) -> TranslatorCacheIdentity {
        TranslatorCacheIdentity::new("mock", "local", "deterministic")
    }
    async fn translate(&self, _text: &str, _source: &Lang, _target: &Lang) -> Result<String> {
        if self.should_fail {
            return Err(Error::TranslationRequest(
                "Mock translation failure".to_string(),
            ));
        }
        Ok(self.prefix.clone())
    }

    fn name(&self) -> &'static str {
        "mock"
    }

    fn info(&self) -> TranslatorInfo {
        TranslatorInfo { name: "mock" }
    }
}

struct ArabicMockTranslator;

#[async_trait]
impl Translator for ArabicMockTranslator {
    fn cache_identity(&self) -> TranslatorCacheIdentity {
        TranslatorCacheIdentity::new("mock-arabic", "local", "deterministic")
    }

    async fn translate(&self, _text: &str, _source: &Lang, _target: &Lang) -> Result<String> {
        Ok("مَرْحَبًا بالعالم — PDF 2.0".to_string())
    }

    fn name(&self) -> &'static str {
        "mock-arabic"
    }

    fn info(&self) -> TranslatorInfo {
        TranslatorInfo {
            name: "mock-arabic",
        }
    }
}

struct StructuredMockTranslator {
    output: &'static str,
    seen: Arc<std::sync::Mutex<Vec<String>>>,
}

#[async_trait]
impl Translator for StructuredMockTranslator {
    fn cache_identity(&self) -> TranslatorCacheIdentity {
        TranslatorCacheIdentity::new("mock-structured", "local", self.output)
    }

    async fn translate(&self, text: &str, _source: &Lang, _target: &Lang) -> Result<String> {
        self.seen.lock().expect("seen lock").push(text.to_string());
        Ok(self.output.to_string())
    }

    fn name(&self) -> &'static str {
        "mock-structured"
    }

    fn info(&self) -> TranslatorInfo {
        TranslatorInfo {
            name: "mock-structured",
        }
    }
}

// =============================================================================
// Test Fixtures
// =============================================================================

/// Load the test PDF fixture
fn load_test_pdf() -> PdfDocument {
    let pdf_bytes = include_bytes!("fixtures/test.pdf");
    PdfDocument::from_bytes(pdf_bytes.to_vec()).expect("Failed to load test PDF")
}

/// Create a minimal test configuration
fn test_config() -> AppConfig {
    AppConfig {
        cache: pdf_translator_core::config::CacheConfig {
            memory_enabled: true,
            disk_enabled: false,
            ..Default::default()
        },
        ..Default::default()
    }
}

fn inherited_geometry_pdf() -> Vec<u8> {
    let mut doc = LoDocument::with_version("1.7");
    let pages_id = doc.new_object_id();
    let content_id = doc.add_object(Stream::new(Dictionary::new(), Vec::new()));
    let resources_id = doc.add_object(Dictionary::new());
    let page_id = doc.add_object(Dictionary::from_iter([
        ("Type", Object::Name(b"Page".to_vec())),
        ("Parent", Object::Reference(pages_id)),
        ("Contents", Object::Reference(content_id)),
    ]));
    doc.objects.insert(
        pages_id,
        Object::Dictionary(Dictionary::from_iter([
            ("Type", Object::Name(b"Pages".to_vec())),
            ("Kids", Object::Array(vec![Object::Reference(page_id)])),
            ("Count", Object::Integer(1)),
            (
                "MediaBox",
                Object::Array(vec![0.into(), 0.into(), 400.into(), 600.into()]),
            ),
            (
                "CropBox",
                Object::Array(vec![10.into(), 20.into(), 390.into(), 580.into()]),
            ),
            ("Rotate", Object::Integer(90)),
            ("Resources", Object::Reference(resources_id)),
        ])),
    );
    let catalog_id = doc.add_object(Dictionary::from_iter([
        ("Type", Object::Name(b"Catalog".to_vec())),
        ("Pages", Object::Reference(pages_id)),
    ]));
    doc.trailer.set("Root", Object::Reference(catalog_id));
    let mut bytes = Vec::new();
    doc.save_to(&mut bytes).expect("generated PDF should save");
    bytes
}

fn blank_pdf() -> Vec<u8> {
    let mut doc = LoDocument::with_version("1.7");
    let pages_id = doc.new_object_id();
    let content_id = doc.add_object(Stream::new(Dictionary::new(), Vec::new()));
    let page_id = doc.add_object(Dictionary::from_iter([
        ("Type", Object::Name(b"Page".to_vec())),
        ("Parent", Object::Reference(pages_id)),
        ("Contents", Object::Reference(content_id)),
        (
            "MediaBox",
            Object::Array(vec![0.into(), 0.into(), 400.into(), 300.into()]),
        ),
        ("Resources", Object::Dictionary(Dictionary::new())),
    ]));
    doc.objects.insert(
        pages_id,
        Object::Dictionary(Dictionary::from_iter([
            ("Type", Object::Name(b"Pages".to_vec())),
            ("Kids", Object::Array(vec![Object::Reference(page_id)])),
            ("Count", Object::Integer(1)),
        ])),
    );
    let catalog_id = doc.add_object(Dictionary::from_iter([
        ("Type", Object::Name(b"Catalog".to_vec())),
        ("Pages", Object::Reference(pages_id)),
    ]));
    doc.trailer.set("Root", Object::Reference(catalog_id));
    let mut bytes = Vec::new();
    doc.save_to(&mut bytes).expect("blank PDF should save");
    bytes
}

fn text_lines_pdf(lines: &[(f32, f32, &str)]) -> Vec<u8> {
    let mut doc = LoDocument::with_version("1.7");
    let pages_id = doc.new_object_id();
    let font_id = doc.add_object(Dictionary::from_iter([
        ("Type", Object::Name(b"Font".to_vec())),
        ("Subtype", Object::Name(b"Type1".to_vec())),
        ("BaseFont", Object::Name(b"Helvetica".to_vec())),
    ]));
    let mut content = String::from("BT\n/F1 14 Tf\n");
    for (x, y, text) in lines {
        let _ = writeln!(content, "1 0 0 1 {x} {y} Tm\n({text}) Tj");
    }
    content.push_str("ET\n");
    let content_id = doc.add_object(Stream::new(Dictionary::new(), content.into_bytes()));
    let resources = Dictionary::from_iter([(
        "Font",
        Object::Dictionary(Dictionary::from_iter([("F1", Object::Reference(font_id))])),
    )]);
    let page_id = doc.add_object(Dictionary::from_iter([
        ("Type", Object::Name(b"Page".to_vec())),
        ("Parent", Object::Reference(pages_id)),
        ("Contents", Object::Reference(content_id)),
        (
            "MediaBox",
            Object::Array(vec![0.into(), 0.into(), 400.into(), 300.into()]),
        ),
        ("Resources", Object::Dictionary(resources)),
    ]));
    doc.objects.insert(
        pages_id,
        Object::Dictionary(Dictionary::from_iter([
            ("Type", Object::Name(b"Pages".to_vec())),
            ("Kids", Object::Array(vec![Object::Reference(page_id)])),
            ("Count", Object::Integer(1)),
        ])),
    );
    let catalog_id = doc.add_object(Dictionary::from_iter([
        ("Type", Object::Name(b"Catalog".to_vec())),
        ("Pages", Object::Reference(pages_id)),
    ]));
    doc.trailer.set("Root", Object::Reference(catalog_id));
    let mut bytes = Vec::new();
    doc.save_to(&mut bytes).expect("text PDF should save");
    bytes
}

fn text_blocks_pdf(blocks: &[&[(f32, f32, &str)]]) -> Vec<u8> {
    let mut doc = LoDocument::with_version("1.7");
    let pages_id = doc.new_object_id();
    let font_id = doc.add_object(Dictionary::from_iter([
        ("Type", Object::Name(b"Font".to_vec())),
        ("Subtype", Object::Name(b"Type1".to_vec())),
        ("BaseFont", Object::Name(b"Helvetica".to_vec())),
    ]));
    let mut content = String::new();
    for block in blocks {
        content.push_str("BT\n/F1 14 Tf\n");
        let mut previous = None;
        for &(x, y, text) in *block {
            if let Some((previous_x, previous_y)) = previous {
                let _ = writeln!(content, "{} {} Td", x - previous_x, y - previous_y);
            } else {
                let _ = writeln!(content, "1 0 0 1 {x} {y} Tm");
            }
            let _ = writeln!(content, "({text}) Tj");
            previous = Some((x, y));
        }
        content.push_str("ET\n");
    }
    let content_id = doc.add_object(Stream::new(Dictionary::new(), content.into_bytes()));
    let resources = Dictionary::from_iter([(
        "Font",
        Object::Dictionary(Dictionary::from_iter([("F1", Object::Reference(font_id))])),
    )]);
    let page_id = doc.add_object(Dictionary::from_iter([
        ("Type", Object::Name(b"Page".to_vec())),
        ("Parent", Object::Reference(pages_id)),
        ("Contents", Object::Reference(content_id)),
        (
            "MediaBox",
            Object::Array(vec![0.into(), 0.into(), 400.into(), 700.into()]),
        ),
        ("Resources", Object::Dictionary(resources)),
    ]));
    doc.objects.insert(
        pages_id,
        Object::Dictionary(Dictionary::from_iter([
            ("Type", Object::Name(b"Pages".to_vec())),
            ("Kids", Object::Array(vec![Object::Reference(page_id)])),
            ("Count", Object::Integer(1)),
        ])),
    );
    let catalog_id = doc.add_object(Dictionary::from_iter([
        ("Type", Object::Name(b"Catalog".to_vec())),
        ("Pages", Object::Reference(pages_id)),
    ]));
    doc.trailer.set("Root", Object::Reference(catalog_id));
    let mut bytes = Vec::new();
    doc.save_to(&mut bytes).expect("block PDF should save");
    bytes
}

fn meaningful_ink_components(mask: &[bool], width: usize, height: usize) -> Vec<usize> {
    let mut visited = vec![false; mask.len()];
    let mut components = Vec::new();
    for start in 0..mask.len() {
        if !mask[start] || visited[start] {
            continue;
        }
        let mut stack = vec![start];
        visited[start] = true;
        let mut size = 0;
        while let Some(index) = stack.pop() {
            size += 1;
            let x = index % width;
            let y = index / width;
            for delta_y in -1_i32..=1 {
                for delta_x in -1_i32..=1 {
                    if delta_x == 0 && delta_y == 0 {
                        continue;
                    }
                    let next_x = i32::try_from(x).expect("crop x") + delta_x;
                    let next_y = i32::try_from(y).expect("crop y") + delta_y;
                    if next_x < 0
                        || next_y < 0
                        || next_x >= i32::try_from(width).expect("crop width")
                        || next_y >= i32::try_from(height).expect("crop height")
                    {
                        continue;
                    }
                    let next = usize::try_from(next_y).expect("non-negative") * width
                        + usize::try_from(next_x).expect("non-negative");
                    if mask[next] && !visited[next] {
                        visited[next] = true;
                        stack.push(next);
                    }
                }
            }
        }
        if size >= 8 {
            components.push(size);
        }
    }
    components.sort_unstable();
    components
}

// =============================================================================
// PDF Loading Tests
// =============================================================================

#[test]
fn test_pdf_loads_successfully() {
    let doc = load_test_pdf();
    assert!(doc.page_count() > 0, "PDF should have at least one page");
}

#[test]
fn test_pdf_page_count() {
    let doc = load_test_pdf();
    // Test PDF fixture should have exactly 1 page
    assert_eq!(doc.page_count(), 1, "Test PDF should have exactly 1 page");
}

#[test]
fn ordinary_source_extraction_is_unchanged() {
    let bytes = text_lines_pdf(&[(40.0, 240.0, "Ordinary source text")]);
    let doc = PdfDocument::from_bytes(bytes).expect("ordinary source PDF");
    let blocks = pdf_translator_core::pdf::TextExtractor::new(&doc)
        .extract_page_blocks(PageIndex::new(0))
        .expect("ordinary extraction");
    assert_eq!(
        blocks
            .iter()
            .map(|block| block.text.as_str())
            .collect::<Vec<_>>(),
        vec!["Ordinary source text"]
    );
}

#[test]
fn arabic_overlay_extracts_exact_logical_actual_text() {
    let bytes = blank_pdf();
    let translated = "مَرْحَبًا — PDF 2.0 / الإصدار ٢٠٢٦!";
    let overlay = TranslationOverlay {
        bbox: BoundingBox::new(40.0, 40.0, 300.0, 120.0),
        translated: translated.into(),
        font_size: 18.0,
        alignment: TextAlignment::Right,
        source_line_bboxes: Vec::new(),
        source_line_structure: SourceLineStructure::Visual,
    };
    let output = PdfOverlay::new(OverlayOptions {
        language: Some("ar".into()),
        font_size: Some(18.0),
        ..Default::default()
    })
    .apply_overlays(&bytes, PageIndex::new(0), &[overlay])
    .expect("Arabic overlay should produce a valid PDF");
    let mut document = LoDocument::load_mem(&output).expect("output PDF parses");
    let expected = translated.encode_utf16().flat_map(u16::to_be_bytes).fold(
        String::from("FEFF"),
        |mut expected, byte| {
            let _ = write!(expected, "{byte:02X}");
            expected
        },
    );
    let page_id = *document.get_pages().values().next().expect("output page");
    let content = document.get_page_content(page_id);
    let pdf_text = String::from_utf8_lossy(&content);
    assert!(
        pdf_text.contains(&format!(
            "/Span << /PDFTranslator true /ActualText <{expected}>"
        )),
        "generated PDF lacks the project marker and exact logical UTF-16BE ActualText payload"
    );
    let overlay_stream_id = document
        .get_object(page_id)
        .expect("page")
        .as_dict()
        .expect("page dictionary")
        .get(b"Contents")
        .expect("content array")
        .as_array()
        .expect("content array")
        .last()
        .expect("overlay stream")
        .as_reference()
        .expect("overlay stream reference");
    document
        .get_object_mut(overlay_stream_id)
        .expect("overlay stream")
        .as_stream_mut()
        .expect("overlay stream object")
        .compress()
        .expect("overlay content compression");
    let mut compressed_output = Vec::new();
    document
        .save_to(&mut compressed_output)
        .expect("compressed output saves");
    let extracted = pdf_translator_core::pdf::TextExtractor::new(
        &PdfDocument::from_bytes(compressed_output).expect("generated PDF opens"),
    )
    .extract_page_blocks(PageIndex::new(0))
    .expect("generated overlay extracts");
    assert_eq!(
        extracted.len(),
        1,
        "visual glyph text must not be duplicated"
    );
    assert_eq!(extracted[0].text, translated);
    assert!(!extracted[0].text.contains('\u{FFFD}'));
}
#[test]
fn rotated_cropped_overlay_extracts_exact_text_and_page_geometry() {
    let translated = "الإصدار ٢.٠ — rotated PDF";
    let overlay = TranslationOverlay {
        bbox: BoundingBox::new(50.0, 40.0, 350.0, 100.0),
        translated: translated.into(),
        font_size: 18.0,
        alignment: TextAlignment::Right,
        source_line_bboxes: Vec::new(),
        source_line_structure: SourceLineStructure::Visual,
    };
    let output = PdfOverlay::new(OverlayOptions {
        language: Some("ar".into()),
        font_size: Some(18.0),
        ..Default::default()
    })
    .apply_overlays(&inherited_geometry_pdf(), PageIndex::new(0), &[overlay])
    .expect("rotated cropped overlay");
    let document = PdfDocument::from_bytes(output).expect("generated PDF opens");
    let extracted = pdf_translator_core::pdf::TextExtractor::new(&document)
        .extract_page_blocks(PageIndex::new(0))
        .expect("rotated cropped extraction");
    assert_eq!(extracted.len(), 1);
    assert_eq!(extracted[0].text, translated);
    let bbox = extracted[0].bbox;
    assert!(bbox.x0 >= 0.0 && bbox.y0 >= 0.0);
    assert!(bbox.x1 <= 560.0 && bbox.y1 <= 380.0);
    assert!(
        bbox.x0 < 350.0 && bbox.x1 > 50.0 && bbox.y0 < 100.0 && bbox.y1 > 40.0,
        "semantic bbox {bbox:?} must overlap the rotated local overlay region"
    );
}
#[test]
fn third_party_span_actual_text_is_not_intercepted() {
    let mut document =
        LoDocument::load_mem(&text_lines_pdf(&[])).expect("third-party source parses");
    let page_id = *document.get_pages().values().next().expect("page");
    let existing = document
        .get_object(page_id)
        .expect("page object")
        .as_dict()
        .expect("page dictionary")
        .get(b"Contents")
        .expect("existing content")
        .clone();
    let semantic =
        "third party semantic"
            .encode_utf16()
            .fold(String::from("FEFF"), |mut encoded, unit| {
                let _ = write!(encoded, "{unit:04X}");
                encoded
            });
    let marked = format!(
        "/Span << /ActualText <{semantic}> >> BDC\n\
         BT\n/F1 14 Tf\n1 0 0 1 40 240 Tm\n(visible source) Tj\nET\nEMC\n"
    );
    let marked_id = document.add_object(Stream::new(Dictionary::new(), marked.into_bytes()));
    document
        .get_object_mut(page_id)
        .expect("mutable page")
        .as_dict_mut()
        .expect("page dictionary")
        .set(
            "Contents",
            Object::Array(vec![existing, Object::Reference(marked_id)]),
        );
    let mut bytes = Vec::new();
    document.save_to(&mut bytes).expect("third-party PDF saves");
    let source = PdfDocument::from_bytes(bytes).expect("third-party PDF opens");
    let extracted = pdf_translator_core::pdf::TextExtractor::new(&source)
        .extract_page_blocks(PageIndex::new(0))
        .expect("third-party extraction");
    assert_eq!(extracted.len(), 1);
    assert_eq!(extracted[0].text, "visible source");
}
#[test]
fn blank_arabic_overlay_has_local_ink_and_right_anchor() {
    let bytes = blank_pdf();
    let source = PdfDocument::from_bytes(bytes.clone()).expect("blank source");
    let original = PageRenderer::with_scale(&source, 1.0)
        .render_page(PageIndex::new(0))
        .expect("blank raster");
    assert!(
        original
            .pixels()
            .all(|pixel| pixel.0 == [255, 255, 255, 255])
    );
    let bbox = BoundingBox::new(40.0, 40.0, 260.0, 120.0);
    let overlay = TranslationOverlay {
        bbox,
        translated: "مَرْحَبًا Hello ١٢٣".into(),
        font_size: 20.0,
        alignment: TextAlignment::Left,
        source_line_bboxes: Vec::new(),
        source_line_structure: SourceLineStructure::Visual,
    };
    let output = PdfOverlay::new(OverlayOptions {
        language: Some("ar".into()),
        font_size: Some(20.0),
        ..Default::default()
    })
    .apply_overlays(&bytes, PageIndex::new(0), &[overlay])
    .expect("Arabic output");
    let rendered = PdfDocument::from_bytes(output).expect("output parse");
    let image = PageRenderer::with_scale(&rendered, 1.0)
        .render_page(PageIndex::new(0))
        .expect("output raster");
    let dark = |x: u32, y: u32| {
        let pixel = image.get_pixel(x, y).0;
        pixel[0] < 220 || pixel[1] < 220 || pixel[2] < 220
    };
    let mut points = Vec::new();
    for y in 40..120 {
        for x in 0..400 {
            if dark(x, y) {
                points.push((x, y));
            }
        }
    }
    assert!(points.len() > 30, "overlay must produce local ink");
    let min_x = points.iter().map(|(x, _)| *x).min().unwrap();
    let max_x = points.iter().map(|(x, _)| *x).max().unwrap();
    assert!(
        f64::from(min_x) >= f64::from(bbox.x0),
        "ink overflowed left source edge"
    );
    assert!(
        f64::from(max_x) > f64::from(bbox.x0) + 100.0,
        "ink did not extend toward right edge"
    );
    assert!(
        f64::from(max_x) + 20.0 >= f64::from(bbox.x1),
        "RTL ink did not reach the right anchor tolerance"
    );
    assert!(
        f64::from(max_x) <= f64::from(bbox.x1) + 2.0,
        "ink overflowed right source edge"
    );
}

#[test]
fn joined_arabic_raster_differs_from_zwnj_disconnected_letters() {
    let bytes = blank_pdf();
    let bbox = BoundingBox::new(120.0, 40.0, 300.0, 120.0);
    let render_mask = |translated: &str| {
        let overlay = TranslationOverlay {
            bbox,
            translated: translated.into(),
            font_size: 36.0,
            alignment: TextAlignment::Left,
            source_line_bboxes: Vec::new(),
            source_line_structure: SourceLineStructure::Visual,
        };
        let output = PdfOverlay::new(OverlayOptions {
            language: Some("ar".into()),
            font_size: Some(36.0),
            ..Default::default()
        })
        .apply_overlays(&bytes, PageIndex::new(0), &[overlay])
        .expect("Arabic output");
        let rendered = PdfDocument::from_bytes(output).expect("output parse");
        let image = PageRenderer::with_scale(&rendered, 2.0)
            .render_page(PageIndex::new(0))
            .expect("output raster");
        let x0 = 240_u32;
        let y0 = 80_u32;
        let width = 360_usize;
        let height = 160_usize;
        let mut mask = Vec::with_capacity(width * height);
        for y in y0..y0 + u32::try_from(height).expect("height") {
            for x in x0..x0 + u32::try_from(width).expect("width") {
                let pixel = image.get_pixel(x, y).0;
                mask.push(pixel[0] < 200 || pixel[1] < 200 || pixel[2] < 200);
            }
        }
        meaningful_ink_components(&mask, width, height)
    };

    let joined = render_mask("سلام");
    let disconnected = render_mask("س\u{200c}ل\u{200c}ا\u{200c}م");
    assert!(!joined.is_empty() && !disconnected.is_empty());
    assert_ne!(
        joined, disconnected,
        "contextual shaping must change thresholded ink components"
    );
    assert!(
        joined.len() < disconnected.len(),
        "joined Arabic should have fewer meaningful components: joined={joined:?}, disconnected={disconnected:?}"
    );
}

// =============================================================================
// Translation Pipeline Tests

#[test]
fn blank_narrow_arabic_wraps_into_right_anchored_bands() {
    let bytes = blank_pdf();
    let bbox = BoundingBox::new(80.0, 30.0, 220.0, 180.0);
    let overlay = TranslationOverlay {
        bbox,
        translated: "العربية لغة جميلة وممتعة للقراءة والكتابة".into(),
        font_size: 20.0,
        alignment: TextAlignment::Left,
        source_line_bboxes: Vec::new(),
        source_line_structure: SourceLineStructure::Visual,
    };
    let output = PdfOverlay::new(OverlayOptions {
        language: Some("ar".into()),
        font_size: Some(20.0),
        ..Default::default()
    })
    .apply_overlays(&bytes, PageIndex::new(0), &[overlay])
    .expect("wrapped Arabic output");
    let rendered = PdfDocument::from_bytes(output).expect("output parse");
    let image = PageRenderer::with_scale(&rendered, 1.0)
        .render_page(PageIndex::new(0))
        .expect("output raster");
    let mut rows = Vec::new();
    for y in 30..180 {
        let count = (80..220)
            .filter(|&x| {
                let p = image.get_pixel(x, y).0;
                p[0] < 220 || p[1] < 220 || p[2] < 220
            })
            .count();
        if count > 0 {
            rows.push((y, count));
        }
    }
    let mut bands: Vec<(u32, u32)> = Vec::new();
    for (y, _) in rows {
        if let Some((_, end)) = bands.last_mut()
            && y <= *end + 2
        {
            *end = y;
            continue;
        }
        bands.push((y, y));
    }
    assert!(
        bands.len() >= 2,
        "narrow Arabic text should wrap into bands"
    );
    for (start, end) in bands {
        let max_x = (start..=end)
            .flat_map(|y| (80..220).map(move |x| (x, y)))
            .filter(|&(x, y)| {
                let p = image.get_pixel(x, y).0;
                p[0] < 220 || p[1] < 220 || p[2] < 220
            })
            .map(|(x, _)| x)
            .max()
            .expect("band ink");
        assert!(max_x + 20 >= 220);
        assert!(max_x <= 221);
    }
    let outside_ink = (0..400)
        .flat_map(|x| (0..300).map(move |y| (x, y)))
        .filter(|&(x, y)| {
            let inside = (78..=222).contains(&x) && (28..=182).contains(&y);
            let p = image.get_pixel(x, y).0;
            !inside && (p[0] < 220 || p[1] < 220 || p[2] < 220)
        })
        .count();
    assert_eq!(
        outside_ink, 0,
        "wrapped text must not ink outside source bbox"
    );
}
#[test]
fn hebrew_niqqud_mixed_bidi_raster_and_exact_extraction() {
    let bytes = blank_pdf();
    let translated = "שָׁלוֹם PDF 2.0 — מִסְפָּר 2026";
    let bbox = BoundingBox::new(40.0, 40.0, 300.0, 120.0);
    let overlay = TranslationOverlay {
        bbox,
        translated: translated.into(),
        font_size: 20.0,
        alignment: TextAlignment::Left,
        source_line_bboxes: Vec::new(),
        source_line_structure: SourceLineStructure::Visual,
    };
    let output = PdfOverlay::new(OverlayOptions {
        language: Some("he".into()),
        font_size: Some(20.0),
        ..Default::default()
    })
    .apply_overlays(&bytes, PageIndex::new(0), &[overlay])
    .expect("Hebrew mixed-bidi output");

    let document = LoDocument::load_mem(&output).expect("Hebrew PDF parses");
    let structure = format!("{:?}", document.objects);
    assert!(structure.contains("FTransHebrew"));
    assert!(structure.contains("NotoSansHebrew-Regular"));
    assert!(structure.contains("FTransLatin"));
    assert!(
        !structure.contains("FTransSymbols"),
        "unused Symbols2 face must not be embedded"
    );
    assert!(
        output.len() < 1_000_000,
        "Hebrew output unexpectedly large: {} bytes",
        output.len()
    );

    let translated_pdf = PdfDocument::from_bytes(output).expect("Hebrew PDF opens");
    let extracted = pdf_translator_core::pdf::TextExtractor::new(&translated_pdf)
        .extract_page_blocks(PageIndex::new(0))
        .expect("Hebrew extraction");
    assert_eq!(extracted.len(), 1);
    assert_eq!(extracted[0].text, translated);

    let image = PageRenderer::with_scale(&translated_pdf, 1.0)
        .render_page(PageIndex::new(0))
        .expect("Hebrew raster");
    let ink: Vec<_> = (40..120)
        .flat_map(|y| (40..=302).map(move |x| (x, y)))
        .filter(|&(x, y)| {
            let pixel = image.get_pixel(x, y).0;
            pixel[0] < 220 || pixel[1] < 220 || pixel[2] < 220
        })
        .collect();
    assert!(ink.len() > 40, "Hebrew niqqud output must rasterize");
    let max_x = ink.iter().map(|(x, _)| *x).max().expect("Hebrew ink");
    assert!(
        f64::from(max_x) + 20.0 >= f64::from(bbox.x1),
        "mixed RTL Hebrew did not reach the right anchor"
    );
}

#[test]
fn greek_cyrillic_symbols_raster_extract_and_embed_only_used_faces() {
    let bytes = blank_pdf();
    let translated = "Ελληνικά ⏱ Русский; Українська; Български";
    let overlay = TranslationOverlay {
        bbox: BoundingBox::new(30.0, 40.0, 370.0, 130.0),
        translated: translated.into(),
        font_size: 17.0,
        alignment: TextAlignment::Left,
        source_line_bboxes: Vec::new(),
        source_line_structure: SourceLineStructure::Visual,
    };
    let output = PdfOverlay::new(OverlayOptions {
        font_size: Some(17.0),
        ..Default::default()
    })
    .apply_overlays(&bytes, PageIndex::new(0), &[overlay])
    .expect("Greek/Cyrillic/Symbols output");

    let document = LoDocument::load_mem(&output).expect("broad output parses");
    let structure = format!("{:?}", document.objects);
    assert!(structure.contains("FTransLatin"));
    assert!(structure.contains("FTransSymbols"));
    assert!(structure.contains("NotoSansSymbols2-Regular"));
    assert!(!structure.contains("FTransArabic"));
    assert!(!structure.contains("FTransHebrew"));
    assert!(
        output.len() < 1_600_000,
        "Symbols2 output unexpectedly large: {} bytes",
        output.len()
    );

    let translated_pdf = PdfDocument::from_bytes(output).expect("broad output opens");
    let extracted = pdf_translator_core::pdf::TextExtractor::new(&translated_pdf)
        .extract_page_blocks(PageIndex::new(0))
        .expect("broad output extraction");
    assert_eq!(
        extracted
            .iter()
            .map(|block| block.text.as_str())
            .collect::<String>(),
        translated
    );
    let image = PageRenderer::with_scale(&translated_pdf, 1.0)
        .render_page(PageIndex::new(0))
        .expect("broad output raster");
    let ink = image
        .pixels()
        .filter(|pixel| pixel.0[0] < 220 || pixel.0[1] < 220 || pixel.0[2] < 220)
        .count();
    assert!(ink > 80, "Greek/Cyrillic/Symbols output must rasterize");
}

fn assert_optional_pack_raster_and_extracts(
    path: std::path::PathBuf,
    kind: FontPackKind,
    target: &'static str,
    translated: &'static str,
) {
    let mut config = test_config();
    config.target_lang = Lang::new(target);
    config.font_packs = vec![FontPackConfig { kind, path }];
    let registry = pdf_translator_core::FontRegistry::from_config(&config)
        .expect("validated optional pack registry");
    registry
        .validate_target_language(&config.target_lang)
        .expect("optional target is enabled by its validated pack");
    assert!(
        registry
            .available_target_languages()
            .iter()
            .any(|language| language.code == target)
    );
    let overlay = TranslationOverlay {
        bbox: BoundingBox::new(40.0, 40.0, 340.0, 130.0),
        translated: translated.to_string(),
        font_size: 24.0,
        alignment: TextAlignment::Left,
        source_line_bboxes: Vec::new(),
        source_line_structure: SourceLineStructure::Visual,
    };
    let output = PdfOverlay::from_config(
        OverlayOptions {
            language: Some(target.to_string()),
            ..Default::default()
        },
        &config,
    )
    .expect("validated optional pack")
    .apply_overlays(&blank_pdf(), PageIndex::new(0), &[overlay])
    .expect("optional-script overlay");
    let document = PdfDocument::from_bytes(output).expect("translated output opens");
    let extracted = pdf_translator_core::pdf::TextExtractor::new(&document)
        .extract_page_blocks(PageIndex::new(0))
        .expect("optional-script text extracts");
    assert_eq!(
        extracted
            .iter()
            .map(|block| block.text.as_str())
            .collect::<String>(),
        translated
    );
    let image = PageRenderer::with_scale(&document, 1.0)
        .render_page(PageIndex::new(0))
        .expect("optional-script output rasters");
    let ink = image
        .pixels()
        .filter(|pixel| pixel.0[0] < 220 || pixel.0[1] < 220 || pixel.0[2] < 220)
        .count();
    assert!(ink > 30, "optional-script output must contain visible ink");
}

fn sha256_hex(bytes: &[u8]) -> String {
    Sha256::digest(bytes)
        .iter()
        .fold(String::with_capacity(64), |mut output, byte| {
            let _ = write!(output, "{byte:02x}");
            output
        })
}

#[test]
fn optional_script_fixture_hashes_match_provenance() {
    let fixtures = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/fonts");
    for (name, expected) in [
        (
            "NotoSansSC-Regular.ttf",
            "812bcef5d659210d8cd6ebf74169cf72b3c4d08ced24b048d8d71e3eff965b6b",
        ),
        (
            "NotoSansSC-OFL.txt",
            "6a73f9541c2de74158c0e7cf6b0a58ef774f5a780bf191f2d7ec9cc53efe2bf2",
        ),
        (
            "NotoSansDevanagari-Regular.ttf",
            "385e78e6359a9d88a0f243d53b1209d7548361ba2194e2b9ec779bcaa7e8949d",
        ),
        (
            "NotoSansThai-Regular.ttf",
            "404ddfb5ed0aaa6b6ec8a85700d682978992062d67da93903967b56cbd9a4acc",
        ),
    ] {
        let bytes = std::fs::read(fixtures.join(name)).expect("read optional font fixture");
        assert_eq!(sha256_hex(&bytes), expected);
    }
}

#[test]
fn indic_and_thai_optional_packs_shape_raster_and_extract_exactly() {
    let fixtures = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/fonts");
    assert_optional_pack_raster_and_extracts(
        fixtures.join("NotoSansDevanagari-Regular.ttf"),
        FontPackKind::NotoSansDevanagari,
        "hi",
        "हिन्दी भाषा",
    );
    assert_optional_pack_raster_and_extracts(
        fixtures.join("NotoSansThai-Regular.ttf"),
        FontPackKind::NotoSansThai,
        "th",
        "ภาษาไทย",
    );
}

#[test]
fn cjk_optional_pack_shapes_rasters_and_extracts_exactly() {
    let fixture = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/fonts/NotoSansSC-Regular.ttf");
    assert_optional_pack_raster_and_extracts(
        fixture,
        FontPackKind::NotoCjkSc,
        "zh-CN",
        "中文汉字，。",
    );
}

#[test]
fn mixed_overlay_has_two_structural_type0_fonts() {
    let bytes = blank_pdf();
    let overlay = TranslationOverlay {
        bbox: BoundingBox::new(40.0, 40.0, 300.0, 140.0),
        translated: "مَرْحَبًا Hello ١٢٣".into(),
        font_size: 20.0,
        alignment: TextAlignment::Left,
        source_line_bboxes: Vec::new(),
        source_line_structure: SourceLineStructure::Visual,
    };
    let output = PdfOverlay::new(OverlayOptions {
        language: Some("ar".into()),
        font_size: Some(20.0),
        ..Default::default()
    })
    .apply_overlays(&bytes, PageIndex::new(0), &[overlay])
    .expect("mixed output");
    let document = LoDocument::load_mem(&output).expect("lopdf parse");
    let structure = format!("{:?}", document.objects);
    for marker in [
        "FTransLatin",
        "FTransArabic",
        "CIDFontType2",
        "FontDescriptor",
        "FontFile2",
        "CIDToGIDMap",
        "ToUnicode",
    ] {
        assert!(
            structure.contains(marker),
            "missing structural marker {marker}"
        );
    }
    assert!(structure.contains("NotoSerif-Regular"));
    assert!(structure.contains("NotoNaskhArabic-Regular"));

    let page_id = *document.get_pages().get(&1).expect("page");
    let page = document
        .get_object(page_id)
        .expect("page object")
        .as_dict()
        .expect("page dictionary");
    let resources = page
        .get(b"Resources")
        .expect("resources")
        .as_dict()
        .expect("resource dictionary");
    let fonts = resources
        .get(b"Font")
        .expect("fonts")
        .as_dict()
        .expect("font dictionary");
    for (resource_name, base_font) in [
        (b"FTransLatin".as_slice(), b"NotoSerif-Regular".as_slice()),
        (
            b"FTransArabic".as_slice(),
            b"NotoNaskhArabic-Regular".as_slice(),
        ),
    ] {
        let type0_id = fonts
            .get(resource_name)
            .expect("font resource")
            .as_reference()
            .expect("font reference");
        let type0 = document
            .get_object(type0_id)
            .expect("Type0 object")
            .as_dict()
            .expect("Type0 dictionary");
        assert_eq!(
            type0.get(b"Subtype").expect("Type0 subtype"),
            &Object::Name(b"Type0".to_vec())
        );
        let type0_base_font = type0
            .get(b"BaseFont")
            .expect("Type0 BaseFont")
            .as_name()
            .expect("Type0 BaseFont name");
        assert!(
            type0_base_font.len() == 7 + base_font.len()
                && type0_base_font[6] == b'+'
                && type0_base_font[..6].iter().all(u8::is_ascii_uppercase)
                && &type0_base_font[7..] == base_font,
            "expected ISO 32000-1 subset prefix on Type0 BaseFont, got {:?}",
            String::from_utf8_lossy(type0_base_font)
        );
        let cmap_id = type0
            .get(b"ToUnicode")
            .expect("ToUnicode")
            .as_reference()
            .expect("ToUnicode reference");
        let cmap = document
            .get_object(cmap_id)
            .expect("ToUnicode object")
            .as_stream()
            .expect("ToUnicode stream")
            .decompressed_content()
            .expect("ToUnicode content");
        let cmap = String::from_utf8(cmap).expect("ASCII CMap");
        assert!(cmap.contains("beginbfchar"));

        let descendant_id = type0
            .get(b"DescendantFonts")
            .expect("descendants")
            .as_array()
            .expect("descendant array")[0]
            .as_reference()
            .expect("CIDFont reference");
        let cid_font = document
            .get_object(descendant_id)
            .expect("CIDFont")
            .as_dict()
            .expect("CIDFont dictionary");
        assert_eq!(
            cid_font.get(b"BaseFont").expect("CIDFont BaseFont"),
            &Object::Name(type0_base_font.to_vec())
        );
        let descriptor_id = cid_font
            .get(b"FontDescriptor")
            .expect("descriptor")
            .as_reference()
            .expect("descriptor reference");
        let descriptor = document
            .get_object(descriptor_id)
            .expect("descriptor object")
            .as_dict()
            .expect("descriptor dictionary");
        assert_eq!(
            descriptor.get(b"FontName").expect("descriptor FontName"),
            &Object::Name(type0_base_font.to_vec())
        );
        let cid_map_id = cid_font
            .get(b"CIDToGIDMap")
            .expect("CIDToGID")
            .as_reference()
            .expect("CIDToGID reference");
        let cid_map = document
            .get_object(cid_map_id)
            .expect("CIDToGID object")
            .as_stream()
            .expect("CIDToGID stream")
            .decompressed_content()
            .expect("CIDToGID content");
        assert_eq!(&cid_map[..2], &[0, 0]);
        assert!(cid_map[2..].chunks_exact(2).all(|gid| gid != [0_u8, 0_u8]));

        if resource_name == b"FTransArabic" {
            assert!(
                cmap.contains("<0645064E>"),
                "Arabic ToUnicode must retain the full meem+fatha cluster"
            );
        }
    }
}
#[tokio::test]
async fn test_translate_page_with_mock() {
    let doc = load_test_pdf();
    let config = test_config();
    let translator = Arc::new(MockTranslator::new());

    let pdf_translator =
        PdfTranslator::with_translator(translator, config).expect("Should create translator");

    let result = pdf_translator.translate_page(&doc, PageIndex::new(0)).await;
    assert!(
        result.is_ok(),
        "Translation should succeed: {:?}",
        result.err()
    );

    let translated = result.unwrap();
    assert_eq!(translated.page, PageIndex::new(0));
    assert!(
        !translated.pdf_bytes.is_empty(),
        "Should produce PDF output"
    );
    assert!(
        !translated.from_cache,
        "First translation should not be from cache"
    );
}

#[tokio::test]
async fn pdf_translator_renders_mocked_arabic_end_to_end() {
    let doc = load_test_pdf();
    let mut config = test_config();
    config.target_lang = Lang::new("ar");
    let translator = Arc::new(ArabicMockTranslator);
    let pdf_translator =
        PdfTranslator::with_translator(translator, config).expect("Arabic target is enabled");

    let translated = pdf_translator
        .translate_page(&doc, PageIndex::new(0))
        .await
        .expect("Arabic page translation");
    let output = PdfDocument::from_bytes(translated.pdf_bytes).expect("translated PDF parses");
    let image = PageRenderer::with_scale(&output, 1.0)
        .render_page(PageIndex::new(0))
        .expect("translated PDF rasters");
    assert!(
        image
            .pixels()
            .any(|pixel| pixel.0[0] < 220 || pixel.0[1] < 220 || pixel.0[2] < 220)
    );
    let expected = "مَرْحَبًا".encode_utf16().flat_map(u16::to_be_bytes).fold(
        String::from("FEFF"),
        |mut expected, byte| {
            let _ = write!(expected, "{byte:02X}");
            expected
        },
    );
    let document = LoDocument::load_mem(output.bytes()).expect("output structure parses");
    let page_id = *document.get_pages().values().next().expect("output page");
    let content = document.get_page_content(page_id);
    assert!(String::from_utf8_lossy(&content).contains(&format!("/ActualText <{expected}")));
}

fn overlay_line_origins(pdf_bytes: &[u8]) -> Vec<(f32, f32)> {
    let document = LoDocument::load_mem(pdf_bytes).expect("overlay PDF parses");
    let page_id = *document.get_pages().values().next().expect("overlay page");
    let content = document.get_page_content(page_id);
    String::from_utf8_lossy(&content)
        .split("/Span << /PDFTranslator true")
        .skip(1)
        .filter_map(|span| {
            let matrix = span.lines().find(|line| line.ends_with(" Tm"))?;
            let values: Vec<&str> = matrix.split_whitespace().collect();
            Some((values.get(4)?.parse().ok()?, values.get(5)?.parse().ok()?))
        })
        .collect()
}

fn verse_source() -> PdfDocument {
    PdfDocument::from_bytes(text_lines_pdf(&[
        (42.0, 250.0, "Cricket sang"),
        (67.0, 231.0, "through summer"),
        (51.0, 211.0, "winter arrived"),
        (78.0, 190.0, "nothing remained"),
    ]))
    .expect("verse PDF opens")
}

fn promoted_group_source() -> PdfDocument {
    let blocks: &[&[(f32, f32, &str)]] = &[
        &[(96.0, 620.0, "THE CICADA AND THE ANT")],
        &[(96.8, 500.0, "The cicada having sung")],
        &[(120.8, 472.0, "All summer")],
        &[
            (96.3, 444.0, "Found herself destitute"),
            (96.3, 430.0, "when winter came"),
        ],
        &[
            (96.1, 402.0, "Not a single little morsel"),
            (96.1, 388.0, "of fly or worm"),
        ],
        &[(96.1, 360.0, "She cried of hunger")],
        &[(96.5, 332.0, "to her ant neighbor")],
        &[(95.8, 304.0, "asking for a loan")],
        &[(96.1, 276.0, "of grain to survive")],
    ];
    PdfDocument::from_bytes(text_blocks_pdf(blocks)).expect("grouped verse PDF opens")
}

#[tokio::test]
async fn page_promoted_group_sends_preserved_newlines_to_translator() {
    let doc = promoted_group_source();
    let blocks = pdf_translator_core::pdf::TextExtractor::new(&doc)
        .extract_page_blocks(PageIndex::new(0))
        .expect("grouped verse extracts");
    assert_eq!(blocks.len(), 9, "{blocks:#?}");
    assert_eq!(
        blocks[0].line_structure,
        SourceLineStructure::Visual,
        "the separated title is not part of the stanza"
    );
    assert!(
        blocks[1..]
            .iter()
            .all(|block| block.line_structure == SourceLineStructure::Semantic),
        "{blocks:#?}"
    );
    let expected_multiline = blocks[1..]
        .iter()
        .filter(|block| block.line_count == 2)
        .map(|block| block.text.clone())
        .collect::<Vec<_>>();
    assert_eq!(expected_multiline.len(), 2);
    assert!(
        expected_multiline.iter().all(|text| text.contains('\n')),
        "{expected_multiline:#?}"
    );

    let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
    let translator = Arc::new(StructuredMockTranslator {
        output: "translated",
        seen: seen.clone(),
    });
    PdfTranslator::with_translator(translator, test_config())
        .expect("translator")
        .translate_page_force(&doc, PageIndex::new(0), true)
        .await
        .expect("promoted grouped verse translates");
    let seen = seen.lock().expect("seen lock").clone();
    for expected in expected_multiline {
        assert!(
            seen.contains(&expected),
            "translator did not receive newline-preserved block {expected:?}: {seen:#?}"
        );
    }
}

#[test]
fn prose_visual_wraps_join_text_but_retain_real_line_regions() {
    let doc = PdfDocument::from_bytes(text_lines_pdf(&[
        (40.0, 250.0, "Ordinary prose reaches the column edge"),
        (40.0, 231.0, "and hayro reports another visual line"),
        (40.0, 212.0, "before the paragraph ends."),
    ]))
    .expect("prose PDF opens");

    let blocks = pdf_translator_core::pdf::TextExtractor::new(&doc)
        .extract_page_blocks(PageIndex::new(0))
        .expect("prose extracts");
    assert_eq!(blocks.len(), 1);
    assert_eq!(
        blocks[0].text,
        "Ordinary prose reaches the column edge and hayro reports another visual line before the paragraph ends."
    );
    assert_eq!(blocks[0].line_bboxes.len(), 3);
}

#[tokio::test]
async fn matched_verse_translation_preserves_extracted_line_regions_through_render() {
    let doc = verse_source();
    let blocks = pdf_translator_core::pdf::TextExtractor::new(&doc)
        .extract_page_blocks(PageIndex::new(0))
        .expect("verse extracts");
    assert_eq!(blocks.len(), 1);
    assert_eq!(blocks[0].line_bboxes.len(), 4, "{:#?}", blocks[0]);
    assert_eq!(
        blocks[0].text,
        "Cricket sang\nthrough summer\nwinter arrived\nnothing remained"
    );
    let expected_xs: Vec<f32> = blocks[0].line_bboxes.iter().map(|line| line.x0).collect();

    let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
    let translator = Arc::new(StructuredMockTranslator {
        output: "Song\nsummer\nCold\nleft",
        seen: seen.clone(),
    });
    let translated = PdfTranslator::with_translator(translator, test_config())
        .expect("translator")
        .translate_page_force(&doc, PageIndex::new(0), true)
        .await
        .expect("matched verse translates");
    assert_eq!(
        seen.lock().expect("seen lock").as_slice(),
        &[blocks[0].text.clone()]
    );
    let origins = overlay_line_origins(&translated.pdf_bytes);
    assert_eq!(origins.len(), expected_xs.len());
    for ((x, _), expected_x) in origins.iter().zip(expected_xs) {
        assert!(
            (x - expected_x).abs() < 0.75,
            "expected x {expected_x}, got {x}"
        );
    }
    let output = PdfDocument::from_bytes(translated.pdf_bytes).expect("output PDF opens");
    PageRenderer::with_scale(&output, 1.0)
        .render_page(PageIndex::new(0))
        .expect("matched verse renders");
}

#[tokio::test]
async fn changed_verse_line_count_reflows_as_a_paragraph_through_render() {
    let doc = verse_source();
    let source_block = pdf_translator_core::pdf::TextExtractor::new(&doc)
        .extract_page_blocks(PageIndex::new(0))
        .expect("verse extracts")
        .pop()
        .expect("verse block");
    let translator = Arc::new(StructuredMockTranslator {
        output: "A translated paragraph with fewer explicit lines",
        seen: Arc::new(std::sync::Mutex::new(Vec::new())),
    });
    let translated = PdfTranslator::with_translator(translator, test_config())
        .expect("translator")
        .translate_page_force(&doc, PageIndex::new(0), true)
        .await
        .expect("changed verse translates");

    let origins = overlay_line_origins(&translated.pdf_bytes);
    assert!(!origins.is_empty());
    assert!(
        origins
            .iter()
            .all(|(x, _)| (x - source_block.bbox.x0).abs() < 0.75)
    );
    let output = PdfDocument::from_bytes(translated.pdf_bytes).expect("output PDF opens");
    PageRenderer::with_scale(&output, 1.0)
        .render_page(PageIndex::new(0))
        .expect("reflowed paragraph renders");
}

#[tokio::test]
async fn test_translation_error_handling() {
    let doc = load_test_pdf();
    let config = test_config();
    let translator = Arc::new(MockTranslator::failing());

    let pdf_translator =
        PdfTranslator::with_translator(translator, config).expect("Should create translator");

    let result = pdf_translator.translate_page(&doc, PageIndex::new(0)).await;

    // The fixture page contains extractable text, so the failing mock is
    // invoked and its error must propagate out of the pipeline.
    let err = result.expect_err("failing translator error must propagate from the pipeline");
    assert!(
        format!("{err}").contains("Mock translation failure"),
        "Should contain mock error message, got: {err}"
    );
}

// =============================================================================
// Cache Tests
// =============================================================================

#[tokio::test]
async fn test_cache_hit_on_second_translation() {
    let doc = load_test_pdf();
    let config = test_config();
    let translator = Arc::new(MockTranslator::new());

    let pdf_translator =
        PdfTranslator::with_translator(translator, config).expect("Should create translator");

    // First translation - should not be cached
    let first = pdf_translator
        .translate_page(&doc, PageIndex::new(0))
        .await
        .expect("First translation should succeed");
    assert!(
        !first.from_cache,
        "First translation should not be from cache"
    );

    // Second translation - should be cached
    let second = pdf_translator
        .translate_page(&doc, PageIndex::new(0))
        .await
        .expect("Second translation should succeed");
    assert!(second.from_cache, "Second translation should be from cache");

    // Both should produce the same output
    assert_eq!(
        first.pdf_bytes, second.pdf_bytes,
        "Cached result should match original"
    );
}

#[tokio::test]
async fn test_force_bypasses_cache() {
    let doc = load_test_pdf();
    let config = test_config();
    let translator = Arc::new(MockTranslator::new());

    let pdf_translator =
        PdfTranslator::with_translator(translator, config).expect("Should create translator");

    // First translation
    let _ = pdf_translator
        .translate_page(&doc, PageIndex::new(0))
        .await
        .expect("First translation should succeed");

    // Force re-translation - should bypass cache
    let forced = pdf_translator
        .translate_page_force(&doc, PageIndex::new(0), true)
        .await
        .expect("Forced translation should succeed");
    assert!(!forced.from_cache, "Forced translation should bypass cache");
}

// =============================================================================
// PDF Overlay Tests
// =============================================================================

#[test]
fn test_overlay_creates_valid_pdf() {
    let doc = load_test_pdf();
    let options = OverlayOptions::default();
    let overlay = PdfOverlay::new(options);

    // Create overlay with empty translations (just tests PDF manipulation)
    let result = overlay.apply_overlays(doc.bytes(), PageIndex::new(0), &[]);
    assert!(
        result.is_ok(),
        "Should create overlay PDF: {:?}",
        result.err()
    );

    let pdf_bytes = result.unwrap();
    assert!(!pdf_bytes.is_empty(), "Should produce non-empty PDF");

    // Verify it's a valid PDF by checking magic bytes
    assert!(pdf_bytes.starts_with(b"%PDF"), "Output should be valid PDF");
}

#[test]
fn test_overlay_with_translation() {
    let doc = load_test_pdf();
    let options = OverlayOptions::default();
    let overlay = PdfOverlay::new(options);

    // Create a simple translation overlay
    let overlays = vec![pdf_translator_core::pdf::overlay::TranslationOverlay {
        bbox: pdf_translator_core::pdf::BoundingBox::new(100.0, 100.0, 300.0, 120.0),
        translated: "Translated text".to_string(),
        font_size: 12.0,
        alignment: pdf_translator_core::pdf::TextAlignment::Left,
        source_line_bboxes: Vec::new(),
        source_line_structure: SourceLineStructure::Visual,
    }];

    let pdf_bytes = overlay
        .apply_overlays(doc.bytes(), PageIndex::new(0), &overlays)
        .expect("Should create overlay with translations");

    // The output must be a real, structurally sound PDF: parse it and inspect
    // the page tree and page content, not just the returned bytes.
    let document = LoDocument::load_mem(&pdf_bytes).expect("output PDF parses");
    assert!(
        !document.get_pages().is_empty(),
        "output PDF should have at least one page"
    );

    let page_id = *document.get_pages().get(&1).expect("page 1");
    let page = document
        .get_object(page_id)
        .expect("page object")
        .as_dict()
        .expect("page dictionary");
    let contents = page.get(b"Contents").expect("page Contents");
    assert!(
        matches!(contents, Object::Stream(_) | Object::Array(_)),
        "page Contents must be a stream or array of streams, got: {contents:?}"
    );
    if let Object::Array(arr) = contents {
        assert!(!arr.is_empty(), "page Contents array must not be empty");
    }

    // Trailer Root must resolve to a Catalog whose Pages tree is intact.
    let root_id = document
        .trailer
        .get(b"Root")
        .expect("Root")
        .as_reference()
        .expect("Root reference");
    let root = document
        .get_object(root_id)
        .expect("Root object")
        .as_dict()
        .expect("Root dictionary");
    let pages_ref = root
        .get(b"Pages")
        .expect("Pages")
        .as_reference()
        .expect("Pages reference");
    let pages_dict = document
        .get_object(pages_ref)
        .expect("pages object")
        .as_dict()
        .expect("pages dictionary");
    assert!(
        matches!(pages_dict.get(b"Type"), Ok(Object::Name(name)) if name == b"Pages"),
        "trailer Root must resolve to a Catalog with a /Pages tree"
    );
}

#[test]
fn translated_page_materializes_inherited_geometry_and_resources() {
    let input = inherited_geometry_pdf();
    let output = PdfOverlay::new(OverlayOptions::default())
        .apply_overlays(&input, PageIndex::new(0), &[])
        .expect("inherited page should produce a standalone PDF");
    let parsed = LoDocument::load_mem(&output).expect("output should parse");
    let page_id = *parsed.get_pages().get(&1).expect("output page");
    let page = parsed
        .get_object(page_id)
        .expect("page object")
        .as_dict()
        .expect("page dictionary");

    assert!(page.get(b"MediaBox").is_ok());
    assert!(page.get(b"CropBox").is_ok());
    assert!(page.get(b"Resources").is_ok());
    assert_eq!(
        page.get(b"Rotate")
            .expect("materialized rotation")
            .as_i64()
            .expect("integer rotation"),
        90
    );
}

#[test]
fn translated_overlay_is_searchable_as_unicode() {
    let doc = load_test_pdf();
    let translated = "Žlutý café";
    let overlays = vec![pdf_translator_core::pdf::overlay::TranslationOverlay {
        bbox: pdf_translator_core::pdf::BoundingBox::new(40.0, 40.0, 500.0, 90.0),
        translated: translated.to_string(),
        font_size: 16.0,
        alignment: pdf_translator_core::pdf::TextAlignment::Left,
        source_line_bboxes: Vec::new(),
        source_line_structure: SourceLineStructure::Visual,
    }];
    let output = PdfOverlay::new(OverlayOptions::default())
        .apply_overlays(doc.bytes(), PageIndex::new(0), &overlays)
        .expect("Unicode overlay should be created");
    let output_doc = PdfDocument::from_bytes(output).expect("overlay output should open");
    let blocks = pdf_translator_core::pdf::TextExtractor::new(&output_doc)
        .extract_page_blocks(PageIndex::new(0));
    let extracted = blocks
        .expect("overlay text should extract")
        .into_iter()
        .map(|block| block.text)
        .collect::<Vec<_>>()
        .join(" ");
    assert!(
        extracted.contains(translated),
        "extracted overlay text did not preserve Unicode: {extracted:?}"
    );
}

// =============================================================================
// Page Rendering Tests
// =============================================================================

#[test]
fn test_render_page_png() {
    let doc = load_test_pdf();
    let result = pdf_translator_core::render_page(&doc, PageIndex::new(0), 1.0);

    assert!(result.is_ok(), "Should render page: {:?}", result.err());

    let png_bytes = result.unwrap();
    assert!(!png_bytes.is_empty(), "Should produce non-empty PNG");

    // Check PNG magic bytes
    assert!(
        png_bytes.starts_with(&[0x89, 0x50, 0x4E, 0x47]),
        "Output should be valid PNG"
    );
}

#[cfg(feature = "webp")]
#[test]
fn test_render_page_webp() {
    let doc = load_test_pdf();
    let result = pdf_translator_core::render_page_webp(&doc, PageIndex::new(0), 1.0);

    assert!(
        result.is_ok(),
        "Should render page as WebP: {:?}",
        result.err()
    );

    let webp_bytes = result.unwrap();
    assert!(!webp_bytes.is_empty(), "Should produce non-empty WebP");

    // Check WebP magic bytes (RIFF....WEBP)
    assert!(
        webp_bytes.starts_with(b"RIFF") && webp_bytes.len() > 12 && &webp_bytes[8..12] == b"WEBP",
        "Output should be valid WebP"
    );
}

#[test]
fn rasterization_rejects_unbounded_scale_before_allocation() {
    let doc = load_test_pdf();
    let renderer = pdf_translator_core::pdf::PageRenderer::with_scale(&doc, 1_000_000.0);
    assert!(renderer.page_size(PageIndex::new(0)).is_err());
    #[cfg(feature = "webp")]
    assert!(renderer.render_page_webp(PageIndex::new(0)).is_err());
}

#[test]
fn cloned_document_remains_renderable_after_original_drop() {
    let original = load_test_pdf();
    let cloned = original.clone();
    drop(original);
    let rendered = pdf_translator_core::render_page(&cloned, PageIndex::new(0), 1.0)
        .expect("cloned document owns its source bytes");
    assert!(rendered.starts_with(&[0x89, b'P', b'N', b'G']));
}
// =============================================================================
// Error Handling Tests
// =============================================================================

#[test]
fn test_invalid_page_number() {
    let doc = load_test_pdf();
    let options = OverlayOptions::default();
    let overlay = PdfOverlay::new(options);

    // Try to access a page that doesn't exist
    let page_count = doc.page_count();
    let out_of_range = PageIndex::try_from(page_count + 100).expect("within i32::MAX");
    let result = overlay.apply_overlays(doc.bytes(), out_of_range, &[]);

    assert!(result.is_err(), "Should fail for invalid page number");
}

#[test]
fn test_invalid_pdf_bytes() {
    let result = PdfDocument::from_bytes(vec![0, 1, 2, 3]);
    assert!(result.is_err(), "Should fail for invalid PDF bytes");
}

#[test]
fn test_empty_pdf_bytes() {
    let result = PdfDocument::from_bytes(vec![]);
    assert!(result.is_err(), "Should fail for empty PDF bytes");
}

#[test]
fn leaked_pdf_text_state_does_not_squish_overlay_text() {
    let clean_pdf = blank_pdf();

    // Build an identical PDF whose content stream leaves unbalanced horizontal
    // scaling (50 Tz), char/word spacing, invisible render mode (3 Tr), and rise
    // outside any q/Q pair, mimicking archive.org OCR streams.
    let mut leaked_doc = LoDocument::load_mem(&clean_pdf).expect("blank PDF parses");
    let page_id = *leaked_doc.get_pages().values().next().expect("page 1");
    let leak_stream_id = leaked_doc.add_object(Stream::new(
        Dictionary::new(),
        b"50 Tz 4 Tc 8 Tw 3 Tr 5 Ts\n".to_vec(),
    ));
    leaked_doc
        .get_object_mut(page_id)
        .expect("page object")
        .as_dict_mut()
        .expect("page dict")
        .set("Contents", Object::Reference(leak_stream_id));
    let mut leaked_pdf = Vec::new();
    leaked_doc
        .save_to(&mut leaked_pdf)
        .expect("leaked PDF saves");

    let overlay = TranslationOverlay {
        bbox: BoundingBox::new(40.0, 40.0, 340.0, 100.0),
        translated: "The cicada having sung".to_string(),
        font_size: 14.0,
        alignment: TextAlignment::Left,
        source_line_bboxes: Vec::new(),
        source_line_structure: SourceLineStructure::Visual,
    };
    let engine = PdfOverlay::new(OverlayOptions {
        text_color: TextColor::blue(),
        language: Some("en".to_string()),
        ..Default::default()
    });

    let clean_out = engine
        .apply_overlays(
            &clean_pdf,
            PageIndex::new(0),
            std::slice::from_ref(&overlay),
        )
        .expect("clean overlay");
    let leaked_out = engine
        .apply_overlays(&leaked_pdf, PageIndex::new(0), &[overlay])
        .expect("leaked overlay");

    let measure_blue = |bytes: Vec<u8>| {
        let doc = PdfDocument::from_bytes(bytes).expect("open overlaid PDF");
        let img = PageRenderer::with_scale(&doc, 2.0)
            .render_page_rgb(PageIndex::new(0))
            .expect("render overlaid PDF");
        let mut count = 0_usize;
        let mut min_x = u32::MAX;
        let mut max_x = 0_u32;
        for (x, _, px) in img.enumerate_pixels() {
            if i16::from(px.0[2]) > 100
                && i16::from(px.0[2]) - i16::from(px.0[0]) > 45
                && i16::from(px.0[2]) - i16::from(px.0[1]) > 45
            {
                count += 1;
                min_x = min_x.min(x);
                max_x = max_x.max(x);
            }
        }
        (count, min_x, max_x)
    };

    let (clean_count, clean_min_x, clean_max_x) = measure_blue(clean_out);
    let (leaked_count, leaked_min_x, leaked_max_x) = measure_blue(leaked_out);
    assert!(clean_count > 200, "control overlay must render blue ink");
    assert_eq!(
        (leaked_count, leaked_min_x, leaked_max_x),
        (clean_count, clean_min_x, clean_max_x),
        "unbalanced 50 Tz / Tc / Tw / Tr / Ts leaked into overlay rendering"
    );
}

fn md5_digest(input: &[u8]) -> [u8; 16] {
    const SHIFTS: [u32; 64] = [
        7, 12, 17, 22, 7, 12, 17, 22, 7, 12, 17, 22, 7, 12, 17, 22, 5, 9, 14, 20, 5, 9, 14, 20, 5,
        9, 14, 20, 5, 9, 14, 20, 4, 11, 16, 23, 4, 11, 16, 23, 4, 11, 16, 23, 4, 11, 16, 23, 6, 10,
        15, 21, 6, 10, 15, 21, 6, 10, 15, 21, 6, 10, 15, 21,
    ];
    const TABLE: [u32; 64] = [
        0xd76a_a478,
        0xe8c7_b756,
        0x2420_70db,
        0xc1bd_ceee,
        0xf57c_0faf,
        0x4787_c62a,
        0xa830_4613,
        0xfd46_9501,
        0x6980_98d8,
        0x8b44_f7af,
        0xffff_5bb1,
        0x895c_d7be,
        0x6b90_1122,
        0xfd98_7193,
        0xa679_438e,
        0x49b4_0821,
        0xf61e_2562,
        0xc040_b340,
        0x265e_5a51,
        0xe9b6_c7aa,
        0xd62f_105d,
        0x0244_1453,
        0xd8a1_e681,
        0xe7d3_fbc8,
        0x21e1_cde6,
        0xc337_07d6,
        0xf4d5_0d87,
        0x455a_14ed,
        0xa9e3_e905,
        0xfcef_a3f8,
        0x676f_02d9,
        0x8d2a_4c8a,
        0xfffa_3942,
        0x8771_f681,
        0x6d9d_6122,
        0xfde5_380c,
        0xa4be_ea44,
        0x4bde_cfa9,
        0xf6bb_4b60,
        0xbebf_bc70,
        0x289b_7ec6,
        0xeaa1_27fa,
        0xd4ef_3085,
        0x0488_1d05,
        0xd9d4_d039,
        0xe6db_99e5,
        0x1fa2_7cf8,
        0xc4ac_5665,
        0xf429_2244,
        0x432a_ff97,
        0xab94_23a7,
        0xfc93_a039,
        0x655b_59c3,
        0x8f0c_cc92,
        0xffef_f47d,
        0x8584_5dd1,
        0x6fa8_7e4f,
        0xfe2c_e6e0,
        0xa301_4314,
        0x4e08_11a1,
        0xf753_7e82,
        0xbd3a_f235,
        0x2ad7_d2bb,
        0xeb86_d391,
    ];

    let mut msg = input.to_vec();
    let bit_len = (input.len() as u64).wrapping_mul(8);
    msg.push(0x80);
    while msg.len() % 64 != 56 {
        msg.push(0);
    }
    msg.extend_from_slice(&bit_len.to_le_bytes());

    let mut state = [0x6745_2301_u32, 0xefcd_ab89, 0x98ba_dcfe, 0x1032_5476];
    for chunk in msg.chunks_exact(64) {
        let mut words = [0_u32; 16];
        for (word, bytes) in words.iter_mut().zip(chunk.chunks_exact(4)) {
            *word = u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]);
        }
        let [mut aa, mut bb, mut cc, mut dd] = state;
        for round in 0..64_usize {
            let (func, word_idx) = match round {
                0..=15 => ((bb & cc) | (!bb & dd), round),
                16..=31 => ((dd & bb) | (!dd & cc), (5 * round + 1) % 16),
                32..=47 => (bb ^ cc ^ dd, (3 * round + 5) % 16),
                _ => (cc ^ (bb | !dd), (7 * round) % 16),
            };
            let temp = dd;
            dd = cc;
            cc = bb;
            bb = bb.wrapping_add(
                aa.wrapping_add(func)
                    .wrapping_add(TABLE[round])
                    .wrapping_add(words[word_idx])
                    .rotate_left(SHIFTS[round]),
            );
            aa = temp;
        }
        state[0] = state[0].wrapping_add(aa);
        state[1] = state[1].wrapping_add(bb);
        state[2] = state[2].wrapping_add(cc);
        state[3] = state[3].wrapping_add(dd);
    }

    let mut out = [0_u8; 16];
    for (dst, word) in out.chunks_exact_mut(4).zip(state) {
        dst.copy_from_slice(&word.to_le_bytes());
    }
    out
}

fn rc4_crypt(key: &[u8], data: &[u8]) -> Vec<u8> {
    let mut sbox = [0_u8; 256];
    for (idx, slot) in sbox.iter_mut().enumerate() {
        *slot = u8::try_from(idx).expect("0..256 fits in u8");
    }
    let mut swap_idx = 0_usize;
    for idx in 0..256_usize {
        swap_idx = (swap_idx + usize::from(sbox[idx]) + usize::from(key[idx % key.len()])) & 0xFF;
        sbox.swap(idx, swap_idx);
    }
    let mut stream_i = 0_usize;
    let mut stream_j = 0_usize;
    data.iter()
        .map(|&byte| {
            stream_i = (stream_i + 1) & 0xFF;
            stream_j = (stream_j + usize::from(sbox[stream_i])) & 0xFF;
            sbox.swap(stream_i, stream_j);
            let keystream =
                sbox[(usize::from(sbox[stream_i]) + usize::from(sbox[stream_j])) & 0xFF];
            byte ^ keystream
        })
        .collect()
}

fn rc4_128_encrypted_blank_pdf(user_password: &[u8], owner_password: &[u8]) -> Vec<u8> {
    const PDF_PADDING: [u8; 32] = [
        0x28, 0xBF, 0x4E, 0x5E, 0x4E, 0x75, 0x8A, 0x41, 0x64, 0x00, 0x4E, 0x56, 0xFF, 0xFA, 0x01,
        0x08, 0x2E, 0x2E, 0x00, 0xB6, 0xD0, 0x68, 0x3E, 0x80, 0x2F, 0x0C, 0xA9, 0xFE, 0x64, 0x53,
        0x69, 0x7A,
    ];
    let pad_password = |pw: &[u8]| -> [u8; 32] {
        let mut out = [0_u8; 32];
        let copy_len = pw.len().min(32);
        out[..copy_len].copy_from_slice(&pw[..copy_len]);
        out[copy_len..].copy_from_slice(&PDF_PADDING[..32 - copy_len]);
        out
    };

    let file_id = [0xAA_u8; 16];
    let permissions: i32 = -4;

    // PDF 1.7 Algorithm 3 (R=3, 128-bit): compute /O.
    let mut owner_hash = md5_digest(&pad_password(owner_password));
    for _ in 0..50 {
        owner_hash = md5_digest(&owner_hash);
    }
    let mut owner_entry = rc4_crypt(&owner_hash, &pad_password(user_password));
    for round in 1..=19_u8 {
        let round_key: Vec<u8> = owner_hash.iter().map(|&byte| byte ^ round).collect();
        owner_entry = rc4_crypt(&round_key, &owner_entry);
    }

    // PDF 1.7 Algorithm 2 (R=3, 128-bit): compute file encryption key.
    let mut key_input = Vec::with_capacity(84);
    key_input.extend_from_slice(&pad_password(user_password));
    key_input.extend_from_slice(&owner_entry);
    key_input.extend_from_slice(&permissions.to_le_bytes());
    key_input.extend_from_slice(&file_id);
    let mut file_key = md5_digest(&key_input);
    for _ in 0..50 {
        file_key = md5_digest(&file_key);
    }

    // PDF 1.7 Algorithm 5 (R=3, 128-bit): compute /U.
    let mut u_input = Vec::with_capacity(48);
    u_input.extend_from_slice(&PDF_PADDING);
    u_input.extend_from_slice(&file_id);
    let mut user_entry = rc4_crypt(&file_key, &md5_digest(&u_input));
    for round in 1..=19_u8 {
        let round_key: Vec<u8> = file_key.iter().map(|&byte| byte ^ round).collect();
        user_entry = rc4_crypt(&round_key, &user_entry);
    }
    user_entry.extend_from_slice(&[0_u8; 16]);

    let mut doc = LoDocument::load_mem(&blank_pdf()).expect("blank PDF parses");
    let encrypt_id = doc.add_object(Dictionary::from_iter([
        ("Filter", Object::Name(b"Standard".to_vec())),
        ("V", Object::Integer(2)),
        ("R", Object::Integer(3)),
        ("Length", Object::Integer(128)),
        ("P", Object::Integer(i64::from(permissions))),
        (
            "O",
            Object::String(owner_entry, lopdf::StringFormat::Hexadecimal),
        ),
        (
            "U",
            Object::String(user_entry, lopdf::StringFormat::Hexadecimal),
        ),
    ]));
    doc.trailer.set("Encrypt", Object::Reference(encrypt_id));
    doc.trailer.set(
        "ID",
        Object::Array(vec![
            Object::String(file_id.to_vec(), lopdf::StringFormat::Hexadecimal),
            Object::String(file_id.to_vec(), lopdf::StringFormat::Hexadecimal),
        ]),
    );
    let mut encrypted_bytes = Vec::new();
    doc.save_to(&mut encrypted_bytes)
        .expect("encrypted PDF saves");
    encrypted_bytes
}

#[test]
fn encrypted_pdf_trailer_is_rejected_by_from_bytes() {
    let empty_pw_pdf = rc4_128_encrypted_blank_pdf(b"", b"owner");
    assert!(
        hayro_syntax::Pdf::new(Arc::new(empty_pw_pdf.clone())).is_ok(),
        "empty-user-password RC4-128 PDF must be accepted by hayro_syntax::Pdf::new"
    );
    let empty_pw_err = PdfDocument::from_bytes(empty_pw_pdf)
        .expect_err("empty-user-password encrypted PDF must be rejected");
    assert!(
        empty_pw_err.to_string().contains("Encrypted"),
        "expected Encrypted error for empty-user-password PDF, got: {empty_pw_err}"
    );

    let secret_pw_pdf = rc4_128_encrypted_blank_pdf(b"secret", b"owner");
    assert!(
        hayro_syntax::Pdf::new(Arc::new(secret_pw_pdf.clone())).is_err(),
        "user-password RC4-128 PDF must fail default empty-password open"
    );
    assert!(
        hayro_syntax::Pdf::new_with_password(Arc::new(secret_pw_pdf.clone()), "secret").is_ok(),
        "user-password RC4-128 PDF must open with its matching password"
    );
    let secret_pw_err = PdfDocument::from_bytes(secret_pw_pdf)
        .expect_err("user-password encrypted PDF must be rejected");
    assert!(
        secret_pw_err.to_string().contains("Encrypted"),
        "expected Encrypted error for user-password PDF, got: {secret_pw_err}"
    );
}

#[test]
fn unclosed_marked_content_in_source_does_not_suppress_translation_spans() {
    let mut doc = LoDocument::load_mem(&blank_pdf()).expect("blank PDF parses");
    let page_id = *doc.get_pages().values().next().expect("page 1");
    let unclosed_stream_id = doc.add_object(Stream::new(
        Dictionary::new(),
        b"/Artifact BMC\n/P << /MCID 0 >> BDC\n".to_vec(),
    ));
    doc.get_object_mut(page_id)
        .expect("page object")
        .as_dict_mut()
        .expect("page dict")
        .set("Contents", Object::Reference(unclosed_stream_id));
    let mut malformed_pdf = Vec::new();
    doc.save_to(&mut malformed_pdf)
        .expect("malformed marked-content PDF saves");

    let first_text = "مَرْحَبًا بالعالم";
    let second_text = "Žlutý café";
    let overlays = vec![
        TranslationOverlay {
            bbox: BoundingBox::new(40.0, 40.0, 340.0, 80.0),
            translated: first_text.to_string(),
            font_size: 16.0,
            alignment: TextAlignment::Right,
            source_line_bboxes: Vec::new(),
            source_line_structure: SourceLineStructure::Visual,
        },
        TranslationOverlay {
            bbox: BoundingBox::new(40.0, 120.0, 340.0, 160.0),
            translated: second_text.to_string(),
            font_size: 16.0,
            alignment: TextAlignment::Left,
            source_line_bboxes: Vec::new(),
            source_line_structure: SourceLineStructure::Visual,
        },
    ];

    let output = PdfOverlay::new(OverlayOptions {
        language: Some("ar".to_string()),
        ..Default::default()
    })
    .apply_overlays(&malformed_pdf, PageIndex::new(0), &overlays)
    .expect("overlay applies over unclosed marked-content stream");

    let output_doc = PdfDocument::from_bytes(output).expect("overlaid PDF opens");
    let blocks = pdf_translator_core::pdf::TextExtractor::new(&output_doc)
        .extract_page_blocks(PageIndex::new(0))
        .expect("translation spans extract cleanly");
    let extracted_texts: Vec<&str> = blocks.iter().map(|block| block.text.as_str()).collect();
    assert_eq!(
        extracted_texts,
        vec![first_text, second_text],
        "unclosed BMC/BDC in source stream suppressed /PDFTranslator ActualText extraction"
    );
}
