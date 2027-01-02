//! What the page shows: the documents as the hub has them, followed live. The feed holds
//! each document as its unit wrote it, with secrets masked and malformed usual-duration rows
//! skipped. It derives which test run was the first of a task ([`crate::first`]), and up to
//! which commit each main is tested ([`crate::mains`]).

use std::{
    collections::{BTreeMap, BTreeSet, HashMap, VecDeque},
    sync::{Arc, LazyLock, Mutex, MutexGuard, PoisonError},
};

use futures::StreamExt;
use hgl_ai_kit::{
    Check, Doc, Hub, HubError, Place, Time,
    clock::{parse_stamp, utc_stamp},
    hub::EVENTS,
    redact::{redact, single_line},
};
use hmac::{Hmac, Mac};
use ring::rand::{SecureRandom, SystemRandom};
use serde_json::{Map, Value, json};
use sha2::Sha256;
use tokio::sync::watch;

use crate::{
    first::{self, First, Tests},
    landings::{LANDED, Landings},
    mains::{self, Mains},
    schema,
    settings::{Limits, Live, RULES, Settings},
};

/// What is asked for at each check that the hub answers. The console may read it.
const PROBE: &str = "doc.state.task.>";

/// Documents that the feed follows: every one under `of`, or the one of that name.
#[derive(Clone, Copy, Debug)]
pub struct Source {
    pub of: &'static str,
    pub contract: &'static str,
    /// The version before it, where a unit can still write that one. A document does not
    /// say its version.
    before: Option<&'static str>,
    /// The only fields that the page is given, where it does not need the whole. A dot
    /// goes into an object. A document with none of them is not shown.
    fields: &'static [&'static str],
    /// The fields that no page is given, wherever they stand in the document.
    without: &'static [&'static str],
    /// A build or a run: live work and the last few finished on each host.
    until_ended: bool,
}

const fn all(of: &'static str, contract: &'static str, fields: &'static [&'static str]) -> Source {
    let until_ended = false;
    Source {
        of,
        contract,
        before: None,
        fields,
        without: &[],
        until_ended,
    }
}

const fn live(of: &'static str, contract: &'static str, fields: &'static [&'static str]) -> Source {
    Source {
        until_ended: true,
        ..all(of, contract, fields)
    }
}

/// Who gave an answer or said a message: the name of a login.
pub(crate) const LOGIN: &[&str] = &["user", "handle"];

/// Where the services of each unit say that they run.
const ALIVE: &[&str] = include!(concat!(env!("OUT_DIR"), "/alive.rs"));

/// The owner's threads: the questions, and what the deputy proposed.
const ASKED: &str = "doc.owner.thread.";

pub fn sources() -> impl Iterator<Item = Source> {
    let alive = ALIVE.iter().map(|of| all(of, "alive.v1", &[]));
    SOURCES.into_iter().chain(alive)
}

const SOURCES: [Source; 21] = [
    all("doc.state.task.", "doc.state.task.v1", &[]),
    // The issue's title alone, of a task's whole text.
    all(
        "doc.state.thread.",
        "doc.state.thread.v2",
        &["issue_text.title"],
    ),
    all(
        RULES,
        "doc.rules.v2",
        &[
            "queue_priority",
            "repos",
            "start_labels",
            "freezes",
            "tasks_in_hand",
            "schedules",
            "screen_rules",
            "stall_limits",
            "triage",
            "fleet.open_prs",
            "fleet.nightly_repos",
            "fleet.feature_intake",
            "fleet.idle_intake_minutes",
            "fleet.priority_idle_minutes",
            "fleet.status_post_every",
            "fleet.builder_drains",
            "ways",
            "powers",
            "wakes",
            // It is there wherever there is a deputy.
            "deputy.host",
            "deputy.name",
            "deputy.limits",
            // The menu of the chat, each row with its accounts, which say whether it is free.
            "deputy.models",
            "deputy.default",
        ],
    ),
    // The control seats. The page says of the one that answers a thread what it does now.
    all(
        "doc.state.seat.control.",
        "doc.state.seat.v2",
        &["role", "state", "turn", "held", "activity"],
    ),
    // Of a worker its present turn alone, which is there only while it runs.
    all("doc.state.seat.worker.", "doc.state.seat.v2", &["turn"]),
    // State's setting `host_version` says which of the two it writes.
    Source {
        before: Some("doc.state.host.v1"),
        ..all("doc.state.host.", "doc.state.host.v2", &["host", "units"])
    },
    // How long each step of a task usually takes, by repository.
    all("doc.state.usual.", "doc.state.usual.v1", &["rows"]),
    all("doc.deploy.host.", "doc.deploy.host.v1", &["units"]),
    live(
        first::BUILD,
        "doc.builder.build.v2",
        &[
            "id",
            "repo",
            "unit",
            "purpose",
            "issue",
            "host",
            "platform",
            "arch",
            "status",
            "reason",
            "started_at",
            "ended_at",
            "steps",
            "total_steps",
            "queue_position",
            "test_plan",
        ],
        // One of a fixed main has a version of its own, as its run has (`Source::contract_of`).
    ),
    live(
        first::RUN,
        // A record does not say its version. The second accepts each good one of the first.
        "doc.tester.run.v2",
        &[
            "id",
            "repo",
            "unit",
            "purpose",
            "kind",
            "issue",
            "host",
            "platform",
            "arch",
            "status",
            "reason",
            "started_at",
            "ended_at",
            "steps",
            "total_steps",
            "queue_position",
            "build",
        ],
    ),
    // Its questions, and the answers with what came of them.
    // Not who gave them: reading needs no sign-in, and that is the name of a login.
    Source {
        without: LOGIN,
        ..all(ASKED, "doc.owner.thread.v1", &[])
    },
    // One document: how each act of the deputy did by its cards.
    all("doc.owner.acts", "doc.owner.acts.v1", &["rows"]),
    // One document: how often each row of the rules' `wakes` counted, by day, and the
    // longest wait in force. The rest of it is the notifier's own.
    all(
        "doc.notifier.wakes",
        "doc.notifier.wakes.v1",
        &["days", "most_minutes"],
    ),
    // The turns of each day. The page shows the deputy's (named in the rules) and triage's.
    all("doc.usage.seat.", "doc.usage.seat.v1", &["days"]),
    all(
        "doc.usage.account.",
        "doc.usage.account.v1",
        &[
            "runtime",
            "account",
            "login",
            "label",
            "host",
            "plan",
            "observed_at",
            "buckets",
            "exhaustion",
            "limit_reached",
            "forecast",
            "replaced_by",
        ],
    ),
    all("doc.usage.host.", "doc.usage.host.v1", &["host"]),
    all(
        "doc.builder.resources.",
        "doc.builder.resources.v1",
        &["host", "used", "waiting", "in_force.figures"],
    ),
    all(
        "doc.tester.resources.",
        "doc.tester.resources.v1",
        &["host", "used", "waiting", "in_force.figures"],
    ),
    all("doc.bridge.load.", "doc.bridge.load.v1", &[]),
    // One document: whether each account gets work now, and if not why.
    all(
        "doc.coordinator.accounts",
        "doc.coordinator.accounts.v1",
        &["accounts"],
    ),
    // One document per open item the coordinator holds: what it waits for, who owes it, until when.
    all("doc.coordinator.wait.", "wait.v1", &[]),
];

