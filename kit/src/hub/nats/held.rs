//! The held set of documents on NATS ([`Hub::doc_hold`](crate::hub::Hub::doc_hold)).
//!
//! What the hub holds is asked of the bucket and of new readers, whose counts the hub takes
//! from its store. The count of a reader that stands cannot say it: the server answers a
//! write before it tells the consumers of it (`stream.go`, `processJetStreamMsg`: the reply,
//! then `sigq`), so for a moment it misses a document whose writer knows that it is there. A
//! reader of some keys of a bucket has no right to a consumer's state either.
//!
//! Two states of a bucket that are the same prove nothing where an older copy of it can be
//! put back between them. So a state has its [`Life`] with it: in one life of a bucket its
//! sequences only grow and its messages only go, and two states that are the same are of a
//! bucket that stood still between them. That is the ground of every rule here.
//!
//! The copy goes on from the last message that it was given only where all of this holds,
//! and is else filled anew:
//! - a read stays in one life. Across connections a completed read must first
//!   prove continuity by finding its exact anchor in the same bucket;
//! - that message is still at its place, with its time, or a later message of its key came;
//!   retention only drops a revision after a later one of the same key;
//! - the hub counts as many keys under the prefix as the copy knows, so none was taken out
//!   with no marker; or it names each that the copy knows but for some whose last message was
//!   a marker, which a sweep takes out (`maintenance/sweep.rs`).
//!
//! A read is whole where the bucket stood still meanwhile and as many messages came as the
//! hub counted. Only then is the state kept, as the copy's own. Where the bucket is written
//! to, a later message has to show that none was lost. Such a read can resume
//! but cannot skip the next read on the strength of the bucket state alone.

use std::collections::HashSet;

use super::*;
use crate::hub::held::{HeldCopy, Source};

/// The sequence and the time of a message: no two buckets have the same at one place.
type At = (u64, time::OffsetDateTime);

/// A time in which no older copy of the bucket was put back: when the bucket was made, and
/// how often the connection was. A hub that puts one back gives it a new time. Files put back
/// in the store keep the time, but the one server that has them must stop for it.
type Life = (time::OffsetDateTime, u64);

/// A bucket as the hub has it: the same again where nothing was written to it or taken out.
#[derive(Debug, Clone, PartialEq)]
struct State {
    life: Life,
    first: u64,
    last: At,
    messages: u64,
    bytes: u64,
}

/// A message under the prefix: what became of the document `name`.
struct Given {
    at: At,
    name: String,
    change: Change,
}

enum Change {
    Key(bool),
    Document(Result<Option<Doc>>),
}

/// How a pull ended.
#[derive(Debug, Clone, Copy, PartialEq)]
enum End {
    /// It gave all that it may.
    Full,
    /// The hub had looked for one more, in its store, and had none.
    Reached,
    /// It gave nothing, which the hub answers from a count that can be behind; or the
    /// connection was made again meanwhile, and what was on its way is lost.
    Unknown,
}

/// What the copy asks of the hub. A trait so that how the copy recovers is tested without one.
#[async_trait]
trait Bucket: Send {
    async fn state(&mut self) -> Result<State>;
    /// Distinct subjects under the filter, including deletion markers.
    async fn count(&mut self) -> Result<u64>;
    /// A restore can exchange keys without changing the count.
    /// None if the pages could not be read at one sequence.
    async fn directory(&mut self) -> Result<Option<HashSet<String>>>;
    /// Make a new reader, of each message from a sequence on, or of the last of each key.
    /// How many it is to give, as the hub counted them in its store.
    async fn open(&mut self, from: Option<u64>) -> Result<u64>;
    /// Pull once from that reader.
    async fn pull(&mut self) -> Result<(Vec<Given>, End)>;
    /// The last message under the prefix, from the hub's store.
    async fn last(&mut self) -> Result<Option<At>>;
    /// What a read that could not end says: the caller asks again.
    fn unended(&self, why: &str) -> HubError;
}

/// A read proved by the tail can resume, but only a stable state can skip a read.
struct Completed {
    state: State,
    stable: bool,
}

/// A copy that follows its bucket.
struct Following<B> {
    bucket: B,
    /// The life of the bucket of which all in the copy was read.
    life: Option<Life>,
    completed: Option<Completed>,
    /// The last message given: all under the prefix before it was given too, or replaced.
    given: Option<At>,
    /// An initial fill found no subject. There is no anchor to follow yet.
    empty: bool,
    /// Files could have been restored. A replacement cannot prove continuity.
    verify_anchor: bool,
    /// The key of the last message given.
    last_key: String,
    /// Missing anchors and directory entries still owed a delivery, even
    /// when a pull fails and the next call resumes partway through replay.
    owed: HashSet<String>,
    /// Each key that was given and has a message still, a deletion's marker too.
    keys: HashSet<String>,
    /// Those of them whose last message was a marker.
    dead: HashSet<String>,
}

/// A held set of the documents of `unit` whose keys begin with `under`.
pub(super) fn source(
    conn: Arc<Conn>,
    unit: &str,
    under: &str,
    keys_only: bool,
) -> impl Source + 'static {
    let bucket = bucket(unit);
    Recovering::new(
        conn.recovery,
        conn.url.clone(),
        Kept {
            conn,
            keys_only,
            of: format!("doc.{unit}."),
            stream: format!("KV_{bucket}"),
            stem: format!("$KV.{bucket}."),
            filter: format!("$KV.{bucket}.{under}>"),
            reader: None,
        },
    )
}

// Resume from the verified anchor on a fresh consumer. Repeating a fetch
// on the same ephemeral consumer could skip a batch whose answer was lost.
struct Recovering<B> {
    recovery: Recovery,
    following: Following<Bounded<B>>,
}

impl<B: Bucket> Recovering<B> {
    fn new(recovery: Recovery, url: String, bucket: B) -> Self {
        Self {
            recovery,
            following: Following::new(Bounded {
                bucket,
                url,
                backoff: recovery.begin(),
                failed_pull: false,
                from: 0,
                read: 0,
            }),
        }
    }
}

#[async_trait]
impl<B: Bucket> Source for Recovering<B> {
    async fn catch_up(&mut self, copy: &mut HeldCopy) -> Result<()> {
        let following = &mut self.following;
        following.bucket.backoff = self.recovery.begin();
        following.bucket.read = 0;
        loop {
            following.bucket.failed_pull = false;
            match following.catch_up(copy).await {
                Err(e) if following.bucket.failed_pull => {
                    following
                        .bucket
                        .backoff
                        .wait("reading held documents", e)
                        .await?
                }
                result => return result,
            }
        }
    }
}

// After a failed pull, all work to resume it shares the remaining
// deadline. A successful metadata request cannot reset the pull budget, nor
// can a batch that only repeats what a reader before it gave.
struct Bounded<B> {
    bucket: B,
    url: String,
    backoff: Backoff,
    failed_pull: bool,
    /// Where the reader began: the anchor that it gives again, or 0 for a fill.
    from: u64,
    /// How many messages this read has given since its last fill began. A count,
    /// as under writes the same batch of a new fill ends at a later sequence.
    read: u64,
}

#[async_trait]
impl<B: Bucket> Bucket for Bounded<B> {
    async fn state(&mut self) -> Result<State> {
        self.backoff
            .attempt(&self.url, "reading held bucket state", self.bucket.state())
            .await
    }

