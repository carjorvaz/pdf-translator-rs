use std::collections::{BTreeSet, HashSet};
use std::ops::Range;

use unicode_bidi::{BidiInfo, Level};
use unicode_linebreak::linebreaks;
use unicode_script::{Script, UnicodeScript};
use unicode_segmentation::UnicodeSegmentation;

use super::font::{FontCollection, FontId};
use crate::error::{Error, Result};

#[derive(Debug, Clone)]
pub(super) struct PositionedGlyph {
    pub font_id: FontId,
    pub gid: u16,
    pub unicode: Option<String>,
    /// Glyph origin relative to the visual left edge of the line, in points.
    pub x: f32,
    /// Glyph origin offset from the baseline, in points.
    pub y: f32,
    pub x_advance: f32,
    pub y_advance: f32,
}

#[derive(Debug, Clone)]
pub(super) struct PositionedLine {
    pub logical_text: String,
    pub glyphs: Vec<PositionedGlyph>,
    pub width: f32,
    /// Whether the line's base paragraph level is right-to-left; drives
    /// source-anchored alignment in overlay.rs and is asserted in bidi
    /// regressions.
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

#[cfg(test)]
pub(super) fn layout_text(
    text: &str,
    max_width: f32,
    font_size: f32,
    language: Option<&str>,
) -> Result<Vec<PositionedLine>> {
    layout_text_with_fonts(
        text,
        max_width,
        font_size,
        language,
        FontCollection::global(),
    )
}

pub(super) fn layout_text_with_fonts(
    text: &str,
    max_width: f32,
    font_size: f32,
    language: Option<&str>,
    fonts: &FontCollection,
) -> Result<Vec<PositionedLine>> {
    let mut lines = Vec::new();
    let paragraphs: Vec<&str> = text.split('\n').collect();
    for (index, raw_paragraph) in paragraphs.iter().enumerate() {
        let paragraph = raw_paragraph.strip_suffix('\r').unwrap_or(raw_paragraph);
        let mut paragraph_lines = if paragraph.is_empty() {
            vec![shape_line("", None, font_size, language, fonts)?]
        } else {
            let paragraph_bidi = BidiInfo::new(paragraph, None);
            let base_level = paragraph_bidi
                .paragraphs
                .first()
                .map(|paragraph| paragraph.level);
            wrap_paragraph(paragraph, base_level, max_width, font_size, language, fonts)?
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
        lines.push(shape_line("", None, font_size, language, fonts)?);
    }
    Ok(lines)
}

fn wrap_paragraph(
    paragraph: &str,
    base_level: Option<Level>,
    max_width: f32,
    font_size: f32,
    language: Option<&str>,
    fonts: &FontCollection,
) -> Result<Vec<PositionedLine>> {
    let breaks: Vec<usize> = linebreaks(paragraph).map(|(index, _)| index).collect();
    let mut output = Vec::new();
    let mut start = 0;
    while start < paragraph.len() {
        let mut best: Option<(usize, usize)> = None;
        for &end in breaks.iter().filter(|&&end| end > start) {
            let visible_end = trim_trailing_whitespace(paragraph, start, end);
            let candidate = &paragraph[start..visible_end];
            let shaped = shape_line(candidate, base_level, font_size, language, fonts)?;
            if shaped.width <= max_width || best.is_none() && candidate.is_empty() {
                best = Some((end, visible_end));
            } else {
                break;
            }
        }
        let (next, visible_end) = match best {
            Some(value) => value,
            None => emergency_grapheme_break(
                paragraph, start, max_width, font_size, base_level, language, fonts,
            )?,
        };
        let mut shaped = shape_line(
            &paragraph[start..visible_end],
            base_level,
            font_size,
            language,
            fonts,
        )?;
        // Preserve source whitespace in ActualText even when trailing spaces are
        // omitted from visual shaping.
        shaped.logical_text = paragraph[start..next].to_string();
        output.push(shaped);
        start = next;
    }
    Ok(output)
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
    fonts: &FontCollection,
) -> Result<(usize, usize)> {
    let mut best = None;
    for (relative, grapheme) in paragraph[start..].grapheme_indices(true) {
        let end = start + relative + grapheme.len();
        let width = shape_line(
            &paragraph[start..end],
            base_level,
            font_size,
            language,
            fonts,
        )?
        .width;
        if width <= max_width || best.is_none() {
            best = Some(end);
        } else {
            break;
        }
    }
    let end =
        best.ok_or_else(|| Error::PdfOverlay("unable to break translated text".to_string()))?;
    Ok((end, end))
}

#[allow(clippy::cast_precision_loss)] // Font-unit positions are scaled to PDF points.
fn shape_line(
    text: &str,
    base_level: Option<Level>,
    font_size: f32,
    language: Option<&str>,
    fonts: &FontCollection,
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
        let mut font_runs = itemize_font_runs(text, run.clone(), fonts)?;
        if rtl {
            font_runs.reverse();
        }
        for font_run in font_runs {
            let run_text = &text[font_run.range.clone()];
            let font = fonts.face(font_run.font_id);
            let scale = font_size / f32::from(font.units_per_em());
            ascent = ascent.max(f32::from(font.ascender()) * scale);
            descent = descent.max(-f32::from(font.descender()) * scale);
            let raw = font.shape(run_text, rtl, font_run.script, language)?;
            let mut cluster_starts: BTreeSet<usize> =
                raw.iter().map(|glyph| glyph.cluster).collect();
            cluster_starts.insert(run_text.len());
            let starts: Vec<usize> = cluster_starts.into_iter().collect();
            let mut carriers = HashSet::new();
            let total_advance: i32 = raw.iter().map(|glyph| glyph.x_advance).sum();
            let left = total_advance.min(0) as f32 * scale;
            let mut pen_x = 0_i32;
            let mut pen_y = 0_i32;
            for raw_glyph in raw {
                let cluster_end = starts
                    .iter()
                    .copied()
                    .find(|&start| start > raw_glyph.cluster)
                    .unwrap_or(run_text.len());
                let unicode = if carriers.insert(raw_glyph.cluster) {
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
    fonts: &FontCollection,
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
        let font_id = fonts.select_font(grapheme, script, explicit_script.is_some())?;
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

#[cfg(test)]
mod tests {
    #![allow(clippy::expect_used)]
    use super::*;

    #[test]
    fn arabic_marks_keep_shaped_offsets_and_clusters() {
        let lines = layout_text("السَّلَامُ", 500.0, 18.0, Some("ar")).expect("layout");
        let line = &lines[0];
        assert!(line.is_rtl);
        assert!(line.glyphs.iter().all(|glyph| glyph.gid != 0));
        assert!(line.glyphs.iter().any(|glyph| glyph.y != 0.0));
        assert!(line.glyphs.iter().any(|glyph| glyph.x_advance == 0.0));
        let mapped = line
            .glyphs
            .iter()
            .filter_map(|glyph| glyph.unicode.as_deref())
            .collect::<String>();
        assert!(!mapped.is_empty());
    }

    #[test]
    fn mixed_bidi_is_multi_font_and_right_anchored_by_width() {
        let line = layout_text("الإصدار PDF 2.0 — ٢٠٢٦", 500.0, 16.0, Some("ar"))
            .expect("layout")
            .remove(0);
        assert!(line.is_rtl);
        assert!(line.width > 0.0 && line.width < 500.0);
        assert!(
            line.glyphs
                .iter()
                .any(|glyph| glyph.font_id == FontId::Arabic)
        );
        assert!(
            line.glyphs
                .iter()
                .any(|glyph| glyph.font_id == FontId::Latin)
        );
    }

    #[test]
    fn wrapped_arabic_lines_fit_shaped_width() {
        let lines = layout_text(
            "هذه جملة عربية طويلة لاختبار التفاف الأسطر والمحاذاة الصحيحة",
            110.0,
            14.0,
            Some("ar"),
        )
        .expect("layout");
        assert!(lines.len() > 1);
        assert!(lines.iter().all(|line| line.width <= 110.01));
        assert!(lines.iter().all(|line| line.is_rtl));
    }

    #[test]
    fn wrapping_preserves_logical_spaces_and_forced_newlines_exactly() {
        let spaced = "مرحبا   بالعالم";
        let first_word_width = layout_text("مرحبا", 500.0, 14.0, Some("ar"))
            .expect("first word")
            .remove(0)
            .width;
        let lines =
            layout_text(spaced, first_word_width + 1.0, 14.0, Some("ar")).expect("wrapped layout");
        assert!(lines.len() > 1);
        assert_eq!(
            lines
                .iter()
                .map(|line| line.logical_text.as_str())
                .collect::<String>(),
            spaced
        );
        assert!(lines[0].logical_text.ends_with("   "));

        let forced = "السطر الأول  \nالسطر الثاني\n";
        let lines = layout_text(forced, 500.0, 14.0, Some("ar")).expect("forced lines");
        assert_eq!(
            lines
                .iter()
                .map(|line| line.logical_text.as_str())
                .collect::<String>(),
            forced
        );
        assert_eq!(lines.len(), 3);
        assert!(lines[0].logical_text.ends_with("  \n"));
        assert!(lines[2].glyphs.is_empty());
    }

    #[test]
    fn mixed_ltr_run_keeps_digits_and_punctuation_in_visual_order() {
        let line = layout_text("عام (PDF 2.0) — ٢٠٢٦!", 500.0, 16.0, Some("ar"))
            .expect("mixed layout")
            .remove(0);
        assert!(line.is_rtl);
        let latin_visual: String = line
            .glyphs
            .iter()
            .filter_map(|glyph| glyph.unicode.as_deref())
            .filter(|cluster| {
                cluster
                    .chars()
                    .any(|character| character.is_ascii_alphanumeric() || character == '.')
            })
            .collect();
        assert_eq!(latin_visual, "PDF2.0");
        let latin_xs: Vec<_> = line
            .glyphs
            .iter()
            .filter(|glyph| {
                glyph.unicode.as_deref().is_some_and(|cluster| {
                    cluster
                        .chars()
                        .any(|character| character.is_ascii_alphanumeric() || character == '.')
                })
            })
            .map(|glyph| glyph.x)
            .collect();
        assert!(latin_xs.windows(2).all(|pair| pair[0] <= pair[1]));
    }

    #[test]
    fn hebrew_niqqud_uses_hebrew_script_face_and_rtl_offsets() {
        let line = layout_text("שָׁלוֹם", 500.0, 18.0, Some("he"))
            .expect("Hebrew layout")
            .remove(0);
        assert!(line.is_rtl);
        assert!(line.glyphs.iter().all(|glyph| glyph.gid != 0));
        assert!(
            line.glyphs
                .iter()
                .all(|glyph| glyph.font_id == FontId::Hebrew)
        );
        assert!(line.glyphs.iter().any(|glyph| glyph.x_advance == 0.0));
        assert!(
            line.glyphs
                .iter()
                .any(|glyph| glyph.x != 0.0 || glyph.y != 0.0)
        );
    }

    #[test]
    fn greek_cyrillic_and_symbols_select_capable_faces_without_grapheme_splits() {
        let line = layout_text("Ελληνικά Русский ⏱️", 500.0, 16.0, None)
            .expect("broad coverage")
            .remove(0);
        assert!(line.glyphs.iter().all(|glyph| glyph.gid != 0));
        assert!(
            line.glyphs
                .iter()
                .any(|glyph| glyph.font_id == FontId::Latin)
        );
        let symbol = line
            .glyphs
            .iter()
            .find(|glyph| glyph.unicode.as_deref() == Some("⏱️"))
            .expect("symbol cluster");
        assert_eq!(symbol.font_id, FontId::Symbols);
    }

    #[test]
    fn persian_and_urdu_use_arabic_shaping_with_language_tags() {
        for (text, language) in [("فارسی", "fa"), ("اُردُو", "ur")] {
            let line = layout_text(text, 500.0, 18.0, Some(language))
                .expect("language-specific Arabic-script layout")
                .remove(0);
            assert!(line.is_rtl);
            assert!(
                line.glyphs
                    .iter()
                    .all(|glyph| glyph.gid != 0 && glyph.font_id == FontId::Arabic)
            );
        }
    }

    #[test]
    fn unsupported_grapheme_is_not_silently_rendered_as_tofu() {
        let error = layout_text("Arabic 💩", 500.0, 14.0, Some("ar"))
            .expect_err("emoji is not covered by either bundled font");
        assert!(error.to_string().contains("do not cover grapheme"));
    }
}
