use std::ops::Range;

use unicode_bidi::{BidiInfo, Level};
use unicode_linebreak::linebreaks;
use unicode_script::{Script, UnicodeScript};
use unicode_segmentation::UnicodeSegmentation;

use super::font::{FontId, ShapingSession};
use crate::error::{Error, Result};

#[derive(Debug, Clone)]
pub(super) struct PositionedGlyph {
    pub font_id: FontId,
    pub gid: u16,
    pub unicode: Option<String>,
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

#[derive(Debug)]
struct FontRun {
    range: Range<usize>,
    font_id: FontId,
    script: Script,
}

pub(super) fn layout_text_with_session(
    text: &str,
    max_width: f32,
    font_size: f32,
    language: Option<&str>,
    session: &ShapingSession<'_>,
) -> Result<Vec<PositionedLine>> {
    let mut lines = Vec::new();
    let paragraphs: Vec<&str> = text.split('\n').collect();
    for (index, raw_paragraph) in paragraphs.iter().enumerate() {
        let paragraph = raw_paragraph.strip_suffix('\r').unwrap_or(raw_paragraph);
        let mut paragraph_lines = if paragraph.is_empty() {
            vec![shape_line("", None, font_size, language, session)?]
        } else {
            let paragraph_bidi = BidiInfo::new(paragraph, None);
            let base_level = paragraph_bidi
                .paragraphs
                .first()
                .map(|paragraph| paragraph.level);
            wrap_paragraph(
                paragraph, base_level, max_width, font_size, language, session,
            )?
        };
        if index + 1 < paragraphs.len()
            && let Some(last) = paragraph_lines.last_mut()
        {
            if raw_paragraph.ends_with('\r') {
                last.logical_text.push('\r');
            }
            last.logical_text.push('\n');
        }
        lines.extend(paragraph_lines);
    }
    if lines.is_empty() {
        lines.push(shape_line("", None, font_size, language, session)?);
    }
    Ok(lines)
}

fn wrap_paragraph(
    paragraph: &str,
    base_level: Option<Level>,
    max_width: f32,
    font_size: f32,
    language: Option<&str>,
    session: &ShapingSession<'_>,
) -> Result<Vec<PositionedLine>> {
    let breaks: Vec<usize> = linebreaks(paragraph).map(|(index, _)| index).collect();
    let mut output = Vec::new();
    let mut start = 0;
    let mut break_cursor = 0;
    let mut prev_words_hint = 0_usize;

    while start < paragraph.len() {
        while break_cursor < breaks.len() && breaks[break_cursor] <= start {
            break_cursor += 1;
        }
        let candidates = &breaks[break_cursor..];

        let (next, consumed_breaks, mut shaped) = if candidates.is_empty() {
            let (end, line) = emergency_grapheme_break(
                paragraph, start, max_width, font_size, base_level, language, session,
            )?;
            (end, 0, line)
        } else {
            find_fitting_break(
                paragraph,
                start,
                candidates,
                prev_words_hint,
                max_width,
                font_size,
                base_level,
                language,
                session,
            )?
        };

        if consumed_breaks > 0 {
            prev_words_hint = consumed_breaks;
        }

        // Preserve source whitespace in ActualText even when trailing spaces
        // are omitted from visual shaping.
        shaped.logical_text = paragraph[start..next].to_string();
        output.push(shaped);
        start = next;
    }
    Ok(output)
}

/// Hint-seeded bidirectional galloping + binary search over UAX #14 break
/// candidates using allocation-free width probes, shaping only the winning
/// line once.
#[allow(clippy::too_many_arguments)]
fn find_fitting_break(
    paragraph: &str,
    start: usize,
    candidates: &[usize],
    prev_words_hint: usize,
    max_width: f32,
    font_size: f32,
    base_level: Option<Level>,
    language: Option<&str>,
    session: &ShapingSession<'_>,
) -> Result<(usize, usize, PositionedLine)> {
    let fits_at = |idx: usize, allow_empty: bool| -> Result<bool> {
        let visible_end = trim_trailing_whitespace(paragraph, start, candidates[idx]);
        let candidate = &paragraph[start..visible_end];
        if allow_empty && candidate.is_empty() {
            return Ok(true);
        }
        let width = measure_line_width(candidate, base_level, font_size, language, session)?;
        Ok(width <= max_width)
    };

    let shape_winning = |idx: usize| -> Result<(usize, usize, PositionedLine)> {
        let end = candidates[idx];
        let visible_end = trim_trailing_whitespace(paragraph, start, end);
        let shaped = shape_line(
            &paragraph[start..visible_end],
            base_level,
            font_size,
            language,
            session,
        )?;
        Ok((end, idx + 1, shaped))
    };

    // Fast path for short remainders (single-line headings, verse, final line).
    let last_idx = candidates.len() - 1;
    if candidates.len() <= 16 && fits_at(last_idx, candidates.len() == 1)? {
        return shape_winning(last_idx);
    }

    let (mut lo, mut hi) = if prev_words_hint > 0 && prev_words_hint <= last_idx {
        let hint = prev_words_hint - 1;
        if fits_at(hint, hint == 0)? {
            let mut low = hint;
            let mut high = candidates.len();
            let mut step = 1_usize;
            while low + step < candidates.len() {
                let probe = low + step;
                if fits_at(probe, false)? {
                    low = probe;
                    step = step.saturating_mul(2);
                } else {
                    high = probe;
                    break;
                }
            }
            if high == candidates.len() && low < last_idx {
                if fits_at(last_idx, false)? {
                    return shape_winning(last_idx);
                }
                high = last_idx;
            }
            (low, high)
        } else {
            let mut high = hint;
            let mut low = 0_usize;
            let mut found_low = false;
            let mut step = 1_usize;
            while step <= high {
                let probe = high - step;
                if fits_at(probe, probe == 0)? {
                    low = probe;
                    found_low = true;
                    break;
                }
                high = probe;
                step = step.saturating_mul(2);
            }
            if !found_low {
                if high == 0 || !fits_at(0, true)? {
                    let (end, line) = emergency_grapheme_break(
                        paragraph, start, max_width, font_size, base_level, language, session,
                    )?;
                    return Ok((end, 0, line));
                }
                low = 0;
            }
            (low, high)
        }
    } else {
        if !fits_at(0, true)? {
            let (end, line) = emergency_grapheme_break(
                paragraph, start, max_width, font_size, base_level, language, session,
            )?;
            return Ok((end, 0, line));
        }
        let mut low = 0_usize;
        let mut high = candidates.len();
        let mut step = 1_usize;
        while low + step < candidates.len() {
            let probe = low + step;
            if fits_at(probe, false)? {
                low = probe;
                step = step.saturating_mul(2);
            } else {
                high = probe;
                break;
            }
        }
        if high == candidates.len() && low < last_idx {
            if fits_at(last_idx, false)? {
                return shape_winning(last_idx);
            }
            high = last_idx;
        }
        (low, high)
    };

    while lo + 1 < hi {
        let mid = lo + (hi - lo) / 2;
        if fits_at(mid, false)? {
            lo = mid;
        } else {
            hi = mid;
        }
    }

    shape_winning(lo)
}

fn trim_trailing_whitespace(text: &str, start: usize, end: usize) -> usize {
    let trimmed = text[start..end].trim_end_matches(char::is_whitespace);
    start + trimmed.len()
}

fn emergency_grapheme_break(
    paragraph: &str,
    start: usize,
    max_width: f32,
    font_size: f32,
    base_level: Option<Level>,
    language: Option<&str>,
    session: &ShapingSession<'_>,
) -> Result<(usize, PositionedLine)> {
    let ends: Vec<usize> = paragraph[start..]
        .grapheme_indices(true)
        .map(|(relative, grapheme)| start + relative + grapheme.len())
        .collect();
    if ends.is_empty() {
        return Err(Error::PdfOverlay(
            "unable to break translated text".to_string(),
        ));
    }

    let first_width = measure_line_width(
        &paragraph[start..ends[0]],
        base_level,
        font_size,
        language,
        session,
    )?;
    if ends.len() == 1 || first_width > max_width {
        let shaped = shape_line(
            &paragraph[start..ends[0]],
            base_level,
            font_size,
            language,
            session,
        )?;
        return Ok((ends[0], shaped));
    }

    let mut lo = 0_usize;
    let mut step = 1_usize;
    let mut hi = ends.len();

    while lo + step < ends.len() {
        let probe = lo + step;
        let width = measure_line_width(
            &paragraph[start..ends[probe]],
            base_level,
            font_size,
            language,
            session,
        )?;
        if width <= max_width {
            lo = probe;
            step = step.saturating_mul(2);
        } else {
            hi = probe;
            break;
        }
    }

    if hi == ends.len() && lo + 1 < ends.len() {
        let last_idx = ends.len() - 1;
        let width = measure_line_width(
            &paragraph[start..ends[last_idx]],
            base_level,
            font_size,
            language,
            session,
        )?;
        if width <= max_width {
            let shaped = shape_line(
                &paragraph[start..ends[last_idx]],
                base_level,
                font_size,
                language,
                session,
            )?;
            return Ok((ends[last_idx], shaped));
        }
        hi = last_idx;
    }

    while lo + 1 < hi {
        let mid = lo + (hi - lo) / 2;
        let width = measure_line_width(
            &paragraph[start..ends[mid]],
            base_level,
            font_size,
            language,
            session,
        )?;
        if width <= max_width {
            lo = mid;
        } else {
            hi = mid;
        }
    }

    let shaped = shape_line(
        &paragraph[start..ends[lo]],
        base_level,
        font_size,
        language,
        session,
    )?;
    Ok((ends[lo], shaped))
}

#[allow(clippy::cast_precision_loss)] // Font-unit positions are scaled to PDF points.
fn measure_line_width(
    text: &str,
    base_level: Option<Level>,
    font_size: f32,
    language: Option<&str>,
    session: &ShapingSession<'_>,
) -> Result<f32> {
    if text.is_empty() {
        return Ok(0.0);
    }
    let bidi = BidiInfo::new(text, base_level);
    let paragraph = bidi
        .paragraphs
        .first()
        .ok_or_else(|| Error::PdfOverlay("bidi analysis produced no paragraph".to_string()))?;
    let (_, visual_runs) = bidi.visual_runs(paragraph, paragraph.range.clone());
    let mut line_cursor = 0.0_f32;

    for run in visual_runs {
        let rtl = bidi.levels[run.start].is_rtl();
        let mut font_runs = itemize_font_runs(text, run.clone(), session)?;
        if rtl {
            font_runs.reverse();
        }
        for font_run in font_runs {
            let run_text = &text[font_run.range.clone()];
            let font = session.face(font_run.font_id);
            let scale = font_size / f32::from(font.units_per_em());
            let total_advance = session.measure_advance(
                font_run.font_id,
                run_text,
                rtl,
                font_run.script,
                language,
            )?;
            line_cursor += total_advance.unsigned_abs() as f32 * scale;
        }
    }

    Ok(line_cursor)
}

#[allow(clippy::cast_precision_loss)] // Font-unit positions are scaled to PDF points.
pub(super) fn shape_line(
    text: &str,
    base_level: Option<Level>,
    font_size: f32,
    language: Option<&str>,
    session: &ShapingSession<'_>,
) -> Result<PositionedLine> {
    if text.is_empty() {
        return Ok(PositionedLine {
            logical_text: String::new(),
            glyphs: Vec::new(),
            width: 0.0,
            is_rtl: base_level.is_some_and(|level| level.is_rtl()),
            ascent: font_size,
            descent: font_size * 0.25,
        });
    }
    let bidi = BidiInfo::new(text, base_level);
    let paragraph = bidi
        .paragraphs
        .first()
        .ok_or_else(|| Error::PdfOverlay("bidi analysis produced no paragraph".to_string()))?;
    let (_, visual_runs) = bidi.visual_runs(paragraph, paragraph.range.clone());
    let mut glyphs = Vec::new();
    let mut line_cursor = 0.0_f32;
    let mut ascent = 0.0_f32;
    let mut descent = 0.0_f32;

    for run in visual_runs {
        let rtl = bidi.levels[run.start].is_rtl();
        let mut font_runs = itemize_font_runs(text, run.clone(), session)?;
        if rtl {
            font_runs.reverse();
        }
        for font_run in font_runs {
            let run_text = &text[font_run.range.clone()];
            let font = session.face(font_run.font_id);
            let scale = font_size / f32::from(font.units_per_em());
            ascent = ascent.max(f32::from(font.ascender()) * scale);
            descent = descent.max(-f32::from(font.descender()) * scale);
            let raw = session.shape(font_run.font_id, run_text, rtl, font_run.script, language)?;

            let mut starts: Vec<usize> = Vec::with_capacity(raw.len() + 1);
            for glyph in &raw {
                starts.push(glyph.cluster);
            }
            starts.push(run_text.len());
            starts.sort_unstable();
            starts.dedup();
            let mut seen = vec![false; starts.len()];

            let total_advance: i32 = raw.iter().map(|glyph| glyph.x_advance).sum();
            let left = total_advance.min(0) as f32 * scale;
            let mut pen_x = 0_i32;
            let mut pen_y = 0_i32;
            glyphs.reserve(raw.len());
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
                    Some(run_text[raw_glyph.cluster..cluster_end].to_string())
                } else {
                    None
                };
                let x = ((pen_x + raw_glyph.x_offset) as f32).mul_add(scale, line_cursor) - left;
                let y = (pen_y + raw_glyph.y_offset) as f32 * scale;
                let x_advance = raw_glyph.x_advance as f32 * scale;
                let y_advance = raw_glyph.y_advance as f32 * scale;
                pen_x += raw_glyph.x_advance;
                pen_y += raw_glyph.y_advance;
                glyphs.push(PositionedGlyph {
                    font_id: font_run.font_id,
                    gid: raw_glyph.gid,
                    unicode,
                    x,
                    y,
                    x_advance,
                    y_advance,
                });
            }
            line_cursor += total_advance.unsigned_abs() as f32 * scale;
        }
    }

    Ok(PositionedLine {
        logical_text: text.to_string(),
        glyphs,
        width: line_cursor,
        is_rtl: paragraph.level.is_rtl(),
        ascent,
        descent,
    })
}

fn itemize_font_runs(
    text: &str,
    range: Range<usize>,
    session: &ShapingSession<'_>,
) -> Result<Vec<FontRun>> {
    let substring = &text[range.clone()];
    let mut output: Vec<FontRun> = Vec::new();
    let mut inherited_script = substring
        .chars()
        .map(|character| character.script())
        .find(|script| is_explicit_script(*script))
        .unwrap_or(Script::Common);

    for (relative, grapheme) in substring.grapheme_indices(true) {
        let explicit_script = grapheme
            .chars()
            .map(|character| character.script())
            .find(|script| is_explicit_script(*script));
        if let Some(script) = explicit_script {
            inherited_script = script;
        }
        let script = explicit_script.unwrap_or(inherited_script);
        let font_id = session.select_font(grapheme, script, explicit_script.is_some())?;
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
            });
        }
    }
    Ok(output)
}

const fn is_explicit_script(script: Script) -> bool {
    !matches!(script, Script::Common | Script::Inherited | Script::Unknown)
}
