use hayro_syntax::{
    Pdf as HayroPdf,
    object::{Array as HayroArray, Dict as HayroDict, Stream as HayroStream},
};
use pdf_translator_core::pdf::{
    OverlayOptions, PdfDocument, PdfOverlay, SourceLineStructure, TextExtractor, TranslationOverlay,
};
use std::collections::HashSet;
use std::fs;
use std::io::{self, Write as _};
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::Arc;

struct CliArgs {
    input_path: PathBuf,
    output_path: PathBuf,
    page: usize,
}

enum RunError {
    Usage(String),
    Runtime(String),
}

fn normalized(text: &str) -> String {
    text.chars()
        .filter_map(|character| {
            let folded = match character {
                'à' | 'â' | 'ä' | 'á' => 'a',
                'ç' => 'c',
                'é' | 'è' | 'ê' | 'ë' => 'e',
                'î' | 'ï' | 'ì' | 'í' => 'i',
                'ô' | 'ö' | 'ò' | 'ó' => 'o',
                'ù' | 'û' | 'ü' | 'ú' => 'u',
                'ÿ' => 'y',
                other => other,
            };
            folded
                .is_alphanumeric()
                .then_some(folded.to_ascii_lowercase())
        })
        .collect()
}

fn parse_args() -> Result<CliArgs, RunError> {
    const USAGE: &str = "usage: debug_overlay <input.pdf> <output.pdf> <page-index>";
    let mut args = std::env::args_os().skip(1);
    let input = args
        .next()
        .ok_or_else(|| RunError::Usage(USAGE.to_string()))?;
    let output = args
        .next()
        .ok_or_else(|| RunError::Usage(USAGE.to_string()))?;
    let raw_page = args
        .next()
        .ok_or_else(|| RunError::Usage(USAGE.to_string()))?;
    if args.next().is_some() {
        return Err(RunError::Usage(USAGE.to_string()));
    }
    let page = raw_page
        .to_string_lossy()
        .parse::<usize>()
        .map_err(|_| RunError::Usage("page-index must be a non-negative integer".to_string()))?;
    Ok(CliArgs {
        input_path: PathBuf::from(input),
        output_path: PathBuf::from(output),
        page,
    })
}

fn ensure(condition: bool, message: impl FnOnce() -> String) -> Result<(), RunError> {
    if condition {
        Ok(())
    } else {
        Err(RunError::Runtime(message()))
    }
}

