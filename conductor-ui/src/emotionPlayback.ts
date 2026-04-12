import type { EmotionDef, EmotionKeyframe } from "./emotionsConfig";

function sleep(ms: number): Promise<void> {
  return new Promise((r) => setTimeout(r, ms));
}

function sortedKeyframes(kfs: EmotionKeyframe[]): EmotionKeyframe[] {
  return [...kfs].sort((a, b) => a.t_ms - b.t_ms);
}

/**
 * Play emotion keyframes on wall-clock timing (matches brain-rot `emotions::play`).
 * Sends only fields present on each keyframe (omitted DOFs unchanged on hardware).
 */
export async function playEmotionKeyframes(
  emotion: EmotionDef,
  sendLine: (line: string) => Promise<void>,
): Promise<void> {
  if (!emotion.keyframes.length) return;
  const start = Date.now();
  for (const kf of sortedKeyframes(emotion.keyframes)) {
    const target = kf.t_ms;
    const elapsed = Date.now() - start;
    if (target > elapsed) {
      await sleep(target - elapsed);
    }
    if (kf.arm && kf.arm.length >= 6) {
      await sendLine(
        JSON.stringify({ op: "arm_joint_state", position: kf.arm.slice(0, 6) }),
      );
    }
    if (kf.neck_deg !== undefined && kf.neck_deg !== null) {
      const deg = Math.round(Number(kf.neck_deg));
      const clamped = Math.max(-25, Math.min(30, deg));
      await sendLine(JSON.stringify({ op: "neck_joint_state", angle_deg: clamped }));
    }
    if (kf.linear_x !== undefined || kf.angular_z !== undefined) {
      await sendLine(
        JSON.stringify({
          op: "cmd_vel",
          linear_x: kf.linear_x ?? 0,
          angular_z: kf.angular_z ?? 0,
        }),
      );
    }
  }
}
