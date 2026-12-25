{
  description = "miniflow Rust CLI";

  inputs = {
    nixpkgs.url = "github:NixOS/nixpkgs/nixos-unstable";
    fenix.url = "github:nix-community/fenix";
    fenix.inputs.nixpkgs.follows = "nixpkgs";
    crane.url = "github:ipetkov/crane";
    utils.url = "github:numtide/flake-utils";
  };

  outputs = {
    self,
    nixpkgs,
    fenix,
    crane,
    utils,
  }:
    utils.lib.eachSystem [
      "x86_64-linux"
      "aarch64-linux"
      "aarch64-darwin"
    ] (
      system:
      let
        pkgs = import nixpkgs {
          inherit system;
          overlays = [ fenix.overlays.default ];
        };
        rustManifestHash = "sha256-zm3dyIY2T414ZRR3EhLOvptzG6gta4WZUcawzMUWtqI=";
        toolchain = pkgs.fenix.fromToolchainFile {
          file = ./rust-toolchain.toml;
          sha256 = rustManifestHash;
        };
        webToolchain = pkgs.fenix.combine [
          toolchain
          (pkgs.fenix.targets.wasm32-unknown-unknown.toolchainOf {
            channel = (builtins.fromTOML (builtins.readFile ./rust-toolchain.toml)).toolchain.channel;
            sha256 = rustManifestHash;
          }).rust-std
        ];
        craneLib = (crane.mkLib pkgs).overrideToolchain toolchain;
        cargoArgs = {
          pname = (builtins.fromTOML (builtins.readFile ./crates/mf-cli/Cargo.toml)).package.name;
          version = (builtins.fromTOML (builtins.readFile ./Cargo.toml)).workspace.package.version;
          src = pkgs.lib.fileset.toSource {
            root = ./.;
            fileset = pkgs.lib.fileset.unions [
              (craneLib.fileset.commonCargoSources ./.)
              ./.config/nextest.toml
              # Loop regression tests execute the documented workflow definition.
              ./docs/workflows.md
              ./examples
              ./tools/test-affected
              ./crates/mf-chat/migrations
              ./crates/mf-cli/migrations
              ./crates/mf-chat/workflows
              ./crates/mf-chat/tests/fixtures
              ./crates/mf-telemetry/tests/fixtures
              ./crates/mf-compiler/tests/fixtures/embedding-host
              ./crates/mf-compiler/tests/fixtures/embedding-resources
              ./crates/mf-compiler/tests/fixtures/exclusive-inputs-legacy.json
              ./scripts/check-release-support.sh
              ./scripts/nextest-build-cache.py
              ./scripts/cargo_cache.py
              ./scripts/nextest-cargo.sh
              ./scripts/profraw-wrapper.sh
              ./scripts/coverage-rustc.sh
              ./scripts/pr_validation.py
              ./scripts/coverage_selection.py
              ./LICENSE
              ./about.hbs
              ./about.toml
              ./scripts/generate-third-party-notices.sh
            ];
          };
          # Crane vendors all sources in the workspace lock, including the WASM member.
          outputHashes = {
            "git+https://github.com/ZacharyZhang-NY/Ely-GPUI-Components?rev=5d6efd46ec0c93b381ec7578561a1273c366025b#5d6efd46ec0c93b381ec7578561a1273c366025b" = "sha256-ZqV0dSmTvIUClcHCsiWa/P2fIXKvjSKiERyWJ2wZ8mk=";
            "git+https://github.com/linw1995/gpui-pre-web?rev=25af65ba7dd2b7746c2a5e04798dbaf9a7948c95#25af65ba7dd2b7746c2a5e04798dbaf9a7948c95" = "sha256-Sqq9oEwvbb+ZdtrvtHWH9/MmmxoTTBpGmX5bZjUluYc=";
          };
          strictDeps = true;
          nativeBuildInputs = [ pkgs.cmake ];
        };
        packageArgs = "--locked -p mf-cli";
        workspaceArgs = "--locked --workspace --all-targets --all-features";
        packageArtifacts = craneLib.buildDepsOnly (cargoArgs // {
          doCheck = false;
          # Package consumers need linked dependencies, not test executables or check metadata.
          buildPhaseCargoCommand = "cargoWithProfile build ${packageArgs}";
        });
        clippyArtifacts = craneLib.buildDepsOnly (cargoArgs // {
          doCheck = false;
          buildPhaseCargoCommand = "cargoWithProfile check ${workspaceArgs}";
        });
        testArtifacts = craneLib.buildDepsOnly (cargoArgs // {
          doCheck = false;
          buildPhaseCargoCommand = "cargoWithProfile test ${workspaceArgs} --no-run";
        });
        checkDeps = pkgs.linkFarm "miniflow-check-deps" [
          { name = "package"; path = packageArtifacts; }
          { name = "clippy"; path = clippyArtifacts; }
        ];
        miniflow = craneLib.buildPackage (cargoArgs // {
          cargoExtraArgs = packageArgs;
          cargoArtifacts = packageArtifacts;
          nativeBuildInputs = [ pkgs.cmake pkgs.cargo-about ];
          # The dedicated nextest check runs the complete suite, including acceptance.
          doCheck = false;
          postInstall = ''
            notices="$TMPDIR/miniflow-third-party-notices.html"
            CARGO_ABOUT_OFFLINE=1 bash scripts/generate-third-party-notices.sh --release "$notices"
            install -Dm644 LICENSE "$out/share/licenses/miniflow/LICENSE"
            install -Dm644 "$notices" "$out/share/licenses/miniflow/THIRD_PARTY_NOTICES.html"
          '';
          meta = {
            license = pkgs.lib.licenses.asl20;
            mainProgram = "mf";
          };
        });
      in
      {
        packages = {
          inherit miniflow;
          default = miniflow;
        };

        legacyPackages = {
          check-deps = checkDeps;
        };

        apps.default = {
          type = "app";
          program = "${miniflow}/bin/mf";
          meta.description = "miniflow CLI";
        };

        devShells.web = pkgs.mkShell {
          packages = [ webToolchain pkgs.wasm-bindgen-cli pkgs.llvmPackages.clang ];
        };

        devShells.default = pkgs.mkShell {
          packages = [
            toolchain
            pkgs.cmake
            pkgs.rust-analyzer
            pkgs.actionlint
            pkgs.cargo-nextest
            pkgs.cargo-about
            pkgs.grcov
            pkgs.prek
            pkgs.git
            pkgs.jq
            pkgs.python3
          ];
        };

        checks = {
          inherit miniflow;
          fmt = craneLib.cargoFmt cargoArgs;
          clippy = craneLib.cargoClippy (cargoArgs // {
            cargoArtifacts = clippyArtifacts;
            cargoExtraArgs = workspaceArgs;
            cargoClippyExtraArgs = "-- --deny warnings";
          });
          test = craneLib.cargoNextest (cargoArgs // {
            cargoArtifacts = testArtifacts;
            postPatch = ''
              patchShebangs scripts/nextest-cargo.sh scripts/profraw-wrapper.sh
            '';
            cargoExtraArgs = workspaceArgs;
            cargoNextestExtraArgs = "--profile ci"
              + pkgs.lib.optionalString pkgs.stdenv.hostPlatform.isLinux " --no-fail-fast";
            nativeBuildInputs = [ pkgs.cmake pkgs.git pkgs.jq pkgs.python3 ];
          } // pkgs.lib.optionalAttrs pkgs.stdenv.hostPlatform.isLinux {
            SSL_CERT_FILE = "${pkgs.cacert}/etc/ssl/certs/ca-bundle.crt";
          } // pkgs.lib.optionalAttrs pkgs.stdenv.hostPlatform.isDarwin {
            # Runtime and provider integration tests use loopback servers.
            __darwinAllowLocalNetworking = true;
          });
          workflows = pkgs.runCommand "check-workflows" {
            nativeBuildInputs = [ pkgs.actionlint ];
            src = self;
          } ''
            cd "$src"
            actionlint .github/workflows/*.yaml
            touch "$out"
          '';
        };
      }
    );
}
