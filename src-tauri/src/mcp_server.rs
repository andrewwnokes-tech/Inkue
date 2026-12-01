//! Local HTTP API & MCP (Model Context Protocol) server for AI-assisted show building.
//!
//! Binds safely to `127.0.0.1:<port>` (default `19520`) so local AI tools
//! (Antigravity, Claude, Codex, or local scripts) can inspect the open workspace,
//! batch-create trimmed/faded stinger cues from audio folders, build full shows
//! from technical timelines, bulk-edit cues in one undoable step, and audition
//! cues live while the React UI updates in real time.
//!
//! When **Showtime Lock** is engaged (`mcp_enabled == false`), discovery
//! (`initialize`, `tools/list`, read-only `get_show_state`) remains available
//! while all mutations, folder scans, and transport triggers are rejected.

use std::collections::{HashMap, HashSet};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU16, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::{json, Value};
use uuid::Uuid;

use crate::{
    commands::{
        cue_cmds::{
            apply_cue_properties_with_engines, build_preview_voice, set_file_path_resetting_clip,
            MergePolicy,
        },
        cue_list_cmds::CueListInfo,
        device_cmds::{apply_set_output_patch, resolve_or_create_output_patch},
        undo_cmds::push_snapshot_for_workspace,
    },
    cue::{
        context::{CueContext, CueEvent},
        decoded_audio::{apply_decoded_audio, collect_decoded_audio, DecodedAudio},
        media_decode::{decode_audio_track, probe_audio_metadata},
        registry::CueRegistry,
        traits::Cue,
        types::{CueType, FadeCurve},
    },
    engine::{
        device_manager::DeviceInfo,
        engine_traits::{AudioEngineApi, DmxEngineApi, OutputEngineApi},
        output_engine::{ContentRequest, CrossfadePhase, CrossfadeRequest, OutputId},
        ring_command::FadeCurve as EngineFadeCurve,
        ring_command::VoiceId,
        AudioEngine, DmxEngine,
    },
    health::{self, HealthAlert, HealthLevel},
    show::{
        cue_list::{CueList, CueListMode},
        transport::Transport,
        undo_stack::UndoHistory,
        workspace::Workspace,
    },
    state::AppState,
};

const AUDIO_EXTENSIONS: &[&str] = &["mp3", "wav", "flac", "ogg", "aac", "m4a", "aiff", "aif"];

/// Callback used by [`McpContext`] to emit live UI refresh events without
/// coupling `mcp_server` (or integration test binaries) to Tauri's windowing runtime.
pub type McpEventSink = Arc<dyn Fn(&str, Value) + Send + Sync>;

/// Pending in-flight UISDK roundtrip channels keyed by `request_id`.
pub type UiRequestMap = Arc<Mutex<HashMap<String, crossbeam_channel::Sender<Result<Value, String>>>>>;

/// Shared handles required by the MCP / HTTP server.
///
/// Decoupled from `tauri::State` so both the live Tauri app and Rust
/// integration tests can construct and drive [`handle_mcp_jsonrpc`] / [`call_tool`].
#[derive(Clone)]
pub struct McpContext {
    pub workspace: Arc<Mutex<Workspace>>,
    pub audio_engine: Arc<AudioEngine>,
    pub output_engine: Arc<dyn OutputEngineApi>,
    pub dmx_engine: Arc<DmxEngine>,
    pub registry: Arc<Mutex<CueRegistry>>,
    pub undo_stack: Arc<Mutex<UndoHistory>>,
    pub last_go_at: Arc<AtomicU64>,
    pub mcp_enabled: Arc<AtomicBool>,
    pub mcp_port: Arc<AtomicU16>,
    pub event_sink: Option<McpEventSink>,
    pub ui_requests: UiRequestMap,
}

struct NoopOutputEngine;
impl OutputEngineApi for NoopOutputEngine {
    fn show_content(&self, _req: ContentRequest<'_>) -> anyhow::Result<VoiceId> {
        Ok(Uuid::new_v4())
    }
    fn stop_content(&self, _v: VoiceId, _vf: u32, _af: u32) {}
    fn hard_stop_current(&self) {}
    fn panic_stop(&self) {}
    fn video_audio_voice(&self, _v: VoiceId) -> Option<VoiceId> { None }
    fn resync_audio_to_video(&self, _v: VoiceId) {}
    fn get_voice_opacity(&self, _v: VoiceId) -> f32 { 1.0 }
    fn set_voice_opacity(&self, _v: VoiceId, _opacity: f32) {}
    fn stop_voice(&self, _v: VoiceId, _f: u32) -> anyhow::Result<()> { Ok(()) }
    fn pause_voice(&self, _v: VoiceId) -> anyhow::Result<()> { Ok(()) }
    fn resume_voice(&self, _v: VoiceId) -> anyhow::Result<()> { Ok(()) }
    fn seek_voice_ms(&self, _v: VoiceId, _p: u64) {}
    fn show_text_overlay(&self, _ass_text: &str, _output: Option<OutputId>) {}
    fn clear_text_overlay(&self, _output: Option<OutputId>) {}
    fn begin_eof_fade_out(&self, _v: VoiceId, _fade_ms: u32) -> bool { true }
    fn devamp_voice(&self, _v: VoiceId, _stop_at_end: bool) {}
    fn start_preloaded(&self, _v: VoiceId) -> bool { true }
    fn link_crossfade(&self, _request: &CrossfadeRequest) -> bool { true }
    fn crossfade_phase(&self, _incoming: VoiceId) -> CrossfadePhase { CrossfadePhase::None }
    fn hold_crossfade(&self, _incoming: VoiceId, _paused: bool) {}
    fn release_crossfade(&self, _incoming: VoiceId) {}
}

impl McpContext {
    /// Build an [`McpContext`] backed by the live [`AppState`].
    pub fn from_app_state(state: &AppState, event_sink: Option<McpEventSink>) -> Self {
        Self {
            workspace: Arc::clone(&state.workspace),
            audio_engine: Arc::clone(&state.audio_engine),
            output_engine: Arc::clone(&state.output_engine) as Arc<dyn OutputEngineApi>,
            dmx_engine: Arc::clone(&state.dmx_engine),
            registry: Arc::clone(&state.registry),
            undo_stack: Arc::clone(&state.undo_stack),
            last_go_at: Arc::clone(&state.last_go_at),
            mcp_enabled: Arc::clone(&state.mcp_enabled),
            mcp_port: Arc::clone(&state.mcp_port),
            event_sink,
            ui_requests: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    /// Build a headless [`McpContext`] for integration tests without Tauri windows.
    pub fn new_for_test(
        workspace: Workspace,
        audio_engine: Arc<AudioEngine>,
        registry: CueRegistry,
    ) -> Self {
        Self {
            workspace: Arc::new(Mutex::new(workspace)),
            audio_engine,
            output_engine: Arc::new(NoopOutputEngine),
            dmx_engine: Arc::new(DmxEngine::new()),
            registry: Arc::new(Mutex::new(registry)),
            undo_stack: Arc::new(Mutex::new(UndoHistory::new())),
            last_go_at: Arc::new(AtomicU64::new(0)),
            mcp_enabled: Arc::new(AtomicBool::new(true)),
            mcp_port: Arc::new(AtomicU16::new(0)),
            event_sink: None,
            ui_requests: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    /// Complete a pending UISDK request started by [`Self::request_ui_sdk`].
    pub fn complete_ui_request(&self, request_id: &str, result: Result<Value, String>) -> bool {
        let sender = self
            .ui_requests
            .lock()
            .ok()
            .and_then(|mut map| map.remove(request_id));
        if let Some(tx) = sender {
            let _ = tx.send(result);
            true
        } else {
            false
        }
    }

    fn request_ui_sdk(&self, kind: &str, params: Value) -> Result<Value, String> {
        if self.event_sink.is_none() {
            return Err(
                "UISDK requires a live Inkue WebView window (no UI event sink attached in headless context)"
                    .to_string(),
            );
        }
        let request_id = Uuid::new_v4().to_string();
        let (tx, rx) = crossbeam_channel::bounded::<Result<Value, String>>(1);
        {
            let mut map = self.ui_requests.lock().map_err(|e| e.to_string())?;
            map.insert(request_id.clone(), tx);
        }
        self.emit_event(
            "ui-sdk-request",
            json!({
                "request_id": request_id,
                "kind": kind,
                "params": params,
            }),
        );
        match rx.recv_timeout(Duration::from_secs(5)) {
            Ok(res) => res,
            Err(_) => {
                if let Ok(mut map) = self.ui_requests.lock() {
                    map.remove(&request_id);
                }
                Err("Timed out waiting for live UI window response (ensure Inkue window is open)".to_string())
            }
        }
    }

    fn emit_event(&self, event: &str, payload: Value) {
        if let Some(ref sink) = self.event_sink {
            sink(event, payload);
        }
    }

    fn is_enabled(&self) -> bool {
        self.mcp_enabled.load(Ordering::Relaxed)
    }

    fn make_cue_context(&self, ws: &Workspace) -> CueContext {
        let (tx, _rx) = crossbeam_channel::unbounded::<CueEvent>();
        CueContext::new(
            Arc::clone(&self.audio_engine) as Arc<dyn AudioEngineApi>,
            Arc::clone(&self.output_engine),
            tx,
            ws.preferences.audio.default_fade_out_ms,
            ws.output_patches.clone(),
            ws.default_output_patch_id,
            ws.osc_patches.clone(),
            Arc::clone(&self.dmx_engine) as Arc<dyn DmxEngineApi>,
            ws.fixtures.clone(),
            ws.fixture_groups.clone(),
            ws.input_patches.clone(),
            ws.preferences.audio.audio_buffer_size,
        )
    }

    fn emit_workspace_refresh(&self, ws: &Workspace, lists_changed: bool) {
        if self.event_sink.is_none() {
            return;
        }
        if lists_changed {
            let infos: Vec<CueListInfo> = ws
                .cue_lists
                .iter()
                .map(|cl| CueListInfo {
                    id: cl.id.to_string(),
                    name: cl.name.clone(),
                    mode: cl.mode,
                })
                .collect();
            self.emit_event(
                "cue-lists-changed",
                json!({
                    "cue_lists": infos,
                    "active_cue_list_id": ws.active_cue_list_id.to_string(),
                }),
            );
        }
        let ph = ws
            .active_cue_list()
            .and_then(|cl| cl.playhead_cue_id)
            .map(|u| u.to_string());
        self.emit_event("playhead-moved", json!({ "cue_id": ph }));
        self.emit_event("workspace-modified", json!({}));
        self.emit_event("cue-list-refresh", json!({}));
    }
}

/// Start the localhost HTTP / MCP server on `127.0.0.1:<mcp_port>` in a background thread.
///
/// Binding failures are logged and surfaced via [`health`] rather than failing startup.
pub fn start(ctx: McpContext) -> std::io::Result<u16> {
    let port = ctx.mcp_port.load(Ordering::Relaxed);
    let addr = SocketAddr::from(([127, 0, 0, 1], port));
    let listener = match TcpListener::bind(addr) {
        Ok(l) => {
            health::clear("mcp-server");
            l
        }
        Err(e) => {
            log::warn!("[mcp] failed to bind 127.0.0.1:{port}: {e}");
            health::set(HealthAlert::new(
                "mcp-server",
                HealthLevel::Warning,
                format!("AI / MCP local server could not bind 127.0.0.1:{port} ({e})"),
            ));
            return Err(e);
        }
    };
    let bound_port = listener.local_addr()?.port();
    ctx.mcp_port.store(bound_port, Ordering::Relaxed);
    log::info!("[mcp] listening on http://127.0.0.1:{bound_port}/mcp");

    std::thread::Builder::new()
        .name("inkue-mcp-http".to_string())
        .spawn(move || {
            for stream in listener.incoming() {
                match stream {
                    Ok(stream) => {
                        let c = ctx.clone();
                        std::thread::spawn(move || handle_http_connection(c, stream));
                    }
                    Err(e) => {
                        log::debug!("[mcp] accept error: {e}");
                    }
                }
            }
        })?;

    Ok(bound_port)
}

// ---------------------------------------------------------------------------
// Minimal HTTP/1.1 Server
// ---------------------------------------------------------------------------

fn handle_http_connection(ctx: McpContext, mut stream: TcpStream) {
    let _ = stream.set_read_timeout(Some(Duration::from_secs(30)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(30)));

    let mut reader = BufReader::new(match stream.try_clone() {
        Ok(s) => s,
        Err(_) => return,
    });

    loop {
        let mut request_line = String::new();
        match reader.read_line(&mut request_line) {
            Ok(0) | Err(_) => return,
            Ok(_) => {}
        }
        let trimmed_line = request_line.trim_end_matches(&['\r', '\n'][..]);
        if trimmed_line.is_empty() {
            continue;
        }
        let mut parts = trimmed_line.split_whitespace();
        let method = parts.next().unwrap_or("");
        let path = parts.next().unwrap_or("/");

        let mut content_length: usize = 0;
        let mut chunked = false;
        let mut connection_close = false;
        loop {
            let mut line = String::new();
            match reader.read_line(&mut line) {
                Ok(0) | Err(_) => return,
                Ok(_) => {}
            }
            let h = line.trim_end_matches(&['\r', '\n'][..]);
            if h.is_empty() {
                break;
            }
            if let Some((k, v)) = h.split_once(':') {
                let key = k.trim().to_ascii_lowercase();
                let val = v.trim();
                if key == "content-length" {
                    content_length = val.parse::<usize>().unwrap_or(0);
                } else if key == "transfer-encoding" && val.to_ascii_lowercase().contains("chunked") {
                    chunked = true;
                } else if key == "connection" && val.eq_ignore_ascii_case("close") {
                    connection_close = true;
                }
            }
        }

        let body = if chunked {
            match read_chunked_body(&mut reader) {
                Ok(b) => b,
                Err(_) => {
                    let _ = write_http_response(&mut stream, 400, "Bad Request", None);
                    return;
                }
            }
        } else if content_length > 0 {
            if content_length > 16 * 1024 * 1024 {
                let _ = write_http_response(&mut stream, 413, "Payload Too Large", None);
                return;
            }
            let mut buf = vec![0u8; content_length];
            if reader.read_exact(&mut buf).is_err() {
                return;
            }
            buf
        } else {
            Vec::new()
        };

        let route = path.split('?').next().unwrap_or("/");
        let keep_alive = !connection_close;

        match (method, route) {
            ("OPTIONS", _) => {
                let _ = write_http_response(&mut stream, 204, "No Content", None);
            }
            ("GET", "/api/status") | ("GET", "/health") => {
                let ws_name = ctx
                    .workspace
                    .lock()
                    .map(|w| w.metadata.name.clone())
                    .unwrap_or_else(|_| "Unknown".to_string());
                let payload = json!({
                    "ok": true,
                    "enabled": ctx.is_enabled(),
                    "showtime_lock": !ctx.is_enabled(),
                    "port": ctx.mcp_port.load(Ordering::Relaxed),
                    "workspace_name": ws_name,
                });
                let _ = write_json_response(&mut stream, 200, "OK", &payload);
            }
            ("GET", "/api/show") => {
                match tool_get_show_state(&ctx, &json!({})) {
                    Ok(val) => {
                        let _ = write_json_response(&mut stream, 200, "OK", &val);
                    }
                    Err(e) => {
                        let _ = write_json_response(&mut stream, 500, "Internal Server Error", &json!({ "ok": false, "error": e }));
                    }
                }
            }
            ("GET", "/api/ui") => {
                match call_tool(&ctx, "ui_inspect", &json!({})) {
                    Ok(val) => {
                        let _ = write_json_response(&mut stream, 200, "OK", &json!({ "ok": true, "result": val }));
                    }
                    Err(err) => {
                        let _ = write_json_response(&mut stream, 400, "Bad Request", &json!({ "ok": false, "error": err }));
                    }
                }
            }
            ("POST", "/api/ui") => {
                let Ok(req_json) = serde_json::from_slice::<Value>(&body) else {
                    let _ = write_json_response(&mut stream, 400, "Bad Request", &json!({ "ok": false, "error": "Invalid JSON body" }));
                    if !keep_alive { return; }
                    continue;
                };
                match call_tool(&ctx, "ui_action", &req_json) {
                    Ok(result) => {
                        let _ = write_json_response(&mut stream, 200, "OK", &json!({ "ok": true, "result": result }));
                    }
                    Err(err) => {
                        let status = if err.contains("Showtime Lock") { 403 } else { 400 };
                        let reason = if status == 403 { "Forbidden" } else { "Bad Request" };
                        let _ = write_json_response(&mut stream, status, reason, &json!({ "ok": false, "error": err }));
                    }
                }
            }
            ("POST", "/api/ui-callback") => {
                let Ok(req_json) = serde_json::from_slice::<Value>(&body) else {
                    let _ = write_json_response(&mut stream, 400, "Bad Request", &json!({ "ok": false, "error": "Invalid JSON body" }));
                    if !keep_alive { return; }
                    continue;
                };
                let req_id = req_json.get("request_id").and_then(Value::as_str).unwrap_or("");
                let ok = req_json.get("ok").and_then(Value::as_bool).unwrap_or(false);
                let payload = if ok {
                    Ok(req_json.get("result").cloned().unwrap_or(Value::Null))
                } else {
                    Err(req_json
                        .get("error")
                        .and_then(Value::as_str)
                        .unwrap_or("UI SDK action failed")
                        .to_string())
                };
                let matched = ctx.complete_ui_request(req_id, payload);
                let _ = write_json_response(&mut stream, 200, "OK", &json!({ "ok": matched }));
            }
            ("POST", "/api/tool") => {
                let Ok(req_json) = serde_json::from_slice::<Value>(&body) else {
                    let _ = write_json_response(&mut stream, 400, "Bad Request", &json!({ "ok": false, "error": "Invalid JSON body" }));
                    if !keep_alive { return; }
                    continue;
                };
                let name = req_json.get("name").and_then(|v| v.as_str()).unwrap_or("");
                let args = req_json.get("arguments").cloned().unwrap_or_else(|| json!({}));
                match call_tool(&ctx, name, &args) {
                    Ok(result) => {
                        let _ = write_json_response(&mut stream, 200, "OK", &json!({ "ok": true, "result": result }));
                    }
                    Err(err) => {
                        let status = if err.contains("Showtime Lock") { 403 } else { 400 };
                        let reason = if status == 403 { "Forbidden" } else { "Bad Request" };
                        let _ = write_json_response(&mut stream, status, reason, &json!({ "ok": false, "error": err }));
                    }
                }
            }
            ("POST", "/mcp") | ("POST", "/") => {
                let Ok(req_json) = serde_json::from_slice::<Value>(&body) else {
                    let err = jsonrpc_error(Value::Null, -32700, "Parse error: invalid JSON");
                    let _ = write_json_response(&mut stream, 400, "Bad Request", &err);
                    if !keep_alive { return; }
                    continue;
                };
                if let Some(items) = req_json.as_array() {
                    let mut responses = Vec::new();
                    for item in items {
                        if let Some(resp) = handle_mcp_jsonrpc(&ctx, item) {
                            responses.push(resp);
                        }
                    }
                    if responses.is_empty() {
                        let _ = write_http_response(&mut stream, 202, "Accepted", None);
                    } else {
                        let _ = write_json_response(&mut stream, 200, "OK", &Value::Array(responses));
                    }
                } else if let Some(resp) = handle_mcp_jsonrpc(&ctx, &req_json) {
                    let _ = write_json_response(&mut stream, 200, "OK", &resp);
                } else {
                    let _ = write_http_response(&mut stream, 202, "Accepted", None);
                }
            }
            _ => {
                let _ = write_json_response(
                    &mut stream,
                    404,
                    "Not Found",
                    &json!({ "ok": false, "error": format!("Unknown route: {method} {route}") }),
                );
            }
        }

        if !keep_alive {
            return;
        }
    }
}

fn read_chunked_body<R: BufRead>(reader: &mut R) -> std::io::Result<Vec<u8>> {
    let mut out = Vec::new();
    loop {
        let mut line = String::new();
        reader.read_line(&mut line)?;
        let size_hex = line.trim().split(';').next().unwrap_or("").trim();
        let size = usize::from_str_radix(size_hex, 16)
            .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
        if size == 0 {
            let mut trailer = String::new();
            let _ = reader.read_line(&mut trailer);
            break;
        }
        let mut chunk = vec![0u8; size];
        reader.read_exact(&mut chunk)?;
        out.extend_from_slice(&chunk);
        let mut crlf = [0u8; 2];
        reader.read_exact(&mut crlf)?;
    }
    Ok(out)
}

fn write_json_response(stream: &mut TcpStream, status: u16, reason: &str, body: &Value) -> std::io::Result<()> {
    let bytes = serde_json::to_vec(body).unwrap_or_else(|_| b"{}".to_vec());
    write_http_response(stream, status, reason, Some(&bytes))
}

fn write_http_response(stream: &mut TcpStream, status: u16, reason: &str, body: Option<&[u8]>) -> std::io::Result<()> {
    let bytes = body.unwrap_or(&[]);
    let header = format!(
        "HTTP/1.1 {status} {reason}\r\n\
         Content-Type: application/json; charset=utf-8\r\n\
         Content-Length: {}\r\n\
         Access-Control-Allow-Origin: *\r\n\
         Access-Control-Allow-Methods: GET, POST, OPTIONS\r\n\
         Access-Control-Allow-Headers: Content-Type, Accept, Mcp-Session-Id\r\n\
         Connection: keep-alive\r\n\r\n",
        bytes.len()
    );
    stream.write_all(header.as_bytes())?;
    if !bytes.is_empty() {
        stream.write_all(bytes)?;
    }
    stream.flush()
}

// ---------------------------------------------------------------------------
// MCP JSON-RPC 2.0 Dispatcher
// ---------------------------------------------------------------------------

fn jsonrpc_ok(id: Value, result: Value) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "result": result,
    })
}

fn jsonrpc_error(id: Value, code: i32, message: impl Into<String>) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "error": {
            "code": code,
            "message": message.into(),
        },
    })
}

