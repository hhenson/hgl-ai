//! What a task has cost so far (`evt.usage.cost.v1`), counted from `evt.roles.run.v2` and
//! the bindings that `evt.bridge.seat.v1` states.
//!
//! `doc.usage.task.<repo>.<issue>` is private to usage. It keeps each run by its event's
//! id under its worker and binding number, so the same events give the same figures in any
//! order and however often they come.

use std::collections::{BTreeMap, BTreeSet};

use anyhow::{Context, Result, ensure};
use hgl_ai_kit::hub::EVENTS;
use hgl_ai_kit::{
    About, Doc, Draft, EventStep, Hub, HubError, Message, Place, Seat, Time, key_token,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use crate::run::{ProviderTurnUsage, RunSeat};
use crate::{schema, store};

pub const RUN: &str = "evt.roles.run";
pub const SEAT: &str = "evt.bridge.seat";
pub const COST: &str = "evt.usage.cost";
/// Present once the events from before the first start with this fold are counted.
const HISTORY: &str = "doc.usage.task-history";

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct Task {
    pub repo: String,
    pub issue: u64,
}

impl Task {
    pub fn doc_name(&self) -> Result<String> {
        let repo = key_token(&self.repo).map_err(anyhow::Error::msg)?;
        Ok(format!("doc.usage.task.{repo}.{}", self.issue))
    }
}

/// One run's tokens in and out, as reported: `None` is unknown and stays so.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Tokens(pub Option<u64>, pub Option<u64>);

impl Tokens {
    /// Add the known readings of `more`: a side stays unknown until one is known.
    pub(crate) fn add(&mut self, more: Self) -> Result<(), String> {
        let sum = |a: Option<u64>, b: Option<u64>| match (a, b) {
            (Some(a), Some(b)) => plus(a, b).map(Some),
            (a, b) => Ok(a.or(b)),
        };
        *self = Self(sum(self.0, more.0)?, sum(self.1, more.1)?);
        Ok(())
    }

    /// `None` while either side is unknown, since `figure.v1` has no unknown and a zero
    /// would claim one.
    fn known(self) -> Option<Figure> {
        let (input, output) = self.0.zip(self.1)?;
        Some(Figure { input, output })
    }

    /// `figure.v1`, tokens only.
    pub(crate) fn figure(self) -> Option<Value> {
        self.known().map(Figure::value)
    }
}

/// Runs by the id of their event.
pub(crate) type Runs = BTreeMap<String, Tokens>;

/// Where a binding is, as its bridge stated it. The pin updater's is of the host alone.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Bound {
    pub host: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub account: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    /// Absent: none was stated, and nothing is inferred.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effort: Option<String>,
}

impl Bound {
    /// `binding.v1`.
    fn value(&self, number: u64) -> Value {
        let mut value = json!(self);
        value["number"] = json!(number);
        value
    }
}

/// The work under one binding. Runs without `bound` came before their binding: they are
/// kept, and stated once it comes.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
struct Work {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    bound: Option<Bound>,
    #[serde(default)]
    runs: Runs,
}

/// `doc.usage.task.<repo>.<issue>`.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct TaskUsage {
    /// By the worker's role, then the binding's number.
    #[serde(default)]
    workers: BTreeMap<String, BTreeMap<u64, Work>>,
    /// By the control seat whose topic ran.
    #[serde(default)]
    control: BTreeMap<String, Runs>,
}

/// What one event adds to its task.
#[derive(Debug, Clone, PartialEq)]
pub enum Change {
    Run {
        seat: Seat,
        binding: u64,
        event: String,
        tokens: Tokens,
    },
    Bound {
        role: String,
        number: u64,
        bound: Bound,
    },
}

#[derive(Clone, Copy)]
struct Figure {
    input: u64,
    output: u64,
}

impl Figure {
    /// The sum of the known readings; `None` while either side has none.
    fn of(runs: &Runs) -> Result<Option<Self>, String> {
        let mut sum = Tokens::default();
        for tokens in runs.values() {
            sum.add(*tokens)?;
        }
        Ok(sum.known())
    }

