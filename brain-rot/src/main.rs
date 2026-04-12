//! Connects to `robot-gateway` telemetry IPC, samples compressed camera frames (front + arm),
//! sends them to Gemini with `config/character.yaml`, then dispatches JSON to TTS + cmd_vel + arm IPC.

mod character;
mod control;
mod joints;
mod resize;

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use anyhow::{anyhow, Context, Error, Result};
use clap::Parser;
use serde::Deserialize;
use serde_json::{json, Value};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::tcp::OwnedWriteHalf;
use tokio::net::TcpStream;
use tokio::sync::Mutex;
use tokio::time::{interval, Duration, MissedTickBehavior};
use tracing::{error, info, warn};

use character::CharacterFile;
use resize::CameraFrame;

/// Trim, strip BOM / quotes / stray CR so keys from `secret.env` match what Google expects.
fn normalize_api_key(s: &str) -> Option<String> {
    let t = s
        .trim()
        .trim_start_matches('\u{feff}')
        .trim_matches(|c| c == '"' || c == '\'');
    if t.is_empty() {
        None
    } else {
        Some(t.to_string())
    }
}

fn normalize_model(s: &str) -> Option<String> {
    let t = s.trim().trim_start_matches('\u{feff}').trim_matches(|c| c == '"' || c == '\'');
    if t.is_empty() {
        None
    } else {
        Some(t.to_string())
    }
}

fn resolve_model_for_api(model: String) -> String {
    let m = model
        .trim()
        .trim_start_matches("models/")
        .trim()
        .to_string();
    if m == "gemini-2.0-flash" {
        warn!(
            "GEMINI_MODEL is gemini-2.0-flash (unavailable for new keys); using gemini-2.5-flash — update secret.env or GEMINI_MODEL"
        );
        return "gemini-2.5-flash".to_string();
    }
    m
}

fn parse_secret_text(text: &str) -> (Option<String>, Option<String>) {
    let mut api_key = None;
    let mut model = None;
    let mut raw_lines: Vec<&str> = Vec::new();

    for line in text.lines() {
        let line = line.trim();
        let line = line.strip_prefix("export ").unwrap_or(line).trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        if let Some((k, v)) = line.split_once('=') {
            let k = k.trim().to_ascii_uppercase();
            let v = v.trim().trim_matches(|c| c == '"' || c == '\'');
            if v.is_empty() {
                continue;
            }
            match k.as_str() {
                "GEMINI_API_KEY" | "API_KEY" | "GOOGLE_API_KEY" => {
                    api_key = normalize_api_key(v);
                }
                "MODEL" | "GEMINI_MODEL" => model = normalize_model(v),
                _ => {}
            }
        } else {
            raw_lines.push(line);
        }
    }

    if api_key.is_none() && raw_lines.len() == 1 {
        api_key = normalize_api_key(raw_lines[0]);
    }

    (api_key, model)
}

fn load_secrets_file(path: &Path) -> (Option<String>, Option<String>) {
    let Ok(text) = std::fs::read_to_string(path) else {
        return (None, None);
    };
    parse_secret_text(&text)
}

#[derive(Parser, Debug)]
#[command(name = "brain-rot")]
#[command(about = "Camera IPC → Gemini → brain_tts + cmd_vel + arm (JSON)")]
struct Args {
    #[arg(long, env = "BRAIN_ROT_IPC", default_value = "127.0.0.1:9842")]
    ipc: String,

    /// Character prompts + cameras + kinematics (YAML). If missing, legacy single-camera mode uses `topic_filter`.
    #[arg(long, env = "BRAIN_ROT_CHARACTER", default_value = "config/character.yaml")]
    character: PathBuf,

    /// Legacy: substring match when `character` file is missing, or extra filter if set.
    #[arg(long, env = "BRAIN_ROT_TOPIC_FILTER", default_value = "main_camera")]
    topic_filter: String,

    #[arg(long, default_value_t = 8000)]
    interval_ms: u64,

    #[arg(long, env = "GEMINI_MODEL")]
    model: Option<String>,

    #[arg(long, env = "GEMINI_API_KEY")]
    gemini_api_key: Option<String>,

    #[arg(long, env = "BRAIN_ROT_SECRETS_FILE", default_value = "secret.env")]
    secrets_file: PathBuf,

    /// Overrides the full multimodal text prompt from `character.yaml` (skips YAML prompt blocks).
    #[arg(long, env = "BRAIN_ROT_PROMPT")]
    prompt: Option<String>,

    /// Max image height in pixels before Gemini upload (~“240p”: height 240, width scaled). 0 = no resize.
    #[arg(long, env = "BRAIN_ROT_MAX_IMAGE_HEIGHT", default_value_t = 240)]
    max_image_height: u32,

