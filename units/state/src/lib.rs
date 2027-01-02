//! State is a single writer. The stream position orders all folds, including
//! a delivery restored by unskip. There is no subscription to NOTE.
mod beside;
pub mod builds;
pub mod command;
mod days;
mod delivery;
mod fleet;
mod hosts;
mod late;
mod pair;
pub mod past;
mod pipeline;
mod policy;
pub mod program;
mod reading;
mod rebuild;
mod redact;
mod requests;
mod saved;
mod schema;
mod tasks;
mod thread;
mod timeline;
mod usual;

#[cfg(test)]
#[path = "../tests/support/forward.rs"]
mod forward;

use anyhow::{Context, Result, ensure};
pub use beside::Round;
use hgl_ai_kit::{
    Changed, Check, Ctx, Delivery, Doc, Handled, Hub, HubError, Message, Override, Place, Service,
    Unit, WayOutcome, clock::utc_stamp, hub::EVENTS,
};
pub use hosts::HostVersion;
pub use pair::serve;
use policy::Policy;
pub use reading::BesideReads;
use reading::Reading;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, BTreeSet},
    fmt::Write,
    sync::Arc,
};
use tokio::sync::Mutex;
pub use usual::Shown;

fn text(v: &Value) -> &str {
    v.as_str().unwrap_or_default()
}
fn rows(v: &Value) -> &[Value] {
    v.as_array().map(Vec::as_slice).unwrap_or_default()
}
fn pick(v: &Value, keys: &[&str]) -> Value {
    Value::Object(
        keys.iter()
            .filter_map(|&k| Some((k.to_owned(), v.get(k)?.clone())))
            .collect(),
    )
}
fn remove(v: &mut Value, keys: &[&str]) {
    if let Some(m) = v.as_object_mut() {
        for k in keys {
            m.remove(*k);
        }
    }
}
fn extend(dst: &mut Value, src: Value) {
    if let Value::Object(fields) = src {
        dst.as_object_mut().unwrap().extend(fields);
    }
}
fn list(v: &mut Value, k: &str, a: Vec<Value>) {
    if a.is_empty() {
        remove(v, &[k])
    } else {
        v[k] = Value::Array(a);
    }
}
pub fn token(s: &str) -> String {
    let mut key = String::new();
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || b == b'-' {
            key.push(char::from(b))
        } else {
            write!(key, "_{b:02x}").unwrap();
        }
    }
    key
}
#[derive(Clone, Debug, Eq, PartialEq, Ord, PartialOrd, Serialize, Deserialize)]
struct Task {
    repo: String,
    issue: u64,
}
impl Task {
    fn read(v: &Value) -> Option<Self> {
        let repo = v["repo"].as_str()?;
        let issue = v["issue"].as_u64()?;
        (hgl_ai_kit::hub::is_repo(repo) && issue > 0).then(|| Self {
            repo: repo.into(),
            issue,
        })
    }
    fn key(&self) -> String {
        format!("{}.{}", token(&self.repo), self.issue)
    }
    // The key survives even when a fault lost the task's identity in the row.
    fn from_key(key: &str) -> Option<Self> {
        let (repo, number) = key.strip_prefix("doc.state.task.")?.split_once('.')?;
        let repo = hgl_ai_kit::read_key_token(repo).ok()?;
        let issue = number.parse::<u64>().ok()?;
        (hgl_ai_kit::hub::is_repo(&repo) && issue > 0 && issue.to_string() == number)
            .then_some(Self { repo, issue })
    }
    fn value(&self) -> Value {
        json!({"repo":self.repo,"issue":self.issue})
    }
}

#[derive(Clone, Serialize, Deserialize)]
struct PendingReady {
    task: Task,
    place: u64,
    numbered: bool,
    since: String,
    seat: Option<String>,
    legacy: Option<String>,
}

impl PendingReady {
    fn from_event(task: Task, e: &Event) -> Self {
        Self {
            task,
            place: e.msg.place.seq,
            numbered: e.pr().is_some(),
            since: e.at.clone(),
            seat: e.seat_parts().map(|parts| fleet::address(&parts)),
            legacy: e.msg.env.seat.clone(),
        }
    }
}

struct Event<'a> {
    msg: &'a Message,
    kind: &'a str,
    unit: &'a str,
    b: &'a Value,
    about: Value,
    at: String,
    stamp: String,
    folded: Value,
    admitted: Vec<Value>,
    request: Result<Option<requests::Request>, ()>,
    confirmed_ready: Option<PendingReady>,
    moved_comments: Vec<(u64, Task, Task)>,
    // Those whose task was a guess until this event.
    settled_comments: Vec<Comment>,
    // The review of a comment whose edit names neither it nor the pull request.
    parent: Option<u64>,
    // Progress of a build that is in `Picture::ended_builds`.
    over: bool,
    // `Picture::far`: the task that it changes is rendered later.
    far: bool,
}
impl<'a> Event<'a> {
    fn new(m: &'a Message, at: String) -> Self {
        let mut event = Self {
            msg: m,
            kind: &m.env.kind,
            unit: m.env.kind.split('.').nth(1).unwrap(),
            b: &m.body,
            about: serde_json::to_value(&m.env.about).unwrap(),
            at,
            stamp: utc_stamp(m.env.time),
            folded: json!({"id":m.env.id,"place":m.place.seq}),
            admitted: Vec::new(),
            request: Ok(None),
            confirmed_ready: None,
            moved_comments: Vec::new(),
            settled_comments: Vec::new(),
            parent: None,
            over: false,
            far: false,
        };
        if pipeline::is_result(event.kind) {
            event.request = requests::Request::read(&event);
        }
        event
    }
    fn field(&self, name: &str) -> &Value {
        if self.b.get(name).is_some()
            && schema::declares(&format!("{}.v{}", self.kind, self.msg.env.v), name, self.b)
        {
            &self.b[name]
        } else {
            &Value::Null
        }
    }
    // The worker or topic that the bridge stamped on a role's message, in
    // place of the legacy seat name.
    fn seat_parts(&self) -> Option<Value> {
        self.msg.env.seat_parts.as_ref().map(|parts| json!(parts))
    }
    // req.builder.run.v2 uses issue for a gate's PR, and for a role's
    // task otherwise. The builder copies it to either result summary.
    fn gate_pr(&self) -> Option<u64> {
        (self.unit == "builder" && pipeline::is_result(self.kind) && self.b["purpose"] == "gate")
            .then(|| self.b["issue"].as_u64())
            .flatten()
    }
    fn tasks(&self) -> impl Iterator<Item = Task> + '_ {
        let forge_issue = self.kind == "evt.forge.issue"
            || (self.kind == "evt.forge.comment" && self.about["pr"].is_null());
        let number = forge_issue
            .then(|| Task::read(&json!({"repo":self.about["repo"],"issue":self.b["number"]})))
            .flatten();
        number
            .into_iter()
            .chain(Task::read(&self.about))
            .chain(
                [
                    self.field("task"),
                    self.field("notify_parts"),
                    self.field("seat"),
                    self.field("parts"),
                    self.field("worker"),
                    self.field("reviewer"),
                    &self.field("binding")["worker"],
                    self.field("target"),
                    &self.field("ready_authors")["task"],
                    &self.field("item")["task"],
                ]
                .into_iter()
                .filter_map(Task::read),
            )
            .chain(
                (pipeline::is_result(self.kind) && self.gate_pr().is_none())
                    .then(|| Task::read(self.b))
                    .flatten(),
            )
            .chain(self.seat_parts().as_ref().and_then(Task::read))
    }
    fn task(&self) -> Option<Task> {
        self.tasks().next()
    }
    fn repo(&self) -> Option<&str> {
        self.about["repo"]
            .as_str()
            .or_else(|| self.field("repo").as_str())
            .or_else(|| self.field("item")["pull"]["repo"].as_str())
    }
    fn pr(&self) -> Option<(String, u64)> {
        let repo = self.repo()?;
        let pr = self.about["pr"]
            .as_u64()
            .or_else(|| self.gate_pr())
            .or_else(|| self.field("pr").as_u64())
            .or_else(|| self.field("item")["pull"]["pr"].as_u64())?;
        Some((repo.into(), pr))
    }
    // The comment of a forge event, by the number that it is on.
    fn comment(&self) -> Option<Comment> {
        if self.kind != "evt.forge.comment" {
            return None;
        }
        let repo = self.about["repo"].as_str()?;
        let number = self.b["number"].as_u64()?;
        Some(((repo.into(), number), self.b["comment"].as_u64()?))
    }
    fn head(&self) -> Option<&str> {
        self.about["head"]
            .as_str()
            .or_else(|| self.field("head").as_str())
            .filter(|s| hgl_ai_kit::hub::is_head(s))
    }
    fn valid(&self) -> bool {
        let name = match self.kind.rsplit('.').next() {
            Some("up") => "up",
            Some("override") => "override-record",
            _ => self.kind,
        };
        if self.msg.place.stream != EVENTS
            || self.msg.place.seq == 0
            || !self.kind.starts_with("evt.")
            || self.request.is_err()
            || !schema::accepts(&format!("{name}.v{}", self.msg.env.v), self.b)
        {
            return false;
        }
        let mut tasks = self.tasks();
        if let Some(t) = tasks.next()
            && (tasks.any(|other| other != t)
                || self.about["repo"].as_str().is_some_and(|r| r != t.repo)
                || self.field("repo").as_str().is_some_and(|r| r != t.repo)
                || rows(self.field("workers"))
                    .iter()
                    .any(|w| Task::read(&w["worker"]).is_some_and(|worker| worker != t)))
        {
            return false;
        }
        if self
            .gate_pr()
            .zip(self.about["pr"].as_u64())
            .is_some_and(|(a, b)| a != b)
        {
            return false;
        }
        if pipeline::is_result(self.kind)
            && self.about["issue"]
                .as_u64()
                .zip(self.task())
                .is_some_and(|(issue, t)| issue != t.issue)
        {
            return false;
        }
        for key in ["repo", "pr", "head"] {
            // A custom probe can build a different commit for the request.
            if key == "head" && self.kind == "evt.builder.built" && self.b["purpose"] == "custom" {
                continue;
            }
            if !self.about[key].is_null()
                && !self.field(key).is_null()
                && self.about[key] != *self.field(key)
            {
                return false;
            }
        }
        if let Some(pull) = self.field("item")["pull"].as_object()
            && ((!self.about["repo"].is_null() && self.about["repo"] != pull["repo"])
                || (!self.about["pr"].is_null() && self.about["pr"] != pull["pr"]))
        {
            return false;
        }
        if let Some(pass) = self.field("item")["pass"].as_object()
            && !self.about["repo"].is_null()
            && self.about["repo"] != pass["repo"]
        {
            return false;
        }
        if self.kind == "evt.coordinator.decision"
            && self.b["worker"].is_object()
            && self.b["binding"]["worker"].is_object()
            && self.b["worker"] != self.b["binding"]["worker"]
        {
            return false;
        }
        let repo = self.about["repo"]
            .as_str()
            .is_some_and(hgl_ai_kit::hub::is_repo);
        let pr = self.about["pr"].as_u64().is_some_and(|n| n > 0);
        if self.kind == "evt.lander.landed"
            || (self.kind == "evt.forge.pr" && self.b["kind"] == "pull-request-merged")
        {
            let good = |s: &str| hgl_ai_kit::hub::is_head(s) && s.bytes().any(|b| b != b'0');
            if !repo
                || !pr
                || !good(text(&self.about["head"]))
                || ["merge_commit", "previous_main", "resulting_main"]
                    .iter()
                    .filter_map(|k| self.b["merge"].get(k))
                    .any(|v| !good(text(v)))
            {
                return false;
            }
        }
        let b = self.b;
        match self.kind {
            "evt.roles.asked" => {
                let env = &self.msg.env;
                !(env.seat.is_some() && env.seat_parts.is_some())
                    && self.about["ask"].as_str().is_none_or(|ask| ask == env.id)
                    && env.seat_parts.as_ref().is_none_or(|parts| {
                        Task::read(&json!(parts)).is_some_and(|task| self.task() == Some(task))
                    })
            }
            "evt.roles.done" if b["ask"].is_string() => b["ask"] == self.about["ask"],
            "evt.forge.issue" | "evt.forge.pr" | "evt.forge.review" | "evt.forge.comment" => {
                repo && text(self.field("title")).len() <= 1024
                    && text(self.field("body")).len() <= 262144
                    && match self.kind {
                        "evt.forge.issue" => !pr,
                        "evt.forge.comment" => !pr || self.about["pr"] == b["number"],
                        "evt.forge.review" => pr && self.head().is_some(),
                        "evt.forge.pr" if b["kind"] == "pull-request-synchronized" => {
                            pr && self.head().is_some()
                        }
                        _ => pr,
                    }
            }
            "evt.bridge.host" => rows(&b["trees"])
                .iter()
                .all(|tree| valid_tree(text(&b["host"]), tree)),
            "evt.bridge.turn" => valid_turn(b, self.msg.env.v),
            "evt.coordinator.decision" => valid_decision(b),
            "evt.bridge.seat" => {
                b["binding"]["host"].is_null() || b["binding"]["host"] == b["host"]
            }
            "evt.watcher.stall" if self.msg.env.v >= 9 => valid_stall(b),
            _ => true,
        }
    }
}

