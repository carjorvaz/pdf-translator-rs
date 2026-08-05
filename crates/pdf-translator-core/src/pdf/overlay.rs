//! PDF overlay creation for translation text.
//!
//! # Coordinate System
//!
//! PDF uses a **bottom-left origin** coordinate system where:
//! - (0, 0) is at the bottom-left corner of the page
//! - X increases to the right
//! - Y increases upward
//!
//! However, MuPDF (used for text extraction) uses a **top-left origin**:
//! - (0, 0) is at the top-left corner
//! - Y increases downward
//!
//! This module lays overlays out in MuPDF's normalized visible-page space,
//! then maps them back through the effective CropBox (or MediaBox fallback)
//! origin and page rotation before appending PDF content.
//!
//! # Overlay Strategy
//!
//! Invariants:
//! 1. Shaping supplies both measured widths and emitted glyph positions.
//! 2. Source alignment offsets each shaped line inside the extracted bbox.
//! 3. Collision-adjusted text is reduced/repositioned to remain on-page; it is
//!    never clipped or truncated.
//! 4. Opaque covers use only confidence-checked perimeter colors, otherwise white.

use std::collections::{BTreeMap, HashSet};
use std::sync::Arc;

use lopdf::{Document, Object, ObjectId, Stream};
use sha2::{Digest, Sha256};

use super::background::PageBackground;
use super::font::{FontCollection, FontEncoding, FontId};
#[cfg(test)]
use super::layout::layout_text;
use super::layout::{PositionedLine, layout_text_with_fonts};
use super::page_index::PageIndex;
use super::text::{BoundingBox, SourceLineStructure, TextAlignment};
use crate::FontRegistry;
use crate::config::{AppConfig, TextColor};
use crate::error::{Error, Result};

// =============================================================================
// Layout Constants
// =============================================================================

/// Line height as a multiple of font size.
const LINE_HEIGHT_FACTOR: f32 = 1.25;

const MIN_FONT_SIZE: f32 = 6.0;
const MAX_FONT_SIZE: f32 = 36.0;
const FIT_SEARCH_STEPS: usize = 14;

// =============================================================================
// Public Types
// =============================================================================

/// Options for PDF overlay creation
#[derive(Debug, Clone, Default)]
pub struct OverlayOptions {
    /// Text color for translations
    pub text_color: TextColor,
    /// Override the extracted source font size for every translation
    pub font_size: Option<f32>,
    /// BCP-47 language hint for OpenType shaping.
    pub language: Option<String>,
}

/// A translation overlay to be applied to a PDF.
#[derive(Debug, Clone)]
pub struct TranslationOverlay {
    /// Bounding box where to place the text (in MuPDF coordinates).
    pub bbox: BoundingBox,
    /// Original text (kept for debugging/logging purposes)
    pub original: String,
    /// Translated text to render
    pub translated: String,
    /// Font size in points (estimated from original text metrics)
    pub font_size: f32,
    /// Horizontal alignment inferred from source line geometry
    pub alignment: TextAlignment,
    /// Non-empty source line regions, in reading order.
    ///
    /// Geometry is retained even for space-joined prose. It is used for
    /// anchoring only when the translation explicitly carries exactly this
    /// non-empty line structure without requiring reflow.
    pub source_line_bboxes: Vec<BoundingBox>,
    /// Whether source line regions represent deliberate semantic lines.
    pub source_line_structure: SourceLineStructure,
}

#[derive(Debug, Clone, Copy)]
struct PageGeometry {
    /// Visible page bounds in unrotated PDF user space.
    visible_box: [f32; 4],
    /// Effective clockwise page rotation.
    rotation: i64,
}

impl PageGeometry {
    fn local_box(self) -> [f32; 4] {
        let width = self.visible_box[2] - self.visible_box[0];
        let height = self.visible_box[3] - self.visible_box[1];
        match self.rotation {
            90 | 270 => [0.0, 0.0, height, width],
            _ => [0.0, 0.0, width, height],
        }
    }

    /// Map normalized, rotated MuPDF page space back to PDF user space.
    fn content_matrix(self) -> [f32; 6] {
        let [left, bottom, right, top] = self.visible_box;
        match self.rotation {
            0 => [1.0, 0.0, 0.0, 1.0, left, bottom],
            90 => [0.0, 1.0, -1.0, 0.0, right, bottom],
            180 => [-1.0, 0.0, 0.0, -1.0, right, top],
            270 => [0.0, -1.0, 1.0, 0.0, left, top],
            _ => unreachable!("page rotation is normalized when parsed"),
        }
    }
}

// =============================================================================
// Render Data (simplified)
// =============================================================================

/// Pre-calculated data for rendering a single text overlay.
struct RenderBlock {
    /// White rectangle position and size
    rect_x: f32,
    rect_y: f32,
    rect_width: f32,
    rect_height: f32,
    /// Original source bbox in MuPDF page coordinates, used only for color sampling.
    sample_bbox: BoundingBox,
    /// Deliberately structured source group whose members keep their own
    /// vertical anchors instead of accumulating paragraph collision shifts.
    source_group: Option<usize>,
    /// Per-line baseline positions.
    line_ys: Vec<f32>,
    /// Text properties
    font_size: f32,
    lines: Vec<PositionedLine>,
    /// Per-line X positions after applying source alignment
    line_xs: Vec<f32>,
}

type AnchoredLayout = (Vec<PositionedLine>, Vec<f32>, Vec<f32>);

#[derive(Debug, Clone, Copy)]
struct SourceExpansion {
    left: f32,
    right: f32,
    max_width: f32,
    group: usize,
}

#[derive(Debug, Clone, Copy)]
struct StructuredSourceGeometry {
    overlay_index: usize,
    left: f32,
    right: f32,
    top: f32,
    bottom: f32,
    max_line_height: f32,
}

impl StructuredSourceGeometry {
    const fn center(self) -> f32 {
        f32::midpoint(self.left, self.right)
    }

    fn width(self) -> f32 {
        self.right - self.left
    }
}

fn translated_line_count(translated: &str) -> usize {
    translated
        .split_inclusive('\n')
        .filter(|segment| !segment.trim_end_matches(['\r', '\n']).trim().is_empty())
        .count()
}

fn source_expansions(overlays: &[TranslationOverlay]) -> Vec<Option<SourceExpansion>> {
    #[derive(Debug)]
    struct Group {
        members: Vec<StructuredSourceGeometry>,
        alignment: TextAlignment,
        left: f32,
        right: f32,
        last_bottom: f32,
        center_min: f32,
        center_max: f32,
        max_width: f32,
        min_width: f32,
        max_line_height: f32,
    }

    let mut candidates = overlays
        .iter()
        .enumerate()
        .filter_map(|(overlay_index, overlay)| {
            if overlay.source_line_structure != SourceLineStructure::Semantic {
                return None;
            }
            let translated_count = translated_line_count(&overlay.translated);
            if translated_count == 0 || translated_count != overlay.source_line_bboxes.len() {
                return None;
            }
            let first = *overlay.source_line_bboxes.first()?;
            let mut left = first.x0;
            let mut right = first.x1;
            let mut top = first.y0;
            let mut bottom = first.y1;
            let mut max_line_height = first.height();
            for source in &overlay.source_line_bboxes {
                if ![source.x0, source.y0, source.x1, source.y1]
                    .iter()
                    .all(|value| value.is_finite())
                    || source.x0 >= source.x1
                    || source.y0 >= source.y1
                {
                    return None;
                }
                left = left.min(source.x0);
                right = right.max(source.x1);
                top = top.min(source.y0);
                bottom = bottom.max(source.y1);
                max_line_height = max_line_height.max(source.height());
            }
            Some((
                StructuredSourceGeometry {
                    overlay_index,
                    left,
                    right,
                    top,
                    bottom,
                    max_line_height,
                },
                overlay.alignment,
            ))
        })
        .collect::<Vec<_>>();
    candidates.sort_by(|(left, _), (right, _)| {
        left.top
            .partial_cmp(&right.top)
            .unwrap_or(std::cmp::Ordering::Equal)
    });

    let mut groups: Vec<Group> = Vec::new();
    for (candidate, alignment) in candidates {
        let matching_group = groups
            .iter()
            .enumerate()
            .filter_map(|(index, group)| {
                let vertical_gap = candidate.top - group.last_bottom;
                let max_gap = candidate.max_line_height.max(group.max_line_height) * 1.5;
                let max_width = candidate.width().max(group.max_width);
                let center_min = group.center_min.min(candidate.center());
                let center_max = group.center_max.max(candidate.center());
                (alignment == group.alignment
                    && vertical_gap >= -0.001
                    && vertical_gap <= max_gap
                    && candidate.left < group.right
                    && group.left < candidate.right
                    && center_max - center_min <= max_width * 0.25)
                    .then_some((index, vertical_gap))
            })
            .min_by(|(_, left_gap), (_, right_gap)| {
                left_gap
                    .partial_cmp(right_gap)
                    .unwrap_or(std::cmp::Ordering::Equal)
            })
            .map(|(index, _)| index);

        if let Some(index) = matching_group {
            let group = &mut groups[index];
            group.left = group.left.min(candidate.left);
            group.right = group.right.max(candidate.right);
            group.last_bottom = candidate.bottom;
            group.center_min = group.center_min.min(candidate.center());
            group.center_max = group.center_max.max(candidate.center());
            group.max_width = group.max_width.max(candidate.width());
            group.min_width = group.min_width.min(candidate.width());
            group.max_line_height = group.max_line_height.max(candidate.max_line_height);
            group.members.push(candidate);
        } else {
            groups.push(Group {
                members: vec![candidate],
                alignment,
                left: candidate.left,
                right: candidate.right,
                last_bottom: candidate.bottom,
                center_min: candidate.center(),
                center_max: candidate.center(),
                max_width: candidate.width(),
                min_width: candidate.width(),
                max_line_height: candidate.max_line_height,
            });
        }
    }

    let mut expansions = vec![None; overlays.len()];
    for (group_id, group) in groups.into_iter().enumerate() {
        // Three independently matched blocks with materially varying widths and
        // a consistent center are strong evidence of verse rather than prose.
        if group.members.len() < 3 || group.min_width > group.max_width * 0.8 {
            continue;
        }
        let expansion = SourceExpansion {
            left: group.left,
            right: group.right,
            max_width: group.max_width,
            group: group_id,
        };
        for member in group.members {
            expansions[member.overlay_index] = Some(expansion);
        }
    }
    expansions
}

#[allow(clippy::similar_names, clippy::too_many_arguments)]
fn source_anchored_layout(
    overlay: &TranslationOverlay,
    page_box: &[f32; 4],
    clipped_x0: f32,
    clipped_x1: f32,
    clipped_y0: f32,
    clipped_y1: f32,
    font_size: f32,
    language: Option<&str>,
    fonts: &FontCollection,
    expansion: Option<SourceExpansion>,
) -> Result<Option<AnchoredLayout>> {
    if overlay.source_line_structure != SourceLineStructure::Semantic && expansion.is_none() {
        return Ok(None);
    }
    let translated_count = translated_line_count(&overlay.translated);
    if translated_count == 0 || translated_count != overlay.source_line_bboxes.len() {
        return Ok(None);
    }

    let [page_left, _, page_right, page_top] = *page_box;
    let page_width = page_right - page_left;
    let rect_left = page_left + clipped_x0;
    let rect_right = page_left + clipped_x1;
    let mut lines = Vec::with_capacity(translated_count);
    let mut line_xs = Vec::with_capacity(translated_count);
    let mut line_ys = Vec::with_capacity(translated_count);
    let mut pending_actual_text = String::new();

    for segment in overlay.translated.split_inclusive('\n') {
        let visible = segment.trim_end_matches(['\r', '\n']);
        if visible.trim().is_empty() {
            pending_actual_text.push_str(segment);
            continue;
        }

        let source = overlay.source_line_bboxes[lines.len()];
        let source_values = [source.x0, source.y0, source.x1, source.y1];
        if !source_values.iter().all(|value| value.is_finite())
            || source.x0 >= source.x1
            || source.y0 >= source.y1
        {
            return Ok(None);
        }
        let source_left = page_left + source.x0.clamp(clipped_x0, clipped_x1);
        let source_right = page_left + source.x1.clamp(clipped_x0, clipped_x1);
        if source_left >= source_right {
            return Ok(None);
        }
        let source_center = f32::midpoint(source_left, source_right);
        let (layout_left, layout_right, layout_width) = expansion.map_or(
            (rect_left, rect_right, rect_right - rect_left),
            |expansion| {
                let group_left = page_left + expansion.left.clamp(0.0, page_width);
                let group_right = page_left + expansion.right.clamp(0.0, page_width);
                (
                    group_left,
                    group_right,
                    expansion.max_width.min(group_right - group_left),
                )
            },
        );
        if layout_width <= 0.0 {
            return Ok(None);
        }
        let mut shaped = layout_text_with_fonts(visible, layout_width, font_size, language, fonts)?;
        if shaped.len() != 1 {
            return Ok(None);
        }
        let Some(mut line) = shaped.pop() else {
            return Ok(None);
        };
        pending_actual_text.push_str(segment);
        line.logical_text = std::mem::take(&mut pending_actual_text);
        let x = match overlay.alignment {
            TextAlignment::Left if line.is_rtl => source_right - line.width,
            TextAlignment::Left => source_left,
            TextAlignment::Center => line.width.mul_add(-0.5, source_center),
            TextAlignment::Right => source_right - line.width,
        };
        if x < layout_left - 0.001 || x + line.width > layout_right + 0.001 {
            return Ok(None);
        }
        let source_top = source.y0.clamp(clipped_y0, clipped_y1);
        let baseline = page_top - source_top - line.ascent;
        lines.push(line);
        line_xs.push(x);
        line_ys.push(baseline);
    }
    if !pending_actual_text.is_empty()
        && let Some(line) = lines.last_mut()
    {
        line.logical_text.push_str(&pending_actual_text);
    }

    Ok(Some((lines, line_xs, line_ys)))
}

