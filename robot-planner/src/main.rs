//! Standalone planner IPC: FK / IK / whole-body IK over TCP NDJSON (same wire format as
//! `robot-gateway`’s planner port). Navigation (`drive_to`, …) requires ROS + map in
//! **robot-gateway** — this process returns explicit errors for those ops.

use std::io::ErrorKind;
use std::net::SocketAddr;

use clap::Parser;
use robot_planner::kinematics;
use serde::Deserialize;
use serde_json::json;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream};
use tracing::{error, info};

#[derive(Parser, Debug)]
#[command(name = "robot-planner")]
#[command(about = "TCP NDJSON FK/IK planner IPC (kinematics only; use robot-gateway for navigation)")]
struct Args {
    /// TCP bind address (env: `ROBOT_PLANNER_IPC`)
    #[arg(long, env = "ROBOT_PLANNER_IPC", default_value = "127.0.0.1:9845")]
    bind: String,
}

#[derive(Debug, Clone, Copy, Deserialize)]
#[serde(rename_all = "snake_case")]
enum UpAxisCmd {
    X,
    Y,
    Z,
}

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
enum PlannerRequest {
    Fk { id: String, joints: Vec<f64> },
    Ik {
        id: String,
        x: f64,
        y: f64,
        z: f64,
        #[serde(default)]
        up_axis: Option<UpAxisCmd>,
        #[serde(default)]
        seed: Option<Vec<f64>>,
    },
    IkWholeBody {
        id: String,
        x: f64,
        y: f64,
        z: f64,
        base_x: f64,
        base_y: f64,
        base_theta: f64,
        #[serde(default)]
        up_axis: Option<UpAxisCmd>,
    },
    DriveTo {
        id: String,
        // Parsed from JSON for API parity with robot-gateway; navigation is not supported here.
        #[allow(dead_code)]
        goal_x: f64,
        #[allow(dead_code)]
        goal_y: f64,
        #[serde(default)]
        #[allow(dead_code)]
        max_speed: Option<f64>,
    },
    CancelDrive { id: String },
    GetStatus { id: String },
}

fn handle_request(line: &str) -> serde_json::Value {
    let req: PlannerRequest = match serde_json::from_str(line) {
        Ok(r) => r,
        Err(e) => return json!({"ok": false, "error": format!("invalid JSON: {e}")}),
    };

    match req {
        PlannerRequest::Fk { id, joints } => {
            if joints.len() != 6 {
                return json!({"id": id, "ok": false, "error": "joints must be exactly 6 elements"});
            }
            let j: [f64; 6] = match joints.try_into() {
                Ok(a) => a,
                Err(_) => unreachable!(),
            };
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

        PlannerRequest::IkWholeBody {
            id,
            x,
            y,
            z,
            base_x,
            base_y,
            base_theta,
            up_axis,
        } => {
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

        PlannerRequest::DriveTo { id, .. } => json!({
            "id": id,
            "ok": false,
            "error": "drive_to requires robot-gateway (ROS map, amcl pose, and cmd_vel)"
        }),

        PlannerRequest::CancelDrive { id } => json!({"id": id, "ok": true}),

        PlannerRequest::GetStatus { id } => {
            json!({"id": id, "ok": true, "state": "idle"})
        }
    }
}

async fn handle_client(stream: TcpStream) {
    let (r, mut w) = stream.into_split();
    let mut reader = BufReader::new(r);
    let mut line = String::new();

    loop {
        line.clear();
        match reader.read_line(&mut line).await {
            Ok(0) => break,
            Ok(_) => {
                let trimmed = line.trim();
                if trimmed.is_empty() {
                    continue;
                }
                let reply = handle_request(trimmed);
                let out = serde_json::to_string(&reply).unwrap_or_else(|_| "{}".to_string());
                if w.write_all(format!("{out}\n").as_bytes()).await.is_err() {
                    break;
                }
            }
            Err(_) => break,
        }
    }
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .init();

    let args = Args::parse();
    let addr: SocketAddr = args
        .bind
        .parse()
        .map_err(|e| anyhow::anyhow!("invalid --bind / ROBOT_PLANNER_IPC: {e}"))?;

    let listener = match TcpListener::bind(addr).await {
        Ok(l) => l,
        Err(e) if e.kind() == ErrorKind::AddrInUse => {
            anyhow::bail!(
                "address in use ({addr}): robot-gateway binds this port by default. \
                 Use the gateway’s planner only, or start gateway with `--no-planner` / env `ROBOT_GATEWAY_NO_PLANNER=1` / YAML `ipc.disable_planner: true`, then run robot-planner again; or use `--bind` / `ROBOT_PLANNER_IPC` for a different port."
            );
        }
        Err(e) => return Err(e.into()),
    };
    info!("robot-planner IPC listening on {addr} (FK/IK only)");

    loop {
        match listener.accept().await {
            Ok((stream, peer)) => {
                info!("planner IPC client from {peer}");
                tokio::spawn(handle_client(stream));
            }
            Err(e) => error!("accept error: {e}"),
        }
    }
}
