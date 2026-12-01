//! Shared media decoding: extract an audio track to interleaved f32 samples.
//!
//! Used by both [`AudioCue`](super::audio_cue::AudioCue) (audio files) and
//! [`VideoCue`](super::video_cue::VideoCue) (the audio track of a video
//! container).
//!
//! Decode chain:
//! 1. Symphonia with gapless enabled  (handles most MP3/WAV/FLAC/OGG/AAC)
//! 2. Symphonia with gapless disabled (handles MP3s with malformed Xing/LAME headers)
//! 3. libmpv → temp WAV → symphonia   (handles anything ffmpeg can read: MP2,
//!    unusual MPEG encodings, edge-case containers)

use std::path::Path;

use anyhow::{anyhow, Context, Result};
use symphonia::core::audio::{AudioBufferRef, Signal};
use symphonia::core::codecs::DecoderOptions;
use symphonia::core::formats::FormatOptions;
use symphonia::core::io::MediaSourceStream;
use symphonia::core::meta::MetadataOptions;
use symphonia::core::probe::Hint;

/// Decode the first audio track of `path` to interleaved f32 samples.
///
/// Returns:
/// - `Ok(Some((samples, channels, sample_rate)))` when an audio track is found
///   and decoded,
/// - `Ok(None)` when the container has **no** audio track (e.g. a silent video),
/// - `Err(..)` on an I/O or decode failure after all fallbacks are exhausted.
pub fn decode_audio_track(path: &Path) -> Result<Option<(Vec<f32>, u16, u32)>> {
    // Tier 1: Symphonia with gapless enabled (wrapped in catch_unwind because
    // symphonia-bundle-mp3 0.5.x can underflow on malformed Xing delay/padding).
    let gapless_attempt = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        decode_with_symphonia_opts(path, true)
    }));
    match gapless_attempt {
        Ok(Ok(r)) => return Ok(r),
        Ok(Err(e)) => {
            log::debug!(
                "Symphonia gapless decode failed for '{}': {e}; retrying without gapless.",
                path.display()
            );
        }
        Err(_) => {
            log::warn!(
                "Symphonia gapless decode panicked for '{}'; retrying without gapless.",
                path.display()
            );
        }
    }

    // Tier 2: Symphonia with gapless disabled (covers both probe and decode).
    match decode_with_symphonia_opts(path, false) {
        Ok(r) => return Ok(r),
        Err(e) => {
            log::warn!(
                "Symphonia could not decode '{}': {e}. Trying libmpv fallback.",
                path.display()
            );
        }
    }

    // Tier 3: transcode via libmpv (ffmpeg) → temp WAV → re-read with symphonia.
    decode_via_mpv(path)
}

/// Probe `(duration_ms, sample_rate, channels)` of an audio file quickly without
/// decoding PCM samples whenever container metadata or packet durations suffice,
/// falling back to [`decode_audio_track`] if needed.
pub fn probe_audio_metadata(path: &Path) -> Result<(u64, u32, u16)> {
    if let Ok(Some(meta)) = probe_with_symphonia(path) {
        return Ok(meta);
    }
    match decode_audio_track(path)? {
        Some((samples, channels, sample_rate)) if channels > 0 && sample_rate > 0 => {
            let frames = samples.len() / channels as usize;
            let dur_ms = ((frames as f64 / sample_rate as f64) * 1000.0).round() as u64;
            Ok((dur_ms, sample_rate, channels))
        }
        Some(_) => Err(anyhow!("Invalid audio stream parameters in '{}'", path.display())),
        None => Err(anyhow!("No audio track found in '{}'", path.display())),
    }
}

