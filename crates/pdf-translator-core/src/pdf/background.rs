use std::sync::Arc;
use std::time::Instant;

use hayro_syntax::page::Page;
use tracing::info_span;

use super::document::{PdfDocument, parse_unencrypted_pdf};
use super::geometry::ValidRect;
use super::page_index::PageIndex;
use super::render::{PageSize, render_hayro_page_rgb_sized};
use crate::error::{Error, Result};

const SAMPLE_RING_POINTS: f32 = 3.0;
const MAX_BACKGROUND_PIXELS: u64 = 4_000_000;
const MAX_BACKGROUND_DIMENSION: f32 = 4_096.0;
const MAX_BACKGROUND_PIXELS_F64: f64 = 4_000_000.0;
const MIN_SAMPLES: usize = 8;
const INLIER_DISTANCE: u8 = 24;
const MAX_P90_DEVIATION: u8 = 12;
const MIN_INLIER_PERCENT: usize = 75;
const WHITE: [f32; 3] = [1.0, 1.0, 1.0];

// Strictly below 4 pt so clean neighbor marks separated by >= 4 pt are never
// encroached upon by ink-aware cover expansion.
pub(super) const MAX_INK_EXPAND_PT: f32 = 3.0;
const INK_LUMA_DROP: u32 = 24;
const INK_CHROMA_DISTANCE: u8 = 44;
const MAX_DIACRITIC_GAP_PT: f32 = 1.5;
const EXPAND_CLEARANCE_PT: f32 = 0.75;

#[derive(Debug, Clone, Copy)]
pub(super) struct ExpandLimits {
    pub left: f32,
    pub right: f32,
    pub top: f32,
    pub bottom: f32,
}

#[derive(Debug, Clone, Copy)]
struct RingStrips {
    strips: [(i32, i32, i32, i32); 4],
}

impl RingStrips {
    fn from_bounds(outer: (i32, i32, i32, i32), inner: (i32, i32, i32, i32)) -> Self {
        let (x_start, x_end, y_start, y_end) = outer;
        let (left, right, top, bottom) = inner;
        let band_top = top.clamp(y_start, y_end);
        let band_bottom = bottom.clamp(y_start, y_end);
        let band_left = left.clamp(x_start, x_end);
        let band_right = right.clamp(x_start, x_end);
        Self {
            strips: [
                (x_start, x_end, y_start, band_top),
                (x_start, x_end, band_bottom, y_end),
                (x_start, band_left, band_top, band_bottom),
                (band_right, x_end, band_top, band_bottom),
            ],
        }
    }

    #[inline]
    fn for_each_pixel(self, width: usize, rgb: &[u8], mut f: impl FnMut([u8; 3])) {
        for (x0, x1, y0, y1) in self.strips {
            if x0 >= x1 || y0 >= y1 {
                continue;
            }
            #[allow(clippy::cast_sign_loss)]
            let (x0_u, x1_u, y0_u, y1_u) = (x0 as usize, x1 as usize, y0 as usize, y1 as usize);
            for y in y0_u..y1_u {
                let row_start = (y * width + x0_u) * 3;
                let row_end = (y * width + x1_u) * 3;
                for px in rgb[row_start..row_end].chunks_exact(3) {
                    f([px[0], px[1], px[2]]);
                }
            }
        }
    }
}

pub struct PageBackground {
    width: u32,
    height: u32,
    rgb: Vec<u8>,
    scale: f32,
}

impl PageBackground {
    pub fn render_from_doc(doc: &PdfDocument, page_index: PageIndex) -> Result<Self> {
        let validated = doc.page_index(page_index.as_usize())?;
        let page = doc.hayro_page(validated)?;
        Self::render_from_hayro_page(page, validated)
    }

    pub fn render(pdf_bytes: &[u8], page_index: PageIndex) -> Result<Self> {
        let page_num = page_index.as_usize();
        let pdf = parse_unencrypted_pdf(Arc::new(pdf_bytes.to_vec())).map_err(|error| {
            Error::PdfRender {
                page: page_num,
                reason: format!("Failed to open page for background sampling: {error}"),
            }
        })?;
        let page = pdf.pages().get(page_num).ok_or_else(|| Error::PdfRender {
            page: page_num,
            reason: "Background sampling page index out of bounds".to_string(),
        })?;
        Self::render_from_hayro_page(page, page_index)
    }

