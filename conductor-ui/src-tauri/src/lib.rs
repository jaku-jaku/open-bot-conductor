use std::io::{BufRead, BufReader as StdBufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Stdio};
use std::sync::Mutex;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use base64::Engine as _;
use tauri::{AppHandle, Emitter, Manager, State};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::UnixStream;
use tokio::task::JoinHandle;

#[cfg(windows)]
const LEADER_ARM_EXE: &str = "leader-arm-sender.exe";
#[cfg(not(windows))]
const LEADER_ARM_EXE: &str = "leader-arm-sender";

/// Locate the workspace repo root at runtime. `CARGO_MANIFEST_DIR/../..` is correct when the app
/// was built in-place, but `cargo tauri dev` / GUI launches may use a different cwd or an exe
/// under `target/`, so walking parents finds `robot-planner/Cargo.toml` reliably.
fn find_repo_root_runtime() -> Option<PathBuf> {
    if let Ok(env) = std::env::var("NVIR_REPO_ROOT") {
        let p = PathBuf::from(env.trim());
        if is_repo_root(&p) {
            return Some(p);
        }
    }

    // Prefer the running binary’s path — `current_dir()` is often `/` or unrelated when the UI was
    // opened from Finder or an IDE, which breaks cwd-based repo discovery.
    if let Ok(exe) = std::env::current_exe() {
        let mut dir = exe.parent()?.to_path_buf();
        for _ in 0..24 {
            if is_repo_root(&dir) {
                return Some(dir);
            }
            if !dir.pop() {
                break;
            }
        }
    }

    if let Ok(cwd) = std::env::current_dir() {
        if let Some(r) = walk_parents_for_repo(cwd) {
            return Some(r);
        }
    }

    None
}

fn is_repo_root(dir: &Path) -> bool {
    dir.join("robot-planner/Cargo.toml").is_file() && dir.join("Cargo.toml").is_file()
}

fn walk_parents_for_repo(mut dir: PathBuf) -> Option<PathBuf> {
    for _ in 0..24 {
        if is_repo_root(&dir) {
            return Some(dir);
        }
        if !dir.pop() {
            break;
        }
    }
    None
}

/// Repo root (`not-very-intuitive-robot/`).
fn workspace_root() -> PathBuf {
    if let Some(r) = find_repo_root_runtime() {
        return r;
    }
    let fallback = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..");
    std::fs::canonicalize(&fallback).unwrap_or(fallback)
}

/// Repo-root `target/` (workspace outputs here).
fn workspace_target_dir() -> PathBuf {
    workspace_root().join("target")
}

/// `cargo` on `PATH`, or rustup’s default `~/.cargo/bin/cargo`. GUI-launched apps (macOS Finder,
/// etc.) often inherit a minimal `PATH` without Cargo; the home-dir fallback fixes that.
fn resolve_cargo() -> PathBuf {
    #[cfg(windows)]
    {
        if let Ok(home) = std::env::var("USERPROFILE") {
            let p = PathBuf::from(home)
                .join(".cargo")
                .join("bin")
                .join("cargo.exe");
            if p.is_file() {
                return p;
            }
        }
    }
    #[cfg(not(windows))]
    {
        if let Ok(home) = std::env::var("HOME") {
            let p = PathBuf::from(home).join(".cargo").join("bin").join("cargo");
            if p.is_file() {
                return p;
            }
        }
    }
    PathBuf::from("cargo")
}

fn workspace_exe_name(stem: &str) -> String {
    #[cfg(windows)]
    {
        format!("{stem}.exe")
    }
    #[cfg(not(windows))]
    {
        stem.to_string()
    }
}

