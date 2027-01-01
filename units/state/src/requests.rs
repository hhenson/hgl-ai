//! A result answers an envelope, even when a retry changes the work ID.
//! The publisher is the builder or tester. Only the result names the asker.
use super::*;
use hgl_ai_kit::hub::{Seat, is_host};
use serde::{Deserialize, Serialize};

/// The singleton tester or the tester of one fleet host.
pub(super) fn is_tester(sender: &str) -> bool {
    sender == "tester" || sender.strip_prefix("tester.").is_some_and(is_host)
}

#[derive(Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub(super) struct Request {
    pub seat: String,
    task: Option<Task>,
    pub ask: String,
}

impl Request {
    pub fn for_task(&self, t: &Task) -> bool {
        self.task.as_ref() == Some(t)
    }

    pub fn read(e: &Event) -> Result<Option<Self>, ()> {
        let b = e.b;
        let env = &e.msg.env;
        if env.sender.split('.').next() != Some(e.unit) {
            return Err(());
        }
        let parts = b.get("notify_parts");
        let target = match (b.get("notify"), parts) {
            (None, None) => None,
            (Some(Value::String(name)), None) => Some(Seat::Control { name: name.clone() }),
            (None, Some(parts)) if e.kind != "evt.builder.built" || env.v >= 2 => {
                let seat = serde_json::from_value::<Seat>(parts.clone()).map_err(|_| ())?;
                if matches!(seat, Seat::Control { .. }) {
                    return Err(());
                }
                Some(seat)
            }
            _ => return Err(()),
        };
        // A custom test can use a gate build's artifacts. Its purpose is
        // inherited from the build, while its kind identifies role work.
        let role = match (e.unit, text(&b["kind"])) {
            ("tester", "custom") => true,
            ("tester", "rehearsal") => false,
            _ => !matches!(
                text(&b["purpose"]),
                "gate" | "release" | "artifact" | "nightly"
            ),
        };
        if !role {
            return if target.is_none() { Ok(None) } else { Err(()) };
        }
        let Some(ask) = e.about["ask"].as_str() else {
            // Some historical control summaries predate ask correlation.
            return if target.is_none() || (parts.is_none() && env.v == 1) {
                Ok(None)
            } else {
                Err(())
            };
        };
        // The operator can ask for a build with no seat: none waits for it.
        let Some(target) = target else {
            return Ok(None);
        };
        let seat = target.key().map_err(|_| ())?;
        Ok(Some(Self {
            seat,
            task: e.task(),
            ask: ask.into(),
        }))
    }
}

#[derive(Clone, Serialize, Deserialize)]
struct Pending {
    request: Request,
    wait: Value,
    custom: bool,
    place: u64,
    // Of its last report: when its work started, as the host has it, and
    // whether it is a `fresh` one or a retry of that.
    started: String,
    fresh: bool,
}

impl Pending {
    fn stopped(&self) -> bool {
        self.wait["result"] == "not-run"
    }

    /// Whether the work that `e` reports is known to be from after this stop:
    /// it names it, or one host started both. Clocks of two hosts can differ.
    fn precedes(&self, e: &Event) -> bool {
        let shown = &self.wait[if e.unit == "tester" {
            "run_id"
        } else {
            "build_id"
        }];
        let host = &e.b["host"];
        (e.b["retry_of"].is_string() && e.b["retry_of"] == *shown)
            || (host.is_string()
                && *host == self.wait[e.unit]
                && text(&e.b["started_at"]) > self.started.as_str())
    }
}

#[derive(Clone, Serialize, Deserialize)]
struct Build {
    // Tester reports the handed-off ID. Fresh replaces the original work.
    id: String,
    work: String,
}

/// A verdict that waits for its build.
#[derive(Clone, Serialize, Deserialize)]
struct Early {
    message: Value,
    place: Place,
}

