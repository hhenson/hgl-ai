//! A held copy of the documents under one prefix ([`Hub::doc_hold`](super::Hub::doc_hold)).

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use async_trait::async_trait;

use super::{Doc, HubError, Result};

/// The documents of a [`Held`] by name, as one [`Held::newest`] found them. Where one is the
/// same [`Arc`] as in the answer before, it was not written since. One that was not written
/// is a new one where the set had to be read whole.
pub type HeldDocs = Arc<BTreeMap<String, Arc<Doc>>>;

/// A copy in memory of the documents under one prefix. It is read through
/// [`Self::newest`] only: there is no call that gives it without asking the hub.
pub struct Held(tokio::sync::Mutex<(Box<dyn Source>, HeldCopy)>);

/// Live document names under one prefix, read through [`Self::newest`] only.
pub struct HeldKeys(Held);

impl HeldKeys {
    pub(super) fn new(source: impl Source + 'static) -> Self {
        Self(Held::new(source))
    }

    /// All changes through call start, possibly including later writes. Errors and
    /// cancelled reads give no snapshot. Later calls leave earlier snapshots intact.
    pub async fn newest(&self) -> Result<Arc<BTreeSet<String>>> {
        self.0.snapshot(|copy| Ok(copy.keys.clone())).await
    }
}

impl Held {
    pub(super) fn new(source: impl Source + 'static) -> Self {
        Self(tokio::sync::Mutex::new((
            Box::new(source),
            HeldCopy::default(),
        )))
    }

    /// The documents, with everything that the hub held under the prefix when this was
    /// called, and perhaps what was written since. An error gives no documents: the next
    /// call goes on from what the copy has. So does one after a call that was dropped.
    pub async fn newest(&self) -> Result<HeldDocs> {
        self.snapshot(HeldCopy::whole).await
    }

    /// Keep the lock through selection so another refresh cannot change the answer.
    async fn snapshot<T>(&self, select: impl FnOnce(&HeldCopy) -> Result<T>) -> Result<T> {
        let mut held = self.0.lock().await;
        let (source, copy) = &mut *held;
        source.catch_up(copy).await?;
        select(copy)
    }
}

/// Where a hub's copies come from.
#[async_trait]
pub(super) trait Source: Send {
    /// Bring `copy` to all that the hub holds at some moment after the call.
    async fn catch_up(&mut self, copy: &mut HeldCopy) -> Result<()>;
}

/// What a source has brought.
#[derive(Default)]
pub(super) struct HeldCopy {
    keys: Arc<BTreeSet<String>>,
    docs: HeldDocs,
    /// Why a document that the hub holds cannot be read, by its name.
    unread: BTreeMap<String, HubError>,
}

impl HeldCopy {
    pub(super) fn set_key(&mut self, name: &str, live: bool) {
        if self.keys.contains(name) != live {
            let keys = Arc::make_mut(&mut self.keys);
            if live {
                keys.insert(name.to_owned());
            } else {
                keys.remove(name);
            }
        }
    }

    /// The document `name` is now `doc`, an error where it cannot be read, or gone.
    pub(super) fn set(&mut self, name: &str, doc: Result<Option<Doc>>) {
        self.unread.remove(name);
        let docs = Arc::make_mut(&mut self.docs);
        match doc {
            Ok(Some(doc)) => drop(docs.insert(name.to_owned(), Arc::new(doc))),
            Ok(None) => drop(docs.remove(name)),
            Err(e) => {
                docs.remove(name);
                self.unread.insert(name.to_owned(), e);
            }
        }
    }

    /// The documents, or why one of them is missing.
    fn whole(&self) -> Result<HeldDocs> {
        match self.unread.values().next() {
            Some(e) => Err(e.clone()),
            None => Ok(self.docs.clone()),
        }
    }
}
