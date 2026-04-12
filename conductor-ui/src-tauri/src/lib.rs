use std::path::PathBuf;
use std::process::{Child, Stdio};
use std::sync::Mutex;
use tauri::{AppHandle, Emitter, State};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpStream;
use tokio::task::JoinHandle;

#[cfg(windows)]
const LEADER_ARM_EXE: &str = "leader-arm-sender.exe";
#[cfg(not(windows))]
const LEADER_ARM_EXE: &str = "leader-arm-sender";

/// Repo-root `target/` (workspace `cargo build -p teleop` outputs here).
/// `CARGO_MANIFEST_DIR` is `…/conductor-ui/src-tauri`; repo root is two levels up (not three).
fn workspace_target_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../target")
}

fn leader_arm_paths_release_debug() -> [PathBuf; 2] {
    let base = workspace_target_dir();
    [base.join("release").join(LEADER_ARM_EXE), base.join("debug").join(LEADER_ARM_EXE)]
}

fn resolve_leader_arm_binary(override_path: Option<String>) -> Result<PathBuf, String> {
    if let Some(p) = override_path {
        let p = p.trim();
        if !p.is_empty() {
            let pb = PathBuf::from(p);
            if pb.exists() {
                return Ok(pb);
            }
            // Stale UI default often points at release/ while only debug/ exists — fall through.
        }
    }
    for d in leader_arm_paths_release_debug() {
        if d.exists() {
            return Ok(d);
        }
    }
    Err(format!(
        "leader-arm-sender not found under {} (looked in target/release and target/debug). \
         From the repo root run: cargo build -p teleop, or cargo build -p teleop --release. \
         You can also set the full path in the UI.",
        workspace_target_dir().display()
    ))
}

#[cfg(unix)]
fn teleop_list_devices_impl() -> Vec<String> {
    use std::fs;
    let mut out = Vec::new();
    if let Ok(entries) = fs::read_dir("/dev") {
        for e in entries.flatten() {
            let name = e.file_name().to_string_lossy().to_string();
            let ok = name.starts_with("cu.")
                || name.starts_with("tty.usb")
                || name.starts_with("ttyACM")
                || name.starts_with("ttyUSB");
            if ok {
                out.push(format!("/dev/{name}"));
            }
        }
    }
    out.sort();
    out.dedup();
    out
}

#[cfg(not(unix))]
fn teleop_list_devices_impl() -> Vec<String> {
    Vec::new()
}

#[derive(serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TeleopStatus {
    pub running: bool,
}

pub struct TeleopChild {
    inner: Mutex<Option<Child>>,
}

impl Default for TeleopChild {
    fn default() -> Self {
        Self {
            inner: Mutex::new(None),
        }
    }
}

fn teleop_stop_inner(state: &TeleopChild) -> Result<(), String> {
    let mut g = state.inner.lock().map_err(|e| e.to_string())?;
    if let Some(mut c) = g.take() {
        let _ = c.kill();
        let _ = c.wait();
    }
    Ok(())
}

#[tauri::command]
fn teleop_list_devices() -> Vec<String> {
    teleop_list_devices_impl()
}

#[tauri::command]
fn teleop_default_binary_path() -> String {
    for p in leader_arm_paths_release_debug() {
        if p.exists() {
            return p.to_string_lossy().to_string();
        }
    }
    String::new()
}

#[tauri::command]
#[allow(clippy::too_many_arguments)]
fn teleop_start(
    state: State<'_, TeleopChild>,
    binary_path: Option<String>,
    robot_ip: String,
    device: String,
    port: u16,
    baud: u32,
    freq: f64,
    servo_ids: Option<Vec<u8>>,
) -> Result<(), String> {
    teleop_stop_inner(&state)?;
    let bin = resolve_leader_arm_binary(binary_path)?;
    let robot_ip = robot_ip.trim().to_string();
    let device = device.trim().to_string();
    if robot_ip.is_empty() {
        return Err("robot IP is empty".to_string());
    }
    if device.is_empty() {
        return Err("USB device path is empty".to_string());
    }
    if freq <= 0.0 {
        return Err("freq must be positive".to_string());
    }

    let mut cmd = std::process::Command::new(&bin);
    cmd.arg("--robot-ip")
        .arg(&robot_ip)
        .arg("--device")
        .arg(&device)
        .arg("--port")
        .arg(port.to_string())
        .arg("--baud")
        .arg(baud.to_string())
        .arg("--freq")
        .arg(freq.to_string())
        .stdin(Stdio::null())
        .stdout(Stdio::inherit())
        .stderr(Stdio::inherit());

    if let Some(ids) = servo_ids {
        if ids.len() == 6 {
            cmd.arg("--servo-ids");
            for id in ids {
                cmd.arg(id.to_string());
            }
        } else if !ids.is_empty() {
            return Err("servo_ids must have exactly 6 entries or be omitted".to_string());
        }
    }

    let child = cmd
        .spawn()
        .map_err(|e| format!("spawn {}: {e}", bin.display()))?;
    *state.inner.lock().map_err(|e| e.to_string())? = Some(child);
    Ok(())
}

#[tauri::command]
fn teleop_stop(state: State<'_, TeleopChild>) -> Result<(), String> {
    teleop_stop_inner(&state)
}

#[tauri::command]
fn teleop_status(state: State<'_, TeleopChild>) -> Result<TeleopStatus, String> {
    let mut g = state.inner.lock().map_err(|e| e.to_string())?;
    if let Some(ref mut c) = *g {
        match c.try_wait() {
            Ok(Some(_)) => {
                *g = None;
                Ok(TeleopStatus { running: false })
            }
            Ok(None) => Ok(TeleopStatus { running: true }),
            Err(e) => {
                *g = None;
                Err(format!("teleop process: {e}"))
            }
        }
    } else {
        Ok(TeleopStatus { running: false })
    }
}

