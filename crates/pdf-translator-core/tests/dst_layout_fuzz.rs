#![allow(
    clippy::cast_precision_loss,
    clippy::expect_used,
    clippy::panic,
    clippy::too_many_lines,
    clippy::unwrap_used
)]

use std::collections::HashMap;
use std::fmt::Write as _;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use hayro_syntax::{
    Pdf as HayroPdf,
    content::UntypedIter,
    object::{
        Array as HayroArray, MaybeRef, ObjRef, Object as HayroObject, ObjectIdentifier,
        Stream as HayroStream,
    },
    xref::XRef,
};
use pdf_translator_core::{
    AppConfig, BoundingBox, FontPackConfig, FontPackKind, FontRegistry, LineStructure,
    OverlayOptions, PageBackground, PageGeometry, PageIndex, PageRotation, PdfDocument, PdfOverlay,
    PlacedLine, SourceLineStructure, TextAlignment, TextColor, TextExtractor, TranslationOverlay,
    ValidRect,
    pdf::writer::{PdfDict, PdfDoc, PdfStream, PdfVal},
};

const DEFAULT_LAYOUT_DST_SEED: u64 = 0x5EED_CAFE_2026_0001;

fn dst_seed(default: u64) -> u64 {
    std::env::var("DST_SEED").ok().map_or(default, |raw| {
        let cleaned: String = raw.trim().chars().filter(|&c| c != '_').collect();
        let parsed = cleaned
            .strip_prefix("0x")
            .or_else(|| cleaned.strip_prefix("0X"))
            .map_or_else(
                || cleaned.parse::<u64>(),
                |hex| u64::from_str_radix(hex, 16),
            );
        parsed.unwrap_or_else(|err| panic!("invalid DST_SEED '{raw}': {err}"))
    })
}

fn dst_trials(default: usize) -> usize {
    std::env::var("DST_TRIALS").ok().map_or(default, |raw| {
        let cleaned: String = raw.trim().chars().filter(|&c| c != '_').collect();
        let parsed = cleaned
            .parse::<usize>()
            .unwrap_or_else(|err| panic!("invalid DST_TRIALS '{raw}': {err}"));
        assert!(parsed > 0, "DST_TRIALS must be >= 1, got '{raw}'");
        parsed
    })
}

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

fn synthetic_pdf_with_content(
    media_box: [f32; 4],
    crop_box: Option<[f32; 4]>,
    rotation: PageRotation,
    content_bytes: Vec<u8>,
) -> Vec<u8> {
    let mut doc = PdfDoc::new();
    let tree_id = doc.alloc_id().unwrap();
    let content_id = doc
        .add_object(PdfStream::new(PdfDict::new(), content_bytes))
        .unwrap();
    let mut page_dict = PdfDict::from_iter([
        ("Type", PdfVal::name(b"Page")),
        ("Parent", PdfVal::Ref(tree_id)),
        ("Contents", PdfVal::Ref(content_id)),
        ("Resources", PdfVal::Dict(PdfDict::new())),
        (
            "MediaBox",
            PdfVal::Array(media_box.into_iter().map(PdfVal::from).collect()),
        ),
        ("Rotate", PdfVal::Int(rotation.as_degrees())),
    ]);
    if let Some(crop) = crop_box {
        page_dict.set(
            b"CropBox",
            PdfVal::Array(crop.into_iter().map(PdfVal::from).collect()),
        );
    }
    let page_id = doc.add_object(page_dict).unwrap();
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
        .unwrap();
    doc.set_root(catalog_id);
    doc.to_bytes().unwrap()
}

fn import_hayro_ref(
    xref: &XRef,
    obj_ref: ObjRef,
    doc: &mut PdfDoc,
    seen: &mut HashMap<ObjectIdentifier, u32>,
) -> u32 {
    let id = ObjectIdentifier::from(obj_ref);
    if let Some(&mapped) = seen.get(&id) {
        return mapped;
    }
    let dst_id = doc.alloc_id().unwrap();
    seen.insert(id, dst_id);
    let converted = xref.get::<HayroObject<'_>>(id).map_or(PdfVal::Null, |obj| {
        convert_hayro_val(xref, MaybeRef::NotRef(obj), doc, seen)
    });
    doc.insert_object(dst_id, converted);
    dst_id
}

