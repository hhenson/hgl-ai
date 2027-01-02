//! Keep bulky comparisons separate from the changing journal. Each pool,
//! archive and staging document owns its parts. Only its current manifest
//! can lend a part to the next revision.
use anyhow::{Context, Result, ensure};
use hgl_ai_kit::{Hub, HubError, Revision, Time, hub::nats::MAX_DOC_BYTES};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::sync::atomic::{AtomicBool, Ordering};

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

/// Says that parts of this record can be there. It is written before the first of
/// them, since most records never have one, and to list them costs the hub far more
/// than to read this (hgl-ai#7592).
fn mark(key: &str) -> String {
    format!("doc.coordinator.staged.{:x}", Sha256::digest(key))
}

/// Whether the mark of a record can be there, as its holder last saw it. Until it has
/// looked, it can. Another writer that sets it later loses to the next save of this
/// holder or wins over it, and the next load looks again in both cases.
pub(crate) struct Marked(AtomicBool);

impl Default for Marked {
    fn default() -> Self {
        Self(AtomicBool::new(true))
    }
}

impl Marked {
    fn get(&self) -> bool {
        self.0.load(Ordering::Relaxed)
    }

    fn set(&self, marked: bool) {
        self.0.store(marked, Ordering::Relaxed);
    }
}

async fn set_mark(hub: &dyn Hub, key: &str, base: u64) -> Result<()> {
    let name = mark(key);
    let value = json!({"base": base});
    let written = match hub.doc_get(&name).await? {
        Some(doc) if doc.value == value => return Ok(()),
        Some(doc) => hub.doc_update(&name, value, doc.revision).await,
        None => hub.doc_create(&name, value).await,
    };
    match written {
        // Another writer of the same record has just set it.
        Ok(_) | Err(HubError::Conflict { .. }) => Ok(()),
        Err(e) => Err(e.into()),
    }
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
    collect(hub, key, doc.revision, &live).await?;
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
    let found = recover_marked(hub, key).await?;
    Ok(found.map(|(record, revision, at, _)| (record, revision, at)))
}

/// The same, with what this saw of the mark, for [`save_marked`].
pub(crate) async fn recover_marked<T: DeserializeOwned>(
    hub: &dyn Hub,
    key: &str,
) -> Result<Option<(T, Revision, Time, Marked)>> {
    let Some(doc) = hub.doc_get(key).await? else {
        return Ok(None);
    };
    let live = Manifest::load(doc.value)?;
    let marked = Marked::default();
    marked.set(collect(hub, key, doc.revision, &live).await?);
    let record = live.read(hub).await?;
    Ok(Some((record, doc.revision, doc.created, marked)))
}

