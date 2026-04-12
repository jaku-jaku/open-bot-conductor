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
use tokio::sync::{mpsc, Mutex};
use tokio::time::{interval, Duration, MissedTickBehavior};
use tracing::{debug, error, info, warn};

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

    /// Max image height in pixels before Gemini upload (width scaled to match). 0 = no resize.
    #[arg(long, env = "BRAIN_ROT_MAX_IMAGE_HEIGHT", default_value_t = 64)]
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

    /// If the model returns `arm_position_rad: null` but joint telemetry is available, substitute the
    /// latest measured 6-vector so IPC still sends a hold pose. Disable to treat null as "no arm command".
    #[arg(long, env = "BRAIN_ROT_ARM_NULL_HOLDS", default_value_t = true)]
    arm_null_holds: bool,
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

/// Returns true for models that support (and default to) thinking tokens.
/// Disabling thinking via `thinkingBudget: 0` is only valid for these models.
fn model_supports_thinking(model: &str) -> bool {
    model.contains("2.5")
}

/// Try to extract the completed `speech` value from a partial JSON string.
///
/// Returns `Some(speech)` once the closing quote of the speech value has arrived
/// in the stream, enabling TTS dispatch before the full JSON object is complete.
fn try_extract_speech(text: &str) -> Option<String> {
    let speech_pos = text.find("\"speech\"")?;
    let after = text[speech_pos + 8..].trim_start();
    let after = after.strip_prefix(':')?. trim_start();
    let after = after.strip_prefix('"')?;

    let mut prev_backslash = false;
    let mut end = None;
    for (i, c) in after.char_indices() {
        if c == '"' && !prev_backslash {
            end = Some(i);
            break;
        }
        prev_backslash = c == '\\' && !prev_backslash;
    }

    let end = end?;
    let raw = &after[..end];
    let s = raw
        .replace("\\\"", "\"")
        .replace("\\n", "\n")
        .replace("\\t", "\t")
        .replace("\\r", "\r")
        .replace("\\\\", "\\");
    Some(s)
}

/// Messages sent from a spawned Gemini task back to the main dispatch loop.
enum GeminiResult {
    /// Speech text extracted early from the SSE stream; dispatch TTS immediately.
    EarlyTts(String),
    /// Full streamed response accumulated. `tts_dispatched` is true when an
    /// `EarlyTts` message was already sent for this call.
    Complete {
        text: Result<String>,
        tts_dispatched: bool,
    },
}

/// Concatenate all `text` parts from a single Gemini response/chunk value.
fn extract_candidate_text(v: &Value) -> Option<String> {
    let parts = v
        .pointer("/candidates/0/content/parts")?
        .as_array()?;
    let mut out = String::new();
    for p in parts {
        if let Some(t) = p.get("text").and_then(|x| x.as_str()) {
            out.push_str(t);
        }
    }
    let t = out.trim();
    if t.is_empty() {
        None
    } else {
        Some(t.to_string())
    }
}

