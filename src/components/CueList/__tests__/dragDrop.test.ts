import { afterEach, describe, expect, it, vi } from "vitest";

import {
  executeCueListFileDrop,
  getDevicePixelRatio,
  physicalToLogical,
  resolveCueListInsertPlan,
  resolveFileDragTarget,
  type CueListDropDeps,
  type CueListRowHit,
  type DropNotice,
  type FlatCueItem,
  type RectLike,
} from "../CueListView";
import {
  executeCartFileDrop,
  resolveCartDropIndex,
  type CartDropDeps,
} from "../CartView";
import type { CueSummary } from "../../../lib/types";

function makeCue(id: string, cueType: CueSummary["cue_type"], name: string, children?: CueSummary[]): CueSummary {
  return {
    id,
    cue_type: cueType,
    name,
    number: null,
    notes: "",
    state: "standby",
    continue_mode: "do_not_continue",
    color: "none",
    pre_wait_ms: 0,
    post_wait_ms: 0,
    duration_ms: null,
    file_path: null,
    is_loading: false,
    is_disabled: false,
    is_broken: false,
    is_warning: false,
    seekable: false,
    file_duration_ms: null,
    children,
  };
}

afterEach(() => {
  vi.unstubAllGlobals();
});

describe("HiDPI physicalToLogical & getDevicePixelRatio", () => {
  it("converts physical coordinates across DPR 1.0, 1.5, and 2.0", () => {
    vi.stubGlobal("window", { devicePixelRatio: 1 });
    expect(getDevicePixelRatio()).toBe(1);
    expect(physicalToLogical({ x: 300, y: 450 })).toEqual({ x: 300, y: 450 });

    vi.stubGlobal("window", { devicePixelRatio: 1.5 });
    expect(getDevicePixelRatio()).toBe(1.5);
    expect(physicalToLogical({ x: 300, y: 450 })).toEqual({ x: 200, y: 300 });

    vi.stubGlobal("window", { devicePixelRatio: 2 });
    expect(getDevicePixelRatio()).toBe(2);
    expect(physicalToLogical({ x: 300, y: 450 })).toEqual({ x: 150, y: 225 });
  });

  it("falls back safely to DPR 1 on missing, zero, negative, or NaN devicePixelRatio", () => {
    vi.stubGlobal("window", { devicePixelRatio: 0 });
    expect(getDevicePixelRatio()).toBe(1);

    vi.stubGlobal("window", { devicePixelRatio: -2 });
    expect(getDevicePixelRatio()).toBe(1);

    vi.stubGlobal("window", { devicePixelRatio: Number.NaN });
    expect(getDevicePixelRatio()).toBe(1);

    expect(physicalToLogical({ x: 120, y: 240 }, 0)).toEqual({ x: 120, y: 240 });
  });
});

