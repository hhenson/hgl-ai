//! Release replies, reconciled rather than assumed single (§12.6 step 7, FORGE-11; #836).
//!
//! A send is stored with the time of each request before the request. A retry first waits out
//! the request's time limit. A complete scan of the marker that began after the last request's
//! time plus that limit settles the send: it keeps the oldest copy of the stored reply and
//! deletes the other marked comments.
//! An incomplete scan settles nothing. While the item is open, every pass applies the same rule
//! again; once it closes, one final scan is owed a day after the close, with no age limit.

use std::collections::BTreeMap;
use std::time::Duration;

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use super::public::ReleasePublicPort;
use super::store::ReleaseLease;
use crate::{Result, invalid};

/// How long one reply request may still land after it was sent. A retry waits this out.
pub const REQUEST_LIMIT: Duration = Duration::from_secs(60);
/// FORGE-11: the final scan is due this long after the item closes.
pub const FINAL_SCAN_AFTER: Duration = Duration::from_secs(24 * 60 * 60);
/// Most requests stored for one reply; past it the reply alerts and stops sending.
pub const MAX_REQUESTS: usize = 5;

/// One release reply on a public item (FORGE-11's marked write).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReplyRecord {
    /// Public issue or pull request number.
    pub number: u64,
    /// Reply kind; part of the marker (`released`).
    pub kind: String,
    /// The attempt whose release this reply names.
    pub attempt: String,
    /// The full body posted, marker included.
    pub body: String,
    /// RFC 3339 time of each request, stored before the request is sent.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub requests: Vec<String>,
    /// The matching comment kept by the last complete scan, if any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kept: Option<u64>,
    /// Retries have ended (a complete scan after the last request's limit found the reply).
    #[serde(default)]
    pub settled: bool,
    /// When the item closed, once seen closed; the final scan is due a day later.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub closed_at: Option<String>,
}

impl ReplyRecord {
    pub fn validate(&self) -> Result<()> {
        if self.kind.is_empty() || !self.kind.chars().all(|c| c.is_ascii_lowercase()) {
            return Err(invalid("release reply has an invalid kind"));
        }
        super::promote::check_attempt_id(&self.attempt)?;
        for t in self.requests.iter().chain(self.closed_at.iter()) {
            parse_time(t)?;
        }
        Ok(())
    }
}

/// The marker naming one logical reply: the origin and the reply's kind, not what it names.
pub fn marker(repo: &str, number: u64, kind: &str) -> String {
    format!("<!-- hgl-ai:gh:{repo}#{number}:{kind} -->")
}

pub(crate) fn parse_time(t: &str) -> Result<DateTime<Utc>> {
    DateTime::parse_from_rfc3339(t)
        .map(|d| d.with_timezone(&Utc))
        .map_err(|_| invalid("release record holds an invalid time"))
}

fn after(t: &str, d: Duration) -> Result<DateTime<Utc>> {
    Ok(parse_time(t)? + chrono::Duration::from_std(d).map_err(|_| invalid("duration overflow"))?)
}

/// What a pass owes for one reply after reconciling it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReplyNext {
    /// Nothing now; look again on a later pass.
    Wait,
    /// No reply is visible after the last request's limit: store a request time, then send.
    Send,
    /// The final scan ran; the reply can leave the record.
    Done,
}

