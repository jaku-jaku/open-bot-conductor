//! Defaults aligned with innate-os / brain_client launch topics.

use std::path::Path;

use anyhow::{Context, Result};
use serde::Deserialize;

/// Turn `192.168.1.10`, `192.168.1.10:9090`, or full `ws://…` / `wss://…` into a WebSocket URL.
/// Default rosbridge port is **9090** when omitted.
pub fn normalize_robot_ws_url(s: &str) -> String {
    let s = s.trim();
    if s.is_empty() {
        return "ws://127.0.0.1:9090".to_string();
    }
    if s.starts_with("ws://") || s.starts_with("wss://") {
        return s.to_string();
    }
    // Shorthand: host or IPv4 host:port (not IPv6 — use full ws://[::1]:9090 for that)
    if s.contains(':') && s.matches(':').count() == 1 && !s.starts_with('[') {
        format!("ws://{s}")
    } else if !s.contains(':') {
        format!("ws://{s}:9090")
    } else {
        format!("ws://{s}")
    }
}

#[derive(Clone, Debug)]
pub struct GatewayConfig {
    pub robot_ws_url: String,
    pub ipc_telemetry: String,
    pub ipc_skills: String,
    pub topic_joints: String,
    pub topic_map: String,
    /// All compressed image topics to subscribe to (comma-separated in `ROBOT_TOPIC_IMAGES`).
    pub topic_images: Vec<String>,
    pub topic_cmd_vel: String,
    pub topic_arm_commands: String,
    pub topic_amcl_pose: Option<String>,
    pub topic_available_skills: String,
    /// `std_msgs/String` — innate-os `brain_client` subscribes as `/brain/tts`.
    pub topic_brain_tts: String,
}

#[derive(Debug, Deserialize)]
struct FileRoot {
    robot_ws_url: Option<String>,
    ipc: Option<FileIpc>,
    topics: Option<FileTopics>,
}

#[derive(Debug, Deserialize)]
struct FileIpc {
    telemetry: Option<String>,
    skills: Option<String>,
}

#[derive(Debug, Deserialize)]
struct FileTopics {
    joints: Option<String>,
    map: Option<String>,
    images: Option<Vec<String>>,
    cmd_vel: Option<String>,
    arm_commands: Option<String>,
    amcl_pose: Option<String>,
    available_skills: Option<String>,
    brain_tts: Option<String>,
}

impl GatewayConfig {
    fn hardcoded_defaults() -> Self {
        Self {
            robot_ws_url: normalize_robot_ws_url(""),
            ipc_telemetry: "127.0.0.1:9842".to_string(),
            ipc_skills: "127.0.0.1:9843".to_string(),
            topic_joints: "/mars/arm/state".to_string(),
            topic_map: "/map".to_string(),
            topic_images: vec![
                "/mars/main_camera/left/image_raw/compressed".to_string(),
                "/mars/arm/image_raw/compressed".to_string(),
            ],
            topic_cmd_vel: "/cmd_vel".to_string(),
            topic_arm_commands: "/mars/arm/commands2".to_string(),
            topic_amcl_pose: None,
            topic_available_skills: "/brain/available_skills".to_string(),
            topic_brain_tts: "/brain/tts".to_string(),
        }
    }

