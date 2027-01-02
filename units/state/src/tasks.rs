//! v2 gh/tasks.rs NotesIndex, gh/routing/cap.rs Work::fold and
//! proto/capacity.rs Assignment, partitioned by task, plus the v3 timeline.
use super::*;
use crate::{
    fleet::Fleet,
    pipeline::Table,
    redact::single_line,
    usual::{Step, labelled_units},
};
use hgl_ai_kit::clock::parse_stamp;
use serde::{Deserialize, Serialize};

// The coordinator's rule for work that was not run (hgl-ai#3908).
const NOT_RUN: &str = "not-run";
// Its rule for a thread with the owner that is over and that a task waits for.
const THREAD_OVER: &str = "wait-thread-over";

/// The detail of `waits` while an `assign` waits behind its seat's unanswered
/// ask (hgl-ai#4213). `state.detail` keeps the reason. No reason can read the
/// same: `single_line` puts a backslash before each quote of one.
pub(super) const HELD_ASSIGN: &str = r#"an "assign" waits behind an unanswered ask"#;
pub(super) const LANDING_CONFLICT: &str = "conflict #";

#[derive(Clone, Serialize, Deserialize)]
struct LastNote {
    seq: u64,
    kind: String,
    sender: String,
    recipient: String,
    at: String,
    #[serde(skip)]
    source: u8,
}
#[derive(Clone, Default, Serialize, Deserialize)]
#[serde(from = "SavedNotes", into = "SavedNotes")]
struct NotesIndex {
    by_task: Option<LastNote>,
    by_seat: BTreeMap<String, LastNote>,
}
// The documents leave `source` out, but the order of notes needs it.
#[derive(Clone, Serialize, Deserialize)]
struct SavedNotes {
    by_task: Option<(LastNote, u8)>,
    by_seat: BTreeMap<String, (LastNote, u8)>,
}
impl From<NotesIndex> for SavedNotes {
    fn from(notes: NotesIndex) -> Self {
        let with = |n: LastNote| {
            let source = n.source;
            (n, source)
        };
        let seats = notes.by_seat.into_iter();
        Self {
            by_task: notes.by_task.map(with),
            by_seat: seats.map(|(seat, n)| (seat, with(n))).collect(),
        }
    }
}
impl From<SavedNotes> for NotesIndex {
    fn from(saved: SavedNotes) -> Self {
        let with = |(note, source): (LastNote, u8)| LastNote { source, ..note };
        let seats = saved.by_seat.into_iter();
        Self {
            by_task: saved.by_task.map(with),
            by_seat: seats.map(|(seat, n)| (seat, with(n))).collect(),
        }
    }
}
impl NotesIndex {
    fn add(&mut self, l: LastNote) {
        for seat in [&l.sender, &l.recipient] {
            if self
                .by_seat
                .get(seat)
                .is_none_or(|n| (l.seq, l.source) > (n.seq, n.source))
            {
                self.by_seat.insert(seat.clone(), l.clone());
            }
        }
        if self
            .by_task
            .as_ref()
            .is_none_or(|n| (l.seq, l.source) > (n.seq, n.source))
        {
            self.by_task = Some(l);
        }
    }
    fn get_seat(&self, seat: &str) -> Option<&LastNote> {
        match (self.by_seat.get(seat), self.by_seat.get("all")) {
            (Some(a), Some(b)) => Some(if a.seq >= b.seq { a } else { b }),
            (a, b) => a.or(b),
        }
    }
}
// A restarted turn may have only an envelope id for an admitted
// note. Keep its retirement even before its NOTE place becomes known.
#[derive(Clone, Default, Serialize, Deserialize)]
pub(super) struct NoteEvidence {
    pub(super) coordinator: bool,
    seq: Option<u64>,
    ask: Option<String>,
    from: Value,
    kind: String,
    seat: String,
    admitted: bool,
    ended: bool,
}

pub(super) type Admissions = BTreeMap<String, NoteEvidence>;

impl NoteEvidence {
    pub(super) fn observe(&mut self, note: &Value, kind: &str, admission: bool) {
        self.coordinator |= !admission || coordinator_note(kind) || note["from"] == "coordinator";
        if let Some(seq) = note["seq"].as_u64().filter(|&s| s > 0) {
            self.seq = Some(seq);
        }
        if !kind.is_empty() {
            self.kind = kind.into();
        }
        self.admitted |= admission;
        if admission && !note["from"].is_null() {
            self.from = note["from"].clone();
        }
        if admission && let Some(ask) = note["ask"].as_str() {
            self.ask = Some(ask.into());
        }
    }

    pub(super) fn complete(&self, note: &mut Value) -> Option<()> {
        for (key, known) in [
            ("seq", json!(self.seq)),
            ("ask", json!(self.ask)),
            ("kind", json!((!self.kind.is_empty()).then_some(&self.kind))),
            ("from", self.from.clone()),
        ] {
            if known.is_null() {
                continue;
            }
            if !note[key].is_null() && !same_note_field(key, &note[key], &known) {
                return None;
            }
            note[key] = known;
        }
        Some(())
    }
}

#[derive(Clone, Default, Serialize, Deserialize)]
struct Assignment {
    decided: bool,
    admitted: bool,
    ended: bool,
    row: Value,
}
#[derive(Clone, Serialize, Deserialize)]
struct ActiveTurn {
    seat: String,
    legacy: Option<String>,
    state: String,
    started: u64,
    reported: Option<ReportedBlock>,
    // The role said that this turn's commit was refused (hgl-ai#4243).
    refused: bool,
    // A Ready discharges this author's work even after review takes it up.
    ready: bool,
    // The waits that the start of a control seat's turn would end, where the
    // seat does not work the task itself. They stand until the turn ends.
    kept: Vec<Wait>,
}

// A held seat. The task waits for it only while a note of the task does.
#[derive(Clone, Serialize, Deserialize)]
struct Hold {
    inbox: String,
    since: String,
}

// What an evt.roles.blocked says, the question of its envelope, and what of its
// `waits_for` is not over as far as the owner's questions tell. `awaited` is None
// without a list that counts, and empty once every entry is over.
#[derive(Clone, Serialize, Deserialize)]
struct Report {
    text: String,
    ask: Option<String>,
    awaited: Option<Vec<Awaited>>,
    named: Option<NamedWait>,
}

impl Report {
    fn new(text: String, ask: Option<String>, awaited: Option<Vec<Awaited>>) -> Self {
        let named = awaited.as_deref().and_then(named_wait);
        Self {
            text,
            ask,
            awaited,
            named,
        }
    }
    fn awaits(&self, ask: &str) -> bool {
        let thread = |entry: &Awaited| matches!(entry, Awaited::Thread(id) if id == ask);
        self.awaited.iter().flatten().any(thread)
    }
    /// Whether it named what it waits for, and all of that is over.
    fn is_over(&self) -> bool {
        self.awaited.as_ref().is_some_and(Vec::is_empty)
    }
    /// Takes a question that is over off the list.
    fn resolve(&mut self, ask: &str) {
        if let Some(awaited) = &mut self.awaited {
            awaited.retain(|entry| !matches!(entry, Awaited::Thread(id) if id == ask));
            self.named = named_wait(awaited);
        }
    }
    /// Whether its question is over, so that an escalation has none to wait for.
    fn is_answered(&self) -> bool {
        let over = |ask: &String| self.awaited.is_some() && !self.awaits(ask);
        self.ask.as_ref().is_some_and(over)
    }
    /// What the task waits for by this report, and the detail.
    fn wait(&self) -> (String, String) {
        match &self.named {
            Some(named) => (named.on.clone(), named.detail.clone()),
            // The console knows a report that nobody has judged by this word.
            None => ("owner".into(), "blocked".into()),
        }
    }
}

#[derive(Clone, Serialize, Deserialize)]
enum Awaited {
    Issue(String),
    Thread(String),
    Operator,
    Other,
}

#[derive(Clone, Serialize, Deserialize)]
struct NamedWait {
    on: String,
    detail: String,
}

// The newest blocked turn: the place of its word, and that of the wait
// that stands for it. An escalation of that word begins a new wait.
#[derive(Clone, Serialize, Deserialize)]
struct Stopped {
    said: u64,
    wait: u64,
}

#[derive(Clone, Serialize, Deserialize)]
struct ReportedBlock {
    // Of its envelope and of its `waits_for`.
    asks: Vec<String>,
}

#[derive(Clone, Default, Serialize, Deserialize)]
struct NoteTarget {
    ask: Option<String>,
    pr: Option<u64>,
    head: Option<String>,
}

impl NoteTarget {
    // A delivery and a decision can supply different fields of the same target.
    fn observe(&mut self, e: &Event) -> bool {
        let pr = e.about["pr"].as_u64();
        let head = e.head();
        let ask = e.about["ask"].as_str();
        if self.pr.zip(pr).is_some_and(|(a, b)| a != b)
            || self.head.as_deref().zip(head).is_some_and(|(a, b)| a != b)
            || self.ask.as_deref().zip(ask).is_some_and(|(a, b)| a != b)
        {
            return false;
        }
        self.pr = self.pr.or(pr);
        self.head = self.head.take().or_else(|| head.map(str::to_owned));
        self.ask = self.ask.take().or_else(|| ask.map(str::to_owned));
        true
    }
}

// The decision, delivery and admission can describe the same work.
// Keep its first EVT place even when the seat changes.
#[derive(Clone, Serialize, Deserialize)]
enum NoteState {
    Pending {
        place: u64,
        target: Box<NoteTarget>,
    },
    Conflicting,
    // Admission retires the turn wait. A later decision can still
    // confirm the work at the note's original EVT place.
    Retired {
        unconfirmed: Option<u64>,
        report_for: Option<String>,
    },
}

// A wait for a seat holds its note address: the decision, the bridge and the
// role's own event can each name one control seat in another form.
#[derive(Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
enum Wait {
    Note(String, String),
    Bound(String),
    Allowance(String, u64),
    Push {
        turn: String,
        end: String,
        seat: String,
        binding: Option<u64>,
    },
    Work {
        unit: String,
        work: pipeline::ResultWork,
        pr: Option<u64>,
    },
    Request {
        key: requests::Request,
        pr: Option<u64>,
    },
    Report(String, String),
    Gate,
    Ready,
    // A block, park or escalation. A park can state another cause than the
    // owner. The same events end it whatever the cause.
    Owner {
        place: u64,
        ask: Option<String>,
        question_trigger: Option<u64>,
        // It stands for a block that was reported, also once that is escalated
        // to a control seat. Otherwise it is the coordinator's decision.
        reported: bool,
    },
    // Only an automatic queue park expires when the issue loses eligibility.
    Admission {
        place: u64,
        paused: bool,
    },
    // A refused commit, by its turn. A block for another cause stands beside
    // it and is shown first. What unblocks the task ends both.
    Refused {
        place: u64,
        turn: String,
    },
    Landing,
    SeatAllowance(String),
    ReviewAllowance(u64),
}

#[derive(Clone, PartialEq, Serialize, Deserialize)]
struct OpenWait {
    on: String,
    detail: String,
    since: String,
}

impl OpenWait {
    fn new(on: &str, detail: &str, since: &str) -> Self {
        Self {
            on: on.into(),
            detail: single_line(detail, 200),
            since: since.into(),
        }
    }

    fn value(&self) -> Value {
        let mut row = json!({"on":self.on,"since":self.since});
        if !self.detail.is_empty() {
            row["detail"] = json!(self.detail);
        }
        row
    }
}

// Work that runs, and the PR that its event named.
#[derive(Clone, Serialize, Deserialize)]
struct Progress {
    row: Value,
    pr: Option<u64>,
}

