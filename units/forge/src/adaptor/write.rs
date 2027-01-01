//! `req.forge.write`: one write that records no event (hgl-ai#3966). The first request
//! under a key binds it. Its document says how far the write came, so a repeat, a lost
//! answer or a stop reads the forge and answers from what it finds. The writes on one issue
//! go one after another, and hold back no other issue's.
use super::{
    Ingress,
    figures::Source,
    later,
    read::{backoff, transient_lookup},
};
use futures::future::{BoxFuture, FutureExt};
use hgl_ai_kit::{Check, Hub, HubError, Message, Reply, Time, hub::Revision, redact::redact};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use tokio::sync::OwnedMutexGuard;

mod asked;
mod provider;
use asked::{Asked, Op};
use provider::{Look, Sending, Target};

pub(super) const KIND: &str = "req.forge.write";
const PREFIX: &str = "doc.forge.write.";
const HUB: &str = "the hub could not be read or written";
const AGAIN: &str = "Ask again under the same key: it is not made twice";

/// `[forge.write]` of the host file.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Figures {
    /// A write that is not confirmed is looked at again after this.
    pub retry_s: u32,
    /// A write with no answer can still arrive for so long. It is not made again before.
    pub settle_s: u32,
    /// A request that names no `until` is given up after this.
    pub limit_s: u32,
    /// Clock-skew lookback subtracted from `?since=` timestamps when reading back a write.
    pub skew_s: u32,
}

impl Default for Figures {
    fn default() -> Self {
        Self {
            retry_s: 5,
            settle_s: 120,
            limit_s: 300,
            skew_s: 600,
        }
    }
}

impl Figures {
    #[cfg(test)]
    pub(super) fn valid(self) -> crate::Result<Self> {
        self.valid_for(crate::http::TIMEOUT_S)
    }

    pub(crate) fn valid_for(self, transport_timeout_s: u32) -> crate::Result<Self> {
        if self.retry_s == 0 || self.limit_s == 0 || self.skew_s == 0 {
            return Err(crate::invalid("a figure of [forge.write] is 0"));
        }
        if self.settle_s <= transport_timeout_s {
            return Err(crate::invalid(format!(
                "settle_s of [forge.write] is not above the HTTP timeout ({transport_timeout_s} s)"
            )));
        }
        Ok(self)
    }
}

/// Why an attempt has no result.
enum Stop {
    /// It is the answer.
    Refused(String),
    /// Look again.
    Again(String),
}

/// How far the write under one key came. It stays, so a key is never free again.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct Record {
    key: String,
    bound: String,
    sender: String,
    op: String,
    /// When the key was bound: no write under it is older.
    at: Time,
    /// Lookback window in force when bound. None: from before #5278 (default 600 s).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    skew_s: Option<u32>,
    /// None: nothing is on the forge by this document.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    sent: Option<Sent>,
    /// Of a close: the comment is on the forge, and `sent` is of the close itself.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    commented: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    settled: Option<Settled>,
}

impl Record {
    /// Whether the write that is looked for was sent for this request, also before a stop.
    fn wrote(&self, asked: &Asked) -> bool {
        let sent = self.sent.as_ref();
        sent.is_some_and(|sent| sent.request.as_ref() == Some(&asked.request))
    }
}

/// The write went out, or was about to.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct Sent {
    at: Time,
    /// Confirmed time of HTTP dispatch, or recovery time when dispatch was uncertain.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    dispatched_at: Option<Time>,
    /// The request that it was sent for. None: the document is from before #5280.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    request: Option<String>,
    /// The account that sent the write. Older records have no saved account.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    writer: Option<u64>,
    /// The last record of the issue's timeline before it, or 0 where none was recent.
    after: u64,
    /// The label that it renames.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    label: Option<u64>,
    /// The forge said that it is done: it is never sent again.
    answered: bool,
    /// The issue or comment that the answer named.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    made: Option<u64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct Settled {
    /// The request that it was settled for.
    request: String,
    /// The request whose write made the issue or closed it. It can come again after another
    /// one was answered. None: no request did, or the document is from before #5280.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    by: Option<String>,
    value: Value,
    /// It is on the forge, and not as asked.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    refused: Option<String>,
}

/// What the result says of the request's own part.
fn own_part(op: &Op) -> Option<&'static str> {
    match op {
        Op::Issue { .. } => Some("created"),
        Op::Close { .. } => Some("closed"),
        _ => None,
    }
}

