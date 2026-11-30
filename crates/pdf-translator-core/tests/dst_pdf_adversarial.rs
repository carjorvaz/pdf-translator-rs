#![allow(
    clippy::cast_possible_truncation,
    clippy::cast_precision_loss,
    clippy::expect_used,
    clippy::panic,
    clippy::too_many_lines,
    clippy::unwrap_used
)]

use std::collections::HashMap;
use std::fmt::Write as _;
use std::sync::Arc;

use hayro_syntax::{
    Pdf as HayroPdf,
    content::UntypedIter,
    object::{
        Array as HayroArray, Dict as HayroDict, MaybeRef, Number, ObjRef, Object as HayroObject,
        ObjectIdentifier,
    },
    xref::XRef,
};
use pdf_translator_core::pdf::writer::{PdfDict, PdfDoc, PdfStream, PdfVal};
use pdf_translator_core::pdf::{
    MAX_PAGE_COUNT, MAX_PDF_BYTES, combine_pdfs, extract_single_page_pdf,
};
use pdf_translator_core::{
    Error, LineStructure, OverlayOptions, PageIndex, PageRotation, PdfDocument, PdfOverlay,
    TextAlignment, TextExtractor, TranslationOverlay, ValidRect,
};

const DEFAULT_PDF_ADV_SEED: u64 = 0xAD0E_5A81_2026_0001;

fn dst_seed(default: u64) -> u64 {
    std::env::var("DST_SEED").ok().map_or(default, |raw| {
        let cleaned: String = raw.trim().chars().filter(|&c| c != '_').collect();
        let parsed = cleaned
            .strip_prefix("0x")
            .or_else(|| cleaned.strip_prefix("0X"))
            .map_or_else(
                || cleaned.parse::<u64>(),
                |hex| u64::from_str_radix(hex, 16),
            );
        parsed.unwrap_or_else(|err| panic!("invalid DST_SEED '{raw}': {err}"))
    })
}

fn dst_trials(default: usize) -> usize {
    std::env::var("DST_TRIALS").ok().map_or(default, |raw| {
        let cleaned: String = raw.trim().chars().filter(|&c| c != '_').collect();
        let parsed = cleaned
            .parse::<usize>()
            .unwrap_or_else(|err| panic!("invalid DST_TRIALS '{raw}': {err}"));
        assert!(parsed > 0, "DST_TRIALS must be >= 1, got '{raw}'");
        parsed
    })
}

struct SplitMix64(u64);

impl SplitMix64 {
    const fn new(seed: u64) -> Self {
        Self(seed)
    }

    const fn next_u64(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    fn range_usize(&mut self, lo: usize, hi: usize) -> usize {
        lo + (usize::try_from(self.next_u64()).unwrap_or(0) % (hi - lo))
    }

    fn range_f32(&mut self, lo: f32, hi: f32) -> f32 {
        let unit = ((self.next_u64() >> 40) as f32) / ((1_u32 << 24) as f32);
        lo + unit * (hi - lo)
    }
}

fn save_pdf(doc: &PdfDoc) -> Vec<u8> {
    doc.to_bytes().unwrap()
}

fn import_hayro_ref(
    xref: &XRef,
    obj_ref: ObjRef,
    doc: &mut PdfDoc,
    seen: &mut HashMap<ObjectIdentifier, u32>,
) -> u32 {
    let id = ObjectIdentifier::from(obj_ref);
    if let Some(&mapped) = seen.get(&id) {
        return mapped;
    }
    let dst_id = doc.alloc_id().unwrap();
    seen.insert(id, dst_id);
    let converted = xref.get::<HayroObject<'_>>(id).map_or(PdfVal::Null, |obj| {
        convert_hayro_val(xref, MaybeRef::NotRef(obj), doc, seen)
    });
    doc.insert_object(dst_id, converted);
    dst_id
}

fn convert_hayro_val(
    xref: &XRef,
    item: MaybeRef<HayroObject<'_>>,
    doc: &mut PdfDoc,
    seen: &mut HashMap<ObjectIdentifier, u32>,
) -> PdfVal {
    match item {
        MaybeRef::Ref(obj_ref) => PdfVal::Ref(import_hayro_ref(xref, obj_ref, doc, seen)),
        MaybeRef::NotRef(obj) => match obj {
            HayroObject::Null(_) => PdfVal::Null,
            HayroObject::Boolean(b) => PdfVal::Bool(b),
            HayroObject::Number(n) => {
                let s = format!("{n}");
                if s.contains(['.', 'e', 'E']) {
                    PdfVal::Real(n.as_f64())
                } else {
                    PdfVal::Int(n.as_i64())
                }
            }
            HayroObject::Name(n) => PdfVal::Name(n.as_ref().to_vec()),
            HayroObject::String(s) => PdfVal::Str(s.as_bytes().to_vec()),
            HayroObject::Array(arr) => PdfVal::Array(
                arr.raw_iter()
                    .map(|el| convert_hayro_val(xref, el, doc, seen))
                    .collect(),
            ),
            HayroObject::Dict(dict) => {
                let mut out = PdfDict::new();
                for (k, v) in dict.entries() {
                    out.set(k.as_ref().to_vec(), convert_hayro_val(xref, v, doc, seen));
                }
                PdfVal::Dict(out)
            }
            HayroObject::Stream(stream) => {
                let mut out = PdfDict::new();
                for (k, v) in stream.dict().entries() {
                    if k.as_ref() != b"Length" {
                        out.set(k.as_ref().to_vec(), convert_hayro_val(xref, v, doc, seen));
                    }
                }
                PdfVal::Stream(PdfStream::raw(out, stream.raw_data().into_owned()))
            }
        },
    }
}

fn build_blank_multipage_pdf(page_count: usize) -> Vec<u8> {
    let mut doc = PdfDoc::new();
    let tree_id = doc.alloc_id().unwrap();
    let content_id = doc
        .add_object(PdfStream::new(PdfDict::new(), Vec::new()))
        .unwrap();
    let media_box = PdfVal::Array(vec![0.into(), 0.into(), 200.into(), 200.into()]);

    let mut kids = Vec::with_capacity(page_count);
    for _ in 0..page_count {
        let page_id = doc
            .add_object(PdfDict::from_iter([
                ("Type", PdfVal::name(b"Page")),
                ("Parent", PdfVal::Ref(tree_id)),
                ("Contents", PdfVal::Ref(content_id)),
                ("Resources", PdfVal::Dict(PdfDict::new())),
            ]))
            .unwrap();
        kids.push(PdfVal::Ref(page_id));
    }

    doc.insert_object(
        tree_id,
        PdfDict::from_iter([
            ("Type", PdfVal::name(b"Pages")),
            ("Kids", PdfVal::Array(kids)),
            ("Count", PdfVal::Int(i64::try_from(page_count).unwrap())),
            ("MediaBox", media_box),
        ]),
    );
    let catalog_id = doc
        .add_object(PdfDict::from_iter([
            ("Type", PdfVal::name(b"Catalog")),
            ("Pages", PdfVal::Ref(tree_id)),
        ]))
        .unwrap();
    doc.set_root(catalog_id);
    save_pdf(&doc)
}

