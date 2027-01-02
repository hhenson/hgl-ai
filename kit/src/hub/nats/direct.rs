//! NATS ADR-31, multi-subject direct get (server 2.11). A wildcard counts
//! once per matching subject, even with a smaller batch. On 413 or a byte
//! split, list subjects at one sequence and ask for them by name at that
//! sequence.
//! Like all historical KV reads this requires the revisions to be retained.

use super::*;
use crate::settings::Count;
use async_nats::{Message as Reply, header};
use serde::Deserialize;
use serde_json::json;
use std::collections::BTreeMap;

const LIMIT: usize = 1024;
// Without max_bytes the server uses max_pending (default 64 MiB). Bound
// bursts well below that. Even the message crossing the limit is delivered.
const BYTES: usize = 4 * 1024 * 1024;
/// Of `[kit] names_bytes`. To make a reader took 9 to 17 s on a copy of the hub, so a place
/// that fits in one batch uses none (hgl-ai#8090).
const NAMES_BYTES: u64 = 4 * 1024 * 1024;

/// Each name that a read found, with its value. A deletion has none.
type Rows<T> = BTreeMap<String, Option<Result<T>>>;

/// What to do where a place is more than one batch.
#[derive(Clone, Copy, PartialEq)]
pub(super) enum Beyond {
    /// Read all of it, in batches at one sequence.
    Split,
    /// Give it up once a batch of so many bytes is full.
    Leave(usize),
}

pub(super) fn names_setting(file: Option<PathBuf>) -> Count {
    Count::new(file, "names_bytes", NAMES_BYTES, 1..=BYTES as u64)
}

pub(super) fn names_bytes(setting: &mut Count) -> usize {
    if let Some(why) = setting.reread() {
        tracing::warn!(%why, "listing documents");
    }
    setting.n as usize
}

pub(super) struct Prefix<'a> {
    pub unit: &'a str,
    pub keys: &'a str,
    pub filter: String,
    pub stream: String,
    pub stem: String,
}

impl<'a> Prefix<'a> {
    pub fn new(prefix: &'a str) -> Result<Self> {
        let (unit, keys) = check_prefix(prefix)?;
        let bucket = bucket(unit);
        let under = match keys.rsplit_once('.') {
            Some((under, _)) if check_kv_key(under).is_ok() => format!("{under}."),
            _ => String::new(),
        };
        let stem = format!("$KV.{bucket}.");
        Ok(Self {
            unit,
            keys,
            filter: format!("{stem}{under}>"),
            stream: format!("KV_{bucket}"),
            stem,
        })
    }

    /// Whether a subject of the filter is under the prefix. The filter is of whole tokens
    /// and can reach more.
    fn has(&self, subject: &str) -> bool {
        let key = subject.strip_prefix(&self.stem);
        key.is_some_and(|key| key.starts_with(self.keys))
    }
}

impl NatsHub {
    fn refused_batch(&self, subject: &str, reason: impl std::fmt::Display) {
        if self.fallback.lock().unwrap().insert(subject.to_owned()) {
            tracing::warn!(%subject, "using a consumer for document reads: {reason}");
        }
    }

    /// Whether `subject` may take a batch for the bucket of `q`, as far as is known.
    fn batches(&self, q: &Prefix<'_>, subject: &str) -> bool {
        if self.fallback.lock().unwrap().contains(subject) {
            return false;
        }
        let conn = &self.conn;
        if !conn.client.is_server_compatible(2, 11, 0) {
            self.refused_batch(subject, "batch reads need NATS 2.11");
            return false;
        }
        if conn.check_read(&format!("doc.{}.>", q.unit)).is_err() {
            self.refused_batch(subject, conn.denial(subject));
            return false;
        }
        true
    }

