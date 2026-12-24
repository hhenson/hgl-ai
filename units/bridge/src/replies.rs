//! Which reply ends which of a seat's build, test and helper waits. The ask's
//! row keeps what was asked for, the builder's and the tester's records prove
//! what a reply is of, and the turn that admits the reply keeps the match until
//! the wait is retired (doc.bridge.seat, `turn.matched`).
use super::*;
use bindings::list;
use kit::testing::layout::Layout;
use sha2::{Digest, Sha256};
use std::path::Path;

/// The hub identities of the builder and the tester, as their hub.toml files
/// give them. Without a layout each is its unit's bare name.
#[derive(Clone, Default)]
pub(super) struct Senders(Option<Arc<Layout>>);

impl Senders {
    /// Of the hub.toml files that this program was built with.
    pub fn built() -> std::result::Result<Self, String> {
        Ok(Self(Some(Arc::new(Layout::built()?))))
    }

    pub fn read(contracts: &Path) -> std::result::Result<Self, String> {
        Ok(Self(Some(Arc::new(Layout::read(contracts)?))))
    }

    #[cfg(test)]
    pub fn of(layout: Layout) -> Self {
        Self(Some(Arc::new(layout)))
    }

    /// What a turn's events call the sender of a note from no seat. A string
    /// there is a seat's name (seat-ref.v1), which holds no dot: an identity
    /// with one, as a per-host one is, is called by its unit.
    pub(super) fn written(&self, sender: &str) -> String {
        let layout = self.0.as_ref().filter(|_| sender.contains('.'));
        layout
            .and_then(|layout| layout.account_of(sender))
            .unwrap_or_else(|| sender.into())
    }

    /// None: `sender` is not the unit's. Some: it is, on the host that a
    /// per-host identity names.
    fn host<'a>(&self, unit: &str, sender: &'a str) -> Option<Option<&'a str>> {
        let Some(layout) = &self.0 else {
            return (sender == unit).then_some(None);
        };
        if layout.account_of(sender)? != unit {
            return None;
        }
        // An identity may itself hold a dot: only a per-host one has a suffix
        // that names the host.
        let rights = layout.units.iter().find(|u| u.unit == unit)?;
        Some(match rights.identity.as_deref() {
            Some(id) if rights.per_host => {
                sender.strip_prefix(id).and_then(|h| h.strip_prefix('.'))
            }
            _ => None,
        })
    }
}

/// Keep in an ask's row what its request asked for. `expected`, `for`, `unit`, `host`
/// and `of_build` are private: roles sees the public row only.
pub(super) fn plan(row: &mut Value, ask: &str, body: &Value) {
    let copy = |row: &mut Value, keys: &[&str]| {
        for key in keys {
            if let Some(value) = body.get(*key) {
                row[*key] = value.clone();
            }
        }
    };
    match ask {
        "build" => {
            let scope = ["head", "purpose", "platform", "arch", "for", "unit", "host"];
            copy(row, &scope);
            row["expected"] = json!(expected(body));
        }
        "test" => {
            copy(row, &["purpose"]);
            row["expected"] = json!("custom");
            if let Some(build) = body.get("build") {
                row["of_build"] = build.clone();
            }
        }
        "debug" | "tests" => {
            let field = if ask == "tests" || body["build"].is_string() {
                "build"
            } else {
                "run"
            };
            if body[field].is_string() {
                row["ref"] = body[field].clone();
                row["ref_kind"] = json!(field);
            }
        }
        _ => {}
    }
}

/// What ends a build wait (note.test.v1): the build itself, its release tests
/// or its custom run.
fn expected(body: &Value) -> &'static str {
    match body["purpose"].as_str() {
        Some("ready") => "release",
        Some("custom") => "custom",
        _ if body["test"]["release"] == true => "release",
        _ if body["test"].is_object() => "custom",
        _ => "build",
    }
}

/// Each requested platform and CPU is stated and equal. A head is stated by
/// every pass, and a purpose where the summary names one is the one asked.
fn scope(ask: &Value, body: &Value) -> bool {
    let requested = |key: &str| ask[key].is_null() || body[key] == ask[key];
    let stated = |key: &str| ask[key].is_null() || body.get(key).is_none_or(|v| *v == ask[key]);
    requested("platform")
        && requested("arch")
        && stated("purpose")
        && stated("head")
        && (ask["head"].is_null() || body["status"] != "pass" || body.get("head").is_some())
}

fn built(ask: &Value, body: &Value) -> bool {
    let ends = match body["status"].as_str() {
        Some("fail") => true,
        Some("pass") => ask["expected"].as_str().is_none_or(|e| e == "build"),
        _ => false,
    };
    ends && scope(ask, body)
}

/// A release pass states no failed test or step.
fn clean(body: &Value) -> bool {
    body["tests"]["failed"] == 0
        && ["passed", "skipped"]
            .iter()
            .all(|key| body["tests"][*key].is_u64())
        && body["steps"].as_array().is_some_and(|steps| {
            steps
                .iter()
                .all(|s| matches!(s["status"].as_str(), Some("pass" | "skipped")))
        })
}

fn tested(ask: &Value, body: &Value) -> bool {
    let Some(kind) = body["kind"].as_str() else {
        return false;
    };
    if ask["expected"].as_str().is_some_and(|e| e != kind) {
        return false;
    }
    // A direct role test is a custom run, whatever purpose it names.
    if ask["kind"] == "test"
        && (kind != "custom" || (ask["of_build"].is_string() && body["build"] != ask["of_build"]))
    {
        return false;
    }
    let ends = match body["status"].as_str() {
        Some("fail") => true,
        Some("pass") => kind != "release" || clean(body),
        _ => false,
    };
    ends && scope(ask, body)
}

/// The bridge's own word that no report came in time (note.report.v2): no
/// helper speaks in it.
fn unreported(ask: &Value, msg: &Message) -> bool {
    from_bridge(&msg.env.sender) && no_helper(ask, msg)
}

/// The coordinator's own word that it refuses the ask (note.report.v3): no
/// helper starts.
fn refused(by: &Senders, ask: &Value, msg: &Message) -> bool {
    by.host("coordinator", &msg.env.sender).is_some() && no_helper(ask, msg)
}

/// A word on `ask` itself, in which no helper speaks.
fn no_helper(ask: &Value, msg: &Message) -> bool {
    let env = &msg.env;
    env.role.is_none()
        && env.from_seat().is_none()
        && msg.body["of"] == ask["kind"]
        && msg.body["ask"] == ask["id"]
}

fn from_bridge(sender: &str) -> bool {
    sender
        .strip_prefix("bridge.")
        .is_some_and(|host| kit::hub::is_seat(host) && !host.contains('_'))
}