type Turn = BoxFuture<'static, OwnedMutexGuard<()>>;
type Lane = Arc<tokio::sync::Mutex<()>>;

pub(super) struct Writes {
    pub(in crate::adaptor) figures: Source<Figures>,
    lanes: Mutex<BTreeMap<String, Lane>>,
    /// The requests that wait for the forge, by their ids: what each asks, and why.
    troubles: Mutex<BTreeMap<String, (String, String)>>,
}

impl Writes {
    pub fn new(figures: Figures, timeout_s: u32, file: Option<PathBuf>) -> Self {
        Self {
            figures: Source::new(figures, file, move |cfg| cfg.write.valid_for(timeout_s)),
            lanes: Mutex::default(),
            troubles: Mutex::default(),
        }
    }

    /// So long a write with no answer can still arrive.
    pub fn settle_s(&self) -> u32 {
        self.figures.now().0.settle_s
    }

    /// A place in the lane's queue, taken now. To drop it gives it back.
    fn turn(&self, name: String) -> Turn {
        let mut lanes = self.lanes.lock().unwrap();
        lanes.retain(|_, lane| Arc::strong_count(lane) > 1);
        let lane = lanes.entry(name).or_default().clone();
        let mut turn: Turn = lane.lock_owned().boxed();
        // The mutex is fair from the first poll on.
        let now = tokio::task::unconstrained(turn.as_mut()).now_or_never();
        match now {
            Some(guard) => std::future::ready(guard).boxed(),
            None => turn,
        }
    }

    fn trouble(&self, asked: &Asked, why: Option<String>) {
        let mut troubles = self.troubles.lock().unwrap();
        let Some(why) = why else {
            troubles.remove(&asked.request);
            return;
        };
        let trouble = (asked.name(), why);
        if troubles.get(&asked.request) != Some(&trouble) {
            tracing::warn!(id=%asked.request, what=%trouble.0, why=%trouble.1, "a write waits");
        }
        troubles.insert(asked.request.clone(), trouble);
    }

    pub fn check(&self) -> Check {
        let (now, wrong) = self.figures.now();
        let figures = format!(
            "retry_s {}, settle_s {}, limit_s {}, skew_s {}",
            now.retry_s, now.settle_s, now.limit_s, now.skew_s
        );
        let troubles = self.troubles.lock().unwrap();
        match (troubles.values().next(), wrong) {
            (None, None) => Check::ok("write", figures),
            (Some((what, why)), _) => Check::warn(
                "write",
                format!(
                    "{figures}; {what} waits: {why}; {} more",
                    troubles.len() - 1
                ),
                "it ends with its request; see that the forge answers and lets the token write",
            ),
            (None, Some(why)) => Check::warn(
                "write",
                format!("{figures}, as last read: {why}"),
                "correct [forge.write] in the host file",
            ),
        }
    }
}

/// A request that has bound its key and has its place in the queue.
pub(super) struct Waiting {
    asked: Asked,
    turn: Turn,
    end: Time,
}

/// As for a refresh: where `Later` sends the answer, nobody gets this one.
pub(super) async fn answer(ingress: &Ingress, hub: &dyn Hub, msg: &Message) -> Reply {
    if ingress.later.join(msg) {
        return Reply::accepted();
    }
    let waiting = match take(ingress, hub, msg).await {
        Ok(waiting) => later::Waiting::Write(Box::new(waiting)),
        Err(why) => return Reply::refused(redact(&why)),
    };
    match ingress.later.hold(msg, waiting) {
        None => Reply::accepted(),
        Some(waiting) => waiting.reply(ingress, hub).await,
    }
}

// The requests come one at a time, so the first one under a key binds it, and the queue
// has them in their order.
async fn take(ingress: &Ingress, hub: &dyn Hub, msg: &Message) -> Result<Waiting, String> {
    let asked = Asked::read(msg)?;
    // Before the key is looked up.
    asked.allowed()?;
    served(ingress, &asked)?;
    let now = hub.clock().now();
    let figures = ingress.writes.figures.now().0;
    let limit = now + chrono::Duration::seconds(figures.limit_s.into());
    let end = msg.env.until.unwrap_or(limit);
    let clock = hub.clock();
    tokio::select! {
        biased;
        result = bind(hub, &asked, end, figures.skew_s) => result?,
        () = clock.until(end) => {
            tracing::warn!(key=%asked.document(),"write key lookup expired");
            return Err(format!("write key not confirmed in time. {AGAIN}"));
        }
    }
    let turn = ingress.writes.turn(asked.lane());
    Ok(Waiting { asked, turn, end })
}

