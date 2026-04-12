# Connectivity Map, Unbridged Connections, and Latency Analysis

---

## Full Connection Inventory

Every network connection in the system, classified by whether it passes through the gateway bridge.

### Bridged (through robot-gateway)

These connections are mediated by `robot-gateway`, which translates between rosbridge JSON (WebSocket) and NDJSON (TCP). The gateway provides topic multiplexing, telemetry fan-out, and safety features (e-stop, impact backoff, drive cancellation).

```
┌─────────────────────────────────────────────────────────────────┐
│                      BRIDGED PATH                               │
│                                                                 │
│  brain-rot ──TCP(9842)──► robot-gateway ──WS(9090)──► rosbridge │
│  conductor-ui ──TCP(9842/9843/9845)──►       │                  │
│  MCP server ──TCP(9843)──►                   │                  │
│                                              │                  │
│  Topics bridged:                             │                  │
│   /cmd_vel, /mars/arm/commands, /brain/tts,  │                  │
│   /mars/head/set_position, /brain/chat_in,   │                  │
│   /mars/arm/state, /map, /amcl_pose, /odom,  │                  │
│   /scan, /image topics, /brain/available_skills,                │
│   /nav/current_mode, /nav/available_maps,    │                  │
│   /nav/current_map, /brain/estop             │                  │
│                                              │                  │
│  Services bridged (via skills IPC):          │                  │
│   rosapi (list_topics, list_services, list_nodes)               │
│   Any ROS 2 service via call_service passthrough                │
│   Any ROS 2 action via send_action_goal passthrough             │
└─────────────────────────────────────────────────────────────────┘
```

| # | From | To | Port | Protocol | Reconnect | Notes |
|---|------|----|------|----------|-----------|-------|
| 1 | robot-gateway | rosbridge | 9090 | WebSocket | Yes, 2s fixed backoff | Stale command queue drained on reconnect |
| 2 | brain-rot | robot-gateway | 9842 | TCP/NDJSON | **No** — process exits on EOF | Single persistent connection; enables `self_active_arm` on connect |
| 3 | conductor-ui | robot-gateway | 9842 | TCP/NDJSON | Manual (user clicks connect) | Tauri async bridge; emits `gateway-disconnected` event on EOF |
| 4 | conductor-ui | robot-gateway skills | 9843 | TCP/NDJSON | N/A — per-request | Fresh socket per `skills_invoke` call; closed after one reply |
| 5 | conductor-ui | robot-gateway planner | 9845 | TCP/NDJSON | N/A — per-request | Fresh socket per `planner_invoke` call |
| 6 | MCP server | robot-gateway skills | 9843 | TCP/NDJSON | N/A — per-request | Blocking `socket.create_connection` with configurable timeout |

### Unbridged (bypass gateway entirely)

These connections do **not** pass through `robot-gateway` or rosbridge. They are direct host-to-host links.

```
┌─────────────────────────────────────────────────────────────┐
│                    UNBRIDGED PATHS                           │
│                                                             │
│  1. teleop ──UDP(9999)──► robot (udp_leader_receiver)       │
│     - No rosbridge, no gateway                              │
│     - Fire-and-forget, no ACK                               │
│     - ~100 Hz joint position streaming                      │
│                                                             │
│  2. brain-rot ──HTTPS──► Gemini / LLM API                   │
│     - Direct internet, no gateway involvement               │
│     - 120s request timeout                                  │
│     - Streaming SSE response for token-by-token output      │
│                                                             │
│  3. conductor-ui ──TCP(9844)──► brain-rot control            │
│     - Direct process-to-process, not through gateway        │
│     - Per-request: ping, get_status, set_paused             │
│                                                             │
│  4. robot (micro_input) ──UDP──► robot-gateway audio         │
│     - Binary PCM, not rosbridge JSON                        │
│     - Optional; configured via ipc.audio_udp                │
│                                                             │
│  5. conductor-ui Whisper STT ──local subprocess              │
│     - whisper-cli runs locally on the operator laptop       │
│     - No network; PCM written to temp WAV, CLI invoked      │
│     - Result injected as ChatIn op to gateway               │
│                                                             │
│  6. innate-os cloud services ──HTTPS──► Innate cloud         │
│     - innate_logger, innate_training_node, innate_uninavid  │
│     - Robot-side only; laptop code doesn't touch these      │
└─────────────────────────────────────────────────────────────┘
```

