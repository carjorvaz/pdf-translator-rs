use std::collections::HashMap;
use std::ops::Range;

use harfrust::{Language, Script as OpenTypeScript};
use unicode_bidi::{BidiInfo, Level};
use unicode_linebreak::linebreaks;
use unicode_script::{Script, UnicodeScript};
use unicode_segmentation::UnicodeSegmentation;

use super::font::{
    FontId, ScriptResolution, ShapingSession, parse_language, parse_open_type_script,
};
use crate::error::{Error, Result};

#[derive(Debug, Clone)]
pub(super) enum GlyphUnicode {
    None,
    Single(char),
    Multi(Box<str>),
}

impl GlyphUnicode {
    fn from_slice(s: &str) -> Self {
        let mut chars = s.chars();
        match (chars.next(), chars.next()) {
            (None, _) => Self::None,
            (Some(ch), None) => Self::Single(ch),
            (Some(_), Some(_)) => Self::Multi(s.into()),
        }
    }

    pub(super) fn with_str<R>(&self, f: impl FnOnce(Option<&str>) -> R) -> R {
        match self {
            Self::None => f(None),
            Self::Single(ch) => {
                let mut buf = [0_u8; 4];
                f(Some(ch.encode_utf8(&mut buf)))
            }
            Self::Multi(s) => f(Some(s)),
        }
    }

    pub(super) fn to_boxed_str(&self) -> Option<Box<str>> {
        self.with_str(|s| s.map(Box::<str>::from))
    }
}

impl PartialEq for GlyphUnicode {
    fn eq(&self, other: &Self) -> bool {
        self.with_str(|a| other.with_str(|b| a == b))
    }
}

impl Eq for GlyphUnicode {}

impl PartialOrd for GlyphUnicode {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for GlyphUnicode {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        self.with_str(|a| other.with_str(|b| a.cmp(&b)))
    }
}

#[derive(Debug, Clone)]
pub(super) struct PositionedGlyph {
    pub font_id: FontId,
    pub gid: u16,
    pub unicode: GlyphUnicode,
    pub x: f32,
    pub y: f32,
    pub x_advance: f32,
    pub y_advance: f32,
}

#[derive(Debug, Clone)]
pub struct PositionedLine {
    pub logical_text: String,
    pub(super) glyphs: Vec<PositionedGlyph>,
    pub width: f32,
    pub is_rtl: bool,
    pub ascent: f32,
    pub descent: f32,
}

#[derive(Debug, Clone)]
struct FontRun {
    range: Range<usize>,
    font_id: FontId,
    script: Script,
    ot_script: OpenTypeScript,
}

const PREFIX_BOUNDARY_MARGIN_LTR_WS: f32 = 0.12;
const PREFIX_BOUNDARY_MARGIN_LTR_TIGHT: f32 = 0.50;
const PREFIX_BOUNDARY_MARGIN_BIDI: f32 = 0.75;

#[derive(Debug, Clone, Copy)]
struct PreparedGrapheme {
    start: usize,
    end: usize,
    explicit_script: Option<Script>,
    para_script: Script,
    para_font_id: FontId,
    para_ot_script: OpenTypeScript,
}

#[derive(Debug, Clone, Copy)]
pub(super) struct LineUnitMetrics {
    pub unit_width: f32,
    pub ascent_ratio: f32,
    pub descent_ratio: f32,
    pub is_rtl: bool,
}

#[derive(Debug, Clone, Copy)]
pub(super) struct MeasuredLineSpan {
    paragraph_index: usize,
    start: usize,
    visible_end: usize,
    end: usize,
    append_cr: bool,
    append_nl: bool,
    ascent_ratio: f32,
    descent_ratio: f32,
}

#[derive(Debug, Clone)]
pub(super) struct MeasuredWrap {
    pub lines: Vec<MeasuredLineSpan>,
    pub first_ascent_ratio: f32,
    pub last_descent_ratio: f32,
    pub max_em_height: f32,
}

impl MeasuredWrap {
    pub(super) const fn line_count(&self) -> usize {
        self.lines.len()
    }
}

struct PreparedParagraph<'a> {
    text: &'a str,
    trailing_cr: bool,
    has_next_paragraph: bool,
    base_level: Option<Level>,
    is_pure_ltr: bool,
    breaks: Vec<usize>,
    single_font_run: Option<(FontId, Script, OpenTypeScript)>,
    para_runs: Vec<(Range<usize>, FontId)>,
    graphemes: Vec<PreparedGrapheme>,
    prefix_breaks: Option<Vec<f32>>,
    width_cache: HashMap<(usize, usize), LineUnitMetrics>,
}

pub(super) struct PreparedBlock<'a> {
    paragraphs: Vec<PreparedParagraph<'a>>,
    ot_lang: Option<Language>,
}

impl<'a> PreparedBlock<'a> {
    pub(super) fn new(
        text: &'a str,
        language: Option<&str>,
        session: &mut ShapingSession<'_>,
    ) -> Result<Self> {
        let ot_lang = parse_language(language);
        let raw_paragraphs: Vec<&'a str> = text.split('\n').collect();
        let total = raw_paragraphs.len();
        let mut paragraphs = Vec::with_capacity(total);

        for (index, raw_paragraph) in raw_paragraphs.iter().enumerate() {
            let trailing_cr = raw_paragraph.ends_with('\r');
            let paragraph = raw_paragraph.strip_suffix('\r').unwrap_or(raw_paragraph);
            let has_next_paragraph = index + 1 < total;
            paragraphs.push(PreparedParagraph::new(
                paragraph,
                trailing_cr,
                has_next_paragraph,
                session,
            )?);
        }

        Ok(Self {
            paragraphs,
            ot_lang,
        })
    }

