//! Integration tests for Inkue's Local HTTP API & MCP Server:
//! - MCP JSON-RPC `initialize` + `tools/list`
//! - `scan_audio_folder` + `build_stingers` (against real MP3s, trim/fade/curve/routing/undo)
//! - `apply_show_plan` (declarative timeline with symbolic `target_refs` + `batch_update_cues`)
//! - Showtime Lock (`mcp_enabled == false`) blocking mutations & triggers

mod common;

use std::path::Path;
use std::sync::atomic::Ordering;

use serde_json::{json, Value};

use inkue_lib::engine::audio_engine::AudioEngine;
use inkue_lib::mcp_server::{call_tool, handle_mcp_jsonrpc, McpContext};
use inkue_lib::show::workspace::Workspace;

fn make_test_ctx() -> McpContext {
    let (engine, _sink) = AudioEngine::new_offline(48_000, 2, Some("dev-main"));
    McpContext::new_for_test(Workspace::new("McpTestShow"), engine, common::full_registry())
}

#[test]
fn mcp_initialize_and_tools_list() {
    let ctx = make_test_ctx();

    let init_resp = handle_mcp_jsonrpc(
        &ctx,
        &json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": { "protocolVersion": "2024-11-05" }
        }),
    )
    .expect("initialize returns response");

    assert_eq!(init_resp["id"], 1);
    assert_eq!(init_resp["result"]["serverInfo"]["name"], "inkue-mcp");
    assert_eq!(init_resp["result"]["protocolVersion"], "2024-11-05");

    // Notification returns None.
    assert!(handle_mcp_jsonrpc(
        &ctx,
        &json!({
            "jsonrpc": "2.0",
            "method": "notifications/initialized"
        }),
    )
    .is_none());

    let tools_resp = handle_mcp_jsonrpc(
        &ctx,
        &json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "tools/list",
            "params": {}
        }),
    )
    .expect("tools/list returns response");

    let tools = tools_resp["result"]["tools"]
        .as_array()
        .expect("tools array");
    let names: Vec<&str> = tools
        .iter()
        .filter_map(|t| t.get("name").and_then(Value::as_str))
        .collect();
    for expected in [
        "get_show_state",
        "scan_audio_folder",
        "build_stingers",
        "apply_show_plan",
        "batch_update_cues",
        "transport_control",
    ] {
        assert!(names.contains(&expected), "missing tool {expected} in {names:?}");
    }
}

#[test]
fn mcp_scan_and_build_stingers_with_real_mp3s() {
    let ctx = make_test_ctx();
    let real_dir = Path::new(r"C:\Users\andre\OneDrive\Desktop\Audio Files\Renatus Sound Effects");

    let mut cleanup_dir = None;
    let folder = if real_dir.is_dir() {
        real_dir.to_path_buf()
    } else {
        let d = common::temp_dir("mcp_stingers_fallback");
        for i in 1..=4 {
            let samples = common::sine(440.0 * i as f64, 5.0, 48_000, 2);
            common::write_wav_pcm16(&d.join(format!("stinger_{i}.wav")), &samples, 2, 48_000);
        }
        cleanup_dir = Some(d.clone());
        d
    };

    let scan = call_tool(
        &ctx,
        "scan_audio_folder",
        &json!({ "folder_path": folder.to_string_lossy() }),
    )
    .expect("scan_audio_folder succeeds");

    let tracks = scan["tracks"].as_array().expect("tracks array");
    assert!(!tracks.is_empty(), "expected tracks in {}", folder.display());
    let picked: Vec<String> = tracks
        .iter()
        .take(4)
        .filter_map(|t| t["file_path"].as_str().map(str::to_string))
        .collect();
    assert!(!picked.is_empty());

    let built = call_tool(
        &ctx,
        "build_stingers",
        &json!({
            "file_paths": picked,
            "cue_list_name": "Stingers",
            "cue_list_mode": "cart",
            "start_time_ms": 500,
            "stinger_length_ms": 3000,
            "fade_in_ms": 250,
            "fade_out_ms": 500,
            "fade_curve": "s_curve",
            "volume_db": -3.0,
            "output_device_id": "dev-usb",
            "output_channels": [2, 3],
            "number_prefix": "S"
        }),
    )
    .expect("build_stingers succeeds");

    let created_count = built["created_count"].as_u64().unwrap();
    assert_eq!(created_count as usize, picked.len());
    let patch_id = built["output_patch_id"]
        .as_str()
        .expect("output_patch_id created");

    let show = call_tool(&ctx, "get_show_state", &json!({})).expect("get_show_state");
    let patches = show["output_patches"].as_array().unwrap();
    assert!(
        patches
            .iter()
            .any(|p| p["id"] == patch_id && p["device_id"] == "dev-usb" && p["channels"] == json!([2, 3])),
        "expected USB Ch 3-4 patch in {patches:?}"
    );

    let stinger_list = show["cue_lists"]
        .as_array()
        .unwrap()
        .iter()
        .find(|cl| cl["name"] == "Stingers")
        .expect("Stingers cue list exists");
    assert_eq!(stinger_list["mode"], "cart");

    let cues = stinger_list["cues"].as_array().unwrap();
    assert_eq!(cues.len(), picked.len());
    for (i, cue) in cues.iter().enumerate() {
        assert_eq!(cue["cue_type"], "audio");
        assert_eq!(cue["number"], format!("S{}", i + 1));
        assert_eq!(cue["fade_in_ms"], 250);
        assert_eq!(cue["fade_out_ms"], 500);
        assert_eq!(cue["fade_in_curve"], "s_curve");
        assert_eq!(cue["output_patch_id"], patch_id);
        assert!(cue["file_duration_ms"].as_u64().unwrap_or(0) > 0, "cue must be decoded");
        let start = cue["start_time_ms"].as_u64().unwrap();
        let end = cue["end_time_ms"].as_u64().unwrap();
        assert!(start <= 500);
        assert!(end >= start);
    }

    // Undo stack captured the pre-build snapshot.
    let cl_uuid: uuid::Uuid = stinger_list["id"].as_str().unwrap().parse().unwrap();
    assert!(
        ctx.undo_stack.lock().unwrap().can_undo(cl_uuid),
        "build_stingers must push an undo snapshot"
    );

    if let Some(d) = cleanup_dir {
        let _ = std::fs::remove_dir_all(d);
    }
}

