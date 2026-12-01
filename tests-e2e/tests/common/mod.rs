#![allow(dead_code)]

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use anyhow::Result;
use crossbeam_channel::{unbounded, Receiver};
use uuid::Uuid;

use inkue_lib::cue::audio_cue::AudioCue;
use inkue_lib::cue::context::{CueContext, CueEvent};
use inkue_lib::cue::registry::CueRegistry;
use inkue_lib::cue::traits::Cue;
use inkue_lib::cue::types::CueType;
use inkue_lib::engine::device_manager::{
    enumerate_output_devices, run_bounded, DeviceInfo, DeviceManager, OutputPatch, ENUM_TIMEOUT,
};
use inkue_lib::engine::dmx_engine::ChannelWidth;
use inkue_lib::engine::engine_traits::{DmxEngineApi, OutputEngineApi};
use inkue_lib::engine::output_engine::{
    ContentRequest, CrossfadePhase, CrossfadeRequest, OutputId,
};
use inkue_lib::engine::ring_command::{FadeCurve, VoiceId};
use inkue_lib::engine::AudioEngine;
use inkue_lib::preferences::MachineAudioConfig;

// ---------------------------------------------------------------------------
// Real fixture directories & known host absent WASAPI IDs
// ---------------------------------------------------------------------------

pub const RENATUS_SFX_DIR: &str =
    r"C:\Users\andre\OneDrive\Desktop\Audio Files\Renatus Sound Effects";
pub const RENATUS_AUDIO_DIR: &str =
    r"C:\Users\andre\OneDrive\Desktop\Audio Files\Renatus Audio";

pub const ABSENT_NOTPRESENT_DANTE: &str =
    "{0.0.0.00000000}.{baffbd47-4c74-4d59-a9e4-2dd302e3ff88}";
pub const ABSENT_UNPLUGGED_REALTEK: &str =
    "{0.0.0.00000000}.{5927197e-5a19-45b2-8dc0-b5c02e045248}";
pub const ABSENT_DISABLED_ASUS: &str =
    "{0.0.0.00000000}.{5df19c63-8025-4454-af1a-44976fb8c428}";

/// Global lock for tests that assert on `inkue_lib::health::snapshot()`,
/// preventing parallel Rust test threads from racing on the global alert map.
pub static HEALTH_TEST_LOCK: Mutex<()> = Mutex::new(());

pub fn clear_health_prefix(prefix: &str) {
    for a in inkue_lib::health::snapshot() {
        if a.key.starts_with(prefix) {
            inkue_lib::health::clear(&a.key);
        }
    }
}

pub fn clear_routing_health_alerts() {
    for a in inkue_lib::health::snapshot() {
        if a.key.starts_with("output-patch-") || a.key.starts_with("aux-device:") {
            inkue_lib::health::clear(&a.key);
        }
    }
}

/// RAII guard for health-sensitive tests: serializes access to the process-global
/// health registry and clears `output-patch-*` / `aux-device:*` alerts on both
/// entry and drop so test order never causes leaked alerts or false passes.
pub struct HealthGuard {
    _guard: MutexGuard<'static, ()>,
}

impl Drop for HealthGuard {
    fn drop(&mut self) {
        clear_routing_health_alerts();
    }
}

pub fn lock_health() -> HealthGuard {
    let guard = HEALTH_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    clear_routing_health_alerts();
    HealthGuard { _guard: guard }
}

// ---------------------------------------------------------------------------
// RAII Temp directory
// ---------------------------------------------------------------------------

static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

pub struct TempDir {
    path: PathBuf,
}

