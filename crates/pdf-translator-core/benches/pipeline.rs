#![allow(
    clippy::cast_precision_loss,
    clippy::expect_used,
    clippy::print_stdout,
    clippy::struct_field_names,
    clippy::unwrap_used
)]

use std::fmt::Write as _;
use std::path::PathBuf;
use std::time::{Duration, Instant};

#[cfg(feature = "webp")]
use pdf_translator_core::render_page_webp;
use pdf_translator_core::{
    AppConfig, BoundingBox, FontPackConfig, FontPackKind, FontRegistry, Lang, OverlayOptions,
    PageIndex, PdfDocument, PdfOverlay, TextColor,
    pdf::{
        LineStructure, PageBackground, PageGeometry, PageRotation, SourceLineStructure,
        TextAlignment, TextExtractor, TranslationOverlay, ValidRect, combine_pdfs,
        writer::{PdfDict, PdfDoc, PdfStream, PdfVal},
    },
    render_page,
};
use serde::Serialize;

#[derive(Debug, Clone, Copy, Serialize)]
struct TimingStats {
    avg_ms: f64,
    p50_ms: f64,
    p95_ms: f64,
    min_ms: f64,
    max_ms: f64,
}

#[derive(Serialize)]
struct OverlayMetric {
    avg_ms: f64,
    p50_ms: f64,
    p95_ms: f64,
    min_ms: f64,
    max_ms: f64,
    out_bytes: usize,
}

impl OverlayMetric {
    const fn from_stats(stats: TimingStats, out_bytes: usize) -> Self {
        Self {
            avg_ms: stats.avg_ms,
            p50_ms: stats.p50_ms,
            p95_ms: stats.p95_ms,
            min_ms: stats.min_ms,
            max_ms: stats.max_ms,
            out_bytes,
        }
    }
}

#[derive(Serialize)]
struct CjkOverlayMetric {
    registry_ms: f64,
    avg_ms: f64,
    p50_ms: f64,
    p95_ms: f64,
    min_ms: f64,
    max_ms: f64,
    out_bytes: usize,
}

#[derive(Serialize)]
struct MultiPageMetric {
    source_bytes: usize,
    per_page_ms: f64,
    per_page_from_doc_ms: f64,
    single_page_bytes: usize,
    sum_single_pages_bytes: usize,
    combine_ms: f64,
    combine_p50_ms: f64,
    combined_bytes: usize,
}

#[derive(Serialize)]
struct Scale100PageMetric {
    source_bytes: usize,
    parse_ms: f64,
    from_doc_per_page_ms: f64,
    vs_20page_from_doc_ratio: f64,
    combine_ms: f64,
    combine_p50_ms: f64,
    sum_page_bytes: usize,
    combined_bytes: usize,
    subset_compression_ratio: f64,
}

#[derive(Serialize)]
struct RenderMetric {
    png_ms: f64,
    png_p50_ms: f64,
    png_p95_ms: f64,
    png_bytes: usize,
    webp_ms: f64,
    webp_p50_ms: f64,
    webp_p95_ms: f64,
    webp_bytes: usize,
}

#[derive(Serialize)]
struct ParseMetric {
    avg_ms: f64,
    p50_ms: f64,
    p95_ms: f64,
    min_ms: f64,
    max_ms: f64,
    bytes: usize,
    pages: usize,
}

#[derive(Serialize)]
struct StextMetric {
    avg_ms: f64,
    p50_ms: f64,
    p95_ms: f64,
    min_ms: f64,
    max_ms: f64,
    blocks: usize,
}

#[derive(Serialize)]
struct BackgroundSampleMetric {
    render_from_bytes_ms: f64,
    render_from_doc_ms: f64,
    cover_rgb_ms: f64,
    blocks: usize,
}

#[derive(Serialize)]
struct OverlayStagesMetric {
    plan_layout_ms: f64,
    bg_render_doc_ms: f64,
    apply_with_bg_ms: f64,
    apply_from_doc_ms: f64,
    apply_from_bytes_ms: f64,
}

