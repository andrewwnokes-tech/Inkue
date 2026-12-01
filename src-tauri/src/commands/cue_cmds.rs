//! Tauri commands for cue CRUD operations.

use std::{
    path::Path,
    sync::{atomic::Ordering, Arc, Mutex},
};

use serde::{Deserialize, Serialize};
use tauri::{Emitter, State};
use uuid::Uuid;

use crate::{
    cue::{
        decoded_audio::{
            apply_decoded_audio, apply_decoded_audio_to_copy, assign_fresh_ids, collect_decoded_audio,
        },
        traits::Cue,
        types::{ContinueMode, CueColor, CueState, CueType, GroupMode},
    },
    engine::{ring_command::FadeCurve, voice::Voice},
    state::AppState,
};

// ---------------------------------------------------------------------------
// DTO types
// ---------------------------------------------------------------------------

/// Compact summary of a cue, used to populate the cue list table in the UI.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CueSummary {
    pub id: String,
    pub cue_type: CueType,
    pub name: String,
    pub number: Option<String>,
    /// Free-form notes visible in the Notes column and inspector.
    pub notes: String,
    pub state: CueState,
    pub continue_mode: ContinueMode,
    pub color: CueColor,
    pub pre_wait_ms: u64,
    pub post_wait_ms: u64,
    pub duration_ms: Option<u64>,
    /// File path for audio cues, None for others.
    pub file_path: Option<String>,
    /// Memo Cue only: the note shown in the Target column, where a media cue
    /// shows its filename.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub memo_text: Option<String>,
    /// True while the audio file is being decoded in a background thread.
    pub is_loading: bool,
    /// True when this cue is disabled — skipped by the transport on GO.
    pub is_disabled: bool,
    /// True when this cue's media file was assigned but is now missing from disk.
    pub is_broken: bool,
    /// True for non-critical problems (no file assigned, zero duration, empty group).
    pub is_warning: bool,
    /// True when the cue can be scrubbed while it plays (`seek_cue` moves it).
    pub seekable: bool,
    /// Duration of one loop iteration (raw file duration without start/end markers
    /// and without the loop-count multiplier).  `None` for non-media cues.
    pub file_duration_ms: Option<u64>,
    /// Duration of one trimmed playback pass (`(end - start) / rate`, without the
    /// loop-count multiplier).  `None` for non-media cues.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub clip_duration_ms: Option<u64>,
    /// Start offset into the media file in milliseconds (`None` when unset or
    /// for non-media cues).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub start_time_ms: Option<u64>,
    /// Optional custom standby playhead offset in milliseconds (Audio cues only).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub playhead_time_ms: Option<u64>,
    /// Human-readable description of the warning condition, when `is_warning` is true.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub warning_message: Option<String>,
    /// Explicit Output Patch UUID assigned to this cue (`None` when using the
    /// workspace default patch or for cue types with no audio output).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub output_patch_id: Option<String>,
    /// Name of the Output Patch this cue plays through — explicit patch, or
    /// the workspace default for audio-producing cues with none assigned.
    /// `None` for cue types with no audio output (Output column stays empty).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub output_patch_name: Option<String>,
    /// For Group cues: their direct children summaries (recursive).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub children: Option<Vec<CueSummary>>,
    /// For Group cues: the playback mode.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub group_mode: Option<GroupMode>,
    /// For Playlist Group cues: whether the playlist loops (wraps last → first).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub playlist_loop: Option<bool>,
    /// For running Sequential Group cues: ID of the currently active child
    /// (running right now or next to fire on GO after a DoNotContinue pause).
    /// `None` for Simultaneous groups and non-Group cues.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub active_child_id: Option<String>,
}

/// Returns `true` when a media cue's file was assigned but is missing from disk.
fn check_broken(cue: &dyn Cue, workspace_dir: Option<&std::path::Path>) -> bool {
    match cue.cue_type() {
        CueType::Audio | CueType::Video | CueType::Image | CueType::MidiFile => {
            match cue.media_file_path() {
                None => false,
                Some(p) if p.as_os_str().is_empty() => false,
                Some(p) => {
                    if p.is_absolute() {
                        !p.exists()
                    } else {
                        workspace_dir.map(|d| !d.join(p).exists()).unwrap_or(true)
                    }
                }
            }
        }
        _ => false,
    }
}

/// Returns a warning message for non-critical problems, or `None` if the cue is healthy.
fn check_warning(cue: &dyn Cue) -> Option<String> {
    match cue.cue_type() {
        CueType::Audio | CueType::Video | CueType::Image | CueType::MidiFile => {
            match cue.media_file_path() {
                None => Some("No file assigned".to_string()),
                Some(p) if p.as_os_str().is_empty() => Some("No file assigned".to_string()),
                _ => None,
            }
        }
        CueType::Wait => {
            if cue.duration() == Some(std::time::Duration::ZERO) {
                Some("Duration is zero".to_string())
            } else {
                None
            }
        }
        CueType::Group => {
            if cue.child_cues().map(|c| c.is_empty()).unwrap_or(false) {
                Some("Group is empty".to_string())
            } else {
                None
            }
        }
        _ => None,
    }
}

/// Resolution table for the Output column: the workspace patch list plus the
/// default patch id, borrowed for the duration of one summary pass.
struct PatchTable<'a> {
    patches: &'a [crate::engine::device_manager::OutputPatch],
    default_id: Option<Uuid>,
}

impl PatchTable<'_> {
    /// The patch name a cue plays through, per the Output-column rules.
    fn name_for(&self, cue: &dyn Cue) -> Option<String> {
        let name_of = |id: Uuid| {
            self.patches
                .iter()
                .find(|p| p.id == id)
                .map(|p| p.name.clone())
                .unwrap_or_else(|| "(missing)".to_string())
        };
        match cue.output_patch_id() {
            Some(id) => Some(name_of(id)),
            // No explicit patch: audio-producing cues use the default patch.
            None => match cue.cue_type() {
                CueType::Audio | CueType::Video | CueType::Mic => {
                    self.default_id.map(name_of)
                }
                _ => None,
            },
        }
    }
}

fn summarise(cue: &dyn Cue, workspace_dir: Option<&std::path::Path>, patches: &PatchTable) -> CueSummary {
    let warning_message = check_warning(cue);
    CueSummary {
        output_patch_id: cue.output_patch_id().map(|id| id.to_string()),
        output_patch_name: patches.name_for(cue),
        id: cue.id().to_string(),
        cue_type: cue.cue_type(),
        name: cue.name().to_string(),
        number: cue.number().map(|s| s.to_string()),
        notes: cue.notes().to_string(),
        state: cue.state(),
        continue_mode: cue.continue_mode(),
        color: cue.color(),
        pre_wait_ms: cue.pre_wait().as_millis() as u64,
        post_wait_ms: cue.post_wait().as_millis() as u64,
        duration_ms: cue.duration().map(|d| d.as_millis() as u64),
        file_path: cue.media_file_path().map(|p| p.to_string_lossy().into_owned()),
        memo_text: cue.memo_text().map(str::to_string),
        is_loading: false,
        is_disabled: cue.is_disabled(),
        is_broken: check_broken(cue, workspace_dir),
        is_warning: warning_message.is_some(),
        seekable: cue.supports_seek(),
        warning_message,
        file_duration_ms: cue.file_duration().map(|d| d.as_millis() as u64),
        clip_duration_ms: cue.clip_duration().map(|d| d.as_millis() as u64),
        start_time_ms: cue.start_time().map(|d| d.as_millis() as u64),
        playhead_time_ms: cue.playhead_time().map(|d| d.as_millis() as u64),
        children: cue.child_cues().map(|ch| {
            ch.iter().map(|c| summarise(c.as_ref(), workspace_dir, patches)).collect()
        }),
        group_mode: cue.group_mode(),
        playlist_loop: cue.playlist_loop(),
        active_child_id: cue.active_child_id().map(|id| id.to_string()),
    }
}

// ---------------------------------------------------------------------------
// Commands
// ---------------------------------------------------------------------------

/// Return a compact summary of every cue in the active cue list.
pub fn list_active_cues_internal(state: &AppState) -> Result<Vec<CueSummary>, String> {
    let ws = state.workspace.lock().map_err(|e| e.to_string())?;
    let loading = state.loading_cues.lock().map_err(|e| e.to_string())?;
    let cue_list = ws.active_cue_list().ok_or("No active cue list")?;
    let ws_dir = ws.file_path.as_ref().and_then(|p| p.parent()).map(|p| p.to_owned());
    let ws_dir_ref = ws_dir.as_deref();
    let patch_table = PatchTable {
        patches: &ws.output_patches,
        default_id: ws.default_output_patch_id,
    };

    let summaries: Vec<CueSummary> = cue_list
        .cues
        .iter()
        .map(|c| {
            let mut s = summarise(c.as_ref(), ws_dir_ref, &patch_table);
            s.is_loading = loading.contains(&c.id());
            s
        })
        .collect();

    Ok(summaries)
}

#[tauri::command]
pub fn get_all_cues(state: State<'_, AppState>) -> Result<Vec<CueSummary>, String> {
    list_active_cues_internal(&state)
}

/// Return the full serialised JSON for a single cue.
#[tauri::command]
pub fn get_cue(cue_id: String, state: State<'_, AppState>) -> Result<serde_json::Value, String> {
    let id: Uuid = cue_id.parse().map_err(|e: uuid::Error| e.to_string())?;
    let ws = state.workspace.lock().map_err(|e| e.to_string())?;
    let cue_list = ws.active_cue_list().ok_or("No active cue list")?;
    let cue = cue_list.get_recursive(&id).ok_or("Cue not found")?;
    Ok(cue.serialize())
}

/// Add a new cue of the given type at the given position (index).
/// Pass `position = -1` to append at the end.
#[tauri::command]
pub fn add_cue(
    cue_type: CueType,
    position: i64,
    state: State<'_, AppState>,
    app_handle: tauri::AppHandle,
) -> Result<String, String> {
    super::undo_cmds::push_current_snapshot(&state)?;
    let registry = state.registry.lock().map_err(|e| e.to_string())?;
    let cue = registry.create(&cue_type).map_err(|e| e.to_string())?;
    let id = cue.id().to_string();
    drop(registry);

    let mut cue = cue;
    let mut ws = state.workspace.lock().map_err(|e| e.to_string())?;
    ws.mark_modified();
    let cue_list = ws.active_cue_list_mut().ok_or("No active cue list")?;

    // With auto-renumber off, push/insert won't number the new cue — assign the
    // next free number so it isn't blank (auto-renumber on: the resequence does it).
    if !cue_list.auto_renumber {
        cue.set_number(Some(cue_list.next_available_number()));
    }

    if position < 0 || position as usize >= cue_list.cues.len() {
        cue_list.push(cue);
    } else {
        cue_list.insert(position as usize, cue);
    }

    let _ = app_handle.emit("workspace-modified", serde_json::json!({}));
    Ok(id)
}

/// Remove a cue by ID.
#[tauri::command]
pub fn remove_cue(
    cue_id: String,
    state: State<'_, AppState>,
    app_handle: tauri::AppHandle,
) -> Result<(), String> {
    super::undo_cmds::push_current_snapshot(&state)?;
    let id: Uuid = cue_id.parse().map_err(|e: uuid::Error| e.to_string())?;
    let mut removed_ids = Vec::new();
    {
        let mut ws = state.workspace.lock().map_err(|e| e.to_string())?;
        ws.mark_modified();
        let stop_fade_ms = ws.preferences.audio.default_fade_out_ms;
        let cue_list = ws.active_cue_list_mut().ok_or("No active cue list")?;
        // Removing the Cue object does not stop its engine voice — it would
        // otherwise keep playing, orphaned, with no cue row left to reach it.
        if let Some(cue) = cue_list.get_mut_recursive(&id) {
            collect_cue_ids_recursive(cue, &mut removed_ids);
            stop_if_live(cue, &state, stop_fade_ms);
        } else {
            removed_ids.push(id);
        }
        cue_list.remove_anywhere(&id).map_err(|e| e.to_string())?;
    }
    if cleanup_removed_cues(&removed_ids, &state.loading_cues) {
        let _ = app_handle.emit("health-changed", ());
    }
    let _ = app_handle.emit("workspace-modified", serde_json::json!({}));
    Ok(())
}

/// Move a cue to a new position.
#[tauri::command]
pub fn move_cue(
    cue_id: String,
    new_position: usize,
    state: State<'_, AppState>,
    app_handle: tauri::AppHandle,
) -> Result<(), String> {
    super::undo_cmds::push_current_snapshot(&state)?;
    let id: Uuid = cue_id.parse().map_err(|e: uuid::Error| e.to_string())?;
    let mut ws = state.workspace.lock().map_err(|e| e.to_string())?;
    ws.mark_modified();
    let cue_list = ws.active_cue_list_mut().ok_or("No active cue list")?;
    cue_list.move_cue(&id, new_position).map_err(|e| e.to_string())?;
    let _ = app_handle.emit("workspace-modified", serde_json::json!({}));
    Ok(())
}

/// Remove multiple cues in one atomic operation.
#[tauri::command]
pub fn remove_cues(
    ids: Vec<String>,
    state: State<'_, AppState>,
    app_handle: tauri::AppHandle,
) -> Result<(), String> {
    super::undo_cmds::push_current_snapshot(&state)?;
    let ids: Vec<Uuid> = ids
        .iter()
        .map(|s| s.parse::<Uuid>().map_err(|e| e.to_string()))
        .collect::<Result<_, _>>()?;
    let mut removed_ids = Vec::new();
    {
        let mut ws = state.workspace.lock().map_err(|e| e.to_string())?;
        ws.mark_modified();
        let stop_fade_ms = ws.preferences.audio.default_fade_out_ms;
        let cue_list = ws.active_cue_list_mut().ok_or("No active cue list")?;
        // See remove_cue: stop each target before it is removed so no engine
        // voice is left orphaned and playing.
        for id in &ids {
            if let Some(cue) = cue_list.get_mut_recursive(id) {
                collect_cue_ids_recursive(cue, &mut removed_ids);
                stop_if_live(cue, &state, stop_fade_ms);
            } else {
                removed_ids.push(*id);
            }
        }
        cue_list.remove_many_anywhere(&ids).map_err(|e| e.to_string())?;
    }
    if cleanup_removed_cues(&removed_ids, &state.loading_cues) {
        let _ = app_handle.emit("health-changed", ());
    }
    let _ = app_handle.emit("workspace-modified", serde_json::json!({}));
    Ok(())
}

