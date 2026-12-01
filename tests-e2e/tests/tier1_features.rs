mod common;

use std::fs;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use inkue_lib::cue::audio_cue::AudioCue;
use inkue_lib::cue::media_decode::decode_audio_track;
use inkue_lib::cue::traits::Cue;
use inkue_lib::cue::types::{db_to_linear, CueState, FadeCurve, FadeSpec};
use inkue_lib::cue::validation::ValidationContext;
use inkue_lib::engine::device_manager::{
    enumerate_output_devices, run_bounded, OutputPatch, ENUM_TIMEOUT,
};
use inkue_lib::engine::ring_command::AudioStatus;
use inkue_lib::engine::voice::{LevelMatrix, Voice, VoiceState, MATRIX_INPUTS, MATRIX_OUTPUTS};
use inkue_lib::engine::AudioEngine;
use inkue_lib::health::{self, HealthLevel};
use inkue_lib::preferences::MachineAudioConfig;
use inkue_lib::show::cue_list::CueList;
use inkue_lib::show::transport::Transport;
use inkue_lib::show::Workspace;

// ===========================================================================
// F1 — MP3 Import & 3-Tier Audio Decoding (Tier 1)
// ===========================================================================

#[test]
fn t1_f1_decode_renatus_sfx_mp3s() {
    let mp3s = common::list_files_with_ext(&common::sfx_dir(), "mp3");
    assert_eq!(
        mp3s.len(),
        8,
        "Expected 8 MP3 files in {}",
        common::sfx_dir().display()
    );

    for path in mp3s {
        let p = path.clone();
        let decoded = common::with_timeout(15, &format!("decode {}", path.display()), move || {
            decode_audio_track(&p)
        })
        .unwrap_or_else(|e| panic!("decode failed for {}: {e}", path.display()))
        .unwrap_or_else(|| panic!("no audio track in {}", path.display()));

        let (samples, ch, sr) = decoded;
        assert_eq!(ch, 2, "expected stereo for {}", path.display());
        assert!(sr == 44_100 || sr == 48_000, "unexpected sr {sr} for {}", path.display());
        assert!(!samples.is_empty(), "empty PCM for {}", path.display());
        assert!(
            common::peak_abs(&samples) > 0.01,
            "unexpectedly silent PCM for {}",
            path.display()
        );
    }
}

#[test]
fn t1_f1_decode_renatus_audio_subset_cbr_vbr() {
    let subset = [
        ("Randall cloud - - Oreo Wonderfilled Grammy Commercial [Start 00-00].mp3", 44_100u32),
        ("AC-DC - Thunderstruck [Start 00-25].mp3", 48_000),
        ("The White Stripes - Seven Nation Army [Start 00-00].mp3", 44_100),
        ("Macklemore & Ryan Lewis feat. Ray Dalton - Can't Hold Us [Start 01-25].mp3", 44_100),
        ("David Guetta feat. Sia - Titanium [Start 00-58].mp3", 48_000),
    ];

    for (name, expected_sr) in subset {
        let path = common::audio_dir().join(name);
        assert!(path.exists(), "missing fixture {}", path.display());
        let p = path.clone();
        let (samples, ch, sr) = common::with_timeout(15, name, move || decode_audio_track(&p))
            .unwrap_or_else(|e| panic!("decode failed for {name}: {e}"))
            .unwrap_or_else(|| panic!("no audio track in {name}"));
        assert_eq!(ch, 2, "expected 2ch for {name}");
        assert_eq!(sr, expected_sr, "sample rate mismatch for {name}");
        assert!(common::peak_abs(&samples) > 0.01, "silent PCM for {name}");
    }
}

#[test]
fn t1_f1_decode_wav_44_48_96khz() {
    let wavs = [
        ("Vinyl Stop - 01.wav", 44_100u32),
        ("Wrong Answer Buzzer - 01.wav", 48_000),
        ("Orchestral Phrase - 02.wav", 96_000),
    ];

    for (name, expected_sr) in wavs {
        let path = common::sfx_dir().join(name);
        assert!(path.exists(), "missing WAV fixture {}", path.display());
        let p = path.clone();
        let (samples, ch, sr) = common::with_timeout(10, name, move || decode_audio_track(&p))
            .unwrap_or_else(|e| panic!("WAV decode failed for {name}: {e}"))
            .unwrap_or_else(|| panic!("no audio track in {name}"));
        assert_eq!(ch, 2, "expected 2ch for {name}");
        assert_eq!(sr, expected_sr, "WAV sample rate mismatch for {name}");
        assert!(common::peak_abs(&samples) > 0.01, "silent WAV for {name}");
    }
}

#[test]
fn t1_f1_duration_accuracy_vs_expected() {
    let fixtures = [
        common::sfx_dir().join("Turbo Street Funk - The Price Is Right Losing Horn.mp3"),
        common::sfx_dir().join("Boots Randolph - Yakety Sax (Benny Hill Theme).mp3"),
        common::audio_dir().join("AC-DC - Thunderstruck [Start 00-25].mp3"),
        common::sfx_dir().join("Orchestral Phrase - 02.wav"),
    ];

    for path in fixtures {
        let expected_secs = common::ffprobe_duration_secs(&path);
        let p = path.clone();
        let (samples, ch, sr) = common::with_timeout(15, "duration oracle", move || {
            decode_audio_track(&p)
        })
        .unwrap()
        .unwrap();
        let actual_secs = samples.len() as f64 / ch as f64 / sr as f64;
        let diff = (actual_secs - expected_secs).abs();
        assert!(
            diff <= 0.25,
            "duration mismatch for {}: actual={actual_secs:.3}s vs ffprobe={expected_secs:.3}s (diff={diff:.3}s)",
            path.display()
        );
    }
}

#[test]
fn t1_f1_audio_cue_load_populates_metadata() {
    let engine = common::open_real_engine();
    let (ctx, _rx) = common::real_audio_context(engine.clone(), Vec::new(), None);
    let path = common::sfx_dir().join("Merv Griffin - Jeopardy! Main Theme (Think!).mp3");

    let mut cue = AudioCue::new();
    cue.file_path = Some(path.clone());
    cue.load(&ctx).expect("AudioCue::load should succeed");

    let file_dur = cue.file_duration().expect("file_duration populated");
    let dur = cue.duration().expect("duration populated");
    assert!(file_dur.as_secs_f64() > 100.0);
    assert_eq!(file_dur, dur);
    assert_eq!(cue.media_file_path(), Some(path.as_path()));
    let (samples, ch, sr, extracted_dur) = cue
        .extract_decoded_audio()
        .expect("extract_decoded_audio populated");
    assert!(!samples.is_empty());
    assert_eq!(ch, 2);
    assert_eq!(sr, 44_100);
    assert_eq!(extracted_dur, file_dur);
}