fn build_single_page_pdf_with_helvetica(
    media_box: [f32; 4],
    crop_box: Option<[f32; 4]>,
    rotation: Option<i64>,
    content: &[u8],
) -> Vec<u8> {
    let mut doc = PdfDoc::new();
    let tree_id = doc.alloc_id().unwrap();
    let font_id = doc
        .add_object(PdfDict::from_iter([
            ("Type", PdfVal::name(b"Font")),
            ("Subtype", PdfVal::name(b"Type1")),
            ("BaseFont", PdfVal::name(b"Helvetica")),
        ]))
        .unwrap();
    let resources = PdfDict::from_iter([(
        "Font",
        PdfVal::Dict(PdfDict::from_iter([("F1", PdfVal::Ref(font_id))])),
    )]);
    let content_id = doc
        .add_object(PdfStream::new(PdfDict::new(), content.to_vec()))
        .unwrap();
    let mut page_dict = PdfDict::from_iter([
        ("Type", PdfVal::name(b"Page")),
        ("Parent", PdfVal::Ref(tree_id)),
        ("Contents", PdfVal::Ref(content_id)),
        ("Resources", PdfVal::Dict(resources)),
        (
            "MediaBox",
            PdfVal::Array(media_box.into_iter().map(PdfVal::from).collect()),
        ),
    ]);
    if let Some(crop) = crop_box {
        page_dict.set(
            b"CropBox",
            PdfVal::Array(crop.into_iter().map(PdfVal::from).collect()),
        );
    }
    if let Some(rot) = rotation {
        page_dict.set(b"Rotate", PdfVal::Int(rot));
    }
    let page_id = doc.add_object(page_dict).unwrap();
    doc.insert_object(
        tree_id,
        PdfDict::from_iter([
            ("Type", PdfVal::name(b"Pages")),
            ("Kids", PdfVal::Array(vec![PdfVal::Ref(page_id)])),
            ("Count", PdfVal::Int(1)),
        ]),
    );
    let catalog_id = doc
        .add_object(PdfDict::from_iter([
            ("Type", PdfVal::name(b"Catalog")),
            ("Pages", PdfVal::Ref(tree_id)),
        ]))
        .unwrap();
    doc.set_root(catalog_id);
    save_pdf(&doc)
}

#[test]
fn dst_seeded_pdf_mutation_and_size_page_bounds() {
    let base_seed = dst_seed(DEFAULT_PDF_ADV_SEED);
    let trials = dst_trials(80);
    let mut rng = SplitMix64::new(base_seed ^ 0x1001_0001);

    let sample_text_pdf = build_single_page_pdf_with_helvetica(
        [0.0, 0.0, 400.0, 300.0],
        None,
        None,
        b"BT /F1 12 Tf 40 240 Td (Adversarial base text) Tj ET\n",
    );
    let overlaid_pdf = PdfOverlay::new(OverlayOptions::default())
        .apply_overlays(
            &sample_text_pdf,
            PageIndex::new(0),
            &[TranslationOverlay::from_typed(
                ValidRect::try_new(30.0, 30.0, 320.0, 80.0).unwrap(),
                "Overlaid text sample".to_string(),
                12.0,
                TextAlignment::Left,
                LineStructure::Visual,
            )],
        )
        .unwrap();
    let corpus = [
        include_bytes!("fixtures/test.pdf").to_vec(),
        sample_text_pdf,
        overlaid_pdf,
    ];

    let overlay_engine = PdfOverlay::new(OverlayOptions::default());
    let probe_overlay = [TranslationOverlay::from_typed(
        ValidRect::try_new(20.0, 20.0, 200.0, 60.0).unwrap(),
        "Probe".to_string(),
        12.0,
        TextAlignment::Left,
        LineStructure::Visual,
    )];

    for trial in 0..trials {
        let base = &corpus[rng.range_usize(0, corpus.len())];
        let mut mutated = base.clone();
        match rng.range_usize(0, 5) {
            0 => {
                let flips = rng.range_usize(1, 16);
                for _ in 0..flips {
                    let idx = rng.range_usize(0, mutated.len());
                    mutated[idx] ^= 1_u8 << rng.range_usize(0, 8);
                }
            }
            1 => {
                let cut = rng.range_usize(0, mutated.len().max(1));
                mutated.truncate(cut);
            }
            2 => {
                let start = rng.range_usize(0, mutated.len());
                let end = (start + rng.range_usize(1, 64)).min(mutated.len());
                for b in &mut mutated[start..end] {
                    *b = rng.next_u64() as u8;
                }
            }
            3 => {
                let prefix_len = rng.range_usize(1, 32);
                let mut prefixed = vec![b'X'; prefix_len];
                prefixed.extend_from_slice(&mutated);
                mutated = prefixed;
            }
            _ => {
                let len = rng.range_usize(0, 256);
                mutated = (0..len).map(|_| rng.next_u64() as u8).collect();
            }
        }

        if let Ok(doc) = PdfDocument::from_bytes(mutated) {
            assert!(
                doc.page_count() >= 1 && doc.page_count() <= MAX_PAGE_COUNT,
                "DST_SEED={base_seed:#018x} trial={trial}: invalid page count {}",
                doc.page_count()
            );
            let page0 = doc.page_index(0).unwrap();
            let _ = TextExtractor::new(&doc).extract_page_blocks(page0);
            let _ = overlay_engine.apply_overlays(doc.bytes(), page0, &probe_overlay);
        }
    }

    // Oversized MAX_PDF_BYTES rejection via sparse file (0 disk blocks allocated).
    let oversized = tempfile::NamedTempFile::new().unwrap();
    oversized
        .as_file()
        .set_len((MAX_PDF_BYTES as u64) + 1)
        .unwrap();
    let size_err = PdfDocument::from_file(oversized.path()).unwrap_err();
    assert!(
        matches!(&size_err, Error::PdfOpen(msg) if msg.contains("exceeds the limit")),
        "unexpected oversized PDF error: {size_err:?}"
    );

    // Non-regular input path rejected cleanly.
    let dir = tempfile::tempdir().unwrap();
    let dir_err = PdfDocument::from_file(dir.path()).unwrap_err();
    assert!(
        matches!(&dir_err, Error::PdfOpen(msg) if msg.contains("not a regular file")),
        "unexpected directory PDF error: {dir_err:?}"
    );

    // Zero-page and (> MAX_PAGE_COUNT) documents rejected cleanly.
    let empty_pages = build_blank_multipage_pdf(0);
    assert!(
        matches!(PdfDocument::from_bytes(empty_pages), Err(Error::PdfOpen(msg)) if msg.contains("no pages"))
    );
    let too_many_pages = build_blank_multipage_pdf(MAX_PAGE_COUNT + 1);
    let pages_err = PdfDocument::from_bytes(too_many_pages).unwrap_err();
    assert!(
        matches!(&pages_err, Error::PdfOpen(msg) if msg.contains("exceeding the limit")),
        "unexpected page limit error: {pages_err:?}"
    );
}