fn convert_hayro_val(
    xref: &XRef,
    item: MaybeRef<HayroObject<'_>>,
    doc: &mut PdfDoc,
    seen: &mut HashMap<ObjectIdentifier, u32>,
) -> PdfVal {
    match item {
        MaybeRef::Ref(obj_ref) => PdfVal::Ref(import_hayro_ref(xref, obj_ref, doc, seen)),
        MaybeRef::NotRef(obj) => match obj {
            HayroObject::Null(_) => PdfVal::Null,
            HayroObject::Boolean(b) => PdfVal::Bool(b),
            HayroObject::Number(n) => {
                let s = format!("{n}");
                if s.contains(['.', 'e', 'E']) {
                    PdfVal::Real(n.as_f64())
                } else {
                    PdfVal::Int(n.as_i64())
                }
            }
            HayroObject::Name(n) => PdfVal::Name(n.as_ref().to_vec()),
            HayroObject::String(s) => PdfVal::Str(s.as_bytes().to_vec()),
            HayroObject::Array(arr) => PdfVal::Array(
                arr.raw_iter()
                    .map(|el| convert_hayro_val(xref, el, doc, seen))
                    .collect(),
            ),
            HayroObject::Dict(dict) => {
                let mut out = PdfDict::new();
                for (k, v) in dict.entries() {
                    out.set(k.as_ref().to_vec(), convert_hayro_val(xref, v, doc, seen));
                }
                PdfVal::Dict(out)
            }
            HayroObject::Stream(stream) => {
                let mut out = PdfDict::new();
                for (k, v) in stream.dict().entries() {
                    if k.as_ref() != b"Length" {
                        out.set(k.as_ref().to_vec(), convert_hayro_val(xref, v, doc, seen));
                    }
                }
                PdfVal::Stream(PdfStream::raw(out, stream.raw_data().into_owned()))
            }
        },
    }
}

fn blank_pdf_with_geometry(
    media_box: [f32; 4],
    crop_box: Option<[f32; 4]>,
    rotation: PageRotation,
) -> Vec<u8> {
    synthetic_pdf_with_content(media_box, crop_box, rotation, Vec::new())
}

