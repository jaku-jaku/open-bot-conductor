#!/usr/bin/env python3
"""Load OpenAI Whisper `small` on macOS (PyTorch). First run downloads weights to ~/.cache/whisper/."""

from __future__ import annotations

import argparse
import os
import ssl
import sys
import time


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


def main() -> int:
    p = argparse.ArgumentParser(
        description="Preload OpenAI Whisper 'small' (official openai-whisper package)."
    )
    p.add_argument(
        "--keep-alive",
        action="store_true",
        help="After loading, block forever so the model stays resident (SIGINT to exit).",
    )
    args = p.parse_args()

    _fix_macos_ssl()

    import whisper

    print(
        "Loading Whisper model 'small' (first run downloads to ~/.cache/whisper/)...",
        flush=True,
    )
    model = whisper.load_model("small")
    print(f"Ready: device={getattr(model, 'device', '?')}", flush=True)

    if args.keep_alive:
        print("Holding process; Ctrl+C to exit.", flush=True)
        try:
            while True:
                time.sleep(3600)
        except KeyboardInterrupt:
            print("", flush=True)
    return 0


if __name__ == "__main__":
    sys.exit(main())
