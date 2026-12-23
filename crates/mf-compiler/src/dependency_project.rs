use crate::CompiledWorkflow;
use snafu::{OptionExt, ResultExt, Snafu};
use std::{
    fs, io,
    path::{Path, PathBuf},
};

#[derive(Clone, Debug)]
pub enum SupportPackages {
    Registry,
    Local { crates_dir: PathBuf },
}

/// Distribution mode selected by `mf compile`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CompileMode {
    /// Traditional single self-contained native binary statically linking all node providers.
    #[default]
    Static,
    /// Lightweight Thin Runner (inlining `mfn-core`) paired with pre-compiled reusable Node Actors.
    Actor,
}

/// Callback registering inlined `mfn-core` nodes into a [`mf_runtime::NodeRegistry`].
pub type CoreRegistryFn =
    fn(&mut mf_runtime::NodeRegistry) -> Result<(), mf_runtime::NodeRegistryError>;

#[derive(Clone, Debug, Default)]
pub struct ActorCompileOptions {
    /// Copy required Node Actor binaries into `<output>.actors/` alongside the Thin Runner.
    pub bundle_actors: bool,
    /// Optional explicit Node Actor cache directory.
    pub actor_cache_dir: Option<PathBuf>,
    /// Optional explicit shared Thin Runner build cache directory.
    pub thin_runner_cache_dir: Option<PathBuf>,
    /// Optional registration callback for inlined `mfn-core` nodes during actor-mode compilation.
    ///
    /// Keeping core provider registration caller-supplied ensures `mf-compiler` links no node
    /// provider crates into `NodeRegistry::from_inventory()`, even under `--all-features`.
    pub register_core: Option<CoreRegistryFn>,
}

#[derive(Clone, Copy, Debug)]
pub struct RunnerOptions {
    pub telemetry: bool,
}

impl Default for RunnerOptions {
    fn default() -> Self {
        Self { telemetry: true }
    }
}

#[derive(Debug, Snafu)]
pub enum DependencyProjectError {
    #[snafu(display(
        "generated project directory {path:?} must not be a symbolic link; use a fresh build directory"
    ))]
    LinkedDirectory { path: PathBuf },
    #[snafu(display("could not synchronize generated file: {source}"))]
    State { source: crate::StateError },
    #[snafu(display("invalid dependency {alias}: {message}"))]
    Dependency { alias: String, message: String },
    #[snafu(display("invalid dependency {alias}: {source}"))]
    DependencyValidation {
        alias: String,
        source: mf_runtime::NodeDependencyError,
    },
    #[snafu(display("could not generate runner code: {source}"))]
    Plan { source: crate::PlanError },
    #[snafu(display("could not encode definition resources: {source}"))]
    Sources { source: serde_json::Error },
    #[snafu(display("could not write generated project at {path:?}: {source}"))]
    Write { path: PathBuf, source: io::Error },
}

const BUILD: &str = r#"
include!("workflow-plan.rs");

fn main() {
    println!("cargo:rerun-if-changed=workflow-plan.rs");
    println!("cargo:rerun-if-changed=workflow-sources.json");
    println!("cargo:rustc-check-cfg=cfg(mf_streaming)");
    if let Err(error) = generate() {
        eprintln!("{error}");
        std::process::exit(1);
    }
}

fn generate() -> Result<(), Box<dyn std::error::Error>> {
    let registry = mf_runtime::NodeRegistry::from_inventory()?;
    let artifacts = compiled_workflow()?.generate_artifacts(&registry, mf_compiler::CodegenOptions::default())?;
    let mut manifest = artifacts.manifest;
    if manifest.definition.execution.is_some() {
        println!("cargo:rustc-cfg=mf_streaming");
    }
    let output = std::path::PathBuf::from(std::env::var_os("OUT_DIR").expect("Cargo output directory"));
    std::fs::write(output.join("workflow.rs"), artifacts.rust_source)?;
    let (entry, sources): (String, std::collections::BTreeMap<String, String>) =
        serde_json::from_str(include_str!("workflow-sources.json"))?;
    manifest.definition = mf_runtime::WorkflowDefinition::from_json(
        sources.get(&entry).ok_or("missing root definition resource")?,
    )?;
    manifest.entry = entry;
    manifest.sources = sources;
    std::fs::write(output.join("workflow-manifest.bin"), manifest.to_bytes()?)?;
    std::fs::write(output.join("typed-fast-paths.json"), serde_json::to_vec_pretty(&artifacts.typed_plan)?)?;
    Ok(())
}
"#;

const MAIN: &str = r#"mod workflow;

#[cfg_attr(target_os = "linux", unsafe(link_section = ".mf_manifest"))]
#[cfg_attr(target_os = "macos", unsafe(link_section = "__DATA,__mf_manifest"))]
static WORKFLOW_MANIFEST: [u8; include_bytes!(concat!(env!("OUT_DIR"), "/workflow-manifest.bin")).len()] =
    *include_bytes!(concat!(env!("OUT_DIR"), "/workflow-manifest.bin"));

fn workflow_manifest() -> Result<mf_runtime::WorkflowManifest, mf_runtime::WorkflowManifestError> {
    mf_runtime::WorkflowManifest::from_bytes(&WORKFLOW_MANIFEST)
}

fn main() -> std::process::ExitCode {
    #[cfg(unix)]
    let mut signals = match mf_runtime::RunnerSignals::new() {
        Ok(signals) => signals,
        Err(error) => {
            eprintln!("{error}");
            return std::process::ExitCode::FAILURE;
        }
    };
    let result = run(#[cfg(unix)] &mut signals);
    let code = match result {
        Ok(code) => code,
        Err(error) => {
            if let Some(mf_runtime::RunnerArgumentError::Cli { source }) = error.downcast_ref() {
                let _ = source.print();
                std::process::ExitCode::from(source.exit_code() as u8)
            } else {
                eprintln!("{error}");
                std::process::ExitCode::FAILURE
            }
        }
    };
    #[cfg(unix)]
    let code = signals.exit_code().unwrap_or(code);
    code
}

fn run(#[cfg(unix)] signals: &mut mf_runtime::RunnerSignals) -> Result<std::process::ExitCode, Box<dyn std::error::Error>> {
    let descriptor = workflow_manifest()?.descriptor;
    let targets = descriptor.node_targets;
    let schema = workflow::compiled_input_schema();
    let command = mf_runtime::RunnerCommand::parse(std::env::args_os().skip(1), &schema, &targets)?;
    let cancellation = mf_runtime::StreamCancellation::default();
    #[cfg(unix)]
    signals.bind(cancellation.clone())?;
    let mut stdio = mf_runtime::RunnerStdio::claim()?;
    let isolated = Default::default();
    let sites = if command.isolated() { &isolated } else { &descriptor.callbacks };
    #[cfg(unix)]
    let (callbacks, inputs) = stdio.attach_host(sites, &cancellation)?;
    #[cfg(not(unix))]
    let (callbacks, inputs) = Default::default();
    let result = (|| -> Result<(), Box<dyn std::error::Error>> {
        let invocation = command.resolve_with_inputs(inputs)?;
        let mut registry = mf_runtime::NodeRegistry::from_inventory()?;
        registry.bind_callbacks(sites, &[], &callbacks)?;
        // A workflow failure may cancel its workers without losing the transport needed to report it.
        let execution = cancellation.child();
        if let Some(id) = invocation.node.as_deref() {
            let target = mf_runtime::NodeTarget::find(&targets, id)?;
            return execute_selected(target, invocation.inputs, invocation.context, invocation.verbose, registry, &stdio, execution);
        }
        #[cfg(mf_streaming)]
        { execute_stream(invocation.inputs, invocation.verbose, registry, &stdio, execution) }
        #[cfg(not(mf_streaming))]
        {
            let outputs = execute(invocation.inputs, invocation.verbose, &registry, &execution, &stdio)?;
            Ok(stdio.write_output(outputs, &execution)?)
        }
    })();
    let code = match result {
        Ok(()) => std::process::ExitCode::SUCCESS,
        Err(error) if cancellation.failure().is_some() => return Err(error),
        Err(error) => {
            stdio.diagnostic(mf_runtime::DiagnosticLevel::Error, format_args!("{error}"))?;
            std::process::ExitCode::FAILURE
        }
    };
    stdio.finish()?;
    Ok(code)
}

struct RunnerObservation<'a> {
    stdio: &'a mf_runtime::RunnerStdio,
    #[cfg(feature = "telemetry")]
    providers: Option<mf_telemetry::otlp::TelemetryProviders>,
}

