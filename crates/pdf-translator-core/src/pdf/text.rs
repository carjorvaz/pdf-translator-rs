use std::collections::BTreeSet;

use lopdf::{Document as LoDocument, Object, ObjectId, content::Content};
use mupdf::{TextPageOptions, pdf::PdfDocument as MuPdfDocument};

use super::document::PdfDocument;
use super::page_index::PageIndex;
use crate::error::{Error, Result};

/// Horizontal alignment inferred from the geometry of source lines.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum TextAlignment {
    #[default]
    Left,
    Center,
    Right,
}
/// Whether retained source line regions represent deliberate semantic lines.
///
/// PDF text lines are normally visual wrapping artifacts. `Semantic` is set
/// only when either one block or a sufficiently strong adjacent-block group
/// demonstrates verse/list structure.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum SourceLineStructure {
    #[default]
    Visual,
    Semantic,
}

/// A text block extracted from a PDF page with bounding box
#[derive(Debug, Clone)]
pub struct TextBlock {
    /// The text content
    pub text: String,
    /// Bounding box: (x0, y0, x1, y1) in PDF coordinates
    pub bbox: BoundingBox,
    /// Font size (estimated from line height)
    pub font_size: f32,
    /// Number of lines in the original text
    pub line_count: usize,
    /// Genuine per-line source geometry in reading order.
    ///
    /// This is retained independently from whether `text` preserves semantic
    /// newlines; ordinary prose may be space-joined while still exposing its
    /// MuPDF line regions.
    pub line_bboxes: Vec<BoundingBox>,
    /// Conservatively inferred source alignment
    pub alignment: TextAlignment,
    /// Whether `line_bboxes` describe deliberate semantic lines.
    pub line_structure: SourceLineStructure,
}

struct ActualTextSpan {
    text: String,
    font_size: f32,
    min_x: f32,
    max_x: f32,
    min_y: f32,
    max_y: f32,
    uses_translation_font: bool,
}

#[derive(Clone, Copy)]
struct PageUserGeometry {
    visible_box: [f32; 4],
    rotation: i64,
}

impl PageUserGeometry {
    fn user_to_local(self, x: f32, y: f32) -> (f32, f32) {
        let [left, bottom, right, top] = self.visible_box;
        match self.rotation {
            90 => (y - bottom, right - x),
            180 => (right - x, top - y),
            270 => (top - y, x - left),
            _ => (x - left, y - bottom),
        }
    }
}

const MAX_ACTUAL_TEXT_CONTENT_BYTES: usize = 16 * 1024 * 1024;
const MAX_ACTUAL_TEXT_OPERATIONS: usize = 200_000;
const MAX_ACTUAL_TEXT_SPANS: usize = 10_000;
const MAX_ACTUAL_TEXT_STRING_BYTES: usize = 1024 * 1024;
const MAX_GRAPHICS_STATE_DEPTH: usize = 64;

/// Minimum ratio of the smaller box's area that two boxes must share for the
/// larger to be treated as a duplicate during extraction dedup.
const SIGNIFICANT_OVERLAP_RATIO: f32 = 0.5;

/// Bounding box in PDF coordinates
#[derive(Debug, Clone, Copy)]
pub struct BoundingBox {
    pub x0: f32,
    pub y0: f32,
    pub x1: f32,
    pub y1: f32,
}

impl BoundingBox {
    pub const fn new(x0: f32, y0: f32, x1: f32, y1: f32) -> Self {
        Self { x0, y0, x1, y1 }
    }

    pub fn width(&self) -> f32 {
        self.x1 - self.x0
    }

    pub fn height(&self) -> f32 {
        self.y1 - self.y0
    }

    /// Convert to array format [x0, y0, x1, y1]
    pub const fn as_array(self) -> [f32; 4] {
        [self.x0, self.y0, self.x1, self.y1]
    }

    /// Create from mupdf Rect
    pub const fn from_rect(rect: mupdf::Rect) -> Self {
        Self {
            x0: rect.x0,
            y0: rect.y0,
            x1: rect.x1,
            y1: rect.y1,
        }
    }

    /// Create from mupdf Quad (4 points defining a quadrilateral)
    pub const fn from_quad(quad: &mupdf::Quad) -> Self {
        // Calculate bounding box from quad points
        let x0 = quad.ul.x.min(quad.ur.x).min(quad.ll.x).min(quad.lr.x);
        let y0 = quad.ul.y.min(quad.ur.y).min(quad.ll.y).min(quad.lr.y);
        let x1 = quad.ul.x.max(quad.ur.x).max(quad.ll.x).max(quad.lr.x);
        let y1 = quad.ul.y.max(quad.ur.y).max(quad.ll.y).max(quad.lr.y);
        Self { x0, y0, x1, y1 }
    }
}

/// Geometry of a candidate for semantic verse/list grouping.
pub(super) struct SemanticGroupCandidate {
    /// Caller-specific id (block or overlay index) echoed into group members.
    pub(super) id: usize,
    /// Horizontal alignment shared by all group members.
    pub(super) alignment: TextAlignment,
    pub(super) left: f32,
    pub(super) right: f32,
    pub(super) top: f32,
    pub(super) bottom: f32,
    pub(super) max_line_height: f32,
}

impl SemanticGroupCandidate {
    const fn center(&self) -> f32 {
        f32::midpoint(self.left, self.right)
    }

    const fn width(&self) -> f32 {
        self.right - self.left
    }
}

