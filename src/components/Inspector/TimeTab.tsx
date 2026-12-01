import { useEffect, useState } from "react";
import type { AudioCueData, VideoCueData, CueSummary } from "../../lib/types";
import { Grid2, MiniField, NumberInput, Section, ToggleRow, inputStyle } from "./Field";
import { WaveformViewer } from "./WaveformViewer";
import { VideoTrimmer } from "./VideoTrimmer";
import { ScrubBar } from "./ScrubBar";
import { cueTimeline } from "../../lib/timeline";
import { parseClipTimeMs } from "../../lib/timeParse";
import { DragNumber } from "../common/DragNumber";

const LOOP_INFINITE = 4294967295; // u32::MAX

export function TimeTab({
  cue,
  selectedCue,
  isAudio,
  isVideo,
  isImage,
  isWait,
  isFade,
  onSave,
  onOpenWaveform,
}: {
  // eslint-disable-next-line @typescript-eslint/no-explicit-any
  cue: any;
  selectedCue: CueSummary | null;
  isAudio: boolean;
  isVideo?: boolean;
  isImage?: boolean;
  isWait?: boolean;
  isFade?: boolean;
  onSave: (p: Partial<AudioCueData>) => void;
  onOpenWaveform: () => void;
}) {
  const liveState = selectedCue?.state ?? "standby";
  const [clampNotice, setClampNotice] = useState<string | null>(null);
  useEffect(() => {
    setClampNotice(null);
  }, [cue.id]);
  const liveDurationMs = selectedCue?.duration_ms ?? cue.duration_ms ?? null;
  // file_duration_ms = raw file duration; clip_duration_ms = duration of one trimmed loop pass.
  const fileDurationMs: number | null = selectedCue?.file_duration_ms ?? cue.file_duration_ms ?? null;
  const clipDurationMs: number | null = selectedCue?.clip_duration_ms ?? cue.clip_duration_ms ?? null;
  const startMaxMs =
    (cue.end_time_ms ?? fileDurationMs) != null
      ? Math.max(0, (cue.end_time_ms ?? fileDurationMs!) - 50)
      : undefined;
  const endMinMs =
    fileDurationMs != null
      ? Math.min(fileDurationMs, (cue.start_time_ms ?? 0) + 50)
      : cue.start_time_ms != null
        ? cue.start_time_ms + 50
        : undefined;
  const endMaxMs = fileDurationMs ?? undefined;
  const scrubTimeline = cueTimeline({
    duration_ms: liveDurationMs,
    file_duration_ms: fileDurationMs,
    clip_duration_ms: clipDurationMs,
  });
  const showScrubber =
    (isAudio || isVideo) &&
    scrubTimeline !== null &&
    (liveState === "running" || liveState === "paused");

  return (
    <>
      {showScrubber && scrubTimeline && (
        <ScrubBar
          cueId={cue.id}
          timeline={scrubTimeline}
          cueState={liveState}
        />
      )}

      {isWait && (
        <Section title="Duration">
          <Grid2>
            <MiniField label="Wait (s)">
              <NumberInput
                value={(cue.wait_duration_ms ?? 5000) / 1000}
                step={0.1}
                min={0}
                max={86400}
                onCommit={(v) => onSave({ wait_duration_ms: Math.round(v * 1000) } as never)}
              />
            </MiniField>
          </Grid2>
        </Section>
      )}

      {isFade && (
        <Section title="Duration">
          <Grid2>
            <MiniField label="Fade (s)">
              <NumberInput
                value={(cue.fade_duration_ms ?? 2000) / 1000}
                step={0.1}
                min={0.1}
                max={3600}
                onCommit={(v) => onSave({ fade_duration_ms: Math.round(v * 1000) } as never)}
              />
            </MiniField>
          </Grid2>
        </Section>
      )}

      {isImage && (
        <Section title="Display">
          <ToggleRow
            label="Limit display duration"
            checked={cue.display_duration_ms != null}
            onToggle={(v) => onSave({ display_duration_ms: v ? 5000 : null } as never)}
          >
            <Grid2>
              <MiniField label="Duration (s)">
                <NumberInput
                  value={(cue.display_duration_ms ?? 5000) / 1000}
                  step={0.1}
                  min={0.1}
                  max={86400}
                  onCommit={(v) => onSave({ display_duration_ms: Math.round(v * 1000) } as never)}
                />
              </MiniField>
            </Grid2>
          </ToggleRow>
          {cue.display_duration_ms == null && (
            <div style={{ fontSize: 11, color: "var(--wc-text-faint)", marginTop: -4, marginBottom: 6 }}>
              ∞ — holds until stopped or replaced.
            </div>
          )}
        </Section>
      )}

      <Section title="Waits">
        <Grid2>
          <MiniField label="Pre-Wait (s)">
            <NumberInput
              value={cue.pre_wait_ms / 1000}
              step={0.1}
              min={0}
              max={86400}
              onCommit={(v) => onSave({ pre_wait_ms: Math.round(v * 1000) })}
            />
          </MiniField>
          <MiniField label="Post-Wait (s)">
            <NumberInput
              value={cue.post_wait_ms / 1000}
              step={0.1}
              min={0}
              max={86400}
              onCommit={(v) => onSave({ post_wait_ms: Math.round(v * 1000) })}
            />
          </MiniField>
        </Grid2>
      </Section>

      {isAudio && cue.file_path && (
        <WaveformViewer cue={cue} onSave={onSave} onExpand={onOpenWaveform} />
      )}
      {isVideo && cue.file_path && (
        <VideoTrimmer
          cue={cue as VideoCueData}
          durationMs={fileDurationMs ?? liveDurationMs ?? 0}
          onSave={onSave as (p: Partial<VideoCueData>) => void}
          onExpand={onOpenWaveform}
        />
      )}

      {(isAudio || isVideo) && (
        <Section title="Clip">
          <Grid2>
            <MiniField label="Start Time (s)">
              <ClipTimeField
                ms={cue.start_time_ms}
                minMs={0}
                maxMs={startMaxMs}
                rejectAboveMs={cue.end_time_ms ?? fileDurationMs ?? undefined}
                fieldLabel="Start Time"
                testId="clip-start-time-input"
                placeholder="0.000"
                onCommit={(start_time_ms) => onSave({ start_time_ms })}
                onNotice={(msg) => setClampNotice(msg)}
              />
            </MiniField>
            <MiniField label="End Time (s)">
              <ClipTimeField
                ms={cue.end_time_ms}
                minMs={endMinMs}
                maxMs={endMaxMs}
                rejectAtOrBelowMs={cue.start_time_ms ?? 0}
                clampMaxMs={fileDurationMs ?? undefined}
                fieldLabel="End Time"
                testId="clip-end-time-input"
                placeholder="end of file"
                onCommit={(end_time_ms) => onSave({ end_time_ms })}
                onNotice={(msg) => setClampNotice(msg)}
              />
            </MiniField>
          </Grid2>

          {clampNotice && (
            <div
              data-testid="clip-clamp-notice"
              style={{
                fontSize: 11,
                color: "var(--wc-status-warning)",
                background: "rgba(251, 191, 36, 0.1)",
                border: "1px solid rgba(251, 191, 36, 0.35)",
                borderRadius: 4,
                padding: "4px 8px",
                marginBottom: 8,
              }}
            >
              {clampNotice}
            </div>
          )}

          {(clipDurationMs != null || liveDurationMs != null || cue.playhead_time_ms != null) && (
            <div
              style={{
                display: "flex",
                justifyContent: "space-between",
                alignItems: "center",
                fontSize: 11,
                color: "var(--wc-text-muted)",
                background: "var(--wc-bg-surface)",
                border: "1px solid var(--wc-border)",
                borderRadius: 4,
                padding: "4px 8px",
                marginBottom: 8,
                fontVariantNumeric: "tabular-nums",
                flexWrap: "wrap",
                gap: 6,
              }}
            >
              <span data-testid="clip-play-length">
                Play Length:{" "}
                <strong style={{ color: "var(--wc-text)" }}>
                  {liveDurationMs != null
                    ? `${(liveDurationMs / 1000).toFixed(2)}s`
                    : clipDurationMs != null
                      ? `${(clipDurationMs / 1000).toFixed(2)}s (∞ loop)`
                      : "—"}
                </strong>
                {fileDurationMs != null &&
                  clipDurationMs != null &&
                  Math.abs(fileDurationMs - clipDurationMs) > 5 && (
                    <span style={{ color: "var(--wc-text-faint)" }}>
                      {" "}
                      (file {(fileDurationMs / 1000).toFixed(2)}s)
                    </span>
                  )}
              </span>
              {cue.playhead_time_ms != null && (
                <span style={{ color: "var(--wc-status-armed)", display: "flex", alignItems: "center", gap: 4 }}>
                  Playhead Start: {(cue.playhead_time_ms / 1000).toFixed(2)}s
                  <button
                    onClick={() => onSave({ playhead_time_ms: null })}
                    title="Clear custom playhead start"
                    style={{
                      background: "transparent",
                      border: "none",
                      color: "var(--wc-text-muted)",
                      cursor: "pointer",
                      fontSize: 11,
                      padding: "0 2px",
                    }}
                  >
                    ✕
                  </button>
                </span>
              )}
            </div>
          )}

          <ToggleRow
            label="Loop"
            checked={cue.loop_count > 0}
            onToggle={(v) => onSave({ loop_count: v ? 1 : 0 })}
          >
            <div style={{ display: "flex", gap: 6, alignItems: "center" }}>
              {cue.loop_count > 0 && cue.loop_count < LOOP_INFINITE && (
                <NumberInput
                  value={cue.loop_count}
                  step={1}
                  min={1}
                  max={LOOP_INFINITE - 1}
                  width={64}
                  onCommit={(v) => onSave({ loop_count: Math.max(1, Math.round(v)) })}
                />
              )}
              {cue.loop_count === LOOP_INFINITE && (
                <span style={{ fontSize: 16, lineHeight: 1 }}>∞</span>
              )}
              <button
                title={cue.loop_count === LOOP_INFINITE ? "Set finite loop count" : "Loop infinitely"}
                onClick={() =>
                  onSave({
                    loop_count: cue.loop_count === LOOP_INFINITE ? 1 : LOOP_INFINITE,
                  })
                }
                style={{
                  background: cue.loop_count === LOOP_INFINITE ? "var(--wc-accent)" : "transparent",
                  border: "1px solid var(--wc-accent)",
                  borderRadius: 4,
                  color: cue.loop_count === LOOP_INFINITE ? "var(--wc-accent-fg)" : "var(--wc-accent)",
                  cursor: "pointer",
                  fontSize: 13,
                  padding: "1px 6px",
                  lineHeight: 1.4,
                }}
              >
                ∞
              </button>
            </div>
          </ToggleRow>

          {isAudio && (
            <Grid2>
              <MiniField label="Rate (0.1 – 4×)">
                <NumberInput
                  value={cue.rate}
                  step={0.1}
                  min={0.1}
                  max={4}
                  onCommit={(v) => onSave({ rate: v })}
                />
              </MiniField>
            </Grid2>
          )}

          {isVideo && (
            <ToggleRow
              label="Hold last frame at end (no cut to black)"
              checked={cue.hold_last_frame === true}
              onToggle={(v) => onSave({ hold_last_frame: v } as never)}
            />
          )}
        </Section>
      )}
    </>
  );
}

