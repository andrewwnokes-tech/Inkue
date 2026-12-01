//! [`AudioEngine`] — the top-level audio subsystem.
//!
//! **Real-time safety:** the audio callback (`fill_buffer`) must never
//! allocate, block, or do I/O.  All state mutations happen via the command ring
//! buffer; all outgoing data goes through the status ring buffer.

use std::collections::{BTreeMap, VecDeque};
use std::sync::{Arc, Mutex};

use anyhow::{anyhow, Result};
use arc_swap::ArcSwap;
use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use cpal::{Stream, StreamConfig};
use ringbuf::traits::{Consumer, Observer, Producer, Split};
use ringbuf::HeapRb;
use uuid::Uuid;

use crate::preferences::MachineAudioConfig;

use super::{
    audio_input::{open_input, InputCapture},
    device_manager::DeviceManager,
    ring_command::{AudioCommand, AudioStatus, FadeCurve, VoiceId},
    voice::{FadeDirection, FadeState, LiveSource, Voice, VoiceState},
};

const _MAX_VOICES: usize = 64;
const RING_CAPACITY: usize = 256;
pub const DEFAULT_FADE_OUT_MS: u32 = 500;

/// Circular staging buffer per input feed, in frames.  Large enough to absorb
/// two full input-callback periods at maximum buffer size (2 × 2048 @ 48 kHz ≈
/// 85 ms) while staying small so the target-lag calculation stays well inside.
const STAGING_FRAMES: usize = 8192;

// ---------------------------------------------------------------------------
// Live input feed — one per captured device, drained by the output callback
// ---------------------------------------------------------------------------

/// One live input device's capture: its ring consumer plus a circular staging
/// buffer the output callback keeps current and live voices resample from.
///
/// Drained every output block (`drain`) so the input stays "warm" and bounded
/// even when no Mic Cue is playing — a GO is then instant with no cold-start.
struct InputFeed {
    /// Stable id referenced by a [`LiveSource`].
    id: Uuid,
    /// OS device id this feed captures from (one feed per device).
    device_id: String,
    /// Interleaved channel count of the staging frames.
    in_channels: usize,
    /// Input device sample rate (Hz).
    sample_rate: u32,
    /// Ring consumer fed by the cpal input callback.
    cons: ringbuf::HeapCons<f32>,
    /// Circular interleaved staging, `STAGING_FRAMES * in_channels` long.
    staging: Box<[f32]>,
    /// Monotonic count of frames written into `staging`.
    write_frame: u64,
    /// Keeps the cpal input stream alive (`None` only in unit tests).
    _capture: Option<InputCapture>,
}

impl InputFeed {
    /// Pop every available frame from the ring into the circular staging buffer.
    /// RT-safe: bounded by what the input callback produced, no allocation.
    fn drain(&mut self) {
        let ch = self.in_channels;
        while self.cons.occupied_len() >= ch {
            let slot = (self.write_frame as usize % STAGING_FRAMES) * ch;
            for c in 0..ch {
                if let Some(s) = self.cons.try_pop() {
                    self.staging[slot + c] = s;
                }
            }
            self.write_frame += 1;
        }
    }

    /// Linear-interpolated sample for input channel `ch` at fractional frame `pos`.
    fn sample(&self, ch: usize, pos: f64) -> f32 {
        let i0 = pos.floor() as u64;
        let frac = (pos - i0 as f64) as f32;
        let a = self.staging[(i0 as usize % STAGING_FRAMES) * self.in_channels + ch];
        let b = self.staging[((i0 + 1) as usize % STAGING_FRAMES) * self.in_channels + ch];
        a + (b - a) * frac
    }
}


/// Number of retired voice-list generations kept alive on the non-RT side so
/// the real-time callback never holds the last reference to one — and therefore
/// never runs a `Vec`/`Voice`/samples destructor.  A single output callback
/// (a few ms) can never outlive this many publishes (each driven by a GO / GC),
/// so 3 is a comfortable margin.
const VOICE_POOL_RETAIN: usize = 3;

/// A voice pool published **wait-free** to the real-time audio callback.
///
/// The RT callback reads a snapshot via [`ArcSwap::load`] — no lock, so it can
/// never be starved into emitting a block of silence (the old `try_lock`
/// failure mode).  Non-RT threads mutate `master` (a plain `Mutex`, only ever
/// contended among themselves) and then [`publish`](VoicePool::publish) a fresh
/// immutable snapshot.  Retired snapshots are held in `retained` for a few
/// generations so their destructors always run on a non-RT thread — the RT
/// thread allocates and frees nothing.
struct VoicePool {
    /// Editable master list — locked only by non-RT threads.
    master: Mutex<Vec<Arc<Voice>>>,
    /// Immutable snapshot the RT callback loads.
    rt: Arc<ArcSwap<Vec<Arc<Voice>>>>,
    /// Keep-alive ring of recent snapshots so the RT thread never deallocs one.
    retained: Mutex<VecDeque<Arc<Vec<Arc<Voice>>>>>,
}

impl VoicePool {
    fn new() -> Self {
        Self {
            master: Mutex::new(Vec::new()),
            rt: Arc::new(ArcSwap::from_pointee(Vec::new())),
            retained: Mutex::new(VecDeque::new()),
        }
    }

    /// The handle the RT callback reads from (`load()` each block).
    fn rt_handle(&self) -> Arc<ArcSwap<Vec<Arc<Voice>>>> {
        Arc::clone(&self.rt)
    }

    /// Publish the current master list as a new immutable snapshot, retaining a
    /// few prior generations so the RT thread never drops the last reference.
    fn publish(&self, master: &[Arc<Voice>]) {
        let snap = Arc::new(master.to_vec());
        self.rt.store(Arc::clone(&snap));
        if let Ok(mut ret) = self.retained.lock() {
            ret.push_back(snap);
            while ret.len() > VOICE_POOL_RETAIN {
                ret.pop_front(); // dropped here, on this non-RT thread
            }
        }
    }

    /// Append a voice and publish.  On a poisoned lock the voice is handed back
    /// (`Err`) so a caller can recover it — e.g. fall the cue back to the main
    /// output instead of losing it.
    fn push(&self, voice: Arc<Voice>) -> std::result::Result<(), Arc<Voice>> {
        match self.master.lock() {
            Ok(mut m) => {
                m.push(voice);
                self.publish(&m);
                Ok(())
            }
            Err(_) => Err(voice),
        }
    }

    /// Run `f` over the current voices (non-RT read; locks `master`).
    fn with<T>(&self, f: impl FnOnce(&[Arc<Voice>]) -> T) -> Option<T> {
        self.master.lock().ok().map(|m| f(&m))
    }

    /// Retain voices matching `keep`, then publish.  Removed `Arc<Voice>`s are
    /// dropped on this (non-RT) thread.
    fn retain(&self, keep: impl Fn(&Arc<Voice>) -> bool) {
        if let Ok(mut m) = self.master.lock() {
            m.retain(|v| keep(v));
            self.publish(&m);
        }
    }
}

/// One additional cpal output stream opened for an Output Patch that targets
/// a different device than the main stream.
///
/// Owns its own voice pool (mixed only by its own callback — per-stream pools
/// keep RT `try_lock` contention identical to the single-stream design) and
/// its own command/status rings.  Live (Mic) voices never land here: input
/// feeds are drained exclusively by the main stream's callback, so aux
/// streams get a permanently empty feed list.
struct AuxStream {
    /// OS device id this stream is open on.
    device_id: String,
    /// Friendly display name for health alerts.
    device_name: String,
    /// Output channel count of this stream (for channel-bounds alerts).
    channels: u32,
    voices: VoicePool,
    cmd_prod: ringbuf::HeapProd<AudioCommand>,
    status_cons: ringbuf::HeapCons<AudioStatus>,
    /// Set by the cpal error callback on fatal stream loss.
    failed: Arc<std::sync::atomic::AtomicBool>,
    /// Monotonic callback count for stall detection in the 2s watchdog.
    callbacks: Arc<std::sync::atomic::AtomicU64>,
    /// Callback count observed on the previous watchdog tick.
    last_watchdog_callbacks: u64,
    /// When this aux stream was opened (avoids false stall before first callback).
    opened_at: std::time::Instant,
    /// Set when no workspace Output Patch still targets `device_id`; reaped by
    /// `gc_voices` once all playing/paused voices on this stream finish.
    retired: bool,
    /// `true` for `OfflineRenderSink` test streams (driven synchronously by tests).
    is_offline: bool,
    _stream: Option<Stream>,
}

/// Aux-stream disconnect/restore updates returned by [`AudioEngine::check_aux_streams`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AuxHealthUpdate {
    Lost {
        device_id: String,
        label: String,
        voices_fell_back: usize,
        error: String,
    },
    Restored {
        device_id: String,
        label: String,
    },
}

/// Deterministic offline audio sink for integration testing of `AudioEngine`
/// routing, mixing, resampling, pause/resume, and disconnect handling without
/// real OS audio hardware.
pub struct OfflineRenderSink {
    device_id: String,
    channels: usize,
    sample_rate: u32,
    voices: Arc<ArcSwap<Vec<Arc<Voice>>>>,
    input_feeds: Arc<Mutex<Vec<InputFeed>>>,
    cmd_cons: ringbuf::HeapCons<AudioCommand>,
    status_prod: ringbuf::HeapProd<AudioStatus>,
    master_gain: Arc<std::sync::atomic::AtomicU32>,
    output_period: Arc<std::sync::atomic::AtomicU32>,
    output_callbacks: Arc<std::sync::atomic::AtomicU64>,
    failed: Arc<std::sync::atomic::AtomicBool>,
}

impl OfflineRenderSink {
    /// Render `frames` interleaved `f32` frames through the real `fill_buffer`
    /// callback (consuming queued commands, mixing active voices, pushing
    /// status messages, and advancing fractional sample positions).
    pub fn render_frames(&mut self, frames: usize) -> Vec<f32> {
        self.output_callbacks.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        self.output_period.store(frames as u32, std::sync::atomic::Ordering::Relaxed);
        let mut out = vec![0.0_f32; frames * self.channels];
        fill_buffer(
            &mut out,
            self.channels,
            self.sample_rate,
            &self.voices,
            &self.input_feeds,
            &mut self.cmd_cons,
            &mut self.status_prod,
            &self.master_gain,
            &self.output_period,
        );
        out
    }

    /// Simulate a mid-playback hardware/stream disconnect on this sink.
    pub fn mark_failed(&self) {
        self.failed.store(true, std::sync::atomic::Ordering::Relaxed);
    }

    pub fn device_id(&self) -> &str {
        &self.device_id
    }

    pub fn channels(&self) -> usize {
        self.channels
    }

    pub fn sample_rate(&self) -> u32 {
        self.sample_rate
    }

    pub fn callback_count(&self) -> u64 {
        self.output_callbacks.load(std::sync::atomic::Ordering::Relaxed)
    }
}

/// The audio engine.
pub struct AudioEngine {
    pub device_manager: Mutex<DeviceManager>,
    cmd_prod: Mutex<ringbuf::HeapProd<AudioCommand>>,
    status_cons: Mutex<ringbuf::HeapCons<AudioStatus>>,
    voices: VoicePool,
    /// Additional per-device streams for Output Patches targeting a device
    /// other than the main one.  Opened lazily at the first GO that needs the
    /// device, kept open afterwards so later GOs start with zero device-open
    /// latency.  Never contains the main device.
    aux_streams: Mutex<Vec<AuxStream>>,
    /// Live input feeds (one per captured device), shared with the output
    /// callback which drains them each block.
    input_feeds: Arc<Mutex<Vec<InputFeed>>>,
    _stream: Mutex<Option<Stream>>,
    sample_rate: std::sync::atomic::AtomicU32,
    /// Actual output callback period in frames (updated on the first callback).
    /// Used by `mix_live` to set a tight `target_lag` instead of a fixed 25 ms.
    output_period: Arc<std::sync::atomic::AtomicU32>,
    /// Monotonic count of output callbacks fired.  Shared across restarts; the
    /// device watchdog treats a count that stops advancing for ~2 s as a dead
    /// stream (kind-agnostic device-loss detection, even if cpal reports no error).
    output_callbacks: Arc<std::sync::atomic::AtomicU64>,
    /// Total output channel count of the current stream (updated on restart).
    output_channels: std::sync::atomic::AtomicU32,
    /// Output-channel offset applied to unpatched voices at submission — the
    /// selected ASIO output pair (0 on other backends).
    default_out_offset: std::sync::atomic::AtomicU32,
    master_gain: Arc<std::sync::atomic::AtomicU32>,
    /// Failure flag of the **current** stream (replaced on every restart).  Set by
    /// the cpal error callback after repeated `DeviceNotAvailable`; read by the
    /// device watchdog to detect a lost output device mid-show.
    stream_failed: Mutex<Arc<std::sync::atomic::AtomicBool>>,
    /// The config the operator actually selected — kept across an automatic
    /// fallback so the watchdog can detect the desired device's return.
    desired_config: Mutex<MachineAudioConfig>,
    /// Device id the current stream is open on (`None` = system default).
    current_device_id: Mutex<Option<String>>,
    /// `true` while running on the default device after the desired one was lost.
    in_fallback: std::sync::atomic::AtomicBool,
    /// Aux devices that died mid-playback (`device_id -> friendly_name`), used
    /// by the watchdog to detect hotplug return and clear `"aux-device:*"`.
    lost_aux_devices: Mutex<BTreeMap<String, String>>,
    /// `true` when constructed via [`AudioEngine::new_offline`] (never touches
    /// OS audio hardware or spawns warmup threads).
    offline: bool,
}

/// Snapshot of a playing/paused voice's trimmed clip timing and file position.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VoiceTimingSnapshot {
    /// Current playback position in the file (ms from file start 0..file_duration_ms).
    pub media_pos_ms: u64,
    /// Elapsed playback time in the trimmed clip (ms, adjusted for playback rate),
    /// including completed loop passes + offset into current pass.
    pub clip_elapsed_ms: u64,
    /// Total remaining playback time across current pass + remaining finite loops
    /// (`None` when `loops_remaining == u32::MAX`).
    pub remaining_ms: Option<u64>,
    /// Remaining playback time in the current loop pass (ms, adjusted for playback rate).
    pub pass_remaining_ms: u64,
    /// Duration of one trimmed loop pass (ms, adjusted for playback rate).
    pub pass_duration_ms: u64,
}

/// Snapshot of the output device's health, read by the device watchdog.
#[derive(Debug, Clone)]
pub struct AudioHealth {
    /// The current stream is erroring (device pulled / grabbed exclusively).
    pub failed: bool,
    /// Running on the default device after an automatic fallback.
    pub in_fallback: bool,
    /// The operator-selected device's display label — friendly name when known,
    /// else its id (`None` = system default).
    pub desired_device: Option<String>,
    /// Whether the desired device is currently present among enumerated devices.
    pub desired_present: bool,
}

// SAFETY: cpal::Stream is not Send on Windows when using WASAPI.
unsafe impl Send for AudioEngine {}
unsafe impl Sync for AudioEngine {}

/// The stream-independent half of an [`AudioEngine`], built before any device
/// is opened and shared with every stream the engine goes on to open.
///
/// Exists so the normal and the silent constructor assemble exactly the same
/// engine — the only difference being whether a [`StreamResult`] is available.
struct EngineCore {
    voices: VoicePool,
    input_feeds: Arc<Mutex<Vec<InputFeed>>>,
    master_gain: Arc<std::sync::atomic::AtomicU32>,
    output_period: Arc<std::sync::atomic::AtomicU32>,
    output_callbacks: Arc<std::sync::atomic::AtomicU64>,
}

impl EngineCore {
    fn new() -> Self {
        Self {
            voices: VoicePool::new(),
            input_feeds: Arc::new(Mutex::new(Vec::new())),
            master_gain: Arc::new(std::sync::atomic::AtomicU32::new(f32::to_bits(1.0_f32))),
            output_period: Arc::new(std::sync::atomic::AtomicU32::new(256)),
            output_callbacks: Arc::new(std::sync::atomic::AtomicU64::new(0)),
        }
    }

    fn open(
        &self,
        config: &MachineAudioConfig,
        stream_failed: Arc<std::sync::atomic::AtomicBool>,
    ) -> Result<StreamResult> {
        open_stream_inner(
            config,
            self.voices.rt_handle(),
            Arc::clone(&self.input_feeds),
            Arc::clone(&self.master_gain),
            Arc::clone(&self.output_period),
            stream_failed,
            Arc::clone(&self.output_callbacks),
        )
    }

    /// Build the engine around an open stream, or around none (silent mode).
    fn assemble(
        self,
        config: &MachineAudioConfig,
        stream: Option<StreamResult>,
        stream_failed: Arc<std::sync::atomic::AtomicBool>,
        started_in_fallback: bool,
    ) -> Arc<AudioEngine> {
        // In silent mode the ring buffers have no consumer: `send_command`
        // fills the queue and then reports "ring buffer full", which callers
        // already treat as a non-fatal playback error.  A later `restart()`
        // replaces both halves with the new stream's.
        let (cmd_prod, status_cons, stream, sample_rate, channels, out_offset) = match stream {
            Some(sr) => (
                sr.cmd_prod, sr.status_cons, Some(sr.stream),
                sr.sample_rate, sr.channels, sr.default_out_offset,
            ),
            None => {
                let (cmd_prod, _) = HeapRb::<AudioCommand>::new(RING_CAPACITY).split();
                let (_, status_cons) = HeapRb::<AudioStatus>::new(RING_CAPACITY).split();
                (cmd_prod, status_cons, None, 48_000, 2, 0)
            }
        };

        let engine = Arc::new(AudioEngine {
            device_manager: Mutex::new(DeviceManager::new()),
            cmd_prod: Mutex::new(cmd_prod),
            status_cons: Mutex::new(status_cons),
            voices: self.voices,
            aux_streams: Mutex::new(Vec::new()),
            input_feeds: self.input_feeds,
            _stream: Mutex::new(stream),
            sample_rate: std::sync::atomic::AtomicU32::new(sample_rate),
            output_channels: std::sync::atomic::AtomicU32::new(channels),
            default_out_offset: std::sync::atomic::AtomicU32::new(out_offset),
            master_gain: self.master_gain,
            output_period: self.output_period,
            output_callbacks: self.output_callbacks,
            stream_failed: Mutex::new(stream_failed),
            // `desired_config` keeps the operator's choice even when we started on
            // the fallback, so the watchdog can offer a restore when it returns.
            desired_config: Mutex::new(config.clone()),
            current_device_id: Mutex::new(
                if started_in_fallback { None } else { config.device_id.clone() },
            ),
            in_fallback: std::sync::atomic::AtomicBool::new(started_in_fallback),
            lost_aux_devices: Mutex::new(BTreeMap::new()),
            offline: false,
        });

        // A broken configured device (HDMI with no display, unplugged interface)
        // is handled continuously by the device watchdog (lib.rs), which falls
        // back to the default device and surfaces a banner — no one-shot startup
        // watchdog needed.

        // Warm the device cache off the main thread.  `DeviceManager::new()` no
        // longer enumerates (that blocked app startup on a slow/hung Windows
        // audio driver, cpal #867); a one-shot bounded refresh fills it here
        // without stalling `.setup()`.
        {
            let engine_bg = Arc::clone(&engine);
            let _ = std::thread::Builder::new()
                .name("inkue-device-warmup".to_string())
                .spawn(move || {
                    let devices = crate::engine::device_manager::run_bounded(
                        crate::engine::device_manager::ENUM_TIMEOUT,
                        crate::engine::device_manager::enumerate_output_devices,
                    )
                    .unwrap_or_default();
                    if let Ok(mut mgr) = engine_bg.device_manager.lock() {
                        mgr.replace_cache(devices);
                    }
                });
        }

        engine
    }
}

impl AudioEngine {
    /// Open an output device according to `config` and start the audio callback.
    pub fn new(config: &MachineAudioConfig) -> Result<Arc<Self>> {
        let core = EngineCore::new();
        let stream_failed = Arc::new(std::sync::atomic::AtomicBool::new(false));

        // Resilient startup: if the configured device is absent (unplugged since
        // it was saved), fall back to the system default rather than crashing.
        // The device watchdog then raises the banner and offers a restore when it
        // returns.  `desired_config` keeps the operator's original choice.
        let (sr, started_in_fallback) = match core.open(config, Arc::clone(&stream_failed)) {
            Ok(sr) => (sr, false),
            Err(e) if config.device_id.is_some() => {
                log::warn!(
                    "Configured audio device unavailable at startup ({e}); \
                     falling back to the system default"
                );
                let fallback = MachineAudioConfig { device_id: None, ..config.clone() };
                (core.open(&fallback, Arc::clone(&stream_failed))?, true)
            }
            Err(e) => return Err(e),
        };

        Ok(core.assemble(config, Some(sr), stream_failed, started_in_fallback))
    }

    /// Construct a **silent** engine: no device opened, no output callback.
    ///
    /// The fallback when no audio device can be opened at all — no sound card,
    /// or no ALSA/PipeWire server running.  The workspace still loads and
    /// video, MIDI, OSC, timecode and lighting cues still run, so the operator
    /// gets a working app plus a health banner instead of a process that
    /// vanishes at startup.  The device watchdog keeps retrying and brings
    /// audio up as soon as a device appears.
    pub fn new_silent(config: &MachineAudioConfig) -> Arc<Self> {
        // Pre-failed so `audio_health()` reports the fault immediately instead
        // of waiting for the watchdog's callback-stall heuristic.
        let stream_failed = Arc::new(std::sync::atomic::AtomicBool::new(true));
        EngineCore::new().assemble(config, None, stream_failed, false)
    }

