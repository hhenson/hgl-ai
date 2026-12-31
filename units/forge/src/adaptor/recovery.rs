//! Startup reads and the durable list of work. Keep the original documents for
//! deduplication and fencing. A marker can outlive its work, never the reverse.
use super::{Ingress, missed, read};
use hgl_ai_kit::{Doc, Hub, HubError, Revision, redact::redact};
use serde_json::Value;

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
        let ticket = self.get(&marker(key)).await?.map(|doc| doc.revision);
        clear(self.hub.as_ref(), key, ticket).await;
        Ok(())
    }

    pub(super) async fn unfinished(&self, prefix: &str) -> crate::Result<Vec<Doc>> {
        let mut work = Vec::new();
        for key in self.outstanding(prefix).await? {
            let revision = self.get(&marker(&key)).await?.map(|d| d.revision);
            match self.get(&key).await? {
                Some(doc) if doc.value["settled"] != true => work.push(doc),
                _ => clear(self.hub.as_ref(), &key, revision).await,
            }
        }
        Ok(work)
    }

    /// Import all old keys once. An interrupted import repeats safely. A stop
    /// after the flag leaves the ordinary recovery pass to prune stale markers.
    pub(super) async fn outstanding(&self, prefix: &str) -> crate::Result<Vec<String>> {
        let hub = self.hub.as_ref();
        let flag = format!(
            "doc.forge.indexed.{}",
            prefix
                .trim_end_matches('.')
                .trim_start_matches("doc.forge.")
        );
        if self.get(&flag).await?.is_none() {
            let old = self.list(prefix).await?;
            if old.is_empty() && prefix == "doc.forge.retry." {
                // A new installation has no history to migrate. The first
                // committed work will carry its own marker.
                return Ok(Vec::new());
            }
            for key in old {
                // No worker can retire a queue slot before load. For the
                // other queues a null cursor or settled record needs no marker.
                if prefix != "doc.forge.retry."
                    && self
                        .get(&key)
                        .await?
                        .is_none_or(|doc| doc.value.is_null() || doc.value["settled"] == true)
                {
                    continue;
                }
                let name = marker(&key);
                self.recover("index document", &key, || {
                    missed::create(hub, &name, Value::Bool(true))
                })
                .await?;
            }
            self.recover("finish index", &flag, || {
                missed::create(hub, &flag, Value::Bool(true))
            })
            .await?;
        }
        let saved = self.list(&marker(prefix)).await?;
        Ok(saved
            .into_iter()
            .filter_map(|name| {
                name.strip_prefix("doc.forge.owed.")
                    .map(|suffix| format!("doc.forge.{suffix}"))
            })
            .collect())
    }
}

fn marker(key: &str) -> String {
    format!("doc.forge.owed.{}", key.trim_start_matches("doc.forge."))
}

/// Refresh the revision before committing. An older worker clearing its own
/// marker cannot remove this one.
pub(super) async fn mark(hub: &dyn Hub, key: &str) -> Result<(), HubError> {
    let name = marker(key);
    loop {
        let written = match hub.doc_get(&name).await? {
            Some(doc) => hub.doc_update(&name, Value::Bool(true), doc.revision).await,
            None => hub.doc_create(&name, Value::Bool(true)).await,
        };
        match written {
            Ok(_) => return Ok(()),
            Err(HubError::Conflict { .. }) => continue,
            Err(e) => return Err(e),
        }
    }
}

pub(super) async fn ticket(hub: &dyn Hub, key: &str) -> Result<Option<Revision>, HubError> {
    Ok(hub.doc_get(&marker(key)).await?.map(|doc| doc.revision))
}

pub(super) async fn clear(hub: &dyn Hub, key: &str, revision: Option<Revision>) {
    if let Some(revision) = revision
        && let Err(error) = hub.doc_delete(&marker(key), revision).await
        && !matches!(error, HubError::Conflict { .. })
    {
        tracing::warn!(key=%redact(key),error=%redact(&error.to_string()),"work marker remains until recovery");
    }
}