impl RenderBlock {
    /// Create render data from an overlay.
    #[allow(clippy::similar_names)] // x/y clipping names mirror PDF bbox coordinates.
    fn from_overlay_with_expansion(
        overlay: &TranslationOverlay,
        page_box: &[f32; 4],
        font_size: f32,
        language: Option<&str>,
        fonts: &FontCollection,
        expansion: Option<SourceExpansion>,
    ) -> Result<Self> {
        let [page_left, page_bottom, page_right, page_top] = *page_box;
        if !page_box.iter().all(|value| value.is_finite())
            || page_left >= page_right
            || page_bottom >= page_top
        {
            return Err(Error::PdfOverlay(
                "Visible page bounds must be finite and non-empty".to_string(),
            ));
        }
        let bbox_values = [
            overlay.bbox.x0,
            overlay.bbox.y0,
            overlay.bbox.x1,
            overlay.bbox.y1,
        ];
        if !bbox_values.iter().all(|value| value.is_finite())
            || overlay.bbox.x0 >= overlay.bbox.x1
            || overlay.bbox.y0 >= overlay.bbox.y1
        {
            return Err(Error::PdfOverlay(
                "Translation bounding box must be finite and non-empty".to_string(),
            ));
        }

        // MuPDF boxes are crop-relative with a top-left origin. Intersect in
        // that coordinate system first, then use the same clipped geometry for
        // wrapping, text placement, and the opaque source cover.
        let page_width = page_right - page_left;
        let page_height = page_top - page_bottom;
        let clipped_x0 = overlay.bbox.x0.clamp(0.0, page_width);
        let clipped_x1 = overlay.bbox.x1.clamp(0.0, page_width);
        let clipped_y0 = overlay.bbox.y0.clamp(0.0, page_height);
        let clipped_y1 = overlay.bbox.y1.clamp(0.0, page_height);
        if clipped_x0 >= clipped_x1 || clipped_y0 >= clipped_y1 {
            return Err(Error::PdfOverlay(
                "Translation bounding box does not intersect the visible page".to_string(),
            ));
        }

        let x = page_left + clipped_x0;
        let top_y = page_top - clipped_y0;
        let rendered_width = clipped_x1 - clipped_x0;
        let rendered_height = clipped_y1 - clipped_y0;

        // Source line regions are authoritative only when the translator
        // demonstrably preserves the explicit break count and every translated
        // line fits on one line within its proven source-column bounds.
        // Otherwise ordinary block reflow is used.
        let anchored = source_anchored_layout(
            overlay, page_box, clipped_x0, clipped_x1, clipped_y0, clipped_y1, font_size, language,
            fonts, expansion,
        )?;
        let used_source_anchor = anchored.is_some();
        let (lines, line_xs, line_ys, font_size) = if let Some(layout) = anchored {
            let (lines, line_xs, line_ys) = layout;
            (lines, line_xs, line_ys, font_size)
        } else {
            // Fit the whole block inside its opaque cover rect: tighten the
            // leading and, when the cover cannot hold even a tightened block,
            // shrink the font (never below MIN_FONT_SIZE). The cover rect
            // geometry itself is left unchanged.
            let (mut lines, font_size, line_height) = fit_block_to_cover(
                &overlay.translated,
                rendered_width,
                rendered_height,
                font_size,
                language,
                fonts,
            )?;

            // The layout helpers already break within words at grapheme
            // boundaries, so a residual over-wide line is a single unbreakable
            // grapheme; it must never abort the whole translation. Re-layout
            // any over-wide line's text so the rest of it still wraps, and
            // keep the unbreakable unit.
            let mut index = 0;
            while index < lines.len() {
                if lines[index].width <= rendered_width + 0.001 {
                    index += 1;
                    continue;
                }
                let over_wide = lines.remove(index);
                let broken = layout_text_with_fonts(
                    &over_wide.logical_text,
                    rendered_width,
                    font_size,
                    language,
                    fonts,
                )?;
                lines.splice(index..index, broken);
                // The re-broken leading line can still be a single grapheme
                // wider than the box; it is kept (it cannot be split further).
                index += 1;
            }

            let line_xs = lines
                .iter()
                .map(|line| {
                    let remaining = (rendered_width - line.width).max(0.0);
                    let offset = match overlay.alignment {
                        TextAlignment::Center => remaining * 0.5,
                        TextAlignment::Right => remaining,
                        TextAlignment::Left if line.is_rtl => remaining,
                        TextAlignment::Left => 0.0,
                    };
                    x + offset
                })
                .collect();
            let first_baseline = top_y - lines.first().map_or(font_size, |line| line.ascent);
            let line_ys = (0..lines.len())
                .map(|index| {
                    #[allow(clippy::cast_precision_loss)]
                    let offset = index as f32 * line_height;
                    first_baseline - offset
                })
                .collect();
            (lines, line_xs, line_ys, font_size)
        };

        let rect_x = x;
        let rect_y = page_top - clipped_y1;
        let rect_width = rendered_width;
        let rect_height = rendered_height;
        Ok(Self {
            rect_x,
            rect_y,
            rect_width,
            rect_height,
            sample_bbox: overlay.bbox,
            source_group: if used_source_anchor {
                expansion.map(|value| value.group)
            } else {
                None
            },
            line_ys,
            font_size,
            lines,
            line_xs,
        })
    }

    #[cfg(test)]
    fn from_overlay(
        overlay: &TranslationOverlay,
        page_box: &[f32; 4],
        font_size: f32,
        language: Option<&str>,
    ) -> Result<Self> {
        Self::from_overlay_with_expansion(
            overlay,
            page_box,
            font_size,
            language,
            FontCollection::global(),
            None,
        )
    }
    fn text_top_y(&self) -> f32 {
        self.lines
            .iter()
            .zip(&self.line_ys)
            .map(|(line, baseline)| baseline + line.ascent)
            .reduce(f32::max)
            .unwrap_or(self.rect_y + self.rect_height)
    }

    fn text_bottom_y(&self) -> f32 {
        self.lines
            .iter()
            .zip(&self.line_ys)
            .map(|(line, baseline)| baseline - line.descent)
            .reduce(f32::min)
            .unwrap_or(self.rect_y)
    }

    /// Move rendered text without changing the exact source cover.
    fn move_text(&mut self, delta_y: f32) {
        for baseline in &mut self.line_ys {
            *baseline += delta_y;
        }
    }
}

/// Margin kept below the last baseline when fitting a block inside its cover.
const COVER_FIT_MARGIN: f32 = 0.5;

/// Line height for a laid-out block that keeps the block inside its cover
/// rect: the natural leading, tightened when the block is taller than the
/// cover, or `None` when even the tightest non-overlapping leading cannot fit
/// (the caller then shrinks the font size).
fn fitted_line_height(lines: &[PositionedLine], font_size: f32, cover_height: f32) -> Option<f32> {
    let line_height = lines
        .iter()
        .map(|line| (line.ascent + line.descent) * 1.1)
        .fold(font_size * LINE_HEIGHT_FACTOR, f32::max);
    let first_ascent = lines.first().map_or(font_size, |line| line.ascent);
    let last_descent = lines.last().map_or(0.0, |line| line.descent);
    #[allow(clippy::cast_precision_loss)]
    let needed = (lines.len().saturating_sub(1) as f32).mul_add(line_height, first_ascent)
        + last_descent
        + COVER_FIT_MARGIN;
    if needed <= cover_height {
        return Some(line_height);
    }
    if lines.len() < 2 {
        // A single line is anchored by its first baseline and has no
        // inter-line spacing to tighten; keep its natural leading.
        return Some(line_height);
    }
    #[allow(clippy::cast_precision_loss)]
    let tight =
        (cover_height - first_ascent - last_descent - COVER_FIT_MARGIN) / (lines.len() - 1) as f32;
    let no_overlap_floor = lines
        .iter()
        .map(|line| line.ascent + line.descent)
        .fold(0.0, f32::max);
    (tight >= no_overlap_floor).then_some(tight)
}

/// Fit a reflowed block's lines inside its cover rect.
///
/// The natural leading is tightened when the block is taller than the cover;
/// when the cover cannot hold even a tightened block the font size is reduced
/// (never below MIN_FONT_SIZE) and the block is re-laid out. Returns the
/// lines, the effective font size, and the line height to space them with.
fn fit_block_to_cover(
    text: &str,
    rendered_width: f32,
    cover_height: f32,
    font_size: f32,
    language: Option<&str>,
    fonts: &FontCollection,
) -> Result<(Vec<PositionedLine>, f32, f32)> {
    let layout_at = |size: f32| -> Result<(Vec<PositionedLine>, Option<f32>)> {
        let lines = layout_text_with_fonts(text, rendered_width, size, language, fonts)?;
        let fit = fitted_line_height(&lines, size, cover_height);
        Ok((lines, fit))
    };

    let (lines, fit) = layout_at(font_size)?;
    if let Some(line_height) = fit {
        return Ok((lines, font_size, line_height));
    }

    // The cover cannot hold the natural block: shrink the font (respecting
    // MIN_FONT_SIZE), tightening the leading where possible. Fitting is
    // monotone in the font size, so a midpoint search finds the largest size
    // whose block fits.
    let (mut lines, mut fit) = layout_at(MIN_FONT_SIZE)?;
    let mut low = MIN_FONT_SIZE;
    let mut high = font_size;
    for _ in 0..FIT_SEARCH_STEPS {
        let candidate = f32::midpoint(low, high);
        // Endpoint equality is the exact, deliberate termination condition:
        // f32::midpoint of adjacent floats rounds to one of them, so no
        // further bisection is possible. An epsilon comparison would change
        // the search's precision.
        #[allow(clippy::float_cmp)]
        if candidate == low || candidate == high {
            break;
        }
        let (candidate_lines, candidate_fit) = layout_at(candidate)?;
        if candidate_fit.is_some() {
            low = candidate;
            lines = candidate_lines;
            fit = candidate_fit;
        } else {
            high = candidate;
        }
    }
    let line_height = fit.unwrap_or_else(|| {
        lines
            .iter()
            .map(|line| (line.ascent + line.descent) * 1.1)
            .fold(low * LINE_HEIGHT_FACTOR, f32::max)
    });
    Ok((lines, low, line_height))
}

/// Horizontal extent of a block's placed lines. Source-anchored verse lines
/// span the whole source group even when the cover rect is narrower, so the
/// collision test must use these extents rather than the cover rect.
fn text_horizontal_bounds(block: &RenderBlock) -> (f32, f32) {
    let mut left = f32::INFINITY;
    let mut right = f32::NEG_INFINITY;
    for (line, x) in block.lines.iter().zip(&block.line_xs) {
        left = left.min(*x);
        right = right.max(*x + line.width);
    }
    if left.is_finite() {
        (left, right)
    } else {
        (block.rect_x, block.rect_x + block.rect_width)
    }
}

/// Minimum vertical gap between text blocks to prevent overlap.
const MIN_BLOCK_GAP: f32 = 8.0;

/// Shift expanded translations only when they collide in both dimensions.
///
/// Source X positions are authoritative. In particular, neighboring columns may
/// share a Y position and must not push one another down the page.
fn adjust_blocks_to_prevent_overlap(blocks: &mut [RenderBlock]) {
    if blocks.len() < 2 {
        return;
    }

    blocks.sort_by(|a, b| {
        b.text_top_y()
            .partial_cmp(&a.text_top_y())
            .unwrap_or(std::cmp::Ordering::Equal)
    });

    for index in 1..blocks.len() {
        let (preceding, current) = blocks.split_at_mut(index);
        let block = &mut current[0];
        // Anchored verse lines are laid out at the group width, which can be
        // wider than the cover rect; compare the actual placed line extents.
        let (block_left, block_right) = text_horizontal_bounds(block);
        let highest_allowed_top = preceding
            .iter()
            .filter(|other| {
                if block.source_group.is_some() && block.source_group == other.source_group {
                    return false;
                }
                let (other_left, other_right) = text_horizontal_bounds(other);
                block_left < other_right && other_left < block_right
            })
            .map(|other| other.text_bottom_y() - MIN_BLOCK_GAP)
            .reduce(f32::min);

        if let Some(highest_allowed_top) = highest_allowed_top
            && block.text_top_y() > highest_allowed_top
        {
            block.move_text(highest_allowed_top - block.text_top_y());
        }
    }
}

fn build_render_blocks(
    overlays: &[TranslationOverlay],
    page_box: &[f32; 4],
    font_size_override: Option<f32>,
    scale: f32,
    language: Option<&str>,
    fonts: &FontCollection,
) -> Result<Vec<RenderBlock>> {
    let expansions = source_expansions(overlays);
    let mut blocks: Vec<RenderBlock> = overlays
        .iter()
        .zip(expansions.iter().copied())
        .map(|(overlay, expansion)| {
            let requested = font_size_override.unwrap_or(overlay.font_size);
            if !requested.is_finite() {
                return Err(Error::PdfOverlay(
                    "Translation font size must be finite".to_string(),
                ));
            }
            let font_size = (requested * scale).clamp(MIN_FONT_SIZE, MAX_FONT_SIZE);
            RenderBlock::from_overlay_with_expansion(
                overlay, page_box, font_size, language, fonts, expansion,
            )
        })
        .collect::<Result<_>>()?;
    // Group anchoring is atomic at a given font size. If even one member
    // still needs ordinary reflow, retain ordinary collision handling for the
    // whole group so a partially anchored stanza cannot overlap itself.
    for expansion in expansions.iter().flatten() {
        let group = expansion.group;
        let fully_anchored = expansions
            .iter()
            .zip(&blocks)
            .filter(|(candidate, _)| candidate.is_some_and(|value| value.group == group))
            .all(|(_, block)| block.source_group == Some(group));
        if !fully_anchored {
            for block in &mut blocks {
                if block.source_group == Some(group) {
                    block.source_group = None;
                }
            }
        }
    }
    adjust_blocks_to_prevent_overlap(&mut blocks);
    Ok(blocks)
}

fn vertical_text_bounds(blocks: &[RenderBlock]) -> Option<(f32, f32)> {
    let top = blocks
        .iter()
        .map(RenderBlock::text_top_y)
        .reduce(f32::max)?;
    let bottom = blocks
        .iter()
        .map(RenderBlock::text_bottom_y)
        .reduce(f32::min)?;
    Some((bottom, top))
}