    /// Construct a deterministic **offline** engine wired to an
    /// [`OfflineRenderSink`] instead of a `cpal` hardware stream.
    ///
    /// Skips the `inkue-device-warmup` thread and never touches OS audio
    /// devices.  Used by automated routing/resampling/watchdog tests to drive
    /// real [`fill_buffer`] mixing across main and aux sinks.
    pub fn new_offline(
        sample_rate: u32,
        channels: u32,
        device_id: Option<&str>,
    ) -> (Arc<Self>, OfflineRenderSink) {
        let core = EngineCore::new();
        let (cmd_prod, cmd_cons) = HeapRb::<AudioCommand>::new(RING_CAPACITY).split();
        let (status_prod, status_cons) = HeapRb::<AudioStatus>::new(RING_CAPACITY).split();
        let stream_failed = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let config = MachineAudioConfig {
            device_id: device_id.map(str::to_string),
            ..MachineAudioConfig::default()
        };

        let sink = OfflineRenderSink {
            device_id: device_id.unwrap_or("main").to_string(),
            channels: channels.max(1) as usize,
            sample_rate: sample_rate.max(1),
            voices: core.voices.rt_handle(),
            input_feeds: Arc::clone(&core.input_feeds),
            cmd_cons,
            status_prod,
            master_gain: Arc::clone(&core.master_gain),
            output_period: Arc::clone(&core.output_period),
            output_callbacks: Arc::clone(&core.output_callbacks),
            failed: Arc::clone(&stream_failed),
        };

        let engine = Arc::new(AudioEngine {
            device_manager: Mutex::new(DeviceManager::new()),
            cmd_prod: Mutex::new(cmd_prod),
            status_cons: Mutex::new(status_cons),
            voices: core.voices,
            aux_streams: Mutex::new(Vec::new()),
            input_feeds: core.input_feeds,
            _stream: Mutex::new(None),
            sample_rate: std::sync::atomic::AtomicU32::new(sample_rate.max(1)),
            output_channels: std::sync::atomic::AtomicU32::new(channels.max(1)),
            default_out_offset: std::sync::atomic::AtomicU32::new(0),
            master_gain: core.master_gain,
            output_period: core.output_period,
            output_callbacks: core.output_callbacks,
            stream_failed: Mutex::new(stream_failed),
            desired_config: Mutex::new(config.clone()),
            current_device_id: Mutex::new(config.device_id),
            in_fallback: std::sync::atomic::AtomicBool::new(false),
            lost_aux_devices: Mutex::new(BTreeMap::new()),
            offline: true,
        });

        (engine, sink)
    }

    /// Attach a deterministic offline aux stream for `device_id` and return
    /// its [`OfflineRenderSink`].
    pub fn attach_offline_aux(
        &self,
        device_id: &str,
        sample_rate: u32,
        channels: u32,
    ) -> OfflineRenderSink {
        let voices = VoicePool::new();
        let feeds: Arc<Mutex<Vec<InputFeed>>> = Arc::new(Mutex::new(Vec::new()));
        let (cmd_prod, cmd_cons) = HeapRb::<AudioCommand>::new(RING_CAPACITY).split();
        let (status_prod, status_cons) = HeapRb::<AudioStatus>::new(RING_CAPACITY).split();
        let failed = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let callbacks = Arc::new(std::sync::atomic::AtomicU64::new(0));
        let output_period = Arc::new(std::sync::atomic::AtomicU32::new(256));

        let sink = OfflineRenderSink {
            device_id: device_id.to_string(),
            channels: channels.max(1) as usize,
            sample_rate: sample_rate.max(1),
            voices: voices.rt_handle(),
            input_feeds: Arc::clone(&feeds),
            cmd_cons,
            status_prod,
            master_gain: Arc::clone(&self.master_gain),
            output_period,
            output_callbacks: Arc::clone(&callbacks),
            failed: Arc::clone(&failed),
        };

        let stream = AuxStream {
            device_id: device_id.to_string(),
            device_name: device_id.to_string(),
            channels: channels.max(1),
            voices,
            cmd_prod,
            status_cons,
            failed,
            callbacks,
            last_watchdog_callbacks: 0,
            opened_at: std::time::Instant::now(),
            retired: false,
            is_offline: true,
            _stream: None,
        };

        if let Ok(mut aux) = self.aux_streams.lock() {
            aux.retain(|s| s.device_id != device_id);
            aux.push(stream);
        }
        if let Ok(mut lost) = self.lost_aux_devices.lock() {
            lost.remove(device_id);
        }
        crate::health::clear(&aux_device_alert_key(device_id));
        crate::health::clear(&patch_device_alert_key(device_id));

        sink
    }

    /// Device IDs of currently open aux streams.
    pub fn active_aux_devices(&self) -> Vec<String> {
        self.aux_streams
            .lock()
            .map(|aux| aux.iter().map(|s| s.device_id.clone()).collect())
            .unwrap_or_default()
    }

    /// Whether the aux stream for `device_id` is currently marked retired.
    pub fn aux_stream_retired(&self, device_id: &str) -> Option<bool> {
        self.aux_streams
            .lock()
            .ok()
            .and_then(|aux| aux.iter().find(|s| s.device_id == device_id).map(|s| s.retired))
    }

    /// Current playback state of `voice_id` across main and aux pools.
    pub fn voice_state(&self, voice_id: VoiceId) -> Option<VoiceState> {
        self.with_voice(voice_id, |v| v.voice_state())
    }

    /// Current integer frame position of `voice_id` across main and aux pools.
    pub fn voice_frame_pos(&self, voice_id: VoiceId) -> Option<u64> {
        self.with_voice(voice_id, |v| v.current_frame())
    }

    /// Current active `start_frame` of `voice_id` across main and aux pools.
    pub fn voice_start_frame(&self, voice_id: VoiceId) -> Option<u64> {
        self.with_voice(voice_id, |v| v.inner.start_frame())
    }

    /// Current fractional frame position of `voice_id` across main and aux pools.
    pub fn voice_fractional_frame_pos(&self, voice_id: VoiceId) -> Option<f64> {
        self.with_voice(voice_id, |v| v.fractional_frame())
    }

    // ── Device resilience ─────────────────────────────────────────────────────

    /// Monotonic output-callback count.  The watchdog flags a dead stream when
    /// this stops advancing — a device-loss signal that does not depend on cpal
    /// surfacing an error of a particular kind.
    pub fn callback_count(&self) -> u64 {
        self.output_callbacks.load(std::sync::atomic::Ordering::Relaxed)
    }

    /// Snapshot of the output device's current health for the watchdog.
    pub fn audio_health(&self) -> AudioHealth {
        let failed = self
            .stream_failed
            .lock()
            .map(|f| f.load(std::sync::atomic::Ordering::Relaxed))
            .unwrap_or(false);
        let in_fallback = self.in_fallback.load(std::sync::atomic::Ordering::Relaxed);
        let (desired_id, desired_label) = self
            .desired_config
            .lock()
            .ok()
            .map(|c| {
                // Presence is checked by id; the banner shows the friendly name
                // (falling back to the id for devices saved before names existed).
                (c.device_id.clone(), c.device_name.clone().or_else(|| c.device_id.clone()))
            })
            .unwrap_or((None, None));
        // Only enumerate devices while in fallback — that is the sole moment we
        // need to detect the desired device's return.  In the healthy steady
        // state the watchdog stays free (just an atomic read of `failed`).
        let desired_present = match (&in_fallback, &desired_id) {
            (true, Some(id)) => {
                // Enumerate off the manager lock (bounded) so a slow WASAPI query
                // never stalls a concurrent main-thread reader of the cache.
                if let Some(devices) = crate::engine::device_manager::run_bounded(
                    crate::engine::device_manager::ENUM_TIMEOUT,
                    crate::engine::device_manager::enumerate_output_devices,
                ) {
                    let present = devices.iter().any(|d| &d.id == id);
                    if let Ok(mut mgr) = self.device_manager.lock() {
                        mgr.replace_cache(devices);
                    }
                    present
                } else {
                    false
                }
            }
            _ => true,
        };
        AudioHealth { failed, in_fallback, desired_device: desired_label, desired_present }
    }

    /// Open `config` as the operator's chosen device (an explicit settings change).
    /// Records it as the desired device and clears any fallback state.
    pub fn apply_user_config(&self, config: &MachineAudioConfig) -> Result<()> {
        if let Ok(mut d) = self.desired_config.lock() {
            *d = config.clone();
        }
        self.in_fallback.store(false, std::sync::atomic::Ordering::Relaxed);
        self.restart(config)
    }

    /// Automatically fall back to the system default after the desired device was
    /// lost, keeping the show audible.
    ///
    /// Returns the lost device id when the default device **actually took
    /// over**, `None` when there was nothing to fall back to either — the
    /// engine then stays silent and `in_fallback` stays false, so the watchdog
    /// keeps retrying instead of reporting a fallback that never happened.
    pub fn fall_back_to_default(&self) -> Option<String> {
        let desired = self.desired_config.lock().ok().map(|c| c.clone())?;
        let lost = desired.device_id.clone();
        let fallback = MachineAudioConfig { device_id: None, ..desired };
        match self.restart(&fallback) {
            Ok(()) => {
                self.in_fallback.store(true, std::sync::atomic::Ordering::Relaxed);
                lost
            }
            Err(e) => {
                log::error!("Audio fallback restart failed: {e}");
                None
            }
        }
    }

    /// Retry the configured device after a *total* failure — no device could be
    /// opened at startup, or the machine has none at all.
    ///
    /// Unlike [`Self::fall_back_to_default`] there is nothing to fall back to,
    /// so this is a plain retry: `true` means audio is live again and the
    /// watchdog clears the banner on its next tick.  A failed attempt is silent
    /// (it runs on a timer and must not spam the log).
    pub fn retry_output_stream(&self) -> bool {
        let Ok(desired) = self.desired_config.lock().map(|c| c.clone()) else {
            return false;
        };
        match self.restart(&desired) {
            Ok(()) => {
                self.in_fallback.store(false, std::sync::atomic::Ordering::Relaxed);
                log::info!("Audio output device opened on retry");
                true
            }
            Err(_) => false,
        }
    }

    /// Re-open the operator's chosen device after it returned (manual restore).
    pub fn restore_desired(&self) -> Result<()> {
        let desired = self
            .desired_config
            .lock()
            .map(|c| c.clone())
            .map_err(|_| anyhow!("desired_config poisoned"))?;
        self.in_fallback.store(false, std::sync::atomic::Ordering::Relaxed);
        self.restart(&desired)
    }

    pub fn sample_rate(&self) -> u32 {
        self.sample_rate.load(std::sync::atomic::Ordering::Relaxed)
    }

    /// Total output channel count of the currently open stream.
    pub fn output_channels(&self) -> u32 {
        self.output_channels.load(std::sync::atomic::Ordering::Relaxed)
    }

    /// Set the master output gain (real-time safe via atomic).
    pub fn set_master_gain(&self, gain: f32) {
        self.master_gain.store(f32::to_bits(gain), std::sync::atomic::Ordering::Relaxed);
    }

    /// Shift an unpatched voice's L/R outputs to the default output offset
    /// (the selected ASIO pair).  Patched voices route exactly where their
    /// Output Patch says.
    fn apply_default_offset(&self, voice: &mut Voice) {
        if voice.patched {
            return;
        }
        let offset = self.default_out_offset.load(std::sync::atomic::Ordering::Relaxed) as usize;
        voice.out_l += offset;
        voice.out_r += offset;
    }

    /// Add a pre-decoded voice to the pool and issue a Play command.
    pub fn play_voice(&self, mut voice: Voice) -> Result<VoiceId> {
        self.apply_default_offset(&mut voice);
        let (is_matrix, highest) = inspect_pre_submit_bounds(&voice);
        let id = voice.id;
        let arc = Arc::new(voice);
        arc.set_playing();

        self.apply_channel_bounds_alert(&arc, self.output_channels(), is_matrix, highest);
        self.voices.push(Arc::clone(&arc)).map_err(|_| anyhow!("voices mutex poisoned"))?;

        self.send_command(AudioCommand::Play { voice_id: id })?;
        Ok(id)
    }

    /// Add a pre-decoded voice to the pool in the **paused** state, returning
    /// its id without starting playback.
    ///
    /// Used to pair a video's audio track with its muted mpv video: the voice
    /// is submitted paused at GO, then resumed (via [`resume_voice`]) the moment
    /// the video's first frame is presented, so audio and video start together
    /// with no A/V offset.
    pub fn play_voice_paused(&self, mut voice: Voice) -> Result<VoiceId> {
        self.apply_default_offset(&mut voice);
        let (is_matrix, highest) = inspect_pre_submit_bounds(&voice);
        let id = voice.id;
        let arc = Arc::new(voice);
        arc.set_paused();

        self.apply_channel_bounds_alert(&arc, self.output_channels(), is_matrix, highest);
        self.voices.push(Arc::clone(&arc)).map_err(|_| anyhow!("voices mutex poisoned"))?;

        // No Play command — the callback only mixes Playing/FadingOut voices, so
        // this stays silent until resume_voice() is called.
        Ok(id)
    }

    // ── Output Patch device routing ───────────────────────────────────────────

    /// `true` when `device_id` should play on the main stream: no device
    /// requested, or it is the device the main stream is already open on
    /// (including when "main" is the system default and the patch names that
    /// same device explicitly — no duplicate stream on one device).
    fn routes_to_main(&self, device_id: Option<&str>) -> bool {
        let Some(dev) = device_id.filter(|d| !d.is_empty()) else { return true };
        let main = self.current_device_id.lock().ok().and_then(|c| c.clone());
        let default_dev = match main {
            Some(_) => None,
            None if self.offline => None,
            None => DeviceManager::default_device_id(),
        };
        resolves_to_main_device(dev, main.as_deref(), default_dev.as_deref())
    }

    /// Play `voice` on the device an Output Patch routes to.
    ///
    /// `None` / empty / the main device → the normal main-stream path.  Any
    /// other device → a dedicated aux stream (opened on first use).  If the
    /// device cannot be opened the voice falls back to the main stream — a
    /// mis-patched cue must stay audible in a show — and a health alert tells
    /// the operator.
    pub fn play_voice_routed(&self, voice: Voice, device_id: Option<&str>) -> Result<VoiceId> {
        if self.routes_to_main(device_id) {
            // Only clear a device fallback alert if this GO actually targeted
            // that specific device (now serving as main); never clear alerts for
            // unrelated disconnected aux devices.
            if let Some(dev) = device_id.filter(|d| !d.is_empty()) {
                crate::health::clear(&patch_device_alert_key(dev));
                crate::health::clear(&aux_device_alert_key(dev));
            }
            return self.play_voice(voice);
        }
        // routes_to_main returned false, so device_id is Some(non-empty).
        let dev = device_id.unwrap_or_default();
        match self.submit_to_aux(voice, dev, true) {
            Ok(id) => Ok(id),
            Err((voice, e)) => {
                log::warn!("[audio] patch device '{dev}' unavailable ({e}) — playing on main output");
                crate::health::set(crate::health::HealthAlert::new(
                    patch_device_alert_key(dev),
                    crate::health::HealthLevel::Warning,
                    format!("Patch output device \"{dev}\" unavailable — audio routed to the main output ({e})"),
                ));
                self.play_voice(voice)
            }
        }
    }

    /// [`Self::play_voice_paused`] with Output Patch device routing.
    /// Used for a video's audio track when its patch targets another device.
    pub fn play_voice_paused_routed(&self, voice: Voice, device_id: Option<&str>) -> Result<VoiceId> {
        if self.routes_to_main(device_id) {
            if let Some(dev) = device_id.filter(|d| !d.is_empty()) {
                crate::health::clear(&patch_device_alert_key(dev));
                crate::health::clear(&aux_device_alert_key(dev));
            }
            return self.play_voice_paused(voice);
        }
        let dev = device_id.unwrap_or_default();
        match self.submit_to_aux(voice, dev, false) {
            Ok(id) => Ok(id),
            Err((voice, e)) => {
                log::warn!("[audio] patch device '{dev}' unavailable ({e}) — playing on main output");
                crate::health::set(crate::health::HealthAlert::new(
                    patch_device_alert_key(dev),
                    crate::health::HealthLevel::Warning,
                    format!("Patch output device \"{dev}\" unavailable — audio routed to the main output ({e})"),
                ));
                self.play_voice_paused(voice)
            }
        }
    }

    /// Push `voice` into the aux stream for `device_id` (opening it if
    /// needed).  `start` issues the Play command; `false` submits paused.
    /// On failure the voice is handed back so the caller can fall back to
    /// the main stream.
    fn submit_to_aux(
        &self,
        voice: Voice,
        device_id: &str,
        start: bool,
    ) -> std::result::Result<VoiceId, (Voice, anyhow::Error)> {
        // Phase 1: check under lock whether a healthy stream already exists, or
        // extract a failed stream so we can drop its handle and reopen off-lock.
        let mut dead_stream: Option<AuxStream> = None;
        let mut need_open = false;
        {
            let mut aux = match self.aux_streams.lock() {
                Ok(g) => g,
                Err(_) => return Err((voice, anyhow!("aux_streams mutex poisoned"))),
            };
            if let Some(pos) = aux.iter().position(|s| {
                s.device_id == device_id && s.failed.load(std::sync::atomic::Ordering::Relaxed)
            }) {
                dead_stream = Some(aux.remove(pos));
            }
            if !aux.iter().any(|s| s.device_id == device_id) {
                need_open = true;
            }
            if dead_stream.is_none() && !need_open {
                return self.push_voice_to_aux_locked(&mut aux, voice, device_id, start);
            }
        }

        // Phase 2 (off-lock): stop dead stream cleanly and rescue any active voices.
        let mut rescued_voices: Vec<Arc<Voice>> = Vec::new();
        if let Some(mut dead) = dead_stream {
            dead._stream = None;
            if let Some(surviving) = dead.voices.with(|pool| {
                pool.iter()
                    .filter(|v| !matches!(v.voice_state(), VoiceState::Stopped | VoiceState::Idle))
                    .cloned()
                    .collect::<Vec<_>>()
            }) {
                rescued_voices = surviving;
            }
        }

        // Phase 3 (off-lock): open a new stream if needed.
        let mut opened_stream: Option<AuxStream> = None;
        if need_open {
            if self.offline {
                self.rescue_voices_to_main(rescued_voices);
                return Err((voice, anyhow!("Audio device '{device_id}' unavailable (offline)")));
            }
            let buffer_size = self
                .desired_config
                .lock()
                .map(|c| c.buffer_size)
                .unwrap_or(256);
            let device_name = self
                .device_manager
                .lock()
                .ok()
                .and_then(|mgr| {
                    mgr.devices()
                        .iter()
                        .find(|d| d.id == device_id)
                        .map(|d| d.name.clone())
                })
                .unwrap_or_else(|| device_id.to_string());
            match open_aux_stream(device_id, &device_name, buffer_size, Arc::clone(&self.master_gain)) {
                Ok(s) => {
                    log::info!("[audio] aux output stream opened on '{device_id}'");
                    crate::health::clear(&patch_device_alert_key(device_id));
                    crate::health::clear(&aux_device_alert_key(device_id));
                    if let Ok(mut lost) = self.lost_aux_devices.lock() {
                        lost.remove(device_id);
                    }
                    opened_stream = Some(s);
                }
                Err(e) => {
                    self.rescue_voices_to_main(rescued_voices);
                    return Err((voice, e));
                }
            }
        }

        // Phase 4: re-acquire aux_streams, insert/merge rescued voices, and submit `voice`.
        let mut unused_new: Option<AuxStream> = None;
        let res = match self.aux_streams.lock() {
            Ok(mut aux) => {
                if let Some(new_stream) = opened_stream {
                    if let Some(existing) = aux.iter_mut().find(|s| s.device_id == device_id) {
                        existing.retired = false;
                        unused_new = Some(new_stream);
                    } else {
                        aux.push(new_stream);
                    }
                }
                if !rescued_voices.is_empty() {
                    if let Some(idx) = aux.iter().position(|s| s.device_id == device_id) {
                        let target_ch = aux[idx].channels;
                        let mut pushed = Vec::with_capacity(rescued_voices.len());
                        let mut fallback = Vec::new();
                        for rv in rescued_voices {
                            let (is_matrix, highest) = inspect_pre_submit_bounds(&rv);
                            let oob = highest.is_some_and(|h| h >= target_ch as usize);
                            rv.uses_matrix
                                .store(is_matrix, std::sync::atomic::Ordering::Relaxed);
                            rv.out_of_bounds
                                .store(oob, std::sync::atomic::Ordering::Relaxed);
                            match aux[idx].voices.push(Arc::clone(&rv)) {
                                Ok(()) => pushed.push((rv, is_matrix, highest)),
                                Err(rv) => fallback.push(rv),
                            }
                        }
                        for (rv, is_matrix, highest) in pushed {
                            self.apply_channel_bounds_alert_with_aux(
                                &rv, target_ch, is_matrix, highest, &aux,
                            );
                        }
                        if !fallback.is_empty() {
                            drop(aux);
                            drop(unused_new);
                            self.rescue_voices_to_main(fallback);
                            return Err((voice, anyhow!("aux voice pool poisoned")));
                        }
                    } else {
                        drop(aux);
                        drop(unused_new);
                        self.rescue_voices_to_main(rescued_voices);
                        return Err((voice, anyhow!("aux stream vanished")));
                    }
                }
                self.push_voice_to_aux_locked(&mut aux, voice, device_id, start)
            }
            Err(_) => {
                drop(opened_stream);
                self.rescue_voices_to_main(rescued_voices);
                Err((voice, anyhow!("aux_streams mutex poisoned")))
            }
        };
        drop(unused_new);
        res
    }