| # | From | To | Protocol | Why Unbridged | Risk |
|---|------|----|----------|---------------|------|
| 1 | teleop | robot:9999 | UDP | Latency — leader-arm needs <10ms round-trip; rosbridge JSON serialisation would add 5-15ms | No delivery guarantee; packet loss = jerky arm |
| 2 | brain-rot | Gemini API | HTTPS | External API; gateway has no role | 120s timeout; network outage stalls agent tick |
| 3 | conductor-ui | brain-rot control | TCP:9844 | Separate concern (pause/status) from robot telemetry | If brain-rot not running, connection refused (handled gracefully) |
| 4 | micro_input | gateway audio UDP | UDP | Raw PCM at 24 kHz; too high bandwidth for rosbridge JSON base64 | Packet loss = audio gaps; no retransmission |
| 5 | Whisper STT | local CLI | subprocess | No network needed; runs on laptop | Blocks Tauri thread pool during transcription (~1-3s) |
| 6 | ROS nodes | Innate cloud | HTTPS | Robot-side; unrelated to laptop bridge | N/A for hackathon repo |

---

## Latency Budget

End-to-end latency from sensor event on the robot to actuator command reaching the robot.

### Perception → Decision → Action (brain-rot path)

```
Camera frame captured (robot)
  │
  ├─ ROS publish → rosbridge serialise (base64 JPEG) ──── ~5-15 ms
  │
  ├─ WebSocket frame → robot-gateway parse + fan-out ──── ~1-3 ms
  │
  ├─ TCP/NDJSON to brain-rot, image stored in HashMap ─── ~1 ms
  │
  ├─ Wait for next agent tick ──────────────────────────── 0 to tick_interval
  │     ARM: 0-4000 ms    (4s default)
  │     NAV: 0-2000 ms    (2s default)
  │     VOICE: 0-9000 ms  (9s default)
  │
  ├─ Image downscale (64px height) + JPEG re-encode ──── ~1-5 ms
  │
  ├─ Gemini API call (streaming SSE) ──────────────────── 500-8000 ms
  │     Median: ~1500 ms (flash), ~3000 ms (pro)
  │     Timeout: 120s
  │     Network jitter: ±200 ms
  │
  ├─ JSON parse + command dispatch ────────────────────── ~1 ms
  │
  ├─ TCP/NDJSON command to gateway ────────────────────── ~1 ms
  │
  ├─ Gateway → rosbridge publish (WebSocket) ──────────── ~1-3 ms
  │
  └─ rosbridge → ROS topic → actuator driver ──────────── ~2-10 ms
                                                   ─────────────
                                           Total: ~500 ms to ~17 s
                                           Typical: 2-6 s (ARM/NAV)
                                                    4-12 s (VOICE)
```

### Hotspots

| Hotspot | Typical | Worst Case | Mitigation |
|---------|---------|------------|------------|
| **LLM API round-trip** | 1-3 s | 120 s (timeout) | `MissedTickBehavior::Delay` prevents pile-up; busy flag skips tick if prior call still running |
| **Agent tick wait** | 0-9 s | 9 s (VOICE) | Configurable per-agent via `character.yaml` `interval_ms` |
| **Image base64 over rosbridge** | 5-15 ms | ~50 ms (large frames) | `queue_length: 1` on subscriptions drops stale frames |
| **rosbridge JSON serialisation** | 1-5 ms | ~20 ms (map) | Fragment reassembly in gateway for oversized frames |
| **rosbridge reconnect** | 2 s | 2 s (fixed) | No exponential backoff; stale commands drained on reconnect |

