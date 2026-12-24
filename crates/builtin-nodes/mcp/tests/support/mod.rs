#![allow(dead_code)]

use serde_json::{Value, json};
use std::{
    collections::BTreeMap,
    io::{Read, Write},
    net::TcpListener,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    thread::{self, JoinHandle},
    time::Duration,
};

#[derive(Clone, Debug)]
pub struct CapturedRequest {
    pub method: String,
    pub path: String,
    pub headers: BTreeMap<String, String>,
    pub body: Option<Value>,
}

#[derive(Clone, Debug)]
pub struct ProgressEvent {
    pub progress: f64,
    pub total: Option<f64>,
    pub message: Option<String>,
    pub delay: Duration,
}

#[derive(Clone, Debug)]
pub enum ToolOutcome {
    Json(Value),
    Sse {
        progress: Vec<ProgressEvent>,
        result: Value,
    },
    JsonRpcError {
        code: i64,
        message: String,
    },
    HttpError {
        status: u16,
        body: String,
    },
    Redirect {
        location: String,
    },
    Delay {
        duration: Duration,
        result: Value,
    },
}

pub type CallHandler = Box<dyn Fn(&str, &Value) -> ToolOutcome + Send + Sync>;

pub struct McpMockConfig {
    pub session_id: Option<String>,
    pub require_bearer: Option<String>,
    pub tool_pages: Vec<Vec<Value>>,
    pub call_handler: CallHandler,
    pub init_delay: Duration,
    pub init_redirect: Option<String>,
}

impl Default for McpMockConfig {
    fn default() -> Self {
        Self {
            session_id: Some("mock-session-1".into()),
            require_bearer: None,
            tool_pages: vec![vec![json!({
                "name": "echo",
                "description": "Echo back the message.",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "message": {"type": "string"}
                    },
                    "required": ["message"]
                }
            })]],
            call_handler: Box::new(|name, args| {
                let text = args.get("message").and_then(Value::as_str).unwrap_or(name);
                ToolOutcome::Json(json!({
                    "content": [{"type": "text", "text": text}],
                    "isError": false
                }))
            }),
            init_delay: Duration::ZERO,
            init_redirect: None,
        }
    }
}

pub struct McpMockServer {
    pub endpoint: String,
    requests: Arc<Mutex<Vec<CapturedRequest>>>,
    stop: Arc<AtomicBool>,
    worker: Option<JoinHandle<()>>,
}

impl McpMockServer {
    pub fn start(config: McpMockConfig) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let endpoint = format!("http://{}/mcp", listener.local_addr().unwrap());
        let requests = Arc::new(Mutex::new(Vec::new()));
        let captured = requests.clone();
        let stop = Arc::new(AtomicBool::new(false));
        let shutdown = stop.clone();
        let config = Arc::new(config);

        let worker = thread::spawn(move || {
            let mut handlers: Vec<JoinHandle<()>> = Vec::new();
            while !shutdown.load(Ordering::SeqCst) {
                let (socket, _) = match listener.accept() {
                    Ok(connection) => connection,
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(2));
                        continue;
                    }
                    Err(error) => panic!("mock MCP accept failed: {error}"),
                };
                let config = Arc::clone(&config);
                let captured = Arc::clone(&captured);
                let shutdown = Arc::clone(&shutdown);
                handlers.push(thread::spawn(move || {
                    handle_connection(socket, &config, &captured, &shutdown);
                }));
            }
            for handle in handlers {
                let _ = handle.join();
            }
        });

        Self {
            endpoint,
            requests,
            stop,
            worker: Some(worker),
        }
    }

    pub fn requests(&self) -> Vec<CapturedRequest> {
        self.requests.lock().unwrap().clone()
    }
}

impl Drop for McpMockServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

