import { describe, expect, it } from "vitest";
import {
  DEFAULT_CUE_COLOR_BY_TYPE,
  DEFAULT_CUE_COLOR_OPACITY,
  NAMED_CUE_COLORS,
  cueRowTextColors,
  cueRowTintRgba,
  hexToRgba,
  resolveCueColorHex,
} from "../cueColors";
import type { CueType } from "../types";

describe("resolveCueColorHex", () => {
  it("resolves named cue colors to their preset hex", () => {
    expect(resolveCueColorHex("red")).toBe("#ef4444");
    expect(resolveCueColorHex("blue")).toBe("#3b82f6");
    expect(resolveCueColorHex("white")).toBe("#f1f5f9");
    expect(resolveCueColorHex("black")).toBe("#334155");
    expect(resolveCueColorHex("BLUE")).toBe("#3b82f6");
  });

  it("returns null for none, empty, nullish, and invalid values", () => {
    expect(resolveCueColorHex("none")).toBeNull();
    expect(resolveCueColorHex("NONE")).toBeNull();
    expect(resolveCueColorHex("")).toBeNull();
    expect(resolveCueColorHex("   ")).toBeNull();
    expect(resolveCueColorHex(null)).toBeNull();
    expect(resolveCueColorHex(undefined)).toBeNull();
    expect(resolveCueColorHex("magenta")).toBeNull();
    expect(resolveCueColorHex("#12345")).toBeNull();
    expect(resolveCueColorHex("#zzzzzz")).toBeNull();
    expect(resolveCueColorHex("123456")).toBeNull();
  });

  it("normalizes 6-digit, 3-digit, and uppercase hex values to lowercase #rrggbb", () => {
    expect(resolveCueColorHex("#1a2b3c")).toBe("#1a2b3c");
    expect(resolveCueColorHex("#1A2B3C")).toBe("#1a2b3c");
    expect(resolveCueColorHex("#ABC")).toBe("#aabbcc");
    expect(resolveCueColorHex("#f0a")).toBe("#ff00aa");
    expect(resolveCueColorHex("  #FF8800 ")).toBe("#ff8800");
  });
});

describe("hexToRgba", () => {
  it("converts hex colors to rgba strings", () => {
    expect(hexToRgba("#3b82f6", 0.25)).toBe("rgba(59, 130, 246, 0.25)");
    expect(hexToRgba("#f0a", 0.5)).toBe("rgba(255, 0, 170, 0.5)");
  });
});

