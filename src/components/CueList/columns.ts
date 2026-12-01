// Column definitions and config helpers for the Cue List table.

import type { CueType } from "../../lib/types";

export type ColumnId =
  | "playhead"
  | "led"
  | "number"
  | "name"
  | "notes"
  | "target"
  | "output"
  | "start_time"
  | "type"
  | "pre_wait"
  | "duration"
  | "post_wait"
  | "continue";

export interface ColumnDef {
  id: ColumnId;
  label: string;
  /** Longer human-readable label used in the column visibility menu. */
  menuLabel?: string;
  /** Default pixel width. */
  defaultWidth: number;
  /** Minimum drag width in px. */
  minWidth: number;
  /** Cannot be hidden or reordered. */
  fixed: boolean;
  /** Shows a resize drag handle on the right edge. */
  resizable: boolean;
  /** Hidden by default for fresh configs and when migrating older saved configs. */
  defaultHidden?: boolean;
  /** Sticks to the right edge of the scroll container — always visible. */
  stickyRight?: boolean;
}

export const DEFAULT_COLUMNS: ColumnDef[] = [
  { id: "playhead",   label: "▶",         defaultWidth: 28,  minWidth: 24, fixed: true,  resizable: false },
  { id: "led",        label: "",          defaultWidth: 20,  minWidth: 16, fixed: true,  resizable: false },
  { id: "number",     label: "#",         defaultWidth: 60,  minWidth: 36, fixed: false, resizable: true  },
  { id: "name",       label: "Name",      defaultWidth: 200, minWidth: 80, fixed: true,  resizable: true  },
  { id: "notes",      label: "Notes",     defaultWidth: 220, minWidth: 60, fixed: false, resizable: true  },
  { id: "target",     label: "Target",    defaultWidth: 180, minWidth: 80, fixed: false, resizable: true  },
  { id: "output",     label: "Output",    defaultWidth: 90,  minWidth: 50, fixed: false, resizable: true  },
  { id: "start_time", label: "Start (s)", menuLabel: "Start Time (s)", defaultWidth: 78, minWidth: 56, fixed: false, resizable: true, defaultHidden: true },
  { id: "type",       label: "T",         defaultWidth: 32,  minWidth: 28, fixed: false, resizable: true  },
  { id: "pre_wait",   label: "Pre-W",     defaultWidth: 64,  minWidth: 48, fixed: false, resizable: true  },
  { id: "duration",   label: "Dur",       defaultWidth: 64,  minWidth: 48, fixed: false, resizable: true  },
  { id: "post_wait",  label: "Post-W",    defaultWidth: 64,  minWidth: 48, fixed: false, resizable: true  },
  { id: "continue",   label: "C",         defaultWidth: 36,  minWidth: 28, fixed: false, resizable: true  },
];

const DEFAULT_ORDER: ColumnId[] = DEFAULT_COLUMNS.map((d) => d.id);

const DEFAULT_HIDDEN: Partial<Record<ColumnId, boolean>> = Object.fromEntries(
  DEFAULT_COLUMNS.filter((d) => d.defaultHidden).map((d) => [d.id, true]),
);

// ---------------------------------------------------------------------------
// Persisted config shape
// ---------------------------------------------------------------------------

export interface ColumnConfig {
  /** Per-column pixel width overrides (absent = use defaultWidth). */
  widths: Partial<Record<ColumnId, number>>;
  /** Columns explicitly hidden by the user. */
  hidden: Partial<Record<ColumnId, boolean>>;
  /** User-defined display order (all column IDs, including hidden). */
  order: ColumnId[];
}

export const DEFAULT_COLUMN_CONFIG: ColumnConfig = {
  widths: {},
  hidden: DEFAULT_HIDDEN,
  order: DEFAULT_ORDER,
};

const LS_KEY = "inkue_column_config_v2";

