# Project tasks. Submodules: `just --list` (see `teleop::…`, `robot-gateway::…`, `brain-rot::…`, `conductor-ui::…`).

# Leader arm UDP sender — `teleop::launch`, `teleop::launch-device`, `teleop::list-usb`
mod teleop "teleop/justfile"

# Rosbridge client → local TCP IPC for conductor / Tauri
mod robot-gateway "robot-gateway/justfile"

# IPC camera → Gemini → `/brain/tts` via gateway (`brain-rot::run`, `brain-rot::init-secrets`)
mod brain-rot "brain-rot/justfile"

# Tauri UI → connects to robot-gateway IPC (127.0.0.1:9842)
mod conductor-ui "conductor-ui/justfile"

default:
	@just --list

# Tauri UI (same as `just conductor-ui::dev`). Use this if you prefer not typing `::`.
conductor-ui-dev:
	cd {{justfile_directory()}} && cargo build -p robot-gateway -p brain-rot
	cd {{justfile_directory()}}/conductor-ui && env -u CI npm run tauri dev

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