describe("CueListView resolveFileDragTarget", () => {
  const containerRect: RectLike = { left: 20, right: 620, top: 100, bottom: 500 };
  const rows: CueListRowHit[] = [
    { cueId: "cue-1", cueIndex: 0, isGroup: false, rect: { left: 20, right: 620, top: 100, bottom: 130 } },
    { cueId: "grp-1", cueIndex: 1, isGroup: true,  rect: { left: 20, right: 620, top: 130, bottom: 160 } },
    { cueId: "cue-2", cueIndex: 2, isGroup: false, rect: { left: 20, right: 620, top: 160, bottom: 190 } },
  ];

  it.each([1.0, 1.5, 2.0])(
    "hits edge insert, row middle assign, group middle, and empty area accurately at DPR %s",
    (dpr) => {
      vi.stubGlobal("window", { devicePixelRatio: dpr });

      // Top 8px edge of cue-1 (logical y=103) -> insertIdx 0
      expect(resolveFileDragTarget({ x: 100 * dpr, y: 103 * dpr }, containerRect, rows, 3)).toEqual({
        inBounds: true,
        insertIdx: 0,
        assignId: null,
        groupId: null,
      });

      // Middle of cue-1 (logical y=115) -> assignId cue-1
      expect(resolveFileDragTarget({ x: 100 * dpr, y: 115 * dpr }, containerRect, rows, 3)).toEqual({
        inBounds: true,
        insertIdx: null,
        assignId: "cue-1",
        groupId: null,
      });

      // Bottom 8px edge of cue-1 (logical y=126) -> insertIdx 1
      expect(resolveFileDragTarget({ x: 100 * dpr, y: 126 * dpr }, containerRect, rows, 3)).toEqual({
        inBounds: true,
        insertIdx: 1,
        assignId: null,
        groupId: null,
      });

      // Middle of grp-1 (logical y=145) -> groupId grp-1
      expect(resolveFileDragTarget({ x: 100 * dpr, y: 145 * dpr }, containerRect, rows, 3)).toEqual({
        inBounds: true,
        insertIdx: null,
        assignId: null,
        groupId: "grp-1",
      });

      // Empty space below last row (logical y=300) -> insertIdx flatLength (3)
      expect(resolveFileDragTarget({ x: 100 * dpr, y: 300 * dpr }, containerRect, rows, 3)).toEqual({
        inBounds: true,
        insertIdx: 3,
        assignId: null,
        groupId: null,
      });
    },
  );

  it("rejects out-of-bounds coordinates over header/toolbar/inspector even when scrolled", () => {
    vi.stubGlobal("window", { devicePixelRatio: 2 });
    const scrolledRows: CueListRowHit[] = [
      // Scrolled above containerRect.top (100)
      { cueId: "cue-scrolled-out", cueIndex: 0, isGroup: false, rect: { left: 20, right: 620, top: 40, bottom: 70 } },
      { cueId: "cue-visible", cueIndex: 1, isGroup: false, rect: { left: 20, right: 620, top: 100, bottom: 130 } },
    ];

    // Over header/toolbar (logical y=80 < containerRect.top=100)
    expect(resolveFileDragTarget({ x: 200, y: 160 }, containerRect, scrolledRows, 2)).toEqual({
      inBounds: false,
      insertIdx: null,
      assignId: null,
      groupId: null,
    });

    // Over right Inspector panel (logical x=700 > containerRect.right=620)
    expect(resolveFileDragTarget({ x: 1400, y: 230 }, containerRect, scrolledRows, 2)).toEqual({
      inBounds: false,
      insertIdx: null,
      assignId: null,
      groupId: null,
    });

    // Inside container on the visible row (logical y=115)
    expect(resolveFileDragTarget({ x: 200, y: 230 }, containerRect, scrolledRows, 2)).toEqual({
      inBounds: true,
      insertIdx: null,
      assignId: "cue-visible",
      groupId: null,
    });
  });
});

describe("CartView resolveCartDropIndex", () => {
  const containerRect: RectLike = { left: 0, right: 500, top: 50, bottom: 450 };
  const tileRects: RectLike[] = [
    { left: 12, right: 172, top: 62, bottom: 152 },
    { left: 180, right: 340, top: 62, bottom: 152 },
    { left: 12, right: 172, top: 160, bottom: 250 },
  ];

  it.each([1.0, 1.5, 2.0])("maps 2D tile grid drop positions accurately at DPR %s", (dpr) => {
    vi.stubGlobal("window", { devicePixelRatio: dpr });

    // Left half of tile 1 (logical x=200, y=100) -> index 1
    expect(resolveCartDropIndex({ x: 200 * dpr, y: 100 * dpr }, containerRect, tileRects)).toEqual({
      inBounds: true,
      insertIndex: 1,
    });

    // Right half of tile 1 (logical x=300, y=100) -> passes tile 1, hits row above tile 2 (y=100 < 160) -> index 2
    expect(resolveCartDropIndex({ x: 300 * dpr, y: 100 * dpr }, containerRect, tileRects)).toEqual({
      inBounds: true,
      insertIndex: 2,
    });

    // Empty space below row 2 (logical x=300, y=300) -> index 3
    expect(resolveCartDropIndex({ x: 300 * dpr, y: 300 * dpr }, containerRect, tileRects)).toEqual({
      inBounds: true,
      insertIndex: 3,
    });
  });

  it("returns inBounds: false when cursor is outside cart container", () => {
    vi.stubGlobal("window", { devicePixelRatio: 1.5 });
    expect(resolveCartDropIndex({ x: 300, y: 30 }, containerRect, tileRects)).toEqual({
      inBounds: false,
      insertIndex: 3,
    });
    expect(resolveCartDropIndex({ x: 900, y: 150 }, containerRect, tileRects)).toEqual({
      inBounds: false,
      insertIndex: 3,
    });
  });
});