/// Streams a Gemini `streamGenerateContent` (SSE) request, sending results on `tx`.
///
/// Optimisations applied here:
/// - `thinkingBudget: 0` for 2.5-class models eliminates 2–6 s of thinking overhead.
/// - Static character context in `systemInstruction` (server-side prompt caching).
/// - SSE streaming lets us detect and dispatch TTS as soon as the `speech` value
///   is complete in the token stream, before `cmd_vel`/`arm` have been generated.
async fn gemini_stream(
    client: reqwest::Client,
    api_key: String,
    model: String,
    system_instruction: String,
    img_parts: Vec<Value>,
    user_suffix: String,
    tx: mpsc::UnboundedSender<GeminiResult>,
) {
    let url = format!(
        "https://generativelanguage.googleapis.com/v1beta/models/{}:streamGenerateContent",
        model
    );

    let mut gen_config = json!({ "responseMimeType": "application/json" });
    if model_supports_thinking(&model) {
        gen_config["thinkingConfig"] = json!({ "thinkingBudget": 0 });
    }

    let mut user_parts = img_parts;
    user_parts.push(json!({ "text": user_suffix }));

    let mut body = json!({
        "contents": [{ "role": "user", "parts": user_parts }],
        "generationConfig": gen_config,
    });
    if !system_instruction.is_empty() {
        body["systemInstruction"] = json!({ "parts": [{ "text": system_instruction }] });
    }

    let mut resp = match client
        .post(&url)
        .query(&[("key", &api_key), ("alt", &"sse".to_string())])
        .json(&body)
        .send()
        .await
        .context("Gemini HTTP request")
    {
        Ok(r) => r,
        Err(e) => {
            let _ = tx.send(GeminiResult::Complete { text: Err(e), tts_dispatched: false });
            return;
        }
    };

    let status = resp.status();
    if !status.is_success() {
        let body_text = resp.text().await.unwrap_or_default();
        let base: Error = anyhow!("Gemini error {}: {}", status, body_text);
        let err = if body_text.contains("API_KEY_INVALID") || body_text.contains("API key not valid") {
            base.context(
                "Create a key at https://aistudio.google.com/apikey (Google AI Studio). \
                 Ensure GEMINI_API_KEY / secret.env has no extra spaces or quotes; \
                 `unset GEMINI_API_KEY` if an empty env var hides your secret.env value.",
            )
        } else if status.as_u16() == 404 && body_text.contains("no longer available") {
            base.context(
                "Set GEMINI_MODEL or --model to a current id (e.g. gemini-2.5-flash). \
                 See https://ai.google.dev/gemini-api/docs/models",
            )
        } else {
            base
        };
        let _ = tx.send(GeminiResult::Complete { text: Err(err), tts_dispatched: false });
        return;
    }

    let mut line_buf = String::new();
    let mut accumulated = String::new();
    let mut tts_dispatched = false;

    loop {
        match resp.chunk().await {
            Ok(None) => break,
            Ok(Some(chunk)) => {
                line_buf.push_str(&String::from_utf8_lossy(&chunk));

                // Consume all complete lines from the buffer.
                while let Some(newline_pos) = line_buf.find('\n') {
                    let line = line_buf[..newline_pos].trim_end_matches('\r').to_string();
                    line_buf = line_buf[newline_pos + 1..].to_string();

                    let data = match line.strip_prefix("data: ") {
                        Some(d) => d.trim(),
                        None => continue,
                    };
                    if data.is_empty() || data == "[DONE]" {
                        continue;
                    }

                    let v: Value = match serde_json::from_str(data) {
                        Ok(v) => v,
                        Err(_) => continue,
                    };

                    if let Some(chunk_text) = extract_candidate_text(&v) {
                        accumulated.push_str(&chunk_text);

                        if !tts_dispatched {
                            if let Some(speech) = try_extract_speech(&accumulated) {
                                if !speech.trim().is_empty() {
                                    let _ = tx.send(GeminiResult::EarlyTts(speech));
                                }
                                // Mark handled even if speech was empty.
                                tts_dispatched = true;
                            }
                        }
                    }
                }
            }
            Err(e) => {
                let _ = tx.send(GeminiResult::Complete {
                    text: Err(anyhow::Error::from(e).context("Gemini stream chunk")),
                    tts_dispatched,
                });
                return;
            }
        }
    }

    let _ = tx.send(GeminiResult::Complete {
        text: Ok(accumulated),
        tts_dispatched,
    });
}

async fn write_ipc_line(w: &mut OwnedWriteHalf, v: &Value) -> Result<()> {
    let mut line = serde_json::to_string(v)?;
    line.push('\n');
    w.write_all(line.as_bytes()).await?;
    Ok(())
}