#[derive(Clone, Default, Serialize, Deserialize)]
pub(super) struct Work {
    row: Value,
    notes: NotesIndex,
    pending: BTreeMap<u64, Assignment>,
    pub(super) evidence: Admissions,
    closed_through: u64,
    note_states: BTreeMap<String, NoteState>,
    sendbacks: BTreeSet<String>,
    closed_notes: BTreeSet<u64>,
    turns: BTreeMap<String, ActiveTurn>,
    #[serde(with = "saved::pairs")]
    progress: BTreeMap<(String, String), Progress>,
    tests: BTreeSet<String>,
    workers: BTreeMap<String, Value>,
    #[serde(with = "saved::pairs")]
    waiting: BTreeMap<Wait, OpenWait>,
    reviews: BTreeMap<String, OpenWait>,
    gates: Vec<OpenWait>,
    // The wait that each report of work that was not run began, by the
    // report's EVT place. The coordinator's decision names that place.
    not_run: BTreeMap<u64, Wait>,
    // Each evt.roles.blocked by its place, save one of a refused commit. A wait
    // or an escalation can be for another than the last.
    reports: BTreeMap<u64, Report>,
    // The places of the events that reported a block: each of `reports`, and the
    // end of a blocked turn that had none. An escalation names its place, which
    // need not be the newest.
    blocks: BTreeSet<u64>,
    // The places of the events that told of a refused commit.
    refused_commits: BTreeSet<u64>,
    // The ends of turns that a restart cut short before any commit.
    cut_ends: BTreeSet<String>,
    holds: BTreeMap<String, Hold>,
    had_pr: bool,
    landing: Option<String>,
    fixing: bool,
    // The place of the newest Ready since the task began or began again. Only
    // a task that has one can wait for a review.
    ready_at: Option<u64>,
    // The place of the event that last began the task again after an end.
    revived: u64,
    // The place of the last report, until the next Ready.
    last_report: Option<u64>,
    stopped: Option<Stopped>,
    done: bool,
    // The task's number is a pull request's, and that is closed. It is apart from
    // `done`, whose causes a reopening of the pull request does not undo.
    pull_closed: bool,
    // The queue entry that the last label event allows, kept while the
    // issue is closed: a reopen with the same labels has no label event.
    #[serde(with = "saved::one")]
    claimable: Option<Value>,
    // Earliest EVT trigger that can still speak for admission. Delivery
    // of the decision itself can lag a withdrawal or a new owner hold.
    #[serde(default)]
    admit_from: u64,
    // A question can hold a task across changes of queue eligibility.
    question_from: u64,
    // The units that the issue's labels name.
    units: BTreeSet<String>,
    timeline: Vec<Value>,
    // What changed since `render`: the task, and its timeline.
    #[serde(skip)]
    due: bool,
    #[serde(skip)]
    due_rows: bool,
    #[cfg(test)]
    #[serde(skip)]
    pub renders: usize,
    bytes: usize,
    part: usize,
    first: Value,
}
impl Work {
    fn end(&mut self, seat: &str) {
        for n in self.evidence.values_mut() {
            if seat == "all" || n.seat == seat {
                n.ended = true;
            }
        }
        for a in self.pending.values_mut() {
            if seat == "all" || a.row["seat"] == seat {
                a.ended = true;
            }
        }
    }
    fn is_done(&self) -> bool {
        self.done || self.pull_closed
    }
    fn finish(&mut self) {
        self.done = true;
        self.settle();
    }
    fn settle(&mut self) {
        self.landing = None;
        self.ready_at = None;
        self.last_report = None;
        self.stopped = None;
        self.waiting.clear();
        self.reviews.clear();
        remove(&mut self.row, &["slot", "queue"]);
        self.end("all");
    }
    // v2 scan_notes. Decision and admission can race and a turn end can
    // repeat the start's notes. Retain both bits after retirement.
    fn note(&mut self, n: &Value, kind: &str, seat: &str, decision: bool, stamp: &str) {
        let id = text(&n["id"]);
        let evidence = self.evidence.entry(id.into()).or_default();
        if decision || evidence.seat.is_empty() {
            evidence.seat = seat.into();
        }
        evidence.observe(n, kind, !decision);
        let kind = evidence.kind.as_str();
        if kind == "sendback" && self.sendbacks.insert(id.into()) {
            self.fixing = true;
        }
        let Some(seq) = evidence.seq else { return };
        let at = n["time"].as_str().or(n["at"].as_str()).unwrap_or(stamp);
        let from = if decision {
            "coordinator"
        } else {
            text(&n["from"])
        };
        let source = if decision {
            2
        } else if n["at"].is_string() {
            1
        } else {
            0
        };
        if hgl_ai_kit::hub::is_seat(seat) && hgl_ai_kit::hub::is_seat(from) && !kind.is_empty() {
            let last = LastNote {
                seq,
                kind: kind.into(),
                sender: from.into(),
                recipient: seat.into(),
                at: at.into(),
                source,
            };
            if schema::field("doc.state.task.v1", "last", &json!(last)) {
                self.notes.add(last);
            }
        }
        if kind == "closed" {
            if !self.closed_notes.insert(seq) {
                return;
            }
            if seat == "all" {
                self.closed_through = self.closed_through.max(seq);
            }
            self.end(seat);
            remove(&mut self.row, &["slot"]);
            self.done = true;
            return;
        }
        if !matches!(kind, "assign" | "sendback") || seat == "all" {
            return;
        }
        let a = self.pending.entry(seq).or_default();
        if a.row.is_null() {
            a.row = json!({"seat":seat,"seq":seq});
            a.ended = evidence.ended
                || seq <= self.closed_through
                || self.pull_closed
                || self.row.get("closed_at").is_some();
            if !a.ended {
                self.done = false;
                if self.row.get("slot").is_none() {
                    self.row["slot"] = json!({"seq":seq});
                }
            }
        }
        if decision {
            a.decided = true;
            if hgl_ai_kit::hub::is_seat(seat) {
                a.row["seat"] = json!(seat);
            }
            extend(&mut a.row, pick(n, &["class", "branch"]));
        }
        a.admitted |= evidence.admitted;
        if a.admitted {
            remove(&mut a.row, &["in_flight"])
        } else {
            a.row["in_flight"] = json!(true)
        }
    }
    fn bind(&mut self, worker: &Value, binding: &Value) {
        if worker["kind"] != "worker" || binding["number"].is_null() || binding["host"].is_null() {
            return;
        }
        if worker["role"] != "pin"
            && (!binding["model"].is_string() || !binding["account"].is_string())
        {
            return;
        }
        let entry = self.workers.entry(fleet::address(worker)).or_default();
        if entry["number"].as_u64() > binding["number"].as_u64() {
            return;
        }
        let mut row = pick(binding, &["account", "model", "host", "number"]);
        row["worker"] = worker.clone();
        extend(&mut row, pick(entry, &["cost"]));
        *entry = row;
    }
    fn wait(&mut self, key: Wait, on: &str, detail: &str, since: &str) {
        // A new wait of the same name outlives the turn that kept the old one.
        for turn in self.turns.values_mut() {
            turn.kept.retain(|kept| *kept != key);
        }
        self.not_run.retain(|_, known| *known != key);
        let since = self
            .waiting
            .get(&key)
            .filter(|wait| wait.on == on)
            .map_or(since, |wait| wait.since.as_str());
        let wait = OpenWait::new(on, detail, since);
        self.waiting.insert(key, wait);
    }
    fn end_turn(&mut self, id: &str) -> Option<ActiveTurn> {
        let turn = self.turns.remove(id)?;
        for key in &turn.kept {
            self.waiting.remove(key);
        }
        Some(turn)
    }
    fn end_turns_of(&mut self, seat: &str) {
        let of_seat = self.turns.iter().filter(|(_, turn)| turn.seat == seat);
        let ids: Vec<_> = of_seat.map(|(id, _)| id.clone()).collect();
        for id in ids {
            self.end_turn(&id);
        }
    }
    fn wait_not_run(&mut self, key: Wait, on: &str, detail: &str, e: &Event) {
        self.wait(key.clone(), on, detail, &e.at);
        let waiting = &self.waiting;
        self.not_run.retain(|_, known| waiting.contains_key(known));
        self.not_run.insert(e.msg.place.seq, key);
    }
    // The coordinator says that nothing runs, why, and what follows. Its
    // word is for the wait of that report alone, if it still stands.
    fn explain_not_run(&mut self, b: &Value) {
        let reason = text(&b["reason"]);
        if !reason.is_empty()
            && let Some(key) = b["trigger"].as_u64().and_then(|at| self.not_run.get(&at))
            && let Some(wait) = self.waiting.get_mut(key)
        {
            wait.detail = single_line(reason, 200);
        }
    }
    fn observe_note(&mut self, id: &str, e: &Event) -> &NoteState {
        let state = self
            .note_states
            .entry(id.into())
            .or_insert_with(|| NoteState::Pending {
                place: e.msg.place.seq,
                target: Box::default(),
            });
        if let NoteState::Pending { target, .. } = state
            && !target.observe(e)
        {
            *state = NoteState::Conflicting;
        }
        state
    }
    fn await_turn(&mut self, kind: &str, id: &str, seat: &str, e: &Event) {
        if matches!(self.observe_note(id, e), NoteState::Retired { .. }) {
            return;
        }
        let key = Wait::Note(id.into(), seat.into());
        if matches!(kind, "review" | "signoff") {
            let ready = self.waiting.remove(&Wait::Ready);
            let since = ready
                .as_ref()
                .filter(|wait| wait.on == kind)
                .map_or(e.at.as_str(), |wait| wait.since.as_str());
            self.wait(key, kind, "", since);
        } else {
            self.wait(key, "turn", kind, &e.at);
        }
    }
    fn retire_note(&mut self, id: &str, unconfirmed: Option<u64>, report_for: Option<String>) {
        // The end can repeat the start's admissions before the decision.
        if matches!(self.note_states.get(id), Some(NoteState::Retired { .. })) {
            return;
        }
        self.note_states.insert(
            id.into(),
            NoteState::Retired {
                unconfirmed,
                report_for,
            },
        );
        self.waiting
            .retain(|k, _| !matches!(k,Wait::Note(note,_) if note==id));
    }
    fn move_note(&mut self, id: &str, to: &Value) {
        // The decision and taken notice can name one wait using different
        // seat representations. Move both to the same destination.
        let mut wait = None;
        self.waiting.retain(|key, value| {
            if matches!(key, Wait::Note(note, _) if note == id) {
                wait = Some(value.clone());
                return false;
            }
            true
        });
        if let Some(wait) = wait {
            self.waiting
                .insert(Wait::Note(id.into(), note_address(to)), wait);
        }
    }
    pub fn waiting_on(&self, replaced: &str) -> bool {
        self.waiting
            .keys()
            .any(|key| matches!(key, Wait::Work { work, .. } if work.uses(replaced)))
    }
    pub fn headline(&self) -> Option<&str> {
        self.row["headline"].as_str()
    }
    pub fn waiting_on_ask(&self, ask: &str) -> bool {
        if !self.is_done() && self.reports.values().any(|report| report.awaits(ask)) {
            return true;
        }
        self.waiting
            .keys()
            .any(|key| matches!(key, Wait::Owner { ask: Some(id), .. } if id == ask))
    }
    pub fn waiting_on_pr(&self, number: u64) -> bool {
        self.waiting
            .keys()
            .any(|key| matches!(key, Wait::Work { pr: Some(n), .. } | Wait::Request { pr: Some(n), .. } if *n == number))
    }
    pub fn builds_for_pr(&self, number: u64) -> impl Iterator<Item = &str> {
        self.progress
            .iter()
            .filter(move |((unit, _), p)| unit == "builder" && p.pr == Some(number))
            .map(|((_, id), _)| id.as_str())
    }
    pub fn shows_build(&self, id: &str) -> bool {
        self.progress.contains_key(&("builder".into(), id.into()))
    }
    fn block(&mut self, e: &Event, on: &str, detail: &str, fleet: &Fleet) {
        let place = e.msg.place.seq;
        let mut ask = e.about["ask"].as_str().map(str::to_owned);
        let escalates = e.kind == "evt.coordinator.decision" && e.b["action"] == "escalate";
        let escalated = e.b["trigger"].as_u64().filter(|_| escalates);
        let reported = if e.kind == "evt.coordinator.decision" {
            // One that names no seat leaves the next step to the owner.
            e.b["to"].is_string() && escalated.is_some_and(|at| self.blocks.contains(&at))
        } else {
            self.blocks.insert(place);
            true
        };
        if ask.is_none() {
            // An escalated block names only its event. It waits on the same
            // question, so what ends that wait ends this one.
            ask = escalated.and_then(|at| self.reports.get(&at)?.ask.clone());
        }
        if e.kind == "evt.roles.blocked" {
            // The role event has no turn id. Match only a unique active seat.
            let env = &e.msg.env;
            let parts = env.seat_parts.as_ref().map(|s| fleet::address(&json!(s)));
            let mut turns = self.turns.values_mut().filter(|turn| {
                let names = env.seat.as_ref().zip(turn.legacy.as_ref());
                parts.as_ref().is_none_or(|s| s == &turn.seat) && names.is_none_or(|(a, b)| a == b)
            });
            if let Some(turn) = turns.next()
                && turns.next().is_none()
            {
                let listed = awaited(e).unwrap_or_default();
                let listed = listed.into_iter().filter_map(|entry| match entry {
                    Awaited::Thread(id) => Some(id),
                    _ => None,
                });
                turn.reported = Some(ReportedBlock {
                    asks: ask.iter().cloned().chain(listed).collect(),
                });
            }
        }
        // A report whose every entry is over starts no wait. Neither does an
        // escalation that comes after that, after the end of its question, or
        // while the task waits for a later report.
        if self.reports.get(&place).is_some_and(Report::is_over) {
            return;
        }
        if let Some(at) = escalated
            && let Some(report) = self.reports.get(&at)
            && (report.is_over() || report.is_answered() || self.waits_for_later(at))
        {
            return;
        }
        // Nothing more will end a question that is over, whichever event came
        // first. It starts no wait, so it replaces none either, unless the
        // report names something else that is not over.
        let ended = |id: &String| fleet.ended_asks.contains(id);
        if ask.as_ref().is_some_and(ended) {
            let report = self.reports.get(&place);
            if report.is_none_or(|report| report.awaited.is_none()) {
                return;
            }
            ask = None;
        }
        // The coordinator checks its question list before each automatic offer.
        // Its unnamed park can arrive after the offer that superseded it.
        let question_trigger = if ask.is_none()
            && e.kind == "evt.coordinator.decision"
            && e.b["rule"] == "owner-question"
            && e.b["action"] == "park"
            && let Some(trigger) = e.b["trigger"].as_u64()
        {
            if trigger < self.question_from {
                return;
            }
            self.question_from = trigger.saturating_add(1);
            self.admit_from = self.admit_from.max(self.question_from);
            Some(trigger)
        } else {
            None
        };
        self.waiting.retain(|key, _| match key {
            Wait::Owner {
                question_trigger: previous,
                ..
            } if previous.is_some() != question_trigger.is_some() => true,
            Wait::Owner { place: at, .. }
            | Wait::Admission { place: at, .. }
            | Wait::ReviewAllowance(at) => *at >= place,
            _ => true,
        });
        if e.kind != "evt.coordinator.decision" {
            self.stopped = Some(Stopped {
                said: place,
                wait: place,
            });
        } else if let Some(stopped) = &mut self.stopped
            && e.b["action"] == "escalate"
            && e.b["trigger"] == stopped.said
        {
            stopped.wait = place;
        }
        let key = if on == "allowance" && e.b["action"] == "park" && e.pr().is_some() {
            Wait::ReviewAllowance(place)
        } else {
            Wait::Owner {
                place,
                ask,
                question_trigger,
                reported,
            }
        };
        self.wait(key, on, detail, &e.at);
    }
    // The same tree is refused again, so only a change of the files helps.
    fn refuse(&mut self, e: &Event, turn: &str, detail: &str) {
        let place = e.msg.place.seq;
        // It says more than an earlier wait for the same work.
        self.waiting.retain(|key, wait| match key {
            Wait::Push { turn: id, .. } => id != turn && wait.on != "change",
            Wait::Refused { .. } => false,
            _ => true,
        });
        let turn = turn.into();
        self.wait(Wait::Refused { place, turn }, "change", detail, &e.at);
    }
    // The turn was refused over an earlier round end that it took up. The wait
    // is for that debt, which its end names.
    fn owe_refused(&mut self, id: &str, debt: &str) {
        let place = self.waiting.keys().find_map(|key| match key {
            Wait::Refused { place, turn } if turn == id => Some(*place),
            _ => None,
        });
        if let Some(place) = place {
            let turn = id.into();
            if let Some(wait) = self.waiting.remove(&Wait::Refused { place, turn }) {
                let turn = debt.into();
                self.waiting.insert(Wait::Refused { place, turn }, wait);
            }
        }
    }
    fn unblock(&mut self, origin: u64) {
        self.waiting.retain(|key, _| match key {
            Wait::Owner { place, .. }
            | Wait::Admission { place, .. }
            | Wait::Refused { place, .. }
            | Wait::ReviewAllowance(place) => *place >= origin,
            _ => true,
        });
    }
    fn resolve_ask(&mut self, ask: &str, origin: u64, e: &Event) {
        // The wait that stands for a report, or for its escalation, goes on for
        // what else the report names. A later report need not have ended it.
        let mut rest = None;
        for (&place, report) in self.reports.range_mut(..origin) {
            if !report.awaits(ask) {
                continue;
            }
            report.resolve(ask);
            if let Some(stopped) = &mut self.stopped
                && stopped.said == place
                && stopped.wait < origin
                && let Some(key) = self
                    .waiting
                    .keys()
                    .find(|key| matches!(key, Wait::Owner { place, .. } if *place == stopped.wait))
                && let Some(wait) = self.waiting.remove(&key.clone())
                && !report.is_over()
            {
                stopped.wait = place;
                rest = Some((place, report.wait(), wait));
            }
        }
        self.waiting.retain(|key, _| {
            !matches!(key, Wait::Owner { ask: Some(id), place, .. } if id == ask && *place < origin)
        });
        if let Some((place, (on, detail), old)) = rest {
            let key = Wait::Owner {
                place,
                ask: None,
                question_trigger: None,
                reported: true,
            };
            let since = if old.on == on { &old.since } else { &e.at };
            self.wait(key, &on, &detail, since);
        }
    }
    fn take_origin(&mut self, id: &str, place: u64) -> Option<(u64, NoteTarget)> {
        match self.note_states.get_mut(id) {
            Some(NoteState::Retired { .. } | NoteState::Conflicting) => None,
            Some(NoteState::Pending { place, target }) => {
                Some((*place, std::mem::take(target.as_mut())))
            }
            None => Some((place, NoteTarget::default())),
        }
    }
    // A head without a PR number can identify work before the first PR.
    // After that, a supplied head must match the selected open PR.
    fn matches_head(&self, t: &Task, table: &Table, head: Option<&str>) -> bool {
        !self.had_pr || head.is_none_or(|h| table.confirms_head(t, &self.row["pr"], h))
    }
    fn matches_note(&self, t: &Task, table: &Table, target: &NoteTarget) -> bool {
        self.matches_head(t, table, target.head.as_deref())
            && target
                .pr
                .is_none_or(|n| table.accepts_pr(t, n, self.row.get("pr")))
    }
    // A task can receive task-only decisions before its first PR. Losing
    // the selection on closure must not make old PR work task-only again.
    fn requires_target(&self, kind: &str) -> bool {
        self.had_pr && matches!(kind, "sendback" | "review" | "signoff")
    }
    fn ready(&mut self, ready: &PendingReady) {
        if ready.place < self.revived {
            return;
        }
        self.unblock(ready.place);
        self.ready_at = self.ready_at.max(Some(ready.place));
        // The forge can confirm a Ready after a newer block.
        self.last_report.take_if(|place| *place < ready.place);
        self.fixing = false;
        let mut authors = self.turns.values_mut().filter(|turn| {
            turn.state == "CODING"
                && turn.started < ready.place
                && match &ready.seat {
                    Some(seat) => seat == &turn.seat,
                    None => ready
                        .legacy
                        .as_ref()
                        .zip(turn.legacy.as_ref())
                        .is_none_or(|(a, b)| a == b),
                }
        });
        if let Some(turn) = authors.next()
            && authors.next().is_none()
        {
            turn.ready = true;
        }
        self.waiting
            .retain(|key, _| !matches!(key, Wait::Allowance(_, started) if *started < ready.place));
        self.wait(Wait::Ready, "review", "", &ready.since);
    }
    fn clear_allowance(&mut self, seat: &str) {
        self.waiting
            .retain(|key, _| !matches!(key, Wait::Allowance(owner, _) if owner == seat));
    }
    fn retire_question_park(&mut self, trigger: u64) {
        self.question_from = self.question_from.max(trigger);
        self.waiting.retain(|key, _| {
            !matches!(key, Wait::Owner { question_trigger: Some(at), .. } if *at < trigger)
        });
    }
    // What a park waits for: the contract has `for` on a park alone. Without a
    // Ready there is no review to wait for, so a person has to look.
    fn cause<'a>(&self, b: &'a Value) -> &'a str {
        b["for"]
            .as_str()
            .filter(|on| *on != "review" || self.ready_at.is_some())
            .unwrap_or("owner")
    }
    // Whether such a note takes up the work again, so that a block before it is
    // over. A review without a Ready does not.
    fn resumes(&self, kind: &str) -> bool {
        kind != "review" || self.ready_at.is_some()
    }
    fn decision(&mut self, e: &Event, current: bool, fleet: &Fleet) {
        let b = e.b;
        // Such a decision is mostly `not-acted`, since nothing runs.
        if b["rule"] == NOT_RUN {
            self.explain_not_run(b);
        }
        // An automatic offer got past admission, but the bridge refused
        // the bind. Its trigger predates any retry that reported the result.
        if current
            && b["rule"] == "queue-bind-refused"
            && b["state"] == "not-acted"
            && b["action"] == "park"
            && let Some(trigger) = b["trigger"].as_u64()
        {
            self.retire_question_park(trigger);
            if self.row["queue"].is_object() && trigger >= self.admit_from {
                self.admit_from = trigger.saturating_add(1);
                self.waiting
                    .retain(|key, _| !matches!(key, Wait::Admission { .. }));
            }
        }
        if b["state"] != "applied" {
            return;
        }
        let action = text(&b["action"]);
        let place = e.msg.place.seq;
        let note = &b["note"];
        let worker = b.get("worker").unwrap_or(&b["binding"]["worker"]);
        let to = b.get("to").filter(|v| v.is_string()).unwrap_or(worker);
        let inbox = note_address(to);
        // A park or an escalation can be ignored. One that starts a wait
        // replaces this one where it does so.
        let current_pr = current && e.pr().is_some();
        if current_pr && action == "review" {
            self.waiting
                .retain(|key, _| !matches!(key, Wait::ReviewAllowance(_)));
        }
        self.bind(worker, &b["binding"]);
        if note.is_object() {
            self.note(
                note,
                action,
                b["to"].as_str().unwrap_or(&fleet::address(to)),
                true,
                &e.stamp,
            );
        }
        match action {
            "land" => {
                self.unblock(place);
                self.landing.get_or_insert_with(|| e.at.clone());
            }
            // The controller is told of a refused commit. The task still
            // waits for the change, with the rule and the file as the reason.
            "escalate"
                if b["trigger"]
                    .as_u64()
                    .is_some_and(|at| self.refused_commits.contains(&at)) => {}
            "park"
                if b["rule"] == "queue-assign"
                    && b.get("asked").is_none()
                    && e.about.get("ask").is_none() =>
            {
                // Admission checks the question list before picking a worker.
                let trigger = b["trigger"].as_u64().unwrap_or_default();
                self.retire_question_park(trigger);
                // Only record admission for the current time in the queue.
                if self.row["queue"].is_object() && trigger >= self.admit_from {
                    self.admit_from = trigger;
                    self.waiting.retain(|key, _| match key {
                        Wait::Admission { .. } => false,
                        Wait::ReviewAllowance(_) => !current_pr,
                        _ => true,
                    });
                    let paused = b["paused"] == true;
                    let on = self.cause(b);
                    self.wait(
                        Wait::Admission { place, paused },
                        on,
                        text(&b["reason"]),
                        &e.at,
                    );
                }
            }
            "park" if b["for"] == "allowance" && e.pr().is_some() => {
                if current {
                    self.block(e, "allowance", text(&b["reason"]), fleet);
                }
            }
            "block" | "park" | "escalate" => {
                let on = self.cause(b);
                self.block(e, on, text(&b["reason"]), fleet)
            }
            "unblock" => self.unblock(place),
            action if directed(action) => {
                let confirmed = current
                    && self.resumes(action)
                    && (!self.requires_target(action) || e.head().is_some());
                if action == "review" {
                    self.row["round"] = json!(self.row["round"].as_u64().unwrap_or_default() + 1);
                }
                if let Some(id) = note["id"].as_str() {
                    self.await_turn(action, id, &inbox, e);
                    let origin = match self.note_states.get_mut(id) {
                        Some(NoteState::Retired { unconfirmed, .. }) if confirmed => {
                            unconfirmed.take()
                        }
                        Some(NoteState::Pending { place, .. }) if confirmed => Some(*place),
                        _ => None,
                    };
                    if let Some(origin) = origin {
                        self.unblock(origin);
                    }
                    return;
                }
                if confirmed {
                    let origin = fleet
                        .binding(&b["binding"]["worker"])
                        .map_or(place, |v| v.place);
                    self.unblock(origin);
                }
                if worker.is_object() {
                    self.wait(
                        Wait::Bound(inbox),
                        if matches!(action, "review" | "signoff") {
                            action
                        } else {
                            "turn"
                        },
                        action,
                        &e.at,
                    );
                }
            }
            _ => {}
        }
    }
    fn turn(&mut self, t: &Task, e: &Event, current: bool, fleet: &Fleet, table: &Table) {
        let b = e.b;
        let seat = fleet::address(&b["seat"]);
        let id = text(&b["id"]).to_string();
        let current = current && self.matches_head(t, table, e.head());
        let state = turn_state(b);
        if current && state == "REVIEWING" && b["phase"] == "started" {
            let reviewer = note_address(&b["seat"]);
            let wait = self
                .waiting
                .iter()
                .filter(|(key, wait)| {
                    wait.on == "review"
                        && match key {
                            Wait::Ready => true,
                            Wait::Bound(to) => to == &reviewer,
                            Wait::Note(note, to) => {
                                to == &reviewer && e.admitted.iter().any(|n| n["id"] == *note)
                            }
                            _ => false,
                        }
                })
                .map(|(_, wait)| wait)
                .min_by(|a, b| a.since.cmp(&b.since));
            if let Some(wait) = wait {
                self.reviews.entry(reviewer).or_insert_with(|| wait.clone());
            }
        }
        let mut kept = Vec::new();
        if b["phase"] == "started" && state.is_empty() {
            let bound = Wait::Bound(note_address(&b["seat"]));
            let admits = |id: &String| e.admitted.iter().any(|n| n["id"] == *id);
            let ends = self.waiting.iter().filter(|(key, _)| match key {
                Wait::Note(id, _) => admits(id),
                key => **key == bound,
            });
            kept.extend(ends.map(|(key, wait)| (key.clone(), wait.clone())));
        }
        for n in &e.admitted {
            let recipient = n["to"]
                .as_str()
                .or(e.msg.env.seat.as_deref())
                .or_else(|| control_name(&b["seat"]))
                .unwrap_or(&seat);
            let kind = text(&n["kind"]);
            let note = text(&n["id"]);
            let mut unconfirmed = None;
            let mut report_for = None;
            // A Forge push or close may have arrived since the first notice.
            // Match each note now, but keep its original position relative to a park.
            // After recovery, a report's first admission can be its end.
            let started = b["phase"] == "started";
            if (started || kind == "report")
                && let Some((origin, target)) = self.take_origin(note, e.msg.place.seq)
                && self.matches_note(t, table, &target)
            {
                let worker = b["seat"]["kind"] == "worker";
                // The turn envelope's target and request belong only to its
                // initiating note. A secondary sendback can be confirmed later.
                let primary =
                    e.admitted.len() == 1 || (n["seq"].is_u64() && n["seq"] == b["note"]["seq"]);
                if kind == "report" {
                    report_for = Some(seat.clone());
                }
                match kind {
                    _ if !started || (primary && !current) || !self.resumes(kind) => {}
                    _ if self.requires_target(kind) => {
                        if target.head.is_some() || (primary && e.head().is_some()) {
                            self.unblock(origin);
                        } else {
                            unconfirmed = Some(origin);
                        }
                    }
                    "answer" | "report" | "build" | "test" if worker => {
                        if let Some(ask) = target.ask.as_deref() {
                            self.resolve_ask(ask, origin, e);
                        } else if primary && let Some(ask) = e.about["ask"].as_str() {
                            self.resolve_ask(ask, origin, e);
                        }
                    }
                    _ if !current => {}
                    // A binding's assign note follows its decision. Only a
                    // separate decision naming this note proves a later assignment.
                    "assign" if worker => {
                        let bound = fleet.binding(&b["seat"]).map_or(origin, |v| v.place);
                        self.unblock(origin.min(bound));
                        unconfirmed = Some(origin);
                    }
                    _ if directed(kind) => self.unblock(origin),
                    _ => {}
                }
            }
            self.retire_note(note, unconfirmed, report_for);
            // Retire the NOTE immediately, but consume its report only
            // once the admission supplies the ask, possibly at turn end.
            if kind == "report"
                && let Some(ask) = n["ask"].as_str()
                && let Some(NoteState::Retired { report_for, .. }) = self.note_states.get_mut(note)
                && report_for.as_ref() == Some(&seat)
            {
                *report_for = None;
                // Each ask is a unique envelope. A task topic can also
                // admit the reply to its control's legacy ask, but only
                // with a verified delivery to that original inbox.
                self.waiting.retain(|key, _| {
                    !matches!(key, Wait::Report(requester, id) if id == ask
                        && (requester == &seat || n["report_inbox"] == *requester))
                });
            }
            self.note(n, kind, recipient, false, &e.stamp);
        }
        match text(&b["phase"]) {
            "started" => {
                self.holds.remove(&seat);
                self.waiting.remove(&Wait::Bound(note_address(&b["seat"])));
                self.clear_allowance(&seat);
                self.waiting
                    .remove(&Wait::SeatAllowance(note_address(&b["seat"])));
                if state == "REVIEWING" {
                    self.waiting.remove(&Wait::Ready);
                    if current {
                        self.waiting
                            .retain(|key, _| !matches!(key, Wait::ReviewAllowance(_)));
                    }
                }
                let keys = kept.iter().map(|(key, _)| key.clone()).collect();
                self.waiting.extend(kept);
                self.turns.insert(
                    id,
                    ActiveTurn {
                        seat,
                        legacy: e.msg.env.seat.clone(),
                        state: state.into(),
                        started: e.msg.place.seq,
                        reported: None,
                        refused: false,
                        ready: false,
                        kept: keys,
                    },
                );
            }
            "ended" | "failed" => {
                let turn = self.end_turn(&id);
                let told = turn.as_ref().is_some_and(|turn| turn.refused);
                let ready = turn.as_ref().is_some_and(|turn| turn.ready);
                let started = turn.as_ref().map_or(e.msg.place.seq, |turn| turn.started);
                let reported = turn.and_then(|turn| turn.reported);
                // A turn that got no further than an earlier owed round end,
                // or a round end that ran alone, states no `forge_has`.
                let stopped = b["forge_has"].is_null() && b["from_turn"].is_string();
                let refused =
                    told || (b["outcome"] == "blocked" && (b["forge_has"] == false || stopped));
                let owed = b["forge_has"] == false && !refused;
                // An owed end names the head that was committed for it. After a
                // restart no commit was tried yet: the bridge runs the round end.
                let push = owed && (b["end_head"].is_string() || b["ending"]["kind"] == "restart");
                // An end without an `ending` has its reason in `error`.
                let why = [&b["ending"]["why"], &b["error"]]
                    .into_iter()
                    .find_map(|why| why.as_str().filter(|why| !why.is_empty()));
                if refused {
                    // No push of the earlier round end comes before the change.
                    let earlier = text(&b["from_turn"]);
                    self.waiting
                        .retain(|key, _| !matches!(key, Wait::Push { end, .. } if end == earlier));
                    let known = self
                        .waiting
                        .keys()
                        .any(|key| matches!(key, Wait::Refused { .. }));
                    if told && stopped {
                        self.owe_refused(&id, earlier);
                    } else if !told && !known {
                        // The debt can be an earlier turn's, known by its end.
                        let debt = if stopped { earlier } else { id.as_str() };
                        self.refuse(e, debt, why.unwrap_or("commit refused"));
                    }
                } else if owed {
                    if push && !b["end_head"].is_string() {
                        self.cut_ends.insert(e.msg.env.id.clone());
                    }
                    let (on, detail) = if push {
                        ("push", "round end")
                    } else {
                        ("change", why.unwrap_or("work not committed"))
                    };
                    self.wait(
                        Wait::Push {
                            turn: id,
                            end: e.msg.env.id.clone(),
                            seat: seat.clone(),
                            binding: b["binding"].as_u64(),
                        },
                        on,
                        detail,
                        &e.at,
                    );
                } else if stopped
                    && b["phase"] == "failed"
                    && b["ending"]["kind"] != "restart"
                    && self.cut_ends.remove(text(&b["from_turn"]))
                {
                    // The round end after the restart was tried and made no
                    // push. The bridge does not run it alone again.
                    let detail = single_line(why.unwrap_or("work not committed"), 200);
                    for (key, wait) in &mut self.waiting {
                        if matches!(key, Wait::Push { end, .. } if end == text(&b["from_turn"])) {
                            wait.on = "change".into();
                            wait.detail.clone_from(&detail);
                            wait.since.clone_from(&e.at);
                        }
                    }
                }
                let limited = matches!(text(&b["ending"]["kind"]), "limit" | "allowance-spent");
                if limited {
                    if !push && current && state == "CODING" && !ready {
                        self.wait(Wait::Allowance(seat, started), "allowance", "", &e.at);
                    }
                } else if b["outcome"] == "blocked" && !refused {
                    // The end confirms a block already projected during this
                    // turn, even if an answer or unblock has since cleared it.
                    let ask = e.about["ask"].as_str();
                    if reported.is_some_and(|block| {
                        ask.is_none_or(|ask| block.asks.iter().any(|id| id == ask))
                    }) {
                        return;
                    }
                    // A park for another cause does not say that the seat
                    // is blocked. The seat's own word does, whatever it names.
                    let blocked = self.waiting.iter().any(|(key, wait)| {
                        matches!(key, Wait::Owner { .. })
                            && (wait.on == "owner" || self.stands_for_block(key))
                    });
                    if !blocked || ask.is_some() {
                        self.block(e, "owner", "", fleet);
                    }
                }
            }
            _ => {}
        }
    }
    fn read(&mut self, t: &Task, e: &Event, fleet: &Fleet, current: bool, table: &Table) {
        let b = e.b;
        match e.kind {
            "evt.forge.issue" => match text(&b["kind"]) {
                "issue-closed" => {
                    self.row["closed_at"] = b["closed_at"].clone();
                    self.finish();
                }
                "issue-opened" => {
                    // An opening after an end is a reopen, as the coordinator
                    // has it. The closure before it can be missing: the forge
                    // states none from while its adaptor was away. It withholds
                    // the opening of an issue that a landing left open, unless
                    // the operator asks for that read (hgl-ai#3716).
                    if self.row.get("closed_at").is_some() || self.row.get("landed").is_some() {
                        remove(&mut self.row, &["landed"]);
                        if let Some(queue) = &self.claimable {
                            self.row["queue"] = queue.clone();
                            self.admit_from = e.msg.place.seq;
                        }
                    }
                    remove(&mut self.row, &["closed_at"]);
                    self.done = false;
                }
                "issue-labelled" if b["number"] == t.issue && e.about["repo"] == t.repo => {
                    let labels: Vec<_> = rows(&b["names"])
                        .iter()
                        .filter(|name| !text(name).is_empty())
                        .cloned()
                        .collect();
                    self.row["labels"] = json!(labels);
                    let has = |name: &str| {
                        rows(&b["names"])
                            .iter()
                            .any(|s| text(s).eq_ignore_ascii_case(name))
                    };
                    let priority = has("priority");
                    self.row["priority"] = json!(priority);
                    self.units = labelled_units(rows(&b["names"]));
                    let claimable = has("ready")
                        && !["claimed", "blocked", "needs-owner", "pr-ready", "bundled"]
                            .into_iter()
                            .any(has);
                    self.claimable = claimable
                        .then(|| json!({"priority":priority,"created_at":b["created_at"]}));
                    if let Some(queue) = self.claimable.as_mut().filter(|_| has("bundle")) {
                        queue["bundle"] = json!(true);
                    }
                    match &self.claimable {
                        Some(queue) if !self.is_done() => {
                            if !self.row["queue"].is_object() {
                                self.admit_from = e.msg.place.seq;
                            }
                            self.row["queue"] = queue.clone();
                        }
                        _ => {
                            remove(&mut self.row, &["queue"]);
                            self.waiting
                                .retain(|key, _| !matches!(key, Wait::Admission { .. }));
                        }
                    }
                }
                _ => {}
            },
            "evt.coordinator.decision" if b["rule"] == THREAD_OVER => {
                if let Some(ask) = ended_ask(e) {
                    self.resolve_ask(ask, e.msg.place.seq, e);
                }
            }
            "evt.coordinator.decision" => {
                self.decision(e, current && self.matches_head(t, table, e.head()), fleet)
            }
            "evt.owner.answer" | "evt.owner.override" => {
                if let Some(ask) = ended_ask(e) {
                    self.resolve_ask(ask, e.msg.place.seq, e);
                }
            }
            "evt.bridge.turn" => self.turn(t, e, current, fleet, table),
            "evt.bridge.seat" => {
                let seat = fleet::address(&b["seat"]);
                let inbox = note_address(&b["seat"]);
                if b["state"] != "held" {
                    self.holds.remove(&seat);
                }
                self.waiting.remove(&Wait::SeatAllowance(inbox.clone()));
                match text(&b["state"]) {
                    "bound" => {
                        if let Some(binding) = fleet.binding(&b["seat"]) {
                            if self.resumes(first_note(b, self.fixing).0) {
                                self.unblock(binding.place);
                            }
                            self.bind(&b["seat"], &binding.row);
                        }
                        self.end_turns_of(&seat);
                        self.clear_allowance(&seat);
                        self.waiting
                            .entry(Wait::Bound(note_address(&b["seat"])))
                            .or_insert_with(|| {
                                let (on, kind) = first_note(b, self.fixing);
                                OpenWait::new(on, kind, &e.at)
                            });
                    }
                    "held" => {
                        self.holds.entry(seat).or_insert_with(|| Hold {
                            inbox,
                            since: e.at.clone(),
                        });
                    }
                    "cleared" => {
                        self.end(&seat);
                        self.reviews.remove(&inbox);
                        self.waiting.remove(&Wait::Bound(inbox));
                        self.clear_allowance(&seat);
                        self.end_turns_of(&seat);
                    }
                    "limited" if matches!(first_note(b, self.fixing).1, "assign" | "sendback") => {
                        self.wait(Wait::SeatAllowance(inbox), "allowance", "", &e.at);
                    }
                    _ => {}
                }
            }
            "evt.bridge.note" if b["state"] == "taken" => {
                let kind = text(&b["kind"]).trim_start_matches("note.");
                if kind == "sendback" && self.sendbacks.insert(text(&b["note"]).into()) {
                    self.fixing = true
                }
                self.await_turn(kind, text(&b["note"]), &note_address(&b["seat"]), e);
            }
            "evt.bridge.note" if b["state"] == "ended" => {
                let id = text(&b["note"]);
                match text(&b["end"]) {
                    "drop" => self.retire_note(id, None, None),
                    "move" => self.move_note(id, &b["moved_to"]),
                    // The bridge publishes end=turn before the turn starts.
                    // Only the admission itself retires the wait.
                    _ => {}
                }
            }
            "evt.roles.ready" if self.matches_head(t, table, e.head()) => {
                self.ready(&PendingReady::from_event(t.clone(), e))
            }
            "evt.roles.blocked" if b["commit_refused"].is_object() => {
                let refused = &b["commit_refused"];
                let (place, turn) = (e.msg.place.seq, text(&refused["turn"]));
                if let Some(active) = self.turns.get_mut(turn) {
                    active.refused = true;
                }
                self.refused_commits.insert(place);
                self.refuse(e, turn, &refused_commit(refused))
            }
            "evt.roles.blocked" => {
                let said: Vec<_> = text(&b["text"]).split_whitespace().collect();
                let text = single_line(&said.join(" "), 200);
                let mut awaited = awaited(e);
                // A question can end before the report that names it comes.
                let ended = |id: &String| fleet.ended_asks.contains(id);
                if let Some(awaited) = &mut awaited {
                    awaited.retain(|entry| !matches!(entry, Awaited::Thread(id) if ended(id)));
                }
                let ask = e.about["ask"].as_str().map(str::to_owned);
                let report = Report::new(text, ask, awaited);
                let (on, detail) = report.wait();
                self.reports.insert(e.msg.place.seq, report);
                self.last_report = Some(e.msg.place.seq);
                self.block(e, &on, &detail, fleet)
            }
            // Helper done closes the helper's assignment. The requester
            // still awaits admission of the corresponding report.
            "evt.roles.asked" => {
                let env = &e.msg.env;
                if let Some(seat) = env
                    .seat_parts
                    .as_ref()
                    .and_then(|parts| parts.seat.key().ok())
                    .or_else(|| {
                        env.seat
                            .as_ref()
                            .map(|name| format!("control.{}", token(name)))
                    })
                {
                    self.wait(Wait::Report(seat, env.id.clone()), "turn", "report", &e.at);
                }
            }
            // A soft limit warns and the run goes on. A seat that spent its
            // allowance says so in its turn's end or as `limited`.
            "evt.roles.limit" => {}
            "evt.roles.receipt" | "evt.roles.signoff" => {
                let kind = if e.kind == "evt.roles.receipt" {
                    "review"
                } else {
                    "signoff"
                };
                let reviewer = note_address(&b["reviewer"]);
                if kind == "review" {
                    self.reviews.remove(&reviewer);
                }
                self.waiting.retain(|key, wait| {
                    if kind == "review"
                        && b["verdict"] == "clean"
                        && matches!(key, Wait::ReviewAllowance(_))
                    {
                        return false;
                    }
                    if wait.on != kind {
                        return true;
                    }
                    match key {
                        Wait::Note(_, seat) | Wait::Bound(seat) => seat != &reviewer,
                        Wait::Ready => false,
                        _ => true,
                    }
                });
            }
            "evt.lander.landed" => {
                self.row["landed"] = json!({"place":e.msg.place.seq});
                self.finish();
            }
            "evt.lander.status" => {
                if b["outcome"] == "ready" {
                    self.landing.get_or_insert_with(|| e.at.clone());
                    self.waiting.remove(&Wait::Landing);
                } else {
                    self.landing = None;
                    let mut unmet = rows(&b["lines"])
                        .iter()
                        .filter(|line| line["status"] != "holds");
                    let conflict = unmet
                        .clone()
                        .find_map(|line| conflict_detail(text(&line["record"])));
                    let (on, detail) = if let Some(line) = pipeline::landing_hold(b) {
                        ("hold", text(&line["record"]))
                    } else if let Some(detail) = &conflict {
                        ("change", detail.as_str())
                    } else if b["minimum_tier"].is_number() {
                        let reason = rows(&b["lines"])
                            .iter()
                            .find(|line| line["item"] == 1)
                            .map_or(text(&b["summary"]), |line| text(&line["record"]));
                        ("change", reason)
                    } else if b["queue"]["place"].is_number() {
                        ("queue", text(&b["summary"]))
                    } else {
                        let reason = unmet
                            .next()
                            .map_or(text(&b["summary"]), |line| text(&line["record"]));
                        ("change", reason)
                    };
                    self.wait(Wait::Landing, on, detail, &e.at);
                }
            }
            "evt.lander.refused" => {
                self.landing = None;
                if b["failure"] == "build_not_run" {
                    self.wait_not_run(Wait::Landing, "build", text(&b["line"]), e);
                } else {
                    // The failure of a clash is only `blocked`; its line names it.
                    let detail = if b["kind"] == "CONFLICT" {
                        &b["line"]
                    } else {
                        &b["failure"]
                    };
                    let conflict = conflict_detail(text(detail));
                    self.wait(
                        Wait::Landing,
                        "change",
                        conflict.as_deref().unwrap_or_else(|| text(detail)),
                        &e.at,
                    );
                }
            }
            "evt.usage.cost" => {
                self.row["cost"] = b["cost"].clone();
                for w in rows(&b["workers"]) {
                    for binding in rows(&w["bindings"]) {
                        self.bind(&w["worker"], binding);
                    }
                    if let Some(worker) = self.workers.get_mut(&fleet::address(&w["worker"])) {
                        worker["cost"] = w["cost"].clone();
                    }
                }
            }
            "evt.tester.run" => {
                let run = text(&b["run"]);
                if b["event"] == "started" {
                    self.tests.insert(run.into());
                } else {
                    self.tests.remove(run);
                    self.progress.remove(&(e.unit.into(), run.into()));
                }
            }
            "evt.builder.progress" if e.over => {}
            "evt.builder.progress" | "evt.tester.progress" => {
                let mut p = b.clone();
                p["unit"] = json!(e.unit);
                p["place"] = e.folded["place"].clone();
                let p = Progress {
                    row: p,
                    pr: e.pr().map(|(_, n)| n),
                };
                self.progress
                    .insert((e.unit.into(), text(&b["work"]["id"]).into()), p);
            }
            "evt.builder.built"
            | "evt.tester.verdict"
            | "evt.builder.not_run"
            | "evt.tester.not_run" => {
                for id in [&b["id"], &b["replaces"]]
                    .into_iter()
                    .filter_map(Value::as_str)
                {
                    if e.unit == "tester" {
                        self.tests.remove(id);
                    }
                    self.progress.remove(&(e.unit.into(), id.into()));
                }
                if let Ok(Some(request)) = &e.request {
                    if current
                        && request.for_task(t)
                        && let Some((place, wait)) = fleet.requests.get(request)
                        && place == e.msg.place.seq
                    {
                        self.waiting.retain(
                            |k, _| !matches!(k, Wait::Request { key, .. } if key == request),
                        );
                        let key = Wait::Request {
                            key: request.clone(),
                            pr: e.pr().map(|(_, n)| n),
                        };
                        let (on, why) = (text(&wait["on"]), text(&wait["reason"]));
                        if wait["result"] == "not-run" {
                            self.wait_not_run(key, on, why, e);
                        } else {
                            self.wait(key, on, why, &e.at);
                        }
                    }
                    return;
                }
                let result = pipeline::ResultWork::read(e);
                // Also where this result is out of force itself.
                if e.unit == "tester"
                    && let Some(old) = b["retry_of"].as_str()
                {
                    self.waiting.retain(|key, _| {
                        !matches!(key, Wait::Work { unit, work, .. }
                            if unit == e.unit && work.id == old)
                    });
                }
                if result.replaced(table.replaced(&t.repo)) || table.retried(&result) {
                    return;
                }
                self.waiting.retain(|key, _| match key {
                    Wait::Work { unit, work, .. } if unit == e.unit => result.id != work.id,
                    _ => true,
                });
                // The operator's own build: its end leaves the task no wait,
                // since no later event would settle that.
                let own = e.kind == "evt.builder.not_run"
                    && b["purpose"] == "iterate"
                    && e.about["ask"].is_string();
                if current && e.kind.ends_with("not_run") && !own && !pipeline::gate_result(e) {
                    let key = Wait::Work {
                        unit: e.unit.into(),
                        work: result,
                        pr: e.pr().map(|(_, n)| n),
                    };
                    self.wait_not_run(
                        key,
                        if e.unit == "builder" { "build" } else { "test" },
                        text(&b["reason"]),
                        e,
                    );
                }
            }
            _ => {}
        }
    }
    /// Whether an `assign` waits for a seat that the bridge calls `waiting`: it
    /// has an ask for a build or a test run with no answer.
    fn holds_assign(&self, t: &Task, fleet: &Fleet) -> bool {
        self.waiting.iter().any(|(key, wait)| {
            wait.on == "turn"
                && wait.detail == "assign"
                && matches!(key, Wait::Note(_, address) if fleet.awaits(t, address))
        })
    }
    fn state(&self) -> (&str, &str, &str, bool) {
        if self.is_done() {
            return ("DONE", "", "", false);
        }
        if self.landing.is_some() {
            return ("LANDING", "", "", false);
        }
        for state in ["CODING", "FIXING", "REVIEWING", "DEBUGGING", "TESTING"] {
            if self.turns.values().any(|turn| turn.state == state) {
                return (
                    if state == "CODING" && self.fixing {
                        "FIXING"
                    } else {
                        state
                    },
                    "",
                    "",
                    false,
                );
            }
        }
        if self.progress.keys().any(|(unit, _)| unit == "builder") {
            return ("BUILDING", "", "", false);
        }
        if !self.tests.is_empty() || !self.progress.is_empty() {
            return ("TESTING", "", "", false);
        }
        if self.open_holds().next().is_some() {
            return ("WAITING", "hold", "", false);
        }
        if let Some((key, wait)) = self.primary_wait() {
            // The gate's wait has a platform's reason alone. The landing that
            // it stopped says that the gate was not run.
            let detail = if *key == Wait::Gate
                && self.not_run.values().any(|known| *known == Wait::Landing)
                && let Some(landing) = self.waiting.get(&Wait::Landing)
            {
                &landing.detail
            } else if wait.on == "owner"
                && self.stands_for_block(key)
                && let Some(said) = self.block_text()
            {
                said
            } else {
                &wait.detail
            };
            return (
                "WAITING",
                &wait.on,
                detail,
                matches!(key, Wait::Admission { paused: true, .. }),
            );
        }
        // The label outlasts the wait that the report began, unless the report
        // named what it waited for and all of that is over.
        if let Some(report) = self.labelled_report().filter(|report| !report.is_over()) {
            return match &report.named {
                Some(named) => ("WAITING", &named.on, &named.detail, false),
                None => ("WAITING", "owner", &report.text, false),
            };
        }
        ("QUEUED", "", "", false)
    }
    /// Whether this is the wait of the newest blocked turn.
    fn stands_for_block(&self, key: &Wait) -> bool {
        let stopped = self.stopped.as_ref();
        matches!(key, Wait::Owner { place, .. } if stopped.is_some_and(|s| s.wait == *place))
    }
    /// Where a wait for the owner comes from: a `report` of a block, or a
    /// `decision` of the coordinator. The detail can read the same for both.
    fn owner_origin(&self) -> &'static str {
        match self.primary_wait() {
            // With no wait the label alone holds the task, for its last report.
            None | Some((Wait::Owner { reported: true, .. }, _)) => "report",
            Some(_) => "decision",
        }
    }
    /// Whether the task waits for a report after the one at `place`.
    fn waits_for_later(&self, place: u64) -> bool {
        let said = self.stopped.as_ref().map(|stopped| stopped.said);
        said.is_some_and(|said| said > place && self.reports.contains_key(&said))
            && self.waiting.keys().any(|key| self.stands_for_block(key))
    }
    /// The last report, while the issue has the label `blocked`.
    fn labelled_report(&self) -> Option<&Report> {
        let blocked = |name: &Value| text(name).eq_ignore_ascii_case("blocked");
        let labelled = rows(&self.row["labels"]).iter().any(blocked);
        let last = self.last_report.filter(|_| labelled)?;
        self.reports.get(&last)
    }
    /// What the label makes of the owner's wait that stands for a blocked turn:
    /// the text of the last report, or of the one waited for where the last is
    /// over. A report's own wait, unlike its escalation, keeps what it names.
    fn block_text(&self) -> Option<&String> {
        let last = self.labelled_report()?;
        let stopped = self.stopped.as_ref()?;
        let own = self.reports.get(&stopped.wait);
        if own.is_some_and(|report| report.named.is_some()) {
            return None;
        }
        let waited = self.reports.get(&stopped.said).filter(|_| last.is_over());
        Some(&waited.unwrap_or(last).text)
    }
    /// Whether a note or a binding that the task waits for is the seat's.
    fn awaits(&self, inbox: &str) -> bool {
        self.open_waits()
            .any(|(key, _)| matches!(key, Wait::Note(_, to) | Wait::Bound(to) if to == inbox))
    }
    // A seat can be held while it has nothing to run for this task, such as
    // after its turn. That changes nothing about what the task waits for.
    fn open_holds(&self) -> impl Iterator<Item = (&String, &Hold)> {
        self.holds
            .iter()
            .filter(|(_, hold)| self.awaits(&hold.inbox))
    }
    fn open_waits(&self) -> impl Iterator<Item = (&Wait, &OpenWait)> {
        self.waiting.iter().filter(|(key, wait)| {
            if self.landing.is_some() && **key == Wait::Landing {
                return false;
            }
            // Without a Ready there is nothing to review.
            if wait.on == "review" && self.ready_at.is_none() {
                return false;
            }
            // A seat can be limited while it has nothing to run for this task.
            let Wait::SeatAllowance(seat) = key else {
                return true;
            };
            self.waiting.iter().any(|(key, wait)| {
                wait.on == "turn"
                    && matches!(key, Wait::Note(_, to) | Wait::Bound(to) if to == seat)
            })
        })
    }
    fn primary_wait(&self) -> Option<(&Wait, &OpenWait)> {
        let landing_wait = self
            .waiting
            .get(&Wait::Landing)
            .is_some_and(|wait| matches!(wait.on.as_str(), "queue" | "change"));
        // A turn that ended blocked after the last Ready says more than a
        // review from before it.
        let said = self.stopped.as_ref().map(|stopped| stopped.said);
        let blocked =
            said > self.ready_at && self.waiting.keys().any(|key| self.stands_for_block(key));
        self.open_waits()
            .min_by_key(|(key, wait)| match wait.on.as_str() {
                "hold" => 0,
                "allowance" | "push" => 1,
                "review" if blocked => 4,
                "review" | "signoff" => 2,
                "change" if **key == Wait::Landing && wait.detail.starts_with(LANDING_CONFLICT) => {
                    2
                }
                "turn" => 5,
                _ if **key == Wait::Gate && landing_wait => 4,
                // Work that was not committed. A block says more.
                _ if matches!(key, Wait::Push { .. }) => 4,
                _ => 3,
            })
    }
    fn publish_waits(&mut self, held: bool) {
        let state = &self.row["state"];
        let primary = (state["name"] == "WAITING" && self.open_holds().next().is_none())
            .then(|| self.primary_wait())
            .flatten();
        let primary_hold = (state["name"] == "WAITING")
            .then(|| self.open_holds().min_by_key(|(_, hold)| &hold.since))
            .flatten();
        let mut open = Vec::new();
        let mut legacy = None;
        if state["name"] == "WAITING" {
            let since = primary
                .map(|(_, wait)| wait.since.as_str())
                .or_else(|| primary_hold.map(|(_, hold)| hold.since.as_str()))
                .unwrap_or_else(|| text(&state["since"]));
            let mut wait = json!({"on":state["for"],"since":since});
            extend(&mut wait, pick(state, &["detail"]));
            if held {
                wait["detail"] = json!(HELD_ASSIGN);
            }
            open.push(wait.clone());
            wait["since"] = state["since"].clone();
            legacy = Some(wait);
        }
        if !self.is_done() {
            if let Some(since) = &self.landing {
                open.push(OpenWait::new("landing", "", since).value());
            }
            open.extend(
                self.open_holds()
                    .filter(|&(seat, _)| primary_hold.is_none_or(|(first, _)| first != seat))
                    .map(|(_, hold)| OpenWait::new("hold", "", &hold.since).value()),
            );
            open.extend(
                self.open_waits()
                    .filter(|&(key, _)| {
                        *key != Wait::Gate && primary.is_none_or(|(first, _)| first != key)
                    })
                    .map(|(_, wait)| wait.value()),
            );
            let primary_gate = primary.is_some_and(|(key, _)| *key == Wait::Gate);
            open.extend(
                self.gates
                    .iter()
                    .skip(usize::from(primary_gate))
                    .map(OpenWait::value),
            );
            if self.ready_at.is_some() {
                open.extend(self.reviews.values().map(OpenWait::value));
            }
        }
        if let Some(wait) = legacy {
            self.row["waits"] = wait;
        } else {
            remove(&mut self.row, &["waits"]);
        }
        self.row["open_waits"] = json!(open);
    }
    // Whether the task's number is that of a pull request which closed or opened
    // again since. No issue event tells of either.
    fn follow_own_pull(&mut self, t: &Task, table: &Table) -> bool {
        let closed = table.closed(&(t.repo.clone(), t.issue));
        if closed == self.pull_closed {
            return false;
        }
        self.pull_closed = closed;
        if closed {
            self.settle();
        }
        true
    }
    fn update_pr(&mut self, t: &Task, e: &Event, table: &Table) -> bool {
        let own = self.follow_own_pull(t, table);
        let current = table.task_pr(t);
        if !self.had_pr {
            self.had_pr = current.is_some() || table.closed_for(t, e);
        }
        // Progress that names no PR is the task's own, and ends with its result.
        let shown = self.progress.len();
        self.progress.retain(|(unit, _), p| {
            unit != "builder" || p.pr.is_none_or(|n| !table.closed(&(t.repo.clone(), n)))
        });
        let prior_count = self.waiting.len();
        self.waiting.retain(|key, _| match key {
            Wait::Request { pr, .. } => pr.is_none_or(|n| table.accepts_pr(t, n, current)),
            Wait::Work { unit, work, pr } => {
                !work.replaced(table.replaced(&t.repo))
                    && (unit != "tester" || !table.retried(work))
                    && pr.is_none_or(|n| table.accepts_pr(t, n, current))
            }
            _ => true,
        });
        let retired = own || self.waiting.len() != prior_count || self.progress.len() != shown;
        // The PR fold already handles replacement, held bases and fresh
        // attempts with new IDs. Follow its active platform even on the
        // same PR and head, independently of non-gate work waits.
        let gates: Vec<_> = current
            .into_iter()
            .flat_map(|pr| table.gate_waits(&t.repo, pr["number"].as_u64().unwrap_or_default()))
            .map(|item| {
                OpenWait::new(
                    text(&item["work"]),
                    text(&item["reason"]),
                    text(&item["opened"]),
                )
            })
            .collect();
        let gates_changed = self.gates != gates;
        self.gates = gates;
        let previous = self.waiting.remove(&Wait::Gate);
        if let Some(pr) = current
            && !rows(&pr["waits"]["platforms"]).is_empty()
            && let Some(wait) = self.gates.first()
        {
            self.waiting.insert(Wait::Gate, wait.clone());
        }
        let pr = current.map(|doc| pick(doc, &["number", "head"]));
        if self.row.get("pr") == pr.as_ref() {
            return retired || gates_changed || previous.as_ref() != self.waiting.get(&Wait::Gate);
        }
        if self.row["pr"].is_object() {
            self.landing = None;
            self.reviews.clear();
            self.waiting.retain(|key, wait| {
                !matches!(
                    key,
                    Wait::Landing
                        | Wait::Ready
                        | Wait::ReviewAllowance(_)
                        | Wait::Work { pr: Some(_), .. }
                        | Wait::Request { pr: Some(_), .. }
                ) && (matches!(key, Wait::Owner { .. } | Wait::Admission { .. })
                    || !matches!(wait.on.as_str(), "review" | "signoff"))
            });
            remove(&mut self.row, &["pr", "round"]);
        }
        if let Some(pr) = pr {
            self.row["pr"] = pr;
        }
        true
    }
    // Refresh just the PR link and waits, without applying NOTE,
    // worker or assignment effects from another task.
    pub fn refresh_pr(
        &mut self,
        t: &Task,
        e: &Event,
        fleet: &Fleet,
        table: &Table,
        out: &mut BTreeMap<String, Value>,
    ) -> Option<Step> {
        if !self.update_pr(t, e, table) {
            return None;
        }
        self.publish(t, e, fleet, false, out)
    }
    // A build ended, and no event of it says so. `e` is the last one before that,
    // with the time of the end.
    pub fn end_build(
        &mut self,
        t: &Task,
        id: &str,
        e: &Event,
        fleet: &Fleet,
        out: &mut BTreeMap<String, Value>,
    ) -> Option<Step> {
        self.progress.remove(&("builder".into(), id.into()))?;
        self.publish(t, e, fleet, false, out)
    }
    // The step that the event ended, if it ended one.
    pub fn fold(
        &mut self,
        t: &Task,
        e: &Event,
        fleet: &Fleet,
        table: &Table,
        out: &mut BTreeMap<String, Value>,
    ) -> Option<Step> {
        if self.row.is_null() {
            self.row = t.value();
        }
        if e.kind == "evt.roles.ready" && e.task().is_none_or(|named| named == *t) {
            // Also one that waits for the forge to confirm its head.
            self.ready_at = self.ready_at.max(Some(e.msg.place.seq));
            // The newest that states one counts, whichever head it is for.
            if let Some(headline) = e.b["headline"].as_str() {
                self.row["headline"] = json!(headline);
            }
        }
        self.update_pr(t, e, table);
        let current = table.current(t, e);
        let over = self.done;
        if current
            && let Some(ready) = &e.confirmed_ready
            && &ready.task == t
        {
            self.ready(ready);
        }
        // Occupancy follows NOTE places even if the PR is closed. A
        // completion settles the original work, even after a push or rebind.
        let assignment = e.kind == "evt.coordinator.decision"
            && matches!(text(&e.b["action"]), "assign" | "sendback" | "closed");
        // A task can run work for a different PR. Track that work by
        // its explicit task and ID while keeping waits on the selected PR.
        let running = matches!(
            e.kind,
            "evt.tester.run" | "evt.tester.progress" | "evt.builder.progress"
        ) && e.task().as_ref() == Some(t);
        let completion = matches!(
            e.kind,
            "evt.builder.built"
                | "evt.builder.not_run"
                | "evt.tester.verdict"
                | "evt.tester.not_run"
        ) || (e.kind == "evt.tester.run" && e.b["event"] == "ended");
        if e.kind == "evt.bridge.turn" && e.b["phase"] == "round-end-done" {
            self.waiting.remove(&Wait::Push {
                turn: text(&e.b["id"]).into(),
                end: text(&e.b["from_turn"]).into(),
                seat: fleet::address(&e.b["seat"]),
                binding: e.b["binding"].as_u64(),
            });
            // The files that were refused are committed and pushed.
            let (id, end) = (text(&e.b["id"]), text(&e.b["from_turn"]));
            self.waiting.retain(
                |key, _| !matches!(key, Wait::Refused { turn, .. } if turn == id || turn == end),
            );
        } else if running
            || completion
            // A question outlives the PR that was current when it was asked, and
            // a task can wait on the question of another.
            || ended_ask(e).is_some()
            || (fleet.current(e) && (current || assignment || e.kind == "evt.bridge.turn"))
        {
            self.read(t, e, fleet, current, table);
        } else if e.kind == "evt.bridge.note" && e.b["state"] == "taken" {
            // Delivery can precede the Forge push. Retain its original place
            // and request for admission without starting a wait on another head.
            self.observe_note(text(&e.b["note"]), e);
        }
        // A Ready from before the end, or from while it was over, is of the
        // earlier work.
        if over && !self.done {
            self.revived = e.msg.place.seq;
            self.ready_at = None;
            self.waiting.remove(&Wait::Ready);
        }
        self.publish(t, e, fleet, current || e.kind != "evt.lander.landed", out)
    }
    fn publish(
        &mut self,
        t: &Task,
        e: &Event,
        fleet: &Fleet,
        describe: bool,
        out: &mut BTreeMap<String, Value>,
    ) -> Option<Step> {
        self.row["folded"] = e.folded.clone();
        if let Some(last) = &self.notes.by_task {
            self.row["last"] = json!(last);
            self.row["seats"] = json!(self.notes.by_seat);
        }
        let mut trees = fleet.trees(t);
        for tree in &mut trees {
            if let Some(n) = self.notes.get_seat(text(&tree["seat"])) {
                tree["last"] = json!(n);
            }
        }
        list(&mut self.row, "trees", trees);
        list(
            &mut self.row,
            "pending",
            self.pending
                .values()
                .filter(|a| {
                    !a.ended && a.row["seat"].as_str().is_some_and(hgl_ai_kit::hub::is_seat)
                })
                .map(|a| a.row.clone())
                .collect(),
        );
        list(
            &mut self.row,
            "ended_early",
            self.pending
                .iter()
                .filter(|(_, a)| a.ended && a.decided != a.admitted)
                .map(|(s, _)| json!(s))
                .collect(),
        );
        list(
            &mut self.row,
            "workers",
            self.workers.values().cloned().collect(),
        );
        list(
            &mut self.row,
            "progress",
            self.progress.values().map(|p| p.row.clone()).collect(),
        );
        // An admitted custom test note or a seat clear can retire the
        // request without a tester verdict.
        self.waiting.retain(
            |k, _| !matches!(k, Wait::Request { key, .. } if fleet.requests.get(key).is_none()),
        );
        let (name, on, detail, paused) = self.state();
        let origin = (on == "owner").then(|| self.owner_origin());
        let held = matches!(on, "build" | "test" | "turn") && self.holds_assign(t, fleet);
        let prev = &self.row["state"];
        let mut ended = None;
        let mut row = json!({"id":e.msg.env.id,"place":e.msg.place.seq,"kind":e.kind,"sender":e.msg.env.sender,"at":e.at,"state":name});
        if describe && e.kind == "evt.bridge.note" {
            row["note"] = pick(e.b, &["kind", "sender", "seat", "state", "end"]);
            row["note"]["id"] = e.b["note"].clone();
        }
        if describe && let Some(summary) = summary(e) {
            row["summary"] = json!(single_line(&summary, 200));
        }
        let from = prev["name"].as_str().unwrap_or("QUEUED");
        let changed =
            name != from || text(&prev["for"]) != on || (prev["paused"] == true) != paused;
        if changed
            || prev["name"].is_null()
            || text(&prev["detail"]) != detail
            || prev["origin"].as_str() != origin
        {
            let mut state = json!({"name":name,"since":e.at,"place":e.msg.place.seq});
            if paused {
                state["paused"] = json!(true);
            }
            if !changed && !prev["name"].is_null() {
                // Only the detail or the origin differs: the same wait goes on,
                // and the timeline has no change to point at.
                extend(&mut state, pick(prev, &["since", "place"]));
            } else if changed {
                row["change"] = json!({"from":from,"to":name});
                if paused {
                    row["paused"] = json!(true);
                }
                if !on.is_empty() {
                    row["change"]["for"] = json!(on);
                }
                // Both by the hub's time. An older index entry can have the
                // later time of its write: an end before it is no duration.
                ended = parse_stamp(text(&prev["since"]))
                    .zip(parse_stamp(&e.at))
                    .and_then(|(from, to)| u64::try_from((to - from).num_seconds()).ok())
                    .map(|seconds| Step {
                        state: text(&prev["name"]).into(),
                        on: text(&prev["for"]).into(),
                        units: self.units.clone(),
                        seconds,
                    });
            }
            if !on.is_empty() {
                state["for"] = json!(on);
            }
            if !detail.is_empty() {
                state["detail"] = json!(detail);
            }
            if let Some(origin) = origin {
                state["origin"] = json!(origin);
            }
            self.row["state"] = state;
        }
        self.publish_waits(held);
        // A listed tree still refreshes the task after the closing row.
        if !self.is_done() || self.first.get("done_at").is_none() {
            self.append(t, e, row, out);
        }
        self.due = true;
        if !e.far {
            self.render(t, out);
        }
        ended
    }
    pub fn is_due(&self) -> bool {
        self.due
    }
    // The task and its timeline as the last event left them.
    pub fn render(&mut self, t: &Task, out: &mut BTreeMap<String, Value>) {
        #[cfg(test)]
        {
            self.renders += 1;
        }
        if std::mem::take(&mut self.due_rows) {
            self.render_part(t, out);
            let key = format!("doc.state.timeline.{}", t.key());
            out.insert(key, self.first.clone());
        }
        out.insert(format!("doc.state.task.{}", t.key()), self.row.clone());
        self.due = false;
    }
    fn render_part(&mut self, t: &Task, out: &mut BTreeMap<String, Value>) {
        if self.part == 0 {
            self.first["rows"] = json!(self.timeline);
            return;
        }
        let n = self.part + 1;
        let mut tail = t.value();
        tail["part"] = json!(n);
        tail["folded"] = self.first["folded"].clone();
        tail["rows"] = json!(self.timeline);
        out.insert(format!("doc.state.timeline.{}.{n}", t.key()), tail);
    }
    fn append(&mut self, t: &Task, e: &Event, row: Value, out: &mut BTreeMap<String, Value>) {
        let size = serde_json::to_vec(&row).unwrap().len() + 1;
        if self.bytes + size > thread::PART_BYTES {
            if self.due_rows {
                self.render_part(t, out);
            }
            self.timeline.clear();
            self.bytes = 0;
            self.part += 1;
        }
        self.bytes += size;
        self.timeline.push(row);
        self.due_rows = true;
        if self.first.is_null() {
            self.first = t.value();
        }
        self.first["parts"] = json!(self.part + 1);
        self.first["folded"] = e.folded.clone();
        if self.is_done() {
            if self.first.get("done_at").is_none() {
                self.first["done_at"] = json!(e.at);
            }
        } else {
            remove(&mut self.first, &["done_at"]);
        }
    }
}