    fn push_voice_to_aux_locked(
        &self,
        aux: &mut [AuxStream],
        voice: Voice,
        device_id: &str,
        start: bool,
    ) -> std::result::Result<VoiceId, (Voice, anyhow::Error)> {
        let Some(idx) = aux.iter().position(|s| s.device_id == device_id) else {
            return Err((voice, anyhow!("aux stream vanished")));
        };
        // Re-pointing a patch back to a retired stream reactivates it.
        aux[idx].retired = false;
        let stream_channels = aux[idx].channels;

        let (is_matrix, highest) = inspect_pre_submit_bounds(&voice);
        let id = voice.id;
        let arc = Arc::new(voice);
        if start { arc.set_playing(); } else { arc.set_paused(); }
        let oob = highest.is_some_and(|h| h >= stream_channels as usize);
        arc.uses_matrix
            .store(is_matrix, std::sync::atomic::Ordering::Relaxed);
        arc.out_of_bounds
            .store(oob, std::sync::atomic::Ordering::Relaxed);

        let arc_check = Arc::clone(&arc);
        if let Err(returned) = aux[idx].voices.push(arc) {
            drop(arc_check);
            // Poisoned aux pool — recover the (still sole-owned) Voice so the
            // caller can fall the cue back to the main output.
            let voice = Arc::try_unwrap(returned)
                .unwrap_or_else(|_| unreachable!("push failure keeps the only ref"));
            return Err((voice, anyhow!("aux voice pool poisoned")));
        }
        self.apply_channel_bounds_alert_with_aux(&arc_check, stream_channels, is_matrix, highest, aux);
        if start {
            let _ = aux[idx].cmd_prod.try_push(AudioCommand::Play { voice_id: id });
        }
        Ok(id)
    }

    /// Send `cmd` to the main stream and every aux stream.  Streams that do
    /// not own the referenced voice ignore the command, so broadcasting keeps
    /// the public API device-agnostic.
    fn broadcast_command(&self, cmd: AudioCommand) -> Result<()> {
        let main = self.send_command(cmd.clone());
        if let Ok(mut aux) = self.aux_streams.lock() {
            for s in aux.iter_mut() {
                let _ = s.cmd_prod.try_push(cmd.clone());
            }
        }
        main
    }

    /// Ensure an input capture exists for `device_id` (or the default input when
    /// `None`/empty), returning the feed id to bind a Mic Cue to.
    ///
    /// Idempotent: a device is captured once and shared by all Mic Cues using it.
    /// The feed is released by [`gc_voices`](Self::gc_voices) once no live voice
    /// references it any more (so the OS mic indicator turns off after stop).
    /// Ensure a capture feed exists for `device_id`.
    ///
    /// `buffer_size` is passed to the cpal input stream (0 = OS default).
    /// Pass the same value as the output stream's configured buffer so both
    /// device clocks fire at the same period, minimising input ↔ output drift.
    pub fn ensure_input_feed(&self, device_id: Option<&str>, buffer_size: u32) -> Result<Uuid> {
        let key = device_id.unwrap_or_default().to_string();
        {
            let feeds = self.input_feeds.lock().map_err(|_| anyhow!("input_feeds poisoned"))?;
            if let Some(f) = feeds.iter().find(|f| f.device_id == key) {
                return Ok(f.id);
            }
        }
        log::info!("ensure_input_feed: opening device={device_id:?} buf={buffer_size}");
        let (capture, cons) = open_input(device_id, buffer_size).map_err(|e| {
            log::error!("ensure_input_feed failed for {device_id:?}: {e}");
            e
        })?;
        let in_channels = capture.channels.max(1) as usize;
        let id = Uuid::new_v4();
        let feed = InputFeed {
            id,
            device_id: key,
            in_channels,
            sample_rate: capture.sample_rate,
            cons,
            staging: vec![0.0_f32; STAGING_FRAMES * in_channels].into_boxed_slice(),
            write_frame: 0,
            _capture: Some(capture),
        };
        self.input_feeds
            .lock()
            .map_err(|_| anyhow!("input_feeds poisoned"))?
            .push(feed);
        Ok(id)
    }

    /// Register a synthetic input feed not backed by any capture device, and
    /// return its id plus the ring producer to push samples into.
    ///
    /// Used by the Timecode Cue's LTC generator: a background thread fills the
    /// producer with encoded LTC audio, and a live voice reading this feed routes
    /// it to an Output Patch through the normal [`Self::play_mic_voice`] path.
    /// The feed is released by [`Self::gc_voices`] once its live voice stops.
    pub fn register_synthetic_feed(
        &self,
        channels: usize,
        sample_rate: u32,
    ) -> Result<(Uuid, ringbuf::HeapProd<f32>)> {
        let channels = channels.max(1);
        let (prod, cons) = HeapRb::<f32>::new(STAGING_FRAMES * channels).split();
        let id = Uuid::new_v4();
        let feed = InputFeed {
            id,
            device_id: format!("synthetic:{id}"),
            in_channels: channels,
            sample_rate,
            cons,
            staging: vec![0.0_f32; STAGING_FRAMES * channels].into_boxed_slice(),
            write_frame: 0,
            _capture: None,
        };
        self.input_feeds
            .lock()
            .map_err(|_| anyhow!("input_feeds poisoned"))?
            .push(feed);
        Ok((id, prod))
    }

    /// Channel count and sample rate of an existing input feed.
    fn feed_info(&self, feed_id: Uuid) -> Option<(usize, u32)> {
        self.input_feeds
            .lock()
            .ok()
            .and_then(|f| f.iter().find(|f| f.id == feed_id).map(|f| (f.in_channels, f.sample_rate)))
    }

    /// Start a live (Mic Cue) voice reading input channels `in_l`/`in_r` (equal
    /// for mono) from `feed_id`, routed to output channels `out_l`/`out_r`, with
    /// optional fade-in.  Returns the voice id (use [`stop_voice`] to stop it).
    #[allow(clippy::too_many_arguments)]
    pub fn play_mic_voice(
        &self,
        feed_id: Uuid,
        in_l: usize,
        in_r: usize,
        out_l: usize,
        out_r: usize,
        gain: f32,
        pan: f32,
        fade_in_ms: u32,
        fade_curve: FadeCurve,
    ) -> Result<VoiceId> {
        let (in_ch, src_rate) = self
            .feed_info(feed_id)
            .ok_or_else(|| anyhow!("input feed {feed_id:?} not found"))?;
        // Clamp requested channels to what the device offers.
        let in_l = in_l.min(in_ch.saturating_sub(1));
        let in_r = in_r.min(in_ch.saturating_sub(1));

        let live = LiveSource::new(feed_id, in_l, in_r, src_rate);
        let mut voice = Voice::new_live(live, self.sample_rate(), gain, pan);
        voice.out_l = out_l;
        voice.out_r = out_r;
        // Mic routing is always explicit (Input Patch → Output Patch channels);
        // never shift it by the default ASIO pair offset.
        voice.patched = true;
        if fade_in_ms > 0 {
            let total = fade_in_ms as u64 * self.sample_rate() as u64 / 1000;
            // SAFETY: written once before the voice is shared with the callback.
            unsafe {
                *voice.inner.fade.get() = Some(FadeState {
                    direction: FadeDirection::In,
                    total_samples: total,
                    elapsed_samples: 0,
                    curve: fade_curve,
                });
            }
        }

        let (is_matrix, highest) = inspect_pre_submit_bounds(&voice);
        let id = voice.id;
        let arc = Arc::new(voice);
        arc.set_playing();
        self.apply_channel_bounds_alert(&arc, self.output_channels(), is_matrix, highest);
        self.voices.push(Arc::clone(&arc)).map_err(|_| anyhow!("voices mutex poisoned"))?;
        self.send_command(AudioCommand::Play { voice_id: id })?;
        Ok(id)
    }

    /// Set a single crosspoint on a playing voice (live matrix editing).
    pub fn set_voice_crosspoint(
        &self,
        voice_id: VoiceId,
        input: u8,
        output: u8,
        gain: f32,
    ) -> Result<()> {
        if (input as usize) >= crate::engine::voice::MATRIX_INPUTS
            || (output as usize) >= crate::engine::voice::MATRIX_OUTPUTS
        {
            return Ok(());
        }
        self.broadcast_command(AudioCommand::SetCrosspoint { voice_id, input, output, gain })?;
        if let Some((voice, stream_channels)) = self.find_voice_with_channels(voice_id) {
            let was_using_matrix =
                voice.uses_matrix.swap(true, std::sync::atomic::Ordering::AcqRel);
            if !was_using_matrix {
                voice
                    .out_of_bounds
                    .store(false, std::sync::atomic::Ordering::Release);
                if !self.has_active_oob_voice(Some(voice.id), voice.patch_id, false) {
                    crate::health::clear(&patch_channel_alert_key(voice.patch_id, false));
                }
            }

            let bit = 1_u32
                << (input as usize * crate::engine::voice::MATRIX_OUTPUTS + output as usize);
            let new_mask = if gain != 0.0 {
                voice
                    .matrix_active_mask
                    .fetch_or(bit, std::sync::atomic::Ordering::AcqRel)
                    | bit
            } else {
                voice
                    .matrix_active_mask
                    .fetch_and(!bit, std::sync::atomic::Ordering::AcqRel)
                    & !bit
            };
            let highest = crate::engine::voice::LevelMatrix::highest_output_from_mask(new_mask);
            self.apply_channel_bounds_alert(&voice, stream_channels, true, highest);
        }
        Ok(())
    }

    /// Apply a whole level matrix to a playing voice in a single RT-safe
    /// command.  `None` clears it, returning the voice to pan routing.
    pub fn set_voice_level_matrix(
        &self,
        voice_id: VoiceId,
        matrix: Option<&crate::engine::voice::LevelMatrix>,
    ) -> Result<()> {
        match matrix {
            None => {
                self.broadcast_command(AudioCommand::ClearLevelMatrix { voice_id })?;
                if let Some((voice, stream_channels)) = self.find_voice_with_channels(voice_id) {
                    // Clear any matrix alert scoped to this voice if no active sibling still needs it,
                    // then re-evaluate pan-mode out_l/out_r bounds.
                    voice
                        .uses_matrix
                        .store(false, std::sync::atomic::Ordering::Release);
                    voice
                        .out_of_bounds
                        .store(false, std::sync::atomic::Ordering::Release);
                    voice
                        .matrix_active_mask
                        .store(0, std::sync::atomic::Ordering::Release);
                    if !self.has_active_oob_voice(Some(voice.id), voice.patch_id, true) {
                        crate::health::clear(&patch_channel_alert_key(voice.patch_id, true));
                    }
                    let highest = Some(voice.out_l.max(voice.out_r));
                    self.apply_channel_bounds_alert(&voice, stream_channels, false, highest);
                }
                Ok(())
            }
            Some(m) => {
                self.broadcast_command(AudioCommand::SetLevelMatrix {
                    voice_id,
                    matrix: *m,
                })?;
                if let Some((voice, stream_channels)) = self.find_voice_with_channels(voice_id) {
                    let was_using_matrix =
                        voice.uses_matrix.swap(true, std::sync::atomic::Ordering::AcqRel);
                    if !was_using_matrix {
                        voice
                            .out_of_bounds
                            .store(false, std::sync::atomic::Ordering::Release);
                        if !self.has_active_oob_voice(Some(voice.id), voice.patch_id, false) {
                            crate::health::clear(&patch_channel_alert_key(voice.patch_id, false));
                        }
                    }
                    let mask = m.active_mask();
                    voice
                        .matrix_active_mask
                        .store(mask, std::sync::atomic::Ordering::Release);
                    let highest =
                        crate::engine::voice::LevelMatrix::highest_output_from_mask(mask);
                    self.apply_channel_bounds_alert(&voice, stream_channels, true, highest);
                }
                Ok(())
            }
        }
    }

    pub fn stop_voice(&self, voice_id: VoiceId, fade_ms: u32, fade_curve: FadeCurve) -> Result<()> {
        self.broadcast_command(AudioCommand::Stop { voice_id, fade_ms, fade_curve })
    }

    /// Panic: silence every voice immediately, bypassing per-voice IDs.
    ///
    /// One ring-buffer command per stream stops its whole pool inside a
    /// single RT callback, so it works even for voices whose owning cue lost
    /// track of them (desynced bookkeeping) and cannot overflow the command
    /// ring the way N individual `Stop`s could.  Broadcast to every aux
    /// stream so patch-routed voices are silenced too.
    pub fn panic_stop_all(&self) -> Result<()> {
        self.broadcast_command(AudioCommand::StopAll)
    }

    pub fn pause_voice(&self, voice_id: VoiceId) -> Result<()> {
        self.broadcast_command(AudioCommand::Pause { voice_id })
    }

    pub fn resume_voice(&self, voice_id: VoiceId) -> Result<()> {
        self.broadcast_command(AudioCommand::Resume { voice_id })
    }

    pub fn set_voice_gain(&self, voice_id: VoiceId, gain: f32) -> Result<()> {
        self.broadcast_command(AudioCommand::SetGain { voice_id, gain })
    }

    pub fn set_voice_pan(&self, voice_id: VoiceId, pan: f32) -> Result<()> {
        self.broadcast_command(AudioCommand::SetPan { voice_id, pan })
    }

    /// Seek a voice to the given decoded-audio frame position.
    pub fn seek_voice(&self, voice_id: VoiceId, frame_pos: u64) -> Result<()> {
        self.broadcast_command(AudioCommand::Seek { voice_id, frame_pos })
    }

    /// Live-update a voice's trimmed start/end frames, remaining loop count,
    /// and playback rate multiplier.
    pub fn set_voice_trim(
        &self,
        voice_id: VoiceId,
        start_frame: u64,
        end_frame: Option<u64>,
        loops_remaining: u32,
        rate: f32,
    ) -> Result<()> {
        self.broadcast_command(AudioCommand::SetTrim {
            voice_id,
            start_frame,
            end_frame,
            loops_remaining,
            rate,
        })
    }

    /// Live mixer fader: set the patch-gain multiplier on every playing voice
    /// routed through `patch_id` (all streams).  New voices pick the gain up
    /// from the patch table at GO.
    pub fn set_patch_gain(&self, patch_id: Uuid, gain: f32) -> Result<()> {
        self.broadcast_command(AudioCommand::SetPatchGain { patch_id, gain })
    }

    /// Devamp: release the voice's current slice loop.  The pass in progress
    /// finishes, then playback continues into the next slice — or stops at the
    /// slice boundary when `stop_at_end` is set.  No-op on unsliced voices.
    pub fn devamp_voice(&self, voice_id: VoiceId, stop_at_end: bool) -> Result<()> {
        self.broadcast_command(AudioCommand::Devamp { voice_id, stop_at_end })
    }

    /// Current playback position of a voice in **file time** (ms).
    ///
    /// Reads the RT frame cursor, so it reflects loops and slice jumps —
    /// unlike a cue's wall-clock elapsed.  Used for UI time displays.
    pub fn voice_position_ms(&self, voice_id: VoiceId) -> Option<u64> {
        self.with_voice(voice_id, |v| {
            (v.fractional_frame() * 1000.0 / v.sample_rate.max(1) as f64).round() as u64
        })
    }

    /// Compute a lock-free timing snapshot (`media_pos_ms`, `clip_elapsed_ms`,
    /// `remaining_ms`, `pass_remaining_ms`, `pass_duration_ms`) directly from
    /// the voice's atomic frame/trim/loop state.
    pub fn voice_timing(&self, voice_id: VoiceId) -> Option<VoiceTimingSnapshot> {
        self.with_voice(voice_id, |v| {
            let sr = v.sample_rate.max(1) as f64;
            let rate = (v.inner.rate() as f64).max(0.05);
            let total_frames = v.total_frames();
            let cur_frame = v.fractional_frame().clamp(0.0, total_frames as f64);
            let media_pos_ms = (cur_frame * 1000.0 / sr).round() as u64;

            let start_f = (v.inner.start_frame().min(total_frames)) as f64;
            let end_atom = v.inner.end_frame_atomic.load(std::sync::atomic::Ordering::Relaxed);
            let end_f = (end_atom.min(total_frames) as f64).max(start_f);
            let clip_frames = (end_f - start_f).max(0.0);

            let pos_in_pass = (cur_frame - start_f).clamp(0.0, clip_frames);
            let rem_in_pass = (end_f - cur_frame).clamp(0.0, clip_frames);

            let effective_sr = sr * rate;
            let pass_duration_ms = (clip_frames * 1000.0 / effective_sr).round() as u64;
            let pass_remaining_ms = (rem_in_pass * 1000.0 / effective_sr).round() as u64;

            let loops_done = v
                .inner
                .loops_completed
                .load(std::sync::atomic::Ordering::Relaxed) as f64;
            let elapsed_frames = loops_done * clip_frames + pos_in_pass;
            let clip_elapsed_ms = (elapsed_frames * 1000.0 / effective_sr).round() as u64;

            let loops_rem = v
                .inner
                .loops_remaining
                .load(std::sync::atomic::Ordering::Relaxed);
            let remaining_ms = if loops_rem == u32::MAX {
                None
            } else {
                let total_rem_frames = rem_in_pass + (loops_rem as f64) * clip_frames;
                Some((total_rem_frames * 1000.0 / effective_sr).round() as u64)
            };

            VoiceTimingSnapshot {
                media_pos_ms,
                clip_elapsed_ms,
                remaining_ms,
                pass_remaining_ms,
                pass_duration_ms,
            }
        })
    }

    /// Close every aux stream and clear routing alerts.
    ///
    /// Called on main device / backend changes (`AudioEngine::restart`).
    /// Individual Output Patch edits use [`Self::reconcile_aux_streams`] so
    /// unrelated playing aux streams are never interrupted.
    pub fn close_all_aux(&self) {
        if let Ok(mut aux) = self.aux_streams.lock() {
            if !aux.is_empty() {
                log::info!("[audio] closing {} aux output stream(s) (routing changed)", aux.len());
            }
            aux.clear();
        }
        if let Ok(mut lost) = self.lost_aux_devices.lock() {
            lost.clear();
        }
        for alert in crate::health::snapshot() {
            if alert.key.starts_with("output-patch-device")
                || alert.key.starts_with("output-patch-channels")
                || alert.key.starts_with("aux-device:")
            {
                crate::health::clear(&alert.key);
            }
        }
    }

    /// Clear scoped channel-bounds alerts belonging to `patch_id`.
    pub fn clear_patch_channel_alerts(&self, patch_id: Uuid) {
        crate::health::clear(&patch_channel_alert_key(Some(patch_id), false));
        crate::health::clear(&patch_channel_alert_key(Some(patch_id), true));
    }

    /// Reconcile scoped channel-bounds alerts belonging to `patch_id`:
    /// clears `output-patch-channels:patch:{patch_id}` and/or
    /// `output-patch-channels:matrix:{patch_id}` only when no active
    /// (`!Stopped && !Idle`) voice in `self.voices` or `self.aux_streams`
    /// still shares `patch_id` with that routing mode and `out_of_bounds == true`.
    pub fn reconcile_patch_channel_alerts(&self, patch_id: Uuid) {
        if !self.has_active_oob_voice(None, Some(patch_id), false) {
            crate::health::clear(&patch_channel_alert_key(Some(patch_id), false));
        }
        if !self.has_active_oob_voice(None, Some(patch_id), true) {
            crate::health::clear(&patch_channel_alert_key(Some(patch_id), true));
        }
    }

    /// Reconcile active aux streams with the workspace's current patch device IDs.
    ///
    /// Streams whose `device_id` is no longer referenced by any patch are marked
    /// `retired` (and closed immediately if idle; otherwise left alive until
    /// their playing/paused voices finish and [`Self::gc_voices`] reaps them).
    /// Unrelated aux streams keep playing with zero interruption.
    pub fn reconcile_aux_streams(&self, active_device_ids: &[String]) {
        if let Ok(mut aux) = self.aux_streams.lock() {
            for s in aux.iter_mut() {
                s.retired = !active_device_ids.iter().any(|id| id == &s.device_id);
            }
            aux.retain(|s| {
                let empty = s.voices.with(|p| p.is_empty()).unwrap_or(true);
                !(s.retired && empty)
            });
        }
        if let Ok(mut lost) = self.lost_aux_devices.lock() {
            lost.retain(|id, _| active_device_ids.iter().any(|active| active == id));
        }
        for alert in crate::health::snapshot() {
            if let Some(dev) = alert
                .key
                .strip_prefix("aux-device:")
                .or_else(|| alert.key.strip_prefix("output-patch-device:"))
            {
                if !active_device_ids.iter().any(|active| active == dev) {
                    crate::health::clear(&alert.key);
                }
            }
        }
    }