    /// JPEG quality 1–100 after downscale (smaller = smaller files, faster upload).
    #[arg(long, env = "BRAIN_ROT_JPEG_QUALITY", default_value_t = 80)]
    jpeg_quality: u8,

    /// TCP bind for req-rep control (one JSON line in, one out): `ping`, `get_status`, `set_paused`.
    #[arg(long, env = "BRAIN_ROT_CONTROL_BIND", default_value = "127.0.0.1:9844")]
    control_bind: String,

    /// Only ingest `channel: "joints"` when the ROS topic contains this substring (default: `/mars/arm/state`).
    #[arg(long, env = "BRAIN_ROT_JOINT_TOPIC_FILTER", default_value = "arm/state")]
    joint_topic_filter: String,
}

#[derive(Debug, Deserialize)]
struct TelemetryLine {
    channel: String,
    topic: String,
    msg: Value,
}

fn compressed_image_to_jpeg_bytes(msg: &Value) -> Result<Vec<u8>> {
    let data = msg
        .get("data")
        .ok_or_else(|| anyhow!("CompressedImage missing data"))?;
    if let Some(s) = data.as_str() {
        return base64::Engine::decode(
            &base64::engine::general_purpose::STANDARD,
            s.replace(['\n', '\r', ' '], "").as_bytes(),
        )
        .map_err(|e| anyhow!("base64 decode: {e}"));
    }
    if let Some(arr) = data.as_array() {
        let mut out = Vec::with_capacity(arr.len());
        for x in arr {
            let b = x.as_u64().unwrap_or(0).min(255) as u8;
            out.push(b);
        }
        return Ok(out);
    }
    Err(anyhow!("CompressedImage data is neither base64 string nor byte array"))
}

fn mime_for_compressed(msg: &Value) -> &'static str {
    msg.get("format")
        .and_then(|f| f.as_str())
        .map(|f| {
            if f.contains("png") {
                "image/png"
            } else {
                "image/jpeg"
            }
        })
        .unwrap_or("image/jpeg")
}

fn drain_ordered_frames(
    mut snap: HashMap<String, CameraFrame>,
) -> Vec<(String, CameraFrame)> {
    let mut out = Vec::new();
    for id in ["front", "arm"] {
        if let Some(f) = snap.remove(id) {
            out.push((id.to_string(), f));
        }
    }
    let mut rest: Vec<_> = snap.into_iter().collect();
    rest.sort_by(|a, b| a.0.cmp(&b.0));
    out.extend(rest);
    out
}