fn valid_tree(host: &str, tree: &Value) -> bool {
    let Some(key) = tree["key"].as_str() else {
        return true;
    };
    if tree["kind"] == "main" {
        return key == format!("{host}={}", text(&tree["repo"]));
    }
    let Some(Task { repo, issue }) = Task::read(&tree["task"]) else {
        return false;
    };
    if let Some(seat) = tree["seat"].as_str() {
        let suffix = if tree["review"] == true {
            "-review"
        } else {
            ""
        };
        return key == format!("{host}.{seat}.{repo}-{issue}{suffix}");
    }
    let mut expected = format!("{host}={repo}={issue}");
    if let Some(kind) = tree["kind"].as_str().filter(|&kind| kind != "task") {
        write!(expected, "={kind}").unwrap();
    }
    key == expected
}
// The reader checks of evt.watcher.stall from v9 on. The schema cannot make them.
// A kind has the same checks in each version that has it.
fn valid_stall(b: &Value) -> bool {
    match text(&b["kind"]) {
        "version_drift" => {
            let hosts = rows(&b["hosts"]);
            let distinct = |field: &str| {
                hosts
                    .iter()
                    .map(|h| text(&h[field]))
                    .collect::<BTreeSet<_>>()
            };
            distinct("host").len() == hosts.len() && distinct("version").len() >= 2
        }
        "disk" => {
            let budget = u128::from(b["target_budget_gb"].as_u64().unwrap_or(0)) * 1_000_000_000;
            rows(&b["over_budget"])
                .iter()
                .all(|tree| tree["build_bytes"].as_u64().map(u128::from) > Some(budget))
        }
        "turns_at_limit" => {
            let tasks = rows(&b["tasks"]);
            let distinct: BTreeSet<_> = tasks
                .iter()
                .map(|task| (text(&task["repo"]), task["issue"].as_u64()))
                .collect();
            b["turns"].as_u64() >= b["limit"]["turns"].as_u64() && distinct.len() == tasks.len()
        }
        "train_held" => {
            let number = |field: &str| u128::from(b[field].as_u64().unwrap_or(0));
            let members = rows(&b["members"]);
            let distinct: BTreeSet<_> = members.iter().map(Value::as_u64).collect();
            let (next, figure) = (number("next"), number("figure"));
            // Only a figure of 0 holds a train whose next step takes no build.
            distinct.len() == members.len()
                && (figure == 0 || next > 0 && number("spent") + next > figure)
        }
        "bucket_size" => {
            let size = |v: &Value| u128::from(v.as_u64().unwrap_or(0));
            let limit = &b["limit"];
            let past = match text(&limit["name"]) {
                "bucket_keys" => size(&b["keys"]) > size(&limit["keys"]),
                _ => size(&b["bytes"]) > size(&limit["gb"]) * 1_000_000_000,
            };
            past && size(&b["messages"]) >= size(&b["keys"])
        }
        "hub_store" => {
            let largest = rows(&b["largest"]);
            largest.len() <= 3
                && largest.is_sorted_by(|a, b| a["bytes"].as_u64() >= b["bytes"].as_u64())
        }
        "wait_overdue" => {
            let Some(item) = b["item"].as_object().filter(|item| item.len() == 1) else {
                return false;
            };
            if b.get("owed_by")
                .is_some_and(|owed| !owed.as_object().is_some_and(|owed| owed.len() == 1))
            {
                return false;
            }
            let Some(rest) = text(&b["key"])
                .strip_prefix("wait:")
                .and_then(|s| s.strip_prefix(text(&b["unit"])))
                .and_then(|s| s.strip_prefix(':'))
                .filter(|s| !s.is_empty())
            else {
                return false;
            };
            let (kind, value) = item.iter().next().unwrap();
            let key_of = |part: &str| hgl_ai_kit::key_token(part).ok();
            let expected = match kind.as_str() {
                "task" => key_of(text(&value["repo"]))
                    .zip(value["issue"].as_u64())
                    .map(|(repo, issue)| format!("task.{repo}.{issue}")),
                "pull" => key_of(text(&value["repo"]))
                    .zip(value["pr"].as_u64())
                    .map(|(repo, pr)| format!("pull.{repo}.{pr}")),
                "message" => key_of(text(&value["id"])).map(|id| format!("message.{id}")),
                "pass" => key_of(text(&value["repo"])).map(|repo| format!("pass.{repo}")),
                _ => return true,
            };
            expected.as_deref() == Some(rest)
        }
        _ => true,
    }
}
// The reader check of a park that states what the task waits for. It names no
// seat and binds nothing. The schema does not make the check.
fn valid_decision(b: &Value) -> bool {
    b["action"] != "park"
        || b.get("for").is_none()
        || b["to"].is_null()
            && ["worker", "binding", "tier", "override"]
                .iter()
                .all(|field| b.get(field).is_none())
}
fn valid_turn(b: &Value, version: u32) -> bool {
    let notes = rows(&b["notes"]);
    // The contract's reader check of `idle`. The schema does not make it.
    if b.get("idle").is_some()
        && !(b["phase"] == "ended"
            && b["outcome"] == "clean"
            && b["seat"]["kind"] == "worker"
            && !notes.is_empty())
    {
        return false;
    }
    // The contract's reader check of `mend` (evt.bridge.turn.v3). The schema
    // does not make it.
    if b.get("mend").is_some() {
        return version >= 3 && valid_mend(b);
    }
    // A probe has no note or trigger and emits only its end.
    if notes.is_empty() {
        if b["phase"] == "started" {
            return repeats_close(b) || starts_ready(b);
        }
        return b["note"].is_null()
            && rows(&b["trigger"]).is_empty()
            && matches!(text(&b["phase"]), "ended" | "failed" | "round-end-done")
            && !(b["override"].is_string() && b["from_turn"].is_string());
    }
    // A new note can start at the head left by an earlier turn.
    // Only the separate round-end-done record must have no admissions.
    !b["override"].is_string() && b["phase"] != "round-end-done"
}

// A wrong-branch Ready mend turn (evt.bridge.turn.v3 `mend`). Only an
// implementor worker runs one: it admits no note, runs no model, writes
// nothing, and takes no override or owed round end.
fn valid_mend(b: &Value) -> bool {
    b["mend"].is_string()
        && matches!(text(&b["phase"]), "started" | "ended" | "failed")
        && rows(&b["notes"]).is_empty()
        && b["seat"]["kind"] == "worker"
        && b["seat"]["role"] == "impl"
        && b["role"] == "implementor"
        && b["can_write"] == false
        && b["family"].is_null()
        && b["note"].is_null()
        && rows(&b["trigger"]).is_empty()
        && b["override"].is_null()
        && b["from_turn"].is_null()
        && b["runtime"].is_null()
        && b["model"].is_null()
}

// The start of a close that the bridge runs again. It prepared, so it is
// stated, but the closure stays admitted by the first turn. Only a topic
// that distils runs a model. The fold must also know the first close.
fn repeats_close(b: &Value) -> bool {
    b["phase"] == "started"
        && rows(&b["notes"]).is_empty()
        && b["can_write"] == false
        && match text(&b["seat"]["kind"]) {
            "worker" => b["family"].is_null(),
            "topic" => true,
            _ => false,
        }
        && b["note"].is_null()
        && rows(&b["trigger"]).is_empty()
        && b["override"].is_null()
        && b["from_turn"].is_null()
        && b.get("mend").is_none()
}

// The start of the turn that a `ready` override asked for. The request is its
// cause in place of a note. Only an implementor has one: it runs no model,
// writes nothing and takes up no debt.
fn starts_ready(b: &Value) -> bool {
    b["phase"] == "started"
        && rows(&b["notes"]).is_empty()
        && b["override"].is_string()
        && b["seat"]["kind"] == "worker"
        && b["seat"]["role"] == "impl"
        && b["role"] == "implementor"
        && b["can_write"] == false
        && b["family"].is_null()
        && b["note"].is_null()
        && rows(&b["trigger"]).is_empty()
        && b["from_turn"].is_null()
        && b.get("mend").is_none()
}

fn admits_close(e: &Event) -> bool {
    e.admitted
        .iter()
        .any(|n| matches!(text(&n["kind"]), "closed" | "landed"))
}

fn has_note_evidence(msg: &Message) -> bool {
    matches!(msg.env.kind.as_str(), "evt.bridge.turn" | "evt.bridge.note")
        || (msg.env.kind == "evt.coordinator.decision"
            && msg.body["state"] == "applied"
            && msg.body["note"].is_object())
}

fn same_note_field(key: &str, a: &Value, b: &Value) -> bool {
    a == b
        || (key == "from"
            && a.is_object()
            && b.is_object()
            && fleet::address(a) == fleet::address(b))
}

// An admission names the note by id. The cause and trigger can supply
// missing NOTE evidence, but must agree on both identity and task.
fn admitted_notes(
    e: &Event,
    prior: Option<&tasks::Admissions>,
    start: Option<&tasks::Admissions>,
    deliveries: &BTreeMap<String, delivery::Delivery>,
) -> Option<Vec<Value>> {
    let b = e.b;
    let mut notes: Vec<_> = rows(&b["notes"])
        .iter()
        .map(|n| pick(n, &["id", "seq", "kind", "from", "ask"]))
        .collect();
    // The same turn must name its original admissions. An end may omit
    // their optional fields, but cannot replace a known id or fact.
    if start.is_some_and(|s| s.len() != notes.len()) {
        return None;
    }
    let mut ids = BTreeSet::new();
    for note in &mut notes {
        let id = text(&note["id"]).to_owned();
        if let Some(delivery) = deliveries.get(&id) {
            delivery.check_turn(e, note)?;
        }
        if let Some(start) = start {
            start.get(&id)?.complete(note)?;
        }
        if let Some(evidence) = prior.and_then(|p| p.get(&id)) {
            evidence.complete(note)?;
        }
        if !ids.insert(id) {
            return None;
        }
    }
    let task = e.task();
    let mut sources = Vec::new();
    if let Some(cause) = b.get("note") {
        sources.push((cause, false));
    }
    for source in rows(&b["trigger"]) {
        if let Some(t) = &task
            && (source["repo"].as_str().is_some_and(|r| r != t.repo)
                || source["issue"].as_u64().is_some_and(|n| n != t.issue)
                || Task::read(&source["to"]).is_some_and(|other| other != *t))
        {
            return None;
        }
        sources.push((source, true));
    }

    // An exact place wins. Otherwise a more specific source can force
    // another match, so defer ambiguous sources until no progress is possible.
    while !sources.is_empty() {
        let mut deferred = Vec::new();
        for &(source, trigger) in &sources {
            // A zero trigger has no NOTE place to contribute.
            let known = source["seq"] != 0;
            let exact = known && notes.iter().any(|n| n["seq"] == source["seq"]);
            let mut candidates = notes.iter_mut().filter(|n| {
                let place_matches = if exact {
                    n["seq"] == source["seq"]
                } else {
                    !known || n["seq"].is_null()
                };
                place_matches
                    && ["kind", "from"]
                        .iter()
                        .all(|&k| n[k].is_null() || same_note_field(k, &n[k], &source[k]))
            });
            let note = candidates.next()?;
            if candidates.next().is_some() {
                deferred.push((source, trigger));
                continue;
            }
            if known {
                note["seq"] = source["seq"].clone();
            }
            extend(note, pick(source, &["kind", "from"]));
            if trigger {
                extend(note, pick(source, &["to", "at"]));
            }
        }
        if deferred.len() == sources.len() {
            return None;
        }
        sources = deferred;
    }
    // Only the initiating note can inherit the turn envelope's ask.
    if let Some(ask) = e.about["ask"].as_str() {
        let single = notes.len() == 1;
        for note in &mut notes {
            if matches!(text(&note["kind"]), "test" | "build" | "report")
                && (single || (note["seq"].is_u64() && note["seq"] == b["note"]["seq"]))
            {
                if !note["ask"].is_null() && note["ask"] != ask {
                    return None;
                }
                note["ask"] = json!(ask);
            }
        }
    }
    Some(notes)
}

fn directed(kind: &str) -> bool {
    matches!(
        kind,
        "review" | "signoff" | "assign" | "sendback" | "debug" | "write-tests" | "pin"
    )
}

// The coordinator owns these kinds even when the bridge no longer
// has the original envelope to supply the sender.
fn coordinator_note(kind: &str) -> bool {
    directed(kind) || matches!(kind, "closed" | "landed")
}

