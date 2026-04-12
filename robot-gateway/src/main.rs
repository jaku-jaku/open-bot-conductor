mod config;
mod fragment;
mod rosbridge;

use robot_planner::kinematics;
use robot_planner::planner;

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use anyhow::{Context, Result};
use clap::Parser;
use config::{
    GatewayConfig, ACTION_EXECUTE_SKILL, ACTION_TYPE_EXECUTE_SKILL,
    INTERNAL_SKILL_ID_DRAW_IMAGE_WAYPOINTS,
};
use futures_util::{SinkExt, StreamExt};
use serde::Deserialize;
use serde_json::{json, Value};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::{UnixListener, UnixStream};
use tokio::sync::{broadcast, mpsc, watch};
use tokio::time::{timeout, Duration};
use tokio_tungstenite::connect_async;
use tracing::{debug, error, info, warn};

#[derive(Parser, Debug)]
#[command(name = "robot-gateway")]
#[command(about = "Bridge rosbridge WebSocket (robot) to local TCP NDJSON IPC")]
struct Args {
    /// YAML config (default: config/robot-gateway.yaml if present). Env: ROBOT_GATEWAY_CONFIG
    #[arg(long, env = "ROBOT_GATEWAY_CONFIG")]
    config: Option<PathBuf>,

    /// WebSocket URL to rws / rosbridge (e.g. ws://192.168.1.10:9090)
    #[arg(long, env = "ROBOT_WS_URL")]
    robot_ws_url: Option<String>,

    /// TCP bind for telemetry IPC (overrides YAML / `ROBOT_GATEWAY_IPC`)
    #[arg(long, env = "ROBOT_GATEWAY_IPC")]
    ipc_telemetry: Option<String>,

    /// TCP bind for skills request/reply IPC (overrides YAML / `ROBOT_GATEWAY_IPC_SKILLS`)
    #[arg(long, env = "ROBOT_GATEWAY_IPC_SKILLS")]
    ipc_skills: Option<String>,

    /// TCP bind for planner IPC (FK/IK req-rep + nav pub/sub, overrides YAML / `ROBOT_PLANNER_IPC`)
    #[arg(long, env = "ROBOT_PLANNER_IPC")]
    ipc_planner: Option<String>,

    /// Do not bind the planner TCP port (use standalone `robot-planner` on the same `ROBOT_PLANNER_IPC` address).
    /// See also `ipc.disable_planner` in YAML and env `ROBOT_GATEWAY_NO_PLANNER`.
    #[arg(long)]
    no_planner: bool,

}

/// Selects which end-effector body axis must point toward world +Z.
#[derive(Debug, Clone, Copy, Deserialize)]
#[serde(rename_all = "snake_case")]
enum UpAxisCmd { X, Y, Z }

impl From<UpAxisCmd> for kinematics::UpAxis {
    fn from(v: UpAxisCmd) -> Self {
        match v {
            UpAxisCmd::X => kinematics::UpAxis::X,
            UpAxisCmd::Y => kinematics::UpAxis::Y,
            UpAxisCmd::Z => kinematics::UpAxis::Z,
        }
    }
}

#[derive(Debug, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
enum IpcCommand {
    CmdVel {
        linear_x: f64,
        angular_z: f64,
    },
    ArmJointState {
        position: Vec<f64>,
    },
    /// Cartesian end-effector target (metres, relative to base_link).
    /// Gateway solves IK in-process, then calls /mars/arm/goto_js_v2.
    ///
    /// `up_axis`: optional — keeps that body-frame axis pointing toward world +Z.
    ///   - omit / `null`  → position-only IK (3 DOF, most permissive)
    ///   - `"z"` → gripper Z-axis up (like holding a glass)
    ///   - `"y"` → gripper Y-axis up
    ///   - `"x"` → gripper X-axis (approach) up
    ArmCartesian {
        x: f64,
        y: f64,
        z: f64,
        #[serde(default)]
        up_axis: Option<UpAxisCmd>,
    },
    /// World-frame Cartesian target for whole-body IK (arm + mobile base).
    ///
    /// Provide the EE target in the world (map) frame and the current base pose
    /// so the gateway can solve for arm joints **and** a base displacement.
    /// The base displacement is converted to a cmd_vel and sent immediately.
    ArmCartesianWorld {
        /// EE target position in world frame (metres).
        x: f64,
        y: f64,
        z: f64,
        /// Current robot base pose in world frame.
        base_x: f64,
        base_y: f64,
        base_theta: f64,
        #[serde(default)]
        up_axis: Option<UpAxisCmd>,
    },
    /// Publish `std_msgs/String` to the configured brain TTS topic (default `/brain/tts`).
    BrainTts {
        text: String,
    },
    /// Publish `std_msgs/String` to `/brain/chat_in` — allows conductor-ui (Mac mic
    /// transcription) or other IPC clients to inject user speech text into the brain.
    ChatIn {
        text: String,
    },
    /// When false, `arm_joint_state` from IPC is ignored (safety for autonomous / brain-rot).
    SelfActiveArm {
        enabled: bool,
    },
    /// Set head (neck) tilt. `angle_deg` in degrees: negative = look down, positive = look up.
    /// Publishes `std_msgs/Int32` to the configured neck topic (default `/mars/head/set_position`).
    /// Typical range: -25 (down) to +15 (up).
    NeckJointState {
        angle_deg: i32,
    },
    /// Plan and drive the wheel base to a 2-D target on the current lidar map.
    ///
    /// Requires that the gateway has received both a map (`/map`) and a robot
    /// pose (`/amcl_pose`) via rosbridge.  The planner runs A* on the
    /// occupancy grid, smooths the path, and executes it with a pure-pursuit
    /// controller at 20 Hz.
    ///
    /// ```json
    /// {"op":"drive_to_target","x":2.5,"y":1.0}
    /// {"op":"drive_to_target","x":2.5,"y":1.0,"max_speed":0.3}
    /// ```
    DriveToTarget {
        x: f64,
        y: f64,
        #[serde(default)]
        max_speed: Option<f64>,
    },
    /// Immediately halt any active `drive_to_target` and publish a zero-velocity
    /// cmd_vel.
    CancelDrive,
    /// After a kidnap (robot moved with mapping/localization invalid): stop the base,
    /// cancel any `drive_to_target`, and call `topics.lidar_map_reset_service` (default
    /// slam_toolbox `clear_changes`) via rosbridge.
    LidarMapReset,
    /// Passthrough from `brain-rot` for conductor-ui: rebroadcast as `channel: "brain_trace"`.
    BrainTrace {
        agent: String,
        event: String,
        #[serde(default)]
        elapsed_ms: Option<f64>,
        #[serde(default)]
        model: Option<String>,
        #[serde(default)]
        detail: Option<Value>,
    },
}

#[derive(Debug, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
enum SkillsRequest {
    /// Latest latched `brain_messages/msg/AvailableSkills` from the robot (may be null if none yet).
    GetAvailableSkills { id: String },
    /// Passthrough rosbridge `call_service` (set `type` to the full ROS 2 service type).
    CallService {
        id: String,
        service: String,
        #[serde(rename = "type")]
        srv_type: Option<String>,
        args: Option<Value>,
    },
    /// Passthrough rosbridge `send_action_goal` (e.g. `execute_skill` + `brain_messages/action/ExecuteSkill`).
    SendActionGoal {
        id: String,
        action: String,
        #[serde(rename = "type")]
        action_type: String,
        goal: Value,
    },
    /// Start the innate-os drawing code skill ([`INTERNAL_SKILL_ID_DRAW_IMAGE_WAYPOINTS`]) via the same action as `send_action_goal`.
    #[serde(rename = "start_drawing_skill")]
    StartDrawingSkill { id: String },
    /// All topic names and types (requires `rosapi` + rosbridge on the robot).
    ListTopics { id: String },
    /// All service names.
    ListServices { id: String },
    /// All node names.
    ListNodes { id: String },
    /// E-STOP handled in-process by the gateway plus optional `/brain/estop` (Trigger).
    ///
    /// Actions before the reply is sent:
    ///   1. Aborts any active `drive_to_target` path follower.
    ///   2. Sends a zero-velocity `cmd_vel` to the robot via rosbridge.
    ///
    /// After that, a background task calls `/brain/estop` (innate-os `brain_client`) so
    /// running skills cancel and mobility cmd_vel is zeroed from Python; failures are logged only.
    /// Arm IPC and forearm torque are left unchanged so the arm stays powered and controllable.
    ///
    /// Reply: `{ "id": "…", "ok": true }` unless the rosbridge channel is closed
    /// (`"ok": false`, `"error": "robot channel closed"`).
    #[serde(rename = "estop")]
    EStop { id: String },
}

/// Which IPC client sent a command — used for arm-command priority.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum IpcSource {
    BrainRot,
    Conductor,
    /// Gateway-internal (drive controller, e-stop, etc.) — never filtered.
    Internal,
    Unknown,
}

impl std::fmt::Display for IpcSource {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            IpcSource::BrainRot => f.write_str("brain-rot"),
            IpcSource::Conductor => f.write_str("conductor"),
            IpcSource::Internal => f.write_str("internal"),
            IpcSource::Unknown => f.write_str("unknown"),
        }
    }
}

enum GatewayToRobot {
    IpcLine { line: String, source: IpcSource },
    BridgeJson(String),
}

/// Requests sent to the planner IPC port (9845).
///
/// Each request carries a client-chosen `id` so the reply can be correlated even
/// when multiple requests are in flight.  FK/IK ops reply synchronously before any
/// server-push line arrives.  Drive ops enqueue execution and reply immediately;
/// actual progress arrives as `channel:"drive_status"` push events.
#[derive(Debug, serde::Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
enum PlannerRequest {
    /// Forward kinematics: 6 joint angles → EE position + orientation.
    /// `{"op":"fk","id":"1","joints":[j1..j6]}`
    Fk { id: String, joints: Vec<f64> },
    /// Arm-frame position IK with optional axis-up constraint.
    /// `{"op":"ik","id":"2","x":0.30,"y":0.0,"z":0.25}`
    /// `{"op":"ik","id":"3","x":0.30,"y":0.0,"z":0.25,"up_axis":"z","seed":[0,0,0,0,0,0]}`
    Ik {
        id: String,
        x: f64, y: f64, z: f64,
        #[serde(default)]
        up_axis: Option<UpAxisCmd>,
        #[serde(default)]
        seed: Option<Vec<f64>>,
    },
    /// Whole-body IK — arm + mobile base, world frame.
    /// `{"op":"ik_whole_body","id":"4","x":1.0,"y":0.5,"z":0.3,"base_x":0.0,"base_y":0.0,"base_theta":0.0}`
    IkWholeBody {
        id: String,
        x: f64, y: f64, z: f64,
        base_x: f64, base_y: f64, base_theta: f64,
        #[serde(default)]
        up_axis: Option<UpAxisCmd>,
    },
    /// Plan and execute a drive to a 2-D map goal (requires `/map` + `/amcl_pose`).
    /// `{"op":"drive_to","id":"5","goal_x":2.5,"goal_y":1.0}`
    /// `{"op":"drive_to","id":"5","goal_x":2.5,"goal_y":1.0,"max_speed":0.3}`
    DriveTo {
        id: String,
        goal_x: f64,
        goal_y: f64,
        #[serde(default)]
        max_speed: Option<f64>,
    },
    /// Abort any active drive and publish zero cmd_vel immediately.
    /// `{"op":"cancel_drive","id":"6"}`
    CancelDrive { id: String },
    /// Query current drive state without side effects.
    /// `{"op":"get_status","id":"7"}`
    GetStatus { id: String },
}

type PendingReplies = Arc<Mutex<HashMap<String, tokio::sync::oneshot::Sender<Value>>>>;
type SkillsSnapshot = Arc<Mutex<Option<Value>>>;
type MapCache = Arc<Mutex<Option<Value>>>;
type PoseCache = Arc<Mutex<Option<planner::Pose2d>>>;
/// AbortHandle for the currently active drive-to-target task (if any).
type DriveHandle = Arc<Mutex<Option<tokio::task::AbortHandle>>>;