    pub(super) fn measure_wrap(
        &mut self,
        max_width: f32,
        font_size: f32,
        session: &mut ShapingSession<'_>,
    ) -> Result<MeasuredWrap> {
        let max_unit_width = max_width / font_size;
        let ot_lang = self.ot_lang.as_ref();
        let mut lines = Vec::new();

        for (p_idx, paragraph) in self.paragraphs.iter_mut().enumerate() {
            let start_line_count = lines.len();
            if paragraph.text.is_empty() {
                lines.push(MeasuredLineSpan {
                    paragraph_index: p_idx,
                    start: 0,
                    visible_end: 0,
                    end: 0,
                    append_cr: false,
                    append_nl: false,
                    ascent_ratio: 1.0,
                    descent_ratio: 0.25,
                });
            } else {
                paragraph.wrap_measured(p_idx, max_unit_width, ot_lang, session, &mut lines)?;
            }
            if paragraph.has_next_paragraph
                && lines.len() > start_line_count
                && let Some(last) = lines.last_mut()
            {
                last.append_cr = paragraph.trailing_cr;
                last.append_nl = true;
            }
        }

        if lines.is_empty() {
            lines.push(MeasuredLineSpan {
                paragraph_index: 0,
                start: 0,
                visible_end: 0,
                end: 0,
                append_cr: false,
                append_nl: false,
                ascent_ratio: 1.0,
                descent_ratio: 0.25,
            });
        }

        let first_ascent_ratio = lines.first().map_or(1.0, |line| line.ascent_ratio);
        let last_descent_ratio = lines.last().map_or(0.0, |line| line.descent_ratio);
        let max_em_height = lines
            .iter()
            .map(|line| line.ascent_ratio + line.descent_ratio)
            .fold(0.0_f32, f32::max);

        Ok(MeasuredWrap {
            lines,
            first_ascent_ratio,
            last_descent_ratio,
            max_em_height,
        })
    }

    pub(super) fn materialize(
        &self,
        wrap: &MeasuredWrap,
        font_size: f32,
        session: &mut ShapingSession<'_>,
    ) -> Result<Vec<PositionedLine>> {
        let ot_lang = self.ot_lang.as_ref();
        let mut out = Vec::with_capacity(wrap.lines.len());
        for span in &wrap.lines {
            let paragraph = &self.paragraphs[span.paragraph_index];
            let visible = &paragraph.text[span.start..span.visible_end];
            let mut shaped = shape_line_prepared(
                paragraph,
                span.start,
                span.visible_end,
                visible,
                font_size,
                ot_lang,
                session,
            )?;
            let logical_slice = &paragraph.text[span.start..span.end];
            let extra = usize::from(span.append_cr) + usize::from(span.append_nl);
            let mut logical = String::with_capacity(logical_slice.len() + extra);
            logical.push_str(logical_slice);
            if span.append_cr {
                logical.push('\r');
            }
            if span.append_nl {
                logical.push('\n');
            }
            shaped.logical_text = logical;
            out.push(shaped);
        }
        Ok(out)
    }
}

impl<'a> PreparedParagraph<'a> {
    fn new(
        text: &'a str,
        trailing_cr: bool,
        has_next_paragraph: bool,
        session: &mut ShapingSession<'_>,
    ) -> Result<Self> {
        if text.is_empty() {
            return Ok(Self {
                text,
                trailing_cr,
                has_next_paragraph,
                base_level: None,
                is_pure_ltr: true,
                breaks: Vec::new(),
                single_font_run: None,
                para_runs: Vec::new(),
                graphemes: Vec::new(),
                prefix_breaks: None,
                width_cache: HashMap::new(),
            });
        }

        let is_pure_ltr = text.is_ascii() || text.chars().all(is_guaranteed_ltr_safe);
        let base_level = if is_pure_ltr {
            Some(Level::ltr())
        } else {
            let paragraph_bidi = BidiInfo::new(text, None);
            paragraph_bidi
                .paragraphs
                .first()
                .map(|paragraph| paragraph.level)
        };
        let breaks: Vec<usize> = linebreaks(text).map(|(index, _)| index).collect();
        let (single_font_run, para_runs, graphemes) = analyze_paragraph_fonts(text, session)?;

        Ok(Self {
            text,
            trailing_cr,
            has_next_paragraph,
            base_level,
            is_pure_ltr,
            breaks,
            single_font_run,
            para_runs,
            graphemes,
            prefix_breaks: None,
            width_cache: HashMap::new(),
        })
    }

    fn ensure_prefix_breaks(
        &mut self,
        ot_lang: Option<&Language>,
        session: &mut ShapingSession<'_>,
    ) -> Result<()> {
        if self.prefix_breaks.is_none() {
            let mut scratch = Vec::new();
            let prefix = build_prefix_estimates(
                self.text,
                self.base_level,
                self.is_pure_ltr,
                self.single_font_run,
                &self.graphemes,
                ot_lang,
                session,
                &mut scratch,
            )?;
            self.prefix_breaks = Some(prefix);
        }
        Ok(())
    }

    fn estimate_unit_width(&self, start: usize, end: usize) -> f32 {
        let Some(prefix) = &self.prefix_breaks else {
            return 0.0;
        };
        if start >= end || prefix.is_empty() {
            return 0.0;
        }
        let s_val = lookup_prefix(prefix, start);
        let e_val = lookup_prefix(prefix, end);
        (e_val - s_val).max(0.0)
    }

    fn measure_span(
        &mut self,
        start: usize,
        visible_end: usize,
        ot_lang: Option<&Language>,
        session: &mut ShapingSession<'_>,
    ) -> Result<LineUnitMetrics> {
        if start >= visible_end {
            return Ok(LineUnitMetrics {
                unit_width: 0.0,
                ascent_ratio: 1.0,
                descent_ratio: 0.25,
                is_rtl: self.base_level.is_some_and(|level| level.is_rtl()),
            });
        }
        if let Some(&cached) = self.width_cache.get(&(start, visible_end)) {
            return Ok(cached);
        }
        let metrics = compute_span_unit_metrics(
            self.text,
            start,
            visible_end,
            self.base_level,
            self.is_pure_ltr,
            self.single_font_run,
            &self.graphemes,
            ot_lang,
            session,
        )?;
        self.width_cache.insert((start, visible_end), metrics);
        Ok(metrics)
    }

