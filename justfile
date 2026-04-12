# Project tasks. Submodules: `just --list` (see `teleop::…`, `robot-gateway::…`, `robot-planner::…`, `brain-rot::…`, `conductor-ui::…`).

# Leader arm UDP sender — `teleop::launch`, `teleop::launch-device`, `teleop::list-usb`
mod teleop "teleop/justfile"

# Rosbridge client → local TCP IPC for conductor / Tauri
mod robot-gateway "robot-gateway/justfile"

# FK/IK TCP (standalone or embedded in gateway). `just conductor-ui::dev` builds this first.
mod robot-planner "robot-planner/justfile"

# IPC camera → Gemini → `/brain/tts` via gateway (`brain-rot::run`, `brain-rot::init-secrets`)
mod brain-rot "brain-rot/justfile"

# Tauri UI → connects to robot-gateway IPC (/tmp/rg-telemetry.sock)
mod conductor-ui "conductor-ui/justfile"

default:
	@just --list

# OpenAI Whisper transcription server (PyTorch, `small` model ~0.5 GiB).
# Starts HTTP server on :8778 — Conductor UI POSTs audio here for transcription.
#   just openai-whisper                 # start server (default)
#   just openai-whisper --port 9999     # custom port
#   just openai-whisper --load-only     # load model + exit (no server)
openai-whisper *ARGS:
	#!/usr/bin/env bash
	set -euo pipefail
	ROOT="{{justfile_directory()}}"
	TD="$ROOT/tools/openai-whisper"
	VENV="$TD/.venv"
	if [[ ! -d "$VENV" ]]; then
		python3 -m venv "$VENV"
	fi
	"$VENV/bin/pip" install -q -r "$TD/requirements.txt"
	FILTERED=()
	for a in {{ARGS}}; do [[ "$a" != "--" ]] && FILTERED+=("$a"); done
	exec "$VENV/bin/python" "$TD/openai_whisper_mac.py" ${FILTERED[@]+"${FILTERED[@]}"}

# Full local stack: one debug build of all workspace bins Conductor can spawn, then Tauri dev.
# (Nested `just …::build` mixed release + debug; Conductor expects `target/debug/robot-planner`.)
# Lighter UI-only: `just conductor-ui::dev` or `just conductor-ui-dev`.
run:
	just robot-gateway::stop
	cd {{justfile_directory()}} && cargo build -p robot-gateway -p robot-planner -p brain-rot -p teleop
	just conductor-ui::dev

# Tauri only (pre-builds `robot-planner` debug — see `conductor-ui/justfile`).
conductor-ui-dev:
	just conductor-ui::dev

# Install Rust via rustup (stable toolchain). Skips if rustc is already on PATH.
install-rust:
	#!/usr/bin/env bash
	set -euo pipefail
	if command -v rustc >/dev/null 2>&1; then
		echo "Rust already installed: $(rustc --version)"
		exit 0
	fi
	curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh -s -- -y
	echo "Done. Restart your shell or: source \"\$HOME/.cargo/env\""