fn probe_with_symphonia(path: &Path) -> Result<Option<(u64, u32, u16)>> {
    let mut hint = Hint::new();
    if let Some(ext) = path.extension().and_then(|e| e.to_str()) {
        hint.with_extension(ext);
    }

    let file = std::fs::File::open(path)
        .with_context(|| format!("Cannot open media file: {}", path.display()))?;
    let mss = MediaSourceStream::new(Box::new(file), Default::default());

    let probed = symphonia::default::get_probe()
        .format(
            &hint,
            mss,
            &FormatOptions {
                enable_gapless: false,
                ..Default::default()
            },
            &MetadataOptions::default(),
        )
        .with_context(|| format!("Unsupported media format: {}", path.display()))?;

    let mut format = probed.format;
    let track = match format
        .tracks()
        .iter()
        .find(|t| t.codec_params.sample_rate.is_some())
    {
        Some(t) => t,
        None => return Ok(None),
    };

    let track_id = track.id;
    let sample_rate = track.codec_params.sample_rate.unwrap_or(44_100);
    let channels = track
        .codec_params
        .channels
        .map(|c| c.count() as u16)
        .unwrap_or(2);

    if let Some(n_frames) = track.codec_params.n_frames {
        if n_frames > 0 && sample_rate > 0 {
            let dur_ms = ((n_frames as f64 / sample_rate as f64) * 1000.0).round() as u64;
            return Ok(Some((dur_ms, sample_rate, channels)));
        }
    }

    // Sum packet durations without decoding PCM frames (fast for headerless CBR/VBR MP3s).
    let mut total_frames: u64 = 0;
    loop {
        match format.next_packet() {
            Ok(packet) => {
                if packet.track_id() == track_id {
                    total_frames = total_frames.saturating_add(packet.dur());
                }
            }
            Err(symphonia::core::errors::Error::IoError(e))
                if e.kind() == std::io::ErrorKind::UnexpectedEof =>
            {
                break;
            }
            Err(_) => return Ok(None),
        }
    }
    if total_frames > 0 && sample_rate > 0 {
        let dur_ms = ((total_frames as f64 / sample_rate as f64) * 1000.0).round() as u64;
        return Ok(Some((dur_ms, sample_rate, channels)));
    }
    Ok(None)
}

// ---------------------------------------------------------------------------
// Symphonia decoder (tiers 1 & 2)
// ---------------------------------------------------------------------------