    fn wrap_measured(
        &mut self,
        paragraph_index: usize,
        max_unit_width: f32,
        ot_lang: Option<&Language>,
        session: &mut ShapingSession<'_>,
        output: &mut Vec<MeasuredLineSpan>,
    ) -> Result<()> {
        let mut start = 0;
        let mut break_cursor = 0;

        while start < self.text.len() {
            while break_cursor < self.breaks.len() && self.breaks[break_cursor] <= start {
                break_cursor += 1;
            }

            let (end, visible_end, metrics) = if break_cursor >= self.breaks.len() {
                self.emergency_grapheme_break_measured(start, max_unit_width, ot_lang, session)?
            } else {
                self.find_fitting_break_measured(
                    start,
                    break_cursor,
                    max_unit_width,
                    ot_lang,
                    session,
                )?
            };

            output.push(MeasuredLineSpan {
                paragraph_index,
                start,
                visible_end,
                end,
                append_cr: false,
                append_nl: false,
                ascent_ratio: metrics.ascent_ratio,
                descent_ratio: metrics.descent_ratio,
            });
            start = end;
        }
        Ok(())
    }

    fn is_ws_boundary(&self, start: usize, vis: usize) -> bool {
        (start == 0 || self.text[..start].ends_with(char::is_whitespace))
            && (vis == self.text.len() || self.text[vis..].starts_with(char::is_whitespace))
    }

    fn prefix_margin_for(&self, start: usize, vis: usize) -> Option<f32> {
        let ws = self.is_ws_boundary(start, vis);
        if self.is_pure_ltr && self.single_font_run.is_some() {
            Some(if ws {
                PREFIX_BOUNDARY_MARGIN_LTR_WS
            } else {
                PREFIX_BOUNDARY_MARGIN_LTR_TIGHT
            })
        } else if ws {
            Some(PREFIX_BOUNDARY_MARGIN_BIDI)
        } else {
            None
        }
    }

    fn estimated_line_metrics(
        &self,
        start: usize,
        vis: usize,
        est_width: f32,
        session: &ShapingSession<'_>,
    ) -> LineUnitMetrics {
        let is_rtl = self.base_level.is_some_and(|level| level.is_rtl());
        if start >= vis {
            return LineUnitMetrics {
                unit_width: 0.0,
                ascent_ratio: 1.0,
                descent_ratio: 0.25,
                is_rtl,
            };
        }
        if let Some((font_id, _, _)) = self.single_font_run {
            let font = session.face(font_id);
            let inv_upem = 1.0 / f32::from(font.units_per_em());
            return LineUnitMetrics {
                unit_width: est_width,
                ascent_ratio: f32::from(font.ascender()) * inv_upem,
                descent_ratio: -f32::from(font.descender()) * inv_upem,
                is_rtl,
            };
        }
        let mut ascent_ratio = 0.0_f32;
        let mut descent_ratio = 0.0_f32;
        for (range, font_id) in &self.para_runs {
            if range.end <= start {
                continue;
            }
            if range.start >= vis {
                break;
            }
            let font = session.face(*font_id);
            let inv_upem = 1.0 / f32::from(font.units_per_em());
            ascent_ratio = ascent_ratio.max(f32::from(font.ascender()) * inv_upem);
            descent_ratio = descent_ratio.max(-f32::from(font.descender()) * inv_upem);
        }
        LineUnitMetrics {
            unit_width: est_width,
            ascent_ratio,
            descent_ratio,
            is_rtl,
        }
    }

    fn find_fitting_break_measured(
        &mut self,
        start: usize,
        break_cursor: usize,
        max_unit_width: f32,
        ot_lang: Option<&Language>,
        session: &mut ShapingSession<'_>,
    ) -> Result<(usize, usize, LineUnitMetrics)> {
        let cand_len = self.breaks.len() - break_cursor;
        let last_idx = cand_len - 1;

        let last_end = self.breaks[break_cursor + last_idx];
        let last_visible = trim_trailing_whitespace(self.text, start, last_end);
        let last_margin = self.prefix_margin_for(start, last_visible);
        if self.prefix_breaks.is_some()
            && let Some(margin) = last_margin
        {
            let est = self.estimate_unit_width(start, last_visible);
            if est <= max_unit_width - margin {
                return Ok((
                    last_end,
                    last_visible,
                    self.estimated_line_metrics(start, last_visible, est, session),
                ));
            }
        }
        let try_full_remainder = if self.prefix_breaks.is_some() {
            let guard = last_margin.unwrap_or(PREFIX_BOUNDARY_MARGIN_BIDI);
            cand_len <= 16
                || self.estimate_unit_width(start, last_visible) <= max_unit_width + guard
        } else {
            cand_len <= 16
        };
        if try_full_remainder {
            let m = self.measure_span(start, last_visible, ot_lang, session)?;
            if m.unit_width <= max_unit_width || (cand_len == 1 && start == last_visible) {
                return Ok((last_end, last_visible, m));
            }
        }

        self.ensure_prefix_breaks(ot_lang, session)?;

        let est_idx = {
            let mut lo = 0_usize;
            let mut hi = cand_len;
            while lo + 1 < hi {
                let mid = lo + (hi - lo) / 2;
                let end = self.breaks[break_cursor + mid];
                let vis = trim_trailing_whitespace(self.text, start, end);
                if self.estimate_unit_width(start, vis) <= max_unit_width {
                    lo = mid;
                } else {
                    hi = mid;
                }
            }
            lo
        };

        // When the estimated break and its successor sit strictly outside the
        // boundary shaping margin, exact line break choice is already determined.
        let est_end_fast = self.breaks[break_cursor + est_idx];
        let est_vis_fast = trim_trailing_whitespace(self.text, start, est_end_fast);
        let est_w_fast = self.estimate_unit_width(start, est_vis_fast);
        if let Some(est_margin) = self.prefix_margin_for(start, est_vis_fast)
            && est_w_fast <= max_unit_width - est_margin
        {
            if est_idx == last_idx {
                return Ok((
                    est_end_fast,
                    est_vis_fast,
                    self.estimated_line_metrics(start, est_vis_fast, est_w_fast, session),
                ));
            }
            let next_end = self.breaks[break_cursor + est_idx + 1];
            let next_vis = trim_trailing_whitespace(self.text, start, next_end);
            if let Some(next_margin) = self.prefix_margin_for(start, next_vis)
                && self.estimate_unit_width(start, next_vis) > max_unit_width + next_margin
            {
                return Ok((
                    est_end_fast,
                    est_vis_fast,
                    self.estimated_line_metrics(start, est_vis_fast, est_w_fast, session),
                ));
            }
        }

        let probe_at =
            |this: &mut Self, idx: usize, allow_empty: bool, session: &mut ShapingSession<'_>| {
                let end = this.breaks[break_cursor + idx];
                let vis = trim_trailing_whitespace(this.text, start, end);
                let metrics = this.measure_span(start, vis, ot_lang, session)?;
                let fits = (allow_empty && start == vis) || metrics.unit_width <= max_unit_width;
                Ok::<_, Error>((fits, end, vis, metrics))
            };

