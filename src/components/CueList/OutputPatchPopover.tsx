// Lightweight anchored popover for 1-click Output Patch switching on a single
// cue, a multi-cue selection, or a Group cue's routable descendants.

import { useEffect, useLayoutEffect, useRef, useState } from "react";
import { createPortal } from "react-dom";
import type { SelectionPatchSummary } from "../../lib/batchEdit";
import type { OutputPatch } from "../../lib/types";
import { CtxItem, CtxSeparator, menuPanelStyle } from "./ContextMenuParts";

export interface OutputPatchPopoverProps {
  anchorRect: DOMRect;
  patches: OutputPatch[];
  defaultPatchId: string | null;
  summary: SelectionPatchSummary;
  /** Scope heading, e.g. "Output Patch" or "Output Patch — 5 audio cues". */
  headerLabel: string;
  onSelect: (patchId: string | null) => void;
  onClose: () => void;
}

const VIEWPORT_MARGIN = 8;
const ANCHOR_GAP = 4;
const POPOVER_MAX_HEIGHT = 360;

/** Format zero-based patch channel indices as a compact 1-based badge (e.g. "Ch 1–2"). */
export function formatChannelsBadge(channels: number[] | undefined): string | undefined {
  if (!channels || channels.length === 0) return undefined;
  if (channels.length === 1) return `Ch ${channels[0] + 1}`;
  let contiguous = true;
  for (let i = 1; i < channels.length; i++) {
    if (channels[i] !== channels[i - 1] + 1) {
      contiguous = false;
      break;
    }
  }
  if (contiguous) {
    return `Ch ${channels[0] + 1}–${channels[channels.length - 1] + 1}`;
  }
  return `Ch ${channels.map((c) => c + 1).join(",")}`;
}

export function OutputPatchPopover({
  anchorRect,
  patches,
  defaultPatchId,
  summary,
  headerLabel,
  onSelect,
  onClose,
}: OutputPatchPopoverProps) {
  const panelRef = useRef<HTMLDivElement>(null);
  const [pos, setPos] = useState<{ left: number; top: number } | null>(null);

  useLayoutEffect(() => {
    const el = panelRef.current;
    if (!el) return;
    const { width, height } = el.getBoundingClientRect();
    const vw = window.innerWidth;
    const vh = window.innerHeight;

    const fitsBelow = anchorRect.bottom + ANCHOR_GAP + height <= vh - VIEWPORT_MARGIN;
    const rawTop = fitsBelow
      ? anchorRect.bottom + ANCHOR_GAP
      : anchorRect.top - height - ANCHOR_GAP;
    const top = Math.max(VIEWPORT_MARGIN, Math.min(rawTop, vh - height - VIEWPORT_MARGIN));
    const left = Math.max(VIEWPORT_MARGIN, Math.min(anchorRect.left, vw - width - VIEWPORT_MARGIN));
    setPos({ left, top });
  }, [anchorRect, patches.length]);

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

  const defaultPatch = defaultPatchId ? patches.find((p) => p.id === defaultPatchId) : undefined;
  const defaultLabel = defaultPatch ? `Default (${defaultPatch.name})` : "Default";
  const defaultHint = formatChannelsBadge(defaultPatch?.channels);

  const pick = (patchId: string | null) => {
    onSelect(patchId);
    onClose();
  };

  const content = (
    <>
      <div
        style={{ position: "fixed", inset: 0, zIndex: 9998 }}
        onMouseDown={(e) => {
          e.stopPropagation();
          onClose();
        }}
        onClick={(e) => e.stopPropagation()}
        onContextMenu={(e) => {
          e.preventDefault();
          e.stopPropagation();
          onClose();
        }}
      />
      <div
        ref={panelRef}
        role="menu"
        aria-label={headerLabel}
        style={{
          ...menuPanelStyle,
          position: "fixed",
          left: pos?.left ?? anchorRect.left,
          top: pos?.top ?? anchorRect.bottom + ANCHOR_GAP,
          visibility: pos ? "visible" : "hidden",
          zIndex: 9999,
          minWidth: 220,
          maxWidth: 340,
          maxHeight: POPOVER_MAX_HEIGHT,
          overflowY: "auto",
        }}
        onMouseDown={(e) => e.stopPropagation()}
        onClick={(e) => e.stopPropagation()}
      >
        <div
          style={{
            display: "flex",
            alignItems: "center",
            justifyContent: "space-between",
            gap: 8,
            padding: "4px 12px 6px",
          }}
        >
          <span
            style={{
              fontSize: 10,
              color: "var(--wc-text-muted)",
              textTransform: "uppercase",
              letterSpacing: "0.05em",
              overflow: "hidden",
              textOverflow: "ellipsis",
              whiteSpace: "nowrap",
            }}
          >
            {headerLabel}
          </span>
          {summary.kind === "mixed" && (
            <span
              style={{
                fontSize: 10,
                fontWeight: 600,
                color: "var(--wc-accent)",
                background: "var(--wc-accent-dim)",
                borderRadius: 3,
                padding: "1px 5px",
                flexShrink: 0,
              }}
            >
              Mixed
            </span>
          )}
        </div>

        <CtxItem
          label={defaultLabel}
          hint={defaultHint}
          checked={summary.kind === "uniform" && summary.patchId === null}
          onClick={() => pick(null)}
        />

        {patches.length > 0 && <CtxSeparator />}

        {patches.map((patch) => (
          <CtxItem
            key={patch.id}
            label={patch.name}
            hint={formatChannelsBadge(patch.channels)}
            checked={summary.kind === "uniform" && summary.patchId === patch.id}
            onClick={() => pick(patch.id)}
          />
        ))}
      </div>
    </>
  );

  if (typeof document === "undefined") return content;
  return createPortal(content, document.body);
}
