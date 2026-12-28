//! Ephemeral per-turn loopback Streamable-HTTP MCP server for local CLI backends.
//!
//! Binds strictly to `127.0.0.1:0`, validates `Host` and a random 256-bit Bearer token
//! on every request, exposes only the current turn's scoped Memivy tools, and tears down
//! deterministically when dropped.
use crate::model::{ProbeError, ToolDefinition};
use bytes::Bytes;
use http_body_util::{BodyExt, Full, Limited};
use hyper::{
    Method, Request, Response, StatusCode, body::Incoming, header, server::conn::http1,
    service::service_fn,
};
use hyper_util::rt::TokioIo;
use serde_json::{Value, json};
use std::{
    net::SocketAddr,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
};
use tokio::{
    net::TcpListener,
    sync::{Notify, oneshot},
    task::JoinHandle,
};
use uuid::Uuid;

const MAX_REQUEST_BYTES: usize = 2 * 1024 * 1024;
pub(crate) const BRIDGE_SERVER_NAME: &str = "memivy_turn";

pub(crate) struct McpToolOutcome {
    pub(crate) value: Value,
    pub(crate) stop_turn: bool,
}

pub(crate) type ToolExecutor = Arc<dyn Fn(&str, &Value) -> McpToolOutcome + Send + Sync>;

pub(crate) struct McpBridgeHandle {
    addr: SocketAddr,
    token: String,
    tool_calls: Arc<AtomicUsize>,
    stopped: Arc<AtomicBool>,
    accepting_calls: Arc<AtomicBool>,
    closed: Arc<AtomicBool>,
    stop_notify: Arc<Notify>,
    shutdown_tx: Option<oneshot::Sender<()>>,
    server_task: JoinHandle<()>,
    conn_handles: Arc<Mutex<Vec<JoinHandle<()>>>>,
}

impl McpBridgeHandle {
    pub(crate) async fn start(
        tools: Vec<ToolDefinition>,
        max_tool_calls: usize,
        executor: ToolExecutor,
    ) -> Result<Self, ProbeError> {
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .map_err(|_| ProbeError::Network)?;
        let addr = listener.local_addr().map_err(|_| ProbeError::Network)?;
        let token = format!("{}{}", Uuid::new_v4().simple(), Uuid::new_v4().simple());
        let session_id = Uuid::new_v4().to_string();
        let tool_calls = Arc::new(AtomicUsize::new(0));
        let stopped = Arc::new(AtomicBool::new(false));
        let accepting_calls = Arc::new(AtomicBool::new(true));
        let closed = Arc::new(AtomicBool::new(false));
        let stop_notify = Arc::new(Notify::new());
        let (shutdown_tx, mut shutdown_rx) = oneshot::channel::<()>();

        let mcp_tools: Arc<Vec<Value>> = Arc::new(
            tools
                .into_iter()
                .map(|def| {
                    let read_only = matches!(
                        def.name.as_str(),
                        "wiki_read_index"
                            | "wiki_read_pages"
                            | "wiki_search"
                            | "raw_read"
                            | "read_conversation"
                            | "memivy_probe_ping"
                    );
                    json!({
                        "name": def.name,
                        "description": def.description,
                        "inputSchema": def.parameters,
                        "annotations": {
                            "readOnlyHint": read_only,
                            "destructiveHint": false,
                            "openWorldHint": false
                        }
                    })
                })
                .collect(),
        );

        let expected_auth = Arc::new(format!("Bearer {token}"));
        let allowed_hosts = Arc::new([
            format!("127.0.0.1:{}", addr.port()),
            format!("localhost:{}", addr.port()),
        ]);
        let session_id = Arc::new(session_id);
        let calls_counter = Arc::clone(&tool_calls);
        let stopped_flag = Arc::clone(&stopped);
        let accepting_flag = Arc::clone(&accepting_calls);
        let closed_flag = Arc::clone(&closed);
        let stop_signal = Arc::clone(&stop_notify);
        let conn_handles: Arc<Mutex<Vec<JoinHandle<()>>>> = Arc::new(Mutex::new(Vec::new()));
        let conn_handles_ref = Arc::clone(&conn_handles);

        let server_task = tokio::spawn(async move {
            loop {
                tokio::select! {
                    _ = &mut shutdown_rx => break,
                    accepted = listener.accept() => {
                        let Ok((stream, _peer)) = accepted else {
                            break;
                        };
                        if closed_flag.load(Ordering::SeqCst) {
                            break;
                        }
                        let io = TokioIo::new(stream);
                        let expected_auth = Arc::clone(&expected_auth);
                        let allowed_hosts = Arc::clone(&allowed_hosts);
                        let session_id = Arc::clone(&session_id);
                        let mcp_tools = Arc::clone(&mcp_tools);
                        let calls_counter = Arc::clone(&calls_counter);
                        let stopped_flag = Arc::clone(&stopped_flag);
                        let accepting_flag = Arc::clone(&accepting_flag);
                        let closed_flag = Arc::clone(&closed_flag);
                        let stop_signal = Arc::clone(&stop_signal);
                        let executor = Arc::clone(&executor);

                        let handle = tokio::spawn(async move {
                            let service = service_fn(move |req: Request<Incoming>| {
                                let expected_auth = Arc::clone(&expected_auth);
                                let allowed_hosts = Arc::clone(&allowed_hosts);
                                let session_id = Arc::clone(&session_id);
                                let mcp_tools = Arc::clone(&mcp_tools);
                                let calls_counter = Arc::clone(&calls_counter);
                                let stopped_flag = Arc::clone(&stopped_flag);
                                let accepting_flag = Arc::clone(&accepting_flag);
                                let closed_flag = Arc::clone(&closed_flag);
                                let stop_signal = Arc::clone(&stop_signal);
                                let executor = Arc::clone(&executor);
                                async move {
                                    Ok::<_, hyper::Error>(
                                        handle_request(
                                            req,
                                            &expected_auth,
                                            &allowed_hosts,
                                            &session_id,
                                            &mcp_tools,
                                            max_tool_calls,
                                            &calls_counter,
                                            &stopped_flag,
                                            &accepting_flag,
                                            &closed_flag,
                                            &stop_signal,
                                            executor,
                                        )
                                        .await,
                                    )
                                }
                            });
                            let _ = http1::Builder::new()
                                .serve_connection(io, service)
                                .await;
                        });
                        if let Ok(mut guard) = conn_handles_ref.lock() {
                            guard.retain(|h| !h.is_finished());
                            guard.push(handle);
                        }
                    }
                }
            }
            if let Ok(mut guard) = conn_handles_ref.lock() {
                for h in guard.drain(..) {
                    h.abort();
                }
            }
        });

        Ok(Self {
            addr,
            token,
            tool_calls,
            stopped,
            accepting_calls,
            closed,
            stop_notify,
            shutdown_tx: Some(shutdown_tx),
            server_task,
            conn_handles,
        })
    }

