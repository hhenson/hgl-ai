//! The owner channel (docs/owner.md): questions, conversations and status reports
//! between the agents and the owner, and the controller's decision log.
//!
//! - [`model`]: the thread record of `HGL_THREADS`.
//! - [`event`]: the events of `HGL_OWNER` and the fold the console applies to them.
//! - The functions below are the operations the command line (agents) and the console
//!   (the owner) use. Agents publish on `hgl.console.>`. The console folds its own and
//!   Slack's owner events and is the only writer of `HGL_THREADS` (OWN-5).

pub mod digest;
pub mod event;
pub mod model;

use std::time::Duration;

use hgl_ai_bus::{Bus, BusError, MAX_NOTE_BYTES, StreamMsg};
use hgl_ai_proto::{STREAM_OWNER, Seat, utc_now_stamp};

pub use event::{
    Ask, Body, DiskAlert, EVENT_VERSION, Effects, Event, Origin, Refused, ReviewCheckpoint, Status,
    disk_alert, fold,
};
pub use model::{
    Answer, Choice, Message, Priority, QOption, Thread, ThreadKind, ThreadState, check_id, new_id,
    parse_issue,
};

pub use hgl_ai_proto::KEY_DECISIONS;
/// Lines of `decisions.log` kept; the owning issues hold the full text.
pub const DECISIONS_KEEP: usize = 2000;
/// A `decisions.log` line at most (bytes): `decision add` refuses a longer one, and an
/// answer's line is shortened, marked; the thread and the issue hold the whole ruling.
pub const DECISION_LINE_MAX: usize = 16 << 10;
/// The console's durable feed over `HGL_OWNER`.
pub const FEED: &str = "console";

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error(transparent)]
    Bus(#[from] BusError),
    #[error("{0}")]
    Invalid(String),
}

pub type Result<T> = std::result::Result<T, Error>;

fn invalid(m: impl Into<String>) -> Error {
    Error::Invalid(m.into())
}

fn sender_ok(s: &Seat) -> Result<()> {
    if s.is_reserved() {
        return Err(invalid(format!("{s} is not a seat that can post")));
    }
    Ok(())
}

async fn publish(bus: &Bus, ev: &Event) -> Result<u64> {
    let payload = serde_json::to_vec(ev).map_err(|e| invalid(e.to_string()))?;
    Ok(bus
        .publish_event(&ev.subject(), &payload, &ev.msg_id())
        .await?
        .seq)
}

fn agent_event(sender: &Seat, id: &str, body: Body) -> Event {
    Event {
        v: EVENT_VERSION,
        id: id.to_string(),
        sender: sender.to_string(),
        user: None,
        handle: None,
        at: utc_now_stamp(),
        body,
    }
}

/// Open a question (OWN-2); returns its id. The console indexes it as it folds the event.
pub async fn ask(bus: &Bus, sender: &Seat, a: Ask) -> Result<String> {
    sender_ok(sender)?;
    a.validate().map_err(Error::Invalid)?;
    let id = new_id(ThreadKind::Question);
    publish(bus, &agent_event(sender, &id, Body::Ask(a))).await?;
    Ok(id)
}

/// An agent's message in a thread.
pub async fn reply(bus: &Bus, sender: &Seat, id: &str, body: &str) -> Result<u64> {
    sender_ok(sender)?;
    check_id(id).map_err(Error::Invalid)?;
    if body.trim().is_empty() {
        return Err(invalid("an empty message"));
    }
    let ev = agent_event(
        sender,
        id,
        Body::Message {
            body: body.to_string(),
        },
    );
    publish(bus, &ev).await
}

/// Withdraw an open question.
pub async fn withdraw(bus: &Bus, sender: &Seat, id: &str, reason: &str) -> Result<u64> {
    sender_ok(sender)?;
    check_id(id).map_err(Error::Invalid)?;
    let ev = agent_event(
        sender,
        id,
        Body::Withdraw {
            reason: reason.to_string(),
        },
    );
    publish(bus, &ev).await
}

/// Post a status report (OWN-1).
pub async fn status_post(bus: &Bus, sender: &Seat, body: &str) -> Result<u64> {
    status_post_with_id(bus, sender, body, None).await
}