impl<'a> RunnerObservation<'a> {
    fn new(stdio: &'a mf_runtime::RunnerStdio) -> Self {
        #[cfg(feature = "telemetry")]
        let providers = match mf_telemetry::otlp::TelemetryProviders::from_env() {
            Ok(providers) => providers,
            Err(error) => { stdio.warn(format_args!("telemetry export unavailable: {error}")); None }
        };
        Self { stdio, #[cfg(feature = "telemetry")] providers }
    }

    fn observation<T, E: std::fmt::Display>(&self, result: Result<T, E>) -> Option<T> {
        match result {
            Ok(observation) => Some(observation),
            Err(error) => { self.stdio.warn(format_args!("telemetry observation unavailable: {error}")); None }
        }
    }

    fn observer(&self, verbose: u8) -> Option<mf_telemetry::observation::Observer> {
        #[cfg(feature = "telemetry")]
        if let Some(providers) = &self.providers { return Some(providers.observer_with_verbosity(verbose)); }
        (verbose > 0).then(|| mf_telemetry::observation::Observer::stderr(verbose))
    }
}

impl Drop for RunnerObservation<'_> {
    fn drop(&mut self) {
        #[cfg(feature = "telemetry")]
        if let Some(providers) = self.providers.take() {
            for error in providers.shutdown() { self.stdio.warn(format_args!("telemetry export incomplete: {error}")); }
        }
    }
}

fn execute_selected(
    target: &mf_runtime::NodeTarget,
    inputs: mf_runtime::WorkflowArguments,
    context: mf_runtime::WorkflowArguments,
    verbose: u8,
    registry: mf_runtime::NodeRegistry,
    stdio: &mf_runtime::RunnerStdio,
    cancellation: mf_runtime::StreamCancellation,
) -> Result<(), Box<dyn std::error::Error>> {
    let telemetry = RunnerObservation::new(stdio);
    let observer = telemetry.observer(verbose);
    let run_id = run_id(stdio);
    let observation = observer.and_then(|observer| telemetry.observation(target.start_observation(&observer, run_id)));
    #[cfg(feature = "telemetry")]
    let snapshots = if capture_requested() {
        match snapshot_recorder_for_id(target.description.workflow_id.clone(), run_id) {
            Ok(recorder) => Some(recorder),
            Err(error) => { stdio.warn(format_args!("data history unavailable: {error}")); None }
        }
    } else { None };
    #[cfg(not(feature = "telemetry"))]
    let snapshots: Option<SnapshotExport> = {
        if capture_requested() { stdio.warn(format_args!("data history unavailable: recompile the runner without --no-telemetry")); }
        None
    };
    let result = mf_runtime::ExecutionContext::run(observation, |state| -> Result<(), Box<dyn std::error::Error>> {
        state.set_cancellation(cancellation.clone());
        state.set_portals(stdio.portals().clone());
        if let Some(snapshots) = &snapshots { state.set_snapshot_recorder(snapshots.recorder()); }
        #[cfg(mf_streaming)]
        let outputs = {
            let prepared = workflow::prepare_stream(&registry).inspect_err(|error| {
                if let Some(observation) = state.observation_mut() { observation.preparation_failed_unattributed(error.to_string()); }
            })?;
            workflow_manifest()?.validate_prepared_schema(prepared.plan().input_schema())?;
            let task = target.bind_stream(&prepared, workflow::compiled_node_index(&target.id)?)?;
            mf_runtime::FlowRuntime::default().execute_target_in_context(&task, state, inputs, context)?
        };
        #[cfg(not(mf_streaming))]
        let outputs = {
            let flow = workflow::prepare_workflow(&registry, state.observation_mut())?;
            workflow_manifest()?.validate_prepared_schema(flow.input_schema())?;
            let task = target.bind_flow(&flow, workflow::compiled_node_index(&target.id)?)?;
            mf_runtime::FlowRuntime::default().execute_target_in_context(&task, state, inputs, context)?
        };
        stdio.write_output(outputs, &cancellation).inspect_err(|error| {
            if let Some(observation) = state.observation_mut() { observation.output_selection_failed(error.to_string()); }
        })?;
        Ok(())
    });
    if let Some(snapshots) = snapshots {
        snapshots.finish();
        snapshots.report_diagnostic(stdio);
    }
    result
}

#[cfg(mf_streaming)]
fn execute_stream(arguments: mf_runtime::WorkflowArguments, verbose: u8, registry: mf_runtime::NodeRegistry, stdio: &mf_runtime::RunnerStdio, cancellation: mf_runtime::StreamCancellation) -> Result<(), Box<dyn std::error::Error>> {
    let telemetry = RunnerObservation::new(stdio);
    let observer = telemetry.observer(verbose);
    let run_id = run_id(stdio);
    let observation = observer.and_then(|observer| {
        let setup = (|| -> Result<_, Box<dyn std::error::Error>> {
            Ok(observer.start_stream(workflow_manifest()?.description()?, run_id)?)
        })();
        telemetry.observation(setup)
    });
    #[cfg(feature = "telemetry")]
    let snapshots = if capture_requested() {
        let setup = (|| -> Result<_, Box<dyn std::error::Error>> {
            snapshot_recorder_for_id(workflow_manifest()?.workflow_id()?, run_id)
        })();
        match setup {
            Ok(recording) => Some(recording),
            Err(error) => { stdio.warn(format_args!("data capture unavailable: {error}")); None }
        }
    } else { None };
    #[cfg(not(feature = "telemetry"))]
    let snapshots: Option<SnapshotExport> = {
        if capture_requested() { stdio.warn(format_args!("data capture unavailable: telemetry-enabled build required")); }
        None
    };
    let result = (|| -> Result<(), Box<dyn std::error::Error>> {
        let _context = observation.as_ref().map(mf_runtime::StreamObservation::enter);
        let prepared = workflow::prepare_stream(&registry).inspect_err(|error| {
            if let Some(observation) = &observation { observation.preparation_failed(error.to_string()); }
        })?;
        workflow_manifest()?.validate_prepared_schema(prepared.plan().input_schema())?;
        prepared.plan().input_schema().validate(&arguments)?;
        let instance = mf_runtime::FlowRuntime::default().start_stream(prepared, mf_runtime::StreamOptions { observation: observation.clone(), snapshots: snapshots.as_ref().map(SnapshotExport::recorder), arguments, portals: stdio.portals().clone(), cancellation, ..Default::default() })?;
        stdio.run(instance)?;
        Ok(())
    })();
    if let (Err(error), Some(observation)) = (&result, &observation) { observation.preparation_failed(error.to_string()); }
    if let Some(snapshots) = snapshots {
        snapshots.finish();
        snapshots.report_diagnostic(stdio);
    }
    result
}

