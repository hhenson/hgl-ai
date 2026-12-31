//! Startup reads and the durable list of work. Keep the original documents for
//! deduplication and fencing. A marker can outlive its work, never the reverse.
use super::{Ingress, missed, read};
use hgl_ai_kit::hub::{nats::MAX_DOC_BYTES, new_id};
use hgl_ai_kit::{Doc, Hub, HubError, Revision, redact::redact};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeMap;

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
            for key in old {
                // No worker can retire a queue slot before load. For the
                // other queues a null cursor or settled record needs no marker.
                if prefix == "doc.forge.retry." {
                    if !key.trim_start_matches(prefix).contains('.') {
                        continue;
                    }
                } else if self
                    .get(&key)
                    .await?
                    .is_none_or(|doc| doc.value.is_null() || doc.value["settled"] == true)
                {
                    continue;
                }
                self.recover("index document", &key, || mark(hub, &key))
                    .await?;
            }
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
                    if serde_json::to_vec(&page).expect("serializable index").len() > MAX_DOC_BYTES
                    {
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
            let value = serde_json::json!(page);
            let written = match revision {
                Some(rev) => hub.doc_update(&name, value, rev).await,
                None => hub.doc_create(&name, value).await,
            };
            match written {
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
