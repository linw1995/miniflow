mod streaming;

use crate::{LlmExecutionError, NormalizeResponseSnafu, ToolCallDelta, UsageMetadataSnafu};
use bytes::Bytes;
use reqwest::header::{HeaderValue, USER_AGENT};
use rig_core::{
    completion::Usage,
    http_client::{
        Error, HttpClientExt, LazyBody, MultipartForm, Request, Response, Result, StreamingResponse,
    },
    wasm_compat::WasmCompatSend,
};
use rig_reqwest::ReqwestClient;
use serde::Deserialize;
use serde_json::Value;
use snafu::ResultExt;
use std::{
    future::Future,
    sync::{Arc, Mutex},
};

#[derive(Clone)]
pub struct TerminalTransport {
    inner: ReqwestClient,
    user_agent: HeaderValue,
    usage: Arc<Mutex<Option<Usage>>>,
    tool_arguments: Option<Arc<ToolArgumentDeltas>>,
}

struct ToolArgumentDeltas {
    model_call_id: String,
    pending: Mutex<Vec<ToolCallDelta>>,
}

impl TerminalTransport {
    pub fn new(
        inner: ReqwestClient,
        user_agent: HeaderValue,
        streaming_tool_call: Option<&str>,
    ) -> Self {
        Self {
            inner,
            user_agent,
            usage: Arc::new(Mutex::new(None)),
            tool_arguments: streaming_tool_call.map(|call| {
                Arc::new(ToolArgumentDeltas {
                    model_call_id: call.into(),
                    pending: Mutex::default(),
                })
            }),
        }
    }

    fn apply_user_agent<B>(&self, mut request: Request<B>) -> Request<B> {
        request
            .headers_mut()
            .insert(USER_AGENT, self.user_agent.clone());
        request
    }

    pub fn take_tool_arguments(&self) -> Vec<ToolCallDelta> {
        self.tool_arguments
            .as_ref()
            .map_or_else(Vec::new, |arguments| {
                std::mem::take(&mut *arguments.pending.lock().unwrap())
            })
    }

    pub fn usage(&self) -> Option<Usage> {
        *self.usage.lock().unwrap()
    }
}

#[derive(Deserialize)]
struct WireUsage {
    prompt_tokens: Option<u64>,
    completion_tokens: Option<u64>,
    total_tokens: Option<u64>,
}

fn normalize(
    bytes: Bytes,
    usage: &Mutex<Option<Usage>>,
) -> std::result::Result<Bytes, LlmExecutionError> {
    let Ok(mut reply) = serde_json::from_slice::<Value>(&bytes) else {
        return Ok(bytes);
    };
    let Some(object) = reply.as_object_mut() else {
        return Ok(bytes);
    };
    let Some(counters) = object
        .get("usage")
        .filter(|value| !value.is_null())
        .cloned()
    else {
        return Ok(bytes);
    };
    let counters: WireUsage = serde_json::from_value(counters).context(UsageMetadataSnafu)?;
    let mut normalized = Usage::new();
    normalized.input_tokens = counters.prompt_tokens;
    normalized.output_tokens = counters.completion_tokens;
    normalized.total_tokens = counters.total_tokens;
    *usage.lock().unwrap() = Some(normalized);
    if counters.prompt_tokens.is_some()
        && counters.completion_tokens.is_some()
        && counters.total_tokens.is_some()
    {
        return Ok(bytes);
    }
    // Rig's Chat DTO requires all wire counts; carry optional counts separately instead of inventing zeroes.
    object.remove("usage");
    serde_json::to_vec(&reply)
        .context(NormalizeResponseSnafu)
        .map(Bytes::from)
}

impl HttpClientExt for TerminalTransport {
    fn send(
        &self,
        request: Request<Bytes>,
    ) -> impl Future<Output = Result<Response<LazyBody>>> + WasmCompatSend + 'static {
        let inner = self.inner.clone();
        let request = self.apply_user_agent(request);
        let usage = self.usage.clone();
        async move {
            let response = inner.send(request).await?;
            let successful = response.status().is_success();
            let (parts, body) = response.into_parts();
            let body: LazyBody = Box::pin(async move {
                let bytes = body.await?;
                let bytes = if successful {
                    normalize(bytes, &usage).map_err(Error::permanent)?
                } else {
                    // Keep the original error body while retaining any valid reported counters.
                    let _ = normalize(bytes.clone(), &usage);
                    bytes
                };
                Ok(bytes)
            });
            Ok(Response::from_parts(parts, body))
        }
    }

    fn send_multipart(
        &self,
        request: Request<MultipartForm>,
    ) -> impl Future<Output = Result<Response<LazyBody>>> + WasmCompatSend + 'static {
        let request = self.apply_user_agent(request);
        self.inner.send_multipart(request)
    }

    fn send_streaming(
        &self,
        request: Request<Bytes>,
    ) -> impl Future<Output = Result<StreamingResponse>> + WasmCompatSend {
        let request = self.apply_user_agent(request);
        let response = self.inner.send_streaming(request);
        let usage = self.usage.clone();
        let tool_arguments = self.tool_arguments.clone();
        async move {
            let response = response.await?;
            if !response.status().is_success() {
                return Ok(response);
            }
            Ok(response.map(|body| streaming::normalize_stream(body, usage, tool_arguments)))
        }
    }
}
