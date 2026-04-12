use std::io::{BufRead, BufReader as StdBufReader};
use std::path::PathBuf;
use std::process::{Child, Stdio};
use std::sync::Mutex;
use tauri::{AppHandle, Emitter, Manager, State};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpStream;
use tokio::task::JoinHandle;

#[cfg(windows)]
const LEADER_ARM_EXE: &str = "leader-arm-sender.exe";
#[cfg(not(windows))]
const LEADER_ARM_EXE: &str = "leader-arm-sender";

#[cfg(windows)]
const ROBOT_GATEWAY_EXE: &str = "robot-gateway.exe";
#[cfg(not(windows))]
const ROBOT_GATEWAY_EXE: &str = "robot-gateway";

#[cfg(windows)]
const BRAIN_ROT_EXE: &str = "brain-rot.exe";
#[cfg(not(windows))]
const BRAIN_ROT_EXE: &str = "brain-rot";

/// Repo root (`not-very-intuitive-robot/`): `CARGO_MANIFEST_DIR` is `…/conductor-ui/src-tauri`.
fn workspace_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..")
}

/// Repo-root `target/` (workspace `cargo build -p teleop` outputs here).
/// `CARGO_MANIFEST_DIR` is `…/conductor-ui/src-tauri`; repo root is two levels up (not three).
fn workspace_target_dir() -> PathBuf {
    workspace_root().join("target")
}

fn resolve_repo_binary(exe_name: &str, override_path: Option<String>) -> Result<PathBuf, String> {
    if let Some(p) = override_path {
        let p = p.trim();
        if !p.is_empty() {
            let pb = PathBuf::from(p);
            if pb.exists() {
                return Ok(pb);
            }
        }
    }
    let base = workspace_target_dir();
    for sub in ["release", "debug"] {
        let candidate = base.join(sub).join(exe_name);
        if candidate.exists() {
            return Ok(candidate);
        }
    }
    let pkg = exe_name.trim_end_matches(".exe").replace('-', "_");
    Err(format!(
        "{exe_name} not found under {}/{{release,debug}} — from repo root run: cargo build -p {pkg}",
        base.display()
    ))
}

fn spawn_service_log_reader<R: std::io::Read + Send + 'static>(
    app: &AppHandle,
    service: &'static str,
    stream: &'static str,
    pipe: Option<R>,
) {
    let Some(pipe) = pipe else {
        return;
    };
    let app = app.clone();
    std::thread::spawn(move || {
        let mut reader = StdBufReader::new(pipe);
        let mut line = String::new();
        loop {
            line.clear();
            match reader.read_line(&mut line) {
                Ok(0) => break,
                Ok(_) => {
                    let _ = app.emit(
                        "service-log",
                        serde_json::json!({
                            "service": service,
                            "stream": stream,
                            "line": line.trim_end()
                        }),
                    );
                }
                Err(_) => break,
            }
        }
    });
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

// --- Local processes: robot-gateway + brain-rot (repo `target/debug|release`) ---

pub struct RobotGatewayChild {
    inner: Mutex<Option<Child>>,
}

impl Default for RobotGatewayChild {
    fn default() -> Self {
        Self {
            inner: Mutex::new(None),
        }
    }
}

pub struct BrainRotChild {
    inner: Mutex<Option<Child>>,
}

impl Default for BrainRotChild {
    fn default() -> Self {
        Self {
            inner: Mutex::new(None),
        }
    }
}

#[derive(serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ServiceProcessStatus {
    pub running: bool,
}

fn robot_gateway_stop_inner(state: &RobotGatewayChild) -> Result<(), String> {
    let mut g = state.inner.lock().map_err(|e| e.to_string())?;
    if let Some(mut c) = g.take() {
        let _ = c.kill();
        let _ = c.wait();
    }
    Ok(())
}

fn brain_rot_stop_inner(state: &BrainRotChild) -> Result<(), String> {
    let mut g = state.inner.lock().map_err(|e| e.to_string())?;
    if let Some(mut c) = g.take() {
        let _ = c.kill();
        let _ = c.wait();
    }
    Ok(())
}

#[tauri::command]
fn workspace_root_path() -> String {
    workspace_root().to_string_lossy().to_string()
}

#[tauri::command]
fn robot_gateway_default_binary() -> String {
    resolve_repo_binary(ROBOT_GATEWAY_EXE, None)
        .map(|p| p.to_string_lossy().to_string())
        .unwrap_or_default()
}

#[tauri::command]
fn brain_rot_default_binary() -> String {
    resolve_repo_binary(BRAIN_ROT_EXE, None)
        .map(|p| p.to_string_lossy().to_string())
        .unwrap_or_default()
}