describe("CueListView group insertion & batch drop execution", () => {
  it("maps flat insertIdx across expanded groups to correct parent-group or top-level index", () => {
    const c1 = makeCue("c1", "audio", "Child 1");
    const c2 = makeCue("c2", "audio", "Child 2");
    const grp = makeCue("grp", "group", "Group 1", [c1, c2]);
    const top2 = makeCue("top2", "audio", "Top 2");

    const flatItems: FlatCueItem[] = [
      { cue: grp, depth: 0, parentGroupId: null },
      { cue: c1, depth: 1, parentGroupId: "grp" },
      { cue: c2, depth: 1, parentGroupId: "grp" },
      { cue: top2, depth: 0, parentGroupId: null },
    ];

    expect(resolveCueListInsertPlan(flatItems, 0)).toEqual({ kind: "top_level", position: 0 });
    expect(resolveCueListInsertPlan(flatItems, 1)).toEqual({ kind: "group", groupId: "grp", position: 0 });
    expect(resolveCueListInsertPlan(flatItems, 2)).toEqual({ kind: "group", groupId: "grp", position: 1 });
    // Before top2 (flat index 3) must map to top-level index 1, NOT 3!
    expect(resolveCueListInsertPlan(flatItems, 3)).toEqual({ kind: "top_level", position: 1 });
    expect(resolveCueListInsertPlan(flatItems, 4)).toEqual({ kind: "top_level", position: 2 });
  });

  it("assigns to an existing audio cue inside an expanded group instead of duplicating", async () => {
    const child = makeCue("child-audio", "audio", "Existing Child");
    const grp = makeCue("grp", "group", "Group", [child]);
    const flatItems: FlatCueItem[] = [
      { cue: grp, depth: 0, parentGroupId: null },
      { cue: child, depth: 1, parentGroupId: "grp" },
    ];

    const addCue = vi.fn<CueListDropDeps["addCue"]>();
    const setFileForCue = vi.fn<CueListDropDeps["setFileForCue"]>().mockResolvedValue(undefined);
    const updateCue = vi.fn<CueListDropDeps["updateCue"]>();
    const addCueToGroup = vi.fn<CueListDropDeps["addCueToGroup"]>();
    const onRefresh = vi.fn();
    const onDropNotice = vi.fn<(n: DropNotice) => void>();

    await executeCueListFileDrop({
      paths: ["C:\\audio\\Kick.mp3"],
      target: { inBounds: true, insertIdx: null, assignId: "child-audio", groupId: null },
      cues: [grp],
      flatItems,
      deps: { addCue, setFileForCue, updateCue, addCueToGroup },
      onSelectCueId: vi.fn(),
      onRefresh,
      onDropNotice,
    });

    expect(addCue).not.toHaveBeenCalled();
    expect(setFileForCue).toHaveBeenCalledWith("audio", "child-audio", "C:\\audio\\Kick.mp3");
    expect(onRefresh).toHaveBeenCalledTimes(1);
    expect(onDropNotice).not.toHaveBeenCalled();
  });

  it("warns on all-non-media drops and skips unsupported files in mixed drops", async () => {
    const addCue = vi.fn<CueListDropDeps["addCue"]>().mockResolvedValue("new-1");
    const setFileForCue = vi.fn<CueListDropDeps["setFileForCue"]>().mockResolvedValue(undefined);
    const updateCue = vi.fn<CueListDropDeps["updateCue"]>().mockResolvedValue(undefined);
    const addCueToGroup = vi.fn<CueListDropDeps["addCueToGroup"]>().mockResolvedValue(undefined);
    const onRefresh = vi.fn();
    const onDropNotice = vi.fn<(n: DropNotice) => void>();

    // All non-media
    await executeCueListFileDrop({
      paths: ["C:\\docs\\notes.txt", "C:\\docs\\script.pdf"],
      target: { inBounds: true, insertIdx: 0, assignId: null, groupId: null },
      cues: [],
      flatItems: [],
      deps: { addCue, setFileForCue, updateCue, addCueToGroup },
      onSelectCueId: vi.fn(),
      onRefresh,
      onDropNotice,
    });

    expect(addCue).not.toHaveBeenCalled();
    expect(onRefresh).not.toHaveBeenCalled();
    expect(onDropNotice).toHaveBeenCalledWith(
      expect.objectContaining({
        level: "warning",
        title: "Unsupported file type",
        message: expect.stringContaining("notes.txt"),
      }),
    );

    onDropNotice.mockClear();

    // Mixed drop
    await executeCueListFileDrop({
      paths: ["C:\\audio\\a.mp3", "C:\\docs\\notes.txt", "C:\\audio\\b.wav"],
      target: { inBounds: true, insertIdx: 0, assignId: null, groupId: null },
      cues: [],
      flatItems: [],
      deps: { addCue, setFileForCue, updateCue, addCueToGroup },
      onSelectCueId: vi.fn(),
      onRefresh,
      onDropNotice,
    });

    expect(addCue).toHaveBeenCalledTimes(2);
    expect(addCue).toHaveBeenNthCalledWith(1, "audio", 0);
    expect(addCue).toHaveBeenNthCalledWith(2, "audio", 1);
    expect(onRefresh).toHaveBeenCalledTimes(1);
    expect(onDropNotice).toHaveBeenCalledWith(
      expect.objectContaining({
        level: "warning",
        title: "Some dropped files were skipped",
        message: expect.stringContaining("notes.txt"),
      }),
    );
  });

  it("refreshes once across a batch drop and aggregates partial IPC errors without aborting remaining files", async () => {
    let seq = 0;
    const addCue = vi.fn<CueListDropDeps["addCue"]>().mockImplementation(async () => `id-${++seq}`);
    const setFileForCue = vi
      .fn<CueListDropDeps["setFileForCue"]>()
      .mockImplementation(async (_t, _id, p) => {
        if (p.endsWith("bad.mp3")) throw new Error("permission denied");
      });
    const updateCue = vi.fn<CueListDropDeps["updateCue"]>().mockResolvedValue(undefined);
    const addCueToGroup = vi.fn<CueListDropDeps["addCueToGroup"]>().mockResolvedValue(undefined);
    const onRefresh = vi.fn();
    const onSelectCueId = vi.fn();
    const onDropNotice = vi.fn<(n: DropNotice) => void>();

    await executeCueListFileDrop({
      paths: ["C:\\a\\one.mp3", "C:\\a\\bad.mp3", "C:\\a\\three.mp3"],
      target: { inBounds: true, insertIdx: null, assignId: null, groupId: null },
      cues: [],
      flatItems: [],
      deps: { addCue, setFileForCue, updateCue, addCueToGroup },
      onSelectCueId,
      onRefresh,
      onDropNotice,
    });

    expect(addCue).toHaveBeenCalledTimes(3);
    expect(updateCue).toHaveBeenCalledWith("id-1", { name: "one" });
    expect(updateCue).toHaveBeenCalledWith("id-3", { name: "three" });
    expect(onSelectCueId).toHaveBeenCalledWith("id-3");
    expect(onRefresh).toHaveBeenCalledTimes(1);
    expect(onDropNotice).toHaveBeenCalledWith(
      expect.objectContaining({
        level: "error",
        title: "Failed to import dropped file",
        message: expect.stringContaining("bad.mp3: Error: permission denied"),
      }),
    );
  });
});