fn run_id(stdio: &mf_runtime::RunnerStdio) -> mf_telemetry::identity::RunId {
    match std::env::var("MF_RUN_ID") {
        Ok(value) => match mf_telemetry::identity::RunId::try_from(value) {
            Ok(id) => id,
            Err(error) => {
                stdio.warn(format_args!("invalid MF_RUN_ID: {error}; using a new run ID"));
                mf_telemetry::identity::RunId::new()
            }
        },
        Err(std::env::VarError::NotPresent) => mf_telemetry::identity::RunId::new(),
        Err(error) => {
            stdio.warn(format_args!("invalid MF_RUN_ID: {error}; using a new run ID"));
            mf_telemetry::identity::RunId::new()
        }
    }
}

fn capture_requested() -> bool {
    std::env::var(mf_telemetry::SNAPSHOT_CAPTURE_ENV).is_ok_and(|value| value == "1")
}

#[cfg(not(mf_streaming))]
fn execute(arguments: mf_runtime::WorkflowArguments, verbose: u8, registry: &mf_runtime::NodeRegistry, cancellation: &mf_runtime::StreamCancellation, stdio: &mf_runtime::RunnerStdio) -> Result<mf_runtime::FlowOutputs, Box<dyn std::error::Error>> {
    let telemetry = RunnerObservation::new(stdio);
    let observer = telemetry.observer(verbose);
    let Some(observer) = observer else {
        if capture_requested() {
            #[cfg(feature = "telemetry")]
            stdio.warn(format_args!("data history unavailable: configure an OTLP logs endpoint"));
            #[cfg(not(feature = "telemetry"))]
            stdio.warn(format_args!("data history unavailable: recompile the runner without --no-telemetry"));
        }
        return execute_workflow(None, None, arguments, registry, cancellation, stdio);
    };
    let description = workflow_manifest()?.description()?;
    #[cfg(feature = "telemetry")]
    let workflow_id = description.workflow_id.clone();
    let run_id = run_id(stdio);
    let observation = telemetry.observation(observer.start_with_description(description, run_id));
    #[cfg(feature = "telemetry")]
    let snapshots = if capture_requested() {
        if telemetry.providers.is_some() {
            match snapshot_recorder_for_id(workflow_id, run_id) {
                Ok(recorder) => Some(recorder),
                Err(error) => { stdio.warn(format_args!("data history unavailable: {error}")); None }
            }
        } else {
            stdio.warn(format_args!("data history unavailable: configure an OTLP logs endpoint"));
            None
        }
    } else { None };
    #[cfg(not(feature = "telemetry"))]
    let snapshots = {
        if capture_requested() { stdio.warn(format_args!("data history unavailable: recompile the runner without --no-telemetry")); }
        None
    };
    execute_workflow(observation, snapshots, arguments, registry, cancellation, stdio)
}

struct SnapshotExport(mf_telemetry::capture::SnapshotPublisher);

impl SnapshotExport {
    fn recorder(&self) -> mf_runtime::SnapshotRecorder {
        let publisher = self.0.clone();
        mf_runtime::SnapshotRecorder::new(move |event| publisher.record(event))
    }
    fn finish(&self) { self.0.finish(); }
    fn report_diagnostic(&self, stdio: &mf_runtime::RunnerStdio) {
        if let Some(error) = self.0.diagnostic() {
            stdio.warn(format_args!("data history incomplete: {error}"));
        }
    }
}

#[cfg(feature = "telemetry")]
fn snapshot_recorder_for_id(workflow_id: mf_telemetry::identity::WorkflowId, run_id: mf_telemetry::identity::RunId) -> Result<SnapshotExport, Box<dyn std::error::Error>> {
    let mut exporter = mf_telemetry::otlp::SnapshotExporter::from_env(workflow_id, run_id)?;
    Ok(SnapshotExport(mf_telemetry::capture::SnapshotPublisher::new(move |record| {
        let complete = record["record"] == "end";
        exporter.emit(record)?;
        if complete { exporter.finish()?; }
        Ok(())
    })?))
}

#[cfg(not(mf_streaming))]
fn execute_workflow(observation: Option<mf_runtime::RunObservation>, snapshots: Option<SnapshotExport>, arguments: mf_runtime::WorkflowArguments, registry: &mf_runtime::NodeRegistry, cancellation: &mf_runtime::StreamCancellation, stdio: &mf_runtime::RunnerStdio) -> Result<mf_runtime::FlowOutputs, Box<dyn std::error::Error>> {
    let result = mf_runtime::ExecutionContext::run(observation, |state| -> Result<_, Box<dyn std::error::Error>> {
        state.set_cancellation(cancellation.clone());
        state.set_workflow_arguments(arguments);
        state.set_portals(stdio.portals().clone());
        if let Some(snapshots) = &snapshots { state.set_snapshot_recorder(snapshots.recorder()); }
        let flow = workflow::prepare_workflow(registry, state.observation_mut())?;
        workflow_manifest()?.validate_prepared_schema(flow.input_schema())?;
        Ok(mf_runtime::FlowRuntime::default().execute_in_context(&flow, state)?)
    });
    if let Some(snapshots) = snapshots {
        snapshots.finish();
        snapshots.report_diagnostic(stdio);
    }
    result
}
"#;

fn quoted(value: &str) -> String {
    serde_json::to_string(value).expect("strings serialize to JSON")
}

fn path_string(path: &Path) -> Result<String, DependencyProjectError> {
    let path = fs::canonicalize(path).context(WriteSnafu {
        path: path.to_owned(),
    })?;
    path.to_str()
        .map(str::to_owned)
        .with_context(|| DependencySnafu {
            alias: "path",
            message: "path is not UTF-8",
        })
}

pub fn write_dependency_project(
    project: &Path,
    plan: &CompiledWorkflow,
    support: &SupportPackages,
) -> Result<(), DependencyProjectError> {
    write_dependency_project_with_options(project, plan, support, &RunnerOptions::default())
}

pub fn write_dependency_project_with_options(
    project: &Path,
    plan: &CompiledWorkflow,
    support: &SupportPackages,
    options: &RunnerOptions,
) -> Result<(), DependencyProjectError> {
    let sources = serde_json::to_string(&(
        "workflow.json",
        std::collections::BTreeMap::from([(
            "workflow.json",
            serde_json::to_string(&plan.graph.definition).context(SourcesSnafu)?,
        )]),
    ))
    .context(SourcesSnafu)?;
    write_dependency_project_with_resources(project, plan, support, options, &sources)
}

pub fn write_dependency_project_with_resources(
    project: &Path,
    plan: &CompiledWorkflow,
    support: &SupportPackages,
    options: &RunnerOptions,
    sources: &str,
) -> Result<(), DependencyProjectError> {
    let plan_source = plan.generate_plan_source().context(PlanSnafu)?;
    let (manifest, imports) = project_manifest(&plan.graph.definition, support, options, false)?;
    let build = format!("{imports}{BUILD}");
    let main = format!("{imports}{MAIN}");
    write_project_files(
        project,
        &[
            ("Cargo.toml", &manifest),
            ("src/main.rs", &main),
            ("build.rs", &build),
            (
                "src/workflow.rs",
                "include!(concat!(env!(\"OUT_DIR\"), \"/workflow.rs\"));\n",
            ),
            ("workflow-plan.rs", &plan_source),
            ("workflow-sources.json", sources),
        ],
    )
}

