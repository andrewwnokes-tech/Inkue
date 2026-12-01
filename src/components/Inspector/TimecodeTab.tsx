// Inspector tab for Timecode cues.

import { useEffect, useMemo, useState } from "react";
import type { TimecodeCueData, TcRate } from "../../lib/types";
import { expandOutputPatchTargets, summarizeSelectionPatch } from "../../lib/batchEdit";
import { listMidiOutputPorts } from "../../lib/commands";
import { useWorkspaceStore } from "../../stores/workspaceStore";
import { Select } from "../common/Select";

const MIXED_PATCH_VALUE = "__mixed__";

interface Props {
  cue: TimecodeCueData;
  onSave: (partial: Partial<TimecodeCueData>) => void;
}

const inputStyle: React.CSSProperties = {
  background: "var(--wc-bg-app)",
  border: "1px solid var(--wc-border-strong)",
  borderRadius: 4,
  color: "var(--wc-text)",
  fontSize: 12,
  padding: "3px 6px",
};

const selectStyle: React.CSSProperties = { ...inputStyle, cursor: "pointer", width: "100%" };
const labelStyle: React.CSSProperties = { fontSize: 10, color: "var(--wc-text-muted)", marginBottom: 2 };
const fieldStyle: React.CSSProperties = { marginBottom: 12 };

const TC_RATES: TcRate[] = ["24", "25", "29.97", "29.97df", "30"];
const TC_RATE_LABELS: Record<TcRate, string> = {
  "24": "24 fps",
  "25": "25 fps (PAL)",
  "29.97": "29.97 fps",
  "29.97df": "29.97df (NTSC DF)",
  "30": "30 fps",
};

