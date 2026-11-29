use std::collections::BTreeSet;
use std::time::Instant;

use lopdf::{Object, content::Content};
use mupdf::{TextPageOptions, pdf::PdfDocument as MuPdfDocument};
use tracing::info_span;

use super::document::PdfDocument;
use super::geometry::{BoundingBox, PageGeometry, ValidRect};
use super::page_index::PageIndex;
use super::subset::strip_subset_prefix;
use crate::error::{Error, Result};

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

const MAX_ACTUAL_TEXT_CONTENT_BYTES: usize = 16 * 1024 * 1024;
const MAX_ACTUAL_TEXT_OPERATIONS: usize = 200_000;
const MAX_ACTUAL_TEXT_SPANS: usize = 10_000;
const MAX_ACTUAL_TEXT_STRING_BYTES: usize = 1024 * 1024;
const MAX_GRAPHICS_STATE_DEPTH: usize = 64;
const SIGNIFICANT_OVERLAP_RATIO: f32 = 0.5;

#[derive(Default, Clone, Copy)]
struct BoundsAccumulator {
    extents: Option<(f32, f32, f32, f32)>,
}

impl BoundsAccumulator {
    const fn record(&mut self, x: f32, y: f32) {
        self.extents = Some(match self.extents {
            Some((min_x, max_x, min_y, max_y)) => {
                (min_x.min(x), max_x.max(x), min_y.min(y), max_y.max(y))
            }
            None => (x, x, y, y),
        });
    }

    const fn extents(self) -> Option<(f32, f32, f32, f32)> {
        self.extents
    }
}

struct ActiveSpan {
    text: String,
    font_size: f32,
    bounds: BoundsAccumulator,
    uses_translation_font: bool,
}

enum MarkedContentState {
    Outside,
    InTranslationSpan {
        span: ActiveSpan,
        nested_depth: usize,
    },
    InOtherMarked {
        depth: usize,
    },
}

/// Explicit state machine interpreting PDF marked-content (`BMC`/`BDC`/`EMC`),
/// graphics state (`q`/`Q`/`cm`), and text-state (`BT`/`Tf`/`Tm`/`Td`/`TD`/`TL`/`T*`)
/// operators to extract project-emitted `/ActualText` translation spans.
struct ActualTextParser<'a> {
    page_num: usize,
    page_bbox: BoundingBox,
    geometry: PageGeometry,
    valid_fonts: &'a BTreeSet<Vec<u8>>,
    ctm: [f32; 6],
    graphics_stack: Vec<[f32; 6]>,
    skipped_depth: usize,
    marked: MarkedContentState,
    text_x: f32,
    text_y: f32,
    leading: f32,
    current_font: Option<Vec<u8>>,
    current_font_size: f32,
    output: Vec<TextBlock>,
}

impl<'a> ActualTextParser<'a> {
    const fn new(
        page_num: usize,
        page_bbox: BoundingBox,
        geometry: PageGeometry,
        valid_fonts: &'a BTreeSet<Vec<u8>>,
    ) -> Self {
        Self {
            page_num,
            page_bbox,
            geometry,
            valid_fonts,
            ctm: [1.0, 0.0, 0.0, 1.0, 0.0, 0.0],
            graphics_stack: Vec::new(),
            skipped_depth: 0,
            marked: MarkedContentState::Outside,
            text_x: 0.0,
            text_y: 0.0,
            leading: 0.0,
            current_font: None,
            current_font_size: 0.0,
            output: Vec::new(),
        }
    }

    fn parse(mut self, operations: &[lopdf::content::Operation]) -> Vec<TextBlock> {
        for operation in operations {
            if !self.step(operation) {
                return Vec::new();
            }
        }
        self.output
    }

