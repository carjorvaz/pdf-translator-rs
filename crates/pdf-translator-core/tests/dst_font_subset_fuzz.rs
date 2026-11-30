#![allow(
    clippy::cast_possible_truncation,
    clippy::expect_used,
    clippy::panic,
    clippy::too_many_lines,
    clippy::unwrap_used
)]

use std::collections::BTreeSet;
use std::path::Path;

use pdf_translator_core::pdf::subset::{
    SubsetOutcome, SubsetTag, merge_truetype_subsets, strip_subset_prefix,
    subset_merge_fingerprint, subset_truetype_font, subset_truetype_font_with_cmap,
};
use skrifa::{
    MetadataProvider,
    prelude::FontRef,
    raw::{TableProvider, tables::glyf::Glyph, types::Tag},
};

const DEFAULT_SUBSET_DST_SEED: u64 = 0x50B5_E77E_2026_0042;
const HEAD_CHECKSUM_MAGIC: u32 = 0xB1B0_AFBA;
const COMPOSITE_MORE_COMPONENTS: u16 = 0x0020;

fn dst_seed(default: u64) -> u64 {
    std::env::var("DST_SEED").ok().map_or(default, |raw| {
        let cleaned = raw.trim().replace('_', "");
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
        let cleaned = raw.trim().replace('_', "");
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

    fn choose<'a, T>(&mut self, items: &'a [T]) -> &'a T {
        let idx = self.range_usize(0, items.len());
        &items[idx]
    }
}

fn sfnt_checksum_u32(bytes: &[u8]) -> u32 {
    let mut sum = 0_u32;
    let mut chunks = bytes.chunks_exact(4);
    for chunk in &mut chunks {
        sum = sum.wrapping_add(u32::from_be_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]));
    }
    if !chunks.remainder().is_empty() {
        let mut tail = [0_u8; 4];
        tail[..chunks.remainder().len()].copy_from_slice(chunks.remainder());
        sum = sum.wrapping_add(u32::from_be_bytes(tail));
    }
    sum
}

fn patch_os2_fs_type_in_ttf(base: &[u8], value: u16) -> Vec<u8> {
    let mut bytes = base.to_vec();
    let table_count = usize::from(u16::from_be_bytes([bytes[4], bytes[5]]));
    let record = (0..table_count)
        .map(|i| 12 + i * 16)
        .find(|&off| &bytes[off..off + 4] == b"OS/2")
        .unwrap();
    let table_offset = usize::try_from(u32::from_be_bytes([
        bytes[record + 8],
        bytes[record + 9],
        bytes[record + 10],
        bytes[record + 11],
    ]))
    .unwrap();
    bytes[table_offset + 8..table_offset + 10].copy_from_slice(&value.to_be_bytes());
    bytes
}

fn simple_triangle_glyf() -> Vec<u8> {
    let mut out = Vec::new();
    out.extend_from_slice(&1_i16.to_be_bytes()); // numberOfContours
    out.extend_from_slice(&0_i16.to_be_bytes()); // xMin
    out.extend_from_slice(&0_i16.to_be_bytes()); // yMin
    out.extend_from_slice(&400_i16.to_be_bytes()); // xMax
    out.extend_from_slice(&600_i16.to_be_bytes()); // yMax
    out.extend_from_slice(&2_u16.to_be_bytes()); // endPtsOfContours[0] = 2 (3 points)
    out.extend_from_slice(&0_u16.to_be_bytes()); // instructionLength = 0
    // 3 on-curve points using 1-byte positive deltas (flags = 0x37: on-curve | x-short | y-short | x-pos | y-pos)
    out.extend_from_slice(&[0x37, 0x37, 0x37]);
    out.extend_from_slice(&[0, 200, 200]); // x deltas
    out.extend_from_slice(&[0, 200, 0]); // y deltas
    out
}

fn composite_glyf(components: &[(u16, u16)]) -> Vec<u8> {
    let mut out = Vec::with_capacity(10 + components.len() * 6);
    out.extend_from_slice(&(-1_i16).to_be_bytes());
    out.extend_from_slice(&0_i16.to_be_bytes());
    out.extend_from_slice(&0_i16.to_be_bytes());
    out.extend_from_slice(&500_i16.to_be_bytes());
    out.extend_from_slice(&700_i16.to_be_bytes());
    for (idx, &(extra_flags, comp_gid)) in components.iter().enumerate() {
        let mut flags = extra_flags;
        if idx + 1 < components.len() {
            flags |= COMPOSITE_MORE_COMPONENTS;
        }
        out.extend_from_slice(&flags.to_be_bytes());
        out.extend_from_slice(&comp_gid.to_be_bytes());
        // Two 1-byte signed offsets (args 1 & 2 are bytes when bit 0x0001 is unset).
        out.extend_from_slice(&[0_u8, 0_u8]);
    }
    out
}

struct SyntheticTtfSpec {
    glyphs: Vec<Vec<u8>>,
    num_hmetrics: u16,
    advances: Vec<(u16, i16)>,
    tail_lsbs: Vec<i16>,
    cmap_mappings: Vec<(u32, u16)>,
    fs_type: u16,
}

fn build_synthetic_ttf(spec: &SyntheticTtfSpec) -> Vec<u8> {
    build_synthetic_ttf_with_loca(spec, false)
}

fn build_synthetic_ttf_with_loca(spec: &SyntheticTtfSpec, short_loca: bool) -> Vec<u8> {
    let num_glyphs = u16::try_from(spec.glyphs.len()).unwrap();
    assert_eq!(spec.advances.len(), usize::from(spec.num_hmetrics));
    assert_eq!(
        spec.tail_lsbs.len(),
        usize::from(num_glyphs - spec.num_hmetrics)
    );

    let mut glyf = Vec::new();
    let mut loca = Vec::with_capacity((spec.glyphs.len() + 1) * if short_loca { 2 } else { 4 });
    let align = if short_loca { 2 } else { 4 };
    for g in &spec.glyphs {
        if short_loca {
            let half = u16::try_from(glyf.len() / 2).unwrap();
            loca.extend_from_slice(&half.to_be_bytes());
        } else {
            loca.extend_from_slice(&(glyf.len() as u32).to_be_bytes());
        }
        glyf.extend_from_slice(g);
        while glyf.len() % align != 0 {
            glyf.push(0);
        }
    }
    if short_loca {
        let half = u16::try_from(glyf.len() / 2).unwrap();
        loca.extend_from_slice(&half.to_be_bytes());
    } else {
        loca.extend_from_slice(&(glyf.len() as u32).to_be_bytes());
    }
    if glyf.is_empty() {
        glyf.extend_from_slice(&[0_u8; 4]);
    }

    let mut hmtx = Vec::with_capacity(spec.advances.len() * 4 + spec.tail_lsbs.len() * 2);
    for &(adv, lsb) in &spec.advances {
        hmtx.extend_from_slice(&adv.to_be_bytes());
        hmtx.extend_from_slice(&lsb.to_be_bytes());
    }
    for &lsb in &spec.tail_lsbs {
        hmtx.extend_from_slice(&lsb.to_be_bytes());
    }

    let mut head = vec![0_u8; 54];
    head[0..4].copy_from_slice(&0x0001_0000_u32.to_be_bytes());
    head[4..8].copy_from_slice(&0x0001_0000_u32.to_be_bytes());
    head[12..16].copy_from_slice(&0x5F0F_3CF5_u32.to_be_bytes());
    head[18..20].copy_from_slice(&1000_u16.to_be_bytes());
    head[40..42].copy_from_slice(&600_i16.to_be_bytes());
    head[42..44].copy_from_slice(&800_i16.to_be_bytes());
    head[46..48].copy_from_slice(&8_u16.to_be_bytes());
    head[48..50].copy_from_slice(&2_i16.to_be_bytes());
    head[50..52].copy_from_slice(&i16::from(!short_loca).to_be_bytes());

    let mut hhea = vec![0_u8; 36];
    hhea[0..4].copy_from_slice(&0x0001_0000_u32.to_be_bytes());
    hhea[4..6].copy_from_slice(&800_i16.to_be_bytes());
    hhea[6..8].copy_from_slice(&(-200_i16).to_be_bytes());
    hhea[10..12].copy_from_slice(&600_u16.to_be_bytes());
    hhea[34..36].copy_from_slice(&spec.num_hmetrics.to_be_bytes());

    let mut maxp = vec![0_u8; 32];
    maxp[0..4].copy_from_slice(&0x0001_0000_u32.to_be_bytes());
    maxp[4..6].copy_from_slice(&num_glyphs.to_be_bytes());
    maxp[6..8].copy_from_slice(&16_u16.to_be_bytes());
    maxp[8..10].copy_from_slice(&4_u16.to_be_bytes());
    maxp[10..12].copy_from_slice(&512_u16.to_be_bytes());
    maxp[12..14].copy_from_slice(&64_u16.to_be_bytes());
    maxp[14..16].copy_from_slice(&2_u16.to_be_bytes());
    maxp[28..30].copy_from_slice(&512_u16.to_be_bytes());
    maxp[30..32].copy_from_slice(&32_u16.to_be_bytes());

    let mut os2 = vec![0_u8; 78];
    os2[2..4].copy_from_slice(&500_i16.to_be_bytes());
    os2[4..6].copy_from_slice(&400_u16.to_be_bytes());
    os2[6..8].copy_from_slice(&5_u16.to_be_bytes());
    os2[8..10].copy_from_slice(&spec.fs_type.to_be_bytes());

    let mut post = vec![0_u8; 32];
    post[0..4].copy_from_slice(&0x0003_0000_u32.to_be_bytes());

    // Build format-12 cmap covering all provided (cp, gid) pairs.
    let mut sorted = spec.cmap_mappings.clone();
    sorted.sort_unstable_by_key(|&(cp, _)| cp);
    sorted.dedup_by_key(|e| e.0);
    let mut groups: Vec<(u32, u32, u32)> = Vec::new();
    for (cp, gid) in sorted {
        let g32 = u32::from(gid);
        if let Some(last) = groups.last_mut()
            && last.1.checked_add(1) == Some(cp)
            && last.2 + (last.1 - last.0) + 1 == g32
        {
            last.1 = cp;
            continue;
        }
        groups.push((cp, cp, g32));
    }
    let f12_len = 16_u32 + (groups.len() as u32) * 12;
    let mut f12 = Vec::with_capacity(f12_len as usize);
    f12.extend_from_slice(&12_u16.to_be_bytes());
    f12.extend_from_slice(&0_u16.to_be_bytes());
    f12.extend_from_slice(&f12_len.to_be_bytes());
    f12.extend_from_slice(&0_u32.to_be_bytes());
    f12.extend_from_slice(&(groups.len() as u32).to_be_bytes());
    for (s, e, g) in groups {
        f12.extend_from_slice(&s.to_be_bytes());
        f12.extend_from_slice(&e.to_be_bytes());
        f12.extend_from_slice(&g.to_be_bytes());
    }
    let f12_offset = 4_u32 + 2 * 8;
    let mut cmap = Vec::with_capacity(f12_offset as usize + f12.len());
    cmap.extend_from_slice(&0_u16.to_be_bytes());
    cmap.extend_from_slice(&2_u16.to_be_bytes());
    for (platform, encoding) in [(0_u16, 4_u16), (3_u16, 10_u16)] {
        cmap.extend_from_slice(&platform.to_be_bytes());
        cmap.extend_from_slice(&encoding.to_be_bytes());
        cmap.extend_from_slice(&f12_offset.to_be_bytes());
    }
    cmap.extend_from_slice(&f12);

    assemble_test_sfnt(vec![
        (*b"OS/2", os2),
        (*b"cmap", cmap),
        (*b"glyf", glyf),
        (*b"head", head),
        (*b"hhea", hhea),
        (*b"hmtx", hmtx),
        (*b"loca", loca),
        (*b"maxp", maxp),
        (*b"post", post),
    ])
}

