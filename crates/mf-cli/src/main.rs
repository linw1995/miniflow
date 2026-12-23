use clap::{Args, CommandFactory, Parser, Subcommand};
use mf_chat as _;
use mf_compiler::{
    ACTOR_CACHE_DIR_ENV, ActorCacheError, ActorCompileOptions, CompileMode, CompileRequest,
    PipelineError, RunnerOptions, clean_cached_actors, compile_project_with_mode,
    global_actor_cache_root, list_cached_actors, local_actor_cache_root,
};
#[cfg(unix)]
use snafu::OptionExt;
use snafu::{ResultExt, Snafu};
use std::ffi::OsString;
use std::io::{self, Write};
use std::path::PathBuf;
use std::process::ExitCode;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, clap::ValueEnum)]
enum CliCompileMode {
    #[default]
    Static,
    Actor,
}

impl From<CliCompileMode> for CompileMode {
    fn from(mode: CliCompileMode) -> Self {
        match mode {
            CliCompileMode::Static => Self::Static,
            CliCompileMode::Actor => Self::Actor,
        }
    }
}

#[derive(Debug, Subcommand)]
enum ActorCommand {
    /// List pre-compiled Node Actors in the local cache.
    List,
    /// Remove all cached Node Actor binaries and build artifacts.
    Clean,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, clap::ValueEnum)]
enum CliRestartPolicy {
    Never,
    #[value(alias = "on_failure")]
    OnFailure,
    Always,
}

#[cfg(unix)]
impl From<CliRestartPolicy> for mf_protocol::workflow::RestartPolicy {
    fn from(policy: CliRestartPolicy) -> Self {
        match policy {
            CliRestartPolicy::Never => Self::Never,
            CliRestartPolicy::OnFailure => Self::OnFailure,
            CliRestartPolicy::Always => Self::Always,
        }
    }
}

#[derive(Debug, Parser)]
#[command(name = "mf", version, about)]
struct Cli {
    /// Increase execution detail: -v summaries, -vv metadata, -vvv full records.
    #[arg(short, long, action = clap::ArgAction::Count)]
    verbose: u8,
    #[command(subcommand)]
    command: Command,
}

impl Cli {
    fn verbosity(&self) -> u8 {
        // Global Count arguments overwrite parent counts when repeated in a subcommand.
        let local = match &self.command {
            Command::Compile(options) => options.verbose,
            Command::Actor { .. } | Command::Flows { .. } | Command::Attach { .. } => 0,
            Command::Run { verbose, .. } | Command::Serve { verbose, .. } => *verbose,
        };
        self.verbose.saturating_add(local).min(3)
    }
}

#[derive(Debug, Subcommand)]
enum Command {
    /// Compile a workflow definition into a native executable.
    Compile(CompileOptions),
    /// Inspect or clean cached pre-compiled Node Actors.
    Actor {
        #[command(subcommand)]
        command: ActorCommand,
    },
    /// List linked built-in Flows, or inspect one without executing it.
    Flows {
        /// Qualified built-in Flow name, such as mf-chat.agent.
        name: Option<String>,
    },
    /// Run a workflow executable.
    Run {
        /// Increase execution detail: -v summaries, -vv metadata, -vvv full records.
        #[arg(short, long, action = clap::ArgAction::Count)]
        verbose: u8,
        /// Path to the workflow executable.
        executable: PathBuf,
        /// Observe workflow execution in the terminal UI.
        #[arg(long)]
        tui: bool,
        /// Inspect the workflow graph without executing it (implies --tui).
        #[arg(long, conflicts_with = "chat")]
        preview: bool,
        /// Keep an interactive conversation using this executable (terminal by default).
        #[arg(long)]
        chat: bool,
        /// Serve chat in a local browser instead of the terminal.
        #[arg(long, requires = "chat", conflicts_with_all = ["tui", "preview"])]
        web: bool,
        /// Run headlessly as a multi-client HTTP + WebSocket server.
        #[arg(long, conflicts_with_all = ["tui", "preview"])]
        serve: bool,
        /// Automatically start and supervise a resident run when `--serve` starts.
        #[arg(long, requires = "serve", conflicts_with_all = ["chat", "tui", "preview"])]
        autostart: bool,
        /// Restart policy for `--autostart` runs (defaults to `on-failure`).
        #[arg(long, value_enum, value_name = "POLICY", requires = "autostart")]
        restart_policy: Option<CliRestartPolicy>,
        /// Bind a TCP address for remote/local attachment (e.g. 127.0.0.1:8787).
        #[arg(long, value_name = "ADDR", conflicts_with = "preview")]
        listen: Option<String>,
        /// Bind a Unix domain socket path (mode 0600) for local attachment.
        #[arg(long, value_name = "PATH", conflicts_with = "preview")]
        socket: Option<PathBuf>,
        /// Bearer token required to access the hosted server (or set MF_TOKEN).
        #[arg(
            long,
            value_name = "TOKEN",
            conflicts_with_all = ["token_file", "no_auth", "generate_token", "preview"]
        )]
        token: Option<String>,
        /// Read the server bearer token from a file.
        #[arg(
            long,
            value_name = "PATH",
            conflicts_with_all = ["token", "no_auth", "generate_token", "preview"]
        )]
        token_file: Option<PathBuf>,
        /// Generate and print a random 256-bit bearer token on startup.
        #[arg(
            long,
            conflicts_with_all = ["token", "token_file", "no_auth", "preview"]
        )]
        generate_token: bool,
        /// Disable bearer authentication (allowed only on loopback TCP or Unix sockets).
        #[arg(
            long,
            conflicts_with_all = ["token", "token_file", "generate_token", "preview"]
        )]
        no_auth: bool,
        #[arg(long, value_name = "PATH", requires = "chat", help = chat_database_help())]
        chat_db: Option<PathBuf>,
        /// Session profile label; model configuration stays in the executable.
        #[arg(long, value_name = "NAME", requires = "chat")]
        chat_profile: Option<String>,
        /// Workflow startup arguments keyed by qualified node.port names.
        #[arg(long, value_name = "JSON", conflicts_with_all = ["inputs_file", "preview"])]
        inputs: Option<String>,
        /// Read workflow startup arguments from a JSON file (up to 1 MiB).
        #[arg(long, value_name = "PATH", conflicts_with = "preview")]
        inputs_file: Option<PathBuf>,
        /// Workflow parameters, such as --read.path /data/events.txt.
        #[arg(trailing_var_arg = true, allow_hyphen_values = true, conflicts_with_all = ["inputs", "inputs_file", "preview"])]
        arguments: Vec<std::ffi::OsString>,
    },
    /// Attach the terminal UI to a running local or remote miniflow server.
    Attach {
        /// Server endpoint URL (http://, https://) or Unix socket (unix:///path).
        target: String,
        /// Bearer token for authenticating with the server (or set MF_TOKEN).
        #[arg(long, value_name = "TOKEN", conflicts_with = "token_file")]
        token: Option<String>,
        /// Read the bearer token from a file.
        #[arg(long, value_name = "PATH", conflicts_with = "token")]
        token_file: Option<PathBuf>,
        /// Target a specific registered flow on a multi-flow server.
        #[arg(long, value_name = "NAME")]
        flow: Option<String>,
        /// Attach directly to a specific chat session ID.
        #[arg(long, value_name = "ID", conflicts_with = "run")]
        session: Option<String>,
        /// Attach directly to a specific workflow run ID.
        #[arg(long, value_name = "ID", conflicts_with = "session")]
        run: Option<String>,
        /// Disable live OTLP execution observation streaming.
        #[arg(long)]
        no_observe: bool,
    },
    /// Run a unified multi-flow HTTP + WebSocket server hosting workflow and chat flows.
    Serve {
        /// Increase execution detail for hosted workflows: -v summaries, -vv metadata, -vvv full records.
        #[arg(short, long, action = clap::ArgAction::Count)]
        verbose: u8,
        /// Register a compiled workflow executable at startup (`NAME=PATH` or `PATH`).
        #[arg(long = "flow", value_name = "SPEC")]
        flows: Vec<String>,
        /// Register a resident workflow executable that autostarts when the server starts (`NAME=PATH` or `PATH`).
        #[arg(long = "autostart-flow", value_name = "SPEC")]
        autostart_flows: Vec<String>,
        /// Restart policy applied to `--autostart-flow` registrations (defaults to `on-failure`).
        #[arg(long, value_enum, value_name = "POLICY", requires = "autostart_flows")]
        restart_policy: Option<CliRestartPolicy>,
        /// Register a compiled chat executable at startup (`NAME=PATH` or `PATH`).
        #[arg(long = "chat-flow", value_name = "SPEC")]
        chat_flows: Vec<String>,
        /// Directory for persisted flow registrations, compiled artifacts, and per-flow chat DBs.
        #[arg(long, value_name = "PATH", conflicts_with = "no_persist")]
        state_dir: Option<PathBuf>,
        /// Run in ephemeral in-memory mode without reading or writing persisted flow registrations.
        #[arg(long, conflicts_with = "state_dir")]
        no_persist: bool,
        /// Maximum concurrent runs allowed per registered workflow flow.
        #[arg(long, value_name = "N")]
        max_concurrent_runs: Option<usize>,
        /// Maximum concurrent active sessions allowed per registered chat flow.
        #[arg(long, value_name = "N")]
        max_active_sessions: Option<usize>,
        /// Default compilation distribution mode for dynamic `POST /api/v1/flows/compile` requests.
        #[arg(long, value_enum, value_name = "MODE", default_value_t = CliCompileMode::Static)]
        default_compile_mode: CliCompileMode,
        /// Bind a TCP address for remote/local attachment (e.g. 127.0.0.1:8787).
        #[arg(long, value_name = "ADDR")]
        listen: Option<String>,
        /// Bind a Unix domain socket path (mode 0600) for local attachment.
        #[arg(long, value_name = "PATH")]
        socket: Option<PathBuf>,
        /// Bearer token required to access the hosted server (or set MF_TOKEN).
        #[arg(
            long,
            value_name = "TOKEN",
            conflicts_with_all = ["token_file", "no_auth", "generate_token"]
        )]
        token: Option<String>,
        /// Read the server bearer token from a file.
        #[arg(
            long,
            value_name = "PATH",
            conflicts_with_all = ["token", "no_auth", "generate_token"]
        )]
        token_file: Option<PathBuf>,
        /// Generate and print a random 256-bit bearer token on startup.
        #[arg(
            long,
            conflicts_with_all = ["token", "token_file", "no_auth"]
        )]
        generate_token: bool,
        /// Disable bearer authentication (allowed only on loopback TCP or Unix sockets).
        #[arg(
            long,
            conflicts_with_all = ["token", "token_file", "generate_token"]
        )]
        no_auth: bool,
    },
}