    fn step(&mut self, operation: &lopdf::content::Operation) -> bool {
        match operation.operator.as_str() {
            "q" => {
                if self.graphics_stack.len() >= MAX_GRAPHICS_STATE_DEPTH {
                    self.skipped_depth += 1;
                    tracing::warn!(
                        "PDF page {}: graphics state nesting exceeds {} levels; ignoring nested q",
                        self.page_num,
                        MAX_GRAPHICS_STATE_DEPTH
                    );
                } else {
                    self.graphics_stack.push(self.ctm);
                }
            }
            "Q" => {
                if self.skipped_depth > 0 {
                    self.skipped_depth -= 1;
                } else if let Some(restored) = self.graphics_stack.pop() {
                    self.ctm = restored;
                } else {
                    tracing::warn!(
                        "PDF page {}: unbalanced Q without matching q; resetting graphics state depth",
                        self.page_num
                    );
                    self.graphics_stack.clear();
                    self.skipped_depth = 0;
                }
            }
            "BT" => {
                self.text_x = 0.0;
                self.text_y = 0.0;
            }
            "TL" => {
                if let Some(value) = operation
                    .operands
                    .first()
                    .and_then(|value| value.as_float().ok())
                    && value.is_finite()
                {
                    self.leading = value;
                }
            }
            "Td" | "TD" => {
                let tx = operation
                    .operands
                    .first()
                    .and_then(|value| value.as_float().ok());
                let ty = operation
                    .operands
                    .get(1)
                    .and_then(|value| value.as_float().ok());
                if let (Some(tx), Some(ty)) = (tx, ty)
                    && tx.is_finite()
                    && ty.is_finite()
                {
                    if operation.operator.as_str() == "TD" {
                        self.leading = -ty;
                    }
                    self.text_x += tx;
                    self.text_y += ty;
                    self.record_position();
                }
            }
            "T*" | "'" | "\"" => {
                self.text_y -= self.leading;
                self.record_position();
            }
            "cm" => {
                let Some(matrix) = matrix_from_operands(&operation.operands) else {
                    return false;
                };
                self.ctm = concat_matrix(self.ctm, matrix);
            }
            "BMC" => {
                self.marked = match std::mem::replace(&mut self.marked, MarkedContentState::Outside)
                {
                    MarkedContentState::Outside => MarkedContentState::InOtherMarked { depth: 1 },
                    MarkedContentState::InTranslationSpan { span, nested_depth } => {
                        MarkedContentState::InTranslationSpan {
                            span,
                            nested_depth: nested_depth + 1,
                        }
                    }
                    MarkedContentState::InOtherMarked { depth } => {
                        MarkedContentState::InOtherMarked { depth: depth + 1 }
                    }
                };
            }
            "BDC" => {
                self.marked = match std::mem::replace(&mut self.marked, MarkedContentState::Outside)
                {
                    MarkedContentState::Outside => self.try_open_span(&operation.operands).map_or(
                        MarkedContentState::InOtherMarked { depth: 1 },
                        |span| MarkedContentState::InTranslationSpan {
                            span,
                            nested_depth: 0,
                        },
                    ),
                    MarkedContentState::InTranslationSpan { span, nested_depth } => {
                        MarkedContentState::InTranslationSpan {
                            span,
                            nested_depth: nested_depth + 1,
                        }
                    }
                    MarkedContentState::InOtherMarked { depth } => {
                        MarkedContentState::InOtherMarked { depth: depth + 1 }
                    }
                };
            }
            "Tf" => {
                if let Some(font) = operation
                    .operands
                    .first()
                    .and_then(|font| font.as_name().ok())
                {
                    self.current_font = Some(font.to_vec());
                }
                if let Some(size) = operation
                    .operands
                    .get(1)
                    .and_then(|size| size.as_float().ok())
                {
                    self.current_font_size = size.abs();
                }
                if let MarkedContentState::InTranslationSpan { span, .. } = &mut self.marked {
                    let uses_translation_font = self
                        .current_font
                        .as_deref()
                        .is_some_and(|font| self.valid_fonts.contains(font));
                    span.uses_translation_font |= uses_translation_font;
                    span.font_size = span.font_size.max(self.current_font_size);
                }
            }
            "Tm" => {
                let x = operation
                    .operands
                    .get(4)
                    .and_then(|value| value.as_float().ok());
                let y = operation
                    .operands
                    .get(5)
                    .and_then(|value| value.as_float().ok());
                if let (Some(x), Some(y)) = (x, y)
                    && x.is_finite()
                    && y.is_finite()
                {
                    self.text_x = x;
                    self.text_y = y;
                    self.record_position();
                }
            }
            "EMC" => {
                let previous = std::mem::replace(&mut self.marked, MarkedContentState::Outside);
                match previous {
                    MarkedContentState::Outside => {}
                    MarkedContentState::InOtherMarked { depth } => {
                        if depth > 1 {
                            self.marked = MarkedContentState::InOtherMarked { depth: depth - 1 };
                        }
                    }
                    MarkedContentState::InTranslationSpan { span, nested_depth } => {
                        if nested_depth > 0 {
                            self.marked = MarkedContentState::InTranslationSpan {
                                span,
                                nested_depth: nested_depth - 1,
                            };
                        } else if !self.finish_span(span) {
                            return false;
                        }
                    }
                }
            }
            _ => {}
        }
        true
    }

