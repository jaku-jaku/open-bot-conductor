//! Unix-socket req-rep on `BRAIN_ROT_CONTROL_BIND` (default `/tmp/br-control.sock`): one JSON line in, one JSON line out.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use serde::Deserialize;
use serde_json::{json, Value};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::{UnixListener, UnixStream};
use tracing::{error, info};

#[derive(Debug, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum ControlCmd {
    Ping,
    GetStatus,
    SetPaused { paused: bool },
}

fn handle_cmd(cmd: ControlCmd, paused: &AtomicBool) -> Value {
    match cmd {
        ControlCmd::Ping => json!({
            "ok": true,
            "version": env!("CARGO_PKG_VERSION"),
        }),
        ControlCmd::GetStatus => json!({
            "ok": true,
            "paused": paused.load(Ordering::Relaxed),
        }),
        ControlCmd::SetPaused { paused: p } => {
            paused.store(p, Ordering::Relaxed);
            info!("control: set paused = {p}");
            json!({
                "ok": true,
                "paused": p,
            })
        }
    }
}

async fn handle_client(stream: UnixStream, paused: Arc<AtomicBool>) {
    let (r, mut w) = stream.into_split();
    let mut reader = BufReader::new(r);
    let mut line = String::new();
    let reply = match reader.read_line(&mut line).await {
        Ok(0) => json!({"ok": false, "error": "empty request"}),
        Ok(_) => match serde_json::from_str::<ControlCmd>(line.trim()) {
            Ok(cmd) => handle_cmd(cmd, &paused),
            Err(e) => json!({"ok": false, "error": format!("parse: {e}")}),
        },
        Err(e) => json!({"ok": false, "error": format!("read: {e}")}),
    };
    let mut s = match serde_json::to_string(&reply) {
        Ok(s) => s,
        Err(e) => format!(r#"{{"ok":false,"error":"serialize: {e}"}}"#),
    };
    s.push('\n');
    if w.write_all(s.as_bytes()).await.is_err() {
        error!("control: write reply failed");
    }
}

pub async fn serve_control(bind: &str, paused: Arc<AtomicBool>) {
    let _ = std::fs::remove_file(bind);
    let listener = match UnixListener::bind(bind) {
        Ok(l) => l,
        Err(e) => {
            error!("bind control {bind}: {e}");
            return;
        }
    };
    info!("brain-rot control req-rep on {bind}");
    loop {
        match listener.accept().await {
            Ok((stream, _addr)) => {
                let p = paused.clone();
                tokio::spawn(async move {
                    handle_client(stream, p).await;
                });
            }
            Err(e) => {
                error!("control accept: {e}");
                tokio::time::sleep(std::time::Duration::from_secs(1)).await;
            }
        }
    }
}
