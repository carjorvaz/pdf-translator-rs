#![allow(
    clippy::cast_precision_loss,
    clippy::expect_used,
    clippy::print_stdout,
    clippy::unwrap_used
)]

use std::path::PathBuf;
use std::time::{Duration, Instant};

use lopdf::{Dictionary, Document as LoDocument, Object, Stream};
#[cfg(feature = "webp")]
use pdf_translator_core::render_page_webp;
use pdf_translator_core::{
    AppConfig, BoundingBox, FontPackConfig, FontPackKind, FontRegistry, Lang, OverlayOptions,
    PageIndex, PdfDocument, PdfOverlay, TextColor,
    pdf::{SourceLineStructure, TextAlignment, TranslationOverlay, combine_pdfs},
    render_page,
};
use serde::Serialize;

#[derive(Serialize)]
struct OverlayMetric {
    avg_ms: f64,
    out_bytes: usize,
}

#[derive(Serialize)]
struct CjkOverlayMetric {
    registry_ms: f64,
    avg_ms: f64,
    out_bytes: usize,
}

#[derive(Serialize)]
struct MultiPageMetric {
    source_bytes: usize,
    per_page_ms: f64,
    single_page_bytes: usize,
    sum_single_pages_bytes: usize,
    combine_ms: f64,
    combined_bytes: usize,
}

#[derive(Serialize)]
struct RenderMetric {
    png_ms: f64,
    png_bytes: usize,
    webp_ms: f64,
    webp_bytes: usize,
}

#[derive(Serialize)]
struct BenchmarkReport {
    dense_latin_overlay: OverlayMetric,
    mixed_arabic_overlay: OverlayMetric,
    cjk_overlay: CjkOverlayMetric,
    pdf_20page: MultiPageMetric,
    render_2x: RenderMetric,
}

fn build_synthetic_multipage_pdf(num_pages: usize, image_payload_bytes: usize) -> Vec<u8> {
    let mut doc = LoDocument::with_version("1.7");
    let tree_id = doc.new_object_id();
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
        let xobj_id = doc.add_object(Stream::new(
            Dictionary::from_iter([
                ("Type", Object::Name(b"XObject".to_vec())),
                ("Subtype", Object::Name(b"Image".to_vec())),
                ("Width", Object::Integer(64)),
                ("Height", Object::Integer(64)),
                ("ColorSpace", Object::Name(b"DeviceRGB".to_vec())),
                ("BitsPerComponent", Object::Integer(8)),
            ]),
            payload,
        ));
        let resources = Dictionary::from_iter([(
            "XObject",
            Object::Dictionary(Dictionary::from_iter([("Im0", Object::Reference(xobj_id))])),
        )]);
        let content_id = doc.add_object(Stream::new(Dictionary::new(), Vec::new()));
        let page_id = doc.add_object(Dictionary::from_iter([
            ("Type", Object::Name(b"Page".to_vec())),
            ("Parent", Object::Reference(tree_id)),
            ("Contents", Object::Reference(content_id)),
            ("Resources", Object::Dictionary(resources)),
            (
                "MediaBox",
                Object::Array(vec![0.into(), 0.into(), 612.into(), 792.into()]),
            ),
        ]));
        page_ids.push(Object::Reference(page_id));
    }

    doc.objects.insert(
        tree_id,
        Object::Dictionary(Dictionary::from_iter([
            ("Type", Object::Name(b"Pages".to_vec())),
            ("Kids", Object::Array(page_ids)),
            (
                "Count",
                Object::Integer(i64::try_from(num_pages).expect("page count")),
            ),
        ])),
    );
    let catalog_id = doc.add_object(Dictionary::from_iter([
        ("Type", Object::Name(b"Catalog".to_vec())),
        ("Pages", Object::Reference(tree_id)),
    ]));
    doc.trailer.set("Root", Object::Reference(catalog_id));
    let mut bytes = Vec::new();
    doc.save_to(&mut bytes).expect("save synthetic PDF");
    bytes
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

fn measure<T>(iterations: usize, mut f: impl FnMut() -> T) -> (Duration, T) {
    // One warmup run outside timing.
    let mut last = f();
    let start = Instant::now();
    for _ in 0..iterations {
        last = f();
    }
    (
        start.elapsed() / u32::try_from(iterations).expect("iterations"),
        last,
    )
}

