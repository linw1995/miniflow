//! Retain the exact executables and source aliases used by embedding fixtures.

use serde_json::{Value, json};
use std::{
    collections::BTreeMap,
    fs,
    path::{Path, PathBuf},
    process::{Command, Output},
};

/// Build the exact release artifacts consumed by the embedding fixtures.
pub fn build_command(root: &Path) -> Command {
    let mut command = mf_compiler::cargo_command(root);
    command
        .args(["build", "--offline", "--release"])
        .env("CARGO_TERM_COLOR", "never");
    if std::env::var_os("MF_COVERAGE_BINARIES_DIR").is_some() {
        command.arg("--message-format=json-render-diagnostics");
    }
    command
}

pub fn executable(root: &Path, name: &str) -> PathBuf {
    std::env::var_os("MF_TEST_TARGET_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| root.join("target"))
        .join("release")
        .join(format!("{name}{}", std::env::consts::EXE_SUFFIX))
}

pub fn preserve(
    coverage: &Path,
    root: &Path,
    output: &Output,
    executable: &Path,
    artifact_name: &str,
    source_directory: &str,
    main_source: &str,
) {
    assert_success(output);
    let name = format!("mf-{artifact_name}");
    let build_script = root.join("build.rs").canonicalize().unwrap();
    // Cargo identifies the exact build-script executable, including fresh artifacts.
    // Scanning the shared target directory could retain a stale script instead.
    let artifacts: Vec<Value> = String::from_utf8_lossy(&output.stdout)
        .lines()
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .filter(|message| {
            message["reason"] == "compiler-artifact"
                && message["target"]["kind"] == json!(["custom-build"])
                && message["target"]["src_path"]
                    .as_str()
                    .is_some_and(|source| root.join(source).canonicalize().unwrap() == build_script)
        })
        .collect();
    assert_eq!(artifacts.len(), 1, "missing host build-script artifact");
    let artifact = &artifacts[0];
    let script_binary = artifact["executable"].as_str().unwrap_or_else(|| {
        let filenames = artifact["filenames"].as_array().unwrap();
        assert_eq!(filenames.len(), 1, "ambiguous build-script artifact");
        filenames[0].as_str().unwrap()
    });
    let script_binary = build_script_executable(Path::new(script_binary));
    let retained_script = coverage.join(format!("{name}-build-script"));
    fs::copy(script_binary, &retained_script).unwrap();
    fs::copy(executable, coverage.join(&name)).unwrap();

    let mut mappings = source_aliases(root, source_directory, main_source);
    // A reused script can still name its original, now-deleted source root.
    // Ask its coverage map rather than guessing a cache-wide source alias.
    let output = Command::new("rustc")
        .args(["--print", "target-libdir"])
        .output()
        .unwrap();
    assert_success(&output);
    let libdir = String::from_utf8(output.stdout).unwrap();
    let llvm_cov = Path::new(libdir.trim())
        .parent()
        .unwrap()
        .join("bin")
        .join(format!("llvm-cov{}", std::env::consts::EXE_SUFFIX));
    let output = Command::new(llvm_cov)
        .args(["export", "--empty-profile", "--summary-only"])
        .arg(retained_script)
        .output()
        .unwrap();
    assert_success(&output);
    let report: Value = serde_json::from_slice(&output.stdout).unwrap();
    let source = select_build_script_source(
        report["data"]
            .as_array()
            .unwrap()
            .iter()
            .flat_map(|data| data["files"].as_array().unwrap())
            .filter_map(|file| file["filename"].as_str()),
        &build_script,
    );
    mappings.insert(source.to_owned(), format!("{source_directory}/build.rs"));
    fs::write(
        coverage.join(format!("{name}.paths.json")),
        serde_json::to_vec(&mappings).unwrap(),
    )
    .unwrap();
}

/// Select the host package's `build.rs` from `llvm-cov` coverage file paths.
///
/// Exact matches handle fresh builds; for cached scripts reused from an earlier
/// temporary directory, library modules such as `referencing`'s
/// `src/registry/build.rs` live under a `src` directory below the shared prefix
/// and are excluded.
pub fn select_build_script_source<'a>(
    filenames: impl IntoIterator<Item = &'a str>,
    build_script: &Path,
) -> &'a str {
    let candidates: Vec<&'a str> = filenames
        .into_iter()
        .filter(|source| {
            Path::new(source)
                .file_name()
                .is_some_and(|name| name == "build.rs")
        })
        .collect();
    if let Some(exact) = candidates
        .iter()
        .copied()
        .find(|source| Path::new(source) == build_script)
    {
        return exact;
    }
    let build_components: Vec<_> = build_script.components().collect();
    let sources: Vec<&'a str> = candidates
        .into_iter()
        .filter(|source| {
            let source_components: Vec<_> = Path::new(source).components().collect();
            let shared = build_components
                .iter()
                .zip(&source_components)
                .take_while(|(left, right)| left == right)
                .count();
            !source_components[shared..]
                .iter()
                .any(|component| component.as_os_str() == "src")
        })
        .collect();
    assert_eq!(
        sources.len(),
        1,
        "ambiguous build-script coverage source: {sources:?}"
    );
    sources[0]
}

/// Alias only byte-identical copied sources to their checkout-relative paths.
pub fn source_aliases(
    root: &Path,
    source_directory: &str,
    main_source: &str,
) -> BTreeMap<String, String> {
    let repository = super::crates_dir().parent().unwrap().to_owned();
    let sources = [("src/main.rs", main_source), ("build.rs", "build.rs")];
    sources
        .into_iter()
        .map(|(source, tracked)| {
            let source = root.join(source).canonicalize().unwrap();
            let tracked = format!("{source_directory}/{tracked}");
            // Remaps are only valid when the compiled and tracked sources share lines.
            assert_eq!(
                fs::read(&source).unwrap(),
                fs::read(repository.join(&tracked)).unwrap()
            );
            (source.to_str().unwrap().to_owned(), tracked)
        })
        .collect()
}

/// Select the coverage-bearing executable only for a verified Kache launcher.
pub fn build_script_executable(script_binary: &Path) -> PathBuf {
    let script_directory = script_binary.parent().unwrap();
    let launcher = script_directory.join(".kache-launch");
    // Ignore a stale record if this artifact is no longer a Kache launcher.
    let launcher_marker = b"KACHE_BUILD_SCRIPT_PATH=";
    let is_launcher = launcher.is_file()
        && fs::read(script_binary)
            .unwrap()
            .windows(launcher_marker.len())
            .any(|window| window == launcher_marker);
    if is_launcher {
        // Kache publishes a launcher at Cargo's artifact path. Its NUL-delimited
        // record names the preserved Rust executable that owns the coverage maps.
        let record = fs::read(launcher).unwrap();
        let preserved = record.split(|byte| *byte == 0).next().unwrap();
        script_directory.join(std::str::from_utf8(preserved).unwrap())
    } else {
        script_binary.to_owned()
    }
}

pub fn assert_success(output: &Output) {
    assert!(
        output.status.success(),
        "stdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}