#[test]
fn mcp_apply_show_plan_timeline_and_batch_update() {
    let ctx = make_test_ctx();
    let dir = common::temp_dir("mcp_show_plan");
    let wav_a = dir.join("walk_in.wav");
    let wav_b = dir.join("reveal.wav");
    common::write_wav_pcm16(&wav_a, &common::sine(220.0, 4.0, 48_000, 2), 2, 48_000);
    common::write_wav_pcm16(&wav_b, &common::sine(440.0, 4.0, 48_000, 2), 2, 48_000);

    let plan_resp = call_tool(
        &ctx,
        "apply_show_plan",
        &json!({
            "workspace_name": "Keynote 2026",
            "clear_existing_cues": true,
            "output_patches": [
                { "name": "House PA", "device_id": "dev-main", "channels": [0, 1], "is_default": true },
                { "name": "Stage Monitors", "device_id": "dev-usb", "channels": [2, 3] }
            ],
            "cues": [
                {
                    "cue_type": "group",
                    "number": "1",
                    "name": "Opening Sequence",
                    "group_mode": "simultaneous",
                    "children": [
                        {
                            "ref_id": "walk_in_music",
                            "cue_type": "audio",
                            "number": "1.1",
                            "name": "Walk-In Music",
                            "file_path": wav_a.to_string_lossy(),
                            "fade_in_ms": 1000,
                            "volume_db": -6.0,
                            "output_patch_name": "House PA"
                        },
                        {
                            "ref_id": "reveal_sfx",
                            "cue_type": "audio",
                            "number": "1.2",
                            "name": "Reveal SFX",
                            "file_path": wav_b.to_string_lossy(),
                            "pre_wait_ms": 500,
                            "output_patch_name": "Stage Monitors"
                        }
                    ]
                },
                {
                    "cue_type": "fade",
                    "number": "2",
                    "name": "Fade Out Walk-In",
                    "target_refs": ["walk_in_music"],
                    "target_volume_db": -60.0,
                    "fade_duration_ms": 2000,
                    "fade_curve": "linear",
                    "stop_at_end": true
                }
            ]
        }),
    )
    .expect("apply_show_plan succeeds");

    let walk_in_id = plan_resp["ref_map"]["walk_in_music"]
        .as_str()
        .expect("walk_in_music ref resolved")
        .to_string();

    // Batch-update all audio cues inside the show to add a 1500ms fade out and route to USB Ch 5-6.
    let batch_resp = call_tool(
        &ctx,
        "batch_update_cues",
        &json!({
            "filter": { "cue_type": "audio" },
            "properties": {
                "fade_out_ms": 1500,
                "fade_curve": "s_curve",
                "output_device_id": "dev-usb",
                "output_channels": [4, 5]
            }
        }),
    )
    .expect("batch_update_cues succeeds");
    assert_eq!(batch_resp["updated_count"], 2);

    let show = call_tool(&ctx, "get_show_state", &json!({})).expect("get_show_state");
    assert_eq!(show["workspace_name"], "Keynote 2026");

    let active_id = show["active_cue_list_id"].as_str().unwrap();
    let cl = show["cue_lists"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["id"] == active_id)
        .unwrap();
    let cues = cl["cues"].as_array().unwrap();
    assert_eq!(cues.len(), 2);

    // Verify Fade cue resolved walk_in_music UUID & linear curve.
    assert_eq!(cues[1]["cue_type"], "fade");
    assert_eq!(cues[1]["target_cue_ids"], json!([walk_in_id]));
    assert_eq!(cues[1]["fade_curve"], "linear");
    assert_eq!(cues[1]["stop_at_end"], true);

    // Verify group children kept decoded audio and received batch updates.
    let usb_56_patch = show["output_patches"]
        .as_array()
        .unwrap()
        .iter()
        .find(|p| p["device_id"] == "dev-usb" && p["channels"] == json!([4, 5]))
        .expect("USB 5-6 patch created by batch_update_cues");
    let children = cues[0]["children"].as_array().unwrap();
    for ch in children {
        assert_eq!(ch["fade_out_ms"], 1500);
        assert_eq!(ch["fade_out_curve"], "s_curve");
        assert_eq!(ch["output_patch_id"], usb_56_patch["id"]);
        assert!(ch["file_duration_ms"].as_u64().unwrap_or(0) > 0);
    }

    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn mcp_showtime_lock_blocks_mutations_and_triggers() {
    let ctx = make_test_ctx();
    ctx.mcp_enabled.store(false, Ordering::Relaxed);

    // tools/list still succeeds so MCP clients don't crash.
    let tools_resp = handle_mcp_jsonrpc(
        &ctx,
        &json!({ "jsonrpc": "2.0", "id": 10, "method": "tools/list", "params": {} }),
    )
    .unwrap();
    assert!(tools_resp["result"]["tools"].as_array().unwrap().len() >= 6);

    // Read-only get_show_state reports showtime_lock = true.
    let state = call_tool(&ctx, "get_show_state", &json!({})).expect("read-only state works");
    assert_eq!(state["showtime_lock"], true);
    assert_eq!(state["mcp_enabled"], false);

    // All mutating / scan / transport tools are rejected.
    for (tool, args) in [
        ("scan_audio_folder", json!({ "folder_path": "." })),
        ("build_stingers", json!({ "file_paths": ["x.wav"] })),
        ("apply_show_plan", json!({ "cues": [{ "cue_type": "memo", "name": "Test" }] })),
        ("batch_update_cues", json!({ "properties": { "notes": "blocked" } })),
        ("transport_control", json!({ "action": "go" })),
    ] {
        let err = call_tool(&ctx, tool, &args).expect_err(&format!("{tool} must be blocked"));
        assert!(
            err.contains("Showtime Lock"),
            "{tool} error should mention Showtime Lock, got: {err}"
        );
    }

    // Workspace remains untouched.
    let ws = ctx.workspace.lock().unwrap();
    assert!(ws.active_cue_list().unwrap().cues.is_empty());
}

#[test]
fn mcp_regressions_audio_decode_refs_playhead_lists_compact_and_save_open() {
    let ctx = make_test_ctx();
    let dir = common::temp_dir("mcp_regressions");
    let wav_1 = dir.join("walk_on.wav");
    let wav_2 = dir.join("walk_off.wav");
    let save_path = dir.join("conference_test.inkue");
    common::write_wav_pcm16(&wav_1, &common::sine(261.6, 5.0, 48_000, 2), 2, 48_000);
    common::write_wav_pcm16(&wav_2, &common::sine(392.0, 6.0, 48_000, 2), 2, 48_000);

    // Verify all 9 tools appear in tools/list and schema documents cue properties.
    let tools_resp = handle_mcp_jsonrpc(
        &ctx,
        &json!({ "jsonrpc": "2.0", "id": 11, "method": "tools/list", "params": {} }),
    )
    .unwrap();
    let tools = tools_resp["result"]["tools"].as_array().unwrap();
    let tool_names: Vec<&str> = tools.iter().filter_map(|t| t["name"].as_str()).collect();
    for expected in ["manage_cue_lists", "save_workspace", "open_workspace"] {
        assert!(tool_names.contains(&expected), "missing {expected} in {tool_names:?}");
    }
    let apply_tool = tools.iter().find(|t| t["name"] == "apply_show_plan").unwrap();
    assert!(
        apply_tool["inputSchema"]["properties"]["cues"]["items"]["properties"]["ref"].is_object(),
        "apply_show_plan schema must document per-cue fields"
    );

    // Items 1, 3, 5: apply_show_plan using `"type": "audio"` alias, `"ref"`, non-UUID `"id"`,
    // `cue_list_name` reusing empty `"Cue List 1"`, and symbolic `target_refs`.
    let plan = call_tool(
        &ctx,
        "apply_show_plan",
        &json!({
            "workspace_name": "Conference 2026",
            "cue_list_name": "Main Show",
            "clear_existing_cues": true,
            "cues": [
                {
                    "type": "audio",
                    "ref": "s1_on",
                    "number": "1.1",
                    "name": "Speaker 1 Walk-On",
                    "file_path": wav_1.to_string_lossy(),
                    "start_time_ms": 1000,
                    "end_time_ms": 4000,
                    "fade_in_ms": 200
                },
                {
                    "cue_type": "audio",
                    "id": "s2_on",
                    "number": "1.2",
                    "name": "Speaker 2 Walk-On",
                    "file_path": wav_1.to_string_lossy()
                },
                {
                    "cue_type": "fade",
                    "number": "1.3",
                    "name": "Fade Out S1",
                    "target_refs": ["s1_on"],
                    "target_volume_db": -60.0,
                    "fade_duration_ms": 500,
                    "stop_at_end": true
                }
            ]
        }),
    )
    .expect("apply_show_plan succeeds");

    let s1_id = plan["ref_map"]["s1_on"].as_str().expect("s1_on ref mapped").to_string();
    let s2_id = plan["ref_map"]["s2_on"].as_str().expect("s2_on id mapped").to_string();

    // Item 5: empty default Cue List 1 was renamed/reused (no stray empty list left behind).
    let lists_resp = call_tool(&ctx, "manage_cue_lists", &json!({ "action": "list" })).unwrap();
    let lists = lists_resp["cue_lists"].as_array().unwrap();
    assert_eq!(lists.len(), 1);
    assert_eq!(lists[0]["name"], "Main Show");

    // Item 1 & 6: Audio cues are decoded with non-null durations & is_loaded=true in compact state.
    let show = call_tool(&ctx, "get_show_state", &json!({})).unwrap();
    assert_eq!(show["compact"], true);
    assert!(show.get("output_devices").is_none(), "compact state omits output_devices by default");
    let cues = show["cue_lists"][0]["cues"].as_array().unwrap();
    assert_eq!(cues[0]["is_loaded"], true);
    assert!(cues[0]["file_duration_ms"].as_u64().unwrap_or(0) >= 4900);
    assert_eq!(cues[0]["clip_duration_ms"], 3000);
    assert_eq!(cues[0]["duration_ms"], 3000);
    assert_eq!(cues[1]["is_loaded"], true);
    assert_eq!(cues[2]["target_cue_ids"], json!([s1_id]));

    // Item 1 & 3 & 6: preview_cue + go work immediately by cue number ("1.1") and report live position.
    let prev = call_tool(
        &ctx,
        "transport_control",
        &json!({ "action": "preview_cue", "cue_id": "1.1" }),
    )
    .expect("preview_cue succeeds immediately after apply_show_plan");
    call_tool(
        &ctx,
        "transport_control",
        &json!({ "action": "stop_preview", "voice_id": prev["voice_id"] }),
    )
    .expect("stop_preview succeeds");

    call_tool(&ctx, "transport_control", &json!({ "action": "go" })).expect("GO fires 1.1");
    let running_only = call_tool(
        &ctx,
        "get_show_state",
        &json!({ "running_only": true }),
    )
    .unwrap();
    let running_cues = running_only["cue_lists"][0]["cues"].as_array().unwrap();
    assert_eq!(running_cues.len(), 1);
    assert_eq!(running_cues[0]["id"], s1_id);
    assert_eq!(running_cues[0]["state"], "running");
    assert!(running_cues[0]["media_pos_ms"].is_u64(), "live media_pos_ms present");
    assert!(running_cues[0]["elapsed_ms"].is_u64(), "live elapsed_ms present");
    assert!(running_cues[0]["remaining_ms"].is_u64(), "live remaining_ms present");

    call_tool(&ctx, "transport_control", &json!({ "action": "stop_all" })).unwrap();

    // Item 2: batch_update_cues file_path preserves & clamps trims unless reset_trim=true,
    // and decodes the new file immediately.
    let upd = call_tool(
        &ctx,
        "batch_update_cues",
        &json!({
            "cue_ids": ["1.1"],
            "properties": { "file_path": wav_2.to_string_lossy() }
        }),
    )
    .expect("batch_update_cues file_path succeeds");
    assert_eq!(upd["updated_count"], 1);
    let after_reassign = call_tool(&ctx, "get_show_state", &json!({})).unwrap();
    let updated_c0 = &after_reassign["cue_lists"][0]["cues"][0];
    assert_eq!(updated_c0["is_loaded"], true);
    assert!(updated_c0["file_duration_ms"].as_u64().unwrap() >= 5900);
    assert_eq!(updated_c0["start_time_ms"], 1000, "start_time_ms preserved on relink");

    call_tool(
        &ctx,
        "batch_update_cues",
        &json!({
            "cue_ids": ["1.1"],
            "properties": { "file_path": wav_2.to_string_lossy(), "reset_trim": true }
        }),
    )
    .expect("batch_update_cues reset_trim succeeds");
    let after_reset = call_tool(&ctx, "get_show_state", &json!({})).unwrap();
    assert!(
        after_reset["cue_lists"][0]["cues"][0].get("start_time_ms").is_none(),
        "reset_trim=true clears start_time_ms"
    );

    // Item 5: manage_cue_lists create / rename / switch / delete.
    let created_list = call_tool(
        &ctx,
        "manage_cue_lists",
        &json!({ "action": "create", "name": "ZZ Load Test", "mode": "cart" }),
    )
    .unwrap();
    let zz_id = created_list["cue_list_id"].as_str().unwrap().to_string();
    call_tool(
        &ctx,
        "manage_cue_lists",
        &json!({ "action": "delete", "cue_list_id": zz_id }),
    )
    .unwrap();
    let lists_after_del = call_tool(&ctx, "manage_cue_lists", &json!({ "action": "list" })).unwrap();
    assert_eq!(lists_after_del["cue_lists"].as_array().unwrap().len(), 1);

    // Item 4: failed GO (e.g. unloaded audio cue) stops cleanly and keeps playhead on itself.
    {
        let mut ws = ctx.workspace.lock().unwrap();
        let reg = ctx.registry.lock().unwrap();
        let mut unloaded = reg.create(&inkue_lib::cue::types::CueType::Audio).unwrap();
        let bad_id = unloaded.id();
        unloaded.set_number(Some("9".to_string()));
        let mut memo = reg.create(&inkue_lib::cue::types::CueType::Memo).unwrap();
        memo.set_number(Some("10".to_string()));
        let cl = ws.active_cue_list_mut().unwrap();
        cl.push(unloaded);
        cl.push(memo);
        cl.set_playhead(Some(bad_id)).unwrap();
    }
    let bad_playhead_before = call_tool(&ctx, "get_show_state", &json!({})).unwrap()["cue_lists"]
        [0]["playhead_cue_id"]
        .as_str()
        .unwrap()
        .to_string();
    let go_err = call_tool(&ctx, "transport_control", &json!({ "action": "go" }))
        .expect_err("unloaded audio cue must fail GO");
    assert!(go_err.contains("audio not loaded"), "unexpected error: {go_err}");
    let bad_playhead_after = call_tool(&ctx, "get_show_state", &json!({})).unwrap()["cue_lists"][0]
        ["playhead_cue_id"]
        .as_str()
        .unwrap()
        .to_string();
    assert_eq!(
        bad_playhead_after, bad_playhead_before,
        "failed GO must NOT advance playhead"
    );

    // Item 2 (reload_audio: true): assign file_path then reload on the previously-unloaded cue,
    // verify `reload_audio: true` succeeds and makes cue 9 immediately loaded.
    call_tool(
        &ctx,
        "batch_update_cues",
        &json!({
            "cue_ids": ["9"],
            "properties": { "file_path": wav_1.to_string_lossy(), "reload_audio": true }
        }),
    )
    .expect("batch_update_cues file_path + reload_audio succeeds");
    call_tool(
        &ctx,
        "batch_update_cues",
        &json!({
            "cue_ids": ["9"],
            "properties": { "reload_audio": true }
        }),
    )
    .expect("reload_audio alone succeeds on loaded cue");

    // Delete cue 9 before saving so save/open verifies our 2 planned audio cues load cleanly.
    {
        let mut ws = ctx.workspace.lock().unwrap();
        let cl = ws.active_cue_list_mut().unwrap();
        cl.cues.retain(|c| c.number() != Some("9"));
        cl.set_playhead(Some(s2_id.parse().unwrap())).unwrap();
    }

    // Item 7: save_workspace & open_workspace roundtrip loads audio synchronously.
    let saved = call_tool(
        &ctx,
        "save_workspace",
        &json!({ "file_path": save_path.to_string_lossy() }),
    )
    .expect("save_workspace succeeds");
    assert_eq!(saved["is_modified"], false);
    assert!(save_path.is_file());

    let ctx2 = make_test_ctx();
    let opened = call_tool(
        &ctx2,
        "open_workspace",
        &json!({ "file_path": save_path.to_string_lossy() }),
    )
    .expect("open_workspace succeeds");
    // Workspace::save updates metadata.name from the .inkue file stem on save.
    assert_eq!(opened["workspace_name"], "conference_test");
    assert_eq!(opened["loaded_audio_cues"], 2);
    assert_eq!(opened["audio_errors"], json!([]));

    // Trigger GO right away in fresh context to verify decoded audio after open_workspace.
    let go_after_open = call_tool(&ctx2, "transport_control", &json!({ "action": "go" }))
        .expect("GO after open_workspace succeeds without UI clicks");
    assert!(!go_after_open["triggered"].as_array().unwrap().is_empty());
    call_tool(&ctx2, "transport_control", &json!({ "action": "stop_all" })).unwrap();

    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn mcp_qa_bugs_and_ui_sdk_roundtrip() {
    let ctx = make_test_ctx();
    let dir = common::temp_dir("mcp_qa_uisdk");
    let wav_5s = dir.join("five_sec.wav");
    let wav_2s = dir.join("two_sec.wav");
    common::write_wav_pcm16(&wav_5s, &common::sine(220.0, 5.0, 48_000, 2), 2, 48_000);
    common::write_wav_pcm16(&wav_2s, &common::sine(440.0, 2.0, 48_000, 2), 2, 48_000);

    // Build main show list with a memo, a 5s audio cue (start 4000ms + notes), and a stop_at_end fade.
    let main_plan = call_tool(
        &ctx,
        "apply_show_plan",
        &json!({
            "cue_list_name": "Main Show",
            "cues": [
                { "cue_type": "memo", "number": "0", "name": "Doors", "notes": "House lights 50%" },
                {
                    "cue_type": "audio",
                    "ref": "song_a",
                    "number": "1.1",
                    "name": "Walk-On A",
                    "notes": "Long stage direction notes that compact omits",
                    "file_path": wav_5s.to_string_lossy(),
                    "start_time_ms": 4000
                },
                {
                    "cue_type": "fade",
                    "number": "1.2",
                    "name": "Fade Out A",
                    "target_refs": ["song_a"],
                    "target_volume_db": -60.0,
                    "fade_duration_ms": 1000,
                    "stop_at_end": true
                }
            ]
        }),
    )
    .expect("main show plan succeeds");
    let main_list_id = main_plan["cue_list_id"].as_str().unwrap().to_string();

    // Relinking from 5s (start=4000ms) to a shorter 2s track clamps start_time_ms to 1000ms (1s min window) and reports clamped_trims.
    let relink_res = call_tool(
        &ctx,
        "batch_update_cues",
        &json!({
            "cue_ids": ["1.1"],
            "properties": { "file_path": wav_2s.to_string_lossy() }
        }),
    )
    .expect("relink preserves and clamps");
    assert_eq!(relink_res["clamped_trims"][0]["new_start_time_ms"], 1000);
    let show_after_relink = call_tool(&ctx, "get_show_state", &json!({})).unwrap();
    assert_eq!(show_after_relink["cue_lists"][0]["cues"][1]["start_time_ms"], 1000);
    assert_eq!(show_after_relink["cue_lists"][0]["cues"][1]["clip_duration_ms"], 1000);

    // Out-of-range start_time_ms (256533 on 2000ms file) is rejected with Invalid clip range.
    let range_err = call_tool(
        &ctx,
        "batch_update_cues",
        &json!({
            "cue_ids": ["1.1"],
            "properties": { "start_time_ms": 256_533 }
        }),
    )
    .expect_err("out-of-range start_time_ms must be rejected");
    assert!(range_err.contains("Invalid clip range"), "unexpected error: {range_err}");
    let unchanged_state = call_tool(&ctx, "get_show_state", &json!({})).unwrap();
    assert_eq!(unchanged_state["cue_lists"][0]["cues"][1]["start_time_ms"], 1000);
    assert_eq!(unchanged_state["cue_lists"][0]["cues"][1]["clip_duration_ms"], 1000);

    // Compact get_show_state omits `notes` and duplicate `type`, and Fade cue omits `file_duration_ms`/`clip_duration_ms`.
    let memo_c = &unchanged_state["cue_lists"][0]["cues"][0];
    let fade_c = &unchanged_state["cue_lists"][0]["cues"][2];
    assert!(memo_c.get("notes").is_none());
    assert!(memo_c.get("type").is_none());
    assert!(fade_c.get("file_duration_ms").is_none());
    assert!(fade_c.get("clip_duration_ms").is_none());

    // Unknown get_show_state argument is rejected with a clear error.
    let unknown_err = call_tool(&ctx, "get_show_state", &json!({ "bogus_flag": true }))
        .expect_err("unknown parameter must be rejected");
    assert!(unknown_err.contains("Unknown parameter"));

    // Secondary list creation in apply_show_plan keeps active_cue_list_id on Main Show by default.
    let fault_plan = call_tool(
        &ctx,
        "apply_show_plan",
        &json!({
            "cue_list_name": "ZZ Fault Test",
            "cues": [{ "cue_type": "memo", "number": "T1", "name": "Test Memo" }]
        }),
    )
    .expect("secondary list plan succeeds");
    assert_eq!(fault_plan["active_cue_list_id"], main_list_id);
    assert_eq!(fault_plan["active_cue_list_changed"], false);

    // Cross-list set_playhead finds "T1" on "ZZ Fault Test" and switches active list automatically.
    let ph_switch = call_tool(
        &ctx,
        "transport_control",
        &json!({ "action": "set_playhead", "cue_id": "T1" }),
    )
    .expect("cross-list set_playhead succeeds");
    assert_eq!(ph_switch["active_cue_list_changed"], true);

    // Switch back to cue 1.1 on Main Show, GO memo 0 -> stays standby, GO 1.1 -> active_cues + playhead_time_ms,
    // GO 1.2 -> fading_to_stop, and GO past end -> end_of_list: true.
    call_tool(&ctx, "transport_control", &json!({ "action": "set_playhead", "cue_id": "0" })).unwrap();
    let go_memo = call_tool(&ctx, "transport_control", &json!({ "action": "go" })).unwrap();
    assert!(go_memo.get("stopped").is_none(), "empty stopped is omitted");
    let state_after_memo = call_tool(&ctx, "get_show_state", &json!({})).unwrap();
    assert_eq!(state_after_memo["cue_lists"][0]["cues"][0]["state"], "standby", "Memo resets to standby");

    let go_audio = call_tool(&ctx, "transport_control", &json!({ "action": "go" })).unwrap();
    assert!(!go_audio["triggered"].as_array().unwrap().is_empty());
    let live_state = call_tool(&ctx, "get_show_state", &json!({ "running_only": true })).unwrap();
    assert_eq!(live_state["active_cues"].as_array().unwrap().len(), 1);
    let pos_before = live_state["active_cues"][0]["playhead_time_ms"].as_u64().unwrap();
    assert!(live_state["active_cues"][0]["remaining_ms"].is_u64());

    // Editing start_time_ms mid-playback succeeds and preserves live playback position (no jump back to 500ms).
    call_tool(
        &ctx,
        "batch_update_cues",
        &json!({
            "cue_ids": ["1.1"],
            "properties": { "start_time_ms": 500 }
        }),
    )
    .expect("mid-playback start_time_ms update succeeds");
    let live_after_edit = call_tool(&ctx, "get_show_state", &json!({ "running_only": true })).unwrap();
    assert_eq!(live_after_edit["active_cues"].as_array().unwrap().len(), 1);
    let pos_after = live_after_edit["active_cues"][0]["playhead_time_ms"].as_u64().unwrap();
    assert!(pos_after >= pos_before, "expected no backwards jump: before={pos_before}, after={pos_after}");

    let go_fade = call_tool(&ctx, "transport_control", &json!({ "action": "go" })).unwrap();
    assert_eq!(go_fade["fading_to_stop"].as_array().unwrap().len(), 1);

    let go_eof = call_tool(&ctx, "transport_control", &json!({ "action": "go" })).unwrap();
    assert_eq!(go_eof["end_of_list"], true);
    assert_eq!(go_eof["triggered"], json!([]));

    call_tool(&ctx, "transport_control", &json!({ "action": "stop_all" })).unwrap();

    // Firing stop_at_end fade when target cue 1.1 is stopped does NOT report fading_to_stop.
    call_tool(&ctx, "transport_control", &json!({ "action": "set_playhead", "cue_id": "1.2" })).unwrap();
    let go_fade_stopped = call_tool(&ctx, "transport_control", &json!({ "action": "go" })).unwrap();
    assert!(
        go_fade_stopped.get("fading_to_stop").is_none(),
        "stopped target must not be reported in fading_to_stop: {go_fade_stopped}"
    );
    call_tool(&ctx, "transport_control", &json!({ "action": "stop_all" })).unwrap();

    // Duplicate cue list names (case-insensitive) are rejected on create and rename.
    let dup_create = call_tool(
        &ctx,
        "manage_cue_lists",
        &json!({ "action": "create", "name": "main show" }),
    )
    .expect_err("duplicate cue list name on create must fail");
    assert!(dup_create.contains("already exists"), "unexpected error: {dup_create}");
    let dup_rename = call_tool(
        &ctx,
        "manage_cue_lists",
        &json!({ "action": "rename", "cue_list_name": "ZZ Fault Test", "name": "MAIN SHOW" }),
    )
    .expect_err("duplicate cue list name on rename must fail");
    assert!(dup_rename.contains("already exists"), "unexpected error: {dup_rename}");

    // Missing file error names cue number, ref, and name.
    let bad_err = call_tool(
        &ctx,
        "apply_show_plan",
        &json!({
            "cues": [{
                "cue_type": "audio",
                "number": "7.1",
                "ref": "missing_intro",
                "name": "Missing Intro Track",
                "file_path": dir.join("does_not_exist.wav").to_string_lossy()
            }]
        }),
    )
    .expect_err("missing audio must fail");
    assert!(bad_err.contains("7.1"), "expected cue number in {bad_err}");
    assert!(bad_err.contains("missing_intro"), "expected ref in {bad_err}");
    assert!(bad_err.contains("Missing Intro Track"), "expected cue name in {bad_err}");

    // UISDK roundtrip: simulate an attached WebView listener completing `ui-sdk-request`.
    let mut ui_ctx = ctx.clone();
    let ui_ctx_for_sink = ui_ctx.clone();
    ui_ctx.event_sink = Some(std::sync::Arc::new(move |event, payload| {
        if event == "ui-sdk-request" {
            let req_id = payload["request_id"].as_str().unwrap().to_string();
            let kind = payload["kind"].as_str().unwrap().to_string();
            let c = ui_ctx_for_sink.clone();
            std::thread::spawn(move || {
                c.complete_ui_request(&req_id, Ok(json!({ "kind": kind, "activeTab": "time" })));
            });
        }
    }));
    let ui_snap = call_tool(&ui_ctx, "ui_inspect", &json!({})).expect("ui_inspect roundtrip succeeds");
    assert_eq!(ui_snap["activeTab"], "time");
    let ui_act = call_tool(
        &ui_ctx,
        "ui_action",
        &json!({ "action": "open_inspector_tab", "tab": "time" }),
    )
    .expect("ui_action roundtrip succeeds");
    assert_eq!(ui_act["kind"], "action");

    // open_workspace refuses to discard unsaved edits unless discard_unsaved: true is passed.
    let guard_path = dir.join("guard_test.inkue");
    call_tool(&ctx, "save_workspace", &json!({ "file_path": guard_path.to_string_lossy() })).unwrap();
    call_tool(
        &ctx,
        "batch_update_cues",
        &json!({ "cue_ids": ["1.1"], "properties": { "name": "Unsaved Rename" } }),
    )
    .unwrap();
    let guard_err = call_tool(
        &ctx,
        "open_workspace",
        &json!({ "file_path": guard_path.to_string_lossy() }),
    )
    .expect_err("open_workspace must guard unsaved edits");
    assert!(guard_err.contains("unsaved changes") || guard_err.contains("discard_unsaved"), "unexpected guard error: {guard_err}");
    let forced_open = call_tool(
        &ctx,
        "open_workspace",
        &json!({ "file_path": guard_path.to_string_lossy(), "discard_unsaved": true }),
    )
    .expect("open_workspace with discard_unsaved: true succeeds");
    assert_eq!(forced_open["discarded_unsaved_changes"], true);

    let _ = std::fs::remove_dir_all(dir);
}
