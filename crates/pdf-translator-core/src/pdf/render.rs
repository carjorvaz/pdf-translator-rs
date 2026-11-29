use std::time::Instant;

use image::{ImageEncoder, RgbImage, RgbaImage};
use mupdf::{Colorspace, Matrix, Rect};
use tracing::info_span;
#[cfg(feature = "webp")]
use webp::Encoder as WebpEncoder;

use super::document::PdfDocument;
use super::page_index::PageIndex;
use crate::error::{Error, Result};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PageSize {
    pub width: u32,
    pub height: u32,
}

pub const DEFAULT_RENDER_SCALE: f32 = 2.0;
pub const MAX_WEBP_DIMENSION: u32 = 16_383;
pub const MAX_RENDER_PIXELS: u64 = 32_000_000;

pub struct PageRenderer<'a> {
    pub doc: &'a PdfDocument,
    pub scale: f32,
}

impl<'a> PageRenderer<'a> {
    pub const fn new(doc: &'a PdfDocument) -> Self {
        Self {
            doc,
            scale: DEFAULT_RENDER_SCALE,
        }
    }

    pub const fn with_scale(doc: &'a PdfDocument, scale: f32) -> Self {
        Self { doc, scale }
    }

    pub fn page_size(&self, page: PageIndex) -> Result<PageSize> {
        let page_index = self.doc.page_index(page.as_usize())?;
        let page_num = page_index.as_usize();
        let doc = self.doc.open_document()?;
        let page = doc
            .load_page(page_index.into())
            .map_err(|e| Error::PdfRender {
                page: page_num,
                reason: format!("Failed to load page: {e}"),
            })?;

        let bounds = page.bounds().map_err(|e| Error::PdfRender {
            page: page_num,
            reason: format!("Failed to get bounds: {e}"),
        })?;

        self.validated_page_size(bounds, page_num)
    }

    /// Render a page directly to an opaque 3-channel RGB image buffer.
    pub fn render_page_rgb(&self, page: PageIndex) -> Result<RgbImage> {
        let page_index = self.doc.page_index(page.as_usize())?;
        let page_num = page_index.as_usize();
        let doc = self.doc.open_document()?;
        let page = doc
            .load_page(page_index.into())
            .map_err(|e| Error::PdfRender {
                page: page_num,
                reason: format!("Failed to load page: {e}"),
            })?;

        let bounds = page.bounds().map_err(|e| Error::PdfRender {
            page: page_num,
            reason: format!("Failed to get bounds: {e}"),
        })?;
        let expected_size = self.validated_page_size(bounds, page_num)?;
        let matrix = Matrix::new_scale(self.scale, self.scale);

        // Rendering without an alpha channel composites onto opaque white in
        // MuPDF and avoids treating its premultiplied RGBA as straight alpha.
        let pixmap = page
            .to_pixmap(&matrix, &Colorspace::device_rgb(), 0.0, true)
            .map_err(|e| Error::PdfRender {
                page: page_num,
                reason: format!("Failed to render: {e}"),
            })?;

        let img_width = pixmap.width();
        let img_height = pixmap.height();
        if img_width != expected_size.width || img_height != expected_size.height {
            return Err(Error::PdfRender {
                page: page_num,
                reason: format!(
                    "MuPDF returned unexpected raster dimensions {img_width}x{img_height}; expected {}x{}",
                    expected_size.width, expected_size.height
                ),
            });
        }

        let n = usize::from(pixmap.n());
        if !matches!(n, 1 | 3) {
            return Err(Error::PdfRender {
                page: page_num,
                reason: format!("Unexpected opaque pixel format with {n} components"),
            });
        }
        let pixel_count = usize::try_from(
            u64::from(img_width)
                .checked_mul(u64::from(img_height))
                .ok_or_else(|| Error::PdfRender {
                    page: page_num,
                    reason: "Raster pixel count overflowed".to_string(),
                })?,
        )
        .map_err(|_| Error::PdfRender {
            page: page_num,
            reason: "Raster pixel count does not fit in memory".to_string(),
        })?;
        let sample_count = pixel_count.checked_mul(n).ok_or_else(|| Error::PdfRender {
            page: page_num,
            reason: "Raster sample count overflowed".to_string(),
        })?;
        let pixels = pixmap.samples();
        if pixels.len() != sample_count {
            return Err(Error::PdfRender {
                page: page_num,
                reason: format!(
                    "MuPDF returned {} samples for a {img_width}x{img_height} raster with {n} components",
                    pixels.len()
                ),
            });
        }

        let rgb_pixels = if n == 3 {
            pixels.to_vec()
        } else {
            let rgb_len = pixel_count.checked_mul(3).ok_or_else(|| Error::PdfRender {
                page: page_num,
                reason: "RGB buffer size overflowed".to_string(),
            })?;
            let mut expanded = Vec::with_capacity(rgb_len);
            for &sample in pixels {
                expanded.extend_from_slice(&[sample, sample, sample]);
            }
            expanded
        };

        RgbImage::from_raw(img_width, img_height, rgb_pixels).ok_or_else(|| Error::PdfRender {
            page: page_num,
            reason: "Failed to create RGB image buffer".to_string(),
        })
    }

