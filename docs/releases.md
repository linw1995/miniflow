# Release prerequisites

Release archives target x86_64 and aarch64 Linux. Apple Silicon macOS archives are
disabled while macOS runners are unavailable; restore the `macos-14` entry in the CD
`package` matrix to build `aarch64-apple-darwin` archives again.

A distributed CLI resolves SemVer-compatible (`^<cli-version>`) `mf-runtime`, `mf-compiler`, and `mf-telemetry` packages from crates.io (for example, `^0.1.0` accepts compatible `0.1.x` releases without crossing into `0.2.0`).
The runtime also requires `mf-telemetry` and `mf-runtime-derive`; publish them before packages
depending on them. The bundled examples also require `mfn-core`, `mfn-code`, `mfn-deepseek`,
`mfn-llm`, `mfn-coding`, `mfn-server`, and `mf-chat`. Prepare and publish these support packages before
publishing the matching CLI release. `mf-tui`, `mf-web`, and `mf-protocol` are CLI
dependencies: runners do not resolve them, but `cargo install mf-cli` does, so they are published
too.

The refined port-type API changes `ValueType` from `Copy` to `Clone` and enforces declared output types during execution. Publish matching runtime and compiler versions before rebuilding node packages; review plugin port declarations before distributing runners built with the new runtime.

## Developer-tool exclusion

`mfn-test-affected` is an unpublished repository tool. Release tests exclude it,
it is absent from the support-package prerequisites, and product packages must not depend on it.
Release archives contain only the CLI and its licensing files. `generate-third-party-notices.sh --release`
audits the CLI dependency closure, including shared product dependencies; its default mode continues
to audit the entire development workspace. The tool package versions do not govern release branches.

## Verify packages through nextest

The full test suite, formatting, Clippy, and workflow linting run on the pull request that
produces a release commit. The CD workflow only rebuilds the artifacts it ships, so a release
never repeats the test suite.

```sh
nix develop --command cargo nextest run -p mf-cli --test packaged_cli --test release_support
```

The Rust setup in `crates/mf-cli/tests/support/` packages the support crates, calculates archive checksums, and prepares
an isolated Cargo registry source. It builds a default CLI without development overrides. The generated registry runner
compiles the extracted support packages and the external node fixture outside the checkout, so separate package check builds are unnecessary.
Acceptance covers registry, pinned Git, and local-path nodes, CEL scalar and typed-list examples, locked rebuilds,
and standalone execution. Temporary
artifacts are owned by the fixture and cleaned up after the test.

Release prerequisite tests invoke the Bash gate with a stub Cargo executable. They check the requested owners and exact-version manifest, and verify that Cargo resolution failures block release without contacting a registry or publishing packages. Both test targets are included in the standard nextest suite, coverage runs, and Nix checks.

The publish script has its own stub-Cargo unit tests in `scripts/test_publish_crates.py`. They cover
dependency ordering, resumability, failure handling, dry-run isolation, and agreement between the
release package set and the actual `mf-cli` dependency closure, plus the CD job ordering. They run
with the other script tests in the CI lint job and never contact a registry.

## Publish to crates.io

The CD workflow publishes the workspace between building the release archives and creating the
GitHub release. Its `package` jobs lint workflows and build the archives without rerunning tests,
and the `publish` job then invokes `scripts/publish-crates.sh` with the `CRATES_IO_TOKEN` Actions
secret exposed as `CARGO_REGISTRY_TOKEN`, followed by the support-package gate below. The release
job therefore only observes versions that are available and owned by the expected account. Because
an uploaded version cannot be replaced, only merge a release pull request after its checks pass. A
maintainer must reserve the package names and grant that token publish and ownership rights
beforehand.

```sh
# Validate packaging and dependency order without uploading anything.
bash scripts/publish-crates.sh --dry-run

# Publish every release package, or only one package and its workspace dependencies.
bash scripts/publish-crates.sh
bash scripts/publish-crates.sh --package mf-cli
```

Cargo resolves every dependency of a package against the registry while packaging, including
dev-dependencies, so each dependency must be published and indexed before its dependents. The
script derives that order from workspace metadata instead of a hard-coded list, rejects packages
that are unpublished by policy or whose version differs from `mf-cli`, and then uploads in
dependency order. It probes `cargo info <name>@<version>` from outside the checkout, because a
probe run inside the workspace would resolve local members and make an unpublished version look
available. Versions already on the registry are skipped, and each upload must become resolvable
before the next package starts, so an interrupted release is resumed by rerunning the same
command. A failed upload stops the run before its dependents.

crates.io limits how many new crates may be published in a short window, so a rejected upload
is retried instead of aborting the release. The script waits for the window the registry
advertises in its 429 response, or backs off exponentially when no window is given, and it
never uploads a version that became available while waiting. Only rate limits are retried;
every other failure still stops the run. `MF_PUBLISH_MAX_ATTEMPTS` (default 5) bounds the
retries and `MF_PUBLISH_MAX_WAIT_SECONDS` (default 3600) bounds a single wait, so an
unusually long window fails with a rerun hint rather than hanging.

The dry run performs the same packaging and resolution
without uploading; it patches registry dependencies to their local paths so that an order whose
packages are not yet published can still be validated, and it leaves the checkout unchanged.
Uploads skip Cargo's verification rebuild of each package: the release workflow has already built
the workspace, and the `packaged_cli` acceptance fixture compiles packaged support sources in the
pull request suite. The test fixture and the release check never publish packages themselves.

After publication, check public availability and ownership:

```sh
bash scripts/check-release-support.sh --owner linw1995
```

This check lists registry owners and resolves the exact workspace version of every required package. Missing names, wrong ownership, unavailable versions, or resolution failures block the CLI release. The CD workflow runs it with the repository owner's login after publishing and before creating the GitHub release. If ownership is intentionally transferred to a team, update that configured expectation explicitly.

The registry probe requests the `otlp` feature on `mf-telemetry`, matching generated runner manifests. The published telemetry package must contain the current exporter implementation before the CLI is distributed. Runner compilation needs CMake and a C compiler for the TLS-capable HTTP client; `nix develop` supplies them.

The `release/<version>` branch must match the workspace version. Publishing an archive before its required support packages are available would leave users unable to compile Flows, even though `mf --help` works.
