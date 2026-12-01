mod common;

use std::fs;
use std::sync::Arc;
use std::time::{Duration, Instant};

use uuid::Uuid;

use inkue_lib::commands::device_cmds::{apply_remove_output_patch, apply_set_output_patch};
use inkue_lib::cue::audio_cue::AudioCue;
use inkue_lib::cue::media_decode::decode_audio_track;
use inkue_lib::cue::traits::Cue;
use inkue_lib::cue::types::{CueState, FadeCurve, FadeSpec};
use inkue_lib::engine::audio_engine::AuxHealthUpdate;
use inkue_lib::engine::device_manager::{
    enumerate_output_devices, run_bounded, OutputPatch, ENUM_TIMEOUT,
};
use inkue_lib::engine::ring_command::AudioStatus;
use inkue_lib::engine::voice::{LevelMatrix, Voice, VoiceState};
use inkue_lib::engine::AudioEngine;
use inkue_lib::health;
use inkue_lib::preferences::MachineAudioConfig;
use inkue_lib::show::cue_list::CueList;
use inkue_lib::show::transport::Transport;
use inkue_lib::show::Workspace;

// ===========================================================================
// F1 — MP3 Import & Decode Boundaries (Tier 2)
// ===========================================================================

#[test]
fn t2_f1_all_50_real_mp3s_decode_without_error() {
    let mp3s = common::all_50_real_mp3s();
    assert_eq!(
        mp3s.len(),
        50,
        "Expected all 50 real MP3s across Renatus Sound Effects + Renatus Audio, found {}",
        mp3s.len()
    );

    for (idx, path) in mp3s.iter().enumerate() {
        let p = path.clone();
        let res = common::with_timeout(20, &format!("decode[{idx}] {}", path.display()), move || {
            decode_audio_track(&p)
        })
        .unwrap_or_else(|e| panic!("MP3 #{idx} decode error ({}): {e}", path.display()))
        .unwrap_or_else(|| panic!("MP3 #{idx} had no audio track ({})", path.display()));

        let (samples, ch, sr) = res;
        assert_eq!(ch, 2, "MP3 #{idx} channel count ({})", path.display());
        assert!(
            sr == 44_100 || sr == 48_000,
            "MP3 #{idx} unexpected sr={sr} ({})",
            path.display()
        );
        assert!(
            !samples.is_empty() && common::peak_abs(&samples) > 0.01,
            "MP3 #{idx} empty/silent ({})",
            path.display()
        );
    }
}

#[test]
fn t2_f1_large_2mb_id3v2_cover_art_mp3() {
    let path = common::audio_dir()
        .join("Macklemore & Ryan Lewis feat. Ray Dalton - Can't Hold Us [Start 01-25].mp3");
    let expected = common::ffprobe_duration_secs(&path);
    let p = path.clone();
    let (samples, ch, sr) = common::with_timeout(20, "2MB APIC MP3", move || {
        decode_audio_track(&p)
    })
    .expect("2MB ID3v2+APIC MP3 should decode")
    .expect("audio track");
    assert_eq!(ch, 2);
    assert_eq!(sr, 44_100);
    let actual = samples.len() as f64 / ch as f64 / sr as f64;
    assert!(
        (actual - expected).abs() <= 0.3,
        "duration mismatch: actual={actual:.3}s vs ffprobe={expected:.3}s"
    );
}

#[test]
fn t2_f1_raw_cbr_mp3_without_xing_info_header() {
    let tmp = common::TempDir::new("t2_f1_raw_cbr");
    let mp3 = tmp.path().join("raw_cbr_no_xing.mp3");
    common::synth_raw_cbr_mp3(&mp3, 440.0, 2.0);

    let p = mp3.clone();
    let (samples, ch, sr) = common::with_timeout(15, "raw CBR no Xing", move || {
        decode_audio_track(&p)
    })
    .expect("raw CBR MP3 without Xing/Info must decode")
    .expect("audio track");
    assert_eq!(ch, 2);
    assert!(sr >= 44_100);
    let dur = samples.len() as f64 / ch as f64 / sr as f64;
    assert!(
        (dur - 2.0).abs() <= 0.2,
        "raw CBR duration expected ~2.0s, got {dur:.3}s"
    );
    assert!(common::peak_abs(&samples) > 0.1);
}

#[test]
fn t2_f1_vbr_xing_mp3_seek_and_duration() {
    let path = common::sfx_dir().join("Turbo Street Funk - The Price Is Right Losing Horn.mp3");
    let expected = common::ffprobe_duration_secs(&path);

    let engine = common::open_real_engine();
    let (ctx, _rx) = common::real_audio_context(engine.clone(), Vec::new(), None);
    let mut cue = common::loaded_audio_cue("XingHorn", &path, None, &ctx);
    let dur = cue.file_duration().unwrap().as_secs_f64();
    assert!(
        (dur - expected).abs() <= 0.2,
        "Xing VBR duration {dur:.3}s vs ffprobe {expected:.3}s"
    );

    cue.go(&ctx).expect("go");
    let vid = cue.voice_id().unwrap();
    std::thread::sleep(Duration::from_millis(60));
    cue.seek(2_500, &ctx);
    std::thread::sleep(Duration::from_millis(80));
    let pos = engine.voice_position_ms(vid).unwrap_or(0);
    let _ = cue.hard_stop(&ctx);
    assert!(
        pos >= 2_400,
        "seek(2500ms) on Xing VBR MP3 should advance to >=2400ms, got {pos}ms"
    );
}

#[test]
fn t2_f1_48khz_mp3s_decode_exact_sr() {
    let files = [
        "AC-DC - Thunderstruck [Start 00-25].mp3",
        "David Guetta feat. Sia - Titanium [Start 00-58].mp3",
        "Kygo & Whitney Houston - Higher Love [Start 00-49].mp3",
        "Pitbull feat. John Ryan - Fireball [Start 00-30].mp3",
    ];
    for f in files {
        let path = common::audio_dir().join(f);
        let p = path.clone();
        let (samples, ch, sr) = common::with_timeout(20, f, move || decode_audio_track(&p))
            .unwrap()
            .unwrap();
        assert_eq!(sr, 48_000, "expected 48000 Hz for {f}");
        assert_eq!(ch, 2);
        assert!(!samples.is_empty());
    }
}

#[test]
fn t2_f1_apev2_plus_id3v1_plus_id3v2_mp3() {
    let path = common::audio_dir().join("The White Stripes - Seven Nation Army [Start 00-00].mp3");
    let expected = common::ffprobe_duration_secs(&path);
    let p = path.clone();
    let (samples, ch, sr) = common::with_timeout(20, "APEv2+ID3v1+ID3v2", move || {
        decode_audio_track(&p)
    })
    .expect("APEv2+ID3v1+ID3v2 MP3 must decode")
    .expect("audio track");
    assert_eq!(ch, 2);
    assert_eq!(sr, 44_100);
    let actual = samples.len() as f64 / ch as f64 / sr as f64;
    assert!((actual - expected).abs() <= 0.3);
}

#[test]
fn t2_f1_unicode_motley_crue_and_special_chars() {
    let cases = [
        common::audio_dir().join("Mötley Crüe - Kickstart My Heart [Start 00-15].mp3"),
        common::audio_dir()
            .join("C+C Music Factory - Gonna Make You Sweat (Everybody Dance Now) [Start 00-10].mp3"),
        common::audio_dir().join("Guns N' Roses - Paradise City [Start 00-00].mp3"),
        common::sfx_dir().join("Merv Griffin - Jeopardy! Main Theme (Think!).mp3"),
        common::audio_dir()
            .join("Randall cloud - - Oreo Wonderfilled Grammy Commercial [Start 00-00].mp3"),
    ];
    for path in cases {
        let p = path.clone();
        let (samples, ch, sr) = common::with_timeout(20, "unicode/special MP3", move || {
            decode_audio_track(&p)
        })
        .unwrap_or_else(|e| panic!("failed decoding {}: {e}", path.display()))
        .unwrap();
        assert_eq!(ch, 2);
        assert!(sr == 44_100 || sr == 48_000);
        assert!(common::peak_abs(&samples) > 0.01);
    }
}

