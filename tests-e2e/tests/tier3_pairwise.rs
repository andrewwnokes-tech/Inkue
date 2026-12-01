mod common;

use std::fs;
use std::time::Duration;

use inkue_lib::commands::device_cmds::apply_set_output_patch;
use inkue_lib::cue::audio_cue::AudioCue;
use inkue_lib::cue::group_cue::GroupCue;
use inkue_lib::cue::traits::Cue;
use inkue_lib::cue::types::{ContinueMode, CueState, FadeCurve, FadeSpec, GroupMode};
use inkue_lib::engine::device_manager::OutputPatch;
use inkue_lib::engine::voice::VoiceState;
use inkue_lib::engine::AudioEngine;
use inkue_lib::health;
use inkue_lib::show::cue_list::CueList;
use inkue_lib::show::transport::Transport;
use inkue_lib::show::Workspace;

// ===========================================================================
// Tier 3 — Cross-Feature Pairwise Combinations
// ===========================================================================

#[test]
fn t3_p1_dnd_mp3_to_per_cue_device_channel_assignment() {
    // F2 x F4 x F5: import real MP3s into CueList, assign distinct 2ch/8ch OutputPatches
    // and per-cue LevelMatrix crosspoints, verify metadata + routing readiness.
    let (_default_id, devices) = common::discover_devices();
    let dev_2ch = common::find_2ch_device(&devices).expect("need 2ch device");
    let dev_8ch = common::find_8ch_device(&devices).expect("need 8ch device");

    let p_a = OutputPatch::new("Stereo Main", dev_2ch.id, vec![0, 1]);
    let p_b = OutputPatch::new("Surround Pair", dev_8ch.id, vec![2, 3, 4, 5]);
    let (id_a, id_b) = (p_a.id, p_b.id);

    let engine = common::open_real_engine();
    let (ctx, _rx) = common::real_audio_context(engine, vec![p_a, p_b], Some(id_a));

    let f1 = common::sfx_dir().join("Boots Randolph - Yakety Sax (Benny Hill Theme).mp3");
    let f2 = common::audio_dir().join("AC-DC - Thunderstruck [Start 00-25].mp3");

    let mut c1 = common::loaded_audio_cue("Yakety", &f1, Some(id_a), &ctx);
    c1.level_matrix = Some(vec![vec![0.0, -60.0], vec![-60.0, 0.0]]);
    let mut c2 = common::loaded_audio_cue("Thunder", &f2, Some(id_b), &ctx);
    c2.level_matrix = Some(vec![
        vec![-60.0, -60.0, 0.0, -60.0],
        vec![-60.0, -60.0, -60.0, -3.0],
    ]);

    assert!(c1.file_duration().unwrap().as_secs_f64() > 100.0);
    assert!(c2.file_duration().unwrap().as_secs_f64() > 250.0);
    assert_eq!(ctx.resolve_patch(c1.output_patch_id).unwrap().id, id_a);
    assert_eq!(ctx.resolve_patch(c2.output_patch_id).unwrap().id, id_b);
}