fn helper(ask: &Value, msg: &Message) -> bool {
    let env = &msg.env;
    let host = from_bridge(&env.sender);
    let role = match ask["kind"].as_str() {
        Some("debug") => "debugger",
        _ => "test-writer",
    };
    let body = &msg.body;
    // A test writer's work is always a build.
    let of = match ask["kind"].as_str() {
        Some("tests") => Some("build"),
        _ => ask["ref_kind"].as_str(),
    };
    // The report states the one work that was asked about, and no other. An
    // older row names none: `prove` reads the event that asked.
    let reference = match (ask["ref"].as_str(), of) {
        (Some(work), Some("build")) => body["build"] == work && body.get("run").is_none(),
        (Some(work), Some("run")) => body["run"] == work && body.get("build").is_none(),
        _ => true,
    };
    host && env.role.as_deref() == Some(role)
        && body["of"] == ask["kind"]
        && body["ask"] == ask["id"]
        && reference
}

/// Whether `msg` is, as far as the row of `ask` in the document `value` says,
/// the reply that it waits for: its sender, address, kind and scope. The
/// records of the work prove the rest ([`prove`]).
pub(super) fn candidate(by: &Senders, value: &Value, ask: &Value, msg: &Message) -> bool {
    let env = &msg.env;
    let Some(id) = env.about.as_ref().and_then(|a| a.ask.as_deref()) else {
        return false;
    };
    if ask["id"] != id || (ask["task"].is_object() && ask["task"] != dispatch::task(msg)) {
        return false;
    }
    let kind = ask["kind"].as_str().unwrap_or_default();
    if kind == "question" {
        return env.kind == "note.answer" && env.sender == "owner";
    }
    // Every other reply goes to the one that asked, in the same address form.
    if env.recipient().map(|to| json!(to)).as_ref() != Some(&value["seat"]) {
        return false;
    }
    match (kind, env.kind.as_str()) {
        ("debug" | "tests", "note.report") if env.v == 2 => unreported(ask, msg),
        ("debug" | "tests", "note.report") if env.v == 3 => refused(by, ask, msg),
        ("debug" | "tests", "note.report") => helper(ask, msg),
        ("build", "note.build") => {
            by.host("builder", &env.sender).is_some() && built(ask, &msg.body)
        }
        ("build" | "test", "note.test") => {
            by.host("tester", &env.sender).is_some() && tested(ask, &msg.body)
        }
        _ => false,
    }
}

/// What roles sees of a wait.
fn public(ask: &Value) -> Value {
    let mut row = json!({});
    for key in [
        "id", "kind", "ref", "ref_kind", "turn", "head", "purpose", "platform", "arch",
    ] {
        if let Some(value) = ask.get(key) {
            row[key] = value.clone();
        }
    }
    row
}

/// The match of a reply: the public snapshot of the wait that it ends. None:
/// the reply is not proven and the wait stays.
pub(super) async fn prove(
    bus: &Bus,
    value: &Value,
    ask: &Value,
    msg: &Message,
) -> Result<Option<Value>> {
    if !candidate(&bus.senders, value, ask, msg) {
        return Ok(None);
    }
    let row = match ask["kind"].as_str() {
        Some("question") => Some(ask.clone()),
        Some("debug" | "tests") => helped(bus, value, ask, msg).await?,
        Some("build" | "test") => worked(bus, value, ask, msg).await?,
        _ => None,
    };
    Ok(row.as_ref().map(public))
}

/// Whether `from` is the seat of `value`.
fn from_seat(env: &kit::hub::Envelope, value: &Value) -> bool {
    env.from_seat().map(|s| json!(s)).as_ref() == Some(&value["seat"])
}

fn same_task(env: &kit::hub::Envelope, ask: &Value) -> bool {
    !ask["task"].is_object()
        || env
            .about
            .as_ref()
            .is_some_and(|about| json!({"repo":about.repo,"issue":about.issue}) == ask["task"])
}

/// The helper's report against the event that asked for it. An older row has
/// its reference there only.
async fn helped(bus: &Bus, value: &Value, ask: &Value, msg: &Message) -> Result<Option<Value>> {
    // These say nothing of the work, so the row that they end needs no proof.
    let word = match msg.env.v {
        2 => Some("note.report.v2"),
        3 => Some("note.report.v3"),
        _ => None,
    };
    if let Some(contract) = word {
        let taken = bus.check(contract, &msg.body).is_ok();
        return Ok(taken.then(|| ask.clone()));
    }
    if msg.env.v != 1 || bus.check("note.report.v1", &msg.body).is_err() {
        return Ok(None);
    }
    let mut row = ask.clone();
    if row["kind"] == "tests" && row["ref"].is_string() {
        row["ref_kind"] = json!("build");
    }
    if row["ref"].is_null() || row["ref_kind"].is_null() {
        let id = ask["id"].as_str().context("missing ask id")?;
        let Some(asked) = bus.hub.fetch(id).await? else {
            return Ok(None);
        };
        if asked.env.kind != "evt.roles.asked"
            || !asked.env.sender.starts_with("bridge.")
            || !from_seat(&asked.env, value)
            || !same_task(&asked.env, ask)
            || asked.body["ask"] != ask["kind"]
        {
            return Ok(None);
        }
        let known = row.get("ref").cloned();
        plan(
            &mut row,
            ask["kind"].as_str().unwrap_or_default(),
            &asked.body,
        );
        if row["ref"].is_null() || known.is_some_and(|work| row["ref"] != work) {
            return Ok(None);
        }
    }
    Ok(candidate(&bus.senders, value, &row, msg).then_some(row))
}

const BUILDS: &str = "doc.builder.build.";
const RUNS: &str = "doc.tester.run.";

/// A build's or a run's record. None: there is none that its contract takes.
async fn record(bus: &Bus, of: &str, id: &str) -> Result<Option<Value>> {
    if !kit::hub::is_id(id) || id.contains('.') {
        return Ok(None);
    }
    let Some(doc) = bus.hub.doc_get(&format!("{of}{id}")).await? else {
        return Ok(None);
    };
    let value = doc.value;
    let taken = if of == BUILDS {
        bus.check("doc.builder.build.v2", &value).is_ok()
    } else {
        run_taken(bus, &value)
    };
    Ok((taken && value["id"] == id).then_some(value))
}