/// Move a group of cues immediately before `before_id`, or to the end if `None`.
#[tauri::command]
pub fn move_cues(
    ids: Vec<String>,
    before_id: Option<String>,
    state: State<'_, AppState>,
    app_handle: tauri::AppHandle,
) -> Result<(), String> {
    super::undo_cmds::push_current_snapshot(&state)?;
    let ids: Vec<Uuid> = ids
        .iter()
        .map(|s| s.parse::<Uuid>().map_err(|e| e.to_string()))
        .collect::<Result<_, _>>()?;
    let before_id: Option<Uuid> = before_id
        .as_deref()
        .map(|s| s.parse::<Uuid>().map_err(|e| e.to_string()))
        .transpose()?;
    let mut ws = state.workspace.lock().map_err(|e| e.to_string())?;
    ws.mark_modified();
    let cue_list = ws.active_cue_list_mut().ok_or("No active cue list")?;
    cue_list.move_before(&ids, before_id).map_err(|e| e.to_string())?;
    let _ = app_handle.emit("workspace-modified", serde_json::json!({}));
    Ok(())
}

/// Explicitly resequence every cue number in the active list (1, 2, 3…; nested
/// 3.1…). This is the on-demand "Renumber All Cues" action; it runs regardless
/// of the auto-renumber preference and is undoable.
#[tauri::command]
pub fn renumber_cues(
    state: State<'_, AppState>,
    app_handle: tauri::AppHandle,
) -> Result<(), String> {
    super::undo_cmds::push_current_snapshot(&state)?;
    let mut ws = state.workspace.lock().map_err(|e| e.to_string())?;
    ws.mark_modified();
    let cue_list = ws.active_cue_list_mut().ok_or("No active cue list")?;
    cue_list.renumber_all();
    let _ = app_handle.emit("workspace-modified", serde_json::json!({}));
    Ok(())
}

/// Resequence only the selected cues, starting at `start` and stepping by
/// `increment` (QLab's "Renumber Selected Cues").  Surrounding cues keep
/// their numbers.
#[tauri::command]
pub fn renumber_selected_cues(
    ids: Vec<String>,
    start: f64,
    increment: f64,
    state: State<'_, AppState>,
    app_handle: tauri::AppHandle,
) -> Result<(), String> {
    let parsed: Vec<Uuid> = ids
        .iter()
        .map(|s| s.parse::<Uuid>().map_err(|e| e.to_string()))
        .collect::<Result<_, _>>()?;
    if parsed.is_empty() {
        return Ok(());
    }
    super::undo_cmds::push_current_snapshot(&state)?;
    let mut ws = state.workspace.lock().map_err(|e| e.to_string())?;
    ws.mark_modified();
    let cue_list = ws.active_cue_list_mut().ok_or("No active cue list")?;
    cue_list.renumber_selected(&parsed, start, increment);
    let _ = app_handle.emit("workspace-modified", serde_json::json!({}));
    Ok(())
}

/// Clear every cue number in the active list.
#[tauri::command]
pub fn clear_cue_numbers(
    state: State<'_, AppState>,
    app_handle: tauri::AppHandle,
) -> Result<(), String> {
    super::undo_cmds::push_current_snapshot(&state)?;
    let mut ws = state.workspace.lock().map_err(|e| e.to_string())?;
    ws.mark_modified();
    let cue_list = ws.active_cue_list_mut().ok_or("No active cue list")?;
    cue_list.clear_all_numbers();
    let _ = app_handle.emit("workspace-modified", serde_json::json!({}));
    Ok(())
}

/// Duplicate a cue (creates a copy with a new ID, inserted immediately after).
#[tauri::command]
pub fn duplicate_cue(
    cue_id: String,
    state: State<'_, AppState>,
    app_handle: tauri::AppHandle,
) -> Result<String, String> {
    super::undo_cmds::push_current_snapshot(&state)?;
    let id: Uuid = cue_id.parse().map_err(|e: uuid::Error| e.to_string())?;
    let mut ws = state.workspace.lock().map_err(|e| e.to_string())?;
    let registry = state.registry.lock().map_err(|e| e.to_string())?;

    let (json, source_audio, new_to_old) = {
        let cue_list = ws.active_cue_list().ok_or("No active cue list")?;
        let cue = cue_list.get_recursive(&id).ok_or("Cue not found")?;
        let mut j = cue.serialize();
        // Fresh ids for the copy and (for a Group) every child.  The decoded
        // audio travels with it so the copy is playable immediately, without a
        // background re-decode.
        let new_to_old = assign_fresh_ids(&mut j);
        (j, collect_decoded_audio(cue), new_to_old)
    };

    let mut new_cue = registry.from_json(json).map_err(|e| e.to_string())?;
    apply_decoded_audio_to_copy(new_cue.as_mut(), &source_audio, &new_to_old);
    let new_id = new_cue.id().to_string();
    drop(registry);

    ws.mark_modified();
    let cue_list = ws.active_cue_list_mut().ok_or("No active cue list")?;
    if cue_list.index_of(&id).is_some() {
        cue_list.ensure_unique_number(new_cue.as_mut());
    }
    // Insert the copy right after its source, wherever it lives — so duplicating
    // a cue nested in a group keeps the copy in that same group.
    cue_list
        .insert_after_anywhere(&id, new_cue)
        .map_err(|e| e.to_string())?;

    let _ = app_handle.emit("workspace-modified", serde_json::json!({}));
    Ok(new_id)
}

/// Duplicate multiple cues, inserting each copy immediately after its own
/// source (so a copy of a cue nested in a group stays in that group).
#[tauri::command]
pub fn duplicate_cues(
    ids: Vec<String>,
    state: State<'_, AppState>,
    app_handle: tauri::AppHandle,
) -> Result<Vec<String>, String> {
    if ids.is_empty() {
        return Ok(vec![]);
    }
    super::undo_cmds::push_current_snapshot(&state)?;
    let ids: Vec<Uuid> = ids
        .iter()
        .map(|s| s.parse::<Uuid>().map_err(|e| e.to_string()))
        .collect::<Result<_, _>>()?;

    let mut ws = state.workspace.lock().map_err(|e| e.to_string())?;
    let registry = state.registry.lock().map_err(|e| e.to_string())?;

    // Collect serialised copies (paired with their source ID) and preserved
    // audio for each source cue.  Recursive lookup so group children duplicate.
    let copies = {
        let cue_list = ws.active_cue_list().ok_or("No active cue list")?;
        ids.iter()
            .map(|id| {
                let cue = cue_list.get_recursive(id).ok_or_else(|| format!("Cue {id:?} not found"))?;
                let mut j = cue.serialize();
                let new_to_old = assign_fresh_ids(&mut j);
                Ok((*id, j, collect_decoded_audio(cue), new_to_old))
            })
            .collect::<Result<Vec<_>, String>>()?
    };

    ws.mark_modified();
    let cue_list = ws.active_cue_list_mut().ok_or("No active cue list")?;
    let mut new_ids = Vec::with_capacity(copies.len());
    for (src_id, json, source_audio, new_to_old) in copies {
        let mut new_cue = registry.from_json(json).map_err(|e| e.to_string())?;
        apply_decoded_audio_to_copy(new_cue.as_mut(), &source_audio, &new_to_old);
        if cue_list.index_of(&src_id).is_some() {
            cue_list.ensure_unique_number(new_cue.as_mut());
        }
        new_ids.push(new_cue.id().to_string());
        cue_list
            .insert_after_anywhere(&src_id, new_cue)
            .map_err(|e| e.to_string())?;
    }
    drop(registry);
    let _ = app_handle.emit("workspace-modified", serde_json::json!({}));
    Ok(new_ids)
}

/// Update cue properties from a partial JSON object.
///
/// All fields present in `properties` are merged into the cue's serialised
/// form and the cue is rebuilt via the [`CueRegistry`].  This correctly
/// handles both generic trait fields (name, number, …) and type-specific
/// fields (volume_db, pan, fade_in_ms, …) without any unsafe downcasting.
#[tauri::command]
pub fn update_cue(
    cue_id: String,
    properties: serde_json::Value,
    state: State<'_, AppState>,
    app_handle: tauri::AppHandle,
) -> Result<(), String> {
    super::undo_cmds::push_current_snapshot(&state)?;
    let id: Uuid = cue_id.parse().map_err(|e: uuid::Error| e.to_string())?;

    // Lock order: registry first, then workspace (matches duplicate_cue).
    let registry = state.registry.lock().map_err(|e| e.to_string())?;
    let mut ws = state.workspace.lock().map_err(|e| e.to_string())?;
    ws.mark_modified();
    apply_cue_properties(&state, &registry, &mut ws, id, &properties, MergePolicy::AllKeys)?;

    let _ = app_handle.emit("workspace-modified", serde_json::json!({}));
    Ok(())
}

/// Which keys of a property patch [`apply_cue_properties`] may write.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MergePolicy {
    /// Every key is merged — the inspector knows the cue it edits.
    AllKeys,
    /// Only keys the cue already serialises are merged, so one patch can be
    /// sent to a mixed selection and land only where it means something.
    KnownKeysOnly,
}

/// Merge `properties` into a cue's serialised form under `policy`.
///
/// Returns `true` when at least one key was written.
pub fn merge_properties(
    target: &mut serde_json::Value,
    properties: &serde_json::Value,
    policy: MergePolicy,
) -> bool {
    let (Some(target), Some(source)) = (target.as_object_mut(), properties.as_object()) else {
        return false;
    };
    let mut merged = false;
    for (key, value) in source {
        if policy == MergePolicy::KnownKeysOnly && !target.contains_key(key) {
            continue;
        }
        target.insert(key.clone(), value.clone());
        merged = true;
    }
    merged
}

/// Merge `properties` into one cue and rebuild it through the registry,
/// pushing level, geometry and compositing edits to its playing voice.
///
/// The caller holds both locks and has already pushed the undo snapshot.
/// Returns `false` when `policy` left nothing to write (the cue is untouched).
pub(crate) fn apply_cue_properties(
    state: &AppState,
    registry: &crate::cue::registry::CueRegistry,
    ws: &mut crate::show::workspace::Workspace,
    id: Uuid,
    properties: &serde_json::Value,
    policy: MergePolicy,
) -> Result<bool, String> {
    apply_cue_properties_with_engines(
        &state.audio_engine,
        state.output_engine.as_ref(),
        registry,
        ws,
        id,
        properties,
        policy,
    )
}