#[derive(Debug, Snafu)]
enum CliError {
    #[cfg(unix)]
    #[snafu(display("could not run workflow {path:?}: {source}"))]
    Execute { path: PathBuf, source: io::Error },
    #[cfg(unix)]
    #[snafu(display("could not inspect workflow {path:?}: {source}"))]
    Inspect {
        path: PathBuf,
        source: mf_tui::manifest::ManifestReadError,
    },
    #[snafu(display("could not write command help: {source}"))]
    HelpOutput { source: io::Error },
    #[snafu(transparent)]
    Builtin { source: BuiltinFlowError },
    #[snafu(transparent)]
    Build { source: PipelineError },
    #[snafu(transparent)]
    ActorCache { source: ActorCacheError },
    #[cfg(unix)]
    #[snafu(transparent)]
    Run { source: mf_tui::run::RunError },
    #[cfg(unix)]
    #[snafu(transparent)]
    Chat { source: mf_tui::chat::ChatRunError },
    #[cfg(unix)]
    #[snafu(transparent)]
    Web { source: mf_web::Error },
    #[cfg(unix)]
    #[snafu(transparent)]
    Server { source: mf_cli::server::ServerError },
    #[cfg(unix)]
    #[snafu(transparent)]
    WorkflowHub {
        source: mf_cli::server::workflow_hub::WorkflowHubError,
    },
    #[cfg(unix)]
    #[snafu(transparent)]
    MultiFlowHub {
        source: mf_cli::server::multi_flow_hub::MultiFlowHubError,
    },
    #[cfg(unix)]
    #[snafu(transparent)]
    Attach { source: mf_tui::remote::AttachError },
    #[cfg(unix)]
    #[snafu(transparent)]
    RemoteWorkflow {
        source: mf_tui::remote::RemoteWorkflowError,
    },
    #[cfg(unix)]
    #[snafu(transparent)]
    Remote { source: mf_tui::remote::RemoteError },
    #[cfg(unix)]
    #[snafu(display("{message}"))]
    Options { message: String },
    #[cfg(unix)]
    #[snafu(display("could not read token file {path:?}: {source}"))]
    TokenFile { path: PathBuf, source: io::Error },
    #[cfg(unix)]
    #[snafu(display("could not determine the user data directory; specify --chat-db <PATH>"))]
    ChatDataDirectory,
    #[cfg(not(unix))]
    #[snafu(display("TUI execution is supported on Linux and macOS"))]
    UnsupportedTui,
    #[cfg(not(unix))]
    #[snafu(display("workflow manifest inspection is supported on Linux and macOS"))]
    UnsupportedInspection,
}

/// Failures that prevent describing a linked built-in Flow.
#[derive(Debug, Snafu)]
enum BuiltinFlowError {
    #[snafu(transparent)]
    Registry {
        source: mf_runtime::BuiltinFlowRegistryError,
    },
    #[snafu(display("unknown built-in Flow `{name}`; run `mf flows` to list the linked Flows"))]
    Unknown { name: String },
    #[snafu(transparent)]
    Definition {
        source: mf_runtime::DefinitionParseError,
    },
    #[snafu(transparent)]
    Resolution {
        source: mf_compiler::FlowResolutionError,
    },
    #[snafu(transparent)]
    Compile {
        source: mf_compiler::WorkflowCompileError,
    },
    #[snafu(transparent)]
    Description {
        source: mf_compiler::DescriptionError,
    },
    #[snafu(display("could not write the built-in Flow list: {source}"))]
    Output { source: io::Error },
}

struct RunHelp {
    executable: Option<PathBuf>,
}

impl RunHelp {
    fn parse(arguments: &[OsString]) -> Option<Self> {
        let command = Cli::command().mut_subcommand("run", |command| {
            command
                .disable_help_flag(true)
                .mut_args(|argument| {
                    argument
                        .required(false)
                        .requires(clap::builder::Resettable::Reset)
                        .conflicts_with(clap::builder::Resettable::Reset)
                })
                .arg(
                    clap::Arg::new("help")
                        .short('h')
                        .long("help")
                        .action(clap::ArgAction::SetTrue),
                )
        });
        // A failed probe goes through the unchanged parser for its normal diagnostics.
        let matches = command.try_get_matches_from(arguments).ok()?;
        let matches = matches.subcommand_matches("run")?;
        if !matches.get_flag("help") {
            return None;
        }
        Some(Self {
            executable: matches.get_one::<PathBuf>("executable").cloned(),
        })
    }

    fn print(self) -> Result<u8, CliError> {
        let mut command = Cli::command();
        command.build();
        let cli_help = command
            .find_subcommand_mut("run")
            .expect("run subcommand")
            .render_help();
        let Some(executable) = self.executable else {
            writeln!(io::stdout().lock(), "{cli_help}").context(HelpOutputSnafu)?;
            return Ok(0);
        };
        #[cfg(unix)]
        {
            let manifest = mf_tui::manifest::read_manifest(&executable)
                .context(InspectSnafu { path: executable })?;
            let runner_help =
                mf_runtime::runner_help_command(&manifest.descriptor.input_schema).render_help();
            writeln!(
                io::stdout().lock(),
                "CLI help:\n{cli_help}\n\nRunner help:\n{runner_help}"
            )
            .context(HelpOutputSnafu)?;
            Ok(0)
        }
        #[cfg(not(unix))]
        {
            let _ = executable;
            UnsupportedInspectionSnafu.fail()
        }
    }
}

#[derive(Debug, Args)]
struct CompileOptions {
    /// Increase diagnostic verbosity.
    #[arg(short, long, action = clap::ArgAction::Count)]
    verbose: u8,
    /// Path to the workflow definition.
    definition: PathBuf,
    /// Destination for the compiled executable.
    #[arg(long, value_name = "PATH")]
    output: PathBuf,
    /// Require the existing workflow dependency lock.
    #[arg(long)]
    locked: bool,
    /// Disable telemetry in the generated runner.
    #[arg(long = "no-telemetry", action = clap::ArgAction::SetFalse)]
    telemetry: bool,
    /// Directory for reusable generated sources and build artifacts.
    #[arg(long, value_name = "PATH")]
    build_dir: Option<PathBuf>,
    /// Distribution compilation mode: `static` (single binary) or `actor` (Thin Runner + Node Actors).
    #[arg(long, value_enum, value_name = "MODE", default_value_t = CliCompileMode::Static)]
    mode: CliCompileMode,
    /// Copy required Node Actor binaries into `<output>.actors/` alongside the Thin Runner (actor mode only).
    #[arg(long)]
    bundle_actors: bool,
}

fn main() -> ExitCode {
    match invoke(std::env::args_os().collect()) {
        Ok(code) => ExitCode::from(code),
        Err(error) => {
            let _ = writeln!(io::stderr().lock(), "{error}");
            ExitCode::FAILURE
        }
    }
}

fn invoke(arguments: Vec<OsString>) -> Result<u8, CliError> {
    if let Some(help) = RunHelp::parse(&arguments) {
        return help.print();
    }
    let cli = Cli::parse_from(arguments);
    if let Command::Run { arguments, .. } = &cli.command
        && arguments.first().is_some_and(|argument| {
            !argument
                .to_str()
                .is_some_and(|argument| argument.starts_with("--"))
        })
    {
        Cli::command()
            .error(
                clap::error::ErrorKind::UnknownArgument,
                "workflow parameters must start with --node.port",
            )
            .exit();
    }
    run(cli)
}

fn run(cli: Cli) -> Result<u8, CliError> {
    let verbose = cli.verbosity();
    match cli.command {
        Command::Compile(options) => {
            compile(options, verbose > 0)?;
            Ok(0)
        }
        Command::Actor { command } => run_actor_command(command),
        Command::Flows { name } => flows(name),
        Command::Serve {
            flows,
            autostart_flows,
            restart_policy,
            chat_flows,
            state_dir,
            no_persist,
            max_concurrent_runs,
            max_active_sessions,
            default_compile_mode,
            listen,
            socket,
            token,
            token_file,
            generate_token,
            no_auth,
            ..
        } => {
            #[cfg(unix)]
            {
                let (mut hub_config, bind, auth, printed_token) = prepare_serve_config(
                    verbose,
                    flows,
                    autostart_flows,
                    restart_policy,
                    chat_flows,
                    state_dir,
                    no_persist,
                    max_concurrent_runs,
                    max_active_sessions,
                    listen,
                    socket,
                    token,
                    token_file,
                    generate_token,
                    no_auth,
                )?;
                hub_config.default_compile_mode = default_compile_mode.into();
                run_multi_flow_serve(hub_config, bind, auth, printed_token)
            }
            #[cfg(not(unix))]
            {
                let _ = (
                    verbose,
                    flows,
                    autostart_flows,
                    restart_policy,
                    chat_flows,
                    state_dir,
                    no_persist,
                    max_concurrent_runs,
                    max_active_sessions,
                    default_compile_mode,
                    listen,
                    socket,
                    token,
                    token_file,
                    generate_token,
                    no_auth,
                );
                UnsupportedTuiSnafu.fail()
            }
        }
        Command::Attach {
            target,
            token,
            token_file,
            flow,
            session,
            run,
            no_observe,
        } => {
            #[cfg(unix)]
            {
                let endpoint = mf_tui::remote::RemoteEndpoint::parse(&target)?;
                let token = resolve_client_token(token, token_file)?;
                let config = mf_tui::remote::RemoteConfig {
                    endpoint,
                    token,
                    observe: !no_observe,
                };
                let options = mf_tui::remote::AttachOptions {
                    flow,
                    session_id: session,
                    run_id: run,
                };
                Ok(mf_tui::remote::attach(config, options)?)
            }
            #[cfg(not(unix))]
            {
                let _ = (target, token, token_file, flow, session, run, no_observe);
                UnsupportedTuiSnafu.fail()
            }
        }
        Command::Run {
            executable,
            tui,
            preview,
            chat,
            web,
            serve,
            autostart,
            restart_policy,
            listen,
            socket,
            token,
            token_file,
            generate_token,
            no_auth,
            chat_db,
            chat_profile,
            inputs,
            inputs_file,
            arguments,
            ..
        } => {
            if preview {
                #[cfg(unix)]
                return Ok(mf_tui::run::preview_executable(&executable)?);
                #[cfg(not(unix))]
                return UnsupportedTuiSnafu.fail();
            }
            #[cfg(unix)]
            {
                let has_listener = listen.is_some() || socket.is_some();
                let has_auth_flags =
                    token.is_some() || token_file.is_some() || generate_token || no_auth;
                if has_listener && !serve && !tui && !chat {
                    return OptionsSnafu {
                        message: "--listen and --socket require --serve, --tui, or --chat",
                    }
                    .fail();
                }
                if has_auth_flags && !serve && !has_listener {
                    return OptionsSnafu {
                        message:
                            "--token, --token-file, --generate-token, and --no-auth require --serve, --listen, or --socket",
                    }
                    .fail();
                }
                if !tui && !chat && !serve {
                    return run_direct(executable, verbose, inputs, inputs_file, arguments);
                }
                let options = mf_tui::run::RunOptions {
                    verbose,
                    inputs,
                    inputs_file,
                    arguments,
                };
                if chat {
                    let database_path = match chat_db {
                        Some(path) => path,
                        None => default_chat_database(
                            std::env::var_os("HOME"),
                            std::env::var_os("XDG_DATA_HOME"),
                        )?,
                    };
                    let chat_options = mf_tui::chat::ChatOptions {
                        database_path,
                        profile: chat_profile.unwrap_or_else(|| "default".into()),
                        run: options,
                    };
                    if web && !serve {
                        let assets = mf_web::WebAssets::installed()?;
                        let bind = parse_bind_config(listen.as_deref(), socket, false)?;
                        let (auth, printed_token) = resolve_web_auth(
                            &bind,
                            has_auth_flags,
                            token,
                            token_file,
                            generate_token,
                            no_auth,
                        )?;
                        run_chat_web(
                            executable,
                            chat_options,
                            bind,
                            auth,
                            printed_token,
                            assets.router(),
                        )
                    } else if serve {
                        let web_router = if web {
                            Some(mf_web::WebAssets::installed()?.router())
                        } else {
                            None
                        };
                        let bind = parse_bind_config(listen.as_deref(), socket, true)?;
                        let (auth, printed_token) = resolve_server_auth(
                            &bind,
                            token,
                            token_file,
                            generate_token,
                            no_auth,
                            true,
                        )?;
                        run_chat_serve(
                            executable,
                            chat_options,
                            bind,
                            auth,
                            printed_token,
                            web_router,
                        )
                    } else {
                        let bind = parse_bind_config(listen.as_deref(), socket, false)?;
                        let (auth, _) = resolve_server_auth(
                            &bind,
                            token,
                            token_file,
                            generate_token,
                            no_auth,
                            false,
                        )?;
                        run_chat_tui_hosted(executable, chat_options, bind, auth)
                    }
                } else if serve {
                    let bind = parse_bind_config(listen.as_deref(), socket, true)?;
                    let (auth, printed_token) = resolve_server_auth(
                        &bind,
                        token,
                        token_file,
                        generate_token,
                        no_auth,
                        true,
                    )?;
                    let resolved_restart = if autostart {
                        restart_policy
                            .map(Into::into)
                            .unwrap_or(mf_protocol::workflow::RestartPolicy::OnFailure)
                    } else {
                        mf_protocol::workflow::RestartPolicy::Never
                    };
                    run_workflow_serve(
                        executable,
                        options,
                        autostart,
                        resolved_restart,
                        bind,
                        auth,
                        printed_token,
                    )
                } else {
                    let bind = parse_bind_config(listen.as_deref(), socket, false)?;
                    let (auth, _) = resolve_server_auth(
                        &bind,
                        token,
                        token_file,
                        generate_token,
                        no_auth,
                        false,
                    )?;
                    run_workflow_tui_hosted(executable, options, bind, auth)
                }
            }
            #[cfg(not(unix))]
            {
                let _ = (
                    executable,
                    tui,
                    inputs,
                    inputs_file,
                    arguments,
                    preview,
                    chat,
                    web,
                    serve,
                    autostart,
                    restart_policy,
                    listen,
                    socket,
                    token,
                    token_file,
                    generate_token,
                    no_auth,
                    chat_db,
                    chat_profile,
                );
                UnsupportedTuiSnafu.fail()
            }
        }
    }
}