    fn add(sum: &mut Option<Self>, more: Self) -> Result<(), String> {
        *sum = Some(match *sum {
            None => more,
            Some(sum) => Self {
                input: plus(sum.input, more.input)?,
                output: plus(sum.output, more.output)?,
            },
        });
        Ok(())
    }

    /// `figure.v1`, tokens only.
    fn value(self) -> Value {
        json!({"input_tokens": self.input, "output_tokens": self.output})
    }
}

fn plus(a: u64, b: u64) -> Result<u64, String> {
    a.checked_add(b)
        .ok_or_else(|| "the tokens are too many to count".into())
}

/// The host whose bridge sent `msg`. Each host's bridge has its own identity, which the hub
/// proves, and reports that host alone (hgl-ai#2987).
pub(crate) fn bridge_host(msg: &Message) -> Result<&str, String> {
    let Some(host) = msg.env.sender.strip_prefix("bridge.") else {
        return Err("missing bridge host".into());
    };
    if msg.body.get("host").is_some_and(|named| named != host) {
        return Err("wrong bridge host".into());
    }
    Ok(host)
}

/// What `msg` adds and to which task. `None`: it is read and adds nothing, as a control
/// seat's or a legacy run, which names no task. `Err`: it is refused.
pub fn read(msg: &Message) -> Result<Option<(Task, Change)>, String> {
    let kind = msg.env.kind.as_str();
    let v = if kind == RUN { 2 } else { 1 };
    if msg.env.v != v {
        return Err(format!("unsupported {kind} v{}", msg.env.v));
    }
    if !schema::accepts(&format!("{kind}.v{v}"), &msg.body) {
        return Err(format!("invalid {kind}.v{v}"));
    }
    let host = bridge_host(msg)?;
    match kind {
        RUN => read_run(msg),
        SEAT => read_bound(msg, host),
        _ => Err(format!("{kind} is not counted")),
    }
}

fn read_run(msg: &Message) -> Result<Option<(Task, Change)>, String> {
    let run: ProviderTurnUsage =
        serde_json::from_value(msg.body.clone()).map_err(|e| format!("invalid {RUN}.v2: {e}"))?;
    run.validate().map_err(|e| e.to_string())?;
    let (RunSeat::Parts(seat), Some(task), Some(binding)) = (run.seat, run.task, run.binding)
    else {
        return Ok(None);
    };
    of_task(&seat, &task)?;
    let change = Change::Run {
        seat,
        binding,
        event: msg.env.id.clone(),
        tokens: Tokens(run.input_tokens, run.output_tokens),
    };
    Ok(Some((task, change)))
}

fn read_bound(msg: &Message, host: &str) -> Result<Option<(Task, Change)>, String> {
    let body = &msg.body;
    if body["state"] != "bound" {
        return Ok(None);
    }
    let invalid = |e: serde_json::Error| format!("invalid {SEAT}.v1: {e}");
    let seat: Seat = serde_json::from_value(body["seat"].clone()).map_err(invalid)?;
    let task: Task = serde_json::from_value(body["task"].clone()).map_err(invalid)?;
    of_task(&seat, &task)?;
    // A topic's cost is stated without its bindings.
    let Seat::Worker { role, .. } = seat else {
        return Ok(None);
    };
    let binding = &body["binding"];
    if binding.get("host").is_some_and(|named| named != host) {
        return Err("a binding of another host".into());
    }
    let number = binding["number"].as_u64().ok_or("no binding number")?;
    let text = |field: &str| binding[field].as_str().map(str::to_owned);
    let mut bound = Bound {
        host: host.to_owned(),
        account: text("account"),
        model: text("model"),
        effort: None,
    };
    if !schema::accepts("binding.v1", &bound.value(number))
        || (role == "pin") != bound.account.is_none()
    {
        return Err("a binding without the login and model of its role".into());
    }
    // The event states the effort beside the binding, and in a wider form than `binding.v1`
    // takes: one that does not fit is left out, and the binding still counts.
    if let Some(effort) = body["effort"].as_str().filter(|_| role != "pin") {
        bound.effort = Some(effort.to_owned());
        if !schema::accepts("binding.v1", &bound.value(number)) {
            tracing::warn!(
                id = msg.env.id,
                "a binding's effort does not fit binding.v1"
            );
            bound.effort = None;
        }
    }
    let change = Change::Bound {
        role,
        number,
        bound,
    };
    Ok(Some((task, change)))
}