fn project_manifest(
    definition: &crate::WorkflowDefinition,
    support: &SupportPackages,
    options: &RunnerOptions,
    compiler_runtime: bool,
) -> Result<(String, String), DependencyProjectError> {
    let mut features = Vec::new();
    if options.telemetry {
        features.push("\"telemetry\"");
    }
    let default_features = features.join(", ");
    let mut manifest = format!(
        "[package]\nname = \"mf-generated-workflow\"\nversion = \"0.1.0\"\nedition = \"2024\"\n\n[workspace]\n\n[features]\ndefault = [{default_features}]\ntelemetry = [\"mf-telemetry/otlp\"]\n\n[dependencies]\nserde_json = \"1.0.151\"\nsnafu = \"0.9.2\"\n"
    );
    let mut build_dependencies = String::from("\n[build-dependencies]\nserde_json = \"1.0.151\"\n");
    for package in ["mf-runtime", "mf-compiler", "mf-telemetry"] {
        let source = match support {
            SupportPackages::Registry => format!(
                "version = {}",
                quoted(&format!("^{}", env!("CARGO_PKG_VERSION")))
            ),
            SupportPackages::Local { crates_dir } => format!(
                "path = {}",
                quoted(&path_string(&crates_dir.join(package))?)
            ),
        };
        if package != "mf-compiler" || compiler_runtime {
            manifest.push_str(&format!(
                "{package} = {{ {source}, default-features = false }}\n"
            ));
        }
        if package == "mf-compiler" {
            build_dependencies.push_str(&format!(
                "{package} = {{ {source}, default-features = false, features = [\"codegen\"] }}\n"
            ));
        } else if package == "mf-runtime" {
            build_dependencies.push_str(&format!(
                "{package} = {{ {source}, default-features = false }}\n"
            ));
        }
    }
    let mut imports = String::new();
    for (index, (alias, dependency)) in definition.dependencies.iter().enumerate() {
        dependency
            .validate()
            .context(DependencyValidationSnafu { alias })?;
        let name = format!("node_{index}");
        imports.push_str(&format!("extern crate {name} as _;\n"));
        let mut fields = vec![format!("package = {}", quoted(&dependency.package))];
        if let Some(version) = &dependency.version {
            fields.push(format!("version = {}", quoted(version)));
        }
        if let Some(git) = &dependency.git {
            fields.push(format!("git = {}", quoted(git)));
        }
        if let Some(rev) = &dependency.rev {
            fields.push(format!("rev = {}", quoted(rev)));
        }
        if let Some(path) = &dependency.path {
            fields.push(format!("path = {}", quoted(&path_string(path)?)));
        }
        fields.push(format!(
            "default-features = {}",
            dependency.default_features
        ));
        let features: Vec<_> = dependency.features.iter().map(|f| quoted(f)).collect();
        fields.push(format!("features = [{}]", features.join(", ")));
        manifest.push_str(&format!("{name} = {{ {} }}\n", fields.join(", ")));
        build_dependencies.push_str(&format!("{name} = {{ {} }}\n", fields.join(", ")));
    }
    let dependencies_offset = manifest
        .find("\n[dependencies]\n")
        .expect("generated dependency section");
    manifest.insert_str(dependencies_offset, &build_dependencies);
    Ok((manifest, imports))
}

/// A provider-linked metadata probe. It never constructs or executes a node.
/// Its caller must place it in a fresh temporary directory, not the user's cache.
pub fn write_resolution_project(
    project: &Path,
    definition: &crate::WorkflowDefinition,
    support: &SupportPackages,
    options: &RunnerOptions,
) -> Result<(), DependencyProjectError> {
    let (manifest, imports) = project_manifest(definition, support, options, true)?;
    let main = format!(
        "{imports}{}",
        r#"
fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut args = std::env::args_os().skip(1);
    let source = std::path::PathBuf::from(args.next().ok_or("missing authored definition")?);
    let output = std::path::PathBuf::from(args.next().ok_or("missing discovery output")?);
    let (catalog, selected_packages) = if let Some(path) = args.next() {
        serde_json::from_slice(&std::fs::read(path)?)?
    } else {
        (std::collections::BTreeMap::new(), std::collections::BTreeSet::new())
    };
    let registry = mf_runtime::NodeRegistry::from_inventory()?;
    let bytes = if args.next().as_deref() == Some(std::ffi::OsStr::new("resolve")) {
        let resolved = mf_compiler::FlowDiscovery::resolve_with_builtin_catalog(
            &source, &registry, catalog, selected_packages,
        )?;
        serde_json::to_vec(&resolved)?
    } else {
        let discovery = mf_compiler::FlowDiscovery::load_with_builtin_catalog(
            &source, &registry, catalog, selected_packages,
        )?;
        serde_json::to_vec(&discovery)?
    };
    std::fs::write(output, bytes)?;
    Ok(())
}
"#
    );
    write_project_files(
        project,
        &[("Cargo.toml", &manifest), ("src/main.rs", &main)],
    )
}

/// Generates a standalone Node Actor host Cargo project wrapping one provider dependency crate.
pub fn write_actor_host_project(
    project: &Path,
    alias: &str,
    dependency: &crate::NodeDependency,
    support: &SupportPackages,
) -> Result<(), DependencyProjectError> {
    dependency
        .validate()
        .context(DependencyValidationSnafu { alias })?;
    let runtime_source = match support {
        SupportPackages::Registry => format!(
            "version = {}",
            quoted(&format!("^{}", env!("CARGO_PKG_VERSION")))
        ),
        SupportPackages::Local { crates_dir } => format!(
            "path = {}",
            quoted(&path_string(&crates_dir.join("mf-runtime"))?)
        ),
    };
    let mut fields = vec![format!("package = {}", quoted(&dependency.package))];
    if let Some(version) = &dependency.version {
        fields.push(format!("version = {}", quoted(version)));
    }
    if let Some(git) = &dependency.git {
        fields.push(format!("git = {}", quoted(git)));
    }
    if let Some(rev) = &dependency.rev {
        fields.push(format!("rev = {}", quoted(rev)));
    }
    if let Some(path) = &dependency.path {
        fields.push(format!("path = {}", quoted(&path_string(path)?)));
    }
    fields.push(format!(
        "default-features = {}",
        dependency.default_features
    ));
    let features: Vec<_> = dependency.features.iter().map(|f| quoted(f)).collect();
    fields.push(format!("features = [{}]", features.join(", ")));

    let bin_name = format!("mf-actor-{}", dependency.package);
    let manifest = format!(
        "[package]\nname = {}\nversion = \"0.1.0\"\nedition = \"2024\"\n\n[workspace]\n\n[dependencies]\nmf-runtime = {{ {runtime_source}, default-features = false }}\nnode_0 = {{ {} }}\n",
        quoted(&bin_name),
        fields.join(", "),
    );
    let main = "extern crate node_0 as _;\n\nfn main() -> std::process::ExitCode {\n    #[cfg(unix)]\n    {\n        mf_runtime::actor::host::main()\n    }\n    #[cfg(not(unix))]\n    {\n        eprintln!(\"Node Actor host requires Linux or macOS\");\n        std::process::ExitCode::FAILURE\n    }\n}\n";
    write_project_files(project, &[("Cargo.toml", &manifest), ("src/main.rs", main)])
}

