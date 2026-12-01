// Main cue list table — resizable / hideable / reorderable columns,
// playhead indicator, file drag-drop, and cue context menu.
//
// Layout: the header strip and the rows area share the same gridTemplateColumns
// string (all pixel widths, no fr). Horizontal overflow is handled by a
// scroll-sync pair: the rows container has overflow:auto and scrolls freely;
// the header container has its scrollbar hidden and its scrollLeft is kept in
// sync via an onScroll handler. This way the header always aligns with the
// rows regardless of window width.

import { useEffect, useRef, useState, useMemo, useCallback, Fragment } from "react";
import { getCurrentWindow } from "@tauri-apps/api/window";
import { useWorkspaceStore } from "../../stores/workspaceStore";
import { CueRow } from "./CueRow";
import { CueContextMenu, type CueContextMenuState } from "./CueContextMenu";
import { OutputPatchPopover } from "./OutputPatchPopover";
import { basenameNoExt, cueTypeForPath, isMediaPath, setFileForCue, type MediaCueType } from "./cueCatalog";
import {
  DEFAULT_COLUMNS,
  buildGridCols,
  getVisibleDefs,
  loadColumnConfig,
  saveColumnConfig,
  type ColumnConfig,
  type ColumnDef,
  type ColumnId,
} from "./columns";
import type { CueColorStyle, CueSummary, OutputPatch } from "../../lib/types";
import {
  expandOutputPatchTargets,
  summarizeSelectionPatch,
  type SelectionPatchSummary,
} from "../../lib/batchEdit";
import { setSelectionOutputPatch } from "../../lib/cueOperations";
import {
  addCue,
  moveCue,
  moveCues,
  addCueToGroup,
  moveToTopLevel,
  setPlayhead,
  updateCue,
} from "../../lib/commands";
import { DEFAULT_CUE_COLOR_OPACITY, cueRowTextColors, cueRowTintRgba, resolveCueColorHex, useIsLightTheme } from "../../lib/cueColors";

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

/** Compute the set of child cue IDs that should show the inner playhead indicator.
 *
 * Rules per group mode:
 * - Sequential (at outer playhead, Standby): show first child (previews what fires on GO).
 * - Sequential (running): show `active_child_id` (the next child that fires on GO).
 * - Simultaneous (at outer playhead OR running): show all direct children.
 *
 * `outerPlayheadId` is the ID of the cue currently at the outer playhead. */
function computeInnerPlayheadIds(cues: CueSummary[], outerPlayheadId: string | null): Set<string> {
  const result = new Set<string>();
  for (const cue of cues) {
    if (cue.cue_type === "group") {
      const isAtPlayhead = cue.id === outerPlayheadId;
      const isRunning = cue.state === "running";

      if (cue.group_mode === "sequential" || cue.group_mode === "playlist") {
        // active_child_id is the child a GO fires next, in every state. Show it
        // whenever the group is running or parked at the outer playhead, so a
        // child the user parked the Playhead on is highlighted — not just the first.
        // Playlist behaves like Sequential here; Start Random has no armed child.
        if ((isRunning || isAtPlayhead) && cue.active_child_id) {
          result.add(cue.active_child_id);
        }
      } else if (cue.group_mode === "simultaneous") {
        if (isAtPlayhead || isRunning) {
          // All children will fire (or are firing) — show playhead on all.
          for (const child of cue.children ?? []) {
            result.add(child.id);
          }
        }
      }
    }
    if (cue.children?.length) {
      computeInnerPlayheadIds(cue.children, outerPlayheadId).forEach((id) => result.add(id));
    }
  }
  return result;
}

// ---------------------------------------------------------------------------
// Column visibility menu (shown on header right-click)
// ---------------------------------------------------------------------------

function ColumnMenu({
  config,
  pos,
  onToggle,
  onClose,
}: {
  config: ColumnConfig;
  pos: { x: number; y: number };
  onToggle: (id: ColumnId, visible: boolean) => void;
  onClose: () => void;
}) {
  useEffect(() => {
    const onKeyDown = (e: KeyboardEvent) => {
      if (e.key === "Escape") {
        e.preventDefault();
        e.stopPropagation();
        onClose();
      }
    };
    document.addEventListener("keydown", onKeyDown, true);
    return () => document.removeEventListener("keydown", onKeyDown, true);
  }, [onClose]);

  const items = config.order
    .map((id) => DEFAULT_COLUMNS.find((d) => d.id === id)!)
    .filter((d) => d && !d.fixed);

  const menuW = 200;
  const left = Math.max(8, Math.min(pos.x, window.innerWidth - menuW - 8));
  const top  = Math.max(8, Math.min(pos.y, window.innerHeight - items.length * 30 - 50));

  return (
    <>
      <div style={{ position: "fixed", inset: 0, zIndex: 9998 }} onClick={onClose} />
      <div
        style={{
          position: "fixed", left, top,
          background: "var(--wc-bg-surface)", border: "1px solid var(--wc-border-strong)",
          borderRadius: 6, padding: "6px 0", zIndex: 9999,
          minWidth: menuW, boxShadow: "var(--wc-shadow-menu)",
        }}
      >
        <div style={{ padding: "2px 12px 6px", fontSize: 10, color: "var(--wc-text-muted)", textTransform: "uppercase", letterSpacing: "0.05em" }}>
          Columns
        </div>
        {items.map((d) => (
          <label
            key={d.id}
            style={{
              display: "flex", alignItems: "center", gap: 8,
              padding: "5px 12px", cursor: "pointer",
              fontSize: 12, color: "var(--wc-text)", userSelect: "none",
            }}
          >
            <input
              type="checkbox"
              checked={!config.hidden[d.id]}
              onChange={(e) => onToggle(d.id, e.target.checked)}
              style={{ accentColor: "var(--wc-accent)" }}
            />
            {d.menuLabel ?? (d.label || d.id.replace(/_/g, " "))}
          </label>
        ))}
      </div>
    </>
  );
}

function formatPatchSummaryLabel(
  summary: SelectionPatchSummary,
  patches: OutputPatch[],
  defaultPatchId: string | null,
): string {
  if (summary.kind === "mixed") return "Mixed";
  if (summary.kind === "uniform") {
    if (summary.patchId === null) {
      const defPatch = defaultPatchId ? patches.find((p) => p.id === defaultPatchId) : undefined;
      return defPatch ? `Default (${defPatch.name})` : "Default";
    }
    const found = patches.find((p) => p.id === summary.patchId);
    return found ? found.name : "Unknown Patch";
  }
  return "Default";
}

// ---------------------------------------------------------------------------
// RowGhost — floating row card that follows the cursor during cue reorder
// ---------------------------------------------------------------------------

const ROW_GHOST_ICONS: Record<string, string> = {
  audio: "🔊", memo: "📝", wait: "⏱", group: "📁", fade: "📉",
  stop: "⬛", video: "🎬", image: "🖼", osc: "📡", midi: "🎹",
  light: "💡", mic: "🎤", timecode: "🕐", text: "🔤",
};

function RowGhost({
  cue,
  x,
  y,
  rotation,
  isLightTheme,
  cueColorStyle = "full_row",
  cueColorOpacity = DEFAULT_CUE_COLOR_OPACITY,
}: {
  cue: CueSummary;
  x: number;
  y: number;
  rotation: number;
  isLightTheme: boolean;
  cueColorStyle?: CueColorStyle;
  cueColorOpacity?: number;
}) {
  const accent = resolveCueColorHex(cue.color);
  const hasColor = accent !== null;
  const tint =
    cueColorStyle === "full_row"
      ? cueRowTintRgba(cue.color, { isLight: isLightTheme, opacity: cueColorOpacity })
      : null;
  const textColors = tint
    ? cueRowTextColors(cue.color, { isLight: isLightTheme, opacity: cueColorOpacity })
    : null;
  return (
    <div
      className="wc-drag-ghost"
      style={{
        position: "fixed", left: x, top: y,
        width: 320, height: 36,
        transform: `translate(-40px, -50%) rotate(${rotation.toFixed(2)}deg) scale(1.04)`,
        pointerEvents: "none", zIndex: 99999,
        backgroundColor: "var(--wc-bg-surface)",
        backgroundImage: tint ? `linear-gradient(${tint}, ${tint})` : undefined,
        border: "1px solid var(--wc-border-strong)",
        borderRadius: 6,
        display: "flex", alignItems: "center",
        overflow: "hidden",
        boxShadow: "var(--wc-shadow-modal)",
        color: textColors?.primary ?? "var(--wc-text)",
      }}
    >
      {hasColor && (
        <div style={{ width: 4, alignSelf: "stretch", background: accent, flexShrink: 0 }} />
      )}
      <span style={{
        fontSize: 10, color: textColors?.secondary ?? "var(--wc-text-faint)", fontFamily: "monospace",
        padding: "0 8px", flexShrink: 0, minWidth: 36, textAlign: "right",
      }}>
        {cue.number ?? "–"}
      </span>
      <span style={{ fontSize: 11, flexShrink: 0, marginRight: 6 }}>
        {ROW_GHOST_ICONS[cue.cue_type] ?? ""}
      </span>
      <span style={{
        fontSize: 13, fontWeight: 600, color: "var(--wc-text)",
        overflow: "hidden", textOverflow: "ellipsis", whiteSpace: "nowrap", flex: 1,
      }}>
        {cue.name || "(untitled)"}
      </span>
    </div>
  );
}

