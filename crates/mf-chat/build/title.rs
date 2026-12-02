use serde_json::{Value, json};
use snafu::{OptionExt, ResultExt, Snafu, ensure};
use std::{
    fs, io,
    path::{Path, PathBuf},
};

#[derive(Debug, Snafu)]
#[snafu(visibility(pub))]
pub enum TitleBuildError {
    #[snafu(display("cargo {command} failed ({status}): {stderr}"))]
    CargoManifest {
        command: String,
        status: std::process::ExitStatus,
        stderr: String,
    },
    #[snafu(display("could not prepare Flow provider metadata at {path:?}: {source}"))]
    ManifestIo { path: PathBuf, source: io::Error },
    #[snafu(display("title provider `{package}` is not a normal, unconditional Cargo dependency"))]
    MissingProvider { package: String },
    #[snafu(display("title provider `{package}` must declare a portable registry version"))]
    VersionUnavailable { package: String },
}

/// Keep Cargo's dependency normalization, but do not let a vendor directory's enclosing
/// workspace claim an unpacked crate. Cargo archives already contain a standalone manifest.
pub fn metadata_manifest(manifest: &Path, out: &Path) -> Result<PathBuf, TitleBuildError> {
    if !manifest.with_file_name("Cargo.toml.orig").is_file() {
        return Ok(manifest.to_owned());
    }
    let isolated = out.join("Cargo.toml");
    let normalized = fs::read_to_string(manifest).context(ManifestIoSnafu { path: manifest })?;
    fs::write(&isolated, format!("{normalized}\n[workspace]\n"))
        .context(ManifestIoSnafu { path: &isolated })?;
    Ok(isolated)
}

pub fn bind_dependencies(definition: &mut Value, manifest: &Value) -> Result<(), TitleBuildError> {
    for dependency in definition["dependencies"]
        .as_object_mut()
        .expect("workflow declares its providers")
        .values_mut()
    {
        let package = dependency["package"]
            .as_str()
            .expect("provider declares its package");
        if manifest["name"].as_str() == Some(package) {
            let version = manifest["version"]
                .as_str()
                .filter(|version| !version.is_empty())
                .context(VersionUnavailableSnafu { package })?;
            *dependency = json!({
                "package": package,
                "version": format!("={version}"),
                "features": [],
                "default-features": true
            });
            continue;
        }
        let provider = manifest["dependencies"]
            .as_array()
            .expect("Cargo package dependencies")
            .iter()
            .find(|provider| {
                provider["name"] == package
                    && provider["kind"].is_null()
                    && provider["target"].is_null()
                    && provider["optional"] == false
            })
            .context(MissingProviderSnafu { package })?;
        let version = provider["req"]
            .as_str()
            .filter(|version| *version != "*")
            .context(VersionUnavailableSnafu { package })?;
        ensure!(
            provider["source"].is_null()
                || provider["source"]
                    .as_str()
                    .is_some_and(|source| source.starts_with("registry+")),
            VersionUnavailableSnafu { package }
        );
        // Local Cargo paths cannot survive distribution of the compiled host.
        *dependency = json!({
            "package": package,
            "version": version,
            "features": provider["features"],
            "default-features": provider["uses_default_features"]
        });
    }
    Ok(())
}
