//! Pre-compiled Node Actor cache, dependency fingerprinting, and shared Thin Runner cache.

use crate::{
    BuildGuard, NodeDependency, SupportPackages, atomic_copy, atomic_write,
    dependency_project::write_actor_host_project,
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use snafu::{ResultExt, Snafu};
use std::{
    collections::BTreeMap,
    env,
    ffi::OsString,
    fs,
    io::{self, BufRead},
    path::{Path, PathBuf},
    process::{Command, Stdio},
};

const ACTOR_MARKER: &str = ".mf-actor.json";
const ACTOR_FINGERPRINT_VERSION: &str = "mf-actor-v1";
const THIN_RUNNER_LAYOUT_VERSION: &str = "2026-12-23";

/// Optional environment override for the Node Actor cache directory (useful for isolated tests).
pub const ACTOR_CACHE_DIR_ENV: &str = "MF_ACTOR_CACHE_DIR";
/// Optional environment override for the shared Thin Runner cache directory.
pub const THIN_RUNNER_CACHE_DIR_ENV: &str = "MF_THIN_RUNNER_CACHE_DIR";

#[derive(Debug, Snafu)]
pub enum ActorCacheError {
    #[snafu(display("could not determine user cache directory for Node Actors"))]
    MissingCacheRoot,
    #[snafu(display("actor cache I/O failed at {path:?}: {source}"))]
    Io { path: PathBuf, source: io::Error },
    #[snafu(display("could not encode/decode actor cache metadata at {path:?}: {source}"))]
    Metadata {
        path: PathBuf,
        source: serde_json::Error,
    },
    #[snafu(display("could not lock actor cache: {source}"))]
    Lock { source: crate::StateError },
    #[snafu(display("could not generate actor host project for `{package}`: {source}"))]
    Project {
        package: String,
        #[snafu(source(from(crate::DependencyProjectError, Box::new)))]
        source: Box<crate::DependencyProjectError>,
    },
    #[snafu(display("failed to build Node Actor `{package}`: {reason}"))]
    Build { package: String, reason: String },
    #[snafu(display("failed to inspect Node Actor `{package}`: {source}"))]
    Inspect {
        package: String,
        source: mf_runtime::ActorError,
    },
    #[snafu(display(
        "node `{kind}` from `{package}` requires in-process subgraph/flow-binding support and cannot run in `--mode actor`; use `--mode static`"
    ))]
    UnsupportedSubgraphActor { package: String, kind: String },
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct ActorMarker {
    package: String,
    fingerprint: String,
    runtime_version: String,
    kinds: Vec<String>,
}

/// Summary of one cached pre-compiled Node Actor binary.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CachedActorInfo {
    pub package: String,
    pub fingerprint: String,
    pub binary_path: PathBuf,
    pub runtime_version: String,
    pub kinds: Vec<String>,
    pub size_bytes: u64,
}

/// Result of ensuring a Node Actor binary exists in the cache.
#[derive(Clone, Debug)]
pub struct CachedActor {
    pub package: String,
    pub fingerprint: String,
    pub binary_path: PathBuf,
    pub kinds: Vec<String>,
    pub reused: bool,
}

fn platform_cache_root() -> Result<PathBuf, ActorCacheError> {
    #[cfg(target_os = "macos")]
    if let Some(home) = env::var_os("HOME") {
        return Ok(PathBuf::from(home).join("Library/Caches"));
    }
    #[cfg(windows)]
    if let Some(root) = env::var_os("LOCALAPPDATA") {
        return Ok(root.into());
    }
    #[cfg(not(any(target_os = "macos", windows)))]
    {
        if let Some(root) = env::var_os("XDG_CACHE_HOME").filter(|p| Path::new(p).is_absolute()) {
            return Ok(root.into());
        }
        if let Some(home) = env::var_os("HOME") {
            return Ok(PathBuf::from(home).join(".cache"));
        }
    }
    MissingCacheRootSnafu.fail()
}