/// Handle a single MCP JSON-RPC 2.0 request or notification.
///
/// Returns `None` for notifications (no `"id"` field).
pub fn handle_mcp_jsonrpc(ctx: &McpContext, req: &Value) -> Option<Value> {
    let method = req.get("method").and_then(|v| v.as_str()).unwrap_or("");
    let id = req.get("id").cloned();
    let params = req.get("params").cloned().unwrap_or_else(|| json!({}));

    // Notifications (no id) never return a JSON-RPC response body.
    let id = id?;

    match method {
        "initialize" => {
            let client_ver = params
                .get("protocolVersion")
                .and_then(|v| v.as_str())
                .unwrap_or("2024-11-05");
            Some(jsonrpc_ok(
                id,
                json!({
                    "protocolVersion": client_ver,
                    "capabilities": {
                        "tools": { "listChanged": true }
                    },
                    "serverInfo": {
                        "name": "inkue-mcp",
                        "version": env!("CARGO_PKG_VERSION"),
                    }
                }),
            ))
        }
        "ping" => Some(jsonrpc_ok(id, json!({}))),
        "tools/list" => Some(jsonrpc_ok(id, json!({ "tools": tool_definitions() }))),
        "tools/call" => {
            let Some(name) = params.get("name").and_then(|v| v.as_str()) else {
                return Some(jsonrpc_error(id, -32602, "Missing params.name"));
            };
            let args = params
                .get("arguments")
                .cloned()
                .unwrap_or_else(|| json!({}));
            match call_tool(ctx, name, &args) {
                Ok(val) => {
                    let text = serde_json::to_string(&val).unwrap_or_else(|_| "{}".to_string());
                    Some(jsonrpc_ok(
                        id,
                        json!({
                            "content": [{ "type": "text", "text": text }],
                            "isError": false,
                        }),
                    ))
                }
                Err(err) => Some(jsonrpc_ok(
                    id,
                    json!({
                        "content": [{ "type": "text", "text": err }],
                        "isError": true,
                    }),
                )),
            }
        }
        "resources/list" => Some(jsonrpc_ok(id, json!({ "resources": [] }))),
        "prompts/list" => Some(jsonrpc_ok(id, json!({ "prompts": [] }))),
        _ => Some(jsonrpc_error(id, -32601, format!("Method not found: {method}"))),
    }
}

/// Dispatch an MCP tool call directly.
pub fn call_tool(ctx: &McpContext, tool_name: &str, args: &Value) -> Result<Value, String> {
    if tool_name == "get_show_state" {
        return tool_get_show_state(ctx, args);
    }
    if tool_name == "ui_inspect" {
        return tool_ui_inspect(ctx, args);
    }

    if !ctx.is_enabled() {
        return Err(
            "Showtime Lock is active (AI/MCP disabled in Inkue). Toggle AI/MCP ON in Inkue to allow changes."
                .to_string(),
        );
    }

    match tool_name {
        "scan_audio_folder" => tool_scan_audio_folder(args),
        "build_stingers" => tool_build_stingers(ctx, args),
        "apply_show_plan" => tool_apply_show_plan(ctx, args),
        "batch_update_cues" => tool_batch_update_cues(ctx, args),
        "transport_control" => tool_transport_control(ctx, args),
        "manage_cue_lists" => tool_manage_cue_lists(ctx, args),
        "save_workspace" => tool_save_workspace(ctx, args),
        "open_workspace" => tool_open_workspace(ctx, args),
        "ui_action" => tool_ui_action(ctx, args),
        _ => Err(format!("Unknown tool: {tool_name}")),
    }
}

// ---------------------------------------------------------------------------
// Tool Schemas
// ---------------------------------------------------------------------------