fn channel_for_topic(cfg: &GatewayConfig, topic: &str) -> &'static str {
    if topic == cfg.topic_joints {
        "joints"
    } else if topic == cfg.topic_map {
        "map"
    } else if cfg.topic_images.iter().any(|t| t == topic) {
        "image"
    } else if topic == cfg.topic_nav_mode {
        "nav_mode"
    } else if topic == cfg.topic_nav_available_maps {
        "nav_maps"
    } else if topic == cfg.topic_nav_current_map {
        "nav_current_map"
    } else if topic == cfg.topic_available_skills {
        "skills"
    } else if topic == cfg.topic_chat_in {
        "transcript"
    } else if cfg
        .topic_amcl_pose
        .as_ref()
        .map(|t| t == topic)
        .unwrap_or(false)
    {
        "pose"
    } else if cfg
        .topic_odom
        .as_ref()
        .map(|t| t == topic)
        .unwrap_or(false)
    {
        "odom"
    } else if cfg
        .topic_scan
        .as_ref()
        .map(|t| t == topic)
        .unwrap_or(false)
    {
        "scan"
    } else {
        "ros"
    }
}

fn wrap_telemetry(cfg: &GatewayConfig, topic: String, msg: Value) -> String {
    let channel = channel_for_topic(cfg, &topic);
    let line = json!({
        "channel": channel,
        "topic": topic,
        "msg": msg,
    });
    line.to_string() + "\n"
}

type WsWrite = futures_util::stream::SplitSink<
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>,
    tokio_tungstenite::tungstenite::Message,
>;

async fn send_handshake(write: &mut WsWrite, cfg: &GatewayConfig) -> Result<()> {
    use tokio_tungstenite::tungstenite::Message;

    let mut id = 0u64;
    let mut next_id = || {
        id += 1;
        format!("g{}", id)
    };

    macro_rules! send {
        ($v:expr) => {
            let s = serde_json::to_string(&$v)?;
            write
                .send(Message::Text(s.into()))
                .await
                .map_err(|e| anyhow::anyhow!("{e}"))?;
        };
    }

    send!(rosbridge::subscribe(
        next_id(),
        &cfg.topic_joints,
        rosbridge::MSG_JOINT_STATE
    ));
    send!(rosbridge::subscribe(
        next_id(),
        &cfg.topic_map,
        rosbridge::MSG_OCCUPANCY_GRID
    ));
    for img_topic in &cfg.topic_images {
        send!(rosbridge::subscribe_image(next_id(), img_topic));
    }
    if let Some(ref pose_topic) = cfg.topic_amcl_pose {
        send!(rosbridge::subscribe(
            next_id(),
            pose_topic,
            rosbridge::MSG_POSE_WITH_COV
        ));
    }
    if let Some(ref odom_topic) = cfg.topic_odom {
        send!(rosbridge::subscribe(
            next_id(),
            odom_topic,
            rosbridge::MSG_ODOMETRY
        ));
    }
    if let Some(ref scan_topic) = cfg.topic_scan {
        send!(rosbridge::subscribe(
            next_id(),
            scan_topic,
            rosbridge::MSG_LASER_SCAN
        ));
    }
    send!(rosbridge::subscribe(
        next_id(),
        &cfg.topic_available_skills,
        rosbridge::MSG_AVAILABLE_SKILLS
    ));
    send!(rosbridge::subscribe(
        next_id(),
        &cfg.topic_chat_in,
        rosbridge::MSG_STRING
    ));
    send!(rosbridge::subscribe(
        next_id(),
        &cfg.topic_nav_mode,
        rosbridge::MSG_STRING
    ));
    send!(rosbridge::subscribe(
        next_id(),
        &cfg.topic_nav_available_maps,
        rosbridge::MSG_STRING
    ));
    send!(rosbridge::subscribe(
        next_id(),
        &cfg.topic_nav_current_map,
        rosbridge::MSG_STRING
    ));

    send!(rosbridge::advertise(
        "adv_cmd_vel",
        &cfg.topic_cmd_vel,
        rosbridge::MSG_TWIST
    ));
    send!(rosbridge::advertise(
        "adv_arm",
        &cfg.topic_arm_commands,
        rosbridge::MSG_FLOAT64_MULTI_ARRAY
    ));
    send!(rosbridge::advertise(
        "adv_brain_tts",
        &cfg.topic_brain_tts,
        rosbridge::MSG_STRING
    ));
    send!(rosbridge::advertise(
        "adv_chat_in",
        &cfg.topic_chat_in,
        rosbridge::MSG_STRING
    ));
    send!(rosbridge::advertise(
        "adv_neck",
        &cfg.topic_neck_commands,
        rosbridge::MSG_INT32
    ));

    Ok(())
}

fn json_usize(v: &Value, key: &str) -> Option<usize> {
    v.get(key).and_then(|x| {
        x.as_u64()
            .map(|u| u as usize)
            .or_else(|| x.as_f64().map(|f| f as usize))
    })
}

const EFFORT_IMPACT_THRESHOLD: f64 = 100.0;
const IMPACT_BACKOFF_RAD: f64 = 0.08;
const IMPACT_COOLDOWN: std::time::Duration = std::time::Duration::from_millis(1000);

struct ImpactEvent {
    positions: Vec<f64>,
    efforts: Vec<f64>,
}

const ENERGY_FIELD_SECTORS: usize = 8;
const LIDAR_PROXIMITY_WARN: f64 = 0.8;
const LIDAR_PROXIMITY_CRIT: f64 = 0.3;

/// Composite proximity / collision energy field fusing arm torque, wheel
/// effort (from odometry), and lidar range data into per-sector intensities.
#[derive(Clone, serde::Serialize)]
struct EnergyField {
    /// Per-sector intensity [0..1], 8 sectors starting at front (0) going CW.
    sectors: [f64; ENERGY_FIELD_SECTORS],
    /// Normalised arm energy [0..1].
    arm_energy: f64,
    /// Normalised wheel / base energy [0..1] derived from odom velocities.
    wheel_energy: f64,
    /// Minimum lidar range per sector (metres, f64::INFINITY if no data).
    lidar_min: [f64; ENERGY_FIELD_SECTORS],
    /// Overall combined intensity [0..1].
    total: f64,
    /// "clear" | "caution" | "warning" | "critical"
    level: &'static str,
    /// True when any sector exceeds the critical threshold.
    impact_detected: bool,
}

/// Cached latest scan ranges partitioned into 8 equal-angle sectors.
#[derive(Default, Clone)]
struct ScanCache {
    sector_min: [f64; ENERGY_FIELD_SECTORS],
}

/// Cached latest base velocity from odometry.
#[derive(Default, Clone)]
struct OdomVelCache {
    linear_x: f64,
    angular_z: f64,
}

fn compute_energy_field(
    arm_efforts: &[f64],
    odom_vel: &OdomVelCache,
    scan: &ScanCache,
) -> EnergyField {
    let arm_max = arm_efforts.iter().map(|e| e.abs()).fold(0.0f64, f64::max);
    let arm_energy = (arm_max / EFFORT_IMPACT_THRESHOLD).min(1.0);

    let speed = (odom_vel.linear_x.powi(2) + (odom_vel.angular_z * 0.3).powi(2)).sqrt();
    let wheel_energy = (speed / 0.5).min(1.0);

    let mut sectors = [0.0f64; ENERGY_FIELD_SECTORS];
    let mut lidar_min = [f64::INFINITY; ENERGY_FIELD_SECTORS];
    let mut impact_detected = false;

    for i in 0..ENERGY_FIELD_SECTORS {
        lidar_min[i] = scan.sector_min[i];

        let lidar_e = if scan.sector_min[i].is_finite() {
            (1.0 - (scan.sector_min[i] / LIDAR_PROXIMITY_WARN).min(1.0)).max(0.0)
        } else {
            0.0
        };

        // Arm effort contributes most to the forward and side sectors (0..3 & 5..7)
        let arm_sector_weight = match i {
            0 => 0.8, // front
            1 | 7 => 0.6,
            2 | 6 => 0.4,
            3 | 5 => 0.2,
            _ => 0.1, // rear
        };

        // Wheel energy radiates primarily in the direction of travel
        let wheel_dir_weight = if odom_vel.linear_x > 0.01 {
            match i { 0 => 1.0, 1 | 7 => 0.6, _ => 0.15 }
        } else if odom_vel.linear_x < -0.01 {
            match i { 4 => 1.0, 3 | 5 => 0.6, _ => 0.15 }
        } else {
            0.25
        };

        let combined = (lidar_e * 0.5)
            + (arm_energy * arm_sector_weight * 0.3)
            + (wheel_energy * wheel_dir_weight * 0.2);
        sectors[i] = combined.min(1.0);

        if scan.sector_min[i].is_finite() && scan.sector_min[i] < LIDAR_PROXIMITY_CRIT {
            impact_detected = true;
        }
    }

    if arm_energy > 0.95 {
        impact_detected = true;
    }

    let total = sectors.iter().copied().fold(0.0f64, f64::max);

    let level = if impact_detected || total > 0.85 {
        "critical"
    } else if total > 0.55 {
        "warning"
    } else if total > 0.25 {
        "caution"
    } else {
        "clear"
    };

    EnergyField {
        sectors,
        arm_energy,
        wheel_energy,
        lidar_min,
        total,
        level,
        impact_detected,
    }
}

fn parse_scan_to_sectors(msg: &Value) -> ScanCache {
    let mut cache = ScanCache {
        sector_min: [f64::INFINITY; ENERGY_FIELD_SECTORS],
    };

    let angle_min = msg.get("angle_min").and_then(|v| v.as_f64()).unwrap_or(0.0);
    let angle_inc = msg.get("angle_increment").and_then(|v| v.as_f64()).unwrap_or(0.0);
    let ranges = match msg.get("ranges").and_then(|v| v.as_array()) {
        Some(r) => r,
        None => return cache,
    };
    let range_min = msg.get("range_min").and_then(|v| v.as_f64()).unwrap_or(0.05);
    let range_max = msg.get("range_max").and_then(|v| v.as_f64()).unwrap_or(30.0);

    if angle_inc.abs() < 1e-9 {
        return cache;
    }

    let sector_size = std::f64::consts::TAU / ENERGY_FIELD_SECTORS as f64;

    for (i, rv) in ranges.iter().enumerate() {
        let r = match rv.as_f64() {
            Some(r) if r >= range_min && r <= range_max => r,
            _ => continue,
        };
        // Angle relative to robot front (0 = forward, positive = CCW).
        // LaserScan angles are in the sensor frame; we map to our 8 sectors
        // where sector 0 = front, increasing CW.
        let angle = angle_min + (i as f64) * angle_inc;
        // Normalise to [0, 2π) and convert CCW → CW for our sectors.
        let cw = (-angle).rem_euclid(std::f64::consts::TAU);
        let sector = ((cw / sector_size) as usize) % ENERGY_FIELD_SECTORS;
        if r < cache.sector_min[sector] {
            cache.sector_min[sector] = r;
        }
    }

    cache
}

