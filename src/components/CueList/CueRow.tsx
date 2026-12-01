// A single row in the cue list table.

import { memo, useRef, useState } from "react";
import { cueTimeline, timelinePosition } from "../../lib/timeline";
import { PlayheadIndicator } from "./PlayheadIndicator";
import { RunningLed } from "../common/RunningLed";
import { formatStartTimeSeconds, type ColumnDef } from "./columns";
import type { CueColorStyle, CueSummary } from "../../lib/types";
import { useTimingStore } from "../../stores/timingStore";
import { updateCue } from "../../lib/commands";
import { parseClipTimeMs } from "../../lib/timeParse";
import { isOutputPatchRoutable } from "../../lib/batchEdit";
import { DEFAULT_CUE_COLOR_OPACITY, cueRowTextColors, cueRowTintRgba, resolveCueColorHex } from "../../lib/cueColors";

function hasRoutableOutput(cue: CueSummary): boolean {
  if (isOutputPatchRoutable(cue)) return true;
  if (cue.cue_type === "group" && cue.children?.length) {
    return cue.children.some(hasRoutableOutput);
  }
  return false;
}

function parseSeconds(s: string): number | null {
  const colonMatch = /^(\d+):(\d{1,2})(?:\.(\d+))?$/.exec(s.trim());
  if (colonMatch) {
    const mins = parseInt(colonMatch[1], 10);
    const secs = parseInt(colonMatch[2], 10);
    const frac = colonMatch[3] ? parseFloat("0." + colonMatch[3]) : 0;
    return Math.round((mins * 60 + secs + frac) * 1000);
  }
  const n = parseFloat(s.trim());
  return isNaN(n) || n < 0 ? null : Math.round(n * 1000);
}

const INLINE_INPUT_STYLE: React.CSSProperties = {
  width: "100%",
  background: "var(--wc-bg-app)",
  border: "1px solid var(--wc-accent)",
  borderRadius: 3,
  color: "var(--wc-text)",
  fontSize: 12,
  textAlign: "right",
  padding: "0 4px",
  outline: "none",
  boxSizing: "border-box",
  height: "100%",
};

// ---------------------------------------------------------------------------
// Constants
// ---------------------------------------------------------------------------

const CUE_TYPE_ICONS: Record<string, string> = {
  audio: "🔊",
  memo: "📝",
  wait: "⏱",
  group: "📁",
  fade: "📉",
  stop: "⬛",
  video: "🎬",
  image: "🖼",
  osc: "📡",
  midi: "🎹",
  light: "💡",
  mic: "🎤",
  timecode: "🕐",
  text: "🔤",
  camera: "📷",
  devamp: "🔁",
  // Command cues — they act on other cues, so the glyph is the action itself.
  start: "▶",
  pause: "⏸",
  resume: "⏯",
  load: "⏏",
  reset: "⏮",
  goto: "↪",
  arm: "🔓",
  disarm: "🔒",
  script: "⚙",
  midi_file: "🎼",
};

const CONTINUE_LABELS: Record<string, string> = {
  do_not_continue: "—",
  auto_continue: "↓",
  auto_follow: "→",
};

// ---------------------------------------------------------------------------
// Props
// ---------------------------------------------------------------------------

interface Props {
  cue: CueSummary;
  /** Zero-based position of this row in the visible cue list. */
  cueIndex: number;
  /** Pre-built grid style (display, gridTemplateColumns, gap, padding, minWidth). */
  gridStyle: React.CSSProperties;
  visibleDefs: ColumnDef[];
  isSelected: boolean;
  isAtPlayhead: boolean;
  rowHeight?: number;
  isDragOver?: boolean;
  /** True while this cue is being dragged (dims the row). */
  isDragSource?: boolean;
  /** Nesting depth — 0 = top-level, 1 = inside a group, etc. */
  depth?: number;
  /** True if this is a Group cue. */
  isGroup?: boolean;
  /** Whether the group is currently expanded. */
  isGroupExpanded?: boolean;
  /** Toggle the group's expand/collapse state. */
  onToggleExpand?: (id: string) => void;
  /** True when a cue is being dragged over the middle of this group row (drop-into-group). */
  isGroupDropTarget?: boolean;
  /** ID of the parent group, if this cue is a child. Used for within-group insert detection. */
  parentGroupId?: string | null;
  /** Called on mousedown to start a cue drag operation. */
  onCueDragStart: (id: string, index: number, e: React.MouseEvent) => void;
  onClick: (id: string, index: number, parentGroupId: string | null, e: React.MouseEvent) => void;
  onDoubleClick: (cue: CueSummary) => void;
  onContextMenu: (id: string, parentGroupId: string | null, e: React.MouseEvent) => void;
  onRefresh?: () => void;
  /** Opens the inline Output Patch popover anchored to the clicked cell. */
  onOpenOutputPopover?: (cue: CueSummary, anchorRect: DOMRect) => void;
  /** How the cue's colour tag is rendered — left-edge stripe, or the whole row tinted. */
  cueColorStyle?: CueColorStyle;
  /** Opacity / intensity (0..1) for full-row cue background tinting. */
  cueColorOpacity?: number;
  /** Whether the active theme is light mode (adjusts translucent row tint alpha). */
  isLightTheme?: boolean;
}

