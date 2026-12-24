//! The gate (design/v3/9-chat.md, "What it may do: one gate"): what the deputy proposes is
//! recorded on its thread, and done at once, after the owner's tap or never, as the act's row
//! in `powers` of the rules says.
//!
//! `doc.owner.proposed.<thread>.<proposal>` holds a proposal whole, with what the rules made
//! of it when it came. The thread's record has it with its state. An act that is let through
//! is first written down as it will go out, in `doc.owner.doing.<thread>.<proposal>`; then
//! the record says `doing`; then it goes out, under an id made from the proposal's; then the
//! record has its end, and the document goes. So after a stop the same thing goes out again.
//!
//! A rule goes out at a revision, each try written down before it goes. Where its key has
//! another value than the card showed, nothing goes out: the proposal waits for a tap again,
//! with the value of now ([`again`]).
//!
//! A note and a decision go out at once. A request can wait long for its reply, so a task of
//! its own sends it ([`Work::run`]), and the owner's next words do not wait for it.

use std::{
    collections::{BTreeMap, BTreeSet},
    sync::{Arc, Mutex, MutexGuard, PoisonError},
};

use chrono::SecondsFormat;
use futures::{StreamExt, stream::FuturesUnordered};
use hgl_ai_kit::{
    About, Answer, Check, Draft, Hub, HubError, Message, Reply, Seat, State, Time,
    clock::{parse_stamp, utc_stamp},
    hub::{is_repo, nats::MAX_MESSAGE_BYTES},
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::sync::Notify;

use crate::{
    event::{Body, Event, Refused, Sender, passed_text, refuse},
    index::{Index, Noted},
    model::{
        Act, Change, ChangeKind, Decision, DecisionRef, Fate, Leave, Limits, OPERATOR, OWNER,
        Proposal, ProposalState, Thread, ThreadState, check_id, decision_id, decision_line,
        derived, issue_ref, parse_issue,
    },
    schema,
    settings::Live,
    store::{
        self, Carried, DECIDED, DEPUTY, ENVELOPE_ROOM, Error, NOTE, RULES, Result, THREAD, create,
        decode, encode, read, thread_doc, written,
    },
};

/// `<thread>.<proposal>` ([`Proposed`]).
const PROPOSED: &str = "doc.owner.proposed.";
/// `<thread>.<proposal>`: an act on its way ([`Doing`]).
const DOING: &str = "doc.owner.doing.";
/// `<act>`: what was done at once today ([`Count`]).
const COUNT: &str = "doc.owner.count.";
const TASK: &str = "doc.state.task.";
const WRITE: &str = "req.forge.write";
const WRITE_V: u32 = 2;
const SET: &str = "req.rules.set";
const SET_V: u32 = 1;

/// A proposal as it came, and what the rules made of it then.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
struct Proposed {
    /// The event that brought it.
    event: String,
    /// Whole, in the state that it got first. What a rule's card shows as `now` is the value
    /// that it showed last.
    proposal: Proposal,
    /// The older proposal that it replaces.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    replaces: Option<String>,
    /// The deputy's name then.
    deputy: String,
    /// Its note carried the owner's words.
    asked: bool,
    /// The table let it through.
    at_once: bool,
    /// The thread's page on the console.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    page: Option<String>,
    /// The request of the owner's tap.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    tap: Option<String>,
    /// The requests of taps after which the card was shown again.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    spent: Vec<String>,
    /// The first try of the next round: a [`Doing`] of an earlier one is left over.
    #[serde(default, skip_serializing_if = "is_none_yet")]
    tries: u32,
    /// As the record had it last, once the record has dropped it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    last: Option<Proposal>,
}

/// An act that is let through, as it goes out.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
struct Doing {
    by: Leave,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    user: Option<String>,
    /// Of the note and of the first request; the event's, the key of a write and the ids of
    /// later requests are made from it.
    id: String,
    /// The requests that were answered and left the outcome open, in earlier rounds too.
    #[serde(default, skip_serializing_if = "is_none_yet")]
    tries: u32,
    out: Out,
}

fn is_none_yet(tries: &u32) -> bool {
    *tries == 0
}

impl Doing {
    /// The id of the request that goes out now. The hub drops an id that it has seen for hours,
    /// and gives its old reply again, so each try after an answer has one of its own. The key in
    /// the body stays, and by it the write is made once.
    fn request(&self) -> String {
        match self.tries {
            0 => self.id.clone(),
            n => format!("{}-{n}", self.id),
        }
    }
}

/// The id of the act that a proposal is.
fn act_id(thread: &str, proposal: &str) -> String {
    derived("act", &format!("{thread}.{proposal}"))
}

/// Whether `request` is one that this unit sent for a proposal of `thread`.
pub(crate) async fn sent(hub: &dyn Hub, thread: &str, request: &str) -> Result<bool> {
    let prefix = format!("{PROPOSED}{thread}.");
    let names = hub.doc_keys(&prefix).await?;
    let mut ids = names.iter().filter_map(|name| name.strip_prefix(&prefix));
    Ok(ids.any(|id| {
        let rest = request.strip_prefix(&act_id(thread, id));
        rest.is_some_and(|rest| rest.is_empty() || rest.starts_with('-'))
    }))
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Out {
    Write {
        body: Value,
    },
    /// With the revision and, after a tap, `tapped`.
    Rule {
        body: Value,
    },
    Note(Passed),
    Decision {
        decision: Decision,
        event: Value,
    },
}

/// The note that passes a question on.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
struct Passed {
    seat: Seat,
    /// The owner's message.
    message: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    about: Option<About>,
    body: Value,
}

/// The proposals of one act that were done at once on `day`, in UTC.
#[derive(Debug, Default, PartialEq, Serialize, Deserialize)]
struct Count {
    day: String,
    proposals: Vec<String>,
}

/// The owner's accept or decline.
pub struct Tap {
    /// The request that brought it.
    pub request: String,
    pub user: Option<String>,
    pub accept: bool,
    /// The value that the card had which was tapped, for a rule.
    pub shown: Option<Value>,
    /// The operator relays it.
    pub relayed: bool,
    /// When the passkey was touched anew for it.
    pub touched_at: Option<String>,
}

fn proposed_name(thread: &str, id: &str) -> String {
    format!("{PROPOSED}{thread}.{id}")
}

fn doing_name(thread: &str, id: &str) -> String {
    format!("{DOING}{thread}.{id}")
}

/// The rules and their revision.
async fn rules(hub: &dyn Hub) -> Result<(Value, u64)> {
    let doc = hub.doc_get(RULES).await?;
    Ok(doc.map_or((Value::Null, 0), |d| (d.value, d.revision.0)))
}

/// The section of the rules that `key` is in.
fn section(key: &str) -> &str {
    key.split_once('.').map_or(key, |(section, _)| section)
}

/// The value of `key` in the rules, null where it has none. A key is read as unit rules
/// writes it (`write` in `units/rules/src/edit.rs`): in a section that is a map all that
/// follows is one name.
fn value_of(rules: &Value, key: &str) -> Value {
    let Some((section, sub)) = key.split_once('.') else {
        return rules[key].clone();
    };
    let there = &rules[section];
    if store::is_hold(key) {
        let mut holds = there["holds"].as_array().into_iter().flatten();
        let is = |hold: &&Value| hold["id"].as_u64().is_some_and(|id| id.to_string() == sub);
        return holds.find(is).cloned().unwrap_or_default();
    }
    let shape = schema::section(section);
    if shape.is_some_and(|shape| shape.get("additionalProperties").is_some()) {
        return there[sub].clone();
    }
    match sub.split_once('.') {
        Some((field, name)) => there[field][name].clone(),
        None => Value::Null,
    }
}

// ---- The proposal's place on its thread ----

/// What a step does to a proposal in the record.
enum Step<'a> {
    /// It is there, in its first state.
    Record,
    /// It is let through, with the decision that it makes.
    Begin(Option<&'a Decision>),
    /// Its card is shown again, with this; `back`: also where it is on its way.
    Again {
        shows: &'a Option<Value>,
        back: bool,
    },
    End(&'a End),
}

struct End {
    state: ProposalState,
    at: String,
    by: Option<Leave>,
    user: Option<String>,
    reason: Option<String>,
    change: Option<Change>,
}

impl Step<'_> {
    /// Whether it changed something.
    fn take(&self, t: &mut Thread, p: &mut Proposal) -> bool {
        match self {
            Step::Begin(decision) if p.state == ProposalState::Waiting => {
                p.state = ProposalState::Doing;
                t.decisions.extend(decision.cloned());
                true
            }
            Step::Again { shows, back }
                if p.state == ProposalState::Waiting
                    || (*back && p.state == ProposalState::Doing) =>
            {
                let changed = p.state != ProposalState::Waiting || p.shows != **shows;
                p.state = ProposalState::Waiting;
                p.shows.clone_from(shows);
                // Its thread was closed while it was on its way.
                if t.state == ThreadState::Closed {
                    p.state = ProposalState::Closed;
                    p.ended_at = Some(t.updated_at.clone());
                }
                changed
            }
            Step::End(end) if !p.state.ended() => {
                p.state = end.state;
                p.by = end.by;
                p.user.clone_from(&end.user);
                p.ended_at = Some(end.at.clone());
                p.reason.clone_from(&end.reason);
                p.change = end.change.as_ref().map(|c| c.id.clone());
                t.changes.extend(end.change.clone());
                t.find_projects();
                true
            }
            _ => false,
        }
    }
}

/// Do `step` on the record: the proposal as it is then. One that is not there yet is recorded
/// with it, and ends the one that it replaces, unless it is refused itself: the owner keeps the
/// older card then.
async fn step(
    hub: &dyn Hub,
    thread: &str,
    id: &str,
    step: &Step<'_>,
    limits: &Limits,
) -> Result<Proposal> {
    let gone = || Error::Hub(HubError::Invalid(format!("no proposal {id} in {thread}")));
    loop {
        let (mut t, revision) = thread_doc(hub, thread).await?.ok_or_else(gone)?;
        let at = t.proposals.iter().position(|p| p.id == id);
        let mut replaces = None;
        let mut p = match at {
            Some(at) => t.proposals[at].clone(),
            None => {
                let s: Proposed = read(hub, &proposed_name(thread, id))
                    .await?
                    .ok_or_else(gone)?;
                // The record has dropped it, so it has ended.
                if let Some(last) = s.last {
                    return Ok(last);
                }
                replaces = s.replaces;
                let mut p = s.proposal;
                // The thread was closed between its coming and its record.
                if t.state == ThreadState::Closed && p.state == ProposalState::Waiting {
                    p.state = ProposalState::Closed;
                    p.ended_at = Some(t.updated_at.clone());
                }
                p
            }
        };
        if !step.take(&mut t, &mut p) && at.is_some() {
            return Ok(p);
        }
        if p.state != ProposalState::Refused
            && let Some(older) = t
                .proposals
                .iter_mut()
                .find(|o| replaces.as_ref() == Some(&o.id) && o.state == ProposalState::Waiting)
        {
            older.state = ProposalState::Replaced;
            older.ended_at = Some(p.at.clone());
        }
        match at {
            Some(at) => t.proposals[at] = p.clone(),
            None => t.proposals.push(p.clone()),
        }
        t.updated_at = t.updated_at.max(utc_stamp(hub.clock().now()));
        store::keep(hub, thread, &t.bound(limits), Some(revision)).await?;
        let name = format!("{THREAD}{thread}");
        if written(hub.doc_update(&name, encode(&t), revision).await)? {
            return Ok(p);
        }
    }
}

/// Keep `p`, which the record of `thread` drops.
pub(crate) async fn keep(hub: &dyn Hub, thread: &str, p: &Proposal) -> Result<()> {
    let name = proposed_name(thread, &p.id);
    while let Some(doc) = hub.doc_get(&name).await? {
        let revision = doc.revision;
        let mut s: Proposed = decode(doc)?;
        if s.last.as_ref() == Some(p) {
            break;
        }
        s.last = Some(p.clone());
        if written(hub.doc_update(&name, encode(&s), revision).await)? {
            break;
        }
    }
    Ok(())
}

/// Give `t` every proposal, each with its texts whole.
pub(crate) async fn whole(hub: &dyn Hub, t: &mut Thread) -> Result<()> {
    let mut dropped = Vec::new();
    for name in hub.doc_keys(&format!("{PROPOSED}{}.", t.id)).await? {
        let Some(s) = read::<Proposed>(hub, &name).await? else {
            continue;
        };
        let first = s.proposal;
        match t.proposals.iter_mut().find(|p| p.id == first.id) {
            Some(p) => (p.request, p.shows) = (first.request, first.shows),
            None => dropped.extend(s.last.map(|last| Proposal {
                request: first.request,
                shows: first.shows,
                ..last
            })),
        }
    }
    let kept = std::mem::take(&mut t.proposals);
    t.proposals = dropped.into_iter().chain(kept).collect();
    Ok(())
}

// ---- What the deputy proposes ----

/// Refused unless `msg` is from the bridge of the deputy's host, sent for that role.
fn from_deputy(rules: &Value, msg: &Message) -> std::result::Result<String, Refused> {
    let env = &msg.env;
    let name = store::deputy_name(rules).ok_or_else(|| refuse("the rules have no deputy"))?;
    let host = rules["deputy"]["host"].as_str().unwrap_or_default();
    if host.is_empty() || env.sender != format!("bridge.{host}") {
        return Err(refuse(format!(
            "a proposal comes from the bridge of the deputy's host, not from {}",
            env.sender
        )));
    }
    let seat = matches!(env.from_seat(), Some(Seat::Control { name: from }) if from == name);
    if !seat || env.role.as_deref() != Some(DEPUTY) {
        return Err(refuse("only the deputy proposes an act"));
    }
    Ok(name.to_owned())
}

/// Record an `evt.roles.proposed`, whose body its contract accepts, and do it where the table
/// lets it. `console` is the console's address.
pub async fn proposed(
    hub: &dyn Hub,
    msg: &Message,
    limits: &Limits,
    console: Option<&str>,
) -> Result<()> {
    let about = msg.env.about.as_ref();
    let thread = about
        .and_then(|a| a.ask.clone())
        .ok_or_else(|| refuse("it names no thread"))?;
    check_id(&thread).map_err(refuse)?;
    let id = msg.body["id"].as_str().unwrap_or_default();
    let name = proposed_name(&thread, id);
    // One that comes again goes on as it was recorded, whatever the rules say by now.
    let there = read::<Proposed>(hub, &name).await?;
    let s = match there {
        Some(s) => s,
        None => {
            let (rules, _) = rules(hub).await?;
            let deputy = from_deputy(&rules, msg)?;
            let Some((t, _)) = thread_doc(hub, &thread).await? else {
                return Err(refuse(format!("no thread {thread}")).into());
            };
            if t.is_v2s() {
                return Err(refuse(format!("{thread} is v2's until v2 is retired")).into());
            }
            let s = weigh(hub, msg, &t, &rules, deputy, console, limits).await?;
            let size = encode(&s).to_string().len() + ENVELOPE_ROOM;
            if size > MAX_MESSAGE_BYTES {
                return Err(refuse(format!("too long to record: {size} bytes")).into());
            }
            match create(hub, &name, &s).await? {
                true => s,
                false => read(hub, &name)
                    .await?
                    .ok_or_else(|| refuse(format!("{name} is gone")))?,
            }
        }
    };
    if s.event != msg.env.id {
        let why = format!("proposal {id} is there already, and one is never changed");
        return Err(refuse(why).into());
    }
    if s.at_once {
        return begin(hub, &thread, &s, Leave::Table, None, None, limits).await;
    }
    step(hub, &thread, id, &Step::Record, limits).await?;
    Ok(())
}

/// What the rules make of a proposal: the state that it gets, and whether it is done at once.
async fn weigh(
    hub: &dyn Hub,
    msg: &Message,
    t: &Thread,
    rules: &Value,
    deputy: String,
    console: Option<&str>,
    limits: &Limits,
) -> Result<Proposed> {
    let b = &msg.body;
    let at = utc_stamp(hub.clock().now());
    let mut fields = json!({ "at": at, "state": ProposalState::Waiting });
    for field in [
        "id",
        "act",
        "sentence",
        "request",
        "to",
        "message",
        "line",
        "issue",
        "instead_of",
        "note",
    ] {
        if let Some(value) = b.get(field) {
            fields[field] = value.clone();
        }
    }
    let mut proposal: Proposal =
        serde_json::from_value(fields).map_err(|e| refuse(e.to_string()))?;
    proposal.shows = shows(hub, &proposal, &deputy, rules).await?;
    // Never the model's word: the unit's own record says whose words the note carried.
    let asked = match &proposal.note {
        Some(note) => read::<Carried>(hub, &format!("{NOTE}{note}"))
            .await?
            .is_some(),
        None => false,
    };
    let mut s = Proposed {
        event: msg.env.id.clone(),
        proposal,
        replaces: b["replaces"].as_str().map(str::to_owned),
        deputy,
        asked,
        at_once: false,
        page: console.map(|url| format!("{url}/t/{}", t.id)),
        tap: None,
        spent: Vec::new(),
        tries: 0,
        last: None,
    };
    // The one that it replaces makes room for it.
    let gives_way =
        |p: &Proposal| p.state == ProposalState::Waiting && s.replaces.as_ref() == Some(&p.id);
    let open = t.proposals.iter();
    let open = open.filter(|p| !p.state.ended() && !gives_way(p)).count();
    let verdict: Result<&str> = if t.state == ThreadState::Closed {
        s.proposal.state = ProposalState::Closed;
        s.proposal.ended_at = Some(at);
        return Ok(s);
    } else if open >= limits.proposals {
        Err(refuse(format!("{open} proposals of this thread are open")).into())
    } else {
        match row(rules, &s) {
            Err(why) => Err(why.into()),
            Ok(leave) => prepare(hub, t, &s, rules).await.map(|_| leave),
        }
    };
    match verdict {
        Ok("at_once") => s.at_once = slot(hub, rules, &t.id, &s.proposal).await?,
        Ok(_) => {}
        Err(Error::Refused(why)) => {
            s.proposal.state = ProposalState::Refused;
            s.proposal.ended_at = Some(at);
            s.proposal.reason = Some(why.0);
        }
        Err(e) => return Err(e),
    }
    Ok(s)
}

/// `at_once` or `tap`, as the act's row says; refused where it says `never` or is not there.
fn row<'a>(rules: &'a Value, s: &Proposed) -> std::result::Result<&'a str, Refused> {
    let act = s.proposal.act.as_str();
    let column = if s.asked { "asked" } else { "alone" };
    match rules["powers"][act][column].as_str() {
        Some(leave @ ("at_once" | "tap")) => Ok(leave),
        Some(_) => Err(refuse(format!("the table of powers never lets {act}"))),
        None => Err(refuse(format!("the table of powers has no row {act}"))),
    }
}