    fn render_from_hayro_page(page: &Page<'_>, page_index: PageIndex) -> Result<Self> {
        let page_num = page_index.as_usize();
        let span = info_span!(
            "bg_sample",
            page = page_num,
            width = tracing::field::Empty,
            height = tracing::field::Empty,
            duration_ms = tracing::field::Empty,
        );
        let _guard = span.enter();
        let started = Instant::now();

        let (page_width, page_height) = page.render_dimensions();
        let scale = raster_scale(page_width, page_height)?;

        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        let width = (f64::from(page_width) * f64::from(scale))
            .round()
            .clamp(1.0, f64::from(MAX_BACKGROUND_DIMENSION)) as u32;
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        let height = (f64::from(page_height) * f64::from(scale))
            .round()
            .clamp(1.0, f64::from(MAX_BACKGROUND_DIMENSION)) as u32;

        let pixel_count_u64 = u64::from(width) * u64::from(height);
        if pixel_count_u64 > MAX_BACKGROUND_PIXELS {
            return Err(Error::PdfRender {
                page: page_num,
                reason: "Background raster exceeded its pixel cap".to_string(),
            });
        }

        let image = render_hayro_page_rgb_sized(page, scale, PageSize { width, height }, page_num)?;
        let rgb = image.into_raw();

        span.record("width", width);
        span.record("height", height);
        span.record("duration_ms", started.elapsed().as_secs_f64() * 1_000.0);
        Ok(Self {
            width,
            height,
            rgb,
            scale,
        })
    }

    pub fn cover_rgb(&self, bbox: ValidRect) -> [f32; 3] {
        self.confident_cover_rgb_u8(bbox)
            .map_or(WHITE, |color| color.map(|ch| f32::from(ch) / 255.0))
    }

    pub(super) fn resolve_cover_with_ink(
        &self,
        bbox: ValidRect,
        limits: ExpandLimits,
        page_width: f32,
        page_height: f32,
    ) -> (ValidRect, [f32; 3]) {
        if self.scale <= 0.0 || !self.scale.is_finite() {
            return (bbox, WHITE);
        }
        let Some(bg) = self.confident_cover_rgb_u8(bbox) else {
            return (bbox, WHITE);
        };
        let expanded = self.expand_with_bg(bbox, limits, bg);
        if expanded == bbox {
            return (bbox, bg.map(|ch| f32::from(ch) / 255.0));
        }
        let clipped = expanded.clip_to(page_width, page_height).unwrap_or(bbox);
        let fill_rgb = if clipped == bbox {
            bg.map(|ch| f32::from(ch) / 255.0)
        } else {
            self.cover_rgb(clipped)
        };
        (clipped, fill_rgb)
    }