fn tool_definitions() -> Vec<Value> {
    let cue_item_properties = json!({
        "cue_type": {
            "type": "string",
            "enum": ["audio", "group", "fade", "stop", "wait", "memo", "light", "osc", "midi", "video", "image", "text", "timecode"],
            "description": "Cue type (`cue_type` or `type`)."
        },
        "ref": { "type": "string", "description": "Symbolic reference name for target_refs on fade/stop cues (returned in ref_map). Aliases: `ref_id`, or a non-UUID `id`." },
        "name": { "type": "string" },
        "number": { "type": "string", "description": "Optional explicit cue number (e.g. '1', '1.1')." },
        "notes": { "type": "string" },
        "color": { "type": "string" },
        "is_disabled": { "type": "boolean" },
        "pre_wait_ms": { "type": "integer", "minimum": 0 },
        "post_wait_ms": { "type": "integer", "minimum": 0 },
        "continue_mode": { "type": "string", "enum": ["do_not_continue", "auto_continue", "auto_follow"] },
        "file_path": { "type": "string", "description": "Audio/Video/Image: absolute file path (decoded immediately on creation)." },
        "start_time_ms": { "type": "integer", "minimum": 0, "description": "Audio/Video clip start trim (ms)." },
        "end_time_ms": { "type": "integer", "minimum": 0, "description": "Audio/Video clip end trim (ms)." },
        "fade_in_ms": { "type": "integer", "minimum": 0 },
        "fade_out_ms": { "type": "integer", "minimum": 0 },
        "fade_curve": { "type": "string", "enum": ["linear", "s_curve", "exponential"] },
        "volume_db": { "type": "number" },
        "pan": { "type": "number", "minimum": -1.0, "maximum": 1.0 },
        "loop_count": { "type": "integer", "minimum": 0 },
        "infinite_loop": { "type": "boolean" },
        "output_patch_id": { "type": "string" },
        "output_patch_name": { "type": "string" },
        "output_device_id": { "type": "string" },
        "output_channels": { "type": "array", "items": { "type": "integer", "minimum": 0 } },
        "group_mode": { "type": "string", "enum": ["simultaneous", "sequential", "playlist", "start_random"] },
        "children": { "type": "array", "items": { "type": "object" }, "description": "Group cue child cue objects (same schema, recursively decoded and ref-mapped)." },
        "target_refs": { "type": "array", "items": { "type": "string" }, "description": "Fade/Stop cues: symbolic `ref` names, cue numbers (e.g. '1.1'), or UUIDs of target cues." },
        "target_volume_db": { "type": "number", "description": "Fade cue target audio level in dB." },
        "target_pan": { "type": "number", "minimum": -1.0, "maximum": 1.0 },
        "fade_duration_ms": { "type": "integer", "minimum": 0, "description": "Fade cue transition duration (ms)." },
        "stop_at_end": { "type": "boolean", "description": "Fade cue: stop targeted cues when the fade finishes." },
        "duration_ms": { "type": "integer", "minimum": 0, "description": "Wait/Image display duration (ms)." },
        "text": { "type": "string", "description": "Memo/Text cue content." }
    });

    vec![
        json!({
            "name": "get_show_state",
            "description": "Inspect the live Inkue workspace: cue lists, cues (numbers, states, is_loaded, durations, live playhead_time_ms/media_pos_ms/elapsed_ms/remaining_ms when running, trims, fades, volumes, routing), active_cues summary, output patches, and optional audio output devices. Defaults to compact=true (omits notes and device list unless requested).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "compact": { "type": "boolean", "description": "Default true: omit default/null/waveform/notes fields and device list to keep responses compact. Set false for full cue JSON, notes, and output_devices." },
                    "cue_list_id": { "type": "string", "description": "Optional cue list UUID or exact name to return only that cue list." },
                    "running_only": { "type": "boolean", "description": "Default false: if true, return only running or paused cues (and parent groups containing them)." },
                    "include_devices": { "type": "boolean", "description": "Override whether output_devices is included (defaults to false when compact=true, true when compact=false)." },
                    "include_notes": { "type": "boolean", "description": "Include cue notes in compact mode (defaults to false when compact=true, true when compact=false)." }
                },
                "additionalProperties": false
            }
        }),
        json!({
            "name": "scan_audio_folder",
            "description": "Scan a local folder for audio files (.mp3, .wav, .flac, .ogg, .aac, .m4a, .aiff) and probe each track's duration_ms, sample_rate, and channels.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "folder_path": { "type": "string", "description": "Absolute path to the folder to scan." },
                    "recursive": { "type": "boolean", "description": "Also scan subdirectories (default false)." }
                },
                "required": ["folder_path"]
            }
        }),
        json!({
            "name": "build_stingers",
            "description": "Batch-import audio tracks from a folder or file list and configure them with uniform stinger settings (start/stop trim or stinger_length_ms, fade-in/out, fade curve, volume, loop, continue mode, output device/channels, optional Group or Cart mode) in one undoable step. When creating a separate named cue list alongside an existing populated list, keeps active_cue_list_id unchanged unless activate_cue_list=true.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "folder_path": { "type": "string" },
                    "file_paths": { "type": "array", "items": { "type": "string" } },
                    "cue_list_name": { "type": "string" },
                    "cue_list_mode": { "type": "string", "enum": ["sequential", "cart"] },
                    "activate_cue_list": { "type": "boolean", "description": "Switch active_cue_list_id to cue_list_name when creating/targeting a secondary list (default false)." },
                    "group_name": { "type": "string" },
                    "group_mode": { "type": "string", "enum": ["simultaneous", "sequential", "playlist", "start_random"] },
                    "start_time_ms": { "type": "integer", "minimum": 0 },
                    "end_time_ms": { "type": "integer", "minimum": 0 },
                    "stinger_length_ms": { "type": "integer", "minimum": 1, "description": "Sets end_time_ms = start_time_ms + stinger_length_ms (clamped to file duration)." },
                    "fade_in_ms": { "type": "integer", "minimum": 0 },
                    "fade_out_ms": { "type": "integer", "minimum": 0 },
                    "fade_curve": { "type": "string", "enum": ["linear", "s_curve", "exponential"] },
                    "volume_db": { "type": "number" },
                    "pan": { "type": "number", "minimum": -1.0, "maximum": 1.0 },
                    "loop_count": { "type": "integer", "minimum": 0, "description": "Extra loop repetitions (0 = play once, 1 = play twice, 4294967295 = infinite loop)." },
                    "infinite_loop": { "type": "boolean" },
                    "continue_mode": { "type": "string", "enum": ["do_not_continue", "auto_continue", "auto_follow"] },
                    "output_patch_id": { "type": "string" },
                    "output_device_id": { "type": "string" },
                    "output_channels": { "type": "array", "items": { "type": "integer", "minimum": 0 }, "description": "0-based device channel indices (e.g. [0, 1] or [2, 3])." },
                    "number_prefix": { "type": "string" }
                }
            }
        }),
        json!({
            "name": "apply_show_plan",
            "description": "Build or append a full show from a structured technical timeline (output patches, cue lists, groups, audio/fade/stop/wait/memo/light/osc/midi/text/video/image cues, symbolic `ref` + `target_refs` for fade/stop cues) in one undoable step. Defaults to the active cue list (and renames an empty default list in place). When targeting another named list, leaves active_cue_list_id unchanged unless `activate_cue_list: true`. Audio cues with `file_path` are decoded immediately so they are ready for GO/preview.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "workspace_name": { "type": "string" },
                    "clear_existing_cues": { "type": "boolean" },
                    "cue_list_name": { "type": "string" },
                    "cue_list_mode": { "type": "string", "enum": ["sequential", "cart"] },
                    "activate_cue_list": { "type": "boolean", "description": "Switch active_cue_list_id to cue_list_name when creating/targeting a secondary list (default false)." },
                    "output_patches": {
                        "type": "array",
                        "items": {
                            "type": "object",
                            "properties": {
                                "name": { "type": "string" },
                                "device_id": { "type": "string" },
                                "channels": { "type": "array", "items": { "type": "integer" } },
                                "gain_db": { "type": "number" },
                                "is_default": { "type": "boolean" }
                            },
                            "required": ["name", "device_id", "channels"]
                        }
                    },
                    "cues": {
                        "type": "array",
                        "items": {
                            "type": "object",
                            "properties": cue_item_properties,
                            "additionalProperties": true
                        }
                    }
                },
                "required": ["cues"]
            }
        }),
        json!({
            "name": "batch_update_cues",
            "description": "Bulk-update properties (file_path, reset_trim, reload_audio, volume_db, pan, fade_in_ms, fade_out_ms, fade_curve, start_time_ms, end_time_ms, loop_count, infinite_loop, continue_mode, pre_wait_ms, post_wait_ms, color, notes, is_disabled, output_patch_id, output_device_id/output_channels) across matching cues in one undoable step. `cue_ids` accepts UUIDs or cue numbers (e.g. '1.1'). Relinking `file_path` preserves and clamps existing `start_time_ms`/`end_time_ms` to the new file's duration unless `reset_trim: true` or explicit trims are passed, and decodes audio immediately.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "cue_ids": { "type": "array", "items": { "type": "string" }, "description": "Cue UUIDs or cue numbers (e.g. '1.1')." },
                    "filter": {
                        "type": "object",
                        "properties": {
                            "cue_type": { "type": "string" },
                            "name_contains": { "type": "string" },
                            "group_id": { "type": "string" },
                            "number_prefix": { "type": "string" }
                        }
                    },
                    "properties": { "type": "object" }
                },
                "required": ["properties"]
            }
        }),
        json!({
            "name": "transport_control",
            "description": "Trigger/audition cues live or switch cue lists/workspaces in the running Inkue session. `cue_id` accepts either a cue UUID or a cue number (e.g. '1.1') and searches across cue lists (switching active list for `set_playhead`/`go_cue` if needed).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "action": {
                        "type": "string",
                        "enum": ["go", "go_cue", "preview_cue", "stop_preview", "stop_cue", "pause_cue", "resume_cue", "stop_all", "hard_stop_all", "set_playhead", "set_active_cue_list", "delete_cue_list", "save_workspace", "open_workspace"]
                    },
                    "cue_id": { "type": "string", "description": "Cue UUID or cue number (e.g. '1.1')." },
                    "cue_list_id": { "type": "string", "description": "Optional cue list UUID or name for set_playhead/set_active_cue_list/delete_cue_list." },
                    "cue_list_name": { "type": "string", "description": "Alias for cue_list_id." },
                    "file_path": { "type": "string", "description": "Workspace file path for save_workspace/open_workspace actions." },
                    "discard_unsaved": { "type": "boolean", "description": "For open_workspace: must be true to discard unsaved edits in the current workspace." },
                    "voice_id": { "type": "string" },
                    "start_ms": { "type": "integer", "minimum": 0 },
                    "end_ms": { "type": "integer", "minimum": 0 }
                },
                "required": ["action"]
            }
        }),
        json!({
            "name": "manage_cue_lists",
            "description": "List, create, rename, switch, delete, or change playback mode of cue lists in the workspace.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "action": {
                        "type": "string",
                        "enum": ["list", "create", "rename", "switch", "delete", "set_mode"]
                    },
                    "cue_list_id": { "type": "string", "description": "Target cue list UUID or exact name (defaults to active list for rename/set_mode)." },
                    "cue_list_name": { "type": "string", "description": "Target cue list name lookup (alias for cue_list_id) or new name for create." },
                    "name": { "type": "string", "description": "New name for create/rename." },
                    "mode": { "type": "string", "enum": ["sequential", "cart"] },
                    "activate": { "type": "boolean", "description": "For create: whether to switch active_cue_list_id to the new list (default true)." }
                },
                "required": ["action"]
            }
        }),
        json!({
            "name": "save_workspace",
            "description": "Save the open Inkue workspace to a `.inkue` file on disk (uses the workspace's current `file_path` if `file_path` is omitted).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "file_path": { "type": "string", "description": "Optional `.inkue` destination path (defaults to current workspace file_path)." }
                }
            }
        }),
        json!({
            "name": "open_workspace",
            "description": "Load a `.inkue` workspace file from disk, replace the active workspace, sync output/DMX configuration, and decode all audio cues so they are immediately ready to play. Refuses if the current workspace has unsaved changes unless `discard_unsaved: true` is passed.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "file_path": { "type": "string", "description": "Absolute path to an existing `.inkue` workspace file." },
                    "discard_unsaved": { "type": "boolean", "description": "Default false. Set true to discard unsaved modifications in the currently open workspace." }
                },
                "required": ["file_path"]
            }
        }),
        json!({
            "name": "ui_inspect",
            "description": "Inspect the live Inkue React UI via the UISDK (`window.__INKUE_UI_SDK__.getSnapshot()`): workspace state, selection, active Inspector tab, Clip fields (`clip-start-time-input`, `clip-end-time-input`, `clip-play-length`, `clip-clamp-notice`), waveform playhead readout, master fader, and visible `data-testid` controls — without taking screenshots.",
            "inputSchema": {
                "type": "object",
                "properties": {},
                "additionalProperties": false
            }
        }),
        json!({
            "name": "ui_action",
            "description": "Drive the live Inkue React UI deterministically via the UISDK (`window.__INKUE_UI_SDK__.performAction()`) and return the updated UI snapshot: select cues, open inspector tabs, edit/blur inputs (verifying validation/clamping), adjust master fader, click `data-testid` buttons, or send keyboard shortcuts.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "action": {
                        "type": "string",
                        "enum": ["select_cue", "open_inspector_tab", "set_input", "set_master_volume_db", "click", "press_key"]
                    },
                    "cue_id": { "type": "string", "description": "For select_cue: cue UUID or cue number (e.g. '1.1')." },
                    "cue_number": { "type": "string", "description": "For select_cue: alias for cue_id." },
                    "tab": { "type": "string", "description": "For open_inspector_tab: e.g. 'basics', 'time', 'levels', 'fade'." },
                    "test_id": { "type": "string", "description": "For set_input / click: element data-testid (e.g. 'clip-start-time-input', 'transport-go-btn')." },
                    "value": { "type": ["string", "number"], "description": "For set_input: value to type and commit on blur." },
                    "volume_db": { "type": "number", "description": "For set_master_volume_db: master volume in dB (-60 to 0)." },
                    "key": { "type": "string", "description": "For press_key: KeyboardEvent.key value (e.g. ' ', 'Escape')." },
                    "ctrl": { "type": "boolean" },
                    "shift": { "type": "boolean" }
                },
                "required": ["action"]
            }
        }),
    ]
}

// ---------------------------------------------------------------------------
// Tool Implementations
// ---------------------------------------------------------------------------

const COMPACT_CUE_KEYS: &[&str] = &[
    "id",
    "type",
    "cue_type",
    "number",
    "name",
    "state",
    "is_disabled",
    "is_loaded",
    "continue_mode",
    "pre_wait_ms",
    "post_wait_ms",
    "duration_ms",
    "file_duration_ms",
    "clip_duration_ms",
    "elapsed_ms",
    "action_elapsed_ms",
    "remaining_ms",
    "media_pos_ms",
    "clip_elapsed_ms",
    "pass_remaining_ms",
    "pass_duration_ms",
    "file_path",
    "start_time_ms",
    "end_time_ms",
    "playhead_time_ms",
    "volume_db",
    "pan",
    "rate",
    "loop_count",
    "fade_in_ms",
    "fade_out_ms",
    "fade_in_curve",
    "fade_out_curve",
    "fade_duration_ms",
    "fade_curve",
    "target_cue_ids",
    "target_cue_numbers",
    "target_volume_db",
    "target_pan",
    "stop_at_end",
    "crossfade_into_id",
    "crossfade_duration_ms",
    "wait_duration_ms",
    "text",
    "group_mode",
    "children",
    "output_patch_id",
    "output_id",
    "notes",
    "color",
];

fn prune_compact_cue_obj(obj: &mut serde_json::Map<String, Value>, include_notes: bool) {
    let keep_fade_in_curve = obj.get("fade_in_ms").and_then(Value::as_u64).unwrap_or(0) > 0;
    let keep_fade_out_curve = obj.get("fade_out_ms").and_then(Value::as_u64).unwrap_or(0) > 0;
    let is_active = obj
        .get("state")
        .and_then(Value::as_str)
        .is_some_and(|s| s == "running" || s == "paused");

    let keys: Vec<String> = obj.keys().cloned().collect();
    for k in keys {
        if k == "type" || (k == "notes" && !include_notes) {
            obj.remove(&k);
            continue;
        }
        if !COMPACT_CUE_KEYS.contains(&k.as_str()) {
            obj.remove(&k);
            continue;
        }
        let remove = match obj.get(&k) {
            Some(Value::Null) => true,
            Some(Value::Bool(false)) => matches!(k.as_str(), "is_disabled" | "stop_at_end"),
            Some(Value::String(s)) => s.is_empty() || (k == "color" && s == "none"),
            Some(Value::Array(arr)) => arr.is_empty() && k != "children",
            Some(Value::Number(n)) => match k.as_str() {
                "pre_wait_ms" | "post_wait_ms" | "loop_count" | "fade_in_ms" | "fade_out_ms" => {
                    n.as_u64() == Some(0)
                }
                "pan" | "volume_db" => n.as_f64().map(|v| v == 0.0 && (!is_active || k == "pan")).unwrap_or(false),
                "rate" => n.as_f64().map(|v| (v - 1.0).abs() < f64::EPSILON).unwrap_or(false),
                _ => false,
            },
            _ => false,
        };
        if remove
            || (k == "fade_in_curve" && !keep_fade_in_curve)
            || (k == "fade_out_curve" && !keep_fade_out_curve)
            || (k == "continue_mode" && obj.get(&k).and_then(Value::as_str) == Some("do_not_continue"))
        {
            obj.remove(&k);
        }
    }
}

fn serialize_cue_with_runtime(
    cue: &dyn Cue,
    audio_engine: &AudioEngine,
    compact: bool,
    running_only: bool,
    include_notes: bool,
) -> Option<Value> {
    let mut val = cue.serialize();
    let child_vals = cue.child_cues().map(|children| {
        children
            .iter()
            .filter_map(|c| {
                serialize_cue_with_runtime(c.as_ref(), audio_engine, compact, running_only, include_notes)
            })
            .collect::<Vec<Value>>()
    });

    let is_active_self = cue.is_running() || cue.is_paused();
    let has_active_children = child_vals.as_ref().map(|v| !v.is_empty()).unwrap_or(false);
    if running_only && !is_active_self && !has_active_children {
        return None;
    }

    if let Some(obj) = val.as_object_mut() {
        obj.insert("state".into(), json!(cue.state()));
        if cue.cue_type() == CueType::Audio {
            obj.insert("is_loaded".into(), json!(cue.extract_decoded_audio().is_some()));
        }
        obj.insert(
            "duration_ms".into(),
            json!(cue.duration().map(|d| d.as_millis() as u64)),
        );
        if matches!(cue.cue_type(), CueType::Audio | CueType::Video | CueType::MidiFile) {
            obj.insert(
                "file_duration_ms".into(),
                json!(cue.file_duration().map(|d| d.as_millis() as u64)),
            );
            obj.insert(
                "clip_duration_ms".into(),
                json!(cue.clip_duration().map(|d| d.as_millis() as u64)),
            );
        }

        if is_active_self {
            let elapsed_ms = cue.elapsed().as_millis() as u64;
            let action_elapsed_ms = cue.action_elapsed().as_millis() as u64;
            obj.insert("elapsed_ms".into(), json!(elapsed_ms));
            obj.insert("action_elapsed_ms".into(), json!(action_elapsed_ms));
            if let Some(vid) = cue.playing_voice_id() {
                if let Some(timing) = audio_engine.voice_timing(vid) {
                    obj.insert("media_pos_ms".into(), json!(timing.media_pos_ms));
                    obj.insert("playhead_time_ms".into(), json!(timing.media_pos_ms));
                    obj.insert("clip_elapsed_ms".into(), json!(timing.clip_elapsed_ms));
                    let rem = timing.remaining_ms.or(Some(timing.pass_remaining_ms));
                    obj.insert("remaining_ms".into(), json!(rem));
                    obj.insert("pass_remaining_ms".into(), json!(timing.pass_remaining_ms));
                    obj.insert("pass_duration_ms".into(), json!(timing.pass_duration_ms));
                }
            }
            if !obj.contains_key("playhead_time_ms") && cue.cue_type() == CueType::Audio {
                let start_base = obj.get("start_time_ms").and_then(Value::as_u64).unwrap_or(0);
                let live_pos = start_base.saturating_add(action_elapsed_ms);
                obj.insert("media_pos_ms".into(), json!(live_pos));
                obj.insert("playhead_time_ms".into(), json!(live_pos));
            }
            if !obj.contains_key("remaining_ms") || obj.get("remaining_ms") == Some(&Value::Null) {
                if let Some(dur) = cue.duration() {
                    let rem = (dur.as_millis() as u64).saturating_sub(action_elapsed_ms);
                    obj.insert("remaining_ms".into(), json!(rem));
                }
            }
        }

        if let Some(children) = child_vals {
            obj.insert("children".into(), Value::Array(children));
        }

        if compact {
            prune_compact_cue_obj(obj, include_notes);
        }
    }
    Some(val)
}

fn collect_active_cue_summaries(
    cue_list_id: Uuid,
    cues: &[Box<dyn Cue>],
    audio_engine: &AudioEngine,
    out: &mut Vec<Value>,
) {
    for cue in cues {
        if cue.is_running() || cue.is_paused() {
            let action_elapsed_ms = cue.action_elapsed().as_millis() as u64;
            let timing = cue.playing_voice_id().and_then(|vid| audio_engine.voice_timing(vid));
            let media_pos_ms = timing.as_ref().map(|t| t.media_pos_ms).or_else(|| {
                if cue.cue_type() == CueType::Audio {
                    let start = cue
                        .serialize()
                        .get("start_time_ms")
                        .and_then(Value::as_u64)
                        .unwrap_or(0);
                    Some(start.saturating_add(action_elapsed_ms))
                } else {
                    None
                }
            });
            let remaining_ms = timing
                .as_ref()
                .and_then(|t| t.remaining_ms.or(Some(t.pass_remaining_ms)))
                .or_else(|| cue.duration().map(|d| (d.as_millis() as u64).saturating_sub(action_elapsed_ms)));
            out.push(json!({
                "id": cue.id().to_string(),
                "cue_list_id": cue_list_id.to_string(),
                "number": cue.number(),
                "name": cue.name(),
                "cue_type": cue.cue_type(),
                "state": cue.state(),
                "playhead_time_ms": media_pos_ms,
                "media_pos_ms": media_pos_ms,
                "elapsed_ms": cue.elapsed().as_millis() as u64,
                "remaining_ms": remaining_ms,
            }));
        }
        if let Some(children) = cue.child_cues() {
            collect_active_cue_summaries(cue_list_id, children, audio_engine, out);
        }
    }
}