// The question that the event ends: the owner answered it, the operator closed it
// with no answer (hgl-ai#3853), or the coordinator read in the owner unit's record
// that it is over.
pub fn ended_ask<'a>(e: &Event<'a>) -> Option<&'a str> {
    let b = e.b;
    if e.kind == "evt.coordinator.decision" {
        let over = b["rule"] == THREAD_OVER;
        return over.then(|| over_question(&e.msg.env.id)).flatten();
    }
    if e.kind == "evt.owner.answer" {
        return b["id"].as_str();
    }
    if e.kind != "evt.owner.override" || b["way"] != "close" || b["outcome"] != "done" {
        return None;
    }
    b["item"]["id"].as_str()
}

// The question of a `wait-thread-over` decision, which names it in its ID alone:
// `wait-thread-over-<thread>-<event>-<task>`, the last two as 16 hex digits each. An
// ID of any other shape is no evidence. No event of the owner unit says that
// it accepted a withdrawal, and it can refuse the one that the asker sent. A
// conversation can be opened again, so the end of one is not kept.
fn over_question(id: &str) -> Option<&str> {
    let rest = id.strip_prefix(THREAD_OVER)?.strip_prefix('-')?;
    let (ask, more) = rest.split_at_checked("q-01234567".len())?;
    let (event, task) = more.strip_prefix('-')?.split_once('-')?;
    let is_hex = |s: &str, len: usize| {
        s.len() == len && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
    };
    (is_hex(ask.strip_prefix("q-")?, 8) && is_hex(event, 16) && is_hex(task, 16)).then_some(ask)
}