async fn gemini_multimodal(
    client: &reqwest::Client,
    api_key: &str,
    model: &str,
    character: &CharacterFile,
    frames: &[(String, CameraFrame)],
    user_prompt: &str,
) -> Result<String> {
    let mut parts = Vec::new();
    for (cam_id, (topic, bytes, mime)) in frames {
        let label = character
            .cameras
            .get(cam_id)
            .map(|c| c.label.as_str())
            .unwrap_or(cam_id);
        parts.push(json!({
            "text": format!("Image [{}]: {} — ROS topic {}", cam_id, label, topic)
        }));
        let b64 = base64::Engine::encode(
            &base64::engine::general_purpose::STANDARD,
            bytes,
        );
        parts.push(json!({
            "inline_data": {"mime_type": mime, "data": b64}
        }));
    }
    parts.push(json!({ "text": user_prompt }));

    let url = format!(
        "https://generativelanguage.googleapis.com/v1beta/models/{}:generateContent",
        model
    );
    let body = json!({
        "contents": [{
            "role": "user",
            "parts": parts
        }]
    });
    let resp = client
        .post(&url)
        .query(&[("key", api_key)])
        .json(&body)
        .send()
        .await
        .context("Gemini HTTP request")?;
    let status = resp.status();
    let v: Value = resp.json().await.context("Gemini JSON body")?;
    if !status.is_success() {
        let body = v.to_string();
        let base: Error = anyhow!("Gemini error {}: {}", status, v);
        if body.contains("API_KEY_INVALID") || body.contains("API key not valid") {
            return Err(base).context(
                "Create a key at https://aistudio.google.com/apikey (Google AI Studio). \
                 Ensure GEMINI_API_KEY / secret.env has no extra spaces or quotes; \
                 `unset GEMINI_API_KEY` if an empty env var hides your secret.env value.",
            );
        }
        if status.as_u16() == 404 && body.contains("no longer available") {
            return Err(base).context(
                "Set GEMINI_MODEL or --model to a current id (e.g. gemini-2.5-flash). \
                 See https://ai.google.dev/gemini-api/docs/models",
            );
        }
        return Err(base);
    }
    let text = v
        .pointer("/candidates/0/content/parts/0/text")
        .and_then(|x| x.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let Some(text) = text else {
        return Err(anyhow!("Gemini response missing text: {}", v));
    };
    Ok(text)
}

async fn write_ipc_line(w: &mut OwnedWriteHalf, v: &Value) -> Result<()> {
    let mut line = serde_json::to_string(v)?;
    line.push('\n');
    w.write_all(line.as_bytes()).await?;
    Ok(())
}

async fn dispatch_model_json(w: &mut OwnedWriteHalf, v: &Value) -> Result<()> {
    if let Some(speech) = v.get("speech").and_then(|x| x.as_str()) {
        if !speech.trim().is_empty() {
            write_ipc_line(w, &json!({"op": "brain_tts", "text": speech.trim()})).await?;
        }
    }
    if let Some(cv) = v.get("cmd_vel") {
        if !cv.is_null() && cv.is_object() {
            let linear_x = cv.get("linear_x").and_then(|x| x.as_f64()).unwrap_or(0.0);
            let angular_z = cv.get("angular_z").and_then(|x| x.as_f64()).unwrap_or(0.0);
            write_ipc_line(
                w,
                &json!({"op": "cmd_vel", "linear_x": linear_x, "angular_z": angular_z}),
            )
            .await?;
        }
    }
    if let Some(arr) = v.get("arm_position_rad").and_then(|x| x.as_array()) {
        if !arr.is_empty() {
            let mut position = Vec::with_capacity(arr.len());
            for x in arr {
                position.push(x.as_f64().unwrap_or(0.0));
            }
            if position.len() == 6 {
                write_ipc_line(w, &json!({"op": "arm_joint_state", "position": position})).await?;
            } else {
                warn!(
                    "arm_position_rad expected 6 joints, got {}; skipping arm command",
                    position.len()
                );
            }
        }
    }
    Ok(())
}

#[tokio::main]
async fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::from_default_env()
                .add_directive("brain_rot=info".parse().unwrap()),
        )
        .init();

    let args = Args::parse();

    let (file_key, file_model) = load_secrets_file(&args.secrets_file);

    if args.secrets_file.exists() && file_key.is_none() && file_model.is_none() {
        warn!(
            "secrets file {} had no parsable GEMINI_API_KEY or MODEL lines",
            args.secrets_file.display()
        );
    }

    let from_cli_or_env = args
        .gemini_api_key
        .as_deref()
        .and_then(normalize_api_key);
    let key_from_env = from_cli_or_env.is_some();
    let api_key = from_cli_or_env
        .or(file_key)
        .context("set --gemini-api-key, GEMINI_API_KEY, or GEMINI_API_KEY in secret.env")?;

    if key_from_env {
        info!("using GEMINI_API_KEY from environment or --gemini-api-key");
    } else {
        info!("using GEMINI_API_KEY from {}", args.secrets_file.display());
    }

    let model = resolve_model_for_api(
        args.model
            .as_deref()
            .and_then(normalize_model)
            .or(file_model.and_then(|s| normalize_model(&s)))
            .unwrap_or_else(|| "gemini-2.5-flash".to_string()),
    );

    let character: Arc<CharacterFile> = if args.character.exists() {
        let c = character::load(&args.character)?;
        info!("loaded character from {}", args.character.display());
        Arc::new(c)
    } else {
        warn!(
            "{} not found — legacy mode (topic_filter={})",
            args.character.display(),
            args.topic_filter
        );
        Arc::new(character::legacy_single_camera(&args.topic_filter))
    };

    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(120))
        .build()
        .context("reqwest client")?;

    let paused = Arc::new(AtomicBool::new(false));
    let control_bind = args.control_bind.clone();
    let paused_ctl = paused.clone();
    tokio::spawn(async move {
        control::serve_control(&control_bind, paused_ctl).await;
    });

    let stream = TcpStream::connect(&args.ipc)
        .await
        .with_context(|| format!("connect telemetry IPC {}", args.ipc))?;
    info!("connected to robot-gateway telemetry IPC {}", args.ipc);
    info!(
        "Gemini image upload: max_height={} px, jpeg_quality={} (set BRAIN_ROT_MAX_IMAGE_HEIGHT=0 to disable resize)",
        args.max_image_height,
        args.jpeg_quality
    );
    info!(
        "control req-rep on {} (Conductor: brain_rot_control); set_paused skips Gemini + IPC dispatch",
        args.control_bind
    );

    let (read_half, mut write_half) = stream.into_split();

    let latest: Arc<Mutex<HashMap<String, CameraFrame>>> = Arc::new(Mutex::new(HashMap::new()));
    let latest_joints: Arc<Mutex<Option<Vec<f64>>>> = Arc::new(Mutex::new(None));
    let latest_reader = latest.clone();
    let joints_reader = latest_joints.clone();
    let character_reader = character.clone();
    let topic_filter_reader = args.topic_filter.clone();
    let joint_topic_filter_reader = args.joint_topic_filter.clone();

    tokio::spawn(async move {
        let mut reader = BufReader::new(read_half);
        let mut line = String::new();
        loop {
            line.clear();
            match reader.read_line(&mut line).await {
                Ok(0) => {
                    warn!("telemetry IPC closed (EOF)");
                    break;
                }
                Ok(_) => {
                    let trimmed = line.trim();
                    if trimmed.is_empty() {
                        continue;
                    }
                    let Ok(t) = serde_json::from_str::<TelemetryLine>(trimmed) else {
                        continue;
                    };

                    if t.channel == "joints" {
                        if !joint_topic_filter_reader.is_empty()
                            && !t.topic.contains(&joint_topic_filter_reader)
                        {
                            continue;
                        }
                        if let Some(pos) = joints::parse_arm_joint_positions(&t.msg) {
                            let mut g = joints_reader.lock().await;
                            *g = Some(pos);
                        }
                        continue;
                    }

                    if t.channel != "image" {
                        continue;
                    }
                    let mime_s = mime_for_compressed(&t.msg).to_string();
                    let Ok(bytes) = compressed_image_to_jpeg_bytes(&t.msg) else {
                        continue;
                    };
                    if bytes.is_empty() {
                        continue;
                    }

                    let id_opt = if character_reader.cameras.is_empty() {
                        if topic_filter_reader.is_empty() || t.topic.contains(&topic_filter_reader) {
                            Some("front".to_string())
                        } else {
                            None
                        }
                    } else {
                        character_reader.camera_id_for_topic(&t.topic)
                    };

                    let Some(id) = id_opt else {
                        continue;
                    };

                    let mut g = latest_reader.lock().await;
                    g.insert(id, (t.topic, bytes, mime_s));
                }
                Err(e) => {
                    error!("read IPC: {e}");
                    break;
                }
            }
        }
    });

    let mut tick = interval(Duration::from_millis(args.interval_ms));
    tick.set_missed_tick_behavior(MissedTickBehavior::Delay);

    let mut ctrl_c = std::pin::pin!(tokio::signal::ctrl_c());
    loop {
        tokio::select! {
            _ = ctrl_c.as_mut() => {
                info!("shutdown");
                break;
            }
            _ = tick.tick() => {
                if paused.load(Ordering::Relaxed) {
                    continue;
                }
                let snapshot = {
                    let mut g = latest.lock().await;
                    std::mem::take(&mut *g)
                };
                if snapshot.is_empty() {
                    continue;
                }
                let ordered = drain_ordered_frames(snapshot);
                if ordered.is_empty() {
                    continue;
                }

                let max_h = args.max_image_height;
                let jq = args.jpeg_quality.min(100);
                let ordered = tokio::task::spawn_blocking(move || {
                    ordered
                        .into_iter()
                        .map(|(id, frame)| (id, resize::downscale_frame(frame, max_h, jq)))
                        .collect::<Vec<_>>()
                })
                .await
                .context("resize task")?;

                let mut user_prompt = if let Some(ref p) = args.prompt {
                    p.clone()
                } else {
                    character.build_multimodal_prompt()
                };

                if let Some(j) = latest_joints.lock().await.clone() {
                    let jstr = serde_json::to_string(&j).unwrap_or_else(|_| "[]".to_string());
                    user_prompt.push_str(&format!(
                        "\n\nCurrent measured arm joint positions (rad), joint1..joint6 in order: {jstr}. \
                         Use this as the baseline pose. \
                         `arm_position_rad` must be null to hold this pose, or a JSON array of 6 absolute angles (rad) in the same order, within joint limits."
                    ));
                }

                match gemini_multimodal(
                    &client,
                    &api_key,
                    &model,
                    &character,
                    &ordered,
                    &user_prompt,
                ).await {
                    Ok(text) => {
                        info!("Gemini: {}", text.chars().take(200).collect::<String>());
                        match character::extract_json_object(&text) {
                            Ok(v) => {
                                if let Err(e) = dispatch_model_json(&mut write_half, &v).await {
                                    error!("IPC dispatch: {e:#}");
                                }
                            }
                            Err(e) => {
                                warn!("{e:#}; sending raw reply as TTS only");
                                let cmd = json!({"op": "brain_tts", "text": text.trim()});
                                let mut ln = serde_json::to_string(&cmd)?;
                                ln.push('\n');
                                let _ = write_half.write_all(ln.as_bytes()).await;
                            }
                        }
                    }
                    Err(e) => error!("Gemini: {e:#}"),
                }
            }
        }
    }

    Ok(())
}
