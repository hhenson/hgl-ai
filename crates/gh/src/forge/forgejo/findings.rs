//! The Forgejo provider's finding records (FORGE-5): one hub record per review thread,
//! keyed by the thread's first comment. A record is opened when the provider first sees
//! the thread and closed only by [`crate::forge::ForgeWrite::resolve_thread`]. No caller
//! reads them: callers see only [`crate::forge::ReviewThread::resolved`].
//!
//! Forgejo's API cannot be shown to read or set a conversation's resolution (§12.11), so
//! the forge's own `resolver` field is never trusted.

use std::hash::{BuildHasher, Hasher};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use super::transport::Boxed;
use crate::{Error, Result};

/// One thread's record.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FindingRecord {
    /// The forge's API base, the repository (`owner/repo`), the pull request and the
    /// thread's first comment: the record's identity, checked on every read.
    pub forge: String,
    pub repo: String,
    pub pr: u64,
    pub thread: u64,
    /// A secret the provider mixes into the marker of each reply it posts on the thread, so a
    /// retry finds its own reply. Known only to the hub's record, so no forge user can plant
    /// a marker.
    pub marker: String,
    /// How many replies have claimed the thread before posting: a revision-checked step, so
    /// of two identical replies that start together only one posts.
    #[serde(default)]
    pub claims: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resolved: Option<Resolved>,
}

/// How a thread was resolved.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Resolved {
    /// The pull request head it was resolved at.
    pub head: String,
}

/// The thread a record belongs to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ThreadKey {
    pub forge: String,
    pub repo: String,
    pub pr: u64,
    pub thread: u64,
}

impl ThreadKey {
    /// The hub key (`KV_STATE`, granted by its own access row): the prefix and a digest of the identity (keys are at most 64 bytes;
    /// names are not).
    pub fn key(&self) -> String {
        let mut h = Sha256::new();
        h.update(format!(
            "{}\n{}\n{}\n{}",
            self.forge,
            self.repo.to_ascii_lowercase(),
            self.pr,
            self.thread
        ));
        let digest = hex::encode(h.finalize());
        format!("{}.{}", hgl_ai_proto::KEY_FORGE_FINDINGS, &digest[..40])
    }

    /// A new open record for this thread.
    pub fn open(&self) -> FindingRecord {
        let s = std::collections::hash_map::RandomState::new();
        let mut a = s.build_hasher();
        a.write(self.key().as_bytes());
        let mut b = std::collections::hash_map::RandomState::new().build_hasher();
        b.write_u64(a.finish());
        FindingRecord {
            forge: self.forge.clone(),
            repo: self.repo.to_ascii_lowercase(),
            pr: self.pr,
            thread: self.thread,
            marker: format!("{:016x}{:016x}", a.finish(), b.finish()),
            claims: 0,
            resolved: None,
        }
    }

    fn matches(&self, r: &FindingRecord) -> bool {
        r.forge == self.forge
            && r.repo == self.repo.to_ascii_lowercase()
            && r.pr == self.pr
            && r.thread == self.thread
            && r.marker.len() == 32
            && r.marker.bytes().all(|b| b.is_ascii_hexdigit())
    }
}

/// The marker line of reply `body` on the thread `record` keeps: the same for a retry of the
/// same reply, unknowable without the record.
pub fn reply_marker(record: &FindingRecord, body: &str) -> String {
    let mut h = Sha256::new();
    h.update(format!("{}\n{body}", record.marker));
    format!("<!-- hgl-ai reply {} -->", &hex::encode(h.finalize())[..32])
}

/// Where the records are kept: the hub's state bucket, or memory in tests.
pub trait FindingStore: Send + Sync {
    /// The value and revision at `key`, if any.
    fn get<'a>(&'a self, key: &'a str) -> Boxed<'a, Result<Option<(String, u64)>>>;
    /// Create `key`; `Ok(false)` when it already exists.
    fn create<'a>(&'a self, key: &'a str, value: &'a str) -> Boxed<'a, Result<bool>>;
    /// Replace `key` if still at `revision`: its new revision, or `None` when another writer
    /// got there first.
    fn update<'a>(
        &'a self,
        key: &'a str,
        value: &'a str,
        revision: u64,
    ) -> Boxed<'a, Result<Option<u64>>>;
}

impl FindingStore for hgl_ai_bus::Bus {
    fn get<'a>(&'a self, key: &'a str) -> Boxed<'a, Result<Option<(String, u64)>>> {
        Box::pin(async move { Ok(self.state_get(key).await?.map(|e| (e.value, e.revision))) })
    }

