import type { NeckMotionDef } from "./neckMotionConfig";

function clampNeck(deg: number): number {
  return Math.max(-25, Math.min(30, Math.round(deg)));
}

function resolveSegmentStart(start: unknown, liveDeg: number): number {
  if (typeof start === "number" && Number.isFinite(start)) {
    return clampNeck(start);
  }
  if (typeof start === "string") {
    if (start === "current") return clampNeck(liveDeg);
    const n = Number.parseInt(start, 10);
    if (!Number.isNaN(n)) return clampNeck(n);
  }
  return clampNeck(liveDeg);
}

const sleep = (ms: number) => new Promise<void>((r) => setTimeout(r, ms));

/**
 * Play one neck preset (same sequencing as `brain-rot` `neck_motion::play`).
 * Caller should set a busy flag; this function does not.
 */
export async function playNeckMotionPreset(
  motion: NeckMotionDef,
  sendAngle: (deg: number) => Promise<void>,
  initialDeg: number,
): Promise<number> {
  let lastDeg = clampNeck(initialDeg);

  const send = async (deg: number) => {
    const c = clampNeck(deg);
    lastDeg = c;
    await sendAngle(c);
  };

  if (motion.kind === "sequence" && motion.sequence?.length) {
    for (const step of motion.sequence) {
      await send(step.angle_deg);
      await sleep(Math.max(0, step.delay_ms));
    }
    return lastDeg;
  }

  if (motion.kind === "sweep" && motion.sweep?.segments?.length) {
    const step = Math.max(1, motion.sweep.step_deg);
    const stepMs = Math.max(1, motion.sweep.step_ms);
    for (const seg of motion.sweep.segments) {
      const live = lastDeg;
      const from = resolveSegmentStart(seg.start, live);
      const target = clampNeck(seg.end);
      let cur = from;
      await send(cur);
      await sleep(stepMs);
      while (cur !== target) {
        if (cur > target) {
          cur = Math.max(target, cur - step);
        } else {
          cur = Math.min(target, cur + step);
        }
        await send(cur);
        await sleep(stepMs);
      }
    }
  }

  return lastDeg;
}