        let (est_fits, est_end, est_vis, est_metrics) =
            probe_at(self, est_idx, est_idx == 0, session)?;

        let (mut lo, mut hi, mut lo_result) = if est_fits {
            if est_idx == last_idx {
                return Ok((est_end, est_vis, est_metrics));
            }
            let next_idx = est_idx + 1;
            let (next_fits, next_end, next_vis, next_metrics) =
                probe_at(self, next_idx, false, session)?;
            if !next_fits {
                return Ok((est_end, est_vis, est_metrics));
            }
            if next_idx == last_idx {
                return Ok((next_end, next_vis, next_metrics));
            }
            let mut low = next_idx;
            let mut low_res = (next_end, next_vis, next_metrics);
            let mut high = cand_len;
            let mut step = 1_usize;
            while low + step < cand_len {
                let probe = low + step;
                let (fits, end, vis, metrics) = probe_at(self, probe, false, session)?;
                if fits {
                    low = probe;
                    low_res = (end, vis, metrics);
                    step = step.saturating_mul(2);
                } else {
                    high = probe;
                    break;
                }
            }
            if high == cand_len && low < last_idx {
                let (fits, end, vis, metrics) = probe_at(self, last_idx, false, session)?;
                if fits {
                    return Ok((end, vis, metrics));
                }
                high = last_idx;
            }
            (low, high, low_res)
        } else {
            if est_idx == 0 {
                return self.emergency_grapheme_break_measured(
                    start,
                    max_unit_width,
                    ot_lang,
                    session,
                );
            }
            let prev_idx = est_idx - 1;
            let (prev_fits, prev_end, prev_vis, prev_metrics) =
                probe_at(self, prev_idx, prev_idx == 0, session)?;
            if prev_fits {
                return Ok((prev_end, prev_vis, prev_metrics));
            }
            let mut high = prev_idx;
            let mut low = 0_usize;
            let mut low_res: Option<(usize, usize, LineUnitMetrics)> = None;
            let mut step = 1_usize;
            while step <= high {
                let probe = high - step;
                let (fits, end, vis, metrics) = probe_at(self, probe, probe == 0, session)?;
                if fits {
                    low = probe;
                    low_res = Some((end, vis, metrics));
                    break;
                }
                high = probe;
                step = step.saturating_mul(2);
            }
            let resolved_low = if let Some(found) = low_res {
                found
            } else {
                if high == 0 {
                    return self.emergency_grapheme_break_measured(
                        start,
                        max_unit_width,
                        ot_lang,
                        session,
                    );
                }
                let (fits, end, vis, metrics) = probe_at(self, 0, true, session)?;
                if !fits {
                    return self.emergency_grapheme_break_measured(
                        start,
                        max_unit_width,
                        ot_lang,
                        session,
                    );
                }
                low = 0;
                (end, vis, metrics)
            };
            (low, high, resolved_low)
        };

        while lo + 1 < hi {
            let mid = lo + (hi - lo) / 2;
            let (fits, end, vis, metrics) = probe_at(self, mid, false, session)?;
            if fits {
                lo = mid;
                lo_result = (end, vis, metrics);
            } else {
                hi = mid;
            }
        }

        Ok(lo_result)
    }

    fn emergency_grapheme_break_measured(
        &mut self,
        start: usize,
        max_unit_width: f32,
        ot_lang: Option<&Language>,
        session: &mut ShapingSession<'_>,
    ) -> Result<(usize, usize, LineUnitMetrics)> {
        let ends: Vec<usize> = self.text[start..]
            .grapheme_indices(true)
            .map(|(relative, grapheme)| start + relative + grapheme.len())
            .collect();
        if ends.is_empty() {
            return Err(Error::PdfOverlay(
                "unable to break translated text".to_string(),
            ));
        }

        let first = self.measure_span(start, ends[0], ot_lang, session)?;
        if ends.len() == 1 || first.unit_width > max_unit_width {
            return Ok((ends[0], ends[0], first));
        }

        let mut lo = 0_usize;
        let mut lo_metrics = first;
        let mut step = 1_usize;
        let mut hi = ends.len();

        while lo + step < ends.len() {
            let probe = lo + step;
            let metrics = self.measure_span(start, ends[probe], ot_lang, session)?;
            if metrics.unit_width <= max_unit_width {
                lo = probe;
                lo_metrics = metrics;
                step = step.saturating_mul(2);
            } else {
                hi = probe;
                break;
            }
        }

        if hi == ends.len() && lo + 1 < ends.len() {
            let last_idx = ends.len() - 1;
            let metrics = self.measure_span(start, ends[last_idx], ot_lang, session)?;
            if metrics.unit_width <= max_unit_width {
                return Ok((ends[last_idx], ends[last_idx], metrics));
            }
            hi = last_idx;
        }

        while lo + 1 < hi {
            let mid = lo + (hi - lo) / 2;
            let metrics = self.measure_span(start, ends[mid], ot_lang, session)?;
            if metrics.unit_width <= max_unit_width {
                lo = mid;
                lo_metrics = metrics;
            } else {
                hi = mid;
            }
        }

        Ok((ends[lo], ends[lo], lo_metrics))
    }
}