impl Source {
    fn holds(&self, name: &str) -> bool {
        match self.of.ends_with('.') {
            true => name.starts_with(self.of),
            false => name == self.of,
        }
    }

    /// The contract that `value`, a document of this source, has to be as.
    pub fn contract_of(&self, value: &Value) -> &'static str {
        mains::contract(self.of, value).unwrap_or(self.contract)
    }

    /// The document as the page has it. `Ok(None)`: it is no longer there.
    pub fn read(&self, mut value: Value) -> Result<Option<Value>, String> {
        if value.is_null() || value["withdrawn"] == true {
            return Ok(None);
        }
        let contract = self.contract_of(&value);
        let mut versions = [Some(contract), self.before].into_iter().flatten();
        if !versions.any(|id| validate(id, &mut value)) {
            return Err(format!("not {contract}"));
        }
        let mut value = match self.fields {
            [] => value,
            fields => pick(&value, fields),
        };
        leave_out(&mut value, self.without);
        mask_doc(contract, &mut value);
        Ok((value != json!({})).then_some(value))
    }
}

fn validate(contract: &str, value: &mut Value) -> bool {
    if contract == "wait.v1" {
        let one_key = |field: &str| {
            value
                .get(field)
                .and_then(Value::as_object)
                .is_some_and(|m| m.len() == 1)
        };
        if !one_key("item") || !one_key("owed_by") {
            return false;
        }
    }
    if contract == "doc.state.usual.v1"
        && let Some(rows) = value.get_mut("rows").and_then(Value::as_array_mut)
    {
        rows.retain(|row| {
            schema::accepts_at(contract, "#/properties/rows/items", row)
                && row["recent_s"].as_array().is_some_and(|recent| {
                    !recent.is_empty() && row["count"].as_u64() == Some(recent.len() as u64)
                })
        });
        let mut seen = BTreeSet::new();
        if !rows.iter().all(|row| {
            seen.insert((
                row["state"].as_str(),
                row["for"].as_str(),
                row["unit"].as_str(),
            ))
        }) {
            return false;
        }
    }
    schema::accepts(contract, value)
}

/// `value` as its contract has it, with known secrets masked.
pub fn read(contract: &str, mut value: Value) -> Result<Value, String> {
    if !validate(contract, &mut value) {
        return Err(format!("not {contract}"));
    }
    mask_doc(contract, &mut value);
    Ok(value)
}

fn pick(value: &Value, fields: &[&str]) -> Value {
    let mut out = json!({});
    for field in fields {
        let path = || field.split('.');
        if let Some(found) = path().try_fold(value, |v, key| v.get(key)) {
            *path().fold(&mut out, |v, key| &mut v[key]) = found.clone();
        }
    }
    out
}

/// What a proposal's card `shows` stays whole: a rule can have a field of such a name, and the
/// owner sees all that a tap changes.
pub(crate) fn leave_out(v: &mut Value, names: &[&str]) {
    match v {
        Value::Object(m) => {
            m.retain(|name, _| !names.contains(&name.as_str()));
            (m.iter_mut().filter(|(name, _)| *name != "shows"))
                .for_each(|(_, v)| leave_out(v, names));
        }
        Value::Array(a) => a.iter_mut().for_each(|v| leave_out(v, names)),
        _ => {}
    }
}

/// Process-local key for stable masked map keys: the same original key maps to the same
/// `[redacted]#<tag>` across `/api/live` and `/api/ways` without exposing an offline hash oracle.
static KEY_SALT: LazyLock<[u8; 32]> = LazyLock::new(|| {
    let mut key = [0u8; 32];
    let rng = SystemRandom::new();
    rng.fill(&mut key).expect("system randomness");
    key
});

/// Stable masked form of an object key. Keys untouched by `redact` stay as they are; a key that
/// `redact` changes gets a keyed digest suffix so distinct redacted keys keep stable identities
/// across responses regardless of which other keys are present.
pub fn mask_key(key: &str) -> String {
    let masked = redact(key);
    if masked == key {
        return masked;
    }
    let mut mac = <Hmac<Sha256> as Mac>::new_from_slice(KEY_SALT.as_slice())
        .expect("HMAC takes any key length");
    mac.update(key.as_bytes());
    let tag = hex::encode(&mac.finalize().into_bytes()[..6]);
    format!("{masked}#{tag}")
}

fn mask_doc(contract: &str, value: &mut Value) {
    match contract {
        "doc.rules.v2" => mask_repo_lists(value),
        "doc.state.task.v1"
        | "doc.builder.build.v2"
        | "doc.builder.build.v5"
        | "doc.tester.run.v2"
        | "doc.tester.run.v3" => {
            if let Some(Value::String(repo)) = value.get_mut("repo") {
                *repo = mask_key(repo);
            }
        }
        _ => {}
    }
    mask(value);
}

/// Repository lists in `doc.rules.v2` share identity with repository-keyed maps
/// (`fleet.open_prs`, `freezes`, `start_labels`), so both use [`mask_key`].
fn mask_repo_lists(value: &mut Value) {
    let mask_list = |slot: Option<&mut Value>| {
        if let Some(Value::Array(items)) = slot {
            for item in items {
                if let Value::String(s) = item {
                    *s = mask_key(s);
                }
            }
        }
    };
    mask_list(value.get_mut("repos"));
    mask_list(value.get_mut("queue_priority"));
    if let Some(fleet) = value.get_mut("fleet") {
        mask_list(fleet.get_mut("nightly_repos"));
    }
    if let Some(triage) = value.get_mut("triage") {
        mask_list(triage.get_mut("repos"));
    }
}

