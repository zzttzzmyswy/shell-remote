use axum::extract::{Query, State};
use axum::response::sse::{Event, KeepAlive, Sse};
use axum::response::IntoResponse;
use axum::Json;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::convert::Infallible;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};
use tokio::sync::{mpsc, oneshot};
use tokio_stream::wrappers::ReceiverStream;
use tokio_stream::Stream;
use tokio_stream::StreamExt as _;
use uuid::Uuid;

use crate::proto::{Message as ProtoMessage, Permission};
use crate::relay::SharedState;

mod streamable;
pub(super) use streamable::streamable_handler;

pub(crate) struct SseCleanup {
    pub inner: ReceiverStream<String>,
    pub state: Arc<SharedState>,
    pub sid: String,
    pub on_drop: Option<Box<dyn FnOnce() + Send + 'static>>,
}

impl tokio_stream::Stream for SseCleanup {
    type Item = String;
    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<String>> {
        Pin::new(&mut self.inner).poll_next(cx)
    }
}

impl Drop for SseCleanup {
    fn drop(&mut self) {
        let state = self.state.clone();
        let sid = self.sid.clone();
        let on_drop = self.on_drop.take();
        tokio::spawn(async move {
            state.sse_sessions.write().await.remove(&sid);
            if let Some(f) = on_drop {
                f();
            }
        });
    }
}

pub async fn sse_handler(
    State(state): State<Arc<SharedState>>,
    headers: axum::http::HeaderMap,
    Query(params): Query<HashMap<String, String>>,
) -> impl IntoResponse {
    if !crate::relay::auth::server_password_ok(&state, &headers, params.get("auth")).await {
        return Sse::new(tokio_stream::once(Ok::<_, Infallible>(
            Event::default().event("error").data(
                r#"{"code":"AUTH_INVALID_PASSWORD","message":"Invalid server password"}"#,
            ),
        )))
        .into_response();
    }

    let mcp_session_id = Uuid::new_v4().to_string();
    let (tx, rx) = mpsc::channel::<String>(crate::relay::SSE_CHANNEL_CAPACITY);

    {
        let mut channels = state.sse_sessions.write().await;
        channels.insert(mcp_session_id.clone(), tx);
    }

    let sid_for_stream = mcp_session_id.clone();
    let stream = async_stream::stream! {
        yield Ok::<_, Infallible>(Event::default()
            .event("endpoint")
            .data(format!("/agent/mcp/messages?sessionId={}", sid_for_stream)));

        let rx_stream = SseCleanup {
            inner: ReceiverStream::new(rx),
            state: state.clone(),
            sid: mcp_session_id,
            on_drop: None,
        };
        let mut rx_stream = rx_stream;
        while let Some(msg) = tokio_stream::StreamExt::next(&mut rx_stream).await {
            // MCP SSE 是交互通道（JSON-RPC 响应），只记账不等待（MYS-2287）。
            state.bandwidth.down.consume(msg.len());
            yield Ok::<_, Infallible>(Event::default().event("message").data(msg));
        }
    };

    let mut response = Sse::new(stream)
        .keep_alive(KeepAlive::new().interval(std::time::Duration::from_secs(5)))
        .into_response();
    response.headers_mut().insert(
        axum::http::header::HeaderName::from_static("x-accel-buffering"),
        axum::http::header::HeaderValue::from_static("no"),
    );
    response
}

/// 构造下发给 agent 的 `mcp:exec` 消息（relay → agent）。
///
/// 抽成独立函数（MYS-2553 兼容 2）：金样夹具与输出契约测试按真实构造路径
/// 断言字段集。`cmd` / `timeout_ms` / `_mcp_request_id` 是存量 agent 必读的
/// 三个键；`shell` / `cwd` 是后加的可选键，老 agent 忽略。
pub fn build_mcp_exec_message(
    session_id: &str,
    cmd: &str,
    timeout_ms: u64,
    shell: Option<&str>,
    cwd: Option<&str>,
    mcp_request_id: &str,
) -> ProtoMessage {
    let mut payload = json!({
        "cmd": cmd,
        "timeout_ms": timeout_ms,
        "_mcp_request_id": mcp_request_id
    });
    if let Some(shell) = shell {
        payload["shell"] = json!(shell);
    }
    if let Some(cwd) = cwd {
        payload["cwd"] = json!(cwd);
    }
    ProtoMessage {
        msg_type: "mcp:exec".to_string(),
        session_id: session_id.to_string(),
        payload,
    }
}

/// 构造下发给 agent 的 `mcp:desktop` 消息（relay → agent，MYS-3622）。
///
/// 透传调用方参数，但剥离 `token` 与 `timeout_ms`（凭据不得随桌面控制载荷下发），
/// 并强制写入 `op` 与 `_mcp_request_id`。
pub fn build_mcp_desktop_message(
    session_id: &str,
    op: &str,
    arguments: &Value,
    mcp_request_id: &str,
) -> ProtoMessage {
    let mut map = serde_json::Map::new();
    if let Some(obj) = arguments.as_object() {
        for (k, v) in obj {
            if k == "token" || k == "timeout_ms" || k == "op" || k == "_mcp_request_id" {
                continue;
            }
            if !v.is_null() {
                map.insert(k.clone(), v.clone());
            }
        }
    }
    map.insert("op".to_string(), json!(op));
    map.insert("_mcp_request_id".to_string(), json!(mcp_request_id));
    ProtoMessage {
        msg_type: "mcp:desktop".to_string(),
        session_id: session_id.to_string(),
        payload: Value::Object(map),
    }
}

/// Computer Use MCP 工具对应的 agent 操作名及是否允许只读 Token。
fn desktop_tool_spec(tool_name: &str) -> Option<(&'static str, bool)> {
    match tool_name {
        "desktop_monitors" => Some(("monitors", true)),
        "desktop_screenshot" => Some(("screenshot", true)),
        "desktop_mouse" => Some(("mouse", false)),
        "desktop_key" => Some(("key", false)),
        "desktop_type" => Some(("type", false)),
        _ => None,
    }
}

/// 为审计日志构造脱敏后的桌面工具调用摘要：
/// 绝不记录 `desktop_type.text` 敏感文本、原始按键字符或 token 明文。
fn desktop_audit_summary(tool_name: &str, args: &Value) -> String {
    match tool_name {
        "desktop_monitors" => "desktop_monitors".to_string(),
        "desktop_screenshot" => {
            let mon = args
                .get("monitor")
                .and_then(|v| v.as_u64())
                .map(|m| m.to_string())
                .unwrap_or_else(|| "primary".to_string());
            let fmt = args
                .get("format")
                .and_then(|v| v.as_str())
                .unwrap_or("jpeg");
            let mw = args.get("max_width").and_then(|v| v.as_u64()).unwrap_or(0);
            let mh = args.get("max_height").and_then(|v| v.as_u64()).unwrap_or(0);
            format!("desktop_screenshot monitor={mon} format={fmt} max={mw}x{mh}")
        }
        "desktop_mouse" => {
            let act = args.get("action").and_then(|v| v.as_str()).unwrap_or("");
            let mon = args
                .get("monitor")
                .and_then(|v| v.as_u64())
                .map(|m| m.to_string())
                .unwrap_or_else(|| "primary".to_string());
            let mut s = format!("desktop_mouse action={act} monitor={mon}");
            if let (Some(x), Some(y)) = (
                args.get("x").and_then(|v| v.as_f64()),
                args.get("y").and_then(|v| v.as_f64()),
            ) {
                s.push_str(&format!(" pos={x:.0},{y:.0}"));
            }
            if let (Some(ex), Some(ey)) = (
                args.get("end_x").and_then(|v| v.as_f64()),
                args.get("end_y").and_then(|v| v.as_f64()),
            ) {
                s.push_str(&format!(" end={ex:.0},{ey:.0}"));
            }
            s
        }
        "desktop_key" => {
            let act = args.get("action").and_then(|v| v.as_str()).unwrap_or("tap");
            let rep = args.get("repeat").and_then(|v| v.as_u64()).unwrap_or(1);
            let count = args
                .get("keys")
                .and_then(|v| v.as_str())
                .map(|k| k.split('+').filter(|p| !p.trim().is_empty()).count())
                .unwrap_or(0);
            format!("desktop_key action={act} keys_count={count} repeat={rep}")
        }
        "desktop_type" => {
            let method = args.get("method").and_then(|v| v.as_str()).unwrap_or("auto");
            let chars = args
                .get("text")
                .and_then(|v| v.as_str())
                .map(|t| t.chars().count())
                .unwrap_or(0);
            let enter = args.get("enter").and_then(|v| v.as_bool()).unwrap_or(false);
            format!("desktop_type method={method} chars={chars} enter={enter}")
        }
        _ => tool_name.to_string(),
    }
}

// Both transports share one budget. Count each batch item, including notifications.
async fn within_quota(state: &SharedState, headers: &axum::http::HeaderMap, count: usize) -> bool {
    let key = format!("mcp:{}", crate::relay::auth::client_ip(headers));
    let mut limiter = state.rate_limiter.write().await;
    (0..count).all(|_| limiter.check(&key, 60, std::time::Duration::from_secs(60)))
}

async fn authorized(
    state: &SharedState,
    headers: &axum::http::HeaderMap,
    params: &HashMap<String, String>,
    body: &Value,
) -> bool {
    let body_auth = body.get("auth").and_then(Value::as_str).map(str::to_owned);
    let fallback = params.get("auth").filter(|s| !s.is_empty()).or(body_auth.as_ref());
    crate::relay::auth::server_password_ok(state, headers, fallback).await
}

