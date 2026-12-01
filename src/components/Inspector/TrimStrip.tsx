// Generic trim strip: a canvas with draggable start (blue) / end (orange)
// markers over a caller-painted background. The audio waveform and the video
// filmstrip trimmers share this shell so they look and behave identically.

import { useEffect, useRef, useState } from "react";

export const TRIM_START_COLOR = "#60a5fa";
export const TRIM_END_COLOR = "#fb923c";
export const SLICE_MARKER_COLOR = "#facc15";
export const PLAYHEAD_COLOR = "#22d3ee";

/** Thin dashed vertical line marking a slice boundary. */
export function drawSliceLine(
  ctx: CanvasRenderingContext2D,
  x: number,
  height: number,
) {
  ctx.strokeStyle = SLICE_MARKER_COLOR;
  ctx.lineWidth = 1.5;
  ctx.setLineDash([5, 3]);
  ctx.beginPath();
  ctx.moveTo(x, 0);
  ctx.lineTo(x, height);
  ctx.stroke();
  ctx.setLineDash([]);
}

/** Bright vertical playhead cursor with top diamond/triangle flag. */
export function drawPlayhead(
  ctx: CanvasRenderingContext2D,
  x: number,
  height: number,
  isPlaying?: boolean,
) {
  const color = isPlaying ? "#38bdf8" : "#e2e8f0";
  ctx.save();
  ctx.strokeStyle = color;
  ctx.lineWidth = 2;
  ctx.beginPath();
  ctx.moveTo(x, 0);
  ctx.lineTo(x, height);
  ctx.stroke();

  ctx.fillStyle = color;
  ctx.beginPath();
  ctx.moveTo(x - 5, 0);
  ctx.lineTo(x + 5, 0);
  ctx.lineTo(x, 8);
  ctx.closePath();
  ctx.fill();
  ctx.restore();
}

/** Repaint trigger that follows the element's on-screen width (panel resize,
 *  window resize) — without it the canvas bitmap gets scaled and squashed. */
export function useCanvasWidth(ref: React.RefObject<HTMLCanvasElement>): number {
  const [width, setWidth] = useState(0);
  useEffect(() => {
    const el = ref.current;
    if (!el) return;
    const observer = new ResizeObserver((entries) => {
      const w = entries[0]?.contentRect.width ?? 0;
      setWidth(Math.round(w));
    });
    observer.observe(el);
    return () => observer.disconnect();
  }, [ref]);
  return width;
}

/** Visible time window of a timeline (for zoomed views). */
export interface TrimView {
  startMs: number;
  endMs: number;
}

/** Paints the strip background in CSS-pixel coordinates. `view` is the
 *  visible time window — the full clip unless the caller supports zoom. */
export type TrimPainter = (
  ctx: CanvasRenderingContext2D,
  width: number,
  height: number,
  startX: number,
  endX: number,
  view: TrimView,
) => void;

function drawMarker(
  ctx: CanvasRenderingContext2D,
  x: number,
  height: number,
  color: string,
) {
  ctx.strokeStyle = color;
  ctx.lineWidth = 2;
  ctx.beginPath();
  ctx.moveTo(x, 0);
  ctx.lineTo(x, height);
  ctx.stroke();
  ctx.fillStyle = color;
  ctx.beginPath();
  ctx.moveTo(x - 6, 0);
  ctx.lineTo(x + 6, 0);
  ctx.lineTo(x, 10);
  ctx.closePath();
  ctx.fill();
}

