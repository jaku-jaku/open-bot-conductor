//! Load `config/neck-motion.yaml` — neck-only motion presets (tags).
//!
//! ARM agent uses JSON field `"neck_motion": "<tag>"` to play a preset (parallel to `"emotion"` for arm emotions).

use std::path::Path;
use std::sync::atomic::{AtomicI32, Ordering};
use std::sync::Arc;

use anyhow::{Context, Result};
use serde::Deserialize;
use serde_json::json;
use tokio::net::unix::OwnedWriteHalf;
use tokio::sync::Mutex;
use tokio::time::Duration;
use tracing::{info, warn};

use crate::write_ipc_locked;

// ---------------------------------------------------------------------------
// YAML
// ---------------------------------------------------------------------------

#[derive(Debug, Deserialize, Clone)]
pub struct NeckMotionsFile {
    #[serde(default)]
    pub neck_motions: Vec<NeckMotion>,
}

#[derive(Debug, Deserialize, Clone)]
pub struct NeckMotion {
    /// Identifier for JSON `neck_motion` and UI.
    pub tag: String,
    pub label: String,
    pub icon: Option<String>,
    pub description: Option<String>,
    #[serde(default)]
    pub tags: Vec<String>,
    #[serde(flatten)]
    pub kind: NeckMotionKind,
}

#[derive(Debug, Deserialize, Clone)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum NeckMotionKind {
    Sequence { sequence: Vec<SequenceStep> },
    Sweep { sweep: SweepSpec },
}

#[derive(Debug, Deserialize, Clone)]
pub struct SequenceStep {
    pub angle_deg: i32,
    pub delay_ms: u64,
}

#[derive(Debug, Deserialize, Clone)]
pub struct SweepSpec {
    pub step_deg: i32,
    pub step_ms: u64,
    pub segments: Vec<SweepSegment>,
}

#[derive(Debug, Deserialize, Clone)]
pub struct SweepSegment {
    pub start: SegmentEndpoint,
    pub end: i32,
}

#[derive(Debug, Deserialize, Clone)]
#[serde(untagged)]
pub enum SegmentEndpoint {
    Keyword(String),
    Deg(i32),
}

impl SegmentEndpoint {
    fn resolve_deg(&self, live_deg: i32) -> i32 {
        match self {
            SegmentEndpoint::Keyword(s) if s == "current" => live_deg,
            SegmentEndpoint::Keyword(s) => s.parse().unwrap_or(live_deg),
            SegmentEndpoint::Deg(d) => *d,
        }
    }
}

pub fn load(path: &Path) -> Result<NeckMotionsFile> {
    let text = std::fs::read_to_string(path)
        .with_context(|| format!("read neck-motion file {}", path.display()))?;
    serde_yaml::from_str(&text).with_context(|| format!("parse {}", path.display()))
}

impl NeckMotionsFile {
    pub fn find(&self, tag: &str) -> Option<&NeckMotion> {
        self.neck_motions.iter().find(|m| m.tag == tag)
    }

    /// Bullet list for ARM agent system prompt (neck_motion field).
    pub fn prompt_list(&self) -> String {
        if self.neck_motions.is_empty() {
            return String::new();
        }
        let lines: Vec<String> = self
            .neck_motions
            .iter()
            .map(|m| {
                let desc = m.description.as_deref().unwrap_or(&m.label);
                let tag_hint = if m.tags.is_empty() {
                    String::new()
                } else {
                    format!(" [tags: {}]", m.tags.join(", "))
                };
                format!("  - {}: {}{}", m.tag, desc, tag_hint)
            })
            .collect();
        format!(
            "Available neck motion presets (set \"neck_motion\" to a tag, or null):\n{}",
            lines.join("\n")
        )
    }
}

// ---------------------------------------------------------------------------
// Playback
// ---------------------------------------------------------------------------

fn clamp_neck(deg: i32) -> i32 {
    deg.clamp(-25, 30)
}

async fn send_neck_angle(
    write: &Arc<Mutex<OwnedWriteHalf>>,
    last_neck_deg: &Arc<AtomicI32>,
    angle_deg: i32,
) -> Result<()> {
    let c = clamp_neck(angle_deg);
    last_neck_deg.store(c, Ordering::Relaxed);
    write_ipc_locked(write, &json!({ "op": "neck_joint_state", "angle_deg": c })).await?;
    Ok(())
}

/// Play one neck motion preset; updates `last_neck_deg` after each IPC send.
pub async fn play(
    motion: &NeckMotion,
    write: &Arc<Mutex<OwnedWriteHalf>>,
    last_neck_deg: &Arc<AtomicI32>,
) {
    info!("[neck_motion] playing '{}'", motion.tag);
    let res = match &motion.kind {
        NeckMotionKind::Sequence { sequence } => play_sequence(write, last_neck_deg, sequence).await,
        NeckMotionKind::Sweep { sweep } => play_sweep(write, last_neck_deg, sweep).await,
    };
    if let Err(e) = res {
        warn!("[neck_motion] '{}' IPC error: {e:#}", motion.tag);
    } else {
        info!("[neck_motion] '{}' done", motion.tag);
    }
}

async fn play_sequence(
    write: &Arc<Mutex<OwnedWriteHalf>>,
    last_neck_deg: &Arc<AtomicI32>,
    sequence: &[SequenceStep],
) -> Result<()> {
    for step in sequence {
        send_neck_angle(write, last_neck_deg, step.angle_deg).await?;
        tokio::time::sleep(Duration::from_millis(step.delay_ms)).await;
    }
    Ok(())
}

async fn play_sweep(
    write: &Arc<Mutex<OwnedWriteHalf>>,
    last_neck_deg: &Arc<AtomicI32>,
    sweep: &SweepSpec,
) -> Result<()> {
    let step = sweep.step_deg.max(1);
    let step_ms = sweep.step_ms.max(1);

    for seg in &sweep.segments {
        let live = last_neck_deg.load(Ordering::Relaxed);
        let from = clamp_neck(seg.start.resolve_deg(live));
        let target = clamp_neck(seg.end);

        let mut cur = from;
        send_neck_angle(write, last_neck_deg, cur).await?;
        tokio::time::sleep(Duration::from_millis(step_ms)).await;

        while cur != target {
            if cur > target {
                cur = (cur - step).max(target);
            } else {
                cur = (cur + step).min(target);
            }
            send_neck_angle(write, last_neck_deg, cur).await?;
            tokio::time::sleep(Duration::from_millis(step_ms)).await;
        }
    }
    Ok(())
}
