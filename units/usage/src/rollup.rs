//! Per-model (`doc.usage.model.<account>.<model>`) and per-host (`doc.usage.host.<host>`)
//! usage records (`record.v1`), folded idempotently from EVT (#2398, #2449).
//!
//! Private documents keep event-level state keyed by event/turn id so duplicates, out-of-order
//! deliveries and restarts converge to the exact same totals and outlive evicted timelines:
//! - `doc.usage.record-task.<repo>.<issue>`: per-task worker/topic bindings, runs, failed turns,
//!   receipts, escaped defects, class and completion marks.
//! - `doc.usage.record-head.<repo>.<head>`: commit-to-task cross-reference and merge aliases for
//!   `evt.roles.escaped` and receipts/landings that arrive without `about.issue` or out of order.
//! - `doc.usage.record-control.<seat>.<YYYYMMDD>`: control-seat turns and runs by day.
//! - `doc.usage.record-mleaf.<account>.<model>.<bbbb>` and
//!   `doc.usage.record-hleaf.<host>.<bbbb>`: fixed-hash leaves (65,536 per target) holding
//!   revision-fenced task and control contributions. Oversized leaf snapshots are linked
//!   through bounded, immutable `doc.usage.record-leaf-page.<leaf hash>.<base>.<id>`
//!   documents, which are deleted once a later snapshot of the leaf supersedes them.
//! - `doc.usage.record-mbranch.<account>.<model>.<bb>` and
//!   `doc.usage.record-hbranch.<host>.<bb>`: bounded 256-entry branch summaries (`00`..`ff`).
//! - `doc.usage.record-model.<account>.<model>` and `doc.usage.record-host.<host>`: bounded
//!   256-entry root summaries (`00`..`ff`) from which bounded public documents are rendered.

use std::borrow::Cow;
use std::cmp::{Ordering, Reverse};
use std::collections::{BTreeMap, BTreeSet, BinaryHeap};

use anyhow::Result;
use hgl_ai_kit::clock::{parse_stamp, utc_stamp};
use hgl_ai_kit::hub::{is_head, is_host, is_model, is_repo, is_seat};
use hgl_ai_kit::{Doc, Hub, HubError, Message, Seat, key_token};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use crate::run::{ProviderTurnUsage, RunSeat};
use crate::schema;
use crate::seat::TURN;
use crate::store::{load, put_rev};
use crate::task::{RUN, SEAT, Task, Tokens, bridge_host};