    /// Inspect all aux streams for mid-playback failures or callback stalls,
    /// attempt one transient reopen, or fall surviving voices back to the main
    /// stream and report lost/restored devices for the health banner.
    pub fn check_aux_streams(&self) -> Vec<AuxHealthUpdate> {
        let mut dead_streams = Vec::new();
        if let Ok(mut aux) = self.aux_streams.lock() {
            let mut i = 0;
            while i < aux.len() {
                let is_dead = {
                    let s = &mut aux[i];
                    let failed = s.failed.load(std::sync::atomic::Ordering::Relaxed);
                    let cb = s.callbacks.load(std::sync::atomic::Ordering::Relaxed);
                    let stalled = !s.is_offline
                        && s.opened_at.elapsed() >= std::time::Duration::from_secs(2)
                        && cb == s.last_watchdog_callbacks;
                    if !(failed || stalled) {
                        s.last_watchdog_callbacks = cb;
                        false
                    } else {
                        true
                    }
                };
                if is_dead {
                    dead_streams.push(aux.remove(i));
                } else {
                    i += 1;
                }
            }
        }

        let mut updates = Vec::new();
        let buffer_size = self
            .desired_config
            .lock()
            .map(|c| c.buffer_size)
            .unwrap_or(256);

        for mut dead in dead_streams {
            // Drop the cpal Stream first so its RT callback thread stops before
            // we touch surviving voices or reopen the device.
            dead._stream = None;
            let surviving: Vec<Arc<Voice>> = dead
                .voices
                .with(|pool| {
                    pool.iter()
                        .filter(|v| !matches!(v.voice_state(), VoiceState::Stopped | VoiceState::Idle))
                        .cloned()
                        .collect()
                })
                .unwrap_or_default();

            if !dead.retired {
                let reopen_err = if !dead.is_offline && !self.offline {
                    match open_aux_stream(
                        &dead.device_id,
                        &dead.device_name,
                        buffer_size,
                        Arc::clone(&self.master_gain),
                    ) {
                        Ok(new_stream) => {
                            self.insert_or_merge_reopened_aux(new_stream, surviving);
                            continue;
                        }
                        Err(e) => e.to_string(),
                    }
                } else {
                    "aux stream disconnected".to_string()
                };

                if let Ok(mut lost) = self.lost_aux_devices.lock() {
                    lost.insert(dead.device_id.clone(), dead.device_name.clone());
                }

                let fell_back = self.rescue_voices_to_main(surviving);
                updates.push(AuxHealthUpdate::Lost {
                    device_id: dead.device_id,
                    label: dead.device_name,
                    voices_fell_back: fell_back,
                    error: reopen_err,
                });
            } else {
                self.rescue_voices_to_main(surviving);
            }
        }

        let lost_snapshot: Vec<(String, String)> = self
            .lost_aux_devices
            .lock()
            .map(|m| m.iter().map(|(k, v)| (k.clone(), v.clone())).collect())
            .unwrap_or_default();

        if !lost_snapshot.is_empty() && !self.offline {
            if let Some(devices) = crate::engine::device_manager::run_bounded(
                crate::engine::device_manager::ENUM_TIMEOUT,
                crate::engine::device_manager::enumerate_output_devices,
            ) {
                for (lost_id, lost_name) in lost_snapshot {
                    if devices.iter().any(|d| d.id == lost_id) {
                        if let Ok(mut lost) = self.lost_aux_devices.lock() {
                            lost.remove(&lost_id);
                        }
                        updates.push(AuxHealthUpdate::Restored {
                            device_id: lost_id,
                            label: lost_name,
                        });
                    }
                }
                if let Ok(mut mgr) = self.device_manager.lock() {
                    mgr.replace_cache(devices);
                }
            }
        }

        updates
    }

    /// Insert `new_stream` into `self.aux_streams`, or merge `surviving` voices
    /// into an already-present `AuxStream` for the same `device_id` if another
    /// thread opened one concurrently.  Falls `surviving` back into `self.voices`
    /// if `aux_streams` is poisoned or a target pool push fails.
    fn insert_or_merge_reopened_aux(
        &self,
        new_stream: AuxStream,
        surviving: Vec<Arc<Voice>>,
    ) {
        let mut unused_new: Option<AuxStream> = None;
        let mut fallback: Vec<Arc<Voice>> = Vec::new();
        match self.aux_streams.lock() {
            Ok(mut aux) => {
                let target_idx = if let Some(idx) = aux
                    .iter()
                    .position(|s| s.device_id == new_stream.device_id)
                {
                    aux[idx].retired = false;
                    unused_new = Some(new_stream);
                    idx
                } else {
                    aux.push(new_stream);
                    aux.len() - 1
                };

                let target_ch = aux[target_idx].channels;
                let mut pushed = Vec::with_capacity(surviving.len());
                for v in surviving {
                    let (is_matrix, highest) = inspect_pre_submit_bounds(&v);
                    let oob = highest.is_some_and(|h| h >= target_ch as usize);
                    v.uses_matrix
                        .store(is_matrix, std::sync::atomic::Ordering::Relaxed);
                    v.out_of_bounds
                        .store(oob, std::sync::atomic::Ordering::Relaxed);
                    match aux[target_idx].voices.push(Arc::clone(&v)) {
                        Ok(()) => pushed.push((v, is_matrix, highest)),
                        Err(v) => fallback.push(v),
                    }
                }
                for (v, is_matrix, highest) in pushed {
                    self.apply_channel_bounds_alert_with_aux(
                        &v, target_ch, is_matrix, highest, &aux,
                    );
                }
            }
            Err(_) => {
                drop(new_stream);
                fallback = surviving;
            }
        }
        drop(unused_new);
        if !fallback.is_empty() {
            self.rescue_voices_to_main(fallback);
        }
    }

    /// Rescue surviving voices from a dead/retired aux stream into `self.voices`
    /// and re-evaluate channel bounds against `self.output_channels()`.
    fn rescue_voices_to_main(&self, voices: Vec<Arc<Voice>>) -> usize {
        let main_ch = self.output_channels();
        let mut pushed = Vec::with_capacity(voices.len());
        for v in voices {
            let (is_matrix, highest) = inspect_pre_submit_bounds(&v);
            let oob = highest.is_some_and(|h| h >= main_ch as usize);
            v.uses_matrix
                .store(is_matrix, std::sync::atomic::Ordering::Relaxed);
            v.out_of_bounds
                .store(oob, std::sync::atomic::Ordering::Relaxed);
            if self.voices.push(Arc::clone(&v)).is_ok() {
                pushed.push((v, is_matrix, highest));
            }
        }
        let count = pushed.len();
        for (v, is_matrix, highest) in pushed {
            self.apply_channel_bounds_alert(&v, main_ch, is_matrix, highest);
        }
        count
    }

    /// Return whether any active (`!Stopped && !Idle`) voice across `self.voices`
    /// and `self.aux_streams` (without holding nested pool locks) shares
    /// `patch_id` with routing mode `is_matrix` and `out_of_bounds == true`.
    fn has_active_oob_voice(
        &self,
        exclude_voice_id: Option<VoiceId>,
        patch_id: Option<Uuid>,
        is_matrix: bool,
    ) -> bool {
        if self.voices.with(|pool| pool_has_oob_voice(pool, exclude_voice_id, patch_id, is_matrix)).unwrap_or(false) {
            return true;
        }
        if let Ok(aux) = self.aux_streams.lock() {
            for s in aux.iter() {
                if s.voices.with(|pool| pool_has_oob_voice(pool, exclude_voice_id, patch_id, is_matrix)).unwrap_or(false) {
                    return true;
                }
            }
        }
        false
    }

    /// Same as [`Self::has_active_oob_voice`] when `self.aux_streams` is already
    /// locked by the caller.
    fn has_active_oob_voice_with_aux(
        &self,
        exclude_voice_id: Option<VoiceId>,
        patch_id: Option<Uuid>,
        is_matrix: bool,
        aux: &[AuxStream],
    ) -> bool {
        if self.voices.with(|pool| pool_has_oob_voice(pool, exclude_voice_id, patch_id, is_matrix)).unwrap_or(false) {
            return true;
        }
        for s in aux.iter() {
            if s.voices.with(|pool| pool_has_oob_voice(pool, exclude_voice_id, patch_id, is_matrix)).unwrap_or(false) {
                return true;
            }
        }
        false
    }

    /// Apply scoped channel-bounds health alert for `voice` against `device_channels`.
    /// Scans across both `self.voices` and `self.aux_streams` without holding
    /// nested pool locks simultaneously before clearing `output-patch-channels:*`.
    fn apply_channel_bounds_alert(
        &self,
        voice: &Voice,
        device_channels: u32,
        is_matrix: bool,
        highest: Option<usize>,
    ) {
        let oob = highest.is_some_and(|h| h >= device_channels as usize);
        voice
            .uses_matrix
            .store(is_matrix, std::sync::atomic::Ordering::Relaxed);
        voice
            .out_of_bounds
            .store(oob, std::sync::atomic::Ordering::Relaxed);

        let key = patch_channel_alert_key(voice.patch_id, is_matrix);
        if oob {
            let ch_num = highest.unwrap_or(0) + 1;
            let kind = if is_matrix { "level matrix" } else { "Output Patch" };
            crate::health::set(crate::health::HealthAlert::new(
                key,
                crate::health::HealthLevel::Warning,
                format!(
                    "Cue routed to output channel {} but the device has only {} — audio is dropped. Fix the {} channels.",
                    ch_num, device_channels, kind
                ),
            ));
        } else if !self.has_active_oob_voice(Some(voice.id), voice.patch_id, is_matrix) {
            crate::health::clear(&key);
        }
    }

    /// Same as [`Self::apply_channel_bounds_alert`] when `self.aux_streams` is
    /// already locked by the caller.
    fn apply_channel_bounds_alert_with_aux(
        &self,
        voice: &Voice,
        device_channels: u32,
        is_matrix: bool,
        highest: Option<usize>,
        aux: &[AuxStream],
    ) {
        let oob = highest.is_some_and(|h| h >= device_channels as usize);
        voice
            .uses_matrix
            .store(is_matrix, std::sync::atomic::Ordering::Relaxed);
        voice
            .out_of_bounds
            .store(oob, std::sync::atomic::Ordering::Relaxed);

        let key = patch_channel_alert_key(voice.patch_id, is_matrix);
        if oob {
            let ch_num = highest.unwrap_or(0) + 1;
            let kind = if is_matrix { "level matrix" } else { "Output Patch" };
            crate::health::set(crate::health::HealthAlert::new(
                key,
                crate::health::HealthLevel::Warning,
                format!(
                    "Cue routed to output channel {} but the device has only {} — audio is dropped. Fix the {} channels.",
                    ch_num, device_channels, kind
                ),
            ));
        } else if !self.has_active_oob_voice_with_aux(Some(voice.id), voice.patch_id, is_matrix, aux) {
            crate::health::clear(&key);
        }
    }

    /// Find `voice_id` across main/aux pools and return `(voice, stream_channels)`
    /// after releasing all pool and `aux_streams` locks.
    fn find_voice_with_channels(&self, voice_id: VoiceId) -> Option<(Arc<Voice>, u32)> {
        if let Some(Some(v)) = self
            .voices
            .with(|pool| pool.iter().find(|v| v.id == voice_id).cloned())
        {
            return Some((v, self.output_channels()));
        }
        if let Ok(aux) = self.aux_streams.lock() {
            for s in aux.iter() {
                if let Some(Some(v)) = s
                    .voices
                    .with(|pool| pool.iter().find(|v| v.id == voice_id).cloned())
                {
                    return Some((v, s.channels));
                }
            }
        }
        None
    }

    /// Run `f` on the voice with `voice_id`, searching the main pool then
    /// every aux pool.  Returns `None` when the voice is not found.
    fn with_voice<T>(&self, voice_id: VoiceId, f: impl Fn(&Arc<Voice>) -> T) -> Option<T> {
        let find = |pool: &[Arc<Voice>]| pool.iter().find(|v| v.id == voice_id).map(&f);
        if let Some(Some(t)) = self.voices.with(find) {
            return Some(t);
        }
        let aux = self.aux_streams.lock().ok()?;
        for s in aux.iter() {
            if let Some(Some(t)) = s.voices.with(find) {
                return Some(t);
            }
        }
        None
    }

    /// Read the current linear gain of a voice.
    /// Returns 1.0 if the voice is not found.
    pub fn get_voice_gain(&self, voice_id: VoiceId) -> f32 {
        self.with_voice(voice_id, |v| v.inner.gain()).unwrap_or(1.0)
    }

    /// Read the current stereo pan of a voice (-1 = left, 0 = center, +1 = right).
    /// Returns 0.0 (center) if the voice is not found.
    pub fn get_voice_pan(&self, voice_id: VoiceId) -> f32 {
        self.with_voice(voice_id, |v| v.inner.pan()).unwrap_or(0.0)
    }

    /// Seek a voice to the given position in milliseconds.
    ///
    /// Looks up the voice's decoded sample rate to convert `position_ms` into a
    /// frame position, then sends a [`AudioCommand::Seek`] to the RT callback.
    /// Used by [`OutputEngine::seek`] which only knows wall-clock position.
    pub fn seek_voice_ms(&self, voice_id: VoiceId, position_ms: u64) -> Result<()> {
        let frame_pos = self.with_voice(voice_id, |v| position_ms * v.sample_rate as u64 / 1000);
        if let Some(fp) = frame_pos {
            self.broadcast_command(AudioCommand::Seek { voice_id, frame_pos: fp })?;
        }
        Ok(())
    }

    /// Drain the status ring buffers (main + aux) and return all pending
    /// status messages.
    pub fn drain_status(&self) -> Vec<AudioStatus> {
        let mut out = Vec::new();
        if let Ok(mut cons) = self.status_cons.lock() {
            while let Some(s) = cons.try_pop() {
                out.push(s);
            }
        }
        if let Ok(mut aux) = self.aux_streams.lock() {
            for s in aux.iter_mut() {
                while let Some(msg) = s.status_cons.try_pop() {
                    // Aux master-level meters would fight the main stream's on
                    // the VU display; only voice-scoped statuses pass through.
                    if !matches!(msg, AudioStatus::MasterLevels { .. }) {
                        out.push(msg);
                    }
                }
            }
        }
        out
    }

    /// Remove fully-stopped voices from the pool, and close any input capture
    /// device that no live voice still references (so the OS releases the mic
    /// once its Mic Cue stops — the device indicator turns off).
    ///
    /// Locks `voices` then `input_feeds`, matching the RT callback's order so the
    /// two never deadlock.
    pub fn gc_voices(&self) {
        self.voices
            .retain(|v| !matches!(v.voice_state(), VoiceState::Stopped | VoiceState::Idle));

        // Feed ids still referenced by a surviving live voice.
        let in_use: std::collections::HashSet<Uuid> = self
            .voices
            .with(|pool| {
                pool.iter().filter_map(|v| v.live.as_ref().map(|l| l.feed_id)).collect()
            })
            .unwrap_or_default();

        // Drop unreferenced feeds — dropping an InputFeed drops its cpal input
        // stream, releasing the device.
        if let Ok(mut feeds) = self.input_feeds.lock() {
            feeds.retain(|f| in_use.contains(&f.id));
        }

        // Aux pools: same sweep.  A healthy, active aux stream stays open even
        // when idle (zero device-open latency on the next GO); a failed or
        // retired stream is dropped once empty.
        if let Ok(mut aux) = self.aux_streams.lock() {
            for s in aux.iter() {
                s.voices
                    .retain(|v| !matches!(v.voice_state(), VoiceState::Stopped | VoiceState::Idle));
            }
            aux.retain(|s| {
                let empty = s.voices.with(|p| p.is_empty()).unwrap_or(true);
                let failed = s.failed.load(std::sync::atomic::Ordering::Relaxed);
                !((failed || s.retired) && empty)
            });
        }
    }

    /// Stop the current stream and re-open according to `config`.
    ///
    /// Playing voices are **preserved**: the voice pool is shared with the new
    /// stream's callback, so each voice resumes from its current `frame_pos` on
    /// the new device (the source-frame cursor is output-rate-independent, and
    /// channel routing is bounds-checked in `fill_buffer`).  A device switch
    /// therefore only drops audio for the brief teardown/re-open gap instead of
    /// killing the running cue — for both a planned change and an auto-fallback.
    pub fn restart(&self, config: &MachineAudioConfig) -> Result<()> {
        // Drop the old stream before opening the new one (exclusive backends
        // require the device to be released first).  Voices are intentionally
        // left intact so the new stream continues mixing them where they froze.
        {
            let mut sg = self._stream.lock().map_err(|_| anyhow!("stream mutex poisoned"))?;
            *sg = None;
        }

        // Close ALL aux streams: they belong to the previous device universe
        // (a WASAPI aux on the interface ASIO is about to grab exclusively
        // would make this restart fail), and stale ones would keep playing on
        // outputs the operator just re-configured away from.  The next GO
        // through a patch reopens exactly what the new universe needs.
        self.close_all_aux();

        let new_failed = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let sr = open_stream_inner(
            config,
            self.voices.rt_handle(),
            Arc::clone(&self.input_feeds),
            Arc::clone(&self.master_gain),
            Arc::clone(&self.output_period),
            Arc::clone(&new_failed),
            Arc::clone(&self.output_callbacks),
        )?;

        *self.cmd_prod.lock().map_err(|_| anyhow!("cmd_prod poisoned"))? = sr.cmd_prod;
        *self.status_cons.lock().map_err(|_| anyhow!("status_cons poisoned"))? = sr.status_cons;
        *self._stream.lock().map_err(|_| anyhow!("stream poisoned"))? = Some(sr.stream);
        self.sample_rate.store(sr.sample_rate, std::sync::atomic::Ordering::Relaxed);
        self.output_channels.store(sr.channels, std::sync::atomic::Ordering::Relaxed);
        self.default_out_offset.store(sr.default_out_offset, std::sync::atomic::Ordering::Relaxed);
        if let Ok(mut f) = self.stream_failed.lock() { *f = new_failed; }
        if let Ok(mut d) = self.current_device_id.lock() { *d = config.device_id.clone(); }

        // The device set does not change on a restart (same hardware, different
        // selection), so we do not re-enumerate here — that would add a slow,
        // possibly hanging WASAPI query to this main-thread path.  The cache is
        // kept fresh by the startup warm-up and every Preferences enumeration.

        Ok(())
    }

    fn send_command(&self, cmd: AudioCommand) -> Result<()> {
        self.cmd_prod
            .lock()
            .map_err(|_| anyhow!("cmd_prod mutex poisoned"))?
            .try_push(cmd)
            .map_err(|_| anyhow!("Audio command ring buffer full"))
    }
}

// ---------------------------------------------------------------------------
// Stream builder — shared between new() and restart()
// ---------------------------------------------------------------------------

struct StreamResult {
    stream: Stream,
    sample_rate: u32,
    channels: u32,
    /// Default output-channel offset for unpatched voices (the selected ASIO
    /// pair × 2; always 0 on non-ASIO backends).
    default_out_offset: u32,
    cmd_prod: ringbuf::HeapProd<AudioCommand>,
    status_cons: ringbuf::HeapCons<AudioStatus>,
}