/// Generates a zero-`build.rs` Thin Runner project whose Cargo dependencies are fixed across all
/// Actor-mode workflows, allowing a single shared Cargo target cache.
pub fn write_thin_runner_project(
    project: &Path,
    workflow_rust_source: &str,
    manifest_bytes: &[u8],
    streaming: bool,
    include_core: bool,
    support: &SupportPackages,
    options: &RunnerOptions,
) -> Result<(), DependencyProjectError> {
    let mut features = Vec::new();
    if options.telemetry {
        features.push("\"telemetry\"");
    }
    let default_features = features.join(", ");
    let mut cargo_toml = format!(
        "[package]\nname = \"mf-generated-workflow\"\nversion = \"0.1.0\"\nedition = \"2024\"\n\n[workspace]\n\n[features]\ndefault = [{default_features}]\ntelemetry = [\"mf-telemetry/otlp\"]\n\n[dependencies]\nserde_json = \"1.0.151\"\nsnafu = \"0.9.2\"\n"
    );
    for (package, rel_path) in [
        ("mf-runtime", "mf-runtime"),
        ("mfn-core", "builtin-nodes/core"),
        ("mf-telemetry", "mf-telemetry"),
    ] {
        let source = match support {
            SupportPackages::Registry => format!(
                "version = {}",
                quoted(&format!("^{}", env!("CARGO_PKG_VERSION")))
            ),
            SupportPackages::Local { crates_dir } => format!(
                "path = {}",
                quoted(&path_string(&crates_dir.join(rel_path))?)
            ),
        };
        cargo_toml.push_str(&format!(
            "{package} = {{ {source}, default-features = false }}\n"
        ));
    }

    let main = render_thin_runner_main(streaming, include_core);
    write_project_files(
        project,
        &[
            ("Cargo.toml", &cargo_toml),
            ("src/main.rs", &main),
            ("src/workflow.rs", workflow_rust_source),
        ],
    )?;
    crate::state::write_if_changed(&project.join("workflow-manifest.bin"), manifest_bytes)
        .context(StateSnafu)?;
    Ok(())
}

