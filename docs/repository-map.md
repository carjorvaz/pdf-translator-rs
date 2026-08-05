# Repository map and visual invariants

- `crates/pdf-translator-core/src/pdf/`: extraction, page geometry, overlay layout, embedded fonts, and MuPDF rendering.
- `crates/pdf-translator-core/tests/integration.rs`: behavior-level core integration tests and the small legacy PDF fixture.
- `crates/pdf-translator-core/tests/visual_regression.rs`: deterministic synthetic pages, overlay rendering, and tolerant visual measurements.
- `crates/pdf-translator-core/tests/fixtures/visual/`: checked-in PNG page rasters plus geometry/ink measurements. The source PDF is generated in memory so its CropBox, rotations, colors, and coordinates remain reviewable as code.
- `scripts/visual-regression`: the single Nix-backed verify/regenerate entry point.
- `flake.nix`: pinned native MuPDF/font dependencies and the fmt, clippy, docs, and test checks used by CI.

## Visual regression contract

The harness renders at a fixed 144 DPI (2 pixels per PDF point) with the MuPDF pinned by `flake.lock`; both verification and regeneration enter the same Nix dev shell. Every measured text pixel comes from the repository's embedded Noto Serif—synthetic source regions use vector fills, never a host-font fallback—and fixture colors are explicit sRGB values. Decoded RGBA goldens cover each full page and every overlay plus a 10-point margin, including gaps between adjacent columns. A pixel may differ by at most 4 per channel; at most 0.1% of a page or 0.5% of an expanded overlay region may exceed that edge tolerance. Geometry keeps its 2-pixel/2% ink tolerances.

Each source bbox contains deterministic dark vector marks: the harness renders the source fixture to prove those marks exist, then proves covers remove them. Marks immediately above and below every bbox, plus marks between adjacent columns, must remain intact. Uniform tan must be preserved, while a deterministic high-variance illustration must receive the safe white fallback.

Run `./scripts/visual-regression`. Normal and CI runs are compare-only. If an intentional layout change is visually reviewed, run `./scripts/visual-regression --update`, inspect the PNG and JSON diffs, then rerun the verify command. Never update goldens merely to make a failure disappear.