fn of_task(seat: &Seat, task: &Task) -> Result<(), String> {
    match seat {
        Seat::Worker { repo, issue, .. } | Seat::Topic { repo, issue, .. }
            if *repo == task.repo && *issue == task.issue =>
        {
            Ok(())
        }
        _ => Err("the seat is not of the task".into()),
    }
}

impl TaskUsage {
    /// The standing binding for `role` and `number`, if one was stated.
    pub fn binding(&self, role: &str, number: u64) -> Option<&Bound> {
        self.workers
            .get(role)
            .and_then(|bindings| bindings.get(&number))
            .and_then(|work| work.bound.as_ref())
    }

    /// Whether `change` was new. A binding once stated stays as it was stated.
    pub fn apply(&mut self, change: &Change) -> Result<bool, String> {
        match change {
            Change::Run {
                seat,
                binding,
                event,
                tokens,
            } => {
                let runs = match seat {
                    Seat::Worker { role, .. } => {
                        let bindings = self.workers.entry(role.clone()).or_default();
                        &mut bindings.entry(*binding).or_default().runs
                    }
                    Seat::Topic { name, .. } => self.control.entry(name.clone()).or_default(),
                    Seat::Control { .. } => return Err("a control seat has no task".into()),
                };
                if runs.contains_key(event) {
                    return Ok(false);
                }
                runs.insert(event.clone(), *tokens);
                Ok(true)
            }
            Change::Bound {
                role,
                number,
                bound,
            } => {
                let bindings = self.workers.entry(role.clone()).or_default();
                let work = bindings.entry(*number).or_default();
                match &work.bound {
                    Some(held) if held == bound => Ok(false),
                    Some(_) => Err(format!("binding {number} was stated otherwise before")),
                    None => {
                        work.bound = Some(bound.clone());
                        Ok(true)
                    }
                }
            }
        }
    }

    /// Whether a figure can rest on `change`: a run, or a binding that has runs.
    fn counts(&self, change: &Change) -> bool {
        match change {
            Change::Run { .. } => true,
            Change::Bound { role, number, .. } => self
                .workers
                .get(role)
                .and_then(|bindings| bindings.get(number))
                .is_some_and(|work| !work.runs.is_empty()),
        }
    }

    /// The body of `evt.usage.cost.v1`: the whole so far. What waits for its binding, or
    /// has no known reading, is in no sum, so each total is that of its parts. `None`:
    /// there is nothing to state yet.
    pub fn statement(&self, task: &Task) -> Result<Option<Value>, String> {
        let mut total = None;
        let mut workers = Vec::new();
        for (role, bindings) in &self.workers {
            let mut cost = None;
            let mut rows = Vec::new();
            for (number, work) in bindings {
                let (Some(bound), Some(figure)) = (&work.bound, Figure::of(&work.runs)?) else {
                    continue;
                };
                Figure::add(&mut cost, figure)?;
                let mut row = bound.value(*number);
                row["cost"] = figure.value();
                rows.push(row);
            }
            let Some(cost) = cost else {
                continue;
            };
            Figure::add(&mut total, cost)?;
            let worker = Seat::Worker {
                role: role.clone(),
                repo: task.repo.clone(),
                issue: task.issue,
            };
            workers.push(json!({"worker": worker, "cost": cost.value(), "bindings": rows}));
        }
        let mut control = Vec::new();
        for (name, runs) in &self.control {
            let Some(figure) = Figure::of(runs)? else {
                continue;
            };
            Figure::add(&mut total, figure)?;
            let seat = Seat::Topic {
                name: name.clone(),
                repo: task.repo.clone(),
                issue: task.issue,
            };
            control.push(json!({"seat": seat, "cost": figure.value()}));
        }
        let Some(total) = total else {
            return Ok(None);
        };
        let mut body = json!({"task": task, "cost": total.value(), "workers": workers});
        if !control.is_empty() {
            body["control"] = json!(control);
        }
        Ok(Some(body))
    }
}

