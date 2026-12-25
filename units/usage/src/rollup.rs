//! Per-model (`doc.usage.model.<account>.<model>`) and per-host (`doc.usage.host.<host>`)
//! usage records (`record.v1`), folded idempotently from EVT (#2398, #2449).
//!
//! Private documents keep event-level state keyed by event/turn id so duplicates, out-of-order
//! deliveries and restarts converge to the exact same totals and outlive evicted timelines:
//! - `doc.usage.record-task.<repo>.<issue>`: per-task bindings, runs, failed turns, receipts,
//!   escaped defects, class and completion marks.
//! - `doc.usage.record-head.<repo>.<head>`: commit-to-task cross-reference for `evt.roles.escaped`
//!   and receipts/landings that arrive without `about.issue` or out of order.
//! - `doc.usage.record-control.<seat>.<YYYYMMDD>`: control-seat turns and runs by day.
//! - `doc.usage.record-model.<account>.<model>` and `doc.usage.record-host.<host>`: per-target
//!   contributions from tasks and control seats, from which the public documents are rendered.

use std::collections::{BTreeMap, BTreeSet};

use anyhow::{Context, Result};
use hgl_ai_kit::clock::{parse_stamp, utc_stamp};
use hgl_ai_kit::hub::{is_head, is_host, is_model, is_repo, is_seat};
use hgl_ai_kit::{Doc, Hub, HubError, Message, Seat, key_token};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::run::{ProviderTurnUsage, RunSeat};
use crate::schema;
use crate::seat::TURN;
use crate::task::{Earlier, RUN, SEAT, Task, Tokens, bridge_host};

pub const RECEIPT: &str = "evt.roles.receipt";
pub const ESCAPED: &str = "evt.roles.escaped";
pub const ISSUE: &str = "evt.forge.issue";
pub const LANDED: &str = "evt.lander.landed";
/// Present once earlier events from before this fold existed have been counted.
const HISTORY: &str = "doc.usage.record-history";

/// The highest `(place, id)` folded into a record.
#[derive(Debug, Clone, Default, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct Folded {
    pub place: u64,
    pub id: String,
}

impl Folded {
    fn of(msg: &Message) -> Self {
        Self {
            place: msg.place.seq,
            id: msg.env.id.clone(),
        }
    }

    fn is_set(&self) -> bool {
        self.place >= 1 && !self.id.is_empty()
    }

    fn bump(&mut self, other: &Self) {
        if other > self {
            *self = other.clone();
        }
    }
}

/// Complexity class of a task (`record.v1` `by[].class`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum TaskClass {
    Simple,
    Standard,
    Complex,
}

/// Identifies a public `doc.usage.model.*` or `doc.usage.host.*` target.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "lowercase")]
pub enum RecordKey {
    Model { account: String, model: String },
    Host { host: String },
}

impl RecordKey {
    pub fn public_doc_name(&self) -> Result<String> {
        match self {
            Self::Model { account, model } => {
                let acct = key_token(account).map_err(anyhow::Error::msg)?;
                let mdl = key_token(model).map_err(anyhow::Error::msg)?;
                Ok(format!("doc.usage.model.{acct}.{mdl}"))
            }
            Self::Host { host } => {
                let h = key_token(host).map_err(anyhow::Error::msg)?;
                Ok(format!("doc.usage.host.{h}"))
            }
        }
    }

    fn private_doc_name(&self) -> Result<String> {
        match self {
            Self::Model { account, model } => {
                let acct = key_token(account).map_err(anyhow::Error::msg)?;
                let mdl = key_token(model).map_err(anyhow::Error::msg)?;
                Ok(format!("doc.usage.record-model.{acct}.{mdl}"))
            }
            Self::Host { host } => {
                let h = key_token(host).map_err(anyhow::Error::msg)?;
                Ok(format!("doc.usage.record-host.{h}"))
            }
        }
    }
}

/// Host, account login, and model for a binding or turn.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Target {
    pub host: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub account: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
}

impl Target {
    fn record_keys(&self) -> Vec<RecordKey> {
        let mut keys = Vec::new();
        if is_host(&self.host) && key_token(&self.host).is_ok() {
            keys.push(RecordKey::Host {
                host: self.host.clone(),
            });
        }
        if let (Some(account), Some(model)) = (&self.account, &self.model)
            && is_seat(account)
            && is_model(model)
            && key_token(account).is_ok()
            && key_token(model).is_ok()
        {
            keys.push(RecordKey::Model {
                account: account.clone(),
                model: model.clone(),
            });
        }
        keys
    }
}

/// Sum of known token readings (`figure.v1`, tokens only).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
struct FigureSum {
    input_tokens: u64,
    output_tokens: u64,
}

impl FigureSum {
    fn add_tokens(&mut self, tokens: Tokens) -> Result<(), String> {
        if let Some(input) = tokens.0 {
            self.input_tokens = plus(self.input_tokens, input)?;
        }
        if let Some(output) = tokens.1 {
            self.output_tokens = plus(self.output_tokens, output)?;
        }
        Ok(())
    }

    fn add_sum(&mut self, other: Self) -> Result<(), String> {
        self.input_tokens = plus(self.input_tokens, other.input_tokens)?;
        self.output_tokens = plus(self.output_tokens, other.output_tokens)?;
        Ok(())
    }

    fn value(self) -> Value {
        json!({
            "input_tokens": self.input_tokens,
            "output_tokens": self.output_tokens,
        })
    }
}

fn plus(a: u64, b: u64) -> Result<u64, String> {
    a.checked_add(b)
        .ok_or_else(|| "the tokens are too many to count".into())
}

/// Matches `record.v1` `by[].role`: `^[a-z][a-z0-9-]{0,31}$`.
fn is_role(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 32
        && s.bytes().enumerate().all(|(i, b)| {
            b.is_ascii_lowercase() || (i > 0 && (b.is_ascii_digit() || b == b'-'))
        })
}

fn hub_stamp(msg: &Message) -> Result<String, String> {
    msg.accepted_at()
        .map(utc_stamp)
        .ok_or_else(|| "no hub time on event".into())
}

fn day_of(stamp: &str) -> Result<String, String> {
    stamp
        .get(..8)
        .map(str::to_owned)
        .ok_or_else(|| "no day in the stamp".into())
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

fn parse_class(names: &[String]) -> Option<TaskClass> {
    let mut found = None;
    for name in names {
        let Some((prefix, value)) = name.split_once(':') else {
            continue;
        };
        if !prefix.eq_ignore_ascii_case("complexity") {
            continue;
        }
        let class = if value.eq_ignore_ascii_case("simple") {
            TaskClass::Simple
        } else if value.eq_ignore_ascii_case("standard") {
            TaskClass::Standard
        } else if value.eq_ignore_ascii_case("complex") {
            TaskClass::Complex
        } else {
            return None;
        };
        if found.is_some_and(|prev| prev != class) {
            return None;
        }
        found = Some(class);
    }
    found
}

fn min_stamp(held: &mut Option<String>, candidate: &str) {
    if held.as_deref().is_none_or(|prev| candidate < prev) {
        *held = Some(candidate.to_owned());
    }
}

/// Completion mark from `evt.lander.landed` or `evt.forge.issue` (`issue-closed`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DoneMark {
    pub place: u64,
    pub id: String,
    pub at: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub head: Option<String>,
}

