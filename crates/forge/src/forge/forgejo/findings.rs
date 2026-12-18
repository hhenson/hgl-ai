//! The Forgejo provider's finding records (FORGE-5): one hub record per review thread,
//! keyed by the thread's first comment. A record is opened when the provider first sees
//! the thread and closed only by [`crate::forge::ForgeWrite::resolve_review_thread`]. No
//! caller reads them: callers see only [`crate::forge::ReviewThread::resolved`].
//!
//! A closure covers the comments the thread held when it was made: a later comment in the
//! conversation opens it again. A reply in flight is the record's `pending` entry: one owner,
//! its head and its reply's digest, reconciled by its marker before any other reply posts.
//!
//! Forgejo's API cannot be shown to read or set a conversation's resolution (§12.11), so
//! the forge's own `resolver` field is never trusted. Records are written by the hub roles
//! that resolve threads (the controller, the lander, the coordinator); a reader whose role
//! may not write one reads a thread without a record as open.

use std::hash::{BuildHasher, Hasher};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::forge::http::Boxed;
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
    /// The reply in flight, if one is: whose it is, at which head, and which reply.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pending: Option<Pending>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resolved: Option<Resolved>,
    /// Unique to one verified publication. It identifies our CAS after a
    /// lost answer and pins its effect to `resolved.head`. Older closures
    /// without this field retain their historical coverage.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub publication: Option<Publication>,
    /// The comments this provider posted on the thread (its replies, newest last): they
    /// neither open a resolved thread again nor count as a later question.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub replies: Vec<u64>,
    /// A closure written and not yet confirmed (the head is read again after the write):
    /// the thread reads open until it is confirmed into `resolved`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub closing: Option<Resolved>,
}

/// A reply that has been claimed and whose outcome may not be known yet.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Pending {
    /// The attempt that may post it (random, per attempt).
    pub owner: String,
    /// The pull request head the reply is made at.
    pub head: String,
    /// The reply's digest ([`reply_digest`]).
    pub reply: String,
    /// When it was claimed (unix seconds, by the claimer's clock). A claim older than
    /// [`CLAIM_TTL`] whose reply is not on the thread was abandoned before its post.
    #[serde(default)]
    pub at: i64,
    /// The forge login the reply is posted as (hgl-ai#1017): only its comment can be the
    /// claim's reply. An older claim without it is matched to this provider's login.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub login: Option<String>,
    /// The digest of the exact text posted, marker included (hgl-ai#1017): the claim's
    /// reply is the comment with this text, whatever is edited around it. An older claim
    /// without it is matched by re-deriving `reply` from the conversation before it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Publication {
    pub attempt: String,
    /// Digest of the conversation through the last covered comment.
    pub version: String,
    /// The provider's bare resolution operation has no disposition.
    pub disposition: Option<Disposition>,
    /// Preserve the question's opener if a push invalidates this disposition.
    pub opened_after: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Disposition {
    pub id: u64,
    pub digest: String,
}

/// Opaque read returned to the caller. A reply adds its evidence without
/// changing the conversation or publication that authorized the operation.
#[derive(Clone, Serialize, Deserialize)]
pub(super) struct Read {
    pub version: String,
    /// Publication attempt and whether its disposition was intact at this read.
    pub publication: Option<(String, bool)>,
    /// Confirmed reply and the hub revision recording its settlement.
    pub receipt: Option<(Disposition, u64)>,
}

impl Read {
    pub fn encode(&self) -> Result<String> {
        serde_json::to_string(self).map_err(|_| bad("cannot encode conversation version"))
    }

    pub fn decode(value: &str) -> Result<Self> {
        serde_json::from_str(value).map_err(|_| crate::invalid("not a version this provider read"))
    }
}

/// How long a reply claim is held. The owner posts only while its claim is younger than half
/// of it, and a post is bounded by the transport's time limit, so a claim this old has no
/// post in flight: nobody else may take a claim over before.
pub const CLAIM_TTL: i64 = 300;

/// How a thread was resolved.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Resolved {
    /// The pull request head it was resolved at.
    pub head: String,
    /// The newest comment of the conversation the resolution covers.
    pub covered: u64,
}

/// Reserve space for the rest of the record and 21 bytes per JSON u64.
/// Refuse a new claim before posting if we cannot remember its ID. Evicting
/// an ID would turn our own reply into an unreviewed question.
pub(super) const MAX_REPLIES: usize = (hgl_ai_bus::MAX_VALUE_BYTES - 16 * 1024) / 21;

/// The same boundary decides both who can resolve the outstanding comments
/// and what a fresh publication must remember about them.
pub(super) enum Coverage {
    Resolved,
    Open { after: Option<u64> },
}

impl FindingRecord {
    /// Remember that comment `id` is this provider's own reply.
    pub fn add_reply(&mut self, id: u64) {
        if !self.replies.contains(&id) {
            self.replies.push(id);
        }
    }

    /// Conversation coverage alone. A new publication must also match the head.
    pub fn covers(&self, newest: u64) -> bool {
        self.resolved.as_ref().is_some_and(|r| newest <= r.covered)
    }