// ---------------------------------------------------------------------------
// HiDPI & drag-drop helpers (exported for unit tests)
// ---------------------------------------------------------------------------

export interface DropNotice {
  level: "warning" | "error";
  title: string;
  message: string;
}

export interface RectLike {
  left: number;
  right: number;
  top: number;
  bottom: number;
}

export interface CueListRowHit {
  cueId: string;
  cueIndex: number;
  isGroup: boolean;
  rect: RectLike;
}

export interface CueListDropTarget {
  inBounds: boolean;
  insertIdx: number | null;
  assignId: string | null;
  groupId: string | null;
}

export interface FlatCueItem {
  cue: CueSummary;
  depth: number;
  parentGroupId: string | null;
}

export interface CueListDropDeps {
  addCue: (cueType: MediaCueType, position: number) => Promise<string>;
  setFileForCue: (cueType: MediaCueType, cueId: string, path: string) => Promise<void>;
  updateCue: (cueId: string, properties: Record<string, unknown>) => Promise<void>;
  addCueToGroup: (cueId: string, groupId: string, position: number) => Promise<void>;
}

const DEFAULT_CUE_LIST_DROP_DEPS: CueListDropDeps = {
  addCue,
  setFileForCue,
  updateCue,
  addCueToGroup,
};

export function getDevicePixelRatio(): number {
  if (typeof window === "undefined") return 1;
  const dpr = window.devicePixelRatio;
  return typeof dpr === "number" && Number.isFinite(dpr) && dpr > 0 ? dpr : 1;
}

export function physicalToLogical(
  pos: { x: number; y: number },
  dpr = getDevicePixelRatio(),
): { x: number; y: number } {
  const safeDpr = typeof dpr === "number" && Number.isFinite(dpr) && dpr > 0 ? dpr : 1;
  return { x: pos.x / safeDpr, y: pos.y / safeDpr };
}

export function resolveFileDragTarget(
  physPos: { x: number; y: number },
  containerRect: RectLike,
  rows: CueListRowHit[],
  flatLength: number,
  dpr = getDevicePixelRatio(),
): CueListDropTarget {
  const { x: logicalX, y: logicalY } = physicalToLogical(physPos, dpr);
  if (
    logicalX < containerRect.left ||
    logicalX > containerRect.right ||
    logicalY < containerRect.top ||
    logicalY > containerRect.bottom
  ) {
    return { inBounds: false, insertIdx: null, assignId: null, groupId: null };
  }

  // Cursor in the top/bottom 8 logical px of a row → insert line.
  // Cursor in the middle of a non-group row → assign/replace that cue.
  // Cursor in the middle of a group row → drop into the group.
  const EDGE_PX = 8;
  for (const row of rows) {
    if (logicalY < row.rect.top) {
      return { inBounds: true, insertIdx: row.cueIndex, assignId: null, groupId: null };
    }
    if (logicalY < row.rect.bottom) {
      const idx = row.cueIndex;
      if (logicalY - row.rect.top < EDGE_PX) {
        return { inBounds: true, insertIdx: idx >= 0 ? idx : 0, assignId: null, groupId: null };
      }
      if (row.rect.bottom - logicalY < EDGE_PX) {
        return {
          inBounds: true,
          insertIdx: idx >= 0 ? idx + 1 : flatLength,
          assignId: null,
          groupId: null,
        };
      }
      if (row.isGroup) {
        return { inBounds: true, insertIdx: null, assignId: null, groupId: row.cueId };
      }
      return { inBounds: true, insertIdx: null, assignId: row.cueId, groupId: null };
    }
  }
  return { inBounds: true, insertIdx: flatLength, assignId: null, groupId: null };
}

export function resolveCueListInsertPlan(
  flatItems: FlatCueItem[],
  insertIdx: number,
): { kind: "group"; groupId: string; position: number } | { kind: "top_level"; position: number } {
  const clamped = Math.max(0, Math.min(insertIdx, flatItems.length));
  const itemAt = clamped < flatItems.length ? flatItems[clamped] : null;
  if (itemAt?.parentGroupId) {
    const groupId = itemAt.parentGroupId;
    let position = 0;
    for (let i = 0; i < clamped; i++) {
      if (flatItems[i].parentGroupId === groupId) position++;
    }
    return { kind: "group", groupId, position };
  }
  let position = 0;
  for (let i = 0; i < clamped; i++) {
    if (flatItems[i].parentGroupId === null) position++;
  }
  return { kind: "top_level", position };
}

function findCueRecursiveById(cues: CueSummary[], id: string): CueSummary | undefined {
  for (const cue of cues) {
    if (cue.id === id) return cue;
    if (cue.children?.length) {
      const found = findCueRecursiveById(cue.children, id);
      if (found) return found;
    }
  }
  return undefined;
}

function fileBaseName(p: string): string {
  return p.split(/[\\/]/).pop() ?? p;
}

function summarizeFileList(paths: string[], maxNames = 3): string {
  const names = paths.map(fileBaseName);
  if (names.length <= maxNames) return names.join(", ");
  return `${names.slice(0, maxNames).join(", ")}, and ${names.length - maxNames} more`;
}

export async function executeCueListFileDrop({
  paths,
  target,
  cues,
  flatItems,
  deps = DEFAULT_CUE_LIST_DROP_DEPS,
  onSelectCueId,
  onRefresh,
  onDropNotice,
}: {
  paths: string[];
  target: CueListDropTarget;
  cues: CueSummary[];
  flatItems: FlatCueItem[];
  deps?: CueListDropDeps;
  onSelectCueId: (id: string) => void;
  onRefresh: () => void | Promise<void>;
  onDropNotice?: (notice: DropNotice) => void;
}): Promise<void> {
  if (!target.inBounds) return;

  const mediaPaths = paths.filter(isMediaPath);
  const rejectedPaths = paths.filter((p) => !isMediaPath(p));

  if (rejectedPaths.length > 0) {
    onDropNotice?.({
      level: "warning",
      title: mediaPaths.length === 0 ? "Unsupported file type" : "Some dropped files were skipped",
      message: `Skipped unsupported file(s): ${summarizeFileList(rejectedPaths)}`,
    });
  }
  if (mediaPaths.length === 0) return;

  const failures: { file: string; error: string }[] = [];
  let lastCreatedId: string | null = null;
  let didMutate = false;

  const createNewCue = async (
    filePath: string,
    insertPos: number,
    targetGroupId: string | null,
    groupChildPos: number,
  ): Promise<boolean> => {
    const cueType = cueTypeForPath(filePath);
    try {
      const newId = await deps.addCue(cueType, insertPos);
      didMutate = true;
      await deps.setFileForCue(cueType, newId, filePath);
      await deps.updateCue(newId, { name: basenameNoExt(filePath) });
      if (targetGroupId !== null) {
        await deps.addCueToGroup(newId, targetGroupId, groupChildPos);
      }
      lastCreatedId = newId;
      return true;
    } catch (err) {
      failures.push({ file: fileBaseName(filePath), error: String(err) });
      return false;
    }
  };

  if (target.groupId) {
    for (const p of mediaPaths) {
      await createNewCue(p, -1, target.groupId, -1);
    }
  } else if (target.insertIdx !== null) {
    const plan = resolveCueListInsertPlan(flatItems, target.insertIdx);
    if (plan.kind === "group") {
      let childPos = plan.position;
      for (const p of mediaPaths) {
        if (await createNewCue(p, -1, plan.groupId, childPos)) {
          childPos++;
        }
      }
    } else {
      let topPos = plan.position;
      for (const p of mediaPaths) {
        if (await createNewCue(p, topPos, null, -1)) {
          topPos++;
        }
      }
    }
  } else if (target.assignId && mediaPaths.length === 1) {
    const p = mediaPaths[0];
    const cueType = cueTypeForPath(p);
    const targetCue =
      flatItems.find((fi) => fi.cue.id === target.assignId)?.cue ??
      findCueRecursiveById(cues, target.assignId);
    if (targetCue?.cue_type === cueType) {
      try {
        await deps.setFileForCue(cueType, target.assignId, p);
        didMutate = true;
      } catch (err) {
        failures.push({ file: fileBaseName(p), error: String(err) });
      }
    } else {
      await createNewCue(p, -1, null, -1);
    }
  } else {
    for (const p of mediaPaths) {
      await createNewCue(p, -1, null, -1);
    }
  }

  if (lastCreatedId) {
    onSelectCueId(lastCreatedId);
  }
  if (didMutate) {
    await onRefresh();
  }
  if (failures.length > 0) {
    const details = failures
      .slice(0, 3)
      .map((f) => `${f.file}: ${f.error}`)
      .join(" | ");
    const suffix = failures.length > 3 ? ` (+${failures.length - 3} more)` : "";
    onDropNotice?.({
      level: "error",
      title:
        failures.length === 1
          ? "Failed to import dropped file"
          : `Failed to import ${failures.length} dropped files`,
      message: `${details}${suffix}`,
    });
  }
}