/// Dispatch parsed model JSON to gateway IPC.
/// `skip_tts` suppresses the `brain_tts` write when EarlyTts already sent it.
async fn dispatch_model_json(w: &mut OwnedWriteHalf, v: &Value, skip_tts: bool) -> Result<()> {
    if !skip_tts {
        if let Some(speech) = v.get("speech").and_then(|x| x.as_str()) {
            if !speech.trim().is_empty() {
                write_ipc_line(w, &json!({"op": "brain_tts", "text": speech.trim()})).await?;
                info!(
                    "IPC → gateway: brain_tts ({} chars)",
                    speech.trim().len()
                );
            }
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
            info!("IPC → gateway: cmd_vel linear_x={linear_x} angular_z={angular_z}");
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
                info!("IPC → gateway: arm_joint_state (6 joints); if arm does not move, enable Self active arm in Conductor (robot-gateway drops arm IPC when disabled)");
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

/// When the model outputs `arm_position_rad: null` but we have a 6-DOF snapshot, treat that as "hold"
/// (fixes older prompts that said null means hold; still allows skipping when no telemetry yet).
fn apply_arm_null_hold(v: &mut Value, joints: Option<Vec<f64>>, enabled: bool) {
    if !enabled {
        return;
    }
    let Some(j) = joints else {
        return;
    };
    if j.len() != 6 {
        return;
    }
    if v.get("arm_position_rad").is_some_and(|x| x.is_null()) {
        v["arm_position_rad"] = json!(j);
        debug!("arm_position_rad was null — using latest joint telemetry (hold)");
    }
}

#[cfg(test)]
mod arm_null_hold_tests {
    use super::*;

    #[test]
    fn null_replaced_when_six_joints() {
        let mut v = json!({"speech": "", "arm_position_rad": null});
        apply_arm_null_hold(&mut v, Some(vec![0.1, 0.2, 0.3, 0.4, 0.5, 0.6]), true);
        assert_eq!(v["arm_position_rad"].as_array().unwrap().len(), 6);
    }

    #[test]
    fn null_unchanged_when_disabled() {
        let mut v = json!({"speech": "", "arm_position_rad": null});
        apply_arm_null_hold(&mut v, Some(vec![0.0; 6]), false);
        assert!(v["arm_position_rad"].is_null());
    }
}

#[cfg(test)]
mod speech_extract_tests {
    use super::*;

    #[test]
    fn extracts_speech_from_complete_json() {
        let s = r#"{"speech":"Hello world","cmd_vel":null}"#;
        assert_eq!(try_extract_speech(s).as_deref(), Some("Hello world"));
    }

    #[test]
    fn extracts_speech_from_partial_json() {
        // Only the speech value has arrived so far.
        let s = r#"{"speech":"Hi there","#;
        assert_eq!(try_extract_speech(s).as_deref(), Some("Hi there"));
    }

    #[test]
    fn returns_none_when_speech_not_yet_complete() {
        let s = r#"{"speech":"Hello"#; // closing quote not yet received
        assert_eq!(try_extract_speech(s), None);
    }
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

    info!(
        model = %model,
        thinking_disabled = model_supports_thinking(&model),
        "Gemini model"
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
    info!(
        "BRAIN_ROT_ARM_NULL_HOLDS={} — if true, model `arm_position_rad: null` uses latest joint telemetry as hold",
        args.arm_null_holds
    );

    let (read_half, mut write_half) = stream.into_split();

    let latest: Arc<Mutex<HashMap<String, CameraFrame>>> = Arc::new(Mutex::new(HashMap::new()));
    let latest_joints: Arc<Mutex<Option<Vec<f64>>>> = Arc::new(Mutex::new(None));
    let latest_reader = latest.clone();
    let joints_reader = latest_joints.clone();
    let character_reader = character.clone();
    let topic_filter_reader = args.topic_filter.clone();
    let joint_topic_filter_reader = args.joint_topic_filter.clone();
    let arm_null_holds = args.arm_null_holds;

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

    // Channel for results from spawned Gemini tasks.
    let (gemini_tx, mut gemini_rx) = mpsc::unbounded_channel::<GeminiResult>();
    // Guard: only one Gemini call in flight at a time.
    let gemini_busy = Arc::new(AtomicBool::new(false));

    let mut tick = interval(Duration::from_millis(args.interval_ms));
    tick.set_missed_tick_behavior(MissedTickBehavior::Delay);

    let mut ctrl_c = std::pin::pin!(tokio::signal::ctrl_c());
    loop {
        tokio::select! {
            biased;

            _ = ctrl_c.as_mut() => {
                info!("shutdown");
                break;
            }

            // Process Gemini results as soon as they arrive — this arm is checked before
            // tick so fresh TTS/motion reaches the robot before we fire the next request.
            Some(msg) = gemini_rx.recv() => {
                match msg {
                    GeminiResult::EarlyTts(speech) => {
                        if !speech.trim().is_empty() {
                            let cmd = json!({"op": "brain_tts", "text": speech.trim()});
                            let mut ln = serde_json::to_string(&cmd).unwrap_or_default();
                            ln.push('\n');
                            if let Err(e) = write_half.write_all(ln.as_bytes()).await {
                                error!("IPC early TTS: {e:#}");
                            } else {
                                info!("IPC → gateway: brain_tts early ({} chars)", speech.trim().len());
                            }
                        }
                    }
                    GeminiResult::Complete { text, tts_dispatched } => {
                        gemini_busy.store(false, Ordering::Relaxed);
                        match text {
                            Ok(text) => {
                                debug!(response = %text, "Gemini raw");
                                let preview: String = text.chars().take(512).collect();
                                info!("Gemini ({} chars): {}", text.len(), preview);
                                match character::extract_json_object(&text) {
                                    Ok(mut v) => {
                                        let joints_snap = latest_joints.lock().await.clone();
                                        apply_arm_null_hold(&mut v, joints_snap, arm_null_holds);
                                        if let Err(e) = dispatch_model_json(&mut write_half, &v, tts_dispatched).await {
                                            error!("IPC dispatch: {e:#}");
                                        }
                                    }
                                    Err(e) => {
                                        if !tts_dispatched {
                                            warn!("{e:#}; sending raw reply as TTS only");
                                            let cmd = json!({"op": "brain_tts", "text": text.trim()});
                                            let mut ln = serde_json::to_string(&cmd).unwrap_or_default();
                                            ln.push('\n');
                                            let _ = write_half.write_all(ln.as_bytes()).await;
                                        } else {
                                            warn!("{e:#}; TTS already dispatched, skipping fallback");
                                        }
                                    }
                                }
                            }
                            Err(e) => error!("Gemini: {e:#}"),
                        }
                    }
                }
            }

            _ = tick.tick() => {
                if paused.load(Ordering::Relaxed) {
                    continue;
                }
                if gemini_busy.load(Ordering::Relaxed) {
                    debug!("tick: Gemini still in flight, skipping");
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
                let ordered = match tokio::task::spawn_blocking(move || {
                    ordered
                        .into_iter()
                        .map(|(id, frame)| (id, resize::downscale_frame(frame, max_h, jq)))
                        .collect::<Vec<_>>()
                })
                .await
                .context("resize task") {
                    Ok(o) => o,
                    Err(e) => { error!("resize: {e:#}"); continue; }
                };

                // Build image parts (label + inline_data) for the Gemini request.
                let mut img_parts: Vec<Value> = Vec::new();
                for (cam_id, (topic, bytes, mime)) in &ordered {
                    let label = character
                        .cameras
                        .get(cam_id)
                        .map(|c| c.label.as_str())
                        .unwrap_or(cam_id);
                    img_parts.push(json!({
                        "text": format!("Image [{}]: {} — ROS topic {}", cam_id, label, topic)
                    }));
                    let b64 = base64::Engine::encode(
                        &base64::engine::general_purpose::STANDARD,
                        bytes,
                    );
                    img_parts.push(json!({
                        "inline_data": {"mime_type": mime, "data": b64}
                    }));
                }

                // Build the per-turn user suffix (camera hint + joint telemetry).
                // Static character context is sent as systemInstruction instead.
                let (system_instruction, user_suffix) = if let Some(ref p) = args.prompt {
                    // Legacy override: full prompt in user turn, no system instruction.
                    (String::new(), p.clone())
                } else {
                    let mut suffix = character.build_user_suffix().to_string();
                    if let Some(j) = latest_joints.lock().await.clone() {
                        let jstr = serde_json::to_string(&j).unwrap_or_else(|_| "[]".to_string());
                        suffix.push_str(&format!(
                            "\n\nCurrent measured arm joint positions (rad), joint1..joint6 in order: {jstr}. \
                             Baseline for `arm_position_rad`: six absolute angles in that order (within joint limits), \
                             or null to keep the current arm pose when joint telemetry is present."
                        ));
                    }
                    (character.build_system_instruction(), suffix)
                };

                gemini_busy.store(true, Ordering::Relaxed);
                let tx = gemini_tx.clone();
                let client_clone = client.clone();
                let api_key_clone = api_key.clone();
                let model_clone = model.clone();
                tokio::spawn(async move {
                    gemini_stream(
                        client_clone,
                        api_key_clone,
                        model_clone,
                        system_instruction,
                        img_parts,
                        user_suffix,
                        tx,
                    )
                    .await;
                });
            }
        }
    }

    Ok(())
}