#[tauri::command]
fn robot_gateway_start(
    app: AppHandle,
    state: State<'_, RobotGatewayChild>,
    binary_path: Option<String>,
    config_path: Option<String>,
    robot_ws_url: Option<String>,
    ipc_telemetry: Option<String>,
    ipc_skills: Option<String>,
) -> Result<(), String> {
    robot_gateway_stop_inner(&state)?;
    let bin = resolve_repo_binary(ROBOT_GATEWAY_EXE, binary_path)?;
    let root = workspace_root();
    let mut cmd = std::process::Command::new(&bin);
    cmd.current_dir(&root);
    cmd.stdin(Stdio::null());
    cmd.stdout(Stdio::piped());
    cmd.stderr(Stdio::piped());
    // Prefer env vars (same as `robot-gateway` clap `env =`): works with any build that reads
    // `ROBOT_GATEWAY_*` / `ROBOT_WS_URL`, and avoids `--config` etc. when an old binary is on PATH.
    if let Some(ref c) = config_path {
        let c = c.trim();
        if !c.is_empty() {
            cmd.env("ROBOT_GATEWAY_CONFIG", c);
        }
    }
    if let Some(ref u) = robot_ws_url {
        let u = u.trim();
        if !u.is_empty() {
            cmd.env("ROBOT_WS_URL", u);
        }
    }
    if let Some(ref t) = ipc_telemetry {
        let t = t.trim();
        if !t.is_empty() {
            cmd.env("ROBOT_GATEWAY_IPC", t);
        }
    }
    if let Some(ref s) = ipc_skills {
        let s = s.trim();
        if !s.is_empty() {
            cmd.env("ROBOT_GATEWAY_IPC_SKILLS", s);
        }
    }
    let mut child = cmd
        .spawn()
        .map_err(|e| format!("spawn {}: {e}", bin.display()))?;
    spawn_service_log_reader(&app, "robot-gateway", "stdout", child.stdout.take());
    spawn_service_log_reader(&app, "robot-gateway", "stderr", child.stderr.take());
    *state.inner.lock().map_err(|e| e.to_string())? = Some(child);
    Ok(())
}

#[tauri::command]
fn robot_gateway_stop(state: State<'_, RobotGatewayChild>) -> Result<(), String> {
    robot_gateway_stop_inner(&state)
}

#[tauri::command]
fn robot_gateway_status(state: State<'_, RobotGatewayChild>) -> Result<ServiceProcessStatus, String> {
    let mut g = state.inner.lock().map_err(|e| e.to_string())?;
    if let Some(ref mut c) = *g {
        match c.try_wait() {
            Ok(Some(_)) => {
                *g = None;
                Ok(ServiceProcessStatus { running: false })
            }
            Ok(None) => Ok(ServiceProcessStatus { running: true }),
            Err(e) => {
                *g = None;
                Err(format!("robot-gateway process: {e}"))
            }
        }
    } else {
        Ok(ServiceProcessStatus { running: false })
    }
}

#[tauri::command]
fn brain_rot_start(
    app: AppHandle,
    state: State<'_, BrainRotChild>,
    binary_path: Option<String>,
    ipc: Option<String>,
    character: Option<String>,
    secrets_file: Option<String>,
) -> Result<(), String> {
    brain_rot_stop_inner(&state)?;
    let bin = resolve_repo_binary(BRAIN_ROT_EXE, binary_path)?;
    let root = workspace_root();
    let mut cmd = std::process::Command::new(&bin);
    cmd.current_dir(&root);
    cmd.stdin(Stdio::null());
    cmd.stdout(Stdio::piped());
    cmd.stderr(Stdio::piped());
    if let Some(ref i) = ipc {
        let i = i.trim();
        if !i.is_empty() {
            cmd.arg("--ipc").arg(i);
        }
    }
    if let Some(ref c) = character {
        let c = c.trim();
        if !c.is_empty() {
            cmd.arg("--character").arg(c);
        }
    }
    if let Some(ref s) = secrets_file {
        let s = s.trim();
        if !s.is_empty() {
            cmd.arg("--secrets-file").arg(s);
        }
    }
    let mut child = cmd
        .spawn()
        .map_err(|e| format!("spawn {}: {e}", bin.display()))?;
    spawn_service_log_reader(&app, "brain-rot", "stdout", child.stdout.take());
    spawn_service_log_reader(&app, "brain-rot", "stderr", child.stderr.take());
    *state.inner.lock().map_err(|e| e.to_string())? = Some(child);
    Ok(())
}

#[tauri::command]
fn brain_rot_stop(state: State<'_, BrainRotChild>) -> Result<(), String> {
    brain_rot_stop_inner(&state)
}

#[tauri::command]
fn brain_rot_status(state: State<'_, BrainRotChild>) -> Result<ServiceProcessStatus, String> {
    let mut g = state.inner.lock().map_err(|e| e.to_string())?;
    if let Some(ref mut c) = *g {
        match c.try_wait() {
            Ok(Some(_)) => {
                *g = None;
                Ok(ServiceProcessStatus { running: false })
            }
            Ok(None) => Ok(ServiceProcessStatus { running: true }),
            Err(e) => {
                *g = None;
                Err(format!("brain-rot process: {e}"))
            }
        }
    } else {
        Ok(ServiceProcessStatus { running: false })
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
        .manage(RobotGatewayChild::default())
        .manage(BrainRotChild::default())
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
            workspace_root_path,
            robot_gateway_default_binary,
            brain_rot_default_binary,
            robot_gateway_start,
            robot_gateway_stop,
            robot_gateway_status,
            brain_rot_start,
            brain_rot_stop,
            brain_rot_status,
        ])
        .build(tauri::generate_context!())
        .expect("error while building Conductor")
        .run(|app, event| {
            if let tauri::RunEvent::Exit = event {
                if let Some(rg) = app.try_state::<RobotGatewayChild>() {
                    let _ = robot_gateway_stop_inner(&rg);
                }
                if let Some(br) = app.try_state::<BrainRotChild>() {
                    let _ = brain_rot_stop_inner(&br);
                }
                if let Some(tp) = app.try_state::<TeleopChild>() {
                    let _ = teleop_stop_inner(&tp);
                }
                if let Some(gw) = app.try_state::<GatewayState>() {
                    abort_gateway(&gw);
                }
            }
        });
}
