# AGENTS.md

Workspace for `pdf-translator-rs` (Rust 2024, Nix-pinned dependencies, colocated Git + Jujutsu `.jj/`).

## Layout

- `crates/pdf-translator-core/`: pure-Rust PDF backend (`hayro 0.9` + `hayro-interpret`/`hayro-syntax`, single-parse `Arc<Pdf>` extractor/writer + `flate2`, TigerStyle `stext` extraction with in-pass `/PDFTranslator` `/ActualText` isolation), geometry, layout/shaping, embedded Noto fonts, TrueType subsetting & document-level subset merging in `combine_pdfs`, overlay generation, read-only `DotEnv`, lock-free cache actors, pure-Rust `image-webp`/`png` encoding, `rustls-tls` OpenAI-compatible translator (with page-level batched JSON translation, per-page uncached deduplication, bounded `<=16` blocks / `<=8,000` chars chunks, L1 per-block cache integration, and automatic single-block fallback), and OTLP/HTTP JSON telemetry.
- `crates/pdf-translator-cli/`: `pdf-translate` batch CLI binary (`default-features = false`, bounded `buffer_unordered` concurrency).
- `crates/pdf-translator-web/`: `pdf-translator-web` Axum + HTMX/Askama web server (`templates/`, `static/`) with lock-free Tokio actors (`SessionRegistryActor`, `SessionActor`, `RenderCacheActor`).
- `scripts/verify`: Nix-backed verification & hillclimbing runner (`--quick`, `--bench`, `--bench-json`) enforcing static hard rules and `Cargo.lock` crates.io/checksum provenance. `scripts/visual-regression`: visual golden verify/update. `scripts/fable-regression`: opt-in SHA-256-verified archive.org scan regression.

## Hard Rules

- **No agent-written unit tests**: Do NOT add `#[cfg(test)]` modules, `#[cfg(...test...)]`/`#[cfg_attr(...test...)]`, or `#[test]` inside `src/`. Put verification in:
  - Deterministic Simulation Tests (`crates/*/tests/dst_*.rs`, including exhaustive cache model checking, geometry algebraic proofs, Flate decompression-bomb / `writer.rs` AST round-trips, and 100-page subset-merge scale proofs in `crates/pdf-translator-core/tests/dst_formal_invariants.rs`)
  - Poppler differential tests (`crates/pdf-translator-core/tests/differential_poppler.rs`)
  - Behavior/integration and visual regression suites (`crates/*/tests/integration.rs`, `crates/pdf-translator-core/tests/visual_regression.rs`, `crates/pdf-translator-cli/tests/*.rs`)
  - Measurable benchmarks (`crates/pdf-translator-core/benches/pipeline.rs`, including 20-page and 100-page single-parse/subset-merge scaling)
- **No `.skills/` or `docs/` directories**: Keep agent rules here and user docs in `README.md`.
- **No filler comments**: Never write section banners (`// ===`, `// ---`), paraphrase comments, or PR/fix labels. Encode invariants in types; comment only non-obvious safety, PDF-spec, or ordering invariants that types cannot express.
- **Type-encoded state machines**: Replace ad-hoc booleans, `Option` pairs, raw unchecked strings/floats, and runtime-checked state combos with Rust types so invalid states are unrepresentable at compile time.
- **Lock-free concurrency**: Never use `Mutex`, `RwLock`, or `PoisonError` in `crates/*/src/`; coordinate shared mutable state with lock-free Tokio actors, typed channels, and explicit ownership.
- **Parallelize independent async work**: Use `tokio::join!` and bounded `futures::stream::buffer_unordered` instead of sequential `.await` loops.
- **TigerStyle discipline**: Enforce explicit upper bounds on every allocation, queue, retry, cache, and file size; assert invariants explicitly; never fall back silently in ways that return corrupted output or poison caches.
- **Pure-Rust stack**: Keep PDF parsing/rendering/extraction/writing (`hayro 0.9` + `flate2`), image encoding (`png`/`image-webp`), and TLS (`rustls-tls`) free of external C libraries and git dependencies (workspace `#![deny(unsafe_code)]`, zero `#[allow(unsafe_code)]`); never reintroduce `mupdf`, `mujs`, `bindgen`, `pdfium`, `libwebp-sys`, `openssl-sys`, `security-framework-sys`, `schannel`, `lopdf`, `dotenvy`, `indicatif`, `mime_guess`, or `git+` dependencies in `Cargo.lock`; every non-workspace `[[package]]` in `Cargo.lock` must come from `registry+https://github.com/rust-lang/crates.io-index` with a 64-hex-char `checksum` (enforced by `scripts/verify` and `flake.nix` `checks.static-checks`).
- **Fonts, caching & observability**: Subset embedded TrueType `FontFile2` streams to used glyphs (respecting `OS/2 fsType` no-subsetting bit, with `ABCDEF+` prefixes, document-level subset merging in `combine_pdfs`, and Poppler/`hayro` parity); preserve non-poisoning, PDF-validated page- and block-level translation caching (including L1 per-block cache reuse and automatic single-block fallback for batched LLM translation); keep structured `tracing` spans (propagated across all `spawn_blocking` and actor boundaries, including `llm_translate_batch`) with optional OTLP export activated only when `OTEL_EXPORTER_OTLP_ENDPOINT` or `OTEL_EXPORTER_OTLP_TRACES_ENDPOINT` is set.