fn assemble_test_sfnt(mut tables: Vec<([u8; 4], Vec<u8>)>) -> Vec<u8> {
    tables.sort_by_key(|(tag, _)| *tag);
    let num_tables = u16::try_from(tables.len()).unwrap();
    let entry_selector = u16::try_from(num_tables.ilog2()).unwrap();
    let search_range = (1_u16 << entry_selector) * 16;
    let range_shift = num_tables * 16 - search_range;
    let header_len = 12_usize + usize::from(num_tables) * 16;

    let mut out = Vec::new();
    out.extend_from_slice(&0x0001_0000_u32.to_be_bytes());
    out.extend_from_slice(&num_tables.to_be_bytes());
    out.extend_from_slice(&search_range.to_be_bytes());
    out.extend_from_slice(&entry_selector.to_be_bytes());
    out.extend_from_slice(&range_shift.to_be_bytes());

    let mut next_offset = header_len;
    let mut head_offset = 0_usize;
    for (tag, data) in &tables {
        if *tag == *b"head" {
            head_offset = next_offset;
        }
        out.extend_from_slice(tag);
        out.extend_from_slice(&sfnt_checksum_u32(data).to_be_bytes());
        out.extend_from_slice(&(next_offset as u32).to_be_bytes());
        out.extend_from_slice(&(data.len() as u32).to_be_bytes());
        next_offset += (data.len() + 3) & !3;
    }
    for (_, data) in &tables {
        out.extend_from_slice(data);
        while out.len() % 4 != 0 {
            out.push(0);
        }
    }
    let whole = sfnt_checksum_u32(&out);
    let adj = HEAD_CHECKSUM_MAGIC.wrapping_sub(whole);
    out[head_offset + 8..head_offset + 12].copy_from_slice(&adj.to_be_bytes());
    out
}

fn verify_subset_invariants(label: &str, raw_font: &[u8], used_gids: &BTreeSet<u16>) -> usize {
    let orig_face = FontRef::new(raw_font).unwrap();
    let orig_num_glyphs = orig_face.maxp().unwrap().num_glyphs();
    let orig_hmtx = orig_face.hmtx().unwrap();
    let orig_loca = orig_face.loca(None).unwrap();
    let orig_glyf = orig_face.glyf().unwrap();

    let SubsetOutcome::Subsetted(subset) = subset_truetype_font(raw_font, used_gids)
        .unwrap_or_else(|e| panic!("{label}: subsetting failed: {e}"))
    else {
        panic!("{label}: expected Subsetted outcome");
    };

    let new_num = subset.new_num_glyphs();
    assert_eq!(subset.orig_num_glyphs(), orig_num_glyphs);
    assert_eq!(subset.new_to_old().len(), usize::from(new_num));
    assert_eq!(subset.old_to_new().len(), usize::from(new_num));
    assert_eq!(subset.remap_gid(0), Some(0));
    assert_eq!(subset.new_to_old()[0], 0);

    for &gid in used_gids {
        assert!(
            subset.remap_gid(gid).is_some(),
            "{label}: requested gid {gid} missing from subset"
        );
    }

    for (new_idx, &old_gid) in subset.new_to_old().iter().enumerate() {
        let expected_new = u16::try_from(new_idx).unwrap();
        assert_eq!(subset.remap_gid(old_gid), Some(expected_new));
        if new_idx > 0 {
            assert!(subset.new_to_old()[new_idx - 1] < old_gid);
        }
    }

    assert_eq!(subset.bytes().len() % 4, 0, "{label}: not 4-byte aligned");
    assert_eq!(
        sfnt_checksum_u32(subset.bytes()),
        HEAD_CHECKSUM_MAGIC,
        "{label}: invalid head checkSumAdjustment"
    );

    let sub_face = FontRef::new(subset.bytes()).unwrap();
    assert_eq!(sub_face.maxp().unwrap().num_glyphs(), new_num);
    assert_eq!(sub_face.hhea().unwrap().number_of_h_metrics(), new_num);
    assert_eq!(sub_face.head().unwrap().index_to_loc_format(), 1);

    let sub_hmtx = sub_face.hmtx().unwrap();
    let sub_loca = sub_face.loca(None).unwrap();
    let sub_glyf = sub_face.glyf().unwrap();
    for (new_idx, &old_gid) in subset.new_to_old().iter().enumerate() {
        let old_id = skrifa::GlyphId::from(old_gid);
        let new_id = skrifa::GlyphId::from(u16::try_from(new_idx).unwrap());
        assert_eq!(
            orig_hmtx.advance(old_id),
            sub_hmtx.advance(new_id),
            "{label}: hmtx advance mismatch for old_gid={old_gid}"
        );
        assert_eq!(
            orig_hmtx.side_bearing(old_id),
            sub_hmtx.side_bearing(new_id),
            "{label}: hmtx lsb mismatch for old_gid={old_gid}"
        );
        if let Some(Glyph::Composite(orig_comp)) = orig_loca.get_glyf(old_id, &orig_glyf).unwrap() {
            let Some(Glyph::Composite(sub_comp)) = sub_loca.get_glyf(new_id, &sub_glyf).unwrap()
            else {
                panic!("{label}: composite old_gid={old_gid} not composite in subset");
            };
            let expected_components: Vec<u16> = orig_comp
                .components()
                .map(|c| {
                    let comp_old = u16::try_from(c.glyph.to_u32()).unwrap();
                    subset
                        .remap_gid(comp_old)
                        .expect("composite component must be in transitive closure")
                })
                .collect();
            let actual_components: Vec<u16> = sub_comp
                .components()
                .map(|c| u16::try_from(c.glyph.to_u32()).unwrap())
                .collect();
            assert_eq!(
                actual_components, expected_components,
                "{label}: composite components diverged for old_gid={old_gid}"
            );
        }
    }

    let sub_charmap = sub_face.charmap();
    for (cp, orig_gid) in orig_face.charmap().mappings() {
        if let Ok(old_u16) = u16::try_from(orig_gid.to_u32())
            && old_u16 != 0
            && let Some(expected_new) = subset.remap_gid(old_u16)
            && let Some(ch) = char::from_u32(cp)
        {
            assert_eq!(
                sub_charmap.map(ch).map(skrifa::GlyphId::to_u32),
                Some(u32::from(expected_new)),
                "{label}: subset cmap mismatch for U+{cp:04X}"
            );
        }
    }

    subset.bytes().len()
}