#[test]
fn t3_p2_per_cue_device_channel_to_concurrent_multi_output_playback() {
    // F4 x F5 x F6: 4 cues with distinct devices + channels/matrices play concurrently.
    let (_default_id, devices) = common::discover_devices();
    let dev_2ch = common::find_2ch_device(&devices).expect("need 2ch device");
    let dev_8ch = common::find_8ch_device(&devices).expect("need 8ch device");

    let p1 = OutputPatch::new("2ch-A", dev_2ch.id, vec![0, 1]);
    let p2 = OutputPatch::new("8ch-12", dev_8ch.id.clone(), vec![0, 1]);
    let p3 = OutputPatch::new("8ch-34", dev_8ch.id.clone(), vec![2, 3]);
    let p4 = OutputPatch::new("8ch-56", dev_8ch.id, vec![4, 5]);
    let (id1, id2, id3, id4) = (p1.id, p2.id, p3.id, p4.id);

    let engine = common::open_real_engine();
    let (ctx, _rx) = common::real_audio_context(engine.clone(), vec![p1, p2, p3, p4], None);
    let f1 = common::sfx_dir().join("Boots Randolph - Yakety Sax (Benny Hill Theme).mp3");
    let f2 = common::sfx_dir().join("Scott Schreer - NFL on FOX Theme.mp3");
    let f3 = common::sfx_dir().join("Merv Griffin - Jeopardy! Main Theme (Think!).mp3");
    let f4 = common::audio_dir().join("Mötley Crüe - Kickstart My Heart [Start 00-15].mp3");

    let mut cues = [
        common::loaded_audio_cue("Q1", &f1, Some(id1), &ctx),
        common::loaded_audio_cue("Q2", &f2, Some(id2), &ctx),
        common::loaded_audio_cue("Q3", &f3, Some(id3), &ctx),
        common::loaded_audio_cue("Q4", &f4, Some(id4), &ctx),
    ];
    cues[2].level_matrix = Some(vec![vec![0.0, -60.0], vec![-60.0, 0.0]]);

    for c in &mut cues {
        c.go(&ctx).expect("concurrent go");
    }
    for (idx, c) in cues.iter().enumerate() {
        let vid = c.voice_id().unwrap();
        let pos = common::wait_voice_advances(&engine, vid, 25, Duration::from_secs(2));
        assert!(pos >= 25, "cue {idx} failed to advance on multi-output playback");
    }
    let _ = engine.panic_stop_all();
}

#[test]
fn t3_p3_concurrent_multi_output_to_pause_resume_on_aux() {
    // F6 x F3: Start cue 1 on main + cue 2 on aux concurrently, pause cue 2 (aux),
    // verify cue 1 keeps advancing while cue 2 freezes, then resume cue 2.
    let (default_id, devices) = common::discover_devices();
    let main_id = default_id.clone().unwrap_or_else(|| devices[0].id.clone());
    let aux = common::find_aux_device(default_id.as_deref(), &devices).expect("need aux device");

    let p_main = OutputPatch::new("Main", main_id, vec![0, 1]);
    let p_aux = OutputPatch::new("Aux", aux.id, vec![0, 1]);
    let (id_m, id_a) = (p_main.id, p_aux.id);

    let engine = common::open_real_engine();
    let (ctx, _rx) = common::real_audio_context(engine.clone(), vec![p_main, p_aux], None);

    let f1 = common::sfx_dir().join("Boots Randolph - Yakety Sax (Benny Hill Theme).mp3");
    let f2 = common::sfx_dir().join("Scott Schreer - NFL on FOX Theme.mp3");
    let mut c_main = common::loaded_audio_cue("Main", &f1, Some(id_m), &ctx);
    let mut c_aux = common::loaded_audio_cue("Aux", &f2, Some(id_a), &ctx);

    c_main.go(&ctx).unwrap();
    c_aux.go(&ctx).unwrap();
    let v_main = c_main.voice_id().unwrap();
    let v_aux = c_aux.voice_id().unwrap();

    common::wait_voice_advances(&engine, v_main, 30, Duration::from_secs(2));
    common::wait_voice_advances(&engine, v_aux, 30, Duration::from_secs(2));

    c_aux.pause(&ctx).unwrap();
    std::thread::sleep(Duration::from_millis(70));
    let main_t0 = engine.voice_position_ms(v_main).unwrap();
    let aux_t0 = engine.voice_position_ms(v_aux).unwrap();

    std::thread::sleep(Duration::from_millis(200));
    let main_t1 = engine.voice_position_ms(v_main).unwrap();
    let aux_t1 = engine.voice_position_ms(v_aux).unwrap();

    if aux_t1 > aux_t0 + 20 {
        let _ = engine.panic_stop_all();
        panic!(
            "aux voice continued advancing while paused during multi-output playback: {aux_t0}ms -> {aux_t1}ms"
        );
    }
    assert!(
        main_t1 > main_t0 + 100,
        "main voice should keep running while aux voice is paused"
    );

    c_aux.resume(&ctx).unwrap();
    std::thread::sleep(Duration::from_millis(160));
    let aux_t2 = engine.voice_position_ms(v_aux).unwrap();
    let _ = engine.panic_stop_all();
    assert!(aux_t2 > aux_t1 + 40, "aux voice must resume advancing");
}

