#![allow(
    clippy::expect_used,
    clippy::panic,
    clippy::too_many_lines,
    clippy::unwrap_used
)]

//! Differential oracle tests comparing generated PDFs and `stext` extraction
//! against Poppler (`pdfinfo`, `pdffonts`, `pdftoppm`, `pdftotext`).

use std::collections::HashSet;
use std::fmt::Write as _;
use std::io::Write as _;
use std::path::Path;
use std::process::Command;
use std::sync::Arc;

use hayro_syntax::{
    Pdf as HayroPdf,
    object::{
        Array as HayroArray, Dict as HayroDict, MaybeRef, Name as HayroName, Number, Object,
        ObjectIdentifier,
    },
};
use pdf_translator_core::pdf::writer::{PdfDict, PdfDoc, PdfStream, PdfVal, flate_compress};
use pdf_translator_core::pdf::{combine_pdfs, extract_single_page_pdf};
use pdf_translator_core::{
    AppConfig, BoundingBox, FontPackConfig, FontPackKind, FontRegistry, Lang, LineStructure,
    OverlayOptions, PageGeometry, PageIndex, PageRenderer, PageRotation, PdfDocument, PdfOverlay,
    TextAlignment, TextColor, TextExtractor, TranslationOverlay, ValidRect,
};

const TAN_FILL_PDF: [f32; 3] = [0.78, 0.66, 0.48];
const TAN_EXPECTED_RGB: [u8; 3] = [199, 168, 122];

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

fn parse_pdfinfo_page_size(info: &str) -> Option<(f32, f32)> {
    let line = info
        .lines()
        .find(|line| line.starts_with("Page size:"))?
        .strip_prefix("Page size:")?
        .trim();
    let mut parts = line.split_whitespace();
    let w: f32 = parts.next()?.parse().ok()?;
    let x = parts.next()?;
    if x != "x" {
        return None;
    }
    let h: f32 = parts.next()?.parse().ok()?;
    Some((w, h))
}

fn parse_pdfinfo_rotation(info: &str) -> Option<i64> {
    info.lines()
        .find(|line| line.starts_with("Page rot:"))?
        .strip_prefix("Page rot:")?
        .trim()
        .parse()
        .ok()
}

fn is_blue_ink(p: [u8; 3]) -> bool {
    i16::from(p[2]) > 100
        && i16::from(p[2]) - i16::from(p[0]) > 45
        && i16::from(p[2]) - i16::from(p[1]) > 45
}

const fn is_dark_mark(p: [u8; 3]) -> bool {
    p[0] < 40 && p[1] < 40 && p[2] < 40
}

#[derive(Debug, Clone, Copy)]
struct InkMetrics {
    count: usize,
    bounds: Option<[u32; 4]>,
}

fn measure_blue_ink(img: &image::RgbImage, region: [u32; 4]) -> InkMetrics {
    let [x0, y0, x1, y1] = region;
    let mut count = 0_usize;
    let mut min_x = u32::MAX;
    let mut min_y = u32::MAX;
    let mut max_x = 0_u32;
    let mut max_y = 0_u32;
    for y in y0..y1 {
        for x in x0..x1 {
            if is_blue_ink(img.get_pixel(x, y).0) {
                count += 1;
                min_x = min_x.min(x);
                min_y = min_y.min(y);
                max_x = max_x.max(x);
                max_y = max_y.max(y);
            }
        }
    }
    let bounds = (count > 0).then_some([min_x, min_y, max_x, max_y]);
    InkMetrics { count, bounds }
}

fn count_dark_pixels(img: &image::RgbImage, region: [u32; 4]) -> usize {
    let [x0, y0, x1, y1] = region;
    let mut count = 0_usize;
    for y in y0..y1 {
        for x in x0..x1 {
            if is_dark_mark(img.get_pixel(x, y).0) {
                count += 1;
            }
        }
    }
    count
}

fn pt_box_to_px_region(
    bbox: BoundingBox,
    scale: f32,
    img_w: u32,
    img_h: u32,
    pad_px: u32,
) -> [u32; 4] {
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    let left = (bbox.x0 * scale).floor().max(0.0) as u32;
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    let top = (bbox.y0 * scale).floor().max(0.0) as u32;
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    let right = (bbox.x1 * scale).ceil().max(0.0) as u32;
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    let bottom = (bbox.y1 * scale).ceil().max(0.0) as u32;
    [
        left.saturating_sub(pad_px).min(img_w),
        top.saturating_sub(pad_px).min(img_h),
        right.saturating_add(pad_px).min(img_w),
        bottom.saturating_add(pad_px).min(img_h),
    ]
}

fn render_both_at_144dpi(
    dir: &Path,
    tag: &str,
    pdf_bytes: &[u8],
) -> (image::RgbImage, image::RgbImage) {
    let pdf_path = dir.join(format!("{tag}.pdf"));
    std::fs::write(&pdf_path, pdf_bytes).unwrap();
    let pdf_str = pdf_path.to_str().unwrap();

    let hayro_doc = PdfDocument::from_bytes(pdf_bytes.to_vec()).unwrap();
    let hayro_img = PageRenderer::with_scale(&hayro_doc, 2.0)
        .render_page_rgb(PageIndex::new(0))
        .unwrap();

    let ppm_prefix = dir.join(format!("ppm-{tag}"));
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
    let poppler_img = image::open(dir.join(format!("ppm-{tag}-1.png")))
        .unwrap()
        .to_rgb8();

    (hayro_img, poppler_img)
}

fn assert_images_pixel_exact(label: &str, left: &image::RgbImage, right: &image::RgbImage) {
    assert_eq!(
        left.dimensions(),
        right.dimensions(),
        "{label}: raster dimensions diverged"
    );
    let mut diff_pixels = 0_usize;
    let mut max_channel_diff = 0_u8;
    let mut min_x = u32::MAX;
    let mut min_y = u32::MAX;
    let mut max_x = 0_u32;
    let mut max_y = 0_u32;
    let mut first_sample = None;
    for (x, y, lp) in left.enumerate_pixels() {
        let rp = right.get_pixel(x, y);
        if lp.0 != rp.0 {
            diff_pixels += 1;
            min_x = min_x.min(x);
            min_y = min_y.min(y);
            max_x = max_x.max(x);
            max_y = max_y.max(y);
            for (lc, rc) in lp.0.into_iter().zip(rp.0) {
                max_channel_diff = max_channel_diff.max(lc.abs_diff(rc));
            }
            if first_sample.is_none() {
                first_sample = Some((x, y, lp.0, rp.0));
            }
        }
    }
    let full_rect = [0, 0, left.width(), left.height()];
    let left_ink = measure_blue_ink(left, full_rect);
    let right_ink = measure_blue_ink(right, full_rect);
    assert_eq!(
        diff_pixels, 0,
        "{label}: {diff_pixels} pixels differed (max_channel_diff={max_channel_diff}, bbox=[{min_x},{min_y},{max_x},{max_y}], first={first_sample:?}, left_ink={left_ink:?}, right_ink={right_ink:?})"
    );
}

fn assert_hayro_poppler_raster_parity(
    label: &str,
    hayro_img: &image::RgbImage,
    poppler_img: &image::RgbImage,
    overlay_bbox: BoundingBox,
    expected_bg: Option<[u8; 3]>,
    neighbor_marks: &[BoundingBox],
) {
    assert_eq!(
        hayro_img.dimensions(),
        poppler_img.dimensions(),
        "{label}: hayro vs Poppler raster dimensions diverged"
    );
    let (w, h) = hayro_img.dimensions();
    let ink_region = pt_box_to_px_region(overlay_bbox, 2.0, w, h, 8);
    let cover_region = pt_box_to_px_region(overlay_bbox, 2.0, w, h, 0);

    let hayro_ink = measure_blue_ink(hayro_img, ink_region);
    let poppler_ink = measure_blue_ink(poppler_img, ink_region);

    assert!(
        hayro_ink.count >= 80 && poppler_ink.count >= 80,
        "{label}: insufficient blue ink (hayro={}, poppler={})",
        hayro_ink.count,
        poppler_ink.count
    );

    let h_bounds = hayro_ink.bounds.expect("hayro blue ink bounds");
    let p_bounds = poppler_ink.bounds.expect("poppler blue ink bounds");
    for (edge, (hb, pb)) in ["min_x", "min_y", "max_x", "max_y"]
        .into_iter()
        .zip(h_bounds.into_iter().zip(p_bounds))
    {
        assert!(
            hb.abs_diff(pb) <= 3,
            "{label}: ink bbox {edge} diverged > 3 px (hayro={h_bounds:?}, poppler={p_bounds:?})"
        );
    }

    let lo = hayro_ink.count.min(poppler_ink.count);
    let hi = hayro_ink.count.max(poppler_ink.count);
    #[allow(clippy::cast_precision_loss)]
    let area_ratio = lo as f64 / hi as f64;
    assert!(
        area_ratio >= 0.70,
        "{label}: ink area ratio {area_ratio:.3} too low (hayro={}, poppler={})",
        hayro_ink.count,
        poppler_ink.count
    );

    assert_eq!(
        count_dark_pixels(hayro_img, cover_region),
        0,
        "{label}: hayro left dark source marks inside cover"
    );
    assert_eq!(
        count_dark_pixels(poppler_img, cover_region),
        0,
        "{label}: Poppler left dark source marks inside cover"
    );

    if let Some([er, eg, eb]) = expected_bg {
        let [cx0, cy0, cx1, cy1] = cover_region;
        let ix0 = cx0.saturating_add(2).min(cx1);
        let iy0 = cy0.saturating_add(2).min(cy1);
        let ix1 = cx1.saturating_sub(2).max(ix0);
        let iy1 = cy1.saturating_sub(2).max(iy0);

        for (renderer_name, img) in [("hayro", hayro_img), ("poppler", poppler_img)] {
            let mut non_ink = 0_usize;
            let mut matched_bg = 0_usize;
            for y in iy0..iy1 {
                for x in ix0..ix1 {
                    let p = img.get_pixel(x, y).0;
                    if is_blue_ink(p) {
                        continue;
                    }
                    // Exclude antialiased blue text fringe right next to glyph strokes.
                    if i16::from(p[2]) > i16::from(eb) + 12 && i16::from(p[0]) + 10 < i16::from(er)
                    {
                        continue;
                    }
                    non_ink += 1;
                    if p[0].abs_diff(er) <= 5 && p[1].abs_diff(eg) <= 5 && p[2].abs_diff(eb) <= 5 {
                        matched_bg += 1;
                    }
                }
            }
            assert!(
                non_ink > 0,
                "{label} ({renderer_name}): no non-ink background pixels found inside cover"
            );
            #[allow(clippy::cast_precision_loss)]
            let bg_ratio = matched_bg as f64 / non_ink as f64;
            assert!(
                bg_ratio >= 0.90,
                "{label} ({renderer_name}): cover background match ratio {bg_ratio:.3} < 0.90 (expected ~{expected_bg:?})"
            );
        }
    }

    for (idx, &neighbor) in neighbor_marks.iter().enumerate() {
        let rect = pt_box_to_px_region(neighbor, 2.0, w, h, 0);
        let rect_area = usize::try_from((rect[2] - rect[0]) * (rect[3] - rect[1])).unwrap();
        assert!(rect_area > 0, "{label}: empty neighbor rect {idx}");
        let h_dark = count_dark_pixels(hayro_img, rect);
        let p_dark = count_dark_pixels(poppler_img, rect);
        #[allow(clippy::cast_precision_loss)]
        let h_cov = h_dark as f64 / rect_area as f64;
        #[allow(clippy::cast_precision_loss)]
        let p_cov = p_dark as f64 / rect_area as f64;
        assert!(
            h_cov >= 0.75 && p_cov >= 0.75,
            "{label}: neighbor mark {idx} was clipped (hayro={h_cov:.3}, poppler={p_cov:.3})"
        );
        let dark_lo = h_dark.min(p_dark);
        let dark_hi = h_dark.max(p_dark);
        #[allow(clippy::cast_precision_loss)]
        let dark_ratio = dark_lo as f64 / dark_hi as f64;
        assert!(
            dark_ratio >= 0.90,
            "{label}: neighbor mark {idx} diverged between hayro ({h_dark}) and Poppler ({p_dark})"
        );
    }
}