    async fn count(&mut self) -> Result<u64> {
        self.backoff
            .attempt(&self.url, "counting held subjects", self.bucket.count())
            .await
    }

    async fn directory(&mut self) -> Result<Option<HashSet<String>>> {
        self.backoff
            .attempt(&self.url, "listing held subjects", self.bucket.directory())
            .await
    }

    async fn open(&mut self, from: Option<u64>) -> Result<u64> {
        let due = self
            .backoff
            .attempt(&self.url, "opening held documents", self.bucket.open(from))
            .await?;
        self.from = from.unwrap_or_default();
        if from.is_none() {
            self.read = 0;
        }
        Ok(due)
    }

    async fn pull(&mut self) -> Result<(Vec<Given>, End)> {
        let what = "reading held documents";
        let result = self
            .backoff
            .scan_attempt(&self.url, what, Some(self.read), self.bucket.pull())
            .await;
        self.failed_pull = result.is_err();
        if let Ok((given, _)) = &result {
            let new = given.iter().filter(|g| g.at.0 > self.from);
            self.read += new.count() as u64;
            self.backoff.progressed(what, self.read);
        }
        result
    }

    async fn last(&mut self) -> Result<Option<At>> {
        self.backoff
            .attempt(&self.url, "reading held tail", self.bucket.last())
            .await
    }

    fn unended(&self, why: &str) -> HubError {
        self.bucket.unended(why)
    }
}

impl<B: Bucket> Following<B> {
    fn new(bucket: B) -> Self {
        Self {
            bucket,
            life: None,
            completed: None,
            given: None,
            empty: false,
            verify_anchor: false,
            last_key: String::new(),
            owed: HashSet::new(),
            keys: HashSet::new(),
            dead: HashSet::new(),
        }
    }

    /// The next read fills the copy anew.
    fn forget(&mut self, copy: &mut HeldCopy) {
        *copy = HeldCopy::default();
        self.given = None;
        self.empty = false;
        self.verify_anchor = false;
        self.last_key.clear();
        self.owed.clear();
        self.keys.clear();
        self.dead.clear();
    }

    /// Into the copy as it comes: a read that ends early, or is dropped, is gone on with.
    fn take(&mut self, given: impl IntoIterator<Item = Given>, copy: &mut HeldCopy) {
        for g in given {
            match &g.change {
                Change::Key(false) | Change::Document(Ok(None)) => {
                    self.dead.insert(g.name.clone());
                }
                _ => drop(self.dead.remove(&g.name)),
            }
            match g.change {
                Change::Key(live) => copy.set_key(&g.name, live),
                Change::Document(doc) => copy.set(&g.name, doc),
            }
            self.given = Some(g.at);
            self.owed.remove(&g.name);
            self.last_key.clone_from(&g.name);
            self.keys.insert(g.name);
        }
    }

    /// Read on. `None` where the copy may lack something that the bucket held when this began,
    /// else whether the bucket is as `state` says, which is then the copy's own state. `state`
    /// was asked before the read, and is asked again after it.
    async fn read(&mut self, state: &mut State, copy: &mut HeldCopy) -> Result<Option<bool>> {
        let Some(anchor) = self.given else {
            // A filled empty prefix needs no reader after an unrelated write, even
            // when concurrent writes kept us from remembering a stable state.
            if self.empty && self.bucket.count().await? == 0 {
                return self.still(state, copy).await;
            }
            let counted = self.bucket.open(None).await?;
            self.empty = counted == 0;
            if self.empty {
                return self.still(state, copy).await;
            }
            let mut read = 0;
            while read < counted {
                let (given, end) = self.bucket.pull().await?;
                read += given.len() as u64;
                self.take(given, copy);
                if end != End::Full {
                    break;
                }
            }
            // One replaced before it was given ends such a read too, so the next goes on.
            return Ok(None);
        };
        // Count before following so the read includes each subject counted.
        let counted = self.bucket.count().await?;
        let knew = self.keys.len() as u64;
        let Some(all_due) = self.follow(anchor, copy).await? else {
            return Ok(None);
        };
        // With nothing written meanwhile the hub's count holds of the end. Else a later
        // message can stand in that count for one that was replaced, or lost on its way.
        let Some(still) = self.still(state, copy).await? else {
            return Ok(None);
        };
        let still = still && all_due;
        if !still && !(self.tail(copy).await? && self.still(state, copy).await?.is_some()) {
            return Ok(None);
        }
        // Only a complete read can show that a missing key never arrived.
        if !self.owed.is_empty() {
            self.forget(copy);
            return Ok(None);
        }
        if counted == self.keys.len() as u64 {
            return Ok(Some(still));
        }
        if self.only_markers_went(copy).await? {
            return Ok(Some(false));
        }
        // Fewer than it knew: one was taken out. One that is new may have come since the count.
        if counted < knew {
            self.forget(copy);
        }
        Ok(None)
    }

    /// Whether the hub has each key that the copy knows but for markers, and no other. A
    /// sweep takes old markers out all through a read, and no document goes with them.
    ///
    /// A name can be of a document made since the copy was read, and the copy have an older
    /// one of that name. So nothing may be written from before the last look for messages
    /// that the copy lacks until the names are there.
    async fn only_markers_went(&mut self, copy: &mut HeldCopy) -> Result<bool> {
        let before = self.bucket.state().await?;
        if self.life != Some(before.life) || !self.tail(copy).await? {
            return Ok(false);
        }
        let Some(names) = self.bucket.directory().await? else {
            return Ok(false);
        };
        let after = self.bucket.state().await?;
        if (after.life, after.last) != (before.life, before.last) {
            return Ok(false);
        }
        if !names.is_subset(&self.keys)
            || self.keys.difference(&names).any(|k| !self.dead.contains(k))
        {
            return Ok(false);
        }
        self.dead.retain(|k| names.contains(k));
        self.keys = names;
        Ok(true)
    }

    /// A file restore can bring a purged key back before an intact anchor.
    /// Require every additional name to arrive in replay or refill the copy.
    async fn can_resume(&mut self, state: &State) -> Result<bool> {
        let Some(done) = &self.completed else {
            return Ok(false);
        };
        let seen = &done.state;
        if self.given.is_none()
            || seen.life.0 != state.life.0
            || seen.last.0 > state.last.0
            || seen.first > state.first
        {
            return Ok(false);
        }
        if done.stable && seen.messages == seen.last.0.saturating_sub(seen.first) + 1 {
            return Ok(true);
        }
        // A moving directory cannot prove continuity. A fresh fill can
        // still finish under concurrent writes using the tail check.
        let Some(names) = self.bucket.directory().await? else {
            return Ok(false);
        };
        if !self.keys.is_subset(&names) {
            return Ok(false);
        }
        self.owed.extend(names.difference(&self.keys).cloned());
        Ok(true)
    }

    async fn ask(&mut self, copy: &mut HeldCopy) -> Result<State> {
        let state = self.bucket.state().await?;
        if self.life != Some(state.life) {
            if self.can_resume(&state).await? {
                self.verify_anchor = true;
            } else {
                self.forget(copy);
            }
            self.life = Some(state.life);
        }
        Ok(state)
    }