    /// The documents of one directory in pages of at most `reads`, each read when the
    /// one before has been given. None where a batch or the directory is refused.
    pub(super) async fn direct_rows<'a>(
        &'a self,
        prefix: &str,
        q: &Prefix<'_>,
        reads: usize,
    ) -> Result<Option<DocRows<'a>>> {
        let subject = format!("{API_PREFIX}.DIRECT.GET.{}", q.stream);
        let info = format!("{API_PREFIX}.STREAM.INFO.{}", q.stream);
        if !self.batches(q, &subject) || self.fallback.lock().unwrap().contains(&info) {
            return Ok(None);
        }
        let conn = &self.conn;
        let size = reads.clamp(1, LIMIT);
        let mut retries = REOPENS;
        // Nothing is given before the first page is read, so until then another
        // directory can replace one that did not hold.
        let (first, rest) = loop {
            let read = async {
                let directory = conn.directory(q, &info, usize::MAX).await?;
                let mut pages = Pages::new(prefix, subject.clone(), directory, size);
                let first = pages.next(conn).await?;
                Ok((first, pages))
            };
            match read.await {
                Ok(read) => break read,
                Err(HubError::Denied { subject, .. }) => {
                    self.refused_batch(&subject, conn.denial(&subject));
                    return Ok(None);
                }
                Err(e @ HubError::NoRoute(_)) => {
                    self.refused_batch(&subject, e);
                    return Ok(None);
                }
                Err(HubError::Invalid(_)) if retries > 0 => retries -= 1,
                Err(e) => return Err(e),
            }
        };
        let rest = futures::stream::try_unfold(rest, move |mut pages| async move {
            let page = pages.next_again(conn).await?;
            Ok::<_, HubError>(page.map(|rows| (rows, pages)))
        });
        let given = |rows: Vec<DocRow>| futures::stream::iter(rows.into_iter().map(Ok));
        let rest = rest.map_ok(given).try_flatten();
        Ok(Some(given(first.unwrap_or_default()).chain(rest).boxed()))
    }

    /// The documents under the prefix, in name order. `None`: ask a consumer.
    pub(super) async fn direct<T: Send>(
        &self,
        q: &Prefix<'_>,
        decode: impl Fn(&str, Reply) -> Result<T> + Sync,
    ) -> Result<Option<Vec<T>>> {
        match self.rows(q, Beyond::Split, usize::MAX, decode).await? {
            Some(rows) => rows
                .into_values()
                .flatten()
                .collect::<Result<_>>()
                .map(Some),
            None => Ok(None),
        }
    }

    /// Their names alone, which may take `budget` bytes ([`KeyListing`]).
    pub(super) async fn direct_names(
        &self,
        q: &Prefix<'_>,
        beyond: Beyond,
        budget: usize,
    ) -> Result<Option<Vec<String>>> {
        let rows = self.rows(q, beyond, budget, |_, _| Ok(())).await?;
        let put = |(name, row): (String, Option<_>)| row.map(|_| name);
        Ok(rows.map(|rows| rows.into_iter().filter_map(put).collect()))
    }

    /// `None`: ask a consumer. The hub refuses the batch, or the place is beyond it. The
    /// names may take `budget` bytes, counted as they come.
    async fn rows<T: Send>(
        &self,
        q: &Prefix<'_>,
        beyond: Beyond,
        budget: usize,
        decode: impl Fn(&str, Reply) -> Result<T> + Sync,
    ) -> Result<Option<Rows<T>>> {
        let subject = format!("{API_PREFIX}.DIRECT.GET.{}", q.stream);
        if !self.batches(q, &subject) {
            return Ok(None);
        }
        let conn = &self.conn;
        let mut split = false;
        let mut retries = REOPENS;
        loop {
            let mut rows = BTreeMap::new();
            let mut left = budget;
            let mut take = |m: Reply| {
                let key = original(&m)?.strip_prefix(&q.stem).ok_or_else(incomplete)?;
                if key.starts_with(q.keys) {
                    let name = format!("doc.{}.{key}", q.unit);
                    let row = if is_put(m.headers.as_ref()) {
                        left = KeyListing::spend(left, &name)?;
                        Some(decode(&name, m))
                    } else {
                        None
                    };
                    if rows.insert(name, row).is_some() {
                        return Err(incomplete());
                    }
                }
                Ok(())
            };
            let result = if split {
                let info = format!("{API_PREFIX}.STREAM.INFO.{}", q.stream);
                if self.fallback.lock().unwrap().contains(&info) {
                    return Ok(None);
                }
                let read = async {
                    let directory = conn.directory(q, &info, budget).await?;
                    conn.read_directory(q, &subject, directory, &mut take)
                        .await?;
                    Ok(true)
                };
                read.await
            } else {
                conn.batch(
                    &subject,
                    std::slice::from_ref(&q.filter),
                    0,
                    beyond,
                    &mut take,
                )
                .await
            };
            match result {
                Ok(true) => return Ok(Some(rows)),
                Ok(false) if beyond != Beyond::Split => return Ok(None),
                // The first reply had no creation or connection guard. Discard
                // it even for a byte split, then start at the directory's cut.
                Ok(false) => split = true,
                Err(HubError::Denied { subject, .. }) => {
                    self.refused_batch(&subject, conn.denial(&subject));
                    return Ok(None);
                }
                Err(e @ HubError::NoRoute(_)) if !split => {
                    self.refused_batch(&subject, e);
                    return Ok(None);
                }
                Err(e) if e == KeyListing::over() => return Err(e),
                // A broken batch or a moving directory can only be replaced
                // by another snapshot. Independent gets would mix revisions.
                Err(HubError::Invalid(_) | HubError::NoRoute(_)) if retries > 0 => retries -= 1,
                Err(e) => return Err(e),
            }
        }
    }
}

/// What a bounded listing still has to read of its directory.
struct Pages {
    prefix: String,
    subject: String,
    life: Life,
    names: std::vec::IntoIter<String>,
    size: usize,
}

impl Pages {
    fn new(prefix: &str, subject: String, d: Directory, size: usize) -> Self {
        Self {
            prefix: prefix.to_owned(),
            subject,
            names: d.names.into_iter().collect::<Vec<_>>().into_iter(),
            life: d.life,
            size,
        }
    }