#[test]
fn dst_deep_pdf_nesting_zero_stack_overflow_dos() {
    // Construct deeply nested Array and Dictionary objects exceeding MAX_PDF_OBJECT_DEPTH (128)
    // and verify apply_overlays, extract_single_page_pdf, combine_pdfs, and PdfDocument::from_bytes
    // terminate cleanly with zero stack overflow.
    let build_nested_pdf = |nest_depth: usize| -> Vec<u8> {
        let mut doc = PdfDoc::new();
        let tree_id = doc.alloc_id().unwrap();
        let content_id = doc
            .add_object(PdfStream::new(PdfDict::new(), Vec::new()))
            .unwrap();
        let target_id = doc.add_object(PdfVal::Int(42)).unwrap();

        let mut deep_array = PdfVal::Ref(target_id);
        for _ in 0..nest_depth {
            deep_array = PdfVal::Array(vec![deep_array]);
        }
        let deep_arr_id = doc.add_object(deep_array).unwrap();

        let mut deep_dict = PdfVal::Ref(target_id);
        for _ in 0..nest_depth {
            deep_dict = PdfVal::Dict(PdfDict::from_iter([("N", deep_dict)]));
        }
        let deep_dict_id = doc.add_object(deep_dict).unwrap();

        let font_stream_id = doc
            .add_object(PdfStream::new(PdfDict::new(), b"fake-ttf".to_vec()))
            .unwrap();
        let font_desc_id = doc
            .add_object(PdfDict::from_iter([
                ("Type", PdfVal::name(b"FontDescriptor")),
                ("FontName", PdfVal::name(b"NestedFont")),
                ("FontFile2", PdfVal::Ref(font_stream_id)),
                ("DeepMeta", PdfVal::Ref(deep_dict_id)),
            ]))
            .unwrap();

        let resources = PdfDict::from_iter([
            ("DeepArr", PdfVal::Ref(deep_arr_id)),
            ("DeepDict", PdfVal::Ref(deep_dict_id)),
            ("DescRef", PdfVal::Ref(font_desc_id)),
        ]);
        let page_id = doc
            .add_object(PdfDict::from_iter([
                ("Type", PdfVal::name(b"Page")),
                ("Parent", PdfVal::Ref(tree_id)),
                ("Contents", PdfVal::Ref(content_id)),
                ("Resources", PdfVal::Dict(resources)),
                (
                    "MediaBox",
                    PdfVal::Array(vec![0.into(), 0.into(), 300.into(), 200.into()]),
                ),
            ]))
            .unwrap();
        doc.insert_object(
            tree_id,
            PdfDict::from_iter([
                ("Type", PdfVal::name(b"Pages")),
                ("Kids", PdfVal::Array(vec![PdfVal::Ref(page_id)])),
                ("Count", PdfVal::Int(1)),
            ]),
        );
        let catalog_id = doc
            .add_object(PdfDict::from_iter([
                ("Type", PdfVal::name(b"Catalog")),
                ("Pages", PdfVal::Ref(tree_id)),
            ]))
            .unwrap();
        doc.set_root(catalog_id);
        save_pdf(&doc)
    };

    let overlay_engine = PdfOverlay::new(OverlayOptions::default());
    let overlay = [TranslationOverlay::from_typed(
        ValidRect::try_new(20.0, 20.0, 240.0, 60.0).unwrap(),
        "Deep nesting ok".to_string(),
        12.0,
        TextAlignment::Left,
        LineStructure::Visual,
    )];

    // Depth 170 (> MAX_PDF_OBJECT_DEPTH = 128) and extreme depth 500 must never stack-overflow.
    for depth in [170_usize, 500] {
        let nested_pdf = build_nested_pdf(depth);
        let _ = PdfDocument::from_bytes(nested_pdf.clone());
        let extracted = extract_single_page_pdf(&nested_pdf, PageIndex::new(0))
            .unwrap_or_else(|e| panic!("depth {depth}: extract_single_page_pdf failed: {e}"));
        assert!(!extracted.is_empty());

        let overlaid = overlay_engine
            .apply_overlays(&nested_pdf, PageIndex::new(0), &overlay)
            .unwrap_or_else(|e| panic!("depth {depth}: apply_overlays failed: {e}"));

        let combined = combine_pdfs(&[overlaid.clone(), overlaid])
            .unwrap_or_else(|e| panic!("depth {depth}: combine_pdfs failed: {e}"));
        let reopened = PdfDocument::from_bytes(combined).unwrap();
        assert_eq!(reopened.page_count(), 2);
    }

    // Inline depth-170 nesting inside the Page dictionary itself must never panic or overflow.
    let mut inline_doc = PdfDoc::new();
    let tree_id = inline_doc.alloc_id().unwrap();
    let content_id = inline_doc
        .add_object(PdfStream::new(PdfDict::new(), Vec::new()))
        .unwrap();
    let mut inline_arr = PdfVal::Int(1);
    for _ in 0..170 {
        inline_arr = PdfVal::Array(vec![inline_arr]);
    }
    let page_id = inline_doc
        .add_object(PdfDict::from_iter([
            ("Type", PdfVal::name(b"Page")),
            ("Parent", PdfVal::Ref(tree_id)),
            ("Contents", PdfVal::Ref(content_id)),
            (
                "Resources",
                PdfVal::Dict(PdfDict::from_iter([("Deep", inline_arr)])),
            ),
            (
                "MediaBox",
                PdfVal::Array(vec![0.into(), 0.into(), 300.into(), 200.into()]),
            ),
        ]))
        .unwrap();
    inline_doc.insert_object(
        tree_id,
        PdfDict::from_iter([
            ("Type", PdfVal::name(b"Pages")),
            ("Kids", PdfVal::Array(vec![PdfVal::Ref(page_id)])),
            ("Count", PdfVal::Int(1)),
        ]),
    );
    let catalog_id = inline_doc
        .add_object(PdfDict::from_iter([
            ("Type", PdfVal::name(b"Catalog")),
            ("Pages", PdfVal::Ref(tree_id)),
        ]))
        .unwrap();
    inline_doc.set_root(catalog_id);
    let inline_bytes = save_pdf(&inline_doc);
    let _ = PdfDocument::from_bytes(inline_bytes.clone());
    let _ = extract_single_page_pdf(&inline_bytes, PageIndex::new(0));
    let _ = overlay_engine.apply_overlays(&inline_bytes, PageIndex::new(0), &overlay);
}