export function TrimStrip({
  durationMs,
  startMs,
  endMs,
  height,
  paint,
  paintKey,
  onCommitStart,
  onCommitEnd,
  centerLabel,
  onExpand,
  dragPreview,
  sliceMarkersMs,
  playheadMs,
  isPlaying,
  onSeekPlayhead,
  trimmedDurationMs,
  remainingMs,
}: {
  durationMs: number;
  /** Committed start marker (ms); null = file start. */
  startMs: number | null;
  /** Committed end marker (ms); null = file end. */
  endMs: number | null;
  height: number;
  paint: TrimPainter;
  /** Changes when the background data changes (triggers a repaint). */
  paintKey: unknown;
  /** Called on drag release; `null` = back to the file boundary. */
  onCommitStart: (ms: number | null) => void;
  onCommitEnd: (ms: number | null) => void;
  centerLabel?: string;
  onExpand?: () => void;
  /** Rendered in a popup above the cursor while a marker is dragged
   *  (e.g. the video frame under the cursor). */
  dragPreview?: (ms: number) => React.ReactNode;
  /** Slice boundaries (ms) drawn as read-only dashed yellow lines —
   *  edited in the clip editor dock, shown here for context. */
  sliceMarkersMs?: number[];
  /** Current playhead position in file ms (0..durationMs). */
  playheadMs?: number | null;
  /** Whether audio/video is actively playing or auditioning. */
  isPlaying?: boolean;
  /** Called when the operator clicks or drags on the waveform body to move the playhead. */
  onSeekPlayhead?: (ms: number) => void;
  /** Overall trimmed play length (ms). */
  trimmedDurationMs?: number | null;
  /** Live remaining countdown (ms). */
  remainingMs?: number | null;
}) {
  const canvasRef = useRef<HTMLCanvasElement>(null);
  const canvasWidth = useCanvasWidth(canvasRef);
  const [dragging, setDragging] = useState<"start" | "end" | "playhead" | null>(null);
  const [localStartMs, setLocalStartMs] = useState<number | null>(null);
  const [localEndMs, setLocalEndMs] = useState<number | null>(null);
  const [localPlayheadMs, setLocalPlayheadMs] = useState<number | null>(null);
  /** Cursor position during a drag, relative to the canvas (CSS px). */
  const [cursor, setCursor] = useState<{ x: number; width: number } | null>(null);

  useEffect(() => {
    setLocalStartMs(null);
    setLocalEndMs(null);
    setLocalPlayheadMs(null);
  }, [paintKey]);

  useEffect(() => {
    setLocalStartMs(null);
  }, [startMs]);

  useEffect(() => {
    setLocalEndMs(null);
  }, [endMs]);

  const effStartMs = localStartMs ?? startMs ?? 0;
  const effEndMs = localEndMs ?? endMs ?? durationMs;
  const effPlayheadMs = localPlayheadMs ?? playheadMs ?? null;

  // Repaint: background (delegated) then the trim markers and playhead, at devicePixelRatio
  // so single-pixel detail stays crisp on scaled displays.
  useEffect(() => {
    const canvas = canvasRef.current;
    if (!canvas) return;
    const rect = canvas.getBoundingClientRect();
    const W = rect.width || 380;
    const dpr = window.devicePixelRatio || 1;
    canvas.width = Math.round(W * dpr);
    canvas.height = Math.round(height * dpr);
    const ctx = canvas.getContext("2d");
    if (!ctx) return;
    ctx.setTransform(dpr, 0, 0, dpr, 0, 0);

    const startX = durationMs > 0 ? (effStartMs / durationMs) * W : 0;
    const endX = durationMs > 0 ? (effEndMs / durationMs) * W : W;
    paint(ctx, W, height, startX, endX, { startMs: 0, endMs: durationMs });
    for (const m of sliceMarkersMs ?? []) {
      if (durationMs > 0 && m > 0 && m < durationMs) {
        drawSliceLine(ctx, (m / durationMs) * W, height);
      }
    }
    drawMarker(ctx, startX, height, TRIM_START_COLOR);
    drawMarker(ctx, endX, height, TRIM_END_COLOR);
    if (effPlayheadMs != null && durationMs > 0) {
      const clampedPh = Math.max(0, Math.min(effPlayheadMs, durationMs));
      const phX = (clampedPh / durationMs) * W;
      drawPlayhead(ctx, phX, height, isPlaying);
    }
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [paint, paintKey, effStartMs, effEndMs, effPlayheadMs, isPlaying, durationMs, height, canvasWidth,
      (sliceMarkersMs ?? []).join(",")]);

  const xToMs = (clientX: number): number => {
    const canvas = canvasRef.current;
    if (!canvas || durationMs === 0) return 0;
    const rect = canvas.getBoundingClientRect();
    const relX = Math.max(0, Math.min(clientX - rect.left, rect.width));
    return (relX / rect.width) * durationMs;
  };

  const handleMouseDown = (e: React.MouseEvent<HTMLCanvasElement>) => {
    if (durationMs === 0) return;
    const rect = canvasRef.current!.getBoundingClientRect();
    const x = e.clientX - rect.left;
    const W = rect.width;
    const sX = (effStartMs / durationMs) * W;
    const eX = (effEndMs / durationMs) * W;
    if (Math.abs(x - sX) <= Math.abs(x - eX) && Math.abs(x - sX) < 12) {
      setDragging("start");
      setCursor({ x: sX, width: W });
    } else if (Math.abs(x - eX) < 12) {
      setDragging("end");
      setCursor({ x: eX, width: W });
    } else if (onSeekPlayhead) {
      const rawMs = xToMs(e.clientX);
      const clampedMs = Math.max(effStartMs, Math.min(rawMs, effEndMs));
      setDragging("playhead");
      setLocalPlayheadMs(clampedMs);
      setCursor({ x: (clampedMs / durationMs) * W, width: W });
      onSeekPlayhead(clampedMs);
    }
  };

  const handleMouseMove = (e: React.MouseEvent<HTMLCanvasElement>) => {
    if (!dragging) return;
    const ms = xToMs(e.clientX);
    const rect = canvasRef.current!.getBoundingClientRect();
    setCursor({
      x: Math.max(0, Math.min(e.clientX - rect.left, rect.width)),
      width: rect.width,
    });
    if (dragging === "start") {
      setLocalStartMs(Math.max(0, Math.min(ms, effEndMs - 50)));
    } else if (dragging === "end") {
      setLocalEndMs(Math.min(durationMs, Math.max(ms, effStartMs + 50)));
    } else if (dragging === "playhead" && onSeekPlayhead) {
      const clampedMs = Math.max(effStartMs, Math.min(ms, effEndMs));
      setLocalPlayheadMs(clampedMs);
      onSeekPlayhead(clampedMs);
    }
  };

  const handleMouseUp = () => {
    setCursor(null);
    if (!dragging) return;
    if (dragging === "start" && localStartMs !== null) {
      const ms = Math.round(localStartMs);
      const next = ms <= 0 ? null : ms;
      if (next === startMs) {
        setLocalStartMs(null);
      } else {
        onCommitStart(next);
      }
    } else if (dragging === "end" && localEndMs !== null) {
      const ms = Math.round(localEndMs);
      const next = ms >= durationMs ? null : ms;
      if (next === endMs) {
        setLocalEndMs(null);
      } else {
        onCommitEnd(next);
      }
    } else if (dragging === "playhead") {
      setLocalPlayheadMs(null);
    }
    setDragging(null);
  };

  const draggedMs =
    dragging === "start"
      ? effStartMs
      : dragging === "end"
        ? effEndMs
        : effPlayheadMs ?? effStartMs;

  const fmtS = (ms: number) => (ms / 1000).toFixed(3);
  const clipSpanMs = Math.max(0, effEndMs - effStartMs);
  const playLenMs = trimmedDurationMs ?? clipSpanMs;
  const isTrimmed = effStartMs > 0 || (durationMs > 0 && effEndMs < durationMs);

  return (
    <div style={{ marginBottom: 16, position: "relative" }}>
      {/* Scrub preview above the cursor while dragging a marker. */}
      {dragging && cursor && dragPreview && (
        <div
          style={{
            position: "absolute",
            // The canvas sits below the ~20px label row; anchor the popup's
            // bottom just above it. Clamped so it never overflows the strip.
            left: Math.max(105, Math.min(cursor.x, cursor.width - 105)),
            top: 16,
            transform: "translate(-50%, -100%)",
            zIndex: 10,
            pointerEvents: "none",
          }}
        >
          {dragPreview(draggedMs)}
        </div>
      )}
      <div
        style={{
          display: "flex",
          justifyContent: "space-between",
          alignItems: "center",
          fontSize: 11,
          marginBottom: 4,
          color: "var(--wc-text-secondary)",
          fontVariantNumeric: "tabular-nums",
          gap: 6,
          flexWrap: "wrap",
        }}
      >
        <span style={{ color: TRIM_START_COLOR }} title="Trim Start">
          ▶ {fmtS(effStartMs)}s
        </span>
        <span data-testid="trim-strip-len">
          {centerLabel ??
            (durationMs > 0
              ? `Len: ${(playLenMs / 1000).toFixed(2)}s${isTrimmed ? ` (of ${(durationMs / 1000).toFixed(2)}s)` : ""}`
              : "—")}
        </span>
        {effPlayheadMs != null && durationMs > 0 && (
          <span
            data-testid="trim-strip-playhead"
            style={{ color: isPlaying ? PLAYHEAD_COLOR : "var(--wc-text)" }}
            title="Playhead position & remaining countdown"
          >
            ⌚ {(effPlayheadMs / 1000).toFixed(2)}s
            {remainingMs != null ? ` · -${(Math.max(0, remainingMs) / 1000).toFixed(2)}s` : ""}
          </span>
        )}
        <span style={{ color: TRIM_END_COLOR }} title="Trim Stop">
          ■ {fmtS(effEndMs)}s
        </span>
        {onExpand && (
          <button
            onClick={onExpand}
            title="Open waveform editor"
            style={{
              background: "var(--wc-bg-surface)",
              border: "1px solid var(--wc-border-strong)",
              borderRadius: 3,
              color: "var(--wc-text-secondary)",
              cursor: "pointer",
              fontSize: 11,
              padding: "1px 5px",
              lineHeight: 1.4,
            }}
          >
            ⤢
          </button>
        )}
      </div>
      <canvas
        ref={canvasRef}
        style={{
          width: "100%",
          height,
          display: "block",
          borderRadius: 4,
          cursor: dragging ? "ew-resize" : onSeekPlayhead ? "pointer" : "default",
        }}
        onMouseDown={handleMouseDown}
        onMouseMove={handleMouseMove}
        onMouseUp={handleMouseUp}
        onMouseLeave={handleMouseUp}
      />
      <div
        style={{
          fontSize: 10,
          color: "var(--wc-text-faint)",
          marginTop: 3,
          textAlign: "center",
        }}
      >
        {onSeekPlayhead
          ? "Click/drag waveform to move playhead · Drag blue (start) or orange (stop) marker to trim"
          : "Drag blue (start) or orange (end) marker to trim"}
      </div>
    </div>
  );
}