// ===========================================================================
// F2 — Corrupt / Empty / Non-Media Boundaries (Tier 2 Rust)
// ===========================================================================

#[test]
fn t2_f2_zero_byte_and_corrupt_mp3_graceful_error() {
    let tmp = common::TempDir::new("t2_f2_corrupt");
    let empty_mp3 = tmp.path().join("empty.mp3");
    let garbage_mp3 = tmp.path().join("garbage.mp3");
    let trunc_id3_mp3 = tmp.path().join("truncated_id3.mp3");
    let txt_file = tmp.path().join("notes.txt");
    let png_file = tmp.path().join("cover.png");

    fs::write(&empty_mp3, b"").unwrap();
    fs::write(&garbage_mp3, vec![0xA5u8; 4096]).unwrap();
    // Valid ID3v2.4 magic header claiming 100 KB but truncated immediately
    fs::write(&trunc_id3_mp3, b"ID3\x04\x00\x00\x00\x06\x10\x00\xff\xfb").unwrap();
    fs::write(&txt_file, b"This is plain text, not audio.").unwrap();
    fs::write(&png_file, b"\x89PNG\r\n\x1a\n\x00\x00\x00\rIHDR").unwrap();

    for bad in [empty_mp3, garbage_mp3, trunc_id3_mp3, txt_file, png_file] {
        let p = bad.clone();
        let res = common::with_timeout(15, &format!("bad file {}", bad.display()), move || {
            decode_audio_track(&p)
        });
        assert!(
            !matches!(res, Ok(Some((ref s, _, _))) if !s.is_empty()),
            "corrupt/non-media file {} must not return non-empty decoded audio",
            bad.display()
        );
    }
}

// ===========================================================================
// F3 — Transport & Fractional SRC Boundaries (Tier 2)
// ===========================================================================

#[test]
fn t2_f3_fractional_src_phase_44100_to_48000_zero_drift() {
    // Play a 48 kHz reference voice (rate=1.0 -> exact 1:1 with 48 kHz WASAPI)
    // concurrently with a 44.1 kHz voice at rate=1.002 (so frames/callback is
    // non-integer even on 480-frame 10ms WASAPI blocks: 44100/48000*1.002*480 = 441.882).
    // If fractional phase is truncated to u64 per callback, ~0.882 frames are lost
    // every 10ms -> ~220 frames (~5.0 ms) drift over 2.5 seconds.
    // With fractional phase preserved, drift stays <= 2 ms (1ms quantization per read).
    let engine = common::open_real_engine();
    let out_sr = engine.sample_rate();
    assert_eq!(out_sr, 48_000, "test expects 48 kHz WASAPI output");

    let ref_pcm = Arc::new(common::sine(440.0, 5.0, 48_000, 2));
    let test_pcm = Arc::new(common::sine(440.0, 5.0, 44_100, 2));

    let v_ref = Voice::new(ref_pcm, 2, 48_000, 0.0, 0.0);
    let v_test = Voice::new(test_pcm, 2, 44_100, 0.0, 0.0);
    let test_rate = 1.002_f32;
    v_test.inner.set_rate(test_rate);

    let id_ref = engine.play_voice(v_ref).expect("play ref");
    let id_test = engine.play_voice(v_test).expect("play test");

    common::wait_voice_advances(&engine, id_ref, 50, Duration::from_secs(2));
    let ref_start = engine.voice_position_ms(id_ref).unwrap();
    let test_start = engine.voice_position_ms(id_test).unwrap();

    std::thread::sleep(Duration::from_millis(2_500));

    let ref_end = engine.voice_position_ms(id_ref).unwrap();
    let test_end = engine.voice_position_ms(id_test).unwrap();
    let _ = engine.panic_stop_all();

    let ref_delta = (ref_end - ref_start) as f64;
    let test_delta = (test_end - test_start) as f64;
    let expected_test_delta = ref_delta * test_rate as f64;
    let drift_ms = (test_delta - expected_test_delta).abs();

    assert!(
        drift_ms <= 2.0,
        "fractional SRC phase drift too large: actual_delta={test_delta:.1}ms vs expected={expected_test_delta:.1}ms (drift={drift_ms:.2}ms; likely frame_pos u64 truncation across callbacks)"
    );

    // Deterministic 64-frame callback invariant check via OfflineRenderSink
    let (off_eng, mut sink) = AudioEngine::new_offline(48_000, 2, None);
    let off_ref = Voice::new(Arc::new(common::sine(440.0, 5.0, 48_000, 2)), 2, 48_000, 0.0, 0.0);
    let off_test = Voice::new(Arc::new(common::sine(440.0, 5.0, 44_100, 2)), 2, 44_100, 0.0, 0.0);
    off_test.inner.set_rate(test_rate);
    let id_off_ref = off_eng.play_voice(off_ref).expect("offline ref");
    let id_off_test = off_eng.play_voice(off_test).expect("offline test");
    for _ in 0..1875 {
        let _ = sink.render_frames(64);
    }
    let off_ref_pos = off_eng.voice_fractional_frame_pos(id_off_ref).unwrap();
    let off_test_pos = off_eng.voice_fractional_frame_pos(id_off_test).unwrap();
    let expected_off_test = off_ref_pos * (44_100.0 / 48_000.0) * test_rate as f64;
    let frame_err = (off_test_pos - expected_off_test).abs();
    assert!(
        frame_err < 1.0,
        "offline 64-frame SRC phase drift too large: actual={off_test_pos:.3} vs expected={expected_off_test:.3} (err={frame_err:.3} frames)"
    );
}

#[test]
fn t2_f3_go_while_loading_or_broken_cue_no_panic() {
    let engine = common::open_real_engine();
    let (ctx, _rx) = common::real_audio_context(engine.clone(), Vec::new(), None);

    let mut unloaded = AudioCue::new();
    unloaded.file_path = Some(common::sfx_dir().join("Boots Randolph - Yakety Sax (Benny Hill Theme).mp3"));
    let err = unloaded.go(&ctx);
    assert!(err.is_err(), "unloaded cue go() must return Err");
    assert_eq!(
        unloaded.state(),
        CueState::Standby,
        "failed go() must roll state back to Standby"
    );

    let mut empty = AudioCue::new();
    assert!(empty.go(&ctx).is_err());
    assert_eq!(empty.state(), CueState::Standby);

    // Also exercise Transport::go on a CueList containing an unloaded cue + valid sibling
    let valid_path = common::sfx_dir().join("Turbo Street Funk - The Price Is Right Losing Horn.mp3");
    let valid_cue = common::loaded_audio_cue("ValidSibling", &valid_path, None, &ctx);
    let valid_id = valid_cue.id();
    let broken_id = unloaded.id();

    let mut cl = CueList::new("BrokenTransport");
    cl.push(Box::new(unloaded));
    cl.push(Box::new(valid_cue));

    let mut transport = Transport::new(ctx);
    assert!(transport.go(&mut cl).is_err(), "Transport::go on unloaded cue must return Err");
    assert_eq!(cl.get(&broken_id).unwrap().state(), CueState::Standby);
    transport
        .go_by_id(&mut cl, &valid_id)
        .expect("Transport::go_by_id on valid sibling after broken cue must succeed");
    assert_eq!(cl.get(&valid_id).unwrap().state(), CueState::Running);
    let vid = cl.get(&valid_id).unwrap().playing_voice_id().unwrap();
    assert!(common::wait_voice_advances(&engine, vid, 20, Duration::from_secs(2)) >= 20);
    let _ = transport.hard_stop_all(&mut cl);
}

