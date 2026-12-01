use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
use std::fmt::Write as _;
use std::sync::Arc;
use std::time::Instant;

use sha2::{Digest, Sha256};
use skrifa::{prelude::FontRef, raw::TableProvider as _};
use tracing::info_span;

use super::background::{ExpandLimits, MAX_INK_EXPAND_PT, PageBackground};
use super::document::{MAX_PAGE_COUNT, PdfDocument, parse_unencrypted_pdf};
use super::font::{FontCollection, FontEncoding, FontId, ShapingSession};
use super::geometry::{BoundingBox, PageGeometry, ValidRect};
use super::layout::{
    LineUnitMetrics, MeasuredWrap, PositionedLine, PreparedBlock, measure_single_line_metrics,
    shape_single_line,
};
use super::page_index::PageIndex;
use super::subset::{
    MAX_SUBSET_MERGE_INPUTS, MergedTruetypeSubset, SubsetMergeFingerprint, merge_truetype_subsets,
    subset_merge_fingerprint,
};
use super::text::{
    LineStructure, SemanticGroupCandidate, SourceLineStructure, TextAlignment,
    group_semantic_geometries,
};
use super::writer::{
    MAX_PDF_OBJECT_DEPTH, MIN_STREAM_COMPRESS_BYTES, PdfDict, PdfDoc, PdfStream, PdfVal,
    consume_pdf_dict, consume_pdf_val, extract_single_page_doc, extract_single_page_with_geometry,
    import_pdf_pages_into, remap_val_references,
};
use crate::FontRegistry;
use crate::config::{AppConfig, TextColor};
use crate::error::{Error, Result};

const LINE_HEIGHT_FACTOR: f32 = 1.25;
const MIN_FONT_SIZE: f32 = 6.0;
const MAX_FONT_SIZE: f32 = 36.0;
const FIT_SEARCH_STEPS: usize = 14;
const FIT_CONVERGENCE_PT: f32 = 0.001;
const COVER_FIT_MARGIN: f32 = 0.5;
const MIN_BLOCK_GAP: f32 = 8.0;
const MIN_SEMANTIC_GROUP_GAP: f32 = 1.0;
const MAX_TJ_ADJUSTMENT: f64 = 10_000_000.0;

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
    cover: ValidRect,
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

struct AnchoredSegment<'a> {
    visible_trimmed: &'a str,
    actual_text: String,
}

struct PreparedAnchored<'a> {
    source_rects: Vec<ValidRect>,
    slot_heights: Vec<f32>,
    segments: Vec<AnchoredSegment<'a>>,
    metrics: Vec<LineUnitMetrics>,
    layout_left: f32,
    layout_right: f32,
    layout_width: f32,
}

enum AnchoredCache<'a> {
    Unchecked,
    Ineligible,
    Ready(PreparedAnchored<'a>),
}

struct OverlayLayoutCache<'a> {
    prepared_block: Option<PreparedBlock<'a>>,
    anchored: AnchoredCache<'a>,
}

impl OverlayLayoutCache<'_> {
    const fn new() -> Self {
        Self {
            prepared_block: None,
            anchored: AnchoredCache::Unchecked,
        }
    }
}

#[derive(Clone, Copy)]
enum BackgroundMode<'a> {
    RenderIfNeeded,
    Provided(Option<&'a PageBackground>),
}

#[derive(Clone, Copy)]
enum OverlayInput<'a> {
    Bytes {
        pdf_bytes: &'a [u8],
        background: BackgroundMode<'a>,
    },
    Document {
        doc: &'a PdfDocument,
        background: BackgroundMode<'a>,
    },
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
                union_rect = union_rect.try_union(rect)?;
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

fn prepare_anchored<'a>(
    overlay: &'a TranslationOverlay,
    page_box: ValidRect,
    clipped: ValidRect,
    language: Option<&str>,
    session: &mut ShapingSession<'_>,
    expansion: Option<SourceExpansion>,
) -> Result<Option<PreparedAnchored<'a>>> {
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

    let mut segments: Vec<AnchoredSegment<'a>> = Vec::with_capacity(source_rects.len());
    let mut pending_actual_text = String::new();
    for segment in overlay.translated.split_inclusive('\n') {
        let visible = segment.trim_end_matches(['\r', '\n']);
        if visible.trim().is_empty() {
            pending_actual_text.push_str(segment);
            continue;
        }
        pending_actual_text.push_str(segment);
        segments.push(AnchoredSegment {
            visible_trimmed: visible.trim_end_matches(char::is_whitespace),
            actual_text: std::mem::take(&mut pending_actual_text),
        });
    }
    if !pending_actual_text.is_empty()
        && let Some(last) = segments.last_mut()
    {
        last.actual_text.push_str(&pending_actual_text);
    }

    if segments.is_empty() || segments.len() != source_rects.len() {
        return Ok(None);
    }

    let page_left = page_box.x0();
    let page_width = page_box.width();
    let rect_left = page_left + clipped.x0();
    let rect_right = page_left + clipped.x1();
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

    for &source in &source_rects {
        let source_left = page_left + source.x0().clamp(clipped.x0(), clipped.x1());
        let source_right = page_left + source.x1().clamp(clipped.x0(), clipped.x1());
        if source_left >= source_right {
            return Ok(None);
        }
    }

    let slot_heights = anchored_slot_heights(&source_rects, expansion);
    let mut metrics = Vec::with_capacity(segments.len());
    for seg in &segments {
        metrics.push(measure_single_line_metrics(
            seg.visible_trimmed,
            language,
            session,
        )?);
    }

    Ok(Some(PreparedAnchored {
        source_rects,
        slot_heights,
        segments,
        metrics,
        layout_left,
        layout_right,
        layout_width,
    }))
}

#[allow(clippy::similar_names)]
fn anchored_fits_at_size(
    prepared: &PreparedAnchored<'_>,
    alignment: TextAlignment,
    page_box: ValidRect,
    clipped: ValidRect,
    font_size: f32,
) -> bool {
    let page_left = page_box.x0();
    let page_top = page_box.y1();
    let mut prev_bottom_y: Option<f32> = None;

    for (index, &m) in prepared.metrics.iter().enumerate() {
        let width = m.unit_width * font_size;
        if width > prepared.layout_width + 0.001 {
            return false;
        }
        let ascent = m.ascent_ratio * font_size;
        let descent = m.descent_ratio * font_size;
        if ascent + descent > prepared.slot_heights[index] + 0.001 {
            return false;
        }

        let source = prepared.source_rects[index];
        let source_left = page_left + source.x0().clamp(clipped.x0(), clipped.x1());
        let source_right = page_left + source.x1().clamp(clipped.x0(), clipped.x1());
        let source_center = f32::midpoint(source_left, source_right);
        let x = match alignment {
            TextAlignment::Left if m.is_rtl => source_right - width,
            TextAlignment::Left => source_left,
            TextAlignment::Center => width.mul_add(-0.5, source_center),
            TextAlignment::Right => source_right - width,
        };
        if x < prepared.layout_left - 0.001 || x + width > prepared.layout_right + 0.001 {
            return false;
        }

        let source_top = source.y0().clamp(clipped.y0(), clipped.y1());
        let source_bottom = source.y1().clamp(clipped.y0(), clipped.y1());
        let source_mid_y = page_top - f32::midpoint(source_top, source_bottom);
        let baseline_y = (ascent - descent)
            .mul_add(-0.5, source_mid_y)
            .min(page_top - ascent);
        let top_y = baseline_y + ascent;
        let bottom_y = baseline_y - descent;
        if let Some(prev_bottom) = prev_bottom_y
            && top_y > prev_bottom + 0.001
        {
            return false;
        }
        prev_bottom_y = Some(bottom_y);
    }

    true
}

#[allow(clippy::similar_names)]
fn materialize_anchored(
    prepared: &PreparedAnchored<'_>,
    alignment: TextAlignment,
    page_box: ValidRect,
    clipped: ValidRect,
    font_size: f32,
    language: Option<&str>,
    session: &mut ShapingSession<'_>,
) -> Result<Vec<PlacedLine>> {
    let page_left = page_box.x0();
    let page_top = page_box.y1();
    let mut placed = Vec::with_capacity(prepared.segments.len());

    for (index, seg) in prepared.segments.iter().enumerate() {
        let mut line = shape_single_line(seg.visible_trimmed, font_size, language, session)?;
        line.logical_text.clone_from(&seg.actual_text);

        let source = prepared.source_rects[index];
        let source_left = page_left + source.x0().clamp(clipped.x0(), clipped.x1());
        let source_right = page_left + source.x1().clamp(clipped.x0(), clipped.x1());
        let source_center = f32::midpoint(source_left, source_right);
        let x = match alignment {
            TextAlignment::Left if line.is_rtl => source_right - line.width,
            TextAlignment::Left => source_left,
            TextAlignment::Center => line.width.mul_add(-0.5, source_center),
            TextAlignment::Right => source_right - line.width,
        };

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

    Ok(placed)
}

#[allow(clippy::similar_names, clippy::too_many_arguments)]
fn source_anchored_layout<'a>(
    overlay: &'a TranslationOverlay,
    page_box: ValidRect,
    clipped: ValidRect,
    font_size: f32,
    language: Option<&str>,
    session: &mut ShapingSession<'_>,
    expansion: Option<SourceExpansion>,
    cache: &mut AnchoredCache<'a>,
) -> Result<Option<(Vec<PlacedLine>, f32)>> {
    if matches!(cache, AnchoredCache::Unchecked) {
        *cache = prepare_anchored(overlay, page_box, clipped, language, session, expansion)?
            .map_or(AnchoredCache::Ineligible, AnchoredCache::Ready);
    }

    let AnchoredCache::Ready(prepared) = cache else {
        return Ok(None);
    };

    if anchored_fits_at_size(prepared, overlay.alignment, page_box, clipped, font_size) {
        let placed = materialize_anchored(
            prepared,
            overlay.alignment,
            page_box,
            clipped,
            font_size,
            language,
            session,
        )?;
        return Ok(Some((placed, font_size)));
    }

    if !anchored_fits_at_size(
        prepared,
        overlay.alignment,
        page_box,
        clipped,
        MIN_FONT_SIZE,
    ) {
        return Ok(None);
    }

    let mut low = MIN_FONT_SIZE;
    let mut high = font_size;
    for _ in 0..FIT_SEARCH_STEPS {
        let candidate = f32::midpoint(low, high);
        #[allow(clippy::float_cmp)]
        if candidate == low || candidate == high {
            break;
        }
        if anchored_fits_at_size(prepared, overlay.alignment, page_box, clipped, candidate) {
            low = candidate;
        } else {
            high = candidate;
        }
    }

    let placed = materialize_anchored(
        prepared,
        overlay.alignment,
        page_box,
        clipped,
        low,
        language,
        session,
    )?;
    Ok(Some((placed, low)))
}

