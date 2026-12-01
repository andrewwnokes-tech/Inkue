mod common;

use std::fs;
use std::time::Duration;

use inkue_lib::cue::audio_cue::AudioCue;
use inkue_lib::cue::traits::Cue;
use inkue_lib::cue::types::{CueState, FadeCurve, FadeSpec};
use inkue_lib::engine::device_manager::OutputPatch;
use inkue_lib::health;
use inkue_lib::show::cue_list::CueList;
use inkue_lib::show::transport::Transport;
use inkue_lib::show::Workspace;

// ===========================================================================
// Tier 4 — Real-World Production Show Workloads (S1 - S4)
// ===========================================================================

#[test]
fn t4_s1_live_event_walk_in_and_buzzer_show() {
    let sfx_files = [
        "Vinyl Stop - 01.wav",
        "Wrong Answer Buzzer - 01.wav",
        "Orchestral Phrase - 02.wav",
        "Turbo Street Funk - The Price Is Right Losing Horn.mp3",
        "Boots Randolph - Yakety Sax (Benny Hill Theme).mp3",
        "Merv Griffin - Jeopardy! Main Theme (Think!).mp3",
        "Merv Griffin - Wheel of Fortune Theme (Changing Keys).mp3",
        "Scott Schreer - NFL on FOX Theme.mp3",
    ];
    let walkin_files = [
        "Macklemore & Ryan Lewis feat. Ray Dalton - Can't Hold Us [Start 01-25].mp3",
        "AC-DC - Thunderstruck [Start 00-25].mp3",
        "Mötley Crüe - Kickstart My Heart [Start 00-15].mp3",
        "The White Stripes - Seven Nation Army [Start 00-00].mp3",
    ];

    let engine = common::open_real_engine();
    let (ctx, _rx) = common::real_audio_context(engine.clone(), Vec::new(), None);
    let mut list = CueList::new("Live Event Walk-In");

    let mut ids = Vec::new();
    for f in sfx_files {
        let path = common::sfx_dir().join(f);
        let cue = common::loaded_audio_cue(f, &path, None, &ctx);
        assert!(cue.file_duration().is_some(), "missing duration for {f}");
        ids.push(cue.id());
        list.push(Box::new(cue));
    }
    for f in walkin_files {
        let path = common::audio_dir().join(f);
        let mut cue = common::loaded_audio_cue(f, &path, None, &ctx);
        cue.fade_out = Some(FadeSpec {
            duration_ms: 150,
            curve: FadeCurve::SCurve,
        });
        assert!(cue.file_duration().unwrap().as_secs() > 200);
        ids.push(cue.id());
        list.push(Box::new(cue));
    }
    assert_eq!(list.cues.len(), 12);

    let mut transport = Transport::new(ctx);
    // Fire walk-in bed + 2 overlapping SFX stingers concurrently
    let bed_id = ids[8];
    let buzzer_id = ids[1];
    let horn_id = ids[3];

    transport.go_by_id(&mut list, &bed_id).expect("go walk-in bed");
    transport.go_by_id(&mut list, &buzzer_id).expect("go buzzer");
    transport.go_by_id(&mut list, &horn_id).expect("go horn");

    let v_bed = list.get(&bed_id).unwrap().playing_voice_id().unwrap();
    let v_buz = list.get(&buzzer_id).unwrap().playing_voice_id().unwrap();
    let v_hrn = list.get(&horn_id).unwrap().playing_voice_id().unwrap();
    assert!(common::wait_voice_advances(&engine, v_bed, 30, Duration::from_secs(2)) >= 30);
    assert!(common::wait_voice_advances(&engine, v_buz, 30, Duration::from_secs(2)) >= 30);
    assert!(common::wait_voice_advances(&engine, v_hrn, 30, Duration::from_secs(2)) >= 30);

    transport.stop_all(&mut list).expect("soft stop all");
    assert_eq!(list.get(&bed_id).unwrap().state(), CueState::Standby);
    assert_eq!(list.get(&buzzer_id).unwrap().state(), CueState::Standby);
    assert_eq!(list.get(&horn_id).unwrap().state(), CueState::Standby);
    let _ = engine.panic_stop_all();
}