/// A tester's record of either major, told apart by its shape and checked
/// against that one alone. A record with two targets, or an automatic gate run
/// with any, is of neither, also where v1 would take it. A run that a request
/// asked for is its asker's, whatever its purpose: where the request names
/// none, that is its build's (#3346).
fn run_taken(bus: &Bus, run: &Value) -> bool {
    let event = &run["asked"]["event"];
    let named = |v: &Value| ["notify", "notify_parts"].map(|key| v.get(key).is_some());
    let both = |v: &Value| named(v) == [true, true];
    let any = |v: &Value| named(v) != [false, false];
    let gate = !event.is_null() && (run["purpose"] == "gate" || event["purpose"] == "gate");
    if both(run) || both(event) || (gate && (any(run) || any(event))) {
        return false;
    }
    let parts = run.get("notify_parts").is_some()
        || event.get("notify_parts").is_some()
        || run["asked"]["request"]["env"].get("seat_parts").is_some();
    let contract = if parts {
        "doc.tester.run.v2"
    } else {
        "doc.tester.run.v1"
    };
    bus.check(contract, run).is_ok()
}

/// A target that a record names is the seat of `value`. The builder copies a stamp's
/// parts as they came, so they can have fields that are not of the seat's identity.
fn targets(record: &Value, value: &Value) -> bool {
    let seat = |parts: &Value| serde_json::from_value::<kit::hub::Seat>(parts.clone()).ok();
    record
        .get("notify_parts")
        .is_none_or(|parts| seat(parts).is_some_and(|to| Some(to) == seat(&value["seat"])))
        && record
            .get("notify")
            .is_none_or(|name| value["seat"]["kind"] == "control" && *name == value["seat"]["name"])
}

/// The record's original request is the seat's ask.
fn asked_by(record: &Value, value: &Value, ask: &Value) -> bool {
    let request = &record["asked"]["request"];
    let Ok(env) = serde_json::from_value::<kit::hub::Envelope>(request["env"].clone()) else {
        return false;
    };
    ask["id"] == env.id.as_str() && from_seat(&env, value) && same_task(&env, ask)
}

/// An attempt that ended without a result.
fn without_result(record: &Value) -> bool {
    matches!(record["status"].as_str(), Some("stopped" | "not-run"))
}

/// Whether `work` answers for `origin`: itself, or the one finished attempt at
/// the same request after `origin` ended without a result or was replaced. A
/// reused result is replaced where the work that it states is.
async fn succeeds(bus: &Bus, of: &str, origin: &Value, work: &Value) -> Result<bool> {
    if work["asked"]["request"] != origin["asked"]["request"] {
        return Ok(false);
    }
    if work["id"] == origin["id"] {
        return Ok(true);
    }
    Ok(superseded(bus, of, origin).await? && sole(bus, of, work).await?)
}

/// Whether another attempt may stand for `work`'s request.
async fn superseded(bus: &Bus, of: &str, work: &Value) -> Result<bool> {
    if without_result(work) || work.get("replaced").is_some() {
        return Ok(true);
    }
    let Some(from) = work["reused"]["from"].as_str() else {
        return Ok(false);
    };
    Ok(record(bus, of, from)
        .await?
        .is_some_and(|from| from.get("replaced").is_some()))
}

/// Whether no other finished attempt at what `work` was asked is in force with a
/// result of its own. Two retries of one stopped attempt leave neither current,
/// whichever note comes first. This reads every record of its kind, so only an
/// attempt after the first is looked at.
async fn sole(bus: &Bus, of: &str, work: &Value) -> Result<bool> {
    let result = |r: &Value| {
        let id = r["reused"]["from"].as_str().or(r["id"].as_str());
        id.map(str::to_owned)
    };
    for name in bus.hub.doc_keys(of).await? {
        let Some(other) = bus.hub.doc_get(&name).await? else {
            continue;
        };
        let other = other.value;
        if other["asked"] == work["asked"]
            && matches!(other["status"].as_str(), Some("pass" | "fail"))
            && result(&other) != result(work)
            && in_force(bus, of, &other).await?
        {
            return Ok(false);
        }
    }
    Ok(true)
}

/// Neither the work nor the work that it states the result of is replaced.
async fn in_force(bus: &Bus, of: &str, work: &Value) -> Result<bool> {
    if work.get("replaced").is_some() {
        return Ok(false);
    }
    let Some(from) = work["reused"]["from"].as_str() else {
        return Ok(true);
    };
    Ok(record(bus, of, from)
        .await?
        .is_some_and(|from| from.get("replaced").is_none()))
}

/// The ids of the build and test waits that the `assign` `msg` ends, which are
/// all that its worker has: no reply comes for any of them (hgl-ai#4213). None
/// where one may still have its reply, and the note waits as any other.
pub(super) async fn given_up(bus: &Bus, value: &Value, msg: &Message) -> Vec<Value> {
    let mut ids = Vec::new();
    if dispatch::assigns(value, msg) {
        for ask in list(value, "asks").iter().filter(|a| dispatch::waiting(a)) {
            if !fruitless(bus, value, ask).await {
                return Vec::new();
            }
            ids.push(ask["id"].clone());
        }
    }
    ids
}

/// Whether the work that `ask` waits for is over with no result: every attempt
/// at it was stopped or not run, and none is under way. No reply is sent for
/// such work. A record that cannot be read proves nothing.
pub(super) async fn fruitless(bus: &Bus, value: &Value, ask: &Value) -> bool {
    match over_without_result(bus, value, ask).await {
        Ok(over) => over,
        Err(error) => {
            tracing::warn!("the work of an ask is not known to be over: {error:#}");
            false
        }
    }
}

async fn over_without_result(bus: &Bus, value: &Value, ask: &Value) -> Result<bool> {
    let of = if ask["kind"] == "test" { RUNS } else { BUILDS };
    let Some(id) = ask["ref"].as_str() else {
        return Ok(false);
    };
    let Some(first) = origin(bus, of, value, ask, id).await? else {
        return Ok(false);
    };
    let request = &first["asked"]["request"];
    let tries = attempts(bus, of, id, |r| r["asked"]["request"] == *request).await?;
    let mut passed = tries.iter().filter(|r| !without_result(r));
    let Some(build) = passed.next() else {
        return Ok(!tries.is_empty());
    };
    // A build that passed is no reply where its tests are awaited.
    let mut row = ask.clone();
    if row.get("expected").is_none() {
        let kind = ask["kind"].as_str().unwrap_or_default();
        plan(&mut row, kind, &request["body"]);
    }
    let tests = matches!(row["expected"].as_str(), Some("release" | "custom"));
    if of != BUILDS || !tests || build["status"] != "pass" || passed.next().is_some() {
        return Ok(false);
    }
    let id = build["id"].as_str().context("missing build id")?;
    let runs = attempts(bus, RUNS, id, |r| {
        let event = &r["asked"]["event"];
        event["ask"] == ask["id"] && event["build"] == id
    })
    .await?;
    Ok(!runs.is_empty() && runs.iter().all(without_result))
}

