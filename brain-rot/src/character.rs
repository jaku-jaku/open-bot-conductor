//! Load `config/character.yaml` — cameras, prompts, kinematics blob for Gemini.

use std::collections::HashMap;
use std::path::Path;

use anyhow::{Context, Result};
use serde::Deserialize;
use serde_json::Value;

/// Per-agent configuration loaded from the `agents:` section of character.yaml.
#[derive(Debug, Deserialize, Default, Clone)]
pub struct AgentConfig {
    /// Tick interval in milliseconds (how often this agent calls Gemini).
    pub interval_ms: Option<u64>,
    /// Which camera IDs (keys from `cameras:`) this agent receives.
    pub cameras: Option<Vec<String>>,
    /// System instruction sent as `systemInstruction` to Gemini.
    pub system_prompt: Option<String>,
    /// JSON schema contract appended to system_prompt.
    pub json_contract: Option<String>,
    /// Per-turn user suffix (appended after image labels).
    #[serde(default)]
    pub user_suffix: String,
}

/// Optional per-agent section in character.yaml.
#[derive(Debug, Deserialize, Default, Clone)]
pub struct AgentsConfig {
    pub arm: Option<AgentConfig>,
    pub nav: Option<AgentConfig>,
    pub voice: Option<AgentConfig>,
}

/// Fallback when `config/character.yaml` is missing (single topic substring, e.g. `main_camera`).
pub fn legacy_single_camera(topic_substring: &str) -> CharacterFile {
    let mut cameras = HashMap::new();
    cameras.insert(
        "front".to_string(),
        CameraConfig {
            label: "Primary camera".to_string(),
            topic_substring: topic_substring.to_string(),
        },
    );
    CharacterFile {
        cameras,
        kinematics: serde_yaml::Value::Null,
        prompts: Prompts {
            voice_persona: "Short spoken lines for TTS.".to_string(),
            motion_and_arm: "You may propose cmd_vel and 6 joint angles (rad).".to_string(),
            json_contract: r#"Reply with one JSON object: {"speech": string, "cmd_vel": {"linear_x": number, "angular_z": number} | null, "arm_position_rad": number[] | null}"#.to_string(),
            combined_user_suffix: "Answer with JSON only.".to_string(),
        },
        agents: AgentsConfig::default(),
    }
}

#[derive(Debug, Deserialize)]
pub struct CharacterFile {
    #[serde(default)]
    pub cameras: HashMap<String, CameraConfig>,
    #[serde(default)]
    pub kinematics: serde_yaml::Value,
    pub prompts: Prompts,
    #[serde(default)]
    pub agents: AgentsConfig,
}

#[derive(Debug, Deserialize)]
pub struct CameraConfig {
    pub label: String,
    pub topic_substring: String,
}

#[derive(Debug, Deserialize)]
pub struct Prompts {
    pub voice_persona: String,
    pub motion_and_arm: String,
    pub json_contract: String,
    pub combined_user_suffix: String,
}

pub fn load(path: &Path) -> Result<CharacterFile> {
    let text = std::fs::read_to_string(path)
        .with_context(|| format!("read character file {}", path.display()))?;
    serde_yaml::from_str(&text).with_context(|| format!("parse {}", path.display()))
}

impl CharacterFile {
    pub fn camera_id_for_topic(&self, topic: &str) -> Option<String> {
        let mut best: Option<(usize, String)> = None;
        for (id, cam) in &self.cameras {
            if topic.contains(cam.topic_substring.as_str()) {
                let len = cam.topic_substring.len();
                if best.as_ref().map(|(l, _)| len > *l).unwrap_or(true) {
                    best = Some((len, id.clone()));
                }
            }
        }
        best.map(|(_, id)| id)
    }

    /// Static character context suitable for the Gemini `systemInstruction` field.
    /// Contains voice persona, motion rules, kinematics, and the JSON contract.
    /// Keeping this out of the user turn enables server-side prompt caching.
    pub fn build_system_instruction(&self) -> String {
        let kin = serde_yaml::to_string(&self.kinematics).unwrap_or_else(|e| {
            tracing::warn!("serialize kinematics for prompt: {e}");
            String::new()
        });
        format!(
            "{}\n\n{}\n\nKinematics (from URDF, YAML):\n{}\n\n{}",
            self.prompts.voice_persona.trim(),
            self.prompts.motion_and_arm.trim(),
            kin.trim(),
            self.prompts.json_contract.trim(),
        )
    }

    /// Dynamic per-turn user suffix (camera label hint + JSON-only directive).
    /// Append joint telemetry to this before sending.
    pub fn build_user_suffix(&self) -> &str {
        self.prompts.combined_user_suffix.trim()
    }

    /// Build the kinematics YAML block as a string for embedding in agent prompts.
    pub fn kinematics_yaml(&self) -> String {
        serde_yaml::to_string(&self.kinematics).unwrap_or_else(|e| {
            tracing::warn!("serialize kinematics for prompt: {e}");
            String::new()
        })
    }
}


/// Strip optional ``` / ```json fences; parse first JSON object in string.
pub fn extract_json_object(text: &str) -> Result<Value> {
    let t = text.trim();
    if let Ok(v) = serde_json::from_str::<Value>(t) {
        return Ok(v);
    }
    if let Some(i) = t.find("```") {
        let mut after = t[i + 3..].trim_start();
        if let Some(rest) = after.strip_prefix("json") {
            after = rest.trim_start();
        }
        let inner = if let Some(end) = after.find("```") {
            &after[..end]
        } else {
            after
        };
        let inner = inner.trim();
        if !inner.is_empty() {
            if let Ok(v) = serde_json::from_str::<Value>(inner) {
                return Ok(v);
            }
        }
    }
    if let (Some(a), Some(b)) = (t.find('{'), t.rfind('}')) {
        if b > a {
            let inner = &t[a..=b];
            if let Ok(v) = serde_json::from_str::<Value>(inner) {
                return Ok(v);
            }
        }
    }
    anyhow::bail!("could not parse JSON from model response")
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use super::*;

    #[test]
    fn repo_character_yaml_parses() {
        let p = Path::new(env!("CARGO_MANIFEST_DIR")).join("../config/default/character.yaml");
        let text = std::fs::read_to_string(&p).expect("read character.yaml");
        let _: CharacterFile = serde_yaml::from_str(&text).expect("parse character.yaml");
    }

    #[test]
    fn extract_json_object_unclosed_fence() {
        let s = r#"```json
{"speech": "hi", "cmd_vel": null, "arm_position_rad": null}"#;
        let v = extract_json_object(s).expect("parse");
        assert_eq!(v["speech"], "hi");
    }

    #[test]
    fn extract_json_object_closed_fence() {
        let s = r#"```json
{"speech": "x", "cmd_vel": null, "arm_position_rad": null}
```"#;
        let v = extract_json_object(s).expect("parse");
        assert_eq!(v["speech"], "x");
    }
}