impl TempDir {
    pub fn new(tag: &str) -> Self {
        let n = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let path = std::env::temp_dir().join(format!("inkue_e2e_{tag}_{nanos}_{n}"));
        fs::create_dir_all(&path).expect("create e2e temp dir");
        Self { path }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

// ---------------------------------------------------------------------------
// Fixture discovery & oracle helpers
// ---------------------------------------------------------------------------

pub fn sfx_dir() -> PathBuf {
    PathBuf::from(RENATUS_SFX_DIR)
}

pub fn audio_dir() -> PathBuf {
    PathBuf::from(RENATUS_AUDIO_DIR)
}

pub fn list_files_with_ext(dir: &Path, ext: &str) -> Vec<PathBuf> {
    let mut files: Vec<PathBuf> = fs::read_dir(dir)
        .unwrap_or_else(|e| panic!("failed to read fixture dir {}: {e}", dir.display()))
        .filter_map(|e| e.ok().map(|ent| ent.path()))
        .filter(|p| {
            p.is_file()
                && p.extension()
                    .and_then(|s| s.to_str())
                    .is_some_and(|s| s.eq_ignore_ascii_case(ext))
        })
        .collect();
    files.sort();
    files
}

pub fn all_50_real_mp3s() -> Vec<PathBuf> {
    let mut all = list_files_with_ext(&sfx_dir(), "mp3");
    all.extend(list_files_with_ext(&audio_dir(), "mp3"));
    all
}

pub fn ffprobe_duration_secs(path: &Path) -> f64 {
    let out = Command::new("ffprobe")
        .args([
            "-v",
            "error",
            "-show_entries",
            "format=duration",
            "-of",
            "default=noprint_wrappers=1:nokey=1",
        ])
        .arg(path)
        .output()
        .unwrap_or_else(|e| panic!("failed to invoke ffprobe on {}: {e}", path.display()));
    assert!(
        out.status.success(),
        "ffprobe failed for {}: {}",
        path.display(),
        String::from_utf8_lossy(&out.stderr)
    );
    let s = String::from_utf8_lossy(&out.stdout).trim().to_string();
    s.parse::<f64>()
        .unwrap_or_else(|e| panic!("bad ffprobe duration '{s}' for {}: {e}", path.display()))
}

pub fn synth_raw_cbr_mp3(path: &Path, freq_hz: f64, duration_secs: f64) {
    let status = Command::new("ffmpeg")
        .args([
            "-y",
            "-v",
            "error",
            "-f",
            "lavfi",
            "-i",
            &format!("sine=frequency={freq_hz}:duration={duration_secs}"),
            "-af",
            "volume=4.0",
            "-ac",
            "2",
            "-c:a",
            "libmp3lame",
            "-b:a",
            "192k",
            "-write_xing",
            "0",
        ])
        .arg(path)
        .status()
        .expect("invoke ffmpeg to synthesize raw CBR MP3");
    assert!(
        status.success(),
        "ffmpeg failed to synthesize raw CBR MP3 at {}",
        path.display()
    );
}

pub fn sine(freq: f64, secs: f64, sample_rate: u32, channels: u16) -> Vec<f32> {
    let frames = (secs * sample_rate as f64) as usize;
    let mut out = Vec::with_capacity(frames * channels as usize);
    for i in 0..frames {
        let t = i as f64 / sample_rate as f64;
        let s = (2.0 * std::f64::consts::PI * freq * t).sin() as f32 * 0.5;
        for _ in 0..channels {
            out.push(s);
        }
    }
    out
}

pub fn write_wav_pcm16(path: &Path, samples: &[f32], channels: u16, sample_rate: u32) {
    let bits: u16 = 16;
    let block_align: u16 = channels * bits / 8;
    let byte_rate: u32 = sample_rate * block_align as u32;
    let data_len: u32 = (samples.len() * 2) as u32;

    let mut f = fs::File::create(path).expect("create wav");
    f.write_all(b"RIFF").unwrap();
    f.write_all(&(36 + data_len).to_le_bytes()).unwrap();
    f.write_all(b"WAVE").unwrap();
    f.write_all(b"fmt ").unwrap();
    f.write_all(&16u32.to_le_bytes()).unwrap();
    f.write_all(&1u16.to_le_bytes()).unwrap();
    f.write_all(&channels.to_le_bytes()).unwrap();
    f.write_all(&sample_rate.to_le_bytes()).unwrap();
    f.write_all(&byte_rate.to_le_bytes()).unwrap();
    f.write_all(&block_align.to_le_bytes()).unwrap();
    f.write_all(&bits.to_le_bytes()).unwrap();
    f.write_all(b"data").unwrap();
    f.write_all(&data_len.to_le_bytes()).unwrap();
    for &s in samples {
        let v = (s.clamp(-1.0, 1.0) * i16::MAX as f32) as i16;
        f.write_all(&v.to_le_bytes()).unwrap();
    }
}

pub fn with_timeout<T: Send + 'static>(
    secs: u64,
    label: &str,
    f: impl FnOnce() -> T + Send + 'static,
) -> T {
    use std::sync::mpsc;
    let (tx, rx) = mpsc::channel();
    let handle = std::thread::spawn(move || {
        let _ = tx.send(f());
    });
    match rx.recv_timeout(Duration::from_secs(secs)) {
        Ok(v) => {
            let _ = handle.join();
            v
        }
        Err(_) => panic!("`{label}` did not complete within {secs}s (possible hang)"),
    }
}

pub fn peak_abs(samples: &[f32]) -> f32 {
    samples.iter().fold(0.0f32, |acc, &s| acc.max(s.abs()))
}

pub fn channel_peak_abs(interleaved: &[f32], channels: usize, ch: usize) -> f32 {
    interleaved
        .chunks_exact(channels)
        .map(|frame| frame[ch].abs())
        .fold(0.0f32, f32::max)
}

pub fn channel_rms(interleaved: &[f32], channels: usize, ch: usize) -> f32 {
    let mut sum_sq = 0.0_f64;
    let mut count = 0usize;
    for frame in interleaved.chunks_exact(channels) {
        let s = frame[ch] as f64;
        sum_sq += s * s;
        count += 1;
    }
    if count == 0 {
        0.0
    } else {
        (sum_sq / count as f64).sqrt() as f32
    }
}

// ---------------------------------------------------------------------------
// CueRegistry + NullOutputEngine / NullDmxEngine + Real AudioEngine context
// ---------------------------------------------------------------------------

pub fn full_registry() -> CueRegistry {
    use inkue_lib::cue::audio_cue::AudioCueFactory;
    use inkue_lib::cue::devamp_cue::DevampCueFactory;
    use inkue_lib::cue::fade_cue::FadeCueFactory;
    use inkue_lib::cue::group_cue::GroupCueFactory;
    use inkue_lib::cue::image_cue::ImageCueFactory;
    use inkue_lib::cue::light_cue::LightCueFactory;
    use inkue_lib::cue::memo_cue::MemoCueFactory;
    use inkue_lib::cue::mic_cue::MicCueFactory;
    use inkue_lib::cue::midi_cue::MidiCueFactory;
    use inkue_lib::cue::osc_cue::OscCueFactory;
    use inkue_lib::cue::stop_cue::StopCueFactory;
    use inkue_lib::cue::text_cue::TextCueFactory;
    use inkue_lib::cue::timecode_cue::TimecodeCueFactory;
    use inkue_lib::cue::video_cue::VideoCueFactory;
    use inkue_lib::cue::wait_cue::WaitCueFactory;

    let mut r = CueRegistry::new();
    r.register(CueType::Audio, Box::new(AudioCueFactory));
    r.register(CueType::Devamp, Box::new(DevampCueFactory));
    r.register(CueType::Fade, Box::new(FadeCueFactory));
    r.register(CueType::Midi, Box::new(MidiCueFactory));
    r.register(CueType::Group, Box::new(GroupCueFactory));
    r.register(CueType::Light, Box::new(LightCueFactory));
    r.register(CueType::Memo, Box::new(MemoCueFactory));
    r.register(CueType::Osc, Box::new(OscCueFactory));
    r.register(CueType::Stop, Box::new(StopCueFactory));
    r.register(CueType::Video, Box::new(VideoCueFactory));
    r.register(CueType::Image, Box::new(ImageCueFactory));
    r.register(CueType::Mic, Box::new(MicCueFactory));
    r.register(CueType::Timecode, Box::new(TimecodeCueFactory));
    r.register(CueType::Text, Box::new(TextCueFactory));
    r.register(CueType::Wait, Box::new(WaitCueFactory));
    r.register(CueType::Camera, Box::new(inkue_lib::cue::camera_cue::CameraCueFactory));
    r.register(CueType::Script, Box::new(inkue_lib::cue::script_cue::ScriptCueFactory));
    r.register(CueType::MidiFile, Box::new(inkue_lib::cue::midi_file_cue::MidiFileCueFactory));
    for action in inkue_lib::cue::control_cue::ALL_CONTROL_ACTIONS {
        r.register(
            action.cue_type(),
            Box::new(inkue_lib::cue::control_cue::ControlCueFactory(action)),
        );
    }
    r
}

struct NullOutputEngine;
impl OutputEngineApi for NullOutputEngine {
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

struct NullDmxEngine;
impl DmxEngineApi for NullDmxEngine {
    fn submit_fade(
        &self,
        _universe: u16,
        _channel: u16,
        _width: ChannelWidth,
        _target_norm: f64,
        _dur: Duration,
        _curve: FadeCurve,
    ) {
    }
}

pub fn real_audio_context(
    engine: Arc<AudioEngine>,
    patches: Vec<OutputPatch>,
    default_patch_id: Option<Uuid>,
) -> (CueContext, Receiver<CueEvent>) {
    let (tx, rx) = unbounded();
    let ctx = CueContext::new(
        engine,
        Arc::new(NullOutputEngine),
        tx,
        200,
        patches,
        default_patch_id,
        Vec::new(),
        Arc::new(NullDmxEngine),
        Vec::new(),
        Vec::new(),
        Vec::new(),
        256,
    );
    (ctx, rx)
}

pub fn open_real_engine() -> Arc<AudioEngine> {
    AudioEngine::new(&MachineAudioConfig::default())
        .expect("host must have at least one active WASAPI output device for real audio E2E")
}

pub fn discover_devices() -> (Option<String>, Vec<DeviceInfo>) {
    let default_id = DeviceManager::default_device_id();
    let devices = run_bounded(ENUM_TIMEOUT, enumerate_output_devices)
        .expect("device enumeration timed out");
    (default_id, devices)
}

pub fn find_aux_device(default_id: Option<&str>, devices: &[DeviceInfo]) -> Option<DeviceInfo> {
    devices
        .iter()
        .find(|d| Some(d.id.as_str()) != default_id && !d.id.is_empty())
        .cloned()
}

pub fn find_8ch_device(devices: &[DeviceInfo]) -> Option<DeviceInfo> {
    devices.iter().find(|d| d.channels >= 6).cloned()
}

pub fn find_2ch_device(devices: &[DeviceInfo]) -> Option<DeviceInfo> {
    devices.iter().find(|d| d.channels == 2).cloned()
}

/// Build and preload an `AudioCue` from a media file path at very low gain (-48 dB)
/// so live WASAPI E2E playback tests are quiet on host speakers while still
/// exercising the full real-time audio pipeline.
pub fn loaded_audio_cue(
    name: &str,
    path: &Path,
    patch_id: Option<Uuid>,
    ctx: &CueContext,
) -> AudioCue {
    let mut cue = AudioCue::new();
    cue.set_name(name.to_string());
    cue.file_path = Some(path.to_path_buf());
    cue.volume_db = -48.0;
    cue.output_patch_id = patch_id;
    cue.load(ctx)
        .unwrap_or_else(|e| panic!("failed to load audio cue {}: {e}", path.display()));
    cue
}

/// Wait up to `timeout` until `voice_position_ms(vid)` advances past `min_ms`.
pub fn wait_voice_advances(engine: &AudioEngine, vid: VoiceId, min_ms: u64, timeout: Duration) -> u64 {
    let start = Instant::now();
    while start.elapsed() < timeout {
        if let Some(pos) = engine.voice_position_ms(vid) {
            if pos >= min_ms {
                return pos;
            }
        }
        std::thread::sleep(Duration::from_millis(15));
    }
    engine.voice_position_ms(vid).unwrap_or(0)
}
