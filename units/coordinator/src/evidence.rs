//! A comparison alone can fill a message. Write oversized records in
//! immutable parts before committing their ordered references by CAS.
//! Retries and competing writers can safely reuse identical parts.
use anyhow::{Context, Result, ensure};
use hgl_ai_kit::{Hub, HubError, hub::nats::MAX_DOC_BYTES};
use serde::{Serialize, de::DeserializeOwned};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

fn key(part: &str) -> String {
    format!("doc.coordinator.evidence.{:x}", Sha256::digest(part))
}

async fn read(hub: &dyn Hub, name: &str) -> Result<String> {
    let doc = hub.doc_get(name).await?.context("missing evidence part")?;
    let part: String = serde_json::from_value(doc.value)?;
    ensure!(key(&part) == name, "wrong evidence part");
    Ok(part)
}

pub(crate) async fn encode(hub: &dyn Hub, record: &impl Serialize) -> Result<Value> {
    let value = serde_json::to_value(record)?;
    let text = serde_json::to_string(&value)?;
    if text.len() <= MAX_DOC_BYTES / 2 {
        return Ok(value);
    }
    let mut remaining = text.as_str();
    let mut parts = Vec::new();
    while !remaining.is_empty() {
        // Already-encoded JSON expands at most twofold as a JSON string.
        let mut end = remaining.len().min((MAX_DOC_BYTES - 2) / 2);
        while !remaining.is_char_boundary(end) {
            end -= 1;
        }
        let part = &remaining[..end];
        let name = key(part);
        match hub.doc_create(&name, json!(part)).await {
            Ok(_) => (),
            Err(HubError::Conflict { .. }) => {
                ensure!(read(hub, &name).await? == part, "conflicting evidence part");
            }
            Err(e) => return Err(e.into()),
        }
        parts.push(name);
        remaining = &remaining[end..];
    }
    let manifest = json!({"parts": parts});
    ensure!(
        serde_json::to_vec(&manifest)?.len() <= MAX_DOC_BYTES / 2,
        "too many evidence parts"
    );
    Ok(manifest)
}

pub(crate) async fn decode<T: DeserializeOwned>(hub: &dyn Hub, value: Value) -> Result<T> {
    let Some(parts) = value.get("parts") else {
        return Ok(serde_json::from_value(value)?);
    };
    let mut text = String::new();
    for name in parts.as_array().context("invalid evidence manifest")? {
        let name = name.as_str().context("invalid part name")?;
        ensure!(
            name.starts_with("doc.coordinator.evidence."),
            "wrong part key"
        );
        text.push_str(&read(hub, name).await?);
    }
    Ok(serde_json::from_str(&text)?)
}