/// Walks upward from `start` to locate the enclosing Cargo workspace root (or nearest Cargo
/// package root when no `[workspace]` table exists).
pub fn find_cargo_workspace_root(start: &Path) -> Option<PathBuf> {
    let dir = if start.is_file() {
        start.parent()?
    } else {
        start
    };
    let canonical = fs::canonicalize(dir).ok()?;
    let mut nearest_manifest = None;
    for ancestor in canonical.ancestors() {
        let manifest = ancestor.join("Cargo.toml");
        if !manifest.is_file() {
            continue;
        }
        if nearest_manifest.is_none() {
            nearest_manifest = Some(ancestor.to_path_buf());
        }
        if let Ok(contents) = fs::read_to_string(&manifest)
            && let Ok(parsed) = toml::from_str::<toml::Value>(&contents)
            && parsed.get("workspace").is_some()
        {
            return Some(ancestor.to_path_buf());
        }
    }
    nearest_manifest
}

/// Global user cache directory for remote (registry/git) Node Actors.
pub fn global_actor_cache_root() -> Result<PathBuf, ActorCacheError> {
    if let Some(override_dir) = env::var_os(ACTOR_CACHE_DIR_ENV) {
        return Ok(PathBuf::from(override_dir));
    }
    Ok(platform_cache_root()?.join("miniflow").join("actors"))
}

/// Project-local Node Actor cache directory under `<workspace_root>/target/mf-actors`, if `start`
/// is inside a Cargo project or workspace.
pub fn local_actor_cache_root(start: &Path) -> Option<PathBuf> {
    find_cargo_workspace_root(start).map(|root| root.join("target").join("mf-actors"))
}

/// Selects the cache root for a Node Actor dependency:
/// - `MF_ACTOR_CACHE_DIR` override always wins;
/// - local `path` dependencies cache under the enclosing Cargo project's `target/mf-actors/`;
/// - remote registry/git dependencies share the global user cache across all projects.
pub fn actor_cache_root_for_dependency(
    dependency: &NodeDependency,
    flow_dir: Option<&Path>,
) -> Result<PathBuf, ActorCacheError> {
    if let Some(override_dir) = env::var_os(ACTOR_CACHE_DIR_ENV) {
        return Ok(PathBuf::from(override_dir));
    }
    if let Some(local_path) = &dependency.path
        && let Some(local_cache) = flow_dir
            .and_then(local_actor_cache_root)
            .or_else(|| local_actor_cache_root(local_path))
    {
        return Ok(local_cache);
    }
    global_actor_cache_root()
}

/// Selects the shared Thin Runner cache directory:
/// - `MF_THIN_RUNNER_CACHE_DIR` override always wins;
/// - workflows inside a Cargo project cache under `<workspace_root>/target/mf-thin-runner/`;
/// - standalone workflows outside any Cargo project use the global user cache.
pub fn default_thin_runner_cache_dir(
    flow_dir: Option<&Path>,
    telemetry: bool,
) -> Result<PathBuf, ActorCacheError> {
    let base = if let Some(override_dir) = env::var_os(THIN_RUNNER_CACHE_DIR_ENV) {
        PathBuf::from(override_dir)
    } else if let Some(workspace_root) =
        flow_dir.and_then(find_cargo_workspace_root).or_else(|| {
            env::current_dir()
                .ok()
                .as_deref()
                .and_then(find_cargo_workspace_root)
        })
    {
        workspace_root.join("target").join("mf-thin-runner")
    } else {
        platform_cache_root()?.join("miniflow").join("thin-runner")
    };
    let variant = if telemetry {
        "telemetry"
    } else {
        "no-telemetry"
    };
    Ok(base.join(variant).join(format!(
        "{}-{}",
        env!("CARGO_PKG_VERSION"),
        THIN_RUNNER_LAYOUT_VERSION
    )))
}

fn hash_file_contents(
    hasher: &mut Sha256,
    label: &str,
    path: &Path,
) -> Result<(), ActorCacheError> {
    let bytes = fs::read(path).context(IoSnafu {
        path: path.to_owned(),
    })?;
    hasher.update(label.as_bytes());
    hasher.update([0]);
    hasher.update((bytes.len() as u64).to_le_bytes());
    hasher.update(&bytes);
    Ok(())
}