/// Core property-merge and live-engine-push helper, shared by Tauri commands
/// and the local MCP/HTTP server.
pub(crate) fn apply_cue_properties_with_engines(
    audio_engine: &crate::engine::AudioEngine,
    output_engine: &dyn crate::engine::engine_traits::OutputEngineApi,
    registry: &crate::cue::registry::CueRegistry,
    ws: &mut crate::show::workspace::Workspace,
    id: Uuid,
    properties: &serde_json::Value,
    policy: MergePolicy,
) -> Result<bool, String> {
    // Snapshot the patch table before borrowing the cue list: a live matrix
    // edit needs the same channel mapping the GO path used.
    let patch_channels_by_id: Vec<(Uuid, Vec<u16>)> = ws
        .output_patches
        .iter()
        .map(|p| (p.id, p.channels.clone()))
        .collect();
    let default_patch_id = ws.default_output_patch_id;
    let cue_list = ws.active_cue_list_mut().ok_or("No active cue list")?;

    // Serialise → merge → rebuild, working recursively so child cues inside
    // groups can also be updated from the inspector.
    let (json, preserved_audio, runtime) = {
        let cue = cue_list
            .get_mut_recursive(&id)
            .ok_or("Cue not found")?;
        let mut json = cue.serialize();
        let old_file_path = json.get("file_path").and_then(|v| v.as_str()).map(|s| s.to_string());

        let merged = merge_properties(&mut json, properties, policy);
        if !merged && policy == MergePolicy::KnownKeysOnly {
            return Ok(false);
        }

        // If start_time_ms or end_time_ms was updated without an explicit
        // playhead_time_ms in the same patch, reset any custom standby playhead
        // back to the new start marker (or clamp it into [start, end)).
        if let Some(props_obj) = properties.as_object() {
            let start_edited = props_obj.contains_key("start_time_ms");
            let end_edited = props_obj.contains_key("end_time_ms");
            let ph_edited = props_obj.contains_key("playhead_time_ms");
            if (start_edited || end_edited) && !ph_edited {
                if let Some(obj) = json.as_object_mut() {
                    if start_edited {
                        obj.insert("playhead_time_ms".to_string(), serde_json::Value::Null);
                    } else if let Some(ph_ms) = obj.get("playhead_time_ms").and_then(|v| v.as_u64()) {
                        let s_ms = obj.get("start_time_ms").and_then(|v| v.as_u64()).unwrap_or(0);
                        let e_ms = obj.get("end_time_ms").and_then(|v| v.as_u64()).unwrap_or(u64::MAX);
                        if ph_ms < s_ms || ph_ms >= e_ms {
                            obj.insert("playhead_time_ms".to_string(), serde_json::Value::Null);
                        }
                    }
                }
            }
        }

        let new_file_path = json.get("file_path").and_then(|v| v.as_str()).map(|s| s.to_string());
        let file_unchanged = old_file_path == new_file_path;
        if file_unchanged && matches!(cue.cue_type(), CueType::Audio | CueType::Video) {
            let file_dur_ms = cue.file_duration().map(|d| d.as_millis() as u64);
            let start_edited = properties
                .as_object()
                .is_some_and(|o| o.contains_key("start_time_ms"));
            let end_edited = properties
                .as_object()
                .is_some_and(|o| o.contains_key("end_time_ms"));
            if let Some(obj) = json.as_object_mut() {
                if let Some(fd) = file_dur_ms.filter(|&d| d > 0) {
                    if let Some(end_ms) = obj.get("end_time_ms").and_then(|v| v.as_u64()) {
                        let clamped_end = end_ms.min(fd);
                        obj.insert("end_time_ms".into(), serde_json::json!(clamped_end));
                    }
                    let eff_end = obj.get("end_time_ms").and_then(|v| v.as_u64()).unwrap_or(fd);
                    let eff_start = obj.get("start_time_ms").and_then(|v| v.as_u64()).unwrap_or(0);
                    if (start_edited || end_edited) && eff_start >= eff_end {
                        return Err(format!(
                            "Invalid clip range: start_time_ms ({eff_start}ms) must be earlier than end ({eff_end}ms)"
                        ));
                    }
                    if let Some(ph_ms) = obj.get("playhead_time_ms").and_then(|v| v.as_u64()) {
                        let clamped_ph = ph_ms.clamp(eff_start, eff_end);
                        if clamped_ph <= eff_start {
                            obj.insert("playhead_time_ms".into(), serde_json::Value::Null);
                        } else {
                            obj.insert("playhead_time_ms".into(), serde_json::json!(clamped_ph));
                        }
                    }
                } else if let (Some(start_ms), Some(end_ms)) = (
                    obj.get("start_time_ms").and_then(|v| v.as_u64()),
                    obj.get("end_time_ms").and_then(|v| v.as_u64()),
                ) {
                    if (start_edited || end_edited) && start_ms >= end_ms {
                        return Err(format!(
                            "Invalid clip range: start_time_ms ({start_ms}ms) must be earlier than end_time_ms ({end_ms}ms)"
                        ));
                    }
                }
            }
        }
        let mut preserved_audio = collect_decoded_audio(cue);
        if !file_unchanged {
            preserved_audio.remove(&id);
        }
        let runtime = cue.runtime_state();
        (json, preserved_audio, runtime)
    };

    let mut new_cue = registry.from_json(json).map_err(|e| e.to_string())?;
    apply_decoded_audio(new_cue.as_mut(), &preserved_audio);
    new_cue.restore_runtime_state(runtime);
    // Only now that the rebuild succeeded may the old instance give up what
    // its run still needs (a Fade's targets and crossfade).
    if let Some(extra) = cue_list.get_mut_recursive(&id).and_then(|old| old.take_runtime_extra()) {
        new_cue.restore_runtime_extra(extra);
    }
    // Push live level/pan changes to the cue's currently-playing voice so an
    // inspector edit (volume, pan) takes effect immediately without restarting.
    let live = new_cue.live_audio_params();
    // Matrix columns address the cue's Output Patch, so they need the same
    // channel list the GO path used.
    let live_patch_channels: Vec<u16> = new_cue
        .output_patch_id()
        .or(default_patch_id)
        .and_then(|id| patch_channels_by_id.iter().find(|(pid, _)| *pid == id))
        .map(|(_, channels)| channels.clone())
        .unwrap_or_default();
    // Geometry + compositing edits apply live too, when this cue is currently
    // on the output window.
    let live_visual = new_cue
        .playing_voice_id()
        .filter(|voice_id| output_engine.is_current_voice(*voice_id))
        .map(|voice_id| (voice_id, new_cue.visual_geometry(), new_cue.layer_style()));
    let trim_changed = properties.as_object().is_some_and(|o| {
        o.contains_key("start_time_ms")
            || o.contains_key("end_time_ms")
            || o.contains_key("loop_count")
            || o.contains_key("rate")
    });
    let live_trim_spec = if trim_changed {
        new_cue.extract_decoded_audio().map(|(_, _, sr, _)| {
            let j = new_cue.serialize();
            let start_ms = j.get("start_time_ms").and_then(|v| v.as_u64()).unwrap_or(0);
            let end_ms = j.get("end_time_ms").and_then(|v| v.as_u64());
            let loop_count = j.get("loop_count").and_then(|v| v.as_u64()).unwrap_or(0) as u32;
            let rate = j.get("rate").and_then(|v| v.as_f64()).unwrap_or(1.0) as f32;
            let start_frame = (start_ms as f64 / 1000.0 * sr as f64) as u64;
            let end_frame = end_ms.map(|e| (e as f64 / 1000.0 * sr as f64) as u64);
            (start_frame, end_frame, loop_count, rate)
        })
    } else {
        None
    };
    cue_list.replace_cue_recursive(&id, new_cue);
    if let Some(p) = live {
        // A Video Cue reports its *visual* voice; the sound lives on the
        // paired audio voice. Sending the visual id straight to the
        // AudioEngine matched nothing, which is why volume edits on a playing
        // Video Cue used to do nothing at all.
        let audio_voice = output_engine
            .video_audio_voice(p.voice_id)
            .unwrap_or(p.voice_id);
        let _ = audio_engine.set_voice_gain(audio_voice, p.gain);
        let _ = audio_engine.set_voice_pan(audio_voice, p.pan);
        let matrix = p
            .level_matrix
            .as_ref()
            .and_then(|spec| crate::cue::audio_cue::build_level_matrix(spec, &live_patch_channels));
        let _ = audio_engine
            .set_voice_level_matrix(audio_voice, matrix.as_ref());
        if let Some((_start_frame, end_frame, loop_count, rate)) = live_trim_spec {
            // Keep the currently playing pass anchored to its active start frame so
            // editing Start Time mid-playback takes effect on the next GO instead of
            // causing an audible skip on air; end_time_ms, loop_count, and rate apply live.
            let live_start_frame = audio_engine.voice_start_frame(audio_voice).unwrap_or(0);
            let _ = audio_engine
                .set_voice_trim(audio_voice, live_start_frame, end_frame, loop_count, rate);
        }
    }
    if let Some((voice_id, geometry, layer_style)) = live_visual {
        if let Some(geometry) = geometry {
            output_engine.apply_geometry(voice_id, &geometry);
        }
        if let Some(style) = layer_style {
            output_engine.set_layer_props(voice_id, &style);
        }
    }
    Ok(true)
}

/// Set the Playhead to a specific cue.
#[tauri::command]
pub fn set_playhead(
    cue_id: Option<String>,
    state: State<'_, AppState>,
    app_handle: tauri::AppHandle,
) -> Result<(), String> {
    let id: Option<Uuid> = cue_id
        .as_deref()
        .map(|s| s.parse::<Uuid>().map_err(|e| e.to_string()))
        .transpose()?;

    let mut ws = state.workspace.lock().map_err(|e| e.to_string())?;
    let cue_list = ws.active_cue_list_mut().ok_or("No active cue list")?;
    cue_list.set_playhead(id).map_err(|e| e.to_string())?;
    // The resulting outer Playhead may differ from `id` (a group child parks the
    // Playhead on its ancestor group), so emit the actual outer Playhead.
    let outer_playhead = cue_list.playhead_cue_id;

    let _ = app_handle.emit(
        "playhead-moved",
        serde_json::json!({ "cue_id": outer_playhead.map(|u| u.to_string()) }),
    );
    // Only when the target was a nested cue (resolved to a different outer
    // Playhead) refresh cues so the group's inner playhead (active_child_id)
    // updates — top-level clicks don't need the extra round-trip.
    if id != outer_playhead {
        let _ = app_handle.emit("cue-list-refresh", serde_json::json!({}));
    }
    Ok(())
}

/// Return the current Playhead cue ID (or null).
#[tauri::command]
pub fn get_playhead(state: State<'_, AppState>) -> Result<Option<String>, String> {
    let ws = state.workspace.lock().map_err(|e| e.to_string())?;
    let cue_list = ws.active_cue_list().ok_or("No active cue list")?;
    Ok(cue_list.playhead_cue_id.map(|u| u.to_string()))
}

// ---------------------------------------------------------------------------
// Waveform
// ---------------------------------------------------------------------------

/// Downsampled peak data returned by [`get_waveform_peaks`].
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WaveformData {
    /// Peak values (0.0 – 1.0), one per bin.
    pub peaks: Vec<f32>,
    /// RMS values (0.0 – 1.0), one per bin — the "body" of the sound, drawn
    /// inside the peak envelope for a two-tone DAW-style waveform.
    pub rms: Vec<f32>,
    /// Full file duration in seconds (ignoring start/end markers).
    pub file_duration_s: f64,
}

/// Downsample interleaved samples into per-bin peak + RMS values.
fn compute_waveform_bins(samples: &[f32], channels: usize, bins: usize) -> (Vec<f32>, Vec<f32>) {
    let total_frames = samples.len().checked_div(channels.max(1)).unwrap_or(0);
    if bins == 0 || total_frames == 0 {
        return (vec![], vec![]);
    }
    let mut peaks = Vec::with_capacity(bins);
    let mut rms = Vec::with_capacity(bins);
    for i in 0..bins {
        let start = (i * total_frames) / bins;
        let end = (((i + 1) * total_frames) / bins).max(start + 1).min(total_frames);
        let mut peak = 0.0f32;
        let mut sum_sq = 0.0f64;
        let mut count = 0usize;
        for frame in start..end {
            for ch in 0..channels {
                let v = samples[frame * channels + ch];
                let a = v.abs();
                if a > peak {
                    peak = a;
                }
                sum_sq += (v as f64) * (v as f64);
                count += 1;
            }
        }
        peaks.push(peak);
        rms.push(if count > 0 { (sum_sq / count as f64).sqrt() as f32 } else { 0.0 });
    }
    (peaks, rms)
}

/// Return waveform peak data for an audio cue.
///
/// `bins` controls the number of columns (typically 400–800 for UI use).
/// Returns an error if the cue has not been decoded yet.
#[tauri::command]
pub fn get_waveform_peaks(
    cue_id: String,
    bins: usize,
    state: State<'_, AppState>,
) -> Result<WaveformData, String> {
    let id: Uuid = cue_id.parse().map_err(|e: uuid::Error| e.to_string())?;

    // Hold the workspace lock only long enough to clone the decoded audio Arc.
    // Peak computation can be expensive (large files) so we do it AFTER releasing
    // the lock so concurrent GO commands are never blocked.
    let (samples, channels, _sample_rate, file_duration) = {
        let ws = state.workspace.lock().map_err(|e| e.to_string())?;
        let cue_list = ws.active_cue_list().ok_or("No active cue list")?;
        let cue = cue_list.get_recursive(&id).ok_or("Cue not found")?;
        cue.extract_decoded_audio()
            .ok_or("Audio not loaded yet — assign a file first")?
        // workspace lock dropped here
    };

    // Compute peaks + RMS outside the lock.
    let (peaks, rms) = compute_waveform_bins(&samples, channels as usize, bins);

    Ok(WaveformData {
        peaks,
        rms,
        file_duration_s: file_duration.as_secs_f64(),
    })
}

/// Push a level change straight to a playing cue's voice, **without** touching
/// the workspace or the undo stack.
///
/// This is the drag path: an inspector slider calls it continuously while it
/// moves, then persists once on release via `update_cue`. Routing every drag
/// step through `update_cue` instead would re-serialise the cue and push an
/// undo snapshot per pixel.
///
/// A no-op when the cue is not playing.
#[tauri::command]
pub fn set_live_level(
    cue_id: String,
    volume_db: f64,
    pan: f32,
    state: State<'_, AppState>,
) -> Result<(), String> {
    let id: Uuid = cue_id.parse().map_err(|e: uuid::Error| e.to_string())?;
    let ws = state.workspace.lock().map_err(|e| e.to_string())?;
    let Some(cue_list) = ws.active_cue_list() else { return Ok(()) };
    let Some(cue) = cue_list.get_recursive(&id) else { return Ok(()) };
    let Some(params) = cue.live_audio_params() else { return Ok(()) };

    // A Video Cue reports its visual voice; the sound is on the paired one.
    let voice = state
        .output_engine
        .video_audio_voice(params.voice_id)
        .unwrap_or(params.voice_id);
    let _ = state
        .audio_engine
        .set_voice_gain(voice, crate::cue::types::db_to_linear(volume_db) as f32);
    let _ = state.audio_engine.set_voice_pan(voice, pan);
    Ok(())
}

/// Push one crosspoint of a playing cue's level matrix, live and without an
/// undo snapshot — the matrix-grid equivalent of [`set_live_level`].
///
/// Sends a single cell rather than the whole matrix: dragging one cell would
/// otherwise flood the real-time ring buffer with 32 commands per step.
#[tauri::command]
pub fn set_live_crosspoint(
    cue_id: String,
    input: u8,
    output: u8,
    gain_db: f64,
    state: State<'_, AppState>,
) -> Result<(), String> {
    let id: Uuid = cue_id.parse().map_err(|e: uuid::Error| e.to_string())?;
    let ws = state.workspace.lock().map_err(|e| e.to_string())?;
    let Some(cue_list) = ws.active_cue_list() else { return Ok(()) };
    let Some(cue) = cue_list.get_recursive(&id) else { return Ok(()) };
    let Some(params) = cue.live_audio_params() else { return Ok(()) };

    // Resolve the column onto the patch channel, exactly as the GO path does.
    let patch_channels: Vec<u16> = cue
        .output_patch_id()
        .or(ws.default_output_patch_id)
        .and_then(|pid| ws.output_patches.iter().find(|p| p.id == pid))
        .map(|p| p.channels.clone())
        .unwrap_or_default();
    let device = patch_channels
        .get(output as usize)
        .map(|&c| c as u8)
        .unwrap_or(output);

    let voice = state
        .output_engine
        .video_audio_voice(params.voice_id)
        .unwrap_or(params.voice_id);
    state
        .audio_engine
        .set_voice_crosspoint(voice, input, device, crate::cue::types::db_to_linear(gain_db) as f32)
        .map_err(|e| e.to_string())
}