    #[allow(
        clippy::cast_possible_truncation,
        clippy::cast_possible_wrap,
        clippy::cast_sign_loss
    )] // Coordinates are clamped to raster bounds before slicing.
    fn confident_cover_rgb_u8(&self, bbox: ValidRect) -> Option<[u8; 3]> {
        let left = (bbox.x0() * self.scale).floor() as i32;
        let top = (bbox.y0() * self.scale).floor() as i32;
        let right = (bbox.x1() * self.scale).ceil() as i32;
        let bottom = (bbox.y1() * self.scale).ceil() as i32;
        let ring = (SAMPLE_RING_POINTS * self.scale).ceil().max(1.0) as i32;
        let y_start = top.saturating_sub(ring).max(0);
        let y_end = bottom.saturating_add(ring).min(self.height as i32);
        let x_start = left.saturating_sub(ring).max(0);
        let x_end = right.saturating_add(ring).min(self.width as i32);
        if x_start >= x_end || y_start >= y_end {
            return None;
        }
        let strips =
            RingStrips::from_bounds((x_start, x_end, y_start, y_end), (left, right, top, bottom));
        let width = self.width as usize;

        let mut hist_r = [0_u32; 256];
        let mut hist_g = [0_u32; 256];
        let mut hist_b = [0_u32; 256];
        let mut min_r = u8::MAX;
        let mut max_r = 0_u8;
        let mut min_g = u8::MAX;
        let mut max_g = 0_u8;
        let mut min_b = u8::MAX;
        let mut max_b = 0_u8;
        let mut total = 0_usize;
        strips.for_each_pixel(width, &self.rgb, |px| {
            let [r, g, b] = px;
            hist_r[usize::from(r)] += 1;
            hist_g[usize::from(g)] += 1;
            hist_b[usize::from(b)] += 1;
            min_r = min_r.min(r);
            max_r = max_r.max(r);
            min_g = min_g.min(g);
            max_g = max_g.max(g);
            min_b = min_b.min(b);
            max_b = max_b.max(b);
            total += 1;
        });
        if total < MIN_SAMPLES {
            return None;
        }
        if min_r == max_r && min_g == max_g && min_b == max_b {
            return Some([min_r, min_g, min_b]);
        }

        let half = total / 2;
        let initial = [
            hist_quantile(&hist_r, half),
            hist_quantile(&hist_g, half),
            hist_quantile(&hist_b, half),
        ];

        // When every channel spans at most MAX_P90_DEVIATION (<= INLIER_DISTANCE),
        // every pixel is an inlier and p90 deviation is bounded by MAX_P90_DEVIATION.
        if max_r - min_r <= MAX_P90_DEVIATION
            && max_g - min_g <= MAX_P90_DEVIATION
            && max_b - min_b <= MAX_P90_DEVIATION
        {
            return Some(initial);
        }

        let mut inlier_r = [0_u32; 256];
        let mut inlier_g = [0_u32; 256];
        let mut inlier_b = [0_u32; 256];
        let mut inlier_count = 0_usize;
        strips.for_each_pixel(width, &self.rgb, |px| {
            if color_distance(px, initial) <= INLIER_DISTANCE {
                inlier_r[usize::from(px[0])] += 1;
                inlier_g[usize::from(px[1])] += 1;
                inlier_b[usize::from(px[2])] += 1;
                inlier_count += 1;
            }
        });
        if inlier_count * 100 < total * MIN_INLIER_PERCENT {
            return None;
        }

        let inlier_half = inlier_count / 2;
        let color = [
            hist_quantile(&inlier_r, inlier_half),
            hist_quantile(&inlier_g, inlier_half),
            hist_quantile(&inlier_b, inlier_half),
        ];

        let mut dev_hist = [0_u32; 256];
        strips.for_each_pixel(width, &self.rgb, |px| {
            if color_distance(px, initial) <= INLIER_DISTANCE {
                dev_hist[usize::from(color_distance(px, color))] += 1;
            }
        });
        let p90 = hist_quantile(&dev_hist, (inlier_count - 1) * 9 / 10);
        if p90 > MAX_P90_DEVIATION {
            return None;
        }
        Some(color)
    }

    #[allow(
        clippy::cast_possible_truncation,
        clippy::cast_possible_wrap,
        clippy::cast_precision_loss,
        clippy::cast_sign_loss
    )] // All pixel coordinates are clamped strictly within [0, width/height).
    fn expand_with_bg(&self, bbox: ValidRect, limits: ExpandLimits, bg: [u8; 3]) -> ValidRect {
        let img_w = self.width as i32;
        let img_h = self.height as i32;
        let left_px = (bbox.x0() * self.scale).floor().clamp(0.0, img_w as f32) as i32;
        let top_px = (bbox.y0() * self.scale).floor().clamp(0.0, img_h as f32) as i32;
        let right_px = (bbox.x1() * self.scale).ceil().clamp(0.0, img_w as f32) as i32;
        let bottom_px = (bbox.y1() * self.scale).ceil().clamp(0.0, img_h as f32) as i32;

        if left_px >= right_px || top_px >= bottom_px {
            return bbox;
        }

        let max_top_px = (limits.top.clamp(0.0, MAX_INK_EXPAND_PT) * self.scale).floor() as i32;
        let max_bottom_px =
            (limits.bottom.clamp(0.0, MAX_INK_EXPAND_PT) * self.scale).floor() as i32;
        let max_left_px = (limits.left.clamp(0.0, MAX_INK_EXPAND_PT) * self.scale).floor() as i32;
        let max_right_px = (limits.right.clamp(0.0, MAX_INK_EXPAND_PT) * self.scale).floor() as i32;
        let bg_luma = luma(bg);

        let expand_top_px =
            self.scan_vertical_edge(top_px - 1, -1, max_top_px, left_px, right_px, bg, bg_luma);
        let expand_bottom_px =
            self.scan_vertical_edge(bottom_px, 1, max_bottom_px, left_px, right_px, bg, bg_luma);

        let eff_top_px = (top_px - expand_top_px).max(0);
        let eff_bottom_px = (bottom_px + expand_bottom_px).min(img_h);

        let expand_left_px = self.scan_horizontal_edge(
            left_px - 1,
            -1,
            max_left_px,
            eff_top_px,
            eff_bottom_px,
            bg,
            bg_luma,
        );
        let expand_right_px = self.scan_horizontal_edge(
            right_px,
            1,
            max_right_px,
            eff_top_px,
            eff_bottom_px,
            bg,
            bg_luma,
        );

        if expand_top_px == 0
            && expand_bottom_px == 0
            && expand_left_px == 0
            && expand_right_px == 0
        {
            return bbox;
        }

        let delta_top = if expand_top_px > 0 {
            (expand_top_px as f32 / self.scale + EXPAND_CLEARANCE_PT).min(limits.top)
        } else {
            0.0
        };
        let delta_bottom = if expand_bottom_px > 0 {
            (expand_bottom_px as f32 / self.scale + EXPAND_CLEARANCE_PT).min(limits.bottom)
        } else {
            0.0
        };
        let delta_left = if expand_left_px > 0 {
            (expand_left_px as f32 / self.scale + EXPAND_CLEARANCE_PT).min(limits.left)
        } else {
            0.0
        };
        let delta_right = if expand_right_px > 0 {
            (expand_right_px as f32 / self.scale + EXPAND_CLEARANCE_PT).min(limits.right)
        } else {
            0.0
        };

        ValidRect::try_new(
            bbox.x0() - delta_left,
            bbox.y0() - delta_top,
            bbox.x1() + delta_right,
            bbox.y1() + delta_bottom,
        )
        .unwrap_or(bbox)
    }

    #[allow(
        clippy::cast_possible_truncation,
        clippy::cast_possible_wrap,
        clippy::too_many_arguments
    )]
    fn scan_vertical_edge(
        &self,
        start_y: i32,
        step_y: i32,
        max_steps: i32,
        x0: i32,
        x1: i32,
        bg: [u8; 3],
        bg_luma: u32,
    ) -> i32 {
        if max_steps <= 0 {
            return 0;
        }
        let img_w = self.width as i32;
        let img_h = self.height as i32;
        let max_gap_px = (MAX_DIACRITIC_GAP_PT * self.scale).round().max(1.0) as i32;
        let mut furthest_ink_step = 0_i32;
        let mut consecutive_blank = 0_i32;

        for step in 0..max_steps {
            let y = start_y + step * step_y;
            if y < 0 || y >= img_h {
                break;
            }
            let has_ink = (x0..x1).any(|x| is_foreground_ink(self.pixel(x, y), bg, bg_luma));
            if has_ink {
                let extends_left = x0 >= 3 && is_foreground_ink(self.pixel(x0 - 3, y), bg, bg_luma);
                let extends_right =
                    x1 + 2 < img_w && is_foreground_ink(self.pixel(x1 + 2, y), bg, bg_luma);
                if extends_left && extends_right {
                    break;
                }
                furthest_ink_step = step + 1;
                consecutive_blank = 0;
            } else {
                consecutive_blank += 1;
                if consecutive_blank > max_gap_px {
                    break;
                }
            }
        }

        if furthest_ink_step == 0 {
            return 0;
        }

        // Verify the protruding stroke ends inside the allowed budget rather
        // than colliding with an outside illustration or border.
        let check_y = start_y + furthest_ink_step * step_y;
        if check_y >= 0
            && check_y < img_h
            && (x0..x1).any(|x| is_foreground_ink(self.pixel(x, check_y), bg, bg_luma))
        {
            return 0;
        }

        furthest_ink_step
    }

    #[allow(
        clippy::cast_possible_truncation,
        clippy::cast_possible_wrap,
        clippy::too_many_arguments
    )]
    fn scan_horizontal_edge(
        &self,
        start_x: i32,
        step_x: i32,
        max_steps: i32,
        y0: i32,
        y1: i32,
        bg: [u8; 3],
        bg_luma: u32,
    ) -> i32 {
        if max_steps <= 0 {
            return 0;
        }
        let img_w = self.width as i32;
        let img_h = self.height as i32;
        let max_gap_px = (MAX_DIACRITIC_GAP_PT * self.scale).round().max(1.0) as i32;
        let mut furthest_ink_step = 0_i32;
        let mut consecutive_blank = 0_i32;

        for step in 0..max_steps {
            let x = start_x + step * step_x;
            if x < 0 || x >= img_w {
                break;
            }
            let has_ink = (y0..y1).any(|y| is_foreground_ink(self.pixel(x, y), bg, bg_luma));
            if has_ink {
                let extends_above =
                    y0 >= 3 && is_foreground_ink(self.pixel(x, y0 - 3), bg, bg_luma);
                let extends_below =
                    y1 + 2 < img_h && is_foreground_ink(self.pixel(x, y1 + 2), bg, bg_luma);
                if extends_above && extends_below {
                    break;
                }
                furthest_ink_step = step + 1;
                consecutive_blank = 0;
            } else {
                consecutive_blank += 1;
                if consecutive_blank > max_gap_px {
                    break;
                }
            }
        }

        if furthest_ink_step == 0 {
            return 0;
        }

        let check_x = start_x + furthest_ink_step * step_x;
        if check_x >= 0
            && check_x < img_w
            && (y0..y1).any(|y| is_foreground_ink(self.pixel(check_x, y), bg, bg_luma))
        {
            return 0;
        }

        furthest_ink_step
    }

    #[inline]
    #[allow(clippy::cast_sign_loss)]
    fn pixel(&self, x: i32, y: i32) -> [u8; 3] {
        let index = (y as usize * self.width as usize + x as usize) * 3;
        [self.rgb[index], self.rgb[index + 1], self.rgb[index + 2]]
    }
}