#[test]
fn t2_f3_sub_sample_fade_and_zero_duration_slice() {
    let tmp = common::TempDir::new("t2_f3_zero_slice");
    let wav = tmp.path().join("tone.wav");
    common::write_wav_pcm16(&wav, &common::sine(440.0, 0.5, 48_000, 2), 2, 48_000);

    let engine = common::open_real_engine();
    let (ctx, _rx) = common::real_audio_context(engine.clone(), Vec::new(), None);
    let mut cue = common::loaded_audio_cue("ZeroFadeSlice", &wav, None, &ctx);
    cue.fade_in = Some(FadeSpec {
        duration_ms: 0,
        curve: FadeCurve::Exponential,
    });
    cue.fade_out = Some(FadeSpec {
        duration_ms: 0,
        curve: FadeCurve::Linear,
    });
    cue.start_time = Some(Duration::from_millis(100));
    cue.end_time = Some(Duration::from_millis(100));

    cue.go(&ctx).expect("go with zero fade/zero window");
    std::thread::sleep(Duration::from_millis(50));
    cue.stop(&ctx).expect("stop");
    let _ = engine.panic_stop_all();
    assert_eq!(cue.state(), CueState::Standby);
}

#[test]
fn t2_f3_rapid_go_pause_resume_stop_stress() {
    let engine = common::open_real_engine();
    let (ctx, _rx) = common::real_audio_context(engine.clone(), Vec::new(), None);
    let path = common::sfx_dir().join("Boots Randolph - Yakety Sax (Benny Hill Theme).mp3");
    let mut cue = common::loaded_audio_cue("Stress", &path, None, &ctx);

    for cycle in 0..20 {
        cue.go(&ctx)
            .unwrap_or_else(|e| panic!("cycle {cycle} go failed: {e}"));
        std::thread::sleep(Duration::from_millis(5));
        cue.pause(&ctx)
            .unwrap_or_else(|e| panic!("cycle {cycle} pause failed: {e}"));
        assert_eq!(cue.state(), CueState::Paused);
        cue.resume(&ctx)
            .unwrap_or_else(|e| panic!("cycle {cycle} resume failed: {e}"));
        assert_eq!(cue.state(), CueState::Running);
        cue.hard_stop(&ctx)
            .unwrap_or_else(|e| panic!("cycle {cycle} hard_stop failed: {e}"));
        assert_eq!(cue.state(), CueState::Standby);
        engine.gc_voices();
    }
    let _ = engine.panic_stop_all();
}