#[derive(Serialize)]
struct BenchmarkReport {
    dense_latin_overlay: OverlayMetric,
    mixed_arabic_overlay: OverlayMetric,
    cjk_overlay: CjkOverlayMetric,
    semantic_verse_overlay: OverlayMetric,
    pdf_20page: MultiPageMetric,
    pdf_100page: Scale100PageMetric,
    render_2x: RenderMetric,
    pdf_parse: ParseMetric,
    stext_extract: StextMetric,
    bg_sample_nonempty: BackgroundSampleMetric,
    overlay_stages: OverlayStagesMetric,
}

fn build_synthetic_multipage_pdf(num_pages: usize, image_payload_bytes: usize) -> Vec<u8> {
    let mut doc = PdfDoc::new();
    let tree_id = doc.alloc_id().expect("tree id");
    let mut page_ids = Vec::with_capacity(num_pages);

    for page_idx in 0..num_pages {
        // Distinct pseudo-random incompressible payload per page so compression
        // cannot collapse duplicate page images.
        let mut payload = vec![0_u8; image_payload_bytes];
        let mut seed = (page_idx as u64).wrapping_mul(0x9E37_79B9_7F4A_7C15) ^ 0xA5A5_5A5A;
        for byte in &mut payload {
            seed = seed
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1_442_695_040_888_963_407);
            *byte = (seed >> 56) as u8;
        }
        let xobj_id = doc
            .add_object(PdfStream::new(
                PdfDict::from_iter([
                    ("Type", PdfVal::name(b"XObject")),
                    ("Subtype", PdfVal::name(b"Image")),
                    ("Width", PdfVal::Int(64)),
                    ("Height", PdfVal::Int(64)),
                    ("ColorSpace", PdfVal::name(b"DeviceRGB")),
                    ("BitsPerComponent", PdfVal::Int(8)),
                ]),
                payload,
            ))
            .expect("xobj");
        let resources = PdfDict::from_iter([(
            "XObject",
            PdfVal::Dict(PdfDict::from_iter([("Im0", PdfVal::Ref(xobj_id))])),
        )]);
        let content_id = doc
            .add_object(PdfStream::new(PdfDict::new(), Vec::new()))
            .expect("content");
        let page_id = doc
            .add_object(PdfDict::from_iter([
                ("Type", PdfVal::name(b"Page")),
                ("Parent", PdfVal::Ref(tree_id)),
                ("Contents", PdfVal::Ref(content_id)),
                ("Resources", PdfVal::Dict(resources)),
                (
                    "MediaBox",
                    PdfVal::Array(vec![0.into(), 0.into(), 612.into(), 792.into()]),
                ),
            ]))
            .expect("page");
        page_ids.push(PdfVal::Ref(page_id));
    }

    doc.insert_object(
        tree_id,
        PdfDict::from_iter([
            ("Type", PdfVal::name(b"Pages")),
            ("Kids", PdfVal::Array(page_ids)),
            (
                "Count",
                PdfVal::Int(i64::try_from(num_pages).expect("page count")),
            ),
        ]),
    );
    let catalog_id = doc
        .add_object(PdfDict::from_iter([
            ("Type", PdfVal::name(b"Catalog")),
            ("Pages", PdfVal::Ref(tree_id)),
        ]))
        .expect("catalog");
    doc.set_root(catalog_id);
    doc.to_bytes().expect("save synthetic PDF")
}