// A control seat's name is also its legacy address. Never parse the
// written names of workers or topics to infer their parts.
fn control_name(parts: &Value) -> Option<&str> {
    parts["name"]
        .as_str()
        .filter(|_| matches!(text(&parts["kind"]), "control" | "topic"))
}

// A task topic uses its control seat's inbox. The task is checked
// separately, and the fleet and turn keys still name the actual topic.
// A bare name is that control seat's too.
fn note_address(parts: &Value) -> String {
    match parts.as_str().or_else(|| control_name(parts)) {
        Some(name) => format!("control.{}", token(name)),
        None => fleet::address(parts),
    }
}

#[derive(Clone, Default, Serialize, Deserialize)]
struct Recipient {
    name: Option<String>,
    parts: Option<String>,
}

impl Recipient {
    fn read(e: &Event, note: &Value) -> Option<Self> {
        let (name, parts) = if e.kind == "evt.coordinator.decision" {
            (e.b["to"].as_str(), &e.b["worker"])
        } else {
            let legacy = e.msg.env.seat.as_deref();
            let to = &note["to"];
            let seat = &e.b["seat"];
            if (to.is_object() && note_address(to) != note_address(seat))
                || (to.is_string() && legacy.is_some_and(|s| to != s))
                || e.seat_parts()
                    .is_some_and(|parts| fleet::address(&parts) != fleet::address(seat))
            {
                return None;
            }
            (to.as_str().or(legacy), seat)
        };
        let control = control_name(parts);
        if name.zip(control).is_some_and(|(a, b)| a != b) {
            return None;
        }
        Some(Self {
            name: name.or(control).map(str::to_owned),
            parts: parts.is_object().then(|| note_address(parts)),
        })
    }

    fn agrees(&self, other: &Self) -> bool {
        self.name
            .as_ref()
            .zip(other.name.as_ref())
            .is_none_or(|(a, b)| a == b)
            && self
                .parts
                .as_ref()
                .zip(other.parts.as_ref())
                .is_none_or(|(a, b)| a == b)
    }
}

type TurnKey = (String, String);
// The repository, the number of the issue or pull request, and the comment.
type Comment = ((String, u64), u64);

#[derive(Clone, Default, Serialize, Deserialize)]
struct Picture {
    through: u64,
    // The index entries that it covers, those set aside included.
    entries: u64,
    // Of those, how many the saved picture covers.
    #[serde(skip)]
    saved: u64,
    #[serde(skip)]
    saved_through: u64,
    // The saved picture has events without the owner that a later link gave
    // them, and would make a start read everything.
    #[serde(skip)]
    resave: bool,
    // It passed over an entry whose documents are not all written, or took a
    // retry whose outcome the kit has not recorded. A later delivery decides
    // on either, so this picture must not be saved.
    // The place of the first such entry.
    #[serde(skip)]
    unsettled: Option<u64>,
    // A pending last entry left outside the saved prefix.
    #[serde(skip)]
    pending_tail: Option<(u64, String)>,
    #[serde(skip)]
    writer: u64,
    // Since when saved pictures hold: `rebuild::Claim`.
    #[serde(skip)]
    epoch: String,
    #[serde(skip)]
    retry_after: Option<u64>,
    #[serde(skip)]
    ids: BTreeMap<String, u64>,
    #[serde(skip)]
    docs: BTreeMap<String, Arc<Value>>,
    // `docs` has every document, not only those that changed since the
    // picture was loaded.
    #[serde(skip)]
    whole: bool,
    #[serde(skip)]
    dirty: BTreeSet<String>,
    // What this fold left in the hub: the mark of each document that it wrote
    // or found right.
    #[serde(skip)]
    stored: BTreeMap<String, String>,
    // Another fold can have written documents since the picture was saved.
    #[serde(skip)]
    compare: bool,
    // The last event that a full read left out.
    last_excluded: Option<Value>,
    // By place, the entries that a skip keeps out: the ID of each, and the place of its
    // skip. The index can have one ID at several places, and an unskip gives one of them
    // again. That can commit without a new epoch: `given_again`.
    skipped: BTreeMap<u64, (String, u64)>,
    // Pictures from before events missing a PR owner or build source, by place.
    #[serde(skip)]
    points: Vec<late::Point>,
    // Too far back in a full read for such a copy.
    #[serde(skip)]
    far: bool,
    #[serde(skip)]
    work: BTreeMap<Task, Arc<tasks::Work>>,
    timelines: timeline::Retention,
    note_tasks: BTreeMap<String, Task>,
    note_places: BTreeMap<u64, String>,
    inbox: BTreeMap<String, (TurnKey, tasks::NoteEvidence)>,
    recipients: BTreeMap<String, Recipient>,
    deliveries: BTreeMap<String, delivery::Delivery>,
    #[serde(with = "saved::pairs")]
    turn_starts: BTreeMap<TurnKey, tasks::Admissions>,
    // The seats whose last admission was their task's closure.
    closes: BTreeSet<String>,
    table: pipeline::Table,
    // The comments of which the first event named no pull request and was no
    // creation. A later one can show that the number is a pull request's.
    guesses: BTreeSet<Comment>,
    fleet: fleet::Fleet,
    #[serde(skip)]
    threads: BTreeMap<Task, Arc<thread::Thread>>,
    #[serde(with = "saved::pairs")]
    running: BTreeMap<(String, String), BTreeSet<Task>>,
    // The builds that have a result, or whose PR closed while they ran. Progress can
    // be delivered after that, also once the PR is open again.
    ended_builds: BTreeSet<String>,
    // The builds whose result a skip leaves out: nothing else may end them. A skip or an
    // unskip reads everything, which finds them again.
    skipped_ends: BTreeSet<String>,
    // By place, the builds that ended after that event with no entry that says so: the
    // time of each end and the build, in the order of the ends.
    over_at: BTreeMap<u64, BTreeSet<(String, String)>>,
    usual: usual::Usual,
    #[serde(skip)]
    usual_limits: Option<(Shown, usize)>,
    // Whether the hub has each host in the version of the setting.
    #[serde(skip)]
    hosts_compared: bool,
    #[serde(skip)]
    days: days::Days,
}
fn turn_key(e: &Event) -> TurnKey {
    (fleet::address(&e.b["seat"]), text(&e.b["id"]).into())
}

impl Picture {
    fn admissions(&self, e: &Event) -> Option<Vec<Value>> {
        if e.kind == "evt.bridge.note" {
            self.notice(e)?;
            return Some(Vec::new());
        }
        if e.kind == "evt.bridge.turn"
            && repeats_close(e.b)
            && !self.closes.contains(&fleet::address(&e.b["seat"]))
        {
            return None;
        }
        let task = e.task();
        let prior = task
            .as_ref()
            .and_then(|t| self.work.get(t))
            .map(|work| &work.evidence);
        let mut notes = if e.kind == "evt.coordinator.decision" {
            let mut note = pick(&e.b["note"], &["id", "seq"]);
            note["kind"] = e.b["action"].clone();
            if let Some(known) = prior.and_then(|p| p.get(text(&note["id"]))) {
                known.complete(&mut note)?;
            }
            vec![note]
        } else {
            admitted_notes(
                e,
                prior,
                self.turn_starts.get(&turn_key(e)),
                &self.deliveries,
            )?
        };
        // NOTE has one stream across all tasks. An ID can be admitted
        // before its place is known, so check both identities independently.
        let mut places = BTreeSet::new();
        let mut retry_origin = None;
        for note in &mut notes {
            let id = text(&note["id"]);
            let delivery = self.deliveries.get(id);
            // A retry can take part of one saved row. Every note must come
            // from that first turn, even when other notes are still waiting.
            let origin = delivery.and_then(|d| d.retry_origin(e));
            if *retry_origin.get_or_insert(origin) != origin {
                return None;
            }
            if let Some((key, evidence)) = self.inbox.get(id) {
                if task.is_some() || (*key != turn_key(e) && origin.is_none()) {
                    return None;
                }
                evidence.complete(note)?;
            }
            let id = text(&note["id"]);
            if self
                .note_tasks
                .get(id)
                .is_some_and(|owner| Some(owner) != task.as_ref())
            {
                return None;
            }
            let kind = text(&note["kind"]);
            let decision = e.kind == "evt.coordinator.decision";
            if decision && let Some(delivery) = delivery {
                delivery.check_decision(e, kind)?;
            }
            if delivery.is_some_and(|d| d.moved)
                && (coordinator_note(kind) || note["from"] == "coordinator")
            {
                return None;
            }
            if kind.is_empty() || directed(kind) {
                let recipient = Recipient::read(e, note)?;
                if decision && delivery.is_some_and(|d| !d.origin.agrees(&recipient)) {
                    return None;
                }
                if self
                    .recipients
                    .get(id)
                    .is_some_and(|known| !known.agrees(&recipient))
                {
                    return None;
                }
            }
            if let Some(seq) = note["seq"].as_u64()
                && (!places.insert(seq)
                    || self.note_places.get(&seq).is_some_and(|known| known != id))
            {
                return None;
            }
        }
        Some(notes)
    }

    fn reserve_notes(&mut self, e: &Event) {
        let task = e.task();
        for note in &e.admitted {
            let id = text(&note["id"]);
            if let Some(t) = &task {
                // Only the task fold knows which binding admitted this NOTE.
                if !self
                    .work
                    .get(t)
                    .is_some_and(|w| w.evidence.contains_key(id))
                {
                    continue;
                }
                self.note_tasks.insert(id.into(), t.clone());
            } else {
                self.inbox
                    .entry(id.into())
                    .or_insert_with(|| (turn_key(e), tasks::NoteEvidence::default()))
                    .1
                    .observe(note, text(&note["kind"]), true);
            }
            if let Some(seq) = note["seq"].as_u64() {
                self.note_places.insert(seq, id.into());
            }
            let kind = text(&note["kind"]);
            if e.kind == "evt.bridge.turn"
                && let Some(delivery) = self.deliveries.get_mut(id)
            {
                delivery.observe_turn(e);
            }
            if (kind.is_empty() || directed(kind))
                && let Some(recipient) = Recipient::read(e, note)
            {
                let known = self.recipients.entry(id.into()).or_default();
                if let Some(name) = recipient.name {
                    known.name = Some(name);
                }
                if let Some(parts) = recipient.parts {
                    known.parts = Some(parts);
                }
            }
        }
    }

    // Retain the start for this seat and turn, including taskless inboxes.
    fn track_turn(&mut self, e: &Event) {
        let key = turn_key(e);
        // A turn that never prepared states its closure only at its end.
        if admits_close(e) {
            self.closes.insert(key.0.clone());
        } else if e.b["phase"] == "started" && !e.admitted.is_empty() {
            self.closes.remove(&key.0);
        }
        match text(&e.b["phase"]) {
            "started" => {
                let mut evidence = tasks::Admissions::new();
                for note in &e.admitted {
                    evidence
                        .entry(text(&note["id"]).into())
                        .or_default()
                        .observe(note, text(&note["kind"]), true);
                }
                self.turn_starts.insert(key, evidence);
            }
            "ended" | "failed" => {
                self.turn_starts.remove(&key);
            }
            _ => {}
        }
    }

    fn pass_over(&mut self, msg: &Message) {
        self.through = msg.place.seq;
        if self.ids.insert(msg.env.id.clone(), msg.place.seq).is_some() {
            // The copies take their IDs from here, and this one's was there.
            self.points.clear();
        }
    }