#[test]
fn t2_f3_eof_fade_completes_cleanly() {
    let tmp = common::TempDir::new("t2_f3_eof_fade");
    let wav = tmp.path().join("short_eof.wav");
    common::write_wav_pcm16(&wav, &common::sine(440.0, 0.35, 48_000, 2), 2, 48_000);

    let engine = common::open_real_engine();
    let (ctx, _rx) = common::real_audio_context(engine.clone(), Vec::new(), None);
    let mut cue = common::loaded_audio_cue("EofFade", &wav, None, &ctx);
    cue.fade_out = Some(FadeSpec {
        duration_ms: 150,
        curve: FadeCurve::SCurve,
    });
    cue.go(&ctx).expect("go");
    let vid = cue.voice_id().unwrap();

    let mut completed = false;
    let start = Instant::now();
    while start.elapsed() < Duration::from_secs(2) {
        cue.tick(&ctx).expect("tick");
        for st in engine.drain_status() {
            if matches!(st, AudioStatus::Completed { voice_id } if voice_id == vid) {
                completed = true;
            }
        }
        if completed {
            break;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    let _ = engine.panic_stop_all();
    assert!(completed, "voice with EOF fade-out should emit Completed");
}

// ===========================================================================
// F4 — Per-Cue Device & Non-Disruptive OutputPatch Boundaries (Tier 2)
// ===========================================================================

#[test]
fn t2_f4_16_cues_with_distinct_device_assignments() {
    let tmp = common::TempDir::new("t2_f4_16cues");
    let show_path = tmp.path().join("16_cues.inkue");
    let (_default_id, devices) = common::discover_devices();
    assert!(devices.len() >= 2, "expected >= 2 WASAPI devices");

    let mut ws = Workspace::new("SixteenDevices");
    let mut patch_ids = Vec::new();
    for i in 0..16 {
        let dev = &devices[i % devices.len()];
        let ch_pair = if dev.channels >= 8 {
            let base = ((i % 4) * 2) as u16;
            vec![base, base + 1]
        } else {
            vec![0, 1]
        };
        let patch = OutputPatch::new(format!("Patch-{i}"), dev.id.clone(), ch_pair);
        patch_ids.push((patch.id, dev.id.clone()));
        ws.output_patches.push(patch);

        let mut cue = AudioCue::new();
        cue.set_name(format!("Cue-{i}"));
        cue.output_patch_id = Some(patch_ids[i].0);
        ws.active_cue_list_mut().unwrap().push(Box::new(cue));
    }
    ws.save(Some(show_path.clone())).expect("save");

    let loaded = Workspace::load(show_path, &common::full_registry()).expect("load");
    assert_eq!(loaded.output_patches.len(), 16);
    let cues = &loaded.active_cue_list().unwrap().cues;
    assert_eq!(cues.len(), 16);
    for (i, cue) in cues.iter().enumerate() {
        assert_eq!(cue.output_patch_id(), Some(patch_ids[i].0));
        let p = loaded
            .output_patches
            .iter()
            .find(|p| p.id == patch_ids[i].0)
            .unwrap();
        assert_eq!(p.device_id, patch_ids[i].1);
    }
}

#[test]
fn t2_f4_non_disruptive_patch_edit_preserves_other_aux_voices() {
    let _guard = common::lock_health();

    let (default_id, devices) = common::discover_devices();
    let aux_devs: Vec<_> = devices
        .iter()
        .filter(|d| Some(d.id.as_str()) != default_id.as_deref())
        .collect();
    assert!(
        aux_devs.len() >= 2,
        "need >= 2 non-default WASAPI devices to test non-disruptive aux patch edits"
    );

    let engine = common::open_real_engine();
    let mut ws = Workspace::new("NonDisruptive");
    let pa_id = apply_set_output_patch(
        &mut ws,
        &engine,
        None,
        "Patch A".into(),
        aux_devs[0].id.clone(),
        vec![0, 1],
    );
    let _pb_id = apply_set_output_patch(
        &mut ws,
        &engine,
        None,
        "Patch B".into(),
        aux_devs[1].id.clone(),
        vec![0, 1],
    );

    let samples = Arc::new(common::sine(440.0, 5.0, 48_000, 2));
    let v_a = Voice::new(samples.clone(), 2, 48_000, 0.0, 0.0);
    let _vid_a = engine
        .play_voice_routed(v_a, Some(&aux_devs[0].id))
        .expect("play aux A");
    let v_b = Voice::new(samples.clone(), 2, 48_000, 0.0, 0.0);
    let vid_b = engine
        .play_voice_routed(v_b, Some(&aux_devs[1].id))
        .expect("play aux B");

    let pos1 = common::wait_voice_advances(&engine, vid_b, 30, Duration::from_secs(2));
    assert!(pos1 >= 30);
    assert_eq!(engine.voice_state(vid_b), Some(VoiceState::Playing));

    // Edit unrelated Patch A via real command handler while aux B is actively playing
    apply_set_output_patch(
        &mut ws,
        &engine,
        Some(&pa_id.to_string()),
        "Patch A Edited".into(),
        aux_devs[0].id.clone(),
        vec![0],
    );

    std::thread::sleep(Duration::from_millis(80));
    assert_eq!(
        engine.voice_state(vid_b),
        Some(VoiceState::Playing),
        "unrelated aux voice B must remain Playing after apply_set_output_patch"
    );
    assert_eq!(
        engine.aux_stream_retired(&aux_devs[1].id),
        Some(false),
        "aux B stream must remain active (not retired)"
    );
    let pos2 = engine
        .voice_position_ms(vid_b)
        .expect("unrelated aux voice B must still exist");
    let _ = engine.panic_stop_all();
    assert!(pos2 > pos1, "unrelated aux voice B must keep advancing ({pos1}ms -> {pos2}ms)");

    // Offline deterministic verification that aux B keeps rendering non-zero PCM
    let (off_eng, _main_sink) = AudioEngine::new_offline(48_000, 2, Some("main"));
    let mut ws_off = Workspace::new("OfflineNonDisruptive");
    let off_pa = apply_set_output_patch(&mut ws_off, &off_eng, None, "A".into(), "aux-a".into(), vec![0, 1]);
    let _off_pb = apply_set_output_patch(&mut ws_off, &off_eng, None, "B".into(), "aux-b".into(), vec![0, 1]);
    let mut sink_a = off_eng.attach_offline_aux("aux-a", 48_000, 2);
    let mut sink_b = off_eng.attach_offline_aux("aux-b", 48_000, 2);
    let _vid_off_a = off_eng
        .play_voice_routed(Voice::new(samples.clone(), 2, 48_000, 1.0, 0.0), Some("aux-a"))
        .unwrap();
    let vid_off_b = off_eng
        .play_voice_routed(Voice::new(samples, 2, 48_000, 1.0, 0.0), Some("aux-b"))
        .unwrap();
    let _ = sink_a.render_frames(480);
    let _ = sink_b.render_frames(480);
    apply_set_output_patch(&mut ws_off, &off_eng, Some(&off_pa.to_string()), "A-edit".into(), "aux-a".into(), vec![0]);
    let pcm_after = sink_b.render_frames(480);
    assert_eq!(off_eng.voice_state(vid_off_b), Some(VoiceState::Playing));
    assert_eq!(off_eng.aux_stream_retired("aux-b"), Some(false));
    assert!(common::peak_abs(&pcm_after) > 0.1, "offline aux B must keep rendering PCM after unrelated patch edit");
}

#[test]
fn t2_f4_non_disruptive_patch_remove_preserves_other_aux_voices() {
    let _guard = common::lock_health();

    let (default_id, devices) = common::discover_devices();
    let aux_devs: Vec<_> = devices
        .iter()
        .filter(|d| Some(d.id.as_str()) != default_id.as_deref())
        .collect();
    let aux_b = common::find_aux_device(default_id.as_deref(), &devices)
        .expect("need aux device");
    let other_dev_id = aux_devs
        .iter()
        .find(|d| d.id != aux_b.id)
        .map(|d| d.id.clone())
        .unwrap_or_else(|| "other-dev".to_string());

    let engine = common::open_real_engine();
    let mut ws = Workspace::new("RemovePatch");
    let pa_id = apply_set_output_patch(
        &mut ws,
        &engine,
        None,
        "To Remove".into(),
        other_dev_id.clone(),
        vec![0, 1],
    );
    let _pb_id = apply_set_output_patch(
        &mut ws,
        &engine,
        None,
        "Keep".into(),
        aux_b.id.clone(),
        vec![0, 1],
    );

    let samples = Arc::new(common::sine(440.0, 5.0, 48_000, 2));
    let v_b = Voice::new(samples.clone(), 2, 48_000, 0.0, 0.0);
    let vid_b = engine
        .play_voice_routed(v_b, Some(&aux_b.id))
        .expect("play aux B");
    let pos1 = common::wait_voice_advances(&engine, vid_b, 30, Duration::from_secs(2));
    assert_eq!(engine.voice_state(vid_b), Some(VoiceState::Playing));

    apply_remove_output_patch(&mut ws, &engine, pa_id).expect("apply_remove_output_patch");

    std::thread::sleep(Duration::from_millis(80));
    assert_eq!(
        engine.voice_state(vid_b),
        Some(VoiceState::Playing),
        "aux voice B must remain Playing after removing unrelated patch A"
    );
    assert_eq!(
        engine.aux_stream_retired(&aux_b.id),
        Some(false),
        "aux B stream must not be retired when unrelated patch A is removed"
    );
    let pos2 = engine.voice_position_ms(vid_b).expect("aux voice B preserved");
    let _ = engine.panic_stop_all();
    assert!(pos2 > pos1, "aux voice B must keep advancing ({pos1}ms -> {pos2}ms)");

    // Offline verification: removing patch A retires aux-a while aux-b keeps rendering PCM
    let (off_eng, _main_sink) = AudioEngine::new_offline(48_000, 2, Some("main"));
    let mut ws_off = Workspace::new("OfflineRemove");
    let off_pa = apply_set_output_patch(&mut ws_off, &off_eng, None, "A".into(), "aux-a".into(), vec![0, 1]);
    let _off_pb = apply_set_output_patch(&mut ws_off, &off_eng, None, "B".into(), "aux-b".into(), vec![0, 1]);
    let mut sink_a = off_eng.attach_offline_aux("aux-a", 48_000, 2);
    let mut sink_b = off_eng.attach_offline_aux("aux-b", 48_000, 2);
    let _vid_off_a = off_eng
        .play_voice_routed(Voice::new(samples.clone(), 2, 48_000, 1.0, 0.0), Some("aux-a"))
        .unwrap();
    let vid_off_b = off_eng
        .play_voice_routed(Voice::new(samples, 2, 48_000, 1.0, 0.0), Some("aux-b"))
        .unwrap();
    let _ = sink_a.render_frames(480);
    let _ = sink_b.render_frames(480);
    apply_remove_output_patch(&mut ws_off, &off_eng, off_pa).unwrap();
    let pcm_after = sink_b.render_frames(480);
    assert_eq!(off_eng.voice_state(vid_off_b), Some(VoiceState::Playing));
    assert_eq!(off_eng.aux_stream_retired("aux-a"), Some(true));
    assert_eq!(off_eng.aux_stream_retired("aux-b"), Some(false));
    assert!(common::peak_abs(&pcm_after) > 0.1, "offline aux B must keep rendering PCM after unrelated patch removal");
}

#[test]
fn t2_f4_same_device_patch_routes_to_main_no_dup_aux() {
    let _guard = common::lock_health();
    common::clear_health_prefix("output-patch-device");

    let (default_id, devices) = common::discover_devices();
    let main_id = default_id.unwrap_or_else(|| devices[0].id.clone());
    let patch = OutputPatch::new("Explicit Main", main_id.clone(), vec![0, 1]);
    let pid = patch.id;

    let engine = common::open_real_engine();
    let (ctx, _rx) = common::real_audio_context(engine.clone(), vec![patch], None);
    let path = common::sfx_dir().join("Boots Randolph - Yakety Sax (Benny Hill Theme).mp3");
    let mut cue = common::loaded_audio_cue("SameAsMain", &path, Some(pid), &ctx);
    cue.go(&ctx).expect("go");
    let vid = cue.voice_id().unwrap();

    // Verify main stream routing works and pause_voice stops it cleanly
    let pos1 = common::wait_voice_advances(&engine, vid, 30, Duration::from_secs(2));
    assert!(pos1 >= 30);
    assert!(
        !engine.active_aux_devices().contains(&main_id),
        "explicit main-device patch must NOT open duplicate AuxStream for {main_id}"
    );
    engine.pause_voice(vid).expect("pause_voice");
    std::thread::sleep(Duration::from_millis(60));
    let p_a = engine.voice_position_ms(vid).unwrap();
    std::thread::sleep(Duration::from_millis(120));
    let p_b = engine.voice_position_ms(vid).unwrap();
    let _ = engine.panic_stop_all();

    assert_eq!(p_a, p_b, "explicit main-device patch must route to main stream");
    assert!(
        !health::snapshot()
            .iter()
            .any(|a| a.key.starts_with("output-patch-device"))
    );
}

// ===========================================================================
// F5 — Level Matrix & Channel Bounds Boundaries (Tier 2)
// ===========================================================================

#[test]
fn t2_f5_out_of_range_patch_channels_no_oob_panic_raises_alert() {
    let _guard = common::lock_health();
    common::clear_health_prefix("output-patch-channels");

    let (_default_id, devices) = common::discover_devices();
    let dev_2ch = common::find_2ch_device(&devices).expect("need 2ch device");
    let patch = OutputPatch::new("OOB Patch", dev_2ch.id, vec![10, 11]);
    let pid = patch.id;

    let engine = common::open_real_engine();
    let (ctx, _rx) = common::real_audio_context(engine.clone(), vec![patch], None);
    let path = common::sfx_dir().join("Boots Randolph - Yakety Sax (Benny Hill Theme).mp3");
    let mut cue = common::loaded_audio_cue("OOB", &path, Some(pid), &ctx);
    cue.go(&ctx).expect("OOB channel patch must not panic");
    std::thread::sleep(Duration::from_millis(80));
    let _ = engine.panic_stop_all();

    let expected_key = format!("output-patch-channels:patch:{pid}");
    let alerts = health::snapshot();
    assert!(
        alerts.iter().any(|a| a.key == expected_key),
        "expected exact scoped channel-bounds alert '{expected_key}', got: {alerts:?}"
    );
}

#[test]
fn t2_f5_out_of_range_level_matrix_column_raises_alert() {
    let _guard = common::lock_health();
    common::clear_health_prefix("output-patch-channels");

    let (_default_id, devices) = common::discover_devices();
    let dev_2ch = common::find_2ch_device(&devices).expect("need 2ch device");
    let patch = OutputPatch::new("Matrix OOB", dev_2ch.id, vec![0, 1, 6, 7]);
    let pid = patch.id;

    let engine = common::open_real_engine();
    let (ctx, _rx) = common::real_audio_context(engine.clone(), vec![patch], None);
    let path = common::sfx_dir().join("Boots Randolph - Yakety Sax (Benny Hill Theme).mp3");
    let mut cue = common::loaded_audio_cue("MatrixOOB", &path, Some(pid), &ctx);
    // Route audio ONLY to column 2 (device channel 6, out of bounds on 2ch device)
    cue.level_matrix = Some(vec![
        vec![-60.0, -60.0, 0.0, -60.0],
        vec![-60.0, -60.0, -60.0, 0.0],
    ]);
    cue.go(&ctx).expect("go with OOB matrix column must not panic");
    std::thread::sleep(Duration::from_millis(80));
    let _ = engine.panic_stop_all();

    let expected_key = format!("output-patch-channels:matrix:{pid}");
    let alerts = health::snapshot();
    assert!(
        alerts.iter().any(|a| a.key == expected_key),
        "expected exact scoped matrix-bounds alert '{expected_key}', got: {alerts:?}"
    );
}

#[test]
fn t2_f5_scoped_patch_alerts_not_cleared_by_healthy_cue() {
    let _guard = common::lock_health();
    common::clear_health_prefix("output-patch-channels");

    let (_default_id, devices) = common::discover_devices();
    let dev_2ch = common::find_2ch_device(&devices).expect("need 2ch device");
    let bad_patch = OutputPatch::new("Bad", dev_2ch.id.clone(), vec![8, 9]);
    let good_patch = OutputPatch::new("Good", dev_2ch.id, vec![0, 1]);
    let (bad_id, good_id) = (bad_patch.id, good_patch.id);
    let expected_bad_key = format!("output-patch-channels:patch:{bad_id}");

    let engine = common::open_real_engine();
    let (ctx, _rx) =
        common::real_audio_context(engine.clone(), vec![bad_patch, good_patch], None);
    let path = common::sfx_dir().join("Boots Randolph - Yakety Sax (Benny Hill Theme).mp3");

    let mut bad_cue = common::loaded_audio_cue("BadCue", &path, Some(bad_id), &ctx);
    let mut good_cue = common::loaded_audio_cue("GoodCue", &path, Some(good_id), &ctx);

    bad_cue.go(&ctx).expect("go bad");
    assert!(
        health::snapshot().iter().any(|a| a.key == expected_bad_key),
        "bad cue must raise scoped alert '{expected_bad_key}'"
    );

    // Firing a separate healthy cue while bad_cue is STILL playing must NOT wipe out bad_cue's alert!
    good_cue.go(&ctx).expect("go good");
    let alerts_after = health::snapshot();
    let _ = engine.panic_stop_all();

    assert!(
        alerts_after.iter().any(|a| a.key == expected_bad_key),
        "healthy cue GO must not clear '{expected_bad_key}' while bad cue is playing (alerts={alerts_after:?})"
    );
}

#[test]
fn t2_f5_all_minus_60db_matrix_mutes_voice() {
    let mut gains = vec![vec![0.0_f32; 4]; 2];
    for row in &mut gains {
        for g in row.iter_mut() {
            *g = inkue_lib::cue::types::db_to_linear(-60.0) as f32;
        }
    }
    let matrix = LevelMatrix::new(&gains).expect("all-silent matrix must be Some (not None/pan)");
    assert_eq!(matrix.width, 0, "all -60dB matrix must have width=0 (muted)");

    let engine = common::open_real_engine();
    let (ctx, _rx) = common::real_audio_context(engine.clone(), Vec::new(), None);
    let path = common::sfx_dir().join("Boots Randolph - Yakety Sax (Benny Hill Theme).mp3");
    let mut cue = common::loaded_audio_cue("MutedMatrix", &path, None, &ctx);
    cue.level_matrix = Some(vec![vec![-60.0, -60.0], vec![-60.0, -60.0]]);
    cue.go(&ctx).expect("go with muted matrix");
    let vid = cue.voice_id().unwrap();
    assert!(common::wait_voice_advances(&engine, vid, 20, Duration::from_secs(2)) >= 20);
    let _ = engine.panic_stop_all();

    // Offline 8ch PCM check: all -60 dB matrix produces exact 0.0 across all channels
    let tmp = common::TempDir::new("t2_f5_muted_offline");
    let wav = tmp.path().join("loud.wav");
    common::write_wav_pcm16(&wav, &common::sine(440.0, 0.5, 48_000, 2), 2, 48_000);
    let (off_eng, mut sink) = AudioEngine::new_offline(48_000, 8, None);
    let (off_ctx, _rx2) = common::real_audio_context(off_eng, Vec::new(), None);
    let mut off_cue = common::loaded_audio_cue("OffMuted", &wav, None, &off_ctx);
    off_cue.volume_db = 0.0;
    off_cue.level_matrix = Some(vec![vec![-60.0; 8]; 2]);
    off_cue.go(&off_ctx).expect("offline go muted matrix");
    let pcm = sink.render_frames(480);
    assert_eq!(
        common::peak_abs(&pcm),
        0.0,
        "all -60 dB matrix must produce exact 0.0 PCM on all channels"
    );
}

#[test]
fn t2_f5_8ch_matrix_isolated_channels_0_through_7_zero_crosstalk() {
    let _guard = common::lock_health();
    common::clear_health_prefix("output-patch-channels");

    let (_default_id, devices) = common::discover_devices();
    let dev_8ch = common::find_8ch_device(&devices).expect("need 8ch device");
    let patch = OutputPatch::new("8ch Full", dev_8ch.id.clone(), (0..8).collect());
    let pid = patch.id;

    let engine = common::open_real_engine();
    let (ctx, _rx) = common::real_audio_context(engine.clone(), vec![patch.clone()], None);
    let path = common::sfx_dir().join("Turbo Street Funk - The Price Is Right Losing Horn.mp3");

    let tmp = common::TempDir::new("t2_f5_8ch_offline");
    let wav = tmp.path().join("tone.wav");
    common::write_wav_pcm16(&wav, &common::sine(440.0, 0.5, 48_000, 2), 2, 48_000);
    let (off_eng, mut sink) = AudioEngine::new_offline(48_000, 8, Some(&dev_8ch.id));
    let (off_ctx, _rx2) = common::real_audio_context(off_eng.clone(), vec![patch], None);

    for target_ch in 0..8usize {
        let mut l_row = vec![-60.0; 8];
        let r_row = vec![-60.0; 8];
        l_row[target_ch] = 0.0;

        let mut gains = vec![vec![0.0_f32; 8]; 2];
        gains[0][target_ch] = 1.0;
        let lm = LevelMatrix::new(&gains).unwrap();
        assert_eq!(lm.width, target_ch + 1);
        for c in 0..8 {
            if c == target_ch {
                assert_eq!(lm.gains[0][c], 1.0);
            } else {
                assert_eq!(lm.gains[0][c], 0.0);
            }
            assert_eq!(lm.gains[1][c], 0.0);
        }

        let mut cue = common::loaded_audio_cue(&format!("Ch{target_ch}"), &path, Some(pid), &ctx);
        cue.level_matrix = Some(vec![l_row.clone(), r_row.clone()]);
        cue.go(&ctx).expect("go isolated 8ch matrix");
        let vid = cue.voice_id().unwrap();
        assert!(common::wait_voice_advances(&engine, vid, 15, Duration::from_secs(2)) >= 15);
        let _ = cue.hard_stop(&ctx);

        // Offline strict zero-crosstalk verification across all 8 channels
        let mut off_cue = common::loaded_audio_cue(&format!("OffCh{target_ch}"), &wav, Some(pid), &off_ctx);
        off_cue.volume_db = 0.0;
        off_cue.level_matrix = Some(vec![l_row, r_row]);
        off_cue.go(&off_ctx).expect("offline isolated 8ch go");
        let pcm = sink.render_frames(480);
        assert!(
            common::channel_peak_abs(&pcm, 8, target_ch) > 0.1,
            "expected signal on target channel {target_ch}"
        );
        for ch in 0..8usize {
            if ch != target_ch {
                assert_eq!(
                    common::channel_peak_abs(&pcm, 8, ch),
                    0.0,
                    "unexpected crosstalk on ch {ch} when only ch {target_ch} is routed"
                );
            }
        }
        let _ = off_eng.panic_stop_all();
        let _ = sink.render_frames(64);
    }
    let _ = engine.panic_stop_all();
    assert!(
        !health::snapshot()
            .iter()
            .any(|a| a.key.starts_with("output-patch-channels")),
        "8ch matrix routing channels 0..7 must not raise bounds alert"
    );
}

// ===========================================================================
// F6 — Concurrent Playback & Aux Pause Boundaries (Tier 2)
// ===========================================================================

#[test]
fn t2_f6_pause_voice_broadcasts_to_aux_streams() {
    let (default_id, devices) = common::discover_devices();
    let aux = common::find_aux_device(default_id.as_deref(), &devices)
        .expect("need secondary WASAPI output device for AuxStream test");

    let engine = common::open_real_engine();
    let samples = Arc::new(common::sine(440.0, 10.0, 48_000, 2));
    let voice = Voice::new(samples, 2, 48_000, 0.0, 0.0);
    let vid = engine
        .play_voice_routed(voice, Some(&aux.id))
        .expect("play voice on aux stream");

    assert!(
        engine.active_aux_devices().contains(&aux.id),
        "aux stream {} must be open (not silently fallen back to main)",
        aux.id
    );

    let pos_running = common::wait_voice_advances(&engine, vid, 40, Duration::from_secs(2));
    assert!(pos_running >= 40, "aux voice must advance before pause");

    engine.pause_voice(vid).expect("pause_voice on aux");
    std::thread::sleep(Duration::from_millis(80));
    let pos_at_pause = engine.voice_position_ms(vid).unwrap();
    std::thread::sleep(Duration::from_millis(200));
    let pos_after_pause = engine.voice_position_ms(vid).unwrap();

    if pos_after_pause > pos_at_pause + 20 {
        let _ = engine.panic_stop_all();
        panic!(
            "AuxStream voice did NOT pause after pause_voice(): pos_at_pause={pos_at_pause}ms -> pos_after_pause={pos_after_pause}ms (pause_voice must broadcast to AuxStreams)"
        );
    }

    engine.resume_voice(vid).expect("resume_voice on aux");
    std::thread::sleep(Duration::from_millis(160));
    let pos_resumed = engine.voice_position_ms(vid).unwrap();
    let _ = engine.panic_stop_all();

    assert!(
        pos_resumed > pos_after_pause + 40,
        "AuxStream voice must resume advancing after resume_voice(): paused={pos_after_pause}ms -> resumed={pos_resumed}ms"
    );
}

#[test]
fn t2_f6_16_concurrent_voices_exceeding_2_cues_mix_cleanly() {
    let (default_id, devices) = common::discover_devices();
    let aux = common::find_aux_device(default_id.as_deref(), &devices);

    let engine = common::open_real_engine();
    let samples = Arc::new(common::sine(440.0, 5.0, 48_000, 2));
    let mut vids = Vec::new();
    for i in 0..16 {
        let mut v = Voice::new(samples.clone(), 2, 48_000, 0.005, 0.0);
        v.out_l = i % 2;
        v.out_r = (i + 1) % 2;
        let target = if i % 2 == 1 {
            aux.as_ref().map(|d| d.id.as_str())
        } else {
            None
        };
        let vid = engine.play_voice_routed(v, target).expect("play 16 voices");
        vids.push(vid);
    }

    std::thread::sleep(Duration::from_millis(150));
    for (i, vid) in vids.iter().enumerate() {
        let pos = engine.voice_position_ms(*vid).unwrap_or(0);
        assert!(pos >= 40, "concurrent voice {i}/16 stalled at {pos}ms");
    }
    engine.panic_stop_all().expect("panic_stop_all");
}

#[test]
fn t2_f6_voice_pool_capacity_and_gc_after_stop() {
    let engine = common::open_real_engine();
    let samples = Arc::new(common::sine(440.0, 0.08, 48_000, 2));
    let mut vids = Vec::new();
    for _ in 0..8 {
        let v = Voice::new(samples.clone(), 2, 48_000, 0.0, 0.0);
        vids.push(engine.play_voice(v).unwrap());
    }
    std::thread::sleep(Duration::from_millis(180));
    engine.gc_voices();
    for vid in vids {
        assert!(
            engine.voice_position_ms(vid).is_none(),
            "completed voice {vid} should be garbage collected"
        );
    }
}

#[test]
fn t2_f6_concurrent_44100_48000_96000_sources_no_glitch() {
    let engine = common::open_real_engine();
    let (ctx, _rx) = common::real_audio_context(engine.clone(), Vec::new(), None);
    let f44 = common::sfx_dir().join("Boots Randolph - Yakety Sax (Benny Hill Theme).mp3");
    let f48 = common::audio_dir().join("AC-DC - Thunderstruck [Start 00-25].mp3");
    let f96 = common::sfx_dir().join("Orchestral Phrase - 02.wav");

    let mut c1 = common::loaded_audio_cue("44k", &f44, None, &ctx);
    let mut c2 = common::loaded_audio_cue("48k", &f48, None, &ctx);
    let mut c3 = common::loaded_audio_cue("96k", &f96, None, &ctx);
    c3.loop_count = u32::MAX;

    c1.go(&ctx).unwrap();
    c2.go(&ctx).unwrap();
    c3.go(&ctx).unwrap();
    let (v1, v2, v3) = (c1.voice_id().unwrap(), c2.voice_id().unwrap(), c3.voice_id().unwrap());

    std::thread::sleep(Duration::from_millis(250));
    let p1 = engine.voice_position_ms(v1).unwrap_or(0);
    let p2 = engine.voice_position_ms(v2).unwrap_or(0);
    let p3 = engine.voice_position_ms(v3).unwrap_or(0);
    let _ = engine.panic_stop_all();
    assert!(p1 >= 150 && p2 >= 150 && p3 >= 100);
}

// ===========================================================================
// F7 — Workspace Persistence & Recovery Boundaries (Tier 2)
// ===========================================================================

#[test]
fn t2_f7_corrupt_or_future_schema_workspace_rejected_cleanly() {
    let reg = common::full_registry();
    assert!(Workspace::from_json_str("{not valid json", None, &reg).is_err());
    assert!(Workspace::from_json_str(r#"{"schema_version": 1}"#, None, &reg).is_err());

    let future = serde_json::json!({
        "schema_version": 99,
        "workspace": { "name": "Future", "created_at": "2026-01-01T00:00:00Z", "modified_at": "2026-01-01T00:00:00Z" },
        "cue_lists": []
    })
    .to_string();
    let err = Workspace::from_json_str(&future, None, &reg)
        .err()
        .expect("future schema_version=99 must be rejected");
    assert!(err.to_string().contains("schema"));
}

#[test]
fn t2_f7_duplicate_cue_ids_deduped_on_load() {
    let dup_id = Uuid::new_v4();
    let doc = serde_json::json!({
        "schema_version": 1,
        "workspace": {
            "name": "DupTest",
            "created_at": "2026-01-01T00:00:00Z",
            "modified_at": "2026-01-01T00:00:00Z"
        },
        "cue_lists": [{
            "id": Uuid::new_v4(),
            "name": "List 1",
            "mode": "sequential",
            "playhead_cue_id": null,
            "cues": [
                { "type": "audio", "cue_type": "audio", "id": dup_id, "name": "A" },
                { "type": "audio", "cue_type": "audio", "id": dup_id, "name": "B" }
            ]
        }]
    })
    .to_string();

    let ws = Workspace::from_json_str(&doc, None, &common::full_registry()).expect("load dup");
    let cues = &ws.active_cue_list().unwrap().cues;
    assert_eq!(cues.len(), 2);
    assert_ne!(
        cues[0].id(),
        cues[1].id(),
        "duplicate cue IDs must be repaired on load"
    );
}

#[test]
fn t2_f7_20_cues_distinct_devices_channels_persist_reload() {
    let tmp = common::TempDir::new("t2_f7_20cues");
    let show_path = tmp.path().join("twenty.inkue");
    let (_default_id, devices) = common::discover_devices();

    let mut ws = Workspace::new("Twenty");
    let mut expected = Vec::new();
    for i in 0..20 {
        let dev = &devices[i % devices.len()];
        let chs = if dev.channels >= 8 {
            vec![((i % 4) * 2) as u16, ((i % 4) * 2 + 1) as u16]
        } else {
            vec![0, 1]
        };
        let patch = OutputPatch::new(format!("P{i}"), dev.id.clone(), chs.clone());
        let pid = patch.id;
        ws.output_patches.push(patch);

        let mut cue = AudioCue::new();
        cue.set_name(format!("Cue {i}"));
        cue.output_patch_id = Some(pid);
        let matrix = vec![
            vec![-(i as f64), -60.0],
            vec![-60.0, -(i as f64) * 0.5],
        ];
        cue.level_matrix = Some(matrix.clone());
        ws.active_cue_list_mut().unwrap().push(Box::new(cue));
        expected.push((pid, chs, matrix));
    }

    ws.save(Some(show_path.clone())).expect("save 20");
    let loaded = Workspace::load(show_path, &common::full_registry()).expect("load 20");
    assert_eq!(loaded.output_patches.len(), 20);
    let cues = &loaded.active_cue_list().unwrap().cues;
    assert_eq!(cues.len(), 20);
    for (i, cue) in cues.iter().enumerate() {
        assert_eq!(cue.output_patch_id(), Some(expected[i].0));
        assert_eq!(
            cue.serialize()["level_matrix"],
            serde_json::json!(expected[i].2)
        );
    }
}

#[test]
fn t2_f7_missing_media_path_on_load_flags_broken_no_crash() {
    let tmp = common::TempDir::new("t2_f7_missing_media");
    let temp_mp3 = tmp.path().join("ephemeral.mp3");
    let show_path = tmp.path().join("missing_media.inkue");
    fs::copy(
        common::sfx_dir().join("Turbo Street Funk - The Price Is Right Losing Horn.mp3"),
        &temp_mp3,
    )
    .unwrap();

    let mut ws = Workspace::new("MissingMedia");
    let mut cue = AudioCue::new();
    cue.file_path = Some(temp_mp3.clone());
    ws.active_cue_list_mut().unwrap().push(Box::new(cue));
    ws.save(Some(show_path.clone())).unwrap();

    fs::remove_file(&temp_mp3).unwrap();
    let mut loaded = Workspace::load(show_path, &common::full_registry()).expect("load");
    let engine = common::open_real_engine();
    let (ctx, _rx) = common::real_audio_context(engine, Vec::new(), None);
    let load_res = loaded.active_cue_list_mut().unwrap().cues[0].load(&ctx);
    assert!(load_res.is_err(), "deleted media file must fail cue.load cleanly");
}

#[test]
fn t2_f7_collect_and_save_workspace_copies_real_mp3s() {
    let tmp = common::TempDir::new("t2_f7_collect");
    let f1 = common::audio_dir().join("Mötley Crüe - Kickstart My Heart [Start 00-15].mp3");
    let f2 = common::sfx_dir().join("Turbo Street Funk - The Price Is Right Losing Horn.mp3");

    let mut ws = Workspace::new("Collect Show");
    for p in [&f1, &f2] {
        let mut c = AudioCue::new();
        c.file_path = Some(p.clone());
        ws.active_cue_list_mut().unwrap().push(Box::new(c));
    }

    let report = ws.collect_and_save(tmp.path()).expect("collect_and_save");
    assert_eq!(report.files_copied, 2);
    assert!(report.files_missing.is_empty());

    let collected_path = std::path::PathBuf::from(&report.workspace_path);
    assert!(collected_path.exists());
    let mut reloaded =
        Workspace::load(collected_path, &common::full_registry()).expect("load collected");
    let cues = &mut reloaded.active_cue_list_mut().unwrap().cues;
    assert_eq!(cues.len(), 2);
    for c in cues.iter() {
        let mp = c.media_file_path().unwrap();
        assert!(mp.starts_with(tmp.path()), "collected media must live inside export dir");
        assert!(mp.exists(), "collected media missing: {}", mp.display());
    }
}

// ===========================================================================
// F8 — Windows Device Resilience Boundaries (Tier 2)
// ===========================================================================

#[test]
fn t2_f8_unplugged_notpresent_disabled_guids_no_crash() {
    let _guard = common::lock_health();
    let bad_ids = [
        common::ABSENT_NOTPRESENT_DANTE,
        common::ABSENT_UNPLUGGED_REALTEK,
        common::ABSENT_DISABLED_ASUS,
        "{0.0.0.00000000}.{11111111-2222-3333-4444-555555555555}",
    ];

    for bad_id in bad_ids {
        let cfg = MachineAudioConfig {
            device_id: Some(bad_id.to_string()),
            device_name: Some("Absent Test Device".into()),
            ..MachineAudioConfig::default()
        };
        let eng = AudioEngine::new(&cfg)
            .unwrap_or_else(|e| panic!("AudioEngine::new({bad_id}) should fall back, got {e}"));
        assert!(eng.audio_health().in_fallback);

        let samples = Arc::new(common::sine(440.0, 0.2, 48_000, 2));
        let v = Voice::new(samples, 2, 48_000, 0.0, 0.0);
        let vid = eng
            .play_voice_routed(v, Some(bad_id))
            .expect("play_voice_routed must fall back cleanly");
        assert!(common::wait_voice_advances(&eng, vid, 15, Duration::from_secs(2)) >= 15);
        let _ = eng.panic_stop_all();
    }
}

#[test]
fn t2_f8_mid_playback_aux_disconnect_alert_and_recovery() {
    let _guard = common::lock_health();
    common::clear_health_prefix("output-patch-device");

    // Simulate desired device missing -> fallback -> restore attempt
    let cfg = MachineAudioConfig {
        device_id: Some(common::ABSENT_UNPLUGGED_REALTEK.to_string()),
        device_name: Some("Unplugged USB".into()),
        ..MachineAudioConfig::default()
    };
    let engine = AudioEngine::new(&cfg).expect("fallback engine");
    let h = engine.audio_health();
    assert!(h.in_fallback);
    assert_eq!(h.desired_device.as_deref(), Some("Unplugged USB"));
    assert!(!h.desired_present);

    // Also route a voice to an absent aux device mid-playback alongside a healthy main voice
    let samples = Arc::new(common::sine(440.0, 1.0, 48_000, 2));
    let v_main = Voice::new(samples.clone(), 2, 48_000, 0.0, 0.0);
    let v_aux = Voice::new(samples.clone(), 2, 48_000, 0.0, 0.0);
    let vid_main = engine.play_voice_routed(v_main, None).unwrap();
    let vid_aux = engine
        .play_voice_routed(v_aux, Some(common::ABSENT_NOTPRESENT_DANTE))
        .unwrap();

    assert!(common::wait_voice_advances(&engine, vid_main, 20, Duration::from_secs(2)) >= 20);
    assert!(common::wait_voice_advances(&engine, vid_aux, 20, Duration::from_secs(2)) >= 20);
    let _ = engine.panic_stop_all();

    assert!(
        health::snapshot()
            .iter()
            .any(|a| a.key.starts_with("output-patch-device")),
        "expected output-patch-device health alert on absent aux device"
    );

    // Deterministic mid-playback AuxStream disconnect, rescue to main, and recovery
    let (off_eng, mut main_sink) = AudioEngine::new_offline(48_000, 2, Some("main"));
    let mut aux_sink = off_eng.attach_offline_aux("usb-aux-1", 48_000, 2);

    let off_vid_aux = off_eng
        .play_voice_routed(Voice::new(samples.clone(), 2, 48_000, 1.0, 0.0), Some("usb-aux-1"))
        .expect("play on offline aux");
    let _ = aux_sink.render_frames(480);
    let _ = aux_sink.render_frames(480);
    let pos_before = off_eng.voice_position_ms(off_vid_aux).unwrap_or(0);
    assert!(pos_before >= 15, "aux voice must advance before disconnect");

    // Simulate mid-playback USB disconnect
    aux_sink.mark_failed();
    let updates = off_eng.check_aux_streams();
    assert!(
        updates.iter().any(|u| matches!(
            u,
            AuxHealthUpdate::Lost { device_id, voices_fell_back: 1, .. } if device_id == "usb-aux-1"
        )),
        "expected AuxHealthUpdate::Lost with voices_fell_back=1, got: {updates:?}"
    );
    assert!(
        !off_eng.active_aux_devices().contains(&"usb-aux-1".to_string()),
        "dead aux stream must be removed from active_aux_devices"
    );

    // Rescued voice must continue playing & rendering non-zero PCM on main_sink
    let rescued_pcm = main_sink.render_frames(480);
    assert_eq!(off_eng.voice_state(off_vid_aux), Some(VoiceState::Playing));
    let pos_after = off_eng.voice_position_ms(off_vid_aux).unwrap_or(0);
    assert!(pos_after > pos_before, "rescued voice must keep advancing on main ({pos_before}ms -> {pos_after}ms)");
    assert!(common::peak_abs(&rescued_pcm) > 0.1, "main_sink must render rescued aux voice audio");

    // Simulate device reconnection / recovery clearing alerts and resuming aux playback
    let mut recovered_sink = off_eng.attach_offline_aux("usb-aux-1", 48_000, 2);
    assert!(
        !health::snapshot()
            .iter()
            .any(|a| a.key == "aux-device:usb-aux-1" || a.key == "output-patch-device:usb-aux-1"),
        "recovered aux device must clear scoped disconnect alerts"
    );
    let rec_vid = off_eng
        .play_voice_routed(Voice::new(samples, 2, 48_000, 1.0, 0.0), Some("usb-aux-1"))
        .expect("play on recovered aux");
    let rec_pcm = recovered_sink.render_frames(480);
    assert_eq!(off_eng.voice_state(rec_vid), Some(VoiceState::Playing));
    assert!(common::peak_abs(&rec_pcm) > 0.1, "recovered aux sink must render audio");
}

#[test]
fn t2_f8_malformed_empty_device_id_fallback() {
    let cfg = MachineAudioConfig {
        device_id: Some(String::new()),
        ..MachineAudioConfig::default()
    };
    let engine = AudioEngine::new(&cfg).expect("empty device_id opens default");
    let samples = Arc::new(common::sine(440.0, 0.5, 48_000, 2));
    let v = Voice::new(samples, 2, 48_000, 0.0, 0.0);
    let vid = engine
        .play_voice_routed(v, Some(""))
        .expect("empty patch device_id routes to main");
    assert!(common::wait_voice_advances(&engine, vid, 20, Duration::from_secs(2)) >= 20);
    let _ = engine.panic_stop_all();
}

#[test]
fn t2_f8_device_enum_bounded_latency() {
    let start = Instant::now();
    let devs = run_bounded(ENUM_TIMEOUT, enumerate_output_devices);
    assert!(devs.is_some());
    assert!(start.elapsed() < ENUM_TIMEOUT);

    let t0 = Instant::now();
    let hung: Option<u32> = run_bounded(Duration::from_millis(60), || {
        std::thread::sleep(Duration::from_millis(350));
        42
    });
    assert!(hung.is_none(), "run_bounded must return None when job exceeds timeout");
    assert!(
        t0.elapsed() < Duration::from_millis(250),
        "run_bounded must return promptly on timeout"
    );
}

#[test]
fn t2_f8_all_active_wasapi_devices_open_or_graceful_error() {
    let _guard = common::lock_health();
    let (default_id, devices) = common::discover_devices();
    assert!(!devices.is_empty());

    let engine = common::open_real_engine();
    let samples = Arc::new(common::sine(440.0, 0.4, 48_000, 2));
    for dev in &devices {
        let v = Voice::new(samples.clone(), 2, 48_000, 0.0, 0.0);
        let res = engine.play_voice_routed(v, Some(&dev.id));
        assert!(
            res.is_ok(),
            "routing to enumerated device '{}' ({}) should succeed or fall back cleanly, got {:?}",
            dev.name,
            dev.id,
            res
        );
    }
    let expected_aux_count = devices
        .iter()
        .filter(|d| Some(d.id.as_str()) != default_id.as_deref() && !d.id.is_empty())
        .count();
    let opened = engine.active_aux_devices().len();
    let fallback_alerts = health::snapshot()
        .iter()
        .filter(|a| a.key.starts_with("output-patch-device:"))
        .count();
    let _ = engine.panic_stop_all();
    assert_eq!(
        opened + fallback_alerts,
        expected_aux_count,
        "every non-default WASAPI device must either open an AuxStream ({opened}) or raise a fallback alert ({fallback_alerts})"
    );
}