    pub(crate) fn url(&self) -> String {
        format!("http://127.0.0.1:{}/mcp", self.addr.port())
    }

    pub(crate) fn token(&self) -> &str {
        &self.token
    }

    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) fn tool_call_count(&self) -> usize {
        self.tool_calls.load(Ordering::SeqCst)
    }

    pub(crate) fn is_stopped(&self) -> bool {
        self.stopped.load(Ordering::SeqCst)
    }

    pub(crate) fn stop_notify(&self) -> Arc<Notify> {
        Arc::clone(&self.stop_notify)
    }
}

impl Drop for McpBridgeHandle {
    fn drop(&mut self) {
        self.closed.store(true, Ordering::SeqCst);
        self.accepting_calls.store(false, Ordering::SeqCst);
        if let Some(tx) = self.shutdown_tx.take() {
            let _ = tx.send(());
        }
        self.server_task.abort();
        if let Ok(mut guard) = self.conn_handles.lock() {
            for h in guard.drain(..) {
                h.abort();
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn handle_request(
    req: Request<Incoming>,
    expected_auth: &str,
    allowed_hosts: &[String; 2],
    session_id: &str,
    mcp_tools: &[Value],
    max_tool_calls: usize,
    calls_counter: &AtomicUsize,
    stopped_flag: &Arc<AtomicBool>,
    accepting_flag: &Arc<AtomicBool>,
    closed_flag: &Arc<AtomicBool>,
    stop_signal: &Arc<Notify>,
    executor: ToolExecutor,
) -> Response<Full<Bytes>> {
    if closed_flag.load(Ordering::SeqCst) {
        return json_response(StatusCode::SERVICE_UNAVAILABLE, None, None);
    }
    // DNS-rebinding guard: strictly require loopback Host header.
    let host_ok = req
        .headers()
        .get(header::HOST)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|h| allowed_hosts.iter().any(|a| a.eq_ignore_ascii_case(h)));
    if !host_ok {
        return json_response(StatusCode::FORBIDDEN, None, None);
    }

    // Require exact per-turn Bearer token.
    let auth_ok = req
        .headers()
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v == expected_auth);
    if !auth_ok {
        return json_response(StatusCode::UNAUTHORIZED, None, None);
    }

    match *req.method() {
        Method::GET => return json_response(StatusCode::METHOD_NOT_ALLOWED, None, None),
        Method::DELETE => return json_response(StatusCode::NO_CONTENT, None, None),
        Method::POST => {}
        _ => return json_response(StatusCode::METHOD_NOT_ALLOWED, None, None),
    }

    let collected = match Limited::new(req.into_body(), MAX_REQUEST_BYTES)
        .collect()
        .await
    {
        Ok(body) => body.to_bytes(),
        Err(_) => return json_response(StatusCode::PAYLOAD_TOO_LARGE, None, None),
    };

    let msg: Value = match serde_json::from_slice(&collected) {
        Ok(v) => v,
        Err(_) => {
            return json_response(
                StatusCode::BAD_REQUEST,
                Some(
                    json!({"jsonrpc": "2.0", "id": null, "error": {"code": -32700, "message": "Invalid JSON"}}),
                ),
                None,
            );
        }
    };

    let req_id = msg.get("id").cloned();
    let method = msg.get("method").and_then(Value::as_str).unwrap_or("");
    if req_id.is_none() || req_id.as_ref().is_some_and(Value::is_null) {
        return json_response(StatusCode::ACCEPTED, None, None);
    }
    let id = req_id.unwrap();

    match method {
        "server/discover" => json_response(
            StatusCode::OK,
            Some(json!({
                "jsonrpc": "2.0",
                "id": id,
                "result": { "supportedVersions": ["2025-03-26", "2025-11-25"] }
            })),
            None,
        ),
        "initialize" => {
            let proto = msg
                .get("params")
                .and_then(|p| p.get("protocolVersion"))
                .and_then(Value::as_str)
                .unwrap_or("2025-03-26");
            json_response(
                StatusCode::OK,
                Some(json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "result": {
                        "protocolVersion": proto,
                        "capabilities": { "tools": {} },
                        "serverInfo": { "name": BRIDGE_SERVER_NAME, "version": "0.1.0" }
                    }
                })),
                Some(session_id),
            )
        }
        "ping" => json_response(
            StatusCode::OK,
            Some(json!({ "jsonrpc": "2.0", "id": id, "result": {} })),
            None,
        ),
        "tools/list" => json_response(
            StatusCode::OK,
            Some(json!({
                "jsonrpc": "2.0",
                "id": id,
                "result": { "tools": mcp_tools }
            })),
            None,
        ),
        "tools/call" => {
            if closed_flag.load(Ordering::SeqCst) || !accepting_flag.load(Ordering::SeqCst) {
                let err_obj = json!({
                    "error": "This turn is already finalized and no longer accepting tool calls."
                });
                return json_response(
                    StatusCode::OK,
                    Some(json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "result": {
                            "content": [{ "type": "text", "text": err_obj.to_string() }],
                            "structuredContent": err_obj,
                            "isError": true
                        }
                    })),
                    None,
                );
            }
            let params = msg.get("params").cloned().unwrap_or(Value::Null);
            let tool_name = params
                .get("name")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned();
            let arguments = params
                .get("arguments")
                .cloned()
                .unwrap_or_else(|| json!({}));