    fn publish(&mut self, key: String, v: Value) {
        if self.docs.get(&key).map(Arc::as_ref) != Some(&v) {
            self.dirty.insert(key.clone());
            self.docs.insert(key, Arc::new(v));
        }
    }
    // An edit or deletion can leave out the pull request that an earlier event
    // of the comment named. It is then no event of an issue with that number.
    fn find_comment_pr(&self, e: &mut Event) {
        if e.kind != "evt.forge.comment" || !e.about["pr"].is_null() {
            return;
        }
        if let Some((key, id)) = e.comment()
            && self.table.has_comment(&key, id)
        {
            let number = key.1;
            if e.about["issue"] == number {
                remove(&mut e.about, &["issue"]);
            }
            e.about["pr"] = json!(number);
            e.parent = self.table.comment_review(&key, id);
        }
    }
    // An edit without the pull request can also come before the event that names
    // it. It was then folded as an issue's with that number, and has to be folded
    // again. An event of this comment that `table` knows cannot have been.
    fn finds_comment(&self, e: &Event) -> Option<Comment> {
        let (key, id) = e.comment().filter(|_| !e.about["pr"].is_null())?;
        (!self.table.has_comment(&key, id) && self.has_guess(&key, id)).then_some((key, id))
    }
    fn has_guess(&self, key: &(String, u64), id: u64) -> bool {
        let task = Task {
            repo: key.0.clone(),
            issue: key.1,
        };
        self.guesses.contains(&(key.clone(), id))
            || self
                .threads
                .get(&task)
                .is_some_and(|thread| thread.has_known(id))
    }
    // A creation without the pull request settles that it is an issue's comment.
    // The thread then tells so.
    fn settle_guess(&mut self, e: &Event) {
        let Some((key, id)) = e.comment().filter(|_| e.about["pr"].is_null()) else {
            return;
        };
        if e.b["kind"] == "comment-created" && self.guesses.remove(&(key.clone(), id)) {
            self.drop_point((key, id));
        }
    }
    // The comment of an edit or a deletion that is the first event of it, and
    // names no pull request.
    fn guess(&self, e: &Event) -> Option<Comment> {
        let (key, id) = e.comment().filter(|_| e.about["pr"].is_null())?;
        (e.b["kind"] != "comment-created" && !self.has_guess(&key, id)).then_some((key, id))
    }
    // False means earlier evidence invalidated an indexed NOTE event.
    async fn fold(&mut self, hub: &dyn Hub, e: &mut Event<'_>, reading: &Reading) -> Result<bool> {
        if self.ids.contains_key(&e.msg.env.id) {
            self.through = e.msg.place.seq;
            return Ok(true);
        }
        let folded = self.fold_new(hub, e, reading).await?;
        if folded {
            reading.fold_one();
        }
        Ok(folded)
    }
    async fn fold_new(
        &mut self,
        hub: &dyn Hub,
        e: &mut Event<'_>,
        reading: &Reading,
    ) -> Result<bool> {
        self.find_comment_pr(e);
        self.keep_point(e, reading.policy.points);
        self.guesses.extend(self.guess(e));
        self.settle_guess(e);
        self.through = e.msg.place.seq;
        self.ids.insert(e.msg.env.id.clone(), self.through);
        let mut changes = BTreeMap::new();
        if e.kind.ends_with(".override")
            && e.b["way"] == "skip"
            && e.b["outcome"] == "done"
            && let Some(id) = e.b["item"]["id"]
                .as_str()
                .filter(|s| hgl_ai_kit::hub::is_id(s))
        {
            if let Some(&seq) = self.ids.get(id)
                && let Some(message) = {
                    reading.turn(hub.clock().as_ref()).await;
                    match hub.doc_get(&entry_key(seq)).await? {
                        Some(doc) if doc.value["pending"] != true => Some(wire(&doc.value).clone()),
                        // As the replay has it: a part counts over a pending entry.
                        index => {
                            let moved = past::Archive::new(hub, reading).find(seq).await?;
                            moved
                                .map(|entry| entry.msg.to_json())
                                .or_else(|| index.map(|doc| wire(&doc.value).clone()))
                        }
                    }
                }
            {
                self.fleet.skip(e, seq, message);
            } else if let Some(doc) = hub.doc_get(&format!("doc.state.aside.{id}")).await? {
                // Even when the first index write failed, the kit keeps
                // state's original wire and place for every unit's skip.
                let aside: hgl_ai_kit::way::Aside = serde_json::from_value(doc.value)?;
                ensure!(
                    aside.message().map_err(anyhow::Error::msg)?.env.id == id
                        && aside.place.stream == EVENTS
                        && (1..e.msg.place.seq).contains(&aside.place.seq),
                    "invalid state aside"
                );
                self.fleet.skip(e, aside.place.seq, aside.message);
            }
        }
        if e.kind == "evt.bridge.note" {
            let Some(delivery) = self.notice(e) else {
                return Ok(false);
            };
            self.deliveries.insert(text(&e.b["note"]).into(), delivery);
        } else if has_note_evidence(e.msg) {
            // Earlier evidence may become visible on out-of-order replay.
            // Reject contradictions before changing either the seat or task.
            let Some(notes) = self.admissions(e) else {
                return Ok(false);
            };
            e.admitted = notes;
            if e.kind == "evt.bridge.turn" {
                self.track_turn(e);
            }
        }
        // A cleared seat has no close left to run again.
        if e.kind == "evt.bridge.seat" && e.b["state"] == "cleared" {
            self.closes.remove(&fleet::address(&e.b["seat"]));
        }
        let mut tasks = self.fleet.fold(e, &mut changes);
        if let Some(t) = e.task() {
            tasks.insert(t);
        }
        // A close names the question alone, an answer the task that asked it, and
        // the coordinator's decision one task that waits.
        // Each task that waits on the question is changed by its end.
        if let Some(ask) = tasks::ended_ask(e) {
            tasks.extend(
                self.work
                    .iter()
                    .filter(|(_, work)| work.waiting_on_ask(ask))
                    .map(|(t, _)| t.clone()),
            );
        }
        // PR history can identify an earlier owner. A NOTE belongs only
        // to the task named by its decision, delivery or turn.
        let pr = e.pr();
        let previous = pr.as_ref().and_then(|key| self.table.open_owner(key));
        let mut refresh = BTreeSet::new();
        if let Some(t) = self.table.fold(e, &mut changes)
            && !matches!(
                e.kind,
                "evt.coordinator.decision" | "evt.bridge.note" | "evt.bridge.turn"
            )
        {
            tasks.insert(t);
        }
        for comment in std::mem::take(&mut e.settled_comments) {
            self.drop_point(comment);
        }
        // Progress can identify a waiting task even if the result did
        // not name an issue. Reconcile those waits when an ownerless
        // PR closes or first acquires an owner.
        if previous.is_none()
            && let Some(key) = &pr
            && (self.table.closed(key) || self.table.open_owner(key).is_some())
        {
            for (t, work) in &self.work {
                if t.repo == key.0 && work.waiting_on_pr(key.1) {
                    refresh.insert(t.clone());
                }
            }
        }
        // Work can show a build for a PR that another task owns.
        if let Some(key) = &pr
            && self.table.closed(key)
        {
            for (t, work) in &self.work {
                if t.repo != key.0 {
                    continue;
                }
                for id in work.builds_for_pr(key.1) {
                    self.ended_builds.insert(id.into());
                    refresh.insert(t.clone());
                }
            }
            if e.kind == "evt.builder.progress" {
                self.ended_builds.insert(text(&e.b["work"]["id"]).into());
            }
        }
        // A build of a pull request without an issue has its number as the task.
        // The forge states its end for the pull request alone.
        if let Some((repo, number)) = &pr {
            let own = Task {
                repo: repo.clone(),
                issue: *number,
            };
            if self.work.contains_key(&own) {
                refresh.insert(own);
            }
        }
        if e.kind == "evt.builder.progress" {
            e.over = self.ended_builds.contains(text(&e.b["work"]["id"]));
        }
        // A completion need only name the work. The earlier progress
        // or start already associated it with the task.
        match e.kind {
            "evt.tester.run" if e.b["event"] == "ended" => {
                let key = (e.unit.into(), text(&e.b["run"]).into());
                tasks.extend(self.running.remove(&key).into_iter().flatten());
            }
            "evt.builder.progress" | "evt.tester.progress" | "evt.tester.run" if !e.over => {
                // A PR can change hands between start, progress and end.
                // Remember every task that displays this work.
                let id = if e.kind == "evt.tester.run" {
                    &e.b["run"]
                } else {
                    &e.b["work"]["id"]
                };
                for t in &tasks {
                    if e.task().as_ref() == Some(t) || self.table.current(t, e) {
                        self.running
                            .entry((e.unit.into(), text(id).into()))
                            .or_default()
                            .insert(t.clone());
                    }
                }
            }
            "evt.builder.built"
            | "evt.builder.not_run"
            | "evt.tester.verdict"
            | "evt.tester.not_run" => {
                // A not-run attempt is no longer running. An explicit
                // replacement still identifies its outstanding work wait
                // even if neither a PR nor a base commit was supplied.
                for id in [&e.b["replaces"], &e.b["retry_of"]]
                    .into_iter()
                    .filter_map(Value::as_str)
                {
                    let repo = e.about["repo"].as_str().or(e.b["repo"].as_str());
                    for (t, work) in &self.work {
                        if repo == Some(t.repo.as_str()) && work.waiting_on(id) {
                            refresh.insert(t.clone());
                        }
                    }
                }
                for id in [&e.b["id"], &e.b["replaces"]]
                    .into_iter()
                    .filter_map(Value::as_str)
                {
                    if e.unit == "builder" {
                        self.ended_builds.insert(id.into());
                    }
                    let key = (e.unit.to_owned(), id.to_owned());
                    tasks.extend(self.running.remove(&key).into_iter().flatten());
                }
            }
            _ => {}
        }
        // A replacement can settle another PR by build ID alone. Refresh
        // its gate and any displaced owner without attributing the event
        // itself to those tasks.
        refresh.extend(
            changes
                .iter()
                .filter(|(k, _)| k.starts_with("doc.state.pr."))
                .filter_map(|(_, doc)| Task::read(&doc["task"]))
                .chain(previous),
        );
        for t in refresh.difference(&tasks) {
            if let Some(work) = self.work.get_mut(t)
                && let Some(step) =
                    Arc::make_mut(work).refresh_pr(t, e, &self.fleet, &self.table, &mut changes)
            {
                self.usual.add(&t.repo, step, e);
            }
        }
        // Transfer the whole revision before merging a delayed creation
        // or publishing its parent review. Republish each old thread once.
        let mut sources = BTreeSet::new();
        for (id, from, to) in &e.moved_comments {
            if let Some(source) = self.threads.get_mut(from)
                && let Some(piece) = Arc::make_mut(source).comments.remove(id)
            {
                sources.insert(from.clone());
                let target = self.threads.entry(to.clone()).or_default();
                Arc::make_mut(target).comments.insert(*id, piece);
            }
        }
        for t in sources {
            let thread = self.threads.get_mut(&t).unwrap();
            Arc::make_mut(thread).publish(&t, e, &mut changes);
        }
        for t in tasks {
            let work = Arc::make_mut(self.work.entry(t.clone()).or_default());
            if let Some(step) = work.fold(&t, e, &self.fleet, &self.table, &mut changes) {
                self.usual.add(&t.repo, step, e);
            }
            if matches!(
                e.kind,
                "evt.forge.issue" | "evt.forge.comment" | "evt.forge.review"
            ) {
                let thread = self.threads.entry(t.clone()).or_default();
                Arc::make_mut(thread).fold(&t, e, &mut changes);
            }
        }
        // Also one whose own event this read left out.
        let later = self.over_at.split_off(&(self.through + 1));
        let due = std::mem::replace(&mut self.over_at, later);
        for (at, id) in due.into_values().flatten() {
            let end = Event::new(e.msg, at.max(e.at.clone()));
            let key = ("builder".to_owned(), id.clone());
            for t in self.running.remove(&key).into_iter().flatten() {
                if let Some(work) = self.work.get_mut(&t)
                    && let Some(step) =
                        Arc::make_mut(work).end_build(&t, &id, &end, &self.fleet, &mut changes)
                {
                    self.usual.add(&t.repo, step, &end);
                }
            }
            self.ended_builds.insert(id);
        }
        // After the tasks: a landing's line has its task's words as of now.
        let landed = (e.kind == "evt.lander.landed")
            .then(|| e.task().or_else(|| self.table.link(&e.pr()?).cloned()))
            .flatten();
        let words = landed.as_ref().and_then(|t| {
            let headline = self.work.get(t).and_then(|work| work.headline());
            headline.or_else(|| self.threads.get(t)?.title())
        });
        self.days.fold(e, landed.clone(), words);
        if !e.admitted.is_empty() && self.fleet.current(e) {
            self.reserve_notes(e);
        }
        self.publish_changes(changes, reading.hosts)?;
        Ok(true)
    }
    // A full read folds the events that are far from its end with no document of a
    // task or a timeline: each has all before it, and only the last one counts.
    async fn render(&mut self, reading: &Reading) -> Result<()> {
        let due = self.work.iter().filter(|(_, work)| work.is_due());
        let due: Vec<_> = due.map(|(t, _)| t.clone()).collect();
        for (n, t) in due.iter().enumerate() {
            reading.step("tasks rendered", n, due.len()).await;
            let mut changes = BTreeMap::new();
            if let Some(work) = self.work.get_mut(t) {
                Arc::make_mut(work).render(t, &mut changes);
            }
            self.publish_changes(changes, reading.hosts)?;
        }
        Ok(())
    }
    fn publish_changes(
        &mut self,
        changes: BTreeMap<String, Value>,
        hosts: HostVersion,
    ) -> Result<()> {
        for (key, mut doc) in changes {
            let kind = key.split('.').nth(2).context("invalid projection key")?;
            let version = match kind {
                "seat" | "thread" => 2,
                "host" => {
                    doc = hosts.document(doc);
                    hosts.number()
                }
                _ => 1,
            };
            ensure!(
                schema::accepts(&format!("doc.state.{kind}.v{version}"), &doc),
                "invalid {kind} projection"
            );
            if kind == "timeline" && doc.get("part").is_none() {
                self.timelines.fold(&key, &doc);
            }
            self.publish(key, doc)
        }
        Ok(())
    }
    // After a live event, and once at the end of a replay.
    fn publish_summaries(&mut self, policy: Policy) -> Result<()> {
        let usual = self
            .usual
            .documents(policy.shown, policy.usual_bytes)
            .into_iter()
            .map(|d| ("usual", d));
        let days = self.days.documents(policy).into_iter().map(|d| ("day", d));
        for (kind, (key, doc)) in usual.chain(days) {
            ensure!(
                schema::accepts(&format!("doc.state.{kind}.v1"), &doc),
                "invalid {kind} projection"
            );
            self.publish(key, doc);
        }
        Ok(())
    }
    // Those that `docs` has. It must not get one more: a late link reads
    // everything where a document is in the later picture alone.
    fn show_usual_again(&mut self, policy: Policy) {
        for (key, doc) in self.usual.all(policy.shown, policy.usual_bytes) {
            if self.docs.contains_key(&key) {
                self.publish(key, doc);
            }
        }
    }
    // Have the next `publish` compare `docs` with the stored ones. Gives the keys
    // that `self.docs` had not, for the caller to take out again.
    fn stage(&mut self, docs: Vec<(String, Value)>) -> Vec<String> {
        let mut added = Vec::new();
        for (key, doc) in docs {
            self.dirty.insert(key.clone());
            if self.docs.insert(key.clone(), Arc::new(doc)).is_none() {
                added.push(key);
            }
        }
        added
    }
    // The stored ones can be of another `usual_durations`.
    fn compare_usual(&mut self, policy: Policy) -> Vec<String> {
        self.usual_limits = Some((policy.shown, policy.usual_bytes));
        let docs = self.usual.all(policy.shown, policy.usual_bytes);
        self.stage(docs.into_iter().collect())
    }
    // The stored ones can be of another `host_version`. `stored` does not tell: it
    // is as old as the saved picture. So a host that sends no more heartbeats is
    // written again too.
    fn compare_hosts(&mut self, version: HostVersion) -> Vec<String> {
        self.hosts_compared = true;
        let hosts = self.fleet.hosts();
        let docs = hosts.map(|(key, host)| (key, version.document(host.clone())));
        let docs = docs.collect();
        self.stage(docs)
    }
}