fn render_thin_runner_main(streaming: bool, include_core: bool) -> String {
    let dispatch = if streaming {
        "execute_stream(invocation.inputs, invocation.verbose, registry, &stdio, execution)"
    } else {
        "let outputs = execute(invocation.inputs, invocation.verbose, &registry, &execution, &stdio)?;\n            Ok(stdio.write_output(outputs, &execution)?)"
    };
    let selected_prepare = if streaming {
        r#"let prepared = workflow::prepare_stream(&registry).inspect_err(|error| {
                if let Some(observation) = state.observation_mut() { observation.preparation_failed_unattributed(error.to_string()); }
            })?;
            workflow_manifest()?.validate_prepared_schema(prepared.plan().input_schema())?;
            let task = target.bind_stream(&prepared, workflow::compiled_node_index(&target.id)?)?;
            mf_runtime::FlowRuntime::default().execute_target_in_context(&task, state, inputs, context)?"#
    } else {
        r#"let flow = workflow::prepare_workflow(&registry, state.observation_mut())?;
            workflow_manifest()?.validate_prepared_schema(flow.input_schema())?;
            let task = target.bind_flow(&flow, workflow::compiled_node_index(&target.id)?)?;
            mf_runtime::FlowRuntime::default().execute_target_in_context(&task, state, inputs, context)?"#
    };
    let mode_fn = if streaming {
        r#"
fn execute_stream(arguments: mf_runtime::WorkflowArguments, verbose: u8, registry: mf_runtime::NodeRegistry, stdio: &mf_runtime::RunnerStdio, cancellation: mf_runtime::StreamCancellation) -> Result<(), Box<dyn std::error::Error>> {
    let telemetry = RunnerObservation::new(stdio);
    let observer = telemetry.observer(verbose);
    let run_id = run_id(stdio);
    let observation = observer.and_then(|observer| {
        let setup = (|| -> Result<_, Box<dyn std::error::Error>> {
            Ok(observer.start_stream(workflow_manifest()?.description()?, run_id)?)
        })();
        telemetry.observation(setup)
    });
    #[cfg(feature = "telemetry")]
    let snapshots = if capture_requested() {
        let setup = (|| -> Result<_, Box<dyn std::error::Error>> {
            snapshot_recorder_for_id(workflow_manifest()?.workflow_id()?, run_id)
        })();
        match setup {
            Ok(recording) => Some(recording),
            Err(error) => { stdio.warn(format_args!("data capture unavailable: {error}")); None }
        }
    } else { None };
    #[cfg(not(feature = "telemetry"))]
    let snapshots: Option<SnapshotExport> = {
        if capture_requested() { stdio.warn(format_args!("data capture unavailable: telemetry-enabled build required")); }
        None
    };
    let result = (|| -> Result<(), Box<dyn std::error::Error>> {
        let _context = observation.as_ref().map(mf_runtime::StreamObservation::enter);
        let prepared = workflow::prepare_stream(&registry).inspect_err(|error| {
            if let Some(observation) = &observation { observation.preparation_failed(error.to_string()); }
        })?;
        workflow_manifest()?.validate_prepared_schema(prepared.plan().input_schema())?;
        prepared.plan().input_schema().validate(&arguments)?;
        let instance = mf_runtime::FlowRuntime::default().start_stream(prepared, mf_runtime::StreamOptions { observation: observation.clone(), snapshots: snapshots.as_ref().map(SnapshotExport::recorder), arguments, portals: stdio.portals().clone(), cancellation, ..Default::default() })?;
        stdio.run(instance)?;
        Ok(())
    })();
    if let (Err(error), Some(observation)) = (&result, &observation) { observation.preparation_failed(error.to_string()); }
    if let Some(snapshots) = snapshots {
        snapshots.finish();
        snapshots.report_diagnostic(stdio);
    }
    result
}
"#
    } else {
        r#"
fn execute(arguments: mf_runtime::WorkflowArguments, verbose: u8, registry: &mf_runtime::NodeRegistry, cancellation: &mf_runtime::StreamCancellation, stdio: &mf_runtime::RunnerStdio) -> Result<mf_runtime::FlowOutputs, Box<dyn std::error::Error>> {
    let telemetry = RunnerObservation::new(stdio);
    let observer = telemetry.observer(verbose);
    let Some(observer) = observer else {
        if capture_requested() {
            #[cfg(feature = "telemetry")]
            stdio.warn(format_args!("data history unavailable: configure an OTLP logs endpoint"));
            #[cfg(not(feature = "telemetry"))]
            stdio.warn(format_args!("data history unavailable: recompile the runner without --no-telemetry"));
        }
        return execute_workflow(None, None, arguments, registry, cancellation, stdio);
    };
    let description = workflow_manifest()?.description()?;
    #[cfg(feature = "telemetry")]
    let workflow_id = description.workflow_id.clone();
    let run_id = run_id(stdio);
    let observation = telemetry.observation(observer.start_with_description(description, run_id));
    #[cfg(feature = "telemetry")]
    let snapshots = if capture_requested() {
        if telemetry.providers.is_some() {
            match snapshot_recorder_for_id(workflow_id, run_id) {
                Ok(recorder) => Some(recorder),
                Err(error) => { stdio.warn(format_args!("data history unavailable: {error}")); None }
            }
        } else {
            stdio.warn(format_args!("data history unavailable: configure an OTLP logs endpoint"));
            None
        }
    } else { None };
    #[cfg(not(feature = "telemetry"))]
    let snapshots = {
        if capture_requested() { stdio.warn(format_args!("data history unavailable: recompile the runner without --no-telemetry")); }
        None
    };
    execute_workflow(observation, snapshots, arguments, registry, cancellation, stdio)
}

fn execute_workflow(observation: Option<mf_runtime::RunObservation>, snapshots: Option<SnapshotExport>, arguments: mf_runtime::WorkflowArguments, registry: &mf_runtime::NodeRegistry, cancellation: &mf_runtime::StreamCancellation, stdio: &mf_runtime::RunnerStdio) -> Result<mf_runtime::FlowOutputs, Box<dyn std::error::Error>> {
    let result = mf_runtime::ExecutionContext::run(observation, |state| -> Result<_, Box<dyn std::error::Error>> {
        state.set_cancellation(cancellation.clone());
        state.set_workflow_arguments(arguments);
        state.set_portals(stdio.portals().clone());
        if let Some(snapshots) = &snapshots { state.set_snapshot_recorder(snapshots.recorder()); }
        let flow = workflow::prepare_workflow(registry, state.observation_mut())?;
        workflow_manifest()?.validate_prepared_schema(flow.input_schema())?;
        Ok(mf_runtime::FlowRuntime::default().execute_in_context(&flow, state)?)
    });
    if let Some(snapshots) = snapshots {
        snapshots.finish();
        snapshots.report_diagnostic(stdio);
    }
    result
}
"#
    };

    format!(
        r#"extern crate mfn_core;
mod workflow;

const INCLUDE_CORE: bool = {include_core};

#[cfg_attr(target_os = "linux", unsafe(link_section = ".mf_manifest"))]
#[cfg_attr(target_os = "macos", unsafe(link_section = "__DATA,__mf_manifest"))]
static WORKFLOW_MANIFEST: [u8; include_bytes!("../workflow-manifest.bin").len()] =
    *include_bytes!("../workflow-manifest.bin");

fn workflow_manifest() -> Result<mf_runtime::WorkflowManifest, mf_runtime::WorkflowManifestError> {{
    mf_runtime::WorkflowManifest::from_bytes(&WORKFLOW_MANIFEST)
}}

fn main() -> std::process::ExitCode {{
    #[cfg(unix)]
    let mut signals = match mf_runtime::RunnerSignals::new() {{
        Ok(signals) => signals,
        Err(error) => {{
            eprintln!("{{error}}");
            return std::process::ExitCode::FAILURE;
        }}
    }};
    let result = run(#[cfg(unix)] &mut signals);
    let code = match result {{
        Ok(code) => code,
        Err(error) => {{
            if let Some(mf_runtime::RunnerArgumentError::Cli {{ source }}) = error.downcast_ref() {{
                let _ = source.print();
                std::process::ExitCode::from(source.exit_code() as u8)
            }} else {{
                eprintln!("{{error}}");
                std::process::ExitCode::FAILURE
            }}
        }}
    }};
    #[cfg(unix)]
    let code = signals.exit_code().unwrap_or(code);
    code
}}

fn run(#[cfg(unix)] signals: &mut mf_runtime::RunnerSignals) -> Result<std::process::ExitCode, Box<dyn std::error::Error>> {{
    let descriptor = workflow_manifest()?.descriptor;
    let targets = descriptor.node_targets;
    let actor_bindings = descriptor.actor_bindings;
    let schema = workflow::compiled_input_schema();
    let command = mf_runtime::RunnerCommand::parse(std::env::args_os().skip(1), &schema, &targets)?;
    let cancellation = mf_runtime::StreamCancellation::default();
    #[cfg(unix)]
    signals.bind(cancellation.clone())?;
    let mut stdio = mf_runtime::RunnerStdio::claim()?;
    let isolated = Default::default();
    let sites = if command.isolated() {{ &isolated }} else {{ &descriptor.callbacks }};
    #[cfg(unix)]
    let (callbacks, inputs) = stdio.attach_host(sites, &cancellation)?;
    #[cfg(not(unix))]
    let (callbacks, inputs) = Default::default();
    let result = (|| -> Result<(), Box<dyn std::error::Error>> {{
        let invocation = command.resolve_with_inputs(inputs)?;
        let mut registry = mf_runtime::NodeRegistry::default();
        if INCLUDE_CORE {{
            mfn_core::register_into(&mut registry)?;
        }}
        #[cfg(unix)]
        let _actor_session = mf_runtime::actor::client::ActorSession::connect_for_runner(
            &actor_bindings,
            &mut registry,
        )?;
        registry.bind_callbacks(sites, &[], &callbacks)?;
        let execution = cancellation.child();
        if let Some(id) = invocation.node.as_deref() {{
            let target = mf_runtime::NodeTarget::find(&targets, id)?;
            return execute_selected(target, invocation.inputs, invocation.context, invocation.verbose, registry, &stdio, execution);
        }}
        {dispatch}
    }})();
    let code = match result {{
        Ok(()) => std::process::ExitCode::SUCCESS,
        Err(error) if cancellation.failure().is_some() => return Err(error),
        Err(error) => {{
            stdio.diagnostic(mf_runtime::DiagnosticLevel::Error, format_args!("{{error}}"))?;
            std::process::ExitCode::FAILURE
        }}
    }};
    stdio.finish()?;
    Ok(code)
}}

struct RunnerObservation<'a> {{
    stdio: &'a mf_runtime::RunnerStdio,
    #[cfg(feature = "telemetry")]
    providers: Option<mf_telemetry::otlp::TelemetryProviders>,
}}

impl<'a> RunnerObservation<'a> {{
    fn new(stdio: &'a mf_runtime::RunnerStdio) -> Self {{
        #[cfg(feature = "telemetry")]
        let providers = match mf_telemetry::otlp::TelemetryProviders::from_env() {{
            Ok(providers) => providers,
            Err(error) => {{ stdio.warn(format_args!("telemetry export unavailable: {{error}}")); None }}
        }};
        Self {{ stdio, #[cfg(feature = "telemetry")] providers }}
    }}

    fn observation<T, E: std::fmt::Display>(&self, result: Result<T, E>) -> Option<T> {{
        match result {{
            Ok(observation) => Some(observation),
            Err(error) => {{ self.stdio.warn(format_args!("telemetry observation unavailable: {{error}}")); None }}
        }}
    }}

    fn observer(&self, verbose: u8) -> Option<mf_telemetry::observation::Observer> {{
        #[cfg(feature = "telemetry")]
        if let Some(providers) = &self.providers {{ return Some(providers.observer_with_verbosity(verbose)); }}
        (verbose > 0).then(|| mf_telemetry::observation::Observer::stderr(verbose))
    }}
}}

impl Drop for RunnerObservation<'_> {{
    fn drop(&mut self) {{
        #[cfg(feature = "telemetry")]
        if let Some(providers) = self.providers.take() {{
            for error in providers.shutdown() {{ self.stdio.warn(format_args!("telemetry export incomplete: {{error}}")); }}
        }}
    }}
}}

