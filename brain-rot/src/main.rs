//! Multi-agent brain-rot: three parallel Gemini loops sharing one robot-gateway IPC connection.
//!
//!  ARM   (GEMINI_API_KEY)   – arm camera  → arm_joints + neck + expressive jibberish     (~4 s)
//!  NAV   (GEMINI_API_KEY_2) – head camera → cmd_vel only, silent navigation              (~2 s)
//!  VOICE (GEMINI_API_KEY_3) – both cameras → speech + orchestration (arm/nav mode seeds) (~9 s)
//!
//! Falls back to the original single-agent mode when only GEMINI_API_KEY is set.

mod character;
mod control;
mod emotions;
mod neck_motion;
mod joints;
mod purpose;
mod resize;
mod verbal;

use std::collections::{HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicI32, Ordering};
use std::sync::Arc;

use anyhow::{anyhow, Context, Error, Result};
use clap::Parser;
use serde::Deserialize;
use serde_json::{json, Value};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::unix::OwnedWriteHalf;
use tokio::net::UnixStream;
use tokio::sync::{mpsc, Mutex};
use tokio::time::{interval, Duration, Instant, MissedTickBehavior};
use tracing::{debug, error, info, warn};

use character::CharacterFile;
use resize::CameraFrame;

// ---------------------------------------------------------------------------
// Key / model normalisation
// ---------------------------------------------------------------------------

fn normalize_api_key(s: &str) -> Option<String> {
    let t = s
        .trim()
        .trim_start_matches('\u{feff}')
        .trim_matches(|c| c == '"' || c == '\'');
    if t.is_empty() { None } else { Some(t.to_string()) }
}

fn normalize_model(s: &str) -> Option<String> {
    let t = s.trim().trim_start_matches('\u{feff}').trim_matches(|c| c == '"' || c == '\'');
    if t.is_empty() { None } else { Some(t.to_string()) }
}

fn resolve_model_for_api(model: String) -> String {
    let m = model.trim().trim_start_matches("models/").trim().to_string();
    if m == "gemini-2.0-flash" {
        warn!(
            "GEMINI_MODEL is gemini-2.0-flash (unavailable for new keys); using gemini-2.5-flash — update secret.env or GEMINI_MODEL"
        );
        return "gemini-2.5-flash".to_string();
    }
    m
}

// ---------------------------------------------------------------------------
// Secret file — holds up to three API keys + optional model override
// ---------------------------------------------------------------------------

struct SecretEnv {
    api_key: Option<String>,
    api_key_2: Option<String>,
    api_key_3: Option<String>,
    model: Option<String>,
    model_2: Option<String>,
    model_3: Option<String>,
    llm_provider: Option<String>,
    llm_base_url: Option<String>,
}

fn parse_secret_text(text: &str) -> SecretEnv {
    let mut api_key = None;
    let mut api_key_2 = None;
    let mut api_key_3 = None;
    let mut model = None;
    let mut model_2 = None;
    let mut model_3 = None;
    let mut llm_provider = None;
    let mut llm_base_url = None;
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
                "GEMINI_API_KEY_2" => {
                    api_key_2 = normalize_api_key(v);
                }
                "GEMINI_API_KEY_3" => {
                    api_key_3 = normalize_api_key(v);
                }
                "MODEL" | "GEMINI_MODEL" => model = normalize_model(v),
                "GEMINI_MODEL_2" => model_2 = normalize_model(v),
                "GEMINI_MODEL_3" => model_3 = normalize_model(v),
                "LLM_PROVIDER" => llm_provider = normalize_model(v),
                "LLM_BASE_URL" => llm_base_url = normalize_model(v),
                _ => {}
            }
        } else {
            raw_lines.push(line);
        }
    }

    if api_key.is_none() && raw_lines.len() == 1 {
        api_key = normalize_api_key(raw_lines[0]);
    }

    SecretEnv { api_key, api_key_2, api_key_3, model, model_2, model_3, llm_provider, llm_base_url }
}

fn load_secrets_file(path: &Path) -> SecretEnv {
    let Ok(text) = std::fs::read_to_string(path) else {
        return SecretEnv { api_key: None, api_key_2: None, api_key_3: None, model: None, model_2: None, model_3: None, llm_provider: None, llm_base_url: None };
    };
    parse_secret_text(&text)
}

// ---------------------------------------------------------------------------
// CLI arguments
// ---------------------------------------------------------------------------

#[derive(Parser, Debug)]
#[command(name = "brain-rot")]
#[command(about = "Camera IPC → Gemini (3 parallel agents) → brain_tts + cmd_vel + arm (JSON)")]
struct Args {
    #[arg(long, env = "BRAIN_ROT_IPC", default_value = "/tmp/rg-telemetry.sock")]
    ipc: String,

    /// Character prompts + cameras + kinematics (YAML).
    #[arg(long, env = "BRAIN_ROT_CHARACTER", default_value = "config/default/character.yaml")]
    character: PathBuf,

    /// Legacy topic filter used only when character file is absent.
    #[arg(long, env = "BRAIN_ROT_TOPIC_FILTER", default_value = "main_camera")]
    topic_filter: String,

    /// Legacy single-agent interval (used when only one key is present).
    #[arg(long, default_value_t = 8000)]
    interval_ms: u64,

    #[arg(long, env = "GEMINI_MODEL")]
    model: Option<String>,

    /// LLM provider: "gemini" (default) or "openai" (OpenAI-compatible, e.g. LM Studio).
    #[arg(long, env = "LLM_PROVIDER")]
    llm_provider: Option<String>,

    /// Base URL for OpenAI-compatible provider (e.g. http://127.0.0.1:1234).
    #[arg(long, env = "LLM_BASE_URL")]
    llm_base_url: Option<String>,

    /// ARM agent API key (arm camera → arm movements + jibberish).
    #[arg(long, env = "GEMINI_API_KEY")]
    gemini_api_key: Option<String>,

    /// NAV agent API key (head camera → base navigation, silent).
    #[arg(long, env = "GEMINI_API_KEY_2")]
    gemini_api_key_2: Option<String>,

    /// VOICE agent API key (both cameras → speech + orchestration).
    #[arg(long, env = "GEMINI_API_KEY_3")]
    gemini_api_key_3: Option<String>,

    #[arg(long, env = "BRAIN_ROT_SECRETS_FILE", default_value = "secret.env")]
    secrets_file: PathBuf,

    /// Override multimodal prompt (single-agent legacy mode only).
    #[arg(long, env = "BRAIN_ROT_PROMPT")]
    prompt: Option<String>,

    /// Max image height in pixels before Gemini upload. 0 = no resize.
    #[arg(long, env = "BRAIN_ROT_MAX_IMAGE_HEIGHT", default_value_t = 64)]
    max_image_height: u32,

    /// JPEG quality 1–100 after downscale.
    #[arg(long, env = "BRAIN_ROT_JPEG_QUALITY", default_value_t = 80)]
    jpeg_quality: u8,

    /// TCP bind for req-rep control: ping, get_status, set_paused.
    #[arg(long, env = "BRAIN_ROT_CONTROL_BIND", default_value = "/tmp/br-control.sock")]
    control_bind: String,

    /// Substring filter for joint state telemetry.
    #[arg(long, env = "BRAIN_ROT_JOINT_TOPIC_FILTER", default_value = "arm/state")]
    joint_topic_filter: String,

    /// Delay between consecutive TTS sentences in ms (0 = legacy blob mode).
    #[arg(long, env = "BRAIN_ROT_TTS_SENTENCE_DELAY_MS", default_value_t = 800)]
    tts_sentence_delay_ms: u64,

    /// Emotions animation file (YAML). When present, injects available emotion names into the ARM
    /// agent system prompt and plays keyframes when ARM output includes `"emotion": "<name>"`.
    #[arg(long, env = "BRAIN_ROT_EMOTIONS", default_value = "config/emotions.yaml")]
    emotions: PathBuf,

    /// Verbal voice lines file (YAML). Maps emotion names to spoken TTS lines,
    /// overriding the `voice_lines` defined inside emotions.yaml.
    #[arg(long, env = "BRAIN_ROT_VERBALS", default_value = "config/verbal.yaml")]
    verbals: PathBuf,

    /// Neck motion presets (YAML). When present, injects tags into the ARM agent prompt and plays
    /// sequences when output includes `"neck_motion": "<tag>"`.
    #[arg(long, env = "BRAIN_ROT_NECK_MOTIONS", default_value = "config/neck-motion.yaml")]
    neck_motions: PathBuf,

    /// Persistent memory file (YAML). Built at runtime by the VOICE agent —
    /// observations, theories, people, and open questions accumulate here
    /// across sessions.
    #[arg(long, env = "BRAIN_ROT_MEMORY", default_value = "config/default/memory.yaml")]
    memory: PathBuf,

    /// Mission and priorities (YAML). When present, prepended to every agent system prompt.
    #[arg(long, env = "BRAIN_ROT_PURPOSE", default_value = "config/default/purpose.yaml")]
    purpose: PathBuf,

    /// Skills catalog (YAML). Used when `purpose.yaml` has `free_will: true`.
    #[arg(long, env = "BRAIN_ROT_SKILLS", default_value = "config/skills.yaml")]
    skills: PathBuf,

    /// Skills IPC socket (same port that conductor-ui / MCP server use for send_action_goal).
    #[arg(long, env = "BRAIN_ROT_SKILLS_IPC", default_value = "/tmp/rg-skills.sock")]
    skills_ipc: String,
}

// ---------------------------------------------------------------------------
// Telemetry / IPC helpers
// ---------------------------------------------------------------------------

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
        .map(|f| if f.contains("png") { "image/png" } else { "image/jpeg" })
        .unwrap_or("image/jpeg")
}

async fn write_ipc_locked(write: &Arc<Mutex<OwnedWriteHalf>>, v: &Value) -> Result<()> {
    let mut line = serde_json::to_string(v)?;
    line.push('\n');
    write.lock().await.write_all(line.as_bytes()).await?;
    Ok(())
}

/// Fire-and-forget skill dispatch via the skills IPC socket.
/// Connects, sends a `send_action_goal` JSON line, reads one reply line, logs result.
/// Runs in a spawned task so it never blocks the voice agent loop.
async fn dispatch_skill_via_ipc(skills_ipc: String, skill_type: String, inputs: Value) {
    let inputs_str = serde_json::to_string(&inputs).unwrap_or_else(|_| "{}".to_string());
    let req = json!({
        "op": "send_action_goal",
        "id": format!("brain-rot-skill-{}", chrono::Utc::now().timestamp_millis()),
        "action": "execute_skill",
        "type": "brain_messages/action/ExecuteSkill",
        "goal": {
            "skill_type": skill_type,
            "inputs": inputs_str,
        },
    });
    info!("[SKILL] dispatching {skill_type} inputs={inputs_str}");
    let line = match serde_json::to_string(&req) {
        Ok(l) => l,
        Err(e) => {
            error!("[SKILL] serialize: {e:#}");
            return;
        }
    };
    let stream = match UnixStream::connect(&skills_ipc).await {
        Ok(s) => s,
        Err(e) => {
            error!("[SKILL] connect {skills_ipc}: {e:#}");
            return;
        }
    };
    let (r, mut w) = stream.into_split();
    if let Err(e) = w.write_all(format!("{line}\n").as_bytes()).await {
        error!("[SKILL] write: {e:#}");
        return;
    }
    // Read reply (gateway sends exactly one JSON line back).
    let mut reader = BufReader::new(r);
    let mut reply = String::new();
    match tokio::time::timeout(Duration::from_secs(300), reader.read_line(&mut reply)).await {
        Ok(Ok(_)) => {
            let preview: String = reply.trim().chars().take(300).collect();
            info!("[SKILL] reply for {skill_type}: {preview}");
        }
        Ok(Err(e)) => error!("[SKILL] read reply: {e:#}"),
        Err(_) => error!("[SKILL] timeout waiting for {skill_type} reply (300s)"),
    }
}

/// Timeline events for conductor-ui (`robot-gateway` rebroadcasts as `channel: "brain_trace"`).
#[derive(Clone)]
struct TraceMeta {
    t0: Instant,
    model: String,
}

async fn emit_brain_trace(
    write: &Arc<Mutex<OwnedWriteHalf>>,
    agent: &str,
    event: &str,
    cycle_start: Instant,
    model: Option<&str>,
    detail: Option<Value>,
) {
    let elapsed_ms = cycle_start.elapsed().as_secs_f64() * 1000.0;
    let mut v = json!({
        "op": "brain_trace",
        "agent": agent,
        "event": event,
        "elapsed_ms": elapsed_ms,
    });
    if let Some(m) = model {
        v["model"] = json!(m);
    }
    if let Some(d) = detail {
        v["detail"] = d;
    }
    if let Err(e) = write_ipc_locked(write, &v).await {
        debug!("brain_trace IPC: {e:#}");
    }
}

fn trace_meta(trace: &Option<(Arc<Mutex<OwnedWriteHalf>>, &'static str, Instant, String)>) -> Option<TraceMeta> {
    trace.as_ref().map(|(_, _, t0, m)| TraceMeta {
        t0: *t0,
        model: m.clone(),
    })
}

// ---------------------------------------------------------------------------
// Persistent memory — built at runtime, survives across sessions
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, Default)]
struct Memory {
    entries: Vec<MemoryEntry>,
    path: PathBuf,
}

#[derive(Clone, Debug)]
struct MemoryEntry {
    timestamp: String,
    category: String, // "observation", "person", "theory", "question", "resolved"
    text: String,
}

impl Memory {
    fn load(path: &Path) -> Self {
        let mut mem = Memory { entries: Vec::new(), path: path.to_path_buf() };
        let Ok(text) = std::fs::read_to_string(path) else { return mem; };
        let Ok(docs) = serde_yaml::from_str::<serde_yaml::Value>(&text) else { return mem; };
        if let Some(arr) = docs.get("entries").and_then(|v| v.as_sequence()) {
            for item in arr {
                let ts = item.get("timestamp").and_then(|v| v.as_str()).unwrap_or("").to_string();
                let cat = item.get("category").and_then(|v| v.as_str()).unwrap_or("observation").to_string();
                let txt = item.get("text").and_then(|v| v.as_str()).unwrap_or("").to_string();
                if !txt.is_empty() {
                    mem.entries.push(MemoryEntry { timestamp: ts, category: cat, text: txt });
                }
            }
        }
        mem
    }

    fn append(&mut self, category: &str, text: &str) {
        let ts = chrono::Local::now().format("%Y-%m-%d %H:%M:%S").to_string();
        self.entries.push(MemoryEntry {
            timestamp: ts,
            category: category.to_string(),
            text: text.to_string(),
        });
        self.compact();
        if let Err(e) = self.save() {
            warn!("[MEMORY] failed to save: {e:#}");
        }
    }

    fn compact(&mut self) {
        const MAX_ENTRIES: usize = 50;
        if self.entries.len() > MAX_ENTRIES {
            let excess = self.entries.len() - MAX_ENTRIES;
            self.entries.drain(..excess);
        }
    }

    fn save(&self) -> Result<()> {
        let mut yaml_entries: Vec<serde_yaml::Value> = Vec::new();
        for e in &self.entries {
            let mut map = serde_yaml::Mapping::new();
            map.insert(
                serde_yaml::Value::String("timestamp".into()),
                serde_yaml::Value::String(e.timestamp.clone()),
            );
            map.insert(
                serde_yaml::Value::String("category".into()),
                serde_yaml::Value::String(e.category.clone()),
            );
            map.insert(
                serde_yaml::Value::String("text".into()),
                serde_yaml::Value::String(e.text.clone()),
            );
            yaml_entries.push(serde_yaml::Value::Mapping(map));
        }
        let mut root = serde_yaml::Mapping::new();
        root.insert(
            serde_yaml::Value::String("entries".into()),
            serde_yaml::Value::Sequence(yaml_entries),
        );
        let text = serde_yaml::to_string(&serde_yaml::Value::Mapping(root))
            .context("serialize memory")?;
        if let Some(parent) = self.path.parent() {
            std::fs::create_dir_all(parent).ok();
        }
        std::fs::write(&self.path, text).with_context(|| format!("write {}", self.path.display()))?;
        info!("[MEMORY] saved {} entries to {}", self.entries.len(), self.path.display());
        Ok(())
    }