// What was refused, by rule, file and line (evt.roles.blocked.v1). The count
// comes first, since a long list is cut.
fn refused_commit(refused: &Value) -> String {
    let at = rows(&refused["at"]).iter().map(|hit| {
        let line = hit["line"].as_u64().map(|n| format!(":{n}"));
        let (rule, path) = (text(&hit["rule"]), text(&hit["path"]));
        format!("{rule} at {path}{}", line.unwrap_or_default())
    });
    let at: Vec<_> = at.collect();
    let count = at.len() as u64 + refused["omitted"].as_u64().unwrap_or_default();
    let places = if count > 1 {
        format!(" at {count} places")
    } else {
        String::new()
    };
    format!("commit refused{places}: {}", at.join(", "))
}

// What a worker's block waits for (evt.roles.blocked.v1 `waits_for`), with the
// question of its envelope. None where the list is empty or fails a reader check,
// as if it were absent.
fn awaited(e: &Event) -> Option<Vec<Awaited>> {
    let list = rows(&e.b["waits_for"]);
    if e.seat_parts()?["kind"] != "worker" || !(1..=8).contains(&list.len()) {
        return None;
    }
    let mut awaited = Vec::new();
    for entry in list {
        let entry = entry.as_object().filter(|entry| entry.len() == 1)?;
        let (kind, value) = entry.iter().next()?;
        awaited.push(match kind.as_str() {
            "issue" => Awaited::Issue(format!(
                "{}#{}",
                value["repo"].as_str()?,
                value["issue"].as_u64()?
            )),
            "thread" => Awaited::Thread(value.as_str()?.into()),
            "operator" => Awaited::Operator,
            _ => Awaited::Other,
        });
    }
    if let Some(ask) = e.about["ask"].as_str() {
        let named = |entry: &Awaited| matches!(entry, Awaited::Thread(id) if id == ask);
        if !awaited.iter().any(named) {
            awaited.insert(0, Awaited::Thread(ask.into()));
        }
    }
    Some(awaited)
}