pub async fn messages_handler(
    State(state): State<Arc<SharedState>>,
    headers: axum::http::HeaderMap,
    Query(params): Query<HashMap<String, String>>,
    Json(body): Json<Value>,
) -> impl IntoResponse {
    if !within_quota(&state, &headers, 1).await {
        return (axum::http::StatusCode::TOO_MANY_REQUESTS, "Too many requests").into_response();
    }
    if !authorized(&state, &headers, &params, &body).await {
        return Json(json!({
            "jsonrpc": "2.0",
            "id": body.get("id").cloned().unwrap_or(Value::Null),
            "error": {"code": -32001, "message": "Invalid server password"}
        }))
        .into_response();
    }

    let mcp_session_id = match params.get("sessionId") {
        Some(s) if !s.is_empty() => s.clone(),
        _ => return (axum::http::StatusCode::BAD_REQUEST, "Missing sessionId").into_response(),
    };

    let sse_tx = {
        let channels = state.sse_sessions.read().await;
        match channels.get(&mcp_session_id).cloned() {
            Some(tx) => tx,
            None => {
                return (axum::http::StatusCode::NOT_FOUND, "SSE session not found").into_response()
            }
        }
    };

    let state_clone = state.clone();
    let body_clone = body.clone();
    let url_token = params.get("token").cloned();

    tokio::spawn(async move {
        if let Some(result) = process_mcp_request(&state_clone, url_token, &body_clone, Transport::Sse).await {
            let response_text = serde_json::to_string(&result).unwrap_or_default();
            crate::relay::ws::deliver(&sse_tx, "message", response_text);
        }
    });

    (axum::http::StatusCode::ACCEPTED, "").into_response()
}

#[derive(Clone, Copy, PartialEq)]
enum Transport {
    Sse,
    Streamable,
}

async fn process_mcp_request(
    state: &Arc<SharedState>,
    url_token: Option<String>,
    body: &Value,
    transport: Transport,
) -> Option<Value> {
    process_mcp_request_with_grace(state, url_token, body, MCP_WAIT_GRACE, transport).await
}

/// Extra time the relay waits beyond the agent's own `timeout_ms`.
///
/// The relay used to wait exactly `timeout_ms`, so it always won the race
/// against the agent's own timeout: the caller got a generic "request timed
/// out" and the agent's real answer (`Command timed out after Ns`, plus any
/// output produced before the deadline) was dropped, leaving the AI unable to
/// tell "command timed out" from "agent disconnected". Waiting a little longer
/// lets the agent's answer arrive and be reported as a normal result.
const MCP_WAIT_GRACE: std::time::Duration = std::time::Duration::from_secs(5);