/// Select device, configure buffer, build and start the cpal stream.
///
/// Creates fresh ring buffers and returns them alongside the running stream so
/// the caller can wire them into the engine (either for initial construction or
/// after a restart).
fn open_stream_inner(
    config: &MachineAudioConfig,
    cb_voices: Arc<ArcSwap<Vec<Arc<Voice>>>>,
    cb_feeds: Arc<Mutex<Vec<InputFeed>>>,
    cb_mg: Arc<std::sync::atomic::AtomicU32>,
    cb_period: Arc<std::sync::atomic::AtomicU32>,
    stream_failed: Arc<std::sync::atomic::AtomicBool>,
    cb_callbacks: Arc<std::sync::atomic::AtomicU64>,
) -> Result<StreamResult> {
    use crate::preferences::AudioBackend;

    let host = match config.backend {
        AudioBackend::WasapiShared | AudioBackend::WasapiExclusive | AudioBackend::SystemDefault => {
            cpal::default_host()
        }
        AudioBackend::Asio => {
            // Fall back to the default host when ASIO is not compiled in
            // (e.g. `pnpm tauri dev` without `--features asio-support`).
            // This lets developers iterate without ASIO while keeping their
            // saved machine config pointing at ASIO for production builds.
            match open_asio_host() {
                Ok(h) => h,
                Err(e) => {
                    log::warn!("ASIO unavailable ({e}), falling back to default host");
                    cpal::default_host()
                }
            }
        }
    };

    let device_name = config.device_id.as_deref();

    // On Linux, `pw:<node_name>` IDs route through the `pipewire` ALSA device
    // with PIPEWIRE_NODE set.  The guard keeps the env var live until the
    // device is fully opened below.
    #[cfg(target_os = "linux")]
    let (_pw_guard, effective_name): (Option<crate::engine::device_manager::PwNodeGuard>, Option<&str>) = {
        use crate::engine::device_manager::pipewire_node_of;
        match device_name.filter(|s| !s.is_empty()).and_then(pipewire_node_of) {
            Some(node) => {
                let guard = crate::engine::device_manager::acquire_pw_node(node);
                (Some(guard), Some("pipewire"))
            }
            None => (None, device_name.filter(|s| !s.is_empty())),
        }
    };
    #[cfg(not(target_os = "linux"))]
    let effective_name = device_name.filter(|s| !s.is_empty());

    let device = if matches!(config.backend, AudioBackend::Asio) {
        let found = effective_name
            .and_then(|name| {
                host.output_devices().ok()
                    .and_then(|mut it| it.find(|d| d.id().ok().map(|id| id.id() == name).unwrap_or(false)))
            });
        found
            .or_else(|| host.default_output_device())
            .ok_or_else(|| anyhow!(
                "No ASIO device found. Make sure the driver is not already in use by another application."
            ))?
    } else if let Some(name) = effective_name {
        host.output_devices()
            .map_err(|e| anyhow!("Failed to enumerate devices: {e}"))?
            .find(|d| d.id().ok().map(|id| id.id() == name).unwrap_or(false))
            .ok_or_else(|| anyhow!("Audio device '{}' not found", name))?
    } else {
        host.default_output_device()
            .ok_or_else(|| anyhow!("No default audio output device found"))?
    };

    let default_config = device.default_output_config()
        .map_err(|e| anyhow!("Device config error: {e}"))?;
    let sample_rate = default_config.sample_rate();
    let channels = default_config.channels();
    let total_ch = channels as usize;

    // Buffer size: apply Fixed on all backends except ASIO (which uses its own
    // control panel) and WASAPI Shared (where Windows owns the engine period and
    // ignores the hint).  Zero always maps to OS Default because cpal rejects
    // `Fixed(0)` with `InvalidInput`.
    let buf_size = select_buffer_size(config.backend, config.buffer_size);

    let stream_cfg = StreamConfig {
        channels,
        sample_rate,
        buffer_size: buf_size,
    };

    // ASIO: default output pair for voices that have no Output Patch.
    // Applied at voice submission (play_voice), not in the callback.
    let pair_offset = if matches!(config.backend, AudioBackend::Asio) {
        (config.asio_out_pair as usize * 2).min(total_ch.saturating_sub(2))
    } else {
        0
    };

    let (cmd_prod, mut cmd_cons) = HeapRb::<AudioCommand>::new(RING_CAPACITY).split();
    let (mut status_prod, status_cons) = HeapRb::<AudioStatus>::new(RING_CAPACITY).split();

    // Throttled error callback: log at most once per second, signal stream_failed
    // on fatal stream/device loss so the watchdog can switch devices quickly.
    let make_err_fn = {
        let last_log  = Arc::new(std::sync::atomic::AtomicU64::new(0));
        move || {
            let last_log2  = Arc::clone(&last_log);
            let failed2    = Arc::clone(&stream_failed);
            move |err: cpal::Error| {
                if matches!(
                    err.kind(),
                    cpal::ErrorKind::DeviceNotAvailable
                        | cpal::ErrorKind::StreamInvalidated
                        | cpal::ErrorKind::HostUnavailable
                ) {
                    failed2.store(true, std::sync::atomic::Ordering::Relaxed);
                }
                let now = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap_or_default()
                    .as_secs();
                let prev = last_log2.swap(now, std::sync::atomic::Ordering::Relaxed);
                if now > prev {
                    log::error!("cpal stream error ({:?}): {err}", err.kind());
                }
            }
        }
    };

    // Mix **full-width** (all device channels) so Output Patch channel routing
    // reaches every physical output.  Handles F32, I32, I16 natively and falls
    // back to F32 (WASAPI AUTOCONVERTPCM) for other formats such as I24/F64.
    let stream = match default_config.sample_format() {
        cpal::SampleFormat::I32 => {
            let scratch_len = (config.buffer_size as usize).max(8192) * total_ch;
            let mut scratch = vec![0.0f32; scratch_len].into_boxed_slice();
            device.build_output_stream(
                stream_cfg,
                move |data: &mut [i32], _| {
                    cb_callbacks.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    let frames = data.len() / total_ch;
                    cb_period.store(frames as u32, std::sync::atomic::Ordering::Relaxed);
                    let n = (frames * total_ch).min(scratch.len());
                    fill_buffer(&mut scratch[..n], total_ch, sample_rate, &cb_voices, &cb_feeds, &mut cmd_cons, &mut status_prod, &cb_mg, &cb_period);
                    for (dst, src) in data[..n].iter_mut().zip(scratch[..n].iter()) {
                        *dst = (src.clamp(-1.0, 1.0) * i32::MAX as f32) as i32;
                    }
                    if n < data.len() {
                        data[n..].fill(0);
                    }
                },
                make_err_fn(),
                None,
            )?
        }
        cpal::SampleFormat::I16 => {
            let scratch_len = (config.buffer_size as usize).max(8192) * total_ch;
            let mut scratch = vec![0.0f32; scratch_len].into_boxed_slice();
            device.build_output_stream(
                stream_cfg,
                move |data: &mut [i16], _| {
                    cb_callbacks.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    let frames = data.len() / total_ch;
                    cb_period.store(frames as u32, std::sync::atomic::Ordering::Relaxed);
                    let n = (frames * total_ch).min(scratch.len());
                    fill_buffer(&mut scratch[..n], total_ch, sample_rate, &cb_voices, &cb_feeds, &mut cmd_cons, &mut status_prod, &cb_mg, &cb_period);
                    for (dst, src) in data[..n].iter_mut().zip(scratch[..n].iter()) {
                        *dst = (src.clamp(-1.0, 1.0) * i16::MAX as f32) as i16;
                    }
                    if n < data.len() {
                        data[n..].fill(0);
                    }
                },
                make_err_fn(),
                None,
            )?
        }
        _ => {
            device.build_output_stream(
                stream_cfg,
                move |data: &mut [f32], _| {
                    cb_callbacks.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    cb_period.store((data.len() / total_ch) as u32, std::sync::atomic::Ordering::Relaxed);
                    fill_buffer(data, total_ch, sample_rate, &cb_voices, &cb_feeds, &mut cmd_cons, &mut status_prod, &cb_mg, &cb_period);
                },
                make_err_fn(),
                None,
            )?
        }
    };

    stream.play()?;
    log::info!(
        "Audio stream opened — backend={:?} device={:?} rate={}Hz channels={} buf={:?}",
        config.backend,
        config.device_id,
        sample_rate,
        channels,
        buf_size,
    );

    Ok(StreamResult {
        stream,
        sample_rate,
        channels: channels as u32,
        default_out_offset: pair_offset as u32,
        cmd_prod,
        status_cons,
    })
}

/// Scoped alert key for an Output Patch device fallback at GO time.
fn patch_device_alert_key(device_id: &str) -> String {
    format!("output-patch-device:{device_id}")
}

/// Scoped alert key for an aux device mid-playback disconnect.
fn aux_device_alert_key(device_id: &str) -> String {
    format!("aux-device:{device_id}")
}

/// Scoped alert key for channel-bounds warnings, partitioned by patch and routing mode.
fn patch_channel_alert_key(patch_id: Option<Uuid>, is_matrix: bool) -> String {
    match (patch_id, is_matrix) {
        (Some(id), true) => format!("output-patch-channels:matrix:{id}"),
        (Some(id), false) => format!("output-patch-channels:patch:{id}"),
        (None, true) => "output-patch-channels:matrix:main".to_string(),
        (None, false) => "output-patch-channels:main".to_string(),
    }
}

/// Check if a single voice slice contains an active out-of-bounds voice for
/// `(patch_id, is_matrix)` excluding `exclude_voice_id`.
fn pool_has_oob_voice(
    pool: &[Arc<Voice>],
    exclude_voice_id: Option<VoiceId>,
    patch_id: Option<Uuid>,
    is_matrix: bool,
) -> bool {
    pool.iter().any(|v| {
        Some(v.id) != exclude_voice_id
            && !matches!(v.voice_state(), VoiceState::Stopped | VoiceState::Idle)
            && v.patch_id == patch_id
            && v.uses_matrix.load(std::sync::atomic::Ordering::Relaxed) == is_matrix
            && v.out_of_bounds.load(std::sync::atomic::Ordering::Relaxed)
    })
}

/// Inspect a voice's active channel routing *before* it is published to a RT pool.
/// Also initializes `voice.matrix_active_mask` to match `voice.inner.level_matrix`.
///
/// Returns `(uses_matrix, highest_zero_based_channel)` where `None` means an
/// all-silent `LevelMatrix` (`width == 0`) that writes to zero output channels.
fn inspect_pre_submit_bounds(voice: &Voice) -> (bool, Option<usize>) {
    // SAFETY: called only before the voice is shared with a running RT pool
    // (or after its dead stream has been dropped).
    if let Some(matrix) = unsafe { &*voice.inner.level_matrix.get() } {
        let mask = matrix.active_mask();
        voice
            .matrix_active_mask
            .store(mask, std::sync::atomic::Ordering::Relaxed);
        let highest = crate::engine::voice::LevelMatrix::highest_output_from_mask(mask);
        (true, highest)
    } else {
        voice
            .matrix_active_mask
            .store(0, std::sync::atomic::Ordering::Relaxed);
        (false, Some(voice.out_l.max(voice.out_r)))
    }
}

/// Select `cpal::BufferSize` for the given backend and configured frame size.
fn select_buffer_size(backend: crate::preferences::AudioBackend, buffer_size: u32) -> cpal::BufferSize {
    use crate::preferences::AudioBackend;
    match backend {
        AudioBackend::Asio | AudioBackend::WasapiShared => cpal::BufferSize::Default,
        _ if buffer_size == 0 => cpal::BufferSize::Default,
        _ => cpal::BufferSize::Fixed(buffer_size),
    }
}

/// Pure routing decision: does an explicitly-requested patch device match the
/// device the main stream is open on?  `main` is the main stream's device id
/// (`None` = system default, compared via `default_dev`).
fn resolves_to_main_device(requested: &str, main: Option<&str>, default_dev: Option<&str>) -> bool {
    match main {
        Some(cur) => cur == requested,
        None => default_dev == Some(requested),
    }
}

/// Open an additional output stream on `device_id` for Output Patch routing.
///
/// Reuses [`open_stream_inner`] with a synthetic config: generic default host
/// (WASAPI shared on Windows, CoreAudio on macOS, ALSA/PipeWire on Linux — no
/// ASIO, which is exclusive and single-device by design), fresh voice pool,
/// permanently empty input-feed list (live voices stay on the main stream),
/// and the shared master gain so the master fader applies everywhere.
fn open_aux_stream(
    device_id: &str,
    device_name: &str,
    buffer_size: u32,
    master_gain: Arc<std::sync::atomic::AtomicU32>,
) -> Result<AuxStream> {
    use crate::preferences::AudioBackend;

    // WasapiShared on Windows selects BufferSize::Default (WASAPI shared mode
    // owns its engine period); SystemDefault elsewhere applies the configured
    // buffer like the main stream does on CoreAudio/ALSA.
    #[cfg(windows)]
    let backend = AudioBackend::WasapiShared;
    #[cfg(not(windows))]
    let backend = AudioBackend::SystemDefault;

    let config = MachineAudioConfig {
        backend,
        device_id: Some(device_id.to_string()),
        device_name: None,
        input_device_id: None,
        buffer_size,
        asio_out_pair: 0,
    };

    let voices = VoicePool::new();
    let feeds: Arc<Mutex<Vec<InputFeed>>> = Arc::new(Mutex::new(Vec::new()));
    let failed = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let callbacks = Arc::new(std::sync::atomic::AtomicU64::new(0));

    let sr = open_stream_inner(
        &config,
        voices.rt_handle(),
        feeds,
        master_gain,
        Arc::new(std::sync::atomic::AtomicU32::new(256)),
        Arc::clone(&failed),
        Arc::clone(&callbacks),
    )?;

    Ok(AuxStream {
        device_id: device_id.to_string(),
        device_name: device_name.to_string(),
        channels: sr.channels,
        voices,
        cmd_prod: sr.cmd_prod,
        status_cons: sr.status_cons,
        failed,
        callbacks,
        last_watchdog_callbacks: 0,
        opened_at: std::time::Instant::now(),
        retired: false,
        is_offline: false,
        _stream: Some(sr.stream),
    })
}

// ---------------------------------------------------------------------------
// Audio callback — real-time safe
// ---------------------------------------------------------------------------

#[allow(clippy::too_many_arguments)]
fn fill_buffer(
    output: &mut [f32],
    channels: usize,
    output_sample_rate: u32,
    voices: &ArcSwap<Vec<Arc<Voice>>>,
    input_feeds: &Arc<Mutex<Vec<InputFeed>>>,
    cmd_cons: &mut ringbuf::HeapCons<AudioCommand>,
    status_prod: &mut ringbuf::HeapProd<AudioStatus>,
    master_gain: &Arc<std::sync::atomic::AtomicU32>,
    output_period: &Arc<std::sync::atomic::AtomicU32>,
) {
    output.fill(0.0);

    // Wait-free snapshot of the voice list — no lock, so the callback can never
    // be starved into emitting a block of silence (the old `try_lock` failure
    // mode).  The snapshot's producer (VoicePool) retains recent generations so
    // dropping this guard never runs a destructor on the RT thread.
    let voices_guard = voices.load();

    // Process incoming commands first.
    while let Some(cmd) = cmd_cons.try_pop() {
        apply_command(&voices_guard, cmd, status_prod);
    }

    // Keep live input feeds current: drain each device's ring into its staging
    // buffer (cheap, bounded) so live voices have fresh audio and the input
    // stays "warm" even with no Mic Cue playing.  Held for the voice loop.
    let mut feeds_guard = input_feeds.try_lock().ok();
    if let Some(feeds) = feeds_guard.as_deref_mut() {
        for feed in feeds.iter_mut() {
            feed.drain();
        }
    }

    let master = f32::from_bits(
        master_gain.load(std::sync::atomic::Ordering::Relaxed),
    );

    let frames = output.len() / channels;
    let mut peak_l = 0.0_f32;
    let mut peak_r = 0.0_f32;
    // Per-Output-Patch peaks, indexed by Voice::patch_slot (fixed-size — no
    // allocation in the RT callback).
    let mut patch_peaks = [0.0_f32; PATCH_VU_SLOTS * 2];

    for voice in voices_guard.iter() {
        let state = voice.voice_state();
        if state != VoiceState::Playing && state != VoiceState::FadingOut {
            continue;
        }

        let mut voice_peak_l = 0.0_f32;
        let mut voice_peak_r = 0.0_f32;

        // Live (Mic Cue) voice — resample from its input feed instead of samples.
        if voice.live.is_some() {
            if let Some(feeds) = feeds_guard.as_deref() {
                mix_live(output, channels, output_sample_rate, voice, feeds, status_prod, &mut voice_peak_l, &mut voice_peak_r, output_period);
            }
            accumulate_peaks(voice, voice_peak_l, voice_peak_r, &mut peak_l, &mut peak_r, &mut patch_peaks);
            continue;
        }

        let patch_gain = voice.inner.patch_gain();
        let (gain_l, gain_r) = voice.pan_gains();
        let (gain_l, gain_r) = (gain_l * patch_gain, gain_r * patch_gain);
        // A level matrix carries its own routing, so it multiplies the voice
        // gain directly instead of the panned pair.
        let matrix_gain = voice.inner.gain() * patch_gain;
        // SAFETY: written once before the voice was submitted; read-only here.
        let matrix_ptr = voice.inner.level_matrix.get();
        let voice_channels = voice.channels as usize;
        let total_frames = voice.total_frames();
        // Frame advance step: user rate × (source SR / output SR).
        // voice.inner.rate() is the pure user multiplier (1.0 = normal speed).
        let rate = voice.inner.rate() as f64
            * (voice.sample_rate as f64 / output_sample_rate as f64);

        // Maintain full fractional frame position across callback boundaries so
        // non-integer sample-rate ratios and user rates never lose sub-frame phase.
        let mut frame_pos_f = voice.fractional_frame();

        // SAFETY: `fade` is only mutated from this callback; VoiceInner docs
        // establish the single-writer invariant.
        let fade_ptr = voice.inner.fade.get();

        // SAFETY: `end_frame` is written once before submission or via `SetTrim`
        // inside this callback; `end_frame_atomic` mirrors it for non-RT reads.
        let start_frame = voice.inner.start_frame().min(total_frames);
        let end_frame_val: Option<u64> = unsafe { *voice.inner.end_frame.get() };
        let end_atom = voice
            .inner
            .end_frame_atomic
            .load(std::sync::atomic::Ordering::Relaxed);
        let end = end_frame_val.unwrap_or(end_atom).min(total_frames);

        // SAFETY: `slices` is written once before submission; `current` /
        // `remaining` are mutated only from this callback (single-writer).
        let slices_ptr = voice.inner.slices.get();

        let mut voice_stopped = false;

        for frame in 0..frames {
            // --- Per-frame fade gain -------------------------------------------
            let fade_gain: f32 = if let Some(fade) = unsafe { &mut *fade_ptr } {
                let g = fade.gain();
                let done = fade.advance(1);
                if done {
                    if fade.direction == FadeDirection::Out {
                        voice.set_stopped();
                        let _ = status_prod.try_push(AudioStatus::Completed { voice_id: voice.id });
                        unsafe { *fade_ptr = None };
                        voice_stopped = true;
                    } else {
                        // Fade-in complete — clear state, continue playing.
                        unsafe { *fade_ptr = None };
                    }
                }
                g
            } else {
                1.0_f32
            };

            if voice_stopped {
                break;
            }

            // --- Boundary / loop check ----------------------------------------
            let int_pos = frame_pos_f as u64;
            if let Some(prog) = unsafe { &mut *slices_ptr } {
                // Sliced playback: the program owns loop/advance decisions.
                let seg = prog.segments[prog.current];
                if int_pos >= seg.end_frame.min(total_frames) {
                    let req = voice.inner.devamp_request.load(std::sync::atomic::Ordering::Relaxed);
                    if req == crate::engine::voice::DEVAMP_STOP {
                        voice.inner.devamp_request.store(
                            crate::engine::voice::DEVAMP_NONE,
                            std::sync::atomic::Ordering::Relaxed,
                        );
                        voice.set_stopped();
                        let _ = status_prod.try_push(AudioStatus::Completed { voice_id: voice.id });
                        break;
                    }
                    if req == crate::engine::voice::DEVAMP_CONTINUE {
                        voice.inner.devamp_request.store(
                            crate::engine::voice::DEVAMP_NONE,
                            std::sync::atomic::Ordering::Relaxed,
                        );
                        prog.remaining = 0;
                    }
                    if prog.remaining > 0 {
                        if prog.remaining != u32::MAX {
                            prog.remaining -= 1;
                        }
                        frame_pos_f = seg.start_frame as f64;
                    } else if prog.current + 1 < prog.segments.len() {
                        prog.current += 1;
                        let next = prog.segments[prog.current];
                        prog.remaining = if next.play_count == u32::MAX {
                            u32::MAX
                        } else {
                            next.play_count.saturating_sub(1)
                        };
                        frame_pos_f = next.start_frame as f64;
                    } else {
                        voice.set_stopped();
                        let _ = status_prod.try_push(AudioStatus::Completed { voice_id: voice.id });
                        break;
                    }
                }
            } else if int_pos >= end || int_pos >= total_frames {
                let loops = voice.inner.loops_remaining.load(std::sync::atomic::Ordering::Relaxed);
                if loops > 0 && start_frame < end {
                    if loops != u32::MAX {
                        voice.inner.loops_remaining.fetch_sub(1, std::sync::atomic::Ordering::Relaxed);
                    }
                    voice.inner.loops_completed.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    frame_pos_f = start_frame as f64;
                } else {
                    voice.set_stopped();
                    let _ = status_prod.try_push(AudioStatus::Completed { voice_id: voice.id });
                    break;
                }
            }

            // --- Sample with linear interpolation (handles rate != 1.0) --------
            let int_pos = frame_pos_f as u64;
            let frac = (frame_pos_f - int_pos as f64) as f32;
            let base = int_pos as usize * voice_channels;
            // Clamp next frame to last valid frame for interpolation at end.
            let next = (int_pos + 1).min(total_frames.saturating_sub(1)) as usize * voice_channels;

            let sample_l = voice.samples[base] + (voice.samples[next] - voice.samples[base]) * frac;
            let sample_r = if voice_channels > 1 {
                voice.samples[base + 1] + (voice.samples[next + 1] - voice.samples[base + 1]) * frac
            } else {
                sample_l
            };

            let out_base = frame * channels;

            // SAFETY: `level_matrix` is written once before submission and only
            // read here.
            if let Some(matrix) = unsafe { &*matrix_ptr } {
                // Crosspoint routing replaces pan and the out_l/out_r pair —
                // those are this same mix, restricted to two channels.
                let level = matrix_gain * fade_gain;
                for out in 0..matrix.width.min(channels) {
                    let mixed =
                        (sample_l * matrix.gains[0][out] + sample_r * matrix.gains[1][out]) * level;
                    output[out_base + out] += mixed;
                    // Even outputs feed the left meter, odd the right, so the
                    // VU stays meaningful whatever the channel count.
                    if out % 2 == 0 {
                        voice_peak_l = voice_peak_l.max(mixed.abs());
                    } else {
                        voice_peak_r = voice_peak_r.max(mixed.abs());
                    }
                }
            } else {
                let out_l = sample_l * gain_l * fade_gain;
                let out_r = sample_r * gain_r * fade_gain;

                // Route to the per-voice output channels (from Output Patch).
                // Bounds-check at the sample level keeps the RT callback safe even
                // if the patch references a channel the device does not have.
                if voice.out_l < channels { output[out_base + voice.out_l] += out_l; }
                if voice.out_r < channels { output[out_base + voice.out_r] += out_r; }

                voice_peak_l = voice_peak_l.max(out_l.abs());
                voice_peak_r = voice_peak_r.max(out_r.abs());
            }

            frame_pos_f += rate;
        }

        // Store integer floor into frame_pos and preserve sub-frame remainder.
        voice.store_fractional_frame(frame_pos_f);

        accumulate_peaks(voice, voice_peak_l, voice_peak_r, &mut peak_l, &mut peak_r, &mut patch_peaks);
    }

    // Apply master gain.
    for s in output.iter_mut() { *s *= master; }

    let _ = status_prod.try_push(AudioStatus::MasterLevels {
        peak_l: peak_l * master,
        peak_r: peak_r * master,
    });
    for slot in 0..PATCH_VU_SLOTS {
        let (l, r) = (patch_peaks[slot * 2], patch_peaks[slot * 2 + 1]);
        if l > 0.0 || r > 0.0 {
            let _ = status_prod.try_push(AudioStatus::PatchLevels {
                slot: slot as u8,
                peak_l: l * master,
                peak_r: r * master,
            });
        }
    }
}

/// Number of Output Patches metered by the per-patch VU (fixed so the RT
/// callback can accumulate into a stack array — patches beyond this many are
/// simply unmetered in the mixer).
pub const PATCH_VU_SLOTS: usize = 16;

/// Fold one voice's block peaks into the master meters and, when the voice is
/// routed through a metered Output Patch, into that patch's VU slot.
fn accumulate_peaks(
    voice: &Arc<Voice>,
    voice_peak_l: f32,
    voice_peak_r: f32,
    peak_l: &mut f32,
    peak_r: &mut f32,
    patch_peaks: &mut [f32; PATCH_VU_SLOTS * 2],
) {
    *peak_l = (*peak_l).max(voice_peak_l);
    *peak_r = (*peak_r).max(voice_peak_r);
    if let Some(slot) = voice.patch_slot {
        let slot = slot as usize;
        if slot < PATCH_VU_SLOTS {
            patch_peaks[slot * 2] = patch_peaks[slot * 2].max(voice_peak_l);
            patch_peaks[slot * 2 + 1] = patch_peaks[slot * 2 + 1].max(voice_peak_r);
        }
    }
}