/// Compute the `volume_db` that normalises this audio cue's peak to 0 dBFS.
///
/// Reads the already-decoded samples (non-destructively via `Arc::clone`),
/// finds the absolute peak, and returns `20 × log10(1 / peak)` — the gain
/// the fader must be set to so the loudest sample plays at exactly 0 dBFS.
///
/// Errors if the audio has not been decoded yet or if the file is silent.
#[tauri::command]
pub fn get_normalize_db(
    cue_id: String,
    state: State<'_, AppState>,
) -> Result<f64, String> {
    let id: Uuid = cue_id.parse().map_err(|e: uuid::Error| e.to_string())?;

    let samples = {
        let ws = state.workspace.lock().map_err(|e| e.to_string())?;
        let cue_list = ws.active_cue_list().ok_or("No active cue list")?;
        let cue = cue_list.get_recursive(&id).ok_or("Cue not found")?;
        cue.extract_decoded_audio()
            .ok_or("Audio not loaded yet — open the file first")?
            .0
        // workspace lock released here
    };

    let peak: f32 = samples.iter().map(|s| s.abs()).fold(0.0_f32, f32::max);

    if peak < 1e-6 {
        return Err("File is silent — cannot normalize".into());
    }

    let normalize_db = (1.0_f64 / peak as f64).log10() * 20.0;
    Ok(normalize_db.clamp(-60.0, 12.0))
}

/// Stop `cue` first when it is currently running or paused.
///
/// The file setters replace the cue object wholesale (serialise → rebuild), so
/// a live cue would otherwise lose its `active_voice_id` and its engine voice
/// would keep playing with no owner — unreachable by Stop or even Hard Stop
/// (the rebuilt cue reports Standby, so the transport skips it).  Uses the
/// soft stop so the operator hears the normal fade-out; the engine completes
/// the fade autonomously after the cue object is replaced.
pub(crate) fn stop_if_live(cue: &mut dyn Cue, state: &AppState, stop_fade_ms: u32) {
    if cue.is_running() || cue.is_paused() {
        let context = super::transport_cmds::make_context(state, stop_fade_ms);
        let _ = cue.stop(&context);
    }
}

/// Swap `file_path` into a serialized cue and, when the path actually
/// changed, reset the clip window — start/end times and slice markers
/// describe positions in the *old* media and break playback on a shorter
/// file (start time past EOF = silent audio; ab-loop segments past the end
/// = video looping with Loop unchecked).  The cached duration is cleared
/// too so a stale length never outlives the file it measured.
pub(crate) fn set_file_path_resetting_clip(json: &mut serde_json::Value, file_path: &str) {
    let Some(obj) = json.as_object_mut() else { return };
    let changed = obj.get("file_path").and_then(|v| v.as_str()) != Some(file_path);
    obj.insert("file_path".to_string(), serde_json::json!(file_path));
    if changed {
        obj.insert("start_time_ms".to_string(), serde_json::Value::Null);
        obj.insert("end_time_ms".to_string(), serde_json::Value::Null);
        obj.insert("playhead_time_ms".to_string(), serde_json::Value::Null);
        obj.insert(
            "slices".to_string(),
            serde_json::json!({ "markers": [], "play_counts": [1] }),
        );
        obj.insert("cached_duration_ms".to_string(), serde_json::Value::Null);
    }
}

// ---------------------------------------------------------------------------
// Bounded background preload pool (set_audio_file)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
enum PreloadEvent {
    WorkspaceModified,
    HealthChanged,
    CueLoadError { cue_id: Uuid, error: String },
}

type PreloadEmitter = Arc<dyn Fn(PreloadEvent) + Send + Sync>;
type DecodeFn = Arc<dyn Fn(&Path) -> Result<(Vec<f32>, u16, u32), String> + Send + Sync>;

struct PreloadWaiter {
    cue_id: Uuid,
    gen: u64,
    workspace: Arc<Mutex<crate::show::Workspace>>,
    loading_cues: Arc<Mutex<std::collections::HashSet<Uuid>>>,
    emitter: PreloadEmitter,
}

struct CachedAudioEntry {
    len: u64,
    modified: Option<std::time::SystemTime>,
    samples: std::sync::Weak<Vec<f32>>,
    channels: u16,
    sample_rate: u32,
    duration: std::time::Duration,
}

#[derive(Default)]
struct PreloadState {
    in_flight: std::collections::HashMap<std::path::PathBuf, Vec<PreloadWaiter>>,
    latest_gen: std::collections::HashMap<Uuid, u64>,
    cache: std::collections::HashMap<std::path::PathBuf, CachedAudioEntry>,
    dirty_emitter: Option<PreloadEmitter>,
    last_workspace_emit: Option<std::time::Instant>,
}

struct PreloadShared {
    state: std::sync::Mutex<PreloadState>,
    coalesce_cv: std::sync::Condvar,
    shutdown: std::sync::atomic::AtomicBool,
}

impl PreloadShared {
    fn is_current(&self, cue_id: Uuid, gen: u64) -> bool {
        self.state
            .lock()
            .map(|s| s.latest_gen.get(&cue_id).copied() == Some(gen))
            .unwrap_or(false)
    }
}

struct PreloadPool {
    tx: Option<crossbeam_channel::Sender<std::path::PathBuf>>,
    shared: Arc<PreloadShared>,
    workers: Vec<std::thread::JoinHandle<()>>,
    coalescer: Option<std::thread::JoinHandle<()>>,
}

static PRELOAD_POOL: std::sync::OnceLock<PreloadPool> = std::sync::OnceLock::new();

fn global_preload_pool() -> &'static PreloadPool {
    PRELOAD_POOL.get_or_init(|| {
        let cpus = std::thread::available_parallelism()
            .map(|n| n.get())
            .unwrap_or(2);
        let workers = cpus.saturating_sub(1).clamp(1, 4);
        PreloadPool::new(
            workers,
            Arc::new(|path| {
                crate::cue::audio_cue::AudioCue::decode_file(path).map_err(|e| e.to_string())
            }),
        )
    })
}

fn tauri_preload_emitter(app_handle: tauri::AppHandle) -> PreloadEmitter {
    Arc::new(move |ev| match ev {
        PreloadEvent::WorkspaceModified => {
            let _ = app_handle.emit("workspace-modified", serde_json::json!({}));
        }
        PreloadEvent::HealthChanged => {
            let _ = app_handle.emit("health-changed", ());
        }
        PreloadEvent::CueLoadError { cue_id, error } => {
            let _ = app_handle.emit(
                "cue-load-error",
                serde_json::json!({
                    "cue_id": cue_id.to_string(),
                    "error": error,
                }),
            );
        }
    })
}

fn file_meta_key(path: &std::path::Path) -> Option<(u64, Option<std::time::SystemTime>)> {
    std::fs::metadata(path)
        .ok()
        .map(|m| (m.len(), m.modified().ok()))
}

struct DecodedAudioPayload {
    samples: Arc<Vec<f32>>,
    channels: u16,
    sample_rate: u32,
    duration: std::time::Duration,
}

fn apply_decoded_to_cue(
    waiter: &PreloadWaiter,
    shared: &PreloadShared,
    file_path: &std::path::Path,
    audio: &DecodedAudioPayload,
) {
    if !shared.is_current(waiter.cue_id, waiter.gen) {
        return;
    }

    if let Ok(mut ws) = waiter.workspace.lock() {
        'store: {
            for cl in ws.cue_lists.iter_mut() {
                if let Some(cue) = cl.get_mut_recursive(&waiter.cue_id) {
                    if super::cue_file_path_still(cue, file_path) {
                        cue.accept_preloaded_audio(
                            Arc::clone(&audio.samples),
                            audio.channels,
                            audio.sample_rate,
                            audio.duration,
                        );
                    }
                    break 'store;
                }
            }
        }
    }

    if !shared.is_current(waiter.cue_id, waiter.gen) {
        return;
    }

    if let Ok(mut loading) = waiter.loading_cues.lock() {
        loading.remove(&waiter.cue_id);
    }

    let prev_seq = crate::health::SEQ.load(Ordering::Relaxed);
    super::clear_decode_failure(waiter.cue_id);
    if crate::health::SEQ.load(Ordering::Relaxed) != prev_seq {
        (waiter.emitter)(PreloadEvent::HealthChanged);
    }
}

fn schedule_workspace_emit(
    shared: &PreloadShared,
    emitter: PreloadEmitter,
    pool_now_idle: bool,
) {
    const COALESCE_INTERVAL: std::time::Duration = std::time::Duration::from_millis(250);
    let emit_now = {
        let Ok(mut state) = shared.state.lock() else {
            return;
        };
        let now = std::time::Instant::now();
        let interval_elapsed = state
            .last_workspace_emit
            .is_none_or(|t| now.duration_since(t) >= COALESCE_INTERVAL);
        if pool_now_idle || interval_elapsed {
            state.last_workspace_emit = Some(now);
            state.dirty_emitter = None;
            true
        } else {
            state.dirty_emitter = Some(emitter.clone());
            shared.coalesce_cv.notify_one();
            false
        }
    };
    if emit_now {
        emitter(PreloadEvent::WorkspaceModified);
    }
}

impl PreloadPool {
    fn new(worker_count: usize, decode_fn: DecodeFn) -> Self {
        let worker_count = worker_count.clamp(1, 4);
        let (tx, rx) = crossbeam_channel::unbounded::<std::path::PathBuf>();
        let shared = Arc::new(PreloadShared {
            state: std::sync::Mutex::new(PreloadState::default()),
            coalesce_cv: std::sync::Condvar::new(),
            shutdown: std::sync::atomic::AtomicBool::new(false),
        });

        let mut workers = Vec::with_capacity(worker_count);
        for _ in 0..worker_count {
            let rx = rx.clone();
            let shared = Arc::clone(&shared);
            let decode_fn = Arc::clone(&decode_fn);
            let handle = std::thread::Builder::new()
                .name("inkue-preload".into())
                .spawn(move || {
                    // Run at below-normal OS priority so decoding never starves the
                    // audio callback thread or causes fan spin-up on the host machine.
                    #[cfg(windows)]
                    // SAFETY: only changes the scheduling priority of this thread.
                    unsafe {
                        use std::os::raw::c_void;
                        extern "system" {
                            fn GetCurrentThread() -> *mut c_void;
                            fn SetThreadPriority(h_thread: *mut c_void, n_priority: i32) -> i32;
                        }
                        SetThreadPriority(GetCurrentThread(), -1); // THREAD_PRIORITY_BELOW_NORMAL
                    }

                    while let Ok(file_path) = rx.recv() {
                        // Skip decoding if all waiters were cancelled or superseded
                        // before this worker picked up the path.
                        let active_check = {
                            let Ok(mut state) = shared.state.lock() else {
                                continue;
                            };
                            let has_current = state
                                .in_flight
                                .get(&file_path)
                                .map(|ws| {
                                    ws.iter().any(|w| {
                                        state.latest_gen.get(&w.cue_id).copied() == Some(w.gen)
                                    })
                                })
                                .unwrap_or(false);
                            if !has_current {
                                let removed = state.in_flight.remove(&file_path);
                                let now_idle = state.in_flight.is_empty();
                                let fallback_em = removed
                                    .and_then(|mut ws| ws.pop().map(|w| w.emitter))
                                    .or_else(|| state.dirty_emitter.take());
                                Err((now_idle, fallback_em))
                            } else {
                                Ok(())
                            }
                        };

                        if let Err((now_idle, fallback_em)) = active_check {
                            if now_idle {
                                if let Some(em) = fallback_em {
                                    schedule_workspace_emit(&shared, em, true);
                                }
                            }
                            continue;
                        }

                        let decoded = (decode_fn)(&file_path);
                        let meta = file_meta_key(&file_path);

                        let (current_waiters, pool_now_idle) = {
                            let Ok(mut state) = shared.state.lock() else {
                                continue;
                            };
                            let waiters = state.in_flight.remove(&file_path).unwrap_or_default();
                            let current: Vec<PreloadWaiter> = waiters
                                .into_iter()
                                .filter(|w| {
                                    state.latest_gen.get(&w.cue_id).copied() == Some(w.gen)
                                })
                                .collect();
                            let pool_now_idle = state.in_flight.is_empty();
                            (current, pool_now_idle)
                        };

                        let last_emitter = current_waiters.last().map(|w| Arc::clone(&w.emitter));

                        match decoded {
                            Ok((samples, channels, sample_rate)) => {
                                let duration = std::time::Duration::from_secs_f64(
                                    samples.len() as f64
                                        / channels.max(1) as f64
                                        / sample_rate.max(1) as f64,
                                );
                                let samples = Arc::new(samples);

                                if let Some((len, modified)) = meta {
                                    if let Ok(mut state) = shared.state.lock() {
                                        state.cache.retain(|_, v| v.samples.strong_count() > 0);
                                        state.cache.insert(
                                            file_path.clone(),
                                            CachedAudioEntry {
                                                len,
                                                modified,
                                                samples: Arc::downgrade(&samples),
                                                channels,
                                                sample_rate,
                                                duration,
                                            },
                                        );
                                    }
                                }

                                let audio = DecodedAudioPayload {
                                    samples: Arc::clone(&samples),
                                    channels,
                                    sample_rate,
                                    duration,
                                };
                                for w in &current_waiters {
                                    apply_decoded_to_cue(w, &shared, &file_path, &audio);
                                }
                            }
                            Err(e) => {
                                let file_name = file_path
                                    .file_name()
                                    .and_then(|n| n.to_str())
                                    .unwrap_or("audio file");
                                let err_msg = format!("{file_name}: {e}");
                                log::warn!(
                                    "Background preload failed for {:?}: {e}",
                                    file_path
                                );
                                for w in &current_waiters {
                                    if !shared.is_current(w.cue_id, w.gen) {
                                        continue;
                                    }
                                    if let Ok(mut loading) = w.loading_cues.lock() {
                                        loading.remove(&w.cue_id);
                                    }
                                    let prev_seq = crate::health::SEQ.load(Ordering::Relaxed);
                                    super::surface_decode_failure(w.cue_id, &file_path);
                                    if crate::health::SEQ.load(Ordering::Relaxed) != prev_seq {
                                        (w.emitter)(PreloadEvent::HealthChanged);
                                    }
                                    (w.emitter)(PreloadEvent::CueLoadError {
                                        cue_id: w.cue_id,
                                        error: err_msg.clone(),
                                    });
                                }
                            }
                        }

                        if let Some(em) = last_emitter {
                            schedule_workspace_emit(&shared, em, pool_now_idle);
                        } else if pool_now_idle {
                            let pending = shared
                                .state
                                .lock()
                                .ok()
                                .and_then(|mut s| s.dirty_emitter.take());
                            if let Some(em) = pending {
                                schedule_workspace_emit(&shared, em, true);
                            }
                        }
                    }
                })
                .expect("Failed to spawn preload worker");
            workers.push(handle);
        }

        let coalescer_shared = Arc::clone(&shared);
        let coalescer = std::thread::Builder::new()
            .name("inkue-preload-coalesce".into())
            .spawn(move || {
                const COALESCE_INTERVAL: std::time::Duration =
                    std::time::Duration::from_millis(250);
                let Ok(mut state) = coalescer_shared.state.lock() else {
                    return;
                };
                loop {
                    if coalescer_shared.shutdown.load(Ordering::Relaxed) {
                        break;
                    }
                    if state.dirty_emitter.is_none() {
                        state = match coalescer_shared.coalesce_cv.wait(state) {
                            Ok(s) => s,
                            Err(p) => p.into_inner(),
                        };
                        continue;
                    }
                    let wait_dur = match state.last_workspace_emit {
                        Some(last) => COALESCE_INTERVAL.saturating_sub(last.elapsed()),
                        None => std::time::Duration::ZERO,
                    };
                    if !wait_dur.is_zero() {
                        state = match coalescer_shared.coalesce_cv.wait_timeout(state, wait_dur) {
                            Ok((s, _)) => s,
                            Err(p) => p.into_inner().0,
                        };
                        continue;
                    }
                    if let Some(em) = state.dirty_emitter.take() {
                        state.last_workspace_emit = Some(std::time::Instant::now());
                        drop(state);
                        em(PreloadEvent::WorkspaceModified);
                        state = match coalescer_shared.state.lock() {
                            Ok(s) => s,
                            Err(p) => p.into_inner(),
                        };
                    }
                }
            })
            .expect("Failed to spawn preload coalescer");

        Self {
            tx: Some(tx),
            shared,
            workers,
            coalescer: Some(coalescer),
        }
    }