#[test]
fn t3_p4_concurrent_aux_playback_during_unrelated_patch_edit() {
    // F6 x F4: Play cue on aux device 1 while editing an unrelated patch for device 2
    // via real apply_set_output_patch(&mut ws, &engine, ...).
    let _guard = common::lock_health();
    let (default_id, devices) = common::discover_devices();
    let aux_devs: Vec<_> = devices
        .iter()
        .filter(|d| Some(d.id.as_str()) != default_id.as_deref())
        .collect();
    assert!(aux_devs.len() >= 2, "need >= 2 aux devices");

    let engine = common::open_real_engine();
    let mut ws = Workspace::new("LiveEdit");
    let live_id = apply_set_output_patch(
        &mut ws,
        &engine,
        None,
        "Live Aux".into(),
        aux_devs[0].id.clone(),
        vec![0, 1],
    );
    let other_id = apply_set_output_patch(
        &mut ws,
        &engine,
        None,
        "Edit Aux".into(),
        aux_devs[1].id.clone(),
        vec![0, 1],
    );

    let (ctx, _rx) = common::real_audio_context(engine.clone(), ws.output_patches.clone(), None);
    let f = common::sfx_dir().join("Merv Griffin - Wheel of Fortune Theme (Changing Keys).mp3");
    let mut cue = common::loaded_audio_cue("LiveAux", &f, Some(live_id), &ctx);
    cue.go(&ctx).unwrap();
    let vid = cue.voice_id().unwrap();
    let pos1 = common::wait_voice_advances(&engine, vid, 30, Duration::from_secs(2));
    assert_eq!(engine.voice_state(vid), Some(VoiceState::Playing));

    // Invoke real command handler to edit unrelated patch on aux_devs[1] while aux_devs[0] plays
    apply_set_output_patch(
        &mut ws,
        &engine,
        Some(&other_id.to_string()),
        "Renamed Unrelated".into(),
        aux_devs[1].id.clone(),
        vec![0],
    );

    std::thread::sleep(Duration::from_millis(100));
    assert_eq!(
        engine.voice_state(vid),
        Some(VoiceState::Playing),
        "live aux voice must remain Playing during unrelated apply_set_output_patch"
    );
    assert_eq!(
        engine.aux_stream_retired(&aux_devs[0].id),
        Some(false),
        "live aux stream must not be retired"
    );
    let pos2 = engine.voice_position_ms(vid).expect("live aux voice survives");
    let _ = engine.panic_stop_all();
    assert!(pos2 > pos1, "live aux voice must keep advancing ({pos1}ms -> {pos2}ms)");

    // Offline PCM check ensuring aux-1 keeps rendering non-zero audio when aux-2 patch changes
    let tmp = common::TempDir::new("t3_p4_offline");
    let wav = tmp.path().join("tone.wav");
    common::write_wav_pcm16(&wav, &common::sine(440.0, 0.5, 48_000, 2), 2, 48_000);
    let (off_eng, _main_sink) = AudioEngine::new_offline(48_000, 2, Some("main"));
    let mut ws_off = Workspace::new("OffLiveEdit");
    let off_live_id = apply_set_output_patch(&mut ws_off, &off_eng, None, "L".into(), "aux-1".into(), vec![0, 1]);
    let off_other_id = apply_set_output_patch(&mut ws_off, &off_eng, None, "O".into(), "aux-2".into(), vec![0, 1]);
    let mut sink_live = off_eng.attach_offline_aux("aux-1", 48_000, 2);
    let _sink_other = off_eng.attach_offline_aux("aux-2", 48_000, 2);
    let (off_ctx, _rx2) = common::real_audio_context(off_eng.clone(), ws_off.output_patches.clone(), None);
    let mut off_cue = common::loaded_audio_cue("OffLive", &wav, Some(off_live_id), &off_ctx);
    off_cue.volume_db = 0.0;
    off_cue.go(&off_ctx).unwrap();
    let off_vid = off_cue.voice_id().unwrap();
    let _ = sink_live.render_frames(480);
    apply_set_output_patch(&mut ws_off, &off_eng, Some(&off_other_id.to_string()), "O2".into(), "aux-2".into(), vec![0]);
    let pcm = sink_live.render_frames(480);
    assert_eq!(off_eng.voice_state(off_vid), Some(VoiceState::Playing));
    assert!(common::peak_abs(&pcm) > 0.1, "offline aux-1 must continue rendering PCM");
}