    /// Whether the bucket is still as `state`, which is asked again; `None` where it is in
    /// another life, so that what was read since is of neither.
    async fn still(&mut self, state: &mut State, copy: &mut HeldCopy) -> Result<Option<bool>> {
        let was = std::mem::replace(state, self.ask(copy).await?);
        Ok((was.life == state.life).then(|| was == *state))
    }

    /// Read what came after `anchor`, the last message given, to the end of the bucket.
    /// Whether it was as many as were due; `None` where the end was not reached.
    async fn follow(&mut self, anchor: At, copy: &mut HeldCopy) -> Result<Option<bool>> {
        let due = self.bucket.open(Some(anchor.0)).await?;
        let (mut read, mut beyond) = (0, 0);
        loop {
            let (given, end) = self.bucket.pull().await?;
            let mut given = given.into_iter();
            if read == 0 {
                match given.next() {
                    Some(first) if first.at == anchor => {
                        self.verify_anchor = false;
                        read = 1;
                    }
                    None if due > 0 => return Ok(None),
                    Some(first) if !self.verify_anchor && first.at.0 > anchor.0 => {
                        self.owed.insert(self.last_key.clone());
                        self.take([first], copy);
                        read = 1;
                    }
                    // No later message came, or the sequence was reused.
                    _ => {
                        self.forget(copy);
                        return Ok(None);
                    }
                }
            }
            read += given.len() as u64;
            self.take(given, copy);
            match end {
                End::Reached => return Ok(Some(read >= due)),
                End::Unknown => return Ok(None),
                End::Full if read < due => {}
                End::Full => beyond += 1,
            }
            if beyond > REOPENS {
                return Err(self.bucket.unended("it is written faster than it is read"));
            }
        }
    }

    /// Whether each delivery before the end that [`Self::follow`] reached has come. The last
    /// message in the store shows it where it is the last given. Else the same reader goes on
    /// to it: what it gives is numbered, and is an error where one before it did not come.
    async fn tail(&mut self, copy: &mut HeldCopy) -> Result<bool> {
        let last = self.bucket.last().await?;
        if last == self.given {
            return Ok(true);
        }
        let through = last.map_or(0, |(seq, _)| seq);
        if self.given.is_none_or(|(given, _)| through <= given) {
            return Ok(false);
        }
        loop {
            let (given, end) = self.bucket.pull().await?;
            let came = !given.is_empty();
            self.take(given, copy);
            if came && self.given.is_some_and(|(given, _)| given >= through) {
                return Ok(true);
            }
            if end != End::Full {
                return Ok(false);
            }
        }
    }
}

#[async_trait]
impl<B: Bucket> Source for Following<B> {
    async fn catch_up(&mut self, copy: &mut HeldCopy) -> Result<()> {
        let mut state = self.ask(copy).await?;
        // Taken: a read that does not end leaves a copy of no state that was seen.
        match self.completed.take() {
            Some(done) if done.stable && done.state == state => {
                self.completed = Some(done);
                return Ok(());
            }
            // Nothing was written, and yet it is another: something was taken out.
            Some(Completed {
                state: mut seen,
                stable: true,
            }) if seen.last == state.last => {
                seen.life.1 = state.life.1;
                if seen != state {
                    self.forget(copy);
                }
            }
            _ => {}
        }
        for _ in 0..=REOPENS {
            if let Some(still) = self.read(&mut state, copy).await? {
                // Only the state that the copy was shown to be of is a short cut.
                self.completed = Some(Completed {
                    state,
                    stable: still,
                });
                return Ok(());
            }
        }
        Err(self.bucket.unended("no read of it was whole"))
    }
}

/// The bucket on the hub.
struct Kept {
    keys_only: bool,
    conn: Arc<Conn>,
    /// `doc.<unit>.`, `KV_<bucket>`, `$KV.<bucket>.` and the filter under it.
    of: String,
    stream: String,
    stem: String,
    filter: String,
    /// The reader last made, and how many messages it gave.
    reader: Option<(PullConsumer, u64)>,
}

#[async_trait]
impl Bucket for Kept {
    async fn state(&mut self) -> Result<State> {
        for _ in 0..=REOPENS {
            let line = connects(&self.conn);
            let info = self.conn.stream_info(&self.stream).await?;
            // Else it is not known which connection the answer came on.
            if line == connects(&self.conn) {
                let state = info.state;
                return Ok(State {
                    life: (info.created, line),
                    first: state.first_sequence,
                    last: (state.last_sequence, state.last_timestamp),
                    messages: state.messages,
                    bytes: state.bytes,
                });
            }
        }
        Err(self.unended("the connection does not last"))
    }

    async fn count(&mut self) -> Result<u64> {
        use jetstream::response::Response;

        // The filtered total covers all pages. Ask beyond the names so even a page of
        // 100,000 long subjects need not fit on the wire. Leave room for offset + limit.
        #[derive(serde::Deserialize)]
        struct Count {
            total: u64,
        }
        let api = format!("STREAM.INFO.{}", self.stream);
        let subject = format!("{API_PREFIX}.{api}");
        let request = serde_json::json!({
            "subjects_filter": self.filter,
            "offset": i64::MAX / 2,
        });
        self.conn
            .retry(&subject, || async {
                let what = format!("counting {}", self.filter);
                let response: Response<Count> = self
                    .conn
                    .js
                    .request(api.clone(), &request)
                    .await
                    .map_err(|e| self.conn.failed(&what, e))?;
                match response {
                    Response::Ok(count) => Ok(count.total),
                    Response::Err { error } => Err(self.conn.failed(&what, error)),
                }
            })
            .await
    }

    async fn directory(&mut self) -> Result<Option<HashSet<String>>> {
        let Some(names) = self.conn.subject_names(&self.stream, &self.filter).await? else {
            return Ok(None);
        };
        Ok(names
            .into_iter()
            .map(|name| {
                name.strip_prefix(&self.stem)
                    .map(|key| format!("{}{key}", self.of))
            })
            .collect())
    }

    async fn open(&mut self, from: Option<u64>) -> Result<u64> {
        let config = pull::Config {
            deliver_policy: match from {
                None => DeliverPolicy::LastPerSubject,
                Some(start_sequence) => DeliverPolicy::ByStartSequence { start_sequence },
            },
            filter_subject: self.filter.clone(),
            headers_only: self.keys_only,
            ..Default::default()
        };
        let reader = self.conn.open(&self.stream, config).await?;
        let due = reader.cached_info().num_pending;
        self.reader = Some((reader, 0));
        Ok(due)
    }

