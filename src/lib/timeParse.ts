export type ParseClipTimeResult =
  | { ok: true; ms: number | null }
  | { ok: false; error: string };

/**
 * Parse a clip time string entered in the Inspector:
 * - empty/whitespace -> null (from start / to end of file)
 * - plain decimal seconds: e.g. "5", "72.5", "-5"
 * - m:ss(.ms): e.g. "0:15", "1:12", "1:12.5" (seconds < 60)
 * - h:mm:ss(.ms): e.g. "1:02:03.25" (minutes < 60, seconds < 60)
 * Rejects non-numeric or malformed text instead of silently falling back to 0.
 */
export function parseClipTimeMs(raw: string): ParseClipTimeResult {
  const s = raw.trim();
  if (s === "") {
    return { ok: true, ms: null };
  }

  if (/^[+-]?(?:\d+(?:\.\d*)?|\.\d+)$/.test(s)) {
    const secs = Number(s);
    if (!Number.isFinite(secs)) {
      return {
        ok: false,
        error: `Invalid time "${s}" — use seconds (e.g. 72.5) or m:ss (e.g. 1:12)`,
      };
    }
    return { ok: true, ms: Math.round(secs * 1000) };
  }

  const mss = /^([+-]?\d+):(\d{1,2}(?:\.\d+)?)$/.exec(s);
  if (mss) {
    const sign = mss[1].startsWith("-") ? -1 : 1;
    const mins = Math.abs(Number(mss[1]));
    const secs = Number(mss[2]);
    if (secs >= 60 || !Number.isFinite(mins) || !Number.isFinite(secs)) {
      return {
        ok: false,
        error: `Invalid time "${s}" — seconds must be under 60 in m:ss format`,
      };
    }
    return { ok: true, ms: Math.round(sign * (mins * 60 + secs) * 1000) };
  }

  const hmmss = /^([+-]?\d+):(\d{1,2}):(\d{1,2}(?:\.\d+)?)$/.exec(s);
  if (hmmss) {
    const sign = hmmss[1].startsWith("-") ? -1 : 1;
    const hours = Math.abs(Number(hmmss[1]));
    const mins = Number(hmmss[2]);
    const secs = Number(hmmss[3]);
    if (
      mins >= 60 ||
      secs >= 60 ||
      !Number.isFinite(hours) ||
      !Number.isFinite(mins) ||
      !Number.isFinite(secs)
    ) {
      return {
        ok: false,
        error: `Invalid time "${s}" — minutes and seconds must be under 60 in h:mm:ss format`,
      };
    }
    return {
      ok: true,
      ms: Math.round(sign * (hours * 3600 + mins * 60 + secs) * 1000),
    };
  }

  return {
    ok: false,
    error: `Invalid time "${s}" — use seconds (e.g. 72.5) or m:ss (e.g. 1:12)`,
  };
}
