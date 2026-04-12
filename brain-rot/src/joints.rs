//! Parse `sensor_msgs/JointState` from robot-gateway `channel: "joints"` lines.

use serde_json::Value;

/// Extract six arm joint positions (rad) in joint1..joint6 order for gateway `arm_joint_state`.
pub fn parse_arm_joint_positions(msg: &Value) -> Option<Vec<f64>> {
    let positions = msg.get("position")?.as_array()?;
    if positions.len() < 6 {
        return None;
    }

    if let Some(names) = msg.get("name").and_then(|x| x.as_array()) {
        if names.len() == positions.len() {
            let mut by: std::collections::HashMap<String, usize> =
                std::collections::HashMap::new();
            for (i, n) in names.iter().enumerate() {
                if let Some(s) = n.as_str() {
                    by.insert(s.to_lowercase(), i);
                }
            }
            let mut out = Vec::with_capacity(6);
            let mut ok = true;
            for jn in 1..=6 {
                let idx = by
                    .get(&format!("joint{jn}"))
                    .or_else(|| by.get(&format!("joint_{jn}")));
                if let Some(&i) = idx {
                    let v = positions.get(i)?.as_f64()?;
                    out.push(v);
                } else {
                    ok = false;
                    break;
                }
            }
            if ok && out.len() == 6 {
                return Some(out);
            }
        }
    }

    positions
        .iter()
        .take(6)
        .map(|x| x.as_f64())
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn named_joint1_to_6() {
        let msg = json!({
            "name": ["joint1","joint2","joint3","joint4","joint5","joint6"],
            "position": [0.1, 0.2, 0.3, 0.4, 0.5, 0.6],
        });
        let v = parse_arm_joint_positions(&msg).unwrap();
        assert_eq!(v, vec![0.1, 0.2, 0.3, 0.4, 0.5, 0.6]);
    }

    #[test]
    fn first_six_unnamed() {
        let msg = json!({
            "name": [],
            "position": [1.0, 2.0, 3.0, 4.0, 5.0, 6.0],
        });
        let v = parse_arm_joint_positions(&msg).unwrap();
        assert_eq!(v, vec![1.0, 2.0, 3.0, 4.0, 5.0, 6.0]);
    }
}
