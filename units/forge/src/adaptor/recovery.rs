//! Startup reads and the durable list of work. Keep the original documents for
//! deduplication and fencing. A marker can outlive its work, never the reverse.
use super::{Ingress, missed, read};
use hgl_ai_kit::hub::{nats::MAX_DOC_BYTES, new_id};
use hgl_ai_kit::{Doc, Hub, HubError, Revision, redact::redact};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeMap;

// JetStream charges the CAS header to the same limit as the JSON. Leave
// room for the largest revision even on a create so later updates fit.
const PAGE_BYTES: usize = MAX_DOC_BYTES
    - b"NATS/1.0\r\nNats-Expected-Last-Subject-Sequence: \r\n\r\n".len()
    - (u64::MAX.ilog10() as usize + 1);

#[derive(Clone, Copy)]
pub(super) enum Batch {
    Import,
    Renew,
}

impl Ingress {
    pub(super) async fn recover<T, F: Future<Output = Result<T, HubError>>>(
        &self,
        operation: &str,
        key: &str,
        mut run: impl FnMut() -> F,
    ) -> crate::Result<T> {
        let mut delay = 1;
        loop {
            match run().await {
                Ok(value) => return Ok(value),
                Err(error) => {
                    let reason = redact(&error.to_string());
                    let key = redact(key);
                    if !read::transient_lookup(&error) {
                        return Err(crate::invalid(format!("{operation} {key}: {reason}")));
                    }
                    tracing::warn!(operation,%key,%reason,delay,"retrying startup read");
                    read::pause(self.hub.as_ref(), delay).await;
                    delay = (delay * 2).min(self.pulls.retry_cap());
                }
            }
        }
    }

    pub(super) async fn list(&self, prefix: &str) -> crate::Result<Vec<String>> {
        self.recover("list documents", prefix, || self.hub.doc_keys(prefix))
            .await
    }

    pub(super) async fn get(&self, key: &str) -> crate::Result<Option<Doc>> {
        self.recover("read document", key, || self.hub.doc_get(key))
            .await
    }

    pub(super) async fn retire(&self, key: &str) -> crate::Result<()> {
        let hub = &super::later::ServiceHub::startup(self);
        let token = ticket(hub, key).await.map_err(|err| hub.failure(err))?;
        clear(hub, key, token).await;
        Ok(())
    }

    /// Read after catch-up. If a standby advanced the scan position first,
    /// its committed work must be visible in this pass.
    pub(super) async fn unfinished(&self, prefix: &str) -> crate::Result<Vec<Doc>> {
        let mut work = Vec::new();
        let hub = &super::later::ServiceHub::startup(self);
        for (key, token) in self.entries(prefix).await? {
            match self.get(&key).await? {
                Some(doc) if doc.value["settled"] != true => work.push(doc),
                _ => clear(hub, &key, Some(token)).await,
            }
        }
        Ok(work)
    }

    pub(super) async fn outstanding(&self, prefix: &str) -> crate::Result<Vec<String>> {
        Ok(self.entries(prefix).await?.into_keys().collect())
    }

    // Only a durable advance proves that a Ready slot is spent. If the
    // deletion fails, retain the slot for the normal recovery pass.
    async fn legacy_slots(&self, prefix: &str, old: Vec<String>) -> crate::Result<Vec<String>> {
        let mut cursors = BTreeMap::new();
        let mut slots = Vec::new();
        for slot in old {
            let Some((key, seq)) = slot
                .rsplit_once('.')
                .filter(|(key, _)| key.starts_with(prefix))
            else {
                continue;
            };
            let seq = seq
                .parse::<u64>()
                .map_err(|_| crate::invalid(format!("invalid Ready slot {slot}")))?;
            let next = match cursors.get(key) {
                Some(&next) => next,
                None => {
                    let next = self
                        .get(key)
                        .await?
                        .and_then(|doc| doc.value.as_u64())
                        .unwrap_or_default();
                    cursors.insert(key.to_owned(), next);
                    next
                }
            };
            if seq < next {
                let Some(doc) = self.get(&slot).await? else {
                    continue;
                };
                if self.hub.doc_delete(&slot, doc.revision).await.is_ok() {
                    continue;
                }
            }
            slots.push(slot);
        }
        Ok(slots)
    }

