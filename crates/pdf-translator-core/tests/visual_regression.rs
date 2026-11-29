#![allow(
    clippy::cast_possible_truncation,
    clippy::cast_precision_loss,
    clippy::cast_sign_loss,
    clippy::expect_used,
    clippy::format_push_string,
    clippy::panic,
    clippy::similar_names,
    clippy::unwrap_used
)]

use image::{ImageFormat, RgbaImage};
use lopdf::{Dictionary, Document as LoDocument, Object, Stream};
use pdf_translator_core::{
    BoundingBox, OverlayOptions, PageRenderer, PdfDocument, PdfOverlay, TextColor,
    pdf::{SourceLineStructure, TextAlignment, TranslationOverlay},
};
use serde::{Deserialize, Serialize};
use std::{fs, path::PathBuf};

const SCALE: f32 = 2.0;
const BOUNDS_TOLERANCE_PX: i32 = 2;
const PIXEL_COUNT_TOLERANCE_FRACTION: f32 = 0.02;
const RGB_TOLERANCE: i16 = 2;
const CHANNEL_TOLERANCE: u8 = 4;
const MAX_PAGE_CHANGED_PIXEL_FRACTION: f32 = 0.001;
const MAX_REGION_CHANGED_PIXEL_FRACTION: f32 = 0.005;
const REGION_MARGIN_POINTS: f32 = 10.0;

#[derive(Clone, Copy)]
enum FixtureBackground {
    Page,
    Uniform([f32; 3]),
    Illustrated,
}

#[derive(Clone, Copy)]
struct RegionSpec {
    name: &'static str,
    bbox: [f32; 4],
    scan_bottom: f32,
    text: &'static str,
    alignment: TextAlignment,
    background: FixtureBackground,
}

#[derive(Clone, Copy)]
struct PageSpec {
    rotation: i64,
    regions: &'static [RegionSpec],
}

const PAGE_ZERO_REGIONS: &[RegionSpec] = &[
    RegionSpec {
        name: "column-left",
        bbox: [10.0, 22.0, 98.0, 48.0],
        scan_bottom: 66.0,
        text: "Left aligned",
        alignment: TextAlignment::Left,
        background: FixtureBackground::Page,
    },
    RegionSpec {
        name: "column-center",
        bbox: [116.0, 22.0, 204.0, 48.0],
        scan_bottom: 66.0,
        text: "Centered",
        alignment: TextAlignment::Center,
        background: FixtureBackground::Page,
    },
    RegionSpec {
        name: "column-right",
        bbox: [222.0, 22.0, 310.0, 48.0],
        scan_bottom: 66.0,
        text: "Right",
        alignment: TextAlignment::Right,
        background: FixtureBackground::Page,
    },
    RegionSpec {
        name: "vertical-overflow",
        bbox: [10.0, 92.0, 145.0, 110.0],
        scan_bottom: 178.0,
        text: "A deliberately long translation wraps into several visible lines",
        alignment: TextAlignment::Left,
        background: FixtureBackground::Page,
    },
    RegionSpec {
        name: "colored-background",
        bbox: [170.0, 92.0, 310.0, 124.0],
        scan_bottom: 150.0,
        text: "Text over tan",
        alignment: TextAlignment::Center,
        background: FixtureBackground::Uniform([0.78, 0.66, 0.48]),
    },
    RegionSpec {
        name: "illustrated-fallback",
        bbox: [175.0, 174.0, 305.0, 204.0],
        scan_bottom: 218.0,
        text: "Safe white fallback",
        alignment: TextAlignment::Left,
        background: FixtureBackground::Illustrated,
    },
];
const ROTATED_90: &[RegionSpec] = &[RegionSpec {
    name: "rotation-90",
    bbox: [20.0, 28.0, 195.0, 58.0],
    scan_bottom: 82.0,
    text: "Ninety degrees",
    alignment: TextAlignment::Center,
    background: FixtureBackground::Page,
}];
const ROTATED_180: &[RegionSpec] = &[RegionSpec {
    name: "rotation-180",
    bbox: [28.0, 34.0, 220.0, 64.0],
    scan_bottom: 88.0,
    text: "One eighty",
    alignment: TextAlignment::Right,
    background: FixtureBackground::Page,
}];
const ROTATED_270: &[RegionSpec] = &[RegionSpec {
    name: "rotation-270",
    bbox: [20.0, 28.0, 195.0, 58.0],
    scan_bottom: 82.0,
    text: "Two seventy",
    alignment: TextAlignment::Left,
    background: FixtureBackground::Page,
}];
const PAGES: &[PageSpec] = &[
    PageSpec {
        rotation: 0,
        regions: PAGE_ZERO_REGIONS,
    },
    PageSpec {
        rotation: 90,
        regions: ROTATED_90,
    },
    PageSpec {
        rotation: 180,
        regions: ROTATED_180,
    },
    PageSpec {
        rotation: 270,
        regions: ROTATED_270,
    },
];
const HORIZONTAL_NEIGHBOR_MARKS: &[[f32; 4]] =
    &[[102.0, 30.0, 112.0, 34.0], [208.0, 30.0, 218.0, 34.0]];

