//! The held set of documents on NATS ([`Hub::doc_hold`](crate::hub::Hub::doc_hold)).
//!
//! What the hub holds is asked of the bucket's store: the last message under the prefix.
//! A consumer cannot say it. The server answers a write before it tells the consumers of it
//! (`stream.go`, `processJetStreamMsg`: the reply, then `sigq`), so for a moment the pending
//! count of one misses a document whose writer knows that it is there. A reader of some keys
//! of a bucket has no right to a consumer's state either.
//!
//! Only where that message is not the last one that the copy was given is anything read:
//! what came after it, through a reader that the hub drops by itself.

use super::*;
use crate::hub::held::{HeldCopy, Source};

/// The copy's place in its bucket.
pub(super) struct Bucketed {
    conn: Arc<Conn>,
    /// `doc.<unit>.`, `KV_<bucket>`, `$KV.<bucket>.` and the filter under it.
    of: String,
    stream: String,
    stem: String,
    filter: String,
    /// When the bucket of `given` was made.
    made: Option<time::OffsetDateTime>,
    /// The sequence and the time of the last message given: all under the prefix before it
    /// was given too, or replaced by a later one.
    given: Option<(u64, time::OffsetDateTime)>,
}

impl Bucketed {
    pub(super) fn new(conn: Arc<Conn>, unit: &str, under: &str) -> Self {
        let bucket = bucket(unit);
        Self {
            conn,
            of: format!("doc.{unit}."),
            stream: format!("KV_{bucket}"),
            stem: format!("$KV.{bucket}."),
            filter: format!("$KV.{bucket}.{under}>"),
            made: None,
            given: None,
        }
    }

    /// The sequence and the time of the last message under the prefix that the hub holds.
    async fn last(&self) -> Result<Option<(u64, time::OffsetDateTime)>> {
        let (conn, filter) = (&self.conn, &self.filter);
        let subject = format!("{API_PREFIX}.DIRECT.GET.{}.{filter}", self.stream);
        let stream = conn.stream(&self.stream).await?;
        conn.guarded(&subject, async {
            match stream.direct_get_last_for_subject(filter).await {
                Ok(m) => Ok(Some((m.sequence, m.time))),
                Err(e) if e.kind() == jetstream::stream::DirectGetErrorKind::NotFound => Ok(None),
                Err(e) => Err(conn.failed(&format!("reading the last of {filter}"), e)),
            }
        })
        .await
    }

    /// Fill the copy anew from the next read on.
    fn forget(&mut self, copy: &mut HeldCopy) {
        *copy = HeldCopy::default();
        (self.made, self.given) = (None, None);
    }

    /// Read what came after the last message given, or the last of each key where there is
    /// none. Whether it is at the end of the bucket: `false` too where the bucket is not the
    /// one of the copy, which is then empty.
    async fn read(&mut self, copy: &mut HeldCopy) -> Result<bool> {
        let deliver_policy = match self.given {
            None => DeliverPolicy::LastPerSubject,
            Some((seq, _)) => DeliverPolicy::ByStartSequence {
                start_sequence: seq + 1,
            },
        };
        let filling = self.given.is_none();
        let config = pull::Config {
            deliver_policy,
            filter_subject: self.filter.clone(),
            ..Default::default()
        };
        let conn = self.conn.clone();
        let reader = conn.open(&self.stream, config).await?;
        // Asked after the reader is made, it holds of the reader's bucket too.
        let info = conn.stream_info(&self.stream).await?;
        let made = *self.made.get_or_insert(info.created);
        let last = self.given.map(|(seq, _)| seq);
        if !goes_on(made, last, info.created, info.state.last_sequence) {
            self.forget(copy);
            return Ok(false);
        }
        let name = &reader.cached_info().name;
        let subject = format!("{API_PREFIX}.CONSUMER.MSG.NEXT.{}.{name}", self.stream);
        let ended = conn.guarded(&subject, self.pull(&reader, copy)).await?;
        // A pull of the last of each key also ends where such a one was replaced before it
        // was given.
        Ok(ended && !filling)
    }

    /// Pull from `reader` until a pull is not full. Each message goes into the copy as it
    /// comes, so a read that ends early, or is dropped, is gone on with after it.
    ///
    /// Whether that pull gave something: the hub then ended it at the end of the bucket. An
    /// empty one is answered from the pending count, which can be behind.
    async fn pull(&mut self, reader: &PullConsumer, copy: &mut HeldCopy) -> Result<bool> {
        let conn = self.conn.clone();
        let what = format!("reading {}", self.filter);
        let late = |_| conn.away(format!("{what}: no answer in {CONNECT_TIMEOUT:?}"));
        let mut read = 0;
        loop {
            let batch = reader.fetch().max_messages(READ_BATCH).messages();
            let mut batch = batch.await.map_err(|e| conn.failed(&what, e))?;
            let mut received = 0;
            while let Some(m) = tokio::time::timeout(CONNECT_TIMEOUT, batch.next())
                .await
                .map_err(late)?
            {
                let m = m.map_err(|e| conn.failed(&what, e))?;
                let info = m.info().map_err(|e| HubError::Invalid(e.to_string()))?;
                (received, read) = (received + 1, read + 1);
                if info.consumer_sequence != read {
                    return Err(conn.away(format!("{what}: a message was lost")));
                }
                let (seq, at) = (info.stream_sequence, info.published);
                let key = m.subject.as_str().strip_prefix(&self.stem);
                let name = format!("{}{}", self.of, key.unwrap_or_default());
                // Each marker is a deletion, as `doc_get` reads it.
                let doc = is_put(m.headers.as_ref()).then(|| doc_of(&name, &m.payload, seq, at));
                copy.set(&name, doc.transpose());
                self.given = Some((seq, at));
            }
            if received < READ_BATCH {
                return Ok(received > 0);
            }
        }
    }
}

#[async_trait]
impl Source for Bucketed {
    async fn catch_up(&mut self, copy: &mut HeldCopy) -> Result<()> {
        let mut lost = 0;
        loop {
            let last = self.last().await?;
            if last.is_none() {
                self.forget(copy);
            }
            if last == self.given {
                return Ok(());
            }
            let through = last.map_or(0, |(seq, _)| seq);
            // It ends before the copy, or has another message at its place: another bucket,
            // an older copy of this one, or a message taken out of it by hand.
            let another = self.given.is_some_and(|(given, _)| through <= given);
            if another {
                self.forget(copy);
            }
            let before = self.given;
            let at_the_end = self.read(copy).await?;
            if at_the_end && self.given.is_some_and(|(given, _)| given >= through) {
                return Ok(());
            }
            // While something is read the next look goes on from it, however much is written.
            if another || self.given == before || self.given.is_none() {
                lost += 1;
                if lost > REOPENS {
                    let why = format!("reading {}: the hub gives nothing of it", self.filter);
                    return Err(self.conn.away(why));
                }
            }
        }
    }
}
