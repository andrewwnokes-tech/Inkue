//! Tauri commands for audio device and Output Patch management.
//!
//! Output Patches live in the **workspace** (`ws.output_patches`) — the same
//! table `CueContext::resolve_patch` reads at GO time — so edits here are
//! persisted in the `.inkue` file and affect playback immediately.

use tauri::{Emitter, Manager, State};
use uuid::Uuid;

use crate::{
    engine::{audio_input, device_manager::{DeviceInfo, OutputPatch}},
    state::AppState,
};

/// Return the audio output devices Output Patches may target.
///
/// DAW convention (Ableton-style): the selected backend defines the output
/// universe.  On the ASIO backend only ASIO drivers are listed — their WASAPI
/// endpoints are held exclusively by ASIO anyway, and the patch channels route
/// inside the full-width main ASIO stream.  On shared backends the normal
/// WASAPI/CoreAudio/ALSA devices are listed (no ASIO entries).
/// `backend` overrides the persisted one so the Preferences panel can show the
/// device universe of the backend **currently selected in the UI**, before it
/// has been applied — switching the Backend dropdown to ASIO used to keep
/// listing WASAPI endpoints until Apply was clicked, which made it look as
/// though ASIO patches were impossible.
#[tauri::command]
pub fn list_output_devices(
    backend: Option<String>,
    state: State<'_, AppState>,
) -> Result<Vec<DeviceInfo>, String> {
    #[cfg(target_os = "linux")]
    use crate::engine::device_manager::linux_devices;

    // Build ALSA fallback from the engine's cached device list.
    let fallback = {
        let engine = &state.audio_engine;
        let mgr = engine.device_manager.lock().map_err(|e| e.to_string())?;
        mgr.devices().to_vec()
    };

    // Linux lists ALSA/PipeWire devices whatever backend the panel shows.
    #[cfg(target_os = "linux")]
    let _ = backend;
    #[cfg(target_os = "linux")]
    return Ok(linux_devices(false, fallback));
    #[cfg(not(target_os = "linux"))]
    {
        use crate::preferences::AudioBackend;
        let config = crate::machine_config::load();
        // What the operator is looking at wins over what is running.
        let selected = match backend.as_deref() {
            Some("asio") => AudioBackend::Asio,
            Some("wasapi_exclusive") => AudioBackend::WasapiExclusive,
            Some("wasapi_shared") => AudioBackend::WasapiShared,
            Some("system_default") => AudioBackend::SystemDefault,
            _ => config.backend,
        };

        // ASIO selected but not applied: the engine does not hold the driver
        // yet, so the live stream cannot describe it. Read the driver list
        // from the registry — fast, no cpal, safe to call either way.
        #[cfg(all(windows, feature = "asio-support"))]
        if matches!(selected, AudioBackend::Asio) && !matches!(config.backend, AudioBackend::Asio) {
            return Ok(crate::commands::preferences_cmds::list_asio_drivers_from_registry());
        }

        if cfg!(all(windows, feature = "asio-support"))
            && matches!(selected, AudioBackend::Asio)
        {
            // ASIO drivers are single-client and already held by the engine's
            // main stream — re-enumerating the ASIO host here fails or hangs.
            // Build the entry from the live stream state instead: same id as
            // `current_device_id` (→ patches route inside the full-width main
            // mix) with the open stream's real channel count.
            if let Some(id) = config.device_id.filter(|d| !d.is_empty()) {
                return Ok(vec![DeviceInfo {
                    name: format!("{id} (ASIO)"),
                    id,
                    channels: state.audio_engine.output_channels() as u16,
                    sample_rate: state.audio_engine.sample_rate(),
                }]);
            }
        }
        Ok(fallback)
    }
}

/// Return all available audio **input** devices (for Mic Cues / live capture).
///
/// Like output enumeration, the cpal input query is slow-to-hanging on Windows,
/// so it runs off the main thread and is time-bounded — the Preferences panel
/// never freezes on it.
#[tauri::command]
pub async fn list_input_devices() -> Result<Vec<DeviceInfo>, String> {
    let devices = tauri::async_runtime::spawn_blocking(|| {
        crate::engine::device_manager::run_bounded(
            crate::engine::device_manager::ENUM_TIMEOUT,
            audio_input::list_input_devices,
        )
        .unwrap_or_default()
    })
    .await
    .map_err(|e| e.to_string())?;
    Ok(devices)
}