#[test]
fn dst_cyclic_parent_boxes_rotate_and_long_indirect_chains() {
    let overlay_engine = PdfOverlay::new(OverlayOptions::default());
    let sample_overlay = [TranslationOverlay::from_typed(
        ValidRect::try_new(10.0, 10.0, 150.0, 50.0).unwrap(),
        "Test".to_string(),
        12.0,
        TextAlignment::Left,
        LineStructure::Visual,
    )];

    let base_page_doc = || -> (PdfDoc, u32, u32) {
        let mut doc = PdfDoc::new();
        let tree_id = doc.alloc_id().unwrap();
        let content_id = doc
            .add_object(PdfStream::new(PdfDict::new(), Vec::new()))
            .unwrap();
        let page_id = doc
            .add_object(PdfDict::from_iter([
                ("Type", PdfVal::name(b"Page")),
                ("Parent", PdfVal::Ref(tree_id)),
                ("Contents", PdfVal::Ref(content_id)),
                ("Resources", PdfVal::Dict(PdfDict::new())),
                (
                    "MediaBox",
                    PdfVal::Array(vec![0.into(), 0.into(), 300.into(), 200.into()]),
                ),
            ]))
            .unwrap();
        doc.insert_object(
            tree_id,
            PdfDict::from_iter([
                ("Type", PdfVal::name(b"Pages")),
                ("Kids", PdfVal::Array(vec![PdfVal::Ref(page_id)])),
                ("Count", PdfVal::Int(1)),
            ]),
        );
        let catalog_id = doc
            .add_object(PdfDict::from_iter([
                ("Type", PdfVal::name(b"Catalog")),
                ("Pages", PdfVal::Ref(tree_id)),
            ]))
            .unwrap();
        doc.set_root(catalog_id);
        (doc, tree_id, page_id)
    };

    // 1. Cyclic /Parent chain.
    {
        let (mut doc, tree_id, _) = base_page_doc();
        let mid_id = doc
            .add_object(PdfDict::from_iter([
                ("Type", PdfVal::name(b"Pages")),
                ("Parent", PdfVal::Ref(tree_id)),
            ]))
            .unwrap();
        doc.get_mut(tree_id)
            .unwrap()
            .as_dict_mut()
            .unwrap()
            .set(b"Parent", PdfVal::Ref(mid_id));
        let bytes = save_pdf(&doc);
        let err = overlay_engine
            .apply_overlays(&bytes, PageIndex::new(0), &sample_overlay)
            .unwrap_err();
        assert!(err.to_string().contains("Cycle in page Parent"), "{err}");
        let ext_err = extract_single_page_pdf(&bytes, PageIndex::new(0)).unwrap_err();
        assert!(
            ext_err.to_string().contains("Cycle in page Parent"),
            "{ext_err}"
        );
    }

    // 2. Long /Parent chain (> MAX_INDIRECT_CHAIN_DEPTH = 64).
    {
        let (mut doc, tree_id, _) = base_page_doc();
        let mut cur = tree_id;
        for _ in 0..70 {
            let next_parent = doc
                .add_object(PdfDict::from_iter([("Type", PdfVal::name(b"Pages"))]))
                .unwrap();
            doc.get_mut(cur)
                .unwrap()
                .as_dict_mut()
                .unwrap()
                .set(b"Parent", PdfVal::Ref(next_parent));
            cur = next_parent;
        }
        let bytes = save_pdf(&doc);
        let err = overlay_engine
            .apply_overlays(&bytes, PageIndex::new(0), &sample_overlay)
            .unwrap_err();
        assert!(err.to_string().contains("maximum depth"), "{err}");
        let ext_err = extract_single_page_pdf(&bytes, PageIndex::new(0)).unwrap_err();
        assert!(ext_err.to_string().contains("maximum depth"), "{ext_err}");
    }

    // 3. Cyclic /MediaBox, /CropBox, /Rotate indirect-ref-as-object-body rejected cleanly.
    for attr in ["MediaBox", "CropBox", "Rotate"] {
        let (mut doc, _, page_id) = base_page_doc();
        let a = doc.alloc_id().unwrap();
        let b = doc.alloc_id().unwrap();
        doc.insert_object(a, PdfVal::Ref(b));
        doc.insert_object(b, PdfVal::Ref(a));
        let cycle_err = doc.resolve_indirect_id(a, attr).unwrap_err();
        assert!(
            cycle_err
                .to_string()
                .contains(&format!("Cycle while resolving {attr}")),
            "PdfDoc {attr} cycle -> {cycle_err}"
        );
        doc.get_mut(page_id)
            .unwrap()
            .as_dict_mut()
            .unwrap()
            .set(attr, PdfVal::Ref(a));
        let bytes = save_pdf(&doc);
        let err = overlay_engine
            .apply_overlays(&bytes, PageIndex::new(0), &sample_overlay)
            .unwrap_err();
        assert!(
            matches!(err, Error::PdfStructure(_) | Error::PdfOpen(_)),
            "{attr} cyclic indirect body must fail cleanly, got: {err}"
        );
    }

    // 4. Long indirect reference chains (> MAX_INDIRECT_CHAIN_DEPTH = 64) for /MediaBox, /CropBox, /Rotate.
    for (attr, leaf) in [
        (
            "MediaBox",
            PdfVal::Array(vec![0.into(), 0.into(), 300.into(), 200.into()]),
        ),
        (
            "CropBox",
            PdfVal::Array(vec![0.into(), 0.into(), 300.into(), 200.into()]),
        ),
        ("Rotate", PdfVal::Int(90)),
    ] {
        let (mut doc, _, page_id) = base_page_doc();
        let mut target = doc.add_object(leaf).unwrap();
        for _ in 0..70 {
            target = doc.add_object(PdfVal::Ref(target)).unwrap();
        }
        let depth_err = doc.resolve_indirect_id(target, attr).unwrap_err();
        assert!(
            depth_err.to_string().contains("maximum depth"),
            "PdfDoc {attr} chain -> {depth_err}"
        );
        doc.get_mut(page_id)
            .unwrap()
            .as_dict_mut()
            .unwrap()
            .set(attr, PdfVal::Ref(target));
        let bytes = save_pdf(&doc);
        let err = overlay_engine
            .apply_overlays(&bytes, PageIndex::new(0), &sample_overlay)
            .unwrap_err();
        assert!(
            matches!(err, Error::PdfStructure(_) | Error::PdfOpen(_)),
            "{attr} deep indirect body must fail cleanly, got: {err}"
        );
    }

    // 5. Invalid /Rotate (45 deg), non-numeric /MediaBox, missing /MediaBox.
    {
        let bad_rot =
            build_single_page_pdf_with_helvetica([0.0, 0.0, 300.0, 200.0], None, Some(45), b"");
        let err = overlay_engine
            .apply_overlays(&bad_rot, PageIndex::new(0), &sample_overlay)
            .unwrap_err();
        assert!(err.to_string().contains("multiple of 90"), "{err}");

        let (mut doc, _, page_id) = base_page_doc();
        doc.get_mut(page_id).unwrap().as_dict_mut().unwrap().set(
            b"MediaBox",
            PdfVal::Array(vec![0.into(), 0.into(), PdfVal::name(b"NaN"), 200.into()]),
        );
        assert!(
            overlay_engine
                .apply_overlays(&save_pdf(&doc), PageIndex::new(0), &sample_overlay)
                .is_err()
        );

        let (mut doc2, _, page_id2) = base_page_doc();
        doc2.get_mut(page_id2)
            .unwrap()
            .as_dict_mut()
            .unwrap()
            .remove(b"MediaBox");
        assert!(
            overlay_engine
                .apply_overlays(&save_pdf(&doc2), PageIndex::new(0), &sample_overlay)
                .is_err()
        );
    }
}