/// The record of `task`, empty where there is none.
async fn load(hub: &dyn Hub, task: &Task) -> Result<(Option<Doc>, TaskUsage)> {
    let name = task.doc_name()?;
    let doc = hub.doc_get(&name).await?;
    let usage = match &doc {
        Some(doc) => serde_json::from_value(doc.value.clone()).with_context(|| {
            format!(
                "{name} cannot be read; `hgl-ai usage override skip MESSAGE --reason REASON` sets one \
                     event of the task aside"
            )
        })?,
        None => TaskUsage::default(),
    };
    Ok((doc, usage))
}

/// Record `change` and give whether there are figures to state. The inner `Err` refuses it.
async fn record(hub: &dyn Hub, task: &Task, change: &Change) -> Result<Result<bool, String>> {
    let name = task.doc_name()?;
    loop {
        let (doc, mut usage) = load(hub, task).await?;
        let folded = usage
            .apply(change)
            .and_then(|new| Ok((new, usage.statement(task)?)));
        let (new, body) = match folded {
            Ok(folded) => folded,
            Err(why) => return Ok(Err(why)),
        };
        if new {
            let value = serde_json::to_value(&usage)?;
            let written = match &doc {
                Some(doc) => hub.doc_update(&name, value, doc.revision).await,
                None => hub.doc_create(&name, value).await,
            };
            match written {
                Ok(_) => {}
                Err(HubError::Conflict { .. }) => continue,
                Err(e) => return Err(e.into()),
            }
        }
        return Ok(Ok(body.is_some() && usage.counts(change)));
    }
}

/// The task's figures as recorded now, in the form of [`COST`].
async fn recorded(hub: &dyn Hub, task: &Task) -> Result<Option<Value>> {
    let (_, usage) = load(hub, task).await?;
    let body = usage.statement(task).map_err(anyhow::Error::msg)?;
    ensure!(
        body.as_ref()
            .is_none_or(|body| schema::accepts("evt.usage.cost.v1", body)),
        "the figures of {}#{} do not fit {COST}.v1",
        task.repo,
        task.issue
    );
    Ok(body)
}