#[inline]
fn luma(rgb: [u8; 3]) -> u32 {
    (u32::from(rgb[0]) * 299 + u32::from(rgb[1]) * 587 + u32::from(rgb[2]) * 114) / 1000
}

#[inline]
fn is_foreground_ink(pixel: [u8; 3], bg: [u8; 3], bg_luma: u32) -> bool {
    let px_luma = luma(pixel);
    bg_luma.saturating_sub(px_luma) >= INK_LUMA_DROP
        || (px_luma < bg_luma && color_distance(pixel, bg) >= INK_CHROMA_DISTANCE)
}

#[allow(clippy::cast_possible_truncation)] // Bounded scale is representable as f32.
fn raster_scale(width: f32, height: f32) -> Result<f32> {
    if !width.is_finite() || !height.is_finite() || width <= 0.0 || height <= 0.0 {
        return Err(Error::PdfOverlay(
            "Background sampling requires finite positive page bounds".to_string(),
        ));
    }
    let width = f64::from(width);
    let height = f64::from(height);
    let area_scale = ((MAX_BACKGROUND_PIXELS_F64 * 0.95) / (width * height)).sqrt();
    let width_scale = f64::from(MAX_BACKGROUND_DIMENSION) / width;
    let height_scale = f64::from(MAX_BACKGROUND_DIMENSION) / height;
    Ok(area_scale.min(width_scale).min(height_scale).min(2.0) as f32)
}

#[inline]
fn hist_quantile(hist: &[u32; 256], target_idx: usize) -> u8 {
    let mut seen = 0_usize;
    for (value, &count) in hist.iter().enumerate() {
        seen += count as usize;
        if seen > target_idx {
            #[allow(clippy::cast_possible_truncation)]
            return value as u8;
        }
    }
    255
}

#[inline]
fn color_distance(left: [u8; 3], right: [u8; 3]) -> u8 {
    left[0]
        .abs_diff(right[0])
        .max(left[1].abs_diff(right[1]))
        .max(left[2].abs_diff(right[2]))
}
