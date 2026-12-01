import { useCallback, useEffect, useMemo, useState } from "react";
import { listen } from "@tauri-apps/api/event";
import type { AudioCueData, DeviceInfo, VideoCueData } from "../../lib/types";
import { expandOutputPatchTargets, summarizeSelectionPatch } from "../../lib/batchEdit";
import {
  assignCueOutputRoute,
  assignCuesOutputRoute,
  getNormalizeDb,
  listOutputDevices,
  setLiveLevel,
} from "../../lib/commands";
import { useWorkspaceStore } from "../../stores/workspaceStore";
import { Field, NumberInput, inputStyle } from "./Field";
import { Select } from "../common/Select";
import { LevelMatrixGrid } from "./LevelMatrixGrid";

const MIXED_PATCH_VALUE = "__mixed__";

const CHANNEL_PRESETS: { value: string; label: string; channels: number[] }[] = [
  { value: "0,1", label: "Ch 1–2 (Stereo)", channels: [0, 1] },
  { value: "2,3", label: "Ch 3–4 (Stereo)", channels: [2, 3] },
  { value: "4,5", label: "Ch 5–6 (Stereo)", channels: [4, 5] },
  { value: "6,7", label: "Ch 7–8 (Stereo)", channels: [6, 7] },
  { value: "0", label: "Ch 1 (Mono)", channels: [0] },
  { value: "1", label: "Ch 2 (Mono)", channels: [1] },
  { value: "2", label: "Ch 3 (Mono)", channels: [2] },
  { value: "3", label: "Ch 4 (Mono)", channels: [3] },
];

