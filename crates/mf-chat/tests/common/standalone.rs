use super::tool_values::crates_dir;
use mf_compiler::{
    CompileRequest, RunnerOptions, SupportPackages, WorkflowDefinition,
    compile_project_with_options,
};
use std::{
    fs,
    path::{Path, PathBuf},
};

pub fn compile_source_free(
    definition: &WorkflowDefinition,
    root: &Path,
    options: RunnerOptions,
) -> PathBuf {
    let source = root.join("flow.json");
    let build = root.join("build");
    let executable = root.join("runner");
    fs::write(&source, serde_json::to_vec(definition).unwrap()).unwrap();
    compile_project_with_options(
        &CompileRequest {
            definition: &source,
            output: &executable,
            locked: false,
            build_dir: Some(&build),
            support: &SupportPackages::Local {
                crates_dir: crates_dir(),
            },
        },
        &options,
    )
    .unwrap();
    fs::remove_file(source).unwrap();
    fs::remove_dir_all(build).unwrap();
    executable
}