/// Probe and decode `path` using symphonia only — no libmpv fallback.
///
/// Separating this from [`decode_audio_track`] ensures that [`decode_via_mpv`]
/// can call it on the temp WAV without risking infinite recursion.
fn decode_with_symphonia_opts(
    path: &Path,
    enable_gapless: bool,
) -> Result<Option<(Vec<f32>, u16, u32)>> {
    let mut hint = Hint::new();
    if let Some(ext) = path.extension().and_then(|e| e.to_str()) {
        hint.with_extension(ext);
    }

    let file = std::fs::File::open(path)
        .with_context(|| format!("Cannot open media file: {}", path.display()))?;
    let mss = MediaSourceStream::new(Box::new(file), Default::default());

    let probed = symphonia::default::get_probe()
        .format(
            &hint,
            mss,
            &FormatOptions {
                enable_gapless,
                ..Default::default()
            },
            &MetadataOptions::default(),
        )
        .with_context(|| format!("Unsupported media format: {}", path.display()))?;

    let mut format = probed.format;

    // Pick the first track that actually reports a sample rate (audio tracks do;
    // video/subtitle tracks do not).
    let track = match format
        .tracks()
        .iter()
        .find(|t| t.codec_params.sample_rate.is_some())
    {
        Some(t) => t,
        None => return Ok(None),
    };

    let track_id = track.id;
    let mut codec_params = track.codec_params.clone();

    let mut actual_channels = codec_params.channels.map(|c| c.count() as u16).unwrap_or(2);
    let mut actual_sample_rate = codec_params.sample_rate.unwrap_or(44100);

    let mut decoder = symphonia::default::get_codecs()
        .make(&codec_params, &DecoderOptions::default())
        .with_context(|| "Failed to create audio decoder")?;

    let estimated_samples = codec_params
        .n_frames
        .map(|n| n as usize * actual_channels as usize)
        .unwrap_or(44_100 * 2 * 60);
    let mut samples: Vec<f32> = Vec::with_capacity(estimated_samples);

    loop {
        let packet = match format.next_packet() {
            Ok(p) => p,
            Err(symphonia::core::errors::Error::IoError(e))
                if e.kind() == std::io::ErrorKind::UnexpectedEof =>
            {
                break;
            }
            Err(symphonia::core::errors::Error::IoError(e)) => {
                return Err(anyhow!("I/O error reading {}: {e}", path.display()));
            }
            Err(symphonia::core::errors::Error::ResetRequired) => {
                if let Some(updated) = format.tracks().iter().find(|t| t.id == track_id) {
                    codec_params = updated.codec_params.clone();
                }
                decoder = symphonia::default::get_codecs()
                    .make(&codec_params, &DecoderOptions::default())
                    .with_context(|| "Failed to recreate audio decoder after stream reset")?;
                continue;
            }
            Err(e) => return Err(anyhow!("Decode error: {e}")),
        };

        if packet.track_id() != track_id {
            continue;
        }

        let decoded = match decoder.decode(&packet) {
            Ok(d) => d,
            // Malformed frame — skip and continue rather than aborting.
            Err(symphonia::core::errors::Error::DecodeError(e)) => {
                log::warn!("Skipping malformed audio frame in {}: {e}", path.display());
                continue;
            }
            Err(e) => return Err(anyhow!("Decode error: {e}")),
        };

        let spec = *decoded.spec();
        let n_frames = decoded.frames();
        let n_ch = spec.channels.count();
        if n_ch > 0 {
            actual_channels = n_ch as u16;
        }
        if spec.rate > 0 {
            actual_sample_rate = spec.rate;
        }
        samples.reserve(n_frames * n_ch);

        match decoded {
            AudioBufferRef::F32(buf) => {
                for frame in 0..n_frames {
                    for ch in 0..n_ch {
                        samples.push(buf.chan(ch)[frame]);
                    }
                }
            }
            AudioBufferRef::S16(buf) => {
                for frame in 0..n_frames {
                    for ch in 0..n_ch {
                        samples.push(buf.chan(ch)[frame] as f32 / i16::MAX as f32);
                    }
                }
            }
            AudioBufferRef::S32(buf) => {
                for frame in 0..n_frames {
                    for ch in 0..n_ch {
                        samples.push(buf.chan(ch)[frame] as f32 / i32::MAX as f32);
                    }
                }
            }
            AudioBufferRef::U8(buf) => {
                for frame in 0..n_frames {
                    for ch in 0..n_ch {
                        samples.push(buf.chan(ch)[frame] as f32 / 128.0 - 1.0);
                    }
                }
            }
            other => {
                let mut f32_buf = other.make_equivalent::<f32>();
                other.convert(&mut f32_buf);
                let n_frames = f32_buf.frames();
                let n_ch = f32_buf.spec().channels.count();
                for frame in 0..n_frames {
                    for ch in 0..n_ch {
                        samples.push(f32_buf.chan(ch)[frame]);
                    }
                }
            }
        }
    }

    if samples.is_empty() {
        return Err(anyhow!(
            "Decoded zero audio samples from {}",
            path.display()
        ));
    }

    samples.shrink_to_fit();
    Ok(Some((samples, actual_channels, actual_sample_rate)))
}

// ---------------------------------------------------------------------------
// libmpv fallback decoder (tier 3)
// ---------------------------------------------------------------------------

struct TempFileGuard(std::path::PathBuf);

impl Drop for TempFileGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

struct MpvCtxGuard<'a> {
    mpv: &'a crate::engine::mpv_sys::MpvLib,
    ctx: *mut std::ffi::c_void,
}

impl Drop for MpvCtxGuard<'_> {
    fn drop(&mut self) {
        if !self.ctx.is_null() {
            // SAFETY: `ctx` was created by `mpv_create` on this handle and has not been destroyed yet.
            unsafe {
                (self.mpv.mpv_terminate_destroy)(self.ctx);
            }
        }
    }
}