// `change` for issues, and `owner` where the owner has something to do or no
// issue is named. None for an owner's wait with no entry of an unknown kind:
// the note says enough.
fn named_wait(awaited: &[Awaited]) -> Option<NamedWait> {
    let has = |kind: fn(&Awaited) -> bool| awaited.iter().any(kind);
    let owner = has(|entry| matches!(entry, Awaited::Thread(_) | Awaited::Operator));
    let on = if !owner && has(|entry| matches!(entry, Awaited::Issue(_))) {
        "change"
    } else if has(|entry| matches!(entry, Awaited::Other)) {
        "owner"
    } else {
        return None;
    };
    let names: Vec<_> = awaited
        .iter()
        .map(|entry| match entry {
            Awaited::Issue(name) | Awaited::Thread(name) => name.as_str(),
            Awaited::Operator => "operator",
            Awaited::Other => "other",
        })
        .collect();
    Some(NamedWait {
        on: on.into(),
        detail: single_line(&fit_names(&names, 200), 200),
    })
}

// As many whole names as fit, the shortest first, and how many are left out.
fn fit_names(names: &[&str], max: usize) -> String {
    let all = names.join(", ");
    if all.len() <= max {
        return all;
    }
    // The first name has no comma before it.
    let mut room = (max + ", ".len()).saturating_sub(", and 9 more".len());
    let mut shortest: Vec<_> = (0..names.len()).collect();
    shortest.sort_by_key(|&at| names[at].len());
    let mut kept = BTreeSet::new();
    for at in shortest {
        let Some(left) = room.checked_sub(names[at].len() + ", ".len()) else {
            break;
        };
        room = left;
        kept.insert(at);
    }
    let shown: Vec<_> = kept.iter().map(|&at| names[at]).collect();
    format!(
        "{}, and {} more",
        shown.join(", "),
        names.len() - kept.len()
    )
}

