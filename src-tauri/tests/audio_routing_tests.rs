//! Integration tests for M1 multi-device / multi-channel audio routing,
//! pause/resume aux broadcast, fractional sample-rate accumulation, scoped
//! matrix/channel health alerts, non-disruptive OutputPatch updates, and
//! Windows device enumeration & disconnect resilience.
//!
//! Uses the real `Workspace`, `AudioCue`, `OutputPatch`, `CueContext`,
//! `Arc<AudioEngine>`, and `OfflineRenderSink` (never `RecAudio`).

mod common;

use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::Result;
use crossbeam_channel::{unbounded, Receiver};
use uuid::Uuid;

use inkue_lib::commands::device_cmds::{apply_remove_output_patch, apply_set_output_patch};
use inkue_lib::cue::audio_cue::AudioCue;
use inkue_lib::cue::context::{CueContext, CueEvent};
use inkue_lib::cue::types::CueState;
use inkue_lib::cue::Cue;
use inkue_lib::engine::audio_engine::{AudioEngine, AuxHealthUpdate};
use inkue_lib::engine::device_manager::{
    enumerate_output_devices, run_bounded, DeviceManager, OutputPatch, ENUM_TIMEOUT,
};
use inkue_lib::engine::dmx_engine::ChannelWidth;
use inkue_lib::engine::engine_traits::{DmxEngineApi, OutputEngineApi};
use inkue_lib::engine::output_engine::{ContentRequest, CrossfadePhase, CrossfadeRequest, OutputId};
use inkue_lib::engine::ring_command::{AudioStatus, FadeCurve, VoiceId};
use inkue_lib::engine::voice::{LevelMatrix, VoiceState};
use inkue_lib::health;
use inkue_lib::preferences::MachineAudioConfig;
use inkue_lib::show::workspace::Workspace;

/// Serialize tests that read or mutate process-global `crate::health` alerts.
static HEALTH_TEST_LOCK: Mutex<()> = Mutex::new(());

fn clear_routing_alerts() {
    for alert in health::snapshot() {
        if alert.key.starts_with("output-patch-") || alert.key.starts_with("aux-device:") {
            health::clear(&alert.key);
        }
    }
}

struct NoopOutput;
impl OutputEngineApi for NoopOutput {
    fn show_content(&self, _req: ContentRequest<'_>) -> Result<VoiceId> {
        Ok(Uuid::new_v4())
    }
    fn stop_content(&self, _v: VoiceId, _vf: u32, _af: u32) {}
    fn hard_stop_current(&self) {}
    fn panic_stop(&self) {}
    fn video_audio_voice(&self, _v: VoiceId) -> Option<VoiceId> {
        None
    }
    fn resync_audio_to_video(&self, _v: VoiceId) {}
    fn get_voice_opacity(&self, _v: VoiceId) -> f32 {
        1.0
    }
    fn set_voice_opacity(&self, _v: VoiceId, _opacity: f32) {}
    fn stop_voice(&self, _v: VoiceId, _f: u32) -> Result<()> {
        Ok(())
    }
    fn pause_voice(&self, _v: VoiceId) -> Result<()> {
        Ok(())
    }
    fn resume_voice(&self, _v: VoiceId) -> Result<()> {
        Ok(())
    }
    fn seek_voice_ms(&self, _v: VoiceId, _p: u64) {}
    fn show_text_overlay(&self, _ass_text: &str, _output: Option<OutputId>) {}
    fn clear_text_overlay(&self, _output: Option<OutputId>) {}
    fn begin_eof_fade_out(&self, _v: VoiceId, _fade_ms: u32) -> bool {
        true
    }
    fn devamp_voice(&self, _v: VoiceId, _stop_at_end: bool) {}
    fn start_preloaded(&self, _v: VoiceId) -> bool {
        true
    }
    fn link_crossfade(&self, _request: &CrossfadeRequest) -> bool {
        true
    }
    fn crossfade_phase(&self, _incoming: VoiceId) -> CrossfadePhase {
        CrossfadePhase::None
    }
    fn hold_crossfade(&self, _incoming: VoiceId, _paused: bool) {}
    fn release_crossfade(&self, _incoming: VoiceId) {}
}

struct NoopDmx;
impl DmxEngineApi for NoopDmx {
    fn submit_fade(
        &self,
        _u: u16,
        _c: u16,
        _w: ChannelWidth,
        _t: f64,
        _d: Duration,
        _curve: FadeCurve,
    ) {
    }
}

fn real_engine_context(
    engine: Arc<AudioEngine>,
    patches: Vec<OutputPatch>,
    default_patch_id: Option<Uuid>,
) -> (CueContext, Receiver<CueEvent>) {
    let (tx, rx) = unbounded();
    let ctx = CueContext::new(
        engine,
        Arc::new(NoopOutput),
        tx,
        0,
        patches,
        default_patch_id,
        Vec::new(),
        Arc::new(NoopDmx),
        Vec::new(),
        Vec::new(),
        Vec::new(),
        256,
    );
    (ctx, rx)
}

fn make_constant_wav(
    dir: &std::path::Path,
    name: &str,
    left: f32,
    right: f32,
    frames: usize,
    sample_rate: u32,
) -> std::path::PathBuf {
    let path = dir.join(name);
    let mut samples = Vec::with_capacity(frames * 2);
    for _ in 0..frames {
        samples.push(left);
        samples.push(right);
    }
    common::write_wav_float32(&path, &samples, 2, sample_rate);
    path
}