/// Prefer `target/{debug|release}/<exe>` so we can run without `cargo` on `PATH` once built.
/// `debug` first matches default `cargo build` / `cargo run` (dev).
///
/// Also checks `CARGO_MANIFEST_DIR/../../target/...` (workspace `target/` next to the repo root).
/// That path is stable even when runtime repo walking fails.
fn resolve_workspace_binary(stem: &str) -> Option<PathBuf> {
    let name = workspace_exe_name(stem);
    let manifest_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    for sub in ["debug", "release"] {
        let p = manifest_dir.join("../../target").join(sub).join(&name);
        if p.is_file() {
            return match std::fs::canonicalize(&p) {
                Ok(c) => Some(c),
                Err(_) => Some(p),
            };
        }
    }

    let base = workspace_target_dir();
    for sub in ["debug", "release"] {
        let p = base.join(sub).join(&name);
        if p.is_file() {
            return match std::fs::canonicalize(&p) {
                Ok(c) => Some(c),
                Err(_) => Some(p),
            };
        }
    }
    None
}

fn assert_process_stayed_alive(name: &str, child: &mut Child) -> Result<(), String> {
    std::thread::sleep(Duration::from_millis(450));
    match child.try_wait() {
        Ok(Some(status)) => Err(format!(
            "{name} exited immediately ({status}). \
             Common causes: stale socket file or invalid bind path. \
             Open the service log panel for stderr lines."
        )),
        Ok(None) => Ok(()),
        Err(e) => Err(format!("{name}: try_wait: {e}")),
    }
}

fn start_workspace_process(
    package: &'static str,
    bin_stem: &'static str,
    root: &PathBuf,
    configure: impl FnOnce(&mut std::process::Command),
) -> Result<Child, String> {
    let bin_path = resolve_workspace_binary(bin_stem);
    let cargo_path = resolve_cargo();
    let mut cmd = if let Some(ref bin) = bin_path {
        let mut c = std::process::Command::new(bin);
        c.current_dir(root);
        c
    } else {
        let mut c = std::process::Command::new(&cargo_path);
        c.current_dir(root);
        c.args(["run", "-p", package, "--"]);
        c
    };
    configure(&mut cmd);
    cmd.stdin(Stdio::null());
    cmd.stdout(Stdio::piped());
    cmd.stderr(Stdio::piped());
    let mode = if bin_path.is_some() {
        format!("exe={}", bin_path.as_ref().unwrap().display())
    } else {
        format!(
            "cargo run (cargo={})",
            cargo_path.display()
        )
    };
    cmd.spawn().map_err(|e| {
        format!(
            "{package}: spawn failed: {e} | repo={} | {mode} | build: cargo build -p {package}",
            root.display()
        )
    })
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

// ---- Leader arm teleop ----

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
        Self { inner: Mutex::new(None) }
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

// ---- Shared status type ----

#[derive(serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ServiceProcessStatus {
    pub running: bool,
}

// ---- robot-gateway  (cargo run — always up-to-date) ----

pub struct RobotGatewayChild {
    inner: Mutex<Option<Child>>,
}

impl Default for RobotGatewayChild {
    fn default() -> Self {
        Self { inner: Mutex::new(None) }
    }
}

fn robot_gateway_stop_inner(state: &RobotGatewayChild) -> Result<(), String> {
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

fn sanitize_topic_hint(s: &str) -> String {
    let t = s.trim();
    if t.is_empty() {
        return "frame".to_string();
    }
    let out: String = t
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '_'
            }
        })
        .take(96)
        .collect();
    let trimmed = out.trim_end_matches('_').to_string();
    if trimmed.is_empty() {
        "frame".into()
    } else {
        trimmed
    }
}

fn sniff_image_ext(bytes: &[u8]) -> &'static str {
    if bytes.len() >= 2 && bytes[0] == 0xff && bytes[1] == 0xd8 {
        "jpg"
    } else if bytes.len() >= 4 && bytes[0] == 0x89 && bytes[1] == 0x50 && bytes[2] == 0x4e && bytes[3] == 0x47 {
        "png"
    } else if bytes.len() >= 6 && (&bytes[0..6] == b"GIF87a" || &bytes[0..6] == b"GIF89a") {
        "gif"
    } else if bytes.len() >= 12 && &bytes[0..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        "webp"
    } else {
        "bin"
    }
}