/// Patch non-standard JSON emitted by rosbridge so `serde_json` can parse it.
///
/// Handles three classes of problems:
///   1. Bare `NaN`, `Infinity`, `-Infinity` (Python `json.dumps(allow_nan=True)`)
///      and their lowercase variants `nan`, `inf`, `-inf`.
///   2. Elided array elements — some rosbridge builds omit non-finite values
///      entirely, producing `[1.2,,,2.7]` or `[,1.2]`.  We insert `null` for
///      every missing slot.
fn sanitize_rosbridge_json(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 64);
    let bytes = s.as_bytes();
    let len = bytes.len();
    let mut i = 0;

    while i < len {
        let b = bytes[i];

        // Skip JSON strings verbatim so we never mangle field names / values.
        if b == b'"' {
            out.push('"');
            i += 1;
            while i < len {
                let c = bytes[i];
                out.push(c as char);
                i += 1;
                if c == b'"' {
                    break;
                }
                if c == b'\\' && i < len {
                    out.push(bytes[i] as char);
                    i += 1;
                }
            }
            continue;
        }

        // --- empty array slots: `[,`  `,,`  `,]` → insert null ---------------
        if b == b'[' || b == b',' {
            out.push(b as char);
            i += 1;
            // Skip whitespace after `[` or `,`.
            while i < len && bytes[i] == b' ' {
                out.push(' ');
                i += 1;
            }
            if i < len {
                let next = bytes[i];
                // If the next meaningful char is `,` or `]` the slot is empty.
                if (b == b'[' || b == b',') && (next == b',' || next == b']') {
                    out.push_str("null");
                }
            }
            continue;
        }

        // --- -Infinity / -inf (check before positive variants) ----------------
        if b == b'-' && i + 1 < len {
            if i + 9 <= len && &s[i..i + 9] == "-Infinity" {
                out.push_str("null");
                i += 9;
                continue;
            }
            if i + 4 <= len && &s[i..i + 4] == "-inf" {
                let after = if i + 4 < len { bytes[i + 4] } else { b',' };
                if !after.is_ascii_alphanumeric() && after != b'_' {
                    out.push_str("null");
                    i += 4;
                    continue;
                }
            }
        }

        // Infinity / inf
        if b == b'I' && i + 8 <= len && &s[i..i + 8] == "Infinity" {
            out.push_str("null");
            i += 8;
            continue;
        }
        if b == b'i' && i + 3 <= len && &s[i..i + 3] == "inf" {
            let after = if i + 3 < len { bytes[i + 3] } else { b',' };
            if !after.is_ascii_alphanumeric() && after != b'_' {
                out.push_str("null");
                i += 3;
                continue;
            }
        }

        // NaN / nan
        if b == b'N' && i + 3 <= len && &s[i..i + 3] == "NaN" {
            out.push_str("null");
            i += 3;
            continue;
        }
        if b == b'n' && i + 3 <= len && &s[i..i + 3] == "nan" {
            let after = if i + 3 < len { bytes[i + 3] } else { b',' };
            if !after.is_ascii_alphanumeric() && after != b'_' {
                out.push_str("null");
                i += 3;
                continue;
            }
        }

        out.push(b as char);
        i += 1;
    }
    out
}

fn handle_ws_text(
    cfg: &GatewayConfig,
    t: &str,
    broadcast_tx: &broadcast::Sender<String>,
    image_tx: &broadcast::Sender<String>,
    joints_watch: &watch::Sender<String>,
    pose_watch: &watch::Sender<String>,
    odom_watch: &watch::Sender<String>,
    map_watch: &watch::Sender<String>,
    fragments: &mut HashMap<String, fragment::FragmentBuffer>,
    pending: &PendingReplies,
    skills_cache: &SkillsSnapshot,
    map_cache: &MapCache,
    pose_cache: &PoseCache,
    scan_cache: &mut ScanCache,
    odom_vel_cache: &mut OdomVelCache,
) -> Option<ImpactEvent> {
    let mut text = t.to_string();
    let mut impact: Option<ImpactEvent> = None;
    loop {
        let v = match serde_json::from_str::<Value>(&text) {
            Ok(v) => v,
            Err(_) => {
                // Rosbridge emits bare NaN / Infinity / -Infinity for out-of-range
                // LaserScan readings (and similar). These are valid IEEE-754 but not
                // valid JSON. Sanitize and retry before giving up.
                let sanitized = sanitize_rosbridge_json(&text);
                match serde_json::from_str::<Value>(&sanitized) {
                    Ok(v) => v,
                    Err(e) => {
                        let col = e.column().saturating_sub(1);
                        let start = col.saturating_sub(40);
                        let region: String = sanitized.chars().skip(start).take(80).collect();
                        let preview: String = text.chars().take(120).collect();
                        warn!(
                            "rosbridge: invalid JSON ({} bytes), dropping: {e} — around col {col}: {region:?} — start: {preview:?}",
                            text.len()
                        );
                        return None;
                    }
                }
            }
        };

        match v.get("op").and_then(|x| x.as_str()) {
            Some("fragment") => {
                let id = v.get("id").and_then(|x| x.as_str()).unwrap_or("");
                let num = json_usize(&v, "num").unwrap_or(0);
                let total = json_usize(&v, "total").unwrap_or(0);
                let data = v
                    .get("data")
                    .and_then(|x| x.as_str())
                    .or_else(|| v.get("msg").and_then(|x| x.as_str()))
                    .unwrap_or("");
                if let Some(complete) =
                    fragment::push_fragment(fragments, id, num, total, data)
                {
                    text = complete;
                    continue;
                }
                return None;
            }
            Some("service_response") | Some("action_result") => {
                if let Some(id) = v.get("id").and_then(|x| x.as_str()) {
                    if let Ok(mut g) = pending.lock() {
                        if let Some(tx) = g.remove(id) {
                            let _ = tx.send(v.clone());
                        }
                    }
                }
                return None;
            }
            Some("publish") => {
                let Some(topic) = v.get("topic").and_then(|x| x.as_str()) else {
                    return None;
                };
                let Some(msg) = v.get("msg").cloned() else {
                    return None;
                };
                if topic == cfg.topic_available_skills {
                    if let Ok(mut g) = skills_cache.lock() {
                        *g = Some(msg.clone());
                    }
                }
                if topic == cfg.topic_map {
                    if let Ok(mut g) = map_cache.lock() {
                        *g = Some(msg.clone());
                    }
                }
                if cfg
                    .topic_amcl_pose
                    .as_deref()
                    .map(|t| t == topic)
                    .unwrap_or(false)
                {
                    if let Some(pose) = planner::Pose2d::from_amcl(&msg) {
                        if let Ok(mut g) = pose_cache.lock() {
                            *g = Some(pose);
                        }
                    }
                }
                let channel = channel_for_topic(cfg, topic);
                if channel == "transcript" {
                    let text = msg.get("data").and_then(|v| v.as_str()).unwrap_or("");
                    info!("[CHAT_IN] 🎤 \"{text}\"");
                }

                // Cache scan data for energy field
                if channel == "scan" {
                    *scan_cache = parse_scan_to_sectors(&msg);
                }

                // Cache odom velocity for energy field
                if channel == "odom" {
                    if let Some(twist) = msg.get("twist").and_then(|t| t.get("twist")) {
                        odom_vel_cache.linear_x = twist.get("linear")
                            .and_then(|l| l.get("x"))
                            .and_then(|v| v.as_f64())
                            .unwrap_or(0.0);
                        odom_vel_cache.angular_z = twist.get("angular")
                            .and_then(|a| a.get("z"))
                            .and_then(|v| v.as_f64())
                            .unwrap_or(0.0);
                    }
                }

                // Effort-based impact detection + energy field on joint state messages
                let mut arm_efforts_vec: Vec<f64> = Vec::new();
                if channel == "joints" {
                    if let Some(efforts) = msg.get("effort").and_then(|v| v.as_array()) {
                        arm_efforts_vec = efforts.iter()
                            .filter_map(|v| v.as_f64())
                            .collect();
                        let max_eff = arm_efforts_vec.iter()
                            .map(|e| e.abs())
                            .fold(0.0f64, f64::max);
                        if max_eff > EFFORT_IMPACT_THRESHOLD {
                            let positions: Vec<f64> = msg.get("position")
                                .and_then(|v| v.as_array())
                                .map(|a| a.iter().filter_map(|v| v.as_f64()).collect())
                                .unwrap_or_default();
                            impact = Some(ImpactEvent { positions, efforts: arm_efforts_vec.clone() });
                        }
                    }

                    // Compute and broadcast energy field on every joint update
                    let field = compute_energy_field(&arm_efforts_vec, odom_vel_cache, scan_cache);
                    let field_line = json!({
                        "channel": "energy_field",
                        "sectors": field.sectors,
                        "arm_energy": field.arm_energy,
                        "wheel_energy": field.wheel_energy,
                        "lidar_min": field.lidar_min,
                        "total": field.total,
                        "level": field.level,
                        "impact_detected": field.impact_detected,
                    }).to_string() + "\n";
                    let _ = broadcast_tx.send(field_line);
                }

                // Also broadcast energy field on scan updates
                if channel == "scan" {
                    let field = compute_energy_field(&arm_efforts_vec, odom_vel_cache, scan_cache);
                    let field_line = json!({
                        "channel": "energy_field",
                        "sectors": field.sectors,
                        "arm_energy": field.arm_energy,
                        "wheel_energy": field.wheel_energy,
                        "lidar_min": field.lidar_min,
                        "total": field.total,
                        "level": field.level,
                        "impact_detected": field.impact_detected,
                    }).to_string() + "\n";
                    let _ = broadcast_tx.send(field_line);
                }

                let line = wrap_telemetry(cfg, topic.to_string(), msg);
                match channel {
                    "image" => { let _ = image_tx.send(line); }
                    "joints" => { let _ = joints_watch.send(line); }
                    "pose" => { let _ = pose_watch.send(line); }
                    "odom" => { let _ = odom_watch.send(line); }
                    "map" => { let _ = map_watch.send(line); }
                    "scan" => { /* routed via energy_field, don't flood raw scan data */ }
                    _ => { let _ = broadcast_tx.send(line); }
                }
                return impact;
            }
            _ => return None,
        }
    }
}

async fn write_cmd_vel(write: &mut WsWrite, cfg: &GatewayConfig, linear_x: f64, angular_z: f64) -> Result<()> {
    use tokio_tungstenite::tungstenite::Message;
    // No rear camera — hard-limit reverse to a tiny nudge. Prefer spin-180 + forward.
    let linear_x = linear_x.max(-0.05);
    let twist = json!({
        "linear": {"x": linear_x, "y": 0.0, "z": 0.0},
        "angular": {"x": 0.0, "y": 0.0, "z": angular_z},
    });
    let p = rosbridge::publish(
        format!("p{}", uuid::Uuid::new_v4()),
        &cfg.topic_cmd_vel,
        twist,
    );
    let s = serde_json::to_string(&p)?;
    write
        .send(Message::Text(s.into()))
        .await
        .map_err(|e| anyhow::anyhow!("{e}"))
}

async fn write_brain_tts(write: &mut WsWrite, cfg: &GatewayConfig, text: String) -> Result<()> {
    use tokio_tungstenite::tungstenite::Message;
    let msg = json!({ "data": text });
    let p = rosbridge::publish(
        format!("p{}", uuid::Uuid::new_v4()),
        &cfg.topic_brain_tts,
        msg,
    );
    let s = serde_json::to_string(&p)?;
    write
        .send(Message::Text(s.into()))
        .await
        .map_err(|e| anyhow::anyhow!("{e}"))
}

async fn write_chat_in(write: &mut WsWrite, cfg: &GatewayConfig, text: String) -> Result<()> {
    use tokio_tungstenite::tungstenite::Message;
    let msg = json!({ "data": text });
    let p = rosbridge::publish(
        format!("p{}", uuid::Uuid::new_v4()),
        &cfg.topic_chat_in,
        msg,
    );
    let s = serde_json::to_string(&p)?;
    write
        .send(Message::Text(s.into()))
        .await
        .map_err(|e| anyhow::anyhow!("{e}"))
}

async fn write_neck_position(write: &mut WsWrite, cfg: &GatewayConfig, angle_deg: i32) -> Result<()> {
    use tokio_tungstenite::tungstenite::Message;
    let msg = json!({ "data": angle_deg });
    let p = rosbridge::publish(
        format!("p{}", uuid::Uuid::new_v4()),
        &cfg.topic_neck_commands,
        msg,
    );
    let s = serde_json::to_string(&p)?;
    write
        .send(Message::Text(s.into()))
        .await
        .map_err(|e| anyhow::anyhow!("{e}"))
}

