//! A hub that keeps what is written to itself: `thread import --dry-run` runs the import
//! ([`crate::import::take`]) over it, so it says of each row what the import would.

use std::{
    collections::{BTreeMap, BTreeSet},
    sync::{Arc, Mutex, MutexGuard, PoisonError},
};

use async_trait::async_trait;
use hgl_ai_kit::{
    Answer, Clock, Deliveries, Doc, Draft, Hub, HubError, Message, Place, Revision, Revisions,
    Seat, SendReceipt, Time, hub::Result,
};
use serde_json::Value;

/// It reads `hub`, and the documents written here over it. It sends and writes nothing there.
pub struct Dry<'a> {
    hub: &'a dyn Hub,
    written: Mutex<BTreeMap<String, Doc>>,
}

fn none<T>() -> Result<T> {
    Err(HubError::Invalid("a dry run only reads documents".into()))
}

impl<'a> Dry<'a> {
    pub fn new(hub: &'a dyn Hub) -> Self {
        Self {
            hub,
            written: Mutex::default(),
        }
    }

    fn written(&self) -> MutexGuard<'_, BTreeMap<String, Doc>> {
        self.written.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Keep `value` where the document is at `expected`; zero: where there is none.
    async fn write(&self, name: &str, value: Value, expected: Revision) -> Result<Revision> {
        let there = self.doc_get(name).await?;
        if there.map_or(Revision(0), |d| d.revision) != expected {
            return Err(HubError::Conflict {
                key: name.into(),
                expected: expected.0,
            });
        }
        let doc = Doc {
            name: name.into(),
            value,
            revision: Revision(expected.0 + 1),
            created: self.clock().now(),
        };
        let revision = doc.revision;
        self.written().insert(name.into(), doc);
        Ok(revision)
    }
}

#[async_trait]
impl Hub for Dry<'_> {
    fn identity(&self) -> &str {
        self.hub.identity()
    }

    fn host(&self) -> Option<&str> {
        self.hub.host()
    }

    fn clock(&self) -> Arc<dyn Clock> {
        self.hub.clock()
    }

    async fn publish(&self, _: Draft) -> Result<SendReceipt> {
        none()
    }

    async fn send_note(&self, _: &str, _: Draft) -> Result<SendReceipt> {
        none()
    }

    async fn send_note_to(&self, _: &Seat, _: Draft) -> Result<SendReceipt> {
        none()
    }

    async fn request(&self, _: Draft, _: Time) -> Result<Answer> {
        none()
    }

    async fn requests(&self, _: &str) -> Result<Deliveries> {
        none()
    }

    async fn pass(&self, _: &Message, _: &str) -> Result<SendReceipt> {
        none()
    }

    async fn answer(&self, _: &Message, _: Value) -> Result<()> {
        none()
    }

    async fn consume(&self, _: &str, _: &[String]) -> Result<Deliveries> {
        none()
    }

    async fn fetch(&self, _: &str) -> Result<Option<Message>> {
        none()
    }

    async fn settled(&self, _: &str, _: &str, _: &Place) -> Result<bool> {
        none()
    }

    async fn doc_get(&self, name: &str) -> Result<Option<Doc>> {
        let here = self.written().get(name).cloned();
        match here {
            Some(doc) => Ok(Some(doc)),
            None => self.hub.doc_get(name).await,
        }
    }

    async fn doc_get_at(&self, _: &str, _: Revision) -> Result<Option<Doc>> {
        none()
    }

    async fn doc_create(&self, name: &str, value: Value) -> Result<Revision> {
        self.write(name, value, Revision(0)).await
    }

    async fn doc_update(&self, name: &str, value: Value, revision: Revision) -> Result<Revision> {
        self.write(name, value, revision).await
    }

    async fn doc_watch(&self, _: &str) -> Result<Revisions> {
        none()
    }

    async fn doc_keys(&self, prefix: &str) -> Result<Vec<String>> {
        let mut names: BTreeSet<_> = self.hub.doc_keys(prefix).await?.into_iter().collect();
        let here = self.written();
        names.extend(here.keys().filter(|n| n.starts_with(prefix)).cloned());
        Ok(names.into_iter().collect())
    }
}