    /// The next page in name order, without its deletions. None after the last. The
    /// names stay due until their page is whole, so a failed page can be asked again.
    async fn next(&mut self, conn: &Conn) -> Result<Option<Vec<DocRow>>> {
        let q = Prefix::new(&self.prefix)?;
        let due = self.names.as_slice();
        let page = &due[..due.len().min(self.size)];
        let read = page.len();
        if read == 0 {
            return Ok(None);
        }
        // A batch comes in the order of the writes.
        let mut rows = BTreeMap::new();
        let mut take = |m: Reply| {
            let key = original(&m)?.strip_prefix(&q.stem).ok_or_else(incomplete)?;
            let name = format!("doc.{}.{key}", q.unit);
            if is_put(m.headers.as_ref()) {
                let m =
                    StreamMessage::try_from(m).map_err(|e| conn.failed("reading a document", e))?;
                let row = row_of(&name, &m.payload, m.sequence, m.time);
                rows.insert(name, row);
            }
            Ok(())
        };
        conn.read_names(&self.subject, self.life.at, page, &mut take)
            .await?;
        conn.same_life(&q, &self.life).await?;
        self.names.by_ref().take(read).for_each(drop);
        Ok(Some(rows.into_values().collect()))
    }

    /// [`Self::next`], asked again at the same sequence where a batch broke. A revision
    /// that the bucket no longer keeps, or another life of it, fails each time.
    async fn next_again(&mut self, conn: &Conn) -> Result<Option<Vec<DocRow>>> {
        let mut retries = REOPENS;
        loop {
            match self.next(conn).await {
                Err(HubError::Invalid(_) | HubError::NoRoute(_)) if retries > 0 => retries -= 1,
                Err(HubError::Invalid(why)) => {
                    let why = format!("{} could not be listed to its end: {why}", self.prefix);
                    return Err(HubError::Invalid(why));
                }
                page => return page,
            }
        }
    }
}

fn incomplete() -> HubError {
    HubError::Invalid("incomplete batch direct get".into())
}

#[derive(Deserialize)]
struct Page {
    #[serde(with = "time::serde::rfc3339")]
    created: time::OffsetDateTime,
    total: usize,
    state: Subjects,
}

#[derive(Deserialize)]
struct Subjects {
    last_seq: u64,
    #[serde(default)]
    subjects: HashMap<String, u64>,
}

/// The pages of one `STREAM.INFO` listing, put together.
struct Listed<W> {
    wanted: W,
    budget: usize,
    /// Those that `wanted` takes.
    names: BTreeSet<String>,
    /// How many subjects the pages held, wanted or not.
    seen: usize,
    /// The last subject of the pages so far.
    last: Option<String>,
    cut: Option<(time::OffsetDateTime, u64, usize)>,
}

#[derive(Debug, PartialEq)]
enum Step {
    More,
    Whole,
    /// The pages are not of one listing.
    Broken,
}

impl<W: Fn(&str) -> bool> Listed<W> {
    fn new(budget: usize, wanted: W) -> Self {
        Self {
            wanted,
            budget,
            names: BTreeSet::new(),
            seen: 0,
            last: None,
            cut: None,
        }
    }

    fn add(&mut self, page: Page) -> Result<Step> {
        let (last_seq, total) = (page.state.last_seq, page.total);
        let now = (page.created, last_seq, total);
        if self.cut.replace(now).is_some_and(|was| was != now) {
            return Ok(Step::Broken);
        }
        let subjects = page.state.subjects;
        // The hub cuts its pages from the sorted subjects. One that does not start after the
        // page before repeats subjects, and as many others would be missing.
        let first = subjects.keys().min();
        if self.last.is_some() && first.is_some() && first <= self.last.as_ref() {
            return Ok(Step::Broken);
        }
        let more = !subjects.is_empty();
        self.last = subjects.keys().max().cloned().or(self.last.take());
        self.seen += subjects.len();
        for name in subjects.into_keys().filter(|name| (self.wanted)(name)) {
            self.budget = KeyListing::spend(self.budget, &name)?;
            self.names.insert(name);
        }
        // A bucket that nothing was written to has no sequence and no names.
        if self.seen == total && (last_seq != 0 || self.seen == 0) {
            return Ok(Step::Whole);
        }
        if !more || self.seen > total {
            return Ok(Step::Broken);
        }
        Ok(Step::More)
    }
}

/// One directory and the bucket life in which its sequences have meaning.
/// A file restore can keep the creation time but requires a reconnect.
struct Directory {
    life: Life,
    names: BTreeSet<String>,
}

struct Life {
    created: time::OffsetDateTime,
    line: u64,
    at: u64,
}

impl Conn {
    async fn directory(&self, q: &Prefix<'_>, info: &str, budget: usize) -> Result<Directory> {
        self.filtered_directory(&q.stream, &q.filter, info, budget, |name| q.has(name))
            .await?
            .ok_or_else(incomplete)
    }

    pub(super) async fn subject_names(
        &self,
        stream: &str,
        filter: &str,
    ) -> Result<Option<BTreeSet<String>>> {
        let info = format!("{API_PREFIX}.STREAM.INFO.{stream}");
        Ok(self
            .filtered_directory(stream, filter, &info, usize::MAX, |_| true)
            .await?
            .filter(|d| d.life.at != 0)
            .map(|d| d.names))
    }