#[cfg(unix)]
fn read_token_file(path: &PathBuf) -> Result<String, CliError> {
    let raw =
        std::fs::read_to_string(path).with_context(|_| TokenFileSnafu { path: path.clone() })?;
    let trimmed = raw.trim().to_owned();
    if trimmed.is_empty() {
        return OptionsSnafu {
            message: format!("token file {path:?} is empty"),
        }
        .fail();
    }
    Ok(trimmed)
}

#[cfg(unix)]
fn resolve_client_token(
    token: Option<String>,
    token_file: Option<PathBuf>,
) -> Result<Option<String>, CliError> {
    resolve_client_token_with_env(token, token_file, std::env::var("MF_TOKEN").ok())
}

#[cfg(unix)]
fn resolve_client_token_with_env(
    token: Option<String>,
    token_file: Option<PathBuf>,
    env_token: Option<String>,
) -> Result<Option<String>, CliError> {
    if let Some(token) = token {
        return Ok(Some(token));
    }
    if let Some(path) = token_file {
        return Ok(Some(read_token_file(&path)?));
    }
    Ok(env_token.filter(|v| !v.trim().is_empty()))
}

#[cfg(unix)]
fn parse_bind_config(
    listen: Option<&str>,
    socket: Option<PathBuf>,
    serve_mode: bool,
) -> Result<mf_cli::server::BindConfig, CliError> {
    let tcp = match listen {
        Some(raw) => Some(raw.parse::<std::net::SocketAddr>().map_err(|error| {
            OptionsSnafu {
                message: format!("invalid --listen address `{raw}`: {error}"),
            }
            .build()
        })?),
        None if socket.is_none() => Some(std::net::SocketAddr::new(
            std::net::IpAddr::V4(std::net::Ipv4Addr::LOCALHOST),
            0,
        )),
        None => None,
    };
    let _ = serve_mode;
    Ok(mf_cli::server::BindConfig { tcp, unix: socket })
}

#[cfg(unix)]
fn resolve_web_auth(
    bind: &mf_cli::server::BindConfig,
    has_auth_flags: bool,
    token: Option<String>,
    token_file: Option<PathBuf>,
    generate_token: bool,
    no_auth: bool,
) -> Result<(mf_cli::server::auth::AuthConfig, bool), CliError> {
    if has_auth_flags || bind.tcp.is_some_and(|a| !a.ip().is_loopback()) {
        resolve_server_auth(bind, token, token_file, generate_token, no_auth, true)
    } else {
        Ok((mf_cli::server::auth::AuthConfig::Disabled, false))
    }
}

#[cfg(unix)]
fn resolve_server_auth(
    bind: &mf_cli::server::BindConfig,
    token: Option<String>,
    token_file: Option<PathBuf>,
    generate_token: bool,
    no_auth: bool,
    standalone_serve: bool,
) -> Result<(mf_cli::server::auth::AuthConfig, bool), CliError> {
    resolve_server_auth_with_env(
        bind,
        token,
        token_file,
        generate_token,
        no_auth,
        standalone_serve,
        std::env::var("MF_TOKEN").ok(),
    )
}

#[cfg(unix)]
fn resolve_server_auth_with_env(
    bind: &mf_cli::server::BindConfig,
    token: Option<String>,
    token_file: Option<PathBuf>,
    generate_token: bool,
    no_auth: bool,
    standalone_serve: bool,
    env_token: Option<String>,
) -> Result<(mf_cli::server::auth::AuthConfig, bool), CliError> {
    use mf_cli::server::auth::AuthConfig;
    if no_auth {
        return Ok((AuthConfig::Disabled, false));
    }
    if let Some(token) = token {
        return Ok((AuthConfig::Token(token), false));
    }
    if let Some(path) = token_file {
        return Ok((AuthConfig::Token(read_token_file(&path)?), false));
    }
    if generate_token {
        return Ok((AuthConfig::generate(), true));
    }
    if let Some(env_token) = env_token
        && !env_token.trim().is_empty()
    {
        return Ok((AuthConfig::Token(env_token), false));
    }
    let non_loopback = bind.tcp.is_some_and(|addr| !addr.ip().is_loopback());
    if non_loopback {
        return OptionsSnafu {
            message: "binding a non-loopback TCP address requires --token, --token-file, MF_TOKEN, or --generate-token",
        }
        .fail();
    }
    Ok((AuthConfig::generate(), standalone_serve))
}

#[cfg(unix)]
fn run_chat_web(
    executable: PathBuf,
    options: mf_tui::chat::ChatOptions,
    bind: mf_cli::server::BindConfig,
    auth: mf_cli::server::auth::AuthConfig,
    print_token: bool,
    web_router: axum::Router,
) -> Result<u8, CliError> {
    run_chat_web_with(
        executable,
        options,
        bind,
        auth,
        print_token,
        web_router,
        wait_for_shutdown_signal,
    )
}

#[cfg(unix)]
fn run_chat_web_with(
    executable: PathBuf,
    options: mf_tui::chat::ChatOptions,
    bind: mf_cli::server::BindConfig,
    auth: mf_cli::server::auth::AuthConfig,
    print_token: bool,
    web_router: axum::Router,
    wait: impl FnOnce() -> Result<(), CliError>,
) -> Result<u8, CliError> {
    let hub_config = mf_cli::server::chat_hub::ChatHubConfig::new(executable, options);
    let (server, hub) =
        mf_cli::server::RunningServer::start_chat(hub_config, bind, auth, Some(web_router))?;
    if let Some(addr) = server.tcp_addr() {
        let mut stdout = io::stdout().lock();
        let _ = writeln!(stdout, "Open http://{addr}/");
        let _ = stdout.flush();
    }
    if print_token && let Some(token) = server.token() {
        let mut stderr = io::stderr().lock();
        let _ = writeln!(stderr, "Bearer token: {token}");
        let _ = stderr.flush();
    }
    wait()?;
    server.shutdown();
    drop(hub);
    Ok(0)
}

#[cfg(unix)]
fn run_chat_serve(
    executable: PathBuf,
    options: mf_tui::chat::ChatOptions,
    bind: mf_cli::server::BindConfig,
    auth: mf_cli::server::auth::AuthConfig,
    print_token: bool,
    web_router: Option<axum::Router>,
) -> Result<u8, CliError> {
    run_chat_serve_with(
        executable,
        options,
        bind,
        auth,
        print_token,
        web_router,
        wait_for_shutdown_signal,
    )
}

#[cfg(unix)]
fn run_chat_serve_with(
    executable: PathBuf,
    options: mf_tui::chat::ChatOptions,
    bind: mf_cli::server::BindConfig,
    auth: mf_cli::server::auth::AuthConfig,
    print_token: bool,
    web_router: Option<axum::Router>,
    wait: impl FnOnce() -> Result<(), CliError>,
) -> Result<u8, CliError> {
    let hub_config = mf_cli::server::chat_hub::ChatHubConfig::new(executable, options);
    let (server, hub) =
        mf_cli::server::RunningServer::start_chat(hub_config, bind, auth, web_router)?;
    let mut stderr = io::stderr().lock();
    if let Some(addr) = server.tcp_addr() {
        let _ = writeln!(stderr, "Chat server listening on http://{addr}");
    }
    if let Some(path) = server.unix_path() {
        let _ = writeln!(stderr, "Chat server listening on unix://{}", path.display());
    }
    if print_token && let Some(token) = server.token() {
        let _ = writeln!(stderr, "Bearer token: {token}");
    }
    let _ = stderr.flush();
    drop(stderr);

    wait()?;
    server.shutdown();
    drop(hub);
    Ok(0)
}

#[cfg(unix)]
fn wait_for_shutdown_signal() -> Result<(), CliError> {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .context(ExecuteSnafu {
            path: PathBuf::from("tokio"),
        })?;
    rt.block_on(async {
        let ctrl_c = tokio::signal::ctrl_c();
        let mut sigterm =
            tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()).ok();
        tokio::select! {
            _ = ctrl_c => {}
            _ = async {
                if let Some(ref mut s) = sigterm {
                    s.recv().await;
                } else {
                    std::future::pending::<()>().await;
                }
            } => {}
        }
    });
    Ok(())
}

#[cfg(unix)]
fn run_chat_tui_hosted(
    executable: PathBuf,
    options: mf_tui::chat::ChatOptions,
    bind: mf_cli::server::BindConfig,
    auth: mf_cli::server::auth::AuthConfig,
) -> Result<u8, CliError> {
    use std::io::IsTerminal;

    if !io::stdin().is_terminal() || !io::stderr().is_terminal() {
        return Err(mf_tui::chat::ChatRunError::TerminalRequired.into());
    }
    let hub_config = mf_cli::server::chat_hub::ChatHubConfig::new(executable, options);
    let (server, hub) = mf_cli::server::RunningServer::start_chat(hub_config, bind, auth, None)?;
    let info = hub.server_info();
    let endpoint = mf_tui::remote::RemoteEndpoint::parse(&server.endpoint_uri())?;
    let config = mf_tui::remote::RemoteConfig {
        endpoint,
        token: server.token().map(str::to_owned),
        observe: true,
    };
    let ui_result = mf_tui::chat::run_remote_chat(
        config,
        info,
        mf_tui::remote::AttachMode::LocalEmbedded,
        None,
    );
    server.shutdown();
    Ok(ui_result?)
}

