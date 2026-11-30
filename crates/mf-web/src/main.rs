mod history;
mod http;
#[cfg(test)]
mod tests;
mod workbench;

use clap::Parser;
use mf_chat::{ChatHost, HostConfig, WorkflowProfile};
use snafu::{ResultExt, Snafu};
use std::{net::Ipv4Addr, path::PathBuf};

#[derive(Parser)]
#[command(about = "Run a trusted embedded chat Flow in a local Ely web workbench")]
struct Options {
    /// The chat Flow definition. Only the owner can choose a Flow or its inputs.
    #[arg(long)]
    flow: PathBuf,
    /// SQLite database owned exclusively by this process.
    #[arg(long)]
    database: PathBuf,
    /// Directory produced by scripts/build-chat-web.sh.
    #[arg(long, default_value = "target/chat-web")]
    assets: PathBuf,
    #[arg(long, default_value = "default")]
    profile: String,
    /// Optional server-side JSON object keyed by qualified workflow input name.
    #[arg(long)]
    inputs: Option<PathBuf>,
    /// Loopback port; zero lets the OS choose an available port.
    #[arg(long, default_value_t = 0)]
    port: u16,
}

#[derive(Debug, Snafu)]
enum Error {
    #[snafu(transparent)]
    Chat { source: mf_chat::ChatError },
    #[snafu(transparent)]
    Parameters {
        source: mf_runtime::WorkflowInputError,
    },
    #[snafu(display("could not {operation}: {source}"))]
    Io {
        operation: String,
        source: std::io::Error,
    },
}

#[tokio::main]
async fn main() -> snafu::Report<Error> {
    run(Options::parse()).await.into()
}

struct Prepared {
    assets: PathBuf,
    workbench: workbench::Workbench,
    listener: tokio::net::TcpListener,
}

async fn run(options: Options) -> Result<(), Error> {
    let Prepared {
        assets,
        workbench,
        listener,
    } = prepare(options).await?;
    http::serve(listener, assets, workbench)
        .await
        .context(IoSnafu {
            operation: "serve local chat",
        })
}

async fn prepare(options: Options) -> Result<Prepared, Error> {
    let assets = options.assets.canonicalize().with_context(|_| IoSnafu {
        operation: format!(
            "open web assets at {} (run scripts/build-chat-web.sh first)",
            options.assets.display()
        ),
    })?;
    for file in ["index.html", "boot.js", "chat.js", "chat_bg.wasm"] {
        std::fs::File::open(assets.join(file)).with_context(|_| IoSnafu {
            operation: format!("open web asset {file}"),
        })?;
    }
    let parameters =
        match options.inputs {
            Some(path) => mf_runtime::WorkflowArguments::from_json(
                &std::fs::read(&path).with_context(|_| IoSnafu {
                    operation: format!("read {}", path.display()),
                })?,
            )?,
            None => Default::default(),
        };
    let profile = WorkflowProfile::from_path(&options.profile, &options.flow, parameters)?;
    let host = ChatHost::open(options.database, HostConfig::new(profile))?;
    let workflow = options
        .flow
        .file_stem()
        .unwrap_or_default()
        .to_string_lossy()
        .into_owned();
    let state = workbench::Workbench::new(host, workflow, options.profile);
    let listener = tokio::net::TcpListener::bind((Ipv4Addr::LOCALHOST, options.port))
        .await
        .context(IoSnafu {
            operation: "bind local web listener",
        })?;
    Ok(Prepared {
        assets,
        workbench: state,
        listener,
    })
}