    /// The names of the filter that `wanted` takes. They may take `budget` bytes, deletions
    /// among them.
    async fn filtered_directory(
        &self,
        stream: &str,
        filter: &str,
        info: &str,
        budget: usize,
        wanted: impl Fn(&str) -> bool,
    ) -> Result<Option<Directory>> {
        let api = format!("STREAM.INFO.{stream}");
        let line = connects(self);
        let mut listed = Listed::new(budget, wanted);
        loop {
            // STREAM.INFO pages use offsets. They must describe the same state.
            let request = json!({"subjects_filter": filter, "offset": listed.seen});
            let page: Page = self
                .retry(info, || async {
                    self.js
                        .request(api.clone(), &request)
                        .await
                        .map_err(|e| self.failed("listing KV subjects", e))
                })
                .await?;
            if line != connects(self) {
                return Ok(None);
            }
            let (created, at) = (page.created, page.state.last_seq);
            match listed.add(page)? {
                Step::More => {}
                Step::Broken => return Ok(None),
                Step::Whole => {
                    let life = Life { created, line, at };
                    let names = listed.names;
                    return Ok(Some(Directory { life, names }));
                }
            }
        }
    }

    async fn read_directory(
        &self,
        q: &Prefix<'_>,
        subject: &str,
        directory: Directory,
        take: &mut (impl FnMut(Reply) -> Result<()> + Send),
    ) -> Result<()> {
        let Directory { life, names } = directory;
        // Each name is let go once it is read, so the directory and what `take` keeps of it
        // do not add up.
        let mut names = names.into_iter();
        while names.len() > 0 {
            let chunk: Vec<_> = names.by_ref().take(LIMIT).collect();
            self.read_names(subject, life.at, &chunk, take).await?;
        }
        self.same_life(q, &life).await
    }

    /// The last of each of `names`, at most [`LIMIT`] subjects, at the sequence `at`.
    async fn read_names(
        &self,
        subject: &str,
        at: u64,
        names: &[String],
        take: &mut (impl FnMut(Reply) -> Result<()> + Send),
    ) -> Result<()> {
        let mut missing: BTreeSet<_> = names.iter().map(String::as_str).collect();
        let mut found = |m: Reply| {
            if !missing.remove(original(&m)?) {
                return Err(incomplete());
            }
            take(m)
        };
        let batch = self.batch(subject, names, at, Beyond::Split, &mut found);
        if !batch.await? || !missing.is_empty() {
            return Err(incomplete());
        }
        Ok(())
    }

    /// What was read at the sequence of `life` is of the bucket that it was listed in.
    async fn same_life(&self, q: &Prefix<'_>, life: &Life) -> Result<()> {
        let after = self.stream_info(&q.stream).await?;
        if life.line != connects(self) || life.created != after.created {
            return Err(incomplete());
        }
        Ok(())
    }

    async fn direct_page(&self, subject: &str, body: &str) -> Result<Vec<Reply>> {
        let inbox = self.client.new_inbox();
        let mut replies = self
            .client
            .subscribe(inbox.clone())
            .await
            .map_err(|e| self.failed("subscribing for a batch", e))?;
        self.client
            .publish_with_reply(subject.to_owned(), inbox, body.to_owned().into())
            .await
            .map_err(|e| self.failed("asking for a batch", e))?;
        let mut page = Vec::new();
        loop {
            let m = tokio::time::timeout(SIGNAL_WAIT, replies.next())
                .await
                .map_err(|_| self.away(format!("no batch reply on {subject}")))?
                .ok_or_else(incomplete)?;
            let end = m.status.is_some();
            page.push(m);
            if end {
                return Ok(page);
            }
        }
    }

    /// False if the initial wildcard needs more than a single reply batch.
    async fn batch(
        &self,
        subject: &str,
        names: &[String],
        at: u64,
        beyond: Beyond,
        take: &mut (impl FnMut(Reply) -> Result<()> + Send),
    ) -> Result<bool> {
        let bytes = match beyond {
            Beyond::Split => BYTES,
            Beyond::Leave(bytes) => bytes,
        };
        let mut seq = 0;
        let mut left = None;
        loop {
            let body = json!({"multi_last": names, "batch": LIMIT, "max_bytes": bytes,
                "seq": seq, "up_to_seq": at});
            // A retry discards the incomplete page. Deliver only replies
            // from one request at the directory's original sequence.
            let body = body.to_string();
            let ask = || self.direct_page(subject, &body);
            let page = match beyond {
                Beyond::Split => self.retry_operation(subject, ask).await?,
                // A reader stands by, so this does not wait out an outage.
                Beyond::Leave(_) => self.guarded(subject, ask()).await?,
            };
            let mut last = 0;
            for m in page {
                match m.status.map(|s| s.as_u16()) {
                    Some(413) if at == 0 && last == 0 => return Ok(false),
                    Some(404)
                        if at == 0
                            && last == 0
                            && m.description.as_deref() == Some("No Results") =>
                    {
                        return Ok(true);
                    }
                    Some(204) => {
                        let headers = m.headers.ok_or_else(incomplete)?;
                        let end = number(&headers, "Nats-UpTo-Sequence")?;
                        if last == 0
                            || end < last
                            || (at != 0 && end != at)
                            || number(&headers, header::NATS_LAST_SEQUENCE)? != last
                        {
                            return Err(incomplete());
                        }
                        if left == Some(0) {
                            return Ok(true);
                        }
                        if at == 0 {
                            return Ok(false);
                        }
                        seq = last.checked_add(1).ok_or_else(incomplete)?;
                        break;
                    }
                    // Only the first request can be refused. Later, a snapshot broke.
                    Some(503) if seq == 0 && last == 0 => {
                        return Err(HubError::NoRoute(subject.to_owned()));
                    }
                    Some(code) => {
                        return Err(HubError::Invalid(format!(
                            "{subject}: {code} {:?}",
                            m.description
                        )));
                    }
                    None => {}
                }
                let headers = m.headers.as_ref().ok_or_else(incomplete)?;
                let sequence = number(headers, header::NATS_SEQUENCE)?;
                // The last data message counts what remains even on servers
                // whose EOB pending count is one short (2.11).
                let pending = number(headers, "Nats-Num-Pending")?;
                if sequence < seq
                    || sequence <= last
                    || (at != 0 && sequence > at)
                    || number(headers, header::NATS_LAST_SEQUENCE)? != last
                    || left.is_some_and(|n| pending.checked_add(1) != Some(n))
                {
                    return Err(incomplete());
                }
                last = sequence;
                left = Some(pending);
                take(m)?;
            }
        }
    }
}

