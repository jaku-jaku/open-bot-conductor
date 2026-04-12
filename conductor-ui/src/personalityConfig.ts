/**
 * Parsed from repo `config/` YAML files at build time (`?raw` + yaml parse).
 * Provides structured data for the Personality tab visualization.
 */
import { parse } from "yaml";
import characterYamlRaw from "../../config/character.yaml?raw";
import rulesYamlRaw from "../../config/rules.yaml?raw";
import skillsYamlRaw from "../../config/skills.yaml?raw";
import purposeYamlRaw from "../../config/purpose.yaml?raw";
import memoryYamlRaw from "../../config/memory.yaml?raw";

/* ── Character ────────────────────────────────────────────────── */

export type AgentDef = {
  interval_ms: number;
  cameras: string[];
  user_suffix?: string;
  system_prompt: string;
  json_contract: string;
};

export type JointDef = {
  axis: string;
  limits: [number, number];
  desc: string;
};

export type CharacterConfig = {
  robot: { name: string; description: string };
  cameras: Record<string, { label: string; topic_substring: string }>;
  kinematics: {
    arm: {
      joints: Record<string, JointDef>;
      reference_poses: Record<string, number[]>;
      avoid: string;
    };
    head: { range_deg: [number, number]; note: string };
  };
  agents: Record<string, AgentDef>;
};

/* ── Rules ────────────────────────────────────────────────────── */

export type EnergyReaction = {
  description: string;
  nav_mode: string;
  arm_mode?: string;
  arm_behaviour?: string;
  speech_hint?: string | null;
};

export type RulesConfig = {
  personality: {
    core_trait: string;
    description: string;
    principles: string[];
    avoid: string[];
    thinking_style: string;
  };
  energy_field: {
    description: string;
    thresholds: Record<string, number>;
    reactions: Record<string, EnergyReaction>;
    principles: string[];
  };
};

/* ── Skills ───────────────────────────────────────────────────── */

export type SkillDef = {
  id: string;
  name: string;
  type: string;
  guidelines: string;
  inputs: Record<string, string>;
  in_training: boolean;
  episode_count: number;
  directory?: string;
};

export type SkillsConfig = {
  skills: SkillDef[];
};

/* ── Purpose ─────────────────────────────────────────────────── */

export type PurposePriority = {
  id: string;
  label: string;
  description: string;
};

export type PurposeConfig = {
  version: number;
  mission: {
    statement: string;
    primary_goal: string;
  };
  priorities: PurposePriority[];
};

/* ── Memory ───────────────────────────────────────────────────── */

export type MemoryEntry = {
  timestamp: string;
  category: string;
  text: string;
};

export type MemoryConfig = {
  entries: MemoryEntry[];
};

/* ── Parse ────────────────────────────────────────────────────── */

export let configParseError: string | null = null;

const YAML_OPTS = { strict: false } as const;

function safeParse<T>(raw: string, label: string): T | null {
  try {
    return parse(raw, YAML_OPTS) as T;
  } catch (err) {
    console.warn(`[personalityConfig] failed to parse ${label}:`, err);
    configParseError = (configParseError ? configParseError + "; " : "") + `${label}: ${err}`;
    return null;
  }
}

export const CHARACTER = safeParse<CharacterConfig>(characterYamlRaw, "character.yaml");
export const RULES = safeParse<RulesConfig>(rulesYamlRaw, "rules.yaml");
export const SKILLS = safeParse<SkillsConfig>(skillsYamlRaw, "skills.yaml");
export const PURPOSE = safeParse<PurposeConfig>(purposeYamlRaw, "purpose.yaml");
export const MEMORY = safeParse<MemoryConfig>(memoryYamlRaw, "memory.yaml");