    fn cancel_cue(&self, cue_id: Uuid) {
        if let Ok(mut state) = self.shared.state.lock() {
            let entry = state.latest_gen.entry(cue_id).or_insert(0);
            *entry += 1;
        }
    }

    fn enqueue(
        &self,
        cue_id: Uuid,
        file_path: std::path::PathBuf,
        workspace: Arc<Mutex<crate::show::Workspace>>,
        loading_cues: Arc<Mutex<std::collections::HashSet<Uuid>>>,
        emitter: PreloadEmitter,
    ) {
        let meta = file_meta_key(&file_path);

        let cache_hit = {
            let Ok(mut state) = self.shared.state.lock() else {
                return;
            };
            let gen = {
                let entry = state.latest_gen.entry(cue_id).or_insert(0);
                *entry += 1;
                *entry
            };

            state.cache.retain(|_, v| v.samples.strong_count() > 0);
            if let (Some((len, modified)), Some(entry)) = (meta, state.cache.get(&file_path)) {
                if entry.len == len && entry.modified == modified {
                    if let Some(samples) = entry.samples.upgrade() {
                        let pool_idle = state.in_flight.is_empty();
                        Some((
                            gen,
                            samples,
                            entry.channels,
                            entry.sample_rate,
                            entry.duration,
                            pool_idle,
                        ))
                    } else {
                        None
                    }
                } else {
                    None
                }
            } else {
                None
            }
            .map_or_else(
                || {
                    let waiter = PreloadWaiter {
                        cue_id,
                        gen,
                        workspace: Arc::clone(&workspace),
                        loading_cues: Arc::clone(&loading_cues),
                        emitter: Arc::clone(&emitter),
                    };
                    if let Some(waiters) = state.in_flight.get_mut(&file_path) {
                        waiters.push(waiter);
                    } else {
                        state.in_flight.insert(file_path.clone(), vec![waiter]);
                        if let Some(tx) = &self.tx {
                            let _ = tx.send(file_path.clone());
                        }
                    }
                    None
                },
                Some,
            )
        };

        if let Some((gen, samples, channels, sample_rate, duration, pool_idle)) = cache_hit {
            let waiter = PreloadWaiter {
                cue_id,
                gen,
                workspace,
                loading_cues,
                emitter: Arc::clone(&emitter),
            };
            let audio = DecodedAudioPayload {
                samples,
                channels,
                sample_rate,
                duration,
            };
            apply_decoded_to_cue(&waiter, &self.shared, &file_path, &audio);
            schedule_workspace_emit(&self.shared, emitter, pool_idle);
        }
    }
}

impl Drop for PreloadPool {
    fn drop(&mut self) {
        self.tx.take();
        self.shared.shutdown.store(true, Ordering::Relaxed);
        self.shared.coalesce_cv.notify_all();
        for h in self.workers.drain(..) {
            let _ = h.join();
        }
        if let Some(h) = self.coalescer.take() {
            let _ = h.join();
        }
    }
}

fn collect_cue_ids_recursive(cue: &dyn Cue, out: &mut Vec<Uuid>) {
    out.push(cue.id());
    if let Some(children) = cue.child_cues() {
        for child in children {
            collect_cue_ids_recursive(child.as_ref(), out);
        }
    }
}

fn cleanup_removed_cues(
    ids: &[Uuid],
    loading_cues: &Arc<Mutex<std::collections::HashSet<Uuid>>>,
) -> bool {
    let prev_seq = crate::health::SEQ.load(Ordering::Relaxed);
    if let Some(pool) = PRELOAD_POOL.get() {
        for &id in ids {
            pool.cancel_cue(id);
        }
    }
    if let Ok(mut loading) = loading_cues.lock() {
        for &id in ids {
            loading.remove(&id);
        }
    }
    for &id in ids {
        super::clear_decode_failure(id);
    }
    crate::health::SEQ.load(Ordering::Relaxed) != prev_seq
}

/// Enqueue an audio file for background decoding and attachment to `cue_id`.
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) fn enqueue_audio_preload(
    cue_id: Uuid,
    file_path: std::path::PathBuf,
    workspace: Arc<Mutex<crate::show::Workspace>>,
    loading_cues: Arc<Mutex<std::collections::HashSet<Uuid>>>,
    app_handle: tauri::AppHandle,
) {
    if let Ok(mut loading) = loading_cues.lock() {
        loading.insert(cue_id);
    }
    global_preload_pool().enqueue(
        cue_id,
        file_path,
        workspace,
        loading_cues,
        tauri_preload_emitter(app_handle),
    );
}

/// Set the file path of an audio cue.
/// Uses the same JSON-merge-and-rebuild strategy as [`update_cue`].
#[tauri::command]
pub fn set_audio_file(
    cue_id: String,
    file_path: String,
    state: State<'_, AppState>,
    app_handle: tauri::AppHandle,
) -> Result<(), String> {
    super::undo_cmds::push_current_snapshot(&state)?;
    let id: Uuid = cue_id.parse().map_err(|e: uuid::Error| e.to_string())?;

    let registry = state.registry.lock().map_err(|e| e.to_string())?;
    let mut ws = state.workspace.lock().map_err(|e| e.to_string())?;
    ws.mark_modified();
    let stop_fade_ms = ws.preferences.audio.default_fade_out_ms;
    let cue_list = ws.active_cue_list_mut().ok_or("No active cue list")?;

    let json = {
        let cue = cue_list.get_mut_recursive(&id).ok_or("Cue not found")?;
        if cue.cue_type() != CueType::Audio {
            return Err("set_audio_file only applies to Audio Cues".to_string());
        }
        stop_if_live(cue, &state, stop_fade_ms);
        let mut json = cue.serialize();
        set_file_path_resetting_clip(&mut json, &file_path);
        json
    };
    let new_cue = registry.from_json(json).map_err(|e| e.to_string())?;
    drop(registry);
    cue_list.replace_cue_recursive(&id, new_cue);
    // Mark as loading before dropping the workspace lock.
    {
        let mut loading = state.loading_cues.lock().map_err(|e| e.to_string())?;
        loading.insert(id);
    }

    drop(ws); // release workspace lock immediately — do NOT decode while locked

    // Notify the frontend: filename appears in Target column, loading indicator shows.
    let _ = app_handle.emit("workspace-modified", serde_json::json!({}));

    let file_path_buf = std::path::PathBuf::from(file_path);
    global_preload_pool().enqueue(
        id,
        file_path_buf,
        state.workspace.clone(),
        state.loading_cues.clone(),
        tauri_preload_emitter(app_handle),
    );

    Ok(())
}

// ---------------------------------------------------------------------------
// Waveform preview (plays a temporary voice without touching cue state)
// ---------------------------------------------------------------------------

/// Construct a preview [`Voice`] without applying any redundant sample-rate
/// ratio to `voice.inner.rate()`.
///
/// [`AudioEngine::fill_buffer`](crate::engine::audio_engine) already scales
/// the frame advance step by `voice.sample_rate / output_sample_rate`; keeping
/// `voice.inner.rate()` at `1.0` preserves natural `1.0x` audition speed and
/// pitch across mismatched file/device sample rates.
pub(crate) fn build_preview_voice(
    samples: Arc<Vec<f32>>,
    channels: u16,
    sample_rate: u32,
    volume_db: f64,
    pan: f32,
    start_ms: Option<u64>,
    end_ms: Option<u64>,
) -> Voice {
    let gain = crate::cue::types::db_to_linear(volume_db) as f32;
    let voice = Voice::new(samples, channels, sample_rate, gain, pan);

    // Apply start / end frame offsets.
    if let Some(end) = end_ms {
        let end_frame = (end as f64 / 1000.0 * sample_rate as f64) as u64;
        voice.inner.set_end_frame_atomic(Some(end_frame));
        // SAFETY: written once before play_voice(); no RT thread has the voice yet.
        unsafe {
            *voice.inner.end_frame.get() = Some(end_frame);
        }
    }
    if let Some(start) = start_ms {
        let start_frame = (start as f64 / 1000.0 * sample_rate as f64) as u64;
        voice.inner.set_start_frame(start_frame);
        voice.frame_pos.store(start_frame, Ordering::Relaxed);
    }

    voice
}

/// Start a preview playback of a cue's audio between `start_ms` and `end_ms`.
///
/// Plays through the audio engine as an independent voice — the cue's own
/// state, playhead, and runtime fields are completely untouched.  Returns the
/// voice ID needed to stop the preview via [`stop_preview`].
#[tauri::command]
pub fn preview_cue(
    cue_id: String,
    start_ms: Option<u64>,
    end_ms: Option<u64>,
    state: State<'_, AppState>,
) -> Result<String, String> {
    let id: Uuid = cue_id.parse().map_err(|e: uuid::Error| e.to_string())?;

    // Brief lock: clone the decoded audio Arc and grab volume/pan/trim/loop/rate.
    let (
        samples,
        channels,
        sample_rate,
        volume_db,
        pan,
        cue_start_ms,
        cue_end_ms,
        cue_playhead_ms,
        loop_count,
        rate,
    ) = {
        let ws = state.workspace.lock().map_err(|e| e.to_string())?;
        let cue_list = ws.active_cue_list().ok_or("No active cue list")?;
        let cue = cue_list.get_recursive(&id).ok_or("Cue not found")?;
        let (samples, channels, sample_rate, _dur) = cue
            .extract_decoded_audio()
            .ok_or("Audio not loaded yet — assign a file first")?;
        let json = cue.serialize();
        let volume_db = json.get("volume_db").and_then(|v| v.as_f64()).unwrap_or(0.0);
        let pan = json.get("pan").and_then(|v| v.as_f64()).unwrap_or(0.0) as f32;
        let cue_start_ms = json.get("start_time_ms").and_then(|v| v.as_u64());
        let cue_end_ms = json.get("end_time_ms").and_then(|v| v.as_u64());
        let cue_playhead_ms = json.get("playhead_time_ms").and_then(|v| v.as_u64());
        let loop_count = json.get("loop_count").and_then(|v| v.as_u64()).unwrap_or(0) as u32;
        let rate = json.get("rate").and_then(|v| v.as_f64()).unwrap_or(1.0) as f32;
        (
            samples,
            channels,
            sample_rate,
            volume_db,
            pan,
            cue_start_ms,
            cue_end_ms,
            cue_playhead_ms,
            loop_count,
            rate,
        )
        // workspace lock released here
    };

    let eff_start_ms = start_ms.or(cue_playhead_ms).or(cue_start_ms);
    let eff_end_ms = end_ms.or(cue_end_ms);

    let voice = build_preview_voice(
        samples,
        channels,
        sample_rate,
        volume_db,
        pan,
        eff_start_ms,
        eff_end_ms,
    );
    let clip_start_frame = cue_start_ms
        .or(start_ms)
        .map(|s| (s as f64 / 1000.0 * sample_rate as f64) as u64)
        .unwrap_or(0);
    voice.inner.set_start_frame(clip_start_frame);
    voice.inner.loops_remaining.store(loop_count, Ordering::Relaxed);
    if rate.is_finite() && rate > 0.0 {
        voice.inner.set_rate(rate);
    }

    let voice_id = state
        .audio_engine
        .play_voice(voice)
        .map_err(|e| e.to_string())?;

    Ok(voice_id.to_string())
}

/// Immediately stop a preview voice started by [`preview_cue`].
#[tauri::command]
pub fn stop_preview(voice_id: String, state: State<'_, AppState>) -> Result<(), String> {
    let id: Uuid = voice_id.parse().map_err(|e: uuid::Error| e.to_string())?;
    state
        .audio_engine
        .stop_voice(id, 0, FadeCurve::Linear)
        .map_err(|e| e.to_string())
}