// The lander's gate record names the PR blocking a stacked build.
fn conflict_detail(record: &str) -> Option<String> {
    let (_, tail) = record.split_once("conflicts with ")?;
    let digits = tail.strip_prefix('#')?;
    let end = digits
        .find(|c: char| !c.is_ascii_digit())
        .unwrap_or(digits.len());
    (end != 0).then(|| format!("{LANDING_CONFLICT}{}", &digits[..end]))
}

// A binding can arrive before the decision that names its note. The role
// tells which wait it starts. The decision corrects the detail if it differs.
fn first_note(b: &Value, fixing: bool) -> (&'static str, &'static str) {
    match b["seat"]["role"].as_str().unwrap_or(text(&b["role"])) {
        "review" | "reviewer" => ("review", "review"),
        s if s.starts_with("review-") => ("review", "review"),
        "architect" => ("signoff", "signoff"),
        "debug" | "debugger" => ("turn", "debug"),
        "test" | "test-writer" => ("turn", "write-tests"),
        "pin" | "pin-updater" => ("turn", "pin"),
        _ if fixing => ("turn", "sendback"),
        _ => ("turn", "assign"),
    }
}

// The state that a turn gives its task. It is empty for a control seat's turn
// on a task that it does not work itself, such as the controller's on an
// escalation: the task stays as it was. The bridge says whether a turn can write.
fn turn_state(b: &Value) -> &'static str {
    match b["role"].as_str().unwrap_or(text(&b["seat"]["role"])) {
        "reviewer" | "review" => "REVIEWING",
        "debugger" | "debug" => "DEBUGGING",
        "test-writer" | "test" => "TESTING",
        s if s.starts_with("review-") => "REVIEWING",
        _ if control_name(&b["seat"]).is_some() && b["can_write"] != true => "",
        _ => "CODING",
    }
}