    fn try_open_span(&self, operands: &[Object]) -> Option<ActiveSpan> {
        let properties = operands.get(1).and_then(|value| value.as_dict().ok())?;
        let is_translation_span = operands
            .first()
            .and_then(|tag| tag.as_name().ok())
            .is_some_and(|tag| tag == b"Span")
            && properties
                .get(b"PDFTranslator")
                .ok()
                .and_then(|marker| marker.as_bool().ok())
                .unwrap_or(false);
        if !is_translation_span {
            return None;
        }
        let text = properties
            .get(b"ActualText")
            .ok()
            .and_then(|value| value.as_str().ok())
            .filter(|bytes| bytes.len() <= MAX_ACTUAL_TEXT_STRING_BYTES)
            .and_then(decode_utf16_pdf_string)?;

        // Snapshot active font state so a `Tf` emitted before `BDC` still
        // attributes the span to a project translation font.
        Some(ActiveSpan {
            text,
            font_size: self.current_font_size,
            bounds: BoundsAccumulator::default(),
            uses_translation_font: self
                .current_font
                .as_deref()
                .is_some_and(|font| self.valid_fonts.contains(font)),
        })
    }

    fn record_position(&mut self) {
        if let MarkedContentState::InTranslationSpan { span, .. } = &mut self.marked {
            let user_x =
                self.ctm[0].mul_add(self.text_x, self.ctm[2].mul_add(self.text_y, self.ctm[4]));
            let user_y =
                self.ctm[1].mul_add(self.text_x, self.ctm[3].mul_add(self.text_y, self.ctm[5]));
            let (local_x, local_y) = self.geometry.user_to_local(user_x, user_y);
            span.bounds.record(local_x, local_y);
        }
    }