fn original(m: &Reply) -> Result<&str> {
    m.headers
        .as_ref()
        .and_then(|h| h.get_last(header::NATS_SUBJECT))
        .map(|value| value.as_str())
        .ok_or_else(incomplete)
}

fn number(headers: &async_nats::HeaderMap, key: impl header::IntoHeaderName) -> Result<u64> {
    headers
        .get_last(key)
        .and_then(|v| v.as_str().parse().ok())
        .ok_or_else(incomplete)
}

#[cfg(all(test, feature = "integration"))]
mod tests {
    use super::*;
    use crate::testing::layout::{LaidOut, Layout};

    #[tokio::test]
    async fn a_directory_cannot_be_read_in_another_bucket_life() {
        let layout = Layout::read(&crate::testing::data::contracts()).unwrap();
        let mut server = LaidOut::start(&layout, &["state"]).await;
        let hub = server
            .connect("state", Arc::new(crate::ScriptedClock::at_epoch()))
            .await
            .unwrap();
        let q = Prefix::new("doc.state.rows.").unwrap();
        let info = format!("{API_PREFIX}.STREAM.INFO.{}", q.stream);
        let subject = format!("{API_PREFIX}.DIRECT.GET.{}", q.stream);
        let name = "doc.state.rows.a";
        let old = hub.doc_create(name, json!(1)).await.unwrap();
        let directory = hub.conn.directory(&q, &info, usize::MAX).await.unwrap();

        // The same stream files and creation time, but a new connection.
        server.while_stopped(|_| {}).await;
        assert_eq!(
            hub.conn.stream_info(&q.stream).await.unwrap().created,
            directory.life.created
        );
        let result = hub
            .conn
            .read_directory(&q, &subject, directory, &mut |_| Ok(()))
            .await;
        assert_eq!(result, Err(incomplete()));

        // The same connection, names and sequences, but a new stream.
        let directory = hub.conn.directory(&q, &info, usize::MAX).await.unwrap();
        let js = server.admin();
        let stream = js.get_stream(&q.stream).await.unwrap();
        js.delete_stream(&q.stream).await.unwrap();
        js.create_stream(stream.cached_info().config.clone())
            .await
            .unwrap();
        assert_eq!(hub.doc_create(name, json!(2)).await.unwrap(), old);
        let result = hub
            .conn
            .read_directory(&q, &subject, directory, &mut |_| Ok(()))
            .await;
        assert_eq!(result, Err(incomplete()));
    }

    async fn state(denied: &[&str]) -> (LaidOut, NatsHub, kv::Store) {
        let layout = Layout::read(&crate::testing::data::contracts()).unwrap();
        let server = LaidOut::start_denying(&layout, &["state"], denied).await;
        let clock = Arc::new(crate::ScriptedClock::at_epoch());
        let hub = server.connect("state", clock).await.unwrap();
        let store = server.admin().get_key_value(bucket("state")).await.unwrap();
        (server, hub, store)
    }

    /// `rows` past the limit of subjects and `big` past that of bytes: the newest revision
    /// of the first row, and the value of each `big`.
    async fn fill(store: &kv::Store) -> (u64, Value) {
        for i in (0..=LIMIT).rev() {
            let put = store.put(format!("rows.{i:04}"), i.to_string().into());
            put.await.unwrap();
        }
        let newest = store.put("rows.0000", "null".into()).await.unwrap();
        store.delete("rows.0001").await.unwrap();
        store.purge("rows.0002").await.unwrap();
        let large = json!("x".repeat(BYTES / 8));
        for i in 0..9 {
            let put = store.put(format!("big.{i}"), large.to_string().into());
            put.await.unwrap();
        }
        (newest, large)
    }