// Old index entries contain just the message. A new entry stays pending
// until all its projections succeed. Keep its original time across the CAS.
fn wire(v: &Value) -> &Value {
    v.get("message").unwrap_or(v)
}
enum Disposition {
    Skip,
    Unskip,
    Refused,
}
fn disposition(msg: &Message) -> Option<(&str, Disposition)> {
    if msg.env.kind != "evt.state.override" {
        return None;
    }
    let id = msg.body["item"]["id"].as_str()?;
    match (text(&msg.body["way"]), text(&msg.body["outcome"])) {
        ("skip", "done") => Some((id, Disposition::Skip)),
        ("unskip", "done") => Some((id, Disposition::Unskip)),
        ("unskip", "refused") => Some((id, Disposition::Refused)),
        _ => None,
    }
}

// Between the handler and the override record the kit's aside records
// the outcome. A failed attempt can still have committed its index CAS.
async fn retry_applied(hub: &dyn Hub, id: &str, matches_skip: bool) -> Result<bool> {
    let Some(doc) = hub.doc_get(&format!("doc.state.aside.{id}")).await? else {
        // Direct deliveries only have the EVT evidence.
        return Ok(matches_skip);
    };
    let aside: hgl_ai_kit::way::Aside = serde_json::from_value(doc.value)?;
    // A previous refusal can reach the EVT consumer after a later
    // request has already succeeded. The kit knows which attempt won.
    Ok(aside.unskip.is_some_and(|take| take.given))
}

// The place of an event that `picture` leaves out for a skip, and that an unskip has
// given again since. Its retry begins an epoch before it commits, and the next one
// comes with the record of the unskip. A picture read in between holds in the first.
async fn given_again(hub: &dyn Hub, picture: &Picture, reading: &Reading) -> Result<Option<u64>> {
    let archive = past::Archive::new(hub, reading);
    for (&seq, (id, skip)) in &picture.skipped {
        let retried = archive.retried(seq).await?;
        if retried.is_some() && retry_applied(hub, id, retried == Some(*skip)).await? {
            return Ok(Some(seq));
        }
    }
    Ok(None)
}

const WRITER: &str = "doc.state.event.writer";
async fn owns(hub: &dyn Hub, writer: u64) -> Result<bool> {
    Ok(hub
        .doc_get(WRITER)
        .await?
        .is_some_and(|d| d.revision.0 == writer))
}
async fn check_writer(hub: &dyn Hub, writer: u64) -> Result<()> {
    ensure!(owns(hub, writer).await?, "another writer took over replay");
    Ok(())
}

// Claim a new generation before scanning. Compare it after reading the
// previous row, then CAS that revision. An older writer cannot overwrite
// a correction even when both covered the same last stream place.
async fn restore(
    hub: &dyn Hub,
    delivering: Option<u64>,
    cause: Option<&Message>,
    reading: &Reading,
) -> Result<Picture> {
    let claim = rebuild::claim_writer(hub, Some(&reading.fold)).await?;
    let (writer, epoch) = (claim.revision.0, claim.epoch);
    let starting = cause.is_none();
    let why = match saved::resume(hub, delivering, None, starting, reading).await? {
        Ok(mut picture) => {
            picture.writer = writer;
            picture.epoch = epoch.clone();
            if picture.pending_tail.is_some()
                && repair_partial(hub, &mut picture, &BTreeMap::new(), reading).await?
            {
                "an interrupted last event wrote outside the saved picture".into()
            } else if picture.compare
                && let Some(key) = mend_other(hub, &mut picture, reading).await?
            {
                format!("another build wrote {key} otherwise")
            } else if let Some(build) = builds::ended(hub, &picture, picture.through, false)
                .await?
                .first()
            {
                format!(
                    "build {} has ended, and the saved picture has it running",
                    build.id
                )
            } else {
                return Ok(picture);
            }
        }
        Err(why) => why,
    };
    reading.whole(&why, cause);
    // What made the saved picture unfit can be this delivery, which is not
    // committed yet. Once it is, nothing else would tell.
    saved::discard(hub, &reading.fold).await?;
    let mut picture = Picture {
        writer,
        epoch,
        ..Default::default()
    };
    replay(hub, &mut picture, delivering, None, starting, reading).await?;
    Ok(picture)
}

#[derive(Clone)]
struct Entry {
    at: String,
    msg: Message,
    pending: bool,
    retried: Option<u64>,
}
impl Entry {
    fn can_defer(&self) -> bool {
        self.pending
            && self.retried.is_none()
            && disposition(&self.msg).is_none()
            && Event::new(&self.msg, self.at.clone()).valid()
    }

    fn new(
        seq: u64,
        message: &Value,
        at: String,
        pending: bool,
        retried: Option<u64>,
    ) -> Result<Self> {
        let msg = Message::decode(&serde_json::to_vec(message)?, Place::new(EVENTS, seq))
            .map_err(|cause| anyhow::anyhow!("{} at EVT {seq}: {cause}", entry_key(seq)))?;
        Ok(Self {
            at,
            msg,
            pending,
            retried,
        })
    }

    // As the index has it. `past::entry` also gives one that has moved.
    async fn indexed(hub: &dyn Hub, seq: u64) -> Result<Option<Self>> {
        let Some(doc) = hub.doc_get(&entry_key(seq)).await? else {
            return Ok(None);
        };
        let at = doc.value["at"].as_str().map(str::to_owned);
        Self::new(
            seq,
            wire(&doc.value),
            at.unwrap_or_else(|| utc_stamp(doc.created)),
            doc.value["pending"] == true,
            doc.value["retried_after"].as_u64(),
        )
        .map(Some)
    }
}

fn read_named_doc<'a, T: Send + 'a>(
    hub: &'a dyn Hub,
    key: String,
    tag: T,
) -> futures::future::BoxFuture<'a, hgl_ai_kit::hub::Result<(T, String, Option<Doc>)>> {
    Box::pin(async move {
        let doc = hub.doc_get(&key).await?;
        Ok((tag, key, doc))
    })
}

fn entry_key(seq: u64) -> String {
    format!("doc.state.event.{seq:020}")
}
// Cold NOTE validation uses only the earlier fold. It must not claim
// the writer, index the event or repair any documents.
async fn replay(
    hub: &dyn Hub,
    picture: &mut Picture,
    delivering: Option<u64>,
    before: Option<u64>,
    defer_tail: bool,
    reading: &Reading,
) -> Result<()> {
    let past = past::History::list(hub, reading).await?;
    let mut reads = past.entries(0..before.unwrap_or(u64::MAX)).await?;
    let total = reads.total;
    let mut provisional = None;
    let mut history = Vec::with_capacity(total);
    let mut decisions = BTreeMap::new();
    let mut excluded = BTreeMap::new();
    let mut skipped = BTreeMap::new();
    let mut pending_tail = None;
    reading.step("events read", 0, total).await;
    while let Some(entry) = reads.next().await? {
        // Rebuilds must keep the place of a pending entry in their coverage:
        // it can commit while they prepare and must fence their decision.
        if defer_tail
            && past.last() == Some(entry.msg.place.seq)
            && entry.can_defer()
            && !decisions.contains_key(&entry.msg.env.id)
        {
            pending_tail = Some((entry.msg.place.seq, entry.msg.env.id));
            break;
        }
        let Entry {
            at,
            msg,
            pending,
            retried,
        } = entry;
        let seq = msg.place.seq;
        let applied = !pending || Some(seq) == delivering;
        if applied && let Some((id, outcome)) = disposition(&msg) {
            // A refusal only fences provisional retries of an outstanding
            // skip. It cannot undo a completed unskip or create a new skip.
            if !matches!(outcome, Disposition::Refused)
                || matches!(decisions.get(id), Some((false, _, _)))
            {
                decisions.insert(
                    id.to_owned(),
                    (
                        matches!(outcome, Disposition::Unskip),
                        seq,
                        msg.env.id.clone(),
                    ),
                );
            }
        }
        history.push((at, msg, applied, retried));
        reading.step("events read", history.len(), total).await;
    }
    let mut total = history.len();
    picture.whole = true;
    // Resolve skips before discovering links. An unskip puts the original
    // event at its place, even if its first attempt never committed.
    for (n, (at, msg, applied, retried)) in history.iter_mut().enumerate() {
        reading.step("events checked", n, total).await;
        if let Some((take, skip, id)) = decisions.get(&msg.env.id) {
            // The kit gives the original to handle before recording unskip.
            // A successful retry must also survive a restart in that gap.
            let retry = delivering == Some(msg.place.seq);
            *applied = *take
                || retry
                || (retried.is_some()
                    && retry_applied(hub, &msg.env.id, *retried == Some(*skip)).await?);
            if !take && retry {
                picture.retry_after = Some(*skip);
            }
            if !*applied {
                excluded.insert(msg.env.id.clone(), json!({"id":id,"place":skip}));
                skipped.insert(msg.place.seq, (msg.env.id.clone(), *skip));
            }
            if *applied && !take {
                provisional = provisional.or(Some(msg.place.seq));
            }
        }
        // Older indexes could admit conflicting targets, helper asks, or an
        // `idle` or `mend` that its turn cannot state. Apply the live checks
        // before discovery and the requester fold.
        if *applied
            && (pipeline::is_result(&msg.env.kind)
                || (msg.env.kind == "evt.bridge.turn"
                    && (msg.body.get("idle").is_some() || msg.body.get("mend").is_some()))
                || matches!(msg.env.kind.as_str(), "evt.roles.asked" | "evt.roles.done"))
        {
            let event = Event::new(msg, at.clone());
            if !event.valid() {
                *applied = false;
                excluded.insert(msg.env.id.clone(), event.folded);
            }
        }
    }
    // Only the ordered fold knows which admissions survived binding changes.
    // If it rejects a discovered link, discard the provisional picture and
    // discover again. Each such pass removes at least one event permanently
    // from this replay. No rows are published until the links agree.
    // Only the fold knows the task of a review too. Where that moves a comment
    // that came first, fold once more with the comment's task known from its
    // first event. A pass that changes the events finds those tasks again.
    let mut owners = BTreeMap::new();
    let mut looked = before.is_some() || picture.writer == 0;
    let mut over = BTreeMap::<u64, BTreeSet<(String, String)>>::new();
    let left_out = decisions.iter().filter(|(_, (take, ..))| !take);
    let skipped_ends: BTreeSet<String> = left_out
        .filter_map(|(id, _)| id.strip_prefix(builds::RESULT).map(str::to_owned))
        .collect();
    picture.skipped_ends.clone_from(&skipped_ends);
    loop {
        picture.table.foresee(std::mem::take(&mut owners));
        let mut found = BTreeMap::new();
        let mut heads = pipeline::Heads::default();
        let mut ids = BTreeSet::new();
        for (n, (at, msg, applied, _)) in history.iter().enumerate() {
            reading.step("events searched for links", n, total).await;
            // The fold takes an ID once.
            if ids.insert(msg.env.id.as_str()) && *applied {
                let event = Event::new(msg, at.clone());
                picture.fleet.requests.discover(&event);
                picture.table.discover(&event, &mut heads);
            }
        }
        let mut rediscover = false;
        for (n, (at, msg, applied, _)) in history.iter_mut().enumerate() {
            reading.step("events folded", n, total).await;
            let far = total - n > reading.policy.near;
            if picture.far && !far {
                picture.render(reading).await?;
            }
            picture.far = far;
            picture.entries += 1;
            if *applied {
                let mut event = Event::new(msg, at.clone());
                event.far = far;
                if !picture.fold(hub, &mut event, reading).await? {
                    *applied = false;
                    rediscover |= event.pr().is_some() && event.task().is_some();
                    excluded.insert(msg.env.id.clone(), event.folded);
                    continue;
                }
                for (comment, task) in picture.table.found_owners(&event) {
                    found.entry(comment).or_insert(task);
                }
            } else {
                // Keep the original wire available for the unit's aside.
                picture.pass_over(msg);
                if !excluded.contains_key(&msg.env.id) {
                    picture.unsettled = picture.unsettled.or(Some(msg.place.seq));
                }
            }
        }
        if !rediscover && !found.is_empty() {
            owners = picture.table.foreseen().clone();
            owners.append(&mut found);
        } else if !rediscover {
            // Only the writer adds to the index, and once in a read.
            if std::mem::replace(&mut looked, true) {
                break;
            }
            let last = history.last().map_or(0, |(_, msg, ..)| msg.place.seq);
            let ended = builds::ended(hub, picture, last, true).await?;
            if ended.is_empty() {
                break;
            }
            for build in ended {
                if let Some(msg) = build.taken() {
                    let seq = msg.place.seq;
                    match history.binary_search_by_key(&seq, |(_, m, ..)| m.place.seq) {
                        Err(n) if builds::index(hub, &build.at, msg).await? => {
                            history.insert(n, (build.at.clone(), msg.clone(), true, None));
                            continue;
                        }
                        // Its delivery did not commit yet, and comes again.
                        Ok(n) if !history[n].2 && !excluded.contains_key(&msg.env.id) => continue,
                        _ => {}
                    }
                }
                let place = build.place(&history);
                over.entry(place).or_default().insert((build.at, build.id));
            }
            total = history.len();
        }
        *picture = Picture {
            writer: picture.writer,
            epoch: std::mem::take(&mut picture.epoch),
            retry_after: picture.retry_after,
            // Of a build that ended before every event, all progress is late.
            ended_builds: over
                .get(&0)
                .into_iter()
                .flatten()
                .map(|(_, id)| id.clone())
                .collect(),
            skipped_ends: skipped_ends.clone(),
            over_at: over.clone(),
            whole: true,
            ..Default::default()
        };
    }
    picture.unsettled = picture.unsettled.or(provisional);
    picture.pending_tail = pending_tail;
    picture.skipped = skipped;
    picture.last_excluded = excluded
        .values()
        .max_by_key(|v| v["place"].as_u64())
        .cloned();
    picture.publish_summaries(reading.policy)?;
    if before.is_none() {
        repair_partial(hub, picture, &excluded, reading).await?;
    }
    Ok(())
}

