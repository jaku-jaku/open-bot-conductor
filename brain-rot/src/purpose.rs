//! Load `config/purpose.yaml` — mission and ordered priorities for all LLM system prompts.
//! When `free_will: true`, available skills from `config/skills.yaml` are injected into the
//! VOICE agent system prompt so the LLM can autonomously dispatch them.

use std::path::Path;

use anyhow::{Context, Result};
use serde::Deserialize;

#[derive(Debug, Deserialize, Clone)]
pub struct PurposeFile {
    #[serde(default)]
    pub version: u32,
    pub mission: Mission,
    #[serde(default)]
    pub priorities: Vec<Priority>,
    #[serde(default)]
    pub free_will: bool,
    #[serde(default)]
    pub skills_file: Option<String>,
}

#[derive(Debug, Deserialize, Clone)]
pub struct Mission {
    pub statement: String,
    pub primary_goal: Option<String>,
}

#[derive(Debug, Deserialize, Clone)]
pub struct Priority {
    pub id: String,
    pub label: String,
    pub description: String,
}

/// One entry from `config/skills.yaml`.
#[derive(Debug, Deserialize, Clone)]
pub struct SkillEntry {
    pub id: String,
    pub name: String,
    #[serde(default)]
    pub guidelines: String,
    #[serde(default)]
    pub inputs: serde_yaml::Value,
}

#[derive(Debug, Deserialize, Clone)]
struct SkillsFile {
    #[serde(default)]
    skills: Vec<SkillEntry>,
}

pub fn load(path: &Path) -> Result<PurposeFile> {
    let text = std::fs::read_to_string(path)
        .with_context(|| format!("read purpose file {}", path.display()))?;
    serde_yaml::from_str(&text).with_context(|| format!("parse {}", path.display()))
}

pub fn load_skills(path: &Path) -> Result<Vec<SkillEntry>> {
    let text = std::fs::read_to_string(path)
        .with_context(|| format!("read skills file {}", path.display()))?;
    let sf: SkillsFile =
        serde_yaml::from_str(&text).with_context(|| format!("parse {}", path.display()))?;
    Ok(sf.skills)
}

impl PurposeFile {
    /// Text block prepended to system instructions (multi-agent + single-agent).
    pub fn prompt_block(&self) -> String {
        let mut lines: Vec<String> = Vec::new();
        lines.push("=== PURPOSE & PRIORITIES ===".to_string());
        if self.version > 0 {
            lines.push(format!("Config version: {}", self.version));
        }
        lines.push(format!("Mission: {}", self.mission.statement.trim()));
        if let Some(ref g) = self.mission.primary_goal {
            if !g.trim().is_empty() {
                lines.push(format!("Primary goal id: {}", g.trim()));
            }
        }
        if self.free_will {
            lines.push("Free Spirit: ENABLED — you may autonomously invoke skills.".to_string());
        }
        if !self.priorities.is_empty() {
            lines.push(String::new());
            lines.push("Ordered priorities (earlier items constrain later ones):".to_string());
            for (i, p) in self.priorities.iter().enumerate() {
                lines.push(format!(
                    "{}. {} [{}] — {}",
                    i + 1,
                    p.label.trim(),
                    p.id.trim(),
                    p.description.trim().replace('\n', " ")
                ));
            }
        }
        lines.join("\n")
    }
}

/// Build a prompt block listing available skills for free-will mode.
pub fn skills_prompt_block(skills: &[SkillEntry]) -> String {
    if skills.is_empty() {
        return String::new();
    }
    let mut lines = Vec::new();
    lines.push("=== AVAILABLE SKILLS (Free Spirit) ===".to_string());
    lines.push(
        "Set the \"skill\" field in your JSON reply to invoke a skill autonomously. Format:".to_string(),
    );
    lines.push(
        r#"  "skill": {"skill_type": "<id>", "inputs": {<key>: <value>, ...}} | null"#.to_string(),
    );
    lines.push("Set \"skill\": null (or omit) when no skill is needed.\n".to_string());
    for s in skills {
        let inputs_str = if s.inputs.is_mapping() {
            let map = s.inputs.as_mapping().unwrap();
            let pairs: Vec<String> = map
                .iter()
                .filter_map(|(k, v)| {
                    let ks = k.as_str()?;
                    let vs = v.as_str().unwrap_or("any");
                    Some(format!("{ks}: {vs}"))
                })
                .collect();
            if pairs.is_empty() {
                "{}".to_string()
            } else {
                format!("{{{}}}", pairs.join(", "))
            }
        } else {
            "{}".to_string()
        };
        let guide = s.guidelines.trim().replace('\n', " ");
        lines.push(format!("- {} — {} inputs: {}", s.id, guide, inputs_str));
    }
    lines.join("\n")
}

/// Prepend purpose block when `purpose` is loaded.
pub fn prepend_system_block(system: String, purpose: Option<&PurposeFile>) -> String {
    let Some(p) = purpose else {
        return system;
    };
    let block = p.prompt_block();
    if block.trim().is_empty() {
        return system;
    }
    format!("{}\n\n{}", block.trim(), system)
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use super::*;

    #[test]
    fn repo_purpose_yaml_parses() {
        let p = Path::new(env!("CARGO_MANIFEST_DIR")).join("../config/purpose.yaml");
        let pf: PurposeFile = load(&p).expect("parse purpose.yaml");
        assert!(!pf.mission.statement.is_empty());
    }
}