async fn process_mcp_request_with_grace(
    state: &Arc<SharedState>,
    url_token: Option<String>,
    body: &Value,
    wait_grace: std::time::Duration,
    transport: Transport,
) -> Option<Value> {
    let method = body.get("method").and_then(|m| m.as_str()).unwrap_or("");

    // Per JSON-RPC 2.0, a request without an `id` is a notification and the
    // server MUST NOT respond. MCP clients send `notifications/initialized`
    // (and other notifications) here; responding with an error would force
    // `id: null`, which the MCP Python SDK's pydantic model (id: int|str)
    // rejects. Drop notifications silently instead.
    let request_id = match body.get("id").cloned() {
        Some(id) => id,
        None => return None,
    };

    Some(match method {
        "ping" if transport == Transport::Streamable => {
            json!({"jsonrpc":"2.0","id":request_id,"result":{}})
        }
        "initialize" => json!({
            "jsonrpc": "2.0",
            "id": request_id,
            "result": {
                "protocolVersion": match transport {
                    Transport::Sse => "2024-11-05",
                    Transport::Streamable => streamable::negotiate(body),
                },
                "serverInfo": {
                    "name": "shell-remote",
                    "version": env!("CARGO_PKG_VERSION")
                },
                "capabilities": {
                    "tools": {}
                }
            }
        }),

        "tools/list" => json!({
            "jsonrpc": "2.0",
            "id": request_id,
            "result": {
                "tools": [
                    {
                        "name": "shell_remote",
                        "description": "Execute a shell command on the remote machine; returns stdout, stderr, exit code.

WINDOWS / SHELL SELECTION:
  `shell` picks the interpreter on Windows (ignored on Unix): \"auto\" (default) = \"powershell\" when PowerShell is available, otherwise cmd; \"powershell\" prefers PowerShell; \"cmd\" forces cmd.exe.
  On Windows the default shell is PowerShell, falling back to cmd.exe only when PowerShell is missing. Write PowerShell syntax: PowerShell 5.1 has no `&&` or `||`, so separate statements with `;`. For cmd-only syntax (`dir /b`, `%VAR%`, `&`) pass shell:\"cmd\" instead of nesting `powershell -Command \"...\"`.
  `cwd` sets the working directory; on Windows it defaults to the agent root. Output is decoded per line: UTF-8, else the system ANSI code page (GBK on Chinese Windows).

READING THE RESULT:
  A non-zero exit code is reported as a trailing `[exit code: N]` line; with no output at all you get `Exit code: N`. A non-zero code is not a tool error (`grep` returning 1 is normal).
  Every call is a fresh process: `cd` and environment changes do not persist across calls. `Command timed out after Ns` means the command hit timeout_ms; `no response from agent` means the agent itself never answered (it may be disconnected or busy).

FILE TRANSFER (bytes bypass LLM context — use for files of any size):\n  upload:   curl -T <localfile> -H \"X-SR-Token: <token>\" <origin>/agent/mcp/put?path=<remotepath>\n  download: curl -H \"X-SR-Token: <token>\" <origin>/agent/mcp/get?path=<remotepath> -o <localfile>
<origin> is this MCP server's origin (scheme://host:port, the base of /agent/mcp). <token> is the same session token used for this tool; upload needs read-write, download allows read-only.\nPATH: absolute paths are used as-is on the remote filesystem; relative paths resolve under the agent root (--root). Use an absolute path unless you mean the agent root.\nDownload supports HTTP Range (e.g. `-H \"Range: bytes=1000-\"`) for resumable downloads; a `bytes=-n` suffix range is not supported and returns the full file. Errors return proper status codes: 404 missing file, 400 directory/bad path, 403 permission, 401 bad token. Upload size is capped by the deployment's reverse proxy (commonly 50m–100m); see README.",
                        "inputSchema": {
                            "type": "object",
                            "properties": {
                                "token": {"type": "string", "description": "shell_remote token for authentication (session token shown at agent startup)"},
                                "cmd": {"type": "string", "description": "The shell command to execute on the remote machine"},
                                "timeout_ms": {"type": "number", "description": "Optional timeout in milliseconds (default 30s)"},
                                "shell": {"type": "string", "enum": ["auto", "powershell", "cmd"], "default": "auto", "description": "Optional shell to run the command in (Windows only; ignored on Unix). Defaults to auto: on Windows the command runs in PowerShell when it is available, otherwise cmd. Use \"cmd\" to force cmd even when PowerShell exists, e.g. for cmd-only syntax such as `dir /b`, `%VAR%` or `&`."},
                                "cwd": {"type": "string", "description": "Optional working directory for the command. Defaults to the agent root (on Windows that is the agent's --root, so relative paths resolve under it rather than under C:\\windows\\system32). A `cd` inside the command does not persist to the next call."}
                            },
                            "required": ["token", "cmd"]
                        }
                    },
                    {
                        "name": "desktop_monitors",
                        "description": "Query connected monitors on the remote desktop (index, device name, physical pixel resolution width/height, virtual desktop origin x/y, is_primary, dpi_scale, virtual desktop bounds, and whether a browser desktop stream is active). Works without starting a video stream. Allowed with both read-write and read-only tokens.",
                        "inputSchema": {
                            "type": "object",
                            "properties": {
                                "token": {"type": "string", "description": "shell_remote session token (read-write or read-only)"},
                                "timeout_ms": {"type": "number", "description": "Optional timeout in milliseconds (default 15000, max 60000)"}
                            },
                            "required": ["token"]
                        }
                    },
                    {
                        "name": "desktop_screenshot",
                        "description": "Capture a single on-demand screenshot of the remote desktop (no active video stream required; safe to call while a browser is watching). Returns an MCP image block (JPEG or PNG) and a JSON text metadata block with physical_width, physical_height, image_width, image_height, scale_x, scale_y, origin_x, origin_y, dpi_scale, and monitor info. Coordinates align directly with desktop_mouse (1:1 in physical monitor pixels when unscaled; if resized with max_width/max_height, pass image_width/image_height as coord_width/coord_height to desktop_mouse). Allowed with both read-write and read-only tokens.",
                        "inputSchema": {
                            "type": "object",
                            "properties": {
                                "token": {"type": "string", "description": "shell_remote session token (read-write or read-only)"},
                                "monitor": {"type": "integer", "minimum": 0, "description": "Optional 0-based monitor index from desktop_monitors. Omit to capture the primary monitor."},
                                "format": {"type": "string", "enum": ["jpeg", "png"], "default": "jpeg", "description": "Output image encoding: \"jpeg\" (default, smaller token footprint) or \"png\" (lossless)."},
                                "quality": {"type": "integer", "minimum": 1, "maximum": 100, "default": 85, "description": "JPEG quality 1-100 (default 85; ignored for png)."},
                                "max_width": {"type": "integer", "minimum": 1, "description": "Optional maximum output width in pixels; downscales preserving aspect ratio if larger (never upscales). Omit for native physical resolution."},
                                "max_height": {"type": "integer", "minimum": 1, "description": "Optional maximum output height in pixels; downscales preserving aspect ratio if larger (never upscales)."},
                                "timeout_ms": {"type": "number", "description": "Optional timeout in milliseconds (default 15000, max 60000)"}
                            },
                            "required": ["token"]
                        }
                    },
                    {
                        "name": "desktop_mouse",
                        "description": "Control the remote mouse pointer: move, click, double_click, right_click, drag, scroll, down, or up. Coordinates (x, y) are relative to the selected monitor (default primary) in physical monitor pixels, matching an unscaled desktop_screenshot 1:1 even under Windows 125%/150% DPI scaling. When using coordinates from a downscaled screenshot, pass coord_width and coord_height equal to the screenshot's image_width and image_height so the agent scales automatically without manual conversion. For scroll, positive dy scrolls down and negative dy scrolls up; positive dx scrolls right and negative dx scrolls left. Requires a read-write token.",
                        "inputSchema": {
                            "type": "object",
                            "properties": {
                                "token": {"type": "string", "description": "shell_remote read-write session token"},
                                "action": {"type": "string", "enum": ["move", "click", "double_click", "right_click", "drag", "scroll", "down", "up"], "description": "Mouse action to perform."},
                                "x": {"type": "number", "description": "Target X coordinate within the monitor (required for move and drag; optional for click/double_click/right_click/scroll/down/up to move first)."},
                                "y": {"type": "number", "description": "Target Y coordinate within the monitor (must be paired with x)."},
                                "end_x": {"type": "number", "description": "Destination X coordinate for drag (required when action=\"drag\")."},
                                "end_y": {"type": "number", "description": "Destination Y coordinate for drag (required when action=\"drag\")."},
                                "button": {"type": "string", "enum": ["left", "right", "middle"], "default": "left", "description": "Mouse button (default \"left\"; action=\"right_click\" forces \"right\")."},
                                "dx": {"type": "integer", "default": 0, "description": "Horizontal scroll clicks for action=\"scroll\" (>0 right, <0 left, clamped to [-32, 32])."},
                                "dy": {"type": "integer", "default": 0, "description": "Vertical scroll clicks for action=\"scroll\" (>0 down, <0 up, clamped to [-32, 32])."},
                                "monitor": {"type": "integer", "minimum": 0, "description": "Optional 0-based monitor index (default primary monitor)."},
                                "coord_width": {"type": "integer", "minimum": 1, "description": "Optional source image width when passing coordinates from a resized desktop_screenshot."},
                                "coord_height": {"type": "integer", "minimum": 1, "description": "Optional source image height when passing coordinates from a resized desktop_screenshot."},
                                "steps": {"type": "integer", "minimum": 1, "maximum": 50, "default": 10, "description": "Intermediate motion steps for drag (default 10)."},
                                "timeout_ms": {"type": "number", "description": "Optional timeout in milliseconds (default 15000, max 60000)"}
                            },
                            "required": ["token", "action"]
                        }
                    },
                    {
                        "name": "desktop_key",
                        "description": "Send a single key or shortcut combination to the remote desktop (e.g. \"Enter\", \"Escape\", \"Tab\", \"F5\", \"ArrowDown\", \"Ctrl+C\", \"Ctrl+V\", \"Alt+Tab\", \"Win+R\", \"Ctrl+Shift+Esc\"). Accepts friendly names (Ctrl, Alt, Shift, Win/Meta/Super, Enter, Esc, Up/Down/Left/Right, Del, PgUp, PgDn, Space, F1-F12, a-z, 0-9) and browser KeyboardEvent.code names. Requires a read-write token.",
                        "inputSchema": {
                            "type": "object",
                            "properties": {
                                "token": {"type": "string", "description": "shell_remote read-write session token"},
                                "keys": {"type": "string", "description": "Key or '+'-separated shortcut combination, e.g. \"Ctrl+C\", \"Alt+Tab\", \"Win+R\", \"Enter\"."},
                                "action": {"type": "string", "enum": ["tap", "down", "up"], "default": "tap", "description": "\"tap\" (default) presses in order and releases in reverse order; \"down\"/\"up\" hold or release."},
                                "repeat": {"type": "integer", "minimum": 1, "maximum": 20, "default": 1, "description": "Repeat count for action=\"tap\" (default 1)."},
                                "timeout_ms": {"type": "number", "description": "Optional timeout in milliseconds (default 15000, max 60000)"}
                            },
                            "required": ["token", "keys"]
                        }
                    },
                    {
                        "name": "desktop_type",
                        "description": "Type arbitrary Unicode text (including Chinese/CJK, symbols, and multi-line text) into the currently focused remote window, unaffected by English key layout or active IME state. method=\"auto\" uses direct Windows SendInput KEYEVENTF_UNICODE for short/medium text (<=256 chars, no clipboard touch) and clipboard paste for longer text; method=\"clipboard\" explicitly pastes via remote clipboard with optional restore. Requires a read-write token.",
                        "inputSchema": {
                            "type": "object",
                            "properties": {
                                "token": {"type": "string", "description": "shell_remote read-write session token"},
                                "text": {"type": "string", "description": "Text to type (UTF-8, max 64 KiB)."},
                                "method": {"type": "string", "enum": ["auto", "unicode", "clipboard"], "default": "auto", "description": "Injection method: \"auto\" (default), \"unicode\", or \"clipboard\"."},
                                "enter": {"type": "boolean", "default": false, "description": "Press Enter after typing the text (default false)."},
                                "restore_clipboard": {"type": "boolean", "default": true, "description": "Restore previous clipboard text after clipboard paste (default true)."},
                                "timeout_ms": {"type": "number", "description": "Optional timeout in milliseconds (default 15000, max 60000)"}
                            },
                            "required": ["token", "text"]
                        }
                    }
                ]
            }
        }),

        "tools/call" => {
            let tool_name = body
                .get("params")
                .and_then(|p| p.get("name").and_then(|n| n.as_str()))
                .unwrap_or("");
            let empty_obj = json!({});
            let arguments = body
                .get("params")
                .and_then(|p| p.get("arguments"))
                .unwrap_or(&empty_obj);

            if let Some((op, allow_readonly)) = desktop_tool_spec(tool_name) {
                return Some(
                    handle_desktop_tool_call(
                        state,
                        request_id,
                        tool_name,
                        op,
                        allow_readonly,
                        url_token,
                        arguments,
                        wait_grace,
                        transport,
                    )
                    .await,
                );
            }

            if tool_name != "shell_remote" {
                return Some(json!({"jsonrpc":"2.0","id":request_id,"error":{"code":-32601,"message":format!("Unknown tool: {}",tool_name)}}));
            }

            // Token from tool arguments (primary), fallback to query param
            let token = arguments
                .get("token")
                .and_then(|v| v.as_str())
                .or(url_token.as_deref())
                .unwrap_or("");

            // Parse the command up front so every outcome branch (including
            // rejections) can be audited. Without this, a rejected call would
            // have no cmd to log.
            let cmd = arguments.get("cmd").and_then(|v| v.as_str()).unwrap_or("");
            let requested_timeout_ms = arguments.get("timeout_ms").and_then(|v| v.as_u64());
            // MYS-2114: optional shell selector + working directory, forwarded
            // to the agent verbatim. Absent (or empty) → field omitted from the
            // payload, so a call that doesn't use them is byte-identical to the
            // pre-MYS-2114 message and old agents keep working.
            let shell = arguments
                .get("shell")
                .and_then(|v| v.as_str())
                .filter(|s| !s.is_empty());
            let cwd = arguments
                .get("cwd")
                .and_then(|v| v.as_str())
                .filter(|s| !s.is_empty());

            // Preserve legacy audit attribution, but never record even a short
            // token in the new transport's optional command audit.
            let audit_token = if transport == Transport::Sse { token } else { "" };
            let (session_id, permission) = match state.sessions.authenticate(token).await {
                Some(r) => r,
                None => {
                    // No session resolved → can't attribute to a per-session
                    // audit file, so nothing to record. (Invalid-token
                    // attempts aren't "commands run" on any session.)
                    return Some(json!({"jsonrpc":"2.0","id":request_id,"error":{"code":-32001,"message":"Invalid token"}}))
                }
            };

            // Default 30s, cap 300s (matches the tool description). Always
            // forward the effective timeout so the agent kills the command when
            // the relay gives up — otherwise long commands outlive the MCP
            // client's own timeout and surface as i/o errors.
            let timeout_ms_val = requested_timeout_ms.unwrap_or(30_000).min(300_000);

            if permission == Permission::ReadOnly {
                audit_mcp_call(
                    state, &session_id, audit_token, permission, cmd, timeout_ms_val,
                    0, "rejected_readonly", None, "", "",
                );
                return Some(json!({"jsonrpc":"2.0","id":request_id,"error":{"code":-32002,"message":"Read-only token cannot call shell_remote"}}));
            }

            let mcp_req_id = Uuid::new_v4().to_string();
            let proto_msg = build_mcp_exec_message(
                &session_id,
                cmd,
                timeout_ms_val,
                shell,
                cwd,
                &mcp_req_id,
            );

            let (tx, rx) = oneshot::channel();
            {
                state
                    .pending_mcp
                    .write()
                    .await
                    .insert(mcp_req_id.clone(), (session_id.clone(), tx));
            }

            {
                let agent_tx_option = {
                    state
                        .agent_broadcast
                        .read()
                        .await
                        .get(&session_id)
                        .and_then(|cm| cm.agent.clone())
                };
                match agent_tx_option {
                    Some(agent_tx) => {
                        // relay 出站（MYS-2287）：mcp:exec 是交互命令，只记账
                        // 不等待——限速不该让 AI 的每条命令都变慢。
                        let text = serde_json::to_string(&proto_msg).unwrap_or_default();
                        state.bandwidth.down.consume(text.len());
                        crate::relay::ws::deliver(&agent_tx, "mcp:exec", text);
                    }
                    None => {
                        state.pending_mcp.write().await.remove(&mcp_req_id);
                        audit_mcp_call(
                            state, &session_id, audit_token, permission, cmd, timeout_ms_val,
                            0, "no_agent", None, "", "",
                        );
                        return Some(json!({"jsonrpc":"2.0","id":request_id,"result":{"content":[{"type":"text","text":"Error: No agent connected for this session"}],"isError":true}}));
                    }
                }
            }

            // Wait `timeout_ms` plus a grace period: the agent applies the same
            // `timeout_ms` to the command, so waiting exactly that long would
            // make the relay's timeout fire first and swallow the agent's own
            // answer. Only when the grace expires too is the agent genuinely
            // unreachable.
            let timeout_dur = std::time::Duration::from_millis(timeout_ms_val) + wait_grace;
            let started = std::time::Instant::now();
            match tokio::time::timeout(timeout_dur, rx).await {
                Ok(Ok(result)) => {
                    let value: Value = serde_json::from_str(&result).unwrap_or_default();
                    let stdout = value.get("stdout").and_then(|v| v.as_str()).unwrap_or("");
                    let stderr = value.get("stderr").and_then(|v| v.as_str()).unwrap_or("");
                    let exit_code = value.get("exit_code").and_then(|v| v.as_i64()).unwrap_or(0);
                    let duration_ms = started.elapsed().as_millis() as u64;
                    audit_mcp_call(
                        state, &session_id, audit_token, permission, cmd, timeout_ms_val,
                        duration_ms, "ok", Some(exit_code), stdout, stderr,
                    );
                    let mut text = String::new();
                    if !stdout.is_empty() {
                        text.push_str(stdout);
                    }
                    if !stderr.is_empty() {
                        text.push_str(&format!("\n[stderr]\n{}", stderr));
                    }
                    if text.is_empty() {
                        text = format!("Exit code: {}", exit_code);
                    } else if exit_code != 0 {
                        // A failing command that still produced output (the
                        // common case on Windows: `findstr`, `dir` on a missing
                        // file) used to hide its exit code entirely, so the AI
                        // could not tell success from failure. Append it as a
                        // footer. `isError` deliberately stays unset: a non-zero
                        // exit code is a command result, not a tool failure
                        // (MCP clients treat isError as "the tool broke", which
                        // would mislabel `grep` returning 1).
                        text.push_str(&format!("\n[exit code: {}]", exit_code));
                    }
                    json!({"jsonrpc":"2.0","id":request_id,"result":{"content":[{"type":"text","text":text.trim()}]}})
                }
                _ => {
                    state.pending_mcp.write().await.remove(&mcp_req_id);
                    let duration_ms = started.elapsed().as_millis() as u64;
                    audit_mcp_call(
                        state, &session_id, audit_token, permission, cmd, timeout_ms_val,
                        duration_ms, "timeout", None, "", "",
                    );
                    let waited_secs = timeout_dur.as_secs();
                    json!({"jsonrpc":"2.0","id":request_id,"result":{"content":[{"type":"text","text":format!("Error: no response from agent within {}s (agent may be disconnected or busy)", waited_secs)}],"isError":true}})
                }
            }
        }

        _ => json!({
            "jsonrpc": "2.0",
            "id": request_id,
            "error": {"code": -32601, "message": format!("Unknown method: {}", method)}
        }),
    })
}