#[cfg(unix)]
#[allow(clippy::too_many_arguments)]
fn prepare_serve_config(
    verbose: u8,
    flows: Vec<String>,
    autostart_flows: Vec<String>,
    restart_policy: Option<CliRestartPolicy>,
    chat_flows: Vec<String>,
    state_dir: Option<PathBuf>,
    no_persist: bool,
    max_concurrent_runs: Option<usize>,
    max_active_sessions: Option<usize>,
    listen: Option<String>,
    socket: Option<PathBuf>,
    token: Option<String>,
    token_file: Option<PathBuf>,
    generate_token: bool,
    no_auth: bool,
) -> Result<
    (
        mf_cli::server::multi_flow_hub::MultiFlowHubConfig,
        mf_cli::server::BindConfig,
        mf_cli::server::auth::AuthConfig,
        bool,
    ),
    CliError,
> {
    let bind = parse_bind_config(listen.as_deref(), socket, true)?;
    let (auth, printed_token) =
        resolve_server_auth(&bind, token, token_file, generate_token, no_auth, true)?;
    let resolved_state_dir = if no_persist {
        None
    } else if let Some(dir) = state_dir {
        Some(dir)
    } else {
        Some(default_server_state_dir(
            std::env::var_os("HOME"),
            std::env::var_os("XDG_DATA_HOME"),
        )?)
    };
    let autostart_restart_policy = restart_policy
        .map(Into::into)
        .unwrap_or(mf_protocol::workflow::RestartPolicy::OnFailure);
    let mut initial_flows = Vec::new();
    for spec in flows {
        let (name, executable) = mf_cli::server::multi_flow_hub::parse_flow_spec(&spec)?;
        initial_flows.push(mf_cli::server::multi_flow_hub::InitialFlowSpec {
            name,
            kind: mf_protocol::flows::FlowKind::Workflow,
            executable,
            run_options: mf_tui::run::RunOptions {
                verbose,
                ..Default::default()
            },
            chat_db: None,
            chat_profile: None,
            max_concurrent_runs,
            max_active_sessions: None,
            autostart: false,
            restart_policy: mf_protocol::workflow::RestartPolicy::Never,
        });
    }
    for spec in autostart_flows {
        let (name, executable) = mf_cli::server::multi_flow_hub::parse_flow_spec(&spec)?;
        initial_flows.push(mf_cli::server::multi_flow_hub::InitialFlowSpec {
            name,
            kind: mf_protocol::flows::FlowKind::Workflow,
            executable,
            run_options: mf_tui::run::RunOptions {
                verbose,
                ..Default::default()
            },
            chat_db: None,
            chat_profile: None,
            max_concurrent_runs,
            max_active_sessions: None,
            autostart: true,
            restart_policy: autostart_restart_policy,
        });
    }
    for spec in chat_flows {
        let (name, executable) = mf_cli::server::multi_flow_hub::parse_flow_spec(&spec)?;
        initial_flows.push(mf_cli::server::multi_flow_hub::InitialFlowSpec {
            name,
            kind: mf_protocol::flows::FlowKind::Chat,
            executable,
            run_options: mf_tui::run::RunOptions {
                verbose,
                ..Default::default()
            },
            chat_db: None,
            chat_profile: None,
            max_concurrent_runs: None,
            max_active_sessions,
            autostart: false,
            restart_policy: mf_protocol::workflow::RestartPolicy::Never,
        });
    }
    let mut hub_config = mf_cli::server::multi_flow_hub::MultiFlowHubConfig {
        state_dir: resolved_state_dir,
        initial_flows,
        ..Default::default()
    };
    if let Some(limit) = max_concurrent_runs {
        hub_config.default_max_concurrent_runs = limit.max(1);
    }
    if let Some(limit) = max_active_sessions {
        hub_config.default_max_active_sessions = limit.max(1);
    }
    Ok((hub_config, bind, auth, printed_token))
}

#[cfg(unix)]
fn run_multi_flow_serve(
    hub_config: mf_cli::server::multi_flow_hub::MultiFlowHubConfig,
    bind: mf_cli::server::BindConfig,
    auth: mf_cli::server::auth::AuthConfig,
    print_token: bool,
) -> Result<u8, CliError> {
    run_multi_flow_serve_with(
        hub_config,
        bind,
        auth,
        print_token,
        wait_for_shutdown_signal,
    )
}

#[cfg(unix)]
fn run_multi_flow_serve_with(
    hub_config: mf_cli::server::multi_flow_hub::MultiFlowHubConfig,
    bind: mf_cli::server::BindConfig,
    auth: mf_cli::server::auth::AuthConfig,
    print_token: bool,
    wait: impl FnOnce() -> Result<(), CliError>,
) -> Result<u8, CliError> {
    let (server, hub) = mf_cli::server::RunningServer::start_multi_flow(hub_config, bind, auth)?;
    let mut stderr = io::stderr().lock();
    if let Some(addr) = server.tcp_addr() {
        let _ = writeln!(stderr, "Multi-flow server listening on http://{addr}");
    }
    if let Some(path) = server.unix_path() {
        let _ = writeln!(
            stderr,
            "Multi-flow server listening on unix://{}",
            path.display()
        );
    }
    if print_token && let Some(token) = server.token() {
        let _ = writeln!(stderr, "Bearer token: {token}");
    }
    let flows = hub.list_flows();
    if flows.is_empty() {
        let _ = writeln!(stderr, "Registered flows: (none)");
    } else {
        let summary: Vec<String> = flows
            .iter()
            .map(|f| match &f.workflow {
                Some(wf) if wf.autostart => {
                    format!(
                        "{} ({:?}, autostart: {:?})",
                        f.name, f.kind, wf.restart_policy
                    )
                }
                _ => format!("{} ({:?})", f.name, f.kind),
            })
            .collect();
        let _ = writeln!(stderr, "Registered flows: {}", summary.join(", "));
    }
    let _ = stderr.flush();
    drop(stderr);

    wait()?;
    server.shutdown();
    drop(hub);
    Ok(0)
}

#[cfg(unix)]
fn run_workflow_serve(
    executable: PathBuf,
    options: mf_tui::run::RunOptions,
    autostart: bool,
    restart_policy: mf_protocol::workflow::RestartPolicy,
    bind: mf_cli::server::BindConfig,
    auth: mf_cli::server::auth::AuthConfig,
    print_token: bool,
) -> Result<u8, CliError> {
    run_workflow_serve_with(
        executable,
        options,
        autostart,
        restart_policy,
        bind,
        auth,
        print_token,
        wait_for_shutdown_signal,
    )
}

#[cfg(unix)]
#[allow(clippy::too_many_arguments)]
fn run_workflow_serve_with(
    executable: PathBuf,
    options: mf_tui::run::RunOptions,
    autostart: bool,
    restart_policy: mf_protocol::workflow::RestartPolicy,
    bind: mf_cli::server::BindConfig,
    auth: mf_cli::server::auth::AuthConfig,
    print_token: bool,
    wait: impl FnOnce() -> Result<(), CliError>,
) -> Result<u8, CliError> {
    let mut hub_config = mf_cli::server::workflow_hub::WorkflowHubConfig::new(executable, options);
    hub_config.autostart = autostart;
    hub_config.restart_policy = restart_policy;
    let (server, hub) = mf_cli::server::RunningServer::start_workflow(hub_config, bind, auth)?;
    let mut stderr = io::stderr().lock();
    if let Some(addr) = server.tcp_addr() {
        let _ = writeln!(stderr, "Workflow server listening on http://{addr}");
    }
    if let Some(path) = server.unix_path() {
        let _ = writeln!(
            stderr,
            "Workflow server listening on unix://{}",
            path.display()
        );
    }
    if print_token && let Some(token) = server.token() {
        let _ = writeln!(stderr, "Bearer token: {token}");
    }
    if autostart {
        let _ = writeln!(
            stderr,
            "Autostart enabled (restart policy: {restart_policy:?})"
        );
    }
    let _ = stderr.flush();
    drop(stderr);

    wait()?;
    server.shutdown();
    drop(hub);
    Ok(0)
}

#[cfg(unix)]
fn run_workflow_tui_hosted(
    executable: PathBuf,
    options: mf_tui::run::RunOptions,
    bind: mf_cli::server::BindConfig,
    auth: mf_cli::server::auth::AuthConfig,
) -> Result<u8, CliError> {
    use std::io::IsTerminal;
    use std::os::unix::process::ExitStatusExt;

    if !io::stdin().is_terminal() || !io::stderr().is_terminal() {
        return Err(mf_tui::run::RunError::TerminalRequired.into());
    }
    let hub_config = mf_cli::server::workflow_hub::WorkflowHubConfig::new(executable, options);
    let (server, hub) = mf_cli::server::RunningServer::start_workflow(hub_config, bind, auth)?;
    let info = hub.server_info();
    let initial = hub.start_run(mf_protocol::workflow::StartRunRequest::default(), true)?;
    let endpoint = mf_tui::remote::RemoteEndpoint::parse(&server.endpoint_uri())?;
    let config = mf_tui::remote::RemoteConfig {
        endpoint,
        token: server.token().map(str::to_owned),
        observe: true,
    };
    let ui_result = mf_tui::remote::run_remote_workflow(
        config,
        info,
        mf_tui::remote::AttachMode::LocalEmbedded,
        Some(initial.run_id.clone()),
    );
    server.shutdown();
    ui_result?;

    let Some(outcome) = hub.take_full_outcome(&initial.run_id) else {
        return Ok(0);
    };
    if let Some(error) = &outcome.capture_error {
        let _ = writeln!(
            io::stderr().lock(),
            "workflow stdout capture incomplete: {error}"
        );
    }
    let mut stdout = io::stdout().lock();
    let delivery = stdout
        .write_all(&outcome.stdout)
        .and_then(|()| stdout.flush());
    if let Err(error) = &delivery {
        let _ = writeln!(
            io::stderr().lock(),
            "could not deliver captured workflow stdout: {error}"
        );
    }
    if outcome.interrupted {
        return Ok(130);
    }
    let code = outcome
        .status
        .code()
        .unwrap_or_else(|| 128 + outcome.status.signal().unwrap_or(0)) as u8;
    Ok(if outcome.capture_error.is_some() || delivery.is_err() {
        if outcome.status.success() { 1 } else { code }
    } else {
        code
    })
}

#[cfg(unix)]
fn run_direct(
    executable: PathBuf,
    verbose: u8,
    inputs: Option<String>,
    inputs_file: Option<PathBuf>,
    arguments: Vec<OsString>,
) -> Result<u8, CliError> {
    use std::os::unix::process::ExitStatusExt;
    let path = resolve_program(&executable).with_context(|_| ExecuteSnafu { path: executable })?;
    mf_tui::manifest::read_manifest(&path).with_context(|_| InspectSnafu { path: path.clone() })?;
    let mut command = std::process::Command::new(&path);
    command
        .stdin(std::process::Stdio::null())
        .env_remove(mf_runtime::callback_rpc::LAUNCH_ENV);
    for _ in 0..verbose {
        command.arg("--verbose");
    }
    if let Some(value) = inputs {
        command.arg("--inputs").arg(value);
    }
    if let Some(file) = inputs_file {
        command.arg("--inputs-file").arg(file);
    }
    let status = command
        .args(arguments)
        .status()
        .context(ExecuteSnafu { path })?;
    Ok(status
        .code()
        .unwrap_or_else(|| 128 + status.signal().unwrap_or(0)) as u8)
}