/// Write raw image bytes to `<repo>/output/<sanitized_topic>_<ms>.<ext>` (ext from magic bytes).
#[tauri::command]
fn save_image_to_output(bytes: Vec<u8>, topic_hint: String) -> Result<String, String> {
    if bytes.is_empty() {
        return Err("empty image data".into());
    }
    let out_dir = workspace_root().join("output");
    std::fs::create_dir_all(&out_dir).map_err(|e| e.to_string())?;
    let stem = sanitize_topic_hint(&topic_hint);
    let ext = sniff_image_ext(&bytes);
    let ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(|e| e.to_string())?
        .as_millis();
    let name = format!("{stem}_{ms}.{ext}");
    let path = out_dir.join(&name);
    std::fs::write(&path, &bytes).map_err(|e| e.to_string())?;
    Ok(path.to_string_lossy().into_owned())
}

/// Start robot-gateway: runs `target/{release|debug}/robot-gateway` when present, otherwise
/// `cargo run -p robot-gateway --`. Config via env (same as `just robot-gateway::run`).
#[tauri::command]
fn robot_gateway_start(
    app: AppHandle,
    state: State<'_, RobotGatewayChild>,
    config_path: Option<String>,
    robot_ws_url: Option<String>,
    ipc_telemetry: Option<String>,
    ipc_skills: Option<String>,
    ipc_planner: Option<String>,
    no_planner: Option<bool>,
) -> Result<(), String> {
    robot_gateway_stop_inner(&state)?;
    let root = workspace_root();
    let mut child = start_workspace_process("robot-gateway", "robot-gateway", &root, |cmd| {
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
        if let Some(ref p) = ipc_planner {
            let p = p.trim();
            if !p.is_empty() {
                cmd.env("ROBOT_PLANNER_IPC", p);
            }
        }
        if no_planner == Some(true) {
            cmd.env("ROBOT_GATEWAY_NO_PLANNER", "1");
            cmd.arg("--no-planner");
        }
    })?;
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

// ---- robot-planner  (cargo run — FK/IK-only IPC; no ROS) ----

pub struct RobotPlannerChild {
    inner: Mutex<Option<Child>>,
}

impl Default for RobotPlannerChild {
    fn default() -> Self {
        Self { inner: Mutex::new(None) }
    }
}

fn robot_planner_stop_inner(state: &RobotPlannerChild) -> Result<(), String> {
    let mut g = state.inner.lock().map_err(|e| e.to_string())?;
    if let Some(mut c) = g.take() {
        let _ = c.kill();
        let _ = c.wait();
    }
    Ok(())
}

/// Start robot-planner: prefers pre-built `robot-planner` binary, else `cargo run -p robot-planner --`.
#[tauri::command]
fn robot_planner_start(
    app: AppHandle,
    state: State<'_, RobotPlannerChild>,
    ipc_planner: Option<String>,
) -> Result<(), String> {
    robot_planner_stop_inner(&state)?;
    let root = workspace_root();
    let mut child = start_workspace_process("robot-planner", "robot-planner", &root, |cmd| {
        if let Some(ref p) = ipc_planner {
            let p = p.trim();
            if !p.is_empty() {
                cmd.env("ROBOT_PLANNER_IPC", p);
            }
        }
    })?;

    if let Err(e) = assert_process_stayed_alive("robot-planner", &mut child) {
        let _ = child.kill();
        let _ = child.wait();
        return Err(e);
    }

    spawn_service_log_reader(&app, "robot-planner", "stdout", child.stdout.take());
    spawn_service_log_reader(&app, "robot-planner", "stderr", child.stderr.take());
    *state.inner.lock().map_err(|e| e.to_string())? = Some(child);
    Ok(())
}

#[derive(serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RobotPlannerDiagnostics {
    pub workspace_root: String,
    pub target_dir: String,
    pub debug_binary: String,
    pub debug_binary_exists: bool,
    pub release_binary: String,
    pub release_binary_exists: bool,
    pub cargo_path: String,
    pub cargo_exists: bool,
    pub current_exe: Option<String>,
    pub current_dir: Option<String>,
}