/// Return the workspace's Output Patch table plus the default patch id.
#[derive(serde::Serialize)]
pub struct OutputPatchTable {
    pub patches: Vec<OutputPatch>,
    pub default_patch_id: Option<String>,
}

/// Return all configured Output Patches (workspace-level, persisted).
#[tauri::command]
pub fn get_output_patches(state: State<'_, AppState>) -> Result<OutputPatchTable, String> {
    let ws = state.workspace.lock().map_err(|e| e.to_string())?;
    Ok(OutputPatchTable {
        patches: ws.output_patches.clone(),
        default_patch_id: ws.default_output_patch_id.map(|id| id.to_string()),
    })
}

/// Apply an Output Patch creation or update to `ws` and reconcile aux streams
/// on `audio_engine` without disrupting unrelated playing aux streams.
pub fn apply_set_output_patch(
    ws: &mut crate::show::workspace::Workspace,
    audio_engine: &crate::engine::AudioEngine,
    patch_id: Option<&str>,
    name: String,
    device_id: String,
    channels: Vec<u16>,
) -> Uuid {
    let id = patch_id
        .and_then(|s| s.parse::<Uuid>().ok())
        .unwrap_or_else(Uuid::new_v4);

    match ws.output_patches.iter_mut().find(|p| p.id == id) {
        Some(existing) => {
            existing.name = name;
            existing.device_id = device_id;
            existing.channels = channels;
        }
        None => ws.output_patches.push(OutputPatch {
            id,
            name,
            device_id,
            channels,
            gain_db: 0.0,
        }),
    }
    // The first patch ever created becomes the default automatically.
    if ws.default_output_patch_id.is_none() {
        ws.default_output_patch_id = Some(id);
    }
    ws.mark_modified();

    let active_device_ids: Vec<String> = ws
        .output_patches
        .iter()
        .map(|p| p.device_id.clone())
        .filter(|d| !d.is_empty())
        .collect();
    audio_engine.reconcile_patch_channel_alerts(id);
    audio_engine.reconcile_aux_streams(&active_device_ids);
    id
}

/// Apply an Output Patch removal to `ws` and reconcile aux streams on
/// `audio_engine` without disrupting unrelated playing aux streams.
pub fn apply_remove_output_patch(
    ws: &mut crate::show::workspace::Workspace,
    audio_engine: &crate::engine::AudioEngine,
    patch_id: Uuid,
) -> Result<(), String> {
    let before = ws.output_patches.len();
    ws.output_patches.retain(|p| p.id != patch_id);
    if ws.output_patches.len() == before {
        return Err(format!("Output patch {patch_id} not found"));
    }
    if ws.default_output_patch_id == Some(patch_id) {
        ws.default_output_patch_id = ws.output_patches.first().map(|p| p.id);
    }
    ws.mark_modified();

    let active_device_ids: Vec<String> = ws
        .output_patches
        .iter()
        .map(|p| p.device_id.clone())
        .filter(|d| !d.is_empty())
        .collect();
    audio_engine.reconcile_patch_channel_alerts(patch_id);
    audio_engine.reconcile_aux_streams(&active_device_ids);
    Ok(())
}

/// Create or update an Output Patch in the workspace.
#[tauri::command]
pub fn set_output_patch(
    patch_id: Option<String>,
    name: String,
    device_id: String,
    channels: Vec<u16>,
    state: State<'_, AppState>,
    app_handle: tauri::AppHandle,
) -> Result<String, String> {
    let mut ws = state.workspace.lock().map_err(|e| e.to_string())?;
    let id = apply_set_output_patch(
        &mut ws,
        &state.audio_engine,
        patch_id.as_deref(),
        name,
        device_id,
        channels,
    );
    drop(ws);

    let _ = app_handle.emit("workspace-modified", serde_json::json!({}));
    let _ = app_handle.emit("health-changed", ());
    Ok(id.to_string())
}

/// Remove an Output Patch from the workspace.  Cues referencing it fall back
/// to the default patch (with a preflight warning).
#[tauri::command]
pub fn remove_output_patch(
    patch_id: String,
    state: State<'_, AppState>,
    app_handle: tauri::AppHandle,
) -> Result<(), String> {
    let id: Uuid = patch_id.parse().map_err(|e: uuid::Error| e.to_string())?;
    let mut ws = state.workspace.lock().map_err(|e| e.to_string())?;
    apply_remove_output_patch(&mut ws, &state.audio_engine, id)?;
    drop(ws);

    let _ = app_handle.emit("workspace-modified", serde_json::json!({}));
    let _ = app_handle.emit("health-changed", ());
    Ok(())
}

