//! PDF overlay creation for translation text.
//!
//! Lays overlays out in normalized visible-page space (top-left origin),
//! then maps them back through the effective `CropBox`/`MediaBox` origin and
//! [`PageRotation`](super::geometry::PageRotation) before appending PDF content.
//!
//! Invariants:
//! 1. HarfRust shaping supplies both measured widths and emitted glyph positions.
//! 2. Source alignment offsets each shaped line inside the extracted rect.
//! 3. Collision-adjusted text shrinks or shifts to remain on-page; it is never
//!    clipped or truncated.
//! 4. Opaque covers use confidence-checked perimeter colors, otherwise white.

use std::collections::{BTreeMap, HashSet, VecDeque};
use std::fmt::Write as _;
use std::sync::Arc;
use std::time::Instant;

use lopdf::{Document, Object, ObjectId, Stream};
use sha2::{Digest, Sha256};
use tracing::info_span;

use super::background::{ExpandLimits, MAX_INK_EXPAND_PT, PageBackground};
use super::font::{FontCollection, FontEncoding, FontId, ShapingSession};
use super::geometry::{BoundingBox, PageGeometry, ValidRect};
use super::layout::{PositionedLine, layout_text_with_session};
use super::page_index::PageIndex;
use super::text::{
    LineStructure, SemanticGroupCandidate, SourceLineStructure, TextAlignment,
    group_semantic_geometries,
};
use crate::FontRegistry;
use crate::config::{AppConfig, NormalizedRgb, TextColor};
use crate::error::{Error, Result};

const LINE_HEIGHT_FACTOR: f32 = 1.25;
const MIN_FONT_SIZE: f32 = 6.0;
const MAX_FONT_SIZE: f32 = 36.0;
const FIT_SEARCH_STEPS: usize = 14;
const COVER_FIT_MARGIN: f32 = 0.5;
const MIN_BLOCK_GAP: f32 = 8.0;
const MIN_SEMANTIC_GROUP_GAP: f32 = 1.0;

#[derive(Debug, Clone, Default)]
pub struct OverlayOptions {
    pub text_color: TextColor,
    pub font_size: Option<f32>,
    pub language: Option<String>,
}

#[derive(Debug, Clone)]
pub struct TranslationOverlay {
    pub bbox: BoundingBox,
    pub translated: String,
    pub font_size: f32,
    pub alignment: TextAlignment,
    pub source_line_bboxes: Vec<BoundingBox>,
    pub source_line_structure: SourceLineStructure,
}

impl TranslationOverlay {
    pub fn from_typed(
        bbox: ValidRect,
        translated: String,
        font_size: f32,
        alignment: TextAlignment,
        line_structure: LineStructure,
    ) -> Self {
        let source_line_structure = line_structure.as_source_kind();
        let source_line_bboxes = match line_structure {
            LineStructure::Visual => Vec::new(),
            LineStructure::Semantic(rects) => rects.into_iter().map(BoundingBox::from).collect(),
        };
        Self {
            bbox: bbox.to_bbox(),
            translated,
            font_size,
            alignment,
            source_line_bboxes,
            source_line_structure,
        }
    }

    pub fn typed_line_structure(&self) -> LineStructure {
        LineStructure::from_parts(self.source_line_structure, &self.source_line_bboxes)
    }
}

/// One laid-out translated line paired with its placed origin `(x, baseline_y)`
/// in normalized local page space.
#[derive(Debug, Clone)]
pub struct PlacedLine {
    pub line: PositionedLine,
    pub x: f32,
    pub baseline_y: f32,
}

impl PlacedLine {
    const fn top_y(&self) -> f32 {
        self.baseline_y + self.line.ascent
    }