#[test]
fn dst_seeded_inverted_and_degenerate_cropbox_mediabox_geometry() {
    let base_seed = dst_seed(DEFAULT_PDF_ADV_SEED);
    let trials = dst_trials(16);
    let mut rng = SplitMix64::new(base_seed ^ 0x2002_0002);
    let rotations = [
        PageRotation::Deg0,
        PageRotation::Deg90,
        PageRotation::Deg180,
        PageRotation::Deg270,
    ];
    let engine = PdfOverlay::new(OverlayOptions::default());

    for trial in 0..trials {
        let rot = rotations[trial % rotations.len()];
        let x0 = rng.range_f32(-30.0, 30.0);
        let y0 = rng.range_f32(-30.0, 30.0);
        let w = rng.range_f32(240.0, 460.0);
        let h = rng.range_f32(260.0, 520.0);
        let x1 = x0 + w;
        let y1 = y0 + h;

        let media = match trial % 3 {
            0 => [x1, y1, x0, y0],
            1 => [x1, y0, x0, y1],
            _ => [x0, y1, x1, y0],
        };
        // CropBox slightly extends past MediaBox on one corner and is inverted too;
        // ISO 32000-1 requires normalizing corners and intersecting CropBox with MediaBox.
        let crop = [x1 + 25.0, y1 - 15.0, x0 + 15.0, y0 - 20.0];

        let pdf =
            build_single_page_pdf_with_helvetica(media, Some(crop), Some(rot.as_degrees()), b"");
        let label = format!("Inverted box trial {trial}");
        let out = engine
            .apply_overlays(
                &pdf,
                PageIndex::new(0),
                &[TranslationOverlay::from_typed(
                    ValidRect::try_new(20.0, 20.0, 180.0, 65.0).unwrap(),
                    label.clone(),
                    12.0,
                    TextAlignment::Left,
                    LineStructure::Visual,
                )],
            )
            .unwrap_or_else(|e| {
                panic!("DST_SEED={base_seed:#018x} trial={trial}: inverted box overlay failed: {e}")
            });

        let reopened = PdfDocument::from_bytes(out).unwrap();
        let blocks = TextExtractor::new(&reopened)
            .extract_page_blocks(PageIndex::new(0))
            .unwrap();
        assert!(
            blocks.iter().any(|b| b.text == label),
            "DST_SEED={base_seed:#018x} trial={trial}: overlaid text missing from {blocks:?}"
        );
    }

    let sample_overlay = [TranslationOverlay::from_typed(
        ValidRect::try_new(10.0, 10.0, 80.0, 40.0).unwrap(),
        "Reject".to_string(),
        12.0,
        TextAlignment::Left,
        LineStructure::Visual,
    )];

    // Disjoint CropBox and MediaBox must error cleanly.
    let disjoint = build_single_page_pdf_with_helvetica(
        [0.0, 0.0, 200.0, 200.0],
        Some([250.0, 250.0, 400.0, 400.0]),
        None,
        b"",
    );
    let err = engine
        .apply_overlays(&disjoint, PageIndex::new(0), &sample_overlay)
        .unwrap_err();
    assert!(
        err.to_string()
            .contains("CropBox does not intersect MediaBox"),
        "unexpected disjoint box error: {err}"
    );

    // Zero-width / zero-height degenerate MediaBox & CropBox rejected cleanly.
    for (media, crop) in [
        ([0.0, 0.0, 0.0, 200.0], None),
        ([10.0, 20.0, 10.0, 20.0], None),
        ([0.0, 0.0, 200.0, 200.0], Some([50.0, 50.0, 50.0, 120.0])),
    ] {
        let deg = build_single_page_pdf_with_helvetica(media, crop, None, b"");
        assert!(
            engine
                .apply_overlays(&deg, PageIndex::new(0), &sample_overlay)
                .is_err()
        );
    }
}

