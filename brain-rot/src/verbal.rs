//! Load `config/verbal.yaml` — emotion-keyed spoken lines for Maurice TTS.
//!
//! When an emotion plays, brain-rot looks up the emotion name here first.
//! If lines are found they override the `voice_lines` inside `emotions.yaml`.
//! If the key is absent the player falls back to the emotion's own `voice_lines`.

use std::collections::HashMap;
use std::path::Path;

use anyhow::{Context, Result};
use serde::Deserialize;

#[derive(Debug, Deserialize, Clone)]
pub struct EmotionVerbals {
    pub lines: Vec<String>,
}

#[derive(Debug, Deserialize, Clone)]
pub struct VerbalsFile {
    pub verbals: HashMap<String, EmotionVerbals>,
}

impl VerbalsFile {
    /// Return the voice lines for an emotion, or `None` if not configured.
    pub fn lines_for(&self, emotion_name: &str) -> Option<&[String]> {
        self.verbals.get(emotion_name).map(|v| v.lines.as_slice())
    }
}

pub fn load(path: &Path) -> Result<VerbalsFile> {
    let text = std::fs::read_to_string(path)
        .with_context(|| format!("read verbals file {}", path.display()))?;
    serde_yaml::from_str(&text).with_context(|| format!("parse {}", path.display()))
}