    /// Render a page to an RGBA image buffer (opaque alpha = 255).
    pub fn render_page(&self, page: PageIndex) -> Result<RgbaImage> {
        let rgb = self.render_page_rgb(page)?;
        let width = rgb.width();
        let height = rgb.height();
        let raw = rgb.into_raw();
        let mut rgba = Vec::with_capacity((raw.len() / 3).saturating_mul(4));
        for chunk in raw.chunks_exact(3) {
            rgba.extend_from_slice(chunk);
            rgba.push(255);
        }
        RgbaImage::from_raw(width, height, rgba).ok_or_else(|| Error::PdfRender {
            page: page.as_usize(),
            reason: "Failed to create RGBA image buffer".to_string(),
        })
    }

    pub fn render_page_png(&self, page: PageIndex) -> Result<Vec<u8>> {
        let page_index = self.doc.page_index(page.as_usize())?;
        let page_num = page_index.as_usize();
        let span = info_span!(
            "render_page",
            page = page_num,
            scale = self.scale,
            format = "png",
            bytes = tracing::field::Empty,
            duration_ms = tracing::field::Empty,
        );
        let _guard = span.enter();
        let started = Instant::now();

        let img = self.render_page_rgb(page_index)?;
        let mut png_data = Vec::new();
        let encoder = image::codecs::png::PngEncoder::new_with_quality(
            &mut png_data,
            image::codecs::png::CompressionType::Fast,
            image::codecs::png::FilterType::Adaptive,
        );
        encoder
            .write_image(
                img.as_raw(),
                img.width(),
                img.height(),
                image::ExtendedColorType::Rgb8,
            )
            .map_err(|e| Error::PdfRender {
                page: page_num,
                reason: format!("Failed to encode PNG: {e}"),
            })?;

        span.record("bytes", png_data.len());
        span.record("duration_ms", started.elapsed().as_secs_f64() * 1_000.0);
        Ok(png_data)
    }

    /// Render a page to lossy WebP bytes (quality 85) directly from RGB.
    #[cfg(feature = "webp")]
    pub fn render_page_webp(&self, page: PageIndex) -> Result<Vec<u8>> {
        let page_index = self.doc.page_index(page.as_usize())?;
        let page_num = page_index.as_usize();
        let span = info_span!(
            "render_page",
            page = page_num,
            scale = self.scale,
            format = "webp",
            bytes = tracing::field::Empty,
            duration_ms = tracing::field::Empty,
        );
        let _guard = span.enter();
        let started = Instant::now();

        let img = self.render_page_rgb(page_index)?;
        let encoder = WebpEncoder::from_rgb(img.as_raw(), img.width(), img.height());
        let webp_data = encoder
            .encode_simple(false, 85.0)
            .map_err(|e| Error::PdfRender {
                page: page_num,
                reason: format!("Failed to encode WebP: {e:?}"),
            })?;
        let output = webp_data.to_vec();

        span.record("bytes", output.len());
        span.record("duration_ms", started.elapsed().as_secs_f64() * 1_000.0);
        Ok(output)
    }

