#![allow(
    clippy::expect_used,
    clippy::panic,
    clippy::too_many_lines,
    clippy::unwrap_used
)]

//! Differential oracle tests comparing our generated PDFs against Poppler
//! (`pdfinfo`, `pdffonts`, `pdftoppm`, `pdftotext` provided by `flake.nix`).

use std::collections::HashSet;
use std::io::Write as _;
use std::path::Path;
use std::process::Command;

use lopdf::{Dictionary, Document as LoDocument, Object, Stream};
use pdf_translator_core::pdf::combine_pdfs;
use pdf_translator_core::{
    AppConfig, BoundingBox, FontPackConfig, FontPackKind, FontRegistry, Lang, LineStructure,
    OverlayOptions, PageIndex, PageRenderer, PdfDocument, PdfOverlay, TextAlignment, TextColor,
    TextExtractor, TranslationOverlay, ValidRect,
};

struct PdfFontRow {
    name: String,
    is_cid_truetype: bool,
    emb: String,
    sub: String,
    uni: String,
}

fn parse_pdffonts(output: &str) -> Vec<PdfFontRow> {
    output
        .lines()
        .skip(2)
        .filter(|line| !line.trim().is_empty())
        .map(|line| {
            let tokens: Vec<&str> = line.split_whitespace().collect();
            assert!(
                tokens.len() >= 7,
                "unexpected pdffonts line format: {line:?}"
            );
            let n = tokens.len();
            PdfFontRow {
                name: tokens[0].to_string(),
                is_cid_truetype: line.contains("CID TrueType"),
                emb: tokens[n - 5].to_string(),
                sub: tokens[n - 4].to_string(),
                uni: tokens[n - 3].to_string(),
            }
        })
        .collect()
}

fn has_iso_subset_prefix(name: &str) -> bool {
    let bytes = name.as_bytes();
    bytes.len() > 7 && bytes[6] == b'+' && bytes[..6].iter().all(u8::is_ascii_uppercase)
}

fn run_poppler(tool: &str, args: &[&str]) -> String {
    let output = Command::new(tool)
        .args(args)
        .output()
        .unwrap_or_else(|e| panic!("failed to invoke Poppler tool `{tool}`: {e}"));
    assert!(
        output.status.success(),
        "`{tool} {args:?}` failed (status {:?})\nstdout: {}\nstderr: {}",
        output.status,
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr),
    );
    String::from_utf8_lossy(&output.stdout).into_owned()
}