/// Decode `path` by having libmpv transcode it to a temp WAV file, then reading
/// that WAV with symphonia.
///
/// libmpv delegates to ffmpeg internally and can handle formats symphonia cannot
/// (MP2, unusual MPEG variants, some AAC-in-MP3 wrappers, etc.).
fn decode_via_mpv(path: &Path) -> Result<Option<(Vec<f32>, u16, u32)>> {
    use crate::engine::mpv_sys::{
        MpvEventEndFile, MpvLib, MPV_END_FILE_REASON_ERROR, MPV_EVENT_END_FILE, MPV_EVENT_NONE,
        MPV_EVENT_SHUTDOWN,
    };
    use std::ffi::{CStr, CString};

    let mpv = MpvLib::load().context("libmpv not available for audio fallback")?;

    let tmp_guard = TempFileGuard(
        std::env::temp_dir().join(format!("inkue_audio_{}.wav", uuid::Uuid::new_v4().simple())),
    );

    let mpv_err_str = |code: i32| -> String {
        // SAFETY: `mpv_error_string` returns a static NUL-terminated string.
        unsafe {
            let ptr = (mpv.mpv_error_string)(code);
            if ptr.is_null() {
                format!("error {code}")
            } else {
                CStr::from_ptr(ptr).to_string_lossy().into_owned()
            }
        }
    };

    {
        // SAFETY: libmpv context creation, option configuration, loadfile, and event loop
        // run synchronously on this thread and are cleaned up by `MpvCtxGuard`.
        unsafe {
            #[cfg(not(target_os = "windows"))]
            libc::setlocale(libc::LC_NUMERIC, c"C".as_ptr());

            let ctx = (mpv.mpv_create)();
            if ctx.is_null() {
                return Err(anyhow!("mpv_create returned null"));
            }
            let _ctx_guard = MpvCtxGuard { mpv: &mpv, ctx };

            // Helper: set a string option before initialize.
            let set = |key: &str, val: &str| {
                if let (Ok(k), Ok(v)) = (CString::new(key), CString::new(val)) {
                    (mpv.mpv_set_option_string)(ctx, k.as_ptr(), v.as_ptr());
                }
            };

            set("video", "no");
            set("vo", "null");
            set("ao", "pcm");
            set("audio-channels", "stereo");

            // Forward slashes required — libmpv on Windows does not always accept backslashes.
            let tmp_str = tmp_guard
                .0
                .to_str()
                .ok_or_else(|| anyhow!("temp path is not valid UTF-8"))?
                .replace('\\', "/");
            set("ao-pcm-file", &tmp_str);

            let init_rc = (mpv.mpv_initialize)(ctx);
            if init_rc < 0 {
                return Err(anyhow!("mpv_initialize failed: {}", mpv_err_str(init_rc)));
            }

            let path_str = path
                .to_str()
                .ok_or_else(|| anyhow!("file path is not valid UTF-8"))?
                .replace('\\', "/");
            let cmd = CString::new("loadfile").unwrap();
            let arg = CString::new(path_str)?;
            let null: *const std::ffi::c_char = std::ptr::null();
            let argv = [cmd.as_ptr(), arg.as_ptr(), null];
            let cmd_rc = (mpv.mpv_command)(ctx, argv.as_ptr());
            if cmd_rc < 0 {
                return Err(anyhow!(
                    "mpv loadfile failed for '{}': {}",
                    path.display(),
                    mpv_err_str(cmd_rc)
                ));
            }

            // Block until playback ends (up to 5 minutes).
            loop {
                let ev = (mpv.mpv_wait_event)(ctx, 300.0);
                if ev.is_null() {
                    return Err(anyhow!(
                        "libmpv returned null event while decoding '{}'",
                        path.display()
                    ));
                }
                match (*ev).event_id {
                    MPV_EVENT_NONE => {
                        return Err(anyhow!(
                            "libmpv timed out decoding '{}'",
                            path.display()
                        ));
                    }
                    MPV_EVENT_END_FILE => {
                        let end_data = (*ev).data as *const MpvEventEndFile;
                        if !end_data.is_null() && (*end_data).reason == MPV_END_FILE_REASON_ERROR {
                            return Err(anyhow!(
                                "libmpv failed to decode '{}': {}",
                                path.display(),
                                mpv_err_str((*end_data).error)
                            ));
                        }
                        break;
                    }
                    MPV_EVENT_SHUTDOWN => {
                        return Err(anyhow!(
                            "libmpv shut down before finishing '{}'",
                            path.display()
                        ));
                    }
                    _ => {}
                }
            }
        }
    }

    // Read the WAV that mpv wrote, using the pure-symphonia path (no recursion).
    decode_with_symphonia_opts(&tmp_guard.0, false).with_context(|| {
        format!(
            "libmpv transcoded '{}' but the resulting WAV could not be read",
            path.display()
        )
    })
}