#[cfg(unix)]
fn resolve_program(path: &std::path::Path) -> io::Result<PathBuf> {
    use std::os::unix::fs::PermissionsExt;
    if path.parent().is_some_and(|dir| dir.as_os_str().is_empty()) {
        let paths = std::env::var_os("PATH").unwrap_or_default();
        for dir in std::env::split_paths(&paths) {
            let candidate = dir.join(path);
            if candidate
                .metadata()
                .is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
            {
                return std::path::absolute(candidate);
            }
        }
        return Err(io::ErrorKind::NotFound.into());
    }
    Ok(path.to_owned())
}

fn flows(name: Option<String>) -> Result<u8, CliError> {
    let registry =
        mf_runtime::BuiltinFlowRegistry::from_inventory().map_err(BuiltinFlowError::from)?;
    let Some(name) = name else {
        let mut stdout = io::stdout().lock();
        for (name, _) in registry.iter() {
            writeln!(stdout, "{name}").context(OutputSnafu)?;
        }
        stdout.flush().context(OutputSnafu)?;
        return Ok(0);
    };
    let description = describe_builtin(&registry, &name)?;
    #[cfg(unix)]
    return Ok(mf_tui::run::preview_description(description)?);
    #[cfg(not(unix))]
    {
        let _ = description;
        UnsupportedTuiSnafu.fail()
    }
}

/// Describe a linked built-in Flow without compiling a runner.
fn describe_builtin(
    registry: &mf_runtime::BuiltinFlowRegistry,
    name: &str,
) -> Result<mf_telemetry::description::WorkflowDescription, BuiltinFlowError> {
    let registration = registry.get(name).context(UnknownSnafu {
        name: name.to_owned(),
    })?;
    let definition = (registration.definition)()?;
    let resolved = mf_compiler::resolve_flows(&definition, None)?;
    let plan = mf_compiler::plan_resolved_workflow(&resolved)?;
    Ok(mf_compiler::describe_compiled(&plan)?)
}

#[cfg(unix)]
fn default_server_state_dir(
    home: Option<OsString>,
    data_home: Option<OsString>,
) -> Result<PathBuf, CliError> {
    let home = home.map(PathBuf::from).filter(|path| path.is_absolute());
    #[cfg(target_os = "macos")]
    let directory = {
        let _ = data_home;
        home.map(|home| home.join("Library/Application Support"))
    };
    #[cfg(not(target_os = "macos"))]
    let directory = data_home
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
        .or_else(|| home.map(|home| home.join(".local/share")));
    Ok(directory
        .context(ChatDataDirectorySnafu)?
        .join("miniflow/server"))
}

#[cfg(unix)]
fn default_chat_database(
    home: Option<OsString>,
    data_home: Option<OsString>,
) -> Result<PathBuf, CliError> {
    let home = home.map(PathBuf::from).filter(|path| path.is_absolute());
    #[cfg(target_os = "macos")]
    let directory = {
        let _ = data_home;
        home.map(|home| home.join("Library/Application Support"))
    };
    #[cfg(not(target_os = "macos"))]
    let directory = data_home
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
        .or_else(|| home.map(|home| home.join(".local/share")));
    Ok(directory
        .context(ChatDataDirectorySnafu)?
        .join("miniflow/chat.sqlite"))
}

fn chat_database_help() -> String {
    let help = String::from("SQLite database owned by this chat application.");
    #[cfg(unix)]
    let help =
        match default_chat_database(std::env::var_os("HOME"), std::env::var_os("XDG_DATA_HOME")) {
            Ok(path) => format!("{help} [default: {}]", path.display()),
            Err(_) => format!("{help} User data directory unavailable; specify --chat-db."),
        };
    help
}

fn actor_cache_scopes() -> Result<Vec<(&'static str, PathBuf)>, CliError> {
    if std::env::var_os(ACTOR_CACHE_DIR_ENV).is_some() {
        return Ok(vec![("override", global_actor_cache_root()?)]);
    }
    let mut scopes = Vec::new();
    if let Ok(cwd) = std::env::current_dir()
        && let Some(local_root) = local_actor_cache_root(&cwd)
    {
        scopes.push(("local", local_root));
    }
    let global_root = global_actor_cache_root()?;
    if scopes.iter().all(|(_, existing)| existing != &global_root) {
        scopes.push(("global", global_root));
    }
    Ok(scopes)
}

fn run_actor_command(command: ActorCommand) -> Result<u8, CliError> {
    let scopes = actor_cache_scopes()?;
    let mut stdout = io::stdout().lock();
    match command {
        ActorCommand::List => {
            let mut printed = false;
            for (scope, root) in scopes {
                for actor in list_cached_actors(Some(&root))? {
                    printed = true;
                    writeln!(
                        stdout,
                        "[{scope}] {} ({}) runtime={} size={}B kinds=[{}] path={}",
                        actor.package,
                        actor.fingerprint,
                        actor.runtime_version,
                        actor.size_bytes,
                        actor.kinds.join(", "),
                        actor.binary_path.display()
                    )
                    .context(HelpOutputSnafu)?;
                }
            }
            if !printed {
                writeln!(stdout, "no cached Node Actors").context(HelpOutputSnafu)?;
            }
            Ok(0)
        }
        ActorCommand::Clean => {
            let mut removed = 0usize;
            for (_, root) in scopes {
                removed += clean_cached_actors(Some(&root))?;
            }
            writeln!(stdout, "removed {removed} cached Node Actor(s)").context(HelpOutputSnafu)?;
            Ok(0)
        }
    }
}