impl RenderBlock {
    #[allow(clippy::similar_names, clippy::too_many_arguments)]
    fn from_overlay_with_expansion<'a>(
        overlay: &'a TranslationOverlay,
        page_box: ValidRect,
        font_size: f32,
        language: Option<&str>,
        session: &mut ShapingSession<'_>,
        expansion: Option<SourceExpansion>,
        cache: &mut OverlayLayoutCache<'a>,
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
            overlay,
            page_box,
            clipped,
            font_size,
            language,
            session,
            expansion,
            &mut cache.anchored,
        )?;
        let (lines, placement, font_size) = if let Some((placed_lines, fitted_size)) = anchored {
            (
                placed_lines,
                BlockPlacement::Anchored { group },
                fitted_size,
            )
        } else {
            if cache.prepared_block.is_none() {
                cache.prepared_block =
                    Some(PreparedBlock::new(&overlay.translated, language, session)?);
            }
            let Some(prepared) = cache.prepared_block.as_mut() else {
                return Err(Error::PdfOverlay(
                    "Prepared layout block missing".to_string(),
                ));
            };
            let FittedBlock {
                lines,
                font_size,
                line_height,
            } = fit_block_to_cover(
                prepared,
                rendered_width,
                rendered_height,
                font_size,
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

fn fitted_line_height(wrap: &MeasuredWrap, font_size: f32, cover_height: f32) -> Option<f32> {
    let line_count = wrap.line_count();
    let line_height = (wrap.max_em_height * font_size * 1.1).max(font_size * LINE_HEIGHT_FACTOR);
    let first_ascent = wrap.first_ascent_ratio * font_size;
    let last_descent = wrap.last_descent_ratio * font_size;
    #[allow(clippy::cast_precision_loss)]
    let needed = (line_count.saturating_sub(1) as f32).mul_add(line_height, first_ascent)
        + last_descent
        + COVER_FIT_MARGIN;
    if needed <= cover_height {
        return Some(line_height);
    }
    if line_count < 2 {
        return Some(line_height);
    }
    #[allow(clippy::cast_precision_loss)]
    let tight =
        (cover_height - first_ascent - last_descent - COVER_FIT_MARGIN) / (line_count - 1) as f32;
    let no_overlap_floor = wrap.max_em_height * font_size;
    (tight >= no_overlap_floor).then_some(tight)
}

struct FittedBlock {
    lines: Vec<PositionedLine>,
    font_size: f32,
    line_height: f32,
}

fn fit_block_to_cover(
    prepared: &mut PreparedBlock<'_>,
    rendered_width: f32,
    cover_height: f32,
    font_size: f32,
    session: &mut ShapingSession<'_>,
) -> Result<FittedBlock> {
    let initial_wrap = prepared.measure_wrap(rendered_width, font_size, session)?;
    if let Some(line_height) = fitted_line_height(&initial_wrap, font_size, cover_height) {
        let lines = prepared.materialize(&initial_wrap, font_size, session)?;
        return Ok(FittedBlock {
            lines,
            font_size,
            line_height,
        });
    }

    let min_wrap = prepared.measure_wrap(rendered_width, MIN_FONT_SIZE, session)?;
    let min_fit = fitted_line_height(&min_wrap, MIN_FONT_SIZE, cover_height);
    if min_fit.is_none() {
        let line_height =
            (min_wrap.max_em_height * MIN_FONT_SIZE * 1.1).max(MIN_FONT_SIZE * LINE_HEIGHT_FACTOR);
        let lines = prepared.materialize(&min_wrap, MIN_FONT_SIZE, session)?;
        return Ok(FittedBlock {
            lines,
            font_size: MIN_FONT_SIZE,
            line_height,
        });
    }

    let mut best_wrap = min_wrap;
    let mut best_fit = min_fit;
    let mut low = MIN_FONT_SIZE;
    let mut high = font_size;

    // Closed-form line-count upper bound: any size s >= MIN_FONT_SIZE yields at
    // least `min_lines` wrapped lines, so probing the analytical ceiling narrows
    // the search bracket immediately without compromising exactness.
    let min_lines = best_wrap.line_count();
    if min_lines >= 2 && cover_height > COVER_FIT_MARGIN {
        #[allow(clippy::cast_precision_loss)]
        let denom = ((min_lines - 1) as f32).mul_add(
            best_wrap.max_em_height,
            best_wrap.first_ascent_ratio + best_wrap.last_descent_ratio,
        );
        if denom > 0.0 {
            let est_high = ((cover_height - COVER_FIT_MARGIN) / denom) * 1.02;
            if est_high > low + FIT_CONVERGENCE_PT && est_high < high {
                let probe_wrap = prepared.measure_wrap(rendered_width, est_high, session)?;
                if let Some(probe_fit) = fitted_line_height(&probe_wrap, est_high, cover_height) {
                    low = est_high;
                    best_wrap = probe_wrap;
                    best_fit = Some(probe_fit);
                } else {
                    high = est_high;
                }
            }
        }
    }

    for _ in 0..FIT_SEARCH_STEPS {
        if high - low <= FIT_CONVERGENCE_PT {
            break;
        }
        let candidate = f32::midpoint(low, high);
        #[allow(clippy::float_cmp)]
        if candidate == low || candidate == high {
            break;
        }
        let candidate_wrap = prepared.measure_wrap(rendered_width, candidate, session)?;
        if let Some(candidate_fit) = fitted_line_height(&candidate_wrap, candidate, cover_height) {
            low = candidate;
            best_wrap = candidate_wrap;
            best_fit = Some(candidate_fit);
        } else {
            high = candidate;
        }
    }

    let line_height = best_fit
        .unwrap_or_else(|| (best_wrap.max_em_height * low * 1.1).max(low * LINE_HEIGHT_FACTOR));
    let lines = prepared.materialize(&best_wrap, low, session)?;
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
    debug_assert!(
        blocks
            .windows(2)
            .all(|pair| pair[0].text_top_y() >= pair[1].text_top_y())
    );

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
            debug_assert!(block.text_top_y() <= highest_allowed_top + 0.001);
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn harmonize_anchored_groups<'a>(
    blocks: &mut [RenderBlock],
    overlays: &'a [TranslationOverlay],
    expansions: &[Option<SourceExpansion>],
    page_box: ValidRect,
    language: Option<&str>,
    session: &mut ShapingSession<'_>,
    caches: &mut [OverlayLayoutCache<'a>],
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
                &mut caches[idx],
            )?;
        }
    }

    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn build_render_blocks<'a>(
    overlays: &'a [TranslationOverlay],
    expansions: &[Option<SourceExpansion>],
    cached_caps: &[Option<RenderBlock>],
    page_box: ValidRect,
    font_size_override: Option<f32>,
    scale: f32,
    language: Option<&str>,
    session: &mut ShapingSession<'_>,
    caches: &mut [OverlayLayoutCache<'a>],
) -> Result<Vec<RenderBlock>> {
    let mut blocks = Vec::with_capacity(overlays.len());
    for (idx, overlay) in overlays.iter().enumerate() {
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
            blocks.push(capped.clone());
            continue;
        }
        blocks.push(RenderBlock::from_overlay_with_expansion(
            overlay,
            page_box,
            font_size,
            language,
            session,
            expansions[idx],
            &mut caches[idx],
        )?);
    }

    harmonize_anchored_groups(
        &mut blocks,
        overlays,
        expansions,
        page_box,
        language,
        session,
        caches,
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

    let mut session = fonts.shaping_session();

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

    let expansions = source_expansions(overlays);
    let mut caches: Vec<OverlayLayoutCache<'_>> = (0..overlays.len())
        .map(|_| OverlayLayoutCache::new())
        .collect();

    let mut max_requested = MIN_FONT_SIZE;
    let mut initial_blocks = Vec::with_capacity(overlays.len());
    for (idx, overlay) in overlays.iter().enumerate() {
        let requested = font_size_override
            .or_else(|| expansions[idx].map(|exp| exp.group_font_size))
            .unwrap_or(overlay.font_size);
        if !requested.is_finite() {
            return Err(Error::PdfOverlay(
                "Translation font size must be finite".to_string(),
            ));
        }
        let font_size = requested.clamp(MIN_FONT_SIZE, MAX_FONT_SIZE);
        max_requested = max_requested.max(font_size);
        initial_blocks.push(RenderBlock::from_overlay_with_expansion(
            overlay,
            page_box,
            font_size,
            language,
            &mut session,
            expansions[idx],
            &mut caches[idx],
        )?);
    }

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
        &mut session,
        &mut caches,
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
            &mut session,
            &mut caches,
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
            if (overflowing_scale - fitting_scale) * max_requested <= FIT_CONVERGENCE_PT {
                break;
            }
            let candidate_scale = f32::midpoint(fitting_scale, overflowing_scale);
            let candidate = build_render_blocks(
                overlays,
                &expansions,
                &cached_caps,
                page_box,
                font_size_override,
                candidate_scale,
                language,
                &mut session,
                &mut caches,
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
    debug_assert!(bottom >= page_bottom - 0.002 && top <= page_top + 0.002);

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
        self.apply_overlays_inner(
            OverlayInput::Bytes {
                pdf_bytes,
                background: BackgroundMode::RenderIfNeeded,
            },
            page_index,
            overlays,
        )
    }

    pub fn apply_overlays_for_document(
        &self,
        doc: &PdfDocument,
        page_index: PageIndex,
        overlays: &[TranslationOverlay],
    ) -> Result<Vec<u8>> {
        self.apply_overlays_inner(
            OverlayInput::Document {
                doc,
                background: BackgroundMode::RenderIfNeeded,
            },
            page_index,
            overlays,
        )
    }

    pub fn apply_overlays_with_background(
        &self,
        pdf_bytes: &[u8],
        page_index: PageIndex,
        overlays: &[TranslationOverlay],
        background: Option<&PageBackground>,
    ) -> Result<Vec<u8>> {
        self.apply_overlays_inner(
            OverlayInput::Bytes {
                pdf_bytes,
                background: BackgroundMode::Provided(background),
            },
            page_index,
            overlays,
        )
    }

    pub fn apply_overlays_for_document_with_background(
        &self,
        doc: &PdfDocument,
        page_index: PageIndex,
        overlays: &[TranslationOverlay],
        background: Option<&PageBackground>,
    ) -> Result<Vec<u8>> {
        self.apply_overlays_inner(
            OverlayInput::Document {
                doc,
                background: BackgroundMode::Provided(background),
            },
            page_index,
            overlays,
        )
    }

    fn apply_overlays_inner(
        &self,
        input: OverlayInput<'_>,
        page_index: PageIndex,
        overlays: &[TranslationOverlay],
    ) -> Result<Vec<u8>> {
        let page_num = page_index.as_usize();
        let span = info_span!(
            "pdf_overlay",
            page = page_num,
            overlays = overlays.len(),
            out_bytes = tracing::field::Empty,
            duration_ms = tracing::field::Empty,
        );
        let _guard = span.enter();
        let started = Instant::now();

        let fonts = self.fonts.as_ref();

        let parsed_owned = match input {
            OverlayInput::Bytes { pdf_bytes, .. } => {
                let load_span = info_span!(
                    "pdf_parse_overlay",
                    bytes = pdf_bytes.len(),
                    pages = tracing::field::Empty,
                    duration_ms = tracing::field::Empty,
                );
                let _load_guard = load_span.enter();
                let load_started = Instant::now();
                let loaded = parse_unencrypted_pdf(Arc::new(pdf_bytes.to_vec()))?;
                load_span.record("pages", loaded.pages().len());
                load_span.record(
                    "duration_ms",
                    load_started.elapsed().as_secs_f64() * 1_000.0,
                );
                Some(loaded)
            }
            OverlayInput::Document { .. } => None,
        };

        let (hayro_pdf, source_bytes_len) = match (input, parsed_owned.as_ref()) {
            (OverlayInput::Document { doc, .. }, _) => (doc.hayro_pdf(), doc.bytes().len()),
            (OverlayInput::Bytes { pdf_bytes, .. }, Some(pdf)) => (pdf, pdf_bytes.len()),
            (OverlayInput::Bytes { .. }, None) => {
                return Err(Error::PdfOverlay("Parsed PDF missing".to_string()));
            }
        };

        let total_pages = hayro_pdf.pages().len();
        let validated_index = PageIndex::try_from_page_num(page_num, total_pages)?;
        let (extracted, geometry) = {
            let extract_span = info_span!(
                "pdf_extract_page",
                page = page_num,
                kept_objects = tracing::field::Empty,
                duration_ms = tracing::field::Empty,
            );
            let _extract_guard = extract_span.enter();
            let extract_started = Instant::now();
            let result = extract_single_page_with_geometry(hayro_pdf, validated_index)?;
            extract_span.record("kept_objects", result.0.doc.objects().len());
            extract_span.record(
                "duration_ms",
                extract_started.elapsed().as_secs_f64() * 1_000.0,
            );
            result
        };

        let owned_background = match input {
            OverlayInput::Bytes {
                pdf_bytes,
                background: BackgroundMode::RenderIfNeeded,
            } if !overlays.is_empty() => match PageBackground::render(pdf_bytes, validated_index) {
                Ok(bg) => Some(bg),
                Err(error) => {
                    tracing::warn!(
                        page = page_num,
                        error = %error,
                        "Background sampling failed; falling back to white overlay covers"
                    );
                    None
                }
            },
            OverlayInput::Document {
                doc,
                background: BackgroundMode::RenderIfNeeded,
            } if !overlays.is_empty() => {
                match PageBackground::render_from_doc(doc, validated_index) {
                    Ok(bg) => Some(bg),
                    Err(error) => {
                        tracing::warn!(
                            page = page_num,
                            error = %error,
                            "Background sampling failed; falling back to white overlay covers"
                        );
                        None
                    }
                }
            }
            OverlayInput::Bytes { .. } | OverlayInput::Document { .. } => None,
        };
        let background = match input {
            OverlayInput::Bytes {
                background: BackgroundMode::Provided(bg),
                ..
            }
            | OverlayInput::Document {
                background: BackgroundMode::Provided(bg),
                ..
            } => bg,
            OverlayInput::Bytes {
                background: BackgroundMode::RenderIfNeeded,
                ..
            }
            | OverlayInput::Document {
                background: BackgroundMode::RenderIfNeeded,
                ..
            } => owned_background.as_ref(),
        };

        let (overlay_content, encoding) =
            self.create_overlay_content(overlays, geometry, background)?;

        let mut doc = extracted.doc;
        fonts.embed_encodings(&mut doc, extracted.page_id, &encoding)?;
        Self::append_content_to_page(&mut doc, extracted.page_id, &overlay_content)?;
        if doc.prune_unreachable(extracted.catalog_id) > 0 {
            doc.compact_ids()?;
        }

        let output = {
            let save_span = info_span!(
                "pdf_save",
                out_bytes = tracing::field::Empty,
                duration_ms = tracing::field::Empty,
            );
            let _save_guard = save_span.enter();
            let save_started = Instant::now();
            let mut out = Vec::with_capacity(source_bytes_len.min(512 * 1024));
            doc.write_to(&mut out)?;
            save_span.record("out_bytes", out.len());
            save_span.record(
                "duration_ms",
                save_started.elapsed().as_secs_f64() * 1_000.0,
            );
            out
        };

        span.record("out_bytes", output.len());
        span.record("duration_ms", started.elapsed().as_secs_f64() * 1_000.0);
        Ok(output)
    }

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
                    .map(|glyph| (glyph.font_id, glyph.gid, &glyph.unicode))
            })
        }))?;

        let covers: Vec<(ValidRect, [f32; 3])> = {
            let cover_span = info_span!(
                "cover_sample_expand",
                blocks = blocks.len(),
                has_background = background.is_some(),
                duration_ms = tracing::field::Empty,
            );
            let _cover_guard = cover_span.enter();
            let cover_started = Instant::now();
            let clipped_samples: Vec<Option<ValidRect>> = blocks
                .iter()
                .map(|block| {
                    block
                        .sample_bbox
                        .clip_to(page_box.width(), page_box.height())
                })
                .collect();
            let mut resolved = Vec::with_capacity(blocks.len());
            for (idx, block) in blocks.iter().enumerate() {
                let entry = if let Some(page) = background
                    && let Some(sample) = clipped_samples[idx]
                {
                    let limits = cover_expand_limits(idx, sample, &clipped_samples, page_box);
                    let (expanded_clipped, fill_rgb) = page.resolve_cover_with_ink(
                        sample,
                        limits,
                        page_box.width(),
                        page_box.height(),
                    );
                    let x = page_box.x0() + expanded_clipped.x0();
                    let bottom_y = page_box.y1() - expanded_clipped.y1();
                    let cover = ValidRect::try_new(
                        x,
                        bottom_y,
                        x + expanded_clipped.width(),
                        bottom_y + expanded_clipped.height(),
                    )
                    .unwrap_or(block.cover);
                    (cover, fill_rgb)
                } else {
                    (block.cover, [1.0, 1.0, 1.0])
                };
                resolved.push(entry);
            }
            cover_span.record(
                "duration_ms",
                cover_started.elapsed().as_secs_f64() * 1_000.0,
            );
            resolved
        };

        let emit_span = info_span!(
            "content_emit",
            blocks = blocks.len(),
            lines = tracing::field::Empty,
            glyphs = tracing::field::Empty,
            content_bytes = tracing::field::Empty,
            duration_ms = tracing::field::Empty,
        );
        let _emit_guard = emit_span.enter();
        let emit_started = Instant::now();

        let mut content = String::with_capacity(blocks.len().saturating_mul(256).max(256));
        content.push_str("q\n");
        let [xx, xy, yx, yy, offset_x, offset_y] = geometry.content_matrix();
        let _ = writeln!(content, "{xx} {xy} {yx} {yy} {offset_x} {offset_y} cm");

        // Draw all opaque covers before any text so later covers never obscure earlier text.
        for &(cover_rect, [red, green, blue]) in &covers {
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

        let [r, g, b] = self.options.text_color.as_f32_triple();
        let _ = writeln!(content, "{r} {g} {b} rg");

        let mut total_lines = 0_usize;
        let mut total_glyphs = 0_usize;

        for block in &blocks {
            let font_size = block.font_size;
            let font_size_f64 = f64::from(font_size);
            for placed in &block.lines {
                total_lines += 1;
                let _ = writeln!(
                    content,
                    "/Span << /PDFTranslator true /ActualText <{}> >> BDC",
                    actual_text_hex(&placed.line.logical_text)
                );
                // Reset text-state parameters as defense-in-depth alongside q/Q isolation.
                content.push_str("BT\n0 Tc 0 Tw 100 Tz 0 TL 0 Tr 0 Ts\n");

                let mut active_font: Option<(FontId, u32)> = None;
                let mut tj_open = false;
                let mut cur_y = 0.0_f64;
                let mut pdf_x = 0.0_f64;

                for glyph in &placed.line.glyphs {
                    debug_assert!(
                        glyph.x_advance.is_finite()
                            && glyph.y_advance.is_finite()
                            && glyph.x.is_finite()
                            && glyph.y.is_finite()
                    );
                    total_glyphs += 1;
                    let cid = glyph.unicode.with_str(|unicode| {
                        FontCollection::cid_for(&encoding, glyph.font_id, glyph.gid, unicode)
                    })?;
                    let font_key = (glyph.font_id, font_size.to_bits());
                    let glyph_x = f64::from(placed.x + glyph.x);
                    let glyph_y = f64::from(placed.baseline_y + glyph.y);
                    let w0 = self
                        .fonts
                        .face(glyph.font_id)
                        .glyph_pdf_width_1000(glyph.gid)?;

                    let font_changed = active_font != Some(font_key);
                    let need_new_run = if !tj_open || font_changed || (glyph_y - cur_y).abs() > 1e-4
                    {
                        true
                    } else {
                        let adj_exact = (pdf_x - glyph_x) * 1000.0 / font_size_f64;
                        !adj_exact.is_finite() || adj_exact.abs() > MAX_TJ_ADJUSTMENT
                    };

                    if need_new_run {
                        if tj_open {
                            content.push_str(">] TJ\n");
                        }
                        if font_changed {
                            let _ = writeln!(
                                content,
                                "/{} {font_size} Tf",
                                self.fonts.resource_name(glyph.font_id),
                            );
                            active_font = Some(font_key);
                        }
                        let origin_x = placed.x + glyph.x;
                        let origin_y = placed.baseline_y + glyph.y;
                        let _ = writeln!(content, "1 0 0 1 {origin_x} {origin_y} Tm");
                        content.push_str("[<");
                        tj_open = true;
                        pdf_x = glyph_x;
                        cur_y = glyph_y;
                    } else {
                        let adj_exact = (pdf_x - glyph_x) * 1000.0 / font_size_f64;
                        #[allow(clippy::cast_possible_truncation)]
                        let adj_int = adj_exact.round() as i64;
                        if adj_int != 0 {
                            let _ = write!(content, "> {adj_int} <");
                            #[allow(clippy::cast_precision_loss)]
                            {
                                pdf_x -= (adj_int as f64) * font_size_f64 / 1000.0;
                            }
                        }
                    }

                    let _ = write!(content, "{cid:04X}");
                    #[allow(clippy::cast_precision_loss)]
                    {
                        pdf_x += (w0 as f64) * font_size_f64 / 1000.0;
                    }
                }

                if tj_open {
                    content.push_str(">] TJ\n");
                }
                content.push_str("ET\nEMC\n");
            }
        }

        content.push_str("Q\n");

        emit_span.record("lines", total_lines);
        emit_span.record("glyphs", total_glyphs);
        emit_span.record("content_bytes", content.len());
        emit_span.record(
            "duration_ms",
            emit_started.elapsed().as_secs_f64() * 1_000.0,
        );
        Ok((content, encoding))
    }

    fn append_content_to_page(doc: &mut PdfDoc, page_id: u32, content: &str) -> Result<()> {
        let resolved_page_id = doc.resolve_indirect_id(page_id, "Page")?;
        let existing_contents = match doc.get(resolved_page_id) {
            Some(PdfVal::Dict(dict)) => dict.get(b"Contents").cloned(),
            _ => None,
        };

        let existing_stream_ids = match existing_contents {
            Some(contents) => flatten_contents_streams(doc, contents)?,
            None => Vec::new(),
        };
        let has_existing = !existing_stream_ids.is_empty();

        // Wrap existing page streams in `q ... Q` (prepend a `q\n` stream and start
        // the overlay stream with `Q\n`) so leaked CTM, clip paths, and graphics state
        // from prior content streams cannot corrupt overlay placement or rendering.
        let mut final_content = Vec::with_capacity(content.len() + usize::from(has_existing) * 2);
        if has_existing {
            final_content.extend_from_slice(b"Q\n");
        }
        final_content.extend_from_slice(content.as_bytes());

        let content_id = doc.add_object(PdfVal::Stream(PdfStream::compressed(
            PdfDict::new(),
            &final_content,
        )))?;

        let new_contents = if has_existing {
            let save_id = doc.add_object(PdfVal::Stream(PdfStream::raw(
                PdfDict::new(),
                b"q\n".to_vec(),
            )))?;
            let mut flat = Vec::with_capacity(existing_stream_ids.len() + 2);
            flat.push(PdfVal::Ref(save_id));
            flat.extend(existing_stream_ids.into_iter().map(PdfVal::Ref));
            flat.push(PdfVal::Ref(content_id));
            PdfVal::Array(flat)
        } else {
            PdfVal::Ref(content_id)
        };

        let page = doc.get_mut(resolved_page_id).ok_or_else(|| {
            Error::PdfStructure(format!("Failed to get page ({resolved_page_id}, 0)"))
        })?;
        if let PdfVal::Dict(dict) = page {
            dict.set(b"Contents", new_contents);
        }

        Ok(())
    }
}

