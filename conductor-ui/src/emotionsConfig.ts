/**
 * Parsed from repo `config/emotions.yaml` at build time (`?raw` + yaml parse).
 */
import { parse } from "yaml";
import emotionsYamlRaw from "../../config/emotions.yaml?raw";

export type EmotionKeyframe = {
  t_ms: number;
  arm?: number[];
  neck_deg?: number;
  linear_x?: number;
  angular_z?: number;
};

export type EmotionDef = {
  name: string;
  label: string;
  icon?: string;
  description?: string;
  voice_lines?: string[];
  interpolation?: string;
  keyframes: EmotionKeyframe[];
  /** Optional UI override; default section is inferred from keyframe count. */
  ui?: {
    section?: "pose" | "animation";
    hidden?: boolean;
  };
};

export let emotionsYamlError: string | null = null;

const parsed: EmotionDef[] = (() => {
  try {
    const doc = parse(emotionsYamlRaw) as { emotions?: EmotionDef[] };
    if (!Array.isArray(doc.emotions)) {
      emotionsYamlError = "emotions.yaml: missing top-level emotions array";
      return [];
    }
    return doc.emotions;
  } catch (e) {
    emotionsYamlError = String(e);
    return [];
  }
})();

/** All emotions from config/emotions.yaml */
export const EMOTIONS: EmotionDef[] = parsed;

export const emotionByName = new Map(EMOTIONS.map((e) => [e.name, e]));

/** Which Arm Emotions grid a preset appears in (YAML `ui.section` or keyframe heuristic). */
export function emotionUiBucket(e: EmotionDef): "pose" | "animation" | null {
  if (e.ui?.hidden) return null;
  if (e.ui?.section === "pose" || e.ui?.section === "animation") return e.ui.section;
  return e.keyframes.length === 1 ? "pose" : "animation";
}

/** Single-keyframe poses (rest, happy, …) unless overridden in YAML. */
export const poseEmotions = EMOTIONS.filter((e) => emotionUiBucket(e) === "pose");

/** Multi-keyframe sequences (wave, fist_pump, …) unless overridden in YAML. */
export const animationEmotions = EMOTIONS.filter((e) => emotionUiBucket(e) === "animation");

/** First 6-DOF arm pose in the emotion's keyframes, or null. */
export function getArmPose6(name: string): number[] | null {
  const e = emotionByName.get(name);
  if (!e) return null;
  for (const kf of e.keyframes) {
    if (kf.arm && kf.arm.length >= 6) {
      return kf.arm.slice(0, 6);
    }
  }
  return null;
}

/** Last keyframe in timeline that sets arm (for joint slider sync after an animation). */
export function lastArmPose6(emotion: EmotionDef): number[] | null {
  const sorted = [...emotion.keyframes].sort((a, b) => a.t_ms - b.t_ms);
  for (let i = sorted.length - 1; i >= 0; i--) {
    const a = sorted[i]!.arm;
    if (a && a.length >= 6) return a.slice(0, 6);
  }
  return null;
}

export function pickRandomVoiceLine(name: string): string {
  const e = emotionByName.get(name);
  const lines = e?.voice_lines;
  if (!lines?.length) return "";
  return lines[Math.floor(Math.random() * lines.length)]!;
}