    fn prompt_block(&self) -> String {
        if self.entries.is_empty() {
            return "Your long-term memory is empty — you're experiencing everything for the first time. Be curious!".to_string();
        }
        let mut out = String::from("YOUR LONG-TERM MEMORY (built from past sessions and this one):\n");
        for e in &self.entries {
            out.push_str(&format!("  [{}] {}: {}\n", e.timestamp, e.category, e.text));
        }
        out.push_str("Use this memory actively — reference it, update your theories, notice changes.");
        out
    }
}

// ---------------------------------------------------------------------------
// Emoji → motion mapping — instant physical reactions to chat emojis
// ---------------------------------------------------------------------------

struct EmojiMotion {
    emotion: Option<&'static str>,
    neck_motion: Option<&'static str>,
    tts: Option<&'static str>,
}

fn emoji_to_motion(emoji: &str) -> Option<EmojiMotion> {
    Some(match emoji {
        "👋" | "🤚" | "✋" | "🖐️" | "🖐" =>
            EmojiMotion { emotion: Some("wave"), neck_motion: Some("cute_lookup"), tts: Some("Hey there!") },
        "😊" | "😄" | "😁" | "🙂" | "😀" | "😃" | "☺️" | "☺" =>
            EmojiMotion { emotion: Some("happy"), neck_motion: Some("nod_twice"), tts: Some("That makes me happy.") },
        "😢" | "😭" | "😞" | "😔" | "🥺" | "😿" =>
            EmojiMotion { emotion: Some("sad"), neck_motion: Some("upset"), tts: Some("Oh no.") },
        "🤔" | "🧐" | "💭" | "❓" | "❔" =>
            EmojiMotion { emotion: Some("thinking"), neck_motion: Some("nod"), tts: Some("Hmm, let me think about that.") },
        "😠" | "😡" | "🤬" | "💢" | "😤" =>
            EmojiMotion { emotion: Some("angry"), neck_motion: Some("lookdown-shake"), tts: Some("That's frustrating.") },
        "🎉" | "🥳" | "🎊" | "🏆" | "🏅" | "🎖️" | "🎖" =>
            EmojiMotion { emotion: Some("celebrate"), neck_motion: Some("nod_nod_nod"), tts: Some("We did it!") },
        "👊" | "✊" | "💪" | "🤜" | "🤛" =>
            EmojiMotion { emotion: Some("fist_pump"), neck_motion: Some("nod_three"), tts: Some("Yes!") },
        "😳" | "🫣" | "🙈" | "😶" | "🤭" =>
            EmojiMotion { emotion: Some("shy"), neck_motion: Some("cute_lookup"), tts: Some("Oh, well...") },
        "🤩" | "🔥" | "⚡" | "💥" | "✨" | "🚀" =>
            EmojiMotion { emotion: Some("excited_spin"), neck_motion: None, tts: Some("Whoa!") },
        "👀" | "🔍" | "🔎" | "👁️" | "👁" =>
            EmojiMotion { emotion: Some("look_around"), neck_motion: Some("slow_sweep"), tts: Some("Let me look around.") },
        "👍" | "👌" | "✅" | "☑️" | "☑" | "🆗" =>
            EmojiMotion { emotion: None, neck_motion: Some("nod_nod_nod"), tts: Some("Got it!") },
        "👎" | "❌" | "🚫" | "⛔" =>
            EmojiMotion { emotion: None, neck_motion: Some("lookdown-shake"), tts: Some("No? Alright.") },
        "😴" | "💤" | "🥱" | "😪" =>
            EmojiMotion { emotion: Some("rest"), neck_motion: Some("slow_sweep"), tts: Some("Taking it easy.") },
        "❤️" | "❤" | "💕" | "💖" | "💗" | "💓" | "🥰" | "😍" =>
            EmojiMotion { emotion: Some("happy"), neck_motion: Some("nod_nod_nod"), tts: Some("Aw, thanks!") },
        "🤷" | "🤷‍♂️" | "🤷‍♀️" =>
            EmojiMotion { emotion: Some("thinking"), neck_motion: Some("slow_sweep"), tts: Some("Not sure either.") },
        "😱" | "😨" | "😰" | "🫨" =>
            EmojiMotion { emotion: Some("shy"), neck_motion: Some("upset-lookup"), tts: Some("Whoa, that's a lot.") },
        "🙏" | "🤝" | "🫡" =>
            EmojiMotion { emotion: None, neck_motion: Some("nod_twice"), tts: Some("Of course.") },
        "🤖" | "🦾" | "🦿" =>
            EmojiMotion { emotion: Some("wave"), neck_motion: Some("cute_lookup"), tts: Some("That's me!") },
        "🎵" | "🎶" | "🎤" | "🎸" | "🎹" =>
            EmojiMotion { emotion: Some("excited_spin"), neck_motion: None, tts: Some("Music time!") },
        "📸" | "📷" | "🤳" | "📹" =>
            EmojiMotion { emotion: Some("look_around"), neck_motion: Some("cute_lookup"), tts: Some("Picture time! Let me pose.") },
        _ => return None,
    })
}

/// Extract all emoji characters from a string.
fn extract_emojis(text: &str) -> Vec<String> {
    let mut emojis = Vec::new();
    let chars: Vec<char> = text.chars().collect();
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        if is_emoji_start(c) {
            let mut emoji = String::new();
            emoji.push(c);
            i += 1;
            while i < chars.len() && is_emoji_continuation(chars[i]) {
                emoji.push(chars[i]);
                i += 1;
            }
            emojis.push(emoji);
        } else {
            i += 1;
        }
    }
    emojis
}

fn is_emoji_start(c: char) -> bool {
    let n = c as u32;
    matches!(n,
        0x200D |            // ZWJ
        0x231A..=0x231B |   // watch, hourglass
        0x23E9..=0x23FA |   // media controls
        0x25AA..=0x25FE |   // geometric shapes
        0x2600..=0x27BF |   // misc symbols + dingbats
        0x2934..=0x2935 |   // arrows
        0x2B05..=0x2B07 |   // arrows
        0x2B50..=0x2B55 |   // stars, circles
        0x3030 | 0x303D | 0x3297 | 0x3299 |
        0xFE00..=0xFE0F |   // variation selectors
        0x1F300..=0x1F9FF | // emoticons, symbols, pictographs
        0x1FA00..=0x1FAFF   // supplemental symbols
    )
}

fn is_emoji_continuation(c: char) -> bool {
    let n = c as u32;
    is_emoji_start(c) || matches!(n,
        0xFE0F | // variation selector 16
        0x200D | // ZWJ
        0x20E3 | // combining enclosing keycap
        0x1F3FB..=0x1F3FF | // skin tones
        0xE0020..=0xE007F   // tag characters (flags)
    )
}

/// Event sent from IPC reader when an emoji is detected in a transcript.
#[derive(Debug)]
struct EmojiEvent {
    emoji: String,
    emotion: Option<String>,
    neck_motion: Option<String>,
    tts: Option<String>,
}

// ---------------------------------------------------------------------------
// Orchestrator state — published by VOICE agent, read by ARM + NAV agents
// ---------------------------------------------------------------------------

#[derive(Default, Clone, Debug)]
struct OrchestratorState {
    /// "interaction" | "emotion" | "idle" | "draw"
    arm_mode: String,
    /// "explore" | "follow" | "avoid" | "idle"
    nav_mode: String,
    /// free-text context for the arm agent this cycle
    arm_seed: String,
    /// Rolling log of the last N things Maurice said (voice agent speech).
    /// Injected into the VOICE prompt so Gemini avoids repeating itself.
    recent_speeches: VecDeque<String>,
    /// Set by ARM agent when wrist camera sees a wall/obstacle close to the arm.
    /// NAV agent reads this and backs away to prevent arm collision.
    wall_nearby: bool,
    /// True while an innate-os skill that controls the arm is executing —
    /// arm agent commands are suppressed to avoid conflicting with the skill's trajectory.
    skill_active: bool,
}

// ---------------------------------------------------------------------------
// Actuator feedback snapshots
// ---------------------------------------------------------------------------

/// Latest `sensor_msgs/JointState` from the arm (`channel: "joints"`).
#[derive(Clone, Debug, Default)]
struct JointSnapshot {
    names: Vec<String>,
    position: Vec<f64>,
    velocity: Vec<f64>,
    effort: Vec<f64>,
}

impl JointSnapshot {
    fn from_msg(msg: &Value) -> Option<Self> {
        let position: Vec<f64> = msg
            .get("position")
            .and_then(|v| v.as_array())
            .map(|a| a.iter().map(|v| v.as_f64().unwrap_or(0.0)).collect())
            .filter(|v: &Vec<f64>| !v.is_empty())?;
        let names: Vec<String> = msg
            .get("name")
            .and_then(|n| n.as_array())
            .map(|a| a.iter().map(|v| v.as_str().unwrap_or("").to_string()).collect())
            .unwrap_or_default();
        let velocity: Vec<f64> = msg
            .get("velocity")
            .and_then(|v| v.as_array())
            .map(|a| a.iter().map(|v| v.as_f64().unwrap_or(0.0)).collect())
            .unwrap_or_else(|| vec![0.0; position.len()]);
        let effort: Vec<f64> = msg
            .get("effort")
            .and_then(|v| v.as_array())
            .map(|a| a.iter().map(|v| v.as_f64().unwrap_or(0.0)).collect())
            .unwrap_or_else(|| vec![0.0; position.len()]);
        Some(Self { names, position, velocity, effort })
    }

    fn to_prompt_text(&self) -> String {
        let mut lines = vec!["Current arm joint state (sensor_msgs/JointState):".to_string()];
        let n = self.position.len();
        for i in 0..n {
            let name = self.names.get(i).map(|s| s.as_str()).unwrap_or("?");
            let pos = self.position.get(i).copied().unwrap_or(0.0);
            let vel = self.velocity.get(i).copied().unwrap_or(0.0);
            let eff = self.effort.get(i).copied().unwrap_or(0.0);
            lines.push(format!("  {name}: pos={pos:.3}rad vel={vel:+.3}rad/s effort={eff:+.2}Nm"));
        }
        let max_eff = self.effort.iter().map(|e| e.abs()).fold(0.0f64, f64::max);
        if max_eff > 100.0 {
            lines.push(format!("  ⚠ IMPACT DETECTED: effort={max_eff:.0}Nm — arm is being sent to rest and going compliant."));
        } else if max_eff > 50.0 {
            lines.push(format!("  NOTE: Elevated effort ({max_eff:.1}Nm) — possible contact. Be cautious."));
        }
        lines.join("\n")
    }
}

/// Latest `nav_msgs/Odometry` from the base (`channel: "odom"`).
#[derive(Clone, Debug, Default)]
struct OdomSnapshot {
    linear_x: f64,
    angular_z: f64,
    pose_x: f64,
    pose_y: f64,
    pose_yaw: f64,
}

impl OdomSnapshot {
    fn from_msg(msg: &Value) -> Option<Self> {
        let twist = msg.pointer("/twist/twist")?;
        let linear_x = twist.pointer("/linear/x").and_then(|v| v.as_f64()).unwrap_or(0.0);
        let angular_z = twist.pointer("/angular/z").and_then(|v| v.as_f64()).unwrap_or(0.0);
        let pose_x = msg.pointer("/pose/pose/position/x").and_then(|v| v.as_f64()).unwrap_or(0.0);
        let pose_y = msg.pointer("/pose/pose/position/y").and_then(|v| v.as_f64()).unwrap_or(0.0);
        let qz = msg.pointer("/pose/pose/orientation/z").and_then(|v| v.as_f64()).unwrap_or(0.0);
        let qw = msg.pointer("/pose/pose/orientation/w").and_then(|v| v.as_f64()).unwrap_or(1.0);
        let pose_yaw = 2.0 * qz.atan2(qw);
        Some(Self { linear_x, angular_z, pose_x, pose_y, pose_yaw })
    }

    fn to_prompt_text(&self) -> String {
        format!(
            "Mobile base odometry (nav_msgs/Odometry):\n  velocity: {:.3}m/s forward, {:.3}rad/s yaw\n  dead-reckoning pose: x={:.2}m y={:.2}m yaw={:.2}rad",
            self.linear_x, self.angular_z, self.pose_x, self.pose_y, self.pose_yaw
        )
    }
}

// ---------------------------------------------------------------------------
// TTS sentence-paced drain task
// ---------------------------------------------------------------------------

enum TtsCmd {
    /// Replace the queue with a fresh list of sentences (first fires immediately).
    Replace(Vec<String>),
}