/**
 * Clip start/end in seconds, stored in ms and clearable back to `null`
 * ("from the start" / "to the end of the file").
 *
 * Controlled rather than the `defaultValue` + remount-key pattern it replaced:
 * a drag wheel has to move the shown value on every pointer event, which an
 * uncontrolled field cannot do.
 */
function ClipTimeField({
  ms,
  minMs,
  maxMs,
  rejectAboveMs,
  rejectAtOrBelowMs,
  clampMaxMs,
  fieldLabel,
  testId,
  placeholder,
  onCommit,
  onNotice,
}: {
  ms: number | null;
  minMs?: number;
  maxMs?: number;
  rejectAboveMs?: number;
  rejectAtOrBelowMs?: number;
  clampMaxMs?: number;
  fieldLabel: string;
  testId?: string;
  placeholder: string;
  onCommit: (ms: number | null) => void;
  onNotice?: (msg: string | null) => void;
}) {
  const asText = (v: number | null) => (v != null ? (v / 1000).toFixed(3) : "");
  const [draft, setDraft] = useState(asText(ms));
  useEffect(() => { setDraft(asText(ms)); }, [ms]);

  return (
    <DragNumber
      data-testid={testId}
      style={inputStyle}
      step="0.001"
      min={minMs != null ? minMs / 1000 : 0}
      max={maxMs != null ? maxMs / 1000 : undefined}
      value={draft}
      placeholder={placeholder}
      onChange={(e) => setDraft(e.target.value)}
      onBlur={(e) => {
        const text = (e?.target?.value ?? draft).trim();
        const parsed = parseClipTimeMs(text);
        if (!parsed.ok) {
          setDraft(asText(ms));
          onNotice?.(parsed.error);
          return;
        }
        if (parsed.ms === null) {
          onNotice?.(null);
          onCommit(null);
          return;
        }

        const rawMs = parsed.ms;
        if (rawMs < 0) {
          setDraft("0.000");
          onNotice?.(
            `${fieldLabel} clamped from ${(rawMs / 1000).toFixed(3)}s to 0.000s (minimum is 0.000s)`,
          );
          onCommit(0);
          return;
        }
        if (rejectAboveMs != null && rawMs >= rejectAboveMs) {
          setDraft(asText(ms));
          onNotice?.(
            `${fieldLabel} ${(rawMs / 1000).toFixed(3)}s must be earlier than end (${(rejectAboveMs / 1000).toFixed(3)}s) — reverted`,
          );
          return;
        }
        if (rejectAtOrBelowMs != null && rawMs <= rejectAtOrBelowMs) {
          setDraft(asText(ms));
          onNotice?.(
            `${fieldLabel} ${(rawMs / 1000).toFixed(3)}s must be after Start Time (${(rejectAtOrBelowMs / 1000).toFixed(3)}s) — reverted`,
          );
          return;
        }
        if (clampMaxMs != null && rawMs > clampMaxMs) {
          setDraft(asText(clampMaxMs));
          onNotice?.(
            `${fieldLabel} clamped from ${(rawMs / 1000).toFixed(3)}s to ${(clampMaxMs / 1000).toFixed(3)}s (file duration)`,
          );
          onCommit(clampMaxMs);
          return;
        }

        setDraft(asText(rawMs));
        onNotice?.(null);
        onCommit(rawMs);
      }}
    />
  );
}