export function LevelsTab({
  cue,
  isAudio,
  onSave,
  onRouteAssigned,
}: {
  cue: AudioCueData | VideoCueData;
  isAudio: boolean;
  onSave: (p: Partial<AudioCueData | VideoCueData>) => void;
  onRouteAssigned?: (patchId: string) => void;
}) {
  const [volumeDb, setVolumeDb] = useState(cue.volume_db);
  const [pan, setPan] = useState(isAudio ? (cue as AudioCueData).pan : 0);
  const [normalizing, setNormalizing] = useState(false);
  const [normalizeError, setNormalizeError] = useState<string | null>(null);
  const [devices, setDevices] = useState<DeviceInfo[]>([]);

  const patches = useWorkspaceStore((s) => s.outputPatches);
  const defaultPatchId = useWorkspaceStore((s) => s.defaultOutputPatchId);
  const refreshOutputPatches = useWorkspaceStore((s) => s.refreshOutputPatches);
  const cues = useWorkspaceStore((s) => s.cues);
  const selectedCueIds = useWorkspaceStore((s) => s.selectedCueIds);

  const patchTargets = useMemo(
    () => (selectedCueIds.length > 1 ? expandOutputPatchTargets(selectedCueIds, cues) : []),
    [selectedCueIds, cues],
  );
  const patchSummary = useMemo(
    () => summarizeSelectionPatch(patchTargets, defaultPatchId),
    [patchTargets, defaultPatchId],
  );
  const isMultiPatch = selectedCueIds.length > 1 && patchTargets.length > 1;

  const reloadDevices = useCallback(() => {
    listOutputDevices()
      .then(setDevices)
      .catch(console.error);
  }, []);

  useEffect(() => {
    if (useWorkspaceStore.getState().outputPatches.length === 0) {
      void refreshOutputPatches();
    }
    reloadDevices();
    const unlistenDevice = listen("device-changed", reloadDevices);
    return () => {
      void unlistenDevice.then((unlisten) => unlisten());
    };
  }, [reloadDevices, refreshOutputPatches]);

  // The patch the cue actually plays through: its own, or the workspace
  // default when it has none. Resolving only `output_patch_id` left every
  // cue on "Default patch" showing a two-column matrix regardless of how many
  // outputs the patch really has.
  const activePatch = patches.find((p) => p.id === (cue.output_patch_id ?? defaultPatchId));

  // Build the device options list: include all enumerated physical devices plus
  // virtual bus routes so multi-output pre-patching works on any host.
  const deviceOptions = useMemo(() => {
    const opts: { id: string; label: string }[] = [
      { id: "", label: "System Default Output" },
    ];
    const seen = new Set<string>([""]);
    for (const d of devices) {
      if (!seen.has(d.id)) {
        seen.add(d.id);
        opts.push({
          id: d.id,
          label: `${d.name} (${d.channels}ch)`,
        });
      }
    }
    const virtualBuses = [
      { id: "virtual-aux-a", label: "Aux Bus A (USB / Secondary Out)" },
      { id: "virtual-aux-b", label: "Aux Bus B (Stage Monitor Out)" },
      { id: "virtual-aux-c", label: "Aux Bus C (Booth / Cue Out)" },
    ];
    for (const vb of virtualBuses) {
      if (!seen.has(vb.id)) {
        seen.add(vb.id);
        opts.push(vb);
      }
    }
    if (activePatch?.device_id && !seen.has(activePatch.device_id)) {
      seen.add(activePatch.device_id);
      opts.push({
        id: activePatch.device_id,
        label: activePatch.device_id,
      });
    }
    return opts;
  }, [devices, activePatch?.device_id]);

  const currentDeviceId = activePatch?.device_id ?? "";
  const currentChannelsKey =
    activePatch && activePatch.channels.length > 0
      ? activePatch.channels.join(",")
      : "0,1";

  const channelOptions = useMemo(() => {
    const opts = [...CHANNEL_PRESETS];
    if (!opts.some((o) => o.value === currentChannelsKey)) {
      const chs = currentChannelsKey
        .split(",")
        .map((s) => parseInt(s, 10))
        .filter((n) => !Number.isNaN(n));
      opts.push({
        value: currentChannelsKey,
        label: `Ch ${chs.map((c) => c + 1).join(",")}`,
        channels: chs,
      });
    }
    return opts;
  }, [currentChannelsKey]);

  const handleRouteChange = useCallback(
    async (nextDeviceId: string, nextChannelsKey: string) => {
      const preset = channelOptions.find((o) => o.value === nextChannelsKey);
      const channels = preset ? preset.channels : [0, 1];
      const devOpt = deviceOptions.find((d) => d.id === nextDeviceId);
      try {
        let patchId: string;
        if (selectedCueIds.length > 1 && patchTargets.length > 0) {
          patchId = await assignCuesOutputRoute(
            patchTargets.map((c) => c.id),
            nextDeviceId,
            channels,
            devOpt?.label,
          );
        } else {
          patchId = await assignCueOutputRoute(
            cue.id,
            nextDeviceId,
            channels,
            devOpt?.label,
          );
        }
        await refreshOutputPatches();
        if (onRouteAssigned) {
          onRouteAssigned(patchId);
        } else {
          await useWorkspaceStore.getState().refreshCues();
        }
      } catch (e) {
        console.error(e);
      }
    },
    [
      channelOptions,
      deviceOptions,
      cue.id,
      selectedCueIds.length,
      patchTargets,
      refreshOutputPatches,
      onRouteAssigned,
    ],
  );

  // Sync when the selected cue changes or after an external save
  useEffect(() => {
    setVolumeDb(cue.volume_db);
    if (isAudio) setPan((cue as AudioCueData).pan);
    setNormalizeError(null);
  }, [cue.id, cue.volume_db, isAudio, (cue as AudioCueData).pan]);

  // While dragging, the value goes straight to the engine so a playing cue
  // follows the slider. Persisting through onSave on every step would
  // re-serialise the cue and push an undo snapshot per pixel moved.
  const previewLevels = useCallback(
    (v: number, p: number) => { void setLiveLevel(cue.id, v, p).catch(console.error); },
    [cue.id]
  );
  const commitVolume = useCallback(
    (v: number) => onSave({ volume_db: v }),
    [onSave]
  );
  const commitPan = useCallback(
    (v: number) => onSave({ pan: v } as Partial<AudioCueData>),
    [onSave]
  );

  const handleNormalize = useCallback(async () => {
    setNormalizing(true);
    setNormalizeError(null);
    try {
      const db = await getNormalizeDb(cue.id);
      const rounded = Math.round(db * 10) / 10;
      setVolumeDb(rounded);
      commitVolume(rounded);
    } catch (e) {
      setNormalizeError(String(e));
    } finally {
      setNormalizing(false);
    }
  }, [cue.id, commitVolume]);

  return (
    <>
      {isMultiPatch && (
        <div
          data-testid="levels-multi-patch-hint"
          style={{
            fontSize: 11,
            color: "var(--wc-accent)",
            background: "var(--wc-bg-surface)",
            border: "1px solid var(--wc-border)",
            borderRadius: 4,
            padding: "4px 8px",
            marginBottom: 8,
          }}
        >
          Output Patch &amp; Route applies to {patchTargets.length} cues
        </div>
      )}

      <Field label="Output Patch">
        <Select
          style={{ ...inputStyle, cursor: "pointer" }}
          value={isMultiPatch && patchSummary.kind === "mixed" ? MIXED_PATCH_VALUE : (cue.output_patch_id ?? "")}
          onChange={(e) => {
            if (e.target.value === MIXED_PATCH_VALUE) return;
            onSave({ output_patch_id: e.target.value || null });
          }}
        >
          {isMultiPatch && patchSummary.kind === "mixed" && (
            <option value={MIXED_PATCH_VALUE} disabled>Mixed ({patchTargets.length} cues)</option>
          )}
          <option value="">Default patch</option>
          {patches.map((p) => (
            <option key={p.id} value={p.id}>{p.name}</option>
          ))}
          {cue.output_patch_id && !patches.some((p) => p.id === cue.output_patch_id) && (
            <option value={cue.output_patch_id}>(deleted patch — using default)</option>
          )}
        </Select>
      </Field>

      <Field label="Output Device">
        <Select
          style={{ ...inputStyle, cursor: "pointer" }}
          value={currentDeviceId}
          onChange={(e) => void handleRouteChange(e.target.value, currentChannelsKey)}
        >
          {deviceOptions.map((d) => (
            <option key={d.id} value={d.id}>
              {d.label}
            </option>
          ))}
        </Select>
      </Field>

      <Field label="Output Channels">
        <Select
          style={{ ...inputStyle, cursor: "pointer" }}
          value={currentChannelsKey}
          onChange={(e) => void handleRouteChange(currentDeviceId, e.target.value)}
        >
          {channelOptions.map((c) => (
            <option key={c.value} value={c.value}>
              {c.label}
            </option>
          ))}
        </Select>
      </Field>

      <Field label="Volume (dB)">
        <div style={{ display: "flex", gap: 8, alignItems: "center" }}>
          <input
            style={{ ...inputStyle, flex: 1, padding: "2px 4px" }}
            type="range"
            min="-60"
            max="12"
            step="0.5"
            value={volumeDb}
            onChange={(e) => {
              const v = parseFloat(e.target.value);
              setVolumeDb(v);
              previewLevels(v, pan);
            }}
            onMouseUp={() => commitVolume(volumeDb)}
          />
          <NumberInput
            width={60}
            step={0.5}
            min={-60}
            max={12}
            value={Math.round(volumeDb * 10) / 10}
            onCommit={(v) => { setVolumeDb(v); previewLevels(v, pan); commitVolume(v); }}
          />
        </div>
      </Field>

      {isAudio && (
        <Field label="">
          <div style={{ display: "flex", flexDirection: "column", gap: 4 }}>
            <button
              onClick={() => void handleNormalize()}
              disabled={normalizing}
              style={{
                background: normalizing ? "var(--wc-bg-surface)" : "var(--wc-bg-app)",
                border: "1px solid var(--wc-border-strong)",
                borderRadius: 4,
                color: normalizing ? "var(--wc-text-faint)" : "var(--wc-text-secondary)",
                cursor: normalizing ? "default" : "pointer",
                fontSize: 12,
                padding: "4px 10px",
                textAlign: "center",
              }}
              onMouseEnter={(e) => {
                if (!normalizing)
                  (e.currentTarget as HTMLButtonElement).style.color = "var(--wc-text)";
              }}
              onMouseLeave={(e) => {
                if (!normalizing)
                  (e.currentTarget as HTMLButtonElement).style.color = "var(--wc-text-secondary)";
              }}
            >
              {normalizing ? "Analyzing…" : "Normalize to 0 dBFS"}
            </button>
            {normalizeError && (
              <span style={{ fontSize: 11, color: "#f87171" }}>{normalizeError}</span>
            )}
          </div>
        </Field>
      )}
      {isAudio && (
        <Field label="Pan">
          <div style={{ display: "flex", gap: 8, alignItems: "center" }}>
            <span style={{ color: "var(--wc-text-secondary)", fontSize: 11, flexShrink: 0 }}>L</span>
            <input
              style={{ ...inputStyle, flex: 1, padding: "2px 4px" }}
              type="range"
              min="-1"
              max="1"
              step="0.05"
              value={pan}
              onChange={(e) => {
                const p = parseFloat(e.target.value);
                setPan(p);
                previewLevels(volumeDb, p);
              }}
              onMouseUp={() => commitPan(pan)}
            />
            <span style={{ color: "var(--wc-text-secondary)", fontSize: 11, flexShrink: 0 }}>R</span>
            <NumberInput
              width={60}
              step={0.05}
              min={-1}
              max={1}
              value={Math.round(pan * 100) / 100}
              onCommit={(v) => { setPan(v); previewLevels(volumeDb, v); commitPan(v); }}
            />
          </div>
        </Field>
      )}

      <LevelMatrixGrid
        cueId={cue.id}
        matrix={cue.level_matrix ?? null}
        patchName={activePatch?.name ?? "Default patch"}
        deviceChannels={activePatch?.channels ?? []}
        onSave={(m) => onSave({ level_matrix: m } as Partial<AudioCueData>)}
      />
    </>
  );
}