    const fn bottom_y(&self) -> f32 {
        self.baseline_y - self.line.descent
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BlockPlacement {
    Anchored { group: Option<usize> },
    Reflowed { group: Option<usize> },
}

#[derive(Clone)]
struct RenderBlock {
    /// Clipped opaque cover rectangle in local PDF page space.
    cover: ValidRect,
    /// Original source bbox in normalized top-left page coordinates for
    /// background sampling and ink-aware cover expansion.
    sample_bbox: ValidRect,
    placement: BlockPlacement,
    font_size: f32,
    lines: Vec<PlacedLine>,
}

#[derive(Debug, Clone, Copy)]
struct SourceExpansion {
    left: f32,
    right: f32,
    max_width: f32,
    group: usize,
    group_font_size: f32,
    group_pitch: Option<f32>,
}

fn translated_line_count(translated: &str) -> usize {
    translated
        .split_inclusive('\n')
        .filter(|segment| !segment.trim_end_matches(['\r', '\n']).trim().is_empty())
        .count()
}

fn source_expansions(overlays: &[TranslationOverlay]) -> Vec<Option<SourceExpansion>> {
    let candidates = overlays
        .iter()
        .enumerate()
        .filter_map(|(overlay_index, overlay)| {
            let LineStructure::Semantic(source_rects) = overlay.typed_line_structure() else {
                return None;
            };
            let translated_count = translated_line_count(&overlay.translated);
            if translated_count == 0 || translated_count != source_rects.len() {
                return None;
            }
            let mut union_rect = source_rects[0];
            let mut max_line_height = source_rects[0].height();
            for &rect in &source_rects[1..] {
                union_rect = union_rect.union(rect);
                max_line_height = max_line_height.max(rect.height());
            }
            Some(SemanticGroupCandidate {
                id: overlay_index,
                alignment: overlay.alignment,
                rect: union_rect,
                max_line_height,
            })
        })
        .collect();

    let mut expansions = vec![None; overlays.len()];
    for (group_id, group) in group_semantic_geometries(candidates)
        .into_iter()
        .enumerate()
    {
        if group.members.len() < 3 || group.min_width > group.max_width * 0.8 {
            continue;
        }
        let mut sizes: Vec<f32> = group
            .members
            .iter()
            .map(|&idx| overlays[idx].font_size)
            .filter(|size| size.is_finite() && *size > 0.0)
            .collect();
        sizes.sort_by(f32::total_cmp);
        let group_font_size = sizes
            .get(sizes.len() / 2)
            .copied()
            .unwrap_or(MIN_FONT_SIZE)
            .clamp(MIN_FONT_SIZE, MAX_FONT_SIZE);

        let mut line_tops: Vec<f32> = Vec::new();
        for &idx in &group.members {
            if let LineStructure::Semantic(rects) = overlays[idx].typed_line_structure() {
                for rect in rects {
                    line_tops.push(rect.y0());
                }
            }
        }
        line_tops.sort_by(f32::total_cmp);
        let mut pitches: Vec<f32> = line_tops
            .windows(2)
            .map(|pair| pair[1] - pair[0])
            .filter(|&delta| delta > 1.0)
            .collect();
        pitches.sort_by(f32::total_cmp);
        let group_pitch = pitches.get(pitches.len() / 2).copied();

        let expansion = SourceExpansion {
            left: group.left,
            right: group.right,
            max_width: group.max_width,
            group: group_id,
            group_font_size,
            group_pitch,
        };
        for member in group.members {
            expansions[member] = Some(expansion);
        }
    }
    expansions
}

fn anchored_slot_heights(
    source_rects: &[ValidRect],
    expansion: Option<SourceExpansion>,
) -> Vec<f32> {
    let mut slots = Vec::with_capacity(source_rects.len());
    let mut last_pitch: Option<f32> = expansion.and_then(|exp| exp.group_pitch);

    for index in 0..source_rects.len() {
        let height = source_rects[index].height();
        let slot = if let Some(next) = source_rects.get(index + 1) {
            let pitch = (next.y0() - source_rects[index].y0()).max(height);
            last_pitch = Some(pitch);
            pitch
        } else if let Some(pitch) = last_pitch {
            pitch.min(height * 1.45).max(height)
        } else {
            height * 1.35
        };
        slots.push(slot);
    }
    slots
}

#[allow(clippy::similar_names, clippy::too_many_arguments)]
fn try_source_anchored_at_size(
    overlay: &TranslationOverlay,
    source_rects: &[ValidRect],
    slot_heights: &[f32],
    page_box: ValidRect,
    clipped: ValidRect,
    font_size: f32,
    language: Option<&str>,
    session: &ShapingSession<'_>,
    expansion: Option<SourceExpansion>,
) -> Result<Option<Vec<PlacedLine>>> {
    let page_left = page_box.x0();
    let page_top = page_box.y1();
    let page_width = page_box.width();
    let rect_left = page_left + clipped.x0();
    let rect_right = page_left + clipped.x1();
    let mut placed = Vec::with_capacity(source_rects.len());
    let mut pending_actual_text = String::new();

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

    for segment in overlay.translated.split_inclusive('\n') {
        let visible = segment.trim_end_matches(['\r', '\n']);
        if visible.trim().is_empty() {
            pending_actual_text.push_str(segment);
            continue;
        }

        let line_idx = placed.len();
        let source = source_rects[line_idx];
        let slot_height = slot_heights[line_idx];
        let source_left = page_left + source.x0().clamp(clipped.x0(), clipped.x1());
        let source_right = page_left + source.x1().clamp(clipped.x0(), clipped.x1());
        if source_left >= source_right {
            return Ok(None);
        }
        let source_center = f32::midpoint(source_left, source_right);

        let mut shaped =
            layout_text_with_session(visible, layout_width, font_size, language, session)?;
        if shaped.len() != 1 {
            return Ok(None);
        }
        let Some(mut line) = shaped.pop() else {
            return Ok(None);
        };
        if line.ascent + line.descent > slot_height + 0.001 {
            return Ok(None);
        }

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

        let source_top = source.y0().clamp(clipped.y0(), clipped.y1());
        let source_bottom = source.y1().clamp(clipped.y0(), clipped.y1());
        let source_mid_y = page_top - f32::midpoint(source_top, source_bottom);
        let baseline_y = (line.ascent - line.descent)
            .mul_add(-0.5, source_mid_y)
            .min(page_top - line.ascent);
        placed.push(PlacedLine {
            line,
            x,
            baseline_y,
        });
    }
    if !pending_actual_text.is_empty()
        && let Some(last) = placed.last_mut()
    {
        last.line.logical_text.push_str(&pending_actual_text);
    }

    // Ensure consecutive placed lines inside the block never overlap vertically.
    for pair in placed.windows(2) {
        if pair[1].top_y() > pair[0].bottom_y() + 0.001 {
            return Ok(None);
        }
    }

    Ok(Some(placed))
}

#[allow(clippy::similar_names, clippy::too_many_arguments)]
fn source_anchored_layout(
    overlay: &TranslationOverlay,
    page_box: ValidRect,
    clipped: ValidRect,
    font_size: f32,
    language: Option<&str>,
    session: &ShapingSession<'_>,
    expansion: Option<SourceExpansion>,
) -> Result<Option<(Vec<PlacedLine>, f32)>> {
    let source_rects = match overlay.typed_line_structure() {
        LineStructure::Semantic(rects) => rects,
        LineStructure::Visual => {
            if expansion.is_none() {
                return Ok(None);
            }
            let Some(rects) = overlay
                .source_line_bboxes
                .iter()
                .copied()
                .map(ValidRect::from_bbox)
                .collect::<Option<Vec<_>>>()
            else {
                return Ok(None);
            };
            rects
        }
    };

    let translated_count = translated_line_count(&overlay.translated);
    if translated_count == 0 || translated_count != source_rects.len() {
        return Ok(None);
    }

    let slot_heights = anchored_slot_heights(&source_rects, expansion);

    if let Some(placed) = try_source_anchored_at_size(
        overlay,
        &source_rects,
        &slot_heights,
        page_box,
        clipped,
        font_size,
        language,
        session,
        expansion,
    )? {
        return Ok(Some((placed, font_size)));
    }

    // Smoothly bisect font size downward so tight translated lines remain
    // anchored in their source bands instead of snapping out to reflow.
    let Some(mut best_placed) = try_source_anchored_at_size(
        overlay,
        &source_rects,
        &slot_heights,
        page_box,
        clipped,
        MIN_FONT_SIZE,
        language,
        session,
        expansion,
    )?
    else {
        return Ok(None);
    };

    let mut low = MIN_FONT_SIZE;
    let mut high = font_size;
    for _ in 0..FIT_SEARCH_STEPS {
        let candidate = f32::midpoint(low, high);
        #[allow(clippy::float_cmp)]
        if candidate == low || candidate == high {
            break;
        }
        if let Some(placed) = try_source_anchored_at_size(
            overlay,
            &source_rects,
            &slot_heights,
            page_box,
            clipped,
            candidate,
            language,
            session,
            expansion,
        )? {
            low = candidate;
            best_placed = placed;
        } else {
            high = candidate;
        }
    }

    Ok(Some((best_placed, low)))
}

impl RenderBlock {
    #[allow(clippy::similar_names)]
    fn from_overlay_with_expansion(
        overlay: &TranslationOverlay,
        page_box: ValidRect,
        font_size: f32,
        language: Option<&str>,
        session: &ShapingSession<'_>,
        expansion: Option<SourceExpansion>,
    ) -> Result<Self> {
        let sample_bbox = ValidRect::try_from(overlay.bbox)?;
        let clipped = sample_bbox
            .clip_to(page_box.width(), page_box.height())
            .ok_or_else(|| {
                Error::PdfOverlay(
                    "Translation bounding box does not intersect the visible page".to_string(),
                )
            })?;

        let x = page_box.x0() + clipped.x0();
        let top_y = page_box.y1() - clipped.y0();
        let bottom_y = page_box.y1() - clipped.y1();
        let rendered_width = clipped.width();
        let rendered_height = clipped.height();

        let cover = ValidRect::try_new(x, bottom_y, x + rendered_width, bottom_y + rendered_height)
            .ok_or_else(|| {
                Error::PdfOverlay(
                    "Translation cover bounds are not finite and non-empty".to_string(),
                )
            })?;

        let group = expansion.map(|value| value.group);
        let anchored = source_anchored_layout(
            overlay, page_box, clipped, font_size, language, session, expansion,
        )?;
        let (lines, placement, font_size) = if let Some((placed_lines, fitted_size)) = anchored {
            (
                placed_lines,
                BlockPlacement::Anchored { group },
                fitted_size,
            )
        } else {
            let FittedBlock {
                lines,
                font_size,
                line_height,
            } = fit_block_to_cover(
                &overlay.translated,
                rendered_width,
                rendered_height,
                font_size,
                language,
                session,
            )?;

            let first_baseline = top_y - lines.first().map_or(font_size, |line| line.ascent);
            let placed_lines = lines
                .into_iter()
                .enumerate()
                .map(|(index, line)| {
                    let remaining = (rendered_width - line.width).max(0.0);
                    let offset = match overlay.alignment {
                        TextAlignment::Center => remaining * 0.5,
                        TextAlignment::Right => remaining,
                        TextAlignment::Left if line.is_rtl => remaining,
                        TextAlignment::Left => 0.0,
                    };
                    #[allow(clippy::cast_precision_loss)]
                    let baseline_y = (index as f32).mul_add(-line_height, first_baseline);
                    PlacedLine {
                        line,
                        x: x + offset,
                        baseline_y,
                    }
                })
                .collect();
            (placed_lines, BlockPlacement::Reflowed { group }, font_size)
        };

        Ok(Self {
            cover,
            sample_bbox,
            placement,
            font_size,
            lines,
        })
    }

    const fn anchored_group(&self) -> Option<usize> {
        match self.placement {
            BlockPlacement::Anchored { group } => group,
            BlockPlacement::Reflowed { .. } => None,
        }
    }

    const fn semantic_group(&self) -> Option<usize> {
        match self.placement {
            BlockPlacement::Anchored { group } | BlockPlacement::Reflowed { group } => group,
        }
    }

    fn text_top_y(&self) -> f32 {
        self.lines
            .iter()
            .map(PlacedLine::top_y)
            .reduce(f32::max)
            .unwrap_or_else(|| self.cover.y1())
    }

    fn text_bottom_y(&self) -> f32 {
        self.lines
            .iter()
            .map(PlacedLine::bottom_y)
            .reduce(f32::min)
            .unwrap_or_else(|| self.cover.y0())
    }

    fn text_horizontal_bounds(&self) -> (f32, f32) {
        let mut left = f32::INFINITY;
        let mut right = f32::NEG_INFINITY;
        for placed in &self.lines {
            left = left.min(placed.x);
            right = right.max(placed.x + placed.line.width);
        }
        if left.is_finite() {
            (left, right)
        } else {
            (self.cover.x0(), self.cover.x1())
        }
    }

    fn move_text(&mut self, delta_y: f32) {
        for placed in &mut self.lines {
            placed.baseline_y += delta_y;
        }
    }
}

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

struct FittedBlock {
    lines: Vec<PositionedLine>,
    font_size: f32,
    line_height: f32,
}

fn fit_block_to_cover(
    text: &str,
    rendered_width: f32,
    cover_height: f32,
    font_size: f32,
    language: Option<&str>,
    session: &ShapingSession<'_>,
) -> Result<FittedBlock> {
    let layout_at = |size: f32| -> Result<(Vec<PositionedLine>, Option<f32>)> {
        let lines = layout_text_with_session(text, rendered_width, size, language, session)?;
        let fit = fitted_line_height(&lines, size, cover_height);
        Ok((lines, fit))
    };

    let (lines, fit) = layout_at(font_size)?;
    if let Some(line_height) = fit {
        return Ok(FittedBlock {
            lines,
            font_size,
            line_height,
        });
    }

    let (mut lines, mut fit) = layout_at(MIN_FONT_SIZE)?;
    let mut low = MIN_FONT_SIZE;
    let mut high = font_size;
    for _ in 0..FIT_SEARCH_STEPS {
        let candidate = f32::midpoint(low, high);
        // Exact float equality terminates when midpoint rounds to an endpoint.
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
    Ok(FittedBlock {
        lines,
        font_size: low,
        line_height,
    })
}

fn adjust_blocks_to_prevent_overlap(blocks: &mut [RenderBlock]) {
    if blocks.len() < 2 {
        return;
    }

    blocks.sort_by(|a, b| b.text_top_y().total_cmp(&a.text_top_y()));

    for index in 1..blocks.len() {
        let (preceding, current) = blocks.split_at_mut(index);
        let block = &mut current[0];
        let (block_left, block_right) = block.text_horizontal_bounds();
        let block_anchored_group = block.anchored_group();
        let block_semantic_group = block.semantic_group();
        let highest_allowed_top = preceding
            .iter()
            .filter_map(|other| {
                if block_anchored_group.is_some() && block_anchored_group == other.anchored_group()
                {
                    return None;
                }
                let (other_left, other_right) = other.text_horizontal_bounds();
                if !(block_left < other_right && other_left < block_right) {
                    return None;
                }
                let gap = if block_semantic_group.is_some()
                    && block_semantic_group == other.semantic_group()
                {
                    MIN_SEMANTIC_GROUP_GAP
                } else {
                    MIN_BLOCK_GAP
                };
                Some(other.text_bottom_y() - gap)
            })
            .reduce(f32::min);

        if let Some(highest_allowed_top) = highest_allowed_top
            && block.text_top_y() > highest_allowed_top
        {
            block.move_text(highest_allowed_top - block.text_top_y());
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn harmonize_anchored_groups(
    blocks: &mut [RenderBlock],
    overlays: &[TranslationOverlay],
    expansions: &[Option<SourceExpansion>],
    page_box: ValidRect,
    language: Option<&str>,
    session: &ShapingSession<'_>,
) -> Result<()> {
    let mut group_min_size: BTreeMap<usize, f32> = BTreeMap::new();
    let mut broken_groups: HashSet<usize> = HashSet::new();

    for (candidate, block) in expansions.iter().zip(blocks.iter()) {
        if let Some(expansion) = candidate {
            if block.anchored_group() == Some(expansion.group) {
                group_min_size
                    .entry(expansion.group)
                    .and_modify(|min_size| *min_size = min_size.min(block.font_size))
                    .or_insert(block.font_size);
            } else {
                broken_groups.insert(expansion.group);
            }
        }
    }

    for (idx, (candidate, block)) in expansions.iter().zip(blocks.iter_mut()).enumerate() {
        let Some(expansion) = candidate else {
            continue;
        };
        if broken_groups.contains(&expansion.group) {
            if let BlockPlacement::Anchored { group: Some(_) } = block.placement {
                block.placement = BlockPlacement::Reflowed {
                    group: Some(expansion.group),
                };
            }
            continue;
        }
        if let Some(&target_size) = group_min_size.get(&expansion.group)
            && block.font_size > target_size + 0.05
        {
            *block = RenderBlock::from_overlay_with_expansion(
                &overlays[idx],
                page_box,
                target_size,
                language,
                session,
                Some(*expansion),
            )?;
        }
    }

    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn build_render_blocks(
    overlays: &[TranslationOverlay],
    expansions: &[Option<SourceExpansion>],
    cached_caps: &[Option<RenderBlock>],
    page_box: ValidRect,
    font_size_override: Option<f32>,
    scale: f32,
    language: Option<&str>,
    session: &ShapingSession<'_>,
) -> Result<Vec<RenderBlock>> {
    let mut blocks: Vec<RenderBlock> = overlays
        .iter()
        .enumerate()
        .map(|(idx, overlay)| {
            let base_size = font_size_override
                .or_else(|| expansions[idx].map(|exp| exp.group_font_size))
                .unwrap_or(overlay.font_size);
            if !base_size.is_finite() {
                return Err(Error::PdfOverlay(
                    "Translation font size must be finite".to_string(),
                ));
            }
            let font_size = (base_size * scale).clamp(MIN_FONT_SIZE, MAX_FONT_SIZE);
            if let Some(Some(capped)) = cached_caps.get(idx)
                && font_size >= capped.font_size + 0.01
            {
                return Ok(capped.clone());
            }
            RenderBlock::from_overlay_with_expansion(
                overlay,
                page_box,
                font_size,
                language,
                session,
                expansions[idx],
            )
        })
        .collect::<Result<_>>()?;

    harmonize_anchored_groups(
        &mut blocks,
        overlays,
        expansions,
        page_box,
        language,
        session,
    )?;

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

fn layout_blocks_to_page_with_fonts(
    overlays: &[TranslationOverlay],
    page_box: ValidRect,
    font_size_override: Option<f32>,
    language: Option<&str>,
    fonts: &FontCollection,
) -> Result<Vec<RenderBlock>> {
    let span = info_span!(
        "layout_fit",
        overlays = overlays.len(),
        blocks = tracing::field::Empty,
        duration_ms = tracing::field::Empty,
    );
    let _guard = span.enter();
    let started = Instant::now();

    let session = fonts.shaping_session()?;

    let page_bottom = page_box.y0();
    let page_top = page_box.y1();
    let page_height = page_box.height();
    let fits_without_upward_shift = |bottom: f32, top: f32| {
        if top > page_top {
            top - bottom <= page_height
        } else {
            bottom >= page_bottom
        }
    };

    // Scale-independent verse grouping computed once per page.
    let expansions = source_expansions(overlays);

    // Build scale=1.0 blocks in overlay index order first so any reflowed block
    // already shrunk by `fit_block_to_cover` can be reused across outer
    // bisection steps whenever `requested * scale >= capped.font_size`.
    let mut initial_blocks: Vec<RenderBlock> = overlays
        .iter()
        .enumerate()
        .map(|(idx, overlay)| {
            let requested = font_size_override
                .or_else(|| expansions[idx].map(|exp| exp.group_font_size))
                .unwrap_or(overlay.font_size);
            if !requested.is_finite() {
                return Err(Error::PdfOverlay(
                    "Translation font size must be finite".to_string(),
                ));
            }
            let font_size = requested.clamp(MIN_FONT_SIZE, MAX_FONT_SIZE);
            RenderBlock::from_overlay_with_expansion(
                overlay,
                page_box,
                font_size,
                language,
                &session,
                expansions[idx],
            )
        })
        .collect::<Result<_>>()?;

    let cached_caps: Vec<Option<RenderBlock>> = overlays
        .iter()
        .enumerate()
        .zip(&initial_blocks)
        .map(|((idx, overlay), block)| {
            let requested = font_size_override
                .or_else(|| expansions[idx].map(|exp| exp.group_font_size))
                .unwrap_or(overlay.font_size)
                .clamp(MIN_FONT_SIZE, MAX_FONT_SIZE);
            (matches!(block.placement, BlockPlacement::Reflowed { group: None })
                && block.font_size + 0.01 < requested)
                .then(|| block.clone())
        })
        .collect();

    harmonize_anchored_groups(
        &mut initial_blocks,
        overlays,
        &expansions,
        page_box,
        language,
        &session,
    )?;
    adjust_blocks_to_prevent_overlap(&mut initial_blocks);
    let mut blocks = initial_blocks;

    let Some((mut bottom, mut top)) = vertical_text_bounds(&blocks) else {
        span.record("blocks", 0usize);
        span.record("duration_ms", started.elapsed().as_secs_f64() * 1_000.0);
        return Ok(blocks);
    };

    if !fits_without_upward_shift(bottom, top) {
        let minimum = build_render_blocks(
            overlays,
            &expansions,
            &cached_caps,
            page_box,
            font_size_override,
            0.0,
            language,
            &session,
        )?;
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
                &expansions,
                &cached_caps,
                page_box,
                font_size_override,
                candidate_scale,
                language,
                &session,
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

    span.record("blocks", blocks.len());
    span.record("duration_ms", started.elapsed().as_secs_f64() * 1_000.0);
    Ok(blocks)
}

pub struct PdfOverlay {
    pub options: OverlayOptions,
    fonts: Arc<FontCollection>,
}

impl PdfOverlay {
    pub fn new(options: OverlayOptions) -> Self {
        Self {
            options,
            fonts: FontCollection::global_arc(),
        }
    }

    pub fn from_config(options: OverlayOptions, config: &AppConfig) -> Result<Self> {
        Ok(Self::from_registry(
            options,
            &FontRegistry::from_config(config)?,
        ))
    }

    pub fn from_registry(options: OverlayOptions, registry: &FontRegistry) -> Self {
        Self {
            options,
            fonts: registry.fonts(),
        }
    }

    pub fn apply_overlays(
        &self,
        pdf_bytes: &[u8],
        page_index: PageIndex,
        overlays: &[TranslationOverlay],
    ) -> Result<Vec<u8>> {
        let page_num = page_index.as_usize();
        let span = info_span!(
            "lopdf_overlay",
            page = page_num,
            overlays = overlays.len(),
            out_bytes = tracing::field::Empty,
            duration_ms = tracing::field::Empty,
        );
        let _guard = span.enter();
        let started = Instant::now();

        let fonts = self.fonts.as_ref();

        let mut doc = Document::load_mem(pdf_bytes)
            .map_err(|e| Error::Lopdf(format!("Failed to load PDF: {e}")))?;

        let pages = doc.get_pages();
        let validated_index = PageIndex::try_from_page_num(page_num, pages.len())?;
        let target_page_num = validated_index.as_lopdf_page_number();

        let page_id = *pages.get(&target_page_num).ok_or(Error::PdfInvalidPage {
            page: page_num,
            total: pages.len(),
        })?;

        let geometry = PageGeometry::from_lopdf_page(&doc, page_id)?;
        let background = (!overlays.is_empty())
            .then(|| PageBackground::render(pdf_bytes, validated_index).ok())
            .flatten();

        let (overlay_content, encoding) =
            self.create_overlay_content(overlays, geometry, background.as_ref())?;

        fonts.embed_encodings(&mut doc, page_id, &encoding)?;
        Self::append_content_to_page(&mut doc, page_id, &overlay_content)?;
        keep_single_page(&mut doc, page_id)?;

        let mut output = Vec::new();
        doc.save_to(&mut output)
            .map_err(|e| Error::PdfSave(format!("Failed to save PDF: {e}")))?;

        span.record("out_bytes", output.len());
        span.record("duration_ms", started.elapsed().as_secs_f64() * 1_000.0);
        Ok(output)
    }

    /// Run pure page layout and collision adjustment without mutating a PDF,
    /// returning the placed blocks' cover rectangles and laid-out lines.
    pub fn plan_page_layout(
        &self,
        overlays: &[TranslationOverlay],
        geometry: PageGeometry,
    ) -> Result<Vec<(ValidRect, Vec<PlacedLine>)>> {
        let blocks = layout_blocks_to_page_with_fonts(
            overlays,
            geometry.local_box(),
            self.options.font_size,
            self.options.language.as_deref(),
            self.fonts.as_ref(),
        )?;
        Ok(blocks
            .into_iter()
            .map(|block| (block.cover, block.lines))
            .collect())
    }

    fn create_overlay_content(
        &self,
        overlays: &[TranslationOverlay],
        geometry: PageGeometry,
        background: Option<&PageBackground>,
    ) -> Result<(String, BTreeMap<FontId, FontEncoding>)> {
        let page_box = geometry.local_box();
        let blocks = layout_blocks_to_page_with_fonts(
            overlays,
            page_box,
            self.options.font_size,
            self.options.language.as_deref(),
            self.fonts.as_ref(),
        )?;
        let encoding = FontCollection::encodings_for(blocks.iter().flat_map(|block| {
            block.lines.iter().flat_map(|placed| {
                placed
                    .line
                    .glyphs
                    .iter()
                    .map(|glyph| (glyph.font_id, glyph.gid, glyph.unicode.as_deref()))
            })
        }))?;

        let mut content = String::new();
        content.push_str("q\n");
        let [xx, xy, yx, yy, offset_x, offset_y] = geometry.content_matrix();
        let _ = writeln!(content, "{xx} {xy} {yx} {yy} {offset_x} {offset_y} cm");

        // Draw all opaque covers first so translated text in later blocks is
        // never obscured by another block's cover.
        let clipped_samples: Vec<Option<ValidRect>> = blocks
            .iter()
            .map(|block| {
                block
                    .sample_bbox
                    .clip_to(page_box.width(), page_box.height())
            })
            .collect();
        for (idx, block) in blocks.iter().enumerate() {
            let (cover_rect, fill_rgb) = if let Some(page) = background
                && let Some(sample) = clipped_samples[idx]
            {
                let limits = cover_expand_limits(idx, sample, &clipped_samples, page_box);
                let expanded_sample = page.expand_cover_for_ink(sample, limits);
                let expanded_clipped = expanded_sample
                    .clip_to(page_box.width(), page_box.height())
                    .unwrap_or(sample);
                let x = page_box.x0() + expanded_clipped.x0();
                let bottom_y = page_box.y1() - expanded_clipped.y1();
                let cover = ValidRect::try_new(
                    x,
                    bottom_y,
                    x + expanded_clipped.width(),
                    bottom_y + expanded_clipped.height(),
                )
                .unwrap_or(block.cover);
                (cover, page.cover_rgb(expanded_clipped))
            } else {
                (block.cover, [1.0, 1.0, 1.0])
            };
            let [red, green, blue] = fill_rgb;
            let _ = writeln!(content, "{red} {green} {blue} rg");
            let _ = writeln!(
                content,
                "{} {} {} {} re f",
                cover_rect.x0(),
                cover_rect.y0(),
                cover_rect.width(),
                cover_rect.height()
            );
        }

        let [r, g, b] = NormalizedRgb::from(self.options.text_color).as_f32_triple();
        let _ = writeln!(content, "{r} {g} {b} rg");

        for block in &blocks {
            for placed in &block.lines {
                let _ = writeln!(
                    content,
                    "/Span << /PDFTranslator true /ActualText <{}> >> BDC",
                    actual_text_hex(&placed.line.logical_text)
                );
                // Reset all inherited PDF text-state parameters (OCR and prior streams
                // frequently leave non-default Tz/Tr/Tc/Tw/Ts outside q/Q).
                content.push_str("BT\n0 Tc 0 Tw 100 Tz 0 TL 0 Tr 0 Ts\n");
                let mut active_font: Option<(FontId, u32)> = None;
                for glyph in &placed.line.glyphs {
                    debug_assert!(glyph.x_advance.is_finite() && glyph.y_advance.is_finite());
                    let cid = FontCollection::cid_for(
                        &encoding,
                        glyph.font_id,
                        glyph.gid,
                        glyph.unicode.as_deref(),
                    )?;
                    let font_key = (glyph.font_id, block.font_size.to_bits());
                    if active_font != Some(font_key) {
                        let _ = writeln!(
                            content,
                            "/{} {} Tf",
                            self.fonts.resource_name(glyph.font_id),
                            block.font_size
                        );
                        active_font = Some(font_key);
                    }
                    let glyph_x = placed.x + glyph.x;
                    let glyph_y = placed.baseline_y + glyph.y;
                    let _ = writeln!(content, "1 0 0 1 {glyph_x} {glyph_y} Tm");
                    let _ = writeln!(content, "<{cid:04X}> Tj");
                }
                content.push_str("ET\nEMC\n");
            }
        }

        content.push_str("Q\n");
        Ok((content, encoding))
    }

    fn append_content_to_page(doc: &mut Document, page_id: ObjectId, content: &str) -> Result<()> {
        let mut content_stream = Stream::new(lopdf::Dictionary::new(), content.as_bytes().to_vec());
        let _ = content_stream.compress();
        let content_id = doc.add_object(Object::Stream(content_stream));

        // Promote a direct Contents stream to an indirect object before turning
        // Contents into an array so both streams survive.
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
                    dict.set(
                        "Contents",
                        Object::Array(vec![
                            Object::Reference(existing_id),
                            Object::Reference(content_id),
                        ]),
                    );
                }
                Some(Object::Array(mut arr)) => {
                    arr.push(Object::Reference(content_id));
                    dict.set("Contents", Object::Array(arr));
                }
                Some(Object::Stream(_)) => {
                    if let Some(promoted_id) = promoted_id {
                        dict.set(
                            "Contents",
                            Object::Array(vec![
                                Object::Reference(promoted_id),
                                Object::Reference(content_id),
                            ]),
                        );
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

/// Extract a single standalone page from a PDF without modifying its contents,
/// pruning all unreachable objects from other pages.
pub fn extract_single_page_pdf(pdf_bytes: &[u8], page_index: PageIndex) -> Result<Vec<u8>> {
    let mut doc = Document::load_mem(pdf_bytes)
        .map_err(|e| Error::Lopdf(format!("Failed to load PDF: {e}")))?;
    let pages = doc.get_pages();
    let validated_index = PageIndex::try_from_page_num(page_index.as_usize(), pages.len())?;
    let target_page_num = validated_index.as_lopdf_page_number();
    let page_id = *pages.get(&target_page_num).ok_or(Error::PdfInvalidPage {
        page: page_index.as_usize(),
        total: pages.len(),
    })?;
    keep_single_page(&mut doc, page_id)?;
    let mut output = Vec::new();
    doc.save_to(&mut output)
        .map_err(|e| Error::PdfSave(format!("Failed to save single-page PDF: {e}")))?;
    Ok(output)
}

fn cover_expand_limits(
    index: usize,
    sample: ValidRect,
    all_samples: &[Option<ValidRect>],
    page_box: ValidRect,
) -> ExpandLimits {
    let mut left = MAX_INK_EXPAND_PT.min(sample.x0());
    let mut top = MAX_INK_EXPAND_PT.min(sample.y0());
    let mut right = MAX_INK_EXPAND_PT.min((page_box.width() - sample.x1()).max(0.0));
    let mut bottom = MAX_INK_EXPAND_PT.min((page_box.height() - sample.y1()).max(0.0));

    for (other_idx, other) in all_samples.iter().enumerate() {
        if other_idx == index {
            continue;
        }
        let Some(other) = *other else {
            continue;
        };
        if sample.x0() < other.x1() && other.x0() < sample.x1() {
            if other.y1() <= sample.y0() {
                top = top.min(((sample.y0() - other.y1()) * 0.5).max(0.0));
            }
            if sample.y1() <= other.y0() {
                bottom = bottom.min(((other.y0() - sample.y1()) * 0.5).max(0.0));
            }
        }
        if sample.y0() < other.y1() && other.y0() < sample.y1() {
            if other.x1() <= sample.x0() {
                left = left.min(((sample.x0() - other.x1()) * 0.5).max(0.0));
            }
            if sample.x1() <= other.x0() {
                right = right.min(((other.x0() - sample.x1()) * 0.5).max(0.0));
            }
        }
    }

    ExpandLimits {
        left,
        right,
        top,
        bottom,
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

fn collect_object_references(object: &Object, out: &mut Vec<ObjectId>) {
    match object {
        Object::Reference(id) => out.push(*id),
        Object::Array(items) => {
            for item in items {
                collect_object_references(item, out);
            }
        }
        Object::Dictionary(dict) => {
            for (_, value) in dict {
                collect_object_references(value, out);
            }
        }
        Object::Stream(stream) => {
            for (_, value) in &stream.dict {
                collect_object_references(value, out);
            }
        }
        _ => {}
    }
}

/// Remove every object not reachable from `catalog_id -> Pages -> target_page_id`
/// in O(V + E), excluding cross-page links to other `/Page` objects so
/// multi-page documents do not retain O(N) orphaned images per single-page PDF.
fn prune_unreachable_objects(
    doc: &mut Document,
    catalog_id: ObjectId,
    pages_id: ObjectId,
    target_page_id: ObjectId,
) {
    let mut reachable: HashSet<ObjectId> = HashSet::new();
    let mut queue: VecDeque<ObjectId> = VecDeque::new();
    let mut scratch: Vec<ObjectId> = Vec::new();

    for root in [catalog_id, pages_id, target_page_id] {
        if reachable.insert(root) {
            queue.push_back(root);
        }
    }

    while let Some(current_id) = queue.pop_front() {
        let Some(object) = doc.objects.get(&current_id) else {
            continue;
        };
        scratch.clear();
        collect_object_references(object, &mut scratch);
        for &child_id in &scratch {
            if reachable.contains(&child_id) {
                continue;
            }
            if child_id != target_page_id
                && child_id != pages_id
                && let Some(Object::Dictionary(dict)) = doc.objects.get(&child_id)
                && (dictionary_is_type(dict, b"Page") || dictionary_is_type(dict, b"Pages"))
            {
                continue;
            }
            reachable.insert(child_id);
            queue.push_back(child_id);
        }
    }

    doc.objects.retain(|id, _| reachable.contains(id));
}

fn keep_single_page(doc: &mut Document, target_page_id: ObjectId) -> Result<()> {
    materialize_inheritable_page_attributes(doc, target_page_id)?;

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

    doc.objects.insert(
        pages_id,
        Object::Dictionary(lopdf::Dictionary::from_iter([
            ("Type", Object::Name(b"Pages".to_vec())),
            (
                "Kids",
                Object::Array(vec![Object::Reference(target_page_id)]),
            ),
            ("Count", Object::Integer(1)),
        ])),
    );

    if let Ok(Object::Dictionary(page_dict)) = doc.get_object_mut(target_page_id) {
        page_dict.set("Parent", Object::Reference(pages_id));
    }

    // Minimal Catalog + trailer strips document-wide Outlines/Dests/StructTreeRoot
    // so unreachable pages and their embedded images are cleanly pruned.
    doc.objects.insert(
        catalog_id,
        Object::Dictionary(lopdf::Dictionary::from_iter([
            ("Type", Object::Name(b"Catalog".to_vec())),
            ("Pages", Object::Reference(pages_id)),
        ])),
    );
    doc.trailer = lopdf::Dictionary::from_iter([("Root", Object::Reference(catalog_id))]);

    prune_unreachable_objects(doc, catalog_id, pages_id, target_page_id);
    doc.renumber_objects();

    Ok(())
}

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

/// Share identical embedded TrueType programs and descriptors across combined
/// pages while preserving page-local CID encodings and ToUnicode CMaps.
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

pub fn combine_pdfs(pages: &[Vec<u8>]) -> Result<Vec<u8>> {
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
        // Renumbered objects occupy `[max_id, max_id + len)`; `doc.max_id`
        // reflects the original file maximum and lags when input has ID gaps.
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

    // Advance `document.max_id` past every imported ID so `new_object_id()`
    // cannot collide with imported objects when allocating Pages and Catalog.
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