fn tool_get_show_state(ctx: &McpContext, args: &Value) -> Result<Value, String> {
    if let Some(obj) = args.as_object() {
        const ALLOWED: &[&str] = &[
            "compact",
            "cue_list_id",
            "running_only",
            "include_devices",
            "include_notes",
        ];
        let unknown: Vec<&str> = obj
            .keys()
            .map(String::as_str)
            .filter(|k| !ALLOWED.contains(k))
            .collect();
        if !unknown.is_empty() {
            return Err(format!(
                "Unknown parameter(s) for get_show_state: {}. Allowed parameters: {}",
                unknown.join(", "),
                ALLOWED.join(", ")
            ));
        }
    }

    let compact = args.get("compact").and_then(Value::as_bool).unwrap_or(true);
    let running_only = args
        .get("running_only")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let include_devices = args
        .get("include_devices")
        .and_then(Value::as_bool)
        .unwrap_or(!compact);
    let include_notes = args
        .get("include_notes")
        .and_then(Value::as_bool)
        .unwrap_or(!compact);
    let cue_list_filter = args
        .get("cue_list_id")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());

    let devices: Vec<DeviceInfo> = if include_devices {
        ctx.audio_engine
            .device_manager
            .lock()
            .map(|m| m.devices().to_vec())
            .unwrap_or_default()
    } else {
        Vec::new()
    };

    let ws = ctx.workspace.lock().map_err(|e| e.to_string())?;
    let filter_uuid = cue_list_filter.and_then(|s| s.parse::<Uuid>().ok());
    if let (Some(name), None) = (cue_list_filter, filter_uuid) {
        let matches = ws.cue_lists.iter().filter(|cl| cl.name == name).count();
        if matches > 1 {
            return Err(format!(
                "Ambiguous cue list name '{name}' matches {matches} lists — specify cue_list_id (UUID) instead"
            ));
        }
    }
    let mut active_cues = Vec::new();
    let cue_lists: Vec<Value> = ws
        .cue_lists
        .iter()
        .filter(|cl| match (cue_list_filter, filter_uuid) {
            (Some(_), Some(uid)) => cl.id == uid,
            (Some(name), None) => cl.name == name,
            (None, _) => true,
        })
        .map(|cl| {
            collect_active_cue_summaries(cl.id, &cl.cues, &ctx.audio_engine, &mut active_cues);
            let cues: Vec<Value> = cl
                .cues
                .iter()
                .filter_map(|c| {
                    serialize_cue_with_runtime(
                        c.as_ref(),
                        &ctx.audio_engine,
                        compact,
                        running_only,
                        include_notes,
                    )
                })
                .collect();
            json!({
                "id": cl.id.to_string(),
                "name": cl.name,
                "mode": cl.mode,
                "playhead_cue_id": cl.playhead_cue_id.map(|u| u.to_string()),
                "cues": cues,
            })
        })
        .collect();

    let mut out = json!({
        "mcp_enabled": ctx.is_enabled(),
        "showtime_lock": !ctx.is_enabled(),
        "compact": compact,
        "workspace_name": ws.metadata.name,
        "file_path": ws.file_path.as_ref().map(|p| p.to_string_lossy().to_string()),
        "is_modified": ws.is_modified,
        "active_cue_list_id": ws.active_cue_list_id.to_string(),
        "default_output_patch_id": ws.default_output_patch_id.map(|u| u.to_string()),
        "active_cues": active_cues,
        "output_patches": ws.output_patches,
        "cue_lists": cue_lists,
    });
    if include_devices {
        if let Some(obj) = out.as_object_mut() {
            obj.insert("output_devices".into(), json!(devices));
        }
    }
    Ok(out)
}

fn is_supported_audio_file(path: &Path) -> bool {
    path.is_file()
        && path
            .extension()
            .and_then(|e| e.to_str())
            .map(|ext| AUDIO_EXTENSIONS.iter().any(|a| a.eq_ignore_ascii_case(ext)))
            .unwrap_or(false)
}

fn collect_audio_files(dir: &Path, recursive: bool, out: &mut Vec<PathBuf>) -> Result<(), String> {
    let entries = std::fs::read_dir(dir)
        .map_err(|e| format!("Cannot read folder '{}': {e}", dir.display()))?;
    let mut subdirs = Vec::new();
    for entry in entries.flatten() {
        let p = entry.path();
        if p.is_dir() {
            if recursive {
                subdirs.push(p);
            }
        } else if is_supported_audio_file(&p) {
            out.push(p);
        }
    }
    for sub in subdirs {
        collect_audio_files(&sub, true, out)?;
    }
    Ok(())
}

fn tool_scan_audio_folder(args: &Value) -> Result<Value, String> {
    let folder = args
        .get("folder_path")
        .and_then(|v| v.as_str())
        .ok_or("Missing folder_path")?;
    let recursive = args
        .get("recursive")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);

    let dir = Path::new(folder);
    if !dir.is_dir() {
        return Err(format!("Folder does not exist: {folder}"));
    }

    let mut files = Vec::new();
    collect_audio_files(dir, recursive, &mut files)?;
    files.sort();

    let mut tracks = Vec::with_capacity(files.len());
    let mut errors = Vec::new();
    for path in files {
        let file_name = path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("")
            .to_string();
        let stem = path
            .file_stem()
            .and_then(|n| n.to_str())
            .unwrap_or("Audio Cue")
            .to_string();
        let extension = path
            .extension()
            .and_then(|n| n.to_str())
            .unwrap_or("")
            .to_ascii_lowercase();
        match probe_audio_metadata(&path) {
            Ok((duration_ms, sample_rate, channels)) => {
                tracks.push(json!({
                    "file_path": path.to_string_lossy().to_string(),
                    "file_name": file_name,
                    "stem": stem,
                    "extension": extension,
                    "duration_ms": duration_ms,
                    "sample_rate": sample_rate,
                    "channels": channels,
                }));
            }
            Err(e) => {
                errors.push(json!({
                    "file_path": path.to_string_lossy().to_string(),
                    "error": e.to_string(),
                }));
            }
        }
    }

    Ok(json!({
        "folder_path": folder,
        "count": tracks.len(),
        "tracks": tracks,
        "errors": errors,
    }))
}

fn resolve_cue_audio_path(raw: &Path, ws_dir: Option<&Path>) -> PathBuf {
    if raw.is_relative() {
        if let Some(dir) = ws_dir {
            return dir.join(raw);
        }
    }
    raw.to_path_buf()
}

fn decode_single_audio(path: &Path) -> Result<DecodedAudio, String> {
    let Some((samples, channels, sample_rate)) =
        decode_audio_track(path).map_err(|e| format!("Failed to decode '{}': {e}", path.display()))?
    else {
        return Err(format!("File has no audio track: '{}'", path.display()));
    };
    if channels == 0 || sample_rate == 0 {
        return Err(format!("Invalid audio format in '{}'", path.display()));
    }
    let frames = samples.len() / channels as usize;
    let dur = Duration::from_secs_f64(frames as f64 / sample_rate as f64);
    Ok((Arc::new(samples), channels, sample_rate, dur))
}

fn decode_paths_map(paths: &[PathBuf]) -> Result<HashMap<PathBuf, DecodedAudio>, String> {
    let mut unique: HashSet<PathBuf> = HashSet::new();
    let mut decoded = HashMap::new();
    for p in paths {
        if p.as_os_str().is_empty() || !unique.insert(p.clone()) {
            continue;
        }
        decoded.insert(p.clone(), decode_single_audio(p)?);
    }
    Ok(decoded)
}

fn ensure_cues_audio_loaded(
    cues: &mut [Box<dyn Cue>],
    ws_dir: Option<&Path>,
    cache: &mut HashMap<PathBuf, DecodedAudio>,
    force_reload: bool,
    strict: bool,
    errors: &mut Vec<String>,
) -> Result<usize, String> {
    let mut loaded = 0;
    for cue in cues {
        if cue.cue_type() == CueType::Audio && (force_reload || cue.extract_decoded_audio().is_none()) {
            if let Some(raw_path) = cue.media_file_path().filter(|p| !p.as_os_str().is_empty()) {
                let resolved = resolve_cue_audio_path(raw_path, ws_dir);
                if !cache.contains_key(&resolved) {
                    match decode_single_audio(&resolved) {
                        Ok(dec) => {
                            cache.insert(resolved.clone(), dec);
                        }
                        Err(err) => {
                            if strict {
                                return Err(err);
                            }
                            errors.push(err);
                            continue;
                        }
                    }
                }
                if let Some((samples, ch, sr, dur)) = cache.get(&resolved) {
                    cue.accept_preloaded_audio(Arc::clone(samples), *ch, *sr, *dur);
                    loaded += 1;
                }
            }
        }
        if let Some(children) = cue.child_cues_mut() {
            loaded += ensure_cues_audio_loaded(children, ws_dir, cache, force_reload, strict, errors)?;
        }
    }
    Ok(loaded)
}

fn find_cue_id_by_number(cues: &[Box<dyn Cue>], num: &str) -> Option<Uuid> {
    for cue in cues {
        if cue.number() == Some(num) {
            return Some(cue.id());
        }
        if let Some(children) = cue.child_cues() {
            if let Some(found) = find_cue_id_by_number(children, num) {
                return Some(found);
            }
        }
    }
    None
}

fn resolve_cue_id(cl: &CueList, token: &str) -> Result<Uuid, String> {
    if let Ok(uuid) = token.parse::<Uuid>() {
        return Ok(uuid);
    }
    find_cue_id_by_number(&cl.cues, token)
        .ok_or_else(|| format!("Cue '{token}' not found (expected UUID or exact cue number)"))
}

fn collect_cue_id_numbers(cues: &[Box<dyn Cue>], out: &mut HashMap<Uuid, String>) {
    for c in cues {
        if let Some(num) = c.number() {
            out.insert(c.id(), num.to_string());
        }
        if let Some(ch) = c.child_cues() {
            collect_cue_id_numbers(ch, out);
        }
    }
}

fn parse_fade_curve_str(s: &str) -> FadeCurve {
    match s {
        "linear" => FadeCurve::Linear,
        "exponential" => FadeCurve::Exponential,
        _ => FadeCurve::SCurve,
    }
}

fn parse_cue_list_mode(s: &str) -> Result<CueListMode, String> {
    match s {
        "sequential" => Ok(CueListMode::Sequential),
        "cart" => Ok(CueListMode::Cart),
        other => Err(format!("Invalid cue_list_mode '{other}' (expected 'sequential' or 'cart')")),
    }
}

fn select_or_create_cue_list(
    ws: &mut Workspace,
    name: Option<&str>,
    mode: Option<CueListMode>,
    reuse_empty_active: bool,
    activate_cue_list: bool,
) -> (Uuid, bool, bool) {
    let mut lists_changed = false;
    let mut active_changed = false;
    if let Some(target_name) = name.map(str::trim).filter(|s| !s.is_empty()) {
        if let Some(existing) = ws.cue_lists.iter_mut().find(|cl| cl.name == target_name) {
            let id = existing.id;
            if let Some(m) = mode {
                if existing.mode != m {
                    existing.mode = m;
                    lists_changed = true;
                }
            }
            if activate_cue_list && ws.active_cue_list_id != id {
                ws.active_cue_list_id = id;
                lists_changed = true;
                active_changed = true;
            }
            return (id, lists_changed, active_changed);
        }

        // If the workspace only has an empty default list (or caller asked to reuse
        // a clearing sole active list), rename and reuse it instead of leaving
        // a stray empty "Cue List 1" alongside the named list.
        let can_rename_active = ws
            .active_cue_list()
            .map(|cl| (reuse_empty_active && ws.cue_lists.len() == 1) || (cl.cues.is_empty() && cl.name == "Cue List 1"))
            .unwrap_or(false);
        if can_rename_active {
            if let Some(cl) = ws.active_cue_list_mut() {
                let id = cl.id;
                cl.name = target_name.to_string();
                if let Some(m) = mode {
                    cl.mode = m;
                }
                return (id, true, false);
            }
        }

        let mut new_list = CueList::new(target_name);
        new_list.auto_renumber = ws.preferences.general.auto_renumber_on_reorder;
        if let Some(m) = mode {
            new_list.mode = m;
        }
        let id = new_list.id;
        ws.cue_lists.push(new_list);
        if activate_cue_list {
            ws.active_cue_list_id = id;
            active_changed = true;
        }
        return (id, true, active_changed);
    }

    if let Some(m) = mode {
        if let Some(cl) = ws.active_cue_list_mut() {
            if cl.mode != m {
                cl.mode = m;
                lists_changed = true;
            }
        }
    }
    (ws.active_cue_list_id, lists_changed, active_changed)
}

fn resolve_patch_from_args(
    ws: &mut Workspace,
    audio_engine: &AudioEngine,
    obj: &serde_json::Map<String, Value>,
) -> Result<Option<Uuid>, String> {
    if let Some(pid) = obj.get("output_patch_id").and_then(|v| v.as_str()).filter(|s| !s.is_empty()) {
        let uuid: Uuid = pid.parse().map_err(|e: uuid::Error| e.to_string())?;
        if !ws.output_patches.iter().any(|p| p.id == uuid) {
            return Err(format!("Output patch {uuid} not found"));
        }
        return Ok(Some(uuid));
    }
    if let Some(pname) = obj.get("output_patch_name").and_then(|v| v.as_str()).filter(|s| !s.is_empty()) {
        let patch = ws
            .output_patches
            .iter()
            .find(|p| p.name.eq_ignore_ascii_case(pname))
            .ok_or_else(|| format!("Output patch '{pname}' not found"))?;
        return Ok(Some(patch.id));
    }
    if let Some(dev_id) = obj.get("output_device_id").and_then(|v| v.as_str()) {
        let channels: Vec<u16> = obj
            .get("output_channels")
            .and_then(|v| v.as_array())
            .map(|arr| {
                arr.iter()
                    .filter_map(|x| x.as_u64().map(|n| n as u16))
                    .collect()
            })
            .unwrap_or_else(|| vec![0, 1]);
        let label = obj
            .get("output_device_label")
            .and_then(|v| v.as_str())
            .map(str::to_string);
        let id = resolve_or_create_output_patch(ws, audio_engine, dev_id.to_string(), label, channels);
        return Ok(Some(id));
    }
    Ok(None)
}