pub(super) fn measure_single_line_metrics(
    text: &str,
    language: Option<&str>,
    session: &mut ShapingSession<'_>,
) -> Result<LineUnitMetrics> {
    if text.is_empty() {
        return Ok(LineUnitMetrics {
            unit_width: 0.0,
            ascent_ratio: 1.0,
            descent_ratio: 0.25,
            is_rtl: false,
        });
    }
    let ot_lang = parse_language(language);
    let is_pure_ltr = text.is_ascii() || text.chars().all(is_guaranteed_ltr_safe);
    let base_level = if is_pure_ltr {
        Some(Level::ltr())
    } else {
        let bidi = BidiInfo::new(text, None);
        bidi.paragraphs.first().map(|p| p.level)
    };
    let (single_font_run, _, graphemes) = analyze_paragraph_fonts(text, session)?;
    compute_span_unit_metrics(
        text,
        0,
        text.len(),
        base_level,
        is_pure_ltr,
        single_font_run,
        &graphemes,
        ot_lang.as_ref(),
        session,
    )
}

pub(super) fn shape_single_line(
    text: &str,
    font_size: f32,
    language: Option<&str>,
    session: &mut ShapingSession<'_>,
) -> Result<PositionedLine> {
    if text.is_empty() {
        return Ok(PositionedLine {
            logical_text: String::new(),
            glyphs: Vec::new(),
            width: 0.0,
            is_rtl: false,
            ascent: font_size,
            descent: font_size * 0.25,
        });
    }
    let ot_lang = parse_language(language);
    let is_pure_ltr = text.is_ascii() || text.chars().all(is_guaranteed_ltr_safe);
    let base_level = if is_pure_ltr {
        Some(Level::ltr())
    } else {
        let bidi = BidiInfo::new(text, None);
        bidi.paragraphs.first().map(|p| p.level)
    };
    let (single_font_run, _, graphemes) = analyze_paragraph_fonts(text, session)?;
    shape_line_from_parts(
        text,
        0,
        text.len(),
        base_level,
        is_pure_ltr,
        single_font_run,
        &graphemes,
        font_size,
        ot_lang.as_ref(),
        session,
    )
}

#[allow(clippy::type_complexity)]
fn analyze_paragraph_fonts(
    text: &str,
    session: &mut ShapingSession<'_>,
) -> Result<(
    Option<(FontId, Script, OpenTypeScript)>,
    Vec<(Range<usize>, FontId)>,
    Vec<PreparedGrapheme>,
)> {
    if text.is_ascii() && !text.is_empty() {
        let alpha_pos = text.bytes().position(|b| b.is_ascii_alphabetic());
        let (script, resolution, probe) = alpha_pos.map_or_else(
            || (Script::Common, ScriptResolution::Inherited, &text[..1]),
            |pos| (Script::Latin, ScriptResolution::Explicit, &text[pos..=pos]),
        );
        if let Ok(font_id) = session.select_font(probe, script, resolution)
            && session.face(font_id).covers_ascii_str(text)
        {
            let ot_script = parse_open_type_script(script)?;
            return Ok((Some((font_id, script, ot_script)), Vec::new(), Vec::new()));
        }
    }

    let mut raw_graphemes: Vec<(usize, usize, Option<Script>)> = Vec::new();
    let mut first_explicit_script: Option<Script> = None;

    for (start, grapheme) in text.grapheme_indices(true) {
        let explicit_script = grapheme
            .chars()
            .map(|ch| ch.script())
            .find(|script| is_explicit_script(*script));
        if first_explicit_script.is_none() {
            first_explicit_script = explicit_script;
        }
        raw_graphemes.push((start, start + grapheme.len(), explicit_script));
    }

    let mut inherited = first_explicit_script.unwrap_or(Script::Common);
    let mut single_candidate: Option<(FontId, Script, OpenTypeScript)> = None;
    let mut is_uniform = true;
    let mut graphemes = Vec::with_capacity(raw_graphemes.len());
    let mut para_runs: Vec<(Range<usize>, FontId)> = Vec::new();
    let mut last_ot: Option<(Script, OpenTypeScript)> = None;

    for (start, end, explicit_script) in raw_graphemes {
        if let Some(script) = explicit_script {
            inherited = script;
        }
        let script = explicit_script.unwrap_or(inherited);
        let resolution = if explicit_script.is_some() {
            ScriptResolution::Explicit
        } else {
            ScriptResolution::Inherited
        };
        let font_id = session.select_font(&text[start..end], script, resolution)?;
        let ot_script = match last_ot {
            Some((prev_script, prev_ot)) if prev_script == script => prev_ot,
            _ => {
                let parsed = parse_open_type_script(script)?;
                last_ot = Some((script, parsed));
                parsed
            }
        };
        match single_candidate {
            None => single_candidate = Some((font_id, script, ot_script)),
            Some((prev_font, prev_script, _)) => {
                if prev_font != font_id || prev_script != script {
                    is_uniform = false;
                }
            }
        }
        if let Some((last_range, last_font)) = para_runs.last_mut()
            && *last_font == font_id
            && last_range.end == start
        {
            last_range.end = end;
        } else {
            para_runs.push((start..end, font_id));
        }
        graphemes.push(PreparedGrapheme {
            start,
            end,
            explicit_script,
            para_script: script,
            para_font_id: font_id,
            para_ot_script: ot_script,
        });
    }

    if is_uniform && let Some(single) = single_candidate {
        return Ok((Some(single), Vec::new(), Vec::new()));
    }

    Ok((None, para_runs, graphemes))
}