fn block_text_extents((cover, lines): &(ValidRect, Vec<PlacedLine>)) -> (f32, f32, f32, f32) {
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

fn verify_actual_text_roundtrip(
    context: &str,
    pdf_bytes: &[u8],
    planned_blocks: &[(ValidRect, Vec<PlacedLine>)],
) {
    let reopened = PdfDocument::from_bytes(pdf_bytes.to_vec())
        .unwrap_or_else(|e| panic!("{context}: output PDF failed to reopen: {e}"));
    let extracted = TextExtractor::new(&reopened)
        .extract_page_blocks(PageIndex::new(0))
        .unwrap_or_else(|e| panic!("{context}: TextExtractor failed: {e}"));

    let mut expected_lines: Vec<String> = Vec::new();
    for (_, lines) in planned_blocks {
        for placed in lines {
            if !placed.line.logical_text.trim().is_empty() {
                expected_lines.push(placed.line.logical_text.clone());
            }
        }
    }
    let mut actual_lines: Vec<String> = extracted.into_iter().map(|block| block.text).collect();
    expected_lines.sort_unstable();
    actual_lines.sort_unstable();

    assert_eq!(
        actual_lines, expected_lines,
        "{context}: ActualText roundtrip via TextExtractor diverged"
    );
}

#[test]
fn dst_seeded_layout_visual_and_semantic_fuzzing() {
    let base_seed = dst_seed(DEFAULT_LAYOUT_DST_SEED);
    let trials = dst_trials(24);

    let visual_texts = [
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
    let verse_lines = [
        "First verse line",
        "A slightly longer poetic line with cadence",
        "Short refrain",
        "Closing couplet for stanza alignment",
        "بَيْتٌ شِعْرِيٌّ أَوَّلُ",
        "שָׁלוֹם בַּשִּׁירָה",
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

    let mut rng = SplitMix64::new(base_seed ^ 0xA11A_0001);
    let mut succeeded_cases = 0_usize;
    let mut semantic_group_cases = 0_usize;

    for trial in 0..trials {
        let rot = *rng.choose(&rotations);
        let origin_x = rng.range_f32(-60.0, 40.0);
        let origin_y = rng.range_f32(-60.0, 40.0);
        let page_w = rng.range_f32(340.0, 620.0);
        let page_h = rng.range_f32(420.0, 820.0);
        let visible =
            ValidRect::try_new(origin_x, origin_y, origin_x + page_w, origin_y + page_h).unwrap();
        let geometry = PageGeometry::new(visible, rot);
        let local = geometry.local_box();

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
                "DST_SEED={base_seed:#018x} trial={trial}: rotation {rot:?} matrix roundtrip mismatch: ({lx},{ly}) -> ({rx},{ry})"
            );
        }

        let mode = trial % 3;
        let is_pure_visual = mode == 0;
        let mut overlays = Vec::new();

        if mode == 1 || mode == 2 {
            // Generate >= 3 aligned semantic blocks with varied widths so `source_expansions`
            // and `harmonize_anchored_groups` execute on real multi-block stanzas.
            let group_align = *rng.choose(&alignments);
            let group_members = rng.range_usize(3, 6);
            let group_center = local.width() * 0.5;
            let mut cursor_y = rng.range_f32(24.0, 60.0);
            let line_h = rng.range_f32(13.0, 17.0);
            let widths = [110.0_f32, 230.0, 145.0, 210.0, 95.0];

            for member_idx in 0..group_members {
                let lines_in_block = rng.range_usize(1, 3);
                let block_w = widths[member_idx % widths.len()].min(local.width() - 40.0);
                let x0 = (group_center - block_w * 0.5).clamp(16.0, local.width() - block_w - 16.0);
                let mut line_rects = Vec::with_capacity(lines_in_block);
                let mut text_parts = Vec::with_capacity(lines_in_block);
                let mut block_rect: Option<ValidRect> = None;

                for line_idx in 0..lines_in_block {
                    let y0 = cursor_y;
                    let y1 = (y0 + line_h).min(local.height() - 20.0);
                    if y1 - y0 < 10.0 {
                        break;
                    }
                    let line_w =
                        (block_w * 0.25_f32.mul_add((line_idx % 2) as f32, 0.75)).max(60.0);
                    let lx0 = match group_align {
                        TextAlignment::Left => x0,
                        TextAlignment::Center => (block_w - line_w).mul_add(0.5, x0),
                        TextAlignment::Right => x0 + (block_w - line_w),
                    };
                    let rect = ValidRect::try_new(lx0, y0, lx0 + line_w, y1).unwrap();
                    line_rects.push(rect);
                    block_rect = Some(block_rect.map_or(rect, |acc| acc.try_union(rect).unwrap()));
                    text_parts.push(*rng.choose(&verse_lines));
                    cursor_y = y1 + rng.range_f32(2.0, 5.0);
                }

                if let Some(bbox) = block_rect {
                    // Occasionally mismatch translated line count on the last member to exercise
                    // semantic-to-reflow fallback inside the same page.
                    let translated = if mode == 2 && member_idx + 1 == group_members {
                        format!("{}\nExtra reflow line", text_parts.join("\n"))
                    } else {
                        text_parts.join("\n")
                    };
                    let font_size = rng.range_f32(10.0, 16.0);
                    overlays.push(TranslationOverlay::from_typed(
                        bbox,
                        translated,
                        font_size,
                        group_align,
                        LineStructure::Semantic(line_rects),
                    ));
                }
                cursor_y += rng.range_f32(3.0, 8.0);
            }
        }

        if mode == 0 || mode == 2 {
            let visual_count = rng.range_usize(2, 10);
            for _ in 0..visual_count {
                let w = rng.range_f32(50.0, (local.width() * 0.6).max(55.0));
                let h = rng.range_f32(20.0, 80.0);
                let x0 = rng.range_f32(-8.0, (local.width() - 36.0).max(0.0));
                let y0 = if mode == 2 {
                    rng.range_f32(
                        (local.height() * 0.55).min(local.height() - h),
                        (local.height() - h).max(1.0),
                    )
                } else {
                    rng.range_f32(0.0, (local.height() - h).max(1.0))
                };
                let text = (*rng.choose(&visual_texts)).to_string();
                let font_size = rng.range_f32(7.0, 20.0);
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
            if !is_pure_visual {
                semantic_group_cases += 1;
            }
            assert_eq!(blocks.len(), overlays.len());

            let mut expected_texts: Vec<&str> =
                overlays.iter().map(|o| o.translated.as_str()).collect();
            expected_texts.sort_unstable();
            let mut actual_texts: Vec<String> = Vec::with_capacity(blocks.len());

            for (cover, lines) in &blocks {
                assert!(
                    cover.x0() >= -0.001
                        && cover.y0() >= -0.001
                        && cover.x1() <= local.width() + 0.001
                        && cover.y1() <= local.height() + 0.001,
                    "DST_SEED={base_seed:#018x} trial={trial}: cover out of local page bounds"
                );

                let mut combined_logical = String::new();
                for placed in lines {
                    assert!(placed.x.is_finite() && placed.baseline_y.is_finite());
                    assert!(placed.line.width.is_finite());
                    assert!(
                        placed.baseline_y - placed.line.descent >= -0.01,
                        "DST_SEED={base_seed:#018x} trial={trial}: bottom overflow {}",
                        placed.baseline_y - placed.line.descent
                    );
                    assert!(
                        placed.baseline_y + placed.line.ascent <= local.height() + 0.01,
                        "DST_SEED={base_seed:#018x} trial={trial}: top overflow {}",
                        placed.baseline_y + placed.line.ascent
                    );
                    combined_logical.push_str(&placed.line.logical_text);
                }
                actual_texts.push(combined_logical);
            }

            let mut actual_refs: Vec<&str> = actual_texts.iter().map(String::as_str).collect();
            actual_refs.sort_unstable();
            assert_eq!(
                actual_refs, expected_texts,
                "DST_SEED={base_seed:#018x} trial={trial}: logical text was mutated or truncated"
            );

            for i in 0..blocks.len() {
                for j in (i + 1)..blocks.len() {
                    let (a_left, a_right, a_bottom, a_top) = block_text_extents(&blocks[i]);
                    let (b_left, b_right, b_bottom, b_top) = block_text_extents(&blocks[j]);
                    if a_left < b_right && b_left < a_right {
                        let min_gap = if is_pure_visual { 7.99 } else { -0.01 };
                        let separated = b_top <= a_bottom - min_gap || a_top <= b_bottom - min_gap;
                        assert!(
                            separated,
                            "DST_SEED={base_seed:#018x} trial={trial} mode={mode}: overlapping blocks ({a_bottom}..{a_top}) vs ({b_bottom}..{b_top})"
                        );
                    }
                }
            }

            if trial % 3 == 0 {
                let media = [
                    origin_x - 10.0,
                    origin_y - 10.0,
                    origin_x + page_w + 10.0,
                    origin_y + page_h + 10.0,
                ];
                let pdf = blank_pdf_with_geometry(media, Some(visible.as_array()), rot);
                let out = overlay_engine
                    .apply_overlays(&pdf, PageIndex::new(0), &overlays)
                    .unwrap_or_else(|e| {
                        panic!(
                            "DST_SEED={base_seed:#018x} trial={trial}: apply_overlays failed: {e}"
                        )
                    });
                let parsed = HayroPdf::new(Arc::new(out.clone())).unwrap();
                let content_bytes = parsed.pages()[0].page_stream().unwrap();
                let mut iter = UntypedIter::new(content_bytes);
                let mut op_count = 0_usize;
                let mut font_select_ops = 0_usize;
                let mut emitted_glyphs = 0_usize;
                while let Some(instr) = iter.next() {
                    op_count += 1;
                    let op: &[u8] = instr.operator;
                    if op == b"Tf" {
                        font_select_ops += 1;
                    } else if op == b"Tj" {
                        if let Some(HayroObject::String(s)) = instr.operands().next() {
                            emitted_glyphs += s.as_bytes().len() / 2;
                        }
                    } else if op == b"TJ"
                        && let Some(HayroObject::Array(items)) = instr.operands().next()
                    {
                        for item in items.iter::<HayroObject<'_>>() {
                            if let HayroObject::String(s) = item {
                                emitted_glyphs += s.as_bytes().len() / 2;
                            }
                        }
                    }
                }
                assert!(op_count > 0);
                assert!(font_select_ops > 0 && emitted_glyphs > 0);
                if emitted_glyphs > 10 {
                    assert!(
                        font_select_ops < emitted_glyphs,
                        "DST_SEED={base_seed:#018x} trial={trial}: Tf should coalesce across glyph runs"
                    );
                }

                verify_actual_text_roundtrip(
                    &format!("DST_SEED={base_seed:#018x} trial={trial}"),
                    &out,
                    &blocks,
                );
            }
        }
    }

    assert!(
        succeeded_cases >= (trials / 2).max(1),
        "DST_SEED={base_seed:#018x}: expected majority of {trials} trials to succeed, got {succeeded_cases}"
    );
    if trials >= 3 {
        assert!(
            semantic_group_cases >= 1,
            "DST_SEED={base_seed:#018x}: expected semantic group trials to succeed"
        );
    }
}

fn extract_first_cover_from_overlay_stream(pdf_bytes: &[u8]) -> ([f32; 3], [f32; 4]) {
    let parsed = HayroPdf::new(Arc::new(pdf_bytes.to_vec())).unwrap();
    let contents = parsed.pages()[0]
        .raw()
        .get::<HayroArray<'_>>(b"Contents")
        .unwrap();
    let overlay_stream = contents.iter::<HayroStream<'_>>().last().unwrap();
    let plain = overlay_stream.decoded().unwrap();
    let mut iter = UntypedIter::new(&plain);

    let to_f32 = |obj: &HayroObject<'_>| -> f32 {
        match obj {
            HayroObject::Number(n) => n.as_f32(),
            _ => panic!("expected numeric operand, got {obj:?}"),
        }
    };

    let mut current_rgb = [1.0_f32; 3];
    while let Some(instr) = iter.next() {
        let op: &[u8] = instr.operator;
        let operands: Vec<_> = instr.operands().collect();
        if op == b"rg" && operands.len() == 3 {
            current_rgb = [
                to_f32(operands[0]),
                to_f32(operands[1]),
                to_f32(operands[2]),
            ];
        } else if op == b"re" && operands.len() == 4 {
            return (
                current_rgb,
                [
                    to_f32(operands[0]),
                    to_f32(operands[1]),
                    to_f32(operands[2]),
                    to_f32(operands[3]),
                ],
            );
        }
    }
    panic!("no cover rectangle found in overlay stream");
}

