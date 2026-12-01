// AI-friendly UI SDK (`window.__INKUE_UI_SDK__`):
// Exposes live UI state (`getSnapshot`) and deterministic DOM/store actions
// (`performAction`) to both Playwright/WebView tests and the local MCP server
// (`ui_inspect` / `ui_action`), eliminating slow screenshot/mouse guessing.

import { listen } from "@tauri-apps/api/event";
import { getMcpConfig } from "./commands";
import { useWorkspaceStore } from "../stores/workspaceStore";
import type { CueSummary } from "./types";

export interface UiSdkSnapshot {
  workspace: {
    name: string | null;
    filePath: string | null;
    isModified: boolean;
    activeCueListId: string | null;
    activeCueListName: string | null;
    cueListTabs: Array<{ id: string; name: string; mode: string; isActive: boolean }>;
  };
  transport: {
    playheadCueId: string | null;
    activeCuesCount: number;
    masterVolumeDb: number | null;
    masterReadoutText: string | null;
    showtimeLock: boolean;
  };
  selection: {
    selectedCueIds: string[];
    primaryCueId: string | null;
    primaryCueNumber: string | null;
    primaryCueName: string | null;
    primaryCueState: string | null;
  };
  inspector: {
    isOpen: boolean;
    activeTab: string | null;
    availableTabs: Array<{ id: string; label: string }>;
    clipSummary: {
      startTimeS: string | null;
      endTimeS: string | null;
      playLengthText: string | null;
      clampNoticeText: string | null;
      waveformPlayheadMs: number | null;
      waveformPlayheadS: string | null;
      waveformLenText: string | null;
    };
  };
  controls: Array<{
    testId: string;
    tag: string;
    value?: string;
    text?: string;
    disabled?: boolean;
  }>;
}

export interface UiSdkActionRequest {
  action:
    | "select_cue"
    | "open_inspector_tab"
    | "set_input"
    | "set_master_volume_db"
    | "click"
    | "press_key";
  cue_id?: string;
  cue_number?: string;
  tab?: string;
  test_id?: string;
  value?: string | number;
  volume_db?: number;
  key?: string;
  ctrl?: boolean;
  shift?: boolean;
}

export interface InkueUiSdk {
  version: string;
  getSnapshot: () => UiSdkSnapshot;
  performAction: (req: UiSdkActionRequest) => Promise<UiSdkSnapshot>;
}

declare global {
  interface Window {
    __INKUE_UI_SDK__?: InkueUiSdk;
  }
}

function findCueRecursive(cues: CueSummary[], token: string): CueSummary | null {
  for (const cue of cues) {
    if (cue.id === token || cue.number === token) {
      return cue;
    }
    const children = (cue as CueSummary & { children?: CueSummary[] }).children;
    if (Array.isArray(children)) {
      const found = findCueRecursive(children, token);
      if (found) return found;
    }
  }
  return null;
}

function sleep(ms: number): Promise<void> {
  return new Promise((resolve) => window.setTimeout(resolve, ms));
}

function setReactInputValue(el: HTMLInputElement, value: string): void {
  const prev = el.value;
  const proto = Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, "value");
  if (proto?.set) {
    proto.set.call(el, value);
  } else {
    el.value = value;
  }
  const tracker = (
    el as HTMLInputElement & { _valueTracker?: { setValue: (v: string) => void } }
  )._valueTracker;
  tracker?.setValue(prev);
  el.dispatchEvent(new Event("input", { bubbles: true }));
  el.dispatchEvent(new Event("change", { bubbles: true }));
}