fn hash_crate_sources(hasher: &mut Sha256, root: &Path) -> Result<(), ActorCacheError> {
    let canonical = fs::canonicalize(root).context(IoSnafu {
        path: root.to_owned(),
    })?;
    hasher.update(canonical.to_string_lossy().as_bytes());
    hasher.update([0]);

    let mut files = BTreeMap::<PathBuf, PathBuf>::new();
    collect_source_files(&canonical, &canonical, &mut files)?;
    for (relative, full_path) in files {
        hash_file_contents(hasher, &relative.to_string_lossy(), &full_path)?;
    }
    Ok(())
}

fn collect_source_files(
    root: &Path,
    dir: &Path,
    out: &mut BTreeMap<PathBuf, PathBuf>,
) -> Result<(), ActorCacheError> {
    for entry in fs::read_dir(dir).context(IoSnafu {
        path: dir.to_owned(),
    })? {
        let entry = entry.context(IoSnafu {
            path: dir.to_owned(),
        })?;
        let path = entry.path();
        let file_type = entry.file_type().context(IoSnafu { path: path.clone() })?;
        let name = entry.file_name();
        if file_type.is_dir() {
            if name == "target" || name == ".git" {
                continue;
            }
            collect_source_files(root, &path, out)?;
        } else if file_type.is_file() {
            let include = name == "Cargo.toml"
                || name == "build.rs"
                || path.extension().is_some_and(|ext| ext == "rs");
            if include {
                let rel = path.strip_prefix(root).unwrap_or(&path).to_owned();
                out.insert(rel, path);
            }
        }
    }
    Ok(())
}

/// Computes a deterministic fingerprint for one Node Actor dependency crate.
pub fn fingerprint_dependency(
    dependency: &NodeDependency,
    support: &SupportPackages,
) -> Result<String, ActorCacheError> {
    let mut hasher = Sha256::new();
    hasher.update(ACTOR_FINGERPRINT_VERSION.as_bytes());
    hasher.update([0]);
    hasher.update(env!("CARGO_PKG_VERSION").as_bytes());
    hasher.update([0]);
    hasher.update(std::env::consts::OS.as_bytes());
    hasher.update([0]);
    hasher.update(std::env::consts::ARCH.as_bytes());
    hasher.update([0]);
    hasher.update(dependency.package.as_bytes());
    hasher.update([0]);
    if let Some(version) = &dependency.version {
        hasher.update(b"version:");
        hasher.update(version.as_bytes());
        hasher.update([0]);
    }
    if let Some(git) = &dependency.git {
        hasher.update(b"git:");
        hasher.update(git.as_bytes());
        hasher.update([0]);
    }
    if let Some(rev) = &dependency.rev {
        hasher.update(b"rev:");
        hasher.update(rev.as_bytes());
        hasher.update([0]);
    }
    hasher.update([u8::from(dependency.default_features)]);
    let mut features = dependency.features.clone();
    features.sort();
    for feature in features {
        hasher.update(feature.as_bytes());
        hasher.update([0]);
    }
    match support {
        SupportPackages::Registry => {
            hasher.update(b"support:registry\0");
        }
        SupportPackages::Local { crates_dir } => {
            hasher.update(b"support:local\0");
            let runtime_dir = crates_dir.join("mf-runtime");
            if runtime_dir.is_dir() {
                hash_crate_sources(&mut hasher, &runtime_dir)?;
            }
        }
    }
    if let Some(path) = &dependency.path {
        hash_crate_sources(&mut hasher, path)?;
    }
    let digest = hasher.finalize();
    let mut hex = String::with_capacity(24);
    for byte in &digest[..12] {
        use std::fmt::Write as _;
        let _ = write!(hex, "{byte:02x}");
    }
    Ok(hex)
}