fn execute_selected(
    target: &mf_runtime::NodeTarget,
    inputs: mf_runtime::WorkflowArguments,
    context: mf_runtime::WorkflowArguments,
    verbose: u8,
    registry: mf_runtime::NodeRegistry,
    stdio: &mf_runtime::RunnerStdio,
    cancellation: mf_runtime::StreamCancellation,
) -> Result<(), Box<dyn std::error::Error>> {{
    let telemetry = RunnerObservation::new(stdio);
    let observer = telemetry.observer(verbose);
    let run_id = run_id(stdio);
    let observation = observer.and_then(|observer| telemetry.observation(target.start_observation(&observer, run_id)));
    #[cfg(feature = "telemetry")]
    let snapshots = if capture_requested() {{
        match snapshot_recorder_for_id(target.description.workflow_id.clone(), run_id) {{
            Ok(recorder) => Some(recorder),
            Err(error) => {{ stdio.warn(format_args!("data history unavailable: {{error}}")); None }}
        }}
    }} else {{ None }};
    #[cfg(not(feature = "telemetry"))]
    let snapshots: Option<SnapshotExport> = {{
        if capture_requested() {{ stdio.warn(format_args!("data history unavailable: recompile the runner without --no-telemetry")); }}
        None
    }};
    let result = mf_runtime::ExecutionContext::run(observation, |state| -> Result<(), Box<dyn std::error::Error>> {{
        state.set_cancellation(cancellation.clone());
        state.set_portals(stdio.portals().clone());
        if let Some(snapshots) = &snapshots {{ state.set_snapshot_recorder(snapshots.recorder()); }}
        let outputs = {{
            {selected_prepare}
        }};
        stdio.write_output(outputs, &cancellation).inspect_err(|error| {{
            if let Some(observation) = state.observation_mut() {{ observation.output_selection_failed(error.to_string()); }}
        }})?;
        Ok(())
    }});
    if let Some(snapshots) = snapshots {{
        snapshots.finish();
        snapshots.report_diagnostic(stdio);
    }}
    result
}}

fn run_id(stdio: &mf_runtime::RunnerStdio) -> mf_telemetry::identity::RunId {{
    match std::env::var("MF_RUN_ID") {{
        Ok(value) => match mf_telemetry::identity::RunId::try_from(value) {{
            Ok(id) => id,
            Err(error) => {{
                stdio.warn(format_args!("invalid MF_RUN_ID: {{error}}; using a new run ID"));
                mf_telemetry::identity::RunId::new()
            }}
        }},
        Err(std::env::VarError::NotPresent) => mf_telemetry::identity::RunId::new(),
        Err(error) => {{
            stdio.warn(format_args!("invalid MF_RUN_ID: {{error}}; using a new run ID"));
            mf_telemetry::identity::RunId::new()
        }}
    }}
}}

fn capture_requested() -> bool {{
    std::env::var(mf_telemetry::SNAPSHOT_CAPTURE_ENV).is_ok_and(|value| value == "1")
}}

struct SnapshotExport(mf_telemetry::capture::SnapshotPublisher);

impl SnapshotExport {{
    fn recorder(&self) -> mf_runtime::SnapshotRecorder {{
        let publisher = self.0.clone();
        mf_runtime::SnapshotRecorder::new(move |event| publisher.record(event))
    }}
    fn finish(&self) {{ self.0.finish(); }}
    fn report_diagnostic(&self, stdio: &mf_runtime::RunnerStdio) {{
        if let Some(error) = self.0.diagnostic() {{
            stdio.warn(format_args!("data history incomplete: {{error}}"));
        }}
    }}
}}

#[cfg(feature = "telemetry")]
fn snapshot_recorder_for_id(workflow_id: mf_telemetry::identity::WorkflowId, run_id: mf_telemetry::identity::RunId) -> Result<SnapshotExport, Box<dyn std::error::Error>> {{
    let mut exporter = mf_telemetry::otlp::SnapshotExporter::from_env(workflow_id, run_id)?;
    Ok(SnapshotExport(mf_telemetry::capture::SnapshotPublisher::new(move |record| {{
        let complete = record["record"] == "end";
        exporter.emit(record)?;
        if complete {{ exporter.finish()?; }}
        Ok(())
    }})?))
}}
{mode_fn}"#
    )
}