fn handle_connection(
    mut socket: std::net::TcpStream,
    config: &McpMockConfig,
    captured: &Arc<Mutex<Vec<CapturedRequest>>>,
    shutdown: &Arc<AtomicBool>,
) {
    let _ = socket.set_nonblocking(false);
    let _ = socket.set_read_timeout(Some(Duration::from_secs(5)));
    let Some(request) = read_http_request(&mut socket) else {
        return;
    };
    captured.lock().unwrap().push(request.clone());

    if let Some(expected) = &config.require_bearer {
        let auth = request.headers.get("authorization").map(String::as_str);
        if auth != Some(format!("Bearer {expected}").as_str()) {
            write_http(
                &mut socket,
                401,
                &[
                    ("Content-Type", "application/json"),
                    ("WWW-Authenticate", "Bearer realm=\"mcp\""),
                ],
                br#"{"error":"unauthorized"}"#,
            );
            return;
        }
    }

    if request.method == "GET" {
        write_http(
            &mut socket,
            405,
            &[("Content-Type", "text/plain")],
            b"Method Not Allowed",
        );
        return;
    }

    if request.method == "DELETE" {
        write_http(&mut socket, 200, &[], b"");
        return;
    }

    let Some(body) = request.body else {
        write_http(
            &mut socket,
            400,
            &[("Content-Type", "text/plain")],
            b"empty body",
        );
        return;
    };

    let method = body
        .get("method")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let id = body.get("id").cloned();

    if method == "notifications/initialized" || method == "notifications/cancelled" {
        write_http(&mut socket, 202, &[], b"");
        return;
    }

    let Some(id) = id else {
        write_http(&mut socket, 202, &[], b"");
        return;
    };

    match method {
        "initialize" => {
            if let Some(location) = &config.init_redirect {
                write_http(&mut socket, 302, &[("Location", location.as_str())], b"");
                return;
            }
            sleep_interruptible(config.init_delay, shutdown);
            if shutdown.load(Ordering::SeqCst) {
                return;
            }
            let protocol_version = body
                .pointer("/params/protocolVersion")
                .and_then(Value::as_str)
                .unwrap_or("2025-03-26");
            let payload = json!({
                "jsonrpc": "2.0",
                "id": id,
                "result": {
                    "protocolVersion": protocol_version,
                    "capabilities": {
                        "tools": {}
                    },
                    "serverInfo": {
                        "name": "mock-mcp",
                        "version": "0.1.0"
                    }
                }
            });
            let mut headers = vec![("Content-Type", "application/json")];
            let session_ref;
            if let Some(session_id) = &config.session_id {
                session_ref = session_id.clone();
                headers.push(("Mcp-Session-Id", session_ref.as_str()));
                write_http(&mut socket, 200, &headers, payload.to_string().as_bytes());
            } else {
                write_http(&mut socket, 200, &headers, payload.to_string().as_bytes());
            }
        }
        "tools/list" => {
            let page_index: usize = body
                .pointer("/params/cursor")
                .and_then(Value::as_str)
                .and_then(|c| c.strip_prefix("page:"))
                .and_then(|n| n.parse().ok())
                .unwrap_or(0);
            let tools = config
                .tool_pages
                .get(page_index)
                .cloned()
                .unwrap_or_default();
            let mut result = json!({ "tools": tools });
            if page_index + 1 < config.tool_pages.len() {
                result["nextCursor"] = json!(format!("page:{}", page_index + 1));
            }
            let payload = json!({
                "jsonrpc": "2.0",
                "id": id,
                "result": result,
            });
            write_http(
                &mut socket,
                200,
                &[("Content-Type", "application/json")],
                payload.to_string().as_bytes(),
            );
        }
        "tools/call" => {
            let name = body
                .pointer("/params/name")
                .and_then(Value::as_str)
                .unwrap_or_default();
            let args = body
                .pointer("/params/arguments")
                .cloned()
                .unwrap_or_else(|| json!({}));
            let progress_token = body.pointer("/params/_meta/progressToken").cloned();

            match (config.call_handler)(name, &args) {
                ToolOutcome::Json(result) => {
                    let payload = json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "result": result,
                    });
                    write_http(
                        &mut socket,
                        200,
                        &[("Content-Type", "application/json")],
                        payload.to_string().as_bytes(),
                    );
                }
                ToolOutcome::Sse { progress, result } => {
                    let header = "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nCache-Control: no-cache\r\nConnection: close\r\n\r\n";
                    if socket.write_all(header.as_bytes()).is_err() {
                        return;
                    }
                    let _ = socket.flush();
                    for event in progress {
                        sleep_interruptible(event.delay, shutdown);
                        if shutdown.load(Ordering::SeqCst) {
                            return;
                        }
                        if let Some(token) = &progress_token {
                            let mut params = json!({
                                "progressToken": token,
                                "progress": event.progress,
                            });
                            if let Some(total) = event.total {
                                params["total"] = json!(total);
                            }
                            if let Some(message) = event.message {
                                params["message"] = json!(message);
                            }
                            let notif = json!({
                                "jsonrpc": "2.0",
                                "method": "notifications/progress",
                                "params": params,
                            });
                            let frame = format!("event: message\ndata: {notif}\n\n");
                            if socket.write_all(frame.as_bytes()).is_err() {
                                return;
                            }
                            let _ = socket.flush();
                        }
                    }
                    let response = json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "result": result,
                    });
                    let frame = format!("event: message\ndata: {response}\n\n");
                    let _ = socket.write_all(frame.as_bytes());
                    let _ = socket.flush();
                }
                ToolOutcome::JsonRpcError { code, message } => {
                    let payload = json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "error": {
                            "code": code,
                            "message": message,
                        }
                    });
                    write_http(
                        &mut socket,
                        200,
                        &[("Content-Type", "application/json")],
                        payload.to_string().as_bytes(),
                    );
                }
                ToolOutcome::HttpError { status, body } => {
                    write_http(
                        &mut socket,
                        status,
                        &[("Content-Type", "text/plain")],
                        body.as_bytes(),
                    );
                }
                ToolOutcome::Redirect { location } => {
                    write_http(&mut socket, 302, &[("Location", location.as_str())], b"");
                }
                ToolOutcome::Delay { duration, result } => {
                    sleep_interruptible(duration, shutdown);
                    if shutdown.load(Ordering::SeqCst) {
                        return;
                    }
                    let payload = json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "result": result,
                    });
                    write_http(
                        &mut socket,
                        200,
                        &[("Content-Type", "application/json")],
                        payload.to_string().as_bytes(),
                    );
                }
            }
        }
        other => {
            let payload = json!({
                "jsonrpc": "2.0",
                "id": id,
                "error": {
                    "code": -32601,
                    "message": format!("unsupported method `{other}`"),
                }
            });
            write_http(
                &mut socket,
                200,
                &[("Content-Type", "application/json")],
                payload.to_string().as_bytes(),
            );
        }
    }
}

