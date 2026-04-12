//! Load `config/character.yaml` — cameras, prompts, kinematics blob for Gemini.

use std::collections::HashMap;
use std::path::Path;

use anyhow::{Context, Result};
use serde::Deserialize;
use serde_json::Value;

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
    }
}

#[derive(Debug, Deserialize)]
pub struct CharacterFile {
    #[serde(default)]
    pub cameras: HashMap<String, CameraConfig>,
    #[serde(default)]
    pub kinematics: serde_yaml::Value,
    pub prompts: Prompts,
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

    pub fn build_multimodal_prompt(&self) -> String {
        let kin = serde_yaml::to_string(&self.kinematics).unwrap_or_else(|e| {
            tracing::warn!("serialize kinematics for prompt: {e}");
            String::new()
        });
        format!(
            "{}\n\n{}\n\nKinematics (from URDF, YAML):\n{}\n\n{}\n\n{}",
            self.prompts.voice_persona.trim(),
            self.prompts.motion_and_arm.trim(),
            kin.trim(),
            self.prompts.json_contract.trim(),
            self.prompts.combined_user_suffix.trim(),
        )
    }
}

/// Strip optional ```json fences; parse first JSON object in string.
pub fn extract_json_object(text: &str) -> Result<Value> {
    let t = text.trim();
    if let Ok(v) = serde_json::from_str::<Value>(t) {
        return Ok(v);
    }
    if let Some(i) = t.find("```") {
        let after = t[i + 3..].trim_start();
        let after = after.strip_prefix("json").unwrap_or(after).trim();
        if let Some(end) = after.find("```") {
            let inner = after[..end].trim();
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
        let p = Path::new(env!("CARGO_MANIFEST_DIR")).join("../config/character.yaml");
        let text = std::fs::read_to_string(&p).expect("read character.yaml");
        let _: CharacterFile = serde_yaml::from_str(&text).expect("parse character.yaml");
    }
}