async fn write_arm_joints(write: &mut WsWrite, cfg: &GatewayConfig, position: Vec<f64>) -> Result<()> {
    use tokio_tungstenite::tungstenite::Message;
    // `std_msgs/msg/Float64MultiArray` — same as maurice `arm` on `/mars/arm/commands`.
    // One `MultiArrayDimension` so rosbridge/rclpy populate `data` consistently (empty `dim` is brittle).
    let n = position.len();
    let stride = n.max(1);
    let js = json!({
        "layout": {
            "dim": [{ "label": "", "size": n, "stride": stride }],
            "data_offset": 0
        },
        "data": position,
    });
    let p = rosbridge::publish(
        format!("p{}", uuid::Uuid::new_v4()),
        &cfg.topic_arm_commands,
        js,
    );
    let s = serde_json::to_string(&p)?;
    write
        .send(Message::Text(s.into()))
        .await
        .map_err(|e| anyhow::anyhow!("{e}"))
}

/// Pure-pursuit trajectory execution task.
///
/// Runs at 20 Hz, reading `pose_cache` and publishing `cmd_vel` via `ws_tx`.
/// The task exits when the goal is reached, the robot times out waiting for a
/// pose, or it is aborted via the `AbortHandle` returned by `tokio::spawn`.
///
/// Progress events are pushed to `planner_tx` as `channel:"drive_status"` lines.
async fn drive_task(
    waypoints: Vec<planner::Waypoint>,
    pose_cache: PoseCache,
    ws_tx: mpsc::UnboundedSender<GatewayToRobot>,
    planner_tx: broadcast::Sender<String>,
) {
    let controller = planner::PurePursuit::default();
    let path: Vec<(f64, f64)> = waypoints.iter().map(|w| (w.x, w.y)).collect();
    let speeds: Vec<f64> = waypoints.iter().map(|w| w.speed).collect();
    let total = path.len().max(1);
    let mut progress = 0usize;
    let mut no_pose_ticks = 0u32;
    // 50 ms ticks × 100 = 5 s timeout if pose never arrives
    const NO_POSE_LIMIT: u32 = 100;

    let push = |msg: serde_json::Value| {
        let line = msg.to_string() + "\n";
        let _ = planner_tx.send(line);
    };
    push(serde_json::json!({"channel": "drive_status", "state": "running", "progress": 0.0}));

    let mut ticker = tokio::time::interval(Duration::from_millis(50));
    let final_state;
    loop {
        ticker.tick().await;

        let pose = pose_cache.lock().unwrap().clone();
        match pose {
            None => {
                no_pose_ticks += 1;
                if no_pose_ticks >= NO_POSE_LIMIT {
                    warn!("drive_task: no robot pose received for 5 s — aborting");
                    final_state = "error";
                    break;
                }
                continue;
            }
            Some(p) => {
                no_pose_ticks = 0;
                let (v, w, done) = controller.control(&p, &path, &speeds, &mut progress);
                let cmd = format!(
                    r#"{{"op":"cmd_vel","linear_x":{v},"angular_z":{w}}}"#
                );
                if ws_tx.send(GatewayToRobot::IpcLine { line: cmd, source: IpcSource::Internal }).is_err() {
                    final_state = "error";
                    break;
                }
                // Push progress every 10 ticks (~0.5 s)
                if progress % 10 == 0 {
                    let pct = progress as f64 / total as f64;
                    push(serde_json::json!({"channel": "drive_status", "state": "running", "progress": pct}));
                }
                if done {
                    info!("drive_task: goal reached");
                    final_state = "done";
                    break;
                }
            }
        }
    }

    // Always send a stop command on exit
    let _ = ws_tx.send(GatewayToRobot::IpcLine {
        line: r#"{"op":"cmd_vel","linear_x":0.0,"angular_z":0.0}"#.to_string(),
        source: IpcSource::Internal,
    });
    push(serde_json::json!({"channel": "drive_status", "state": final_state, "progress": if final_state == "done" { 1.0_f64 } else { progress as f64 / total as f64 }}));
}

async fn handle_impact(
    ev: ImpactEvent,
    write: &mut WsWrite,
    cfg: &GatewayConfig,
    self_active_arm: &Arc<AtomicBool>,
    broadcast_tx: &broadcast::Sender<String>,
    last_impact_at: &mut Option<std::time::Instant>,
    impact_arm_disabled: &mut bool,
) {
    let now = std::time::Instant::now();
    if let Some(prev) = *last_impact_at {
        if now.duration_since(prev) < IMPACT_COOLDOWN {
            return;
        }
    }

    let max_eff = ev.efforts.iter().map(|e| e.abs()).fold(0.0f64, f64::max);
    warn!(
        "IMPACT DETECTED — max effort {max_eff:.1} (threshold {EFFORT_IMPACT_THRESHOLD:.0}), backing off"
    );

    // 1. Disable arm commands from brain-rot / IPC while we back off
    self_active_arm.store(false, Ordering::Relaxed);
    *impact_arm_disabled = true;
    *last_impact_at = Some(now);

    // 2. Stop the base immediately
    if let Err(e) = write_cmd_vel(write, cfg, 0.0, 0.0).await {
        error!("impact backoff cmd_vel stop: {e}");
    }

    // 3. Compute backed-off joint positions: yield in the direction of the
    //    external force (opposite to motor effort) for each overloaded joint.
    if ev.positions.len() >= 6 {
        let mut backoff = ev.positions.clone();
        for i in 0..backoff.len().min(6) {
            let eff = ev.efforts.get(i).copied().unwrap_or(0.0);
            if eff.abs() > EFFORT_IMPACT_THRESHOLD {
                backoff[i] -= eff.signum() * IMPACT_BACKOFF_RAD;
            }
        }
        if let Err(e) = write_arm_joints(write, cfg, backoff).await {
            error!("impact backoff arm_joints: {e}");
        }
    }

    // 4. Broadcast impact event on telemetry so UI / brain-rot can react
    let impact_line = json!({
        "channel": "impact",
        "max_effort": max_eff,
        "efforts": ev.efforts,
    })
    .to_string()
        + "\n";
    let _ = broadcast_tx.send(impact_line);
}