#[derive(Debug, Serialize, Deserialize, PartialEq)]
struct Golden {
    dpi: u32,
    pages: Vec<PageGolden>,
}

#[derive(Debug, Serialize, Deserialize, PartialEq)]
struct PageGolden {
    page: usize,
    width: u32,
    height: u32,
    regions: Vec<RegionGolden>,
}

#[derive(Debug, Serialize, Deserialize, PartialEq)]
struct RegionGolden {
    name: String,
    ink_bounds: [i32; 4],
    ink_pixels: u32,
    background_rgb: Option<[u8; 3]>,
}

#[test]
fn translation_overlay_visual_regression() {
    let fixture = synthetic_pdf();
    let source_document =
        PdfDocument::from_bytes(fixture.clone()).expect("synthetic source PDF should reopen");
    let mut actual = Golden {
        dpi: 144,
        pages: Vec::new(),
    };
    let mut rendered_pages = Vec::new();

    for (page_num, page_spec) in PAGES.iter().enumerate() {
        let overlays = page_spec
            .regions
            .iter()
            .map(|region| TranslationOverlay {
                bbox: bbox(region.bbox),
                translated: region.text.to_string(),
                font_size: 12.0,
                alignment: region.alignment,
                source_line_bboxes: Vec::new(),
                source_line_structure: SourceLineStructure::Visual,
            })
            .collect::<Vec<_>>();
        let page_index = source_document
            .page_index(page_num)
            .expect("synthetic page index should be valid");
        let output = PdfOverlay::new(OverlayOptions {
            text_color: TextColor::blue(),
            ..OverlayOptions::default()
        })
        .apply_overlays(&fixture, page_index, &overlays)
        .expect("synthetic overlay should render");
        let output = PdfDocument::from_bytes(output).expect("overlay PDF should reopen");
        let image = PageRenderer::with_scale(&output, SCALE)
            .render_page(output.page_index(0).expect("overlay page 0 should exist"))
            .expect("MuPDF should rasterize overlay");
        let source_image = PageRenderer::with_scale(&source_document, SCALE)
            .render_page(page_index)
            .expect("MuPDF should rasterize synthetic source");
        assert_source_masking(page_num, page_spec, &source_image, &image);

        let regions = page_spec
            .regions
            .iter()
            .map(|region| measure_region(&image, region))
            .collect();
        actual.pages.push(PageGolden {
            page: page_num,
            width: image.width(),
            height: image.height(),
            regions,
        });
        rendered_pages.push(image);
    }

    let golden_path = golden_path();
    if std::env::var_os("PDF_TRANSLATOR_UPDATE_GOLDENS").is_some() {
        let json = serde_json::to_string_pretty(&actual).expect("golden metrics should serialize");
        fs::write(&golden_path, format!("{json}\n")).expect("golden metrics should be writable");
        for (page_num, image) in rendered_pages.iter().enumerate() {
            image
                .save_with_format(golden_image_path(page_num), ImageFormat::Png)
                .expect("golden PNG should be writable");
        }
        return;
    }

    let expected: Golden = serde_json::from_slice(
        &fs::read(&golden_path).expect("golden missing; run ./scripts/visual-regression --update"),
    )
    .expect("golden JSON should parse");
    compare_goldens(&expected, &actual);
    for (page_num, (page_spec, actual_image)) in PAGES.iter().zip(&rendered_pages).enumerate() {
        let bytes = fs::read(golden_image_path(page_num))
            .expect("golden PNG missing; run ./scripts/visual-regression --update");
        let expected_image = image::load_from_memory_with_format(&bytes, ImageFormat::Png)
            .expect("golden PNG should decode")
            .into_rgba8();
        compare_page_pixels(page_num, page_spec, &expected_image, actual_image);
    }
}

