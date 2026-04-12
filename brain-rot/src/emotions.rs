//! Load and play `config/emotions.yaml` animations.
//!
//! Each emotion has named keyframes that can drive:
//!   - arm  (6 joints via `arm_joint_state`)
//!   - neck (1 DOF via `neck_joint_state`)
//!   - wheels (2 DOF via `cmd_vel`)

use std::path::Path;
use std::sync::Arc;

use anyhow::{Context, Result};
use serde::Deserialize;
use serde_json::json;
use tokio::net::unix::OwnedWriteHalf;
use tokio::sync::Mutex;
use tokio::time::{Duration, Instant};
use tracing::{info, warn};

use crate::verbal::VerbalsFile;
use crate::write_ipc_locked;

// ---------------------------------------------------------------------------
// Structs
// ---------------------------------------------------------------------------

#[derive(Debug, Deserialize, Clone)]
pub struct Keyframe {
    /// Milliseconds from animation start (absolute).
    pub t_ms: u64,
    /// Six joint positions in radians [joint1..joint6].
    pub arm: Option<Vec<f64>>,
    /// Neck tilt in degrees (−25 look-down … +30 look-up).
    pub neck_deg: Option<i32>,
    /// Wheel forward speed (m/s).
    pub linear_x: Option<f64>,
    /// Wheel rotation rate (rad/s, CCW positive).
    pub angular_z: Option<f64>,
}

#[derive(Debug, Deserialize, Clone)]
pub struct Emotion {
    /// Unique nick name used as the Gemini `emotion` field value.
    pub name: String,
    /// Human-readable label for UIs.
    pub label: String,
    /// Optional emoji icon.
    pub icon: Option<String>,
    /// Short sentence describing what the animation looks like.
    pub description: Option<String>,
    /// Optional spoken lines — one is picked at random and sent as brain_tts when the emotion plays.
    pub voice_lines: Option<Vec<String>>,
    /// Ordered keyframes (must be sorted by `t_ms` ascending).
    pub keyframes: Vec<Keyframe>,
}

#[derive(Debug, Deserialize)]
pub struct EmotionsFile {
    pub emotions: Vec<Emotion>,
}

// ---------------------------------------------------------------------------
// Load
// ---------------------------------------------------------------------------

pub fn load(path: &Path) -> Result<EmotionsFile> {
    let text = std::fs::read_to_string(path)
        .with_context(|| format!("read emotions file {}", path.display()))?;
    serde_yaml::from_str(&text).with_context(|| format!("parse {}", path.display()))
}

// ---------------------------------------------------------------------------
// Helpers for prompts
// ---------------------------------------------------------------------------

impl EmotionsFile {
    /// Find an emotion by its `name` field (case-sensitive).
    pub fn find(&self, name: &str) -> Option<&Emotion> {
        self.emotions.iter().find(|e| e.name == name)
    }

    /// Returns a compact bullet list suitable for injecting into Gemini system prompts.
    ///
    /// Example output:
    /// ```text
    /// Available arm emotions (use the "emotion" field):
    ///   - wave: Arm rises to the side then swings base joint left-right three times to wave.
    ///   - happy: Arm raised cheerfully to the side, head slightly up.
    /// ```
    pub fn prompt_list(&self) -> String {
        let lines: Vec<String> = self
            .emotions
            .iter()
            .map(|e| {
                let desc = e.description.as_deref().unwrap_or(&e.label);
                let voice_hint = e
                    .voice_lines
                    .as_ref()
                    .and_then(|v| v.first())
                    .map(|l| format!(" (says e.g. \"{}\")", l))
                    .unwrap_or_default();
                format!("  - {}: {}{}", e.name, desc, voice_hint)
            })
            .collect();
        format!(
            "Available arm emotions (set \"emotion\" to one of these names, or null):\n{}",
            lines.join("\n")
        )
    }
}

// ---------------------------------------------------------------------------
// Keyframe player
// ---------------------------------------------------------------------------

/// Play a single emotion's keyframes, sending IPC commands to robot-gateway.
///
/// `verbals` is an optional `VerbalsFile` whose lines take priority over the
/// emotion's own `voice_lines` field for TTS. Pass `None` to use only what is
/// defined inside `emotions.yaml`.
///
/// Timing is wall-clock: each keyframe fires at its `t_ms` offset from the
/// moment this function is called. Keyframes are expected to be sorted by
/// `t_ms` ascending. Missing fields in a keyframe leave the corresponding DOF
/// unchanged — the previous command remains in effect on the hardware.
pub async fn play(emotion: &Emotion, write: &Arc<Mutex<OwnedWriteHalf>>, verbals: Option<&VerbalsFile>) {
    if emotion.keyframes.is_empty() {
        warn!("[emotions] '{}' has no keyframes — nothing to play", emotion.name);
        return;
    }
    info!(
        "[emotions] playing '{}' ({} keyframes)",
        emotion.name,
        emotion.keyframes.len()
    );

    // Resolve voice lines: verbal.yaml overrides, then emotions.yaml voice_lines.
    let resolved_lines: Option<&[String]> = verbals
        .and_then(|v| v.lines_for(&emotion.name))
        .or_else(|| emotion.voice_lines.as_deref());

    // Pick and dispatch a voice line before the keyframe animation begins.
    if let Some(lines) = resolved_lines {
        if !lines.is_empty() {
            let idx = (std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .subsec_nanos() as usize)
                % lines.len();
            let line = &lines[idx];
            let cmd = json!({ "op": "brain_tts", "text": line });
            if let Err(e) = write_ipc_locked(write, &cmd).await {
                warn!("[emotions] IPC brain_tts: {e:#}");
            } else {
                info!("[emotions] '{}' voice → {:?}", emotion.name, line);
            }
        }
    }

    let start = Instant::now();

    for kf in &emotion.keyframes {
        let target = Duration::from_millis(kf.t_ms);
        let elapsed = start.elapsed();
        if target > elapsed {
            tokio::time::sleep(target - elapsed).await;
        }

        if let Some(arm) = &kf.arm {
            let cmd = json!({ "op": "arm_joint_state", "position": arm });
            if let Err(e) = write_ipc_locked(write, &cmd).await {
                warn!("[emotions] IPC arm_joint_state: {e:#}");
            }
        }

        if let Some(deg) = kf.neck_deg {
            let clamped = deg.clamp(-25, 30);
            let cmd = json!({ "op": "neck_joint_state", "angle_deg": clamped });
            if let Err(e) = write_ipc_locked(write, &cmd).await {
                warn!("[emotions] IPC neck_joint_state: {e:#}");
            }
        }

        // Only send cmd_vel when at least one wheel field is present.
        if kf.linear_x.is_some() || kf.angular_z.is_some() {
            let lx = kf.linear_x.unwrap_or(0.0);
            let az = kf.angular_z.unwrap_or(0.0);
            let cmd = json!({ "op": "cmd_vel", "linear_x": lx, "angular_z": az });
            if let Err(e) = write_ipc_locked(write, &cmd).await {
                warn!("[emotions] IPC cmd_vel: {e:#}");
            }
        }
    }

    info!("[emotions] '{}' done ({} ms)", emotion.name, start.elapsed().as_millis());
}