/// What a Ready build was made from.
#[derive(Clone, PartialEq, Serialize, Deserialize)]
struct Source {
    head: Value,
    base_sha: Value,
    tree: Value,
}

impl Source {
    fn read(b: &Value) -> Self {
        Self {
            head: b["head"].clone(),
            base_sha: b["base_sha"].clone(),
            tree: b["tree"].clone(),
        }
    }

    // The reader check of evt.tester.verdict.v2. A verdict of the head alone
    // need not state the tree.
    fn tested_by(&self, b: &Value) -> bool {
        let mut tested = Self::read(b);
        if tested.base_sha.is_null() && tested.tree.is_null() {
            tested.tree = self.tree.clone();
        }
        *self == tested
    }
}

fn retry_wait(e: &Event) -> Value {
    let b = e.b;
    let test = e.unit == "tester";
    let on = if test { "test" } else { "build" };
    let mut wait = json!({"on":on, "since":e.stamp, "ask":e.about["ask"],
        "result":"not-run", "reason":b["reason"]});
    wait[if test { "run_id" } else { "build_id" }] = b["id"].clone();
    wait[e.unit] = b["host"].clone();
    if let Some(cause) = b.get("not_run_cause") {
        wait["cause"] = cause.clone();
    }
    wait
}

// Fresh names the verdict it replaces. Again names the attempt that it
// retries, and carries that attempt's `replaces` on. An older tester gives
// neither on again. Any result may be published before its predecessors.
// Preserve every verdict until explicit replacement evidence accounts for
// it, even if another unlinked verdict arrived later.
#[derive(Clone, Default, Serialize, Deserialize)]
struct Release {
    verdicts: BTreeMap<String, RunStart>,
    replaced: BTreeSet<String>,
    starts: BTreeMap<String, u64>,
    // In the order of EVT. A linked retry can remove one, and then an earlier
    // one can stand again.
    stops: Vec<Stopped>,
}

#[derive(Clone, Serialize, Deserialize)]
struct RunStart {
    tester: String,
    stamp: String,
    place: Option<u64>,
}

impl RunStart {
    fn later_than(&self, other: &Self) -> Option<bool> {
        // Recovery can publish a start after its retry has already
        // finished. Distinct stored stamps on one tester take precedence.
        if self.tester == other.tester && self.stamp != other.stamp {
            return Some(self.stamp > other.stamp);
        }
        Some(self.place? > other.place?)
    }
}

#[derive(Clone, Serialize, Deserialize)]
struct Stopped {
    wait: Value,
    start: RunStart,
    fresh: bool,
    // It gave way to a stop whose place a retry has taken since.
    lost: bool,
}

impl Stopped {
    fn supersedes(&self, old: &Self) -> bool {
        if let Some(later) = self.start.later_than(&old.start) {
            return later;
        }
        // At equal precision keep the stop of again, linked or not, over a
        // late fresh stop that only names the old verdict.
        !self.fresh || old.fresh
    }
}

enum Change {
    Keep,
    Settle,
    Wait(Value),
}

impl Release {
    fn latest(&self) -> Option<&Stopped> {
        let stops = self.stops.iter().filter(|stop| !stop.lost);
        stops.reduce(|old, stop| if stop.supersedes(old) { stop } else { old })
    }

    // A retry took the place of the run `old`. What that run had displaced
    // stays displaced, but for the last retry of the chain, and for a fresh
    // stop that is not known to be older: it can replace the retry's verdict.
    fn retire(&mut self, old: &str, last: &str) {
        let latest = self.latest().is_some_and(|s| s.wait["run_id"] == old);
        if let Some(n) = self.stops.iter().position(|s| s.wait["run_id"] == old) {
            let gone = self.stops.remove(n);
            // A second delivery of it goes too.
            self.stops.retain(|s| s.wait["run_id"] != old);
            for stop in &mut self.stops {
                if latest && (!stop.fresh || gone.start.later_than(&stop.start) == Some(true)) {
                    stop.lost = true;
                }
            }
        }
        for stop in &mut self.stops {
            if stop.wait["run_id"] == last {
                stop.lost = false;
            }
        }
    }