#[test]
fn t3_p5_multi_cue_routing_to_save_reload_workspace_roundtrip() {
    // F4 x F5 x F7: Build multi-device + multi-channel show, save, reload in fresh workspace, play.
    let tmp = common::TempDir::new("t3_p5_roundtrip");
    let show_path = tmp.path().join("roundtrip.inkue");
    let (_default_id, devices) = common::discover_devices();
    let dev_2ch = common::find_2ch_device(&devices).expect("need 2ch");
    let dev_8ch = common::find_8ch_device(&devices).expect("need 8ch");

    let mut ws = Workspace::new("Roundtrip");
    let p1 = OutputPatch::new("Main", dev_2ch.id, vec![0, 1]);
    let p2 = OutputPatch::new("Surround", dev_8ch.id, vec![2, 3, 4, 5]);
    let (id1, id2) = (p1.id, p2.id);
    ws.output_patches = vec![p1, p2];
    ws.default_output_patch_id = Some(id1);

    let f1 = common::sfx_dir().join("Boots Randolph - Yakety Sax (Benny Hill Theme).mp3");
    let f2 = common::audio_dir().join("David Guetta feat. Sia - Titanium [Start 00-58].mp3");

    let mut c1 = AudioCue::new();
    c1.set_name("C1".into());
    c1.file_path = Some(f1);
    c1.volume_db = -48.0;
    c1.output_patch_id = Some(id1);

    let mut c2 = AudioCue::new();
    c2.set_name("C2".into());
    c2.file_path = Some(f2);
    c2.volume_db = -48.0;
    c2.output_patch_id = Some(id2);
    c2.level_matrix = Some(vec![
        vec![-60.0, 0.0, -60.0, -60.0],
        vec![-60.0, -60.0, 0.0, -60.0],
    ]);

    ws.active_cue_list_mut().unwrap().push(Box::new(c1));
    ws.active_cue_list_mut().unwrap().push(Box::new(c2));
    ws.save(Some(show_path.clone())).unwrap();

    let mut reloaded = Workspace::load(show_path, &common::full_registry()).unwrap();
    let engine = common::open_real_engine();
    let (ctx, _rx) = common::real_audio_context(
        engine.clone(),
        reloaded.output_patches.clone(),
        reloaded.default_output_patch_id,
    );
    let cl = reloaded.active_cue_list_mut().unwrap();
    for c in &mut cl.cues {
        c.load(&ctx).expect("load after reload");
        c.go(&ctx).expect("go after reload");
    }
    let v0 = cl.cues[0].playing_voice_id().unwrap();
    let v1 = cl.cues[1].playing_voice_id().unwrap();
    assert!(common::wait_voice_advances(&engine, v0, 20, Duration::from_secs(2)) >= 20);
    assert!(common::wait_voice_advances(&engine, v1, 20, Duration::from_secs(2)) >= 20);
    let _ = engine.panic_stop_all();
}