/// Reconcile one reply at `now` (scripted in tests). Deletes twins under `lease`.
pub async fn reconcile(
    port: &dyn ReleasePublicPort,
    lease: &ReleaseLease,
    repo: &str,
    author: &str,
    reply: &mut ReplyRecord,
    now: DateTime<Utc>,
) -> Result<ReplyNext> {
    let mark = marker(repo, reply.number, &reply.kind);

    if reply.settled {
        // Settling ended the retries, not the cleaning. The item's state is read every pass:
        // one reopened before its final scan goes back to the open-item scans.
        let state = port.item_state(repo, reply.number).await?;
        if state.open {
            reply.closed_at = None;
        } else {
            // A reclosure between passes restarts the day. Only the current
            // timestamp can establish when the final scan is due.
            reply.closed_at = state.closed_at.filter(|t| parse_time(t).is_ok());
            let Some(closed) = &reply.closed_at else {
                return Ok(ReplyNext::Wait);
            };
            if now < after(closed, FINAL_SCAN_AFTER)? {
                return Ok(ReplyNext::Wait);
            }
        }
        if !keep_oldest(port, lease, repo, author, &mark, reply).await? {
            // Keep repair owed without retrying the POST or blocking later records.
            reply.kept = None;
            tracing::warn!(%repo, number = reply.number, attempt = %reply.attempt,
                "settled release reply missing or changed, restore the recorded body");
            return Ok(ReplyNext::Wait);
        }
        return Ok(if state.open {
            ReplyNext::Wait
        } else {
            ReplyNext::Done
        });
    }

    if let Some(last) = reply.requests.last()
        && now < after(last, REQUEST_LIMIT)?
    {
        return Ok(ReplyNext::Wait);
    }
    // The scan begins now, which is after the last request's time plus its limit.
    let found = keep_oldest(port, lease, repo, author, &mark, reply).await?;
    if found {
        reply.settled = true;
        return Ok(ReplyNext::Wait);
    }
    if reply.requests.len() >= MAX_REQUESTS {
        return Err(invalid(format!(
            "release reply on {repo}#{} not visible after {MAX_REQUESTS} requests",
            reply.number
        )));
    }
    Ok(ReplyNext::Send)
}

