//! Defaults aligned with innate-os / brain_client launch topics.

/// ROS 2 action name registered by innate-os `skills_action_server`.
pub const ACTION_EXECUTE_SKILL: &str = "execute_skill";
/// Rosbridge `action_type` for [`ACTION_EXECUTE_SKILL`] (`brain_messages/action/ExecuteSkill`).
pub const ACTION_TYPE_EXECUTE_SKILL: &str = "brain_messages/action/ExecuteSkill";
/// Code skill ID when `arm_draw_image_as_waypoints.py` lives under `$INNATE_OS_ROOT/skills/`
/// (see innate-os `skills_action_server._compute_skill_id`).
pub const INTERNAL_SKILL_ID_DRAW_IMAGE_WAYPOINTS: &str = "innate-os/arm_draw_image_as_waypoints";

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
    /// Unix socket path for telemetry IPC. Env: `ROBOT_GATEWAY_IPC`.
    pub ipc_telemetry: String,
    /// Unix socket path for skills IPC. Env: `ROBOT_GATEWAY_IPC_SKILLS`.
    pub ipc_skills: String,
    /// Unix socket path for planner IPC (FK/IK req-rep + nav pub/sub). Env: `ROBOT_PLANNER_IPC`.
    /// Ignored when [`Self::disable_planner_ipc`] is true (no listener; use standalone `robot-planner`).
    pub ipc_planner: String,
    /// When true, do not bind the planner socket — run `robot-planner` separately on `ROBOT_PLANNER_IPC`.
    /// Env: `ROBOT_GATEWAY_NO_PLANNER`; YAML: `ipc.disable_planner: true`.
    pub disable_planner_ipc: bool,
    /// UDP bind for binary mic PCM (`AUD1` + sample rate + s16le, or raw s16le @ 24 kHz). Env: `ROBOT_GATEWAY_AUDIO_UDP`.
    pub ipc_audio_udp: Option<String>,
    /// After brain-rot (telemetry IPC client identified via `{"op":"identify","source":"brain-rot"}`)
    /// sends arm/neck motion, conductor/unknown clients are ignored for this many seconds for those ops.
    /// Env: `ROBOT_GATEWAY_BRAIN_ROT_PRIORITY_SECS`. Set `0` to disable time-based priority.
    pub brain_rot_priority_secs: f64,
    pub topic_joints: String,
    pub topic_map: String,
    /// All compressed image topics to subscribe to (comma-separated in `ROBOT_TOPIC_IMAGES`).
    pub topic_images: Vec<String>,
    pub topic_cmd_vel: String,
    pub topic_arm_commands: String,
    pub topic_amcl_pose: Option<String>,
    /// `nav_msgs/msg/Odometry` — wheel odometry from the base (linear/angular velocity + dead-reckoning pose).
    /// Forwarded as `channel:"odom"`. Env: `ROBOT_TOPIC_ODOM`. Set to null or omit to disable.
    pub topic_odom: Option<String>,
    pub topic_available_skills: String,
    /// `std_msgs/String` — innate-os `brain_client` subscribes as `/brain/tts`.
    pub topic_brain_tts: String,
    /// `std_msgs/Int32` — head tilt in degrees; maurice head driver on `/mars/head/set_position`.
    pub topic_neck_commands: String,
    /// `std_msgs/String` — speech transcript from `micro_input` → brain_client.
    /// Gateway subscribes and forwards as `channel:"transcript"` to all IPC clients.
    pub topic_chat_in: String,
    /// When set, telemetry IPC `lidar_map_reset` calls this ROS service via rosbridge (e.g. slam_toolbox after kidnap).
    pub lidar_map_reset_service: Option<String>,
    /// Full ROS 2 service type for [`Self::lidar_map_reset_service`].
    pub lidar_map_reset_service_type: String,
    /// `std_msgs/String` — mode_manager publishes current nav mode (navigation/mapping/mapfree).
    /// Forwarded to telemetry clients as `channel:"nav_mode"`. Env: `ROBOT_TOPIC_NAV_MODE`.
    pub topic_nav_mode: String,
    /// `std_msgs/String` — mode_manager publishes JSON `{"available_maps":[...]}`.
    /// Forwarded as `channel:"nav_maps"`. Env: `ROBOT_TOPIC_NAV_MAPS`.
    pub topic_nav_available_maps: String,
    /// `std_msgs/String` — mode_manager publishes the active map name (or empty string).
    /// Forwarded as `channel:"nav_current_map"`. Env: `ROBOT_TOPIC_NAV_CURRENT_MAP`.
    pub topic_nav_current_map: String,
    /// `sensor_msgs/msg/LaserScan` — 2D lidar scan for proximity / energy field.
    /// Env: `ROBOT_TOPIC_SCAN`. Set to null or omit to disable.
    pub topic_scan: Option<String>,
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
    planner: Option<String>,
    audio_udp: Option<String>,
    #[serde(default)]
    disable_planner: bool,
    brain_rot_priority_secs: Option<f64>,
}

