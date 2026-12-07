//! Release replies, reconciled rather than assumed single (§12.6 step 7, FORGE-11; #836).
//!
//! A send is stored with the time of each request before the request. A retry first waits out
//! the request's time limit. A complete scan of the marker that began after the last request's
//! time plus that limit settles the send: it keeps the oldest marked reply and deletes the others.
//! An incomplete scan settles nothing. While the item is open, every pass applies the same rule
//! again; once it closes, one final scan is owed a day after the close, with no age limit.

use std::time::Duration;

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use super::public::{PublicComment, ReleasePublicPort};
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
    /// The kept comment, once a complete scan found one.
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

/// Comments by `author` that carry this reply's marker, oldest first.
fn marked<'a>(comments: &'a [PublicComment], author: &str, marker: &str) -> Vec<&'a PublicComment> {
    let mut out: Vec<&PublicComment> = comments
        .iter()
        .filter(|c| c.author == author && c.body.contains(marker))
        .collect();
    out.sort_by(|a, b| (&a.created_at, a.id).cmp(&(&b.created_at, b.id)));
    out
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
            keep_oldest(port, lease, repo, author, &mark, reply).await?;
            return Ok(ReplyNext::Wait);
        }
        // The final scan is due a day after the closure the provider reports now: an item
        // reopened and closed again between passes restarts the day.
        let closed = state
            .closed_at
            .filter(|t| parse_time(t).is_ok())
            .or_else(|| reply.closed_at.clone())
            .unwrap_or_else(|| now.to_rfc3339());
        reply.closed_at = Some(closed.clone());
        if now < after(&closed, FINAL_SCAN_AFTER)? {
            return Ok(ReplyNext::Wait);
        }
        // The owed final scan: complete, and begun at or after the due time.
        keep_oldest(port, lease, repo, author, &mark, reply).await?;
        return Ok(ReplyNext::Done);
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

/// One complete scan: keep the oldest marked reply, delete the others, record the kept one.
/// Returns whether a marked reply exists. An error is an incomplete scan and settles nothing.
async fn keep_oldest(
    port: &dyn ReleasePublicPort,
    lease: &ReleaseLease,
    repo: &str,
    author: &str,
    mark: &str,
    reply: &mut ReplyRecord,
) -> Result<bool> {
    let comments = port.comments(repo, reply.number).await?;
    let found = marked(&comments, author, mark);
    let Some(oldest) = found.first() else {
        return Ok(false);
    };
    for twin in &found[1..] {
        lease.confirm("deleting a duplicate release reply").await?;
        port.delete_comment(repo, twin.id).await?;
    }
    reply.kept = Some(oldest.id);
    Ok(true)
}
