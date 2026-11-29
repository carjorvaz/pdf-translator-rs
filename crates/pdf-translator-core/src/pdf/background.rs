use std::sync::Arc;
use std::time::Instant;

use tracing::info_span;

use super::document::parse_unencrypted_pdf;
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

/// Maximum outward expansion (in PDF points) when an OCR or tight source box
/// clips foreground ink ascenders, descenders, diacritics, or serifs. Kept
/// strictly below 4 pt so clean neighbor marks separated by >= 4 pt are never
/// encroached upon.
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

/// One opaque raster of the visible page used to pick cover fill colors and
/// detect foreground ink clipped at tight source-box boundaries.
///
/// Covers sample a narrow perimeter ring outside the source text rect and
/// accept a solid color only when that ring has a dominant low-variance
/// cluster; high-variance illustrations fall back to white.
pub(super) struct PageBackground {
    width: u32,
    height: u32,
    rgb: Vec<u8>,
    scale: f32,
}

impl PageBackground {
    pub fn render(pdf_bytes: &[u8], page_index: PageIndex) -> Result<Self> {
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

    #[allow(
        clippy::cast_possible_truncation,
        clippy::cast_possible_wrap,
        clippy::cast_sign_loss
    )] // Coordinates are clamped to the raster bounds before indexing.
    fn confident_cover_rgb_u8(&self, bbox: ValidRect) -> Option<[u8; 3]> {
        let left = (bbox.x0() * self.scale).floor() as i32;
        let top = (bbox.y0() * self.scale).floor() as i32;
        let right = (bbox.x1() * self.scale).ceil() as i32;
        let bottom = (bbox.y1() * self.scale).ceil() as i32;
        let ring = (SAMPLE_RING_POINTS * self.scale).ceil().max(1.0) as i32;
        // Clamp ring bounds with saturating arithmetic so extreme bboxes cannot
        // wrap negative or iterate outside the raster.
        let y_start = top.saturating_sub(ring).max(0);
        let y_end = bottom.saturating_add(ring).min(self.height as i32);
        let x_start = left.saturating_sub(ring).max(0);
        let x_end = right.saturating_add(ring).min(self.width as i32);
        let mut samples = Vec::new();
        for y in y_start..y_end {
            for x in x_start..x_end {
                let in_horizontal_ring = x < left || x >= right;
                let in_vertical_ring = y < top || y >= bottom;
                if !(in_horizontal_ring || in_vertical_ring) {
                    continue;
                }
                samples.push(self.pixel(x, y));
            }
        }
        confident_color_u8(&samples)
    }

    /// Expand a tight source box outward only where foreground ink strokes
    /// (ascenders, diacritics, descenders, trailing serifs) protrude across
    /// the edge and terminate cleanly within `limits` on a uniform background.
    #[allow(
        clippy::cast_possible_truncation,
        clippy::cast_possible_wrap,
        clippy::cast_precision_loss,
        clippy::cast_sign_loss
    )] // All pixel coordinates are clamped strictly within [0, width/height).
    pub fn expand_cover_for_ink(&self, bbox: ValidRect, limits: ExpandLimits) -> ValidRect {
        if self.scale <= 0.0 || !self.scale.is_finite() {
            return bbox;
        }
        let Some(bg) = self.confident_cover_rgb_u8(bbox) else {
            return bbox;
        };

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

        let expand_top_px =
            self.scan_vertical_edge(top_px - 1, -1, max_top_px, left_px, right_px, bg);
        let expand_bottom_px =
            self.scan_vertical_edge(bottom_px, 1, max_bottom_px, left_px, right_px, bg);

        let eff_top_px = (top_px - expand_top_px).max(0);
        let eff_bottom_px = (bottom_px + expand_bottom_px).min(img_h);

        let expand_left_px =
            self.scan_horizontal_edge(left_px - 1, -1, max_left_px, eff_top_px, eff_bottom_px, bg);
        let expand_right_px =
            self.scan_horizontal_edge(right_px, 1, max_right_px, eff_top_px, eff_bottom_px, bg);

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
            let has_ink = (x0..x1).any(|x| is_foreground_ink(self.pixel(x, y), bg));
            if has_ink {
                // Reject page-spanning border rules that continue beyond both sides.
                let extends_left = x0 >= 3 && is_foreground_ink(self.pixel(x0 - 3, y), bg);
                let extends_right = x1 + 2 < img_w && is_foreground_ink(self.pixel(x1 + 2, y), bg);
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

        // Verify the protruding stroke actually ends inside the allowed budget
        // rather than colliding with an illustration or border outside.
        let check_y = start_y + furthest_ink_step * step_y;
        if check_y >= 0
            && check_y < img_h
            && (x0..x1).any(|x| is_foreground_ink(self.pixel(x, check_y), bg))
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
            let has_ink = (y0..y1).any(|y| is_foreground_ink(self.pixel(x, y), bg));
            if has_ink {
                let extends_above = y0 >= 3 && is_foreground_ink(self.pixel(x, y0 - 3), bg);
                let extends_below = y1 + 2 < img_h && is_foreground_ink(self.pixel(x, y1 + 2), bg);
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
            && (y0..y1).any(|y| is_foreground_ink(self.pixel(check_x, y), bg))
        {
            return 0;
        }

        furthest_ink_step
    }

    #[allow(clippy::cast_sign_loss)]
    fn pixel(&self, x: i32, y: i32) -> [u8; 3] {
        let index = (y as usize * self.width as usize + x as usize) * 3;
        [self.rgb[index], self.rgb[index + 1], self.rgb[index + 2]]
    }
}

fn luma(rgb: [u8; 3]) -> u32 {
    (u32::from(rgb[0]) * 299 + u32::from(rgb[1]) * 587 + u32::from(rgb[2]) * 114) / 1000
}

fn is_foreground_ink(pixel: [u8; 3], bg: [u8; 3]) -> bool {
    let bg_luma = luma(bg);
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

fn confident_color_u8(samples: &[[u8; 3]]) -> Option<[u8; 3]> {
    if samples.len() < MIN_SAMPLES {
        return None;
    }
    let initial = median_rgb(samples);
    let inliers: Vec<[u8; 3]> = samples
        .iter()
        .copied()
        .filter(|sample| color_distance(*sample, initial) <= INLIER_DISTANCE)
        .collect();
    if inliers.len() * 100 < samples.len() * MIN_INLIER_PERCENT {
        return None;
    }
    let color = median_rgb(&inliers);
    let mut deviations: Vec<u8> = inliers
        .iter()
        .map(|sample| color_distance(*sample, color))
        .collect();
    deviations.sort_unstable();
    let p90 = deviations[(deviations.len() - 1) * 9 / 10];
    if p90 > MAX_P90_DEVIATION {
        return None;
    }
    Some(color)
}

fn median_rgb(samples: &[[u8; 3]]) -> [u8; 3] {
    let mut channels = [Vec::new(), Vec::new(), Vec::new()];
    for sample in samples {
        for (channel, value) in channels.iter_mut().zip(sample) {
            channel.push(*value);
        }
    }
    channels.each_mut().map(|channel| {
        channel.sort_unstable();
        channel[channel.len() / 2]
    })
}

fn color_distance(left: [u8; 3], right: [u8; 3]) -> u8 {
    left.into_iter()
        .zip(right)
        .map(|(left, right)| left.abs_diff(right))
        .max()
        .unwrap_or(0)
}
