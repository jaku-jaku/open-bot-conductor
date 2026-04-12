mod config;
mod fragment;
mod rosbridge;

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use anyhow::{Context, Result};
use clap::Parser;
use config::GatewayConfig;
use futures_util::{SinkExt, StreamExt};
use serde::Deserialize;
use serde_json::{json, Value};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{broadcast, mpsc};
use tokio::time::{timeout, Duration};
use tokio_tungstenite::connect_async;
use tracing::{error, info, warn};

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
    /// Publish `std_msgs/String` to the configured brain TTS topic (default `/brain/tts`).
    BrainTts {
        text: String,
    },
    /// When false, `arm_joint_state` from IPC is ignored (safety for autonomous / brain-rot).
    SelfActiveArm {
        enabled: bool,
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
    /// All topic names and types (requires `rosapi` + rosbridge on the robot).
    ListTopics { id: String },
    /// All service names.
    ListServices { id: String },
    /// All node names.
    ListNodes { id: String },
}

enum GatewayToRobot {
    IpcLine(String),
    BridgeJson(String),
}

type PendingReplies = Arc<Mutex<HashMap<String, tokio::sync::oneshot::Sender<Value>>>>;
type SkillsSnapshot = Arc<Mutex<Option<Value>>>;

fn channel_for_topic(cfg: &GatewayConfig, topic: &str) -> &'static str {
    if topic == cfg.topic_joints {
        "joints"
    } else if topic == cfg.topic_map {
        "map"
    } else if cfg.topic_images.iter().any(|t| t == topic) {
        "image"
    } else if topic == cfg.topic_available_skills {
        "skills"
    } else if cfg
        .topic_amcl_pose
        .as_ref()
        .map(|t| t == topic)
        .unwrap_or(false)
    {
        "pose"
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
        send!(rosbridge::subscribe(
            next_id(),
            img_topic,
            rosbridge::MSG_COMPRESSED_IMAGE
        ));
    }
    if let Some(ref pose_topic) = cfg.topic_amcl_pose {
        send!(rosbridge::subscribe(
            next_id(),
            pose_topic,
            rosbridge::MSG_POSE_WITH_COV
        ));
    }
    send!(rosbridge::subscribe(
        next_id(),
        &cfg.topic_available_skills,
        rosbridge::MSG_AVAILABLE_SKILLS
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

    Ok(())
}

fn json_usize(v: &Value, key: &str) -> Option<usize> {
    v.get(key).and_then(|x| {
        x.as_u64()
            .map(|u| u as usize)
            .or_else(|| x.as_f64().map(|f| f as usize))
    })
}

fn handle_ws_text(
    cfg: &GatewayConfig,
    t: &str,
    broadcast_tx: &broadcast::Sender<String>,
    fragments: &mut HashMap<String, fragment::FragmentBuffer>,
    pending: &PendingReplies,
    skills_cache: &SkillsSnapshot,
) {
    let mut text = t.to_string();
    loop {
        let Ok(v) = serde_json::from_str::<Value>(&text) else {
            return;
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
                return;
            }
            Some("service_response") | Some("action_result") => {
                if let Some(id) = v.get("id").and_then(|x| x.as_str()) {
                    if let Ok(mut g) = pending.lock() {
                        if let Some(tx) = g.remove(id) {
                            let _ = tx.send(v.clone());
                        }
                    }
                }
                return;
            }
            Some("publish") => {
                let Some(topic) = v.get("topic").and_then(|x| x.as_str()) else {
                    return;
                };
                let Some(msg) = v.get("msg").cloned() else {
                    return;
                };
                if topic == cfg.topic_available_skills {
                    if let Ok(mut g) = skills_cache.lock() {
                        *g = Some(msg.clone());
                    }
                }
                let line = wrap_telemetry(cfg, topic.to_string(), msg);
                let _ = broadcast_tx.send(line);
                return;
            }
            _ => return,
        }
    }
}

