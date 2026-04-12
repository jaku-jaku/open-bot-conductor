//! Rosbridge v2 `op: fragment` reassembly (large JSON messages, e.g. OccupancyGrid).

use std::collections::HashMap;

pub struct FragmentBuffer {
    total: usize,
    parts: Vec<Option<String>>,
}

/// Returns the full reassembled JSON string when all fragments arrived.
pub fn push_fragment(
    cache: &mut HashMap<String, FragmentBuffer>,
    id: &str,
    num: usize,
    total: usize,
    data: &str,
) -> Option<String> {
    if id.is_empty() || total == 0 || num >= total {
        return None;
    }

    let entry = cache.entry(id.to_string()).or_insert_with(|| FragmentBuffer {
        total,
        parts: vec![None; total],
    });

    if entry.total != total {
        *entry = FragmentBuffer {
            total,
            parts: vec![None; total],
        };
    }

    entry.parts[num] = Some(data.to_string());

    if entry.parts.iter().all(|p| p.is_some()) {
        let full: String = entry
            .parts
            .iter()
            .map(|p| p.as_ref().unwrap().as_str())
            .collect();
        cache.remove(id);
        return Some(full);
    }

    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    #[test]
    fn reassembles_three_parts() {
        let mut cache = HashMap::new();
        assert!(push_fragment(&mut cache, "a", 0, 3, r#"{"op":"p"#).is_none());
        assert!(push_fragment(&mut cache, "a", 1, 3, r#"ublish","topic":"#).is_none());
        let done = push_fragment(&mut cache, "a", 2, 3, r#"/t","msg":{}}"#);
        assert_eq!(
            done.as_deref(),
            Some(r#"{"op":"publish","topic":"/t","msg":{}}"#)
        );
    }
}