#[test]
fn dst_seeded_valid_subsetting_across_all_bundled_and_fixture_fonts() {
    let base_seed = dst_seed(DEFAULT_SUBSET_DST_SEED);
    let trials = dst_trials(6);
    let mut rng = SplitMix64::new(base_seed ^ 0xF001_0001);

    let manifest_dir = Path::new(env!("CARGO_MANIFEST_DIR"));
    let font_paths = [
        (
            "NotoSerif",
            manifest_dir.join("assets/NotoSerif-Regular.ttf"),
        ),
        (
            "NotoNaskhArabic",
            manifest_dir.join("assets/NotoNaskhArabic-Regular.ttf"),
        ),
        (
            "NotoSansHebrew",
            manifest_dir.join("assets/NotoSansHebrew-Regular.ttf"),
        ),
        (
            "NotoSansSymbols2",
            manifest_dir.join("assets/NotoSansSymbols2-Regular.ttf"),
        ),
        (
            "NotoSansDevanagari",
            manifest_dir.join("tests/fixtures/fonts/NotoSansDevanagari-Regular.ttf"),
        ),
        (
            "NotoSansThai",
            manifest_dir.join("tests/fixtures/fonts/NotoSansThai-Regular.ttf"),
        ),
        (
            "NotoSansSC",
            manifest_dir.join("tests/fixtures/fonts/NotoSansSC-Regular.ttf"),
        ),
    ];

    for (label, path) in &font_paths {
        let raw = std::fs::read(path).unwrap();
        let face = FontRef::new(&raw).unwrap();
        let num_glyphs = face.maxp().unwrap().num_glyphs();
        let loca = face.loca(None).unwrap();
        let glyf = face.glyf().unwrap();

        verify_subset_invariants(
            &format!("DST_SEED={base_seed:#018x} {label}/empty"),
            &raw,
            &BTreeSet::new(),
        );
        verify_subset_invariants(
            &format!("DST_SEED={base_seed:#018x} {label}/notdef"),
            &raw,
            &BTreeSet::from([0_u16]),
        );

        let composite_gids: Vec<u16> = (1..num_glyphs)
            .filter(|&gid| {
                matches!(
                    loca.get_glyf(skrifa::GlyphId::from(gid), &glyf),
                    Ok(Some(Glyph::Composite(_)))
                )
            })
            .collect();
        if !composite_gids.is_empty() {
            let mut comp_set = BTreeSet::new();
            for _ in 0..composite_gids.len().min(20) {
                comp_set.insert(*rng.choose(&composite_gids));
            }
            verify_subset_invariants(
                &format!("DST_SEED={base_seed:#018x} {label}/composites"),
                &raw,
                &comp_set,
            );
        }

        for trial in 0..trials {
            let target_count = rng.range_usize(1, usize::from(num_glyphs).clamp(2, 64));
            let mut used = BTreeSet::new();
            for _ in 0..target_count {
                let gid = u16::try_from(rng.range_usize(0, usize::from(num_glyphs))).unwrap();
                used.insert(gid);
            }
            let subset_len = verify_subset_invariants(
                &format!("DST_SEED={base_seed:#018x} {label}/trial-{trial}"),
                &raw,
                &used,
            );
            if *label == "NotoSansSC" {
                assert!(
                    subset_len < 150_000,
                    "DST_SEED={base_seed:#018x}: small NotoSansSC subset too large: {subset_len} bytes"
                );
            }
        }

        if *label == "NotoSansSymbols2" {
            let mut astral = BTreeSet::new();
            for (cp, gid) in face.charmap().mappings() {
                if cp > 0xFFFF
                    && let Ok(g) = u16::try_from(gid.to_u32())
                    && g != 0
                {
                    astral.insert(g);
                    if astral.len() >= 12 {
                        break;
                    }
                }
            }
            assert!(!astral.is_empty());
            verify_subset_invariants(
                &format!("DST_SEED={base_seed:#018x} NotoSansSymbols2/astral"),
                &raw,
                &astral,
            );
        }

        assert!(subset_truetype_font(&raw, &BTreeSet::from([num_glyphs])).is_err());
    }

    // SubsetTag determinism, prefix stripping, and OS/2 fsType 0x0100 enforcement.
    let gids_a = BTreeSet::from([1_u16, 42, 100]);
    let gids_b = BTreeSet::from([1_u16, 42, 101]);
    let tag_a = SubsetTag::derive("Noto Serif", &gids_a);
    assert_eq!(tag_a, SubsetTag::derive("Noto Serif", &gids_a));
    assert_ne!(tag_a, SubsetTag::derive("Noto Serif", &gids_b));
    assert_ne!(tag_a, SubsetTag::derive("Noto Sans SC", &gids_a));
    assert!(tag_a.as_bytes().iter().all(u8::is_ascii_uppercase));
    let prefixed = tag_a.prefixed_font_name("NotoSerif-Regular");
    assert_eq!(
        strip_subset_prefix(prefixed.as_bytes()),
        b"NotoSerif-Regular"
    );
    assert_eq!(
        strip_subset_prefix(b"abcdef+NotoSerif"),
        b"abcdef+NotoSerif"
    );
    assert_eq!(strip_subset_prefix(b"ABCDEF+"), b"ABCDEF+");

    let hebrew_raw = std::fs::read(manifest_dir.join("assets/NotoSansHebrew-Regular.ttf")).unwrap();
    let no_subset = patch_os2_fs_type_in_ttf(&hebrew_raw, 0x0100);
    assert!(matches!(
        subset_truetype_font(&no_subset, &BTreeSet::from([1_u16])).unwrap(),
        SubsetOutcome::FullEmbeddingRequired
    ));
}

#[test]
fn dst_cmap_format4_overflow_falls_back_to_format12() {
    // 8,200 disjoint BMP segments exceed cmap format 4's u16 length limit (16 + 8201 * 8 = 65624 > 65535),
    // exercising the format-12 overflow fallback path.
    let segment_count = 8_200_u16;
    let num_glyphs = segment_count + 1;
    let mut glyphs = Vec::with_capacity(usize::from(num_glyphs));
    let mut advances = Vec::with_capacity(usize::from(num_glyphs));
    let mut cmap_mappings = Vec::with_capacity(usize::from(segment_count));
    glyphs.push(Vec::new());
    advances.push((500_u16, 0_i16));

    for gid in 1..=segment_count {
        glyphs.push(Vec::new());
        advances.push((500 + (gid % 7) * 10, (gid % 5).cast_signed()));
        let cp = 0x0100_u32 + u32::from(gid) * 2;
        cmap_mappings.push((cp, gid));
    }

    let raw = build_synthetic_ttf(&SyntheticTtfSpec {
        glyphs,
        num_hmetrics: num_glyphs,
        advances,
        tail_lsbs: Vec::new(),
        cmap_mappings,
        fs_type: 0,
    });
    let used: BTreeSet<u16> = (1..=segment_count).collect();
    verify_subset_invariants("cmap-format4-overflow", &raw, &used);

    let SubsetOutcome::Subsetted(subset) = subset_truetype_font(&raw, &used).unwrap() else {
        panic!("expected Subsetted outcome");
    };
    let face = FontRef::new(subset.bytes()).unwrap();
    let cmap_bytes = face.table_data(Tag::new(b"cmap")).unwrap().as_bytes();
    let num_tables = u16::from_be_bytes([cmap_bytes[2], cmap_bytes[3]]);
    assert_eq!(
        num_tables, 4,
        "format-4 overflow must emit 4 cmap encoding records including format 12"
    );
}

