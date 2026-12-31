//! NATS ADR-31, multi-subject direct get (server 2.11). A wildcard counts
//! once per matching subject, even with a smaller batch. On 413 list those
//! subjects at one stream sequence and ask for them by name at that sequence.
//! Like all historical KV reads this requires the revisions to be retained.

use super::*;
use async_nats::{Message as Reply, header};
use serde::Deserialize;
use serde_json::json;
use std::collections::BTreeMap;

const LIMIT: usize = 1024;
// Without max_bytes the server uses max_pending (default 64 MiB). Bound
// bursts well below that. Even the message crossing the limit is delivered.
const BYTES: usize = 4 * 1024 * 1024;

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
    pub(super) async fn direct<T: Send>(
        &self,
        q: &Prefix<'_>,
        decode: impl Fn(String, Reply) -> Result<T> + Sync,
    ) -> Result<Option<Vec<T>>> {
        let subject = format!("{API_PREFIX}.DIRECT.GET.{}", q.stream);
        if self.fallback.lock().unwrap().get(&subject) == Some(&true) {
            return Ok(None);
        }
        let conn = &self.conn;
        let supported = conn.client.is_server_compatible(2, 11, 0);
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
        let result = if !supported {
            Err(HubError::Invalid("batch reads need NATS 2.11".into()))
        } else if conn.check_read(&format!("doc.{}.>", q.unit)).is_err() {
            Err(conn.denial(&subject))
        } else {
            conn.guarded(&subject, conn.snapshot(q, &subject, &mut take))
                .await
        };
        if let Err(e) = result {
            // A lost reply or a moving directory must not turn batching off.
            let refused = !supported || matches!(e, HubError::Denied { .. } | HubError::NoRoute(_));
            if self
                .fallback
                .lock()
                .unwrap()
                .insert(subject.clone(), refused)
                .is_none()
            {
                tracing::warn!(%subject, "using a consumer for document reads: {e}");
            }
            return Ok(None);
        }
        rows.into_values()
            .flatten()
            .collect::<Result<_>>()
            .map(Some)
    }
}

fn incomplete() -> HubError {
    HubError::Invalid("incomplete batch direct get".into())
}

#[derive(Deserialize)]
struct Page {
    total: usize,
    state: Subjects,
}

#[derive(Deserialize)]
struct Subjects {
    last_seq: u64,
    subjects: HashMap<String, u64>,
}

impl Conn {
    async fn snapshot(
        &self,
        q: &Prefix<'_>,
        subject: &str,
        take: &mut (impl FnMut(Reply) -> Result<()> + Send),
    ) -> Result<()> {
        if self
            .batch(subject, std::slice::from_ref(&q.filter), 0, take)
            .await?
        {
            return Ok(());
        }

        // STREAM.INFO pages use offsets, not cursors. Reject a moving
        // directory, or a key lost to retention between INFO and GET.
        let info = format!("STREAM.INFO.{}", q.stream);
        let mut at = 0;
        let mut names = BTreeSet::new();
        loop {
            let request = json!({"subjects_filter": q.filter, "offset": names.len()});
            let page: Page = self
                .js
                .request(info.clone(), &request)
                .await
                .map_err(|e| self.failed("listing KV subjects", e))?;
            if at != 0 && at != page.state.last_seq {
                return Err(incomplete());
            }
            at = page.state.last_seq;
            let before = names.len();
            names.extend(page.state.subjects.into_keys());
            if names.len() == page.total && at != 0 {
                break;
            }
            if names.len() <= before || names.len() > page.total {
                return Err(incomplete());
            }
        }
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
            if !self.batch(subject, chunk, at, &mut found).await? || !missing.is_empty() {
                return Err(incomplete());
            }
        }
        Ok(())
    }

    /// False only for a wildcard that matched too many subjects.
    async fn batch(
        &self,
        subject: &str,
        names: &[String],
        mut at: u64,
        take: &mut (impl FnMut(Reply) -> Result<()> + Send),
    ) -> Result<bool> {
        let mut seq = 0;
        let mut left = None;
        loop {
            let body = json!({"multi_last": names, "batch": LIMIT, "max_bytes": BYTES,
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
                        at = end;
                        seq = last.checked_add(1).ok_or_else(incomplete)?;
                        break;
                    }
                    Some(503) => return Err(HubError::NoRoute(subject.to_owned())),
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
    async fn direct_prefixes_cross_both_limits_without_a_consumer() {
        let layout = Layout::read(&crate::testing::data::contracts()).unwrap();
        let server = LaidOut::start(&layout, &["state"]).await;
        let hub = server
            .connect("state", Arc::new(crate::ScriptedClock::at_epoch()))
            .await
            .unwrap();
        let store = server.admin().get_key_value(bucket("state")).await.unwrap();
        let mut stream = server.admin().get_stream("KV_doc_state").await.unwrap();
        let before = stream.info().await.unwrap().state.consumer_count;

        assert!(hub.doc_list("doc.state.none.", 4).await.unwrap().is_empty());
        for i in (0..=LIMIT).rev() {
            store
                .put(format!("rows.{i:04}"), i.to_string().into())
                .await
                .unwrap();
        }
        let newest = store.put("rows.0000", "null".into()).await.unwrap();
        store.delete("rows.0001").await.unwrap();
        store.purge("rows.0002").await.unwrap();
        let rows = hub.doc_list("doc.state.rows.", 4).await.unwrap();
        assert_eq!(rows.len(), LIMIT - 1);
        assert_eq!(rows[0].revision, Revision(newest));
        assert_eq!(rows[0].value, Value::Null);
        assert_eq!(rows[1].value, json!(3));
        assert_eq!(rows.last().unwrap().value, json!(LIMIT));
        assert_eq!(hub.doc_keys("doc.state.rows.102").await.unwrap().len(), 5);

        let large = json!("x".repeat(BYTES / 8));
        for i in 0..9 {
            store
                .put(format!("big.{i}"), large.to_string().into())
                .await
                .unwrap();
        }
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
            .batch(&subject, &[query.filter], at, &mut take)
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
