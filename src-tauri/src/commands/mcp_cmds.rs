//! Tauri commands for the Local HTTP API & MCP Server (AI Assistant / Showtime Lock).

use std::sync::atomic::Ordering;
use tauri::{Emitter, State};

use crate::{machine_config::McpServerConfig, state::AppState};

/// Retrieve the current MCP / Local API server status (`enabled` and `port`).
#[tauri::command]
pub fn get_mcp_config(state: State<'_, AppState>) -> McpServerConfig {
    McpServerConfig {
        enabled: state.mcp_enabled.load(Ordering::Relaxed),
        port: state.mcp_port.load(Ordering::Relaxed),
    }
}

/// Enable or disable the Local HTTP API & MCP server (e.g. toggle off for Showtime Lock).
///
/// Takes effect immediately without restarting the socket listener, persists to
/// `%APPDATA%\Inkue\mcp.json`, and emits `"mcp-config-changed"` so all windows stay in sync.
#[tauri::command]
pub fn set_mcp_config(
    config: McpServerConfig,
    state: State<'_, AppState>,
    app_handle: tauri::AppHandle,
) -> Result<McpServerConfig, String> {
    let port = if config.port < 1024 { 19520 } else { config.port };
    state.mcp_enabled.store(config.enabled, Ordering::Relaxed);
    state.mcp_port.store(port, Ordering::Relaxed);

    let saved = McpServerConfig {
        enabled: config.enabled,
        port,
    };
    let _ = crate::machine_config::save_mcp_config(&saved);
    let _ = app_handle.emit("mcp-config-changed", &saved);
    Ok(saved)
}