#[cfg(test)]
fn layout_blocks_to_page(
    overlays: &[TranslationOverlay],
    page_box: &[f32; 4],
    font_size_override: Option<f32>,
    language: Option<&str>,
) -> Result<Vec<RenderBlock>> {
    layout_blocks_to_page_with_fonts(
        overlays,
        page_box,
        font_size_override,
        language,
        FontCollection::global(),
    )
}

/// Fit every translated glyph on the visible page without truncation.
///
/// Requested sizes are preserved when possible. Bottom overflow from an
/// in-page source anchor is resolved by proportional font reduction, never by
/// moving the layout upward away from its source. A layout that starts above
/// the page may be moved downward after fitting. Impossible pages fail at the
/// minimum font size instead of clipping or abandoning source alignment.
fn layout_blocks_to_page_with_fonts(
    overlays: &[TranslationOverlay],
    page_box: &[f32; 4],
    font_size_override: Option<f32>,
    language: Option<&str>,
    fonts: &FontCollection,
) -> Result<Vec<RenderBlock>> {
    let page_bottom = page_box[1];
    let page_top = page_box[3];
    let page_height = page_top - page_bottom;
    let fits_without_upward_shift = |bottom: f32, top: f32| {
        if top > page_top {
            top - bottom <= page_height
        } else {
            bottom >= page_bottom
        }
    };

    let mut blocks =
        build_render_blocks(overlays, page_box, font_size_override, 1.0, language, fonts)?;
    let Some((mut bottom, mut top)) = vertical_text_bounds(&blocks) else {
        return Ok(blocks);
    };

    if !fits_without_upward_shift(bottom, top) {
        let minimum =
            build_render_blocks(overlays, page_box, font_size_override, 0.0, language, fonts)?;
        let (minimum_bottom, minimum_top) = vertical_text_bounds(&minimum)
            .ok_or_else(|| Error::PdfOverlay("Translation layout is empty".to_string()))?;
        if !fits_without_upward_shift(minimum_bottom, minimum_top) {
            return Err(Error::PdfOverlay(format!(
                "Translated text cannot fit page height {page_height} at minimum font size {MIN_FONT_SIZE} without moving its source anchor"
            )));
        }

        let mut fitting_scale = 0.0_f32;
        let mut overflowing_scale = 1.0_f32;
        blocks = minimum;
        for _ in 0..FIT_SEARCH_STEPS {
            let candidate_scale = f32::midpoint(fitting_scale, overflowing_scale);
            let candidate = build_render_blocks(
                overlays,
                page_box,
                font_size_override,
                candidate_scale,
                language,
                fonts,
            )?;
            let (candidate_bottom, candidate_top) = vertical_text_bounds(&candidate)
                .ok_or_else(|| Error::PdfOverlay("Translation layout is empty".to_string()))?;
            if fits_without_upward_shift(candidate_bottom, candidate_top) {
                fitting_scale = candidate_scale;
                blocks = candidate;
            } else {
                overflowing_scale = candidate_scale;
            }
        }
        (bottom, top) = vertical_text_bounds(&blocks)
            .ok_or_else(|| Error::PdfOverlay("Translation layout is empty".to_string()))?;
    }

    if top > page_top {
        let shift = page_top - top;
        for block in &mut blocks {
            block.move_text(shift);
        }
        bottom += shift;
        top += shift;
    }
    if bottom < page_bottom - 0.001 || top > page_top + 0.001 {
        return Err(Error::PdfOverlay(
            "Translation layout remains outside the visible page after fitting".to_string(),
        ));
    }
    Ok(blocks)
}

// =============================================================================
// PDF Overlay Creator
// =============================================================================

/// PDF overlay creator using lopdf.
pub struct PdfOverlay {
    /// Configuration options for overlay creation
    pub options: OverlayOptions,
    fonts: Arc<FontCollection>,
}

impl PdfOverlay {
    /// Create a new overlay creator with the given options.
    pub fn new(options: OverlayOptions) -> Self {
        Self {
            options,
            fonts: FontCollection::global_arc(),
        }
    }

    /// Create an overlay renderer using validated optional fonts from application config.
    pub fn from_config(options: OverlayOptions, config: &AppConfig) -> Result<Self> {
        Ok(Self::from_registry(
            options,
            &FontRegistry::from_config(config)?,
        ))
    }

    /// Create an overlay renderer from a previously loaded immutable font snapshot.
    pub fn from_registry(options: OverlayOptions, registry: &FontRegistry) -> Self {
        Self {
            options,
            fonts: registry.fonts(),
        }
    }

    /// Apply overlays to a single page and return a single-page PDF.
    pub fn apply_overlays(
        &self,
        pdf_bytes: &[u8],
        page_num: usize,
        overlays: &[TranslationOverlay],
    ) -> Result<Vec<u8>> {
        let fonts = self.fonts.as_ref();

        let mut doc = Document::load_mem(pdf_bytes)
            .map_err(|e| Error::Lopdf(format!("Failed to load PDF: {e}")))?;

        let pages = doc.get_pages();
        let page_index = PageIndex::try_from_page_num(page_num, pages.len())?;
        let target_page_num = page_index.as_lopdf_page_number();

        let page_id = pages.get(&target_page_num).ok_or(Error::PdfInvalidPage {
            page: page_num,
            total: pages.len(),
        })?;
        let page_id = *page_id;

        let page_obj = doc
            .get_object(page_id)
            .map_err(|e| Error::Lopdf(format!("Failed to get page object: {e}")))?;

        let geometry = get_page_geometry(&doc, page_obj)?;
        // The full-page raster is used only to sample opaque cover colors for
        // the placed blocks; when no overlay cover is drawn there is nothing
        // to sample, so skip the (up to ~4M pixel) render entirely. Covers
        // fall back to white when the raster is absent or fails to render.
        let background = (!overlays.is_empty())
            .then(|| PageBackground::render(pdf_bytes, page_num).ok())
            .flatten();

        // Create content and CID assignments from the same final shaped layout.
        let (overlay_content, encoding) =
            self.create_overlay_content(overlays, geometry, background.as_ref())?;

        fonts.embed_encodings(&mut doc, page_id, &encoding)?;

        // Append to page content
        Self::append_content_to_page(&mut doc, page_id, &overlay_content)?;

        // Strip all pages except the target to produce a single-page PDF
        keep_single_page(&mut doc, page_id)?;

        // Save document
        let mut output = Vec::new();
        doc.save_to(&mut output)
            .map_err(|e| Error::PdfSave(format!("Failed to save PDF: {e}")))?;

        Ok(output)
    }

    /// Compatibility alias for creating a translated single-page PDF.
    pub fn create_translated_page(
        &self,
        pdf_bytes: &[u8],
        page_num: usize,
        overlays: &[TranslationOverlay],
    ) -> Result<Vec<u8>> {
        self.apply_overlays(pdf_bytes, page_num, overlays)
    }

    /// Create PDF content stream for overlays.
    fn create_overlay_content(
        &self,
        overlays: &[TranslationOverlay],
        geometry: PageGeometry,
        background: Option<&PageBackground>,
    ) -> Result<(String, BTreeMap<FontId, FontEncoding>)> {
        use std::fmt::Write;

        let page_box = geometry.local_box();
        let font_size_override = self.options.font_size;

        let blocks = layout_blocks_to_page_with_fonts(
            overlays,
            &page_box,
            font_size_override,
            self.options.language.as_deref(),
            self.fonts.as_ref(),
        )?;
        let encoding = FontCollection::encodings_for(blocks.iter().flat_map(|block| {
            block.lines.iter().flat_map(|line| {
                line.glyphs
                    .iter()
                    .map(|glyph| (glyph.font_id, glyph.gid, glyph.unicode.as_deref()))
            })
        }))?;

        let mut content = String::new();

        // Save graphics state
        content.push_str("q\n");
        let [xx, xy, yx, yy, offset_x, offset_y] = geometry.content_matrix();
        let _ = writeln!(content, "{xx} {xy} {yx} {yy} {offset_x} {offset_y} cm");

        // PHASE 1: Draw confidence-checked opaque background covers.
        for block in &blocks {
            let [red, green, blue] =
                background.map_or([1.0, 1.0, 1.0], |page| page.cover_rgb(&block.sample_bbox));
            let _ = writeln!(content, "{red} {green} {blue} rg");
            let _ = writeln!(
                content,
                "{} {} {} {} re f",
                block.rect_x, block.rect_y, block.rect_width, block.rect_height
            );
        }

        // PHASE 2: Draw ALL translated text on top
        let (r, g, b) = (
            self.options.text_color.r,
            self.options.text_color.g,
            self.options.text_color.b,
        );
        let _ = writeln!(content, "{r} {g} {b} rg");
        // Reset text rendering mode to fill (0) - OCR layers use invisible mode (3)
        content.push_str("0 Tr\n");

        for block in &blocks {
            for ((line, line_x), baseline_y) in
                block.lines.iter().zip(&block.line_xs).zip(&block.line_ys)
            {
                let _ = writeln!(
                    content,
                    "/Span << /PDFTranslator true /ActualText <{}> >> BDC",
                    actual_text_hex(&line.logical_text)
                );
                content.push_str("BT\n");
                for glyph in &line.glyphs {
                    debug_assert!(glyph.x_advance.is_finite() && glyph.y_advance.is_finite());
                    let cid = FontCollection::cid_for(
                        &encoding,
                        glyph.font_id,
                        glyph.gid,
                        glyph.unicode.as_deref(),
                    )?;
                    let glyph_x = line_x + glyph.x;
                    let glyph_y = baseline_y + glyph.y;
                    let _ = writeln!(
                        content,
                        "/{} {} Tf",
                        self.fonts.resource_name(glyph.font_id),
                        block.font_size
                    );
                    let _ = writeln!(content, "1 0 0 1 {glyph_x} {glyph_y} Tm");
                    let _ = writeln!(content, "<{cid:04X}> Tj");
                }
                content.push_str("ET\nEMC\n");
            }
        }

        // Restore graphics state
        content.push_str("Q\n");

        Ok((content, encoding))
    }

    /// Append content stream to a page.
    fn append_content_to_page(doc: &mut Document, page_id: ObjectId, content: &str) -> Result<()> {
        let content_stream = Stream::new(lopdf::Dictionary::new(), content.as_bytes().to_vec());

        let content_id = doc.add_object(Object::Stream(content_stream));

        // Snapshot the existing Contents before any mutable borrow; a direct
        // Contents stream (legal PDF, some writers emit it) must be promoted
        // to an indirect object so both streams survive the array rewrite.
        let existing_contents = match doc.get_object(page_id) {
            Ok(Object::Dictionary(dict)) => dict.get(b"Contents").ok().cloned(),
            _ => None,
        };
        let promoted_id = match &existing_contents {
            Some(Object::Stream(stream)) => Some(doc.add_object(Object::Stream(stream.clone()))),
            _ => None,
        };

        let page = doc
            .get_object_mut(page_id)
            .map_err(|e| Error::Lopdf(format!("Failed to get page: {e}")))?;

        if let Object::Dictionary(dict) = page {
            match existing_contents {
                Some(Object::Reference(existing_id)) => {
                    let contents_array = Object::Array(vec![
                        Object::Reference(existing_id),
                        Object::Reference(content_id),
                    ]);
                    dict.set("Contents", contents_array);
                }
                Some(Object::Array(mut arr)) => {
                    arr.push(Object::Reference(content_id));
                    dict.set("Contents", Object::Array(arr));
                }
                Some(Object::Stream(_)) => {
                    // Invariant: `promoted_id` is `Some` exactly when
                    // `existing_contents` was a direct stream, which is what
                    // this arm matches (the stream was promoted above).
                    if let Some(promoted_id) = promoted_id {
                        let contents_array = Object::Array(vec![
                            Object::Reference(promoted_id),
                            Object::Reference(content_id),
                        ]);
                        dict.set("Contents", contents_array);
                    }
                }
                _ => {
                    dict.set("Contents", Object::Reference(content_id));
                }
            }
        }

        Ok(())
    }
}
fn actual_text_hex(text: &str) -> String {
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    let mut output = String::with_capacity(4 + text.len() * 4);
    output.push_str("FEFF");
    for unit in text.encode_utf16() {
        for shift in [12, 8, 4, 0] {
            output.push(char::from(HEX[usize::from((unit >> shift) & 0xF)]));
        }
    }
    output
}

// =============================================================================
// Helper Functions
// =============================================================================

/// Get the effective CropBox, MediaBox fallback, and rotation from the page tree.
fn get_page_geometry(doc: &Document, page_obj: &Object) -> Result<PageGeometry> {
    let mut current = page_obj;
    let mut visited = HashSet::new();
    let mut crop_box = None;
    let mut media_box = None;
    let mut rotation = None;

    loop {
        let Object::Dictionary(dictionary) = current else {
            return Err(Error::Lopdf(
                "Page tree object is not a dictionary".to_string(),
            ));
        };

        if crop_box.is_none()
            && let Ok(value) = dictionary.get(b"CropBox")
        {
            crop_box = Some(parse_page_box(doc, value, "CropBox")?);
        }
        if media_box.is_none()
            && let Ok(value) = dictionary.get(b"MediaBox")
        {
            media_box = Some(parse_page_box(doc, value, "MediaBox")?);
        }
        if rotation.is_none()
            && let Ok(value) = dictionary.get(b"Rotate")
        {
            rotation = Some(parse_page_rotation(doc, value)?);
        }

        match dictionary.get(b"Parent").ok() {
            Some(Object::Reference(parent_id)) => {
                if !visited.insert(*parent_id) {
                    return Err(Error::Lopdf(format!(
                        "Cycle in page Parent chain at {parent_id:?}"
                    )));
                }
                current = doc.get_object(*parent_id).map_err(|error| {
                    Error::Lopdf(format!("Failed to get Pages node {parent_id:?}: {error}"))
                })?;
            }
            Some(_) => {
                return Err(Error::Lopdf(
                    "Page Parent is not an indirect reference".to_string(),
                ));
            }
            None => break,
        }
    }

    let visible_box = crop_box.or(media_box).ok_or_else(|| {
        Error::Lopdf("Page tree does not define an inherited MediaBox".to_string())
    })?;
    Ok(PageGeometry {
        visible_box,
        rotation: rotation.unwrap_or(0),
    })
}