## Build & Verification Environment

Host PATH has `nix` only (no host `cargo`/`rustc`). Run all Rust and PDF tools through `nix develop --command ...` (non-interactive stdout is quiet; the welcome banner prints only in an interactive TTY).

Single verification & hillclimbing entry point (runs static hard-rule checks, `fmt`, `clippy`, `doc`, `test`, and flake/silent-devShell checks with low-disk Cargo env; set `VERIFY_OFFLINE=1` or `--offline` when offline):

```bash
./scripts/verify               # full gate required before finishing changes
./scripts/verify --quick       # tight loop: static checks, fmt, clippy, test
./scripts/verify --bench       # full gate + pipeline benchmark table
./scripts/verify --bench-json  # full gate + JSON benchmark metrics for hillclimbing
```

Low-disk / fast-loop prefix for ad-hoc Cargo commands (avoids debuginfo and incremental cache bloat):

```bash
nix develop --command env \
  CARGO_PROFILE_DEV_DEBUG=0 \
  CARGO_PROFILE_TEST_DEBUG=0 \
  CARGO_INCREMENTAL=0 \
  cargo <subcommand>
```

- Workspace lints (`Cargo.toml`) enforce `unsafe_code = "deny"`, `correctness = "deny"`, `pedantic`/`nursery`/`cargo`, and `unwrap_used`/`expect_used`/`panic`/`print_stdout`/`print_stderr` across `--all-targets`. Handle errors explicitly in production code; keep any test-only `#![allow(...)]` scoped tightly to integration/DST test binaries.
- `nix flake check` runs packages (`doCheck = false`), `static-checks`, `fmt`, `clippy`, `doc`, and `test` (with `poppler-utils`, plus Linux-only `nixos-service`); avoid it on low-disk hosts where `/nix/store` space is constrained.
- Poppler differential oracles are bundled in `devShell`: `pdfinfo`, `pdffonts`, `pdftoppm`, `pdftotext`. Run them via `nix develop --command` instead of guessing PDF structure, font deduplication, text extraction, or raster output.
- VCS is colocated Git + Jujutsu (`.git/` + `.jj/`). Concurrent workers sharing a worktree must not run `git add`, `git commit`, `git mv`, or `jj` write commands simultaneously.

## Visual Regression Contract

- Harness: `crates/pdf-translator-core/tests/visual_regression.rs` + checked-in goldens in `crates/pdf-translator-core/tests/fixtures/visual/` (`overlay-metrics.json`, `overlay-page-{0..3}.png`).
- Synthetic 4-page PDF is generated in memory (non-zero `CropBox`, `Rotate` 0/90/180/270, explicit sRGB fills, dark vector source marks + vertical/horizontal neighbor marks, uniform tan and checkerboard illustration backgrounds). All measured text comes from bundled Noto Serif — never host fonts.
- Fixed 144 DPI (2 px/pt) via pinned `hayro 0.9`. Tolerances: <=4 per RGBA channel, <=0.1% changed pixels per page, <=0.5% per expanded overlay region (+10 pt margin), +/-2 px ink bounds, +/-2% ink pixel count.
- Invariants: covers must remove source dark marks completely, preserve adjacent vertical/horizontal neighbor marks, preserve uniform tan backgrounds, and fall back to white over high-variance illustrations.
- Run `./scripts/visual-regression` (compare-only). For intentional, visually reviewed layout changes, run `./scripts/visual-regression --update`, inspect PNG and JSON diffs, then rerun compare-only. Never update goldens just to make a failure disappear.