/// What the card shows, which the unit reads itself.
async fn shows(hub: &dyn Hub, p: &Proposal, deputy: &str, rules: &Value) -> Result<Option<Value>> {
    let Some(body) = p.request.as_ref().map(|r| &r["body"]) else {
        return Ok(None);
    };
    let mut shows = json!({});
    match p.act {
        Act::Task => {
            for (field, of) in [("title", "title"), ("text", "body")] {
                if body[of].is_string() {
                    shows[field] = body[of].clone();
                }
            }
        }
        Act::Priority => {
            let repo = body["repo"].as_str().filter(|repo| is_repo(repo));
            let (Some(repo), Some(n)) = (repo, body["number"].as_u64()) else {
                return Ok(None);
            };
            // Without the document nothing is known of the issue, and the card says nothing.
            let Some(task) = hub.doc_get(&format!("{TASK}{repo}.{n}")).await? else {
                return Ok(None);
            };
            // No event that unit state folds has the title yet, so its document has none.
            if task.value["title"].is_string() {
                shows["title"] = task.value["title"].clone();
            }
            shows["now"] = json!(task.value["priority"] == true);
        }
        Act::Rule | Act::Way => {
            let key = body["key"].as_str().filter(|key| !key.is_empty());
            if let (Some(key), Some(then)) = (key, body.get("value")) {
                let then = by_deputy(key, then, deputy);
                shows = json!({ "key": key, "now": value_of(rules, key), "then": then });
            }
        }
        _ => {}
    }
    let some = shows.as_object().is_some_and(|m| !m.is_empty());
    Ok(some.then_some(shows))
}