#[test]
fn dst_seeded_stext_clustering_gutters_rtl_dedup_and_bounds() {
    let base_seed = dst_seed(DEFAULT_PDF_ADV_SEED);
    let trials = dst_trials(8);
    let mut rng = SplitMix64::new(base_seed ^ 0x3003_0003);

    // 1. Seeded multi-column gutter separation: left & right columns never merge across a wide gutter.
    for trial in 0..trials {
        let rows = rng.range_usize(2, 5);
        let gutter_x = rng.range_f32(310.0, 360.0);
        let mut content = String::new();
        for row in 0..rows {
            let y = (row as f32).mul_add(-16.0, 680.0);
            let _ = writeln!(
                content,
                "BT /F1 12 Tf 1 0 0 1 40 {y} Tm (LeftCol{trial}R{row}) Tj ET"
            );
            let _ = writeln!(
                content,
                "BT /F1 12 Tf 1 0 0 1 {gutter_x} {y} Tm (RightCol{trial}R{row}) Tj ET"
            );
        }
        let pdf = build_single_page_pdf_with_helvetica(
            [0.0, 0.0, 612.0, 792.0],
            None,
            None,
            content.as_bytes(),
        );
        let doc = PdfDocument::from_bytes(pdf).unwrap();
        let blocks = TextExtractor::new(&doc)
            .extract_page_blocks(PageIndex::new(0))
            .unwrap();
        assert_eq!(
            blocks.len(),
            2,
            "DST_SEED={base_seed:#018x} trial={trial}: expected 2 separated columns, got {blocks:?}"
        );
        for block in &blocks {
            let has_left = block.text.contains("LeftCol");
            let has_right = block.text.contains("RightCol");
            assert!(
                has_left ^ has_right,
                "DST_SEED={base_seed:#018x} trial={trial}: column gutter bridged into one block: {:?}",
                block.text
            );
        }
    }

    // 2. Fill+Stroke (0 Tr followed by 1 Tr) and faux-bold overprint deduplication.
    let dedup_stream = "\
        BT /F1 12 Tf 0 Tr 1 0 0 1 50 650 Tm (FillStrokeText) Tj ET\n\
        BT /F1 12 Tf 1 Tr 1 0 0 1 50 650 Tm (FillStrokeText) Tj ET\n\
        BT /F1 12 Tf 0 Tr 1 0 0 1 50 560 Tm (FauxBoldWord) Tj ET\n\
        BT /F1 12 Tf 0 Tr 1 0 0 1 50.8 560 Tm (FauxBoldWord) Tj ET\n";
    let dedup_pdf = build_single_page_pdf_with_helvetica(
        [0.0, 0.0, 500.0, 720.0],
        None,
        None,
        dedup_stream.as_bytes(),
    );
    let dedup_doc = PdfDocument::from_bytes(dedup_pdf).unwrap();
    let dedup_blocks = TextExtractor::new(&dedup_doc)
        .extract_page_blocks(PageIndex::new(0))
        .unwrap();
    let dedup_texts: Vec<&str> = dedup_blocks.iter().map(|b| b.text.as_str()).collect();
    assert_eq!(
        dedup_texts,
        vec!["FillStrokeText", "FauxBoldWord"],
        "Fill+Stroke or faux-bold dedup failed: {dedup_texts:?}"
    );

    // 3. RTL visual-to-logical reversal in stext.rs (descending-X stream order -> logical Hebrew).
    let blank = build_single_page_pdf_with_helvetica([0.0, 0.0, 400.0, 300.0], None, None, b"");
    let hebrew_seed_pdf = PdfOverlay::new(OverlayOptions {
        language: Some("he".to_string()),
        ..OverlayOptions::default()
    })
    .apply_overlays(
        &blank,
        PageIndex::new(0),
        &[TranslationOverlay::from_typed(
            ValidRect::try_new(40.0, 40.0, 320.0, 100.0).unwrap(),
            "שלום".to_string(),
            16.0,
            TextAlignment::Right,
            LineStructure::Visual,
        )],
    )
    .unwrap();
    let seed_hayro = HayroPdf::new(Arc::new(hebrew_seed_pdf)).unwrap();
    let seed_page = &seed_hayro.pages()[0];
    let plain = seed_page.page_stream().unwrap();
    let mut visual_cids: Vec<[u8; 2]> = Vec::new();
    let mut iter = UntypedIter::new(plain);
    while let Some(instr) = iter.next() {
        let op: &[u8] = instr.operator;
        if op == b"TJ"
            && let Some(HayroObject::Array(items)) = instr.operands().next()
        {
            for item in items.iter::<HayroObject<'_>>() {
                if let HayroObject::String(s) = item {
                    for pair in s.as_bytes().chunks_exact(2) {
                        visual_cids.push([pair[0], pair[1]]);
                    }
                }
            }
        }
    }
    assert_eq!(visual_cids.len(), 4, "expected 4 Hebrew CIDs for שלום");

    // Rename font resource to /FCustom so PDFTranslator ActualText bypass does not activate,
    // and emit the 4 Hebrew glyphs right-to-left (descending X in stream order: ש, ל, ו, ם).
    let hebrew_font_ref = seed_page
        .raw()
        .get::<HayroDict<'_>>(b"Resources")
        .unwrap()
        .get::<HayroDict<'_>>(b"Font")
        .unwrap()
        .get_ref(b"FTransHebrew")
        .unwrap();
    let mut rtl_doc = PdfDoc::new();
    let rtl_tree_id = rtl_doc.alloc_id().unwrap();
    let mut imported_ids = HashMap::new();
    let imported_font_id = import_hayro_ref(
        seed_hayro.xref(),
        hebrew_font_ref,
        &mut rtl_doc,
        &mut imported_ids,
    );
    let mut rtl_stream = String::from("BT\n/FCustom 16 Tf\n");
    for (idx, cid) in visual_cids.iter().rev().enumerate() {
        let x = 280 - i32::try_from(idx).unwrap() * 6;
        let _ = writeln!(
            rtl_stream,
            "1 0 0 1 {x} 200 Tm <{:02X}{:02X}> Tj",
            cid[0], cid[1]
        );
    }
    rtl_stream.push_str("ET\n");
    let new_content_id = rtl_doc
        .add_object(PdfStream::new(PdfDict::new(), rtl_stream.into_bytes()))
        .unwrap();
    let rtl_page_id = rtl_doc
        .add_object(PdfDict::from_iter([
            ("Type", PdfVal::name(b"Page")),
            ("Parent", PdfVal::Ref(rtl_tree_id)),
            ("Contents", PdfVal::Ref(new_content_id)),
            (
                "Resources",
                PdfVal::Dict(PdfDict::from_iter([(
                    "Font",
                    PdfVal::Dict(PdfDict::from_iter([(
                        "FCustom",
                        PdfVal::Ref(imported_font_id),
                    )])),
                )])),
            ),
            (
                "MediaBox",
                PdfVal::Array(vec![0.into(), 0.into(), 400.into(), 300.into()]),
            ),
        ]))
        .unwrap();
    rtl_doc.insert_object(
        rtl_tree_id,
        PdfDict::from_iter([
            ("Type", PdfVal::name(b"Pages")),
            ("Kids", PdfVal::Array(vec![PdfVal::Ref(rtl_page_id)])),
            ("Count", PdfVal::Int(1)),
        ]),
    );
    let rtl_catalog_id = rtl_doc
        .add_object(PdfDict::from_iter([
            ("Type", PdfVal::name(b"Catalog")),
            ("Pages", PdfVal::Ref(rtl_tree_id)),
        ]))
        .unwrap();
    rtl_doc.set_root(rtl_catalog_id);
    let rtl_pdf = PdfDocument::from_bytes(save_pdf(&rtl_doc)).unwrap();
    let rtl_blocks = TextExtractor::new(&rtl_pdf)
        .extract_page_blocks(PageIndex::new(0))
        .unwrap();
    assert_eq!(rtl_blocks.len(), 1);
    assert_eq!(
        rtl_blocks[0].text, "שלום",
        "stext.rs must reverse visual right-to-left Hebrew stream order back to logical order"
    );

    // 4. Marked content nesting (> MAX_MARKED_CONTENT_DEPTH = 128), oversized ActualText (> 1 MiB),
    // and dense glyph-count stress without panics or quadratic slowdown.
    let mut deep_bmc = String::new();
    for _ in 0..200 {
        deep_bmc.push_str("/Artifact BMC\n");
    }
    deep_bmc.push_str("BT /F1 12 Tf 1 0 0 1 40 200 Tm (SurvivedDeepBMC) Tj ET\n");
    for _ in 0..240 {
        deep_bmc.push_str("EMC\n");
    }
    let deep_bmc_pdf = build_single_page_pdf_with_helvetica(
        [0.0, 0.0, 400.0, 300.0],
        None,
        None,
        deep_bmc.as_bytes(),
    );
    let deep_doc = PdfDocument::from_bytes(deep_bmc_pdf).unwrap();
    let deep_blocks = TextExtractor::new(&deep_doc)
        .extract_page_blocks(PageIndex::new(0))
        .unwrap();
    assert!(
        deep_blocks
            .iter()
            .any(|b| b.text.contains("SurvivedDeepBMC")),
        "expected text after deep BMC nesting: {deep_blocks:?}"
    );

    // Oversized ActualText (> MAX_ACTUAL_TEXT_STRING_BYTES = 1 MiB) is ignored cleanly without OOM/panic.
    // 524_400 UTF-16BE units = 1_048_800 bytes (> 1 MiB MAX_ACTUAL_TEXT_STRING_BYTES).
    let mut huge_actual_stream = String::with_capacity(128 + 524_400 * 4);
    huge_actual_stream.push_str("/Span << /PDFTranslator true /ActualText <FEFF");
    for _ in 0..524_400 {
        huge_actual_stream.push_str("0041");
    }
    huge_actual_stream
        .push_str("> >> BDC\nBT /F1 14 Tf 1 0 0 1 40 200 Tm (FallbackGlyphText) Tj ET\nEMC\n");
    let big_pdf_bytes = build_single_page_pdf_with_helvetica(
        [0.0, 0.0, 400.0, 300.0],
        None,
        None,
        huge_actual_stream.as_bytes(),
    );
    let big_doc = PdfDocument::from_bytes(big_pdf_bytes).unwrap();
    let big_blocks = TextExtractor::new(&big_doc)
        .extract_page_blocks(PageIndex::new(0))
        .unwrap();
    assert!(
        big_blocks.iter().all(|b| b.text.len() < 1024),
        "oversized ActualText (>1 MiB) must be ignored cleanly"
    );

    let mut dense = String::new();
    for line in 0..60 {
        let y = (line as f32).mul_add(-11.0, 760.0);
        let _ = writeln!(
            dense,
            "BT /F1 9 Tf 1 0 0 1 20 {y} Tm (Line {line:02}: abcdefghijklmnopqrstuvwxyz 0123456789 ABCDEFGHIJKLMNOPQRSTUVWXYZ) Tj ET"
        );
    }
    let dense_pdf = build_single_page_pdf_with_helvetica(
        [0.0, 0.0, 612.0, 792.0],
        None,
        None,
        dense.as_bytes(),
    );
    let dense_doc = PdfDocument::from_bytes(dense_pdf).unwrap();
    let dense_blocks = TextExtractor::new(&dense_doc)
        .extract_page_blocks(PageIndex::new(0))
        .unwrap();
    assert!(!dense_blocks.is_empty());
}

