---
name: brain-rot-gateway
description: >-
  How brain-rot connects to robot-gateway telemetry IPC, dispatches JSON to TTS
  and motion, and how it interacts with skills IPC and arm safety. Use when
  working on brain-rot, character prompts, or coordinating Gemini output with
  robot-gateway.
---

# brain-rot and robot-gateway

## Connection

`brain-rot` connects to **telemetry IPC only** (default `127.0.0.1:9842`), via `BRAIN_ROT_IPC` / `--ipc`. It does **not** open the skills port by itself.

It reads pushed NDJSON (camera `channel: image`, etc.), calls Gemini using `config/character.yaml`, then writes **one JSON line per command** to the same TCP connection’s write half:

- `brain_tts` — speech from model
- `cmd_vel` — `linear_x`, `angular_z`
- `arm_joint_state` — six joint positions in radians

## Arm safety (`self_active_arm`)

Gateway ignores `arm_joint_state` from IPC until the client sends:

`{ "op": "self_active_arm", "enabled": true }`

Conductor UI can toggle this. If brain-rot should move the arm, something must enable self-active arm (UI or another client on telemetry IPC).

## Pausing

`brain-rot` exposes a control port (`BRAIN_ROT_CONTROL_BIND`, default `127.0.0.1:9844`) with `set_paused`, `get_status`, `ping` — pausing stops Gemini and IPC dispatch.

## Using ROS skills from brain-rot workflows

To list or execute robot skills while developing with brain-rot:

1. Run `robot-gateway` (telemetry + skills ports).
2. Use **skills IPC** (`127.0.0.1:9843`) or the **MCP server** in `not-my-body/mcp-server/` from Cursor — not the brain-rot process itself.
3. Optionally merge skill names into `character.yaml` prompts so Gemini knows what exists on the robot.

## Env quick reference

| Variable | Role |
|----------|------|
| `BRAIN_ROT_IPC` | Telemetry IPC host:port (default `127.0.0.1:9842`) |
| `ROBOT_GATEWAY_IPC_SKILLS` | Skills IPC for MCP bridge / manual clients (default in config `127.0.0.1:9843`) |