export function getUiSnapshot(): UiSdkSnapshot {
  const store = useWorkspaceStore.getState();
  const activeList = store.cueLists.find((l) => l.id === store.activeCueListId) ?? null;
  const primaryCue = store.selectedCueId
    ? findCueRecursive(store.cues, store.selectedCueId)
    : null;

  const inspectorEl = document.querySelector<HTMLElement>('[data-testid="inspector-panel"]');
  const tabBtns = Array.from(
    document.querySelectorAll<HTMLButtonElement>('[data-testid^="inspector-tab-"]'),
  );
  const startInput = document.querySelector<HTMLInputElement>('[data-testid="clip-start-time-input"]');
  const endInput = document.querySelector<HTMLInputElement>('[data-testid="clip-end-time-input"]');
  const playLenEl = document.querySelector<HTMLElement>('[data-testid="clip-play-length"]');
  const clampEl = document.querySelector<HTMLElement>('[data-testid="clip-clamp-notice"]');
  const wfEl = document.querySelector<HTMLElement>('[data-testid="waveform-viewer"]');
  const wfPlayheadEl = document.querySelector<HTMLElement>('[data-testid="trim-strip-playhead"]');
  const wfLenEl = document.querySelector<HTMLElement>('[data-testid="trim-strip-len"]');

  const faderEl = document.querySelector<HTMLInputElement>('[data-testid="master-fader-slider"]');
  const faderReadoutEl = document.querySelector<HTMLElement>('[data-testid="master-fader-readout"]');
  const showtimeToggle = document.querySelector<HTMLElement>('[data-testid="mcp-showtime-toggle"]');

  const rawPhMs = wfEl?.getAttribute("data-playhead-ms");
  const waveformPlayheadMs = rawPhMs != null && !Number.isNaN(Number(rawPhMs)) ? Number(rawPhMs) : null;
  const rawDb = faderEl?.getAttribute("data-master-db");
  const masterVolumeDb = rawDb != null && !Number.isNaN(Number(rawDb)) ? Number(rawDb) : null;

  const controls = Array.from(document.querySelectorAll<HTMLElement>("[data-testid]")).map((el) => {
    const testId = el.getAttribute("data-testid") ?? "";
    const tag = el.tagName.toLowerCase();
    const entry: UiSdkSnapshot["controls"][number] = { testId, tag };
    if (el instanceof HTMLInputElement || el instanceof HTMLTextAreaElement || el instanceof HTMLSelectElement) {
      entry.value = el.value;
    } else {
      const txt = el.textContent?.trim();
      if (txt) entry.text = txt.slice(0, 120);
    }
    if ("disabled" in el && typeof (el as HTMLButtonElement).disabled === "boolean") {
      entry.disabled = (el as HTMLButtonElement).disabled;
    }
    return entry;
  });

  const activeCuesCount = store.cues.filter(
    (c) => c.state === "running" || c.state === "paused",
  ).length;

  return {
    workspace: {
      name: store.workspaceInfo?.name ?? null,
      filePath: store.workspaceInfo?.file_path ?? null,
      isModified: store.workspaceInfo?.is_modified ?? false,
      activeCueListId: store.activeCueListId,
      activeCueListName: activeList?.name ?? null,
      cueListTabs: store.cueLists.map((l) => ({
        id: l.id,
        name: l.name,
        mode: l.mode,
        isActive: l.id === store.activeCueListId,
      })),
    },
    transport: {
      playheadCueId: store.playheadCueId,
      activeCuesCount,
      masterVolumeDb,
      masterReadoutText: faderReadoutEl?.textContent?.trim() ?? null,
      showtimeLock: showtimeToggle?.getAttribute("data-showtime-lock") === "true",
    },
    selection: {
      selectedCueIds: store.selectedCueIds,
      primaryCueId: store.selectedCueId,
      primaryCueNumber: primaryCue?.number ?? null,
      primaryCueName: primaryCue?.name ?? null,
      primaryCueState: primaryCue?.state ?? null,
    },
    inspector: {
      isOpen: Boolean(inspectorEl),
      activeTab: inspectorEl?.getAttribute("data-active-tab") ?? null,
      availableTabs: tabBtns.map((b) => ({
        id: (b.getAttribute("data-testid") ?? "").replace(/^inspector-tab-/, ""),
        label: b.textContent?.trim() ?? "",
      })),
      clipSummary: {
        startTimeS: startInput?.value ?? null,
        endTimeS: endInput?.value ?? null,
        playLengthText: playLenEl?.textContent?.trim() ?? null,
        clampNoticeText: clampEl?.textContent?.trim() ?? null,
        waveformPlayheadMs,
        waveformPlayheadS: wfPlayheadEl?.textContent?.trim() ?? null,
        waveformLenText: wfLenEl?.textContent?.trim() ?? null,
      },
    },
    controls,
  };
}