    // `retried` has each attempt that a retry names, this result's too.
    // `shown` is the run whose stop the seat shows.
    fn record(&mut self, e: &Event, retried: &pipeline::Retries, shown: &Value) -> Change {
        let parent = e.b["replaces"].as_str();
        let retry_of = e.b["retry_of"].as_str();
        // Without `retry_of` it is the fresh result again. A retry has the
        // same `replaces` and is an attempt of its own.
        if let Some(id) = parent
            && !self.replaced.insert(id.into())
            && retry_of.is_none()
        {
            return Change::Keep;
        }
        if let Some(old) = retry_of {
            self.retire(old, pipeline::heir(retried, old));
        }
        let work = pipeline::ResultWork::read(e).id;
        let start = RunStart {
            tester: text(&e.b["host"]).into(),
            stamp: text(&e.b["started_at"]).into(),
            place: self.starts.get(text(&e.b["id"])).copied(),
        };
        if retried.contains_key(&work) {
            // Its retry came first and stands in its place. What this one
            // replaced still counts.
        } else if e.kind == "evt.tester.verdict" {
            self.verdicts.entry(work).or_insert(start);
        } else {
            self.stops.push(Stopped {
                wait: retry_wait(e),
                start,
                fresh: parent.is_some() && retry_of.is_none(),
                lost: false,
            });
        }

        let mut active = self
            .verdicts
            .iter()
            .filter(|(id, _)| !self.replaced.contains(*id) && !retried.contains_key(*id))
            .map(|(_, start)| start)
            .peekable();
        let latest = self.latest();
        if active.peek().is_none() {
            return latest.map_or(Change::Keep, |stop| Change::Wait(stop.wait.clone()));
        }
        // An older verdict might still be linked to the stop by a
        // missing predecessor. A later live verdict settles it already.
        if let Some(stop) = latest
            && self
                .replaced
                .iter()
                .any(|id| !self.verdicts.contains_key(id))
            && !active.any(|start| start.later_than(&stop.start) == Some(true))
        {
            let Some(old) = retry_of else {
                return Change::Keep;
            };
            // The link tells what stands in the place of the named stop.
            let last = pipeline::heir(retried, old);
            if !self.verdicts.contains_key(last) || self.replaced.contains(last) {
                return if shown == old {
                    Change::Wait(stop.wait.clone())
                } else {
                    Change::Keep
                };
            }
        }
        // Hide the stop while a verdict stands. Its replacement and
        // the retry of that replacement may both precede it on EVT.
        Change::Settle
    }
}

// Either producer can publish a not-run after its retry has finished.
// Keep judged work past settlement so only a fresh replacement can reopen it.
#[derive(Clone, Default, Serialize, Deserialize)]
struct Attempts {
    build: Option<Build>,
    replaced: BTreeSet<String>,
    retried: pipeline::Retries,
    // The stops of custom tests of this build that no verdict has settled, the
    // one that stands last.
    stops: Vec<Value>,
    release: Release,
    // The bridge ended the ask with no answer. No later result is waited for.
    over: bool,
}

impl Attempts {
    fn accepts(
        &self,
        e: &Event,
        pending: Option<&Pending>,
        fresh: &BTreeMap<String, String>,
    ) -> bool {
        let b = e.b;
        let work = pipeline::ResultWork::read(e);
        if self.replaced.iter().any(|id| work.uses(id)) {
            return false;
        }
        if e.unit == "builder" {
            return match &self.build {
                Some(build) => {
                    // Again can answer either the original or a follower.
                    // A copied failure advances the work just like a pass.
                    b["replaces"] == build.work
                        || copied_source(e).and_then(|id| fresh.get(id)) == Some(&build.work)
                }
                None => pending.is_some_and(|p| p.wait["on"] == "build"),
            };
        }
        if self
            .build
            .as_ref()
            .is_some_and(|build| b["build"] != build.id)
            || b["replaces"]
                .as_str()
                .is_some_and(|id| self.replaced.contains(id))
        {
            return false;
        }
        if let Some(p) = pending {
            return p.wait["on"] == "test" && p.custom == (b["kind"] == "custom");
        }
        b["kind"] == "release" && !self.release.verdicts.is_empty()
    }