    /// The prefixes that [`fill`] puts past a limit, and how many documents each has.
    const LARGE: [(&str, usize); 3] = [
        ("doc.state.rows.", LIMIT - 1),
        ("doc.state.rows.102", 5),
        ("doc.state.big.", 9),
    ];

    /// Both ways name the same documents in the same order, whichever bound sends a listing
    /// on to the reader (hgl-ai#8090).
    #[tokio::test]
    async fn a_listing_past_its_bound_names_the_same_from_a_reader() {
        let (_server, hub, store) = state(&[]).await;
        fill(&store).await;
        for key in ["few.b", "few.a", "few.c"] {
            store.put(key, "1".into()).await.unwrap();
        }
        store.delete("few.a").await.unwrap();

        let small = [("doc.state.few.", 2), ("doc.state.none.", 0)];
        for (prefix, count) in LARGE.into_iter().chain(small) {
            let q = Prefix::new(prefix).unwrap();
            let bound = Beyond::Leave(NAMES_BYTES as usize);
            let batch = hub.direct_names(&q, bound, usize::MAX).await.unwrap();
            let one_batch = small.contains(&(prefix, count));
            assert_eq!(batch.is_some(), one_batch, "{prefix}");
            let keys = hub.doc_keys(prefix).await.unwrap();
            assert_eq!(keys.len(), count, "{prefix}");
            assert!(keys.is_sorted(), "{prefix}");
            let split = hub
                .direct_names(&q, Beyond::Split, usize::MAX)
                .await
                .unwrap();
            assert_eq!(split.as_ref(), Some(&keys), "{prefix}");
            let reader = hub.consumer_keys(prefix, &q).await.unwrap();
            assert_eq!(reader, keys, "{prefix}");
        }
        // Leaving a place for its size refuses no batch of the next.
        assert!(hub.fallback.lock().unwrap().is_empty());
    }

    /// What a listing under `place` notes where its reader is refused.
    fn reader_of(place: &str) -> String {
        format!("{API_PREFIX}.CONSUMER.CREATE.KV_doc_state.*.$KV.doc_state.{place}.>")
    }

    /// A reader refused for one filter leaves the others of the bucket theirs.
    #[tokio::test]
    async fn a_refused_reader_is_kept_to_its_filter() {
        let (server, hub, store) = state(&[&reader_of("rows")]).await;
        fill(&store).await;
        let mut stream = server.admin().get_stream("KV_doc_state").await.unwrap();
        let before = stream.info().await.unwrap().state.consumer_count;
        let rows = hub.doc_keys("doc.state.rows.").await.unwrap();
        assert_eq!(rows.len(), LIMIT - 1);
        assert_eq!(stream.info().await.unwrap().state.consumer_count, before);
        let refused = BTreeSet::from([reader_of("rows")]);
        assert_eq!(*hub.fallback.lock().unwrap(), refused);

        assert_eq!(hub.doc_keys("doc.state.big.").await.unwrap().len(), 9);
        let after = stream.info().await.unwrap().state.consumer_count;
        assert_eq!(after, before + 1, "the other prefix has a reader");
        assert_eq!(*hub.fallback.lock().unwrap(), refused);
    }

    /// An identity with the direct reads alone lists a large place as before, and one
    /// without `STREAM.INFO` too is told what it lacks (hgl-ai#8090).
    #[tokio::test]
    async fn a_large_listing_without_a_reader_stays_on_direct_reads() {
        let create = "JS.HUB.API.CONSUMER.CREATE.KV_doc_state.>";
        let pull = "JS.HUB.API.CONSUMER.MSG.NEXT.KV_doc_state.*";
        for denied in [create, pull] {
            let (_server, hub, store) = state(&[denied]).await;
            fill(&store).await;
            let refused = BTreeSet::from(["rows", "big"].map(reader_of));
            // The second time no reader is asked for.
            for _ in 0..2 {
                for (prefix, count) in LARGE {
                    let keys = hub.doc_keys(prefix).await.unwrap();
                    assert_eq!(keys.len(), count, "{prefix} without {denied}");
                    assert!(keys.is_sorted(), "{prefix} without {denied}");
                }
                let fallback = hub.fallback.lock().unwrap().clone();
                assert_eq!(fallback, refused);
            }
        }

        let info = "JS.HUB.API.STREAM.INFO.KV_doc_state";
        let (_server, hub, store) = state(&[create, info]).await;
        fill(&store).await;
        for _ in 0..2 {
            let keys = hub.doc_keys("doc.state.rows.").await;
            let Err(HubError::Denied { subject, .. }) = keys else {
                panic!("{keys:?}");
            };
            assert!(subject.contains(".CONSUMER.CREATE."), "{subject}");
        }
    }