async fn robot_connection_loop(
    cfg: GatewayConfig,
    ws_rx: &mut mpsc::UnboundedReceiver<GatewayToRobot>,
    ws_tx: mpsc::UnboundedSender<GatewayToRobot>,
    broadcast_tx: broadcast::Sender<String>,
    image_tx: broadcast::Sender<String>,
    joints_watch: watch::Sender<String>,
    pose_watch: watch::Sender<String>,
    odom_watch: watch::Sender<String>,
    map_watch: watch::Sender<String>,
    pending: PendingReplies,
    skills_cache: SkillsSnapshot,
    self_active_arm: Arc<AtomicBool>,
    map_cache: MapCache,
    pose_cache: PoseCache,
    drive_handle: DriveHandle,
    planner_tx: broadcast::Sender<String>,
) -> Result<()> {
    let url = cfg.robot_ws_url.clone();
    let (ws, _) = connect_async(&url)
        .await
        .with_context(|| format!("connect WebSocket {}", url))?;
    let (mut write, mut read) = ws.split();

    send_handshake(&mut write, &cfg).await?;
    info!(
        "rosbridge handshake complete for {} ({} image topic(s): {:?}; skills topic {})",
        url,
        cfg.topic_images.len(),
        cfg.topic_images,
        cfg.topic_available_skills
    );

    let cfg_arc = std::sync::Arc::new(cfg.clone());
    let pending2 = pending.clone();
    let skills_cache2 = skills_cache.clone();
    let map_cache2 = map_cache.clone();
    let pose_cache2 = pose_cache.clone();
    let mut ros_fragments: HashMap<String, fragment::FragmentBuffer> = HashMap::new();
    let mut drive_warn_throttle = std::time::Instant::now() - std::time::Duration::from_secs(60);
    let mut last_impact_at: Option<std::time::Instant> = None;
    let mut impact_arm_disabled = false;
    let mut scan_cache = ScanCache::default();
    let mut odom_vel_cache = OdomVelCache::default();

    // Priority: timestamp of last arm/neck motion (or self_active_arm enable) from brain-rot.
    // While within `cfg.brain_rot_priority_secs`, conductor/unknown telemetry ops are suppressed.
    let mut last_brain_rot_priority_at: Option<std::time::Instant> = None;
    let pri_secs = cfg_arc.brain_rot_priority_secs;

    // In-process IK solver — no external Python node required.
    kinematics::log_rest_pose();

    loop {
        // Re-enable arm commands after impact cooldown expires
        if impact_arm_disabled {
            if let Some(t) = last_impact_at {
                if t.elapsed() >= IMPACT_COOLDOWN {
                    self_active_arm.store(true, Ordering::Relaxed);
                    impact_arm_disabled = false;
                    info!("impact cooldown expired — arm commands re-enabled");
                }
            }
        }

        tokio::select! {
            m = read.next() => {
                match m {
                    Some(Ok(tokio_tungstenite::tungstenite::Message::Text(t))) => {
                        let impact = handle_ws_text(&cfg_arc, &t, &broadcast_tx, &image_tx, &joints_watch, &pose_watch, &odom_watch, &map_watch, &mut ros_fragments, &pending2, &skills_cache2, &map_cache2, &pose_cache2, &mut scan_cache, &mut odom_vel_cache);
                        if let Some(ev) = impact {
                            handle_impact(ev, &mut write, &cfg, &self_active_arm, &broadcast_tx, &mut last_impact_at, &mut impact_arm_disabled).await;
                        }
                    }
                    Some(Ok(tokio_tungstenite::tungstenite::Message::Binary(b))) => {
                        if let Ok(s) = String::from_utf8(b.to_vec()) {
                            let impact = handle_ws_text(&cfg_arc, &s, &broadcast_tx, &image_tx, &joints_watch, &pose_watch, &odom_watch, &map_watch, &mut ros_fragments, &pending2, &skills_cache2, &map_cache2, &pose_cache2, &mut scan_cache, &mut odom_vel_cache);
                            if let Some(ev) = impact {
                                handle_impact(ev, &mut write, &cfg, &self_active_arm, &broadcast_tx, &mut last_impact_at, &mut impact_arm_disabled).await;
                            }
                        }
                    }
                    Some(Ok(tokio_tungstenite::tungstenite::Message::Ping(_))) => {}
                    Some(Ok(tokio_tungstenite::tungstenite::Message::Close(_))) => {
                        warn!("websocket closed by server");
                        return Ok(());
                    }
                    Some(Err(e)) => {
                        error!("websocket read error: {e}");
                        return Err(e.into());
                    }
                    None => {
                        warn!("websocket stream ended");
                        return Ok(());
                    }
                    _ => {}
                }
            }
            cmd = ws_rx.recv() => {
                match cmd {
                    Some(GatewayToRobot::IpcLine { line: cmd_line, source }) => {
                        let brain_rot_has_priority = pri_secs > 0.0
                            && source != IpcSource::BrainRot
                            && source != IpcSource::Internal
                            && last_brain_rot_priority_at
                                .map(|t| t.elapsed().as_secs_f64() < pri_secs)
                                .unwrap_or(false);

                        match serde_json::from_str::<IpcCommand>(&cmd_line) {
                            Ok(IpcCommand::CmdVel { linear_x, angular_z }) => {
                                match write_cmd_vel(&mut write, &cfg, linear_x, angular_z).await {
                                    Ok(()) => {
                                        info!(
                                            "IPC cmd_vel -> {} linear_x={} angular_z={}",
                                            cfg.topic_cmd_vel, linear_x, angular_z
                                        );
                                    }
                                    Err(e) => error!("write cmd_vel: {e}"),
                                }
                            }
                            Ok(IpcCommand::ArmCartesian { x, y, z, up_axis }) => {
                                if source == IpcSource::BrainRot {
                                    last_brain_rot_priority_at = Some(std::time::Instant::now());
                                } else if brain_rot_has_priority {
                                    debug!("arm_cartesian from {source} dropped (brain-rot has priority)");
                                    continue;
                                }
                                if !self_active_arm.load(Ordering::Relaxed) {
                                    continue;
                                }
                                let up = up_axis.map(kinematics::UpAxis::from);
                                let joints = match kinematics::ik_pos([x, y, z], up, None) {
                                    Ok(j) => j,
                                    Err(e) => {
                                        warn!("arm_cartesian IK: {e}");
                                        continue;
                                    }
                                };
                                info!(
                                    "arm_cartesian: IK solved ({up_axis:?}) \
                                     [{:.3}, {:.3}, {:.3}, {:.3}, {:.3}, {:.3}]",
                                    joints[0], joints[1], joints[2],
                                    joints[3], joints[4], joints[5]
                                );
                                // Spawn task: call goto_js_v2 for smooth SCHEDULED trajectory.
                                let pending_clone = pending.clone();
                                let ws_tx_clone = ws_tx.clone();
                                tokio::spawn(async move {
                                    const N: usize = 6;
                                    let reply = skills_ipc_rosbridge_call(
                                        "arm_cartesian_goto".to_string(),
                                        &pending_clone,
                                        &ws_tx_clone,
                                        |rid| rosbridge::call_service(
                                            rid,
                                            "/mars/arm/goto_js_v2",
                                            Some("maurice_msgs/srv/GotoJS"),
                                            Some(json!({
                                                "data": {
                                                    "layout": {
                                                        "dim": [{"label": "", "size": N, "stride": N}],
                                                        "data_offset": 0
                                                    },
                                                    "data": joints
                                                },
                                                "time": 3.0
                                            })),
                                        ),
                                        10,
                                    )
                                    .await;
                                    if reply.get("ok").and_then(|v| v.as_bool()).unwrap_or(false) {
                                        info!("arm_cartesian: goto_js_v2 succeeded");
                                    } else {
                                        warn!(
                                            "arm_cartesian: goto_js_v2 failed: {}",
                                            reply.get("error").and_then(|v| v.as_str()).unwrap_or("unknown")
                                        );
                                    }
                                });
                            }
                            Ok(IpcCommand::ArmCartesianWorld {
                                x, y, z, base_x, base_y, base_theta, up_axis,
                            }) => {
                                if source == IpcSource::BrainRot {
                                    last_brain_rot_priority_at = Some(std::time::Instant::now());
                                } else if brain_rot_has_priority {
                                    debug!("arm_cartesian_world from {source} dropped (brain-rot has priority)");
                                    continue;
                                }
                                if !self_active_arm.load(Ordering::Relaxed) {
                                    continue;
                                }
                                let up = up_axis.map(kinematics::UpAxis::from);
                                let base_pose = [base_x, base_y, base_theta];
                                let wb = match kinematics::ik_whole_body(
                                    [x, y, z], base_pose, up, None,
                                ) {
                                    Ok(s) => s,
                                    Err(e) => {
                                        warn!("arm_cartesian_world WB IK: {e}");
                                        continue;
                                    }
                                };
                                let joints = wb.arm_joints;
                                let (lx, az) = kinematics::base_delta_to_cmd_vel(
                                    wb.base_delta, base_theta, 1.0,
                                );
                                info!(
                                    "arm_cartesian_world: WB IK solved ({up:?}) \
                                     joints=[{:.3},{:.3},{:.3},{:.3},{:.3},{:.3}] \
                                     base_delta=[fwd={:.3},dth={:.3}] cmd_vel=({lx:.3},{az:.3})",
                                    joints[0], joints[1], joints[2],
                                    joints[3], joints[4], joints[5],
                                    wb.base_delta[0], wb.base_delta[1],
                                );
                                // Send base motion first, then arm
                                if lx.abs() > 1e-3 || az.abs() > 1e-3 {
                                    if let Err(e) = write_cmd_vel(&mut write, &cfg, lx, az).await {
                                        warn!("arm_cartesian_world cmd_vel: {e}");
                                    }
                                }
                                let pending_clone = pending.clone();
                                let ws_tx_clone = ws_tx.clone();
                                tokio::spawn(async move {
                                    const N: usize = 6;
                                    let reply = skills_ipc_rosbridge_call(
                                        "arm_cartesian_world_goto".to_string(),
                                        &pending_clone,
                                        &ws_tx_clone,
                                        |rid| rosbridge::call_service(
                                            rid,
                                            "/mars/arm/goto_js_v2",
                                            Some("maurice_msgs/srv/GotoJS"),
                                            Some(json!({
                                                "data": {
                                                    "layout": {
                                                        "dim": [{"label": "", "size": N, "stride": N}],
                                                        "data_offset": 0
                                                    },
                                                    "data": joints
                                                },
                                                "time": 3.0
                                            })),
                                        ),
                                        10,
                                    )
                                    .await;
                                    if !reply.get("ok").and_then(|v| v.as_bool()).unwrap_or(false) {
                                        warn!(
                                            "arm_cartesian_world: goto_js_v2 failed: {}",
                                            reply.get("error").and_then(|v| v.as_str()).unwrap_or("?")
                                        );
                                    }
                                });
                            }
                            Ok(IpcCommand::ArmJointState { position }) => {
                                if source == IpcSource::BrainRot {
                                    last_brain_rot_priority_at = Some(std::time::Instant::now());
                                } else if brain_rot_has_priority {
                                    debug!("arm_joint_state from {source} dropped (brain-rot has priority)");
                                    continue;
                                }
                                if !self_active_arm.load(Ordering::Relaxed) {
                                    continue;
                                }
                                let n = position.len();
                                let preview: String = format!("{position:?}")
                                    .chars()
                                    .take(96)
                                    .collect();
                                match write_arm_joints(&mut write, &cfg, position).await {
                                    Ok(()) => {
                                        info!(
                                            "IPC arm_joint_state -> {} ({} joints): {}",
                                            cfg.topic_arm_commands, n, preview
                                        );
                                    }
                                    Err(e) => error!("write arm: {e}"),
                                }
                            }
                            Ok(IpcCommand::SelfActiveArm { enabled }) => {
                                if source == IpcSource::BrainRot {
                                    if enabled {
                                        last_brain_rot_priority_at = Some(std::time::Instant::now());
                                    }
                                    self_active_arm.store(enabled, Ordering::Relaxed);
                                    info!("IPC self_active_arm = {enabled} from {source}");
                                } else if brain_rot_has_priority {
                                    debug!("self_active_arm from {source} dropped (brain-rot has priority)");
                                } else {
                                    self_active_arm.store(enabled, Ordering::Relaxed);
                                    info!("IPC self_active_arm = {enabled} from {source}");
                                }
                            }
                            Ok(IpcCommand::BrainTts { text }) => {
                                let preview: String = text.chars().take(80).collect();
                                info!(
                                    "IPC brain_tts -> {} ({} chars): {:?}",
                                    cfg.topic_brain_tts,
                                    text.len(),
                                    preview
                                );
                                if let Err(e) = write_brain_tts(&mut write, &cfg, text).await {
                                    error!("write brain_tts: {e}");
                                }
                            }
                            Ok(IpcCommand::ChatIn { text }) => {
                                let preview: String = text.chars().take(80).collect();
                                info!(
                                    "IPC chat_in -> {} ({} chars): {:?}",
                                    cfg.topic_chat_in,
                                    text.len(),
                                    preview
                                );
                                if let Err(e) = write_chat_in(&mut write, &cfg, text).await {
                                    error!("write chat_in: {e}");
                                }
                            }
                            Ok(IpcCommand::NeckJointState { angle_deg }) => {
                                if source == IpcSource::BrainRot {
                                    last_brain_rot_priority_at = Some(std::time::Instant::now());
                                } else if brain_rot_has_priority {
                                    debug!("neck_joint_state from {source} dropped (brain-rot has priority)");
                                    continue;
                                }
                                match write_neck_position(&mut write, &cfg, angle_deg).await {
                                    Ok(()) => {
                                        info!(
                                            "IPC neck_joint_state -> {} angle_deg={angle_deg}",
                                            cfg.topic_neck_commands
                                        );
                                    }
                                    Err(e) => error!("write neck: {e}"),
                                }
                            }
                            Ok(IpcCommand::DriveToTarget { x, y, max_speed }) => {
                                // Cancel any in-flight drive task first
                                if let Some(h) = drive_handle.lock().unwrap().take() {
                                    h.abort();
                                }

                                let map_val = map_cache.lock().unwrap().clone();
                                let pose_val = pose_cache.lock().unwrap().clone();

                                match (map_val, pose_val) {
                                    (None, _) => {
                                        if drive_warn_throttle.elapsed() >= std::time::Duration::from_secs(10) {
                                            warn!("drive_to_target: no map available — is /map publishing?");
                                            drive_warn_throttle = std::time::Instant::now();
                                        }
                                    }
                                    (_, None) => {
                                        if drive_warn_throttle.elapsed() >= std::time::Duration::from_secs(10) {
                                            warn!("drive_to_target: no pose available — is amcl_pose configured?");
                                            drive_warn_throttle = std::time::Instant::now();
                                        }
                                    }
                                    (Some(map_val), Some(pose)) => {
                                        // Robot radius 0.25 m — inflates walls in the planner
                                        match planner::OccGrid::from_ros(&map_val, 0.25) {
                                            None => warn!("drive_to_target: failed to parse OccupancyGrid"),
                                            Some(grid) => {
                                                let speed = max_speed.unwrap_or(0.18).clamp(0.05, 1.0);
                                                match planner::plan(&grid, &pose, x, y, speed, 0.25) {
                                                    Err(e) => warn!("drive_to_target: planning failed: {e}"),
                                    Ok(waypoints) => {
                                        info!(
                                            "drive_to_target: {} waypoints to ({x:.2},{y:.2}) \
                                             max_speed={speed:.2} m/s",
                                            waypoints.len()
                                        );
                                        // Push planned path to all telemetry clients so
                                        // the UI can draw it on the map immediately.
                                        let path_pts: Vec<serde_json::Value> = waypoints
                                            .iter()
                                            .map(|w| json!({"x": w.x, "y": w.y, "speed": w.speed}))
                                            .collect();
                                        let nav_line = json!({
                                            "channel": "nav_path",
                                            "topic": "/nav/path",
                                            "msg": {
                                                "waypoints": path_pts,
                                                "goal": {"x": x, "y": y},
                                                "max_speed": speed,
                                            }
                                        })
                                        .to_string()
                                            + "\n";
                                        let _ = broadcast_tx.send(nav_line.clone());
                                        // Push to planner clients too
                                        let _ = planner_tx.send(json!({
                                            "channel": "nav_path",
                                            "waypoints": path_pts,
                                            "goal": {"x": x, "y": y},
                                            "max_speed": speed,
                                        }).to_string() + "\n");
                                                        let jh = tokio::spawn(drive_task(
                                                            waypoints,
                                                            pose_cache.clone(),
                                                            ws_tx.clone(),
                                                            planner_tx.clone(),
                                                        ));
                                                        *drive_handle.lock().unwrap() = Some(jh.abort_handle());
                                                    }
                                                }
                                            }
                                        }
                                    }
                                }
                            }
                            Ok(IpcCommand::CancelDrive) => {
                                let handle_opt = drive_handle.lock().unwrap().take();
                                if let Some(h) = handle_opt {
                                    h.abort();
                                    // Publish an immediate stop
                                    if let Err(e) = write_cmd_vel(&mut write, &cfg, 0.0, 0.0).await {
                                        error!("cancel_drive stop: {e}");
                                    }
                                    // Clear the path overlay on all UI clients
                                    let clear_line = json!({
                                        "channel": "nav_path",
                                        "topic": "/nav/path",
                                        "msg": { "waypoints": [], "goal": null }
                                    })
                                    .to_string()
                                        + "\n";
                                    let _ = broadcast_tx.send(clear_line);
                                    // Clear on planner clients and send cancelled status
                                    let _ = planner_tx.send(
                                        json!({"channel": "nav_path", "waypoints": [], "goal": null})
                                            .to_string() + "\n"
                                    );
                                    let _ = planner_tx.send(
                                        json!({"channel": "drive_status", "state": "cancelled", "progress": 0.0})
                                            .to_string() + "\n"
                                    );
                                    info!("drive_to_target: cancelled");
                                }
                            }
                            Ok(IpcCommand::BrainTrace {
                                agent,
                                event,
                                elapsed_ms,
                                model,
                                detail,
                            }) => {
                                let mut msg = json!({
                                    "agent": agent,
                                    "event": event,
                                });
                                if let Some(ms) = elapsed_ms {
                                    msg["elapsed_ms"] = json!(ms);
                                }
                                if let Some(m) = model {
                                    msg["model"] = json!(m);
                                }
                                if let Some(d) = detail {
                                    msg["detail"] = d;
                                }
                                let line = json!({
                                    "channel": "brain_trace",
                                    "topic": "/brain/trace",
                                    "msg": msg,
                                })
                                .to_string()
                                    + "\n";
                                let _ = broadcast_tx.send(line);
                                debug!("IPC brain_trace -> UI: {agent} {event}");
                            }
                            Ok(IpcCommand::LidarMapReset) => {
                                if let Err(e) = write_cmd_vel(&mut write, &cfg, 0.0, 0.0).await {
                                    error!("lidar_map_reset: cmd_vel stop: {e}");
                                }
                                let handle_opt = drive_handle.lock().unwrap().take();
                                if let Some(h) = handle_opt {
                                    h.abort();
                                    let clear_line = json!({
                                        "channel": "nav_path",
                                        "topic": "/nav/path",
                                        "msg": { "waypoints": [], "goal": null }
                                    })
                                    .to_string()
                                        + "\n";
                                    let _ = broadcast_tx.send(clear_line);
                                    let _ = planner_tx.send(
                                        json!({"channel": "nav_path", "waypoints": [], "goal": null})
                                            .to_string() + "\n"
                                    );
                                    let _ = planner_tx.send(
                                        json!({"channel": "drive_status", "state": "cancelled", "progress": 0.0})
                                            .to_string() + "\n"
                                    );
                                    info!("lidar_map_reset: cancelled active drive");
                                }
                                if let Some(ref svc) = cfg.lidar_map_reset_service {
                                    let svc = svc.clone();
                                    let typ = cfg.lidar_map_reset_service_type.clone();
                                    let pending_clone = pending.clone();
                                    let ws_tx_clone = ws_tx.clone();
                                    tokio::spawn(async move {
                                        let reply = skills_ipc_rosbridge_call(
                                            "lidar_map_reset".to_string(),
                                            &pending_clone,
                                            &ws_tx_clone,
                                            |rid| {
                                                rosbridge::call_service(
                                                    rid,
                                                    &svc,
                                                    Some(typ.as_str()),
                                                    Some(json!({})),
                                                )
                                            },
                                            60,
                                        )
                                        .await;
                                        if reply.get("ok").and_then(|v| v.as_bool()).unwrap_or(false) {
                                            info!("lidar_map_reset: {svc} ok");
                                        } else {
                                            warn!(
                                                "lidar_map_reset: {svc} failed: {}",
                                                reply.get("error").and_then(|v| v.as_str()).unwrap_or("?")
                                            );
                                        }
                                    });
                                } else {
                                    info!("lidar_map_reset: no lidar_map_reset_service configured — base stopped only");
                                }
                            }
                            Err(e) => {
                                let preview: String = cmd_line.chars().take(120).collect();
                                warn!("bad IPC command JSON ({source}, {} bytes): {e} — {preview:?}", cmd_line.len());
                            }
                        }
                    }
                    Some(GatewayToRobot::BridgeJson(s)) => {
                        use tokio_tungstenite::tungstenite::Message;
                        if let Err(e) = write.send(Message::Text(s.into())).await {
                            error!("write rosbridge JSON: {e}");
                        }
                    }
                    None => return Ok(()),
                }
            }
        }
    }
}


