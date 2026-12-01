import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import {
  DEFAULT_COLUMNS,
  DEFAULT_COLUMN_CONFIG,
  formatStartTimeSeconds,
  getVisibleDefs,
  loadColumnConfig,
  type ColumnId,
} from "../columns";
import type { CueType } from "../../../lib/types";

const LS_KEY = "inkue_column_config_v2";

function createMemoryStorage() {
  const store = new Map<string, string>();
  return {
    getItem: (key: string) => store.get(key) ?? null,
    setItem: (key: string, value: string) => {
      store.set(key, String(value));
    },
    removeItem: (key: string) => {
      store.delete(key);
    },
    clear: () => {
      store.clear();
    },
    key: (index: number) => Array.from(store.keys())[index] ?? null,
    get length() {
      return store.size;
    },
  };
}

describe("CueList columns config & migration", () => {
  beforeEach(() => {
    vi.stubGlobal("localStorage", createMemoryStorage());
  });

  afterEach(() => {
    vi.unstubAllGlobals();
  });

  it("hides start_time by default and orders it immediately after output", () => {
    const startDef = DEFAULT_COLUMNS.find((d) => d.id === "start_time");
    expect(startDef).toBeDefined();
    expect(startDef?.label).toBe("Start (s)");
    expect(startDef?.menuLabel).toBe("Start Time (s)");
    expect(startDef?.defaultHidden).toBe(true);

    expect(DEFAULT_COLUMN_CONFIG.hidden.start_time).toBe(true);

    const outputIdx = DEFAULT_COLUMN_CONFIG.order.indexOf("output");
    const startIdx = DEFAULT_COLUMN_CONFIG.order.indexOf("start_time");
    expect(outputIdx).toBeGreaterThanOrEqual(0);
    expect(startIdx).toBe(outputIdx + 1);

    const visibleIds = getVisibleDefs(DEFAULT_COLUMN_CONFIG).map((d) => d.id);
    expect(visibleIds).not.toContain("start_time");
  });

  it("migrates legacy inkue_column_config_v2 missing start_time: stays hidden and inserts after output", () => {
    const legacyOrder: ColumnId[] = [
      "playhead",
      "led",
      "number",
      "name",
      "notes",
      "target",
      "output",
      "type",
      "pre_wait",
      "duration",
      "post_wait",
      "continue",
    ];
    localStorage.setItem(
      LS_KEY,
      JSON.stringify({
        widths: { name: 240 },
        hidden: { notes: true },
        order: legacyOrder,
      }),
    );

    const loaded = loadColumnConfig();
    expect(loaded.hidden.start_time).toBe(true);
    expect(loaded.hidden.notes).toBe(true);
    expect(loaded.widths.name).toBe(240);

    const outputIdx = loaded.order.indexOf("output");
    const startIdx = loaded.order.indexOf("start_time");
    expect(startIdx).toBe(outputIdx + 1);

    // When toggled on, start_time appears right next to output.
    const visibleAfterToggle = getVisibleDefs({
      ...loaded,
      hidden: { ...loaded.hidden, start_time: false },
    }).map((d) => d.id);
    expect(visibleAfterToggle[visibleAfterToggle.indexOf("output") + 1]).toBe("start_time");
  });

  it("inserts missing start_time after reordered output in legacy config", () => {
    const legacyCustomOrder: ColumnId[] = [
      "playhead",
      "led",
      "name",
      "output",
      "number",
      "target",
      "notes",
      "type",
      "pre_wait",
      "duration",
      "post_wait",
      "continue",
    ];
    localStorage.setItem(
      LS_KEY,
      JSON.stringify({
        widths: {},
        hidden: {},
        order: legacyCustomOrder,
      }),
    );

    const loaded = loadColumnConfig();
    expect(loaded.hidden.start_time).toBe(true);
    expect(loaded.order.indexOf("start_time")).toBe(loaded.order.indexOf("output") + 1);
  });

  it("preserves explicit start_time visibility when saved as hidden: { start_time: false }", () => {
    localStorage.setItem(
      LS_KEY,
      JSON.stringify({
        widths: {},
        hidden: { start_time: false },
        order: DEFAULT_COLUMN_CONFIG.order,
      }),
    );

    const loaded = loadColumnConfig();
    expect(loaded.hidden.start_time).toBe(false);
    expect(getVisibleDefs(loaded).map((d) => d.id)).toContain("start_time");
  });
});

describe("formatStartTimeSeconds", () => {
  it("formats audio cues with null, 0, and trimmed start times", () => {
    expect(formatStartTimeSeconds(null, "audio")).toEqual({
      text: "0.000s",
      isZero: true,
      tooltip: "Start time: 0.000s (00:00.000)",
    });

    expect(formatStartTimeSeconds(undefined, "audio")).toEqual({
      text: "0.000s",
      isZero: true,
      tooltip: "Start time: 0.000s (00:00.000)",
    });

    expect(formatStartTimeSeconds(0, "audio")).toEqual({
      text: "0.000s",
      isZero: true,
      tooltip: "Start time: 0.000s (00:00.000)",
    });

    expect(formatStartTimeSeconds(12345, "audio")).toEqual({
      text: "12.345s",
      isZero: false,
      tooltip: "Start time: 12.345s (00:12.345)",
    });

    expect(formatStartTimeSeconds(75500, "audio")).toEqual({
      text: "75.500s",
      isZero: false,
      tooltip: "Start time: 75.500s (01:15.500)",
    });
  });

  it("formats video cues with 0 and trimmed start times", () => {
    expect(formatStartTimeSeconds(0, "video")).toEqual({
      text: "0.000s",
      isZero: true,
      tooltip: "Start time: 0.000s (00:00.000)",
    });

    expect(formatStartTimeSeconds(2500, "video")).toEqual({
      text: "2.500s",
      isZero: false,
      tooltip: "Start time: 2.500s (00:02.500)",
    });
  });

  it("returns null for non-media cue types", () => {
    const nonMedia: CueType[] = ["group", "fade", "wait", "memo", "midi_file"];
    for (const cueType of nonMedia) {
      expect(formatStartTimeSeconds(0, cueType)).toBeNull();
      expect(formatStartTimeSeconds(5000, cueType)).toBeNull();
      expect(formatStartTimeSeconds(null, cueType)).toBeNull();
    }
  });
});
