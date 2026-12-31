//! Keep bulky comparisons separate from the changing journal. Each pool,
//! archive and staging document owns its parts. Only its current manifest
//! can lend a part to the next revision.
use anyhow::{Context, Result, ensure};
use hgl_ai_kit::{Hub, HubError, Revision, Time, hub::nats::MAX_DOC_BYTES};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

#[derive(Default, Serialize, Deserialize)]
struct Manifest {
    parts: Vec<String>,
    comparisons: Vec<String>,
    inline: Option<Value>,
}

impl Manifest {
    fn load(value: Value) -> Result<Self> {
        if value.get("parts").is_some() {
            return Ok(serde_json::from_value(value)?);
        }
        Ok(Self {
            inline: Some(value),
            ..Self::default()
        })
    }

    fn names(&self) -> impl Iterator<Item = &String> {
        self.parts.iter().chain(&self.comparisons)
    }

    async fn metadata(&mut self, hub: &dyn Hub) -> Result<Value> {
        match self.inline.take() {
            Some(record) => Ok(record),
            None => read_parts(hub, &self.parts).await,
        }
    }

    async fn read<T: DeserializeOwned>(mut self, hub: &dyn Hub) -> Result<T> {
        let record = self.metadata(hub).await?;
        self.complete(hub, record).await
    }

    async fn complete<T: DeserializeOwned>(self, hub: &dyn Hub, mut record: Value) -> Result<T> {
        if !self.comparisons.is_empty() {
            *comparisons(&mut record).context("missing comparison slot")? =
                read_parts(hub, &self.comparisons).await?;
        }
        Ok(serde_json::from_value(record)?)
    }
}

fn prefix(key: &str) -> String {
    format!("doc.coordinator.evidence.{:x}.", Sha256::digest(key))
}

// Stage holds a pull directly. Pool and archive hold it in the task row.
fn comparisons(record: &mut Value) -> Option<&mut Value> {
    if record.get("row").is_some() {
        record.pointer_mut("/row/review/pull/files")
    } else {
        record.pointer_mut("/pull/files")
    }
}

async fn store_parts(
    hub: &dyn Hub,
    generation: &str,
    previous: &Manifest,
    text: &str,
) -> Result<Vec<String>> {
    let mut remaining = text;
    let mut parts = Vec::new();
    while !remaining.is_empty() {
        // Already-encoded JSON expands at most twofold as a JSON string.
        let mut end = remaining.len().min((MAX_DOC_BYTES - 2) / 2);
        while !remaining.is_char_boundary(end) {
            end -= 1;
        }
        let part = &remaining[..end];
        let digest = format!("{:x}", Sha256::digest(part));
        if let Some(old) = previous.names().find(|s| s.ends_with(&digest)) {
            parts.push(old.clone());
        } else {
            let name = format!("{generation}.{digest}");
            match hub.doc_create(&name, json!(part)).await {
                Ok(_) => (),
                Err(HubError::Conflict { .. }) => {
                    let doc = hub.doc_get(&name).await?.context("missing staged part")?;
                    ensure!(doc.value == part, "conflicting evidence part");
                }
                Err(e) => return Err(e.into()),
            }
            parts.push(name);
        }
        remaining = &remaining[end..];
    }
    Ok(parts)
}

async fn read_parts(hub: &dyn Hub, names: &[String]) -> Result<Value> {
    let mut text = String::new();
    for name in names {
        ensure!(
            name.starts_with("doc.coordinator.evidence."),
            "wrong part key"
        );
        let doc = hub.doc_get(name).await?.context("missing evidence part")?;
        let part = doc.value.as_str().context("invalid evidence part")?;
        ensure!(
            name.ends_with(&format!("{:x}", Sha256::digest(part))),
            "wrong evidence part"
        );
        text.push_str(part);
    }
    Ok(serde_json::from_str(&text)?)
}

/// The owning record without its separately stored file comparison.
/// Backfilling ownership must not require another task's comparison.
pub(crate) async fn metadata(hub: &dyn Hub, value: Value) -> Result<Value> {
    Manifest::load(value)?.metadata(hub).await
}