pub const RECEIPT: &str = "evt.roles.receipt";
pub const ESCAPED: &str = "evt.roles.escaped";
pub const ISSUE: &str = "evt.forge.issue";
pub const LANDED: &str = "evt.lander.landed";
/// Present once earlier events from before this fold existed have been counted.
const HISTORY: &str = "doc.usage.record-history";
/// Safe ceiling for public `doc.usage.model.*` / `doc.usage.host.*` values (KV cap is 1,114,112).
pub const MAX_PUBLIC_BYTES: usize = 900_000;
/// Maximum `key-token.v1` length (`kit/src/hub/seat.rs`).
/// Maximum `record.v1` `by[].role` length.
const MAX_ROLE_LEN: usize = 32;
/// Maximum `doc.usage.model.v1` `model` length.
const MAX_MODEL_LEN: usize = 128;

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
                let mdl = model_key_token(model)?;
                Ok(format!("doc.usage.model.{acct}.{mdl}"))
            }
            Self::Host { host } => {
                let h = key_token(host).map_err(anyhow::Error::msg)?;
                Ok(format!("doc.usage.host.{h}"))
            }
        }
    }

    fn root_doc_name(&self) -> Result<String> {
        match self {
            Self::Model { account, model } => {
                let acct = key_token(account).map_err(anyhow::Error::msg)?;
                let mdl = model_key_token(model)?;
                Ok(format!("doc.usage.record-model.{acct}.{mdl}"))
            }
            Self::Host { host } => {
                let h = key_token(host).map_err(anyhow::Error::msg)?;
                Ok(format!("doc.usage.record-host.{h}"))
            }
        }
    }

    fn branch_doc_name(&self, branch: &str) -> Result<String> {
        match self {
            Self::Model { account, model } => {
                let acct = key_token(account).map_err(anyhow::Error::msg)?;
                let mdl = model_key_token(model)?;
                Ok(format!("doc.usage.record-mbranch.{acct}.{mdl}.{branch}"))
            }
            Self::Host { host } => {
                let h = key_token(host).map_err(anyhow::Error::msg)?;
                Ok(format!("doc.usage.record-hbranch.{h}.{branch}"))
            }
        }
    }

    fn leaf_doc_name(&self, leaf: &str) -> Result<String> {
        match self {
            Self::Model { account, model } => {
                let acct = key_token(account).map_err(anyhow::Error::msg)?;
                let mdl = model_key_token(model)?;
                Ok(format!("doc.usage.record-mleaf.{acct}.{mdl}.{leaf}"))
            }
            Self::Host { host } => {
                let h = key_token(host).map_err(anyhow::Error::msg)?;
                Ok(format!("doc.usage.record-hleaf.{h}.{leaf}"))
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
            && key_token(account).is_ok()
            && is_model(model)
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
        && s.len() <= MAX_ROLE_LEN
        && s.bytes()
            .enumerate()
            .all(|(i, b)| b.is_ascii_lowercase() || (i > 0 && (b.is_ascii_digit() || b == b'-')))
}

/// Fit a worker role (e.g. 33..38-char `review-<stage>`) or topic seat name into
/// `record.v1` `by[].role` (`^[a-z][a-z0-9-]{0,31}$`) without silently dropping rows.
/// A shortened role ends in eight hexadecimal digits from SHA-256.
pub fn fit_role(role: &str) -> String {
    if is_role(role) && !has_shortened_suffix(role, 8) {
        return role.to_owned();
    }
    tracing::warn!(role, "shortening role name to fit record.v1 by[].role");
    let mut sanitized = String::new();
    for b in role.bytes() {
        if b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-' {
            sanitized.push(char::from(b));
        } else if b.is_ascii_uppercase() {
            sanitized.push(char::from(b.to_ascii_lowercase()));
        } else {
            sanitized.push('-');
        }
    }
    if !sanitized
        .as_bytes()
        .first()
        .is_some_and(u8::is_ascii_lowercase)
    {
        sanitized = format!("t-{sanitized}");
    }
    shorten_name(
        role,
        &sanitized,
        8,
        |prefix| prefix.trim_end_matches('-'),
        is_role,
    )
}

/// Fit a valid model name into the key token limit.
pub fn fit_model(model: &str) -> Option<String> {
    if !is_model(model) {
        return None;
    }
    let fits = |name: &str| name.len() <= MAX_MODEL_LEN && key_token(name).is_ok();
    if fits(model) && !has_shortened_suffix(model, 16) {
        return Some(model.to_owned());
    }
    tracing::warn!(model, "shortening model name for its key token");
    Some(shorten_name(model, model, 16, std::convert::identity, fits))
}

fn model_key_token(model: &str) -> Result<String> {
    let fitted = fit_model(model).ok_or_else(|| anyhow::anyhow!("invalid model name"))?;
    key_token(&fitted).map_err(anyhow::Error::msg)
}

// A literal name shaped like an alias must also be shortened to avoid claiming
// the key of an unrelated long name.
fn has_shortened_suffix(name: &str, digits: usize) -> bool {
    name.rsplit_once('-').is_some_and(|(_, tail)| {
        tail.len() == digits
            && tail
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    })
}

fn shorten_name<'a>(
    original: &str,
    readable: &'a str,
    digits: usize,
    trim_prefix: impl Fn(&'a str) -> &'a str,
    fits: impl Fn(&str) -> bool,
) -> String {
    let digest = format!("{:x}", Sha256::digest(original));
    // Both callers provide ASCII prefixes and leave room for at least one byte.
    for len in (1..=readable.len()).rev() {
        let prefix = trim_prefix(&readable[..len]);
        let candidate = format!("{prefix}-{}", &digest[..digits]);
        if fits(&candidate) {
            return candidate;
        }
    }
    unreachable!("a one-letter prefix and digest fit both usage limits")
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

struct LeafLoc {
    branch: String,
    sub: String,
    leaf: String,
}

fn leaf_loc(namespace: &str, key: &str) -> LeafLoc {
    let digest = Sha256::digest(format!("{namespace}:{key}"));
    let branch = format!("{:02x}", digest[0]);
    let sub = format!("{:02x}", digest[1]);
    let leaf = format!("{branch}{sub}");
    LeafLoc { branch, sub, leaf }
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
    pub control_role: Option<String>,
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
    pub control_role: Option<String>,
    pub binding: u64,
    pub turn_id: String,
    pub host: String,
    pub account: Option<String>,
    pub model: Option<String>,
    pub failed: bool,
    pub start_head: Option<String>,
    pub end_head: Option<String>,
    pub can_write: bool,
    pub round_end_done: bool,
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
    pub reviewer_host: Option<String>,
    pub reviewer_account: Option<String>,
    pub reviewer_model: Option<String>,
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
        folded: Folded,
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
    let control_role = body["role"]
        .as_str()
        .filter(|r| is_role(r))
        .map(str::to_owned);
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
        control_role: control_role.filter(|_| topic),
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
    let control_role = body["role"]
        .as_str()
        .filter(|r| is_role(r))
        .map(str::to_owned);
    let failed = phase == "failed";
    let round_end_done = phase == "round-end-done";
    let start_head = body["start_head"]
        .as_str()
        .filter(|h| is_head(h))
        .map(str::to_owned);
    let end_head = body["end_head"]
        .as_str()
        .filter(|h| is_head(h))
        .map(str::to_owned);
    let can_write = body["can_write"].as_bool().unwrap_or(false) || round_end_done;
    match seat {
        Seat::Control { name } => {
            if round_end_done {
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
            let task = turn_task(body, &seat, repo, issue)?;
            Ok(Some(Event::TaskTurn(Box::new(TaskTurnEvent {
                task,
                role: role.clone(),
                topic: false,
                control_role: None,
                binding: body["binding"].as_u64().unwrap_or(0),
                turn_id,
                host,
                account,
                model,
                failed,
                start_head,
                end_head,
                can_write,
                round_end_done,
                at: hub_stamp(msg)?,
                folded: Folded::of(msg),
            }))))
        }
        Seat::Topic {
            ref name,
            ref repo,
            issue,
        } => {
            let task = turn_task(body, &seat, repo, issue)?;
            Ok(Some(Event::TaskTurn(Box::new(TaskTurnEvent {
                task,
                role: name.clone(),
                topic: true,
                control_role,
                binding: body["binding"].as_u64().unwrap_or(0),
                turn_id,
                host,
                account,
                model,
                failed,
                start_head,
                end_head,
                can_write,
                round_end_done,
                at: hub_stamp(msg)?,
                folded: Folded::of(msg),
            }))))
        }
    }
}

fn turn_task(body: &Value, seat: &Seat, repo: &str, issue: u64) -> Result<Task, String> {
    match body.get("task") {
        Some(v) => {
            let t: Task =
                serde_json::from_value(v.clone()).map_err(|e| format!("invalid turn task: {e}"))?;
            of_task(seat, &t)?;
            Ok(t)
        }
        None => Ok(Task {
            repo: repo.to_owned(),
            issue,
        }),
    }
}

fn read_receipt(msg: &Message) -> Result<Option<Event>, String> {
    if msg.env.v != 2 {
        return Err(format!("unsupported {RECEIPT} v{}", msg.env.v));
    }
    if !schema::accepts("evt.roles.receipt.v2", &msg.body) {
        return Err(format!("invalid {RECEIPT}.v2"));
    }
    let Some(sender_host) = msg.env.sender.strip_prefix("bridge.") else {
        return Err("missing bridge host".into());
    };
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
    let reviewer_host = is_host(sender_host).then(|| sender_host.to_owned());
    let reviewer_account = msg
        .env
        .account
        .as_deref()
        .filter(|a| is_seat(a))
        .map(str::to_owned);
    let reviewer_model = msg
        .env
        .model
        .as_deref()
        .filter(|m| is_model(m))
        .map(str::to_owned);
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
                Some(Seat::Worker { repo: r, issue, .. }) if *r == repo => Some(Task {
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
        reviewer_host,
        reviewer_account,
        reviewer_model,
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
            folded: Folded::of(msg),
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

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct TurnTarget {
    place: u64,
    folded: Folded,
    target: Target,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
struct BindingRecord {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    control_role: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    control_role_folded: Option<Folded>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    bound: Option<Target>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    bound_folded: Option<Folded>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    turn_target: Option<TurnTarget>,
    #[serde(default)]
    runs: BTreeMap<String, RunEntry>,
    #[serde(default)]
    failed_turns: BTreeMap<String, FailedTurn>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    first_at: Option<String>,
    /// `turn_id -> (end_head, folded)` for writable turns (`start_head != end_head`) and
    /// `round-end-done`.
    #[serde(default)]
    wrote_turns: BTreeMap<String, (String, Folded)>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct ReceiptEntry {
    place: u64,
    event_id: String,
    head: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    reviewer_role: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    reviewer_host: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    reviewer_account: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    reviewer_model: Option<String>,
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
    /// For `merge_commit`/`resulting_main`: the PR head that was merged.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    linked_head: Option<String>,
    /// Reverse links from a PR head to its `merge_commit` and `resulting_main` aliases.
    #[serde(default)]
    aliases: BTreeSet<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pending_landed: Option<DoneMark>,
    #[serde(default)]
    escaped: BTreeMap<String, Folded>,
    #[serde(default)]
    receipts: BTreeMap<String, ReceiptEntry>,
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
enum SeatSlot {
    Worker(String, u64),
    Topic(String, u64),
}

/// `doc.usage.record-task.<repo>.<issue>`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
struct TaskRecord {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    class: Option<(u64, String, Option<TaskClass>)>,
    #[serde(default)]
    ever_classified: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    landed: Option<DoneMark>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    closed: Option<DoneMark>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    reopened: Option<Folded>,
    /// Worker bindings: by worker role, then binding number (`0` if unnumbered).
    #[serde(default)]
    workers: BTreeMap<String, BTreeMap<u64, BindingRecord>>,
    /// Topic bindings: by control seat name, then binding number (`0` if unnumbered).
    #[serde(default)]
    topics: BTreeMap<String, BTreeMap<u64, BindingRecord>>,
    /// `turn_id -> (Folded, Target)` for joining topic runs by turn id.
    #[serde(default)]
    turn_targets: BTreeMap<String, (Folded, Target)>,
    /// `turn_id -> start_head` to filter out unmoved writable turns and debt checkpoints.
    #[serde(default)]
    turn_starts: BTreeMap<String, String>,
    #[serde(default)]
    receipts: BTreeMap<String, ReceiptEntry>,
    #[serde(default)]
    escaped: BTreeMap<String, EscapedEntry>,
    /// Every target this task has ever published a contribution to.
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
    /// Keeps a zero-row contribution alive after a reopen/unlabel removes a done row so
    /// target `folded` advances monotonically even when older tasks remain on that target.
    #[serde(default)]
    retain_folded: bool,
    folded: Folded,
}

impl TaskContribution {
    fn is_nonempty(&self) -> bool {
        self.has_runs
            || self.findings > 0
            || self.failures > 0
            || !self.done_rows.is_empty()
            || self.retain_folded
    }
}

#[derive(Debug, Default)]
struct RoleAcc {
    /// Original seat role (`seat-parts.v1` worker role) for matching receipts.
    raw_worker_role: Option<String>,
    cost: FigureSum,
    findings: u64,
    first_at: Option<String>,
    presence_folded: Folded,
    is_writer: bool,
}

#[derive(Debug, Default)]
struct TargetAcc {
    cost: FigureSum,
    findings: u64,
    failures: u64,
    has_runs: bool,
    /// Earliest binding or identifying turn for this target, even after rebinding.
    first_presence_place: Option<u64>,
    /// Keyed by the full role name.
    roles: BTreeMap<String, RoleAcc>,
    folded: Folded,
}

type SlotFindings = BTreeMap<SeatSlot, (u64, Folded)>;
type TaskContributions = BTreeMap<RecordKey, TaskContribution>;

impl TaskRecord {
    fn slot_mut(&mut self, topic: bool, name: &str, number: u64) -> &mut BindingRecord {
        let map = if topic {
            &mut self.topics
        } else {
            &mut self.workers
        };
        map.entry(name.to_owned())
            .or_default()
            .entry(number)
            .or_default()
    }

    fn apply_bound(&mut self, bound: &BoundEvent) -> Result<(), String> {
        let rec = self.slot_mut(bound.topic, &bound.role, bound.number);
        if bound.control_role.is_some() {
            if rec.control_role.is_none() {
                rec.control_role = bound.control_role.clone();
                rec.control_role_folded = Some(bound.folded.clone());
            } else if rec.control_role == bound.control_role
                && rec
                    .control_role_folded
                    .as_ref()
                    .is_none_or(|f| bound.folded < *f)
            {
                rec.control_role_folded = Some(bound.folded.clone());
            }
        }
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
        let rec = self.slot_mut(run.topic, &run.role, run.binding);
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
        if let Some(sh) = &turn.start_head {
            self.turn_starts
                .entry(turn.turn_id.clone())
                .or_insert_with(|| sh.clone());
        }
        let has_model = |t: &Target| t.account.is_some() && t.model.is_some();
        match self.turn_targets.entry(turn.turn_id.clone()) {
            std::collections::btree_map::Entry::Vacant(free) => {
                free.insert((turn.folded.clone(), target.clone()));
            }
            std::collections::btree_map::Entry::Occupied(mut held) => {
                let (held_folded, held_target) = held.get_mut();
                let was_full = has_model(held_target);
                let now_full = has_model(&target);
                if (!was_full && now_full) || (was_full == now_full && turn.folded < *held_folded) {
                    *held_folded = turn.folded.clone();
                }
                if held_target.account.is_none() && target.account.is_some() {
                    held_target.account = target.account.clone();
                }
                if held_target.model.is_none() && target.model.is_some() {
                    held_target.model = target.model.clone();
                }
            }
        }
        let rec = self.slot_mut(turn.topic, &turn.role, turn.binding);
        if turn.control_role.is_some() {
            if rec.control_role.is_none() {
                rec.control_role = turn.control_role.clone();
                rec.control_role_folded = Some(turn.folded.clone());
            } else if rec.control_role == turn.control_role
                && rec
                    .control_role_folded
                    .as_ref()
                    .is_none_or(|f| turn.folded < *f)
            {
                rec.control_role_folded = Some(turn.folded.clone());
            }
        }
        let rank = |place: u64, t: &Target| (has_model(t), place);
        if rec
            .turn_target
            .as_ref()
            .is_none_or(|tt| rank(turn.folded.place, &target) > rank(tt.place, &tt.target))
        {
            rec.turn_target = Some(TurnTarget {
                place: turn.folded.place,
                folded: turn.folded.clone(),
                target,
            });
        }
        min_stamp(&mut rec.first_at, &turn.at);
        // Credit a writable turn only when it actually moved the head (`start_head != end_head`).
        if turn.can_write
            && let Some(eh) = &turn.end_head
            && (turn.round_end_done || turn.start_head.as_deref() != Some(eh.as_str()))
        {
            match rec.wrote_turns.entry(turn.turn_id.clone()) {
                std::collections::btree_map::Entry::Vacant(free) => {
                    free.insert((eh.clone(), turn.folded.clone()));
                }
                std::collections::btree_map::Entry::Occupied(mut held) => {
                    if turn.folded < held.get().1 {
                        held.insert((eh.clone(), turn.folded.clone()));
                    }
                }
            }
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
        if class.is_some() {
            self.ever_classified = true;
        }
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

    fn apply_opened(&mut self, folded: &Folded) {
        if self
            .reopened
            .as_ref()
            .is_none_or(|held| folded.place > held.place)
        {
            self.reopened = Some(folded.clone());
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
            .filter(|c| self.reopened.as_ref().is_none_or(|r| c.place > r.place))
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

    fn moved_heads<'a>(
        &'a self,
        rec: &'a BindingRecord,
    ) -> impl Iterator<Item = (&'a str, &'a Folded)> {
        rec.wrote_turns
            .iter()
            .filter_map(|(turn_id, (end_head, folded))| {
                let unmoved = self
                    .turn_starts
                    .get(turn_id)
                    .is_some_and(|start| start == end_head);
                (!unmoved).then_some((end_head.as_str(), folded))
            })
    }

    fn writer_for_head(&self, head: &str) -> Option<(SeatSlot, Option<Folded>)> {
        let mut best: Option<(u64, SeatSlot, Folded)> = None;
        for (role, bindings) in &self.workers {
            for (&number, rec) in bindings {
                if let Some((_, wf)) = self.moved_heads(rec).find(|(h, _)| *h == head) {
                    let slot = SeatSlot::Worker(role.clone(), number);
                    if best
                        .as_ref()
                        .is_none_or(|(n, s, _)| (number, &slot) > (*n, s))
                    {
                        best = Some((number, slot, wf.clone()));
                    }
                }
            }
        }
        for (name, bindings) in &self.topics {
            for (&number, rec) in bindings {
                if let Some((_, wf)) = self.moved_heads(rec).find(|(h, _)| *h == head) {
                    let slot = SeatSlot::Topic(name.clone(), number);
                    if best
                        .as_ref()
                        .is_none_or(|(n, s, _)| (number, &slot) > (*n, s))
                    {
                        best = Some((number, slot, wf.clone()));
                    }
                }
            }
        }
        if let Some((_, slot, wf)) = best {
            return Some((slot, Some(wf)));
        }
        let impl_bindings = self.workers.get("impl")?;
        let (&number, _) = impl_bindings.last_key_value()?;
        Some((SeatSlot::Worker("impl".to_owned(), number), None))
    }

    fn binding_display_role(topic: bool, name: &str, rec: &BindingRecord) -> String {
        if topic && let Some(role) = &rec.control_role {
            return role.clone();
        }
        name.to_owned()
    }

    fn contributions(&self, task: &Task) -> Result<TaskContributions, String> {
        let mut slot_findings: SlotFindings = BTreeMap::new();
        let mut max_receipt_folded = Folded::default();
        for receipt in self.receipts.values() {
            max_receipt_folded.bump(&receipt.folded());
            if receipt.findings > 0
                && let Some((writer, writer_folded)) = self.writer_for_head(&receipt.head)
            {
                let entry = slot_findings.entry(writer).or_default();
                entry.0 += receipt.findings;
                entry.1.bump(&receipt.folded());
                if let Some(wf) = writer_folded {
                    entry.1.bump(&wf);
                }
            }
        }
        for (id, esc) in &self.escaped {
            if let Some((writer, writer_folded)) = self.writer_for_head(&esc.head) {
                let entry = slot_findings.entry(writer).or_default();
                entry.0 += 1;
                entry.1.bump(&Folded {
                    place: esc.place,
                    id: id.clone(),
                });
                if let Some(wf) = writer_folded {
                    entry.1.bump(&wf);
                }
            }
        }
        let total_rounds = self.receipts.len() as u64;

        let mut accs: BTreeMap<RecordKey, TargetAcc> = BTreeMap::new();
        let mut worker_role_models: BTreeMap<String, BTreeSet<(String, String)>> = BTreeMap::new();
        let mut worker_role_host_models: BTreeMap<(String, String), BTreeSet<(String, String)>> =
            BTreeMap::new();

        // Accumulate worker bindings and topic bindings completely separately.
        for (topic, groups) in [(false, &self.workers), (true, &self.topics)] {
            for (name, bindings) in groups {
                for (&number, rec) in bindings {
                    let display_role = Self::binding_display_role(topic, name, rec);
                    let slot = if topic {
                        SeatSlot::Topic(name.clone(), number)
                    } else {
                        SeatSlot::Worker(name.clone(), number)
                    };
                    let mut moved_any = false;
                    let mut moved_folded = Folded::default();
                    for (_, wf) in self.moved_heads(rec) {
                        moved_any = true;
                        moved_folded.bump(wf);
                    }
                    let is_writer = (!topic && name == "impl") || moved_any;
                    let presence_target = rec
                        .bound
                        .as_ref()
                        .or_else(|| rec.turn_target.as_ref().map(|tt| &tt.target));
                    let presence_folded = rec
                        .bound_folded
                        .as_ref()
                        .or_else(|| rec.turn_target.as_ref().map(|tt| &tt.folded));

                    if let Some(target) = presence_target {
                        if !topic
                            && let (Some(a), Some(m)) = (&target.account, &target.model)
                            && is_seat(a)
                            && is_model(m)
                        {
                            worker_role_models
                                .entry(name.clone())
                                .or_default()
                                .insert((a.clone(), m.clone()));
                            if is_host(&target.host) {
                                worker_role_host_models
                                    .entry((name.clone(), target.host.clone()))
                                    .or_default()
                                    .insert((a.clone(), m.clone()));
                            }
                        }
                        for key in target.record_keys() {
                            let acc = accs.entry(key).or_default();
                            let role_acc = acc.roles.entry(display_role.clone()).or_default();
                            if !topic {
                                role_acc.raw_worker_role = Some(name.clone());
                            }
                            role_acc.is_writer |= is_writer;
                            if let Some(pf) = presence_folded {
                                if pf.is_set() {
                                    acc.first_presence_place = Some(
                                        acc.first_presence_place
                                            .map_or(pf.place, |first| first.min(pf.place)),
                                    );
                                }
                                role_acc.presence_folded.bump(pf);
                            }
                            if topic && let Some(cf) = &rec.control_role_folded {
                                role_acc.presence_folded.bump(cf);
                            }
                            if moved_folded.is_set() {
                                role_acc.presence_folded.bump(&moved_folded);
                            }
                            if let Some(at) = &rec.first_at {
                                min_stamp(&mut role_acc.first_at, at);
                            }
                        }
                    }

                    // Runs.
                    if !topic {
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
                                    let role_acc =
                                        acc.roles.entry(display_role.clone()).or_default();
                                    role_acc.raw_worker_role = Some(name.clone());
                                    role_acc.is_writer |= is_writer;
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
                                .map(|t| (rec.bound_folded.as_ref(), t))
                                .or_else(|| {
                                    run.turn
                                        .as_ref()
                                        .and_then(|t| self.turn_targets.get(t))
                                        .map(|(f, t)| (Some(f), t))
                                })
                                .or_else(|| {
                                    rec.turn_target
                                        .as_ref()
                                        .map(|tt| (Some(&tt.folded), &tt.target))
                                });
                            let (id_folded, keys) = match resolved {
                                Some((f, t)) => (f, t.record_keys()),
                                None => (
                                    None,
                                    run.host
                                        .as_ref()
                                        .filter(|h| is_host(h) && key_token(h).is_ok())
                                        .map(|h| vec![RecordKey::Host { host: h.clone() }])
                                        .unwrap_or_default(),
                                ),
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
                                if let Some(idf) = id_folded {
                                    acc.folded.bump(idf);
                                }
                                let role_acc = acc.roles.entry(display_role.clone()).or_default();
                                role_acc.is_writer |= is_writer;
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
                            let role_acc = acc.roles.entry(display_role.clone()).or_default();
                            if !topic {
                                role_acc.raw_worker_role = Some(name.clone());
                            }
                            role_acc.is_writer |= is_writer;
                            if let Some(at) = &rec.first_at {
                                min_stamp(&mut role_acc.first_at, at);
                            }
                        }
                    }

                    // Findings against this binding's work.
                    if let Some((fcount, ffolded)) = slot_findings.get(&slot)
                        && let Some(target) = presence_target
                    {
                        for key in target.record_keys() {
                            let acc = accs.entry(key).or_default();
                            acc.findings += *fcount;
                            acc.folded.bump(ffolded);
                            if let Some(pf) = presence_folded {
                                acc.folded.bump(pf);
                            }
                            let role_acc = acc.roles.entry(display_role.clone()).or_default();
                            if !topic {
                                role_acc.raw_worker_role = Some(name.clone());
                            }
                            role_acc.is_writer |= is_writer;
                            role_acc.findings += *fcount;
                            if let Some(at) = &rec.first_at {
                                min_stamp(&mut role_acc.first_at, at);
                            }
                        }
                    }
                }
            }
        }

        let done = self.done_mark();
        let class = self.task_class();
        // Retain reopen / unlabel events so removing a done row advances `folded` instead of
        // moving backwards, including for bound-only tasks with no runs.
        let reopen_folded = self
            .closed
            .as_ref()
            .and_then(|c| self.reopened.as_ref().filter(|r| r.place >= c.place));
        let unlabel_folded = done.and_then(|_| {
            self.class.as_ref().and_then(|(place, id, cls)| {
                cls.is_none().then(|| Folded {
                    place: *place,
                    id: id.clone(),
                })
            })
        });
        let removed_done_folded = if self.ever_classified {
            if done.is_none() {
                reopen_folded.cloned()
            } else {
                unlabel_folded.clone()
            }
        } else {
            None
        };

        let mut out = BTreeMap::new();
        for (key, mut acc) in accs {
            let mut retain_folded = false;
            if let Some(rf) = &removed_done_folded
                && acc
                    .first_presence_place
                    .is_some_and(|place| place < rf.place)
            {
                acc.folded.bump(rf);
                retain_folded = true;
            } else {
                if let Some(rf) = reopen_folded {
                    acc.folded.bump(rf);
                }
                if let Some(uf) = &unlabel_folded {
                    acc.folded.bump(uf);
                }
            }
            let mut done_rows = Vec::new();
            if let (Some(done_mark), Some((task_class, class_folded))) = (done, &class) {
                for (display_role, role_acc) in &acc.roles {
                    let (rounds, receipt_folded) = if role_acc.is_writer {
                        (total_rounds, max_receipt_folded.clone())
                    } else if let Some(raw_role) = &role_acc.raw_worker_role {
                        reviewer_rounds_for(
                            &self.receipts,
                            raw_role,
                            &key,
                            &worker_role_models,
                            &worker_role_host_models,
                        )
                    } else {
                        (0, Folded::default())
                    };
                    let time_s = match (
                        role_acc.first_at.as_deref().and_then(parse_stamp),
                        parse_stamp(&done_mark.at),
                    ) {
                        (Some(start), Some(end)) => (end - start).num_seconds().max(0) as u64,
                        _ => 0,
                    };
                    done_rows.push(DoneRow {
                        role: display_role.clone(),
                        class: *task_class,
                        task: task.clone(),
                        done_at: done_mark.at.clone(),
                        time_s,
                        cost: role_acc.cost,
                        rounds,
                        findings: role_acc.findings,
                    });
                    acc.folded.bump(&role_acc.presence_folded);
                    acc.folded.bump(&done_mark.folded());
                    acc.folded.bump(class_folded);
                    if rounds > 0 {
                        acc.folded.bump(&receipt_folded);
                    }
                }
            }
            let contrib = TaskContribution {
                cost: acc.cost,
                findings: acc.findings,
                failures: acc.failures,
                has_runs: acc.has_runs,
                done_rows,
                retain_folded,
                folded: acc.folded,
            };
            if contrib.is_nonempty() && contrib.folded.is_set() {
                out.insert(key, contrib);
            }
        }
        Ok(out)
    }
}

fn reviewer_rounds_for(
    receipts: &BTreeMap<String, ReceiptEntry>,
    raw_role: &str,
    key: &RecordKey,
    role_models: &BTreeMap<String, BTreeSet<(String, String)>>,
    role_host_models: &BTreeMap<(String, String), BTreeSet<(String, String)>>,
) -> (u64, Folded) {
    let mut rounds = 0u64;
    let mut folded = Folded::default();
    for r in receipts.values() {
        if r.reviewer_role.as_deref() != Some(raw_role) {
            continue;
        }
        let matches = match key {
            RecordKey::Model { account, model } => {
                if let (Some(ra), Some(rm)) = (&r.reviewer_account, &r.reviewer_model) {
                    ra == account && rm == model
                } else if let Some(rh) = &r.reviewer_host {
                    role_host_models
                        .get(&(raw_role.to_owned(), rh.clone()))
                        .is_some_and(|set| {
                            set.len() == 1 && set.contains(&(account.clone(), model.clone()))
                        })
                } else {
                    role_models.get(raw_role).is_some_and(|set| {
                        set.len() == 1 && set.contains(&(account.clone(), model.clone()))
                    })
                }
            }
            RecordKey::Host { host } => r.reviewer_host.as_deref().is_none_or(|rh| rh == host),
        };
        if matches {
            rounds += 1;
            folded.bump(&r.folded());
        }
    }
    (rounds, folded)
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
    identified: Option<Folded>,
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
        let has_id = turn.account.is_some() && turn.model.is_some();
        let entry = self
            .turns
            .entry(turn.turn_id.clone())
            .or_insert_with(|| ControlTurn {
                host: turn.host.clone(),
                account: turn.account.clone(),
                model: turn.model.clone(),
                identified: has_id.then(|| turn.folded.clone()),
                failed: None,
            });
        if entry.account.is_none() && turn.account.is_some() {
            entry.account = turn.account.clone();
        }
        if entry.model.is_none() && turn.model.is_some() {
            entry.model = turn.model.clone();
        }
        if has_id
            && entry
                .identified
                .as_ref()
                .is_none_or(|held| turn.folded.place < held.place)
        {
            entry.identified = Some(turn.folded.clone());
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
            if is_host(&run.host) && key_token(&run.host).is_ok() {
                let entry = out
                    .entry(RecordKey::Host {
                        host: run.host.clone(),
                    })
                    .or_default();
                entry.cost.add_tokens(run.tokens)?;
                entry.has_runs = true;
                entry.folded.bump(&run_folded);
            }
            if let Some(turn_id) = &run.turn
                && let Some(turn) = self.turns.get(turn_id)
                && let (Some(account), Some(model)) = (&turn.account, &turn.model)
                && is_seat(account)
                && key_token(account).is_ok()
                && is_model(model)
            {
                let entry = out
                    .entry(RecordKey::Model {
                        account: account.clone(),
                        model: model.clone(),
                    })
                    .or_default();
                entry.cost.add_tokens(run.tokens)?;
                entry.has_runs = true;
                entry.folded.bump(&run_folded);
                if let Some(idf) = &turn.identified {
                    entry.folded.bump(idf);
                }
            }
        }
        out.retain(|_, c| c.is_nonempty() && c.folded.is_set());
        Ok(out)
    }
}

// --- Fixed-fanout 256x256 target radix tree ---

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct ShardEntry<T> {
    rev: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    value: Option<T>,
}

/// `doc.usage.record-mleaf.<account>.<model>.<bbbb>` or `doc.usage.record-hleaf.<host>.<bbbb>`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
struct TargetLeaf {
    /// Overflow pages may be on the hub for this leaf, also where it now fits its document.
    /// Written before the first page is, and kept from then on.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    paged: bool,
    #[serde(default)]
    tasks: BTreeMap<String, ShardEntry<TaskContribution>>,
    #[serde(default)]
    control: BTreeMap<String, ShardEntry<ControlContribution>>,
}

// Overflow pages are immutable. Publishing the leaf pointer by CAS makes the
// complete snapshot visible at once.
//
// A page belongs to one leaf and to the revision (`base`) that its snapshot is written
// over. A pointer over `base` can be published only while the leaf is still at `base`, so
// once the leaf is at a later revision, a page of an earlier base is either in the pointer
// of that revision or never needed again. That lets any writer reclaim what others left,
// after a lost race or a crash too, without knowing who else is writing. `paged` tells it
// where to look: without it, a leaf that has fitted its document so far has no page.
const MAX_INLINE_LEAF_BYTES: usize = 900_000;
const LEAF_PAGE_BYTES: usize = 128 * 1024;
const LEAF_PAGE_PREFIX: &str = "doc.usage.record-leaf-page.";

#[derive(Serialize, Deserialize)]
struct LeafPage {
    text: String,
    next: Option<String>,
}

fn leaf_page_name(id: &str) -> String {
    format!("{LEAF_PAGE_PREFIX}{id}")
}

/// What the page ids of the leaf document `name` start with, before `<base>.<hash>`.
fn leaf_page_scope(name: &str) -> String {
    format!("{:x}.", Sha256::digest(name))
}

/// The value to publish for the leaf that `serialized` is, over revision `base` of the
/// document `name` (0 where there is none), and the ids of the pages that it links.
async fn encode_leaf(
    hub: &dyn Hub,
    name: &str,
    base: u64,
    serialized: &str,
) -> Result<(Value, BTreeSet<String>)> {
    let mut pages = BTreeSet::new();
    if serialized.len() <= MAX_INLINE_LEAF_BYTES {
        return Ok((serde_json::from_str(serialized)?, pages));
    }

    // Each JSON string may expand up to six times when embedded in a page.
    let scope = leaf_page_scope(name);
    let mut next = None;
    let mut end = serialized.len();
    while end > 0 {
        let mut start = end.saturating_sub(LEAF_PAGE_BYTES);
        while !serialized.is_char_boundary(start) {
            start += 1;
        }
        let page = LeafPage {
            text: serialized[start..end].to_owned(),
            next,
        };
        let bytes = serde_json::to_vec(&page)?;
        let id = format!("{scope}{base}.{:x}", Sha256::digest(&bytes));
        match hub
            .doc_create(&leaf_page_name(&id), serde_json::from_slice(&bytes)?)
            .await
        {
            // Held already: of a rival over the same base, or of an interrupted try.
            Ok(_) | Err(HubError::Conflict { .. }) => {}
            Err(err) => return Err(err.into()),
        }
        pages.insert(id.clone());
        next = Some(id);
        end = start;
    }
    Ok((json!({ "first_page": next }), pages))
}

struct LoadedLeaf {
    doc: Option<Doc>,
    leaf: TargetLeaf,
    /// The ids of the overflow pages that `doc` links.
    pages: BTreeSet<String>,
}

impl LoadedLeaf {
    /// The revision of the document, 0 where there is none.
    fn rev(&self) -> u64 {
        self.doc.as_ref().map_or(0, |doc| doc.revision.0)
    }
}

/// Read the leaf document `name` whole. Where a page is gone because a later snapshot
/// superseded the one being read, that later one is read instead.
async fn load_leaf(hub: &dyn Hub, name: &str) -> Result<LoadedLeaf> {
    let mut missing: Option<(u64, String)> = None;
    'snapshot: loop {
        let doc = hub.doc_get(name).await?;
        let rev = doc.as_ref().map_or(0, |doc| doc.revision.0);
        if let Some((at, id)) = &missing {
            anyhow::ensure!(*at != rev, "missing leaf page {id} for {name}");
        }
        let mut pages = BTreeSet::new();
        let leaf = match &doc {
            None => TargetLeaf::default(),
            Some(held) => match held.value.get("first_page") {
                None => serde_json::from_value(held.value.clone())?,
                Some(first) => {
                    let mut next = serde_json::from_value::<Option<String>>(first.clone())?;
                    let mut serialized = String::new();
                    while let Some(id) = next {
                        let Some(page) = hub.doc_get(&leaf_page_name(&id)).await? else {
                            missing = Some((rev, id));
                            continue 'snapshot;
                        };
                        let page: LeafPage = serde_json::from_value(page.value)?;
                        serialized.push_str(&page.text);
                        pages.insert(id);
                        next = page.next;
                    }
                    serde_json::from_str(&serialized)?
                }
            },
        };
        return Ok(LoadedLeaf { doc, leaf, pages });
    }
}

/// Delete the overflow pages of the leaf document `name` that its snapshot at revision
/// `rev`, which links `linked`, has superseded. Safe where the leaf has moved on since:
/// what was written over `rev` or later stays.
///
/// The snapshot is published already, so a failure here holds up no totals: the next
/// publication or replay on this leaf deletes what is left. Pages from before they were
/// named by leaf stay, since another leaf may link the same one.
async fn reclaim_pages(hub: &dyn Hub, name: &str, rev: u64, linked: &BTreeSet<String>) {
    let reclaim = async {
        let scope = leaf_page_name(&leaf_page_scope(name));
        for page in hub.doc_keys(&scope).await? {
            let is_superseded = page
                .strip_prefix(&scope)
                .and_then(|rest| rest.split_once('.'))
                .and_then(|(base, _)| base.parse::<u64>().ok())
                .is_some_and(|base| base < rev);
            let is_linked = page
                .strip_prefix(LEAF_PAGE_PREFIX)
                .is_some_and(|id| linked.contains(id));
            if !is_superseded || is_linked {
                continue;
            }
            let Some(doc) = hub.doc_get(&page).await? else {
                continue;
            };
            match hub.doc_delete(&page, doc.revision).await {
                // Another writer reclaimed it first.
                Ok(()) | Err(HubError::Conflict { .. }) => {}
                Err(err) => return Err(err),
            }
        }
        Ok::<_, HubError>(())
    };
    if let Err(err) = reclaim.await {
        tracing::warn!(
            name,
            "superseded leaf pages are left for the next update: {err}"
        );
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
struct TreeSummary {
    rev: u64,
    cost: FigureSum,
    findings: u64,
    failures: u64,
    #[serde(default)]
    done_count: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    newest_done_at: Option<String>,
    folded: Folded,
}

impl TargetLeaf {
    fn summary(&self, rev: u64) -> Result<TreeSummary, String> {
        let mut s = TreeSummary {
            rev,
            ..TreeSummary::default()
        };
        for entry in self.tasks.values() {
            let Some(c) = &entry.value else {
                continue;
            };
            s.cost.add_sum(c.cost)?;
            s.findings += c.findings;
            s.failures += c.failures;
            s.done_count += c.done_rows.len() as u64;
            for row in &c.done_rows {
                if s.newest_done_at
                    .as_deref()
                    .is_none_or(|prev| row.done_at.as_str() > prev)
                {
                    s.newest_done_at = Some(row.done_at.clone());
                }
            }
            s.folded.bump(&c.folded);
        }
        for entry in self.control.values() {
            let Some(c) = &entry.value else {
                continue;
            };
            s.cost.add_sum(c.cost)?;
            s.failures += c.failures;
            s.folded.bump(&c.folded);
        }
        Ok(s)
    }

    fn done_rows(&self, out: &mut Vec<DoneRow>) {
        for entry in self.tasks.values() {
            if let Some(c) = &entry.value {
                out.extend(c.done_rows.iter().cloned());
            }
        }
    }
}

/// `doc.usage.record-mbranch.<account>.<model>.<bb>` or `doc.usage.record-hbranch.<host>.<bb>`.
/// Bounded to at most 256 leaf summaries (`00`..`ff`).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
struct TargetBranch {
    #[serde(default)]
    leaves: BTreeMap<String, TreeSummary>,
}

impl TargetBranch {
    fn summary(&self, rev: u64) -> Result<TreeSummary, String> {
        let mut s = TreeSummary {
            rev,
            ..TreeSummary::default()
        };
        for leaf in self.leaves.values() {
            s.cost.add_sum(leaf.cost)?;
            s.findings += leaf.findings;
            s.failures += leaf.failures;
            s.done_count += leaf.done_count;
            if let Some(newest) = &leaf.newest_done_at
                && s.newest_done_at
                    .as_deref()
                    .is_none_or(|prev| newest.as_str() > prev)
            {
                s.newest_done_at = Some(newest.clone());
            }
            s.folded.bump(&leaf.folded);
        }
        Ok(s)
    }
}

/// `doc.usage.record-model.<account>.<model>` or `doc.usage.record-host.<host>`.
/// Bounded to at most 256 branch summaries (`00`..`ff`).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
struct TargetRoot {
    #[serde(default)]
    branches: BTreeMap<String, TreeSummary>,
    #[serde(default)]
    folded: Folded,
}

impl TargetRoot {
    fn apply_branch(&mut self, branch_id: &str, summary: &TreeSummary) {
        if summary.rev != 0
            && self
                .branches
                .get(branch_id)
                .is_none_or(|held| held.rev <= summary.rev)
        {
            self.branches.insert(branch_id.to_owned(), summary.clone());
        }
    }

    fn recompute_folded(&mut self) {
        self.folded = Folded::default();
        for summary in self.branches.values() {
            self.folded.bump(&summary.folded);
        }
    }

    fn totals(&self) -> Result<(FigureSum, u64, u64), String> {
        let mut cost = FigureSum::default();
        let mut findings = 0u64;
        let mut failures = 0u64;
        for s in self.branches.values() {
            cost.add_sum(s.cost)?;
            findings += s.findings;
            failures += s.failures;
        }
        Ok((cost, findings, failures))
    }
}

fn json_len(v: &Value) -> usize {
    serde_json::to_vec(v).map_or(usize::MAX, |b| b.len())
}

fn render_public(
    key: &RecordKey,
    cost: FigureSum,
    findings: u64,
    failures: u64,
    folded: &Folded,
    rows: &[DoneRow],
) -> Result<Value, String> {
    let mut groups: BTreeMap<(String, TaskClass), Vec<&DoneRow>> = BTreeMap::new();
    for row in rows {
        groups
            .entry((row.role.clone(), row.class))
            .or_default()
            .push(row);
    }
    let mut by = Vec::new();
    for ((role, class), mut group) in groups {
        group.sort_by(|a, b| a.done_at.cmp(&b.done_at).then_with(|| a.task.cmp(&b.task)));
        let tasks: Vec<Value> = group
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
        let fitted = fit_role(&role);
        let mut group = json!({
            "role": fitted,
            "class": class,
            "tasks": tasks,
        });
        if fitted != role {
            group["full_role"] = json!(role);
        }
        by.push(group);
    }
    let mut body = json!({
        "cost": cost.value(),
        "findings": findings,
        "failures": failures,
        "by": by,
        "folded": folded,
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

fn render_public_bounded(
    key: &RecordKey,
    root: &TargetRoot,
    rows: &[DoneRow],
    max_bytes: usize,
) -> Result<Value, String> {
    let (cost, findings, failures) = root.totals()?;
    let body = render_public(key, cost, findings, failures, &root.folded, rows)?;
    if json_len(&body) <= max_bytes {
        return Ok(body);
    }
    let mut newest: Vec<DoneRow> = rows.to_vec();
    newest.sort_by(|a, b| {
        (Reverse(&a.done_at), Reverse(&a.task), &a.role, a.class).cmp(&(
            Reverse(&b.done_at),
            Reverse(&b.task),
            &b.role,
            b.class,
        ))
    });
    let mut lo = 0usize;
    let mut hi = newest.len();
    while lo < hi {
        let mid = lo + (hi - lo).div_ceil(2);
        let candidate = render_public(key, cost, findings, failures, &root.folded, &newest[..mid])?;
        if json_len(&candidate) <= max_bytes {
            lo = mid;
        } else {
            hi = mid - 1;
        }
    }
    tracing::warn!(
        kept = lo,
        total = newest.len(),
        "trimming older completed tasks from usage record to stay within KV size limit"
    );
    render_public(key, cost, findings, failures, &root.folded, &newest[..lo])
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
        if put_rev(hub, &name, doc.as_ref(), json!(rec))
            .await?
            .is_some()
        {
            return Ok(rec);
        }
    }
}

enum ShardPayload<'a> {
    Task(Option<&'a TaskContribution>),
    Control(Option<&'a ControlContribution>),
}

struct LeafSync {
    leaf_id: String,
    rev: u64,
    leaf: TargetLeaf,
    summary: TreeSummary,
}

struct BranchSync {
    branch_id: String,
    rev: u64,
    branch: TargetBranch,
    summary: TreeSummary,
}

async fn sync_leaf(
    hub: &dyn Hub,
    key: &RecordKey,
    leaf_id: &str,
    source_key: &str,
    source_rev: u64,
    payload: ShardPayload<'_>,
) -> Result<Result<LeafSync, String>> {
    let name = key.leaf_doc_name(leaf_id)?;
    loop {
        let held = load_leaf(hub, &name).await?;
        let base = held.rev();
        let LoadedLeaf {
            doc,
            mut leaf,
            pages: held_pages,
        } = held;
        // One that overflowed before leaves were marked shows it by its pages.
        leaf.paged |= !held_pages.is_empty();
        let held_rev = match &payload {
            ShardPayload::Task(_) => leaf.tasks.get(source_key).map(|held| held.rev),
            ShardPayload::Control(_) => leaf.control.get(source_key).map(|held| held.rev),
        };
        if held_rev.is_some_and(|rev| rev >= source_rev) {
            // Also a replay after a stop between the publication and its cleanup.
            if leaf.paged {
                reclaim_pages(hub, &name, base, &held_pages).await;
            }
            let summary = match leaf.summary(base) {
                Ok(s) => s,
                Err(why) => return Ok(Err(why)),
            };
            return Ok(Ok(LeafSync {
                leaf_id: leaf_id.to_owned(),
                rev: base,
                leaf,
                summary,
            }));
        }
        // Always write tombstones (`value: None`) even when `doc.is_none()` so a delayed
        // publisher with an older `source_rev` cannot create a stale entry later.
        match &payload {
            ShardPayload::Task(val) => {
                leaf.tasks.insert(
                    source_key.to_owned(),
                    ShardEntry {
                        rev: source_rev,
                        value: val.cloned(),
                    },
                );
            }
            ShardPayload::Control(val) => {
                leaf.control.insert(
                    source_key.to_owned(),
                    ShardEntry {
                        rev: source_rev,
                        value: val.cloned(),
                    },
                );
            }
        }
        let serialized = serde_json::to_string(&leaf)?;
        if serialized.len() > MAX_INLINE_LEAF_BYTES && !leaf.paged {
            // Mark the leaf as it is held, and only then write pages: where this stops
            // before their pointer, the next update of the leaf finds them.
            let mut marked = match &doc {
                Some(held) => held.value.clone(),
                None => json!({}),
            };
            marked["paged"] = json!(true);
            put_rev(hub, &name, doc.as_ref(), marked).await?;
            continue;
        }
        let (value, pages) = encode_leaf(hub, &name, base, &serialized).await?;
        if let Some(rev) = put_rev(hub, &name, doc.as_ref(), value).await? {
            if leaf.paged {
                reclaim_pages(hub, &name, rev, &pages).await;
            }
            let summary = match leaf.summary(rev) {
                Ok(s) => s,
                Err(why) => return Ok(Err(why)),
            };
            return Ok(Ok(LeafSync {
                leaf_id: leaf_id.to_owned(),
                rev,
                leaf,
                summary,
            }));
        }
    }
}

async fn sync_branch(
    hub: &dyn Hub,
    key: &RecordKey,
    branch_id: &str,
    leaf_sub: &str,
    leaf_summary: &TreeSummary,
) -> Result<Result<BranchSync, String>> {
    let name = key.branch_doc_name(branch_id)?;
    loop {
        let (doc, mut branch) = load::<TargetBranch>(hub, &name).await?;
        let stale = branch
            .leaves
            .get(leaf_sub)
            .is_some_and(|held| held.rev > leaf_summary.rev);
        if stale {
            let rev = doc.as_ref().map_or(0, |d| d.revision.0);
            let summary = match branch.summary(rev) {
                Ok(s) => s,
                Err(why) => return Ok(Err(why)),
            };
            return Ok(Ok(BranchSync {
                branch_id: branch_id.to_owned(),
                rev,
                branch,
                summary,
            }));
        }
        if leaf_summary.rev > 0 {
            branch
                .leaves
                .insert(leaf_sub.to_owned(), leaf_summary.clone());
        }
        if let Some(rev) = put_rev(hub, &name, doc.as_ref(), json!(branch)).await? {
            let summary = match branch.summary(rev) {
                Ok(s) => s,
                Err(why) => return Ok(Err(why)),
            };
            return Ok(Ok(BranchSync {
                branch_id: branch_id.to_owned(),
                rev,
                branch,
                summary,
            }));
        }
    }
}

enum CollectRows {
    Ready(Vec<DoneRow>),
    HealBranch {
        branch_id: String,
        summary: TreeSummary,
    },
    HealLeaf {
        branch_id: String,
        leaf_sub: String,
        summary: TreeSummary,
    },
    Retry,
}

#[derive(Debug, PartialEq, Eq)]
enum Frontier {
    Branch {
        newest: Option<String>,
        branch_id: String,
        rev: u64,
    },
    Leaf {
        newest: Option<String>,
        branch_id: String,
        leaf_sub: String,
        rev: u64,
    },
}

impl Frontier {
    fn sort_key(&self) -> (Option<&str>, u8, &str, &str, u64) {
        match self {
            Self::Leaf {
                newest,
                branch_id,
                leaf_sub,
                rev,
            } => (
                newest.as_deref(),
                1,
                branch_id.as_str(),
                leaf_sub.as_str(),
                *rev,
            ),
            Self::Branch {
                newest,
                branch_id,
                rev,
            } => (newest.as_deref(), 0, branch_id.as_str(), "", *rev),
        }
    }

    fn newest(&self) -> Option<&str> {
        match self {
            Self::Branch { newest, .. } | Self::Leaf { newest, .. } => newest.as_deref(),
        }
    }
}

impl Ord for Frontier {
    fn cmp(&self, other: &Self) -> Ordering {
        self.sort_key().cmp(&other.sort_key())
    }
}

impl PartialOrd for Frontier {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

/// Only immutable snapshots enter the cache. The root selects a branch revision
/// and that branch selects each leaf revision, just as on a cold read.
#[derive(Serialize)]
enum Snapshot {
    Branch(TargetBranch),
    Rows(Vec<DoneRow>),
}

#[derive(Default)]
pub(crate) struct DoneCache {
    limit: usize,
    bytes: usize,
    bucket: Option<hgl_ai_kit::Time>,
    entries: BTreeMap<String, (u64, usize, Snapshot)>,
}

impl DoneCache {
    pub(crate) fn new(limit: usize) -> Self {
        Self {
            limit,
            ..Self::default()
        }
    }

    fn get(&self, name: &str, rev: u64) -> Option<&Snapshot> {
        let (held, _, value) = self.entries.get(name)?;
        (*held == rev).then_some(value)
    }

    fn insert(&mut self, name: String, rev: u64, value: Snapshot) -> Result<()> {
        if self.limit == 0 {
            return Ok(());
        }
        if let Some((_, size, _)) = self.entries.remove(&name) {
            self.bytes -= size;
        }
        let size = name.len() + serde_json::to_vec(&value)?.len();
        if size > self.limit {
            return Ok(());
        }
        while size > self.limit - self.bytes {
            let (_, (_, removed, _)) = self.entries.pop_first().expect("nonempty cache");
            self.bytes -= removed;
        }
        self.entries.insert(name, (rev, size, value));
        self.bytes += size;
        Ok(())
    }
}

async fn collect_done_rows(
    cache: &mut DoneCache,
    hub: &dyn Hub,
    key: &RecordKey,
    root: &TargetRoot,
    own_branch: &BranchSync,
    own_leaf: &LeafSync,
) -> Result<Result<CollectRows, String>> {
    let mut heap = BinaryHeap::new();
    for (branch_id, summary) in &root.branches {
        if summary.done_count > 0 {
            heap.push(Frontier::Branch {
                newest: summary.newest_done_at.clone(),
                branch_id: branch_id.clone(),
                rev: summary.rev,
            });
        }
    }
    // Lower bound: a `DoneRow` serializes to >120 bytes; once enough newest rows exceed
    // `MAX_PUBLIC_BYTES`, older branches/leaves whose `newest_done_at` falls behind cannot enter.
    let enough_rows = MAX_PUBLIC_BYTES / 120;
    if !heap.is_empty() && cache.limit != 0 {
        let bucket = hub.stream_state(&key.root_doc_name()?).await?.created;
        if cache.bucket != Some(bucket) {
            *cache = DoneCache::new(cache.limit);
            cache.bucket = Some(bucket);
        }
    }
    let mut rows = Vec::new();
    let mut cutoff: Option<String> = None;

    while let Some(item) = heap.pop() {
        if let (Some(bound), Some(newest)) = (&cutoff, item.newest())
            && newest < bound.as_str()
        {
            break;
        }
        match item {
            Frontier::Branch { branch_id, rev, .. } => {
                let name = key.branch_doc_name(&branch_id)?;
                let branch_ref: Cow<'_, TargetBranch> =
                    if branch_id == own_branch.branch_id && own_branch.rev == rev {
                        Cow::Borrowed(&own_branch.branch)
                    } else if let Some(Snapshot::Branch(branch)) = cache.get(&name, rev) {
                        Cow::Borrowed(branch)
                    } else {
                        let (bdoc, branch) = load::<TargetBranch>(hub, &name).await?;
                        let live_rev = bdoc.as_ref().map_or(0, |d| d.revision.0);
                        if live_rev > rev {
                            let fresh = match branch.summary(live_rev) {
                                Ok(s) => s,
                                Err(why) => return Ok(Err(why)),
                            };
                            return Ok(Ok(CollectRows::HealBranch {
                                branch_id,
                                summary: fresh,
                            }));
                        }
                        if live_rev < rev {
                            return Ok(Ok(CollectRows::Retry));
                        }
                        cache.insert(name, rev, Snapshot::Branch(branch.clone()))?;
                        Cow::Owned(branch)
                    };
                for (leaf_sub, lsum) in &branch_ref.leaves {
                    if lsum.done_count > 0 {
                        heap.push(Frontier::Leaf {
                            newest: lsum.newest_done_at.clone(),
                            branch_id: branch_id.clone(),
                            leaf_sub: leaf_sub.clone(),
                            rev: lsum.rev,
                        });
                    }
                }
            }
            Frontier::Leaf {
                branch_id,
                leaf_sub,
                rev,
                ..
            } => {
                let leaf_id = format!("{branch_id}{leaf_sub}");
                let name = key.leaf_doc_name(&leaf_id)?;
                if leaf_id == own_leaf.leaf_id && own_leaf.rev == rev {
                    own_leaf.leaf.done_rows(&mut rows);
                } else if let Some(Snapshot::Rows(done)) = cache.get(&name, rev) {
                    rows.extend_from_slice(done);
                } else {
                    let held = load_leaf(hub, &name).await?;
                    let live_rev = held.rev();
                    let leaf = held.leaf;
                    if live_rev > rev {
                        let fresh = match leaf.summary(live_rev) {
                            Ok(s) => s,
                            Err(why) => return Ok(Err(why)),
                        };
                        return Ok(Ok(CollectRows::HealLeaf {
                            branch_id,
                            leaf_sub,
                            summary: fresh,
                        }));
                    }
                    if live_rev < rev {
                        return Ok(Ok(CollectRows::Retry));
                    }
                    let mut done = Vec::new();
                    leaf.done_rows(&mut done);
                    rows.extend_from_slice(&done);
                    cache.insert(name, rev, Snapshot::Rows(done))?;
                }
                if rows.len() >= enough_rows {
                    rows.sort_by(|a, b| Reverse(&a.done_at).cmp(&Reverse(&b.done_at)));
                    cutoff = rows.get(enough_rows - 1).map(|r| r.done_at.clone());
                }
            }
        }
    }
    Ok(Ok(CollectRows::Ready(rows)))
}

async fn sync_root(
    cache: &mut DoneCache,
    hub: &dyn Hub,
    key: &RecordKey,
    own_branch: &BranchSync,
    own_leaf: &LeafSync,
) -> Result<Result<(), String>> {
    let root_name = key.root_doc_name()?;
    let public_name = key.public_doc_name()?;
    let mut healed_branches: BTreeMap<String, TreeSummary> = BTreeMap::new();
    loop {
        let (root_doc, mut root) = load::<TargetRoot>(hub, &root_name).await?;
        let pub_doc = hub.doc_get(&public_name).await?;
        root.apply_branch(&own_branch.branch_id, &own_branch.summary);
        for (bid, sum) in &healed_branches {
            root.apply_branch(bid, sum);
        }
        root.recompute_folded();
        if !root.folded.is_set() {
            // Keep the private revision fence even when no public record belongs here.
            if let Some(rev) = put_rev(hub, &root_name, root_doc.as_ref(), json!(root)).await? {
                if let Some(doc) = pub_doc {
                    match hub.doc_delete(&public_name, doc.revision).await {
                        Ok(()) => {}
                        Err(HubError::Conflict { .. }) => continue,
                        Err(err) => return Err(err.into()),
                    }
                }
                if hub
                    .doc_get(&root_name)
                    .await?
                    .is_some_and(|doc| doc.revision.0 == rev)
                {
                    return Ok(Ok(()));
                }
            }
            continue;
        }
        let rows = match collect_done_rows(cache, hub, key, &root, own_branch, own_leaf).await? {
            Ok(CollectRows::Ready(rows)) => rows,
            Ok(CollectRows::HealBranch { branch_id, summary }) => {
                healed_branches.insert(branch_id, summary);
                continue;
            }
            Ok(CollectRows::HealLeaf {
                branch_id,
                leaf_sub,
                summary,
            }) => {
                match sync_branch(hub, key, &branch_id, &leaf_sub, &summary).await? {
                    Ok(bs) => {
                        healed_branches.insert(branch_id, bs.summary);
                    }
                    Err(why) => return Ok(Err(why)),
                }
                continue;
            }
            Ok(CollectRows::Retry) => continue,
            Err(why) => return Ok(Err(why)),
        };
        let body = match render_public_bounded(key, &root, &rows, MAX_PUBLIC_BYTES) {
            Ok(body) => body,
            Err(why) => return Ok(Err(why)),
        };
        if let Some(rev) = put_rev(hub, &root_name, root_doc.as_ref(), json!(root)).await?
            && put_rev(hub, &public_name, pub_doc.as_ref(), body)
                .await?
                .is_some()
            && hub
                .doc_get(&root_name)
                .await?
                .is_some_and(|doc| doc.revision.0 == rev)
        {
            return Ok(Ok(()));
        }
    }
}

async fn sync_target(
    cache: &mut DoneCache,
    hub: &dyn Hub,
    key: &RecordKey,
    loc: &LeafLoc,
    source_key: &str,
    source_rev: u64,
    payload: ShardPayload<'_>,
) -> Result<Result<(), String>> {
    let own_leaf = match sync_leaf(hub, key, &loc.leaf, source_key, source_rev, payload).await? {
        Ok(ls) => ls,
        Err(why) => return Ok(Err(why)),
    };
    let own_branch = match sync_branch(hub, key, &loc.branch, &loc.sub, &own_leaf.summary).await? {
        Ok(bs) => bs,
        Err(why) => return Ok(Err(why)),
    };
    sync_root(cache, hub, key, &own_branch, &own_leaf).await
}

async fn apply_task_update(
    cache: &mut DoneCache,
    hub: &dyn Hub,
    task: &Task,
    mut mutate: impl FnMut(&mut TaskRecord) -> Result<(), String>,
) -> Result<Result<(), String>> {
    let name = task_record_name(task)?;
    let (source_rev, targets, contribs) = loop {
        let (doc, mut rec) = load::<TaskRecord>(hub, &name).await?;
        if let Err(why) = mutate(&mut rec) {
            return Ok(Err(why));
        }
        let contribs = match rec.contributions(task) {
            Ok(c) => c,
            Err(why) => return Ok(Err(why)),
        };
        let mut targets = rec.published.clone();
        for key in contribs.keys() {
            targets.insert(key.clone());
        }
        rec.published = targets.clone();
        if let Some(rev) = put_rev(hub, &name, doc.as_ref(), json!(rec)).await? {
            break (rev, targets, contribs);
        }
    };
    let task_key = task_map_key(task);
    let loc = leaf_loc("t", &task_key);
    for key in targets {
        let val = contribs.get(&key);
        if let Err(why) = sync_target(
            cache,
            hub,
            &key,
            &loc,
            &task_key,
            source_rev,
            ShardPayload::Task(val),
        )
        .await?
        {
            return Ok(Err(why));
        }
    }
    Ok(Ok(()))
}

async fn apply_control_update(
    cache: &mut DoneCache,
    hub: &dyn Hub,
    seat: &str,
    day: &str,
    mut mutate: impl FnMut(&mut ControlRecord),
) -> Result<Result<(), String>> {
    let name = control_record_name(seat, day)?;
    let (source_rev, targets, contribs) = loop {
        let (doc, mut rec) = load::<ControlRecord>(hub, &name).await?;
        mutate(&mut rec);
        let contribs = match rec.contributions() {
            Ok(c) => c,
            Err(why) => return Ok(Err(why)),
        };
        let mut targets = rec.published.clone();
        for key in contribs.keys() {
            targets.insert(key.clone());
        }
        rec.published = targets.clone();
        if let Some(rev) = put_rev(hub, &name, doc.as_ref(), json!(rec)).await? {
            break (rev, targets, contribs);
        }
    };
    let control_key = format!("{seat}.{day}");
    let loc = leaf_loc("c", &control_key);
    for key in targets {
        let val = contribs.get(&key);
        if let Err(why) = sync_target(
            cache,
            hub,
            &key,
            &loc,
            &control_key,
            source_rev,
            ShardPayload::Control(val),
        )
        .await?
        {
            return Ok(Err(why));
        }
    }
    Ok(Ok(()))
}

/// Fold `event` into private state and update every affected `doc.usage.model.*` and
/// `doc.usage.host.*`. The inner `Err` refuses the event.
pub async fn count(hub: &dyn Hub, event: &Event) -> Result<Result<(), String>> {
    count_cached(&mut DoneCache::default(), hub, event).await
}

pub(crate) async fn count_cached(
    cache: &mut DoneCache,
    hub: &dyn Hub,
    event: &Event,
) -> Result<Result<(), String>> {
    match event {
        Event::Bound(bound) => {
            apply_task_update(cache, hub, &bound.task, |rec| rec.apply_bound(bound)).await
        }
        Event::TaskRun(run) => {
            apply_task_update(cache, hub, &run.task, |rec| {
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
            apply_control_update(cache, hub, seat, day, |rec| {
                rec.apply_run(host, turn.as_deref(), *tokens, folded);
            })
            .await
        }
        Event::TaskTurn(turn) => {
            let link_head = turn
                .end_head
                .as_deref()
                .filter(|eh| {
                    turn.can_write
                        && (turn.round_end_done || turn.start_head.as_deref() != Some(*eh))
                })
                .map(str::to_owned);
            let mut absorbed: Vec<(String, HeadRecord)> = Vec::new();
            if let Some(head) = link_head {
                let hrec = update_head(hub, &turn.task.repo, &head, |h| {
                    h.task.get_or_insert_with(|| turn.task.clone());
                })
                .await?;
                let aliases: Vec<String> = hrec.aliases.iter().cloned().collect();
                absorbed.push((head.clone(), hrec));
                // Resolve reverse links (`merge_commit` / `resulting_main`) parked by a landing
                // without `about.issue`, and absorb any escaped/receipt events on them.
                for alias in aliases {
                    let arec = update_head(hub, &turn.task.repo, &alias, |h| {
                        h.task.get_or_insert_with(|| turn.task.clone());
                        h.linked_head.get_or_insert_with(|| head.clone());
                    })
                    .await?;
                    absorbed.push((head.clone(), arec));
                }
            }
            apply_task_update(cache, hub, &turn.task, |rec| {
                rec.apply_turn(turn);
                for (effective_head, h) in &absorbed {
                    rec.absorb_head(h, effective_head);
                }
                Ok(())
            })
            .await
        }
        Event::ControlTurn(turn) => {
            apply_control_update(cache, hub, &turn.seat, &turn.day, |rec| {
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
                    reviewer_host: receipt.reviewer_host.clone(),
                    reviewer_account: receipt.reviewer_account.clone(),
                    reviewer_model: receipt.reviewer_model.clone(),
                    findings: item.findings,
                };
                if let Some(task) = &item.task {
                    let res = apply_task_update(cache, hub, task, |rec| {
                        rec.receipts
                            .entry(item.key.clone())
                            .or_insert_with(|| entry.clone());
                        Ok(())
                    })
                    .await?;
                    if let Err(why) = res {
                        return Ok(Err(why));
                    }
                } else {
                    let head_rec = update_head(hub, &receipt.repo, &item.head, |h| {
                        h.receipts
                            .entry(item.key.clone())
                            .or_insert_with(|| entry.clone());
                    })
                    .await?;
                    let (resolved_task, effective_head) =
                        resolve_head_target(hub, &receipt.repo, &item.head, &head_rec).await?;
                    if let Some(task) = resolved_task {
                        let res = apply_task_update(cache, hub, &task, |rec| {
                            rec.receipts.entry(item.key.clone()).or_insert_with(|| {
                                let mut resolved = entry.clone();
                                resolved.head = effective_head.clone();
                                resolved
                            });
                            Ok(())
                        })
                        .await?;
                        if let Err(why) = res {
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
            let (resolved_task, effective_head) =
                resolve_head_target(hub, repo, head, &head_rec).await?;
            if let Some(task) = resolved_task {
                return apply_task_update(cache, hub, &task, |rec| {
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
            apply_task_update(cache, hub, task, |rec| {
                rec.apply_class(*class, folded);
                Ok(())
            })
            .await
        }
        Event::IssueClosed { task, mark } => {
            apply_task_update(cache, hub, task, |rec| {
                rec.apply_closed(mark);
                Ok(())
            })
            .await
        }
        Event::IssueOpened { task, folded } => {
            apply_task_update(cache, hub, task, |rec| {
                rec.apply_opened(folded);
                Ok(())
            })
            .await
        }
        Event::Landed(landed) => {
            let mut commits = BTreeSet::new();
            if landed.merge_commit != landed.head {
                commits.insert(landed.merge_commit.clone());
            }
            if landed.resulting_main != landed.head {
                commits.insert(landed.resulting_main.clone());
            }
            let pr_head_rec = update_head(hub, &landed.repo, &landed.head, |h| {
                if let Some(t) = &landed.task {
                    h.task = Some(t.clone());
                }
                for commit in &commits {
                    h.aliases.insert(commit.clone());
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
            if let Some(task) = resolved_task {
                return apply_task_update(cache, hub, &task, |rec| {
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

/// Follow `linked_head` when an alias head's own `task` is not populated yet, backfilling it
/// if the linked PR head already knows its task.
async fn resolve_head_target(
    hub: &dyn Hub,
    repo: &str,
    head: &str,
    head_rec: &HeadRecord,
) -> Result<(Option<Task>, String)> {
    let effective = head_rec.linked_head.as_deref().unwrap_or(head).to_owned();
    if let Some(task) = &head_rec.task {
        return Ok((Some(task.clone()), effective));
    }
    if let Some(linked) = &head_rec.linked_head {
        let (_, linked_rec) = load::<HeadRecord>(hub, &head_record_name(repo, linked)?).await?;
        if let Some(task) = linked_rec.task {
            let _ = update_head(hub, repo, head, |h| {
                h.task.get_or_insert_with(|| task.clone());
            })
            .await?;
            return Ok((Some(task), effective));
        }
    }
    Ok((None, effective))
}

/// Once: count the events that the hub still holds from before usage folded `doc.usage.model.*`
/// and `doc.usage.host.*`. The marker is written last so a restart finishes what was left.
pub async fn count_history(hub: &dyn Hub) -> Result<()> {
    crate::store::count_history(
        hub,
        HISTORY,
        &[SEAT, RUN, TURN, RECEIPT, ESCAPED, ISSUE, LANDED],
        read,
        |change| async move { count(hub, &change).await },
    )
    .await
}

#[cfg(test)]
mod tests {
    use super::*;
    use hgl_ai_kit::hub::memory::MemoryHub;

    #[test]
    fn cache_budget_and_revision_limit_reuse() {
        let rows = || Snapshot::Rows(vec![sample_done_row(1, 1)]);
        let size = "leaf".len() + serde_json::to_vec(&rows()).unwrap().len();
        let mut cache = DoneCache::new(size);
        cache.insert("leaf".into(), 1, rows()).unwrap();
        assert!(cache.get("leaf", 1).is_some());
        assert!(cache.get("leaf", 2).is_none());
        cache.insert("next".into(), 2, rows()).unwrap();
        assert!(cache.get("leaf", 1).is_none());
        assert_eq!(cache.bytes, size);
        cache
            .insert(
                "next".into(),
                3,
                Snapshot::Rows(vec![sample_done_row(1, 1), sample_done_row(2, 1)]),
            )
            .unwrap();
        assert_eq!(cache.bytes, 0);
        assert!(cache.entries.is_empty());
    }

    #[test]
    fn shortening_respects_role_and_encoded_model_limits() {
        let role = "r".repeat(32);
        assert_eq!(fit_role(&role), role);
        let long_role = format!("{role}x");
        let fitted_role = fit_role(&long_role);
        assert_eq!(fitted_role.len(), 32);
        assert_eq!(fit_role(&long_role), fitted_role);
        assert_ne!(fit_role(&fitted_role), fitted_role);

        let model = ".".repeat(100);
        assert_eq!(key_token(&model).unwrap().len(), 300);
        assert_eq!(fit_model(&model).as_deref(), Some(model.as_str()));
        let long_model = format!("{model}x");
        let fitted_model = fit_model(&long_model).unwrap();
        assert!(key_token(&fitted_model).unwrap().len() <= 300);
        assert_eq!(
            fit_model(&long_model).as_deref(),
            Some(fitted_model.as_str())
        );
        assert_ne!(fit_model(&fitted_model).unwrap(), fitted_model);
    }

    #[tokio::test]
    async fn oversized_leaf_round_trips_and_keeps_its_revision_fence() {
        let (bus, _) = MemoryHub::scripted();
        let hub = bus.connect("usage");
        let key = host_a();
        let name = key.leaf_doc_name("abcd").unwrap();
        let contribution = large_contribution("done");
        assert!(serde_json::to_vec(&contribution).unwrap().len() > 1_114_112);
        let written = sync_leaf(
            &hub,
            &key,
            "abcd",
            "demo#1",
            2,
            ShardPayload::Task(Some(&contribution)),
        )
        .await
        .unwrap()
        .unwrap();
        assert!(hub.doc_get(&name).await.unwrap().unwrap().value["first_page"].is_string());
        let replay = sync_leaf(&hub, &key, "abcd", "demo#1", 1, ShardPayload::Task(None))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(written.rev, replay.rev);
        assert_eq!(
            replay.leaf.tasks["demo#1"].value.as_ref(),
            Some(&contribution)
        );
        assert_eq!(replay.summary.done_count, 8_000);
    }

    /// A contribution that alone overflows a leaf. `id` is the last text of its entry.
    fn large_contribution(id: &str) -> TaskContribution {
        TaskContribution {
            cost: FigureSum {
                input_tokens: 3,
                output_tokens: 1,
            },
            done_rows: (1..=8_000).map(|issue| sample_done_row(issue, 1)).collect(),
            folded: Folded {
                place: 10,
                id: id.into(),
            },
            ..TaskContribution::default()
        }
    }

    fn small_contribution(input_tokens: u64) -> TaskContribution {
        TaskContribution {
            cost: FigureSum {
                input_tokens,
                output_tokens: 0,
            },
            has_runs: true,
            folded: Folded {
                place: 5,
                id: "small".into(),
            },
            ..TaskContribution::default()
        }
    }

    fn host_a() -> RecordKey {
        RecordKey::Host {
            host: "host-a".into(),
        }
    }

    async fn put_task(
        hub: &dyn Hub,
        source_key: &str,
        source_rev: u64,
        contribution: &TaskContribution,
    ) -> Result<LeafSync> {
        let payload = ShardPayload::Task(Some(contribution));
        let synced = sync_leaf(hub, &host_a(), "abcd", source_key, source_rev, payload).await?;
        Ok(synced.unwrap())
    }

    /// The ids of every overflow page on the hub.
    async fn stored_pages(hub: &dyn Hub) -> BTreeSet<String> {
        let names = hub.doc_keys(LEAF_PAGE_PREFIX).await.unwrap();
        names
            .iter()
            .map(|name| name.strip_prefix(LEAF_PAGE_PREFIX).unwrap().to_owned())
            .collect()
    }

    #[tokio::test]
    async fn repeated_tail_updates_keep_one_snapshot_and_a_reader_of_the_old_one_goes_on() {
        let (bus, _) = MemoryHub::scripted();
        let hub = bus.connect("usage");
        let name = host_a().leaf_doc_name("abcd").unwrap();
        put_task(&hub, "demo#2", 1, &large_contribution("done-1"))
            .await
            .unwrap();
        let first = load_leaf(&hub, &name).await.unwrap();
        assert!(first.pages.len() >= 3);
        assert_eq!(stored_pages(&hub).await, first.pages);

        // The reader has the old pointer and its first page when the rest is deleted.
        let pointer = first.doc.unwrap().value;
        let head = leaf_page_name(pointer["first_page"].as_str().unwrap());
        let gate = bus.gate(&format!("get:{head}"));
        let mut reader = std::pin::pin!(load_leaf(&hub, &name));
        assert!(futures::poll!(&mut reader).is_pending());
        gate.reached().await;

        for rev in 2..=5 {
            let last = large_contribution(&format!("done-{rev}"));
            put_task(&hub, "demo#2", rev, &last).await.unwrap();
            let live = load_leaf(&hub, &name).await.unwrap();
            assert_eq!(live.leaf.tasks["demo#2"].value.as_ref(), Some(&last));
            assert_eq!(live.pages.len(), first.pages.len());
            assert_eq!(stored_pages(&hub).await, live.pages);
        }

        gate.open();
        let read = reader.await.unwrap();
        assert_eq!(read.leaf.tasks["demo#2"].rev, 5);
        assert_eq!(read.pages, stored_pages(&hub).await);

        // The leaf fits its document again: no page is left.
        put_task(&hub, "demo#2", 6, &small_contribution(7))
            .await
            .unwrap();
        assert!(stored_pages(&hub).await.is_empty());
    }

    #[tokio::test]
    async fn a_page_missing_from_the_live_snapshot_is_an_error() {
        let (bus, _) = MemoryHub::scripted();
        let hub = bus.connect("usage");
        let name = host_a().leaf_doc_name("abcd").unwrap();
        put_task(&hub, "demo#2", 1, &large_contribution("done"))
            .await
            .unwrap();
        let page = leaf_page_name(stored_pages(&hub).await.first().unwrap());
        let held = hub.doc_get(&page).await.unwrap().unwrap();
        hub.doc_delete(&page, held.revision).await.unwrap();
        let Err(err) = load_leaf(&hub, &name).await else {
            panic!("the snapshot is not whole");
        };
        assert!(err.to_string().contains("missing leaf page"), "{err:#}");
    }

    /// Two writers over one revision have the same tail pages. The loser's own pages go,
    /// whether its retry publishes or finds a newer figure, and the winner's stay whole.
    #[tokio::test]
    async fn a_lost_race_leaves_no_page_and_keeps_the_tail_that_both_snapshots_share() {
        let (bus, _) = MemoryHub::scripted();
        let hub = bus.connect("usage");
        let name = host_a().leaf_doc_name("abcd").unwrap();
        let large = large_contribution("done");
        put_task(&hub, "demo#2", 1, &large).await.unwrap();

        // The loser's figure is of another task (it publishes on its retry), then of the
        // winner's task but older (it does not).
        for (loser_key, winner_rev, is_published) in [("demo#0", 1, true), ("demo#1", 3, false)] {
            let before = load_leaf(&hub, &name).await.unwrap().pages;
            let theirs = small_contribution(100 + winner_rev);
            let ours = small_contribution(50);
            let gate = bus.gate(&format!("put:{name}"));
            let mut loser = std::pin::pin!(put_task(&hub, loser_key, 2, &ours));
            assert!(futures::poll!(&mut loser).is_pending());
            gate.reached().await;
            let made: BTreeSet<String> = &stored_pages(&hub).await - &before;

            put_task(&hub, "demo#1", winner_rev, &theirs).await.unwrap();
            let won = load_leaf(&hub, &name).await.unwrap();
            let shared: BTreeSet<String> = &won.pages & &made;
            assert!(!shared.is_empty() && shared.len() < made.len());

            gate.open();
            let lost = loser.await.unwrap();
            let live = load_leaf(&hub, &name).await.unwrap();
            assert_eq!(live.rev() > won.rev(), is_published);
            assert_eq!(live.pages == won.pages, !is_published);
            assert_eq!(lost.rev, live.rev());
            assert_eq!(stored_pages(&hub).await, live.pages);
            assert_eq!(live.leaf.tasks["demo#1"].value.as_ref(), Some(&theirs));
            assert_eq!(live.leaf.tasks["demo#2"].value.as_ref(), Some(&large));
        }
        // demo#0 has 50, demo#1 has 103 and demo#2 has 3.
        let live = load_leaf(&hub, &name).await.unwrap();
        assert_eq!(live.leaf.summary(1).unwrap().cost.input_tokens, 156);
    }

    #[tokio::test]
    async fn an_interrupted_publication_or_cleanup_is_made_good_by_the_replay() {
        let (bus, _) = MemoryHub::scripted();
        let hub = bus.connect("usage");
        let name = host_a().leaf_doc_name("abcd").unwrap();
        put_task(&hub, "demo#2", 1, &large_contribution("done-1"))
            .await
            .unwrap();
        let first = load_leaf(&hub, &name).await.unwrap().pages;

        // Each try stops before the pointer: the old snapshot stays whole, and trying
        // again makes no further page.
        let second = large_contribution("done-2");
        for _ in 0..3 {
            bus.cut(&name, 0);
            assert!(put_task(&hub, "demo#2", 2, &second).await.is_err());
            assert_eq!(load_leaf(&hub, &name).await.unwrap().pages, first);
            assert_eq!(stored_pages(&hub).await.len(), 2 * first.len());
        }

        // The pointer is published and the cleanup fails: the update still counts.
        bus.cut(&leaf_page_name(first.first().unwrap()), 0);
        let written = put_task(&hub, "demo#2", 2, &second).await.unwrap();
        let live = load_leaf(&hub, &name).await.unwrap().pages;
        assert!(stored_pages(&hub).await.len() > live.len());

        let replayed = put_task(&hub, "demo#2", 2, &second).await.unwrap();
        assert_eq!(replayed.rev, written.rev);
        assert_eq!(replayed.summary, written.summary);
        assert_eq!(replayed.leaf.tasks["demo#2"].value.as_ref(), Some(&second));
        assert_eq!(stored_pages(&hub).await, live);
    }

    /// Pages are left while the leaf's document holds the leaf itself: by a failed cleanup
    /// after it shrank, and by a first overflow that stopped before its pointer.
    #[tokio::test]
    async fn pages_left_beside_a_leaf_that_fits_its_document_are_reclaimed() {
        let (bus, _) = MemoryHub::scripted();
        let hub = bus.connect("usage");
        let name = host_a().leaf_doc_name("abcd").unwrap();
        let large = large_contribution("done");
        put_task(&hub, "demo#2", 1, &large).await.unwrap();
        let first = stored_pages(&hub).await;
        bus.cut(&leaf_page_name(first.first().unwrap()), 0);
        let small = small_contribution(7);
        put_task(&hub, "demo#2", 2, &small).await.unwrap();
        assert!(load_leaf(&hub, &name).await.unwrap().pages.is_empty());
        assert_eq!(stored_pages(&hub).await, first);
        put_task(&hub, "demo#2", 2, &small).await.unwrap();
        assert!(stored_pages(&hub).await.is_empty());

        let (bus, _) = MemoryHub::scripted();
        let hub = bus.connect("usage");
        put_task(&hub, "demo#1", 1, &small).await.unwrap();
        // The mark is written, and the pointer is not.
        bus.cut(&name, 1);
        assert!(put_task(&hub, "demo#2", 1, &large).await.is_err());
        assert!(!stored_pages(&hub).await.is_empty());
        let next = small_contribution(9);
        put_task(&hub, "demo#1", 2, &next).await.unwrap();
        assert!(stored_pages(&hub).await.is_empty());
        let live = load_leaf(&hub, &name).await.unwrap().leaf;
        assert_eq!(live.tasks.len(), 1);
        assert_eq!(live.tasks["demo#1"].value.as_ref(), Some(&next));
    }

    #[tokio::test]
    async fn reopen_before_first_binding_leaves_no_record_in_either_delivery_order() {
        let task = Task {
            repo: "demo".into(),
            issue: 1,
        };
        let at = "20261220T100000Z";
        let folded = |place, id: &str| Folded {
            place,
            id: id.into(),
        };
        let events = [
            Event::IssueClass {
                task: task.clone(),
                class: Some(TaskClass::Simple),
                folded: folded(10, "class"),
            },
            Event::IssueClosed {
                task: task.clone(),
                mark: DoneMark {
                    place: 20,
                    id: "close".into(),
                    at: at.into(),
                    head: None,
                },
            },
            Event::IssueOpened {
                task: task.clone(),
                folded: folded(30, "reopen"),
            },
            Event::Bound(Box::new(BoundEvent {
                task,
                role: "impl".into(),
                topic: false,
                control_role: None,
                number: 1,
                target: Target {
                    host: "host-a".into(),
                    account: Some("claude-a".into()),
                    model: Some("model-a".into()),
                },
                at: at.into(),
                folded: folded(40, "bind"),
            })),
        ];
        for order in [[0, 1, 2, 3], [0, 3, 1, 2]] {
            let (bus, _) = MemoryHub::scripted();
            let hub = bus.connect("usage");
            for index in order {
                count(&hub, &events[index]).await.unwrap().unwrap();
            }
            for name in ["doc.usage.host.host-a", "doc.usage.model.claude-a.model-a"] {
                assert!(
                    hub.doc_get(name).await.unwrap().is_none(),
                    "{order:?}: {name}"
                );
            }
        }
    }

    fn sample_done_row(issue: u64, day: u64) -> DoneRow {
        DoneRow {
            role: "impl".into(),
            class: TaskClass::Standard,
            task: Task {
                repo: "demo".into(),
                issue,
            },
            done_at: format!("202612{day:02}T120000Z"),
            time_s: 120,
            cost: FigureSum {
                input_tokens: 1_000,
                output_tokens: 100,
            },
            rounds: 1,
            findings: 0,
        }
    }

    /// Public record rendering trims the oldest completed task rows to stay under `max_bytes`
    /// while preserving all-time `cost`, `findings`, and `failures`.
    #[test]
    fn public_record_trims_oldest_done_rows_within_byte_limit() {
        let key = RecordKey::Host {
            host: "host-a".into(),
        };
        let folded = Folded {
            place: 50,
            id: "land-50".into(),
        };
        let rows: Vec<DoneRow> = (1..=28).map(|n| sample_done_row(n, n)).collect();
        let mut root = TargetRoot {
            folded: folded.clone(),
            ..TargetRoot::default()
        };
        root.branches.insert(
            "00".into(),
            TreeSummary {
                rev: 1,
                cost: FigureSum {
                    input_tokens: 28_000,
                    output_tokens: 2_800,
                },
                findings: 7,
                failures: 2,
                done_count: 28,
                newest_done_at: Some("20261228T120000Z".into()),
                folded,
            },
        );

        let full = render_public_bounded(&key, &root, &rows, MAX_PUBLIC_BYTES).unwrap();
        assert_eq!(full["by"][0]["tasks"].as_array().unwrap().len(), 28);

        let limit = 1_200;
        let trimmed = render_public_bounded(&key, &root, &rows, limit).unwrap();
        assert!(json_len(&trimmed) <= limit);
        assert!(schema::accepts("doc.usage.host.v1", &trimmed));
        assert_eq!(
            trimmed["cost"],
            json!({"input_tokens": 28_000, "output_tokens": 2_800})
        );
        assert_eq!(trimmed["findings"], 7);
        assert_eq!(trimmed["failures"], 2);
        let kept = trimmed["by"][0]["tasks"].as_array().unwrap();
        assert!(!kept.is_empty() && kept.len() < 28);
        assert!(kept.iter().any(|t| t["done_at"] == "20261228T120000Z"));
        assert!(!kept.iter().any(|t| t["done_at"] == "20261201T120000Z"));
    }

    /// Finding 1: root and branch maps are bounded to at most 256 slots (`00`..`ff`), and
    /// same-month control days distribute across leaves instead of piling into one month doc.
    #[tokio::test]
    async fn radix_tree_bounds_fanout_and_shards_control_days() {
        let (bus, _) = MemoryHub::scripted();
        let hub = bus.connect("usage");
        let key = RecordKey::Host {
            host: "host-a".into(),
        };
        let mut control_leaves = BTreeSet::new();
        for i in 1..=30u64 {
            let ck = format!("seat-{i}.20261220");
            let loc = leaf_loc("c", &ck);
            control_leaves.insert(loc.leaf.clone());
            let contrib = ControlContribution {
                cost: FigureSum {
                    input_tokens: 100,
                    output_tokens: 10,
                },
                failures: 0,
                has_runs: true,
                folded: Folded {
                    place: i,
                    id: format!("cr-{i}"),
                },
            };
            sync_target(
                &mut DoneCache::default(),
                &hub,
                &key,
                &loc,
                &ck,
                1,
                ShardPayload::Control(Some(&contrib)),
            )
            .await
            .unwrap()
            .unwrap();
        }
        assert!(control_leaves.len() > 1, "control days must shard");
        let (_, root) = load::<TargetRoot>(&hub, &key.root_doc_name().unwrap())
            .await
            .unwrap();
        assert!(root.branches.len() <= 256);
        let pub_doc = hub.doc_get("doc.usage.host.host-a").await.unwrap().unwrap();
        assert_eq!(
            pub_doc.value["cost"],
            json!({"input_tokens": 3_000, "output_tokens": 300})
        );
    }

    /// Finding 9: a removal tombstone written at a newer `source_rev` on an absent leaf fences
    /// a delayed publisher carrying an older `source_rev` and creates no bogus public record.
    #[tokio::test]
    async fn absent_leaf_removal_tombstone_fences_delayed_publisher() {
        let (bus, _) = MemoryHub::scripted();
        let hub = bus.connect("usage");
        let key = RecordKey::Host {
            host: "host-a".into(),
        };
        let loc = leaf_loc("t", "demo#12");
        let stale = TaskContribution {
            cost: FigureSum {
                input_tokens: 100,
                output_tokens: 10,
            },
            findings: 0,
            failures: 0,
            has_runs: true,
            done_rows: Vec::new(),
            retain_folded: false,
            folded: Folded {
                place: 10,
                id: "r1".into(),
            },
        };

        // Instance B removes the task at source_rev 2 before A writes source_rev 1.
        sync_target(
            &mut DoneCache::default(),
            &hub,
            &key,
            &loc,
            "demo#12",
            2,
            ShardPayload::Task(None),
        )
        .await
        .unwrap()
        .unwrap();
        assert!(
            hub.doc_get("doc.usage.host.host-a")
                .await
                .unwrap()
                .is_none()
        );

        // Delayed instance A resumes with source_rev 1: fenced by the leaf tombstone.
        sync_target(
            &mut DoneCache::default(),
            &hub,
            &key,
            &loc,
            "demo#12",
            1,
            ShardPayload::Task(Some(&stale)),
        )
        .await
        .unwrap()
        .unwrap();
        assert!(
            hub.doc_get("doc.usage.host.host-a")
                .await
                .unwrap()
                .is_none()
        );
    }

    /// Regression in Finding 9: a delayed publisher holding a stale cached leaf/branch with
    /// two done rows does not republish a task that another instance already reopened.
    #[tokio::test]
    async fn stale_cached_done_leaf_does_not_republish_reopened_task() {
        let (bus, _) = MemoryHub::scripted();
        let hub = bus.connect("usage");
        let key = RecordKey::Host {
            host: "host-a".into(),
        };
        let loc = LeafLoc {
            branch: "00".into(),
            sub: "00".into(),
            leaf: "0000".into(),
        };
        let done1 = TaskContribution {
            cost: FigureSum {
                input_tokens: 1_000,
                output_tokens: 100,
            },
            findings: 0,
            failures: 0,
            has_runs: true,
            done_rows: vec![sample_done_row(1, 20)],
            retain_folded: false,
            folded: Folded {
                place: 10,
                id: "close-1".into(),
            },
        };
        let done2 = TaskContribution {
            cost: FigureSum {
                input_tokens: 1_000,
                output_tokens: 100,
            },
            findings: 0,
            failures: 0,
            has_runs: true,
            done_rows: vec![sample_done_row(2, 21)],
            retain_folded: false,
            folded: Folded {
                place: 11,
                id: "close-2".into(),
            },
        };
        let reopened1 = TaskContribution {
            cost: FigureSum {
                input_tokens: 1_000,
                output_tokens: 100,
            },
            findings: 0,
            failures: 0,
            has_runs: true,
            done_rows: Vec::new(),
            retain_folded: true,
            folded: Folded {
                place: 20,
                id: "reopen-1".into(),
            },
        };

        // Instance A writes both done tasks to the same leaf and branch, then pauses before root.
        sync_target(
            &mut DoneCache::default(),
            &hub,
            &key,
            &loc,
            "demo#1",
            1,
            ShardPayload::Task(Some(&done1)),
        )
        .await
        .unwrap()
        .unwrap();
        let leaf_a = sync_leaf(
            &hub,
            &key,
            &loc.leaf,
            "demo#2",
            1,
            ShardPayload::Task(Some(&done2)),
        )
        .await
        .unwrap()
        .unwrap();
        let branch_a = sync_branch(&hub, &key, &loc.branch, &loc.sub, &leaf_a.summary)
            .await
            .unwrap()
            .unwrap();

        // Instance B reopens demo#1 and finishes updating leaf, branch, root, and public doc.
        sync_target(
            &mut DoneCache::default(),
            &hub,
            &key,
            &loc,
            "demo#1",
            2,
            ShardPayload::Task(Some(&reopened1)),
        )
        .await
        .unwrap()
        .unwrap();

        // Delayed instance A resumes sync_root with its stale cached leaf_a / branch_a.
        sync_root(&mut DoneCache::default(), &hub, &key, &branch_a, &leaf_a)
            .await
            .unwrap()
            .unwrap();

        let pub_doc = hub.doc_get("doc.usage.host.host-a").await.unwrap().unwrap();
        assert_eq!(pub_doc.value["folded"]["id"], "reopen-1");
        let tasks = pub_doc.value["by"][0]["tasks"].as_array().unwrap();
        assert_eq!(tasks.len(), 1, "{tasks:?}");
        assert_eq!(tasks[0]["task"]["issue"], 2);
    }
}