/// Count `p` as done at once today. `false`: the day's limit is reached.
async fn slot(hub: &dyn Hub, rules: &Value, thread: &str, p: &Proposal) -> Result<bool> {
    let act = p.act.as_str();
    let Some(limit) = rules["deputy"]["limits"][act].as_u64() else {
        return Ok(true);
    };
    let name = format!("{COUNT}{act}");
    let own = format!("{thread}.{}", p.id);
    loop {
        let day = hub.clock().now().format("%Y-%m-%d").to_string();
        let doc = hub.doc_get(&name).await?;
        let revision = doc.as_ref().map(|d| d.revision);
        let count = doc.map(decode::<Count>).transpose()?.unwrap_or_default();
        let mut count = match count.day == day {
            true => count,
            false => Count {
                day,
                proposals: Vec::new(),
            },
        };
        if count.proposals.contains(&own) {
            return Ok(true);
        }
        if count.proposals.len() as u64 >= limit {
            return Ok(false);
        }
        count.proposals.push(own.clone());
        let done = match revision {
            Some(r) => hub.doc_update(&name, encode(&count), r).await,
            None => hub.doc_create(&name, encode(&count)).await,
        };
        if written(done)? {
            return Ok(true);
        }
    }
}

/// Take `p` out of the count of [`slot`]: a tap lets it through now, and a tap is not counted.
async fn give_back(hub: &dyn Hub, thread: &str, p: &Proposal) -> Result<()> {
    let name = format!("{COUNT}{}", p.act.as_str());
    let own = format!("{thread}.{}", p.id);
    while let Some(doc) = hub.doc_get(&name).await? {
        let revision = doc.revision;
        let mut count: Count = decode(doc)?;
        if !count.proposals.contains(&own) {
            break;
        }
        count.proposals.retain(|p| *p != own);
        if written(hub.doc_update(&name, encode(&count), revision).await)? {
            break;
        }
    }
    Ok(())
}

// ---- What goes out ----

/// The act as it would go out now; refused where it may not, in both columns of the table.
async fn prepare(hub: &dyn Hub, t: &Thread, s: &Proposed, rules: &Value) -> Result<(String, Out)> {
    let id = act_id(&t.id, &s.proposal.id);
    let out = match s.proposal.act {
        Act::Task | Act::Priority => write(hub, t, s, &id)?,
        Act::Rule | Act::Way => set(t, s, rules)?,
        Act::Pass => Out::Note(pass(hub, t, s, rules).await?),
        Act::Decision => decision(hub, t, s, &id).await?,
        act => {
            let why = format!("{} is not done from a thread yet", act.as_str());
            return Err(refuse(why).into());
        }
    };
    Ok((id, out))
}

