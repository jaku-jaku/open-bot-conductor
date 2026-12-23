# Maurice — Not Very Intuitive Robot

> RoboHacks 2026 ; https://iterate.inc/robohacks?tab=submissions&submission=4af12fec-7101-4c58-b34a-89f194713e16

Maurice is a curious, thoughtful mobile robot with a 6-DOF arm, stereo head cameras, and a multi-agent LLM brain. He explores spaces, remembers what he sees, forms theories, and engages with people — driven by genuine wonder rather than scripted behaviour.


[![Youtube Demo](https://img.youtube.com/vi/64RsXh-9BXA/0.jpg)](https://youtu.be/64RsXh-9BXA?si=B2sF3i1-SjXcO66v)

---

## System Architecture

```
┌──────────────────────────────────────────────────────────────────────────┐
│                          OPERATOR LAPTOP                                 │
│                                                                          │
│  ┌──────────────┐    TCP/NDJSON     ┌───────────────────────────────┐   │
│  │              │◄────(9842)───────►│                               │   │
│  │  brain-rot   │    telemetry      │        robot-gateway          │   │
│  │  (LLM brain) │                   │    (rosbridge ↔ IPC bridge)   │   │
│  │              │────(9842)────────►│                               │   │
│  │  ARM | NAV   │    commands       │  ┌─────────────────────────┐  │   │
│  │  VOICE       │                   │  │  Embedded Planner (IK)  │  │   │
│  └──┬───┬───────┘                   │  └─────────────────────────┘  │   │
│     │   │ TCP(9844)                 └───────┬──────────────┬────────┘   │
│     │   │ control                 WebSocket │              │ UDP        │
│     │   │                     ws://robot:9090            (audio)        │
│     │   │ HTTP                              │              │            │
│     │   ▼                                   │              │            │
│  ┌──▼───────────┐   ┌──────────────┐        │              │            │
│  │ Gemini / LLM │   │ conductor-ui │◄─TCP───┘              │            │
│  │   API        │   │ (Tauri+Vite) │ 9842/9843/9845        │            │
│  └──────────────┘   │ ┌──────────┐ │                       │            │
│                     │ │ Whisper  │ │                       │            │
│  ┌──────────────┐   │ │   STT   │ │                       │            │
│  │  MCP server  │   │ └──────────┘ │                       │            │
│  │  (stdio)     │   └──────────────┘                       │            │
│  │  TCP(9843)───┘                                          │            │
│  └──────────────┘                                          │            │
│                                                            │            │
│  ┌──────────────┐                                          │            │
│  │   teleop     │─── UDP(9999) ─────────────(direct)───┐   │            │
│  │ (leader-arm) │                                      │   │            │
│  └──────────────┘                                      │   │            │
└──────────────────────────────────────────────────────────│───│────────────┘
                                │                         │   │
                        WebSocket (rosbridge)             │   │
                                │                         │   │
┌───────────────────────────────▼─────────────────────────▼───▼────────────┐
│                        ROBOT (Jetson / ROS 2)                            │
│                                                                          │
│   cameras ──► /image topics        Nav2  ◄── /cmd_vel                    │
│   joints  ──► /joint_states        arm   ◄── /mars/arm/commands          │
│   odom    ──► /odom                TTS   ◄── /brain/tts                  │
│   STT     ──► /brain/chat_in       neck  ◄── /mars/head/set_position     │
│   SLAM    ──► /map, /amcl_pose     estop ◄── /brain/estop               │
│   lidar   ──► /scan                nav   ◄── mode_manager services       │
│   mic PCM ──► UDP(audio)                                                 │
│                                                                          │
│   ┌────────────────┐  ┌───────────────┐  ┌──────────────┐                │
│   │ maurice_control│  │  manipulation │  │ brain_client │                │
│   │ (drivers)      │  │  (recording)  │  │ (alt WS path)│                │
│   └────────────────┘  └───────────────┘  └──────────────┘                │
│                                                                          │
│   ┌──────────────────┐                                                   │
│   │ udp_leader_recv  │◄── UDP(9999) from teleop (direct, no rosbridge)   │
│   └──────────────────┘                                                   │
└──────────────────────────────────────────────────────────────────────────┘
```

---

## Module Breakdown

```
not-very-intuitive-robot/
├── brain-rot/           Rust — Multi-agent LLM brain (ARM, NAV, VOICE)
│   └── mcp-server/     Python — Stdio MCP server bridging skills IPC to IDE agents
├── robot-gateway/       Rust — rosbridge WebSocket ↔ TCP/NDJSON bridge
├── robot-planner/       Rust — FK/IK kinematics (library + standalone server)
├── teleop/              Rust — Leader-arm UDP streaming (Dynamixel)
├── conductor-ui/        Tauri 2 + Vite/React — Operator dashboard (+ local Whisper STT)
├── config/              Shared YAML — character, emotions, memory, rules, skills, gateway
├── innate-os/           ROS 2 workspace (git submodule) — full robot stack + skills
└── docs/                Architecture and connectivity notes
```

### Rust Workspace

All four Rust crates share one `Cargo.toml` workspace:

| Crate | Role | IPC |
|-------|------|-----|
| `brain-rot` | Runs 3 parallel LLM agents, manages memory, orchestrates behaviour | TCP client → gateway (9842); control server (9844) |
| `robot-gateway` | Bridges ROS ↔ laptop. Translates NDJSON ops to rosbridge JSON | WS client → robot:9090; TCP servers (9842, 9843, 9845); optional UDP audio |
| `robot-planner` | Forward/Inverse kinematics (lib used by gateway; standalone binary for IPC) | TCP server (9845) when standalone |
| `teleop` | Streams leader-arm joint positions to robot | UDP → robot:9999 (direct, no rosbridge) |

---

## Multi-Agent Brain Architecture

`brain-rot` runs three concurrent LLM agents on independent tick loops. Each agent sees different cameras, speaks at different rates, and controls different actuators.

```
                    ┌───────────────────────────────────┐
                    │          VOICE agent               │
                    │         (every 9s)                 │
                    │                                    │
                    │  cameras: front + arm              │
                    │  outputs: speech, inner_thought,   │
                    │    memory_update, arm_mode,        │
                    │    nav_mode, arm_seed              │
                    │                                    │
                    │  ── THE ORCHESTRATOR ──            │
                    │  Sets modes for ARM & NAV agents   │
                    │  Manages persistent memory         │
                    │  Drives personality & curiosity    │
                    └──────────┬────────────────────┬────┘
                 arm_mode /   │                    │  nav_mode /
                 arm_seed     │                    │  follow/explore
                    ┌─────────▼──────┐   ┌────────▼─────────┐
                    │   ARM agent    │   │   NAV agent       │
                    │  (every 4s)    │   │  (every 2s)       │
                    │                │   │                    │
                    │  camera: arm   │   │  camera: front    │
                    │  outputs:      │   │  outputs:         │
                    │   arm_joints   │   │   cmd_vel         │
                    │   emotion      │   │   neck_angle_deg  │
                    │   neck_motion  │   │   neck_motion     │
                    │   speech (2-5  │   │                    │
                    │    words)      │   │  (silent agent —   │
                    │   wall_nearby  │   │   no speech)       │
                    └────────────────┘   └────────────────────┘
```

**VOICE** is the orchestrator — the "mind." It decides what Maurice says, how the arm should behave (`arm_mode` + `arm_seed`), and how navigation should work (`nav_mode`). ARM and NAV are the "body" — they execute within the constraints VOICE sets.

---

## System Memory

Maurice has a layered memory system that gives him continuity across time.

```
┌─────────────────────────────────────────────────────────────┐
│                    MEMORY ARCHITECTURE                       │
│                                                              │
│  ┌─────────────────────────────────────────────────────┐    │
│  │              Long-Term Memory (disk)                 │    │
│  │              config/memory.yaml                      │    │
│  │                                                      │    │
│  │  Persisted entries (max 50, oldest compacted):       │    │
│  │                                                      │    │
│  │  ┌─────────────┐ ┌─────────────┐ ┌──────────────┐   │    │
│  │  │ observation │ │   person    │ │    theory    │   │    │
│  │  │ "Tables are │ │ "Person in  │ │ "This is a   │   │    │
│  │  │  uniformly  │ │  blue shirt │ │  collab      │   │    │
│  │  │  arranged"  │ │  asked about│ │  workspace"  │   │    │
│  │  └─────────────┘ │  circuits"  │ └──────────────┘   │    │
│  │                  └─────────────┘                      │    │
│  │  ┌─────────────┐ ┌─────────────┐                     │    │
│  │  │  question   │ │  resolved   │                     │    │
│  │  │ "Does the   │ │ "Confirmed: │                     │    │
│  │  │  layout     │ │  tables are │                     │    │
│  │  │  change?"   │ │  fixed"     │                     │    │
│  │  └─────────────┘ └─────────────┘                     │    │
│  └─────────────────────────────────────────────────────┘    │
│                         ▲ write                              │
│                         │                                    │
│  ┌──────────────────────┴──────────────────────────────┐    │
│  │          Working Memory (in-process)                 │    │
│  │          OrchestratorState                           │    │
│  │                                                      │    │
│  │   arm_mode: "emotion" | "interaction" | "draw"       │    │
│  │   nav_mode: "explore" | "follow" | "avoid" | "idle"  │    │
│  │   arm_seed: latest instruction to ARM agent          │    │
│  │   recent_speeches: last N spoken lines (ring buffer) │    │
│  │   wall_nearby: bool (collision awareness)            │    │
│  └──────────────────────────────────────────────────────┘    │
│                         ▲ read each cycle                    │
│                         │                                    │
│  ┌──────────────────────┴──────────────────────────────┐    │
│  │          Sensory Buffer (per-tick)                    │    │
│  │                                                      │    │
│  │   Latest camera frames (JPEG, base64)                │    │
│  │   Joint positions / velocities / efforts             │    │
│  │   Odometry (x, y, θ)                                 │    │
│  │   Speech transcript (STT from /brain/chat_in)        │    │
│  │   Map + pose (when SLAM is active)                   │    │
│  └──────────────────────────────────────────────────────┘    │
└─────────────────────────────────────────────────────────────┘
```

### Memory Flow

1. **Sensory buffer** is refreshed every tick from the gateway's TCP telemetry stream.
2. **Working memory** (`OrchestratorState`) tracks the current behavioural context — modes, recent speech, safety flags — in RAM.
3. **Long-term memory** (`memory.yaml`) is written by the VOICE agent's `memory_update` field. It persists observations, people, theories, and questions across sessions. Capped at 50 entries with oldest-first compaction.
4. Every VOICE cycle, the full memory file is injected into the LLM context so Maurice can reference past experiences.

---

## Exploration

Maurice's exploration is **semantic**, not SLAM-frontier-based. The LLM decides where to go and why, guided by curiosity rather than coverage maps.

```
┌──────────────────────────────────────────────────────────────────┐
│                     EXPLORATION LOOP                              │
│                                                                   │
│                                                                   │
│   ┌──────────┐     observe      ┌──────────────┐                 │
│   │  Camera   │───────────────►│   VOICE agent  │                │
│   │  frames   │                 │                │                │
│   └──────────┘                 │  "What changed? │                │
│                                 │   What haven't  │                │
│   ┌──────────┐     context     │   I examined?"  │                │
│   │  Memory   │───────────────►│                 │                │
│   │  (prior   │                 │  Decides:       │                │
│   │  theories │                 │  nav_mode =     │                │
│   │  & obs.)  │                 │   explore       │                │
│   └──────────┘                 └───────┬─────────┘                │
│                                         │                          │
│                              nav_mode   │  arm_seed                │
│                                         │                          │
│                 ┌───────────────────────┼──────────────┐           │
│                 ▼                       ▼              │           │
│   ┌─────────────────┐    ┌──────────────────┐         │           │
│   │    NAV agent     │    │    ARM agent      │         │           │
│   │                  │    │                   │         │           │
│   │ explore mode:    │    │ look_around +     │         │           │
│   │  gentle forward  │    │ slow_sweep neck   │         │           │
│   │  0.10-0.20 m/s   │    │                   │         │           │
│   │  periodic slow   │    │ Reaches toward    │         │           │
│   │  scans           │    │ interesting       │         │           │
│   │  spin at dead    │    │ objects            │         │           │
│   │  ends            │    │                   │         │           │
│   └────────┬─────────┘    └──────────┬────────┘         │           │
│            │ cmd_vel                 │ arm_joints        │           │
│            ▼                         ▼                   │           │
│   ┌─────────────────────────────────────────────┐       │           │
│   │              robot-gateway                   │       │           │
│   │   → /cmd_vel       → /mars/arm/commands      │       │           │
│   │   → /neck          → /brain/tts              │       │           │
│   └─────────────────────────────────────────────┘       │           │
│                                                          │           │
│            new observations feed back into memory ───────┘           │
└──────────────────────────────────────────────────────────────────────┘
```

### Navigation Modes

| Mode | Trigger | Behaviour |
|------|---------|-----------|
| `explore` | Default / curiosity | Gentle forward motion, periodic scans, spin at dead ends |
| `follow` | Person detected | Track and maintain 0.5–1.0m distance |
| `avoid` | Wall/obstacle near arm | Stop, spin to face open space, then forward |
| `idle` | Conversation / drawing | Hold position, observe |

---

## Wondering — The Thinking Cycle

What makes Maurice distinctive is his **wondering** loop — a structured cycle of reflection that runs every 9 seconds in the VOICE agent.

```
        ┌──────────────────────────────────────────────┐
        │              WONDERING CYCLE                  │
        │         (VOICE agent, every 9s)               │
        │                                               │
        │    ┌─────────┐                                │
        │    │ OBSERVE │  What's in the camera now?     │
        │    └────┬────┘  What changed since last time? │
        │         │                                     │
        │         ▼                                     │
        │    ┌──────────────┐                           │
        │    │ HYPOTHESIZE  │  "That mug wasn't here    │
        │    │              │   before. Someone came     │
        │    └────┬─────────┘   in while I was turned." │
        │         │                                     │
        │         ▼                                     │
        │    ┌──────────┐                               │
        │    │ QUESTION │  "What's behind that door?    │
        │    │          │   I hear something humming."  │
        │    └────┬─────┘                               │
        │         │                                     │
        │         ▼                                     │
        │    ┌──────────┐                               │
        │    │ CONNECT  │  "This room has books but     │
        │    │          │   no bookshelf. That says      │
        │    └────┬─────┘   something about the space." │
        │         │                                     │
        │         ▼                                     │
        │    ┌──────────┐                               │
        │    │ REFLECT  │  inner_thought: private       │
        │    │          │  reasoning not spoken aloud   │
        │    └────┬─────┘                               │
        │         │                                     │
        │         ▼                                     │
        │    ┌──────────┐                               │
        │    │ REVISE   │  Update or discard old        │
        │    │          │  theories. Write to memory.   │
        │    └────┬─────┘                               │
        │         │                                     │
        │         ▼                                     │
        │    ┌──────────────────────┐                   │
        │    │ memory_update →      │                   │
        │    │  config/memory.yaml  │                   │
        │    │                      │                   │
        │    │ categories:          │                   │
        │    │  observation         │                   │
        │    │  person              │                   │
        │    │  theory              │                   │
        │    │  question            │                   │
        │    │  resolved            │                   │
        │    └──────────────────────┘                   │
        └──────────────────────────────────────────────┘
```

### Self-Questions (sampled each cycle)

The VOICE agent prompts itself with introspective questions:

- *What changed since last time I looked?*
- *What am I uncertain about right now?*
- *Is there something here I haven't examined closely?*
- *What does this remind me of from my memory?*
- *Am I making an assumption I should test?*
- *If I came back tomorrow, what would be different?*

These drive Maurice's `inner_thought` field — private reasoning that shapes his spoken output without being said aloud.

---

## Communication Protocols

```
┌────────────┐  HTTP/S   ┌────────────┐
│ brain-rot  │──────────►│ Gemini API │
└─────┬──────┘           └────────────┘
      │
      │ TCP/NDJSON (port 9842)
      │ ┌──────────────────────────────────┐
      │ │ Telemetry (gateway → clients):   │
      │ │  {"channel","topic","msg"}        │
      │ │                                   │
      │ │ Commands (clients → gateway):     │
      │ │  {"op":"cmd_vel", ...}            │
      │ │  {"op":"arm_joints", ...}         │
      │ │  {"op":"brain_tts", ...}          │
      │ │  {"op":"neck", ...}               │
      │ │  {"op":"drive_to_target", ...}    │
      │ └──────────────────────────────────┘
      │
      ▼
┌─────────────┐  WebSocket   ┌──────────────┐   ROS 2    ┌──────────┐
│robot-gateway│─────────────►│  rosbridge   │◄──────────►│ Robot HW │
└─────────────┘  (9090)      └──────────────┘  topics/   └──────────┘
      │                                        services/
      │ TCP/NDJSON (port 9843)                 actions
      │ Skills: list_topics, call_service,
      │         send_action_goal, estop
      │
      │ TCP/NDJSON (port 9845)
      │ Planner: FK, IK, drive_to
      │
      │ UDP (optional)
      │ Audio: PCM mic from Jetson
```

---

## Emotional Expression

Maurice expresses through a layered animation system defined in `config/emotions.yaml`:

| Layer | Mechanism | Examples |
|-------|-----------|----------|
| Full-body emotion | Named keyframe animations (arm + neck + wheels) | `wave`, `happy`, `thinking`, `celebrate`, `excited_spin` |
| Neck motion | Quick neck-only gestures | `nod`, `cute_lookup`, `slow_sweep`, `lookdown-shake` |
| Direct joints | Raw 6-DOF arm positions (radians) | Precise reaching, drawing, pointing |
| Speech | 1–3 sentences (VOICE) or 2–5 words (ARM) | Spoken via `/brain/tts` topic |

Priority: **emotion > neck_motion > arm_joints**. Animations are interpolated (`ease_in_out` or `linear`) across timed keyframes.

---

## Configuration

| File | Loaded by | Purpose |
|------|-----------|---------|
| `config/character.yaml` | `brain-rot` | Robot identity, camera mappings, kinematics, per-agent system prompts and JSON contracts |
| `config/emotions.yaml` | `brain-rot`, `conductor-ui` | Named emotion animations with keyframes |
| `config/neck-motion.yaml` | `brain-rot` | Neck-only gesture sequences |
| `config/memory.yaml` | `brain-rot` (read+write) | Persistent long-term memory entries (capped at 50, oldest-first compaction) |
| `config/rules.yaml` | (reference) | Global personality principles and anti-patterns |
| `config/skills.yaml` | `mcp-server`, `conductor-ui` | ROS skills catalog — MCP tools + UI display |
| `config/robot-gateway.yaml` | `robot-gateway` | WebSocket URL, IPC ports, ROS topic names |
| `secret.env` | `brain-rot` | API keys + model overrides (gitignored; see `secret.env.template`) |

---

## Personality Principles (`config/rules.yaml`)

Maurice's core trait is **`curious_thinker`**:

- Think before speaking — every utterance carries a genuine thought
- Remember and reference past observations
- Ask real questions you actually want answered
- Connect observations across time — notice what changed and wonder why
- Prefer one thoughtful sentence over three shallow ones
- Let humour emerge naturally, never forced

---

## MCP Integration (IDE / Agent Access)

`brain-rot/mcp-server/` provides a **stdio MCP server** that exposes robot skills as tools for IDE agents (Cursor, etc.). It reads `config/skills.yaml` at startup and dynamically registers one MCP tool per skill entry, plus generic gateway introspection tools (`robot_list_topics`, `robot_call_service`, etc.).

```
IDE Agent ──stdio──► mcp-server ──TCP(9843)──► robot-gateway ──WS──► rosbridge
```

Each tool invocation opens a fresh TCP socket to the skills IPC port, sends one NDJSON line, reads one reply, and closes. No persistent connection is held.

```bash
# Run the MCP server (requires robot-gateway on 9843)
cd brain-rot/mcp-server && pip install -r requirements.txt
python robot_gateway_mcp.py
```

---

## Ports Reference

| Port | Protocol | Service | Direction |
|------|----------|---------|-----------|
| **9090** | WebSocket | rosbridge (robot) | gateway → robot |
| **9842** | TCP/NDJSON | Telemetry + commands | gateway ↔ brain-rot, conductor-ui |
| **9843** | TCP/NDJSON | Skills req/rep | gateway ← conductor-ui, MCP server |
| **9844** | TCP/NDJSON | brain-rot control (ping, pause, status) | conductor-ui → brain-rot |
| **9845** | TCP/NDJSON | Planner (FK/IK, drive_to) | gateway ← conductor-ui, brain-rot |
| **9850** | UDP | Mic audio PCM (optional) | robot → gateway |
| **9999** | UDP | Leader-arm teleop (direct) | teleop → robot |
| **1420** | HTTP | Vite dev server (conductor-ui) | browser |

---

## Running

```bash
# Gateway (bridges ROS ↔ laptop)
cargo run -p robot-gateway

# Brain (LLM agents — requires GEMINI_API_KEY or compatible endpoint)
cargo run -p brain-rot

# Conductor UI (operator dashboard)
cd conductor-ui && npm run tauri dev

# Teleop (leader arm streaming)
cargo run -p teleop

# MCP server (optional — for IDE agent access)
cd brain-rot/mcp-server && python robot_gateway_mcp.py
```

---

## License

RoboHacks 2026 hackathon project.
