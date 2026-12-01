import { useEffect, useState } from "react";
import type { CueColor, CueType } from "./types";

export const NAMED_CUE_COLORS: { value: CueColor; hex: string; label: string }[] = [
  { value: "none",   hex: "transparent", label: "None"   },
  { value: "red",    hex: "#ef4444",     label: "Red"    },
  { value: "orange", hex: "#f97316",     label: "Orange" },
  { value: "yellow", hex: "#eab308",     label: "Yellow" },
  { value: "green",  hex: "#22c55e",     label: "Green"  },
  { value: "cyan",   hex: "#06b6d4",     label: "Cyan"   },
  { value: "blue",   hex: "#3b82f6",     label: "Blue"   },
  { value: "purple", hex: "#a855f7",     label: "Purple" },
  { value: "pink",   hex: "#ec4899",     label: "Pink"   },
  { value: "white",  hex: "#f1f5f9",     label: "White"  },
  { value: "black",  hex: "#334155",     label: "Black"  },
];

const NAMED_HEX_BY_KEY: Record<string, string> = Object.fromEntries(
  NAMED_CUE_COLORS.filter((c) => c.value !== "none").map((c) => [c.value, c.hex]),
);

export const DEFAULT_CUE_COLOR_BY_TYPE: Record<CueType, string> = {
  audio: "blue",
  video: "purple",
  image: "green",
  stop: "red",
  fade: "pink",
  wait: "orange",
  group: "yellow",
  light: "yellow",
  mic: "green",
  osc: "cyan",
  camera: "cyan",
  text: "cyan",
  timecode: "cyan",
  devamp: "yellow",
  midi: "white",
  midi_file: "white",
  script: "white",
  memo: "none",
  start: "green",
  resume: "green",
  pause: "yellow",
  load: "yellow",
  reset: "cyan",
  goto: "cyan",
  arm: "orange",
  disarm: "orange",
};

/**
 * Resolve a `CueColor` (named preset or `#rgb` / `#rrggbb`) to a normalized
 * lowercase `#rrggbb` string, or `null` for `"none"`, empty, or invalid input.
 */
export function resolveCueColorHex(color: string | null | undefined): string | null {
  if (!color) return null;
  const trimmed = color.trim().toLowerCase();
  if (!trimmed || trimmed === "none") return null;

  if (trimmed in NAMED_HEX_BY_KEY) {
    return NAMED_HEX_BY_KEY[trimmed];
  }

  const hex6 = /^#([0-9a-f]{6})$/.exec(trimmed);
  if (hex6) return `#${hex6[1]}`;

  const hex3 = /^#([0-9a-f])([0-9a-f])([0-9a-f])$/.exec(trimmed);
  if (hex3) return `#${hex3[1]}${hex3[1]}${hex3[2]}${hex3[2]}${hex3[3]}${hex3[3]}`;

  return null;
}

function parseHexRgb(hex: string): [number, number, number] | null {
  const normalized = resolveCueColorHex(hex);
  if (!normalized) return null;
  const n = parseInt(normalized.slice(1), 16);
  return [(n >> 16) & 255, (n >> 8) & 255, n & 255];
}

/** Convert `#rrggbb` (or `#rgb`) to `rgba(r, g, b, alpha)`. */
export function hexToRgba(hex: string, alpha: number): string {
  const rgb = parseHexRgb(hex);
  if (!rgb) return hex;
  return `rgba(${rgb[0]}, ${rgb[1]}, ${rgb[2]}, ${alpha})`;
}

function relativeLuminance(r: number, g: number, b: number): number {
  const lin = (channel: number) => {
    const c = channel / 255;
    return c <= 0.03928 ? c / 12.92 : Math.pow((c + 0.055) / 1.055, 2.4);
  };
  return 0.2126 * lin(r) + 0.7152 * lin(g) + 0.0722 * lin(b);
}

export const DEFAULT_CUE_COLOR_OPACITY = 0.25;

/**
 * Resolve `[r, g, b, alpha]` for a theme- and luminance-calibrated translucent
 * row/tile tint for a cue color, or `null` when the cue has no color or opacity is 0.
 */
