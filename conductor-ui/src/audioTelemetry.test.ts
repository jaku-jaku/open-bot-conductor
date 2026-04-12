import { describe, expect, it } from "vitest";
import { parseAudioTelemetryLine, pcm16MonoRms, pcm16MonoToFloat32 } from "./audioTelemetry";

function b64(s: string): string {
  return Buffer.from(s, "utf8").toString("base64");
}

describe("parseAudioTelemetryLine", () => {
  it("parses gateway-style audio line with PCM base64", () => {
    const pcm = new Int16Array([0, 1000, -2000]);
    const raw = Buffer.from(pcm.buffer, pcm.byteOffset, pcm.byteLength).toString("base64");
    const line = JSON.stringify({ channel: "audio", sample_rate: 24000, data: raw });
    const out = parseAudioTelemetryLine(line);
    expect(out).not.toBeNull();
    expect(out!.sampleRate).toBe(24000);
    expect(out!.pcm.length).toBe(6);
  });

  it("returns null for wrong channel", () => {
    expect(parseAudioTelemetryLine(JSON.stringify({ channel: "joints" }))).toBeNull();
  });

  it("returns null for invalid JSON", () => {
    expect(parseAudioTelemetryLine("not json")).toBeNull();
  });

  it("defaults sample rate when missing", () => {
    const raw = b64("\x00\x00");
    const line = JSON.stringify({ channel: "audio", data: raw });
    const out = parseAudioTelemetryLine(line);
    expect(out?.sampleRate).toBe(24000);
  });
});

describe("pcm16MonoRms", () => {
  it("is ~0 for silence", () => {
    const pcm = new Uint8Array(400);
    expect(pcm16MonoRms(pcm)).toBe(0);
  });

  it("is > 0 for non-zero samples", () => {
    const buf = new ArrayBuffer(2);
    const view = new DataView(buf);
    view.setInt16(0, 16000, true);
    const pcm = new Uint8Array(buf);
    expect(pcm16MonoRms(pcm)).toBeCloseTo(16000 / 32768, 5);
  });
});

describe("pcm16MonoToFloat32", () => {
  it("maps silence to zeros", () => {
    const pcm = new Uint8Array(400);
    const f = pcm16MonoToFloat32(pcm);
    expect(f.every((x) => x === 0)).toBe(true);
  });

  it("maps int16 extrema to ~±1", () => {
    const buf = new ArrayBuffer(4);
    const view = new DataView(buf);
    view.setInt16(0, 32767, true);
    view.setInt16(2, -32768, true);
    const f = pcm16MonoToFloat32(new Uint8Array(buf));
    expect(f[0]).toBeCloseTo(32767 / 32768, 6);
    expect(f[1]).toBeCloseTo(-32768 / 32768, 6);
  });
});