    fn create<'a>(&'a self, key: &'a str, value: &'a str) -> Boxed<'a, Result<bool>> {
        Box::pin(async move {
            match self.state_create(key, value).await {
                Ok(_) => Ok(true),
                Err(hgl_ai_bus::BusError::Conflict { .. }) => Ok(false),
                Err(e) => Err(e.into()),
            }
        })
    }

    fn update<'a>(
        &'a self,
        key: &'a str,
        value: &'a str,
        revision: u64,
    ) -> Boxed<'a, Result<Option<u64>>> {
        Box::pin(async move {
            match self.state_update(key, value, revision).await {
                Ok(rev) => Ok(Some(rev)),
                Err(hgl_ai_bus::BusError::Conflict { .. }) => Ok(None),
                Err(e) => Err(e.into()),
            }
        })
    }
}

fn bad(msg: &str) -> Error {
    Error::Response {
        what: "finding record".into(),
        msg: msg.into(),
    }
}

/// The thread's record and its revision, opening it if this is the first time it is seen.
/// A record that is not this thread's is an error, never a resolution.
pub async fn ensure_open(
    store: &dyn FindingStore,
    thread: &ThreadKey,
) -> Result<(FindingRecord, u64)> {
    let key = thread.key();
    for _ in 0..3 {
        if let Some(found) = read(store, thread).await? {
            return Ok(found);
        }
        let open = thread.open();
        let value = serde_json::to_string(&open).map_err(|_| bad("cannot encode"))?;
        store.create(&key, &value).await?;
    }
    Err(bad("the record could not be opened"))
}

/// The thread's record and revision, if it exists.
pub async fn read(
    store: &dyn FindingStore,
    thread: &ThreadKey,
) -> Result<Option<(FindingRecord, u64)>> {
    let Some((value, revision)) = store.get(&thread.key()).await? else {
        return Ok(None);
    };
    let record: FindingRecord =
        serde_json::from_str(&value).map_err(|_| bad("unreadable record"))?;
    if !thread.matches(&record) {
        return Err(bad("the record at this key is another thread's"));
    }
    if let Some(r) = &record.resolved
        && hgl_ai_proto::check_head(&r.head).is_err()
    {
        return Err(bad("unreadable resolution"));
    }
    Ok(Some((record, revision)))
}

/// Write `record` over the one at `revision`: the new revision, or `None` when another
/// writer changed it first.
pub async fn replace(
    store: &dyn FindingStore,
    thread: &ThreadKey,
    record: &FindingRecord,
    revision: u64,
) -> Result<Option<u64>> {
    let value = serde_json::to_string(record).map_err(|_| bad("cannot encode"))?;
    store.update(&thread.key(), &value, revision).await
}

/// An in-memory store for scripted tests.
#[cfg(test)]
pub(crate) mod memory {
    use std::collections::BTreeMap;
    use std::sync::Mutex;

    use super::{Boxed, FindingStore};
    use crate::Result;

    #[derive(Default)]
    pub(crate) struct Memory {
        pub(crate) entries: Mutex<BTreeMap<String, (String, u64)>>,
        next: Mutex<u64>,
    }

    impl Memory {
        fn bump(&self) -> u64 {
            let mut n = self.next.lock().unwrap();
            *n += 1;
            *n
        }
    }

    impl FindingStore for Memory {
        fn get<'a>(&'a self, key: &'a str) -> Boxed<'a, Result<Option<(String, u64)>>> {
            Box::pin(async move { Ok(self.entries.lock().unwrap().get(key).cloned()) })
        }

        fn create<'a>(&'a self, key: &'a str, value: &'a str) -> Boxed<'a, Result<bool>> {
            Box::pin(async move {
                let rev = self.bump();
                let mut e = self.entries.lock().unwrap();
                if e.contains_key(key) {
                    return Ok(false);
                }
                e.insert(key.to_owned(), (value.to_owned(), rev));
                Ok(true)
            })
        }

        fn update<'a>(
            &'a self,
            key: &'a str,
            value: &'a str,
            revision: u64,
        ) -> Boxed<'a, Result<Option<u64>>> {
            Box::pin(async move {
                let rev = self.bump();
                let mut e = self.entries.lock().unwrap();
                match e.get(key) {
                    Some((_, r)) if *r == revision => {
                        e.insert(key.to_owned(), (value.to_owned(), rev));
                        Ok(Some(rev))
                    }
                    _ => Ok(None),
                }
            })
        }
    }
}