/// The records of the work that `ours` takes, from `id` on, less those that a
/// `fresh` replaced, or whose reused result it replaced. None at all where an
/// attempt that takes over from one of these is not written yet. An id starts
/// with the second in which its work was asked for, by the clock of the host
/// that asked: records an hour older are not read.
async fn attempts(
    bus: &Bus,
    of: &str,
    id: &str,
    ours: impl Fn(&Value) -> bool,
) -> Result<Vec<Value>> {
    const SECOND: &str = "%Y%m%d-%H%M%S";
    let made = |id: &str| {
        let second = id.get(.."20261217-000000".len())?;
        chrono::NaiveDateTime::parse_from_str(second, SECOND).ok()
    };
    let from = made(id).map(|at| at - chrono::Duration::hours(1));
    let mut found = Vec::new();
    for name in bus.hub.doc_keys(of).await? {
        if made(name.strip_prefix(of).unwrap_or_default()) < from {
            continue;
        }
        if let Some(doc) = bus.hub.doc_get(&name).await?
            && ours(&doc.value)
        {
            found.push(doc.value);
        }
    }
    let (mut current, mut gone) = (Vec::new(), Vec::new());
    for r in &found {
        let mut replaced = r.get("replaced").cloned();
        if replaced.is_none()
            && let Some(from) = r["reused"]["from"].as_str()
        {
            let source = record(bus, of, from).await?;
            replaced = source.and_then(|s| s.get("replaced").cloned());
        }
        match replaced {
            Some(replaced) => gone.push((&r["id"], replaced)),
            None => current.push(r.clone()),
        }
    }
    for (_, replaced) in &gone {
        let by = replaced["by"].as_str().context("replaced by no work")?;
        let Some(fresh) = record(bus, of, by).await? else {
            return Ok(Vec::new());
        };
        // Another asker's `fresh` gives no reply here: an attempt that was made
        // again from `old` does. A run names that one, and is made again from a
        // result only once that is replaced. A build has only its id, which the
        // builder makes from the override. No clock proves the order.
        let others = !ours(&fresh);
        let made_from = |r: &Value, old: &Value| match of {
            BUILDS => replaced["override"]
                .as_str()
                .zip(old.as_str())
                .and_then(|(request, old)| answer_id(by, request, old))
                .is_some_and(|id| r["id"] == id),
            _ => r["retry_of"] == *old,
        };
        // Two attempts at this ask can have had the one result. It is asked
        // again for one of them, which answers for both.
        let again = |r: &Value| {
            gone.iter()
                .any(|(old, other)| other["by"] == by && made_from(r, old))
        };
        let taken_over = found.iter().any(|r| r["id"] == by || (others && again(r)));
        if !taken_over {
            return Ok(Vec::new());
        }
    }
    Ok(current)
}

/// The id under which the builder asks again for `old`, whose result the `fresh`
/// override `request` replaced by `by` for another asker: `next_id` in the
/// builder's `answer_again`. Were that rule to change, no attempt would have
/// this id, and the wait would stay.
fn answer_id(by: &str, request: &str, old: &str) -> Option<String> {
    let second = by.get(.."20261217-000000".len())?;
    let hash = Sha256::digest(format!("{request}:fresh-\"{old}\""));
    let hash = u64::from_be_bytes(hash[..8].try_into().ok()?) >> 1;
    Some(format!("{second}-{:06x}", hash & 0xff_ffff))
}

/// What a record and a summary both state is equal.
fn agrees(record: &Value, body: &Value) -> bool {
    [
        "id", "repo", "head", "base_sha", "host", "platform", "arch", "status", "kind", "build",
        "purpose", "unit", "steps", "tests",
    ]
    .iter()
    .all(|key| match (record.get(*key), body.get(*key)) {
        (Some(kept), Some(stated)) => kept == stated,
        _ => true,
    })
}

/// What a run restates of its build and of the plan that was asked: an
/// automatic run's frozen one, or a direct run's request.
fn restates(run: &Value, asked: &Value, build: &Value) -> bool {
    let of_build = |key: &&str| match (run.get(*key), build.get(*key)) {
        (Some(ran), Some(built)) => ran == built,
        _ => true,
    };
    ["repo", "head", "base_sha", "platform", "arch", "unit"]
        .iter()
        .all(of_build)
        && run["purpose"] == *asked.get("purpose").unwrap_or(&build["purpose"])
        && times(run) == times(asked)
        && trigger(run) == trigger(asked)
}

fn times(plan: &Value) -> u64 {
    plan["times"].as_u64().unwrap_or(1)
}

fn trigger(plan: &Value) -> &str {
    plan["worktree_trigger"].as_str().unwrap_or("full")
}

/// Whether an automatic run's frozen plan is the one that the seat's request
/// made and its build carries.
fn frozen(event: &Value, request: &Value, build: &Value) -> bool {
    let test = &build["test"];
    let planned = match event["purpose"].as_str() {
        Some("iterate" | "custom") => {
            request["test"]["steps"] == event["steps"]
                && times(&request["test"]) == times(event)
                && event["steps"].is_array()
        }
        _ => test["release"] == true && event.get("steps").is_none(),
    };
    planned
        && event["steps"] == test["steps"]
        && times(event) == times(test)
        && event["unit"] == build["unit"]
        && [build, request]
            .iter()
            .all(|of| event["purpose"] == of["purpose"])
}

/// Whether `build` is of the target that `request` names. A `note.build` states no unit
/// and no purpose, so only the record can show another one at the same head.
fn on_target(build: &Value, request: &Value) -> bool {
    [
        "repo", "head", "purpose", "unit", "platform", "arch", "host",
    ]
    .iter()
    .all(|key| request.get(*key).is_none_or(|asked| build[*key] == *asked))
}

/// Whether `request`, as a record of the work keeps it, is what the seat asked for: the
/// draft that the row holds until its service takes it, and the task and the scope that the
/// row states. A row from before states less.
fn as_asked(ask: &Value, request: &Value) -> bool {
    let mut asked = json!({});
    plan(
        &mut asked,
        ask["kind"].as_str().unwrap_or_default(),
        request,
    );
    let scope = [
        "head", "purpose", "platform", "arch", "for", "unit", "host", "expected", "of_build",
    ];
    // A test's request names no issue: its envelope does.
    let task = &ask["task"];
    let ours = !task.is_object()
        || (request["repo"] == task["repo"]
            && (ask["kind"] != "build" || request["issue"] == task["issue"]));
    ours && ask
        .get("request")
        .is_none_or(|draft| draft["body"] == *request)
        && scope
            .iter()
            .all(|key| ask.get(*key).is_none_or(|kept| asked[*key] == *kept))
}

