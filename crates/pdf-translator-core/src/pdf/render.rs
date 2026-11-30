use std::sync::Arc;
use std::time::Instant;

use hayro::vello_cpu::{
    Pixels, Pixmap, RasterizerSettings, RenderContext, Resources, TargetInit,
    color::palette::css::WHITE, peniko::ImageAlphaType,
};
use hayro::{RenderCache, RenderSettings, render_into};
use hayro_interpret::{InterpreterSettings, TransformExt, kurbo::Affine};
use hayro_syntax::page::Page;
use image::{ImageEncoder, RgbImage, RgbaImage};
use tracing::info_span;

use super::document::{PdfDocument, parse_unencrypted_pdf};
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

fn validated_page_size(page: &Page<'_>, scale: f32, page_num: usize) -> Result<PageSize> {
    if !scale.is_finite() || scale <= 0.0 {
        return Err(Error::PdfRender {
            page: page_num,
            reason: format!("Render scale must be finite and positive, got {scale}"),
        });
    }

    let (page_width, page_height) = page.render_dimensions();
    if !page_width.is_finite()
        || !page_height.is_finite()
        || page_width <= 0.0
        || page_height <= 0.0
    {
        return Err(Error::PdfRender {
            page: page_num,
            reason: format!(
                "Page dimensions must be finite and positive, got {page_width}x{page_height}"
            ),
        });
    }

    let scaled_width = f64::from(page_width) * f64::from(scale);
    let scaled_height = f64::from(page_height) * f64::from(scale);
    if !scaled_width.is_finite() || !scaled_height.is_finite() {
        return Err(Error::PdfRender {
            page: page_num,
            reason: "Transformed page bounds are not finite".to_string(),
        });
    }

    let max_dim = f64::from(MAX_WEBP_DIMENSION);
    let rounded_width = scaled_width.round().max(1.0);
    let rounded_height = scaled_height.round().max(1.0);
    if rounded_width > max_dim || rounded_height > max_dim {
        return Err(Error::PdfRender {
            page: page_num,
            reason: format!(
                "Raster dimensions {rounded_width}x{rounded_height} exceed the WebP limit of {MAX_WEBP_DIMENSION}"
            ),
        });
    }

    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    let width = rounded_width as u32;
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    let height = rounded_height as u32;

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

fn render_hayro_page_rgb_with_cache<'a>(
    page: &'a Page<'a>,
    cache: &RenderCache<'a>,
    scale: f32,
    page_num: usize,
) -> Result<RgbImage> {
    let size = validated_page_size(page, scale, page_num)?;
    render_hayro_page_rgb_sized_with_cache(page, cache, scale, size, page_num)
}

pub(super) fn render_hayro_page_rgb_sized<'a>(
    page: &'a Page<'a>,
    scale: f32,
    size: PageSize,
    page_num: usize,
) -> Result<RgbImage> {
    let cache = RenderCache::new();
    render_hayro_page_rgb_sized_with_cache(page, &cache, scale, size, page_num)
}

