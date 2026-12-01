// Inline audio waveform with trim markers, live moving playhead, click-to-seek
// / custom start playhead positioning, and trimmed duration & countdown display.

import { useCallback, useEffect, useState } from "react";
import type { AudioCueData, WaveformData } from "../../lib/types";
import {
  getVoicePosition,
  getWaveformPeaks,
  previewCue,
  seekCue,
  seekPreview,
  stopPreview,
} from "../../lib/commands";
import { useTimingStore } from "../../stores/timingStore";
import { useWorkspaceStore } from "../../stores/workspaceStore";
import { TrimStrip, type TrimPainter } from "./TrimStrip";

/** Bins requested from the backend — enough for one bin per device pixel at
 *  the widest inspector on a 2× display. */
const WAVEFORM_BINS = 1600;
const LOOP_INFINITE = 4294967295;

/** Max over a bin range, for downsampling peaks to columns. */
function rangeMax(values: number[], from: number, to: number): number {
  let max = 0;
  for (let i = from; i < to && i < values.length; i++) {
    if (values[i] > max) max = values[i];
  }
  return max;
}

export function WaveformViewer({
  cue,
  onSave,
  onExpand,
}: {
  cue: AudioCueData;
  onSave: (p: Partial<AudioCueData>) => void;
  onExpand: () => void;
}) {
  const [waveform, setWaveform] = useState<WaveformData | null>(null);
  const [previewVoice, setPreviewVoice] = useState<string | null>(null);
  const [auditionPosMs, setAuditionPosMs] = useState<number | null>(null);

  const timing = useTimingStore((s) => s.timings[cue.id]);
  const summary = useWorkspaceStore((s) => s.cues.find((c) => c.id === cue.id));

  useEffect(() => {
    setWaveform(null);
    if (!cue.file_path) return;
    getWaveformPeaks(cue.id, WAVEFORM_BINS)
      .then(setWaveform)
      .catch(() => setWaveform({ peaks: [], rms: [], file_duration_s: 0 }));
  }, [cue.id, cue.file_path]);

  // Stop audition voice when switching cues or unmounting.
  useEffect(() => {
    return () => {
      if (previewVoice) void stopPreview(previewVoice).catch(() => {});
    };
  }, [previewVoice, cue.id]);

  // Poll audition playhead position at ~25 Hz while previewing.
  useEffect(() => {
    if (!previewVoice) {
      setAuditionPosMs(null);
      return;
    }
    let cancelled = false;
    const timer = setInterval(() => {
      getVoicePosition(previewVoice)
        .then((pos) => {
          if (cancelled) return;
          if (pos === null) {
            setPreviewVoice(null);
            setAuditionPosMs(null);
          } else {
            setAuditionPosMs(pos);
          }
        })
        .catch(() => {});
    }, 40);
    return () => {
      cancelled = true;
      clearInterval(timer);
    };
  }, [previewVoice]);

  const paint = useCallback<TrimPainter>(
    (ctx, W, H, startX, endX) => {
      ctx.fillStyle = "#0f172a";
      ctx.fillRect(0, 0, W, H);

      const peaks = waveform?.peaks ?? [];
      const rms = waveform?.rms ?? [];
      if (peaks.length === 0) {
        ctx.fillStyle = "#475569";
        ctx.font = "11px sans-serif";
        ctx.textAlign = "center";
        ctx.fillText(
          waveform === null ? "Loading waveform…" : "No audio data",
          W / 2,
          H / 2 + 4,
        );
        return;
      }

      // Shaded active region
      ctx.fillStyle = "#0d2818";
      ctx.fillRect(startX, 0, endX - startX, H);

      // One column per CSS pixel: peak envelope (dim) + RMS body (bright).
      const mid = H / 2;
      const amp = H * 0.46;
      for (let x = 0; x < W; x++) {
        const from = Math.floor((x / W) * peaks.length);
        const to = Math.max(from + 1, Math.floor(((x + 1) / W) * peaks.length));
        const peak = rangeMax(peaks, from, to);
        const body = rangeMax(rms, from, to);
        const inRegion = x >= startX && x <= endX;

        const peakH = Math.max(1, peak * amp);
        ctx.fillStyle = inRegion ? "#15803d" : "#14532d";
        ctx.fillRect(x, mid - peakH, 1, peakH * 2);

        if (body > 0) {
          const bodyH = Math.max(1, body * amp);
          ctx.fillStyle = inRegion ? "#4ade80" : "#166534";
          ctx.fillRect(x, mid - bodyH, 1, bodyH * 2);
        }
      }

      // Center line ties the two half-waves together visually.
      ctx.fillStyle = "rgba(74, 222, 128, 0.35)";
      ctx.fillRect(0, mid - 0.5, W, 1);
    },
    [waveform],
  );

  if (!cue.file_path) return null;

  const fileDurMs = (waveform?.file_duration_s ?? 0) * 1000;
  const effStartMs = cue.start_time_ms ?? 0;
  const effEndMs = cue.end_time_ms ?? fileDurMs;
  const rate = cue.rate > 0 ? cue.rate : 1;
  const singlePassSpanMs = Math.max(0, (effEndMs - effStartMs) / rate);

  const liveState = summary?.state ?? cue.state ?? "standby";
  const isCueRunning = liveState === "running" || liveState === "paused";
  const isPlaying = Boolean(previewVoice) || liveState === "running";

  let playheadMs: number = cue.playhead_time_ms ?? effStartMs;
  if (previewVoice && auditionPosMs !== null) {
    playheadMs = auditionPosMs;
  } else if (isCueRunning && timing) {
    if (timing.media_pos_ms != null) {
      playheadMs = timing.media_pos_ms;
    } else {
      const mediaSpan = Math.max(1, effEndMs - effStartMs);
      playheadMs = effStartMs + ((timing.action_elapsed_ms * rate) % mediaSpan);
    }
  }
  playheadMs = Math.max(effStartMs, Math.min(playheadMs, effEndMs || fileDurMs));

  const trimmedDurationMs =
    summary?.duration_ms ??
    (cue.loop_count >= LOOP_INFINITE
      ? singlePassSpanMs
      : Math.max(0, (effEndMs - playheadMs) / rate) +
        (cue.loop_count > 0 ? cue.loop_count * singlePassSpanMs : 0));

  const remainingMs =
    previewVoice && auditionPosMs !== null
      ? Math.max(0, (effEndMs - auditionPosMs) / rate)
      : isCueRunning && timing?.remaining_ms != null
        ? timing.remaining_ms
        : Math.max(0, (effEndMs - playheadMs) / rate) +
          (cue.loop_count > 0 && cue.loop_count < LOOP_INFINITE
            ? cue.loop_count * singlePassSpanMs
            : 0);

  const handleSeekPlayhead = (ms: number) => {
    const clamped = Math.round(Math.max(effStartMs, Math.min(ms, effEndMs)));
    if (previewVoice) {
      setAuditionPosMs(clamped);
      void seekPreview(previewVoice, clamped).catch(() => {});
    } else if (isCueRunning) {
      const clipOffsetMs = Math.max(0, Math.round((clamped - effStartMs) / rate));
      void seekCue(cue.id, clipOffsetMs).catch(() => {});
    } else {
      onSave({ playhead_time_ms: clamped <= effStartMs ? null : clamped });
    }
  };

  const toggleAudition = async () => {
    if (previewVoice) {
      await stopPreview(previewVoice).catch(() => {});
      setPreviewVoice(null);
      setAuditionPosMs(null);
      return;
    }
    const vid = await previewCue(cue.id).catch(() => null);
    if (typeof vid === "string") setPreviewVoice(vid);
  };

  const setStartAtPlayhead = () => {
    const nextStart = Math.round(Math.max(0, Math.min(playheadMs, effEndMs - 50)));
    onSave({
      start_time_ms: nextStart <= 0 ? null : nextStart,
      playhead_time_ms: null,
    });
  };

  const setStopAtPlayhead = () => {
    const nextEnd = Math.round(Math.min(fileDurMs, Math.max(playheadMs, effStartMs + 50)));
    onSave({
      end_time_ms: nextEnd >= fileDurMs ? null : nextEnd,
    });
  };

  const isTrimmed =
    cue.start_time_ms != null ||
    cue.end_time_ms != null ||
    cue.playhead_time_ms != null;

  return (
    <div
      data-testid="waveform-viewer"
      data-playhead-ms={Math.round(playheadMs)}
      data-trimmed-duration-ms={Math.round(trimmedDurationMs)}
      style={{ marginBottom: 14 }}
    >
      <TrimStrip
        durationMs={fileDurMs}
        startMs={cue.start_time_ms}
        endMs={cue.end_time_ms}
        height={80}
        paint={paint}
        paintKey={waveform}
        onCommitStart={(ms) => onSave({ start_time_ms: ms })}
        onCommitEnd={(ms) => onSave({ end_time_ms: ms })}
        onExpand={onExpand}
        sliceMarkersMs={cue.slices?.markers ?? []}
        playheadMs={playheadMs}
        isPlaying={isPlaying}
        onSeekPlayhead={handleSeekPlayhead}
        trimmedDurationMs={trimmedDurationMs}
        remainingMs={remainingMs}
      />
      <div
        style={{
          display: "flex",
          gap: 6,
          alignItems: "center",
          flexWrap: "wrap",
          marginTop: -10,
        }}
      >
        <button
          onClick={toggleAudition}
          style={toolBtnStyle}
          title="Audition trimmed region from playhead"
        >
          {previewVoice ? "■ Stop" : "▶ Audition"}
        </button>
        <button
          onClick={setStartAtPlayhead}
          style={toolBtnStyle}
          title="Set Trim Start to current playhead position"
        >
          [ Set Start
        </button>
        <button
          onClick={setStopAtPlayhead}
          style={toolBtnStyle}
          title="Set Trim Stop to current playhead position"
        >
          Set Stop ]
        </button>
        <button
          onClick={() => handleSeekPlayhead(effStartMs)}
          style={toolBtnStyle}
          title="Return playhead to Trim Start"
        >
          ⏮ To Start
        </button>
        {isTrimmed && (
          <button
            onClick={() =>
              onSave({
                start_time_ms: null,
                end_time_ms: null,
                playhead_time_ms: null,
              })
            }
            style={toolBtnStyle}
            title="Reset trim markers and custom playhead to full track"
          >
            ↺ Reset Trim
          </button>
        )}
      </div>
    </div>
  );
}

const toolBtnStyle: React.CSSProperties = {
  background: "var(--wc-bg-surface)",
  border: "1px solid var(--wc-border-strong)",
  borderRadius: 4,
  color: "var(--wc-text-secondary)",
  cursor: "pointer",
  fontSize: 11,
  padding: "2px 7px",
  lineHeight: 1.4,
};