/// An adjacent-block cluster of semantic line regions.
///
/// Members share an alignment, sit vertically close with horizontally
/// overlapping extents, and keep their centers within a quarter of the
/// widest member — the signature of deliberate verse/list layout rather
/// than prose wrapping.
pub(super) struct SemanticGroup {
    /// Member ids in the order they joined the group.
    pub(super) members: Vec<usize>,
    /// Leftmost extent across members.
    pub(super) left: f32,
    /// Rightmost extent across members.
    pub(super) right: f32,
    /// Widest member width.
    pub(super) max_width: f32,
    /// Narrowest member width.
    pub(super) min_width: f32,
}

/// Cluster candidates into semantic groups.
///
/// Candidates are processed top to bottom; each joins the compatible group
/// with the smallest vertical gap above it, or starts a new group. Callers
/// apply their own membership-count and width-variance gates to the returned
/// groups.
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

    candidates.sort_by(|left, right| {
        left.top
            .partial_cmp(&right.top)
            .unwrap_or(std::cmp::Ordering::Equal)
    });

    let mut groups: Vec<Group> = Vec::new();
    for candidate in candidates {
        let matching_group = groups
            .iter()
            .enumerate()
            .filter_map(|(index, group)| {
                let vertical_gap = candidate.top - group.last_bottom;
                let max_gap = candidate.max_line_height.max(group.max_line_height) * 1.5;
                let max_width = candidate.width().max(group.max_width);
                let center_min = group.center_min.min(candidate.center());
                let center_max = group.center_max.max(candidate.center());
                (candidate.alignment == group.alignment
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
            group.members.push(candidate.id);
        } else {
            groups.push(Group {
                members: vec![candidate.id],
                alignment: candidate.alignment,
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

/// Text extraction from PDF pages
pub struct TextExtractor<'a> {
    /// The PDF document to extract text from
    pub doc: &'a PdfDocument,
    /// Dehyphenate text (join hyphenated words across lines)
    dehyphenate: bool,
    /// Minimum text length to include
    min_length: usize,
}

impl<'a> TextExtractor<'a> {
    /// Create a new text extractor with default options
    pub const fn new(doc: &'a PdfDocument) -> Self {
        Self {
            doc,
            // Line-break hyphenation was the pre-change default; extraction
            // must join "univer-" + "sity" instead of emitting "univer- sity".
            dehyphenate: true,
            min_length: 0,
        }
    }

    /// Extract text blocks from a page (similar to PyMuPDF's get_text("blocks"))
    ///
    /// Each mupdf "block" represents a paragraph, so we group all lines within
    /// a block together rather than treating each line separately.
    pub fn extract_page_blocks(&self, page_num: usize) -> Result<Vec<TextBlock>> {
        let page_index = PageIndex::try_from_page_num(page_num, self.doc.page_count())?;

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

        // Get text page (mupdf doesn't have a dehyphenate option)
        let flags = TextPageOptions::empty();

        let text_page = page
            .to_text_page(flags)
            .map_err(|e| Error::PdfTextExtraction {
                page: page_num,
                reason: format!("Failed to get text page: {e}"),
            })?;

        let mut blocks = Vec::new();

        // Iterate through text blocks (paragraphs)
        for block in text_page.blocks() {
            let mut block_bbox: Option<BoundingBox> = None;
            let mut line_count: usize = 0;
            let mut line_heights: Vec<f32> = Vec::new();
            let mut line_bboxes: Vec<BoundingBox> = Vec::new();
            let mut line_texts: Vec<String> = Vec::new();

            // Collect all lines in this block as one paragraph
            for line in block.lines() {
                let mut line_text = String::new();
                let mut line_bbox: Option<BoundingBox> = None;

                for text_char in line.chars() {
                    // char() returns Option<char>
                    if let Some(c) = text_char.char() {
                        line_text.push(c);
                    }

                    // Use quad() to get character bounding box
                    let char_bbox = BoundingBox::from_quad(&text_char.quad());

                    // Track line bbox for font size estimation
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

                // Retain non-empty line geometry for alignment inference.
                if let Some(lb) = line_bbox {
                    line_heights.push(lb.height());
                    line_bboxes.push(lb);
                }
                line_count += 1;

                line_texts.push(line_trimmed.to_string());
            }

            // Keep the factual MuPDF line text until page-level grouping has
            // had a chance to promote short recovered verse blocks.
            let extracted_text = Self::join_extracted_lines(&line_texts, true, self.dehyphenate);

            // Filter out tiny fragments (likely page numbers, artifacts, etc.)
            // Use min_length if set, otherwise default to 3 chars minimum
            let min_len = if self.min_length > 0 {
                self.min_length
            } else {
                3
            };
            if extracted_text.is_empty() || extracted_text.len() < min_len {
                continue;
            }

            if let Some(bbox) = block_bbox {
                // Estimate font size from average character height
                // The line bbox height from mupdf tends to be slightly smaller than
                // the visual font size, so we scale up slightly to match better
                #[allow(clippy::cast_precision_loss)] // Line counts don't need f64 precision
                let avg_char_height = if line_heights.is_empty() {
                    bbox.height() / line_count.max(1) as f32
                } else {
                    line_heights.iter().sum::<f32>() / line_heights.len() as f32
                };
                // Scale up slightly to better match original visual size
                // Allow wider range for headings and small text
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
                let text = extracted_text;
                // Geometry is factual even when the line breaks are visual
                // prose wraps. Overlay layout separately decides whether the
                // translation demonstrably preserved the source structure.
                let source_line_bboxes = line_bboxes;

                blocks.push(TextBlock {
                    text,
                    bbox,
                    font_size,
                    line_count,
                    line_bboxes: source_line_bboxes,
                    alignment,
                    line_structure,
                });
            }
        }

        // Merge blocks that are split by hyphenation
        let blocks = Self::merge_hyphenated_blocks(blocks);
        // Remove duplicate/overlapping blocks (e.g., from OCR layers)
        let mut blocks = Self::deduplicate_overlapping_blocks(blocks);
        Self::classify_semantic_block_groups(&mut blocks);
        // Newlines in visual blocks are PDF wrapping artifacts. Delay this
        // prose join until after group promotion so promoted two-line blocks
        // keep the exact line structure sent to the translator.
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
                    Self::overlaps_significantly(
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
        let Some(geometry) = Self::page_user_geometry(document, page_id) else {
            return Vec::new();
        };
        let Ok(fonts) = document.get_page_fonts(page_id) else {
            return Vec::new();
        };
        let valid_font = |resource: &[u8], font: &lopdf::Dictionary| {
            let built_in = matches!(
                (resource, font.get(b"BaseFont").and_then(Object::as_name)),
                (b"FTransLatin", Ok(b"NotoSerif-Regular"))
                    | (b"FTransArabic", Ok(b"NotoNaskhArabic-Regular"))
                    | (b"FTransHebrew", Ok(b"NotoSansHebrew-Regular"))
                    | (b"FTransSymbols", Ok(b"NotoSansSymbols2-Regular"))
            );
            let optional = resource.starts_with(b"FTransPack")
                && font
                    .get(b"BaseFont")
                    .and_then(Object::as_name)
                    .is_ok_and(|name| name.starts_with(b"PDFTranslator-"));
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
        let mut active: Option<ActualTextSpan> = None;
        let mut output = Vec::new();
        let mut ctm = [1.0, 0.0, 0.0, 1.0, 0.0, 0.0];
        let mut graphics_stack = Vec::new();
        // q levels skipped once the graphics state nesting limit is reached;
        // matching Q operators consume a skipped level instead of the stack.
        let mut skipped_depth: usize = 0;
        // Marked-content (BDC/EMC) nesting; a translation span opens only at
        // depth 0 and closes only at the EMC that returns to depth 0.
        let mut marked_depth: usize = 0;
        // Running text position (translation of the text matrix) and leading,
        // so spans positioned with relative moves (Td/TD/T*/'/" ) get geometry.
        let mut text_x: f32 = 0.0;
        let mut text_y: f32 = 0.0;
        let mut leading: f32 = 0.0;
        // Text state as of the most recent Tf, snapshot when a span opens so
        // a font selected before the BDC still marks the span as translation.
        let mut current_font: Option<Vec<u8>> = None;
        let mut current_font_size: f32 = 0.0;
        for operation in content.operations {
            match operation.operator.as_str() {
                "q" => {
                    if graphics_stack.len() >= MAX_GRAPHICS_STATE_DEPTH {
                        // Stop descending, but keep extracting what was found
                        // before the malformed segment.
                        skipped_depth += 1;
                        tracing::warn!(
                            "PDF page {page_num}: graphics state nesting exceeds {} levels; ignoring nested q",
                            MAX_GRAPHICS_STATE_DEPTH
                        );
                    } else {
                        graphics_stack.push(ctm);
                    }
                }
                "Q" => {
                    if skipped_depth > 0 {
                        skipped_depth -= 1;
                    } else if let Some(restored) = graphics_stack.pop() {
                        ctm = restored;
                    } else {
                        // Unbalanced Q: treat as a depth-0 reset instead of
                        // aborting the whole extraction. The current
                        // transformation stays authoritative.
                        tracing::warn!(
                            "PDF page {page_num}: unbalanced Q without a matching q; resetting graphics state depth"
                        );
                        graphics_stack.clear();
                        skipped_depth = 0;
                    }
                }
                "BT" => {
                    // BT resets the text matrix and text line matrix.
                    text_x = 0.0;
                    text_y = 0.0;
                }
                "TL" => {
                    if let Some(value) = operation
                        .operands
                        .first()
                        .and_then(|value| value.as_float().ok())
                        && value.is_finite()
                    {
                        leading = value;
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
                            // TD sets the leading to the negated vertical offset.
                            leading = -ty;
                        }
                        text_x += tx;
                        text_y += ty;
                        if let Some(span) = active.as_mut() {
                            Self::record_text_position(span, text_x, text_y, ctm, geometry);
                        }
                    }
                }
                "T*" | "'" | "\"" => {
                    // Move to the start of the next line (`0 -leading Td`).
                    // ' shows a string afterwards; " additionally sets word
                    // and char spacing, which only affects glyph advancement
                    // and not the line-start anchors modeled here.
                    text_y -= leading;
                    if let Some(span) = active.as_mut() {
                        Self::record_text_position(span, text_x, text_y, ctm, geometry);
                    }
                }
                "cm" => {
                    let Some(matrix) = Self::matrix_from_operands(&operation.operands) else {
                        return Vec::new();
                    };
                    ctm = Self::concat_matrix(ctm, matrix);
                }
                "BDC" => {
                    // Only the depth-0 translation-span BDC opens a span.
                    // Nested BDCs inside an open span are skipped cleanly and
                    // must not discard the accumulated text.
                    if marked_depth == 0 {
                        let properties = operation
                            .operands
                            .get(1)
                            .and_then(|properties| properties.as_dict().ok());
                        let is_translation_span = operation
                            .operands
                            .first()
                            .and_then(|tag| tag.as_name().ok())
                            .is_some_and(|tag| tag == b"Span")
                            && properties
                                .and_then(|properties| properties.get(b"PDFTranslator").ok())
                                .and_then(|marker| marker.as_bool().ok())
                                .unwrap_or(false);
                        let text = is_translation_span
                            .then_some(properties)
                            .flatten()
                            .and_then(|properties| properties.get(b"ActualText").ok())
                            .and_then(|value| value.as_str().ok())
                            .filter(|bytes| bytes.len() <= MAX_ACTUAL_TEXT_STRING_BYTES)
                            .and_then(Self::decode_utf16_pdf_string);
                        if let Some(text) = text {
                            // Snapshot the tracked text state as of the BDC so
                            // a font selected before the span still marks it
                            // as a translation span.
                            active = Some(ActualTextSpan {
                                text,
                                font_size: current_font_size,
                                min_x: f32::INFINITY,
                                max_x: f32::NEG_INFINITY,
                                min_y: f32::INFINITY,
                                max_y: f32::NEG_INFINITY,
                                uses_translation_font: current_font
                                    .as_deref()
                                    .is_some_and(|font| valid_fonts.contains(font)),
                            });
                        }
                    }
                    marked_depth += 1;
                }
                "Tf" => {
                    if let Some(font) = operation
                        .operands
                        .first()
                        .and_then(|font| font.as_name().ok())
                    {
                        current_font = Some(font.to_vec());
                    }
                    if let Some(size) = operation
                        .operands
                        .get(1)
                        .and_then(|size| size.as_float().ok())
                    {
                        current_font_size = size.abs();
                    }
                    if let Some(span) = active.as_mut() {
                        let uses_translation_font = current_font
                            .as_deref()
                            .is_some_and(|font| valid_fonts.contains(font));
                        span.uses_translation_font |= uses_translation_font;
                        span.font_size = span.font_size.max(current_font_size);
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
                        text_x = x;
                        text_y = y;
                        if let Some(span) = active.as_mut() {
                            Self::record_text_position(span, text_x, text_y, ctm, geometry);
                        }
                    }
                }
                "EMC" => {
                    // The span closes only at the EMC matching the depth-0
                    // BDC (the one that returns the nesting to depth 0).
                    if marked_depth == 1
                        && let Some(span) = active.take()
                        && span.uses_translation_font
                        && !span.text.is_empty()
                        && span.min_x.is_finite()
                        && span.font_size > 0.0
                    {
                        let bbox = BoundingBox::new(
                            page_bbox.x0 + span.min_x,
                            page_bbox.y0 + page_bbox.height() - span.max_y - span.font_size,
                            page_bbox.x0 + span.max_x + span.font_size,
                            page_bbox.y0
                                + span
                                    .font_size
                                    .mul_add(0.25, page_bbox.height() - span.min_y),
                        );
                        let line_count = span.text.lines().count().max(1);
                        if output.len() >= MAX_ACTUAL_TEXT_SPANS {
                            return Vec::new();
                        }
                        output.push(TextBlock {
                            text: span.text,
                            bbox,
                            font_size: span.font_size,
                            line_count,
                            line_bboxes: vec![bbox],
                            alignment: TextAlignment::Left,
                            line_structure: SourceLineStructure::Visual,
                        });
                    }
                    marked_depth = marked_depth.saturating_sub(1);
                }
                _ => {}
            }
        }
        output
    }
    /// Fold the running text position into the span's geometry.
    ///
    /// The text position is the translation of the text matrix in text space;
    /// mapping it through the CTM yields the anchor used for the span bbox.
    fn record_text_position(
        span: &mut ActualTextSpan,
        text_x: f32,
        text_y: f32,
        ctm: [f32; 6],
        geometry: PageUserGeometry,
    ) {
        let user_x = ctm[0].mul_add(text_x, ctm[2].mul_add(text_y, ctm[4]));
        let user_y = ctm[1].mul_add(text_x, ctm[3].mul_add(text_y, ctm[5]));
        let (local_x, local_y) = geometry.user_to_local(user_x, user_y);
        span.min_x = span.min_x.min(local_x);
        span.max_x = span.max_x.max(local_x);
        span.min_y = span.min_y.min(local_y);
        span.max_y = span.max_y.max(local_y);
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

    fn page_user_geometry(document: &LoDocument, page_id: ObjectId) -> Option<PageUserGeometry> {
        let crop_box = Self::inherited_page_value(document, page_id, b"CropBox")
            .or_else(|| Self::inherited_page_value(document, page_id, b"MediaBox"))?;
        let crop_box = Self::resolve_object(document, crop_box).as_array().ok()?;
        let visible_box: [f32; 4] = crop_box
            .iter()
            .map(Object::as_float)
            .collect::<lopdf::Result<Vec<_>>>()
            .ok()?
            .try_into()
            .ok()?;
        if !visible_box.iter().all(|value| value.is_finite())
            || visible_box[0] >= visible_box[2]
            || visible_box[1] >= visible_box[3]
        {
            return None;
        }
        let rotation = Self::inherited_page_value(document, page_id, b"Rotate")
            .map(|value| Self::resolve_object(document, value))
            .and_then(|value| value.as_i64().ok())
            .unwrap_or(0)
            .rem_euclid(360);
        matches!(rotation, 0 | 90 | 180 | 270).then_some(PageUserGeometry {
            visible_box,
            rotation,
        })
    }

    fn inherited_page_value<'b>(
        document: &'b LoDocument,
        mut object_id: ObjectId,
        key: &[u8],
    ) -> Option<&'b Object> {
        for _ in 0..MAX_GRAPHICS_STATE_DEPTH {
            let dictionary = document.get_dictionary(object_id).ok()?;
            if let Ok(value) = dictionary.get(key) {
                return Some(value);
            }
            object_id = dictionary.get(b"Parent").ok()?.as_reference().ok()?;
        }
        None
    }

    fn resolve_object<'b>(document: &'b LoDocument, object: &'b Object) -> &'b Object {
        if let Object::Reference(object_id) = object {
            document.get_object(*object_id).unwrap_or(object)
        } else {
            object
        }
    }

    fn decode_utf16_pdf_string(bytes: &[u8]) -> Option<String> {
        let (payload, little_endian) = match bytes {
            [0xFE, 0xFF, payload @ ..] => (payload, false),
            [0xFF, 0xFE, payload @ ..] => (payload, true),
            _ => return None,
        };
        if payload.len() % 2 != 0 {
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
    /// Whether `left` and `right` share at least `min_ratio` of the smaller
    /// box's area.
    fn overlaps_significantly(left: BoundingBox, right: BoundingBox, min_ratio: f32) -> bool {
        let width = (left.x1.min(right.x1) - left.x0.max(right.x0)).max(0.0);
        let height = (left.y1.min(right.y1) - left.y0.max(right.y0)).max(0.0);
        let intersection = width * height;
        let smaller = (left.width() * left.height())
            .abs()
            .min((right.width() * right.height()).abs());
        smaller > 0.0 && intersection / smaller >= min_ratio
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
            // The line being appended is the next segment after the hyphen
            // at the tail of `text` (the previously appended line); the
            // lookahead decides whether that hyphen is a line-break split.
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

    /// Append one line, joining the trailing hyphen of the previously
    /// appended line with this continuation only when the split is a genuine
    /// line-break hyphenation.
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

    /// Conservative dehyphenation guard: the current text may drop its single
    /// trailing ASCII hyphen only when the next line starts with an ASCII
    /// lowercase letter and the current line's last word is at least five
    /// characters. Real hyphens ("King-" + "Lear", "1980-" + "1990") survive.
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

    /// MuPDF lines are normally visual wraps. Retain them only when geometry
    /// and text provide strong evidence of deliberate verse/list structure.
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
            // Prose guard: centered/right-aligned paragraphs wrap in long,
            // variable-length lines whose left edges scatter with the line
            // length. Deliberate verse keeps short lines (a full prose line
            // measures roughly 30-50 em, verse typically 5-20 em) and shares
            // a few left-edge anchors, so require both before promoting.
            // Line counts and widths are layout-derived and far below f32's
            // exact integer range (16.7M), so the usize->f32 cast cannot
            // lose precision here.
            #[allow(clippy::cast_precision_loss)]
            let avg_line_ems =
                lines.iter().map(BoundingBox::width).sum::<f32>() / lines.len() as f32 / font_size;
            if avg_line_ems > 24.0 {
                return false;
            }
            if left_anchors.len() == lines.len() {
                return false;
            }
            return true;
        }
        left_anchors.len() >= 3
    }

    /// Distinct left-edge anchors, clustering lines whose x0 agrees within
    /// the given tolerance (a stable edge wins for ordinary prose wraps).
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

    /// Promote a page-level run of short blocks only when its combined
    /// geometry is strong enough to establish deliberate verse structure.
    ///
    /// A minimum of four blocks is intentional: three centered, differently
    /// sized prose fragments are a recurring false positive, while recovered
    /// stanza PDFs commonly split a verse across many one- and two-line
    /// MuPDF blocks.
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
                let first = *block.line_bboxes.first()?;
                let mut left = first.x0;
                let mut right = first.x1;
                let mut top = first.y0;
                let mut bottom = first.y1;
                let mut max_line_height = first.height();
                for line in &block.line_bboxes {
                    if ![line.x0, line.y0, line.x1, line.y1]
                        .iter()
                        .all(|value| value.is_finite())
                        || line.x0 >= line.x1
                        || line.y0 >= line.y1
                    {
                        return None;
                    }
                    left = left.min(line.x0);
                    right = right.max(line.x1);
                    top = top.min(line.y0);
                    bottom = bottom.max(line.y1);
                    max_line_height = max_line_height.max(line.height());
                }
                Some(SemanticGroupCandidate {
                    id: index,
                    alignment: block.alignment,
                    left,
                    right,
                    top,
                    bottom,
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

    /// Infer alignment only when one geometric anchor is clearly stable.
    ///
    /// Visual PDF line wraps are not semantic markup. A stable left edge wins
    /// for ordinary ragged prose; center/right are selected only when their
    /// anchor is stable and both competing anchors are not.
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

    /// Remove blocks that significantly overlap with other blocks.
    ///
    /// Some PDFs have duplicate text (e.g., OCR layer + visible text), which
    /// causes overlapping translations. This keeps only the block with more text
    /// when two blocks overlap significantly.
    fn deduplicate_overlapping_blocks(mut blocks: Vec<TextBlock>) -> Vec<TextBlock> {
        if blocks.len() < 2 {
            return blocks;
        }

        // Sort by y0, then by text length descending (prefer longer/more complete blocks)
        blocks.sort_by(|a, b| {
            a.bbox
                .y0
                .partial_cmp(&b.bbox.y0)
                .unwrap_or(std::cmp::Ordering::Equal)
                .then_with(|| b.text.len().cmp(&a.text.len()))
        });

        let mut result: Vec<TextBlock> = Vec::with_capacity(blocks.len());

        for block in blocks {
            // Check if this block overlaps significantly with any already-kept block
            let dominated = result.iter().any(|kept| {
                Self::overlaps_significantly(block.bbox, kept.bbox, SIGNIFICANT_OVERLAP_RATIO)
            });

            if !dominated {
                result.push(block);
            }
        }

        result
    }

    /// Merge adjacent blocks where one ends with a hyphen and the next continues the word.
    /// This handles cases where MuPDF splits hyphenated words across different blocks.
    fn merge_hyphenated_blocks(mut blocks: Vec<TextBlock>) -> Vec<TextBlock> {
        if blocks.len() < 2 {
            return blocks;
        }

        // Sort blocks by vertical position (top to bottom in page coordinates)
        // In MuPDF coords, smaller y0 = higher on page
        blocks.sort_by(|a, b| {
            a.bbox
                .y0
                .partial_cmp(&b.bbox.y0)
                .unwrap_or(std::cmp::Ordering::Equal)
        });

        let mut merged: Vec<TextBlock> = Vec::with_capacity(blocks.len());
        let mut i = 0;

        while i < blocks.len() {
            let mut current = blocks[i].clone();

            // Look ahead and merge any continuation blocks
            while i + 1 < blocks.len() {
                let next = &blocks[i + 1];

                // Calculate vertical gap - use absolute value to handle overlapping blocks
                let vertical_gap = (next.bbox.y0 - current.bbox.y1).abs();
                let avg_height = f32::midpoint(current.bbox.height(), next.bbox.height());
                // Be more generous with vertical distance - allow up to 3x line height
                let close_vertically = vertical_gap < avg_height * 3.0;
                // Adjacent blocks in a different column can be equally close
                // vertically; never join across a column boundary.
                let overlaps_horizontally =
                    current.bbox.x0 < next.bbox.x1 && next.bbox.x0 < current.bbox.x1;

                // Merge only plausible same-column continuations: the current
                // block ends with a genuine line-break hyphen (next line
                // starts with an ASCII lowercase letter and the preceding
                // word is at least five chars), and the next block is not a
                // list item. Real hyphens ("King-" + "Lear", "1980-" +
                // "1990") are preserved.
                let should_merge = Self::is_hyphenation_break(&current.text, &next.text)
                    && !Self::looks_like_list_item(&next.text)
                    && close_vertically
                    && overlaps_horizontally;

                if should_merge {
                    // Merge: remove trailing whitespace and hyphen, then join
                    let trimmed = current.text.trim_end();
                    let without_hyphen = trimmed.strip_suffix('-').unwrap_or(trimmed);
                    current.text = format!("{}{}", without_hyphen, next.text.trim_start());

                    // Expand bounding box
                    current.bbox = BoundingBox {
                        x0: current.bbox.x0.min(next.bbox.x0),
                        y0: current.bbox.y0.min(next.bbox.y0),
                        x1: current.bbox.x1.max(next.bbox.x1),
                        y1: current.bbox.y1.max(next.bbox.y1),
                    };

                    // Update line count and use smaller font size
                    current.line_count += next.line_count;
                    current.font_size = current.font_size.min(next.font_size);
                    current.line_bboxes.extend_from_slice(&next.line_bboxes);
                    current.alignment =
                        Self::infer_alignment(&current.line_bboxes, current.font_size, None);

                    i += 1; // Skip the merged block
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

#[cfg(test)]
#[allow(clippy::float_cmp)]
mod tests {
    use super::*;

    fn block(text: &str, bbox: BoundingBox) -> TextBlock {
        TextBlock {
            text: text.to_string(),
            bbox,
            font_size: 12.0,
            line_count: 1,
            line_bboxes: vec![bbox],
            alignment: TextAlignment::Left,
            line_structure: SourceLineStructure::Visual,
        }
    }

    #[test]
    fn hyphenated_blocks_merge_only_within_the_same_column() {
        let left = block("inter-", BoundingBox::new(40.0, 100.0, 140.0, 115.0));
        let other_column = block("esting", BoundingBox::new(240.0, 116.0, 290.0, 131.0));

        let separate =
            TextExtractor::<'static>::merge_hyphenated_blocks(vec![left.clone(), other_column]);
        assert_eq!(separate.len(), 2);
        assert_eq!(separate[0].text, "inter-");
        assert_eq!(separate[0].bbox.x1, 140.0);

        let continuation = block("esting", BoundingBox::new(40.0, 116.0, 90.0, 131.0));
        let merged = TextExtractor::<'static>::merge_hyphenated_blocks(vec![left, continuation]);
        assert_eq!(merged.len(), 1);
        assert_eq!(merged[0].text, "interesting");
        assert_eq!(merged[0].bbox.x0, 40.0);
        assert_eq!(merged[0].bbox.x1, 140.0);
    }

    #[test]
    fn dehyphenation_joins_only_genuine_lowercase_hyphen_breaks() {
        let join = |lines: &[&str]| {
            let owned = lines
                .iter()
                .map(|line| (*line).to_string())
                .collect::<Vec<_>>();
            TextExtractor::<'static>::join_extracted_lines(&owned, true, true)
        };
        // Genuine line-break hyphenation still joins.
        assert_eq!(join(&["univer-", "sity"]), "university");
        // Real hyphens survive: next line starts with an uppercase letter.
        assert_eq!(join(&["King-", "Lear"]), "King-\nLear");
        // Real hyphens survive: next line starts with a digit.
        assert_eq!(join(&["1980-", "1990"]), "1980-\n1990");
        // Real hyphens survive: the preceding word is too short to be a
        // deliberate line-break split.
        assert_eq!(join(&["a-", "way"]), "a-\nway");
        // The last line never pops (there is no continuation).
        assert_eq!(join(&["trailing-"]), "trailing-");
    }

    #[test]
    fn dehyphenation_joins_slices_with_lookahead() {
        let join = |lines: &[&str]| {
            TextExtractor::<'static>::join_extracted_line_slices(lines.iter().copied(), false, true)
        };
        assert_eq!(join(&["inter-", "esting"]), "interesting");
        assert_eq!(join(&["1980-", "1990"]), "1980- 1990");
        assert_eq!(
            join(&["self-", "contained", "units"]),
            "selfcontained units"
        );
        assert_eq!(join(&["work-", "In", "progress"]), "work- In progress");
    }

    #[test]
    fn hyphenated_block_merge_preserves_real_hyphens() {
        let stack = |texts: &[&str]| {
            TextExtractor::<'static>::merge_hyphenated_blocks(
                texts
                    .iter()
                    .enumerate()
                    .map(|(index, text)| {
                        #[allow(clippy::cast_precision_loss)]
                        let y0 = (index as f32).mul_add(16.0, 184.0);
                        block(text, BoundingBox::new(40.0, y0, 160.0, y0 + 12.0))
                    })
                    .collect(),
            )
        };
        // Uppercase continuation: real hyphen, kept separate.
        let kept = stack(&["King-", "Lear"]);
        assert_eq!(kept.len(), 2);
        assert_eq!(kept[0].text, "King-");
        // Digit continuation: real hyphen, kept separate.
        let kept = stack(&["1980-", "1990"]);
        assert_eq!(kept.len(), 2);
        assert_eq!(kept[0].text, "1980-");
        // Too-short preceding word: kept separate.
        let kept = stack(&["a-", "way"]);
        assert_eq!(kept.len(), 2);
        // List items are never swallowed as hyphen continuations.
        let kept = stack(&["inter-", "1. item"]);
        assert_eq!(kept.len(), 2);
    }
}

#[cfg(test)]
mod alignment_tests {
    use super::*;

    #[test]
    fn infers_clear_alignment_without_reclassifying_ragged_prose() {
        let left = [
            BoundingBox::new(40.0, 0.0, 220.0, 12.0),
            BoundingBox::new(40.5, 14.0, 180.0, 26.0),
            BoundingBox::new(39.5, 28.0, 205.0, 40.0),
        ];
        let centered = [
            BoundingBox::new(70.0, 0.0, 170.0, 12.0),
            BoundingBox::new(50.0, 14.0, 190.0, 26.0),
            BoundingBox::new(80.0, 28.0, 160.0, 40.0),
        ];
        let right = [
            BoundingBox::new(80.0, 0.0, 220.0, 12.0),
            BoundingBox::new(110.0, 14.0, 220.5, 26.0),
            BoundingBox::new(60.0, 28.0, 219.5, 40.0),
        ];

        assert_eq!(
            TextExtractor::<'static>::infer_alignment(&left, 12.0, None),
            TextAlignment::Left
        );
        assert_eq!(
            TextExtractor::<'static>::infer_alignment(&centered, 12.0, None),
            TextAlignment::Center
        );
        assert_eq!(
            TextExtractor::<'static>::infer_alignment(&right, 12.0, None),
            TextAlignment::Right
        );

        let page = BoundingBox::new(0.0, 0.0, 300.0, 400.0);
        assert_eq!(
            TextExtractor::<'static>::infer_alignment(
                &[BoundingBox::new(90.0, 20.0, 210.0, 40.0)],
                16.0,
                Some(page),
            ),
            TextAlignment::Center
        );
        assert_eq!(
            TextExtractor::<'static>::infer_alignment(
                &[BoundingBox::new(30.0, 20.0, 150.0, 40.0)],
                16.0,
                Some(page),
            ),
            TextAlignment::Left
        );
    }
    #[test]
    fn semantic_line_detection_keeps_verse_but_reflows_visual_prose_wraps() {
        let prose = vec![
            "This paragraph wraps at the available column width".to_string(),
            "and continues with the same stable left edge".to_string(),
            "before ending on a shorter final visual line.".to_string(),
        ];
        let prose_boxes = [
            BoundingBox::new(40.0, 0.0, 250.0, 12.0),
            BoundingBox::new(40.0, 14.0, 245.0, 26.0),
            BoundingBox::new(40.0, 28.0, 175.0, 40.0),
        ];
        assert!(!TextExtractor::<'static>::has_semantic_line_structure(
            &prose,
            &prose_boxes,
            TextAlignment::Left,
            12.0,
        ));
        assert_eq!(
            TextExtractor::<'static>::join_extracted_lines(&prose, false, false),
            prose.join(" ")
        );

        let verse = vec![
            "A cricket sang".to_string(),
            "all summer long".to_string(),
            "then winter came".to_string(),
            "with empty hands".to_string(),
        ];
        let verse_boxes = [
            BoundingBox::new(42.0, 0.0, 128.0, 12.0),
            BoundingBox::new(58.0, 18.0, 152.0, 30.0),
            BoundingBox::new(47.0, 38.0, 139.0, 50.0),
            BoundingBox::new(67.0, 61.0, 150.0, 73.0),
        ];
        assert!(TextExtractor::<'static>::has_semantic_line_structure(
            &verse,
            &verse_boxes,
            TextAlignment::Left,
            12.0,
        ));
        assert_eq!(
            TextExtractor::<'static>::join_extracted_lines(&verse, true, false),
            verse.join("\n")
        );
    }

    #[test]
    fn centered_and_right_prose_is_not_promoted_to_verse() {
        let prose = vec![
            "The committee convened at dawn to review the lengthy budget proposal".to_string(),
            "and spent the entire morning debating the allocation of scarce funds".to_string(),
            "before adjourning for a working lunch at the staff cafeteria".to_string(),
            "so the afternoon could be given to the remaining agenda items".to_string(),
        ];
        // Center-aligned prose: long variable-length lines, scattered left
        // edges. Full prose lines measure ~30+ em at the estimated font size.
        let centered = [
            BoundingBox::new(10.0, 0.0, 430.0, 12.0),
            BoundingBox::new(25.0, 14.0, 415.0, 26.0),
            BoundingBox::new(40.0, 28.0, 400.0, 40.0),
            BoundingBox::new(55.0, 42.0, 385.0, 54.0),
        ];
        assert!(!TextExtractor::<'static>::has_semantic_line_structure(
            &prose,
            &centered,
            TextAlignment::Center,
            12.0,
        ));
        // Right-aligned prose: every left edge is distinct (lacking a
        // consistent left edge), so even short lines must not promote.
        let right = [
            BoundingBox::new(40.0, 0.0, 240.0, 12.0),
            BoundingBox::new(60.0, 14.0, 240.0, 26.0),
            BoundingBox::new(80.0, 28.0, 240.0, 40.0),
            BoundingBox::new(100.0, 42.0, 240.0, 54.0),
        ];
        assert!(!TextExtractor::<'static>::has_semantic_line_structure(
            &prose,
            &right,
            TextAlignment::Right,
            12.0,
        ));
    }

    #[test]
    fn centered_short_verse_with_consistent_anchors_still_promotes() {
        let verse = vec![
            "A cricket sang".to_string(),
            "all summer long".to_string(),
            "then winter came".to_string(),
            "with empty hands".to_string(),
        ];
        // Short centered lines (well under 24 em on average) that share
        // left-edge anchors in pairs, like a recovered stanza.
        let boxes = [
            BoundingBox::new(75.0, 0.0, 165.0, 12.0),
            BoundingBox::new(90.0, 14.0, 150.0, 26.0),
            BoundingBox::new(75.0, 28.0, 165.0, 40.0),
            BoundingBox::new(90.0, 42.0, 150.0, 54.0),
        ];
        assert!(TextExtractor::<'static>::has_semantic_line_structure(
            &verse,
            &boxes,
            TextAlignment::Center,
            12.0,
        ));
    }

    #[test]
    fn adjacent_block_group_requires_four_short_blocks_for_semantic_verse() {
        let make_block = |index: usize, x0: f32, y0: f32, width: f32, lines: usize| {
            let line_bboxes = (0..lines)
                .map(|line| {
                    #[allow(clippy::cast_precision_loss)]
                    let line_y = (line as f32).mul_add(12.0, y0);
                    BoundingBox::new(x0, line_y, x0 + width, line_y + 11.0)
                })
                .collect::<Vec<_>>();
            let bbox = BoundingBox::new(
                x0,
                y0,
                x0 + width,
                line_bboxes.last().map_or(y0 + 11.0, |line| line.y1),
            );
            TextBlock {
                text: (0..lines)
                    .map(|line| format!("source block {index}, line {line}"))
                    .collect::<Vec<_>>()
                    .join("\n"),
                bbox,
                font_size: 13.0,
                line_count: lines,
                line_bboxes,
                alignment: TextAlignment::Left,
                line_structure: SourceLineStructure::Visual,
            }
        };

        let mut prose = vec![
            make_block(0, 60.0, 20.0, 80.0, 1),
            make_block(1, 80.0, 37.0, 40.0, 1),
            make_block(2, 50.0, 54.0, 100.0, 1),
        ];
        TextExtractor::<'static>::classify_semantic_block_groups(&mut prose);
        assert!(
            prose
                .iter()
                .all(|block| block.line_structure == SourceLineStructure::Visual),
            "three center-consistent prose blocks are not enough evidence"
        );

        let archive_profile = [
            (96.8, 416.8, 97.4, 1),
            (120.8, 431.3, 47.7, 1),
            (96.3, 446.0, 113.1, 2),
            (96.1, 475.9, 130.0, 2),
            (96.1, 502.2, 92.6, 1),
            (96.5, 519.4, 115.9, 1),
            (95.8, 536.0, 99.8, 1),
            (96.1, 551.8, 127.4, 1),
        ];
        let mut verse = std::iter::once(make_block(99, 96.0, 380.0, 100.0, 1))
            .chain(
                archive_profile
                    .into_iter()
                    .enumerate()
                    .map(|(index, (x0, y0, width, lines))| make_block(index, x0, y0, width, lines)),
            )
            .collect::<Vec<_>>();
        TextExtractor::<'static>::classify_semantic_block_groups(&mut verse);
        assert_eq!(
            verse[0].line_structure,
            SourceLineStructure::Visual,
            "the separated title must not be swept into the stanza"
        );
        assert!(
            verse[1..]
                .iter()
                .all(|block| block.line_structure == SourceLineStructure::Semantic),
            "the recovered eight-block, ten-line stanza is strong group evidence"
        );
        assert!(
            verse[1..]
                .iter()
                .filter(|block| block.line_count == 2)
                .all(|block| block.text.contains('\n')),
            "promoted two-line blocks must retain the line text used by translation"
        );
    }
    #[test]
    #[allow(clippy::expect_used)]
    fn ordinary_pdf_skips_low_level_parser_cache() {
        let document =
            PdfDocument::from_bytes(include_bytes!("../../tests/fixtures/test.pdf").to_vec())
                .expect("ordinary fixture opens");
        assert!(!document.lopdf_cache_initialized());
        TextExtractor::new(&document)
            .extract_page_blocks(0)
            .expect("ordinary extraction");
        assert!(
            !document.lopdf_cache_initialized(),
            "ordinary pages without project font resources must not initialize lopdf"
        );
    }

    #[test]
    fn actual_text_decoder_accepts_bom_utf16_and_rejects_malformed_payloads() {
        assert_eq!(
            TextExtractor::<'static>::decode_utf16_pdf_string(&[
                0xFE, 0xFF, 0x06, 0x45, 0x00, 0x20, 0x00, 0x41,
            ])
            .as_deref(),
            Some("م A")
        );
        assert_eq!(
            TextExtractor::<'static>::decode_utf16_pdf_string(&[
                0xFF, 0xFE, 0x45, 0x06, 0x20, 0x00, 0x41, 0x00,
            ])
            .as_deref(),
            Some("م A")
        );
        assert!(TextExtractor::<'static>::decode_utf16_pdf_string(b"plain").is_none());
        assert!(TextExtractor::<'static>::decode_utf16_pdf_string(&[0xFE, 0xFF, 0x06]).is_none());
        assert!(
            TextExtractor::<'static>::decode_utf16_pdf_string(&[0xFE, 0xFF, 0xD8, 0x00,]).is_none()
        );
    }
}