fn build_illustrated_multipage_pdf(num_pages: usize, image_bytes: usize) -> Vec<u8> {
    let mut doc = LoDocument::with_version("1.7");
    let tree_id = doc.new_object_id();
    let mut kids = Vec::with_capacity(num_pages);

    for page_idx in 0..num_pages {
        let mut payload = vec![0_u8; image_bytes];
        let mut seed = (page_idx as u64).wrapping_mul(0x9E37_79B9_7F4A_7C15) ^ 0x1234_5678;
        for byte in &mut payload {
            seed = seed
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1_442_695_040_888_963_407);
            *byte = (seed >> 56) as u8;
        }
        let img_id = doc.add_object(Stream::new(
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
            Object::Dictionary(Dictionary::from_iter([("Im0", Object::Reference(img_id))])),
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
        kids.push(Object::Reference(page_id));
    }

    // Add a document-level Outlines entry pointing to page 0 to ensure
    // `keep_single_page` prunes document-level structures cleanly too.
    let outline_item_id = doc.add_object(Dictionary::from_iter([
        ("Title", Object::string_literal("Chapter 1")),
        ("Dest", Object::Array(vec![kids[0].clone()])),
    ]));
    let outlines_id = doc.add_object(Dictionary::from_iter([
        ("Type", Object::Name(b"Outlines".to_vec())),
        ("First", Object::Reference(outline_item_id)),
        ("Last", Object::Reference(outline_item_id)),
    ]));

    doc.objects.insert(
        tree_id,
        Object::Dictionary(Dictionary::from_iter([
            ("Type", Object::Name(b"Pages".to_vec())),
            ("Kids", Object::Array(kids)),
            ("Count", Object::Integer(i64::try_from(num_pages).unwrap())),
        ])),
    );
    let catalog_id = doc.add_object(Dictionary::from_iter([
        ("Type", Object::Name(b"Catalog".to_vec())),
        ("Pages", Object::Reference(tree_id)),
        ("Outlines", Object::Reference(outlines_id)),
    ]));
    doc.trailer.set("Root", Object::Reference(catalog_id));
    let mut bytes = Vec::new();
    doc.save_to(&mut bytes).unwrap();
    bytes
}

#[test]
fn poppler_verifies_linear_scaling_and_deduplicated_fonts_on_combined_pdfs() {
    let dir = tempfile::tempdir().unwrap();
    let overlay = PdfOverlay::new(OverlayOptions {
        text_color: TextColor::blue(),
        language: Some("en".to_string()),
        ..Default::default()
    });

    // Build 4-page and 16-page illustrated PDFs (12 KiB unique image per page).
    let small_src = build_illustrated_multipage_pdf(4, 12_288);
    let large_src = build_illustrated_multipage_pdf(16, 12_288);

    let make_pages = |src: &[u8], count: usize| -> Vec<Vec<u8>> {
        (0..count)
            .map(|page| {
                overlay
                    .apply_overlays(
                        src,
                        PageIndex::try_from(page).unwrap(),
                        &[TranslationOverlay::from_typed(
                            ValidRect::try_new(40.0, 40.0, 520.0, 80.0).unwrap(),
                            format!("Translated page {} content", page + 1),
                            14.0,
                            TextAlignment::Left,
                            LineStructure::Visual,
                        )],
                    )
                    .unwrap()
            })
            .collect()
    };

    let small_pages = make_pages(&small_src, 4);
    let large_pages = make_pages(&large_src, 16);

    // O(1) per-single-page scaling: a single page extracted from a 16-page PDF
    // must NOT carry the other 15 pages' 12 KiB images!
    let small_p0_objects = LoDocument::load_mem(&small_pages[0]).unwrap().objects.len();
    let large_p0_objects = LoDocument::load_mem(&large_pages[0]).unwrap().objects.len();
    assert_eq!(
        small_p0_objects, large_p0_objects,
        "single-page PDF object count must be O(1) independent of source page count"
    );
    let size_diff = large_pages[0].len().abs_diff(small_pages[0].len());
    assert!(
        size_diff < 2_048,
        "single-page PDF size grew with total page count: 4p={} vs 16p={}",
        small_pages[0].len(),
        large_pages[0].len()
    );

    // Combined 16-page PDF must scale O(N) (NOT O(N^2)): source (~200 KB) + compact
    // per-page font subsets (~15 KB each) << 600 KB.
    let combined_16 = combine_pdfs(&large_pages).unwrap();
    assert!(
        combined_16.len() < 600_000,
        "combined 16-page PDF bloated to {} bytes (expected O(N) < 600 KB)",
        combined_16.len()
    );

    let combined_path = dir.path().join("combined-16.pdf");
    std::fs::write(&combined_path, &combined_16).unwrap();
    let path_str = combined_path.to_str().unwrap();

    // Poppler `pdfinfo` confirms valid structure and exact page count.
    let info = run_poppler("pdfinfo", &[path_str]);
    assert!(
        info.lines()
            .any(|line| line.starts_with("Pages:") && line.trim().ends_with("16")),
        "pdfinfo did not report 16 pages:\n{info}"
    );

    // Poppler `pdffonts` confirms embedded subsetted CID TrueType fonts with ToUnicode CMap.
    let fonts = run_poppler("pdffonts", &[path_str]);
    let rows = parse_pdffonts(&fonts);
    assert!(!rows.is_empty(), "pdffonts reported no fonts:\n{fonts}");
    for row in &rows {
        assert!(
            row.is_cid_truetype
                && has_iso_subset_prefix(&row.name)
                && row.name.ends_with("+NotoSerif-Regular")
                && row.emb == "yes"
                && row.sub == "yes"
                && row.uni == "yes",
            "unexpected pdffonts entry `{}` in:\n{fonts}",
            row.name
        );
    }

    // Pages 1 and 11 share the exact same glyph set ("Translated page 1[1] content"),
    // so deduplication collapses 16 pages to 15 unique subsetted FontFile2 streams.
    let parsed = LoDocument::load_mem(&combined_16).unwrap();
    let font_files: HashSet<_> = parsed
        .objects
        .values()
        .filter_map(|obj| obj.as_dict().ok())
        .filter(|d| matches!(d.get(b"Type"), Ok(Object::Name(n)) if n == b"FontDescriptor"))
        .filter_map(|d| d.get(b"FontFile2").ok()?.as_reference().ok())
        .collect();
    assert_eq!(
        font_files.len(),
        15,
        "expected pages 1 and 11 to deduplicate to 15 unique subset FontFile2 streams"
    );

    // Combining pages with identical glyph sets deduplicates FontFile2 & FontDescriptor to 1.
    let identical_pages: Vec<Vec<u8>> = (0..6u16)
        .map(|page| {
            overlay
                .apply_overlays(
                    &large_src,
                    PageIndex::new(page),
                    &[TranslationOverlay::from_typed(
                        ValidRect::try_new(40.0, 40.0, 520.0, 80.0).unwrap(),
                        "Identical subset heading".to_string(),
                        14.0,
                        TextAlignment::Left,
                        LineStructure::Visual,
                    )],
                )
                .unwrap()
        })
        .collect();
    let combined_identical = combine_pdfs(&identical_pages).unwrap();
    let parsed_identical = LoDocument::load_mem(&combined_identical).unwrap();
    let identical_font_files: HashSet<_> = parsed_identical
        .objects
        .values()
        .filter_map(|obj| obj.as_dict().ok())
        .filter(|d| matches!(d.get(b"Type"), Ok(Object::Name(n)) if n == b"FontDescriptor"))
        .filter_map(|d| d.get(b"FontFile2").ok()?.as_reference().ok())
        .collect();
    let identical_descriptors: HashSet<_> = parsed_identical
        .objects
        .iter()
        .filter_map(|(id, obj)| {
            let d = obj.as_dict().ok()?;
            matches!(d.get(b"Type"), Ok(Object::Name(n)) if n == b"FontDescriptor").then_some(*id)
        })
        .collect();
    assert_eq!(
        identical_font_files.len(),
        1,
        "expected identical subsets across 6 pages to deduplicate to 1 FontFile2"
    );
    assert_eq!(
        identical_descriptors.len(),
        1,
        "expected identical subsets across 6 pages to deduplicate to 1 FontDescriptor"
    );

    // Poppler `pdftotext` extracts every page's translated text cleanly.
    let extracted = run_poppler("pdftotext", &[path_str, "-"]);
    for page in 1..=16 {
        let needle = format!("Translated page {page} content");
        assert!(
            extracted.contains(&needle),
            "pdftotext missing `{needle}`:\n{extracted}"
        );
    }
}

#[test]
fn poppler_vs_hayro_differential_raster_and_multilingual_extraction() {
    let dir = tempfile::tempdir().unwrap();

    // Create a PDF with a uniform tan background + dark source marks + rotated CropBox.
    let mut doc = LoDocument::with_version("1.7");
    let tree_id = doc.new_object_id();
    let bg_content = "\
        q\n\
        1 0 0 1 20 30 cm\n\
        0.78 0.66 0.48 rg\n\
        0 0 320 220 re f\n\
        0.05 0.05 0.05 rg\n\
        44 150 180 6 re f\n\
        Q\n";
    let content_id = doc.add_object(Stream::new(
        Dictionary::new(),
        bg_content.as_bytes().to_vec(),
    ));
    let page_id = doc.add_object(Dictionary::from_iter([
        ("Type", Object::Name(b"Page".to_vec())),
        ("Parent", Object::Reference(tree_id)),
        ("Contents", Object::Reference(content_id)),
        ("Resources", Object::Dictionary(Dictionary::new())),
        (
            "MediaBox",
            Object::Array(vec![0.into(), 0.into(), 360.into(), 280.into()]),
        ),
        (
            "CropBox",
            Object::Array(vec![20.into(), 30.into(), 340.into(), 250.into()]),
        ),
    ]));
    doc.objects.insert(
        tree_id,
        Object::Dictionary(Dictionary::from_iter([
            ("Type", Object::Name(b"Pages".to_vec())),
            ("Kids", Object::Array(vec![Object::Reference(page_id)])),
            ("Count", Object::Integer(1)),
        ])),
    );
    let catalog_id = doc.add_object(Dictionary::from_iter([
        ("Type", Object::Name(b"Catalog".to_vec())),
        ("Pages", Object::Reference(tree_id)),
    ]));
    doc.trailer.set("Root", Object::Reference(catalog_id));
    let mut src_bytes = Vec::new();
    doc.save_to(&mut src_bytes).unwrap();

    let page0 = PageIndex::new(0);
    let text = "Café Ελληνικά Русский";
    let overlay_bytes = PdfOverlay::new(OverlayOptions {
        text_color: TextColor::blue(),
        language: Some("en".to_string()),
        ..Default::default()
    })
    .apply_overlays(
        &src_bytes,
        page0,
        &[TranslationOverlay {
            bbox: BoundingBox::new(40.0, 56.0, 240.0, 84.0),
            translated: text.to_string(),
            font_size: 14.0,
            alignment: TextAlignment::Left,
            source_line_bboxes: Vec::new(),
            source_line_structure: pdf_translator_core::SourceLineStructure::Visual,
        }],
    )
    .unwrap();

    let pdf_path = dir.path().join("diff.pdf");
    std::fs::write(&pdf_path, &overlay_bytes).unwrap();
    let pdf_str = pdf_path.to_str().unwrap();

    // 1. Differential text extraction: TextExtractor vs Poppler pdftotext
    let hayro_doc = PdfDocument::from_bytes(overlay_bytes).unwrap();
    let our_text = TextExtractor::new(&hayro_doc)
        .extract_page_blocks(page0)
        .unwrap()[0]
        .text
        .clone();
    assert_eq!(our_text, text);

    let poppler_text = run_poppler("pdftotext", &[pdf_str, "-"]);
    assert!(!poppler_text.contains('\u{FFFD}'));
    for token in ["Café", "Ελληνικά", "Русский"] {
        assert!(
            poppler_text.contains(token),
            "Poppler pdftotext missed `{token}`: {poppler_text:?}"
        );
    }

    // 2. Differential raster: hayro (scale 2.0 = 144 DPI) vs Poppler pdftoppm (-r 144)
    let hayro_img = PageRenderer::with_scale(&hayro_doc, 2.0)
        .render_page_rgb(page0)
        .unwrap();
    let ppm_prefix = dir.path().join("poppler-page");
    run_poppler(
        "pdftoppm",
        &[
            "-png",
            "-cropbox",
            "-r",
            "144",
            pdf_str,
            ppm_prefix.to_str().unwrap(),
        ],
    );
    let poppler_png = dir.path().join("poppler-page-1.png");
    let poppler_img = image::open(&poppler_png).unwrap().to_rgb8();

    assert_eq!(
        (hayro_img.width(), hayro_img.height()),
        (poppler_img.width(), poppler_img.height()),
        "hayro and Poppler raster dimensions diverged"
    );

    // Both independent renderers must preserve tan background, erase black
    // source mark, and render blue translated ink inside the overlay region.
    let count_blue = |img: &image::RgbImage| {
        (80..480)
            .flat_map(|x| (112..168).map(move |y| (x, y)))
            .filter(|&(x, y)| {
                let p = img.get_pixel(x, y).0;
                i16::from(p[2]) > 100
                    && i16::from(p[2]) - i16::from(p[0]) > 45
                    && i16::from(p[2]) - i16::from(p[1]) > 45
            })
            .count()
    };
    let count_black = |img: &image::RgbImage| {
        (80..480)
            .flat_map(|x| (112..168).map(move |y| (x, y)))
            .filter(|&(x, y)| {
                let p = img.get_pixel(x, y).0;
                p[0] < 40 && p[1] < 40 && p[2] < 40
            })
            .count()
    };
    let hayro_blue = count_blue(&hayro_img);
    let poppler_blue = count_blue(&poppler_img);
    assert!(hayro_blue > 200 && poppler_blue > 200);
    assert_eq!(count_black(&hayro_img), 0);
    assert_eq!(count_black(&poppler_img), 0);

    // Background corner inside cover must match uniform tan (~199, 168, 122) in both renderers.
    for (name, img) in [("hayro", &hayro_img), ("poppler", &poppler_img)] {
        let px = img.get_pixel(470, 160).0;
        for (actual, expected) in px.into_iter().zip([199_u8, 168, 122]) {
            assert!(
                actual.abs_diff(expected) <= 4,
                "{name} tan background diverged: got {px:?}"
            );
        }
    }

    // 3. Optional CJK/Devanagari/Thai font pack Poppler structural + pdftotext check.
    let fixtures = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/fonts");
    for (kind, file, lang, sample) in [
        (
            FontPackKind::NotoCjkSc,
            "NotoSansSC-Regular.ttf",
            "zh-CN",
            "中文汉字",
        ),
        (
            FontPackKind::NotoSansThai,
            "NotoSansThai-Regular.ttf",
            "th",
            "ภาษาไทย",
        ),
    ] {
        let cfg = AppConfig {
            target_lang: Lang::new(lang),
            font_packs: vec![FontPackConfig {
                kind,
                path: fixtures.join(file),
            }],
            ..AppConfig::default()
        };
        let registry = FontRegistry::from_config(&cfg).unwrap();
        let bytes = PdfOverlay::from_registry(
            OverlayOptions {
                language: Some(lang.to_string()),
                ..Default::default()
            },
            &registry,
        )
        .apply_overlays(
            &src_bytes,
            PageIndex::new(0),
            &[TranslationOverlay::from_typed(
                ValidRect::try_new(40.0, 56.0, 260.0, 110.0).unwrap(),
                sample.to_string(),
                18.0,
                TextAlignment::Left,
                LineStructure::Visual,
            )],
        )
        .unwrap();
        let pack_pdf = dir.path().join(format!("pack-{lang}.pdf"));
        std::fs::write(&pack_pdf, &bytes).unwrap();
        let p = pack_pdf.to_str().unwrap();
        let _ = run_poppler("pdfinfo", &[p]);
        let extracted = run_poppler("pdftotext", &[p, "-"]);
        assert!(
            !extracted.contains('\u{FFFD}') && extracted.contains(sample),
            "Poppler pdftotext failed for {lang}: {extracted:?}"
        );
    }
}

fn build_tan_source_pdf() -> Vec<u8> {
    let mut doc = LoDocument::with_version("1.7");
    let tree_id = doc.new_object_id();
    let bg_content = "\
        q\n\
        0.78 0.66 0.48 rg\n\
        0 0 420 220 re f\n\
        0.05 0.05 0.05 rg\n\
        44 130 220 6 re f\n\
        Q\n";
    let content_id = doc.add_object(Stream::new(
        Dictionary::new(),
        bg_content.as_bytes().to_vec(),
    ));
    let page_id = doc.add_object(Dictionary::from_iter([
        ("Type", Object::Name(b"Page".to_vec())),
        ("Parent", Object::Reference(tree_id)),
        ("Contents", Object::Reference(content_id)),
        ("Resources", Object::Dictionary(Dictionary::new())),
        (
            "MediaBox",
            Object::Array(vec![0.into(), 0.into(), 420.into(), 220.into()]),
        ),
    ]));
    doc.objects.insert(
        tree_id,
        Object::Dictionary(Dictionary::from_iter([
            ("Type", Object::Name(b"Pages".to_vec())),
            ("Kids", Object::Array(vec![Object::Reference(page_id)])),
            ("Count", Object::Integer(1)),
        ])),
    );
    let catalog_id = doc.add_object(Dictionary::from_iter([
        ("Type", Object::Name(b"Catalog".to_vec())),
        ("Pages", Object::Reference(tree_id)),
    ]));
    doc.trailer.set("Root", Object::Reference(catalog_id));
    let mut bytes = Vec::new();
    doc.save_to(&mut bytes).unwrap();
    bytes
}

fn patch_os2_fs_type(base: &[u8], value: u16) -> Vec<u8> {
    let mut bytes = base.to_vec();
    let table_count = usize::from(u16::from_be_bytes([bytes[4], bytes[5]]));
    let record = (0..table_count)
        .map(|i| 12 + i * 16)
        .find(|&off| &bytes[off..off + 4] == b"OS/2")
        .unwrap();
    let table_offset = usize::try_from(u32::from_be_bytes([
        bytes[record + 8],
        bytes[record + 9],
        bytes[record + 10],
        bytes[record + 11],
    ]))
    .unwrap();
    bytes[table_offset + 8..table_offset + 10].copy_from_slice(&value.to_be_bytes());
    bytes
}

#[test]
fn poppler_verifies_truetype_subsetting_across_scripts_cjk_and_no_subset_flag() {
    let dir = tempfile::tempdir().unwrap();
    let src_bytes = build_tan_source_pdf();
    let fixtures = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/fonts");

    let count_blue = |img: &image::RgbImage| {
        (60..760)
            .flat_map(|x| (80..240).map(move |y| (x, y)))
            .filter(|&(x, y)| {
                let p = img.get_pixel(x, y).0;
                i16::from(p[2]) > 100
                    && i16::from(p[2]) - i16::from(p[0]) > 45
                    && i16::from(p[2]) - i16::from(p[1]) > 45
            })
            .count()
    };
    let count_black = |img: &image::RgbImage| {
        (60..760)
            .flat_map(|x| (80..240).map(move |y| (x, y)))
            .filter(|&(x, y)| {
                let p = img.get_pixel(x, y).0;
                p[0] < 40 && p[1] < 40 && p[2] < 40
            })
            .count()
    };

    // 1. Built-in scripts: Latin (composites), Greek/Cyrillic, Arabic (heavy composites), Hebrew.
    let cases: [(&str, &str, &str, TextAlignment, &[&str]); 4] = [
        (
            "latin",
            "en",
            "Café Résumé naïve — 2026",
            TextAlignment::Left,
            &["Café", "Résumé", "naïve", "2026"],
        ),
        (
            "greek-cyrillic",
            "ru",
            "Ελληνικά Русский Українська",
            TextAlignment::Left,
            &["Ελληνικά", "Русский", "Українська"],
        ),
        (
            "arabic",
            "ar",
            "مَرْحَبًا بالعالم — ٢٠٢٦",
            TextAlignment::Right,
            // HarfRust emits RTL glyphs in visual LTR order; Poppler `pdftotext`
            // reads ToUnicode per glyph (visual order), while `TextExtractor`
            // recovers exact logical order via `/ActualText`.
            &["٢٠٢٦", "ملاعلاب"],
        ),
        (
            "hebrew",
            "he",
            "שָׁלוֹם PDF 2.0 — 2026",
            TextAlignment::Right,
            &["PDF", "2.0", "2026", "ש"],
        ),
    ];

    for (label, lang, sample, alignment, pdftotext_tokens) in cases {
        let out_bytes = PdfOverlay::new(OverlayOptions {
            text_color: TextColor::blue(),
            language: Some(lang.to_string()),
            ..Default::default()
        })
        .apply_overlays(
            &src_bytes,
            PageIndex::new(0),
            &[TranslationOverlay::from_typed(
                ValidRect::try_new(30.0, 40.0, 380.0, 120.0).unwrap(),
                sample.to_string(),
                18.0,
                alignment,
                LineStructure::Visual,
            )],
        )
        .unwrap();

        let pdf_path = dir.path().join(format!("subset-{label}.pdf"));
        std::fs::write(&pdf_path, &out_bytes).unwrap();
        let path_str = pdf_path.to_str().unwrap();

        let info = run_poppler("pdfinfo", &[path_str]);
        assert!(
            info.lines()
                .any(|line| line.starts_with("Pages:") && line.trim().ends_with('1')),
            "{label} pdfinfo failed:\n{info}"
        );

        let fonts = run_poppler("pdffonts", &[path_str]);
        let rows = parse_pdffonts(&fonts);
        assert!(!rows.is_empty(), "{label} pdffonts empty:\n{fonts}");
        for row in &rows {
            assert!(
                row.is_cid_truetype
                    && has_iso_subset_prefix(&row.name)
                    && row.emb == "yes"
                    && row.sub == "yes"
                    && row.uni == "yes",
                "{label} unexpected pdffonts row `{}`:\n{fonts}",
                row.name
            );
        }

        let hayro_doc = PdfDocument::from_bytes(out_bytes).unwrap();
        let extracted_hayro = TextExtractor::new(&hayro_doc)
            .extract_page_blocks(PageIndex::new(0))
            .unwrap()
            .into_iter()
            .map(|b| b.text)
            .collect::<String>();
        assert_eq!(
            extracted_hayro, sample,
            "{label}: TextExtractor logical text mismatch"
        );

        let poppler_text = run_poppler("pdftotext", &[path_str, "-"]);
        assert!(
            !poppler_text.contains('\u{FFFD}'),
            "{label}: pdftotext emitted replacement char: {poppler_text:?}"
        );
        for token in pdftotext_tokens {
            assert!(
                poppler_text.contains(token),
                "{label}: pdftotext missed `{token}` in {poppler_text:?}"
            );
        }

        let hayro_img = PageRenderer::with_scale(&hayro_doc, 2.0)
            .render_page_rgb(PageIndex::new(0))
            .unwrap();
        let ppm_prefix = dir.path().join(format!("ppm-{label}"));
        run_poppler(
            "pdftoppm",
            &[
                "-png",
                "-cropbox",
                "-r",
                "144",
                path_str,
                ppm_prefix.to_str().unwrap(),
            ],
        );
        let poppler_img = image::open(dir.path().join(format!("ppm-{label}-1.png")))
            .unwrap()
            .to_rgb8();
        assert_eq!(hayro_img.dimensions(), poppler_img.dimensions());
        let h_blue = count_blue(&hayro_img);
        let p_blue = count_blue(&poppler_img);
        assert!(
            h_blue > 150 && p_blue > 150,
            "{label}: insufficient rendered blue ink (hayro={h_blue}, poppler={p_blue})"
        );
        assert_eq!(
            count_black(&hayro_img),
            0,
            "{label}: hayro left black source mark"
        );
        assert_eq!(
            count_black(&poppler_img),
            0,
            "{label}: Poppler left black source mark"
        );
    }

    // 2. 10.6 MiB CJK fixture (`NotoSansSC-Regular.ttf`): verify >10x-100x size reduction,
    // valid subsetted Type0 TrueType font in `pdffonts`, raster parity, and exact text.
    let cjk_sample = "这是一段简体中文翻译段落，包含数字 2026 以及英文 PDF。";
    let cjk_cfg = AppConfig {
        target_lang: Lang::new("zh-CN"),
        font_packs: vec![FontPackConfig {
            kind: FontPackKind::NotoCjkSc,
            path: fixtures.join("NotoSansSC-Regular.ttf"),
        }],
        ..AppConfig::default()
    };
    let cjk_registry = FontRegistry::from_config(&cjk_cfg).unwrap();
    let cjk_pdf_bytes = PdfOverlay::from_registry(
        OverlayOptions {
            text_color: TextColor::blue(),
            language: Some("zh-CN".to_string()),
            ..Default::default()
        },
        &cjk_registry,
    )
    .apply_overlays(
        &src_bytes,
        PageIndex::new(0),
        &[TranslationOverlay::from_typed(
            ValidRect::try_new(30.0, 40.0, 380.0, 120.0).unwrap(),
            cjk_sample.to_string(),
            16.0,
            TextAlignment::Left,
            LineStructure::Visual,
        )],
    )
    .unwrap();
    assert!(
        cjk_pdf_bytes.len() < 512_000,
        "single-page CJK subsetted PDF must be < 512 KB (down from ~6.65 MB), got {} bytes",
        cjk_pdf_bytes.len()
    );

    let cjk_path = dir.path().join("subset-cjk.pdf");
    std::fs::write(&cjk_path, &cjk_pdf_bytes).unwrap();
    let cjk_str = cjk_path.to_str().unwrap();

    let cjk_info = run_poppler("pdfinfo", &[cjk_str]);
    assert!(
        cjk_info
            .lines()
            .any(|line| line.starts_with("Pages:") && line.trim().ends_with('1'))
    );
    let cjk_fonts = run_poppler("pdffonts", &[cjk_str]);
    let cjk_rows = parse_pdffonts(&cjk_fonts);
    assert!(
        cjk_rows
            .iter()
            .any(|row| has_iso_subset_prefix(&row.name) && row.name.contains("NotoSansSC")),
        "expected subsetted NotoSansSC in pdffonts:\n{cjk_fonts}"
    );
    for row in &cjk_rows {
        assert!(
            row.is_cid_truetype
                && has_iso_subset_prefix(&row.name)
                && row.emb == "yes"
                && row.sub == "yes"
                && row.uni == "yes",
            "unexpected CJK pdffonts entry `{}`:\n{cjk_fonts}",
            row.name
        );
    }

    let cjk_doc = PdfDocument::from_bytes(cjk_pdf_bytes).unwrap();
    let cjk_hayro_text = TextExtractor::new(&cjk_doc)
        .extract_page_blocks(PageIndex::new(0))
        .unwrap()
        .into_iter()
        .map(|b| b.text)
        .collect::<String>();
    assert_eq!(cjk_hayro_text, cjk_sample);

    let cjk_poppler_text = run_poppler("pdftotext", &[cjk_str, "-"]);
    assert!(!cjk_poppler_text.contains('\u{FFFD}'));
    for token in ["这是一段简体中文翻译段落", "2026", "PDF"] {
        assert!(
            cjk_poppler_text.contains(token),
            "CJK pdftotext missed `{token}` in {cjk_poppler_text:?}"
        );
    }

    let cjk_hayro_img = PageRenderer::with_scale(&cjk_doc, 2.0)
        .render_page_rgb(PageIndex::new(0))
        .unwrap();
    let cjk_ppm = dir.path().join("ppm-cjk");
    run_poppler(
        "pdftoppm",
        &[
            "-png",
            "-cropbox",
            "-r",
            "144",
            cjk_str,
            cjk_ppm.to_str().unwrap(),
        ],
    );
    let cjk_poppler_img = image::open(dir.path().join("ppm-cjk-1.png"))
        .unwrap()
        .to_rgb8();
    assert_eq!(cjk_hayro_img.dimensions(), cjk_poppler_img.dimensions());
    assert!(count_blue(&cjk_hayro_img) > 300 && count_blue(&cjk_poppler_img) > 300);
    assert_eq!(count_black(&cjk_hayro_img), 0);
    assert_eq!(count_black(&cjk_poppler_img), 0);

    // 3. OS/2 fsType & 0x0100 (no-subsetting flag) must skip subsetting and embed the full
    // font stream without any `^[A-Z]{6}+` subset prefix.
    let thai_raw = std::fs::read(fixtures.join("NotoSansThai-Regular.ttf")).unwrap();
    let no_subset_thai = patch_os2_fs_type(&thai_raw, 0x0100);
    let mut thai_file = tempfile::NamedTempFile::new().unwrap();
    thai_file.write_all(&no_subset_thai).unwrap();
    let no_subset_cfg = AppConfig {
        target_lang: Lang::new("th"),
        font_packs: vec![FontPackConfig {
            kind: FontPackKind::NotoSansThai,
            path: thai_file.path().to_path_buf(),
        }],
        ..AppConfig::default()
    };
    let no_subset_registry = FontRegistry::from_config(&no_subset_cfg).unwrap();
    let thai_sample = "ภาษาไทย";
    let no_subset_pdf = PdfOverlay::from_registry(
        OverlayOptions {
            text_color: TextColor::blue(),
            language: Some("th".to_string()),
            ..Default::default()
        },
        &no_subset_registry,
    )
    .apply_overlays(
        &src_bytes,
        PageIndex::new(0),
        &[TranslationOverlay::from_typed(
            ValidRect::try_new(30.0, 40.0, 380.0, 120.0).unwrap(),
            thai_sample.to_string(),
            18.0,
            TextAlignment::Left,
            LineStructure::Visual,
        )],
    )
    .unwrap();

    let no_subset_path = dir.path().join("no-subset-thai.pdf");
    std::fs::write(&no_subset_path, &no_subset_pdf).unwrap();
    let no_subset_str = no_subset_path.to_str().unwrap();

    let no_subset_fonts = run_poppler("pdffonts", &[no_subset_str]);
    let no_subset_rows = parse_pdffonts(&no_subset_fonts);
    let thai_entry = no_subset_rows
        .iter()
        .find(|row| row.name.contains("NotoSansThai"))
        .unwrap_or_else(|| panic!("expected NotoSansThai in pdffonts:\n{no_subset_fonts}"));
    assert!(
        !has_iso_subset_prefix(&thai_entry.name)
            && thai_entry.name.starts_with("PDFTranslator-NotoSansThai-")
            && thai_entry.emb == "yes"
            && thai_entry.sub == "no"
            && thai_entry.uni == "yes",
        "no-subsetting font must not carry a subset prefix or sub=yes:\n{no_subset_fonts}"
    );

    let parsed_no_subset = LoDocument::load_mem(&no_subset_pdf).unwrap();
    let full_length1_present = parsed_no_subset.objects.values().any(|obj| {
        obj.as_stream()
            .ok()
            .and_then(|s| s.dict.get(b"Length1").ok())
            .and_then(|v| v.as_i64().ok())
            == i64::try_from(no_subset_thai.len()).ok()
    });
    assert!(
        full_length1_present,
        "no-subsetting font must embed the full {} byte TTF stream",
        no_subset_thai.len()
    );

    let no_subset_poppler_text = run_poppler("pdftotext", &[no_subset_str, "-"]);
    assert!(
        !no_subset_poppler_text.contains('\u{FFFD}')
            && no_subset_poppler_text.contains(thai_sample),
        "no-subsetting Thai pdftotext failed: {no_subset_poppler_text:?}"
    );
    let no_subset_doc = PdfDocument::from_bytes(no_subset_pdf).unwrap();
    let no_subset_hayro_text = TextExtractor::new(&no_subset_doc)
        .extract_page_blocks(PageIndex::new(0))
        .unwrap()
        .into_iter()
        .map(|b| b.text)
        .collect::<String>();
    assert_eq!(no_subset_hayro_text, thai_sample);
}
