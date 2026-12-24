//! The held set of documents on NATS ([`Hub::doc_hold`](crate::hub::Hub::doc_hold)).
//!
//! What the hub holds is asked of the bucket and of new readers, whose counts the hub takes
//! from its store. The count of a reader that stands cannot say it: the server answers a
//! write before it tells the consumers of it (`stream.go`, `processJetStreamMsg`: the reply,
//! then `sigq`), so for a moment it misses a document whose writer knows that it is there. A
//! reader of some keys of a bucket has no right to a consumer's state either.
//!
//! The copy goes on from the last message that it was given only where all of this holds,
//! and is else filled anew:
//! - that message is still at its place, with its time, so the bucket is the one it was;
//! - the hub counts as many keys under the prefix as the copy knows, so none was taken out
//!   with no marker.

use std::collections::HashSet;

use super::*;
use crate::hub::held::{HeldCopy, Source};

/// The sequence and the time of a message: no two buckets have the same at one place.
type At = (u64, time::OffsetDateTime);

/// A bucket as the hub has it: the same again where nothing was written to it or taken out.
#[derive(Debug, Clone, PartialEq)]
struct State {
    made: time::OffsetDateTime,
    first: u64,
    last: At,
    messages: u64,
    bytes: u64,
}

/// A message under the prefix: what became of the document `name`.
struct Given {
    at: At,
    name: String,
    doc: Result<Option<Doc>>,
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
    /// Make a new reader, of each message from a sequence on, or of the last of each key.
    /// How many it is to give, as the hub counted them in its store.
    async fn open(&mut self, from: Option<u64>) -> Result<u64>;
    /// Pull once from that reader.
    async fn pull(&mut self) -> Result<(Vec<Given>, End)>;
    /// What a read that could not end says: the caller asks again.
    fn unended(&self, why: &str) -> HubError;
}

/// A copy that follows its bucket.
struct Following<B> {
    bucket: B,
    /// The bucket's state before the last read that was whole.
    seen: Option<State>,
    /// The last message given: all under the prefix before it was given too, or replaced.
    given: Option<At>,
    /// Each key that was given and has a message still, a deletion's marker too.
    keys: HashSet<String>,
}

/// A held set of the documents of `unit` whose keys begin with `under`.
pub(super) fn source(conn: Arc<Conn>, unit: &str, under: &str) -> impl Source + 'static {
    let bucket = bucket(unit);
    Following::new(Kept {
        conn,
        of: format!("doc.{unit}."),
        stream: format!("KV_{bucket}"),
        stem: format!("$KV.{bucket}."),
        filter: format!("$KV.{bucket}.{under}>"),
        reader: None,
    })
}

impl<B: Bucket> Following<B> {
    fn new(bucket: B) -> Self {
        Self {
            bucket,
            seen: None,
            given: None,
            keys: HashSet::new(),
        }
    }

    /// The next read fills the copy anew.
    fn forget(&mut self, copy: &mut HeldCopy) {
        *copy = HeldCopy::default();
        self.given = None;
        self.keys.clear();
    }

    /// Into the copy as it comes: a read that ends early, or is dropped, is gone on with.
    fn take(&mut self, given: impl IntoIterator<Item = Given>, copy: &mut HeldCopy) {
        for g in given {
            copy.set(&g.name, g.doc);
            self.given = Some(g.at);
            self.keys.insert(g.name);
        }
    }

    /// Read on. Whether the copy then has all that the bucket held when this began.
    async fn read(&mut self, copy: &mut HeldCopy) -> Result<bool> {
        // Counted before the read, which so knows each key that is counted.
        let counted = self.bucket.open(None).await?;
        let Some(anchor) = self.given else {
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
            return Ok(counted == 0);
        };
        let knew = self.keys.len() as u64;
        if !self.follow(anchor, copy).await? {
            return Ok(false);
        }
        let known = self.keys.len() as u64;
        // Fewer than it knew: one was taken out. One that is new may have come since the count.
        if counted < knew {
            self.forget(copy);
        }
        Ok(counted == known)
    }

    /// Read what came after `anchor`, the last message given. Whether that is all there was.
    async fn follow(&mut self, anchor: At, copy: &mut HeldCopy) -> Result<bool> {
        let due = self.bucket.open(Some(anchor.0)).await?;
        let (mut read, mut beyond) = (0, 0);
        loop {
            let (given, end) = self.bucket.pull().await?;
            let mut given = given.into_iter();
            if read == 0 {
                match given.next() {
                    Some(first) if first.at == anchor => read = 1,
                    None if due > 0 => return Ok(false),
                    // Another bucket, an older copy of this one, or it was replaced.
                    _ => {
                        self.forget(copy);
                        return Ok(false);
                    }
                }
            }
            read += given.len() as u64;
            self.take(given, copy);
            match end {
                // With fewer than were due some were replaced, or lost on their way.
                End::Reached => return Ok(read >= due),
                End::Unknown => return Ok(false),
                End::Full if read < due => {}
                End::Full => beyond += 1,
            }
            if beyond > REOPENS {
                return Err(self.bucket.unended("it is written faster than it is read"));
            }
        }
    }
}