    fn finish_span(&mut self, span: ActiveSpan) -> bool {
        let Some((min_x, max_x, min_y, max_y)) = span.bounds.extents() else {
            return true;
        };
        if !span.uses_translation_font || span.text.is_empty() || span.font_size <= 0.0 {
            return true;
        }
        if self.output.len() >= MAX_ACTUAL_TEXT_SPANS {
            return false;
        }
        let bbox = BoundingBox::new(
            self.page_bbox.x0 + min_x,
            self.page_bbox.y0 + self.page_bbox.height() - max_y - span.font_size,
            self.page_bbox.x0 + max_x + span.font_size,
            self.page_bbox.y0
                + span
                    .font_size
                    .mul_add(0.25, self.page_bbox.height() - min_y),
        );
        let line_count = span.text.lines().count().max(1);
        self.output.push(TextBlock {
            text: span.text,
            bbox,
            font_size: span.font_size,
            line_count,
            line_bboxes: vec![bbox],
            alignment: TextAlignment::Left,
            line_structure: SourceLineStructure::Visual,
        });
        true
    }
}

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

        let doc = MuPdfDocument::try_from(self.doc.open_document()?).map_err(|error| {
            Error::PdfTextExtraction {
                page: page_num,
                reason: format!("Failed to access PDF internals: {error}"),
            }
        })?;
        let has_translation_fonts = Self::page_has_translation_fonts(&doc, page_index.as_i32());
        let page = doc
            .load_page(page_index.into())
            .map_err(|e| Error::PdfTextExtraction {
                page: page_num,
                reason: format!("Failed to load page: {e}"),
            })?;
        let page_bbox = page.bounds().map(BoundingBox::from_rect).map_err(|error| {
            Error::PdfTextExtraction {
                page: page_num,
                reason: format!("Failed to get page bounds: {error}"),
            }
        })?;

        let text_page =
            page.to_text_page(TextPageOptions::empty())
                .map_err(|e| Error::PdfTextExtraction {
                    page: page_num,
                    reason: format!("Failed to get text page: {e}"),
                })?;

        let mut blocks = Vec::new();
        for block in text_page.blocks() {
            let mut block_bbox: Option<BoundingBox> = None;
            let mut line_heights: Vec<f32> = Vec::new();
            let mut line_bboxes: Vec<BoundingBox> = Vec::new();
            let mut line_texts: Vec<String> = Vec::new();

            for line in block.lines() {
                let mut line_text = String::new();
                let mut line_bbox: Option<BoundingBox> = None;

                for text_char in line.chars() {
                    if let Some(c) = text_char.char() {
                        line_text.push(c);
                    }
                    let char_bbox = BoundingBox::from_quad(&text_char.quad());

                    line_bbox = Some(line_bbox.map_or(char_bbox, |bbox| BoundingBox {
                        x0: bbox.x0.min(char_bbox.x0),
                        y0: bbox.y0.min(char_bbox.y0),
                        x1: bbox.x1.max(char_bbox.x1),
                        y1: bbox.y1.max(char_bbox.y1),
                    }));

                    block_bbox = Some(block_bbox.map_or(char_bbox, |bbox| BoundingBox {
                        x0: bbox.x0.min(char_bbox.x0),
                        y0: bbox.y0.min(char_bbox.y0),
                        x1: bbox.x1.max(char_bbox.x1),
                        y1: bbox.y1.max(char_bbox.y1),
                    }));
                }

                let line_trimmed = line_text.trim();
                if line_trimmed.is_empty() {
                    continue;
                }

                if let Some(lb) = line_bbox {
                    line_heights.push(lb.height());
                    line_bboxes.push(lb);
                    line_texts.push(line_trimmed.to_string());
                }
            }

            // Keep newline breaks until page-level verse group promotion runs.
            let extracted_text = Self::join_extracted_lines(&line_texts, true, self.dehyphenate);

            let min_len = if self.min_length > 0 {
                self.min_length
            } else {
                3
            };
            if extracted_text.is_empty() || extracted_text.len() < min_len {
                continue;
            }

            if let Some(bbox) = block_bbox {
                let line_count = line_bboxes.len();
                #[allow(clippy::cast_precision_loss)]
                let avg_char_height = if line_heights.is_empty() {
                    bbox.height() / line_count.max(1) as f32
                } else {
                    line_heights.iter().sum::<f32>() / line_heights.len() as f32
                };
                let font_size = (avg_char_height * 1.18).clamp(6.0, 36.0);
                let alignment = Self::infer_alignment(&line_bboxes, font_size, Some(page_bbox));
                let preserve_lines = Self::has_semantic_line_structure(
                    &line_texts,
                    &line_bboxes,
                    alignment,
                    font_size,
                );
                let line_structure = if preserve_lines {
                    SourceLineStructure::Semantic
                } else {
                    SourceLineStructure::Visual
                };

                blocks.push(TextBlock {
                    text: extracted_text,
                    bbox,
                    font_size,
                    line_count,
                    line_bboxes,
                    alignment,
                    line_structure,
                });
            }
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
        let semantic = if has_translation_fonts {
            self.extract_translation_actual_text(page_num, page_bbox)
        } else {
            Vec::new()
        };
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

    fn page_has_translation_fonts(document: &MuPdfDocument, page_num: i32) -> bool {
        let Ok(page) = document.find_page(page_num) else {
            return false;
        };
        let Ok(Some(resources)) = page.get_dict_inheritable("Resources") else {
            return false;
        };
        let Ok(Some(fonts)) = resources.get_dict("Font") else {
            return false;
        };
        if [
            "FTransLatin",
            "FTransArabic",
            "FTransHebrew",
            "FTransSymbols",
        ]
        .iter()
        .any(|font| fonts.get_dict(*font).is_ok_and(|value| value.is_some()))
        {
            return true;
        }
        let count = fonts.dict_len().unwrap_or(0).min(64);
        (0..count).any(|index| {
            i32::try_from(index)
                .ok()
                .and_then(|index| fonts.get_dict_key(index).ok().flatten())
                .and_then(|key| key.as_name().ok().map(ToOwned::to_owned))
                .is_some_and(|name| name.starts_with(b"FTransPack"))
        })
    }

    fn extract_translation_actual_text(
        &self,
        page_num: usize,
        page_bbox: BoundingBox,
    ) -> Vec<TextBlock> {
        let Some(document) = self.doc.lopdf_document() else {
            return Vec::new();
        };
        let Some(page_id) = document.get_pages().values().nth(page_num).copied() else {
            return Vec::new();
        };
        let Ok(geometry) = PageGeometry::from_lopdf_page(document, page_id) else {
            return Vec::new();
        };
        let Ok(fonts) = document.get_page_fonts(page_id) else {
            return Vec::new();
        };
        let valid_font = |resource: &[u8], font: &lopdf::Dictionary| {
            let base_font = font
                .get(b"BaseFont")
                .and_then(Object::as_name)
                .ok()
                .map(strip_subset_prefix);
            let built_in = matches!(
                (resource, base_font),
                (b"FTransLatin", Some(b"NotoSerif-Regular"))
                    | (b"FTransArabic", Some(b"NotoNaskhArabic-Regular"))
                    | (b"FTransHebrew", Some(b"NotoSansHebrew-Regular"))
                    | (b"FTransSymbols", Some(b"NotoSansSymbols2-Regular"))
            );
            let optional = resource.starts_with(b"FTransPack")
                && base_font.is_some_and(|name| name.starts_with(b"PDFTranslator-"));
            (built_in || optional)
                && font
                    .get(b"Subtype")
                    .and_then(Object::as_name)
                    .is_ok_and(|subtype| subtype == b"Type0")
                && font.has(b"ToUnicode")
        };
        let valid_fonts = fonts
            .iter()
            .filter(|(resource, font)| valid_font(resource, font))
            .map(|(resource, _)| resource.clone())
            .collect::<BTreeSet<_>>();
        if valid_fonts.is_empty() {
            return Vec::new();
        }
        let bytes = document.get_page_content(page_id);
        if bytes.len() > MAX_ACTUAL_TEXT_CONTENT_BYTES {
            return Vec::new();
        }
        let Ok(content) = Content::decode(&bytes) else {
            return Vec::new();
        };
        if content.operations.len() > MAX_ACTUAL_TEXT_OPERATIONS {
            return Vec::new();
        }
        ActualTextParser::new(page_num, page_bbox, geometry, &valid_fonts)
            .parse(&content.operations)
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
        let near_full_width = lines
            .iter()
            .filter(|line| line.width() >= max_width * 0.9)
            .count();
        let varied_widths = near_full_width.saturating_mul(2) <= lines.len();
        let tolerance = (font_size * 0.25).max(2.0);
        let left_anchors = Self::distinct_left_anchors(lines, tolerance);
        if alignment != TextAlignment::Left {
            if lines.len() > 12 || !varied_widths {
                return false;
            }
            #[allow(clippy::cast_precision_loss)]
            let avg_line_ems =
                lines.iter().map(BoundingBox::width).sum::<f32>() / lines.len() as f32 / font_size;
            if avg_line_ems > 24.0 || left_anchors.len() == lines.len() {
                return false;
            }
            return true;
        }
        left_anchors.len() >= 3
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

fn matrix_from_operands(operands: &[Object]) -> Option<[f32; 6]> {
    let values: Vec<f32> = operands
        .iter()
        .map(Object::as_float)
        .collect::<lopdf::Result<_>>()
        .ok()?;
    let matrix: [f32; 6] = values.try_into().ok()?;
    matrix
        .iter()
        .all(|value| value.is_finite())
        .then_some(matrix)
}

fn concat_matrix(current: [f32; 6], next: [f32; 6]) -> [f32; 6] {
    [
        current[0].mul_add(next[0], current[2] * next[1]),
        current[1].mul_add(next[0], current[3] * next[1]),
        current[0].mul_add(next[2], current[2] * next[3]),
        current[1].mul_add(next[2], current[3] * next[3]),
        current[0].mul_add(next[4], current[2].mul_add(next[5], current[4])),
        current[1].mul_add(next[4], current[3].mul_add(next[5], current[5])),
    ]
}

fn decode_utf16_pdf_string(bytes: &[u8]) -> Option<String> {
    let (payload, little_endian) = match bytes {
        [0xFE, 0xFF, payload @ ..] => (payload, false),
        [0xFF, 0xFE, payload @ ..] => (payload, true),
        _ => return None,
    };
    if !payload.len().is_multiple_of(2) {
        return None;
    }
    let units = payload.chunks_exact(2).map(|pair| {
        if little_endian {
            u16::from_le_bytes([pair[0], pair[1]])
        } else {
            u16::from_be_bytes([pair[0], pair[1]])
        }
    });
    char::decode_utf16(units)
        .collect::<std::result::Result<String, _>>()
        .ok()
}