// ---------------------------------------------------------------------------
// Main component
// ---------------------------------------------------------------------------

interface Props {
  onCueDoubleClick: (cue: CueSummary) => void;
  onRefresh: () => void | Promise<void>;
  onDropNotice?: (notice: DropNotice) => void;
}

export function CueListView({ onCueDoubleClick, onRefresh, onDropNotice }: Props) {
  const {
    cues, selectedCueId, selectedCueIds, playheadCueId,
    setSelectedCueId, setSelectedCueIds, setPlayheadCueId, generalPrefs, displayPrefs,
    outputPatches, defaultOutputPatchId, refreshOutputPatches,
  } = useWorkspaceStore();
  const isLightTheme = useIsLightTheme();

  useEffect(() => {
    if (outputPatches.length === 0) {
      void refreshOutputPatches();
    }
  }, []); // eslint-disable-line react-hooks/exhaustive-deps

  const rowHeight = generalPrefs.cue_row_height === "compact" ? 22
    : generalPrefs.cue_row_height === "tall" ? 32
    : 26;

  // Auto-scroll to playhead when it moves
  useEffect(() => {
    if (!generalPrefs.auto_scroll_to_playhead || !playheadCueId) return;
    const el = rowsScrollRef.current?.querySelector(`[data-cue-id="${playheadCueId}"]`);
    if (el) el.scrollIntoView({ block: "nearest" });
  }, [playheadCueId, generalPrefs.auto_scroll_to_playhead]);

  // ---------- Column config ----------
  const [colConfig, setColConfig] = useState<ColumnConfig>(loadColumnConfig);
  const [colMenuPos, setColMenuPos] = useState<{ x: number; y: number } | null>(null);
  const [colPickerHover, setColPickerHover] = useState(false);
  const [draggingColId, setDraggingColId] = useState<ColumnId | null>(null);
  const [hoveredResizeId, setHoveredResizeId] = useState<ColumnId | null>(null);

  // ---------- Output patch popover state ----------
  const [outputPopover, setOutputPopover] = useState<{
    anchorRect: DOMRect;
    targetIds: string[];
    summary: SelectionPatchSummary;
    headerLabel: string;
  } | null>(null);

  // ---------- Group expand/collapse ----------
  const [expandedGroupIds, setExpandedGroupIds] = useState<Set<string>>(new Set());

  function toggleGroupExpand(groupId: string) {
    setExpandedGroupIds(prev => {
      const next = new Set(prev);
      if (next.has(groupId)) next.delete(groupId);
      else next.add(groupId);
      return next;
    });
  }

  // Flatten nested cue tree into a display list respecting expansion state.
  const flatItems = useMemo(() => {
    function flatten(
      src: CueSummary[],
      depth: number,
      parentGroupId: string | null,
    ): Array<{ cue: CueSummary; depth: number; parentGroupId: string | null }> {
      const result: Array<{ cue: CueSummary; depth: number; parentGroupId: string | null }> = [];
      for (const cue of src) {
        result.push({ cue, depth, parentGroupId });
        if (cue.cue_type === "group" && expandedGroupIds.has(cue.id) && cue.children?.length) {
          result.push(...flatten(cue.children, depth + 1, cue.id));
        }
      }
      return result;
    }
    return flatten(cues, 0, null);
  }, [cues, expandedGroupIds]);

  // Inner playhead IDs — children shown with the playhead indicator because
  // their parent group is running and they are the active child (sequential)
  // or all children (simultaneous).
  const innerPlayheadIds = useMemo(
    () => computeInnerPlayheadIds(cues, playheadCueId ?? null),
    [cues, playheadCueId],
  );

  // ---------- Multi-selection anchors ----------
  // anchorCueIdRef: the fixed end of a range selection (set by plain click / plain arrow).
  // selectionEndRef: the moving end (updated by shift+click / shift+arrow).
  const anchorCueIdRef = useRef<string | null>(null);
  const selectionEndRef = useRef<string | null>(null);
  const selectedCueSet = useMemo(() => new Set(selectedCueIds), [selectedCueIds]);

  useEffect(() => { saveColumnConfig(colConfig); }, [colConfig]);

  const visibleDefs = useMemo(() => getVisibleDefs(colConfig), [colConfig]);
  const gridCols    = useMemo(() => buildGridCols(visibleDefs, colConfig), [visibleDefs, colConfig]);

  const setColConfigRef = useRef(setColConfig);
  setColConfigRef.current = setColConfig;

  // ---------- Cue drag-and-drop state ----------
  const [draggingCueId,     setDraggingCueId]     = useState<string | null>(null);
  const [dropInsertIndex,   setDropInsertIndex]    = useState<number | null>(null);
  const [dropTargetGroupId, setDropTargetGroupId] = useState<string | null>(null);
  const [ghostState, setGhostState] = useState<{ x: number; y: number; rotation: number } | null>(null);
  const prevMouseXRef  = useRef<number | null>(null);
  const smoothedVelRef = useRef(0);

  // ---------- New-cue drag state (toolbar buttons dragged into list) ----------
  // Driven by a CustomEvent "inkue:cue-drag-start" dispatched by external buttons.
  const [newCueDragType,     setNewCueDragType]     = useState<import("../../lib/types").CueType | null>(null);
  const [newCueDragInsertIdx, setNewCueDragInsertIdx] = useState<number | null>(null);

  const newCueDragRef = useRef<{
    cueType: import("../../lib/types").CueType;
    startX: number;
    startY: number;
    active: boolean;
    insertIdx: number | null;
  } | null>(null);

  // Keep fresh refs so stale useEffect closures read current callbacks.
  const onRefreshRef = useRef(onRefresh);
  useEffect(() => { onRefreshRef.current = onRefresh; }, [onRefresh]);
  const onDropNoticeRef = useRef(onDropNotice);
  useEffect(() => { onDropNoticeRef.current = onDropNotice; }, [onDropNotice]);

  // Tracks an in-progress cue drag entirely in a ref (no re-render on every
  // pixel moved). dropIdx is mirrored here so the mouseup closure can read it.
  // ids: all cues being dragged (single or multi-selection drag).
  const cueDragRef = useRef<{
    id: string;
    ids: string[];
    fromIndex: number;
    parentGroupId: string | null;
    startX: number;
    startY: number;
    active: boolean;
    dropIdx: number | null;
    dropGroupId: string | null;
    /** true = drop at end of group; false = insert at specific position within group */
    dropGroupAtEnd: boolean;
  } | null>(null);

  // Set to true for one event loop tick after a drag completes so the row's
  // onClick handler can ignore the spurious click that follows mouseup.
  const justDroppedRef = useRef(false);

  // ---------- Scroll-sync refs ----------
  // The header scrollbar is hidden (class="no-scrollbar"); its scrollLeft is
  // driven programmatically by the rows container's onScroll handler.
  const headerScrollRef = useRef<HTMLDivElement>(null);
  const rowsScrollRef   = useRef<HTMLDivElement>(null);

  // ---------- Resize drag state ----------
  const resizingRef = useRef<{ id: ColumnId; startX: number; startW: number } | null>(null);

  // ---------- Column reorder drag state ----------
  const colDragRef = useRef<{
    id: ColumnId;
    startX: number;
    active: boolean;
    originalOrder: ColumnId[];
    lastTargetId: ColumnId | null;
  } | null>(null);

  // Combined document-level pointer tracker for resize + reorder.
  useEffect(() => {
    // Compute insert index from cursor Y, identical to the previous logic.
    function calcInsertIdxFromY(clientY: number): number {
      const rowEls = rowsScrollRef.current
        ? (Array.from(rowsScrollRef.current.querySelectorAll("[data-cue-id]")) as HTMLElement[])
        : [];
      for (const el of rowEls) {
        const rect = el.getBoundingClientRect();
        if (clientY < rect.top + rect.height / 2) {
          return Number(el.dataset.cueIndex ?? 0);
        }
      }
      return flatItemsRef.current.length;
    }

    // Return the child-list position for inserting into `groupId` such that
    // the new child lands just before flatIndex `dropIdx`.
    function resolveChildPositionInGroup(groupId: string, dropIdx: number): number {
      const items = flatItemsRef.current;
      let pos = 0;
      for (let i = 0; i < dropIdx; i++) {
        if (items[i].parentGroupId === groupId) pos++;
      }
      return pos;
    }

    // Return the ID of the first top-level cue at or after flatIndex `idx`.
    // Used when a child cue is dragged to a between-rows drop position.
    function resolveTopLevelBeforeId(idx: number): string | null {
      const items = flatItemsRef.current;
      for (let i = idx; i < items.length; i++) {
        if (items[i].parentGroupId === null) return items[i].cue.id;
      }
      return null; // append at end
    }

    // Determine where to drop a dragged cue.
    //
    // Two-pass approach:
    //   Pass 1 — check if cursor is in the MIDDLE zone of a group header row
    //             (the only case where we drop at end without a positional insert line).
    //   Pass 2 — standard midpoint logic gives a stable insertIdx, then derive
    //             the target group purely from flatItems data.
    //             This is flicker-free: groupId only changes when insertIdx crosses
    //             a real group boundary, not on pixel-level gaps between rows.
    function calcDropTarget(clientY: number): { insertIdx: number; groupId: string | null; atEnd: boolean } {
      const rowEls = rowsScrollRef.current
        ? (Array.from(rowsScrollRef.current.querySelectorAll("[data-cue-id]")) as HTMLElement[])
        : [];

      // Pass 1: group-header middle zone → drop at end of that group.
      for (const el of rowEls) {
        if (el.dataset.isGroup !== "true") continue;
        const rect = el.getBoundingClientRect();
        if (clientY < rect.top || clientY > rect.bottom) continue;
        const relY = clientY - rect.top;
        const DEAD = rect.height * 0.28;
        if (relY >= DEAD && relY <= rect.height - DEAD) {
          const idx = Number(el.dataset.cueIndex ?? 0);
          return { insertIdx: idx, groupId: el.dataset.cueId ?? null, atEnd: true };
        }
      }

      // Pass 2: midpoint insert position.
      let insertIdx = flatItemsRef.current.length;
      for (const el of rowEls) {
        const rect = el.getBoundingClientRect();
        if (clientY < rect.top + rect.height / 2) {
          insertIdx = Number(el.dataset.cueIndex ?? 0);
          break;
        }
      }

      // Derive group from flat-items data: if the item we're inserting BEFORE
      // is a child, we're within its parent group. This is stable — groupId only
      // changes when insertIdx crosses into a different parentGroupId territory.
      const items = flatItemsRef.current;
      const itemAt = insertIdx < items.length ? items[insertIdx] : null;
      const groupId = itemAt?.parentGroupId ?? null;

      return { insertIdx, groupId, atEnd: false };
    }

    const onMove = (e: MouseEvent) => {
      // ── Column resize ─────────────────────────────────────────────────────
      if (resizingRef.current) {
        const { id, startX, startW } = resizingRef.current;
        const def = DEFAULT_COLUMNS.find((d) => d.id === id)!;
        const newW = Math.max(def.minWidth, startW + (e.clientX - startX));
        setColConfigRef.current((prev) => ({
          ...prev,
          widths: { ...prev.widths, [id]: newW },
        }));
        return;
      }

      // ── Column reorder ────────────────────────────────────────────────────
      if (colDragRef.current) {
        const drag = colDragRef.current;
        if (!drag.active) {
          if (Math.abs(e.clientX - drag.startX) < 6) return;
          drag.active = true;
          document.body.style.cursor = "grabbing";
          setDraggingColId(drag.id);
        }
        const colEl = document.elementFromPoint(e.clientX, e.clientY)
          ?.closest("[data-col-id]") as HTMLElement | null;
        const targetId = (colEl?.dataset.colId ?? null) as ColumnId | null;
        if (
          !targetId || targetId === drag.id || targetId === drag.lastTargetId ||
          DEFAULT_COLUMNS.find((d) => d.id === targetId)?.fixed
        ) return;
        drag.lastTargetId = targetId;
        setColConfigRef.current((prev) => {
          const order = [...prev.order];
          const from = order.indexOf(drag.id);
          const to   = order.indexOf(targetId);
          if (from < 0 || to < 0) return prev;
          order.splice(from, 1);
          order.splice(to, 0, drag.id);
          return { ...prev, order };
        });
        return;
      }

      // ── New-cue drag (toolbar button → insert position in list) ──────────
      if (newCueDragRef.current) {
        const drag = newCueDragRef.current;
        if (!drag.active) {
          if (Math.hypot(e.clientX - drag.startX, e.clientY - drag.startY) < 5) return;
          drag.active = true;
          document.body.style.cursor = "copy";
          setNewCueDragType(drag.cueType);
        }
        const newDrop = calcInsertIdxFromY(e.clientY);
        drag.insertIdx = newDrop;
        setNewCueDragInsertIdx(newDrop);
        return;
      }

      // ── Cue reorder ───────────────────────────────────────────────────────
      if (cueDragRef.current) {
        const drag = cueDragRef.current;
        if (!drag.active) {
          if (Math.hypot(e.clientX - drag.startX, e.clientY - drag.startY) < 5) return;
          drag.active = true;
          document.body.style.cursor = "none";
          prevMouseXRef.current = e.clientX;
          smoothedVelRef.current = 0;
          setDraggingCueId(drag.id);
        }
        const { insertIdx, groupId, atEnd } = calcDropTarget(e.clientY);
        // Don't allow dropping a cue onto itself as a group target.
        const resolvedGroupId = drag.ids.includes(groupId ?? "") ? null : groupId;
        drag.dropIdx = insertIdx;
        drag.dropGroupId = resolvedGroupId;
        drag.dropGroupAtEnd = atEnd;
        if (resolvedGroupId && atEnd) {
          setDropTargetGroupId(resolvedGroupId);
          setDropInsertIndex(null);
        } else if (resolvedGroupId && !atEnd) {
          setDropTargetGroupId(resolvedGroupId);
          setDropInsertIndex(insertIdx);
        } else {
          setDropTargetGroupId(null);
          setDropInsertIndex(insertIdx);
        }
        // Inertia tilt for the floating ghost
        const dx = e.clientX - (prevMouseXRef.current ?? e.clientX);
        prevMouseXRef.current = e.clientX;
        smoothedVelRef.current = smoothedVelRef.current * 0.78 + dx * 0.22;
        const rotation = Math.max(-6, Math.min(6, smoothedVelRef.current * 0.45));
        setGhostState({ x: e.clientX, y: e.clientY, rotation });
        return;
      }
    };

    const onUp = (e: MouseEvent) => {
      if (resizingRef.current) {
        resizingRef.current = null;
        document.body.style.cursor = "";
        return;
      }
      if (newCueDragRef.current) {
        const drag = newCueDragRef.current;
        if (drag.active && drag.insertIdx !== null) {
          const rowsEl = rowsScrollRef.current;
          if (rowsEl) {
            const rect = rowsEl.getBoundingClientRect();
            const inBounds =
              e.clientX >= rect.left && e.clientX <= rect.right &&
              e.clientY >= rect.top  && e.clientY <= rect.bottom;
            if (inBounds) {
              addCue(drag.cueType, drag.insertIdx)
                .then(() => onRefreshRef.current())
                .catch(console.error);
            }
          }
        }
        newCueDragRef.current = null;
        document.body.style.cursor = "";
        setNewCueDragType(null);
        setNewCueDragInsertIdx(null);
        return;
      }
      if (colDragRef.current) {
        colDragRef.current = null;
        document.body.style.cursor = "";
        setDraggingColId(null);
        return;
      }
      if (cueDragRef.current) {
        const drag = cueDragRef.current;
        if (drag.active) {
          if (drag.dropGroupId) {
            // Drop onto / insert into a group.
            const pos = drag.dropGroupAtEnd
              ? -1  // append at end
              : resolveChildPositionInGroup(drag.dropGroupId, drag.dropIdx ?? 0);
            const promises = drag.ids.map((id) =>
              addCueToGroup(id, drag.dropGroupId!, pos).catch(console.error)
            );
            Promise.all(promises).then(onRefresh).catch(console.error);
          } else if (drag.dropIdx !== null) {
            if (drag.parentGroupId) {
              // Cue(s) sourced from inside a group.
              const dropItem = flatItemsRef.current[drag.dropIdx];
              const prevItem = drag.dropIdx > 0 ? flatItemsRef.current[drag.dropIdx - 1] : null;
              const sameGroup =
                dropItem?.parentGroupId === drag.parentGroupId ||
                prevItem?.parentGroupId === drag.parentGroupId;
              if (sameGroup) {
                // Reorder within the same group.
                const childPos = resolveChildPositionInGroup(drag.parentGroupId, drag.dropIdx);
                const promises = drag.ids.map((id) =>
                  addCueToGroup(id, drag.parentGroupId!, childPos).catch(console.error)
                );
                Promise.all(promises).then(onRefresh).catch(console.error);
              } else {
                // Extract to top level.
                const beforeId = resolveTopLevelBeforeId(drag.dropIdx);
                const promises = drag.ids.map((id) =>
                  moveToTopLevel(id, beforeId).catch(console.error)
                );
                Promise.all(promises).then(onRefresh).catch(console.error);
              }
            } else if (drag.ids.length > 1) {
              const beforeId = flatItemsRef.current[drag.dropIdx]?.cue.id ?? null;
              const draggingSet = new Set(drag.ids);
              if (!draggingSet.has(beforeId ?? "")) {
                moveCues(drag.ids, beforeId).then(onRefresh).catch(console.error);
              }
            } else {
              const from   = cuesRef.current.findIndex((c) => c.id === drag.id);
              const newPos = from < drag.dropIdx ? drag.dropIdx - 1 : drag.dropIdx;
              if (from >= 0 && newPos !== from) {
                moveCue(drag.id, newPos).then(onRefresh).catch(console.error);
              }
            }
          }
          // Suppress the spurious onClick that fires after mouseup.
          justDroppedRef.current = true;
          setTimeout(() => { justDroppedRef.current = false; }, 0);
          maybeShowRenumberHint();
        }
        cueDragRef.current = null;
        document.body.style.cursor = "";
        smoothedVelRef.current = 0;
        prevMouseXRef.current = null;
        setDraggingCueId(null);
        setDropInsertIndex(null);
        setDropTargetGroupId(null);
        setGhostState(null);
        return;
      }
    };

    const onKeyDown = (e: KeyboardEvent) => {
      if (e.key === "Escape") {
        if (colDragRef.current?.active) {
          const orig = colDragRef.current.originalOrder;
          setColConfigRef.current((prev) => ({ ...prev, order: orig }));
          colDragRef.current = null;
          document.body.style.cursor = "";
          setDraggingColId(null);
        }
        if (cueDragRef.current?.active) {
          cueDragRef.current = null;
          document.body.style.cursor = "";
          smoothedVelRef.current = 0;
          prevMouseXRef.current = null;
          setDraggingCueId(null);
          setDropInsertIndex(null);
          setDropTargetGroupId(null);
          setGhostState(null);
        }
        if (newCueDragRef.current?.active) {
          newCueDragRef.current = null;
          document.body.style.cursor = "";
          setNewCueDragType(null);
          setNewCueDragInsertIdx(null);
        }
      }
    };

    const onNewCueDragStart = (e: Event) => {
      const { cueType, startX, startY } = (e as CustomEvent).detail as {
        cueType: import("../../lib/types").CueType;
        startX: number;
        startY: number;
      };
      newCueDragRef.current = { cueType, startX, startY, active: false, insertIdx: null };
    };

    document.addEventListener("mousemove", onMove);
    document.addEventListener("mouseup",   onUp);
    document.addEventListener("keydown",   onKeyDown);
    document.addEventListener("inkue:cue-drag-start", onNewCueDragStart);
    return () => {
      document.removeEventListener("mousemove", onMove);
      document.removeEventListener("mouseup",   onUp);
      document.removeEventListener("keydown",   onKeyDown);
      document.removeEventListener("inkue:cue-drag-start", onNewCueDragStart);
    };
  }, []);

  // ---------- Column header handlers ----------

  function startResize(e: React.MouseEvent, def: ColumnDef) {
    e.preventDefault();
    e.stopPropagation();
    document.body.style.cursor = "col-resize";
    const startW = colConfig.widths[def.id] ?? def.defaultWidth;
    resizingRef.current = { id: def.id, startX: e.clientX, startW };
  }

  function startColDrag(e: React.MouseEvent, def: ColumnDef) {
    if (e.button !== 0 || def.fixed) return;
    e.preventDefault();
    colDragRef.current = {
      id: def.id,
      startX: e.clientX,
      active: false,
      originalOrder: [...colConfig.order],
      lastTargetId: null,
    };
  }

  // ---------- Cue drag start ----------
  function startCueDrag(e: React.MouseEvent, cueId: string, index: number) {
    if (e.button !== 0) return;
    // Don't steal the event if a column resize handle was clicked.
    if ((e.target as HTMLElement).closest("[data-resize]")) return;
    e.preventDefault();

    const flatItem = flatItemsRef.current[index];
    const parentGroupId = flatItem?.parentGroupId ?? null;

    // Allow multi-drag for top-level cues and for children within the same group.
    const dragIds = selectedCueSet.has(cueId) && selectedCueIds.length > 1
      ? [...selectedCueIds]
      : [cueId];

    cueDragRef.current = {
      id: cueId,
      ids: dragIds,
      fromIndex: index,
      parentGroupId,
      startX: e.clientX,
      startY: e.clientY,
      active: false,
      dropIdx: null,
      dropGroupId: null,
      dropGroupAtEnd: true,
    };
  }

  // ---------- File drag-drop state ----------
  const [dragOverCueId,    setDragOverCueId]    = useState<string | null>(null);
  const [dragOverGroupId,  setDragOverGroupId]  = useState<string | null>(null);
  const [isDragging,       setIsDragging]       = useState(false);
  // When a file is dragged in insert-between mode (cursor near row edge),
  // this holds the insertion index; dragOverCueId is null in that case.
  const [fileDragInsertIdx, setFileDragInsertIdx] = useState<number | null>(null);
  const [contextMenu,   setContextMenu]   = useState<CueContextMenuState | null>(null);

  const cuesRef = useRef(cues);
  useEffect(() => { cuesRef.current = cues; }, [cues]);

  const flatItemsRef = useRef(flatItems);
  useEffect(() => { flatItemsRef.current = flatItems; }, [flatItems]);

  useEffect(() => {
    let cancelled = false;
    let unlisten: (() => void) | undefined;

    (async () => {
      function resolveFileDragMode(physX: number, physY: number): CueListDropTarget {
        const rowsEl = rowsScrollRef.current;
        if (!rowsEl) {
          return {
            inBounds: true,
            insertIdx: flatItemsRef.current.length,
            assignId: null,
            groupId: null,
          };
        }

        const containerRect = rowsEl.getBoundingClientRect();
        const rowEls = Array.from(rowsEl.querySelectorAll("[data-cue-id]")) as HTMLElement[];
        const rows: CueListRowHit[] = rowEls.map((el) => ({
          cueId: el.dataset.cueId ?? "",
          cueIndex: Number(el.dataset.cueIndex ?? 0),
          isGroup: el.dataset.isGroup === "true",
          rect: el.getBoundingClientRect(),
        }));

        return resolveFileDragTarget(
          { x: physX, y: physY },
          containerRect,
          rows,
          flatItemsRef.current.length,
        );
      }

      const fn_ = await getCurrentWindow().onDragDropEvent(async (event) => {
        const { type } = event.payload;
        if (type === "enter" || type === "over") {
          const pos = event.payload.position;
          if (pos) {
            const target = resolveFileDragMode(pos.x, pos.y);
            if (!target.inBounds) {
              setIsDragging(false);
              setFileDragInsertIdx(null);
              setDragOverCueId(null);
              setDragOverGroupId(null);
            } else {
              setIsDragging(true);
              setFileDragInsertIdx(target.insertIdx);
              setDragOverCueId(target.assignId);
              setDragOverGroupId(target.groupId);
            }
          } else {
            setIsDragging(true);
          }
        } else if (type === "leave") {
          setIsDragging(false);
          setDragOverCueId(null);
          setDragOverGroupId(null);
          setFileDragInsertIdx(null);
        } else if (type === "drop") {
          setIsDragging(false);
          setDragOverCueId(null);
          setDragOverGroupId(null);
          setFileDragInsertIdx(null);
          const paths: string[] = (event.payload as { paths?: string[] }).paths ?? [];
          const pos = event.payload.position;
          const target: CueListDropTarget = pos
            ? resolveFileDragMode(pos.x, pos.y)
            : { inBounds: true, insertIdx: null, assignId: null, groupId: null };

          await executeCueListFileDrop({
            paths,
            target,
            cues: cuesRef.current,
            flatItems: flatItemsRef.current,
            onSelectCueId: setSelectedCueId,
            onRefresh: () => onRefreshRef.current(),
            onDropNotice: (notice) => onDropNoticeRef.current?.(notice),
          });
        }
      });
      if (cancelled) fn_(); else unlisten = fn_;
    })().catch(console.error);

    return () => { cancelled = true; unlisten?.(); };
  }, []); // eslint-disable-line react-hooks/exhaustive-deps

  // ---------- Keyboard navigation ----------
  function handleKeyDown(e: React.KeyboardEvent) {
    if (flatItems.length === 0) return;
    if (e.key !== "ArrowDown" && e.key !== "ArrowUp") return;

    e.preventDefault();

    // The "moving end" for arrow navigation is selectionEndRef when set (for
    // Shift+Arrow continuation), otherwise fall back to selectedCueId.
    const endId = selectionEndRef.current ?? selectedCueId;
    if (!endId) return;
    const endIdx = flatItems.findIndex((fi) => fi.cue.id === endId);
    if (endIdx < 0) return;
    const nextIdx = e.key === "ArrowDown" ? endIdx + 1 : endIdx - 1;
    if (nextIdx < 0 || nextIdx >= flatItems.length) return;
    const nextId = flatItems[nextIdx].cue.id;

    if (e.shiftKey) {
      // Extend / shrink the range from anchor to the new end across flatItems
      // so Shift+Arrow works inside expanded groups as well as top-level cues.
      const anchorId = anchorCueIdRef.current ?? endId;
      const anchorIdx = flatItems.findIndex((fi) => fi.cue.id === anchorId);
      const effAnchor = anchorIdx >= 0 ? anchorIdx : endIdx;
      const [lo, hi] = effAnchor <= nextIdx
        ? [effAnchor, nextIdx]
        : [nextIdx, effAnchor];
      setSelectedCueIds(flatItems.slice(lo, hi + 1).map((fi) => fi.cue.id));
      selectionEndRef.current = nextId;
    } else {
      // Plain arrow: single-select, update both anchor and end.
      setSelectedCueId(nextId);
      setSelectedCueIds([nextId]);
      anchorCueIdRef.current = nextId;
      selectionEndRef.current = nextId;
    }
  }

  // ---------- Selection Output Patch summary (drives batch bar) ----------
  const patchTargets = useMemo(
    () => expandOutputPatchTargets(selectedCueIds, cues),
    [selectedCueIds, cues],
  );
  const patchSummary = useMemo(
    () => summarizeSelectionPatch(patchTargets, defaultOutputPatchId),
    [patchTargets, defaultOutputPatchId],
  );
  const singleSelectedCue = useMemo(() => {
    if (selectedCueIds.length !== 1) return null;
    return findCueRecursiveById(cues, selectedCueIds[0]) ?? null;
  }, [selectedCueIds, cues]);
  const showBatchBar =
    selectedCueIds.length > 1 ||
    (selectedCueIds.length === 1 &&
      singleSelectedCue?.cue_type === "group" &&
      patchTargets.length > 0);

  // ---------------------------------------------------------------------------
  // Render
  // ---------------------------------------------------------------------------

  // Common grid style used by both header and rows.
  // Memoized so its reference is stable across renders — a fresh object here
  // would defeat React.memo on every CueRow (they all take gridStyle).
  const gridStyle: React.CSSProperties = useMemo(() => ({
    display: "grid",
    gridTemplateColumns: gridCols,
    gap: "0 8px",
    // Extra right padding reserves space for the pinned 28 px column-picker
    // button in the header so the rightmost column never sits underneath it
    // (keeping header + rows pixel-aligned and drag-reorder unobstructed).
    padding: "0 36px 0 8px",
    // min-width: max-content ensures pixel-based columns never get squeezed when
    // the container is narrower than the total column width. The scroll containers
    // handle the overflow.
    minWidth: "max-content",
  }), [gridCols]);

  // --- Stable per-row callbacks (so React.memo(CueRow) can skip unchanged rows) ---
  // The row handlers need values that change every render (flatItems, selection).
  // Reading them through refs lets the handlers stay referentially stable while
  // never going stale — the key to memoizing a large cue list.
  // flatItemsRef is already defined above (kept in sync via useEffect).
  const selectedCueSetRef = useRef(selectedCueSet); selectedCueSetRef.current = selectedCueSet;
  const selectedCueIdsRef = useRef(selectedCueIds); selectedCueIdsRef.current = selectedCueIds;
  const defaultOutputPatchIdRef = useRef(defaultOutputPatchId); defaultOutputPatchIdRef.current = defaultOutputPatchId;
  const startCueDragRef = useRef(startCueDrag);  startCueDragRef.current = startCueDrag;
  const toggleGroupExpandRef = useRef(toggleGroupExpand); toggleGroupExpandRef.current = toggleGroupExpand;
  const onCueDoubleClickRef = useRef(onCueDoubleClick); onCueDoubleClickRef.current = onCueDoubleClick;

  const handleRowToggleExpand = useCallback((id: string) => toggleGroupExpandRef.current(id), []);
  const handleRowDragStart = useCallback(
    (id: string, index: number, e: React.MouseEvent) => startCueDragRef.current(e, id, index),
    [],
  );
  const handleRowDoubleClick = useCallback((cue: CueSummary) => onCueDoubleClickRef.current(cue), []);
  const handleRowRefresh = useCallback(() => onRefreshRef.current(), []);
  const handleOpenOutputPopover = useCallback((cue: CueSummary, anchorRect: DOMRect) => {
    setContextMenu(null);
    setColMenuPos(null);
    const selIds = selectedCueIdsRef.current;
    const inMultiSelection = selectedCueSetRef.current.has(cue.id) && selIds.length > 1;
    const targetIds = inMultiSelection ? selIds : [cue.id];
    const targets = expandOutputPatchTargets(targetIds, cuesRef.current);
    if (targets.length === 0) return;
    const summary = summarizeSelectionPatch(targets, defaultOutputPatchIdRef.current);
    const headerLabel =
      targets.length > 1
        ? `Output Patch — ${targets.length} audio cues`
        : cue.cue_type === "group"
          ? "Output Patch — 1 audio cue"
          : "Output Patch";
    setOutputPopover({ anchorRect, targetIds, summary, headerLabel });
  }, []);
  const handleRowContextMenu = useCallback(
    (id: string, parentGroupId: string | null, e: React.MouseEvent) => {
      e.preventDefault();
      e.stopPropagation();
      setOutputPopover(null);
      let targetIds = selectedCueIdsRef.current;
      if (!selectedCueSetRef.current.has(id)) {
        targetIds = [id];
        setSelectedCueId(id);
        setSelectedCueIds(targetIds);
        anchorCueIdRef.current = id;
        selectionEndRef.current = id;
      }
      setContextMenu({ x: e.clientX, y: e.clientY, cueId: id, parentGroupId, targetIds });
    },
    [setSelectedCueId, setSelectedCueIds],
  );
  const handleRowClick = useCallback(
    (id: string, index: number, parentGroupId: string | null, e: React.MouseEvent) => {
      if (justDroppedRef.current) return;
      setContextMenu(null);
      setOutputPopover(null);
      const items = flatItemsRef.current;
      if (e.shiftKey && anchorCueIdRef.current) {
        const anchorIdx = items.findIndex((fi) => fi.cue.id === anchorCueIdRef.current);
        if (anchorIdx >= 0) {
          const [lo, hi] = anchorIdx <= index ? [anchorIdx, index] : [index, anchorIdx];
          setSelectedCueIds(items.slice(lo, hi + 1).map((fi) => fi.cue.id));
          selectionEndRef.current = id;
        } else {
          setSelectedCueId(id);
          setSelectedCueIds([id]);
          anchorCueIdRef.current = id;
          selectionEndRef.current = id;
        }
      } else if (e.ctrlKey || e.metaKey) {
        const selIds = selectedCueIdsRef.current;
        const next = selectedCueSetRef.current.has(id)
          ? selIds.filter((x) => x !== id)
          : [...selIds, id];
        setSelectedCueIds(next);
        setSelectedCueId(id);
        anchorCueIdRef.current = id;
        selectionEndRef.current = id;
      } else {
        setSelectedCueId(id);
        setSelectedCueIds([id]);
        // Park the Playhead on this exact cue (backend routes a child of a
        // Sequential group to its ancestor group). Optimistically reflect it.
        setPlayheadCueId(parentGroupId ?? id);
        setPlayhead(id).catch(console.error);
        anchorCueIdRef.current = id;
        selectionEndRef.current = id;
      }
    },
    [setSelectedCueIds, setSelectedCueId, setPlayheadCueId],
  );

  // One-time, non-blocking hint the first time the operator reorders cues while
  // auto-renumber is off — so the new stable-numbers behaviour is discoverable
  // without a modal interrupting the drag.
  const [showRenumberHint, setShowRenumberHint] = useState(false);
  const maybeShowRenumberHint = () => {
    // Read the pref fresh from the store — this runs from a document event
    // handler whose closure could otherwise hold a stale value.
    if (useWorkspaceStore.getState().generalPrefs.auto_renumber_on_reorder) return;
    if (localStorage.getItem("inkue.renumberHintSeen")) return;
    localStorage.setItem("inkue.renumberHintSeen", "1");
    setShowRenumberHint(true);
  };

  return (
    <div
      style={{ display: "flex", flexDirection: "column", flex: 1, minHeight: 0, outline: "none", position: "relative" }}
      tabIndex={0}
      onKeyDown={handleKeyDown}
      onContextMenu={(e) => { e.preventDefault(); setContextMenu({ x: e.clientX, y: e.clientY, cueId: null, targetIds: [] }); }}
      onDragOver={(e) => e.preventDefault()}
      onDrop={(e) => e.preventDefault()}
    >
      {/* ── Multi-select / Group batch Output Patch bar ──────────────────── */}
      {showBatchBar && (
        <div
          style={{
            display: "flex",
            alignItems: "center",
            gap: 10,
            minHeight: 30,
            padding: "3px 10px",
            flexShrink: 0,
            background: "var(--wc-bg-surface)",
            borderBottom: "1px solid var(--wc-border-strong)",
            fontSize: 12,
            color: "var(--wc-text)",
            userSelect: "none",
          }}
        >
          <span style={{ display: "flex", alignItems: "center", gap: 6, whiteSpace: "nowrap" }}>
            {selectedCueIds.length === 1 && singleSelectedCue?.cue_type === "group" ? (
              <>
                <span style={{ fontWeight: 600 }}>Group</span>
                <span style={{ color: "var(--wc-text-muted)" }}>
                  · {patchTargets.length} {patchTargets.length === 1 ? "audio cue" : "audio cues"}
                </span>
              </>
            ) : (
              <>
                <span style={{ fontWeight: 600 }}>{selectedCueIds.length} cues selected</span>
                {patchTargets.length > 0 && patchTargets.length !== selectedCueIds.length && (
                  <span style={{ color: "var(--wc-text-muted)" }}>
                    · {patchTargets.length} audio
                  </span>
                )}
              </>
            )}
          </span>

          {patchTargets.length > 0 && (
            <button
              type="button"
              onClick={(e) => {
                e.stopPropagation();
                setContextMenu(null);
                setColMenuPos(null);
                const rect = e.currentTarget.getBoundingClientRect();
                setOutputPopover({
                  anchorRect: rect,
                  targetIds: selectedCueIds,
                  summary: patchSummary,
                  headerLabel:
                    patchTargets.length === 1
                      ? "Output Patch — 1 audio cue"
                      : `Output Patch — ${patchTargets.length} audio cues`,
                });
              }}
              style={{
                display: "inline-flex",
                alignItems: "center",
                gap: 6,
                height: 22,
                padding: "0 8px",
                background: "var(--wc-bg-app)",
                border: "1px solid var(--wc-border-strong)",
                borderRadius: 4,
                color: "var(--wc-text)",
                fontSize: 12,
                cursor: "pointer",
                whiteSpace: "nowrap",
              }}
            >
              <span style={{ color: "var(--wc-text-muted)" }}>Output Patch:</span>
              <span
                style={{
                  fontWeight: 500,
                  color: patchSummary.kind === "mixed" ? "var(--wc-accent)" : "var(--wc-text)",
                }}
              >
                {formatPatchSummaryLabel(patchSummary, outputPatches, defaultOutputPatchId)}
              </span>
              <span style={{ fontSize: 10, color: "var(--wc-text-muted)" }}>▾</span>
            </button>
          )}

          <button
            type="button"
            onClick={(e) => {
              e.stopPropagation();
              setOutputPopover(null);
              setSelectedCueId(null);
              setSelectedCueIds([]);
              anchorCueIdRef.current = null;
              selectionEndRef.current = null;
            }}
            style={{
              marginLeft: "auto",
              background: "none",
              border: "none",
              padding: "2px 6px",
              borderRadius: 4,
              color: "var(--wc-text-muted)",
              fontSize: 11,
              cursor: "pointer",
            }}
          >
            Clear
          </button>
        </div>
      )}

      {/* ── Column header (scrollbar hidden, scroll driven by rows) ───────── */}
      <div
        style={{
          position: "relative",
          flexShrink: 0,
          background: "var(--wc-bg-app)",
          borderBottom: "2px solid var(--wc-border-strong)",
        }}
      >
        <div
          ref={headerScrollRef}
          className="no-scrollbar"
          style={{
            overflowX: "scroll",
            overflowY: "hidden",
          }}
          onContextMenu={(e) => {
            e.preventDefault();
            e.stopPropagation();
            setContextMenu(null);
            setOutputPopover(null);
            setColMenuPos({ x: e.clientX, y: e.clientY });
          }}
        >
          <div
            style={{
              ...gridStyle,
              height: 28,
              alignItems: "center",
              fontSize: 11,
              color: "var(--wc-text-muted)",
              textTransform: "uppercase",
              letterSpacing: "0.05em",
              userSelect: "none",
            }}
          >
            {visibleDefs.map((def, i) => (
              <div
                key={def.id}
                data-col-id={def.id}
                title={def.fixed ? undefined : "Drag to reorder · Right-click for options"}
                style={{
                  position: def.stickyRight ? "sticky" : "relative",
                  right: def.stickyRight ? 0 : undefined,
                  zIndex: def.stickyRight ? 3 : undefined,
                  background: def.stickyRight ? "var(--wc-bg-app)" : undefined,
                  boxShadow: def.stickyRight ? "-4px 0 8px rgba(0,0,0,0.18)" : undefined,
                  display: "flex",
                  alignItems: "center",
                  height: "100%",
                  minWidth: 0,
                  opacity: draggingColId === def.id ? 0.4 : 1,
                  cursor: def.fixed ? "default" : "grab",
                  transition: "opacity 0.1s",
                  borderRight: i < visibleDefs.length - 1
                    ? `1px solid ${hoveredResizeId === def.id ? "var(--wc-text-faint)" : "var(--wc-border)"}`
                    : undefined,
                }}
                onMouseDown={(e) => startColDrag(e, def)}
              >
                <span
                  style={{
                    flex: 1,
                    overflow: "hidden",
                    textOverflow: "ellipsis",
                    whiteSpace: "nowrap",
                    paddingLeft: 5,
                    paddingRight: 5,
                    pointerEvents: "none",
                  }}
                >
                  {def.label}
                </span>

                {/* Resize handle — 8 px wide, centred on the right border.
                    Invisible zone (cursor-only feedback); border colour shifts on hover. */}
                {def.resizable && i < visibleDefs.length - 1 && (
                  <div
                    data-resize="true"
                    style={{
                      position: "absolute",
                      right: -4,
                      top: 0,
                      bottom: 0,
                      width: 8,
                      cursor: "col-resize",
                      zIndex: 10,
                    }}
                    onMouseDown={(e) => startResize(e, def)}
                    onMouseEnter={() => setHoveredResizeId(def.id)}
                    onMouseLeave={() => setHoveredResizeId(null)}
                  />
                )}
              </div>
            ))}
          </div>
        </div>

        {/* Column visibility picker trigger — pinned right, never shifts grid columns */}
        <button
          type="button"
          aria-label="Configure visible columns"
          title="Columns — toggle visible columns (or right-click any header)"
          onMouseEnter={() => setColPickerHover(true)}
          onMouseLeave={() => setColPickerHover(false)}
          onMouseDown={(e) => e.stopPropagation()}
          onClick={(e) => {
            e.stopPropagation();
            setContextMenu(null);
            setOutputPopover(null);
            if (colMenuPos) {
              setColMenuPos(null);
              return;
            }
            const rect = e.currentTarget.getBoundingClientRect();
            setColMenuPos({ x: rect.right - 200, y: rect.bottom + 4 });
          }}
          style={{
            position: "absolute",
            right: 0,
            top: 0,
            bottom: 0,
            width: 28,
            display: "flex",
            alignItems: "center",
            justifyContent: "center",
            background: colPickerHover || colMenuPos ? "var(--wc-bg-hover)" : "var(--wc-bg-app)",
            border: "none",
            borderLeft: "1px solid var(--wc-border)",
            color: colPickerHover || colMenuPos ? "var(--wc-text)" : "var(--wc-text-muted)",
            cursor: "pointer",
            fontSize: 13,
            lineHeight: 1,
            zIndex: 5,
          }}
        >
          ⊞
        </button>
      </div>

      {/* ── Cue rows (scrolls both axes; drives header horizontal sync) ────── */}
      <div
        ref={rowsScrollRef}
        style={{ flex: 1, overflow: "auto" }}
        onClick={(e) => {
          setContextMenu(null);
          setColMenuPos(null);
          setOutputPopover(null);
          // Clear selection when clicking on empty space (not on a cue row).
          if (!(e.target as HTMLElement).closest("[data-cue-id]")) {
            setSelectedCueId(null);
            setSelectedCueIds([]);
            anchorCueIdRef.current = null;
            selectionEndRef.current = null;
          }
        }}
        onScroll={(e) => {
          if (headerScrollRef.current) {
            headerScrollRef.current.scrollLeft = e.currentTarget.scrollLeft;
          }
        }}
      >
        {cues.length === 0 && (
          <div style={{ padding: 32, textAlign: "center", color: "var(--wc-text-faint)", fontSize: 14 }}>
            No cues. Press Ctrl+N or drag an audio file here.
          </div>
        )}

        {flatItems.map(({ cue, depth, parentGroupId }, flatIndex) => (
          <Fragment key={cue.id}>
            {/* Drop-target indicator ABOVE (file insert, cue reorder, new-cue drag) */}
            {isDragging && fileDragInsertIdx === flatIndex && (
              <div style={{ height: 2, background: "var(--wc-accent)", margin: `0 ${8 + depth * 20}px`, borderRadius: 1, pointerEvents: "none" }} />
            )}
            {draggingCueId !== null && dropInsertIndex === flatIndex && (
              <div style={{
                height: 2, background: "var(--wc-accent)",
                margin: `0 ${8 + depth * 20}px`,
                borderRadius: 1, pointerEvents: "none",
              }} />
            )}
            {newCueDragType !== null && newCueDragInsertIdx === flatIndex && (
              <div style={{ height: 2, background: "#ef4444", margin: "0 8px", borderRadius: 1, pointerEvents: "none" }} />
            )}
            <CueRow
              cue={cue}
              cueIndex={flatIndex}
              gridStyle={gridStyle}
              visibleDefs={visibleDefs}
              rowHeight={rowHeight}
              cueColorStyle={displayPrefs.cue_color_style}
              cueColorOpacity={displayPrefs.cue_color_opacity}
              isLightTheme={isLightTheme}
              depth={depth}
              isGroup={cue.cue_type === "group"}
              isGroupExpanded={expandedGroupIds.has(cue.id)}
              onToggleExpand={handleRowToggleExpand}
              isSelected={selectedCueSet.has(cue.id)}
              isAtPlayhead={playheadCueId === cue.id || innerPlayheadIds.has(cue.id)}
              isDragOver={dragOverCueId === cue.id}
              isGroupDropTarget={
                cue.cue_type === "group" &&
                (dropTargetGroupId === cue.id || dragOverGroupId === cue.id)
              }
              parentGroupId={parentGroupId}
              isDragSource={
                draggingCueId !== null &&
                (cueDragRef.current?.ids.includes(cue.id) ?? false)
              }
              onCueDragStart={handleRowDragStart}
              onClick={handleRowClick}
              onDoubleClick={handleRowDoubleClick}
              onContextMenu={handleRowContextMenu}
              onRefresh={handleRowRefresh}
              onOpenOutputPopover={handleOpenOutputPopover}
            />
          </Fragment>
        ))}

        {/* Drop-target indicators AFTER the last row */}
        {isDragging && fileDragInsertIdx === flatItems.length && (
          <div style={{ height: 2, background: "var(--wc-accent)", margin: "0 8px", borderRadius: 1, pointerEvents: "none" }} />
        )}
        {draggingCueId !== null && dropInsertIndex === flatItems.length && (
          <div style={{ height: 2, background: "var(--wc-accent)", margin: "0 8px", borderRadius: 1, pointerEvents: "none" }} />
        )}
        {/* Drop-target indicator line AFTER the last row (new-cue drag from toolbar) */}
        {newCueDragType !== null && newCueDragInsertIdx === cues.length && (
          <div
            style={{
              height: 2,
              background: "#ef4444",
              margin: "0 8px",
              borderRadius: 1,
              pointerEvents: "none",
            }}
          />
        )}

        {isDragging && !dragOverCueId && !dragOverGroupId && fileDragInsertIdx === null && (
          <div
            style={{
              margin: "8px 16px",
              border: "2px dashed var(--wc-accent)",
              borderRadius: 6,
              padding: 16,
              textAlign: "center",
              color: "var(--wc-accent)",
              fontSize: 13,
              pointerEvents: "none",
            }}
          >
            Drop to create new Audio Cue
          </div>
        )}
      </div>

      {/* ── First-reorder hint (numbers stay fixed) ──────────────────────── */}
      {showRenumberHint && (
        <div
          style={{
            position: "absolute", bottom: 12, left: "50%", transform: "translateX(-50%)",
            zIndex: 2000, maxWidth: 520,
            display: "flex", alignItems: "center", gap: 12,
            background: "var(--wc-bg-surface)", border: "1px solid var(--wc-border-strong)",
            borderRadius: 8, boxShadow: "var(--wc-shadow-modal)", padding: "10px 14px",
          }}
        >
          <span style={{ fontSize: 12, color: "var(--wc-text)", lineHeight: 1.5 }}>
            Cue numbers stay fixed when you reorder. Use <strong>Action → Renumber All Cues</strong> to
            resequence, or enable auto-renumber in Preferences → General.
          </span>
          <button
            onClick={() => setShowRenumberHint(false)}
            style={{
              flexShrink: 0, background: "var(--wc-accent)", border: "none", borderRadius: 4,
              color: "var(--wc-accent-fg)", fontSize: 12, cursor: "pointer", padding: "4px 12px",
            }}
          >
            Got it
          </button>
        </div>
      )}

      {/* ── Row drag ghost ───────────────────────────────────────────────── */}
      {draggingCueId !== null && ghostState !== null && (() => {
        const cue = cues.find(c => c.id === draggingCueId)
          ?? flatItems.find(fi => fi.cue.id === draggingCueId)?.cue;
        return cue
          ? (
            <RowGhost
              cue={cue}
              x={ghostState.x}
              y={ghostState.y}
              rotation={ghostState.rotation}
              isLightTheme={isLightTheme}
              cueColorStyle={displayPrefs.cue_color_style}
              cueColorOpacity={displayPrefs.cue_color_opacity}
            />
          )
          : null;
      })()}

      {/* ── Column visibility menu ────────────────────────────────────────── */}
      {colMenuPos && (
        <ColumnMenu
          config={colConfig}
          pos={colMenuPos}
          onToggle={(id, visible) =>
            setColConfig((prev) => ({ ...prev, hidden: { ...prev.hidden, [id]: !visible } }))
          }
          onClose={() => setColMenuPos(null)}
        />
      )}

      {/* ── Inline / batch Output Patch popover ──────────────────────────── */}
      {outputPopover && (
        <OutputPatchPopover
          anchorRect={outputPopover.anchorRect}
          patches={outputPatches}
          defaultPatchId={defaultOutputPatchId}
          summary={outputPopover.summary}
          headerLabel={outputPopover.headerLabel}
          onSelect={(patchId) => {
            const targetIds = outputPopover.targetIds;
            void setSelectionOutputPatch(targetIds, patchId, () => void onRefreshRef.current());
          }}
          onClose={() => setOutputPopover(null)}
        />
      )}

      {/* ── Cue context menu ──────────────────────────────────────────────── */}
      {contextMenu && (
        <CueContextMenu
          menu={contextMenu}
          flatItems={flatItems}
          onClose={() => setContextMenu(null)}
          onRefresh={() => void onRefresh()}
        />
      )}
    </div>
  );
}