#[test]
fn dst_adversarial_composite_cycles_depth_components_and_hmtx_tail() {
    let make_basic_spec = |glyphs: Vec<Vec<u8>>, num_hmetrics: u16| {
        let count = u16::try_from(glyphs.len()).unwrap();
        let advances: Vec<(u16, i16)> = (0..num_hmetrics)
            .map(|i| (400 + i * 15, i.cast_signed() - 20))
            .collect();
        let tail_lsbs: Vec<i16> = (num_hmetrics..count)
            .map(|i| i.cast_signed() * 3 - 50)
            .collect();
        let cmap_mappings: Vec<(u32, u16)> =
            (1..count).map(|g| (0x0040_u32 + u32::from(g), g)).collect();
        SyntheticTtfSpec {
            glyphs,
            num_hmetrics,
            advances,
            tail_lsbs,
            cmap_mappings,
            fs_type: 0,
        }
    };

    // 1. Self-cycle (1 -> 1).
    let self_cycle = build_synthetic_ttf(&make_basic_spec(
        vec![Vec::new(), composite_glyf(&[(0, 1)])],
        2,
    ));
    let err = subset_truetype_font(&self_cycle, &BTreeSet::from([1_u16])).unwrap_err();
    assert!(
        err.to_string().contains("cyclic composite"),
        "unexpected self-cycle err: {err}"
    );

    // 2. Mutual 2-cycle (1 -> 2 -> 1) and 3-cycle (1 -> 2 -> 3 -> 1).
    let mutual_2 = build_synthetic_ttf(&make_basic_spec(
        vec![
            Vec::new(),
            composite_glyf(&[(0, 2)]),
            composite_glyf(&[(0, 1)]),
        ],
        3,
    ));
    let err = subset_truetype_font(&mutual_2, &BTreeSet::from([1_u16])).unwrap_err();
    assert!(
        err.to_string().contains("cyclic composite"),
        "unexpected mutual 2-cycle err: {err}"
    );

    let mutual_3 = build_synthetic_ttf(&make_basic_spec(
        vec![
            Vec::new(),
            composite_glyf(&[(0, 2)]),
            composite_glyf(&[(0, 3)]),
            composite_glyf(&[(0, 1)]),
        ],
        4,
    ));
    let err = subset_truetype_font(&mutual_3, &BTreeSet::from([1_u16])).unwrap_err();
    assert!(
        err.to_string().contains("cyclic composite"),
        "unexpected mutual 3-cycle err: {err}"
    );

    // 3. Composite nesting depth boundary: depth 32 succeeds, depth 33 fails.
    let mut depth_glyphs = vec![Vec::new(), simple_triangle_glyf()];
    for gid in 2..=34_u16 {
        depth_glyphs.push(composite_glyf(&[(0, gid - 1)]));
    }
    let depth_ttf = build_synthetic_ttf(&make_basic_spec(depth_glyphs, 35));
    verify_subset_invariants("composite-depth-32", &depth_ttf, &BTreeSet::from([33_u16]));
    let depth_err = subset_truetype_font(&depth_ttf, &BTreeSet::from([34_u16])).unwrap_err();
    assert!(
        depth_err.to_string().contains("exceeds maximum depth"),
        "unexpected depth-33 err: {depth_err}"
    );

    // 4. Composite component count boundary: 512 components succeeds, 513 components fails.
    let comps_512: Vec<(u16, u16)> = vec![(0, 1); 512];
    let comps_513: Vec<(u16, u16)> = vec![(0, 1); 513];
    let comp_ttf = build_synthetic_ttf(&make_basic_spec(
        vec![
            Vec::new(),
            simple_triangle_glyf(),
            composite_glyf(&comps_512),
            composite_glyf(&comps_513),
        ],
        4,
    ));
    verify_subset_invariants(
        "composite-512-components",
        &comp_ttf,
        &BTreeSet::from([2_u16]),
    );
    let comp_err = subset_truetype_font(&comp_ttf, &BTreeSet::from([3_u16])).unwrap_err();
    assert!(
        comp_err
            .to_string()
            .contains("exceeds maximum component count"),
        "unexpected 513-component err: {comp_err}"
    );

    // 5. Conflicting transform flags (SCALE | X_AND_Y_SCALE, SCALE | TWO_BY_TWO, all three).
    for conflicting in [
        0x0008_u16 | 0x0040,
        0x0008 | 0x0080,
        0x0008 | 0x0040 | 0x0080,
    ] {
        let mut g = composite_glyf(&[(conflicting, 1)]);
        g.extend_from_slice(&[0_u8; 16]);
        let bad = build_synthetic_ttf(&make_basic_spec(
            vec![Vec::new(), simple_triangle_glyf(), g],
            3,
        ));
        let err = subset_truetype_font(&bad, &BTreeSet::from([2_u16])).unwrap_err();
        assert!(
            err.to_string().contains("conflicting transform flags"),
            "flags {conflicting:#06x} -> {err}"
        );
    }

    // 6. Monospaced hmtx tail preservation (orig_num_hmetrics = 6, num_glyphs = 48).
    let mut mono_glyphs = vec![Vec::new()];
    for _ in 1..48 {
        mono_glyphs.push(simple_triangle_glyf());
    }
    let mono_ttf = build_synthetic_ttf(&make_basic_spec(mono_glyphs, 6));
    verify_subset_invariants(
        "hmtx-tail-only",
        &mono_ttf,
        &BTreeSet::from([10_u16, 25, 47]),
    );
    verify_subset_invariants(
        "hmtx-head-and-tail",
        &mono_ttf,
        &BTreeSet::from([1_u16, 5, 6, 40, 47]),
    );

    // 7. Truncated hmtx tail and out-of-range numberOfHMetrics rejected cleanly.
    let face = FontRef::new(&mono_ttf).unwrap();
    let table_count = usize::from(u16::from_be_bytes([mono_ttf[4], mono_ttf[5]]));
    let find_rec = |buf: &[u8], tag: &[u8; 4]| -> usize {
        (0..table_count)
            .map(|i| 12 + i * 16)
            .find(|&off| &buf[off..off + 4] == tag)
            .unwrap()
    };

    let mut trunc_hmtx = mono_ttf.clone();
    let hmtx_rec = find_rec(&trunc_hmtx, b"hmtx");
    let orig_len = u32::from_be_bytes([
        trunc_hmtx[hmtx_rec + 12],
        trunc_hmtx[hmtx_rec + 13],
        trunc_hmtx[hmtx_rec + 14],
        trunc_hmtx[hmtx_rec + 15],
    ]);
    trunc_hmtx[hmtx_rec + 12..hmtx_rec + 16].copy_from_slice(&(orig_len - 2).to_be_bytes());
    assert!(subset_truetype_font(&trunc_hmtx, &BTreeSet::from([47_u16])).is_err());

    let hhea_off = usize::try_from(u32::from_be_bytes([
        mono_ttf[find_rec(&mono_ttf, b"hhea") + 8],
        mono_ttf[find_rec(&mono_ttf, b"hhea") + 9],
        mono_ttf[find_rec(&mono_ttf, b"hhea") + 10],
        mono_ttf[find_rec(&mono_ttf, b"hhea") + 11],
    ]))
    .unwrap();
    let _ = face;
    for bad_hmetrics in [0_u16, 49_u16] {
        let mut bad_hhea = mono_ttf.clone();
        bad_hhea[hhea_off + 34..hhea_off + 36].copy_from_slice(&bad_hmetrics.to_be_bytes());
        assert!(subset_truetype_font(&bad_hhea, &BTreeSet::from([1_u16])).is_err());
    }
}