fn normalized_box(raw: [i64; 4]) -> ValidRect {
    #[allow(clippy::cast_precision_loss)]
    let [x0, y0, x1, y1] = [
        raw[0].min(raw[2]) as f32,
        raw[1].min(raw[3]) as f32,
        raw[0].max(raw[2]) as f32,
        raw[1].max(raw[3]) as f32,
    ];
    ValidRect::try_new(x0, y0, x1, y1).unwrap()
}

fn write_local_rect(content: &mut String, local_h: f32, bbox: BoundingBox) {
    let y = local_h - bbox.y1;
    let w = bbox.width();
    let h = bbox.height();
    let _ = writeln!(content, "{} {y} {w} {h} re f", bbox.x0);
}

fn build_tan_source_content(
    media_box: [i64; 4],
    crop_box: Option<[i64; 4]>,
    rotate: i64,
    source_mark: BoundingBox,
    neighbors: &[BoundingBox],
) -> (String, PageGeometry) {
    let media_norm = normalized_box(media_box);
    let visible = crop_box.map_or(media_norm, |crop| {
        normalized_box(crop).intersect(media_norm).unwrap()
    });
    let geometry = PageGeometry::new(visible, PageRotation::try_from_degrees(rotate).unwrap());
    let local = geometry.local_box();
    let local_w = local.width();
    let local_h = local.height();
    let mat = geometry.content_matrix();

    let mut content = String::new();
    let _ = writeln!(content, "q");
    let _ = writeln!(
        content,
        "{} {} {} {} {} {} cm",
        mat[0], mat[1], mat[2], mat[3], mat[4], mat[5]
    );
    let _ = writeln!(
        content,
        "{} {} {} rg",
        TAN_FILL_PDF[0], TAN_FILL_PDF[1], TAN_FILL_PDF[2]
    );
    let _ = writeln!(content, "0 0 {local_w} {local_h} re f");
    let _ = writeln!(content, "0.05 0.05 0.05 rg");
    write_local_rect(&mut content, local_h, source_mark);
    for &neighbor in neighbors {
        write_local_rect(&mut content, local_h, neighbor);
    }
    let _ = writeln!(content, "Q");
    (content, geometry)
}