/// Ensures the pre-compiled Node Actor executable for `dependency` is built and cached.
#[cfg(unix)]
pub fn ensure_actor_binary(
    alias: &str,
    dependency: &NodeDependency,
    support: &SupportPackages,
    flow_lock: Option<&Path>,
    locked: bool,
    flow_dir: Option<&Path>,
    cache_root: Option<&Path>,
) -> Result<CachedActor, ActorCacheError> {
    let root = match cache_root {
        Some(path) => path.to_owned(),
        None => actor_cache_root_for_dependency(dependency, flow_dir)?,
    };
    fs::create_dir_all(&root).context(IoSnafu { path: root.clone() })?;
    let fingerprint = fingerprint_dependency(dependency, support)?;
    let entry_dir = root.join(&fingerprint);
    fs::create_dir_all(&entry_dir).context(IoSnafu {
        path: entry_dir.clone(),
    })?;
    let guard_path = root.join(format!(".{fingerprint}.mf-guard"));
    let _guard = BuildGuard::acquire(&guard_path).context(LockSnafu)?;

    let binary_name = format!("mf-actor-{}", dependency.package);
    let binary_path = entry_dir.join(&binary_name);
    let marker_path = entry_dir.join(ACTOR_MARKER);
    let expected_runtime = mf_runtime::actor::runtime_version();

    if binary_path.is_file()
        && let Ok(bytes) = fs::read(&marker_path)
        && let Ok(marker) = serde_json::from_slice::<ActorMarker>(&bytes)
        && marker.package == dependency.package
        && marker.fingerprint == fingerprint
        && marker.runtime_version == expected_runtime
    {
        return Ok(CachedActor {
            package: dependency.package.clone(),
            fingerprint,
            binary_path,
            kinds: marker.kinds,
            reused: true,
        });
    }

    let project_dir = entry_dir.join("project");
    write_actor_host_project(&project_dir, alias, dependency, support).context(ProjectSnafu {
        package: dependency.package.clone(),
    })?;

    if locked
        && let Some(lock_path) = flow_lock
        && lock_path.is_file()
    {
        let contents = fs::read(lock_path).context(IoSnafu {
            path: lock_path.to_owned(),
        })?;
        crate::state::write_if_changed(&project_dir.join("Cargo.lock"), &contents)
            .context(LockSnafu)?;
    }

    let shared_target = root.join("target");
    let built_exe = build_actor_project(&project_dir, &shared_target, &binary_name, locked)
        .map_err(|reason| {
            BuildSnafu {
                package: dependency.package.clone(),
                reason,
            }
            .build()
        })?;

    atomic_copy(&built_exe, &binary_path).context(LockSnafu)?;

    // Verify the freshly built actor binary by describing its registered kinds once.
    let spawned = mf_runtime::actor::client::SpawnedActor::spawn(&dependency.package, &binary_path)
        .context(InspectSnafu {
            package: dependency.package.clone(),
        })?;
    let (remote_version, capabilities) = spawned.connection().describe().context(InspectSnafu {
        package: dependency.package.clone(),
    })?;
    spawned.shutdown();
    validate_actor_capabilities(&dependency.package, &remote_version, &capabilities)?;
    let kinds: Vec<String> = capabilities.into_iter().map(|cap| cap.kind).collect();
    let marker = ActorMarker {
        package: dependency.package.clone(),
        fingerprint: fingerprint.clone(),
        runtime_version: expected_runtime.to_owned(),
        kinds: kinds.clone(),
    };
    let encoded = serde_json::to_vec_pretty(&marker).context(MetadataSnafu {
        path: marker_path.clone(),
    })?;
    atomic_write(&marker_path, &encoded).context(LockSnafu)?;

    Ok(CachedActor {
        package: dependency.package.clone(),
        fingerprint,
        binary_path,
        kinds,
        reused: false,
    })
}

pub(crate) fn validate_actor_capabilities(
    package: &str,
    remote_version: &str,
    capabilities: &[mf_runtime::actor::KindCapability],
) -> Result<(), ActorCacheError> {
    let expected_runtime = mf_runtime::actor::runtime_version();
    if remote_version != expected_runtime {
        return BuildSnafu {
            package: package.to_owned(),
            reason: format!(
                "actor runtime version `{remote_version}` differs from compiler `{expected_runtime}`"
            ),
        }
        .fail();
    }
    for cap in capabilities {
        if cap.accepts_subgraphs || cap.has_flow_bindings {
            return UnsupportedSubgraphActorSnafu {
                package: package.to_owned(),
                kind: cap.kind.clone(),
            }
            .fail();
        }
    }
    Ok(())
}