fn summary(e: &Event) -> Option<String> {
    let b = e.b;
    match e.kind {
        "evt.coordinator.decision" if b["rule"] == NOT_RUN => Some(text(&b["reason"]).to_owned()),
        "evt.coordinator.decision"
            if matches!(text(&b["action"]), "escalate" | "block" | "park")
                && !text(&b["reason"]).is_empty() =>
        {
            Some(format!(
                "{} {}: {}",
                text(b.get("state")?),
                text(&b["action"]),
                text(&b["reason"])
            ))
        }
        "evt.bridge.seat" | "evt.coordinator.decision" => Some(format!(
            "{} {} {}",
            text(b.get("state")?),
            text(&b["action"]),
            b["binding"]
        )),
        "evt.builder.progress" | "evt.tester.progress" => Some(b["fields"].to_string()),
        _ if pipeline::is_result(e.kind) => {
            let status = if e.kind.ends_with("not_run") {
                "not-run"
            } else if *e.field("proof") == "compiled" {
                // Compilation alone is no verdict of a test.
                "compiled"
            } else {
                text(&b["status"])
            };
            match &e.request {
                Ok(Some(r)) => Some(format!("{status} {} {}", r.ask, r.seat)),
                _ => Some(status.into()),
            }
        }
        "evt.lander.landed" => Some(landed_line(
            &e.at,
            text(&e.about["repo"]),
            e.about["pr"].as_u64()?,
            text(&b["merge"]["merge_commit"]),
        )),
        "evt.lander.status" => Some(text(&b["summary"]).to_owned()),
        "evt.roles.receipt" => Some(text(&b["verdict"]).to_owned()),
        "evt.watcher.stall" if b["kind"] == "wait_overdue" => Some(wait_overdue_summary(b)),
        _ => None,
    }
}