fn build_nonempty_illustrated_text_pdf() -> Vec<u8> {
    let mut doc = PdfDoc::new();
    let tree_id = doc.alloc_id().expect("tree id");
    let font_id = doc
        .add_object(PdfDict::from_iter([
            ("Type", PdfVal::name(b"Font")),
            ("Subtype", PdfVal::name(b"Type1")),
            ("BaseFont", PdfVal::name(b"Helvetica")),
        ]))
        .expect("font");
    let resources = PdfDict::from_iter([(
        "Font",
        PdfVal::Dict(PdfDict::from_iter([("F1", PdfVal::Ref(font_id))])),
    )]);

    let mut stream = String::with_capacity(8192);
    // Warm tan background fill + checkerboard illustration band.
    stream.push_str("0.96 0.93 0.87 rg 0 0 612 792 re f\n");
    for row in 0..8 {
        for col in 0..16 {
            if (row + col) % 2 == 0 {
                let x = col * 18 + 300;
                let y = row * 18 + 560;
                let _ = writeln!(stream, "0.25 0.35 0.55 rg {x} {y} 18 18 re f");
            }
        }
    }
    // Two-column dense Helvetica text lines for genuine stext + background ink sampling.
    stream.push_str("0.08 0.08 0.08 rg\nBT\n/F1 11 Tf\n");
    for col in 0..2 {
        let x = if col == 0 { 42 } else { 322 };
        for block in 0..6 {
            let block_top = 720 - block * 114;
            for line in 0..5 {
                let y = block_top - line * 15;
                let _ = writeln!(
                    stream,
                    "1 0 0 1 {x} {y} Tm (Column {col} paragraph {block} line {line} with realistic prose words.) Tj"
                );
            }
        }
    }
    stream.push_str("ET\n");

    let content_stream = PdfStream::compressed(PdfDict::new(), stream.as_bytes());
    let content_id = doc.add_object(content_stream).expect("content");
    let page_id = doc
        .add_object(PdfDict::from_iter([
            ("Type", PdfVal::name(b"Page")),
            ("Parent", PdfVal::Ref(tree_id)),
            ("Contents", PdfVal::Ref(content_id)),
            ("Resources", PdfVal::Dict(resources)),
            (
                "MediaBox",
                PdfVal::Array(vec![0.into(), 0.into(), 612.into(), 792.into()]),
            ),
        ]))
        .expect("page");
    doc.insert_object(
        tree_id,
        PdfDict::from_iter([
            ("Type", PdfVal::name(b"Pages")),
            ("Kids", PdfVal::Array(vec![PdfVal::Ref(page_id)])),
            ("Count", PdfVal::Int(1)),
        ]),
    );
    let catalog_id = doc
        .add_object(PdfDict::from_iter([
            ("Type", PdfVal::name(b"Catalog")),
            ("Pages", PdfVal::Ref(tree_id)),
        ]))
        .expect("catalog");
    doc.set_root(catalog_id);
    doc.to_bytes().expect("save illustrated PDF")
}

fn dense_latin_overlays() -> Vec<TranslationOverlay> {
    let paragraph = "This dense translated paragraph intentionally wraps across many lines \
        inside a narrow two-column layout so the cover-fitting bisection and full-page \
        collision adjustment both execute on realistic prose with punctuation, hyphenated \
        compounds, and kerning pairs like Av, To, and Wa.";
    let mut overlays = Vec::new();
    for col in 0..2 {
        let x0 = if col == 0 { 36.0 } else { 316.0 };
        let x1 = x0 + 250.0;
        for row in 0..6 {
            let y0 = (row as f32).mul_add(118.0, 40.0);
            let y1 = y0 + 78.0;
            overlays.push(TranslationOverlay {
                bbox: BoundingBox::new(x0, y0, x1, y1),
                translated: paragraph.to_string(),
                font_size: 13.0,
                alignment: TextAlignment::Left,
                source_line_bboxes: Vec::new(),
                source_line_structure: SourceLineStructure::Visual,
            });
        }
    }
    overlays
}

fn mixed_arabic_overlays() -> Vec<TranslationOverlay> {
    let text = "هذه فقرة عربية طويلة تحتوي على نص مختلط مثل PDF 2.0 والإصدار ٢٠٢٦ \
        لاختبار تشكيل الحروف العربية والالتفاف التلقائي والمحاذاة اليمنى داخل العمود \
        مع الحفاظ الكامل على النص المنطقي الدقيق في مستندات الترجمة.";
    (0..6)
        .map(|row| {
            let y0 = (row as f32).mul_add(110.0, 48.0);
            TranslationOverlay {
                bbox: BoundingBox::new(50.0, y0, 560.0, y0 + 72.0),
                translated: text.to_string(),
                font_size: 14.0,
                alignment: TextAlignment::Right,
                source_line_bboxes: Vec::new(),
                source_line_structure: SourceLineStructure::Visual,
            }
        })
        .collect()
}

fn dense_cjk_overlays() -> Vec<TranslationOverlay> {
    let text = "这是一段用于性能基准测试的简体中文翻译段落，包含常见标点符号、数字 2026 \
        以及混合英文术语 PDF Translator，用于测量字体加载缓存、字形塑形、换行二分搜索\
        与页面覆盖层生成的真实耗时与输出体积。";
    (0..6)
        .map(|row| {
            let y0 = (row as f32).mul_add(110.0, 48.0);
            TranslationOverlay {
                bbox: BoundingBox::new(50.0, y0, 560.0, y0 + 72.0),
                translated: text.to_string(),
                font_size: 14.0,
                alignment: TextAlignment::Left,
                source_line_bboxes: Vec::new(),
                source_line_structure: SourceLineStructure::Visual,
            }
        })
        .collect()
}