fn parse_page_box(doc: &Document, object: &Object, name: &str) -> Result<[f32; 4]> {
    let mut object = object;
    let mut visited = HashSet::new();
    while let Object::Reference(object_id) = object {
        if !visited.insert(*object_id) {
            return Err(Error::Lopdf(format!(
                "Cycle while resolving {name} at {object_id:?}"
            )));
        }
        object = doc.get_object(*object_id).map_err(|error| {
            Error::Lopdf(format!("Failed to resolve {name} {object_id:?}: {error}"))
        })?;
    }

    let Object::Array(values) = object else {
        return Err(Error::Lopdf(format!("{name} is not an array")));
    };
    if values.len() != 4 {
        return Err(Error::Lopdf(format!(
            "{name} must contain four numbers, found {}",
            values.len()
        )));
    }

    let mut parsed = [0.0_f32; 4];
    for (index, value) in values.iter().enumerate() {
        parsed[index] = match value {
            #[allow(clippy::cast_precision_loss)]
            Object::Integer(number) => *number as f32,
            Object::Real(number) => *number,
            _ => {
                return Err(Error::Lopdf(format!(
                    "{name} entry {} is not numeric",
                    index + 1
                )));
            }
        };
    }
    if !parsed.iter().all(|coordinate| coordinate.is_finite())
        || parsed[2] <= parsed[0]
        || parsed[3] <= parsed[1]
    {
        return Err(Error::Lopdf(format!(
            "{name} does not define finite positive bounds"
        )));
    }
    Ok(parsed)
}

fn parse_page_rotation(doc: &Document, object: &Object) -> Result<i64> {
    let mut object = object;
    let mut visited = HashSet::new();
    while let Object::Reference(object_id) = object {
        if !visited.insert(*object_id) {
            return Err(Error::Lopdf(format!(
                "Cycle while resolving Rotate at {object_id:?}"
            )));
        }
        object = doc.get_object(*object_id).map_err(|error| {
            Error::Lopdf(format!("Failed to resolve Rotate {object_id:?}: {error}"))
        })?;
    }

    let Object::Integer(rotation) = object else {
        return Err(Error::Lopdf("Rotate is not an integer".to_string()));
    };
    let rotation = rotation.rem_euclid(360);
    match rotation {
        0 | 90 | 180 | 270 => Ok(rotation),
        _ => Err(Error::Lopdf(format!(
            "Rotate must be a multiple of 90, found {rotation}"
        ))),
    }
}

/// Materialize every standard inheritable page attribute before reparenting.
///
/// Values are cloned as PDF objects, so indirect Resources and box objects
/// remain indirect rather than being flattened or re-created.
fn materialize_inheritable_page_attributes(
    doc: &mut Document,
    target_page_id: ObjectId,
) -> Result<()> {
    const ATTRIBUTES: [&[u8]; 4] = [b"Resources", b"MediaBox", b"CropBox", b"Rotate"];

    let mut values: BTreeMap<&'static [u8], Object> = BTreeMap::new();
    let mut visited = HashSet::new();
    let mut current_id = target_page_id;

    loop {
        if !visited.insert(current_id) {
            return Err(Error::Lopdf(format!(
                "Cycle in page Parent chain at {current_id:?}"
            )));
        }

        let current = doc.get_object(current_id).map_err(|error| {
            Error::Lopdf(format!(
                "Failed to get page tree object {current_id:?}: {error}"
            ))
        })?;
        let Object::Dictionary(dictionary) = current else {
            return Err(Error::Lopdf(
                "Page tree object is not a dictionary".to_string(),
            ));
        };

        for name in ATTRIBUTES {
            if !values.contains_key(name)
                && let Ok(value) = dictionary.get(name)
            {
                values.insert(name, value.clone());
            }
        }

        match dictionary.get(b"Parent").ok() {
            Some(Object::Reference(parent_id)) => current_id = *parent_id,
            Some(_) => {
                return Err(Error::Lopdf(
                    "Page Parent is not an indirect reference".to_string(),
                ));
            }
            None => break,
        }
    }

    let page = doc
        .get_object_mut(target_page_id)
        .map_err(|error| Error::Lopdf(format!("Failed to get page: {error}")))?;
    let Object::Dictionary(page) = page else {
        return Err(Error::Lopdf("Page object is not a dictionary".to_string()));
    };
    for (name, value) in values {
        page.set(name, value);
    }

    Ok(())
}

/// Restructure a document to contain only a single page.
///
/// Modifies the Pages tree to reference only the target page,
/// making this a single-page PDF for efficient storage and combining.
fn keep_single_page(doc: &mut Document, target_page_id: ObjectId) -> Result<()> {
    materialize_inheritable_page_attributes(doc, target_page_id)?;
    // Find the root catalog
    let root_ref = doc
        .trailer
        .get(b"Root")
        .map_err(|e| Error::Lopdf(format!("No Root in trailer: {e}")))?;

    let catalog_id = match root_ref {
        Object::Reference(id) => *id,
        _ => return Err(Error::Lopdf("Root is not a reference".to_string())),
    };

    let pages_id = {
        let catalog = doc
            .get_object(catalog_id)
            .map_err(|e| Error::Lopdf(format!("Failed to get catalog: {e}")))?;
        match catalog {
            Object::Dictionary(dict) => match dict.get(b"Pages") {
                Ok(Object::Reference(id)) => *id,
                _ => return Err(Error::Lopdf("Catalog has no Pages reference".to_string())),
            },
            _ => return Err(Error::Lopdf("Catalog is not a dictionary".to_string())),
        }
    };

    // Update the Pages tree to only contain the target page
    if let Ok(Object::Dictionary(pages_dict)) = doc.get_object_mut(pages_id) {
        pages_dict.set(
            "Kids",
            Object::Array(vec![Object::Reference(target_page_id)]),
        );
        pages_dict.set("Count", Object::Integer(1));
    }

    // Update the page's Parent to point to the Pages node
    if let Ok(Object::Dictionary(page_dict)) = doc.get_object_mut(target_page_id) {
        page_dict.set("Parent", Object::Reference(pages_id));
    }

    Ok(())
}

// =============================================================================
// PDF Combining
// =============================================================================

fn dictionary_is_type(dictionary: &lopdf::Dictionary, expected: &[u8]) -> bool {
    matches!(dictionary.get(b"Type"), Ok(Object::Name(name)) if name == expected)
}

fn remap_object_references(object: &mut Object, replacements: &BTreeMap<ObjectId, ObjectId>) {
    match object {
        Object::Reference(object_id) => {
            if let Some(replacement) = replacements.get(object_id) {
                *object_id = *replacement;
            }
        }
        Object::Array(objects) => {
            for object in objects {
                remap_object_references(object, replacements);
            }
        }
        Object::Dictionary(dictionary) => {
            for (_, object) in dictionary.iter_mut() {
                remap_object_references(object, replacements);
            }
        }
        Object::Stream(stream) => {
            for (_, object) in &mut stream.dict {
                remap_object_references(object, replacements);
            }
        }
        _ => {}
    }
}

fn apply_object_replacements(document: &mut Document, replacements: &BTreeMap<ObjectId, ObjectId>) {
    if replacements.is_empty() {
        return;
    }
    for object in document.objects.values_mut() {
        remap_object_references(object, replacements);
    }
    for (_, object) in &mut document.trailer {
        remap_object_references(object, replacements);
    }
    for duplicate in replacements.keys() {
        document.objects.remove(duplicate);
    }
}

const FONT_STREAM_ENCODING_KEYS: [&[u8]; 3] = [b"Filter", b"DecodeParms", b"Length1"];

fn consume_hash_field(context: &mut Sha256, value: &[u8]) {
    context.update(u64::try_from(value.len()).unwrap_or(u64::MAX).to_be_bytes());
    context.update(value);
}

fn consume_pdf_dictionary(context: &mut Sha256, dictionary: &lopdf::Dictionary) {
    context.update(
        u64::try_from(dictionary.len())
            .unwrap_or(u64::MAX)
            .to_be_bytes(),
    );
    for (key, value) in dictionary {
        consume_hash_field(context, key);
        consume_pdf_object(context, value);
    }
}

fn consume_pdf_object(context: &mut Sha256, object: &Object) {
    match object {
        Object::Null => context.update([0]),
        Object::Boolean(value) => context.update([1, u8::from(*value)]),
        Object::Integer(value) => {
            context.update([2]);
            context.update(value.to_be_bytes());
        }
        Object::Real(value) => {
            context.update([3]);
            context.update(value.to_bits().to_be_bytes());
        }
        Object::Name(value) => {
            context.update([4]);
            consume_hash_field(context, value);
        }
        Object::String(value, format) => {
            context.update([
                5,
                match format {
                    lopdf::StringFormat::Literal => 0,
                    lopdf::StringFormat::Hexadecimal => 1,
                },
            ]);
            consume_hash_field(context, value);
        }
        Object::Array(values) => {
            context.update([6]);
            context.update(
                u64::try_from(values.len())
                    .unwrap_or(u64::MAX)
                    .to_be_bytes(),
            );
            for value in values {
                consume_pdf_object(context, value);
            }
        }
        Object::Dictionary(dictionary) => {
            context.update([7]);
            consume_pdf_dictionary(context, dictionary);
        }
        Object::Stream(value) => {
            context.update([8]);
            consume_pdf_dictionary(context, &value.dict);
            consume_hash_field(context, &value.content);
        }
        Object::Reference((object_number, generation)) => {
            context.update([9]);
            context.update(object_number.to_be_bytes());
            context.update(generation.to_be_bytes());
        }
    }
}

fn embedded_font_stream_fingerprint(stream: &Stream) -> [u8; 32] {
    let mut context = Sha256::new();
    consume_hash_field(&mut context, b"pdf-translator-encoded-font-v2");
    consume_hash_field(&mut context, &stream.content);
    for key in FONT_STREAM_ENCODING_KEYS {
        consume_hash_field(&mut context, key);
        match stream.dict.get(key) {
            Ok(value) => {
                context.update([1]);
                consume_pdf_object(&mut context, value);
            }
            Err(_) => context.update([0]),
        }
    }
    context.finalize().into()
}

fn embedded_font_streams_are_identical(left: &Stream, right: &Stream) -> bool {
    left.content == right.content
        && FONT_STREAM_ENCODING_KEYS
            .iter()
            .all(|key| left.dict.get(key).ok() == right.dict.get(key).ok())
}

fn font_descriptor_fingerprint(dictionary: &lopdf::Dictionary) -> [u8; 32] {
    let mut context = Sha256::new();
    consume_hash_field(&mut context, b"pdf-translator-font-descriptor-v1");
    consume_pdf_dictionary(&mut context, dictionary);
    context.finalize().into()
}

/// Share immutable embedded TrueType programs and their descriptors after
/// independently-produced pages have been imported into the final document.
///
/// Page-local CID encodings remain untouched: their CIDToGIDMap, widths and
/// ToUnicode CMap still describe the shaped glyphs emitted on that page.
fn deduplicate_embedded_true_type_fonts(document: &mut Document) {
    let descriptor_font_files: Vec<(ObjectId, ObjectId)> = document
        .objects
        .iter()
        .filter_map(|(descriptor_id, object)| {
            let dictionary = object.as_dict().ok()?;
            if !dictionary_is_type(dictionary, b"FontDescriptor") {
                return None;
            }
            let Object::Reference(font_file_id) = dictionary.get(b"FontFile2").ok()? else {
                return None;
            };
            Some((*descriptor_id, *font_file_id))
        })
        .collect();

    let mut canonical_programs: BTreeMap<[u8; 32], Vec<ObjectId>> = BTreeMap::new();
    let mut seen_font_file_ids = HashSet::new();
    let mut font_file_replacements = BTreeMap::new();
    for (_, font_file_id) in &descriptor_font_files {
        if !seen_font_file_ids.insert(*font_file_id)
            || font_file_replacements.contains_key(font_file_id)
        {
            continue;
        }
        let Ok(Object::Stream(stream)) = document.get_object(*font_file_id) else {
            continue;
        };
        let fingerprint = embedded_font_stream_fingerprint(stream);
        let canonical_id = canonical_programs
            .get(&fingerprint)
            .into_iter()
            .flatten()
            .copied()
            .find(|canonical_id| {
                let Ok(Object::Stream(canonical)) = document.get_object(*canonical_id) else {
                    return false;
                };
                embedded_font_streams_are_identical(stream, canonical)
            });
        if let Some(canonical_id) = canonical_id {
            font_file_replacements.insert(*font_file_id, canonical_id);
        } else {
            canonical_programs
                .entry(fingerprint)
                .or_default()
                .push(*font_file_id);
        }
    }
    apply_object_replacements(document, &font_file_replacements);

    let mut canonical_descriptors: BTreeMap<[u8; 32], Vec<ObjectId>> = BTreeMap::new();
    let mut descriptor_replacements = BTreeMap::new();
    for (descriptor_id, _) in descriptor_font_files {
        let Ok(Object::Dictionary(dictionary)) = document.get_object(descriptor_id) else {
            continue;
        };
        let fingerprint = font_descriptor_fingerprint(dictionary);
        let canonical_id = canonical_descriptors
            .get(&fingerprint)
            .into_iter()
            .flatten()
            .copied()
            .find(|canonical_id| {
                matches!(
                    document.get_object(*canonical_id),
                    Ok(Object::Dictionary(canonical)) if canonical == dictionary
                )
            });
        if let Some(canonical_id) = canonical_id {
            descriptor_replacements.insert(descriptor_id, canonical_id);
        } else {
            canonical_descriptors
                .entry(fingerprint)
                .or_default()
                .push(descriptor_id);
        }
    }
    apply_object_replacements(document, &descriptor_replacements);
}

