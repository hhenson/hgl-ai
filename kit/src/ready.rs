//! Ready request placement and the identity of the asking seat.
mod target;
pub use target::check_target;

use serde_json::Value;

/// Match a complete pair against a Ready request with alternatives.
/// Callers handle absent alternatives and their own routing rules.
pub fn matches_pair(ask: &Value, platform: &Value, arch: &Value) -> bool {
    let same = |pair: &Value| pair["platform"] == *platform && pair["arch"] == *arch;
    platform.is_string()
        && arch.is_string()
        && ask["purpose"] == "ready"
        && ask["host"].is_null()
        && ask["platform"].is_string()
        && ask["arch"].is_string()
        && ask["ready_alternatives"]
            .as_array()
            .is_some_and(|pairs| same(ask) || pairs.iter().any(same))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn accepts_only_complete_pairs_from_valid_ready_requests() {
        let ask = json!({
            "purpose": "ready", "platform": "linux", "arch": "x86_64",
            "ready_alternatives": [{"platform": "macos", "arch": "arm64"}],
        });
        let matches =
            |ask: &Value, reply: Value| matches_pair(ask, &reply["platform"], &reply["arch"]);
        let default = json!({"platform": "linux", "arch": "x86_64"});
        let alternate = json!({"platform": "macos", "arch": "arm64"});
        assert!(matches(&ask, default.clone()));
        assert!(matches(&ask, alternate.clone()));
        for reply in [
            json!({"platform": "linux", "arch": "arm64"}),
            json!({"platform": "macos", "arch": "x86_64"}),
            json!({"platform": "linux"}),
            json!({"platform": 1, "arch": "arm64"}),
        ] {
            assert!(!matches(&ask, reply));
        }

        let mut empty = ask.clone();
        empty["ready_alternatives"] = json!([]);
        assert!(matches(&empty, default));
        assert!(!matches(&empty, alternate.clone()));

        for (key, value) in [
            ("host", json!("host-b")),
            ("purpose", json!("gate")),
            ("ready_alternatives", Value::Null),
        ] {
            let mut invalid = ask.clone();
            invalid[key] = value;
            assert!(!matches(&invalid, alternate.clone()));
        }
        let mut missing = ask;
        missing.as_object_mut().unwrap().remove("arch");
        assert!(!matches(&missing, alternate));
    }
}