fn write(hub: &dyn Hub, t: &Thread, s: &Proposed, id: &str) -> std::result::Result<Out, Refused> {
    let p = &s.proposal;
    let request = p.request.as_ref().unwrap_or(&Value::Null);
    let mut body = request["body"].clone();
    let op = body["op"].as_str().unwrap_or_default().to_owned();
    // The kind of the request does not say which act it is, and each act has its own row.
    let fits = match p.act {
        Act::Task => matches!(op.as_str(), "create_issue" | "post_comment"),
        _ => {
            let label = body["label"].as_str().unwrap_or_default();
            matches!(op.as_str(), "add_label" | "remove_label")
                && label.eq_ignore_ascii_case("priority")
        }
    };
    if request["kind"] != WRITE || !fits {
        return Err(refuse(format!(
            "{op:?} is not a write of the act {}",
            p.act.as_str()
        )));
    }
    body["key"] = json!(format!("deputy:{id}"));
    if op == "create_issue" {
        let now = hub.clock().now();
        body["first_attempt"] = json!(now.to_rfc3339_opts(SecondsFormat::Secs, true));
    }
    if p.act == Act::Task {
        let place = match &s.page {
            Some(page) => format!("[thread {}](<{page}>)", t.id),
            None => format!("thread {}", t.id),
        };
        // First: a code block that the text leaves open would hide it at the end.
        let text = body["body"].as_str().unwrap_or_default();
        body["body"] = json!(format!("Written by the deputy, from {place}.\n\n{text}"));
    }
    if !schema::accepts(&format!("{WRITE}.v{WRITE_V}"), &body) {
        return Err(refuse(format!("its request is not a {WRITE}.v{WRITE_V}")));
    }
    fits_the_hub(&body)?;
    Ok(Out::Write { body })
}

/// The change of one key. All but the key, the value and the reason is this unit's own, and so
/// is who made it inside the value ([`by_deputy`]). The revision and `tapped` come as it goes
/// out.
fn set(t: &Thread, s: &Proposed, rules: &Value) -> std::result::Result<Out, Refused> {
    let request = s.proposal.request.as_ref().unwrap_or(&Value::Null);
    let asked = &request["body"];
    let (Some(key), Some(value)) = (asked["key"].as_str(), asked.get("value")) else {
        return Err(refuse("a change of the rules names one key and its value"));
    };
    // The ways have a row of their own.
    if request["kind"] != SET || (section(key) == "ways") != (s.proposal.act == Act::Way) {
        let act = s.proposal.act.as_str();
        return Err(refuse(format!("{key:?} is not a key of the act {act}")));
    }
    if !key.contains('.') && signed(key) && !value.is_null() {
        return Err(refuse(format!(
            "each entry of {key} says who made it: propose one entry, {key}.NAME"
        )));
    }
    next_hold(rules, key, value)?;
    let value = by_deputy(key, value, &s.deputy);
    let body = json!({ "key": key, "value": value, "reason": asked["reason"],
        "by": s.deputy, "thread": t.id });
    if !schema::accepts(&format!("{SET}.v{SET_V}"), &body) {
        return Err(refuse(format!("its request is not a {SET}.v{SET_V}")));
    }
    fits_the_hub(&body)?;
    Ok(Out::Rule { body })
}

fn fits_the_hub(body: &Value) -> std::result::Result<(), Refused> {
    let size = body.to_string().len() + ENVELOPE_ROOM;
    if size > MAX_MESSAGE_BYTES {
        return Err(refuse(format!(
            "it would be {size} bytes, over the hub's limit of {MAX_MESSAGE_BYTES}"
        )));
    }
    Ok(())
}

async fn pass(hub: &dyn Hub, t: &Thread, s: &Proposed, rules: &Value) -> Result<Passed> {
    let p = &s.proposal;
    let to = p.to.as_deref().unwrap_or_default();
    let mut seats = rules["seat"].as_array().into_iter().flatten();
    if !seats.any(|row| {
        row["name"] == to
            && ["architect", "designer"]
                .iter()
                .any(|role| row["role"] == *role)
    }) {
        let why = format!("a question is passed to the architect or a designer, not to {to}");
        return Err(refuse(why).into());
    }
    let message = p.message.as_deref().unwrap_or_default();
    // Without this the deputy's words would go out as the owner's.
    let m = match store::message(hub, t, message).await? {
        Some(m) if m.sender == OWNER => m,
        Some(_) => return Err(refuse(format!("message {message} is not the owner's")).into()),
        None => return Err(refuse(format!("no message {message} in {}", t.id)).into()),
    };
    let text = passed_text(t, &m, &p.sentence);
    let mut body = json!({ "text": text, "thread": t.id, "message": message });
    if let Some(by) = &m.handle {
        body["by"] = json!(by);
    }
    fits_the_hub(&body)?;
    let how = store::opened(hub, &t.id).await?;
    if how.as_ref().is_some_and(|how| how.release.is_some()) {
        return Err(refuse("no seat can answer in the question of a release").into());
    }
    Ok(Passed {
        seat: Seat::Control { name: to.into() },
        message: message.into(),
        about: how.and_then(|how| how.about),
        body,
    })
}

/// The decision, and its event as an owner's own decision has it ([`store::decided`]), which
/// refuses a message that is not the owner's.
async fn decision(hub: &dyn Hub, t: &Thread, s: &Proposed, id: &str) -> Result<Out> {
    let p = &s.proposal;
    let at = utc_stamp(hub.clock().now());
    let line = p.line.clone().unwrap_or_default();
    let decision = Decision {
        id: decision_id(id),
        at: at.clone(),
        line: decision_line(&line),
        by: s.deputy.clone(),
        message: p.message.clone(),
        issue: p
            .issue
            .clone()
            .or_else(|| t.issue.as_deref().and_then(issue_ref)),
        replaces: p.instead_of.clone(),
        replaced_by: None,
        struck_at: None,
    };
    let ev = Event {
        thread: t.id.clone(),
        id: id.to_owned(),
        sender: Sender::Seat(s.deputy.clone()),
        at,
        seq: None,
        body: Body::Decide {
            line,
            issue: decision.issue.clone(),
            message: decision.message.clone(),
            replaces: decision.replaces.clone(),
        },
    };
    let mut after = t.clone();
    after.decisions.push(decision.clone());
    let event = store::decided(hub, &ev, t, &after).await?;
    let event = event.ok_or_else(|| refuse("it is no decision"))?;
    Ok(Out::Decision { decision, event })
}