/// Post a retryable status while preserving the preceding review checkpoint.
pub async fn status_post_with_id(
    bus: &Bus,
    sender: &Seat,
    body: &str,
    id: Option<&str>,
) -> Result<u64> {
    let mut status = new_status(sender, body, None)?;
    let subject = event::status_subject();
    for _ in 0..8 {
        let last = bus.owner_event_last(&subject).await?;
        let previous = last.as_ref().map_or(0, |message| message.seq);
        status.review_checkpoint = last.and_then(|message| Status::checkpoint(&message.payload));
        match publish_status_after(bus, &status, previous, id).await {
            Err(Error::Bus(BusError::Conflict { .. })) => continue,
            result => return result,
        }
    }
    Err(invalid("the owner status subject kept changing"))
}

/// Compare-and-publish a status and its review reporting checkpoint together.
pub async fn status_post_after(
    bus: &Bus,
    sender: &Seat,
    body: &str,
    review_checkpoint: Option<ReviewCheckpoint>,
    previous: u64,
) -> Result<u64> {
    let status = new_status(sender, body, review_checkpoint)?;
    publish_status_after(bus, &status, previous, None).await
}

async fn publish_status_after(
    bus: &Bus,
    status: &Status,
    previous: u64,
    id: Option<&str>,
) -> Result<u64> {
    let payload = serde_json::to_vec(status).map_err(|e| invalid(e.to_string()))?;
    Ok(bus
        .publish_event_after_with_id(&event::status_subject(), &payload, previous, id)
        .await?
        .seq)
}

fn new_status(
    sender: &Seat,
    body: &str,
    review_checkpoint: Option<ReviewCheckpoint>,
) -> Result<Status> {
    sender_ok(sender)?;
    if body.trim().is_empty() {
        return Err(invalid("an empty status report"));
    }
    Ok(Status {
        v: EVENT_VERSION,
        sender: sender.clone(),
        at: utc_now_stamp(),
        body: body.to_string(),
        review_checkpoint,
    })
}

/// Status reports stored since `since`, newest first, at most `max`.
pub async fn statuses(
    bus: &Bus,
    since: chrono::DateTime<chrono::Utc>,
    max: usize,
) -> Result<Vec<(u64, Status)>> {
    let msgs = bus
        .history(STREAM_OWNER, &event::status_subject(), since, max)
        .await?;
    let mut out: Vec<(u64, Status)> = msgs
        .iter()
        .filter_map(|m| match serde_json::from_slice::<Status>(&m.payload) {
            Ok(s) => Some((m.seq, s)),
            Err(_) => {
                tracing::warn!(seq = m.seq, "skipping an unreadable status report");
                None
            }
        })
        .collect();
    out.reverse();
    Ok(out)
}

/// The periodic report for `interval` (tick step 7), if one was posted: every report since
/// `start` (the interval's beginning, less a minute for clock skew) is matched as it is read,
/// so no number of later reports can push it out of reach. A failed read is an error, never
/// an absence.
pub async fn periodic_status(
    bus: &Bus,
    start: chrono::DateTime<chrono::Utc>,
    interval: &str,
) -> Result<Option<(u64, Status)>> {
    let since = start - chrono::Duration::minutes(1);
    let mut unreadable = None;
    let hit = bus
        .history_find(
            STREAM_OWNER,
            &event::status_subject(),
            since,
            |m| match periodic_match(&m.payload, interval) {
                Some(found) => found,
                None => {
                    unreadable.get_or_insert(m.seq);
                    false
                }
            },
        )
        .await?;
    periodic_result(
        hit.map(|m| {
            let status = serde_json::from_slice::<Status>(&m.payload).ok();
            (m.seq, status)
        }),
        unreadable,
        interval,
    )
}

/// Whether a stored report is the periodic one for `interval`, read from its `body` field
/// alone, so another field it cannot decode does not hide the heading; `None` when not even
/// the body can be read.
fn periodic_match(payload: &[u8], interval: &str) -> Option<bool> {
    // Valid UTF-8 throughout first: a skipped field is not otherwise checked, and a record
    // that is not text is no readable report.
    let text = std::str::from_utf8(payload).ok()?;
    let b: PeriodicBody = serde_json::from_str(text).ok()?;
    Some(hgl_ai_proto::runbook::is_periodic_for(&b.0, interval))
}

