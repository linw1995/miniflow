//! Local browser presentation for a CLI-owned chat host.

mod history;
mod http;
mod preview;
#[cfg(test)]
mod tests;
mod workbench;

use mf_chat::ChatHost;
use snafu::{ResultExt, Snafu};
use std::{io, net::Ipv4Addr, path::PathBuf};
use tokio::net::TcpListener;

#[derive(Debug, Snafu)]
pub enum Error {
    #[snafu(display("could not {operation}: {source}"))]
    Io {
        operation: String,
        source: io::Error,
    },
}

pub struct WebChat {
    assets: PathBuf,
}

impl WebChat {
    /// Resolve the assets shipped with this CLI, never files from the caller's working directory.
    pub fn installed() -> Result<Self, Error> {
        let exe = std::env::current_exe()
            .and_then(|p| p.canonicalize())
            .context(IoSnafu {
                operation: "locate the installed mf executable",
            })?;
        Self::from_assets(exe.with_file_name("../share/miniflow/chat-web"))
    }

    fn from_assets(path: PathBuf) -> Result<Self, Error> {
        let assets = path.canonicalize().with_context(|_| IoSnafu {
            operation: format!(
                "open web assets at {} (from source, run scripts/build-chat-web.sh first)",
                path.display()
            ),
        })?;
        for file in ["index.html", "boot.js", "chat.js", "chat_bg.wasm"] {
            std::fs::File::open(assets.join(file)).with_context(|_| IoSnafu {
                operation: format!("open web asset {file}"),
            })?;
        }
        Ok(Self { assets })
    }

    /// Serve until Ctrl+C. Dropping the workbench releases the host and its database lock.
    #[tokio::main]
    pub async fn run(self, host: ChatHost, workflow: String, profile: String) -> Result<(), Error> {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
            .await
            .context(IoSnafu {
                operation: "bind local web listener",
            })?;
        http::serve(
            listener,
            self.assets,
            workbench::Workbench::new(host, workflow, profile),
        )
        .await
        .context(IoSnafu {
            operation: "serve local chat",
        })
    }
}