    /// Without a reader too the names keep to the budget, and a listing past it stops there.
    #[tokio::test]
    async fn split_reads_stop_at_the_budget_of_names() {
        let (_server, hub, store) = state(&["JS.HUB.API.CONSUMER.CREATE.KV_doc_state.>"]).await;
        fill(&store).await;
        // Room for two names.
        let budget = 300;
        // `rows` ends in the list of subjects, before a value is read. `big` ends in its
        // first batch.
        for (prefix, read) in [("doc.state.rows.", 0), ("doc.state.big.", 2)] {
            let q = Prefix::new(prefix).unwrap();
            let values = AtomicU64::new(0);
            let count = |_: &str, _| {
                values.fetch_add(1, Ordering::Relaxed);
                Ok(())
            };
            let rows = hub.rows(&q, Beyond::Split, budget, count).await;
            assert_eq!(rows.unwrap_err(), KeyListing::over(), "{prefix}");
            assert_eq!(values.into_inner(), read, "{prefix}");
        }
        let hub = hub.with_key_listing_limit(budget);
        // The first finds that it has no reader, the others know it.
        for prefix in ["doc.state.rows.", "doc.state.rows.", "doc.state.big."] {
            let keys = hub.doc_keys(prefix).await;
            assert_eq!(keys, Err(KeyListing::over()), "{prefix}");
        }
        // The filter reaches all of `rows`, and only the names asked for count.
        let hub = hub.with_key_listing_limit(700);
        let some = hub.doc_keys("doc.state.rows.102").await.unwrap();
        assert_eq!(some.len(), 5);
        let all = hub.doc_keys("doc.state.rows.").await;
        assert_eq!(all, Err(KeyListing::over()));
    }

    /// A page that repeats subjects stands for names that are missing, also where none of
    /// those that it repeats is asked for (hgl-ai#8090).
    #[test]
    fn pages_that_overlap_are_no_whole_listing() {
        let page = |keys: &[&str]| Page {
            created: time::OffsetDateTime::UNIX_EPOCH,
            total: 4,
            state: Subjects {
                last_seq: 9,
                subjects: keys.iter().map(|k| (k.to_string(), 1)).collect(),
            },
        };
        // Room for the one name that is asked for.
        let budget = 200;
        let listed = || Listed::new(budget, |name: &str| name.starts_with("rows.2"));

        let mut whole = listed();
        assert_eq!(whole.add(page(&["rows.10", "rows.11"])), Ok(Step::More));
        assert_eq!(whole.add(page(&["rows.12", "rows.20"])), Ok(Step::Whole));
        assert_eq!(whole.names, BTreeSet::from(["rows.20".to_owned()]));

        for second in [["rows.10", "rows.11"], ["rows.11", "rows.12"]] {
            let mut broken = listed();
            assert_eq!(broken.add(page(&["rows.10", "rows.11"])), Ok(Step::More));
            assert_eq!(broken.add(page(&second)), Ok(Step::Broken), "{second:?}");
        }
        let mut short = listed();
        assert_eq!(short.add(page(&["rows.10", "rows.11"])), Ok(Step::More));
        assert_eq!(short.add(page(&[])), Ok(Step::Broken));
    }

    #[tokio::test]
    async fn an_info_denial_only_disables_split_reads() {
        let (_server, hub, store) = state(&[]).await;
        fill(&store).await;
        let info = format!("{API_PREFIX}.STREAM.INFO.KV_doc_state");
        // Inject the permission event that the connection callback records.
        let deny = || {
            hub.conn
                .denials
                .record(&format!("Permissions Violation for Publish to \"{info}\""))
        };
        let q = Prefix::new("doc.state.rows.").unwrap();
        deny();
        assert_eq!(
            hub.direct_names(&q, Beyond::Split, usize::MAX)
                .await
                .unwrap(),
            None
        );
        assert!(!hub.conn.denials.take(&info));
        assert!(hub.fallback.lock().unwrap().contains(&info));
        deny();
        assert_eq!(
            hub.direct_names(&q, Beyond::Split, usize::MAX)
                .await
                .unwrap(),
            None
        );
        // A second listing must never have attempted INFO.
        assert!(hub.conn.denials.take(&info));
        let q = Prefix::new("doc.state.none.").unwrap();
        assert_eq!(
            hub.direct_names(&q, Beyond::Split, usize::MAX)
                .await
                .unwrap(),
            Some(vec![])
        );
    }