/// A stored report's `body`, read the way an ordinary status read accepts the record:
/// an object only (a sequence or scalar is refused; serde would otherwise read a sequence
/// positionally), exactly one string `body` (a duplicate is refused), and every other
/// field skipped unparsed, so metadata a `Value` would reject (`1e400`, deep nesting)
/// does not make a readable report unreadable.
struct PeriodicBody(String);

impl<'de> serde::Deserialize<'de> for PeriodicBody {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> std::result::Result<Self, D::Error> {
        struct V;
        impl<'de> serde::de::Visitor<'de> for V {
            type Value = PeriodicBody;
            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("a status report object")
            }
            fn visit_map<A: serde::de::MapAccess<'de>>(
                self,
                mut map: A,
            ) -> std::result::Result<PeriodicBody, A::Error> {
                let mut body: Option<String> = None;
                while let Some(key) = map.next_key::<std::borrow::Cow<'de, str>>()? {
                    if key == "body" {
                        if body.is_some() {
                            return Err(serde::de::Error::duplicate_field("body"));
                        }
                        body = Some(map.next_value()?);
                    } else {
                        map.next_value::<serde::de::IgnoredAny>()?;
                    }
                }
                body.map(PeriodicBody)
                    .ok_or_else(|| serde::de::Error::missing_field("body"))
            }
        }
        d.deserialize_map(V)
    }
}

/// The lookup's answer: a readable match; a confirmed absence only when every report in
/// the window was read; otherwise a failed read, never an absence, so no duplicate is
/// authorized (r6 on hgl-ai#726).
fn periodic_result(
    hit: Option<(u64, Option<Status>)>,
    unreadable: Option<u64>,
    interval: &str,
) -> Result<Option<(u64, Status)>> {
    match (hit, unreadable) {
        (Some((seq, Some(s))), _) => Ok(Some((seq, s))),
        (Some((seq, None)), _) => Err(invalid(format!(
            "the periodic status for {interval} (seq {seq}) is unreadable"
        ))),
        (None, Some(seq)) => Err(invalid(format!(
            "status report seq {seq} is unreadable; it may be the periodic status for {interval}"
        ))),
        (None, None) => Ok(None),
    }
}

#[cfg(test)]
mod periodic_tests {
    use super::*;

    const I: &str = "20261202T030000Z";

    fn report(body: &str, checkpoint: serde_json::Value) -> Vec<u8> {
        serde_json::to_vec(&serde_json::json!({
            "v": 1, "sender": "controller", "at": "20261202T030500Z",
            "body": body, "review_checkpoint": checkpoint,
        }))
        .unwrap()
    }