#[tauri::command]
fn robot_planner_diagnostics() -> Result<RobotPlannerDiagnostics, String> {
    let root = workspace_root();
    let name = workspace_exe_name("robot-planner");
    let td = workspace_target_dir();
    let debug_bin = td.join("debug").join(&name);
    let release_bin = td.join("release").join(&name);
    let cargo = resolve_cargo();
    Ok(RobotPlannerDiagnostics {
        workspace_root: root.to_string_lossy().into_owned(),
        target_dir: td.to_string_lossy().into_owned(),
        debug_binary: debug_bin.to_string_lossy().into_owned(),
        debug_binary_exists: debug_bin.is_file(),
        release_binary: release_bin.to_string_lossy().into_owned(),
        release_binary_exists: release_bin.is_file(),
        cargo_path: cargo.to_string_lossy().into_owned(),
        cargo_exists: cargo.is_file(),
        current_exe: std::env::current_exe()
            .ok()
            .map(|p| p.to_string_lossy().into_owned()),
        current_dir: std::env::current_dir()
            .ok()
            .map(|p| p.to_string_lossy().into_owned()),
    })
}

#[tauri::command]
fn robot_planner_stop(state: State<'_, RobotPlannerChild>) -> Result<(), String> {
    robot_planner_stop_inner(&state)
}

#[tauri::command]
fn robot_planner_status(state: State<'_, RobotPlannerChild>) -> Result<ServiceProcessStatus, String> {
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
                Err(format!("robot-planner process: {e}"))
            }
        }
    } else {
        Ok(ServiceProcessStatus { running: false })
    }
}

// ---- brain-rot  (cargo run — always up-to-date) ----

pub struct BrainRotChild {
    inner: Mutex<Option<Child>>,
}

impl Default for BrainRotChild {
    fn default() -> Self {
        Self { inner: Mutex::new(None) }
    }
}

fn brain_rot_stop_inner(state: &BrainRotChild) -> Result<(), String> {
    let mut g = state.inner.lock().map_err(|e| e.to_string())?;
    if let Some(mut c) = g.take() {
        let _ = c.kill();
        let _ = c.wait();
    }
    Ok(())
}