/// Mixer fader: set an Output Patch's gain (dB), persisting it in the
/// workspace and hot-applying it to every playing voice routed through the
/// patch.
#[tauri::command]
pub fn set_output_patch_gain(
    patch_id: String,
    gain_db: f32,
    state: State<'_, AppState>,
    app_handle: tauri::AppHandle,
) -> Result<(), String> {
    let id: Uuid = patch_id.parse().map_err(|e: uuid::Error| e.to_string())?;
    {
        let mut ws = state.workspace.lock().map_err(|e| e.to_string())?;
        let patch = ws
            .output_patches
            .iter_mut()
            .find(|p| p.id == id)
            .ok_or_else(|| format!("Output patch {id} not found"))?;
        patch.gain_db = gain_db;
        ws.mark_modified();
    }
    let gain = crate::cue::types::db_to_linear(gain_db as f64) as f32;
    state.audio_engine.set_patch_gain(id, gain).map_err(|e| e.to_string())?;
    let _ = app_handle.emit("workspace-modified", serde_json::json!({}));
    Ok(())
}

/// Set the workspace's default Output Patch (used by cues with no explicit patch).
#[tauri::command]
pub fn set_default_output_patch(
    patch_id: Option<String>,
    state: State<'_, AppState>,
    app_handle: tauri::AppHandle,
) -> Result<(), String> {
    let id: Option<Uuid> = patch_id
        .as_deref()
        .map(|s| s.parse::<Uuid>().map_err(|e| e.to_string()))
        .transpose()?;
    let mut ws = state.workspace.lock().map_err(|e| e.to_string())?;
    if let Some(id) = id {
        if !ws.output_patches.iter().any(|p| p.id == id) {
            return Err(format!("Output patch {id} not found"));
        }
    }
    ws.default_output_patch_id = id;
    ws.mark_modified();
    drop(ws);

    let _ = app_handle.emit("workspace-modified", serde_json::json!({}));
    Ok(())
}

/// Find an existing `OutputPatch` matching `(device_id, channels)` or create
/// a new one, reconciling aux streams on `audio_engine`.
pub(crate) fn resolve_or_create_output_patch(
    ws: &mut crate::show::workspace::Workspace,
    audio_engine: &crate::engine::AudioEngine,
    device_id: String,
    device_label: Option<String>,
    channels: Vec<u16>,
) -> Uuid {
    let norm_channels = if channels.is_empty() { vec![0, 1] } else { channels };
    if let Some(existing) = ws
        .output_patches
        .iter()
        .find(|p| p.device_id == device_id && p.channels == norm_channels)
        .map(|p| p.id)
    {
        return existing;
    }

    let dev_name = device_label
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| {
            if device_id.is_empty() {
                "System Default".to_string()
            } else {
                device_id.clone()
            }
        });
    let ch_desc = if norm_channels.len() == 2 && norm_channels[1] == norm_channels[0] + 1 {
        format!("Ch {}-{}", norm_channels[0] + 1, norm_channels[1] + 1)
    } else if norm_channels.len() == 1 {
        format!("Ch {}", norm_channels[0] + 1)
    } else {
        format!(
            "Ch {}",
            norm_channels
                .iter()
                .map(|c| (c + 1).to_string())
                .collect::<Vec<_>>()
                .join(",")
        )
    };
    let name = format!("{dev_name} ({ch_desc})");
    apply_set_output_patch(ws, audio_engine, None, name, device_id, norm_channels)
}

/// Core implementation of [`assign_cues_output_route`], decoupled from Tauri's
/// `State`/`AppHandle` so unit tests can exercise patch resolution, multi-cue
/// updates (including group children), non-audio skipping, and single-step undo.
#[allow(clippy::too_many_arguments)]
pub(crate) fn apply_assign_cues_output_route(
    cue_ids: &[Uuid],
    device_id: String,
    device_label: Option<String>,
    channels: Vec<u16>,
    audio_engine: &crate::engine::AudioEngine,
    output_engine: &dyn crate::engine::engine_traits::OutputEngineApi,
    registry: &crate::cue::registry::CueRegistry,
    ws: &mut crate::show::workspace::Workspace,
    undo_stack: &std::sync::Mutex<crate::show::undo_stack::UndoHistory>,
) -> Result<String, String> {
    if !cue_ids.is_empty() {
        super::undo_cmds::push_snapshot_for_workspace(ws, undo_stack)?;
    }

    let patch_id =
        resolve_or_create_output_patch(ws, audio_engine, device_id, device_label, channels);
    let patch_str = patch_id.to_string();
    let props = serde_json::json!({ "output_patch_id": patch_str });

    let mut changed = 0usize;
    for &cid in cue_ids {
        let exists = ws
            .active_cue_list_mut()
            .and_then(|cl| cl.get_mut_recursive(&cid))
            .is_some();
        if !exists {
            continue;
        }
        if crate::commands::cue_cmds::apply_cue_properties_with_engines(
            audio_engine,
            output_engine,
            registry,
            ws,
            cid,
            &props,
            crate::commands::cue_cmds::MergePolicy::KnownKeysOnly,
        )? {
            changed += 1;
        }
    }
    if changed > 0 {
        ws.mark_modified();
    }
    Ok(patch_str)
}