    fn record(&mut self, e: &Event) {
        let b = e.b;
        if e.unit == "tester"
            && let Some(id) = b["retry_of"].as_str()
        {
            let work = pipeline::ResultWork::read(e).id;
            self.retried.insert(id.into(), work);
        }
        if e.unit == "builder" {
            if let Some(id) = b["replaces"].as_str() {
                self.replaced.insert(id.into());
            }
            if let Some(old) = &self.build {
                self.replaced.insert(old.id.clone());
                self.replaced.insert(old.work.clone());
            }
            self.release = Release::default();
            self.stops.clear();
            // Again carries the same replaces as a fresh build that did
            // not run. Keep requiring that link until the retry runs.
            if e.kind == "evt.builder.built" {
                self.build = Some(Build {
                    id: text(&b["id"]).into(),
                    work: pipeline::ResultWork::read(e).id,
                });
            }
        } else if self.build.is_none()
            && let Some(id) = b["build"].as_str()
        {
            self.build = Some(Build {
                id: id.into(),
                work: id.into(),
            });
        }
    }
}

impl Attempts {
    // A custom test has no verdict in force to weigh: the newest stop stands,
    // unless a retry took its place.
    fn custom(&mut self, e: &Event) -> Change {
        let id = pipeline::ResultWork::read(e).id;
        let named = &e.b["retry_of"];
        self.stops
            .retain(|wait| wait["run_id"] != id && wait["run_id"] != *named);
        if self.retried.contains_key(&id) {
            // Its retry came first. The others keep their order.
        } else if e.kind == "evt.tester.verdict" {
            self.stops.clear();
            return Change::Settle;
        } else {
            self.stops.push(retry_wait(e));
        }
        let last = self.stops.last();
        last.map_or(Change::Keep, |wait| Change::Wait(wait.clone()))
    }
}

#[derive(Clone, Serialize, Deserialize)]
struct TestRun {
    seat: Option<String>,
    task: Option<Task>,
    ask: Option<String>,
    build: Option<String>,
}

/// A build or test note that a turn of `seat` admitted.
#[derive(Clone, Serialize, Deserialize)]
struct Answered {
    seat: String,
    task: Option<Task>,
    ask: Option<String>,
}

#[derive(Clone, Serialize, Deserialize)]
struct TestAdmission {
    seat: String,
    place: u64,
    applied: bool,
}

impl TestRun {
    fn matches(&self, request: &Request, attempts: &Attempts) -> bool {
        self.seat.as_ref() == Some(&request.seat)
            && self.task == request.task
            && self.ask.as_ref().is_none_or(|ask| ask == &request.ask)
            && attempts
                .build
                .as_ref()
                .is_none_or(|b| self.build.as_ref() == Some(&b.id))
    }
}

#[derive(Clone, Default, Serialize, Deserialize)]
pub(super) struct Requests {
    by_seat: BTreeMap<String, Vec<Pending>>,
    #[serde(with = "saved::pairs")]
    attempts: BTreeMap<Request, Attempts>,
    // Judged Ready sources and the copies still missing their source.
    fresh: BTreeMap<String, String>,
    unresolved: BTreeSet<String>,
    // The Ready builds seen for each ask, by ID.
    #[serde(with = "saved::nested")]
    sources: BTreeMap<Request, BTreeMap<String, Source>>,
    // The verdicts that came before the build that they have to match, by the
    // ID of that build. The end of the ask drops them.
    #[serde(with = "saved::nested")]
    early: BTreeMap<Request, BTreeMap<String, Vec<Early>>>,
    test_notes: BTreeMap<String, TestRun>,
    // The notes of the custom runs that passed or failed.
    judged: BTreeSet<String>,
    admissions: BTreeMap<String, TestAdmission>,
    // By the ID of the note, which names the attempt. Its report can come later.
    answered: BTreeMap<String, Answered>,
    // The workers that had a turn that an `assign` began.
    assigned: BTreeMap<String, Assigned>,
}