fn flatten_contents_streams(doc: &mut PdfDoc, root: PdfVal) -> Result<Vec<u32>> {
    // ISO 32000-1 §7.7.3.3 allows /Contents to be a stream, an array of stream
    // refs, or an indirect reference to an array; flatten to a 1D stream ref list.
    let mut result: Vec<u32> = Vec::new();
    let mut stack: Vec<(PdfVal, usize)> = vec![(root, 0)];
    let mut visited_arrays: HashSet<u32> = HashSet::new();

    while let Some((mut item, depth)) = stack.pop() {
        if depth > MAX_PDF_OBJECT_DEPTH {
            return Err(Error::PdfStructure(format!(
                "Contents nesting exceeded maximum depth ({MAX_PDF_OBJECT_DEPTH})"
            )));
        }
        match &mut item {
            PdfVal::Null => {}
            PdfVal::Stream(stream) => {
                let moved = std::mem::replace(stream, PdfStream::raw(PdfDict::new(), Vec::new()));
                let promoted_id = doc.add_object(PdfVal::Stream(moved))?;
                result.push(promoted_id);
            }
            PdfVal::Array(items) => {
                for entry in std::mem::take(items).into_iter().rev() {
                    stack.push((entry, depth + 1));
                }
            }
            PdfVal::Ref(id) => {
                let resolved_id = doc.resolve_indirect_id(*id, "Contents")?;
                match doc.get(resolved_id).cloned() {
                    Some(PdfVal::Stream(_)) => result.push(resolved_id),
                    Some(mut array_val @ PdfVal::Array(_)) => {
                        if !visited_arrays.insert(resolved_id) {
                            return Err(Error::PdfStructure(format!(
                                "Cycle in Contents array at ({resolved_id}, 0)"
                            )));
                        }
                        if let PdfVal::Array(items) = &mut array_val {
                            for entry in std::mem::take(items).into_iter().rev() {
                                stack.push((entry, depth + 1));
                            }
                        }
                    }
                    Some(PdfVal::Null) | None => {}
                    Some(_) => {
                        return Err(Error::PdfStructure(
                            "Page Contents entry is neither a stream nor an array".to_string(),
                        ));
                    }
                }
            }
            _ => {
                return Err(Error::PdfStructure(
                    "Page Contents entry is neither a stream nor an array".to_string(),
                ));
            }
        }
    }

    Ok(result)
}

pub fn extract_single_page_from_document(
    doc: &PdfDocument,
    page_index: PageIndex,
) -> Result<Vec<u8>> {
    let extracted = extract_single_page_doc(doc.hayro_pdf(), page_index)?;
    extracted.doc.to_bytes()
}

