#[path = "build/title.rs"]
mod title;

use std::{env, fs, path::Path, process::Command};

fn cargo_manifest_output(
    command: &str,
    manifest: &Path,
    arguments: &[&str],
) -> Result<Vec<u8>, Box<dyn std::error::Error>> {
    let output = Command::new(env::var_os("CARGO").unwrap_or_else(|| "cargo".into()))
        .arg(command)
        .arg("--manifest-path")
        .arg(manifest)
        .args(arguments)
        .output()?;
    snafu::ensure!(
        output.status.success(),
        title::CargoManifestSnafu {
            command,
            status: output.status,
            stderr: String::from_utf8_lossy(&output.stderr)
        }
    );
    Ok(output.stdout)
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    println!("cargo:rerun-if-changed=migrations");
    let manifest = Path::new(&env::var("CARGO_MANIFEST_DIR")?).join("Cargo.toml");
    println!("cargo:rerun-if-changed={}", manifest.display());
    let out = std::path::PathBuf::from(env::var("OUT_DIR")?);
    let metadata_manifest = title::metadata_manifest(&manifest, &out)?;
    let package = serde_json::from_slice(&cargo_manifest_output(
        "read-manifest",
        &metadata_manifest,
        &[],
    )?)?;
    if metadata_manifest == manifest {
        let workspace: serde_json::Value = serde_json::from_slice(&cargo_manifest_output(
            "locate-project",
            &manifest,
            &["--workspace"],
        )?)?;
        println!(
            "cargo:rerun-if-changed={}",
            workspace["root"]
                .as_str()
                .expect("Cargo workspace manifest")
        );
    }
    for workflow in [
        "agent.json",
        "agent-request.json",
        "agent-turn.json",
        "reviewed-agent.json",
        "reviewed-tool-uses.json",
        "terminal-agent.json",
        "terminal-tool-catalog.json",
        "terminal-tool-dispatch.json",
        "tool-auto-review.json",
        "tool-catalog.json",
        "tool-uses.json",
        "title.json",
        "conversation.json",
        "compact.json",
        "compact-budget.json",
        "compact-run.json",
        "compact-plan.json",
        "compact-summarize.json",
    ] {
        let source = Path::new("workflows").join(workflow);
        println!("cargo:rerun-if-changed={}", source.display());
        let mut definition = serde_json::from_slice(&fs::read(&source)?)?;
        title::bind_dependencies(&mut definition, &package)?;
        fs::write(out.join(workflow), serde_json::to_vec(&definition)?)?;
    }
    mf_compiler::embed_workflows(&[mf_compiler::EmbedRequest::new(
        "conversation",
        "workflows/conversation.json",
    )])?;
    Ok(())
}