/// Return the current file playback position (ms) of an active voice (e.g. preview/audition),
/// or `None` if the voice has finished or been stopped.
#[tauri::command]
pub fn get_voice_position(voice_id: String, state: State<'_, AppState>) -> Result<Option<u64>, String> {
    let id: Uuid = voice_id.parse().map_err(|e: uuid::Error| e.to_string())?;
    if !matches!(
        state.audio_engine.voice_state(id),
        Some(crate::engine::voice::VoiceState::Playing | crate::engine::voice::VoiceState::Paused)
    ) {
        return Ok(None);
    }
    Ok(state.audio_engine.voice_position_ms(id))
}

/// Seek an active preview voice to `position_ms` (file time in ms).
#[tauri::command]
pub fn seek_preview(
    voice_id: String,
    position_ms: u64,
    state: State<'_, AppState>,
) -> Result<(), String> {
    let id: Uuid = voice_id.parse().map_err(|e: uuid::Error| e.to_string())?;
    state
        .audio_engine
        .seek_voice_ms(id, position_ms)
        .map_err(|e| e.to_string())
}

// ---------------------------------------------------------------------------
// Video file management
// ---------------------------------------------------------------------------

/// Set the file path of a Video Cue.
///
/// Unlike [`set_audio_file`], no background decoding is needed — the video
/// streams directly from disk when the cue is triggered.
#[tauri::command]
pub fn set_video_file(
    cue_id: String,
    file_path: String,
    state: State<'_, AppState>,
    app_handle: tauri::AppHandle,
) -> Result<(), String> {
    super::undo_cmds::push_current_snapshot(&state)?;
    let id: Uuid = cue_id.parse().map_err(|e: uuid::Error| e.to_string())?;

    let registry = state.registry.lock().map_err(|e| e.to_string())?;
    let mut ws = state.workspace.lock().map_err(|e| e.to_string())?;
    ws.mark_modified();
    let stop_fade_ms = ws.preferences.audio.default_fade_out_ms;
    let cue_list = ws.active_cue_list_mut().ok_or("No active cue list")?;

    let cue = cue_list.get_mut_recursive(&id).ok_or("Cue not found")?;
    if cue.cue_type() != CueType::Video {
        return Err("set_video_file only applies to Video Cues".to_string());
    }

    stop_if_live(cue, &state, stop_fade_ms);
    let mut json = cue.serialize();
    set_file_path_resetting_clip(&mut json, &file_path);
    let new_cue = registry.from_json(json).map_err(|e| e.to_string())?;
    drop(registry);
    cue_list.replace_cue_recursive(&id, new_cue);

    // Mark as loading — the audio track is decoded off-thread (the indicator
    // clears when decoding finishes), mirroring Audio Cues.
    {
        let mut loading = state.loading_cues.lock().map_err(|e| e.to_string())?;
        loading.insert(id);
    }

    drop(ws); // release the workspace lock before any background work

    // Probe the video duration (mpv) and decode the audio track (symphonia) so
    // the cue shows its length and has synced audio ready before the first GO.
    {
        let path = std::path::PathBuf::from(&file_path);
        let cue_id = id;
        let output_engine = Arc::clone(&state.output_engine);
        let workspace2 = Arc::clone(&state.workspace);
        let loading_cues = state.loading_cues.clone();
        let handle2 = app_handle.clone();
        std::thread::Builder::new()
            .name("inkue-video-load".into())
            .spawn(move || {
                let duration = output_engine
                    .try_mpv_lib()
                    .and_then(|lib| crate::engine::OutputEngine::probe_duration(lib, &path));
                let audio = crate::cue::media_decode::decode_audio_track(&path);

                // Search all cue lists — the user may have switched lists while loading.
                if let Ok(mut ws) = workspace2.lock() {
                    'store: {
                        for cl in ws.cue_lists.iter_mut() {
                            if let Some(cue) = cl.get_mut_recursive(&cue_id) {
                                // The cue may have been pointed at yet another
                                // file while this decode was running — a stale
                                // result must not overwrite the newer one.
                                if !super::cue_file_path_still(cue, &path) {
                                    break 'store;
                                }
                                if let Some(dur) = duration {
                                    cue.set_runtime_duration(dur);
                                }
                                match audio {
                                    Ok(Some((samples, channels, sample_rate))) => {
                                        let dur = std::time::Duration::from_secs_f64(
                                            samples.len() as f64
                                                / channels.max(1) as f64
                                                / sample_rate.max(1) as f64,
                                        );
                                        cue.accept_preloaded_audio(
                                            std::sync::Arc::new(samples),
                                            channels,
                                            sample_rate,
                                            dur,
                                        );
                                    }
                                    Ok(None) => {} // silent video — no audio track
                                    Err(e) => {
                                        log::warn!("Video audio decode failed for {path:?}: {e}");
                                    }
                                }
                                break 'store;
                            }
                        }
                    }
                }
                if let Ok(mut loading) = loading_cues.lock() {
                    loading.remove(&cue_id);
                }
                let _ = handle2.emit("workspace-modified", serde_json::json!({}));
            })
            .ok();
    }

    let _ = app_handle.emit("workspace-modified", serde_json::json!({}));
    Ok(())
}

/// Return the list of connected monitors for the Screen selector in the inspector.
#[tauri::command]
pub fn list_video_screens(
    state: tauri::State<crate::state::AppState>,
) -> Vec<crate::engine::output_engine::ScreenInfo> {
    state.output_engine.list_screens()
}

/// Enumerate connected cameras / capture devices for the Camera Cue inspector.
///
/// Async + `spawn_blocking`: device enumeration can stall on a flaky driver,
/// and Tauri runs sync commands on the main thread (same rule as
/// `list_audio_devices` — see 1.1.5).
#[tauri::command]
pub async fn list_camera_devices(
) -> Result<Vec<crate::engine::camera_enum::CameraDeviceInfo>, String> {
    tauri::async_runtime::spawn_blocking(crate::engine::camera_enum::list_camera_devices)
        .await
        .map_err(|e| e.to_string())
}

/// Monotonic token so a rapid second Identify cancels the first one's cleanup.
static IDENTIFY_GENERATION: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Flash a big identification label on `screen`, using an output's window
/// (`output_id` absent = the main output), so the operator can verify before a
/// show that "Screen 2" really is the projector.  Cleans up after ~2.5 s: the
/// label is removed and the window goes back to where the show wants it (or is
/// hidden again if it was hidden before).
#[tauri::command]
pub fn identify_output_screen(
    screen_index: Option<u32>,
    output_id: Option<String>,
    state: tauri::State<crate::state::AppState>,
) -> Result<(), String> {
    use std::sync::atomic::Ordering;

    let output = super::output_cmds::parse_output_id(output_id.as_deref())?;
    let engine = std::sync::Arc::clone(&state.output_engine);
    let was_visible = engine.is_output_visible();
    let generation = IDENTIFY_GENERATION.fetch_add(1, Ordering::Relaxed) + 1;

    let screen_label = match screen_index {
        Some(idx) => format!("SCREEN {}", idx + 1),
        None => "OUTPUT WINDOW".to_string(),
    };
    let ass = format!(
        "{{\\an5\\fs140\\bord6\\1c&H00FFFFFF&\\3c&H00000000&}}{screen_label}\\N{{\\fs42}}{}",
        engine.output_name(output),
    );
    engine.identify_screen(output, screen_index, &ass).map_err(|e| e.to_string())?;

    std::thread::Builder::new()
        .name("inkue-identify-screen".into())
        .spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(2500));
            // A newer Identify owns the overlay now — let its cleanup handle it.
            if IDENTIFY_GENERATION.load(Ordering::Relaxed) != generation {
                return;
            }
            engine.end_identify(output, was_visible);
        })
        .map_err(|e| e.to_string())?;
    Ok(())
}

// ---------------------------------------------------------------------------
// Image file management
// ---------------------------------------------------------------------------

/// Set the file path of an Image Cue.
///
/// Unlike [`set_audio_file`], no background decoding is needed — the image is
/// passed to the OutputEngine at GO time via mpv loadfile.
#[tauri::command]
pub fn set_image_file(
    cue_id: String,
    file_path: String,
    state: State<'_, AppState>,
    app_handle: tauri::AppHandle,
) -> Result<(), String> {
    super::undo_cmds::push_current_snapshot(&state)?;
    let id: Uuid = cue_id.parse().map_err(|e: uuid::Error| e.to_string())?;

    let registry = state.registry.lock().map_err(|e| e.to_string())?;
    let mut ws = state.workspace.lock().map_err(|e| e.to_string())?;
    ws.mark_modified();
    let stop_fade_ms = ws.preferences.audio.default_fade_out_ms;
    let cue_list = ws.active_cue_list_mut().ok_or("No active cue list")?;

    let cue = cue_list.get_mut_recursive(&id).ok_or("Cue not found")?;
    if cue.cue_type() != CueType::Image {
        return Err("set_image_file only applies to Image Cues".to_string());
    }

    stop_if_live(cue, &state, stop_fade_ms);
    let mut json = cue.serialize();
    if let Some(obj) = json.as_object_mut() {
        obj.insert("file_path".to_string(), serde_json::json!(file_path));
    }
    let new_cue = registry.from_json(json).map_err(|e| e.to_string())?;
    drop(registry);
    cue_list.replace_cue_recursive(&id, new_cue);

    let _ = app_handle.emit("workspace-modified", serde_json::json!({}));
    Ok(())
}

// ---------------------------------------------------------------------------
// MIDI file management
// ---------------------------------------------------------------------------

/// Set the file path of a MIDI File Cue.
///
/// The rebuild parses the new file, so the cue's duration is correct by the
/// time the command returns — MIDI files are small enough that no background
/// decode is warranted.
#[tauri::command]
pub fn set_midi_file(
    cue_id: String,
    file_path: String,
    state: State<'_, AppState>,
    app_handle: tauri::AppHandle,
) -> Result<(), String> {
    super::undo_cmds::push_current_snapshot(&state)?;
    let id: Uuid = cue_id.parse().map_err(|e: uuid::Error| e.to_string())?;

    let registry = state.registry.lock().map_err(|e| e.to_string())?;
    let mut ws = state.workspace.lock().map_err(|e| e.to_string())?;
    ws.mark_modified();
    let stop_fade_ms = ws.preferences.audio.default_fade_out_ms;
    let cue_list = ws.active_cue_list_mut().ok_or("No active cue list")?;

    let json = {
        let cue = cue_list.get_mut_recursive(&id).ok_or("Cue not found")?;
        if cue.cue_type() != CueType::MidiFile {
            return Err("set_midi_file only applies to MIDI File Cues".to_string());
        }
        stop_if_live(cue, &state, stop_fade_ms);
        let mut json = cue.serialize();
        if let Some(obj) = json.as_object_mut() {
            obj.insert("file_path".to_string(), serde_json::json!(file_path));
        }
        json
    };
    let new_cue = registry.from_json(json).map_err(|e| e.to_string())?;
    drop(registry);
    cue_list.replace_cue_recursive(&id, new_cue);

    let _ = app_handle.emit("workspace-modified", serde_json::json!({}));
    Ok(())
}

/// Return a `data:` URL thumbnail for a media file (image or video), for the
/// inspector's Media preview. Generated headlessly via libmpv (`vo=image`) and
/// cached on disk, so only the first request per file decodes anything.
///
/// `seek_into` picks a frame ~15 % in (videos — frame 0 is often black).
/// Async + `spawn_blocking`: decode can take a few hundred ms and sync
/// commands run on the main thread.
#[tauri::command]
pub async fn get_media_thumbnail(
    path: String,
    seek_into: bool,
    state: State<'_, AppState>,
) -> Result<String, String> {
    let lib = state
        .output_engine
        .try_mpv_lib_arc()
        .ok_or_else(|| crate::engine::output_engine::NO_VIDEO_OUTPUT.to_string())?;
    tauri::async_runtime::spawn_blocking(move || {
        crate::engine::thumbnails::media_thumbnail(&lib, std::path::Path::new(&path), seek_into)
            .map_err(|e| e.to_string())
    })
    .await
    .map_err(|e| e.to_string())?
}

/// Return a filmstrip for the video trimmer: `tiles` JPEG `data:` URLs evenly
/// spread across the file. Same headless-libmpv path and disk cache as
/// [`get_media_thumbnail`].
#[tauri::command]
pub async fn get_video_filmstrip(
    path: String,
    tiles: usize,
    tile_width: u32,
    state: State<'_, AppState>,
) -> Result<Vec<String>, String> {
    let lib = state
        .output_engine
        .try_mpv_lib_arc()
        .ok_or_else(|| crate::engine::output_engine::NO_VIDEO_OUTPUT.to_string())?;
    tauri::async_runtime::spawn_blocking(move || {
        crate::engine::thumbnails::video_filmstrip(
            &lib,
            std::path::Path::new(&path),
            tiles,
            tile_width,
        )
        .map_err(|e| e.to_string())
    })
    .await
    .map_err(|e| e.to_string())?
}

/// Filmstrip over a time range (zoomed clip editor): `tiles` frames spread
/// across `[start_s, end_s]`.  Same cache/headless-mpv path as the full strip.
#[tauri::command]
pub async fn get_video_filmstrip_range(
    path: String,
    start_s: f64,
    end_s: f64,
    tiles: usize,
    tile_width: u32,
    state: State<'_, AppState>,
) -> Result<Vec<String>, String> {
    let lib = state
        .output_engine
        .try_mpv_lib_arc()
        .ok_or_else(|| crate::engine::output_engine::NO_VIDEO_OUTPUT.to_string())?;
    tauri::async_runtime::spawn_blocking(move || {
        crate::engine::thumbnails::video_filmstrip_range(
            &lib,
            std::path::Path::new(&path),
            start_s,
            end_s,
            tiles,
            tile_width,
        )
        .map_err(|e| e.to_string())
    })
    .await
    .map_err(|e| e.to_string())?
}

/// Toggle the output window visibility (F9 / View menu).
#[tauri::command]
pub fn toggle_output_window(state: State<'_, AppState>) {
    state.output_engine.toggle_visibility();
}

/// Return whether the output window is currently visible.
#[tauri::command]
pub fn get_output_window_visible(state: State<'_, AppState>) -> bool {
    state.output_engine.is_visible()
}