    /// Merge `config/robot-gateway.yaml` (if present), then apply `ROBOT_*` env overrides.
    /// If `cli_config` is set, that file must exist.
    pub fn load(cli_config: Option<&Path>) -> Result<Self> {
        let mut cfg = Self::hardcoded_defaults();
        let path: Option<std::path::PathBuf> = if let Some(p) = cli_config {
            if !p.exists() {
                anyhow::bail!("--config {}: not found", p.display());
            }
            Some(p.to_path_buf())
        } else {
            let p = std::path::Path::new("config/robot-gateway.yaml");
            p.exists().then(|| p.to_path_buf())
        };
        if let Some(p) = path {
            let raw = std::fs::read_to_string(&p)
                .with_context(|| format!("read {}", p.display()))?;
            let file: FileRoot = serde_yaml::from_str(&raw)
                .with_context(|| format!("parse YAML {}", p.display()))?;
            if let Some(u) = file.robot_ws_url {
                cfg.robot_ws_url = normalize_robot_ws_url(&u);
            }
            if let Some(ipc) = file.ipc {
                if let Some(s) = ipc.telemetry {
                    cfg.ipc_telemetry = s;
                }
                if let Some(s) = ipc.skills {
                    cfg.ipc_skills = s;
                }
            }
            if let Some(t) = file.topics {
                if let Some(s) = t.joints {
                    cfg.topic_joints = s;
                }
                if let Some(s) = t.map {
                    cfg.topic_map = s;
                }
                if let Some(v) = t.images {
                    if !v.is_empty() {
                        cfg.topic_images = v;
                    }
                }
                if let Some(s) = t.cmd_vel {
                    cfg.topic_cmd_vel = s;
                }
                if let Some(s) = t.arm_commands {
                    cfg.topic_arm_commands = s;
                }
                if let Some(s) = t.amcl_pose {
                    let s = s.trim();
                    cfg.topic_amcl_pose = if s.is_empty() {
                        None
                    } else {
                        Some(s.to_string())
                    };
                }
                if let Some(s) = t.available_skills {
                    cfg.topic_available_skills = s;
                }
                if let Some(s) = t.brain_tts {
                    cfg.topic_brain_tts = s;
                }
            }
        }
        cfg.apply_env_overrides();
        Ok(cfg)
    }

    fn apply_env_overrides(&mut self) {
        if let Ok(s) = std::env::var("ROBOT_WS_URL") {
            if !s.trim().is_empty() {
                self.robot_ws_url = normalize_robot_ws_url(&s);
            }
        }
        if let Ok(s) = std::env::var("ROBOT_GATEWAY_IPC")
            .or_else(|_| std::env::var("ROBOT_GATEWAY_IPC_TELEMETRY"))
        {
            self.ipc_telemetry = s;
        }
        if let Ok(s) = std::env::var("ROBOT_GATEWAY_IPC_SKILLS") {
            self.ipc_skills = s;
        }
        if let Ok(s) = std::env::var("ROBOT_TOPIC_JOINTS") {
            self.topic_joints = s;
        }
        if let Ok(s) = std::env::var("ROBOT_TOPIC_MAP") {
            self.topic_map = s;
        }
        if let Ok(s) = std::env::var("ROBOT_TOPIC_IMAGES") {
            let v: Vec<String> = s
                .split(',')
                .map(|t| t.trim().to_string())
                .filter(|t| !t.is_empty())
                .collect();
            if !v.is_empty() {
                self.topic_images = v;
            }
        } else if let Ok(s) = std::env::var("ROBOT_TOPIC_IMAGE") {
            self.topic_images = vec![s];
        }
        if let Ok(s) = std::env::var("ROBOT_TOPIC_CMD_VEL") {
            self.topic_cmd_vel = s;
        }
        if let Ok(s) = std::env::var("ROBOT_TOPIC_ARM_CMD") {
            self.topic_arm_commands = s;
        }
        if let Ok(s) = std::env::var("ROBOT_TOPIC_AMCL_POSE") {
            let s = s.trim();
            self.topic_amcl_pose = if s.is_empty() {
                None
            } else {
                Some(s.to_string())
            };
        }
        if let Ok(s) = std::env::var("ROBOT_TOPIC_AVAILABLE_SKILLS") {
            self.topic_available_skills = s;
        }
        if let Ok(s) = std::env::var("ROBOT_TOPIC_BRAIN_TTS") {
            self.topic_brain_tts = s;
        }
    }

    /// Same as [`Self::load`] without a YAML file (env overrides only).
    #[allow(dead_code)]
    pub fn from_env() -> Self {
        let mut cfg = Self::hardcoded_defaults();
        cfg.apply_env_overrides();
        cfg
    }
}

#[cfg(test)]
mod tests {
    use super::normalize_robot_ws_url;

    #[test]
    fn normalize_bare_ipv4() {
        assert_eq!(
            normalize_robot_ws_url("192.168.50.2"),
            "ws://192.168.50.2:9090"
        );
    }

    #[test]
    fn normalize_host_port() {
        assert_eq!(
            normalize_robot_ws_url("192.168.50.2:9090"),
            "ws://192.168.50.2:9090"
        );
    }

    #[test]
    fn normalize_passthrough_ws() {
        assert_eq!(
            normalize_robot_ws_url("ws://10.0.0.1:9090"),
            "ws://10.0.0.1:9090"
        );
    }
}