#[allow(clippy::cast_precision_loss, clippy::too_many_arguments)]
fn build_prefix_estimates(
    text: &str,
    base_level: Option<Level>,
    is_pure_ltr: bool,
    single_font_run: Option<(FontId, Script, OpenTypeScript)>,
    graphemes: &[PreparedGrapheme],
    ot_lang: Option<&Language>,
    session: &mut ShapingSession<'_>,
    cluster_scratch: &mut Vec<(usize, i32)>,
) -> Result<Vec<f32>> {
    let mut byte_advances = vec![0.0_f32; text.len() + 1];

    if is_pure_ltr {
        let runs = resolve_font_runs(text, 0..text.len(), single_font_run, graphemes, session)?;
        for font_run in runs {
            let run_text = &text[font_run.range.clone()];
            let inv_upem = 1.0 / f32::from(session.face(font_run.font_id).units_per_em());
            session.shape_run_cluster_advances(
                font_run.font_id,
                run_text,
                false,
                font_run.ot_script,
                ot_lang,
                cluster_scratch,
            )?;
            for &(cluster, adv) in cluster_scratch.iter() {
                let abs_pos = font_run.range.start + cluster;
                if let Some(slot) = byte_advances.get_mut(abs_pos) {
                    *slot += adv.unsigned_abs() as f32 * inv_upem;
                }
            }
        }
    } else {
        let bidi = BidiInfo::new(text, base_level);
        if let Some(paragraph) = bidi.paragraphs.first() {
            let (_, visual_runs) = bidi.visual_runs(paragraph, paragraph.range.clone());
            for run in visual_runs {
                let rtl = bidi.levels[run.start].is_rtl();
                let runs = resolve_font_runs(text, run, single_font_run, graphemes, session)?;
                for font_run in runs {
                    let run_text = &text[font_run.range.clone()];
                    let inv_upem = 1.0 / f32::from(session.face(font_run.font_id).units_per_em());
                    session.shape_run_cluster_advances(
                        font_run.font_id,
                        run_text,
                        rtl,
                        font_run.ot_script,
                        ot_lang,
                        cluster_scratch,
                    )?;
                    for &(cluster, adv) in cluster_scratch.iter() {
                        let abs_pos = font_run.range.start + cluster;
                        if let Some(slot) = byte_advances.get_mut(abs_pos) {
                            *slot += adv.unsigned_abs() as f32 * inv_upem;
                        }
                    }
                }
            }
        }
    }

    let mut acc = 0.0_f32;
    for slot in &mut byte_advances {
        let adv = *slot;
        *slot = acc;
        acc += adv;
    }
    Ok(byte_advances)
}

fn lookup_prefix(prefix: &[f32], byte_offset: usize) -> f32 {
    prefix
        .get(byte_offset)
        .copied()
        .unwrap_or_else(|| prefix.last().copied().unwrap_or(0.0))
}

#[allow(clippy::cast_precision_loss, clippy::too_many_arguments)]
fn compute_span_unit_metrics(
    paragraph: &str,
    start: usize,
    visible_end: usize,
    base_level: Option<Level>,
    is_pure_ltr: bool,
    single_font_run: Option<(FontId, Script, OpenTypeScript)>,
    graphemes: &[PreparedGrapheme],
    ot_lang: Option<&Language>,
    session: &mut ShapingSession<'_>,
) -> Result<LineUnitMetrics> {
    let text = &paragraph[start..visible_end];
    if text.is_empty() {
        return Ok(LineUnitMetrics {
            unit_width: 0.0,
            ascent_ratio: 1.0,
            descent_ratio: 0.25,
            is_rtl: base_level.is_some_and(|level| level.is_rtl()),
        });
    }

    if is_pure_ltr {
        if let Some((font_id, _, ot_script)) = single_font_run {
            let font = session.face(font_id);
            let inv_upem = 1.0 / f32::from(font.units_per_em());
            let ascent_ratio = f32::from(font.ascender()) * inv_upem;
            let descent_ratio = -f32::from(font.descender()) * inv_upem;
            let adv = session.measure_advance_prepared(font_id, text, false, ot_script, ot_lang)?;
            return Ok(LineUnitMetrics {
                unit_width: adv.unsigned_abs() as f32 * inv_upem,
                ascent_ratio,
                descent_ratio,
                is_rtl: false,
            });
        }
        let runs = resolve_font_runs(
            paragraph,
            start..visible_end,
            single_font_run,
            graphemes,
            session,
        )?;
        let mut width = 0.0_f32;
        let mut ascent_ratio = 0.0_f32;
        let mut descent_ratio = 0.0_f32;
        for font_run in runs {
            let font = session.face(font_run.font_id);
            let inv_upem = 1.0 / f32::from(font.units_per_em());
            ascent_ratio = ascent_ratio.max(f32::from(font.ascender()) * inv_upem);
            descent_ratio = descent_ratio.max(-f32::from(font.descender()) * inv_upem);
            let adv = session.measure_advance_prepared(
                font_run.font_id,
                &paragraph[font_run.range.clone()],
                false,
                font_run.ot_script,
                ot_lang,
            )?;
            width += adv.unsigned_abs() as f32 * inv_upem;
        }
        return Ok(LineUnitMetrics {
            unit_width: width,
            ascent_ratio,
            descent_ratio,
            is_rtl: false,
        });
    }

    let bidi = BidiInfo::new(text, base_level);
    let bidi_para = bidi
        .paragraphs
        .first()
        .ok_or_else(|| Error::PdfOverlay("bidi analysis produced no paragraph".to_string()))?;
    let (_, visual_runs) = bidi.visual_runs(bidi_para, bidi_para.range.clone());
    let mut width = 0.0_f32;
    let mut ascent_ratio = 0.0_f32;
    let mut descent_ratio = 0.0_f32;

    for run in visual_runs {
        let rtl = bidi.levels[run.start].is_rtl();
        let abs_range = (start + run.start)..(start + run.end);
        let runs = resolve_font_runs(paragraph, abs_range, single_font_run, graphemes, session)?;
        for font_run in runs {
            let font = session.face(font_run.font_id);
            let inv_upem = 1.0 / f32::from(font.units_per_em());
            ascent_ratio = ascent_ratio.max(f32::from(font.ascender()) * inv_upem);
            descent_ratio = descent_ratio.max(-f32::from(font.descender()) * inv_upem);
            let adv = session.measure_advance_prepared(
                font_run.font_id,
                &paragraph[font_run.range.clone()],
                rtl,
                font_run.ot_script,
                ot_lang,
            )?;
            width += adv.unsigned_abs() as f32 * inv_upem;
        }
    }

    Ok(LineUnitMetrics {
        unit_width: width,
        ascent_ratio,
        descent_ratio,
        is_rtl: bidi_para.level.is_rtl(),
    })
}