pub(crate) fn mask(v: &mut Value) {
    match v {
        Value::Object(m) => {
            if m.keys().any(|k| redact(k) != k.as_str()) {
                let old = std::mem::take(m);
                let mut masked_keys = Vec::new();
                for (k, mut v) in old {
                    mask(&mut v);
                    let masked = mask_key(&k);
                    if masked == k {
                        m.insert(k, v);
                    } else {
                        masked_keys.push((masked, v));
                    }
                }
                for (masked, v) in masked_keys {
                    let key = if !m.contains_key(&masked) {
                        masked
                    } else {
                        (2usize..)
                            .map(|n| format!("{masked}#{n}"))
                            .find(|candidate| !m.contains_key(candidate))
                            .expect("unbounded range")
                    };
                    m.insert(key, v);
                }
            } else {
                m.values_mut().for_each(mask);
            }
        }
        Value::Array(a) => a.iter_mut().for_each(mask),
        Value::String(s) => *s = redact(s),
        _ => {}
    }
}

const RECENT_ACTIVITY: usize = 5;

struct Entry {
    value: Value,
    summary: Option<Value>,
}

impl Entry {
    fn shown(&self, summaries: bool) -> &Value {
        if summaries {
            self.summary.as_ref().unwrap_or(&self.value)
        } else {
            &self.value
        }
    }
}