async fn handle_ipc_client(
    stream: UnixStream,
    mut broadcast_rx: broadcast::Receiver<String>,
    mut image_rx: broadcast::Receiver<String>,
    mut joints_rx: watch::Receiver<String>,
    mut pose_rx: watch::Receiver<String>,
    mut odom_rx: watch::Receiver<String>,
    mut map_rx: watch::Receiver<String>,
    ws_tx: mpsc::UnboundedSender<GatewayToRobot>,
    broadcast_tx: broadcast::Sender<String>,
) {
    let (r, w) = stream.into_split();
    let mut reader = BufReader::new(r);
    let mut line = String::new();
    let mut source = IpcSource::Unknown;

    // Decouple socket writes from the select loop: messages go into a bounded
    // channel and a dedicated writer task drains them.  If the consumer is slow
    // the channel fills up and we drop messages instead of stalling the loop
    // (which would cause broadcast Lagged drops upstream).
    let (write_tx, mut write_rx) = mpsc::channel::<String>(64);
    let writer_handle = tokio::spawn(async move {
        let mut w = w;
        while let Some(msg) = write_rx.recv().await {
            if w.write_all(msg.as_bytes()).await.is_err() {
                break;
            }
        }
    });

    loop {
        tokio::select! {
            recv = broadcast_rx.recv() => {
                match recv {
                    Ok(msg) => {
                        if write_tx.try_send(msg).is_err() { continue; }
                    }
                    Err(broadcast::error::RecvError::Lagged(_)) => continue,
                    Err(broadcast::error::RecvError::Closed) => break,
                }
            }
            recv = image_rx.recv() => {
                match recv {
                    Ok(msg) => {
                        if write_tx.try_send(msg).is_err() { continue; }
                    }
                    Err(broadcast::error::RecvError::Lagged(_)) => continue,
                    Err(broadcast::error::RecvError::Closed) => break,
                }
            }
            Ok(()) = joints_rx.changed() => {
                let msg = joints_rx.borrow_and_update().clone();
                if !msg.is_empty() { let _ = write_tx.try_send(msg); }
            }
            Ok(()) = pose_rx.changed() => {
                let msg = pose_rx.borrow_and_update().clone();
                if !msg.is_empty() { let _ = write_tx.try_send(msg); }
            }
            Ok(()) = odom_rx.changed() => {
                let msg = odom_rx.borrow_and_update().clone();
                if !msg.is_empty() { let _ = write_tx.try_send(msg); }
            }
            Ok(()) = map_rx.changed() => {
                let msg = map_rx.borrow_and_update().clone();
                if !msg.is_empty() { let _ = write_tx.try_send(msg); }
            }
            r = reader.read_line(&mut line) => {
                match r {
                    Ok(0) => break,
                    Ok(_) => {
                        let trimmed = line.trim();
                        if !trimmed.is_empty() {
                            // Intercept audio_chunk: re-broadcast as channel:"audio"
                            // so other IPC clients (e.g. brain-rot) receive the raw PCM.
                            // Audio chunks are never forwarded to rosbridge.
                            if trimmed.contains("\"audio_chunk\"") {
                                if let Ok(v) = serde_json::from_str::<Value>(trimmed) {
                                    if v.get("op").and_then(|x| x.as_str()) == Some("audio_chunk") {
                                        let relay = json!({
                                            "channel": "audio",
                                            "sample_rate": v.get("sample_rate").cloned().unwrap_or(Value::Null),
                                            "data": v.get("data").cloned().unwrap_or(Value::Null),
                                        }).to_string() + "\n";
                                        let _ = broadcast_tx.send(relay);
                                        line.clear();
                                        continue;
                                    }
                                }
                            }
                            // Intercept identify ops: set source for priority tagging.
                            if trimmed.contains("\"identify\"") {
                                if let Ok(v) = serde_json::from_str::<Value>(trimmed) {
                                    if v.get("op").and_then(|x| x.as_str()) == Some("identify") {
                                        source = match v.get("source").and_then(|x| x.as_str()) {
                                            Some("brain-rot" | "brain_rot") => IpcSource::BrainRot,
                                            Some("conductor") => IpcSource::Conductor,
                                            _ => IpcSource::Unknown,
                                        };
                                        info!("IPC client identified as {source}");
                                        line.clear();
                                        continue;
                                    }
                                }
                            }
                            if !trimmed.starts_with('{') {
                                debug!("IPC: dropping non-JSON line ({} bytes) from {source}", trimmed.len());
                                line.clear();
                                continue;
                            }
                            if ws_tx.send(GatewayToRobot::IpcLine { line: trimmed.to_string(), source }).is_err() {
                                break;
                            }
                        }
                        line.clear();
                    }
                    Err(_) => break,
                }
            }
        }
    }
    drop(write_tx);
    let _ = writer_handle.await;
}

/// `send_action_goal` with a 300s timeout (matches `SendActionGoal` / innate-os long-running skills).
async fn skills_ipc_send_action_goal(
    correlation_id: String,
    pending: &PendingReplies,
    ws_tx: &mpsc::UnboundedSender<GatewayToRobot>,
    action: &str,
    action_type: &str,
    goal: Value,
) -> Value {
    let rid = format!("ipc_{}", uuid::Uuid::new_v4());
    let (tx, rx) = tokio::sync::oneshot::channel();
    pending.lock().unwrap().insert(rid.clone(), tx);
    let ag = rosbridge::send_action_goal(&rid, action, action_type, goal);
    match serde_json::to_string(&ag) {
        Err(e) => {
            pending.lock().unwrap().remove(&rid);
            json!({"id": correlation_id, "ok": false, "error": e.to_string()})
        }
        Ok(call_json) => {
            if ws_tx.send(GatewayToRobot::BridgeJson(call_json)).is_err() {
                pending.lock().unwrap().remove(&rid);
                json!({"id": correlation_id, "ok": false, "error": "robot channel closed"})
            } else {
                match timeout(Duration::from_secs(300), rx).await {
                    Ok(Ok(ros)) => json!({"id": correlation_id, "ok": true, "ros": ros}),
                    Ok(Err(_)) => {
                        pending.lock().unwrap().remove(&rid);
                        json!({"id": correlation_id, "ok": false, "error": "reply dropped"})
                    }
                    Err(_) => {
                        pending.lock().unwrap().remove(&rid);
                        json!({"id": correlation_id, "ok": false, "error": "timeout"})
                    }
                }
            }
        }
    }
}

async fn skills_ipc_rosbridge_call(
    correlation_id: String,
    pending: &PendingReplies,
    ws_tx: &mpsc::UnboundedSender<GatewayToRobot>,
    make: impl FnOnce(String) -> Value,
    timeout_secs: u64,
) -> Value {
    let rid = format!("ipc_{}", uuid::Uuid::new_v4());
    let (tx, rx) = tokio::sync::oneshot::channel();
    pending.lock().unwrap().insert(rid.clone(), tx);
    let call = make(rid.clone());
    match serde_json::to_string(&call) {
        Err(e) => {
            pending.lock().unwrap().remove(&rid);
            json!({"id": correlation_id, "ok": false, "error": e.to_string()})
        }
        Ok(call_json) => {
            if ws_tx.send(GatewayToRobot::BridgeJson(call_json)).is_err() {
                pending.lock().unwrap().remove(&rid);
                json!({"id": correlation_id, "ok": false, "error": "robot channel closed"})
            } else {
                match timeout(Duration::from_secs(timeout_secs), rx).await {
                    Ok(Ok(ros)) => json!({"id": correlation_id, "ok": true, "ros": ros}),
                    Ok(Err(_)) => {
                        pending.lock().unwrap().remove(&rid);
                        json!({"id": correlation_id, "ok": false, "error": "reply dropped"})
                    }
                    Err(_) => {
                        pending.lock().unwrap().remove(&rid);
                        json!({"id": correlation_id, "ok": false, "error": "timeout"})
                    }
                }
            }
        }
    }
}