fn tool_build_stingers(ctx: &McpContext, args: &Value) -> Result<Value, String> {
    let obj = args.as_object().ok_or("Expected object arguments")?;

    let mut paths: Vec<PathBuf> = Vec::new();
    if let Some(folder) = obj.get("folder_path").and_then(|v| v.as_str()).filter(|s| !s.is_empty()) {
        let dir = Path::new(folder);
        if !dir.is_dir() {
            return Err(format!("Folder does not exist: {folder}"));
        }
        collect_audio_files(dir, false, &mut paths)?;
        paths.sort();
    }
    if let Some(arr) = obj.get("file_paths").and_then(|v| v.as_array()) {
        for item in arr {
            if let Some(p) = item.as_str().filter(|s| !s.is_empty()) {
                paths.push(PathBuf::from(p));
            }
        }
    }
    if paths.is_empty() {
        return Err("No audio files found from folder_path or file_paths".to_string());
    }

    let cue_list_name = obj.get("cue_list_name").and_then(|v| v.as_str());
    let cue_list_mode = obj
        .get("cue_list_mode")
        .and_then(|v| v.as_str())
        .map(parse_cue_list_mode)
        .transpose()?;
    let activate_cue_list = obj
        .get("activate_cue_list")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    let group_name = obj.get("group_name").and_then(|v| v.as_str()).filter(|s| !s.is_empty());
    let group_mode = obj.get("group_mode").and_then(|v| v.as_str()).unwrap_or("sequential");

    let start_ms = obj.get("start_time_ms").and_then(|v| v.as_u64());
    let stinger_len_ms = obj.get("stinger_length_ms").and_then(|v| v.as_u64());
    let explicit_end_ms = obj.get("end_time_ms").and_then(|v| v.as_u64());

    let fade_in_ms = obj.get("fade_in_ms").and_then(|v| v.as_u64()).unwrap_or(0);
    let fade_out_ms = obj.get("fade_out_ms").and_then(|v| v.as_u64()).unwrap_or(0);
    let fade_curve = parse_fade_curve_str(
        obj.get("fade_curve").and_then(|v| v.as_str()).unwrap_or("s_curve"),
    );
    let volume_db = obj.get("volume_db").and_then(|v| v.as_f64()).unwrap_or(0.0);
    let pan = obj.get("pan").and_then(|v| v.as_f64()).unwrap_or(0.0);
    let loop_count = if obj.get("infinite_loop").and_then(|v| v.as_bool()).unwrap_or(false) {
        u32::MAX
    } else {
        obj.get("loop_count").and_then(|v| v.as_u64()).unwrap_or(0) as u32
    };
    let continue_mode = obj
        .get("continue_mode")
        .and_then(|v| v.as_str())
        .unwrap_or("do_not_continue");
    let number_prefix = obj.get("number_prefix").and_then(|v| v.as_str());

    // Decode audio files BEFORE acquiring workspace/registry locks.
    let decoded_map = decode_paths_map(&paths)?;

    let registry = ctx.registry.lock().map_err(|e| e.to_string())?;
    let mut ws = ctx.workspace.lock().map_err(|e| e.to_string())?;

    let (cue_list_id, lists_changed, active_changed) =
        select_or_create_cue_list(&mut ws, cue_list_name, cue_list_mode, false, activate_cue_list);
    push_snapshot_for_workspace(&ws, &ctx.undo_stack)?;

    let patch_id = resolve_patch_from_args(&mut ws, &ctx.audio_engine, obj)?;

    let cue_list = ws
        .cue_list_by_id_mut(cue_list_id)
        .ok_or("Target cue list not found")?;
    let mut created_cues: Vec<Box<dyn Cue>> = Vec::with_capacity(paths.len());
    let mut created_ids: Vec<String> = Vec::with_capacity(paths.len());

    for (idx, path) in paths.iter().enumerate() {
        let Some((samples, ch, sr, dur)) = decoded_map.get(path) else {
            continue;
        };
        let file_ms = dur.as_millis() as u64;
        let clamped_start = start_ms.map(|s| s.min(file_ms));
        let raw_end = explicit_end_ms.or_else(|| stinger_len_ms.map(|len| clamped_start.unwrap_or(0).saturating_add(len)));
        let clamped_end = raw_end.map(|e| e.min(file_ms));

        let name = path
            .file_stem()
            .and_then(|n| n.to_str())
            .unwrap_or("Stinger")
            .to_string();

        let id = Uuid::new_v4();
        let mut cue_json = json!({
            "type": "audio",
            "cue_type": "audio",
            "id": id.to_string(),
            "name": name,
            "file_path": path.to_string_lossy().to_string(),
            "volume_db": volume_db,
            "pan": pan,
            "loop_count": loop_count,
            "continue_mode": continue_mode,
            "start_time_ms": clamped_start,
            "end_time_ms": clamped_end,
            "output_patch_id": patch_id.map(|u| u.to_string()),
        });
        if fade_in_ms > 0 {
            cue_json["fade_in_ms"] = json!(fade_in_ms);
            cue_json["fade_in_curve"] = json!(fade_curve);
        }
        if fade_out_ms > 0 {
            cue_json["fade_out_ms"] = json!(fade_out_ms);
            cue_json["fade_out_curve"] = json!(fade_curve);
        }

        let mut cue = registry.from_json(cue_json).map_err(|e| e.to_string())?;
        cue.accept_preloaded_audio(Arc::clone(samples), *ch, *sr, *dur);
        if let Some(prefix) = number_prefix {
            cue.set_number(Some(format!("{prefix}{}", idx + 1)));
        } else if !cue_list.auto_renumber && group_name.is_none() {
            // Assign sequential cue numbers cleanly later after push if needed.
        }
        created_ids.push(id.to_string());
        created_cues.push(cue);
    }

    let mut group_id_out: Option<String> = None;
    if let Some(g_name) = group_name {
        let g_id = Uuid::new_v4();
        let group_json = json!({
            "type": "group",
            "cue_type": "group",
            "id": g_id.to_string(),
            "name": g_name,
            "group_mode": group_mode,
            "children": [],
        });
        let mut group_cue = registry.from_json(group_json).map_err(|e| e.to_string())?;
        if number_prefix.is_none() && !cue_list.auto_renumber {
            group_cue.set_number(Some(cue_list.next_available_number()));
        }
        let g_num = group_cue.number().map(str::to_string);
        for (idx, mut child) in created_cues.into_iter().enumerate() {
            if number_prefix.is_none() && !cue_list.auto_renumber {
                if let Some(ref gn) = g_num {
                    child.set_number(Some(format!("{gn}.{}", idx + 1)));
                }
            }
            group_cue.add_child(child, -1).map_err(|e| e.to_string())?;
        }
        cue_list.push(group_cue);
        group_id_out = Some(g_id.to_string());
        if cue_list.playhead_cue_id.is_none() {
            cue_list.playhead_cue_id = Some(g_id);
        }
    } else {
        for mut cue in created_cues {
            if number_prefix.is_none() && !cue_list.auto_renumber {
                cue.set_number(Some(cue_list.next_available_number()));
            }
            let cid = cue.id();
            cue_list.push(cue);
            if cue_list.playhead_cue_id.is_none() {
                cue_list.playhead_cue_id = Some(cid);
            }
        }
    }

    if cue_list.auto_renumber {
        cue_list.renumber_all();
    }

    ws.mark_modified();
    ctx.emit_workspace_refresh(&ws, lists_changed);

    Ok(json!({
        "created_count": created_ids.len(),
        "cue_list_id": cue_list_id.to_string(),
        "active_cue_list_id": ws.active_cue_list_id.to_string(),
        "active_cue_list_changed": active_changed,
        "group_id": group_id_out,
        "cue_ids": created_ids,
        "output_patch_id": patch_id.map(|u| u.to_string()),
    }))
}

fn describe_plan_cue(c: &Value) -> String {
    let num = c.get("number").and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty());
    let sym = c
        .get("ref")
        .or_else(|| c.get("ref_id"))
        .or_else(|| c.get("id"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let name = c.get("name").and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty());

    let mut parts = Vec::new();
    if let Some(n) = num {
        parts.push(format!("Cue {n}"));
    } else {
        parts.push("Cue".to_string());
    }
    if let Some(r) = sym {
        parts.push(format!("ref '{r}'"));
    }
    if let Some(nm) = name {
        parts.push(format!("'{nm}'"));
    }
    parts.join(" ")
}

fn collect_plan_audio_paths(cues: &[Value], ws_dir: Option<&Path>, out: &mut Vec<(PathBuf, String)>) {
    for c in cues {
        let cue_type = c
            .get("cue_type")
            .or_else(|| c.get("type"))
            .and_then(|v| v.as_str())
            .unwrap_or("");
        if cue_type.eq_ignore_ascii_case("audio") {
            if let Some(fp) = c.get("file_path").and_then(|v| v.as_str()).filter(|s| !s.is_empty()) {
                out.push((resolve_cue_audio_path(Path::new(fp), ws_dir), describe_plan_cue(c)));
            }
        }
        if let Some(children) = c.get("children").and_then(|v| v.as_array()) {
            collect_plan_audio_paths(children, ws_dir, out);
        }
    }
}

fn decode_plan_audio_map(entries: &[(PathBuf, String)]) -> Result<HashMap<PathBuf, DecodedAudio>, String> {
    let mut unique: HashSet<PathBuf> = HashSet::new();
    let mut decoded = HashMap::new();
    for (p, label) in entries {
        if p.as_os_str().is_empty() || !unique.insert(p.clone()) {
            continue;
        }
        let data = decode_single_audio(p).map_err(|e| format!("{label}: {e}"))?;
        decoded.insert(p.clone(), data);
    }
    Ok(decoded)
}

struct PlanBuildState<'a> {
    registry: &'a CueRegistry,
    ws: &'a mut Workspace,
    audio_engine: &'a AudioEngine,
    decoded_map: &'a HashMap<PathBuf, DecodedAudio>,
    ws_dir: Option<PathBuf>,
    ref_map: HashMap<String, Uuid>,
    number_map: HashMap<String, Uuid>,
    id_to_number: HashMap<Uuid, String>,
    created_ids: Vec<String>,
}

fn build_plan_cue(spec: &Value, state: &mut PlanBuildState<'_>) -> Result<Box<dyn Cue>, String> {
    let obj = spec.as_object().ok_or("Each cue entry must be an object")?;
    let cue_type_str = obj
        .get("cue_type")
        .or_else(|| obj.get("type"))
        .and_then(|v| v.as_str())
        .ok_or("Cue entry missing cue_type")?;
    let cue_type: CueType =
        serde_json::from_value(Value::String(cue_type_str.trim().to_ascii_lowercase()))
            .map_err(|_| format!("Unknown cue_type: '{cue_type_str}'"))?;

    let mut cue_json = state
        .registry
        .create(&cue_type)
        .map_err(|e| e.to_string())?
        .serialize();

    // Ensure id is set cleanly; treat non-UUID `id` strings as symbolic refs as well.
    let raw_id = obj
        .get("id")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let id = raw_id
        .and_then(|s| s.parse::<Uuid>().ok())
        .unwrap_or_else(Uuid::new_v4);
    cue_json["id"] = json!(id.to_string());

    if let Some(sym) = raw_id.filter(|s| s.parse::<Uuid>().is_err()) {
        state.ref_map.insert(sym.to_string(), id);
    }
    for key in ["ref", "ref_id"] {
        if let Some(sym) = obj
            .get(key)
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            state.ref_map.insert(sym.to_string(), id);
        }
    }
    if let Some(num) = obj
        .get("number")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        state.number_map.insert(num.to_string(), id);
        state.id_to_number.insert(id, num.to_string());
    }

    // Resolve output patch if specified via name or device+channels.
    if let Some(patch_id) = resolve_patch_from_args(state.ws, state.audio_engine, obj)? {
        cue_json["output_patch_id"] = json!(patch_id.to_string());
    }

    // Handle wait duration alias `duration_ms` for Wait / Image / Text cues.
    if cue_type == CueType::Wait {
        if let Some(d) = obj.get("duration_ms").and_then(|v| v.as_u64()) {
            cue_json["wait_duration_ms"] = json!(d);
        }
    } else if cue_type == CueType::Image {
        if let Some(d) = obj.get("duration_ms").and_then(|v| v.as_u64()) {
            cue_json["display_duration_ms"] = json!(d);
        }
    }

    // Map convenient fade_curve string on Audio/Fade cues.
    if let Some(curve_str) = obj.get("fade_curve").and_then(|v| v.as_str()) {
        let curve = parse_fade_curve_str(curve_str);
        if obj.get("fade_in_ms").is_some() && obj.get("fade_in_curve").is_none() {
            cue_json["fade_in_curve"] = json!(curve);
        }
        if obj.get("fade_out_ms").is_some() && obj.get("fade_out_curve").is_none() {
            cue_json["fade_out_curve"] = json!(curve);
        }
        if cue_type == CueType::Fade && obj.get("fade_shapes").is_none() {
            if let Some(target_obj) = cue_json.as_object_mut() {
                target_obj.remove("fade_shapes");
            }
        }
    }
    if obj.get("infinite_loop").and_then(|v| v.as_bool()).unwrap_or(false) {
        cue_json["loop_count"] = json!(u32::MAX);
    }

    // Copy any directly matching cue fields (name, number, notes, color, pre_wait_ms, etc.).
    if let Some(target_obj) = cue_json.as_object_mut() {
        for (k, v) in obj {
            if matches!(
                k.as_str(),
                "id" | "cue_type"
                    | "type"
                    | "children"
                    | "ref"
                    | "ref_id"
                    | "target_ref"
                    | "target_refs"
                    | "crossfade_into_ref"
                    | "output_device_id"
                    | "output_channels"
                    | "output_device_label"
                    | "output_patch_name"
                    | "infinite_loop"
            ) {
                continue;
            }
            if target_obj.contains_key(k)
                || matches!(
                    k.as_str(),
                    "fade_in_ms"
                        | "fade_out_ms"
                        | "fade_in_curve"
                        | "fade_out_curve"
                        | "start_time_ms"
                        | "end_time_ms"
                )
            {
                target_obj.insert(k.clone(), v.clone());
            }
        }
    }

    let mut cue = state.registry.from_json(cue_json).map_err(|e| e.to_string())?;
    if cue_type == CueType::Audio {
        if let Some(fp) = obj.get("file_path").and_then(|v| v.as_str()).filter(|s| !s.is_empty()) {
            let resolved = resolve_cue_audio_path(Path::new(fp), state.ws_dir.as_deref());
            if let Some((samples, ch, sr, dur)) = state.decoded_map.get(&resolved) {
                cue.accept_preloaded_audio(Arc::clone(samples), *ch, *sr, *dur);
            }
        }
    }

    state.created_ids.push(id.to_string());

    if cue_type == CueType::Group {
        if let Some(children) = obj.get("children").and_then(|v| v.as_array()) {
            for child_spec in children {
                let child_cue = build_plan_cue(child_spec, state)?;
                cue.add_child(child_cue, -1).map_err(|e| e.to_string())?;
            }
        }
    }

    Ok(cue)
}

struct TargetRefLookup<'a> {
    ref_map: &'a HashMap<String, Uuid>,
    number_map: &'a HashMap<String, Uuid>,
    existing_numbers: &'a HashMap<String, Uuid>,
    id_to_number: &'a HashMap<Uuid, String>,
}

fn resolve_ref_token(token: &str, lookup: &TargetRefLookup<'_>) -> Result<Uuid, String> {
    lookup
        .ref_map
        .get(token)
        .copied()
        .or_else(|| lookup.number_map.get(token).copied())
        .or_else(|| lookup.existing_numbers.get(token).copied())
        .or_else(|| token.parse::<Uuid>().ok())
        .ok_or_else(|| format!("Unresolved target_ref: '{token}'"))
}