/// Let the proposal through, and do all of it but a request, which [`Work`] sends. Each step
/// is done once however often this runs.
async fn begin(
    hub: &dyn Hub,
    thread: &str,
    s: &Proposed,
    by: Leave,
    user: Option<String>,
    shown: Option<&Value>,
    limits: &Limits,
) -> Result<()> {
    let id = &s.proposal.id;
    let name = doing_name(thread, id);
    let there = match read::<Doing>(hub, &name).await? {
        Some(left) if left.tries < s.tries => {
            forget_before(hub, &name, s.tries).await?;
            None
        }
        there => there,
    };
    let doing = match there {
        // It goes out as it was written down: nothing is looked at again.
        Some(doing) => doing,
        None => {
            let Some((t, _)) = thread_doc(hub, thread).await? else {
                return Err(HubError::Invalid(format!("there is no thread {thread}")).into());
            };
            // Without the document one that is not waiting has ended.
            let now = t.proposal(id).map(|p| p.state);
            if now.is_some_and(|now| now != ProposalState::Waiting) || s.last.is_some() {
                return Ok(());
            }
            let (rules, revision) = rules(hub).await?;
            let ready = match row(&rules, s) {
                Ok(leave) => prepare(hub, &t, s, &rules).await.map(|made| (leave, made)),
                Err(why) => Err(why.into()),
            };
            match ready {
                Ok((leave, (act, mut out))) => {
                    if let Out::Rule { body } = &mut out {
                        let now = value_of(&rules, key(body));
                        let card = card(s);
                        // The record can have a long value shortened, and the page shows that.
                        let recorded = t.proposal(id).and_then(|p| p.shows.as_ref());
                        let tapped = shown.is_none_or(|shown| {
                            schema::same(shown, &card)
                                || recorded.is_some_and(|r| schema::same(shown, &r["now"]))
                        });
                        let let_through = by == Leave::Tap || leave == "at_once";
                        if !let_through || !tapped || !schema::same(&now, &card) {
                            return again(hub, thread, id, now, None, limits).await;
                        }
                        body["if_revision"] = json!(revision);
                        if by == Leave::Tap {
                            body["tapped"] = json!(true);
                        }
                    }
                    let doing = Doing {
                        by,
                        user,
                        id: act,
                        tries: s.tries,
                        out,
                    };
                    create(hub, &name, &doing).await?;
                    doing
                }
                Err(Error::Refused(why)) => {
                    let end = End {
                        state: ProposalState::Refused,
                        at: utc_stamp(hub.clock().now()),
                        by: Some(by),
                        user,
                        reason: Some(why.0),
                        change: None,
                    };
                    step(hub, thread, id, &Step::End(&end), limits).await?;
                    return Ok(());
                }
                Err(e) => return Err(e),
            }
        }
    };
    let made = match &doing.out {
        Out::Decision { decision, .. } => Some(decision),
        _ => None,
    };
    let now = step(hub, thread, id, &Step::Begin(made), limits).await?;
    if now.state != ProposalState::Doing {
        // It has its end, so nothing goes out any more.
        return forget(hub, &name).await;
    }
    match &doing.out {
        Out::Write { .. } | Out::Rule { .. } => Ok(()),
        _ => tell(hub, thread, id, &doing, limits).await,
    }
}

/// Send the note or the event of `doing`, and end the proposal.
async fn tell(hub: &dyn Hub, thread: &str, id: &str, doing: &Doing, limits: &Limits) -> Result<()> {
    match &doing.out {
        Out::Write { .. } | Out::Rule { .. } => return Ok(()),
        Out::Note(note) => {
            // Before the note, so that what becomes of it finds the proposal.
            let carried = Carried {
                thread: thread.to_owned(),
                message: note.message.clone(),
                answer: false,
                model: None,
                proposal: Some(id.to_owned()),
            };
            create(hub, &format!("{NOTE}{}", doing.id), &carried).await?;
            let mut draft = Draft::new("note.said", note.body.clone()).id(&doing.id);
            if let Some(about) = &note.about {
                draft = draft.about(about.clone());
            }
            hub.send_note_to(&note.seat, draft).await?;
        }
        Out::Decision { decision, event } => {
            if let Some(older) = &decision.replaces {
                let newer = DecisionRef {
                    thread: thread.to_owned(),
                    id: decision.id.clone(),
                };
                store::replace(hub, older, &newer, limits).await?;
            }
            let mut draft = Draft::new(DECIDED, event.clone()).id(derived("event", &doing.id));
            if let Some((repo, issue)) = decision.issue.as_deref().and_then(parse_issue) {
                draft = draft.about(About {
                    repo: Some(repo),
                    issue: Some(issue),
                    ..About::default()
                });
            }
            let sent = hub.publish(draft).await?;
            store::placed(hub, thread, sent.place.seq).await?;
        }
    }
    end(hub, thread, id, doing, Ok(None), limits).await
}

/// The end of an act: the change that it made, or why it was refused.
async fn end(
    hub: &dyn Hub,
    thread: &str,
    id: &str,
    doing: &Doing,
    how: std::result::Result<Option<Change>, String>,
    limits: &Limits,
) -> Result<()> {
    let (state, change, reason) = match how {
        Ok(change) => (ProposalState::Done, change, None),
        Err(why) => (ProposalState::Refused, None, Some(why)),
    };
    let end = End {
        state,
        at: utc_stamp(hub.clock().now()),
        by: Some(doing.by),
        user: doing.user.clone(),
        reason,
        change,
    };
    step(hub, thread, id, &Step::End(&end), limits).await?;
    forget(hub, &doing_name(thread, id)).await
}

/// Delete the document of an act that has its end.
async fn forget(hub: &dyn Hub, name: &str) -> Result<()> {
    if let Some(doc) = hub.doc_get(name).await? {
        match hub.doc_delete(name, doc.revision).await {
            Ok(()) | Err(HubError::Conflict { .. }) => {}
            Err(e) => return Err(e.into()),
        }
    }
    Ok(())
}

/// [`forget`], where the act is of a round before the try `tries`: the owner can have tapped
/// again meanwhile, and that one stays.
async fn forget_before(hub: &dyn Hub, name: &str, tries: u32) -> Result<()> {
    if let Some(doc) = hub.doc_get(name).await? {
        let revision = doc.revision;
        if decode::<Doing>(doc)?.tries < tries {
            match hub.doc_delete(name, revision).await {
                Ok(()) | Err(HubError::Conflict { .. }) => {}
                Err(e) => return Err(e.into()),
            }
        }
    }
    Ok(())
}

// ---- A rule ----

/// The key of a request to unit rules.
fn key(body: &Value) -> &str {
    body["key"].as_str().unwrap_or_default()
}

/// Whether each entry of `section` says who made it.
fn signed(section: &str) -> bool {
    schema::section(section).is_some_and(|shape| {
        let entry = match store::is_hold(section) {
            true => &shape["properties"]["holds"]["items"],
            false => &shape["additionalProperties"],
        };
        entry["properties"].get("by").is_some()
    })
}

/// `value` as it is set at `key`: an entry that says who made it says the deputy. Unit rules
/// takes this unit's word for it, so it is never the model's.
fn by_deputy(key: &str, value: &Value, deputy: &str) -> Value {
    let mut value = value.clone();
    if key.contains('.')
        && signed(section(key))
        && let Some(entry) = value.as_object_mut()
    {
        entry.insert("by".into(), json!(deputy));
    }
    value
}

/// Refused where `value` is a hold under another id than the next one, which is all that unit
/// rules takes (`add` in `units/rules/src/dispatch_hold.rs`). An id is never used again, so no
/// tap makes that good.
fn next_hold(rules: &Value, key: &str, value: &Value) -> std::result::Result<(), Refused> {
    let Some((_, id)) = key.split_once('.').filter(|_| store::is_hold(key)) else {
        return Ok(());
    };
    if value.is_null() {
        return Ok(());
    }
    let there = &rules["dispatch_hold"];
    let holds = there["holds"].as_array().into_iter().flatten();
    let after = holds.filter_map(|hold| Some(hold["id"].as_u64()?.saturating_add(1)));
    let next = after.max().unwrap_or(1);
    let next = next.max(there["next"].as_u64().unwrap_or(1)).max(1);
    if id == next.to_string() && value["id"].as_u64() == Some(next) {
        return Ok(());
    }
    Err(refuse(format!(
        "a new hold takes the next id, and that is {next} now: propose it again as \
         dispatch_hold.{next}"
    )))
}

/// The value of its key that the card of a rule shows.
fn card(s: &Proposed) -> Value {
    let shows = s.proposal.shows.as_ref();
    shows.map(|shows| shows["now"].clone()).unwrap_or_default()
}