/// Only the stored body proves which release and attempt the reply names. Leave stale
/// markers in place until a correct copy is visible. Validate the scan before deleting.
async fn keep_oldest(
    port: &dyn ReleasePublicPort,
    lease: &ReleaseLease,
    repo: &str,
    author: &str,
    mark: &str,
    reply: &mut ReplyRecord,
) -> Result<bool> {
    let comments = port.comments(repo, reply.number).await?;
    // Overlapping pages can include the same ID twice, possibly across an edit.
    let mut by_id = BTreeMap::new();
    for comment in &comments {
        if let Some(previous) = by_id.insert(comment.id, comment)
            && previous != comment
        {
            return Err(invalid("inconsistent comment across release reply pages"));
        }
    }
    by_id.retain(|_, c| c.author == author && c.body.contains(mark));
    let mut oldest = None;
    for comment in by_id.values().filter(|c| c.body == reply.body) {
        let key = (parse_time(&comment.created_at)?, comment.id);
        if oldest.is_none_or(|current| key < current) {
            oldest = Some(key);
        }
    }
    let Some((_, kept)) = oldest else {
        return Ok(false);
    };
    by_id.remove(&kept);
    for id in by_id.into_keys() {
        lease.confirm("deleting a duplicate release reply").await?;
        port.delete_comment(repo, id).await?;
    }
    reply.kept = Some(kept);
    Ok(true)
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use super::*;
    use crate::release_back::{
        checks::WorkflowRun,
        port::BoxFuture,
        public::{ItemState, PublicComment},
        store::{MemoryReleaseStore, ReleaseStore},
    };

    struct Scan {
        rows: Vec<PublicComment>,
        deleted: Mutex<Vec<u64>>,
        state: ItemState,
    }

    impl Scan {
        fn open(rows: Vec<PublicComment>) -> Self {
            Self {
                rows,
                deleted: Mutex::default(),
                state: ItemState {
                    open: true,
                    closed_at: None,
                },
            }
        }

        async fn run(&self, reply: &mut ReplyRecord, time: &str) -> Result<ReplyNext> {
            let store = MemoryReleaseStore::default();
            let lease = store.acquire_release_lease("alpha", "test", None).await?;
            let next = reconcile(self, &lease, "alpha", "app", reply, parse_time(time)?).await;
            lease.release().await?;
            next
        }
    }

    impl ReleasePublicPort for Scan {
        fn runs_at<'a>(
            &'a self,
            _: &'a str,
            _: &'a str,
        ) -> BoxFuture<'a, Result<Vec<WorkflowRun>>> {
            unreachable!()
        }
        fn post_comment<'a>(&'a self, _: &'a str, _: u64, _: &'a str) -> BoxFuture<'a, Result<()>> {
            unreachable!()
        }
        fn comments<'a>(&'a self, _: &'a str, _: u64) -> BoxFuture<'a, Result<Vec<PublicComment>>> {
            Box::pin(async { Ok(self.rows.clone()) })
        }
        fn delete_comment<'a>(&'a self, _: &'a str, id: u64) -> BoxFuture<'a, Result<()>> {
            Box::pin(async move {
                self.deleted.lock().unwrap().push(id);
                Ok(())
            })
        }
        fn item_state<'a>(&'a self, _: &'a str, _: u64) -> BoxFuture<'a, Result<ItemState>> {
            Box::pin(async { Ok(self.state.clone()) })
        }
    }

    const NOW: &str = "2026-12-02T01:00:00Z";

    fn reply() -> ReplyRecord {
        ReplyRecord {
            number: 7,
            kind: "released".into(),
            attempt: "a1".into(),
            body: format!(
                "Released in abc (alpha release attempt a1).\n\n{}",
                marker("alpha", 7, "released")
            ),
            requests: vec!["2026-12-01T00:00:00Z".into()],
            kept: None,
            settled: false,
            closed_at: None,
        }
    }

    fn comment(id: u64, at: &str) -> PublicComment {
        PublicComment {
            id,
            author: "app".into(),
            created_at: at.into(),
            body: reply().body,
        }
    }

    #[tokio::test]
    async fn overlapping_pages_never_delete_the_kept_id_or_delete_a_twin_twice() {
        let original = comment(41, "2026-12-01T00:00:00Z");
        let mut scan = Scan::open(vec![original.clone(), original]);
        let mut record = reply();
        scan.run(&mut record, NOW).await.unwrap();
        assert!(record.settled);
        assert_eq!(record.kept, Some(41));
        assert!(scan.deleted.lock().unwrap().is_empty());

        scan.rows.extend([comment(42, NOW), comment(42, NOW)]);
        scan.run(&mut record, NOW).await.unwrap();
        assert_eq!(record.kept, Some(41));
        assert_eq!(*scan.deleted.lock().unwrap(), [42]);
    }

    #[tokio::test]
    async fn inconsistent_pages_or_invalid_times_cannot_settle_or_delete() {
        let mut edited = comment(41, NOW);
        edited.body.clear();
        for bad in [edited, comment(43, "invalid")] {
            let scan = Scan::open(vec![comment(41, NOW), comment(42, NOW), bad]);
            let mut record = reply();
            assert!(scan.run(&mut record, NOW).await.is_err());
            assert_eq!(record, reply());
            assert!(scan.deleted.lock().unwrap().is_empty());
        }
    }

    #[tokio::test]
    async fn retries_wait_from_the_stored_request_and_exhaustion_still_scans() {
        let mut record = reply();
        record.requests = vec!["2026-12-01T00:01:15Z".into()];
        let mut scan = Scan::open(vec![]);
        for time in ["2026-12-01T00:01:20Z", "2026-12-01T00:02:14Z"] {
            assert_eq!(scan.run(&mut record, time).await.unwrap(), ReplyNext::Wait);
        }
        assert_eq!(
            scan.run(&mut record, "2026-12-01T00:02:16Z").await.unwrap(),
            ReplyNext::Send
        );
        record.requests = vec!["2026-12-01T00:01:15Z".into(); MAX_REQUESTS];
        assert!(scan.run(&mut record, NOW).await.is_err());
        scan.rows.push(comment(41, NOW));
        assert_eq!(scan.run(&mut record, NOW).await.unwrap(), ReplyNext::Wait);
        assert!(record.settled);
        assert_eq!(record.kept, Some(41));
    }

    #[tokio::test]
    async fn only_the_recorded_release_can_settle_and_displace_a_retry() {
        let mut original = comment(41, "2026-12-01T00:00:00Z");
        original.body = marker("alpha", 7, "released");
        let mut scan = Scan::open(vec![original]);
        let mut record = reply();
        assert_eq!(scan.run(&mut record, NOW).await.unwrap(), ReplyNext::Send);
        assert!(!record.settled);
        assert!(scan.deleted.lock().unwrap().is_empty());

        let mut outsider = comment(40, "2026-11-30T00:00:00Z");
        outsider.author = "outsider".into();
        scan.rows.extend([comment(42, NOW), outsider]);
        scan.run(&mut record, NOW).await.unwrap();
        assert!(record.settled);
        assert_eq!(record.kept, Some(42));
        assert_eq!(*scan.deleted.lock().unwrap(), [41]);
    }

    #[tokio::test]
    async fn a_settled_reply_needs_a_correct_copy_on_open_and_final_scans() {
        let mut record = reply();
        let mut scan = Scan::open(vec![comment(41, NOW)]);
        scan.run(&mut record, NOW).await.unwrap();
        assert!(record.settled);
        assert_eq!(record.kept, Some(41));
        let requests = record.requests.clone();

        scan.rows[0].body = marker("alpha", 7, "released");
        assert_eq!(scan.run(&mut record, NOW).await.unwrap(), ReplyNext::Wait);
        assert_eq!(record.kept, None);
        assert!(record.settled);
        scan.state = ItemState {
            open: false,
            closed_at: Some(NOW.into()),
        };
        let due = "2026-12-03T01:00:00Z";
        scan.rows.push(PublicComment {
            id: 42,
            ..scan.rows[0].clone()
        });
        assert_eq!(scan.run(&mut record, due).await.unwrap(), ReplyNext::Wait);
        assert_eq!(record.kept, None);
        assert!(record.settled);
        assert_eq!(record.requests, requests);
        assert!(scan.deleted.lock().unwrap().is_empty());

        scan.rows[1].body = record.body.clone();
        assert_eq!(scan.run(&mut record, due).await.unwrap(), ReplyNext::Done);
        assert_eq!(record.kept, Some(42));
        assert_eq!(*scan.deleted.lock().unwrap(), [41]);
    }

    #[tokio::test]
    async fn oldest_uses_the_instant_then_the_id_in_either_order() {
        for (at, kept) in [
            ("2026-12-01T01:00:00+02:00", 42),
            ("2026-12-01T02:00:00+02:00", 41),
        ] {
            let mut rows = vec![comment(41, "2026-12-01T00:00:00Z"), comment(42, at)];
            for _ in 0..2 {
                let scan = Scan::open(rows.clone());
                let mut record = reply();
                scan.run(&mut record, NOW).await.unwrap();
                assert_eq!(record.kept, Some(kept));
                assert_eq!(
                    *scan.deleted.lock().unwrap(),
                    [if kept == 42 { 41 } else { 42 }]
                );
                rows.reverse();
            }
        }
    }

    #[tokio::test]
    async fn an_unconfirmed_close_cannot_retire_the_record_on_an_old_deadline() {
        for unknown in [None, Some("invalid".into())] {
            let mut record = reply();
            record.settled = true;
            record.kept = Some(41);
            record.closed_at = Some("2026-12-01T00:00:00Z".into());
            let mut scan = Scan::open(vec![comment(41, "2026-12-01T00:00:00Z")]);
            scan.state = ItemState {
                open: false,
                closed_at: unknown,
            };
            assert_eq!(scan.run(&mut record, NOW).await.unwrap(), ReplyNext::Wait);
            scan.state.closed_at = Some(NOW.into());
            scan.rows.push(comment(42, "2026-12-02T02:00:00Z"));
            assert_eq!(
                scan.run(&mut record, "2026-12-03T00:59:59Z").await.unwrap(),
                ReplyNext::Wait
            );
            assert!(scan.deleted.lock().unwrap().is_empty());
            assert_eq!(
                scan.run(&mut record, "2026-12-03T01:00:00Z").await.unwrap(),
                ReplyNext::Done
            );
            assert_eq!(*scan.deleted.lock().unwrap(), [42]);
        }
    }
}