/// Combine multiple single-page PDFs into one document.
pub fn combine_pdfs(pages: &[Vec<u8>]) -> Result<Vec<u8>> {
    use std::collections::BTreeMap;

    if pages.is_empty() {
        return Err(Error::PdfOverlay("No pages to combine".to_string()));
    }

    if pages.len() == 1 {
        return Ok(pages[0].clone());
    }

    let mut max_id: u32 = 1;
    let mut documents_pages: BTreeMap<ObjectId, Object> = BTreeMap::new();
    let mut documents_objects: BTreeMap<ObjectId, Object> = BTreeMap::new();
    let mut document = Document::with_version("1.5");

    for (i, page_bytes) in pages.iter().enumerate() {
        let mut doc = Document::load_mem(page_bytes)
            .map_err(|e| Error::Lopdf(format!("Failed to load page {}: {}", i + 1, e)))?;

        doc.renumber_objects_with(max_id);
        // The renumbered objects occupy [max_id, max_id + len); the next free
        // id is the sum of renumbered object counts. doc.max_id is the ORIGINAL
        // file maximum, which lags that sum when the source has id gaps, so it
        // cannot be used as the next starting id.
        max_id = max_id.saturating_add(u32::try_from(doc.objects.len()).map_err(|_| {
            Error::PdfOverlay("Combined PDF exceeds the object id range".to_string())
        })?);

        let source_pages = doc.get_pages();
        for &page_id in source_pages.values() {
            if let Ok(page_obj) = doc.get_object(page_id) {
                documents_pages.insert(page_id, page_obj.clone());
            }
        }

        for (object_id, object) in doc.objects {
            match object.type_name().unwrap_or(b"") {
                b"Catalog" | b"Pages" | b"Page" | b"Outlines" | b"Outline" => {}
                _ => {
                    documents_objects.insert(object_id, object);
                }
            }
        }
    }

    for (object_id, object) in documents_objects {
        document.objects.insert(object_id, object);
    }

    // new_object_id() allocates from document.max_id + 1; raise the
    // destination's counter past every imported object so the freshly
    // allocated Pages and Catalog ids cannot overwrite imported objects.
    document.max_id = max_id;

    let pages_id = document.new_object_id();

    for (obj_id, object) in &documents_pages {
        if let Object::Dictionary(dict) = object {
            let mut new_dict = dict.clone();
            new_dict.set("Parent", Object::Reference(pages_id));
            document
                .objects
                .insert(*obj_id, Object::Dictionary(new_dict));
        }
    }

    let kids: Vec<Object> = documents_pages
        .keys()
        .map(|&id| Object::Reference(id))
        .collect();

    #[allow(clippy::cast_possible_truncation)]
    let total_pages = documents_pages.len() as u32;

    let pages_dict_obj = lopdf::Dictionary::from_iter([
        ("Type", Object::Name(b"Pages".to_vec())),
        ("Kids", Object::Array(kids)),
        ("Count", Object::Integer(i64::from(total_pages))),
    ]);
    document
        .objects
        .insert(pages_id, Object::Dictionary(pages_dict_obj));

    let catalog_id = document.new_object_id();
    let catalog_dict_obj = lopdf::Dictionary::from_iter([
        ("Type", Object::Name(b"Catalog".to_vec())),
        ("Pages", Object::Reference(pages_id)),
    ]);
    document
        .objects
        .insert(catalog_id, Object::Dictionary(catalog_dict_obj));

    document.trailer.set("Root", Object::Reference(catalog_id));

    deduplicate_embedded_true_type_fonts(&mut document);

    #[allow(clippy::cast_possible_truncation)]
    let new_max_id = document.objects.len() as u32;
    document.max_id = new_max_id;

    document.renumber_objects();
    document.compress();

    let mut output = Vec::new();
    document
        .save_to(&mut output)
        .map_err(|e| Error::PdfSave(format!("Failed to save combined PDF: {e}")))?;

    Ok(output)
}

// =============================================================================
// Tests
// =============================================================================

#[cfg(test)]
#[allow(clippy::float_cmp, clippy::unwrap_used)]
mod tests {
    use super::*;
    use lopdf::content::{Content, Operation};

    fn create_test_pdf(page_text: &str) -> Vec<u8> {
        let mut doc = Document::with_version("1.5");
        let page_tree_id = doc.new_object_id();

        let font_id = doc.add_object(lopdf::Dictionary::from_iter([
            ("Type", Object::Name(b"Font".to_vec())),
            ("Subtype", Object::Name(b"Type1".to_vec())),
            ("BaseFont", Object::Name(b"Helvetica".to_vec())),
        ]));

        let resources_id = doc.add_object(lopdf::Dictionary::from_iter([(
            "Font",
            Object::Dictionary(lopdf::Dictionary::from_iter([(
                "F1",
                Object::Reference(font_id),
            )])),
        )]));

        let content = Content {
            operations: vec![
                Operation::new("BT", vec![]),
                Operation::new("Tf", vec!["F1".into(), 24.into()]),
                Operation::new("Td", vec![100.into(), 700.into()]),
                Operation::new("Tj", vec![Object::string_literal(page_text)]),
                Operation::new("ET", vec![]),
            ],
        };

        let content_bytes = content.encode().unwrap_or_default();
        let content_id = doc.add_object(Stream::new(lopdf::Dictionary::new(), content_bytes));

        let single_page_id = doc.add_object(lopdf::Dictionary::from_iter([
            ("Type", Object::Name(b"Page".to_vec())),
            ("Parent", Object::Reference(page_tree_id)),
            ("Contents", Object::Reference(content_id)),
            ("Resources", Object::Reference(resources_id)),
            (
                "MediaBox",
                Object::Array(vec![0.into(), 0.into(), 612.into(), 792.into()]),
            ),
        ]));

        let page_tree = lopdf::Dictionary::from_iter([
            ("Type", Object::Name(b"Pages".to_vec())),
            (
                "Kids",
                Object::Array(vec![Object::Reference(single_page_id)]),
            ),
            ("Count", Object::Integer(1)),
        ]);
        doc.objects
            .insert(page_tree_id, Object::Dictionary(page_tree));

        let catalog_id = doc.add_object(lopdf::Dictionary::from_iter([
            ("Type", Object::Name(b"Catalog".to_vec())),
            ("Pages", Object::Reference(page_tree_id)),
        ]));
        doc.trailer.set("Root", Object::Reference(catalog_id));

        let mut output = Vec::new();
        doc.save_to(&mut output).unwrap_or_default();
        output
    }

    fn translation_overlay(
        bbox: BoundingBox,
        translated: &str,
        font_size: f32,
    ) -> TranslationOverlay {
        TranslationOverlay {
            bbox,
            original: "source".to_string(),

            translated: translated.to_string(),
            font_size,
            alignment: TextAlignment::Left,
            source_line_bboxes: Vec::new(),
            source_line_structure: SourceLineStructure::Visual,
        }
    }

    fn assert_close(actual: f32, expected: f32) {
        assert!(
            (actual - expected).abs() < 0.001,
            "expected {expected}, got {actual}"
        );
    }

    #[test]
    fn adjacent_centered_verse_uses_proven_source_column_for_line_layout() {
        let page_box = [0.0, 0.0, 240.0, 240.0];
        let widths = [120.0, 40.0, 120.0, 40.0];
        let translated = ["First verse", "All summer", "Third verse", "Cry hunger"];
        let overlays = widths
            .iter()
            .zip(translated)
            .zip([20.0, 38.0, 56.0, 74.0])
            .map(|((width, text), y0)| {
                let bbox =
                    BoundingBox::new(100.0 - width * 0.5, y0, 100.0 + width * 0.5, y0 + 12.0);
                let mut overlay = translation_overlay(bbox, text, 12.0);
                overlay.alignment = TextAlignment::Center;
                overlay.source_line_bboxes = vec![bbox];
                overlay.source_line_structure = SourceLineStructure::Semantic;
                overlay
            })
            .collect::<Vec<_>>();

        let blocks = layout_blocks_to_page(&overlays, &page_box, None, None).unwrap();

        assert_eq!(blocks.len(), overlays.len());
        assert!(blocks.iter().all(|block| block.lines.len() == 1));
        for block in &blocks {
            let line_center = block.lines[0].width.mul_add(0.5, block.line_xs[0]);
            assert_close(line_center, 100.0);
            assert!(block.line_xs[0] >= 40.0 - 0.001);
            assert!(block.line_xs[0] + block.lines[0].width <= 160.0 + 0.001);
            assert_close(block.text_top_y(), block.rect_y + block.rect_height);
        }
        let mut cover_widths = blocks
            .iter()
            .map(|block| block.rect_width)
            .collect::<Vec<_>>();
        cover_widths.sort_by(f32::total_cmp);
        assert_eq!(cover_widths, vec![40.0, 40.0, 120.0, 120.0]);
    }

    #[test]
    fn verse_expansion_never_crosses_neighboring_columns() {
        let mut overlays = Vec::new();
        for (index, y0) in [20.0, 38.0, 56.0].into_iter().enumerate() {
            for center in [60.0, 200.0] {
                let width = if index == 1 { 30.0 } else { 80.0 };
                let bbox =
                    BoundingBox::new(center - width * 0.5, y0, center + width * 0.5, y0 + 12.0);
                let mut overlay = translation_overlay(bbox, "A translated line", 12.0);
                overlay.alignment = TextAlignment::Center;
                overlay.source_line_bboxes = vec![bbox];
                overlay.source_line_structure = SourceLineStructure::Semantic;
                overlays.push(overlay);
            }
        }

        let expansions = source_expansions(&overlays);

        for (index, expansion) in expansions.into_iter().enumerate() {
            let Some(expansion) = expansion else {
                assert!(
                    expansion.is_some(),
                    "each three-line column should be verse"
                );
                continue;
            };
            if index % 2 == 0 {
                assert_close(expansion.left, 20.0);
                assert_close(expansion.right, 100.0);
            } else {
                assert_close(expansion.left, 160.0);
                assert_close(expansion.right, 240.0);
            }
            assert_close(expansion.max_width, 80.0);
        }
    }

    #[test]
    fn prose_and_line_count_mismatches_receive_no_expansion() {
        let mut prose = translation_overlay(
            BoundingBox::new(20.0, 20.0, 180.0, 80.0),
            "A paragraph that kept\nits ordinary line breaks",
            12.0,
        );
        prose.source_line_bboxes = vec![
            BoundingBox::new(20.0, 20.0, 180.0, 32.0),
            BoundingBox::new(20.0, 40.0, 150.0, 52.0),
        ];
        let mut mismatch = prose.clone();
        mismatch.translated = "A reflowed paragraph".to_string();

        let expansions = source_expansions(&[prose, mismatch]);

        assert_eq!(expansions.len(), 2);
        assert!(expansions.iter().all(Option::is_none));
    }

    #[test]
    fn three_adjacent_one_line_prose_blocks_do_not_form_source_group() {
        let overlays = [80.0_f32, 40.0, 100.0]
            .into_iter()
            .zip([20.0_f32, 37.0, 54.0])
            .map(|(width, y0)| {
                let bbox = BoundingBox::new(
                    width.mul_add(-0.5, 100.0),
                    y0,
                    width.mul_add(0.5, 100.0),
                    y0 + 11.0,
                );
                let mut overlay = translation_overlay(bbox, "ordinary translated prose", 12.0);
                overlay.alignment = TextAlignment::Center;
                overlay.source_line_bboxes = vec![bbox];
                overlay
            })
            .collect::<Vec<_>>();

        let expansions = source_expansions(&overlays);

        assert!(expansions.iter().all(Option::is_none));
        let blocks =
            layout_blocks_to_page(&overlays, &[0.0, 0.0, 240.0, 240.0], None, None).unwrap();
        assert!(blocks.iter().all(|block| block.source_group.is_none()));
    }

    fn page_geometry(visible_box: [f32; 4], rotation: i64) -> PageGeometry {
        PageGeometry {
            visible_box,
            rotation,
        }
    }

    #[test]
    fn crop_box_origin_and_rotation_map_mupdf_space_to_pdf_space() {
        let crop_box = [30.0, 50.0, 390.0, 580.0];
        let page = Object::Dictionary(lopdf::Dictionary::from_iter([
            (
                "MediaBox",
                Object::Array(vec![10.into(), 20.into(), 410.into(), 620.into()]),
            ),
            (
                "CropBox",
                Object::Array(vec![30.into(), 50.into(), 390.into(), 580.into()]),
            ),
            ("Rotate", Object::Integer(90)),
        ]));
        let doc = Document::with_version("1.5");
        let parsed = get_page_geometry(&doc, &page).unwrap();

        assert_eq!(parsed.visible_box, crop_box);
        assert_eq!(parsed.rotation, 90);
        assert_eq!(parsed.local_box(), [0.0, 0.0, 530.0, 360.0]);
        assert_eq!(parsed.content_matrix(), [0.0, 1.0, -1.0, 0.0, 390.0, 50.0]);
        assert_eq!(
            page_geometry(crop_box, 180).content_matrix(),
            [-1.0, 0.0, 0.0, -1.0, 390.0, 580.0]
        );
        assert_eq!(
            page_geometry(crop_box, 270).content_matrix(),
            [0.0, -1.0, 1.0, 0.0, 30.0, 580.0]
        );

        let overlay = translation_overlay(BoundingBox::new(70.0, 71.0, 100.0, 80.0), "TEST", 12.0);
        let unrotated = page_geometry(crop_box, 0);
        let block =
            RenderBlock::from_overlay(&overlay, &unrotated.local_box(), overlay.font_size, None)
                .unwrap();
        assert_close(block.rect_x, 70.0);
        assert!(
            block
                .line_ys
                .first()
                .is_some_and(|baseline| *baseline < 456.0)
        );
        assert_close(block.rect_x, 70.0);
        assert_close(block.rect_width, 30.0);

        let content = PdfOverlay::new(OverlayOptions::default())
            .create_overlay_content(&[overlay], unrotated, None)
            .unwrap()
            .0;
        assert!(content.contains("1 0 0 1 30 50 cm"));
        assert!(content.lines().any(|line| line.ends_with(" Tm")));
    }

