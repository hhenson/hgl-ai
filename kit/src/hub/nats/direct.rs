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
}

impl NatsHub {
    fn refused_batch(&self, subject: &str, reason: impl std::fmt::Display) {
        if self.fallback.lock().unwrap().insert(subject.to_owned()) {
            tracing::warn!(%subject, "using a consumer for document reads: {reason}");
        }
    }

    /// `None`: ask a consumer. The hub refuses the batch, or the place is beyond it.
    pub(super) async fn direct<T: Send>(
        &self,
        q: &Prefix<'_>,
        beyond: Beyond,
        decode: impl Fn(String, Reply) -> Result<T> + Sync,
    ) -> Result<Option<Vec<T>>> {
        let subject = format!("{API_PREFIX}.DIRECT.GET.{}", q.stream);
        if self.fallback.lock().unwrap().contains(&subject) {
            return Ok(None);
        }
        let conn = &self.conn;
        if !conn.client.is_server_compatible(2, 11, 0) {
            self.refused_batch(&subject, "batch reads need NATS 2.11");
            return Ok(None);
        }
        if conn.check_read(&format!("doc.{}.>", q.unit)).is_err() {
            self.refused_batch(&subject, conn.denial(&subject));
            return Ok(None);
        }

        let bytes = match beyond {
            Beyond::Split => BYTES,
            Beyond::Leave(bytes) => bytes,
        };
        let mut split = false;
        let mut retries = REOPENS;
        loop {
            let mut rows = BTreeMap::new();
            let mut take = |m: Reply| {
                let key = original(&m)?.strip_prefix(&q.stem).ok_or_else(incomplete)?;
                if key.starts_with(q.keys) {
                    let name = format!("doc.{}.{key}", q.unit);
                    let row = is_put(m.headers.as_ref()).then(|| decode(name.clone(), m));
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
                    let directory = conn.directory(q, &info).await?;
                    conn.read_directory(q, &subject, directory, &mut take)
                        .await?;
                    Ok(true)
                };
                read.await
            } else {
                let batch = conn.batch(
                    &subject,
                    std::slice::from_ref(&q.filter),
                    0,
                    bytes,
                    &mut take,
                );
                conn.guarded(&subject, batch).await
            };
            match result {
                Ok(true) => {
                    return rows
                        .into_values()
                        .flatten()
                        .collect::<Result<_>>()
                        .map(Some);
                }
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
                // A broken batch or a moving directory can only be replaced
                // by another snapshot. Independent gets would mix revisions.
                Err(HubError::Invalid(_)) if retries > 0 => retries -= 1,
                Err(e) => return Err(e),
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

/// One directory and the bucket life in which its sequences have meaning.
/// A file restore can keep the creation time but requires a reconnect.
struct Directory {
    created: time::OffsetDateTime,
    line: u64,
    at: u64,
    names: BTreeSet<String>,
}

impl Conn {
    async fn directory(&self, q: &Prefix<'_>, info: &str) -> Result<Directory> {
        self.filtered_directory(&q.stream, &q.filter, info)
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
            .filtered_directory(stream, filter, &info)
            .await?
            .map(|d| d.names))
    }

    async fn filtered_directory(
        &self,
        stream: &str,
        filter: &str,
        info: &str,
    ) -> Result<Option<Directory>> {
        let api = format!("STREAM.INFO.{stream}");
        let line = connects(self);
        let mut cut = None;
        let mut names = BTreeSet::new();
        loop {
            // STREAM.INFO pages use offsets. They must describe the same state.
            let request = json!({"subjects_filter": filter, "offset": names.len()});
            let page: Page = self
                .guarded(info, async {
                    self.js
                        .request(api.clone(), &request)
                        .await
                        .map_err(|e| self.failed("listing KV subjects", e))
                })
                .await?;
            let now = (page.created, page.state.last_seq, page.total);
            if line != connects(self) || cut.replace(now).is_some_and(|was| was != now) {
                return Ok(None);
            }
            let before = names.len();
            names.extend(page.state.subjects.into_keys());
            if names.len() == page.total && page.state.last_seq != 0 {
                return Ok(Some(Directory {
                    created: page.created,
                    line,
                    at: page.state.last_seq,
                    names,
                }));
            }
            if names.len() <= before || names.len() > page.total {
                return Ok(None);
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
        let Directory {
            created,
            line,
            at,
            names,
        } = directory;
        let names: Vec<_> = names
            .into_iter()
            .filter(|name| {
                name.strip_prefix(&q.stem)
                    .is_some_and(|key| key.starts_with(q.keys))
            })
            .collect();
        for chunk in names.chunks(LIMIT) {
            let mut missing: BTreeSet<_> = chunk.iter().map(String::as_str).collect();
            let mut found = |m: Reply| {
                if !missing.remove(original(&m)?) {
                    return Err(incomplete());
                }
                take(m)
            };
            let batch = self.batch(subject, chunk, at, BYTES, &mut found);
            if !self.guarded(subject, batch).await? || !missing.is_empty() {
                return Err(incomplete());
            }
        }
        let after = self.stream_info(&q.stream).await?;
        if line != connects(self) || created != after.created {
            return Err(incomplete());
        }
        Ok(())
    }

    /// False if the initial wildcard needs more than a single reply batch.
    async fn batch(
        &self,
        subject: &str,
        names: &[String],
        at: u64,
        bytes: usize,
        take: &mut (impl FnMut(Reply) -> Result<()> + Send),
    ) -> Result<bool> {
        let mut seq = 0;
        let mut left = None;
        loop {
            let body = json!({"multi_last": names, "batch": LIMIT, "max_bytes": bytes,
                "seq": seq, "up_to_seq": at});
            let inbox = self.client.new_inbox();
            let mut replies = self
                .client
                .subscribe(inbox.clone())
                .await
                .map_err(|e| self.failed("subscribing for a batch", e))?;
            self.client
                .publish_with_reply(subject.to_owned(), inbox, body.to_string().into())
                .await
                .map_err(|e| self.failed("asking for a batch", e))?;
            let mut last = 0;
            loop {
                let m = tokio::time::timeout(SIGNAL_WAIT, replies.next())
                    .await
                    .map_err(|_| self.away(format!("no batch reply on {subject}")))?
                    .ok_or_else(incomplete)?;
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
                    Some(503) if at == 0 && last == 0 => {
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
        let directory = hub.conn.directory(&q, &info).await.unwrap();

        // The same stream files and creation time, but a new connection.
        server.while_stopped(|_| {}).await;
        assert_eq!(
            hub.conn.stream_info(&q.stream).await.unwrap().created,
            directory.created
        );
        let result = hub
            .conn
            .read_directory(&q, &subject, directory, &mut |_| Ok(()))
            .await;
        assert_eq!(result, Err(incomplete()));

        // The same connection, names and sequences, but a new stream.
        let directory = hub.conn.directory(&q, &info).await.unwrap();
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
            let name = |name, _| Ok(name);
            let bound = Beyond::Leave(NAMES_BYTES as usize);
            let batch = hub.direct(&q, bound, name).await.unwrap();
            let one_batch = small.contains(&(prefix, count));
            assert_eq!(batch.is_some(), one_batch, "{prefix}");
            let keys = hub.doc_keys(prefix).await.unwrap();
            assert_eq!(keys.len(), count, "{prefix}");
            assert!(keys.is_sorted(), "{prefix}");
            let split = hub.direct(&q, Beyond::Split, name).await.unwrap();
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
        deny();
        assert_eq!(
            hub.doc_list("doc.state.rows.", 64).await.unwrap().len(),
            LIMIT - 1
        );
        assert!(!hub.conn.denials.take(&info));
        assert!(hub.fallback.lock().unwrap().contains(&info));
        deny();
        assert_eq!(
            hub.doc_list("doc.state.rows.", 64).await.unwrap().len(),
            LIMIT - 1
        );
        // A second listing must never have attempted INFO.
        assert!(hub.conn.denials.take(&info));
        let q = Prefix::new("doc.state.none.").unwrap();
        assert_eq!(
            hub.direct(&q, Beyond::Split, |name, _| Ok(name))
                .await
                .unwrap(),
            Some(vec![])
        );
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
        let some = hub.doc_list("doc.state.rows.102", 4).await.unwrap();
        assert_eq!(some.len(), 5);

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
            .batch(&subject, &[query.filter], at, BYTES, &mut take)
            .await
            .unwrap();
        assert!(whole);
        assert_eq!(
            revisions,
            big.iter().map(|d| d.revision.0).collect::<Vec<_>>()
        );

        store.put("bad.x", "invalid".into()).await.unwrap();
        assert_eq!(
            hub.doc_keys("doc.state.bad.").await.unwrap(),
            ["doc.state.bad.x"]
        );
        assert!(matches!(
            hub.doc_list("doc.state.bad.", 4).await,
            Err(HubError::Invalid(_))
        ));
        assert!(hub.fallback.lock().unwrap().is_empty());
        assert_eq!(stream.info().await.unwrap().state.consumer_count, before);
    }
}