#[test]
fn t4_s2_multi_output_theater_broadcast_routing_12_cues() {
    let (default_id, devices) = common::discover_devices();
    let dev_2ch = common::find_2ch_device(&devices).expect("need 2ch device");
    let dev_8ch = common::find_8ch_device(&devices).expect("need 8ch device");
    let aux_2ch = common::find_aux_device(default_id.as_deref(), &devices).expect("need aux");

    let p_a = OutputPatch::new("FOH 1-2", dev_2ch.id, vec![0, 1]);
    let p_b = OutputPatch::new("Stage 1-2", dev_8ch.id.clone(), vec![0, 1]);
    let p_c = OutputPatch::new("Stage 3-4", dev_8ch.id.clone(), vec![2, 3]);
    let p_d = OutputPatch::new("Stage 5-6", dev_8ch.id.clone(), vec![4, 5]);
    let p_e = OutputPatch::new("Stage 7-8", dev_8ch.id, vec![6, 7]);
    let p_f = OutputPatch::new("Broadcast Aux", aux_2ch.id, vec![0, 1]);
    let patch_ids = [p_a.id, p_b.id, p_c.id, p_d.id, p_e.id, p_f.id];

    let engine = common::open_real_engine();
    let (ctx, _rx) = common::real_audio_context(
        engine.clone(),
        vec![p_a, p_b, p_c, p_d, p_e, p_f],
        Some(patch_ids[0]),
    );

    let mp3s = [
        common::sfx_dir().join("Boots Randolph - Yakety Sax (Benny Hill Theme).mp3"),
        common::sfx_dir().join("Scott Schreer - NFL on FOX Theme.mp3"),
        common::sfx_dir().join("Merv Griffin - Jeopardy! Main Theme (Think!).mp3"),
        common::sfx_dir().join("Merv Griffin - Wheel of Fortune Theme (Changing Keys).mp3"),
        common::audio_dir().join("AC-DC - Thunderstruck [Start 00-25].mp3"),
        common::audio_dir().join("David Guetta feat. Sia - Titanium [Start 00-58].mp3"),
    ];

    let mut list = CueList::new("Broadcast 12-Cue");
    let mut cue_ids = Vec::new();
    for i in 0..12 {
        let f = &mp3s[i % mp3s.len()];
        let pid = patch_ids[i % patch_ids.len()];
        let mut cue = common::loaded_audio_cue(&format!("BC-{i:02}"), f, Some(pid), &ctx);
        if i % 3 == 0 {
            cue.level_matrix = Some(vec![vec![0.0, -60.0], vec![-60.0, -3.0]]);
        }
        cue_ids.push(cue.id());
        list.push(Box::new(cue));
    }

    let mut transport = Transport::new(ctx);
    // Fire 6 cues simultaneously across all 6 patches (2ch + 8ch pairs + aux)
    for &cid in &cue_ids[0..6] {
        transport.go_by_id(&mut list, &cid).expect("go broadcast cue");
    }

    for &cid in &cue_ids[0..6] {
        let vid = list.get(&cid).unwrap().playing_voice_id().unwrap();
        assert!(
            common::wait_voice_advances(&engine, vid, 25, Duration::from_secs(2)) >= 25,
            "broadcast cue {cid} did not advance"
        );
    }

    // Pause an aux-routed cue individually (cue_ids[5] -> patch_ids[5] = Broadcast Aux)
    let aux_cid = cue_ids[5];
    let aux_vid = list.get(&aux_cid).unwrap().playing_voice_id().unwrap();
    transport.pause_cue(&mut list, &aux_cid).expect("pause aux cue");
    std::thread::sleep(Duration::from_millis(80));
    let p0 = engine.voice_position_ms(aux_vid).unwrap();
    std::thread::sleep(Duration::from_millis(160));
    let p1 = engine.voice_position_ms(aux_vid).unwrap();
    if p1 > p0 + 20 {
        let _ = transport.hard_stop_all(&mut list);
        panic!("aux broadcast cue failed to pause: {p0}ms -> {p1}ms");
    }

    transport.hard_stop_all(&mut list).expect("hard_stop_all");
}

#[test]
fn t4_s3_mid_show_usb_device_unplug_and_recovery() {
    let _guard = common::lock_health();
    common::clear_health_prefix("output-patch-device");

    let (default_id, devices) = common::discover_devices();
    let main_id = default_id.unwrap_or_else(|| devices[0].id.clone());

    let p_main = OutputPatch::new("Main", main_id, vec![0, 1]);
    let p_usb = OutputPatch::new("Unplugged USB", common::ABSENT_UNPLUGGED_REALTEK, vec![0, 1]);
    let p_dante = OutputPatch::new("Missing Dante", common::ABSENT_NOTPRESENT_DANTE, vec![0, 1]);
    let (id_m, id_u, id_d) = (p_main.id, p_usb.id, p_dante.id);

    let engine = common::open_real_engine();
    let (ctx, _rx) = common::real_audio_context(engine.clone(), vec![p_main, p_usb, p_dante], None);

    let f1 = common::sfx_dir().join("Boots Randolph - Yakety Sax (Benny Hill Theme).mp3");
    let f2 = common::sfx_dir().join("Scott Schreer - NFL on FOX Theme.mp3");
    let f3 = common::sfx_dir().join("Merv Griffin - Jeopardy! Main Theme (Think!).mp3");

    let c1 = common::loaded_audio_cue("MainBed", &f1, Some(id_m), &ctx);
    let c2 = common::loaded_audio_cue("UsbCue", &f2, Some(id_u), &ctx);
    let c3 = common::loaded_audio_cue("DanteCue", &f3, Some(id_d), &ctx);
    let (cid1, cid2, cid3) = (c1.id(), c2.id(), c3.id());

    let mut list = CueList::new("DisconnectShow");
    list.push(Box::new(c1));
    list.push(Box::new(c2));
    list.push(Box::new(c3));

    let mut transport = Transport::new(ctx);
    transport.go_by_id(&mut list, &cid1).unwrap();
    transport.go_by_id(&mut list, &cid2).unwrap();
    transport.go_by_id(&mut list, &cid3).unwrap();

    for cid in [cid1, cid2, cid3] {
        let vid = list.get(&cid).unwrap().playing_voice_id().unwrap();
        assert!(common::wait_voice_advances(&engine, vid, 20, Duration::from_secs(2)) >= 20);
    }
    let alerts = health::snapshot();
    let _ = transport.hard_stop_all(&mut list);

    assert!(
        alerts.iter().any(|a| a.key.starts_with("output-patch-device")),
        "absent USB/Dante devices must surface health alert while show stays alive"
    );
}