// Replay already replaces keys that still have contributors. A failed
// first write can leave any family (including continuation parts) behind.
// Without hub deletion retain only the required identity, mark it withdrawn
// and hide it from readers until it has a real contributor again.
// Returns true when a sparse picture needs a full fold to repair a row.
async fn repair_partial(
    hub: &dyn Hub,
    picture: &mut Picture,
    excluded: &BTreeMap<String, Value>,
    reading: &Reading,
) -> Result<bool> {
    use futures::{StreamExt, stream};

    for kind in KINDS {
        if picture.pending_tail.is_none() && !picture.retires(kind) {
            continue;
        }
        let keys = hub.doc_keys(&format!("doc.state.{kind}.")).await?;
        let (what, total) = (format!("{kind} documents checked"), keys.len());
        let keys = keys
            .into_iter()
            .enumerate()
            .filter(|(_, key)| {
                !(picture.dirty.contains(key)
                    || picture.whole && picture.docs.contains_key(key)
                    || days::past(key, hub.clock().now(), reading.policy.event_keep_days))
            })
            .collect::<Vec<_>>();
        let parallel = if picture.pending_tail.is_some() {
            reading.policy.index_reads
        } else {
            1
        };
        let requests = keys.into_iter().map(|(n, key)| read_named_doc(hub, key, n));
        let mut reads = stream::iter(requests).buffered(parallel).boxed();
        while let Some(row) = reads.next().await {
            let (n, key, old) = row?;
            reading.step(&what, n, total).await;
            let Some(old) = old else {
                continue;
            };
            // An excluded link can orphan a review with a different
            // folded id. Only withdraw rows covered by this replay.
            let previous = &old.value["folded"];
            let id = text(&previous["id"]);
            let pending = picture.is_pending_fold(previous);
            // A late link can withdraw a row without changing its fold.
            // While delivery is pending, check such rows against the prefix too.
            let withdrawn = old.value["withdrawn"] == true;
            if !picture.whole && (pending || withdrawn && picture.retires(kind)) {
                if picture.docs.contains_key(&key) {
                    picture.dirty.insert(key);
                    continue;
                }
                // A sparse saved picture cannot tell whether this key
                // existed before the interrupted write.
                return Ok(true);
            }
            let covered = picture.whole && picture.would_withdraw(kind, &old.value);
            if covered || pending && !withdrawn {
                picture.withdraw(key, kind, &old.value, excluded.get(id));
            }
        }
    }
    Ok(false)
}

const KINDS: [&str; 9] = [
    "thread", "timeline", "task", "pr", "seat", "host", "unit", "usual", "day",
];

// After another fold wrote: have the next `publish` write each document that is
// not as this one left it. Some: one whose value only a full read finds.
async fn mend_other(
    hub: &dyn Hub,
    picture: &mut Picture,
    reading: &Reading,
) -> Result<Option<String>> {
    use futures::{StreamExt, stream};

    let mut usual: BTreeMap<_, _> = picture
        .usual
        .all(reading.policy.shown, reading.policy.usual_bytes)
        .into_iter()
        .collect();
    for kind in KINDS {
        let prefix = format!("doc.state.{kind}.");
        let mut keys = hub.doc_keys(&prefix).await?;
        // This fold can give one that the other never wrote.
        let there: BTreeSet<_> = keys.iter().map(String::as_str).collect();
        let missing: Vec<_> = picture
            .stored
            .keys()
            .filter(|key| key.starts_with(&prefix) && !there.contains(key.as_str()))
            .filter(|key| !picture.dirty.contains(*key))
            .cloned()
            .collect();
        for key in missing {
            if let Some(doc) = usual.remove(&key) {
                picture.docs.insert(key.clone(), Arc::new(doc));
            }
            if !picture.docs.contains_key(&key) {
                return Ok(Some(key));
            }
            picture.dirty.insert(key);
        }
        // A later reopen and close can make an expired root dirty again.
        // Record every stored part before skipping keys the later events give.
        if kind == "timeline" {
            keys.retain(|key| !picture.timelines.still_stored(key));
        }
        keys.retain(|key| {
            !picture.dirty.contains(key)
                && !days::past(key, hub.clock().now(), reading.policy.event_keep_days)
        });
        let (what, total) = (format!("{kind} documents compared"), keys.len());
        let requests = keys
            .into_iter()
            .enumerate()
            .map(|(n, key)| read_named_doc(hub, key, n));
        let mut reads = stream::iter(requests)
            .buffered(reading.policy.index_reads)
            .boxed();
        while let Some(row) = reads.next().await {
            let (n, key, found) = row?;
            reading.step(&what, n, total).await;
            let Some(found) = found else { continue };
            let known = picture.stored.get(&key);
            if known.is_some_and(|known| *known == saved::mark(&found.value)) {
                continue;
            }
            if let Some(doc) = usual.remove(&key) {
                picture.docs.insert(key.clone(), Arc::new(doc));
            }
            if picture.docs.contains_key(&key) {
                picture.dirty.insert(key);
            } else if known.is_some() || picture.would_withdraw(kind, &found.value) {
                return Ok(Some(key));
            }
        }
    }
    picture.compare = false;
    // The next start need not compare again.
    picture.resave = true;
    Ok(None)
}

impl Picture {
    // Whether a full read that does not give this document withdraws it.
    fn would_withdraw(&self, kind: &str, old: &Value) -> bool {
        let folded = &old["folded"];
        old["withdrawn"] != true
            && self.retires(kind)
            && self
                .ids
                .get(text(&folded["id"]))
                .is_some_and(|seq| folded["place"] == *seq)
    }
    fn is_pending_fold(&self, folded: &Value) -> bool {
        self.pending_tail
            .as_ref()
            .is_some_and(|(seq, id)| folded["place"] == *seq && folded["id"] == id.as_str())
    }

    // A more precise PR link can move a review and its comments even
    // when no event was skipped. Retire obsolete parts in the same pass, and the
    // task that an edit without the pull request had made.
    // A late event can likewise leave a repository with no duration.
    fn retires(&self, kind: &str) -> bool {
        self.last_excluded.is_some() || matches!(kind, "task" | "thread" | "timeline" | "usual")
    }
    fn withdraw(&mut self, key: String, kind: &str, old: &Value, excluded: Option<&Value>) {
        let folded = excluded
            .or(self.last_excluded.as_ref())
            .unwrap_or(&old["folded"])
            .clone();
        let value = if kind == "task" {
            let Some(task) = Task::from_key(&key) else {
                return;
            };
            withdrawn(kind, &task.value(), folded)
        } else {
            withdrawn(kind, old, folded)
        };
        self.publish(key, value);
    }
    // The last event of the picture, as a document names it.
    fn last(&self) -> Option<Value> {
        let (id, place) = self.ids.iter().max_by_key(|(_, place)| **place)?;
        Some(json!({"id":id,"place":place}))
    }
}
fn withdrawn(kind: &str, old: &Value, folded: Value) -> Value {
    let mut v = pick(
        old,
        match kind {
            "host" => &["host"],
            "unit" => &["unit"],
            "usual" => &["repo"],
            "day" => &["day"],
            "pr" => &["repo", "number", "head"],
            "seat" => &[
                "parts", "role", "runtime", "model", "family", "binding", "task",
            ],
            _ => &["repo", "issue", "part"],
        },
    );
    match kind {
        "timeline" | "usual" => v["rows"] = json!([]),
        "day" => v["lines"] = json!([]),
        "pr" => v["closed"] = json!(true),
        "seat" => v["state"] = json!("cleared"),
        _ => {}
    }
    v["withdrawn"] = json!(true);
    v["folded"] = folded;
    v
}

// Whether `old` is of a later event than `through`. A writer indexes an event
// before it writes a document of it. So a place that the index does not have is
// a fault in the document, and the fold replaces it.
async fn newer_fold(hub: &dyn Hub, old: &Value, through: u64) -> Result<bool> {
    let Some(place) = old["folded"]["place"].as_u64().filter(|&p| p > through) else {
        return Ok(false);
    };
    let known = hub.doc_get(&entry_key(place)).await?.is_some()
        || past::Archive::new(hub, &Reading::default())
            .find(place)
            .await?
            .is_some();
    if !known {
        tracing::warn!(place, "a document names an event that state does not have");
    }
    Ok(known)
}

// v2 tasks::keep and coord::publish. Publish the timeline before its task,
// and parts before their count. A restart repairs any interrupted prefix.
async fn publish(
    hub: &dyn Hub,
    picture: &mut Picture,
    reading: &Reading,
    delivering: Option<u64>,
    cause: Option<&Message>,
) -> Result<()> {
    timeline::retain(hub, picture, reading, delivering, cause).await?;
    let mut keys: Vec<_> = picture.dirty.iter().collect();
    keys.sort_by_key(|k| {
        (
            k.starts_with("doc.state.task."),
            std::cmp::Reverse(k.matches('.').count()),
        )
    });
    let total = keys.len();
    for (n, k) in keys.into_iter().enumerate() {
        reading.step("documents compared", n, total).await;
        let new = &picture.docs[k];
        let mut mark = saved::mark(new);
        let old = hub.doc_get(k).await?;
        check_writer(hub, picture.writer).await?;
        match old {
            Some(old) if old.value == **new => {}
            // Its events can be gone. Only one that is new to it changes it.
            Some(old)
                if days::past(k, hub.clock().now(), reading.policy.event_keep_days)
                    && old.value["folded"]["place"].as_u64() >= new["folded"]["place"].as_u64() =>
            {
                mark = saved::mark(&old.value);
            }
            Some(old) => {
                ensure!(
                    picture.is_pending_fold(&old.value["folded"])
                        || !newer_fold(hub, &old.value, picture.through).await?,
                    "newer fold already published"
                );
                hub.doc_update(k, Value::clone(new), old.revision).await?;
            }
            None => {
                hub.doc_create(k, Value::clone(new)).await?;
            }
        }
        picture.stored.insert(k.clone(), mark);
    }
    picture.dirty.clear();
    Ok(())
}

