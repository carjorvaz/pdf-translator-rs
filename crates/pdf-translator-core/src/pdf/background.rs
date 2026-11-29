use std::time::Instant;

use mupdf::{Colorspace, Document as MuDocument, Matrix};
use tracing::info_span;

use super::geometry::ValidRect;
use super::page_index::PageIndex;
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

/// One opaque raster of the visible page used to pick cover fill colors.
///
/// Covers sample a narrow perimeter ring outside the source text rect and
/// accept a solid color only when that ring has a dominant low-variance
/// cluster; high-variance illustrations fall back to white.
pub(super) struct PageBackground {
    width: u32,
    height: u32,
    rgb: Vec<u8>,
    page_x0: f32,
    page_y0: f32,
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

        let document = MuDocument::from_bytes(pdf_bytes, "").map_err(|error| Error::PdfRender {
            page: page_num,
            reason: format!("Failed to open page for background sampling: {error}"),
        })?;
        let page = document
            .load_page(page_index.into())
            .map_err(|error| Error::PdfRender {
                page: page_num,
                reason: format!("Failed to load page for background sampling: {error}"),
            })?;
        let bounds = page.bounds().map_err(|error| Error::PdfRender {
            page: page_num,
            reason: format!("Failed to inspect page for background sampling: {error}"),
        })?;
        let page_width = bounds.x1 - bounds.x0;
        let page_height = bounds.y1 - bounds.y0;
        let scale = raster_scale(page_width, page_height)?;
        let pixmap = page
            .to_pixmap(
                &Matrix::new_scale(scale, scale),
                &Colorspace::device_rgb(),
                0.0,
                true,
            )
            .map_err(|error| Error::PdfRender {
                page: page_num,
                reason: format!("Failed to render page for background sampling: {error}"),
            })?;
        let width = pixmap.width();
        let height = pixmap.height();
        let pixel_count_u64 = u64::from(width) * u64::from(height);
        if pixel_count_u64 > MAX_BACKGROUND_PIXELS {
            return Err(Error::PdfRender {
                page: page_num,
                reason: "Background raster exceeded its pixel cap".to_string(),
            });
        }
        let pixel_count = usize::try_from(pixel_count_u64).map_err(|_| Error::PdfRender {
            page: page_num,
            reason: "Background raster is too large".to_string(),
        })?;
        let components = usize::from(pixmap.n());
        let samples = pixmap.samples();
        let mut rgb = Vec::with_capacity(pixel_count.saturating_mul(3));
        match components {
            3 if samples.len() == pixel_count.saturating_mul(3) => rgb.extend_from_slice(samples),
            1 if samples.len() == pixel_count => {
                for &value in samples {
                    rgb.extend_from_slice(&[value, value, value]);
                }
            }
            _ => {
                return Err(Error::PdfRender {
                    page: page_num,
                    reason: "Unexpected background raster format".to_string(),
                });
            }
        }
        span.record("width", width);
        span.record("height", height);
        span.record("duration_ms", started.elapsed().as_secs_f64() * 1_000.0);
        Ok(Self {
            width,
            height,
            rgb,
            page_x0: bounds.x0,
            page_y0: bounds.y0,
            scale,
        })
    }

    #[allow(
        clippy::cast_possible_truncation,
        clippy::cast_possible_wrap,
        clippy::cast_sign_loss
    )] // Coordinates are clamped to the raster bounds before indexing.
    pub fn cover_rgb(&self, bbox: ValidRect) -> [f32; 3] {
        let left = ((bbox.x0() - self.page_x0) * self.scale).floor() as i32;
        let top = ((bbox.y0() - self.page_y0) * self.scale).floor() as i32;
        let right = ((bbox.x1() - self.page_x0) * self.scale).ceil() as i32;
        let bottom = ((bbox.y1() - self.page_y0) * self.scale).ceil() as i32;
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
                let index = (y as usize * self.width as usize + x as usize) * 3;
                samples.push([self.rgb[index], self.rgb[index + 1], self.rgb[index + 2]]);
            }
        }
        confident_color(&samples).unwrap_or(WHITE)
    }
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
    // Leave rounding headroom so MuPDF's integer pixmap bounds stay under cap.
    let area_scale = ((MAX_BACKGROUND_PIXELS_F64 * 0.95) / (width * height)).sqrt();
    let width_scale = f64::from(MAX_BACKGROUND_DIMENSION) / width;
    let height_scale = f64::from(MAX_BACKGROUND_DIMENSION) / height;
    Ok(area_scale.min(width_scale).min(height_scale).min(1.0) as f32)
}

fn confident_color(samples: &[[u8; 3]]) -> Option<[f32; 3]> {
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
    Some(color.map(|channel| f32::from(channel) / 255.0))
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