pub fn extract_single_page_pdf(pdf_bytes: &[u8], page_index: PageIndex) -> Result<Vec<u8>> {
    let pdf = parse_unencrypted_pdf(Arc::new(pdf_bytes.to_vec()))?;
    let extracted = extract_single_page_doc(&pdf, page_index)?;
    extracted.doc.to_bytes()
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

const FONT_STREAM_ENCODING_KEYS: [&[u8]; 3] = [b"Filter", b"DecodeParms", b"Length1"];

fn consume_hash_field(context: &mut Sha256, value: &[u8]) {
    context.update(u64::try_from(value.len()).unwrap_or(u64::MAX).to_be_bytes());
    context.update(value);
}

fn embedded_font_stream_fingerprint(stream: &PdfStream) -> [u8; 32] {
    let mut context = Sha256::new();
    consume_hash_field(&mut context, b"pdf-translator-encoded-font-v2");
    consume_hash_field(&mut context, &stream.data);
    for key in FONT_STREAM_ENCODING_KEYS {
        consume_hash_field(&mut context, key);
        match stream.dict.get(key) {
            Some(value) => {
                context.update([1]);
                consume_pdf_val(&mut context, value);
            }
            None => context.update([0]),
        }
    }
    context.finalize().into()
}

fn embedded_font_streams_are_identical(left: &PdfStream, right: &PdfStream) -> bool {
    left.data == right.data
        && FONT_STREAM_ENCODING_KEYS
            .iter()
            .all(|key| left.dict.get(key) == right.dict.get(key))
}

fn font_descriptor_fingerprint(dictionary: &PdfDict) -> [u8; 32] {
    let mut context = Sha256::new();
    consume_hash_field(&mut context, b"pdf-translator-font-descriptor-v1");
    consume_pdf_dict(&mut context, dictionary);
    context.finalize().into()
}

fn deduplicate_embedded_true_type_fonts(document: &mut PdfDoc) -> usize {
    let span = info_span!(
        "dedup_fonts",
        descriptors = tracing::field::Empty,
        deduped_font_files = tracing::field::Empty,
        deduped_descriptors = tracing::field::Empty,
        duration_ms = tracing::field::Empty,
    );
    let _guard = span.enter();
    let started = Instant::now();

    let descriptor_font_files: Vec<(u32, u32)> = document
        .objects()
        .iter()
        .filter_map(|(descriptor_id, object)| {
            let dictionary = object.as_dict()?;
            if !dictionary.is_type(b"FontDescriptor") {
                return None;
            }
            let font_file_id = dictionary.get(b"FontFile2")?.as_ref_id()?;
            Some((*descriptor_id, font_file_id))
        })
        .collect();

    let mut canonical_programs: BTreeMap<[u8; 32], Vec<u32>> = BTreeMap::new();
    let mut seen_font_file_ids = HashSet::new();
    let mut font_file_replacements: HashMap<u32, u32> = HashMap::new();
    for &(_, font_file_id) in &descriptor_font_files {
        if !seen_font_file_ids.insert(font_file_id)
            || font_file_replacements.contains_key(&font_file_id)
        {
            continue;
        }
        let Ok(PdfVal::Stream(stream)) = document.resolve_object(font_file_id, "FontFile2") else {
            continue;
        };
        let fingerprint = embedded_font_stream_fingerprint(stream);
        let canonical_id = canonical_programs
            .get(&fingerprint)
            .into_iter()
            .flatten()
            .copied()
            .find(|canonical_id| {
                let Ok(PdfVal::Stream(canonical)) =
                    document.resolve_object(*canonical_id, "FontFile2")
                else {
                    return false;
                };
                embedded_font_streams_are_identical(stream, canonical)
            });
        if let Some(canonical_id) = canonical_id {
            font_file_replacements.insert(font_file_id, canonical_id);
        } else {
            canonical_programs
                .entry(fingerprint)
                .or_default()
                .push(font_file_id);
        }
    }

    // Rewrite FontFile2 references on FontDescriptors locally before fingerprinting
    // descriptors so full-document replacement runs only once.
    if !font_file_replacements.is_empty() {
        for &(descriptor_id, _) in &descriptor_font_files {
            if let Some(object) = document.get_mut(descriptor_id) {
                remap_val_references(object, &font_file_replacements);
            }
        }
    }

    let mut canonical_descriptors: BTreeMap<[u8; 32], Vec<u32>> = BTreeMap::new();
    let mut descriptor_replacements: HashMap<u32, u32> = HashMap::new();
    for &(descriptor_id, _) in &descriptor_font_files {
        let Some(PdfVal::Dict(dictionary)) = document.get(descriptor_id) else {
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
                    document.get(*canonical_id),
                    Some(PdfVal::Dict(canonical)) if canonical == dictionary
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

    let deduped_font_files = font_file_replacements.len();
    let deduped_descriptors = descriptor_replacements.len();

    let mut combined_replacements = font_file_replacements;
    combined_replacements.extend(descriptor_replacements);
    let removed = combined_replacements.len();
    document.apply_replacements(&combined_replacements);

    span.record("descriptors", descriptor_font_files.len());
    span.record("deduped_font_files", deduped_font_files);
    span.record("deduped_descriptors", deduped_descriptors);
    span.record("duration_ms", started.elapsed().as_secs_f64() * 1_000.0);
    removed
}

const MAX_MERGE_FONT_BYTES: usize = 32 * 1024 * 1024;
const MAX_CID_TO_GID_BYTES: usize = 65_536 * 2;
const MAX_TO_UNICODE_BYTES: usize = 4 * 1024 * 1024;
const MAX_CONTENT_STREAM_BYTES: usize = 16 * 1024 * 1024;
const MAX_CONTENT_GSTATE_DEPTH: usize = 256;
const MAX_CONTENT_OPERANDS: usize = 4_096;
const MAX_TJ_ARRAY_ELEMENTS: usize = 131_072;
const MAX_PDF_NAME_BYTES: usize = 4_096;
const MAX_W_ENTRIES: usize = 65_536;
const MAX_CMAP_ENTRIES: usize = 65_536;
const MAX_CMAP_TOKENS: usize = 524_288;
const MAX_CMAP_UTF16_UNITS: usize = 256;
const MAX_XOBJECT_SCAN_OBJECTS: usize = 1_024;

const DESCRIPTOR_METRICS_KEYS: [&[u8]; 8] = [
    b"Flags",
    b"ItalicAngle",
    b"Ascent",
    b"Descent",
    b"CapHeight",
    b"StemV",
    b"FontBBox",
    b"FontFamily",
];

fn is_translation_font_resource_name(name: &[u8]) -> bool {
    matches!(
        name,
        b"FTransLatin" | b"FTransArabic" | b"FTransHebrew" | b"FTransSymbols"
    ) || name.starts_with(b"FTransPack")
}

fn split_subset_font_name(name: &[u8]) -> Option<&str> {
    if name.len() <= 7 || name[6] != b'+' || !name[..6].iter().all(u8::is_ascii_uppercase) {
        return None;
    }
    let base = std::str::from_utf8(&name[7..]).ok()?;
    if base.is_empty()
        || !base
            .bytes()
            .all(|byte| byte.is_ascii_graphic() && byte != b'+')
    {
        return None;
    }
    Some(base)
}

const fn is_pdf_whitespace(byte: u8) -> bool {
    matches!(byte, 0x00 | 0x09 | 0x0A | 0x0C | 0x0D | 0x20)
}

const fn is_pdf_delimiter(byte: u8) -> bool {
    matches!(
        byte,
        b'(' | b')' | b'<' | b'>' | b'[' | b']' | b'{' | b'}' | b'/' | b'%'
    )
}

const fn hex_nibble(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

fn is_pdf_number(token: &[u8]) -> bool {
    let body = match token.first() {
        Some(b'+' | b'-') => &token[1..],
        Some(_) => token,
        None => return false,
    };
    if body.is_empty() {
        return false;
    }
    let mut saw_dot = false;
    let mut saw_digit = false;
    for &byte in body {
        if byte.is_ascii_digit() {
            saw_digit = true;
        } else if byte == b'.' && !saw_dot {
            saw_dot = true;
        } else {
            return false;
        }
    }
    saw_digit
}

fn write_u16_hex_upper(out: &mut Vec<u8>, value: u16) {
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    out.push(HEX[usize::from((value >> 12) & 0xF)]);
    out.push(HEX[usize::from((value >> 8) & 0xF)]);
    out.push(HEX[usize::from((value >> 4) & 0xF)]);
    out.push(HEX[usize::from(value & 0xF)]);
}

fn pdf_val_to_exact_i64(val: &PdfVal) -> Option<i64> {
    match val {
        PdfVal::Int(value) => Some(*value),
        PdfVal::Real(value)
            if value.is_finite()
                && value.fract() == 0.0
                && *value >= -1_000_000_000.0
                && *value <= 1_000_000_000.0 =>
        {
            #[allow(clippy::cast_possible_truncation)]
            Some(*value as i64)
        }
        _ => None,
    }
}

enum CidToGidSource {
    Identity,
    Table(Vec<u8>),
}

impl CidToGidSource {
    fn lookup(&self, cid: u16, num_glyphs: u16) -> Option<u16> {
        let gid = match self {
            Self::Identity => cid,
            Self::Table(bytes) => {
                let offset = usize::from(cid) * 2;
                let pair = bytes.get(offset..offset + 2)?;
                u16::from_be_bytes([pair[0], pair[1]])
            }
        };
        (gid < num_glyphs).then_some(gid)
    }
}

struct CidWidthTable {
    default_width: i64,
    explicit: Option<HashMap<u16, i64>>,
}

impl CidWidthTable {
    fn lookup(&self, cid: u16) -> Option<i64> {
        self.explicit
            .as_ref()
            .map_or(Some(self.default_width), |map| map.get(&cid).copied())
    }
}

struct ParsedSubsetFont {
    base_ps_name: String,
    fingerprint: SubsetMergeFingerprint,
    descriptor_metrics_hash: [u8; 32],
    descriptor: PdfDict,
    cid_system_info: PdfDict,
    default_width: i64,
    sfnt_bytes: Vec<u8>,
    num_glyphs: u16,
    cid_to_gid: CidToGidSource,
    widths: CidWidthTable,
    to_unicode: HashMap<u16, Vec<u16>>,
}

impl ParsedSubsetFont {
    fn resolve_cid(&self, cid: u16) -> Option<(u16, i64)> {
        let gid = self.cid_to_gid.lookup(cid, self.num_glyphs)?;
        let width = self.widths.lookup(cid)?;
        Some((gid, width))
    }
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
struct MergeBucketKey {
    base_ps_name: String,
    fingerprint: SubsetMergeFingerprint,
    descriptor_metrics_hash: [u8; 32],
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
struct UnifiedCidKey {
    merged_gid: u16,
    width_1000: i64,
    to_unicode_utf16: Option<Vec<u16>>,
}

struct DecodedContentStream {
    stream_id: u32,
    plain_bytes: Vec<u8>,
}

struct PageContentsCache {
    streams: Vec<DecodedContentStream>,
}

struct HexCidPatch {
    inner_start: usize,
    inner_end: usize,
    old_cids: Vec<u16>,
}

struct ValidatedPageUsage {
    page_id: u32,
    resource_name: Vec<u8>,
    used_cids: BTreeSet<u16>,
    per_stream_patches: Vec<Vec<HexCidPatch>>,
}

struct FontInstanceGroup<'a> {
    font: &'a ParsedSubsetFont,
    usages: Vec<ValidatedPageUsage>,
}

struct ResolvedHexPatch {
    inner_start: usize,
    inner_end: usize,
    new_cids: Vec<u16>,
}

struct PageRewritePlan {
    font_updates: BTreeMap<Vec<u8>, u32>,
    stream_patches: Vec<Vec<ResolvedHexPatch>>,
}

enum CMapToken {
    Hex(Vec<u8>),
    Word(Vec<u8>),
    ArrayOpen,
    ArrayClose,
    Other,
}

fn tokenize_cmap(bytes: &[u8]) -> Option<Vec<CMapToken>> {
    let mut tokens = Vec::new();
    let mut pos = 0_usize;
    while pos < bytes.len() {
        skip_pdf_ws_and_comments(bytes, &mut pos);
        if pos >= bytes.len() {
            break;
        }
        if tokens.len() >= MAX_CMAP_TOKENS {
            return None;
        }
        match bytes[pos] {
            b'<' => {
                if bytes.get(pos + 1) == Some(&b'<') {
                    pos += 2;
                    tokens.push(CMapToken::Other);
                } else {
                    pos += 1;
                    let hex_bytes = read_even_hex_string(bytes, &mut pos)?;
                    tokens.push(CMapToken::Hex(hex_bytes));
                }
            }
            b'>' => {
                if bytes.get(pos + 1) != Some(&b'>') {
                    return None;
                }
                pos += 2;
                tokens.push(CMapToken::Other);
            }
            b'(' => {
                skip_pdf_lit_string(bytes, &mut pos)?;
                tokens.push(CMapToken::Other);
            }
            b'[' => {
                pos += 1;
                tokens.push(CMapToken::ArrayOpen);
            }
            b']' => {
                pos += 1;
                tokens.push(CMapToken::ArrayClose);
            }
            b'/' => {
                let _ = read_pdf_name(bytes, &mut pos)?;
                tokens.push(CMapToken::Other);
            }
            b')' | b'{' | b'}' => return None,
            _ => {
                let start = pos;
                while pos < bytes.len()
                    && !is_pdf_whitespace(bytes[pos])
                    && !is_pdf_delimiter(bytes[pos])
                {
                    pos += 1;
                }
                tokens.push(CMapToken::Word(bytes[start..pos].to_vec()));
            }
        }
    }
    Some(tokens)
}

fn read_even_hex_string(bytes: &[u8], pos: &mut usize) -> Option<Vec<u8>> {
    let mut out = Vec::new();
    let mut pending_hi: Option<u8> = None;
    while *pos < bytes.len() {
        let byte = bytes[*pos];
        *pos += 1;
        if byte == b'>' {
            return pending_hi.is_none().then_some(out);
        }
        if is_pdf_whitespace(byte) {
            continue;
        }
        let nibble = hex_nibble(byte)?;
        if let Some(hi) = pending_hi.take() {
            out.push((hi << 4) | nibble);
        } else {
            pending_hi = Some(nibble);
        }
    }
    None
}

fn decode_utf16be_units(bytes: &[u8]) -> Option<Vec<u16>> {
    if bytes.is_empty() || !bytes.len().is_multiple_of(2) || bytes.len() > MAX_CMAP_UTF16_UNITS * 2
    {
        return None;
    }
    let mut units = Vec::with_capacity(bytes.len() / 2);
    for pair in bytes.chunks_exact(2) {
        units.push(u16::from_be_bytes([pair[0], pair[1]]));
    }
    Some(units)
}

fn parse_cmap_count(token: Option<&CMapToken>, max: usize) -> Option<usize> {
    let Some(CMapToken::Word(word)) = token else {
        return None;
    };
    let text = std::str::from_utf8(word).ok()?;
    let count = text.parse::<usize>().ok()?;
    (count <= max).then_some(count)
}

fn parse_cmap_u16_hex(token: Option<&CMapToken>) -> Option<u16> {
    let Some(CMapToken::Hex(bytes)) = token else {
        return None;
    };
    if bytes.len() != 2 {
        return None;
    }
    Some(u16::from_be_bytes([bytes[0], bytes[1]]))
}

fn parse_to_unicode_cmap(bytes: &[u8]) -> Option<HashMap<u16, Vec<u16>>> {
    let tokens = tokenize_cmap(bytes)?;
    let mut mappings: HashMap<u16, Vec<u16>> = HashMap::new();
    let mut saw_codespace = false;
    let mut idx = 0_usize;

    while idx < tokens.len() {
        let CMapToken::Word(word) = &tokens[idx] else {
            idx += 1;
            continue;
        };
        match word.as_slice() {
            b"begincodespacerange" => {
                let count = parse_cmap_count(idx.checked_sub(1).and_then(|i| tokens.get(i)), 256)?;
                idx += 1;
                for _ in 0..count {
                    let lo = parse_cmap_u16_hex(tokens.get(idx))?;
                    let hi = parse_cmap_u16_hex(tokens.get(idx + 1))?;
                    if lo > hi {
                        return None;
                    }
                    idx += 2;
                }
                if !matches!(tokens.get(idx), Some(CMapToken::Word(end)) if end == b"endcodespacerange")
                {
                    return None;
                }
                saw_codespace = true;
                idx += 1;
            }
            b"beginbfchar" => {
                let count = parse_cmap_count(
                    idx.checked_sub(1).and_then(|i| tokens.get(i)),
                    MAX_CMAP_ENTRIES,
                )?;
                idx += 1;
                for _ in 0..count {
                    let src_cid = parse_cmap_u16_hex(tokens.get(idx))?;
                    let Some(CMapToken::Hex(dst_bytes)) = tokens.get(idx + 1) else {
                        return None;
                    };
                    let units = decode_utf16be_units(dst_bytes)?;
                    if mappings.len() >= MAX_CMAP_ENTRIES && !mappings.contains_key(&src_cid) {
                        return None;
                    }
                    mappings.insert(src_cid, units);
                    idx += 2;
                }
                if !matches!(tokens.get(idx), Some(CMapToken::Word(end)) if end == b"endbfchar") {
                    return None;
                }
                idx += 1;
            }
            b"beginbfrange" => {
                let count = parse_cmap_count(
                    idx.checked_sub(1).and_then(|i| tokens.get(i)),
                    MAX_CMAP_ENTRIES,
                )?;
                idx += 1;
                for _ in 0..count {
                    let start = parse_cmap_u16_hex(tokens.get(idx))?;
                    let end = parse_cmap_u16_hex(tokens.get(idx + 1))?;
                    if start > end {
                        return None;
                    }
                    let range_len = usize::from(end - start) + 1;
                    idx += 2;
                    match tokens.get(idx) {
                        Some(CMapToken::Hex(dst_start)) => {
                            let base_units = decode_utf16be_units(dst_start)?;
                            // ISO 32000-1 §9.10.3: only the last byte increments in bfrange.
                            let last_byte = usize::from(*dst_start.last()?);
                            if last_byte + (range_len - 1) > 0xFF {
                                return None;
                            }
                            if mappings.len().saturating_add(range_len) > MAX_CMAP_ENTRIES {
                                return None;
                            }
                            for offset in 0..=usize::from(end - start) {
                                let cid = start + u16::try_from(offset).ok()?;
                                let mut units = base_units.clone();
                                if let Some(last) = units.last_mut() {
                                    *last = last.checked_add(u16::try_from(offset).ok()?)?;
                                }
                                mappings.insert(cid, units);
                            }
                            idx += 1;
                        }
                        Some(CMapToken::ArrayOpen) => {
                            idx += 1;
                            if mappings.len().saturating_add(range_len) > MAX_CMAP_ENTRIES {
                                return None;
                            }
                            for offset in 0..range_len {
                                let Some(CMapToken::Hex(dst_bytes)) = tokens.get(idx) else {
                                    return None;
                                };
                                let cid = start + u16::try_from(offset).ok()?;
                                mappings.insert(cid, decode_utf16be_units(dst_bytes)?);
                                idx += 1;
                            }
                            if !matches!(tokens.get(idx), Some(CMapToken::ArrayClose)) {
                                return None;
                            }
                            idx += 1;
                        }
                        _ => return None,
                    }
                }
                if !matches!(tokens.get(idx), Some(CMapToken::Word(end)) if end == b"endbfrange") {
                    return None;
                }
                idx += 1;
            }
            b"begincidchar" | b"begincidrange" | b"usecmap" => return None,
            _ => idx += 1,
        }
    }

    saw_codespace.then_some(mappings)
}

fn parse_w_array(doc: &PdfDoc, val: &PdfVal) -> Option<HashMap<u16, i64>> {
    let PdfVal::Array(items) = doc.resolve_val(val, "W").ok()? else {
        return None;
    };
    if items.len() > MAX_W_ENTRIES * 3 {
        return None;
    }
    let mut widths: HashMap<u16, i64> = HashMap::new();
    let mut processed_entries = 0_usize;
    let mut idx = 0_usize;
    while idx < items.len() {
        let first_val = doc.resolve_val(&items[idx], "W first").ok()?;
        let c_first = u16::try_from(pdf_val_to_exact_i64(first_val)?).ok()?;
        idx += 1;
        let next_val = doc.resolve_val(items.get(idx)?, "W entry").ok()?;
        match next_val {
            PdfVal::Array(arr) => {
                processed_entries = processed_entries.checked_add(arr.len())?;
                if processed_entries > MAX_W_ENTRIES {
                    return None;
                }
                for (offset, entry) in arr.iter().enumerate() {
                    let cid = c_first.checked_add(u16::try_from(offset).ok()?)?;
                    let resolved = doc.resolve_val(entry, "W width").ok()?;
                    let width = pdf_val_to_exact_i64(resolved)?;
                    if let Some(&existing) = widths.get(&cid)
                        && existing != width
                    {
                        return None;
                    }
                    widths.insert(cid, width);
                }
                idx += 1;
            }
            PdfVal::Int(_) | PdfVal::Real(_) => {
                let c_last = u16::try_from(pdf_val_to_exact_i64(next_val)?).ok()?;
                if c_first > c_last {
                    return None;
                }
                let range_len = usize::from(c_last - c_first) + 1;
                processed_entries = processed_entries.checked_add(range_len)?;
                if processed_entries > MAX_W_ENTRIES {
                    return None;
                }
                let width_val = doc.resolve_val(items.get(idx + 1)?, "W range width").ok()?;
                let width = pdf_val_to_exact_i64(width_val)?;
                for cid in c_first..=c_last {
                    if let Some(&existing) = widths.get(&cid)
                        && existing != width
                    {
                        return None;
                    }
                    widths.insert(cid, width);
                }
                idx += 2;
            }
            _ => return None,
        }
    }
    Some(widths)
}

fn parse_cid_to_gid_map(doc: &PdfDoc, val: &PdfVal) -> Option<CidToGidSource> {
    match doc.resolve_val(val, "CIDToGIDMap").ok()? {
        PdfVal::Name(name) if name.as_slice() == b"Identity" => Some(CidToGidSource::Identity),
        PdfVal::Stream(stream) => {
            let bytes = stream.flate_decode_bounded(MAX_CID_TO_GID_BYTES).ok()?;
            if !bytes.len().is_multiple_of(2) {
                return None;
            }
            Some(CidToGidSource::Table(bytes))
        }
        _ => None,
    }
}

fn descriptor_metrics_fingerprint(
    doc: &PdfDoc,
    descriptor: &PdfDict,
    cid_system_info: &PdfDict,
) -> Option<[u8; 32]> {
    let mut context = Sha256::new();
    consume_hash_field(&mut context, b"pdf-translator-subset-desc-metrics-v1");
    for key in DESCRIPTOR_METRICS_KEYS {
        consume_hash_field(&mut context, key);
        match descriptor.get(key) {
            Some(raw) => {
                let resolved = doc.resolve_val(raw, "FontDescriptor metric").ok()?;
                context.update([1]);
                consume_pdf_val(&mut context, resolved);
            }
            None => context.update([0]),
        }
    }
    consume_hash_field(&mut context, b"CIDSystemInfo");
    consume_pdf_dict(&mut context, cid_system_info);
    Some(context.finalize().into())
}

fn parse_subset_font(doc: &PdfDoc, type0_id: u32) -> Option<ParsedSubsetFont> {
    let PdfVal::Dict(type0_dict) = doc.resolve_object(type0_id, "Type0").ok()? else {
        return None;
    };
    if let Some(obj_type) = type0_dict.get(b"Type")
        && obj_type.as_name() != Some(b"Font")
    {
        return None;
    }
    if type0_dict.get(b"Subtype")?.as_name()? != b"Type0" {
        return None;
    }
    let encoding = doc
        .resolve_val(type0_dict.get(b"Encoding")?, "Encoding")
        .ok()?;
    if encoding.as_name()? != b"Identity-H" {
        return None;
    }
    let type0_base = doc
        .resolve_val(type0_dict.get(b"BaseFont")?, "BaseFont")
        .ok()?
        .as_name()?;
    let base_ps_name = split_subset_font_name(type0_base)?.to_string();

    let PdfVal::Array(descendants) = doc
        .resolve_val(type0_dict.get(b"DescendantFonts")?, "DescendantFonts")
        .ok()?
    else {
        return None;
    };
    if descendants.len() != 1 {
        return None;
    }
    let PdfVal::Dict(cid_dict) = doc.resolve_val(&descendants[0], "CIDFont").ok()? else {
        return None;
    };
    if let Some(obj_type) = cid_dict.get(b"Type")
        && obj_type.as_name() != Some(b"Font")
    {
        return None;
    }
    if cid_dict.get(b"Subtype")?.as_name()? != b"CIDFontType2" {
        return None;
    }
    if cid_dict.contains_key(b"DW2") || cid_dict.contains_key(b"W2") {
        return None;
    }
    let cid_base = doc
        .resolve_val(cid_dict.get(b"BaseFont")?, "CID BaseFont")
        .ok()?
        .as_name()?;
    if split_subset_font_name(cid_base)? != base_ps_name {
        return None;
    }
    let PdfVal::Dict(cid_system_info) = doc
        .resolve_val(cid_dict.get(b"CIDSystemInfo")?, "CIDSystemInfo")
        .ok()?
    else {
        return None;
    };
    let default_width = match cid_dict.get(b"DW") {
        Some(val) => pdf_val_to_exact_i64(doc.resolve_val(val, "DW").ok()?)?,
        None => 1000,
    };
    let explicit_widths = match cid_dict.get(b"W") {
        Some(val) => Some(parse_w_array(doc, val)?),
        None => None,
    };
    let cid_to_gid = parse_cid_to_gid_map(doc, cid_dict.get(b"CIDToGIDMap")?)?;

    let PdfVal::Dict(descriptor) = doc
        .resolve_val(cid_dict.get(b"FontDescriptor")?, "FontDescriptor")
        .ok()?
    else {
        return None;
    };
    if let Some(obj_type) = descriptor.get(b"Type")
        && obj_type.as_name() != Some(b"FontDescriptor")
    {
        return None;
    }
    if descriptor.contains_key(b"FontFile") || descriptor.contains_key(b"FontFile3") {
        return None;
    }
    let PdfVal::Stream(font_file_stream) = doc
        .resolve_val(descriptor.get(b"FontFile2")?, "FontFile2")
        .ok()?
    else {
        return None;
    };
    let sfnt_bytes = font_file_stream
        .flate_decode_bounded(MAX_MERGE_FONT_BYTES)
        .ok()?;
    let fingerprint = subset_merge_fingerprint(&sfnt_bytes).ok()??;
    let face = FontRef::new(&sfnt_bytes).ok()?;
    let num_glyphs = face.maxp().ok()?.num_glyphs();
    if num_glyphs == 0 {
        return None;
    }
    let descriptor_metrics_hash = descriptor_metrics_fingerprint(doc, descriptor, cid_system_info)?;

    let to_unicode = match type0_dict.get(b"ToUnicode") {
        Some(val) => {
            let PdfVal::Stream(stream) = doc.resolve_val(val, "ToUnicode").ok()? else {
                return None;
            };
            let decoded = stream.flate_decode_bounded(MAX_TO_UNICODE_BYTES).ok()?;
            parse_to_unicode_cmap(&decoded)?
        }
        None => HashMap::new(),
    };

    Some(ParsedSubsetFont {
        base_ps_name,
        fingerprint,
        descriptor_metrics_hash,
        descriptor: descriptor.clone(),
        cid_system_info: cid_system_info.clone(),
        default_width,
        sfnt_bytes,
        num_glyphs,
        cid_to_gid,
        widths: CidWidthTable {
            default_width,
            explicit: explicit_widths,
        },
        to_unicode,
    })
}

fn skip_pdf_ws_and_comments(bytes: &[u8], pos: &mut usize) {
    while *pos < bytes.len() {
        let byte = bytes[*pos];
        if is_pdf_whitespace(byte) {
            *pos += 1;
        } else if byte == b'%' {
            *pos += 1;
            while *pos < bytes.len() && bytes[*pos] != b'\n' && bytes[*pos] != b'\r' {
                *pos += 1;
            }
        } else {
            break;
        }
    }
}

fn skip_pdf_lit_string(bytes: &[u8], pos: &mut usize) -> Option<()> {
    if bytes.get(*pos) != Some(&b'(') {
        return None;
    }
    *pos += 1;
    let mut depth = 1_usize;
    while *pos < bytes.len() && depth > 0 {
        match bytes[*pos] {
            b'\\' => {
                *pos += 1;
                if *pos >= bytes.len() {
                    return None;
                }
                *pos += 1;
            }
            b'(' => {
                depth = depth.checked_add(1)?;
                *pos += 1;
            }
            b')' => {
                depth -= 1;
                *pos += 1;
            }
            _ => *pos += 1,
        }
    }
    (depth == 0).then_some(())
}

fn scan_pdf_hex_span(bytes: &[u8], pos: &mut usize) -> Option<(usize, usize)> {
    if bytes.get(*pos) != Some(&b'<') {
        return None;
    }
    *pos += 1;
    let inner_start = *pos;
    while *pos < bytes.len() {
        let byte = bytes[*pos];
        if byte == b'>' {
            let inner_end = *pos;
            *pos += 1;
            return Some((inner_start, inner_end));
        }
        if !is_pdf_whitespace(byte) && hex_nibble(byte).is_none() {
            return None;
        }
        *pos += 1;
    }
    None
}

fn read_pdf_name(bytes: &[u8], pos: &mut usize) -> Option<Vec<u8>> {
    if bytes.get(*pos) != Some(&b'/') {
        return None;
    }
    *pos += 1;
    let mut out = Vec::new();
    while *pos < bytes.len() && !is_pdf_whitespace(bytes[*pos]) && !is_pdf_delimiter(bytes[*pos]) {
        if out.len() >= MAX_PDF_NAME_BYTES {
            return None;
        }
        if bytes[*pos] == b'#' {
            let hi = hex_nibble(*bytes.get(*pos + 1)?)?;
            let lo = hex_nibble(*bytes.get(*pos + 2)?)?;
            out.push((hi << 4) | lo);
            *pos += 3;
        } else {
            out.push(bytes[*pos]);
            *pos += 1;
        }
    }
    Some(out)
}

fn skip_inline_image(bytes: &[u8], pos: &mut usize) -> Option<()> {
    let mut nesting = 0_usize;
    loop {
        skip_pdf_ws_and_comments(bytes, pos);
        if *pos >= bytes.len() {
            return None;
        }
        match bytes[*pos] {
            b'(' => skip_pdf_lit_string(bytes, pos)?,
            b'<' => {
                if bytes.get(*pos + 1) == Some(&b'<') {
                    if nesting >= MAX_PDF_OBJECT_DEPTH {
                        return None;
                    }
                    nesting += 1;
                    *pos += 2;
                } else {
                    let _ = scan_pdf_hex_span(bytes, pos)?;
                }
            }
            b'>' => {
                if bytes.get(*pos + 1) != Some(&b'>') || nesting == 0 {
                    return None;
                }
                nesting -= 1;
                *pos += 2;
            }
            b'[' => {
                if nesting >= MAX_PDF_OBJECT_DEPTH {
                    return None;
                }
                nesting += 1;
                *pos += 1;
            }
            b']' => {
                if nesting == 0 {
                    return None;
                }
                nesting -= 1;
                *pos += 1;
            }
            b'/' => {
                let _ = read_pdf_name(bytes, pos)?;
            }
            b')' | b'{' | b'}' => return None,
            _ => {
                let start = *pos;
                while *pos < bytes.len()
                    && !is_pdf_whitespace(bytes[*pos])
                    && !is_pdf_delimiter(bytes[*pos])
                {
                    *pos += 1;
                }
                if nesting == 0 && &bytes[start..*pos] == b"ID" {
                    break;
                }
            }
        }
    }

    if bytes.get(*pos) == Some(&b'\r') && bytes.get(*pos + 1) == Some(&b'\n') {
        *pos += 2;
    } else if bytes.get(*pos).is_some_and(|&byte| is_pdf_whitespace(byte)) {
        *pos += 1;
    } else {
        return None;
    }

    let mut idx = *pos;
    while idx + 2 < bytes.len() {
        if is_pdf_whitespace(bytes[idx])
            && bytes[idx + 1] == b'E'
            && bytes[idx + 2] == b'I'
            && bytes
                .get(idx + 3)
                .is_none_or(|&next| is_pdf_whitespace(next) || is_pdf_delimiter(next))
        {
            *pos = idx + 3;
            return Some(());
        }
        idx += 1;
    }
    None
}

fn stream_mentions_name_or_is_unreadable(bytes: &[u8], target_name: &[u8]) -> bool {
    let mut pos = 0_usize;
    while pos < bytes.len() {
        skip_pdf_ws_and_comments(bytes, &mut pos);
        if pos >= bytes.len() {
            break;
        }
        match bytes[pos] {
            b'(' => {
                if skip_pdf_lit_string(bytes, &mut pos).is_none() {
                    return true;
                }
            }
            b'<' => {
                if bytes.get(pos + 1) == Some(&b'<') {
                    pos += 2;
                } else if scan_pdf_hex_span(bytes, &mut pos).is_none() {
                    return true;
                }
            }
            b'>' => {
                if bytes.get(pos + 1) != Some(&b'>') {
                    return true;
                }
                pos += 2;
            }
            b'[' | b']' => pos += 1,
            b'/' => {
                let Some(name) = read_pdf_name(bytes, &mut pos) else {
                    return true;
                };
                if name.as_slice() == target_name {
                    return true;
                }
            }
            b')' | b'{' | b'}' => return true,
            _ => {
                let start = pos;
                while pos < bytes.len()
                    && !is_pdf_whitespace(bytes[pos])
                    && !is_pdf_delimiter(bytes[pos])
                {
                    pos += 1;
                }
                if &bytes[start..pos] == b"BI" && skip_inline_image(bytes, &mut pos).is_none() {
                    return true;
                }
            }
        }
    }
    false
}

fn enqueue_aux_resources(
    doc: &PdfDoc,
    resources: &PdfDict,
    worklist: &mut Vec<PdfVal>,
) -> Option<()> {
    if let Some(ext_val) = resources.get(b"ExtGState") {
        let PdfVal::Dict(ext_dict) = doc.resolve_val(ext_val, "ExtGState").ok()? else {
            return None;
        };
        for (_, state_val) in ext_dict {
            let PdfVal::Dict(state) = doc.resolve_val(state_val, "ExtGState entry").ok()? else {
                return None;
            };
            // ISO 32000-1 Table 58 allows /ExtGState /Font to change active font via `gs`.
            if state.contains_key(b"Font") {
                return None;
            }
            if let Some(smask_val) = state.get(b"SMask")
                && let Ok(PdfVal::Dict(smask)) = doc.resolve_val(smask_val, "SMask")
                && let Some(group) = smask.get(b"G")
            {
                worklist.push(group.clone());
            }
        }
    }
    if let Some(xobj_val) = resources.get(b"XObject") {
        let PdfVal::Dict(xobj_dict) = doc.resolve_val(xobj_val, "XObject").ok()? else {
            return None;
        };
        for (_, entry) in xobj_dict {
            worklist.push(entry.clone());
        }
    }
    if let Some(pat_val) = resources.get(b"Pattern") {
        let PdfVal::Dict(pat_dict) = doc.resolve_val(pat_val, "Pattern").ok()? else {
            return None;
        };
        for (_, entry) in pat_dict {
            worklist.push(entry.clone());
        }
    }
    Some(())
}

fn page_aux_resources_safe_for_font(
    doc: &PdfDoc,
    page_resources: &PdfDict,
    resource_name: &[u8],
    type0_id: u32,
) -> bool {
    let mut worklist: Vec<PdfVal> = Vec::new();
    if enqueue_aux_resources(doc, page_resources, &mut worklist).is_none() {
        return false;
    }
    let mut visited_ids: HashSet<u32> = HashSet::new();
    let mut visited_count = 0_usize;

    while let Some(item) = worklist.pop() {
        let stream = match &item {
            PdfVal::Ref(id) => {
                let Ok(resolved_id) = doc.resolve_indirect_id(*id, "XObject") else {
                    return false;
                };
                if !visited_ids.insert(resolved_id) {
                    continue;
                }
                let Some(obj) = doc.get(resolved_id) else {
                    return false;
                };
                match obj {
                    PdfVal::Stream(stream) => stream,
                    PdfVal::Dict(_) => continue,
                    _ => return false,
                }
            }
            PdfVal::Stream(stream) => stream,
            PdfVal::Dict(_) | PdfVal::Null => continue,
            _ => return false,
        };

        visited_count += 1;
        if visited_count > MAX_XOBJECT_SCAN_OBJECTS {
            return false;
        }

        let is_form = stream.dict.get(b"Subtype").and_then(PdfVal::as_name) == Some(b"Form");
        let is_tiling_pattern = stream.dict.get(b"PatternType").and_then(PdfVal::as_int) == Some(1);
        if !is_form && !is_tiling_pattern {
            continue;
        }

        let mut shadowed = false;
        if let Some(res_val) = stream.dict.get(b"Resources") {
            let Ok(PdfVal::Dict(res_dict)) = doc.resolve_val(res_val, "Form Resources") else {
                return false;
            };
            if enqueue_aux_resources(doc, res_dict, &mut worklist).is_none() {
                return false;
            }
            if let Some(fonts_val) = res_dict.get(b"Font") {
                let Ok(PdfVal::Dict(fonts_dict)) = doc.resolve_val(fonts_val, "Form Font") else {
                    return false;
                };
                if let Some(entry) = fonts_dict.get(resource_name) {
                    if let Some(ref_id) = entry.as_ref_id() {
                        let Ok(resolved) = doc.resolve_indirect_id(ref_id, "Form Font entry")
                        else {
                            return false;
                        };
                        if resolved == type0_id {
                            return false;
                        }
                    }
                    shadowed = true;
                }
            }
        }

        if !shadowed {
            let Ok(decoded) = stream.flate_decode_bounded(MAX_CONTENT_STREAM_BYTES) else {
                return false;
            };
            if stream_mentions_name_or_is_unreadable(&decoded, resource_name) {
                return false;
            }
        }
    }

    true
}

fn collect_page_content_stream_ids(doc: &PdfDoc, page_id: u32) -> Option<Vec<u32>> {
    let PdfVal::Dict(page_dict) = doc.resolve_object(page_id, "Page").ok()? else {
        return None;
    };
    let Some(contents) = page_dict.get(b"Contents") else {
        return Some(Vec::new());
    };

    let mut result = Vec::new();
    let mut stack: Vec<(&PdfVal, usize)> = vec![(contents, 0)];
    let mut visited_arrays: HashSet<u32> = HashSet::new();

    while let Some((item, depth)) = stack.pop() {
        if depth > MAX_PDF_OBJECT_DEPTH {
            return None;
        }
        match item {
            PdfVal::Null => {}
            PdfVal::Array(entries) => {
                for entry in entries.iter().rev() {
                    stack.push((entry, depth + 1));
                }
            }
            PdfVal::Ref(id) => {
                let resolved_id = doc.resolve_indirect_id(*id, "Contents").ok()?;
                match doc.get(resolved_id)? {
                    PdfVal::Stream(_) => result.push(resolved_id),
                    PdfVal::Array(entries) => {
                        if !visited_arrays.insert(resolved_id) {
                            return None;
                        }
                        for entry in entries.iter().rev() {
                            stack.push((entry, depth + 1));
                        }
                    }
                    PdfVal::Null => {}
                    _ => return None,
                }
            }
            _ => return None,
        }
    }

    Some(result)
}

fn decode_page_contents(doc: &PdfDoc, page_id: u32) -> Option<PageContentsCache> {
    let stream_ids = collect_page_content_stream_ids(doc, page_id)?;
    let mut streams = Vec::with_capacity(stream_ids.len());
    for stream_id in stream_ids {
        let PdfVal::Stream(stream) = doc.get(stream_id)? else {
            return None;
        };
        let plain_bytes = stream.flate_decode_bounded(MAX_CONTENT_STREAM_BYTES).ok()?;
        streams.push(DecodedContentStream {
            stream_id,
            plain_bytes,
        });
    }
    Some(PageContentsCache { streams })
}

enum TjItem {
    Number,
    HexStr {
        inner_start: usize,
        inner_end: usize,
    },
    Other,
}

enum ContentOperand {
    Name(Vec<u8>),
    Number,
    HexStr {
        inner_start: usize,
        inner_end: usize,
    },
    Array(Vec<TjItem>),
    Other,
}

enum ContainerFrame {
    TopArray(Vec<TjItem>),
    NestedArray,
    Dict,
}

fn push_container_value(
    operands: &mut Vec<ContentOperand>,
    nesting: &mut [ContainerFrame],
    operand: ContentOperand,
) -> Option<()> {
    match nesting.last_mut() {
        None => {
            if operands.len() >= MAX_CONTENT_OPERANDS {
                return None;
            }
            operands.push(operand);
        }
        Some(ContainerFrame::TopArray(items)) => {
            if items.len() >= MAX_TJ_ARRAY_ELEMENTS {
                return None;
            }
            let item = match operand {
                ContentOperand::Number => TjItem::Number,
                ContentOperand::HexStr {
                    inner_start,
                    inner_end,
                } => TjItem::HexStr {
                    inner_start,
                    inner_end,
                },
                ContentOperand::Name(_) | ContentOperand::Array(_) | ContentOperand::Other => {
                    TjItem::Other
                }
            };
            items.push(item);
        }
        Some(ContainerFrame::NestedArray | ContainerFrame::Dict) => {}
    }
    Some(())
}

fn decode_and_validate_hex_cids(
    raw_inner: &[u8],
    font_info: &ParsedSubsetFont,
) -> Option<Vec<u16>> {
    let mut nibbles: [u8; 4] = [0; 4];
    let mut nibble_count = 0_usize;
    let mut cids = Vec::with_capacity(raw_inner.len() / 4);
    for &byte in raw_inner {
        if is_pdf_whitespace(byte) {
            continue;
        }
        nibbles[nibble_count] = hex_nibble(byte)?;
        nibble_count += 1;
        if nibble_count == 4 {
            let cid = (u16::from(nibbles[0]) << 12)
                | (u16::from(nibbles[1]) << 8)
                | (u16::from(nibbles[2]) << 4)
                | u16::from(nibbles[3]);
            let _ = font_info.resolve_cid(cid)?;
            cids.push(cid);
            nibble_count = 0;
        }
    }
    (nibble_count == 0).then_some(cids)
}

struct ContentScanState<'a> {
    target_resource_name: &'a [u8],
    font_info: &'a ParsedSubsetFont,
    font_stack: Vec<Option<Vec<u8>>>,
    active_font: Option<Vec<u8>>,
    used_cids: BTreeSet<u16>,
}

struct StreamScanContext<'a> {
    raw: &'a [u8],
    pos: usize,
    operands: Vec<ContentOperand>,
    patches: Vec<HexCidPatch>,
    saw_inline_image: bool,
    saw_target_font: bool,
}

impl ContentScanState<'_> {
    fn is_target_active(&self) -> bool {
        self.active_font.as_deref() == Some(self.target_resource_name)
    }

    fn record_hex_span(
        &mut self,
        raw: &[u8],
        inner_start: usize,
        inner_end: usize,
        patches: &mut Vec<HexCidPatch>,
    ) -> Option<()> {
        let cids = decode_and_validate_hex_cids(&raw[inner_start..inner_end], self.font_info)?;
        if !cids.is_empty() {
            self.used_cids.extend(cids.iter().copied());
            patches.push(HexCidPatch {
                inner_start,
                inner_end,
                old_cids: cids,
            });
        }
        Some(())
    }

    fn handle_operator(&mut self, operator: &[u8], ctx: &mut StreamScanContext<'_>) -> Option<()> {
        match operator {
            b"q" => {
                if !ctx.operands.is_empty() || self.font_stack.len() >= MAX_CONTENT_GSTATE_DEPTH {
                    return None;
                }
                self.font_stack.push(self.active_font.clone());
            }
            b"Q" => {
                if !ctx.operands.is_empty() {
                    return None;
                }
                if let Some(previous) = self.font_stack.pop() {
                    self.active_font = previous;
                } else if self.is_target_active() {
                    return None;
                }
            }
            b"Tf" => {
                if ctx.operands.len() != 2 || !matches!(ctx.operands[1], ContentOperand::Number) {
                    return None;
                }
                let ContentOperand::Name(font_name) =
                    std::mem::replace(&mut ctx.operands[0], ContentOperand::Other)
                else {
                    return None;
                };
                self.active_font = Some(font_name);
                if self.is_target_active() {
                    ctx.saw_target_font = true;
                }
            }
            b"Do" => {
                // ISO 32000-1 §8.10.1: Form XObjects inherit the caller's active font.
                if self.is_target_active() {
                    return None;
                }
            }
            b"BI" => {
                ctx.saw_inline_image = true;
                ctx.operands.clear();
                skip_inline_image(ctx.raw, &mut ctx.pos)?;
                return Some(());
            }
            b"Tj" | b"'" if self.is_target_active() => {
                if ctx.operands.len() != 1 {
                    return None;
                }
                let ContentOperand::HexStr {
                    inner_start,
                    inner_end,
                } = ctx.operands[0]
                else {
                    return None;
                };
                self.record_hex_span(ctx.raw, inner_start, inner_end, &mut ctx.patches)?;
            }
            b"\"" if self.is_target_active() => {
                if ctx.operands.len() != 3
                    || !matches!(ctx.operands[0], ContentOperand::Number)
                    || !matches!(ctx.operands[1], ContentOperand::Number)
                {
                    return None;
                }
                let ContentOperand::HexStr {
                    inner_start,
                    inner_end,
                } = ctx.operands[2]
                else {
                    return None;
                };
                self.record_hex_span(ctx.raw, inner_start, inner_end, &mut ctx.patches)?;
            }
            b"TJ" if self.is_target_active() => {
                if ctx.operands.len() != 1 {
                    return None;
                }
                let ContentOperand::Array(items) = &ctx.operands[0] else {
                    return None;
                };
                for item in items {
                    match *item {
                        TjItem::Number => {}
                        TjItem::HexStr {
                            inner_start,
                            inner_end,
                        } => {
                            self.record_hex_span(
                                ctx.raw,
                                inner_start,
                                inner_end,
                                &mut ctx.patches,
                            )?;
                        }
                        TjItem::Other => return None,
                    }
                }
            }
            _ => {}
        }
        ctx.operands.clear();
        Some(())
    }
}

fn scan_single_content_stream(
    raw: &[u8],
    state: &mut ContentScanState<'_>,
) -> Option<Vec<HexCidPatch>> {
    let mut ctx = StreamScanContext {
        raw,
        pos: 0,
        operands: Vec::new(),
        patches: Vec::new(),
        saw_inline_image: false,
        saw_target_font: false,
    };
    let mut nesting: Vec<ContainerFrame> = Vec::new();

    while ctx.pos < raw.len() {
        skip_pdf_ws_and_comments(raw, &mut ctx.pos);
        if ctx.pos >= raw.len() {
            break;
        }
        match raw[ctx.pos] {
            b'(' => {
                skip_pdf_lit_string(raw, &mut ctx.pos)?;
                push_container_value(&mut ctx.operands, &mut nesting, ContentOperand::Other)?;
            }
            b'<' => {
                if raw.get(ctx.pos + 1) == Some(&b'<') {
                    if nesting.len() >= MAX_PDF_OBJECT_DEPTH {
                        return None;
                    }
                    nesting.push(ContainerFrame::Dict);
                    ctx.pos += 2;
                } else {
                    let (inner_start, inner_end) = scan_pdf_hex_span(raw, &mut ctx.pos)?;
                    push_container_value(
                        &mut ctx.operands,
                        &mut nesting,
                        ContentOperand::HexStr {
                            inner_start,
                            inner_end,
                        },
                    )?;
                }
            }
            b'>' => {
                if raw.get(ctx.pos + 1) != Some(&b'>')
                    || !matches!(nesting.pop(), Some(ContainerFrame::Dict))
                {
                    return None;
                }
                ctx.pos += 2;
                push_container_value(&mut ctx.operands, &mut nesting, ContentOperand::Other)?;
            }
            b'[' => {
                if nesting.len() >= MAX_PDF_OBJECT_DEPTH {
                    return None;
                }
                if nesting.is_empty() {
                    nesting.push(ContainerFrame::TopArray(Vec::new()));
                } else {
                    nesting.push(ContainerFrame::NestedArray);
                }
                ctx.pos += 1;
            }
            b']' => {
                ctx.pos += 1;
                match nesting.pop() {
                    Some(ContainerFrame::TopArray(items)) => {
                        push_container_value(
                            &mut ctx.operands,
                            &mut nesting,
                            ContentOperand::Array(items),
                        )?;
                    }
                    Some(ContainerFrame::NestedArray) => {
                        push_container_value(
                            &mut ctx.operands,
                            &mut nesting,
                            ContentOperand::Other,
                        )?;
                    }
                    _ => return None,
                }
            }
            b'/' => {
                let decoded = read_pdf_name(raw, &mut ctx.pos)?;
                push_container_value(
                    &mut ctx.operands,
                    &mut nesting,
                    ContentOperand::Name(decoded),
                )?;
            }
            b')' | b'{' | b'}' => return None,
            _ => {
                let start = ctx.pos;
                while ctx.pos < raw.len()
                    && !is_pdf_whitespace(raw[ctx.pos])
                    && !is_pdf_delimiter(raw[ctx.pos])
                {
                    ctx.pos += 1;
                }
                let token = &raw[start..ctx.pos];
                if !nesting.is_empty() {
                    let value = if matches!(token, b"true" | b"false" | b"null") {
                        ContentOperand::Other
                    } else if is_pdf_number(token) {
                        ContentOperand::Number
                    } else {
                        return None;
                    };
                    push_container_value(&mut ctx.operands, &mut nesting, value)?;
                } else if matches!(token, b"true" | b"false" | b"null") {
                    push_container_value(&mut ctx.operands, &mut nesting, ContentOperand::Other)?;
                } else if is_pdf_number(token) {
                    push_container_value(&mut ctx.operands, &mut nesting, ContentOperand::Number)?;
                } else {
                    state.handle_operator(token, &mut ctx)?;
                }
            }
        }
    }

    if !nesting.is_empty()
        || !ctx.operands.is_empty()
        || (ctx.saw_inline_image && ctx.saw_target_font)
    {
        return None;
    }
    Some(ctx.patches)
}

fn scan_page_contents_for_font(
    page_id: u32,
    cache: &PageContentsCache,
    resource_name: &[u8],
    font_info: &ParsedSubsetFont,
) -> Option<ValidatedPageUsage> {
    let mut state = ContentScanState {
        target_resource_name: resource_name,
        font_info,
        font_stack: Vec::new(),
        active_font: None,
        used_cids: BTreeSet::new(),
    };
    let mut per_stream_patches = Vec::with_capacity(cache.streams.len());
    for stream in &cache.streams {
        let patches = scan_single_content_stream(&stream.plain_bytes, &mut state)?;
        per_stream_patches.push(patches);
    }
    Some(ValidatedPageUsage {
        page_id,
        resource_name: resource_name.to_vec(),
        used_cids: state.used_cids,
        per_stream_patches,
    })
}

fn emit_merged_type0_font(
    doc: &mut PdfDoc,
    template: &ParsedSubsetFont,
    merged: &MergedTruetypeSubset,
    ordered_keys: &[UnifiedCidKey],
) -> Result<u32> {
    let merged_font_name = merged.tag().prefixed_font_name(&template.base_ps_name);

    let mut font_file_dict = PdfDict::new();
    font_file_dict.set(
        b"Length1",
        PdfVal::Int(i64::try_from(merged.bytes().len()).unwrap_or(i64::MAX)),
    );
    let font_file_id = doc.add_object(PdfVal::Stream(PdfStream::compressed(
        font_file_dict,
        merged.bytes(),
    )))?;

    let mut descriptor = template.descriptor.clone();
    descriptor.set(b"Type", PdfVal::name(b"FontDescriptor"));
    descriptor.set(b"FontName", PdfVal::name(merged_font_name.as_bytes()));
    descriptor.set(b"FontFile2", PdfVal::Ref(font_file_id));
    descriptor.remove(b"CIDSet");
    descriptor.remove(b"CharSet");
    let descriptor_id = doc.add_object(PdfVal::Dict(descriptor))?;

    let mut cid_to_gid_map = vec![0_u8; (ordered_keys.len() + 1) * 2];
    let mut widths = Vec::with_capacity(ordered_keys.len());
    let mut unicode_entries: Vec<(u16, &[u16])> = Vec::new();
    for (idx, key) in ordered_keys.iter().enumerate() {
        let doc_cid = u16::try_from(idx + 1).map_err(|_| {
            Error::PdfOverlay("merged TrueType font exceeded 16-bit CID range".to_string())
        })?;
        let offset = usize::from(doc_cid) * 2;
        cid_to_gid_map[offset..offset + 2].copy_from_slice(&key.merged_gid.to_be_bytes());
        widths.push(PdfVal::Int(key.width_1000));
        if let Some(units) = key.to_unicode_utf16.as_deref() {
            unicode_entries.push((doc_cid, units));
        }
    }
    let cid_to_gid_id = doc.add_object(PdfVal::Stream(PdfStream::compressed(
        PdfDict::new(),
        &cid_to_gid_map,
    )))?;

    let cid_font_dict = PdfDict::from_iter([
        (b"Type".as_slice(), PdfVal::name(b"Font")),
        (b"Subtype".as_slice(), PdfVal::name(b"CIDFontType2")),
        (
            b"BaseFont".as_slice(),
            PdfVal::name(merged_font_name.as_bytes()),
        ),
        (
            b"CIDSystemInfo".as_slice(),
            PdfVal::Dict(template.cid_system_info.clone()),
        ),
        (b"FontDescriptor".as_slice(), PdfVal::Ref(descriptor_id)),
        (b"DW".as_slice(), PdfVal::Int(template.default_width)),
        (
            b"W".as_slice(),
            PdfVal::Array(vec![PdfVal::Int(1), PdfVal::Array(widths)]),
        ),
        (b"CIDToGIDMap".as_slice(), PdfVal::Ref(cid_to_gid_id)),
    ]);
    let cid_font_id = doc.add_object(PdfVal::Dict(cid_font_dict))?;

    let mut cmap = String::from(
        "/CIDInit /ProcSet findresource begin\n12 dict begin\nbegincmap\n\
         /CIDSystemInfo << /Registry (Adobe) /Ordering (UCS) /Supplement 0 >> def\n\
         /CMapName /Adobe-Identity-UCS def\n/CMapType 2 def\n\
         1 begincodespacerange\n<0000> <FFFF>\nendcodespacerange\n",
    );
    for chunk in unicode_entries.chunks(100) {
        let _ = writeln!(cmap, "{} beginbfchar", chunk.len());
        for &(cid, units) in chunk {
            let _ = write!(cmap, "<{cid:04X}> <");
            for &unit in units {
                let _ = write!(cmap, "{unit:04X}");
            }
            cmap.push_str(">\n");
        }
        cmap.push_str("endbfchar\n");
    }
    cmap.push_str("endcmap\nCMapName currentdict /CMap defineresource pop\nend\nend");
    let to_unicode_id = doc.add_object(PdfVal::Stream(PdfStream::compressed(
        PdfDict::new(),
        cmap.as_bytes(),
    )))?;

    doc.add_object(PdfVal::Dict(PdfDict::from_iter([
        (b"Type".as_slice(), PdfVal::name(b"Font")),
        (b"Subtype".as_slice(), PdfVal::name(b"Type0")),
        (
            b"BaseFont".as_slice(),
            PdfVal::name(merged_font_name.as_bytes()),
        ),
        (b"Encoding".as_slice(), PdfVal::name(b"Identity-H")),
        (
            b"DescendantFonts".as_slice(),
            PdfVal::Array(vec![PdfVal::Ref(cid_font_id)]),
        ),
        (b"ToUnicode".as_slice(), PdfVal::Ref(to_unicode_id)),
    ])))
}

enum ChunkMergeOutcome {
    Merged(usize),
    NeedsSplit,
    Skipped,
}

fn try_merge_instance_chunk(
    doc: &mut PdfDoc,
    base_ps_name: &str,
    chunk: &[FontInstanceGroup<'_>],
    page_contents_cache: &HashMap<u32, PageContentsCache>,
    page_plans: &mut BTreeMap<u32, PageRewritePlan>,
) -> Result<ChunkMergeOutcome> {
    if chunk.len() < 2 {
        return Ok(ChunkMergeOutcome::Skipped);
    }

    let sfnt_slices: Vec<&[u8]> = chunk
        .iter()
        .map(|group| group.font.sfnt_bytes.as_slice())
        .collect();
    let Ok(merged) = merge_truetype_subsets(&sfnt_slices, base_ps_name) else {
        return Ok(if chunk.len() > 2 {
            ChunkMergeOutcome::NeedsSplit
        } else {
            ChunkMergeOutcome::Skipped
        });
    };

    let mut unified_keys: BTreeSet<UnifiedCidKey> = BTreeSet::new();
    for (inst_idx, group) in chunk.iter().enumerate() {
        for usage in &group.usages {
            for &src_cid in &usage.used_cids {
                let Some((sub_gid, width_1000)) = group.font.resolve_cid(src_cid) else {
                    return Ok(ChunkMergeOutcome::Skipped);
                };
                let Some(merged_gid) = merged.remap_gid(inst_idx, sub_gid) else {
                    return Ok(ChunkMergeOutcome::Skipped);
                };
                let key = UnifiedCidKey {
                    merged_gid,
                    width_1000,
                    to_unicode_utf16: group.font.to_unicode.get(&src_cid).cloned(),
                };
                unified_keys.insert(key);
                if unified_keys.len() > usize::from(u16::MAX) {
                    return Ok(if chunk.len() > 2 {
                        ChunkMergeOutcome::NeedsSplit
                    } else {
                        ChunkMergeOutcome::Skipped
                    });
                }
            }
        }
    }

    if unified_keys.is_empty() {
        return Ok(ChunkMergeOutcome::Skipped);
    }

    let ordered_keys: Vec<UnifiedCidKey> = unified_keys.into_iter().collect();
    let mut key_to_doc_cid: HashMap<&UnifiedCidKey, u16> =
        HashMap::with_capacity(ordered_keys.len());
    for (idx, key) in ordered_keys.iter().enumerate() {
        let doc_cid = u16::try_from(idx + 1).map_err(|_| {
            Error::PdfOverlay("merged TrueType font exceeded 16-bit CID range".to_string())
        })?;
        key_to_doc_cid.insert(key, doc_cid);
    }

    let new_type0_id = emit_merged_type0_font(doc, chunk[0].font, &merged, &ordered_keys)?;

    for (inst_idx, group) in chunk.iter().enumerate() {
        for usage in &group.usages {
            let mut cid_remap: HashMap<u16, u16> = HashMap::with_capacity(usage.used_cids.len());
            for &src_cid in &usage.used_cids {
                let Some((sub_gid, width_1000)) = group.font.resolve_cid(src_cid) else {
                    return Err(Error::PdfOverlay(
                        "validated CID missing during subset merge".to_string(),
                    ));
                };
                let Some(merged_gid) = merged.remap_gid(inst_idx, sub_gid) else {
                    return Err(Error::PdfOverlay(
                        "merged subset missing remapped gid".to_string(),
                    ));
                };
                let key = UnifiedCidKey {
                    merged_gid,
                    width_1000,
                    to_unicode_utf16: group.font.to_unicode.get(&src_cid).cloned(),
                };
                let doc_cid = *key_to_doc_cid.get(&key).ok_or_else(|| {
                    Error::PdfOverlay("unified CID table missing validated key".to_string())
                })?;
                cid_remap.insert(src_cid, doc_cid);
            }

            let stream_count = page_contents_cache
                .get(&usage.page_id)
                .map_or(0, |cache| cache.streams.len());
            let plan = page_plans
                .entry(usage.page_id)
                .or_insert_with(|| PageRewritePlan {
                    font_updates: BTreeMap::new(),
                    stream_patches: (0..stream_count).map(|_| Vec::new()).collect(),
                });
            plan.font_updates
                .insert(usage.resource_name.clone(), new_type0_id);
            for (stream_idx, patches) in usage.per_stream_patches.iter().enumerate() {
                if let Some(target_stream_patches) = plan.stream_patches.get_mut(stream_idx) {
                    for patch in patches {
                        let mut new_cids = Vec::with_capacity(patch.old_cids.len());
                        for &old_cid in &patch.old_cids {
                            let new_cid = *cid_remap.get(&old_cid).ok_or_else(|| {
                                Error::PdfOverlay(
                                    "missing remapped CID for content patch".to_string(),
                                )
                            })?;
                            new_cids.push(new_cid);
                        }
                        target_stream_patches.push(ResolvedHexPatch {
                            inner_start: patch.inner_start,
                            inner_end: patch.inner_end,
                            new_cids,
                        });
                    }
                }
            }
        }
    }

    Ok(ChunkMergeOutcome::Merged(chunk.len()))
}

fn rewrite_stream_hex_cids(plain: &[u8], patches: &mut [ResolvedHexPatch]) -> Result<Vec<u8>> {
    patches.sort_unstable_by_key(|patch| patch.inner_start);
    let mut out = Vec::with_capacity(plain.len());
    let mut cursor = 0_usize;
    for patch in patches {
        if patch.inner_start < cursor || patch.inner_end > plain.len() {
            return Err(Error::PdfOverlay(
                "overlapping or out-of-bounds hex CID patch while merging subsets".to_string(),
            ));
        }
        out.extend_from_slice(&plain[cursor..patch.inner_start]);
        for &cid in &patch.new_cids {
            write_u16_hex_upper(&mut out, cid);
        }
        cursor = patch.inner_end;
    }
    out.extend_from_slice(&plain[cursor..]);
    Ok(out)
}

fn apply_page_rewrite_plans(
    doc: &mut PdfDoc,
    page_plans: BTreeMap<u32, PageRewritePlan>,
    page_contents_cache: &HashMap<u32, PageContentsCache>,
) -> Result<usize> {
    let mut rewritten_streams = 0_usize;
    for (page_id, mut plan) in page_plans {
        let cache = page_contents_cache.get(&page_id).ok_or_else(|| {
            Error::PdfOverlay("missing cached page contents during subset merge".to_string())
        })?;
        let mut new_stream_ids = Vec::with_capacity(cache.streams.len());
        let mut contents_changed = false;

        for (stream_idx, stream) in cache.streams.iter().enumerate() {
            let patches = plan
                .stream_patches
                .get_mut(stream_idx)
                .map_or(&mut [][..], Vec::as_mut_slice);
            if patches.is_empty() {
                new_stream_ids.push(stream.stream_id);
                continue;
            }
            let rewritten = rewrite_stream_hex_cids(&stream.plain_bytes, patches)?;
            if rewritten == stream.plain_bytes {
                new_stream_ids.push(stream.stream_id);
                continue;
            }
            let mut clean_dict = doc
                .get(stream.stream_id)
                .and_then(PdfVal::as_stream)
                .map(|orig| orig.dict.clone())
                .unwrap_or_default();
            clean_dict.remove(b"Filter");
            clean_dict.remove(b"DecodeParms");
            clean_dict.remove(b"Length");
            let new_stream_id = doc.add_object(PdfVal::Stream(PdfStream::compressed(
                clean_dict, &rewritten,
            )))?;
            new_stream_ids.push(new_stream_id);
            contents_changed = true;
            rewritten_streams += 1;
        }

        let resolved_page_id = doc.resolve_indirect_id(page_id, "Page")?;
        let mut resources = match doc.get(resolved_page_id) {
            Some(PdfVal::Dict(page_dict)) => match page_dict.get(b"Resources") {
                Some(res_val) => match doc.resolve_val(res_val, "Page Resources")? {
                    PdfVal::Dict(dict) => dict.clone(),
                    _ => PdfDict::new(),
                },
                None => PdfDict::new(),
            },
            _ => {
                return Err(Error::PdfStructure(
                    "page object is not a dictionary".to_string(),
                ));
            }
        };
        let mut fonts = match resources.get(b"Font") {
            Some(fonts_val) => match doc.resolve_val(fonts_val, "Resources Font")? {
                PdfVal::Dict(dict) => dict.clone(),
                _ => PdfDict::new(),
            },
            None => PdfDict::new(),
        };
        for (resource_name, new_type0_id) in plan.font_updates {
            fonts.set(resource_name, PdfVal::Ref(new_type0_id));
        }
        resources.set(b"Font", PdfVal::Dict(fonts));

        let page_obj = doc.get_mut(resolved_page_id).ok_or_else(|| {
            Error::PdfStructure(format!("Failed to get page ({resolved_page_id}, 0)"))
        })?;
        let PdfVal::Dict(page_dict) = page_obj else {
            return Err(Error::PdfStructure(
                "page object is not a dictionary".to_string(),
            ));
        };
        page_dict.set(b"Resources", PdfVal::Dict(resources));
        if contents_changed {
            let new_contents = if new_stream_ids.len() == 1 {
                PdfVal::Ref(new_stream_ids[0])
            } else {
                PdfVal::Array(new_stream_ids.into_iter().map(PdfVal::Ref).collect())
            };
            page_dict.set(b"Contents", new_contents);
        }
    }
    Ok(rewritten_streams)
}

fn partition_instance_chunks<'a>(
    mut groups: Vec<FontInstanceGroup<'a>>,
) -> VecDeque<Vec<FontInstanceGroup<'a>>> {
    let mut worklist: VecDeque<Vec<FontInstanceGroup<'a>>> = VecDeque::new();
    while !groups.is_empty() {
        let take_len = if groups.len() == MAX_SUBSET_MERGE_INPUTS + 1 {
            MAX_SUBSET_MERGE_INPUTS - 1
        } else {
            groups.len().min(MAX_SUBSET_MERGE_INPUTS)
        };
        let tail = groups.split_off(take_len);
        if groups.len() >= 2 {
            worklist.push_back(groups);
        }
        groups = tail;
    }
    worklist
}

struct CandidatePageFont {
    page_id: u32,
    resource_name: Vec<u8>,
}

type BucketCandidates = BTreeMap<u32, Vec<CandidatePageFont>>;

fn merge_document_truetype_subsets(
    document: &mut PdfDoc,
    imported_page_ids: &[u32],
) -> Result<usize> {
    let span = info_span!(
        "merge_truetype_subsets",
        buckets = tracing::field::Empty,
        merged_fonts = tracing::field::Empty,
        merged_pages = tracing::field::Empty,
        rewritten_streams = tracing::field::Empty,
        duration_ms = tracing::field::Empty,
    );
    let _guard = span.enter();
    let started = Instant::now();

    let mut parsed_fonts: HashMap<u32, Option<ParsedSubsetFont>> = HashMap::new();
    let mut buckets: BTreeMap<MergeBucketKey, BucketCandidates> = BTreeMap::new();

    for &page_id in imported_page_ids {
        let Ok(PdfVal::Dict(page_dict)) = document.resolve_object(page_id, "Page") else {
            continue;
        };
        let Some(res_val) = page_dict.get(b"Resources") else {
            continue;
        };
        let Ok(PdfVal::Dict(resources)) = document.resolve_val(res_val, "Resources") else {
            continue;
        };
        let Some(fonts_val) = resources.get(b"Font") else {
            continue;
        };
        let Ok(PdfVal::Dict(fonts_dict)) = document.resolve_val(fonts_val, "Resources Font") else {
            continue;
        };
        for (resource_name, font_ref) in fonts_dict {
            if !is_translation_font_resource_name(resource_name) {
                continue;
            }
            let Some(raw_type0_id) = font_ref.as_ref_id() else {
                continue;
            };
            let Ok(type0_id) = document.resolve_indirect_id(raw_type0_id, "Type0") else {
                continue;
            };
            let parsed = parsed_fonts
                .entry(type0_id)
                .or_insert_with(|| parse_subset_font(document, type0_id));
            let Some(font_info) = parsed.as_ref() else {
                continue;
            };
            let key = MergeBucketKey {
                base_ps_name: font_info.base_ps_name.clone(),
                fingerprint: font_info.fingerprint,
                descriptor_metrics_hash: font_info.descriptor_metrics_hash,
            };
            buckets
                .entry(key)
                .or_default()
                .entry(type0_id)
                .or_default()
                .push(CandidatePageFont {
                    page_id,
                    resource_name: resource_name.clone(),
                });
        }
    }

    let mut page_contents_cache: HashMap<u32, PageContentsCache> = HashMap::new();
    let mut uncached_bad_pages: HashSet<u32> = HashSet::new();
    let mut page_plans: BTreeMap<u32, PageRewritePlan> = BTreeMap::new();
    let mut eligible_buckets = 0_usize;
    let mut merged_fonts = 0_usize;

    for (bucket_key, by_type0) in buckets {
        if by_type0.len() < 2 {
            continue;
        }
        eligible_buckets += 1;

        let mut validated_groups: Vec<FontInstanceGroup<'_>> = Vec::new();
        for (type0_id, usages) in by_type0 {
            let Some(Some(font_info)) = parsed_fonts.get(&type0_id) else {
                continue;
            };
            let mut valid_usages = Vec::new();
            for CandidatePageFont {
                page_id,
                resource_name,
            } in usages
            {
                if uncached_bad_pages.contains(&page_id) {
                    continue;
                }
                let Ok(PdfVal::Dict(page_dict)) = document.resolve_object(page_id, "Page") else {
                    continue;
                };
                let Some(res_val) = page_dict.get(b"Resources") else {
                    continue;
                };
                let Ok(PdfVal::Dict(page_resources)) = document.resolve_val(res_val, "Resources")
                else {
                    continue;
                };
                if !page_aux_resources_safe_for_font(
                    document,
                    page_resources,
                    &resource_name,
                    type0_id,
                ) {
                    continue;
                }
                if let std::collections::hash_map::Entry::Vacant(entry) =
                    page_contents_cache.entry(page_id)
                {
                    if let Some(decoded) = decode_page_contents(document, page_id) {
                        entry.insert(decoded);
                    } else {
                        uncached_bad_pages.insert(page_id);
                        continue;
                    }
                }
                let Some(cache) = page_contents_cache.get(&page_id) else {
                    continue;
                };
                if let Some(validated) =
                    scan_page_contents_for_font(page_id, cache, &resource_name, font_info)
                {
                    valid_usages.push(validated);
                }
            }
            if !valid_usages.is_empty() {
                validated_groups.push(FontInstanceGroup {
                    font: font_info,
                    usages: valid_usages,
                });
            }
        }

        if validated_groups.len() < 2 {
            continue;
        }

        let mut worklist = partition_instance_chunks(validated_groups);
        while let Some(mut chunk) = worklist.pop_front() {
            match try_merge_instance_chunk(
                document,
                &bucket_key.base_ps_name,
                &chunk,
                &page_contents_cache,
                &mut page_plans,
            )? {
                ChunkMergeOutcome::Merged(count) => merged_fonts += count,
                ChunkMergeOutcome::NeedsSplit if chunk.len() > 2 => {
                    let mid = chunk.len() / 2;
                    let right = chunk.split_off(mid);
                    if chunk.len() >= 2 {
                        worklist.push_back(chunk);
                    }
                    if right.len() >= 2 {
                        worklist.push_back(right);
                    }
                }
                ChunkMergeOutcome::NeedsSplit | ChunkMergeOutcome::Skipped => {}
            }
        }
    }

    let merged_pages = page_plans.len();
    let rewritten_streams = apply_page_rewrite_plans(document, page_plans, &page_contents_cache)?;

    span.record("buckets", eligible_buckets);
    span.record("merged_fonts", merged_fonts);
    span.record("merged_pages", merged_pages);
    span.record("rewritten_streams", rewritten_streams);
    span.record("duration_ms", started.elapsed().as_secs_f64() * 1_000.0);
    Ok(merged_fonts)
}

pub fn combine_pdfs(pages: &[Vec<u8>]) -> Result<Vec<u8>> {
    if pages.is_empty() {
        return Err(Error::PdfOverlay("No pages to combine".to_string()));
    }
    if pages.len() > MAX_PAGE_COUNT {
        return Err(Error::PdfOverlay(format!(
            "Cannot combine {} pages (maximum supported is {MAX_PAGE_COUNT})",
            pages.len()
        )));
    }

    if pages.len() == 1 {
        return Ok(pages[0].clone());
    }

    let span = info_span!(
        "combine_pdfs",
        pages = pages.len(),
        objects = tracing::field::Empty,
        out_bytes = tracing::field::Empty,
        duration_ms = tracing::field::Empty,
    );
    let _guard = span.enter();
    let started = Instant::now();

    let mut document = PdfDoc::new();
    let catalog_id = document.alloc_id()?;
    let pages_id = document.alloc_id()?;
    let mut imported_page_ids: Vec<u32> = Vec::with_capacity(pages.len());
    let mut total_input_bytes = 0_usize;

    for (i, page_bytes) in pages.iter().enumerate() {
        total_input_bytes = total_input_bytes.saturating_add(page_bytes.len());
        let pdf = parse_unencrypted_pdf(Arc::new(page_bytes.clone())).map_err(|error| {
            Error::PdfStructure(format!("Failed to load page {}: {error}", i + 1))
        })?;
        let projected_pages = imported_page_ids.len().saturating_add(pdf.pages().len());
        if projected_pages > MAX_PAGE_COUNT {
            return Err(Error::PdfOverlay(format!(
                "Combined PDF has {projected_pages} pages (maximum supported is {MAX_PAGE_COUNT})"
            )));
        }

        let imported = import_pdf_pages_into(&pdf, &mut document, pages_id)?;
        imported_page_ids.extend(imported);
    }

    let kids: Vec<PdfVal> = imported_page_ids.iter().copied().map(PdfVal::Ref).collect();
    let total_pages = u32::try_from(imported_page_ids.len())
        .map_err(|_| Error::PdfOverlay("Combined PDF page count exceeds u32 range".to_string()))?;

    document.insert_object(
        pages_id,
        PdfVal::Dict(PdfDict::from_iter([
            (b"Type".as_slice(), PdfVal::name(b"Pages")),
            (b"Kids".as_slice(), PdfVal::Array(kids)),
            (b"Count".as_slice(), PdfVal::Int(i64::from(total_pages))),
        ])),
    );
    document.insert_object(
        catalog_id,
        PdfVal::Dict(PdfDict::from_iter([
            (b"Type".as_slice(), PdfVal::name(b"Catalog")),
            (b"Pages".as_slice(), PdfVal::Ref(pages_id)),
        ])),
    );
    document.set_root(catalog_id);

    let merged_subsets = merge_document_truetype_subsets(&mut document, &imported_page_ids)?;
    let pruned_after_merge = if merged_subsets > 0 {
        document.prune_unreachable(catalog_id)
    } else {
        0
    };
    let dedup_removed = deduplicate_embedded_true_type_fonts(&mut document);
    if merged_subsets > 0 || pruned_after_merge > 0 || dedup_removed > 0 {
        document.compact_ids()?;
    }

    // Only compress uncompressed non-Image streams above a minimum size;
    // embedded fonts, CMaps, and overlay streams are already Flate-encoded,
    // and raw Image streams are either already compressed or incompressible.
    for object in document.objects_mut().values_mut() {
        if let PdfVal::Stream(stream) = object
            && stream.allows_compression
            && !stream.dict.contains_key(b"Filter")
            && stream.data.len() >= MIN_STREAM_COMPRESS_BYTES
            && !matches!(
                stream.dict.get(b"Subtype"),
                Some(PdfVal::Name(name)) if name.as_slice() == b"Image"
            )
        {
            let _ = stream.compress_in_place();
        }
    }

    let mut output = Vec::with_capacity(total_input_bytes.min(32 * 1024 * 1024));
    document.write_to(&mut output)?;

    span.record("objects", document.objects().len());
    span.record("out_bytes", output.len());
    span.record("duration_ms", started.elapsed().as_secs_f64() * 1_000.0);
    Ok(output)
}