fn shape_line_prepared(
    paragraph: &PreparedParagraph<'_>,
    start: usize,
    visible_end: usize,
    visible_text: &str,
    font_size: f32,
    ot_lang: Option<&Language>,
    session: &mut ShapingSession<'_>,
) -> Result<PositionedLine> {
    if visible_text.is_empty() {
        return Ok(PositionedLine {
            logical_text: String::new(),
            glyphs: Vec::new(),
            width: 0.0,
            is_rtl: paragraph.base_level.is_some_and(|level| level.is_rtl()),
            ascent: font_size,
            descent: font_size * 0.25,
        });
    }
    shape_line_from_parts(
        paragraph.text,
        start,
        visible_end,
        paragraph.base_level,
        paragraph.is_pure_ltr,
        paragraph.single_font_run,
        &paragraph.graphemes,
        font_size,
        ot_lang,
        session,
    )
}

#[allow(clippy::cast_precision_loss, clippy::too_many_arguments)]
fn shape_line_from_parts(
    paragraph: &str,
    start: usize,
    visible_end: usize,
    base_level: Option<Level>,
    is_pure_ltr: bool,
    single_font_run: Option<(FontId, Script, OpenTypeScript)>,
    graphemes: &[PreparedGrapheme],
    font_size: f32,
    ot_lang: Option<&Language>,
    session: &mut ShapingSession<'_>,
) -> Result<PositionedLine> {
    let text = &paragraph[start..visible_end];
    let mut glyphs = Vec::new();
    let mut line_cursor = 0.0_f32;
    let mut ascent = 0.0_f32;
    let mut descent = 0.0_f32;

    if is_pure_ltr {
        let font_runs = resolve_font_runs(
            paragraph,
            start..visible_end,
            single_font_run,
            graphemes,
            session,
        )?;
        for font_run in font_runs {
            append_shaped_run(
                &paragraph[font_run.range.clone()],
                font_run.font_id,
                false,
                font_run.ot_script,
                font_size,
                ot_lang,
                session,
                &mut glyphs,
                &mut line_cursor,
                &mut ascent,
                &mut descent,
            )?;
        }
        return Ok(PositionedLine {
            logical_text: text.to_string(),
            glyphs,
            width: line_cursor,
            is_rtl: false,
            ascent,
            descent,
        });
    }

    let bidi = BidiInfo::new(text, base_level);
    let bidi_para = bidi
        .paragraphs
        .first()
        .ok_or_else(|| Error::PdfOverlay("bidi analysis produced no paragraph".to_string()))?;
    let (_, visual_runs) = bidi.visual_runs(bidi_para, bidi_para.range.clone());

    for run in visual_runs {
        let rtl = bidi.levels[run.start].is_rtl();
        let abs_range = (start + run.start)..(start + run.end);
        let mut font_runs =
            resolve_font_runs(paragraph, abs_range, single_font_run, graphemes, session)?;
        if rtl {
            font_runs.reverse();
        }
        for font_run in font_runs {
            append_shaped_run(
                &paragraph[font_run.range.clone()],
                font_run.font_id,
                rtl,
                font_run.ot_script,
                font_size,
                ot_lang,
                session,
                &mut glyphs,
                &mut line_cursor,
                &mut ascent,
                &mut descent,
            )?;
        }
    }

    Ok(PositionedLine {
        logical_text: text.to_string(),
        glyphs,
        width: line_cursor,
        is_rtl: bidi_para.level.is_rtl(),
        ascent,
        descent,
    })
}

#[allow(clippy::cast_precision_loss, clippy::too_many_arguments)]
fn append_shaped_run(
    run_text: &str,
    font_id: FontId,
    rtl: bool,
    ot_script: OpenTypeScript,
    font_size: f32,
    ot_lang: Option<&Language>,
    session: &mut ShapingSession<'_>,
    glyphs: &mut Vec<PositionedGlyph>,
    line_cursor: &mut f32,
    ascent: &mut f32,
    descent: &mut f32,
) -> Result<()> {
    let font = session.face(font_id);
    let scale = font_size / f32::from(font.units_per_em());
    *ascent = ascent.max(f32::from(font.ascender()) * scale);
    *descent = descent.max(-f32::from(font.descender()) * scale);
    let raw = session.shape_prepared(font_id, run_text, rtl, ot_script, ot_lang)?;

    let total_advance: i32 = raw.iter().map(|glyph| glyph.x_advance).sum();
    let left = total_advance.min(0) as f32 * scale;
    let mut pen_x = 0_i32;
    let mut pen_y = 0_i32;
    glyphs.reserve(raw.len());

    let is_ltr_monotonic = !rtl
        && raw
            .windows(2)
            .all(|pair| pair[0].cluster <= pair[1].cluster);
    if is_ltr_monotonic {
        let len = raw.len();
        let mut idx = 0_usize;
        while idx < len {
            let cluster = raw[idx].cluster;
            let mut next_idx = idx + 1;
            while next_idx < len && raw[next_idx].cluster == cluster {
                next_idx += 1;
            }
            let cluster_end = if next_idx < len {
                raw[next_idx].cluster
            } else {
                run_text.len()
            };
            for (offset, raw_glyph) in raw[idx..next_idx].iter().enumerate() {
                let unicode = if offset == 0 {
                    GlyphUnicode::from_slice(&run_text[cluster..cluster_end])
                } else {
                    GlyphUnicode::None
                };
                let x = ((pen_x + raw_glyph.x_offset) as f32).mul_add(scale, *line_cursor) - left;
                let y = (pen_y + raw_glyph.y_offset) as f32 * scale;
                let x_advance = raw_glyph.x_advance as f32 * scale;
                let y_advance = raw_glyph.y_advance as f32 * scale;
                pen_x += raw_glyph.x_advance;
                pen_y += raw_glyph.y_advance;
                glyphs.push(PositionedGlyph {
                    font_id,
                    gid: raw_glyph.gid,
                    unicode,
                    x,
                    y,
                    x_advance,
                    y_advance,
                });
            }
            idx = next_idx;
        }
    } else {
        let mut starts: Vec<usize> = Vec::with_capacity(raw.len() + 1);
        for glyph in &raw {
            starts.push(glyph.cluster);
        }
        starts.push(run_text.len());
        starts.sort_unstable();
        starts.dedup();
        let mut seen = vec![false; starts.len()];

        for raw_glyph in raw {
            let cluster_idx = starts.partition_point(|&start| start < raw_glyph.cluster);
            let cluster_end = starts
                .get(cluster_idx + 1)
                .copied()
                .unwrap_or(run_text.len());
            let unicode = if let Some(slot) = seen.get_mut(cluster_idx)
                && !*slot
            {
                *slot = true;
                GlyphUnicode::from_slice(&run_text[raw_glyph.cluster..cluster_end])
            } else {
                GlyphUnicode::None
            };
            let x = ((pen_x + raw_glyph.x_offset) as f32).mul_add(scale, *line_cursor) - left;
            let y = (pen_y + raw_glyph.y_offset) as f32 * scale;
            let x_advance = raw_glyph.x_advance as f32 * scale;
            let y_advance = raw_glyph.y_advance as f32 * scale;
            pen_x += raw_glyph.x_advance;
            pen_y += raw_glyph.y_advance;
            glyphs.push(PositionedGlyph {
                font_id,
                gid: raw_glyph.gid,
                unicode,
                x,
                y,
                x_advance,
                y_advance,
            });
        }
    }
    *line_cursor += total_advance.unsigned_abs() as f32 * scale;
    Ok(())
}