/// What the bridge last said of a worker after its last start of a turn.
#[derive(Clone, Default, Serialize, Deserialize)]
struct Assigned {
    turn: String,
    // The worker awaits no build and no test run.
    idle: bool,
}

fn copied_source<'a>(e: &Event<'a>) -> Option<&'a str> {
    let b = e.b;
    if e.kind == "evt.builder.built" && b["purpose"] == "ready" && b.get("replaces").is_none() {
        b["reused"]["from"].as_str()
    } else {
        None
    }
}

fn replacement<'a>(e: &Event<'a>) -> Option<(&'a str, &'a str)> {
    let b = e.b;
    if e.kind == "evt.builder.built" && b["purpose"] == "ready" {
        Some((b["id"].as_str()?, b["replaces"].as_str()?))
    } else {
        None
    }
}

/// The build that a verdict has to match before it is used.
fn judged_build<'a>(e: &Event<'a>) -> Option<&'a str> {
    let ready = e.kind == "evt.tester.verdict" && e.msg.env.v >= 2 && e.b["purpose"] == "ready";
    ready.then(|| e.b["build"].as_str()).flatten()
}

fn ready_build<'a>(e: &Event<'a>) -> Option<(Request, &'a str)> {
    if e.kind != "evt.builder.built" || e.b["purpose"] != "ready" {
        return None;
    }
    Some((e.request.clone().ok()??, e.b["id"].as_str()?))
}

impl Requests {
    fn source(&self, request: &Request, build: &str) -> Option<&Source> {
        self.sources.get(request)?.get(build)
    }

    /// Keep what the Ready build `e` was made from, and give the verdicts that
    /// came before it, in order. They take effect after it: only then does the
    /// ask wait for their test.
    pub fn seen(&mut self, e: &Event) -> Vec<Message> {
        let Some((request, id)) = ready_build(e) else {
            return Vec::new();
        };
        let mut now = Vec::new();
        if let Some(builds) = self.early.get_mut(&request) {
            now = builds.remove(id).unwrap_or_default();
            if builds.is_empty() {
                self.early.remove(&request);
            }
        }
        let builds = self.sources.entry(request).or_default();
        builds.entry(id.into()).or_insert_with(|| Source::read(e.b));
        now.into_iter()
            .filter_map(|v| Message::decode(&serde_json::to_vec(&v.message).ok()?, v.place).ok())
            .collect()
    }

