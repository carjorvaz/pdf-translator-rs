#![allow(
    clippy::cast_precision_loss,
    clippy::expect_used,
    clippy::panic,
    clippy::too_many_lines,
    clippy::unwrap_used
)]

//! Deterministic seeded simulation/property fuzzer for PDF layout, bidi,
//! rotation/CropBox geometry, collision adjustment, ActualText parsing
//! (including nested `BMC..EMC`), font pack validation, config clamping, and
//! `PageIndex` boundaries.

use std::collections::BTreeSet;
use std::io::Write as _;
use std::path::{Path, PathBuf};

use lopdf::{Dictionary, Document as LoDocument, Object, Stream, content::Content};
use pdf_translator_core::pdf::subset::{
    SubsetOutcome, SubsetTag, strip_subset_prefix, subset_truetype_font,
};
use pdf_translator_core::pdf::{combine_pdfs, extract_single_page_pdf};
use pdf_translator_core::{
    AppConfig, BoundingBox, FontPackConfig, FontPackKind, FontRegistry, Lang, LineStructure,
    NormalizedRgb, OverlayOptions, PageGeometry, PageIndex, PageRenderer, PageRotation,
    PdfDocument, PdfOverlay, PdfTranslator, SourceLineStructure, TextAlignment, TextColor,
    TextExtractor, TranslationOverlay, ValidRect, source_languages, target_languages,
};
use skrifa::{
    MetadataProvider,
    prelude::FontRef,
    raw::{TableProvider, tables::glyf::Glyph},
};

struct SplitMix64(u64);

impl SplitMix64 {
    const fn new(seed: u64) -> Self {
        Self(seed)
    }

    const fn next_u64(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    fn range_usize(&mut self, lo: usize, hi: usize) -> usize {
        lo + (usize::try_from(self.next_u64()).unwrap_or(0) % (hi - lo))
    }

    fn range_f32(&mut self, lo: f32, hi: f32) -> f32 {
        let unit = ((self.next_u64() >> 40) as f32) / ((1_u32 << 24) as f32);
        lo + unit * (hi - lo)
    }

    fn choose<'a, T>(&mut self, items: &'a [T]) -> &'a T {
        let idx = self.range_usize(0, items.len());
        &items[idx]
    }
}