### Control Paths (non-LLM)

| Path | Typical Latency | Notes |
|------|----------------|-------|
| Conductor-UI joystick → cmd_vel | 5-20 ms | TCP(9842) → gateway → WS → rosbridge → Nav2 |
| Conductor-UI arm slider → arm joints | 5-20 ms | Same path; gated by `self_active_arm` |
| Skills IPC call_service → ROS service | 50-300 ms | TCP(9843) → gateway → WS → rosbridge → ROS service → reply |
| Skills IPC send_action_goal | 100 ms - 300 s | Action execution time varies; 300s timeout on skills port |
| Planner FK/IK | 1-5 ms | In-process computation, no ROS round-trip |
| Planner drive_to_target | 50 ms ticks | A* + pure-pursuit at 20 Hz; 5s timeout waiting for first pose |
| Teleop leader-arm → robot | <5 ms | Direct UDP; bypasses all serialisation layers |
| Brain-rot control (pause/status) | 1-5 ms | Direct TCP(9844); single JSON line req/rep |

---

## Reconnection and Failure Modes

| Connection | On Failure | Recovery |
|------------|------------|----------|
| gateway → rosbridge (WS) | Auto-reconnect in 2s (fixed). Stale IPC commands drained. | Subscriptions re-sent on each new connection (full handshake). |
| brain-rot → gateway (TCP) | EOF detected → `break` from read loop. **Process does not auto-reconnect.** | Must restart brain-rot manually or from conductor-ui. |
| conductor-ui → gateway (TCP) | `gateway-disconnected` Tauri event emitted. | User clicks reconnect in UI. |
| conductor-ui → skills/planner (TCP) | Per-request; connection refused → error returned to UI. | Next request opens a new socket. |
| MCP server → skills IPC (TCP) | Per-request; `socket.create_connection` timeout (30-310s). | Next tool invocation retries. |
| Gemini API (HTTPS) | 120s request timeout; `reqwest` returns error. | Agent tick retries on next interval. Busy flag cleared. |
| teleop → robot (UDP) | Packet loss is silent. | No recovery; operator sees arm stutter and re-runs. |

### Notable gap: brain-rot has no auto-reconnect

If the gateway restarts or the TCP connection drops, brain-rot will exit its read loop and the process effectively stops. The conductor-ui can restart it, but there's no built-in reconnection with backoff. For production use, wrapping brain-rot in a supervisor (systemd, or the conductor-ui's process management) is the workaround.

---

## Bandwidth Considerations

| Data | Rate | Size per Message | Bandwidth |
|------|------|-----------------|-----------|
| Compressed images (×3 cameras) | ~10 Hz each | 10-50 KB (JPEG, base64 in JSON) | ~0.5-2 MB/s over WS |
| Joint states | ~50 Hz | ~500 B | ~25 KB/s |
| Odometry | ~50 Hz | ~300 B | ~15 KB/s |
| Lidar scan | ~10 Hz | 2-10 KB | ~50-100 KB/s |
| Map (OccupancyGrid) | 1 Hz or on-change | 50-500 KB | Bursty |
| cmd_vel | ~20 Hz (drive) | ~200 B | ~4 KB/s |
| LLM API (per call) | 0.1-0.5 Hz | 5-50 KB request, 1-5 KB response | ~10-50 KB/s |
| Teleop UDP | ~100 Hz | ~50 B (6×f64) | ~5 KB/s |
| Audio PCM (if enabled) | Continuous | ~48 KB/s (24 kHz × 16-bit mono) | ~48 KB/s |

The dominant bandwidth consumer is **camera images over rosbridge**. The gateway subscribes with `queue_length: 1` to avoid frame backlog, and brain-rot downscales to 64px height before uploading to the LLM.