async fn tts_drain_task(
    mut rx: mpsc::UnboundedReceiver<TtsCmd>,
    write: Arc<Mutex<OwnedWriteHalf>>,
    sentence_delay: Duration,
) {
    let mut queue: std::collections::VecDeque<String> = std::collections::VecDeque::new();
    let mut next_send = Instant::now();

    loop {
        tokio::select! {
            biased;

            cmd = rx.recv() => {
                match cmd {
                    None => break,
                    Some(TtsCmd::Replace(sentences)) => {
                        queue.clear();
                        // Signal TTS handler to discard any pending sentences from previous batch.
                        let _ = write.lock().await.write_all(b"{\"op\":\"brain_tts\",\"text\":\"\"}\n").await;
                        for s in sentences {
                            queue.push_back(s);
                        }
                        next_send = Instant::now();
                    }
                }
            }

            _ = tokio::time::sleep_until(next_send), if !queue.is_empty() => {
                if let Some(sentence) = queue.pop_front() {
                    let cmd = json!({"op": "brain_tts", "text": sentence});
                    let mut ln = serde_json::to_string(&cmd).unwrap_or_default();
                    ln.push('\n');
                    if let Err(e) = write.lock().await.write_all(ln.as_bytes()).await {
                        error!("TTS drain: {e:#}");
                    } else {
                        info!(
                            "IPC → gateway: brain_tts sentence ({} chars, {} remaining)",
                            sentence.len(),
                            queue.len()
                        );
                    }
                    if !queue.is_empty() {
                        next_send = Instant::now() + sentence_delay;
                    }
                }
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Gemini streaming (unchanged from single-agent version)
// ---------------------------------------------------------------------------

/// Returns true for models that support (and default to) thinking tokens.
fn model_supports_thinking(model: &str) -> bool {
    model.contains("2.5")
}

#[derive(Clone, Debug, PartialEq)]
enum LlmProvider {
    Gemini,
    OpenAi { base_url: String },
}

impl LlmProvider {
    fn label(&self) -> &str {
        match self {
            LlmProvider::Gemini => "gemini",
            LlmProvider::OpenAi { .. } => "openai",
        }
    }
}

fn gemini_parts_to_openai_content(
    system_instruction: &str,
    img_parts: &[Value],
    user_suffix: &str,
) -> (Option<Value>, Vec<Value>) {
    let system_msg = if system_instruction.is_empty() {
        None
    } else {
        Some(json!({ "role": "system", "content": system_instruction }))
    };

    let mut content_parts: Vec<Value> = Vec::new();
    for part in img_parts {
        if let Some(text) = part.get("text").and_then(|t| t.as_str()) {
            content_parts.push(json!({ "type": "text", "text": text }));
        } else if let Some(inline) = part.get("inline_data") {
            let mime = inline.get("mime_type").and_then(|m| m.as_str()).unwrap_or("image/jpeg");
            if mime.starts_with("audio/") {
                continue;
            }
            if let Some(b64) = inline.get("data").and_then(|d| d.as_str()) {
                content_parts.push(json!({
                    "type": "image_url",
                    "image_url": { "url": format!("data:{};base64,{}", mime, b64) }
                }));
            }
        }
    }
    content_parts.push(json!({ "type": "text", "text": user_suffix }));

    (system_msg, content_parts)
}

async fn openai_stream(
    client: reqwest::Client,
    base_url: String,
    api_key: String,
    model: String,
    system_instruction: String,
    img_parts: Vec<Value>,
    user_suffix: String,
    tx: mpsc::UnboundedSender<GeminiResult>,
    trace: Option<(Arc<Mutex<OwnedWriteHalf>>, &'static str, Instant, String)>,
) {
    let meta_opt = trace_meta(&trace);
    if let Some((ref w, agent, ref t0, ref ms)) = trace {
        emit_brain_trace(w, agent, "request", *t0, Some(ms.as_str()), None).await;
    }

    let url = format!("{}/v1/chat/completions", base_url.trim_end_matches('/'));

    let (system_msg, content_parts) =
        gemini_parts_to_openai_content(&system_instruction, &img_parts, &user_suffix);

    let mut messages: Vec<Value> = Vec::new();
    if let Some(sys) = system_msg {
        messages.push(sys);
    }
    messages.push(json!({ "role": "user", "content": content_parts }));

    let body = json!({
        "model": model,
        "messages": messages,
        "stream": true,
        "response_format": { "type": "json_object" },
    });

    let mut req = client.post(&url).json(&body);
    if !api_key.is_empty() {
        req = req.bearer_auth(&api_key);
    }

    let mut resp = match req.send().await.context("OpenAI-compat HTTP request") {
        Ok(r) => r,
        Err(e) => {
            let _ = tx.send(GeminiResult::Complete {
                text: Err(e),
                tts_dispatched: false,
                meta: meta_opt,
            });
            return;
        }
    };

    let status = resp.status();
    if !status.is_success() {
        let body_text = resp.text().await.unwrap_or_default();
        let err = anyhow!("OpenAI-compat error {}: {}", status, body_text);
        let _ = tx.send(GeminiResult::Complete {
            text: Err(err),
            tts_dispatched: false,
            meta: meta_opt,
        });
        return;
    }

    let mut accumulated = String::new();
    let mut tts_dispatched = false;

    let mut buf = String::new();
    while let Some(chunk) = resp.chunk().await.transpose() {
        match chunk {
            Ok(bytes) => {
                buf.push_str(&String::from_utf8_lossy(&bytes));
                while let Some(nl) = buf.find('\n') {
                    let line = buf[..nl].trim().to_string();
                    buf = buf[nl + 1..].to_string();

                    if line.is_empty() || line.starts_with(':') {
                        continue;
                    }
                    let data = if let Some(d) = line.strip_prefix("data: ") {
                        d.trim()
                    } else {
                        continue;
                    };
                    if data == "[DONE]" {
                        break;
                    }
                    if let Ok(v) = serde_json::from_str::<Value>(data) {
                        if let Some(content) = v
                            .pointer("/choices/0/delta/content")
                            .and_then(|c| c.as_str())
                        {
                            accumulated.push_str(content);
                            if !tts_dispatched {
                                if let Some(speech) = try_extract_speech(&accumulated) {
                                    if !speech.trim().is_empty() {
                                        let _ = tx.send(GeminiResult::EarlyTts(
                                            speech,
                                            meta_opt.clone(),
                                        ));
                                    }
                                    tts_dispatched = true;
                                }
                            }
                        }
                    }
                }
            }
            Err(e) => {
                let _ = tx.send(GeminiResult::Complete {
                    text: Err(anyhow::Error::from(e).context("OpenAI-compat stream chunk")),
                    tts_dispatched,
                    meta: meta_opt,
                });
                return;
            }
        }
    }

    if let Some((ref w, agent, ref t0, ref ms)) = trace {
        emit_brain_trace(w, agent, "response", *t0, Some(ms.as_str()), None).await;
    }

    let _ = tx.send(GeminiResult::Complete {
        text: Ok(accumulated),
        tts_dispatched,
        meta: meta_opt,
    });
}

/// Dispatch to the correct LLM backend.
async fn llm_stream(
    provider: LlmProvider,
    client: reqwest::Client,
    api_key: String,
    model: String,
    system_instruction: String,
    img_parts: Vec<Value>,
    user_suffix: String,
    tx: mpsc::UnboundedSender<GeminiResult>,
    trace: Option<(Arc<Mutex<OwnedWriteHalf>>, &'static str, Instant, String)>,
) {
    match provider {
        LlmProvider::Gemini => {
            gemini_stream(client, api_key, model, system_instruction, img_parts, user_suffix, tx, trace).await;
        }
        LlmProvider::OpenAi { base_url } => {
            openai_stream(client, base_url, api_key, model, system_instruction, img_parts, user_suffix, tx, trace).await;
        }
    }
}

fn extract_candidate_text(v: &Value) -> Option<String> {
    let parts = v.pointer("/candidates/0/content/parts")?.as_array()?;
    let mut out = String::new();
    for p in parts {
        if let Some(t) = p.get("text").and_then(|x| x.as_str()) {
            out.push_str(t);
        }
    }
    let t = out.trim();
    if t.is_empty() { None } else { Some(t.to_string()) }
}

fn try_extract_speech(text: &str) -> Option<String> {
    let speech_pos = text.find("\"speech\"")?;
    let after = text[speech_pos + 8..].trim_start();
    let after = after.strip_prefix(':')?.trim_start();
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

fn split_sentences(text: &str) -> Vec<String> {
    let chars: Vec<char> = text.chars().collect();
    let n = chars.len();
    let mut sentences = Vec::new();
    let mut current = String::new();
    let mut i = 0;
    while i < n {
        let c = chars[i];
        current.push(c);
        if matches!(c, '.' | '!' | '?') {
            let at_boundary = i + 1 >= n || chars[i + 1].is_whitespace();
            if at_boundary {
                let s = current.trim().to_string();
                if !s.is_empty() {
                    sentences.push(s);
                }
                current.clear();
            }
        }
        i += 1;
    }
    let remainder = current.trim().to_string();
    if !remainder.is_empty() {
        sentences.push(remainder);
    }
    sentences
}

enum GeminiResult {
    EarlyTts(String, Option<TraceMeta>),
    Complete {
        text: Result<String>,
        tts_dispatched: bool,
        meta: Option<TraceMeta>,
    },
}

async fn gemini_stream(
    client: reqwest::Client,
    api_key: String,
    model: String,
    system_instruction: String,
    img_parts: Vec<Value>,
    user_suffix: String,
    tx: mpsc::UnboundedSender<GeminiResult>,
    trace: Option<(Arc<Mutex<OwnedWriteHalf>>, &'static str, Instant, String)>,
) {
    let meta_opt = trace_meta(&trace);
    if let Some((ref w, agent, ref t0, ref ms)) = trace {
        emit_brain_trace(w, agent, "request", *t0, Some(ms.as_str()), None).await;
    }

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
            let _ = tx.send(GeminiResult::Complete {
                text: Err(e),
                tts_dispatched: false,
                meta: meta_opt,
            });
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
        let _ = tx.send(GeminiResult::Complete {
            text: Err(err),
            tts_dispatched: false,
            meta: meta_opt,
        });
        return;
    }

    if let Some((ref w, agent, ref t0, ref ms)) = trace {
        emit_brain_trace(w, agent, "http_ok", *t0, Some(ms.as_str()), None).await;
    }

    let mut line_buf = String::new();
    let mut accumulated = String::new();
    let mut tts_dispatched = false;
    let mut saw_first_token = false;
    let mut last_stream_emit = Instant::now()
        .checked_sub(Duration::from_millis(1200))
        .unwrap_or_else(Instant::now);

    loop {
        match resp.chunk().await {
            Ok(None) => break,
            Ok(Some(chunk)) => {
                line_buf.push_str(&String::from_utf8_lossy(&chunk));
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
                        if let Some((ref w, agent, ref t0, ref ms)) = trace {
                            if !saw_first_token && !accumulated.is_empty() {
                                saw_first_token = true;
                                emit_brain_trace(
                                    w,
                                    agent,
                                    "first_token",
                                    *t0,
                                    Some(ms.as_str()),
                                    Some(json!({ "chars": accumulated.len() })),
                                )
                                .await;
                                last_stream_emit = Instant::now();
                            } else if saw_first_token && last_stream_emit.elapsed() >= Duration::from_millis(1200) {
                                last_stream_emit = Instant::now();
                                emit_brain_trace(
                                    w,
                                    agent,
                                    "streaming",
                                    *t0,
                                    Some(ms.as_str()),
                                    Some(json!({ "chars": accumulated.len() })),
                                )
                                .await;
                            }
                        }
                        if !tts_dispatched {
                            if let Some(speech) = try_extract_speech(&accumulated) {
                                if !speech.trim().is_empty() {
                                    let _ = tx.send(GeminiResult::EarlyTts(speech, meta_opt.clone()));
                                }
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
                    meta: meta_opt,
                });
                return;
            }
        }
    }

    if let Some((ref w, agent, ref t0, ref ms)) = trace {
        emit_brain_trace(
            w,
            agent,
            "response",
            *t0,
            Some(ms.as_str()),
            Some(json!({ "chars": accumulated.len() })),
        )
        .await;
    }

    let _ = tx.send(GeminiResult::Complete {
        text: Ok(accumulated),
        tts_dispatched,
        meta: meta_opt,
    });
}

// ---------------------------------------------------------------------------
// Image part builder (for one Gemini request)
// ---------------------------------------------------------------------------

fn build_img_parts(frames: &[(String, String, Vec<u8>, String)], character: &CharacterFile) -> Vec<Value> {
    let mut parts = Vec::new();
    for (cam_id, topic, bytes, mime) in frames {
        let label = character
            .cameras
            .get(cam_id.as_str())
            .map(|c| c.label.as_str())
            .unwrap_or(cam_id.as_str());
        parts.push(json!({
            "text": format!("Image [{}]: {} — ROS topic {}", cam_id, label, topic)
        }));
        let b64 = base64::Engine::encode(&base64::engine::general_purpose::STANDARD, bytes);
        parts.push(json!({ "inline_data": {"mime_type": mime, "data": b64} }));
    }
    parts
}

// ---------------------------------------------------------------------------
// Audio ring buffer — accumulates raw PCM from robot-gateway audio channel
// ---------------------------------------------------------------------------

/// Rolling PCM buffer.  New data appends to the back; when the buffer would
/// exceed `max_bytes` the oldest bytes are dropped from the front.
#[derive(Clone)]
struct AudioBuf {
    pcm: std::collections::VecDeque<u8>,
    sample_rate: u32,
    max_bytes: usize,
}

impl AudioBuf {
    fn new(sample_rate: u32, max_secs: f32) -> Self {
        // 16-bit mono: 2 bytes per sample
        let max_bytes = (sample_rate as f32 * max_secs * 2.0) as usize;
        Self { pcm: std::collections::VecDeque::with_capacity(max_bytes), sample_rate, max_bytes }
    }

    fn push(&mut self, data: &[u8], sample_rate: u32) {
        if sample_rate != self.sample_rate || data.is_empty() {
            return;
        }
        let to_add = data.len().min(self.max_bytes);
        let used = self.pcm.len();
        if used + to_add > self.max_bytes {
            let drain = used + to_add - self.max_bytes;
            self.pcm.drain(..drain.min(used));
        }
        self.pcm.extend(data.iter().take(to_add));
    }

    fn snapshot(&self) -> Vec<u8> {
        self.pcm.iter().copied().collect()
    }

    fn clear(&mut self) {
        self.pcm.clear();
    }

    #[allow(dead_code)]
    fn is_empty(&self) -> bool {
        self.pcm.is_empty()
    }
}

/// Build an `inline_data` part for raw PCM audio.
fn build_audio_part(pcm: &[u8], sample_rate: u32) -> Option<Value> {
    if pcm.is_empty() {
        return None;
    }
    let b64 = base64::Engine::encode(&base64::engine::general_purpose::STANDARD, pcm);
    let mime = format!("audio/pcm;rate={}", sample_rate);
    Some(json!({ "inline_data": { "mime_type": mime, "data": b64 } }))
}

// ---------------------------------------------------------------------------
// Per-agent system prompt builders
// ---------------------------------------------------------------------------

fn agent_system_prompt<'a>(
    config_prompt: Option<&'a str>,
    config_contract: Option<&'a str>,
    fallback_prompt: &'a str,
    fallback_contract: &'a str,
) -> String {
    let prompt = config_prompt.unwrap_or(fallback_prompt);
    let contract = config_contract.unwrap_or(fallback_contract);
    format!("{}\n\n{}", prompt.trim(), contract.trim())
}

fn build_arm_system_with_emotions(
    character: &CharacterFile,
    ostate: &OrchestratorState,
    emotions: Option<&emotions::EmotionsFile>,
    neck_motions: Option<&neck_motion::NeckMotionsFile>,
    purpose: Option<&purpose::PurposeFile>,
) -> String {
    let cfg = character.agents.arm.as_ref();
    let base = agent_system_prompt(
        cfg.and_then(|c| c.system_prompt.as_deref()),
        cfg.and_then(|c| c.json_contract.as_deref()),
        "You are Maurice's arm-brain. Watch the arm camera, move the arm, make robot sounds.",
        r#"Reply with exactly one JSON object: {"speech": string, "arm_joints": [j1..j6]|null, "neck_angle_deg": integer|null, "emotion": string|null, "neck_motion": string|null}"#,
    );
    let context = format!(
        "\n\nCurrent arm_mode from orchestrator: {}\nContext seed: {}",
        if ostate.arm_mode.is_empty() { "idle" } else { &ostate.arm_mode },
        if ostate.arm_seed.is_empty() { "no specific task" } else { &ostate.arm_seed },
    );
    let kin = character.kinematics_yaml();
    let mut out = format!("{}{}\n\nKinematics (URDF, YAML):\n{}", base, context, kin.trim());
    if let Some(em) = emotions {
        out.push_str("\n\n");
        out.push_str(&em.prompt_list());
    }
    if let Some(nm) = neck_motions {
        if !nm.neck_motions.is_empty() {
            out.push_str("\n\n");
            out.push_str(&nm.prompt_list());
        }
    }
    purpose::prepend_system_block(out, purpose)
}

fn build_nav_system(
    character: &CharacterFile,
    ostate: &OrchestratorState,
    neck_motions: Option<&neck_motion::NeckMotionsFile>,
    purpose: Option<&purpose::PurposeFile>,
) -> String {
    let cfg = character.agents.nav.as_ref();
    let base = agent_system_prompt(
        cfg.and_then(|c| c.system_prompt.as_deref()),
        cfg.and_then(|c| c.json_contract.as_deref()),
        "You are Maurice's navigation-brain. Watch the front camera and control base movement.",
        r#"Reply with exactly one JSON object: {"cmd_vel": {"linear_x": number, "angular_z": number}|null, "neck_angle_deg": int|null, "neck_motion": string|null}"#,
    );
    let mut context = format!(
        "\n\nCurrent nav_mode from orchestrator: {}",
        if ostate.nav_mode.is_empty() { "idle" } else { &ostate.nav_mode },
    );
    if ostate.wall_nearby {
        context.push_str(
            "\n\n⚠ WALL_NEARBY=true: The arm camera detected a wall or obstacle dangerously \
             close to the arm. You MUST spin away immediately: set cmd_vel linear_x=0, \
             angular_z=0.6 to turn away from the wall (no reversing — no rear camera). \
             Keep spinning until the camera shows open space, then drive forward."
        );
    }
    let mut out = format!("{}{}", base, context);
    if let Some(nm) = neck_motions {
        if !nm.neck_motions.is_empty() {
            out.push_str("\n\n");
            out.push_str(&nm.prompt_list());
        }
    }
    purpose::prepend_system_block(out, purpose)
}

fn build_voice_system(
    character: &CharacterFile,
    emotions: Option<&emotions::EmotionsFile>,
    neck_motions: Option<&neck_motion::NeckMotionsFile>,
    purpose: Option<&purpose::PurposeFile>,
    skills: Option<&[purpose::SkillEntry]>,
) -> String {
    let cfg = character.agents.voice.as_ref();
    let contract =
        r#"Reply with exactly one JSON object: {"speech": string, "arm_mode": string, "nav_mode": string, "arm_seed": string, "neck_motion": string|null, "skill": {"skill_type": string, "inputs": object}|null}"#;
    let mut out = agent_system_prompt(
        cfg.and_then(|c| c.system_prompt.as_deref()),
        cfg.and_then(|c| c.json_contract.as_deref()),
        "You are Maurice's main mind and voice. Orchestrate arm and navigation modes.",
        contract,
    );
    if let Some(em) = emotions {
        out.push_str("\n\n");
        out.push_str(&em.prompt_list());
        out.push_str("\nReference these emotion names in your arm_seed to tell the arm which animation to play.");
    }
    if let Some(nm) = neck_motions {
        if !nm.neck_motions.is_empty() {
            out.push_str("\n\n");
            out.push_str(&nm.prompt_list());
            out.push_str("\nSet \"neck_motion\" to play a neck gesture while you speak, or reference these in arm_seed.");
        }
    }
    if let Some(sk) = skills {
        let block = purpose::skills_prompt_block(sk);
        if !block.is_empty() {
            out.push_str("\n\n");
            out.push_str(&block);
        }
    }
    purpose::prepend_system_block(out, purpose)
}

fn agent_user_suffix<'a>(config: Option<&'a character::AgentConfig>, fallback: &'a str) -> &'a str {
    config.map(|c| c.user_suffix.as_str()).unwrap_or(fallback)
}

// ---------------------------------------------------------------------------
// Per-agent Gemini result dispatch
// ---------------------------------------------------------------------------

/// Enqueue speech for sentence-paced TTS. Replaces any existing queue.
fn enqueue_speech(speech: &str, tts_tx: &mpsc::UnboundedSender<TtsCmd>, delay_ms: u64) {
    let speech = speech.trim();
    if speech.is_empty() {
        return;
    }
    if delay_ms == 0 {
        // Legacy: send entire blob in one shot (caller must handle separately).
        let _ = tts_tx.send(TtsCmd::Replace(vec![speech.to_string()]));
    } else {
        let sentences = split_sentences(speech);
        if !sentences.is_empty() {
            let _ = tts_tx.send(TtsCmd::Replace(sentences));
        }
    }
}

/// Handle ARM agent Gemini result — dispatches arm_joints, neck, speech, emotion, and wall_nearby.
async fn handle_arm_result(
    msg: GeminiResult,
    busy: &Arc<AtomicBool>,
    write: &Arc<Mutex<OwnedWriteHalf>>,
    tts_tx: &mpsc::UnboundedSender<TtsCmd>,
    tts_delay_ms: u64,
    emotions_file: Option<&emotions::EmotionsFile>,
    verbals_file: Option<&verbal::VerbalsFile>,
    neck_motions_file: Option<&neck_motion::NeckMotionsFile>,
    last_neck_deg: &Arc<AtomicI32>,
    orchestrator: &Arc<Mutex<OrchestratorState>>,
) {
    match msg {
        GeminiResult::EarlyTts(speech, meta) => {
            if let Some(ref m) = meta {
                emit_brain_trace(
                    write,
                    "arm",
                    "early_tts",
                    m.t0,
                    Some(m.model.as_str()),
                    Some(json!({ "chars": speech.len() })),
                )
                .await;
            }
            enqueue_speech(&speech, tts_tx, tts_delay_ms);
        }
        GeminiResult::Complete {
            text,
            tts_dispatched,
            meta,
        } => {
            busy.store(false, Ordering::Relaxed);
            match text {
                Err(e) => {
                    if let Some(ref m) = meta {
                        let msg: String = e.to_string().chars().take(400).collect();
                        emit_brain_trace(write, "arm", "gemini_error", m.t0, Some(m.model.as_str()), Some(json!(msg))).await;
                    }
                    error!("[ARM] Gemini: {e:#}");
                }
                Ok(text) => {
                    let preview: String = text.chars().take(256).collect();
                    info!("[ARM] Gemini ({} chars): {}", text.len(), preview);
                    match character::extract_json_object(&text) {
                        Err(e) => {
                            if let Some(ref m) = meta {
                                let msg: String = e.to_string().chars().take(400).collect();
                                emit_brain_trace(write, "arm", "parse_error", m.t0, Some(m.model.as_str()), Some(json!(msg))).await;
                            }
                            warn!("[ARM] {e:#}; raw reply dropped");
                        }
                        Ok(v) => {
                            if let Some(ref m) = meta {
                                let keys: Vec<String> = v
                                    .as_object()
                                    .map(|o| o.keys().map(|k| k.to_string()).collect())
                                    .unwrap_or_default();
                                emit_brain_trace(write, "arm", "parsed", m.t0, Some(m.model.as_str()), Some(json!({ "keys": keys }))).await;
                            }
                            debug!("[ARM] parsed: {v}");
                            // Speech (if not already dispatched via EarlyTts).
                            if !tts_dispatched {
                                if let Some(speech) = v.get("speech").and_then(|x| x.as_str()) {
                                    enqueue_speech(speech, tts_tx, tts_delay_ms);
                                }
                            }
                            // Suppress arm/emotion/neck commands while an
                            // innate-os skill owns the arm (drawing, wave, etc.).
                            if orchestrator.lock().await.skill_active {
                                debug!("[ARM] skill active — suppressing arm commands");
                                // Update wall_nearby even during drawing so nav
                                // can still react to obstacles.
                                if let Some(wn) = v.get("wall_nearby").and_then(|x| x.as_bool()) {
                                    orchestrator.lock().await.wall_nearby = wn;
                                }
                                busy.store(false, Ordering::Relaxed);
                                return;
                            }
                            // Emotion animation — takes priority over arm_joints when present.
                            let emotion_played = if let Some(ename) = v
                                .get("emotion")
                                .and_then(|x| x.as_str())
                                .filter(|s| !s.is_empty())
                            {
                                if let Some(ef) = emotions_file {
                                    if let Some(emotion) = ef.find(ename) {
                                        let write_clone = write.clone();
                                        let emotion_clone = emotion.clone();
                                        let verbals_clone = verbals_file.cloned();
                                        tokio::spawn(async move {
                                            emotions::play(&emotion_clone, &write_clone, verbals_clone.as_ref()).await;
                                        });
                                        true
                                    } else {
                                        warn!("[ARM] emotion '{}' not found in emotions.yaml", ename);
                                        false
                                    }
                                } else {
                                    warn!("[ARM] emotion '{}' requested but no emotions file loaded", ename);
                                    false
                                }
                            } else {
                                false
                            };
                            // Neck motion preset (skipped when a full emotion animation runs).
                            let _neck_motion_played = if emotion_played {
                                false
                            } else if let Some(nname) = v
                                .get("neck_motion")
                                .and_then(|x| x.as_str())
                                .filter(|s| !s.is_empty())
                            {
                                if let Some(nf) = neck_motions_file {
                                    if let Some(motion) = nf.find(nname) {
                                        let write_clone = write.clone();
                                        let motion_clone = motion.clone();
                                        let last = last_neck_deg.clone();
                                        tokio::spawn(async move {
                                            neck_motion::play(&motion_clone, &write_clone, &last).await;
                                        });
                                        true
                                    } else {
                                        warn!("[ARM] neck_motion '{}' not found in neck-motion.yaml", nname);
                                        false
                                    }
                                } else {
                                    warn!("[ARM] neck_motion '{}' requested but no neck-motion file loaded", nname);
                                    false
                                }
                            } else {
                                false
                            };
                            // Arm joints (skip if an emotion animation was launched).
                            if !emotion_played {
                                // Try explicit arm_joints from the LLM response.
                                let mut joints_sent = false;
                                if let Some(aj) = v.get("arm_joints") {
                                    if let Some(arr) = aj.as_array() {
                                        let joints: Vec<f64> = arr.iter()
                                            .filter_map(|v| v.as_f64())
                                            .collect();
                                        if joints.len() == 6 {
                                            let cmd = json!({"op":"arm_joint_state","position":joints});
                                            if let Err(e) = write_ipc_locked(write, &cmd).await {
                                                error!("[ARM] IPC arm_joint_state: {e:#}");
                                            } else {
                                                info!("[ARM] IPC → arm_joint_state [{:.2},{:.2},{:.2},{:.2},{:.2},{:.2}]",
                                                    joints[0], joints[1], joints[2],
                                                    joints[3], joints[4], joints[5]);
                                                joints_sent = true;
                                            }
                                        } else {
                                            warn!("[ARM] arm_joints: expected 6 values, got {}", joints.len());
                                        }
                                    }
                                }
                                // Fallback: emotion was requested but lookup failed, and
                                // no arm_joints were provided. Send rest pose so the arm
                                // doesn't stay frozen.
                                if !joints_sent {
                                    let had_emotion_request = v.get("emotion")
                                        .and_then(|x| x.as_str())
                                        .filter(|s| !s.is_empty())
                                        .is_some();
                                    if had_emotion_request {
                                        warn!("[ARM] emotion failed and no arm_joints fallback — sending rest pose");
                                        let rest = json!({"op":"arm_joint_state","position":[0.0,0.0,0.0,0.0,0.0,0.0]});
                                        if let Err(e) = write_ipc_locked(write, &rest).await {
                                            error!("[ARM] IPC arm rest fallback: {e:#}");
                                        }
                                    }
                                }
                            }
                            // Neck (only when no emotion is running — emotion owns neck timing).
                            if !emotion_played {
                                if let Some(neck) = v.get("neck_angle_deg") {
                                    if !neck.is_null() {
                                        let deg = neck.as_i64().map(|n| n as i32)
                                            .or_else(|| neck.as_f64().map(|f| f.round() as i32));
                                        if let Some(deg) = deg {
                                            let clamped = deg.clamp(-25, 30);
                                            let cmd = json!({"op":"neck_joint_state","angle_deg":clamped});
                                            if let Err(e) = write_ipc_locked(write, &cmd).await {
                                                error!("[ARM] IPC neck: {e:#}");
                                            } else {
                                                info!("[ARM] IPC → neck_joint_state angle_deg={clamped}");
                                            }
                                        }
                                    }
                                }
                            }
                            // Compliant / backdrive mode.
                            // Default to active (enabled=true) when the LLM omits the
                            // compliant field so the arm doesn't get permanently stuck
                            // in disabled state after a single compliant=true.
                            let compliant = v.get("compliant")
                                .and_then(|x| x.as_bool())
                                .unwrap_or(false);
                            let enabled = !compliant;
                            let cmd = json!({"op": "self_active_arm", "enabled": enabled});
                            if let Err(e) = write_ipc_locked(write, &cmd).await {
                                error!("[ARM] IPC self_active_arm: {e:#}");
                            } else if compliant {
                                info!("[ARM] IPC → self_active_arm enabled={enabled} (compliant={compliant})");
                            }
                            // Wall proximity — ARM signals that its camera sees a wall/obstacle
                            // close to the arm. NAV reads this to back away.
                            if let Some(wall) = v.get("wall_nearby").and_then(|x| x.as_bool()) {
                                let mut state = orchestrator.lock().await;
                                if wall != state.wall_nearby {
                                    state.wall_nearby = wall;
                                    if wall {
                                        info!("[ARM] wall_nearby=true — signalling NAV to retreat");
                                    } else {
                                        info!("[ARM] wall_nearby=false — clearance OK");
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
    }
}

/// Handle NAV agent Gemini result — dispatches cmd_vel, neck angle, and neck motion.
async fn handle_nav_result(
    msg: GeminiResult,
    busy: &Arc<AtomicBool>,
    write: &Arc<Mutex<OwnedWriteHalf>>,
    neck_motions_file: Option<&neck_motion::NeckMotionsFile>,
    last_neck_deg: &Arc<AtomicI32>,
) {
    match msg {
        GeminiResult::EarlyTts(_, _) => {}
        GeminiResult::Complete {
            text,
            meta,
            ..
        } => {
            busy.store(false, Ordering::Relaxed);
            match text {
                Err(e) => {
                    if let Some(ref m) = meta {
                        let msg: String = e.to_string().chars().take(400).collect();
                        emit_brain_trace(write, "nav", "gemini_error", m.t0, Some(m.model.as_str()), Some(json!(msg))).await;
                    }
                    error!("[NAV] Gemini: {e:#}");
                }
                Ok(text) => {
                    let preview: String = text.chars().take(128).collect();
                    info!("[NAV] Gemini ({} chars): {}", text.len(), preview);
                    match character::extract_json_object(&text) {
                        Err(e) => {
                            if let Some(ref m) = meta {
                                let msg: String = e.to_string().chars().take(400).collect();
                                emit_brain_trace(write, "nav", "parse_error", m.t0, Some(m.model.as_str()), Some(json!(msg))).await;
                            }
                            warn!("[NAV] {e:#}");
                        }
                        Ok(v) => {
                            if let Some(ref m) = meta {
                                let keys: Vec<String> = v
                                    .as_object()
                                    .map(|o| o.keys().map(|k| k.to_string()).collect())
                                    .unwrap_or_default();
                                emit_brain_trace(write, "nav", "parsed", m.t0, Some(m.model.as_str()), Some(json!({ "keys": keys }))).await;
                            }
                            // cmd_vel
                            if let Some(cv) = v.get("cmd_vel") {
                                if !cv.is_null() && cv.is_object() {
                                    let lx = cv.get("linear_x").and_then(|x| x.as_f64()).unwrap_or(0.0);
                                    let az = cv.get("angular_z").and_then(|x| x.as_f64()).unwrap_or(0.0);
                                    let cmd = json!({"op":"cmd_vel","linear_x":lx,"angular_z":az});
                                    if let Err(e) = write_ipc_locked(write, &cmd).await {
                                        error!("[NAV] IPC cmd_vel: {e:#}");
                                    } else {
                                        info!("[NAV] IPC → cmd_vel lx={lx:.3} az={az:.3}");
                                    }
                                } else {
                                    debug!("[NAV] cmd_vel null — no base motion");
                                }
                            }
                            // Neck motion preset (takes priority over raw neck_angle_deg).
                            let neck_motion_played = if let Some(nname) = v
                                .get("neck_motion")
                                .and_then(|x| x.as_str())
                                .filter(|s| !s.is_empty())
                            {
                                if let Some(nf) = neck_motions_file {
                                    if let Some(motion) = nf.find(nname) {
                                        let write_clone = write.clone();
                                        let motion_clone = motion.clone();
                                        let last = last_neck_deg.clone();
                                        tokio::spawn(async move {
                                            neck_motion::play(&motion_clone, &write_clone, &last).await;
                                        });
                                        info!("[NAV] neck_motion → '{nname}'");
                                        true
                                    } else {
                                        warn!("[NAV] neck_motion '{nname}' not found");
                                        false
                                    }
                                } else {
                                    false
                                }
                            } else {
                                false
                            };
                            // Raw neck angle (only when no neck_motion preset is running).
                            if !neck_motion_played {
                                if let Some(neck) = v.get("neck_angle_deg") {
                                    if !neck.is_null() {
                                        let deg = neck.as_i64().map(|n| n as i32)
                                            .or_else(|| neck.as_f64().map(|f| f.round() as i32));
                                        if let Some(deg) = deg {
                                            let clamped = deg.clamp(-25, 30);
                                            last_neck_deg.store(clamped, Ordering::Relaxed);
                                            let cmd = json!({"op":"neck_joint_state","angle_deg":clamped});
                                            if let Err(e) = write_ipc_locked(write, &cmd).await {
                                                error!("[NAV] IPC neck: {e:#}");
                                            } else {
                                                info!("[NAV] IPC → neck_joint_state angle_deg={clamped}");
                                            }
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
    }
}

/// Handle VOICE agent Gemini result — dispatches speech, neck gestures, skills, + updates orchestrator state + memory.
async fn handle_voice_result(
    msg: GeminiResult,
    busy: &Arc<AtomicBool>,
    write: &Arc<Mutex<OwnedWriteHalf>>,
    tts_tx: &mpsc::UnboundedSender<TtsCmd>,
    orchestrator: &Arc<Mutex<OrchestratorState>>,
    tts_delay_ms: u64,
    neck_motions_file: Option<&neck_motion::NeckMotionsFile>,
    last_neck_deg: &Arc<AtomicI32>,
    memory: &Arc<Mutex<Memory>>,
    skills_ipc: Option<&str>,
) {
    match msg {
        GeminiResult::EarlyTts(speech, meta) => {
            if let Some(ref m) = meta {
                emit_brain_trace(
                    write,
                    "voice",
                    "early_tts",
                    m.t0,
                    Some(m.model.as_str()),
                    Some(json!({ "chars": speech.len() })),
                )
                .await;
            }
            enqueue_speech(&speech, tts_tx, tts_delay_ms);
        }
        GeminiResult::Complete {
            text,
            tts_dispatched,
            meta,
        } => {
            busy.store(false, Ordering::Relaxed);
            match text {
                Err(e) => {
                    if let Some(ref m) = meta {
                        let msg: String = e.to_string().chars().take(400).collect();
                        emit_brain_trace(write, "voice", "gemini_error", m.t0, Some(m.model.as_str()), Some(json!(msg))).await;
                    }
                    error!("[VOICE] Gemini: {e:#}");
                }
                Ok(text) => {
                    let preview: String = text.chars().take(256).collect();
                    info!("[VOICE] Gemini ({} chars): {}", text.len(), preview);
                    match character::extract_json_object(&text) {
                        Err(e) => {
                            if let Some(ref m) = meta {
                                let msg: String = e.to_string().chars().take(400).collect();
                                emit_brain_trace(write, "voice", "parse_error", m.t0, Some(m.model.as_str()), Some(json!(msg))).await;
                            }
                            warn!("[VOICE] {e:#}");
                        }
                        Ok(v) => {
                            // Speech.
                            if !tts_dispatched {
                                if let Some(speech) = v.get("speech").and_then(|x| x.as_str()) {
                                    enqueue_speech(speech, tts_tx, tts_delay_ms);
                                }
                            }
                            // Update orchestrator state.
                            // Fall back to previous mode (not "idle") so a missing field doesn't kill movement.
                            let prev = orchestrator.lock().await.clone();
                            let arm_mode = v.get("arm_mode").and_then(|x| x.as_str())
                                .map(|s| s.to_string())
                                .unwrap_or(prev.arm_mode);
                            let nav_mode = v.get("nav_mode").and_then(|x| x.as_str())
                                .map(|s| s.to_string())
                                .unwrap_or(prev.nav_mode);
                            let arm_seed = v.get("arm_seed").and_then(|x| x.as_str()).unwrap_or("").to_string();
                            let speech_text = v.get("speech").and_then(|x| x.as_str()).unwrap_or("").trim().to_string();
                            if let Some(ref m) = meta {
                                emit_brain_trace(
                                    write,
                                    "voice",
                                    "orchestrator",
                                    m.t0,
                                    Some(m.model.as_str()),
                                    Some(json!({
                                        "arm_mode": arm_mode,
                                        "nav_mode": nav_mode,
                                        "arm_seed": arm_seed,
                                    })),
                                )
                                .await;
                            }
                            {
                                let mut state = orchestrator.lock().await;
                                state.arm_mode = arm_mode.clone();
                                state.nav_mode = nav_mode.clone();
                                state.arm_seed = arm_seed.clone();
                                if !speech_text.is_empty() {
                                    state.recent_speeches.push_back(speech_text);
                                    if state.recent_speeches.len() > 12 {
                                        state.recent_speeches.pop_front();
                                    }
                                }
                            }
                            info!("[VOICE] orchestrator → arm_mode={arm_mode} nav_mode={nav_mode}");
                            if !arm_seed.is_empty() {
                                info!("[VOICE] arm_seed: {arm_seed}");
                            }

                            // Drawing skill — dispatch the real IK-based drawing skill
                            // when voice agent sets arm_mode="draw".
                            if arm_mode == "draw" {
                                let was_active = orchestrator.lock().await.skill_active;
                                if !was_active {
                                    if let Some(ipc_path) = skills_ipc {
                                        info!("[VOICE] arm_mode=draw → dispatching innate-os drawing skill");
                                        let ipc = ipc_path.to_string();
                                        let orch = orchestrator.clone();
                                        let w = write.clone();
                                        let tts = tts_tx.clone();
                                        {
                                            orchestrator.lock().await.skill_active = true;
                                        }
                                        if let Some(ref m) = meta {
                                            emit_brain_trace(&w, "voice", "skill_dispatch", m.t0, Some(m.model.as_str()),
                                                Some(json!({"skill": "innate-os/arm_draw_image_as_waypoints"}))).await;
                                        }
                                        tokio::spawn(async move {
                                            let t0 = std::time::Instant::now();
                                            dispatch_skill_via_ipc(
                                                ipc,
                                                "innate-os/arm_draw_image_as_waypoints".to_string(),
                                                json!({}),
                                            )
                                            .await;
                                            let elapsed = t0.elapsed();
                                            let failed = elapsed.as_millis() < 500;
                                            {
                                                let mut state = orch.lock().await;
                                                state.skill_active = false;
                                                if state.arm_mode == "draw" {
                                                    state.arm_mode = "emotion".to_string();
                                                    state.arm_seed = if failed {
                                                        "Drawing skill failed! Set emotion=sad, neck_motion=upset — couldn't draw.".to_string()
                                                    } else {
                                                        "Drawing finished! Set emotion=happy, neck_motion=nod_nod_nod — celebrate the artwork!".to_string()
                                                    };
                                                }
                                            }
                                            if failed {
                                                warn!("[VOICE] drawing skill returned in {}ms — FAILED", elapsed.as_millis());
                                                enqueue_speech("Oops, I forgot how to draw! My drawing skill isn't working.", &tts, 0);
                                            } else {
                                                info!("[VOICE] drawing skill completed in {:.1}s, arm agent resumed", elapsed.as_secs_f64());
                                            }
                                        });
                                    } else {
                                        warn!("[VOICE] arm_mode=draw but skills_ipc not configured");
                                    }
                                } else {
                                    info!("[VOICE] skill already active, skipping draw dispatch");
                                }
                            }

                            // Inner thought — log Maurice's thinking (not spoken aloud).
                            if let Some(thought) = v.get("inner_thought").and_then(|x| x.as_str()).filter(|s| !s.is_empty()) {
                                info!("[VOICE] inner_thought: {thought}");
                            }

                            // Memory update — persist new observations/theories/questions.
                            if let Some(updates) = v.get("memory_update").and_then(|x| x.as_array()) {
                                let mut mem = memory.lock().await;
                                for entry in updates {
                                    if let Some(obj) = entry.as_object() {
                                        let cat = obj.get("category").and_then(|x| x.as_str()).unwrap_or("observation");
                                        let txt = obj.get("text").and_then(|x| x.as_str()).unwrap_or("");
                                        if !txt.is_empty() {
                                            info!("[MEMORY] +{cat}: {txt}");
                                            mem.append(cat, txt);
                                        }
                                    } else if let Some(s) = entry.as_str() {
                                        if !s.is_empty() {
                                            info!("[MEMORY] +observation: {s}");
                                            mem.append("observation", s);
                                        }
                                    }
                                }
                            }

                            // Neck motion — VOICE can trigger a neck gesture while speaking.
                            if let Some(nname) = v
                                .get("neck_motion")
                                .and_then(|x| x.as_str())
                                .filter(|s| !s.is_empty())
                            {
                                if let Some(nf) = neck_motions_file {
                                    if let Some(motion) = nf.find(nname) {
                                        let write_clone = write.clone();
                                        let motion_clone = motion.clone();
                                        let last = last_neck_deg.clone();
                                        tokio::spawn(async move {
                                            neck_motion::play(&motion_clone, &write_clone, &last).await;
                                        });
                                        info!("[VOICE] neck_motion → '{nname}'");
                                    } else {
                                        warn!("[VOICE] neck_motion '{nname}' not found in neck-motion.yaml");
                                    }
                                }
                            }

                            // Skill dispatch — LLM requests a ROS skill execution.
                            if let Some(skill_obj) = v.get("skill").filter(|x| !x.is_null() && x.is_object()) {
                                if let Some(ipc_path) = skills_ipc {
                                    let skill_type = skill_obj
                                        .get("skill_type")
                                        .and_then(|x| x.as_str())
                                        .unwrap_or("")
                                        .to_string();
                                    let inputs = skill_obj
                                        .get("inputs")
                                        .cloned()
                                        .unwrap_or(json!({}));
                                    if !skill_type.is_empty() {
                                        info!("[VOICE] skill dispatch → {skill_type}");
                                        if let Some(ref m) = meta {
                                            emit_brain_trace(write, "voice", "skill_dispatch", m.t0, Some(m.model.as_str()),
                                                Some(json!({"skill": &skill_type}))).await;
                                        }
                                        let controls_arm = skill_type.contains("wave")
                                            || skill_type.contains("arm_")
                                            || skill_type.contains("pick_")
                                            || skill_type.contains("head_emotion");
                                        if controls_arm {
                                            orchestrator.lock().await.skill_active = true;
                                        }
                                        let ipc = ipc_path.to_string();
                                        let orch = orchestrator.clone();
                                        let tts = tts_tx.clone();
                                        tokio::spawn(async move {
                                            let t0 = std::time::Instant::now();
                                            dispatch_skill_via_ipc(ipc, skill_type.clone(), inputs).await;
                                            let elapsed = t0.elapsed();
                                            if controls_arm {
                                                orch.lock().await.skill_active = false;
                                            }
                                            if elapsed.as_millis() < 500 {
                                                warn!("[VOICE] skill {skill_type} returned in {}ms — FAILED", elapsed.as_millis());
                                                enqueue_speech("Oops, that skill didn't work!", &tts, 0);
                                            } else {
                                                info!("[VOICE] skill {skill_type} completed in {:.1}s", elapsed.as_secs_f64());
                                            }
                                        });
                                    } else {
                                        warn!("[VOICE] skill object missing skill_type");
                                    }
                                } else {
                                    warn!("[VOICE] skill requested but skills_ipc not configured");
                                }
                            }
                        }
                    }
                }
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Legacy single-agent dispatch (used when only one key is configured)
// ---------------------------------------------------------------------------

async fn dispatch_model_json(
    write: &Arc<Mutex<OwnedWriteHalf>>,
    v: &Value,
    skip_tts: bool,
    tts_tx: &mpsc::UnboundedSender<TtsCmd>,
    tts_delay_ms: u64,
    skip_neck_angle: bool,
    last_neck_deg: &Arc<AtomicI32>,
) -> Result<()> {
    if !skip_tts {
        if let Some(speech) = v.get("speech").and_then(|x| x.as_str()) {
            if !speech.trim().is_empty() {
                enqueue_speech(speech, tts_tx, tts_delay_ms);
                info!("IPC → gateway: brain_tts ({} chars)", speech.trim().len());
            }
        }
    }
    if let Some(cv) = v.get("cmd_vel") {
        if !cv.is_null() && cv.is_object() {
            let lx = cv.get("linear_x").and_then(|x| x.as_f64()).unwrap_or(0.0);
            let az = cv.get("angular_z").and_then(|x| x.as_f64()).unwrap_or(0.0);
            write_ipc_locked(write, &json!({"op":"cmd_vel","linear_x":lx,"angular_z":az})).await?;
            info!("IPC → gateway: cmd_vel lx={lx} az={az}");
        }
    }
    if let Some(aj) = v.get("arm_joints") {
        if let Some(arr) = aj.as_array() {
            let joints: Vec<f64> = arr.iter().filter_map(|v| v.as_f64()).collect();
            if joints.len() == 6 {
                write_ipc_locked(write, &json!({"op":"arm_joint_state","position":joints})).await?;
                info!("IPC → gateway: arm_joint_state [{:.2},{:.2},{:.2},{:.2},{:.2},{:.2}]",
                    joints[0], joints[1], joints[2], joints[3], joints[4], joints[5]);
            }
        }
    }
    if !skip_neck_angle {
        if let Some(neck) = v.get("neck_angle_deg") {
            if !neck.is_null() {
                let deg = neck.as_i64().map(|n| n as i32)
                    .or_else(|| neck.as_f64().map(|f| f.round() as i32));
                if let Some(deg) = deg {
                    let clamped = deg.clamp(-25, 30);
                    last_neck_deg.store(clamped, Ordering::Relaxed);
                    write_ipc_locked(write, &json!({"op":"neck_joint_state","angle_deg":clamped})).await?;
                    info!("IPC → gateway: neck_joint_state angle_deg={clamped}");
                }
            }
        }
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Frame helpers
// ---------------------------------------------------------------------------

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

/// Clone frames for the given camera IDs (does not drain from the shared map).
fn snapshot_cameras(
    all: &HashMap<String, CameraFrame>,
    camera_ids: &[&str],
) -> Vec<(String, CameraFrame)> {
    camera_ids
        .iter()
        .filter_map(|id| all.get(*id).map(|f| (id.to_string(), f.clone())))
        .collect()
}

/// Resize a set of frames, returning (cam_id, topic, bytes, mime).
fn resize_frames(
    frames: Vec<(String, CameraFrame)>,
    max_h: u32,
    jq: u8,
) -> Vec<(String, String, Vec<u8>, String)> {
    frames
        .into_iter()
        .map(|(id, (topic, bytes, mime))| {
            let (_, rb, rm) = resize::downscale_frame((topic.clone(), bytes, mime), max_h, jq);
            (id, topic, rb, rm)
        })
        .collect()
}

// ---------------------------------------------------------------------------
// main
// ---------------------------------------------------------------------------

#[tokio::main]
async fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::from_default_env()
                .add_directive("brain_rot=info".parse().unwrap()),
        )
        .init();

    let args = Args::parse();

    let secrets = load_secrets_file(&args.secrets_file);

    // Resolve LLM provider.
    let provider_str = args.llm_provider.as_deref()
        .and_then(normalize_model)
        .or(secrets.llm_provider)
        .unwrap_or_else(|| "gemini".to_string());
    let llm_base_url = args.llm_base_url.clone()
        .or(secrets.llm_base_url);

    let provider: LlmProvider = match provider_str.to_ascii_lowercase().as_str() {
        "openai" | "openai-compat" | "lmstudio" | "local" => {
            let base = llm_base_url.unwrap_or_else(|| "http://127.0.0.1:1234".to_string());
            info!(provider = "openai-compat", base_url = %base, "Using OpenAI-compatible LLM backend");
            LlmProvider::OpenAi { base_url: base }
        }
        _ => {
            info!(provider = "gemini", "Using Gemini LLM backend");
            LlmProvider::Gemini
        }
    };
    let is_openai = provider != LlmProvider::Gemini;

    // Merge CLI/env keys with secret file (CLI/env takes priority).
    let key1: Option<String> = args.gemini_api_key.as_deref().and_then(normalize_api_key)
        .or(secrets.api_key);
    let key2: Option<String> = args.gemini_api_key_2.as_deref().and_then(normalize_api_key)
        .or(secrets.api_key_2);
    let key3: Option<String> = args.gemini_api_key_3.as_deref().and_then(normalize_api_key)
        .or(secrets.api_key_3);

    // For OpenAI-compatible providers, API keys are optional (local models need none).
    let key1 = if is_openai {
        key1.unwrap_or_default()
    } else {
        key1.context("set --gemini-api-key, GEMINI_API_KEY, or GEMINI_API_KEY in secret.env")?
    };

    let multi_agent = key2.is_some() || key3.is_some() || is_openai;

    if multi_agent {
        info!(
            arm_key = key1.len(),
            nav_key = key2.as_ref().map(|k| k.len()).unwrap_or(0),
            voice_key = key3.as_ref().map(|k| k.len()).unwrap_or(0),
            provider = provider.label(),
            "Multi-agent mode: ARM + {} + {}",
            if key2.is_some() || is_openai { "NAV" } else { "NAV(disabled)" },
            if key3.is_some() || is_openai { "VOICE" } else { "VOICE(disabled)" },
        );
    } else {
        info!("Single-agent mode (set GEMINI_API_KEY_2 + GEMINI_API_KEY_3 to enable multi-agent)");
    }

    let default_model = if is_openai { "qwen/qwen3-vl-4b" } else { "gemini-2.5-flash" };
    let model = if is_openai {
        args.model
            .as_deref()
            .and_then(normalize_model)
            .or(secrets.model.and_then(|s| normalize_model(&s)))
            .unwrap_or_else(|| default_model.to_string())
    } else {
        resolve_model_for_api(
            args.model
                .as_deref()
                .and_then(normalize_model)
                .or(secrets.model.and_then(|s| normalize_model(&s)))
                .unwrap_or_else(|| default_model.to_string()),
        )
    };
    let model_2 = if is_openai {
        secrets.model_2.and_then(|s| normalize_model(&s)).unwrap_or_else(|| model.clone())
    } else {
        resolve_model_for_api(
            secrets.model_2.and_then(|s| normalize_model(&s)).unwrap_or_else(|| model.clone()),
        )
    };
    let model_3 = if is_openai {
        secrets.model_3.and_then(|s| normalize_model(&s)).unwrap_or_else(|| model.clone())
    } else {
        resolve_model_for_api(
            secrets.model_3.and_then(|s| normalize_model(&s)).unwrap_or_else(|| model.clone()),
        )
    };
    info!(arm_model=%model, nav_model=%model_2, voice_model=%model_3, provider=provider.label(), "LLM models");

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

    // Load emotions file (optional — warn if absent, continue without it).
    let emotions_arc: Arc<Option<emotions::EmotionsFile>> = Arc::new(if args.emotions.exists() {
        match emotions::load(&args.emotions) {
            Ok(ef) => {
                info!(
                    "loaded {} emotions from {}",
                    ef.emotions.len(),
                    args.emotions.display()
                );
                Some(ef)
            }
            Err(e) => {
                warn!("failed to parse {}: {e:#} — running without emotions", args.emotions.display());
                None
            }
        }
    } else {
        info!("{} not found — running without emotions", args.emotions.display());
        None
    });

    // Load verbals file (optional — warn if absent, emotions.yaml voice_lines used as fallback).
    let verbals_arc: Arc<Option<verbal::VerbalsFile>> = Arc::new(if args.verbals.exists() {
        match verbal::load(&args.verbals) {
            Ok(vf) => {
                info!(
                    "loaded verbals for {} emotion(s) from {}",
                    vf.verbals.len(),
                    args.verbals.display()
                );
                Some(vf)
            }
            Err(e) => {
                warn!("failed to parse {}: {e:#} — falling back to emotions.yaml voice_lines", args.verbals.display());
                None
            }
        }
    } else {
        info!("{} not found — using emotions.yaml voice_lines for TTS", args.verbals.display());
        None
    });

    // Load neck motion presets (optional).
    let neck_motions_arc: Arc<Option<neck_motion::NeckMotionsFile>> = Arc::new(if args.neck_motions.exists() {
        match neck_motion::load(&args.neck_motions) {
            Ok(nf) => {
                info!(
                    "loaded {} neck motion(s) from {}",
                    nf.neck_motions.len(),
                    args.neck_motions.display()
                );
                Some(nf)
            }
            Err(e) => {
                warn!("failed to parse {}: {e:#} — running without neck_motion presets", args.neck_motions.display());
                None
            }
        }
    } else {
        info!("{} not found — running without neck_motion presets", args.neck_motions.display());
        None
    });

    // Mission / priorities (optional — prepended to all agent system prompts).
    let purpose_arc: Arc<Option<purpose::PurposeFile>> = Arc::new(if args.purpose.exists() {
        match purpose::load(&args.purpose) {
            Ok(pf) => {
                info!("loaded purpose from {}", args.purpose.display());
                Some(pf)
            }
            Err(e) => {
                warn!(
                    "failed to parse {}: {e:#} — running without purpose.yaml",
                    args.purpose.display()
                );
                None
            }
        }
    } else {
        info!("{} not found — running without purpose block", args.purpose.display());
        None
    });

    // Skills catalog — always loaded so the voice agent can dispatch skills
    // contextually (wave, drawing, etc.) regardless of free_will mode.
    let skills_path = purpose_arc
        .as_ref()
        .as_ref()
        .and_then(|p| p.skills_file.as_deref())
        .map(PathBuf::from)
        .unwrap_or_else(|| args.skills.clone());
    let skills_catalog: Arc<Vec<purpose::SkillEntry>> = Arc::new(
        match purpose::load_skills(&skills_path) {
            Ok(sk) => {
                info!("loaded {} skills from {}", sk.len(), skills_path.display());
                sk
            }
            Err(e) => {
                warn!("failed to load skills from {}: {e:#}", skills_path.display());
                Vec::new()
            }
        }
    );
    let skills_ipc: Option<String> = {
        info!("skills IPC at {}", args.skills_ipc);
        Some(args.skills_ipc.clone())
    };

    let last_neck_deg: Arc<AtomicI32> = Arc::new(AtomicI32::new(0));

    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(120))
        .build()
        .context("reqwest client")?;

    let paused = Arc::new(AtomicBool::new(false));
    {
        let control_bind = args.control_bind.clone();
        let paused_ctl = paused.clone();
        tokio::spawn(async move {
            control::serve_control(&control_bind, paused_ctl).await;
        });
    }

    // Connect to robot-gateway telemetry IPC.
    let stream = UnixStream::connect(&args.ipc)
        .await
        .with_context(|| format!("connect telemetry IPC {}", args.ipc))?;
    info!("connected to robot-gateway telemetry IPC {}", args.ipc);

    let (read_half, write_half) = stream.into_split();
    let write: Arc<Mutex<OwnedWriteHalf>> = Arc::new(Mutex::new(write_half));

    // Identify this client so the gateway gives brain-rot arm-command priority.
    write_ipc_locked(&write, &json!({"op":"identify","source":"brain-rot"})).await
        .context("send identify on connect")?;

    // Enable arm commands immediately on connect.
    write_ipc_locked(&write, &json!({"op":"self_active_arm","enabled":true})).await
        .context("send self_active_arm on connect")?;
    info!("IPC → gateway: identified as brain-rot, self_active_arm enabled=true");

    // Shared camera frame store (latest frame per camera ID, never drained — agents clone).
    let latest: Arc<Mutex<HashMap<String, CameraFrame>>> = Arc::new(Mutex::new(HashMap::new()));
    // Shared audio ring buffer — rolling window fed from robot-gateway audio channel.
    let audio_buf: Arc<Mutex<AudioBuf>> = Arc::new(Mutex::new(AudioBuf::new(24_000, 6.0)));
    // Shared transcript queue — STT text from /brain/chat_in via gateway channel:"transcript".
    let transcript_buf: Arc<Mutex<VecDeque<String>>> = Arc::new(Mutex::new(VecDeque::new()));
    // Latest arm joint state (sensor_msgs/JointState via channel:"joints"). Replaced on each update.
    let joint_buf: Arc<Mutex<Option<JointSnapshot>>> = Arc::new(Mutex::new(None));
    // Latest base odometry (nav_msgs/Odometry via channel:"odom"). Replaced on each update.
    let odom_buf: Arc<Mutex<Option<OdomSnapshot>>> = Arc::new(Mutex::new(None));
    // Emoji event channel — IPC reader fires these for instant physical reactions.
    let (emoji_tx, emoji_rx) = mpsc::unbounded_channel::<EmojiEvent>();
    {
        let latest = latest.clone();
        let audio_buf = audio_buf.clone();
        let transcript_buf = transcript_buf.clone();
        let joint_buf = joint_buf.clone();
        let odom_buf = odom_buf.clone();
        let character = character.clone();
        let topic_filter = args.topic_filter.clone();
        let joint_topic_filter = args.joint_topic_filter.clone();
        let emoji_tx = emoji_tx.clone();
        tokio::spawn(async move {
            let mut reader = BufReader::new(read_half);
            let mut line = String::new();
            loop {
                line.clear();
                match reader.read_line(&mut line).await {
                    Ok(0) => { warn!("telemetry IPC closed (EOF)"); break; }
                    Ok(_) => {
                        let trimmed = line.trim();
                        if trimmed.is_empty() { continue; }
                        // robot-gateway rebroadcasts mic PCM as a flat line (same as conductor-ui):
                        // {"channel":"audio","sample_rate":24000,"data":"<base64>"}
                        let Ok(v) = serde_json::from_str::<Value>(trimmed) else { continue; };
                        if v.get("channel").and_then(|c| c.as_str()) == Some("audio") {
                            let audio_buf = audio_buf.clone();
                            tokio::spawn(async move {
                                if let Some(data_str) = v.get("data").and_then(|x| x.as_str()) {
                                    let sr = v.get("sample_rate").and_then(|x| x.as_u64()).unwrap_or(24_000) as u32;
                                    if let Ok(pcm) = base64::Engine::decode(
                                        &base64::engine::general_purpose::STANDARD,
                                        data_str.replace(['\n', '\r', ' '], "").as_bytes(),
                                    ) {
                                        audio_buf.lock().await.push(&pcm, sr);
                                    }
                                }
                            });
                            continue;
                        }
                        // STT transcripts from /brain/chat_in via gateway channel:"transcript".
                        if v.get("channel").and_then(|c| c.as_str()) == Some("transcript") {
                            if let Some(text) = v.get("msg")
                                .and_then(|m| m.get("data"))
                                .and_then(|d| d.as_str())
                            {
                                let text = text.trim().to_string();
                                if !text.is_empty() {
                                    info!("[transcript] {text}");
                                    // Detect emojis and fire instant physical reactions.
                                    for emoji in extract_emojis(&text) {
                                        if let Some(motion) = emoji_to_motion(&emoji) {
                                            info!("[emoji] detected '{}' → emotion={:?} neck={:?}", emoji, motion.emotion, motion.neck_motion);
                                            let _ = emoji_tx.send(EmojiEvent {
                                                emoji: emoji.clone(),
                                                emotion: motion.emotion.map(|s| s.to_string()),
                                                neck_motion: motion.neck_motion.map(|s| s.to_string()),
                                                tts: motion.tts.map(|s| s.to_string()),
                                            });
                                        }
                                    }
                                    transcript_buf.lock().await.push_back(text);
                                }
                            }
                            continue;
                        }

                        let Ok(t) = serde_json::from_value::<TelemetryLine>(v) else { continue; };

                        match t.channel.as_str() {
                            "image" => {
                                let latest = latest.clone();
                                let character = character.clone();
                                let topic_filter = topic_filter.clone();
                                let topic = t.topic;
                                let msg = t.msg;
                                tokio::spawn(async move {
                                    let mime_s = mime_for_compressed(&msg).to_string();
                                    let Ok(bytes) = compressed_image_to_jpeg_bytes(&msg) else { return; };
                                    if bytes.is_empty() { return; }
                                    let id_opt = if character.cameras.is_empty() {
                                        if topic_filter.is_empty() || topic.contains(&topic_filter) {
                                            Some("front".to_string())
                                        } else {
                                            None
                                        }
                                    } else {
                                        character.camera_id_for_topic(&topic)
                                    };
                                    let Some(id) = id_opt else { return; };
                                    latest.lock().await.insert(id, (topic, bytes, mime_s));
                                });
                            }
                            "joints" => {
                                if !joint_topic_filter.is_empty() && !t.topic.contains(&joint_topic_filter) {
                                    continue;
                                }
                                if let Some(snap) = JointSnapshot::from_msg(&t.msg) {
                                    *joint_buf.lock().await = Some(snap);
                                }
                            }
                            "odom" => {
                                if let Some(snap) = OdomSnapshot::from_msg(&t.msg) {
                                    *odom_buf.lock().await = Some(snap);
                                }
                            }
                            other => {
                                debug!("ignoring telemetry channel {other:?} topic={}", t.topic);
                            }
                        }
                    }
                    Err(e) => { error!("read IPC: {e}"); break; }
                }
            }
        });
    }

    info!(
        "image upload: max_height={} px, jpeg_quality={}",
        args.max_image_height, args.jpeg_quality
    );
    info!("control req-rep on {}", args.control_bind);

    // TTS drain task — shared by all speech-producing agents.
    let (tts_tx, tts_rx) = mpsc::unbounded_channel::<TtsCmd>();
    {
        let write_tts = write.clone();
        let delay = Duration::from_millis(args.tts_sentence_delay_ms);
        tokio::spawn(async move {
            tts_drain_task(tts_rx, write_tts, delay).await;
        });
    }

    // Shared orchestrator state (ARM + NAV agents read this).
    let orchestrator: Arc<Mutex<OrchestratorState>> = Arc::new(Mutex::new(OrchestratorState {
        arm_mode: "emotion".to_string(),
        nav_mode: "explore".to_string(),
        arm_seed: "Set emotion=happy, neck_motion=cute_lookup — just woke up, ready to explore!".to_string(),
        recent_speeches: VecDeque::new(),
        wall_nearby: false,
        skill_active: false,
    }));

    // Persistent memory — accumulates observations, theories, people, questions.
    let memory: Arc<Mutex<Memory>> = Arc::new(Mutex::new(Memory::load(&args.memory)));
    {
        let count = memory.lock().await.entries.len();
        if count > 0 {
            info!("loaded {} memory entries from {}", count, args.memory.display());
        } else {
            info!("no prior memory found at {} — starting fresh", args.memory.display());
        }
    }

    // -----------------------------------------------------------------------
    // Multi-agent mode
    // -----------------------------------------------------------------------
    if multi_agent {
        return run_multi_agent(
            args, key1, key2, key3, model, model_2, model_3, provider, character, client,
            write, latest, audio_buf, transcript_buf, joint_buf, odom_buf,
            paused, orchestrator, tts_tx, emotions_arc, verbals_arc,
            neck_motions_arc, purpose_arc, skills_catalog, skills_ipc,
            last_neck_deg, memory, emoji_rx,
        ).await;
    }

    // -----------------------------------------------------------------------
    // Legacy single-agent mode
    // -----------------------------------------------------------------------
    run_single_agent(
        args, key1, model, provider, character, client,
        write, latest, audio_buf, transcript_buf, joint_buf, odom_buf,
        paused, tts_tx, emotions_arc, verbals_arc,
        neck_motions_arc, purpose_arc, last_neck_deg,
    ).await
}

// ---------------------------------------------------------------------------
// Multi-agent event loop
// ---------------------------------------------------------------------------

#[allow(clippy::too_many_arguments)]
async fn run_multi_agent(
    args: Args,
    key1: String,
    key2: Option<String>,
    key3: Option<String>,
    model: String,
    model_2: String,
    model_3: String,
    provider: LlmProvider,
    character: Arc<CharacterFile>,
    client: reqwest::Client,
    write: Arc<Mutex<OwnedWriteHalf>>,
    latest: Arc<Mutex<HashMap<String, CameraFrame>>>,
    audio_buf: Arc<Mutex<AudioBuf>>,
    transcript_buf: Arc<Mutex<VecDeque<String>>>,
    joint_buf: Arc<Mutex<Option<JointSnapshot>>>,
    odom_buf: Arc<Mutex<Option<OdomSnapshot>>>,
    paused: Arc<AtomicBool>,
    orchestrator: Arc<Mutex<OrchestratorState>>,
    tts_tx: mpsc::UnboundedSender<TtsCmd>,
    emotions_arc: Arc<Option<emotions::EmotionsFile>>,
    verbals_arc: Arc<Option<verbal::VerbalsFile>>,
    neck_motions_arc: Arc<Option<neck_motion::NeckMotionsFile>>,
    purpose_arc: Arc<Option<purpose::PurposeFile>>,
    skills_catalog: Arc<Vec<purpose::SkillEntry>>,
    skills_ipc: Option<String>,
    last_neck_deg: Arc<AtomicI32>,
    memory: Arc<Mutex<Memory>>,
    mut emoji_rx: mpsc::UnboundedReceiver<EmojiEvent>,
) -> Result<()> {
    let purpose_ref: Option<&purpose::PurposeFile> = purpose_arc.as_ref().as_ref();
    let skills_ref: &[purpose::SkillEntry] = &skills_catalog;
    let skills_ipc_ref: Option<&str> = skills_ipc.as_deref();
    let is_openai = provider != LlmProvider::Gemini;
    // Per-agent cadence from character.yaml (with sensible defaults).
    let arm_interval_ms = character.agents.arm.as_ref()
        .and_then(|c| c.interval_ms)
        .unwrap_or(4000);
    let nav_interval_ms = character.agents.nav.as_ref()
        .and_then(|c| c.interval_ms)
        .unwrap_or(2000);
    let voice_interval_ms = character.agents.voice.as_ref()
        .and_then(|c| c.interval_ms)
        .unwrap_or(9000);

    info!(arm_ms=%arm_interval_ms, nav_ms=%nav_interval_ms, voice_ms=%voice_interval_ms, "agent intervals");

    let max_h = args.max_image_height;
    let jq = args.jpeg_quality.min(100);
    let tts_delay_ms = args.tts_sentence_delay_ms;

    // Per-agent channels and busy flags.
    let (arm_tx, mut arm_rx) = mpsc::unbounded_channel::<GeminiResult>();
    let (nav_tx, mut nav_rx) = mpsc::unbounded_channel::<GeminiResult>();
    let (voice_tx, mut voice_rx) = mpsc::unbounded_channel::<GeminiResult>();

    let arm_busy  = Arc::new(AtomicBool::new(false));
    let nav_busy  = Arc::new(AtomicBool::new(false));
    let voice_busy = Arc::new(AtomicBool::new(false));

    // Tick intervals.
    let mut arm_tick   = interval(Duration::from_millis(arm_interval_ms));
    let mut nav_tick   = interval(Duration::from_millis(nav_interval_ms));
    let mut voice_tick = interval(Duration::from_millis(voice_interval_ms));
    arm_tick.set_missed_tick_behavior(MissedTickBehavior::Delay);
    nav_tick.set_missed_tick_behavior(MissedTickBehavior::Delay);
    voice_tick.set_missed_tick_behavior(MissedTickBehavior::Delay);

    // High-frequency safety check for joint effort spikes (impacts / collisions).
    let mut safety_tick = interval(Duration::from_millis(200));
    safety_tick.set_missed_tick_behavior(MissedTickBehavior::Skip);
    let mut impact_cooldown: Option<Instant> = None;
    const EFFORT_IMPACT_THRESHOLD: f64 = 100.0;
    const IMPACT_COOLDOWN_SECS: f64 = 3.0;

    let nav_enabled   = key2.is_some() || is_openai;
    let voice_enabled = key3.is_some() || is_openai;

    let mut ctrl_c = std::pin::pin!(tokio::signal::ctrl_c());

    loop {
        tokio::select! {
            _ = ctrl_c.as_mut() => {
                info!("shutdown");
                break;
            }

            // --- ARM results ---
            Some(msg) = arm_rx.recv() => {
                handle_arm_result(
                    msg,
                    &arm_busy,
                    &write,
                    &tts_tx,
                    tts_delay_ms,
                    (*emotions_arc).as_ref(),
                    (*verbals_arc).as_ref(),
                    (*neck_motions_arc).as_ref(),
                    &last_neck_deg,
                    &orchestrator,
                ).await;
            }

            // --- NAV results ---
            Some(msg) = nav_rx.recv(), if nav_enabled => {
                handle_nav_result(
                    msg, &nav_busy, &write,
                    (*neck_motions_arc).as_ref(), &last_neck_deg,
                ).await;
            }

            // --- VOICE results ---
            Some(msg) = voice_rx.recv(), if voice_enabled => {
                handle_voice_result(
                    msg, &voice_busy, &write, &tts_tx, &orchestrator, tts_delay_ms,
                    (*neck_motions_arc).as_ref(), &last_neck_deg, &memory,
                    skills_ipc_ref,
                ).await;
            }

            // --- EMOJI instant reactions (from chat transcripts) ---
            Some(evt) = emoji_rx.recv() => {
                info!("[EMOJI] reacting to '{}': emotion={:?} neck={:?}", evt.emoji, evt.emotion, evt.neck_motion);
                if let Some(ename) = &evt.emotion {
                    if let Some(ef) = (*emotions_arc).as_ref() {
                        if let Some(emotion) = ef.find(ename) {
                            let write_clone = write.clone();
                            let emotion_clone = emotion.clone();
                            let verbals_clone = (*verbals_arc).clone();
                            tokio::spawn(async move {
                                emotions::play(&emotion_clone, &write_clone, verbals_clone.as_ref()).await;
                            });
                        }
                    }
                }
                if let Some(nname) = &evt.neck_motion {
                    if let Some(nf) = (*neck_motions_arc).as_ref() {
                        if let Some(motion) = nf.find(nname) {
                            let write_clone = write.clone();
                            let motion_clone = motion.clone();
                            let last = last_neck_deg.clone();
                            tokio::spawn(async move {
                                neck_motion::play(&motion_clone, &write_clone, &last).await;
                            });
                        }
                    }
                }
                if let Some(line) = &evt.tts {
                    enqueue_speech(line, &tts_tx, tts_delay_ms);
                }
            }

            // --- SAFETY: joint effort impact detection (200 ms) ---
            _ = safety_tick.tick() => {
                if let Some(snap) = joint_buf.lock().await.as_ref() {
                    let max_eff = snap.effort.iter().map(|e| e.abs()).fold(0.0f64, f64::max);
                    let in_cooldown = impact_cooldown
                        .map(|t| t.elapsed().as_secs_f64() < IMPACT_COOLDOWN_SECS)
                        .unwrap_or(false);
                    if max_eff > EFFORT_IMPACT_THRESHOLD && !in_cooldown {
                        warn!(
                            "[SAFETY] Impact detected! max_effort={max_eff:.1} > {EFFORT_IMPACT_THRESHOLD} — \
                             sending arm to rest + stopping base + going compliant"
                        );
                        impact_cooldown = Some(Instant::now());
                        // 1. Arm to rest pose.
                        let rest = json!({"op":"arm_joint_state","position":[0.0,0.0,0.0,0.0,0.0,0.0]});
                        if let Err(e) = write_ipc_locked(&write, &rest).await {
                            error!("[SAFETY] arm rest: {e:#}");
                        }
                        // 2. Stop the base.
                        let stop = json!({"op":"cmd_vel","linear_x":0.0,"angular_z":0.0});
                        if let Err(e) = write_ipc_locked(&write, &stop).await {
                            error!("[SAFETY] cmd_vel stop: {e:#}");
                        }
                        // 3. Go compliant (disable active arm control so it yields).
                        let compliant = json!({"op":"self_active_arm","enabled":false});
                        if let Err(e) = write_ipc_locked(&write, &compliant).await {
                            error!("[SAFETY] compliant: {e:#}");
                        }
                        // 4. Re-enable after cooldown (spawned task).
                        let write_c = write.clone();
                        tokio::spawn(async move {
                            tokio::time::sleep(Duration::from_secs_f64(IMPACT_COOLDOWN_SECS)).await;
                            let re_enable = json!({"op":"self_active_arm","enabled":true});
                            if let Err(e) = write_ipc_locked(&write_c, &re_enable).await {
                                error!("[SAFETY] re-enable arm: {e:#}");
                            } else {
                                info!("[SAFETY] arm re-enabled after impact cooldown");
                            }
                        });
                    }
                }
            }

            // --- ARM tick ---
            _ = arm_tick.tick() => {
                if paused.load(Ordering::Relaxed) { continue; }
                if arm_busy.load(Ordering::Relaxed) { debug!("[ARM] tick: busy, skipping"); continue; }

                let snap = latest.lock().await.clone();
                let arm_cams: Vec<&str> = character.agents.arm.as_ref()
                    .and_then(|c| c.cameras.as_ref())
                    .map(|v| v.iter().map(|s| s.as_str()).collect())
                    .unwrap_or_else(|| vec!["arm"]);
                let mut frames = snapshot_cameras(&snap, &arm_cams);
                // Fall back to front camera so arm agent still fires even without a wrist camera.
                if frames.is_empty() {
                    frames = snapshot_cameras(&snap, &["front"]);
                    if frames.is_empty() {
                        info!("[ARM] tick: no camera frames at all (arm or front) — skipping");
                        continue;
                    }
                    info!("[ARM] tick: no arm camera — using front camera fallback");
                }

                let cycle_t0 = Instant::now();
                emit_brain_trace(
                    &write,
                    "arm",
                    "cycle_start",
                    cycle_t0,
                    Some(model.as_str()),
                    Some(json!({ "cams": arm_cams })),
                )
                .await;

                let ostate = orchestrator.lock().await.clone();
                let system = build_arm_system_with_emotions(
                    &character,
                    &ostate,
                    (*emotions_arc).as_ref(),
                    (*neck_motions_arc).as_ref(),
                    purpose_ref,
                );
                let has_arm_cam = arm_cams.iter().any(|c| snap.contains_key(*c));
                let user_suf = if has_arm_cam {
                    agent_user_suffix(character.agents.arm.as_ref(), "Arm camera image above. Reply with JSON only.").to_string()
                } else {
                    "Front camera image (arm camera unavailable). Focus on emotions and neck_motions from arm_seed. Reply with JSON only.".to_string()
                };
                let char_clone = character.clone();

                // Snapshot joint state for the ARM agent — passed into spawn.
                let joint_snap: Option<JointSnapshot> = joint_buf.lock().await.clone();

                arm_busy.store(true, Ordering::Relaxed);
                let arm_busy_c = arm_busy.clone();
                let tx = arm_tx.clone();
                let client = client.clone();
                let key = key1.clone();
                let m = model.clone();
                let write_s = write.clone();
                let prov = provider.clone();

                tokio::spawn(async move {
                    let resized = tokio::task::spawn_blocking(move || {
                        resize_frames(frames, max_h, jq)
                    }).await;
                    match resized {
                        Err(e) => {
                            error!("[ARM] resize: {e:#}");
                            emit_brain_trace(
                                &write_s,
                                "arm",
                                "resize_error",
                                cycle_t0,
                                Some(m.as_str()),
                                Some(json!(e.to_string())),
                            )
                            .await;
                            arm_busy_c.store(false, Ordering::Relaxed);
                        }
                        Ok(frames) => {
                            let mut img_parts = build_img_parts(&frames, &char_clone);
                            if let Some(ref snap) = joint_snap {
                                img_parts.push(json!({"text": snap.to_prompt_text()}));
                            }
                            let trace = Some((write_s.clone(), "arm", cycle_t0, m.clone()));
                            llm_stream(prov, client, key, m, system, img_parts, user_suf, tx, trace).await;
                        }
                    }
                });
                // arm_busy is cleared by handle_arm_result when Complete arrives.
            }

            // --- NAV tick ---
            _ = nav_tick.tick(), if nav_enabled => {
                if paused.load(Ordering::Relaxed) { continue; }
                if nav_busy.load(Ordering::Relaxed) { debug!("[NAV] tick: busy, skipping"); continue; }

                let snap = latest.lock().await.clone();
                let nav_cams: Vec<&str> = character.agents.nav.as_ref()
                    .and_then(|c| c.cameras.as_ref())
                    .map(|v| v.iter().map(|s| s.as_str()).collect())
                    .unwrap_or_else(|| vec!["front"]);
                let frames = snapshot_cameras(&snap, &nav_cams);
                if frames.is_empty() { continue; }

                let cycle_t0 = Instant::now();
                emit_brain_trace(
                    &write,
                    "nav",
                    "cycle_start",
                    cycle_t0,
                    Some(model_2.as_str()),
                    Some(json!({ "cams": nav_cams })),
                )
                .await;

                let ostate = orchestrator.lock().await.clone();
                let system = build_nav_system(
                    &character,
                    &ostate,
                    (*neck_motions_arc).as_ref(),
                    purpose_ref,
                );
                let user_suf = agent_user_suffix(character.agents.nav.as_ref(), "Front camera image above. Reply with JSON only.").to_string();
                let char_clone = character.clone();

                // Snapshot odometry for the NAV agent.
                let odom_snap: Option<OdomSnapshot> = odom_buf.lock().await.clone();

                nav_busy.store(true, Ordering::Relaxed);
                let nav_busy_clone = nav_busy.clone();
                let tx = nav_tx.clone();
                let client = client.clone();
                let key = key2.clone().unwrap_or_else(|| key1.clone());
                let m = model_2.clone();
                let write_s = write.clone();
                let prov = provider.clone();

                tokio::spawn(async move {
                    let resized = tokio::task::spawn_blocking(move || {
                        resize_frames(frames, max_h, jq)
                    }).await;
                    match resized {
                        Err(e) => {
                            error!("[NAV] resize: {e:#}");
                            emit_brain_trace(
                                &write_s,
                                "nav",
                                "resize_error",
                                cycle_t0,
                                Some(m.as_str()),
                                Some(json!(e.to_string())),
                            )
                            .await;
                            nav_busy_clone.store(false, Ordering::Relaxed);
                        }
                        Ok(frames) => {
                            let mut img_parts = build_img_parts(&frames, &char_clone);
                            if let Some(ref snap) = odom_snap {
                                img_parts.push(json!({"text": snap.to_prompt_text()}));
                            }
                            let trace = Some((write_s.clone(), "nav", cycle_t0, m.clone()));
                            llm_stream(prov, client, key, m, system, img_parts, user_suf, tx, trace).await;
                        }
                    }
                });
            }

            // --- VOICE tick ---
            _ = voice_tick.tick(), if voice_enabled => {
                if paused.load(Ordering::Relaxed) { continue; }
                if voice_busy.load(Ordering::Relaxed) { debug!("[VOICE] tick: busy, skipping"); continue; }

                let snap = latest.lock().await.clone();
                let voice_cams: Vec<&str> = character.agents.voice.as_ref()
                    .and_then(|c| c.cameras.as_ref())
                    .map(|v| v.iter().map(|s| s.as_str()).collect())
                    .unwrap_or_else(|| vec!["front", "arm"]);
                let frames = snapshot_cameras(&snap, &voice_cams);
                if frames.is_empty() { continue; }

                let cycle_t0 = Instant::now();
                emit_brain_trace(
                    &write,
                    "voice",
                    "cycle_start",
                    cycle_t0,
                    Some(model_3.as_str()),
                    Some(json!({ "cams": voice_cams })),
                )
                .await;

                // Snapshot and clear the audio buffer so each VOICE call gets
                // only the audio captured since the previous call.
                let (audio_pcm, audio_sr) = {
                    let mut buf = audio_buf.lock().await;
                    let pcm = buf.snapshot();
                    let sr = buf.sample_rate;
                    buf.clear();
                    (pcm, sr)
                };

                // Drain any pending STT transcripts since the last VOICE tick.
                let pending_transcripts: Vec<String> = {
                    let mut tb = transcript_buf.lock().await;
                    tb.drain(..).collect()
                };

                // Snapshot recent speech history to give VOICE agent memory of what it already said.
                let recent_speeches: Vec<String> = {
                    let state = orchestrator.lock().await;
                    state.recent_speeches.iter().cloned().collect()
                };

                // Snapshot current orchestrator state for VOICE self-awareness.
                let prev_state = orchestrator.lock().await.clone();

                // Snapshot persistent memory for VOICE context.
                let memory_block = memory.lock().await.prompt_block();

                let system = build_voice_system(
                    &character,
                    (*emotions_arc).as_ref(),
                    (*neck_motions_arc).as_ref(),
                    purpose_ref,
                    if skills_ref.is_empty() { None } else { Some(skills_ref) },
                );
                let user_suf = agent_user_suffix(character.agents.voice.as_ref(), "Both camera images above. Reply with JSON only.").to_string();
                let char_clone = character.clone();

                voice_busy.store(true, Ordering::Relaxed);
                let voice_busy_clone = voice_busy.clone();
                let tx = voice_tx.clone();
                let client = client.clone();
                let key = key3.clone().unwrap_or_else(|| key1.clone());
                let m = model_3.clone();
                let write_s = write.clone();
                let prov = provider.clone();

                tokio::spawn(async move {
                    let resized = tokio::task::spawn_blocking(move || {
                        resize_frames(frames, max_h, jq)
                    }).await;
                    match resized {
                        Err(e) => {
                            error!("[VOICE] resize: {e:#}");
                            emit_brain_trace(
                                &write_s,
                                "voice",
                                "resize_error",
                                cycle_t0,
                                Some(m.as_str()),
                                Some(json!(e.to_string())),
                            )
                            .await;
                            voice_busy_clone.store(false, Ordering::Relaxed);
                        }
                        Ok(frames) => {
                            let mut img_parts = build_img_parts(&frames, &char_clone);
                            if let Some(audio_part) = build_audio_part(&audio_pcm, audio_sr) {
                                img_parts.push(json!({"text": "Microphone audio from the environment:"}));
                                img_parts.push(audio_part);
                            }
                            if !pending_transcripts.is_empty() {
                                let speech = pending_transcripts.join(" ");
                                img_parts.push(json!({"text": format!("User said: \"{speech}\"\nRespond to this meaningfully — engage, ask follow-ups, share your perspective. Match body language through arm_seed.")}));
                            }
                            // Inject previous orchestrator state so VOICE has self-awareness.
                            {
                                let prev_arm = if prev_state.arm_mode.is_empty() { "idle" } else { &prev_state.arm_mode };
                                let prev_nav = if prev_state.nav_mode.is_empty() { "idle" } else { &prev_state.nav_mode };
                                let prev_seed = if prev_state.arm_seed.is_empty() { "(none)" } else { &prev_state.arm_seed };
                                img_parts.push(json!({"text": format!(
                                    "Your current orchestrator state: arm_mode={prev_arm}, nav_mode={prev_nav}, last arm_seed=\"{prev_seed}\"\nAdjust modes and seed based on what you see NOW."
                                )}));
                            }
                            if !recent_speeches.is_empty() {
                                let history = recent_speeches
                                    .iter()
                                    .enumerate()
                                    .map(|(i, s)| format!("  {}. \"{}\"", i + 1, s))
                                    .collect::<Vec<_>>()
                                    .join("\n");
                                img_parts.push(json!({"text": format!(
                                    "Your short-term memory — things you said recently (DON'T repeat them — connect, revise, or build on them):\n{}",
                                    history
                                )}));
                            }
                            img_parts.push(json!({"text": memory_block}));
                            let trace = Some((write_s.clone(), "voice", cycle_t0, m.clone()));
                            llm_stream(prov, client, key, m, system, img_parts, user_suf, tx, trace).await;
                        }
                    }
                });
            }
        }
    }

    Ok(())
}

// ---------------------------------------------------------------------------
// Legacy single-agent event loop (unchanged behaviour from original code)
// ---------------------------------------------------------------------------

#[allow(clippy::too_many_arguments)]
async fn run_single_agent(
    args: Args,
    api_key: String,
    model: String,
    provider: LlmProvider,
    character: Arc<CharacterFile>,
    client: reqwest::Client,
    write: Arc<Mutex<OwnedWriteHalf>>,
    latest: Arc<Mutex<HashMap<String, CameraFrame>>>,
    audio_buf: Arc<Mutex<AudioBuf>>,
    transcript_buf: Arc<Mutex<VecDeque<String>>>,
    joint_buf: Arc<Mutex<Option<JointSnapshot>>>,
    odom_buf: Arc<Mutex<Option<OdomSnapshot>>>,
    paused: Arc<AtomicBool>,
    tts_tx: mpsc::UnboundedSender<TtsCmd>,
    emotions_arc: Arc<Option<emotions::EmotionsFile>>,
    verbals_arc: Arc<Option<verbal::VerbalsFile>>,
    neck_motions_arc: Arc<Option<neck_motion::NeckMotionsFile>>,
    purpose_arc: Arc<Option<purpose::PurposeFile>>,
    last_neck_deg: Arc<AtomicI32>,
) -> Result<()> {
    let purpose_ref: Option<&purpose::PurposeFile> = purpose_arc.as_ref().as_ref();
    let (gemini_tx, mut gemini_rx) = mpsc::unbounded_channel::<GeminiResult>();
    let gemini_busy = Arc::new(AtomicBool::new(false));

    let max_h = args.max_image_height;
    let jq = args.jpeg_quality.min(100);
    let tts_delay_ms = args.tts_sentence_delay_ms;

    let mut tick = interval(Duration::from_millis(args.interval_ms));
    tick.set_missed_tick_behavior(MissedTickBehavior::Delay);

    let mut ctrl_c = std::pin::pin!(tokio::signal::ctrl_c());

    loop {
        tokio::select! {
            _ = ctrl_c.as_mut() => {
                info!("shutdown");
                break;
            }

            Some(msg) = gemini_rx.recv() => {
                match msg {
                    GeminiResult::EarlyTts(speech, meta) => {
                        if let Some(ref m) = meta {
                            emit_brain_trace(
                                &write,
                                "single",
                                "early_tts",
                                m.t0,
                                Some(m.model.as_str()),
                                Some(json!({ "chars": speech.len() })),
                            )
                            .await;
                        }
                        enqueue_speech(&speech, &tts_tx, tts_delay_ms);
                    }
                    GeminiResult::Complete {
                        text,
                        tts_dispatched,
                        meta,
                    } => {
                        gemini_busy.store(false, Ordering::Relaxed);
                        match text {
                            Ok(text) => {
                                debug!(response = %text, "Gemini raw");
                                let preview: String = text.chars().take(512).collect();
                                info!("Gemini ({} chars): {}", text.len(), preview);
                                match character::extract_json_object(&text) {
                                    Ok(v) => {
                                        if let Some(ref m) = meta {
                                            let keys: Vec<String> = v
                                                .as_object()
                                                .map(|o| o.keys().map(|k| k.to_string()).collect())
                                                .unwrap_or_default();
                                            emit_brain_trace(
                                                &write,
                                                "single",
                                                "parsed",
                                                m.t0,
                                                Some(m.model.as_str()),
                                                Some(json!({ "keys": keys })),
                                            )
                                            .await;
                                        }
                                        // Emotion animation (single-agent path).
                                        let mut emotion_spawned = false;
                                        if let Some(ename) = v
                                            .get("emotion")
                                            .and_then(|x| x.as_str())
                                            .filter(|s| !s.is_empty())
                                        {
                                            if let Some(ef) = (*emotions_arc).as_ref() {
                                                if let Some(emotion) = ef.find(ename) {
                                                    let wc = write.clone();
                                                    let ec = emotion.clone();
                                                    let vc = (*verbals_arc).clone();
                                                    tokio::spawn(async move {
                                                        emotions::play(&ec, &wc, vc.as_ref()).await;
                                                    });
                                                    emotion_spawned = true;
                                                } else {
                                                    warn!("emotion '{}' not found in emotions.yaml", ename);
                                                }
                                            }
                                        }
                                        let mut neck_motion_spawned = false;
                                        if !emotion_spawned {
                                            if let Some(nname) = v
                                                .get("neck_motion")
                                                .and_then(|x| x.as_str())
                                                .filter(|s| !s.is_empty())
                                            {
                                                if let Some(nf) = (*neck_motions_arc).as_ref() {
                                                    if let Some(motion) = nf.find(nname) {
                                                        let wc = write.clone();
                                                        let mc = motion.clone();
                                                        let last = last_neck_deg.clone();
                                                        tokio::spawn(async move {
                                                            neck_motion::play(&mc, &wc, &last).await;
                                                        });
                                                        neck_motion_spawned = true;
                                                    } else {
                                                        warn!("neck_motion '{}' not found in neck-motion.yaml", nname);
                                                    }
                                                }
                                            }
                                        }
                                        if let Err(e) = dispatch_model_json(
                                            &write,
                                            &v,
                                            tts_dispatched,
                                            &tts_tx,
                                            tts_delay_ms,
                                            emotion_spawned || neck_motion_spawned,
                                            &last_neck_deg,
                                        ).await {
                                            error!("IPC dispatch: {e:#}");
                                        }
                                    }
                                    Err(e) => {
                                        if let Some(ref m) = meta {
                                            let msg: String = e.to_string().chars().take(400).collect();
                                            emit_brain_trace(
                                                &write,
                                                "single",
                                                "parse_error",
                                                m.t0,
                                                Some(m.model.as_str()),
                                                Some(json!(msg)),
                                            )
                                            .await;
                                        }
                                        if !tts_dispatched {
                                            warn!("{e:#}; sending raw reply as TTS only");
                                            enqueue_speech(text.trim(), &tts_tx, tts_delay_ms);
                                        } else {
                                            warn!("{e:#}; TTS already dispatched, skipping fallback");
                                        }
                                    }
                                }
                            }
                            Err(e) => {
                                if let Some(ref m) = meta {
                                    let msg: String = e.to_string().chars().take(400).collect();
                                    emit_brain_trace(
                                        &write,
                                        "single",
                                        "gemini_error",
                                        m.t0,
                                        Some(m.model.as_str()),
                                        Some(json!(msg)),
                                    )
                                    .await;
                                }
                                error!("Gemini: {e:#}");
                            }
                        }
                    }
                }
            }

            _ = tick.tick() => {
                if paused.load(Ordering::Relaxed) { continue; }
                if gemini_busy.load(Ordering::Relaxed) {
                    debug!("tick: Gemini still in flight, skipping");
                    continue;
                }

                let snapshot = latest.lock().await.clone();
                if snapshot.is_empty() { continue; }
                // Clear after clone so frames are preserved on downstream errors.
                latest.lock().await.clear();

                let ordered = drain_ordered_frames(snapshot);
                if ordered.is_empty() { continue; }

                let (audio_pcm, audio_sr) = {
                    let mut buf = audio_buf.lock().await;
                    let pcm = buf.snapshot();
                    let sr = buf.sample_rate;
                    buf.clear();
                    (pcm, sr)
                };

                let pending_transcripts: Vec<String> = {
                    let mut tb = transcript_buf.lock().await;
                    tb.drain(..).collect()
                };

                // Snapshot actuator feedback for single-agent context.
                let joint_snap: Option<JointSnapshot> = joint_buf.lock().await.clone();
                let odom_snap: Option<OdomSnapshot> = odom_buf.lock().await.clone();

                let char_clone = character.clone();
                let ordered = match tokio::task::spawn_blocking(move || {
                    ordered
                        .into_iter()
                        .map(|(id, frame)| (id, resize::downscale_frame(frame, max_h, jq)))
                        .collect::<Vec<_>>()
                }).await.context("resize task") {
                    Ok(o) => o,
                    Err(e) => { error!("resize: {e:#}"); continue; }
                };

                let mut img_parts: Vec<Value> = Vec::new();
                for (cam_id, (topic, bytes, mime)) in &ordered {
                    let label = char_clone.cameras.get(cam_id.as_str())
                        .map(|c| c.label.as_str())
                        .unwrap_or(cam_id.as_str());
                    img_parts.push(json!({ "text": format!("Image [{}]: {} — ROS topic {}", cam_id, label, topic) }));
                    let b64 = base64::Engine::encode(&base64::engine::general_purpose::STANDARD, bytes);
                    img_parts.push(json!({ "inline_data": {"mime_type": mime, "data": b64} }));
                }
                if let Some(audio_part) = build_audio_part(&audio_pcm, audio_sr) {
                    img_parts.push(json!({"text": "Microphone audio from the environment:"}));
                    img_parts.push(audio_part);
                }
                if !pending_transcripts.is_empty() {
                    let speech = pending_transcripts.join(" ");
                    img_parts.push(json!({"text": format!("User said: {speech}")}));
                }
                // Inject actuator feedback into single-agent context.
                if let Some(ref snap) = joint_snap {
                    img_parts.push(json!({"text": snap.to_prompt_text()}));
                }
                if let Some(ref snap) = odom_snap {
                    img_parts.push(json!({"text": snap.to_prompt_text()}));
                }

                let (system_instruction, user_suffix) = if let Some(ref p) = args.prompt {
                    (String::new(), p.clone())
                } else {
                    let sys = char_clone.build_system_instruction();
                    (purpose::prepend_system_block(sys, purpose_ref), char_clone.build_user_suffix().to_string())
                };

                let cycle_t0 = Instant::now();
                emit_brain_trace(
                    &write,
                    "single",
                    "cycle_start",
                    cycle_t0,
                    Some(model.as_str()),
                    None,
                )
                .await;

                gemini_busy.store(true, Ordering::Relaxed);
                let tx = gemini_tx.clone();
                let client_clone = client.clone();
                let api_key_clone = api_key.clone();
                let model_clone = model.clone();
                let write_s = write.clone();
                let prov = provider.clone();
                tokio::spawn(async move {
                    let trace = Some((write_s, "single", cycle_t0, model_clone.clone()));
                    llm_stream(prov, client_clone, api_key_clone, model_clone, system_instruction, img_parts, user_suffix, tx, trace).await;
                });
            }
        }
    }

    Ok(())
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extracts_speech_from_complete_json() {
        let s = r#"{"speech":"Hello world","cmd_vel":null}"#;
        assert_eq!(try_extract_speech(s).as_deref(), Some("Hello world"));
    }

    #[test]
    fn extracts_speech_from_partial_json() {
        let s = r#"{"speech":"Hi there","#;
        assert_eq!(try_extract_speech(s).as_deref(), Some("Hi there"));
    }

    #[test]
    fn returns_none_when_speech_not_yet_complete() {
        let s = r#"{"speech":"Hello"#;
        assert_eq!(try_extract_speech(s), None);
    }

    #[test]
    fn split_sentences_basic() {
        let sentences = split_sentences("Hello world. How are you? I am fine!");
        assert_eq!(sentences, vec!["Hello world.", "How are you?", "I am fine!"]);
    }

    #[test]
    fn split_sentences_no_punctuation() {
        let sentences = split_sentences("just some text without ending");
        assert_eq!(sentences, vec!["just some text without ending"]);
    }

    #[test]
    fn split_sentences_decimal_not_split() {
        let sentences = split_sentences("Pi is 3.14 approximately. Cool.");
        assert_eq!(sentences, vec!["Pi is 3.14 approximately.", "Cool."]);
    }

    #[test]
    fn split_sentences_single_sentence() {
        let sentences = split_sentences("Hello there.");
        assert_eq!(sentences, vec!["Hello there."]);
    }

    #[test]
    fn parse_three_keys_from_secret_text() {
        let text = "GEMINI_API_KEY=key1\nGEMINI_API_KEY_2=key2\nGEMINI_API_KEY_3=key3\n";
        let s = parse_secret_text(text);
        assert_eq!(s.api_key.as_deref(), Some("key1"));
        assert_eq!(s.api_key_2.as_deref(), Some("key2"));
        assert_eq!(s.api_key_3.as_deref(), Some("key3"));
    }

    #[test]
    fn parse_secret_ignores_missing_keys() {
        let text = "GEMINI_API_KEY=key1\n";
        let s = parse_secret_text(text);
        assert_eq!(s.api_key.as_deref(), Some("key1"));
        assert!(s.api_key_2.is_none());
        assert!(s.api_key_3.is_none());
    }
}