#[test]
fn t3_p6_absent_device_workspace_load_to_fallback_playback() {
    // F7 x F8 x F3: Load workspace whose OutputPatch points to an absent/unplugged GUID,
    // trigger via Transport::go, verify alert raised and playback falls back cleanly.
    let _guard = common::lock_health();
    common::clear_health_prefix("output-patch-device");

    let tmp = common::TempDir::new("t3_p6_absent");
    let show_path = tmp.path().join("absent_dev.inkue");
    let mut ws = Workspace::new("AbsentShow");
    let absent_patch = OutputPatch::new("Missing USB", common::ABSENT_NOTPRESENT_DANTE, vec![0, 1]);
    let pid = absent_patch.id;
    ws.output_patches.push(absent_patch);

    let mut cue = AudioCue::new();
    cue.file_path = Some(common::sfx_dir().join("Boots Randolph - Yakety Sax (Benny Hill Theme).mp3"));
    cue.volume_db = -48.0;
    cue.output_patch_id = Some(pid);
    ws.active_cue_list_mut().unwrap().push(Box::new(cue));
    ws.save(Some(show_path.clone())).unwrap();

    let mut loaded = Workspace::load(show_path, &common::full_registry()).unwrap();
    let engine = common::open_real_engine();
    let (ctx, _rx) = common::real_audio_context(
        engine.clone(),
        loaded.output_patches.clone(),
        loaded.default_output_patch_id,
    );
    let cl = loaded.active_cue_list_mut().unwrap();
    cl.cues[0].load(&ctx).unwrap();

    let mut transport = Transport::new(ctx);
    transport.go(cl).expect("Transport::go must succeed via main fallback");
    let vid = cl.cues[0].playing_voice_id().unwrap();
    assert!(common::wait_voice_advances(&engine, vid, 20, Duration::from_secs(2)) >= 20);
    let _ = transport.hard_stop_all(cl);

    let expected_key = format!("output-patch-device:{}", common::ABSENT_NOTPRESENT_DANTE);
    assert!(
        health::snapshot()
            .iter()
            .any(|a| a.key == expected_key),
        "expected exact alert '{expected_key}'"
    );
}

#[test]
fn t3_p7_mixed_44100_48000_mp3_concurrent_fade_and_hard_stop() {
    // F1 x F3 x F6: Concurrent 44.1 kHz MP3 + 48 kHz MP3 with fade-in + Transport::hard_stop_all.
    let engine = common::open_real_engine();
    let (ctx, _rx) = common::real_audio_context(engine.clone(), Vec::new(), None);
    let f44 = common::audio_dir().join("The White Stripes - Seven Nation Army [Start 00-00].mp3");
    let f48 = common::audio_dir().join("AC-DC - Thunderstruck [Start 00-25].mp3");

    let mut c1 = common::loaded_audio_cue("44k", &f44, None, &ctx);
    c1.fade_in = Some(FadeSpec {
        duration_ms: 150,
        curve: FadeCurve::Linear,
    });
    c1.set_continue_mode(ContinueMode::AutoContinue);
    let mut c2 = common::loaded_audio_cue("48k", &f48, None, &ctx);
    c2.fade_in = Some(FadeSpec {
        duration_ms: 150,
        curve: FadeCurve::Exponential,
    });

    let mut cl = CueList::new("MixedSR");
    let (id1, id2) = (c1.id(), c2.id());
    cl.push(Box::new(c1));
    cl.push(Box::new(c2));

    let mut transport = Transport::new(ctx);
    let res = transport.go(&mut cl).expect("AutoContinue chains both");
    assert_eq!(res.triggered, vec![id1, id2]);
    std::thread::sleep(Duration::from_millis(180));
    transport.hard_stop_all(&mut cl).expect("hard_stop_all");
    assert_eq!(cl.get(&id1).unwrap().state(), CueState::Standby);
    assert_eq!(cl.get(&id2).unwrap().state(), CueState::Standby);
}