/// `doc.usage.task-cost.<repo>.<issue>`, private: what is known of the task's statements, so
/// that none has to be looked for on the stream.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
struct Said {
    /// The statement with the highest place.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    last: Option<Statement>,
    /// Those that may be published or not, by the event that each is made for.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    open: BTreeMap<String, Draught>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
struct Statement {
    place: u64,
    /// The stream that gave the place, by the time that it was made: a stream made again
    /// counts from the start, and has none of the statements before.
    stream: Time,
    /// [`figures_id`] of its body.
    figures: String,
}

/// A statement to be published under `id`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
struct Draught {
    id: String,
    body: Value,
}

fn figures_id(body: &Value) -> String {
    format!("usage-cost-{:x}", Sha256::digest(body.to_string()))
}

/// The document of the task's statements. One that cannot be read is made anew: it is only
/// what is known of the stream.
fn read_said(name: &str, doc: Option<&Doc>) -> Said {
    let Some(doc) = doc else {
        return Said::default();
    };
    serde_json::from_value(doc.value.clone()).unwrap_or_else(|e| {
        tracing::warn!(
            name,
            "what is known of a task's statements is made anew: {e}"
        );
        Said::default()
    })
}

async fn say(hub: &dyn Hub, task: &Task, draught: &Draught) -> Result<u64> {
    let about = About {
        repo: Some(task.repo.clone()),
        issue: Some(task.issue),
        ..About::default()
    };
    let draft = Draft::new(COST, draught.body.clone())
        .id(draught.id.clone())
        .about(about);
    Ok(hub.publish(draft).await?.place.seq)
}

/// State a task's figures as recorded now, for `event`.
///
/// Readers take the last event as the whole, and another instance can record and state more
/// in the meantime (hgl-ai#7296). So each statement is written down under its event before it
/// is published, and its place after. Where older figures have the highest place, whoever put
/// them there states the recorded ones once more. An instance that stops on the way leaves
/// its statement open, and its event, given again, publishes it under the same id: the hub's
/// answer is its place, whether it was there or not.
///
/// It reads no event of the stream, and only a change of this task, or a stream made again,
/// makes it try again.
async fn state(hub: &dyn Hub, task: &Task, event: &str) -> Result<()> {
    let name = task
        .doc_name()?
        .replacen("doc.usage.task.", "doc.usage.task-cost.", 1);
    // The figures whose statement is already there, before the last one at this place.
    let mut passed: Option<(String, u64)> = None;
    let mut stream = hub.stream_state(COST).await?.created;
    loop {
        let doc = hub.doc_get(&name).await?;
        let mut said = read_said(&name, doc.as_ref());
        let draught = if let Some(open) = said.open.get(event) {
            open.clone()
        } else {
            let Some(body) = recorded(hub, task).await? else {
                return Ok(());
            };
            let figures = figures_id(&body);
            let is_said = |last: &Statement| last.stream == stream && last.figures == figures;
            if said.last.as_ref().is_some_and(is_said) {
                return Ok(());
            }
            let id = match &passed {
                Some((held, place)) if *held == figures => {
                    format!("usage-cost-{:x}", Sha256::digest(format!("{body}{place}")))
                }
                _ => figures,
            };
            let draught = Draught { id, body };
            said.open.insert(event.to_owned(), draught.clone());
            let written = store::put_rev(hub, &name, doc.as_ref(), json!(said)).await?;
            if written.is_none() {
                continue;
            }
            draught
        };
        let place = say(hub, task, &draught).await?;
        let now = hub.stream_state(COST).await?.created;
        if now != stream {
            // Which of the two gave the place is not known. It is still open: asked again.
            stream = now;
            continue;
        }
        let figures = figures_id(&draught.body);
        // Write the place down. `stream` gave it.
        loop {
            passed = None;
            let doc = hub.doc_get(&name).await?;
            let held = read_said(&name, doc.as_ref());
            let mut next = held.clone();
            if next.open.get(event) == Some(&draught) {
                next.open.remove(event);
            }
            let mut now = stream;
            let is_last = match &next.last {
                Some(last) if last.stream == stream => {
                    passed = (last.place > place).then(|| (figures.clone(), last.place));
                    passed.is_none()
                }
                // One of the two streams is gone. Asked after the document is read: should
                // another instance write down more since, this write finds it changed.
                Some(_) => {
                    now = hub.stream_state(COST).await?.created;
                    now == stream
                }
                None => true,
            };
            if is_last {
                next.last = Some(Statement {
                    place,
                    stream,
                    figures: figures.clone(),
                });
            }
            if next == held
                || store::put_rev(hub, &name, doc.as_ref(), json!(next))
                    .await?
                    .is_some()
            {
                stream = now;
                break;
            }
        }
    }
}

/// Record `change`, then state the task's figures. Also for a change that is recorded
/// already: a stop can have come before its event. `event` is the id of the one that has it.
/// The inner `Err` refuses it.
pub async fn count(
    hub: &dyn Hub,
    task: &Task,
    change: &Change,
    event: &str,
) -> Result<Result<(), String>> {
    match record(hub, task, change).await? {
        Ok(true) => state(hub, task, event).await.map(Ok),
        Ok(false) => Ok(Ok(())),
        Err(why) => Ok(Err(why)),
    }
}

/// What a count of the history could not see, or could not place.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Missed {
    /// Places that the hub no longer holds, of any kind of event.
    pub gone: u64,
    /// Events of the kinds read here that the kit cannot read.
    pub unread: u64,
    /// The task, worker's role and number of each binding that has runs and no statement.
    /// Its runs are in no figure, later ones too, until a statement comes.
    pub unbound: BTreeSet<(Task, String, u64)>,
}

impl Missed {
    fn warn(&self) {
        if self.gone > 0 || self.unread > 0 {
            tracing::warn!(
                gone = self.gone,
                unread = self.unread,
                "earlier events could not be counted: the hub no longer holds them, or they cannot be read"
            );
        }
        for (task, role, number) in &self.unbound {
            tracing::warn!(
                "the runs of {role} on {}#{} under binding {number} are in no figure: no \
                 statement of the binding was found",
                task.repo,
                task.issue
            );
        }
    }
}