/// Keep message identity and delivery state for chat, and the words for a separate read.
fn summary(value: &Value) -> Value {
    let mut brief = value.clone();
    for message in brief
        .get_mut("messages")
        .and_then(Value::as_array_mut)
        .into_iter()
        .flatten()
    {
        if let Some(fields) = message.as_object_mut()
            && let Some(Value::String(body)) = fields.remove("body")
            && (body == "closed" && value["state"] == "closed"
                || value["decisions"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(|d| d["id"].as_str())
                    .any(|id| body.starts_with(&format!("Decision {id}"))))
        {
            fields.insert("record".into(), true.into());
        }
    }
    brief
}

type Evicted = BTreeMap<(String, String), Entry>;

#[derive(Default)]
struct State {
    at: u64,
    docs: BTreeMap<String, Entry>,
    /// Ended records evicted for each source and host, by end and name; the latest returns first.
    reserve: BTreeMap<(&'static str, String), Evicted>,
    changes: VecDeque<(u64, String)>,
    /// Readers before this change must start again.
    discarded: u64,
    archive: u64,
    /// Each source: `None` once it is read whole and followed, else why not. And the check
    /// of the hub, under what it asks for.
    sources: BTreeMap<&'static str, Option<String>>,
    /// The documents that are not as their contract has them. They are not shown.
    refused: BTreeSet<String>,
    lost: Option<Time>,
    shown: Settings,
    limits: Limits,
    /// When any of the four fields before this one last changed.
    status_at: u64,
    /// When the landed window last grew, so older tasks can be sent to open pages.
    landed_at: u64,
    tests: Tests,
    /// The first tests, once every build and run is read: before, a later one can look first.
    firsts: Option<Vec<First>>,
    firsts_at: u64,
    mains: Mains,
    /// `None`: not read yet.
    landings: Option<Landings>,
    /// What the page is told of each main, once every build and run is read: before, one that
    /// failed can be missing.
    tested: Option<Vec<Value>>,
    tested_at: u64,
}

impl State {
    fn set_rules(&mut self, live: &Live, console: Value, at: u64) -> bool {
        let (settings, limits) = live.set_rules(console);
        let first_days_changed = self.limits.first_days != limits.first_days;
        if first_days_changed {
            self.firsts_at = at;
            self.status_at = at;
        }
        self.limits = limits;
        if self.shown == settings {
            return first_days_changed;
        }
        if self.shown.tuning.landed_hours < settings.tuning.landed_hours {
            self.landed_at = at;
        }
        self.shown = settings;
        self.trim();
        self.status_at = at;
        true
    }

    fn trim(&mut self) {
        while self.changes.len() > self.shown.tuning.feed_changes as usize {
            self.discarded = self.changes.pop_front().unwrap().0;
        }
    }

    fn record(&mut self, at: u64, name: String, entry: Option<Entry>) {
        if let Some(entry) = entry {
            self.docs.insert(name.clone(), entry);
        } else {
            self.docs.remove(&name);
        }
        self.changes.push_back((at, name));
        self.trim();
    }

    fn trim_activity(&mut self, at: u64, source: &Source, host: Option<&str>) {
        if !source.until_ended {
            return;
        }
        let Some(host) = host else {
            return;
        };
        let live = ["queued", "paused", "running"];
        let mut ended: Vec<_> = self
            .docs
            .iter()
            .filter(|(name, entry)| {
                source.holds(name)
                    && entry.value["host"] == host
                    && entry.value["status"]
                        .as_str()
                        .is_some_and(|status| !live.contains(&status))
            })
            .map(|(name, entry)| {
                (
                    entry.value["ended_at"].as_str().unwrap_or("").to_owned(),
                    name.clone(),
                )
            })
            .collect();
        ended.sort();
        let excess = ended.len().saturating_sub(RECENT_ACTIVITY);
        let left = ended.len() - excess;
        let reserve = (source.of, host.to_owned());
        for (ended_at, name) in ended.into_iter().take(excess) {
            let entry = self.docs.remove(&name).expect("an ended record");
            self.record(at, name.clone(), None);
            self.reserve
                .entry(reserve.clone())
                .or_default()
                .insert((ended_at, name), entry);
        }
        for _ in left..RECENT_ACTIVITY {
            let restored = self
                .reserve
                .get_mut(&reserve)
                .and_then(|ended| ended.pop_last());
            let Some(((_, name), entry)) = restored else {
                break;
            };
            self.record(at, name, Some(entry));
        }
        if self.reserve.get(&reserve).is_some_and(BTreeMap::is_empty) {
            self.reserve.remove(&reserve);
        }
    }

    /// Whether every build and every run is read.
    fn all_runs(&self) -> bool {
        let read = |of: &str| self.sources.get(of) == Some(&None);
        read(first::BUILD) && read(first::RUN)
    }

    /// Find again up to where each main is tested. Whether that changes it.
    fn find_tested(&mut self, at: u64) -> bool {
        if !self.all_runs() {
            return false;
        }
        let tested = Some(self.mains.rows(self.landings.as_ref()));
        let changed = self.tested != tested;
        if changed {
            (self.tested, self.tested_at) = (tested, at);
        }
        changed
    }

    /// Find the first tests again. Whether that changes them.
    fn find_firsts(&mut self, at: u64) -> bool {
        if !self.all_runs() {
            return false;
        }
        let firsts = Some(self.tests.firsts());
        let changed = self.firsts != firsts;
        if changed {
            (self.firsts, self.firsts_at) = (firsts, at);
        }
        changed
    }
}

pub struct Feed {
    state: Mutex<State>,
    changed: watch::Sender<u64>,
}

impl Default for Feed {
    fn default() -> Self {
        let sources = (sources().map(|s| s.of))
            .chain([PROBE, LANDED])
            .map(|of| (of, Some("not read yet".to_owned())));
        let state = State {
            at: 1,
            sources: sources.collect(),
            status_at: 1,
            ..State::default()
        };
        Self {
            state: Mutex::new(state),
            changed: watch::channel(1).0,
        }
    }
}

impl Feed {
    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// A document as the pages have it, with secrets masked.
    pub(crate) fn doc(&self, name: &str) -> Option<Value> {
        Some(self.state().docs.get(name)?.value.clone())
    }

    pub(crate) fn archive_changed(&self) {
        self.status(|state| {
            state.archive += 1;
            true
        });
    }

    pub fn changes(&self) -> watch::Receiver<u64> {
        self.changed.subscribe()
    }

    fn change(&self, change: impl FnOnce(&mut State, u64) -> bool) {
        let mut state = self.state();
        let at = state.at + 1;
        if change(&mut state, at) {
            state.at = at;
            self.changed.send_replace(at);
        }
    }

    fn status(&self, change: impl FnOnce(&mut State) -> bool) {
        self.change(|state, at| {
            let changed = change(state);
            if changed {
                state.status_at = at;
            }
            changed
        });
    }

    /// What changed after `from`, a count that this gave before, or all of it for 0; and
    /// the count to ask from next. Several changes of one document are given as the last.
    pub fn since(&self, from: u64, now: Time) -> (u64, Value) {
        self.update(from, now, true)
    }

    /// Tabs opened before summaries were introduced still need full messages.
    pub(crate) fn update(&self, from: u64, now: Time, summaries: bool) -> (u64, Value) {
        let state = self.state();
        let from = if from < state.discarded { 0 } else { from };
        let mut update = json!({ "now": utc_stamp(now) });
        if from == 0 {
            update["all"] = json!(true);
        }
        if state.status_at > from {
            let s = &state.shown;
            update["status"] = json!({
                "archive": state.archive,
                "lost": state.lost.map(utc_stamp),
                "sources": state.sources,
                "refused": state.refused,
                "issue_url": s.issue_url,
                "pr_url": s.pr_url,
                "landed_hours": s.tuning.landed_hours,
                "first_days": state.limits.first_days,
                "beat_seconds": s.tuning.beat_seconds,
                "question_reads": s.tuning.question_reads,
                "draw_ms": s.tuning.draw_ms,
                "glide_ms": s.tuning.glide_ms,
                "weekday_days": s.tuning.weekday_days,
                "quiet_hours": s.tuning.quiet_hours,
                "turn_minutes": s.tuning.turn_minutes,
            });
        }
        if let Some(firsts) = state.firsts.as_ref().filter(|_| state.firsts_at > from) {
            let old =
                now.checked_sub_signed(chrono::Duration::days(state.limits.first_days.into()));
            let rows = firsts
                .iter()
                .filter(|f| f.at.is_none_or(|at| old.is_none_or(|old| at > old)))
                .map(|f| {
                    json!({
                        "repo": mask_key(&f.repo),
                        "platform": f.platform,
                        "at": f.at.map(utc_stamp),
                        "failed": f.failed,
                    })
                });
            update["first_tests"] = rows.collect();
        }
        if let Some(tested) = state.tested.as_ref().filter(|_| state.tested_at > from) {
            let mut rows = tested.clone();
            for row in &mut rows {
                if let Some(Value::String(repo)) = row.get_mut("repo") {
                    *repo = mask_key(repo);
                }
            }
            update["main_tests"] = rows.into();
        }
        let old = now - chrono::Duration::hours(state.shown.tuning.landed_hours.into());
        let docs: Map<String, Value> = if from == 0 {
            state
                .docs
                .iter()
                .filter(|(_, e)| !over(e.shown(summaries), old))
                .map(|(name, e)| (name.clone(), e.shown(summaries).clone()))
                .collect()
        } else {
            let changed = state.changes.iter().rev().take_while(|(at, _)| *at > from);
            let mut names: BTreeSet<_> = changed.map(|(_, name)| name).collect();
            if state.landed_at > from {
                names.extend(state.docs.iter().filter_map(|(name, entry)| {
                    (name.starts_with("doc.state.task.")
                        && entry.value["state"]["name"] == "DONE"
                        && !over(&entry.value, old))
                    .then_some(name)
                }));
            }
            names
                .into_iter()
                .map(|name| {
                    let value = state
                        .docs
                        .get(name)
                        .map(|e| e.shown(summaries))
                        .cloned()
                        .unwrap_or_default();
                    (name.clone(), value)
                })
                .collect()
        };
        if !docs.is_empty() {
            update["docs"] = docs.into();
        }
        (state.at, update)
    }

    fn put(&self, source: &Source, doc: Doc, live: &Live) {
        let main = |state: &mut State| {
            let accepts = |contract: &str| schema::accepts(contract, &doc.value);
            state.mains.put(&doc.name, &doc.value, accepts)
        };
        self.change(|state, at| main(state) && state.find_tested(at));
        // First-test selection reads terminal records too, apart from the page's field selection.
        let accepted = |value: &Value| schema::accepts(source.contract, value);
        let fact = first::read(&doc.name, &doc.value, accepted);
        let console = (doc.name == RULES).then(|| doc.value["console"].clone());
        let read = if console.is_some()
            && !doc.is_deleted()
            && (!doc.value.is_object() || doc.value["withdrawn"] == true)
        {
            Err(format!("not {}", source.contract))
        } else {
            source.read(doc.value)
        }
        .map(|value| {
            value.map(|value| Entry {
                summary: (source.of == ASKED).then(|| summary(&value)),
                value,
            })
        });
        self.change(|state, at| {
            let settings_changed = console
                .filter(|_| read.is_ok())
                .is_some_and(|console| state.set_rules(live, console, at));
            let found = state.tests.put(&doc.name, fact) && state.find_firsts(at);
            let refused = match &read {
                Ok(_) => state.refused.remove(&doc.name),
                Err(why) => {
                    tracing::warn!(document = doc.name, "not shown: {why}");
                    state.refused.insert(doc.name.clone())
                }
            };
            if refused {
                state.status_at = at;
            }
            let value = match read {
                Ok(value) => value,
                Err(_) if doc.name == RULES => return refused || found,
                Err(_) => None,
            };
            for ended in state.reserve.values_mut() {
                ended.retain(|(_, name), _| name != &doc.name);
            }
            state.reserve.retain(|_, ended| !ended.is_empty());
            // Nothing that a page was told of has changed: it does not hear of a comment
            // on an issue, or of fields that the page does not show.
            let told = state.docs.get(&doc.name).map(|e| &e.value);
            if told == value.as_ref().map(|e| &e.value) {
                return refused || found || settings_changed;
            }
            let host = state
                .docs
                .get(&doc.name)
                .or(value.as_ref())
                .and_then(|entry| entry.value["host"].as_str())
                .map(str::to_owned);
            state.record(at, doc.name.clone(), value);
            state.trim_activity(at, source, host.as_deref());
            true
        });
    }

    fn source(&self, source: &Source, why: Option<String>) {
        self.change(|state, at| {
            let changed = state.sources.get(source.of) != Some(&why);
            state.sources.insert(source.of, why);
            if changed {
                state.status_at = at;
            }
            let firsts = state.find_firsts(at);
            state.find_tested(at) || firsts || changed
        });
    }

    /// Follow one source for good. A watch that ends is begun again.
    pub async fn follow(&self, hub: &dyn Hub, live: &Live, source: &Source) {
        loop {
            let why = match self.watch(hub, source, live).await {
                Ok(()) => "the watch ended".into(),
                Err(e) => single_line(&e.to_string(), 300),
            };
            tracing::warn!(source = source.of, "{why}");
            self.source(source, Some(why));
            tokio::time::sleep(live.now().tuning.hub_check()).await;
        }
    }

    async fn watch(&self, hub: &dyn Hub, source: &Source, live: &Live) -> Result<(), HubError> {
        let (names, mut watch) = if source.of.ends_with('.') {
            // Open the watch before listing so a key deleted and swept between the two
            // cannot stay in `unread` or keep its cached document.
            let watch = hub.doc_watch_all(source.of).await?;
            let names = hub.doc_keys(source.of).await?;
            (names, watch)
        } else {
            let watch = hub.doc_watch(source.of).await?;
            let doc = hub.doc_get(source.of).await?;
            let names = doc.into_iter().map(|d| d.name).collect();
            (names, watch)
        };
        let mut unread: BTreeSet<String> = names.into_iter().collect();
        if source.of == RULES && unread.is_empty() {
            self.change(|state, at| {
                let cleared = state.refused.remove(RULES);
                if cleared {
                    state.status_at = at;
                }
                state.set_rules(live, Value::Null, at) || cleared
            });
        }
        // Gone while no watch was open, as from a bucket that was made again.
        self.change(|state, at| {
            state.tests.keep(source.of, &unread);
            state.mains.keep(source.of, &unread);
            state.reserve.retain(|(of, _), ended| {
                if *of == source.of {
                    ended.retain(|(_, name), _| unread.contains(name));
                }
                !ended.is_empty()
            });
            let gone: Vec<_> = state
                .docs
                .keys()
                .filter(|name| source.holds(name) && !unread.contains(*name))
                .cloned()
                .collect();
            let changed = !gone.is_empty();
            for name in gone {
                state.record(at, name, None);
            }
            changed
        });
        if unread.is_empty() {
            self.source(source, None);
        }
        while let Some(doc) = watch.next().await {
            let doc = doc?;
            let last = unread.remove(&doc.name) && unread.is_empty();
            self.put(source, doc, live);
            if last {
                self.source(source, None);
            }
        }
        Ok(())
    }

    /// Read each landing that the lander tells of, and at each check those since.
    pub async fn follow_landings(&self, hub: &dyn Hub, live: &Live) {
        let mut landings = Landings::default();
        loop {
            let read = landings.read(hub).await;
            let why = (read.as_ref().err()).map(|e| single_line(&e.to_string(), 300));
            if let Some(why) = &why {
                tracing::warn!(source = LANDED, "{why}");
            }
            self.change(|state, at| {
                let changed = state.sources.get(LANDED) != Some(&why);
                if changed {
                    state.sources.insert(LANDED, why);
                    state.status_at = at;
                }
                // What a failed read has so far is no count.
                let new = read.is_ok() && state.landings.as_ref() != Some(&landings);
                if new {
                    state.landings = Some(landings.clone());
                }
                (new && state.find_tested(at)) || changed
            });
            tokio::time::sleep(live.now().tuning.hub_check()).await;
        }
    }

    /// Ask the hub at each check whether it is there: a watch waits out a lost hub and
    /// does not tell. The settings are read again too.
    pub async fn check_hub(&self, hub: &dyn Hub, live: &Live) {
        loop {
            let settings = live.refresh();
            let wait = settings.tuning.hub_check();
            // The client itself waits longer for an answer.
            let answer = hub.stream_state(PROBE);
            let answer = tokio::time::timeout(settings.tuning.hub_answer(), answer).await;
            let (away, why) = match answer {
                Err(_) | Ok(Err(HubError::Unreachable { .. })) => (true, None),
                Ok(Err(e)) => (false, Some(single_line(&e.to_string(), 300))),
                Ok(Ok(_)) => (false, None),
            };
            let now = hub.clock().now();
            self.status(|state| {
                let settings = live.now();
                let lost = away.then(|| state.lost.unwrap_or(now));
                let changed = state.lost != lost
                    || state.shown != settings
                    || state.sources.get(PROBE) != Some(&why);
                (state.lost, state.shown) = (lost, settings);
                state.trim();
                state.sources.insert(PROBE, why);
                changed
            });
            tokio::time::sleep(wait).await;
        }
    }

    pub fn check(&self) -> Check {
        let state = self.state();
        let mut wrong: Vec<String> = (state.sources.iter())
            .filter_map(|(of, why)| Some(format!("{of} is not followed: {}", why.as_ref()?)))
            .collect();
        if let Some(at) = state.lost {
            wrong.push(format!("no answer from the hub since {}", utc_stamp(at)));
        }
        if let Some(first) = state.refused.first() {
            let n = state.refused.len();
            wrong.push(format!(
                "{n} documents not as their contract, first {first}"
            ));
        }
        if wrong.is_empty() {
            let n = state.docs.len();
            return Check::ok("documents", format!("{n} followed"));
        }
        let fix = "a source comes back by itself; the unit that writes a document corrects it";
        Check::warn("documents", wrong.join("; "), fix)
    }
}

/// A task that ended before `old`, which the page does not show.
fn over(task: &Value, old: Time) -> bool {
    let state = &task["state"];
    state["name"] == "DONE"
        && (state["since"].as_str())
            .and_then(parse_stamp)
            .is_some_and(|at| at < old)
}

/// A thread of the owner's as the hub has it now, and the same as a page is given it.
pub async fn thread(hub: &dyn Hub, id: &str) -> Result<Option<(Value, Value)>, HubError> {
    let Some(doc) = hub.doc_get(&format!("{ASKED}{id}")).await? else {
        return Ok(None);
    };
    let source = SOURCES
        .into_iter()
        .find(|s| s.of == ASKED)
        .expect("a source");
    let shown = source.read(doc.value.clone()).map_err(HubError::Invalid)?;
    Ok(shown.map(|shown| (doc.value, shown)))
}

/// Read when a page asks for one, and not followed.
pub const TIMELINE: &str = "doc.state.timeline.v1";
const THREAD: &str = "doc.state.thread.v2";
const TURN: &str = "evt.bridge.turn";

/// The rows of a task's timeline, all its parts, in the hub's order. `key` is the task's
/// key as in `doc.state.task.<key>`. `None`: there is none.
pub async fn timeline(hub: &dyn Hub, key: &str) -> Result<Option<Vec<Value>>, HubError> {
    parts(hub, TIMELINE, &format!("doc.state.timeline.{key}"), "rows").await
}

/// The reviews of a task's pull request with their findings, in the forge's order. Of the
/// task's text the page is given these and the title, and no comment.
pub async fn reviews(hub: &dyn Hub, key: &str) -> Result<Vec<Value>, HubError> {
    let name = format!("doc.state.thread.{key}");
    let reviews = parts(hub, THREAD, &name, "reviews").await?;
    let shown = ["id", "at", "verdict", "body", "findings"];
    Ok((reviews.iter().flatten())
        .map(|r| pick(r, &shown))
        .collect())
}

/// What the events of turns say. An event does not change, so each is read once while kept.
#[derive(Default)]
pub struct Turns(Mutex<Kept>);

/// An event's place and ID.
type At = (u64, String);

#[derive(Default)]
struct Kept {
    ends: HashMap<At, Option<Ended>>,
    /// The keys of `ends`, in the order in which they came.
    order: VecDeque<At>,
}

impl Kept {
    /// Two pages can have read the same event at a time: it is kept once.
    fn keep(&mut self, at: At, end: Option<Ended>, most: usize) {
        if self.ends.insert(at.clone(), end).is_none() {
            self.order.push_back(at);
        }
        self.trim(most);
    }

    fn trim(&mut self, most: usize) {
        while self.order.len() > most {
            let Some(first) = self.order.pop_front() else {
                return;
            };
            self.ends.remove(&first);
        }
    }
}

/// The end of a turn in which a model ran.
#[derive(Clone)]
struct Ended {
    turn: String,
    /// The time limit ended it.
    limited: bool,
}

impl Ended {
    fn of(turn: &Value) -> Option<Self> {
        let over = matches!(turn["phase"].as_str(), Some("ended" | "failed"));
        let ending = &turn["ending"];
        (over && turn["family"].is_string()).then(|| Self {
            turn: turn["id"].as_str().unwrap_or_default().to_owned(),
            limited: ending["kind"] == "limit" && ending["limit"] == "time",
        })
    }
}

impl Turns {
    fn kept(&self) -> MutexGuard<'_, Kept> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn remember(&self, live: &Live, at: At, end: Option<Ended>) {
        let mut kept = self.kept();
        kept.keep(at, end, live.limits().kept);
    }

    /// How many turns of the task with the timeline `rows` ended, and how many of them at
    /// their time limit. Each is known by its ID, so an event that came twice counts once. A
    /// turn in which no model ran is none. `unread`: the events that the hub does not give.
    /// These are asked for again the next time, and so is what a failed read left over.
    pub async fn count(
        &self,
        hub: &dyn Hub,
        rows: &[Value],
        live: &Live,
    ) -> Result<Value, HubError> {
        let named: BTreeSet<At> = (rows.iter())
            .filter(|r| r["kind"] == TURN)
            .map(|r| {
                let id = r["id"].as_str().unwrap_or_default().to_owned();
                (r["place"].as_u64().unwrap_or_default(), id)
            })
            .collect();
        let (mut ends, mut new) = (Vec::new(), Vec::new());
        {
            let mut kept = self.kept();
            kept.trim(live.limits().kept);
            for at in named {
                match kept.ends.get(&at) {
                    Some(end) => ends.push(end.clone()),
                    None => new.push(at),
                }
            }
        }
        let events = new.into_iter().map(|(seq, id)| async move {
            let found = hub.read_at(&Place::new(EVENTS, seq)).await?;
            // The stream can have been made again, with another event at that place.
            let found = found.filter(|m| {
                m.env.id == id
                    && m.env.kind == TURN
                    && schema::accepts(&format!("{TURN}.v{}", m.env.v), &m.body)
            });
            Ok::<_, HubError>(found.map(|m| ((seq, id), Ended::of(&m.body))))
        });
        let mut events = futures::stream::iter(events).buffered(live.limits().reads);
        let mut unread = 0;
        while let Some(event) = events.next().await {
            let Some((at, end)) = event? else {
                unread += 1;
                continue;
            };
            ends.push(end.clone());
            self.remember(live, at, end);
        }
        let ids = |limited: bool| -> BTreeSet<&str> {
            (ends.iter().flatten())
                .filter(|e| e.limited || !limited)
                .map(|e| e.turn.as_str())
                .collect()
        };
        Ok(json!({ "ended": ids(false).len(), "limited": ids(true).len(), "unread": unread }))
    }
}

/// The list `field` of a document that can have several parts, over all of them.
async fn parts(
    hub: &dyn Hub,
    contract: &str,
    first: &str,
    field: &str,
) -> Result<Option<Vec<Value>>, HubError> {
    let part = async |name: &str| -> Result<Option<Value>, HubError> {
        let Some(doc) = hub.doc_get(name).await? else {
            return Ok(None);
        };
        if doc.value["withdrawn"] == true {
            return Ok(None);
        }
        let read = read(contract, doc.value);
        read.map(Some)
            .map_err(|why| HubError::Invalid(format!("{name} is {why}")))
    };
    let Some(mut head) = part(first).await? else {
        return Ok(None);
    };
    let take = |v: &mut Value| match v[field].take() {
        Value::Array(rows) => rows,
        _ => Vec::new(),
    };
    let mut rows = take(&mut head);
    for n in 2..=head["parts"].as_u64().unwrap_or(1) {
        let name = format!("{first}.{n}");
        let missing = || HubError::Invalid(format!("{name} is missing"));
        rows.append(&mut take(&mut part(&name).await?.ok_or_else(missing)?));
    }
    Ok(Some(rows))
}

/// Everything that keeps the feed as the hub is. It does not end.
pub async fn run(feed: Arc<Feed>, hub: Arc<dyn Hub>, live: Arc<Live>) {
    let sources: Vec<Source> = sources().collect();
    let sources = (sources.iter()).map(|s| feed.follow(hub.as_ref(), &live, s));
    tokio::join!(
        futures::future::join_all(sources),
        feed.follow_landings(hub.as_ref(), &live),
        feed.check_hub(hub.as_ref(), &live)
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rules_updates_replace_the_overrides_and_refuse_invalid_values() {
        use hgl_ai_kit::hub::Revision;

        let feed = Feed::default();
        let live = Live::fixed(Settings {
            port: Some(8080),
            tuning: crate::settings::Tuning {
                draw_ms: 200,
                ..Default::default()
            },
            ..Default::default()
        });
        let source = sources().find(|source| source.of == RULES).unwrap();
        let now = Time::UNIX_EPOCH;
        let landed = "doc.state.task.demo.1";
        feed.change(|state, at| {
            state.firsts = Some(vec![First {
                repo: "demo".into(),
                platform: "linux-x86_64".into(),
                at: Some(now - chrono::Duration::days(5)),
                failed: false,
            }]);
            state.firsts_at = at;
            state.record(
                at,
                landed.into(),
                Some(Entry {
                    value: json!({"state": {
                        "name": "DONE",
                        "since": utc_stamp(now - chrono::Duration::days(8)),
                    }}),
                    summary: None,
                }),
            );
            true
        });
        let put = |revision, value| {
            feed.put(
                &source,
                Doc {
                    name: RULES.into(),
                    value,
                    revision: Revision(revision),
                    created: Time::UNIX_EPOCH,
                },
                &live,
            );
        };
        put(
            1,
            json!({"queue_priority": ["demo"], "console": {
                "draw_ms": 0, "first_days": 3, "reads": 4, "kept": 50, "port": 80,
                "sign_in": {"figures": {"session_days": 7}, "dir": "from-rules"},
                "feed_changes": 0, "question_reads": 0
            }}),
        );
        let good = live.now();
        assert_eq!(good.tuning.draw_ms, 0);
        assert_eq!(good.tuning.feed_changes, 4096);
        assert_eq!(good.tuning.question_reads, 4);
        assert_eq!(good.sign_in.figures.session_days, 7);
        assert_eq!(good.port, Some(8080));
        assert!(good.sign_in.dir.is_none());
        assert_eq!(
            live.limits(),
            Limits {
                first_days: 3,
                reads: 4,
                kept: 50
            }
        );
        let (at, page) = feed.since(0, Time::UNIX_EPOCH);
        assert_eq!(page["status"]["draw_ms"], 0);
        assert_eq!(page["status"]["first_days"], 3);
        assert_eq!(page["docs"][RULES]["queue_priority"][0], "demo");
        assert_eq!(page["first_tests"], json!([]));
        assert!(page["docs"][landed].is_null());

        put(
            2,
            json!({"console": {
                "draw_ms": 500, "sign_in": {"figures": {"session_days": 0}}
            }}),
        );
        assert_eq!(live.now(), good);
        assert_eq!(live.limits().first_days, 3);
        assert!(feed.check().detail.contains(RULES));
        assert_eq!(feed.doc(RULES).unwrap()["queue_priority"][0], "demo");
        assert!(feed.since(at, now).1["docs"].get(RULES).is_none());

        put(
            3,
            json!({"queue_priority": ["demo"], "console": {"reads": 2, "landed_hours": 240}}),
        );
        let effective = live.now();
        assert_eq!(effective.tuning.draw_ms, 200);
        assert_eq!(effective.sign_in.figures.session_days, 30);
        assert_eq!(
            live.limits(),
            Limits {
                reads: 2,
                ..Limits::default()
            }
        );
        let page = feed.since(at, now).1;
        assert_eq!(page["status"]["draw_ms"], 200);
        assert_eq!(page["first_tests"].as_array().unwrap().len(), 1);
        assert!(page["docs"][landed].is_object());

        let (at, _) = feed.since(at, now);
        put(
            4,
            json!({"queue_priority": ["demo"], "console": {
                "reads": 2, "landed_hours": 240, "first_days": 14
            }}),
        );
        let (at, page) = feed.since(at, now);
        assert_eq!(page["status"]["first_days"], 14);

        put(0, Value::Null);
        assert_eq!(live.limits(), Limits::default());
        assert!(feed.doc(RULES).is_none());
        assert_eq!(feed.since(at, now).1["docs"].get(RULES), Some(&Value::Null));
    }

    #[test]
    fn a_late_event_read_uses_the_reduced_cache_limit() {
        let live = Live::default();
        let turns = Turns::default();
        let at = |n| (n, format!("e-{n}"));
        turns.remember(&live, at(1), None);
        live.set_rules(json!({"kept": 1}));
        turns.remember(&live, at(2), None);
        turns.remember(&live, at(3), None);
        assert_eq!(turns.kept().order, [at(3)]);
    }

    #[test]
    fn a_full_store_of_events_gives_up_the_first_ones_alone() {
        let at = |n: u64| (n, format!("e-{n}"));
        let mut kept = Kept::default();
        // The one that came twice takes one place.
        for n in [1, 2, 2, 3, 4] {
            kept.keep(at(n), None, 3);
        }
        let mut left: Vec<u64> = kept.ends.keys().map(|(n, _)| *n).collect();
        left.sort_unstable();
        assert_eq!((left, kept.order.len()), (vec![2, 3, 4], 3));
    }

    fn finished_build(source: &Source, n: usize) -> Doc {
        let inputs: BTreeMap<String, String> =
            serde_json::from_str(include_str!(concat!(env!("OUT_DIR"), "/contracts.json")))
                .unwrap();
        let example = &inputs["builder/doc.builder.build.v2.examples/ok/ready-test-plan.json"];
        let id = format!("20261223-090000-{n:06}");
        let mut value: Value = serde_json::from_str(example).unwrap();
        value["id"] = json!(id);
        value["ended_at"] = json!(format!("20261223T{n:02}0000Z"));
        Doc {
            name: format!("{}{id}", source.of),
            value,
            revision: hgl_ai_kit::Revision(1),
            created: Time::UNIX_EPOCH,
        }
    }

    fn withdrawn_build(source: &Source, n: usize) -> Doc {
        Doc {
            name: format!("{}20261223-090000-{n:06}", source.of),
            value: json!({"withdrawn": true}),
            revision: hgl_ai_kit::Revision(2),
            created: Time::UNIX_EPOCH,
        }
    }

    fn activity_names(feed: &Feed) -> Vec<String> {
        feed.since(0, Time::UNIX_EPOCH).1["docs"]
            .as_object()
            .unwrap()
            .keys()
            .cloned()
            .collect()
    }

    #[test]
    fn machine_activity_keeps_the_last_five_finished_builds() {
        let feed = Feed::default();
        let live = Live::default();
        let source = sources().find(|s| s.of == first::BUILD).unwrap();
        let put = |n| feed.put(&source, finished_build(&source, n), &live);
        for n in [0, 6, 1, 5, 2, 4, 3] {
            put(n);
        }
        put(7);
        assert_eq!(
            activity_names(&feed),
            (3..=7)
                .map(|n| format!("{}20261223-090000-{n:06}", source.of))
                .collect::<Vec<_>>()
        );

        let (at, _) = feed.since(0, Time::UNIX_EPOCH);
        feed.put(&source, withdrawn_build(&source, 7), &live);
        let update = feed.since(at, Time::UNIX_EPOCH).1;
        assert!(update["docs"][format!("{}20261223-090000-000002", source.of)].is_object());
        assert!(update["docs"][format!("{}20261223-090000-000007", source.of)].is_null());
        assert_eq!(
            activity_names(&feed),
            (2..=6)
                .map(|n| format!("{}20261223-090000-{n:06}", source.of))
                .collect::<Vec<_>>()
        );

        feed.put(&source, withdrawn_build(&source, 6), &live);
        assert_eq!(
            activity_names(&feed),
            (1..=5)
                .map(|n| format!("{}20261223-090000-{n:06}", source.of))
                .collect::<Vec<_>>()
        );
    }

    #[test]
    fn machine_activity_restores_the_latest_evicted_after_out_of_order_arrivals() {
        let feed = Feed::default();
        let live = Live::default();
        let source = sources().find(|s| s.of == first::BUILD).unwrap();
        for n in [3, 4, 5, 6, 7, 2, 1] {
            feed.put(&source, finished_build(&source, n), &live);
        }
        feed.put(&source, withdrawn_build(&source, 7), &live);
        assert_eq!(
            activity_names(&feed),
            (2..=6)
                .map(|n| format!("{}20261223-090000-{n:06}", source.of))
                .collect::<Vec<_>>()
        );
    }

    #[test]
    fn ended_builds_stay_for_existing_readers() {
        let feed = Feed::default();
        let live = Live::default();
        let source = sources().find(|s| s.of == first::BUILD).unwrap();
        let now = parse_stamp("20261218T170000Z").unwrap();
        let inputs: BTreeMap<String, String> =
            serde_json::from_str(include_str!(concat!(env!("OUT_DIR"), "/contracts.json")))
                .unwrap();
        let running = &inputs["builder/doc.builder.build.v2.examples/ok/running-handed-off.json"];
        let ended = &inputs["builder/doc.builder.build.v2.examples/ok/ready-test-plan.json"];
        let name = format!("{}one", source.of);
        let put = |value| {
            feed.put(
                &source,
                Doc {
                    name: name.clone(),
                    value,
                    revision: hgl_ai_kit::Revision(1),
                    created: now,
                },
                &live,
            )
        };
        put(serde_json::from_str(running).unwrap());
        let (at, all) = feed.since(0, now);
        assert!(all["docs"][&name].is_object());
        put(serde_json::from_str(ended).unwrap());
        assert_eq!(feed.since(at, now).1["docs"][&name]["status"], "pass");
        assert_eq!(feed.state().docs.len(), 1);

        // Only the latest name fits. A reader that missed the pass starts over.
        feed.state().shown.tuning.feed_changes = 1;
        let after = feed.since(at, now).0;
        put(serde_json::from_str(running).unwrap());
        assert_eq!(feed.state().changes.len(), 1);
        let (latest, reset) = feed.since(at, now);
        assert_eq!(reset["all"], true);
        assert_eq!(reset["docs"], all["docs"]);
        assert!(reset["status"].is_object());
        let delta = feed.since(after, now).1;
        assert!(delta.get("all").is_none());
        assert_eq!(delta["docs"], all["docs"]);
        assert!(feed.since(latest, now).1.get("docs").is_none());
    }
}
