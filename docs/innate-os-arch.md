# innate-os — Robot-Side Architecture

> Git submodule: `jaku-jaku/innate-os` checked out at `innate-os/`

innate-os is the full ROS 2 workspace that runs on the Jetson (robot). This document maps how it connects to the hackathon repo's laptop-side components.

---

## Package Map

```
innate-os/
├── ros2_ws/src/
│   ├── brain/
│   │   ├── brain_client/        WebSocket bridge to cloud/laptop agents
│   │   ├── brain_messages/      IDL: AvailableSkills, ExecuteSkill action, TTS, etc.
│   │   └── manipulation/        Recording, replay, policy execution
│   │
│   ├── cloud/
│   │   ├── clients/             Auth, proxy, training clients + training-manager UI
│   │   ├── innate_cloud_msgs/   Cloud-specific message/service defs
│   │   ├── innate_logger/       Vitals + chat logging to cloud
│   │   ├── innate_training_node/ Training job management
│   │   └── innate_uninavid/     Vision-language navigation (cam → cloud WS → cmd_vel)
│   │
│   └── maurice_bot/
│       ├── maurice_arm/         Arm driver + arm camera
│       ├── maurice_bringup/     Launch files, robot_config.yaml
│       ├── maurice_bt_provisioner/  Bluetooth provisioning
│       ├── maurice_cam/         GStreamer / OpenCV camera driver
│       ├── maurice_control/     Joystick, keyboard, leader-arm control
│       ├── maurice_msgs/        Robot-specific message defs
│       ├── maurice_nav/         Nav2 integration, mode_manager
│       ├── maurice_sim/         MuJoCo simulation
│       ├── maurice_sim_bringup/ rosbridge for sim
│       └── stage_ros2/          Stage 2-D simulator wrapper
│
├── skills/                      Python skill modules (auto-discovered by brain_client)
├── inputs/                      Input devices (micro_input STT, arm vitals)
├── agents/                      Python agent directives
├── scripts/                     Operational scripts (debug, update, diagnostics)
├── systemd/                     systemd units for robot services
└── external/                    Standalone demos and utilities
```

---

## Key Interfaces Used by the Hackathon Repo

### rosbridge (port 9090)

`robot-gateway` connects to `rosbridge_server` (launched by `maurice_bringup` or `maurice_sim_bringup`) and subscribes/publishes these topics:

| Direction | Topic | Type | Consumer |
|-----------|-------|------|----------|
| sub | `/mars/arm/state` | `sensor_msgs/JointState` | gateway → brain-rot (channel: `joints`) |
| sub | `/mars/main_camera/*/compressed` | `sensor_msgs/CompressedImage` | gateway → brain-rot (channel: `image`) |
| sub | `/mars/arm/image_raw/compressed` | `sensor_msgs/CompressedImage` | gateway → brain-rot (channel: `image`) |
| sub | `/map` | `nav_msgs/OccupancyGrid` | gateway planner (A* path following) |
| sub | `/amcl_pose` | `PoseWithCovarianceStamped` | gateway planner (robot localisation) |
| sub | `/odom` | `nav_msgs/Odometry` | gateway → brain-rot (channel: `odom`) |
| sub | `/scan` | `sensor_msgs/LaserScan` | gateway energy field (proximity sectors) |
| sub | `/brain/available_skills` | `brain_messages/AvailableSkills` | gateway skills IPC cache |
| sub | `/brain/chat_in` | `std_msgs/String` | gateway → brain-rot (channel: `transcript`) |
| sub | `/nav/current_mode` | `std_msgs/String` | gateway → conductor-ui |
| sub | `/nav/available_maps` | `std_msgs/String` | gateway → conductor-ui |
| sub | `/nav/current_map` | `std_msgs/String` | gateway → conductor-ui |
| **pub** | `/cmd_vel` | `geometry_msgs/Twist` | Nav2 / base driver |
| **pub** | `/mars/arm/commands` | `std_msgs/Float64MultiArray` | maurice_arm |
| **pub** | `/brain/tts` | `std_msgs/String` | brain_client → TTS |
| **pub** | `/brain/chat_in` | `std_msgs/String` | conductor-ui Mac mic → brain_client |
| **pub** | `/mars/head/set_position` | `std_msgs/Int32` | Head tilt driver |

### Skills Execution

`brain_client` exposes an `ExecuteSkill` action server. The gateway's skills IPC (port 9843) can send `send_action_goal` requests that rosbridge forwards to this action. Skills are Python modules under `innate-os/skills/` — each is a class inheriting `Primitive` or `PhysicalPrimitive`.

### Leader-Arm Teleop (direct UDP)

`maurice_control` includes a `udp_leader_receiver` node that listens on UDP port **9999**. The hackathon repo's `teleop` crate sends Dynamixel positions directly here — this path **bypasses rosbridge entirely**.

### Audio / STT

`inputs/micro_input.py` captures microphone audio on the Jetson, sends PCM via UDP to the gateway (optional `audio_udp` config), and also publishes STT transcripts to `/brain/chat_in` via the OpenAI Whisper API (or local whisper on the robot).

---

## Docker Deployment

innate-os supports Docker-based deployment with three compose profiles:

| Profile | File | Purpose |
|---------|------|---------|
| dev | `docker-compose.dev.yml` | Volume-mounted source for rapid iteration |
| prod | `docker-compose.prod.yml` | Pre-built image, systemd-managed |
| test | `docker-compose.test.yml` | CI integration tests |

On bare-metal Jetson, services are managed via `systemd/` units.