#[test]
fn dst_seeded_ttf_byte_and_table_mutation_fuzzer() {
    let base_seed = dst_seed(DEFAULT_SUBSET_DST_SEED);
    let trials = dst_trials(120);
    let mut rng = SplitMix64::new(base_seed ^ 0xF022_0002);

    let manifest_dir = Path::new(env!("CARGO_MANIFEST_DIR"));
    let mut mono_glyphs = vec![Vec::new(), simple_triangle_glyf()];
    for g in 2..32_u16 {
        if g % 4 == 0 {
            mono_glyphs.push(composite_glyf(&[(0, 1), (0, g - 1)]));
        } else {
            mono_glyphs.push(simple_triangle_glyf());
        }
    }
    let synthetic_mono_composite = build_synthetic_ttf(&SyntheticTtfSpec {
        glyphs: mono_glyphs,
        num_hmetrics: 6,
        advances: (0..6_u16)
            .map(|i| (450 + i * 20, i.cast_signed()))
            .collect(),
        tail_lsbs: (6..32_u16).map(|i| i.cast_signed() - 10).collect(),
        cmap_mappings: (1..32_u16).map(|g| (0x0040 + u32::from(g), g)).collect(),
        fs_type: 0,
    });

    let corpus: Vec<(&str, Vec<u8>)> = vec![
        (
            "NotoSansHebrew",
            std::fs::read(manifest_dir.join("assets/NotoSansHebrew-Regular.ttf")).unwrap(),
        ),
        (
            "NotoSerif",
            std::fs::read(manifest_dir.join("assets/NotoSerif-Regular.ttf")).unwrap(),
        ),
        (
            "NotoNaskhArabic",
            std::fs::read(manifest_dir.join("assets/NotoNaskhArabic-Regular.ttf")).unwrap(),
        ),
        (
            "NotoSansSymbols2",
            std::fs::read(manifest_dir.join("assets/NotoSansSymbols2-Regular.ttf")).unwrap(),
        ),
        ("SyntheticMonoComposite", synthetic_mono_composite),
    ];

    for garbage in [
        Vec::new(),
        vec![0_u8; 8],
        b"not a valid font at all".to_vec(),
        corpus[0].1[..64].to_vec(),
    ] {
        assert!(subset_truetype_font(&garbage, &BTreeSet::from([1_u16])).is_err());
    }

    for trial in 0..trials {
        let (label, base) = rng.choose(&corpus);
        let mut mutated = base.clone();
        let table_count = usize::from(u16::from_be_bytes([mutated[4], mutated[5]]));
        let target_table_idx = rng.range_usize(0, table_count);
        let rec_off = 12 + target_table_idx * 16;
        let tbl_off = usize::try_from(u32::from_be_bytes([
            mutated[rec_off + 8],
            mutated[rec_off + 9],
            mutated[rec_off + 10],
            mutated[rec_off + 11],
        ]))
        .unwrap_or(0);
        let tbl_len = usize::try_from(u32::from_be_bytes([
            mutated[rec_off + 12],
            mutated[rec_off + 13],
            mutated[rec_off + 14],
            mutated[rec_off + 15],
        ]))
        .unwrap_or(0);

        match rng.range_usize(0, 6) {
            0 => {
                // Random bitflips inside a selected table body.
                if tbl_off < mutated.len() && tbl_len > 0 {
                    let span = tbl_len.min(mutated.len() - tbl_off);
                    let flips = rng.range_usize(1, 9);
                    for _ in 0..flips {
                        let pos = tbl_off + rng.range_usize(0, span);
                        mutated[pos] ^= 1_u8 << rng.range_usize(0, 8);
                    }
                }
            }
            1 => {
                // Truncate the entire font buffer.
                let new_len = rng.range_usize(0, mutated.len().clamp(1, 4096));
                mutated.truncate(new_len);
            }
            2 => {
                // Corrupt a table directory length or offset.
                let field_off = if rng.range_usize(0, 2) == 0 {
                    rec_off + 8
                } else {
                    rec_off + 12
                };
                let corrupt_val = (rng.next_u64() as u32).to_be_bytes();
                mutated[field_off..field_off + 4].copy_from_slice(&corrupt_val);
            }
            3 => {
                // Zero or overwrite a slice of hmtx / loca / glyf / head / maxp / OS/2.
                let focus_tags: [&[u8; 4]; 6] =
                    [b"head", b"maxp", b"hhea", b"hmtx", b"loca", b"glyf"];
                let wanted = *rng.choose(&focus_tags);
                if let Some(off) = (0..table_count)
                    .map(|i| 12 + i * 16)
                    .find(|&o| &mutated[o..o + 4] == wanted)
                {
                    let toff = u32::from_be_bytes([
                        mutated[off + 8],
                        mutated[off + 9],
                        mutated[off + 10],
                        mutated[off + 11],
                    ]) as usize;
                    let tlen = u32::from_be_bytes([
                        mutated[off + 12],
                        mutated[off + 13],
                        mutated[off + 14],
                        mutated[off + 15],
                    ]) as usize;
                    if toff < mutated.len() && tlen > 0 {
                        let span = tlen.min(mutated.len() - toff);
                        let start = toff + rng.range_usize(0, span);
                        let end = (start + rng.range_usize(1, 16)).min(mutated.len());
                        for byte in &mut mutated[start..end] {
                            *byte = rng.next_u64() as u8;
                        }
                    }
                }
            }
            4 => {
                // Mutate SFNT header bytes (magic / numTables / searchRange).
                let pos = rng.range_usize(0, 12);
                mutated[pos] = rng.next_u64() as u8;
            }
            _ => {
                // Flip OS/2 fsType or head indexToLocFormat specifically.
                for wanted in [b"OS/2", b"head"] {
                    if let Some(off) = (0..table_count)
                        .map(|i| 12 + i * 16)
                        .find(|&o| &mutated[o..o + 4] == wanted)
                    {
                        let toff = u32::from_be_bytes([
                            mutated[off + 8],
                            mutated[off + 9],
                            mutated[off + 10],
                            mutated[off + 11],
                        ]) as usize;
                        let target = if wanted == b"OS/2" {
                            toff + 8
                        } else {
                            toff + 50
                        };
                        if target + 2 <= mutated.len() {
                            let val = (rng.next_u64() as u16).to_be_bytes();
                            mutated[target..target + 2].copy_from_slice(&val);
                        }
                    }
                }
            }
        }

        let gid_count = rng.range_usize(0, 12);
        let mut used = BTreeSet::new();
        for _ in 0..gid_count {
            used.insert((rng.next_u64() % 2000) as u16);
        }

        if let Ok(SubsetOutcome::Subsetted(subset)) = subset_truetype_font(&mutated, &used) {
            assert_eq!(
                subset.bytes().len() % 4,
                0,
                "DST_SEED={base_seed:#018x} trial={trial} ({label}): output not 4-byte aligned"
            );
            assert_eq!(
                sfnt_checksum_u32(subset.bytes()),
                HEAD_CHECKSUM_MAGIC,
                "DST_SEED={base_seed:#018x} trial={trial} ({label}): invalid SFNT checksum"
            );
            assert_eq!(subset.remap_gid(0), Some(0));
            let parsed = FontRef::new(subset.bytes()).unwrap_or_else(|e| {
                panic!("DST_SEED={base_seed:#018x} trial={trial} ({label}): self-parse failed: {e}")
            });
            assert_eq!(parsed.maxp().unwrap().num_glyphs(), subset.new_num_glyphs());
        }
    }
}

fn raw_glyf_slice<'a>(face: &FontRef<'a>, gid: u16) -> &'a [u8] {
    let loca = face.table_data(Tag::new(b"loca")).unwrap().as_bytes();
    let glyf = face.table_data(Tag::new(b"glyf")).unwrap().as_bytes();
    let short = face.head().unwrap().index_to_loc_format() == 0;
    let idx = usize::from(gid);
    let (start, end) = if short {
        let s = usize::from(u16::from_be_bytes([loca[idx * 2], loca[idx * 2 + 1]])) * 2;
        let e = usize::from(u16::from_be_bytes([
            loca[(idx + 1) * 2],
            loca[(idx + 1) * 2 + 1],
        ])) * 2;
        (s, e)
    } else {
        let s = u32::from_be_bytes([
            loca[idx * 4],
            loca[idx * 4 + 1],
            loca[idx * 4 + 2],
            loca[idx * 4 + 3],
        ]) as usize;
        let e = u32::from_be_bytes([
            loca[(idx + 1) * 4],
            loca[(idx + 1) * 4 + 1],
            loca[(idx + 1) * 4 + 2],
            loca[(idx + 1) * 4 + 3],
        ]) as usize;
        (s, e)
    };
    &glyf[start..end]
}

fn distinct_simple_glyf(x_max: i16) -> Vec<u8> {
    let mut out = Vec::new();
    out.extend_from_slice(&1_i16.to_be_bytes());
    out.extend_from_slice(&0_i16.to_be_bytes());
    out.extend_from_slice(&0_i16.to_be_bytes());
    out.extend_from_slice(&x_max.to_be_bytes());
    out.extend_from_slice(&600_i16.to_be_bytes());
    out.extend_from_slice(&2_u16.to_be_bytes());
    out.extend_from_slice(&0_u16.to_be_bytes());
    out.extend_from_slice(&[0x37, 0x37, 0x37]);
    out.extend_from_slice(&[0, 100, (x_max.rem_euclid(200) + 1) as u8]);
    out.extend_from_slice(&[0, 200, 0]);
    out
}