/// Whether an automatic run took over from the work that it names: each retry from an
/// attempt at the same event that gave no result in force, and a `fresh` run from the one
/// whose record commits it. That one can be of another ask, whose result was reused, so
/// the successor that the tester froze there is what the run has to be.
async fn took_over(bus: &Bus, run: &Value) -> Result<bool> {
    let (mut run, mut seen) = (run.clone(), Vec::new());
    while !run["retry_of"].is_null() {
        let Some(id) = run["retry_of"].as_str().map(str::to_owned) else {
            return Ok(false);
        };
        if seen.contains(&id) {
            return Ok(false);
        }
        let Some(old) = record(bus, RUNS, &id).await? else {
            return Ok(false);
        };
        if old["asked"] != run["asked"]
            || old["build"] != run["build"]
            || !superseded(bus, RUNS, &old).await?
        {
            return Ok(false);
        }
        seen.push(id);
        run = old;
    }
    if run["replaces"].is_null() {
        return Ok(true);
    }
    let Some(id) = run["replaces"].as_str() else {
        return Ok(false);
    };
    let old = record(bus, RUNS, id).await?;
    Ok(old.is_some_and(|old| {
        old["replaced"]["by"] == run["id"]
            && ["id", "build", "asked"]
                .iter()
                .all(|key| old["replacement"][*key] == run[*key])
    }))
}

/// The original record of the work that `ask` waits for: of its reference, or
/// for an older row the one that the reply names.
async fn origin(
    bus: &Bus,
    of: &str,
    value: &Value,
    ask: &Value,
    named: &str,
) -> Result<Option<Value>> {
    let id = ask["ref"].as_str().unwrap_or(named);
    let Some(origin) = record(bus, of, id).await? else {
        return Ok(None);
    };
    let ours = asked_by(&origin, value, ask) && origin["asked"]["request"]["body"]["id"] == id;
    Ok(ours.then_some(origin))
}

/// The builder's or the tester's reply against the records of the work: the
/// row as verified, with the work that is in force. None: not proven.
async fn worked(bus: &Bus, value: &Value, ask: &Value, msg: &Message) -> Result<Option<Value>> {
    let body = &msg.body;
    let test = msg.env.kind == "note.test";
    let contract = if test {
        "note.test.v1"
    } else {
        "note.build.v1"
    };
    if msg.env.v != 1 || bus.check(contract, body).is_err() {
        return Ok(None);
    }
    // A release pass is clean in the run's own record too.
    let release = body["kind"] == "release" && body["status"] == "pass";
    let direct = ask["kind"] == "test";
    let Some(named) = body["id"].as_str() else {
        return Ok(None);
    };
    let Some(build_id) = body[if test { "build" } else { "id" }].as_str() else {
        return Ok(None);
    };
    let run = if test {
        let Some(run) = record(bus, RUNS, named).await? else {
            return Ok(None);
        };
        if !agrees(&run, body)
            || (release && !clean(&run))
            || run["build"] != build_id
            || !targets(&run, value)
            || !in_force(bus, RUNS, &run).await?
        {
            return Ok(None);
        }
        Some(run)
    } else {
        None
    };
    let Some(build) = record(bus, BUILDS, build_id).await? else {
        return Ok(None);
    };
    // A direct test may run another seat's build: its wait is for the run.
    if !(direct || targets(&build, value))
        || !(test || agrees(&build, body))
        || !in_force(bus, BUILDS, &build).await?
    {
        return Ok(None);
    }
    // A per-host sender is the host of the work that it states.
    let (unit, work_host) = match &run {
        Some(run) => ("tester", &run["host"]),
        None => ("builder", &build["host"]),
    };
    if bus
        .senders
        .host(unit, &msg.env.sender)
        .flatten()
        .is_some_and(|host| *work_host != host || body["host"] != host)
    {
        return Ok(None);
    }
    // The saved request, the address and the work that succeeded it.
    let (request, work) = if direct {
        let run = run.as_ref().context("a test reply without its run")?;
        let Some(first) = origin(bus, RUNS, value, ask, named).await? else {
            return Ok(None);
        };
        let request = &first["asked"]["request"]["body"];
        if !succeeds(bus, RUNS, &first, run).await?
            || request["build"] != build_id
            || request.get("repo").is_some_and(|repo| run["repo"] != *repo)
        {
            return Ok(None);
        }
        (first["asked"]["request"]["body"].clone(), named)
    } else {
        let Some(first) = origin(bus, BUILDS, value, ask, build_id).await? else {
            return Ok(None);
        };
        let request = first["asked"]["request"]["body"].clone();
        if !succeeds(bus, BUILDS, &first, &build).await? || !on_target(&build, &request) {
            return Ok(None);
        }
        (request, build_id)
    };
    if !as_asked(ask, &request) {
        return Ok(None);
    }
    // The selector agrees everywhere that names it, absence included.
    let selector = build["asked"]["request"]["body"].get("for");
    if let Some(run) = &run {
        let event = &run["asked"]["event"];
        if !restates(run, if direct { &request } else { event }, &build) {
            return Ok(None);
        }
        if !direct {
            // A later attempt at an automatic run is the one finished one.
            let again = run.get("retry_of").is_some() || run.get("replaces").is_some();
            // The tester starts one for a build that passed, and copies that build's host.
            let builder = match run.get("builder") {
                Some(host) => *host == build["host"],
                None => request.get("host").is_none(),
            };
            if ask["id"] != event["ask"]
                || event["build"] != build_id
                || build["status"] != "pass"
                || !builder
                || !frozen(event, &request, &build)
                || (again && !(took_over(bus, run).await? && sole(bus, RUNS, run).await?))
                || !targets(event, value)
                || (event.get("notify").is_none() && event.get("notify_parts").is_none())
                || (body["kind"] == "custom" && event.get("for") != build.get("for"))
            {
                return Ok(None);
            }
        }
        if run.get("for") != build.get("for") || body.get("for") != build.get("for") {
            return Ok(None);
        }
    }
    if build.get("for") != selector {
        return Ok(None);
    }
    // A test ran the artifacts that `for` names. A build's own failure stands
    // whatever became of them, and no other reply follows it.
    if test && let Some(named) = build["for"].as_str() {
        let Some(artifact) = record(bus, BUILDS, named).await? else {
            return Ok(None);
        };
        if !in_force(bus, BUILDS, &artifact).await? {
            return Ok(None);
        }
    }
    // The reads above take time, and a `fresh` can replace the work in it. So the
    // records of the work itself are the last that are read.
    let run_id = run.as_ref().map(|_| named);
    for (of, id) in run_id
        .map(|id| (RUNS, id))
        .into_iter()
        .chain([(BUILDS, build_id)])
    {
        let Some(now) = record(bus, of, id).await? else {
            return Ok(None);
        };
        if !in_force(bus, of, &now).await? {
            return Ok(None);
        }
    }
    // An older row recovers its scope from the request, omitted selectors too.
    let mut row = ask.clone();
    if row.get("expected").is_none() {
        plan(&mut row, ask["kind"].as_str().unwrap_or_default(), &request);
    }
    row["ref"] = json!(work);
    Ok(candidate(&bus.senders, value, &row, msg).then_some(row))
}