/// The events of some kinds that the hub still has, up to its last one at the open.
pub(crate) struct Earlier {
    kinds: Vec<String>,
    at: Place,
    pub(crate) tail: Place,
    /// Places that the hub no longer holds, of any kind of event.
    pub(crate) gone: u64,
    /// Events of these kinds that the kit cannot read.
    pub(crate) unread: u64,
}

impl Earlier {
    pub(crate) async fn open(hub: &dyn Hub, kinds: &[&str]) -> Result<Self> {
        Ok(Self::between(kinds, 0, hub.events_tail().await?))
    }

    pub(crate) fn between(kinds: &[&str], after: u64, tail: Place) -> Self {
        Self {
            kinds: kinds.iter().map(|kind| (*kind).to_owned()).collect(),
            at: Place::new(EVENTS, after),
            tail,
            gone: 0,
            unread: 0,
        }
    }

    pub(crate) async fn next(&mut self, hub: &dyn Hub) -> Result<Option<Message>> {
        loop {
            let step = hub.event_next(&self.kinds, &self.at, &self.tail).await?;
            let Some(place) = step.place() else {
                return Ok(None);
            };
            self.at = place.clone();
            match step {
                EventStep::Event(msg) => return Ok(Some(*msg)),
                EventStep::Gap { first, last } => self.gone += last.seq - first.seq + 1,
                EventStep::Unread(_) => self.unread += 1,
                EventStep::Passed(_) | EventStep::End => {}
            }
        }
    }
}

/// Once: count the events that the hub still has from before usage read these kinds. The
/// unit's durable reader had passed them by, and a worker that stays bound over the
/// upgrade states its binding no second time. The marker is written last, so a stop on
/// the way starts it over, which counts nothing twice. What it missed is logged and
/// returned; `None`: it was done before.
pub async fn count_history(hub: &dyn Hub) -> Result<Option<Missed>> {
    if hub.doc_get(HISTORY).await?.is_some() {
        return Ok(None);
    }
    let mut missed = Missed::default();
    let mut stated = BTreeSet::new();
    let mut earlier = Earlier::open(hub, &[RUN, SEAT]).await?;
    let mut counted = BTreeSet::new();
    let mut unreadable = BTreeSet::new();
    while let Some(msg) = earlier.next(hub).await? {
        let (task, change) = match read(&msg) {
            Ok(Some(read)) => read,
            Ok(None) => continue,
            Err(why) => {
                tracing::warn!(id = msg.env.id, why, "an earlier event is refused");
                continue;
            }
        };
        match record(hub, &task, &change).await {
            Ok(Ok(states)) => {
                match change {
                    Change::Run {
                        seat: Seat::Worker { role, .. },
                        binding,
                        ..
                    } => {
                        missed.unbound.insert((task.clone(), role, binding));
                    }
                    Change::Bound { role, number, .. } => {
                        stated.insert((task.clone(), role, number));
                    }
                    Change::Run { .. } => {}
                }
                if states {
                    counted.insert(task);
                }
            }
            Ok(Err(why)) => tracing::warn!(id = msg.env.id, why, "an earlier event is refused"),
            Err(e) if e.is::<HubError>() => return Err(e),
            // One bad record does not keep the unit from its other work.
            Err(e) => {
                if unreadable.insert(task) {
                    tracing::warn!("an earlier event is not counted: {e:#}");
                }
            }
        }
    }
    for task in counted {
        match state(hub, &task, HISTORY).await {
            Err(e) if !e.is::<HubError>() => {
                tracing::warn!("a task's earlier figures are not stated: {e:#}");
            }
            stated => stated?,
        }
    }
    (missed.gone, missed.unread) = (earlier.gone, earlier.unread);
    missed.unbound.retain(|binding| !stated.contains(binding));
    missed.warn();
    match hub
        .doc_create(HISTORY, json!({ "through": earlier.tail.seq }))
        .await
    {
        Ok(_) | Err(HubError::Conflict { .. }) => Ok(Some(missed)),
        Err(e) => Err(e.into()),
    }
}