    async fn pull(&mut self) -> Result<(Vec<Given>, End)> {
        let (reader, read) = self.reader.as_mut().expect("a reader was made");
        let (conn, stem) = (&self.conn, &self.stem);
        let name = &reader.cached_info().name;
        let subject = format!("{API_PREFIX}.CONSUMER.MSG.NEXT.{}.{name}", self.stream);
        let what = format!("reading {}", self.filter);
        let late = |_| conn.away(format!("{what}: no answer in {CONNECT_TIMEOUT:?}"));
        let began = connects(conn);
        let given = conn.guarded(&subject, async {
            let batch = reader.fetch().max_messages(READ_BATCH).messages();
            let mut batch = batch.await.map_err(|e| conn.failed(&what, e))?;
            let mut given = Vec::new();
            while let Some(m) = tokio::time::timeout(CONNECT_TIMEOUT, batch.next())
                .await
                .map_err(late)?
            {
                let m = m.map_err(|e| conn.failed(&what, e))?;
                let info = m.info().map_err(|e| HubError::Invalid(e.to_string()))?;
                *read += 1;
                if info.consumer_sequence != *read {
                    return Err(conn.away(format!("{what}: a message was lost")));
                }
                let at = (info.stream_sequence, info.published);
                let key = m.subject.as_str().strip_prefix(stem).unwrap_or_default();
                let name = format!("{}{key}", self.of);
                // Each marker is a deletion, as `doc_get` reads it.
                let live = is_put(m.headers.as_ref());
                let change = if self.keys_only {
                    Change::Key(live)
                } else {
                    let doc = live.then(|| doc_of(&name, &m.payload, at.0, at.1));
                    Change::Document(doc.transpose())
                };
                given.push(Given { at, name, change });
            }
            Ok(given)
        });
        let given = given.await?;
        let end = match given.len() {
            READ_BATCH => End::Full,
            1.. if began == connects(conn) => End::Reached,
            _ => End::Unknown,
        };
        Ok((given, end))
    }

    async fn last(&mut self) -> Result<Option<At>> {
        let (conn, filter) = (&self.conn, &self.filter);
        let subject = format!("{API_PREFIX}.DIRECT.GET.{}.{filter}", self.stream);
        let stream = conn.stream(&self.stream).await?;
        conn.retry(&subject, || async {
            match stream.direct_get_last_for_subject(filter).await {
                Ok(m) => Ok(Some((m.sequence, m.time))),
                Err(e) if e.kind() == jetstream::stream::DirectGetErrorKind::NotFound => Ok(None),
                Err(e) => Err(conn.failed(&format!("reading the last of {filter}"), e)),
            }
        })
        .await
    }

    fn unended(&self, why: &str) -> HubError {
        self.conn.away(format!("reading {}: {why}", self.filter))
    }
}

#[cfg(test)]
mod tests {
    use std::collections::{BTreeMap, VecDeque};

    use super::*;
    use crate::hub::{Held, HeldDocs};
    use serde_json::json;

    /// Messages of a pull, and revisions kept of a key.
    const BATCH: usize = 3;
    const KEPT: usize = 2;

    type Hook = Box<dyn FnOnce(&mut Stream) + Send>;

    /// A bucket of keys, whose messages are `None` for a marker.
    #[derive(Default)]
    struct Stream {
        messages: BTreeMap<u64, (i64, String, Option<Value>)>,
        last: (u64, i64),
        time: i64,
        /// When it was made, and how often the connection was.
        life: (i64, u64),
        /// What the reader is still to give, and where it then goes on.
        reader: (VecDeque<u64>, u64),
        /// What each call does first, in order.
        hooks: VecDeque<Hook>,
        /// Written at each pull.
        flood: bool,
        silent_on_pull: bool,
        /// Which pull of a reader gets no answer, for one reader after the other. The
        /// connection is then made again.
        silent: VecDeque<usize>,
        /// Write a key anew with each of those, so that a first batch ends further on.
        moves: bool,
        pulls: usize,
        moving_directory: bool,
        /// Done as the names are asked for.
        at_directory: Option<Hook>,
        /// The delivery of this place does not come, and the reader has missed one.
        lost: Option<u64>,
        missed: bool,
        calls: usize,
        deliveries: usize,
        opens: Vec<Option<u64>>,
    }

    type Older = (BTreeMap<u64, (i64, String, Option<Value>)>, (u64, i64));

    /// How an older copy is put back: by the hub, or as files while it is stopped.
    #[derive(Debug, Clone, Copy)]
    enum By {
        Hub,
        Files,
    }

    fn time(at: i64) -> time::OffsetDateTime {
        time::OffsetDateTime::from_unix_timestamp(at).unwrap()
    }

    impl Stream {
        fn put(&mut self, key: &str, value: Option<Value>) -> u64 {
            self.time += 1;
            self.last = (self.last.0 + 1, self.time);
            let kept = if value.is_none() { 0 } else { KEPT - 1 };
            let of = |(at, m): (&u64, &(i64, String, _))| (m.1 == key).then_some(*at);
            let had: Vec<u64> = self.messages.iter().filter_map(of).collect();
            for at in &had[..had.len().saturating_sub(kept)] {
                self.messages.remove(at);
            }
            let message = (self.time, key.to_owned(), value);
            self.messages.insert(self.last.0, message);
            self.last.0
        }

        /// A stream purge of the key, which leaves no marker.
        fn purge(&mut self, key: &str) {
            self.messages.retain(|_, m| m.1 != key);
        }

        fn older(&self) -> Older {
            (self.messages.clone(), self.last)
        }

        fn put_back(&mut self, older: Older, by: By) {
            (self.messages, self.last) = older;
            match by {
                By::Hub => self.life.0 += 1,
                By::Files => self.life.1 += 1,
            }
        }

        fn call(&mut self) {
            self.calls += 1;
            if let Some(hook) = self.hooks.pop_front() {
                hook(self);
            }
        }
    }

    #[derive(Clone, Default)]
    struct Fake(Arc<Mutex<Stream>>);

    impl Fake {
        fn on<T>(&self, f: impl FnOnce(&mut Stream) -> T) -> T {
            f(&mut self.0.lock().unwrap())
        }

        fn put(&self, key: &str, value: u64) -> u64 {
            self.on(|s| s.put(key, Some(json!(value))))
        }

        /// Run `hook` as call `n` after those with a hook begins. Of a `newest()` that reads
        /// on the state is 0, the count 1, the reader 2, the first pull 3 and the state 4.
        fn at(&self, n: usize, hook: impl FnOnce(&mut Stream) + Send + 'static) {
            self.on(|s| {
                s.hooks
                    .extend((0..n).map(|_| Box::new(|_: &mut _| ()) as Hook));
                s.hooks.push_back(Box::new(hook));
            });
        }

        fn held(&self) -> Held {
            Held::new(Following::new(self.clone()))
        }

        /// The calls of one `newest()`, and what it gives.
        async fn newest(&self, held: &Held) -> (usize, HeldDocs) {
            self.on(|s| {
                s.calls = 0;
                s.deliveries = 0;
            });
            let docs = held.newest().await.unwrap();
            (self.on(|s| s.calls), docs)
        }
    }

    #[async_trait]
    impl Bucket for Fake {
        async fn state(&mut self) -> Result<State> {
            if self.on(|s| s.silent_on_pull && s.missed) {
                return Recovery::read(None)
                    .run("fake", "stream info", std::future::pending)
                    .await;
            }
            Ok(self.on(|s| {
                s.call();
                State {
                    life: (time(s.life.0), s.life.1),
                    first: s.messages.keys().next().copied().unwrap_or_default(),
                    last: (s.last.0, time(s.last.1)),
                    messages: s.messages.len() as u64,
                    bytes: 0,
                }
            }))
        }

        async fn count(&mut self) -> Result<u64> {
            Ok(self.on(|s| {
                s.call();
                s.messages
                    .values()
                    .map(|m| &m.1)
                    .collect::<HashSet<_>>()
                    .len() as u64
            }))
        }