    // One queue per scan. Commit links before their children and merge
    // against the latest page again on conflict.
    pub(super) async fn index_batch(&self, keys: Vec<&str>, batch: Batch) -> crate::Result<()> {
        let Some(first) = keys.first() else {
            return Ok(());
        };
        let startup = super::later::ServiceHub::startup(self);
        let mut pending = vec![(root(first), 0, keys)];
        while let Some((name, depth, keys)) = pending.pop() {
            let children = match batch {
                Batch::Import => {
                    self.recover("import work page", &name, || {
                        merge_page(self.hub.as_ref(), &name, depth, &keys, batch)
                    })
                    .await?
                }
                // Retry transient reads, but leave the cursor untouched
                // on a failed write so the next start replays the scan.
                Batch::Renew => merge_page(&startup, &name, depth, &keys, batch)
                    .await
                    .map_err(|err| startup.failure(err))?,
            };
            for (slot, keys) in children {
                pending.push((format!("{name}.{slot:x}"), depth + 1, keys));
            }
        }
        Ok(())
    }

    /// Import all old keys once. An interrupted import repeats safely. A stop
    /// after the flag leaves the ordinary recovery pass to prune stale markers.
    async fn entries(&self, prefix: &str) -> crate::Result<BTreeMap<String, String>> {
        let hub = self.hub.as_ref();
        let flag = format!(
            "doc.forge.indexed.v2.{}",
            prefix
                .trim_end_matches('.')
                .trim_start_matches("doc.forge.")
        );
        if self.get(&flag).await?.is_none() {
            let old = self.list(prefix).await?;
            let work = if prefix == "doc.forge.retry." {
                self.legacy_slots(prefix, old).await?
            } else {
                let mut live = Vec::new();
                for key in old {
                    if self
                        .get(&key)
                        .await?
                        .is_some_and(|doc| !doc.value.is_null() && doc.value["settled"] != true)
                    {
                        live.push(key);
                    }
                }
                live
            };
            self.index_batch(work.iter().map(String::as_str).collect(), Batch::Import)
                .await?;
            self.recover("finish index", &flag, || {
                missed::create(hub, &flag, Value::Bool(true))
            })
            .await?;
        }
        // Never list the index. LastPerSubject also returns purge headers.
        let mut work = BTreeMap::new();
        let mut pages = vec![root(prefix)];
        while let Some(name) = pages.pop() {
            let (page, _) =
                decode(self.get(&name).await?).map_err(|e| crate::invalid(e.to_string()))?;
            work.extend(page.entries);
            for (slot, used) in page.children.into_iter().enumerate() {
                if used {
                    pages.push(format!("{name}.{slot:x}"));
                }
            }
        }
        Ok(work)
    }
}

fn root(key: &str) -> String {
    let queue = key
        .trim_start_matches("doc.forge.")
        .split('.')
        .next()
        .unwrap_or_default();
    format!("doc.forge.owed.v2.{queue}")
}

// One child per hex digit of the key digest. Publish a link before using
// the child. A stop can leave an empty page, never an unreachable entry.
// Existing entries stay put. Once linked, a child owns all new entries
// for its digit, even when space later opens up in the parent.
#[derive(Default, Serialize, Deserialize)]
struct Page {
    entries: BTreeMap<String, String>,
    children: [bool; 16],
}

fn decode(doc: Option<Doc>) -> Result<(Page, Option<Revision>), HubError> {
    let Some(doc) = doc else {
        return Ok((Page::default(), None));
    };
    let page = serde_json::from_value(doc.value)
        .map_err(|_| HubError::Invalid(format!("invalid work index {}", doc.name)))?;
    Ok((page, Some(doc.revision)))
}

fn bytes(value: &impl Serialize) -> usize {
    serde_json::to_vec(value).expect("serializable index").len()
}