            let count = calls_counter.fetch_add(1, Ordering::SeqCst) + 1;
            if count > max_tool_calls {
                let err_obj = json!({
                    "error": format!("Tool call limit ({max_tool_calls}) reached for this turn. Finish with your final response now.")
                });
                return json_response(
                    StatusCode::OK,
                    Some(json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "result": {
                            "content": [{ "type": "text", "text": err_obj.to_string() }],
                            "structuredContent": err_obj,
                            "isError": true
                        }
                    })),
                    None,
                );
            }

            let closed_for_exec = Arc::clone(closed_flag);
            let accepting_for_exec = Arc::clone(accepting_flag);
            let exec_res = tokio::task::spawn_blocking(move || {
                if closed_for_exec.load(Ordering::SeqCst)
                    || !accepting_for_exec.load(Ordering::SeqCst)
                {
                    return McpToolOutcome {
                        value: json!({"error": "This turn is already finalized."}),
                        stop_turn: true,
                    };
                }
                executor(&tool_name, &arguments)
            })
            .await
            .unwrap_or_else(|_| McpToolOutcome {
                value: json!({"error": "Internal tool execution error"}),
                stop_turn: false,
            });

            if exec_res.stop_turn {
                // Synchronously block any further tools/call before returning HTTP 200.
                accepting_flag.store(false, Ordering::SeqCst);
                let flag = Arc::clone(stopped_flag);
                let signal = Arc::clone(stop_signal);
                // Yield briefly so this HTTP 200 flushes cleanly before closing the CLI turn.
                tokio::spawn(async move {
                    tokio::time::sleep(std::time::Duration::from_millis(80)).await;
                    flag.store(true, Ordering::SeqCst);
                    signal.notify_one();
                });
            }

            let serialized = exec_res.value.to_string();
            json_response(
                StatusCode::OK,
                Some(json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "result": {
                        "content": [{ "type": "text", "text": serialized }],
                        "structuredContent": exec_res.value,
                        "isError": false
                    }
                })),
                None,
            )
        }
        _ => json_response(
            StatusCode::OK,
            Some(json!({
                "jsonrpc": "2.0",
                "id": id,
                "error": { "code": -32601, "message": format!("Method not found: {method}") }
            })),
            None,
        ),
    }
}

fn json_response(
    status: StatusCode,
    payload: Option<Value>,
    session_id: Option<&str>,
) -> Response<Full<Bytes>> {
    let body = payload
        .map(|v| Bytes::from(v.to_string()))
        .unwrap_or_default();
    let mut builder = Response::builder()
        .status(status)
        .header(header::CONTENT_LENGTH, body.len());
    if !body.is_empty() {
        builder = builder.header(header::CONTENT_TYPE, "application/json");
    }
    if let Some(sid) = session_id {
        builder = builder.header("Mcp-Session-Id", sid);
    }
    builder.body(Full::new(body)).expect("valid HTTP response")
}