#[derive(Debug, Deserialize)]
struct FileTopics {
    joints: Option<String>,
    map: Option<String>,
    images: Option<Vec<String>>,
    cmd_vel: Option<String>,
    arm_commands: Option<String>,
    amcl_pose: Option<String>,
    odom: Option<String>,
    available_skills: Option<String>,
    brain_tts: Option<String>,
    neck_commands: Option<String>,
    chat_in: Option<String>,
    lidar_map_reset_service: Option<String>,
    lidar_map_reset_service_type: Option<String>,
    nav_mode: Option<String>,
    nav_available_maps: Option<String>,
    nav_current_map: Option<String>,
    scan: Option<String>,
}

impl GatewayConfig {
    fn hardcoded_defaults() -> Self {
        Self {
            robot_ws_url: normalize_robot_ws_url(""),
            ipc_telemetry: "/tmp/rg-telemetry.sock".to_string(),
            ipc_skills: "/tmp/rg-skills.sock".to_string(),
            ipc_planner: "/tmp/rg-planner.sock".to_string(),
            ipc_audio_udp: None,
            brain_rot_priority_secs: 30.0,
            disable_planner_ipc: false,
            topic_joints: "/mars/arm/state".to_string(),
            topic_map: "/map".to_string(),
            topic_images: vec![
                "/mars/main_camera/left/image_raw/compressed".to_string(),
                "/mars/arm/image_raw/compressed".to_string(),
            ],
            topic_cmd_vel: "/cmd_vel".to_string(),
            topic_arm_commands: "/mars/arm/commands".to_string(),
            topic_amcl_pose: None,
            topic_odom: None,
            topic_available_skills: "/brain/available_skills".to_string(),
            topic_brain_tts: "/brain/tts".to_string(),
            topic_neck_commands: "/mars/head/set_position".to_string(),
            topic_chat_in: "/brain/chat_in".to_string(),
            lidar_map_reset_service: Some("/slam_toolbox/clear_changes".to_string()),
            lidar_map_reset_service_type: "slam_toolbox/srv/Clear".to_string(),
            topic_nav_mode: "/nav/current_mode".to_string(),
            topic_nav_available_maps: "/nav/available_maps".to_string(),
            topic_nav_current_map: "/nav/current_map".to_string(),
            topic_scan: Some("/scan".to_string()),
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
                if let Some(s) = ipc.planner {
                    cfg.ipc_planner = s;
                }
                if ipc.disable_planner {
                    cfg.disable_planner_ipc = true;
                }
                if let Some(s) = ipc.audio_udp {
                    let s = s.trim();
                    cfg.ipc_audio_udp = if s.is_empty() {
                        None
                    } else {
                        Some(s.to_string())
                    };
                }
                if let Some(secs) = ipc.brain_rot_priority_secs {
                    cfg.brain_rot_priority_secs = secs.clamp(0.0, 86_400.0);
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
                if let Some(s) = t.odom {
                    let s = s.trim();
                    cfg.topic_odom = if s.is_empty() {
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
                if let Some(s) = t.neck_commands {
                    cfg.topic_neck_commands = s;
                }
                if let Some(s) = t.chat_in {
                    let s = s.trim();
                    if !s.is_empty() {
                        cfg.topic_chat_in = s.to_string();
                    }
                }
                if let Some(s) = t.lidar_map_reset_service {
                    let s = s.trim();
                    cfg.lidar_map_reset_service = if s.is_empty() {
                        None
                    } else {
                        Some(s.to_string())
                    };
                }
                if let Some(s) = t.lidar_map_reset_service_type {
                    let s = s.trim();
                    if !s.is_empty() {
                        cfg.lidar_map_reset_service_type = s.to_string();
                    }
                }
                if let Some(s) = t.nav_mode {
                    let s = s.trim();
                    if !s.is_empty() {
                        cfg.topic_nav_mode = s.to_string();
                    }
                }
                if let Some(s) = t.nav_available_maps {
                    let s = s.trim();
                    if !s.is_empty() {
                        cfg.topic_nav_available_maps = s.to_string();
                    }
                }
                if let Some(s) = t.nav_current_map {
                    let s = s.trim();
                    if !s.is_empty() {
                        cfg.topic_nav_current_map = s.to_string();
                    }
                }
                if let Some(s) = t.scan {
                    let s = s.trim();
                    cfg.topic_scan = if s.is_empty() {
                        None
                    } else {
                        Some(s.to_string())
                    };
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
        if let Ok(s) = std::env::var("ROBOT_PLANNER_IPC") {
            self.ipc_planner = s;
        }
        if let Ok(s) = std::env::var("ROBOT_GATEWAY_AUDIO_UDP") {
            let s = s.trim();
            self.ipc_audio_udp = if s.is_empty() {
                None
            } else {
                Some(s.to_string())
            };
        }
        if let Ok(s) = std::env::var("ROBOT_GATEWAY_BRAIN_ROT_PRIORITY_SECS") {
            if let Ok(v) = s.trim().parse::<f64>() {
                self.brain_rot_priority_secs = v.clamp(0.0, 86_400.0);
            }
        }
        if let Ok(s) = std::env::var("ROBOT_GATEWAY_NO_PLANNER") {
            let s = s.trim().to_lowercase();
            if matches!(s.as_str(), "1" | "true" | "yes" | "on") {
                self.disable_planner_ipc = true;
            } else if matches!(s.as_str(), "0" | "false" | "no" | "off" | "") {
                self.disable_planner_ipc = false;
            }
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
        if let Ok(s) = std::env::var("ROBOT_TOPIC_ODOM") {
            let s = s.trim();
            self.topic_odom = if s.is_empty() {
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
        if let Ok(s) = std::env::var("ROBOT_TOPIC_NECK_CMD") {
            self.topic_neck_commands = s;
        }
        if let Ok(s) = std::env::var("ROBOT_TOPIC_CHAT_IN") {
            let s = s.trim();
            if !s.is_empty() {
                self.topic_chat_in = s.to_string();
            }
        }
        if let Ok(s) = std::env::var("ROBOT_LIDAR_MAP_RESET_SERVICE") {
            let s = s.trim();
            self.lidar_map_reset_service = if s.is_empty() {
                None
            } else {
                Some(s.to_string())
            };
        }
        if let Ok(s) = std::env::var("ROBOT_LIDAR_MAP_RESET_SERVICE_TYPE") {
            let s = s.trim();
            if !s.is_empty() {
                self.lidar_map_reset_service_type = s.to_string();
            }
        }
        if let Ok(s) = std::env::var("ROBOT_TOPIC_NAV_MODE") {
            let s = s.trim();
            if !s.is_empty() {
                self.topic_nav_mode = s.to_string();
            }
        }
        if let Ok(s) = std::env::var("ROBOT_TOPIC_NAV_MAPS") {
            let s = s.trim();
            if !s.is_empty() {
                self.topic_nav_available_maps = s.to_string();
            }
        }
        if let Ok(s) = std::env::var("ROBOT_TOPIC_NAV_CURRENT_MAP") {
            let s = s.trim();
            if !s.is_empty() {
                self.topic_nav_current_map = s.to_string();
            }
        }
        if let Ok(s) = std::env::var("ROBOT_TOPIC_SCAN") {
            let s = s.trim();
            self.topic_scan = if s.is_empty() {
                None
            } else {
                Some(s.to_string())
            };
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