#[test]
fn dst_seeded_background_cover_and_ink_expansion() {
    let base_seed = dst_seed(DEFAULT_LAYOUT_DST_SEED);
    let trials = dst_trials(8);
    let mut rng = SplitMix64::new(base_seed ^ 0xB6C0_0002);
    let rotations = [
        PageRotation::Deg0,
        PageRotation::Deg90,
        PageRotation::Deg180,
        PageRotation::Deg270,
    ];

    for trial in 0..trials {
        let rot = rotations[trial % rotations.len()];
        let page_w = 320.0_f32;
        let page_h = 260.0_f32;
        let origin_x = rng.range_f32(10.0, 40.0);
        let origin_y = rng.range_f32(10.0, 40.0);
        let visible =
            ValidRect::try_new(origin_x, origin_y, origin_x + page_w, origin_y + page_h).unwrap();
        let geometry = PageGeometry::new(visible, rot);
        let local = geometry.local_box();
        let [xx, xy, yx, yy, ox, oy] = geometry.content_matrix();

        let bg_r = rng.range_f32(0.75, 0.94);
        let bg_g = rng.range_f32(0.70, 0.90);
        let bg_b = rng.range_f32(0.58, 0.82);

        // Draw uniform background in visible-local space + dark protruding ink strokes
        // just outside the overlay bbox (1.5 pt above/below/left/right) + a distant neighbor rule.
        let rect_left = 60.0_f32;
        let rect_top = 60.0_f32;
        let rect_right = (local.width() - 60.0).max(160.0);
        let rect_bottom = 110.0_f32;
        let pdf_y_bottom = local.height() - rect_bottom;
        let pdf_y_top = local.height() - rect_top;

        let mut content = String::new();
        let _ = writeln!(content, "q {xx} {xy} {yx} {yy} {ox} {oy} cm");
        let _ = writeln!(content, "{bg_r} {bg_g} {bg_b} rg");
        let _ = writeln!(content, "0 0 {} {} re f", local.width(), local.height());
        // Dark ink protruding 1.5 pt past top and bottom edges of the overlay bbox.
        content.push_str("0.05 0.05 0.05 rg\n");
        let _ = writeln!(content, "{} {} 40 1.5 re f", rect_left + 20.0, pdf_y_top);
        let _ = writeln!(
            content,
            "{} {} 40 1.5 re f",
            rect_left + 20.0,
            pdf_y_bottom - 1.5
        );
        // Distant neighbor bar 14 pt below the bbox that must never be overlapped by expansion.
        let _ = writeln!(content, "{} {} 80 3 re f", rect_left, pdf_y_bottom - 17.0);
        content.push_str("Q\n");

        let media = [
            origin_x - 12.0,
            origin_y - 12.0,
            origin_x + page_w + 12.0,
            origin_y + page_h + 12.0,
        ];
        let pdf_bytes =
            synthetic_pdf_with_content(media, Some(visible.as_array()), rot, content.into_bytes());
        let doc = PdfDocument::from_bytes(pdf_bytes.clone()).unwrap();
        let bg = PageBackground::render_from_doc(&doc, PageIndex::new(0)).unwrap();

        let overlay_rect =
            ValidRect::try_new(rect_left, rect_top, rect_right, rect_bottom).unwrap();
        let sampled = bg.cover_rgb(overlay_rect);
        for (ch, (actual, expected)) in sampled.into_iter().zip([bg_r, bg_g, bg_b]).enumerate() {
            assert!(
                (actual - expected).abs() <= 0.03,
                "DST_SEED={base_seed:#018x} trial={trial} rot={rot:?}: channel {ch} bg mismatch {actual} vs {expected}"
            );
        }

        let overlay = TranslationOverlay::from_typed(
            overlay_rect,
            format!("Background sample trial {trial}"),
            14.0,
            TextAlignment::Left,
            LineStructure::Visual,
        );
        let engine = PdfOverlay::new(OverlayOptions::default());
        let planned = engine
            .plan_page_layout(std::slice::from_ref(&overlay), geometry)
            .unwrap();
        let overlaid = engine
            .apply_overlays_with_background(
                &pdf_bytes,
                PageIndex::new(0),
                std::slice::from_ref(&overlay),
                Some(&bg),
            )
            .unwrap();

        let (cover_rgb, [cx, cy, cw, ch]) = extract_first_cover_from_overlay_stream(&overlaid);
        for (idx, (actual, expected)) in cover_rgb.into_iter().zip([bg_r, bg_g, bg_b]).enumerate() {
            assert!(
                (actual - expected).abs() <= 0.03,
                "DST_SEED={base_seed:#018x} trial={trial}: emitted cover channel {idx} mismatch {actual} vs {expected}"
            );
        }
        let unexpanded_h = rect_bottom - rect_top;
        assert!(
            ch > unexpanded_h + 1.0,
            "DST_SEED={base_seed:#018x} trial={trial}: expected cover height {ch} to expand for protruding ink beyond {unexpanded_h}"
        );
        assert!(
            cy > pdf_y_bottom - 4.0
                && cx >= rect_left - 4.0
                && cw <= (rect_right - rect_left) + 8.0,
            "DST_SEED={base_seed:#018x} trial={trial}: cover expanded too far ({cx},{cy},{cw},{ch})"
        );
        verify_actual_text_roundtrip(
            &format!("DST_SEED={base_seed:#018x} bg-trial={trial}"),
            &overlaid,
            &planned,
        );

        // High-variance checkerboard illustration must fall back strictly to white cover.
        let mut checker = String::new();
        let _ = writeln!(checker, "q {xx} {xy} {yx} {yy} {ox} {oy} cm");
        for row in 0..24 {
            for col in 0..28 {
                let dark = (row + col) % 2 == 0;
                if dark {
                    checker.push_str("0.08 0.08 0.08 rg ");
                } else {
                    checker.push_str("0.94 0.94 0.94 rg ");
                }
                let _ = writeln!(checker, "{} {} 6 6 re f", col * 6, row * 6);
            }
        }
        checker.push_str("Q\n");
        let checker_pdf =
            synthetic_pdf_with_content(media, Some(visible.as_array()), rot, checker.into_bytes());
        let checker_doc = PdfDocument::from_bytes(checker_pdf).unwrap();
        let checker_bg = PageBackground::render_from_doc(&checker_doc, PageIndex::new(0)).unwrap();
        let checker_box = ValidRect::try_new(
            24.0,
            (local.height() - 120.0).max(20.0),
            120.0,
            (local.height() - 40.0).max(60.0),
        )
        .unwrap();
        let checker_rgb = checker_bg.cover_rgb(checker_box);
        assert!(
            checker_rgb.iter().all(|&c| (c - 1.0).abs() <= f32::EPSILON),
            "DST_SEED={base_seed:#018x} trial={trial}: checkerboard must fall back to white, got {checker_rgb:?}"
        );
    }
}