fn resolve_target_refs_recursive(
    cue: &mut Box<dyn Cue>,
    spec: &Value,
    registry: &CueRegistry,
    lookup: &TargetRefLookup<'_>,
) -> Result<(), String> {
    let Some(obj) = spec.as_object() else {
        return Ok(());
    };

    let mut raw_targets: Option<Vec<String>> = None;
    if let Some(arr) = obj.get("target_refs").and_then(|v| v.as_array()) {
        raw_targets = Some(
            arr.iter()
                .filter_map(|v| v.as_str().map(str::trim).filter(|s| !s.is_empty()).map(str::to_string))
                .collect(),
        );
    } else if let Some(single) = obj.get("target_ref").and_then(|v| v.as_str()).map(str::trim).filter(|s| !s.is_empty()) {
        raw_targets = Some(vec![single.to_string()]);
    } else if let Some(arr) = obj.get("target_cue_ids").and_then(|v| v.as_array()) {
        let tokens: Vec<String> = arr
            .iter()
            .filter_map(|v| v.as_str().map(str::trim).filter(|s| !s.is_empty()).map(str::to_string))
            .collect();
        if !tokens.is_empty() {
            raw_targets = Some(tokens);
        }
    }

    let xf_ref = obj
        .get("crossfade_into_ref")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty());

    if raw_targets.is_some() || xf_ref.is_some() {
        let audio = collect_decoded_audio(cue.as_ref());
        let mut json = cue.serialize();
        if let Some(tokens) = raw_targets {
            let mut ids = Vec::with_capacity(tokens.len());
            let mut numbers = Vec::new();
            for token in &tokens {
                let resolved = resolve_ref_token(token, lookup)?;
                ids.push(resolved.to_string());
                if let Some(num) = lookup.id_to_number.get(&resolved) {
                    numbers.push(num.clone());
                }
            }
            if let Some(jobj) = json.as_object_mut() {
                jobj.insert("target_cue_ids".into(), json!(ids));
                if !numbers.is_empty() {
                    jobj.insert("target_cue_numbers".into(), json!(numbers));
                }
            }
        }
        if let Some(xf) = xf_ref {
            let resolved = resolve_ref_token(xf, lookup)
                .map_err(|_| format!("Unresolved crossfade_into_ref: '{xf}'"))?;
            if let Some(jobj) = json.as_object_mut() {
                jobj.insert("crossfade_into_id".into(), json!(resolved.to_string()));
            }
        }
        let mut rebuilt = registry.from_json(json).map_err(|e| e.to_string())?;
        apply_decoded_audio(rebuilt.as_mut(), &audio);
        *cue = rebuilt;
    }

    if let (Some(children), Some(child_specs)) = (
        cue.child_cues_mut(),
        obj.get("children").and_then(|v| v.as_array()),
    ) {
        for (child, child_spec) in children.iter_mut().zip(child_specs.iter()) {
            resolve_target_refs_recursive(child, child_spec, registry, lookup)?;
        }
    }
    Ok(())
}

fn collect_existing_numbers(cues: &[Box<dyn Cue>], out: &mut HashMap<String, Uuid>) {
    for c in cues {
        if let Some(num) = c.number() {
            out.insert(num.to_string(), c.id());
        }
        if let Some(ch) = c.child_cues() {
            collect_existing_numbers(ch, out);
        }
    }
}

fn tool_apply_show_plan(ctx: &McpContext, args: &Value) -> Result<Value, String> {
    let obj = args.as_object().ok_or("Expected object arguments")?;
    let cue_specs = obj
        .get("cues")
        .and_then(|v| v.as_array())
        .ok_or("Missing cues array")?;

    let ws_dir = {
        let ws = ctx.workspace.lock().map_err(|e| e.to_string())?;
        ws.file_path.as_ref().and_then(|p| p.parent().map(Path::to_path_buf))
    };

    let mut audio_paths = Vec::new();
    collect_plan_audio_paths(cue_specs, ws_dir.as_deref(), &mut audio_paths);
    let mut decoded_map = decode_plan_audio_map(&audio_paths)?;

    let cue_list_name = obj.get("cue_list_name").and_then(|v| v.as_str());
    let cue_list_mode = obj
        .get("cue_list_mode")
        .and_then(|v| v.as_str())
        .map(parse_cue_list_mode)
        .transpose()?;
    let clear_existing = obj
        .get("clear_existing_cues")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    let activate_cue_list = obj
        .get("activate_cue_list")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);

    let registry = ctx.registry.lock().map_err(|e| e.to_string())?;
    let mut ws = ctx.workspace.lock().map_err(|e| e.to_string())?;

    let (cue_list_id, lists_changed, active_changed) = select_or_create_cue_list(
        &mut ws,
        cue_list_name,
        cue_list_mode,
        clear_existing,
        activate_cue_list,
    );
    push_snapshot_for_workspace(&ws, &ctx.undo_stack)?;

    if let Some(ws_name) = obj.get("workspace_name").and_then(|v| v.as_str()).filter(|s| !s.is_empty()) {
        ws.metadata.name = ws_name.to_string();
    }

    // Create/update requested output patches first so cue specs can reference them by name.
    if let Some(patches) = obj.get("output_patches").and_then(|v| v.as_array()) {
        for p in patches {
            let Some(pobj) = p.as_object() else { continue };
            let name = pobj
                .get("name")
                .and_then(|v| v.as_str())
                .ok_or("Output patch missing name")?
                .to_string();
            let device_id = pobj
                .get("device_id")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            let channels: Vec<u16> = pobj
                .get("channels")
                .and_then(|v| v.as_array())
                .map(|arr| arr.iter().filter_map(|x| x.as_u64().map(|n| n as u16)).collect())
                .unwrap_or_else(|| vec![0, 1]);
            let existing_id = ws
                .output_patches
                .iter()
                .find(|ep| ep.name.eq_ignore_ascii_case(&name))
                .map(|ep| ep.id.to_string());
            let pid = apply_set_output_patch(
                &mut ws,
                &ctx.audio_engine,
                existing_id.as_deref(),
                name,
                device_id,
                channels,
            );
            if let Some(gain_db) = pobj.get("gain_db").and_then(|v| v.as_f64()) {
                if let Some(patch) = ws.output_patches.iter_mut().find(|ep| ep.id == pid) {
                    patch.gain_db = gain_db as f32;
                }
            }
            if pobj.get("is_default").and_then(|v| v.as_bool()).unwrap_or(false) {
                ws.default_output_patch_id = Some(pid);
            }
        }
    }

    if clear_existing {
        let cue_ctx = ctx.make_cue_context(&ws);
        if let Some(cl) = ws.cue_list_by_id_mut(cue_list_id) {
            for cue in cl.cues.iter_mut() {
                if cue.is_running() || cue.is_paused() {
                    let _ = cue.hard_stop(&cue_ctx);
                }
            }
            cl.cues.clear();
            cl.playhead_cue_id = None;
        }
    }

    let mut plan_state = PlanBuildState {
        registry: &registry,
        ws: &mut ws,
        audio_engine: &ctx.audio_engine,
        decoded_map: &decoded_map,
        ws_dir: ws_dir.clone(),
        ref_map: HashMap::new(),
        number_map: HashMap::new(),
        id_to_number: HashMap::new(),
        created_ids: Vec::new(),
    };
    let mut built_cues: Vec<Box<dyn Cue>> = Vec::with_capacity(cue_specs.len());

    for spec in cue_specs {
        built_cues.push(build_plan_cue(spec, &mut plan_state)?);
    }

    let PlanBuildState {
        ref_map,
        number_map,
        mut id_to_number,
        created_ids,
        ..
    } = plan_state;

    let mut existing_numbers = HashMap::new();
    if let Some(cl) = ws.cue_lists.iter().find(|cl| cl.id == cue_list_id) {
        collect_existing_numbers(&cl.cues, &mut existing_numbers);
        collect_cue_id_numbers(&cl.cues, &mut id_to_number);
    }

    let lookup = TargetRefLookup {
        ref_map: &ref_map,
        number_map: &number_map,
        existing_numbers: &existing_numbers,
        id_to_number: &id_to_number,
    };

    for (cue, spec) in built_cues.iter_mut().zip(cue_specs.iter()) {
        resolve_target_refs_recursive(cue, spec, &registry, &lookup)?;
    }

    // Guarantee every audio cue created in the plan is decoded and ready to play.
    let mut load_errors = Vec::new();
    ensure_cues_audio_loaded(
        &mut built_cues,
        ws_dir.as_deref(),
        &mut decoded_map,
        false,
        true,
        &mut load_errors,
    )?;

    let cue_list = ws
        .cue_list_by_id_mut(cue_list_id)
        .ok_or("Target cue list not found")?;
    for mut cue in built_cues {
        if cue.number().is_none() && !cue_list.auto_renumber {
            cue.set_number(Some(cue_list.next_available_number()));
        }
        let cid = cue.id();
        cue_list.push(cue);
        if cue_list.playhead_cue_id.is_none() {
            cue_list.playhead_cue_id = Some(cid);
        }
    }
    if cue_list.auto_renumber {
        cue_list.renumber_all();
    }

    ws.mark_modified();
    ctx.emit_workspace_refresh(&ws, lists_changed);

    let ref_map_str: HashMap<String, String> =
        ref_map.into_iter().map(|(k, v)| (k, v.to_string())).collect();

    Ok(json!({
        "cue_list_id": cue_list_id.to_string(),
        "active_cue_list_id": ws.active_cue_list_id.to_string(),
        "active_cue_list_changed": active_changed,
        "created_count": created_ids.len(),
        "created_cue_ids": created_ids,
        "ref_map": ref_map_str,
    }))
}

fn collect_filtered_cue_ids(
    cues: &[Box<dyn Cue>],
    cue_type_filter: Option<&str>,
    name_contains: Option<&str>,
    number_prefix: Option<&str>,
    group_id_filter: Option<Uuid>,
    inside_matching_group: bool,
    out: &mut Vec<Uuid>,
) {
    for cue in cues {
        let is_target_group = group_id_filter.map(|gid| cue.id() == gid).unwrap_or(false);
        let in_group_scope = group_id_filter.is_none() || inside_matching_group;

        if in_group_scope {
            let type_ok = cue_type_filter
                .map(|t| cue.cue_type().to_string().eq_ignore_ascii_case(t))
                .unwrap_or(true);
            let name_ok = name_contains
                .map(|needle| cue.name().to_ascii_lowercase().contains(&needle.to_ascii_lowercase()))
                .unwrap_or(true);
            let num_ok = number_prefix
                .map(|pfx| cue.number().map(|n| n.starts_with(pfx)).unwrap_or(false))
                .unwrap_or(true);
            if type_ok && name_ok && num_ok {
                out.push(cue.id());
            }
        }

        if let Some(children) = cue.child_cues() {
            collect_filtered_cue_ids(
                children,
                cue_type_filter,
                name_contains,
                number_prefix,
                group_id_filter,
                inside_matching_group || is_target_group,
                out,
            );
        }
    }
}

struct ReloadTargetsOpts<'a> {
    targets: &'a HashSet<Uuid>,
    ws_dir: Option<&'a Path>,
    cache: &'a mut HashMap<PathBuf, DecodedAudio>,
    new_file_path: Option<&'a str>,
    preserve_explicit_trims: bool,
    force_reload: bool,
    registry: &'a CueRegistry,
    clamped_trims: Vec<Value>,
}

fn reload_target_cues_audio(
    cues: &mut [Box<dyn Cue>],
    opts: &mut ReloadTargetsOpts<'_>,
) -> Result<Vec<Uuid>, String> {
    let mut touched = Vec::new();
    for cue in cues {
        let cid = cue.id();
        if opts.targets.contains(&cid) && cue.cue_type() == CueType::Audio {
            if let Some(fp_str) = opts.new_file_path {
                let mut json = cue.serialize();
                let saved_start = json.get("start_time_ms").cloned();
                let saved_end = json.get("end_time_ms").cloned();
                let pre_start_ms = saved_start.as_ref().and_then(Value::as_u64);
                let pre_end_ms = saved_end.as_ref().and_then(Value::as_u64);
                set_file_path_resetting_clip(&mut json, fp_str);
                if opts.preserve_explicit_trims {
                    if let (Some(obj), Some(s)) = (json.as_object_mut(), saved_start) {
                        obj.insert("start_time_ms".into(), s);
                    }
                    if let (Some(obj), Some(e)) = (json.as_object_mut(), saved_end) {
                        obj.insert("end_time_ms".into(), e);
                    }
                } else if let Some(obj) = json.as_object_mut() {
                    obj.insert("start_time_ms".into(), Value::Null);
                    obj.insert("end_time_ms".into(), Value::Null);
                    obj.insert("playhead_time_ms".into(), Value::Null);
                    obj.insert("slices".into(), json!({ "markers": [], "play_counts": [1] }));
                }
                let mut rebuilt = opts.registry.from_json(json).map_err(|e| e.to_string())?;
                if let Some(raw_path) = rebuilt.media_file_path().filter(|p| !p.as_os_str().is_empty()) {
                    let resolved = resolve_cue_audio_path(raw_path, opts.ws_dir);
                    if let Some((samples, ch, sr, dur)) = opts.cache.get(&resolved) {
                        rebuilt.accept_preloaded_audio(Arc::clone(samples), *ch, *sr, *dur);
                        if opts.preserve_explicit_trims {
                            let post_json = rebuilt.serialize();
                            let post_start_ms = post_json.get("start_time_ms").and_then(Value::as_u64);
                            let post_end_ms = post_json.get("end_time_ms").and_then(Value::as_u64);
                            if post_start_ms != pre_start_ms || post_end_ms != pre_end_ms {
                                opts.clamped_trims.push(json!({
                                    "cue_id": cid.to_string(),
                                    "number": rebuilt.number(),
                                    "name": rebuilt.name(),
                                    "file_duration_ms": dur.as_millis() as u64,
                                    "old_start_time_ms": pre_start_ms,
                                    "new_start_time_ms": post_start_ms,
                                    "old_end_time_ms": pre_end_ms,
                                    "new_end_time_ms": post_end_ms,
                                }));
                            }
                        }
                    }
                }
                *cue = rebuilt;
                touched.push(cid);
            } else if opts.force_reload || cue.extract_decoded_audio().is_none() {
                if let Some(raw_path) = cue.media_file_path().filter(|p| !p.as_os_str().is_empty()) {
                    let resolved = resolve_cue_audio_path(raw_path, opts.ws_dir);
                    if !opts.cache.contains_key(&resolved) {
                        opts.cache.insert(resolved.clone(), decode_single_audio(&resolved)?);
                    }
                    if let Some((samples, ch, sr, dur)) = opts.cache.get(&resolved) {
                        cue.accept_preloaded_audio(Arc::clone(samples), *ch, *sr, *dur);
                        touched.push(cid);
                    }
                }
            }
        }
        if let Some(children) = cue.child_cues_mut() {
            touched.extend(reload_target_cues_audio(children, opts)?);
        }
    }
    Ok(touched)
}