/// Without a row, or where v3 only follows it, the repository is another's to write, but
/// for a new issue: so a fault that is found here reaches who serves it (page 8).
fn served(ingress: &Ingress, asked: &Asked) -> Result<(), String> {
    let repo = &asked.repo;
    if !ingress.repos.values().any(|r| r.repo == *repo) {
        return Err(format!("{repo} is not a repository of this adaptor"));
    }
    if matches!(asked.op, Op::Issue { .. }) {
        return Ok(());
    }
    if ingress.rows.followed().has(repo) {
        return Err(format!(
            "v3 only follows {repo}, so only a new issue is written there"
        ));
    }
    if ingress.rows.of(repo).is_none() {
        return Err(format!(
            "{repo} has no [[forge.ready]] row, so only a new issue is written there"
        ));
    }
    Ok(())
}

async fn bind(hub: &dyn Hub, asked: &Asked, end: Time, skew_s: u32) -> Result<(), String> {
    const OTHER: &str =
        "the key names another write, or another sender's: a new write takes a new key";
    let name = asked.document();
    loop {
        let (operation, error) = match hub.doc_get(&name).await {
            Ok(Some(doc)) if doc.value["bound"] == asked.bound => return Ok(()),
            Ok(Some(_)) => return Err(OTHER.into()),
            // Given again after a stop, and nothing was begun.
            Ok(None) if hub.clock().now() >= end => {
                return Err("the time of the request is over, and nothing was written".into());
            }
            Ok(None) => {
                let record = Record {
                    key: redact(&asked.key),
                    bound: asked.bound.clone(),
                    sender: asked.sender.clone(),
                    op: asked.op_name().to_owned(),
                    at: hub.clock().now(),
                    skew_s: Some(skew_s),
                    sent: None,
                    commented: false,
                    settled: None,
                };
                match hub.doc_create(&name, json!(record)).await {
                    Ok(_) => return Ok(()),
                    Err(HubError::Conflict { .. }) if hub.clock().now() < end => continue,
                    Err(error) => ("create write key", error),
                }
            }
            Err(error) => ("read write key", error),
        };
        tracing::warn!(operation,key=%name,error=%redact(&error.to_string()),"write binding failed");
        if !transient_lookup(&error) {
            return Err(HUB.into());
        }
        backoff(hub).await;
        if hub.clock().now() >= end {
            return Err(format!("{operation} not confirmed in time. {AGAIN}"));
        }
    }
}

impl Waiting {
    /// Once the write is confirmed or refused, or the request's time is over.
    pub async fn reply(self, ingress: &Ingress, hub: &dyn Hub) -> Reply {
        let Self { asked, turn, end } = self;
        let clock = hub.clock();
        let _turn = tokio::select! {
            biased;
            turn = turn => turn,
            () = clock.until(end) => {
                return Reply::refused(format!(
                    "not confirmed in time: an earlier write on {} still waits for the forge. {AGAIN}",
                    asked.lane()
                ));
            }
        };
        let mut dispatched = None;
        let reply = loop {
            let why = match attempt(ingress, hub, &asked, end, &mut dispatched).await {
                Ok(reply) => break reply,
                Err(Stop::Refused(why)) => break Reply::refused(redact(&why)),
                Err(Stop::Again(why)) => redact(&why),
            };
            let retry = ingress.writes.figures.now().0.retry_s;
            let next = clock.now() + chrono::Duration::seconds(retry.into());
            if next >= end {
                break Reply::refused(format!("not confirmed in time: {why}. {AGAIN}"));
            }
            ingress.writes.trouble(&asked, Some(why));
            clock.until(next).await;
        };
        ingress.writes.trouble(&asked, None);
        reply
    }
}

/// The document of the key, as this attempt read or wrote it last.
struct Saved<'a> {
    hub: &'a dyn Hub,
    name: String,
    record: Record,
    revision: Revision,
}

impl Saved<'_> {
    async fn save(&mut self) -> Result<(), Stop> {
        let value = json!(self.record);
        let written = self.hub.doc_update(&self.name, value, self.revision).await;
        self.revision = written.map_err(|_| Stop::Again(HUB.into()))?;
        Ok(())
    }

    async fn settle(&mut self, asked: &Asked, mut value: Value) -> Result<Reply, Stop> {
        let mut by = None;
        if let Some(part) = own_part(&asked.op) {
            if value[part] == true {
                by = self.record.sent.as_ref().and_then(|s| s.request.clone());
            }
            value[part] = json!(by.as_ref() == Some(&asked.request));
        }
        let reply = Reply::value(asked.value(&value));
        self.record.settled = Some(Settled {
            request: asked.request.clone(),
            by,
            value,
            refused: None,
        });
        // The answer is given only once a repeat can find it.
        self.save().await?;
        Ok(reply)
    }
}