    #[tokio::test]
    async fn bounded_rows_are_one_snapshot_read_a_page_at_a_time() {
        let layout = Layout::read(&crate::testing::data::contracts()).unwrap();
        let server = LaidOut::start(&layout, &["state"]).await;
        let hub = server
            .connect("state", Arc::new(crate::ScriptedClock::at_epoch()))
            .await
            .unwrap();
        let prefix = "doc.state.row.";
        // A bucket that nothing was written to.
        let none = hub.doc_rows(prefix, 2).await.unwrap();
        assert_eq!(none.count().await, 0);
        let store = server.admin().get_key_value(bucket("state")).await.unwrap();
        let mut stream = server.admin().get_stream("KV_doc_state").await.unwrap();
        let before = stream.info().await.unwrap().state.consumer_count;
        for key in ["f", "e", "d", "c", "b", "a"] {
            store.put(format!("row.{key}"), "1".into()).await.unwrap();
        }
        store.put("rows.a", "1".into()).await.unwrap();
        let bad = store.put("row.b", "invalid".into()).await.unwrap();
        store.delete("row.c").await.unwrap();

        // Written and deleted after the listing: the rows are still of its sequence.
        let mut rows = hub.doc_rows(prefix, 2).await.unwrap();
        let first = rows.next().await.unwrap().unwrap();
        store.put("row.d", "2".into()).await.unwrap();
        store.delete("row.e").await.unwrap();
        store.put("row.g", "2".into()).await.unwrap();
        let mut given = vec![first];
        while let Some(row) = rows.next().await {
            given.push(row.unwrap());
        }
        drop(rows);
        let names: Vec<_> = given.iter().map(DocRow::name).collect();
        assert_eq!(
            names,
            ["a", "b", "d", "e", "f"].map(|k| format!("{prefix}{k}"))
        );
        for (i, row) in given.iter().enumerate() {
            match row {
                DocRow::Doc(doc) => assert_eq!(doc.value, json!(1)),
                DocRow::Unread(unread) => {
                    assert_eq!((i, unread.revision), (1, Some(Revision(bad))));
                }
            }
        }

        // The last page is not read ahead: the bucket drops its revision meanwhile.
        let mut rows = hub.doc_rows(prefix, 2).await.unwrap();
        assert!(rows.next().await.unwrap().is_ok());
        for n in 0..=HISTORY {
            store.put("row.g", n.to_string().into()).await.unwrap();
        }
        let rest: Vec<_> = rows.collect().await;
        let (last, whole) = rest.split_last().unwrap();
        assert!(whole.iter().all(Result::is_ok));
        assert!(matches!(last, Err(HubError::Invalid(_))), "{last:?}");

        // A page larger than a batch, and a listing of more than one page of them.
        for i in 0..=LIMIT {
            store.put(format!("many.{i:04}"), "1".into()).await.unwrap();
        }
        let many = hub.doc_rows("doc.state.many.", usize::MAX).await.unwrap();
        let many: Vec<_> = many.map(Result::unwrap).collect().await;
        assert_eq!(many.len(), LIMIT + 1);
        assert!(many.is_sorted_by(|a, b| a.name() < b.name()));
        assert!(hub.fallback.lock().unwrap().is_empty());
        assert_eq!(stream.info().await.unwrap().state.consumer_count, before);

        // Without batches: the same rows, by a get of each.
        let subject = format!("{API_PREFIX}.DIRECT.GET.KV_doc_state");
        let batched = hub.doc_rows(prefix, 2).await.unwrap();
        let batched: Vec<_> = batched.map(Result::unwrap).collect().await;
        hub.fallback.lock().unwrap().insert(subject);
        let mut rows = hub.doc_rows(prefix, 1).await.unwrap();
        let mut single = Vec::new();
        while let Some(row) = rows.next().await {
            single.push(row.unwrap());
        }
        drop(rows);
        assert_eq!(single, batched);
        let rows = hub.doc_rows(prefix, 1).await.unwrap();
        store.delete("row.g").await.unwrap();
        let last = rows.collect::<Vec<_>>().await.pop().unwrap();
        assert_eq!(last, Err(crate::hub::moved("doc.state.row.g")));
    }

    #[tokio::test]
    async fn direct_prefixes_cross_both_limits_without_a_consumer() {
        let (server, hub, store) = state(&[]).await;
        let mut stream = server.admin().get_stream("KV_doc_state").await.unwrap();
        let before = stream.info().await.unwrap().state.consumer_count;

        assert!(hub.doc_list("doc.state.none.", 4).await.unwrap().is_empty());
        let (newest, large) = fill(&store).await;
        let rows = hub.doc_list("doc.state.rows.", 4).await.unwrap();
        assert_eq!(rows.len(), LIMIT - 1);
        assert_eq!(rows[0].revision, Revision(newest));
        assert_eq!(rows[0].value, Value::Null);
        assert_eq!(rows[1].value, json!(3));
        assert_eq!(rows.last().unwrap().value, json!(LIMIT));
        assert_eq!(
            hub.doc_list("doc.state.rows.102", 4).await.unwrap().len(),
            5
        );

        let big = hub.doc_list("doc.state.big.", 4).await.unwrap();
        assert_eq!(big.len(), 9);
        assert!(big.iter().all(|d| d.value == large));

        // The ninth key comes after the byte boundary. A newer write
        // must not replace it when resuming an older snapshot.
        let at = big[8].revision.0;
        store.put("big.8", "0".into()).await.unwrap();
        let query = Prefix::new("doc.state.big.").unwrap();
        let subject = format!("{API_PREFIX}.DIRECT.GET.{}", query.stream);
        let mut revisions = Vec::new();
        let mut take = |m: Reply| {
            revisions.push(number(m.headers.as_ref().unwrap(), header::NATS_SEQUENCE)?);
            Ok(())
        };
        let whole = hub
            .conn
            .batch(&subject, &[query.filter], at, Beyond::Split, &mut take)
            .await
            .unwrap();
        assert!(whole);
        assert_eq!(
            revisions,
            big.iter().map(|d| d.revision.0).collect::<Vec<_>>()
        );

        store.put("bad.x", "invalid".into()).await.unwrap();
        assert!(matches!(
            hub.doc_list("doc.state.bad.", 4).await,
            Err(HubError::Invalid(_))
        ));
        assert!(hub.fallback.lock().unwrap().is_empty());
        assert_eq!(stream.info().await.unwrap().state.consumer_count, before);
    }
}