        async fn directory(&mut self) -> Result<Option<HashSet<String>>> {
            Ok(self.on(|s| {
                if let Some(hook) = s.at_directory.take() {
                    hook(s);
                }
                if s.moving_directory {
                    s.put("z", Some(json!(2)));
                    return None;
                }
                Some(s.messages.values().map(|m| m.1.clone()).collect())
            }))
        }

        async fn open(&mut self, from: Option<u64>) -> Result<u64> {
            Ok(self.on(|s| {
                s.call();
                s.opens.push(from);
                let mut last = BTreeMap::new();
                for (at, m) in &s.messages {
                    last.insert(m.1.clone(), *at);
                }
                let mut due: Vec<u64> = match from {
                    None => last.into_values().collect(),
                    Some(from) => s.messages.range(from..).map(|(at, _)| *at).collect(),
                };
                due.sort_unstable();
                let (list, next) = match from {
                    None => (due.iter().copied().collect(), s.last.0 + 1),
                    Some(from) => (VecDeque::new(), from),
                };
                s.reader = (list, next);
                s.missed = false;
                s.pulls = 0;
                due.len() as u64
            }))
        }

        async fn pull(&mut self) -> Result<(Vec<Given>, End)> {
            if self.on(|s| s.silent_on_pull) {
                self.on(|s| s.missed = true);
                tokio::time::advance(Duration::from_secs(5)).await;
                return Err(away("no pull reply"));
            }
            let silent = self.on(|s| {
                s.pulls += 1;
                let silent = s.silent.front() == Some(&s.pulls);
                if silent {
                    s.silent.pop_front();
                    s.life.1 += 1;
                    if s.moves {
                        let first = s.messages.values().next().unwrap().1.clone();
                        s.put(&first, Some(json!(1)));
                    }
                }
                silent
            });
            if silent {
                tokio::time::advance(Duration::from_secs(5)).await;
                return Err(away("no pull reply"));
            }
            self.on(|s| {
                s.call();
                if s.flood {
                    for n in 0..BATCH {
                        s.put(&format!("flood{n}"), Some(json!(0)));
                    }
                }
                let (mut given, mut end) = (Vec::new(), End::Full);
                while given.len() < BATCH {
                    let at = match s.reader.0.pop_front() {
                        // As the server: one replaced ends the pull.
                        Some(at) if !s.messages.contains_key(&at) => None,
                        Some(at) => Some(at),
                        None => s.messages.range(s.reader.1..).next().map(|(at, _)| *at),
                    };
                    let Some(at) = at else {
                        end = End::Reached;
                        break;
                    };
                    s.reader.1 = s.reader.1.max(at + 1);
                    let (written, name, value) = s.messages[&at].clone();
                    let bad = value == Some(json!("bad"));
                    let doc = value.map(|value| Doc {
                        name: name.clone(),
                        value,
                        revision: Revision(at),
                        created: hub_time(time(written)).unwrap(),
                    });
                    given.push(Given {
                        at: (at, time(written)),
                        name,
                        change: Change::Document(if bad { Err(self::bad()) } else { Ok(doc) }),
                    });
                }
                let mut got = Vec::new();
                for g in given {
                    if s.lost == Some(g.at.0) {
                        s.missed = true;
                    } else if s.missed {
                        return Err(away("a message was lost"));
                    } else {
                        got.push(g);
                    }
                }
                s.deliveries += got.len();
                Ok((got, end))
            })
        }

        async fn last(&mut self) -> Result<Option<At>> {
            Ok(self.on(|s| {
                s.call();
                let last = s.messages.iter().next_back();
                last.map(|(at, m)| (*at, time(m.0)))
            }))
        }

        fn unended(&self, why: &str) -> HubError {
            away(why)
        }
    }

