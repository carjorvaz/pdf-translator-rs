#![allow(
    clippy::collapsible_if,
    clippy::collapsible_match,
    clippy::explicit_iter_loop,
    clippy::expect_used,
    clippy::print_stdout,
    clippy::print_stderr,
    clippy::uninlined_format_args,
    clippy::unwrap_used
)]

use pdf_translator_core::pdf::{
    OverlayOptions, PdfDocument, PdfOverlay, TextExtractor, TranslationOverlay,
};
use std::fs;
use std::path::PathBuf;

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

fn main() {
    let mut args = std::env::args_os().skip(1);
    let input = args.next().unwrap_or_else(|| {
        eprintln!("usage: debug_overlay <input.pdf> <output.pdf> <page-index>");
        std::process::exit(2);
    });
    let output = args.next().unwrap_or_else(|| {
        eprintln!("usage: debug_overlay <input.pdf> <output.pdf> <page-index>");
        std::process::exit(2);
    });
    let page: usize = args
        .next()
        .unwrap_or_else(|| {
            eprintln!("usage: debug_overlay <input.pdf> <output.pdf> <page-index>");
            std::process::exit(2);
        })
        .to_string_lossy()
        .parse()
        .unwrap_or_else(|_| {
            eprintln!("page-index must be a non-negative integer");
            std::process::exit(2);
        });
    if args.next().is_some() {
        eprintln!("usage: debug_overlay <input.pdf> <output.pdf> <page-index>");
        std::process::exit(2);
    }

    let pdf_path = PathBuf::from(input);
    let output_path = PathBuf::from(output);
    let pdf_bytes = fs::read(&pdf_path).expect("Failed to read PDF");

    println!("Input PDF size: {} bytes", pdf_bytes.len());

    let source_doc = PdfDocument::from_bytes(pdf_bytes.clone()).expect("Failed to load PDF");
    let blocks = TextExtractor::new(&source_doc)
        .extract_page_blocks(page)
        .expect("Failed to extract page text");
    let title = blocks
        .iter()
        .filter(|block| normalized(&block.text) == normalized("La Cigale et la Fourmi"))
        .collect::<Vec<_>>();
    assert_eq!(title.len(), 1, "expected one separated fable title");
    assert_eq!(
        title[0].line_structure,
        pdf_translator_core::pdf::SourceLineStructure::Visual,
        "the separated title must not be promoted with the stanza"
    );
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
    assert_eq!(source_lines.len(), translated_lines.len());

    let mut matched_blocks = Vec::with_capacity(source_lines.len());
    for source in source_lines {
        let matches = blocks
            .iter()
            .enumerate()
            .filter(|(_, candidate)| normalized(&candidate.text).contains(&normalized(source)))
            .map(|(index, _)| index)
            .collect::<Vec<_>>();
        assert_eq!(
            matches.len(),
            1,
            "expected exactly one extracted block for {source:?}, found {}",
            matches.len()
        );
        matched_blocks.push(matches[0]);
    }
    assert_eq!(matched_blocks.len(), source_lines.len());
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
        assert!(
            block.bbox.x0 < block.bbox.x1
                && block.bbox.y0 < block.bbox.y1
                && [block.bbox.x0, block.bbox.y0, block.bbox.x1, block.bbox.y1]
                    .iter()
                    .all(|value| value.is_finite()),
            "invalid geometry for block {:?}: {:?}",
            block.text,
            block.bbox
        );
        assert_eq!(
            block.line_bboxes.len(),
            line_indexes.len(),
            "source line geometry count mismatch for block {:?}",
            block.text
        );
        if line_indexes.len() > 1 {
            assert_eq!(
                block.text.lines().count(),
                line_indexes.len(),
                "multi-line extracted block lost semantic newlines: {:?}",
                block.text
            );
        }
        assert_eq!(
            block.line_structure,
            pdf_translator_core::pdf::SourceLineStructure::Semantic,
            "recovered fable stanza block was not semantically promoted: {:?}",
            block.text
        );
        let source_line_bboxes = block.line_bboxes.clone();
        let translated = line_indexes
            .iter()
            .map(|index| translated_lines[*index])
            .collect::<Vec<_>>()
            .join("\n");
        test_overlays.push(TranslationOverlay {
            bbox: block.bbox,
            original: block.text.clone(),
            translated,
            font_size: block.font_size,
            alignment: block.alignment,
            source_line_bboxes,
            source_line_structure: block.line_structure,
        });
        println!("Matched source block: {:?}", block.text);
    }
    assert_eq!(
        matched_blocks
            .iter()
            .collect::<std::collections::HashSet<_>>()
            .len(),
        test_overlays.len()
    );
    let overlay = PdfOverlay::new(OverlayOptions::default());

    let result = overlay
        .apply_overlays(&pdf_bytes, page, &test_overlays)
        .expect("Failed to apply overlays");
    fs::write(&output_path, &result).expect("Failed to write output");
    println!("Wrote output to: {}", output_path.display());
    println!("Output PDF size: {} bytes", result.len());

    // Now examine the output
    let doc = lopdf::Document::load_mem(&result).expect("Failed to load output PDF");
    let pages = doc.get_pages();
    let first_page_id = pages.get(&1).expect("No first page");
    let page_obj = doc
        .get_object(*first_page_id)
        .expect("Failed to get page object");

    if let lopdf::Object::Dictionary(page_dict) = page_obj {
        println!("\nOutput PDF page structure:");

        // Check Resources
        if let Ok(res) = page_dict.get(b"Resources") {
            if let lopdf::Object::Dictionary(res_dict) = res {
                println!("Resources entries: {}", res_dict.len());
                if let Ok(font) = res_dict.get(b"Font") {
                    if let lopdf::Object::Dictionary(font_dict) = font {
                        println!("Font entries:");
                        for (key, val) in font_dict.iter() {
                            println!("  {} => {:?}", String::from_utf8_lossy(key), val);
                        }
                    }
                }
            }
        }

        // Check Contents
        if let Ok(contents) = page_dict.get(b"Contents") {
            match contents {
                lopdf::Object::Array(arr) => {
                    println!("\nContents array has {} entries", arr.len());
                    // Show last content stream (our overlay)
                    if let Some(lopdf::Object::Reference(last_ref)) = arr.last() {
                        if let Ok(lopdf::Object::Stream(stream)) = doc.get_object(*last_ref) {
                            let content = stream
                                .decompressed_content()
                                .unwrap_or_else(|_| stream.content.clone());
                            let text = String::from_utf8_lossy(&content);
                            println!("\nLast content stream (our overlay):");
                            println!("{}", &text[..text.len().min(1000)]);
                        }
                    }
                }
                _ => println!("Contents is not an array"),
            }
        }
    }
}