// ---------------------------------------------------------------------------
// Group Cue commands
// ---------------------------------------------------------------------------

/// Wrap the given cues in a new Group Cue inserted at the first selected position.
/// Returns the new Group's ID.
#[tauri::command]
pub fn group_cues(
    ids: Vec<String>,
    state: State<'_, AppState>,
    app_handle: tauri::AppHandle,
) -> Result<String, String> {
    super::undo_cmds::push_current_snapshot(&state)?;
    let ids: Vec<Uuid> = ids
        .iter()
        .map(|s| s.parse::<Uuid>().map_err(|e| e.to_string()))
        .collect::<Result<_, _>>()?;
    let mut ws = state.workspace.lock().map_err(|e| e.to_string())?;
    ws.mark_modified();
    let cue_list = ws.active_cue_list_mut().ok_or("No active cue list")?;
    let group_id = cue_list.group_cues(&ids).map_err(|e| e.to_string())?;
    let _ = app_handle.emit("workspace-modified", serde_json::json!({}));
    Ok(group_id.to_string())
}

/// Dissolve a Group: move its children into the parent list and remove the Group.
#[tauri::command]
pub fn ungroup(
    group_id: String,
    state: State<'_, AppState>,
    app_handle: tauri::AppHandle,
) -> Result<(), String> {
    super::undo_cmds::push_current_snapshot(&state)?;
    let id: Uuid = group_id.parse().map_err(|e: uuid::Error| e.to_string())?;
    let mut ws = state.workspace.lock().map_err(|e| e.to_string())?;
    ws.mark_modified();
    let cue_list = ws.active_cue_list_mut().ok_or("No active cue list")?;
    cue_list.ungroup(&id).map_err(|e| e.to_string())?;
    let _ = app_handle.emit("workspace-modified", serde_json::json!({}));
    Ok(())
}

/// Change the playback mode of a Group Cue (simultaneous | sequential).
#[tauri::command]
pub fn set_group_mode(
    group_id: String,
    mode: String,
    state: State<'_, AppState>,
    app_handle: tauri::AppHandle,
) -> Result<(), String> {
    super::undo_cmds::push_current_snapshot(&state)?;
    let id: Uuid = group_id.parse().map_err(|e: uuid::Error| e.to_string())?;
    let group_mode: GroupMode = serde_json::from_value(serde_json::json!(mode))
        .map_err(|_| format!("Unknown group mode: {mode}"))?;
    let mut ws = state.workspace.lock().map_err(|e| e.to_string())?;
    ws.mark_modified();
    let cue_list = ws.active_cue_list_mut().ok_or("No active cue list")?;
    let cue = cue_list.get_mut_recursive(&id).ok_or("Group cue not found")?;
    cue.set_group_mode(group_mode);
    let _ = app_handle.emit("workspace-modified", serde_json::json!({}));
    Ok(())
}

/// Enable/disable looping for a Playlist Group Cue (wrap last child → first).
#[tauri::command]
pub fn set_playlist_loop(
    group_id: String,
    loop_on: bool,
    state: State<'_, AppState>,
    app_handle: tauri::AppHandle,
) -> Result<(), String> {
    super::undo_cmds::push_current_snapshot(&state)?;
    let id: Uuid = group_id.parse().map_err(|e: uuid::Error| e.to_string())?;
    let mut ws = state.workspace.lock().map_err(|e| e.to_string())?;
    ws.mark_modified();
    let cue_list = ws.active_cue_list_mut().ok_or("No active cue list")?;
    let cue = cue_list.get_mut_recursive(&id).ok_or("Group cue not found")?;
    cue.set_playlist_loop(loop_on);
    let _ = app_handle.emit("workspace-modified", serde_json::json!({}));
    Ok(())
}

/// Move a top-level cue into a Group's children (position = −1 for append).
#[tauri::command]
pub fn add_cue_to_group(
    cue_id: String,
    group_id: String,
    position: i32,
    state: State<'_, AppState>,
    app_handle: tauri::AppHandle,
) -> Result<(), String> {
    super::undo_cmds::push_current_snapshot(&state)?;
    let cue_uuid: Uuid = cue_id.parse().map_err(|e: uuid::Error| e.to_string())?;
    let grp_uuid: Uuid = group_id.parse().map_err(|e: uuid::Error| e.to_string())?;
    let mut ws = state.workspace.lock().map_err(|e| e.to_string())?;
    ws.mark_modified();
    let cue_list = ws.active_cue_list_mut().ok_or("No active cue list")?;
    cue_list
        .add_to_group(&cue_uuid, &grp_uuid, position)
        .map_err(|e| e.to_string())?;
    let _ = app_handle.emit("workspace-modified", serde_json::json!({}));
    Ok(())
}

/// Move a cue from anywhere in the hierarchy to the top-level list, immediately
/// before `before_id` (or at the end if `before_id` is `null`).
#[tauri::command]
pub fn move_to_top_level(
    cue_id: String,
    before_id: Option<String>,
    state: State<'_, AppState>,
    app_handle: tauri::AppHandle,
) -> Result<(), String> {
    super::undo_cmds::push_current_snapshot(&state)?;
    let cue_uuid: Uuid = cue_id.parse().map_err(|e: uuid::Error| e.to_string())?;
    let before_uuid: Option<Uuid> = before_id
        .as_deref()
        .map(|s| s.parse::<Uuid>().map_err(|e| e.to_string()))
        .transpose()?;
    let mut ws = state.workspace.lock().map_err(|e| e.to_string())?;
    ws.mark_modified();
    let cue_list = ws.active_cue_list_mut().ok_or("No active cue list")?;
    cue_list
        .move_to_top_level_before(&cue_uuid, before_uuid.as_ref())
        .map_err(|e| e.to_string())?;
    let _ = app_handle.emit("workspace-modified", serde_json::json!({}));
    Ok(())
}

