# PDF Translator

> This repository is archived. For translating scanned or figure-heavy PDFs directly in your browser with no setup, use https://pdf.carlosvaz.com instead.

A local-first PDF translator with a side-by-side web viewer and batch CLI. It extracts text blocks with their positions, translates them via a local LLM or OpenAI-compatible API, and overlays the translations back onto the original pages so figures, diagrams, and layout stay intact.

![Screenshot](assets/screenshot.png)

Inspired by [pdf-translator-for-human](https://github.com/davideuler/pdf-translator-for-human), reimplemented in pure Rust.

## Features

- **Side-by-side web UI**: HTMX viewer with on-demand page translation and batch "Translate All".
- **Batch CLI**: `pdf-translate` with bounded page concurrency (`--concurrency`, default `4`, range `1..=16`).
- **OpenAI-compatible APIs**: Works with llama.cpp, Ollama, DeepSeek, OpenAI, and similar endpoints, using page-level batched JSON translation with per-block caching and single-block fallback.
- **Pure-Rust stack**: `hayro 0.9` + `flate2` for PDF parsing/rendering/writing, `image-webp`/`png`, `rustls-tls`, and HarfRust shaping — no C PDF, OpenSSL, or `libwebp` dependencies.
- **Multilingual output**: Bundled Noto fonts for Latin, Greek, Cyrillic, Arabic, Persian, Urdu, Hebrew, and common symbols, with mixed RTL/LTR layout and document-level TrueType subset merging.

## Usage

### Nix

Requires [Nix](https://nixos.org/) with flakes enabled:

```bash
# Start a local LLM server (Qwen3-4B by default; pass `small` for 1.7B or `quality` for 8B)
nix run github:carjorvaz/pdf-translator-rs#serve-model

# Start the web UI on http://localhost:3000
nix run github:carjorvaz/pdf-translator-rs#web
```

Batch CLI (`pdf-translate`):

```bash
nix run github:carjorvaz/pdf-translator-rs#cli -- input.pdf --source fr --target en --output translated.pdf
nix run github:carjorvaz/pdf-translator-rs#cli -- input.pdf --pages 1-10 --concurrency 4 --source de --target en
```

### From source

Requires a Rust toolchain (no OpenSSL, `pkg-config`, or C PDF libraries needed):

```bash
cargo run --bin pdf-translator-web
cargo run --bin pdf-translate -- input.pdf --source fr --target en --output translated.pdf
```

Example with Ollama:

```bash
ollama pull gemma2:2b
cargo build --release --bin pdf-translate
./target/release/pdf-translate ./input.pdf \
  --source en --target ar --output ./translated-ar.pdf \
  --api-base http://localhost:11434/v1 --api-key ollama --model gemma2:2b
```

Pass `--no-cache` to bypass both the per-block and rendered-page caches after changing models or endpoints.

### Configuration & Cloud APIs

Settings resolve in order: CLI flags > process environment > `.env` (read-only) > config file (`--config`, `$XDG_CONFIG_HOME/pdf-translator/config.toml`, or `./config.toml`; see [config.example.toml](config.example.toml)).

```bash
printf 'API key: ' && IFS= read -r -s OPENAI_API_KEY && printf '\n'
export OPENAI_API_KEY
export OPENAI_API_BASE='https://api.deepseek.com/v1'
export OPENAI_MODEL='deepseek-chat'

nix run github:carjorvaz/pdf-translator-rs#web
```

Local llama.cpp defaults to `http://localhost:8080/v1` and `default_model` with no key. Set `OTEL_EXPORTER_OTLP_ENDPOINT` (or `OTEL_EXPORTER_OTLP_TRACES_ENDPOINT`) to enable optional OTLP/HTTP JSON tracing export.

### NixOS Module

```nix
# flake.nix
{ inputs.pdf-translator.url = "github:carjorvaz/pdf-translator-rs"; }

# configuration.nix
{ inputs, ... }: {
  imports = [ inputs.pdf-translator.nixosModules.pdf-translator ];
  services.pdf-translator = {
    enable = true;
    host = "127.0.0.1";
    port = 3000;
    apiBase = "http://localhost:8080/v1";
    # apiKeyFile = /run/secrets/openai-api-key;
  };
}
```

Keep the service bound to loopback and front it with a TLS reverse proxy that enforces authentication and same-origin checks on unsafe methods:

```nix
services.caddy = {
  enable = true;
  virtualHosts."translate.example.com".extraConfig = ''
    @invalidOrigin {
      method POST PUT PATCH DELETE
      not header Origin https://translate.example.com
    }
    respond @invalidOrigin 403
    basic_auth { translator REPLACE_WITH_CADDY_BCRYPT_HASH }
    reverse_proxy 127.0.0.1:3000
  '';
};
```

## Development & Verification

```bash
./scripts/verify             # static checks, fmt, clippy, doc, tests, flake checks
./scripts/visual-regression  # 144 DPI golden overlay comparison
./scripts/fable-regression /tmp/fable-overlay.pdf  # opt-in 1855 scan check
```

## Optional Font Packs & Limitations

- **Optional scripts (`zh-CN`, `hi`, `th`)**: Unbundled to keep binary size small; configure local static TrueType files via `config.example.toml` (see `crates/pdf-translator-core/tests/fixtures/fonts/` for pinned Noto fixtures and provenance). Vertical CJK, variable/color/CFF fonts, and emoji rendering are unsupported.
- **Scanned PDFs**: Text extraction expects embedded text; scanned documents need OCR preprocessing (e.g., [Tesseract](https://github.com/tesseract-ocr/tesseract)).
- **Text semantics**: Overlays emit `/PDFTranslator` `ActualText` spans alongside `ToUnicode` mappings; external extractors may still vary on mixed-bidi shaped spans.

## Bundled Fonts & License

Bundles [Noto Serif](https://fonts.google.com/noto/specimen/Noto+Serif), [Noto Naskh Arabic](https://fonts.google.com/noto/specimen/Noto+Naskh+Arabic), [Noto Sans Hebrew](https://fonts.google.com/noto/specimen/Noto+Sans+Hebrew), and [Noto Sans Symbols 2](https://fonts.google.com/noto/specimen/Noto+Sans+Symbols+2) under [SIL OFL 1.1](crates/pdf-translator-core/assets/OFL.txt) (see `crates/pdf-translator-core/assets/*-SOURCE.txt` for provenance).

Licensed under [AGPL-3.0](LICENSE).