fn tool_batch_update_cues(ctx: &McpContext, args: &Value) -> Result<Value, String> {
    let obj = args.as_object().ok_or("Expected object arguments")?;
    let mut properties = obj
        .get("properties")
        .cloned()
        .ok_or("Missing properties object")?;
    let props_obj = properties
        .as_object_mut()
        .ok_or("properties must be a JSON object")?;

    // Extract audio file reassignment/reload controls before forwarding property keys.
    let reload_audio = props_obj
        .remove("reload_audio")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    let reset_trim = props_obj
        .remove("reset_trim")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    let new_file_path = props_obj
        .remove("file_path")
        .and_then(|v| v.as_str().map(str::trim).filter(|s| !s.is_empty()).map(str::to_string));
    let preserve_trims = !reset_trim;

    // Decode any newly requested file_path before taking workspace/registry locks.
    let ws_dir = {
        let ws = ctx.workspace.lock().map_err(|e| e.to_string())?;
        ws.file_path.as_ref().and_then(|p| p.parent().map(Path::to_path_buf))
    };
    let mut audio_cache: HashMap<PathBuf, DecodedAudio> = HashMap::new();
    if let Some(ref fp_str) = new_file_path {
        let resolved = resolve_cue_audio_path(Path::new(fp_str), ws_dir.as_deref());
        audio_cache.insert(resolved.clone(), decode_single_audio(&resolved)?);
    }

    // Normalise convenience fields inside properties.
    if props_obj.remove("infinite_loop").and_then(|v| v.as_bool()) == Some(true) {
        props_obj.insert("loop_count".into(), json!(u32::MAX));
    }
    if let Some(curve_val) = props_obj.remove("fade_curve") {
        if let Some(curve_str) = curve_val.as_str() {
            let curve = parse_fade_curve_str(curve_str);
            if props_obj.contains_key("fade_in_ms") && !props_obj.contains_key("fade_in_curve") {
                props_obj.insert("fade_in_curve".into(), json!(curve));
            }
            if props_obj.contains_key("fade_out_ms") && !props_obj.contains_key("fade_out_curve") {
                props_obj.insert("fade_out_curve".into(), json!(curve));
            }
            if !props_obj.contains_key("fade_in_ms") && !props_obj.contains_key("fade_out_ms") {
                props_obj.insert("fade_curve".into(), json!(curve));
            }
        }
    }

    let route_device_id = props_obj
        .remove("output_device_id")
        .and_then(|v| v.as_str().map(str::to_string));
    let route_channels = props_obj
        .remove("output_channels")
        .and_then(|v| v.as_array().cloned())
        .map(|arr| arr.iter().filter_map(|x| x.as_u64().map(|n| n as u16)).collect::<Vec<_>>());
    let route_label = props_obj
        .remove("output_device_label")
        .and_then(|v| v.as_str().map(str::to_string));

    let registry = ctx.registry.lock().map_err(|e| e.to_string())?;
    let mut ws = ctx.workspace.lock().map_err(|e| e.to_string())?;
    push_snapshot_for_workspace(&ws, &ctx.undo_stack)?;

    if let Some(dev_id) = route_device_id {
        let ch = route_channels.unwrap_or_else(|| vec![0, 1]);
        let patch_id = resolve_or_create_output_patch(&mut ws, &ctx.audio_engine, dev_id, route_label, ch);
        props_obj.insert("output_patch_id".into(), json!(patch_id.to_string()));
    }

    let explicit_tokens: Vec<&str> = obj
        .get("cue_ids")
        .and_then(|v| v.as_array())
        .map(|arr| arr.iter().filter_map(|v| v.as_str()).collect())
        .unwrap_or_default();

    let target_ids = if !explicit_tokens.is_empty() {
        let cl = ws.active_cue_list().ok_or("No active cue list")?;
        explicit_tokens
            .iter()
            .map(|tok| resolve_cue_id(cl, tok))
            .collect::<Result<Vec<_>, _>>()?
    } else {
        let filter = obj.get("filter").and_then(|v| v.as_object());
        let cue_type = filter.and_then(|f| f.get("cue_type")).and_then(|v| v.as_str());
        let name_contains = filter.and_then(|f| f.get("name_contains")).and_then(|v| v.as_str());
        let number_prefix = filter.and_then(|f| f.get("number_prefix")).and_then(|v| v.as_str());
        let group_id = filter
            .and_then(|f| f.get("group_id"))
            .and_then(|v| v.as_str())
            .filter(|s| !s.is_empty())
            .map(|s| s.parse::<Uuid>().map_err(|e| e.to_string()))
            .transpose()?;

        let cl = ws.active_cue_list().ok_or("No active cue list")?;
        let mut ids = Vec::new();
        collect_filtered_cue_ids(&cl.cues, cue_type, name_contains, number_prefix, group_id, false, &mut ids);
        ids
    };

    let mut updated_set: HashSet<Uuid> = HashSet::new();
    let target_set: HashSet<Uuid> = target_ids.iter().copied().collect();
    let mut clamped_trims: Vec<Value> = Vec::new();

    // First handle any file_path change (preserving and clamping existing trims unless `reset_trim: true`).
    if new_file_path.is_some() {
        if let Some(cl) = ws.active_cue_list_mut() {
            let mut opts = ReloadTargetsOpts {
                targets: &target_set,
                ws_dir: ws_dir.as_deref(),
                cache: &mut audio_cache,
                new_file_path: new_file_path.as_deref(),
                preserve_explicit_trims: preserve_trims,
                force_reload: true,
                registry: &registry,
                clamped_trims: Vec::new(),
            };
            for cid in reload_target_cues_audio(&mut cl.cues, &mut opts)? {
                updated_set.insert(cid);
            }
            clamped_trims.extend(opts.clamped_trims);
        }
    }

    if !props_obj.is_empty() {
        for &id in &target_ids {
            if apply_cue_properties_with_engines(
                &ctx.audio_engine,
                ctx.output_engine.as_ref(),
                &registry,
                &mut ws,
                id,
                &properties,
                MergePolicy::KnownKeysOnly,
            )? {
                updated_set.insert(id);
            }
        }
    }

    // Ensure target audio cues have decoded audio loaded (reloading if requested or still unloaded).
    if let Some(cl) = ws.active_cue_list_mut() {
        let mut opts = ReloadTargetsOpts {
            targets: &target_set,
            ws_dir: ws_dir.as_deref(),
            cache: &mut audio_cache,
            new_file_path: None,
            preserve_explicit_trims: true,
            force_reload: reload_audio,
            registry: &registry,
            clamped_trims: Vec::new(),
        };
        for cid in reload_target_cues_audio(&mut cl.cues, &mut opts)? {
            updated_set.insert(cid);
        }
    }

    let updated_ids: Vec<String> = target_ids
        .into_iter()
        .filter(|id| updated_set.contains(id))
        .map(|id| id.to_string())
        .collect();

    if !updated_ids.is_empty() {
        ws.mark_modified();
        ctx.emit_workspace_refresh(&ws, false);
    }

    let mut out = json!({
        "updated_count": updated_ids.len(),
        "updated_cue_ids": updated_ids,
    });
    if !clamped_trims.is_empty() {
        if let Some(o) = out.as_object_mut() {
            o.insert("clamped_trims".into(), Value::Array(clamped_trims));
        }
    }
    Ok(out)
}

fn resolve_cue_across_lists(
    ws: &Workspace,
    cue_list_hint: Option<&str>,
    token: &str,
) -> Result<(Uuid, Uuid), String> {
    if let Some(hint) = cue_list_hint.map(str::trim).filter(|s| !s.is_empty()) {
        let idx = find_cue_list_index(ws, Some(hint), false)?;
        let cl = &ws.cue_lists[idx];
        let id = resolve_cue_id(cl, token)?;
        if cl.get_recursive(&id).is_some() {
            return Ok((cl.id, id));
        }
        return Err(format!("Cue '{token}' not found in cue list '{}'", cl.name));
    }

    if let Some(active) = ws.active_cue_list() {
        if let Ok(id) = resolve_cue_id(active, token) {
            if active.get_recursive(&id).is_some() {
                return Ok((active.id, id));
            }
        }
    }

    for cl in &ws.cue_lists {
        if cl.id == ws.active_cue_list_id {
            continue;
        }
        if let Ok(id) = resolve_cue_id(cl, token) {
            if cl.get_recursive(&id).is_some() {
                return Ok((cl.id, id));
            }
        }
    }

    Err(format!("Cue '{token}' not found in any cue list (expected UUID or exact cue number)"))
}

fn collect_fading_to_stop_ids(cl: &CueList, triggered: &[Uuid]) -> Vec<String> {
    let mut out = Vec::new();
    for tid in triggered {
        if let Some(cue) = cl.get_recursive(tid) {
            if let Some(spec) = cue.fade_specification() {
                if spec.stop_at_end {
                    for target_id in spec.target_cue_ids {
                        let is_live = cl
                            .get_recursive(&target_id)
                            .is_some_and(|t| t.is_running() || t.is_paused());
                        if is_live {
                            let s = target_id.to_string();
                            if !out.contains(&s) {
                                out.push(s);
                            }
                        }
                    }
                }
            }
        }
    }
    out
}

fn tool_transport_control(ctx: &McpContext, args: &Value) -> Result<Value, String> {
    let obj = args.as_object().ok_or("Expected object arguments")?;
    let action = obj
        .get("action")
        .and_then(|v| v.as_str())
        .ok_or("Missing action")?;
    let cue_list_hint = obj
        .get("cue_list_id")
        .or_else(|| obj.get("cue_list_name"))
        .and_then(|v| v.as_str());

    match action {
        "preview_cue" => {
            let cue_id_str = obj
                .get("cue_id")
                .and_then(|v| v.as_str())
                .ok_or("preview_cue requires cue_id")?;
            let start_ms = obj.get("start_ms").and_then(|v| v.as_u64());
            let end_ms = obj.get("end_ms").and_then(|v| v.as_u64());

            let (samples, channels, sample_rate, volume_db, pan, cue_start_ms, cue_end_ms, cue_ph_ms, loop_count, rate) = {
                let ws = ctx.workspace.lock().map_err(|e| e.to_string())?;
                let (list_id, id) = resolve_cue_across_lists(&ws, cue_list_hint, cue_id_str)?;
                let cl = ws.cue_lists.iter().find(|c| c.id == list_id).ok_or("Cue list not found")?;
                let cue = cl.get_recursive(&id).ok_or("Cue not found")?;
                let (samples, channels, sample_rate, _dur) = cue
                    .extract_decoded_audio()
                    .ok_or("Audio not loaded yet — assign a file first")?;
                let j = cue.serialize();
                (
                    samples,
                    channels,
                    sample_rate,
                    j.get("volume_db").and_then(|v| v.as_f64()).unwrap_or(0.0),
                    j.get("pan").and_then(|v| v.as_f64()).unwrap_or(0.0) as f32,
                    j.get("start_time_ms").and_then(|v| v.as_u64()),
                    j.get("end_time_ms").and_then(|v| v.as_u64()),
                    j.get("playhead_time_ms").and_then(|v| v.as_u64()),
                    j.get("loop_count").and_then(|v| v.as_u64()).unwrap_or(0) as u32,
                    j.get("rate").and_then(|v| v.as_f64()).unwrap_or(1.0) as f32,
                )
            };

            let eff_start = start_ms.or(cue_ph_ms).or(cue_start_ms);
            let eff_end = end_ms.or(cue_end_ms);
            let voice = build_preview_voice(samples, channels, sample_rate, volume_db, pan, eff_start, eff_end);
            let clip_start_frame = cue_start_ms
                .or(start_ms)
                .map(|s| (s as f64 / 1000.0 * sample_rate as f64) as u64)
                .unwrap_or(0);
            voice.inner.set_start_frame(clip_start_frame);
            voice.inner.loops_remaining.store(loop_count, Ordering::Relaxed);
            if rate.is_finite() && rate > 0.0 {
                voice.inner.set_rate(rate);
            }
            let voice_id = ctx.audio_engine.play_voice(voice).map_err(|e| e.to_string())?;
            Ok(json!({ "action": "preview_cue", "voice_id": voice_id.to_string() }))
        }
        "stop_preview" => {
            let vid_str = obj
                .get("voice_id")
                .or_else(|| obj.get("cue_id"))
                .and_then(|v| v.as_str())
                .ok_or("stop_preview requires voice_id")?;
            let vid: Uuid = vid_str.parse().map_err(|e: uuid::Error| e.to_string())?;
            ctx.audio_engine
                .stop_voice(vid, 0, EngineFadeCurve::Linear)
                .map_err(|e| e.to_string())?;
            Ok(json!({ "action": "stop_preview", "voice_id": vid_str }))
        }
        "go" => {
            let mut ws = ctx.workspace.lock().map_err(|e| e.to_string())?;
            let context = ctx.make_cue_context(&ws);
            let mut transport = Transport::new(context);
            let cl = ws.active_cue_list_mut().ok_or("No active cue list")?;
            let result = transport.go(cl).map_err(|e| e.to_string())?;
            let fading_to_stop = collect_fading_to_stop_ids(cl, &result.triggered);
            for id in &result.stopped {
                ctx.emit_event("cue-state-changed", json!({ "cue_id": id, "old_state": "running", "new_state": "standby" }));
            }
            for &id in result.triggered.iter().skip(1) {
                ctx.emit_event("cue-state-changed", json!({ "cue_id": id, "old_state": "standby", "new_state": "running" }));
            }
            ctx.emit_event("playhead-moved", json!({ "cue_id": cl.playhead_cue_id.map(|u| u.to_string()) }));
            ctx.emit_event("cue-list-refresh", json!({}));

            let mut out = json!({
                "action": "go",
                "cue_list_id": cl.id.to_string(),
                "triggered": result.triggered.iter().map(Uuid::to_string).collect::<Vec<_>>(),
                "playhead_cue_id": cl.playhead_cue_id.map(|u| u.to_string()),
            });
            if let Some(o) = out.as_object_mut() {
                if !result.stopped.is_empty() {
                    o.insert(
                        "stopped".into(),
                        json!(result.stopped.iter().map(Uuid::to_string).collect::<Vec<_>>()),
                    );
                }
                if !fading_to_stop.is_empty() {
                    o.insert("fading_to_stop".into(), json!(fading_to_stop));
                }
                if result.triggered.is_empty() {
                    o.insert("end_of_list".into(), json!(true));
                    o.insert(
                        "message".into(),
                        json!("Playhead is at end of cue list — no cue triggered"),
                    );
                }
            }
            Ok(out)
        }
        "go_cue" => {
            let cue_id_str = obj.get("cue_id").and_then(|v| v.as_str()).ok_or("go_cue requires cue_id")?;
            let mut ws = ctx.workspace.lock().map_err(|e| e.to_string())?;
            let (list_id, id) = resolve_cue_across_lists(&ws, cue_list_hint, cue_id_str)?;
            let switched = ws.active_cue_list_id != list_id;
            if switched {
                ws.active_cue_list_id = list_id;
            }
            let context = ctx.make_cue_context(&ws);
            let mut transport = Transport::new(context);
            let cl = ws.cue_list_by_id_mut(list_id).ok_or("Cue list not found")?;
            let result = transport.go_by_id(cl, &id).map_err(|e| e.to_string())?;
            let ph = cl.playhead_cue_id;
            for sid in &result.stopped {
                ctx.emit_event("cue-state-changed", json!({ "cue_id": sid, "old_state": "running", "new_state": "standby" }));
            }
            for &tid in result.triggered.iter().skip(1) {
                ctx.emit_event("cue-state-changed", json!({ "cue_id": tid, "old_state": "standby", "new_state": "running" }));
            }
            if switched {
                ctx.emit_workspace_refresh(&ws, true);
            } else {
                ctx.emit_event("playhead-moved", json!({ "cue_id": ph.map(|u| u.to_string()) }));
                ctx.emit_event("cue-list-refresh", json!({}));
            }
            Ok(json!({
                "action": "go_cue",
                "active_cue_list_id": list_id.to_string(),
                "active_cue_list_changed": switched,
                "triggered": result.triggered.iter().map(Uuid::to_string).collect::<Vec<_>>(),
            }))
        }
        "stop_cue" => {
            let cue_id_str = obj.get("cue_id").and_then(|v| v.as_str()).ok_or("stop_cue requires cue_id")?;
            let mut ws = ctx.workspace.lock().map_err(|e| e.to_string())?;
            let (list_id, id) = resolve_cue_across_lists(&ws, cue_list_hint, cue_id_str)?;
            let context = ctx.make_cue_context(&ws);
            let mut transport = Transport::new(context);
            let cl = ws.cue_list_by_id_mut(list_id).ok_or("Cue list not found")?;
            transport.stop_cue(cl, &id).map_err(|e| e.to_string())?;
            ctx.emit_event("cue-state-changed", json!({ "cue_id": id.to_string(), "old_state": "running", "new_state": "standby" }));
            Ok(json!({ "action": "stop_cue", "cue_id": id.to_string() }))
        }
        "pause_cue" => {
            let cue_id_str = obj.get("cue_id").and_then(|v| v.as_str()).ok_or("pause_cue requires cue_id")?;
            let mut ws = ctx.workspace.lock().map_err(|e| e.to_string())?;
            let (list_id, id) = resolve_cue_across_lists(&ws, cue_list_hint, cue_id_str)?;
            let context = ctx.make_cue_context(&ws);
            let mut transport = Transport::new(context);
            let cl = ws.cue_list_by_id_mut(list_id).ok_or("Cue list not found")?;
            transport.pause_cue(cl, &id).map_err(|e| e.to_string())?;
            ctx.emit_event("cue-state-changed", json!({ "cue_id": id.to_string(), "old_state": "running", "new_state": "paused" }));
            Ok(json!({ "action": "pause_cue", "cue_id": id.to_string() }))
        }
        "resume_cue" => {
            let cue_id_str = obj.get("cue_id").and_then(|v| v.as_str()).ok_or("resume_cue requires cue_id")?;
            let mut ws = ctx.workspace.lock().map_err(|e| e.to_string())?;
            let (list_id, id) = resolve_cue_across_lists(&ws, cue_list_hint, cue_id_str)?;
            let context = ctx.make_cue_context(&ws);
            let mut transport = Transport::new(context);
            let cl = ws.cue_list_by_id_mut(list_id).ok_or("Cue list not found")?;
            transport.resume_cue(cl, &id).map_err(|e| e.to_string())?;
            ctx.emit_event("cue-state-changed", json!({ "cue_id": id.to_string(), "old_state": "paused", "new_state": "running" }));
            Ok(json!({ "action": "resume_cue", "cue_id": id.to_string() }))
        }
        "stop_all" | "hard_stop_all" => {
            let hard = action == "hard_stop_all";
            let mut ws = ctx.workspace.lock().map_err(|e| e.to_string())?;
            let context = ctx.make_cue_context(&ws);
            let mut transport = Transport::new(context);
            let mut stopping = Vec::new();
            for cl in ws.cue_lists.iter_mut() {
                stopping.extend(
                    cl.cues
                        .iter()
                        .filter(|c| c.is_running() || c.is_paused())
                        .map(|c| c.id()),
                );
                if hard {
                    transport.hard_stop_all(cl).map_err(|e| e.to_string())?;
                } else {
                    transport.stop_all(cl).map_err(|e| e.to_string())?;
                }
            }
            for id in &stopping {
                ctx.emit_event("cue-state-changed", json!({ "cue_id": id, "old_state": "running", "new_state": "standby" }));
            }
            Ok(json!({ "action": action, "stopped_count": stopping.len() }))
        }
        "set_playhead" => {
            let token = obj
                .get("cue_id")
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty());
            let mut ws = ctx.workspace.lock().map_err(|e| e.to_string())?;
            let (target_list_id, id) = if let Some(tok) = token {
                let (lid, cid) = resolve_cue_across_lists(&ws, cue_list_hint, tok)?;
                (lid, Some(cid))
            } else if let Some(hint) = cue_list_hint.map(str::trim).filter(|s| !s.is_empty()) {
                let idx = find_cue_list_index(&ws, Some(hint), false)?;
                (ws.cue_lists[idx].id, None)
            } else {
                (ws.active_cue_list_id, None)
            };
            let switched = ws.active_cue_list_id != target_list_id;
            if switched {
                ws.active_cue_list_id = target_list_id;
            }
            let ph = {
                let cl = ws.cue_list_by_id_mut(target_list_id).ok_or("Cue list not found")?;
                cl.set_playhead(id).map_err(|e| e.to_string())?;
                cl.playhead_cue_id
            };
            if switched {
                ctx.emit_workspace_refresh(&ws, true);
            } else {
                ctx.emit_event("playhead-moved", json!({ "cue_id": ph.map(|u| u.to_string()) }));
                if id != ph {
                    ctx.emit_event("cue-list-refresh", json!({}));
                }
            }
            Ok(json!({
                "action": "set_playhead",
                "cue_list_id": target_list_id.to_string(),
                "active_cue_list_id": ws.active_cue_list_id.to_string(),
                "active_cue_list_changed": switched,
                "playhead_cue_id": ph.map(|u| u.to_string()),
            }))
        }
        "set_active_cue_list" => {
            let mut forward = args.clone();
            if let Some(m) = forward.as_object_mut() {
                m.insert("action".into(), json!("switch"));
            }
            tool_manage_cue_lists(ctx, &forward)
        }
        "delete_cue_list" => {
            let mut forward = args.clone();
            if let Some(m) = forward.as_object_mut() {
                m.insert("action".into(), json!("delete"));
            }
            tool_manage_cue_lists(ctx, &forward)
        }
        "save_workspace" => tool_save_workspace(ctx, args),
        "open_workspace" => tool_open_workspace(ctx, args),
        other => Err(format!("Unknown transport action: '{other}'")),
    }
}