pub(crate) fn parse_cargo_build_output<R: BufRead>(
    reader: R,
    target_name: &str,
) -> Result<(Option<PathBuf>, bool), io::Error> {
    let mut executable = None;
    let mut fresh = false;
    for line in reader.lines() {
        let line = line?;
        if let Ok(value) = serde_json::from_str::<serde_json::Value>(&line) {
            if value["reason"] == "compiler-artifact" && value["target"]["name"] == target_name {
                executable = value["executable"].as_str().map(PathBuf::from);
                fresh = value["fresh"] == true;
            }
            if let Some(rendered) = value["message"]["rendered"].as_str() {
                eprint!("{rendered}");
            }
        } else {
            eprintln!("{line}");
        }
    }
    Ok((executable, fresh))
}

fn build_actor_project(
    project: &Path,
    shared_target: &Path,
    bin_name: &str,
    offline: bool,
) -> Result<PathBuf, String> {
    let mut command = Command::new(env::var_os("CARGO").unwrap_or_else(|| OsString::from("cargo")));
    command
        .current_dir(project)
        .env("CARGO_TARGET_DIR", shared_target)
        .args([
            "build",
            "--release",
            "--message-format=json-render-diagnostics",
        ]);
    if offline {
        command.arg("--offline");
    }
    let mut child = command
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .spawn()
        .map_err(|error| format!("could not launch cargo: {error}"))?;
    let stream = child.stdout.take().expect("piped stdout");
    let (executable, _) = parse_cargo_build_output(io::BufReader::new(stream), bin_name)
        .map_err(|error| format!("could not read cargo output: {error}"))?;
    let status = child
        .wait()
        .map_err(|error| format!("could not wait for cargo: {error}"))?;
    if !status.success() {
        return Err(format!("cargo build failed with {status}"));
    }
    executable
        .filter(|path| path.is_file())
        .ok_or_else(|| format!("cargo did not produce actor executable `{bin_name}`"))
}

/// Lists all cached pre-compiled Node Actor binaries.
pub fn list_cached_actors(
    cache_root: Option<&Path>,
) -> Result<Vec<CachedActorInfo>, ActorCacheError> {
    let root = match cache_root {
        Some(path) => path.to_owned(),
        None => global_actor_cache_root()?,
    };
    if !root.is_dir() {
        return Ok(Vec::new());
    }
    let mut infos = Vec::new();
    for entry in fs::read_dir(&root).context(IoSnafu { path: root.clone() })? {
        let entry = entry.context(IoSnafu { path: root.clone() })?;
        let dir = entry.path();
        if !dir.is_dir() {
            continue;
        }
        let marker_path = dir.join(ACTOR_MARKER);
        if !marker_path.is_file() {
            continue;
        }
        let bytes = fs::read(&marker_path).context(IoSnafu {
            path: marker_path.clone(),
        })?;
        let marker: ActorMarker =
            serde_json::from_slice(&bytes).context(MetadataSnafu { path: marker_path })?;
        let binary_path = dir.join(format!("mf-actor-{}", marker.package));
        let size_bytes = fs::metadata(&binary_path)
            .map(|meta| meta.len())
            .unwrap_or(0);
        infos.push(CachedActorInfo {
            package: marker.package,
            fingerprint: marker.fingerprint,
            binary_path,
            runtime_version: marker.runtime_version,
            kinds: marker.kinds,
            size_bytes,
        });
    }
    infos.sort_by(|a, b| (&a.package, &a.fingerprint).cmp(&(&b.package, &b.fingerprint)));
    Ok(infos)
}