/// A wait that a reply ends: its snapshot and the document that holds its row.
pub(super) struct Match {
    pub ask: Value,
    pub source: String,
}

/// What admission makes of `msg`: the wait that it ends, among the waits of
/// the document `name` and of `parent`, the control seat's own from before its
/// topics. None: the note waits, being a reply to a build or a test wait that
/// is not proven.
pub(super) async fn admit(
    bus: &Bus,
    (name, value): (&str, &Value),
    parent: Option<(&str, &Value)>,
    msg: &Message,
) -> Result<Option<Option<Match>>> {
    let mut held = false;
    for (name, value) in std::iter::once((name, value)).chain(parent) {
        for ask in list(value, "asks") {
            if !candidate(&bus.senders, value, ask, msg) {
                continue;
            }
            match prove(bus, value, ask, msg).await {
                Ok(Some(snapshot)) => {
                    return Ok(Some(Some(Match {
                        ask: snapshot,
                        source: name.into(),
                    })));
                }
                Ok(None) => held |= dispatch::waiting(ask),
                // What cannot be read proves nothing: the reply waits for
                // another look, and the other seats go on.
                Err(error) => {
                    tracing::warn!("a reply to {name} is not proven: {error:#}");
                    held = true;
                }
            }
        }
    }
    Ok((!held).then_some(None))
}

/// Whether `msg` is the release pass of the Ready build that `found` is the wait
/// for. Roles makes Ready of it with no model (units/roles/src/replies.rs, `ready`).
pub(super) fn makes_ready(msg: &Message, found: Option<&Match>) -> bool {
    let body = &msg.body;
    found.is_some_and(|found| found.ask["kind"] == "build" && found.ask["purpose"] == "ready")
        && msg.env.kind == "note.test"
        && body["kind"] == "release"
        && body["purpose"] == "ready"
        && body["status"] == "pass"
}

/// Whether `msg` still ends the wait that it was found to end. The records are
/// the builder's and the tester's: a `fresh` or an `again` can come after the
/// first look, so this is the last read before the note is claimed. No write of
/// the hub covers both documents: one that lands between this and the claim is
/// not seen.
pub(super) async fn stands(
    bus: &Bus,
    of: (&str, &Value),
    parent: Option<(&str, &Value)>,
    msg: &Message,
    found: &Match,
) -> Result<bool> {
    let now = admit(bus, of, parent, msg).await?.flatten();
    Ok(now.is_some_and(|now| now.ask == found.ask && now.source == found.source))
}

/// The ids of the asks of `value` that the admission of `msg` ends: those that
/// its closure closes, and the one that its reply was proven to answer.
pub(super) fn ends(name: &str, value: &Value, msg: &Message, found: Option<&Match>) -> Value {
    let mut ids = dispatch::closed(value, msg);
    if let Some(found) = found
        && found.source == name
        && let Some(ids) = ids.as_array_mut()
    {
        ids.push(found.ask["id"].clone());
    }
    ids
}

/// The private reservation of a match by the turn that admits `note`.
pub(super) fn claim(turn: &mut Value, note: &str, at: Option<Revision>, found: &Match) {
    turn["claim"] = json!({"note":note,"at":at.map(|r| r.0),"match":found.ask,
        "source":found.source});
}

/// The claim is proven: keep its snapshot, and retire the waits of this
/// document. A claim on another document's wait stays until that is retired.
pub(super) fn commit(name: &str, value: &mut Value) {
    let claim = value["turn"]["claim"].clone();
    if claim.is_object() {
        // A question's answer is no match that roles reads.
        if claim["match"]["kind"] != "question"
            && let Some(note) = claim["note"].as_str()
        {
            value["turn"]["matched"][note] = claim["match"].clone();
        }
        if claim["source"] == name
            && let Some(turn) = value["turn"].as_object_mut()
        {
            turn.remove("claim");
        }
    }
    let ids = value["turn"]["answers"].clone();
    dispatch::clear(value, &ids);
}

/// Keep the admitted turn's match and claim in the job, and give the request's
/// notes their matches, which roles reads.
pub(super) fn matched(job: &mut Job, turn: &Value) {
    for key in ["matched", "claim"] {
        if let Some(value) = turn.get(key) {
            job.turn[key] = value.clone();
        }
    }
    let Some(notes) = job.request["notes"].as_array_mut() else {
        return;
    };
    for note in notes {
        if let Some(id) = note["note"]["env"]["id"].as_str()
            && let Some(found) = turn["matched"].get(id)
        {
            note["matched"] = found.clone();
        }
    }
}