export async function performUiAction(req: UiSdkActionRequest): Promise<UiSdkSnapshot> {
  switch (req.action) {
    case "select_cue": {
      const token = (req.cue_id ?? req.cue_number ?? "").trim();
      if (!token) throw new Error("select_cue requires cue_id or cue_number");
      const store = useWorkspaceStore.getState();
      const target = findCueRecursive(store.cues, token);
      if (!target) throw new Error(`Cue '${token}' not found in active cue list UI`);
      store.setSelectedCueIds([target.id]);
      store.setSelectedCueId(target.id);
      window.dispatchEvent(
        new CustomEvent("inkue:ui-sdk-cmd", { detail: { command: "open_inspector" } }),
      );
      await sleep(100);
      return getUiSnapshot();
    }
    case "open_inspector_tab": {
      const tab = (req.tab ?? "").trim();
      if (!tab) throw new Error("open_inspector_tab requires tab");
      window.dispatchEvent(
        new CustomEvent("inkue:ui-sdk-cmd", { detail: { command: "open_inspector" } }),
      );
      window.dispatchEvent(
        new CustomEvent("inkue:ui-sdk-cmd", { detail: { command: "open_inspector_tab", tab } }),
      );
      await sleep(60);
      return getUiSnapshot();
    }
    case "set_input": {
      const testId = (req.test_id ?? "").trim();
      if (!testId) throw new Error("set_input requires test_id");
      const el = document.querySelector<HTMLInputElement>(`[data-testid="${testId}"]`);
      if (!el) {
        const store = useWorkspaceStore.getState();
        const inspectorOpen = Boolean(document.querySelector('[data-testid="inspector-panel"]'));
        if (!store.selectedCueId || !inspectorOpen) {
          throw new Error(
            `No cue is currently selected (Inspector is closed) — call select_cue before setting '${testId}'`,
          );
        }
        throw new Error(`Input [data-testid="${testId}"] not found in DOM`);
      }
      el.focus();
      el.dispatchEvent(new FocusEvent("focusin", { bubbles: true }));
      setReactInputValue(el, req.value == null ? "" : String(req.value));
      await sleep(30);
      el.dispatchEvent(new KeyboardEvent("keydown", { key: "Enter", bubbles: true }));
      el.blur();
      el.dispatchEvent(new FocusEvent("focusout", { bubbles: true }));
      await sleep(150);
      return getUiSnapshot();
    }
    case "set_master_volume_db": {
      if (typeof req.volume_db !== "number") {
        throw new Error("set_master_volume_db requires numeric volume_db");
      }
      window.dispatchEvent(
        new CustomEvent("inkue:ui-sdk-cmd", {
          detail: { command: "set_master_volume_db", volume_db: req.volume_db },
        }),
      );
      await sleep(60);
      return getUiSnapshot();
    }
    case "click": {
      const testId = (req.test_id ?? "").trim();
      if (!testId) throw new Error("click requires test_id");
      const el = document.querySelector<HTMLElement>(`[data-testid="${testId}"]`);
      if (!el) throw new Error(`Element [data-testid="${testId}"] not found in DOM`);
      el.click();
      await sleep(80);
      return getUiSnapshot();
    }
    case "press_key": {
      const key = req.key ?? "";
      if (!key) throw new Error("press_key requires key");
      const target = document.activeElement ?? window;
      target.dispatchEvent(
        new KeyboardEvent("keydown", {
          key,
          ctrlKey: Boolean(req.ctrl),
          shiftKey: Boolean(req.shift),
          bubbles: true,
        }),
      );
      await sleep(80);
      return getUiSnapshot();
    }
    default:
      throw new Error(`Unknown ui_action: ${String((req as { action?: unknown }).action)}`);
  }
}

export function initUiSdk(): () => void {
  const sdk: InkueUiSdk = {
    version: "1.0.0",
    getSnapshot: getUiSnapshot,
    performAction: performUiAction,
  };
  window.__INKUE_UI_SDK__ = sdk;

  let mcpPort = 19520;
  let disposed = false;
  let unlistenFn: (() => void) | null = null;

  const isTauri = typeof window !== "undefined" && "__TAURI_INTERNALS__" in window;
  if (isTauri) {
    void getMcpConfig()
      .then((cfg) => {
        if (!disposed && cfg?.port) mcpPort = cfg.port;
      })
      .catch(() => {});

    void listen<{ request_id: string; kind: "inspect" | "action"; params?: UiSdkActionRequest }>(
      "ui-sdk-request",
      async (event) => {
        const { request_id, kind, params } = event.payload;
        try {
          const result =
            kind === "inspect"
              ? getUiSnapshot()
              : await performUiAction(params ?? ({} as UiSdkActionRequest));
          await fetch(`http://127.0.0.1:${mcpPort}/api/ui-callback`, {
            method: "POST",
            headers: { "Content-Type": "application/json" },
            body: JSON.stringify({ request_id, ok: true, result }),
          });
        } catch (err) {
          await fetch(`http://127.0.0.1:${mcpPort}/api/ui-callback`, {
            method: "POST",
            headers: { "Content-Type": "application/json" },
            body: JSON.stringify({
              request_id,
              ok: false,
              error: err instanceof Error ? err.message : String(err),
            }),
          }).catch(() => {});
        }
      },
    )
      .then((fn) => {
        if (disposed) {
          fn();
        } else {
          unlistenFn = fn;
        }
      })
      .catch(() => {});
  }

  return () => {
    disposed = true;
    unlistenFn?.();
  };
}
