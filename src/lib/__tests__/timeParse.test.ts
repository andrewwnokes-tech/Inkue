import { describe, expect, it } from "vitest";
import { parseClipTimeMs } from "../timeParse";

describe("parseClipTimeMs", () => {
  it("parses empty input to null", () => {
    expect(parseClipTimeMs("")).toEqual({ ok: true, ms: null });
    expect(parseClipTimeMs("   ")).toEqual({ ok: true, ms: null });
  });

  it("parses plain decimal seconds", () => {
    expect(parseClipTimeMs("5")).toEqual({ ok: true, ms: 5000 });
    expect(parseClipTimeMs("15.25")).toEqual({ ok: true, ms: 15250 });
    expect(parseClipTimeMs("-5")).toEqual({ ok: true, ms: -5000 });
  });

  it("parses m:ss and h:mm:ss formats accurately", () => {
    expect(parseClipTimeMs("0:15")).toEqual({ ok: true, ms: 15000 });
    expect(parseClipTimeMs("1:12")).toEqual({ ok: true, ms: 72000 });
    expect(parseClipTimeMs("1:12.5")).toEqual({ ok: true, ms: 72500 });
    expect(parseClipTimeMs("1:02:03.25")).toEqual({ ok: true, ms: 3723250 });
  });

  it("rejects out-of-range seconds/minutes and non-numeric strings", () => {
    expect(parseClipTimeMs("1:75").ok).toBe(false);
    expect(parseClipTimeMs("1:65:00").ok).toBe(false);
    expect(parseClipTimeMs("abc").ok).toBe(false);
    expect(parseClipTimeMs("12s").ok).toBe(false);
  });
});