fn semantic_verse_overlays() -> Vec<TranslationOverlay> {
    let stanzas = [
        "The cicada having sung all summer long\nFound herself destitute when north winds blew\nNot a single morsel of fly or worm\nRemained within her quiet wooden home",
        "She went crying famine to her neighbor\nThe prudent ant who labored through the heat\nAsking for a modest loan of grain\nTo carry her until the spring returned",
        "I shall repay you on an animal's word\nBefore the August harvest fills the fields\nBoth principal and honest interest\nWhen warmer sunlight wakes the meadow floor",
        "The ant is never quick to lend her store\nThat is her smallest fault among them all\nWhat were you doing in the golden heat?\nShe asked the borrower with steady gaze",
    ];
    stanzas
        .iter()
        .enumerate()
        .map(|(stanza_idx, text)| {
            let base_y = (stanza_idx as f32).mul_add(160.0, 64.0);
            let line_rects: Vec<ValidRect> = (0..4)
                .map(|line_idx| {
                    let y0 = (line_idx as f32).mul_add(24.0, base_y);
                    let x0 = if line_idx % 2 == 1 { 112.0 } else { 90.0 };
                    ValidRect::try_new(x0, y0, 470.0, y0 + 16.0).expect("line rect")
                })
                .collect();
            let block_rect =
                ValidRect::try_new(90.0, base_y, 470.0, base_y + 92.0).expect("block rect");
            TranslationOverlay::from_typed(
                block_rect,
                (*text).to_string(),
                15.0,
                TextAlignment::Left,
                LineStructure::Semantic(line_rects),
            )
        })
        .collect()
}

fn summarize_samples(samples: &mut [Duration]) -> TimingStats {
    assert!(!samples.is_empty());
    samples.sort_unstable();
    let total_ms: f64 = samples.iter().map(|d| d.as_secs_f64() * 1_000.0).sum();
    let avg_ms = total_ms / samples.len() as f64;
    let p50_idx = (samples.len() - 1) / 2;
    let p95_idx = ((samples.len() - 1) * 95).div_ceil(100);
    TimingStats {
        avg_ms,
        p50_ms: samples[p50_idx].as_secs_f64() * 1_000.0,
        p95_ms: samples[p95_idx].as_secs_f64() * 1_000.0,
        min_ms: samples[0].as_secs_f64() * 1_000.0,
        max_ms: samples[samples.len() - 1].as_secs_f64() * 1_000.0,
    }
}

fn measure<T>(warmups: usize, iterations: usize, mut f: impl FnMut() -> T) -> (TimingStats, T) {
    let mut last = None;
    for _ in 0..warmups {
        last = Some(f());
    }
    let mut samples = Vec::with_capacity(iterations);
    for _ in 0..iterations {
        let start = Instant::now();
        last = Some(f());
        samples.push(start.elapsed());
    }
    (
        summarize_samples(&mut samples),
        last.expect("at least one iteration"),
    )
}

