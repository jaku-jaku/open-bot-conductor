#!/usr/bin/env python3
"""
OpenAI Whisper transcription server for macOS.

Loads the `small` model once, then serves transcription requests over HTTP
so Conductor UI (Tauri) can POST audio and get text back instantly.

    just openai-whisper            # default: starts HTTP server on :8778
    just openai-whisper --port 9999
    just openai-whisper --load-only  # load model and exit (no server)
"""

from __future__ import annotations

import argparse
import io
import json
import os
import ssl
import sys
import tempfile
import time
import wave
from http.server import HTTPServer, BaseHTTPRequestHandler
from typing import TYPE_CHECKING

if TYPE_CHECKING:
    import whisper as whisper_mod

_model: whisper_mod.Whisper | None = None

DEFAULT_PORT = 8778


def _fix_macos_ssl() -> None:
    """Point Python at certifi's CA bundle so HTTPS works on python.org macOS builds."""
    if os.environ.get("SSL_CERT_FILE"):
        return
    try:
        import certifi
        os.environ["SSL_CERT_FILE"] = certifi.where()
        ssl._create_default_https_context = ssl.create_default_context
    except ImportError:
        pass


def _load_model() -> whisper_mod.Whisper:
    global _model
    if _model is not None:
        return _model
    import whisper
    print("Loading Whisper model 'small' (first run downloads to ~/.cache/whisper/)...", flush=True)
    _model = whisper.load_model("small")
    print(f"Ready: device={getattr(_model, 'device', '?')}", flush=True)
    return _model


def _transcribe_pcm(pcm_bytes: bytes, sample_rate: int) -> str:
    """Transcribe raw s16le mono PCM bytes."""
    model = _load_model()
    with tempfile.NamedTemporaryFile(suffix=".wav", delete=True) as tmp:
        with wave.open(tmp.name, "wb") as wf:
            wf.setnchannels(1)
            wf.setsampwidth(2)
            wf.setframerate(sample_rate)
            wf.writeframes(pcm_bytes)
        result = model.transcribe(tmp.name, language="en", fp16=False)
    text = result.get("text", "").strip()
    if text == "[BLANK_AUDIO]":
        return ""
    return text


class WhisperHandler(BaseHTTPRequestHandler):
    """POST /transcribe — body: raw s16le PCM, query: ?sr=24000 (default 16000)."""

    def do_POST(self) -> None:
        if self.path.startswith("/transcribe"):
            sr = 16000
            if "?" in self.path:
                for part in self.path.split("?", 1)[1].split("&"):
                    if part.startswith("sr="):
                        try:
                            sr = int(part[3:])
                        except ValueError:
                            pass
            length = int(self.headers.get("Content-Length", 0))
            pcm = self.rfile.read(length)
            if not pcm:
                self._reply(200, "")
                return
            try:
                text = _transcribe_pcm(pcm, sr)
                self._reply(200, text)
            except Exception as exc:
                self._reply(500, str(exc))
        else:
            self._reply(404, "not found")

    def do_GET(self) -> None:
        if self.path == "/health":
            self._reply(200, json.dumps({"ok": True, "model": "small"}))
        else:
            self._reply(404, "not found")

    def _reply(self, code: int, body: str) -> None:
        data = body.encode()
        self.send_response(code)
        self.send_header("Content-Type", "text/plain; charset=utf-8")
        self.send_header("Content-Length", str(len(data)))
        self.end_headers()
        self.wfile.write(data)

    def log_message(self, fmt: str, *args: object) -> None:
        msg = fmt % args
        if "POST /transcribe" in msg:
            print(f"[whisper] {msg}", flush=True)


def main() -> int:
    p = argparse.ArgumentParser(description="OpenAI Whisper transcription server (macOS).")
    p.add_argument("--port", type=int, default=DEFAULT_PORT, help=f"HTTP port (default {DEFAULT_PORT})")
    p.add_argument("--load-only", action="store_true", help="Load model and exit (no server).")
    args = p.parse_args()

    _fix_macos_ssl()
    _load_model()

    if args.load_only:
        return 0

    server = HTTPServer(("127.0.0.1", args.port), WhisperHandler)
    print(f"Whisper server listening on http://127.0.0.1:{args.port}", flush=True)
    print(f"  POST /transcribe?sr=24000  (raw s16le PCM body)", flush=True)
    print(f"  GET  /health", flush=True)
    try:
        server.serve_forever()
    except KeyboardInterrupt:
        print("", flush=True)
    return 0


if __name__ == "__main__":
    sys.exit(main())