/// Mix one live (Mic Cue) voice from its input feed into `output`.
///
/// Resamples the input device clock to the output clock with adaptive drift
/// compensation: the read cursor is kept ~25 ms behind the feed's write head,
/// and the resample ratio is nudged ±2 % to hold that lag, so slow clock drift
/// between the input and output devices never under/overruns.  Applies the
/// voice's pan/gain, soft fade, and Output-Patch channel routing exactly like
/// the file path.
#[allow(clippy::too_many_arguments)]
fn mix_live(
    output: &mut [f32],
    channels: usize,
    output_sample_rate: u32,
    voice: &Arc<Voice>,
    feeds: &[InputFeed],
    status_prod: &mut ringbuf::HeapProd<AudioStatus>,
    peak_l: &mut f32,
    peak_r: &mut f32,
    output_period: &Arc<std::sync::atomic::AtomicU32>,
) {
    let Some(live) = voice.live.as_ref() else { return };
    let Some(feed) = feeds.iter().find(|f| f.id == live.feed_id) else { return };
    // Need at least a couple of frames captured before we can interpolate.
    if feed.write_frame < 2 {
        return;
    }

    let frames = output.len() / channels;
    // Keep the read cursor 3 output periods behind the write head.  This gives
    // enough headroom to absorb one missed input callback without underrunning,
    // while minimising the imposed latency.  With 64-sample buffers at 48kHz
    // that is 3 × 64 / 48000 ≈ 4 ms — vs. the old fixed 1200 samples (25 ms).
    let period = output_period.load(std::sync::atomic::Ordering::Relaxed).max(64) as f64;
    let target_lag = (period * 3.0).max(192.0);

    if !live.is_started() {
        live.set_read_frame((feed.write_frame as f64 - target_lag).max(0.0));
        live.mark_started();
    }

    let base_ratio = live.src_rate as f64 / output_sample_rate as f64;
    let mut read = live.read_frame();
    // Resync on a gross lag (resume after pause, glitch, or runaway drift):
    // jump the cursor back to `target_lag` behind the write head.
    if !(0.0..=STAGING_FRAMES as f64).contains(&(feed.write_frame as f64 - read)) {
        read = (feed.write_frame as f64 - target_lag).max(0.0);
    }
    // Adaptive: nudge the ratio to hold the read cursor near `target_lag`.
    let lag = feed.write_frame as f64 - read;
    let correction = ((lag - target_lag) / target_lag).clamp(-0.02, 0.02);
    let ratio = base_ratio * (1.0 + correction);

    let patch_gain = voice.inner.patch_gain();
    let (gain_l, gain_r) = voice.pan_gains();
    let (gain_l, gain_r) = (gain_l * patch_gain, gain_r * patch_gain);
    // SAFETY: `fade` is only mutated from this callback thread.
    let fade_ptr = voice.inner.fade.get();
    // Oldest frame still resident in the circular staging buffer.
    let oldest = feed.write_frame as f64 - (STAGING_FRAMES as f64 - 2.0);

    for frame in 0..frames {
        let fade_gain: f32 = if let Some(fade) = unsafe { &mut *fade_ptr } {
            let g = fade.gain();
            let done = fade.advance(1);
            if done {
                if fade.direction == FadeDirection::Out {
                    voice.set_stopped();
                    let _ = status_prod.try_push(AudioStatus::Completed { voice_id: voice.id });
                    unsafe { *fade_ptr = None };
                    break;
                } else {
                    unsafe { *fade_ptr = None };
                }
            }
            g
        } else {
            1.0
        };

        if read < oldest {
            read = oldest.max(0.0);
        }
        // Underrun: not enough fresh audio yet — stop here, resume next block.
        if read + 1.0 >= feed.write_frame as f64 {
            break;
        }

        let s_l = feed.sample(live.in_l, read);
        let s_r = if live.in_r == live.in_l { s_l } else { feed.sample(live.in_r, read) };
        let out_l = s_l * gain_l * fade_gain;
        let out_r = s_r * gain_r * fade_gain;

        let base = frame * channels;
        if voice.out_l < channels { output[base + voice.out_l] += out_l; }
        if voice.out_r < channels { output[base + voice.out_r] += out_r; }

        *peak_l = (*peak_l).max(out_l.abs());
        *peak_r = (*peak_r).max(out_r.abs());

        read += ratio;
    }

    live.set_read_frame(read);
}

fn apply_command(
    voices: &[Arc<Voice>],
    cmd: AudioCommand,
    _status_prod: &mut ringbuf::HeapProd<AudioStatus>,
) {
    match cmd {
        AudioCommand::Play { voice_id } => {
            if let Some(v) = voices.iter().find(|v| v.id == voice_id) {
                v.set_playing();
            }
        }
        AudioCommand::Stop { voice_id, fade_ms, fade_curve } => {
            if let Some(v) = voices.iter().find(|v| v.id == voice_id) {
                // A paused voice (e.g. a video's audio that was never resumed
                // because the video was replaced before its first frame) must
                // hard-stop: fading it would set it Playing and make it audible.
                if fade_ms == 0 || v.voice_state() == VoiceState::Paused {
                    v.set_stopped();
                } else {
                    let total = (fade_ms as u64 * v.sample_rate as u64) / 1000;
                    // SAFETY: Only written from this callback.
                    unsafe {
                        *v.inner.fade.get() = Some(FadeState {
                            direction: FadeDirection::Out,
                            total_samples: total,
                            elapsed_samples: 0,
                            curve: fade_curve,
                        });
                    }
                    v.state.store(VoiceState::FadingOut as u8, std::sync::atomic::Ordering::Release);
                }
            }
        }
        AudioCommand::SetCrosspoint { voice_id, input, output, gain } => {
            if let Some(v) = voices.iter().find(|v| v.id == voice_id) {
                let (i, o) = (input as usize, output as usize);
                if i < crate::engine::voice::MATRIX_INPUTS
                    && o < crate::engine::voice::MATRIX_OUTPUTS
                {
                    // SAFETY: `level_matrix` is only mutated here, from the
                    // single callback thread.
                    unsafe {
                        let slot = &mut *v.inner.level_matrix.get();
                        let matrix = slot.get_or_insert_with(
                            crate::engine::voice::LevelMatrix::silent,
                        );
                        matrix.gains[i][o] = gain;
                        matrix.recompute_width();
                    }
                }
            }
        }
        AudioCommand::SetLevelMatrix { voice_id, mut matrix } => {
            if let Some(v) = voices.iter().find(|v| v.id == voice_id) {
                matrix.recompute_width();
                // SAFETY: `level_matrix` is only mutated here, from the
                // single callback thread.
                unsafe { *v.inner.level_matrix.get() = Some(matrix) };
            }
        }
        AudioCommand::ClearLevelMatrix { voice_id } => {
            if let Some(v) = voices.iter().find(|v| v.id == voice_id) {
                // SAFETY: as above — single-writer, inside the callback.
                unsafe { *v.inner.level_matrix.get() = None };
            }
        }
        AudioCommand::Pause { voice_id } => {
            if let Some(v) = voices.iter().find(|v| v.id == voice_id) {
                v.set_paused();
            }
        }
        AudioCommand::Resume { voice_id } => {
            if let Some(v) = voices.iter().find(|v| v.id == voice_id) {
                v.set_playing();
            }
        }
        AudioCommand::SetGain { voice_id, gain } => {
            if let Some(v) = voices.iter().find(|v| v.id == voice_id) {
                v.inner.set_gain(gain);
            }
        }
        AudioCommand::SetPan { voice_id, pan } => {
            if let Some(v) = voices.iter().find(|v| v.id == voice_id) {
                v.inner.set_pan(pan);
            }
        }
        AudioCommand::SetMasterGain { .. } => {}
        AudioCommand::SetPatchGain { patch_id, gain } => {
            for v in voices.iter().filter(|v| v.patch_id == Some(patch_id)) {
                v.inner.set_patch_gain(gain);
            }
        }
        AudioCommand::StopAll => {
            for v in voices {
                v.set_stopped();
            }
        }
        AudioCommand::Seek { voice_id, frame_pos } => {
            if let Some(v) = voices.iter().find(|v| v.id == voice_id) {
                v.frame_pos.store(frame_pos, std::sync::atomic::Ordering::Relaxed);
                v.subframe_bits.store(0, std::sync::atomic::Ordering::Relaxed);
            }
        }
        AudioCommand::SetTrim {
            voice_id,
            start_frame,
            end_frame,
            loops_remaining,
            rate,
        } => {
            if let Some(v) = voices.iter().find(|v| v.id == voice_id) {
                v.inner.set_start_frame(start_frame);
                v.inner.set_end_frame_atomic(end_frame);
                // SAFETY: `end_frame` is only mutated on this single RT callback thread.
                unsafe {
                    *v.inner.end_frame.get() = end_frame;
                }
                v.inner
                    .loops_remaining
                    .store(loops_remaining, std::sync::atomic::Ordering::Relaxed);
                if rate.is_finite() && rate > 0.0 {
                    v.inner.set_rate(rate);
                }
            }
        }
        AudioCommand::Devamp { voice_id, stop_at_end } => {
            if let Some(v) = voices.iter().find(|v| v.id == voice_id) {
                let req = if stop_at_end { crate::engine::voice::DEVAMP_STOP } else { crate::engine::voice::DEVAMP_CONTINUE };
                v.inner.devamp_request.store(req, std::sync::atomic::Ordering::Relaxed);
            }
        }
    }
}