#[test]
fn dst_dag_depth_limit_loca_short_cmap_ffff_and_with_cmap_parity() {
    let make_basic_spec = |glyphs: Vec<Vec<u8>>, num_hmetrics: u16| {
        let count = u16::try_from(glyphs.len()).unwrap();
        let advances: Vec<(u16, i16)> = (0..num_hmetrics)
            .map(|i| (400 + i * 10, i.cast_signed() - 10))
            .collect();
        let tail_lsbs: Vec<i16> = (num_hmetrics..count)
            .map(|i| i.cast_signed() * 2 - 30)
            .collect();
        let cmap_mappings: Vec<(u32, u16)> =
            (1..count).map(|g| (0x0040_u32 + u32::from(g), g)).collect();
        SyntheticTtfSpec {
            glyphs,
            num_hmetrics,
            advances,
            tail_lsbs,
            cmap_mappings,
            fs_type: 0,
        }
    };

    // 1. Bottom-up DAG composite depth bypass regression: visiting a deep shared node
    // at shallow depth before its deeper parent must still enforce MAX_COMPOSITE_DEPTH = 32.
    let mut dag_glyphs = vec![Vec::new(), simple_triangle_glyf()];
    for gid in 2..=60_u16 {
        dag_glyphs.push(composite_glyf(&[(0, gid - 1)]));
    }
    let dag_ttf = build_synthetic_ttf(&make_basic_spec(dag_glyphs, 61));

    // Shared node 16 (height 15) visited before 33 (total height 32) stays at exact limit.
    verify_subset_invariants("dag-boundary-32", &dag_ttf, &BTreeSet::from([16_u16, 33]));

    // Visiting 18 and 20 first previously poisoned fully_expanded and bypassed depth > 32 on 34..=60.
    for used in [
        BTreeSet::from([18_u16, 34]),
        BTreeSet::from([18_u16, 20, 34]),
        BTreeSet::from([10_u16, 20, 30, 40, 50, 60]),
    ] {
        let err = subset_truetype_font(&dag_ttf, &used).unwrap_err();
        assert!(
            err.to_string().contains("exceeds maximum depth"),
            "bottom-up DAG {used:?} bypassed MAX_COMPOSITE_DEPTH: {err}"
        );
    }

    // 2. Synthetic LocaFormat::Short (indexToLocFormat = 0) font subsetting and merging.
    let short_spec = SyntheticTtfSpec {
        glyphs: vec![
            Vec::new(),
            distinct_simple_glyf(210),
            distinct_simple_glyf(320),
            composite_glyf(&[(0, 1), (0, 2)]),
            Vec::new(),
            distinct_simple_glyf(430),
        ],
        num_hmetrics: 3,
        advances: vec![(500, 0), (520, 10), (540, -5)],
        tail_lsbs: vec![15, 0, 20],
        cmap_mappings: vec![
            (0x0041, 1),
            (0x0042, 2),
            (0x00C0, 3),
            (0x0020, 4),
            (0x0043, 5),
        ],
        fs_type: 0,
    };
    let short_ttf = build_synthetic_ttf_with_loca(&short_spec, true);
    let short_face = FontRef::new(&short_ttf).unwrap();
    assert_eq!(short_face.head().unwrap().index_to_loc_format(), 0);
    verify_subset_invariants("loca-short", &short_ttf, &BTreeSet::from([3_u16, 4, 5]));

    let SubsetOutcome::Subsetted(sub_a) =
        subset_truetype_font(&short_ttf, &BTreeSet::from([1_u16, 3])).unwrap()
    else {
        panic!("expected subsetted");
    };
    let fp_short = subset_merge_fingerprint(&short_ttf).unwrap().unwrap();
    let fp_long_sub = subset_merge_fingerprint(sub_a.bytes()).unwrap().unwrap();
    assert_eq!(
        fp_short, fp_long_sub,
        "LocaFormat::Short source and LocaFormat::Long subset must share merge fingerprint"
    );
    let merged_short = merge_truetype_subsets(&[&short_ttf, sub_a.bytes()], "ShortLoca").unwrap();
    assert_eq!(
        FontRef::new(merged_short.bytes())
            .unwrap()
            .head()
            .unwrap()
            .index_to_loc_format(),
        1
    );

    // 3. U+FFFF cmap edge case (BMP sentinel triggers Format 12 without astral codepoints).
    let ffff_spec = SyntheticTtfSpec {
        glyphs: vec![
            Vec::new(),
            distinct_simple_glyf(220),
            distinct_simple_glyf(330),
            distinct_simple_glyf(440),
        ],
        num_hmetrics: 4,
        advances: vec![(500, 0), (510, 5), (520, 10), (530, 15)],
        tail_lsbs: Vec::new(),
        cmap_mappings: vec![(0x0041, 1), (0xFFFE, 2), (0xFFFF, 3)],
        fs_type: 0,
    };
    let ffff_ttf = build_synthetic_ttf(&ffff_spec);
    verify_subset_invariants("cmap-u-ffff", &ffff_ttf, &BTreeSet::from([1_u16, 2, 3]));
    let SubsetOutcome::Subsetted(ffff_sub1) =
        subset_truetype_font(&ffff_ttf, &BTreeSet::from([1_u16, 3])).unwrap()
    else {
        panic!("expected subsetted");
    };
    let SubsetOutcome::Subsetted(ffff_sub2) =
        subset_truetype_font(&ffff_ttf, &BTreeSet::from([1_u16, 2])).unwrap()
    else {
        panic!("expected subsetted");
    };
    let ffff_face = FontRef::new(ffff_sub1.bytes()).unwrap();
    assert_eq!(
        ffff_face
            .charmap()
            .map('\u{FFFF}')
            .map(skrifa::GlyphId::to_u32),
        Some(u32::from(ffff_sub1.remap_gid(3).unwrap()))
    );
    let ffff_cmap = ffff_face.table_data(Tag::new(b"cmap")).unwrap().as_bytes();
    assert_eq!(u16::from_be_bytes([ffff_cmap[2], ffff_cmap[3]]), 4);

    let merged_ffff =
        merge_truetype_subsets(&[ffff_sub1.bytes(), ffff_sub2.bytes()], "FfffFont").unwrap();
    let merged_ffff_face = FontRef::new(merged_ffff.bytes()).unwrap();
    assert_eq!(
        merged_ffff_face
            .charmap()
            .map('\u{FFFF}')
            .map(skrifa::GlyphId::to_u32),
        Some(u32::from(
            merged_ffff
                .remap_gid(0, ffff_sub1.remap_gid(3).unwrap())
                .unwrap()
        ))
    );

    // 4. subset_truetype_font_with_cmap(Some(sorted_index)) vs None byte-for-byte parity.
    let manifest_dir = Path::new(env!("CARGO_MANIFEST_DIR"));
    for rel in [
        "assets/NotoSerif-Regular.ttf",
        "assets/NotoNaskhArabic-Regular.ttf",
        "assets/NotoSansHebrew-Regular.ttf",
        "assets/NotoSansSymbols2-Regular.ttf",
        "tests/fixtures/fonts/NotoSansSC-Regular.ttf",
    ] {
        let raw = std::fs::read(manifest_dir.join(rel)).unwrap();
        let face = FontRef::new(&raw).unwrap();
        let mut index: Vec<(u16, u32)> = face
            .charmap()
            .mappings()
            .filter_map(|(cp, gid)| u16::try_from(gid.to_u32()).ok().map(|g| (g, cp)))
            .collect();
        index.sort_unstable();

        let num_glyphs = face.maxp().unwrap().num_glyphs();
        let step = (num_glyphs / 32).max(1);
        let used: BTreeSet<u16> = (1..num_glyphs)
            .step_by(usize::from(step))
            .take(40)
            .collect();

        let SubsetOutcome::Subsetted(with_none) =
            subset_truetype_font_with_cmap(&raw, &used, None).unwrap()
        else {
            panic!("expected subsetted for {rel}");
        };
        let SubsetOutcome::Subsetted(with_index) =
            subset_truetype_font_with_cmap(&raw, &used, Some(&index)).unwrap()
        else {
            panic!("expected subsetted for {rel}");
        };
        assert_eq!(
            with_none.bytes(),
            with_index.bytes(),
            "subset_truetype_font_with_cmap byte divergence for {rel}"
        );
        assert_eq!(with_none.old_to_new(), with_index.old_to_new());
        assert_eq!(with_none.new_to_old(), with_index.new_to_old());
    }

    let unsorted = [(5_u16, 0x41_u32), (2_u16, 0x42_u32)];
    let unsorted_err =
        subset_truetype_font_with_cmap(&short_ttf, &BTreeSet::from([1_u16]), Some(&unsorted))
            .unwrap_err();
    assert!(unsorted_err.to_string().contains("sorted"));
}