fn compile(options: CompileOptions, verbose: bool) -> Result<(), CliError> {
    let mode: CompileMode = options.mode.into();
    #[cfg(unix)]
    if options.bundle_actors && mode != CompileMode::Actor {
        return OptionsSnafu {
            message: "--bundle-actors requires --mode actor",
        }
        .fail();
    }
    let support = mf_cli::support_packages();
    let started = std::time::Instant::now();
    if verbose {
        eprintln!(
            "[verbose] compiling {:?} to {:?} (mode={mode:?}, bundle_actors={}, locked={}, telemetry={}, support={support:?})",
            options.definition,
            options.output,
            options.bundle_actors,
            options.locked,
            options.telemetry
        );
    }
    let project = compile_project_with_mode(
        &CompileRequest {
            definition: &options.definition,
            output: &options.output,
            locked: options.locked,
            build_dir: options.build_dir.as_deref(),
            support: &support,
        },
        &RunnerOptions {
            telemetry: options.telemetry,
        },
        mode,
        &ActorCompileOptions {
            bundle_actors: options.bundle_actors,
            register_core: Some(mfn_core::register_into),
            ..Default::default()
        },
    )?;
    if verbose {
        eprintln!(
            "[verbose] installed {:?} in {:.3}s; build project at {project:?}",
            options.output,
            started.elapsed().as_secs_f64()
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    #[cfg(unix)]
    #[test]
    fn path_search_returns_the_same_file_for_inspection_and_launch() {
        use super::*;
        assert!(
            resolve_program(std::path::Path::new("sh"))
                .unwrap()
                .is_absolute()
        );
        assert!(resolve_program(std::path::Path::new("mf-missing-test-command-7761")).is_err());
    }
    use super::*;

    #[test]
    fn parses_verbose_for_compile_and_direct_run() {
        for args in [
            vec!["mf", "-v", "compile", "flow.json", "--output", "flow"],
            vec!["mf", "run", "./flow", "-v", "--read.path", "data.txt"],
        ] {
            let cli = Cli::try_parse_from(args).unwrap();
            assert_eq!(cli.verbosity(), 1);
            if let Command::Run { tui, .. } = cli.command {
                assert!(!tui);
            }
        }
    }

    #[test]
    fn verbosity_clusters_preserve_option_like_workflow_values() {
        for (flags, expected) in [
            (vec!["-vv"], 2),
            (vec!["-v", "--verbose"], 2),
            (vec!["-vvv"], 3),
            (vec!["-vvvv"], 4),
        ] {
            let cli = Cli::try_parse_from(
                ["mf", "run", "flow"]
                    .into_iter()
                    .chain(flags)
                    .chain(["--read.path", "-vvv"]),
            )
            .unwrap();
            assert_eq!(cli.verbosity(), expected.min(3));
            let Command::Run { arguments, .. } = cli.command else {
                panic!("expected run command");
            };
            assert_eq!(
                arguments,
                ["--read.path", "-vvv"].map(std::ffi::OsString::from)
            );
        }
    }

    #[test]
    fn parses_compile_defaults() {
        let cli = Cli::try_parse_from(["mf", "compile", "flow.json", "--output", "flow"]).unwrap();
        let Command::Compile(options) = cli.command else {
            panic!("expected compile command");
        };
        assert_eq!(options.definition, PathBuf::from("flow.json"));
        assert_eq!(options.output, PathBuf::from("flow"));
        assert!(!options.locked);
        assert!(options.telemetry);
        assert_eq!(options.build_dir, None);
    }

    #[test]
    fn parses_compile_options_in_any_order() {
        for args in [
            [
                "mf",
                "compile",
                "flow.json",
                "--locked",
                "--no-telemetry",
                "--output",
                "flow",
                "--build-dir",
                "build",
            ],
            [
                "mf",
                "compile",
                "--output",
                "flow",
                "--build-dir",
                "build",
                "--no-telemetry",
                "--locked",
                "flow.json",
            ],
        ] {
            let Command::Compile(options) = Cli::try_parse_from(args).unwrap().command else {
                panic!("expected compile command");
            };
            assert_eq!(options.definition, PathBuf::from("flow.json"));
            assert_eq!(options.output, PathBuf::from("flow"));
            assert!(options.locked);
            assert!(!options.telemetry);
            assert_eq!(options.build_dir, Some(PathBuf::from("build")));
        }
    }

    #[test]
    fn rejects_repeated_compile_options() {
        for repeated in [
            &["--locked", "--locked"][..],
            &["--no-telemetry", "--no-telemetry"],
            &["--output", "another"],
            &["--build-dir", "build", "--build-dir", "another"],
        ] {
            let args = ["mf", "compile", "flow.json", "--output", "flow"]
                .into_iter()
                .chain(repeated.iter().copied());
            let error = Cli::try_parse_from(args).unwrap_err();
            assert_eq!(error.kind(), clap::error::ErrorKind::ArgumentConflict);
        }
    }

    #[test]
    fn parses_run_options_in_either_order() {
        for args in [
            ["mf", "run", "./flow", "--tui"],
            ["mf", "run", "--tui", "./flow"],
        ] {
            let Command::Run {
                executable, tui, ..
            } = Cli::try_parse_from(args).unwrap().command
            else {
                panic!("expected run command");
            };
            assert_eq!(executable, PathBuf::from("./flow"));
            assert!(tui);
        }
    }

    #[test]
    fn passes_named_workflow_parameters_after_tui_options() {
        for separator in [false, true] {
            let mut flags = vec!["mf", "run", "./flow", "--tui"];
            if separator {
                flags.push("--");
            }
            flags.extend(["--read.path", "data.txt", "--repeat.count=-2"]);
            let Command::Run { arguments, .. } = Cli::try_parse_from(flags).unwrap().command else {
                panic!("expected run command");
            };
            assert_eq!(
                arguments,
                ["--read.path", "data.txt", "--repeat.count=-2"].map(std::ffi::OsString::from)
            );
        }
        assert!(
            Cli::try_parse_from([
                "mf",
                "run",
                "./flow",
                "--tui",
                "--inputs",
                "{}",
                "--read.path",
                "data.txt"
            ])
            .is_err()
        );
    }

    #[test]
    fn run_options_parse_startup_arguments_and_reject_conflicts() {
        let cli = Cli::try_parse_from(["mf", "run", "./flow", "--tui", "--inputs", "{}"]).unwrap();
        let Command::Run {
            inputs,
            inputs_file,
            ..
        } = cli.command
        else {
            panic!("expected run command");
        };
        assert_eq!(inputs.as_deref(), Some("{}"));
        assert!(inputs_file.is_none());
        for arguments in [
            vec!["--inputs", "{}", "--inputs-file", "args.json"],
            vec!["--inputs", "{}", "--inputs", "{}"],
        ] {
            assert!(
                Cli::try_parse_from(
                    ["mf", "run", "./flow", "--tui"]
                        .into_iter()
                        .chain(arguments)
                )
                .is_err()
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn preview_parses_with_and_without_tui() {
        for tui in [vec![], vec!["--tui"]] {
            let cli =
                Cli::try_parse_from(["mf", "run", "flow", "--preview"].into_iter().chain(tui))
                    .unwrap();
            let Command::Run {
                executable,
                preview,
                arguments,
                ..
            } = cli.command
            else {
                panic!("expected run")
            };
            assert!(preview);
            assert_eq!(executable, PathBuf::from("flow"));
            assert!(arguments.is_empty());
        }
    }

    #[test]
    fn preview_rejects_execution_only_options() {
        for conflicting in [
            vec!["--chat"],
            vec!["--inputs", "{}"],
            vec!["--inputs-file", "args.json"],
            vec!["--task.path", "input"],
        ] {
            let args = ["mf", "run", "flow", "--preview"]
                .into_iter()
                .chain(conflicting.iter().copied());
            let error = Cli::try_parse_from(args).unwrap_err();
            assert_eq!(error.kind(), clap::error::ErrorKind::ArgumentConflict);
        }
    }

    #[test]
    fn parses_flows_listing_and_preview() {
        let Command::Flows { name } = Cli::try_parse_from(["mf", "flows"]).unwrap().command else {
            panic!("expected flows")
        };
        assert!(name.is_none());
        let Command::Flows { name } = Cli::try_parse_from(["mf", "flows", "mf-chat.agent"])
            .unwrap()
            .command
        else {
            panic!("expected flows")
        };
        assert_eq!(name.as_deref(), Some("mf-chat.agent"));
        assert!(Cli::try_parse_from(["mf", "flows", "one", "two"]).is_err());
    }

    #[test]
    fn flows_accepts_the_global_verbose_flag() {
        let cli = Cli::try_parse_from(["mf", "-v", "flows"]).unwrap();
        assert_eq!(cli.verbosity(), 1);
    }

    #[cfg(unix)]
    #[test]
    fn preserves_non_utf8_paths() {
        use std::ffi::OsString;
        use std::os::unix::ffi::OsStringExt;

        let path = OsString::from_vec(b"flow-\xff".to_vec());
        let cli = Cli::try_parse_from([
            OsString::from("mf"),
            "compile".into(),
            path.clone(),
            "--output".into(),
            path.clone(),
            "--build-dir".into(),
            path.clone(),
        ])
        .unwrap();
        let Command::Compile(options) = cli.command else {
            panic!("expected compile command");
        };
        assert_eq!(options.definition, PathBuf::from(&path));
        assert_eq!(options.output, PathBuf::from(&path));
        assert_eq!(options.build_dir, Some(PathBuf::from(&path)));

        let cli = Cli::try_parse_from([
            OsString::from("mf"),
            "run".into(),
            path.clone(),
            "--tui".into(),
        ])
        .unwrap();
        let Command::Run { executable, .. } = cli.command else {
            panic!("expected run command");
        };
        assert_eq!(executable, PathBuf::from(path));
    }
}

#[cfg(test)]
mod chat_tests {
    use super::*;
    #[test]
    fn chat_options_require_explicit_chat() {
        for args in [
            vec!["mf", "run", "flow", "--tui", "--chat-db", "chat.sqlite"],
            vec!["mf", "run", "flow", "--chat-profile", "default"],
            vec!["mf", "run", "flow", "--web"],
            vec!["mf", "run", "flow", "--chat", "--web", "--tui"],
            vec!["mf", "run", "flow", "--web", "--chat", "--preview"],
        ] {
            assert!(Cli::try_parse_from(args).is_err());
        }
        for surface in [vec![], vec!["--tui"], vec!["--web"]] {
            let mut args = vec![
                "mf",
                "run",
                "flow",
                "--chat",
                "--chat-db",
                "chat.sqlite",
                "--chat-profile",
                "work",
            ];
            args.extend_from_slice(&surface);
            args.extend(["--task.path", "input"]);
            let cli = Cli::try_parse_from(args).unwrap();
            let Command::Run {
                chat,
                web,
                chat_db,
                chat_profile,
                arguments,
                ..
            } = cli.command
            else {
                panic!("expected run")
            };
            assert!(chat);
            assert_eq!(web, surface.contains(&"--web"));
            assert_eq!(chat_db, Some(PathBuf::from("chat.sqlite")));
            assert_eq!(chat_profile.as_deref(), Some("work"));
            assert_eq!(arguments.len(), 2);
        }
    }

    #[test]
    fn chat_accepts_default_storage_with_workflow_parameters() {
        let cli = Cli::try_parse_from([
            "mf",
            "run",
            "flow",
            "--chat",
            "--chat-profile",
            "work",
            "--params.model",
            "model",
        ])
        .unwrap();
        let Command::Run {
            chat,
            chat_db,
            arguments,
            ..
        } = cli.command
        else {
            panic!("expected run");
        };
        assert!(chat);
        assert!(chat_db.is_none());
        assert_eq!(arguments, ["--params.model", "model"]);
    }

    #[cfg(unix)]
    #[test]
    fn default_storage_uses_the_platform_user_data_directory() {
        #[cfg(target_os = "macos")]
        let expected = "/home/user/Library/Application Support/miniflow/chat.sqlite";
        #[cfg(not(target_os = "macos"))]
        let expected = "/home/user/.local/share/miniflow/chat.sqlite";
        for data_home in [None, Some(""), Some("relative/data")] {
            assert_eq!(
                default_chat_database(Some("/home/user".into()), data_home.map(Into::into))
                    .unwrap(),
                PathBuf::from(expected),
            );
        }
        for home in [None, Some(""), Some("relative/home")] {
            assert!(matches!(
                default_chat_database(home.map(Into::into), None),
                Err(CliError::ChatDataDirectory),
            ));
        }
        let custom =
            default_chat_database(Some("/home/user".into()), Some("/data".into())).unwrap();
        #[cfg(target_os = "macos")]
        assert_eq!(custom, PathBuf::from(expected));
        #[cfg(not(target_os = "macos"))]
        {
            assert_eq!(custom, PathBuf::from("/data/miniflow/chat.sqlite"));
            assert_eq!(
                default_chat_database(None, Some("/data".into())).unwrap(),
                custom,
            );
        }
    }
}

#[cfg(all(test, unix))]
mod server_cli_tests {
    use super::*;
    use mf_cli::server::{BindConfig, auth::AuthConfig};
    use mf_runtime::{CompiledGraph, ValueType, WorkflowInputSchema, WorkflowManifest};
    use mf_tui::{chat::ChatOptions, run::RunOptions};
    use std::net::{IpAddr, Ipv4Addr, SocketAddr};

    fn elf_with_manifest(manifest: &WorkflowManifest) -> Vec<u8> {
        let payload = manifest.to_bytes().unwrap();
        let names = b"\0.shstrtab\0.mf_manifest\0";
        let count = 3usize;
        let table_end = 64 + count * 64;
        let payload_offset = table_end + names.len();
        let mut bytes = vec![0u8; payload_offset + payload.len()];
        let put16 = |buf: &mut [u8], off: usize, v: u16| {
            buf[off..off + 2].copy_from_slice(&v.to_le_bytes())
        };
        let put32 = |buf: &mut [u8], off: usize, v: u32| {
            buf[off..off + 4].copy_from_slice(&v.to_le_bytes())
        };
        let put64 = |buf: &mut [u8], off: usize, v: u64| {
            buf[off..off + 8].copy_from_slice(&v.to_le_bytes())
        };
        bytes[..7].copy_from_slice(b"\x7fELF\x02\x01\x01");
        put16(&mut bytes, 16, 2);
        put16(&mut bytes, 18, 62);
        put32(&mut bytes, 20, 1);
        put64(&mut bytes, 40, 64);
        put16(&mut bytes, 52, 64);
        put16(&mut bytes, 54, 56);
        put16(&mut bytes, 58, 64);
        put16(&mut bytes, 60, count as u16);
        put16(&mut bytes, 62, 1);
        put32(&mut bytes, 128, 1);
        put32(&mut bytes, 132, 3);
        put64(&mut bytes, 152, table_end as u64);
        put64(&mut bytes, 160, names.len() as u64);
        put32(&mut bytes, 192, 11);
        put32(&mut bytes, 196, 1);
        put64(&mut bytes, 216, payload_offset as u64);
        put64(&mut bytes, 224, payload.len() as u64);
        bytes[table_end..payload_offset].copy_from_slice(names);
        bytes[payload_offset..].copy_from_slice(&payload);
        bytes
    }

    fn workflow_manifest() -> WorkflowManifest {
        WorkflowManifest::from_graph(
            &CompiledGraph {
                definition: serde_json::from_value(serde_json::json!({
                    "version": "2026-10-03",
                    "dependencies": {},
                    "nodes": []
                }))
                .unwrap(),
                execution_order: vec![],
                relations: Default::default(),
                children: Default::default(),
            },
            WorkflowInputSchema::default(),
        )
        .unwrap()
    }

    fn chat_manifest() -> WorkflowManifest {
        let mut manifest = workflow_manifest();
        manifest.definition = serde_json::from_value(serde_json::json!({
            "version": "2026-10-03",
            "dependencies": {},
            "nodes": [{"id": "start", "kind": "builtin.llm", "config": {"model": "fixture-model"}}],
            "outputs": [
                {"name": "append", "node": "start", "port": "append"}
            ]
        }))
        .unwrap();
        manifest.descriptor.input_schema = serde_json::from_value(serde_json::json!({
            "inputs": {
                "start": {
                    "messages": {
                        "type": ValueType::List(Box::new(ValueType::Object)),
                        "required": true
                    }
                }
            },
            "stdin": {}
        }))
        .unwrap();
        manifest.descriptor.description = mf_runtime::describe_graph(&CompiledGraph {
            definition: manifest.definition.clone(),
            execution_order: vec!["start".into()],
            relations: Default::default(),
            children: Default::default(),
        })
        .unwrap();
        manifest
    }

    #[test]
    fn parse_bind_config_handles_listen_socket_defaults_and_invalid_addr() {
        let explicit = parse_bind_config(Some("127.0.0.1:8787"), None, true).unwrap();
        assert_eq!(
            explicit.tcp,
            Some(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 8787))
        );
        assert!(explicit.unix.is_none());

        assert!(matches!(
            parse_bind_config(Some("not-a-socket-addr"), None, true),
            Err(CliError::Options { .. })
        ));

        let unix_only =
            parse_bind_config(None, Some(PathBuf::from("/tmp/mf-bind.sock")), false).unwrap();
        assert!(unix_only.tcp.is_none());
        assert_eq!(unix_only.unix, Some(PathBuf::from("/tmp/mf-bind.sock")));

        let default_loopback = parse_bind_config(None, None, false).unwrap();
        assert_eq!(
            default_loopback.tcp,
            Some(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0))
        );
        assert!(default_loopback.unix.is_none());
    }

    #[test]
    fn read_token_file_and_resolve_client_token_cover_all_sources_and_errors() {
        let dir = tempfile::tempdir().unwrap();
        let missing = dir.path().join("missing.tok");
        let empty = dir.path().join("empty.tok");
        let valid = dir.path().join("valid.tok");
        std::fs::write(&empty, "   \n\t ").unwrap();
        std::fs::write(&valid, "  file-secret-token \n").unwrap();

        assert!(matches!(
            read_token_file(&missing),
            Err(CliError::TokenFile { .. })
        ));
        assert!(matches!(
            read_token_file(&empty),
            Err(CliError::Options { .. })
        ));
        assert_eq!(read_token_file(&valid).unwrap(), "file-secret-token");

        assert_eq!(
            resolve_client_token_with_env(Some("direct".into()), None, None).unwrap(),
            Some("direct".into())
        );
        assert_eq!(
            resolve_client_token_with_env(None, Some(valid), None).unwrap(),
            Some("file-secret-token".into())
        );
        assert!(matches!(
            resolve_client_token_with_env(None, Some(missing), None),
            Err(CliError::TokenFile { .. })
        ));
        assert_eq!(
            resolve_client_token_with_env(None, None, Some("env-token".into())).unwrap(),
            Some("env-token".into())
        );
        assert_eq!(
            resolve_client_token_with_env(None, None, Some("   ".into())).unwrap(),
            None
        );
        assert_eq!(
            resolve_client_token_with_env(None, None, None).unwrap(),
            None
        );
    }

    #[test]
    fn resolve_server_auth_and_web_auth_cover_all_policies() {
        let dir = tempfile::tempdir().unwrap();
        let token_file = dir.path().join("tok");
        std::fs::write(&token_file, "file-token-0123456789abcdef\n").unwrap();

        let loopback = BindConfig::ephemeral_loopback();
        let non_loopback = BindConfig {
            tcp: Some(SocketAddr::new(IpAddr::V4(Ipv4Addr::UNSPECIFIED), 8787)),
            unix: None,
        };

        assert_eq!(
            resolve_server_auth_with_env(&loopback, None, None, false, true, true, None).unwrap(),
            (AuthConfig::Disabled, false)
        );
        assert_eq!(
            resolve_server_auth_with_env(
                &loopback,
                Some("explicit-tok".into()),
                None,
                false,
                false,
                true,
                None
            )
            .unwrap(),
            (AuthConfig::Token("explicit-tok".into()), false)
        );
        assert_eq!(
            resolve_server_auth_with_env(
                &loopback,
                None,
                Some(token_file),
                false,
                false,
                true,
                None
            )
            .unwrap(),
            (
                AuthConfig::Token("file-token-0123456789abcdef".into()),
                false
            )
        );
        let (gen_auth, printed) =
            resolve_server_auth_with_env(&loopback, None, None, true, false, false, None).unwrap();
        assert!(printed);
        assert_eq!(gen_auth.token().map(str::len), Some(64));

        assert_eq!(
            resolve_server_auth_with_env(
                &loopback,
                None,
                None,
                false,
                false,
                true,
                Some("from-env-token".into())
            )
            .unwrap(),
            (AuthConfig::Token("from-env-token".into()), false)
        );

        assert!(matches!(
            resolve_server_auth_with_env(
                &non_loopback,
                None,
                None,
                false,
                false,
                true,
                Some("   ".into())
            ),
            Err(CliError::Options { .. })
        ));

        let (auto_serve, auto_printed) =
            resolve_server_auth_with_env(&loopback, None, None, false, false, true, None).unwrap();
        assert!(auto_printed);
        assert!(auto_serve.token().is_some());

        let (auto_local, local_printed) =
            resolve_server_auth_with_env(&loopback, None, None, false, false, false, None).unwrap();
        assert!(!local_printed);
        assert!(auto_local.token().is_some());

        // Web auth stays disabled on loopback when no auth flags are passed, and enforces auth otherwise.
        assert_eq!(
            resolve_web_auth(&loopback, false, None, None, false, false).unwrap(),
            (AuthConfig::Disabled, false)
        );
        assert_eq!(
            resolve_web_auth(
                &loopback,
                true,
                Some("web-token-0123456789".into()),
                None,
                false,
                false
            )
            .unwrap(),
            (AuthConfig::Token("web-token-0123456789".into()), false)
        );
        assert_eq!(
            resolve_web_auth(
                &non_loopback,
                false,
                Some("public-web-token-0123456789".into()),
                None,
                false,
                false
            )
            .unwrap(),
            (
                AuthConfig::Token("public-web-token-0123456789".into()),
                false
            )
        );
    }

    #[test]
    fn cli_run_rejects_invalid_listener_and_auth_flag_combinations() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("chat.sqlite").display().to_string();

        for args in [
            vec!["mf", "run", "./flow", "--listen", "127.0.0.1:0"],
            vec!["mf", "run", "./flow", "--socket", "/tmp/mf.sock"],
            vec!["mf", "run", "./flow", "--tui", "--token", "secret"],
            vec!["mf", "run", "./flow", "--tui", "--generate-token"],
            vec!["mf", "run", "./flow", "--tui", "--no-auth"],
            vec![
                "mf",
                "run",
                "./flow",
                "--chat",
                "--chat-db",
                db.as_str(),
                "--token",
                "secret",
            ],
        ] {
            let cli = Cli::try_parse_from(args).unwrap();
            assert!(matches!(run(cli), Err(CliError::Options { .. })));
        }
    }

    #[test]
    fn cli_attach_and_serve_dispatch_validate_arguments_and_propagate_errors() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("chat.sqlite").display().to_string();
        let missing_bin = dir.path().join("missing-bin").display().to_string();
        let missing_tok = dir.path().join("missing.tok").display().to_string();
        let missing_sock = format!("unix://{}", dir.path().join("missing.sock").display());

        // Attach CLI parsing and conflict validation.
        let attach_cli = Cli::try_parse_from([
            "mf",
            "attach",
            "http://127.0.0.1:8787",
            "--token",
            "tok",
            "--flow",
            "assistant",
            "--session",
            "s1",
            "--no-observe",
        ])
        .unwrap();
        assert_eq!(attach_cli.verbosity(), 0);
        assert!(
            Cli::try_parse_from([
                "mf",
                "attach",
                "http://127.0.0.1:8787",
                "--token",
                "a",
                "--token-file",
                "b"
            ])
            .is_err()
        );
        assert!(
            Cli::try_parse_from([
                "mf",
                "attach",
                "http://127.0.0.1:8787",
                "--session",
                "s1",
                "--run",
                "r1"
            ])
            .is_err()
        );

        // Attach dispatch errors: invalid URI, missing token file, unreachable endpoint.
        assert!(matches!(
            run(Cli::try_parse_from(["mf", "attach", "ftp://invalid"]).unwrap()),
            Err(CliError::Remote { .. })
        ));
        assert!(matches!(
            run(Cli::try_parse_from([
                "mf",
                "attach",
                missing_sock.as_str(),
                "--token-file",
                missing_tok.as_str()
            ])
            .unwrap()),
            Err(CliError::TokenFile { .. })
        ));
        assert!(matches!(
            run(Cli::try_parse_from([
                "mf",
                "attach",
                missing_sock.as_str(),
                "--token",
                "tok",
                "--run",
                "r1",
                "--no-observe",
            ])
            .unwrap()),
            Err(CliError::Attach { .. })
        ));

        // Chat serve dispatch (with and without --web).
        assert!(matches!(
            run(Cli::try_parse_from([
                "mf",
                "run",
                missing_bin.as_str(),
                "--chat",
                "--serve",
                "--chat-db",
                db.as_str(),
                "--listen",
                "127.0.0.1:0",
                "--no-auth",
            ])
            .unwrap()),
            Err(CliError::Server { .. })
        ));
        assert!(matches!(
            run(Cli::try_parse_from([
                "mf",
                "run",
                missing_bin.as_str(),
                "--chat",
                "--serve",
                "--web",
                "--chat-db",
                db.as_str(),
                "--listen",
                "127.0.0.1:0",
                "--no-auth",
            ])
            .unwrap()),
            Err(CliError::Web { .. } | CliError::Server { .. })
        ));

        // Chat TUI hosted auth error propagation.
        assert!(matches!(
            run(Cli::try_parse_from([
                "mf",
                "run",
                missing_bin.as_str(),
                "--chat",
                "--chat-db",
                db.as_str(),
                "--listen",
                "127.0.0.1:0",
                "--token-file",
                missing_tok.as_str(),
            ])
            .unwrap()),
            Err(CliError::TokenFile { .. })
        ));

        // Workflow serve dispatch and auth error propagation.
        assert!(matches!(
            run(Cli::try_parse_from([
                "mf",
                "run",
                missing_bin.as_str(),
                "--serve",
                "--listen",
                "127.0.0.1:0",
                "--no-auth",
            ])
            .unwrap()),
            Err(CliError::Server { .. })
        ));
        assert!(matches!(
            run(Cli::try_parse_from([
                "mf",
                "run",
                missing_bin.as_str(),
                "--serve",
                "--listen",
                "127.0.0.1:0",
                "--token-file",
                missing_tok.as_str(),
            ])
            .unwrap()),
            Err(CliError::TokenFile { .. })
        ));

        // Workflow TUI hosted auth error propagation.
        assert!(matches!(
            run(Cli::try_parse_from([
                "mf",
                "run",
                missing_bin.as_str(),
                "--tui",
                "--listen",
                "127.0.0.1:0",
                "--token-file",
                missing_tok.as_str(),
            ])
            .unwrap()),
            Err(CliError::TokenFile { .. })
        ));
    }

    #[test]
    fn serve_and_web_launchers_bind_announce_and_shut_down_cleanly() {
        let dir = tempfile::tempdir().unwrap();
        let wf_bin = dir.path().join("wf-serve");
        std::fs::write(&wf_bin, elf_with_manifest(&workflow_manifest())).unwrap();
        let chat_bin = dir.path().join("chat-serve");
        std::fs::write(&chat_bin, elf_with_manifest(&chat_manifest())).unwrap();

        let wf_bind = BindConfig {
            tcp: Some(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0)),
            unix: Some(dir.path().join("wf.sock")),
        };
        assert_eq!(
            run_workflow_serve_with(
                wf_bin,
                RunOptions::default(),
                false,
                mf_protocol::workflow::RestartPolicy::Never,
                wf_bind,
                AuthConfig::generate(),
                true,
                || Ok(()),
            )
            .unwrap(),
            0
        );

        let chat_bind = BindConfig {
            tcp: Some(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0)),
            unix: Some(dir.path().join("chat.sock")),
        };
        let chat_opts = ChatOptions {
            database_path: dir.path().join("chat-serve.sqlite"),
            profile: "default".into(),
            run: RunOptions::default(),
        };
        assert_eq!(
            run_chat_serve_with(
                chat_bin.clone(),
                chat_opts,
                chat_bind,
                AuthConfig::generate(),
                true,
                None,
                || Ok(()),
            )
            .unwrap(),
            0
        );

        let web_opts = ChatOptions {
            database_path: dir.path().join("chat-web.sqlite"),
            profile: "default".into(),
            run: RunOptions::default(),
        };
        assert_eq!(
            run_chat_web_with(
                chat_bin,
                web_opts,
                BindConfig::ephemeral_loopback(),
                AuthConfig::generate(),
                true,
                axum::Router::new(),
                || Ok(()),
            )
            .unwrap(),
            0
        );
    }

    #[cfg(unix)]
    #[test]
    fn serve_subcommand_parses_options_and_starts_multi_flow_server() {
        use mf_cli::server::{
            BindConfig,
            auth::AuthConfig,
            multi_flow_hub::{InitialFlowSpec, MultiFlowHubConfig},
        };
        use mf_protocol::flows::FlowKind;
        use mf_tui::run::RunOptions;

        let cli = Cli::try_parse_from([
            "mf",
            "serve",
            "--flow",
            "a=/tmp/a",
            "--chat-flow",
            "b=/tmp/b",
            "--no-persist",
            "--listen",
            "127.0.0.1:8787",
            "--generate-token",
            "--max-concurrent-runs",
            "8",
            "--max-active-sessions",
            "6",
            "-vv",
        ])
        .unwrap();
        assert_eq!(cli.verbosity(), 2);
        let Command::Serve {
            flows,
            chat_flows,
            no_persist,
            state_dir,
            max_concurrent_runs,
            max_active_sessions,
            listen,
            generate_token,
            ..
        } = cli.command
        else {
            panic!("expected serve command");
        };
        assert_eq!(flows, vec!["a=/tmp/a"]);
        assert_eq!(chat_flows, vec!["b=/tmp/b"]);
        assert!(no_persist);
        assert!(state_dir.is_none());
        assert_eq!(max_concurrent_runs, Some(8));
        assert_eq!(max_active_sessions, Some(6));
        assert_eq!(listen.as_deref(), Some("127.0.0.1:8787"));
        assert!(generate_token);

        assert!(
            Cli::try_parse_from(["mf", "serve", "--state-dir", "/tmp/state", "--no-persist"])
                .is_err()
        );

        let dir = tempfile::tempdir().unwrap();
        let wf_bin = dir.path().join("wf-serve");
        std::fs::write(&wf_bin, elf_with_manifest(&workflow_manifest())).unwrap();
        let chat_bin = dir.path().join("chat-serve");
        std::fs::write(&chat_bin, elf_with_manifest(&chat_manifest())).unwrap();

        let hub_config = MultiFlowHubConfig {
            state_dir: Some(dir.path().join("state")),
            initial_flows: vec![
                InitialFlowSpec {
                    name: "wf".into(),
                    kind: FlowKind::Workflow,
                    executable: wf_bin.clone(),
                    run_options: RunOptions::default(),
                    chat_db: None,
                    chat_profile: None,
                    max_concurrent_runs: None,
                    max_active_sessions: None,
                    autostart: false,
                    restart_policy: mf_protocol::workflow::RestartPolicy::Never,
                },
                InitialFlowSpec {
                    name: "chat".into(),
                    kind: FlowKind::Chat,
                    executable: chat_bin.clone(),
                    run_options: RunOptions::default(),
                    chat_db: None,
                    chat_profile: None,
                    max_concurrent_runs: None,
                    max_active_sessions: None,
                    autostart: false,
                    restart_policy: mf_protocol::workflow::RestartPolicy::Never,
                },
            ],
            ..Default::default()
        };
        assert_eq!(
            run_multi_flow_serve_with(
                hub_config,
                BindConfig::ephemeral_loopback(),
                AuthConfig::generate(),
                true,
                || Ok(()),
            )
            .unwrap(),
            0
        );

        let (prepared, bind, auth, printed) = prepare_serve_config(
            2,
            vec![format!("wf={}", wf_bin.display())],
            vec![],
            None,
            vec![format!("chat={}", chat_bin.display())],
            None,
            false,
            Some(5),
            Some(3),
            None,
            Some(dir.path().join("serve.sock")),
            None,
            None,
            false,
            true,
        )
        .unwrap();
        assert_eq!(prepared.initial_flows.len(), 2);
        assert_eq!(prepared.default_max_concurrent_runs, 5);
        assert_eq!(prepared.default_max_active_sessions, 3);
        assert!(prepared.state_dir.is_some());
        assert!(bind.unix.is_some());
        assert_eq!(auth, AuthConfig::Disabled);
        assert!(!printed);

        let (empty_cfg, empty_bind, empty_auth, _) = prepare_serve_config(
            0,
            vec![],
            vec![],
            None,
            vec![],
            None,
            true,
            None,
            None,
            None,
            Some(dir.path().join("empty.sock")),
            None,
            None,
            false,
            true,
        )
        .unwrap();
        assert!(empty_cfg.state_dir.is_none());
        assert_eq!(
            run_multi_flow_serve_with(empty_cfg, empty_bind, empty_auth, false, || Ok(())).unwrap(),
            0
        );

        let (explicit_cfg, _, _, _) = prepare_serve_config(
            0,
            vec![],
            vec![format!("resident={}", wf_bin.display())],
            Some(CliRestartPolicy::Always),
            vec![],
            Some(dir.path().join("custom-state")),
            false,
            None,
            None,
            None,
            None,
            None,
            None,
            false,
            true,
        )
        .unwrap();
        assert_eq!(
            explicit_cfg.state_dir,
            Some(dir.path().join("custom-state"))
        );
        assert_eq!(explicit_cfg.initial_flows.len(), 1);
        assert!(explicit_cfg.initial_flows[0].autostart);
        assert_eq!(
            explicit_cfg.initial_flows[0].restart_policy,
            mf_protocol::workflow::RestartPolicy::Always
        );
        let default_dir = default_server_state_dir(
            Some(OsString::from("/tmp/home")),
            Some(OsString::from("/tmp/xdg")),
        )
        .unwrap();
        assert!(default_dir.ends_with("miniflow/server"));
        assert!(default_server_state_dir(None, None).is_err());

        // Autostart CLI flag validation for `mf serve` and `mf run --serve`.
        let serve_autostart = Cli::try_parse_from([
            "mf",
            "serve",
            "--autostart-flow",
            "daemon=/tmp/daemon",
            "--restart-policy",
            "on_failure",
        ])
        .unwrap();
        assert!(matches!(
            serve_autostart.command,
            Command::Serve {
                ref autostart_flows,
                restart_policy: Some(CliRestartPolicy::OnFailure),
                ..
            } if autostart_flows == &vec!["daemon=/tmp/daemon".to_owned()]
        ));
        assert!(
            Cli::try_parse_from(["mf", "serve", "--restart-policy", "always"]).is_err(),
            "--restart-policy requires --autostart-flow"
        );

        let run_autostart = Cli::try_parse_from([
            "mf",
            "run",
            "/tmp/wf",
            "--serve",
            "--autostart",
            "--restart-policy",
            "always",
        ])
        .unwrap();
        assert!(matches!(
            run_autostart.command,
            Command::Run {
                serve: true,
                autostart: true,
                restart_policy: Some(CliRestartPolicy::Always),
                ..
            }
        ));
        assert!(
            Cli::try_parse_from(["mf", "run", "/tmp/wf", "--autostart"]).is_err(),
            "--autostart requires --serve"
        );
        assert!(
            Cli::try_parse_from([
                "mf",
                "run",
                "/tmp/wf",
                "--serve",
                "--restart-policy",
                "always"
            ])
            .is_err(),
            "--restart-policy requires --autostart"
        );
        assert!(
            Cli::try_parse_from(["mf", "run", "/tmp/wf", "--serve", "--chat", "--autostart"])
                .is_err(),
            "--autostart conflicts with --chat"
        );
        assert_eq!(
            mf_protocol::workflow::RestartPolicy::from(CliRestartPolicy::Never),
            mf_protocol::workflow::RestartPolicy::Never
        );
        assert_eq!(
            mf_protocol::workflow::RestartPolicy::from(CliRestartPolicy::OnFailure),
            mf_protocol::workflow::RestartPolicy::OnFailure
        );
        assert_eq!(
            mf_protocol::workflow::RestartPolicy::from(CliRestartPolicy::Always),
            mf_protocol::workflow::RestartPolicy::Always
        );

        // Exercise autostart startup banners in both single-flow and multi-flow serve launchers.
        let autostart_exe = dir.path().join("autostart-runner");
        let manifest_file = dir.path().join("autostart.manifest");
        let source_file = dir.path().join("autostart.rs");
        std::fs::write(&manifest_file, workflow_manifest().to_bytes().unwrap()).unwrap();
        std::fs::write(
            &source_file,
            format!(
                r#"#[used]
#[cfg_attr(target_os = "linux", unsafe(link_section = ".mf_manifest"))]
#[cfg_attr(target_os = "macos", unsafe(link_section = "__DATA,__mf_manifest"))]
static MANIFEST: [u8; include_bytes!({manifest_file:?}).len()] = *include_bytes!({manifest_file:?});
fn main() {{ std::hint::black_box(&MANIFEST); }}
"#
            ),
        )
        .unwrap();
        let compile_status = std::process::Command::new("rustc")
            .arg(&source_file)
            .args(["--crate-name", "autostart_fixture", "-o"])
            .arg(&autostart_exe)
            .status()
            .unwrap();
        assert!(compile_status.success());

        assert_eq!(
            run_workflow_serve_with(
                autostart_exe.clone(),
                RunOptions::default(),
                true,
                mf_protocol::workflow::RestartPolicy::Never,
                BindConfig::ephemeral_loopback(),
                AuthConfig::Disabled,
                false,
                || Ok(()),
            )
            .unwrap(),
            0
        );
        let autostart_hub_cfg = MultiFlowHubConfig {
            state_dir: None,
            initial_flows: vec![InitialFlowSpec {
                name: "resident".into(),
                kind: FlowKind::Workflow,
                executable: autostart_exe,
                run_options: RunOptions::default(),
                chat_db: None,
                chat_profile: None,
                max_concurrent_runs: None,
                max_active_sessions: None,
                autostart: true,
                restart_policy: mf_protocol::workflow::RestartPolicy::Never,
            }],
            ..Default::default()
        };
        assert_eq!(
            run_multi_flow_serve_with(
                autostart_hub_cfg,
                BindConfig::ephemeral_loopback(),
                AuthConfig::Disabled,
                false,
                || Ok(()),
            )
            .unwrap(),
            0
        );
    }

    #[test]
    fn parses_actor_compile_mode_bundle_and_subcommands() {
        let default_compile =
            Cli::try_parse_from(["mf", "compile", "flow.json", "--output", "./flow"]).unwrap();
        assert!(matches!(
            default_compile.command,
            Command::Compile(CompileOptions {
                mode: CliCompileMode::Static,
                bundle_actors: false,
                ..
            })
        ));

        let actor_compile = Cli::try_parse_from([
            "mf",
            "compile",
            "flow.json",
            "--output",
            "./flow",
            "--mode",
            "actor",
            "--bundle-actors",
        ])
        .unwrap();
        assert!(matches!(
            actor_compile.command,
            Command::Compile(CompileOptions {
                mode: CliCompileMode::Actor,
                bundle_actors: true,
                ..
            })
        ));

        let actor_list = Cli::try_parse_from(["mf", "actor", "list"]).unwrap();
        assert!(matches!(
            actor_list.command,
            Command::Actor {
                command: ActorCommand::List
            }
        ));

        let actor_clean = Cli::try_parse_from(["mf", "actor", "clean"]).unwrap();
        assert!(matches!(
            actor_clean.command,
            Command::Actor {
                command: ActorCommand::Clean
            }
        ));

        let serve_actor =
            Cli::try_parse_from(["mf", "serve", "--default-compile-mode", "actor"]).unwrap();
        assert!(matches!(
            serve_actor.command,
            Command::Serve {
                default_compile_mode: CliCompileMode::Actor,
                ..
            }
        ));
    }
}