async fn handle_skills_client(
    stream: UnixStream,
    ws_tx: mpsc::UnboundedSender<GatewayToRobot>,
    pending: PendingReplies,
    skills_cache: SkillsSnapshot,
    drive_handle: DriveHandle,
) {
    let (r, mut w) = stream.into_split();
    let mut reader = BufReader::new(r);
    let mut line = String::new();

    loop {
        line.clear();
        if reader.read_line(&mut line).await.is_err() {
            break;
        }
        if line.trim().is_empty() {
            continue;
        }
        let req: SkillsRequest = match serde_json::from_str(line.trim()) {
            Ok(r) => r,
            Err(e) => {
                let err = json!({"ok": false, "error": format!("invalid JSON: {e}")});
                let line = serde_json::to_string(&err).unwrap_or_else(|_| "{}".to_string());
                if w.write_all(format!("{line}\n").as_bytes()).await.is_err() {
                    break;
                }
                continue;
            }
        };

        let reply = match req {
            SkillsRequest::GetAvailableSkills { id } => {
                let msg = skills_cache.lock().unwrap().clone();
                json!({"id": id, "ok": true, "msg": msg})
            }
            SkillsRequest::CallService {
                id,
                service,
                srv_type,
                args,
            } => {
                skills_ipc_rosbridge_call(
                    id,
                    &pending,
                    &ws_tx,
                    |rid| rosbridge::call_service(rid, &service, srv_type.as_deref(), args),
                    60,
                )
                .await
            }
            SkillsRequest::ListTopics { id } => {
                skills_ipc_rosbridge_call(
                    id,
                    &pending,
                    &ws_tx,
                    rosbridge::rosapi_list_topics,
                    30,
                )
                .await
            }
            SkillsRequest::ListServices { id } => {
                skills_ipc_rosbridge_call(
                    id,
                    &pending,
                    &ws_tx,
                    rosbridge::rosapi_list_services,
                    30,
                )
                .await
            }
            SkillsRequest::ListNodes { id } => {
                skills_ipc_rosbridge_call(
                    id,
                    &pending,
                    &ws_tx,
                    rosbridge::rosapi_list_nodes,
                    30,
                )
                .await
            }
            SkillsRequest::SendActionGoal {
                id,
                action,
                action_type,
                goal,
            } => {
                skills_ipc_send_action_goal(id, &pending, &ws_tx, &action, &action_type, goal).await
            }
            SkillsRequest::StartDrawingSkill { id } => {
                skills_ipc_send_action_goal(
                    id,
                    &pending,
                    &ws_tx,
                    ACTION_EXECUTE_SKILL,
                    ACTION_TYPE_EXECUTE_SKILL,
                    json!({
                        "skill_type": INTERNAL_SKILL_ID_DRAW_IMAGE_WAYPOINTS,
                        "inputs": "{}"
                    }),
                )
                .await
            }
            SkillsRequest::EStop { id } => {
                // 1. Abort any active drive-to-target path follower.
                let handle_opt = drive_handle.lock().unwrap().take();
                if let Some(h) = handle_opt {
                    h.abort();
                    info!("estop: drive_to_target aborted");
                }
                // 2. Publish a zero-velocity cmd_vel to the robot (base stop only; arm IPC unchanged).
                let stop_cmd = r#"{"op":"cmd_vel","linear_x":0.0,"angular_z":0.0}"#.to_string();
                if ws_tx.send(GatewayToRobot::IpcLine { line: stop_cmd, source: IpcSource::Internal }).is_err() {
                    warn!("estop: ws_tx channel closed");
                    json!({"id": id, "ok": false, "error": "robot channel closed"})
                } else {
                    info!("estop: zero cmd_vel sent (base stop)");
                    // 3. innate-os `brain_client` exposes `/brain/estop` (std_srvs/Trigger): cancel
                    // skills and zero cmd_vel from Python — without this, running skills can keep
                    // publishing after the gateway cmd_vel.
                    let ws_brain = ws_tx.clone();
                    let pend_brain = pending.clone();
                    tokio::spawn(async move {
                        let reply = skills_ipc_rosbridge_call(
                            "brain_estop".to_string(),
                            &pend_brain,
                            &ws_brain,
                            |rid| {
                                rosbridge::call_service(
                                    rid,
                                    "/brain/estop",
                                    Some("std_srvs/srv/Trigger"),
                                    Some(json!({})),
                                )
                            },
                            5,
                        )
                        .await;
                        if reply.get("ok").and_then(|v| v.as_bool()).unwrap_or(false) {
                            info!("estop: /brain/estop acknowledged");
                        } else {
                            warn!(
                                "estop: /brain/estop unavailable or failed: {}",
                                reply
                                    .get("error")
                                    .and_then(|v| v.as_str())
                                    .unwrap_or("unknown")
                            );
                        }
                    });
                    json!({"id": id, "ok": true})
                }
            }
        };

        let out = serde_json::to_string(&reply).unwrap_or_else(|_| "{}".to_string());
        if w.write_all(format!("{out}\n").as_bytes()).await.is_err() {
            break;
        }
    }
}

// ── Planner IPC (port 9845) ────────────────────────────────────────────────────

/// Handle a single request line from a planner IPC client.
///
/// FK and IK are computed inline (pure Rust, no shared state).
/// Drive ops access shared state directly and return the planner result.
async fn handle_planner_request(
    line: &str,
    ws_tx: &mpsc::UnboundedSender<GatewayToRobot>,
    map_cache: &MapCache,
    pose_cache: &PoseCache,
    drive_handle: &DriveHandle,
    telemetry_tx: &broadcast::Sender<String>,
    planner_tx: &broadcast::Sender<String>,
) -> Value {
    let req: PlannerRequest = match serde_json::from_str(line) {
        Ok(r) => r,
        Err(e) => return json!({"ok": false, "error": format!("invalid JSON: {e}")}),
    };

    match req {
        PlannerRequest::Fk { id, joints } => {
            if joints.len() != 6 {
                return json!({"id": id, "ok": false, "error": "joints must be exactly 6 elements"});
            }
            let j: [f64; 6] = joints.try_into().unwrap();
            match kinematics::fk(&j) {
                Ok((pos, rpy)) => json!({"id": id, "ok": true, "pos": pos, "rpy": rpy}),
                Err(e) => json!({"id": id, "ok": false, "error": e.to_string()}),
            }
        }

        PlannerRequest::Ik { id, x, y, z, up_axis, seed } => {
            let up = up_axis.map(kinematics::UpAxis::from);
            let seed_arr: Option<[f64; 6]> = seed.and_then(|v| v.try_into().ok());
            match kinematics::ik_pos([x, y, z], up, seed_arr) {
                Ok(j) => json!({"id": id, "ok": true, "joints": j}),
                Err(e) => json!({"id": id, "ok": false, "error": e.to_string()}),
            }
        }

        PlannerRequest::IkWholeBody { id, x, y, z, base_x, base_y, base_theta, up_axis } => {
            let up = up_axis.map(kinematics::UpAxis::from);
            match kinematics::ik_whole_body([x, y, z], [base_x, base_y, base_theta], up, None) {
                Ok(sol) => json!({
                    "id": id, "ok": true,
                    "arm_joints": sol.arm_joints,
                    "base_delta": sol.base_delta,
                }),
                Err(e) => json!({"id": id, "ok": false, "error": e.to_string()}),
            }
        }

        PlannerRequest::DriveTo { id, goal_x, goal_y, max_speed } => {
            // Abort any in-flight drive task first
            if let Some(h) = drive_handle.lock().unwrap().take() {
                h.abort();
            }

            let map_val = map_cache.lock().unwrap().clone();
            let pose_val = pose_cache.lock().unwrap().clone();

            match (map_val, pose_val) {
                (None, _) => json!({"id": id, "ok": false, "error": "no map available — is /map publishing?"}),
                (_, None) => json!({"id": id, "ok": false, "error": "no pose available — is /amcl_pose configured?"}),
                (Some(map_val), Some(pose)) => {
                    let speed = max_speed.unwrap_or(0.30).clamp(0.05, 1.0);
                    match planner::OccGrid::from_ros(&map_val, 0.25) {
                        None => json!({"id": id, "ok": false, "error": "failed to parse OccupancyGrid"}),
                        Some(grid) => {
                            match planner::plan(&grid, &pose, goal_x, goal_y, speed, 0.40) {
                                Err(e) => json!({"id": id, "ok": false, "error": format!("planning failed: {e}")}),
                                Ok(waypoints) => {
                                    let path_pts: Vec<Value> = waypoints
                                        .iter()
                                        .map(|w| json!({"x": w.x, "y": w.y}))
                                        .collect();
                                    let wp_json: Vec<Value> = waypoints
                                        .iter()
                                        .map(|w| json!({"x": w.x, "y": w.y, "speed": w.speed}))
                                        .collect();
                                    let count = waypoints.len();

                                    // Push nav_path to telemetry clients (conductor-ui backward compat)
                                    let _ = telemetry_tx.send(json!({
                                        "channel": "nav_path",
                                        "topic": "/nav/path",
                                        "msg": {
                                            "waypoints": path_pts.clone(),
                                            "goal": {"x": goal_x, "y": goal_y},
                                            "max_speed": speed,
                                        }
                                    }).to_string() + "\n");

                                    // Push nav_path to planner clients
                                    let _ = planner_tx.send(json!({
                                        "channel": "nav_path",
                                        "waypoints": path_pts,
                                        "goal": {"x": goal_x, "y": goal_y},
                                        "max_speed": speed,
                                    }).to_string() + "\n");

                                    info!(
                                        "planner IPC drive_to: {} waypoints to ({goal_x:.2},{goal_y:.2}) \
                                         max_speed={speed:.2} m/s",
                                        count
                                    );

                                    let jh = tokio::spawn(drive_task(
                                        waypoints,
                                        pose_cache.clone(),
                                        ws_tx.clone(),
                                        planner_tx.clone(),
                                    ));
                                    *drive_handle.lock().unwrap() = Some(jh.abort_handle());

                                    json!({"id": id, "ok": true, "waypoints": wp_json, "count": count})
                                }
                            }
                        }
                    }
                }
            }
        }

        PlannerRequest::CancelDrive { id } => {
            let handle_opt = drive_handle.lock().unwrap().take();
            if let Some(h) = handle_opt {
                h.abort();
                // Stop the robot
                let _ = ws_tx.send(GatewayToRobot::IpcLine {
                    line: r#"{"op":"cmd_vel","linear_x":0.0,"angular_z":0.0}"#.to_string(),
                    source: IpcSource::Internal,
                });
                // Clear nav_path on telemetry and planner clients
                let _ = telemetry_tx.send(json!({
                    "channel": "nav_path", "topic": "/nav/path",
                    "msg": {"waypoints": [], "goal": null}
                }).to_string() + "\n");
                let _ = planner_tx.send(json!({
                    "channel": "nav_path", "waypoints": [], "goal": null
                }).to_string() + "\n");
                let _ = planner_tx.send(json!({
                    "channel": "drive_status", "state": "cancelled", "progress": 0.0
                }).to_string() + "\n");
                info!("planner IPC cancel_drive");
            }
            json!({"id": id, "ok": true})
        }

        PlannerRequest::GetStatus { id } => {
            let is_running = drive_handle.lock().unwrap().is_some();
            json!({"id": id, "ok": true, "state": if is_running { "running" } else { "idle" }})
        }
    }
}