#[test]
fn dst_seeded_optional_script_packs_and_actual_text_roundtrip() {
    let base_seed = dst_seed(DEFAULT_LAYOUT_DST_SEED);
    let trials = dst_trials(6);
    let mut rng = SplitMix64::new(base_seed ^ 0x5C01_0003);

    let fixtures = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/fonts");
    let cfg = AppConfig {
        font_packs: vec![
            FontPackConfig {
                kind: FontPackKind::NotoCjkSc,
                path: fixtures.join("NotoSansSC-Regular.ttf"),
            },
            FontPackConfig {
                kind: FontPackKind::NotoSansDevanagari,
                path: fixtures.join("NotoSansDevanagari-Regular.ttf"),
            },
            FontPackConfig {
                kind: FontPackKind::NotoSansThai,
                path: fixtures.join("NotoSansThai-Regular.ttf"),
            },
        ],
        ..AppConfig::default()
    };
    let registry = FontRegistry::from_config(&cfg).unwrap();

    let script_samples = [
        ("zh-CN", "中文排版与子集字体测试 2026"),
        ("hi", "नमस्ते दुनिया — देवनागरी लिपि परीक्षण"),
        ("th", "สวัสดีชาวโลก การทดสอบภาษาไทย"),
        ("ar", "مرحبا بالعالم — نص عربي 2026"),
        ("he", "שָׁלוֹם עוֹלָם — טקסט עברי"),
        ("en", "Ελληνικά Русский Latin ⏱"),
    ];
    let rotations = [
        PageRotation::Deg0,
        PageRotation::Deg90,
        PageRotation::Deg180,
        PageRotation::Deg270,
    ];
    let alignments = [
        TextAlignment::Left,
        TextAlignment::Center,
        TextAlignment::Right,
    ];

    for trial in 0..trials {
        let rot = rotations[trial % rotations.len()];
        let (lang_code, _) = script_samples[trial % script_samples.len()];
        let visible = ValidRect::try_new(10.0, 15.0, 490.0, 655.0).unwrap();
        let geometry = PageGeometry::new(visible, rot);
        let local = geometry.local_box();

        let mut overlays = Vec::new();
        for (slot, (_, sample)) in script_samples.iter().enumerate() {
            let y0 = (slot as f32).mul_add(72.0, 25.0);
            let y1 = (y0 + 48.0).min(local.height() - 12.0);
            if y1 - y0 < 20.0 {
                break;
            }
            let rect = ValidRect::try_new(24.0, y0, local.width() - 24.0, y1).unwrap();
            let align = *rng.choose(&alignments);
            let structure = if slot % 2 == 0 {
                LineStructure::Semantic(vec![rect])
            } else {
                LineStructure::Visual
            };
            overlays.push(TranslationOverlay::from_typed(
                rect,
                (*sample).to_string(),
                rng.range_f32(11.0, 15.0),
                align,
                structure,
            ));
        }

        let engine = PdfOverlay::from_registry(
            OverlayOptions {
                text_color: TextColor::dark_red(),
                font_size: None,
                language: Some(lang_code.to_string()),
            },
            &registry,
        );
        let planned = engine
            .plan_page_layout(&overlays, geometry)
            .unwrap_or_else(|e| {
                panic!("DST_SEED={base_seed:#018x} script-trial={trial}: layout failed: {e}")
            });
        let pdf = blank_pdf_with_geometry([0.0, 0.0, 500.0, 670.0], Some(visible.as_array()), rot);
        let overlaid = engine
            .apply_overlays(&pdf, PageIndex::new(0), &overlays)
            .unwrap_or_else(|e| {
                panic!("DST_SEED={base_seed:#018x} script-trial={trial}: overlay failed: {e}")
            });
        verify_actual_text_roundtrip(
            &format!("DST_SEED={base_seed:#018x} script-trial={trial}"),
            &overlaid,
            &planned,
        );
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

    let nan_font = TranslationOverlay {
        bbox: BoundingBox::new(10.0, 10.0, 80.0, 40.0),
        translated: "ok".to_string(),
        font_size: f32::NAN,
        alignment: TextAlignment::Left,
        source_line_bboxes: Vec::new(),
        source_line_structure: SourceLineStructure::Visual,
    };
    assert!(engine.plan_page_layout(&[nan_font], geometry).is_err());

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
fn actual_text_parser_handles_nested_bmc_emc_and_stream_isolation() {
    let direct_pdf = synthetic_pdf_with_content(
        [0.0, 0.0, 400.0, 300.0],
        None,
        PageRotation::Deg0,
        b"q Q\n".to_vec(),
    );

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
    let parsed = HayroPdf::new(Arc::new(overlaid)).unwrap();
    let src_page = parsed.pages()[0].raw();
    let contents = src_page.get::<HayroArray<'_>>(b"Contents").unwrap();
    let streams: Vec<HayroStream<'_>> = contents.iter::<HayroStream<'_>>().collect();
    assert_eq!(streams.len(), 3);

    let plain = String::from_utf8(streams.last().unwrap().decoded().unwrap().into_owned()).unwrap();
    let nested = plain.replacen("BT\n", "/Artifact BMC\nEMC\nBT\n", 1);
    assert!(nested.contains("/Artifact BMC\nEMC\nBT\n"));

    let mut mutated = PdfDoc::new();
    let tree_id = mutated.alloc_id().unwrap();
    let mut seen = HashMap::new();
    let resources_val = src_page
        .get_raw::<HayroObject<'_>>(b"Resources")
        .map_or_else(
            || PdfVal::Dict(PdfDict::new()),
            |val| convert_hayro_val(parsed.xref(), val, &mut mutated, &mut seen),
        );
    let mut new_stream_refs = Vec::with_capacity(streams.len());
    for (idx, stream) in streams.iter().enumerate() {
        let data = if idx + 1 == streams.len() {
            nested.as_bytes().to_vec()
        } else {
            stream.decoded().unwrap().into_owned()
        };
        let sid = mutated
            .add_object(PdfStream::new(PdfDict::new(), data))
            .unwrap();
        new_stream_refs.push(PdfVal::Ref(sid));
    }
    let page_id = mutated
        .add_object(PdfDict::from_iter([
            ("Type", PdfVal::name(b"Page")),
            ("Parent", PdfVal::Ref(tree_id)),
            ("Contents", PdfVal::Array(new_stream_refs)),
            ("Resources", resources_val),
            (
                "MediaBox",
                PdfVal::Array(vec![0.into(), 0.into(), 400.into(), 300.into()]),
            ),
        ]))
        .unwrap();
    mutated.insert_object(
        tree_id,
        PdfDict::from_iter([
            ("Type", PdfVal::name(b"Pages")),
            ("Kids", PdfVal::Array(vec![PdfVal::Ref(page_id)])),
            ("Count", PdfVal::Int(1)),
        ]),
    );
    let catalog_id = mutated
        .add_object(PdfDict::from_iter([
            ("Type", PdfVal::name(b"Catalog")),
            ("Pages", PdfVal::Ref(tree_id)),
        ]))
        .unwrap();
    mutated.set_root(catalog_id);
    let mutated_bytes = mutated.to_bytes().unwrap();

    let reopened = PdfDocument::from_bytes(mutated_bytes).unwrap();
    let extracted = TextExtractor::new(&reopened)
        .extract_page_blocks(PageIndex::new(0))
        .unwrap();
    assert_eq!(extracted.len(), 1);
    assert_eq!(extracted[0].text, "Promoted stream text");
}

#[test]
fn font_pack_validation_enforces_containers_os2_limits_and_no_path_disclosure() {
    let thai_fixture =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/fonts/NotoSansThai-Regular.ttf");
    let valid_thai = std::fs::read(&thai_fixture).unwrap();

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