/// Show the card again, with the value `now`: the proposal waits for a tap, whatever let it
/// through before. `tried`: the try that ended so, after which its act goes.
///
/// The proposal's own document comes first. From then on the tap is spent, and an act that
/// is there is left over, so a stop after any step is made good by [`tap`] or [`send`].
async fn again(
    hub: &dyn Hub,
    thread: &str,
    id: &str,
    now: Value,
    tried: Option<u32>,
    limits: &Limits,
) -> Result<()> {
    let name = proposed_name(thread, id);
    let (shows, tries) = loop {
        let Some(doc) = hub.doc_get(&name).await? else {
            return Err(HubError::Invalid(format!("{name} is gone")).into());
        };
        let revision = doc.revision;
        let mut s: Proposed = decode(doc)?;
        if s.at_once {
            // Before the document says so, so that a stop between the two is made good.
            give_back(hub, thread, &s.proposal).await?;
        }
        s.spent.extend(s.tap.take());
        s.at_once = false;
        s.tries = s.tries.max(tried.map_or(0, |tried| tried + 1));
        if let Some(shows) = &mut s.proposal.shows {
            shows["now"] = now.clone();
        }
        if written(hub.doc_update(&name, encode(&s), revision).await)? {
            break (s.proposal.shows, s.tries);
        }
    };
    let back = Step::Again {
        shows: &shows,
        back: tried.is_some(),
    };
    step(hub, thread, id, &back, limits).await?;
    match tried {
        Some(_) => forget_before(hub, &doing_name(thread, id), tries).await,
        None => Ok(()),
    }
}

/// The rules were changed between the reading and the request, and nothing was written. The
/// row and the key are looked at again: the next try, the card, or the end.
async fn stale(
    hub: &dyn Hub,
    thread: &str,
    s: &Proposed,
    doing: &Doing,
    body: &Value,
    limits: &Limits,
) -> Result<Sent> {
    let id = &s.proposal.id;
    let (rules, revision) = rules(hub).await?;
    let free = next_hold(&rules, key(body), &body["value"]);
    let leave = match row(&rules, s).and_then(|leave| free.map(|()| leave)) {
        Ok(leave) => leave,
        Err(why) => {
            end(hub, thread, id, doing, Err(why.0), limits).await?;
            return Ok(Sent::Ended);
        }
    };
    let now = value_of(&rules, key(body));
    // The table can want a tap by now.
    let let_through = doing.by == Leave::Tap || leave == "at_once";
    if !let_through || !schema::same(&now, &card(s)) {
        again(hub, thread, id, now, Some(doing.tries), limits).await?;
        return Ok(Sent::Ended);
    }
    next_try(hub, thread, id, doing, Some(revision)).await?;
    Ok(match body["if_revision"].as_u64() == Some(revision) {
        true => Sent::Later("the rules were changed, and that is not to be read yet".into()),
        false => Sent::Stale,
    })
}

/// What unit rules did, from its reply.
fn rule_change(doing: &Doing, body: &Value, value: &Value, at: String) -> Change {
    let (key, then) = (key(body), &body["value"]);
    let what = match then.is_null() {
        true => format!("Took {key} out of the rules"),
        false => format!("Set {key} to {then}"),
    };
    Change {
        id: doing.id.clone(),
        at,
        kind: match store::is_hold(key) {
            true => ChangeKind::Hold,
            false => ChangeKind::Rule,
        },
        what: decision_line(&what),
        by: doing.by,
        repo: None,
        issue: None,
        pr: None,
        key: Some(key.to_owned()),
        revision: value["revision"].as_u64(),
    }
}

// ---- The owner's tap ----

/// Refused unless the accept `msg` proves the owner: from the page with a passkey session, or
/// from the operator, who relays it.
pub(crate) fn proved(msg: &Message) -> std::result::Result<(), Refused> {
    match msg.env.sender.as_str() {
        OPERATOR => Ok(()),
        "console" if msg.body["session"].is_string() => Ok(()),
        "console" => Err(refuse(
            "a tap counts only in a session that a passkey opened: sign in with it",
        )),
        from => Err(refuse(format!(
            "a proposal is accepted on the page or through the operator, not from {from}"
        ))),
    }
}

/// Refused where `tap` lets a change of the table of powers through without a touch of the
/// passkey of its own, not older than the settings say. The operator's word stands for it.
fn touched(hub: &dyn Hub, s: &Proposed, tap: &Tap, limits: &Limits) -> Result<()> {
    let request = s.proposal.request.as_ref().unwrap_or(&Value::Null);
    let powers = s.proposal.act == Act::Rule && section(key(&request["body"])) == "powers";
    if !powers || !tap.accept || tap.relayed {
        return Ok(());
    }
    let age = tap.touched_at.as_deref().and_then(parse_stamp);
    let age = age.map(|at| (hub.clock().now() - at).num_seconds().abs());
    if age.is_some_and(|age| age <= limits.touch) {
        return Ok(());
    }
    Err(refuse(format!(
        "a change of powers needs a new touch of the passkey, at most {} seconds old: touch it \
         and tap again",
        limits.touch
    ))
    .into())
}

/// Refused where `tap` lets a rule through and does not say which value its card showed. The
/// operator can leave that out while there was one card only.
fn says_shown(s: &Proposed, tap: &Tap) -> std::result::Result<(), Refused> {
    let rule = matches!(s.proposal.act, Act::Rule | Act::Way);
    if !rule || !tap.accept || tap.shown.is_some() || (tap.relayed && s.spent.is_empty()) {
        return Ok(());
    }
    Err(refuse(match tap.relayed {
        true => {
            "the card was shown again with another value: say which one the owner saw, with \
             --shown"
        }
        false => {
            "a tap on a change of the rules says which value the card showed: load the page again"
        }
    }))
}

/// Refused where the proposal does not wait for `tap`, unless that is one that it had.
pub(crate) async fn may_tap(
    hub: &dyn Hub,
    thread: &str,
    id: &str,
    tap: &Tap,
    limits: &Limits,
) -> Result<()> {
    let s = read::<Proposed>(hub, &proposed_name(thread, id)).await?;
    let t = thread_doc(hub, thread).await?.map(|(t, _)| t);
    let (Some(s), Some(t)) = (s, t) else {
        return Err(refuse(format!("no proposal {id} in {thread}")).into());
    };
    if s.tap.as_ref() == Some(&tap.request) || s.spent.contains(&tap.request) {
        return Ok(());
    }
    let state = t.proposal(id).or(s.last.as_ref()).map(|p| p.state);
    match state {
        Some(ProposalState::Waiting) if s.tap.is_none() => {
            says_shown(&s, tap)?;
            touched(hub, &s, tap, limits)
        }
        Some(state) => Err(refuse(format!(
            "proposal {id} does not wait for a tap: it is {state}"
        ))
        .into()),
        None => Err(refuse(format!("proposal {id} is not recorded yet")).into()),
    }
}

