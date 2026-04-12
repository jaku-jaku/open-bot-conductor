//! Minimal rosbridge v2 JSON ops (ROS 2 type names).

use serde_json::{json, Value};

pub fn subscribe(id: impl Into<String>, topic: &str, msg_type: &str) -> Value {
    json!({
        "op": "subscribe",
        "id": id.into(),
        "topic": topic,
        "type": msg_type,
        "queue_length": 1,
    })
}

/// Subscribe to a compressed-image topic with `queue_length: 1` so rosbridge
/// always discards stale frames and only delivers the newest one.
pub fn subscribe_image(id: impl Into<String>, topic: &str) -> Value {
    json!({
        "op": "subscribe",
        "id": id.into(),
        "topic": topic,
        "type": MSG_COMPRESSED_IMAGE,
        "queue_length": 1,
    })
}

pub fn advertise(id: impl Into<String>, topic: &str, msg_type: &str) -> Value {
    json!({
        "op": "advertise",
        "id": id.into(),
        "topic": topic,
        "type": msg_type,
    })
}

pub fn publish(id: impl Into<String>, topic: &str, msg: Value) -> Value {
    json!({
        "op": "publish",
        "id": id.into(),
        "topic": topic,
        "msg": msg,
    })
}

/// rosbridge v2 `call_service` (ROS 2). `type` is required by most rosbridge servers.
pub fn call_service(
    id: impl Into<String>,
    service: &str,
    type_: Option<&str>,
    args: Option<Value>,
) -> Value {
    let mut v = json!({
        "op": "call_service",
        "id": id.into(),
        "service": service,
    });
    if let Some(t) = type_ {
        v["type"] = json!(t);
    }
    if let Some(a) = args {
        v["args"] = a;
    }
    v
}

/// rosbridge v2 `send_action_goal` (ROS 2).
pub fn send_action_goal(
    id: impl Into<String>,
    action: &str,
    action_type: &str,
    goal: Value,
) -> Value {
    json!({
        "op": "send_action_goal",
        "id": id.into(),
        "action": action,
        "action_type": action_type,
        "goal": goal,
    })
}

pub const MSG_JOINT_STATE: &str = "sensor_msgs/msg/JointState";
pub const MSG_LASER_SCAN: &str = "sensor_msgs/msg/LaserScan";
pub const MSG_ODOMETRY: &str = "nav_msgs/msg/Odometry";
/// `std_msgs/Float64MultiArray` — maurice `arm` subscribes on `/mars/arm/commands`.
pub const MSG_FLOAT64_MULTI_ARRAY: &str = "std_msgs/msg/Float64MultiArray";
pub const MSG_TWIST: &str = "geometry_msgs/msg/Twist";
pub const MSG_OCCUPANCY_GRID: &str = "nav_msgs/msg/OccupancyGrid";
pub const MSG_COMPRESSED_IMAGE: &str = "sensor_msgs/msg/CompressedImage";
pub const MSG_POSE_WITH_COV: &str = "geometry_msgs/msg/PoseWithCovarianceStamped";
pub const MSG_AVAILABLE_SKILLS: &str = "brain_messages/msg/AvailableSkills";
pub const MSG_STRING: &str = "std_msgs/msg/String";
/// `std_msgs/Int32` — used by the maurice head driver on `/mars/head/set_position`.
pub const MSG_INT32: &str = "std_msgs/msg/Int32";

/// [`rosapi`](https://github.com/RobotWebTools/rosbridge_suite) must be running next to `rosbridge_server`.
pub const ROSAPI_SRV_TOPICS: &str = "/rosapi/topics";
pub const ROSAPI_TYPE_TOPICS: &str = "rosapi_msgs/srv/Topics";
pub const ROSAPI_SRV_SERVICES: &str = "/rosapi/services";
pub const ROSAPI_TYPE_SERVICES: &str = "rosapi_msgs/srv/Services";
pub const ROSAPI_SRV_NODES: &str = "/rosapi/nodes";
pub const ROSAPI_TYPE_NODES: &str = "rosapi_msgs/srv/Nodes";

pub fn rosapi_list_topics(id: impl Into<String>) -> Value {
    call_service(
        id,
        ROSAPI_SRV_TOPICS,
        Some(ROSAPI_TYPE_TOPICS),
        Some(json!({})),
    )
}

pub fn rosapi_list_services(id: impl Into<String>) -> Value {
    call_service(
        id,
        ROSAPI_SRV_SERVICES,
        Some(ROSAPI_TYPE_SERVICES),
        Some(json!({})),
    )
}

pub fn rosapi_list_nodes(id: impl Into<String>) -> Value {
    call_service(
        id,
        ROSAPI_SRV_NODES,
        Some(ROSAPI_TYPE_NODES),
        Some(json!({})),
    )
}