/// Atomically find or create an OutputPatch for `(device_id, channels)` and
/// assign `output_patch_id` on `cue_id`.
#[tauri::command]
pub fn assign_cue_output_route(
    cue_id: String,
    device_id: String,
    device_label: Option<String>,
    channels: Vec<u16>,
    state: State<'_, AppState>,
    app_handle: tauri::AppHandle,
) -> Result<String, String> {
    let cid: Uuid = cue_id.parse().map_err(|e: uuid::Error| e.to_string())?;
    super::undo_cmds::push_current_snapshot(&state)?;
    let registry = state.registry.lock().map_err(|e| e.to_string())?;
    let mut ws = state.workspace.lock().map_err(|e| e.to_string())?;

    let patch_id = resolve_or_create_output_patch(&mut ws, &state.audio_engine, device_id, device_label, channels);

    let patch_str = patch_id.to_string();
    let props = serde_json::json!({ "output_patch_id": patch_str });
    crate::commands::cue_cmds::apply_cue_properties(
        &state,
        &registry,
        &mut ws,
        cid,
        &props,
        crate::commands::cue_cmds::MergePolicy::AllKeys,
    )?;
    ws.mark_modified();
    drop(ws);
    drop(registry);

    let _ = app_handle.emit("workspace-modified", serde_json::json!({}));
    let _ = app_handle.emit("health-changed", ());
    Ok(patch_str)
}

/// Atomically find or create an OutputPatch for `(device_id, channels)` and
/// assign `output_patch_id` to every matching audio-routable cue in `cue_ids`
/// under a single undo step.  Non-audio cues are safely skipped.
#[tauri::command]
pub fn assign_cues_output_route(
    cue_ids: Vec<String>,
    device_id: String,
    device_label: Option<String>,
    channels: Vec<u16>,
    state: State<'_, AppState>,
    app_handle: tauri::AppHandle,
) -> Result<String, String> {
    let parsed_ids: Vec<Uuid> = cue_ids
        .iter()
        .map(|s| s.parse::<Uuid>().map_err(|e| e.to_string()))
        .collect::<Result<_, _>>()?;
    // Lock order: registry → workspace → undo_stack (matches undo_cmds.rs).
    let registry = state.registry.lock().map_err(|e| e.to_string())?;
    let mut ws = state.workspace.lock().map_err(|e| e.to_string())?;
    let patch_str = apply_assign_cues_output_route(
        &parsed_ids,
        device_id,
        device_label,
        channels,
        &state.audio_engine,
        state.output_engine.as_ref(),
        &registry,
        &mut ws,
        &state.undo_stack,
    )?;
    drop(ws);
    drop(registry);

    let _ = app_handle.emit("workspace-modified", serde_json::json!({}));
    let _ = app_handle.emit("health-changed", ());
    let _ = app_handle.emit("cue-list-refresh", serde_json::json!({}));
    Ok(patch_str)
}

/// Show and focus the pre-created floating Output Mixer window.
///
/// The window is declared in `tauri.conf.json` with `visible: false` —
/// creating windows dynamically is unreliable on WebView2 (see the
/// preferences/float-timer windows, same pattern).
#[tauri::command]
pub fn open_mixer_window(app_handle: tauri::AppHandle) -> Result<(), String> {
    let w = app_handle
        .get_webview_window("mixer")
        .ok_or("mixer window not found")?;
    w.show().map_err(|e| e.to_string())?;
    w.set_focus().map_err(|e| e.to_string())?;
    Ok(())
}