async fn write_cmd_vel(write: &mut WsWrite, cfg: &GatewayConfig, linear_x: f64, angular_z: f64) -> Result<()> {
    use tokio_tungstenite::tungstenite::Message;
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

async fn robot_connection_loop(
    cfg: GatewayConfig,
    ws_rx: &mut mpsc::UnboundedReceiver<GatewayToRobot>,
    broadcast_tx: broadcast::Sender<String>,
    pending: PendingReplies,
    skills_cache: SkillsSnapshot,
    self_active_arm: Arc<AtomicBool>,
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
    let mut ros_fragments: HashMap<String, fragment::FragmentBuffer> = HashMap::new();

    loop {
        tokio::select! {
            m = read.next() => {
                match m {
                    Some(Ok(tokio_tungstenite::tungstenite::Message::Text(t))) => {
                        handle_ws_text(&cfg_arc, &t, &broadcast_tx, &mut ros_fragments, &pending2, &skills_cache2);
                    }
                    Some(Ok(tokio_tungstenite::tungstenite::Message::Binary(b))) => {
                        if let Ok(s) = String::from_utf8(b.to_vec()) {
                            handle_ws_text(&cfg_arc, &s, &broadcast_tx, &mut ros_fragments, &pending2, &skills_cache2);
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
                    Some(GatewayToRobot::IpcLine(cmd_line)) => {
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
                            Ok(IpcCommand::ArmJointState { position }) => {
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
                                self_active_arm.store(enabled, Ordering::Relaxed);
                                info!("IPC self_active_arm = {enabled} (arm_joint_state from IPC {})", if enabled { "applied" } else { "blocked" });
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
                            Err(e) => warn!("bad IPC command JSON: {e}"),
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
    stream: TcpStream,
    mut broadcast_rx: broadcast::Receiver<String>,
    ws_tx: mpsc::UnboundedSender<GatewayToRobot>,
) {
    let (r, mut w) = stream.into_split();
    let mut reader = BufReader::new(r);
    let mut line = String::new();

    loop {
        tokio::select! {
            recv = broadcast_rx.recv() => {
                match recv {
                    Ok(msg) => {
                        if w.write_all(msg.as_bytes()).await.is_err() {
                            break;
                        }
                    }
                    Err(broadcast::error::RecvError::Lagged(_)) => continue,
                    Err(broadcast::error::RecvError::Closed) => break,
                }
            }
            r = reader.read_line(&mut line) => {
                match r {
                    Ok(0) => break,
                    Ok(_) => {
                        let trimmed = line.trim();
                        if !trimmed.is_empty() && ws_tx.send(GatewayToRobot::IpcLine(trimmed.to_string())).is_err() {
                            break;
                        }
                        line.clear();
                    }
                    Err(_) => break,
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
    stream: TcpStream,
    ws_tx: mpsc::UnboundedSender<GatewayToRobot>,
    pending: PendingReplies,
    skills_cache: SkillsSnapshot,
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
                let rid = format!("ipc_{}", uuid::Uuid::new_v4());
                let (tx, rx) = tokio::sync::oneshot::channel();
                pending.lock().unwrap().insert(rid.clone(), tx);
                let ag = rosbridge::send_action_goal(&rid, &action, &action_type, goal);
                match serde_json::to_string(&ag) {
                    Err(e) => {
                        pending.lock().unwrap().remove(&rid);
                        json!({"id": id, "ok": false, "error": e.to_string()})
                    }
                    Ok(call_json) => {
                        if ws_tx.send(GatewayToRobot::BridgeJson(call_json)).is_err() {
                            pending.lock().unwrap().remove(&rid);
                            json!({"id": id, "ok": false, "error": "robot channel closed"})
                        } else {
                            match timeout(Duration::from_secs(300), rx).await {
                                Ok(Ok(ros)) => json!({"id": id, "ok": true, "ros": ros}),
                                Ok(Err(_)) => {
                                    pending.lock().unwrap().remove(&rid);
                                    json!({"id": id, "ok": false, "error": "reply dropped"})
                                }
                                Err(_) => {
                                    pending.lock().unwrap().remove(&rid);
                                    json!({"id": id, "ok": false, "error": "timeout"})
                                }
                            }
                        }
                    }
                }
            }
        };

        let out = serde_json::to_string(&reply).unwrap_or_else(|_| "{}".to_string());
        if w.write_all(format!("{out}\n").as_bytes()).await.is_err() {
            break;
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

    let pending: PendingReplies = Arc::new(Mutex::new(HashMap::new()));
    let skills_cache: SkillsSnapshot = Arc::new(Mutex::new(None));

    let (broadcast_tx, _) = broadcast::channel::<String>(512);
    let (ws_tx, mut ws_rx) = mpsc::unbounded_channel::<GatewayToRobot>();

    let self_active_arm = Arc::new(AtomicBool::new(false));

    let cfg_robot = cfg.clone();
    let bcast_robot = broadcast_tx.clone();
    let pend_robot = pending.clone();
    let cache_robot = skills_cache.clone();
    let sa_robot = self_active_arm.clone();
    tokio::spawn(async move {
        loop {
            match robot_connection_loop(
                cfg_robot.clone(),
                &mut ws_rx,
                bcast_robot.clone(),
                pend_robot.clone(),
                cache_robot.clone(),
                sa_robot.clone(),
            )
            .await
            {
                Ok(()) => warn!("robot connection loop ended, reconnecting in 2s"),
                Err(e) => error!("robot connection error: {e:?}; reconnecting in 2s"),
            }
            tokio::time::sleep(std::time::Duration::from_secs(2)).await;
        }
    });

    let listener = TcpListener::bind(&cfg.ipc_telemetry)
        .await
        .with_context(|| format!("bind telemetry IPC {}", cfg.ipc_telemetry))?;
    info!(
        "telemetry IPC on {} | skills IPC on {} | robot {}",
        cfg.ipc_telemetry, cfg.ipc_skills, cfg.robot_ws_url
    );

    let broadcast_tx2 = broadcast_tx.clone();
    let ws_tx2 = ws_tx.clone();
    tokio::spawn(async move {
        loop {
            match listener.accept().await {
                Ok((stream, addr)) => {
                    info!("telemetry IPC client from {addr}");
                    let rx = broadcast_tx2.subscribe();
                    let tx = ws_tx2.clone();
                    tokio::spawn(handle_ipc_client(stream, rx, tx));
                }
                Err(e) => {
                    error!("accept error: {e}");
                    tokio::time::sleep(std::time::Duration::from_secs(1)).await;
                }
            }
        }
    });

    let skills_listener = TcpListener::bind(&cfg.ipc_skills)
        .await
        .with_context(|| format!("bind skills IPC {}", cfg.ipc_skills))?;
    let ws_tx3 = ws_tx.clone();
    let pend3 = pending.clone();
    let cache3 = skills_cache.clone();
    tokio::spawn(async move {
        loop {
            match skills_listener.accept().await {
                Ok((stream, addr)) => {
                    info!("skills IPC client from {addr}");
                    let tx = ws_tx3.clone();
                    let p = pend3.clone();
                    let c = cache3.clone();
                    tokio::spawn(handle_skills_client(stream, tx, p, c));
                }
                Err(e) => {
                    error!("skills accept error: {e}");
                    tokio::time::sleep(std::time::Duration::from_secs(1)).await;
                }
            }
        }
    });

    tokio::signal::ctrl_c().await?;
    info!("shutting down");
    Ok(())
}