    /// Legacy closures apply across heads. A push invalidates a head-bound
    /// closure even when a newer comment has also arrived.
    pub(super) fn coverage_at(
        &self,
        newest: u64,
        head: Option<&str>,
        conversation: &super::Conversation,
        own: &std::collections::BTreeSet<u64>,
    ) -> Coverage {
        let Some(last) = &self.resolved else {
            return Coverage::Open { after: None };
        };
        if let Some(p) = &self.publication {
            // An edit can predate the most recent opener boundary. Include
            // all outstanding authors when the covered prefix changed.
            if conversation.version(own, last.covered) != p.version {
                return Coverage::Open { after: Some(0) };
            }
            if !head.is_some_and(|h| last.head.eq_ignore_ascii_case(h))
                || !conversation.has_disposition(p.disposition.as_ref())
            {
                return Coverage::Open {
                    after: Some(p.opened_after.unwrap_or(0)),
                };
            }
        }
        if self.covers(newest) {
            Coverage::Resolved
        } else {
            Coverage::Open {
                after: Some(last.covered),
            }
        }
    }
}

/// The thread a record belongs to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ThreadKey {
    pub forge: String,
    pub repo: String,
    pub pr: u64,
    pub thread: u64,
}

/// 32 random hex digits.
pub fn nonce() -> String {
    let a = std::collections::hash_map::RandomState::new()
        .build_hasher()
        .finish();
    let mut b = std::collections::hash_map::RandomState::new().build_hasher();
    b.write_u64(a);
    format!("{a:016x}{:016x}", b.finish())
}

fn hex32(text: &str) -> String {
    let mut h = Sha256::new();
    h.update(text);
    hex::encode(h.finalize())[..32].to_owned()
}

fn is_hex32(s: &str) -> bool {
    s.len() == 32 && s.bytes().all(|b| b.is_ascii_hexdigit())
}

impl ThreadKey {
    /// The hub key (`KV_STATE`, granted by its own access row): the prefix and a digest of
    /// the identity (keys are at most 64 bytes; names are not).
    pub fn key(&self) -> String {
        let digest = hex32(&format!(
            "{}\n{}\n{}\n{}",
            self.forge,
            self.repo.to_ascii_lowercase(),
            self.pr,
            self.thread
        ));
        let more = hex32(&digest);
        format!(
            "{}.{}{}",
            hgl_ai_proto::KEY_FORGE_FINDINGS,
            digest,
            &more[..8]
        )
    }

    /// A new open record for this thread.
    pub fn open(&self) -> FindingRecord {
        FindingRecord {
            forge: self.forge.clone(),
            repo: self.repo.to_ascii_lowercase(),
            pr: self.pr,
            thread: self.thread,
            marker: nonce(),
            pending: None,
            resolved: None,
            publication: None,
            closing: None,
            replies: Vec::new(),
        }
    }

    fn matches(&self, r: &FindingRecord) -> bool {
        r.forge == self.forge
            && r.repo == self.repo.to_ascii_lowercase()
            && r.pr == self.pr
            && r.thread == self.thread
            && is_hex32(&r.marker)
    }
}

/// The digest that names a reply's text.
pub fn reply_digest(body: &str) -> String {
    hex32(body)
}

/// The marker line of the reply with digest `reply` at `head` on the thread `record` keeps:
/// the same for a retry of that reply, another for another head or text, and unknowable
/// without the record.
pub fn reply_marker(record: &FindingRecord, head: &str, reply: &str) -> String {
    let mark = hex32(&format!(
        "{}\n{}\n{reply}",
        record.marker,
        head.to_ascii_lowercase()
    ));
    format!("{REPLY_MARKER}{mark} -->")
}

/// How every reply marker begins.
pub const REPLY_MARKER: &str = "<!-- hgl-ai reply ";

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

/// The hub refused this role's write (its row grants a read only).
pub fn denied(e: &Error) -> bool {
    matches!(e, Error::Bus(hgl_ai_bus::BusError::Denied { .. }))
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

/// The thread's record when it is seen, opened if this role may write it; `None` when it
/// has none and this role may not open one (the thread then reads open).
pub async fn seen(store: &dyn FindingStore, thread: &ThreadKey) -> Result<Option<FindingRecord>> {
    match ensure_open(store, thread).await {
        Ok((record, _)) => Ok(Some(record)),
        Err(e) if denied(&e) => Ok(None),
        Err(e) => Err(e),
    }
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
    for r in [&record.resolved, &record.closing].into_iter().flatten() {
        if hgl_ai_proto::check_head(&r.head).is_err() {
            return Err(bad("unreadable resolution"));
        }
    }
    if record.publication.as_ref().is_some_and(|p| {
        !is_hex32(&p.attempt)
            || !is_hex32(&p.version)
            || record.resolved.is_none()
            || p.disposition
                .as_ref()
                .is_some_and(|d| !is_hex32(&d.digest) || !record.replies.contains(&d.id))
    }) {
        return Err(bad("unreadable resolution publication"));
    }
    if let Some(p) = &record.pending
        && (hgl_ai_proto::check_head(&p.head).is_err()
            || !is_hex32(&p.owner)
            || !is_hex32(&p.reply))
    {
        return Err(bad("unreadable pending reply"));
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
#[cfg(any(test, feature = "test-util"))]
pub mod memory {
    use std::collections::BTreeMap;
    use std::sync::Mutex;

    use super::{Boxed, FindingStore};
    use crate::Result;

    #[derive(Default)]
    pub struct Memory {
        pub entries: Mutex<BTreeMap<String, (String, u64)>>,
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