// ---------------------------------------------------------------------------
// Component
// ---------------------------------------------------------------------------

function CueRowImpl({
  cue,
  cueIndex,
  gridStyle,
  visibleDefs,
  rowHeight = 26,
  isSelected,
  isAtPlayhead,
  isDragOver,
  isDragSource,
  depth = 0,
  isGroup = false,
  isGroupExpanded = false,
  onToggleExpand,
  isGroupDropTarget = false,
  parentGroupId = null,
  onCueDragStart,
  onClick,
  onDoubleClick,
  onContextMenu,
  onRefresh,
  onOpenOutputPopover,
  cueColorStyle = "full_row",
  cueColorOpacity = DEFAULT_CUE_COLOR_OPACITY,
  isLightTheme = false,
}: Props) {
  const timing = useTimingStore((s) => s.timings[cue.id]);

  const [editingCell, setEditingCell] = useState<
    "pre_wait_ms" | "post_wait_ms" | "duration_ms" | "start_time_ms" | "notes" | null
  >(null);
  const [editingValue, setEditingValue] = useState("");
  const editingDoneRef = useRef(false);
  const [outputHover, setOutputHover] = useState(false);

  async function commitInlineEdit() {
    const cell = editingCell;
    if (!cell || editingDoneRef.current) return;
    editingDoneRef.current = true;
    const rawValue = editingValue;
    setEditingCell(null);

    let field: Record<string, unknown>;
    if (cell === "notes") {
      field = { notes: rawValue };
    } else if (cell === "start_time_ms") {
      const parsed = parseClipTimeMs(rawValue);
      if (!parsed.ok) return;
      const nextMs = parsed.ms === null ? null : Math.max(0, parsed.ms);
      try {
        await updateCue(cue.id, { start_time_ms: nextMs });
        onRefresh?.();
      } catch (err) {
        console.error("Failed to update start_time_ms:", err);
      }
      return;
    } else {
      const ms = parseSeconds(rawValue);
      if (ms === null) return;
      if (cell === "pre_wait_ms") field = { pre_wait_ms: ms };
      else if (cell === "post_wait_ms") field = { post_wait_ms: ms };
      else {
        if (cue.cue_type === "wait") field = { wait_duration_ms: ms };
        else if (cue.cue_type === "fade") field = { fade_duration_ms: ms };
        else return;
      }
    }
    try {
      await updateCue(cue.id, field);
      onRefresh?.();
    } catch (err) {
      console.error(err);
    }
  }

  function startEditMs(cell: "pre_wait_ms" | "post_wait_ms" | "duration_ms", currentMs: number) {
    editingDoneRef.current = false;
    setEditingCell(cell);
    setEditingValue((currentMs / 1000).toFixed(1));
  }

  function startEditStartTime() {
    editingDoneRef.current = false;
    setEditingCell("start_time_ms");
    setEditingValue(((cue.start_time_ms ?? 0) / 1000).toFixed(3));
  }

  function startEditNotes() {
    editingDoneRef.current = false;
    setEditingCell("notes");
    setEditingValue(cue.notes ?? "");
  }

  function inlineInput(align: "left" | "right" = "right") {
    return (
      <input
        autoFocus
        value={editingValue}
        onChange={(e) => setEditingValue(e.target.value)}
        onFocus={(e) => e.target.select()}
        onBlur={() => void commitInlineEdit()}
        onKeyDown={(e) => {
          if (e.key === "Enter") { e.preventDefault(); void commitInlineEdit(); }
          if (e.key === "Escape") { e.preventDefault(); editingDoneRef.current = true; setEditingCell(null); }
          e.stopPropagation();
        }}
        onClick={(e) => e.stopPropagation()}
        onMouseDown={(e) => e.stopPropagation()}
        style={{ ...INLINE_INPUT_STYLE, textAlign: align }}
      />
    );
  }

  const isRunning  = cue.state === "running";
  const isPaused   = cue.state === "paused";
  const isDisabled = cue.is_disabled ?? false;
  const isBroken   = cue.is_broken ?? false;
  const isWarning  = cue.is_warning ?? false;

  // One loop iteration when looping (the bar resets each pass), else the whole cue.
  const timeline = cueTimeline(cue);
  const progressPct =
    isRunning && timing && timeline
      ? (timelinePosition(timeline, timing.action_elapsed_ms) / timeline.lengthMs) * 100
      : null;

  const colorAccent = resolveCueColorHex(cue.color) ?? "transparent";
  const fullRowTint =
    cueColorStyle === "full_row" && colorAccent !== "transparent"
      ? cueRowTintRgba(cue.color, { isLight: isLightTheme, selected: isSelected, opacity: cueColorOpacity })
      : null;
  const tintTextColors = fullRowTint
    ? cueRowTextColors(cue.color, { isLight: isLightTheme, selected: isSelected, opacity: cueColorOpacity })
    : null;

  let bg = isGroup ? "var(--wc-bg-group)" : "transparent";
  if (isDragOver) {
    bg = "var(--wc-bg-drag-over)";
  } else if (!fullRowTint) {
    if (isSelected) bg = "var(--wc-accent-dim)";
    else if (isRunning) bg = "var(--wc-bg-running)";
    else if (isPaused) bg = "var(--wc-bg-paused)";
  }

  // Solid background for sticky-right cells (must be opaque to cover scrolled content).
  const stickyBg = fullRowTint
    ? isGroup
      ? "var(--wc-bg-group)"
      : "var(--wc-bg-app)"
    : isRunning
    ? "var(--wc-bg-running)"
    : isPaused
    ? "var(--wc-bg-paused)"
    : isGroup
    ? "var(--wc-bg-group)"
    : "var(--wc-bg-app)";

  const rowBoxShadow = isGroupDropTarget
    ? "inset 0 0 0 2px var(--wc-status-armed)"
    : isDragOver
    ? "inset 0 0 0 1px var(--wc-accent)"
    : isSelected
    ? fullRowTint
      ? "inset 0 0 0 1.5px var(--wc-accent)"
      : "inset 0 0 0 1px var(--wc-accent)"
    : fullRowTint && isRunning
    ? "inset 0 0 0 1.5px var(--wc-status-running)"
    : fullRowTint && isPaused
    ? "inset 0 0 0 1.5px var(--wc-status-paused)"
    : "none";

  const secondaryColColor = tintTextColors
    ? tintTextColors.secondary
    : fullRowTint
    ? "var(--wc-text-on-tint-secondary)"
    : "var(--wc-text-secondary)";
  const mutedColColor = tintTextColors
    ? tintTextColors.secondary
    : fullRowTint
    ? "var(--wc-text-on-tint-secondary)"
    : "var(--wc-text-muted)";

  const rowStyle: React.CSSProperties = {
    ...gridStyle,
    position: "relative",
    alignItems: "center",
    paddingTop: 2,
    paddingBottom: 2,
    paddingLeft: depth > 0 ? `${8 + depth * 20}px` : undefined,
    cursor: isDragSource ? "none" : "pointer",
    userSelect: "none",
    background: isDragSource ? "transparent" : bg,
    borderBottom: isDragSource ? "1px dashed var(--wc-border)"
      : isDragOver ? "1px solid var(--wc-accent)" : "1px solid var(--wc-border)",
    boxShadow: rowBoxShadow,
    fontSize: 13,
    color: isDisabled
      ? tintTextColors?.secondary ?? "var(--wc-text-faint)"
      : tintTextColors?.primary ?? "var(--wc-text)",
    minHeight: rowHeight,
    opacity: isDragSource ? 0.15 : isDisabled ? 0.55 : 1,
    transition: "opacity 0.15s",
  };

  const filename = cue.file_path
    ? cue.file_path.split(/[\\/]/).pop() ?? cue.file_path
    : "";

  // A Memo has no file, so its note takes the Target column — that note is the
  // entire content of the cue, and it is where an imported "[Unconverted …]"
  // placeholder explains itself.
  const targetText = cue.cue_type === "memo" ? cue.memo_text ?? "" : filename;

  const renderCell = (id: string) => {
    switch (id) {
      case "playhead":
        if (isGroup) {
          return (
            <div style={{ display: "flex", justifyContent: "space-between", alignItems: "center", width: "100%", height: "100%", paddingLeft: 6 }}>
              <PlayheadIndicator visible={isAtPlayhead} />
              <button
                style={{
                  background: "none", border: "none", cursor: "pointer",
                  color: mutedColColor, fontSize: 10, padding: "0 4px",
                  lineHeight: 1, display: "flex", alignItems: "center",
                  flexShrink: 0,
                }}
                onMouseDown={(e) => e.stopPropagation()}
                onClick={(e) => { e.stopPropagation(); onToggleExpand?.(cue.id); }}
              >
                {isGroupExpanded ? "▼" : "▶"}
              </button>
            </div>
          );
        }
        return (
          <div style={{ display: "flex", justifyContent: "flex-start", alignItems: "center", width: "100%", height: "100%", paddingLeft: 6 }}>
            <PlayheadIndicator visible={isAtPlayhead} />
          </div>
        );

      case "led":
        return (
          <div style={{ display: "flex", alignItems: "center", justifyContent: "center", height: "100%" }}>
            {isRunning && <RunningLed />}
          </div>
        );

      case "number":
        return (
          <span style={{ fontFamily: "monospace", color: secondaryColColor }}>
            {cue.number ?? ""}
          </span>
        );

      case "name":
        return (
          <div style={{ position: "relative", overflow: "hidden", minWidth: 0 }}>
            {progressPct !== null && (
              <div
                style={{
                  position: "absolute",
                  inset: 0,
                  transform: `scaleX(${progressPct / 100})`,
                  transformOrigin: "left",
                  background: "var(--wc-progress-fill)",
                  pointerEvents: "none",
                  zIndex: 0,
                }}
              />
            )}
            <span
              style={{
                position: "relative",
                zIndex: 1,
                display: "flex",
                alignItems: "center",
                gap: 5,
                overflow: "hidden",
                paddingLeft: 5,
              }}
            >
              {isBroken && (
                <span title="Media file missing" style={{ color: "var(--wc-status-danger)", flexShrink: 0, fontSize: 11, fontWeight: 700 }}>!</span>
              )}
              {isWarning && !isBroken && (
                <span title={cue.warning_message ?? "Warning"} style={{ color: "var(--wc-status-warning)", flexShrink: 0, fontSize: 11, fontWeight: 700 }}>⚠</span>
              )}
              {isDisabled && (
                <span title="Disabled" style={{ color: "var(--wc-text-faint)", flexShrink: 0, fontSize: 10 }}>off</span>
              )}
              <span style={{ overflow: "hidden", textOverflow: "ellipsis", whiteSpace: "nowrap", textDecoration: isDisabled ? "line-through" : "none" }}>
                {cue.name}
              </span>
            </span>
          </div>
        );

      case "target":
        return (
          <span
            style={{
              display: "block",
              overflow: "hidden",
              textOverflow: "ellipsis",
              whiteSpace: "nowrap",
              color: mutedColColor,
              fontSize: 12,
              paddingLeft: 5,
            }}
            title={targetText}
          >
            {targetText}
          </span>
        );

      case "output": {
        const outputInteractive = Boolean(onOpenOutputPopover) && hasRoutableOutput(cue);
        if (!outputInteractive) {
          return (
            <span
              style={{
                display: "block",
                overflow: "hidden",
                textOverflow: "ellipsis",
                whiteSpace: "nowrap",
                color: mutedColColor,
                fontSize: 12,
                paddingLeft: 5,
              }}
            >
              {cue.output_patch_name ?? ""}
            </span>
          );
        }
        return (
          <div
            title={cue.output_patch_name ? `${cue.output_patch_name} — click to change output patch` : "Change output patch"}
            onMouseEnter={() => setOutputHover(true)}
            onMouseLeave={() => setOutputHover(false)}
            onClick={(e) => {
              if (e.shiftKey || e.ctrlKey || e.metaKey) return;
              if (isSelected) {
                e.stopPropagation();
                onOpenOutputPopover?.(cue, e.currentTarget.getBoundingClientRect());
              }
            }}
            onDoubleClick={(e) => {
              e.stopPropagation();
              onOpenOutputPopover?.(cue, e.currentTarget.getBoundingClientRect());
            }}
            style={{
              display: "flex",
              alignItems: "center",
              justifyContent: "space-between",
              gap: 2,
              height: "100%",
              paddingLeft: 5,
              paddingRight: 2,
              borderRadius: 3,
              background: outputHover ? "var(--wc-bg-hover)" : "transparent",
              transition: "background 0.1s",
              overflow: "hidden",
            }}
          >
            <span
              style={{
                flex: 1,
                minWidth: 0,
                overflow: "hidden",
                textOverflow: "ellipsis",
                whiteSpace: "nowrap",
                color: outputHover ? "var(--wc-text)" : mutedColColor,
                fontSize: 12,
              }}
            >
              {cue.output_patch_name ?? ""}
            </span>
            <button
              type="button"
              tabIndex={-1}
              aria-label="Change output patch"
              title="Change output patch"
              onMouseDown={(e) => e.stopPropagation()}
              onClick={(e) => {
                e.stopPropagation();
                const cellRect =
                  e.currentTarget.parentElement?.getBoundingClientRect() ??
                  e.currentTarget.getBoundingClientRect();
                onOpenOutputPopover?.(cue, cellRect);
              }}
              onDoubleClick={(e) => e.stopPropagation()}
              style={{
                flexShrink: 0,
                background: "none",
                border: "none",
                padding: "0 3px",
                margin: 0,
                cursor: "pointer",
                color: outputHover ? "var(--wc-text)" : mutedColColor,
                opacity: outputHover || isSelected ? 0.9 : 0.45,
                fontSize: 10,
                lineHeight: 1,
                display: "flex",
                alignItems: "center",
                height: "100%",
              }}
            >
              ▾
            </button>
          </div>
        );
      }

      case "start_time": {
        const formatted = formatStartTimeSeconds(cue.start_time_ms, cue.cue_type);
        if (!formatted) return null;
        if (editingCell === "start_time_ms") return inlineInput();
        const hasStandbyPlayhead =
          cue.cue_type === "audio" &&
          cue.playhead_time_ms != null &&
          cue.playhead_time_ms > (cue.start_time_ms ?? 0);
        const tooltip = hasStandbyPlayhead
          ? `${formatted.tooltip}\nStandby playhead: ${(cue.playhead_time_ms! / 1000).toFixed(3)}s (GO starts here)`
          : formatted.tooltip;
        return (
          <div
            title={tooltip}
            onDoubleClick={(e) => {
              e.stopPropagation();
              startEditStartTime();
            }}
            style={{
              display: "flex",
              alignItems: "center",
              justifyContent: "flex-end",
              gap: 4,
              height: "100%",
              paddingRight: 8,
              cursor: "text",
              fontSize: 12,
              fontVariantNumeric: "tabular-nums",
              color: formatted.isZero
                ? (tintTextColors?.secondary ?? "var(--wc-text-faint)")
                : (tintTextColors?.primary ?? "var(--wc-text)"),
            }}
          >
            {hasStandbyPlayhead && (
              <span
                aria-hidden="true"
                style={{ color: "var(--wc-status-armed)", fontSize: 12, lineHeight: 1, flexShrink: 0 }}
              >
                •
              </span>
            )}
            <span>{formatted.text}</span>
          </div>
        );
      }

      case "type":
        return (
          <span style={{ display: "block", textAlign: "center" }}>
            {CUE_TYPE_ICONS[cue.cue_type] ?? "?"}
          </span>
        );

      case "pre_wait":
        if (editingCell === "pre_wait_ms") return inlineInput();
        return (
          <div
            onDoubleClick={(e) => { e.stopPropagation(); startEditMs("pre_wait_ms", cue.pre_wait_ms ?? 0); }}
            style={{ display: "flex", alignItems: "center", justifyContent: "flex-end", height: "100%", paddingRight: 8, cursor: "text", color: secondaryColColor, fontSize: 12 }}
          >
            {cue.pre_wait_ms ? `${(cue.pre_wait_ms / 1000).toFixed(1)}s` : ""}
          </div>
        );

      case "duration": {
        const canEdit = cue.cue_type === "wait" || cue.cue_type === "fade";
        if (editingCell === "duration_ms") return inlineInput();
        return (
          <div
            onDoubleClick={canEdit ? (e) => { e.stopPropagation(); startEditMs("duration_ms", cue.duration_ms ?? 0); } : undefined}
            style={{ display: "flex", alignItems: "center", justifyContent: "flex-end", height: "100%", paddingRight: 8, cursor: canEdit ? "text" : "default", color: cue.is_loading ? "var(--wc-status-warning)" : secondaryColColor, fontSize: 12 }}
          >
            {cue.is_loading
              ? "Loading…"
              : cue.duration_ms != null
                ? `${(cue.duration_ms / 1000).toFixed(1)}s`
                : ""}
          </div>
        );
      }

      case "post_wait":
        if (editingCell === "post_wait_ms") return inlineInput();
        return (
          <div
            onDoubleClick={(e) => { e.stopPropagation(); startEditMs("post_wait_ms", cue.post_wait_ms ?? 0); }}
            style={{ display: "flex", alignItems: "center", justifyContent: "flex-end", height: "100%", paddingRight: 8, cursor: "text", color: secondaryColColor, fontSize: 12 }}
          >
            {cue.post_wait_ms ? `${(cue.post_wait_ms / 1000).toFixed(1)}s` : ""}
          </div>
        );

      case "continue":
        return (
          <span style={{ display: "block", textAlign: "center", color: mutedColColor }}>
            {CONTINUE_LABELS[cue.continue_mode] ?? ""}
          </span>
        );

      case "notes":
        if (editingCell === "notes") return inlineInput("left");
        return (
          <div
            title={cue.notes || undefined}
            onDoubleClick={(e) => { e.stopPropagation(); startEditNotes(); }}
            style={{
              display: "flex", alignItems: "center",
              height: "100%", paddingLeft: 5,
              overflow: "hidden", cursor: "text",
              color: mutedColColor, fontSize: 12,
            }}
          >
            <span style={{ overflow: "hidden", textOverflow: "ellipsis", whiteSpace: "nowrap" }}>
              {cue.notes || ""}
            </span>
          </div>
        );

      default:
        return null;
    }
  };

  return (
    <div
      style={rowStyle}
      data-cue-id={cue.id}
      data-cue-index={cueIndex}
      data-is-group={isGroup ? "true" : undefined}
      data-cue-depth={depth}
      data-parent-group-id={parentGroupId ?? undefined}
      onMouseDown={(e) => onCueDragStart(cue.id, cueIndex, e)}
      onClick={(e) => onClick(cue.id, cueIndex, parentGroupId ?? null, e)}
      onDoubleClick={() => onDoubleClick(cue)}
      onContextMenu={(e) => onContextMenu(cue.id, parentGroupId ?? null, e)}
    >
      {/* Translucent full-row color wash (zIndex 0) — strictly below accent bar & cells */}
      {!isDragSource && fullRowTint && (
        <div
          style={{
            position: "absolute",
            inset: 0,
            background: fullRowTint,
            pointerEvents: "none",
            zIndex: 0,
          }}
        />
      )}
      {/* Color indicator strip — shifts right with nesting depth (4 px per level).
          Always drawn — "full row" adds a background tint on top of this, it
          doesn't replace it. */}
      <div
        style={{
          position: "absolute",
          left: depth * 4,
          top: 0,
          bottom: 0,
          width: 4,
          background: colorAccent,
          pointerEvents: "none",
          zIndex: 1,
        }}
      />
      {visibleDefs.map((col) => (
        <div
          key={col.id}
          style={col.stickyRight ? {
            position: "sticky",
            right: 0,
            zIndex: 2,
            backgroundColor: stickyBg,
            backgroundImage: fullRowTint ? `linear-gradient(${fullRowTint}, ${fullRowTint})` : undefined,
            boxShadow: "-4px 0 8px rgba(0,0,0,0.18)",
            alignSelf: "stretch",
          } : {
            minWidth: 0,
            overflow: "hidden",
            position: "relative",
            zIndex: 2,
            alignSelf: "stretch",
          }}
        >
          {renderCell(col.id)}
        </div>
      ))}
    </div>
  );
}

// Memoized: with stable props from CueListView (all callbacks + gridStyle are
// stable), a large cue list only re-renders the rows whose data actually
// changed, instead of all of them on every state/selection change.
export const CueRow = memo(CueRowImpl);