export function TimecodeTab({ cue, onSave }: Props) {
  const [midiPorts, setMidiPorts] = useState<string[]>([]);
  const outputPatches = useWorkspaceStore((s) => s.outputPatches);
  const defaultOutputPatchId = useWorkspaceStore((s) => s.defaultOutputPatchId);
  const refreshOutputPatches = useWorkspaceStore((s) => s.refreshOutputPatches);
  const cues = useWorkspaceStore((s) => s.cues);
  const selectedCueIds = useWorkspaceStore((s) => s.selectedCueIds);

  const patchTargets = useMemo(
    () => (selectedCueIds.length > 1 ? expandOutputPatchTargets(selectedCueIds, cues) : []),
    [selectedCueIds, cues],
  );
  const patchSummary = useMemo(
    () => summarizeSelectionPatch(patchTargets, defaultOutputPatchId),
    [patchTargets, defaultOutputPatchId],
  );
  const isMultiPatch = selectedCueIds.length > 1 && patchTargets.length > 1;

  useEffect(() => {
    listMidiOutputPorts().then(setMidiPorts).catch(console.error);
    if (useWorkspaceStore.getState().outputPatches.length === 0) {
      void refreshOutputPatches();
    }
  }, [refreshOutputPatches]);

  const isMtc = cue.tc_type === "mtc";

  const formatPos = (p: typeof cue.start_frame | null | undefined) =>
    p ? `${String(p.h).padStart(2,"0")}:${String(p.m).padStart(2,"0")}:${String(p.s).padStart(2,"0")}${cue.rate.endsWith("df") ? ";" : ":"}${String(p.f).padStart(2,"0")}` : "";

  return (
    <div>
      {/* TC Output Type */}
      <div style={fieldStyle}>
        <div style={labelStyle}>Output Type</div>
        <Select
          style={selectStyle}
          value={cue.tc_type}
          onChange={(e) => onSave({ tc_type: e.target.value as "mtc" | "ltc" })}
        >
          <option value="mtc">MTC (MIDI Timecode)</option>
          <option value="ltc">LTC (Linear Audio)</option>
        </Select>
      </div>

      {/* Frame Rate */}
      <div style={fieldStyle}>
        <div style={labelStyle}>Frame Rate</div>
        <Select
          style={selectStyle}
          value={cue.rate}
          onChange={(e) => onSave({ rate: e.target.value as TcRate })}
        >
          {TC_RATES.map((r) => (
            <option key={r} value={r}>{TC_RATE_LABELS[r]}</option>
          ))}
        </Select>
      </div>

      {/* MIDI Port (MTC) */}
      {isMtc && (
        <div style={fieldStyle}>
          <div style={labelStyle}>MIDI Output Port</div>
          <Select
            style={selectStyle}
            value={cue.midi_port ?? ""}
            onChange={(e) => onSave({ midi_port: e.target.value || null })}
          >
            <option value="">— first available —</option>
            {midiPorts.map((p) => (
              <option key={p} value={p}>{p}</option>
            ))}
            {cue.midi_port && !midiPorts.includes(cue.midi_port) && (
              <option value={cue.midi_port}>{cue.midi_port} (not found)</option>
            )}
          </Select>
          {midiPorts.length === 0 && (
            <div style={{ marginTop: 4, fontSize: 11, color: "var(--wc-text-muted)" }}>
              No MIDI output ports detected.
            </div>
          )}
        </div>
      )}

      {/* LTC Output Patch */}
      {!isMtc && (
        <div style={fieldStyle}>
          <div style={{ ...labelStyle, display: "flex", alignItems: "center", justifyContent: "space-between", gap: 6 }}>
            <span>Output Patch (LTC audio line)</span>
            {isMultiPatch && (
              <span style={{ color: "var(--wc-accent)", fontWeight: 500 }}>
                (applies to {patchTargets.length} cues)
              </span>
            )}
          </div>
          <Select
            style={selectStyle}
            value={isMultiPatch && patchSummary.kind === "mixed" ? MIXED_PATCH_VALUE : (cue.output_patch_id ?? "")}
            onChange={(e) => {
              if (e.target.value === MIXED_PATCH_VALUE) return;
              onSave({ output_patch_id: e.target.value || null });
            }}
          >
            {isMultiPatch && patchSummary.kind === "mixed" && (
              <option value={MIXED_PATCH_VALUE} disabled>Mixed ({patchTargets.length} cues)</option>
            )}
            <option value="">— default —</option>
            {outputPatches.map((p) => (
              <option key={p.id} value={p.id}>{p.name}</option>
            ))}
          </Select>
          <div style={{ marginTop: 4, fontSize: 11, color: "var(--wc-text-muted)" }}>
            LTC audio is generated on the chosen Output Patch's channels.
          </div>
        </div>
      )}

      {/* Start Frame */}
      <div style={{ display: "flex", gap: 12, ...fieldStyle }}>
        <div style={{ flex: 1 }}>
          <div style={labelStyle}>Start Timecode</div>
          <input
            style={{ ...inputStyle, width: "100%", fontFamily: "monospace" }}
            value={formatPos(cue.start_frame)}
            placeholder="00:00:00:00"
            onChange={(e) => {
              // Parse HH:MM:SS:FF — simple heuristic
              const [hh,mm,ss,ff] = e.target.value.replace(";", ":").split(":").map(Number);
              if ([hh,mm,ss,ff].some(isNaN)) return;
              onSave({ start_frame: { h: hh, m: mm, s: ss, f: ff, rate: cue.rate } });
            }}
          />
        </div>
        <div style={{ flex: 1 }}>
          <div style={labelStyle}>End Timecode (optional)</div>
          <input
            style={{ ...inputStyle, width: "100%", fontFamily: "monospace" }}
            value={cue.end_frame ? formatPos(cue.end_frame) : ""}
            placeholder="leave empty = run until stopped"
            onChange={(e) => {
              const v = e.target.value.trim();
              if (!v) { onSave({ end_frame: null }); return; }
              const [hh,mm,ss,ff] = v.replace(";", ":").split(":").map(Number);
              if ([hh,mm,ss,ff].some(isNaN)) return;
              onSave({ end_frame: { h: hh, m: mm, s: ss, f: ff, rate: cue.rate } });
            }}
          />
        </div>
      </div>

      <div style={{ marginTop: 10, fontSize: 11, color: "var(--wc-text-muted)" }}>
        Generates a continuous timecode stream. Multiple Timecode Cues can run simultaneously.
        Stop the cue to end the stream.
      </div>
    </div>
  );
}