    #[test]
    fn render_block_wraps_and_covers_only_source_width() {
        let font_size = 13.0;
        let source_width = layout_text("alpha beta", 500.0, font_size, None).unwrap()[0].width;
        let overlay = translation_overlay(
            BoundingBox::new(100.0, 80.0, 100.0 + source_width, 100.0),
            "alpha beta gamma delta",
            font_size,
        );

        let block = RenderBlock::from_overlay(&overlay, &[0.0, 0.0, 612.0, 792.0], font_size, None)
            .unwrap();

        assert!(
            block.lines.len() > 1,
            "translation should wrap in its source block"
        );
        assert!(
            block
                .lines
                .iter()
                .all(|line| line.width <= source_width + 0.001)
        );
        assert_close(block.rect_width, source_width);
        assert_close(block.rect_x, overlay.bbox.x0);
        assert_close(block.rect_x + block.rect_width, overlay.bbox.x1);

        let edge_overlay = translation_overlay(
            BoundingBox::new(600.0, 80.0, 620.0, 100.0),
            "edge",
            font_size,
        );
        let edge_block =
            RenderBlock::from_overlay(&edge_overlay, &[0.0, 0.0, 612.0, 792.0], font_size, None)
                .unwrap();
        assert_close(edge_block.rect_x, 600.0);
        assert_close(edge_block.rect_width, 12.0);
    }

    #[test]
    fn edge_and_malformed_bboxes_are_clipped_or_rejected_consistently() {
        let page_box = [0.0, 0.0, 100.0, 100.0];
        let edge_overlay =
            translation_overlay(BoundingBox::new(-20.0, -10.0, 60.0, 110.0), "edge", 13.0);
        let edge_block =
            RenderBlock::from_overlay(&edge_overlay, &page_box, edge_overlay.font_size, None)
                .unwrap();

        assert_close(edge_block.rect_x, 0.0);
        assert_close(edge_block.rect_y, 0.0);
        assert_close(edge_block.rect_width, 60.0);
        assert_close(edge_block.rect_height, 100.0);
        assert_close(edge_block.sample_bbox.x0, -20.0);
        assert_close(edge_block.sample_bbox.y0, -10.0);
        assert_close(edge_block.sample_bbox.x1, 60.0);
        assert_close(edge_block.sample_bbox.y1, 110.0);
        for (line, line_x) in edge_block.lines.iter().zip(&edge_block.line_xs) {
            assert!(*line_x >= page_box[0]);
            assert!(*line_x + line.width <= page_box[2] + 0.001);
        }

        let non_finite =
            translation_overlay(BoundingBox::new(f32::NAN, 10.0, 50.0, 30.0), "bad", 13.0);
        assert!(matches!(
            RenderBlock::from_overlay(&non_finite, &page_box, non_finite.font_size, None),
            Err(Error::PdfOverlay(reason))
                if reason == "Translation bounding box must be finite and non-empty"
        ));

        let off_page = translation_overlay(BoundingBox::new(110.0, 10.0, 130.0, 30.0), "bad", 13.0);
        assert!(matches!(
            RenderBlock::from_overlay(&off_page, &page_box, off_page.font_size, None),
            Err(Error::PdfOverlay(reason))
                if reason == "Translation bounding box does not intersect the visible page"
        ));
    }

    #[test]
    fn rendered_lines_follow_typed_source_alignment() {
        let page_box = [0.0, 0.0, 300.0, 300.0];
        let bbox = BoundingBox::new(40.0, 40.0, 240.0, 80.0);
        let text = "short\nconsiderably longer";

        for (alignment, factor) in [
            (TextAlignment::Left, 0.0),
            (TextAlignment::Center, 0.5),
            (TextAlignment::Right, 1.0),
        ] {
            let mut overlay = translation_overlay(bbox, text, 13.0);
            overlay.alignment = alignment;
            let block = RenderBlock::from_overlay(&overlay, &page_box, 13.0, None).unwrap();
            for (line, line_x) in block.lines.iter().zip(&block.line_xs) {
                let expected = (bbox.width() - line.width)
                    .max(0.0)
                    .mul_add(factor, bbox.x0);
                assert_close(*line_x, expected);
            }
        }
    }

    #[test]
    fn matching_translation_lines_follow_uneven_source_regions() {
        let page_box = [0.0, 0.0, 300.0, 300.0];
        let bbox = BoundingBox::new(40.0, 30.0, 260.0, 130.0);
        let source_lines = vec![
            BoundingBox::new(45.0, 35.0, 130.0, 48.0),
            BoundingBox::new(72.0, 62.0, 185.0, 75.0),
            BoundingBox::new(53.0, 101.0, 150.0, 114.0),
        ];
        let mut overlay = translation_overlay(bbox, "First verse\nSecond\nThird verse", 12.0);
        overlay.source_line_bboxes = source_lines.clone();
        overlay.source_line_structure = SourceLineStructure::Semantic;

        let block = RenderBlock::from_overlay(&overlay, &page_box, 12.0, None).unwrap();

        assert_eq!(block.lines.len(), source_lines.len());
        assert_eq!(block.line_xs, vec![45.0, 72.0, 53.0]);
        for ((line, baseline), source) in block.lines.iter().zip(&block.line_ys).zip(&source_lines)
        {
            assert_close(*baseline + line.ascent, page_box[3] - source.y0);
        }
    }

    #[test]
    fn changed_translation_line_count_falls_back_to_block_reflow() {
        let page_box = [0.0, 0.0, 300.0, 300.0];
        let bbox = BoundingBox::new(40.0, 30.0, 260.0, 130.0);
        let mut overlay = translation_overlay(bbox, "One paragraph with\nonly two lines", 12.0);
        overlay.source_line_bboxes = vec![
            BoundingBox::new(45.0, 35.0, 130.0, 48.0),
            BoundingBox::new(72.0, 62.0, 185.0, 75.0),
            BoundingBox::new(53.0, 101.0, 150.0, 114.0),
        ];
        overlay.source_line_structure = SourceLineStructure::Semantic;

        let block = RenderBlock::from_overlay(&overlay, &page_box, 12.0, None).unwrap();

        assert_eq!(block.lines.len(), 2);
        assert!(block.line_xs.iter().all(|x| (*x - bbox.x0).abs() < 0.001));
        let first_gap = block.line_ys[0] - block.line_ys[1];
        assert!(first_gap < 25.0, "fallback should use paragraph leading");
    }

    #[test]
    fn centered_rtl_line_honors_explicit_alignment() {
        let page_box = [0.0, 0.0, 300.0, 300.0];
        let bbox = BoundingBox::new(40.0, 40.0, 240.0, 80.0);
        let mut centered_rtl = translation_overlay(bbox, "عنوان مركزي", 13.0);
        centered_rtl.alignment = TextAlignment::Center;
        let rtl_block =
            RenderBlock::from_overlay(&centered_rtl, &page_box, 13.0, Some("ar")).unwrap();
        assert!(rtl_block.lines[0].is_rtl);
        let expected = (bbox.width() - rtl_block.lines[0].width)
            .max(0.0)
            .mul_add(0.5, bbox.x0);
        assert_close(rtl_block.line_xs[0], expected);
    }

    #[test]
    fn vertical_source_covers_never_expand_into_adjacent_marks() {
        let upper = translation_overlay(
            BoundingBox::new(20.0, 100.0, 180.0, 120.0),
            "translation that wraps onto several rendered lines",
            16.0,
        );
        let lower = translation_overlay(
            BoundingBox::new(20.0, 120.5, 180.0, 140.5),
            "another translation that also wraps and collides",
            16.0,
        );
        let blocks =
            layout_blocks_to_page(&[upper, lower], &[0.0, 0.0, 200.0, 300.0], None, None).unwrap();
        let mut covers: Vec<(f32, f32)> = blocks
            .iter()
            .map(|block| (block.rect_y, block.rect_y + block.rect_height))
            .collect();
        covers.sort_by(|left, right| left.0.partial_cmp(&right.0).unwrap());

        assert_close(covers[0].1, 179.5);
        assert_close(covers[1].0, 180.0);
        assert!(covers[0].1 <= covers[1].0);
    }

    #[test]
    fn vertical_overflow_reduces_without_abandoning_source_anchor() {
        let translated = "one two three four five six seven eight nine ten";
        let overlay = translation_overlay(BoundingBox::new(0.0, 5.0, 80.0, 20.0), translated, 24.0);
        let page_box = [0.0, 0.0, 80.0, 90.0];
        let blocks = layout_blocks_to_page(&[overlay], &page_box, None, None).unwrap();
        let block = &blocks[0];
        assert_close(block.text_top_y(), page_box[3] - 5.0);
        assert!(block.font_size < 24.0);
        assert!(block.font_size >= MIN_FONT_SIZE);
        assert!(block.text_bottom_y() >= page_box[1] - 0.001);
        assert!(block.text_top_y() <= page_box[3] + 0.001);
        let preserved: String = block
            .lines
            .iter()
            .map(|line| line.logical_text.as_str())
            .collect();
        assert_eq!(preserved, translated);

        let bottom_overlay =
            translation_overlay(BoundingBox::new(0.0, 95.0, 80.0, 100.0), "bottom", 12.0);
        assert!(matches!(
            layout_blocks_to_page(
                &[bottom_overlay],
                &[0.0, 0.0, 80.0, 100.0],
                None,
                None
            ),
            Err(Error::PdfOverlay(reason)) if reason.contains("source anchor")
        ));
    }

    #[test]
    fn in_page_verse_shrinks_to_keep_top_anchor_and_bottom_visible() {
        let page_box = [0.0, 0.0, 300.0, 300.0];
        let translated = [
            "First translated verse",
            "Second translated verse",
            "Third translated verse",
            "Fourth translated verse",
            "Fifth translated verse",
            "Sixth translated verse",
            "Seventh translated verse",
            "Eighth translated verse",
            "Ninth translated verse",
            "Final translated verse",
        ]
        .join("\n");
        let mut overlay = translation_overlay(
            BoundingBox::new(20.0, 70.0, 280.0, 299.0),
            &translated,
            18.0,
        );
        overlay.source_line_bboxes = (0..10)
            .map(|index| {
                #[allow(clippy::cast_precision_loss)]
                let y0 = (index as f32).mul_add(24.0, 70.0);
                BoundingBox::new(25.0, y0, 220.0, y0 + 14.0)
            })
            .collect();
        overlay.source_line_structure = SourceLineStructure::Semantic;

        let blocks = layout_blocks_to_page(&[overlay], &page_box, None, None).unwrap();
        let block = &blocks[0];

        assert!(block.font_size < 18.0);
        assert!(block.font_size >= MIN_FONT_SIZE);
        assert_close(block.text_top_y(), page_box[3] - 70.0);
        assert!(block.text_bottom_y() >= page_box[1] - 0.001);
        let preserved: String = block
            .lines
            .iter()
            .map(|line| line.logical_text.as_str())
            .collect();
        assert_eq!(preserved, translated);
    }

    #[test]
    fn top_overflow_repositions_without_losing_source_cover() {
        let top_overlay = translation_overlay(BoundingBox::new(0.0, -5.0, 80.0, 5.0), "top", 12.0);
        let top_repositioned =
            layout_blocks_to_page(&[top_overlay], &[0.0, 0.0, 80.0, 100.0], None, None).unwrap();
        assert_close(top_repositioned[0].font_size, 12.0);
        assert!(top_repositioned[0].text_top_y() <= 100.001);
        assert!(top_repositioned[0].rect_y + top_repositioned[0].rect_height >= 100.0);
    }

    #[test]
    fn collision_adjustment_keeps_both_blocks_visible() {
        let upper = translation_overlay(
            BoundingBox::new(10.0, 10.0, 100.0, 25.0),
            "upper line",
            12.0,
        );
        let lower = translation_overlay(
            BoundingBox::new(10.0, 15.0, 100.0, 30.0),
            "lower line",
            12.0,
        );
        let blocks =
            layout_blocks_to_page(&[upper, lower], &[0.0, 0.0, 120.0, 200.0], None, None).unwrap();

        assert!(blocks[1].text_top_y() <= blocks[0].text_bottom_y() - MIN_BLOCK_GAP + 0.001);
        assert!(blocks.iter().all(|block| block.text_bottom_y() >= -0.001));
    }

    #[test]
    fn unbreakable_wide_word_never_aborts_the_translation() {
        let page_box = [0.0, 0.0, 300.0, 300.0];
        // A single word far wider than the box used to abort the whole
        // translation; it must instead be broken within the word so every
        // valid bbox produces output.
        let bbox = BoundingBox::new(40.0, 40.0, 70.0, 70.0);
        let overlay = translation_overlay(bbox, "Antidisestablishmentarianism", 20.0);
        let block = RenderBlock::from_overlay(&overlay, &page_box, 20.0, None).unwrap();

        assert!(
            block.lines.len() > 1,
            "wide word must be broken across lines"
        );
        assert!(
            block.lines.iter().all(|line| line.width <= 30.0 + 0.001),
            "every broken line must fit the rendered width"
        );
        let preserved: String = block
            .lines
            .iter()
            .map(|line| line.logical_text.as_str())
            .collect();
        assert_eq!(preserved, "Antidisestablishmentarianism");
    }

    #[test]
    fn multi_line_block_fits_inside_its_cover_rect() {
        let page_box = [0.0, 0.0, 200.0, 300.0];
        let bbox = BoundingBox::new(20.0, 100.0, 180.0, 120.0);
        let overlay = translation_overlay(
            bbox,
            "translation that wraps onto several rendered lines",
            16.0,
        );
        let block = RenderBlock::from_overlay(&overlay, &page_box, 16.0, None).unwrap();

        // Cover rect geometry is preserved...
        assert_close(block.rect_x, 20.0);
        assert_close(block.rect_y, 180.0);
        assert_close(block.rect_width, 160.0);
        assert_close(block.rect_height, 20.0);
        // ...while the whole block now fits inside it.
        assert!(block.lines.len() > 1, "test needs a wrapped block");
        assert!(block.font_size < 16.0, "font must shrink to fit the cover");
        assert!(block.font_size >= MIN_FONT_SIZE);
        assert!(block.text_top_y() <= block.rect_y + block.rect_height + 0.001);
        assert!(block.text_bottom_y() >= block.rect_y - 0.001);
        let preserved: String = block
            .lines
            .iter()
            .map(|line| line.logical_text.as_str())
            .collect();
        assert_eq!(
            preserved,
            "translation that wraps onto several rendered lines"
        );
    }