#[derive(Clone, Default)]
pub struct Projector(Arc<Inner>);

#[derive(Default)]
struct Inner {
    slot: Mutex<Option<Picture>>,
    reading: Reading,
    /// When the last save ended, also one that failed.
    saved_at: std::sync::Mutex<Option<hgl_ai_kit::Time>>,
    policy: std::sync::Mutex<(Option<Policy>, bool)>,
    /// Held over a read of the rules, so that an older one cannot replace a newer one.
    refresh: Mutex<()>,
    // What came of the event that was handled before the service took it.
    ahead: std::sync::Mutex<Option<(Place, String, Handled)>>,
}

impl Projector {
    /// Save the picture after each `events` more, however soon that is, in place of the
    /// usual number and time. The rules go before both.
    pub fn saving_every(events: u64) -> Self {
        Self::saving(Reading::default(), events)
    }

    fn saving(mut reading: Reading, events: u64) -> Self {
        reading.policy.save_events = events;
        reading.policy.save_minutes = 0;
        Self(Arc::new(Inner {
            reading,
            ..Default::default()
        }))
    }

    /// Save a picture of at most `bytes` with its points, in place of the usual number. The
    /// rules go before it.
    pub fn within(mut self, bytes: u64) -> Self {
        let inner = Arc::get_mut(&mut self.0).expect("a new projector is not shared");
        inner.reading.policy.picture_bytes = bytes;
        self
    }

    /// How many events this instance has folded, without those that it refused or had already.
    /// A fold of the whole history counts each again.
    pub fn folds(&self) -> u64 {
        self.0.reading.folds()
    }

    /// As [`Projector::saving_every`], for a build whose fold is named `fold`.
    pub fn saving_as(fold: &str, events: u64) -> Self {
        Self::saving(Reading::of(saved::Fold(fold.into())), events)
    }

    /// With the settings of the service: the durations that `doc.state.usual` shows,
    /// and the pace of [`Projector::read_beside`].
    pub fn configured(durations: Shown, beside: BesideReads) -> Self {
        Self::configured_with_attempts(durations, beside, rebuild::Attempts::default())
    }

    fn configured_with_attempts(
        durations: Shown,
        beside: BesideReads,
        attempts: rebuild::Attempts,
    ) -> Self {
        let mut reading = Reading::showing(durations);
        reading.policy.beside = beside;
        reading.policy.attempts = attempts;
        reading.beside_reads = Some(beside);
        Self(Arc::new(Inner {
            reading,
            ..Default::default()
        }))
    }

    /// Show the last `durations` of each step in `doc.state.usual`, in place of
    /// the usual number.
    pub fn showing(durations: Shown) -> Self {
        Self(Arc::new(Inner {
            reading: Reading::showing(durations),
            ..Default::default()
        }))
    }

    /// State the hosts as `version` of `doc.state.host` has them, in place of v1.
    pub fn stating_hosts(version: HostVersion) -> Self {
        Self::default().with_hosts(version)
    }

    fn with_hosts(mut self, version: HostVersion) -> Self {
        let inner = Arc::get_mut(&mut self.0).expect("a new projector is not shared");
        inner.reading.hosts = version;
        self
    }

    // One snapshot for the operation, including its replay, publication and save.
    async fn limits(&self, hub: &dyn Hub, refresh: bool) -> Reading {
        let mut reading = self.0.reading.clone();
        let _one = self.0.refresh.lock().await;
        let (cached, retry) = *self
            .0
            .policy
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let previous = cached.unwrap_or(reading.policy);
        let policy = if refresh || retry || cached.is_none() {
            let (policy, retry) = match Policy::read(hub, reading.policy).await {
                Ok(policy) => {
                    reading.rules_problem(None);
                    (policy, false)
                }
                Err(error) => {
                    tracing::warn!(%error, "keeping previous state operating rules");
                    reading.rules_problem(Some(redact::single_line(&error.to_string(), 256)));
                    (previous, error.is::<HubError>())
                }
            };
            *self
                .0
                .policy
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = (Some(policy), retry);
            policy
        } else {
            previous
        };
        if reading.beside_reads.is_some() || policy.beside != reading.policy.beside {
            reading.beside_reads = Some(policy.beside);
        }
        reading.policy = policy;
        reading.pace(policy.beside);
        reading
    }

    async fn publish_picture(
        hub: &dyn Hub,
        picture: &mut Picture,
        reading: &Reading,
        delivering: Option<u64>,
        cause: Option<&Message>,
    ) -> Result<()> {
        picture.days.refresh(reading.policy, hub.clock().now());
        picture.publish_summaries(reading.policy)?;
        let mut added =
            if picture.usual_limits != Some((reading.policy.shown, reading.policy.usual_bytes)) {
                picture.compare_usual(reading.policy)
            } else {
                Vec::new()
            };
        if !picture.hosts_compared {
            added.extend(picture.compare_hosts(reading.hosts));
        }
        publish(hub, picture, reading, delivering, cause).await?;
        for key in added {
            picture.docs.remove(&key);
        }
        Ok(())
    }

    async fn load(&self, hub: &dyn Hub) -> Result<()> {
        let mut slot = self.0.slot.lock().await;
        let reading = self.limits(hub, true).await;
        let reading = &reading;
        let mut picture = match slot.take() {
            Some(p) if p.writer == 0 => beside::take_over(hub, p, reading).await?,
            _ => restore(hub, None, None, reading).await?,
        };
        Self::publish_picture(hub, &mut picture, reading, None, None).await?;
        picture.resave |= picture.through > picture.saved_through;
        self.save(hub, &mut picture, reading).await;
        *slot = Some(picture);
        Ok(())
    }

    /// Whether a save may begin, for `picture` that has a reason for one or `first`. Each
    /// writes what changed, so they keep a time apart. The first of a process waits for
    /// nothing: a start that read much must not do that again.
    fn is_due(&self, hub: &dyn Hub, picture: &Picture, first: bool, reading: &Reading) -> bool {
        let policy = reading.policy;
        let enough = picture.entries >= picture.saved + policy.save_events;
        let apart = chrono::Duration::minutes(policy.save_minutes as i64);
        (first || picture.resave || enough)
            && self
                .saved_at()
                .is_none_or(|at| hub.clock().now() >= at + apart)
    }
    fn saved_at(&self) -> std::sync::MutexGuard<'_, Option<hgl_ai_kit::Time>> {
        let at = self.0.saved_at.lock();
        at.unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    // A picture that is not saved costs time at the next start, and no more.
    async fn save(&self, hub: &dyn Hub, picture: &mut Picture, reading: &Reading) {
        let due = self.is_due(hub, picture, false, reading);
        self.0.reading.unsettled(picture.unsettled.filter(|_| due));
        if !due || picture.unsettled.is_some() {
            return;
        }
        let failed = saved::save(hub, picture, reading).await.err();
        *self.saved_at() = Some(hub.clock().now());
        // Also after a failure: the next try is as many events later.
        picture.saved = picture.entries;
        if failed.is_none() {
            picture.saved_through = picture.through;
        }
        picture.resave = false;
        self.0.reading.saved(failed.map(|e| e.to_string()));
    }

    // Whether the event is folded onto the picture as it is, with no more read.
    fn follows(p: &Picture, msg: &Message) -> bool {
        let event = Event::new(msg, String::new());
        msg.place.seq > p.through
            && p.pending_tail
                .as_ref()
                .is_none_or(|(seq, _)| *seq == msg.place.seq)
            && disposition(msg).is_none()
            && p.fleet.requests.late_source(&event).is_none()
            && !p.table.needs_discovery(&event)
            && p.finds_comment(&event).is_none()
            && p.finds_owners(msg).is_empty()
    }

    /// Handle an event that needs more than one fold before the service takes
    /// it, since the service answers no request, and no health, while it
    /// handles an event. [`Unit::handle`] then gives what came of it.
    async fn ahead(&self, hub: &dyn Hub, d: &Delivery) {
        let Ok(msg) = &d.message else { return };
        if !Event::new(msg, String::new()).valid() {
            return;
        }
        // One that lost the writer is left to the kit. Ahead, this instance
        // would take a rebuild and put it off, which the other can do now.
        let writer = {
            let slot = self.0.slot.lock().await;
            if let Some(p) = slot.as_ref().filter(|p| Self::follows(p, msg)) {
                // Even an ordinary heartbeat can see extended retention.
                // Decide under hold, using the same rules read as publication.
                if !p.timelines.has_expired() {
                    return;
                }
                Some(p.writer)
            } else {
                None
            }
        };
        if let Some(writer) = writer
            && !matches!(owns(hub, writer).await, Ok(true))
        {
            return;
        }
        // The kit can have set it aside, and decides on it first.
        let held = format!("doc.state.stuck.{}", msg.env.id);
        if !matches!(hub.doc_get(&held).await, Ok(None)) {
            return;
        }
        let _busy = self.0.reading.hold();
        let clock = hub.clock();
        let handled = {
            let mut work = Box::pin(self.take(hub, msg));
            loop {
                // Well within the time after which the hub gives it again.
                let again = clock.now() + chrono::Duration::minutes(1);
                tokio::select! {
                    handled = &mut work => break handled,
                    () = clock.until(again) => {
                        // One that comes again is only read again.
                        let _ = d.in_progress().await;
                    }
                }
            }
        };
        let done = (msg.place.clone(), msg.env.id.clone(), handled);
        *self.ahead_of() = Some(done);
    }
    fn ahead_of(&self) -> std::sync::MutexGuard<'_, Option<(Place, String, Handled)>> {
        let ahead = self.0.ahead.lock();
        ahead.unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    async fn take(&self, hub: &dyn Hub, msg: &Message) -> Handled {
        let done = self.apply(hub, msg).await;
        self.0.reading.folded();
        let e = match done {
            Ok(handled) => return handled,
            Err(e) => e,
        };
        let id = &msg.env.id;
        // The kit has a message aside while an `unskip` gives it, and answers
        // that request once. The stream's own delivery is tried again.
        let way = match hub.doc_get(&format!("doc.state.aside.{id}")).await {
            Ok(Some(_)) => format!(
                "it stays aside until a new request, \
                 `hgl-ai state override unskip {id} --reason TEXT`, is done"
            ),
            Ok(None) => format!(
                "it is tried again, and `hgl-ai state override skip {id} --reason TEXT` \
                 goes on without it"
            ),
            Err(_) => "`hgl-ai state override` lists the ways past it".into(),
        };
        Handled::Stuck(format!("{e}; {way}"))
    }