#[test]
fn t4_s4_full_show_build_save_reload_and_collect_and_save() {
    let tmp = common::TempDir::new("t4_s4_full_show");
    let show_file = tmp.path().join("master_show.inkue");
    let collect_dir = tmp.path().join("collected_bundle");
    fs::create_dir_all(&collect_dir).unwrap();

    let (_default_id, devices) = common::discover_devices();
    let dev_8ch = common::find_8ch_device(&devices).expect("need 8ch device");

    let mut ws = Workspace::new("FullShow");
    let mut patch_ids = Vec::new();
    for pair in 0..4u16 {
        let p = OutputPatch::new(
            format!("Pair {}-{}", pair * 2 + 1, pair * 2 + 2),
            dev_8ch.id.clone(),
            vec![pair * 2, pair * 2 + 1],
        );
        patch_ids.push(p.id);
        ws.output_patches.push(p);
    }
    ws.default_output_patch_id = Some(patch_ids[0]);

    let real_16 = [
        common::sfx_dir().join("Vinyl Stop - 01.wav"),
        common::sfx_dir().join("Wrong Answer Buzzer - 01.wav"),
        common::sfx_dir().join("Orchestral Phrase - 02.wav"),
        common::sfx_dir().join("Turbo Street Funk - The Price Is Right Losing Horn.mp3"),
        common::sfx_dir().join("Boots Randolph - Yakety Sax (Benny Hill Theme).mp3"),
        common::sfx_dir().join("Merv Griffin - Jeopardy! Main Theme (Think!).mp3"),
        common::sfx_dir().join("Merv Griffin - Wheel of Fortune Theme (Changing Keys).mp3"),
        common::sfx_dir().join("Scott Schreer - NFL on FOX Theme.mp3"),
        common::audio_dir().join("Mötley Crüe - Kickstart My Heart [Start 00-15].mp3"),
        common::audio_dir()
            .join("C+C Music Factory - Gonna Make You Sweat (Everybody Dance Now) [Start 00-10].mp3"),
        common::audio_dir().join("Guns N' Roses - Paradise City [Start 00-00].mp3"),
        common::audio_dir().join("AC-DC - Thunderstruck [Start 00-25].mp3"),
        common::audio_dir().join("The White Stripes - Seven Nation Army [Start 00-00].mp3"),
        common::audio_dir()
            .join("Macklemore & Ryan Lewis feat. Ray Dalton - Can't Hold Us [Start 01-25].mp3"),
        common::audio_dir().join("David Guetta feat. Sia - Titanium [Start 00-58].mp3"),
        common::audio_dir()
            .join("Randall cloud - - Oreo Wonderfilled Grammy Commercial [Start 00-00].mp3"),
    ];

    for (idx, path) in real_16.iter().enumerate() {
        let mut c = AudioCue::new();
        c.set_name(format!("ShowCue-{idx:02}"));
        c.file_path = Some(path.clone());
        c.volume_db = -48.0;
        c.output_patch_id = Some(patch_ids[idx % patch_ids.len()]);
        c.level_matrix = Some(vec![vec![0.0, -60.0], vec![-60.0, -(idx as f64)]]);
        ws.active_cue_list_mut().unwrap().push(Box::new(c));
    }

    ws.save(Some(show_file.clone())).expect("save 16-cue show");
    let report = ws.collect_and_save(&collect_dir).expect("collect_and_save");
    assert_eq!(report.files_copied, 16);
    assert!(report.files_missing.is_empty());

    let reg = common::full_registry();
    let loaded = Workspace::load(show_file, &reg).expect("reload saved show");
    let collected = Workspace::load(std::path::PathBuf::from(&report.workspace_path), &reg)
        .expect("load collected show");

    assert_eq!(loaded.output_patches.len(), 4);
    assert_eq!(collected.output_patches.len(), 4);
    let loaded_cues = &loaded.active_cue_list().unwrap().cues;
    let collected_cues = &collected.active_cue_list().unwrap().cues;
    assert_eq!(loaded_cues.len(), 16);
    assert_eq!(collected_cues.len(), 16);

    for i in 0..16 {
        assert_eq!(loaded_cues[i].output_patch_id(), Some(patch_ids[i % 4]));
        assert_eq!(collected_cues[i].output_patch_id(), Some(patch_ids[i % 4]));
        assert!(collected_cues[i].media_file_path().unwrap().exists());
    }
}