    fn validated_page_size(&self, bounds: Rect, page_num: usize) -> Result<PageSize> {
        if !self.scale.is_finite() || self.scale <= 0.0 {
            return Err(Error::PdfRender {
                page: page_num,
                reason: format!(
                    "Render scale must be finite and positive, got {}",
                    self.scale
                ),
            });
        }

        let scaled = [
            bounds.x0 * self.scale,
            bounds.y0 * self.scale,
            bounds.x1 * self.scale,
            bounds.y1 * self.scale,
        ];
        if !scaled.iter().all(|coordinate| coordinate.is_finite()) {
            return Err(Error::PdfRender {
                page: page_num,
                reason: "Transformed page bounds are not finite".to_string(),
            });
        }

        // Match MuPDF's fz_round_rect (1.22.2) so reported dimensions equal
        // the raster: it floors/ceils with a 0.001 epsilon, then intersects
        // the result with ±(1 << 24), MuPDF's 8.24 fixed-point raster range.
        let left = (scaled[0] + 0.001).floor();
        let top = (scaled[1] + 0.001).floor();
        let right = (scaled[2] - 0.001).ceil();
        let bottom = (scaled[3] - 0.001).ceil();
        let min = -16_777_216.0_f32;
        let max = 16_777_216.0_f32;
        if [left, top, right, bottom]
            .iter()
            .any(|&coordinate| coordinate < min || coordinate >= max)
        {
            return Err(Error::PdfRender {
                page: page_num,
                reason: "Transformed page bounds exceed MuPDF's integer coordinate range"
                    .to_string(),
            });
        }

        #[allow(clippy::cast_possible_truncation)]
        let (left, top, right, bottom) = (left as i64, top as i64, right as i64, bottom as i64);
        let width = right.checked_sub(left).ok_or_else(|| Error::PdfRender {
            page: page_num,
            reason: "Transformed page width overflowed".to_string(),
        })?;
        let height = bottom.checked_sub(top).ok_or_else(|| Error::PdfRender {
            page: page_num,
            reason: "Transformed page height overflowed".to_string(),
        })?;
        if width <= 0 || height <= 0 {
            return Err(Error::PdfRender {
                page: page_num,
                reason: format!(
                    "Transformed page dimensions must be positive, got {width}x{height}"
                ),
            });
        }

        let width = u32::try_from(width).map_err(|_| Error::PdfRender {
            page: page_num,
            reason: "Transformed page width is too large".to_string(),
        })?;
        let height = u32::try_from(height).map_err(|_| Error::PdfRender {
            page: page_num,
            reason: "Transformed page height is too large".to_string(),
        })?;
        if width > MAX_WEBP_DIMENSION || height > MAX_WEBP_DIMENSION {
            return Err(Error::PdfRender {
                page: page_num,
                reason: format!(
                    "Raster dimensions {width}x{height} exceed the WebP limit of {MAX_WEBP_DIMENSION}"
                ),
            });
        }

        let pixels = u64::from(width)
            .checked_mul(u64::from(height))
            .ok_or_else(|| Error::PdfRender {
                page: page_num,
                reason: "Raster pixel count overflowed".to_string(),
            })?;
        if pixels > MAX_RENDER_PIXELS {
            return Err(Error::PdfRender {
                page: page_num,
                reason: format!(
                    "Raster contains {pixels} pixels, exceeding the limit of {MAX_RENDER_PIXELS}"
                ),
            });
        }

        Ok(PageSize { width, height })
    }
}

pub fn render_page_from_bytes(pdf_bytes: &[u8], page: PageIndex, scale: f32) -> Result<Vec<u8>> {
    let doc = PdfDocument::from_bytes(pdf_bytes.to_vec())?;
    let renderer = PageRenderer::with_scale(&doc, scale);
    renderer.render_page_png(page)
}
