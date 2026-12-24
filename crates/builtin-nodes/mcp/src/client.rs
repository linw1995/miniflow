use crate::{
    ClientInitializationSnafu, InitializeSnafu, McpExecutionError, ResolvedConfig, ServiceCallSnafu,
};
use reqwest::header::{HeaderName, HeaderValue};
use rmcp::{
    ClientHandler, RoleClient,
    model::{ClientCapabilities, ClientConfig, Implementation, ProgressNotificationParam},
    service::{NotificationContext, RunningService, serve_client},
    transport::{
        StreamableHttpClientTransport, TransportAdapterIdentity,
        streamable_http_client::{StreamableHttpClientTransportConfig, StreamableHttpError},
    },
};
use snafu::ResultExt;
use std::{
    collections::HashMap,
    sync::{Arc, OnceLock},
    time::Duration,
};
use tokio::sync::mpsc;

const CLOSE_TIMEOUT: Duration = Duration::from_millis(250);

pub(crate) struct McpClientHandler {
    progress_tx: Option<mpsc::Sender<String>>,
}

impl McpClientHandler {
    fn new(progress_tx: Option<mpsc::Sender<String>>) -> Self {
        Self { progress_tx }
    }
}

impl ClientHandler for McpClientHandler {
    fn get_info(&self) -> ClientConfig {
        ClientConfig::new(
            ClientCapabilities::default(),
            Implementation::new("miniflow", env!("CARGO_PKG_VERSION")),
        )
    }

    async fn on_progress(
        &self,
        params: ProgressNotificationParam,
        _context: NotificationContext<RoleClient>,
    ) {
        let Some(tx) = &self.progress_tx else {
            return;
        };
        let message = format_progress(&params);
        let _ = tx.try_send(message);
    }
}

pub(crate) fn format_progress(params: &ProgressNotificationParam) -> String {
    let ratio = match params.total {
        Some(total) if total.is_finite() && total > 0.0 => {
            format!(
                "{}/{}",
                format_progress_number(params.progress),
                format_progress_number(total)
            )
        }
        _ => format_progress_number(params.progress),
    };
    match params
        .message
        .as_deref()
        .map(str::trim)
        .filter(|message| !message.is_empty())
    {
        Some(message) => format!("[{ratio}] {message}"),
        None => format!("progress: {ratio}"),
    }
}

fn format_progress_number(value: f64) -> String {
    if value.is_finite() && value.fract() == 0.0 {
        format!("{value:.0}")
    } else {
        value.to_string()
    }
}

#[derive(Default)]
pub(crate) struct McpClient {
    http: OnceLock<Result<reqwest::Client, Arc<reqwest::Error>>>,
}

impl McpClient {
    fn http_client(&self) -> Result<reqwest::Client, McpExecutionError> {
        self.http
            .get_or_init(|| {
                reqwest::Client::builder()
                    .redirect(reqwest::redirect::Policy::none())
                    .retry(reqwest::retry::never())
                    // A prepared node can outlive the Tokio reactor of an earlier execution scope.
                    .pool_max_idle_per_host(0)
                    .build()
                    .map_err(Arc::new)
            })
            .as_ref()
            .cloned()
            .map_err(Arc::clone)
            .context(ClientInitializationSnafu)
    }

    pub(crate) async fn connect(
        &self,
        resolved: &ResolvedConfig,
        operation: &'static str,
        progress_tx: Option<mpsc::Sender<String>>,
    ) -> Result<RunningService<RoleClient, McpClientHandler>, McpExecutionError> {
        let client = self.http_client()?;
        let token = resolved.resolve_token()?;
        let mut custom_headers: HashMap<HeaderName, HeaderValue> =
            HashMap::with_capacity(resolved.headers.len());
        for (name, value) in &resolved.headers {
            custom_headers.insert(name.clone(), value.clone());
        }

        let mut transport_config =
            StreamableHttpClientTransportConfig::with_uri(resolved.endpoint.clone())
                .custom_headers(custom_headers);
        if let Some(token) = token {
            transport_config = transport_config.auth_header(token);
        }

        let transport: StreamableHttpClientTransport<reqwest::Client> =
            StreamableHttpClientTransport::with_client(client, transport_config);
        serve_client::<
            McpClientHandler,
            StreamableHttpClientTransport<reqwest::Client>,
            StreamableHttpError<reqwest::Error>,
            TransportAdapterIdentity,
        >(McpClientHandler::new(progress_tx), transport)
        .await
        .map_err(Box::new)
        .context(InitializeSnafu { operation })
    }
}

pub(crate) async fn close_service(service: RunningService<RoleClient, McpClientHandler>) {
    // Best-effort bounded session cleanup so slow DELETE responses never stall workflow completion.
    let _ = tokio::time::timeout(CLOSE_TIMEOUT, service.cancel()).await;
}

pub(crate) fn map_service_error(
    operation: &'static str,
    source: rmcp::ServiceError,
) -> McpExecutionError {
    ServiceCallSnafu { operation }.into_error(Box::new(source))
}

use snafu::IntoError;

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn format_progress_handles_totals_fractions_and_missing_messages() {
        let bare: ProgressNotificationParam = serde_json::from_value(json!({
            "progressToken": 1,
            "progress": 1.5
        }))
        .unwrap();
        assert_eq!(format_progress(&bare), "progress: 1.5");

        let full: ProgressNotificationParam = serde_json::from_value(json!({
            "progressToken": 1,
            "progress": 2.0,
            "total": 4.0,
            "message": "  working  "
        }))
        .unwrap();
        assert_eq!(format_progress(&full), "[2/4] working");
    }
}