    #[test]
    fn collision_adjustment_uses_laid_out_lines_not_cover_rects() {
        fn single_line_block(
            rect_x: f32,
            rect_y: f32,
            rect_width: f32,
            rect_height: f32,
            line_x: f32,
            line_width: f32,
            baseline: f32,
        ) -> RenderBlock {
            RenderBlock {
                rect_x,
                rect_y,
                rect_width,
                rect_height,
                sample_bbox: BoundingBox::new(
                    rect_x,
                    rect_y,
                    rect_x + rect_width,
                    rect_y + rect_height,
                ),
                source_group: None,
                line_ys: vec![baseline],
                font_size: 12.0,
                lines: vec![PositionedLine {
                    logical_text: String::new(),
                    glyphs: Vec::new(),
                    width: line_width,
                    is_rtl: false,
                    ascent: 12.0,
                    descent: 3.0,
                }],
                line_xs: vec![line_x],
            }
        }

        // Upper block: its placed line spans [10, 110] while its cover rect
        // only spans [40, 80] (like an anchored verse line laid out at group
        // width). Lower block: its cover rect [5, 15] does not overlap the
        // upper cover rect at all, but its line [5, 13] overlaps the upper
        // placed line, so the collision test must still shift it down.
        let wide_line = single_line_block(40.0, 200.0, 40.0, 20.0, 10.0, 100.0, 205.0);
        let narrow = single_line_block(5.0, 180.0, 10.0, 12.0, 5.0, 8.0, 185.0);

        let mut blocks = vec![wide_line, narrow];
        adjust_blocks_to_prevent_overlap(&mut blocks);

        let lower = &blocks[1];
        assert!(
            lower.line_ys[0] < 185.0,
            "line overlap must push the lower block down even when cover rects do not overlap"
        );
        assert!(
            lower.text_top_y() <= blocks[0].text_bottom_y() - MIN_BLOCK_GAP + 0.001,
            "placed lines must keep the block gap"
        );
    }

    #[test]
    fn impossible_vertical_fit_fails_instead_of_clipping() {
        let overlay = translation_overlay(BoundingBox::new(0.0, 0.0, 50.0, 4.0), "visible", 12.0);
        let result = layout_blocks_to_page(&[overlay], &[0.0, 0.0, 50.0, 4.0], None, None);
        assert!(matches!(result, Err(Error::PdfOverlay(reason)) if reason.contains("cannot fit")));
    }

    #[test]
    fn emitted_glyphs_use_the_measured_shaping_run() {
        let overlay =
            translation_overlay(BoundingBox::new(20.0, 20.0, 220.0, 50.0), "office", 18.0);
        let measured = layout_text("office", 200.0, 18.0, None).unwrap();
        let glyph_count: usize = measured.iter().map(|line| line.glyphs.len()).sum();
        let content = PdfOverlay::new(OverlayOptions::default())
            .create_overlay_content(&[overlay], page_geometry([0.0, 0.0, 300.0, 300.0], 0), None)
            .unwrap()
            .0;

        assert_eq!(
            content.lines().filter(|line| line.ends_with(" Tj")).count(),
            glyph_count
        );
        assert!(content.contains("/ActualText"));
    }

    #[test]
    fn near_adjacent_columns_do_not_erase_or_shift_each_other() {
        let left = translation_overlay(
            BoundingBox::new(50.0, 100.0, 150.0, 120.0),
            "one two three four five six seven",
            12.0,
        );
        let right = translation_overlay(
            BoundingBox::new(150.5, 100.0, 250.5, 120.0),
            "eight nine ten eleven twelve",
            12.0,
        );
        let mut blocks = vec![
            RenderBlock::from_overlay(&left, &[0.0, 0.0, 612.0, 792.0], left.font_size, None)
                .unwrap(),
            RenderBlock::from_overlay(&right, &[0.0, 0.0, 612.0, 792.0], right.font_size, None)
                .unwrap(),
        ];
        let left_block = blocks
            .iter()
            .find(|block| (block.rect_x - left.bbox.x0).abs() < f32::EPSILON)
            .map_or(f32::NAN, |block| block.rect_x + block.rect_width);
        assert!(
            left_block <= right.bbox.x0,
            "left cover must not erase the adjacent column"
        );
        let original_positions: Vec<(f32, Vec<f32>)> = blocks
            .iter()
            .map(|block| (block.rect_x, block.line_ys.clone()))
            .collect();

        adjust_blocks_to_prevent_overlap(&mut blocks);

        for (x, line_ys) in original_positions {
            let actual_line_ys = blocks
                .iter()
                .find(|block| (block.rect_x - x).abs() < 0.001)
                .map(|block| &block.line_ys);
            assert_eq!(actual_line_ys, Some(&line_ys));
        }
    }

    #[test]
    fn overlay_content_preserves_block_font_sizes_and_override_precedence() {
        let overlays = vec![
            translation_overlay(BoundingBox::new(50.0, 100.0, 200.0, 130.0), "Title", 21.0),
            translation_overlay(BoundingBox::new(50.0, 300.0, 200.0, 330.0), "Body", 9.0),
        ];
        let geometry = page_geometry([0.0, 0.0, 612.0, 792.0], 0);

        let source_sized = PdfOverlay::new(OverlayOptions::default())
            .create_overlay_content(&overlays, geometry, None)
            .unwrap()
            .0;
        assert!(source_sized.contains("/FTransLatin 21 Tf"));
        assert!(source_sized.contains("/FTransLatin 9 Tf"));
        assert!(source_sized.lines().any(|line| line.ends_with(" Tm")));

        let overridden = PdfOverlay::new(OverlayOptions {
            font_size: Some(17.0),
            ..OverlayOptions::default()
        })
        .create_overlay_content(&overlays, geometry, None)
        .unwrap()
        .0;
        assert!(overridden.matches("/FTransLatin 17 Tf").count() >= 2);
        assert!(!overridden.contains("/FTransLatin 21 Tf"));
        assert!(!overridden.contains("/FTransLatin 9 Tf"));
    }

    #[test]
    fn overlay_font_sizes_are_clamped_to_extraction_range() {
        let overlays = vec![
            translation_overlay(BoundingBox::new(10.0, 10.0, 100.0, 30.0), "small", 2.0),
            translation_overlay(BoundingBox::new(10.0, 100.0, 100.0, 120.0), "large", 80.0),
        ];
        let content = PdfOverlay::new(OverlayOptions::default())
            .create_overlay_content(&overlays, page_geometry([0.0, 0.0, 612.0, 792.0], 0), None)
            .unwrap()
            .0;

        assert!(content.contains("/FTransLatin 6 Tf"));
        assert!(content.contains("/FTransLatin 36 Tf"));
    }

    #[test]
    fn overlay_rejects_non_finite_font_size() {
        let overlays = vec![translation_overlay(
            BoundingBox::new(10.0, 10.0, 100.0, 30.0),
            "text",
            f32::NAN,
        )];

        let result = PdfOverlay::new(OverlayOptions::default()).create_overlay_content(
            &overlays,
            page_geometry([0.0, 0.0, 612.0, 792.0], 0),
            None,
        );

        assert!(
            matches!(result, Err(Error::PdfOverlay(reason)) if reason == "Translation font size must be finite")
        );
    }

    #[test]
    fn test_word_wrap_basic() {
        let width = layout_text("Hello world this", 500.0, 13.0, None).unwrap()[0].width;
        let lines = layout_text("Hello world this is a test", width, 13.0, None).unwrap();
        assert!(lines.len() >= 2, "text should wrap into multiple lines");
        let preserved: String = lines
            .iter()
            .map(|line| line.logical_text.as_str())
            .collect();
        assert_eq!(preserved, "Hello world this is a test");
    }

    #[test]
    fn test_word_wrap_empty() {
        let lines = layout_text("", 200.0, 13.0, None).unwrap();
        assert_eq!(lines.len(), 1);
        assert_eq!(lines[0].logical_text, "");
    }

    #[test]
    fn test_word_wrap_long_word() {
        let lines = layout_text("Superlongword", 40.0, 13.0, None).unwrap();
        assert!(lines.len() >= 2, "long word should be broken across lines");
        let joined: String = lines
            .iter()
            .map(|line| line.logical_text.as_str())
            .collect();
        assert_eq!(joined, "Superlongword");
    }

    #[test]
    fn test_word_wrap_preserves_combining_graphemes() {
        let word = "e\u{301}e\u{301}";
        let width = layout_text("e\u{301}", 100.0, 13.0, None).unwrap()[0].width + 0.01;
        let lines = layout_text(word, width, 13.0, None).unwrap();
        let logical: Vec<&str> = lines
            .iter()
            .map(|line| line.logical_text.as_str())
            .collect();

        assert_eq!(logical, vec!["e\u{301}", "e\u{301}"]);
        assert_eq!(logical.concat(), word);
    }

    #[test]
    fn test_word_wrap_rejects_uncovered_emoji_grapheme() {
        let family = "👩\u{200d}👩\u{200d}👧\u{200d}👦";
        let result = layout_text(family, 500.0, 13.0, None);

        assert!(
            matches!(result, Err(Error::PdfOverlay(reason)) if reason.contains("do not cover grapheme"))
        );
    }

    #[test]
    fn test_word_wrap_preserves_forced_verse_breaks() {
        let lines = layout_text("Roses are red\nViolets are blue", 500.0, 13.0, None).unwrap();
        let logical: Vec<&str> = lines
            .iter()
            .map(|line| line.logical_text.as_str())
            .collect();
        assert_eq!(logical, vec!["Roses are red\n", "Violets are blue"]);
    }

    #[test]
    fn test_word_wrap_preserves_blank_stanza_lines_and_crlf() {
        let lines = layout_text("First line\r\n\r\nSecond line", 500.0, 13.0, None).unwrap();
        let logical: Vec<&str> = lines
            .iter()
            .map(|line| line.logical_text.as_str())
            .collect();
        assert_eq!(logical, vec!["First line\r\n", "\r\n", "Second line"]);
    }

    #[test]
    fn test_combine_pdfs_empty() {
        let result = combine_pdfs(&[]);
        assert!(result.is_err());
    }

    #[test]
    fn test_combine_pdfs_single() {
        let pdf1 = create_test_pdf("Page 1");
        let result = combine_pdfs(std::slice::from_ref(&pdf1));
        assert!(result.is_ok());
        assert_eq!(result.unwrap(), pdf1);
    }

    #[test]
    fn test_combine_pdfs_multiple() {
        let pdf1 = create_test_pdf("Page 1");
        let pdf2 = create_test_pdf("Page 2");
        let pdf3 = create_test_pdf("Page 3");

        let result = combine_pdfs(&[pdf1, pdf2, pdf3]);
        assert!(result.is_ok());

        let combined_bytes = result.unwrap();
        let combined_doc = Document::load_mem(&combined_bytes).unwrap();
        let pages = combined_doc.get_pages();
        assert_eq!(pages.len(), 3, "Combined PDF should have 3 pages");
    }

    #[test]
    #[allow(clippy::expect_used)]
    fn append_content_promotes_direct_stream_contents() {
        let mut doc = Document::with_version("1.5");
        let page_id = doc.add_object(lopdf::Dictionary::from_iter([
            ("Type", Object::Name(b"Page".to_vec())),
            (
                "Contents",
                Object::Stream(Stream::new(
                    lopdf::Dictionary::new(),
                    b"original direct content".to_vec(),
                )),
            ),
        ]));

        PdfOverlay::append_content_to_page(&mut doc, page_id, "overlay content").unwrap();

        let page = doc.get_object(page_id).unwrap();
        let contents = page.as_dict().unwrap().get(b"Contents").unwrap();
        let array = contents.as_array().expect("Contents must become an array");
        assert_eq!(
            array.len(),
            2,
            "direct stream must be promoted, not replaced"
        );
        let first = array[0].as_reference().expect("promoted original stream");
        let second = array[1].as_reference().expect("appended stream");
        let first_stream = doc.get_object(first).unwrap().as_stream().unwrap();
        assert_eq!(
            first_stream.decompressed_content().unwrap(),
            b"original direct content"
        );
        let second_stream = doc.get_object(second).unwrap().as_stream().unwrap();
        assert_eq!(
            second_stream.decompressed_content().unwrap(),
            b"overlay content"
        );
    }

    /// Minimal single-page PDF whose object numbers are laid out unusually:
    /// the Font is object 1 (a kept object that lands at renumbered id 1)
    /// and the numbering contains a gap, so combining must track renumbered
    /// object counts rather than the file's original max id.
    fn create_test_pdf_unusual_object_layout(page_text: &str) -> Vec<u8> {
        let mut doc = Document::with_version("1.5");

        let font_id = doc.add_object(lopdf::Dictionary::from_iter([
            ("Type", Object::Name(b"Font".to_vec())),
            ("Subtype", Object::Name(b"Type1".to_vec())),
            ("BaseFont", Object::Name(b"Helvetica".to_vec())),
        ]));

        // Reserve (but never store) an object id so the file's original max id
        // exceeds its object count.
        let _gap_id = doc.new_object_id();

        let resources_id = doc.add_object(lopdf::Dictionary::from_iter([(
            "Font",
            Object::Dictionary(lopdf::Dictionary::from_iter([(
                "F1",
                Object::Reference(font_id),
            )])),
        )]));

        let content_bytes = {
            let content = Content {
                operations: vec![
                    Operation::new("BT", vec![]),
                    Operation::new("Tf", vec!["F1".into(), 24.into()]),
                    Operation::new("Td", vec![100.into(), 700.into()]),
                    Operation::new("Tj", vec![Object::string_literal(page_text)]),
                    Operation::new("ET", vec![]),
                ],
            };
            content.encode().unwrap_or_default()
        };
        let first_content_id = doc.add_object(Stream::new(lopdf::Dictionary::new(), content_bytes));
        let second_content_id = doc.add_object(Stream::new(lopdf::Dictionary::new(), Vec::new()));

        let page_tree_id = doc.new_object_id();

        let single_page_id = doc.add_object(lopdf::Dictionary::from_iter([
            ("Type", Object::Name(b"Page".to_vec())),
            ("Parent", Object::Reference(page_tree_id)),
            (
                "Contents",
                Object::Array(vec![
                    Object::Reference(first_content_id),
                    Object::Reference(second_content_id),
                ]),
            ),
            ("Resources", Object::Reference(resources_id)),
            (
                "MediaBox",
                Object::Array(vec![0.into(), 0.into(), 612.into(), 792.into()]),
            ),
        ]));

        doc.objects.insert(
            page_tree_id,
            Object::Dictionary(lopdf::Dictionary::from_iter([
                ("Type", Object::Name(b"Pages".to_vec())),
                (
                    "Kids",
                    Object::Array(vec![Object::Reference(single_page_id)]),
                ),
                ("Count", Object::Integer(1)),
            ])),
        );

        let catalog_id = doc.add_object(lopdf::Dictionary::from_iter([
            ("Type", Object::Name(b"Catalog".to_vec())),
            ("Pages", Object::Reference(page_tree_id)),
        ]));
        doc.trailer.set("Root", Object::Reference(catalog_id));

        let mut output = Vec::new();
        doc.save_to(&mut output).unwrap_or_default();
        output
    }