/// Start brain-rot: prefers pre-built `brain-rot` binary, else `cargo run -p brain-rot --`.
#[tauri::command]
fn brain_rot_start(
    app: AppHandle,
    state: State<'_, BrainRotChild>,
    ipc: Option<String>,
    character: Option<String>,
    memory: Option<String>,
    purpose: Option<String>,
    secrets_file: Option<String>,
) -> Result<(), String> {
    brain_rot_stop_inner(&state)?;
    let root = workspace_root();
    let mut child = start_workspace_process("brain-rot", "brain-rot", &root, |cmd| {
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
        if let Some(ref m) = memory {
            let m = m.trim();
            if !m.is_empty() {
                cmd.arg("--memory").arg(m);
            }
        }
        if let Some(ref p) = purpose {
            let p = p.trim();
            if !p.is_empty() {
                cmd.arg("--purpose").arg(p);
            }
        }
        if let Some(ref s) = secrets_file {
            let s = s.trim();
            if !s.is_empty() {
                cmd.arg("--secrets-file").arg(s);
            }
        }
    })?;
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

// ---- brain-rot req-rep control ----

/// One request/reply to `brain-rot` control socket (default `/tmp/br-control.sock`): one JSON line in, one line out.
#[tauri::command]
async fn brain_rot_control(addr: String, line: String) -> Result<String, String> {
    let addr = addr.trim();
    let stream = UnixStream::connect(addr)
        .await
        .map_err(|e| format!("brain-rot control connect {addr}: {e}"))?;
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

// ---- skills IPC req-rep ----

#[tauri::command]
async fn skills_invoke(addr: String, line: String) -> Result<String, String> {
    let addr = addr.trim();
    let stream = UnixStream::connect(addr)
        .await
        .map_err(|e| format!("skills connect {addr}: {e}"))?;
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

/// One request/reply to planner IPC (default `127.0.0.1:9845`): one JSON line in, one line out.
#[tauri::command]
async fn planner_invoke(addr: String, line: String) -> Result<String, String> {
    let addr = addr.trim();
    let stream = tokio::net::TcpStream::connect(addr)
        .await
        .map_err(|e| format!("planner TCP connect {addr}: {e}"))?;
    let (read_half, mut write_half) = stream.into_split();
    let mut payload = line;
    if !payload.ends_with('\n') {
        payload.push('\n');
    }
    write_half
        .write_all(payload.as_bytes())
        .await
        .map_err(|e| format!("planner write: {e}"))?;
    let mut reader = BufReader::new(read_half);
    let mut out = String::new();
    reader
        .read_line(&mut out)
        .await
        .map_err(|e| format!("planner read: {e}"))?;
    Ok(out.trim().to_string())
}

// ---- Gateway telemetry TCP client ----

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

    let stream = UnixStream::connect(addr.trim())
        .await
        .map_err(|e| format!("Unix socket connect: {e}"))?;
    let (read_half, write_half) = stream.into_split();
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<String>();

    // Identify this client so the gateway knows it's lower priority than brain-rot.
    tx.send(r#"{"op":"identify","source":"conductor"}"#.to_string())
        .map_err(|e| format!("identify send: {e}"))?;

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

// ---- Local Whisper STT (whisper-cpp via CLI) ----

fn resolve_whisper_cli() -> Option<PathBuf> {
    let candidates = [
        "/opt/homebrew/bin/whisper-cli",
        "/usr/local/bin/whisper-cli",
        "/opt/homebrew/bin/whisper-cpp",
        "/usr/local/bin/whisper-cpp",
    ];
    for c in candidates {
        let p = PathBuf::from(c);
        if p.is_file() {
            return Some(p);
        }
    }
    if let Ok(output) = std::process::Command::new("which")
        .arg("whisper-cli")
        .output()
    {
        if output.status.success() {
            let s = String::from_utf8_lossy(&output.stdout).trim().to_string();
            if !s.is_empty() {
                return Some(PathBuf::from(s));
            }
        }
    }
    None
}

fn resolve_whisper_model() -> Option<PathBuf> {
    let home = std::env::var("HOME").unwrap_or_default();
    let candidates = [
        format!("{home}/.cache/whisper/ggml-tiny.en.bin"),
        format!("{home}/.cache/whisper/ggml-tiny.bin"),
        format!("{home}/.cache/whisper/ggml-base.en.bin"),
        "/opt/homebrew/share/whisper-cpp/models/ggml-tiny.en.bin".to_string(),
        "/usr/local/share/whisper-cpp/models/ggml-tiny.en.bin".to_string(),
    ];
    for c in candidates {
        let p = PathBuf::from(&c);
        if p.is_file() {
            return Some(p);
        }
    }
    None
}

fn write_wav_header(w: &mut impl Write, pcm_len: u32, sample_rate: u32) -> std::io::Result<()> {
    let channels: u16 = 1;
    let bits: u16 = 16;
    let byte_rate = sample_rate * u32::from(channels) * u32::from(bits) / 8;
    let block_align = channels * bits / 8;
    let data_size = pcm_len;
    let file_size = 36 + data_size;
    w.write_all(b"RIFF")?;
    w.write_all(&file_size.to_le_bytes())?;
    w.write_all(b"WAVE")?;
    w.write_all(b"fmt ")?;
    w.write_all(&16u32.to_le_bytes())?;
    w.write_all(&1u16.to_le_bytes())?;      // PCM
    w.write_all(&channels.to_le_bytes())?;
    w.write_all(&sample_rate.to_le_bytes())?;
    w.write_all(&byte_rate.to_le_bytes())?;
    w.write_all(&block_align.to_le_bytes())?;
    w.write_all(&bits.to_le_bytes())?;
    w.write_all(b"data")?;
    w.write_all(&data_size.to_le_bytes())?;
    Ok(())
}

const WHISPER_SERVER_PORT: u16 = 8778;

/// Try the local OpenAI Whisper HTTP server (`just openai-whisper`) first.
/// Raw s16le PCM body, sample rate in query string. Returns transcribed text.
fn try_whisper_server(pcm: &[u8], sr: u32) -> Result<String, String> {
    use std::io::{Read, Write};
    use std::net::TcpStream;
    use std::time::Duration;

    let addr: std::net::SocketAddr = format!("127.0.0.1:{WHISPER_SERVER_PORT}")
        .parse()
        .map_err(|e| format!("parse addr: {e}"))?;

    let mut stream = TcpStream::connect_timeout(&addr, Duration::from_millis(500))
        .map_err(|e| format!("connect 127.0.0.1:{WHISPER_SERVER_PORT}: {e}"))?;
    stream.set_read_timeout(Some(Duration::from_secs(30))).ok();
    stream.set_write_timeout(Some(Duration::from_secs(5))).ok();

    let content_len = pcm.len();
    let req = format!(
        "POST /transcribe?sr={sr} HTTP/1.0\r\nHost: 127.0.0.1:{WHISPER_SERVER_PORT}\r\nContent-Type: application/octet-stream\r\nContent-Length: {content_len}\r\nConnection: close\r\n\r\n"
    );
    stream.write_all(req.as_bytes())
        .map_err(|e| format!("write req: {e}"))?;
    stream.write_all(pcm)
        .map_err(|e| format!("write pcm: {e}"))?;

    let mut resp = Vec::new();
    stream.read_to_end(&mut resp)
        .map_err(|e| format!("read resp: {e}"))?;
    let resp_str = String::from_utf8_lossy(&resp);
    if resp_str.contains(" 200 ") {
        let body = resp_str.split("\r\n\r\n").nth(1).unwrap_or("").trim();
        let text = body.trim_start_matches("[BLANK_AUDIO]").trim().to_string();
        Ok(text)
    } else {
        let preview: String = resp_str.chars().take(200).collect();
        Err(format!("server returned non-200: {preview}"))
    }
}

/// Transcribe raw PCM audio (s16le mono).
/// Tries the local OpenAI Whisper server (`just openai-whisper`, port 8778) first,
/// then falls back to whisper-cli (whisper-cpp).
#[tauri::command]
async fn whisper_transcribe(audio_b64: String, sample_rate: Option<u32>) -> Result<String, String> {
    let sr = sample_rate.unwrap_or(16_000);
    let pcm = base64::engine::general_purpose::STANDARD
        .decode(&audio_b64)
        .map_err(|e| format!("base64 decode: {e}"))?;
    if pcm.is_empty() {
        return Ok(String::new());
    }

    let result = tokio::task::spawn_blocking(move || {
        // 1) Try OpenAI Whisper HTTP server
        match try_whisper_server(&pcm, sr) {
            Ok(text) => return Ok(text),
            Err(e) => eprintln!("[whisper] server fallthrough: {e}"),
        }

        // 2) Fallback: whisper-cli (whisper-cpp)
        let cli = resolve_whisper_cli()
            .ok_or_else(|| {
                "Whisper not available. Either:\n\
                 • Run `just openai-whisper` to start the Whisper server, or\n\
                 • Install whisper-cpp: brew install whisper-cpp"
                    .to_string()
            })?;
        let model = resolve_whisper_model()
            .ok_or_else(|| {
                let home = std::env::var("HOME").unwrap_or_default();
                format!(
                    "Whisper model not found. Download it:\n\
                     mkdir -p {home}/.cache/whisper && \\\n\
                     curl -L -o {home}/.cache/whisper/ggml-tiny.en.bin \\\n\
                       https://huggingface.co/ggerganov/whisper.cpp/resolve/main/ggml-tiny.en.bin"
                )
            })?;

        let tmp_dir = std::env::temp_dir();
        let wav_path = tmp_dir.join("conductor_mic_input.wav");
        {
            let mut f = std::fs::File::create(&wav_path)
                .map_err(|e| format!("create tmp wav: {e}"))?;
            write_wav_header(&mut f, pcm.len() as u32, sr)
                .map_err(|e| format!("write wav header: {e}"))?;
            f.write_all(&pcm)
                .map_err(|e| format!("write wav pcm: {e}"))?;
        }

        let output = std::process::Command::new(&cli)
            .arg("-m")
            .arg(&model)
            .arg("-f")
            .arg(&wav_path)
            .arg("--no-timestamps")
            .arg("-l")
            .arg("en")
            .arg("--no-prints")
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .output()
            .map_err(|e| format!("whisper-cli exec: {e}"))?;

        let _ = std::fs::remove_file(&wav_path);

        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            return Err(format!("whisper-cli failed ({}): {stderr}", output.status));
        }

        let text = String::from_utf8_lossy(&output.stdout)
            .trim()
            .trim_start_matches("[BLANK_AUDIO]")
            .trim()
            .to_string();
        Ok(text)
    })
    .await
    .map_err(|e| format!("spawn_blocking: {e}"))??;

    Ok(result)
}

fn is_whisper_server_up() -> bool {
    use std::net::TcpStream;
    use std::time::Duration;
    if let Ok(addr) = format!("127.0.0.1:{WHISPER_SERVER_PORT}").parse() {
        if let Ok(mut s) = TcpStream::connect_timeout(&addr, Duration::from_millis(200)) {
            use std::io::{Read, Write};
            let req = format!("GET /health HTTP/1.0\r\nHost: 127.0.0.1:{WHISPER_SERVER_PORT}\r\nConnection: close\r\n\r\n");
            if s.write_all(req.as_bytes()).is_ok() {
                s.set_read_timeout(Some(Duration::from_secs(2))).ok();
                let mut buf = vec![0u8; 512];
                if let Ok(n) = s.read(&mut buf) {
                    let resp = String::from_utf8_lossy(&buf[..n]);
                    return resp.contains("200 ");
                }
            }
        }
    }
    false
}

#[tauri::command]
fn whisper_available() -> Result<serde_json::Value, String> {
    let server = is_whisper_server_up();
    let cli = resolve_whisper_cli();
    let model = resolve_whisper_model();
    let ready = server || (cli.is_some() && model.is_some());
    Ok(serde_json::json!({
        "server": if server { format!("http://127.0.0.1:{WHISPER_SERVER_PORT}") } else { String::new() },
        "cli": cli.map(|p| p.to_string_lossy().to_string()),
        "model": model.map(|p| p.to_string_lossy().to_string()),
        "ready": ready,
    }))
}

// ---- Character profile discovery ----

#[derive(serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CharacterProfileData {
    pub name: String,
    pub character_yaml: Option<String>,
    pub rules_yaml: Option<String>,
    pub purpose_yaml: Option<String>,
    pub memory_yaml: Option<String>,
}

/// Scan `config/` for subdirectories containing `character.yaml`.
#[tauri::command]
fn list_character_profiles() -> Result<Vec<String>, String> {
    let config_dir = workspace_root().join("config");
    let mut profiles = Vec::new();
    if let Ok(entries) = std::fs::read_dir(&config_dir) {
        for entry in entries.flatten() {
            if entry.file_type().map(|ft| ft.is_dir()).unwrap_or(false) {
                if entry.path().join("character.yaml").is_file() {
                    profiles.push(entry.file_name().to_string_lossy().to_string());
                }
            }
        }
    }
    profiles.sort();
    Ok(profiles)
}

/// Read all YAML files for a character profile directory under `config/{name}/`.
#[tauri::command]
fn read_character_profile(name: String) -> Result<CharacterProfileData, String> {
    let config_dir = workspace_root().join("config").join(&name);
    if !config_dir.is_dir() {
        return Err(format!("profile directory not found: config/{name}"));
    }
    let read_file = |filename: &str| -> Option<String> {
        std::fs::read_to_string(config_dir.join(filename)).ok()
    };
    Ok(CharacterProfileData {
        name,
        character_yaml: read_file("character.yaml"),
        rules_yaml: read_file("rules.yaml"),
        purpose_yaml: read_file("purpose.yaml"),
        memory_yaml: read_file("memory.yaml"),
    })
}

// ---- yap dictate (live macOS Speech.framework transcription) ----

pub struct YapChild {
    child: Mutex<Option<Child>>,
    task: Mutex<Option<JoinHandle<()>>>,
}
impl Default for YapChild {
    fn default() -> Self {
        Self { child: Mutex::new(None), task: Mutex::new(None) }
    }
}

fn yap_stop_inner(state: &YapChild) {
    if let Ok(mut g) = state.task.lock() {
        if let Some(h) = g.take() { h.abort(); }
    }
    if let Ok(mut g) = state.child.lock() {
        if let Some(mut c) = g.take() { let _ = c.kill(); let _ = c.wait(); }
    }
}

#[tauri::command]
async fn yap_start(app: AppHandle, state: State<'_, YapChild>) -> Result<(), String> {
    yap_stop_inner(&*state);

    let mut child = std::process::Command::new("yap")
        .arg("dictate")
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| format!("spawn yap dictate: {e}. Install: brew install yap"))?;

    let stdout = child.stdout.take().ok_or("no stdout")?;
    {
        let mut g = state.child.lock().map_err(|e| e.to_string())?;
        *g = Some(child);
    }

    let handle = tokio::spawn(async move {
        let reader = StdBufReader::new(stdout);
        for line in reader.lines() {
            match line {
                Ok(text) => {
                    let text = text.trim().to_string();
                    if !text.is_empty() {
                        let _ = app.emit("yap-transcript", &text);
                    }
                }
                Err(_) => break,
            }
        }
        let _ = app.emit("yap-stopped", ());
    });

    {
        let mut g = state.task.lock().map_err(|e| e.to_string())?;
        *g = Some(handle);
    }
    Ok(())
}

#[tauri::command]
fn yap_stop(state: State<'_, YapChild>) -> Result<(), String> {
    yap_stop_inner(&*state);
    Ok(())
}

#[tauri::command]
fn yap_available() -> bool {
    std::process::Command::new("which")
        .arg("yap")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
}

/// Speak text aloud on the Mac using the `say` command.
#[tauri::command]
async fn mac_say(text: String) -> Result<(), String> {
    tokio::task::spawn_blocking(move || {
        let _ = std::process::Command::new("say")
            .arg(&text)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    })
    .await
    .map_err(|e| format!("mac_say: {e}"))
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    tauri::Builder::default()
        .manage(GatewayState::default())
        .manage(TeleopChild::default())
        .manage(RobotGatewayChild::default())
        .manage(RobotPlannerChild::default())
        .manage(BrainRotChild::default())
        .manage(YapChild::default())
        .invoke_handler(tauri::generate_handler![
            gateway_connect,
            gateway_send,
            gateway_disconnect,
            skills_invoke,
            planner_invoke,
            brain_rot_control,
            teleop_list_devices,
            teleop_default_binary_path,
            teleop_start,
            teleop_stop,
            teleop_status,
            workspace_root_path,
            save_image_to_output,
            robot_gateway_start,
            robot_gateway_stop,
            robot_gateway_status,
            robot_planner_start,
            robot_planner_stop,
            robot_planner_status,
            robot_planner_diagnostics,
            brain_rot_start,
            brain_rot_stop,
            brain_rot_status,
            whisper_transcribe,
            whisper_available,
            mac_say,
            yap_start,
            yap_stop,
            yap_available,
            list_character_profiles,
            read_character_profile,
        ])
        .build(tauri::generate_context!())
        .expect("error while building Conductor")
        .run(|app, event| {
            if let tauri::RunEvent::Exit = event {
                if let Some(rg) = app.try_state::<RobotGatewayChild>() {
                    let _ = robot_gateway_stop_inner(&rg);
                }
                if let Some(rp) = app.try_state::<RobotPlannerChild>() {
                    let _ = robot_planner_stop_inner(&rp);
                }
                if let Some(br) = app.try_state::<BrainRotChild>() {
                    let _ = brain_rot_stop_inner(&br);
                }
                if let Some(tp) = app.try_state::<TeleopChild>() {
                    let _ = teleop_stop_inner(&tp);
                }
                if let Some(yp) = app.try_state::<YapChild>() {
                    yap_stop_inner(&yp);
                }
                if let Some(gw) = app.try_state::<GatewayState>() {
                    abort_gateway(&gw);
                }
            }
        });
}