    async fn apply(&self, hub: &dyn Hub, msg: &Message) -> Result<Handled> {
        let mut slot = self.0.slot.lock().await;
        let reading = self.limits(hub, msg.env.kind == "evt.rules.changed").await;
        let reading = &reading;
        if let Some(picture) = slot.as_mut() {
            picture.trim_points(reading.policy.points);
        }
        if has_note_evidence(msg) {
            let e = Event::new(msg, String::new());
            let mut prefix = Picture::default();
            let prior = match slot.as_ref() {
                Some(p) if p.through < msg.place.seq && owns(hub, p.writer).await? => p,
                _ => {
                    let before = Some(msg.place.seq);
                    match saved::resume(hub, None, before, false, reading).await? {
                        Ok(p) => prefix = p,
                        Err(why) => {
                            reading.whole(&why, Some(msg));
                            replay(hub, &mut prefix, None, before, false, reading).await?;
                        }
                    }
                    &prefix
                }
            };
            if prior.admissions(&e).is_none() {
                return Ok(Handled::Refused(
                    "inconsistent or ambiguous NOTE evidence".into(),
                ));
            }
        }
        let key = entry_key(msg.place.seq);
        // Startup may have folded and saved this commit before the kit got
        // its acknowledgement. A conflicting create would read the key again.
        if let Some(p) = slot.as_ref()
            && p.through == msg.place.seq
            && msg.place.stream == EVENTS
            && p.ids.get(&msg.env.id) == Some(&p.through)
            && !p.skipped.contains_key(&p.through)
            && p.pending_tail.is_none()
            && p.retry_after.is_none()
            && p.unsettled.is_none()
            && disposition(msg).is_none()
            && let Some(saved) = hub.doc_get(&key).await?
            && saved.value["pending"].is_null()
            && saved.value["retried_after"].is_null()
            && *wire(&saved.value) == msg.to_json()
            && owns(hub, p.writer).await?
        {
            return Ok(Handled::Done);
        }
        // One that comes again can have moved to a part, and then has no key to conflict
        // with. What came after this picture is still in the index while this is the writer.
        let archive = past::Archive::new(hub, reading);
        let again = slot.as_ref().is_none_or(|p| msg.place.seq <= p.through);
        let mut moved = if again {
            archive.known(msg.place.seq).await?
        } else {
            None
        };
        // Keep the time at which the hub took the event from the first write
        // on. State can handle a backlog long after that.
        let mut entry = json!({"message":msg.to_json(),"pending":true});
        if let Some(taken) = msg.accepted_at() {
            entry["at"] = json!(utc_stamp(taken));
        }
        let (mut created, mut saved) = (false, None);
        if moved.is_none() {
            created = match hub.doc_create(&key, entry).await {
                Ok(_) => true,
                Err(HubError::Conflict { .. }) => false,
                Err(err) => return Err(err.into()),
            };
            saved = hub.doc_get(&key).await?;
            if saved.is_none() {
                // Another writer moved it after the conflict.
                moved = archive.known(msg.place.seq).await?;
            }
        }
        let writes = match slot.as_ref() {
            Some(previous) => owns(hub, previous.writer).await?,
            None => false,
        };
        if !writes {
            *slot = None;
        }
        // Another writer can have moved it before the key was made, or the last delete of
        // one before this writer was still to come.
        if (again || !writes) && saved.as_ref().is_some_and(|d| d.value["pending"] == true) {
            moved = archive.known(msg.place.seq).await?;
        }
        let (known, at, pending, revision) = match (moved, saved) {
            (Some(moved), _) => {
                created = false;
                (moved.msg.to_json(), moved.at, false, None)
            }
            (None, saved) => {
                let saved = saved.context("missing event")?;
                // An entry without it has the time of its index write, as on a replay.
                let at = saved.value["at"].as_str().map(str::to_owned);
                (
                    wire(&saved.value).clone(),
                    at.unwrap_or_else(|| utc_stamp(saved.created)),
                    saved.value["pending"] == true,
                    Some(saved.revision),
                )
            }
        };
        ensure!(
            known == msg.to_json(),
            "EVT place reused by a different event"
        );
        let mut e = Event::new(msg, at);
        let appends = |p: &Picture| match &p.pending_tail {
            Some((seq, _)) => *seq == msg.place.seq && pending,
            None => created,
        };
        let next = match slot.take() {
            Some(mut p) if appends(&p) && Self::follows(&p, msg) => {
                p.pending_tail = None;
                ensure!(
                    p.fold(hub, &mut e, reading).await?,
                    "NOTE evidence changed after validation"
                );
                p.entries += 1;
                Some(p)
            }
            Some(p) if appends(&p) && msg.place.seq > p.through && disposition(msg).is_none() => {
                late::relink(hub, p, msg, reading).await?
            }
            _ => None,
        };
        let mut picture = match next {
            Some(p) => p,
            None => restore(hub, Some(msg.place.seq), Some(msg), reading).await?,
        };
        Self::publish_picture(hub, &mut picture, reading, Some(msg.place.seq), Some(msg)).await?;
        let retry = picture.retry_after.take();
        // It changes what earlier events mean, in each fold.
        let unfit = retry.is_some() || disposition(msg).is_some();
        // Before the commit, and also where an earlier delivery made that and was
        // then cut short: no delivery is done without it.
        if unfit {
            rebuild::begin_epoch(hub, &reading.fold, &mut picture).await?;
        }
        if pending || retry.is_some() {
            check_writer(hub, picture.writer).await?;
            let entry = json!({"message":msg.to_json(),"at":e.at,"retried_after":retry});
            match revision {
                Some(revision) => hub.doc_update(&key, entry, revision).await?,
                // It has moved. From now on the index counts for it again.
                None => {
                    archive.again(msg.place.seq).await?;
                    hub.doc_create(&key, entry).await?
                }
            };
        }
        // A successor can have scanned our pending entry while its
        // commit was in flight and restored the pre-delivery picture.
        if !owns(hub, picture.writer).await? {
            // During an unskip the kit cannot mark this attempt given
            // until we return Done. Include it in our own takeover replay.
            picture = restore(hub, retry.map(|_| msg.place.seq), Some(msg), reading).await?;
            picture.retry_after = None;
            // The successor can have saved a picture from before the commit.
            if unfit {
                rebuild::begin_epoch(hub, &reading.fold, &mut picture).await?;
            }
            Self::publish_picture(
                hub,
                &mut picture,
                reading,
                retry.map(|_| msg.place.seq),
                Some(msg),
            )
            .await?;
            check_writer(hub, picture.writer).await?;
        }
        self.save(hub, &mut picture, reading).await;
        *slot = Some(picture);
        Ok(Handled::Done)
    }
    async fn rebuild(&self, hub: &dyn Hub, req: &Message, ov: &Override) -> Result<Changed> {
        let mut guard = self.0.slot.lock().await;
        *guard = None;
        let reading = self.limits(hub, true).await;
        rebuild::run(hub, req, ov, &reading).await
    }
}
#[async_trait::async_trait]
impl Unit for Projector {
    async fn checks(&self, _ctx: &Ctx) -> Vec<Check> {
        self.0.reading.checks()
    }
    async fn handle(&self, ctx: &Ctx, msg: &Message) -> Handled {
        let ahead = self.ahead_of().take();
        if let Some((_, _, handled)) =
            ahead.filter(|(place, id, _)| *place == msg.place && *id == msg.env.id)
        {
            return handled;
        }
        // Events wait for the end of the reading, so this is an unskip. To
        // wait for it here would keep health from its answer.
        if self.0.reading.busy() {
            return Handled::Stuck(format!(
                "state still reads its history: once its health has no warning of `picture`, \
                 ask again with `hgl-ai state override unskip {} --reason TEXT`",
                msg.env.id
            ));
        }
        if !Event::new(msg, String::new()).valid() {
            return Handled::Refused("invalid event".into());
        }
        self.take(ctx.hub.as_ref(), msg).await
    }
    async fn way_or_later(&self, ctx: &Ctx, req: &Message, ov: &Override) -> Option<WayOutcome> {
        // One that is refused anyway need not wait.
        let version = format!("override.state.v{}", req.env.v);
        if !schema::accepts(&version, &req.body) {
            return Some(WayOutcome::Refused("invalid rebuild".into()));
        }
        if self.0.reading.busy() {
            return None;
        }
        // The service returns this delivery with its retry delay. No refusal
        // or override record is written for an uncertain operation.
        match self.rebuild(ctx.hub.as_ref(), req, ov).await {
            Ok(c) => Some(WayOutcome::Done(c)),
            Err(e) if e.is::<HubError>() => None,
            Err(e) => Some(WayOutcome::Refused(e.to_string())),
        }
    }
    async fn way(&self, ctx: &Ctx, req: &Message, ov: &Override) -> WayOutcome {
        // Direct callers have no delivery to return. Wait a redelivery interval
        // outside the writer lock before asking again under the same ID.
        let clock = ctx.hub.clock();
        loop {
            if let Some(answer) = self.way_or_later(ctx, req, ov).await {
                return answer;
            }
            let wait = chrono::Duration::from_std(hgl_ai_kit::hub::nats::ACK_WAIT).unwrap();
            clock.until(clock.now() + wait).await;
        }
    }
}
pub async fn start(hub: Arc<dyn Hub>) -> hgl_ai_kit::hub::Result<hgl_ai_kit::Running> {
    start_with(hub, Projector::default()).await
}
/// The service answers its health from the start on. This returns once the picture is
/// read and interrupted writes are repaired, also on a quiet stream. No event is taken
/// before that, and `up` is published only then: a start that fails gives none, also
/// where the consumer of the events does not open.
pub async fn start_with(
    hub: Arc<dyn Hub>,
    projector: Projector,
) -> hgl_ai_kit::hub::Result<hgl_ai_kit::Running> {
    let (running, gate) = listen(hub.clone(), &projector, false).await?;
    let start = async {
        projector.load(hub.as_ref()).await.map_err(start_error)?;
        open_listener(hub.as_ref(), &projector, &gate).await
    };
    if let Err(e) = start.await {
        let _ = running.stop().await;
        return Err(e);
    }
    Ok(running)
}

async fn listen(
    hub: Arc<dyn Hub>,
    projector: &Projector,
    standby: bool,
) -> hgl_ai_kit::hub::Result<(hgl_ai_kit::Running, reading::Gate)> {
    projector.0.reading.begin(hub.clock(), standby);
    let (gated, gate) = reading::gate(hub, projector.clone(), standby);
    let running = Service::new("state", env!("CARGO_PKG_VERSION"), gated)
        .consume(&schema::events())
        .override_versions(&[1, 2])
        .ways(command::WAYS)
        .start(projector.clone())
        .await?;
    Ok((running, gate))
}

async fn open_listener(
    hub: &dyn Hub,
    projector: &Projector,
    gate: &reading::Gate,
) -> hgl_ai_kit::hub::Result<()> {
    projector.0.reading.end();
    gate.open(hub).await
}
fn start_error(e: anyhow::Error) -> HubError {
    e.downcast::<HubError>()
        .unwrap_or_else(|e| HubError::Invalid(e.to_string()))
}

#[tokio::test]
async fn a_full_read_renders_a_task_once() {
    let (bus, _) = hgl_ai_kit::hub::memory::MemoryHub::scripted();
    let hub: Arc<dyn Hub> = Arc::new(bus.connect("state"));
    bus.connect("rules")
        .doc_create("doc.rules.rules", json!({"state":{"near":1}}))
        .await
        .unwrap();
    let ctx = Ctx {
        unit: "state".into(),
        hub: hub.clone(),
    };
    let task = |issue| Task {
        repo: "demo".into(),
        issue,
    };
    let event = |seq: u64, issue: u64| {
        let mut v: Value = serde_json::from_str(include_str!(
            "../../../contracts/forge/evt.forge.issue.v1.examples/ok/opened.json"
        ))
        .unwrap();
        v["env"]["id"] = json!(format!("event-{seq}"));
        v["env"]["about"] = json!({"repo":"demo","issue":issue});
        v["body"]["number"] = json!(issue);
        let wire = serde_json::to_vec(&v).unwrap();
        Message::decode(&wire, Place::new(EVENTS, seq)).unwrap()
    };
    let renders = async |p: &Projector| {
        let slot = p.0.slot.lock().await;
        slot.as_ref().unwrap().work[&task(1)].renders
    };
    let live = Projector::default();
    for seq in 1..=20 {
        assert_eq!(live.handle(&ctx, &event(seq, 1)).await, Handled::Done);
    }
    // The last event is near the end, and of another task.
    assert_eq!(live.handle(&ctx, &event(21, 2)).await, Handled::Done);
    assert_eq!(renders(&live).await, 20);
    let whole = Projector::saving_as("another", 1_000);
    whole.load(hub.as_ref()).await.unwrap();
    assert_eq!(renders(&whole).await, 1);
}

// A comment whose creation state has seen is no guess, also once it is deleted.
#[tokio::test]
async fn a_late_edit_of_a_deleted_issue_comment_keeps_no_guess() {
    let (bus, _) = hgl_ai_kit::hub::memory::MemoryHub::scripted();
    let ctx = Ctx {
        unit: "state".into(),
        hub: Arc::new(bus.connect("state")),
    };
    let event = |seq: u64, kind: &str, id: u64| {
        macro_rules! example {
            ($name:literal) => {
                include_str!(concat!(
                    "../../../contracts/forge/evt.forge.comment.v1.examples/ok/",
                    $name
                ))
            };
        }
        let text = match kind {
            "comment-created" => example!("created-with-text.json"),
            "comment-edited" => example!("edited-reply.json"),
            _ => example!("deleted.json"),
        };
        let mut v: Value = serde_json::from_str(text).unwrap();
        v["env"]["id"] = json!(format!("event-{seq}"));
        v["env"]["about"] = json!({"repo":"demo","issue":17});
        v["body"]["number"] = json!(17);
        v["body"]["comment"] = json!(id);
        let wire = serde_json::to_vec(&v).unwrap();
        Message::decode(&wire, Place::new(EVENTS, seq)).unwrap()
    };
    let (created, edited, deleted) = ("comment-created", "comment-edited", "comment-deleted");
    let p = Projector::default();
    let mut seq = 0;
    for (id, kinds, guesses) in [
        (501, vec![created, deleted, edited, deleted, edited], 0),
        // The creation comes last, and settles the guess.
        (502, vec![edited, created, deleted, edited], 0),
        (503, vec![deleted, created, deleted, edited], 0),
        (504, vec![edited, edited], 1),
    ] {
        for kind in kinds {
            seq += 1;
            let handled = p.handle(&ctx, &event(seq, kind, id)).await;
            assert_eq!(handled, Handled::Done, "{kind} {id}");
        }
        let slot = p.0.slot.lock().await;
        let picture = slot.as_ref().unwrap();
        assert_eq!(picture.guesses.len(), guesses, "{id}");
        assert_eq!(picture.points.len(), guesses, "{id}");
    }
}
