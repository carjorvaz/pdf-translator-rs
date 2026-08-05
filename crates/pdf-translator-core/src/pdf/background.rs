use mupdf::{Colorspace, Document as MuDocument, Matrix};

use super::text::BoundingBox;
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

/// One opaque raster of the visible page used by every cover on that page.
///
/// Covers sample only a narrow perimeter outside the source text bbox. A solid
/// color is accepted only when that perimeter has a dominant low-variance
/// cluster; illustrated or otherwise ambiguous backgrounds fall back to white.
pub(super) struct PageBackground {
    width: u32,
    height: u32,
    rgb: Vec<u8>,
    page_x0: f32,
    page_y0: f32,
    scale: f32,
}

impl PageBackground {
    pub fn render(pdf_bytes: &[u8], page_num: usize) -> Result<Self> {
        let document = MuDocument::from_bytes(pdf_bytes, "").map_err(|error| Error::PdfRender {
            page: page_num,
            reason: format!("Failed to open page for background sampling: {error}"),
        })?;
        let page_index = i32::try_from(page_num).map_err(|_| Error::PdfRender {
            page: page_num,
            reason: "Page index exceeds MuPDF range".to_string(),
        })?;
        let page = document
            .load_page(page_index)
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
    )] // Coordinates are range-checked against the actual raster before indexing.
    pub fn cover_rgb(&self, bbox: &BoundingBox) -> [f32; 3] {
        let left = ((bbox.x0 - self.page_x0) * self.scale).floor() as i32;
        let top = ((bbox.y0 - self.page_y0) * self.scale).floor() as i32;
        let right = ((bbox.x1 - self.page_x0) * self.scale).ceil() as i32;
        let bottom = ((bbox.y1 - self.page_y0) * self.scale).ceil() as i32;
        let ring = (SAMPLE_RING_POINTS * self.scale).ceil().max(1.0) as i32;
        // Scaled coordinates are saturating-cast to i32, but the ring-loop
        // bounds could still overflow (wrapping negative) or span billions of
        // pixels for extreme bbox values. Clamp them to the raster with
        // saturating arithmetic; every pixel outside the raster is skipped
        // anyway, so clamping changes no samples.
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

    #[cfg(test)]
    const fn from_rgb(width: u32, height: u32, rgb: Vec<u8>) -> Self {
        Self {
            width,
            height,
            rgb,
            page_x0: 0.0,
            page_y0: 0.0,
            scale: 1.0,
        }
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

#[cfg(test)]
#[allow(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    clippy::float_cmp,
    clippy::unwrap_used
)]
mod tests {
    use super::*;

    fn solid(width: u32, height: u32, color: [u8; 3]) -> PageBackground {
        let mut rgb = Vec::with_capacity(width as usize * height as usize * 3);
        for _ in 0..width * height {
            rgb.extend_from_slice(&color);
        }
        PageBackground::from_rgb(width, height, rgb)
    }

    #[test]
    fn accepts_uniform_color_and_ignores_sparse_dark_text() {
        let mut page = solid(30, 30, [244, 238, 215]);
        for x in 5..9 {
            let index = (9 * page.width as usize + x) * 3;
            page.rgb[index..index + 3].copy_from_slice(&[20, 20, 20]);
        }
        assert_eq!(
            page.cover_rgb(&BoundingBox::new(8.0, 10.0, 22.0, 20.0)),
            [244.0 / 255.0, 238.0 / 255.0, 215.0 / 255.0]
        );
    }

    #[test]
    fn illustrated_perimeter_falls_back_to_white() {
        let mut page = solid(30, 30, [240, 240, 240]);
        for y in 0..30 {
            for x in 0..30 {
                let index = (y * page.width as usize + x) * 3;
                page.rgb[index..index + 3].copy_from_slice(if (x + y) % 2 == 0 {
                    &[20, 120, 220]
                } else {
                    &[220, 80, 30]
                });
            }
        }
        assert_eq!(
            page.cover_rgb(&BoundingBox::new(8.0, 8.0, 22.0, 22.0)),
            WHITE
        );
    }

    #[test]
    fn large_page_scale_is_capped_and_maps_bbox_samples() {
        let scale = raster_scale(100_000.0, 50_000.0).unwrap();
        let scaled_width = (100_000.0 * scale).ceil() as u64;
        let scaled_height = (50_000.0 * scale).ceil() as u64;
        assert!(scaled_width <= MAX_BACKGROUND_DIMENSION as u64);
        assert!(scaled_height <= MAX_BACKGROUND_DIMENSION as u64);
        assert!(scaled_width * scaled_height <= MAX_BACKGROUND_PIXELS);

        let mut page = solid(100, 50, [255, 255, 255]);
        page.page_x0 = 1_000.0;
        page.page_y0 = 2_000.0;
        page.scale = 0.01;
        let color = [180, 210, 230];
        for y in 9..=20 {
            for x in 19..=40 {
                if x == 19 || x == 40 || y == 9 || y == 20 {
                    let index = (y * page.width as usize + x) * 3;
                    page.rgb[index..index + 3].copy_from_slice(&color);
                }
            }
        }
        let sampled = page.cover_rgb(&BoundingBox::new(3_000.0, 3_000.0, 5_000.0, 4_000.0));
        assert_eq!(sampled, [180.0 / 255.0, 210.0 / 255.0, 230.0 / 255.0]);
    }
}