#[test]
fn dst_seeded_merge_truetype_subsets_across_all_fonts() {
    let base_seed = dst_seed(DEFAULT_SUBSET_DST_SEED);
    let trials = dst_trials(6);
    let mut rng = SplitMix64::new(base_seed ^ 0xF033_0003);

    let manifest_dir = Path::new(env!("CARGO_MANIFEST_DIR"));
    let font_paths = [
        (
            "NotoSerif-Regular",
            manifest_dir.join("assets/NotoSerif-Regular.ttf"),
        ),
        (
            "NotoNaskhArabic-Regular",
            manifest_dir.join("assets/NotoNaskhArabic-Regular.ttf"),
        ),
        (
            "NotoSansHebrew-Regular",
            manifest_dir.join("assets/NotoSansHebrew-Regular.ttf"),
        ),
        (
            "NotoSansSymbols2-Regular",
            manifest_dir.join("assets/NotoSansSymbols2-Regular.ttf"),
        ),
        (
            "NotoSansDevanagari-Regular",
            manifest_dir.join("tests/fixtures/fonts/NotoSansDevanagari-Regular.ttf"),
        ),
        (
            "NotoSansThai-Regular",
            manifest_dir.join("tests/fixtures/fonts/NotoSansThai-Regular.ttf"),
        ),
        (
            "NotoSansSC-Regular",
            manifest_dir.join("tests/fixtures/fonts/NotoSansSC-Regular.ttf"),
        ),
    ];

    let mut sample_subsets_by_font: Vec<(&str, Vec<u8>)> = Vec::new();

    for (ps_name, path) in &font_paths {
        let raw = std::fs::read(path).unwrap();
        let face = FontRef::new(&raw).unwrap();
        let num_glyphs = face.maxp().unwrap().num_glyphs();
        let loca = face.loca(None).unwrap();
        let glyf = face.glyf().unwrap();
        let composite_gids: Vec<u16> = (1..num_glyphs)
            .filter(|&gid| {
                matches!(
                    loca.get_glyf(skrifa::GlyphId::from(gid), &glyf),
                    Ok(Some(Glyph::Composite(_)))
                )
            })
            .collect();
        let astral_gids: Vec<u16> = face
            .charmap()
            .mappings()
            .filter_map(|(cp, gid)| {
                (cp > 0xFFFF)
                    .then(|| u16::try_from(gid.to_u32()).ok())
                    .flatten()
                    .filter(|&g| g != 0)
            })
            .take(24)
            .collect();

        let shared_pool: Vec<u16> = (0..12)
            .map(|_| u16::try_from(rng.range_usize(1, usize::from(num_glyphs))).unwrap())
            .collect();

        for trial in 0..trials {
            let subset_count = rng.range_usize(2, 13);
            let mut subset_bytes_owned: Vec<Vec<u8>> = Vec::with_capacity(subset_count);
            let mut sum_input_glyphs = 0_usize;

            for page_idx in 0..subset_count {
                let mut used = BTreeSet::new();
                for &g in shared_pool.iter().take(4) {
                    used.insert(g);
                }
                if !composite_gids.is_empty() {
                    used.insert(*rng.choose(&composite_gids));
                }
                if !astral_gids.is_empty() && page_idx % 2 == 0 {
                    used.insert(*rng.choose(&astral_gids));
                }
                let extra = rng.range_usize(1, usize::from(num_glyphs).clamp(2, 24));
                for _ in 0..extra {
                    let g = u16::try_from(rng.range_usize(1, usize::from(num_glyphs))).unwrap();
                    used.insert(g);
                }
                let SubsetOutcome::Subsetted(sub) = subset_truetype_font(&raw, &used).unwrap()
                else {
                    panic!("expected subsetted for {ps_name}");
                };
                sum_input_glyphs += usize::from(sub.new_num_glyphs());
                subset_bytes_owned.push(sub.into_bytes());
            }

            if trial == 0 {
                sample_subsets_by_font.push((*ps_name, subset_bytes_owned[0].clone()));
            }

            let first_fp = subset_merge_fingerprint(&subset_bytes_owned[0])
                .unwrap()
                .expect("subsettable font must produce fingerprint");
            for sub in &subset_bytes_owned[1..] {
                assert_eq!(
                    subset_merge_fingerprint(sub).unwrap(),
                    Some(first_fp),
                    "DST_SEED={base_seed:#018x} {ps_name}/trial-{trial}: fingerprint mismatch"
                );
            }

            let slices: Vec<&[u8]> = subset_bytes_owned.iter().map(Vec::as_slice).collect();
            let merged = merge_truetype_subsets(&slices, ps_name).unwrap_or_else(|e| {
                panic!("DST_SEED={base_seed:#018x} {ps_name}/trial-{trial}: merge failed: {e}")
            });

            assert_eq!(merged.bytes().len() % 4, 0);
            assert_eq!(sfnt_checksum_u32(merged.bytes()), HEAD_CHECKSUM_MAGIC);
            assert!(merged.tag().as_bytes().iter().all(u8::is_ascii_uppercase));
            assert_eq!(merged.gid_maps.len(), subset_count);
            assert!(
                usize::from(merged.num_glyphs()) < sum_input_glyphs,
                "DST_SEED={base_seed:#018x} {ps_name}/trial-{trial}: expected dedup ({} vs sum {sum_input_glyphs})",
                merged.num_glyphs()
            );

            let merged_face = FontRef::new(merged.bytes()).unwrap();
            assert_eq!(
                merged_face.maxp().unwrap().num_glyphs(),
                merged.num_glyphs()
            );
            assert_eq!(
                merged_face.hhea().unwrap().number_of_h_metrics(),
                merged.num_glyphs()
            );
            assert_eq!(merged_face.head().unwrap().index_to_loc_format(), 1);

            let merged_hmtx = merged_face.hmtx().unwrap();
            let merged_loca = merged_face.loca(None).unwrap();
            let merged_glyf = merged_face.glyf().unwrap();
            let merged_charmap = merged_face.charmap();

            for (sub_idx, sub_bytes) in slices.iter().enumerate() {
                let sub_face = FontRef::new(sub_bytes).unwrap();
                let sub_num = sub_face.maxp().unwrap().num_glyphs();
                assert_eq!(merged.gid_maps[sub_idx].len(), usize::from(sub_num));
                assert_eq!(merged.remap_gid(sub_idx, 0), Some(0));

                let sub_hmtx = sub_face.hmtx().unwrap();
                let sub_loca = sub_face.loca(None).unwrap();
                let sub_glyf = sub_face.glyf().unwrap();

                for sub_gid in 0..sub_num {
                    let merged_gid = merged.remap_gid(sub_idx, sub_gid).unwrap_or_else(|| {
                        panic!("{ps_name}/trial-{trial}: missing map for ({sub_idx}, {sub_gid})")
                    });
                    assert!(merged_gid < merged.num_glyphs());

                    let sid = skrifa::GlyphId::from(sub_gid);
                    let mid = skrifa::GlyphId::from(merged_gid);
                    assert_eq!(sub_hmtx.advance(sid), merged_hmtx.advance(mid));
                    assert_eq!(sub_hmtx.side_bearing(sid), merged_hmtx.side_bearing(mid));

                    match sub_loca.get_glyf(sid, &sub_glyf).unwrap() {
                        None => {
                            assert!(
                                merged_loca.get_glyf(mid, &merged_glyf).unwrap().is_none(),
                                "{ps_name}/trial-{trial}: empty glyph became non-empty"
                            );
                        }
                        Some(Glyph::Simple(_)) => {
                            assert_eq!(
                                raw_glyf_slice(&sub_face, sub_gid),
                                raw_glyf_slice(&merged_face, merged_gid),
                                "{ps_name}/trial-{trial}: simple glyph outline diverged"
                            );
                        }
                        Some(Glyph::Composite(sub_comp)) => {
                            let Some(Glyph::Composite(merged_comp)) =
                                merged_loca.get_glyf(mid, &merged_glyf).unwrap()
                            else {
                                panic!("{ps_name}/trial-{trial}: composite lost composite kind");
                            };
                            let expected_comps: Vec<u16> = sub_comp
                                .components()
                                .map(|c| {
                                    let old_c = u16::try_from(c.glyph.to_u32()).unwrap();
                                    merged.remap_gid(sub_idx, old_c).unwrap()
                                })
                                .collect();
                            let actual_comps: Vec<u16> = merged_comp
                                .components()
                                .map(|c| u16::try_from(c.glyph.to_u32()).unwrap())
                                .collect();
                            assert_eq!(actual_comps, expected_comps);
                        }
                    }
                }

                for (cp, gid) in sub_face.charmap().mappings() {
                    if let Ok(sub_gid) = u16::try_from(gid.to_u32())
                        && sub_gid != 0
                        && let Some(ch) = char::from_u32(cp)
                    {
                        let expected_mg = merged.remap_gid(sub_idx, sub_gid).unwrap();
                        assert_eq!(
                            merged_charmap.map(ch).map(skrifa::GlyphId::to_u32),
                            Some(u32::from(expected_mg)),
                            "{ps_name}/trial-{trial}: cmap parity failed for U+{cp:04X}"
                        );
                    }
                }
            }

            // Reversing input order must yield byte-identical SFNT and identical SubsetTag.
            let rev_slices: Vec<&[u8]> = slices.iter().rev().copied().collect();
            let merged_rev = merge_truetype_subsets(&rev_slices, ps_name).unwrap();
            assert_eq!(merged.bytes(), merged_rev.bytes());
            assert_eq!(merged.tag(), merged_rev.tag());
        }
    }

    // Input-count, empty-name, fsType=0x0100, mismatched-font, mismatched-.notdef,
    // conflicting-cmap, and DAG/cycle rejection invariants.
    assert!(merge_truetype_subsets(&[], "NotoSerif-Regular").is_err());
    assert!(
        merge_truetype_subsets(
            &[sample_subsets_by_font[0].1.as_slice()],
            "NotoSerif-Regular"
        )
        .is_err()
    );
    assert!(
        merge_truetype_subsets(
            &[
                sample_subsets_by_font[0].1.as_slice(),
                sample_subsets_by_font[0].1.as_slice(),
            ],
            ""
        )
        .is_err()
    );

    let no_sub_a = patch_os2_fs_type_in_ttf(&sample_subsets_by_font[0].1, 0x0100);
    assert_eq!(subset_merge_fingerprint(&no_sub_a).unwrap(), None);
    let fs_err = merge_truetype_subsets(&[&no_sub_a, &no_sub_a], "NotoSerif-Regular").unwrap_err();
    assert!(fs_err.to_string().contains("fsType"));

    assert_ne!(
        subset_merge_fingerprint(&sample_subsets_by_font[0].1).unwrap(),
        subset_merge_fingerprint(&sample_subsets_by_font[2].1).unwrap()
    );
    let mismatch_err = merge_truetype_subsets(
        &[
            sample_subsets_by_font[0].1.as_slice(),
            sample_subsets_by_font[2].1.as_slice(),
        ],
        "MixedFont",
    )
    .unwrap_err();
    assert!(mismatch_err.to_string().contains("mismatched global"));

    // Mismatched .notdef outline rejected cleanly.
    let base_notdef_a = build_synthetic_ttf(&SyntheticTtfSpec {
        glyphs: vec![distinct_simple_glyf(180), distinct_simple_glyf(240)],
        num_hmetrics: 2,
        advances: vec![(500, 0), (520, 0)],
        tail_lsbs: Vec::new(),
        cmap_mappings: vec![(0x41, 1)],
        fs_type: 0,
    });
    let base_notdef_b = build_synthetic_ttf(&SyntheticTtfSpec {
        glyphs: vec![distinct_simple_glyf(195), distinct_simple_glyf(240)],
        num_hmetrics: 2,
        advances: vec![(500, 0), (520, 0)],
        tail_lsbs: Vec::new(),
        cmap_mappings: vec![(0x41, 1)],
        fs_type: 0,
    });
    let notdef_err =
        merge_truetype_subsets(&[&base_notdef_a, &base_notdef_b], "Notdef").unwrap_err();
    assert!(notdef_err.to_string().contains(".notdef"));

    // Conflicting cmap mapping for identical codepoint rejected cleanly.
    let conflict_a = build_synthetic_ttf(&SyntheticTtfSpec {
        glyphs: vec![Vec::new(), distinct_simple_glyf(210)],
        num_hmetrics: 2,
        advances: vec![(500, 0), (520, 0)],
        tail_lsbs: Vec::new(),
        cmap_mappings: vec![(0x41, 1)],
        fs_type: 0,
    });
    let conflict_b = build_synthetic_ttf(&SyntheticTtfSpec {
        glyphs: vec![Vec::new(), distinct_simple_glyf(310)],
        num_hmetrics: 2,
        advances: vec![(500, 0), (520, 0)],
        tail_lsbs: Vec::new(),
        cmap_mappings: vec![(0x41, 1)],
        fs_type: 0,
    });
    let conflict_err = merge_truetype_subsets(&[&conflict_a, &conflict_b], "Conflict").unwrap_err();
    assert!(conflict_err.to_string().contains("conflicting cmap"));

    // Cyclic and depth > 32 composites inside merge inputs rejected cleanly.
    let cycle_sub = build_synthetic_ttf(&SyntheticTtfSpec {
        glyphs: vec![Vec::new(), composite_glyf(&[(0, 1)])],
        num_hmetrics: 2,
        advances: vec![(500, 0), (500, 0)],
        tail_lsbs: Vec::new(),
        cmap_mappings: vec![(0x41, 1)],
        fs_type: 0,
    });
    let cyc_err = merge_truetype_subsets(&[&cycle_sub, &cycle_sub], "Cycle").unwrap_err();
    assert!(cyc_err.to_string().contains("cyclic composite"));

    let mut deep_glyphs = vec![Vec::new(), simple_triangle_glyf()];
    for gid in 2..=35_u16 {
        deep_glyphs.push(composite_glyf(&[(0, gid - 1)]));
    }
    let deep_count = u16::try_from(deep_glyphs.len()).unwrap();
    let deep_sub = build_synthetic_ttf(&SyntheticTtfSpec {
        glyphs: deep_glyphs,
        num_hmetrics: deep_count,
        advances: vec![(500, 0); usize::from(deep_count)],
        tail_lsbs: Vec::new(),
        cmap_mappings: (1..deep_count).map(|g| (0x40 + u32::from(g), g)).collect(),
        fs_type: 0,
    });
    let depth_err = merge_truetype_subsets(&[&deep_sub, &deep_sub], "Deep").unwrap_err();
    assert!(depth_err.to_string().contains("exceeds maximum depth"));
}