#[test]
fn pixel_oracle_rejects_visible_cover_damage() {
    let expected = RgbaImage::from_pixel(40, 40, image::Rgba([255, 255, 255, 255]));
    let mut damaged = expected.clone();
    for y in 12..22 {
        for x in 12..22 {
            damaged.put_pixel(x, y, image::Rgba([0, 0, 0, 255]));
        }
    }
    let result = compare_pixel_area(
        "synthetic cover damage",
        &expected,
        &damaged,
        PixelArea {
            x0: 0,
            y0: 0,
            x1: 40,
            y1: 40,
        },
        MAX_REGION_CHANGED_PIXEL_FRACTION,
    );
    assert!(result.is_err(), "pixel oracle accepted a damaged cover");
}

const fn bbox(value: [f32; 4]) -> BoundingBox {
    BoundingBox {
        x0: value[0],
        y0: value[1],
        x1: value[2],
        y1: value[3],
    }
}

fn golden_path() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/visual/overlay-metrics.json")
}

fn golden_image_path(page_num: usize) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join(format!("tests/fixtures/visual/overlay-page-{page_num}.png"))
}

fn measure_region(image: &RgbaImage, region: &RegionSpec) -> RegionGolden {
    let x0 = (region.bbox[0] * SCALE).floor().max(0.0) as u32;
    let y0 = ((region.bbox[1] - 4.0) * SCALE).floor().max(0.0) as u32;
    let x1 = (region.bbox[2] * SCALE).ceil().min(image.width() as f32) as u32;
    let y1 = (region.scan_bottom * SCALE)
        .ceil()
        .min(image.height() as f32) as u32;
    let mut bounds = [i32::MAX, i32::MAX, i32::MIN, i32::MIN];
    let mut ink_pixels = 0_u32;

    for y in y0..y1 {
        for x in x0..x1 {
            let pixel = image.get_pixel(x, y).0;
            if is_translation_blue(pixel) {
                let x = i32::try_from(x).unwrap();
                let y = i32::try_from(y).unwrap();
                bounds = [
                    bounds[0].min(x),
                    bounds[1].min(y),
                    bounds[2].max(x),
                    bounds[3].max(y),
                ];
                ink_pixels += 1;
            }
        }
    }
    assert!(
        ink_pixels > 0,
        "{} produced no blue translation pixels",
        region.name
    );

    let background_rgb = match region.background {
        FixtureBackground::Page => None,
        FixtureBackground::Uniform(expected) => {
            let actual = background_probe(image, region);
            let expected = expected.map(|channel| (channel * 255.0) as u8);
            assert_rgb_close(region.name, expected, actual);
            Some(actual)
        }
        FixtureBackground::Illustrated => {
            let actual = background_probe(image, region);
            assert_rgb_close(region.name, [255, 255, 255], actual);
            Some(actual)
        }
    };
    RegionGolden {
        name: region.name.to_string(),
        ink_bounds: bounds,
        ink_pixels,
        background_rgb,
    }
}