/// A lost stage CAS can leave a candidate for a different task. Check
/// ownership before collecting parts or loading the comparison.
pub(crate) async fn recover_if<T: DeserializeOwned>(
    hub: &dyn Hub,
    key: &str,
    belongs: impl FnOnce(&Value) -> bool,
) -> Result<Option<T>> {
    let Some(doc) = hub.doc_get(key).await? else {
        return Ok(None);
    };
    let mut live = Manifest::load(doc.value)?;
    let record = live.metadata(hub).await?;
    if !belongs(&record) {
        return Ok(None);
    }
    collect(hub, &prefix(key), doc.revision, &live).await?;
    live.complete(hub, record).await.map(Some)
}

pub(crate) async fn decode<T: DeserializeOwned>(hub: &dyn Hub, value: Value) -> Result<T> {
    Manifest::load(value)?.read(hub).await
}

// The owner CAS can succeed just before collection is interrupted. A
// redelivery may never write this owner again, especially a bound PR.
// Resume against the committed revision before taking any replay shortcut.
pub(crate) async fn recover<T: DeserializeOwned>(
    hub: &dyn Hub,
    key: &str,
) -> Result<Option<(T, Revision)>> {
    let found = recover_dated(hub, key).await?;
    Ok(found.map(|(record, revision, _)| (record, revision)))
}

/// The same, with the time when the record was saved.
pub(crate) async fn recover_dated<T: DeserializeOwned>(
    hub: &dyn Hub,
    key: &str,
) -> Result<Option<(T, Revision, Time)>> {
    let Some(doc) = hub.doc_get(key).await? else {
        return Ok(None);
    };
    let live = Manifest::load(doc.value)?;
    collect(hub, &prefix(key), doc.revision, &live).await?;
    Ok(Some((live.read(hub).await?, doc.revision, doc.created)))
}

// The CAS winner at R can collect unused parts staged against revisions
// below R, including abandoned writes. Later writers either inherit a live
// reference or use a fresh key based on R or higher. Never resurrect an
// unreferenced key, even for identical content.
async fn collect(hub: &dyn Hub, prefix: &str, revision: Revision, live: &Manifest) -> Result<()> {
    for name in hub.doc_keys(prefix).await? {
        let base = name
            .strip_prefix(prefix)
            .and_then(|s| s.split_once('.'))
            .and_then(|(n, _)| n.parse::<u64>().ok())
            .context("invalid evidence generation")?;
        if base >= revision.0 || live.names().any(|s| s == &name) {
            continue;
        }
        if let Some(part) = hub.doc_get(&name).await? {
            match hub.doc_delete(&name, part.revision).await {
                Ok(()) | Err(HubError::Conflict { .. }) => (),
                Err(e) => return Err(e.into()),
            }
        }
    }
    Ok(())
}

pub(crate) async fn save(
    hub: &dyn Hub,
    key: &str,
    expected: Option<Revision>,
    mut value: Value,
) -> Result<Revision> {
    let prefix = prefix(key);
    let mut live = Manifest::default();
    if serde_json::to_vec(&value)?.len() > MAX_DOC_BYTES / 2 {
        let mut previous = Manifest::default();
        if let Some(r) = expected {
            let doc = hub.doc_get(key).await?.context("missing evidence owner")?;
            ensure!(doc.revision == r, "evidence owner changed");
            if doc.value.get("parts").is_some() {
                previous = serde_json::from_value(doc.value)?;
            }
        }
        let generation = format!("{prefix}{}", expected.map_or(0, |r| r.0));
        if let Some(files) = comparisons(&mut value) {
            let text = serde_json::to_string(files)?;
            if text.len() > MAX_DOC_BYTES / 4 {
                live.comparisons = store_parts(hub, &generation, &previous, &text).await?;
                *files = Value::Null;
            }
        }
        let text = serde_json::to_string(&value)?;
        if text.len() <= MAX_DOC_BYTES / 2 {
            live.inline = Some(value);
        } else {
            live.parts = store_parts(hub, &generation, &previous, &text).await?;
        }
        value = serde_json::to_value(&live)?;
        ensure!(
            serde_json::to_vec(&value)?.len() <= MAX_DOC_BYTES,
            "too many evidence parts"
        );
    }
    let revision = match expected {
        None => hub.doc_create(key, value).await?,
        Some(r) => hub.doc_update(key, value, r).await?,
    };
    collect(hub, &prefix, revision, &live).await?;
    Ok(revision)
}