#[test]
fn dst_seeded_merge_truetype_subsets_adversarial_mutation_fuzzer() {
    let base_seed = dst_seed(DEFAULT_SUBSET_DST_SEED);
    let trials = dst_trials(120);
    let mut rng = SplitMix64::new(base_seed ^ 0xF044_0004);

    let manifest_dir = Path::new(env!("CARGO_MANIFEST_DIR"));
    let mut seed_pairs: Vec<(&str, Vec<u8>, Vec<u8>)> = Vec::new();
    for (label, rel) in [
        ("NotoSerif-Regular", "assets/NotoSerif-Regular.ttf"),
        (
            "NotoNaskhArabic-Regular",
            "assets/NotoNaskhArabic-Regular.ttf",
        ),
        (
            "NotoSansHebrew-Regular",
            "assets/NotoSansHebrew-Regular.ttf",
        ),
        (
            "NotoSansSymbols2-Regular",
            "assets/NotoSansSymbols2-Regular.ttf",
        ),
    ] {
        let raw = std::fs::read(manifest_dir.join(rel)).unwrap();
        let face = FontRef::new(&raw).unwrap();
        let num_glyphs = face.maxp().unwrap().num_glyphs();
        let g1: BTreeSet<u16> = (1..num_glyphs.min(20)).collect();
        let g2: BTreeSet<u16> = (10..num_glyphs.min(35)).collect();
        let SubsetOutcome::Subsetted(s1) = subset_truetype_font(&raw, &g1).unwrap() else {
            panic!("expected subsetted");
        };
        let SubsetOutcome::Subsetted(s2) = subset_truetype_font(&raw, &g2).unwrap() else {
            panic!("expected subsetted");
        };
        seed_pairs.push((label, s1.into_bytes(), s2.into_bytes()));
    }

    for garbage in [
        Vec::new(),
        vec![0_u8; 8],
        b"not a valid sfnt".to_vec(),
        seed_pairs[0].1[..64].to_vec(),
    ] {
        assert!(subset_merge_fingerprint(&garbage).is_err());
        assert!(merge_truetype_subsets(&[&garbage, &seed_pairs[0].1], "Bad").is_err());
    }

    for trial in 0..trials {
        let (label, base_a, base_b) = rng.choose(&seed_pairs);
        let mut mut_a = base_a.clone();
        let mut mut_b = base_b.clone();

        let target = if rng.range_usize(0, 2) == 0 {
            &mut mut_a
        } else {
            &mut mut_b
        };
        let table_count = usize::from(u16::from_be_bytes([target[4], target[5]]));
        let table_idx = rng.range_usize(0, table_count);
        let rec_off = 12 + table_idx * 16;
        let tbl_off = u32::from_be_bytes([
            target[rec_off + 8],
            target[rec_off + 9],
            target[rec_off + 10],
            target[rec_off + 11],
        ]) as usize;
        let tbl_len = u32::from_be_bytes([
            target[rec_off + 12],
            target[rec_off + 13],
            target[rec_off + 14],
            target[rec_off + 15],
        ]) as usize;

        match rng.range_usize(0, 6) {
            0 => {
                if tbl_off < target.len() && tbl_len > 0 {
                    let span = tbl_len.min(target.len() - tbl_off);
                    for _ in 0..rng.range_usize(1, 9) {
                        let pos = tbl_off + rng.range_usize(0, span);
                        target[pos] ^= 1_u8 << rng.range_usize(0, 8);
                    }
                }
            }
            1 => {
                let cut = rng.range_usize(0, target.len().clamp(1, 2048));
                target.truncate(cut);
            }
            2 => {
                let field_off = if rng.range_usize(0, 2) == 0 {
                    rec_off + 8
                } else {
                    rec_off + 12
                };
                let corrupt = (rng.next_u64() as u32).to_be_bytes();
                target[field_off..field_off + 4].copy_from_slice(&corrupt);
            }
            3 => {
                let focus: [&[u8; 4]; 7] = [
                    b"head", b"maxp", b"hhea", b"hmtx", b"loca", b"glyf", b"cmap",
                ];
                let wanted = *rng.choose(&focus);
                if let Some(off) = (0..table_count)
                    .map(|i| 12 + i * 16)
                    .find(|&o| &target[o..o + 4] == wanted)
                {
                    let toff = u32::from_be_bytes([
                        target[off + 8],
                        target[off + 9],
                        target[off + 10],
                        target[off + 11],
                    ]) as usize;
                    let tlen = u32::from_be_bytes([
                        target[off + 12],
                        target[off + 13],
                        target[off + 14],
                        target[off + 15],
                    ]) as usize;
                    if toff < target.len() && tlen > 0 {
                        let span = tlen.min(target.len() - toff);
                        let start = toff + rng.range_usize(0, span);
                        let end = (start + rng.range_usize(1, 16)).min(target.len());
                        for byte in &mut target[start..end] {
                            *byte = rng.next_u64() as u8;
                        }
                    }
                }
            }
            4 => {
                let pos = rng.range_usize(0, 12);
                target[pos] = rng.next_u64() as u8;
            }
            _ => {
                let pos = rng.range_usize(0, target.len());
                target[pos] ^= 0xFF;
            }
        }

        let _ = subset_merge_fingerprint(&mut_a);
        let _ = subset_merge_fingerprint(&mut_b);

        if let Ok(merged) = merge_truetype_subsets(&[&mut_a, &mut_b], label) {
            assert_eq!(
                merged.bytes().len() % 4,
                0,
                "DST_SEED={base_seed:#018x} trial={trial} ({label}): output not 4-byte aligned"
            );
            assert_eq!(
                sfnt_checksum_u32(merged.bytes()),
                HEAD_CHECKSUM_MAGIC,
                "DST_SEED={base_seed:#018x} trial={trial} ({label}): invalid SFNT checksum"
            );
            assert_eq!(merged.remap_gid(0, 0), Some(0));
            assert_eq!(merged.remap_gid(1, 0), Some(0));
            let parsed = FontRef::new(merged.bytes()).unwrap_or_else(|e| {
                panic!("DST_SEED={base_seed:#018x} trial={trial} ({label}): self-parse failed: {e}")
            });
            assert_eq!(parsed.maxp().unwrap().num_glyphs(), merged.num_glyphs());
        }
    }
}