fn run(out: &mut impl io::Write) -> Result<(), RunError> {
    let cli = parse_args()?;
    let pdf_bytes = fs::read(&cli.input_path)
        .map_err(|err| RunError::Runtime(format!("Failed to read PDF: {err}")))?;

    let _ = writeln!(out, "Input PDF size: {} bytes", pdf_bytes.len());

    let source_doc = PdfDocument::from_bytes(pdf_bytes.clone())
        .map_err(|err| RunError::Runtime(format!("Failed to load PDF: {err}")))?;
    let page_index = source_doc
        .page_index(cli.page)
        .map_err(|err| RunError::Runtime(format!("Page index out of bounds: {err}")))?;
    let blocks = TextExtractor::new(&source_doc)
        .extract_page_blocks(page_index)
        .map_err(|err| RunError::Runtime(format!("Failed to extract page text: {err}")))?;
    let title = blocks
        .iter()
        .filter(|block| normalized(&block.text) == normalized("La Cigale et la Fourmi"))
        .collect::<Vec<_>>();
    ensure(title.len() == 1, || {
        format!("expected one separated fable title, found {}", title.len())
    })?;
    ensure(
        title[0].line_structure == SourceLineStructure::Visual,
        || {
            format!(
                "the separated title must not be promoted with the stanza: {:?}",
                title[0].line_structure
            )
        },
    )?;

    let source_lines = [
        "La cigale ayant chanté",
        "Tout l'été,",
        "Se trouva fort dépourvue",
        "Quand la bise fut venue :",
        "Pas un seul petit morceau",
        "De mouche ou de vermisseau.",
        "Elle alla crier famine",
        "Chez la fourmi sa voisine,",
        "La priant de lui prêter",
        "Quelque grain pour subsister",
    ];
    let translated_lines = [
        "The cicada having sung",
        "All summer,",
        "Was found quite destitute",
        "When the north wind came:",
        "Not a single little piece",
        "Of fly or worm,",
        "She went to cry hunger",
        "At the ant's, her neighbor's,",
        "Praying her to lend him",
        "Some grain to subsist",
    ];
    ensure(source_lines.len() == translated_lines.len(), || {
        "source_lines and translated_lines length mismatch".to_string()
    })?;

    let mut matched_blocks = Vec::with_capacity(source_lines.len());
    for source in source_lines {
        let matches = blocks
            .iter()
            .enumerate()
            .filter(|(_, candidate)| normalized(&candidate.text).contains(&normalized(source)))
            .map(|(index, _)| index)
            .collect::<Vec<_>>();
        ensure(matches.len() == 1, || {
            format!(
                "expected exactly one extracted block for {source:?}, found {}",
                matches.len()
            )
        })?;
        matched_blocks.push(matches[0]);
    }
    ensure(matched_blocks.len() == source_lines.len(), || {
        "matched block count mismatch".to_string()
    })?;

    let mut test_overlays = Vec::new();
    for (block_index, block) in blocks.iter().enumerate() {
        let line_indexes = matched_blocks
            .iter()
            .enumerate()
            .filter_map(|(line_index, matched)| (*matched == block_index).then_some(line_index))
            .collect::<Vec<_>>();
        if line_indexes.is_empty() {
            continue;
        }
        ensure(
            block.bbox.x0 < block.bbox.x1
                && block.bbox.y0 < block.bbox.y1
                && [block.bbox.x0, block.bbox.y0, block.bbox.x1, block.bbox.y1]
                    .iter()
                    .all(|value| value.is_finite()),
            || {
                format!(
                    "invalid geometry for block {:?}: {:?}",
                    block.text, block.bbox
                )
            },
        )?;
        ensure(block.line_bboxes.len() == line_indexes.len(), || {
            format!(
                "source line geometry count mismatch for block {:?}: expected {}, got {}",
                block.text,
                line_indexes.len(),
                block.line_bboxes.len()
            )
        })?;
        if line_indexes.len() > 1 {
            ensure(block.text.lines().count() == line_indexes.len(), || {
                format!(
                    "multi-line extracted block lost semantic newlines: {:?}",
                    block.text
                )
            })?;
        }
        ensure(
            block.line_structure == SourceLineStructure::Semantic,
            || {
                format!(
                    "recovered fable stanza block was not semantically promoted: {:?}",
                    block.text
                )
            },
        )?;
        let source_line_bboxes = block.line_bboxes.clone();
        let translated = line_indexes
            .iter()
            .map(|index| translated_lines[*index])
            .collect::<Vec<_>>()
            .join("\n");
        test_overlays.push(TranslationOverlay {
            bbox: block.bbox,
            translated,
            font_size: block.font_size,
            alignment: block.alignment,
            source_line_bboxes,
            source_line_structure: block.line_structure,
        });
        let _ = writeln!(out, "Matched source block: {:?}", block.text);
    }

    let unique_blocks = matched_blocks.iter().collect::<HashSet<_>>().len();
    ensure(unique_blocks == test_overlays.len(), || {
        format!(
            "unique matched block count {unique_blocks} != overlay count {}",
            test_overlays.len()
        )
    })?;

    let overlay = PdfOverlay::new(OverlayOptions::default());
    let result = overlay
        .apply_overlays(&pdf_bytes, page_index, &test_overlays)
        .map_err(|err| RunError::Runtime(format!("Failed to apply overlays: {err}")))?;
    fs::write(&cli.output_path, &result)
        .map_err(|err| RunError::Runtime(format!("Failed to write output: {err}")))?;
    let _ = writeln!(out, "Wrote output to: {}", cli.output_path.display());
    let _ = writeln!(out, "Output PDF size: {} bytes", result.len());

    let doc = HayroPdf::new(Arc::new(result))
        .map_err(|err| RunError::Runtime(format!("Failed to load output PDF: {err:?}")))?;
    let page = doc
        .pages()
        .first()
        .ok_or_else(|| RunError::Runtime("No first page".to_string()))?;
    let page_dict = page.raw();
    let _ = writeln!(out, "\nOutput PDF page structure:");

    if let Some(res_dict) = page_dict.get::<HayroDict<'_>>(b"Resources") {
        let _ = writeln!(out, "Resources entries: {}", res_dict.len());
        if let Some(font_dict) = res_dict.get::<HayroDict<'_>>(b"Font") {
            let _ = writeln!(out, "Font entries:");
            for (key, val) in font_dict.entries() {
                let _ = writeln!(
                    out,
                    "  {} => {val:?}",
                    String::from_utf8_lossy(key.as_ref())
                );
            }
        }
    }

    if let Some(arr) = page_dict.get::<HayroArray<'_>>(b"Contents") {
        let streams: Vec<HayroStream<'_>> = arr.iter::<HayroStream<'_>>().collect();
        let _ = writeln!(out, "\nContents array has {} entries", streams.len());
        if let Some(stream) = streams.last() {
            let content = stream.decoded().map_or_else(
                |_| stream.raw_data().into_owned(),
                std::borrow::Cow::into_owned,
            );
            let text = String::from_utf8_lossy(&content);
            let preview: String = text.chars().take(1000).collect();
            let _ = writeln!(out, "\nLast content stream (our overlay):");
            let _ = writeln!(out, "{preview}");
        }
    } else {
        let _ = writeln!(out, "Contents is not an array");
    }

    Ok(())
}

fn main() -> ExitCode {
    let mut stdout = io::stdout().lock();
    match run(&mut stdout) {
        Ok(()) => ExitCode::SUCCESS,
        Err(RunError::Usage(msg)) => {
            let _ = writeln!(io::stderr().lock(), "{msg}");
            ExitCode::from(2)
        }
        Err(RunError::Runtime(msg)) => {
            let _ = writeln!(io::stderr().lock(), "{msg}");
            ExitCode::FAILURE
        }
    }
}
