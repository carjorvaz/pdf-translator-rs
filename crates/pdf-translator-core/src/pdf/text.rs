use std::time::Instant;

use tracing::info_span;

use super::document::PdfDocument;
use super::geometry::{BoundingBox, ValidRect};
use super::page_index::PageIndex;
use super::stext::extract_structured_page;
use crate::error::Result;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum TextAlignment {
    #[default]
    Left,
    Center,
    Right,
}

/// Backward-compatible line structure tag; prefer [`LineStructure`] for new
/// code so semantic line regions are carried directly in the enum variant.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum SourceLineStructure {
    #[default]
    Visual,
    Semantic,
}

/// Typed representation of whether extracted line regions represent visual
/// prose wraps or deliberate semantic lines (verse/lists) with validated rects.
#[derive(Debug, Clone, PartialEq)]
pub enum LineStructure {
    Visual,
    Semantic(Vec<ValidRect>),
}

impl LineStructure {
    pub fn from_parts(kind: SourceLineStructure, bboxes: &[BoundingBox]) -> Self {
        match kind {
            SourceLineStructure::Visual => Self::Visual,
            SourceLineStructure::Semantic => {
                let rects: Option<Vec<ValidRect>> =
                    bboxes.iter().copied().map(ValidRect::from_bbox).collect();
                match rects {
                    Some(rects) if !rects.is_empty() => Self::Semantic(rects),
                    _ => Self::Visual,
                }
            }
        }
    }

    pub const fn as_source_kind(&self) -> SourceLineStructure {
        match self {
            Self::Visual => SourceLineStructure::Visual,
            Self::Semantic(_) => SourceLineStructure::Semantic,
        }
    }
}

#[derive(Debug, Clone)]
pub struct TextBlock {
    pub text: String,
    pub bbox: BoundingBox,
    pub font_size: f32,
    pub line_count: usize,
    pub line_bboxes: Vec<BoundingBox>,
    pub alignment: TextAlignment,
    pub line_structure: SourceLineStructure,
}

impl TextBlock {
    pub fn valid_bbox(&self) -> Option<ValidRect> {
        ValidRect::from_bbox(self.bbox)
    }

    pub fn typed_line_structure(&self) -> LineStructure {
        LineStructure::from_parts(self.line_structure, &self.line_bboxes)
    }
}

const SIGNIFICANT_OVERLAP_RATIO: f32 = 0.5;

pub(super) struct SemanticGroupCandidate {
    pub(super) id: usize,
    pub(super) alignment: TextAlignment,
    pub(super) rect: ValidRect,
    pub(super) max_line_height: f32,
}

pub(super) struct SemanticGroup {
    pub(super) members: Vec<usize>,
    pub(super) left: f32,
    pub(super) right: f32,
    pub(super) max_width: f32,
    pub(super) min_width: f32,
}