/// Removes all cached Node Actor entries and shared build artifacts. Returns count of removed actors.
pub fn clean_cached_actors(cache_root: Option<&Path>) -> Result<usize, ActorCacheError> {
    let root = match cache_root {
        Some(path) => path.to_owned(),
        None => global_actor_cache_root()?,
    };
    if !root.is_dir() {
        return Ok(0);
    }
    let count = list_cached_actors(Some(&root))?.len();
    for entry in fs::read_dir(&root).context(IoSnafu { path: root.clone() })? {
        let entry = entry.context(IoSnafu { path: root.clone() })?;
        let path = entry.path();
        if path.is_dir() {
            fs::remove_dir_all(&path).context(IoSnafu { path })?;
        } else {
            fs::remove_file(&path).context(IoSnafu { path })?;
        }
    }
    Ok(count)
}

/// Computes a short deterministic contract hash for an actor binding's kinds.
pub fn actor_contract_hash(package: &str, fingerprint: &str, kinds: &[String]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(package.as_bytes());
    hasher.update([0]);
    hasher.update(fingerprint.as_bytes());
    hasher.update([0]);
    for kind in kinds {
        hasher.update(kind.as_bytes());
        hasher.update([0]);
    }
    let digest = hasher.finalize();
    let mut hex = String::with_capacity(16);
    for byte in &digest[..8] {
        use std::fmt::Write as _;
        let _ = write!(hex, "{byte:02x}");
    }
    hex
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn routes_local_path_deps_to_workspace_target_and_remote_deps_to_global_cache() {
        let crates_dir = Path::new(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .expect("crates dir");
        let workspace_root = fs::canonicalize(crates_dir.parent().expect("repo root")).unwrap();
        let examples_dir = workspace_root.join("examples");

        assert_eq!(
            find_cargo_workspace_root(&examples_dir),
            Some(workspace_root.clone())
        );

        let local_dep = NodeDependency {
            package: "mfn-code".into(),
            version: None,
            git: None,
            rev: None,
            path: Some(crates_dir.join("builtin-nodes/code")),
            default_features: true,
            features: Vec::new(),
        };
        let remote_dep = NodeDependency {
            package: "mfn-llm".into(),
            version: Some("0.1.0".into()),
            git: None,
            rev: None,
            path: None,
            default_features: true,
            features: Vec::new(),
        };

        if env::var_os(ACTOR_CACHE_DIR_ENV).is_none() {
            assert_eq!(
                actor_cache_root_for_dependency(&local_dep, Some(&examples_dir)).unwrap(),
                workspace_root.join("target/mf-actors")
            );
            assert_eq!(
                actor_cache_root_for_dependency(&remote_dep, Some(&examples_dir)).unwrap(),
                global_actor_cache_root().unwrap()
            );
        }
        if env::var_os(THIN_RUNNER_CACHE_DIR_ENV).is_none() {
            assert!(
                default_thin_runner_cache_dir(Some(&examples_dir), false)
                    .unwrap()
                    .starts_with(workspace_root.join("target/mf-thin-runner/no-telemetry"))
            );
        }

        // Outside any Cargo project, remote and thin-runner caches resolve to the user cache root.
        let outside = tempfile::tempdir().unwrap();
        assert_eq!(find_cargo_workspace_root(outside.path()), None);

        // Single-package Cargo project without `[workspace]` resolves to the package root.
        let pkg_root = outside.path().join("solo-pkg");
        let pkg_src = pkg_root.join("src");
        fs::create_dir_all(&pkg_src).unwrap();
        fs::write(
            pkg_root.join("Cargo.toml"),
            "[package]\nname = \"solo\"\nversion = \"0.1.0\"\nedition = \"2024\"\n",
        )
        .unwrap();
        fs::write(pkg_src.join("lib.rs"), "pub fn x() -> u32 { 1 }\n").unwrap();
        assert_eq!(
            find_cargo_workspace_root(&pkg_src.join("lib.rs")),
            Some(fs::canonicalize(&pkg_root).unwrap())
        );
        if env::var_os(THIN_RUNNER_CACHE_DIR_ENV).is_none() {
            assert!(
                default_thin_runner_cache_dir(Some(&pkg_src), true)
                    .unwrap()
                    .starts_with(
                        fs::canonicalize(&pkg_root)
                            .unwrap()
                            .join("target/mf-thin-runner/telemetry")
                    )
            );
            assert!(
                default_thin_runner_cache_dir(None, false)
                    .unwrap()
                    .ends_with(format!(
                        "{}-{THIN_RUNNER_LAYOUT_VERSION}",
                        env!("CARGO_PKG_VERSION")
                    ))
            );
        }
    }

    #[test]
    fn fingerprints_cover_all_dependency_sources_and_list_clean_cache() {
        let dir = tempfile::tempdir().unwrap();
        let crate_dir = dir.path().join("my-node");
        fs::create_dir_all(crate_dir.join("src")).unwrap();
        fs::create_dir_all(crate_dir.join("target")).unwrap();
        fs::create_dir_all(crate_dir.join(".git")).unwrap();
        fs::write(
            crate_dir.join("Cargo.toml"),
            "[package]\nname = \"my-node\"\nversion = \"0.1.0\"\nedition = \"2024\"\n",
        )
        .unwrap();
        fs::write(crate_dir.join("src/lib.rs"), "pub fn v() -> i32 { 1 }\n").unwrap();
        fs::write(crate_dir.join("target/ignored.rs"), "ignored").unwrap();
        fs::write(crate_dir.join(".git/ignored.rs"), "ignored").unwrap();

        let dep_local = NodeDependency {
            package: "my-node".into(),
            version: None,
            git: None,
            rev: None,
            path: Some(crate_dir.clone()),
            default_features: false,
            features: vec!["b".into(), "a".into()],
        };
        let mut dep_reordered = dep_local.clone();
        dep_reordered.features = vec!["a".into(), "b".into()];
        let fp1 = fingerprint_dependency(&dep_local, &SupportPackages::Registry).unwrap();
        let fp2 = fingerprint_dependency(&dep_reordered, &SupportPackages::Registry).unwrap();
        assert_eq!(fp1, fp2);

        // Mutating ignored `target/` files does not change the fingerprint; mutating `src/lib.rs` does.
        fs::write(crate_dir.join("target/ignored.rs"), "changed").unwrap();
        assert_eq!(
            fingerprint_dependency(&dep_local, &SupportPackages::Registry).unwrap(),
            fp1
        );
        fs::write(crate_dir.join("src/lib.rs"), "pub fn v() -> i32 { 2 }\n").unwrap();
        let fp3 = fingerprint_dependency(&dep_local, &SupportPackages::Registry).unwrap();
        assert_ne!(fp1, fp3);

        // Git + version + rev dependency fingerprints.
        let dep_git = NodeDependency {
            package: "remote-node".into(),
            version: Some("1.0.0".into()),
            git: Some("https://example.com/node.git".into()),
            rev: Some("deadbeef".into()),
            path: None,
            default_features: true,
            features: vec!["extra".into()],
        };
        let fp_git = fingerprint_dependency(&dep_git, &SupportPackages::Registry).unwrap();
        assert_eq!(fp_git.len(), 24);

        // list_cached_actors & clean_cached_actors across missing, empty, and populated cache roots.
        let missing = dir.path().join("does-not-exist");
        assert!(list_cached_actors(Some(&missing)).unwrap().is_empty());
        assert_eq!(clean_cached_actors(Some(&missing)).unwrap(), 0);

        let cache = dir.path().join("actors");
        let entry_dir = cache.join("abc123");
        fs::create_dir_all(&entry_dir).unwrap();
        fs::create_dir_all(cache.join("incomplete-dir")).unwrap();
        fs::write(cache.join("stray.lock"), b"lock").unwrap();
        fs::write(entry_dir.join("mf-actor-demo"), b"binary-bytes").unwrap();
        let marker = ActorMarker {
            package: "demo".into(),
            fingerprint: "abc123".into(),
            runtime_version: mf_runtime::actor::runtime_version().to_owned(),
            kinds: vec!["demo.echo".into()],
        };
        fs::write(
            entry_dir.join(ACTOR_MARKER),
            serde_json::to_vec(&marker).unwrap(),
        )
        .unwrap();

        let listed = list_cached_actors(Some(&cache)).unwrap();
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].package, "demo");
        assert_eq!(listed[0].size_bytes, 12);
        assert_eq!(listed[0].kinds, vec!["demo.echo"]);

        assert_eq!(clean_cached_actors(Some(&cache)).unwrap(), 1);
        assert!(list_cached_actors(Some(&cache)).unwrap().is_empty());

        // Capability validation: ok, runtime version mismatch, subgraph & flow-binding rejection.
        let ok_cap = mf_runtime::actor::KindCapability {
            kind: "demo.task".into(),
            accepts_subgraphs: false,
            has_flow_bindings: false,
        };
        validate_actor_capabilities("demo", mf_runtime::actor::runtime_version(), &[ok_cap])
            .unwrap();
        assert!(matches!(
            validate_actor_capabilities("demo", "0.0.0-mismatch", &[]),
            Err(ActorCacheError::Build { .. })
        ));
        assert!(matches!(
            validate_actor_capabilities(
                "demo",
                mf_runtime::actor::runtime_version(),
                &[mf_runtime::actor::KindCapability {
                    kind: "demo.loop".into(),
                    accepts_subgraphs: true,
                    has_flow_bindings: false,
                }]
            ),
            Err(ActorCacheError::UnsupportedSubgraphActor { .. })
        ));
        assert!(matches!(
            validate_actor_capabilities(
                "demo",
                mf_runtime::actor::runtime_version(),
                &[mf_runtime::actor::KindCapability {
                    kind: "demo.bound".into(),
                    accepts_subgraphs: false,
                    has_flow_bindings: true,
                }]
            ),
            Err(ActorCacheError::UnsupportedSubgraphActor { .. })
        ));

        // Cargo JSON stream parser handles artifacts, fresh reuse, diagnostics, and plain lines.
        let cargo_stdout = concat!(
            "plain warning line\n",
            "{\"reason\":\"compiler-message\",\"message\":{\"rendered\":\"note: ok\\n\"}}\n",
            "{\"reason\":\"compiler-artifact\",\"target\":{\"name\":\"mf-generated-workflow\"},\"executable\":\"/tmp/runner\",\"fresh\":true}\n",
        );
        let (exe, fresh) =
            parse_cargo_build_output(cargo_stdout.as_bytes(), "mf-generated-workflow").unwrap();
        assert_eq!(exe, Some(PathBuf::from("/tmp/runner")));
        assert!(fresh);

        // ensure_actor_binary with locked=true copies the flow lock and surfaces cargo build failures.
        #[cfg(unix)]
        {
            let broken_dir = dir.path().join("broken-node");
            fs::create_dir_all(broken_dir.join("src")).unwrap();
            fs::write(
                broken_dir.join("Cargo.toml"),
                "[package]\nname = \"broken-node\"\nversion = \"0.1.0\"\nedition = \"2024\"\n[dependencies]\nnonexistent-mf-actor-dep = \"99.99.99\"\n",
            )
            .unwrap();
            fs::write(broken_dir.join("src/lib.rs"), "").unwrap();
            let fake_lock = dir.path().join("flow.lock");
            fs::write(&fake_lock, "version = 4\n").unwrap();
            let broken_dep = NodeDependency {
                package: "broken-node".into(),
                version: None,
                git: None,
                rev: None,
                path: Some(broken_dir),
                default_features: true,
                features: vec![],
            };
            let broken_cache = dir.path().join("broken-cache");
            let err = ensure_actor_binary(
                "broken",
                &broken_dep,
                &SupportPackages::Local {
                    crates_dir: Path::new(env!("CARGO_MANIFEST_DIR"))
                        .parent()
                        .unwrap()
                        .to_owned(),
                },
                Some(&fake_lock),
                true,
                Some(dir.path()),
                Some(&broken_cache),
            )
            .unwrap_err();
            assert!(matches!(err, ActorCacheError::Build { .. }), "{err}");
        }
    }
}