function resolveRowTintParts(
  color: string | null | undefined,
  opts?: { isLight?: boolean; selected?: boolean; opacity?: number },
): [number, number, number, number] | null {
  const hex = resolveCueColorHex(color);
  if (!hex) return null;
  const rgb = parseHexRgb(hex);
  if (!rgb) return null;

  const rawOpacity = opts?.opacity;
  const opacity =
    typeof rawOpacity === "number" && Number.isFinite(rawOpacity)
      ? Math.max(0, Math.min(1, rawOpacity))
      : DEFAULT_CUE_COLOR_OPACITY;
  if (opacity <= 0) return null;

  const [r, g, b] = rgb;
  const lum = relativeLuminance(r, g, b);
  const isLight = opts?.isLight ?? false;
  const selected = opts?.selected ?? false;

  let tr = r;
  let tg = g;
  let tb = b;
  let baseAlpha: number;

  if (!isLight) {
    baseAlpha = selected ? 0.30 : 0.24;
    if (lum > 0.72) {
      baseAlpha = selected ? 0.22 : 0.16;
    } else if (lum < 0.08) {
      baseAlpha = selected ? 0.52 : 0.44;
    }
  } else {
    const isWarmYellow = r > 200 && g > 160 && b < 80;
    if (lum > 0.80 && !isWarmYellow) {
      tr = 148;
      tg = 163;
      tb = 184;
      baseAlpha = selected ? 0.30 : 0.22;
    } else {
      baseAlpha = selected ? 0.28 : 0.20;
      if (isWarmYellow) {
        baseAlpha = selected ? 0.34 : 0.26;
      } else if (lum < 0.08) {
        baseAlpha = selected ? 0.22 : 0.16;
      }
    }
  }

  let alpha: number;
  if (Math.abs(opacity - DEFAULT_CUE_COLOR_OPACITY) < 1e-6) {
    alpha = baseAlpha;
  } else if (opacity < DEFAULT_CUE_COLOR_OPACITY) {
    alpha = baseAlpha * (opacity / DEFAULT_CUE_COLOR_OPACITY);
  } else {
    alpha =
      baseAlpha +
      ((opacity - DEFAULT_CUE_COLOR_OPACITY) / (1 - DEFAULT_CUE_COLOR_OPACITY)) * (1 - baseAlpha);
  }
  alpha = Math.round(Math.max(0, Math.min(1, alpha)) * 1000) / 1000;

  return [tr, tg, tb, alpha];
}

/**
 * Compute a theme- and luminance-calibrated translucent row/tile tint for a cue color,
 * or `null` when the cue has no color (`"none"` / invalid) or opacity is 0.
 */
export function cueRowTintRgba(
  color: string | null | undefined,
  opts?: { isLight?: boolean; selected?: boolean; opacity?: number },
): string | null {
  const parts = resolveRowTintParts(color, opts);
  if (!parts) return null;
  return `rgba(${parts[0]}, ${parts[1]}, ${parts[2]}, ${parts[3]})`;
}

/**
 * Return high-contrast primary/secondary text colors when a cue row tint is
 * opaque enough (`alpha >= 0.5`) that default theme text could lose legibility.
 * Returns `null` when standard theme text tokens should be kept.
 */
export function cueRowTextColors(
  color: string | null | undefined,
  opts?: { isLight?: boolean; selected?: boolean; opacity?: number },
): { primary: string; secondary: string } | null {
  const parts = resolveRowTintParts(color, opts);
  if (!parts) return null;
  const [r, g, b, alpha] = parts;
  if (alpha < 0.5) return null;

  const isLight = opts?.isLight ?? false;
  const base = isLight ? 225 : 18;
  const cr = r * alpha + base * (1 - alpha);
  const cg = g * alpha + base * (1 - alpha);
  const cb = b * alpha + base * (1 - alpha);
  const lum = relativeLuminance(cr, cg, cb);

  if (lum > 0.34) {
    return { primary: "#0f172a", secondary: "#1e293b" };
  }
  return { primary: "#f8fafc", secondary: "#e2e8f0" };
}

function readIsLightTheme(): boolean {
  if (typeof document === "undefined") return false;
  const theme = document.documentElement.getAttribute("data-theme");
  return theme === "light" || theme === "light_gray";
}

/** React hook that tracks whether the active `data-theme` on `<html>` uses a light surface (`"light"` or `"light_gray"`). */
export function useIsLightTheme(): boolean {
  const [isLight, setIsLight] = useState<boolean>(readIsLightTheme);

  useEffect(() => {
    if (typeof document === "undefined") return;
    setIsLight(readIsLightTheme());

    const observer = new MutationObserver(() => {
      setIsLight(readIsLightTheme());
    });
    observer.observe(document.documentElement, {
      attributes: true,
      attributeFilter: ["data-theme"],
    });
    return () => observer.disconnect();
  }, []);

  return isLight;
}
