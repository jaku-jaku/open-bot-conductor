/**
 * Parse robot-gateway telemetry lines where `channel === "audio"` (PCM from mic pipeline).
 * @see robot-gateway `audio_chunk` → `channel: "audio"` rebroadcast.
 */

export type ParsedAudioTelemetry = {
  sampleRate: number;
  pcm: Uint8Array;
};

export function parseAudioTelemetryLine(payload: string): ParsedAudioTelemetry | null {
  const trimmed = payload.trim();
  if (!trimmed) return null;
  try {
    const v = JSON.parse(trimmed) as {
      channel?: string;
      sample_rate?: number;
      data?: unknown;
    };
    if (v.channel !== "audio") return null;
    const sr = typeof v.sample_rate === "number" && Number.isFinite(v.sample_rate) ? v.sample_rate : 24_000;
    if (typeof v.data !== "string" || v.data.length === 0) return null;
    const pcm = base64ToBytes(v.data);
    return { sampleRate: sr, pcm };
  } catch {
    return null;
  }
}

function base64ToBytes(b64: string): Uint8Array {
  const bin = atob(b64);
  const out = new Uint8Array(bin.length);
  for (let i = 0; i < bin.length; i++) {
    out[i] = bin.charCodeAt(i);
  }
  return out;
}

/** RMS of s16le mono samples, normalized to ~0..1 (relative to int16 full scale). */
export function pcm16MonoRms(pcm: Uint8Array): number {
  const n = Math.floor(pcm.length / 2);
  if (n < 1) return 0;
  let sumSq = 0;
  const view = new DataView(pcm.buffer, pcm.byteOffset, n * 2);
  for (let i = 0; i < n; i++) {
    const s = view.getInt16(i * 2, true);
    sumSq += s * s;
  }
  return Math.sqrt(sumSq / n) / 32768;
}

/** s16le mono → float32 [-1, 1] for Web Audio `AudioBuffer` / `copyToChannel`. */
export function pcm16MonoToFloat32(pcm: Uint8Array): Float32Array {
  const n = Math.floor(pcm.length / 2);
  const out = new Float32Array(n);
  const view = new DataView(pcm.buffer, pcm.byteOffset, n * 2);
  for (let i = 0; i < n; i++) {
    out[i] = view.getInt16(i * 2, true) / 32768;
  }
  return out;
}