fn background_probe(image: &RgbaImage, region: &RegionSpec) -> [u8; 3] {
    let x = ((region.bbox[2] - 4.0) * SCALE) as u32;
    let y = ((region.bbox[3] - 4.0) * SCALE) as u32;
    let pixel = image.get_pixel(x, y).0;
    [pixel[0], pixel[1], pixel[2]]
}

fn assert_rgb_close(name: &str, expected: [u8; 3], actual: [u8; 3]) {
    for (expected_channel, actual_channel) in expected.into_iter().zip(actual) {
        assert!(
            (i16::from(expected_channel) - i16::from(actual_channel)).abs() <= RGB_TOLERANCE,
            "{name} cover color changed: expected {expected:?}, actual {actual:?}"
        );
    }
}

#[derive(Clone, Copy)]
struct PixelArea {
    x0: u32,
    y0: u32,
    x1: u32,
    y1: u32,
}

fn assert_source_masking(
    page_num: usize,
    page_spec: &PageSpec,
    source: &RgbaImage,
    translated: &RgbaImage,
) {
    for region in page_spec.regions {
        let area = point_area(region.bbox, source);
        let source_ink = count_dark_pixels(source, area);
        let translated_ink = count_dark_pixels(translated, area);
        assert!(
            source_ink >= 100,
            "{} fixture lacks source-like ink: {source_ink} dark pixels",
            region.name
        );
        assert_eq!(
            translated_ink, 0,
            "{} left {translated_ink} source-like dark pixels under its cover",
            region.name
        );
        for (position, mark) in vertical_neighbor_marks(region).into_iter().enumerate() {
            assert_neighbor_preserved(
                &format!("{} vertical neighbor {position}", region.name),
                mark,
                source,
                translated,
            );
        }
    }
    if page_num == 0 {
        for (index, mark) in HORIZONTAL_NEIGHBOR_MARKS.iter().copied().enumerate() {
            assert_neighbor_preserved(
                &format!("horizontal column neighbor {index}"),
                mark,
                source,
                translated,
            );
        }
    }
}

fn vertical_neighbor_marks(region: &RegionSpec) -> [[f32; 4]; 2] {
    let x0 = region.bbox[2] - 8.0;
    let x1 = region.bbox[2] - 4.0;
    [
        [x0, region.bbox[1] - 8.0, x1, region.bbox[1] - 4.0],
        [x0, region.bbox[3] + 4.0, x1, region.bbox[3] + 8.0],
    ]
}

fn assert_neighbor_preserved(
    label: &str,
    mark: [f32; 4],
    source: &RgbaImage,
    translated: &RgbaImage,
) {
    let area = point_area(mark, source);
    let source_ink = count_dark_pixels(source, area);
    let translated_ink = count_dark_pixels(translated, area);
    assert!(source_ink > 0, "{label} is absent");
    assert!(
        translated_ink * 10 >= source_ink * 9,
        "{label} was damaged: source {source_ink}, translated {translated_ink}"
    );
}

fn point_area(points: [f32; 4], image: &RgbaImage) -> PixelArea {
    PixelArea {
        x0: (points[0] * SCALE).floor().max(0.0) as u32,
        y0: (points[1] * SCALE).floor().max(0.0) as u32,
        x1: (points[2] * SCALE).ceil().min(image.width() as f32) as u32,
        y1: (points[3] * SCALE).ceil().min(image.height() as f32) as u32,
    }
}

fn count_dark_pixels(image: &RgbaImage, area: PixelArea) -> u64 {
    let mut count = 0_u64;
    for y in area.y0..area.y1 {
        for x in area.x0..area.x1 {
            let [red, green, blue, _alpha] = image.get_pixel(x, y).0;
            if red < 80 && green < 80 && blue < 80 {
                count += 1;
            }
        }
    }
    count
}