describe("CartView batch drop execution", () => {
  it("creates cues at consecutive indices, calls onRefresh once, and surfaces non-media/error notices", async () => {
    let seq = 0;
    const addCue = vi.fn<CartDropDeps["addCue"]>().mockImplementation(async () => `cart-${++seq}`);
    const setFileForCue = vi
      .fn<CartDropDeps["setFileForCue"]>()
      .mockImplementation(async (_t, _id, p) => {
        if (p.endsWith("corrupt.mp3")) throw new Error("unreadable");
      });
    const updateCue = vi.fn<CartDropDeps["updateCue"]>().mockResolvedValue(undefined);
    const onRefresh = vi.fn();
    const onDropNotice = vi.fn<(n: DropNotice) => void>();

    await executeCartFileDrop({
      paths: ["C:\\a\\intro.mp3", "C:\\a\\readme.txt", "C:\\a\\corrupt.mp3", "C:\\a\\outro.wav"],
      target: { inBounds: true, insertIndex: 2 },
      deps: { addCue, setFileForCue, updateCue },
      onRefresh,
      onDropNotice,
    });

    expect(addCue).toHaveBeenNthCalledWith(1, "audio", 2);
    expect(addCue).toHaveBeenNthCalledWith(2, "audio", 3);
    expect(addCue).toHaveBeenNthCalledWith(3, "audio", 3); // did not increment after failed corrupt.mp3
    expect(onRefresh).toHaveBeenCalledTimes(1);
    expect(onDropNotice).toHaveBeenCalledWith(
      expect.objectContaining({
        level: "warning",
        message: expect.stringContaining("readme.txt"),
      }),
    );
    expect(onDropNotice).toHaveBeenCalledWith(
      expect.objectContaining({
        level: "error",
        message: expect.stringContaining("corrupt.mp3"),
      }),
    );
  });
});