fn sleep_interruptible(duration: Duration, shutdown: &Arc<AtomicBool>) {
    let mut remaining = duration;
    let step = Duration::from_millis(10);
    while !remaining.is_zero() && !shutdown.load(Ordering::SeqCst) {
        let slice = remaining.min(step);
        thread::sleep(slice);
        remaining = remaining.saturating_sub(slice);
    }
}

fn read_http_request(socket: &mut std::net::TcpStream) -> Option<CapturedRequest> {
    let mut bytes = Vec::new();
    let mut buffer = [0u8; 4096];
    let header_end = loop {
        let count = match socket.read(&mut buffer) {
            Ok(0) | Err(_) => return None,
            Ok(count) => count,
        };
        bytes.extend_from_slice(&buffer[..count]);
        if let Some(offset) = bytes.windows(4).position(|part| part == b"\r\n\r\n") {
            break offset;
        }
    };

    let header_text = String::from_utf8(bytes[..header_end].to_vec()).ok()?;
    let mut lines = header_text.lines();
    let request_line = lines.next()?;
    let mut parts = request_line.split_whitespace();
    let method = parts.next()?.to_owned();
    let path = parts.next()?.to_owned();

    let mut headers = BTreeMap::new();
    let mut content_length = 0usize;
    let mut chunked = false;
    for line in lines {
        if let Some((name, value)) = line.split_once(':') {
            let lower = name.trim().to_ascii_lowercase();
            let val = value.trim().to_owned();
            if lower == "content-length" {
                content_length = val.parse().unwrap_or(0);
            }
            if lower == "transfer-encoding" && val.to_ascii_lowercase().contains("chunked") {
                chunked = true;
            }
            headers.insert(lower, val);
        }
    }

    let body_start = header_end + 4;
    let raw_body = if chunked {
        while !bytes[body_start..].windows(5).any(|w| w == b"0\r\n\r\n") {
            let count = match socket.read(&mut buffer) {
                Ok(0) | Err(_) => break,
                Ok(count) => count,
            };
            bytes.extend_from_slice(&buffer[..count]);
        }
        decode_chunked(&bytes[body_start..])
    } else {
        while bytes.len() < body_start + content_length {
            let count = match socket.read(&mut buffer) {
                Ok(0) | Err(_) => break,
                Ok(count) => count,
            };
            bytes.extend_from_slice(&buffer[..count]);
        }
        bytes[body_start..(body_start + content_length).min(bytes.len())].to_vec()
    };

    let body = if raw_body.is_empty() {
        None
    } else {
        serde_json::from_slice(&raw_body).ok()
    };

    Some(CapturedRequest {
        method,
        path,
        headers,
        body,
    })
}

fn decode_chunked(mut input: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    while let Some(pos) = input.windows(2).position(|w| w == b"\r\n") {
        let size_str = std::str::from_utf8(&input[..pos]).unwrap_or("0").trim();
        let size = usize::from_str_radix(size_str, 16).unwrap_or(0);
        input = &input[pos + 2..];
        if size == 0 || input.len() < size {
            break;
        }
        out.extend_from_slice(&input[..size]);
        input = &input[(size + 2).min(input.len())..];
    }
    out
}

fn write_http(
    socket: &mut std::net::TcpStream,
    status: u16,
    headers: &[(&str, &str)],
    body: &[u8],
) {
    let reason = match status {
        200 => "OK",
        202 => "Accepted",
        302 => "Found",
        400 => "Bad Request",
        401 => "Unauthorized",
        405 => "Method Not Allowed",
        500 => "Internal Server Error",
        _ => "Mock",
    };
    let mut response = format!(
        "HTTP/1.1 {status} {reason}\r\nContent-Length: {}\r\nConnection: close\r\n",
        body.len()
    );
    for (name, value) in headers {
        response.push_str(&format!("{name}: {value}\r\n"));
    }
    response.push_str("\r\n");
    let _ = socket.write_all(response.as_bytes());
    let _ = socket.write_all(body);
    let _ = socket.flush();
}