fn compare_page_pixels(
    page_num: usize,
    page_spec: &PageSpec,
    expected: &RgbaImage,
    actual: &RgbaImage,
) {
    assert_eq!(
        expected.dimensions(),
        actual.dimensions(),
        "page {page_num} golden dimensions changed"
    );
    compare_pixel_area(
        &format!("page {page_num} full raster"),
        expected,
        actual,
        PixelArea {
            x0: 0,
            y0: 0,
            x1: actual.width(),
            y1: actual.height(),
        },
        MAX_PAGE_CHANGED_PIXEL_FRACTION,
    )
    .unwrap_or_else(|error| panic!("{error}"));
    for region in page_spec.regions {
        let area = PixelArea {
            x0: ((region.bbox[0] - REGION_MARGIN_POINTS) * SCALE)
                .floor()
                .max(0.0) as u32,
            y0: ((region.bbox[1] - REGION_MARGIN_POINTS) * SCALE)
                .floor()
                .max(0.0) as u32,
            x1: ((region.bbox[2] + REGION_MARGIN_POINTS) * SCALE)
                .ceil()
                .min(actual.width() as f32) as u32,
            y1: ((region.scan_bottom + REGION_MARGIN_POINTS) * SCALE)
                .ceil()
                .min(actual.height() as f32) as u32,
        };
        compare_pixel_area(
            &format!("page {page_num} region {}", region.name),
            expected,
            actual,
            area,
            MAX_REGION_CHANGED_PIXEL_FRACTION,
        )
        .unwrap_or_else(|error| panic!("{error}"));
    }
}

fn compare_pixel_area(
    label: &str,
    expected: &RgbaImage,
    actual: &RgbaImage,
    area: PixelArea,
    allowed_fraction: f32,
) -> std::result::Result<(), String> {
    let area_pixels = u64::from(area.x1 - area.x0) * u64::from(area.y1 - area.y0);
    let allowed_changed = ((area_pixels as f32 * allowed_fraction).ceil() as u64).max(8);
    let mut changed = 0_u64;
    let mut maximum_delta = 0_u8;
    let mut first_change = None;
    for y in area.y0..area.y1 {
        for x in area.x0..area.x1 {
            let expected_pixel = expected.get_pixel(x, y).0;
            let actual_pixel = actual.get_pixel(x, y).0;
            let delta = expected_pixel
                .into_iter()
                .zip(actual_pixel)
                .map(|(expected, actual)| expected.abs_diff(actual))
                .max()
                .unwrap_or(0);
            maximum_delta = maximum_delta.max(delta);
            if delta > CHANNEL_TOLERANCE {
                changed += 1;
                first_change.get_or_insert((x, y, expected_pixel, actual_pixel));
            }
        }
    }
    if changed > allowed_changed {
        return Err(format!(
            "{label} changed {changed}/{area_pixels} pixels (allowed {allowed_changed}, channel tolerance {CHANNEL_TOLERANCE}); max delta {maximum_delta}, first change {first_change:?}"
        ));
    }
    Ok(())
}

fn is_translation_blue(pixel: [u8; 4]) -> bool {
    i16::from(pixel[2]) > 100
        && i16::from(pixel[2]) - i16::from(pixel[0]) > 45
        && i16::from(pixel[2]) - i16::from(pixel[1]) > 45
}

