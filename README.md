# PDF Translator

> This project is in maintenance-only mode as a Rust + Nix CLI and self-hosted server for born-digital PDFs. If you want to translate scanned or figure-heavy books directly in your browser with no setup, use https://pdf.carlosvaz.com instead.

A fast, local-first PDF translator with side-by-side viewing. Translate PDF documents page-by-page using local LLMs or cloud APIs while preserving the original layout with figures and images.

> **Note**: This project was built almost entirely through AI-assisted development using [Claude Code](https://github.com/anthropics/claude-code). The human's role was primarily direction, feedback, and review rather than writing code directly.

![Screenshot](assets/screenshot.png)

## Motivation

Most PDF translation tools just extract text and translate it, losing all the figures, diagrams, and layout. This tool renders each page as an image, extracts text blocks with their positions, translates them, and overlays the translations back onto the original. You get side-by-side viewing with everything intact.

- **Local-first**: Works with local LLMs (llama.cpp) - no data leaves your machine
- **Page-by-page**: Only translate what you're reading
- **Preserves layout**: Figures, images, and formatting stay visible

Inspired by [pdf-translator-for-human](https://github.com/davideuler/pdf-translator-for-human), reimplemented in Rust.

## Features

- **Web Interface**: Side-by-side view of original and translated pages, translate on demand
- **CLI Tool**: Batch translate entire documents with bounded page concurrency (`--concurrency`, default `4`, clamped to `1..=16`)
- **OpenAI-compatible APIs**: Works with llama.cpp, DeepSeek, OpenAI, etc., with page-level batched JSON translation (deduplicating repeated uncached blocks per page into bounded chunks of up to 16 blocks / 8,000 chars while reusing the Layer-1 per-block cache, with automatic single-block fallback if a model returns malformed or truncated batch output)
- **Pure-Rust stack**: Uses `hayro 0.9` (`hayro`, `hayro-interpret`, `hayro-syntax`), a pure-Rust `hayro-syntax` + `flate2` PDF extractor/writer (zero `lopdf`, zero git dependencies), `rustls-tls`, and `image-webp` with single-parse `Arc<Pdf>` rendering, structured text extraction, and lock-free Tokio actors — no C PDF library, OpenSSL, or `libwebp` system dependencies
- **Output languages**: Latin-script targets, Greek, Russian, Ukrainian, Bulgarian, Arabic, Persian, Urdu, and Hebrew, with mixed RTL/LTR layout, TrueType font subsetting, and document-level subset merging when combining pages for compact PDFs

## Usage

### With Nix

Requires [Nix](https://nixos.org/) with flakes enabled.

```bash
# Start a local LLM server (models download automatically from Hugging Face).
nix run github:carjorvaz/pdf-translator-rs#serve-model

# In another terminal, start the web interface.
nix run github:carjorvaz/pdf-translator-rs#web
```

The model server defaults to Qwen3-4B. Pass `small` for Qwen3-1.7B or `quality`
for Qwen3-8B:

```bash
nix run github:carjorvaz/pdf-translator-rs#serve-model -- small
```

Then open http://localhost:3000.

For batch translation, run the `cli` app (which executes `pdf-translate`):

```bash
nix run github:carjorvaz/pdf-translator-rs#cli -- input.pdf --source fr --target en --output translated.pdf

# Translate specific pages only, with bounded page concurrency (default 4, range 1..=16).
nix run github:carjorvaz/pdf-translator-rs#cli -- input.pdf --pages 1-10 --concurrency 4 --source de --target en
```

### From source

With Rust installed (no OpenSSL, `pkg-config`, `libwebp`, or C PDF library is required), use the binaries' actual names:

```bash
cargo run --bin pdf-translator-web
cargo run --bin pdf-translate -- input.pdf --source fr --target en --output translated.pdf
```

For Ollama, first install a model (`ollama pull gemma2:2b`) and start Ollama,
then pass the OpenAI-compatible `/v1` endpoint, the installed model name, and
real paths to the built binary and input PDF:

```bash
cargo build --release --bin pdf-translate
./target/release/pdf-translate ./input.pdf \
  --source en \
  --target ar \
  --output ./translated-ar.pdf \
  --api-base http://localhost:11434/v1 \
  --api-key ollama \
  --model gemma2:2b
```

Translations are cached in two layers: a Layer-1 per-block translation cache
(checked and populated per block by batched page requests, and reused across
text-color/font tweaks and partial-page retries) and a Layer-2 rendered-page
cache. Add `--no-cache` when troubleshooting a changed endpoint, model, prompt,
or translation result to bypass both layers.

Ollama only supplies the translation text; PDF script support is handled by
this project. Arabic output therefore requires a model that reliably returns
logical-order Arabic Unicode rather than presentation-form glyphs. If output
quality changes after switching an Ollama model, retry with `--no-cache`.

### Cloud APIs

Both binaries perform a bounded, read-only lookup of an ignored `.env` file when present (without mutating the process environment) and prefer existing process environment variables. For a cloud provider, enter the key at runtime so it is
not written to this repository, then export all OpenAI-compatible settings:

```bash
printf 'API key: '
IFS= read -r -s OPENAI_API_KEY
printf '\n'
export OPENAI_API_KEY
export OPENAI_API_BASE='https://api.deepseek.com/v1'
export OPENAI_MODEL='deepseek-chat'

nix run github:carjorvaz/pdf-translator-rs#web
```

For OpenAI, use `https://api.openai.com/v1` and an OpenAI model name instead.
Local llama.cpp defaults require no key: `OPENAI_API_BASE` defaults to
`http://localhost:8080/v1` and `OPENAI_MODEL` defaults to `default_model`.

### Configuration

`config.example.toml` documents the CLI configuration file. Pass an exact file
with `--config PATH`. Without `--config`, `pdf-translate` checks
`$XDG_CONFIG_HOME/pdf-translator/config.toml` (or
`$HOME/.config/pdf-translator/config.toml`) and then `./config.toml`. If an
existing config file fails to parse or validate, loading returns an error;
built-in defaults are used only when no config file is found.

The CLI loads `.env` before parsing options. Existing process environment
values take precedence over `.env`. `OPENAI_API_BASE`, `OPENAI_API_KEY`, and
`OPENAI_MODEL` override the corresponding file values, and explicit CLI flags
override both environment and file values. Other explicit flags such as
`--source`, `--target`, and `--color` override their file values. When a flag
or its corresponding environment variable is absent, the loaded configuration
value is preserved. The web binary accepts the same file with `--config PATH`;
its API flags and environment variables override only translator settings.

Set `OTEL_EXPORTER_OTLP_ENDPOINT` or `OTEL_EXPORTER_OTLP_TRACES_ENDPOINT` (and optionally `OTEL_EXPORTER_OTLP_HEADERS` and `OTEL_SERVICE_NAME`) to enable optional zero-dependency OTLP/HTTP JSON tracing export; when unset, OTLP export stays disabled with zero overhead.

### NixOS Module

For server deployment:

```nix
# flake.nix
{
  inputs.pdf-translator.url = "github:carjorvaz/pdf-translator-rs";
}

# configuration.nix
{ inputs, ... }:
{
  imports = [ inputs.pdf-translator.nixosModules.pdf-translator ];

  services.pdf-translator = {
    enable = true;
    host = "127.0.0.1";
    port = 3000;
    apiBase = "http://localhost:8080/v1";  # Your LLM server
    # apiKeyFile = /run/secrets/openai-api-key;  # Optional
  };
}
```

The service deliberately accepts only loopback bind addresses. Keep that
boundary and publish it through a TLS reverse proxy that enforces
authentication. For example, generate a password hash with
`caddy hash-password`, replace the placeholder below, and let Caddy own the
public ports:

```nix
services.caddy = {
  enable = true;
  virtualHosts."translate.example.com".extraConfig = ''
    @invalidOrigin {
      method POST PUT PATCH DELETE
      not header Origin https://translate.example.com
    }
    respond @invalidOrigin 403

    basic_auth {
      translator REPLACE_WITH_CADDY_BCRYPT_HASH
    }
    reverse_proxy 127.0.0.1:3000
  '';
};

networking.firewall.allowedTCPPorts = [ 80 443 ];
```

Do not expose port 3000 or bind the application to a public address. Keep the
proxy and application on the same host, terminate TLS at the proxy, and retain
the exact unsafe-method `Origin` check when changing authentication. The basic
authentication example is suitable for trusted personal access; use an
identity-aware proxy with the same origin policy for multi-user deployments.

### Verification

PDF parsing, rendering, image encoding (`png`/`image-webp`), TLS (`rustls-tls`), and lock-free Tokio actors are implemented in Rust with bundled Noto fonts, while Nix pins the Rust toolchain and Poppler differential test oracles (`poppler-utils`). Run `./scripts/verify` for the local Nix-backed verification suite (static hard-rule and `Cargo.lock` crates.io/checksum provenance gates, `fmt`, `clippy`, `doc`, `test` including deterministic simulation and formal-invariant proofs in `dst_formal_invariants.rs`, and flake checks; `--quick` for fast edit loops, `--bench` or `--bench-json` to include the pipeline benchmark), `nix flake check` for a full Nix sandbox build and check, or `./scripts/visual-regression` for the focused translation-overlay harness. See [AGENTS.md](AGENTS.md) for visual invariants and verification rules before changing PDF geometry; intentional golden updates use `./scripts/visual-regression --update` and require review of the PNG and JSON diffs. For the recovered La Fontaine fable regression, use the opt-in script (not run by `nix flake check`):

```bash
./scripts/fable-regression /tmp/fable-overlay.pdf
```

It caches and verifies the 1855 Internet Archive scan by byte size and SHA-256
before exercising page index 40 (display page 41) through the focused debug
example. The example extracts and matches all ten visible French stanza lines,
then overlays deterministic English counterparts through the production path:
grouped 10-line verse anchoring, `100 Tz` text-state isolation, bounded
ink-aware parchment covers with all-covers-first collision adjustment, and
TrueType font subsetting. The PDF is not committed; pass a second argument to
choose a cache path. Source:
[Internet Archive](https://archive.org/details/fablesdelfontain00lfonrich).


### Optional local font packs

Large script fonts are opt-in and are never downloaded by the application.
`config.example.toml` contains recipes for `noto_cjk_sc` (horizontal `zh-CN`
only), `noto_sans_devanagari` (`hi`), and `noto_sans_thai` (`th`). The CLI and
web UI advertise one of those targets only after its configured file passes
bounded loading, static TrueType/table checks, OS/2 embedding-permission checks,
required cmap coverage, and a script/language HarfRust shaping probe.
Collections, CFF/PostScript outlines, variable fonts, color fonts, and vertical
CJK are rejected. File paths are not written into PDFs or validation errors.
Font bytes are snapshotted once at process startup; replacing an installed file
requires restarting the CLI/web process and is never detected through a global
path cache.

The official Noto CJK static releases are CFF OTF/TTC, and the official glyf TTF
is variable. Create the verified static Simplified Chinese instance with
[fonttools 4.63.0](https://github.com/fonttools/fonttools/releases/tag/4.63.0):

```bash
curl -L -o NotoSansSC-VF.ttf \
  https://raw.githubusercontent.com/notofonts/noto-cjk/165c01b46ea533872e002e0785ff17e44f6d97d8/Sans/Variable/TTF/Subset/NotoSansSC-VF.ttf
# source SHA-256: d68bafcb48a2707749396aa12bbbd833cb70401f3a9a689fd2902c7e0d295964
fonttools varLib.instancer NotoSansSC-VF.ttf wght=400 \
  --output NotoSansSC-Regular.ttf
# output: 10,596,288 bytes
# output SHA-256: 812bcef5d659210d8cd6ebf74169cf72b3c4d08ced24b048d8d71e3eff965b6b
```

The pinned revision is
[`165c01b46ea533872e002e0785ff17e44f6d97d8`](https://github.com/notofonts/noto-cjk/commit/165c01b46ea533872e002e0785ff17e44f6d97d8).
The resulting file remains below the 32 MiB per-file limit. It is checked in
only under `crates/pdf-translator-core/tests/fixtures/fonts/` (about 10.6 MB),
is opened from disk by tests, and is never `include_bytes!`-compiled into
production binaries. The pinned
[Noto CJK OFL](https://github.com/notofonts/noto-cjk/blob/165c01b46ea533872e002e0785ff17e44f6d97d8/LICENSE)
declares no Reserved Font Names. Fonttools instancing retains the upstream
`Noto Sans SC` family name and does not further subset the official upstream SC
subset. The default test suite runs loader, Chinese shaping, raster, and exact
extraction (run via `./scripts/verify`, or prefix `cargo` with
`nix develop --command` when host `cargo` is absent):

```bash
cargo test -p pdf-translator-core --test integration \
  cjk_optional_pack_shapes_rasters_and_extracts_exactly
```

The deterministic CJK/Indic/Thai integration fixtures and pinned licenses and
provenance are in `crates/pdf-translator-core/tests/fixtures/fonts/`.

- Devanagari:
  [`4c73b217…/NotoSansDevanagari-Regular.ttf`](https://raw.githubusercontent.com/notofonts/noto-fonts/4c73b21790f0e0c0a51bb947e78f98646e6c49c2/hinted/ttf/NotoSansDevanagari/NotoSansDevanagari-Regular.ttf),
  SHA-256 `385e78e6359a9d88a0f243d53b1209d7548361ba2194e2b9ec779bcaa7e8949d`.
- Thai:
  [`50727a0a…/NotoSansThai-Regular.ttf`](https://raw.githubusercontent.com/notofonts/noto-fonts/50727a0a59f37bff13413d4000475907f0857c94/hinted/ttf/NotoSansThai/NotoSansThai-Regular.ttf),
  SHA-256 `404ddfb5ed0aaa6b6ec8a85700d682978992062d67da93903967b56cbd9a4acc`.

These exact files pass shaping, raster, and exact-extraction tests. Other local
font builds are accepted only if they satisfy the same loader contract.

## Limitations

- **Output scripts**: Latin, Greek, Cyrillic, Arabic, and Hebrew targets are exposed only with bundled-font coverage, HarfRust OpenType shaping, raster checks, and exact logical-text extraction tests. Noto Sans Symbols 2 supplies monochrome fallback glyphs for common symbols and punctuation; it is not an emoji or color-font renderer.
- **Optional scripts**: CJK, Devanagari, and Thai remain unbundled to keep the default binary small. Their predefined experimental targets appear only with a validated local pack; vertical CJK, generic language claims, and color fonts remain unsupported.
- **PDF text semantics**: Translated lines carry exact logical text in a uniquely marked `/PDFTranslator` `ActualText` span, while shaped clusters retain `ToUnicode` mappings. This project's pure-Rust `hayro-interpret` `TextExtractor` intercepts `/PDFTranslator` `ActualText` spans in-pass and returns exact logical text without duplicate visual glyph text (ignoring third-party `/Span` `ActualText` tags); external PDF extractors such as Poppler and MuPDF may still differ on mixed-bidi shaped spans.
- **Text extraction**: Works best with PDFs that have embedded text. Scanned documents need OCR preprocessing (e.g., [Tesseract](https://github.com/tesseract-ocr/tesseract)).

## Design

The web UI uses [HTMX](https://htmx.org/) following hypermedia/HATEOAS principles - the server returns HTML fragments directly, no JSON APIs or client-side state management.

## Bundled Assets

PDF rendering uses four local, build-time assets: [Noto Serif](https://fonts.google.com/noto/specimen/Noto+Serif) (Latin, Greek, Cyrillic), [Noto Naskh Arabic](https://fonts.google.com/noto/specimen/Noto+Naskh+Arabic) (Arabic, Persian, Urdu), [Noto Sans Hebrew](https://fonts.google.com/noto/specimen/Noto+Sans+Hebrew), and [Noto Sans Symbols 2](https://fonts.google.com/noto/specimen/Noto+Sans+Symbols+2). The latter two add about 668 KB to the binary; a PDF embeds and compresses only faces actually used on that page, subsets TrueType font programs to used glyphs when `OS/2 fsType` permissions allow (falling back to full embedding otherwise), merges per-page TrueType subsets into a single shared font per family when pages are combined, and deduplicates identical font streams. All four are licensed under the [SIL Open Font License 1.1](crates/pdf-translator-core/assets/OFL.txt); Noto Naskh Arabic also carries its upstream [OFL copy](crates/pdf-translator-core/assets/NotoNaskhArabic-OFL.txt). Exact upstream paths, retrieval date, and SHA-256 hashes are recorded in the [Arabic](crates/pdf-translator-core/assets/NotoNaskhArabic-SOURCE.txt), [Hebrew](crates/pdf-translator-core/assets/NotoSansHebrew-SOURCE.txt), and [Symbols 2](crates/pdf-translator-core/assets/NotoSansSymbols2-SOURCE.txt) provenance files.

## License

AGPL-3.0 - See [LICENSE](LICENSE) for details.