pub(super) fn group_semantic_geometries(
    mut candidates: Vec<SemanticGroupCandidate>,
) -> Vec<SemanticGroup> {
    struct Group {
        members: Vec<usize>,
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

    candidates.sort_by(|left, right| left.rect.y0().total_cmp(&right.rect.y0()));

    let mut groups: Vec<Group> = Vec::new();
    for candidate in candidates {
        let cand_left = candidate.rect.x0();
        let cand_right = candidate.rect.x1();
        let cand_top = candidate.rect.y0();
        let cand_bottom = candidate.rect.y1();
        let cand_width = candidate.rect.width();
        let cand_center = candidate.rect.center_x();

        let matching_group = groups
            .iter()
            .enumerate()
            .filter_map(|(index, group)| {
                let vertical_gap = cand_top - group.last_bottom;
                let max_gap = candidate.max_line_height.max(group.max_line_height) * 1.5;
                let max_width = cand_width.max(group.max_width);
                let center_min = group.center_min.min(cand_center);
                let center_max = group.center_max.max(cand_center);
                (candidate.alignment == group.alignment
                    && vertical_gap >= -0.001
                    && vertical_gap <= max_gap
                    && cand_left < group.right
                    && group.left < cand_right
                    && center_max - center_min <= max_width * 0.25)
                    .then_some((index, vertical_gap))
            })
            .min_by(|(_, left_gap), (_, right_gap)| left_gap.total_cmp(right_gap))
            .map(|(index, _)| index);

        if let Some(index) = matching_group {
            let group = &mut groups[index];
            group.left = group.left.min(cand_left);
            group.right = group.right.max(cand_right);
            group.last_bottom = cand_bottom;
            group.center_min = group.center_min.min(cand_center);
            group.center_max = group.center_max.max(cand_center);
            group.max_width = group.max_width.max(cand_width);
            group.min_width = group.min_width.min(cand_width);
            group.max_line_height = group.max_line_height.max(candidate.max_line_height);
            group.members.push(candidate.id);
        } else {
            groups.push(Group {
                members: vec![candidate.id],
                alignment: candidate.alignment,
                left: cand_left,
                right: cand_right,
                last_bottom: cand_bottom,
                center_min: cand_center,
                center_max: cand_center,
                max_width: cand_width,
                min_width: cand_width,
                max_line_height: candidate.max_line_height,
            });
        }
    }

    groups
        .into_iter()
        .map(|group| SemanticGroup {
            members: group.members,
            left: group.left,
            right: group.right,
            max_width: group.max_width,
            min_width: group.min_width,
        })
        .collect()
}

pub struct TextExtractor<'a> {
    pub doc: &'a PdfDocument,
    dehyphenate: bool,
    min_length: usize,
}

impl<'a> TextExtractor<'a> {
    pub const fn new(doc: &'a PdfDocument) -> Self {
        Self {
            doc,
            dehyphenate: true,
            min_length: 0,
        }
    }

    pub fn extract_page_blocks(&self, page: PageIndex) -> Result<Vec<TextBlock>> {
        let page_index = self.doc.page_index(page.as_usize())?;
        let page_num = page_index.as_usize();
        let span = info_span!(
            "extract_blocks",
            page = page_num,
            blocks = tracing::field::Empty,
            duration_ms = tracing::field::Empty,
        );
        let _guard = span.enter();
        let started = Instant::now();

        let hayro_page = self.doc.hayro_page(page_index)?;
        let extracted = extract_structured_page(hayro_page);
        let page_bbox = extracted.page_bbox;

        let min_len = if self.min_length > 0 {
            self.min_length
        } else {
            3
        };

        let mut blocks = Vec::with_capacity(extracted.blocks.len());
        for raw_block in extracted.blocks {
            let line_texts: Vec<String> = raw_block
                .lines
                .iter()
                .map(|line| line.text.clone())
                .collect();
            let line_bboxes: Vec<BoundingBox> =
                raw_block.lines.iter().map(|line| line.bbox).collect();

            // Keep newline breaks until page-level verse group promotion runs.
            let extracted_text = Self::join_extracted_lines(&line_texts, true, self.dehyphenate);
            if extracted_text.is_empty() || extracted_text.len() < min_len {
                continue;
            }

            let line_count = line_bboxes.len();
            let font_size = raw_block.font_size.clamp(6.0, 36.0);
            let alignment = Self::infer_alignment(&line_bboxes, font_size, Some(page_bbox));
            let preserve_lines =
                Self::has_semantic_line_structure(&line_texts, &line_bboxes, alignment, font_size);
            let line_structure = if preserve_lines {
                SourceLineStructure::Semantic
            } else {
                SourceLineStructure::Visual
            };

            blocks.push(TextBlock {
                text: extracted_text,
                bbox: raw_block.bbox,
                font_size,
                line_count,
                line_bboxes,
                alignment,
                line_structure,
            });
        }

        let blocks = Self::merge_hyphenated_blocks(blocks);
        let mut blocks = Self::deduplicate_overlapping_blocks(blocks);
        Self::classify_semantic_block_groups(&mut blocks);
        for block in &mut blocks {
            if block.line_structure == SourceLineStructure::Visual && block.text.contains('\n') {
                block.text =
                    Self::join_extracted_line_slices(block.text.lines(), false, self.dehyphenate);
            }
        }

        let semantic = extracted.semantic_spans;
        if !semantic.is_empty() {
            blocks.retain(|block| {
                !semantic.iter().any(|replacement| {
                    overlaps_significantly_bbox(
                        block.bbox,
                        replacement.bbox,
                        SIGNIFICANT_OVERLAP_RATIO,
                    )
                })
            });
            blocks.extend(semantic);
            blocks.sort_by(|left, right| {
                left.bbox
                    .y0
                    .total_cmp(&right.bbox.y0)
                    .then_with(|| left.bbox.x0.total_cmp(&right.bbox.x0))
            });
        }

        span.record("blocks", blocks.len());
        span.record("duration_ms", started.elapsed().as_secs_f64() * 1_000.0);
        Ok(blocks)
    }