#[test]
fn dst_combine_pdfs_bounds_and_gapped_object_ids() {
    let base_seed = dst_seed(DEFAULT_PDF_ADV_SEED);
    let mut rng = SplitMix64::new(base_seed ^ 0x4004_0004);

    assert!(combine_pdfs(&[]).is_err());

    let single_blank = build_blank_multipage_pdf(1);
    assert_eq!(
        combine_pdfs(std::slice::from_ref(&single_blank)).unwrap(),
        single_blank
    );

    // Exceeding MAX_PAGE_COUNT via slice length fails immediately.
    let too_many_slices = vec![Vec::new(); MAX_PAGE_COUNT + 1];
    let slice_err = combine_pdfs(&too_many_slices).unwrap_err();
    assert!(
        slice_err.to_string().contains("Cannot combine"),
        "unexpected combine slice limit error: {slice_err}"
    );

    // Exceeding MAX_PAGE_COUNT across multi-page inputs fails cleanly.
    let half_plus_one = build_blank_multipage_pdf(MAX_PAGE_COUNT / 2 + 1);
    let sum_err = combine_pdfs(&[half_plus_one.clone(), half_plus_one]).unwrap_err();
    assert!(
        sum_err.to_string().contains("maximum supported"),
        "unexpected combine page-sum limit error: {sum_err}"
    );

    // Seeded gapped object IDs across multiple overlaid pages combine, dedup fonts, and roundtrip.
    let page_count = 4_usize;
    let mut gapped_pages = Vec::with_capacity(page_count);
    let mut expected_labels = Vec::with_capacity(page_count);
    let engine = PdfOverlay::new(OverlayOptions::default());

    for idx in 0..page_count {
        let base_id = 500_u32 + (rng.range_usize(1, 50) as u32) * 100;
        let mut doc = PdfDoc::new();
        let content_id = base_id;
        let page_id = base_id + 173;
        let tree_id = base_id + 319;
        let catalog_id = base_id + 487;
        doc.insert_object(
            content_id,
            PdfVal::Stream(PdfStream::new(PdfDict::new(), Vec::new())),
        );
        doc.insert_object(
            page_id,
            PdfDict::from_iter([
                ("Type", PdfVal::name(b"Page")),
                ("Parent", PdfVal::Ref(tree_id)),
                ("Contents", PdfVal::Ref(content_id)),
                ("Resources", PdfVal::Dict(PdfDict::new())),
                (
                    "MediaBox",
                    PdfVal::Array(vec![0.into(), 0.into(), 300.into(), 200.into()]),
                ),
            ]),
        );
        doc.insert_object(
            tree_id,
            PdfDict::from_iter([
                ("Type", PdfVal::name(b"Pages")),
                ("Kids", PdfVal::Array(vec![PdfVal::Ref(page_id)])),
                ("Count", PdfVal::Int(1)),
            ]),
        );
        doc.insert_object(
            catalog_id,
            PdfDict::from_iter([
                ("Type", PdfVal::name(b"Catalog")),
                ("Pages", PdfVal::Ref(tree_id)),
            ]),
        );
        doc.set_root(catalog_id);
        let raw = save_pdf(&doc);

        let label = format!("Combined Page {idx}");
        let overlaid = engine
            .apply_overlays(
                &raw,
                PageIndex::new(0),
                &[TranslationOverlay::from_typed(
                    ValidRect::try_new(20.0, 20.0, 250.0, 60.0).unwrap(),
                    label.clone(),
                    14.0,
                    TextAlignment::Left,
                    LineStructure::Visual,
                )],
            )
            .unwrap();
        gapped_pages.push(overlaid);
        expected_labels.push(label);
    }

    let combined = combine_pdfs(&gapped_pages).unwrap();
    let doc = PdfDocument::from_bytes(combined).unwrap();
    assert_eq!(doc.page_count(), page_count);
    for (idx, expected) in expected_labels.iter().enumerate() {
        let extracted = TextExtractor::new(&doc)
            .extract_page_blocks(PageIndex::new(idx as u16))
            .unwrap();
        assert_eq!(extracted[0].text, *expected);

        let single_bytes =
            extract_single_page_pdf(doc.bytes(), PageIndex::new(idx as u16)).unwrap();
        let single_doc = PdfDocument::from_bytes(single_bytes).unwrap();
        assert_eq!(single_doc.page_count(), 1);
        let single_blocks = TextExtractor::new(&single_doc)
            .extract_page_blocks(PageIndex::new(0))
            .unwrap();
        assert_eq!(single_blocks[0].text, *expected);
    }
}