fn resolve_font_runs(
    paragraph: &str,
    range: Range<usize>,
    single_font_run: Option<(FontId, Script, OpenTypeScript)>,
    graphemes: &[PreparedGrapheme],
    session: &mut ShapingSession<'_>,
) -> Result<Vec<FontRun>> {
    if let Some((font_id, script, ot_script)) = single_font_run {
        return Ok(vec![FontRun {
            range,
            font_id,
            script,
            ot_script,
        }]);
    }

    // Slice precomputed grapheme clusters when boundaries align with `range`,
    // falling back to live segmentation if a bidi boundary ever splits a cluster.
    let start_idx = graphemes.partition_point(|g| g.start < range.start);
    let end_idx = graphemes.partition_point(|g| g.start < range.end);
    let aligned = start_idx < end_idx
        && graphemes[start_idx].start == range.start
        && graphemes[end_idx - 1].end == range.end;
    if aligned {
        let slice = &graphemes[start_idx..end_idx];
        let mut inherited_script = slice
            .iter()
            .find_map(|g| g.explicit_script)
            .unwrap_or(Script::Common);
        let mut output: Vec<FontRun> = Vec::new();
        for g in slice {
            if let Some(script) = g.explicit_script {
                inherited_script = script;
            }
            let script = g.explicit_script.unwrap_or(inherited_script);
            let (font_id, ot_script) = if g.explicit_script.is_some() || script == g.para_script {
                (g.para_font_id, g.para_ot_script)
            } else {
                (
                    session.select_font(
                        &paragraph[g.start..g.end],
                        script,
                        ScriptResolution::Inherited,
                    )?,
                    parse_open_type_script(script)?,
                )
            };
            if let Some(last) = output.last_mut()
                && last.font_id == font_id
                && last.script == script
                && last.range.end == g.start
            {
                last.range.end = g.end;
            } else {
                output.push(FontRun {
                    range: g.start..g.end,
                    font_id,
                    script,
                    ot_script,
                });
            }
        }
        return Ok(output);
    }

    itemize_font_runs_live(paragraph, range, session)
}

fn itemize_font_runs_live(
    text: &str,
    range: Range<usize>,
    session: &mut ShapingSession<'_>,
) -> Result<Vec<FontRun>> {
    let substring = &text[range.clone()];
    let mut output: Vec<FontRun> = Vec::new();
    let mut inherited_script = substring
        .chars()
        .map(|ch| ch.script())
        .find(|script| is_explicit_script(*script))
        .unwrap_or(Script::Common);

    for (relative, grapheme) in substring.grapheme_indices(true) {
        let explicit_script = grapheme
            .chars()
            .map(|ch| ch.script())
            .find(|script| is_explicit_script(*script));
        if let Some(script) = explicit_script {
            inherited_script = script;
        }
        let script = explicit_script.unwrap_or(inherited_script);
        let resolution = if explicit_script.is_some() {
            ScriptResolution::Explicit
        } else {
            ScriptResolution::Inherited
        };
        let font_id = session.select_font(grapheme, script, resolution)?;
        let start = range.start + relative;
        let end = start + grapheme.len();
        if let Some(last) = output.last_mut()
            && last.font_id == font_id
            && last.script == script
            && last.range.end == start
        {
            last.range.end = end;
        } else {
            output.push(FontRun {
                range: start..end,
                font_id,
                script,
                ot_script: parse_open_type_script(script)?,
            });
        }
    }
    Ok(output)
}

fn trim_trailing_whitespace(text: &str, start: usize, end: usize) -> usize {
    let trimmed = text[start..end].trim_end_matches(char::is_whitespace);
    start + trimmed.len()
}

const fn is_explicit_script(script: Script) -> bool {
    !matches!(script, Script::Common | Script::Inherited | Script::Unknown)
}

const fn is_guaranteed_ltr_safe(ch: char) -> bool {
    matches!(
        ch as u32,
        0x0000..=0x058F
            | 0x0900..=0x1FFF
            | 0x2000..=0x200D
            | 0x2010..=0x2029
            | 0x202F..=0x2065
            | 0x206A..=0x2FFF
            | 0x3000..=0xA8FF
            | 0xAC00..=0xD7FF
            | 0xE000..=0xFAFF
            | 0xFF00..=0xFFEF
    )
}