fn wait_debtor(owed: &Value) -> String {
    let Some((kind, value)) = owed.as_object().and_then(|map| map.iter().next()) else {
        return "other".into();
    };
    match kind.as_str() {
        "unit" => match value["host"].as_str() {
            Some(host) => format!("{}@{host}", text(&value["name"])),
            None => text(&value["name"]).to_owned(),
        },
        "seat" => serde_json::from_value::<hgl_ai_kit::Seat>(value.clone())
            .map(|seat| seat.written())
            .unwrap_or_else(|_| fleet::address(value)),
        "owner" => "owner".into(),
        "operator" => "operator".into(),
        _ => "other".into(),
    }
}

fn wait_overdue_summary(b: &Value) -> String {
    let cause = text(&b["cause"]);
    let on = b["on"].as_str().unwrap_or(cause);
    let debtor = match b.get("owed_by") {
        Some(owed) => wait_debtor(owed),
        None => text(&b["unit"]).to_owned(),
    };
    format!("wait_overdue ({cause}): {on}, owed by {debtor}")
}

// gh/state.rs. The timeline holds the history and the PR row holds
// resulting_main, in place of two mutable, cross-repository text keys.
fn landed_line(stamp: &str, repo: &str, pr: u64, merge: &str) -> String {
    format!("{stamp} {repo} #{pr} {merge}")
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn landing_tracks_review_across_seat_clear_and_reassignment() {
        let review_since = "20261229T120000Z";
        let landing_since = "20261229T120100Z";
        let mut work = Work {
            row: json!({"state":{"name":"LANDING"}}),
            landing: Some(landing_since.into()),
            ..Default::default()
        };
        work.ready_at = Some(1);
        work.wait(Wait::Ready, "review", "", review_since);
        let mut start: Value = serde_json::from_str(include_str!(
            "../../../contracts/bridge/evt.bridge.turn.v2.examples/ok/started.json"
        ))
        .unwrap();
        start["body"]["role"] = json!("reviewer");
        start["body"]["seat"]["role"] = json!("review");
        let msg =
            Message::decode(&serde_json::to_vec(&start).unwrap(), Place::new("EVT", 1)).unwrap();
        let event = Event::new(&msg, landing_since.into());
        let task = Task {
            repo: "demo".into(),
            issue: 12,
        };
        let fleet = Fleet::default();
        let table = Table::default();
        work.turn(&task, &event, true, &fleet, &table);
        assert!(!work.waiting.contains_key(&Wait::Ready));
        assert_eq!(work.state().0, "LANDING");
        work.publish_waits(false);
        assert!(work.row.get("waits").is_none());
        assert_eq!(
            work.row["open_waits"],
            json!([
                {"on":"landing","since":landing_since},
                {"on":"review","since":review_since}
            ])
        );

        let mut cleared: Value = serde_json::from_str(include_str!(
            "../../../contracts/bridge/evt.bridge.seat.v1.examples/ok/cleared-pending.json"
        ))
        .unwrap();
        cleared["body"]["seat"] = start["body"]["seat"].clone();
        let msg =
            Message::decode(&serde_json::to_vec(&cleared).unwrap(), Place::new("EVT", 2)).unwrap();
        work.read(
            &task,
            &Event::new(&msg, landing_since.into()),
            &fleet,
            true,
            &table,
        );
        work.publish_waits(false);
        let landing = json!({"on":"landing","since":landing_since});
        assert_eq!(work.row["open_waits"], json!([landing]));

        let replacement_since = "20261229T120200Z";
        start["body"]["seat"]["role"] = json!("review-final");
        start["body"]["id"] = json!("replacement");
        let seat = &start["body"]["seat"];
        work.wait(
            Wait::Bound(note_address(seat)),
            "review",
            "",
            replacement_since,
        );
        let msg =
            Message::decode(&serde_json::to_vec(&start).unwrap(), Place::new("EVT", 3)).unwrap();
        work.turn(
            &task,
            &Event::new(&msg, replacement_since.into()),
            true,
            &fleet,
            &table,
        );
        work.publish_waits(false);
        assert_eq!(
            work.row["open_waits"],
            json!([landing, {"on":"review","since":replacement_since}])
        );

        let mut receipt: Value = serde_json::from_str(include_str!(
            "../../../contracts/roles/evt.roles.receipt.v2.examples/ok/v3-review-final-of-x.json"
        ))
        .unwrap();
        receipt["body"]["reviewer"] = seat.clone();
        let msg =
            Message::decode(&serde_json::to_vec(&receipt).unwrap(), Place::new("EVT", 4)).unwrap();
        work.read(
            &task,
            &Event::new(&msg, replacement_since.into()),
            &fleet,
            true,
            &table,
        );
        work.publish_waits(false);
        assert_eq!(
            work.row["open_waits"],
            json!([{"on":"landing","since":landing_since}])
        );

        work.finish();
        assert_eq!(work.state().0, "DONE");
        work.row["state"]["name"] = json!("DONE");
        work.publish_waits(false);
        assert_eq!(work.row["open_waits"], json!([]));
    }

    #[test]
    fn landed_log() {
        let l = landed_line("20260105T120000Z", "alpha", 12, &"c".repeat(40));
        assert_eq!(l, format!("20260105T120000Z alpha #12 {}", "c".repeat(40)));
    }
    fn note(seq: u64, from: &str, to: &str, kind: &str) -> LastNote {
        LastNote {
            seq,
            kind: kind.into(),
            sender: from.into(),
            recipient: to.into(),
            at: "20261128T000000Z".into(),
            source: 0,
        }
    }
    #[test]
    fn each_seat_its_own_last_note() {
        let mut idx = NotesIndex::default();
        idx.add(note(1, "controller", "w1", "assign"));
        idx.add(note(2, "w1", "controller", "blocked"));
        idx.add(note(3, "controller", "w2", "assign"));
        assert_eq!(idx.get_seat("w1").unwrap().kind, "blocked");
        assert_eq!(idx.get_seat("w2").unwrap().kind, "assign");
        assert_eq!(idx.by_task.as_ref().unwrap().seq, 3);
        assert!(idx.get_seat("r1").is_none());
        idx.add(note(4, "controller", "all", "landed"));
        for seat in ["w1", "w2", "r1"] {
            assert_eq!(idx.get_seat(seat).unwrap().kind, "landed", "{seat}");
        }
        idx.add(note(5, "controller", "w2", "note"));
        assert_eq!(idx.get_seat("w2").unwrap().kind, "note");
        assert_eq!(idx.get_seat("w1").unwrap().kind, "landed");
    }

    #[test]
    fn last_note_per_task_with_a_tree() {
        let mut idx = NotesIndex::default();
        idx.add(note(1, "controller", "w1", "assign"));
        idx.add(note(3, "controller", "w1", "sendback"));
        idx.add(note(2, "controller", "w1", "ready"));
        assert_eq!(idx.by_task.unwrap().kind, "sendback", "older notes ignored");
        assert_eq!(idx.by_seat["w1"].seq, 3);
        assert!(!idx.by_seat.contains_key("r1"));
    }
    #[test]
    fn a_queued_sendback_cannot_rename_the_admitted_branch() {
        let mut work = Work {
            row: json!({}),
            ..Default::default()
        };
        let n = json!({"seq":10,"id":"a","branch":"one"});
        work.note(&n, "assign", "w1", true, "");
        work.note(&n, "assign", "w1", false, "");
        work.note(
            &json!({"seq":11,"id":"b","branch":"two"}),
            "sendback",
            "w1",
            true,
            "",
        );
        assert_eq!(work.pending[&10].row["branch"], "one");
        assert_eq!(work.pending[&11].row["in_flight"], true);
        assert_eq!(work.row["slot"]["seq"], 10);
    }
    #[test]
    fn landing_retires_an_id_before_its_note_place_is_known() {
        let mut w = Work {
            row: json!({}),
            ..Default::default()
        };
        w.note(&json!({"id":"delayed"}), "", "w1", false, "");
        w.finish();
        w.note(
            &json!({"id":"delayed","seq":12}),
            "sendback",
            "w1",
            true,
            "",
        );
        let old = &w.pending[&12];
        assert!(old.admitted && old.decided && old.ended);
        assert!(w.done && w.row.get("slot").is_none());
        w.note(&json!({"id":"fresh","seq":13}), "sendback", "w1", true, "");
        assert_eq!(w.row["slot"]["seq"], 13);
    }

    #[test]
    fn settled_after_checkpoint_recovers_only_matching_completion() {
        for first in [true, false] {
            let mut w = Work {
                row: json!({}),
                ..Default::default()
            };
            let n = json!({"seq":12,"id":"assign-12","class":"complex"});
            w.note(&n, "assign", "w1", first, "");
            w.finish();
            w.note(&n, "assign", "w1", !first, "");
            assert!(w.pending[&12].ended);
            assert!(w.row.get("slot").is_none());
            w.note(&json!({"seq":13,"id":"resend"}), "sendback", "w1", true, "");
            assert_eq!(w.row["slot"]["seq"], 13);
        }
    }
}
