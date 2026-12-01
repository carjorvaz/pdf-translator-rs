{
  description = "PDF Translator - Pure-Rust PDF translation CLI and web service";

  inputs = {
    nixpkgs.url = "github:NixOS/nixpkgs/nixos-unstable";
    rust-overlay = {
      url = "github:oxalica/rust-overlay";
      inputs.nixpkgs.follows = "nixpkgs";
    };
    crane.url = "github:ipetkov/crane";
    flake-utils.url = "github:numtide/flake-utils";
  };

  outputs = { self, nixpkgs, rust-overlay, crane, flake-utils, ... }:
    let
      mkPackages = system:
        let
          overlays = [ (import rust-overlay) ];
          pkgs = import nixpkgs {
            inherit system overlays;
          };

          buildToolchain = pkgs.rust-bin.stable.latest.default;
          rustToolchain = buildToolchain.override {
            extensions = [ "rust-src" "rust-analyzer" ];
          };

          craneLib = (crane.mkLib pkgs).overrideToolchain buildToolchain;

          srcRoot = toString ./.;
          workspaceSrcFilter = path: type:
            let
              rel = pkgs.lib.removePrefix "${srcRoot}/" (toString path);
              inCrates = rel == "crates" || pkgs.lib.hasPrefix "crates/" rel;
              inCargo = rel == ".cargo" || pkgs.lib.hasPrefix ".cargo/" rel;
              isWorkspaceMeta = builtins.elem rel [
                "Cargo.toml"
                "Cargo.lock"
                "rustfmt.toml"
              ];
              isCrateAsset =
                pkgs.lib.hasInfix "/templates/" rel
                || pkgs.lib.hasInfix "/static/" rel
                || pkgs.lib.hasInfix "/assets/" rel
                || pkgs.lib.hasInfix "/tests/fixtures/" rel
                || pkgs.lib.hasInfix "/examples/" rel
                || pkgs.lib.hasInfix "/benches/" rel
                || pkgs.lib.hasSuffix "/askama.toml" rel;
              isCargoSource = (inCrates || inCargo) && craneLib.filterCargoSources path type;
            in
            isWorkspaceMeta || isCargoSource || (inCrates && isCrateAsset);

          fmtSrc = pkgs.lib.cleanSourceWith {
            src = ./.;
            filter = path: type:
              let
                rel = pkgs.lib.removePrefix "${srcRoot}/" (toString path);
              in
              builtins.elem rel [ "Cargo.toml" "Cargo.lock" "rustfmt.toml" ]
              || ((rel == "crates" || pkgs.lib.hasPrefix "crates/" rel)
                && craneLib.filterCargoSources path type);
          };

          staticCheckSrc = pkgs.lib.cleanSourceWith {
            src = ./.;
            filter = path: type:
              let
                rel = pkgs.lib.removePrefix "${srcRoot}/" (toString path);
              in
              builtins.elem rel [ "Cargo.toml" "Cargo.lock" "docs" ".skills" ]
              || pkgs.lib.hasPrefix "docs/" rel
              || pkgs.lib.hasPrefix ".skills/" rel
              || ((rel == "crates" || pkgs.lib.hasPrefix "crates/" rel)
                && craneLib.filterCargoSources path type);
          };

          commonArgs = {
            pname = "pdf-translator";
            src = pkgs.lib.cleanSourceWith {
              src = ./.;
              filter = workspaceSrcFilter;
            };

            nativeBuildInputs = with pkgs; [
              makeWrapper
            ];
          };

          cargoArtifacts = craneLib.buildDepsOnly commonArgs;
        in
        {
          inherit pkgs craneLib commonArgs fmtSrc staticCheckSrc cargoArtifacts rustToolchain;

          pdf-translator-core = craneLib.buildPackage (commonArgs // {
            inherit cargoArtifacts;
            pname = "pdf-translator-core";
            cargoExtraArgs = "-p pdf-translator-core";
            doCheck = false;
          });

          pdf-translator-cli = craneLib.buildPackage (commonArgs // {
            inherit cargoArtifacts;
            pname = "pdf-translator-cli";
            cargoExtraArgs = "-p pdf-translator-cli";
            doCheck = false;
          });

          pdf-translator-web = craneLib.buildPackage (commonArgs // {
            inherit cargoArtifacts;
            pname = "pdf-translator-web";
            cargoExtraArgs = "-p pdf-translator-web";
            doCheck = false;

            postInstall = ''
              mkdir -p "$out/share/pdf-translator-web/static"
              cp -r --no-preserve=mode ${./crates/pdf-translator-web/static}/. \
                "$out/share/pdf-translator-web/static/"
              wrapProgram "$out/bin/pdf-translator-web" \
                --set-default STATIC_DIR "$out/share/pdf-translator-web/static"
            '';
          });
        };
    in
    flake-utils.lib.eachDefaultSystem (system:
      let
        inherit (mkPackages system) pkgs craneLib commonArgs fmtSrc staticCheckSrc cargoArtifacts
          rustToolchain pdf-translator-core pdf-translator-cli pdf-translator-web;

        serve-model = pkgs.writeShellScriptBin "serve-model" ''
          SIZE="''${1:-default}"
          PORT="''${2:-8080}"

          case "$SIZE" in
            small)
              HF_REPO="unsloth/Qwen3-1.7B-GGUF"
              echo "Using Qwen3-1.7B (~1.1GB) - smaller model, lower quality"
              ;;
            quality)
              HF_REPO="unsloth/Qwen3-8B-GGUF"
              echo "Using Qwen3-8B (~5.1GB) - larger model, better quality"
              ;;
            *)
              HF_REPO="unsloth/Qwen3-4B-Instruct-2507-GGUF"
              echo "Using Qwen3-4B (~2.5GB) - recommended balance"
              ;;
          esac

          echo "Starting llama.cpp server on port $PORT"
          echo "Model will be downloaded automatically on first run."
          exec ${pkgs.llama-cpp}/bin/llama-server \
            -hf "$HF_REPO" \
            --port "$PORT" \
            --ctx-size 4096 \
            --n-gpu-layers 0
        '';

        test-llm = pkgs.writeShellScriptBin "test-llm" ''
          set -euo pipefail

          API_BASE="''${OPENAI_API_BASE:-http://127.0.0.1:8080/v1}"
          API_BASE="''${API_BASE%/}"
          MODEL="''${OPENAI_MODEL:-default_model}"
          AUTH_HEADERS=()
          if [[ -n "''${OPENAI_API_KEY:-}" ]]; then
            AUTH_HEADERS=(-H "Authorization: Bearer $OPENAI_API_KEY")
          fi

          payload="$(${pkgs.jq}/bin/jq -nc --arg model "$MODEL" \
            '{model: $model, messages: [{role: "user", content: "Translate to Chinese: Hello world"}]}')"
          response="$(${pkgs.curl}/bin/curl --fail-with-body --silent --show-error \
            --max-time 120 "''${AUTH_HEADERS[@]}" \
            -H "Content-Type: application/json" \
            --data "$payload" \
            "$API_BASE/chat/completions")"
          content="$(printf '%s' "$response" \
            | ${pkgs.jq}/bin/jq -er '.choices[0].message.content | select(type == "string" and length > 0)')"
          printf '%s\n' "$content"
        '';

      in
      {
        packages = {
          inherit pdf-translator-core pdf-translator-cli pdf-translator-web;
          inherit serve-model test-llm;
          cli = pdf-translator-cli;
          web = pdf-translator-web;
          default = pdf-translator-cli;
        };

        apps = {
          cli = flake-utils.lib.mkApp {
            drv = pdf-translator-cli;
            exePath = "/bin/pdf-translate";
          };
          web = flake-utils.lib.mkApp {
            drv = pdf-translator-web;
            exePath = "/bin/pdf-translator-web";
          };
          serve-model = flake-utils.lib.mkApp { drv = serve-model; };
          test-llm = flake-utils.lib.mkApp { drv = test-llm; };
          default = flake-utils.lib.mkApp {
            drv = pdf-translator-cli;
            exePath = "/bin/pdf-translate";
          };
        };

        devShells.default = craneLib.devShell {
          packages = with pkgs; [
            rustToolchain
            cargo-watch
            cargo-edit
            llama-cpp
            poppler-utils
            jq
            curl
          ];

          shellHook = ''
            if [ -t 1 ]; then
              case "$-" in
                *i*)
                  echo ""
                  echo "╔══════════════════════════════════════════════════════════════╗"
                  echo "║           PDF Translator Development Environment             ║"
                  echo "╚══════════════════════════════════════════════════════════════╝"
                  echo ""
                  echo "Quick start:"
                  echo "  nix run .#serve-model             # Qwen3-4B (~2.5GB, recommended)"
                  echo "  nix run .#serve-model -- small    # Qwen3-1.7B (~1.1GB, low RAM)"
                  echo "  nix run .#serve-model -- quality  # Qwen3-8B (~5.1GB, better quality)"
                  echo "  nix run .#web                     # Start web UI on :3000"
                  echo ""
                  echo "Models are downloaded automatically on first run."
                  echo ""
                  echo "Development:"
                  echo "  cargo build                  # Build all crates"
                  echo "  cargo clippy                 # Run lints (strict, see Cargo.toml)"
                  echo "  cargo test                   # Run tests"
                  echo "  nix flake check              # Run all verification checks"
                  echo ""
                  echo "Test the LLM server:"
                  echo "  nix run .#test-llm"
                  echo ""
                  ;;
              esac
            fi
          '';
        };

        checks = {
          inherit pdf-translator-core pdf-translator-cli pdf-translator-web;

          static-checks = pkgs.runCommand "pdf-translator-static-checks" {
            nativeBuildInputs = [ pkgs.gnugrep pkgs.gawk ];
          } ''
            set -euo pipefail
            src="${staticCheckSrc}"
            failed=0

            check_absent() {
              local label="$1"
              local pattern="$2"
              shift 2
              local matches
              local rc=0
              if [[ "$1" == --include=* ]]; then
                local inc="$1"
                shift
                matches="$(grep -rnE "$inc" -e "$pattern" -- "$@")" || rc=$?
              else
                matches="$(grep -rnE -e "$pattern" -- "$@")" || rc=$?
              fi
              if [[ "$rc" -eq 0 ]]; then
                printf 'error: %s:\n%s\n' "$label" "$matches" >&2
                failed=1
              elif [[ "$rc" -ne 1 ]]; then
                printf 'error: grep failed while checking %s (exit %d)\n' "$label" "$rc" >&2
                failed=1
              fi
            }

            check_absent "forbidden test attribute under crates/*/src/" \
              '#\[[[:space:]]*([[:alnum:]_:]*::)?test([[:space:]]*\]|[[:space:]]*\()|#\[[[:space:]]*cfg(_attr)?[[:space:]]*\(([^)]*[^[:alnum:]_])?test[^[:alnum:]_]' \
              --include='*.rs' "$src"/crates/*/src
            check_absent "forbidden banner comment under crates/" \
              '//[[:space:]]*(===|---)' \
              --include='*.rs' "$src"/crates
            check_absent "forbidden Mutex/RwLock/PoisonError under crates/*/src/" \
              '(^|[^[:alnum:]_])(Mutex|RwLock|PoisonError)([^[:alnum:]_]|$)' \
              --include='*.rs' "$src"/crates/*/src
            check_absent "forbidden #[allow(unsafe_code)] under crates/" \
              'allow[[:space:]]*\([^)]*unsafe_code' \
              --include='*.rs' "$src"/crates
            check_absent "forbidden stale MuPDF reference under crates/*/src/" \
              'MuPDF|mupdf' \
              --include='*.rs' "$src"/crates/*/src
            check_absent "forbidden C/FFI or pruned crate in Cargo.lock" \
              '^name = "(mupdf|mujs|bindgen|pdfium|libwebp-sys|openssl-sys|security-framework-sys|schannel|lopdf|dotenvy|indicatif|mime_guess)"$' \
              "$src"/Cargo.lock
            check_absent "forbidden git dependency in Cargo.lock" \
              '^source = "git\+' \
              "$src"/Cargo.lock

            if ! awk '
              BEGIN {
                expected_source = "registry+https://github.com/rust-lang/crates.io-index"
                in_pkg = 0
                pkg_count = 0
                err = 0
              }
              function validate_pkg() {
                if (name_count != 1 || name == "") {
                  printf "error: Cargo.lock [[package]] entry #%d is missing a unique name\n", pkg_count
                  err = 1
                  return
                }
                if (name == "pdf-translator-core" || name == "pdf-translator-cli" || name == "pdf-translator-web") {
                  ws_seen[name]++
                  if (source_count > 0 || checksum_count > 0) {
                    printf "error: workspace member %s (%s) unexpectedly defines source/checksum in Cargo.lock\n", name, version
                    err = 1
                  }
                  return
                }
                if (source_count != 1 || source != expected_source) {
                  printf "error: Cargo.lock package %s (%s) has invalid source %s (expected %s)\n", name, version, (source == "" ? "<missing>" : source), expected_source
                  err = 1
                }
                if (checksum_count != 1 || length(checksum) != 64 || checksum !~ /^[0-9a-f]+$/) {
                  printf "error: Cargo.lock package %s (%s) has invalid checksum %s\n", name, version, (checksum == "" ? "<missing>" : checksum)
                  err = 1
                }
              }
              {
                sub(/\r$/, "")
              }
              $0 == "[[package]]" {
                if (in_pkg) validate_pkg()
                in_pkg = 1
                pkg_count++
                name = ""
                version = ""
                source = ""
                checksum = ""
                name_count = 0
                source_count = 0
                checksum_count = 0
                next
              }
              /^\[/ {
                if (in_pkg) validate_pkg()
                in_pkg = 0
                next
              }
              in_pkg && /^name[ \t]*=/ {
                name_count++
                if ($0 ~ /^name = "[^"]+"$/) {
                  name = $0
                  sub(/^name = "/, "", name)
                  sub(/"$/, "", name)
                } else {
                  name = ""
                }
                next
              }
              in_pkg && /^version[ \t]*=/ {
                if ($0 ~ /^version = "[^"]+"$/) {
                  version = $0
                  sub(/^version = "/, "", version)
                  sub(/"$/, "", version)
                }
                next
              }
              in_pkg && /^source[ \t]*=/ {
                source_count++
                if ($0 ~ /^source = "[^"]+"$/) {
                  source = $0
                  sub(/^source = "/, "", source)
                  sub(/"$/, "", source)
                } else {
                  source = "<malformed>"
                }
                next
              }
              in_pkg && /^checksum[ \t]*=/ {
                checksum_count++
                if ($0 ~ /^checksum = "[^"]+"$/) {
                  checksum = $0
                  sub(/^checksum = "/, "", checksum)
                  sub(/"$/, "", checksum)
                } else {
                  checksum = "<malformed>"
                }
                next
              }
              END {
                if (in_pkg) validate_pkg()
                if (pkg_count == 0) {
                  print "error: Cargo.lock contains no [[package]] entries"
                  err = 1
                }
                if (ws_seen["pdf-translator-core"] != 1 || ws_seen["pdf-translator-cli"] != 1 || ws_seen["pdf-translator-web"] != 1) {
                  print "error: Cargo.lock must contain each workspace member (pdf-translator-core, pdf-translator-cli, pdf-translator-web) exactly once"
                  err = 1
                }
                exit err
              }
            ' "$src"/Cargo.lock >&2; then
              failed=1
            fi

            if [[ -e "$src/docs" || -L "$src/docs" ]]; then
              printf 'error: forbidden path exists: docs/\n' >&2
              failed=1
            fi
            if [[ -e "$src/.skills" || -L "$src/.skills" ]]; then
              printf 'error: forbidden path exists: .skills/\n' >&2
              failed=1
            fi

            if [[ "$failed" -ne 0 ]]; then
              exit 1
            fi
            touch "$out"
          '';

          clippy = craneLib.cargoClippy (commonArgs // {
            inherit cargoArtifacts;
            cargoClippyExtraArgs = "--all-targets --all-features -- --deny warnings";
          });

          fmt = craneLib.cargoFmt {
            pname = "pdf-translator-fmt";
            src = fmtSrc;
          };

          doc = craneLib.cargoDoc (commonArgs // {
            inherit cargoArtifacts;
            RUSTDOCFLAGS = "-D warnings";
          });

          test = craneLib.cargoTest (commonArgs // {
            inherit cargoArtifacts;
            nativeBuildInputs = (commonArgs.nativeBuildInputs or [ ]) ++ [ pkgs.poppler-utils ];
          });
        } // pkgs.lib.optionalAttrs pkgs.stdenv.isLinux {
          nixos-service = pkgs.testers.nixosTest {
            name = "pdf-translator-service";

            nodes.machine = { pkgs, ... }: {
              imports = [ self.nixosModules.pdf-translator ];
              services.pdf-translator = {
                enable = true;
                package = pdf-translator-web;
                host = "127.0.0.1";
                port = 3000;
                apiBase = "http://127.0.0.1:65535/v1";
              };
              environment.systemPackages = [ pkgs.curl ];
            };

            testScript = ''
              machine.start()
              machine.wait_for_unit("pdf-translator.service")
              machine.wait_for_open_port(3000)
              machine.succeed("systemctl is-active --quiet pdf-translator.service")
              machine.succeed("curl --fail --silent http://127.0.0.1:3000/ | grep -q 'PDF Translator'")
            '';
          };
        };
      }
    ) // {
      nixosModules.pdf-translator = { config, lib, pkgs, ... }:
        let
          cfg = config.services.pdf-translator;
        in
        {
          options.services.pdf-translator = {
            enable = lib.mkEnableOption "PDF Translator web service";

            package = lib.mkOption {
              type = lib.types.package;
              default = self.packages.${pkgs.stdenv.hostPlatform.system}.pdf-translator-web;
              defaultText = lib.literalExpression "self.packages.\${pkgs.system}.pdf-translator-web";
              description = "The pdf-translator-web package to use.";
            };

            host = lib.mkOption {
              type = lib.types.str;
              default = "127.0.0.1";
              description = "Host address to bind the web server to.";
            };

            port = lib.mkOption {
              type = lib.types.port;
              default = 3000;
              description = "Port to bind the web server to.";
            };

            apiBase = lib.mkOption {
              type = lib.types.str;
              default = "http://localhost:8080/v1";
              description = "Base URL for the OpenAI-compatible API (e.g., llama.cpp server).";
            };

            apiKeyFile = lib.mkOption {
              type = lib.types.nullOr (lib.types.strMatching "^/.*");
              default = null;
              example = "/run/keys/pdf-translator-api-key";
              description = ''
                Runtime path to a file containing the API key for the LLM service.
                The path is kept as a string so Nix never copies the secret into the store.
              '';
            };

            model = lib.mkOption {
              type = lib.types.str;
              default = "default_model";
              description = "Model name to use for the OpenAI-compatible API.";
            };

            staticDir = lib.mkOption {
              type = lib.types.path;
              default = "${cfg.package}/share/pdf-translator-web/static";
              defaultText = lib.literalExpression ''"''${cfg.package}/share/pdf-translator-web/static"'';
              description = ''
                Path to the static files directory.
                Defaults to the package's bundled static files.
              '';
            };

            clearCacheOnStart = lib.mkOption {
              type = lib.types.bool;
              default = false;
              description = "Whether to clear the translation cache when the service starts.";
            };

            extraArgs = lib.mkOption {
              type = lib.types.listOf lib.types.str;
              default = [ ];
              description = "Extra command-line arguments to pass to pdf-translator-web.";
            };
          };

          config = lib.mkIf cfg.enable {
            assertions = [
              {
                assertion =
                  cfg.apiKeyFile == null
                  || (
                    cfg.apiKeyFile != "/nix/store"
                    && !lib.hasPrefix "/nix/store/" cfg.apiKeyFile
                  );
                message = "services.pdf-translator.apiKeyFile must refer to a runtime path outside /nix/store";
              }
              {
                assertion = builtins.elem cfg.host [ "127.0.0.1" "::1" ];
                message = "services.pdf-translator.host must be a loopback IP address";
              }
            ];

            systemd.services.pdf-translator =
              let
                baseArgs = [
                  "--host" cfg.host
                  "--port" (toString cfg.port)
                  "--api-base" cfg.apiBase
                  "--model" cfg.model
                  "--static-dir" (toString cfg.staticDir)
                ]
                ++ lib.optionals cfg.clearCacheOnStart [ "--clear-cache" ]
                ++ cfg.extraArgs;

                startScript = pkgs.writeShellScript "pdf-translator-start" ''
                  ${lib.optionalString (cfg.apiKeyFile != null) ''
                    export OPENAI_API_KEY="$(cat "$CREDENTIALS_DIRECTORY/api-key")"
                  ''}
                  exec ${cfg.package}/bin/pdf-translator-web ${lib.escapeShellArgs baseArgs}
                '';
              in
              {
                description = "PDF Translator Web Service";
                wantedBy = [ "multi-user.target" ];
                after = [ "network.target" ];

                # Map Rust's XDG cache path to systemd's CacheDirectory (/var/cache/pdf-translator).
                environment.XDG_CACHE_HOME = "/var/cache";

                serviceConfig = {
                  Type = "simple";
                  DynamicUser = true;
                  StateDirectory = "pdf-translator";
                  CacheDirectory = "pdf-translator";
                  ExecStart = startScript;
                  Restart = "on-failure";
                  RestartSec = "5s";

                  NoNewPrivileges = true;
                  ProtectSystem = "strict";
                  ProtectHome = true;
                  PrivateTmp = true;
                  PrivateDevices = true;
                  ProtectKernelTunables = true;
                  ProtectKernelModules = true;
                  ProtectControlGroups = true;
                  RestrictAddressFamilies = [ "AF_INET" "AF_INET6" "AF_UNIX" ];
                  RestrictNamespaces = true;
                  RestrictRealtime = true;
                  RestrictSUIDSGID = true;
                  MemoryDenyWriteExecute = true;
                  LockPersonality = true;
                }
                // lib.optionalAttrs (cfg.apiKeyFile != null) {
                  LoadCredential = "api-key:${cfg.apiKeyFile}";
                };
              };
          };
        };

      nixosModules.default = self.nixosModules.pdf-translator;
    };
}