impl DoneMark {
    fn folded(&self) -> Folded {
        Folded {
            place: self.place,
            id: self.id.clone(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BoundEvent {
    pub task: Task,
    pub role: String,
    pub topic: bool,
    pub number: u64,
    pub target: Target,
    pub at: String,
    pub folded: Folded,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TaskRunEvent {
    pub task: Task,
    pub role: String,
    pub topic: bool,
    pub binding: u64,
    pub host: String,
    pub turn: Option<String>,
    pub tokens: Tokens,
    pub at: String,
    pub folded: Folded,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TaskTurnEvent {
    pub task: Task,
    pub role: String,
    pub topic: bool,
    pub binding: u64,
    pub turn_id: String,
    pub host: String,
    pub account: Option<String>,
    pub model: Option<String>,
    pub failed: bool,
    pub wrote_head: Option<String>,
    pub at: String,
    pub folded: Folded,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ControlTurnEvent {
    pub seat: String,
    pub day: String,
    pub turn_id: String,
    pub host: String,
    pub account: Option<String>,
    pub model: Option<String>,
    pub failed: bool,
    pub folded: Folded,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReceiptItem {
    pub key: String,
    pub task: Option<Task>,
    pub head: String,
    pub findings: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReceiptEvent {
    pub repo: String,
    pub reviewer_role: Option<String>,
    pub items: Vec<ReceiptItem>,
    pub folded: Folded,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LandedEvent {
    pub repo: String,
    pub task: Option<Task>,
    pub head: String,
    pub merge_commit: String,
    pub resulting_main: String,
    pub mark: DoneMark,
}

/// Parsed event change for model and host records.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Event {
    Bound(Box<BoundEvent>),
    TaskRun(Box<TaskRunEvent>),
    ControlRun {
        seat: String,
        day: String,
        host: String,
        turn: Option<String>,
        tokens: Tokens,
        folded: Folded,
    },
    TaskTurn(Box<TaskTurnEvent>),
    ControlTurn(Box<ControlTurnEvent>),
    Receipt(Box<ReceiptEvent>),
    Escaped {
        repo: String,
        head: String,
        folded: Folded,
    },
    IssueClass {
        task: Task,
        class: Option<TaskClass>,
        folded: Folded,
    },
    IssueClosed {
        task: Task,
        mark: DoneMark,
    },
    IssueOpened {
        task: Task,
        place: u64,
    },
    Landed(Box<LandedEvent>),
}

/// Parse and validate `msg` for `doc.usage.model.v1` and `doc.usage.host.v1`.
/// `Ok(None)` means valid and adds nothing; `Err` refuses the message.
pub fn read(msg: &Message) -> Result<Option<Event>, String> {
    match msg.env.kind.as_str() {
        SEAT => read_seat(msg),
        RUN => read_run(msg),
        TURN => read_turn(msg),
        RECEIPT => read_receipt(msg),
        ESCAPED => read_escaped(msg),
        ISSUE => read_issue(msg),
        LANDED => read_landed(msg),
        other => Err(format!("{other} is not counted in model/host records")),
    }
}

fn read_seat(msg: &Message) -> Result<Option<Event>, String> {
    if msg.env.v != 1 {
        return Err(format!("unsupported {SEAT} v{}", msg.env.v));
    }
    if !schema::accepts("evt.bridge.seat.v1", &msg.body) {
        return Err(format!("invalid {SEAT}.v1"));
    }
    let host = bridge_host(msg)?;
    let body = &msg.body;
    if body["state"] != "bound" {
        return Ok(None);
    }
    let invalid = |e: serde_json::Error| format!("invalid {SEAT}.v1: {e}");
    let seat: Seat = serde_json::from_value(body["seat"].clone()).map_err(invalid)?;
    let task: Task = serde_json::from_value(body["task"].clone()).map_err(invalid)?;
    of_task(&seat, &task)?;
    let binding = &body["binding"];
    if binding.get("host").is_some_and(|named| named != host) {
        return Err("a binding of another host".into());
    }
    let number = binding["number"].as_u64().ok_or("no binding number")?;
    let account = binding["account"].as_str().map(str::to_owned);
    let model = binding["model"].as_str().map(str::to_owned);
    let (role, topic) = match seat {
        Seat::Worker { role, .. } => {
            let mut row = json!({"number": number, "host": host});
            if let Some(a) = &account {
                row["account"] = json!(a);
            }
            if let Some(m) = &model {
                row["model"] = json!(m);
            }
            if !schema::accepts("binding.v1", &row) || (role == "pin") != account.is_none() {
                return Err("a binding without the login and model of its role".into());
            }
            (role, false)
        }
        Seat::Topic { name, .. } => (name, true),
        Seat::Control { .. } => return Ok(None),
    };
    Ok(Some(Event::Bound(Box::new(BoundEvent {
        task,
        role,
        topic,
        number,
        target: Target {
            host: host.to_owned(),
            account,
            model,
        },
        at: hub_stamp(msg)?,
        folded: Folded::of(msg),
    }))))
}

fn read_run(msg: &Message) -> Result<Option<Event>, String> {
    if msg.env.v != 2 {
        return Err(format!("unsupported {RUN} v{}", msg.env.v));
    }
    if !schema::accepts("evt.roles.run.v2", &msg.body) {
        return Err(format!("invalid {RUN}.v2"));
    }
    let host = bridge_host(msg)?;
    let run: ProviderTurnUsage =
        serde_json::from_value(msg.body.clone()).map_err(|e| format!("invalid {RUN}.v2: {e}"))?;
    run.validate().map_err(|e| e.to_string())?;
    let tokens = Tokens(run.input_tokens, run.output_tokens);
    match run.seat {
        RunSeat::Legacy(_) => Ok(None),
        RunSeat::Parts(Seat::Control { name }) => Ok(Some(Event::ControlRun {
            seat: name,
            day: day_of(run.turn.as_deref().unwrap_or(&run.at))?,
            host: host.to_owned(),
            turn: run.turn,
            tokens,
            folded: Folded::of(msg),
        })),
        RunSeat::Parts(seat @ (Seat::Worker { .. } | Seat::Topic { .. })) => {
            let (Some(task), Some(binding)) = (run.task, run.binding) else {
                return Ok(None);
            };
            of_task(&seat, &task)?;
            let (role, topic) = match seat {
                Seat::Worker { role, .. } => (role, false),
                Seat::Topic { name, .. } => (name, true),
                Seat::Control { .. } => return Ok(None),
            };
            Ok(Some(Event::TaskRun(Box::new(TaskRunEvent {
                task,
                role,
                topic,
                binding,
                host: host.to_owned(),
                turn: run.turn,
                tokens,
                at: hub_stamp(msg)?,
                folded: Folded::of(msg),
            }))))
        }
    }
}

fn read_turn(msg: &Message) -> Result<Option<Event>, String> {
    let v = msg.env.v;
    if v != 2 && v != 3 {
        return Err(format!("unsupported {TURN} v{v}"));
    }
    if !schema::accepts(&format!("{TURN}.v{v}"), &msg.body) {
        return Err(format!("invalid {TURN}.v{v}"));
    }
    if !msg.env.sender.starts_with("bridge.") {
        return Err("missing bridge host".into());
    }
    let body = &msg.body;
    if body.get("idle").is_some()
        && !(body["phase"] == "ended"
            && body["outcome"] == "clean"
            && body["seat"]["kind"] == "worker"
            && body["notes"].as_array().is_some_and(|n| !n.is_empty()))
    {
        return Err("idle on a turn that cannot state it".into());
    }
    let phase = body["phase"].as_str().ok_or("no phase")?;
    let turn_id = body["id"].as_str().ok_or("no turn id")?.to_owned();
    let host = body["host"].as_str().ok_or("no host")?.to_owned();
    let seat: Seat = serde_json::from_value(body["seat"].clone())
        .map_err(|e| format!("invalid {TURN}.v{v}: {e}"))?;
    let account = body["account"]
        .as_str()
        .filter(|s| is_seat(s))
        .map(str::to_owned);
    let model = body["model"]
        .as_str()
        .filter(|s| is_model(s))
        .map(str::to_owned);
    let failed = phase == "failed";
    let end_head = body["end_head"]
        .as_str()
        .filter(|h| is_head(h))
        .map(str::to_owned);
    let can_write = body["can_write"].as_bool().unwrap_or(false) || phase == "round-end-done";
    let wrote_head = end_head.filter(|_| can_write);
    match seat {
        Seat::Control { name } => {
            if phase == "round-end-done" {
                return Ok(None);
            }
            Ok(Some(Event::ControlTurn(Box::new(ControlTurnEvent {
                seat: name,
                day: day_of(&turn_id)?,
                turn_id,
                host,
                account,
                model,
                failed,
                folded: Folded::of(msg),
            }))))
        }
        Seat::Worker {
            ref role,
            ref repo,
            issue,
        } => {
            let task = match body.get("task") {
                Some(v) => {
                    let t: Task = serde_json::from_value(v.clone())
                        .map_err(|e| format!("invalid turn task: {e}"))?;
                    of_task(&seat, &t)?;
                    t
                }
                None => Task {
                    repo: repo.clone(),
                    issue,
                },
            };
            Ok(Some(Event::TaskTurn(Box::new(TaskTurnEvent {
                task,
                role: role.clone(),
                topic: false,
                binding: body["binding"].as_u64().unwrap_or(0),
                turn_id,
                host,
                account,
                model,
                failed,
                wrote_head,
                at: hub_stamp(msg)?,
                folded: Folded::of(msg),
            }))))
        }
        Seat::Topic {
            ref name,
            ref repo,
            issue,
        } => {
            let task = match body.get("task") {
                Some(v) => {
                    let t: Task = serde_json::from_value(v.clone())
                        .map_err(|e| format!("invalid turn task: {e}"))?;
                    of_task(&seat, &t)?;
                    t
                }
                None => Task {
                    repo: repo.clone(),
                    issue,
                },
            };
            Ok(Some(Event::TaskTurn(Box::new(TaskTurnEvent {
                task,
                role: name.clone(),
                topic: true,
                binding: body["binding"].as_u64().unwrap_or(0),
                turn_id,
                host,
                account,
                model,
                failed,
                wrote_head,
                at: hub_stamp(msg)?,
                folded: Folded::of(msg),
            }))))
        }
    }
}

fn read_receipt(msg: &Message) -> Result<Option<Event>, String> {
    if msg.env.v != 2 {
        return Err(format!("unsupported {RECEIPT} v{}", msg.env.v));
    }
    if !schema::accepts("evt.roles.receipt.v2", &msg.body) {
        return Err(format!("invalid {RECEIPT}.v2"));
    }
    if !msg.env.sender.starts_with("bridge.") {
        return Err("missing bridge host".into());
    }
    let body = &msg.body;
    let repo = body["repo"]
        .as_str()
        .filter(|r| is_repo(r))
        .ok_or("no receipt repo")?
        .to_owned();
    let reviewer_seat = serde_json::from_value::<Seat>(body["reviewer"].clone()).ok();
    let reviewer_role = match &reviewer_seat {
        Some(Seat::Worker { role, .. }) => Some(role.clone()),
        _ => None,
    };
    let mut items = Vec::new();
    if let Some(members) = body["members"].as_array() {
        for member in members {
            let pr = member["pr"].as_u64().ok_or("no member pr")?;
            let head = member["head"]
                .as_str()
                .filter(|h| is_head(h))
                .ok_or("no member head")?
                .to_owned();
            let findings = u64::from(member["verdict"] == "findings");
            items.push(ReceiptItem {
                key: format!("{}#{pr}", msg.env.id),
                task: None,
                head,
                findings,
            });
        }
    } else {
        let head = body["head"]
            .as_str()
            .filter(|h| is_head(h))
            .ok_or("no receipt head")?
            .to_owned();
        let findings = if body["verdict"] == "findings" {
            body["findings"]
                .as_array()
                .map_or(1, |arr| arr.len().max(1) as u64)
        } else {
            0
        };
        let task = msg
            .env
            .about
            .as_ref()
            .and_then(|about| {
                let issue = about.issue?;
                let r = about.repo.as_deref().unwrap_or(&repo);
                (r == repo).then(|| Task {
                    repo: repo.clone(),
                    issue,
                })
            })
            .or_else(|| match &reviewer_seat {
                Some(Seat::Worker {
                    repo: r, issue, ..
                }) if *r == repo => Some(Task {
                    repo: repo.clone(),
                    issue: *issue,
                }),
                _ => None,
            });
        items.push(ReceiptItem {
            key: msg.env.id.clone(),
            task,
            head,
            findings,
        });
    }
    if items.is_empty() {
        return Ok(None);
    }
    Ok(Some(Event::Receipt(Box::new(ReceiptEvent {
        repo,
        reviewer_role,
        items,
        folded: Folded::of(msg),
    }))))
}

fn read_escaped(msg: &Message) -> Result<Option<Event>, String> {
    if msg.env.v != 1 {
        return Err(format!("unsupported {ESCAPED} v{}", msg.env.v));
    }
    if !schema::accepts("evt.roles.escaped.v1", &msg.body) {
        return Err(format!("invalid {ESCAPED}.v1"));
    }
    if !msg.env.sender.starts_with("bridge.") {
        return Err("missing bridge host".into());
    }
    let Some(about) = &msg.env.about else {
        return Ok(None);
    };
    let (Some(repo), Some(head)) = (about.repo.as_deref(), about.head.as_deref()) else {
        return Ok(None);
    };
    if !is_repo(repo) || !is_head(head) {
        return Err("invalid escaped about".into());
    }
    Ok(Some(Event::Escaped {
        repo: repo.to_owned(),
        head: head.to_owned(),
        folded: Folded::of(msg),
    }))
}

fn read_issue(msg: &Message) -> Result<Option<Event>, String> {
    if msg.env.v != 1 {
        return Err(format!("unsupported {ISSUE} v{}", msg.env.v));
    }
    if !schema::accepts("evt.forge.issue.v1", &msg.body) {
        return Err(format!("invalid {ISSUE}.v1"));
    }
    if msg.env.sender != "forge" {
        return Err("invalid issue sender".into());
    }
    if msg.body["title"].as_str().is_some_and(|s| s.len() > 1024) {
        return Err("issue title exceeds 1024 bytes".into());
    }
    if msg.body["body"].as_str().is_some_and(|s| s.len() > 262_144) {
        return Err("issue body exceeds 262144 bytes".into());
    }
    let Some(about) = &msg.env.about else {
        return Err("missing issue about".into());
    };
    if about.pr.is_some() {
        return Err("issue event names a pr".into());
    }
    let Some(repo) = about.repo.as_deref().filter(|r| is_repo(r)) else {
        return Err("missing issue repo".into());
    };
    let issue = msg.body["number"]
        .as_u64()
        .filter(|&n| n >= 1)
        .ok_or("invalid issue number")?;
    let task = Task {
        repo: repo.to_owned(),
        issue,
    };
    match msg.body["kind"].as_str() {
        Some("issue-labelled") => {
            let names: Vec<String> = serde_json::from_value(msg.body["names"].clone())
                .map_err(|e| format!("invalid issue labels: {e}"))?;
            Ok(Some(Event::IssueClass {
                task,
                class: parse_class(&names),
                folded: Folded::of(msg),
            }))
        }
        Some("issue-closed") => Ok(Some(Event::IssueClosed {
            task,
            mark: DoneMark {
                place: msg.place.seq,
                id: msg.env.id.clone(),
                at: hub_stamp(msg)?,
                head: None,
            },
        })),
        Some("issue-opened") => Ok(Some(Event::IssueOpened {
            task,
            place: msg.place.seq,
        })),
        Some("issue-edited") => Ok(None),
        _ => Err("unknown issue kind".into()),
    }
}

fn read_landed(msg: &Message) -> Result<Option<Event>, String> {
    if msg.env.v != 1 {
        return Err(format!("unsupported {LANDED} v{}", msg.env.v));
    }
    if !schema::accepts("evt.lander.landed.v1", &msg.body) {
        return Err(format!("invalid {LANDED}.v1"));
    }
    if msg.env.sender != "lander" {
        return Err("invalid landed sender".into());
    }
    let nonzero_head = |s: &str| is_head(s) && s.bytes().any(|b| b != b'0');
    let Some(about) = &msg.env.about else {
        return Err("missing landed about".into());
    };
    let Some(repo) = about.repo.as_deref().filter(|r| is_repo(r)) else {
        return Err("missing landed repo".into());
    };
    if !about.pr.is_some_and(|n| n >= 1) {
        return Err("missing landed pr".into());
    }
    let Some(head) = about.head.as_deref().filter(|h| nonzero_head(h)) else {
        return Err("invalid landed head".into());
    };
    let merge = &msg.body["merge"];
    for field in ["merge_commit", "resulting_main", "previous_main"] {
        if let Some(val) = merge.get(field)
            && !val.as_str().is_some_and(nonzero_head)
        {
            return Err(format!("invalid merge.{field}"));
        }
    }
    let merge_commit = merge["merge_commit"]
        .as_str()
        .ok_or("no merge_commit")?
        .to_owned();
    let resulting_main = merge["resulting_main"]
        .as_str()
        .ok_or("no resulting_main")?
        .to_owned();
    let task = about.issue.map(|issue| Task {
        repo: repo.to_owned(),
        issue,
    });
    Ok(Some(Event::Landed(Box::new(LandedEvent {
        repo: repo.to_owned(),
        task,
        head: head.to_owned(),
        merge_commit,
        resulting_main,
        mark: DoneMark {
            place: msg.place.seq,
            id: msg.env.id.clone(),
            at: hub_stamp(msg)?,
            head: Some(head.to_owned()),
        },
    }))))
}

// --- Private state documents ---

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct RunEntry {
    place: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    host: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    turn: Option<String>,
    tokens: Tokens,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct FailedTurn {
    place: u64,
    event_id: String,
    host: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    account: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    model: Option<String>,
}

impl FailedTurn {
    fn target(&self) -> Target {
        Target {
            host: self.host.clone(),
            account: self.account.clone(),
            model: self.model.clone(),
        }
    }

    fn folded(&self) -> Folded {
        Folded {
            place: self.place,
            id: self.event_id.clone(),
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
struct BindingRecord {
    #[serde(default)]
    topic: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    bound: Option<Target>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    bound_folded: Option<Folded>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    turn_target: Option<(u64, Target)>,
    #[serde(default)]
    runs: BTreeMap<String, RunEntry>,
    #[serde(default)]
    failed_turns: BTreeMap<String, FailedTurn>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    first_at: Option<String>,
    #[serde(default)]
    wrote_heads: BTreeSet<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct ReceiptEntry {
    place: u64,
    event_id: String,
    head: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    reviewer_role: Option<String>,
    findings: u64,
}

impl ReceiptEntry {
    fn folded(&self) -> Folded {
        Folded {
            place: self.place,
            id: self.event_id.clone(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct EscapedEntry {
    place: u64,
    head: String,
}

/// `doc.usage.record-head.<repo>.<head>`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
struct HeadRecord {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    task: Option<Task>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    linked_head: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pending_landed: Option<DoneMark>,
    #[serde(default)]
    escaped: BTreeMap<String, Folded>,
    #[serde(default)]
    receipts: BTreeMap<String, ReceiptEntry>,
}

/// `doc.usage.record-task.<repo>.<issue>`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
struct TaskRecord {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    class: Option<(u64, String, Option<TaskClass>)>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    landed: Option<DoneMark>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    closed: Option<DoneMark>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    reopened: Option<u64>,
    /// By role, then binding number (`0` for an unnumbered topic turn).
    #[serde(default)]
    bindings: BTreeMap<String, BTreeMap<u64, BindingRecord>>,
    /// Turn id -> Target, for joining topic runs by turn id.
    #[serde(default)]
    turn_targets: BTreeMap<String, Target>,
    #[serde(default)]
    receipts: BTreeMap<String, ReceiptEntry>,
    #[serde(default)]
    escaped: BTreeMap<String, EscapedEntry>,
    /// Every target that this task has ever written a contribution to.
    #[serde(default)]
    published: BTreeSet<RecordKey>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct DoneRow {
    role: String,
    class: TaskClass,
    task: Task,
    done_at: String,
    time_s: u64,
    cost: FigureSum,
    rounds: u64,
    findings: u64,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
struct TaskContribution {
    cost: FigureSum,
    findings: u64,
    failures: u64,
    #[serde(default)]
    has_runs: bool,
    #[serde(default)]
    done_rows: Vec<DoneRow>,
    folded: Folded,
}

impl TaskContribution {
    fn is_nonempty(&self) -> bool {
        self.has_runs || self.findings > 0 || self.failures > 0 || !self.done_rows.is_empty()
    }
}

#[derive(Debug, Default)]
struct RoleAcc {
    cost: FigureSum,
    findings: u64,
    first_at: Option<String>,
}

#[derive(Debug, Default)]
struct TargetAcc {
    cost: FigureSum,
    findings: u64,
    failures: u64,
    has_runs: bool,
    roles: BTreeMap<String, RoleAcc>,
    folded: Folded,
}

type BindingFindings = BTreeMap<(String, u64), (u64, Folded)>;

impl TaskRecord {
    fn apply_bound(&mut self, bound: &BoundEvent) -> Result<(), String> {
        let rec = self
            .bindings
            .entry(bound.role.clone())
            .or_default()
            .entry(bound.number)
            .or_default();
        rec.topic = bound.topic;
        match &rec.bound {
            Some(held) if *held == bound.target => {
                if rec.bound_folded.as_ref().is_none_or(|f| bound.folded < *f) {
                    rec.bound_folded = Some(bound.folded.clone());
                }
            }
            Some(_) if !bound.topic => {
                let number = bound.number;
                return Err(format!("binding {number} was stated otherwise before"));
            }
            Some(_) => {}
            None => {
                rec.bound = Some(bound.target.clone());
                rec.bound_folded = Some(bound.folded.clone());
            }
        }
        min_stamp(&mut rec.first_at, &bound.at);
        Ok(())
    }

    fn apply_run(&mut self, run: &TaskRunEvent) {
        let rec = self
            .bindings
            .entry(run.role.clone())
            .or_default()
            .entry(run.binding)
            .or_default();
        rec.topic = run.topic;
        rec.runs
            .entry(run.folded.id.clone())
            .or_insert_with(|| RunEntry {
                place: run.folded.place,
                host: Some(run.host.clone()),
                turn: run.turn.clone(),
                tokens: run.tokens,
            });
        min_stamp(&mut rec.first_at, &run.at);
    }

    fn apply_turn(&mut self, turn: &TaskTurnEvent) {
        let target = Target {
            host: turn.host.clone(),
            account: turn.account.clone(),
            model: turn.model.clone(),
        };
        let slot = self
            .turn_targets
            .entry(turn.turn_id.clone())
            .or_insert_with(|| target.clone());
        if slot.account.is_none() && target.account.is_some() {
            slot.account = target.account.clone();
        }
        if slot.model.is_none() && target.model.is_some() {
            slot.model = target.model.clone();
        }
        let rec = self
            .bindings
            .entry(turn.role.clone())
            .or_default()
            .entry(turn.binding)
            .or_default();
        rec.topic = turn.topic;
        let rank = |place: u64, t: &Target| (t.account.is_some() && t.model.is_some(), place);
        if rec
            .turn_target
            .as_ref()
            .is_none_or(|(p, t)| rank(turn.folded.place, &target) > rank(*p, t))
        {
            rec.turn_target = Some((turn.folded.place, target));
        }
        min_stamp(&mut rec.first_at, &turn.at);
        if let Some(head) = &turn.wrote_head {
            rec.wrote_heads.insert(head.clone());
        }
        if turn.failed {
            let entry = FailedTurn {
                place: turn.folded.place,
                event_id: turn.folded.id.clone(),
                host: turn.host.clone(),
                account: turn.account.clone(),
                model: turn.model.clone(),
            };
            match rec.failed_turns.entry(turn.turn_id.clone()) {
                std::collections::btree_map::Entry::Vacant(free) => {
                    free.insert(entry);
                }
                std::collections::btree_map::Entry::Occupied(mut held) => {
                    if entry.place < held.get().place {
                        held.insert(entry);
                    }
                }
            }
        }
    }

    fn apply_class(&mut self, class: Option<TaskClass>, folded: &Folded) {
        if self.class.as_ref().is_none_or(|held| folded.place > held.0) {
            self.class = Some((folded.place, folded.id.clone(), class));
        }
    }

    fn apply_landed(&mut self, mark: &DoneMark) {
        if self
            .landed
            .as_ref()
            .is_none_or(|held| mark.place < held.place)
        {
            self.landed = Some(mark.clone());
        }
    }

    fn apply_closed(&mut self, mark: &DoneMark) {
        if self
            .closed
            .as_ref()
            .is_none_or(|held| mark.place > held.place)
        {
            self.closed = Some(mark.clone());
        }
    }

    fn apply_opened(&mut self, place: u64) {
        if self.reopened.is_none_or(|held| place > held) {
            self.reopened = Some(place);
        }
    }

    fn absorb_head(&mut self, head_rec: &HeadRecord, effective_head: &str) {
        if let Some(mark) = &head_rec.pending_landed {
            self.apply_landed(mark);
        }
        for (id, folded) in &head_rec.escaped {
            self.escaped
                .entry(id.clone())
                .or_insert_with(|| EscapedEntry {
                    place: folded.place,
                    head: effective_head.to_owned(),
                });
        }
        for (key, receipt) in &head_rec.receipts {
            self.receipts.entry(key.clone()).or_insert_with(|| {
                let mut entry = receipt.clone();
                entry.head = effective_head.to_owned();
                entry
            });
        }
    }

    fn done_mark(&self) -> Option<&DoneMark> {
        if let Some(landed) = &self.landed {
            return Some(landed);
        }
        self.closed
            .as_ref()
            .filter(|c| self.reopened.is_none_or(|r| c.place > r))
    }

    fn task_class(&self) -> Option<(TaskClass, Folded)> {
        let (place, id, class) = self.class.as_ref()?;
        Some((
            (*class)?,
            Folded {
                place: *place,
                id: id.clone(),
            },
        ))
    }

    fn writer_for_head(&self, head: &str) -> Option<(String, u64)> {
        let mut best: Option<(u64, String)> = None;
        for (role, bindings) in &self.bindings {
            for (&number, rec) in bindings {
                if rec.wrote_heads.contains(head)
                    && best
                        .as_ref()
                        .is_none_or(|(n, r)| (number, role.as_str()) > (*n, r.as_str()))
                {
                    best = Some((number, role.clone()));
                }
            }
        }
        if let Some((number, role)) = best {
            return Some((role, number));
        }
        let impl_bindings = self.bindings.get("impl")?;
        let (&number, _) = impl_bindings.last_key_value()?;
        Some(("impl".to_owned(), number))
    }

    fn contributions(&self, task: &Task) -> Result<BTreeMap<RecordKey, TaskContribution>, String> {
        let mut binding_findings: BindingFindings = BTreeMap::new();
        let mut reviewer_rounds: BTreeMap<String, u64> = BTreeMap::new();
        let mut max_receipt_folded = Folded::default();
        for receipt in self.receipts.values() {
            max_receipt_folded.bump(&receipt.folded());
            if let Some(role) = &receipt.reviewer_role {
                *reviewer_rounds.entry(role.clone()).or_default() += 1;
            }
            if receipt.findings > 0
                && let Some(writer) = self.writer_for_head(&receipt.head)
            {
                let entry = binding_findings.entry(writer).or_default();
                entry.0 += receipt.findings;
                entry.1.bump(&receipt.folded());
            }
        }
        for (id, esc) in &self.escaped {
            if let Some(writer) = self.writer_for_head(&esc.head) {
                let entry = binding_findings.entry(writer).or_default();
                entry.0 += 1;
                entry.1.bump(&Folded {
                    place: esc.place,
                    id: id.clone(),
                });
            }
        }
        let total_rounds = self.receipts.len() as u64;
        let mut writer_roles = BTreeSet::new();
        writer_roles.insert("impl".to_owned());
        for (role, bindings) in &self.bindings {
            if bindings.values().any(|b| !b.wrote_heads.is_empty()) {
                writer_roles.insert(role.clone());
            }
        }

        let mut accs: BTreeMap<RecordKey, TargetAcc> = BTreeMap::new();
        for (role, bindings) in &self.bindings {
            for (&number, rec) in bindings {
                // Presence for done task rows (bindings or turns).
                let presence_target = rec
                    .bound
                    .as_ref()
                    .or_else(|| rec.turn_target.as_ref().map(|(_, t)| t));
                if let Some(target) = presence_target {
                    for key in target.record_keys() {
                        let role_acc = accs
                            .entry(key)
                            .or_default()
                            .roles
                            .entry(role.clone())
                            .or_default();
                        if let Some(at) = &rec.first_at {
                            min_stamp(&mut role_acc.first_at, at);
                        }
                    }
                }

                // Runs.
                if !rec.topic {
                    if let Some(bound) = &rec.bound {
                        let keys = bound.record_keys();
                        for (run_id, run) in &rec.runs {
                            let run_folded = Folded {
                                place: run.place,
                                id: run_id.clone(),
                            };
                            for key in &keys {
                                let acc = accs.entry(key.clone()).or_default();
                                acc.cost.add_tokens(run.tokens)?;
                                acc.has_runs = true;
                                acc.folded.bump(&run_folded);
                                if let Some(bf) = &rec.bound_folded {
                                    acc.folded.bump(bf);
                                }
                                let role_acc = acc.roles.entry(role.clone()).or_default();
                                role_acc.cost.add_tokens(run.tokens)?;
                                if let Some(at) = &rec.first_at {
                                    min_stamp(&mut role_acc.first_at, at);
                                }
                            }
                        }
                    }
                } else {
                    for (run_id, run) in &rec.runs {
                        let resolved = rec
                            .bound
                            .as_ref()
                            .or_else(|| run.turn.as_ref().and_then(|t| self.turn_targets.get(t)))
                            .or_else(|| rec.turn_target.as_ref().map(|(_, t)| t));
                        let keys = match resolved {
                            Some(t) => t.record_keys(),
                            None => run
                                .host
                                .as_ref()
                                .filter(|h| is_host(h) && key_token(h).is_ok())
                                .map(|h| vec![RecordKey::Host { host: h.clone() }])
                                .unwrap_or_default(),
                        };
                        let run_folded = Folded {
                            place: run.place,
                            id: run_id.clone(),
                        };
                        for key in keys {
                            let acc = accs.entry(key).or_default();
                            acc.cost.add_tokens(run.tokens)?;
                            acc.has_runs = true;
                            acc.folded.bump(&run_folded);
                            if let Some(bf) = &rec.bound_folded {
                                acc.folded.bump(bf);
                            }
                            let role_acc = acc.roles.entry(role.clone()).or_default();
                            role_acc.cost.add_tokens(run.tokens)?;
                            if let Some(at) = &rec.first_at {
                                min_stamp(&mut role_acc.first_at, at);
                            }
                        }
                    }
                }

                // Failed turns.
                for ft in rec.failed_turns.values() {
                    let target = rec.bound.clone().unwrap_or_else(|| ft.target());
                    let ft_folded = ft.folded();
                    for key in target.record_keys() {
                        let acc = accs.entry(key).or_default();
                        acc.failures += 1;
                        acc.folded.bump(&ft_folded);
                        if let Some(bf) = &rec.bound_folded {
                            acc.folded.bump(bf);
                        }
                        let role_acc = acc.roles.entry(role.clone()).or_default();
                        if let Some(at) = &rec.first_at {
                            min_stamp(&mut role_acc.first_at, at);
                        }
                    }
                }

                // Findings against this binding's work.
                if let Some((fcount, ffolded)) = binding_findings.get(&(role.clone(), number))
                    && let Some(target) = presence_target
                {
                    for key in target.record_keys() {
                        let acc = accs.entry(key).or_default();
                        acc.findings += *fcount;
                        acc.folded.bump(ffolded);
                        if let Some(bf) = &rec.bound_folded {
                            acc.folded.bump(bf);
                        }
                        let role_acc = acc.roles.entry(role.clone()).or_default();
                        role_acc.findings += *fcount;
                        if let Some(at) = &rec.first_at {
                            min_stamp(&mut role_acc.first_at, at);
                        }
                    }
                }
            }
        }

        let done = self.done_mark();
        let class = self.task_class();
        let mut out = BTreeMap::new();
        for (key, mut acc) in accs {
            let mut done_rows = Vec::new();
            if let (Some(done_mark), Some((task_class, class_folded))) = (done, &class) {
                for (role, role_acc) in &acc.roles {
                    if !is_role(role) {
                        continue;
                    }
                    let rounds = if writer_roles.contains(role) {
                        total_rounds
                    } else {
                        reviewer_rounds.get(role).copied().unwrap_or(0)
                    };
                    let time_s = match (
                        role_acc.first_at.as_deref().and_then(parse_stamp),
                        parse_stamp(&done_mark.at),
                    ) {
                        (Some(start), Some(end)) => (end - start).num_seconds().max(0) as u64,
                        _ => 0,
                    };
                    done_rows.push(DoneRow {
                        role: role.clone(),
                        class: *task_class,
                        task: task.clone(),
                        done_at: done_mark.at.clone(),
                        time_s,
                        cost: role_acc.cost,
                        rounds,
                        findings: role_acc.findings,
                    });
                    acc.folded.bump(&done_mark.folded());
                    acc.folded.bump(class_folded);
                    if rounds > 0 {
                        acc.folded.bump(&max_receipt_folded);
                    }
                }
            }
            let contrib = TaskContribution {
                cost: acc.cost,
                findings: acc.findings,
                failures: acc.failures,
                has_runs: acc.has_runs,
                done_rows,
                folded: acc.folded,
            };
            if contrib.is_nonempty() && contrib.folded.is_set() {
                out.insert(key, contrib);
            }
        }
        Ok(out)
    }
}

// --- Control seat records (no task) ---

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct ControlTurn {
    host: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    account: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    failed: Option<Folded>,
}

impl ControlTurn {
    fn target(&self) -> Target {
        Target {
            host: self.host.clone(),
            account: self.account.clone(),
            model: self.model.clone(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct ControlRun {
    place: u64,
    host: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    turn: Option<String>,
    tokens: Tokens,
}

/// `doc.usage.record-control.<seat>.<YYYYMMDD>`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
struct ControlRecord {
    #[serde(default)]
    turns: BTreeMap<String, ControlTurn>,
    #[serde(default)]
    runs: BTreeMap<String, ControlRun>,
    #[serde(default)]
    published: BTreeSet<RecordKey>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
struct ControlContribution {
    cost: FigureSum,
    failures: u64,
    #[serde(default)]
    has_runs: bool,
    folded: Folded,
}

impl ControlContribution {
    fn is_nonempty(&self) -> bool {
        self.has_runs || self.failures > 0
    }
}

impl ControlRecord {
    fn apply_turn(&mut self, turn: &ControlTurnEvent) {
        let entry = self
            .turns
            .entry(turn.turn_id.clone())
            .or_insert_with(|| ControlTurn {
                host: turn.host.clone(),
                account: turn.account.clone(),
                model: turn.model.clone(),
                failed: None,
            });
        if entry.account.is_none() && turn.account.is_some() {
            entry.account = turn.account.clone();
        }
        if entry.model.is_none() && turn.model.is_some() {
            entry.model = turn.model.clone();
        }
        if turn.failed
            && entry
                .failed
                .as_ref()
                .is_none_or(|held| turn.folded.place < held.place)
        {
            entry.failed = Some(turn.folded.clone());
        }
    }

    fn apply_run(&mut self, host: &str, turn: Option<&str>, tokens: Tokens, folded: &Folded) {
        self.runs
            .entry(folded.id.clone())
            .or_insert_with(|| ControlRun {
                place: folded.place,
                host: host.to_owned(),
                turn: turn.map(str::to_owned),
                tokens,
            });
    }

    fn contributions(&self) -> Result<BTreeMap<RecordKey, ControlContribution>, String> {
        let mut out: BTreeMap<RecordKey, ControlContribution> = BTreeMap::new();
        for turn in self.turns.values() {
            let Some(failed_folded) = &turn.failed else {
                continue;
            };
            for key in turn.target().record_keys() {
                let entry = out.entry(key).or_default();
                entry.failures += 1;
                entry.folded.bump(failed_folded);
            }
        }
        for (run_id, run) in &self.runs {
            let run_folded = Folded {
                place: run.place,
                id: run_id.clone(),
            };
            let mut keys = Vec::new();
            if is_host(&run.host) && key_token(&run.host).is_ok() {
                keys.push(RecordKey::Host {
                    host: run.host.clone(),
                });
            }
            if let Some(turn_id) = &run.turn
                && let Some(turn) = self.turns.get(turn_id)
                && let (Some(account), Some(model)) = (&turn.account, &turn.model)
                && is_seat(account)
                && is_model(model)
                && key_token(account).is_ok()
                && key_token(model).is_ok()
            {
                keys.push(RecordKey::Model {
                    account: account.clone(),
                    model: model.clone(),
                });
            }
            for key in keys {
                let entry = out.entry(key).or_default();
                entry.cost.add_tokens(run.tokens)?;
                entry.has_runs = true;
                entry.folded.bump(&run_folded);
            }
        }
        out.retain(|_, c| c.is_nonempty() && c.folded.is_set());
        Ok(out)
    }
}

// --- Level-2 target aggregate documents ---

/// `doc.usage.record-model.<account>.<model>` or `doc.usage.record-host.<host>`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
struct TargetRecord {
    #[serde(default)]
    tasks: BTreeMap<String, TaskContribution>,
    #[serde(default)]
    control: BTreeMap<String, ControlContribution>,
    #[serde(default)]
    folded: Folded,
}

impl TargetRecord {
    fn recompute_folded(&mut self, keep_existing_if_empty: bool) {
        let mut latest = Folded::default();
        for c in self.tasks.values() {
            latest.bump(&c.folded);
        }
        for c in self.control.values() {
            latest.bump(&c.folded);
        }
        if latest.is_set() || !keep_existing_if_empty {
            self.folded = latest;
        }
    }

    fn document(&self, key: &RecordKey) -> Result<Value, String> {
        let mut cost = FigureSum::default();
        let mut findings = 0u64;
        let mut failures = 0u64;
        let mut groups: BTreeMap<(String, TaskClass), Vec<&DoneRow>> = BTreeMap::new();
        for c in self.tasks.values() {
            cost.add_sum(c.cost)?;
            findings += c.findings;
            failures += c.failures;
            for row in &c.done_rows {
                groups
                    .entry((row.role.clone(), row.class))
                    .or_default()
                    .push(row);
            }
        }
        for c in self.control.values() {
            cost.add_sum(c.cost)?;
            failures += c.failures;
        }
        let mut by = Vec::new();
        for ((role, class), mut rows) in groups {
            rows.sort_by(|a, b| a.done_at.cmp(&b.done_at).then_with(|| a.task.cmp(&b.task)));
            let tasks: Vec<Value> = rows
                .into_iter()
                .map(|r| {
                    json!({
                        "task": r.task,
                        "done_at": r.done_at,
                        "time_s": r.time_s,
                        "cost": r.cost.value(),
                        "rounds": r.rounds,
                        "findings": r.findings,
                    })
                })
                .collect();
            by.push(json!({
                "role": role,
                "class": class,
                "tasks": tasks,
            }));
        }
        let mut body = json!({
            "cost": cost.value(),
            "findings": findings,
            "failures": failures,
            "by": by,
            "folded": self.folded,
        });
        let schema_id = match key {
            RecordKey::Model { account, model } => {
                body["account"] = json!(account);
                body["model"] = json!(model);
                "doc.usage.model.v1"
            }
            RecordKey::Host { host } => {
                body["host"] = json!(host);
                "doc.usage.host.v1"
            }
        };
        if !schema::accepts(schema_id, &body) {
            return Err(format!("the figures of {key:?} do not fit {schema_id}"));
        }
        Ok(body)
    }
}

// --- Hub persistence helpers ---

fn task_record_name(task: &Task) -> Result<String> {
    let repo = key_token(&task.repo).map_err(anyhow::Error::msg)?;
    Ok(format!("doc.usage.record-task.{repo}.{}", task.issue))
}

fn task_map_key(task: &Task) -> String {
    format!("{}#{}", task.repo, task.issue)
}

fn head_record_name(repo: &str, head: &str) -> Result<String> {
    let repo = key_token(repo).map_err(anyhow::Error::msg)?;
    Ok(format!("doc.usage.record-head.{repo}.{head}"))
}

fn control_record_name(seat: &str, day: &str) -> Result<String> {
    let seat = key_token(seat).map_err(anyhow::Error::msg)?;
    Ok(format!("doc.usage.record-control.{seat}.{day}"))
}

async fn load<T: DeserializeOwned + Default>(
    hub: &dyn Hub,
    name: &str,
) -> Result<(Option<Doc>, T)> {
    let doc = hub.doc_get(name).await?;
    let value = match &doc {
        Some(doc) => {
            serde_json::from_value(doc.value.clone()).with_context(|| format!("reading {name}"))?
        }
        None => T::default(),
    };
    Ok((doc, value))
}

async fn put(hub: &dyn Hub, name: &str, held: Option<&Doc>, value: Value) -> Result<bool> {
    let written = match held {
        Some(doc) if doc.value == value => return Ok(true),
        Some(doc) => hub.doc_update(name, value, doc.revision).await,
        None => hub.doc_create(name, value).await,
    };
    match written {
        Ok(_) => Ok(true),
        Err(HubError::Conflict { .. }) => Ok(false),
        Err(e) => Err(e.into()),
    }
}

async fn update_head(
    hub: &dyn Hub,
    repo: &str,
    head: &str,
    mut mutate: impl FnMut(&mut HeadRecord),
) -> Result<HeadRecord> {
    let name = head_record_name(repo, head)?;
    loop {
        let (doc, mut rec) = load::<HeadRecord>(hub, &name).await?;
        mutate(&mut rec);
        if put(hub, &name, doc.as_ref(), json!(rec)).await? {
            return Ok(rec);
        }
    }
}

async fn sync_target_task(
    hub: &dyn Hub,
    key: &RecordKey,
    task_key: &str,
    contrib: Option<&TaskContribution>,
) -> Result<Result<(), String>> {
    let private_name = key.private_doc_name()?;
    let public_name = key.public_doc_name()?;
    loop {
        let (priv_doc, mut target_rec) = load::<TargetRecord>(hub, &private_name).await?;
        let pub_doc = hub.doc_get(&public_name).await?;
        match contrib {
            Some(c) => {
                target_rec.tasks.insert(task_key.to_owned(), c.clone());
            }
            None => {
                target_rec.tasks.remove(task_key);
            }
        }
        target_rec.recompute_folded(priv_doc.is_some());
        if !target_rec.folded.is_set() {
            return Ok(Ok(()));
        }
        let body = match target_rec.document(key) {
            Ok(body) => body,
            Err(why) => return Ok(Err(why)),
        };
        if put(hub, &private_name, priv_doc.as_ref(), json!(target_rec)).await?
            && put(hub, &public_name, pub_doc.as_ref(), body).await?
        {
            return Ok(Ok(()));
        }
    }
}

async fn sync_target_control(
    hub: &dyn Hub,
    key: &RecordKey,
    control_key: &str,
    contrib: Option<&ControlContribution>,
) -> Result<Result<(), String>> {
    let private_name = key.private_doc_name()?;
    let public_name = key.public_doc_name()?;
    loop {
        let (priv_doc, mut target_rec) = load::<TargetRecord>(hub, &private_name).await?;
        let pub_doc = hub.doc_get(&public_name).await?;
        match contrib {
            Some(c) => {
                target_rec.control.insert(control_key.to_owned(), c.clone());
            }
            None => {
                target_rec.control.remove(control_key);
            }
        }
        target_rec.recompute_folded(priv_doc.is_some());
        if !target_rec.folded.is_set() {
            return Ok(Ok(()));
        }
        let body = match target_rec.document(key) {
            Ok(body) => body,
            Err(why) => return Ok(Err(why)),
        };
        if put(hub, &private_name, priv_doc.as_ref(), json!(target_rec)).await?
            && put(hub, &public_name, pub_doc.as_ref(), body).await?
        {
            return Ok(Ok(()));
        }
    }
}

async fn apply_task_update(
    hub: &dyn Hub,
    task: &Task,
    mut mutate: impl FnMut(&mut TaskRecord) -> Result<(), String>,
) -> Result<Result<(), String>> {
    let name = task_record_name(task)?;
    let (targets, contribs) = loop {
        let (doc, mut rec) = load::<TaskRecord>(hub, &name).await?;
        if let Err(why) = mutate(&mut rec) {
            return Ok(Err(why));
        }
        let contribs = match rec.contributions(task) {
            Ok(c) => c,
            Err(why) => return Ok(Err(why)),
        };
        let mut targets = rec.published.clone();
        targets.extend(contribs.keys().cloned());
        rec.published = targets.clone();
        if put(hub, &name, doc.as_ref(), json!(rec)).await? {
            break (targets, contribs);
        }
    };
    let task_key = task_map_key(task);
    for key in &targets {
        if let Err(why) = sync_target_task(hub, key, &task_key, contribs.get(key)).await? {
            return Ok(Err(why));
        }
    }
    Ok(Ok(()))
}

async fn apply_control_update(
    hub: &dyn Hub,
    seat: &str,
    day: &str,
    mut mutate: impl FnMut(&mut ControlRecord),
) -> Result<Result<(), String>> {
    let name = control_record_name(seat, day)?;
    let (targets, contribs) = loop {
        let (doc, mut rec) = load::<ControlRecord>(hub, &name).await?;
        mutate(&mut rec);
        let contribs = match rec.contributions() {
            Ok(c) => c,
            Err(why) => return Ok(Err(why)),
        };
        let mut targets = rec.published.clone();
        targets.extend(contribs.keys().cloned());
        rec.published = targets.clone();
        if put(hub, &name, doc.as_ref(), json!(rec)).await? {
            break (targets, contribs);
        }
    };
    let control_key = format!("{seat}.{day}");
    for key in &targets {
        if let Err(why) = sync_target_control(hub, key, &control_key, contribs.get(key)).await? {
            return Ok(Err(why));
        }
    }
    Ok(Ok(()))
}

/// Fold `event` into private state and update every affected `doc.usage.model.*` and
/// `doc.usage.host.*`. The inner `Err` refuses the event.
pub async fn count(hub: &dyn Hub, event: &Event) -> Result<Result<(), String>> {
    match event {
        Event::Bound(bound) => {
            apply_task_update(hub, &bound.task, |rec| rec.apply_bound(bound)).await
        }
        Event::TaskRun(run) => {
            apply_task_update(hub, &run.task, |rec| {
                rec.apply_run(run);
                Ok(())
            })
            .await
        }
        Event::ControlRun {
            seat,
            day,
            host,
            turn,
            tokens,
            folded,
        } => {
            apply_control_update(hub, seat, day, |rec| {
                rec.apply_run(host, turn.as_deref(), *tokens, folded);
            })
            .await
        }
        Event::TaskTurn(turn) => {
            let head_rec = match &turn.wrote_head {
                Some(head) => Some((
                    head.clone(),
                    update_head(hub, &turn.task.repo, head, |h| {
                        h.task.get_or_insert_with(|| turn.task.clone());
                    })
                    .await?,
                )),
                None => None,
            };
            apply_task_update(hub, &turn.task, |rec| {
                rec.apply_turn(turn);
                if let Some((head, h)) = &head_rec {
                    rec.absorb_head(h, head);
                }
                Ok(())
            })
            .await
        }
        Event::ControlTurn(turn) => {
            apply_control_update(hub, &turn.seat, &turn.day, |rec| {
                rec.apply_turn(turn);
            })
            .await
        }
        Event::Receipt(receipt) => {
            for item in &receipt.items {
                let entry = ReceiptEntry {
                    place: receipt.folded.place,
                    event_id: receipt.folded.id.clone(),
                    head: item.head.clone(),
                    reviewer_role: receipt.reviewer_role.clone(),
                    findings: item.findings,
                };
                if let Some(task) = &item.task {
                    if let Err(why) = apply_task_update(hub, task, |rec| {
                        rec.receipts
                            .entry(item.key.clone())
                            .or_insert_with(|| entry.clone());
                        Ok(())
                    })
                    .await?
                    {
                        return Ok(Err(why));
                    }
                } else {
                    let head_rec = update_head(hub, &receipt.repo, &item.head, |h| {
                        h.receipts
                            .entry(item.key.clone())
                            .or_insert_with(|| entry.clone());
                    })
                    .await?;
                    if let Some(task) = &head_rec.task {
                        let effective_head = head_rec
                            .linked_head
                            .as_deref()
                            .unwrap_or(&item.head)
                            .to_owned();
                        if let Err(why) = apply_task_update(hub, task, |rec| {
                            rec.receipts.entry(item.key.clone()).or_insert_with(|| {
                                let mut resolved = entry.clone();
                                resolved.head = effective_head.clone();
                                resolved
                            });
                            Ok(())
                        })
                        .await?
                        {
                            return Ok(Err(why));
                        }
                    }
                }
            }
            Ok(Ok(()))
        }
        Event::Escaped { repo, head, folded } => {
            let head_rec = update_head(hub, repo, head, |h| {
                h.escaped
                    .entry(folded.id.clone())
                    .or_insert_with(|| folded.clone());
            })
            .await?;
            if let Some(task) = &head_rec.task {
                let effective_head = head_rec.linked_head.as_deref().unwrap_or(head).to_owned();
                return apply_task_update(hub, task, |rec| {
                    rec.escaped
                        .entry(folded.id.clone())
                        .or_insert_with(|| EscapedEntry {
                            place: folded.place,
                            head: effective_head.clone(),
                        });
                    Ok(())
                })
                .await;
            }
            Ok(Ok(()))
        }
        Event::IssueClass {
            task,
            class,
            folded,
        } => {
            apply_task_update(hub, task, |rec| {
                rec.apply_class(*class, folded);
                Ok(())
            })
            .await
        }
        Event::IssueClosed { task, mark } => {
            apply_task_update(hub, task, |rec| {
                rec.apply_closed(mark);
                Ok(())
            })
            .await
        }
        Event::IssueOpened { task, place } => {
            apply_task_update(hub, task, |rec| {
                rec.apply_opened(*place);
                Ok(())
            })
            .await
        }
        Event::Landed(landed) => {
            let mut pr_head_rec = update_head(hub, &landed.repo, &landed.head, |h| {
                if let Some(t) = &landed.task {
                    h.task = Some(t.clone());
                }
                if h.pending_landed
                    .as_ref()
                    .is_none_or(|held| landed.mark.place < held.place)
                {
                    h.pending_landed = Some(landed.mark.clone());
                }
            })
            .await?;
            let resolved_task = landed.task.clone().or_else(|| pr_head_rec.task.clone());
            let mut extra_heads = Vec::new();
            let mut commits = BTreeSet::new();
            if landed.merge_commit != landed.head {
                commits.insert(landed.merge_commit.clone());
            }
            if landed.resulting_main != landed.head {
                commits.insert(landed.resulting_main.clone());
            }
            for commit in commits {
                let hrec = update_head(hub, &landed.repo, &commit, |h| {
                    h.linked_head = Some(landed.head.clone());
                    if let Some(t) = &resolved_task {
                        h.task.get_or_insert_with(|| t.clone());
                    }
                })
                .await?;
                extra_heads.push(hrec);
            }
            // If no task is known yet, propagate any parked escaped/receipt events from the
            // merge commits onto the PR head so a later writer turn picks them all up.
            if resolved_task.is_none()
                && extra_heads
                    .iter()
                    .any(|h| !h.escaped.is_empty() || !h.receipts.is_empty())
            {
                pr_head_rec = update_head(hub, &landed.repo, &landed.head, |h| {
                    for extra in &extra_heads {
                        for (id, f) in &extra.escaped {
                            h.escaped.entry(id.clone()).or_insert_with(|| f.clone());
                        }
                        for (k, r) in &extra.receipts {
                            h.receipts.entry(k.clone()).or_insert_with(|| r.clone());
                        }
                    }
                })
                .await?;
            }
            if let Some(task) = resolved_task {
                return apply_task_update(hub, &task, |rec| {
                    rec.apply_landed(&landed.mark);
                    rec.absorb_head(&pr_head_rec, &landed.head);
                    for extra in &extra_heads {
                        rec.absorb_head(extra, &landed.head);
                    }
                    Ok(())
                })
                .await;
            }
            Ok(Ok(()))
        }
    }
}

/// Once: count the events that the hub still holds from before usage folded `doc.usage.model.*`
/// and `doc.usage.host.*`. The marker is written last so a restart finishes what was left.
pub async fn count_history(hub: &dyn Hub) -> Result<()> {
    if hub.doc_get(HISTORY).await?.is_some() {
        return Ok(());
    }
    let mut earlier =
        Earlier::open(hub, &[SEAT, RUN, TURN, RECEIPT, ESCAPED, ISSUE, LANDED]).await?;
    while let Some(msg) = earlier.next(hub).await? {
        let id = &msg.env.id;
        let counted = match read(&msg) {
            Ok(Some(event)) => count(hub, &event).await,
            Ok(None) => continue,
            Err(why) => Ok(Err(why)),
        };
        match counted {
            Ok(Ok(())) => {}
            Ok(Err(why)) => tracing::warn!(id, why, "an earlier event is refused"),
            Err(e) if e.is::<HubError>() => return Err(e),
            Err(e) => tracing::warn!(id, "an earlier event is not counted: {e:#}"),
        }
    }
    if earlier.gone > 0 || earlier.unread > 0 {
        tracing::warn!(
            gone = earlier.gone,
            unread = earlier.unread,
            "earlier events could not be counted for model/host records: the hub no longer holds them, or they cannot be read"
        );
    }
    match hub
        .doc_create(HISTORY, json!({ "through": earlier.tail.seq }))
        .await
    {
        Ok(_) | Err(HubError::Conflict { .. }) => Ok(()),
        Err(e) => Err(e.into()),
    }
}