/// The ids of every outstanding ask of the seat, as a handoff names them.
pub(super) fn outstanding(value: &Value) -> Value {
    list(value, "asks")
        .iter()
        .map(|ask| ask["id"].clone())
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    const H1: &str = "1111111111111111111111111111111111111111";

    fn layout(per_host: bool) -> Senders {
        let unit = |name: &str| {
            let text = format!("unit = \"{name}\"\nidentity = \"{name}\"\nper_host = {per_host}\n");
            (name.to_owned(), text)
        };
        let common = "operator = \"operator\"\nstream = []\n";
        let files = [
            ("common".to_owned(), common.to_owned()),
            unit("builder"),
            unit("tester"),
        ];
        Senders::of(Layout::from_files(&files).unwrap())
    }

    fn note(kind: &str, sender: &str, to: &str, body: &Value) -> Message {
        let env = json!({"id":"n-1","kind":kind,"v":1,"time":"20261218T000000Z","sender":sender,
            "to":to,"about":{"repo":"demo","issue":12,"ask":"ask-a"}});
        let bytes = serde_json::to_vec(&json!({"env":env,"body":body})).unwrap();
        Message::decode(&bytes, kit::Place::new("notes", 1)).unwrap()
    }

    fn pass(kind: &str) -> Value {
        json!({"status":"pass","kind":kind,"head":H1,"platform":"linux","arch":"x86_64",
            "tests":{"passed":1,"failed":0,"skipped":0},"steps":[{"status":"pass"}]})
    }

    fn row(kind: &str, expected: &str) -> Value {
        json!({"id":"ask-a","kind":kind,"task":{"repo":"demo","issue":12},"head":H1,
            "platform":"linux","arch":"x86_64","expected":expected})
    }

    #[test]
    fn a_reply_is_from_the_configured_identity_of_its_unit() {
        let seat = json!({"seat":{"kind":"control","name":"desk"}});
        for (ask, expected, kind, unit, other) in [
            ("build", "build", "note.build", "builder", "tester"),
            ("build", "release", "note.test", "tester", "builder"),
            ("test", "custom", "note.test", "tester", "builder"),
        ] {
            let body = pass(expected);
            let takes = |by: &Senders, sender: &str| {
                let msg = note(kind, sender, "desk", &body);
                candidate(by, &seat, &row(ask, expected), &msg)
            };
            let at = format!("{unit}.build-a");
            let refused = [
                format!("{unit}.build-a.more"),
                format!("{unit}_build-a"),
                format!("{other}.build-a"),
                other.to_owned(),
                "bridge.build-a".to_owned(),
            ];
            for (per_host, good, bad) in [(false, unit, at.as_str()), (true, at.as_str(), unit)] {
                let by = layout(per_host);
                assert!(takes(&by, good), "{kind} from {good}");
                assert!(!takes(&by, bad), "{kind} from {bad}");
                for sender in &refused {
                    assert!(!takes(&by, sender), "{kind} from {sender}");
                }
            }
            // The right host, answering another wait, or another seat.
            let msg = note(kind, &at, "desk", &body);
            let mut another = row(ask, expected);
            another["id"] = json!("ask-b");
            assert!(!candidate(&layout(true), &seat, &another, &msg));
            let mut another = row(ask, expected);
            another["task"]["issue"] = json!(13);
            assert!(!candidate(&layout(true), &seat, &another, &msg));
            let msg = note(kind, &at, "other", &body);
            assert!(!candidate(&layout(true), &seat, &row(ask, expected), &msg));
        }
    }

    #[test]
    fn a_seat_of_parts_never_answers_to_a_control_name() {
        let msg = note("note.build", "builder", "impl", &pass("build"));
        for seat in [
            json!({"kind":"worker","role":"impl","repo":"demo","issue":12}),
            json!({"kind":"topic","name":"impl","repo":"demo","issue":12}),
        ] {
            let seat = json!({"seat":seat});
            assert!(!candidate(
                &layout(false),
                &seat,
                &row("build", "build"),
                &msg
            ));
        }
        let control = json!({"seat":{"kind":"control","name":"impl"}});
        assert!(candidate(
            &layout(false),
            &control,
            &row("build", "build"),
            &msg
        ));
    }

    #[test]
    fn a_request_says_which_reply_ends_its_wait() {
        for (body, expected) in [
            (json!({"purpose":"iterate"}), "build"),
            (json!({"purpose":"iterate","test":{}}), "custom"),
            (
                json!({"purpose":"iterate","test":{"release":true}}),
                "release",
            ),
            (json!({"purpose":"ready"}), "release"),
            (json!({"purpose":"custom"}), "custom"),
        ] {
            let mut ask = json!({"id":"ask-a","kind":"build"});
            plan(&mut ask, "build", &body);
            assert_eq!(ask["expected"], expected, "{body}");
        }
        // A direct test is a custom run, whatever purpose it names.
        for purpose in ["nightly", "ready"] {
            let mut ask = json!({"id":"ask-a","kind":"test"});
            plan(&mut ask, "test", &json!({"purpose":purpose,"build":"b"}));
            assert_eq!(
                (&ask["expected"], &ask["of_build"]),
                (&json!("custom"), &json!("b"))
            );
        }
        // A successful build that awaits tests keeps the wait; a failure ends any.
        for expected in ["build", "custom", "release"] {
            let ask = row("build", expected);
            assert_eq!(
                built(&ask, &pass("build")),
                expected == "build",
                "{expected}"
            );
            let mut failed = pass("build");
            failed["status"] = json!("fail");
            assert!(built(&ask, &failed), "{expected}");
            failed["status"] = json!("not-run");
            assert!(!built(&ask, &failed), "{expected}");
        }
        // Each requested OS and CPU, and the head.
        let ask = row("build", "release");
        assert!(tested(&ask, &pass("release")));
        for (key, value) in [
            ("platform", json!("macos")),
            ("arch", json!("arm64")),
            ("head", json!("2222222222222222222222222222222222222222")),
            ("kind", json!("custom")),
        ] {
            let mut body = pass("release");
            body[key] = value;
            assert!(!tested(&ask, &body), "{key}");
        }
        let mut body = pass("release");
        body["tests"]["failed"] = json!(1);
        assert!(!tested(&ask, &body));
    }

    #[test]
    fn a_record_of_another_request_is_not_what_the_row_asked() {
        let body = json!({"id":"b-1","repo":"demo","issue":12,"head":H1,"purpose":"ready",
            "unit":"demo","host":"build-a","test":{"release":true}});
        let task = json!({"repo":"demo","issue":12});
        let mut sent = json!({"id":"ask-a","kind":"build","ref":"b-1","task":task});
        plan(&mut sent, "build", &body);
        assert!(as_asked(&sent, &body));
        assert!(public(&sent).get("unit").is_none() && public(&sent).get("host").is_none());
        // A row from before states no scope: until the request is taken its draft does.
        let older = json!({"id":"ask-a","kind":"build","ref":"b-1"});
        let mut draft = older.clone();
        draft["request"] = json!({"body":body});
        assert!(as_asked(&older, &body) && as_asked(&draft, &body));
        for (key, value) in [
            ("repo", json!("other")),
            ("issue", json!(13)),
            ("issue", Value::Null),
            ("unit", json!("other")),
            ("purpose", json!("iterate")),
            ("host", json!("build-b")),
            ("host", Value::Null),
            ("head", json!("2222222222222222222222222222222222222222")),
        ] {
            let mut other = body.clone();
            other[key] = value;
            assert!(!as_asked(&sent, &other), "{key}");
            assert!(!as_asked(&draft, &other), "{key}");
        }
        let ask = json!({"id":"ask-t","kind":"test","expected":"custom","of_build":"b-1",
            "task":task});
        assert!(as_asked(&ask, &json!({"repo":"demo","build":"b-1"})));
        assert!(!as_asked(&ask, &json!({"repo":"demo","build":"b-2"})));
        assert!(!as_asked(&ask, &json!({"repo":"other","build":"b-1"})));
    }

    #[test]
    fn a_helpers_report_matches_the_event_that_asked() {
        let ask = json!({"id":"ask-a","kind":"debug","ref":"b-1","ref_kind":"build"});
        let takes = |role: &str, body: Value| {
            let env = json!({"id":"n-1","kind":"note.report","v":1,"time":"20261218T000000Z",
                "sender":"bridge.host-a","role":role,"to":"desk"});
            let bytes = serde_json::to_vec(&json!({"env":env,"body":body})).unwrap();
            let msg = Message::decode(&bytes, kit::Place::new("notes", 1)).unwrap();
            helper(&ask, &msg)
        };
        let good = json!({"of":"debug","ask":"ask-a","build":"b-1"});
        assert!(takes("debugger", good.clone()));
        assert!(!takes("test-writer", good));
        for body in [
            json!({"of":"tests","ask":"ask-a","build":"b-1"}),
            json!({"of":"debug","ask":"ask-b","build":"b-1"}),
            json!({"of":"debug","ask":"ask-a","build":"b-2"}),
            json!({"of":"debug","ask":"ask-a","run":"b-1"}),
        ] {
            assert!(!takes("debugger", body));
        }
        // A test writer's report states its build and no run beside it.
        let ask = json!({"id":"ask-a","kind":"tests","ref":"b-1","ref_kind":"build"});
        let takes = |body: Value| {
            let env = json!({"id":"n-1","kind":"note.report","v":1,"time":"20261218T000000Z",
                "sender":"bridge.host-a","role":"test-writer","to":"desk"});
            let bytes = serde_json::to_vec(&json!({"env":env,"body":body})).unwrap();
            let msg = Message::decode(&bytes, kit::Place::new("notes", 1)).unwrap();
            helper(&ask, &msg)
        };
        assert!(takes(json!({"of":"tests","ask":"ask-a","build":"b-1"})));
        assert!(!takes(
            json!({"of":"tests","ask":"ask-a","build":"b-1","run":"r-1"})
        ));
    }

    /// The refusal is the coordinator's alone, of the one ask, and no helper's.
    #[test]
    fn only_the_coordinators_own_word_refuses_an_ask() {
        let seat = json!({"kind":"worker","role":"impl","repo":"demo","issue":12});
        let value = json!({"seat":seat});
        let env = json!({"id":"n-1","kind":"note.report","v":3,"time":"20261218T000000Z",
            "sender":"coordinator","about":{"ask":"ask-a"},"to_parts":seat});
        let takes = |kind: &str, env: &Value, body: Value| {
            let ask = json!({"id":"ask-a","kind":kind,"ref":"b-1","ref_kind":"build"});
            let bytes = serde_json::to_vec(&json!({"env":env,"body":body})).unwrap();
            let msg = Message::decode(&bytes, kit::Place::new("notes", 1)).unwrap();
            candidate(&Senders::default(), &value, &ask, &msg)
        };
        for kind in ["debug", "tests"] {
            let body = json!({"of":kind,"ask":"ask-a","build":"b-1","text":"None starts."});
            assert!(takes(kind, &env, body.clone()), "{kind}");
            for (key, other) in [
                ("sender", json!("bridge.host-a")),
                ("sender", json!("builder")),
                ("role", json!("debugger")),
                ("v", json!(1)),
                ("v", json!(2)),
                ("v", json!(4)),
            ] {
                let mut env = env.clone();
                env[key] = other;
                assert!(!takes(kind, &env, body.clone()), "{kind} {key}");
            }
            for (key, other) in [("of", "review"), ("ask", "ask-b")] {
                let mut body = body.clone();
                body[key] = json!(other);
                assert!(!takes(kind, &env, body), "{kind} {key}");
            }
        }
        let body = json!({"of":"debug","ask":"ask-a","text":"None starts."});
        assert!(!takes("build", &env, body));
    }

    /// A dot in a configured identity is not the one before a host.
    #[test]
    fn a_host_is_the_suffix_after_the_configured_identity() {
        for per_host in [false, true] {
            let text =
                format!("unit = \"builder\"\nidentity = \"farm.builder\"\nper_host = {per_host}\n");
            let files = [
                (
                    "common".to_owned(),
                    "operator = \"operator\"\nstream = []\n".to_owned(),
                ),
                ("builder".to_owned(), text),
            ];
            let by = Senders::of(Layout::from_files(&files).unwrap());
            if per_host {
                assert_eq!(by.host("builder", "farm.builder.a"), Some(Some("a")));
                assert_eq!(by.host("builder", "farm.builder"), None);
            } else {
                assert_eq!(by.host("builder", "farm.builder"), Some(None));
                assert_eq!(by.host("builder", "farm.builder.a"), None);
            }
        }
    }

    #[test]
    fn a_frozen_plan_is_the_one_asked_and_built() {
        let event = json!({"purpose":"iterate","unit":"demo","steps":["unit"],"times":2});
        let request = json!({"purpose":"iterate","test":{"steps":["unit"],"times":2}});
        let build = json!({"purpose":"iterate","unit":"demo",
            "test":{"steps":["unit"],"times":2}});
        assert!(frozen(&event, &request, &build));
        for (key, value) in [
            ("steps", json!(["lint"])),
            ("times", json!(1)),
            ("purpose", json!("custom")),
            ("unit", json!("other")),
        ] {
            let mut other = event.clone();
            other[key] = value;
            assert!(!frozen(&other, &request, &build), "{key}");
        }
        // The build's plan and the request's each have to agree.
        for key in ["steps", "times"] {
            let mut built = build.clone();
            built["test"][key] = json!(null);
            assert!(!frozen(&event, &request, &built), "{key}");
            let mut asked = request.clone();
            asked["test"][key] = json!(null);
            assert!(!frozen(&event, &asked, &build), "{key}");
        }
    }

    /// A record that cannot be read proves nothing, and fails no admission: the
    /// reply waits. So does a note of another version than the bridge reads.
    #[tokio::test(start_paused = true)]
    async fn a_reply_that_cannot_be_checked_waits() {
        let contracts = std::path::PathBuf::from("../../contracts");
        let p = kit::testing::player::Player::new(std::slice::from_ref(&contracts)).unwrap();
        let hub = p.connect("bridge.one");
        let memory = p.hub.clone();
        let bus = Bus {
            hub,
            contracts: Arc::new(Mutex::new(p.contracts)),
            publications: Default::default(),
            bound: Default::default(),
            senders: Default::default(),
            link: None,
        };
        // The bridge reads none of the builder's records.
        memory.reads("bridge", &["evt.roles.>".to_owned()]);
        let value = json!({"seat":{"kind":"control","name":"desk"},
            "asks":[{"id":"ask-a","kind":"build","ref":"20261217-000000-aaaaaa"}]});
        let note = |v: u32| {
            let env = json!({"id":"n-1","kind":"note.build","v":v,"time":"20261218T000000Z",
                "sender":"builder","to":"desk","about":{"ask":"ask-a"}});
            let body = json!({"v":1,"id":"20261217-000000-aaaaaa","repo":"demo","head":H1,
                "host":"build-a","platform":"linux","executor":"local","status":"pass",
                "steps":[],"started_at":"20261217T000000Z","log_dir":""});
            let bytes = serde_json::to_vec(&json!({"env":env,"body":body})).unwrap();
            Message::decode(&bytes, kit::Place::new("notes", 1)).unwrap()
        };
        for v in [1, 2] {
            let msg = note(v);
            let of = ("doc.bridge.seat.control.desk", &value);
            let found = admit(&bus, of, None, &msg).await.unwrap();
            assert!(found.is_none(), "{v}");
        }
        assert!(!memory.refused_reads().is_empty());
    }
}