    /// r6: an exact heading whose `review_checkpoint` did not decode returned absent.
    #[test]
    fn an_unreadable_periodic_report_is_a_failed_read_not_an_absence() {
        let heading = format!("Periodic status for {I}\n## Landed");
        let bad = report(&heading, serde_json::json!({"not": "a checkpoint"}));
        assert!(serde_json::from_slice::<Status>(&bad).is_err());
        assert_eq!(periodic_match(&bad, I), Some(true));
        let status = serde_json::from_slice::<Status>(&bad).ok();
        assert!(periodic_result(Some((2, status)), None, I).is_err());
        // An undecodable report in the window, the match unknown: a failed read too.
        assert_eq!(periodic_match(b"not json", I), None);
        assert_eq!(periodic_match(br#"{"v":1}"#, I), None);
        // r6: duplicate body fields, the heading first and an ordinary body last (or the
        // reverse), or a body that is not a string: unreadable, so a failed read.
        let dup = format!(
            r###"{{"v":1,"sender":"controller","at":"20261202T030500Z","body":"Periodic status for {I}","body":"## Landed"}}"###
        );
        assert_eq!(periodic_match(dup.as_bytes(), I), None);
        let rev = format!(r###"{{"body":"## Landed","body":"Periodic status for {I}"}}"###);
        assert_eq!(periodic_match(rev.as_bytes(), I), None);
        assert_eq!(periodic_match(br#"{"body":7}"#, I), None);
        // r6: a top-level array was read positionally as a body; only an object is a report.
        // r6: metadata an ordinary status read skips (an out-of-range number, 130 nested
        // arrays) leaves the report readable: a match, or a non-match that is no error.
        let deep = format!("{}{}", "[".repeat(130), "]".repeat(130));
        for extra in ["1e400".to_string(), deep] {
            let matching = format!(r#"{{"v":1,"x":{extra},"body":"Periodic status for {I}"}}"#);
            assert_eq!(
                periodic_match(matching.as_bytes(), I),
                Some(true),
                "{extra:.20}"
            );
            let ordinary = format!(r#"{{"body":"landed","x":{extra}}}"#);
            assert_eq!(
                periodic_match(ordinary.as_bytes(), I),
                Some(false),
                "{extra:.20}"
            );
        }
        // r6: an invalid byte in an ignored string makes the record unreadable, matching
        // or not, so absence is never confirmed past it.
        let mut bad = br#"{"body":"landed","x":""}"#.to_vec();
        bad.insert(bad.len() - 2, 0xff);
        assert!(std::str::from_utf8(&bad).is_err());
        assert_eq!(periodic_match(&bad, I), None);
        let mut bad_heading =
            format!(r#"{{"body":"Periodic status for {I}","x":""}}"#).into_bytes();
        bad_heading.insert(bad_heading.len() - 2, 0xff);
        assert_eq!(periodic_match(&bad_heading, I), None);
        assert_eq!(periodic_match(br#"["landed"]"#, I), None);
        let heading_array = format!(r#"["Periodic status for {I}"]"#);
        assert_eq!(periodic_match(heading_array.as_bytes(), I), None);
        assert_eq!(periodic_match(br#""landed""#, I), None);
        assert!(periodic_result(None, Some(5), I).is_err());
        // A readable match is found, and only a fully read window is an absence.
        let good = report(&heading, serde_json::Value::Null);
        let s = serde_json::from_slice::<Status>(&good).ok();
        assert!(s.is_some());
        assert_eq!(
            periodic_result(Some((3, s)), Some(9), I)
                .unwrap()
                .unwrap()
                .0,
            3
        );
        assert!(periodic_result(None, None, I).unwrap().is_none());
        assert_eq!(
            periodic_match(&report("## Landed", serde_json::Value::Null), I),
            Some(false)
        );
    }
}

/// Every thread, newest first.
pub async fn list(bus: &Bus) -> Result<Vec<Thread>> {
    let mut v: Vec<Thread> = bus.threads().await?;
    v.sort_by(|a, b| b.created_at.cmp(&a.created_at).then(b.id.cmp(&a.id)));
    Ok(v)
}

/// Open questions first, by priority then age; then the rest, newest first.
pub fn by_urgency(mut v: Vec<Thread>) -> Vec<Thread> {
    v.sort_by(|a, b| {
        let key = |t: &Thread| (!t.is_open(), t.priority.unwrap_or(Priority::P3));
        key(a).cmp(&key(b)).then_with(|| {
            if a.is_open() {
                a.created_at.cmp(&b.created_at)
            } else {
                b.updated_at.cmp(&a.updated_at)
            }
        })
    });
    v
}

pub async fn show(bus: &Bus, id: &str) -> Result<Option<Thread>> {
    check_id(id).map_err(Error::Invalid)?;
    Ok(bus.thread_get::<Thread>(id).await?.map(|(t, _)| t))
}

/// The whole thread, every message and every word, folded again from its events in
/// `HGL_OWNER` (a record leaves out the oldest messages of a long thread). `None` when
/// the console has not indexed it.
pub async fn show_full(bus: &Bus, id: &str) -> Result<Option<Thread>> {
    let Some(rec) = show(bus, id).await? else {
        return Ok(None);
    };
    if !rec.partial() {
        return Ok(Some(rec));
    }
    Ok(refold(bus, &rec, u64::MAX).await?.or(Some(rec)))
}

/// The record `rec` read whole from the stream when folding `ev` on it needs words it
/// shortened: an answer's note and log line quote the question and the option chosen.
async fn whole_for(bus: &Bus, rec: &Thread, ev: &Event) -> Result<Option<Thread>> {
    if !rec.cut || !matches!(ev.body, Body::Answer { .. }) {
        return Ok(None);
    }
    let w = refold(bus, rec, rec.seq)
        .await?
        .filter(|w| w.seq == rec.seq);
    if w.is_none() {
        tracing::warn!(thread = rec.id, "the stream does not hold the whole thread");
    }
    Ok(w)
}

/// The thread of `rec` folded again from its events in `HGL_OWNER` stored at `upto` or
/// before, every word kept; `None` if the stream has none of them.
async fn refold(bus: &Bus, rec: &Thread, upto: u64) -> Result<Option<Thread>> {
    let controller = Seat::new(rec.seat.clone()).map_err(|e| invalid(e.to_string()))?;
    thread_at(bus, &controller, &rec.id, upto).await
}

/// Reconstruct a thread from its accepted events through the given stream sequence.
pub async fn thread_at(
    bus: &Bus,
    controller: &Seat,
    id: &str,
    upto: u64,
) -> Result<Option<Thread>> {
    check_id(id).map_err(Error::Invalid)?;
    let msgs = bus
        .history_filtered(
            STREAM_OWNER,
            vec![
                format!("hgl.*.thread.{id}"),
                format!("{}.slack.>", event::owner_subject(id)),
            ],
            chrono::DateTime::UNIX_EPOCH,
            100_000,
        )
        .await?;
    let mut t: Option<Thread> = None;
    for m in msgs.iter().filter(|m| m.seq <= upto) {
        let Ok(ev) = serde_json::from_slice::<Event>(&m.payload) else {
            continue;
        };
        if let Ok((next, _)) = fold(t.as_ref(), &m.subject, m.seq, &ev, controller) {
            t = Some(next);
        }
    }
    Ok(t)
}

/// The owner's event in a thread, stamped with the signed-in `user` and their `handle`
/// (OWN-10): the console's hub user alone may publish it (OWN-5, OWN-6). Refused before
/// it is published if the fold would refuse it, or if a note it makes for `controller`
/// or the asking seat would pass the bus's limit. Returns the stream sequence.
pub async fn owner_event(
    bus: &Bus,
    controller: &Seat,
    id: &str,
    user: &str,
    handle: Option<&str>,
    body: Body,
) -> Result<u64> {
    check_id(id).map_err(Error::Invalid)?;
    if body.origin() != Origin::Owner {
        return Err(invalid("not an owner event"));
    }
    let ev = Event {
        v: EVENT_VERSION,
        id: id.to_string(),
        sender: hgl_ai_proto::OWNER.to_string(),
        user: Some(user.to_string()),
        handle: handle.map(String::from),
        at: utc_now_stamp(),
        body,
    };
    let mut base = show(bus, id).await?;
    if let Some(r) = &base
        && let Some(w) = whole_for(bus, r, &ev).await?
    {
        base = Some(w);
    }
    let next = base.as_ref().map_or(1, |t| t.seq + 1);
    let (_, fx) =
        fold(base.as_ref(), &ev.subject(), next, &ev, controller).map_err(|r| invalid(r.0))?;
    if let Some(size) = fx.oversize {
        return Err(invalid(format!(
            "too long to deliver: its note would be {size} bytes, over the bus's limit of \
             {MAX_NOTE_BYTES}; shorten it by {} bytes or more",
            size - MAX_NOTE_BYTES
        )));
    }
    publish(bus, &ev).await
}

/// Start a conversation (OWN-3); returns its id and the event's sequence.
pub async fn start_conversation(
    bus: &Bus,
    controller: &Seat,
    user: &str,
    handle: Option<&str>,
    title: &str,
    issue: Option<String>,
    body: &str,
) -> Result<(String, u64)> {
    if title.trim().is_empty() || title.len() > 200 || body.trim().is_empty() {
        return Err(invalid(
            "a conversation needs a one-line description and a message",
        ));
    }
    let id = new_id(ThreadKind::Conversation);
    let seq = owner_event(
        bus,
        controller,
        &id,
        user,
        handle,
        Body::Start {
            seat: None,
            title: title.trim().to_string(),
            issue,
            body: body.to_string(),
        },
    )
    .await?;
    Ok((id, seq))
}

/// What folding one feed message did.
#[derive(Debug)]
pub enum Applied {
    Folded {
        thread: Box<Thread>,
        new_question: Option<Priority>,
    },
    /// A status report: nothing to fold.
    Status,
    /// Refused or already folded; the reason.
    Skipped(String),
}

/// Fold one `HGL_OWNER` message into its thread record (the console's loop): the owner's
/// notes are sent first, then the record is written, then a ruling goes to the decision
/// log. A failure leaves the message for redelivery; a refold makes the same notes,
/// which the hub drops as duplicates.
pub async fn apply(bus: &Bus, controller: &Seat, msg: &StreamMsg) -> Result<Applied> {
    if msg.subject == event::status_subject() || digest::is_subject(&msg.subject) {
        return Ok(Applied::Status);
    }
    let Some((_, id)) = event::parse_subject(&msg.subject) else {
        return Ok(Applied::Skipped(format!(
            "not a thread subject: {}",
            msg.subject
        )));
    };
    let ev: Event = match serde_json::from_slice(&msg.payload) {
        Ok(e) => e,
        Err(e) => return Ok(Applied::Skipped(format!("not an event: {e}"))),
    };
    for _ in 0..8 {
        let rec = bus.thread_get::<Thread>(id).await?;
        let whole = match &rec {
            Some((r, _)) => whole_for(bus, r, &ev).await?,
            None => None,
        };
        let (mut t, fx) = match fold(
            whole.as_ref().or(rec.as_ref().map(|(t, _)| t)),
            &msg.subject,
            msg.seq,
            &ev,
            controller,
        ) {
            Ok(x) => x,
            Err(r) => return Ok(Applied::Skipped(r.0)),
        };
        // Every effect before the record, each one idempotent: a fold that fails part
        // way is folded again, and only the record's write makes it done.
        for n in &fx.notes {
            if msg.subject == ev.subject() {
                bus.send(n).await?;
            } else {
                bus.send_with_id(n, &msg.subject).await?;
            }
        }
        if let Some(line) = &fx.decision {
            decision_once(bus, line).await?;
        }
        // The record stays within the bucket's limit; the stream keeps every word.
        t.bound();
        match bus
            .thread_put(id, &t, rec.as_ref().map_or(0, |(_, r)| *r))
            .await
        {
            Ok(_) => {}
            Err(BusError::Conflict { .. }) => continue,
            Err(e) => return Err(e.into()),
        }
        return Ok(Applied::Folded {
            thread: Box::new(t),
            new_question: fx.new_question,
        });
    }
    Err(invalid(format!(
        "thread {id}: another writer keeps changing it"
    )))
}

/// Wait until the record of `id` has folded the event at `seq` (the console, after
/// publishing the owner's event), up to `wait`.
pub async fn wait_folded(bus: &Bus, id: &str, seq: u64, wait: Duration) -> Result<Option<Thread>> {
    let deadline = tokio::time::Instant::now() + wait;
    loop {
        let t = show(bus, id).await?;
        if t.as_ref().is_some_and(|t| t.seq >= seq) || tokio::time::Instant::now() >= deadline {
            return Ok(t);
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

/// Append one line to `decisions.log`, keeping its newest [`DECISIONS_KEEP`] lines in
/// the same compare-and-set (OWN-8; like `landed.log`), so the value never outgrows the
/// bucket. Newlines in `line` become spaces.
pub async fn decision_append(bus: &Bus, line: &str) -> Result<()> {
    if line.len() > DECISION_LINE_MAX {
        return Err(invalid(format!(
            "a decision line is at most {DECISION_LINE_MAX} bytes; this one is {}",
            line.len()
        )));
    }
    append_decision(bus, line, None).await
}

/// [`decision_append`], unless the log already holds `line` (a fold done again).
pub async fn decision_once(bus: &Bus, line: &str) -> Result<()> {
    let matches: &(dyn Fn(&str) -> bool + Sync) = &|l| l == line;
    append_decision(bus, line, Some(matches)).await
}

/// [`decision_append`], unless the log already holds a line `matches` accepts.
/// The check runs inside the compare-and-set loop, so concurrent writers of lines
/// with different stamps but one meaning converge on one record.
pub async fn decision_append_unless(
    bus: &Bus,
    line: &str,
    matches: &(dyn Fn(&str) -> bool + Sync),
) -> Result<()> {
    append_decision(bus, line, Some(matches)).await
}

/// The log's bytes kept at most: well inside the bucket's value limit.
pub const DECISIONS_MAX_BYTES: usize = 768 << 10;

/// `text` with `line` appended, then its newest lines only: at most [`DECISIONS_KEEP`]
/// of them and [`DECISIONS_MAX_BYTES`] in all.
fn appended(text: &str, line: &str) -> String {
    let mut lines: Vec<&str> = text.lines().filter(|l| !l.trim().is_empty()).collect();
    lines.push(line);
    let mut skip = lines.len().saturating_sub(DECISIONS_KEEP);
    let mut size: usize = lines[skip..].iter().map(|l| l.len() + 1).sum();
    while size > DECISIONS_MAX_BYTES && skip + 1 < lines.len() {
        size -= lines[skip].len() + 1;
        skip += 1;
    }
    let mut value = lines[skip..].join("\n");
    value.push('\n');
    value
}

async fn append_decision(
    bus: &Bus,
    line: &str,
    matches: Option<&(dyn Fn(&str) -> bool + Sync)>,
) -> Result<()> {
    let line = line.replace(['\n', '\r'], " ");
    let line = line.trim();
    for _ in 0..64 {
        let cur = bus.decision_get().await?;
        let (text, rev) = cur.map_or((String::new(), 0), |e| (e.value, e.revision));
        if matches.is_some_and(|m| text.lines().any(m)) {
            return Ok(());
        }
        let value = appended(&text, line);
        match bus.decision_update(&value, rev).await {
            Err(BusError::Conflict { .. }) => {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            other => {
                other?;
                return Ok(());
            }
        }
    }
    Err(invalid(format!(
        "{KEY_DECISIONS}: other writers keep changing it"
    )))
}

/// The newest `n` lines of `decisions.log`, oldest first.
pub async fn decisions_tail(bus: &Bus, n: usize) -> Result<Vec<String>> {
    let Some(e) = bus.decision_get().await? else {
        return Ok(Vec::new());
    };
    let lines: Vec<String> = e
        .value
        .lines()
        .filter(|l| !l.trim().is_empty())
        .map(String::from)
        .collect();
    let skip = lines.len().saturating_sub(n);
    Ok(lines.into_iter().skip(skip).collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_log_stays_bounded() {
        let mut text = String::new();
        for i in 0..2100 {
            text = appended(&text, &format!("{i} short"));
        }
        assert_eq!(text.lines().count(), DECISIONS_KEEP);
        assert!(text.starts_with("100 short\n") && text.ends_with("2099 short\n"));
        let long = "x".repeat(4000);
        for _ in 0..400 {
            text = appended(&text, &long);
        }
        assert!(text.len() <= DECISIONS_MAX_BYTES, "{}", text.len());
        assert!(text.ends_with(&format!("{long}\n")));
    }

    #[test]
    fn urgency_order() {
        let t = |id: &str, p: Option<Priority>, st: ThreadState, at: &str| Thread {
            id: id.into(),
            kind: ThreadKind::Question,
            title: id.into(),
            issue: None,
            priority: p,
            state: st,
            seat: "claude".into(),
            created_at: at.into(),
            updated_at: at.into(),
            context: String::new(),
            question: "q".into(),
            options: vec![],
            suggested: None,
            answer: None,
            messages: vec![],
            seq: 1,
            older: 0,
            cut: false,
        };
        let v = by_urgency(vec![
            t("q-00000001", Some(Priority::P3), ThreadState::Open, "1"),
            t("q-00000002", Some(Priority::P1), ThreadState::Answered, "9"),
            t("q-00000003", Some(Priority::P1), ThreadState::Open, "5"),
            t("q-00000004", Some(Priority::P1), ThreadState::Open, "2"),
            t("q-00000005", None, ThreadState::Closed, "8"),
        ]);
        let ids: Vec<&str> = v.iter().map(|t| t.id.as_str()).collect();
        assert_eq!(
            ids,
            [
                "q-00000004",
                "q-00000003",
                "q-00000001",
                "q-00000002",
                "q-00000005"
            ]
        );
    }
}