/// Refresh the cached device list (call after hotplug events).
///
/// Enumeration is bounded and runs off the main thread, so a stuck device can
/// never freeze the UI on a manual refresh.
#[tauri::command]
pub async fn refresh_devices(
    state: State<'_, AppState>,
    app_handle: tauri::AppHandle,
) -> Result<(), String> {
    let engine = state.audio_engine.clone();
    let enumerated = tauri::async_runtime::spawn_blocking(move || {
        let maybe_devices = crate::engine::device_manager::run_bounded(
            crate::engine::device_manager::ENUM_TIMEOUT,
            crate::engine::device_manager::enumerate_output_devices,
        );
        if let Some(devices) = maybe_devices {
            if let Ok(mut mgr) = engine.device_manager.lock() {
                mgr.replace_cache(devices.clone());
            }
            devices
        } else {
            engine
                .device_manager
                .lock()
                .map(|mgr| mgr.devices().to_vec())
                .unwrap_or_default()
        }
    })
    .await
    .map_err(|e| e.to_string())?;

    #[cfg(target_os = "linux")]
    let devices = crate::engine::device_manager::linux_devices(false, enumerated);
    #[cfg(not(target_os = "linux"))]
    let devices = enumerated;

    let _ = app_handle.emit("device-changed", serde_json::json!({ "devices": devices }));
    Ok(())
}

#[cfg(test)]
pub(crate) struct NoopOutputEngine;

#[cfg(test)]
impl crate::engine::engine_traits::OutputEngineApi for NoopOutputEngine {
    fn show_content(
        &self,
        _req: crate::engine::output_engine::ContentRequest<'_>,
    ) -> anyhow::Result<crate::engine::output_engine::VoiceId> {
        Ok(Uuid::new_v4())
    }
    fn stop_content(&self, _voice_id: Uuid, _visual_fade_ms: u32, _audio_fade_ms: u32) {}
    fn hard_stop_current(&self) {}
    fn panic_stop(&self) {}
    fn video_audio_voice(&self, _voice_id: Uuid) -> Option<Uuid> { None }
    fn resync_audio_to_video(&self, _voice_id: Uuid) {}
    fn get_voice_opacity(&self, _voice_id: Uuid) -> f32 { 1.0 }
    fn set_voice_opacity(&self, _voice_id: Uuid, _opacity: f32) {}
    fn stop_voice(&self, _voice_id: Uuid, _fade_ms: u32) -> anyhow::Result<()> { Ok(()) }
    fn pause_voice(&self, _voice_id: Uuid) -> anyhow::Result<()> { Ok(()) }
    fn resume_voice(&self, _voice_id: Uuid) -> anyhow::Result<()> { Ok(()) }
    fn seek_voice_ms(&self, _voice_id: Uuid, _position_ms: u64) {}
    fn show_text_overlay(
        &self,
        _ass_text: &str,
        _output: Option<crate::engine::output_engine::OutputId>,
    ) {}
    fn clear_text_overlay(&self, _output: Option<crate::engine::output_engine::OutputId>) {}
    fn begin_eof_fade_out(&self, _voice_id: Uuid, _fade_ms: u32) -> bool { false }
    fn devamp_voice(&self, _voice_id: Uuid, _stop_at_end: bool) {}
    fn start_preloaded(&self, _voice_id: Uuid) -> bool { false }
    fn link_crossfade(&self, _request: &crate::engine::output_engine::CrossfadeRequest) -> bool {
        false
    }
    fn crossfade_phase(
        &self,
        _incoming: Uuid,
    ) -> crate::engine::output_engine::CrossfadePhase {
        crate::engine::output_engine::CrossfadePhase::None
    }
    fn hold_crossfade(&self, _incoming: Uuid, _paused: bool) {}
    fn release_crossfade(&self, _incoming: Uuid) {}
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use super::*;
    use crate::{
        commands::undo_cmds::take_snapshot,
        cue::{
            audio_cue::{AudioCue, AudioCueFactory},
            group_cue::GroupCueFactory,
            memo_cue::{MemoCue, MemoCueFactory},
            mic_cue::{MicCue, MicCueFactory},
            registry::CueRegistry,
            traits::Cue,
            types::CueType,
            video_cue::{VideoCue, VideoCueFactory},
        },
        engine::AudioEngine,
        show::{undo_stack::UndoHistory, workspace::Workspace},
    };