fn main() {
    let json_output = std::env::args().any(|arg| arg == "--json");
    let single_page_pdf = build_synthetic_multipage_pdf(1, 0);
    let page0 = PageIndex::new(0);

    let latin_overlays = dense_latin_overlays();
    let latin_overlay = PdfOverlay::new(OverlayOptions {
        text_color: TextColor::dark_red(),
        language: Some("en".to_string()),
        ..Default::default()
    });
    let (latin_stats, latin_out) = measure(2, 7, || {
        latin_overlay
            .apply_overlays(&single_page_pdf, page0, &latin_overlays)
            .expect("latin overlay")
    });
    let dense_latin_overlay = OverlayMetric::from_stats(latin_stats, latin_out.len());

    let arabic_overlays = mixed_arabic_overlays();
    let arabic_overlay = PdfOverlay::new(OverlayOptions {
        text_color: TextColor::blue(),
        language: Some("ar".to_string()),
        ..Default::default()
    });
    let (arabic_stats, arabic_out) = measure(2, 7, || {
        arabic_overlay
            .apply_overlays(&single_page_pdf, page0, &arabic_overlays)
            .expect("arabic overlay")
    });
    let mixed_arabic_overlay = OverlayMetric::from_stats(arabic_stats, arabic_out.len());

    let cjk_font = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/fonts/NotoSansSC-Regular.ttf");
    let cjk_config = AppConfig {
        target_lang: Lang::new("zh-CN"),
        font_packs: vec![FontPackConfig {
            kind: FontPackKind::NotoCjkSc,
            path: cjk_font,
        }],
        ..AppConfig::default()
    };
    let registry_start = Instant::now();
    let cjk_registry = FontRegistry::from_config(&cjk_config).expect("cjk registry");
    let registry_ms = registry_start.elapsed().as_secs_f64() * 1_000.0;
    let cjk_overlays = dense_cjk_overlays();
    let cjk_overlay_engine = PdfOverlay::from_registry(
        OverlayOptions {
            text_color: TextColor::black(),
            language: Some("zh-CN".to_string()),
            ..Default::default()
        },
        &cjk_registry,
    );
    let (cjk_stats, cjk_out) = measure(1, 5, || {
        cjk_overlay_engine
            .apply_overlays(&single_page_pdf, page0, &cjk_overlays)
            .expect("cjk overlay")
    });
    let cjk_overlay = CjkOverlayMetric {
        registry_ms,
        avg_ms: cjk_stats.avg_ms,
        p50_ms: cjk_stats.p50_ms,
        p95_ms: cjk_stats.p95_ms,
        min_ms: cjk_stats.min_ms,
        max_ms: cjk_stats.max_ms,
        out_bytes: cjk_out.len(),
    };

    let verse_overlays = semantic_verse_overlays();
    let (verse_stats, verse_out) = measure(2, 7, || {
        latin_overlay
            .apply_overlays(&single_page_pdf, page0, &verse_overlays)
            .expect("verse overlay")
    });
    let semantic_verse_overlay = OverlayMetric::from_stats(verse_stats, verse_out.len());

    let multipage_pdf = build_synthetic_multipage_pdf(20, 12_288);
    let (parse_stats, multipage_doc) = measure(2, 7, || {
        PdfDocument::from_bytes(multipage_pdf.clone()).expect("parse 20-page PDF")
    });
    let pdf_parse = ParseMetric {
        avg_ms: parse_stats.avg_ms,
        p50_ms: parse_stats.p50_ms,
        p95_ms: parse_stats.p95_ms,
        min_ms: parse_stats.min_ms,
        max_ms: parse_stats.max_ms,
        bytes: multipage_pdf.len(),
        pages: multipage_doc.page_count(),
    };

    let simple_overlay = vec![TranslationOverlay {
        bbox: BoundingBox::new(50.0, 50.0, 500.0, 90.0),
        translated: "Translated heading for multi-page scaling benchmark.".to_string(),
        font_size: 14.0,
        alignment: TextAlignment::Left,
        source_line_bboxes: Vec::new(),
        source_line_structure: SourceLineStructure::Visual,
    }];
    // Warmup one page before timing the 20-page batch.
    let _ = latin_overlay
        .apply_overlays(&multipage_pdf, page0, &simple_overlay)
        .expect("multipage warmup");
    let multi_start = Instant::now();
    let mut single_pages = Vec::with_capacity(20);
    for page in 0..20u16 {
        let out = latin_overlay
            .apply_overlays(&multipage_pdf, PageIndex::new(page), &simple_overlay)
            .expect("multipage overlay");
        single_pages.push(out);
    }
    let per_page_ms = multi_start.elapsed().as_secs_f64() * 1_000.0 / 20.0;

    let _ = latin_overlay
        .apply_overlays_for_document(&multipage_doc, page0, &simple_overlay)
        .expect("multipage from_doc warmup");
    let multi_doc_start = Instant::now();
    for page in 0..20u16 {
        let _ = latin_overlay
            .apply_overlays_for_document(&multipage_doc, PageIndex::new(page), &simple_overlay)
            .expect("multipage from_doc overlay");
    }
    let per_page_from_doc_ms = multi_doc_start.elapsed().as_secs_f64() * 1_000.0 / 20.0;

    let single_page_bytes = single_pages[0].len();
    let total_single_pages_bytes: usize = single_pages.iter().map(Vec::len).sum();
    let (combine_stats, combined) = measure(1, 5, || {
        combine_pdfs(&single_pages).expect("combine 20 pages")
    });
    let pdf_20page = MultiPageMetric {
        source_bytes: multipage_pdf.len(),
        per_page_ms,
        per_page_from_doc_ms,
        single_page_bytes,
        sum_single_pages_bytes: total_single_pages_bytes,
        combine_ms: combine_stats.avg_ms,
        combine_p50_ms: combine_stats.p50_ms,
        combined_bytes: combined.len(),
    };

    let pdf_100_bytes = build_synthetic_multipage_pdf(100, 12_288);
    let parse_100_start = Instant::now();
    let doc_100 = PdfDocument::from_bytes(pdf_100_bytes.clone()).expect("parse 100-page PDF");
    let parse_100_ms = parse_100_start.elapsed().as_secs_f64() * 1_000.0;
    let vocab_100 = [
        "quasar", "zephyr", "fjord", "glyph", "sphinx", "quartz", "vortex", "jigsaw", "waltz",
        "oxygen",
    ];
    let overlays_100: Vec<Vec<TranslationOverlay>> = (0..100_usize)
        .map(|page| {
            let tag = vocab_100[page % vocab_100.len()];
            vec![TranslationOverlay {
                bbox: BoundingBox::new(50.0, 50.0, 500.0, 90.0),
                translated: format!(
                    "Translated heading page {} ({tag}) for scaling benchmark.",
                    page + 1
                ),
                font_size: 14.0,
                alignment: TextAlignment::Left,
                source_line_bboxes: Vec::new(),
                source_line_structure: SourceLineStructure::Visual,
            }]
        })
        .collect();
    let _ = latin_overlay
        .apply_overlays_for_document(&doc_100, page0, &overlays_100[0])
        .expect("100-page from_doc warmup");
    let mut single_pages_100 = Vec::with_capacity(100);
    let multi_100_start = Instant::now();
    for (page, page_overlays) in overlays_100.iter().enumerate() {
        let out = latin_overlay
            .apply_overlays_for_document(
                &doc_100,
                PageIndex::try_from(page).expect("100-page index"),
                page_overlays,
            )
            .expect("100-page from_doc overlay");
        single_pages_100.push(out);
    }
    let from_doc_per_page_100_ms = multi_100_start.elapsed().as_secs_f64() * 1_000.0 / 100.0;
    let sum_page_bytes_100: usize = single_pages_100.iter().map(Vec::len).sum();
    let (combine_100_stats, combined_100) = measure(1, 3, || {
        combine_pdfs(&single_pages_100).expect("combine 100 pages")
    });
    let pdf_100page = Scale100PageMetric {
        source_bytes: pdf_100_bytes.len(),
        parse_ms: parse_100_ms,
        from_doc_per_page_ms: from_doc_per_page_100_ms,
        vs_20page_from_doc_ratio: if per_page_from_doc_ms > 0.0 {
            from_doc_per_page_100_ms / per_page_from_doc_ms
        } else {
            0.0
        },
        combine_ms: combine_100_stats.avg_ms,
        combine_p50_ms: combine_100_stats.p50_ms,
        sum_page_bytes: sum_page_bytes_100,
        combined_bytes: combined_100.len(),
        subset_compression_ratio: if combined_100.is_empty() {
            0.0
        } else {
            sum_page_bytes_100 as f64 / combined_100.len() as f64
        },
    };

    let render_doc = PdfDocument::from_bytes(latin_out).expect("open latin pdf");
    let (png_stats, png_bytes) = measure(2, 7, || {
        render_page(&render_doc, page0, 2.0).expect("render png")
    });
    #[cfg(feature = "webp")]
    let (webp_stats, webp_bytes) = measure(2, 7, || {
        render_page_webp(&render_doc, page0, 2.0).expect("render webp")
    });
    #[cfg(not(feature = "webp"))]
    let (webp_stats, webp_bytes) = (
        TimingStats {
            avg_ms: 0.0,
            p50_ms: 0.0,
            p95_ms: 0.0,
            min_ms: 0.0,
            max_ms: 0.0,
        },
        Vec::<u8>::new(),
    );
    let render_2x = RenderMetric {
        png_ms: png_stats.avg_ms,
        png_p50_ms: png_stats.p50_ms,
        png_p95_ms: png_stats.p95_ms,
        png_bytes: png_bytes.len(),
        webp_ms: webp_stats.avg_ms,
        webp_p50_ms: webp_stats.p50_ms,
        webp_p95_ms: webp_stats.p95_ms,
        webp_bytes: webp_bytes.len(),
    };

    let illustrated_bytes = build_nonempty_illustrated_text_pdf();
    let illustrated_doc =
        PdfDocument::from_bytes(illustrated_bytes.clone()).expect("open illustrated PDF");
    let (stext_stats, extracted_blocks) = measure(2, 7, || {
        TextExtractor::new(&illustrated_doc)
            .extract_page_blocks(page0)
            .expect("extract blocks")
    });
    let stext_extract = StextMetric {
        avg_ms: stext_stats.avg_ms,
        p50_ms: stext_stats.p50_ms,
        p95_ms: stext_stats.p95_ms,
        min_ms: stext_stats.min_ms,
        max_ms: stext_stats.max_ms,
        blocks: extracted_blocks.len(),
    };

    let (bg_bytes_stats, _) = measure(1, 5, || {
        PageBackground::render(&illustrated_bytes, page0).expect("bg render bytes")
    });
    let (bg_doc_stats, bg) = measure(1, 5, || {
        PageBackground::render_from_doc(&illustrated_doc, page0).expect("bg render doc")
    });
    let sample_rects: Vec<ValidRect> = latin_overlays
        .iter()
        .map(|o| ValidRect::try_from(o.bbox).expect("valid rect"))
        .collect();
    let (cover_stats, _) = measure(2, 20, || {
        sample_rects
            .iter()
            .map(|&rect| bg.cover_rgb(rect))
            .collect::<Vec<_>>()
    });
    let bg_sample_nonempty = BackgroundSampleMetric {
        render_from_bytes_ms: bg_bytes_stats.avg_ms,
        render_from_doc_ms: bg_doc_stats.avg_ms,
        cover_rgb_ms: cover_stats.avg_ms,
        blocks: sample_rects.len(),
    };

    let geometry = PageGeometry::new(
        ValidRect::try_new(0.0, 0.0, 612.0, 792.0).expect("letter box"),
        PageRotation::Deg0,
    );
    let (plan_stats, _) = measure(2, 7, || {
        latin_overlay
            .plan_page_layout(&latin_overlays, geometry)
            .expect("plan layout")
    });
    let (apply_with_bg_stats, _) = measure(2, 7, || {
        latin_overlay
            .apply_overlays_with_background(&illustrated_bytes, page0, &latin_overlays, Some(&bg))
            .expect("apply with bg")
    });
    let (apply_from_doc_stats, _) = measure(2, 7, || {
        latin_overlay
            .apply_overlays_for_document(&illustrated_doc, page0, &latin_overlays)
            .expect("apply from doc")
    });
    let (apply_from_bytes_stats, _) = measure(2, 7, || {
        latin_overlay
            .apply_overlays(&illustrated_bytes, page0, &latin_overlays)
            .expect("apply from bytes")
    });
    let overlay_stages = OverlayStagesMetric {
        plan_layout_ms: plan_stats.avg_ms,
        bg_render_doc_ms: bg_doc_stats.avg_ms,
        apply_with_bg_ms: apply_with_bg_stats.avg_ms,
        apply_from_doc_ms: apply_from_doc_stats.avg_ms,
        apply_from_bytes_ms: apply_from_bytes_stats.avg_ms,
    };

    let report = BenchmarkReport {
        dense_latin_overlay,
        mixed_arabic_overlay,
        cjk_overlay,
        semantic_verse_overlay,
        pdf_20page,
        pdf_100page,
        render_2x,
        pdf_parse,
        stext_extract,
        bg_sample_nonempty,
        overlay_stages,
    };

    if json_output {
        println!(
            "{}",
            serde_json::to_string_pretty(&report).expect("serialize benchmark report")
        );
    } else {
        println!(
            "bench_dense_latin_overlay: avg_ms={:.2} p50_ms={:.2} p95_ms={:.2} out_bytes={}",
            report.dense_latin_overlay.avg_ms,
            report.dense_latin_overlay.p50_ms,
            report.dense_latin_overlay.p95_ms,
            report.dense_latin_overlay.out_bytes
        );
        println!(
            "bench_mixed_arabic_overlay: avg_ms={:.2} p50_ms={:.2} p95_ms={:.2} out_bytes={}",
            report.mixed_arabic_overlay.avg_ms,
            report.mixed_arabic_overlay.p50_ms,
            report.mixed_arabic_overlay.p95_ms,
            report.mixed_arabic_overlay.out_bytes
        );
        println!(
            "bench_cjk_overlay: registry_ms={:.2} avg_ms={:.2} p50_ms={:.2} p95_ms={:.2} out_bytes={}",
            report.cjk_overlay.registry_ms,
            report.cjk_overlay.avg_ms,
            report.cjk_overlay.p50_ms,
            report.cjk_overlay.p95_ms,
            report.cjk_overlay.out_bytes
        );
        println!(
            "bench_semantic_verse_overlay: avg_ms={:.2} p50_ms={:.2} p95_ms={:.2} out_bytes={}",
            report.semantic_verse_overlay.avg_ms,
            report.semantic_verse_overlay.p50_ms,
            report.semantic_verse_overlay.p95_ms,
            report.semantic_verse_overlay.out_bytes
        );
        println!(
            "bench_20page_pdf: source_bytes={} per_page_ms={:.2} per_page_from_doc_ms={:.2} single_page_bytes={} sum_single_pages_bytes={} combine_ms={:.2} combined_bytes={}",
            report.pdf_20page.source_bytes,
            report.pdf_20page.per_page_ms,
            report.pdf_20page.per_page_from_doc_ms,
            report.pdf_20page.single_page_bytes,
            report.pdf_20page.sum_single_pages_bytes,
            report.pdf_20page.combine_ms,
            report.pdf_20page.combined_bytes
        );
        println!(
            "bench_100page_pdf: source_bytes={} parse_ms={:.2} from_doc_per_page_ms={:.2} vs_20page_ratio={:.2}x combine_ms={:.2} sum_page_bytes={} combined_bytes={} compression={:.2}x",
            report.pdf_100page.source_bytes,
            report.pdf_100page.parse_ms,
            report.pdf_100page.from_doc_per_page_ms,
            report.pdf_100page.vs_20page_from_doc_ratio,
            report.pdf_100page.combine_ms,
            report.pdf_100page.sum_page_bytes,
            report.pdf_100page.combined_bytes,
            report.pdf_100page.subset_compression_ratio
        );
        println!(
            "bench_render_2x: png_ms={:.2} png_bytes={} webp_ms={:.2} webp_bytes={}",
            report.render_2x.png_ms,
            report.render_2x.png_bytes,
            report.render_2x.webp_ms,
            report.render_2x.webp_bytes
        );
        println!(
            "bench_pdf_parse: avg_ms={:.2} p50_ms={:.2} bytes={} pages={}",
            report.pdf_parse.avg_ms,
            report.pdf_parse.p50_ms,
            report.pdf_parse.bytes,
            report.pdf_parse.pages
        );
        println!(
            "bench_stext_extract: avg_ms={:.2} p50_ms={:.2} blocks={}",
            report.stext_extract.avg_ms, report.stext_extract.p50_ms, report.stext_extract.blocks
        );
        println!(
            "bench_bg_sample_nonempty: from_bytes_ms={:.2} from_doc_ms={:.2} cover_rgb_ms={:.3} blocks={}",
            report.bg_sample_nonempty.render_from_bytes_ms,
            report.bg_sample_nonempty.render_from_doc_ms,
            report.bg_sample_nonempty.cover_rgb_ms,
            report.bg_sample_nonempty.blocks
        );
        println!(
            "bench_overlay_stages: plan_layout_ms={:.2} bg_doc_ms={:.2} with_bg_ms={:.2} from_doc_ms={:.2} from_bytes_ms={:.2}",
            report.overlay_stages.plan_layout_ms,
            report.overlay_stages.bg_render_doc_ms,
            report.overlay_stages.apply_with_bg_ms,
            report.overlay_stages.apply_from_doc_ms,
            report.overlay_stages.apply_from_bytes_ms
        );
    }
}