    #[test]
    #[allow(clippy::expect_used)]
    fn combine_pdfs_avoids_object_id_collisions_across_documents() {
        let pdf1 = create_test_pdf_unusual_object_layout("Page 1");
        let pdf2 = create_test_pdf_unusual_object_layout("Page 2");

        let combined_bytes = combine_pdfs(&[pdf1, pdf2]).expect("combined PDF");
        let combined = Document::load_mem(&combined_bytes).expect("combined PDF reopens");

        let pages = combined.get_pages();
        assert_eq!(pages.len(), 2, "combined PDF should have 2 pages");

        for (_, page_id) in pages {
            let page = combined.get_object(page_id).expect("page object");
            let dictionary = page.as_dict().expect("page dictionary");
            let contents = dictionary.get(b"Contents").expect("Contents");
            let contents = contents.as_array().expect("Contents must be an array");
            assert_eq!(contents.len(), 2, "page must keep its two content streams");
            for content in contents {
                let stream_id = content.as_reference().expect("content stream reference");
                combined
                    .get_object(stream_id)
                    .expect("content stream object")
                    .as_stream()
                    .expect("content stream");
            }
        }

        // The trailer Root must resolve to a real Catalog whose Pages tree has
        // Kids pointing at real Page dictionaries; a clobbered object id would
        // make Root resolve to the object that replaced the Catalog instead.
        let root_id = combined
            .trailer
            .get(b"Root")
            .expect("Root")
            .as_reference()
            .expect("Root reference");
        let root = combined.get_object(root_id).expect("catalog object");
        let root = root.as_dict().expect("catalog dictionary");
        assert!(matches!(root.get(b"Type"), Ok(Object::Name(name)) if name == b"Catalog"));
        let pages_ref = root
            .get(b"Pages")
            .expect("Pages")
            .as_reference()
            .expect("Pages reference");
        let pages_dict = combined
            .get_object(pages_ref)
            .expect("pages object")
            .as_dict()
            .expect("pages dictionary");
        assert!(matches!(pages_dict.get(b"Type"), Ok(Object::Name(name)) if name == b"Pages"));
        let kids = pages_dict
            .get(b"Kids")
            .expect("Kids")
            .as_array()
            .expect("Kids array");
        assert_eq!(kids.len(), 2);
        for kid in kids {
            let kid_id = kid.as_reference().expect("kid reference");
            let kid_dict = combined
                .get_object(kid_id)
                .expect("kid object")
                .as_dict()
                .expect("kid dictionary");
            assert!(matches!(kid_dict.get(b"Type"), Ok(Object::Name(name)) if name == b"Page"));
            // The kept font (object 1 in the source layout) must still resolve
            // as a Font; it used to be overwritten by the freshly allocated
            // Pages or Catalog id.
            let resources_ref = kid_dict
                .get(b"Resources")
                .expect("Resources")
                .as_reference()
                .expect("Resources reference");
            let resources = combined
                .get_object(resources_ref)
                .expect("resources object")
                .as_dict()
                .expect("resources dictionary");
            let font_dict = resources
                .get(b"Font")
                .expect("Font")
                .as_dict()
                .expect("Font dictionary");
            let f1_ref = font_dict
                .get(b"F1")
                .expect("F1")
                .as_reference()
                .expect("F1 reference");
            let font = combined
                .get_object(f1_ref)
                .expect("font object")
                .as_dict()
                .expect("font dictionary");
            assert!(matches!(font.get(b"Type"), Ok(Object::Name(name)) if name == b"Font"));
        }
    }

    #[test]
    #[allow(clippy::expect_used)]
    fn font_dedup_uses_encoded_bytes_and_encoding_dictionary_without_decompression() {
        fn add_font(
            document: &mut Document,
            filter: &[u8],
            uncompressed_length: i64,
        ) -> (ObjectId, ObjectId) {
            let font_file_id = document.add_object(Object::Stream(Stream::new(
                lopdf::Dictionary::from_iter([
                    ("Filter", Object::Name(filter.to_vec())),
                    ("Length1", Object::Integer(uncompressed_length)),
                ]),
                b"deliberately invalid compressed font data".to_vec(),
            )));
            let descriptor_id = document.add_object(lopdf::Dictionary::from_iter([
                ("Type", Object::Name(b"FontDescriptor".to_vec())),
                ("FontName", Object::Name(b"TestFace".to_vec())),
                ("FontFile2", Object::Reference(font_file_id)),
            ]));
            (font_file_id, descriptor_id)
        }

        let mut document = Document::with_version("1.7");
        let (canonical_file, canonical_descriptor) = add_font(&mut document, b"FlateDecode", 123);
        let (duplicate_file, duplicate_descriptor) = add_font(&mut document, b"FlateDecode", 123);
        let (different_filter_file, different_filter_descriptor) =
            add_font(&mut document, b"ASCIIHexDecode", 123);
        let (different_length_file, different_length_descriptor) =
            add_font(&mut document, b"FlateDecode", 124);

        deduplicate_embedded_true_type_fonts(&mut document);

        assert!(document.get_object(canonical_file).is_ok());
        assert!(document.get_object(canonical_descriptor).is_ok());
        assert!(document.get_object(duplicate_file).is_err());
        assert!(document.get_object(duplicate_descriptor).is_err());
        assert!(document.get_object(different_filter_file).is_ok());
        assert!(document.get_object(different_filter_descriptor).is_ok());
        assert!(document.get_object(different_length_file).is_ok());
        assert!(document.get_object(different_length_descriptor).is_ok());
    }

    #[test]
    #[allow(clippy::expect_used, clippy::panic)]
    fn combined_two_page_translation_shares_only_immutable_font_objects() {
        let overlay = PdfOverlay::new(OverlayOptions::default());
        let translations = ["שלום سلام Alpha ⏱", "עברית مرحبا Beta ⏱"];
        let translated_pages: Vec<Vec<u8>> = translations
            .iter()
            .map(|translation| {
                let source = create_test_pdf("");
                overlay
                    .apply_overlays(
                        &source,
                        0,
                        &[translation_overlay(
                            BoundingBox::new(72.0, 100.0, 400.0, 145.0),
                            translation,
                            18.0,
                        )],
                    )
                    .expect("translated page")
            })
            .collect();
        let separate_size: usize = translated_pages.iter().map(Vec::len).sum();
        let largest_page = translated_pages.iter().map(Vec::len).max().unwrap_or(0);
        let combined_bytes = combine_pdfs(&translated_pages).expect("combined translated PDF");
        assert!(
            combined_bytes.len().saturating_sub(largest_page) < 200_000,
            "the second page must add less than 200KB after sharing fonts: largest={largest_page}, combined={}",
            combined_bytes.len()
        );
        assert!(
            combined_bytes.len() + 300_000 < separate_size,
            "combination must eliminate at least one duplicate compressed font set: separate={separate_size}, combined={}",
            combined_bytes.len()
        );

        let combined = Document::load_mem(&combined_bytes).expect("load combined PDF");
        assert_eq!(combined.get_pages().len(), translations.len());

        let descriptors: Vec<_> = combined
            .objects
            .iter()
            .filter_map(|(object_id, object)| {
                let dictionary = object.as_dict().ok()?;
                dictionary_is_type(dictionary, b"FontDescriptor")
                    .then_some((*object_id, dictionary))
            })
            .collect();
        assert_eq!(
            descriptors.len(),
            4,
            "each of the four used faces must have one shared descriptor"
        );

        let font_file_ids: HashSet<_> = descriptors
            .iter()
            .map(|(_, dictionary)| {
                let Object::Reference(object_id) =
                    dictionary.get(b"FontFile2").expect("TrueType font program")
                else {
                    panic!("FontFile2 must be an indirect reference");
                };
                *object_id
            })
            .collect();
        assert_eq!(
            font_file_ids.len(),
            4,
            "the final document must contain one full program per used bundled face"
        );
        let embedded_bytes: usize = font_file_ids
            .iter()
            .map(|object_id| {
                combined
                    .get_object(*object_id)
                    .expect("font program")
                    .as_stream()
                    .expect("font stream")
                    .decompressed_content()
                    .expect("decompressed font")
                    .len()
            })
            .sum();
        assert!(
            (1_500_000..1_700_000).contains(&embedded_bytes),
            "expected exactly the four bundled full fonts, got {embedded_bytes} decoded bytes"
        );

        let type0_fonts: Vec<_> = combined
            .objects
            .values()
            .filter_map(|object| {
                let dictionary = object.as_dict().ok()?;
                matches!(dictionary.get(b"Subtype"), Ok(Object::Name(name)) if name == b"Type0")
                    .then_some(dictionary)
            })
            .collect();
        assert_eq!(
            type0_fonts.len(),
            translations.len() * 4,
            "each page must retain its four page-local face encodings"
        );
        let to_unicode_ids: HashSet<_> = type0_fonts
            .iter()
            .map(|dictionary| {
                let Object::Reference(object_id) =
                    dictionary.get(b"ToUnicode").expect("page ToUnicode CMap")
                else {
                    panic!("ToUnicode must be an indirect reference");
                };
                *object_id
            })
            .collect();
        assert_eq!(
            to_unicode_ids.len(),
            translations.len() * 4,
            "page-specific ToUnicode CMaps must not be merged"
        );

        let cid_font_ids: HashSet<_> = type0_fonts
            .iter()
            .map(|dictionary| {
                let descendant_fonts = dictionary
                    .get(b"DescendantFonts")
                    .expect("DescendantFonts")
                    .as_array()
                    .expect("DescendantFonts array");
                let Object::Reference(object_id) =
                    descendant_fonts.first().expect("CIDFontType2 reference")
                else {
                    panic!("CIDFontType2 must be an indirect reference");
                };
                *object_id
            })
            .collect();
        assert_eq!(
            cid_font_ids.len(),
            translations.len() * 4,
            "page-specific CIDFontType2 dictionaries must not be merged"
        );
        for cid_font_id in cid_font_ids {
            let cid_font = combined
                .get_object(cid_font_id)
                .expect("CID font")
                .as_dict()
                .expect("CID font dictionary");
            let widths = cid_font
                .get(b"W")
                .expect("CID widths")
                .as_array()
                .expect("W array");
            assert_eq!(widths.first(), Some(&Object::Integer(1)));
            let width_count = widths
                .get(1)
                .expect("consecutive widths")
                .as_array()
                .expect("width array")
                .len();
            let Object::Reference(cid_to_gid_id) =
                cid_font.get(b"CIDToGIDMap").expect("CIDToGIDMap")
            else {
                panic!("CIDToGIDMap must be an indirect reference");
            };
            let cid_to_gid = combined
                .get_object(*cid_to_gid_id)
                .expect("CIDToGIDMap stream")
                .as_stream()
                .expect("CIDToGIDMap")
                .decompressed_content()
                .expect("CIDToGID bytes");
            assert_eq!(cid_to_gid.len(), (width_count + 1) * 2);
            assert_eq!(&cid_to_gid[..2], &[0, 0]);
            assert!(
                cid_to_gid[2..]
                    .chunks_exact(2)
                    .all(|gid| gid != [0_u8, 0_u8]),
                "every emitted page CID must map to a nonzero original GID"
            );
        }

        let decoded_streams: Vec<Vec<u8>> = combined
            .objects
            .values()
            .filter_map(|object| object.as_stream().ok())
            .filter_map(|stream| stream.decompressed_content().ok())
            .collect();
        let actual_text_count = decoded_streams
            .iter()
            .filter(|bytes| {
                bytes
                    .windows(b"/ActualText".len())
                    .any(|part| part == b"/ActualText")
            })
            .count();
        assert_eq!(
            actual_text_count,
            translations.len(),
            "every translated page must retain semantic ActualText"
        );
        assert!(
            to_unicode_ids.iter().all(|object_id| {
                combined
                    .get_object(*object_id)
                    .ok()
                    .and_then(|object| object.as_stream().ok())
                    .and_then(|stream| stream.decompressed_content().ok())
                    .is_some_and(|bytes| {
                        bytes
                            .windows(b"beginbfchar".len())
                            .any(|part| part == b"beginbfchar")
                    })
            }),
            "every page-local font must retain a populated ToUnicode CMap"
        );

        let translated_document = crate::pdf::PdfDocument::from_bytes(combined_bytes.clone())
            .expect("combined PDF opens");
        let extractor = crate::pdf::TextExtractor::new(&translated_document);
        for (page_num, expected) in translations.iter().enumerate() {
            let blocks = extractor
                .extract_page_blocks(page_num)
                .expect("project ActualText extraction");
            assert_eq!(
                blocks.len(),
                1,
                "page {} semantic block count",
                page_num + 1
            );
            assert_eq!(blocks[0].text, *expected);
            assert!(!blocks[0].text.contains('\u{fffd}'));
        }

        for page_num in [0, translations.len() - 1] {
            let png = crate::pdf::render::render_page_from_bytes(&combined_bytes, page_num, 0.5)
                .expect("shared-font page must rasterize");
            assert!(png.starts_with(b"\x89PNG\r\n\x1a\n"));
            assert!(png.len() > 100);
        }
    }
}