    fn join_extracted_lines(lines: &[String], preserve_breaks: bool, dehyphenate: bool) -> String {
        let separator = if preserve_breaks { '\n' } else { ' ' };
        let capacity = lines
            .iter()
            .map(String::len)
            .sum::<usize>()
            .saturating_add(lines.len().saturating_sub(1));
        let mut text = String::with_capacity(capacity);
        for line in lines {
            Self::push_extracted_line(&mut text, line, separator, dehyphenate);
        }
        text
    }

    fn join_extracted_line_slices<'b>(
        lines: impl Iterator<Item = &'b str>,
        preserve_breaks: bool,
        dehyphenate: bool,
    ) -> String {
        let separator = if preserve_breaks { '\n' } else { ' ' };
        let mut text = String::new();
        for line in lines {
            Self::push_extracted_line(&mut text, line, separator, dehyphenate);
        }
        text
    }

    fn push_extracted_line(text: &mut String, line: &str, separator: char, dehyphenate: bool) {
        if !text.is_empty() {
            if dehyphenate && Self::is_hyphenation_break(text, line) {
                text.pop();
            } else {
                text.push(separator);
            }
        }
        text.push_str(line);
    }

    /// Drops a trailing ASCII hyphen only when the next line starts with an
    /// ASCII lowercase letter and the preceding word is at least five chars,
    /// preserving real hyphens like `"King-" + "Lear"` and `"1980-" + "1990"`.
    fn is_hyphenation_break(text: &str, next: &str) -> bool {
        let text = text.trim_end();
        if !text.ends_with('-') {
            return false;
        }
        if !next
            .trim_start()
            .chars()
            .next()
            .is_some_and(|character| character.is_ascii_lowercase())
        {
            return false;
        }
        let last_word = text
            .rsplit_once(char::is_whitespace)
            .map_or(text, |(_, word)| word);
        last_word.chars().count() >= 5
    }

    fn looks_like_list_item(line: &str) -> bool {
        let trimmed = line.trim_start();
        if ["- ", "– ", "— ", "* ", "• "]
            .iter()
            .any(|prefix| trimmed.starts_with(prefix))
        {
            return true;
        }
        let marker_end = trimmed.find(char::is_whitespace).unwrap_or(trimmed.len());
        let marker = &trimmed[..marker_end];
        marker
            .strip_suffix(['.', ')'])
            .is_some_and(|number| !number.is_empty() && number.chars().all(|c| c.is_ascii_digit()))
    }

    fn has_semantic_line_structure(
        texts: &[String],
        lines: &[BoundingBox],
        alignment: TextAlignment,
        font_size: f32,
    ) -> bool {
        if texts.len() < 2 || texts.len() != lines.len() {
            return false;
        }
        let list_items = texts
            .iter()
            .filter(|line| Self::looks_like_list_item(line))
            .count();
        if list_items >= 2 {
            return true;
        }

        let max_width = lines.iter().map(BoundingBox::width).fold(0.0_f32, f32::max);
        let min_width = lines
            .iter()
            .map(BoundingBox::width)
            .fold(f32::INFINITY, f32::min);
        let near_full_width = lines
            .iter()
            .filter(|line| line.width() >= max_width * 0.9)
            .count();
        let varied_widths = near_full_width.saturating_mul(2) <= lines.len();
        let tolerance = (font_size * 0.25).max(2.0);
        let left_anchors = Self::distinct_left_anchors(lines, tolerance);
        #[allow(clippy::cast_precision_loss)]
        let avg_line_ems =
            lines.iter().map(BoundingBox::width).sum::<f32>() / lines.len() as f32 / font_size;

        if alignment != TextAlignment::Left {
            if lines.len() > 12 || !varied_widths {
                return false;
            }
            if avg_line_ems > 24.0 || left_anchors.len() == lines.len() {
                return false;
            }
            return true;
        }

        if left_anchors.len() >= 3 {
            return true;
        }

        // Recognize left-aligned verse stanzas (>= 4 lines whose interior lines
        // intentionally terminate well before the column edge) without falsely
        // triggering on wrapped prose paragraphs where only the last line is short.
        if lines.len() >= 4 && varied_widths && min_width <= max_width * 0.8 && avg_line_ems <= 28.0
        {
            let short_interior = lines[..lines.len() - 1]
                .iter()
                .filter(|line| line.width() < max_width * 0.85)
                .count();
            if short_interior >= 2 {
                return true;
            }
        }

        false
    }

    fn distinct_left_anchors(lines: &[BoundingBox], tolerance: f32) -> Vec<f32> {
        let mut anchors: Vec<f32> = Vec::new();
        for line in lines {
            if !anchors
                .iter()
                .any(|anchor| (line.x0 - anchor).abs() <= tolerance)
            {
                anchors.push(line.x0);
            }
        }
        anchors
    }

    /// Promote a run of >= 4 adjacent short blocks with materially varying
    /// widths to `Semantic` (prevents 3-block centered prose false positives
    /// while recovering split stanza blocks).
    fn classify_semantic_block_groups(blocks: &mut [TextBlock]) {
        let candidates = blocks
            .iter()
            .enumerate()
            .filter_map(|(index, block)| {
                if block.line_structure == SourceLineStructure::Semantic
                    || block.line_bboxes.is_empty()
                    || block.line_bboxes.len() > 2
                {
                    return None;
                }
                let mut union_rect: Option<ValidRect> = None;
                let mut max_line_height = 0.0_f32;
                for &line in &block.line_bboxes {
                    let rect = ValidRect::from_bbox(line)?;
                    max_line_height = max_line_height.max(rect.height());
                    union_rect = Some(union_rect.map_or(rect, |existing| existing.union(rect)));
                }
                Some(SemanticGroupCandidate {
                    id: index,
                    alignment: block.alignment,
                    rect: union_rect?,
                    max_line_height,
                })
            })
            .collect();

        for group in group_semantic_geometries(candidates) {
            if group.members.len() >= 4 && group.min_width <= group.max_width * 0.8 {
                for index in group.members {
                    blocks[index].line_structure = SourceLineStructure::Semantic;
                }
            }
        }
    }

    fn infer_alignment(
        lines: &[BoundingBox],
        font_size: f32,
        page_bbox: Option<BoundingBox>,
    ) -> TextAlignment {
        if lines.len() == 1 {
            let Some(page) = page_bbox else {
                return TextAlignment::Left;
            };
            let line = lines[0];
            let left_margin = line.x0 - page.x0;
            let right_margin = page.x1 - line.x1;
            let meaningful_margin = font_size * 2.0;
            let centered = left_margin >= meaningful_margin
                && right_margin >= meaningful_margin
                && (left_margin - right_margin).abs() <= font_size * 0.5;
            if centered {
                return TextAlignment::Center;
            }
            let page_right_aligned =
                right_margin.abs() <= font_size * 0.5 && left_margin >= meaningful_margin;
            return if page_right_aligned {
                TextAlignment::Right
            } else {
                TextAlignment::Left
            };
        }
        if lines.is_empty() {
            return TextAlignment::Left;
        }

        let tolerance = (font_size * 0.25).max(1.0);
        let span = |values: &[f32]| {
            let min = values.iter().copied().fold(f32::INFINITY, f32::min);
            let max = values.iter().copied().fold(f32::NEG_INFINITY, f32::max);
            max - min
        };
        let lefts: Vec<f32> = lines.iter().map(|line| line.x0).collect();
        let rights: Vec<f32> = lines.iter().map(|line| line.x1).collect();
        let centers: Vec<f32> = lines
            .iter()
            .map(|line| f32::midpoint(line.x0, line.x1))
            .collect();
        let left_stable = span(&lefts) <= tolerance;
        let right_stable = span(&rights) <= tolerance;
        let center_stable = span(&centers) <= tolerance;

        match (left_stable, center_stable, right_stable) {
            (false, true, false) => TextAlignment::Center,
            (false, false, true) => TextAlignment::Right,
            _ => TextAlignment::Left,
        }
    }

    fn deduplicate_overlapping_blocks(mut blocks: Vec<TextBlock>) -> Vec<TextBlock> {
        if blocks.len() < 2 {
            return blocks;
        }

        blocks.sort_by(|a, b| {
            a.bbox
                .y0
                .total_cmp(&b.bbox.y0)
                .then_with(|| b.text.len().cmp(&a.text.len()))
        });

        let mut result: Vec<TextBlock> = Vec::with_capacity(blocks.len());
        for block in blocks {
            let dominated = result.iter().any(|kept| {
                overlaps_significantly_bbox(block.bbox, kept.bbox, SIGNIFICANT_OVERLAP_RATIO)
            });
            if !dominated {
                result.push(block);
            }
        }
        result
    }

    fn merge_hyphenated_blocks(mut blocks: Vec<TextBlock>) -> Vec<TextBlock> {
        if blocks.len() < 2 {
            return blocks;
        }

        blocks.sort_by(|a, b| a.bbox.y0.total_cmp(&b.bbox.y0));

        let mut merged: Vec<TextBlock> = Vec::with_capacity(blocks.len());
        let mut i = 0;

        while i < blocks.len() {
            let mut current = blocks[i].clone();

            while i + 1 < blocks.len() {
                let next = &blocks[i + 1];
                let vertical_gap = (next.bbox.y0 - current.bbox.y1).abs();
                let avg_height = f32::midpoint(current.bbox.height(), next.bbox.height());
                let close_vertically = vertical_gap < avg_height * 3.0;
                let overlaps_horizontally =
                    current.bbox.x0 < next.bbox.x1 && next.bbox.x0 < current.bbox.x1;

                let should_merge = Self::is_hyphenation_break(&current.text, &next.text)
                    && !Self::looks_like_list_item(&next.text)
                    && close_vertically
                    && overlaps_horizontally;

                if should_merge {
                    let trimmed = current.text.trim_end();
                    let without_hyphen = trimmed.strip_suffix('-').unwrap_or(trimmed);
                    current.text = format!("{}{}", without_hyphen, next.text.trim_start());
                    current.bbox = BoundingBox {
                        x0: current.bbox.x0.min(next.bbox.x0),
                        y0: current.bbox.y0.min(next.bbox.y0),
                        x1: current.bbox.x1.max(next.bbox.x1),
                        y1: current.bbox.y1.max(next.bbox.y1),
                    };
                    current.line_count += next.line_count;
                    current.font_size = current.font_size.min(next.font_size);
                    current.line_bboxes.extend_from_slice(&next.line_bboxes);
                    current.alignment =
                        Self::infer_alignment(&current.line_bboxes, current.font_size, None);
                    i += 1;
                } else {
                    break;
                }
            }

            merged.push(current);
            i += 1;
        }

        merged
    }
}

fn overlaps_significantly_bbox(left: BoundingBox, right: BoundingBox, min_ratio: f32) -> bool {
    match (ValidRect::from_bbox(left), ValidRect::from_bbox(right)) {
        (Some(l), Some(r)) => l.overlaps_significantly(r, min_ratio),
        _ => false,
    }
}