export function loadColumnConfig(): ColumnConfig {
  try {
    const raw = localStorage.getItem(LS_KEY);
    if (!raw) return DEFAULT_COLUMN_CONFIG;
    const parsed = JSON.parse(raw) as Partial<ColumnConfig>;
    // Keep only IDs that still exist.
    const savedOrder = ((parsed.order ?? []) as string[]).filter((id) =>
      DEFAULT_ORDER.includes(id as ColumnId),
    ) as ColumnId[];
    const order: ColumnId[] = [...savedOrder];
    const parsedHidden: Partial<Record<ColumnId, boolean>> = parsed.hidden ?? {};
    const hidden: Partial<Record<ColumnId, boolean>> = { ...parsedHidden };

    // Migrate newly introduced columns absent from the saved config:
    // - Insert right after their preceding default neighbor (or append if absent)
    //   so enabling a new column lands in its natural spot instead of the far right.
    // - Respect `defaultHidden` unless the user already saved an explicit visibility.
    for (let i = 0; i < DEFAULT_COLUMNS.length; i++) {
      const def = DEFAULT_COLUMNS[i];
      if (order.includes(def.id)) continue;

      let inserted = false;
      for (let j = i - 1; j >= 0; j--) {
        const prevPos = order.indexOf(DEFAULT_COLUMNS[j].id);
        if (prevPos >= 0) {
          order.splice(prevPos + 1, 0, def.id);
          inserted = true;
          break;
        }
      }
      if (!inserted) {
        order.push(def.id);
      }

      if (def.defaultHidden && !(def.id in parsedHidden)) {
        hidden[def.id] = true;
      }
    }

    // Ensure "led" always sits right after "playhead" (migration for older configs).
    const phPos = order.indexOf("playhead");
    const ldPos = order.indexOf("led");
    if (phPos >= 0 && ldPos >= 0 && ldPos !== phPos + 1) {
      order.splice(ldPos, 1);
      order.splice(phPos + 1, 0, "led");
    }

    return {
      widths: parsed.widths ?? {},
      hidden,
      order,
    };
  } catch {
    return DEFAULT_COLUMN_CONFIG;
  }
}

export function saveColumnConfig(c: ColumnConfig): void {
  try {
    localStorage.setItem(LS_KEY, JSON.stringify(c));
  } catch {
    // ignore (private / storage-full)
  }
}

// ---------------------------------------------------------------------------
// Derived helpers
// ---------------------------------------------------------------------------

/** All column defs in user-defined order (including hidden). */
export function getOrderedDefs(config: ColumnConfig): ColumnDef[] {
  return config.order
    .map((id) => DEFAULT_COLUMNS.find((d) => d.id === id))
    .filter((d): d is ColumnDef => d != null);
}

/** Visible column defs in user-defined order. */
export function getVisibleDefs(config: ColumnConfig): ColumnDef[] {
  return getOrderedDefs(config).filter((d) => !config.hidden[d.id]);
}

/** CSS grid-template-columns string — all pixel values, no fr units. */
export function buildGridCols(visibleDefs: ColumnDef[], config: ColumnConfig): string {
  return visibleDefs
    .map((d) => {
      const px = config.widths[d.id] ?? d.defaultWidth;
      return `${px}px`;
    })
    .join(" ");
}

// ---------------------------------------------------------------------------
// Cell formatting helpers
// ---------------------------------------------------------------------------

export interface FormattedStartTime {
  text: string;
  isZero: boolean;
  tooltip: string;
}

function formatMmSsMmm(ms: number): string {
  const totalMs = Math.max(0, Math.round(ms));
  const mins = Math.floor(totalMs / 60000);
  const secs = Math.floor((totalMs % 60000) / 1000);
  const remMs = totalMs % 1000;
  return `${String(mins).padStart(2, "0")}:${String(secs).padStart(2, "0")}.${String(remMs).padStart(3, "0")}`;
}

/**
 * Format a cue's clip start time in exact decimal seconds (3 decimal places)
 * for the Cue List's Start Time (s) column.
 *
 * Returns `null` for cue types that do not have a media start time (anything
 * other than `"audio"` or `"video"`).
 */
export function formatStartTimeSeconds(
  startTimeMs: number | null | undefined,
  cueType: CueType,
): FormattedStartTime | null {
  if (cueType !== "audio" && cueType !== "video") return null;
  const ms = Math.max(0, startTimeMs ?? 0);
  const text = `${(ms / 1000).toFixed(3)}s`;
  const tooltip = `Start time: ${text} (${formatMmSsMmm(ms)})`;
  return {
    text,
    isZero: ms === 0,
    tooltip,
  };
}