// The CAS winner at R can collect unused parts staged against revisions
// below R, including abandoned writes. Later writers either inherit a live
// reference or use a fresh key based on R or higher. Never resurrect an
// unreferenced key, even for identical content.
// Gives whether the mark can still be there.
async fn collect(hub: &dyn Hub, key: &str, revision: Revision, live: &Manifest) -> Result<bool> {
    let name = mark(key);
    let marked = hub.doc_get(&name).await?;
    let bare = live.names().next().is_none();
    if bare && marked.is_none() {
        return Ok(false);
    }
    let prefix = prefix(key);
    let mut newer = false;
    for name in hub.doc_keys(&prefix).await? {
        let base = name
            .strip_prefix(&prefix)
            .and_then(|s| s.split_once('.'))
            .and_then(|(n, _)| n.parse::<u64>().ok())
            .context("invalid evidence generation")?;
        newer |= base >= revision.0;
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
    // A writer on this revision or a later one has set it again for its own parts.
    if let Some(doc) = marked.filter(|_| bare && !newer)
        && doc.value["base"].as_u64().is_some_and(|b| b < revision.0)
    {
        match hub.doc_delete(&name, doc.revision).await {
            Ok(()) => return Ok(false),
            Err(HubError::Conflict { .. }) => (),
            Err(e) => return Err(e.into()),
        }
    }
    Ok(true)
}

pub(crate) async fn save(
    hub: &dyn Hub,
    key: &str,
    expected: Option<Revision>,
    value: Value,
) -> Result<Revision> {
    save_marked(hub, key, expected, value, &Marked::default()).await
}

/// The same for a record whose holder knows its mark. Where none was there, a save
/// without parts does not look for any.
pub(crate) async fn save_marked(
    hub: &dyn Hub,
    key: &str,
    expected: Option<Revision>,
    mut value: Value,
    marked: &Marked,
) -> Result<Revision> {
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
        let base = expected.map_or(0, |r| r.0);
        marked.set(true);
        set_mark(hub, key, base).await?;
        let generation = format!("{}{base}", prefix(key));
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
    if marked.get() {
        marked.set(collect(hub, key, revision, &live).await?);
    }
    Ok(revision)
}

#[cfg(test)]
#[tokio::test]
async fn only_the_matching_task_resumes_collection_on_a_frozen_stage() {
    let (memory, _) = hgl_ai_kit::hub::memory::MemoryHub::scripted();
    let hub = memory.connect("coordinator");
    let key = "doc.coordinator.pull.demo.40";
    let large = json!({"pull":{"number":40,"files":["x".repeat(MAX_DOC_BYTES / 2)]}});
    let first = save(&hub, key, None, large).await.unwrap();
    let parts = prefix(key);
    let old = hub.doc_keys(&parts).await.unwrap();
    memory.cut(&old[0], 0);
    let bound = json!({"issue":12,"pull":{"number":40,"files":[]}});
    assert!(save(&hub, key, Some(first), bound.clone()).await.is_err());

    // A stale candidate must leave the owner's interrupted cleanup alone.
    let other = recover_if::<Value>(&hub, key, |s| s["issue"] == 13)
        .await
        .unwrap();
    assert!(other.is_none());
    assert!(hub.doc_get(&old[0]).await.unwrap().is_some());
    assert!(hub.doc_get(&mark(key)).await.unwrap().is_some());

    let found = recover_if::<Value>(&hub, key, |s| s["issue"] == 12)
        .await
        .unwrap();
    assert_eq!(found, Some(bound));
    assert!(hub.doc_keys(&parts).await.unwrap().is_empty());
    assert!(hub.doc_get(&mark(key)).await.unwrap().is_none());
}

#[cfg(test)]
const POOL: &str = "doc.coordinator.pool";

/// A small record that was saved and loaded, and then a save of a large one that was cut:
/// its parts are written, and the record itself is not. Gives both records, the revision
/// of the small one and what its load saw of the mark.
#[cfg(test)]
async fn a_cut_save() -> (impl Hub, [Value; 2], Revision, Marked) {
    let (memory, _) = hgl_ai_kit::hub::memory::MemoryHub::scripted();
    let hub = memory.connect("coordinator");
    let small = json!({"pull": {"files": ["a"]}});
    let large = json!({"pull": {"files": ["x".repeat(600_000)]}});
    save(&hub, POOL, None, small.clone()).await.unwrap();
    let marks = hub.doc_keys("doc.coordinator.staged.").await.unwrap();
    assert!(marks.is_empty());
    let loaded = recover_marked::<Value>(&hub, POOL).await.unwrap();
    let (_, first, _, marked) = loaded.unwrap();
    memory.cut(POOL, 0);
    let cut = save(&hub, POOL, Some(first), large.clone()).await;
    assert!(cut.is_err());
    (hub, [small, large], first, marked)
}

/// Most records never have a part, and each is read and saved many times for one event.
/// So neither may ask the hub for a list, which costs it far more than a read.
#[cfg(test)]
#[tokio::test]
async fn only_a_record_that_had_parts_is_searched_for_them() {
    let (hub, [small, large], first, _) = a_cut_save().await;
    let key = POOL;
    let parts = || hub.doc_keys("doc.coordinator.evidence.");
    let marked = || hub.doc_keys("doc.coordinator.staged.");
    assert!(!parts().await.unwrap().is_empty());
    assert_eq!(marked().await.unwrap().len(), 1);

    // They belong to a write on this revision, which can still come.
    let (read, at) = recover::<Value>(&hub, key).await.unwrap().unwrap();
    assert_eq!((read, at), (small.clone(), first));
    assert!(!parts().await.unwrap().is_empty());

    let second = save(&hub, key, Some(first), large.clone()).await.unwrap();
    let (read, _) = recover::<Value>(&hub, key).await.unwrap().unwrap();
    assert_eq!(read, large);
    assert_eq!(marked().await.unwrap().len(), 1);

    save(&hub, key, Some(second), small.clone()).await.unwrap();
    assert!(parts().await.unwrap().is_empty());
    assert!(marked().await.unwrap().is_empty());
    let (read, _) = recover::<Value>(&hub, key).await.unwrap().unwrap();
    assert_eq!(read, small);
}

/// A holder that saw no mark asks for none at its saves, until it stages parts itself.
#[cfg(test)]
#[tokio::test]
async fn a_holder_looks_for_parts_only_where_some_were_staged() {
    // The save that was cut is of another writer, after the look of this holder.
    let (hub, [small, large], first, marked) = a_cut_save().await;
    let key = POOL;
    let parts = || hub.doc_keys("doc.coordinator.evidence.");
    assert!(!marked.get());
    let second = save_marked(&hub, key, Some(first), small.clone(), &marked)
        .await
        .unwrap();
    assert!(!parts().await.unwrap().is_empty());

    // The next load finds them.
    let loaded = recover_marked::<Value>(&hub, key).await.unwrap();
    let (_, at, _, marked) = loaded.unwrap();
    assert_eq!(at, second);
    assert!(parts().await.unwrap().is_empty());
    assert!(!marked.get());

    // Its own parts are looked for again, until they are gone.
    let third = save_marked(&hub, key, Some(second), large, &marked)
        .await
        .unwrap();
    assert!(marked.get());
    save_marked(&hub, key, Some(third), small, &marked)
        .await
        .unwrap();
    assert!(!marked.get());
    assert!(parts().await.unwrap().is_empty());
}