    fn test_registry() -> CueRegistry {
        let mut r = CueRegistry::new();
        r.register(CueType::Audio, Box::new(AudioCueFactory));
        r.register(CueType::Video, Box::new(VideoCueFactory));
        r.register(CueType::Mic, Box::new(MicCueFactory));
        r.register(CueType::Memo, Box::new(MemoCueFactory));
        r.register(CueType::Group, Box::new(GroupCueFactory));
        r
    }

    #[test]
    fn assign_cues_output_route_creates_reuses_patch_updates_group_child_and_skips_non_audio_in_one_undo_step() {
        let registry = test_registry();
        let (audio_engine, _sink) = AudioEngine::new_offline(48_000, 2, Some("dev-main"));
        let output_engine = NoopOutputEngine;
        let undo_stack = Mutex::new(UndoHistory::new());

        let mut ws = Workspace::new("Route Test");
        let audio = Box::new(AudioCue::new());
        let video = Box::new(VideoCue::new());
        let child_audio = Box::new(AudioCue::new());
        let child_mic = Box::new(MicCue::new());
        let memo = Box::new(MemoCue::new());
        let (audio_id, video_id, child_audio_id, child_mic_id, memo_id) = (
            audio.id(),
            video.id(),
            child_audio.id(),
            child_mic.id(),
            memo.id(),
        );
        let cl_id = {
            let cl = ws.active_cue_list_mut().expect("active cue list");
            cl.push(audio);
            cl.push(video);
            cl.push(child_audio);
            cl.push(child_mic);
            cl.push(memo);
            cl.group_cues(&[child_audio_id, child_mic_id]).expect("group children");
            cl.id
        };
        ws.is_modified = false;

        // First call creates a new patch and assigns all routable cues (incl. group children),
        // safely skipping MemoCue and an unknown UUID.
        let unknown_id = Uuid::new_v4();
        let patch_str = apply_assign_cues_output_route(
            &[audio_id, video_id, child_audio_id, child_mic_id, memo_id, unknown_id],
            "dev-stage".to_string(),
            Some("Stage Box".to_string()),
            vec![2, 3],
            &audio_engine,
            &output_engine,
            &registry,
            &mut ws,
            &undo_stack,
        )
        .expect("assign_cues_output_route");
        let patch_id: Uuid = patch_str.parse().expect("valid patch UUID");

        assert_eq!(ws.output_patches.len(), 1);
        assert_eq!(ws.output_patches[0].id, patch_id);
        assert_eq!(ws.output_patches[0].name, "Stage Box (Ch 3-4)");
        assert!(ws.is_modified);

        {
            let cl = ws.active_cue_list().expect("active cue list");
            assert_eq!(cl.get_recursive(&audio_id).expect("audio").output_patch_id(), Some(patch_id));
            assert_eq!(cl.get_recursive(&video_id).expect("video").output_patch_id(), Some(patch_id));
            assert_eq!(cl.get_recursive(&child_audio_id).expect("child audio").output_patch_id(), Some(patch_id));
            assert_eq!(cl.get_recursive(&child_mic_id).expect("child mic").output_patch_id(), Some(patch_id));
            assert_eq!(cl.get_recursive(&memo_id).expect("memo").output_patch_id(), None);
            assert!(
                cl.get_recursive(&memo_id).expect("memo").serialize().get("output_patch_id").is_none(),
                "MemoCue must not grow an output_patch_id field"
            );
        }

        // Verify exactly ONE undo snapshot was recorded for the whole batch.
        {
            let mut history = undo_stack.lock().expect("undo lock");
            assert!(history.can_undo(cl_id));
            let current = take_snapshot(ws.active_cue_list().expect("active cue list"));
            let prev = history.undo(cl_id, current).expect("one undo snapshot");
            assert!(
                !history.can_undo(cl_id),
                "batch route assignment must push exactly ONE undo step"
            );
            // Snapshot captured the pre-mutation state (all cues had output_patch_id: null).
            assert!(prev.cues.iter().all(|cs| cs.json.get("output_patch_id").is_none_or(|v| v.is_null())));
        }

        // Second call with the same (device_id, channels) reuses the existing patch.
        let reused_str = apply_assign_cues_output_route(
            &[audio_id],
            "dev-stage".to_string(),
            Some("Stage Box".to_string()),
            vec![2, 3],
            &audio_engine,
            &output_engine,
            &registry,
            &mut ws,
            &undo_stack,
        )
        .expect("reuse existing patch");
        assert_eq!(reused_str, patch_str);
        assert_eq!(ws.output_patches.len(), 1, "must reuse matching OutputPatch instead of duplicating");
    }
}