/// Take the tap that [`may_tap`] let through; whether it was taken before.
pub(crate) async fn tap(
    hub: &dyn Hub,
    thread: &str,
    id: &str,
    tap: &Tap,
    limits: &Limits,
) -> Result<bool> {
    let name = proposed_name(thread, id);
    let (s, repeated) = loop {
        let Some(doc) = hub.doc_get(&name).await? else {
            return Err(refuse(format!("no proposal {id} in {thread}")).into());
        };
        let revision = doc.revision;
        let mut s: Proposed = decode(doc)?;
        if s.spent.contains(&tap.request) {
            // It is no tap on the card of now, which a stop can have kept from the record.
            let shows = &s.proposal.shows;
            let back = false;
            step(hub, thread, id, &Step::Again { shows, back }, limits).await?;
            return Ok(true);
        }
        match &s.tap {
            Some(request) if *request == tap.request => break (s, true),
            Some(_) => return Err(refuse(format!("proposal {id} had its tap")).into()),
            None => {}
        }
        s.tap = Some(tap.request.clone());
        if written(hub.doc_update(&name, encode(&s), revision).await)? {
            break (s, false);
        }
    };
    if tap.accept {
        let (user, shown) = (tap.user.clone(), tap.shown.as_ref());
        begin(hub, thread, &s, Leave::Tap, user, shown, limits).await?;
    } else {
        let end = End {
            state: ProposalState::Declined,
            at: utc_stamp(hub.clock().now()),
            by: None,
            user: tap.user.clone(),
            reason: None,
            change: None,
        };
        step(hub, thread, id, &Step::End(&end), limits).await?;
    }
    Ok(repeated)
}

// ---- A question that was passed on ----

fn was_asked(p: &Proposal, seat: &str) -> bool {
    p.act == Act::Pass
        && p.to.as_deref() == Some(seat)
        && matches!(p.state, ProposalState::Doing | ProposalState::Done)
}

/// Whether the seat that sent `msg` was passed a question of `thread`. From the time that the
/// note is on its way: the unit can stop between the note and the word that it went.
pub(crate) async fn passed_to(hub: &dyn Hub, thread: &str, msg: &Message) -> Result<bool> {
    let name = match msg.env.from_seat() {
        Some(Seat::Control { name } | Seat::Topic { name, .. }) => name,
        _ => return Ok(false),
    };
    let Some((t, _)) = thread_doc(hub, thread).await? else {
        return Ok(false);
    };
    if t.proposals.iter().any(|p| was_asked(p, &name)) {
        return Ok(true);
    }
    if t.cut {
        for doc in hub.doc_keys(&format!("{PROPOSED}{thread}.")).await? {
            let s = read::<Proposed>(hub, &doc).await?;
            if s.and_then(|s| s.last)
                .is_some_and(|last| was_asked(&last, &name))
            {
                return Ok(true);
            }
        }
    }
    Ok(false)
}

/// Whether `fate` is new to `p`. A note that no seat took did not reach anybody, so its proposal
/// is not done.
fn settle(p: &mut Proposal, fate: &Fate, at: &str) -> bool {
    if p.fate.known() {
        return false;
    }
    p.fate = fate.clone();
    if let Some(why) = &fate.dropped {
        p.state = ProposalState::Refused;
        p.reason = Some(format!("no seat took the note: {why}"));
        p.ended_at.get_or_insert_with(|| at.to_owned());
    }
    true
}

/// Record what became of the note that passed a question on, once.
pub(crate) async fn note_ended(
    hub: &dyn Hub,
    thread: &str,
    id: &str,
    fate: &Fate,
    at: &str,
) -> Result<()> {
    loop {
        let Some((mut t, revision)) = thread_doc(hub, thread).await? else {
            return Ok(());
        };
        let done = if let Some(p) = t.proposals.iter_mut().find(|p| p.id == id) {
            if !settle(p, fate, at) {
                return Ok(());
            }
            let name = format!("{THREAD}{thread}");
            hub.doc_update(&name, encode(&t), revision).await
        } else {
            let name = proposed_name(thread, id);
            let Some(doc) = hub.doc_get(&name).await? else {
                return Ok(());
            };
            let revision = doc.revision;
            let mut s: Proposed = decode(doc)?;
            if !s.last.as_mut().is_some_and(|p| settle(p, fate, at)) {
                return Ok(());
            }
            hub.doc_update(&name, encode(&s), revision).await
        };
        if written(done)? {
            return Ok(());
        }
    }
}

// ---- The requests ----

/// Stands for the list of what is on its way, where that cannot be read.
const LIST: &str = "the list";

/// The task that sends what is let through and waits for the replies.
#[derive(Default)]
pub struct Work {
    new: Notify,
    /// The acts that were sent and have no end yet, by their documents, and why.
    late: Mutex<BTreeMap<String, String>>,
}

impl Work {
    /// Something can be on its way.
    pub fn wake(&self) {
        self.new.notify_one();
    }

    fn late(&self) -> MutexGuard<'_, BTreeMap<String, String>> {
        self.late.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub fn check(&self) -> Check {
        let late = self.late();
        match late.first_key_value() {
            None => Check::ok("proposals", "every act that was let through has its end"),
            Some((name, why)) => Check::warn(
                "proposals",
                format!(
                    "{} without an end, first {}: {why}",
                    late.len(),
                    name.strip_prefix(DOING).unwrap_or(name)
                ),
                "see the health of the unit that is asked; the same request goes out again",
            ),
        }
    }

    /// Send for good, first what a stop left on its way. The acts go out side by side, so one
    /// that waits holds up no other, also none that comes later. One without an end goes out
    /// again after `act_wait_seconds`.
    pub async fn run(&self, hub: &dyn Hub, live: &Live, index: &Arc<Index>) {
        let hub: &dyn Hub = &Noted { hub, index };
        let clock = hub.clock();
        let mut going = FuturesUnordered::new();
        let mut busy = BTreeSet::new();
        // Until when each is left alone.
        let mut held = BTreeMap::<String, Time>::new();
        // To read the list now; and once one of those that are busy is back, as its document can
        // be newer than what it read.
        let (mut list, mut missed) = (true, false);
        loop {
            if std::mem::take(&mut list) {
                match hub.doc_keys(DOING).await {
                    Ok(names) => {
                        self.late().retain(|name, _| names.contains(name));
                        for name in names {
                            if busy.contains(&name) {
                                missed = true;
                            } else if !held.contains_key(&name) {
                                busy.insert(name.clone());
                                going.push(one(hub, name, live));
                            }
                        }
                    }
                    Err(e) => {
                        self.late().insert(LIST.into(), e.to_string());
                        held.insert(LIST.into(), clock.now() + live.refresh().act_wait());
                    }
                }
            }
            let due = held.values().min().copied();
            let timer = async {
                match due {
                    Some(at) => clock.until(at).await,
                    None => std::future::pending().await,
                }
            };
            tokio::select! {
                () = self.new.notified() => list = true,
                Some((name, how)) = going.next() => {
                    busy.remove(&name);
                    let why = match how {
                        Ok(why) => why,
                        Err(e) => Some(e.to_string()),
                    };
                    if let Some(why) = why {
                        tracing::warn!(act = name, %why, "an act has no end yet");
                        held.insert(name.clone(), clock.now() + live.refresh().act_wait());
                        self.late().insert(name, why);
                    } else {
                        self.late().remove(&name);
                    }
                    list = std::mem::take(&mut missed);
                }
                () = timer => {
                    let now = clock.now();
                    held.retain(|_, until| *until > now);
                    list = true;
                }
            }
        }
    }
}

/// What became of one [`send`].
enum Sent {
    /// Nothing is left to be sent.
    Ended,
    /// The next try is written down, and goes now.
    Stale,
    /// It has no end yet, and why.
    Later(String),
}

/// [`send`] of the document `name`, with that name.
async fn one(hub: &dyn Hub, name: String, live: &Live) -> (String, Result<Option<String>>) {
    let key = name.strip_prefix(DOING).unwrap_or_default();
    let how = match key.split_once('.') {
        Some((thread, id)) => loop {
            match send(hub, thread, id, live).await {
                Ok(Sent::Stale) => {}
                Ok(Sent::Ended) => break Ok(None),
                Ok(Sent::Later(why)) => break Ok(Some(why)),
                Err(e) => break Err(e),
            }
        },
        None => Ok(None),
    };
    (name, how)
}

/// How the kit begins its refusal of a request that it did not hand on.
const LATE: &str = "late: ";