    fn away(why: &str) -> HubError {
        HubError::Unreachable {
            url: "fake".into(),
            reason: why.into(),
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_silent_state_read_cannot_extend_a_failed_held_pull() {
        for keys_only in [false, true] {
            let fake = Fake::default();
            fake.put("a", 1);
            fake.on(|s| s.silent_on_pull = true);
            let mut policy = Recovery::read(None);
            policy.limit = Duration::from_secs(7);
            let source = Recovering::new(policy, "fake".into(), fake.clone());
            let start = tokio::time::Instant::now();
            let error = if keys_only {
                crate::HeldKeys::new(source).newest().await.unwrap_err()
            } else {
                Held::new(source).newest().await.unwrap_err()
            };
            assert!(
                matches!(error, HubError::Unreachable { reason, .. } if reason.contains("held bucket state"))
            );
            assert!(fake.on(|s| s.missed));
            assert_eq!(start.elapsed(), policy.limit);
        }
    }

    /// Each new connection fills the copy from its start. The batch that comes again is no
    /// progress, also where it ends further on, as a key before it was written anew.
    #[tokio::test(start_paused = true)]
    async fn a_batch_that_comes_again_cannot_extend_a_failed_held_pull() {
        for moves in [false, true] {
            let fake = Fake::default();
            for key in ["a", "b", "c", "d", "z"] {
                fake.put(key, 1);
            }
            // Far more than the limit has room for. Then the hub answers, and the read ends.
            fake.on(|s| (s.silent, s.moves) = (vec![2; 30].into(), moves));
            let mut policy = Recovery::read(None);
            policy.limit = Duration::from_secs(20);
            let held = Held::new(Recovering::new(policy, "fake".into(), fake.clone()));
            let start = tokio::time::Instant::now();
            let read = held.newest().await;
            assert!(
                matches!(read, Err(HubError::Unreachable { .. })),
                "{moves}: {read:?}"
            );
            assert_eq!(start.elapsed(), policy.limit, "{moves}");
        }
    }

    /// A batch further on than any before is progress: the next failure has the whole limit.
    #[tokio::test(start_paused = true)]
    async fn each_new_batch_of_a_held_read_renews_the_limit() {
        let fake = Fake::default();
        for n in 0..3 * BATCH as u64 {
            fake.put(&format!("k{n}"), n);
        }
        fake.on(|s| s.silent = [1, 2, 3].into());
        let mut policy = Recovery::read(None);
        policy.limit = Duration::from_secs(7);
        let held = Held::new(Recovering::new(policy, "fake".into(), fake.clone()));
        let start = tokio::time::Instant::now();
        assert_eq!(held.newest().await.unwrap().len(), 3 * BATCH);
        // Three times an answer that did not come in 5 s, and the first pause.
        assert_eq!(start.elapsed(), Duration::from_secs(18));
    }

    fn bad() -> HubError {
        HubError::Invalid("not JSON".into())
    }

    fn values(docs: &HeldDocs) -> Vec<(&str, u64)> {
        let row = |(name, doc): (&'static str, &Arc<Doc>)| (name, doc.value.as_u64().unwrap());
        let names = ["a", "b", "c", "d", "z"];
        let held = names.iter().filter_map(|n| Some((*n, docs.get(*n)?)));
        held.map(row).collect()
    }

    #[tokio::test(start_paused = true)]
    async fn reconnect_checks_the_anchor_and_refills_on_removal() {
        let fake = Fake::default();
        let held = fake.held();
        fake.put("a", 1);
        let anchor = fake.put("b", 2);
        let was = held.newest().await.unwrap();
        for next in [None, Some(3)] {
            fake.on(|s| {
                s.opens.clear();
                s.life.1 += 1;
            });
            if let Some(n) = next {
                fake.put("c", n);
            }
            let now = held.newest().await.unwrap();
            assert!(Arc::ptr_eq(&was["a"], &now["a"]));
            assert_eq!(now.contains_key("c"), next.is_some());
            assert_eq!(fake.on(|s| s.opens.clone()), [Some(anchor)]);
        }
        fake.on(|s| {
            s.opens.clear();
            s.life.1 += 1;
            s.purge("a");
        });
        assert_eq!(values(&held.newest().await.unwrap()), [("b", 2), ("c", 3)]);
        assert_eq!(fake.on(|s| s.opens[0]), None);
    }

    /// Nothing new is one question, something new five, and each reads only what is new.
    #[tokio::test]
    async fn a_copy_that_follows_asks_little() {
        let fake = Fake::default();
        let held = fake.held();
        assert!(fake.newest(&held).await.1.is_empty());
        for n in 1..=7 {
            fake.put(["a", "b", "c", "d"][n % 4], n as u64);
        }
        let (_, was) = fake.newest(&held).await;
        assert_eq!(values(&was), [("a", 4), ("b", 5), ("c", 6), ("d", 7)]);
        assert_eq!(fake.newest(&held).await.0, 1);
        fake.put("a", 8);
        let (calls, is) = fake.newest(&held).await;
        assert_eq!((calls, is["a"].value.as_u64()), (5, Some(8)));
        assert!(Arc::ptr_eq(&was["b"], &is["b"]));
        // A deletion marker can replace the last message too.
        fake.on(|s| s.put("a", None));
        let (calls, is) = fake.newest(&held).await;
        assert_eq!(calls, 5);
        assert_eq!(fake.on(|s| s.deliveries), 1);
        assert_eq!(values(&is), &values(&was)[1..]);
        assert!(Arc::ptr_eq(&was["b"], &is["b"]));
    }

    #[tokio::test]
    async fn a_last_message_that_rolled_off_is_gone_on_from() {
        for cut in [false, true] {
            let fake = Fake::default();
            let held = fake.held();
            for key in ["a", "b", "z"] {
                fake.put(key, 1);
            }
            let was = held.newest().await.unwrap();
            if cut {
                // The first batch advances past the anchor without a replacement.
                for n in 0..BATCH {
                    fake.put(&format!("next{n}"), 1);
                }
            }
            for n in 2..=8 {
                fake.put("z", n);
            }
            let last = fake.put("z", 9);
            if cut {
                fake.on(|s| s.lost = Some(last - 1));
                assert!(held.newest().await.is_err());
                fake.on(|s| s.lost = None);
            }
            let (calls, is) = fake.newest(&held).await;
            assert_eq!(values(&is), [("a", 1), ("b", 1), ("z", 9)], "{cut}");
            assert!(Arc::ptr_eq(&was["a"], &is["a"]), "{cut}");
            if !cut {
                assert_eq!(calls, 5);
                assert_eq!(fake.on(|s| s.deliveries), KEPT);
            }
        }
    }

    #[tokio::test]
    async fn a_last_message_that_nothing_replaced_is_no_ground() {
        for cut in [false, true] {
            let fake = Fake::default();
            let held = fake.held();
            fake.put("z", 1);
            fake.put("b", 1);
            fake.put("a", 1);
            let taken = fake.put("z", 2);
            let was = held.newest().await.unwrap();
            assert_eq!(values(&was), [("a", 1), ("b", 1), ("z", 2)]);
            fake.on(|s| s.messages.remove(&taken));
            fake.put("a", 2);
            if cut {
                fake.on(|s| s.flood = true);
                assert!(held.newest().await.is_err());
                fake.on(|s| s.flood = false);
            }
            let (calls, is) = fake.newest(&held).await;
            assert_eq!(values(&is), [("a", 2), ("b", 1), ("z", 1)], "{cut}");
            assert!(!Arc::ptr_eq(&was["b"], &is["b"]), "{cut}");
            assert!(calls > 5, "{cut}");
            assert!(fake.on(|s| s.deliveries) >= is.len(), "{cut}");
        }
    }

    /// A key purged with no marker goes, first or last of them, with nothing written since
    /// or with something, and one that could not be read too.
    #[tokio::test]
    async fn a_key_taken_out_with_no_marker_is_gone() {
        for gone in ["a", "b", "c"] {
            for (written, other) in [(false, "d"), (true, "d"), (true, "z")] {
                for bad in [false, true] {
                    let fake = Fake::default();
                    let held = fake.held();
                    for key in ["a", "b", "c", "z"] {
                        fake.put(key, 1);
                    }
                    held.newest().await.unwrap();
                    if bad {
                        fake.on(|s| s.put(gone, Some(json!("bad"))));
                        assert_eq!(held.newest().await, Err(self::bad()));
                    }
                    fake.on(|s| s.purge(gone));
                    if written {
                        fake.put(other, 2);
                    }
                    let mut want = vec![("a", 1), ("b", 1), ("c", 1), ("z", 1)];
                    if written {
                        want.retain(|w| w.0 != other);
                        want.push((other, 2));
                        want.sort_unstable();
                    }
                    want.retain(|w| w.0 != gone);
                    let docs = held.newest().await.unwrap();
                    assert_eq!(values(&docs), want, "{gone} {written} {other} {bad}");
                }
            }
        }
    }

    /// A sweep takes old markers out between the fill and each count after it: the read ends
    /// all the same, and is not begun anew. A document that goes so is still missed.
    #[tokio::test]
    async fn markers_swept_during_a_read_do_not_hold_it_up() {
        let fake = Fake::default();
        let held = fake.held();
        let keys = ["a", "b", "c", "e", "f", "g"];
        for key in keys {
            fake.put(key, 1);
            fake.on(|s| s.put(key, None));
        }
        fake.put("d", 1);
        fake.put("z", 1);
        // The fill is calls 0 to 4. Then one goes before each call.
        for (n, key) in keys.into_iter().enumerate() {
            fake.at(if n == 0 { 5 } else { 0 }, move |s| s.purge(key));
        }
        assert_eq!(values(&held.newest().await.unwrap()), [("d", 1), ("z", 1)]);
        let opens = fake.on(|s| std::mem::take(&mut s.opens));
        assert_eq!(opens.iter().filter(|o| o.is_none()).count(), 1, "{opens:?}");

        fake.on(|s| s.hooks.clear());
        fake.on(|s| s.put("m", None));
        held.newest().await.unwrap();
        fake.on(|s| {
            s.purge("m");
            s.purge("d");
        });
        fake.put("z", 2);
        assert_eq!(values(&held.newest().await.unwrap()), [("z", 2)]);
    }

    /// A document is deleted and its marker swept, and it is made again in the read, at
    /// each point of it: the copy does not give the one that was gone as the read began.
    #[tokio::test]
    async fn a_name_made_again_is_not_the_document_that_was_swept() {
        for n in 0..16 {
            let fake = Fake::default();
            let held = fake.held();
            fake.put("a", 1);
            fake.put("z", 1);
            held.newest().await.unwrap();
            fake.on(|s| {
                s.put("a", None);
                s.purge("a");
            });
            fake.put("z", 2);
            let again = |s: &mut Stream| {
                s.put("a", Some(json!(2)));
            };
            match n {
                0 => fake.on(|s| s.at_directory = Some(Box::new(again))),
                n => fake.at(n - 1, again),
            }
            let docs = held.newest().await.unwrap();
            let is = values(&docs);
            assert!(
                is == [("a", 2), ("z", 2)] || is == [("z", 2)],
                "{n}: {is:?}"
            );
            fake.on(|s| s.hooks.clear());
            let want = if fake.on(|s| s.messages.values().any(|m| m.1 == "a")) {
                vec![("a", 2), ("z", 2)]
            } else {
                vec![("z", 2)]
            };
            assert_eq!(values(&held.newest().await.unwrap()), want, "{n}");
        }
    }

    /// One revision taken out by hand, with nothing written since: the one before it counts.
    #[tokio::test]
    async fn a_revision_taken_out_gives_the_one_before() {
        let fake = Fake::default();
        let held = fake.held();
        fake.put("a", 1);
        let taken = fake.put("a", 2);
        fake.put("b", 1);
        assert_eq!(values(&held.newest().await.unwrap()), [("a", 2), ("b", 1)]);
        fake.on(|s| s.messages.remove(&taken));
        assert_eq!(values(&held.newest().await.unwrap()), [("a", 1), ("b", 1)]);
    }

    /// An older copy of the bucket put back, and written past what was read, to it or not
    /// that far.
    #[tokio::test]
    async fn an_older_copy_put_back_is_read_anew() {
        for (after, by) in [0, 1, 2]
            .into_iter()
            .flat_map(|n| [(n, By::Hub), (n, By::Files)])
        {
            let fake = Fake::default();
            let held = fake.held();
            fake.put("a", 1);
            let older = fake.on(|s| s.older());
            fake.put("b", 1);
            assert_eq!(values(&held.newest().await.unwrap()), [("a", 1), ("b", 1)]);
            fake.on(|s| s.put_back(older, by));
            let mut want = vec![("a", 1), ("c", 2), ("d", 2)];
            want.truncate(1 + after);
            for (key, value) in &want[1..] {
                fake.put(key, *value);
            }
            assert_eq!(values(&held.newest().await.unwrap()), want, "{by:?}");
        }
    }

    /// So too where the hub then counts as many keys as the copy knows, and has the last
    /// message that it was given: one key came back, and another was taken out.
    #[tokio::test]
    async fn a_key_that_came_back_does_not_stand_in_for_another() {
        for by in [By::Hub, By::Files] {
            let fake = Fake::default();
            let held = fake.held();
            for key in ["c", "a", "b", "z"] {
                fake.put(key, 1);
            }
            let older = fake.on(|s| s.older());
            fake.on(|s| s.purge("a"));
            assert_eq!(
                values(&held.newest().await.unwrap()),
                [("b", 1), ("c", 1), ("z", 1)]
            );
            fake.on(|s| s.put_back(older, by));
            fake.on(|s| s.purge("b"));
            fake.put("z", 2);
            let docs = held.newest().await.unwrap();
            assert_eq!(values(&docs), [("a", 1), ("c", 1), ("z", 2)], "{by:?}");
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_restored_key_before_the_anchor_is_due_even_after_an_interruption() {
        for interrupt in [false, true] {
            let fake = Fake::default();
            let held = fake.held();
            for key in ["c", "a", "b", "z"] {
                fake.put(key, 1);
            }
            let older = fake.on(|s| s.older());
            fake.on(|s| s.purge("a"));
            held.newest().await.unwrap();
            fake.on(|s| s.put_back(older, By::Files));
            fake.put("z", 2);
            if interrupt {
                // Accept a batch, then lose a delivery on the next pull.
                fake.put("c", 2);
                let lost = fake.put("c", 3);
                fake.put("d", 1);
                fake.on(|s| s.lost = Some(lost));
                assert!(matches!(
                    held.newest().await,
                    Err(HubError::Unreachable { .. })
                ));
                fake.on(|s| {
                    s.lost = None;
                    s.purge("b");
                });
                assert_eq!(
                    values(&held.newest().await.unwrap()),
                    [("a", 1), ("c", 3), ("d", 1), ("z", 2)]
                );
            } else {
                assert_eq!(
                    values(&held.newest().await.unwrap()),
                    [("a", 1), ("b", 1), ("c", 1), ("z", 2)]
                );
            }
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_moving_directory_falls_back_to_a_fresh_fill() {
        let fake = Fake::default();
        let held = fake.held();
        for key in ["c", "a", "z"] {
            fake.put(key, 1);
        }
        fake.on(|s| s.purge("a"));
        held.newest().await.unwrap();
        fake.on(|s| {
            s.opens.clear();
            s.life.1 += 1;
            s.moving_directory = true;
        });
        assert_eq!(values(&held.newest().await.unwrap()), [("c", 1), ("z", 2)]);
        assert_eq!(fake.on(|s| s.opens[0]), None);
    }

    /// The marker of a deletion is written as the read begins and is lost on its way, with
    /// nothing after it to show that: what the hub had of the document is not passed over.
    #[tokio::test]
    async fn a_lost_last_delivery_is_no_end() {
        let fake = Fake::default();
        let held = fake.held();
        fake.put("a", 1);
        fake.put("z", 1);
        held.newest().await.unwrap();
        fake.put("a", 2);
        let marker = fake.put("b", 3) + 1;
        fake.at(2, move |s| {
            assert_eq!(s.put("a", None), marker);
            s.lost = Some(marker);
        });
        // Come again with the next reader.
        fake.at(4, |s| s.lost = None);
        assert_eq!(values(&held.newest().await.unwrap()), [("b", 3), ("z", 1)]);

        // Lost each time, there is no answer rather than an old one.
        let lost = fake.on(|s| s.put("b", None));
        fake.on(|s| s.lost = Some(lost));
        let unended = held.newest().await;
        assert!(matches!(unended, Err(HubError::Unreachable { .. })));
        fake.on(|s| s.lost = None);
        assert_eq!(values(&held.newest().await.unwrap()), [("z", 1)]);
    }

    /// So too where later writes make up the number that the hub counted: here a new `z` for
    /// the revision of `a` that its deletion took before it was read.
    #[tokio::test]
    async fn a_later_write_does_not_stand_in_for_a_lost_delivery() {
        let fake = Fake::default();
        let held = fake.held();
        for key in ["a", "b", "c", "z"] {
            fake.put(key, 1);
        }
        held.newest().await.unwrap();
        for key in ["a", "b", "c"] {
            fake.put(key, 2);
        }
        fake.at(3, |s| {
            s.put("z", Some(json!(2)));
            s.lost = Some(s.put("a", None));
        });
        // Come again with the next reader.
        fake.at(3, |s| s.lost = None);
        let docs = held.newest().await.unwrap();
        assert_eq!(values(&docs), [("b", 2), ("c", 2), ("z", 2)]);
    }

    /// `newest()` until each hook has run, and then what it gives, twice.
    async fn after_the_hooks(fake: &Fake, held: &Held, want: &[(&str, u64)], case: &str) {
        // Put back as one of them goes on, that one may use up its tries.
        while fake.on(|s| !s.hooks.is_empty()) {
            let docs = held.newest().await;
            let unended = matches!(docs, Err(HubError::Unreachable { .. }));
            assert!(docs.is_ok() || unended, "{docs:?}");
        }
        for _ in 0..2 {
            assert_eq!(values(&held.newest().await.unwrap()), want, "{case}");
        }
    }

    /// A read that went past the state of the bucket, or was of less, is not taken for that
    /// state once an older copy with it is put back: between two calls, or before any call
    /// of the read, so also where the states before and after the read are the same.
    #[tokio::test]
    async fn a_state_that_was_not_read_is_no_short_cut() {
        for by in [By::Hub, By::Files] {
            for back in [None, Some(0), Some(1), Some(2), Some(3), Some(4), Some(5)] {
                for (keys, gone) in [(1, false), (1, true), (2, false), (2, true)] {
                    let fake = Fake::default();
                    let held = fake.held();
                    let want = [("a", 1), ("z", 1)];
                    let want = &want[..keys];
                    for (key, value) in want {
                        fake.put(key, *value);
                    }
                    let older = fake.on(|s| s.older());
                    let restore = move |s: &mut Stream| s.put_back(older, by);
                    fake.at(1, move |s| match gone {
                        true => s.purge("a"),
                        false => {
                            s.put("b", Some(json!(2)));
                        }
                    });
                    match back {
                        Some(back) => fake.at(back, restore),
                        None => {
                            held.newest().await.unwrap();
                            fake.on(restore);
                        }
                    }
                    let case = format!("{by:?} {back:?} {keys} {gone}");
                    after_the_hooks(&fake, &held, want, &case).await;
                }
            }
        }
    }

    /// So too the state asked at the end of a read that then went past it, with the older
    /// copy put back after it, or before any later call of it.
    #[tokio::test]
    async fn a_state_that_the_tail_went_past_is_no_short_cut() {
        for by in [By::Hub, By::Files] {
            for back in [None, Some(0), Some(1), Some(2)] {
                let fake = Fake::default();
                let held = fake.held();
                fake.put("a", 1);
                fake.put("b", 1);
                held.newest().await.unwrap();
                fake.put("a", 2);
                fake.at(4, |s| {
                    s.put("b", Some(json!(2)));
                });
                let older = Arc::new(Mutex::new(None));
                let keep = older.clone();
                fake.at(0, move |s| {
                    *keep.lock().unwrap() = Some(s.older());
                    s.put("b", Some(json!(3)));
                });
                let restore = move |s: &mut Stream| {
                    let older = older.lock().unwrap().take().unwrap();
                    s.put_back(older, by);
                };
                match back {
                    Some(back) => fake.at(back, restore),
                    None => {
                        let docs = held.newest().await.unwrap();
                        assert_eq!(values(&docs), [("a", 2), ("b", 3)]);
                        fake.on(restore);
                    }
                }
                let case = format!("{by:?} {back:?}");
                after_the_hooks(&fake, &held, &[("a", 2), ("b", 2)], &case).await;
            }
        }
    }

    /// A key taken out by hand after the keys were counted is in that answer still. The state
    /// that lacks it is not the copy's own, so it is gone from the next.
    #[tokio::test]
    async fn a_state_that_lacks_a_key_of_the_copy_is_no_short_cut() {
        for n in [2, 3, 4] {
            let fake = Fake::default();
            let held = fake.held();
            fake.put("a", 1);
            fake.put("z", 1);
            held.newest().await.unwrap();
            fake.put("z", 2);
            fake.at(n, |s| s.purge("a"));
            assert_eq!(values(&held.newest().await.unwrap()), [("a", 1), ("z", 2)]);
            assert_eq!(values(&held.newest().await.unwrap()), [("z", 2)], "{n}");
        }
    }

    /// An older copy put back as a read looks for the last message, and written past it: the
    /// answer is not made of both, here without `a`, which came back.
    #[tokio::test]
    async fn an_answer_is_of_one_life_of_the_bucket() {
        for by in [By::Hub, By::Files] {
            let fake = Fake::default();
            let held = fake.held();
            fake.put("a", 1);
            fake.put("b", 1);
            let older = fake.on(|s| s.older());
            fake.on(|s| s.put("a", None));
            assert_eq!(values(&held.newest().await.unwrap()), [("b", 1)]);
            fake.put("b", 2);
            fake.at(4, |s| {
                s.put("b", Some(json!(3)));
            });
            fake.at(0, move |s| {
                s.put_back(older, by);
                for n in 4..=7 {
                    s.put("b", Some(json!(n)));
                }
            });
            let docs = held.newest().await.unwrap();
            assert_eq!(values(&docs), [("a", 1), ("b", 7)], "{by:?}");
        }
    }

    /// A writer that is never still holds nothing up: one more delivery shows that none
    /// before it was lost.
    #[tokio::test(start_paused = true)]
    async fn writes_after_a_read_do_not_hold_it_up() {
        let fake = Fake::default();
        let held = fake.held();
        fake.put("a", 1);
        fake.put("b", 1);
        held.newest().await.unwrap();
        fake.put("a", 2);
        for n in [4, 0] {
            fake.at(n, |s| {
                s.put("b", Some(json!(3)));
            });
        }
        let (calls, docs) = fake.newest(&held).await;
        assert_eq!((calls, values(&docs)), (8, vec![("a", 2), ("b", 3)]));
        let anchor = fake.on(|s| {
            s.opens.clear();
            s.life.1 += 1;
            s.last.0
        });
        assert_eq!(values(&held.newest().await.unwrap()), values(&docs));
        assert_eq!(fake.on(|s| s.opens.clone()), [Some(anchor)]);
    }

    /// Written without an end, each pull is full: an error in a bounded number of calls,
    /// and the next call goes on.
    #[tokio::test]
    async fn a_read_that_writes_outrun_ends() {
        let fake = Fake::default();
        let held = fake.held();
        fake.put("a", 1);
        held.newest().await.unwrap();
        fake.put("a", 2);
        fake.on(|s| (s.flood, s.calls) = (true, 0));
        let unended = held.newest().await;
        assert!(matches!(unended, Err(HubError::Unreachable { .. })));
        let calls = fake.on(|s| (s.flood = false, s.calls).1);
        assert!(calls <= 5 + REOPENS as usize, "{calls}");
        assert_eq!(values(&held.newest().await.unwrap()), [("a", 2)]);
    }

    /// A document made between the count of the keys and the read is no sign that one was
    /// taken out: the copy is not filled anew. One replaced as it is filled is read.
    #[tokio::test]
    async fn writes_during_a_read_are_read() {
        let fake = Fake::default();
        let held = fake.held();
        fake.put("a", 1);
        let was = held.newest().await.unwrap();
        fake.put("b", 1);
        fake.at(2, |s| {
            s.put("c", Some(json!(1)));
        });
        let is = held.newest().await.unwrap();
        assert_eq!(values(&is), [("a", 1), ("b", 1), ("c", 1)]);
        assert!(Arc::ptr_eq(&was["a"], &is["a"]));

        let fresh = fake.held();
        fake.at(2, |s| {
            s.put("a", None);
            s.put("b", None);
        });
        assert_eq!(values(&fresh.newest().await.unwrap()), [("c", 1)]);
    }
}