fn main() {
    let json_output = std::env::args().any(|arg| arg == "--json");
    let single_page_pdf = build_synthetic_multipage_pdf(1, 0);

    // 1. Dense Latin 2-column overflowing overlay
    let latin_overlays = dense_latin_overlays();
    let latin_overlay = PdfOverlay::new(OverlayOptions {
        text_color: TextColor::dark_red(),
        language: Some("en".to_string()),
        ..Default::default()
    });
    let page0 = PageIndex::new(0);
    let (latin_avg, latin_out) = measure(5, || {
        latin_overlay
            .apply_overlays(&single_page_pdf, page0, &latin_overlays)
            .expect("latin overlay")
    });
    let dense_latin_overlay = OverlayMetric {
        avg_ms: latin_avg.as_secs_f64() * 1_000.0,
        out_bytes: latin_out.len(),
    };

    // 2. Mixed Arabic/Latin bidi overlay
    let arabic_overlays = mixed_arabic_overlays();
    let arabic_overlay = PdfOverlay::new(OverlayOptions {
        text_color: TextColor::blue(),
        language: Some("ar".to_string()),
        ..Default::default()
    });
    let (arabic_avg, arabic_out) = measure(5, || {
        arabic_overlay
            .apply_overlays(&single_page_pdf, page0, &arabic_overlays)
            .expect("arabic overlay")
    });
    let mixed_arabic_overlay = OverlayMetric {
        avg_ms: arabic_avg.as_secs_f64() * 1_000.0,
        out_bytes: arabic_out.len(),
    };

    // 3. 10.6 MiB CJK optional font pack overlay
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
    let (cjk_avg, cjk_out) = measure(3, || {
        cjk_overlay_engine
            .apply_overlays(&single_page_pdf, page0, &cjk_overlays)
            .expect("cjk overlay")
    });
    let cjk_overlay = CjkOverlayMetric {
        registry_ms,
        avg_ms: cjk_avg.as_secs_f64() * 1_000.0,
        out_bytes: cjk_out.len(),
    };

    // 4. 20-page illustrated PDF single-page extraction + combine_pdfs size & time
    let multipage_pdf = build_synthetic_multipage_pdf(20, 12_288);
    let simple_overlay = vec![TranslationOverlay {
        bbox: BoundingBox::new(50.0, 50.0, 500.0, 90.0),
        translated: "Translated heading for multi-page scaling benchmark.".to_string(),
        font_size: 14.0,
        alignment: TextAlignment::Left,
        source_line_bboxes: Vec::new(),
        source_line_structure: SourceLineStructure::Visual,
    }];
    let multi_start = Instant::now();
    let mut single_pages = Vec::with_capacity(20);
    for page in 0..20u16 {
        let out = latin_overlay
            .apply_overlays(&multipage_pdf, PageIndex::new(page), &simple_overlay)
            .expect("multipage overlay");
        single_pages.push(out);
    }
    let per_page_ms = multi_start.elapsed().as_secs_f64() * 1_000.0 / 20.0;
    let single_page_bytes = single_pages[0].len();
    let total_single_pages_bytes: usize = single_pages.iter().map(Vec::len).sum();
    let combine_start = Instant::now();
    let combined = combine_pdfs(&single_pages).expect("combine 20 pages");
    let combine_ms = combine_start.elapsed().as_secs_f64() * 1_000.0;
    let pdf_20page = MultiPageMetric {
        source_bytes: multipage_pdf.len(),
        per_page_ms,
        single_page_bytes,
        sum_single_pages_bytes: total_single_pages_bytes,
        combine_ms,
        combined_bytes: combined.len(),
    };

    // 5. Render PNG & WebP at 2.0 scale
    let render_doc = PdfDocument::from_bytes(latin_out).expect("open latin pdf");
    let (png_avg, png_bytes) = measure(5, || {
        render_page(&render_doc, page0, 2.0).expect("render png")
    });
    #[cfg(feature = "webp")]
    let (webp_avg, webp_bytes) = measure(5, || {
        render_page_webp(&render_doc, page0, 2.0).expect("render webp")
    });
    #[cfg(not(feature = "webp"))]
    let (webp_avg, webp_bytes) = (Duration::ZERO, Vec::<u8>::new());
    let render_2x = RenderMetric {
        png_ms: png_avg.as_secs_f64() * 1_000.0,
        png_bytes: png_bytes.len(),
        webp_ms: webp_avg.as_secs_f64() * 1_000.0,
        webp_bytes: webp_bytes.len(),
    };

    let report = BenchmarkReport {
        dense_latin_overlay,
        mixed_arabic_overlay,
        cjk_overlay,
        pdf_20page,
        render_2x,
    };

    if json_output {
        println!(
            "{}",
            serde_json::to_string_pretty(&report).expect("serialize benchmark report")
        );
    } else {
        println!(
            "bench_dense_latin_overlay: avg_ms={:.2} out_bytes={}",
            report.dense_latin_overlay.avg_ms, report.dense_latin_overlay.out_bytes
        );
        println!(
            "bench_mixed_arabic_overlay: avg_ms={:.2} out_bytes={}",
            report.mixed_arabic_overlay.avg_ms, report.mixed_arabic_overlay.out_bytes
        );
        println!(
            "bench_cjk_overlay: registry_ms={:.2} avg_ms={:.2} out_bytes={}",
            report.cjk_overlay.registry_ms, report.cjk_overlay.avg_ms, report.cjk_overlay.out_bytes
        );
        println!(
            "bench_20page_pdf: source_bytes={} per_page_ms={:.2} single_page_bytes={} sum_single_pages_bytes={} combine_ms={:.2} combined_bytes={}",
            report.pdf_20page.source_bytes,
            report.pdf_20page.per_page_ms,
            report.pdf_20page.single_page_bytes,
            report.pdf_20page.sum_single_pages_bytes,
            report.pdf_20page.combine_ms,
            report.pdf_20page.combined_bytes
        );
        println!(
            "bench_render_2x: png_ms={:.2} png_bytes={} webp_ms={:.2} webp_bytes={}",
            report.render_2x.png_ms,
            report.render_2x.png_bytes,
            report.render_2x.webp_ms,
            report.render_2x.webp_bytes
        );
    }
}