fn write_project_files(
    project: &Path,
    files: &[(&str, &str)],
) -> Result<(), DependencyProjectError> {
    for name in ["src", "target"] {
        let path = project.join(name);
        match fs::symlink_metadata(&path) {
            Ok(metadata) if metadata.file_type().is_symlink() => {
                return LinkedDirectorySnafu { path }.fail();
            }
            Ok(_) => {}
            Err(source) if source.kind() == io::ErrorKind::NotFound => {}
            Err(source) => return Err(source).context(WriteSnafu { path }),
        }
    }
    fs::create_dir_all(project.join("src")).context(WriteSnafu {
        path: project.to_owned(),
    })?;
    for (name, value) in files {
        crate::state::write_if_changed(&project.join(name), value.as_bytes())
            .context(StateSnafu)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolution_probe_has_one_explicit_strict_selected_inventory_branch() {
        let project = tempfile::tempdir().unwrap();
        let definition = crate::WorkflowDefinition::from_json(
            r#"{"version":"2026-10-28","dependencies":{},"nodes":[]}"#,
        )
        .unwrap();
        write_resolution_project(
            project.path(),
            &definition,
            &SupportPackages::Local {
                crates_dir: Path::new(env!("CARGO_MANIFEST_DIR"))
                    .parent()
                    .unwrap()
                    .to_owned(),
            },
            &RunnerOptions { telemetry: false },
        )
        .unwrap();
        let main = fs::read_to_string(project.path().join("src/main.rs")).unwrap();
        assert_eq!(main.matches("NodeRegistry::from_inventory()").count(), 1);
        assert_eq!(
            main.matches("FlowDiscovery::resolve_with_builtin_catalog(")
                .count(),
            1
        );
        assert_eq!(
            main.matches("FlowDiscovery::load_with_builtin_catalog(")
                .count(),
            1
        );
        assert!(main.contains("args.next().as_deref() == Some(std::ffi::OsStr::new(\"resolve\"))"));
        assert!(main.contains("&source, &registry, catalog, selected_packages,"));
        assert!(main.contains("serde_json::to_vec(&resolved)?"));
        assert!(main.contains("serde_json::to_vec(&discovery)?"));
        assert!(!main.contains("parameter_types"));
        assert!(!main.contains("contracts"));
        assert!(!main.contains(".bundle"));
    }

    fn write_stub_crate(vendor: &Path, name: &str, version: &str, extra_manifest: &str) {
        let dir = vendor.join(format!("{name}-{version}"));
        fs::create_dir_all(dir.join("src")).unwrap();
        fs::write(dir.join("src/lib.rs"), "").unwrap();
        fs::write(dir.join(".cargo-checksum.json"), r#"{"files":{}}"#).unwrap();
        fs::write(
            dir.join("Cargo.toml"),
            format!(
                "[package]\nname = \"{name}\"\nversion = \"{version}\"\nedition = \"2024\"\n{extra_manifest}"
            ),
        )
        .unwrap();
    }

    fn next_compatible_and_breaking_versions(version: &str) -> (String, String) {
        let core = version
            .split(['-', '+'])
            .next()
            .expect("semantic version core");
        let mut parts = core
            .split('.')
            .map(|part| part.parse::<u64>().expect("numeric version component"));
        let major = parts.next().expect("major version");
        let minor = parts.next().expect("minor version");
        let patch = parts.next().expect("patch version");
        let next_compatible = if major == 0 && minor == 0 {
            version.to_owned()
        } else {
            format!("{major}.{minor}.{}", patch + 1)
        };
        let next_breaking = if major == 0 {
            format!("0.{}.0", minor + 1)
        } else {
            format!("{}.0.0", major + 1)
        };
        (next_compatible, next_breaking)
    }

    #[test]
    fn registry_support_packages_allow_semver_compatible_upgrades_without_crossing_breaking_bounds()
    {
        let current = env!("CARGO_PKG_VERSION");
        let (compatible, breaking) = next_compatible_and_breaking_versions(current);
        let root = tempfile::tempdir().unwrap();
        let vendor = root.path().join("vendor");
        write_stub_crate(&vendor, "serde_json", "1.0.151", "");
        write_stub_crate(&vendor, "snafu", "0.9.2", "");
        for version in [current, compatible.as_str(), breaking.as_str()] {
            write_stub_crate(&vendor, "mf-telemetry", version, "[features]\notlp = []\n");
            write_stub_crate(
                &vendor,
                "mf-runtime",
                version,
                &format!("[dependencies]\nmf-telemetry = \"^{version}\"\n"),
            );
            write_stub_crate(
                &vendor,
                "mf-compiler",
                version,
                &format!(
                    "[features]\ncodegen = []\n[dependencies]\nmf-runtime = \"^{version}\"\nmf-telemetry = \"^{version}\"\n"
                ),
            );
        }
        write_stub_crate(
            &vendor,
            "stub-node",
            &compatible,
            &format!(
                "[dependencies]\nmf-compiler = \"^{compatible}\"\nmf-runtime = \"^{compatible}\"\n"
            ),
        );
        write_stub_crate(
            &vendor,
            "stub-node-breaking",
            &breaking,
            &format!(
                "[dependencies]\nmf-compiler = \"^{breaking}\"\nmf-runtime = \"^{breaking}\"\n"
            ),
        );
        let config = root.path().join("source.toml");
        fs::write(
            &config,
            format!(
                "[source.crates-io]\nreplace-with = \"stub\"\n[source.stub]\ndirectory = {}\n",
                quoted(vendor.to_str().unwrap())
            ),
        )
        .unwrap();

        let compatible_definition = crate::WorkflowDefinition::from_json(&format!(
            r#"{{"version":"2026-10-28","dependencies":{{"node":{{"package":"stub-node","version":"^{compatible}"}}}},"nodes":[]}}"#
        ))
        .unwrap();
        let compatible_plan = crate::plan_definition(&compatible_definition).unwrap();

        for (name, use_probe) in [("runner", false), ("probe", true)] {
            let project = root.path().join(name);
            if use_probe {
                write_resolution_project(
                    &project,
                    &compatible_definition,
                    &SupportPackages::Registry,
                    &RunnerOptions::default(),
                )
                .unwrap();
            } else {
                write_dependency_project(&project, &compatible_plan, &SupportPackages::Registry)
                    .unwrap();
            }
            let manifest: toml::Value =
                toml::from_str(&fs::read_to_string(project.join("Cargo.toml")).unwrap()).unwrap();
            let expected_req = format!("^{current}");
            assert_eq!(
                manifest["dependencies"]["mf-runtime"]["version"].as_str(),
                Some(expected_req.as_str())
            );
            assert_eq!(
                manifest["dependencies"]["mf-telemetry"]["version"].as_str(),
                Some(expected_req.as_str())
            );
            assert_eq!(
                manifest["build-dependencies"]["mf-compiler"]["version"].as_str(),
                Some(expected_req.as_str())
            );
            assert_eq!(
                manifest["dependencies"]
                    .get("mf-compiler")
                    .and_then(|dep| dep["version"].as_str()),
                use_probe.then_some(expected_req.as_str())
            );

            let output = crate::cargo_command(&project)
                .args(["metadata", "--offline", "--format-version", "1", "--config"])
                .arg(&config)
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "{name} metadata failed: {}",
                String::from_utf8_lossy(&output.stderr)
            );
            let metadata: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
            crate::validate_runtime_identity(&metadata).unwrap();
            for package in ["mf-compiler", "mf-runtime", "mf-telemetry"] {
                let versions: Vec<_> = metadata["packages"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .filter(|entry| entry["name"] == package)
                    .map(|entry| entry["version"].as_str().unwrap())
                    .collect();
                assert_eq!(versions, vec![compatible.as_str()], "{name} {package}");
            }
        }

        let breaking_definition = crate::WorkflowDefinition::from_json(&format!(
            r#"{{"version":"2026-10-28","dependencies":{{"node":{{"package":"stub-node-breaking","version":"^{breaking}"}}}},"nodes":[]}}"#
        ))
        .unwrap();
        let breaking_project = root.path().join("breaking");
        write_resolution_project(
            &breaking_project,
            &breaking_definition,
            &SupportPackages::Registry,
            &RunnerOptions::default(),
        )
        .unwrap();
        let output = crate::cargo_command(&breaking_project)
            .args(["metadata", "--offline", "--format-version", "1", "--config"])
            .arg(&config)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "breaking metadata failed unexpectedly: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        let metadata: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
        assert!(crate::validate_runtime_identity(&metadata).is_err());
    }

    #[test]
    fn writes_actor_host_and_thin_runner_projects_for_registry_and_git_sources() {
        let root = tempfile::tempdir().unwrap();
        let registry_dir = root.path().join("actor-registry");
        let registry_dep = crate::NodeDependency {
            package: "example-node".into(),
            version: Some("0.2.0".into()),
            git: None,
            rev: None,
            path: None,
            default_features: false,
            features: vec!["alpha".into()],
        };
        write_actor_host_project(
            &registry_dir,
            "example",
            &registry_dep,
            &SupportPackages::Registry,
        )
        .unwrap();
        let registry_manifest = fs::read_to_string(registry_dir.join("Cargo.toml")).unwrap();
        assert!(registry_manifest.contains("name = \"mf-actor-example-node\""));
        assert!(registry_manifest.contains("version = \"0.2.0\""));
        assert!(registry_manifest.contains("features = [\"alpha\"]"));

        let git_dir = root.path().join("actor-git");
        let git_dep = crate::NodeDependency {
            package: "git-node".into(),
            version: None,
            git: Some("https://example.com/git-node.git".into()),
            rev: Some("0123456789abcdef0123456789abcdef01234567".into()),
            path: None,
            default_features: true,
            features: vec![],
        };
        write_actor_host_project(&git_dir, "git", &git_dep, &SupportPackages::Registry).unwrap();
        let git_manifest = fs::read_to_string(git_dir.join("Cargo.toml")).unwrap();
        assert!(git_manifest.contains("git = \"https://example.com/git-node.git\""));
        assert!(git_manifest.contains("rev = \"0123456789abcdef0123456789abcdef01234567\""));

        let thin_dir = root.path().join("thin-runner");
        write_thin_runner_project(
            &thin_dir,
            "pub fn generated_stub() {}\n",
            b"manifest-bytes",
            false,
            true,
            &SupportPackages::Registry,
            &RunnerOptions { telemetry: true },
        )
        .unwrap();
        let thin_manifest = fs::read_to_string(thin_dir.join("Cargo.toml")).unwrap();
        assert!(thin_manifest.contains("default = [\"telemetry\"]"));
        assert!(thin_manifest.contains("mf-runtime = { version = "));
        assert!(thin_dir.join("workflow-manifest.bin").is_file());
    }
}