fn build_tan_source_doc_with_geometry(
    media_box: [i64; 4],
    crop_box: Option<[i64; 4]>,
    rotate: i64,
    source_mark: BoundingBox,
    neighbors: &[BoundingBox],
) -> (PdfDoc, u32, u32, PageGeometry) {
    let (content, geometry) =
        build_tan_source_content(media_box, crop_box, rotate, source_mark, neighbors);

    let mut doc = PdfDoc::new();
    let tree_id = doc.alloc_id().unwrap();
    let content_id = doc
        .add_object(PdfStream::new(PdfDict::new(), content.into_bytes()))
        .unwrap();
    let mut page_dict = PdfDict::from_iter([
        ("Type", PdfVal::name(b"Page")),
        ("Parent", PdfVal::Ref(tree_id)),
        ("Contents", PdfVal::Ref(content_id)),
        ("Resources", PdfVal::Dict(PdfDict::new())),
        (
            "MediaBox",
            PdfVal::Array(media_box.into_iter().map(PdfVal::Int).collect()),
        ),
    ]);
    if let Some(crop) = crop_box {
        page_dict.set(
            b"CropBox",
            PdfVal::Array(crop.into_iter().map(PdfVal::Int).collect()),
        );
    }
    if rotate != 0 {
        page_dict.set(b"Rotate", PdfVal::Int(rotate));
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
    (doc, page_id, content_id, geometry)
}

fn build_tan_source_pdf_with_geometry(
    media_box: [i64; 4],
    crop_box: Option<[i64; 4]>,
    rotate: i64,
    source_mark: BoundingBox,
    neighbors: &[BoundingBox],
) -> (Vec<u8>, PageGeometry) {
    let (doc, _, _, geometry) =
        build_tan_source_doc_with_geometry(media_box, crop_box, rotate, source_mark, neighbors);
    (doc.to_bytes().unwrap(), geometry)
}

fn build_tan_source_pdf_with_neighbors() -> (Vec<u8>, BoundingBox, Vec<BoundingBox>) {
    let overlay_bbox = BoundingBox::new(30.0, 40.0, 380.0, 120.0);
    let source_mark = BoundingBox::new(44.0, 74.0, 264.0, 82.0);
    let neighbors = vec![
        BoundingBox::new(392.0, 60.0, 408.0, 96.0),
        BoundingBox::new(44.0, 142.0, 220.0, 152.0),
    ];
    let (bytes, _) =
        build_tan_source_pdf_with_geometry([0, 0, 420, 220], None, 0, source_mark, &neighbors);
    (bytes, overlay_bbox, neighbors)
}

fn build_objstm_xref_pdf(media_box: [i64; 4], content: &[u8]) -> Vec<u8> {
    let obj1 = b"<< /Type /Catalog /Pages 2 0 R >>".to_vec();
    let obj2 = b"<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_vec();
    let obj3 = format!(
        "<< /Type /Page /Parent 2 0 R /MediaBox [{} {} {} {}] /Resources << >> /Contents 4 0 R >>",
        media_box[0], media_box[1], media_box[2], media_box[3]
    )
    .into_bytes();

    let off1 = 0_usize;
    let off2 = obj1.len() + 1;
    let off3 = off2 + obj2.len() + 1;
    let header = format!("1 {off1} 2 {off2} 3 {off3}\n");
    let first = header.len();
    let mut objstm_plain = header.into_bytes();
    objstm_plain.extend_from_slice(&obj1);
    objstm_plain.push(b'\n');
    objstm_plain.extend_from_slice(&obj2);
    objstm_plain.push(b'\n');
    objstm_plain.extend_from_slice(&obj3);
    objstm_plain.push(b'\n');
    let objstm_compressed = flate_compress(&objstm_plain).unwrap();
    let content_compressed = flate_compress(content).unwrap();

    let mut out = b"%PDF-1.5\n%\xE2\xE3\xCF\xD3\n".to_vec();

    let off4 = out.len();
    let _ = write!(
        out,
        "4 0 obj\n<< /Length {} /Filter /FlateDecode >>\nstream\n",
        content_compressed.len()
    );
    out.extend_from_slice(&content_compressed);
    out.extend_from_slice(b"\nendstream\nendobj\n");

    let off5 = out.len();
    let _ = write!(
        out,
        "5 0 obj\n<< /Type /ObjStm /N 3 /First {first} /Length {} /Filter /FlateDecode >>\nstream\n",
        objstm_compressed.len()
    );
    out.extend_from_slice(&objstm_compressed);
    out.extend_from_slice(b"\nendstream\nendobj\n");

    let off6 = out.len();
    let mut xref_data = Vec::with_capacity(7 * 7);
    let push_entry = |buf: &mut Vec<u8>, kind: u8, f2: u32, f3: u16| {
        buf.push(kind);
        buf.extend_from_slice(&f2.to_be_bytes());
        buf.extend_from_slice(&f3.to_be_bytes());
    };
    push_entry(&mut xref_data, 0, 0, 65535);
    push_entry(&mut xref_data, 2, 5, 0);
    push_entry(&mut xref_data, 2, 5, 1);
    push_entry(&mut xref_data, 2, 5, 2);
    push_entry(&mut xref_data, 1, u32::try_from(off4).unwrap(), 0);
    push_entry(&mut xref_data, 1, u32::try_from(off5).unwrap(), 0);
    push_entry(&mut xref_data, 1, u32::try_from(off6).unwrap(), 0);

    let _ = write!(
        out,
        "6 0 obj\n<< /Type /XRef /Size 7 /W [1 4 2] /Root 1 0 R /Length {} >>\nstream\n",
        xref_data.len()
    );
    out.extend_from_slice(&xref_data);
    out.extend_from_slice(b"\nendstream\nendobj\n");
    let _ = write!(out, "startxref\n{off6}\n%%EOF\n");
    out
}

fn build_illustrated_multipage_pdf(num_pages: usize, image_bytes: usize) -> Vec<u8> {
    let mut doc = PdfDoc::new();
    let tree_id = doc.alloc_id().unwrap();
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
        let img_id = doc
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
            .unwrap();
        let resources = PdfDict::from_iter([(
            "XObject",
            PdfVal::Dict(PdfDict::from_iter([("Im0", PdfVal::Ref(img_id))])),
        )]);
        let content_id = doc
            .add_object(PdfStream::new(PdfDict::new(), Vec::new()))
            .unwrap();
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
            .unwrap();
        kids.push(PdfVal::Ref(page_id));
    }

    let outline_item_id = doc
        .add_object(PdfDict::from_iter([
            ("Title", PdfVal::lit_str(b"Chapter 1")),
            ("Dest", PdfVal::Array(vec![kids[0].clone()])),
        ]))
        .unwrap();
    let outlines_id = doc
        .add_object(PdfDict::from_iter([
            ("Type", PdfVal::name(b"Outlines")),
            ("First", PdfVal::Ref(outline_item_id)),
            ("Last", PdfVal::Ref(outline_item_id)),
        ]))
        .unwrap();

    doc.insert_object(
        tree_id,
        PdfDict::from_iter([
            ("Type", PdfVal::name(b"Pages")),
            ("Kids", PdfVal::Array(kids)),
            ("Count", PdfVal::Int(i64::try_from(num_pages).unwrap())),
        ]),
    );
    let catalog_id = doc
        .add_object(PdfDict::from_iter([
            ("Type", PdfVal::name(b"Catalog")),
            ("Pages", PdfVal::Ref(tree_id)),
            ("Outlines", PdfVal::Ref(outlines_id)),
        ]))
        .unwrap();
    doc.set_root(catalog_id);
    doc.to_bytes().unwrap()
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

fn normalize_tokens(text: &str) -> Vec<String> {
    text.split_whitespace().map(str::to_string).collect()
}

fn build_ordinary_type1_pdf(
    media_box: [i64; 4],
    rotate: i64,
    streams: &[(&[u8], bool)],
    extra_xobjects: Vec<(&str, PdfVal)>,
    custom_font: Option<PdfDict>,
) -> Vec<u8> {
    let mut doc = PdfDoc::new();
    let tree_id = doc.alloc_id().unwrap();

    let font_dict = custom_font.unwrap_or_else(|| {
        PdfDict::from_iter([
            ("Type", PdfVal::name(b"Font")),
            ("Subtype", PdfVal::name(b"Type1")),
            ("BaseFont", PdfVal::name(b"Helvetica")),
        ])
    });
    let font_id = doc.add_object(font_dict).unwrap();

    let mut resources = PdfDict::from_iter([(
        "Font",
        PdfVal::Dict(PdfDict::from_iter([("F1", PdfVal::Ref(font_id))])),
    )]);
    if !extra_xobjects.is_empty() {
        let mut xobj_dict = PdfDict::new();
        for (name, obj) in extra_xobjects {
            let xobj_id = doc.add_object(obj).unwrap();
            xobj_dict.set(name, PdfVal::Ref(xobj_id));
        }
        resources.set(b"XObject", PdfVal::Dict(xobj_dict));
    }

    let mut stream_refs = Vec::with_capacity(streams.len());
    for &(data, compress) in streams {
        let stream = if compress {
            PdfStream::compressed(PdfDict::new(), data)
        } else {
            PdfStream::new(PdfDict::new(), data.to_vec())
        };
        let id = doc.add_object(PdfVal::Stream(stream)).unwrap();
        stream_refs.push(PdfVal::Ref(id));
    }
    let contents_obj = if stream_refs.len() == 1 {
        stream_refs.pop().unwrap()
    } else {
        PdfVal::Array(stream_refs)
    };

    let mut page_dict = PdfDict::from_iter([
        ("Type", PdfVal::name(b"Page")),
        ("Parent", PdfVal::Ref(tree_id)),
        ("Contents", contents_obj),
        ("Resources", PdfVal::Dict(resources)),
        (
            "MediaBox",
            PdfVal::Array(media_box.into_iter().map(PdfVal::Int).collect()),
        ),
    ]);
    if rotate != 0 {
        page_dict.set(b"Rotate", PdfVal::Int(rotate));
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

fn font_file2_refs(doc: &HayroPdf) -> HashSet<ObjectIdentifier> {
    doc.objects()
        .into_iter()
        .filter_map(|obj| match obj {
            Object::Dict(dict) => Some(dict),
            _ => None,
        })
        .filter(|d| {
            d.get::<HayroName<'_>>(b"Type")
                .is_some_and(|n| n.as_ref() == b"FontDescriptor")
        })
        .filter_map(|d| d.get_ref(b"FontFile2").map(ObjectIdentifier::from))
        .collect()
}

#[test]
fn poppler_verifies_linear_scaling_and_deduplicated_fonts_on_combined_pdfs() {
    let dir = tempfile::tempdir().unwrap();
    let overlay = PdfOverlay::new(OverlayOptions {
        text_color: TextColor::blue(),
        language: Some("en".to_string()),
        ..Default::default()
    });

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

    let small_p0_objects = HayroPdf::new(Arc::new(small_pages[0].clone()))
        .unwrap()
        .objects()
        .into_iter()
        .count();
    let large_p0_objects = HayroPdf::new(Arc::new(large_pages[0].clone()))
        .unwrap()
        .objects()
        .into_iter()
        .count();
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

    let combined_16 = combine_pdfs(&large_pages).unwrap();
    assert!(
        combined_16.len() < 600_000,
        "combined 16-page PDF bloated to {} bytes (expected O(N) < 600 KB)",
        combined_16.len()
    );

    let combined_path = dir.path().join("combined-16.pdf");
    std::fs::write(&combined_path, &combined_16).unwrap();
    let path_str = combined_path.to_str().unwrap();

    let info = run_poppler("pdfinfo", &[path_str]);
    assert!(
        info.lines()
            .any(|line| line.starts_with("Pages:") && line.trim().ends_with("16")),
        "pdfinfo did not report 16 pages:\n{info}"
    );

    let fonts = run_poppler("pdffonts", &[path_str]);
    let rows = parse_pdffonts(&fonts);
    assert_eq!(
        rows.len(),
        1,
        "expected 16 pages of NotoSerif-Regular to merge into 1 embedded subset row in pdffonts:\n{fonts}"
    );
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

    let parsed = HayroPdf::new(Arc::new(combined_16)).unwrap();
    assert_eq!(
        font_file2_refs(&parsed).len(),
        1,
        "expected 16 pages of NotoSerif-Regular to merge into 1 FontFile2 stream"
    );

    let combined_ppm_prefix = dir.path().join("ppm-combined16");
    run_poppler(
        "pdftoppm",
        &[
            "-png",
            "-cropbox",
            "-r",
            "144",
            path_str,
            combined_ppm_prefix.to_str().unwrap(),
        ],
    );
    for page_idx in [0_usize, 1, 5, 10, 15] {
        let page_num = page_idx + 1;
        let padded = dir.path().join(format!("ppm-combined16-{page_num:02}.png"));
        let plain = dir.path().join(format!("ppm-combined16-{page_num}.png"));
        let combined_page_png = if padded.exists() { padded } else { plain };
        let combined_img = image::open(&combined_page_png).unwrap().to_rgb8();

        let single_path = dir.path().join(format!("single16-{page_num}.pdf"));
        std::fs::write(&single_path, &large_pages[page_idx]).unwrap();
        let single_prefix = dir.path().join(format!("ppm-single16-{page_num}"));
        run_poppler(
            "pdftoppm",
            &[
                "-png",
                "-cropbox",
                "-r",
                "144",
                single_path.to_str().unwrap(),
                single_prefix.to_str().unwrap(),
            ],
        );
        let single_img = image::open(dir.path().join(format!("ppm-single16-{page_num}-1.png")))
            .unwrap()
            .to_rgb8();
        assert_images_pixel_exact(
            &format!("combined-16 merged subset page {page_num} vs unmerged single page"),
            &single_img,
            &combined_img,
        );
    }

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
    let parsed_identical = HayroPdf::new(Arc::new(combined_identical)).unwrap();
    let identical_descriptors = parsed_identical
        .objects()
        .into_iter()
        .filter(|obj| {
            matches!(
                obj,
                Object::Dict(d)
                    if d.get::<HayroName<'_>>(b"Type")
                        .is_some_and(|n| n.as_ref() == b"FontDescriptor")
            )
        })
        .count();
    assert_eq!(
        font_file2_refs(&parsed_identical).len(),
        1,
        "expected identical subsets across 6 pages to deduplicate to 1 FontFile2"
    );
    assert_eq!(
        identical_descriptors, 1,
        "expected identical subsets across 6 pages to deduplicate to 1 FontDescriptor"
    );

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
fn poppler_verifies_rotations_cropbox_intersection_and_inverted_boxes() {
    struct GeomCase {
        label: &'static str,
        media_box: [i64; 4],
        crop_box: Option<[i64; 4]>,
        rotate: i64,
    }

    let dir = tempfile::tempdir().unwrap();
    let text = "Café Ελληνικά Русский";

    let cases = [
        GeomCase {
            label: "rot0-crop-intersect",
            media_box: [0, 0, 360, 280],
            crop_box: Some([-40, 20, 420, 260]),
            rotate: 0,
        },
        GeomCase {
            label: "rot90-cropped",
            media_box: [0, 0, 320, 440],
            crop_box: Some([20, 30, 300, 410]),
            rotate: 90,
        },
        GeomCase {
            label: "rot180-inverted-corners",
            media_box: [360, 280, 0, 0],
            crop_box: Some([340, 250, 20, 30]),
            rotate: 180,
        },
        GeomCase {
            label: "rot270-inverted-intersect",
            media_box: [10, 20, 330, 420],
            crop_box: Some([380, 400, -10, 40]),
            rotate: 270,
        },
    ];

    for case in cases {
        let overlay_bbox = BoundingBox::new(36.0, 48.0, 248.0, 84.0);
        let source_mark = BoundingBox::new(44.0, 62.0, 224.0, 70.0);
        let neighbors = [
            BoundingBox::new(266.0, 52.0, 282.0, 80.0),
            BoundingBox::new(44.0, 104.0, 196.0, 114.0),
        ];
        let (src_bytes, expected_geom) = build_tan_source_pdf_with_geometry(
            case.media_box,
            case.crop_box,
            case.rotate,
            source_mark,
            &neighbors,
        );

        let overlay_bytes = PdfOverlay::new(OverlayOptions {
            text_color: TextColor::blue(),
            language: Some("en".to_string()),
            ..Default::default()
        })
        .apply_overlays(
            &src_bytes,
            PageIndex::new(0),
            &[TranslationOverlay::from_typed(
                ValidRect::from_bbox(overlay_bbox).unwrap(),
                text.to_string(),
                14.0,
                TextAlignment::Left,
                LineStructure::Visual,
            )],
        )
        .unwrap();

        let (hayro_img, poppler_img) =
            render_both_at_144dpi(dir.path(), case.label, &overlay_bytes);
        let pdf_path = dir.path().join(format!("{}.pdf", case.label));
        let pdf_str = pdf_path.to_str().unwrap();

        let info = run_poppler("pdfinfo", &[pdf_str]);
        assert!(
            info.lines()
                .any(|line| line.starts_with("Pages:") && line.trim().ends_with('1')),
            "{}: pdfinfo did not report 1 page:\n{info}",
            case.label
        );
        let rot = parse_pdfinfo_rotation(&info).unwrap_or(0);
        assert_eq!(
            rot, case.rotate,
            "{}: pdfinfo rotation mismatch:\n{info}",
            case.label
        );
        let (pw, ph) = parse_pdfinfo_page_size(&info)
            .unwrap_or_else(|| panic!("{}: missing Page size in pdfinfo:\n{info}", case.label));
        // Poppler `pdfinfo` reports the unrotated visible box alongside `Page rot`,
        // while `pdftoppm` and `hayro` apply `/Rotate` to the rendered raster.
        let visible = expected_geom.visible_box();
        assert!(
            (pw - visible.width()).abs() <= 0.5 && (ph - visible.height()).abs() <= 0.5,
            "{}: pdfinfo page size ({pw}x{ph}) != expected visible box ({}x{})",
            case.label,
            visible.width(),
            visible.height()
        );
        let local = expected_geom.local_box();
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        let expected_dims = (
            (local.width() * 2.0).round() as u32,
            (local.height() * 2.0).round() as u32,
        );
        assert_eq!(
            poppler_img.dimensions(),
            expected_dims,
            "{}: pdftoppm rotated dimensions mismatch",
            case.label
        );

        let fonts = run_poppler("pdffonts", &[pdf_str]);
        let rows = parse_pdffonts(&fonts);
        assert!(!rows.is_empty(), "{}: empty pdffonts", case.label);
        for row in &rows {
            assert!(
                row.is_cid_truetype
                    && has_iso_subset_prefix(&row.name)
                    && row.emb == "yes"
                    && row.sub == "yes"
                    && row.uni == "yes",
                "{}: unexpected pdffonts row `{}`:\n{fonts}",
                case.label,
                row.name
            );
        }

        let hayro_doc = PdfDocument::from_bytes(overlay_bytes).unwrap();
        let our_text = TextExtractor::new(&hayro_doc)
            .extract_page_blocks(PageIndex::new(0))
            .unwrap()
            .into_iter()
            .map(|b| b.text)
            .collect::<String>();
        assert_eq!(our_text, text, "{}: TextExtractor mismatch", case.label);

        let poppler_text = run_poppler("pdftotext", &[pdf_str, "-"]);
        assert!(
            !poppler_text.contains('\u{FFFD}'),
            "{}: pdftotext emitted replacement char: {poppler_text:?}",
            case.label
        );
        for token in ["Café", "Ελληνικά", "Русский"] {
            assert!(
                poppler_text.contains(token),
                "{}: pdftotext missed `{token}` in {poppler_text:?}",
                case.label
            );
        }

        assert_hayro_poppler_raster_parity(
            case.label,
            &hayro_img,
            &poppler_img,
            overlay_bbox,
            Some(TAN_EXPECTED_RGB),
            &neighbors,
        );
    }
}

#[test]
fn poppler_verifies_source_stext_extraction_on_ordinary_pdfs() {
    let dir = tempfile::tempdir().unwrap();

    let extract_both = |label: &str, bytes: &[u8]| -> (Vec<String>, Vec<String>, usize) {
        let pdf_path = dir.path().join(format!("stext-{label}.pdf"));
        std::fs::write(&pdf_path, bytes).unwrap();
        let poppler_raw = run_poppler("pdftotext", &[pdf_path.to_str().unwrap(), "-"]);

        let doc = PdfDocument::from_bytes(bytes.to_vec()).unwrap();
        let blocks = TextExtractor::new(&doc)
            .extract_page_blocks(PageIndex::new(0))
            .unwrap();
        let our_raw = blocks
            .iter()
            .map(|b| b.text.as_str())
            .collect::<Vec<_>>()
            .join("\n");
        (
            normalize_tokens(&our_raw),
            normalize_tokens(&poppler_raw),
            blocks.len(),
        )
    };

    // 1. Checked-in ordinary fixture (`test.pdf`).
    let fixture_bytes = include_bytes!("fixtures/test.pdf");
    let (ours, poppler, _) = extract_both("fixture", fixture_bytes);
    assert!(!ours.is_empty(), "test.pdf must contain extractable text");
    assert_eq!(ours, poppler, "test.pdf stext vs pdftotext mismatch");

    // 2. Compressed FlateDecode content stream.
    let flate_pdf = build_ordinary_type1_pdf(
        [0, 0, 420, 300],
        0,
        &[(
            b"BT /F1 14 Tf 1 0 0 1 40 240 Tm (Compressed FlateDecode stream 2026) Tj ET\n",
            true,
        )],
        Vec::new(),
        None,
    );
    let (ours, poppler, _) = extract_both("flate", &flate_pdf);
    assert_eq!(ours, vec!["Compressed", "FlateDecode", "stream", "2026"]);
    assert_eq!(ours, poppler, "FlateDecode stext vs pdftotext mismatch");

    // 3. Multi-stream `/Contents` array splitting text across separate streams.
    let multistream_pdf = build_ordinary_type1_pdf(
        [0, 0, 420, 300],
        0,
        &[
            (
                b"BT /F1 14 Tf 1 0 0 1 40 240 Tm (First stream line) Tj ET\n",
                false,
            ),
            (
                b"BT /F1 14 Tf 1 0 0 1 40 210 Tm (Second stream line) Tj ET\n",
                true,
            ),
        ],
        Vec::new(),
        None,
    );
    let (ours, poppler, _) = extract_both("multistream", &multistream_pdf);
    assert_eq!(
        ours,
        vec!["First", "stream", "line", "Second", "stream", "line"]
    );
    assert_eq!(ours, poppler, "multi-stream stext vs pdftotext mismatch");

    // 4. Form XObject (`/Subtype /Form` invoked via `/Fm0 Do`).
    let form_pdf = {
        let mut doc = PdfDoc::new();
        let tree_id = doc.alloc_id().unwrap();
        let font_id = doc
            .add_object(PdfDict::from_iter([
                ("Type", PdfVal::name(b"Font")),
                ("Subtype", PdfVal::name(b"Type1")),
                ("BaseFont", PdfVal::name(b"Helvetica")),
            ]))
            .unwrap();
        let form_resources = PdfDict::from_iter([(
            "Font",
            PdfVal::Dict(PdfDict::from_iter([("F1", PdfVal::Ref(font_id))])),
        )]);
        let form_stream = PdfStream::new(
            PdfDict::from_iter([
                ("Type", PdfVal::name(b"XObject")),
                ("Subtype", PdfVal::name(b"Form")),
                (
                    "BBox",
                    PdfVal::Array(vec![0.into(), 0.into(), 300.into(), 80.into()]),
                ),
                (
                    "Matrix",
                    PdfVal::Array(vec![
                        1.into(),
                        0.into(),
                        0.into(),
                        1.into(),
                        40.into(),
                        180.into(),
                    ]),
                ),
                ("Resources", PdfVal::Dict(form_resources)),
            ]),
            b"BT /F1 14 Tf 1 0 0 1 0 20 Tm (Inside Form XObject) Tj ET\n".to_vec(),
        );
        let form_id = doc.add_object(PdfVal::Stream(form_stream)).unwrap();
        let page_resources = PdfDict::from_iter([
            (
                "Font",
                PdfVal::Dict(PdfDict::from_iter([("F1", PdfVal::Ref(font_id))])),
            ),
            (
                "XObject",
                PdfVal::Dict(PdfDict::from_iter([("Fm0", PdfVal::Ref(form_id))])),
            ),
        ]);
        let content_id = doc
            .add_object(PdfStream::new(
                PdfDict::new(),
                b"BT /F1 14 Tf 1 0 0 1 40 250 Tm (Page header) Tj ET\nq /Fm0 Do Q\n".to_vec(),
            ))
            .unwrap();
        let page_id = doc
            .add_object(PdfDict::from_iter([
                ("Type", PdfVal::name(b"Page")),
                ("Parent", PdfVal::Ref(tree_id)),
                ("Contents", PdfVal::Ref(content_id)),
                ("Resources", PdfVal::Dict(page_resources)),
                (
                    "MediaBox",
                    PdfVal::Array(vec![0.into(), 0.into(), 420.into(), 300.into()]),
                ),
            ]))
            .unwrap();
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
    };
    let (ours, poppler, _) = extract_both("form-xobject", &form_pdf);
    assert_eq!(ours, vec!["Page", "header", "Inside", "Form", "XObject"]);
    assert_eq!(ours, poppler, "Form XObject stext vs pdftotext mismatch");

    // 5. `TJ` kerning array with both tight kerning and wide inter-word gap.
    let tj_pdf = build_ordinary_type1_pdf(
        [0, 0, 420, 300],
        0,
        &[(
            b"BT /F1 14 Tf 1 0 0 1 40 220 Tm [(Hel) -20 (lo) -500 (Wor) 15 (ld)] TJ ET\n",
            false,
        )],
        Vec::new(),
        None,
    );
    let (ours, poppler, _) = extract_both("tj-kerning", &tj_pdf);
    assert_eq!(ours, vec!["Hello", "World"]);
    assert_eq!(ours, poppler, "TJ kerning stext vs pdftotext mismatch");

    // 6. `3 Tr` invisible OCR text layer.
    let ocr_pdf = build_ordinary_type1_pdf(
        [0, 0, 420, 300],
        0,
        &[(
            b"BT /F1 14 Tf 3 Tr 1 0 0 1 40 200 Tm (Invisible OCR layer 2026) Tj ET\n",
            false,
        )],
        Vec::new(),
        None,
    );
    let (ours, poppler, _) = extract_both("invisible-ocr-3tr", &ocr_pdf);
    assert_eq!(ours, vec!["Invisible", "OCR", "layer", "2026"]);
    assert_eq!(ours, poppler, "3 Tr OCR stext vs pdftotext mismatch");

    // 7. Rotated ordinary pages (`Rotate` 90/180/270) with upright display text.
    for rotate in [90_i64, 180, 270] {
        let media = [0, 0, 320, 420];
        let geom = PageGeometry::new(
            normalized_box(media),
            PageRotation::try_from_degrees(rotate).unwrap(),
        );
        let local_h = geom.local_box().height();
        let mat = geom.content_matrix();
        let stream = format!(
            "q {} {} {} {} {} {} cm\nBT /F1 14 Tf 1 0 0 1 40 {} Tm (Rotated {rotate} source text) Tj ET\nQ\n",
            mat[0],
            mat[1],
            mat[2],
            mat[3],
            mat[4],
            mat[5],
            local_h - 60.0
        );
        let rot_pdf = build_ordinary_type1_pdf(
            media,
            rotate,
            &[(stream.as_bytes(), false)],
            Vec::new(),
            None,
        );
        let label = format!("rot-{rotate}");
        let (ours, poppler, _) = extract_both(&label, &rot_pdf);
        assert_eq!(ours, vec!["Rotated", &rotate.to_string(), "source", "text"]);
        assert_eq!(ours, poppler, "{label} stext vs pdftotext mismatch");
    }

    // 8. Multi-column layout separated by a wide gutter.
    let multicol_pdf = build_ordinary_type1_pdf(
        [0, 0, 520, 300],
        0,
        &[(
            b"BT /F1 12 Tf\n\
              1 0 0 1 36 240 Tm (Left alpha line) Tj\n\
              1 0 0 1 36 222 Tm (Left beta line) Tj\n\
              1 0 0 1 280 240 Tm (Right gamma line) Tj\n\
              1 0 0 1 280 222 Tm (Right delta line) Tj\n\
              ET\n",
            false,
        )],
        Vec::new(),
        None,
    );
    let (ours, poppler, block_count) = extract_both("multi-column", &multicol_pdf);
    assert_eq!(
        block_count, 2,
        "two-column layout must cluster into 2 distinct blocks"
    );
    let mut ours_sorted = ours;
    let mut poppler_sorted = poppler;
    ours_sorted.sort();
    poppler_sorted.sort();
    assert_eq!(
        ours_sorted, poppler_sorted,
        "multi-column token multiset diverged from pdftotext"
    );

    // 9. Custom `ToUnicode` CMap overriding single-byte glyph names.
    let cmap_pdf = {
        let mut doc = PdfDoc::new();
        let tree_id = doc.alloc_id().unwrap();
        let cmap_body = b"\
            /CIDInit /ProcSet findresource begin\n\
            12 dict begin\n\
            begincmap\n\
            /CIDSystemInfo << /Registry (Test) /Ordering (Custom) /Supplement 0 >> def\n\
            /CMapName /TestCustom def\n\
            /CMapType 2 def\n\
            1 begincodespacerange\n\
            <01> <04>\n\
            endcodespacerange\n\
            4 beginbfchar\n\
            <01> <0043>\n\
            <02> <0061>\n\
            <03> <0066>\n\
            <04> <00E9>\n\
            endbfchar\n\
            endcmap\n\
            CMapName currentdict /CMap defineresource pop\n\
            end\n\
            end\n";
        let cmap_id = doc
            .add_object(PdfStream::new(PdfDict::new(), cmap_body.to_vec()))
            .unwrap();
        let encoding = PdfDict::from_iter([
            ("Type", PdfVal::name(b"Encoding")),
            (
                "Differences",
                PdfVal::Array(vec![
                    PdfVal::Int(1),
                    PdfVal::name(b"A"),
                    PdfVal::name(b"B"),
                    PdfVal::name(b"C"),
                    PdfVal::name(b"D"),
                ]),
            ),
        ]);
        let font_id = doc
            .add_object(PdfDict::from_iter([
                ("Type", PdfVal::name(b"Font")),
                ("Subtype", PdfVal::name(b"Type1")),
                ("BaseFont", PdfVal::name(b"Helvetica")),
                ("FirstChar", PdfVal::Int(1)),
                ("LastChar", PdfVal::Int(4)),
                (
                    "Widths",
                    PdfVal::Array(vec![722.into(), 556.into(), 278.into(), 556.into()]),
                ),
                ("Encoding", PdfVal::Dict(encoding)),
                ("ToUnicode", PdfVal::Ref(cmap_id)),
            ]))
            .unwrap();
        let resources = PdfDict::from_iter([(
            "Font",
            PdfVal::Dict(PdfDict::from_iter([("F1", PdfVal::Ref(font_id))])),
        )]);
        let content_id = doc
            .add_object(PdfStream::new(
                PdfDict::new(),
                b"BT /F1 14 Tf 1 0 0 1 40 220 Tm <01020304> Tj ET\n".to_vec(),
            ))
            .unwrap();
        let page_id = doc
            .add_object(PdfDict::from_iter([
                ("Type", PdfVal::name(b"Page")),
                ("Parent", PdfVal::Ref(tree_id)),
                ("Contents", PdfVal::Ref(content_id)),
                ("Resources", PdfVal::Dict(resources)),
                (
                    "MediaBox",
                    PdfVal::Array(vec![0.into(), 0.into(), 420.into(), 300.into()]),
                ),
            ]))
            .unwrap();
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
    };
    let (ours, poppler, _) = extract_both("custom-tounicode", &cmap_pdf);
    assert_eq!(ours, vec!["Café"]);
    assert_eq!(
        ours, poppler,
        "custom ToUnicode stext vs pdftotext mismatch"
    );
}

#[test]
fn poppler_verifies_truetype_subsetting_across_scripts_and_astral_symbols() {
    struct PackCase<'a> {
        label: &'a str,
        kind: FontPackKind,
        file: &'a str,
        pdf_name: &'a str,
        lang: &'a str,
        sample: &'a str,
        font_size: f32,
        max_bytes: usize,
        tokens: &'a [&'a str],
    }

    let dir = tempfile::tempdir().unwrap();
    let (src_bytes, overlay_bbox, neighbors) = build_tan_source_pdf_with_neighbors();
    let fixtures = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/fonts");

    // 1. Built-in scripts: Latin, Greek/Cyrillic, Arabic (`ar`/`fa`/`ur`), Hebrew, Symbols2 astral plane.
    let astral_sample = "Cards \u{1F000} \u{1F0A1} \u{1F441} \u{1F4A3} 2026";
    assert!(
        astral_sample.chars().any(|ch| u32::from(ch) > 0xFFFF),
        "astral sample must include supplementary-plane codepoints"
    );

    let cases: [(&str, &str, &str, TextAlignment, &[&str]); 7] = [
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
            &["٢٠٢٦", "ملاعلاب"],
        ),
        (
            "persian",
            "fa",
            "سلام دنیا — فارسی ۱۲۳۴",
            TextAlignment::Right,
            &["۱۲۳۴", "یسراف"],
        ),
        (
            "urdu",
            "ur",
            "سلام دنیا — اردو میں ۲۰۲۶",
            TextAlignment::Right,
            &["۲۰۲۶", "ودرا"],
        ),
        (
            "hebrew",
            "he",
            "שָׁלוֹם PDF 2.0 — 2026",
            TextAlignment::Right,
            &["PDF", "2.0", "2026", "ש"],
        ),
        (
            "symbols2-astral",
            "en",
            astral_sample,
            TextAlignment::Left,
            &[
                "Cards",
                "\u{1F000}",
                "\u{1F0A1}",
                "\u{1F441}",
                "\u{1F4A3}",
                "2026",
            ],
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
                ValidRect::from_bbox(overlay_bbox).unwrap(),
                sample.to_string(),
                18.0,
                alignment,
                LineStructure::Visual,
            )],
        )
        .unwrap();

        let (hayro_img, poppler_img) =
            render_both_at_144dpi(dir.path(), &format!("subset-{label}"), &out_bytes);
        let pdf_path = dir.path().join(format!("subset-{label}.pdf"));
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

        if label == "symbols2-astral" {
            assert!(
                rows.iter()
                    .any(|r| r.name.ends_with("+NotoSansSymbols2-Regular")),
                "expected subsetted NotoSansSymbols2-Regular in pdffonts:\n{fonts}"
            );
            let parsed = HayroPdf::new(Arc::new(out_bytes.clone())).unwrap();
            let has_surrogate_tounicode = parsed.objects().into_iter().any(|obj| {
                matches!(obj, Object::Stream(s)
                    if s.decoded()
                        .ok()
                        .and_then(|bytes| String::from_utf8(bytes.into_owned()).ok())
                        .is_some_and(|cmap| cmap.contains("D83C") && cmap.contains("D83D")))
            });
            assert!(
                has_surrogate_tounicode,
                "astral Symbols2 ToUnicode CMap must encode UTF-16BE surrogate pairs"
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

        assert_hayro_poppler_raster_parity(
            label,
            &hayro_img,
            &poppler_img,
            overlay_bbox,
            Some(TAN_EXPECTED_RGB),
            &neighbors,
        );
    }

    // 2. Optional font packs: CJK (`zh-CN`), Devanagari (`hi`), and Thai (`th`) subsetted paths.
    let pack_cases = [
        PackCase {
            label: "cjk",
            kind: FontPackKind::NotoCjkSc,
            file: "NotoSansSC-Regular.ttf",
            pdf_name: "NotoSansSC",
            lang: "zh-CN",
            sample: "这是一段简体中文翻译段落，包含数字 2026 以及英文 PDF。",
            font_size: 16.0,
            max_bytes: 512_000,
            tokens: &["这是一段简体中文翻译段落", "2026", "PDF"],
        },
        PackCase {
            label: "devanagari",
            kind: FontPackKind::NotoSansDevanagari,
            file: "NotoSansDevanagari-Regular.ttf",
            pdf_name: "NotoSansDevanagari",
            lang: "hi",
            sample: "हिन्दी भाषा — भारत २०२६",
            font_size: 18.0,
            max_bytes: 256_000,
            tokens: &["हिन्दी", "भाषा", "भारत", "२०२६"],
        },
        PackCase {
            label: "thai-subset",
            kind: FontPackKind::NotoSansThai,
            file: "NotoSansThai-Regular.ttf",
            pdf_name: "NotoSansThai",
            lang: "th",
            sample: "ภาษาไทย 2026",
            font_size: 18.0,
            max_bytes: 256_000,
            tokens: &["ภาษาไทย", "2026"],
        },
    ];

    for case in pack_cases {
        let cfg = AppConfig {
            target_lang: Lang::new(case.lang),
            font_packs: vec![FontPackConfig {
                kind: case.kind,
                path: fixtures.join(case.file),
            }],
            ..AppConfig::default()
        };
        let registry = FontRegistry::from_config(&cfg).unwrap();
        let pdf_bytes = PdfOverlay::from_registry(
            OverlayOptions {
                text_color: TextColor::blue(),
                language: Some(case.lang.to_string()),
                ..Default::default()
            },
            &registry,
        )
        .apply_overlays(
            &src_bytes,
            PageIndex::new(0),
            &[TranslationOverlay::from_typed(
                ValidRect::from_bbox(overlay_bbox).unwrap(),
                case.sample.to_string(),
                case.font_size,
                TextAlignment::Left,
                LineStructure::Visual,
            )],
        )
        .unwrap();
        assert!(
            pdf_bytes.len() < case.max_bytes,
            "{}: subsetted PDF exceeded {} bytes (got {})",
            case.label,
            case.max_bytes,
            pdf_bytes.len()
        );

        let (hayro_img, poppler_img) =
            render_both_at_144dpi(dir.path(), &format!("pack-{}", case.label), &pdf_bytes);
        let pdf_path = dir.path().join(format!("pack-{}.pdf", case.label));
        let pdf_str = pdf_path.to_str().unwrap();

        let info = run_poppler("pdfinfo", &[pdf_str]);
        assert!(
            info.lines()
                .any(|line| line.starts_with("Pages:") && line.trim().ends_with('1')),
            "{} pdfinfo failed:\n{info}",
            case.label
        );
        let fonts = run_poppler("pdffonts", &[pdf_str]);
        let rows = parse_pdffonts(&fonts);
        assert!(
            rows.iter()
                .any(|row| has_iso_subset_prefix(&row.name) && row.name.contains(case.pdf_name)),
            "{}: expected subsetted {} in pdffonts:\n{fonts}",
            case.label,
            case.pdf_name
        );
        for row in &rows {
            assert!(
                row.is_cid_truetype
                    && has_iso_subset_prefix(&row.name)
                    && row.emb == "yes"
                    && row.sub == "yes"
                    && row.uni == "yes",
                "{}: unexpected pdffonts entry `{}`:\n{fonts}",
                case.label,
                row.name
            );
        }

        let hayro_doc = PdfDocument::from_bytes(pdf_bytes).unwrap();
        let hayro_text = TextExtractor::new(&hayro_doc)
            .extract_page_blocks(PageIndex::new(0))
            .unwrap()
            .into_iter()
            .map(|b| b.text)
            .collect::<String>();
        assert_eq!(
            hayro_text, case.sample,
            "{}: TextExtractor mismatch",
            case.label
        );

        let poppler_text = run_poppler("pdftotext", &[pdf_str, "-"]);
        assert!(
            !poppler_text.contains('\u{FFFD}'),
            "{}: pdftotext emitted replacement char: {poppler_text:?}",
            case.label
        );
        for token in case.tokens {
            assert!(
                poppler_text.contains(token),
                "{}: pdftotext missed `{token}` in {poppler_text:?}",
                case.label
            );
        }

        assert_hayro_poppler_raster_parity(
            case.label,
            &hayro_img,
            &poppler_img,
            overlay_bbox,
            Some(TAN_EXPECTED_RGB),
            &neighbors,
        );
    }

    // 3. OS/2 fsType & 0x0100 (no-subsetting flag) skips subsetting and embeds full font.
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
            ValidRect::from_bbox(overlay_bbox).unwrap(),
            thai_sample.to_string(),
            18.0,
            TextAlignment::Left,
            LineStructure::Visual,
        )],
    )
    .unwrap();

    let (ns_hayro_img, ns_poppler_img) =
        render_both_at_144dpi(dir.path(), "no-subset-thai", &no_subset_pdf);
    let no_subset_path = dir.path().join("no-subset-thai.pdf");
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

    let parsed_no_subset = HayroPdf::new(Arc::new(no_subset_pdf.clone())).unwrap();
    let full_length1_present = parsed_no_subset.objects().into_iter().any(|obj| {
        matches!(obj, Object::Stream(s)
            if s.dict().get::<Number>(b"Length1").map(|n| n.as_i64())
                == i64::try_from(no_subset_thai.len()).ok())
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

    assert_hayro_poppler_raster_parity(
        "no-subset-thai",
        &ns_hayro_img,
        &ns_poppler_img,
        overlay_bbox,
        Some(TAN_EXPECTED_RGB),
        &neighbors,
    );
}

#[test]
fn poppler_verifies_unbalanced_graphics_state_isolation() {
    let dir = tempfile::tempdir().unwrap();
    let overlay_bbox = BoundingBox::new(30.0, 40.0, 380.0, 120.0);
    let source_mark = BoundingBox::new(44.0, 74.0, 264.0, 82.0);
    let neighbors = vec![
        BoundingBox::new(392.0, 60.0, 408.0, 96.0),
        BoundingBox::new(44.0, 142.0, 220.0, 152.0),
    ];
    let (mut leaked_doc, page_id, existing_content_id, _) =
        build_tan_source_doc_with_geometry([0, 0, 420, 220], None, 0, source_mark, &neighbors);
    let clean_src = leaked_doc.to_bytes().unwrap();

    // Append unbalanced ExtGState alpha + scaled CTM + tiny clip without closing `Q`,
    // proving `[q, existing, Q+overlay]` isolates our overlay stream.
    let gs_id = leaked_doc
        .add_object(PdfDict::from_iter([
            ("Type", PdfVal::name(b"ExtGState")),
            ("ca", PdfVal::Real(0.15)),
            ("CA", PdfVal::Real(0.15)),
        ]))
        .unwrap();
    let leak_stream_id = leaked_doc
        .add_object(PdfStream::new(
            PdfDict::new(),
            b"/GS1 gs\n2 0 0 2 50 50 cm\n0 0 12 12 re W n\n".to_vec(),
        ))
        .unwrap();
    let page_dict = leaked_doc.get_mut(page_id).unwrap().as_dict_mut().unwrap();
    page_dict.set(
        b"Contents",
        PdfVal::Array(vec![
            PdfVal::Ref(existing_content_id),
            PdfVal::Ref(leak_stream_id),
        ]),
    );
    page_dict.set(
        b"Resources",
        PdfVal::Dict(PdfDict::from_iter([(
            "ExtGState",
            PdfVal::Dict(PdfDict::from_iter([("GS1", PdfVal::Ref(gs_id))])),
        )])),
    );
    let leaked_src = leaked_doc.to_bytes().unwrap();

    let engine = PdfOverlay::new(OverlayOptions {
        text_color: TextColor::blue(),
        language: Some("en".to_string()),
        ..Default::default()
    });
    let overlays = [TranslationOverlay::from_typed(
        ValidRect::from_bbox(overlay_bbox).unwrap(),
        "Isolated overlay over unbalanced CTM/clip/alpha".to_string(),
        14.0,
        TextAlignment::Left,
        LineStructure::Visual,
    )];

    let clean_out = engine
        .apply_overlays(&clean_src, PageIndex::new(0), &overlays)
        .unwrap();
    let leaked_out = engine
        .apply_overlays(&leaked_src, PageIndex::new(0), &overlays)
        .unwrap();

    let (clean_hayro, clean_poppler) = render_both_at_144dpi(dir.path(), "state-clean", &clean_out);
    let (leaked_hayro, leaked_poppler) =
        render_both_at_144dpi(dir.path(), "state-leaked", &leaked_out);

    assert_images_pixel_exact("unbalanced-state-hayro", &clean_hayro, &leaked_hayro);
    assert_images_pixel_exact("unbalanced-state-poppler", &clean_poppler, &leaked_poppler);
    assert_hayro_poppler_raster_parity(
        "unbalanced-state-isolation",
        &leaked_hayro,
        &leaked_poppler,
        overlay_bbox,
        Some(TAN_EXPECTED_RGB),
        &neighbors,
    );
}

#[test]
fn poppler_verifies_objstm_xref_and_deep_inherited_page_tree() {
    let dir = tempfile::tempdir().unwrap();
    let engine = PdfOverlay::new(OverlayOptions {
        text_color: TextColor::blue(),
        language: Some("en".to_string()),
        ..Default::default()
    });

    // 1. PDF 1.5+ source stored with ObjStm + XRef stream.
    let overlay_bbox = BoundingBox::new(30.0, 40.0, 380.0, 120.0);
    let source_mark = BoundingBox::new(44.0, 74.0, 264.0, 82.0);
    let neighbors = vec![
        BoundingBox::new(392.0, 60.0, 408.0, 96.0),
        BoundingBox::new(44.0, 142.0, 220.0, 152.0),
    ];
    let (tan_content, _) =
        build_tan_source_content([0, 0, 420, 220], None, 0, source_mark, &neighbors);
    let objstm_src = build_objstm_xref_pdf([0, 0, 420, 220], tan_content.as_bytes());
    assert!(
        objstm_src.windows(7).any(|w| w == b"/ObjStm")
            && objstm_src.windows(5).any(|w| w == b"/XRef"),
        "expected ObjStm fixture to contain PDF 1.5+ /ObjStm and /XRef streams"
    );

    let objstm_text = "PDF 1.5 ObjStm and XRef stream parity";
    let objstm_out = engine
        .apply_overlays(
            &objstm_src,
            PageIndex::new(0),
            &[TranslationOverlay::from_typed(
                ValidRect::from_bbox(overlay_bbox).unwrap(),
                objstm_text.to_string(),
                14.0,
                TextAlignment::Left,
                LineStructure::Visual,
            )],
        )
        .unwrap();
    let combined_objstm = combine_pdfs(&[objstm_out.clone(), objstm_out]).unwrap();
    let combined_path = dir.path().join("objstm-combined.pdf");
    std::fs::write(&combined_path, &combined_objstm).unwrap();
    let combined_str = combined_path.to_str().unwrap();

    let combined_info = run_poppler("pdfinfo", &[combined_str]);
    assert!(
        combined_info
            .lines()
            .any(|line| line.starts_with("Pages:") && line.trim().ends_with('2')),
        "combined ObjStm pdfinfo failed:\n{combined_info}"
    );
    let combined_poppler_text = run_poppler("pdftotext", &[combined_str, "-"]);
    assert_eq!(
        combined_poppler_text.matches(objstm_text).count(),
        2,
        "expected both combined ObjStm pages in pdftotext:\n{combined_poppler_text}"
    );

    let (objstm_hayro, objstm_poppler) =
        render_both_at_144dpi(dir.path(), "objstm-single", &combined_objstm);
    assert_hayro_poppler_raster_parity(
        "objstm-xref",
        &objstm_hayro,
        &objstm_poppler,
        overlay_bbox,
        Some(TAN_EXPECTED_RGB),
        &neighbors,
    );

    // 2. Depth-2 inherited `/Pages` tree (`RootPages` -> `MidPages` -> `LeafPage`)
    // inheriting `/MediaBox`, `/CropBox`, `/Rotate 90`, and `/Resources`.
    let deep_overlay_bbox = BoundingBox::new(36.0, 44.0, 260.0, 84.0);
    let deep_source_mark = BoundingBox::new(44.0, 60.0, 230.0, 68.0);
    let deep_neighbors = [
        BoundingBox::new(280.0, 50.0, 296.0, 78.0),
        BoundingBox::new(44.0, 108.0, 200.0, 118.0),
    ];
    let visible = ValidRect::try_new(20.0, 30.0, 300.0, 410.0).unwrap();
    let geom = PageGeometry::new(visible, PageRotation::Deg90);
    let local = geom.local_box();
    let mat = geom.content_matrix();

    let mut deep_content = String::new();
    let _ = writeln!(deep_content, "q");
    let _ = writeln!(
        deep_content,
        "{} {} {} {} {} {} cm",
        mat[0], mat[1], mat[2], mat[3], mat[4], mat[5]
    );
    let _ = writeln!(
        deep_content,
        "{} {} {} rg",
        TAN_FILL_PDF[0], TAN_FILL_PDF[1], TAN_FILL_PDF[2]
    );
    let _ = writeln!(
        deep_content,
        "0 0 {} {} re f",
        local.width(),
        local.height()
    );
    let _ = writeln!(deep_content, "0.05 0.05 0.05 rg");
    write_local_rect(&mut deep_content, local.height(), deep_source_mark);
    for &neighbor in &deep_neighbors {
        write_local_rect(&mut deep_content, local.height(), neighbor);
    }
    let _ = writeln!(
        deep_content,
        "BT /F1 12 Tf 1 0 0 1 44 {} Tm (Inherited resource mark) Tj ET",
        local.height() - 150.0
    );
    let _ = writeln!(deep_content, "Q");

    let mut deep_doc = PdfDoc::new();
    let root_pages_id = deep_doc.alloc_id().unwrap();
    let mid_pages_id = deep_doc.alloc_id().unwrap();
    let font_id = deep_doc
        .add_object(PdfDict::from_iter([
            ("Type", PdfVal::name(b"Font")),
            ("Subtype", PdfVal::name(b"Type1")),
            ("BaseFont", PdfVal::name(b"Helvetica")),
        ]))
        .unwrap();
    let inherited_resources_id = deep_doc
        .add_object(PdfDict::from_iter([(
            "Font",
            PdfVal::Dict(PdfDict::from_iter([("F1", PdfVal::Ref(font_id))])),
        )]))
        .unwrap();
    let content_id = deep_doc
        .add_object(PdfStream::new(PdfDict::new(), deep_content.into_bytes()))
        .unwrap();
    let leaf_page_id = deep_doc
        .add_object(PdfDict::from_iter([
            ("Type", PdfVal::name(b"Page")),
            ("Parent", PdfVal::Ref(mid_pages_id)),
            ("Contents", PdfVal::Ref(content_id)),
        ]))
        .unwrap();
    deep_doc.insert_object(
        mid_pages_id,
        PdfDict::from_iter([
            ("Type", PdfVal::name(b"Pages")),
            ("Parent", PdfVal::Ref(root_pages_id)),
            ("Kids", PdfVal::Array(vec![PdfVal::Ref(leaf_page_id)])),
            ("Count", PdfVal::Int(1)),
            ("Rotate", PdfVal::Int(90)),
            ("Resources", PdfVal::Ref(inherited_resources_id)),
        ]),
    );
    deep_doc.insert_object(
        root_pages_id,
        PdfDict::from_iter([
            ("Type", PdfVal::name(b"Pages")),
            ("Kids", PdfVal::Array(vec![PdfVal::Ref(mid_pages_id)])),
            ("Count", PdfVal::Int(1)),
            (
                "MediaBox",
                PdfVal::Array(vec![0.into(), 0.into(), 320.into(), 440.into()]),
            ),
            (
                "CropBox",
                PdfVal::Array(vec![20.into(), 30.into(), 300.into(), 410.into()]),
            ),
        ]),
    );
    let catalog_id = deep_doc
        .add_object(PdfDict::from_iter([
            ("Type", PdfVal::name(b"Catalog")),
            ("Pages", PdfVal::Ref(root_pages_id)),
        ]))
        .unwrap();
    deep_doc.set_root(catalog_id);
    let deep_src = deep_doc.to_bytes().unwrap();

    let deep_text = "Deep inherited page tree";
    let deep_out = engine
        .apply_overlays(
            &deep_src,
            PageIndex::new(0),
            &[TranslationOverlay::from_typed(
                ValidRect::from_bbox(deep_overlay_bbox).unwrap(),
                deep_text.to_string(),
                14.0,
                TextAlignment::Left,
                LineStructure::Visual,
            )],
        )
        .unwrap();

    let (deep_hayro, deep_poppler) = render_both_at_144dpi(dir.path(), "deep-inherited", &deep_out);
    let deep_path = dir.path().join("deep-inherited.pdf");
    let deep_str = deep_path.to_str().unwrap();

    let deep_info = run_poppler("pdfinfo", &[deep_str]);
    assert_eq!(parse_pdfinfo_rotation(&deep_info), Some(90));
    let (dw, dh) = parse_pdfinfo_page_size(&deep_info).unwrap();
    assert!((dw - 280.0).abs() <= 0.5 && (dh - 380.0).abs() <= 0.5);
    assert_eq!(deep_poppler.dimensions(), (760, 560));

    let deep_poppler_text = run_poppler("pdftotext", &[deep_str, "-"]);
    assert!(
        deep_poppler_text.contains(deep_text)
            && deep_poppler_text.contains("Inherited resource mark"),
        "deep inherited pdftotext missed overlay or inherited source text:\n{deep_poppler_text}"
    );
    assert_hayro_poppler_raster_parity(
        "deep-inherited-tree",
        &deep_hayro,
        &deep_poppler,
        deep_overlay_bbox,
        Some(TAN_EXPECTED_RGB),
        &deep_neighbors,
    );
}

#[test]
fn poppler_verifies_mixed_combine_pdfs_and_fallback_original() {
    let dir = tempfile::tempdir().unwrap();
    let (tan_src, overlay_bbox, _) = build_tan_source_pdf_with_neighbors();
    let fixtures = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/fonts");

    // Page 0: subsetted Latin + Arabic.
    let page0 = PdfOverlay::new(OverlayOptions {
        text_color: TextColor::blue(),
        language: Some("ar".to_string()),
        ..Default::default()
    })
    .apply_overlays(
        &tan_src,
        PageIndex::new(0),
        &[TranslationOverlay::from_typed(
            ValidRect::from_bbox(overlay_bbox).unwrap(),
            "مَرْحَبًا Mixed Page 1".to_string(),
            16.0,
            TextAlignment::Right,
            LineStructure::Visual,
        )],
    )
    .unwrap();

    // Pages 1 & 2: full-embedded (`fsType & 0x0100`) Thai (must deduplicate to 1 FontFile2!).
    let thai_raw = std::fs::read(fixtures.join("NotoSansThai-Regular.ttf")).unwrap();
    let no_subset_thai = patch_os2_fs_type(&thai_raw, 0x0100);
    let mut thai_file = tempfile::NamedTempFile::new().unwrap();
    thai_file.write_all(&no_subset_thai).unwrap();
    let thai_cfg = AppConfig {
        target_lang: Lang::new("th"),
        font_packs: vec![FontPackConfig {
            kind: FontPackKind::NotoSansThai,
            path: thai_file.path().to_path_buf(),
        }],
        ..AppConfig::default()
    };
    let thai_registry = FontRegistry::from_config(&thai_cfg).unwrap();
    let thai_overlay = PdfOverlay::from_registry(
        OverlayOptions {
            text_color: TextColor::blue(),
            language: Some("th".to_string()),
            ..Default::default()
        },
        &thai_registry,
    );
    let page1 = thai_overlay
        .apply_overlays(
            &tan_src,
            PageIndex::new(0),
            &[TranslationOverlay::from_typed(
                ValidRect::from_bbox(overlay_bbox).unwrap(),
                "ภาษาไทย หน้าแรก".to_string(),
                18.0,
                TextAlignment::Left,
                LineStructure::Visual,
            )],
        )
        .unwrap();
    let page2 = thai_overlay
        .apply_overlays(
            &tan_src,
            PageIndex::new(0),
            &[TranslationOverlay::from_typed(
                ValidRect::from_bbox(overlay_bbox).unwrap(),
                "ภาษาไทย หน้าที่สอง".to_string(),
                18.0,
                TextAlignment::Left,
                LineStructure::Visual,
            )],
        )
        .unwrap();

    // Page 3: untranslated `FallbackOriginal` page via `extract_single_page_pdf`.
    let fallback_src = build_ordinary_type1_pdf(
        [0, 0, 420, 220],
        0,
        &[(
            b"BT /F1 16 Tf 1 0 0 1 40 120 Tm (Original fallback page 4) Tj ET\n",
            false,
        )],
        Vec::new(),
        None,
    );
    let page3 = extract_single_page_pdf(&fallback_src, PageIndex::new(0)).unwrap();

    let combined = combine_pdfs(&[page0, page1, page2, page3]).unwrap();
    let combined_path = dir.path().join("mixed-combined.pdf");
    std::fs::write(&combined_path, &combined).unwrap();
    let path_str = combined_path.to_str().unwrap();

    let info = run_poppler("pdfinfo", &[path_str]);
    assert!(
        info.lines()
            .any(|line| line.starts_with("Pages:") && line.trim().ends_with('4')),
        "mixed combined pdfinfo did not report 4 pages:\n{info}"
    );

    let fonts = run_poppler("pdffonts", &[path_str]);
    let rows = parse_pdffonts(&fonts);
    assert!(
        rows.iter().any(|r| has_iso_subset_prefix(&r.name)
            && r.name.ends_with("+NotoSerif-Regular")
            && r.sub == "yes"),
        "missing subsetted NotoSerif in mixed combined pdffonts:\n{fonts}"
    );
    assert!(
        rows.iter().any(|r| {
            has_iso_subset_prefix(&r.name)
                && r.name.ends_with("+NotoNaskhArabic-Regular")
                && r.sub == "yes"
        }),
        "missing subsetted NotoNaskhArabic in mixed combined pdffonts:\n{fonts}"
    );
    assert!(
        rows.iter().any(|r| {
            !has_iso_subset_prefix(&r.name)
                && r.name.starts_with("PDFTranslator-NotoSansThai-")
                && r.emb == "yes"
                && r.sub == "no"
                && r.uni == "yes"
        }),
        "missing full-embedded NotoSansThai in mixed combined pdffonts:\n{fonts}"
    );
    assert!(
        rows.iter().any(|r| r.name == "Helvetica"),
        "missing fallback original Helvetica font in mixed combined pdffonts:\n{fonts}"
    );

    // 1 Latin subset + 1 Arabic subset + 1 deduplicated full Thai FontFile2 = 3 FontFile2 streams.
    let parsed = HayroPdf::new(Arc::new(combined.clone())).unwrap();
    assert_eq!(
        font_file2_refs(&parsed).len(),
        3,
        "expected full-embedded Thai FontFile2 to deduplicate across pages 1 and 2"
    );

    let poppler_text = run_poppler("pdftotext", &[path_str, "-"]);
    assert!(!poppler_text.contains('\u{FFFD}'));
    for needle in [
        "Mixed Page 1",
        "ภาษาไทย หน้าแรก",
        "ภาษาไทย หน้าที่สอง",
        "Original fallback page 4",
    ] {
        assert!(
            poppler_text.contains(needle),
            "mixed combined pdftotext missed `{needle}`:\n{poppler_text}"
        );
    }

    let ppm_prefix = dir.path().join("ppm-mixed");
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
    let hayro_doc = PdfDocument::from_bytes(combined).unwrap();
    for page in 0..4u16 {
        let hayro_img = PageRenderer::with_scale(&hayro_doc, 2.0)
            .render_page_rgb(PageIndex::new(page))
            .unwrap();
        let poppler_img = image::open(dir.path().join(format!("ppm-mixed-{}.png", page + 1)))
            .unwrap()
            .to_rgb8();
        assert_eq!(
            hayro_img.dimensions(),
            poppler_img.dimensions(),
            "mixed combined page {page} raster dimensions diverged"
        );
        let (w, h) = hayro_img.dimensions();
        if page < 3 {
            assert_hayro_poppler_raster_parity(
                &format!("mixed-page-{page}"),
                &hayro_img,
                &poppler_img,
                overlay_bbox,
                Some(TAN_EXPECTED_RGB),
                &[],
            );
        } else {
            let full_region = [0, 0, w, h];
            let h_dark = count_dark_pixels(&hayro_img, full_region);
            let p_dark = count_dark_pixels(&poppler_img, full_region);
            assert!(
                h_dark > 200 && p_dark > 200,
                "fallback original page 3 failed to render text (hayro={h_dark}, poppler={p_dark})"
            );
        }
    }
}

#[test]
fn poppler_verifies_pixel_exact_subset_vs_full_ttf_raster_parity() {
    let dir = tempfile::tempdir().unwrap();
    let (src_bytes, overlay_bbox, _) = build_tan_source_pdf_with_neighbors();
    let fixtures = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/fonts");

    let cases = [
        (
            "thai",
            FontPackKind::NotoSansThai,
            "NotoSansThai-Regular.ttf",
            "th",
            "ภาษาไทย 2026",
        ),
        (
            "devanagari",
            FontPackKind::NotoSansDevanagari,
            "NotoSansDevanagari-Regular.ttf",
            "hi",
            "हिन्दी भाषा २०२६",
        ),
        (
            "cjk-sc",
            FontPackKind::NotoCjkSc,
            "NotoSansSC-Regular.ttf",
            "zh-CN",
            "中文汉字 2026",
        ),
    ];

    for (label, kind, file, lang, sample) in cases {
        let raw = std::fs::read(fixtures.join(file)).unwrap();
        let full_only_bytes = patch_os2_fs_type(&raw, 0x0100);
        let mut full_file = tempfile::NamedTempFile::new().unwrap();
        full_file.write_all(&full_only_bytes).unwrap();

        let render_mode = |mode_tag: &str, font_path: std::path::PathBuf, expect_sub: &str| {
            let cfg = AppConfig {
                target_lang: Lang::new(lang),
                font_packs: vec![FontPackConfig {
                    kind,
                    path: font_path,
                }],
                ..AppConfig::default()
            };
            let registry = FontRegistry::from_config(&cfg).unwrap();
            let pdf_bytes = PdfOverlay::from_registry(
                OverlayOptions {
                    text_color: TextColor::blue(),
                    language: Some(lang.to_string()),
                    ..Default::default()
                },
                &registry,
            )
            .apply_overlays(
                &src_bytes,
                PageIndex::new(0),
                &[TranslationOverlay::from_typed(
                    ValidRect::from_bbox(overlay_bbox).unwrap(),
                    sample.to_string(),
                    18.0,
                    TextAlignment::Left,
                    LineStructure::Visual,
                )],
            )
            .unwrap();

            let tag = format!("exact-{label}-{mode_tag}");
            let (hayro_img, poppler_img) = render_both_at_144dpi(dir.path(), &tag, &pdf_bytes);
            let pdf_path = dir.path().join(format!("{tag}.pdf"));
            let fonts = run_poppler("pdffonts", &[pdf_path.to_str().unwrap()]);
            let rows = parse_pdffonts(&fonts);
            let pack_row = rows
                .iter()
                .find(|r| r.name.contains("PDFTranslator-"))
                .unwrap_or_else(|| panic!("{tag}: missing pack font in pdffonts:\n{fonts}"));
            assert_eq!(
                pack_row.sub, expect_sub,
                "{tag}: expected sub={expect_sub} in pdffonts:\n{fonts}"
            );
            (hayro_img, poppler_img)
        };

        let (sub_hayro, sub_poppler) = render_mode("subset", fixtures.join(file), "yes");
        let (full_hayro, full_poppler) = render_mode("full", full_file.path().to_path_buf(), "no");

        assert_images_pixel_exact(
            &format!("{label}: subset vs full TTF in Poppler pdftoppm"),
            &sub_poppler,
            &full_poppler,
        );

        // hayro 0.9 applies skrifa light vertical autohinting (`HintOptions::auto()`),
        // which samples full `cmap` + `GSUB` blue zones on full fonts vs retained glyphs
        // on subsets; horizontal metrics stay exact while vertical snapping can shift <=1 px.
        assert_eq!(sub_hayro.dimensions(), full_hayro.dimensions());
        let (w, h) = sub_hayro.dimensions();
        let region = pt_box_to_px_region(overlay_bbox, 2.0, w, h, 8);
        let sub_ink = measure_blue_ink(&sub_hayro, region);
        let full_ink = measure_blue_ink(&full_hayro, region);
        let sb = sub_ink.bounds.expect("subset hayro ink");
        let fb = full_ink.bounds.expect("full hayro ink");
        assert_eq!(sb[0], fb[0], "{label}: hayro subset vs full min_x diverged");
        assert_eq!(sb[2], fb[2], "{label}: hayro subset vs full max_x diverged");
        assert!(
            sb[1].abs_diff(fb[1]) <= 1 && sb[3].abs_diff(fb[3]) <= 1,
            "{label}: hayro subset vs full vertical bounds diverged > 1 px ({sb:?} vs {fb:?})"
        );
        #[allow(clippy::cast_precision_loss)]
        let ratio =
            sub_ink.count.min(full_ink.count) as f64 / sub_ink.count.max(full_ink.count) as f64;
        assert!(
            ratio >= 0.95,
            "{label}: hayro subset vs full ink ratio {ratio:.3} < 0.95 ({} vs {})",
            sub_ink.count,
            full_ink.count
        );
    }
}

#[test]
fn poppler_verifies_indirect_contents_array_flattening() {
    let dir = tempfile::tempdir().unwrap();
    let overlay_bbox = BoundingBox::new(30.0, 40.0, 380.0, 120.0);
    let source_mark = BoundingBox::new(44.0, 74.0, 264.0, 82.0);
    let neighbors = [
        BoundingBox::new(392.0, 60.0, 408.0, 96.0),
        BoundingBox::new(44.0, 142.0, 220.0, 152.0),
    ];

    let mut part1 = String::new();
    let _ = writeln!(part1, "q");
    let _ = writeln!(
        part1,
        "{} {} {} rg",
        TAN_FILL_PDF[0], TAN_FILL_PDF[1], TAN_FILL_PDF[2]
    );
    let _ = writeln!(part1, "0 0 420 220 re f");
    let _ = writeln!(part1, "0.05 0.05 0.05 rg");
    write_local_rect(&mut part1, 220.0, source_mark);

    let mut part2 = String::new();
    for &neighbor in &neighbors {
        write_local_rect(&mut part2, 220.0, neighbor);
    }
    let _ = writeln!(part2, "Q");
    let _ = writeln!(part2, "2 0 0 2 50 50 cm");

    let mut doc = PdfDoc::new();
    let tree_id = doc.alloc_id().unwrap();
    let stream1_id = doc
        .add_object(PdfStream::new(PdfDict::new(), part1.into_bytes()))
        .unwrap();
    let stream2_id = doc
        .add_object(PdfStream::new(PdfDict::new(), part2.into_bytes()))
        .unwrap();
    let contents_array_id = doc
        .add_object(PdfVal::Array(vec![
            PdfVal::Ref(stream1_id),
            PdfVal::Ref(stream2_id),
        ]))
        .unwrap();
    let page_id = doc
        .add_object(PdfDict::from_iter([
            ("Type", PdfVal::name(b"Page")),
            ("Parent", PdfVal::Ref(tree_id)),
            ("Contents", PdfVal::Ref(contents_array_id)),
            ("Resources", PdfVal::Dict(PdfDict::new())),
            (
                "MediaBox",
                PdfVal::Array(vec![0.into(), 0.into(), 420.into(), 220.into()]),
            ),
        ]))
        .unwrap();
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
    let src_bytes = doc.to_bytes().unwrap();

    let text = "Flattened indirect contents array";
    let out_bytes = PdfOverlay::new(OverlayOptions {
        text_color: TextColor::blue(),
        language: Some("en".to_string()),
        ..Default::default()
    })
    .apply_overlays(
        &src_bytes,
        PageIndex::new(0),
        &[TranslationOverlay::from_typed(
            ValidRect::from_bbox(overlay_bbox).unwrap(),
            text.to_string(),
            14.0,
            TextAlignment::Left,
            LineStructure::Visual,
        )],
    )
    .unwrap();

    let parsed = HayroPdf::new(Arc::new(out_bytes.clone())).unwrap();
    let page = parsed.pages()[0].raw();
    let contents = page
        .get::<HayroArray<'_>>(b"Contents")
        .expect("flattened /Contents array");
    let raw_items: Vec<_> = contents.raw_iter().collect();
    assert_eq!(
        raw_items.len(),
        4,
        "expected flat [q, stream1, stream2, Q+overlay] array of 4 stream refs, got {}",
        raw_items.len()
    );
    for item in raw_items {
        let MaybeRef::Ref(obj_ref) = item else {
            panic!("expected indirect stream reference in flattened /Contents");
        };
        assert!(
            matches!(
                parsed
                    .xref()
                    .get::<Object<'_>>(ObjectIdentifier::from(obj_ref)),
                Some(Object::Stream(_))
            ),
            "every flattened /Contents element must resolve directly to a Stream, not nested Array"
        );
    }

    let (hayro_img, poppler_img) =
        render_both_at_144dpi(dir.path(), "indirect-contents-array", &out_bytes);
    let pdf_path = dir.path().join("indirect-contents-array.pdf");
    let poppler_text = run_poppler("pdftotext", &[pdf_path.to_str().unwrap(), "-"]);
    assert!(
        poppler_text.contains(text),
        "pdftotext missed `{text}` on flattened indirect /Contents:\n{poppler_text}"
    );
    assert_hayro_poppler_raster_parity(
        "indirect-contents-array",
        &hayro_img,
        &poppler_img,
        overlay_bbox,
        Some(TAN_EXPECTED_RGB),
        &neighbors,
    );
}

#[test]
fn poppler_verifies_combine_pdfs_preserves_inherited_page_attributes() {
    let dir = tempfile::tempdir().unwrap();

    let build_inherited_page =
        |rotate: i64, media_box: [i64; 4], crop_box: [i64; 4], label: &str| {
            let visible = normalized_box(crop_box)
                .intersect(normalized_box(media_box))
                .unwrap();
            let geom = PageGeometry::new(visible, PageRotation::try_from_degrees(rotate).unwrap());
            let local = geom.local_box();
            let mat = geom.content_matrix();
            let content = format!(
                "q\n{} {} {} {} {} {} cm\n\
             {} {} {} rg\n0 0 {} {} re f\n\
             0.05 0.05 0.05 rg\n\
             BT /F1 14 Tf 1 0 0 1 36 {} Tm ({label}) Tj ET\n\
             Q\n",
                mat[0],
                mat[1],
                mat[2],
                mat[3],
                mat[4],
                mat[5],
                TAN_FILL_PDF[0],
                TAN_FILL_PDF[1],
                TAN_FILL_PDF[2],
                local.width(),
                local.height(),
                local.height() - 60.0
            );

            let mut doc = PdfDoc::new();
            let root_pages_id = doc.alloc_id().unwrap();
            let mid_pages_id = doc.alloc_id().unwrap();
            let font_id = doc
                .add_object(PdfDict::from_iter([
                    ("Type", PdfVal::name(b"Font")),
                    ("Subtype", PdfVal::name(b"Type1")),
                    ("BaseFont", PdfVal::name(b"Helvetica")),
                ]))
                .unwrap();
            let resources_id = doc
                .add_object(PdfDict::from_iter([(
                    "Font",
                    PdfVal::Dict(PdfDict::from_iter([("F1", PdfVal::Ref(font_id))])),
                )]))
                .unwrap();
            let content_id = doc
                .add_object(PdfStream::new(PdfDict::new(), content.into_bytes()))
                .unwrap();
            let leaf_page_id = doc
                .add_object(PdfDict::from_iter([
                    ("Type", PdfVal::name(b"Page")),
                    ("Parent", PdfVal::Ref(mid_pages_id)),
                    ("Contents", PdfVal::Ref(content_id)),
                ]))
                .unwrap();
            doc.insert_object(
                mid_pages_id,
                PdfDict::from_iter([
                    ("Type", PdfVal::name(b"Pages")),
                    ("Parent", PdfVal::Ref(root_pages_id)),
                    ("Kids", PdfVal::Array(vec![PdfVal::Ref(leaf_page_id)])),
                    ("Count", PdfVal::Int(1)),
                    ("Rotate", PdfVal::Int(rotate)),
                    ("Resources", PdfVal::Ref(resources_id)),
                ]),
            );
            doc.insert_object(
                root_pages_id,
                PdfDict::from_iter([
                    ("Type", PdfVal::name(b"Pages")),
                    ("Kids", PdfVal::Array(vec![PdfVal::Ref(mid_pages_id)])),
                    ("Count", PdfVal::Int(1)),
                    (
                        "MediaBox",
                        PdfVal::Array(media_box.into_iter().map(PdfVal::Int).collect()),
                    ),
                    (
                        "CropBox",
                        PdfVal::Array(crop_box.into_iter().map(PdfVal::Int).collect()),
                    ),
                ]),
            );
            let catalog_id = doc
                .add_object(PdfDict::from_iter([
                    ("Type", PdfVal::name(b"Catalog")),
                    ("Pages", PdfVal::Ref(root_pages_id)),
                ]))
                .unwrap();
            doc.set_root(catalog_id);
            (doc.to_bytes().unwrap(), geom)
        };

    let (page_a, geom_a) =
        build_inherited_page(90, [0, 0, 320, 440], [20, 30, 300, 410], "Inherited Page A");
    let (page_b, geom_b) = build_inherited_page(
        270,
        [0, 0, 360, 280],
        [10, 20, 350, 260],
        "Inherited Page B",
    );
    let combined = combine_pdfs(&[page_a, page_b]).unwrap();

    let parsed = HayroPdf::new(Arc::new(combined.clone())).unwrap();
    assert_eq!(parsed.pages().len(), 2);
    for (idx, expected_rot) in [(0_usize, 90_i64), (1, 270)] {
        let raw = parsed.pages()[idx].raw();
        assert!(
            raw.contains_key(b"MediaBox"),
            "page {idx} missing materialized MediaBox"
        );
        assert!(
            raw.contains_key(b"CropBox"),
            "page {idx} missing materialized CropBox"
        );
        assert!(
            raw.get::<HayroDict<'_>>(b"Resources").is_some(),
            "page {idx} missing materialized Resources"
        );
        assert_eq!(
            raw.get::<Number>(b"Rotate").map(|n| n.as_i64()),
            Some(expected_rot),
            "page {idx} rotation mismatch"
        );
    }

    let pdf_path = dir.path().join("combine-inherited.pdf");
    std::fs::write(&pdf_path, &combined).unwrap();
    let path_str = pdf_path.to_str().unwrap();

    let info = run_poppler("pdfinfo", &[path_str]);
    assert!(
        info.lines()
            .any(|line| line.starts_with("Pages:") && line.trim().ends_with('2')),
        "pdfinfo did not report 2 pages:\n{info}"
    );
    let poppler_text = run_poppler("pdftotext", &[path_str, "-"]);
    assert!(
        poppler_text.contains("Inherited Page A") && poppler_text.contains("Inherited Page B"),
        "pdftotext missed inherited-resource text after combine_pdfs:\n{poppler_text}"
    );

    let ppm_prefix = dir.path().join("ppm-combine-inherited");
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
    let hayro_doc = PdfDocument::from_bytes(combined).unwrap();
    for (idx, geom) in [(0_u16, geom_a), (1_u16, geom_b)] {
        let hayro_img = PageRenderer::with_scale(&hayro_doc, 2.0)
            .render_page_rgb(PageIndex::new(idx))
            .unwrap();
        let poppler_img = image::open(
            dir.path()
                .join(format!("ppm-combine-inherited-{}.png", idx + 1)),
        )
        .unwrap()
        .to_rgb8();
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        let expected_dims = (
            (geom.local_box().width() * 2.0).round() as u32,
            (geom.local_box().height() * 2.0).round() as u32,
        );
        assert_eq!(hayro_img.dimensions(), expected_dims);
        assert_eq!(poppler_img.dimensions(), expected_dims);
        let (w, h) = hayro_img.dimensions();
        let h_dark = count_dark_pixels(&hayro_img, [0, 0, w, h]);
        let p_dark = count_dark_pixels(&poppler_img, [0, 0, w, h]);
        assert!(
            h_dark > 100 && p_dark > 100,
            "combined inherited page {idx} did not render text (hayro={h_dark}, poppler={p_dark})"
        );
    }
}
