/**
 * Parsed from repo `config/` YAML files.
 * Supports both build-time defaults (`config/default/`) and runtime loading
 * of arbitrary character profiles via Tauri commands.
 */
import { parse } from "yaml";
import { invoke } from "@tauri-apps/api/core";
import characterYamlRaw from "../../config/default/character.yaml?raw";
import rulesYamlRaw from "../../config/default/rules.yaml?raw";
import skillsYamlRaw from "../../config/skills.yaml?raw";
import purposeYamlRaw from "../../config/default/purpose.yaml?raw";
import memoryYamlRaw from "../../config/default/memory.yaml?raw";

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

/* ── Character profile bundle ────────────────────────────────── */

export type CharacterProfile = {
  name: string;
  character: CharacterConfig | null;
  rules: RulesConfig | null;
  purpose: PurposeConfig | null;
  memory: MemoryConfig | null;
};

/* ── Parse ────────────────────────────────────────────────────── */

export let configParseError: string | null = null;

const YAML_OPTS = { strict: false } as const;

export function safeParse<T>(raw: string, label: string): T | null {
  try {
    return parse(raw, YAML_OPTS) as T;
  } catch (err) {
    console.warn(`[personalityConfig] failed to parse ${label}:`, err);
    configParseError = (configParseError ? configParseError + "; " : "") + `${label}: ${err}`;
    return null;
  }
}

/* ── Build-time defaults (from config/default/) ──────────────── */

export const CHARACTER = safeParse<CharacterConfig>(characterYamlRaw, "character.yaml");
export const RULES = safeParse<RulesConfig>(rulesYamlRaw, "rules.yaml");
export const SKILLS = safeParse<SkillsConfig>(skillsYamlRaw, "skills.yaml");
export const PURPOSE = safeParse<PurposeConfig>(purposeYamlRaw, "purpose.yaml");
export const MEMORY = safeParse<MemoryConfig>(memoryYamlRaw, "memory.yaml");

export const DEFAULT_PROFILE: CharacterProfile = {
  name: "default",
  character: CHARACTER,
  rules: RULES,
  purpose: PURPOSE,
  memory: MEMORY,
};

/* ── Runtime loading via Tauri ───────────────────────────────── */

type TauriProfileData = {
  name: string;
  characterYaml: string | null;
  rulesYaml: string | null;
  purposeYaml: string | null;
  memoryYaml: string | null;
};

export async function listCharacterProfiles(): Promise<string[]> {
  return invoke<string[]>("list_character_profiles");
}

export async function loadCharacterProfile(name: string): Promise<CharacterProfile> {
  if (name === "default") {
    return DEFAULT_PROFILE;
  }
  const data = await invoke<TauriProfileData>("read_character_profile", { name });
  return {
    name: data.name,
    character: data.characterYaml ? safeParse<CharacterConfig>(data.characterYaml, `${name}/character.yaml`) : null,
    rules: data.rulesYaml ? safeParse<RulesConfig>(data.rulesYaml, `${name}/rules.yaml`) : null,
    purpose: data.purposeYaml ? safeParse<PurposeConfig>(data.purposeYaml, `${name}/purpose.yaml`) : null,
    memory: data.memoryYaml ? safeParse<MemoryConfig>(data.memoryYaml, `${name}/memory.yaml`) : null,
  };
}

/** Config directory path prefix for a given character profile name. */
export function profileConfigDir(name: string): string {
  return `config/${name}`;
}