/// 处理 Computer Use MCP 桌面工具调用（`desktop_monitors` / `desktop_screenshot` /
/// `desktop_mouse` / `desktop_key` / `desktop_type`），Streamable HTTP 与旧版 SSE 共用。
#[allow(clippy::too_many_arguments)]
async fn handle_desktop_tool_call(
    state: &Arc<SharedState>,
    request_id: Value,
    tool_name: &str,
    op: &str,
    allow_readonly: bool,
    url_token: Option<String>,
    arguments: &Value,
    wait_grace: std::time::Duration,
    transport: Transport,
) -> Value {
    let token = arguments
        .get("token")
        .and_then(|v| v.as_str())
        .or(url_token.as_deref())
        .unwrap_or("");
    let audit_token = if transport == Transport::Sse { token } else { "" };
    let (session_id, permission) = match state.sessions.authenticate(token).await {
        Some(r) => r,
        None => {
            return json!({"jsonrpc":"2.0","id":request_id,"error":{"code":-32001,"message":"Invalid token"}});
        }
    };

    let timeout_ms_val = arguments
        .get("timeout_ms")
        .and_then(|v| v.as_u64())
        .unwrap_or(15_000)
        .clamp(1_000, 60_000);
    let audit_cmd = desktop_audit_summary(tool_name, arguments);

    if permission == Permission::ReadOnly && !allow_readonly {
        audit_mcp_call(
            state,
            &session_id,
            audit_token,
            permission,
            &audit_cmd,
            timeout_ms_val,
            0,
            "rejected_readonly",
            None,
            "",
            "",
        );
        return json!({
            "jsonrpc": "2.0",
            "id": request_id,
            "error": {
                "code": -32002,
                "message": format!("Read-only token cannot call {tool_name}")
            }
        });
    }

    // 能力快速拒绝：当 agent 已声明非空能力集但不包含 `desktop:mcp-v1`（例如 lean CLI
    // `shell-remote` 或旧版 agent），立刻返回清晰可诊断错误，不必空等超时。
    if let Some(info) = state.sessions.get(&session_id).await {
        if !info.capabilities.is_empty()
            && !info
                .capabilities
                .iter()
                .any(|c| c == crate::proto::CAP_DESKTOP_MCP)
        {
            let msg = if info.capabilities.iter().any(|c| c == "variant:cli") {
                "Error: Desktop Computer Use is not supported by this agent (lean CLI `shell-remote` build without desktop support; run `shell-remote-ui` on the target desktop).".to_string()
            } else {
                let ver = info
                    .agent_version
                    .as_deref()
                    .map(|v| format!(" (v{v})"))
                    .unwrap_or_default();
                format!(
                    "Error: Connected agent{ver} does not support Computer Use MCP (missing capability {}); upgrade the agent to `shell-remote-ui` with Computer Use support.",
                    crate::proto::CAP_DESKTOP_MCP
                )
            };
            audit_mcp_call(
                state,
                &session_id,
                audit_token,
                permission,
                &audit_cmd,
                timeout_ms_val,
                0,
                "unsupported_agent",
                None,
                "",
                &msg,
            );
            return json!({"jsonrpc":"2.0","id":request_id,"result":{"content":[{"type":"text","text":msg}],"isError":true}});
        }
    }

    let mcp_req_id = Uuid::new_v4().to_string();
    let proto_msg = build_mcp_desktop_message(&session_id, op, arguments, &mcp_req_id);

    let (tx, rx) = oneshot::channel();
    {
        state
            .pending_mcp
            .write()
            .await
            .insert(mcp_req_id.clone(), (session_id.clone(), tx));
    }

    let agent_tx_option = {
        state
            .agent_broadcast
            .read()
            .await
            .get(&session_id)
            .and_then(|cm| cm.agent.clone())
    };
    match agent_tx_option {
        Some(agent_tx) => {
            let text = serde_json::to_string(&proto_msg).unwrap_or_default();
            state.bandwidth.down.consume(text.len());
            if !crate::relay::ws::deliver(&agent_tx, "mcp:desktop", text) {
                state.pending_mcp.write().await.remove(&mcp_req_id);
                let msg = "Error: Agent channel unavailable or full; retry shortly";
                audit_mcp_call(
                    state,
                    &session_id,
                    audit_token,
                    permission,
                    &audit_cmd,
                    timeout_ms_val,
                    0,
                    "channel_full",
                    None,
                    "",
                    msg,
                );
                return json!({"jsonrpc":"2.0","id":request_id,"result":{"content":[{"type":"text","text":msg}],"isError":true}});
            }
        }
        None => {
            state.pending_mcp.write().await.remove(&mcp_req_id);
            audit_mcp_call(
                state,
                &session_id,
                audit_token,
                permission,
                &audit_cmd,
                timeout_ms_val,
                0,
                "no_agent",
                None,
                "",
                "",
            );
            return json!({"jsonrpc":"2.0","id":request_id,"result":{"content":[{"type":"text","text":"Error: No agent connected for this session"}],"isError":true}});
        }
    }

    let timeout_dur = std::time::Duration::from_millis(timeout_ms_val) + wait_grace;
    let started = std::time::Instant::now();
    match tokio::time::timeout(timeout_dur, rx).await {
        Ok(Ok(raw)) => {
            let duration_ms = started.elapsed().as_millis() as u64;
            let value: Value = serde_json::from_str(&raw).unwrap_or_default();
            if value.get("ok").and_then(|v| v.as_bool()) != Some(true) {
                let code = value.get("code").and_then(|v| v.as_str()).unwrap_or("");
                let err = value
                    .get("error")
                    .and_then(|v| v.as_str())
                    .unwrap_or("desktop operation failed");
                let text = if code.is_empty() {
                    format!("Error: {err}")
                } else {
                    format!("Error [{code}]: {err}")
                };
                audit_mcp_call(
                    state,
                    &session_id,
                    audit_token,
                    permission,
                    &audit_cmd,
                    timeout_ms_val,
                    duration_ms,
                    "error",
                    None,
                    "",
                    &text,
                );
                return json!({"jsonrpc":"2.0","id":request_id,"result":{"content":[{"type":"text","text":text}],"isError":true}});
            }

            let data = value.get("data").cloned().unwrap_or_else(|| json!({}));
            if tool_name == "desktop_screenshot" {
                let img_b64 = data
                    .get("image_base64")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string();
                let mime = data
                    .get("mime_type")
                    .and_then(|v| v.as_str())
                    .unwrap_or("image/jpeg")
                    .to_string();
                if img_b64.is_empty() {
                    let msg = "Error: agent returned empty screenshot data";
                    audit_mcp_call(
                        state,
                        &session_id,
                        audit_token,
                        permission,
                        &audit_cmd,
                        timeout_ms_val,
                        duration_ms,
                        "error",
                        None,
                        "",
                        msg,
                    );
                    return json!({"jsonrpc":"2.0","id":request_id,"result":{"content":[{"type":"text","text":msg}],"isError":true}});
                }
                let mut meta = data.clone();
                if let Some(obj) = meta.as_object_mut() {
                    obj.remove("image_base64");
                }
                let meta_text = serde_json::to_string(&meta).unwrap_or_else(|_| "{}".to_string());
                let audit_out = format!(
                    "{}x{}->{}x{} {} {}B",
                    meta.get("physical_width").and_then(|v| v.as_u64()).unwrap_or(0),
                    meta.get("physical_height").and_then(|v| v.as_u64()).unwrap_or(0),
                    meta.get("image_width").and_then(|v| v.as_u64()).unwrap_or(0),
                    meta.get("image_height").and_then(|v| v.as_u64()).unwrap_or(0),
                    meta.get("format").and_then(|v| v.as_str()).unwrap_or("jpeg"),
                    meta.get("bytes").and_then(|v| v.as_u64()).unwrap_or(0),
                );
                audit_mcp_call(
                    state,
                    &session_id,
                    audit_token,
                    permission,
                    &audit_cmd,
                    timeout_ms_val,
                    duration_ms,
                    "ok",
                    Some(0),
                    &audit_out,
                    "",
                );
                return json!({
                    "jsonrpc": "2.0",
                    "id": request_id,
                    "result": {
                        "content": [
                            {"type": "image", "data": img_b64, "mimeType": mime},
                            {"type": "text", "text": meta_text}
                        ]
                    }
                });
            }

            let out_text = serde_json::to_string(&data).unwrap_or_else(|_| "{}".to_string());
            audit_mcp_call(
                state,
                &session_id,
                audit_token,
                permission,
                &audit_cmd,
                timeout_ms_val,
                duration_ms,
                "ok",
                Some(0),
                &out_text,
                "",
            );
            json!({
                "jsonrpc": "2.0",
                "id": request_id,
                "result": {
                    "content": [{"type": "text", "text": out_text}]
                }
            })
        }
        _ => {
            state.pending_mcp.write().await.remove(&mcp_req_id);
            let duration_ms = started.elapsed().as_millis() as u64;
            audit_mcp_call(
                state,
                &session_id,
                audit_token,
                permission,
                &audit_cmd,
                timeout_ms_val,
                duration_ms,
                "timeout",
                None,
                "",
                "",
            );
            let waited_secs = timeout_dur.as_secs();
            json!({"jsonrpc":"2.0","id":request_id,"result":{"content":[{"type":"text","text":format!("Error: no response from agent within {}s (agent may be disconnected or busy)", waited_secs)}],"isError":true}})
        }
    }
}