fn max_abs_channel(interleaved: &[f32], channels: usize, ch: usize) -> f32 {
    interleaved
        .chunks_exact(channels)
        .map(|frame| frame[ch].abs())
        .fold(0.0_f32, f32::max)
}

#[test]
fn four_plus_cues_with_distinct_devices_channels_and_matrices_persist_and_reload() {
    let dir = common::temp_dir("routing_persist");
    let show_path = dir.join("multi_route.inkue");

    let mut p_main = OutputPatch::new("Main LR", "dev-main", vec![0, 1]);
    p_main.gain_db = -1.5;
    let p_usb_23 = OutputPatch::new("USB 3-4", "dev-usb-8ch", vec![2, 3]);
    let mut p_usb_47 = OutputPatch::new("USB 5-8", "dev-usb-8ch", vec![4, 5, 6, 7]);
    p_usb_47.gain_db = -3.0;
    let p_hdmi = OutputPatch::new("HDMI Stereo", "dev-hdmi", vec![0, 1]);
    let p_stage = OutputPatch::new("Stage Quad", "dev-stage", vec![0, 1, 2, 3]);

    let patches = vec![
        p_main.clone(),
        p_usb_23.clone(),
        p_usb_47.clone(),
        p_hdmi.clone(),
        p_stage.clone(),
    ];

    let mut ws = Workspace::new("MultiRoute");
    ws.output_patches = patches.clone();
    ws.default_output_patch_id = Some(p_main.id);

    let matrix_usb = vec![
        vec![-60.0, 0.0, -60.0, -60.0],
        vec![-60.0, -60.0, -60.0, 0.0],
    ];
    let matrix_stage = vec![
        vec![0.0, -6.0, -60.0, -60.0],
        vec![-60.0, -60.0, -6.0, 0.0],
    ];

    let cue_specs = [
        ("Cue 1 Main", p_main.id, None),
        ("Cue 2 USB 3-4", p_usb_23.id, None),
        ("Cue 3 USB Matrix", p_usb_47.id, Some(matrix_usb.clone())),
        ("Cue 4 HDMI", p_hdmi.id, None),
        ("Cue 5 Stage Matrix", p_stage.id, Some(matrix_stage.clone())),
    ];

    for (idx, (label, patch_id, mat)) in cue_specs.iter().enumerate() {
        let wav = make_constant_wav(&dir, &format!("cue_{idx}.wav"), 0.25, 0.25, 480, 48_000);
        let mut cue = AudioCue::new();
        cue.set_name((*label).to_string());
        cue.file_path = Some(wav);
        cue.output_patch_id = Some(*patch_id);
        cue.level_matrix = mat.clone();
        ws.cue_lists[0].cues.push(Box::new(cue));
    }

    ws.save(Some(show_path.clone())).expect("save workspace");
    let reloaded = Workspace::load(show_path, &common::full_registry()).expect("reload workspace");

    assert_eq!(reloaded.output_patches.len(), 5);
    assert_eq!(reloaded.default_output_patch_id, Some(p_main.id));
    for (orig, loaded) in patches.iter().zip(reloaded.output_patches.iter()) {
        assert_eq!(orig.id, loaded.id);
        assert_eq!(orig.name, loaded.name);
        assert_eq!(orig.device_id, loaded.device_id);
        assert_eq!(orig.channels, loaded.channels);
        assert!((orig.gain_db - loaded.gain_db).abs() < 1e-6);
    }

    assert_eq!(reloaded.cue_lists[0].cues.len(), 5);
    for (idx, (_label, patch_id, mat)) in cue_specs.iter().enumerate() {
        let json = reloaded.cue_lists[0].cues[idx].serialize();
        assert_eq!(
            json.get("output_patch_id").and_then(|v| v.as_str()),
            Some(patch_id.to_string().as_str())
        );
        let restored_mat: Option<Vec<Vec<f64>>> = json
            .get("level_matrix")
            .and_then(|v| serde_json::from_value(v.clone()).ok())
            .flatten();
        assert_eq!(&restored_mat, mat);
    }

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn concurrent_multi_cue_playback_routes_to_separate_sinks_without_crosstalk_or_drops() {
    let dir = common::temp_dir("concurrent_sinks");

    let (engine, mut main_sink) = AudioEngine::new_offline(48_000, 2, Some("dev-main"));
    let mut usb_sink = engine.attach_offline_aux("dev-usb-8ch", 48_000, 8);
    let mut hdmi_sink = engine.attach_offline_aux("dev-hdmi", 48_000, 2);
    let mut stage_sink = engine.attach_offline_aux("dev-stage", 48_000, 4);

    let p_main = OutputPatch::new("Main LR", "dev-main", vec![0, 1]);
    let p_usb_23 = OutputPatch::new("USB 3-4", "dev-usb-8ch", vec![2, 3]);
    let p_usb_matrix = OutputPatch::new("USB 5-8 Matrix", "dev-usb-8ch", vec![4, 5, 6, 7]);
    let p_hdmi = OutputPatch::new("HDMI LR", "dev-hdmi", vec![0, 1]);
    let p_stage = OutputPatch::new("Stage 2-3", "dev-stage", vec![1, 2]);
    let patches = vec![
        p_main.clone(),
        p_usb_23.clone(),
        p_usb_matrix.clone(),
        p_hdmi.clone(),
        p_stage.clone(),
    ];

    let (ctx, _rx) = real_engine_context(Arc::clone(&engine), patches, Some(p_main.id));

    let make_loaded_cue = |name: &str, amp_l: f32, amp_r: f32, patch_id: Uuid, matrix: Option<Vec<Vec<f64>>>| -> AudioCue {
        let wav = make_constant_wav(&dir, &format!("{name}.wav"), amp_l, amp_r, 48_000, 48_000);
        let mut cue = AudioCue::new();
        cue.set_name(name.to_string());
        cue.file_path = Some(wav);
        cue.output_patch_id = Some(patch_id);
        cue.level_matrix = matrix;
        cue.load(&ctx).expect("load cue wav");
        cue
    };

    let mut c1 = make_loaded_cue("c1_main", 0.20, 0.20, p_main.id, None);
    let mut c2 = make_loaded_cue("c2_usb23", 0.35, 0.35, p_usb_23.id, None);
    // Route L -> patch col 1 (device ch 5) and R -> patch col 3 (device ch 7).
    let mut c3 = make_loaded_cue(
        "c3_usb_mat",
        0.50,
        0.70,
        p_usb_matrix.id,
        Some(vec![
            vec![-60.0, 0.0, -60.0, -60.0],
            vec![-60.0, -60.0, -60.0, 0.0],
        ]),
    );
    let mut c4 = make_loaded_cue("c4_hdmi", 0.65, 0.65, p_hdmi.id, None);
    let mut c5 = make_loaded_cue("c5_stage", 0.80, 0.80, p_stage.id, None);

    // Fire all 5 cues concurrently.
    for cue in [&mut c1, &mut c2, &mut c3, &mut c4, &mut c5] {
        cue.go(&ctx).expect("cue go");
        assert_eq!(cue.state(), CueState::Running, "cue {} must stay running", cue.name());
    }

    // Render 4 blocks on every sink.
    let mut main_pcm = Vec::new();
    let mut usb_pcm = Vec::new();
    let mut hdmi_pcm = Vec::new();
    let mut stage_pcm = Vec::new();
    for _ in 0..4 {
        main_pcm = main_sink.render_frames(256);
        usb_pcm = usb_sink.render_frames(256);
        hdmi_pcm = hdmi_sink.render_frames(256);
        stage_pcm = stage_sink.render_frames(256);
    }

    // Main sink (2ch): only Cue 1 (0.20 * sqrt(0.5) ~= 0.1414).
    let expected_c1 = 0.20 * 0.5_f32.sqrt();
    assert!((max_abs_channel(&main_pcm, 2, 0) - expected_c1).abs() < 1e-3);
    assert!((max_abs_channel(&main_pcm, 2, 1) - expected_c1).abs() < 1e-3);

    // USB 8ch sink: Cue 2 on ch 2 & 3, Cue 3 matrix on ch 5 (0.50) & ch 7 (0.70),
    // and strict 0.0 on unused channels 0, 1, 4, 6 (zero cross-talk).
    let expected_c2 = 0.35 * 0.5_f32.sqrt();
    assert_eq!(max_abs_channel(&usb_pcm, 8, 0), 0.0);
    assert_eq!(max_abs_channel(&usb_pcm, 8, 1), 0.0);
    assert!((max_abs_channel(&usb_pcm, 8, 2) - expected_c2).abs() < 1e-3);
    assert!((max_abs_channel(&usb_pcm, 8, 3) - expected_c2).abs() < 1e-3);
    assert_eq!(max_abs_channel(&usb_pcm, 8, 4), 0.0);
    assert!((max_abs_channel(&usb_pcm, 8, 5) - 0.50).abs() < 1e-3);
    assert_eq!(max_abs_channel(&usb_pcm, 8, 6), 0.0);
    assert!((max_abs_channel(&usb_pcm, 8, 7) - 0.70).abs() < 1e-3);

    // HDMI 2ch sink: only Cue 4.
    let expected_c4 = 0.65 * 0.5_f32.sqrt();
    assert!((max_abs_channel(&hdmi_pcm, 2, 0) - expected_c4).abs() < 1e-3);
    assert!((max_abs_channel(&hdmi_pcm, 2, 1) - expected_c4).abs() < 1e-3);

    // Stage 4ch sink: only Cue 5 on ch 1 & 2, strict 0.0 on ch 0 & 3.
    let expected_c5 = 0.80 * 0.5_f32.sqrt();
    assert_eq!(max_abs_channel(&stage_pcm, 4, 0), 0.0);
    assert!((max_abs_channel(&stage_pcm, 4, 1) - expected_c5).abs() < 1e-3);
    assert!((max_abs_channel(&stage_pcm, 4, 2) - expected_c5).abs() < 1e-3);
    assert_eq!(max_abs_channel(&stage_pcm, 4, 3), 0.0);

    // Patch VU statuses should be reported across main and aux sinks.
    let statuses = engine.drain_status();
    let patch_slots: Vec<u8> = statuses
        .iter()
        .filter_map(|s| match s {
            AudioStatus::PatchLevels { slot, .. } => Some(*slot),
            _ => None,
        })
        .collect();
    for expected_slot in 0u8..5 {
        assert!(
            patch_slots.contains(&expected_slot),
            "missing PatchLevels for slot {expected_slot} in {patch_slots:?}"
        );
    }

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn pause_and_resume_voice_on_aux_stream_leaves_other_streams_unaffected() {
    let dir = common::temp_dir("aux_pause_resume");

    let (engine, mut main_sink) = AudioEngine::new_offline(48_000, 2, Some("dev-main"));
    let mut usb_sink = engine.attach_offline_aux("dev-usb", 48_000, 2);
    let mut hdmi_sink = engine.attach_offline_aux("dev-hdmi", 48_000, 2);

    let p_main = OutputPatch::new("Main", "dev-main", vec![0, 1]);
    let p_usb = OutputPatch::new("USB", "dev-usb", vec![0, 1]);
    let p_hdmi = OutputPatch::new("HDMI", "dev-hdmi", vec![0, 1]);
    let (ctx, _rx) = real_engine_context(
        Arc::clone(&engine),
        vec![p_main.clone(), p_usb.clone(), p_hdmi.clone()],
        Some(p_main.id),
    );

    let mut cue_a = AudioCue::new();
    cue_a.file_path = Some(make_constant_wav(&dir, "a.wav", 0.4, 0.4, 48_000, 48_000));
    cue_a.output_patch_id = Some(p_main.id);
    cue_a.load(&ctx).unwrap();

    let mut cue_b = AudioCue::new();
    cue_b.file_path = Some(make_constant_wav(&dir, "b.wav", 0.5, 0.5, 48_000, 48_000));
    cue_b.output_patch_id = Some(p_usb.id);
    cue_b.load(&ctx).unwrap();

    let mut cue_c = AudioCue::new();
    cue_c.file_path = Some(make_constant_wav(&dir, "c.wav", 0.6, 0.6, 48_000, 48_000));
    cue_c.output_patch_id = Some(p_hdmi.id);
    cue_c.load(&ctx).unwrap();

    cue_a.go(&ctx).unwrap();
    cue_b.go(&ctx).unwrap();
    cue_c.go(&ctx).unwrap();
    let vid_b = cue_b.voice_id().expect("cue_b active voice");

    assert!(main_sink.render_frames(128).iter().any(|s| s.abs() > 0.1));
    assert!(usb_sink.render_frames(128).iter().any(|s| s.abs() > 0.1));
    assert!(hdmi_sink.render_frames(128).iter().any(|s| s.abs() > 0.1));

    // Pause Cue B on aux USB stream.
    cue_b.pause(&ctx).unwrap();
    assert_eq!(cue_b.state(), CueState::Paused);

    let usb_paused = usb_sink.render_frames(128);
    assert!(usb_paused.iter().all(|s| *s == 0.0), "paused aux stream must output silence");
    assert_eq!(engine.voice_state(vid_b), Some(VoiceState::Paused));
    let frozen_pos = engine.voice_frame_pos(vid_b).unwrap();

    // Render additional blocks: Cue B stays frozen while Main and HDMI continue.
    for _ in 0..3 {
        assert!(main_sink.render_frames(128).iter().any(|s| s.abs() > 0.1));
        assert!(usb_sink.render_frames(128).iter().all(|s| *s == 0.0));
        assert!(hdmi_sink.render_frames(128).iter().any(|s| s.abs() > 0.1));
    }
    assert_eq!(engine.voice_frame_pos(vid_b), Some(frozen_pos));

    // Resume Cue B.
    cue_b.resume(&ctx).unwrap();
    assert_eq!(cue_b.state(), CueState::Running);
    let usb_resumed = usb_sink.render_frames(128);
    assert!(usb_resumed.iter().any(|s| s.abs() > 0.1), "resumed aux must play again");
    assert_eq!(engine.voice_state(vid_b), Some(VoiceState::Playing));
    assert!(engine.voice_frame_pos(vid_b).unwrap() > frozen_pos);

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn fractional_sample_rate_playback_across_thousands_of_callbacks_has_no_drift() {
    let dir = common::temp_dir("fractional_sr");

    let (engine, mut main_sink) = AudioEngine::new_offline(48_000, 2, Some("dev-main"));
    let mut aux_sink = engine.attach_offline_aux("dev-usb-96k", 96_000, 2);

    let p_main = OutputPatch::new("Main 48k", "dev-main", vec![0, 1]);
    let p_aux = OutputPatch::new("Aux 96k", "dev-usb-96k", vec![0, 1]);
    let (ctx, _rx) = real_engine_context(
        Arc::clone(&engine),
        vec![p_main.clone(), p_aux.clone()],
        Some(p_main.id),
    );

    // 6 seconds of 44.1 kHz audio.
    let wav_a = make_constant_wav(&dir, "44100_a.wav", 0.3, 0.3, 44_100 * 6, 44_100);
    let wav_b = make_constant_wav(&dir, "44100_b.wav", 0.4, 0.4, 44_100 * 6, 44_100);

    let mut cue_a = AudioCue::new();
    cue_a.file_path = Some(wav_a);
    cue_a.output_patch_id = Some(p_main.id);
    cue_a.load(&ctx).unwrap();
    cue_a.go(&ctx).unwrap();
    let vid_a = cue_a.voice_id().unwrap();

    let mut cue_b = AudioCue::new();
    cue_b.file_path = Some(wav_b);
    cue_b.output_patch_id = Some(p_aux.id);
    cue_b.load(&ctx).unwrap();
    cue_b.go(&ctx).unwrap();
    let vid_b = cue_b.voice_id().unwrap();

    // 4.0 s on 48 kHz = 3,000 callbacks x 64 frames -> 176,400 source frames.
    for _ in 0..3_000 {
        main_sink.render_frames(64);
    }
    let pos_a = engine.voice_frame_pos(vid_a).unwrap();
    assert!(
        (pos_a as i64 - 176_400).abs() <= 1,
        "44.1k->48k across 3000 x 64-frame blocks drifted: expected 176400 ± 1, got {pos_a}"
    );

    // 4.0 s on 96 kHz = 6,000 callbacks x 64 frames -> 176,400 source frames.
    for _ in 0..6_000 {
        aux_sink.render_frames(64);
    }
    let pos_b = engine.voice_frame_pos(vid_b).unwrap();
    assert!(
        (pos_b as i64 - 176_400).abs() <= 1,
        "44.1k->96k across 6000 x 64-frame blocks drifted: expected 176400 ± 1, got {pos_b}"
    );

    // Seek resets fractional accumulator cleanly.
    engine.seek_voice(vid_a, 10_000).unwrap();
    main_sink.render_frames(64);
    let after_seek = engine.voice_frame_pos(vid_a).unwrap();
    // 10_000 + 64 * (44100/48000 = 0.91875) = 10_058.8 -> floor 10_058.
    assert!(
        (after_seek as i64 - 10_058).abs() <= 1,
        "expected ~10058 after seek+64 frames, got {after_seek}"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn channel_bounds_checks_level_matrix_and_preserves_sibling_alerts() {
    let _guard = HEALTH_TEST_LOCK.lock().unwrap_or_else(|p| p.into_inner());
    clear_routing_alerts();

    let dir = common::temp_dir("matrix_bounds_alerts");
    let (engine, _main_sink) = AudioEngine::new_offline(48_000, 2, Some("dev-main"));
    let _aux_sink = engine.attach_offline_aux("dev-usb-8ch", 48_000, 8);

    // Patch A targets main (2-ch) but lists channel 5 in its patch channels.
    let p_a = OutputPatch::new("Broken Matrix Patch", "dev-main", vec![0, 5]);
    // Patch B targets 8-ch USB device on channels [0, 1].
    let p_b = OutputPatch::new("Healthy USB", "dev-usb-8ch", vec![0, 1]);

    let (ctx, _rx) = real_engine_context(
        Arc::clone(&engine),
        vec![p_a.clone(), p_b.clone()],
        Some(p_a.id),
    );

    // Cue A: out_l/out_r in patch are [0, 5], AND matrix routes column 1 (ch 5 >= 2).
    let mut cue_a = AudioCue::new();
    cue_a.file_path = Some(make_constant_wav(&dir, "a.wav", 0.5, 0.5, 48_000, 48_000));
    cue_a.output_patch_id = Some(p_a.id);
    cue_a.level_matrix = Some(vec![vec![0.0, 0.0], vec![-60.0, 0.0]]);
    cue_a.load(&ctx).unwrap();
    cue_a.go(&ctx).unwrap();

    let expected_key = format!("output-patch-channels:matrix:{}", p_a.id);
    assert!(
        health::snapshot().iter().any(|a| a.key == expected_key),
        "expected scoped matrix bounds warning '{expected_key}'"
    );

    // Cue B: healthy GO on Patch B must NOT clear Cue A's scoped warning.
    let mut cue_b = AudioCue::new();
    cue_b.file_path = Some(make_constant_wav(&dir, "b.wav", 0.5, 0.5, 48_000, 48_000));
    cue_b.output_patch_id = Some(p_b.id);
    cue_b.load(&ctx).unwrap();
    cue_b.go(&ctx).unwrap();

    assert!(
        health::snapshot().iter().any(|a| a.key == expected_key),
        "healthy Cue B must not clobber Cue A's warning '{expected_key}'"
    );

    clear_routing_alerts();
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn channel_bounds_clears_when_broken_cue_stops_and_healthy_cue_fires_on_same_patch() {
    let _guard = HEALTH_TEST_LOCK.lock().unwrap_or_else(|p| p.into_inner());
    clear_routing_alerts();

    let dir = common::temp_dir("matrix_bounds_clear");
    let (engine, mut main_sink) = AudioEngine::new_offline(48_000, 2, Some("dev-main"));
    let p_a = OutputPatch::new("Matrix Patch", "dev-main", vec![0, 5]);
    let (ctx, _rx) = real_engine_context(Arc::clone(&engine), vec![p_a.clone()], Some(p_a.id));

    let mut cue_a = AudioCue::new();
    cue_a.file_path = Some(make_constant_wav(&dir, "a.wav", 0.5, 0.5, 48_000, 48_000));
    cue_a.output_patch_id = Some(p_a.id);
    cue_a.level_matrix = Some(vec![vec![0.0, 0.0], vec![-60.0, 0.0]]);
    cue_a.load(&ctx).unwrap();
    cue_a.go(&ctx).unwrap();

    let key = format!("output-patch-channels:matrix:{}", p_a.id);
    assert!(health::snapshot().iter().any(|a| a.key == key));

    // Stop Cue A, process Stop in RT callback, and gc_voices.
    cue_a.stop(&ctx).unwrap();
    main_sink.render_frames(64);
    engine.gc_voices();

    // Now re-fire Cue A with silent matrix (-60 dB = 0.0 -> width == 0).
    let mut cue_a_fixed = AudioCue::new();
    cue_a_fixed.file_path = Some(make_constant_wav(&dir, "a_fixed.wav", 0.5, 0.5, 48_000, 48_000));
    cue_a_fixed.output_patch_id = Some(p_a.id);
    cue_a_fixed.level_matrix = Some(vec![vec![-60.0, -60.0], vec![-60.0, -60.0]]);
    cue_a_fixed.load(&ctx).unwrap();
    cue_a_fixed.go(&ctx).unwrap();

    assert!(
        !health::snapshot().iter().any(|a| a.key == key),
        "silent matrix after stopping broken cue must clear '{key}'"
    );

    clear_routing_alerts();
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn apply_set_and_remove_output_patch_do_not_kill_unrelated_aux_voices() {
    let _guard = HEALTH_TEST_LOCK.lock().unwrap_or_else(|p| p.into_inner());
    clear_routing_alerts();

    let dir = common::temp_dir("non_disruptive_patch");
    let (engine, mut main_sink) = AudioEngine::new_offline(48_000, 2, Some("dev-main"));

    let mut ws = Workspace::new("PatchEditTest");
    let p1_id = apply_set_output_patch(
        &mut ws,
        &engine,
        None,
        "USB 1".into(),
        "dev-usb-1".into(),
        vec![0, 1],
    );
    let p2_id = apply_set_output_patch(
        &mut ws,
        &engine,
        None,
        "USB 2".into(),
        "dev-usb-2".into(),
        vec![0, 1],
    );
    let p_main_id = apply_set_output_patch(
        &mut ws,
        &engine,
        None,
        "Main".into(),
        "dev-main".into(),
        vec![0, 1],
    );

    let mut aux_1 = engine.attach_offline_aux("dev-usb-1", 48_000, 2);
    let mut aux_2 = engine.attach_offline_aux("dev-usb-2", 48_000, 2);

    let (ctx, _rx) = real_engine_context(
        Arc::clone(&engine),
        ws.output_patches.clone(),
        ws.default_output_patch_id,
    );

    let mut cue_1 = AudioCue::new();
    cue_1.file_path = Some(make_constant_wav(&dir, "1.wav", 0.4, 0.4, 48_000, 48_000));
    cue_1.output_patch_id = Some(p1_id);
    cue_1.load(&ctx).unwrap();
    cue_1.go(&ctx).unwrap();
    let vid_1 = cue_1.voice_id().unwrap();

    let mut cue_2 = AudioCue::new();
    cue_2.file_path = Some(make_constant_wav(&dir, "2.wav", 0.6, 0.6, 48_000, 48_000));
    cue_2.output_patch_id = Some(p2_id);
    cue_2.load(&ctx).unwrap();
    cue_2.go(&ctx).unwrap();
    let vid_2 = cue_2.voice_id().unwrap();

    let mut cue_main = AudioCue::new();
    cue_main.file_path = Some(make_constant_wav(&dir, "m.wav", 0.3, 0.3, 48_000, 48_000));
    cue_main.output_patch_id = Some(p_main_id);
    cue_main.load(&ctx).unwrap();
    cue_main.go(&ctx).unwrap();

    // Edit Patch 1 to point at a new device "dev-usb-3".
    apply_set_output_patch(
        &mut ws,
        &engine,
        Some(&p1_id.to_string()),
        "USB 1 Reassigned".into(),
        "dev-usb-3".into(),
        vec![0, 1],
    );

    // Unrelated aux_2 and main continue playing with zero interruption;
    // even retired aux_1 finishes its in-flight voice cleanly without abrupt kill!
    assert_eq!(engine.voice_state(vid_2), Some(VoiceState::Playing));
    assert_eq!(engine.aux_stream_retired("dev-usb-2"), Some(false));
    assert_eq!(engine.aux_stream_retired("dev-usb-1"), Some(true));
    assert!(aux_2.render_frames(128).iter().any(|s| s.abs() > 0.1));
    assert!(main_sink.render_frames(128).iter().any(|s| s.abs() > 0.1));
    assert!(aux_1.render_frames(128).iter().any(|s| s.abs() > 0.1));

    // Remove Patch 1 completely: aux_2 must still stay untouched.
    apply_remove_output_patch(&mut ws, &engine, p1_id).expect("remove p1");
    assert_eq!(engine.voice_state(vid_2), Some(VoiceState::Playing));
    assert!(aux_2.render_frames(128).iter().any(|s| s.abs() > 0.1));

    // Once vid_1 stops, gc_voices reaps retired dev-usb-1 while keeping dev-usb-2.
    cue_1.stop(&ctx).unwrap();
    aux_1.render_frames(128);
    engine.gc_voices();
    assert_eq!(engine.voice_state(vid_1), None);
    assert_eq!(engine.voice_state(vid_2), Some(VoiceState::Playing));
    assert!(!engine.active_aux_devices().contains(&"dev-usb-1".to_string()));
    assert!(engine.active_aux_devices().contains(&"dev-usb-2".to_string()));

    clear_routing_alerts();
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn absent_device_fallback_mid_playback_disconnect_and_windows_enumeration() {
    let _guard = HEALTH_TEST_LOCK.lock().unwrap_or_else(|p| p.into_inner());
    clear_routing_alerts();

    // 1. Bounded enumeration and default device id never panic on Windows.
    let enumerated = run_bounded(ENUM_TIMEOUT, enumerate_output_devices)
        .expect("bounded device enumeration completed within ENUM_TIMEOUT");
    let mut mgr = DeviceManager::new();
    mgr.replace_cache(enumerated.clone());
    assert_eq!(mgr.devices().len(), enumerated.len());
    let _ = DeviceManager::default_device_id();

    // 2. Startup with a missing configured device degrades cleanly (fallback or Err, never panic).
    let missing_cfg = MachineAudioConfig {
        device_id: Some("__missing_usb_interface__".into()),
        ..MachineAudioConfig::default()
    };
    if let Ok(real_engine) = AudioEngine::new(&missing_cfg) {
        assert!(real_engine.audio_health().in_fallback);
    }

    // 3. GO-time routing to an absent aux device falls back to main + raises scoped warning.
    let dir = common::temp_dir("absent_and_disconnect");
    let (engine, mut main_sink) = AudioEngine::new_offline(48_000, 2, Some("dev-main"));
    let mut live_aux = engine.attach_offline_aux("dev-usb-live", 48_000, 2);

    let p_absent = OutputPatch::new("Missing USB", "__absent_usb_device__", vec![0, 1]);
    let p_live = OutputPatch::new("Live USB", "dev-usb-live", vec![0, 1]);
    let (ctx, _rx) = real_engine_context(
        Arc::clone(&engine),
        vec![p_absent.clone(), p_live.clone()],
        Some(p_live.id),
    );

    let mut cue_absent = AudioCue::new();
    cue_absent.file_path = Some(make_constant_wav(&dir, "absent.wav", 0.35, 0.35, 48_000, 48_000));
    cue_absent.output_patch_id = Some(p_absent.id);
    cue_absent.load(&ctx).unwrap();
    cue_absent.go(&ctx).unwrap();

    assert!(
        health::snapshot()
            .iter()
            .any(|a| a.key == "output-patch-device:__absent_usb_device__"),
        "absent aux device must raise scoped output-patch-device alert"
    );
    assert!(
        main_sink.render_frames(128).iter().any(|s| s.abs() > 0.1),
        "fallback cue must play audibly on main sink"
    );

    // 4. Mid-playback aux disconnect preserves active cue by falling back to main.
    let mut cue_live = AudioCue::new();
    cue_live.file_path = Some(make_constant_wav(&dir, "live.wav", 0.65, 0.65, 48_000, 48_000));
    cue_live.output_patch_id = Some(p_live.id);
    cue_live.load(&ctx).unwrap();
    cue_live.go(&ctx).unwrap();
    assert!(live_aux.render_frames(128).iter().any(|s| s.abs() > 0.1));

    live_aux.mark_failed();
    let updates = engine.check_aux_streams();
    assert!(
        updates.iter().any(|u| matches!(
            u,
            AuxHealthUpdate::Lost { device_id, voices_fell_back: 1, .. } if device_id == "dev-usb-live"
        )),
        "expected Lost update for dev-usb-live, got {updates:?}"
    );
    assert!(
        main_sink.render_frames(128).iter().any(|s| s.abs() > 0.4),
        "disconnected aux voice must continue playing on main sink"
    );
    engine.gc_voices();

    clear_routing_alerts();
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn apply_set_output_patch_preserves_active_oob_channel_alert_and_clears_after_stop() {
    let _guard = HEALTH_TEST_LOCK.lock().unwrap_or_else(|p| p.into_inner());
    clear_routing_alerts();

    let dir = common::temp_dir("patch_edit_oob_retain");
    let (engine, mut main_sink) = AudioEngine::new_offline(48_000, 2, Some("dev-main"));

    let mut ws = Workspace::new("PatchAlertRetain");
    let patch_id = apply_set_output_patch(
        &mut ws,
        &engine,
        None,
        "Broken".into(),
        "dev-main".into(),
        vec![0, 5],
    );

    let (ctx, _rx) = real_engine_context(
        Arc::clone(&engine),
        ws.output_patches.clone(),
        ws.default_output_patch_id,
    );

    let mut cue = AudioCue::new();
    cue.file_path = Some(make_constant_wav(&dir, "oob.wav", 0.5, 0.5, 48_000, 48_000));
    cue.output_patch_id = Some(patch_id);
    cue.load(&ctx).unwrap();
    cue.go(&ctx).unwrap();

    let alert_key = format!("output-patch-channels:patch:{patch_id}");
    assert!(
        health::snapshot().iter().any(|a| a.key == alert_key),
        "expected active OOB alert '{alert_key}' before patch edit"
    );

    // Renaming or editing the patch while the OOB voice is still playing must preserve the alert.
    apply_set_output_patch(
        &mut ws,
        &engine,
        Some(&patch_id.to_string()),
        "Broken Renamed".into(),
        "dev-main".into(),
        vec![0, 5],
    );
    assert!(
        health::snapshot().iter().any(|a| a.key == alert_key),
        "renaming OOB patch while voice is playing must preserve '{alert_key}'"
    );

    apply_set_output_patch(
        &mut ws,
        &engine,
        Some(&patch_id.to_string()),
        "Fixed Channels".into(),
        "dev-main".into(),
        vec![0, 1],
    );
    assert!(
        health::snapshot().iter().any(|a| a.key == alert_key),
        "active voice still holds [0, 5] until it stops — alert must remain"
    );

    // Once the OOB voice stops and is GC'd, reconciling/editing clears the alert cleanly.
    cue.stop(&ctx).unwrap();
    main_sink.render_frames(64);
    engine.gc_voices();
    apply_set_output_patch(
        &mut ws,
        &engine,
        Some(&patch_id.to_string()),
        "Fixed Channels".into(),
        "dev-main".into(),
        vec![0, 1],
    );
    assert!(
        !health::snapshot().iter().any(|a| a.key == alert_key),
        "after OOB voice stops, editing patch must clear '{alert_key}'"
    );

    clear_routing_alerts();
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn live_crosspoint_and_level_matrix_routing_and_alert_transitions() {
    let _guard = HEALTH_TEST_LOCK.lock().unwrap_or_else(|p| p.into_inner());
    clear_routing_alerts();

    let dir = common::temp_dir("live_matrix_transitions");
    let (engine, mut main_sink) = AudioEngine::new_offline(48_000, 2, Some("dev-main"));
    let p_oob = OutputPatch::new("OOB Patch", "dev-main", vec![0, 5]);
    let (ctx, _rx) = real_engine_context(Arc::clone(&engine), vec![p_oob.clone()], Some(p_oob.id));

    let patch_key = format!("output-patch-channels:patch:{}", p_oob.id);
    let mat_key = format!("output-patch-channels:matrix:{}", p_oob.id);

    // 1. Start Cue A in pan mode [0, 5] on 2ch main -> patch: alert raised.
    let mut cue_a = AudioCue::new();
    cue_a.file_path = Some(make_constant_wav(&dir, "a.wav", 0.4, 0.4, 48_000, 48_000));
    cue_a.output_patch_id = Some(p_oob.id);
    cue_a.load(&ctx).unwrap();
    cue_a.go(&ctx).unwrap();
    let vid_a = cue_a.voice_id().unwrap();
    assert!(health::snapshot().iter().any(|a| a.key == patch_key));

    // Out-of-range crosspoint (>= 16) is ignored cleanly with zero bogus alert.
    engine.set_voice_crosspoint(vid_a, 0, 16, 1.0).unwrap();
    assert!(!health::snapshot().iter().any(|a| a.key == mat_key));
    assert!(health::snapshot().iter().any(|a| a.key == patch_key));

    // Switching to healthy crosspoint ch 1 clears pan alert and plays on ch 1.
    engine.set_voice_crosspoint(vid_a, 0, 1, 1.0).unwrap();
    assert!(!health::snapshot().iter().any(|a| a.key == patch_key));
    let pcm_1 = main_sink.render_frames(64);
    assert!(max_abs_channel(&pcm_1, 2, 0) == 0.0);
    assert!((max_abs_channel(&pcm_1, 2, 1) - 0.4).abs() < 1e-4);

    // Setting an OOB crosspoint raises matrix: alert; resetting to 0.0 clears it.
    engine.set_voice_crosspoint(vid_a, 1, 5, 1.0).unwrap();
    assert!(health::snapshot().iter().any(|a| a.key == mat_key));
    engine.set_voice_crosspoint(vid_a, 1, 5, 0.0).unwrap();
    assert!(!health::snapshot().iter().any(|a| a.key == mat_key));

    // 2. Start Cue B in pan mode [0, 5] -> patch: alert; apply healthy LevelMatrix 25 times.
    let mut cue_b = AudioCue::new();
    cue_b.file_path = Some(make_constant_wav(&dir, "b.wav", 0.3, 0.3, 48_000, 48_000));
    cue_b.output_patch_id = Some(p_oob.id);
    cue_b.load(&ctx).unwrap();
    cue_b.go(&ctx).unwrap();
    let vid_b = cue_b.voice_id().unwrap();
    assert!(health::snapshot().iter().any(|a| a.key == patch_key));

    let healthy_mat = LevelMatrix::new(&[vec![1.0, 0.0], vec![0.0, 0.0]]).unwrap();
    for _ in 0..25 {
        engine.set_voice_level_matrix(vid_b, Some(&healthy_mat)).unwrap();
    }
    assert!(!health::snapshot().iter().any(|a| a.key == patch_key));
    assert!(!health::snapshot().iter().any(|a| a.key == mat_key));

    cue_a.stop(&ctx).unwrap();
    cue_b.stop(&ctx).unwrap();
    main_sink.render_frames(64);
    engine.gc_voices();

    clear_routing_alerts();
    let _ = std::fs::remove_dir_all(&dir);
}