#[test]
fn dst_geometry_overflow_indirect_mediabox_aliasing_and_inherited_combine() {
    // 1. ValidRect finite-width and finite-height overflow rejection (#48 Bug #4).
    assert!(
        ValidRect::try_new(-2e38_f32, 0.0, 2e38_f32, 1.0).is_none(),
        "infinite-width ValidRect must be rejected"
    );
    assert!(
        ValidRect::try_new(0.0, -2e38_f32, 1.0, 2e38_f32).is_none(),
        "infinite-height ValidRect must be rejected"
    );
    let overflow_box_pdf =
        build_single_page_pdf_with_helvetica([-2e38_f32, 0.0, 2e38_f32, 200.0], None, None, b"");
    let engine = PdfOverlay::new(OverlayOptions::default());
    let sample_overlay = [TranslationOverlay::from_typed(
        ValidRect::try_new(10.0, 10.0, 120.0, 50.0).unwrap(),
        "Probe".to_string(),
        12.0,
        TextAlignment::Left,
        LineStructure::Visual,
    )];
    assert!(
        engine
            .apply_overlays(&overflow_box_pdf, PageIndex::new(0), &sample_overlay)
            .is_err(),
        "overflowing MediaBox width must be rejected cleanly"
    );

    // 2. Indirect numeric elements inside /MediaBox resolve cleanly.
    {
        let mut doc = PdfDoc::new();
        let tree_id = doc.alloc_id().unwrap();
        let content_id = doc
            .add_object(PdfStream::new(PdfDict::new(), Vec::new()))
            .unwrap();
        let x0_id = doc.add_object(PdfVal::Int(10)).unwrap();
        let y0_id = doc.add_object(PdfVal::Real(20.5)).unwrap();
        let x1_id = doc.add_object(PdfVal::Int(310)).unwrap();
        let y1_id = doc.add_object(PdfVal::Real(220.5)).unwrap();
        let page_id = doc
            .add_object(PdfDict::from_iter([
                ("Type", PdfVal::name(b"Page")),
                ("Parent", PdfVal::Ref(tree_id)),
                ("Contents", PdfVal::Ref(content_id)),
                ("Resources", PdfVal::Dict(PdfDict::new())),
                (
                    "MediaBox",
                    PdfVal::Array(vec![
                        PdfVal::Ref(x0_id),
                        PdfVal::Ref(y0_id),
                        PdfVal::Ref(x1_id),
                        PdfVal::Ref(y1_id),
                    ]),
                ),
            ]))
            .unwrap();
        doc.insert_object(
            tree_id,
            PdfDict::from_iter([
                ("Type", PdfVal::name(b"Pages")),
                ("Kids", PdfVal::Array(vec![PdfVal::Ref(page_id)])),
                ("Count", PdfVal::Int(1)),
            ]),
        );
        let catalog_id = doc
            .add_object(PdfDict::from_iter([
                ("Type", PdfVal::name(b"Catalog")),
                ("Pages", PdfVal::Ref(tree_id)),
            ]))
            .unwrap();
        doc.set_root(catalog_id);
        let indirect_box_bytes = save_pdf(&doc);

        let overlaid = engine
            .apply_overlays(&indirect_box_bytes, PageIndex::new(0), &sample_overlay)
            .expect("indirect numeric MediaBox elements must succeed");
        let parsed = PdfDocument::from_bytes(overlaid).unwrap();
        let blocks = TextExtractor::new(&parsed)
            .extract_page_blocks(PageIndex::new(0))
            .unwrap();
        assert_eq!(blocks.len(), 1);
        assert_eq!(blocks[0].text, "Probe");
    }

    // 3. Malformed catalog_id == pages_id aliasing never panics or emits a 0-page PDF (#48 Bug #1).
    {
        let mut doc = PdfDoc::new();
        let aliased_id = doc.alloc_id().unwrap();
        let content_id = doc
            .add_object(PdfStream::new(PdfDict::new(), Vec::new()))
            .unwrap();
        let page_id = doc
            .add_object(PdfDict::from_iter([
                ("Type", PdfVal::name(b"Page")),
                ("Parent", PdfVal::Ref(aliased_id)),
                ("Contents", PdfVal::Ref(content_id)),
                ("Resources", PdfVal::Dict(PdfDict::new())),
                (
                    "MediaBox",
                    PdfVal::Array(vec![0.into(), 0.into(), 300.into(), 200.into()]),
                ),
            ]))
            .unwrap();
        doc.insert_object(
            aliased_id,
            PdfDict::from_iter([
                ("Type", PdfVal::name(b"Catalog")),
                ("Pages", PdfVal::Ref(aliased_id)),
                ("Kids", PdfVal::Array(vec![PdfVal::Ref(page_id)])),
                ("Count", PdfVal::Int(1)),
            ]),
        );
        doc.set_root(aliased_id);
        let aliased_bytes = save_pdf(&doc);

        if let Ok(extracted) = extract_single_page_pdf(&aliased_bytes, PageIndex::new(0)) {
            let reopened = PdfDocument::from_bytes(extracted.clone()).unwrap();
            assert_eq!(reopened.page_count(), 1);
            let hayro = HayroPdf::new(Arc::new(extracted)).unwrap();
            let root_id = hayro.xref().root_id();
            let root_dict = hayro.xref().get::<HayroDict<'_>>(root_id).unwrap();
            let pages_ref = root_dict.get_ref(b"Pages").unwrap();
            assert_ne!(
                ObjectIdentifier::from(pages_ref),
                root_id,
                "extracted single-page PDF must allocate distinct Catalog and Pages IDs"
            );
        }
        if let Ok(overlaid) =
            engine.apply_overlays(&aliased_bytes, PageIndex::new(0), &sample_overlay)
        {
            let reopened = PdfDocument::from_bytes(overlaid).unwrap();
            assert_eq!(reopened.page_count(), 1);
        }
    }

    // 4. Indirect /Contents array flattens cleanly to `[q, s1, s2, Q+overlay]` (#48 Bug #5).
    {
        let mut doc = PdfDoc::new();
        let tree_id = doc.alloc_id().unwrap();
        let font_id = doc
            .add_object(PdfDict::from_iter([
                ("Type", PdfVal::name(b"Font")),
                ("Subtype", PdfVal::name(b"Type1")),
                ("BaseFont", PdfVal::name(b"Helvetica")),
            ]))
            .unwrap();
        let s1 = doc
            .add_object(PdfStream::new(
                PdfDict::new(),
                b"BT /F1 12 Tf 1 0 0 1 20 160 Tm (PartOne) Tj ET\n".to_vec(),
            ))
            .unwrap();
        let s2 = doc
            .add_object(PdfStream::new(
                PdfDict::new(),
                b"BT /F1 12 Tf 1 0 0 1 20 140 Tm (PartTwo) Tj ET\n".to_vec(),
            ))
            .unwrap();
        let contents_arr = doc
            .add_object(PdfVal::Array(vec![PdfVal::Ref(s1), PdfVal::Ref(s2)]))
            .unwrap();
        let page_id = doc
            .add_object(PdfDict::from_iter([
                ("Type", PdfVal::name(b"Page")),
                ("Parent", PdfVal::Ref(tree_id)),
                ("Contents", PdfVal::Ref(contents_arr)),
                (
                    "Resources",
                    PdfVal::Dict(PdfDict::from_iter([(
                        "Font",
                        PdfVal::Dict(PdfDict::from_iter([("F1", PdfVal::Ref(font_id))])),
                    )])),
                ),
                (
                    "MediaBox",
                    PdfVal::Array(vec![0.into(), 0.into(), 300.into(), 200.into()]),
                ),
            ]))
            .unwrap();
        doc.insert_object(
            tree_id,
            PdfDict::from_iter([
                ("Type", PdfVal::name(b"Pages")),
                ("Kids", PdfVal::Array(vec![PdfVal::Ref(page_id)])),
                ("Count", PdfVal::Int(1)),
            ]),
        );
        let catalog_id = doc
            .add_object(PdfDict::from_iter([
                ("Type", PdfVal::name(b"Catalog")),
                ("Pages", PdfVal::Ref(tree_id)),
            ]))
            .unwrap();
        doc.set_root(catalog_id);
        let indirect_contents_bytes = save_pdf(&doc);

        let overlaid = engine
            .apply_overlays(&indirect_contents_bytes, PageIndex::new(0), &sample_overlay)
            .unwrap();
        let hayro = HayroPdf::new(Arc::new(overlaid.clone())).unwrap();
        let contents = hayro.pages()[0]
            .raw()
            .get::<HayroArray<'_>>(b"Contents")
            .unwrap();
        let raw_items: Vec<_> = contents.raw_iter().collect();
        assert_eq!(raw_items.len(), 4, "indirect /Contents array must flatten");
        for item in raw_items {
            let MaybeRef::Ref(obj_ref) = item else {
                panic!("expected indirect stream ref in flattened /Contents");
            };
            assert!(
                matches!(
                    hayro
                        .xref()
                        .get::<HayroObject<'_>>(ObjectIdentifier::from(obj_ref)),
                    Some(HayroObject::Stream(_))
                ),
                "flattened /Contents must contain only direct Stream refs"
            );
        }
        let reopened = PdfDocument::from_bytes(overlaid).unwrap();
        let texts: String = TextExtractor::new(&reopened)
            .extract_page_blocks(PageIndex::new(0))
            .unwrap()
            .into_iter()
            .map(|b| b.text)
            .collect();
        assert!(texts.contains("Probe"), "overlay missing: {texts:?}");
    }

    // 5. combine_pdfs preserves inherited /Pages /MediaBox (#48 Bug #7).
    {
        let build_inherited_mediabox = |w: i64, h: i64| -> Vec<u8> {
            let mut doc = PdfDoc::new();
            let tree_id = doc.alloc_id().unwrap();
            let content_id = doc
                .add_object(PdfStream::new(PdfDict::new(), Vec::new()))
                .unwrap();
            let page_id = doc
                .add_object(PdfDict::from_iter([
                    ("Type", PdfVal::name(b"Page")),
                    ("Parent", PdfVal::Ref(tree_id)),
                    ("Contents", PdfVal::Ref(content_id)),
                    ("Resources", PdfVal::Dict(PdfDict::new())),
                ]))
                .unwrap();
            doc.insert_object(
                tree_id,
                PdfDict::from_iter([
                    ("Type", PdfVal::name(b"Pages")),
                    ("Kids", PdfVal::Array(vec![PdfVal::Ref(page_id)])),
                    ("Count", PdfVal::Int(1)),
                    (
                        "MediaBox",
                        PdfVal::Array(vec![0.into(), 0.into(), w.into(), h.into()]),
                    ),
                ]),
            );
            let catalog_id = doc
                .add_object(PdfDict::from_iter([
                    ("Type", PdfVal::name(b"Catalog")),
                    ("Pages", PdfVal::Ref(tree_id)),
                ]))
                .unwrap();
            doc.set_root(catalog_id);
            save_pdf(&doc)
        };

        let p1 = build_inherited_mediabox(333, 444);
        let p2 = build_inherited_mediabox(555, 222);
        let combined = combine_pdfs(&[p1, p2]).unwrap();
        let hayro = HayroPdf::new(Arc::new(combined)).unwrap();
        assert_eq!(hayro.pages().len(), 2);
        for (idx, (exp_w, exp_h)) in [(0_usize, 333_i64, 444_i64), (1, 555, 222)]
            .into_iter()
            .map(|(i, w, h)| (i, (w, h)))
        {
            let mbox: Vec<i64> = hayro.pages()[idx]
                .raw()
                .get::<HayroArray<'_>>(b"MediaBox")
                .expect("materialized MediaBox")
                .iter::<Number>()
                .map(|n| n.as_i64())
                .collect();
            assert_eq!(mbox, vec![0, 0, exp_w, exp_h]);
        }
    }
}