    // Only an ask already judged needs evidence that the copy replaces
    // its work. An ordinary first answer can be used immediately.
    pub fn missing_source<'a>(&self, e: &Event<'a>) -> Option<&'a str> {
        let id = copied_source(e)?;
        let request = e.request.as_ref().ok()?.as_ref()?;
        let attempts = self.attempts.get(request)?;
        let build = attempts.build.as_ref()?;
        (!attempts.over
            && id != build.work
            && !attempts.replaced.contains(id)
            && !self.fresh.contains_key(id)
            && !self.unresolved.contains(id))
        .then_some(id)
    }

    pub fn defer(&mut self, id: &str) {
        self.unresolved.insert(id.into());
    }

    pub fn late_source<'a>(&self, e: &Event<'a>) -> Option<&'a str> {
        let (id, _) = replacement(e)?;
        self.unresolved.contains(id).then_some(id)
    }

    // A source can be published after its copy. Discover the link before
    // folding so the copy and its tests take effect at their own places.
    pub fn discover(&mut self, e: &Event) {
        if let Some((id, old)) = replacement(e) {
            self.fresh.insert(id.into(), old.into());
        }
    }

    pub fn get(&self, request: &Request) -> Option<(u64, &Value)> {
        self.by_seat
            .get(&request.seat)?
            .iter()
            .find(|p| p.request == *request)
            .map(|p| (p.place, &p.wait))
    }

    pub fn visible(&self, seat: &str) -> Option<&Value> {
        // The document exposes one wait. Keep every retry reachable ahead
        // of handoffs, newest EVT place first within each group.
        let mut waits = self.by_seat.get(seat)?.iter().rev();
        waits
            .clone()
            .find(|p| p.wait["result"] == "not-run")
            .or_else(|| waits.next())
            .map(|p| &p.wait)
    }

    pub fn clear(&mut self, seat: &str) {
        self.by_seat.remove(seat);
        self.assigned.remove(seat);
    }

    fn end(&mut self, seat: &str) {
        for pending in self.by_seat.remove(seat).unwrap_or_default() {
            self.attempts.entry(pending.request).or_default().over = true;
        }
        // An ask can have a verdict that waits for its build, and no wait yet.
        self.early.retain(|request, _| {
            let ended = request.seat == seat;
            if ended {
                self.attempts.entry(request.clone()).or_default().over = true;
            }
            !ended
        });
    }

    /// The turn `id` of `worker` started. The bridge admits an `assign` to a
    /// worker only when each of its asks has an answer or can have none, and
    /// then ends them all (hgl-ai#4213).
    pub fn turn(&mut self, worker: &str, id: &str, assign: bool) {
        if assign {
            self.end(worker);
        } else if !self.assigned.contains_key(worker) {
            return;
        }
        let turn = id.into();
        self.assigned
            .insert(worker.into(), Assigned { turn, idle: false });
    }

    /// The end of the turn `id` says that `worker` has nothing open.
    pub fn ended_idle(&mut self, worker: &str, id: &str) {
        if self.assigned.get(worker).is_some_and(|a| a.turn == id) {
            self.idle(worker);
        }
    }

    /// The bridge stated the state of `worker`. Only these three tell of its
    /// asks: `limited`, `held` and the others are said in their place.
    pub fn stated(&mut self, worker: &str, state: &str) {
        match state {
            "idle" => self.idle(worker),
            "busy" | "waiting" => {
                if let Some(assigned) = self.assigned.get_mut(worker) {
                    assigned.idle = false;
                }
            }
            _ => {}
        }
    }

    // The bridge judges by the records of the work, which are final before
    // their events, so an ask that an `assign` ended can have its first report
    // later. No event names that ask, but an idle worker awaits none at all.
    fn idle(&mut self, worker: &str) {
        if let Some(assigned) = self.assigned.get_mut(worker) {
            assigned.idle = true;
            self.end(worker);
        }
    }

    pub fn started(&mut self, e: &Event) {
        let b = e.b;
        if !is_tester(&e.msg.env.sender) {
            return;
        }
        let seat = serde_json::from_value::<Seat>(b["asker"].clone())
            .ok()
            .and_then(|s| s.key().ok());
        if b["kind"] == "release" {
            let (Some(seat), Some(ask)) = (seat, e.about["ask"].as_str()) else {
                return;
            };
            let request = Request {
                seat,
                task: e.task(),
                ask: ask.into(),
            };
            if let Some(attempts) = self.attempts.get_mut(&request)
                && attempts
                    .build
                    .as_ref()
                    .is_some_and(|build| b["build"] == build.id)
            {
                attempts
                    .release
                    .starts
                    .entry(text(&b["run"]).into())
                    .or_insert(e.msg.place.seq);
            }
        } else if matches!(text(&b["kind"]), "named" | "custom") {
            // Tester publishes note.test with this stable envelope ID.
            // The ended event has counts but no build or asker.
            self.test_notes.insert(
                format!("test-{}", text(&b["run"])),
                TestRun {
                    seat,
                    task: e.task(),
                    ask: e.about["ask"].as_str().map(str::to_owned),
                    build: b["build"].as_str().map(str::to_owned),
                },
            );
        }
    }

    /// A run that could not run has no such end, only its `not_run`.
    pub fn finished(&mut self, e: &Event) {
        if is_tester(&e.msg.env.sender) && matches!(text(&e.b["kind"]), "named" | "custom") {
            self.judged.insert(format!("test-{}", text(&e.b["run"])));
        }
    }

    /// End the wait of the stopped build or run that `note` is about: its
    /// author knows why it did not run (note.build.v2, note.test.v2). The ID
    /// of the note names the attempt, so the ask may be missing, as in a turn
    /// with several notes, and the note of another attempt ends nothing.
    fn end_stop(&mut self, seat: &str, task: Option<&Task>, note: &Value) -> bool {
        let kind = text(&note["kind"]);
        let key = match kind {
            "build" => "build_id",
            "test" => "run_id",
            _ => return false,
        };
        let id = text(&note["id"]);
        let Some(work) = id.strip_prefix(kind).and_then(|id| id.strip_prefix('-')) else {
            return false;
        };
        let answered = self.answered.entry(id.into()).or_insert_with(|| Answered {
            seat: seat.into(),
            task: task.cloned(),
            ask: None,
        });
        if let Some(ask) = note["ask"].as_str() {
            answered.ask = Some(ask.into());
        }
        let Some(waits) = self.by_seat.get_mut(seat) else {
            return false;
        };
        let found = waits.iter().position(|p| {
            p.stopped()
                && p.wait["on"] == kind
                && p.wait[key] == work
                && (kind == "build" || p.custom)
                && p.request.task.as_ref() == task
                && (note["ask"].is_null() || note["ask"] == p.request.ask)
        });
        found.map(|i| waits.remove(i)).is_some()
    }

    /// Whether the author already has the note on the stopped work `e`.
    fn answered(&self, request: &Request, e: &Event) -> bool {
        let kind = match e.kind {
            "evt.builder.not_run" => "build",
            "evt.tester.not_run" if e.b["kind"] == "custom" => "test",
            _ => return false,
        };
        let id = format!("{kind}-{}", text(&e.b["id"]));
        self.answered.get(&id).is_some_and(|a| {
            a.seat == request.seat
                && a.task == request.task
                && a.ask.as_ref().is_none_or(|ask| *ask == request.ask)
        })
    }

    pub fn admit(&mut self, seat: &str, e: &Event) {
        let task = e.task();
        for note in &e.admitted {
            let id = text(&note["id"]);
            let stopped = self.end_stop(seat, task.as_ref(), note);
            if note["kind"] != "test" {
                continue;
            }
            // The end may supply the first ask. It can only answer a
            // wait that already existed at the first admission.
            let first = self
                .admissions
                .entry(id.into())
                .or_insert_with(|| TestAdmission {
                    seat: seat.into(),
                    place: e.msg.place.seq,
                    applied: false,
                });
            first.applied |= stopped;
            if first.applied || first.seat != seat {
                continue;
            }
            // A control and its topic can have independent asks, even
            // for the same build. Select one requester before lookup.
            let run = self.test_notes.get(id);
            let requester = if let Some(inbox) = note["test_inbox"].as_str() {
                let Some(run) = run else { continue };
                match run.seat.as_deref() {
                    Some(target) if target == seat => seat,
                    Some(target) if target == inbox && run.ask.is_some() => inbox,
                    _ => continue,
                }
            } else {
                seat
            };
            let Some(waits) = self.by_seat.get_mut(requester) else {
                continue;
            };
            let Some(i) = waits.iter().position(|p| {
                p.custom
                    && p.place < first.place
                    && p.request.task == task
                    && note["ask"] == p.request.ask
            }) else {
                continue;
            };
            // After fresh, the same ask covers multiple builds.
            // A late first admission needs positive build evidence.
            let request = &waits[i].request;
            let attempts = &self.attempts[request];
            if requester != seat && attempts.build.is_none() {
                continue;
            }
            // The note of a stop names its run, and `end_stop` took it. A
            // custom test has no verdict, so the note of a retry with a result
            // has to end the wait too. The tester makes no retry of a run whose
            // result stands, only a `fresh` one, which says what it replaces.
            // So a run with a result is from after a stop that replaces none.
            // The order of the events proves nothing: a start can come late.
            if waits[i].stopped()
                && (run.is_none()
                    || !self.judged.contains(id)
                    || waits[i].fresh
                    || id
                        .strip_prefix("test-")
                        .is_some_and(|run| attempts.retried.contains_key(run)))
            {
                continue;
            }
            if run.map_or_else(
                || attempts.replaced.is_empty(),
                |run| run.matches(request, attempts),
            ) {
                waits.remove(i);
                first.applied = true;
            }
        }
    }

    pub fn result(&mut self, request: Request, e: &Event) -> bool {
        let b = e.b;
        if self.assigned.get(&request.seat).is_some_and(|a| a.idle) {
            self.attempts.entry(request.clone()).or_default().over = true;
        }
        if self.attempts.get(&request).is_some_and(|a| a.over) {
            return false;
        }
        if let Some(build) = judged_build(e) {
            match self.source(&request, build) {
                Some(source) if source.tested_by(b) => {}
                Some(_) => return false,
                None => {
                    let builds = self.early.entry(request).or_default();
                    builds.entry(build.into()).or_default().push(Early {
                        message: e.msg.to_json(),
                        place: e.msg.place.clone(),
                    });
                    return false;
                }
            }
        }
        let answered = self.answered(&request, e);
        let waits = self.by_seat.entry(request.seat.clone()).or_default();
        let previous = waits.iter().position(|p| p.request == request);
        if self
            .attempts
            .get(&request)
            .is_some_and(|a| !a.accepts(e, previous.map(|i| &waits[i]), &self.fresh))
        {
            return false;
        }
        // The note came first and ended the ask. A stop that is not known to
        // be older than this work still stands.
        if answered && previous.is_some_and(|i| waits[i].stopped() && !waits[i].precedes(e)) {
            return false;
        }
        let attempts = self.attempts.entry(request.clone()).or_default();
        attempts.record(e);
        let test = e.unit == "tester";
        let handoff = !test && b["status"] == "pass" && b["test"].is_object();
        let change = if answered {
            Change::Settle
        } else if test && b["kind"] == "release" {
            let shown = previous.map_or(&Value::Null, |i| &waits[i].wait["run_id"]);
            attempts.release.record(e, &attempts.retried, shown)
        } else if test {
            attempts.custom(e)
        } else if handoff {
            Change::Wait(
                json!({"on":"test", "since":e.stamp, "ask":request.ask, "result":"running"}),
            )
        } else if e.kind.ends_with("not_run") {
            Change::Wait(retry_wait(e))
        } else {
            Change::Settle
        };
        if matches!(change, Change::Keep) {
            return false;
        }
        if let Some(i) = previous {
            // Filling a gap in the verdicts must not move an existing
            // retry ahead of another ask that stopped more recently.
            if test && matches!(&change, Change::Wait(wait) if *wait == waits[i].wait) {
                return false;
            }
            waits.remove(i);
        }
        let Change::Wait(wait) = change else {
            return previous.is_some();
        };
        waits.push(Pending {
            request,
            wait,
            place: e.msg.place.seq,
            started: text(&b["started_at"]).into(),
            fresh: b["replaces"].is_string(),
            custom: if test {
                b["kind"] == "custom"
            } else {
                handoff && b["test"]["release"] != true
            },
        });
        true
    }
}
