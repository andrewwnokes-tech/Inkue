import { useEffect, useRef, useState } from "react";
import { NAMED_CUE_COLORS, resolveCueColorHex } from "../../lib/cueColors";
import type { CueColor } from "../../lib/types";

export const COLOR_OPTIONS: { value: CueColor; hex: string; label: string }[] = NAMED_CUE_COLORS;

const CUSTOM_RAINBOW_BG =
  "conic-gradient(from 0deg, #ef4444, #f97316, #eab308, #22c55e, #06b6d4, #3b82f6, #a855f7, #ec4899, #ef4444)";

export function ColorPicker({
  value,
  defaultColor,
  onChange,
}: {
  value: CueColor;
  defaultColor?: CueColor;
  onChange: (c: CueColor) => void;
}) {
  const isPreset = NAMED_CUE_COLORS.some((c) => c.value === value);
  const resolvedHex = resolveCueColorHex(value);
  const isCustom = !isPreset && resolvedHex !== null;

  const [draftHex, setDraftHex] = useState<string>(() => resolvedHex ?? "#3b82f6");
  const [draggingCustom, setDraggingCustom] = useState(false);

  const timerRef = useRef<number | null>(null);
  const pendingHexRef = useRef<string | null>(null);
  const lastCommittedRef = useRef<string | null>(null);
  const onChangeRef = useRef(onChange);
  onChangeRef.current = onChange;

  function clearPendingTimer() {
    if (timerRef.current !== null) {
      window.clearTimeout(timerRef.current);
      timerRef.current = null;
    }
    pendingHexRef.current = null;
  }

  function commitHex(hex: string) {
    clearPendingTimer();
    lastCommittedRef.current = hex;
    onChangeRef.current(hex as CueColor);
  }

  useEffect(() => {
    // Sync draft when external value changes (e.g., selecting another cue or clicking a preset),
    // without clobbering an active drag that just committed this same hex.
    if (lastCommittedRef.current === value) {
      lastCommittedRef.current = null;
      return;
    }
    clearPendingTimer();
    setDraggingCustom(false);
    if (resolvedHex) {
      setDraftHex(resolvedHex);
    }
  }, [value, resolvedHex]);

  useEffect(() => () => clearPendingTimer(), []);

  function handleCustomChange(nextRaw: string) {
    const nextHex = nextRaw.toLowerCase();
    setDraftHex(nextHex);
    setDraggingCustom(true);
    if (timerRef.current !== null) {
      window.clearTimeout(timerRef.current);
    }
    pendingHexRef.current = nextHex;
    timerRef.current = window.setTimeout(() => {
      if (pendingHexRef.current) {
        commitHex(pendingHexRef.current);
      }
    }, 180);
  }

  function handleCustomBlur() {
    setDraggingCustom(false);
    if (pendingHexRef.current) {
      commitHex(pendingHexRef.current);
    }
  }

  const customActive = isCustom || draggingCustom;
  const customSwatchBg = customActive ? draftHex : CUSTOM_RAINBOW_BG;

  return (
    <div style={{ display: "flex", gap: 5, flexWrap: "wrap", alignItems: "center" }}>
      {COLOR_OPTIONS.map(({ value: v, hex, label }) => {
        const selected = v === value;
        const isNone = v === "none";
        return (
          <button
            key={v}
            type="button"
            title={isNone ? "No color" : label}
            aria-label={isNone ? "No color" : label}
            onClick={() => {
              clearPendingTimer();
              setDraggingCustom(false);
              onChange(v);
            }}
            style={{
              width: 20,
              height: 20,
              borderRadius: 4,
              border: selected ? "2px solid var(--wc-text-bright)" : "2px solid var(--wc-text-faint)",
              background: hex === "transparent" ? "var(--wc-bg-surface)" : hex,
              cursor: "pointer",
              padding: 0,
              flexShrink: 0,
              outline: selected ? "1px solid var(--wc-text-secondary)" : "none",
              outlineOffset: 1,
              display: "flex",
              alignItems: "center",
              justifyContent: "center",
              position: "relative",
              overflow: "hidden",
            }}
          >
            {isNone && (
              <svg
                viewBox="0 0 20 20"
                width="100%"
                height="100%"
                aria-hidden="true"
                style={{ display: "block" }}
              >
                <line
                  x1="3"
                  y1="17"
                  x2="17"
                  y2="3"
                  stroke="var(--wc-text-muted)"
                  strokeWidth="1.75"
                  strokeLinecap="round"
                />
              </svg>
            )}
          </button>
        );
      })}

      {/* Custom hex color swatch */}
      <label
        title={isCustom ? `Custom color (${resolvedHex})` : "Custom color…"}
        style={{
          position: "relative",
          width: 20,
          height: 20,
          borderRadius: 4,
          border: customActive ? "2px solid var(--wc-text-bright)" : "2px solid var(--wc-text-faint)",
          background: customSwatchBg,
          cursor: "pointer",
          flexShrink: 0,
          outline: customActive ? "1px solid var(--wc-text-secondary)" : "none",
          outlineOffset: 1,
          display: "inline-block",
          overflow: "hidden",
        }}
      >
        <input
          type="color"
          aria-label="Custom color"
          value={draftHex}
          onChange={(e) => handleCustomChange(e.target.value)}
          onBlur={handleCustomBlur}
          style={{
            position: "absolute",
            inset: 0,
            width: "100%",
            height: "100%",
            opacity: 0,
            cursor: "pointer",
            padding: 0,
            border: "none",
          }}
        />
      </label>

      {defaultColor !== undefined && value !== defaultColor && (
        <button
          type="button"
          title={`Reset to default (${defaultColor})`}
          onClick={() => {
            clearPendingTimer();
            setDraggingCustom(false);
            onChange(defaultColor);
          }}
          style={{
            height: 20,
            padding: "0 6px",
            borderRadius: 4,
            border: "1px solid var(--wc-border-strong)",
            background: "var(--wc-bg-hover)",
            color: "var(--wc-text-secondary)",
            fontSize: 10,
            cursor: "pointer",
            lineHeight: 1,
            flexShrink: 0,
          }}
        >
          Reset
        </button>
      )}
    </div>
  );
}
