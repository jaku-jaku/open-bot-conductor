import { pcm16MonoToFloat32 } from "./audioTelemetry";

/**
 * Stream IPC mic chunks (s16le PCM) to the default output device via Web Audio.
 * Chunks are scheduled back-to-back; call {@link resume} from a click handler so playback is allowed.
 */
export class IpcAudioSpeaker {
  private ctx: AudioContext | null = null;
  private nextStart = 0;

  private getCtx(): AudioContext {
    if (!this.ctx) {
      this.ctx = new AudioContext();
    }
    return this.ctx;
  }

  /** Unlock / resume the context (required after a user gesture on many browsers). */
  async resume(): Promise<void> {
    const ctx = this.getCtx();
    if (ctx.state === "suspended") {
      await ctx.resume();
    }
  }

  enqueue(pcm: Uint8Array, sampleRate: number): void {
    const ctx = this.getCtx();
    const f32 = pcm16MonoToFloat32(pcm);
    const frames = f32.length;
    if (frames < 1) return;

    const buf = ctx.createBuffer(1, frames, sampleRate);
    buf.copyToChannel(f32, 0);

    const src = ctx.createBufferSource();
    src.buffer = buf;
    src.connect(ctx.destination);

    const t = ctx.currentTime;
    const startAt = Math.max(t, this.nextStart);
    src.start(startAt);
    this.nextStart = startAt + frames / sampleRate;
  }

  /** Pause scheduling cursor; does not cancel already-scheduled buffers. */
  stop(): void {
    this.nextStart = 0;
    void this.ctx?.suspend();
  }

  close(): void {
    this.nextStart = 0;
    const c = this.ctx;
    this.ctx = null;
    void c?.close();
  }
}