/// Whether a refusal says only that the outcome is not known, or that nothing was tried. The
/// same write goes out again then, by a new request ([`Doing::request`]): under its key the
/// forge adaptor makes it once. Its reply has no field for this, so these are its words
/// (`units/forge/src/adaptor/write.rs`) and the kit's for a request that it did not hand on.
fn undecided(why: &str) -> bool {
    [
        LATE,
        "not confirmed in time",
        "the time of the request is over",
        "the hub could not be read or written",
    ]
    .iter()
    .any(|words| why.starts_with(words))
        || why.contains("Ask again under the same key")
}

/// Send what is on its way, as it was written down.
async fn send(hub: &dyn Hub, thread: &str, id: &str, live: &Live) -> Result<Sent> {
    let tuning = live.refresh();
    let limits = &tuning.limits();
    // The state before the act: one that is left over is then seen as that also where the
    // owner taps again meanwhile.
    let now = thread_doc(hub, thread).await?;
    let now = now.and_then(|(t, _)| t.proposal(id).map(|p| p.state));
    let name = doing_name(thread, id);
    let Some(doing) = read::<Doing>(hub, &name).await? else {
        return Ok(Sent::Ended);
    };
    let Some(s) = read::<Proposed>(hub, &proposed_name(thread, id)).await? else {
        return Err(HubError::Invalid(format!("no proposal {id} in {thread}")).into());
    };
    // The record can have dropped it.
    let now = now.or(s.last.as_ref().map(|last| last.state));
    if doing.tries < s.tries {
        // The unit was stopped while it showed the card again.
        if now == Some(ProposalState::Doing) {
            let shows = &s.proposal.shows;
            let back = true;
            step(hub, thread, id, &Step::Again { shows, back }, limits).await?;
        }
        forget_before(hub, &name, s.tries).await?;
        return Ok(Sent::Ended);
    }
    match now {
        Some(ProposalState::Doing) => {}
        // The record does not say so yet: what let it through comes again, and goes on with it.
        None | Some(ProposalState::Waiting) => return Ok(Sent::Ended),
        // The unit was stopped before the document went. Nothing goes out any more.
        Some(_) => {
            forget(hub, &name).await?;
            return Ok(Sent::Ended);
        }
    }
    let (kind, v, body) = match &doing.out {
        Out::Write { body } => (WRITE, WRITE_V, body),
        Out::Rule { body } => (SET, SET_V, body),
        _ => {
            tell(hub, thread, id, &doing, limits).await?;
            return Ok(Sent::Ended);
        }
    };
    let rule = kind == SET;
    let draft = Draft::new(kind, body.clone()).v(v).id(doing.request());
    let until = hub.clock().now() + tuning.act_wait();
    let reply = match hub.request(draft, until).await? {
        // Asked again under its id: its reply can still come.
        Answer::NoAnswer { .. } => return Ok(Sent::Later("no reply in time".into())),
        Answer::Reply(m) => Reply::of(&m.body).map(|(_, reply)| reply),
    };
    let unreadable = || Ok(Sent::Later("its reply cannot be read".into()));
    let Some(reply) = reply.map(Reply::with_reason) else {
        // Under another id a rule that is set already would look like another's change.
        if !rule {
            next_try(hub, thread, id, &doing, None).await?;
        }
        return unreadable();
    };
    let at = utc_stamp(hub.clock().now());
    let value = reply.value.unwrap_or_default();
    let how = match reply.state {
        State::Accepted => return Ok(Sent::Later("accepted, and not done yet".into())),
        // Which keys always need a tap, unit rules alone knows.
        State::Refused if rule && doing.by == Leave::Table && value["needs"] == "tap" => {
            let (rules, _) = rules(hub).await?;
            let now = value_of(&rules, key(body));
            again(hub, thread, id, now, Some(doing.tries), limits).await?;
            return Ok(Sent::Ended);
        }
        State::Refused => {
            let why = reply.reason.unwrap_or_default();
            // Unit rules refuses for good. Only the kit's word says that it was not asked.
            let open = match rule {
                true => why.starts_with(LATE),
                false => undecided(&why),
            };
            if open {
                next_try(hub, thread, id, &doing, None).await?;
                return Ok(Sent::Later(why));
            }
            Err(why)
        }
        State::Done if rule => match value["state"].as_str() {
            Some("changed") => Ok(Some(rule_change(&doing, body, &value, at))),
            // The key had this value already, so nothing was changed.
            Some("unchanged") => Ok(None),
            Some("stale") => return stale(hub, thread, &s, &doing, body, limits).await,
            _ => return unreadable(),
        },
        State::Done => change(&doing, body, &value, at).map(Some),
    };
    end(hub, thread, id, &doing, how, limits).await?;
    Ok(Sent::Ended)
}

/// Write down that the request of `doing` was answered and left the outcome open, before the
/// next one goes; that one of a rule is at the revision `rules`. Where this fails the same answer is
/// read again, and it is done then.
async fn next_try(
    hub: &dyn Hub,
    thread: &str,
    id: &str,
    doing: &Doing,
    rules: Option<u64>,
) -> Result<()> {
    let name = doing_name(thread, id);
    while let Some(doc) = hub.doc_get(&name).await? {
        let revision = doc.revision;
        let mut now: Doing = decode(doc)?;
        if now.tries != doing.tries {
            break;
        }
        now.tries += 1;
        if let (Out::Rule { body }, Some(rules)) = (&mut now.out, rules) {
            body["if_revision"] = json!(rules);
        }
        if written(hub.doc_update(&name, encode(&now), revision).await)? {
            break;
        }
    }
    Ok(())
}

/// What a write of the forge did, from its reply.
fn change(
    doing: &Doing,
    body: &Value,
    value: &Value,
    at: String,
) -> std::result::Result<Change, String> {
    let op = body["op"].as_str().unwrap_or_default();
    let number = match op {
        "create_issue" => value["number"].as_u64(),
        _ => body["number"].as_u64(),
    };
    let (kind, what) = match op {
        "create_issue" => {
            let title = body["title"].as_str().unwrap_or_default();
            (ChangeKind::Task, format!("Filed: {title}"))
        }
        "post_comment" if value["outcome"] == "declined" => {
            return Err("the forge took no comment there".into());
        }
        "post_comment" => (ChangeKind::Comment, "Added a comment".into()),
        "add_label" => (ChangeKind::Priority, "Set the priority".into()),
        _ => (ChangeKind::Priority, "Took the priority off".into()),
    };
    Ok(Change {
        id: doing.id.clone(),
        at,
        kind,
        // One line, as a decision's.
        what: decision_line(&what),
        by: doing.by,
        repo: body["repo"].as_str().map(str::to_owned),
        issue: number,
        pr: None,
        key: None,
        revision: None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_key_is_read_as_unit_rules_writes_it() {
        let rules = json!({
            "tasks_in_hand": 6,
            "fleet": { "open_prs": { "a.b": 4 } },
            "accounts": { "a": { "host": "host-a" }, "a.b": { "host": "host-b" } },
            "dispatch_hold": { "next": 8, "holds": [{ "id": 7, "reason": "x" }] },
        });
        for (key, value) in [
            ("tasks_in_hand", json!(6)),
            ("fleet.open_prs.a.b", json!(4)),
            ("fleet.open_prs.demo", Value::Null),
            ("accounts.a.b", json!({ "host": "host-b" })),
            // One name of the map, and no field of the account.
            ("accounts.a.host", Value::Null),
            ("dispatch_hold.7", json!({ "id": 7, "reason": "x" })),
            ("dispatch_hold.8", Value::Null),
            ("mix", Value::Null),
            ("no_section.a", Value::Null),
        ] {
            assert_eq!(value_of(&rules, key), value, "{key}");
        }
    }
}