describe("cueRowTintRgba", () => {
  it("returns null for none and invalid colors", () => {
    expect(cueRowTintRgba("none")).toBeNull();
    expect(cueRowTintRgba(null)).toBeNull();
    expect(cueRowTintRgba("invalid")).toBeNull();
  });

  it("applies dark/navy mode alphas for default, selected, bright, and dark colors", () => {
    // Standard color (blue)
    expect(cueRowTintRgba("blue", { isLight: false, selected: false })).toBe("rgba(59, 130, 246, 0.24)");
    expect(cueRowTintRgba("blue", { isLight: false, selected: true })).toBe("rgba(59, 130, 246, 0.3)");

    // Very bright color (white, luminance > 0.72)
    expect(cueRowTintRgba("white", { isLight: false, selected: false })).toBe("rgba(241, 245, 249, 0.16)");
    expect(cueRowTintRgba("white", { isLight: false, selected: true })).toBe("rgba(241, 245, 249, 0.22)");

    // Very dark color (black, luminance < 0.08)
    expect(cueRowTintRgba("black", { isLight: false, selected: false })).toBe("rgba(51, 65, 85, 0.44)");
    expect(cueRowTintRgba("black", { isLight: false, selected: true })).toBe("rgba(51, 65, 85, 0.52)");
  });

  it("applies light mode alphas for default, white->slate, warm yellow, and dark colors", () => {
    // Standard color (blue)
    expect(cueRowTintRgba("blue", { isLight: true, selected: false })).toBe("rgba(59, 130, 246, 0.2)");
    expect(cueRowTintRgba("blue", { isLight: true, selected: true })).toBe("rgba(59, 130, 246, 0.28)");

    // Near-white uses soft slate so it stays visible on light rows
    expect(cueRowTintRgba("white", { isLight: true, selected: false })).toBe("rgba(148, 163, 184, 0.22)");
    expect(cueRowTintRgba("white", { isLight: true, selected: true })).toBe("rgba(148, 163, 184, 0.3)");

    // Warm yellow
    expect(cueRowTintRgba("yellow", { isLight: true, selected: false })).toBe("rgba(234, 179, 8, 0.26)");
    expect(cueRowTintRgba("yellow", { isLight: true, selected: true })).toBe("rgba(234, 179, 8, 0.34)");

    // Very dark color
    expect(cueRowTintRgba("black", { isLight: true, selected: false })).toBe("rgba(51, 65, 85, 0.16)");
    expect(cueRowTintRgba("black", { isLight: true, selected: true })).toBe("rgba(51, 65, 85, 0.22)");
  });

  it("scales row tint opacity cleanly from 0 to 1 around the 0.25 baseline", () => {
    expect(DEFAULT_CUE_COLOR_OPACITY).toBe(0.25);
    expect(cueRowTintRgba("blue", { isLight: false, opacity: 0 })).toBeNull();
    expect(cueRowTintRgba("blue", { isLight: false, opacity: -0.5 })).toBeNull();
    expect(cueRowTintRgba("blue", { isLight: false, opacity: 0.125 })).toBe("rgba(59, 130, 246, 0.12)");
    expect(cueRowTintRgba("blue", { isLight: false, opacity: 0.25 })).toBe("rgba(59, 130, 246, 0.24)");
    expect(cueRowTintRgba("blue", { isLight: false, opacity: 0.5 })).toBe("rgba(59, 130, 246, 0.493)");
    expect(cueRowTintRgba("blue", { isLight: false, opacity: 1 })).toBe("rgba(59, 130, 246, 1)");
    expect(cueRowTintRgba("blue", { isLight: false, opacity: 2 })).toBe("rgba(59, 130, 246, 1)");
  });
});

describe("cueRowTextColors", () => {
  it("returns null at default opacity and adapts text contrast at high opacity", () => {
    expect(cueRowTextColors("blue", { isLight: false, opacity: 0.25 })).toBeNull();
    expect(cueRowTextColors("yellow", { isLight: false, opacity: 0.85 })).toEqual({
      primary: "#0f172a",
      secondary: "#1e293b",
    });
    expect(cueRowTextColors("white", { isLight: false, opacity: 0.85 })).toEqual({
      primary: "#0f172a",
      secondary: "#1e293b",
    });
    expect(cueRowTextColors("blue", { isLight: true, opacity: 0.85 })).toEqual({
      primary: "#f8fafc",
      secondary: "#e2e8f0",
    });
    expect(cueRowTextColors("black", { isLight: true, opacity: 0.85 })).toEqual({
      primary: "#f8fafc",
      secondary: "#e2e8f0",
    });
  });
});

describe("DEFAULT_CUE_COLOR_BY_TYPE", () => {
  const ALL_CUE_TYPES: CueType[] = [
    "audio", "memo", "wait", "group", "fade", "stop", "devamp",
    "video", "image", "osc", "midi", "midi_file", "light", "mic",
    "timecode", "text", "camera", "script",
    "start", "pause", "resume", "load", "reset", "goto", "arm", "disarm",
  ];

  it("covers every cue type with a valid named color", () => {
    const validNames = new Set(NAMED_CUE_COLORS.map((c) => c.value));
    for (const cueType of ALL_CUE_TYPES) {
      const color = DEFAULT_CUE_COLOR_BY_TYPE[cueType];
      expect(validNames.has(color as (typeof NAMED_CUE_COLORS)[number]["value"])).toBe(true);
    }
    expect(Object.keys(DEFAULT_CUE_COLOR_BY_TYPE).sort()).toEqual([...ALL_CUE_TYPES].sort());
  });
});