fn blank_pdf_with_geometry(
    media_box: [f32; 4],
    crop_box: Option<[f32; 4]>,
    rotation: PageRotation,
) -> Vec<u8> {
    let mut doc = LoDocument::with_version("1.7");
    let tree_id = doc.new_object_id();
    let content_id = doc.add_object(Stream::new(Dictionary::new(), Vec::new()));
    let mut page_dict = Dictionary::from_iter([
        ("Type", Object::Name(b"Page".to_vec())),
        ("Parent", Object::Reference(tree_id)),
        ("Contents", Object::Reference(content_id)),
        ("Resources", Object::Dictionary(Dictionary::new())),
        (
            "MediaBox",
            Object::Array(media_box.into_iter().map(Object::Real).collect()),
        ),
        ("Rotate", Object::Integer(rotation.as_degrees())),
    ]);
    if let Some(crop) = crop_box {
        page_dict.set(
            "CropBox",
            Object::Array(crop.into_iter().map(Object::Real).collect()),
        );
    }
    let page_id = doc.add_object(page_dict);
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

#[test]
fn seeded_layout_and_collision_property_fuzzing() {
    let sample_texts = [
        "Short heading",
        "Ordinary prose that wraps cleanly across several lines inside a bounded column.",
        "Antidisestablishmentarianism supercalifragilisticexpialidocious",
        "مرحبا بالعالم — PDF 2.0 / ٢٠٢٦",
        "السَّلَامُ عَلَيْكُمْ مع أرقام 12345",
        "שָׁלוֹם PDF 2.0 — מִסְפָּר 2026",
        "Ελληνικά Русский Українська Български ⏱",
        "فارسی و اُردُو معاً",
        "Line one  \nLine two\nLine three",
        "alpha   beta   gamma",
    ];
    let alignments = [
        TextAlignment::Left,
        TextAlignment::Center,
        TextAlignment::Right,
    ];
    let rotations = [
        PageRotation::Deg0,
        PageRotation::Deg90,
        PageRotation::Deg180,
        PageRotation::Deg270,
    ];
    let languages = [
        None,
        Some("en"),
        Some("ar"),
        Some("he"),
        Some("fa"),
        Some("ur"),
    ];

    let mut rng = SplitMix64::new(0x5EED_CAFE_2026_0001);
    let mut succeeded_cases = 0_usize;

    for trial in 0..28 {
        let rot = *rng.choose(&rotations);
        let origin_x = rng.range_f32(-60.0, 40.0);
        let origin_y = rng.range_f32(-60.0, 40.0);
        let page_w = rng.range_f32(280.0, 620.0);
        let page_h = rng.range_f32(360.0, 820.0);
        let visible =
            ValidRect::try_new(origin_x, origin_y, origin_x + page_w, origin_y + page_h).unwrap();
        let geometry = PageGeometry::new(visible, rot);
        let local = geometry.local_box();

        // Verify content_matrix <-> user_to_local exact roundtrip for corners.
        let m = geometry.content_matrix();
        for (lx, ly) in [
            (0.0_f32, 0.0_f32),
            (local.width(), 0.0),
            (0.0, local.height()),
            (local.width(), local.height()),
        ] {
            let ux = m[0].mul_add(lx, m[2].mul_add(ly, m[4]));
            let uy = m[1].mul_add(lx, m[3].mul_add(ly, m[5]));
            let (rx, ry) = geometry.user_to_local(ux, uy);
            assert!(
                (rx - lx).abs() < 0.01 && (ry - ly).abs() < 0.01,
                "rotation {rot:?} matrix roundtrip mismatch: ({lx},{ly}) -> ({rx},{ry})"
            );
        }

        let block_count = rng.range_usize(1, 14);
        let mut overlays = Vec::with_capacity(block_count);
        for _ in 0..block_count {
            let w = rng.range_f32(45.0, (local.width() * 0.65).max(50.0));
            let h = rng.range_f32(18.0, 85.0);
            let x0 = rng.range_f32(-10.0, (local.width() - 30.0).max(0.0));
            let y0 = rng.range_f32(0.0, (local.height() - h).max(1.0));
            let text = (*rng.choose(&sample_texts)).to_string();
            let font_size = rng.range_f32(7.0, 22.0);
            let alignment = *rng.choose(&alignments);
            overlays.push(TranslationOverlay {
                bbox: BoundingBox::new(x0, y0, x0 + w, y0 + h),
                translated: text,
                font_size,
                alignment,
                source_line_bboxes: Vec::new(),
                source_line_structure: SourceLineStructure::Visual,
            });
        }

        let lang = *rng.choose(&languages);
        let overlay_engine = PdfOverlay::new(OverlayOptions {
            text_color: TextColor::blue(),
            font_size: None,
            language: lang.map(ToOwned::to_owned),
        });

        let planned = overlay_engine.plan_page_layout(&overlays, geometry);
        if let Ok(blocks) = planned {
            succeeded_cases += 1;
            assert_eq!(blocks.len(), overlays.len());

            let mut expected_texts: Vec<&str> =
                overlays.iter().map(|o| o.translated.as_str()).collect();
            expected_texts.sort_unstable();
            let mut actual_texts: Vec<String> = Vec::with_capacity(blocks.len());

            for (cover, lines) in &blocks {
                // Invariant 1: cover stays strictly within visible local page.
                assert!(cover.x0() >= -0.001 && cover.y0() >= -0.001);
                assert!(cover.x1() <= local.width() + 0.001);
                assert!(cover.y1() <= local.height() + 0.001);

                // Invariant 2: all placed lines have finite coords and stay on-page vertically.
                let mut combined_logical = String::new();
                for placed in lines {
                    assert!(placed.x.is_finite() && placed.baseline_y.is_finite());
                    assert!(placed.line.width.is_finite());
                    assert!(
                        placed.baseline_y - placed.line.descent >= -0.01,
                        "trial {trial}: bottom overflow {}",
                        placed.baseline_y - placed.line.descent
                    );
                    assert!(
                        placed.baseline_y + placed.line.ascent <= local.height() + 0.01,
                        "trial {trial}: top overflow {}",
                        placed.baseline_y + placed.line.ascent
                    );
                    combined_logical.push_str(&placed.line.logical_text);
                }
                actual_texts.push(combined_logical);
            }

            // Invariant 3: exact byte-for-byte logical_text conservation.
            let mut actual_refs: Vec<&str> = actual_texts.iter().map(String::as_str).collect();
            actual_refs.sort_unstable();
            assert_eq!(
                actual_refs, expected_texts,
                "trial {trial}: logical text was mutated or truncated"
            );

            // Invariant 4: no cross-block text overlap for horizontally overlapping blocks.
            for i in 0..blocks.len() {
                for j in (i + 1)..blocks.len() {
                    let (a_left, a_right, a_bottom, a_top) = block_text_extents(&blocks[i]);
                    let (b_left, b_right, b_bottom, b_top) = block_text_extents(&blocks[j]);
                    if a_left < b_right && b_left < a_right {
                        let separated = b_top <= a_bottom - 7.99 || a_top <= b_bottom - 7.99;
                        assert!(
                            separated,
                            "trial {trial}: overlapping blocks ({a_bottom}..{a_top}) vs ({b_bottom}..{b_top})"
                        );
                    }
                }
            }

            // On a subset of trials, verify full PDF generation + lopdf Content::decode + ActualText roundtrip.
            if trial % 4 == 0 {
                let media = [
                    origin_x - 10.0,
                    origin_y - 10.0,
                    origin_x + page_w + 10.0,
                    origin_y + page_h + 10.0,
                ];
                let pdf = blank_pdf_with_geometry(media, Some(visible.as_array()), rot);
                let out = overlay_engine
                    .apply_overlays(&pdf, PageIndex::new(0), &overlays)
                    .expect("valid planned layout must render to PDF");
                let parsed = LoDocument::load_mem(&out).expect("output PDF parses");
                let page_id = *parsed.get_pages().get(&1).expect("single page");
                let content_bytes = parsed.get_page_content(page_id);
                let decoded = Content::decode(&content_bytes).expect("overlay stream decodes");
                assert!(!decoded.operations.is_empty());

                // Verify coalesced Tf: at most one Tf per font run, strictly fewer Tf than Tj when multi-char.
                let font_select_ops = decoded
                    .operations
                    .iter()
                    .filter(|op| op.operator == "Tf")
                    .count();
                let glyph_show_ops = decoded
                    .operations
                    .iter()
                    .filter(|op| op.operator == "Tj")
                    .count();
                assert!(font_select_ops > 0 && glyph_show_ops > 0);
                if glyph_show_ops > 10 {
                    assert!(
                        font_select_ops < glyph_show_ops,
                        "Tf should be coalesced across glyph runs: tf={font_select_ops}, tj={glyph_show_ops}"
                    );
                }
            }
        }
    }

    assert!(
        succeeded_cases >= 20,
        "expected majority of seeded trials to succeed, got {succeeded_cases}"
    );
}

fn block_text_extents(
    (cover, lines): &(ValidRect, Vec<pdf_translator_core::PlacedLine>),
) -> (f32, f32, f32, f32) {
    let mut left = f32::INFINITY;
    let mut right = f32::NEG_INFINITY;
    let mut bottom = f32::INFINITY;
    let mut top = f32::NEG_INFINITY;
    for placed in lines {
        left = left.min(placed.x);
        right = right.max(placed.x + placed.line.width);
        bottom = bottom.min(placed.baseline_y - placed.line.descent);
        top = top.max(placed.baseline_y + placed.line.ascent);
    }
    if left.is_finite() {
        (left, right, bottom, top)
    } else {
        (cover.x0(), cover.x1(), cover.y0(), cover.y1())
    }
}

#[test]
fn pathological_inputs_and_edge_geometry_are_rejected_cleanly() {
    let geometry = PageGeometry::new(
        ValidRect::try_new(0.0, 0.0, 100.0, 100.0).unwrap(),
        PageRotation::Deg0,
    );
    let engine = PdfOverlay::new(OverlayOptions::default());

    for bad_bbox in [
        BoundingBox::new(f32::NAN, 10.0, 50.0, 30.0),
        BoundingBox::new(10.0, f32::INFINITY, 50.0, 30.0),
        BoundingBox::new(50.0, 10.0, 50.0, 30.0),
        BoundingBox::new(60.0, 10.0, 50.0, 30.0),
        BoundingBox::new(110.0, 10.0, 130.0, 30.0),
    ] {
        let overlay = TranslationOverlay {
            bbox: bad_bbox,
            translated: "bad".to_string(),
            font_size: 12.0,
            alignment: TextAlignment::Left,
            source_line_bboxes: Vec::new(),
            source_line_structure: SourceLineStructure::Visual,
        };
        assert!(engine.plan_page_layout(&[overlay], geometry).is_err());
    }

    // Non-finite font size rejected.
    let nan_font = TranslationOverlay {
        bbox: BoundingBox::new(10.0, 10.0, 80.0, 40.0),
        translated: "ok".to_string(),
        font_size: f32::NAN,
        alignment: TextAlignment::Left,
        source_line_bboxes: Vec::new(),
        source_line_structure: SourceLineStructure::Visual,
    };
    assert!(engine.plan_page_layout(&[nan_font], geometry).is_err());

    // Impossible vertical fit fails loudly instead of clipping.
    let tiny_page = PageGeometry::new(
        ValidRect::try_new(0.0, 0.0, 50.0, 4.0).unwrap(),
        PageRotation::Deg0,
    );
    let impossible = TranslationOverlay {
        bbox: BoundingBox::new(0.0, 0.0, 50.0, 4.0),
        translated: "visible".to_string(),
        font_size: 12.0,
        alignment: TextAlignment::Left,
        source_line_bboxes: Vec::new(),
        source_line_structure: SourceLineStructure::Visual,
    };
    assert!(engine.plan_page_layout(&[impossible], tiny_page).is_err());

    // Uncovered emoji fails cleanly instead of emitting tofu.
    let emoji = TranslationOverlay {
        bbox: BoundingBox::new(10.0, 10.0, 90.0, 40.0),
        translated: "Arabic 💩".to_string(),
        font_size: 12.0,
        alignment: TextAlignment::Left,
        source_line_bboxes: Vec::new(),
        source_line_structure: SourceLineStructure::Visual,
    };
    let err = engine.plan_page_layout(&[emoji], geometry).unwrap_err();
    assert!(err.to_string().contains("do not cover grapheme"));
    assert!(err.to_string().contains("U+1F4A9"));
}

#[test]
fn actual_text_parser_handles_nested_bmc_emc_and_direct_contents_promotion() {
    // 1. Single indirect Contents stream on page promotes cleanly to a 2-stream array on overlay append.
    let mut doc = LoDocument::with_version("1.7");
    let tree_id = doc.new_object_id();
    let existing_content_id = doc.add_object(Stream::new(Dictionary::new(), b"q Q\n".to_vec()));
    let page_id = doc.add_object(Dictionary::from_iter([
        ("Type", Object::Name(b"Page".to_vec())),
        ("Parent", Object::Reference(tree_id)),
        ("Contents", Object::Reference(existing_content_id)),
        ("Resources", Object::Dictionary(Dictionary::new())),
        (
            "MediaBox",
            Object::Array(vec![0.into(), 0.into(), 400.into(), 300.into()]),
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
    let mut direct_pdf = Vec::new();
    doc.save_to(&mut direct_pdf).unwrap();

    let overlaid = PdfOverlay::new(OverlayOptions::default())
        .apply_overlays(
            &direct_pdf,
            PageIndex::new(0),
            &[TranslationOverlay::from_typed(
                ValidRect::try_new(40.0, 40.0, 320.0, 90.0).unwrap(),
                "Promoted stream text".to_string(),
                14.0,
                TextAlignment::Left,
                LineStructure::Visual,
            )],
        )
        .unwrap();
    let mut parsed = LoDocument::load_mem(&overlaid).unwrap();
    let p1 = *parsed.get_pages().get(&1).unwrap();
    let contents = parsed
        .get_object(p1)
        .unwrap()
        .as_dict()
        .unwrap()
        .get(b"Contents")
        .unwrap()
        .as_array()
        .unwrap();
    assert_eq!(contents.len(), 2);

    // 2. Inject nested `BMC ... EMC` inside our `/Span << /PDFTranslator true /ActualText ... >> BDC ... EMC`
    // and verify the ActualTextParser does NOT prematurely close the span at the inner EMC!
    let overlay_stream_id = contents[1].as_reference().unwrap();
    let stream = parsed
        .get_object_mut(overlay_stream_id)
        .unwrap()
        .as_stream_mut()
        .unwrap();
    let plain = String::from_utf8(stream.decompressed_content().unwrap()).unwrap();
    let nested = plain.replacen("BT\n", "/Artifact BMC\nEMC\nBT\n", 1);
    assert!(nested.contains("/Artifact BMC\nEMC\nBT\n"));
    stream.set_plain_content(nested.into_bytes());
    let mut mutated_bytes = Vec::new();
    parsed.save_to(&mut mutated_bytes).unwrap();

    let reopened = PdfDocument::from_bytes(mutated_bytes).unwrap();
    let extracted = TextExtractor::new(&reopened)
        .extract_page_blocks(PageIndex::new(0))
        .unwrap();
    assert_eq!(extracted.len(), 1);
    assert_eq!(extracted[0].text, "Promoted stream text");
}

#[test]
fn ordinary_pdf_skips_lazy_lopdf_and_combine_handles_gapped_object_ids() {
    let ordinary = PdfDocument::from_bytes(include_bytes!("fixtures/test.pdf").to_vec()).unwrap();
    assert!(!ordinary.lopdf_cache_initialized());
    TextExtractor::new(&ordinary)
        .extract_page_blocks(PageIndex::new(0))
        .unwrap();
    assert!(
        !ordinary.lopdf_cache_initialized(),
        "ordinary PDF without project fonts must not initialize lopdf"
    );

    // Build two PDFs with deliberate large object-ID gaps and combine them.
    let make_gapped = |label: &str| {
        let mut doc = LoDocument::with_version("1.5");
        let content_id = (500, 0);
        doc.objects.insert(
            content_id,
            Object::Stream(Stream::new(Dictionary::new(), Vec::new())),
        );
        let page_id = (700, 0);
        let tree_id = (800, 0);
        let catalog_id = (900, 0);
        doc.objects.insert(
            page_id,
            Object::Dictionary(Dictionary::from_iter([
                ("Type", Object::Name(b"Page".to_vec())),
                ("Parent", Object::Reference(tree_id)),
                ("Contents", Object::Reference(content_id)),
                ("Resources", Object::Dictionary(Dictionary::new())),
                (
                    "MediaBox",
                    Object::Array(vec![0.into(), 0.into(), 300.into(), 200.into()]),
                ),
            ])),
        );
        doc.objects.insert(
            tree_id,
            Object::Dictionary(Dictionary::from_iter([
                ("Type", Object::Name(b"Pages".to_vec())),
                ("Kids", Object::Array(vec![Object::Reference(page_id)])),
                ("Count", Object::Integer(1)),
            ])),
        );
        doc.objects.insert(
            catalog_id,
            Object::Dictionary(Dictionary::from_iter([
                ("Type", Object::Name(b"Catalog".to_vec())),
                ("Pages", Object::Reference(tree_id)),
            ])),
        );
        doc.trailer.set("Root", Object::Reference(catalog_id));
        doc.max_id = 900;
        let mut raw = Vec::new();
        doc.save_to(&mut raw).unwrap();
        PdfOverlay::new(OverlayOptions::default())
            .apply_overlays(
                &raw,
                PageIndex::new(0),
                &[TranslationOverlay::from_typed(
                    ValidRect::try_new(20.0, 20.0, 250.0, 60.0).unwrap(),
                    label.to_string(),
                    14.0,
                    TextAlignment::Left,
                    LineStructure::Visual,
                )],
            )
            .unwrap()
    };

    let p1 = make_gapped("Page Alpha");
    let p2 = make_gapped("Page Beta");
    let combined = combine_pdfs(&[p1.clone(), p2]).unwrap();
    let doc = PdfDocument::from_bytes(combined).unwrap();
    assert_eq!(doc.page_count(), 2);
    assert_eq!(
        TextExtractor::new(&doc)
            .extract_page_blocks(PageIndex::new(0))
            .unwrap()[0]
            .text,
        "Page Alpha"
    );
    assert_eq!(
        TextExtractor::new(&doc)
            .extract_page_blocks(PageIndex::new(1))
            .unwrap()[0]
            .text,
        "Page Beta"
    );

    // Empty combine errors; single-page combine returns page; extract_single_page_pdf works.
    assert!(combine_pdfs(&[]).is_err());
    assert_eq!(combine_pdfs(std::slice::from_ref(&p1)).unwrap(), p1);
    let extracted_p1 = extract_single_page_pdf(doc.bytes(), PageIndex::new(1)).unwrap();
    let single = PdfDocument::from_bytes(extracted_p1).unwrap();
    assert_eq!(single.page_count(), 1);
    assert_eq!(
        TextExtractor::new(&single)
            .extract_page_blocks(PageIndex::new(0))
            .unwrap()[0]
            .text,
        "Page Beta"
    );
}

#[test]
fn font_pack_validation_enforces_containers_os2_limits_and_no_path_disclosure() {
    let thai_fixture =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/fonts/NotoSansThai-Regular.ttf");
    let valid_thai = std::fs::read(&thai_fixture).unwrap();

    // Helper: patch OS/2 fsType field in a TrueType binary.
    let with_fs_type = |base: &[u8], value: u16| -> Vec<u8> {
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
    };

    let try_load_thai = |bytes: &[u8]| {
        let mut file = tempfile::NamedTempFile::new().unwrap();
        file.write_all(bytes).unwrap();
        let path_str = file.path().display().to_string();
        let cfg = AppConfig {
            font_packs: vec![FontPackConfig {
                kind: FontPackKind::NotoSansThai,
                path: file.path().to_path_buf(),
            }],
            ..AppConfig::default()
        };
        (FontRegistry::from_config(&cfg), path_str)
    };

    // Container rejections: TTC, CFF OTF, WOFF2
    for (sig, expected) in [
        (*b"ttcf", "collections"),
        (*b"OTTO", "CFF/PostScript"),
        (*b"wOF2", "compressed web fonts"),
    ] {
        let mut bytes = valid_thai.clone();
        bytes[..4].copy_from_slice(&sig);
        let (res, path_str) = try_load_thai(&bytes);
        let err = res.err().expect("invalid container must fail");
        assert!(err.to_string().contains(expected), "{err}");
        assert!(
            !err.to_string().contains(&path_str),
            "path disclosed in error: {err}"
        );
    }

    // OS/2 fsType enforcement: restricted (0x0002) and bitmap-only (0x0200) rejected; no-subsetting (0x0100) allowed.
    let (res, _) = try_load_thai(&with_fs_type(&valid_thai, 0x0002));
    assert!(
        res.err()
            .unwrap()
            .to_string()
            .contains("restricted-license")
    );
    let (res, _) = try_load_thai(&with_fs_type(&valid_thai, 0x0200));
    assert!(
        res.err()
            .unwrap()
            .to_string()
            .contains("bitmap embedding only")
    );
    let (res, _) = try_load_thai(&with_fs_type(&valid_thai, 0x0100));
    assert!(res.is_ok());

    // Excessive pack count rejected (>8).
    let excessive = AppConfig {
        font_packs: vec![
            FontPackConfig {
                kind: FontPackKind::NotoSansThai,
                path: PathBuf::from("unused"),
            };
            9
        ],
        ..AppConfig::default()
    };
    assert!(
        FontRegistry::from_config(&excessive)
            .err()
            .unwrap()
            .to_string()
            .contains("at most 8")
    );

    // Oversized sparse file (>32 MiB) rejected before reading.
    let oversized = tempfile::NamedTempFile::new().unwrap();
    oversized.as_file().set_len(32 * 1024 * 1024 + 1).unwrap();
    let oversized_cfg = AppConfig {
        font_packs: vec![FontPackConfig {
            kind: FontPackKind::NotoCjkSc,
            path: oversized.path().to_path_buf(),
        }],
        ..AppConfig::default()
    };
    assert!(
        FontRegistry::from_config(&oversized_cfg)
            .err()
            .unwrap()
            .to_string()
            .contains("per-file limit")
    );
}

#[test]
fn config_clamping_loading_language_catalog_rgb_and_page_index_boundaries() {
    // 1. PageIndex boundaries including i32::MAX overflow guard.
    let idx = PageIndex::new(5);
    assert_eq!(idx.as_i32(), 5);
    assert_eq!(idx.as_usize(), 5);
    assert_eq!(idx.as_lopdf_page_number(), 6);
    assert_eq!(i32::from(idx), 5);
    assert_eq!(format!("{idx}"), "5");
    assert_eq!(PageIndex::try_from_page_num(5, 10).unwrap().as_i32(), 5);
    assert!(PageIndex::try_from_page_num(10, 5).is_err());
    assert!(PageIndex::try_from(i32::MAX as usize).is_err());
    assert!(PageIndex::try_from(usize::MAX).is_err());
    assert_eq!(
        PageIndex::try_from((i32::MAX - 1) as usize)
            .unwrap()
            .as_lopdf_page_number(),
        i32::MAX as u32
    );

    // 2. NormalizedRgb clamping, NaN sanitization, and quantized Eq.
    let nan_color = NormalizedRgb::clamped(f32::NAN, -5.0, 9.0);
    assert_eq!(nan_color, NormalizedRgb::from_rgb_bytes(0, 0, 255));
    assert_eq!(NormalizedRgb::BLUE.preset_name(), Some("blue"));
    assert_eq!(
        NormalizedRgb::from_rgb_bytes(0, 0, 204),
        NormalizedRgb::BLUE
    );
    assert!(NormalizedRgb::try_new(1.5, 0.0, 0.0).is_err());
    assert!(NormalizedRgb::try_new(f32::NAN, 0.0, 0.0).is_err());

    // 3. Language catalog consistency and optional targets hidden without packs.
    let source_codes: BTreeSet<&str> = source_languages().into_iter().map(|l| l.code).collect();
    for target in target_languages() {
        assert!(source_codes.contains(target.code));
        let mut cfg = AppConfig {
            source_lang: Lang::new("ar"),
            target_lang: Lang::new(target.code),
            ..AppConfig::default()
        };
        cfg.cache.memory_enabled = false;
        cfg.cache.disk_enabled = false;
        assert!(PdfTranslator::new(cfg).is_ok());
    }
    let default_targets = FontRegistry::from_config(&AppConfig::default())
        .unwrap()
        .available_target_languages();
    for optional in ["zh-CN", "hi", "th"] {
        assert!(!default_targets.iter().any(|l| l.code == optional));
    }

    // 4. Config load clamping, broken file propagation, and relative/absolute font path resolution.
    let dir = tempfile::tempdir().unwrap();
    let cfg_path = dir.path().join("config.toml");
    std::fs::write(
        &cfg_path,
        r#"
[translator]
api_base = "http://localhost:11434/v1"
model = "test"
retry_count = 99
retry_delay_ms = 999_999_999

[cache]
memory_max_mb = 99_999_999

[[font_packs]]
kind = "noto_cjk_sc"
path = "fonts/NotoSansSC-Regular.ttf"

[[font_packs]]
kind = "noto_sans_devanagari"
path = "/abs/NotoSansDevanagari-Regular.ttf"
"#,
    )
    .unwrap();
    let loaded = AppConfig::from_file(&cfg_path).unwrap();
    assert_eq!(loaded.translator.retry_count, 10);
    assert_eq!(loaded.translator.retry_delay_ms, 60_000);
    assert_eq!(loaded.cache.memory_max_mb, 65_536);
    assert_eq!(
        loaded.font_packs[0].path,
        dir.path().join("fonts/NotoSansSC-Regular.ttf")
    );
    assert_eq!(
        loaded.font_packs[1].path,
        PathBuf::from("/abs/NotoSansDevanagari-Regular.ttf")
    );

    // Negative retry & zero memory_max_mb clamp upward/to zero.
    std::fs::write(
        &cfg_path,
        "[translator]\napi_base = \"http://localhost:8080/v1\"\nmodel = \"m\"\nretry_count = -3\nretry_delay_ms = -1\n[cache]\nmemory_max_mb = 0\n",
    )
    .unwrap();
    let low = AppConfig::from_file(&cfg_path).unwrap();
    assert_eq!(low.translator.retry_count, 0);
    assert_eq!(low.translator.retry_delay_ms, 0);
    assert_eq!(low.cache.memory_max_mb, 16);

    // Direct struct mutation is also clamped by normalize().
    let mut mutated = AppConfig::default();
    mutated.translator.retry_count = 500;
    mutated.translator.retry_delay_ms = 500_000;
    mutated.cache.memory_max_mb = 0;
    mutated.text_color = TextColor {
        r: f32::NAN,
        g: -1.0,
        b: 2.0,
    };
    mutated.normalize();
    assert_eq!(mutated.translator.retry_count, 10);
    assert_eq!(mutated.translator.retry_delay_ms, 60_000);
    assert_eq!(mutated.cache.memory_max_mb, 16);
    assert_eq!(mutated.text_color, TextColor::new(0.0, 0.0, 1.0));

    // Broken existing config propagates Err; missing config falls back to defaults.
    let sub = dir.path().join("pdf-translator");
    std::fs::create_dir_all(&sub).unwrap();
    std::fs::write(sub.join("config.toml"), "[translator\nretry_count = 3").unwrap();
    assert!(AppConfig::load_with_config_dir(Some(dir.path().to_path_buf())).is_err());
    std::fs::remove_file(sub.join("config.toml")).unwrap();
    let fallback = AppConfig::load_with_config_dir(Some(dir.path().to_path_buf())).unwrap();
    assert_eq!(fallback.source_lang.as_str(), "fr");
    assert_eq!(fallback.target_lang.as_str(), "en");

    // Verify PageRenderer validates dimensions and renders cleanly on a single-page PDF.
    let sample = PdfDocument::from_bytes(include_bytes!("fixtures/test.pdf").to_vec()).unwrap();
    let rgb = PageRenderer::with_scale(&sample, 1.0)
        .render_page_rgb(PageIndex::new(0))
        .unwrap();
    assert!(rgb.width() > 0 && rgb.height() > 0);
}

fn sfnt_checksum_u32(bytes: &[u8]) -> u32 {
    let mut sum = 0_u32;
    let mut chunks = bytes.chunks_exact(4);
    for chunk in &mut chunks {
        sum = sum.wrapping_add(u32::from_be_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]));
    }
    if !chunks.remainder().is_empty() {
        let mut tail = [0_u8; 4];
        tail[..chunks.remainder().len()].copy_from_slice(chunks.remainder());
        sum = sum.wrapping_add(u32::from_be_bytes(tail));
    }
    sum
}

fn patch_os2_fs_type_in_ttf(base: &[u8], value: u16) -> Vec<u8> {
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

fn verify_subset_invariants(label: &str, raw_font: &[u8], used_gids: &BTreeSet<u16>) -> usize {
    let orig_face = FontRef::new(raw_font).unwrap();
    let orig_num_glyphs = orig_face.maxp().unwrap().num_glyphs();
    let orig_hmtx = orig_face.hmtx().unwrap();
    let orig_loca = orig_face.loca(None).unwrap();
    let orig_glyf = orig_face.glyf().unwrap();

    let SubsetOutcome::Subsetted(subset) = subset_truetype_font(raw_font, used_gids)
        .unwrap_or_else(|e| panic!("{label}: subsetting failed: {e}"))
    else {
        panic!("{label}: expected Subsetted outcome for fsType=0 font");
    };

    let new_num = subset.new_num_glyphs();
    assert_eq!(subset.orig_num_glyphs(), orig_num_glyphs);
    assert_eq!(subset.new_to_old().len(), usize::from(new_num));
    assert_eq!(subset.old_to_new().len(), usize::from(new_num));

    // 1. .notdef preserved at GID 0.
    assert_eq!(subset.remap_gid(0), Some(0));
    assert_eq!(subset.new_to_old()[0], 0);

    // 2. All requested GIDs retained.
    for &gid in used_gids {
        assert!(
            subset.remap_gid(gid).is_some(),
            "{label}: requested gid {gid} missing from subset"
        );
    }

    // 3. Strictly monotonic bijection.
    for (new_idx, &old_gid) in subset.new_to_old().iter().enumerate() {
        let expected_new = u16::try_from(new_idx).unwrap();
        assert_eq!(subset.remap_gid(old_gid), Some(expected_new));
        if new_idx > 0 {
            assert!(
                subset.new_to_old()[new_idx - 1] < old_gid,
                "{label}: new_to_old not strictly increasing"
            );
        }
    }

    // 4. Whole-font SFNT checksum & skrifa::FontRef self-validity.
    assert_eq!(
        subset.bytes().len() % 4,
        0,
        "{label}: SFNT not 4-byte aligned"
    );
    assert_eq!(
        sfnt_checksum_u32(subset.bytes()),
        0xB1B0_AFBA,
        "{label}: head checkSumAdjustment invalid"
    );
    let sub_face = FontRef::new(subset.bytes()).unwrap();
    assert_eq!(sub_face.maxp().unwrap().num_glyphs(), new_num);
    assert_eq!(sub_face.hhea().unwrap().number_of_h_metrics(), new_num);
    assert_eq!(sub_face.head().unwrap().index_to_loc_format(), 1);

    // 5. Horizontal metrics and composite glyph component remapping preserved exactly.
    let sub_hmtx = sub_face.hmtx().unwrap();
    let sub_loca = sub_face.loca(None).unwrap();
    let sub_glyf = sub_face.glyf().unwrap();
    for (new_idx, &old_gid) in subset.new_to_old().iter().enumerate() {
        let old_id = skrifa::GlyphId::from(old_gid);
        let new_id = skrifa::GlyphId::from(u16::try_from(new_idx).unwrap());
        assert_eq!(
            orig_hmtx.advance(old_id),
            sub_hmtx.advance(new_id),
            "{label}: hmtx advance mismatch for old_gid={old_gid}"
        );
        assert_eq!(
            orig_hmtx.side_bearing(old_id),
            sub_hmtx.side_bearing(new_id),
            "{label}: hmtx lsb mismatch for old_gid={old_gid}"
        );
        if let Some(Glyph::Composite(orig_comp)) = orig_loca.get_glyf(old_id, &orig_glyf).unwrap() {
            let Some(Glyph::Composite(sub_comp)) = sub_loca.get_glyf(new_id, &sub_glyf).unwrap()
            else {
                panic!("{label}: composite old_gid={old_gid} not composite in subset");
            };
            let expected_components: Vec<u16> = orig_comp
                .components()
                .map(|c| {
                    let comp_old = u16::try_from(c.glyph.to_u32()).unwrap();
                    subset
                        .remap_gid(comp_old)
                        .expect("composite component must be in transitive closure")
                })
                .collect();
            let actual_components: Vec<u16> = sub_comp
                .components()
                .map(|c| u16::try_from(c.glyph.to_u32()).unwrap())
                .collect();
            assert_eq!(
                actual_components, expected_components,
                "{label}: composite components diverged for old_gid={old_gid}"
            );
        }
    }

    // 6. Remapped cmap agrees with original cmap for every retained non-zero glyph.
    let sub_charmap = sub_face.charmap();
    for (cp, orig_gid) in orig_face.charmap().mappings() {
        if let Ok(old_u16) = u16::try_from(orig_gid.to_u32())
            && old_u16 != 0
            && let Some(expected_new) = subset.remap_gid(old_u16)
            && let Some(ch) = char::from_u32(cp)
        {
            assert_eq!(
                sub_charmap.map(ch).map(skrifa::GlyphId::to_u32),
                Some(u32::from(expected_new)),
                "{label}: subset cmap mismatch for U+{cp:04X}"
            );
        }
    }

    subset.bytes().len()
}

#[test]
fn seeded_truetype_subsetter_invariants_and_edge_cases() {
    let manifest_dir = Path::new(env!("CARGO_MANIFEST_DIR"));
    let font_paths = [
        (
            "NotoSerif",
            manifest_dir.join("assets/NotoSerif-Regular.ttf"),
        ),
        (
            "NotoNaskhArabic",
            manifest_dir.join("assets/NotoNaskhArabic-Regular.ttf"),
        ),
        (
            "NotoSansHebrew",
            manifest_dir.join("assets/NotoSansHebrew-Regular.ttf"),
        ),
        (
            "NotoSansSymbols2",
            manifest_dir.join("assets/NotoSansSymbols2-Regular.ttf"),
        ),
        (
            "NotoSansDevanagari",
            manifest_dir.join("tests/fixtures/fonts/NotoSansDevanagari-Regular.ttf"),
        ),
        (
            "NotoSansThai",
            manifest_dir.join("tests/fixtures/fonts/NotoSansThai-Regular.ttf"),
        ),
        (
            "NotoSansSC",
            manifest_dir.join("tests/fixtures/fonts/NotoSansSC-Regular.ttf"),
        ),
    ];

    let mut rng = SplitMix64::new(0x50B5_E77E_2026_0042);

    for (label, path) in &font_paths {
        let raw = std::fs::read(path).unwrap();
        let face = FontRef::new(&raw).unwrap();
        let num_glyphs = face.maxp().unwrap().num_glyphs();
        let loca = face.loca(None).unwrap();
        let glyf = face.glyf().unwrap();

        // Empty set & .notdef-only set preserve GID 0 cleanly.
        verify_subset_invariants(&format!("{label}/empty"), &raw, &BTreeSet::new());
        verify_subset_invariants(&format!("{label}/notdef"), &raw, &BTreeSet::from([0_u16]));

        // Explicit composite glyph stress test (if the font has composite glyphs).
        let composite_gids: Vec<u16> = (1..num_glyphs)
            .filter(|&gid| {
                matches!(
                    loca.get_glyf(skrifa::GlyphId::from(gid), &glyf),
                    Ok(Some(Glyph::Composite(_)))
                )
            })
            .collect();
        if !composite_gids.is_empty() {
            let mut comp_set = BTreeSet::new();
            for _ in 0..composite_gids.len().min(20) {
                comp_set.insert(*rng.choose(&composite_gids));
            }
            verify_subset_invariants(&format!("{label}/composites"), &raw, &comp_set);
        }

        // Seeded random glyph subsets.
        for trial in 0..6 {
            let target_count = rng.range_usize(1, usize::from(num_glyphs).clamp(2, 64));
            let mut used = BTreeSet::new();
            for _ in 0..target_count {
                let gid = u16::try_from(rng.range_usize(0, usize::from(num_glyphs))).unwrap();
                used.insert(gid);
            }
            let subset_len =
                verify_subset_invariants(&format!("{label}/trial-{trial}"), &raw, &used);
            if *label == "NotoSansSC" {
                assert!(
                    subset_len < 150_000,
                    "50-glyph NotoSansSC subset unexpectedly large: {subset_len} bytes"
                );
            }
        }

        // Astral-plane (format 12 cmap) check on Symbols2.
        if *label == "NotoSansSymbols2" {
            let mut astral = BTreeSet::new();
            for (cp, gid) in face.charmap().mappings() {
                if cp > 0xFFFF
                    && let Ok(g) = u16::try_from(gid.to_u32())
                    && g != 0
                {
                    astral.insert(g);
                    if astral.len() >= 12 {
                        break;
                    }
                }
            }
            assert!(!astral.is_empty());
            verify_subset_invariants("NotoSansSymbols2/astral", &raw, &astral);
        }

        // Out-of-range GID rejected cleanly.
        assert!(subset_truetype_font(&raw, &BTreeSet::from([num_glyphs])).is_err());
    }

    // Deterministic SubsetTag & prefix stripping invariants.
    let gids_a = BTreeSet::from([1_u16, 42, 100]);
    let gids_b = BTreeSet::from([1_u16, 42, 101]);
    let tag_a1 = SubsetTag::derive("Noto Serif", &gids_a);
    let tag_a2 = SubsetTag::derive("Noto Serif", &gids_a);
    let tag_b = SubsetTag::derive("Noto Serif", &gids_b);
    let tag_family = SubsetTag::derive("Noto Sans SC", &gids_a);
    assert_eq!(tag_a1, tag_a2);
    assert_ne!(tag_a1, tag_b);
    assert_ne!(tag_a1, tag_family);
    assert!(tag_a1.as_bytes().iter().all(u8::is_ascii_uppercase));
    let prefixed = tag_a1.prefixed_font_name("NotoSerif-Regular");
    assert_eq!(
        strip_subset_prefix(prefixed.as_bytes()),
        b"NotoSerif-Regular"
    );
    assert_eq!(
        strip_subset_prefix(b"NotoSerif-Regular"),
        b"NotoSerif-Regular"
    );
    assert_eq!(
        strip_subset_prefix(b"abcdef+NotoSerif"),
        b"abcdef+NotoSerif"
    );
    assert_eq!(strip_subset_prefix(b"ABCDE+NotoSerif"), b"ABCDE+NotoSerif");
    assert_eq!(strip_subset_prefix(b"ABCDEF+"), b"ABCDEF+");

    // OS/2 fsType & 0x0100 (no-subsetting) must return FullEmbeddingRequired.
    let hebrew_raw = std::fs::read(manifest_dir.join("assets/NotoSansHebrew-Regular.ttf")).unwrap();
    let no_subset_hebrew = patch_os2_fs_type_in_ttf(&hebrew_raw, 0x0100);
    assert!(matches!(
        subset_truetype_font(&no_subset_hebrew, &BTreeSet::from([1_u16])).unwrap(),
        SubsetOutcome::FullEmbeddingRequired
    ));

    // Malformed / truncated / garbage inputs never panic.
    for garbage in [
        Vec::new(),
        vec![0_u8; 8],
        b"not a valid font at all".to_vec(),
        hebrew_raw[..64].to_vec(),
    ] {
        assert!(subset_truetype_font(&garbage, &BTreeSet::from([1_u16])).is_err());
    }

    // Synthetic cyclic composite glyph must fail cleanly (no infinite recursion).
    let hebrew_face = FontRef::new(&hebrew_raw).unwrap();
    let hebrew_loca = hebrew_face.loca(None).unwrap();
    let hebrew_glyf = hebrew_face.glyf().unwrap();
    let hebrew_num = hebrew_face.maxp().unwrap().num_glyphs();
    let first_composite = (1..hebrew_num)
        .find(|&gid| {
            matches!(
                hebrew_loca.get_glyf(skrifa::GlyphId::from(gid), &hebrew_glyf),
                Ok(Some(Glyph::Composite(_)))
            )
        })
        .expect("Hebrew font contains composite glyphs");
    let mut cyclic = hebrew_raw.clone();
    let table_count = usize::from(u16::from_be_bytes([cyclic[4], cyclic[5]]));
    let find_table_off = |tag: &[u8; 4]| -> usize {
        let rec = (0..table_count)
            .map(|i| 12 + i * 16)
            .find(|&off| &cyclic[off..off + 4] == tag)
            .unwrap();
        usize::try_from(u32::from_be_bytes([
            cyclic[rec + 8],
            cyclic[rec + 9],
            cyclic[rec + 10],
            cyclic[rec + 11],
        ]))
        .unwrap()
    };
    let loca_off = find_table_off(b"loca");
    let glyf_off = find_table_off(b"glyf");
    // NotoSansHebrew uses short loca (format 0).
    let glyph_rel = usize::from(u16::from_be_bytes([
        cyclic[loca_off + usize::from(first_composite) * 2],
        cyclic[loca_off + usize::from(first_composite) * 2 + 1],
    ])) * 2;
    let comp_gid_pos = glyf_off + glyph_rel + 12;
    cyclic[comp_gid_pos..comp_gid_pos + 2].copy_from_slice(&first_composite.to_be_bytes());
    let cycle_err = subset_truetype_font(&cyclic, &BTreeSet::from([first_composite]))
        .expect_err("self-referential composite glyph must be rejected");
    assert!(
        cycle_err.to_string().contains("cyclic composite"),
        "unexpected cycle error: {cycle_err}"
    );

    // Conflicting composite transform flags (WE_HAVE_A_SCALE | WE_HAVE_AN_X_AND_Y_SCALE).
    let mut bad_flags = hebrew_raw;
    let flags_pos = glyf_off + glyph_rel + 10;
    bad_flags[flags_pos..flags_pos + 2].copy_from_slice(&(0x0008_u16 | 0x0040_u16).to_be_bytes());
    let flags_err = subset_truetype_font(&bad_flags, &BTreeSet::from([first_composite]))
        .expect_err("conflicting composite transform flags must be rejected");
    assert!(
        flags_err
            .to_string()
            .contains("conflicting transform flags"),
        "unexpected flags error: {flags_err}"
    );
}