#[test]
fn t3_p8_corrupt_drop_alongside_valid_mp3_drop_partial_recovery() {
    // F1 x F2 x F3: Loading a corrupt MP3 fails cleanly without breaking sibling valid MP3 cues.
    let tmp = common::TempDir::new("t3_p8_partial");
    let corrupt = tmp.path().join("corrupt.mp3");
    fs::write(&corrupt, b"NOT_AN_MP3_STREAM").unwrap();
    let valid = common::sfx_dir().join("Turbo Street Funk - The Price Is Right Losing Horn.mp3");

    let engine = common::open_real_engine();
    let (ctx, _rx) = common::real_audio_context(engine.clone(), Vec::new(), None);

    let mut bad_cue = AudioCue::new();
    bad_cue.file_path = Some(corrupt);
    assert!(bad_cue.load(&ctx).is_err());

    let good_cue = common::loaded_audio_cue("Good", &valid, None, &ctx);
    let good_id = good_cue.id();
    let mut cl = CueList::new("Partial");
    cl.push(Box::new(bad_cue));
    cl.push(Box::new(good_cue));

    let mut transport = Transport::new(ctx);
    assert!(transport.go(&mut cl).is_err(), "broken cue returns Err on go");
    transport
        .go_by_id(&mut cl, &good_id)
        .expect("valid sibling cue must still play cleanly");
    let vid = cl.get(&good_id).unwrap().playing_voice_id().unwrap();
    assert!(common::wait_voice_advances(&engine, vid, 20, Duration::from_secs(2)) >= 20);
    let _ = transport.hard_stop_all(&mut cl);
}

#[test]
fn t3_p9_hidpi_drop_into_group_and_auto_continue_multi_device() {
    // F2 x F3 x F4: Simultaneous GroupCue with children on distinct output devices + AutoContinue.
    let (default_id, devices) = common::discover_devices();
    let main_id = default_id.clone().unwrap_or_else(|| devices[0].id.clone());
    let aux = common::find_aux_device(default_id.as_deref(), &devices).expect("need aux device");

    let p_main = OutputPatch::new("Main", main_id, vec![0, 1]);
    let p_aux = OutputPatch::new("Aux", aux.id, vec![0, 1]);
    let (id_m, id_a) = (p_main.id, p_aux.id);

    let engine = common::open_real_engine();
    let (ctx, _rx) = common::real_audio_context(engine.clone(), vec![p_main, p_aux], None);

    let f1 = common::sfx_dir().join("Boots Randolph - Yakety Sax (Benny Hill Theme).mp3");
    let f2 = common::sfx_dir().join("Scott Schreer - NFL on FOX Theme.mp3");
    let f3 = common::sfx_dir().join("Merv Griffin - Jeopardy! Main Theme (Think!).mp3");

    let c1 = common::loaded_audio_cue("G_Main", &f1, Some(id_m), &ctx);
    let c2 = common::loaded_audio_cue("G_Aux", &f2, Some(id_a), &ctx);

    let mut group = GroupCue::new();
    group.set_name("SimulGroup".into());
    group.mode = GroupMode::Simultaneous;
    group.set_continue_mode(ContinueMode::AutoContinue);
    group.children.push(Box::new(c1));
    group.children.push(Box::new(c2));

    let c3 = common::loaded_audio_cue("AfterGroup", &f3, Some(id_m), &ctx);
    let (gid, c3_id) = (group.id(), c3.id());

    let mut cl = CueList::new("GroupChain");
    cl.push(Box::new(group));
    cl.push(Box::new(c3));

    let mut transport = Transport::new(ctx);
    let res = transport.go(&mut cl).expect("group + AutoContinue");
    assert_eq!(res.triggered, vec![gid, c3_id]);

    let group_voices = cl.get(&gid).unwrap().all_voice_ids();
    assert_eq!(group_voices.len(), 2);
    for vid in group_voices {
        assert!(common::wait_voice_advances(&engine, vid, 20, Duration::from_secs(2)) >= 20);
    }
    let _ = transport.hard_stop_all(&mut cl);
}