fn render_hayro_page_rgb_sized_with_cache<'a>(
    page: &'a Page<'a>,
    cache: &RenderCache<'a>,
    scale: f32,
    size: PageSize,
    page_num: usize,
) -> Result<RgbImage> {
    let span = info_span!(
        "hayro_rasterize",
        page = page_num,
        width = size.width,
        height = size.height,
        scale,
        duration_ms = tracing::field::Empty,
    );
    let _guard = span.enter();
    let started = Instant::now();

    let width_u16 = u16::try_from(size.width).map_err(|_| Error::PdfRender {
        page: page_num,
        reason: format!("Raster width {} exceeds u16 range", size.width),
    })?;
    let height_u16 = u16::try_from(size.height).map_err(|_| Error::PdfRender {
        page: page_num,
        reason: format!("Raster height {} exceeds u16 range", size.height),
    })?;

    let interpreter_settings = InterpreterSettings::default();
    let render_settings = RenderSettings::default();
    let mut ctx = RenderContext::new(width_u16, height_u16);
    let transform = Affine::scale(f64::from(scale)) * page.initial_transform(true).to_kurbo();
    render_into(
        page,
        cache,
        &interpreter_settings,
        &render_settings,
        &mut ctx,
        transform,
    );
    ctx.flush();

    let mut pixmap = Pixmap::new(width_u16, height_u16);
    ctx.render_with(
        &mut pixmap,
        &mut Resources::default(),
        RasterizerSettings {
            target_init: TargetInit::Clear(WHITE),
            ..Default::default()
        },
    );

    let rgb_pixels = match pixmap.try_take_rgb8(ImageAlphaType::AlphaPremultiplied) {
        Pixels::Rgb8(rgb) => rgb,
        Pixels::Rgba8(rgba) => {
            // Premultiplied pixels over opaque white flatten by adding (255 - a)
            // to each channel; for opaque pixels (a == 255) this copies RGB verbatim.
            let mut rgb = Vec::with_capacity((rgba.len() / 4).saturating_mul(3));
            for px in rgba.chunks_exact(4) {
                let inv_alpha = 255 - px[3];
                rgb.push(px[0].saturating_add(inv_alpha));
                rgb.push(px[1].saturating_add(inv_alpha));
                rgb.push(px[2].saturating_add(inv_alpha));
            }
            rgb
        }
    };

    let image = RgbImage::from_raw(size.width, size.height, rgb_pixels).ok_or_else(|| {
        Error::PdfRender {
            page: page_num,
            reason: "Failed to create RGB image buffer".to_string(),
        }
    })?;
    span.record("duration_ms", started.elapsed().as_secs_f64() * 1_000.0);
    Ok(image)
}

fn encode_rgb_png(img: &RgbImage, page_num: usize) -> Result<Vec<u8>> {
    let span = info_span!(
        "image_encode",
        page = page_num,
        format = "png",
        width = img.width(),
        height = img.height(),
        bytes = tracing::field::Empty,
        duration_ms = tracing::field::Empty,
    );
    let _guard = span.enter();
    let started = Instant::now();

    let mut png_data = Vec::with_capacity(64 * 1024);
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

#[cfg(feature = "webp")]
fn encode_rgb_webp(img: &RgbImage, page_num: usize) -> Result<Vec<u8>> {
    let span = info_span!(
        "image_encode",
        page = page_num,
        format = "webp",
        width = img.width(),
        height = img.height(),
        bytes = tracing::field::Empty,
        duration_ms = tracing::field::Empty,
    );
    let _guard = span.enter();
    let started = Instant::now();

    let mut output = Vec::with_capacity(64 * 1024);
    let encoder = image::codecs::webp::WebPEncoder::new_lossless(&mut output);
    encoder
        .write_image(
            img.as_raw(),
            img.width(),
            img.height(),
            image::ExtendedColorType::Rgb8,
        )
        .map_err(|e| Error::PdfRender {
            page: page_num,
            reason: format!("Failed to encode WebP: {e}"),
        })?;

    span.record("bytes", output.len());
    span.record("duration_ms", started.elapsed().as_secs_f64() * 1_000.0);
    Ok(output)
}

pub struct PageRenderer<'a> {
    pub doc: &'a PdfDocument,
    pub scale: f32,
    cache: RenderCache<'a>,
}

impl<'a> PageRenderer<'a> {
    pub fn new(doc: &'a PdfDocument) -> Self {
        Self {
            doc,
            scale: DEFAULT_RENDER_SCALE,
            cache: RenderCache::new(),
        }
    }

    pub fn with_scale(doc: &'a PdfDocument, scale: f32) -> Self {
        Self {
            doc,
            scale,
            cache: RenderCache::new(),
        }
    }

    pub fn page_size(&self, page: PageIndex) -> Result<PageSize> {
        let page_index = self.doc.page_index(page.as_usize())?;
        let hayro_page = self.doc.hayro_page(page_index)?;
        validated_page_size(hayro_page, self.scale, page_index.as_usize())
    }