/// One request/reply round-trip to `robot-gateway` skills IPC (same JSON line protocol as `nc`).
/// One request/reply to `brain-rot` control TCP (default `127.0.0.1:9844`): one JSON line in, one line out.
#[tauri::command]
async fn brain_rot_control(addr: String, line: String) -> Result<String, String> {
    let addr = addr.trim();
    let stream = TcpStream::connect(addr)
        .await
        .map_err(|e| format!("brain-rot control TCP connect {addr}: {e}"))?;
    let (read_half, mut write_half) = stream.into_split();
    let mut payload = line;
    if !payload.ends_with('\n') {
        payload.push('\n');
    }
    write_half
        .write_all(payload.as_bytes())
        .await
        .map_err(|e| format!("brain-rot control write: {e}"))?;
    let mut reader = BufReader::new(read_half);
    let mut out = String::new();
    reader
        .read_line(&mut out)
        .await
        .map_err(|e| format!("brain-rot control read: {e}"))?;
    Ok(out.trim().to_string())
}

#[tauri::command]
async fn skills_invoke(addr: String, line: String) -> Result<String, String> {
    let addr = addr.trim();
    let stream = TcpStream::connect(addr)
        .await
        .map_err(|e| format!("skills TCP connect {addr}: {e}"))?;
    let (read_half, mut write_half) = stream.into_split();
    let mut payload = line;
    if !payload.ends_with('\n') {
        payload.push('\n');
    }
    write_half
        .write_all(payload.as_bytes())
        .await
        .map_err(|e| format!("skills write: {e}"))?;
    let mut reader = BufReader::new(read_half);
    let mut out = String::new();
    reader
        .read_line(&mut out)
        .await
        .map_err(|e| format!("skills read: {e}"))?;
    Ok(out.trim().to_string())
}

pub struct GatewayState {
    read_handle: Mutex<Option<JoinHandle<()>>>,
    write_handle: Mutex<Option<JoinHandle<()>>>,
    write_tx: Mutex<Option<tokio::sync::mpsc::UnboundedSender<String>>>,
}

impl Default for GatewayState {
    fn default() -> Self {
        Self {
            read_handle: Mutex::new(None),
            write_handle: Mutex::new(None),
            write_tx: Mutex::new(None),
        }
    }
}

fn abort_gateway(state: &GatewayState) {
    if let Ok(mut g) = state.read_handle.lock() {
        if let Some(h) = g.take() {
            h.abort();
        }
    }
    if let Ok(mut g) = state.write_handle.lock() {
        if let Some(h) = g.take() {
            h.abort();
        }
    }
    if let Ok(mut g) = state.write_tx.lock() {
        *g = None;
    }
}

#[tauri::command]
async fn gateway_connect(app: AppHandle, state: State<'_, GatewayState>, addr: String) -> Result<(), String> {
    abort_gateway(&*state);

    let stream = TcpStream::connect(addr.trim())
        .await
        .map_err(|e| format!("TCP connect: {e}"))?;
    let (read_half, write_half) = stream.into_split();
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<String>();

    let write_handle = tokio::spawn(async move {
        let mut write_half = write_half;
        while let Some(mut line) = rx.recv().await {
            if !line.ends_with('\n') {
                line.push('\n');
            }
            if write_half.write_all(line.as_bytes()).await.is_err() {
                break;
            }
        }
    });

    let app2 = app.clone();
    let read_handle = tokio::spawn(async move {
        let mut reader = BufReader::new(read_half);
        let mut line = String::new();
        loop {
            line.clear();
            match reader.read_line(&mut line).await {
                Ok(0) => {
                    let _ = app2.emit("gateway-disconnected", ());
                    break;
                }
                Ok(_) => {
                    let _ = app2.emit("telemetry", line.trim().to_string());
                }
                Err(_) => {
                    let _ = app2.emit("gateway-disconnected", ());
                    break;
                }
            }
        }
    });

    {
        let mut g = state.write_tx.lock().map_err(|e| e.to_string())?;
        *g = Some(tx);
    }
    {
        let mut g = state.read_handle.lock().map_err(|e| e.to_string())?;
        *g = Some(read_handle);
    }
    {
        let mut g = state.write_handle.lock().map_err(|e| e.to_string())?;
        *g = Some(write_handle);
    }

    Ok(())
}

#[tauri::command]
fn gateway_send(state: State<'_, GatewayState>, line: String) -> Result<(), String> {
    let guard = state.write_tx.lock().map_err(|e| e.to_string())?;
    let tx = guard
        .as_ref()
        .ok_or_else(|| "not connected".to_string())?;
    tx.send(line).map_err(|e| e.to_string())
}

#[tauri::command]
fn gateway_disconnect(state: State<'_, GatewayState>) -> Result<(), String> {
    abort_gateway(&*state);
    Ok(())
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    tauri::Builder::default()
        .manage(GatewayState::default())
        .manage(TeleopChild::default())
        .invoke_handler(tauri::generate_handler![
            gateway_connect,
            gateway_send,
            gateway_disconnect,
            skills_invoke,
            brain_rot_control,
            teleop_list_devices,
            teleop_default_binary_path,
            teleop_start,
            teleop_stop,
            teleop_status,
        ])
        .run(tauri::generate_context!())
        .expect("error while running Conductor");
}