fn find_cue_list_index(ws: &Workspace, target: Option<&str>, default_active: bool) -> Result<usize, String> {
    if let Some(tok) = target.map(str::trim).filter(|s| !s.is_empty()) {
        if let Ok(uuid) = tok.parse::<Uuid>() {
            return ws
                .cue_lists
                .iter()
                .position(|cl| cl.id == uuid)
                .ok_or_else(|| format!("Cue list '{tok}' not found"));
        }
        let matches: Vec<usize> = ws
            .cue_lists
            .iter()
            .enumerate()
            .filter(|(_, cl)| cl.name == tok)
            .map(|(i, _)| i)
            .collect();
        return match matches.len() {
            0 => Err(format!("Cue list '{tok}' not found")),
            1 => Ok(matches[0]),
            n => Err(format!(
                "Ambiguous cue list name '{tok}' matches {n} lists — specify cue_list_id (UUID) instead"
            )),
        };
    }
    if default_active {
        return ws
            .cue_lists
            .iter()
            .position(|cl| cl.id == ws.active_cue_list_id)
            .ok_or_else(|| "Active cue list not found".to_string());
    }
    Err("Specify cue_list_id or cue_list_name".to_string())
}

fn summarize_cue_lists(ws: &Workspace) -> Value {
    let lists: Vec<Value> = ws
        .cue_lists
        .iter()
        .map(|cl| {
            json!({
                "id": cl.id.to_string(),
                "name": cl.name,
                "mode": cl.mode,
                "cue_count": cl.cues.len(),
                "playhead_cue_id": cl.playhead_cue_id.map(|u| u.to_string()),
                "is_active": cl.id == ws.active_cue_list_id,
            })
        })
        .collect();
    json!({
        "active_cue_list_id": ws.active_cue_list_id.to_string(),
        "cue_lists": lists,
    })
}

fn tool_manage_cue_lists(ctx: &McpContext, args: &Value) -> Result<Value, String> {
    let obj = args.as_object().ok_or("Expected object arguments")?;
    let action = obj
        .get("action")
        .and_then(|v| v.as_str())
        .ok_or("Missing action")?;
    let target = obj
        .get("cue_list_id")
        .or_else(|| obj.get("cue_list_name"))
        .and_then(|v| v.as_str());

    let mut ws = ctx.workspace.lock().map_err(|e| e.to_string())?;
    match action {
        "list" => Ok(summarize_cue_lists(&ws)),
        "create" => {
            let name = obj
                .get("name")
                .or_else(|| obj.get("cue_list_name"))
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .ok_or("create requires non-empty name")?;
            if ws.cue_lists.iter().any(|cl| cl.name.eq_ignore_ascii_case(name)) {
                return Err(format!("A cue list named '{name}' already exists"));
            }
            let mode = obj
                .get("mode")
                .and_then(|v| v.as_str())
                .map(parse_cue_list_mode)
                .transpose()?;
            let activate = obj.get("activate").and_then(|v| v.as_bool()).unwrap_or(true);
            let mut cl = CueList::new(name);
            cl.auto_renumber = ws.preferences.general.auto_renumber_on_reorder;
            if let Some(m) = mode {
                cl.mode = m;
            }
            let id = cl.id;
            ws.cue_lists.push(cl);
            if activate {
                ws.active_cue_list_id = id;
            }
            ws.mark_modified();
            ctx.emit_workspace_refresh(&ws, true);
            Ok(json!({
                "action": "create",
                "cue_list_id": id.to_string(),
                "active_cue_list_id": ws.active_cue_list_id.to_string(),
            }))
        }
        "rename" => {
            let idx = find_cue_list_index(&ws, target, true)?;
            let new_name = obj
                .get("name")
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .ok_or("rename requires non-empty name")?;
            let target_id = ws.cue_lists[idx].id;
            if ws
                .cue_lists
                .iter()
                .any(|cl| cl.id != target_id && cl.name.eq_ignore_ascii_case(new_name))
            {
                return Err(format!("A cue list named '{new_name}' already exists"));
            }
            ws.cue_lists[idx].name = new_name.to_string();
            let id = ws.cue_lists[idx].id;
            ws.mark_modified();
            ctx.emit_workspace_refresh(&ws, true);
            Ok(json!({
                "action": "rename",
                "cue_list_id": id.to_string(),
                "name": new_name,
            }))
        }
        "switch" => {
            let idx = find_cue_list_index(&ws, target, false)?;
            let id = ws.cue_lists[idx].id;
            let ph = ws.cue_lists[idx].playhead_cue_id;
            ws.active_cue_list_id = id;
            ctx.emit_workspace_refresh(&ws, true);
            ctx.emit_event("playhead-moved", json!({ "cue_id": ph.map(|u| u.to_string()) }));
            Ok(json!({
                "action": "switch",
                "active_cue_list_id": id.to_string(),
            }))
        }
        "set_mode" => {
            let idx = find_cue_list_index(&ws, target, true)?;
            let mode_str = obj
                .get("mode")
                .and_then(|v| v.as_str())
                .ok_or("set_mode requires mode ('sequential' or 'cart')")?;
            let mode = parse_cue_list_mode(mode_str)?;
            ws.cue_lists[idx].mode = mode;
            let id = ws.cue_lists[idx].id;
            ws.mark_modified();
            ctx.emit_workspace_refresh(&ws, true);
            Ok(json!({
                "action": "set_mode",
                "cue_list_id": id.to_string(),
                "mode": mode,
            }))
        }
        "delete" => {
            if ws.cue_lists.len() <= 1 {
                return Err("Cannot delete the last remaining cue list".to_string());
            }
            let idx = find_cue_list_index(&ws, target, false)?;
            let cue_ctx = ctx.make_cue_context(&ws);
            for cue in ws.cue_lists[idx].cues.iter_mut() {
                if cue.is_running() || cue.is_paused() {
                    let _ = cue.hard_stop(&cue_ctx);
                }
            }
            let removed = ws.cue_lists.remove(idx);
            if ws.active_cue_list_id == removed.id {
                ws.active_cue_list_id = ws.cue_lists[0].id;
            }
            ws.mark_modified();
            ctx.emit_workspace_refresh(&ws, true);
            Ok(json!({
                "action": "delete",
                "deleted_cue_list_id": removed.id.to_string(),
                "deleted_name": removed.name,
                "active_cue_list_id": ws.active_cue_list_id.to_string(),
            }))
        }
        other => Err(format!("Unknown manage_cue_lists action: '{other}'")),
    }
}

fn tool_save_workspace(ctx: &McpContext, args: &Value) -> Result<Value, String> {
    let explicit = args
        .get("file_path")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(PathBuf::from);

    let mut ws = ctx.workspace.lock().map_err(|e| e.to_string())?;
    let target = explicit
        .or_else(|| ws.file_path.clone())
        .ok_or("Workspace has no file_path yet; pass file_path to save_workspace")?;

    if let Some(parent) = target.parent().filter(|p| !p.as_os_str().is_empty()) {
        std::fs::create_dir_all(parent)
            .map_err(|e| format!("Failed to create folder '{}': {e}", parent.display()))?;
    }

    ws.save(Some(target.clone())).map_err(|e| e.to_string())?;
    let saved_path = ws
        .file_path
        .as_ref()
        .map(|p| p.to_string_lossy().to_string())
        .unwrap_or_else(|| target.to_string_lossy().to_string());
    ctx.emit_workspace_refresh(&ws, false);

    Ok(json!({
        "file_path": saved_path,
        "workspace_name": ws.metadata.name,
        "is_modified": ws.is_modified,
    }))
}

fn tool_open_workspace(ctx: &McpContext, args: &Value) -> Result<Value, String> {
    let path_str = args
        .get("file_path")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or("Missing file_path")?;
    let discard_unsaved = args
        .get("discard_unsaved")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let path = PathBuf::from(path_str);
    if !path.is_file() {
        return Err(format!("Workspace file does not exist: '{path_str}'"));
    }

    let (had_unsaved, prev_ws_name) = {
        let ws = ctx.workspace.lock().map_err(|e| e.to_string())?;
        if ws.is_modified && !discard_unsaved {
            return Err(format!(
                "Workspace '{}' has unsaved changes. Call save_workspace first, or pass discard_unsaved: true to open_workspace.",
                ws.metadata.name
            ));
        }
        (ws.is_modified, ws.metadata.name.clone())
    };

    let mut loaded = {
        let registry = ctx.registry.lock().map_err(|e| e.to_string())?;
        Workspace::load(path.clone(), &registry).map_err(|e| e.to_string())?
    };
    loaded.sync_auto_renumber();

    let ws_dir = loaded
        .file_path
        .as_ref()
        .and_then(|p| p.parent().map(Path::to_path_buf));
    let mut cache: HashMap<PathBuf, DecodedAudio> = HashMap::new();
    let mut audio_errors: Vec<String> = Vec::new();
    let mut loaded_audio_cues: usize = 0;
    for cl in &mut loaded.cue_lists {
        loaded_audio_cues += ensure_cues_audio_loaded(
            &mut cl.cues,
            ws_dir.as_deref(),
            &mut cache,
            false,
            false,
            &mut audio_errors,
        )?;
    }

    let outputs_config = loaded.outputs_config();
    let dmx_outputs = loaded.universe_outputs.clone();
    let active_device_ids: Vec<String> = loaded
        .output_patches
        .iter()
        .map(|p| p.device_id.clone())
        .filter(|d| !d.is_empty())
        .collect();
    let skipped_cues = loaded.cues_skipped_on_load;
    let workspace_name = loaded.metadata.name.clone();
    let active_cue_list_id = loaded.active_cue_list_id;
    let cue_lists_count = loaded.cue_lists.len();
    let playhead_cue_id = loaded.active_cue_list().and_then(|cl| cl.playhead_cue_id);

    {
        let mut ws = ctx.workspace.lock().map_err(|e| e.to_string())?;
        if ws.is_modified && !discard_unsaved {
            return Err(format!(
                "Workspace '{}' has unsaved changes. Call save_workspace first, or pass discard_unsaved: true to open_workspace.",
                ws.metadata.name
            ));
        }
        let old_ctx = ctx.make_cue_context(&ws);
        for cl in ws.cue_lists.iter_mut() {
            for cue in cl.cues.iter_mut() {
                if cue.is_running() || cue.is_paused() {
                    let _ = cue.hard_stop(&old_ctx);
                }
            }
        }
        *ws = loaded;
        ctx.emit_workspace_refresh(&ws, true);
    }

    if let Ok(mut undo) = ctx.undo_stack.lock() {
        undo.clear();
    }
    ctx.audio_engine.reconcile_aux_streams(&active_device_ids);
    ctx.output_engine.sync_outputs_config(&outputs_config);
    ctx.dmx_engine.set_outputs(dmx_outputs);
    ctx.emit_event(
        "playhead-moved",
        json!({ "cue_id": playhead_cue_id.map(|u| u.to_string()) }),
    );

    Ok(json!({
        "file_path": path.to_string_lossy().to_string(),
        "workspace_name": workspace_name,
        "active_cue_list_id": active_cue_list_id.to_string(),
        "cue_lists_count": cue_lists_count,
        "loaded_audio_cues": loaded_audio_cues,
        "audio_errors": audio_errors,
        "skipped_cues": skipped_cues,
        "discarded_unsaved_changes": had_unsaved,
        "previous_workspace_name": if had_unsaved { Some(prev_ws_name) } else { None },
    }))
}

fn tool_ui_inspect(ctx: &McpContext, args: &Value) -> Result<Value, String> {
    if let Some(obj) = args.as_object() {
        if !obj.is_empty() {
            let unknown: Vec<&str> = obj.keys().map(String::as_str).collect();
            return Err(format!(
                "Unknown parameter(s) for ui_inspect: {}",
                unknown.join(", ")
            ));
        }
    }
    ctx.request_ui_sdk("inspect", json!({}))
}

fn tool_ui_action(ctx: &McpContext, args: &Value) -> Result<Value, String> {
    let obj = args.as_object().ok_or("Expected object arguments")?;
    let action = obj
        .get("action")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or("ui_action requires non-empty action")?;
    if !matches!(
        action,
        "select_cue"
            | "open_inspector_tab"
            | "set_input"
            | "set_master_volume_db"
            | "click"
            | "press_key"
    ) {
        return Err(format!("Unknown ui_action: '{action}'"));
    }
    ctx.request_ui_sdk("action", args.clone())
}