fn compare_goldens(expected: &Golden, actual: &Golden) {
    assert_eq!(expected.dpi, actual.dpi);
    assert_eq!(expected.pages.len(), actual.pages.len());
    for (expected_page, actual_page) in expected.pages.iter().zip(&actual.pages) {
        assert_eq!(
            (
                expected_page.page,
                expected_page.width,
                expected_page.height
            ),
            (actual_page.page, actual_page.width, actual_page.height)
        );
        assert_eq!(expected_page.regions.len(), actual_page.regions.len());
        for (expected_region, actual_region) in
            expected_page.regions.iter().zip(&actual_page.regions)
        {
            assert_eq!(expected_region.name, actual_region.name);
            for (expected_bound, actual_bound) in expected_region
                .ink_bounds
                .iter()
                .zip(actual_region.ink_bounds)
            {
                assert!(
                    (expected_bound - actual_bound).abs() <= BOUNDS_TOLERANCE_PX,
                    "{} ink bounds changed: expected {:?}, actual {:?}",
                    expected_region.name,
                    expected_region.ink_bounds,
                    actual_region.ink_bounds
                );
            }
            let allowed_pixels = ((expected_region.ink_pixels as f32
                * PIXEL_COUNT_TOLERANCE_FRACTION)
                .ceil() as i64)
                .max(8);
            assert!(
                (i64::from(expected_region.ink_pixels) - i64::from(actual_region.ink_pixels)).abs()
                    <= allowed_pixels,
                "{} ink pixel count changed: expected {}, actual {} (tolerance {})",
                expected_region.name,
                expected_region.ink_pixels,
                actual_region.ink_pixels,
                allowed_pixels
            );
            match (expected_region.background_rgb, actual_region.background_rgb) {
                (Some(expected_rgb), Some(actual_rgb)) => {
                    for (expected_channel, actual_channel) in
                        expected_rgb.into_iter().zip(actual_rgb)
                    {
                        assert!(
                            (i16::from(expected_channel) - i16::from(actual_channel)).abs()
                                <= RGB_TOLERANCE,
                            "{} background changed: expected {:?}, actual {:?}",
                            expected_region.name,
                            expected_rgb,
                            actual_rgb
                        );
                    }
                }
                (None, None) => {}
                _ => panic!("{} background probe contract changed", expected_region.name),
            }
        }
    }
}

fn synthetic_pdf() -> Vec<u8> {
    let mut doc = LoDocument::with_version("1.7");
    let pages_id = doc.new_object_id();
    let mut page_ids = Vec::new();

    for page in PAGES {
        let local_size = if matches!(page.rotation, 90 | 270) {
            [220.0, 320.0]
        } else {
            [320.0, 220.0]
        };
        let content = fixture_content(page, local_size);
        let content_id = doc.add_object(Stream::new(Dictionary::new(), content.into_bytes()));
        let page_id = doc.add_object(Dictionary::from_iter([
            ("Type", Object::Name(b"Page".to_vec())),
            ("Parent", Object::Reference(pages_id)),
            (
                "MediaBox",
                Object::Array(vec![0.into(), 0.into(), 360.into(), 280.into()]),
            ),
            (
                "CropBox",
                Object::Array(vec![20.into(), 30.into(), 340.into(), 250.into()]),
            ),
            ("Rotate", Object::Integer(page.rotation)),
            ("Resources", Object::Dictionary(Dictionary::new())),
            ("Contents", Object::Reference(content_id)),
        ]));
        page_ids.push(page_id);
    }

    doc.objects.insert(
        pages_id,
        Object::Dictionary(Dictionary::from_iter([
            ("Type", Object::Name(b"Pages".to_vec())),
            (
                "Kids",
                Object::Array(page_ids.iter().copied().map(Object::Reference).collect()),
            ),
            (
                "Count",
                Object::Integer(
                    i64::try_from(page_ids.len()).expect("fixture page count fits i64"),
                ),
            ),
        ])),
    );
    let catalog_id = doc.add_object(Dictionary::from_iter([
        ("Type", Object::Name(b"Catalog".to_vec())),
        ("Pages", Object::Reference(pages_id)),
    ]));
    doc.trailer.set("Root", Object::Reference(catalog_id));
    let mut bytes = Vec::new();
    doc.save_to(&mut bytes).expect("synthetic PDF should save");
    bytes
}