    pub fn render_page_rgb(&self, page: PageIndex) -> Result<RgbImage> {
        let page_index = self.doc.page_index(page.as_usize())?;
        let hayro_page = self.doc.hayro_page(page_index)?;
        render_hayro_page_rgb_with_cache(hayro_page, &self.cache, self.scale, page_index.as_usize())
    }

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
        let png_data = encode_rgb_png(&img, page_num)?;

        span.record("bytes", png_data.len());
        span.record("duration_ms", started.elapsed().as_secs_f64() * 1_000.0);
        Ok(png_data)
    }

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
        let output = encode_rgb_webp(&img, page_num)?;

        span.record("bytes", output.len());
        span.record("duration_ms", started.elapsed().as_secs_f64() * 1_000.0);
        Ok(output)
    }
}

pub fn render_page_from_bytes(pdf_bytes: &[u8], page: PageIndex, scale: f32) -> Result<Vec<u8>> {
    render_page_from_owned_bytes(pdf_bytes.to_vec(), page, scale)
}

fn render_page_from_owned_bytes(
    pdf_bytes: Vec<u8>,
    page: PageIndex,
    scale: f32,
) -> Result<Vec<u8>> {
    let page_num = page.as_usize();
    let span = info_span!(
        "render_page",
        page = page_num,
        scale,
        format = "png",
        bytes = tracing::field::Empty,
        duration_ms = tracing::field::Empty,
    );
    let _guard = span.enter();
    let started = Instant::now();

    let pdf = parse_unencrypted_pdf(Arc::new(pdf_bytes))?;
    let total = pdf.pages().len();
    let hayro_page = pdf.pages().get(page_num).ok_or(Error::PdfInvalidPage {
        page: page_num,
        total,
    })?;
    let cache = RenderCache::new();
    let img = render_hayro_page_rgb_with_cache(hayro_page, &cache, scale, page_num)?;
    let output = encode_rgb_png(&img, page_num)?;

    span.record("bytes", output.len());
    span.record("duration_ms", started.elapsed().as_secs_f64() * 1_000.0);
    Ok(output)
}

pub fn render_single_page_png(pdf_bytes: &[u8], scale: f32) -> Result<Vec<u8>> {
    render_single_page_png_owned(pdf_bytes.to_vec(), scale)
}

pub fn render_single_page_png_owned(pdf_bytes: Vec<u8>, scale: f32) -> Result<Vec<u8>> {
    let span = info_span!(
        "render_single_page_png",
        scale,
        bytes = tracing::field::Empty,
        duration_ms = tracing::field::Empty,
    );
    let _guard = span.enter();
    let started = Instant::now();

    let output = render_page_from_owned_bytes(pdf_bytes, PageIndex::new(0), scale)?;

    span.record("bytes", output.len());
    span.record("duration_ms", started.elapsed().as_secs_f64() * 1_000.0);
    Ok(output)
}

#[cfg(feature = "webp")]
pub fn render_single_page_webp(pdf_bytes: &[u8], scale: f32) -> Result<Vec<u8>> {
    render_single_page_webp_owned(pdf_bytes.to_vec(), scale)
}

#[cfg(feature = "webp")]
pub fn render_single_page_webp_owned(pdf_bytes: Vec<u8>, scale: f32) -> Result<Vec<u8>> {
    let span = info_span!(
        "render_single_page_webp",
        scale,
        bytes = tracing::field::Empty,
        duration_ms = tracing::field::Empty,
    );
    let _guard = span.enter();
    let started = Instant::now();

    let pdf = parse_unencrypted_pdf(Arc::new(pdf_bytes))?;
    let total = pdf.pages().len();
    let hayro_page = pdf
        .pages()
        .first()
        .ok_or(Error::PdfInvalidPage { page: 0, total })?;
    let cache = RenderCache::new();
    let img = render_hayro_page_rgb_with_cache(hayro_page, &cache, scale, 0)?;
    let output = encode_rgb_webp(&img, 0)?;

    span.record("bytes", output.len());
    span.record("duration_ms", started.elapsed().as_secs_f64() * 1_000.0);
    Ok(output)
}