async fn merge_page<'a>(
    hub: &dyn Hub,
    name: &str,
    depth: usize,
    keys: &[&'a str],
    batch: Batch,
) -> Result<BTreeMap<usize, Vec<&'a str>>, HubError> {
    loop {
        let (mut page, revision) = decode(hub.doc_get(name).await?)?;
        let mut children = BTreeMap::<usize, Vec<&str>>::new();
        let mut used = bytes(&page);
        let mut changed = false;
        for &key in keys {
            if let Some(token) = page.entries.get_mut(key) {
                if let Batch::Renew = batch {
                    used -= bytes(token);
                    *token = new_id();
                    used += bytes(token);
                    changed = true;
                }
                continue;
            }
            let slot = crate::fact::digest(key)
                .chars()
                .nth(depth)
                .and_then(|digit| digit.to_digit(16))
                .ok_or_else(|| HubError::Invalid(format!("work index exhausted at {name}")))?
                as usize;
            if !page.children[slot] {
                let token = new_id();
                // Count the escaped strings, colon and optional comma once
                // per pair instead of serializing the growing page each time.
                let extra = bytes(&key) + bytes(&token) + 1 + usize::from(!page.entries.is_empty());
                changed = true;
                if used + extra <= PAGE_BYTES {
                    page.entries.insert(key.to_owned(), token);
                    used += extra;
                    continue;
                }
                if page.entries.is_empty() {
                    return Err(HubError::Invalid(format!(
                        "work entry too large for {name}"
                    )));
                }
                page.children[slot] = true;
                used -= b"false".len() - b"true".len();
            }
            children.entry(slot).or_default().push(key);
        }
        if !changed {
            return Ok(children);
        }
        debug_assert_eq!(used, bytes(&page));
        if used > PAGE_BYTES {
            return Err(HubError::Invalid(format!("work page too large for {name}")));
        }
        match save_page(hub, name, page, revision).await {
            Ok(_) => return Ok(children),
            Err(HubError::Conflict { .. }) => continue,
            Err(error) => return Err(error),
        }
    }
}

async fn save_page(
    hub: &dyn Hub,
    name: &str,
    page: Page,
    revision: Option<Revision>,
) -> Result<Revision, HubError> {
    let value = serde_json::json!(page);
    match revision {
        Some(rev) => hub.doc_update(name, value, rev).await,
        None => hub.doc_create(name, value).await,
    }
}

enum Change<'a> {
    Read,
    Mark(&'a str),
    Clear(&'a str),
}

async fn change(hub: &dyn Hub, key: &str, change: Change<'_>) -> Result<Option<String>, HubError> {
    let mut name = root(key);
    let digest = crate::fact::digest(key);
    for digit in digest.chars() {
        let slot = digit.to_digit(16).expect("hex digest") as usize;
        loop {
            let (mut page, revision) = decode(hub.doc_get(&name).await?)?;
            let current = page.entries.get(key);
            if current.is_none() && page.children[slot] {
                break;
            }
            let mut descend = false;
            match change {
                Change::Read => return Ok(current.cloned()),
                Change::Clear(token) => {
                    if current.is_none_or(|saved| saved != token) {
                        return Ok(None);
                    }
                    page.entries.remove(key);
                }
                Change::Mark(token) => {
                    let old = page.entries.insert(key.to_owned(), token.to_owned());
                    // A link changes false to true, so it always fits.
                    if bytes(&page) > PAGE_BYTES {
                        if old.is_some() || page.entries.len() == 1 {
                            return Err(HubError::Invalid(format!(
                                "work entry too large for {name}"
                            )));
                        }
                        page.entries.remove(key);
                        page.children[slot] = true;
                        descend = true;
                    }
                }
            }
            match save_page(hub, &name, page, revision).await {
                Ok(_) if descend => break,
                Ok(_) => return Ok(None),
                Err(HubError::Conflict { .. }) => continue,
                Err(error) => return Err(error),
            }
        }
        name.push('.');
        name.push(digit);
    }
    Err(HubError::Invalid(format!("work index exhausted at {name}")))
}

/// A fresh token fences old workers independently of other entries on the page.
/// Event scans mark before writing and again after observing unsettled work,
/// including on replay. A concurrent startup may have read the first token
/// with a missing or still-settled document. It cannot clear the second one.
/// Only then may the scan advance past this event.
pub(super) async fn mark(hub: &dyn Hub, key: &str) -> Result<(), HubError> {
    change(hub, key, Change::Mark(&new_id())).await.map(|_| ())
}

pub(super) async fn ticket(hub: &dyn Hub, key: &str) -> Result<Option<String>, HubError> {
    change(hub, key, Change::Read).await
}

pub(super) async fn clear(hub: &dyn Hub, key: &str, token: Option<String>) {
    if let Some(token) = token
        && let Err(error) = change(hub, key, Change::Clear(&token)).await
    {
        tracing::warn!(key=%redact(key),error=%redact(&error.to_string()),"work marker remains until recovery");
    }
}
