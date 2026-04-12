/**
 * Parsed from repo `config/neck-motion.yaml` at build time (`?raw` + yaml parse).
 * Shape matches `brain-rot/src/neck_motion.rs`.
 */
import { parse } from "yaml";
import neckMotionYamlRaw from "../../config/neck-motion.yaml?raw";

export type SequenceStep = {
  angle_deg: number;
  delay_ms: number;
};

export type SweepSegment = {
  start: number | string;
  end: number;
};

export type SweepSpec = {
  step_deg: number;
  step_ms: number;
  segments: SweepSegment[];
};

export type NeckMotionDef = {
  tag: string;
  label: string;
  icon?: string;
  description?: string;
  tags?: string[];
  kind: "sequence" | "sweep";
  sequence?: SequenceStep[];
  sweep?: SweepSpec;
};

export let neckMotionYamlError: string | null = null;

const parsed: NeckMotionDef[] = (() => {
  try {
    const doc = parse(neckMotionYamlRaw) as { neck_motions?: NeckMotionDef[] };
    if (!Array.isArray(doc.neck_motions)) {
      neckMotionYamlError = "neck-motion.yaml: missing top-level neck_motions array";
      return [];
    }
    return doc.neck_motions;
  } catch (e) {
    neckMotionYamlError = String(e);
    return [];
  }
})();

/** All neck motion presets from config/neck-motion.yaml */
export const NECK_MOTIONS: NeckMotionDef[] = parsed;

export const neckMotionByTag = new Map(NECK_MOTIONS.map((m) => [m.tag, m]));