#[test]
fn t1_f1_peak_rms_waveform_non_silent() {
    let engine = common::open_real_engine();
    let (ctx, _rx) = common::real_audio_context(engine, Vec::new(), None);
    let path = common::sfx_dir().join("Boots Randolph - Yakety Sax (Benny Hill Theme).mp3");

    let cue = common::loaded_audio_cue("Yakety", &path, None, &ctx);
    let peaks = cue.waveform_peaks(100).expect("waveform peaks");
    assert_eq!(peaks.len(), 100);
    assert!(peaks.iter().all(|&p| (0.0..=1.5).contains(&p)));
    assert!(
        peaks.iter().any(|&p| p > 0.05),
        "expected non-silent waveform peaks"
    );
}

// ===========================================================================
// F3 — Cue List Lifecycle, Transport, Pause/Stop & SRC Phase (Tier 1)
// ===========================================================================

#[test]
fn t1_f3_cue_add_go_complete_lifecycle() {
    let tmp = common::TempDir::new("t1_f3_lifecycle");
    let wav_path = tmp.path().join("short.wav");
    let pcm = common::sine(440.0, 0.12, 48_000, 2);
    common::write_wav_pcm16(&wav_path, &pcm, 2, 48_000);

    let engine = common::open_real_engine();
    let (ctx, _rx) = common::real_audio_context(engine.clone(), Vec::new(), None);
    let mut list = CueList::new("Show");

    let mut cue = common::loaded_audio_cue("ShortTone", &wav_path, None, &ctx);
    cue.volume_db = -48.0;
    let cue_id = cue.id();
    list.push(Box::new(cue));
    assert_eq!(list.playhead_cue_id, Some(cue_id));

    let mut transport = Transport::new(ctx);
    let res = transport.go(&mut list).expect("Transport::go");
    assert_eq!(res.triggered, vec![cue_id]);
    assert_eq!(list.get(&cue_id).unwrap().state(), CueState::Running);

    let mut completed_voice = false;
    let deadline = Instant::now() + Duration::from_secs(3);
    while Instant::now() < deadline {
        for st in engine.drain_status() {
            if matches!(st, AudioStatus::Completed { .. }) {
                completed_voice = true;
            }
        }
        if completed_voice {
            break;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    let _ = engine.panic_stop_all();
    assert!(completed_voice, "short audio voice should emit AudioStatus::Completed");
}

#[test]
fn t1_f3_pause_and_resume_primary_voice() {
    let engine = common::open_real_engine();
    let (ctx, _rx) = common::real_audio_context(engine.clone(), Vec::new(), None);
    let path = common::sfx_dir().join("Scott Schreer - NFL on FOX Theme.mp3");

    let mut list = CueList::new("MainPause");
    let cue = common::loaded_audio_cue("NFL", &path, None, &ctx);
    let cue_id = cue.id();
    list.push(Box::new(cue));

    let mut transport = Transport::new(ctx);
    transport.go(&mut list).expect("go");
    let vid = list
        .get(&cue_id)
        .unwrap()
        .playing_voice_id()
        .expect("voice_id");

    let pos_running = common::wait_voice_advances(&engine, vid, 40, Duration::from_secs(2));
    assert!(pos_running >= 40, "expected primary voice to advance, got {pos_running}ms");

    transport.pause_cue(&mut list, &cue_id).expect("pause_cue");
    assert_eq!(list.get(&cue_id).unwrap().state(), CueState::Paused);
    std::thread::sleep(Duration::from_millis(80));
    let pos_paused_1 = engine.voice_position_ms(vid).unwrap();
    std::thread::sleep(Duration::from_millis(160));
    let pos_paused_2 = engine.voice_position_ms(vid).unwrap();
    assert_eq!(
        pos_paused_1, pos_paused_2,
        "paused primary voice must freeze frame_pos ({pos_paused_1} vs {pos_paused_2})"
    );

    transport.resume_cue(&mut list, &cue_id).expect("resume_cue");
    assert_eq!(list.get(&cue_id).unwrap().state(), CueState::Running);
    std::thread::sleep(Duration::from_millis(150));
    let pos_resumed = engine.voice_position_ms(vid).unwrap();
    let _ = transport.hard_stop_all(&mut list);
    assert!(
        pos_resumed > pos_paused_2 + 40,
        "resumed primary voice must advance past {pos_paused_2}ms, got {pos_resumed}ms"
    );
}

#[test]
fn t1_f3_soft_stop_and_hard_stop_all() {
    let engine = common::open_real_engine();
    let (ctx, _rx) = common::real_audio_context(engine.clone(), Vec::new(), None);
    let p1 = common::sfx_dir().join("Boots Randolph - Yakety Sax (Benny Hill Theme).mp3");
    let p2 = common::sfx_dir().join("Merv Griffin - Wheel of Fortune Theme (Changing Keys).mp3");

    let mut list = CueList::new("Stops");
    let c1 = common::loaded_audio_cue("C1", &p1, None, &ctx);
    let c2 = common::loaded_audio_cue("C2", &p2, None, &ctx);
    let id1 = c1.id();
    let id2 = c2.id();
    list.push(Box::new(c1));
    list.push(Box::new(c2));

    let mut transport = Transport::new(ctx);
    transport.go_by_id(&mut list, &id1).unwrap();
    transport.go_by_id(&mut list, &id2).unwrap();
    assert_eq!(list.get(&id1).unwrap().state(), CueState::Running);
    assert_eq!(list.get(&id2).unwrap().state(), CueState::Running);

    transport.stop_all(&mut list).expect("stop_all");
    assert_eq!(list.get(&id1).unwrap().state(), CueState::Standby);
    assert_eq!(list.get(&id2).unwrap().state(), CueState::Standby);

    transport.go_by_id(&mut list, &id1).unwrap();
    transport.go_by_id(&mut list, &id2).unwrap();
    transport.hard_stop_all(&mut list).expect("hard_stop_all");
    assert_eq!(list.get(&id1).unwrap().state(), CueState::Standby);
    assert_eq!(list.get(&id2).unwrap().state(), CueState::Standby);
}

#[test]
fn t1_f3_double_go_protection_and_go_cue() {
    let engine = common::open_real_engine();
    let (ctx, _rx) = common::real_audio_context(engine.clone(), Vec::new(), None);
    let p1 = common::sfx_dir().join("Boots Randolph - Yakety Sax (Benny Hill Theme).mp3");
    let p2 = common::sfx_dir().join("Scott Schreer - NFL on FOX Theme.mp3");

    let mut list = CueList::new("GoById");
    let c1 = common::loaded_audio_cue("C1", &p1, None, &ctx);
    let c2 = common::loaded_audio_cue("C2", &p2, None, &ctx);
    let id1 = c1.id();
    let id2 = c2.id();
    list.push(Box::new(c1));
    list.push(Box::new(c2));

    let mut transport = Transport::new(ctx.clone());
    // Playhead is at id1, fire id2 directly via go_by_id
    let res = transport.go_by_id(&mut list, &id2).expect("go_by_id");
    assert_eq!(res.triggered, vec![id2]);
    assert_eq!(list.get(&id2).unwrap().state(), CueState::Running);
    let vid_before = list.get(&id2).unwrap().playing_voice_id();

    // Duplicate cue.go() while already Running must be an idempotent no-op
    list.get_mut(&id2).unwrap().go(&ctx).expect("idempotent duplicate go");
    assert_eq!(list.get(&id2).unwrap().playing_voice_id(), vid_before);
    assert_eq!(list.get(&id1).unwrap().state(), CueState::Standby);

    let _ = transport.hard_stop_all(&mut list);
}

#[test]
fn t1_f3_clip_window_start_end_and_loop() {
    let engine = common::open_real_engine();
    let (ctx, _rx) = common::real_audio_context(engine.clone(), Vec::new(), None);
    let path = common::sfx_dir().join("Boots Randolph - Yakety Sax (Benny Hill Theme).mp3");

    let mut cue = common::loaded_audio_cue("Window", &path, None, &ctx);
    cue.start_time = Some(Duration::from_secs(10));
    cue.end_time = Some(Duration::from_secs(15));
    cue.loop_count = 2; // 3 total passes of 5s = 15s

    let dur = cue.duration().expect("duration");
    assert_eq!(dur, Duration::from_secs(15));

    cue.go(&ctx).expect("go with start_time");
    let vid = cue.voice_id().expect("voice_id");
    std::thread::sleep(Duration::from_millis(80));
    let pos_ms = engine.voice_position_ms(vid).unwrap_or(0);
    let _ = cue.hard_stop(&ctx);
    assert!(
        pos_ms >= 10_000,
        "voice must start at start_time=10000ms, got {pos_ms}ms"
    );
}

#[test]
fn t1_f3_fade_in_and_fade_out_gain_ramp() {
    let engine = common::open_real_engine();
    let (ctx, _rx) = common::real_audio_context(engine.clone(), Vec::new(), None);
    let path = common::sfx_dir().join("Merv Griffin - Jeopardy! Main Theme (Think!).mp3");

    let mut cue = common::loaded_audio_cue("Fades", &path, None, &ctx);
    cue.fade_in = Some(FadeSpec {
        duration_ms: 200,
        curve: FadeCurve::Linear,
    });
    cue.fade_out = Some(FadeSpec {
        duration_ms: 150,
        curve: FadeCurve::SCurve,
    });

    cue.go(&ctx).expect("go with fade_in");
    assert_eq!(cue.state(), CueState::Running);
    std::thread::sleep(Duration::from_millis(120));
    cue.stop(&ctx).expect("stop with fade_out");
    assert_eq!(cue.state(), CueState::Standby);
    std::thread::sleep(Duration::from_millis(200));
    let _ = engine.panic_stop_all();

    // Deterministic offline gain-ramp verification using AudioCue + OfflineRenderSink
    let tmp = common::TempDir::new("t1_f3_fade_offline");
    let wav = tmp.path().join("const_tone.wav");
    let const_pcm = vec![0.8_f32; 48_000 * 2]; // 1.0s constant amplitude stereo
    common::write_wav_pcm16(&wav, &const_pcm, 2, 48_000);

    let (off_eng, mut sink) = AudioEngine::new_offline(48_000, 2, None);
    let (off_ctx, _rx2) = common::real_audio_context(off_eng.clone(), Vec::new(), None);
    let mut off_cue = common::loaded_audio_cue("OfflineFades", &wav, None, &off_ctx);
    off_cue.volume_db = 0.0;
    off_cue.fade_in = Some(FadeSpec {
        duration_ms: 200,
        curve: FadeCurve::Linear,
    });
    off_cue.fade_out = Some(FadeSpec {
        duration_ms: 100,
        curve: FadeCurve::SCurve,
    });
    off_cue.go(&off_ctx).expect("offline go");

    // 200ms fade-in = 9600 frames -> render 10ms (480 frames) blocks
    let b_early = sink.render_frames(480);
    let _ = sink.render_frames(480 * 8);
    let b_mid = sink.render_frames(480);
    let _ = sink.render_frames(480 * 12);
    let b_full = sink.render_frames(480);

    let rms_early = common::channel_rms(&b_early, 2, 0);
    let rms_mid = common::channel_rms(&b_mid, 2, 0);
    let rms_full = common::channel_rms(&b_full, 2, 0);
    let expected_full = 0.8 * std::f32::consts::FRAC_1_SQRT_2;
    assert!(
        rms_early > 0.0 && rms_early < rms_mid && rms_mid < rms_full,
        "fade_in ramp must increase monotonically: early={rms_early:.4}, mid={rms_mid:.4}, full={rms_full:.4}"
    );
    assert!(
        (rms_full - expected_full).abs() < 0.02,
        "post-fade_in level should reach ~{expected_full:.4} (0.8 * sqrt(0.5) center pan), got {rms_full:.4}"
    );

    off_cue.stop(&off_ctx).expect("offline fade_out stop");
    let fo_early = sink.render_frames(480);
    let _ = sink.render_frames(480 * 4);
    let fo_late = sink.render_frames(480);
    let _ = sink.render_frames(480 * 8);
    let fo_done = sink.render_frames(480);
    let r_fo_early = common::channel_rms(&fo_early, 2, 0);
    let r_fo_late = common::channel_rms(&fo_late, 2, 0);
    let r_fo_done = common::channel_peak_abs(&fo_done, 2, 0);
    assert!(
        r_fo_early > r_fo_late && r_fo_late > r_fo_done,
        "fade_out ramp must decrease: early={r_fo_early:.4}, late={r_fo_late:.4}, done={r_fo_done:.4}"
    );
    assert_eq!(r_fo_done, 0.0, "post-fade_out output must be exact silence");
}

// ===========================================================================
// F4 — Per-Cue Output Device Selection & Patch Mgmt (Tier 1)
// ===========================================================================

#[test]
fn t1_f4_create_output_patch_assign_to_cue() {
    let (default_id, devices) = common::discover_devices();
    assert!(!devices.is_empty(), "need at least 1 output device");
    let dev_id = default_id.unwrap_or_else(|| devices[0].id.clone());

    let patch = OutputPatch::new("Main PA", dev_id, vec![0, 1]);
    let patch_id = patch.id;

    let engine = common::open_real_engine();
    let (ctx, _rx) = common::real_audio_context(engine, vec![patch.clone()], None);

    let mut cue = AudioCue::new();
    cue.output_patch_id = Some(patch_id);
    let resolved = ctx.resolve_patch(cue.output_patch_id).expect("resolve patch");
    assert_eq!(resolved.id, patch_id);
    assert_eq!(resolved.channels, vec![0, 1]);

    let vctx = ValidationContext {
        all_cue_ids: [cue.id()].into_iter().collect(),
        fixture_ids: Default::default(),
        fixture_group_ids: Default::default(),
        osc_patch_ids: Default::default(),
        output_patch_ids: [patch_id].into_iter().collect(),
        midi_ports: Vec::new(),
        video_output_ids: Default::default(),
        visual_cue_ids: Default::default(),
    };
    assert!(cue.validate(&vctx).is_empty());
}

#[test]
fn t1_f4_route_cues_to_distinct_2ch_and_8ch_devices() {
    let (_default_id, devices) = common::discover_devices();
    let dev_2ch = common::find_2ch_device(&devices)
        .expect("host must expose at least one active 2ch WASAPI device");
    let dev_8ch = common::find_8ch_device(&devices)
        .expect("host must expose at least one active 8ch WASAPI device");
    assert_ne!(dev_2ch.id, dev_8ch.id);

    let patch_a = OutputPatch::new("Stereo Out", dev_2ch.id.clone(), vec![0, 1]);
    let patch_b = OutputPatch::new("Surround Out", dev_8ch.id.clone(), vec![2, 3]);
    let pa_id = patch_a.id;
    let pb_id = patch_b.id;

    let engine = common::open_real_engine();
    let (ctx, _rx) = common::real_audio_context(
        engine.clone(),
        vec![patch_a, patch_b],
        Some(pa_id),
    );

    let p1 = common::sfx_dir().join("Boots Randolph - Yakety Sax (Benny Hill Theme).mp3");
    let p2 = common::sfx_dir().join("Scott Schreer - NFL on FOX Theme.mp3");
    let mut c1 = common::loaded_audio_cue("Dev2ch", &p1, Some(pa_id), &ctx);
    let mut c2 = common::loaded_audio_cue("Dev8ch", &p2, Some(pb_id), &ctx);

    c1.go(&ctx).expect("go cue 1 on 2ch device");
    c2.go(&ctx).expect("go cue 2 on 8ch device");
    let v1 = c1.voice_id().unwrap();
    let v2 = c2.voice_id().unwrap();

    let pos1 = common::wait_voice_advances(&engine, v1, 30, Duration::from_secs(2));
    let pos2 = common::wait_voice_advances(&engine, v2, 30, Duration::from_secs(2));
    let _ = engine.panic_stop_all();

    assert!(pos1 >= 30, "2ch device voice did not advance: {pos1}ms");
    assert!(pos2 >= 30, "8ch device voice did not advance: {pos2}ms");
}

#[test]
fn t1_f4_update_output_patch_device_id() {
    let (default_id, devices) = common::discover_devices();
    let aux = common::find_aux_device(default_id.as_deref(), &devices)
        .expect("need >= 2 WASAPI output devices");
    let main_id = default_id.unwrap_or_else(|| devices[0].id.clone());

    let mut ws = Workspace::new("PatchUpdate");
    let mut patch = OutputPatch::new("Swappable", main_id, vec![0, 1]);
    let patch_id = patch.id;
    patch.device_id = aux.id.clone();
    ws.output_patches.push(patch);

    let engine = common::open_real_engine();
    let (ctx, _rx) = common::real_audio_context(engine.clone(), ws.output_patches.clone(), None);
    let resolved = ctx.resolve_patch(Some(patch_id)).unwrap();
    assert_eq!(resolved.device_id, aux.id);

    let path = common::sfx_dir().join("Boots Randolph - Yakety Sax (Benny Hill Theme).mp3");
    let mut cue = common::loaded_audio_cue("Swapped", &path, Some(patch_id), &ctx);
    cue.go(&ctx).expect("go on updated patch device");
    let v = cue.voice_id().unwrap();
    let pos = common::wait_voice_advances(&engine, v, 30, Duration::from_secs(2));
    let _ = engine.panic_stop_all();
    assert!(pos >= 30, "updated patch voice should play on new device");
}

#[test]
fn t1_f4_default_output_patch_fallback() {
    let (_default_id, devices) = common::discover_devices();
    let dev = &devices[0];
    let default_patch = OutputPatch::new("Default PA", dev.id.clone(), vec![0, 1]);
    let default_id = default_patch.id;

    let engine = common::open_real_engine();
    let (ctx, _rx) = common::real_audio_context(engine, vec![default_patch], Some(default_id));

    let cue = AudioCue::new();
    assert_eq!(cue.output_patch_id, None);
    let resolved = ctx
        .resolve_patch(cue.output_patch_id)
        .expect("None output_patch_id should resolve to workspace default patch");
    assert_eq!(resolved.id, default_id);
}

// ===========================================================================
// F5 — Per-Cue Output Channel Selection & Level Matrix (Tier 1)
// ===========================================================================

#[test]
fn t1_f5_stereo_patch_channels_0_1_and_2_3() {
    let _guard = common::lock_health();
    common::clear_health_prefix("output-patch-channels");

    let (_default_id, devices) = common::discover_devices();
    let dev_8ch = common::find_8ch_device(&devices).expect("need 8ch device");
    let p01 = OutputPatch::new("Ch 1-2", dev_8ch.id.clone(), vec![0, 1]);
    let p23 = OutputPatch::new("Ch 3-4", dev_8ch.id.clone(), vec![2, 3]);
    let id01 = p01.id;
    let id23 = p23.id;

    let engine = common::open_real_engine();
    let (ctx, _rx) = common::real_audio_context(engine.clone(), vec![p01.clone(), p23.clone()], None);
    let path = common::sfx_dir().join("Boots Randolph - Yakety Sax (Benny Hill Theme).mp3");
    let mut c1 = common::loaded_audio_cue("Ch12", &path, Some(id01), &ctx);
    let mut c2 = common::loaded_audio_cue("Ch34", &path, Some(id23), &ctx);

    c1.go(&ctx).expect("go ch 0,1");
    c2.go(&ctx).expect("go ch 2,3");
    let v1 = c1.voice_id().unwrap();
    let v2 = c2.voice_id().unwrap();
    assert!(common::wait_voice_advances(&engine, v1, 25, Duration::from_secs(2)) >= 25);
    assert!(common::wait_voice_advances(&engine, v2, 25, Duration::from_secs(2)) >= 25);
    let _ = engine.panic_stop_all();

    let alerts = health::snapshot();
    assert!(
        !alerts.iter().any(|a| a.key.starts_with("output-patch-channels")),
        "8ch device routing ch 0-3 must not raise channel-bounds alert: {alerts:?}"
    );

    // Offline 8ch PCM verification: ch [0,1] vs ch [2,3] zero cross-talk
    let tmp = common::TempDir::new("t1_f5_stereo_offline");
    let wav = tmp.path().join("tone.wav");
    common::write_wav_pcm16(&wav, &common::sine(440.0, 0.5, 48_000, 2), 2, 48_000);

    let (off_eng, mut sink) = AudioEngine::new_offline(48_000, 8, Some(&dev_8ch.id));
    let (off_ctx, _rx2) = common::real_audio_context(off_eng.clone(), vec![p01, p23], None);
    let mut oc1 = common::loaded_audio_cue("Off12", &wav, Some(id01), &off_ctx);
    oc1.volume_db = 0.0;
    oc1.go(&off_ctx).expect("offline go 0,1");
    let pcm1 = sink.render_frames(480);
    assert!(common::channel_peak_abs(&pcm1, 8, 0) > 0.1);
    assert!(common::channel_peak_abs(&pcm1, 8, 1) > 0.1);
    for ch in 2..8 {
        assert_eq!(common::channel_peak_abs(&pcm1, 8, ch), 0.0, "unexpected crosstalk on ch {ch}");
    }
    let _ = off_eng.panic_stop_all();
    let _ = sink.render_frames(64);

    let mut oc2 = common::loaded_audio_cue("Off34", &wav, Some(id23), &off_ctx);
    oc2.volume_db = 0.0;
    oc2.go(&off_ctx).expect("offline go 2,3");
    let pcm2 = sink.render_frames(480);
    assert!(common::channel_peak_abs(&pcm2, 8, 2) > 0.1);
    assert!(common::channel_peak_abs(&pcm2, 8, 3) > 0.1);
    for ch in [0, 1, 4, 5, 6, 7] {
        assert_eq!(common::channel_peak_abs(&pcm2, 8, ch), 0.0, "unexpected crosstalk on ch {ch}");
    }
}

#[test]
fn t1_f5_mono_patch_single_channel_routing() {
    let _guard = common::lock_health();
    common::clear_health_prefix("output-patch-channels");

    let (_default_id, devices) = common::discover_devices();
    let dev_8ch = common::find_8ch_device(&devices).expect("need 8ch device");
    let mono_patch = OutputPatch::new("Mono Ch5", dev_8ch.id.clone(), vec![4]);
    let mp_id = mono_patch.id;

    let engine = common::open_real_engine();
    let (ctx, _rx) = common::real_audio_context(engine.clone(), vec![mono_patch.clone()], None);
    let path = common::sfx_dir().join("Boots Randolph - Yakety Sax (Benny Hill Theme).mp3");
    let mut cue = common::loaded_audio_cue("Mono5", &path, Some(mp_id), &ctx);
    cue.go(&ctx).expect("go mono ch 4");
    let vid = cue.voice_id().unwrap();
    assert!(common::wait_voice_advances(&engine, vid, 25, Duration::from_secs(2)) >= 25);
    let _ = engine.panic_stop_all();

    let alerts = health::snapshot();
    assert!(
        !alerts.iter().any(|a| a.key.starts_with("output-patch-channels")),
        "mono ch 4 on 8ch device must not raise bounds alert: {alerts:?}"
    );

    // Offline 8ch PCM verification: mono patch [4] hits ONLY channel 4
    let tmp = common::TempDir::new("t1_f5_mono_offline");
    let wav = tmp.path().join("mono_tone.wav");
    common::write_wav_pcm16(&wav, &common::sine(440.0, 0.5, 48_000, 2), 2, 48_000);
    let (off_eng, mut sink) = AudioEngine::new_offline(48_000, 8, Some(&dev_8ch.id));
    let (off_ctx, _rx2) = common::real_audio_context(off_eng, vec![mono_patch], None);
    let mut oc = common::loaded_audio_cue("OffMono5", &wav, Some(mp_id), &off_ctx);
    oc.volume_db = 0.0;
    oc.go(&off_ctx).expect("offline go mono");
    let pcm = sink.render_frames(480);
    assert!(common::channel_peak_abs(&pcm, 8, 4) > 0.1, "expected audio on ch 4");
    for ch in 0..8 {
        if ch != 4 {
            assert_eq!(common::channel_peak_abs(&pcm, 8, ch), 0.0, "unexpected signal on ch {ch}");
        }
    }
}

#[test]
fn t1_f5_level_matrix_crosspoint_routing_no_crosstalk() {
    let mut gains = vec![vec![0.0_f32; MATRIX_OUTPUTS]; MATRIX_INPUTS];
    gains[0][2] = 1.0; // L -> out 2
    gains[1][5] = 0.5; // R -> out 5
    let matrix = LevelMatrix::new(&gains).expect("non-empty LevelMatrix");
    assert_eq!(matrix.width, 6);
    assert!((matrix.gains[0][2] - 1.0).abs() < 1e-6);
    assert!((matrix.gains[1][5] - 0.5).abs() < 1e-6);
    for out in 0..MATRIX_OUTPUTS {
        if out != 2 {
            assert_eq!(matrix.gains[0][out], 0.0, "unexpected L crosstalk on out {out}");
        }
        if out != 5 {
            assert_eq!(matrix.gains[1][out], 0.0, "unexpected R crosstalk on out {out}");
        }
    }

    let (_default_id, devices) = common::discover_devices();
    let dev_8ch = common::find_8ch_device(&devices).expect("need 8ch device");
    let patch = OutputPatch::new(
        "8ch Matrix",
        dev_8ch.id.clone(),
        vec![0, 1, 2, 3, 4, 5, 6, 7],
    );
    let pid = patch.id;
    let engine = common::open_real_engine();
    let (ctx, _rx) = common::real_audio_context(engine.clone(), vec![patch.clone()], None);
    let path = common::sfx_dir().join("Boots Randolph - Yakety Sax (Benny Hill Theme).mp3");
    let matrix_spec = vec![
        vec![-60.0, -60.0, 0.0, -60.0, -60.0, -60.0, -60.0, -60.0],
        vec![-60.0, -60.0, -60.0, -60.0, -60.0, -6.0, -60.0, -60.0],
    ];
    let mut cue = common::loaded_audio_cue("MatrixCue", &path, Some(pid), &ctx);
    cue.level_matrix = Some(matrix_spec.clone());
    cue.go(&ctx).expect("go with 8ch level_matrix");
    let vid = cue.voice_id().unwrap();
    assert!(common::wait_voice_advances(&engine, vid, 25, Duration::from_secs(2)) >= 25);
    let _ = engine.panic_stop_all();

    // Offline 8ch PCM verification: ONLY channels 2 (0 dB) and 5 (-6 dB) carry energy
    let tmp = common::TempDir::new("t1_f5_matrix_offline");
    let wav = tmp.path().join("stereo_tone.wav");
    common::write_wav_pcm16(&wav, &common::sine(440.0, 0.5, 48_000, 2), 2, 48_000);
    let (off_eng, mut sink) = AudioEngine::new_offline(48_000, 8, Some(&dev_8ch.id));
    let (off_ctx, _rx2) = common::real_audio_context(off_eng, vec![patch], None);
    let mut oc = common::loaded_audio_cue("OffMatrix", &wav, Some(pid), &off_ctx);
    oc.volume_db = 0.0;
    oc.level_matrix = Some(matrix_spec);
    oc.go(&off_ctx).expect("offline matrix go");
    let pcm = sink.render_frames(480);

    let p2 = common::channel_peak_abs(&pcm, 8, 2);
    let p5 = common::channel_peak_abs(&pcm, 8, 5);
    assert!(p2 > 0.4, "expected 0dB signal on out 2, got {p2}");
    assert!((p5 / p2 - 0.501187).abs() < 0.03, "expected -6dB ratio on out 5 ({p5} / {p2})");
    for ch in [0, 1, 3, 4, 6, 7] {
        assert_eq!(common::channel_peak_abs(&pcm, 8, ch), 0.0, "unexpected matrix crosstalk on ch {ch}");
    }
}

#[test]
fn t1_f5_level_matrix_gain_db_scaling() {
    let mut cue = AudioCue::new();
    let spec = vec![vec![-6.0, -60.0], vec![-60.0, 0.0]];
    cue.level_matrix = Some(spec.clone());
    let json = cue.serialize();
    let reg = common::full_registry();
    let rebuilt = reg.from_json(json).expect("deserialize AudioCue with level_matrix");
    let rebuilt_json = rebuilt.serialize();
    assert_eq!(
        rebuilt_json["level_matrix"],
        serde_json::json!(spec),
        "level_matrix dB values must round-trip cleanly"
    );
    assert!((db_to_linear(-6.0) - 0.501187).abs() < 1e-4);
    assert_eq!(db_to_linear(-60.0), 0.0);
}

// ===========================================================================
// F6 — Concurrent Multi-Cue / Multi-Output Playback (Tier 1)
// ===========================================================================

#[test]
fn t1_f6_three_concurrent_cues_distinct_channels() {
    let (_default_id, devices) = common::discover_devices();
    let dev_8ch = common::find_8ch_device(&devices).expect("need 8ch device");
    let p1 = OutputPatch::new("Out 1-2", dev_8ch.id.clone(), vec![0, 1]);
    let p2 = OutputPatch::new("Out 3-4", dev_8ch.id.clone(), vec![2, 3]);
    let p3 = OutputPatch::new("Out 5-6", dev_8ch.id.clone(), vec![4, 5]);
    let (id1, id2, id3) = (p1.id, p2.id, p3.id);

    let engine = common::open_real_engine();
    let (ctx, _rx) = common::real_audio_context(engine.clone(), vec![p1, p2, p3], None);
    let f1 = common::sfx_dir().join("Boots Randolph - Yakety Sax (Benny Hill Theme).mp3");
    let f2 = common::sfx_dir().join("Scott Schreer - NFL on FOX Theme.mp3");
    let f3 = common::sfx_dir().join("Merv Griffin - Wheel of Fortune Theme (Changing Keys).mp3");

    let mut c1 = common::loaded_audio_cue("C1", &f1, Some(id1), &ctx);
    let mut c2 = common::loaded_audio_cue("C2", &f2, Some(id2), &ctx);
    let mut c3 = common::loaded_audio_cue("C3", &f3, Some(id3), &ctx);

    c1.go(&ctx).unwrap();
    c2.go(&ctx).unwrap();
    c3.go(&ctx).unwrap();

    let (v1, v2, v3) = (c1.voice_id().unwrap(), c2.voice_id().unwrap(), c3.voice_id().unwrap());
    let pos1 = common::wait_voice_advances(&engine, v1, 30, Duration::from_secs(2));
    let pos2 = common::wait_voice_advances(&engine, v2, 30, Duration::from_secs(2));
    let pos3 = common::wait_voice_advances(&engine, v3, 30, Duration::from_secs(2));
    let _ = engine.panic_stop_all();

    assert!(pos1 >= 30 && pos2 >= 30 && pos3 >= 30, "all 3 concurrent cues must advance");
}

#[test]
fn t1_f6_concurrent_cues_on_real_wasapi_main_and_aux() {
    let (default_id, devices) = common::discover_devices();
    let main_id = default_id.clone().unwrap_or_else(|| devices[0].id.clone());
    let aux = common::find_aux_device(default_id.as_deref(), &devices)
        .expect("need secondary WASAPI output device");

    let p_main = OutputPatch::new("Main", main_id, vec![0, 1]);
    let p_aux = OutputPatch::new("Aux", aux.id, vec![0, 1]);
    let (pm_id, pa_id) = (p_main.id, p_aux.id);

    let engine = common::open_real_engine();
    let (ctx, _rx) = common::real_audio_context(engine.clone(), vec![p_main, p_aux], None);
    let f1 = common::sfx_dir().join("Boots Randolph - Yakety Sax (Benny Hill Theme).mp3");
    let f2 = common::sfx_dir().join("Scott Schreer - NFL on FOX Theme.mp3");
    let f3 = common::sfx_dir().join("Merv Griffin - Jeopardy! Main Theme (Think!).mp3");

    let mut c1 = common::loaded_audio_cue("Main1", &f1, Some(pm_id), &ctx);
    let mut c2 = common::loaded_audio_cue("Aux1", &f2, Some(pa_id), &ctx);
    let mut c3 = common::loaded_audio_cue("Aux2", &f3, Some(pa_id), &ctx);

    c1.go(&ctx).unwrap();
    c2.go(&ctx).unwrap();
    c3.go(&ctx).unwrap();

    let (v1, v2, v3) = (c1.voice_id().unwrap(), c2.voice_id().unwrap(), c3.voice_id().unwrap());
    let pos1 = common::wait_voice_advances(&engine, v1, 30, Duration::from_secs(2));
    let pos2 = common::wait_voice_advances(&engine, v2, 30, Duration::from_secs(2));
    let pos3 = common::wait_voice_advances(&engine, v3, 30, Duration::from_secs(2));
    let statuses = engine.drain_status();
    let _ = engine.panic_stop_all();

    assert!(pos1 >= 30 && pos2 >= 30 && pos3 >= 30);
    assert!(
        !statuses.is_empty(),
        "expected meter/status updates from live WASAPI streams"
    );
}

#[test]
fn t1_f6_concurrent_gain_sum_no_drops() {
    let (default_id, devices) = common::discover_devices();
    let aux = common::find_aux_device(default_id.as_deref(), &devices);

    let engine = common::open_real_engine();
    let samples = Arc::new(common::sine(440.0, 2.0, 48_000, 2));
    let mut voice_ids = Vec::new();
    for i in 0..6 {
        let v = Voice::new(samples.clone(), 2, 48_000, 0.01, 0.0);
        let target = if i % 2 == 1 {
            aux.as_ref().map(|d| d.id.as_str())
        } else {
            None
        };
        let vid = engine.play_voice_routed(v, target).expect("play_voice_routed");
        voice_ids.push(vid);
    }

    if let Some(aux_dev) = &aux {
        assert!(
            engine.active_aux_devices().contains(&aux_dev.id),
            "expected aux device {} to be active during concurrent multi-device playback",
            aux_dev.id
        );
    }

    std::thread::sleep(Duration::from_millis(120));
    for (idx, vid) in voice_ids.iter().enumerate() {
        assert_eq!(
            engine.voice_state(*vid),
            Some(VoiceState::Playing),
            "voice {idx} should still be Playing"
        );
        let pos = engine.voice_position_ms(*vid).unwrap_or(0);
        assert!(pos >= 40, "voice {idx} was dropped or stalled: pos={pos}ms");
    }
    let _ = engine.panic_stop_all();
}

// ===========================================================================
// F7 — Workspace Persistence & Crash Recovery (Tier 1)
// ===========================================================================

#[test]
fn t1_f7_save_load_preserves_audio_cues_and_paths() {
    let tmp = common::TempDir::new("t1_f7_cues");
    let show_path = tmp.path().join("show.inkue");
    let f1 = common::sfx_dir().join("Boots Randolph - Yakety Sax (Benny Hill Theme).mp3");
    let f2 = common::audio_dir().join("Mötley Crüe - Kickstart My Heart [Start 00-15].mp3");
    let f3 = common::sfx_dir().join("Orchestral Phrase - 02.wav");

    let mut ws = Workspace::new("Show");
    for (name, p) in [("One", &f1), ("Two", &f2), ("Three", &f3)] {
        let mut cue = AudioCue::new();
        cue.set_name(name.to_string());
        cue.file_path = Some(p.clone());
        cue.volume_db = -3.5;
        ws.active_cue_list_mut().unwrap().push(Box::new(cue));
    }
    ws.save(Some(show_path.clone())).expect("save");

    let reg = common::full_registry();
    let loaded = Workspace::load(show_path, &reg).expect("load");
    let cues = &loaded.active_cue_list().unwrap().cues;
    assert_eq!(cues.len(), 3);
    assert_eq!(cues[0].name(), "One");
    assert_eq!(cues[1].name(), "Two");
    assert_eq!(cues[2].name(), "Three");
    assert_eq!(cues[0].media_file_path(), Some(f1.as_path()));
    assert_eq!(cues[1].media_file_path(), Some(f2.as_path()));
    assert_eq!(cues[2].media_file_path(), Some(f3.as_path()));
}

#[test]
fn t1_f7_save_load_preserves_output_patches_and_default() {
    let tmp = common::TempDir::new("t1_f7_patches");
    let show_path = tmp.path().join("patches.inkue");

    let mut ws = Workspace::new("Patches");
    let mut p1 = OutputPatch::new("Main PA", "dev-main", vec![0, 1]);
    p1.gain_db = -2.0;
    let mut p2 = OutputPatch::new("Surround", "dev-8ch", vec![2, 3, 4, 5]);
    p2.gain_db = 1.5;
    let p2_id = p2.id;
    ws.output_patches = vec![p1, p2];
    ws.default_output_patch_id = Some(p2_id);
    ws.save(Some(show_path.clone())).expect("save");

    let loaded = Workspace::load(show_path, &common::full_registry()).expect("load");
    assert_eq!(loaded.output_patches.len(), 2);
    assert_eq!(loaded.default_output_patch_id, Some(p2_id));
    assert_eq!(loaded.output_patches[0].channels, vec![0, 1]);
    assert!((loaded.output_patches[0].gain_db - (-2.0)).abs() < 1e-5);
    assert_eq!(loaded.output_patches[1].channels, vec![2, 3, 4, 5]);
}

#[test]
fn t1_f7_save_load_preserves_per_cue_patch_and_level_matrix() {
    let tmp = common::TempDir::new("t1_f7_matrix");
    let show_path = tmp.path().join("matrix.inkue");

    let mut ws = Workspace::new("Matrix");
    let p1 = OutputPatch::new("P1", "dev-1", vec![0, 1]);
    let p2 = OutputPatch::new("P2", "dev-2", vec![2, 3, 4, 5]);
    let (id1, id2) = (p1.id, p2.id);
    ws.output_patches = vec![p1, p2];

    let mut c1 = AudioCue::new();
    c1.set_name("Cue1".into());
    c1.output_patch_id = Some(id1);
    c1.level_matrix = Some(vec![vec![0.0, -60.0], vec![-60.0, -3.0]]);

    let mut c2 = AudioCue::new();
    c2.set_name("Cue2".into());
    c2.output_patch_id = Some(id2);
    c2.level_matrix = Some(vec![
        vec![-60.0, -60.0, 0.0, -60.0],
        vec![-60.0, -60.0, -60.0, -6.0],
    ]);

    let cl = ws.active_cue_list_mut().unwrap();
    cl.push(Box::new(c1));
    cl.push(Box::new(c2));
    ws.save(Some(show_path.clone())).expect("save");

    let loaded = Workspace::load(show_path, &common::full_registry()).expect("load");
    let cues = &loaded.active_cue_list().unwrap().cues;
    assert_eq!(cues[0].output_patch_id(), Some(id1));
    assert_eq!(cues[1].output_patch_id(), Some(id2));
    assert_eq!(
        cues[1].serialize()["level_matrix"],
        serde_json::json!([[-60.0, -60.0, 0.0, -60.0], [-60.0, -60.0, -60.0, -6.0]])
    );
}

#[test]
fn t1_f7_relative_path_portability_across_dirs() {
    let tmp = common::TempDir::new("t1_f7_portability");
    let dir_a = tmp.path().join("show_a");
    let dir_b = tmp.path().join("show_b");
    fs::create_dir_all(dir_a.join("audio")).unwrap();
    fs::create_dir_all(dir_b.join("audio")).unwrap();

    let src = common::sfx_dir().join("Turbo Street Funk - The Price Is Right Losing Horn.mp3");
    let audio_a = dir_a.join("audio").join("horn.mp3");
    let audio_b = dir_b.join("audio").join("horn.mp3");
    fs::copy(&src, &audio_a).unwrap();
    fs::copy(&src, &audio_b).unwrap();

    let save_a = dir_a.join("portable.inkue");
    let mut ws = Workspace::new("Portable");
    let mut cue = AudioCue::new();
    cue.file_path = Some(audio_a);
    ws.active_cue_list_mut().unwrap().push(Box::new(cue));
    ws.save(Some(save_a.clone())).expect("save in dir_a");

    let raw = fs::read_to_string(&save_a).unwrap();
    assert!(
        raw.contains("\"audio/horn.mp3\""),
        "saved .inkue must store portable relative path, got: {raw}"
    );

    let save_b = dir_b.join("portable.inkue");
    fs::copy(&save_a, &save_b).unwrap();
    let loaded_b = Workspace::load(save_b, &common::full_registry()).expect("load in dir_b");
    let resolved = loaded_b.active_cue_list().unwrap().cues[0]
        .media_file_path()
        .expect("media_file_path");
    assert_eq!(resolved, PathBuf::from(&audio_b));
}

#[test]
fn t1_f7_recovery_json_roundtrip_and_cleanup() {
    let f1 = common::sfx_dir().join("Boots Randolph - Yakety Sax (Benny Hill Theme).mp3");
    let mut ws = Workspace::new("RecoveryTest");
    ws.file_path = Some(PathBuf::from(r"C:\Shows\Original.inkue"));
    let p = OutputPatch::new("PA", "dev-x", vec![0, 1]);
    let pid = p.id;
    ws.output_patches.push(p);

    let mut cue = AudioCue::new();
    cue.file_path = Some(f1.clone());
    cue.output_patch_id = Some(pid);
    cue.level_matrix = Some(vec![vec![-3.0, -60.0], vec![-60.0, -3.0]]);
    ws.active_cue_list_mut().unwrap().push(Box::new(cue));

    let recovery_json = ws.to_recovery_json().expect("to_recovery_json");
    let parsed: serde_json::Value = serde_json::from_str(&recovery_json).unwrap();
    assert_eq!(parsed["recovery_original_path"], r"C:\Shows\Original.inkue");

    let restored =
        Workspace::from_json_str(&recovery_json, None, &common::full_registry()).expect("restore");
    assert_eq!(restored.output_patches.len(), 1);
    let restored_cue = &restored.active_cue_list().unwrap().cues[0];
    assert_eq!(restored_cue.media_file_path(), Some(f1.as_path()));
    assert_eq!(restored_cue.output_patch_id(), Some(pid));
}

// ===========================================================================
// F8 — Windows Device Enumeration & Resilience (Tier 1)
// ===========================================================================

#[test]
fn t1_f8_enumerate_output_devices_within_timeout() {
    let start = Instant::now();
    let devices = run_bounded(ENUM_TIMEOUT, enumerate_output_devices)
        .expect("enumerate_output_devices must complete within ENUM_TIMEOUT");
    assert!(start.elapsed() <= ENUM_TIMEOUT);
    assert!(!devices.is_empty(), "expected >= 1 WASAPI output device");
    for d in &devices {
        assert!(!d.id.is_empty(), "device id must be non-empty");
        assert!(!d.name.is_empty(), "device name must be non-empty");
        assert!(d.channels >= 1, "device channels must be >= 1");
        assert!(d.sample_rate > 0, "device sample_rate must be > 0");
    }
}

#[test]
fn t1_f8_detects_multi_channel_8ch_wasapi_device() {
    let (_default_id, devices) = common::discover_devices();
    let multi = common::find_8ch_device(&devices);
    assert!(
        multi.is_some(),
        "expected >= 1 multi-channel (>=6ch) WASAPI device on host; found: {:?}",
        devices.iter().map(|d| (&d.name, d.channels)).collect::<Vec<_>>()
    );
}

#[test]
fn t1_f8_absent_device_patch_falls_back_gracefully() {
    let _guard = common::lock_health();
    common::clear_health_prefix("output-patch-device");

    let engine = common::open_real_engine();
    let samples = std::sync::Arc::new(common::sine(440.0, 1.0, 48_000, 2));
    let voice = Voice::new(samples, 2, 48_000, 0.01, 0.0);

    let vid = engine
        .play_voice_routed(voice, Some(common::ABSENT_NOTPRESENT_DANTE))
        .expect("absent patch device must fall back to main stream rather than failing GO");
    let pos = common::wait_voice_advances(&engine, vid, 20, Duration::from_secs(2));
    let _ = engine.panic_stop_all();
    assert!(pos >= 20, "fallback voice on main stream must advance");
}

#[test]
fn t1_f8_silent_engine_starts_and_survives_zero_devices() {
    let engine = AudioEngine::new_silent(&MachineAudioConfig::default());
    let h = engine.audio_health();
    assert!(h.failed);
    assert!(!h.in_fallback);
    assert_eq!(engine.sample_rate(), 48_000);
    assert_eq!(engine.output_channels(), 2);

    let samples = std::sync::Arc::new(common::sine(440.0, 0.2, 48_000, 2));
    let v = Voice::new(samples, 2, 48_000, 0.01, 0.0);
    let _ = engine.play_voice_routed(v, None);
    let _ = engine.panic_stop_all();
}

#[test]
fn t1_f8_health_alert_raised_on_missing_device() {
    let _guard = common::lock_health();
    common::clear_health_prefix("output-patch-device");

    let engine = common::open_real_engine();
    let samples = std::sync::Arc::new(common::sine(440.0, 1.0, 48_000, 2));
    let v1 = Voice::new(samples, 2, 48_000, 0.01, 0.0);
    let _ = engine
        .play_voice_routed(v1, Some(common::ABSENT_NOTPRESENT_DANTE))
        .expect("fallback");

    let alerts = health::snapshot();
    let _ = engine.panic_stop_all();
    assert!(
        alerts
            .iter()
            .any(|a| a.key.starts_with("output-patch-device") && a.level == HealthLevel::Warning),
        "expected output-patch-device Warning alert, got: {alerts:?}"
    );
}