/// Open and return the ASIO cpal host.
///
/// Requires the `asio-support` Cargo feature. Returns an error when the
/// feature is absent or no ASIO host is detected at runtime.
fn open_asio_host() -> Result<cpal::Host> {
    #[cfg(all(windows, feature = "asio-support"))]
    {
        let asio = cpal::available_hosts()
            .into_iter()
            .filter(|id| *id != cpal::default_host().id())
            .find_map(|id| cpal::host_from_id(id).ok());
        asio.ok_or_else(|| anyhow!("No ASIO host found. Ensure your ASIO drivers are installed."))
    }
    #[cfg(not(all(windows, feature = "asio-support")))]
    {
        Err(anyhow!(
            "ASIO support is not compiled in. \
             Install the Steinberg ASIO SDK, set CPAL_ASIO_DIR, \
             then build with: pnpm tauri build -- --features asio-support"
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ringbuf::HeapRb;
    use ringbuf::traits::{Producer, Split};

    /// Build a minimal Voice with `n_frames` of silence at the given sample rate.
    fn make_voice(n_frames: usize, channels: u16, sample_rate: u32, rate: f32) -> Arc<Voice> {
        let samples = Arc::new(vec![0.0f32; n_frames * channels as usize]);
        let v = Voice::new(samples, channels, sample_rate, 1.0, 0.0);
        v.inner.set_rate(rate);
        v.set_playing();
        Arc::new(v)
    }

    /// An RT voice-list handle (the ArcSwap the callback reads) holding `voices`.
    fn rt_pool(voices: Vec<Arc<Voice>>) -> Arc<ArcSwap<Vec<Arc<Voice>>>> {
        Arc::new(ArcSwap::from_pointee(voices))
    }

    /// Call fill_buffer for `output_frames` output frames and return the
    /// resulting frame_pos stored in the voice.
    fn run_fill(voice: Arc<Voice>, output_frames: usize, output_sr: u32) -> u64 {
        let pool = rt_pool(vec![Arc::clone(&voice)]);
        let feeds: Arc<Mutex<Vec<InputFeed>>> = Arc::new(Mutex::new(Vec::new()));
        let (_, mut cmd_cons) = HeapRb::<AudioCommand>::new(16).split();
        let (mut status_prod, _) = HeapRb::<AudioStatus>::new(16).split();
        let master  = Arc::new(std::sync::atomic::AtomicU32::new(f32::to_bits(1.0)));
        let period  = Arc::new(std::sync::atomic::AtomicU32::new(output_frames as u32));
        let mut output = vec![0.0f32; output_frames * 2];
        fill_buffer(&mut output, 2, output_sr, &pool, &feeds, &mut cmd_cons, &mut status_prod, &master, &period);
        voice.frame_pos.load(std::sync::atomic::Ordering::Relaxed)
    }

    // The SR ratio (e.g. 44100/48000) is not exactly representable in f64, so
    // frame_pos after N output frames may be off by ±1 source frame.  All
    // assertions below allow a tolerance of 1 frame.
    fn assert_frame_pos(actual: u64, expected: u64, msg: &str) {
        let diff = (actual as i64 - expected as i64).unsigned_abs();
        assert!(diff <= 1, "{msg}: expected {expected} ± 1, got {actual}");
    }

    #[test]
    fn routing_no_device_goes_to_main() {
        // Decision covered by routes_to_main's early return; the pure helper
        // only sees explicitly-requested devices.
        assert!(resolves_to_main_device("dev-a", Some("dev-a"), None));
    }

    #[test]
    fn routing_matching_main_device() {
        assert!(resolves_to_main_device("focusrite", Some("focusrite"), None));
        assert!(!resolves_to_main_device("hdmi-out", Some("focusrite"), None));
    }

    #[test]
    fn routing_matching_system_default() {
        // Main stream on the system default: a patch naming that same device
        // explicitly must not open a duplicate aux stream.
        assert!(resolves_to_main_device("speakers", None, Some("speakers")));
        assert!(!resolves_to_main_device("hdmi-out", None, Some("speakers")));
        // Default device unknown — be conservative and open the aux stream.
        assert!(!resolves_to_main_device("hdmi-out", None, None));
    }

    #[test]
    fn stop_all_command_silences_every_voice() {
        let v1 = make_voice(1000, 2, 48000, 1.0);
        let v2 = make_voice(1000, 2, 48000, 1.0);
        let pool = rt_pool(vec![Arc::clone(&v1), Arc::clone(&v2)]);
        let feeds: Arc<Mutex<Vec<InputFeed>>> = Arc::new(Mutex::new(Vec::new()));
        let (mut cmd_prod, mut cmd_cons) = HeapRb::<AudioCommand>::new(16).split();
        let (mut status_prod, _) = HeapRb::<AudioStatus>::new(16).split();
        let master = Arc::new(std::sync::atomic::AtomicU32::new(f32::to_bits(1.0)));
        let period = Arc::new(std::sync::atomic::AtomicU32::new(64));
        cmd_prod.try_push(AudioCommand::StopAll).unwrap();

        let mut output = vec![0.0f32; 64 * 2];
        fill_buffer(&mut output, 2, 48000, &pool, &feeds, &mut cmd_cons, &mut status_prod, &master, &period);

        for v in [&v1, &v2] {
            assert_eq!(v.voice_state(), VoiceState::Stopped);
        }
    }

    #[test]
    fn sr_ratio_44100_on_48000() {
        // 1 s of 48 kHz output = 48 000 frames → should consume 44 100 source frames.
        let voice = make_voice(220_500, 2, 44_100, 1.0);
        let pos = run_fill(voice, 48_000, 48_000);
        assert_frame_pos(pos, 44_100, "44.1 kHz file on 48 kHz output");
    }

    #[test]
    fn sr_ratio_48000_on_48000() {
        // Same SR: 1 output frame = 1 source frame exactly.
        let voice = make_voice(96_000, 2, 48_000, 1.0);
        let pos = run_fill(voice, 48_000, 48_000);
        assert_frame_pos(pos, 48_000, "48 kHz file on 48 kHz output");
    }

    #[test]
    fn sr_ratio_48000_on_44100() {
        // 1 s of 44.1 kHz output = 44 100 frames → should consume 48 000 source frames.
        let voice = make_voice(96_000, 2, 48_000, 1.0);
        let pos = run_fill(voice, 44_100, 44_100);
        assert_frame_pos(pos, 48_000, "48 kHz file on 44.1 kHz output");
    }

    #[test]
    fn user_rate_2x_on_matching_sr() {
        // rate=2.0 on matching SR: 2 source frames per output frame.
        let voice = make_voice(96_000, 2, 48_000, 2.0);
        let pos = run_fill(voice, 48_000, 48_000);
        assert_frame_pos(pos, 96_000, "rate=2.0 should consume 96 000 frames in 1 s");
    }

    #[test]
    fn sr_ratio_96000_on_48000() {
        // 96 kHz file on 48 kHz output: rate step = 2.0, correct duration.
        // Note: no anti-aliasing filter — content above 24 kHz may alias, but
        // in practice 96 kHz files are already band-limited below 20 kHz.
        let voice = make_voice(192_000, 2, 96_000, 1.0);
        let pos = run_fill(voice, 48_000, 48_000);
        assert_frame_pos(pos, 96_000, "96 kHz file on 48 kHz output: 1 s = 96 000 source frames");
    }

    // ── Live input feed / resampler ────────────────────────────────────────

    /// Build a test feed (no real device) plus its ring producer.
    fn make_feed(in_channels: usize) -> (InputFeed, ringbuf::HeapProd<f32>) {
        let (prod, cons) = HeapRb::<f32>::new(STAGING_FRAMES * in_channels).split();
        let feed = InputFeed {
            id: Uuid::new_v4(),
            device_id: "test".into(),
            in_channels,
            sample_rate: 48_000,
            cons,
            staging: vec![0.0_f32; STAGING_FRAMES * in_channels].into_boxed_slice(),
            write_frame: 0,
            _capture: None,
        };
        (feed, prod)
    }

    #[test]
    fn feed_drain_advances_write_and_interpolates() {
        let (mut feed, mut prod) = make_feed(1);
        for i in 0..4 {
            let _ = prod.try_push(i as f32); // ramp 0,1,2,3
        }
        feed.drain();
        assert_eq!(feed.write_frame, 4);
        assert_eq!(feed.sample(0, 0.0), 0.0);
        assert_eq!(feed.sample(0, 2.0), 2.0);
        assert!((feed.sample(0, 1.5) - 1.5).abs() < 1e-6, "linear interp between frames");
    }

    #[test]
    fn mix_live_unity_ratio_routes_input() {
        let (mut feed, mut prod) = make_feed(2);
        for _ in 0..2000 {
            let _ = prod.try_push(0.5); // L
            let _ = prod.try_push(0.25); // R
        }
        feed.drain();
        let feeds = vec![feed];

        let live = LiveSource::new(feeds[0].id, 0, 1, 48_000);
        let voice = Arc::new(Voice::new_live(live, 48_000, 1.0, 0.0)); // unity gain, center pan
        let (mut status_prod, _) = HeapRb::<AudioStatus>::new(64).split();
        let mut out = vec![0.0_f32; 256 * 2];
        let (mut pl, mut pr) = (0.0_f32, 0.0_f32);
        let period = Arc::new(std::sync::atomic::AtomicU32::new(256));

        mix_live(&mut out, 2, 48_000, &voice, &feeds, &mut status_prod, &mut pl, &mut pr, &period);

        // Center pan → both gains = sqrt(0.5) ≈ 0.707; L = 0.5·0.707 ≈ 0.354.
        assert!(out[0] > 0.34 && out[0] < 0.37, "L sample was {}", out[0]);
        assert!(out[1] > 0.16 && out[1] < 0.19, "R sample was {}", out[1]);

        // in_sr == out_sr, target_lag = 3 × period = 768, read advances 256.
        let read = voice.live.as_ref().unwrap().read_frame();
        let target_lag = 3.0 * 256.0_f64;
        let expected = (feeds[0].write_frame as f64 - target_lag) + 256.0;
        assert!((read - expected).abs() < 5.0, "read {read} vs expected {expected}");
    }

    // ── End-of-file / loop / simultaneous / seek (RT completion logic) ──────

    /// A voice whose PCM is a steady 0.5 tone (non-silent) for contrast tests.
    fn make_tone_voice(n_frames: usize, sr: u32) -> Arc<Voice> {
        let samples = Arc::new(vec![0.5f32; n_frames * 2]);
        let v = Voice::new(samples, 2, sr, 1.0, 0.0);
        v.set_playing();
        Arc::new(v)
    }

    /// Run one 256-frame callback over `pool`; return the (drained) statuses.
    fn run_block(pool: &Arc<ArcSwap<Vec<Arc<Voice>>>>, cmd: Option<AudioCommand>) -> Vec<AudioStatus> {
        use ringbuf::traits::Consumer;
        let feeds: Arc<Mutex<Vec<InputFeed>>> = Arc::new(Mutex::new(Vec::new()));
        let (mut cmd_prod, mut cmd_cons) = HeapRb::<AudioCommand>::new(16).split();
        if let Some(c) = cmd {
            cmd_prod.try_push(c).unwrap();
        }
        let (mut status_prod, mut status_cons) = HeapRb::<AudioStatus>::new(64).split();
        let master = Arc::new(std::sync::atomic::AtomicU32::new(f32::to_bits(1.0)));
        let period = Arc::new(std::sync::atomic::AtomicU32::new(256));
        let mut out = vec![0.0f32; 256 * 2];
        fill_buffer(&mut out, 2, 48_000, pool, &feeds, &mut cmd_cons, &mut status_prod, &master, &period);
        let mut statuses = Vec::new();
        while let Some(s) = status_cons.try_pop() {
            statuses.push(s);
        }
        statuses
    }

    #[test]
    fn eof_stops_voice_and_emits_completed() {
        // 100 source frames, 256-frame block at matched SR → runs past the end.
        let voice = make_voice(100, 2, 48_000, 1.0);
        let id = voice.id;
        let pool = rt_pool(vec![Arc::clone(&voice)]);
        let statuses = run_block(&pool, None);

        assert_eq!(voice.voice_state(), VoiceState::Stopped, "voice must stop at EOF");
        assert!(
            statuses.iter().any(|s| matches!(s, AudioStatus::Completed { voice_id } if *voice_id == id)),
            "EOF must emit exactly one Completed for the voice"
        );
    }

    #[test]
    fn trimmed_loop_wraps_to_start_frame_and_stops_at_end_frame() {
        // 1,000-frame voice trimmed to [200..400) with loop_count = 2 (3 passes of 200 frames = 600 frames).
        let voice = make_voice(1_000, 2, 48_000, 1.0);
        let id = voice.id;
        voice.inner.set_start_frame(200);
        voice.inner.set_end_frame_atomic(Some(400));
        unsafe { *voice.inner.end_frame.get() = Some(400) };
        voice.frame_pos.store(200, std::sync::atomic::Ordering::Relaxed);
        voice.inner.loops_remaining.store(2, std::sync::atomic::Ordering::Relaxed);
        let pool = rt_pool(vec![Arc::clone(&voice)]);

        // Block 1 (256 frames): plays [200..400) (200 frames), wraps to 200 ( NOT 0! ),
        // and plays 56 more frames -> lands at 256.
        let statuses1 = run_block(&pool, None);
        assert!(statuses1.iter().all(|s| !matches!(s, AudioStatus::Completed { .. })));
        assert_eq!(voice.inner.loops_remaining.load(std::sync::atomic::Ordering::Relaxed), 1);
        assert_eq!(voice.inner.loops_completed.load(std::sync::atomic::Ordering::Relaxed), 1);
        assert_eq!(voice.current_frame(), 256, "loop must wrap to start_frame=200, not 0");

        // Block 2 (256 frames): plays [256..400) (144 frames), wraps to 200 (loops_remaining -> 0),
        // and plays 112 more frames -> lands at 312.
        let statuses2 = run_block(&pool, None);
        assert!(statuses2.iter().all(|s| !matches!(s, AudioStatus::Completed { .. })));
        assert_eq!(voice.inner.loops_remaining.load(std::sync::atomic::Ordering::Relaxed), 0);
        assert_eq!(voice.inner.loops_completed.load(std::sync::atomic::Ordering::Relaxed), 2);
        assert_eq!(voice.current_frame(), 312);

        // Block 3 (256 frames): plays [312..400) (88 frames), hits end_frame=400 with loops_remaining=0 -> stops!
        let statuses3 = run_block(&pool, None);
        assert_eq!(voice.voice_state(), VoiceState::Stopped);
        assert_eq!(voice.current_frame(), 400);
        assert!(
            statuses3.iter().any(|s| matches!(s, AudioStatus::Completed { voice_id } if *voice_id == id)),
            "must emit Completed after final trimmed loop pass"
        );
    }

    #[test]
    fn voice_timing_and_live_set_trim_reflect_trimmed_countdown() {
        let (engine, mut sink) = AudioEngine::new_offline(48_000, 2, Some("main"));
        // 60s file @ 48 kHz = 2,880,000 frames; trimmed to [10s..25s) = [480,000..1,200,000) with 1 loop (2 passes = 30s).
        let samples = Arc::new(vec![0.25f32; 2_880_000 * 2]);
        let voice = Voice::new(samples, 2, 48_000, 1.0, 0.0);
        voice.inner.set_start_frame(480_000);
        voice.inner.set_end_frame_atomic(Some(1_200_000));
        unsafe { *voice.inner.end_frame.get() = Some(1_200_000) };
        voice.frame_pos.store(480_000, std::sync::atomic::Ordering::Relaxed);
        voice.inner.loops_remaining.store(1, std::sync::atomic::Ordering::Relaxed);

        let vid = engine.play_voice(voice).unwrap();
        let snap0 = engine.voice_timing(vid).unwrap();
        assert_eq!(snap0.media_pos_ms, 10_000);
        assert_eq!(snap0.pass_duration_ms, 15_000);
        assert_eq!(snap0.pass_remaining_ms, 15_000);
        assert_eq!(snap0.remaining_ms, Some(30_000));

        // Advance 5 seconds (240,000 frames).
        let _ = sink.render_frames(240_000);
        let snap1 = engine.voice_timing(vid).unwrap();
        assert_eq!(snap1.media_pos_ms, 15_000);
        assert_eq!(snap1.clip_elapsed_ms, 5_000);
        assert_eq!(snap1.pass_remaining_ms, 10_000);
        assert_eq!(snap1.remaining_ms, Some(25_000));

        // Live-update trim via SetTrim to [10s..20s) with 0 loops remaining.
        engine.set_voice_trim(vid, 480_000, Some(960_000), 0, 1.0).unwrap();
        let _ = sink.render_frames(48); // process SetTrim command
        let snap2 = engine.voice_timing(vid).unwrap();
        assert_eq!(snap2.pass_duration_ms, 10_000);
        assert!((snap2.remaining_ms.unwrap() as i64 - 5_000).abs() <= 2);
    }

    /// Install a slice program on a not-yet-running voice (test-side stand-in
    /// for the AudioCue GO path).
    fn set_slices(voice: &Arc<Voice>, segs: &[(u64, u64, u32)]) {
        use crate::engine::voice::{SliceProgram, SliceSegment};
        let program = SliceProgram::new(
            segs.iter()
                .map(|&(s, e, c)| SliceSegment { start_frame: s, end_frame: e, play_count: c })
                .collect(),
        )
        .expect("non-empty slice program");
        // SAFETY: the voice has not been submitted to the RT pool yet.
        unsafe { *voice.inner.slices.get() = Some(program) };
        voice.frame_pos.store(segs[0].0, std::sync::atomic::Ordering::Relaxed);
    }

    #[test]
    fn sliced_voice_vamps_on_infinite_segment() {
        // 300 frames, slices: [0,100)×1 → [100,200)×∞ → [200,300)×1.
        let voice = make_voice(300, 2, 48_000, 1.0);
        set_slices(&voice, &[(0, 100, 1), (100, 200, u32::MAX), (200, 300, 1)]);
        let pool = rt_pool(vec![Arc::clone(&voice)]);
        let statuses = run_block(&pool, None);

        assert_eq!(voice.voice_state(), VoiceState::Playing, "vamp must keep playing");
        assert!(
            !statuses.iter().any(|s| matches!(s, AudioStatus::Completed { .. })),
            "vamping must not complete"
        );
        let pos = voice.frame_pos.load(std::sync::atomic::Ordering::Relaxed);
        assert!((100..200).contains(&pos), "position must stay inside the vamp, got {pos}");
    }

    #[test]
    fn devamp_continue_releases_the_vamp_and_plays_through() {
        let voice = make_voice(300, 2, 48_000, 1.0);
        set_slices(&voice, &[(100, 200, u32::MAX), (200, 300, 1)]);
        let id = voice.id;
        let pool = rt_pool(vec![Arc::clone(&voice)]);

        // Block 1: establish the vamp.
        run_block(&pool, None);
        assert_eq!(voice.voice_state(), VoiceState::Playing);

        // Block 2: devamp → finish the pass, play the last slice, complete.
        let statuses = run_block(&pool, Some(AudioCommand::Devamp { voice_id: id, stop_at_end: false }));
        assert_eq!(voice.voice_state(), VoiceState::Stopped, "must play through to the end");
        assert!(
            statuses.iter().any(|s| matches!(s, AudioStatus::Completed { voice_id } if *voice_id == id)),
            "devamped voice must complete at file end"
        );
    }

    #[test]
    fn devamp_stop_ends_at_the_slice_boundary() {
        let voice = make_voice(300, 2, 48_000, 1.0);
        set_slices(&voice, &[(100, 200, u32::MAX), (200, 300, 1)]);
        let id = voice.id;
        let pool = rt_pool(vec![Arc::clone(&voice)]);
        run_block(&pool, None);

        let statuses = run_block(&pool, Some(AudioCommand::Devamp { voice_id: id, stop_at_end: true }));
        assert_eq!(voice.voice_state(), VoiceState::Stopped, "stop-at-end must stop the voice");
        assert!(
            statuses.iter().any(|s| matches!(s, AudioStatus::Completed { voice_id } if *voice_id == id)),
            "stop-at-end must emit Completed"
        );
        let pos = voice.frame_pos.load(std::sync::atomic::Ordering::Relaxed);
        assert!(pos <= 200, "must not play past the slice boundary, got {pos}");
    }

    #[test]
    fn sliced_finite_counts_replay_then_advance() {
        // [0,100)×2 → [100,200)×1: one 256-frame block plays 100+100 frames of
        // segment 0, then enters segment 1 (~56 frames in).
        let voice = make_voice(300, 2, 48_000, 1.0);
        set_slices(&voice, &[(0, 100, 2), (100, 200, 1)]);
        let pool = rt_pool(vec![Arc::clone(&voice)]);
        let statuses = run_block(&pool, None);

        assert_eq!(voice.voice_state(), VoiceState::Playing);
        assert!(!statuses.iter().any(|s| matches!(s, AudioStatus::Completed { .. })));
        let pos = voice.frame_pos.load(std::sync::atomic::Ordering::Relaxed);
        assert!((100..200).contains(&pos), "expected ~156 inside segment 1, got {pos}");
    }

    #[test]
    fn finite_loop_wraps_and_decrements_without_stopping() {
        // 200 frames, loop once (loops_remaining=1); 256-frame block wraps once
        // (dec to 0) then keeps playing from the top — must NOT stop yet.
        let voice = make_voice(200, 2, 48_000, 1.0);
        voice.inner.loops_remaining.store(1, std::sync::atomic::Ordering::Relaxed);
        let pool = rt_pool(vec![Arc::clone(&voice)]);
        let statuses = run_block(&pool, None);

        assert_eq!(
            voice.inner.loops_remaining.load(std::sync::atomic::Ordering::Relaxed),
            0,
            "one wrap must decrement the finite loop counter"
        );
        assert_eq!(voice.voice_state(), VoiceState::Playing, "still playing mid-loop");
        assert!(
            !statuses.iter().any(|s| matches!(s, AudioStatus::Completed { .. })),
            "a wrap must not emit Completed"
        );
        let pos = voice.frame_pos.load(std::sync::atomic::Ordering::Relaxed);
        assert!(pos < 100, "after wrapping 200-frame file within 256 frames, pos≈56, got {pos}");
    }

    #[test]
    fn infinite_loop_never_completes() {
        // loops_remaining = u32::MAX; play 4000 frames (20× past a 200-frame file).
        let voice = make_voice(200, 2, 48_000, 1.0);
        voice.inner.loops_remaining.store(u32::MAX, std::sync::atomic::Ordering::Relaxed);
        let pool = rt_pool(vec![Arc::clone(&voice)]);
        for _ in 0..16 {
            let statuses = run_block(&pool, None);
            assert!(
                !statuses.iter().any(|s| matches!(s, AudioStatus::Completed { .. })),
                "infinite loop must never emit Completed"
            );
        }
        assert_eq!(
            voice.inner.loops_remaining.load(std::sync::atomic::Ordering::Relaxed),
            u32::MAX,
            "infinite loop counter must not decrement"
        );
        assert_eq!(voice.voice_state(), VoiceState::Playing);
    }

    #[test]
    fn simultaneous_voices_all_advance() {
        let v1 = make_voice(100_000, 2, 48_000, 1.0);
        let v2 = make_voice(100_000, 2, 48_000, 1.0);
        let pool = rt_pool(vec![Arc::clone(&v1), Arc::clone(&v2)]);
        run_block(&pool, None);
        for v in [&v1, &v2] {
            let pos = v.frame_pos.load(std::sync::atomic::Ordering::Relaxed);
            assert!((pos as i64 - 256).abs() <= 1, "each simultaneous voice advances ~256, got {pos}");
        }
    }

    #[test]
    fn seek_command_repositions_before_mixing() {
        // Seek is applied before the voice loop, so pos = seek_target + block.
        let voice = make_voice(100_000, 2, 48_000, 1.0);
        let id = voice.id;
        let pool = rt_pool(vec![Arc::clone(&voice)]);
        run_block(&pool, Some(AudioCommand::Seek { voice_id: id, frame_pos: 5_000 }));
        let pos = voice.frame_pos.load(std::sync::atomic::Ordering::Relaxed);
        assert!((pos as i64 - 5_256).abs() <= 1, "seek(5000)+256 frames → ~5256, got {pos}");
    }

    #[test]
    fn voice_pool_publishes_snapshots_and_bounds_retention() {
        // FINDING A1 (fixed): the RT callback reads a wait-free ArcSwap snapshot
        // instead of try_lock'ing the pool.  A publish is immediately visible to
        // the RT handle, and the keep-alive ring stays bounded so retired
        // generations are dropped on the non-RT side (never the RT thread).
        let pool = VoicePool::new();
        assert!(pool.rt.load().is_empty());

        assert!(pool.push(make_tone_voice(1000, 48_000)).is_ok(), "push");
        assert_eq!(pool.rt.load().len(), 1, "a published voice is visible to the RT handle");

        // Several publishes; the retained ring never exceeds its cap.
        for _ in 0..10 {
            assert!(pool.push(make_tone_voice(1000, 48_000)).is_ok(), "push");
        }
        assert!(pool.retained.lock().unwrap().len() <= VOICE_POOL_RETAIN);

        pool.retain(|_| false);
        assert!(pool.rt.load().is_empty(), "retain(none) republishes an empty snapshot");
    }

    #[test]
    fn callback_mixes_the_published_snapshot_with_no_lock() {
        // Replaces the old A1 proof: there is no longer a lock the callback can be
        // starved on, so a freshly published tone always reaches the output —
        // the "block of silence on contention" failure mode is gone.
        let pool = VoicePool::new();
        assert!(pool.push(make_tone_voice(100_000, 48_000)).is_ok(), "push");

        let feeds: Arc<Mutex<Vec<InputFeed>>> = Arc::new(Mutex::new(Vec::new()));
        let (_p, mut cmd_cons) = HeapRb::<AudioCommand>::new(16).split();
        let (mut status_prod, _sc) = HeapRb::<AudioStatus>::new(16).split();
        let master = Arc::new(std::sync::atomic::AtomicU32::new(f32::to_bits(1.0)));
        let period = Arc::new(std::sync::atomic::AtomicU32::new(256));
        let mut out = vec![0.0f32; 256 * 2];
        fill_buffer(&mut out, 2, 48_000, &pool.rt, &feeds, &mut cmd_cons, &mut status_prod, &master, &period);
        assert!(out.iter().any(|s| s.abs() > 0.1), "the published tone must reach the output");
    }

    // ── Silent mode (no audio device at all) ─────────────────────────────────

    #[test]
    fn silent_engine_reports_a_failed_stream() {
        let engine = AudioEngine::new_silent(&MachineAudioConfig::default());

        let health = engine.audio_health();
        assert!(health.failed, "silent mode must report the fault immediately");
        assert!(!health.in_fallback, "there was no device to fall back from");
        assert_eq!(engine.callback_count(), 0, "no callback can fire without a stream");
    }

    #[test]
    fn silent_engine_keeps_a_usable_format() {
        // The rest of the app (decode, resampling, patch routing) reads these;
        // they must be sane defaults rather than zeroes.
        let engine = AudioEngine::new_silent(&MachineAudioConfig::default());
        assert_eq!(engine.sample_rate(), 48_000);
        assert_eq!(engine.output_channels(), 2);
    }

    #[test]
    fn silent_engine_preserves_the_operator_device_choice() {
        // `desired_config` drives the watchdog banner and the manual restore —
        // starting silent must not silently rewrite the operator's selection.
        let config = MachineAudioConfig {
            device_id: Some("Focusrite Scarlett".into()),
            ..MachineAudioConfig::default()
        };
        let engine = AudioEngine::new_silent(&config);
        assert_eq!(
            engine.audio_health().desired_device.as_deref(),
            Some("Focusrite Scarlett"),
        );
    }

    static TEST_HEALTH_MTX: std::sync::Mutex<()> = std::sync::Mutex::new(());

    fn clear_test_health_keys() {
        for alert in crate::health::snapshot() {
            if alert.key.starts_with("output-patch-") || alert.key.starts_with("aux-device:") {
                crate::health::clear(&alert.key);
            }
        }
    }

    #[test]
    fn multi_callback_fractional_phase_accumulates_without_drift() {
        // 3000 x 64-frame blocks = 192,000 output frames (4.0 s at 48 kHz).
        // 44.1 kHz source on 48 kHz output must consume ~176,400 frames;
        // before the fix, per-block truncation lost 0.8 frames/block = 2,400 frames!
        let voice = make_voice(300_000, 2, 44_100, 1.0);
        let pool = rt_pool(vec![Arc::clone(&voice)]);
        let feeds: Arc<Mutex<Vec<InputFeed>>> = Arc::new(Mutex::new(Vec::new()));
        let (mut cmd_prod, mut cmd_cons) = HeapRb::<AudioCommand>::new(16).split();
        let (mut status_prod, _) = HeapRb::<AudioStatus>::new(16).split();
        let master = Arc::new(std::sync::atomic::AtomicU32::new(f32::to_bits(1.0)));
        let period = Arc::new(std::sync::atomic::AtomicU32::new(64));
        let mut out = vec![0.0f32; 64 * 2];

        for _ in 0..3_000 {
            fill_buffer(&mut out, 2, 48_000, &pool, &feeds, &mut cmd_cons, &mut status_prod, &master, &period);
        }
        assert_frame_pos(
            voice.current_frame(),
            176_400,
            "3000 x 64-frame callbacks (44.1k -> 48k)",
        );

        // Non-power-of-two user rate (0.75) across 1,000 x 51-frame blocks = 51,000 * 0.75 = 38,250.
        let v_rate = make_voice(100_000, 2, 48_000, 0.75);
        let pool_rate = rt_pool(vec![Arc::clone(&v_rate)]);
        let mut out_51 = vec![0.0f32; 51 * 2];
        for _ in 0..1_000 {
            fill_buffer(&mut out_51, 2, 48_000, &pool_rate, &feeds, &mut cmd_cons, &mut status_prod, &master, &period);
        }
        assert_frame_pos(
            v_rate.current_frame(),
            38_250,
            "1000 x 51-frame callbacks at rate=0.75",
        );

        // Seek must clear sub-frame remainder cleanly.
        cmd_prod
            .try_push(AudioCommand::Seek {
                voice_id: v_rate.id,
                frame_pos: 1_000,
            })
            .unwrap();
        fill_buffer(&mut out_51, 2, 48_000, &pool_rate, &feeds, &mut cmd_cons, &mut status_prod, &master, &period);
        // 1000 + 51 * 0.75 = 1038.25
        assert_frame_pos(v_rate.current_frame(), 1_038, "seek resets subframe phase");
        assert!(
            (v_rate.fractional_frame() - 1_038.25).abs() < 1e-3,
            "fractional remainder after seek+51*0.75: {}",
            v_rate.fractional_frame()
        );
    }

    #[test]
    fn pause_voice_broadcasts_to_aux_stream_and_freezes_playback() {
        let (engine, mut main_sink) = AudioEngine::new_offline(48_000, 2, Some("dev-main"));
        let mut aux_sink = engine.attach_offline_aux("dev-aux", 48_000, 2);

        let v_main = make_tone_voice(48_000, 48_000);
        let vid_main = engine.play_voice_routed(
            Arc::try_unwrap(v_main).ok().expect("sole ref"),
            Some("dev-main"),
        ).unwrap();

        let v_aux = make_tone_voice(48_000, 48_000);
        let vid_aux = engine.play_voice_routed(
            Arc::try_unwrap(v_aux).ok().expect("sole ref"),
            Some("dev-aux"),
        ).unwrap();

        let out_m1 = main_sink.render_frames(128);
        let out_a1 = aux_sink.render_frames(128);
        assert!(out_m1.iter().any(|s| s.abs() > 0.1));
        assert!(out_a1.iter().any(|s| s.abs() > 0.1));

        // Pause aux voice: aux must become silent and freeze frame_pos; main keeps playing.
        engine.pause_voice(vid_aux).unwrap();
        let out_m2 = main_sink.render_frames(128);
        let out_a2 = aux_sink.render_frames(128);
        assert!(out_m2.iter().any(|s| s.abs() > 0.1), "main must remain audible");
        assert!(out_a2.iter().all(|s| *s == 0.0), "paused aux stream must output silence");
        assert_eq!(engine.voice_state(vid_aux), Some(VoiceState::Paused));
        let frozen = engine.voice_frame_pos(vid_aux).unwrap();

        let out_a3 = aux_sink.render_frames(128);
        assert!(out_a3.iter().all(|s| *s == 0.0));
        assert_eq!(engine.voice_frame_pos(vid_aux), Some(frozen));
        assert_eq!(engine.voice_state(vid_main), Some(VoiceState::Playing));

        // Resume aux voice: audio resumes cleanly.
        engine.resume_voice(vid_aux).unwrap();
        let out_a4 = aux_sink.render_frames(128);
        assert!(out_a4.iter().any(|s| s.abs() > 0.1), "resumed aux must play again");
        assert_eq!(engine.voice_state(vid_aux), Some(VoiceState::Playing));
        assert!(engine.voice_frame_pos(vid_aux).unwrap() > frozen);
    }

    #[test]
    fn matrix_channel_bounds_and_scoped_alert_retention() {
        let _guard = TEST_HEALTH_MTX.lock().unwrap_or_else(|p| p.into_inner());
        clear_test_health_keys();

        let (engine, _main_sink) = AudioEngine::new_offline(48_000, 2, Some("dev-main"));
        let _aux = engine.attach_offline_aux("dev-aux", 48_000, 8);

        let patch_a = Uuid::new_v4();
        let patch_b = Uuid::new_v4();

        // 1. Voice with out_l=0, out_r=1 and a LevelMatrix routing to ch 5 on 2-ch main -> alert!
        let mut v_a = Voice::new(Arc::new(vec![0.5f32; 1024 * 2]), 2, 48_000, 1.0, 0.0);
        v_a.patched = true;
        v_a.patch_id = Some(patch_a);
        let mut mat_oob = vec![vec![0.0_f32; 8]; 2];
        mat_oob[0][5] = 1.0;
        unsafe {
            *v_a.inner.level_matrix.get() = crate::engine::voice::LevelMatrix::new(&mat_oob);
        }
        let vid_a = engine.play_voice_routed(v_a, Some("dev-main")).unwrap();
        let key_a_matrix = patch_channel_alert_key(Some(patch_a), true);
        assert!(
            crate::health::snapshot().iter().any(|a| a.key == key_a_matrix),
            "matrix ch 5 on 2ch device must raise {key_a_matrix}"
        );

        // 2. Healthy cue on Patch B (aux 8ch) must NOT clobber Patch A's matrix alert.
        let mut v_b = Voice::new(Arc::new(vec![0.5f32; 1024 * 2]), 2, 48_000, 1.0, 0.0);
        v_b.patched = true;
        v_b.patch_id = Some(patch_b);
        v_b.out_l = 0;
        v_b.out_r = 1;
        engine.play_voice_routed(v_b, Some("dev-aux")).unwrap();
        assert!(
            crate::health::snapshot().iter().any(|a| a.key == key_a_matrix),
            "healthy sibling cue must not clear {key_a_matrix}"
        );

        // 3. Healthy cue on SAME Patch A while broken voice is still active must keep alert.
        let mut v_a_healthy = Voice::new(Arc::new(vec![0.5f32; 1024 * 2]), 2, 48_000, 1.0, 0.0);
        v_a_healthy.patched = true;
        v_a_healthy.patch_id = Some(patch_a);
        unsafe {
            *v_a_healthy.inner.level_matrix.get() = Some(crate::engine::voice::LevelMatrix::silent());
        }
        engine.play_voice_routed(v_a_healthy, Some("dev-main")).unwrap();
        assert!(
            crate::health::snapshot().iter().any(|a| a.key == key_a_matrix),
            "alert must stay while broken sibling voice {vid_a} is active"
        );

        // 4. Silent matrix (width == 0) with out_l=6, out_r=7 must NOT raise alert when no broken sibling exists.
        if let Some(v) = engine.voices.with(|p| p.iter().find(|v| v.id == vid_a).cloned()).flatten() {
            v.set_stopped();
        }
        engine.gc_voices();
        let mut v_silent = Voice::new(Arc::new(vec![0.5f32; 1024 * 2]), 2, 48_000, 1.0, 0.0);
        v_silent.patched = true;
        v_silent.patch_id = Some(patch_a);
        v_silent.out_l = 6;
        v_silent.out_r = 7;
        unsafe {
            *v_silent.inner.level_matrix.get() = Some(crate::engine::voice::LevelMatrix::silent());
        }
        engine.play_voice_routed(v_silent, Some("dev-main")).unwrap();
        assert!(
            !crate::health::snapshot().iter().any(|a| a.key == key_a_matrix),
            "silent matrix with no active broken sibling must clear {key_a_matrix}"
        );

        clear_test_health_keys();
    }

    #[test]
    fn select_buffer_size_guards_zero_for_wasapi_exclusive() {
        use crate::preferences::AudioBackend;
        assert!(matches!(
            select_buffer_size(AudioBackend::WasapiExclusive, 0),
            cpal::BufferSize::Default
        ));
        assert!(matches!(
            select_buffer_size(AudioBackend::WasapiExclusive, 128),
            cpal::BufferSize::Fixed(128)
        ));
        assert!(matches!(
            select_buffer_size(AudioBackend::WasapiShared, 128),
            cpal::BufferSize::Default
        ));
    }

    #[test]
    fn reconcile_and_check_aux_streams_preserve_active_and_handle_disconnect() {
        let _guard = TEST_HEALTH_MTX.lock().unwrap_or_else(|p| p.into_inner());
        clear_test_health_keys();

        let (engine, mut main_sink) = AudioEngine::new_offline(48_000, 2, Some("dev-main"));
        let mut aux1 = engine.attach_offline_aux("dev-1", 48_000, 2);
        let mut aux2 = engine.attach_offline_aux("dev-2", 48_000, 2);

        let v1 = Voice::new(Arc::new(vec![0.4f32; 2048 * 2]), 2, 48_000, 1.0, 0.0);
        let vid1 = engine.play_voice_routed(v1, Some("dev-1")).unwrap();
        let v2 = Voice::new(Arc::new(vec![0.6f32; 2048 * 2]), 2, 48_000, 1.0, 0.0);
        let vid2 = engine.play_voice_routed(v2, Some("dev-2")).unwrap();

        assert!(aux1.render_frames(64).iter().any(|s| s.abs() > 0.1));
        assert!(aux2.render_frames(64).iter().any(|s| s.abs() > 0.1));

        // Retire dev-1 while active voice is playing; keep dev-2 active.
        engine.reconcile_aux_streams(&["dev-2".to_string()]);
        assert_eq!(engine.aux_stream_retired("dev-1"), Some(true));
        assert_eq!(engine.aux_stream_retired("dev-2"), Some(false));
        assert_eq!(engine.voice_state(vid1), Some(VoiceState::Playing));
        assert_eq!(engine.voice_state(vid2), Some(VoiceState::Playing));

        // Simulate disconnect on dev-2 mid-playback; check_aux_streams must detect it
        // even with active voice inside and fall the voice back to main.
        aux2.mark_failed();
        let updates = engine.check_aux_streams();
        assert_eq!(updates.len(), 1);
        assert!(matches!(
            &updates[0],
            AuxHealthUpdate::Lost { device_id, voices_fell_back: 1, .. } if device_id == "dev-2"
        ));
        assert!(
            main_sink.render_frames(64).iter().any(|s| s.abs() > 0.1),
            "surviving voice from failed aux must play on main"
        );

        // Once vid1 stops, gc_voices reaps retired dev-1.
        engine.stop_voice(vid1, 0, FadeCurve::Linear).unwrap();
        aux1.render_frames(64);
        engine.gc_voices();
        assert!(!engine.active_aux_devices().contains(&"dev-1".to_string()));

        clear_test_health_keys();
    }

    #[test]
    fn set_voice_crosspoint_tracks_mask_and_clears_oob_when_reset_to_zero() {
        let _guard = TEST_HEALTH_MTX.lock().unwrap_or_else(|p| p.into_inner());
        clear_test_health_keys();

        let (engine, mut main_sink) = AudioEngine::new_offline(48_000, 2, Some("dev-main"));
        let patch_id = Uuid::new_v4();
        let mut v = Voice::new(Arc::new(vec![0.5f32; 2048 * 2]), 2, 48_000, 1.0, 0.0);
        v.patched = true;
        v.patch_id = Some(patch_id);
        let vid = engine.play_voice_routed(v, Some("dev-main")).unwrap();
        main_sink.render_frames(32);

        let mat_key = patch_channel_alert_key(Some(patch_id), true);
        assert!(!crate::health::snapshot().iter().any(|a| a.key == mat_key));

        // Route two out-of-bounds crosspoints: ch 5 and ch 4 on a 2ch sink.
        engine.set_voice_crosspoint(vid, 0, 5, 1.0).unwrap();
        engine.set_voice_crosspoint(vid, 1, 4, 1.0).unwrap();
        assert!(crate::health::snapshot().iter().any(|a| a.key == mat_key));

        // Zeroing ch 5 must retain alert because ch 4 is still active & OOB.
        engine.set_voice_crosspoint(vid, 0, 5, 0.0).unwrap();
        assert!(
            crate::health::snapshot().iter().any(|a| a.key == mat_key),
            "alert must remain while crosspoint (1, 4) is still OOB"
        );

        // Zeroing ch 4 leaves zero OOB crosspoints and must clear the alert.
        engine.set_voice_crosspoint(vid, 1, 4, 0.0).unwrap();
        assert!(
            !crate::health::snapshot().iter().any(|a| a.key == mat_key),
            "resetting last OOB crosspoint to 0.0 must clear {mat_key}"
        );
        let oob = engine
            .with_voice(vid, |v| v.out_of_bounds.load(std::sync::atomic::Ordering::Relaxed))
            .unwrap();
        assert!(!oob);

        clear_test_health_keys();
    }

    #[test]
    fn set_voice_crosspoint_pan_oob_to_healthy_clears_patch_alert_and_resets_oob() {
        let _guard = TEST_HEALTH_MTX.lock().unwrap_or_else(|p| p.into_inner());
        clear_test_health_keys();

        let (engine, mut main_sink) = AudioEngine::new_offline(48_000, 2, Some("dev-main"));
        let patch_id = Uuid::new_v4();

        // Start in pan mode with out_r = 5 on 2ch main -> raises patch alert & out_of_bounds=true.
        let mut v1 = Voice::new(Arc::new(vec![0.5f32; 4096 * 2]), 2, 48_000, 1.0, 0.0);
        v1.patched = true;
        v1.patch_id = Some(patch_id);
        v1.out_l = 0;
        v1.out_r = 5;
        let vid1 = engine.play_voice_routed(v1, Some("dev-main")).unwrap();

        let patch_key = patch_channel_alert_key(Some(patch_id), false);
        let mat_key = patch_channel_alert_key(Some(patch_id), true);
        assert!(crate::health::snapshot().iter().any(|a| a.key == patch_key));

        // Switch v1 into matrix mode with healthy ch 1 -> must clear patch alert & reset out_of_bounds.
        engine.set_voice_crosspoint(vid1, 0, 1, 1.0).unwrap();
        assert!(
            !crate::health::snapshot().iter().any(|a| a.key == patch_key),
            "transitioning from pan OOB to healthy matrix crosspoint must clear {patch_key}"
        );
        let (uses_mat, oob) = engine
            .with_voice(vid1, |v| {
                (
                    v.uses_matrix.load(std::sync::atomic::Ordering::Relaxed),
                    v.out_of_bounds.load(std::sync::atomic::Ordering::Relaxed),
                )
            })
            .unwrap();
        assert!(uses_mat);
        assert!(!oob, "out_of_bounds must reset on healthy pan->crosspoint transition");

        // Verify v1 does not poison subsequent matrix sibling checks.
        let mut v_sib = Voice::new(Arc::new(vec![0.5f32; 4096 * 2]), 2, 48_000, 1.0, 0.0);
        v_sib.patched = true;
        v_sib.patch_id = Some(patch_id);
        let mut mat_oob = vec![vec![0.0_f32; 8]; 2];
        mat_oob[0][5] = 1.0;
        unsafe {
            *v_sib.inner.level_matrix.get() = crate::engine::voice::LevelMatrix::new(&mat_oob);
        }
        let vid_sib = engine.play_voice_routed(v_sib, Some("dev-main")).unwrap();
        assert!(crate::health::snapshot().iter().any(|a| a.key == mat_key));

        engine.stop_voice(vid_sib, 0, FadeCurve::Linear).unwrap();
        main_sink.render_frames(64);
        engine.gc_voices();

        let mut v_ok = Voice::new(Arc::new(vec![0.5f32; 4096 * 2]), 2, 48_000, 1.0, 0.0);
        v_ok.patched = true;
        v_ok.patch_id = Some(patch_id);
        unsafe {
            *v_ok.inner.level_matrix.get() = Some(crate::engine::voice::LevelMatrix::silent());
        }
        engine.play_voice_routed(v_ok, Some("dev-main")).unwrap();
        assert!(
            !crate::health::snapshot().iter().any(|a| a.key == mat_key),
            "healthy matrix cue must clear {mat_key} without poisoning from v1"
        );

        clear_test_health_keys();
    }

    #[test]
    fn set_voice_crosspoint_out_of_range_ignored_without_bogus_alert() {
        let _guard = TEST_HEALTH_MTX.lock().unwrap_or_else(|p| p.into_inner());
        clear_test_health_keys();

        let (engine, mut main_sink) = AudioEngine::new_offline(48_000, 2, Some("dev-main"));
        let patch_id = Uuid::new_v4();
        let mut v = Voice::new(Arc::new(vec![0.5f32; 4096 * 2]), 2, 48_000, 1.0, 0.0);
        v.patched = true;
        v.patch_id = Some(patch_id);
        let vid = engine.play_voice_routed(v, Some("dev-main")).unwrap();

        // output >= MATRIX_OUTPUTS (16) and input >= MATRIX_INPUTS (2) must be no-ops.
        engine.set_voice_crosspoint(vid, 0, 16, 1.0).unwrap();
        engine.set_voice_crosspoint(vid, 2, 0, 1.0).unwrap();

        assert!(
            !crate::health::snapshot()
                .iter()
                .any(|a| a.key.starts_with("output-patch-channels:")),
            "out-of-range crosspoint indices must not raise bogus channel alerts"
        );
        let (uses_mat, oob) = engine
            .with_voice(vid, |v| {
                (
                    v.uses_matrix.load(std::sync::atomic::Ordering::Relaxed),
                    v.out_of_bounds.load(std::sync::atomic::Ordering::Relaxed),
                )
            })
            .unwrap();
        assert!(!uses_mat);
        assert!(!oob);

        // Pan-mode playback must continue unaffected.
        let pcm = main_sink.render_frames(64);
        assert!(pcm.iter().any(|s| s.abs() > 0.1));

        clear_test_health_keys();
    }

    #[test]
    fn set_voice_level_matrix_some_clears_pan_alert_and_avoids_ring_saturation() {
        let _guard = TEST_HEALTH_MTX.lock().unwrap_or_else(|p| p.into_inner());
        clear_test_health_keys();

        let (engine, mut main_sink) = AudioEngine::new_offline(48_000, 2, Some("dev-main"));
        let patch_id = Uuid::new_v4();
        let mut v = Voice::new(Arc::new(vec![0.5f32; 4096 * 2]), 2, 48_000, 1.0, 0.0);
        v.patched = true;
        v.patch_id = Some(patch_id);
        v.out_l = 0;
        v.out_r = 5;
        let vid = engine.play_voice_routed(v, Some("dev-main")).unwrap();

        let patch_key = patch_channel_alert_key(Some(patch_id), false);
        assert!(crate::health::snapshot().iter().any(|a| a.key == patch_key));

        // Route input 0 -> output 1 only (ch 0 stays silent).
        let healthy = crate::engine::voice::LevelMatrix::new(&[
            vec![0.0, 1.0],
            vec![0.0, 0.0],
        ])
        .unwrap();

        // 30 consecutive calls without draining the ring must all succeed (1 command/call).
        for _ in 0..30 {
            engine.set_voice_level_matrix(vid, Some(&healthy)).unwrap();
        }
        assert!(
            !crate::health::snapshot().iter().any(|a| a.key == patch_key),
            "pan->matrix via set_voice_level_matrix(Some) must clear {patch_key}"
        );
        let (uses_mat, oob) = engine
            .with_voice(vid, |v| {
                (
                    v.uses_matrix.load(std::sync::atomic::Ordering::Relaxed),
                    v.out_of_bounds.load(std::sync::atomic::Ordering::Relaxed),
                )
            })
            .unwrap();
        assert!(uses_mat);
        assert!(!oob);

        // Render and verify the compact SetLevelMatrix command applied to ch 1 only.
        let pcm = main_sink.render_frames(64);
        assert!(pcm.as_chunks::<2>().0.iter().all(|f| f[0] == 0.0));
        assert!(pcm.as_chunks::<2>().0.iter().any(|f| (f[1] - 0.5).abs() < 1e-4));

        // Ring must still have plenty of headroom for stop_voice.
        engine.stop_voice(vid, 0, FadeCurve::Linear).unwrap();

        clear_test_health_keys();
    }

    #[test]
    fn insert_or_merge_reopened_aux_preserves_all_surviving_voices_and_fallback() {
        let _guard = TEST_HEALTH_MTX.lock().unwrap_or_else(|p| p.into_inner());
        clear_test_health_keys();

        let (engine, _main_sink) = AudioEngine::new_offline(48_000, 2, Some("dev-main"));
        let _existing_sink = engine.attach_offline_aux("dev-reopen", 48_000, 8);
        if let Ok(mut aux) = engine.aux_streams.lock() {
            aux[0].retired = true;
        }

        let make_offline_aux_stream = |device_id: &str, channels: u32| {
            let voices = VoicePool::new();
            let (cmd_prod, _cmd_cons) = HeapRb::<AudioCommand>::new(RING_CAPACITY).split();
            let (_status_prod, status_cons) = HeapRb::<AudioStatus>::new(RING_CAPACITY).split();
            AuxStream {
                device_id: device_id.to_string(),
                device_name: device_id.to_string(),
                channels,
                voices,
                cmd_prod,
                status_cons,
                failed: Arc::new(std::sync::atomic::AtomicBool::new(false)),
                callbacks: Arc::new(std::sync::atomic::AtomicU64::new(0)),
                last_watchdog_callbacks: 0,
                opened_at: std::time::Instant::now(),
                retired: false,
                is_offline: true,
                _stream: None,
            }
        };

        let patch_oob = Uuid::new_v4();
        let v1 = make_tone_voice(1024, 48_000);
        let v2_raw = Voice::new(Arc::new(vec![0.5f32; 1024 * 2]), 2, 48_000, 1.0, 0.0);
        let mut v2_mut = v2_raw;
        v2_mut.patched = true;
        v2_mut.patch_id = Some(patch_oob);
        v2_mut.out_l = 0;
        v2_mut.out_r = 9; // OOB even on 8ch existing stream.
        let v2 = Arc::new(v2_mut);
        v2.set_paused();

        // Case 1: concurrent reopen — existing AuxStream already present in aux_streams.
        let dup_stream = make_offline_aux_stream("dev-reopen", 8);
        engine.insert_or_merge_reopened_aux(dup_stream, vec![Arc::clone(&v1), Arc::clone(&v2)]);

        assert_eq!(engine.aux_stream_retired("dev-reopen"), Some(false));
        assert_eq!(engine.voice_state(v1.id), Some(VoiceState::Playing));
        assert_eq!(engine.voice_state(v2.id), Some(VoiceState::Paused));
        assert!(crate::health::snapshot().iter().any(|a| a.key == patch_channel_alert_key(Some(patch_oob), false)));

        // Case 2: fresh reopen — no existing AuxStream for dev-fresh.
        let v3 = make_tone_voice(1024, 48_000);
        let fresh_stream = make_offline_aux_stream("dev-fresh", 4);
        engine.insert_or_merge_reopened_aux(fresh_stream, vec![Arc::clone(&v3)]);
        assert!(engine.active_aux_devices().contains(&"dev-fresh".to_string()));
        assert_eq!(engine.voice_state(v3.id), Some(VoiceState::Playing));

        // Case 3: poisoned aux_streams mutex — surviving voices fall back to self.voices.
        let engine_arc = Arc::clone(&engine);
        let _ = std::thread::spawn(move || {
            let _g = engine_arc.aux_streams.lock().unwrap();
            panic!("poison aux_streams for fallback test");
        })
        .join();
        let v4_patch = Uuid::new_v4();
        let mut v4_raw = Voice::new(Arc::new(vec![0.5f32; 1024 * 2]), 2, 48_000, 1.0, 0.0);
        v4_raw.patched = true;
        v4_raw.patch_id = Some(v4_patch);
        v4_raw.out_l = 2; // OOB on 2ch main fallback
        v4_raw.out_r = 3;
        let v4 = Arc::new(v4_raw);
        v4.set_playing();
        let poisoned_stream = make_offline_aux_stream("dev-poison", 4);
        engine.insert_or_merge_reopened_aux(poisoned_stream, vec![Arc::clone(&v4)]);
        assert!(
            engine.voices.with(|p| p.iter().any(|v| v.id == v4.id)).unwrap_or(false),
            "surviving voice must fall back to main pool when aux_streams is poisoned"
        );
        assert!(crate::health::snapshot().iter().any(|a| a.key == patch_channel_alert_key(Some(v4_patch), false)));

        clear_test_health_keys();
    }

    #[test]
    fn split_pool_fallback_voice_alert_not_clobbered_by_healthy_aux_sibling() {
        let _guard = TEST_HEALTH_MTX.lock().unwrap_or_else(|p| p.into_inner());
        clear_test_health_keys();

        let (engine, _main_sink) = AudioEngine::new_offline(48_000, 2, Some("dev-main"));
        let aux_sink = engine.attach_offline_aux("dev-usb", 48_000, 8);
        let patch_id = Uuid::new_v4();
        let key = patch_channel_alert_key(Some(patch_id), false);

        // Voice 1 starts healthy on 8ch aux using channels [4, 5].
        let mut v1 = Voice::new(Arc::new(vec![0.5f32; 2048 * 2]), 2, 48_000, 1.0, 0.0);
        v1.patched = true;
        v1.patch_id = Some(patch_id);
        v1.out_l = 4;
        v1.out_r = 5;
        engine.play_voice_routed(v1, Some("dev-usb")).unwrap();
        assert!(!crate::health::snapshot().iter().any(|a| a.key == key));

        // Aux fails -> Voice 1 falls back to 2ch main and raises patch alert.
        aux_sink.mark_failed();
        let _ = engine.check_aux_streams();
        assert!(crate::health::snapshot().iter().any(|a| a.key == key));

        // Re-attach 8ch aux and start healthy Voice 2 on the SAME patch_id -> must NOT clobber Voice 1's alert.
        let _aux_reopened = engine.attach_offline_aux("dev-usb", 48_000, 8);
        let mut v2 = Voice::new(Arc::new(vec![0.5f32; 2048 * 2]), 2, 48_000, 1.0, 0.0);
        v2.patched = true;
        v2.patch_id = Some(patch_id);
        v2.out_l = 4;
        v2.out_r = 5;
        engine.play_voice_routed(v2, Some("dev-usb")).unwrap();

        assert!(
            crate::health::snapshot().iter().any(|a| a.key == key),
            "healthy aux voice on same patch must not clobber fallen-back main OOB voice alert"
        );

        clear_test_health_keys();
    }
}