#[async_trait]
impl<B: Bucket> Source for Following<B> {
    async fn catch_up(&mut self, copy: &mut HeldCopy) -> Result<()> {
        let state = self.bucket.state().await?;
        // Taken: a read that does not end leaves a copy of no state that was seen.
        match self.seen.take() {
            Some(seen) if seen == state => {
                self.seen = Some(seen);
                return Ok(());
            }
            // Nothing was written, and yet it is another: something was taken out.
            Some(seen) if seen.last == state.last => self.forget(copy),
            _ => {}
        }
        for _ in 0..=REOPENS {
            if self.read(copy).await? {
                self.seen = Some(state);
                return Ok(());
            }
        }
        Err(self.bucket.unended("no read of it was whole"))
    }
}

/// The bucket on the hub.
struct Kept {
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
        let info = self.conn.stream_info(&self.stream).await?;
        let state = info.state;
        Ok(State {
            made: info.created,
            first: state.first_sequence,
            last: (state.last_sequence, state.last_timestamp),
            messages: state.messages,
            bytes: state.bytes,
        })
    }

    async fn open(&mut self, from: Option<u64>) -> Result<u64> {
        let config = pull::Config {
            deliver_policy: match from {
                None => DeliverPolicy::LastPerSubject,
                Some(start_sequence) => DeliverPolicy::ByStartSequence { start_sequence },
            },
            filter_subject: self.filter.clone(),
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
        let connects = || conn.client.statistics().connects.load(Ordering::SeqCst);
        let began = connects();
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
                let doc = is_put(m.headers.as_ref()).then(|| doc_of(&name, &m.payload, at.0, at.1));
                let doc = doc.transpose();
                given.push(Given { at, name, doc });
            }
            Ok(given)
        });
        let given = given.await?;
        let end = match given.len() {
            READ_BATCH => End::Full,
            1.. if began == connects() => End::Reached,
            _ => End::Unknown,
        };
        Ok((given, end))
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
        /// What the reader is still to give, and where it then goes on.
        reader: (VecDeque<u64>, u64),
        /// What each call does first, in order.
        hooks: VecDeque<Hook>,
        /// Written at each pull.
        flood: bool,
        /// The delivery of this place does not come.
        lost: Option<u64>,
        calls: usize,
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

        /// Run `hook` as call `n` from now begins: the state is 0, the count 1, the reader 2
        /// and the first pull 3.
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
            self.on(|s| s.calls = 0);
            let docs = held.newest().await.unwrap();
            (self.on(|s| s.calls), docs)
        }
    }

    #[async_trait]
    impl Bucket for Fake {
        async fn state(&mut self) -> Result<State> {
            Ok(self.on(|s| {
                s.call();
                State {
                    made: time(0),
                    first: s.messages.keys().next().copied().unwrap_or_default(),
                    last: (s.last.0, time(s.last.1)),
                    messages: s.messages.len() as u64,
                    bytes: 0,
                }
            }))
        }

        async fn open(&mut self, from: Option<u64>) -> Result<u64> {
            Ok(self.on(|s| {
                s.call();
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
                due.len() as u64
            }))
        }

        async fn pull(&mut self) -> Result<(Vec<Given>, End)> {
            Ok(self.on(|s| {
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
                        doc: if bad { Err(self::bad()) } else { Ok(doc) },
                    });
                }
                given.retain(|g| s.lost != Some(g.at.0));
                (given, end)
            }))
        }

        fn unended(&self, why: &str) -> HubError {
            HubError::Unreachable {
                url: "fake".into(),
                reason: why.into(),
            }
        }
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

    /// Nothing new is one question, something new four, and each reads only what is new.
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
        assert_eq!((calls, is["a"].value.as_u64()), (4, Some(8)));
        assert!(Arc::ptr_eq(&was["b"], &is["b"]));
        // The last message given was replaced: the bucket cannot be shown to be the same.
        fake.on(|s| s.put("a", None));
        assert_eq!(values(&fake.newest(&held).await.1), &values(&was)[1..]);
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

    /// An older copy of the bucket put back, with its creation time, and written past what
    /// was read, to it or not that far.
    #[tokio::test]
    async fn an_older_copy_put_back_is_read_anew() {
        for after in [0, 1, 2] {
            let fake = Fake::default();
            let held = fake.held();
            fake.put("a", 1);
            let older = fake.on(|s| (s.messages.clone(), s.last));
            fake.put("b", 1);
            assert_eq!(values(&held.newest().await.unwrap()), [("a", 1), ("b", 1)]);
            fake.on(|s| (s.messages, s.last) = older);
            let mut want = vec![("a", 1), ("c", 2), ("d", 2)];
            want.truncate(1 + after);
            for (key, value) in &want[1..] {
                fake.put(key, *value);
            }
            assert_eq!(values(&held.newest().await.unwrap()), want);
        }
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
