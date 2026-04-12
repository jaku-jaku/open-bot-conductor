---
name: robot-gateway-ipc
description: >-
  Describes robot-gateway TCP NDJSON IPC (telemetry + skills ports), rosbridge
  passthrough, and env vars. Use when implementing or debugging clients,
  brain-rot, conductor-ui, or MCP bridges that talk to robot-gateway.
---

# robot-gateway IPC

`robot-gateway` bridges rosbridge WebSocket (robot) to **local TCP NDJSON** on the host.

## Ports and config

Defaults live in `config/robot-gateway.yaml` at the repo root. Override with CLI or env:

| Role | YAML key | Env | Typical value |
|------|-----------|-----|----------------|
| Telemetry (subscribe push + fire-and-forget commands) | `ipc.telemetry` | `ROBOT_GATEWAY_IPC` | `127.0.0.1:9842` |
| Request/reply (skills cache, services, actions, rosapi) | `ipc.skills` | `ROBOT_GATEWAY_IPC_SKILLS` | `127.0.0.1:9843` |

`robot_ws_url` / `ROBOT_GATEWAY_CONFIG` / `ROBOT_WS_URL` set the rosbridge URL.

## Telemetry port (9842): inbound lines

One JSON object per line, sent **to** the gateway. Supported `op` values (see `robot-gateway` `IpcCommand`):

- `cmd_vel` — `{ "op": "cmd_vel", "linear_x": number, "angular_z": number }`
- `arm_joint_state` — `{ "op": "arm_joint_state", "position": [ ... ] }` — only applied if `self_active_arm` was enabled
- `brain_tts` — `{ "op": "brain_tts", "text": "..." }` — publishes to configured `brain_tts` topic
- `self_active_arm` — `{ "op": "self_active_arm", "enabled": true|false }`

Arm commands are published to `topics.arm_commands` (default `/mars/arm/commands`) as **`std_msgs/msg/Float64MultiArray`** (`layout.dim` with `size`/`stride` plus `data`: six joint positions in radians), matching the maurice `arm` driver. No innate-os changes are required: stock `maurice_arm` uses **best-effort** on this subscription; that is **compatible** with rosbridge’s default **reliable** publisher in ROS 2.

**Outbound** (server pushes): NDJSON lines with `channel`, `topic`, `msg` — for images, map, joints, skills topic, pose, etc.

## Skills port (9843): request/reply

One JSON line in, one JSON line out. `op` values (see `SkillsRequest` in `robot-gateway`):

- `get_available_skills` — `{ "op": "get_available_skills", "id": "<any>" }` → cached `msg` from `/brain/available_skills` (or null)
- `call_service` — include `service`, optional `type` (ROS 2 service type), optional `args`
- `send_action_goal` — `action`, `type` (action type), `goal` (object)
- `list_topics` | `list_services` | `list_nodes` — each needs `{ "op": "...", "id": "<any>" }` → rosapi via rosbridge (requires rosapi on robot)

Successful `call_service` / list-* / `send_action_goal` replies wrap rosbridge payloads in `{ "ok": true, "ros": ... }` (see gateway implementation).

## MCP bridge

`not-my-body/mcp-server/robot_gateway_mcp.py` exposes these skills IPC operations as MCP tools. Point Cursor MCP at that script; ensure `robot-gateway` is running and `ROBOT_GATEWAY_IPC_SKILLS` matches the gateway bind.