fn fixture_content(page: &PageSpec, local_size: [f32; 2]) -> String {
    let matrix = match page.rotation {
        0 => [1.0, 0.0, 0.0, 1.0, 20.0, 30.0],
        90 => [0.0, 1.0, -1.0, 0.0, 340.0, 30.0],
        180 => [-1.0, 0.0, 0.0, -1.0, 340.0, 250.0],
        270 => [0.0, -1.0, 1.0, 0.0, 20.0, 250.0],
        _ => unreachable!(),
    };
    let mut content = format!(
        "q\n{} {} {} {} {} {} cm\n0.90 0.93 0.95 rg\n0 0 {} {} re f\n",
        matrix[0],
        matrix[1],
        matrix[2],
        matrix[3],
        matrix[4],
        matrix[5],
        local_size[0],
        local_size[1]
    );
    for region in page.regions {
        match region.background {
            FixtureBackground::Page => {}
            FixtureBackground::Uniform([red, green, blue]) => {
                let padding = 8.0;
                let x = region.bbox[0] - padding;
                let width = region.bbox[2] - region.bbox[0] + padding * 2.0;
                let height = region.bbox[3] - region.bbox[1] + padding * 2.0;
                let y = local_size[1] - region.bbox[3] - padding;
                content.push_str(&format!(
                    "{red} {green} {blue} rg\n{x} {y} {width} {height} re f\n"
                ));
            }
            FixtureBackground::Illustrated => {
                append_illustrated_background(&mut content, region, local_size[1]);
            }
        }
    }
    for region in page.regions {
        let width = region.bbox[2] - region.bbox[0];
        append_dark_mark(
            &mut content,
            [
                region.bbox[0] + 4.0,
                region.bbox[1] + 6.0,
                region.bbox[2] - 4.0,
                region.bbox[1] + 8.0,
            ],
            local_size[1],
        );
        append_dark_mark(
            &mut content,
            [
                region.bbox[0] + 4.0,
                region.bbox[1] + 12.0,
                width.mul_add(0.65, region.bbox[0]),
                region.bbox[1] + 14.0,
            ],
            local_size[1],
        );
        for mark in vertical_neighbor_marks(region) {
            append_dark_mark(&mut content, mark, local_size[1]);
        }
    }
    if page.rotation == 0 {
        for mark in HORIZONTAL_NEIGHBOR_MARKS {
            append_dark_mark(&mut content, *mark, local_size[1]);
        }
    }
    content.push_str("Q\n");
    content
}

fn append_dark_mark(content: &mut String, mark: [f32; 4], local_height: f32) {
    let x = mark[0];
    let y = local_height - mark[3];
    let width = mark[2] - mark[0];
    let height = mark[3] - mark[1];
    content.push_str(&format!(
        "0.08 0.08 0.08 rg\n{x} {y} {width} {height} re f\n"
    ));
}

fn append_illustrated_background(content: &mut String, region: &RegionSpec, local_height: f32) {
    let padding = 8.0;
    let cell = 4.0;
    let x0 = region.bbox[0] - padding;
    let y0 = local_height - region.bbox[3] - padding;
    let width = region.bbox[2] - region.bbox[0] + padding * 2.0;
    let height = region.bbox[3] - region.bbox[1] + padding * 2.0;
    let columns = (width / cell).ceil() as i32;
    let rows = (height / cell).ceil() as i32;
    for row in 0..rows {
        for column in 0..columns {
            let x = (column as f32).mul_add(cell, x0);
            let y = (row as f32).mul_add(cell, y0);
            let cell_width = (x0 + width - x).min(cell);
            let cell_height = (y0 + height - y).min(cell);
            let color = if (row + column) % 2 == 0 {
                "0.88 0.22 0.08"
            } else {
                "0.08 0.62 0.22"
            };
            content.push_str(&format!(
                "{color} rg\n{x} {y} {cell_width} {cell_height} re f\n"
            ));
        }
    }
}