/// Remove a child cue from a Group and place it after the Group in the main list.
#[tauri::command]
pub fn remove_cue_from_group(
    group_id: String,
    cue_id: String,
    state: State<'_, AppState>,
    app_handle: tauri::AppHandle,
) -> Result<(), String> {
    super::undo_cmds::push_current_snapshot(&state)?;
    let grp_uuid: Uuid = group_id.parse().map_err(|e: uuid::Error| e.to_string())?;
    let cue_uuid: Uuid = cue_id.parse().map_err(|e: uuid::Error| e.to_string())?;
    let mut ws = state.workspace.lock().map_err(|e| e.to_string())?;
    ws.mark_modified();
    let stop_fade_ms = ws.preferences.audio.default_fade_out_ms;
    let cue_list = ws.active_cue_list_mut().ok_or("No active cue list")?;
    // See remove_cue: stop it first so no engine voice is left orphaned.
    if let Some(cue) = cue_list.get_mut_recursive(&cue_uuid) {
        stop_if_live(cue, &state, stop_fade_ms);
    }
    cue_list
        .remove_from_group(&grp_uuid, &cue_uuid)
        .map_err(|e| e.to_string())?;
    let _ = app_handle.emit("workspace-modified", serde_json::json!({}));
    Ok(())
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::{compute_waveform_bins, set_file_path_resetting_clip};

    #[test]
    fn changing_the_file_resets_the_clip_window() {
        let mut json = serde_json::json!({
            "file_path": "old.wav",
            "start_time_ms": 81_314,
            "end_time_ms": 147_104,
            "slices": { "markers": [90_000, 120_000], "play_counts": [1, u32::MAX, 1] },
            "cached_duration_ms": 274_250,
            "volume_db": -6.0,
        });
        set_file_path_resetting_clip(&mut json, "new.wav");
        assert_eq!(json["file_path"], "new.wav");
        assert!(json["start_time_ms"].is_null());
        assert!(json["end_time_ms"].is_null());
        assert!(json["cached_duration_ms"].is_null());
        assert_eq!(json["slices"]["markers"].as_array().unwrap().len(), 0);
        assert_eq!(json["volume_db"], -6.0, "unrelated fields untouched");
    }

    #[test]
    fn repicking_the_same_file_keeps_the_clip_window() {
        let mut json = serde_json::json!({
            "file_path": "same.wav",
            "start_time_ms": 1_000,
            "end_time_ms": 2_000,
            "slices": { "markers": [1_500], "play_counts": [1, 1] },
        });
        set_file_path_resetting_clip(&mut json, "same.wav");
        assert_eq!(json["start_time_ms"], 1_000);
        assert_eq!(json["end_time_ms"], 2_000);
        assert_eq!(json["slices"]["markers"].as_array().unwrap().len(), 1);
    }

    #[test]
    fn waveform_bins_empty_input() {
        assert_eq!(compute_waveform_bins(&[], 2, 10), (vec![], vec![]));
        assert_eq!(compute_waveform_bins(&[0.5, 0.5], 2, 0), (vec![], vec![]));
    }

    #[test]
    fn waveform_bins_rms_never_exceeds_peak() {
        let samples: Vec<f32> = (0..4800)
            .map(|i| (i as f32 * 0.13).sin() * 0.8)
            .collect();
        let (peaks, rms) = compute_waveform_bins(&samples, 2, 40);
        assert_eq!(peaks.len(), 40);
        assert_eq!(rms.len(), 40);
        for (p, r) in peaks.iter().zip(&rms) {
            assert!(r <= p, "rms {r} > peak {p}");
        }
    }

    #[test]
    fn waveform_bins_sine_rms_is_peak_over_sqrt2() {
        // Full-scale sine: peak ≈ 1.0, RMS ≈ 1/√2 ≈ 0.707.
        let samples: Vec<f32> = (0..48000)
            .map(|i| (i as f32 * std::f32::consts::TAU / 480.0).sin())
            .collect();
        let (peaks, rms) = compute_waveform_bins(&samples, 1, 4);
        for p in &peaks {
            assert!((p - 1.0).abs() < 0.01, "peak {p}");
        }
        for r in &rms {
            assert!((r - std::f32::consts::FRAC_1_SQRT_2).abs() < 0.01, "rms {r}");
        }
    }

    #[test]
    fn waveform_bins_constant_signal_rms_equals_peak() {
        let samples = vec![0.5f32; 1000];
        let (peaks, rms) = compute_waveform_bins(&samples, 1, 5);
        for (p, r) in peaks.iter().zip(&rms) {
            assert!((p - 0.5).abs() < 1e-6);
            assert!((r - 0.5).abs() < 1e-4);
        }
    }

    fn make_test_workspace_with_audio_cues(
        count: usize,
    ) -> (std::sync::Arc<std::sync::Mutex<crate::show::Workspace>>, Vec<uuid::Uuid>) {
        use crate::cue::audio_cue::AudioCue;
        use crate::cue::traits::Cue;

        let mut ws = crate::show::Workspace::new("Test");
        let cl = ws.active_cue_list_mut().expect("active cue list");
        let mut ids = Vec::with_capacity(count);
        for i in 0..count {
            let mut cue = AudioCue::new();
            cue.set_name(format!("Cue {i}"));
            ids.push(cue.id());
            cl.push(Box::new(cue));
        }
        (std::sync::Arc::new(std::sync::Mutex::new(ws)), ids)
    }

    fn set_cue_file_in_ws(
        ws: &std::sync::Arc<std::sync::Mutex<crate::show::Workspace>>,
        cue_id: uuid::Uuid,
        path: &std::path::Path,
    ) {
        let mut ws = ws.lock().unwrap();
        let cl = ws.active_cue_list_mut().unwrap();
        let cue = cl.get_mut_recursive(&cue_id).unwrap();
        let mut json = cue.serialize();
        super::set_file_path_resetting_clip(&mut json, &path.to_string_lossy());
        let reg = crate::cue::registry::CueRegistry::new();
        let mut reg = reg;
        reg.register(
            crate::cue::types::CueType::Audio,
            Box::new(crate::cue::audio_cue::AudioCueFactory),
        );
        let new_cue = reg.from_json(json).unwrap();
        cl.replace_cue_recursive(&cue_id, new_cue);
    }

    #[test]
    fn preload_pool_bounds_concurrency_to_worker_count() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::{Arc, Mutex};

        let (ws, ids) = make_test_workspace_with_audio_cues(6);
        let loading = Arc::new(Mutex::new(ids.iter().copied().collect::<std::collections::HashSet<_>>()));
        let active = Arc::new(AtomicUsize::new(0));
        let max_seen = Arc::new(AtomicUsize::new(0));
        let decode_calls = Arc::new(AtomicUsize::new(0));
        let events = Arc::new(Mutex::new(Vec::<super::PreloadEvent>::new()));

        let active_c = Arc::clone(&active);
        let max_c = Arc::clone(&max_seen);
        let calls_c = Arc::clone(&decode_calls);
        let pool = super::PreloadPool::new(
            2,
            Arc::new(move |_path| {
                calls_c.fetch_add(1, Ordering::SeqCst);
                let cur = active_c.fetch_add(1, Ordering::SeqCst) + 1;
                max_c.fetch_max(cur, Ordering::SeqCst);
                std::thread::sleep(std::time::Duration::from_millis(35));
                active_c.fetch_sub(1, Ordering::SeqCst);
                Ok((vec![0.25f32; 480 * 2], 2, 48_000))
            }),
        );

        let events_c = Arc::clone(&events);
        let emitter: super::PreloadEmitter = Arc::new(move |ev| {
            events_c.lock().unwrap().push(ev);
        });

        for (i, &id) in ids.iter().enumerate() {
            let p = std::path::PathBuf::from(format!("track_{i}.mp3"));
            set_cue_file_in_ws(&ws, id, &p);
            pool.enqueue(id, p, Arc::clone(&ws), Arc::clone(&loading), Arc::clone(&emitter));
        }

        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while !loading.lock().unwrap().is_empty() && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        assert!(loading.lock().unwrap().is_empty(), "all 6 cues should finish loading");
        assert_eq!(decode_calls.load(Ordering::SeqCst), 6);
        assert!(
            max_seen.load(Ordering::SeqCst) <= 2,
            "concurrency must stay <= 2 workers, saw {}",
            max_seen.load(Ordering::SeqCst)
        );
        assert!(
            events.lock().unwrap().iter().any(|e| matches!(e, super::PreloadEvent::WorkspaceModified)),
            "must emit at least one WorkspaceModified event"
        );
    }

    #[test]
    fn preload_pool_deduplicates_in_flight_and_sequential_identical_paths() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::{Arc, Mutex};

        let tmp_path = std::env::temp_dir().join(format!(
            "inkue_preload_dedup_{}.mp3",
            uuid::Uuid::new_v4().simple()
        ));
        std::fs::write(&tmp_path, b"fake-mp3-metadata-check").unwrap();

        let (ws, ids) = make_test_workspace_with_audio_cues(3);
        for &id in &ids {
            set_cue_file_in_ws(&ws, id, &tmp_path);
        }

        let loading = Arc::new(Mutex::new(ids.iter().copied().collect::<std::collections::HashSet<_>>()));
        let decode_calls = Arc::new(AtomicUsize::new(0));
        let (gate_tx, gate_rx) = std::sync::mpsc::channel::<()>();
        let gate_rx = Arc::new(Mutex::new(gate_rx));

        let calls_c = Arc::clone(&decode_calls);
        let pool = super::PreloadPool::new(
            2,
            Arc::new(move |_path| {
                calls_c.fetch_add(1, Ordering::SeqCst);
                let _ = gate_rx.lock().unwrap().recv();
                Ok((vec![0.5f32; 1024 * 2], 2, 44_100))
            }),
        );

        let emitter: super::PreloadEmitter = Arc::new(|_| {});
        // Enqueue cue 0 and cue 1 concurrently for the same path -> must dedup in-flight.
        pool.enqueue(ids[0], tmp_path.clone(), Arc::clone(&ws), Arc::clone(&loading), Arc::clone(&emitter));
        pool.enqueue(ids[1], tmp_path.clone(), Arc::clone(&ws), Arc::clone(&loading), Arc::clone(&emitter));
        gate_tx.send(()).unwrap();

        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while {
            let l = loading.lock().unwrap();
            l.contains(&ids[0]) || l.contains(&ids[1])
        } && std::time::Instant::now() < deadline
        {
            std::thread::sleep(std::time::Duration::from_millis(10));
        }

        // Enqueue cue 2 sequentially after the first decode completed -> Weak cache hit!
        pool.enqueue(ids[2], tmp_path.clone(), Arc::clone(&ws), Arc::clone(&loading), Arc::clone(&emitter));

        while !loading.lock().unwrap().is_empty() && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        assert!(loading.lock().unwrap().is_empty());
        assert_eq!(decode_calls.load(Ordering::SeqCst), 1, "identical path must decode only once");

        let ws_guard = ws.lock().unwrap();
        let cl = ws_guard.active_cue_list().unwrap();
        let a0 = cl.get_recursive(&ids[0]).unwrap().extract_decoded_audio().unwrap().0;
        let a1 = cl.get_recursive(&ids[1]).unwrap().extract_decoded_audio().unwrap().0;
        let a2 = cl.get_recursive(&ids[2]).unwrap().extract_decoded_audio().unwrap().0;
        assert!(Arc::ptr_eq(&a0, &a1), "in-flight waiters must share one Arc");
        assert!(Arc::ptr_eq(&a0, &a2), "sequential drop must reuse Weak cached Arc");

        drop(ws_guard);
        let _ = std::fs::remove_file(&tmp_path);
    }

    #[test]
    fn preload_pool_ignores_stale_completion_and_error_after_replacement() {
        use std::sync::{Arc, Mutex};

        let (ws, ids) = make_test_workspace_with_audio_cues(1);
        let cue_id = ids[0];
        let path_a = std::path::PathBuf::from("stale_a.mp3");
        let path_b = std::path::PathBuf::from("fresh_b.mp3");
        set_cue_file_in_ws(&ws, cue_id, &path_a);

        let loading = Arc::new(Mutex::new([cue_id].into_iter().collect::<std::collections::HashSet<_>>()));
        let events = Arc::new(Mutex::new(Vec::<super::PreloadEvent>::new()));
        let (a_started_tx, a_started_rx) = std::sync::mpsc::channel::<()>();
        let (a_release_tx, a_release_rx) = std::sync::mpsc::channel::<()>();
        let a_release_rx = Arc::new(Mutex::new(a_release_rx));

        let pool = super::PreloadPool::new(
            2,
            Arc::new(move |path| {
                if path.ends_with("stale_a.mp3") {
                    let _ = a_started_tx.send(());
                    let _ = a_release_rx.lock().unwrap().recv();
                    Err("corrupt stale_a".to_string())
                } else {
                    Ok((vec![0.75f32; 512 * 2], 2, 48_000))
                }
            }),
        );

        let events_c = Arc::clone(&events);
        let emitter: super::PreloadEmitter = Arc::new(move |ev| {
            events_c.lock().unwrap().push(ev);
        });

        pool.enqueue(cue_id, path_a, Arc::clone(&ws), Arc::clone(&loading), Arc::clone(&emitter));
        a_started_rx.recv().unwrap();

        // Replace with path_b while path_a is mid-decode.
        set_cue_file_in_ws(&ws, cue_id, &path_b);
        pool.enqueue(cue_id, path_b, Arc::clone(&ws), Arc::clone(&loading), Arc::clone(&emitter));

        // Wait for path_b to finish first, or release path_a after path_b is queued:
        // let path_a finish with Err first while path_b is still running/finished.
        a_release_tx.send(()).unwrap();

        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while !loading.lock().unwrap().is_empty() && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        assert!(loading.lock().unwrap().is_empty());

        let evs = events.lock().unwrap();
        assert!(
            !evs.iter().any(|e| matches!(e, super::PreloadEvent::CueLoadError { .. })),
            "stale error from replaced path_a must NOT emit CueLoadError: {evs:?}"
        );

        let ws_guard = ws.lock().unwrap();
        let cl = ws_guard.active_cue_list().unwrap();
        let (samples, ch, sr, _) = cl
            .get_recursive(&cue_id)
            .unwrap()
            .extract_decoded_audio()
            .expect("path_b audio must be applied");
        assert_eq!(ch, 2);
        assert_eq!(sr, 48_000);
        assert!((samples[0] - 0.75).abs() < 1e-6);
    }

    #[test]
    fn preview_voice_does_not_double_scale_44100_on_48000_offline_engine() {
        use crate::engine::AudioEngine;
        use std::sync::Arc;

        // 2 seconds of 44.1 kHz stereo audio.
        let src_sr = 44_100u32;
        let out_sr = 48_000u32;
        let samples = Arc::new(vec![0.4f32; src_sr as usize * 2 * 2]);
        let voice = super::build_preview_voice(samples, 2, src_sr, 0.0, 0.0, None, None);

        assert!(
            (voice.inner.rate() - 1.0).abs() < 1e-6,
            "preview voice must keep user rate 1.0 (no double-scaling), got {}",
            voice.inner.rate()
        );

        let (engine, mut sink) = AudioEngine::new_offline(out_sr, 2, Some("main"));
        let vid = engine.play_voice(voice).expect("play preview voice");

        // Render 100 ms of output (4800 frames @ 48 kHz).
        // At true 1.0x speed, source frame position should advance by ~4410 frames
        // (whereas double-scaling would advance by 4410 * 44100/48000 ≈ 4051 frames).
        let pcm = sink.render_frames(4_800);
        assert!(pcm.iter().any(|s| s.abs() > 0.1), "preview must render non-silent audio");

        let advanced = engine
            .voice_fractional_frame_pos(vid)
            .expect("voice still active or tracked");
        assert!(
            (advanced - 4_410.0).abs() <= 2.0,
            "expected ~4410 source frames in 100ms at 1.0x speed, got {advanced:.2}"
        );
    }

    #[test]
    fn cleanup_removed_cues_clears_decode_alert_and_loading_state() {
        use std::sync::{Arc, Mutex};

        let id = uuid::Uuid::new_v4();
        let loading = Arc::new(Mutex::new([id].into_iter().collect::<std::collections::HashSet<_>>()));
        crate::commands::surface_decode_failure(id, std::path::Path::new("broken.mp3"));
        let key = format!("cue-decode-{id}");
        assert!(crate::health::snapshot().iter().any(|a| a.key == key));

        let changed = super::cleanup_removed_cues(&[id], &loading);
        assert!(changed, "clearing an active decode alert must report health changed");
        assert!(!loading.lock().unwrap().contains(&id));
        assert!(!crate::health::snapshot().iter().any(|a| a.key == key));
    }

    #[test]
    fn summarise_audio_cue_start_time_and_playhead_time() {
        use std::time::Duration;
        use crate::cue::audio_cue::AudioCue;

        let table = super::PatchTable { patches: &[], default_id: None };

        // Unset start_time and playhead_time -> None (and omitted in JSON).
        let unset = AudioCue::new();
        let s_unset = super::summarise(&unset, None, &table);
        assert_eq!(s_unset.start_time_ms, None);
        assert_eq!(s_unset.playhead_time_ms, None);
        let json_unset = serde_json::to_value(&s_unset).expect("serialize CueSummary");
        assert!(json_unset.get("start_time_ms").is_none());
        assert!(json_unset.get("playhead_time_ms").is_none());

        // Explicit zero start_time -> Some(0).
        let mut zero = AudioCue::new();
        zero.start_time = Some(Duration::ZERO);
        let s_zero = super::summarise(&zero, None, &table);
        assert_eq!(s_zero.start_time_ms, Some(0));
        assert_eq!(s_zero.playhead_time_ms, None);

        // Trimmed start_time + standby playhead_time.
        let mut trimmed = AudioCue::new();
        trimmed.start_time = Some(Duration::from_millis(12_345));
        trimmed.playhead_time = Some(Duration::from_millis(20_500));
        let s_trimmed = super::summarise(&trimmed, None, &table);
        assert_eq!(s_trimmed.start_time_ms, Some(12_345));
        assert_eq!(s_trimmed.playhead_time_ms, Some(20_500));
    }

    #[test]
    fn summarise_video_cue_start_time() {
        use std::time::Duration;
        use crate::cue::video_cue::VideoCue;

        let table = super::PatchTable { patches: &[], default_id: None };

        let unset = VideoCue::new();
        let s_unset = super::summarise(&unset, None, &table);
        assert_eq!(s_unset.start_time_ms, None);
        assert_eq!(s_unset.playhead_time_ms, None);

        let mut trimmed = VideoCue::new();
        trimmed.start_time = Some(Duration::from_millis(5_432));
        let s_trimmed = super::summarise(&trimmed, None, &table);
        assert_eq!(s_trimmed.start_time_ms, Some(5_432));
        assert_eq!(s_trimmed.playhead_time_ms, None);
    }

    #[test]
    fn summarise_non_media_cues_have_no_start_time() {
        use crate::cue::{
            group_cue::GroupCue,
            memo_cue::MemoCue,
            midi_file_cue::MidiFileCue,
            wait_cue::WaitCue,
        };

        let table = super::PatchTable { patches: &[], default_id: None };
        let cues: Vec<Box<dyn crate::cue::traits::Cue>> = vec![
            Box::new(GroupCue::new()),
            Box::new(WaitCue::new()),
            Box::new(MemoCue::new()),
            Box::new(MidiFileCue::new()),
        ];

        for cue in &cues {
            let summary = super::summarise(cue.as_ref(), None, &table);
            assert_eq!(
                summary.start_time_ms, None,
                "{:?} must not report start_time_ms",
                cue.cue_type()
            );
            assert_eq!(
                summary.playhead_time_ms, None,
                "{:?} must not report playhead_time_ms",
                cue.cue_type()
            );
        }
    }

    #[test]
    fn summarise_output_patch_id_and_name_variants() {
        use crate::cue::{audio_cue::AudioCue, memo_cue::MemoCue};
        use crate::engine::device_manager::OutputPatch;

        let default_id = uuid::Uuid::new_v4();
        let stage_id = uuid::Uuid::new_v4();
        let missing_id = uuid::Uuid::new_v4();
        let patches = vec![
            OutputPatch {
                id: default_id,
                name: "Main LR".to_string(),
                device_id: "dev-main".to_string(),
                channels: vec![0, 1],
                gain_db: 0.0,
            },
            OutputPatch {
                id: stage_id,
                name: "Stage Monitors".to_string(),
                device_id: "dev-stage".to_string(),
                channels: vec![2, 3],
                gain_db: 0.0,
            },
        ];
        let table = super::PatchTable {
            patches: &patches,
            default_id: Some(default_id),
        };

        // 1. Explicit patch assigned.
        let mut explicit = AudioCue::new();
        explicit.output_patch_id = Some(stage_id);
        let s_explicit = super::summarise(&explicit, None, &table);
        assert_eq!(s_explicit.output_patch_id.as_deref(), Some(stage_id.to_string().as_str()));
        assert_eq!(s_explicit.output_patch_name.as_deref(), Some("Stage Monitors"));

        // 2. Default patch (output_patch_id = None, falls back to workspace default name).
        let default_cue = AudioCue::new();
        let s_default = super::summarise(&default_cue, None, &table);
        assert_eq!(s_default.output_patch_id, None);
        assert_eq!(s_default.output_patch_name.as_deref(), Some("Main LR"));
        let json_default = serde_json::to_value(&s_default).expect("serialize CueSummary");
        assert!(json_default.get("output_patch_id").is_none());

        // 3. Explicit patch UUID that is missing from workspace patch table.
        let mut missing = AudioCue::new();
        missing.output_patch_id = Some(missing_id);
        let s_missing = super::summarise(&missing, None, &table);
        assert_eq!(s_missing.output_patch_id.as_deref(), Some(missing_id.to_string().as_str()));
        assert_eq!(s_missing.output_patch_name.as_deref(), Some("(missing)"));

        // 4. Non-audio cue has neither id nor name.
        let memo = MemoCue::new();
        let s_memo = super::summarise(&memo, None, &table);
        assert_eq!(s_memo.output_patch_id, None);
        assert_eq!(s_memo.output_patch_name, None);
    }
}