/// Append one MCP command-audit line for a session's `.audit.jsonl` file.
/// No-op when `--record-dir` is unset (recorder is `None`). The MCP hot path
/// never blocks on auditing: the recorder's audit writer is fed via an
/// unbounded channel, so a slow disk can't stall a tool call.
#[allow(clippy::too_many_arguments)]
fn audit_mcp_call(
    state: &SharedState,
    session_id: &str,
    token: &str,
    permission: Permission,
    cmd: &str,
    timeout_ms: u64,
    duration_ms: u64,
    status: &str,
    exit_code: Option<i64>,
    stdout: &str,
    stderr: &str,
) {
    use crate::relay::recorder::{
        truncate_output, unix_ms, unix_ms_to_iso, token_prefix, AuditLine, AUDIT_OUTPUT_CAP,
    };
    let Some(recorder) = &state.recorder else { return; };
    let (stdout_t, stdout_len) = truncate_output(stdout, AUDIT_OUTPUT_CAP);
    let (stderr_t, stderr_len) = truncate_output(stderr, AUDIT_OUTPUT_CAP);
    let perm_str = match permission {
        Permission::ReadWrite => "rw",
        Permission::ReadOnly => "ro",
    };
    let ms = unix_ms();
    recorder.audit_mcp(
        session_id,
        AuditLine {
            ts: unix_ms_to_iso(ms),
            unix_ms: ms,
            session_id: session_id.to_string(),
            token_prefix: token_prefix(token),
            permission: perm_str.to_string(),
            cmd: cmd.to_string(),
            timeout_ms,
            duration_ms,
            status: status.to_string(),
            exit_code,
            stdout_len,
            stderr_len,
            stdout: stdout_t,
            stderr: stderr_t,
        },
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::relay::session::SessionRegistry;
    use crate::relay::RateLimiter;
    use axum::extract::{Query, State};
    use axum::response::IntoResponse;
    use serde_json::{json, Value};
    use std::collections::HashMap;
    use std::sync::Arc;
    use tokio::sync::{mpsc, oneshot, RwLock};

    fn make_state() -> Arc<SharedState> {
        Arc::new(SharedState::new(String::new(), 100 * 1024 * 1024, None, String::new(), String::new(), None))
    }

    fn make_state_with_recorder(dir: std::path::PathBuf) -> Arc<SharedState> {
        let recorder = std::sync::Arc::new(crate::relay::recorder::Recorder::new(dir));
        Arc::new(SharedState::new(
            String::new(),
            100 * 1024 * 1024,
            None,
            String::new(),
            String::new(),
            Some(recorder),
        ))
    }

    fn audit_tempdir() -> std::path::PathBuf {
        let p = std::env::temp_dir().join(format!("sr-mcp-audit-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&p).unwrap();
        p
    }

    /// Read the single `.audit.jsonl` line written for `sid` under `dir`.
    async fn read_audit_line(dir: &std::path::Path, sid: &str) -> serde_json::Value {
        let entry = std::fs::read_dir(dir)
            .unwrap()
            .into_iter()
            .map(|e| e.unwrap().path())
            .find(|p| {
                p.file_name()
                    .map(|n| n.to_string_lossy().starts_with(&format!("{}_", sid)))
                    .unwrap_or(false)
            })
            .expect("audit file for session must exist");
        let content = tokio::fs::read_to_string(&entry).await.unwrap();
        let line = content.lines().next().expect("audit file non-empty");
        serde_json::from_str(line).unwrap()
    }

    async fn mcp_send_and_recv(
        state: &Arc<SharedState>,
        params: HashMap<String, String>,
        body: Value,
    ) -> Value {
        let (tx, mut rx) = mpsc::channel::<String>(crate::relay::SSE_CHANNEL_CAPACITY);
        let sid = uuid::Uuid::new_v4().to_string();
        state.sse_sessions.write().await.insert(sid.clone(), tx);
        let mut p = params;
        p.insert("sessionId".into(), sid);
        let resp = messages_handler(
            State(state.clone()),
            axum::http::HeaderMap::new(),
            Query(p),
            axum::Json(body),
        )
        .await
        .into_response();
        assert_eq!(resp.status(), axum::http::StatusCode::ACCEPTED);
        let raw = tokio::time::timeout(std::time::Duration::from_secs(3), rx.recv())
            .await
            .unwrap()
            .unwrap();
        serde_json::from_str(&raw).unwrap()
    }

    #[tokio::test]
    async fn test_sse_handler_valid_token_returns_200() {
        let state = make_state();
        let response = sse_handler(
            State(state),
            axum::http::HeaderMap::new(),
            Query(HashMap::new()),
        )
        .await
        .into_response();
        assert_eq!(response.status(), axum::http::StatusCode::OK);
    }

    #[tokio::test]
    async fn test_sse_handler_no_token_returns_200() {
        let state = make_state();
        let response = sse_handler(
            State(state),
            axum::http::HeaderMap::new(),
            Query(HashMap::new()),
        )
        .await
        .into_response();
        assert_eq!(response.status(), axum::http::StatusCode::OK);
    }

    #[tokio::test]
    async fn test_messages_handler_initialize() {
        let state = make_state();
        let r = mcp_send_and_recv(
            &state,
            HashMap::new(),
            json!({"jsonrpc":"2.0","id":1,"method":"initialize"}),
        )
        .await;
        assert_eq!(r["result"]["protocolVersion"], "2024-11-05");
    }

    #[tokio::test]
    async fn test_messages_handler_tools_list() {
        let state = make_state();
        let r = mcp_send_and_recv(
            &state,
            HashMap::new(),
            json!({"jsonrpc":"2.0","id":2,"method":"tools/list"}),
        )
        .await;
        let tools = r["result"]["tools"].as_array().unwrap();
        let names: Vec<&str> = tools
            .iter()
            .filter_map(|t| t["name"].as_str())
            .collect();
        assert_eq!(
            names,
            vec![
                "shell_remote",
                "desktop_monitors",
                "desktop_screenshot",
                "desktop_mouse",
                "desktop_key",
                "desktop_type"
            ],
            "tools/list must expose shell_remote first plus all 5 Computer Use tools"
        );
    }

    #[tokio::test]
    async fn test_messages_handler_unknown_method() {
        let state = make_state();
        let r = mcp_send_and_recv(
            &state,
            HashMap::new(),
            json!({"jsonrpc":"2.0","id":3,"method":"unknown"}),
        )
        .await;
        assert_eq!(r["error"]["code"], -32601);
    }

    #[tokio::test]
    async fn test_messages_handler_invalid_token_returns_error() {
        let state = make_state();
        let r = mcp_send_and_recv(&state, HashMap::new(),
            json!({"jsonrpc":"2.0","id":6,"method":"tools/call","params":{"name":"shell_remote","arguments":{"token":"bad","cmd":"echo hello"}}})).await;
        assert_eq!(r["error"]["code"], -32001);
    }

    #[tokio::test]
    async fn test_messages_handler_shell_remote_without_agent() {
        let state = make_state();
        let r = state.sessions.register(None, "rw", None).await.unwrap();
        let _sid = r.session_id;
        let tokens = r.tokens;
        let r = mcp_send_and_recv(&state, HashMap::new(),
            json!({"jsonrpc":"2.0","id":4,"method":"tools/call","params":{"name":"shell_remote","arguments":{"token":tokens[0].0,"cmd":"echo hello"}}})).await;
        assert!(r["result"]["isError"].as_bool().unwrap_or(false));
    }

    #[tokio::test]
    async fn test_mcp_call_audited_no_agent() {
        // When --record-dir is enabled, a tool call that reaches the dispatch
        // stage but finds no connected agent must still be audited (status
        // "no_agent"), so the attempt is visible in the audit log.
        let dir = audit_tempdir();
        let state = make_state_with_recorder(dir.clone());
        let r = state.sessions.register(None, "rw", Some("auditbot".to_string())).await.unwrap();
            let _sid = r.session_id;
            let tokens = r.tokens;
        let r = mcp_send_and_recv(
            &state,
            HashMap::new(),
            json!({"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"shell_remote","arguments":{"token":tokens[0].0,"cmd":"echo hello"}}}),
        )
        .await;
        assert!(r["result"]["isError"].as_bool().unwrap_or(false));

        state.recorder.as_ref().unwrap().close("auditbot");
        tokio::time::sleep(std::time::Duration::from_millis(250)).await;

        let line = read_audit_line(&dir, "auditbot").await;
        assert_eq!(line["session_id"], "auditbot");
        assert_eq!(line["cmd"], "echo hello");
        assert_eq!(line["status"], "no_agent");
        assert_eq!(line["permission"], "rw");
        assert_eq!(line["token_prefix"], &tokens[0].0[..8]);
    }

    #[tokio::test]
    async fn test_mcp_call_audited_rejected_readonly() {
        // A read-only token attempting shell_remote is audited as
        // "rejected_readonly" (the command was attempted, not executed).
        let dir = audit_tempdir();
        let state = make_state_with_recorder(dir.clone());
        let r = state.sessions.register(None, "ro", Some("robot".to_string())).await.unwrap();
            let _sid = r.session_id;
            let tokens = r.tokens;
        let r = mcp_send_and_recv(
            &state,
            HashMap::new(),
            json!({"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"shell_remote","arguments":{"token":tokens[0].0,"cmd":"ls"}}}),
        )
        .await;
        assert_eq!(r["error"]["code"], -32002);

        state.recorder.as_ref().unwrap().close("robot");
        tokio::time::sleep(std::time::Duration::from_millis(250)).await;

        let line = read_audit_line(&dir, "robot").await;
        assert_eq!(line["session_id"], "robot");
        assert_eq!(line["cmd"], "ls");
        assert_eq!(line["status"], "rejected_readonly");
        assert_eq!(line["permission"], "ro");
    }

    #[tokio::test]
    async fn test_mcp_call_not_audited_when_recording_disabled() {
        // No --record-dir → recorder is None → no audit file is ever written.
        let dir = audit_tempdir();
        let state = make_state(); // recorder = None
        let r = state.sessions.register(None, "rw", Some("noaudit".to_string())).await.unwrap();
            let _sid = r.session_id;
            let tokens = r.tokens;
        let _ = mcp_send_and_recv(
            &state,
            HashMap::new(),
            json!({"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"shell_remote","arguments":{"token":tokens[0].0,"cmd":"echo hi"}}}),
        )
        .await;
        tokio::time::sleep(std::time::Duration::from_millis(150)).await;
        // Directory (a temp dir we created but the relay never writes to) has
        // no audit files.
        let any = std::fs::read_dir(&dir)
            .unwrap()
            .filter_map(|e| e.ok())
            .any(|e| e.path().to_string_lossy().ends_with(".audit.jsonl"));
        assert!(!any, "no audit file when --record-dir is unset");
    }

    #[tokio::test]
    async fn test_notifications_get_no_response() {
        // JSON-RPC notifications (no `id`) must not produce an SSE message.
        // The MCP client sends notifications/initialized after initialize;
        // responding would force id:null which the SDK rejects.
        let state = make_state();
        let (tx, mut rx) = mpsc::channel::<String>(crate::relay::SSE_CHANNEL_CAPACITY);
        let sid = uuid::Uuid::new_v4().to_string();
        state.sse_sessions.write().await.insert(sid.clone(), tx);

        let mut params = HashMap::new();
        params.insert("sessionId".into(), sid);
        let resp = messages_handler(
            State(state.clone()),
            axum::http::HeaderMap::new(),
            Query(params),
            axum::Json(json!({"jsonrpc":"2.0","method":"notifications/initialized"})),
        )
        .await
        .into_response();
        assert_eq!(resp.status(), axum::http::StatusCode::ACCEPTED);

        // Give the spawned task time to (not) send. No message should arrive.
        let got = tokio::time::timeout(std::time::Duration::from_millis(300), rx.recv()).await;
        assert!(got.is_err(), "notification must not produce a response");
    }

    #[tokio::test]
    async fn test_unknown_method_echoes_request_id() {
        // Errors for real requests (with id) must echo that id, never null.
        let state = make_state();
        let r = mcp_send_and_recv(
            &state,
            HashMap::new(),
            json!({"jsonrpc":"2.0","id":"req-42","method":"nope"}),
        )
        .await;
        assert_eq!(r["error"]["code"], -32601);
        assert_eq!(r["id"], "req-42");
    }

    /// Register a rw session with a connected agent channel and return
    /// `(token, rx)` — `rx` yields the raw messages the relay pushes to the agent.
    async fn register_with_agent(
        state: &Arc<SharedState>,
    ) -> (String, mpsc::Receiver<String>) {
        let (_sid, token, arx) = register_with_agent_full(state).await;
        (token, arx)
    }

    /// POST a raw JSON-RPC body and return the (ignored) HTTP status, without
    /// waiting for an SSE reply — used when the agent is expected to answer.
    async fn mcp_post_no_wait(state: &Arc<SharedState>, body: Value) {
        let (tx, _rx) = mpsc::channel::<String>(crate::relay::SSE_CHANNEL_CAPACITY);
        let sid = uuid::Uuid::new_v4().to_string();
        state.sse_sessions.write().await.insert(sid.clone(), tx);
        let mut p = HashMap::new();
        p.insert("sessionId".to_string(), sid);
        let resp = messages_handler(
            State(state.clone()),
            axum::http::HeaderMap::new(),
            Query(p),
            axum::Json(body),
        )
        .await
        .into_response();
        assert_eq!(resp.status(), axum::http::StatusCode::ACCEPTED);
    }

    /// Pull the next `mcp:exec` message from the agent channel as its payload.
    async fn next_mcp_exec_payload(rx: &mut mpsc::Receiver<String>) -> Value {
        let raw = tokio::time::timeout(std::time::Duration::from_secs(3), rx.recv())
            .await
            .expect("relay must push an mcp:exec message to the agent")
            .expect("agent channel must stay open");
        let msg: Value = serde_json::from_str(&raw).unwrap();
        assert_eq!(msg["type"], "mcp:exec");
        msg["payload"].clone()
    }

    #[tokio::test]
    async fn test_tools_list_schema_exposes_shell_and_cwd() {
        // MYS-2114: the AI agent must be able to discover the new selectors.
        let state = make_state();
        let r = mcp_send_and_recv(
            &state,
            HashMap::new(),
            json!({"jsonrpc":"2.0","id":1,"method":"tools/list"}),
        )
        .await;
        let props = &r["result"]["tools"][0]["inputSchema"]["properties"];
        assert_eq!(
            props["shell"]["enum"],
            json!(["auto", "powershell", "cmd"]),
            "shell must be an enum of auto/powershell/cmd, got {props}"
        );
        assert_eq!(
            props["shell"]["default"], "auto",
            "shell must default to auto (PowerShell when available), got {props}"
        );
        assert!(props["shell"]["type"] == "string");
        // The description must document the auto default + fallback, since that
        // is what tells the agent how to request cmd explicitly.
        let desc = props["shell"]["description"].as_str().unwrap();
        assert!(desc.contains("PowerShell"), "got {desc:?}");
        assert!(desc.contains("cmd"), "got {desc:?}");
        assert_eq!(props["cwd"]["type"], "string");
        // The new fields are optional: required must stay ["token","cmd"].
        assert_eq!(
            r["result"]["tools"][0]["inputSchema"]["required"],
            json!(["token", "cmd"])
        );
    }

    #[tokio::test]
    async fn test_tools_call_forwards_shell_and_cwd_to_agent() {
        let state = make_state();
        let (token, mut arx) = register_with_agent(&state).await;
        mcp_post_no_wait(&state, json!({"jsonrpc":"2.0","id":1,"method":"tools/call","params":{
            "name":"shell_remote",
            "arguments":{"token":token,"cmd":"echo hi","shell":"powershell","cwd":"C:\\Users\\me"}
        }})).await;

        let payload = next_mcp_exec_payload(&mut arx).await;
        assert_eq!(payload["cmd"], "echo hi");
        assert_eq!(payload["shell"], "powershell");
        assert_eq!(payload["cwd"], "C:\\Users\\me");
        assert!(payload["_mcp_request_id"].is_string());
    }

    #[tokio::test]
    async fn test_tools_call_omits_shell_and_cwd_when_absent() {
        // Backward compatibility: a call that doesn't use the new arguments
        // must produce the same payload as before (fields absent, not null) so
        // an older agent parses it unchanged.
        let state = make_state();
        let (token, mut arx) = register_with_agent(&state).await;
        mcp_post_no_wait(&state, json!({"jsonrpc":"2.0","id":1,"method":"tools/call","params":{
            "name":"shell_remote",
            "arguments":{"token":token,"cmd":"echo hello"}
        }})).await;

        let payload = next_mcp_exec_payload(&mut arx).await;
        assert_eq!(payload["cmd"], "echo hello");
        assert!(payload.get("shell").is_none(), "got {payload}");
        assert!(payload.get("cwd").is_none(), "got {payload}");
    }

    #[tokio::test]
    async fn test_tools_call_treats_empty_shell_and_cwd_as_absent() {
        let state = make_state();
        let (token, mut arx) = register_with_agent(&state).await;
        mcp_post_no_wait(&state, json!({"jsonrpc":"2.0","id":1,"method":"tools/call","params":{
            "name":"shell_remote",
            "arguments":{"token":token,"cmd":"echo hello","shell":"","cwd":""}
        }})).await;

        let payload = next_mcp_exec_payload(&mut arx).await;
        assert!(payload.get("shell").is_none(), "empty shell must be omitted, got {payload}");
        assert!(payload.get("cwd").is_none(), "empty cwd must be omitted, got {payload}");
    }

    /// Register a rw session with a connected agent and return
    /// `(session_id, token, rx)` — `rx` yields the raw messages the relay pushes
    /// to the agent.
    async fn register_with_agent_full(
        state: &Arc<SharedState>,
    ) -> (String, String, mpsc::Receiver<String>) {
        let r = state.sessions.register(None, "rw", None).await.unwrap();
        let token = r.tokens[0].0.clone();
        let (atx, arx) = mpsc::channel::<String>(crate::relay::SSE_CHANNEL_CAPACITY);
        let mut cm = crate::relay::ChannelMap::new();
        cm.agent = Some(atx);
        state.agent_broadcast.write().await.insert(r.session_id.clone(), cm);
        (r.session_id, token, arx)
    }

    #[tokio::test(start_paused = true)]
    async fn streamable_call_waits_for_agent_during_grace_without_sse() {
        let state = make_state();
        let (sid, token, mut agent) = register_with_agent_full(&state).await;
        let request = json!({
            "jsonrpc":"2.0", "id":"cmd", "method":"tools/call",
            "params":{"name":"shell_remote","arguments":{"cmd":"pwd","timeout_ms":100}}
        });
        let response = tokio::spawn(streamable_handler(
            State(state.clone()),
            axum::http::HeaderMap::new(),
            Query(HashMap::from([("token".into(), token)])),
            Ok(Json(request)),
        ));
        let payload = next_mcp_exec_payload(&mut agent).await;
        assert_eq!(payload["timeout_ms"], 100);
        tokio::time::advance(std::time::Duration::from_secs(4)).await;
        assert!(!response.is_finished());
        let msg = json!({
            "type":"mcp:result", "session_id":sid,
            "payload":{"_mcp_request_id":payload["_mcp_request_id"],"stdout":"/fixture","exit_code":0}
        });
        crate::relay::ws::route_agent_message(&state, &sid, &msg.to_string()).await;
        let response = response.await.unwrap();
        assert_eq!(response.status(), 200);
        let bytes = axum::body::to_bytes(response.into_body(), 1024).await.unwrap();
        let reply: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(reply["id"], "cmd");
        assert_eq!(result_text(&reply), "/fixture");
        assert!(state.pending_mcp.read().await.is_empty());
        assert!(state.sse_sessions.read().await.is_empty());
    }

    /// Drive one `tools/call` end to end against a scripted agent.
    ///
    /// `reply` gets the `mcp:exec` payload the relay sent the agent and returns
    /// the `mcp:result` payload to answer with — or `None` to stay silent (the
    /// "agent never answered" case). `grace` is the relay's extra wait, injected
    /// so timeout tests finish in milliseconds instead of the production 5s.
    async fn call_with_scripted_agent<F, Fut>(
        state: &Arc<SharedState>,
        args: Value,
        grace: std::time::Duration,
        reply: F,
    ) -> Value
    where
        F: FnOnce(Value) -> Fut,
        Fut: std::future::Future<Output = Option<Value>>,
    {
        let (session_id, token, mut arx) = register_with_agent_full(state).await;
        let mut args = args;
        args["token"] = json!(token);
        let body = json!({"jsonrpc":"2.0","id":7,"method":"tools/call",
                          "params":{"name":"shell_remote","arguments": args}});

        let task = {
            let state = state.clone();
            tokio::spawn(
                async move { process_mcp_request_with_grace(&state, None, &body, grace, Transport::Sse).await },
            )
        };

        let payload = next_mcp_exec_payload(&mut arx).await;
        if let Some(mut result) = reply(payload.clone()).await {
            result["_mcp_request_id"] = payload["_mcp_request_id"].clone();
            let msg = json!({
                "type": "mcp:result",
                "session_id": session_id,
                "payload": result
            })
            .to_string();
            crate::relay::ws::route_agent_message(state, &session_id, &msg).await;
        }
        task.await
            .unwrap()
            .expect("tools/call must always produce a response")
    }

    /// The text of a `tools/call` result content block.
    fn result_text(r: &Value) -> &str {
        r["result"]["content"][0]["text"].as_str().unwrap_or("")
    }

    #[tokio::test]
    async fn test_tools_call_nonzero_exit_appends_footer() {
        // A failing command that still produced output used to hide its exit
        // code, so the AI could not tell success from failure.
        let state = make_state();
        let r = call_with_scripted_agent(
            &state,
            json!({"cmd": "findstr nope file.txt"}),
            MCP_WAIT_GRACE,
            |_| async { Some(json!({"stdout":"x","stderr":"","exit_code":2})) },
        )
        .await;
        let text = result_text(&r);
        assert!(text.starts_with('x'), "got {text:?}");
        assert!(text.ends_with("[exit code: 2]"), "got {text:?}");
        // A non-zero exit code is a command result, not a tool failure:
        // `grep` returning 1 must not be reported as isError.
        assert_ne!(r["result"]["isError"], json!(true), "got {r}");
    }

    #[tokio::test]
    async fn test_tools_call_zero_exit_has_no_footer() {
        let state = make_state();
        let r = call_with_scripted_agent(
            &state,
            json!({"cmd": "echo hi"}),
            MCP_WAIT_GRACE,
            |_| async { Some(json!({"stdout":"hi","stderr":"","exit_code":0})) },
        )
        .await;
        let text = result_text(&r);
        assert_eq!(text, "hi", "exit code 0 must stay noise-free");
        assert!(!text.contains("exit code"), "got {text:?}");
    }

    #[tokio::test]
    async fn test_tools_call_empty_output_keeps_legacy_exit_code_line() {
        // Pre-existing behaviour: with no stdout/stderr at all, the exit code
        // is the whole answer.
        let state = make_state();
        let r = call_with_scripted_agent(
            &state,
            json!({"cmd": "exit 5"}),
            MCP_WAIT_GRACE,
            |_| async { Some(json!({"stdout":"","stderr":"","exit_code":5})) },
        )
        .await;
        assert_eq!(result_text(&r), "Exit code: 5");
    }

    #[tokio::test]
    async fn test_tools_call_result_arriving_after_timeout_ms_is_not_an_error() {
        // The agent applies `timeout_ms` to the command too, so its own timeout
        // answer lands *after* that deadline. The relay must still report it
        // rather than replacing it with a generic "no response" error.
        let state = make_state();
        let r = call_with_scripted_agent(
            &state,
            json!({"cmd": "sleep 10", "timeout_ms": 100}),
            std::time::Duration::from_secs(2),
            |_| async {
                tokio::time::sleep(std::time::Duration::from_millis(200)).await;
                Some(json!({
                    "stdout": "",
                    "stderr": "Command timed out after 0s",
                    "exit_code": -1
                }))
            },
        )
        .await;
        assert_ne!(r["result"]["isError"], json!(true), "got {r}");
        let text = result_text(&r);
        assert!(
            text.contains("Command timed out after"),
            "the agent's own timeout reason must survive, got {text:?}"
        );
        assert!(text.ends_with("[exit code: -1]"), "got {text:?}");
    }

    #[tokio::test]
    async fn test_tools_call_silent_agent_reports_no_response() {
        // Only when even the grace period expires is the agent genuinely
        // unreachable — and that must read differently from a command timeout.
        let state = make_state();
        let r = call_with_scripted_agent(
            &state,
            json!({"cmd": "echo hi", "timeout_ms": 100}),
            std::time::Duration::from_millis(100),
            |_| async { None },
        )
        .await;
        assert_eq!(r["result"]["isError"], json!(true), "got {r}");
        let text = result_text(&r);
        assert!(text.contains("no response from agent"), "got {text:?}");
    }

    #[tokio::test]
    async fn test_tools_list_description_documents_windows_usage() {
        // The AI discovers the Windows rules (default shell, `&&` limitation,
        // how to read exit codes) only from the tool description.
        let state = make_state();
        let r = mcp_send_and_recv(
            &state,
            HashMap::new(),
            json!({"jsonrpc":"2.0","id":1,"method":"tools/list"}),
        )
        .await;
        let desc = r["result"]["tools"][0]["description"].as_str().unwrap();
        for needle in ["powershell", "cmd", "cwd", "[exit code"] {
            assert!(desc.contains(needle), "description lacks {needle:?}: {desc}");
        }
        assert!(desc.contains("&&"), "must warn about PowerShell 5.1 `&&`: {desc}");
        assert!(desc.contains("Exit code:"), "must document the empty-output form: {desc}");
    }

    #[tokio::test]
    async fn test_tools_list_description_mentions_file_transfer() {
        let state = make_state();
        let r = mcp_send_and_recv(
            &state,
            HashMap::new(),
            json!({"jsonrpc":"2.0","id":1,"method":"tools/list"}),
        )
        .await;
        let desc = r["result"]["tools"][0]["description"].as_str().unwrap();
        assert!(desc.contains("/agent/mcp/put"));
        assert!(desc.contains("/agent/mcp/get"));
        assert!(desc.contains("X-SR-Token"));
    }

    // ── Computer Use MCP tests (MYS-3622) ─────────────────────────

    async fn register_with_agent_perm(
        state: &Arc<SharedState>,
        perm: &str,
        sid: Option<String>,
        caps: Vec<String>,
    ) -> (String, String, mpsc::Receiver<String>) {
        let r = state.sessions.register(None, perm, sid).await.unwrap();
        let token = r.tokens[0].0.clone();
        if !caps.is_empty() {
            state.sessions.update_capabilities(&r.session_id, caps).await;
        }
        let (atx, arx) = mpsc::channel::<String>(crate::relay::SSE_CHANNEL_CAPACITY);
        let mut cm = crate::relay::ChannelMap::new();
        cm.agent = Some(atx);
        state
            .agent_broadcast
            .write()
            .await
            .insert(r.session_id.clone(), cm);
        (r.session_id, token, arx)
    }

    async fn next_mcp_desktop_payload(rx: &mut mpsc::Receiver<String>) -> Value {
        let raw = tokio::time::timeout(std::time::Duration::from_secs(3), rx.recv())
            .await
            .expect("relay must push mcp:desktop message to agent")
            .expect("agent channel open");
        let msg: Value = serde_json::from_str(&raw).unwrap();
        assert_eq!(msg["type"], "mcp:desktop");
        msg["payload"].clone()
    }

    #[tokio::test]
    async fn test_desktop_readonly_allows_monitors_and_screenshot_blocks_input() {
        let dir = audit_tempdir();
        let state = make_state_with_recorder(dir.clone());
        let (sid, ro_token, mut arx) = register_with_agent_perm(
            &state,
            "ro",
            Some("rodesk1".into()),
            vec![crate::proto::CAP_DESKTOP_MCP.to_string()],
        )
        .await;

        // 1. 只读 token 拒绝 mouse / key / type（-32002）
        for (tool, args) in [
            ("desktop_mouse", json!({"token": &ro_token, "action": "click", "x": 10, "y": 20})),
            ("desktop_key", json!({"token": &ro_token, "keys": "Ctrl+C"})),
            ("desktop_type", json!({"token": &ro_token, "text": "super-secret-password"})),
        ] {
            let r = mcp_send_and_recv(
                &state,
                HashMap::new(),
                json!({"jsonrpc":"2.0","id":10,"method":"tools/call","params":{"name":tool,"arguments":args}}),
            )
            .await;
            assert_eq!(r["error"]["code"], -32002, "{tool} must be denied for ro token: {r}");
        }

        // 2. 只读 token 允许 desktop_screenshot（同时走 Streamable HTTP 验证）
        let req = json!({
            "jsonrpc": "2.0",
            "id": "shot-ro",
            "method": "tools/call",
            "params": {
                "name": "desktop_screenshot",
                "arguments": {"token": &ro_token, "format": "png", "max_width": 1280}
            }
        });
        let resp_task = tokio::spawn(streamable_handler(
            State(state.clone()),
            axum::http::HeaderMap::new(),
            Query(HashMap::new()),
            Ok(Json(req)),
        ));
        let payload = next_mcp_desktop_payload(&mut arx).await;
        assert_eq!(payload["op"], "screenshot");
        assert_eq!(payload["format"], "png");
        assert_eq!(payload["max_width"], 1280);
        // token 绝不得透传进发往 agent 的 mcp:desktop 载荷
        assert!(payload.get("token").is_none(), "token must be stripped: {payload}");

        let reply_msg = json!({
            "type": "mcp:desktop_result",
            "session_id": sid,
            "payload": {
                "_mcp_request_id": payload["_mcp_request_id"],
                "ok": true,
                "data": {
                    "image_base64": "iVBORw0KGgoAAAANSUhEUg==",
                    "mime_type": "image/png",
                    "format": "png",
                    "bytes": 16,
                    "physical_width": 1920,
                    "physical_height": 1080,
                    "image_width": 1280,
                    "image_height": 720,
                    "scale_x": 1.5,
                    "scale_y": 1.5,
                    "monitor_index": 0,
                    "monitor_name": "\\\\.\\DISPLAY2",
                    "dpi_scale": 1.25
                }
            }
        });
        crate::relay::ws::route_agent_message(&state, &sid, &reply_msg.to_string()).await;

        let http_resp = resp_task.await.unwrap();
        assert_eq!(http_resp.status(), 200);
        let bytes = axum::body::to_bytes(http_resp.into_body(), 1024 * 1024)
            .await
            .unwrap();
        let rpc: Value = serde_json::from_slice(&bytes).unwrap();
        let content = rpc["result"]["content"].as_array().unwrap();
        assert_eq!(content.len(), 2);
        assert_eq!(content[0]["type"], "image");
        assert_eq!(content[0]["mimeType"], "image/png");
        assert_eq!(content[0]["data"], "iVBORw0KGgoAAAANSUhEUg==");
        assert_eq!(content[1]["type"], "text");
        let meta: Value = serde_json::from_str(content[1]["text"].as_str().unwrap()).unwrap();
        assert_eq!(meta["physical_width"], 1920);
        assert_eq!(meta["image_width"], 1280);
        assert_eq!(meta["dpi_scale"], 1.25);
        assert!(meta.get("image_base64").is_none(), "metadata text must not duplicate base64");

        // 3. 审计日志不得泄露敏感文本、base64 图片或 Streamable token 明文
        state.recorder.as_ref().unwrap().close("rodesk1");
        tokio::time::sleep(std::time::Duration::from_millis(250)).await;
        let entry = std::fs::read_dir(&dir)
            .unwrap()
            .map(|e| e.unwrap().path())
            .find(|p| p.to_string_lossy().contains("rodesk1_"))
            .expect("audit file must exist");
        let raw_audit = tokio::fs::read_to_string(&entry).await.unwrap();
        assert!(
            !raw_audit.contains("super-secret-password"),
            "audit log must NEVER record desktop_type text: {raw_audit}"
        );
        assert!(
            !raw_audit.contains("iVBORw0KGgoAAAANSUhEUg=="),
            "audit log must NEVER dump screenshot base64: {raw_audit}"
        );
        assert!(
            !raw_audit.contains(&ro_token),
            "audit log must NEVER contain full token: {raw_audit}"
        );
        assert!(raw_audit.contains("desktop_screenshot"));
        assert!(raw_audit.contains("1920x1080->1280x720 png 16B"));
    }

    #[tokio::test]
    async fn test_desktop_fast_fails_for_lean_cli_and_old_agent() {
        let state = make_state();
        // lean CLI（有 variant:cli 但无 desktop:mcp-v1）
        let (_sid1, tok_cli, _arx1) = register_with_agent_perm(
            &state,
            "rw",
            Some("lean01".into()),
            vec!["variant:cli".into(), "web:proxy-v1".into()],
        )
        .await;
        let r1 = mcp_send_and_recv(
            &state,
            HashMap::new(),
            json!({
                "jsonrpc": "2.0",
                "id": 1,
                "method": "tools/call",
                "params": {"name": "desktop_monitors", "arguments": {"token": tok_cli}}
            }),
        )
        .await;
        assert_eq!(r1["result"]["isError"], json!(true));
        let txt1 = result_text(&r1);
        assert!(
            txt1.contains("shell-remote-ui") && txt1.contains("CLI"),
            "lean CLI error must explain why: {txt1}"
        );

        // 旧版 agent（有 codec:h264 但无 desktop:mcp-v1）
        let (_sid2, tok_old, _arx2) = register_with_agent_perm(
            &state,
            "rw",
            Some("oldag1".into()),
            vec!["codec:h264".into(), "backend:dxgi".into()],
        )
        .await;
        let r2 = mcp_send_and_recv(
            &state,
            HashMap::new(),
            json!({
                "jsonrpc": "2.0",
                "id": 2,
                "method": "tools/call",
                "params": {"name": "desktop_screenshot", "arguments": {"token": tok_old}}
            }),
        )
        .await;
        assert_eq!(r2["result"]["isError"], json!(true));
        let txt2 = result_text(&r2);
        assert!(
            txt2.contains(crate::proto::CAP_DESKTOP_MCP),
            "old agent error must name missing capability: {txt2}"
        );
    }

    #[tokio::test]
    async fn test_desktop_rw_mouse_key_type_and_agent_error_propagation() {
        let state = make_state();
        let (sid, rw_token, mut arx) = register_with_agent_perm(
            &state,
            "rw",
            Some("rwdesk1".into()),
            vec![crate::proto::CAP_DESKTOP_MCP.to_string()],
        )
        .await;

        // 1. desktop_mouse 成功路径（SSE 通道）
        let body = json!({
            "jsonrpc": "2.0",
            "id": "m1",
            "method": "tools/call",
            "params": {
                "name": "desktop_mouse",
                "arguments": {"token": &rw_token, "action": "click", "x": 640, "y": 360, "coord_width": 1280, "coord_height": 720}
            }
        });
        let task = {
            let state = state.clone();
            tokio::spawn(async move {
                process_mcp_request(&state, None, &body, Transport::Sse).await
            })
        };
        let payload = next_mcp_desktop_payload(&mut arx).await;
        assert_eq!(payload["op"], "mouse");
        assert_eq!(payload["action"], "click");
        assert_eq!(payload["coord_width"], 1280);
        let reply = json!({
            "type": "mcp:desktop_result",
            "session_id": sid,
            "payload": {
                "_mcp_request_id": payload["_mcp_request_id"],
                "ok": true,
                "data": {"action": "click", "monitor_x": 960, "monitor_y": 540, "desktop_x": 960, "desktop_y": 540}
            }
        });
        crate::relay::ws::route_agent_message(&state, &sid, &reply.to_string()).await;
        let res = task.await.unwrap().unwrap();
        assert_ne!(res["result"]["isError"], json!(true));
        let data: Value = serde_json::from_str(result_text(&res)).unwrap();
        assert_eq!(data["desktop_x"], 960);

        // 2. agent 返回锁屏/UAC 诊断错误 → isError=true 并透出 code + error
        let err_body = json!({
            "jsonrpc": "2.0",
            "id": "s_err",
            "method": "tools/call",
            "params": {
                "name": "desktop_screenshot",
                "arguments": {"token": &rw_token}
            }
        });
        let task2 = {
            let state = state.clone();
            tokio::spawn(async move {
                process_mcp_request(&state, None, &err_body, Transport::Streamable).await
            })
        };
        let p2 = next_mcp_desktop_payload(&mut arx).await;
        let err_reply = json!({
            "type": "mcp:desktop_result",
            "session_id": sid,
            "payload": {
                "_mcp_request_id": p2["_mcp_request_id"],
                "ok": false,
                "code": "CAPTURE_UNAVAILABLE",
                "error": "interactive desktop unavailable (Session 0 or UAC secure desktop)"
            }
        });
        crate::relay::ws::route_agent_message(&state, &sid, &err_reply.to_string()).await;
        let res2 = task2.await.unwrap().unwrap();
        assert_eq!(res2["result"]["isError"], json!(true));
        assert!(result_text(&res2).contains("CAPTURE_UNAVAILABLE"));
        assert!(result_text(&res2).contains("Session 0"));
    }
}
