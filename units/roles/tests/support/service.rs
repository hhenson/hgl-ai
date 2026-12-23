use super::inputs::CONTRACTS;
use serde_json::Value;

/// Have a result come from the identity that the tree's rows give its service on the host
/// that it states. The examples have the sender of a unit with one identity
/// (hgl-ai#2680).
pub fn sent(note: &mut Value) {
    let unit = note["env"]["sender"].as_str().unwrap();
    let rows: toml::Table = CONTRACTS[&format!("{unit}/hub.toml")].parse().unwrap();
    if rows.get("per_host").and_then(toml::Value::as_bool) == Some(true) {
        let host = note["body"]["host"].as_str().unwrap();
        note["env"]["sender"] = format!("{unit}.{host}").into();
    }
}