/// Serve a single planner IPC client.
///
/// The connection is fully **bidirectional**:
/// - Client → server: one JSON request line at a time; server replies immediately.
/// - Server → client: unsolicited push lines for `channel:"drive_status"` and
///   `channel:"nav_path"` events (from `planner_rx`).
///
/// FK and IK requests are handled in-process with the `robot-planner` library.
/// Drive ops share state with the gateway via `map_cache`, `pose_cache`, and
/// `drive_handle` so they are consistent with the telemetry IPC drive commands.
async fn handle_planner_client(
    stream: UnixStream,
    mut planner_rx: broadcast::Receiver<String>,
    ws_tx: mpsc::UnboundedSender<GatewayToRobot>,
    map_cache: MapCache,
    pose_cache: PoseCache,
    drive_handle: DriveHandle,
    telemetry_tx: broadcast::Sender<String>,
    planner_tx: broadcast::Sender<String>,
) {
    let (r, mut w) = stream.into_split();
    let mut reader = BufReader::new(r);
    let mut req_line = String::new();

    loop {
        req_line.clear();
        tokio::select! {
            push = planner_rx.recv() => {
                match push {
                    Ok(msg) => {
                        if w.write_all(msg.as_bytes()).await.is_err() { break; }
                    }
                    Err(broadcast::error::RecvError::Lagged(_)) => continue,
                    Err(broadcast::error::RecvError::Closed) => break,
                }
            }
            r = reader.read_line(&mut req_line) => {
                match r {
                    Ok(0) => break,
                    Ok(_) => {
                        let trimmed = req_line.trim().to_string();
                        if trimmed.is_empty() { continue; }
                        let reply = handle_planner_request(
                            &trimmed,
                            &ws_tx,
                            &map_cache,
                            &pose_cache,
                            &drive_handle,
                            &telemetry_tx,
                            &planner_tx,
                        ).await;
                        let out = serde_json::to_string(&reply)
                            .unwrap_or_else(|_| "{}".to_string());
                        if w.write_all(format!("{out}\n").as_bytes()).await.is_err() {
                            break;
                        }
                    }
                    Err(_) => break,
                }
            }
        }
    }
}

#[tokio::main]
async fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::from_default_env()
                .add_directive("robot_gateway=info".parse().unwrap()),
        )
        .init();

    let args = Args::parse();
    let mut cfg = GatewayConfig::load(args.config.as_deref())?;
    if let Some(u) = args.robot_ws_url {
        cfg.robot_ws_url = u;
    }
    cfg.robot_ws_url = config::normalize_robot_ws_url(&cfg.robot_ws_url);
    if let Some(s) = args.ipc_telemetry {
        cfg.ipc_telemetry = s;
    }
    if let Some(s) = args.ipc_skills {
        cfg.ipc_skills = s;
    }
    if let Some(s) = args.ipc_planner {
        cfg.ipc_planner = s;
    }
    if args.no_planner {
        cfg.disable_planner_ipc = true;
    }

    let pending: PendingReplies = Arc::new(Mutex::new(HashMap::new()));
    let skills_cache: SkillsSnapshot = Arc::new(Mutex::new(None));
    let map_cache: MapCache = Arc::new(Mutex::new(None));
    let pose_cache: PoseCache = Arc::new(Mutex::new(None));
    let drive_handle: DriveHandle = Arc::new(Mutex::new(None));

    // Telemetry channel: skills, nav events, etc. — moderate capacity, ordered delivery.
    let (broadcast_tx, _) = broadcast::channel::<String>(128);
    // Image channel: moderate capacity so transient consumer stalls don't immediately
    // drop frames.  Lagged receivers still skip to the newest frame.
    let (image_tx, _) = broadcast::channel::<String>(32);
    // Watch channels for high-rate "latest matters" topics: consumers always see
    // the most recent value, never queue stale intermediate samples.
    let (joints_watch_tx, _) = watch::channel::<String>(String::new());
    let (pose_watch_tx, _) = watch::channel::<String>(String::new());
    let (odom_watch_tx, _) = watch::channel::<String>(String::new());
    let (map_watch_tx, _) = watch::channel::<String>(String::new());
    // Planner channel: drive_status + nav_path events for planner IPC clients.
    let (planner_tx, _) = broadcast::channel::<String>(64);
    let (ws_tx, mut ws_rx) = mpsc::unbounded_channel::<GatewayToRobot>();

    let self_active_arm = Arc::new(AtomicBool::new(false));

    let cfg_robot = cfg.clone();
    let bcast_robot = broadcast_tx.clone();
    let img_robot = image_tx.clone();
    let joints_w_robot = joints_watch_tx.clone();
    let pose_w_robot = pose_watch_tx.clone();
    let odom_w_robot = odom_watch_tx.clone();
    let map_w_robot = map_watch_tx.clone();
    let pend_robot = pending.clone();
    let cache_robot = skills_cache.clone();
    let sa_robot = self_active_arm.clone();
    let ws_tx_robot = ws_tx.clone();
    let map_robot = map_cache.clone();
    let pose_robot = pose_cache.clone();
    let drive_robot = drive_handle.clone();
    let planner_tx_robot = planner_tx.clone();
    tokio::spawn(async move {
        loop {
            match robot_connection_loop(
                cfg_robot.clone(),
                &mut ws_rx,
                ws_tx_robot.clone(),
                bcast_robot.clone(),
                img_robot.clone(),
                joints_w_robot.clone(),
                pose_w_robot.clone(),
                odom_w_robot.clone(),
                map_w_robot.clone(),
                pend_robot.clone(),
                cache_robot.clone(),
                sa_robot.clone(),
                map_robot.clone(),
                pose_robot.clone(),
                drive_robot.clone(),
                planner_tx_robot.clone(),
            )
            .await
            {
                Ok(()) => warn!("robot connection loop ended, reconnecting in 2s"),
                Err(e) => error!("robot connection error: {e:?}; reconnecting in 2s"),
            }
            // Drain any stale commands queued while disconnected so they are
            // not replayed on the next connection (safety: old cmd_vel /
            // arm_joint_state must never execute after a reconnect).
            let mut drained = 0usize;
            while ws_rx.try_recv().is_ok() {
                drained += 1;
            }
            if drained > 0 {
                warn!("discarded {drained} stale IPC command(s) queued during disconnect");
            }
            tokio::time::sleep(std::time::Duration::from_secs(2)).await;
        }
    });

    let _ = std::fs::remove_file(&cfg.ipc_telemetry);
    let listener = UnixListener::bind(&cfg.ipc_telemetry)
        .with_context(|| format!("bind telemetry IPC {}", cfg.ipc_telemetry))?;
    let planner_log = if cfg.disable_planner_ipc {
        "disabled (standalone robot-planner may use ROBOT_PLANNER_IPC)".to_string()
    } else {
        cfg.ipc_planner.clone()
    };
    info!(
        "telemetry IPC on {} | skills IPC on {} | planner IPC on {} | robot {}",
        cfg.ipc_telemetry, cfg.ipc_skills, planner_log, cfg.robot_ws_url
    );

    let broadcast_tx2 = broadcast_tx.clone();
    let image_tx2 = image_tx.clone();
    let joints_w2 = joints_watch_tx.clone();
    let pose_w2 = pose_watch_tx.clone();
    let odom_w2 = odom_watch_tx.clone();
    let map_w2 = map_watch_tx.clone();
    let ws_tx2 = ws_tx.clone();
    tokio::spawn(async move {
        loop {
            match listener.accept().await {
                Ok((stream, _addr)) => {
                    info!("telemetry IPC client connected");
                    let rx = broadcast_tx2.subscribe();
                    let img_rx = image_tx2.subscribe();
                    let j_rx = joints_w2.subscribe();
                    let p_rx = pose_w2.subscribe();
                    let o_rx = odom_w2.subscribe();
                    let m_rx = map_w2.subscribe();
                    let tx = ws_tx2.clone();
                    let bcast_tx = broadcast_tx2.clone();
                    tokio::spawn(handle_ipc_client(stream, rx, img_rx, j_rx, p_rx, o_rx, m_rx, tx, bcast_tx));
                }
                Err(e) => {
                    error!("accept error: {e}");
                    tokio::time::sleep(std::time::Duration::from_secs(1)).await;
                }
            }
        }
    });

    let _ = std::fs::remove_file(&cfg.ipc_skills);
    let skills_listener = UnixListener::bind(&cfg.ipc_skills)
        .with_context(|| format!("bind skills IPC {}", cfg.ipc_skills))?;
    let ws_tx3 = ws_tx.clone();
    let pend3 = pending.clone();
    let cache3 = skills_cache.clone();
    let drive3 = drive_handle.clone();
    tokio::spawn(async move {
        loop {
            match skills_listener.accept().await {
                Ok((stream, _addr)) => {
                    info!("skills IPC client connected");
                    let tx = ws_tx3.clone();
                    let p = pend3.clone();
                    let c = cache3.clone();
                    let dh = drive3.clone();
                    tokio::spawn(handle_skills_client(stream, tx, p, c, dh));
                }
                Err(e) => {
                    error!("skills accept error: {e}");
                    tokio::time::sleep(std::time::Duration::from_secs(1)).await;
                }
            }
        }
    });

    // ── Planner IPC listener (optional; standalone `robot-planner` may bind instead) ──
    if !cfg.disable_planner_ipc {
        let _ = std::fs::remove_file(&cfg.ipc_planner);
        let planner_listener = UnixListener::bind(&cfg.ipc_planner)
            .with_context(|| format!("bind planner IPC {}", cfg.ipc_planner))?;
        let ws_tx4 = ws_tx.clone();
        let map4 = map_cache.clone();
        let pose4 = pose_cache.clone();
        let drive4 = drive_handle.clone();
        let bcast4 = broadcast_tx.clone();
        let planner_tx4 = planner_tx.clone();
        tokio::spawn(async move {
            loop {
                match planner_listener.accept().await {
                    Ok((stream, _addr)) => {
                        info!("planner IPC client connected");
                        let rx = planner_tx4.subscribe();
                        let tx = ws_tx4.clone();
                        let mc = map4.clone();
                        let pc = pose4.clone();
                        let dh = drive4.clone();
                        let bt = bcast4.clone();
                        let pt = planner_tx4.clone();
                        tokio::spawn(handle_planner_client(stream, rx, tx, mc, pc, dh, bt, pt));
                    }
                    Err(e) => {
                        error!("planner accept error: {e}");
                        tokio::time::sleep(std::time::Duration::from_secs(1)).await;
                    }
                }
            }
        });
    } else {
        info!("planner IPC listener not started (--no-planner / ipc.disable_planner / ROBOT_GATEWAY_NO_PLANNER)");
    }

    tokio::signal::ctrl_c().await?;
    info!("shutting down");
    Ok(())
}

// NOTE: kinematics and planner modules are provided by the `robot-planner` workspace crate.
// brain-rot and conductor-ui can connect to the planner IPC socket (default /tmp/rg-planner.sock)
// to query FK/IK and control navigation independently of the telemetry IPC.

#[cfg(test)]
mod sanitize_tests {
    use super::sanitize_rosbridge_json;

    #[test]
    fn nan_infinity() {
        assert_eq!(
            sanitize_rosbridge_json(r#"[NaN,Infinity,-Infinity,1.5]"#),
            r#"[null,null,null,1.5]"#
        );
    }

    #[test]
    fn lowercase_nan_inf() {
        assert_eq!(
            sanitize_rosbridge_json(r#"[nan,inf,-inf,2.0]"#),
            r#"[null,null,null,2.0]"#
        );
    }

    #[test]
    fn empty_slots() {
        assert_eq!(
            sanitize_rosbridge_json(r#"[,1.2,,3.4,,,5.6,]"#),
            r#"[null,1.2,null,3.4,null,null,5.6,null]"#
        );
    }

    #[test]
    fn does_not_mangle_strings() {
        let input = r#"{"nanosec":123,"frame_id":"infinity_NaN"}"#;
        assert_eq!(sanitize_rosbridge_json(input), input);
    }

    #[test]
    fn mixed() {
        assert_eq!(
            sanitize_rosbridge_json(r#"[1.0,,NaN,,-Infinity,2.0]"#),
            r#"[1.0,null,null,null,null,2.0]"#
        );
    }
}