/// The forge shows this write, so the copy of the issues has to read it. `made`: a new issue.
fn copy(ingress: &Ingress, asked: &Asked, made: Option<u64>) {
    if let Op::Rename { from, .. } = &asked.op {
        let now = ingress.hub.clock().now();
        ingress.find.hear_label(&asked.repo, from, now);
    }
    if let Some(number) = asked.number().or(made) {
        ingress.changed(&asked.repo, number);
    }
}

async fn attempt(
    ingress: &Ingress,
    hub: &dyn Hub,
    asked: &Asked,
    end: Time,
    dispatched: &mut Option<Time>,
) -> Result<Reply, Stop> {
    let refused = |why: &str| Stop::Refused(why.into());
    let again = |why: &str| Stop::Again(why.into());
    let name = asked.document();
    let doc = hub.doc_get(&name).await.map_err(|_| again(HUB))?;
    let doc = doc.ok_or_else(|| refused("the document of the key is gone"))?;
    let record = serde_json::from_value::<Record>(doc.value).ok();
    let record = record
        .filter(|record| record.bound == asked.bound)
        .ok_or_else(|| refused("the document of the key is not readable"))?;
    let mut saved = Saved {
        hub,
        name,
        record,
        revision: doc.revision,
    };
    // The row can have left the settings since.
    served(ingress, asked).map_err(Stop::Refused)?;
    let repo = ingress.repos.values().find(|r| r.repo == asked.repo);
    let repo = repo.ok_or_else(|| refused("not a repository of this adaptor"))?;
    let bound_skew = saved.record.skew_s.unwrap_or(Figures::default().skew_s);
    let skew_s = bound_skew.max(ingress.writes.figures.now().0.skew_s);
    let mut target = Target {
        repo,
        asked,
        writer: 0,
        close_bounds: Default::default(),
        begun: hub.clock().now(),
        skew: chrono::Duration::seconds(skew_s.into()),
        hub,
    };
    if let Some(settled) = &saved.record.settled {
        return repeat(&target, settled).await;
    }
    // New writes must use the account named in the current configuration.
    target.writer = provider::writer(repo).await?;
    let row = ingress.rows.listed(&asked.repo);
    if row.is_some_and(|row| row.writer_id != target.writer) {
        return Err(refused(
            "the adaptor's token is not of the writer_id in [[forge.ready]]: correct one of them",
        ));
    }
    // Before it looks at the issue: a landing can be closing it now.
    let turn = match asked.op {
        Op::Close { number, .. } => Some(
            ingress
                .landings
                .closes
                .turn(hub, repo, number, ingress.writes.settle_s())
                .await,
        ),
        _ => None,
    };
    if let Some(turn) = &turn
        && saved.record.commented
        && saved.record.sent.is_some()
    {
        target.close_bounds = turn.bounds(&saved.name).await.map_err(Stop::Again)?;
    }
    let clock = hub.clock();
    loop {
        let read_at = clock.now();
        let plan = match target.look(&saved.record).await? {
            Look::There(value) => {
                copy(ingress, asked, value["number"].as_u64());
                return saved.settle(asked, value).await;
            }
            Look::Unlabelled(number, labels) => {
                copy(ingress, asked, Some(number));
                let why = format!(
                    "issue #{number} was made without {}: the forge token may not set labels",
                    labels.join(", ")
                );
                let wrote = saved.record.wrote(asked);
                saved.record.settled = Some(Settled {
                    request: asked.request.clone(),
                    by: None,
                    value: json!({"number":number,"created":wrote}),
                    refused: Some(why.clone()),
                });
                saved.save().await?;
                return Err(Stop::Refused(why));
            }
            Look::Commented => {
                copy(ingress, asked, None);
                saved.record.commented = true;
                saved.record.sent = None;
                *dispatched = None;
                saved.save().await?;
                continue;
            }
            Look::Absent(plan) => plan,
        };
        let sent = saved
            .record
            .sent
            .as_ref()
            .map(|s| (s.answered, s.dispatched_at));
        if let Some((answered, dispatched_at)) = sent {
            if answered {
                return Err(again("the forge took the write and does not show it"));
            }
            let settle = ingress.writes.figures.now().0.settle_s;
            let since = match dispatched_at.or(*dispatched) {
                Some(at) => at,
                None => {
                    // Dispatch time was never persisted (e.g. a stop during a delayed hub save
                    // or HTTP call, or a failed timestamp save): anchor settlement at recovery
                    // so a second send cannot race inside an in-flight HTTP window.
                    let now = clock.now();
                    *dispatched = Some(now);
                    if let Some(sent) = &mut saved.record.sent {
                        sent.dispatched_at = Some(now);
                    }
                    let _ = saved.save().await;
                    now
                }
            };
            // Measure settlement at the start of the absence read so a slow read that
            // began before the deadline cannot permit a duplicate send.
            if read_at < since + chrono::Duration::seconds(settle.into()) {
                return Err(again(
                    "the forge gave no answer to the write and does not show it",
                ));
            }
        }
        if clock.now() >= end {
            return Err(refused(
                "the time of the request is over, and the forge does not show the write",
            ));
        }
        let effective_skew = saved
            .record
            .skew_s
            .unwrap_or(Figures::default().skew_s)
            .max(ingress.writes.figures.now().0.skew_s);
        saved.record.skew_s = Some(effective_skew);
        target.skew = chrono::Duration::seconds(effective_skew.into());
        // Its comment comes first, and needs no claim.
        let turn = turn.as_ref().filter(|_| saved.record.commented);
        if let Some(turn) = turn {
            let seen = Some((plan.after, target.before(target.begun)));
            let claimed = turn.claim(target.writer, &saved.name, seen).await;
            claimed.map_err(Stop::Again)?;
            // This PATCH now has the last claim, including on immediate readback.
            target.close_bounds = Default::default();
        }
        let earlier = saved.record.sent.take();
        *dispatched = None;
        saved.record.sent = Some(Sent {
            at: clock.now(),
            dispatched_at: None,
            request: Some(asked.request.clone()),
            writer: Some(target.writer),
            after: plan.after,
            label: plan.label,
            answered: false,
            made: None,
        });
        saved.save().await?;
        let sent_at = clock.now();
        let sending = target.send(&plan, end).await;
        if let Some(turn) = turn {
            // An error says that nothing was written.
            let done = !matches!(sending, Ok(Sending::Lost | Sending::Accepted));
            turn.ended(&saved.name, done).await;
        }
        let answer = match sending {
            Ok(Sending::Made(answer)) => answer,
            Ok(Sending::Accepted) => Value::Null,
            Ok(Sending::Declined) => {
                return saved.settle(asked, json!({"outcome":"declined"})).await;
            }
            Ok(Sending::Lost) => {
                *dispatched = Some(sent_at);
                if let Some(sent) = &mut saved.record.sent {
                    sent.dispatched_at = Some(sent_at);
                    let _ = saved.save().await;
                }
                return Err(again("the forge gave no answer to the write"));
            }
            Err(stop) => {
                // An earlier one can still be found. It is old enough to hold back no try.
                // Where this is not saved, the next try only waits longer.
                saved.record.sent = earlier.map(|mut sent| {
                    sent.dispatched_at.get_or_insert(sent.at);
                    sent
                });
                let _ = saved.save().await;
                return Err(stop);
            }
        };
        let made = target.made(&plan, &answer);
        if let Some(sent) = &mut saved.record.sent {
            sent.dispatched_at = Some(sent_at);
            sent.answered = true;
            sent.made = made;
        }
        // Then it is read back.
        saved.save().await?;
    }
}

/// The write was confirmed before. Only a wait is read again: its result is of now.
async fn repeat(target: &Target<'_>, settled: &Settled) -> Result<Reply, Stop> {
    if let Some(why) = &settled.refused {
        return Err(Stop::Refused(why.clone()));
    }
    let asked = target.asked;
    let first = settled.request == asked.request;
    let mut value = settled.value.clone();
    if matches!(asked.op, Op::Wait { .. }) {
        value = json!({"present":target.waits().await?});
    } else if let Some(part) = own_part(&asked.op) {
        match &settled.by {
            Some(by) => value[part] = json!(*by == asked.request),
            None if !first => value[part] = json!(false),
            None => (),
        }
    }
    let reply = Reply::value(asked.value(&value));
    Ok(if first { reply.repeated() } else { reply })
}
