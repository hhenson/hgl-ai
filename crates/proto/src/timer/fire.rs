//! The fire's state machine (docs/design.md §10.5, TIMER-4, TIMER-7, TIMER-10,
//! TIMER-11, TIMER-12, TIMER-21): one timer's records and an event in, the ordered
//! effects out. No I/O and no clock: the instant is in [`Env`].
//!
//! [`step`] returns the effects in the order the generator must carry them out. Each
//! [`Write`] is one fenced write to `HGL_TIMERS` (TIMER-18); the executor applies it
//! with [`apply`] and stops at the first refused one. A stop between any two effects
//! leaves records from which the next [`Event::Start`] or a repeated request continues.
//! The answer to a request is its result key, `req.<requester>.<id>`: a requester is
//! answered only by that write.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use super::schedule::{Level, Schedule, Secs, next_after};
use super::wire::{BODY_MAX, DATA_MAX};

/// How long a request result is kept (TIMER-22).
pub const RESULT_KEEP: Secs = 3600;
/// How long a signed command is valid (TIMER-4).
pub const REQUEST_VALID: Secs = 1800;
/// The most an `admitted` answer permits (TIMER-10).
pub const START_WITHIN: Secs = 30;
/// How long a result is awaited after a deadline that fell during an outage.
pub const OUTAGE_GRACE: Secs = 150;
/// How long a finished one-shot is listed (TIMER-5).
pub const FINISHED_KEEP: Secs = 24 * 3600;
/// `recent` entries kept in `st`.
pub const RECENT: usize = 16;
/// `failing` is raised at this many `fail` or `timeout` in a row (TIMER-14).
pub const FAILING_AFTER: u32 = 3;
/// The most a `detail` line keeps.
pub const DETAIL_MAX: usize = 200;
/// Slots counted in one catch-up.
const SLOT_CAP: u32 = 100_000;

/// A bucket's identity: its stream's creation time in Unix nanoseconds, as the bus
/// reads it for leases (`Bus::locks_identity`). Two creations in one second differ.
pub type Created = i128;

/// A generation (TIMER-4): the bucket's identity and the revision of the `def` write.
/// Two buckets with the same write order never share one, and within a bucket
/// revisions only rise. Compared and ordered whole.
#[derive(
    Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize,
)]
pub struct Gen {
    pub created: Created,
    pub rev: u64,
}

impl std::fmt::Display for Gen {
    /// The form in message ids: `<created>-<rev>`.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}-{}", self.created, self.rev)
    }
}

/// Who asked, and the id they chose: the key of the result.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct ReqKey {
    pub requester: String,
    pub id: String,
}

/// TIMER-3's two deliveries.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Delivery {
    /// A fire event to the owner's own subject, carrying opaque `data`.
    Call { data: String },
    /// A note to a seat, `all`, or `role:<role>`.
    Note { to: NoteTarget, body: String },
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum NoteTarget {
    Seat(String),
    All,
    Role(String),
}

/// TIMER-12.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Misfire {
    Once,
    Skip,
}

/// What a `put` asks for. Any change to it is a new generation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Hash)]
pub struct Spec {
    pub schedule: Schedule,
    pub delivery: Delivery,
    /// A `call`'s run limit: `deadline` is `fired_at` plus this.
    pub max_run: Secs,
    /// An unclaimed fire expires this long after it was fired; at most `max_run`.
    pub not_after: Secs,
    pub misfire: Misfire,
    /// The most a missed slot may be late and still fire (TIMER-12).
    pub grace: Secs,
}

impl Spec {
    pub fn check(&self) -> Result<(), String> {
        if self.max_run <= 0 || self.not_after <= 0 || self.grace < 0 {
            return Err("max_run, not_after and grace must be positive".into());
        }
        if self.not_after > self.max_run {
            return Err("not_after must be no later than max_run".into());
        }
        match &self.delivery {
            Delivery::Call { data } if data.len() > DATA_MAX => {
                return Err(format!(
                    "call data is {} bytes; at most {DATA_MAX}",
                    data.len()
                ));
            }
            Delivery::Note { body, .. } if body.len() > BODY_MAX => {
                return Err(format!(
                    "note body is {} bytes; at most {BODY_MAX}",
                    body.len()
                ));
            }
            _ => {}
        }
        match &self.schedule {
            Schedule::Every { period, .. } | Schedule::After { period, .. } if *period <= 0 => {
                return Err("period must be positive".into());
            }
            Schedule::After { first, .. } if *first <= 0 => {
                return Err("first must be positive".into());
            }
            _ => {}
        }
        Ok(())
    }
}

/// The marker a command's change carries, so a repeat is answered from it (TIMER-4).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Hash)]
pub struct Marker {
    pub key: ReqKey,
    pub answer: Answer,
    pub at: Secs,
}

/// `HGL_TIMERS/def.<user>.<name>`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Hash)]
pub struct Def {
    pub r#gen: Gen,
    pub spec: Spec,
    /// The instant the `put` was accepted: the schedule's cursor starts here, also
    /// when `st` is written later by reconciliation (TIMER-6).
    pub at: Secs,
    pub last_request: Option<Marker>,
    /// The request's signer: the hub user who registered this generation (§10.3).
    pub signer: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Hash)]
#[serde(rename_all = "lowercase")]
pub enum Phase {
    Idle,
    /// The fire is allocated and may not be published yet.
    Firing,
    /// A `call`'s fire is published.
    Running,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Hash)]
#[serde(rename_all = "lowercase")]
pub enum Life {
    Live,
    /// A cancel is accepted while an outcome is still owed (TIMER-10).
    Cancelling(Marker),
    /// TIMER-4's removal is under way; never armed again.
    Removing(Option<Marker>),
    /// A one-shot that ended, listed until `at` plus 24 h.
    Finished {
        at: Secs,
    },
}

/// The fire in flight.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Hash)]
pub struct InFlight {
    pub seq: u64,
    pub due: Secs,
    pub fired_at: Secs,
    /// End of admission: `fired_at` plus `max_run` (a `call`). Never moved.
    pub deadline: Secs,
    /// End of a first claim, or of a note's publication.
    pub not_after: Secs,
    /// Set once by recovery when the deadline fell while the generator was away.
    pub report_by: Option<Secs>,
    pub claimed_at: Option<Secs>,
    /// Admissions of this fire: the token's `n`.
    pub admits: u32,
    /// A scheduled fire moves the schedule; a manual one does not.
    pub scheduled: bool,
    /// A note's recipients, resolved once in the write that allocated the fire. A
    /// note with none is never in flight: it is settled `no-target` in that write.
    pub recipients: Vec<String>,
}

impl InFlight {
    pub fn report_by(&self) -> Secs {
        self.report_by.unwrap_or(self.deadline)
    }
}

/// A claimed fire displaced by a schedule edit.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Hash)]
pub struct Prev {
    pub r#gen: Gen,
    pub seq: u64,
    pub due: Secs,
    pub fired_at: Secs,
    pub report_by: Secs,
}

/// What a registrant reports in `done`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Outcome {
    Ok,
    Fail,
    Deferred,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct Report {
    pub outcome: Outcome,
    pub exit: Option<i32>,
    pub ms: u64,
    pub detail: String,
}

/// TIMER-9's `status`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Status {
    Ok,
    Fail,
    Deferred,
    Timeout,
    Expired,
    Superseded,
    NoTarget,
    Missed,
    Published,
    Unconfirmed,
}

impl From<Outcome> for Status {
    fn from(o: Outcome) -> Status {
        match o {
            Outcome::Ok => Status::Ok,
            Outcome::Fail => Status::Fail,
            Outcome::Deferred => Status::Deferred,
        }
    }
}

/// One fire's recorded outcome.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Hash)]
pub struct Entry {
    pub r#gen: Gen,
    pub seq: u64,
    pub due: Secs,
    pub fired_at: Secs,
    pub status: Status,
    /// Settled by its deadline or `report_by` (a `superseded` entry included).
    pub timed_out: bool,
    pub report: Option<Report>,
    /// When the reported result was recorded; set at most once.
    pub done_at: Option<Secs>,
    /// The result came after the `timeout` was written.
    pub late: bool,
    /// A note's stream sequence per recipient (TIMER-21).
    pub stream_seqs: Vec<u64>,
}

impl Entry {
    /// The answer to a `done` for this entry, first or repeated (TIMER-10).
    pub fn done_answer(&self) -> Answer {
        if self.late {
            Answer::RecordedLate
        } else if self.status == Status::Superseded {
            Answer::RecordedSuperseded
        } else {
            Answer::Recorded
        }
    }
}

/// `HGL_TIMERS/st.<user>.<name>`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Hash)]
pub struct St {
    pub r#gen: Gen,
    pub owner: String,
    pub schedule: String,
    pub life: Life,
    pub phase: Phase,
    pub next: Option<Secs>,
    /// The last `seq` allocated; only rises, across generations.
    pub seq: u64,
    pub fire: Option<InFlight>,
    pub prev: Option<Prev>,
    /// A manual fire waiting for the one in flight; its answer is `queued`.
    pub queued: Option<Marker>,
    /// The last `fire`, `pause` or `resume`, written with the change it made: a
    /// manual fire's marker carries the `seq` it was given (TIMER-4).
    pub request: Option<Marker>,
    pub recent: Vec<Entry>,
    pub fails: u32,
    /// The fire that began the current run of `fail` or `timeout`: the `failing`
    /// incident's id, the same across a restart and new for the next run.
    #[serde(default)]
    pub fails_since: Option<(Gen, u64)>,
    pub misses: u64,
    pub paused_until: Option<Secs>,
    /// `done` requests that named no fire this timer knows.
    pub stale_reports: u64,
}

impl St {
    pub fn last(&self) -> Option<&Entry> {
        self.recent.last()
    }

    /// An outcome is still owed: a claimed `call`, or a displaced one.
    pub fn owes(&self) -> bool {
        self.prev.is_some() || self.fire.as_ref().is_some_and(|f| f.claimed_at.is_some())
    }

    fn entry(&self, r#gen: Gen, seq: u64) -> Option<&Entry> {
        self.recent
            .iter()
            .find(|e| e.r#gen == r#gen && e.seq == seq)
    }

    fn entry_mut(&mut self, r#gen: Gen, seq: u64) -> Option<&mut Entry> {
        self.recent
            .iter_mut()
            .find(|e| e.r#gen == r#gen && e.seq == seq)
    }

    fn push(&mut self, e: Entry) {
        self.recent.push(e);
        if self.recent.len() > RECENT {
            self.recent.remove(0);
        }
    }

    fn marker(&self) -> Option<&Marker> {
        match &self.life {
            Life::Cancelling(m) | Life::Removing(Some(m)) => Some(m),
            _ => None,
        }
    }
}

/// Every marker the records hold: a command's answer kept beside its change. None is
/// replaced or deleted before its answer exists (TIMER-4).
pub(crate) fn markers(v: &View) -> Vec<Marker> {
    let mut out: Vec<Marker> = Vec::new();
    out.extend(v.def.as_ref().and_then(|d| d.last_request.clone()));
    if let Some(s) = &v.st {
        out.extend(s.marker().cloned());
        out.extend(s.request.clone());
        out.extend(s.queued.clone());
    }
    out
}

/// `HGL_TIMERS/win.<user>.<name>`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Hash)]
pub struct Win {
    pub r#gen: Gen,
    pub level: Level,
}

/// A request's result.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Hash)]
pub struct ReqResult {
    pub answer: Answer,
    pub at: Secs,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Hash)]
#[serde(rename_all = "kebab-case")]
pub enum Answer {
    Accepted {
        r#gen: Gen,
    },
    Unchanged {
        r#gen: Gen,
    },
    /// A cancel taken while an outcome is owed; removal follows it.
    Cancelling {
        r#gen: Gen,
    },
    Fired {
        seq: u64,
    },
    Queued,
    Paused,
    Resumed,
    Admitted {
        r#gen: Gen,
        seq: u64,
        n: u32,
        start_within: Secs,
    },
    Recorded,
    RecordedLate,
    RecordedSuperseded,
    Refused(Refusal),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Hash)]
#[serde(rename_all = "kebab-case")]
pub enum Refusal {
    /// The command's generation is not the timer's, or a `done` names nothing known.
    Stale,
    /// A new generation while an outcome of a displaced fire is owed, or a change
    /// during a cancel.
    Busy,
    /// Signed more than 30 min ago.
    Expired,
    /// A create for a name that has a different registration.
    Exists,
    Invalid(String),
    /// Not signed by the timer's owner.
    Signer,
    /// The claim's lease token is not the current holder's: hand the fire back.
    Holder,
    /// Not the fire `st` holds, or that fire is settled, cancelled or past its limits.
    Fire,
}

/// A signed request (TIMER-4). The hub checked that `signer` published it and is the
/// `requester`. `owner` is whose timer the request is for (`--for`, TIMER-16); the
/// generator routes by it, so `step` is given only requests for [`Env::owner`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Hash)]
pub struct Request {
    pub key: ReqKey,
    pub owner: String,
    pub signer: String,
    pub signed_at: Secs,
    pub command: Command,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Hash)]
#[serde(rename_all = "lowercase")]
pub enum Command {
    /// `gen: None` creates; `Some` changes that generation.
    Put {
        r#gen: Option<Gen>,
        spec: Spec,
    },
    Cancel {
        r#gen: Gen,
    },
    Fire {
        r#gen: Gen,
    },
    Pause {
        r#gen: Gen,
        until: Secs,
    },
    Resume {
        r#gen: Gen,
    },
    Claim {
        r#gen: Gen,
        seq: u64,
        lease: u64,
    },
    Done {
        r#gen: Gen,
        seq: u64,
        report: Report,
    },
}

impl Command {
    fn expires(&self) -> bool {
        !matches!(self, Command::Claim { .. } | Command::Done { .. })
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Hash)]
#[allow(clippy::large_enum_variant)] // transient, one per step
pub enum Event {
    /// A generator start, a new lease or a new stream creation time, once ready.
    Start {
        stream_lost: bool,
    },
    /// A pass of the generator's loop.
    Tick,
    Request(Request),
    /// The hub acknowledged every recipient's note of this fire.
    NotesAcked {
        r#gen: Gen,
        seq: u64,
        stream_seqs: Vec<u64>,
    },
}

/// What the generator reads besides the timer's records.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Env {
    pub now: Secs,
    pub owner: String,
    pub name: String,
    /// The token of `HGL_LOCKS/timer.reg.<owner>` as it is now.
    pub reg_lease: Option<u64>,
    /// Live seats and their roles, from `HGL_HOSTS`.
    pub seats: Vec<(String, String)>,
}

/// One timer's records as the generator reads them, and the results of requests
/// about it. `seq` is the bucket stream's last sequence: a write takes the next one.
/// `created` is the bucket's identity, the first half of every generation.
#[derive(Debug, Clone, Default, PartialEq, Eq, Hash)]
pub struct View {
    pub created: Created,
    pub seq: u64,
    pub def: Option<Def>,
    pub st: Option<St>,
    pub win: Option<Win>,
    pub req: BTreeMap<ReqKey, ReqResult>,
}

/// One fenced write. A delete names the generation it may delete.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
#[allow(clippy::large_enum_variant)] // transient; boxing would only add allocations
pub enum Write {
    Def(Def),
    DeleteDef { r#gen: Gen },
    St(St),
    DeleteSt { r#gen: Gen },
    Win(Win),
    DeleteWin { r#gen: Gen },
    Req { key: ReqKey, result: ReqResult },
    PurgeReq { key: ReqKey },
}

/// A fire on `hgl.timer.fire.<owner>`, or a note's content.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct FireMsg {
    pub owner: String,
    pub name: String,
    pub r#gen: Gen,
    pub seq: u64,
    pub due: Secs,
    pub not_after: Secs,
    pub data: String,
}

impl FireMsg {
    /// TIMER-7's `Nats-Msg-Id`.
    pub fn msg_id(&self) -> String {
        format!(
            "timer.{}.{}.g{}.{}",
            self.owner, self.name, self.r#gen, self.seq
        )
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum Publish {
    Fire(FireMsg),
    Note { recipient: String, fire: FireMsg },
}

impl Publish {
    pub fn msg_id(&self) -> String {
        match self {
            Publish::Fire(f) => f.msg_id(),
            Publish::Note { recipient, fire } => format!("{}.{recipient}", fire.msg_id()),
        }
    }
}

/// TIMER-14's alerts. A one-shot's `missed` and `unconfirmed` are raised again at
/// each start while its outcome is listed, so a stop after the outcome's write loses
/// none; their [`Alert::id`] names the fire, so the receiver keeps one per incident.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum Alert {
    Missed { r#gen: Gen, seq: u64 },
    Unconfirmed { r#gen: Gen, seq: u64 },
    Failing { r#gen: Gen, seq: u64, fails: u32 },
    Unarmed,
}

impl Alert {
    /// The incident's id: the timer, the cause and the fire it started with.
    pub fn id(&self, owner: &str, name: &str) -> String {
        match self {
            Alert::Missed { r#gen, seq } => format!("timer.{owner}.{name}.missed.g{gen}.{seq}"),
            Alert::Unconfirmed { r#gen, seq } => {
                format!("timer.{owner}.{name}.unconfirmed.g{gen}.{seq}")
            }
            Alert::Failing { r#gen, seq, .. } => {
                format!("timer.{owner}.{name}.failing.g{gen}.{seq}")
            }
            Alert::Unarmed => format!("timer.{owner}.{name}.unarmed"),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
#[allow(clippy::large_enum_variant)] // transient, one event's effects; records are moved, not copied
pub enum Effect {
    Write(Write),
    Publish(Publish),
    Alert(Alert),
}

/// Applies one accepted write to `v`. A delete of another generation changes nothing
/// but the sequence, as a conditional delete that the hub refused would not happen.
pub fn apply(v: &mut View, w: &Write) {
    v.seq += 1;
    match w {
        Write::Def(d) => v.def = Some(d.clone()),
        Write::DeleteDef { r#gen } => {
            if v.def.as_ref().is_some_and(|d| d.r#gen == *r#gen) {
                v.def = None;
            }
        }
        Write::St(s) => v.st = Some(s.clone()),
        Write::DeleteSt { r#gen } => {
            if v.st.as_ref().is_some_and(|s| s.r#gen == *r#gen) {
                v.st = None;
            }
        }
        Write::Win(x) => v.win = Some(x.clone()),
        Write::DeleteWin { r#gen } => {
            if v.win.as_ref().is_some_and(|x| x.r#gen == *r#gen) {
                v.win = None;
            }
        }
        Write::Req { key, result } => {
            v.req.insert(key.clone(), result.clone());
        }
        Write::PurgeReq { key } => {
            v.req.remove(key);
        }
    }
}

/// TIMER-10: one event, handled alone, against the records in `view`.
pub fn step(view: &View, env: &Env, event: &Event) -> Vec<Effect> {
    let mut c = Ctx {
        v: view.clone(),
        env,
        out: Vec::new(),
    };
    match event {
        Event::Start { stream_lost } => c.start(*stream_lost),
        Event::Tick => c.tick(),
        Event::Request(r) => c.request(r),
        Event::NotesAcked {
            r#gen,
            seq,
            stream_seqs,
        } => c.notes_acked(*r#gen, *seq, stream_seqs),
    }
    c.out
}

struct Ctx<'a> {
    v: View,
    env: &'a Env,
    out: Vec<Effect>,
}

impl Ctx<'_> {
    fn now(&self) -> Secs {
        self.env.now
    }

    /// One fenced write. A marker that the write replaces or deletes gets its answer
    /// first (TIMER-4): no change loses the answer of the command it displaces.
    fn write(&mut self, w: Write) {
        if !matches!(w, Write::Req { .. } | Write::PurgeReq { .. }) {
            let mut next = self.v.clone();
            apply(&mut next, &w);
            let kept: Vec<ReqKey> = markers(&next).into_iter().map(|m| m.key).collect();
            for m in markers(&self.v) {
                if !kept.contains(&m.key) {
                    self.answer_marker(&m);
                }
            }
        }
        apply(&mut self.v, &w);
        self.out.push(Effect::Write(w));
    }

    fn put_st(&mut self, st: St) {
        self.write(Write::St(st));
    }

    fn answer(&mut self, key: &ReqKey, answer: Answer) {
        if self.v.req.contains_key(key) {
            return;
        }
        let result = ReqResult {
            answer,
            at: self.now(),
        };
        self.write(Write::Req {
            key: key.clone(),
            result,
        });
    }

    /// A marker's answer, unless written already or purged by age (TIMER-4).
    fn answer_marker(&mut self, m: &Marker) {
        if self.now() - m.at < RESULT_KEEP {
            self.answer(&m.key, m.answer.clone());
        }
    }

    /// Every marker's answer that a stop may have lost.
    fn answer_markers(&mut self) {
        for m in markers(&self.v) {
            self.answer_marker(&m);
        }
    }

    fn delivery(&self) -> Option<&Delivery> {
        self.v.def.as_ref().map(|d| &d.spec.delivery)
    }

    /// Whether the timer's delivery is a note. Recovery, admission and publication
    /// decide by this, never by the recipient list.
    fn is_note(&self) -> bool {
        matches!(self.delivery(), Some(Delivery::Note { .. }))
    }

    fn fire_msg(&self, st: &St, f: &InFlight) -> FireMsg {
        // A call's opaque data, or the note's registered body: the same on every retry.
        let data = match self.delivery() {
            Some(Delivery::Call { data }) => data.clone(),
            Some(Delivery::Note { body, .. }) => body.clone(),
            None => String::new(),
        };
        FireMsg {
            owner: self.env.owner.clone(),
            name: self.env.name.clone(),
            r#gen: st.r#gen,
            seq: f.seq,
            due: f.due,
            not_after: f.not_after,
            data,
        }
    }

    fn publish(&mut self, st: &St, f: &InFlight) {
        let msg = self.fire_msg(st, f);
        if self.is_note() {
            for r in &f.recipients {
                self.out.push(Effect::Publish(Publish::Note {
                    recipient: r.clone(),
                    fire: msg.clone(),
                }));
            }
        } else {
            self.out.push(Effect::Publish(Publish::Fire(msg)));
        }
    }

    // ---- start, tick ------------------------------------------------------------

    fn start(&mut self, stream_lost: bool) {
        self.continue_removal();
        // `def`, then its armed `st`, then the result (TIMER-4): every marker is
        // answered after reconciliation and before anything is taken from the intake.
        self.reconcile();
        self.answer_markers();
        self.recover(stream_lost);
        self.realert();
        self.tick();
    }

    fn tick(&mut self) {
        self.continue_removal();
        self.purge_results();
        let now = self.now();
        let Some(st) = self.v.st.clone() else {
            return;
        };
        if self.v.def.as_ref().is_none_or(|d| d.r#gen != st.r#gen) {
            return;
        }
        // What the clock ends comes first, a finished one-shot's displaced fire too.
        self.settle_due();
        self.after_owed();
        self.window_level();
        if let Some(Life::Finished { at }) = self.v.st.as_ref().map(|s| s.life.clone()) {
            // A manual fire queued behind the last scheduled one still goes, after a
            // pause that has ended; the listing ends only when no queued work is left.
            self.resume_due();
            self.fire_due();
            let idle = self
                .v
                .st
                .as_ref()
                .is_some_and(|s| s.fire.is_none() && s.queued.is_none() && !s.owes());
            if now >= at + FINISHED_KEEP && idle {
                self.remove(None);
            }
            return;
        }
        self.resume_due();
        self.fire_due();
        self.check_armed();
    }

    fn purge_results(&mut self) {
        let now = self.now();
        let old: Vec<ReqKey> = self
            .v
            .req
            .iter()
            .filter(|(_, r)| now - r.at >= RESULT_KEEP)
            .map(|(k, _)| k.clone())
            .collect();
        for key in old {
            self.write(Write::PurgeReq { key });
        }
    }

    /// TIMER-6: `def` without an `st` of its generation gets one (TIMER-4).
    fn reconcile(&mut self) {
        let Some(def) = self.v.def.clone() else {
            return;
        };
        let st = self.v.st.clone();
        if let Some(s) = &st
            && (s.r#gen >= def.r#gen || matches!(s.life, Life::Removing(_)))
        {
            return;
        }
        let st = self.rebase(st, &def);
        self.put_st(st);
        self.window_level();
    }

    /// The `st` of a new generation, from the old one: an unclaimed fire is settled
    /// `superseded` at once; a claimed one becomes `prev` (TIMER-10). The cursor
    /// starts at the `def`'s acceptance, so a slot that fell between the `def` write
    /// and this one is caught up by TIMER-12, not lost.
    fn rebase(&self, old: Option<St>, def: &Def) -> St {
        let mut st = St {
            r#gen: def.r#gen,
            owner: self.env.owner.clone(),
            schedule: def.spec.schedule.to_string(),
            life: Life::Live,
            phase: Phase::Idle,
            next: def.spec.schedule.first_next(def.at),
            seq: 0,
            fire: None,
            prev: None,
            queued: None,
            request: None,
            recent: Vec::new(),
            fails: 0,
            fails_since: None,
            misses: 0,
            paused_until: None,
            stale_reports: 0,
        };
        if let Some(o) = old {
            st.seq = o.seq;
            st.recent = o.recent;
            st.misses = o.misses;
            st.stale_reports = o.stale_reports;
            st.prev = o.prev;
            st.request = o.request;
            if let Some(f) = o.fire {
                if f.claimed_at.is_some() {
                    st.prev = Some(Prev {
                        r#gen: o.r#gen,
                        seq: f.seq,
                        due: f.due,
                        fired_at: f.fired_at,
                        report_by: f.report_by(),
                    });
                } else {
                    st.push(superseded(o.r#gen, &f));
                }
            }
        }
        st
    }

    /// TIMER-8: `win` follows the whole level, `since` and `until` included, on every
    /// pass and whatever happens to the boundary's callback. An edit away from a
    /// window retires the earlier generation's level.
    fn window_level(&mut self) {
        let Some(def) = self.v.def.clone() else {
            return;
        };
        let current = self
            .v
            .st
            .as_ref()
            .is_some_and(|s| s.r#gen == def.r#gen && !matches!(s.life, Life::Removing(_)));
        if !current {
            return;
        }
        match &def.spec.schedule {
            Schedule::Window(w) => {
                let level = w.level(self.now());
                let cur = self.v.win.as_ref();
                if cur.is_none_or(|x| x.r#gen != def.r#gen || x.level != level) {
                    self.write(Write::Win(Win {
                        r#gen: def.r#gen,
                        level,
                    }));
                }
            }
            _ => {
                if let Some(x) = self.v.win.clone() {
                    self.write(Write::DeleteWin { r#gen: x.r#gen });
                }
            }
        }
    }

    /// TIMER-10's recovery, for a fire found in flight.
    fn recover(&mut self, stream_lost: bool) {
        let now = self.now();
        let Some(mut st) = self.v.st.clone() else {
            return;
        };
        let Some(mut f) = st.fire.clone() else {
            return;
        };
        if self.v.def.as_ref().is_none_or(|d| d.r#gen != st.r#gen) {
            return;
        }
        if !self.is_note() {
            let claimed = f.claimed_at.is_some();
            // Only a claimed call's result is awaited past its deadline; an unclaimed
            // one is `timeout` at once, as without the outage. Set once: a second
            // restart inside the window keeps it.
            if claimed && now >= f.deadline && f.report_by.is_none() {
                f.report_by = Some(f.deadline.max(now + OUTAGE_GRACE));
                st.fire = Some(f.clone());
                self.put_st(st.clone());
            }
            if (claimed && now < f.deadline && stream_lost) || (!claimed && now <= f.not_after) {
                self.publish(&st, &f);
            }
        } else if st.phase == Phase::Firing && now <= f.not_after {
            // Notes: the hub's acknowledgement of the original id is the only evidence.
            self.publish(&st, &f);
        }
    }

    /// TIMER-14: an incident that still holds is raised again at each start with its
    /// id, so a stop after the write that began it and before its alert loses none: a
    /// failing run, and a one-shot's `missed` and `unconfirmed` while it is listed.
    fn realert(&mut self) {
        let (Some(st), Some(def)) = (self.v.st.clone(), self.v.def.clone()) else {
            return;
        };
        if def.r#gen != st.r#gen {
            return;
        }
        if st.fails >= FAILING_AFTER {
            self.out.extend(failing(&st).into_iter().map(Effect::Alert));
        }
        if !def.spec.schedule.is_one_shot() {
            return;
        }
        let alerts: Vec<Alert> = st
            .recent
            .iter()
            .filter(|e| e.r#gen == st.r#gen)
            .filter_map(|e| match e.status {
                Status::Missed => Some(Alert::Missed {
                    r#gen: e.r#gen,
                    seq: e.seq,
                }),
                Status::Unconfirmed => Some(Alert::Unconfirmed {
                    r#gen: e.r#gen,
                    seq: e.seq,
                }),
                _ => None,
            })
            .collect();
        self.out.extend(alerts.into_iter().map(Effect::Alert));
    }

    /// Settles what the clock ends: a deadline or `report_by`, `not_after`, a `prev`.
    fn settle_due(&mut self) {
        let now = self.now();
        let Some(st) = self.v.st.clone() else {
            return;
        };
        if let Some(f) = &st.fire {
            if self.is_note() {
                if st.phase == Phase::Firing && now > f.not_after {
                    self.settle(Status::Unconfirmed, None, false, Vec::new());
                }
            } else if now >= f.report_by() {
                self.settle(Status::Timeout, None, true, Vec::new());
            } else if f.claimed_at.is_none() && now > f.not_after {
                self.settle(Status::Expired, None, false, Vec::new());
            }
        }
        let Some(mut st) = self.v.st.clone() else {
            return;
        };
        if let Some(p) = st.prev.clone()
            && now >= p.report_by
        {
            st.push(Entry {
                r#gen: p.r#gen,
                seq: p.seq,
                due: p.due,
                fired_at: p.fired_at,
                status: Status::Superseded,
                timed_out: true,
                report: None,
                done_at: None,
                late: false,
                stream_seqs: Vec::new(),
            });
            st.prev = None;
            self.put_st(st);
        }
    }

    /// Ends the fire in flight with `status`, re-arms, and lets a cancel proceed.
    fn settle(
        &mut self,
        status: Status,
        report: Option<Report>,
        timed_out: bool,
        stream_seqs: Vec<u64>,
    ) {
        let Some(mut st) = self.v.st.clone() else {
            return;
        };
        let Some(f) = st.fire.take() else {
            return;
        };
        let alerts = self.close(&mut st, &f, status, report, timed_out, stream_seqs);
        self.put_st(st);
        self.out.extend(alerts.into_iter().map(Effect::Alert));
    }

    /// Records `f`'s outcome in `st` and moves the schedule: the content of one write.
    fn close(
        &self,
        st: &mut St,
        f: &InFlight,
        status: Status,
        report: Option<Report>,
        timed_out: bool,
        stream_seqs: Vec<u64>,
    ) -> Vec<Alert> {
        let Some(def) = self.v.def.clone() else {
            return Vec::new();
        };
        let now = self.now();
        let one_shot = def.spec.schedule.is_one_shot();
        let status = match (status, one_shot && f.scheduled) {
            (Status::Expired, true) => Status::Missed,
            (s, _) => s,
        };
        st.push(Entry {
            r#gen: st.r#gen,
            seq: f.seq,
            due: f.due,
            fired_at: f.fired_at,
            status,
            timed_out,
            done_at: report.as_ref().map(|_| now),
            report,
            late: false,
            stream_seqs,
        });
        st.phase = Phase::Idle;
        match status {
            Status::Fail | Status::Timeout => {
                if st.fails == 0 {
                    st.fails_since = Some((st.r#gen, f.seq));
                }
                st.fails += 1;
            }
            Status::Ok | Status::Published | Status::Deferred => {
                st.fails = 0;
                st.fails_since = None;
            }
            _ => {}
        }
        let mut alerts = Vec::new();
        if matches!(status, Status::Fail | Status::Timeout) && st.fails == FAILING_AFTER {
            alerts.extend(failing(st));
        }
        if one_shot {
            match status {
                Status::Missed => alerts.push(Alert::Missed {
                    r#gen: st.r#gen,
                    seq: f.seq,
                }),
                Status::Unconfirmed => alerts.push(Alert::Unconfirmed {
                    r#gen: st.r#gen,
                    seq: f.seq,
                }),
                _ => {}
            }
        }
        if f.scheduled {
            match &def.spec.schedule {
                Schedule::After { period, first } => {
                    let fails = if matches!(status, Status::Fail | Status::Timeout) {
                        st.fails
                    } else {
                        0
                    };
                    st.next = Some(next_after(*period, *first, now, fails));
                }
                Schedule::At { .. } => {
                    st.next = None;
                    if st.life == Life::Live {
                        st.life = Life::Finished { at: now };
                    }
                }
                Schedule::Every { .. } | Schedule::Cron(_) | Schedule::Window(_) => {}
            }
        }
        // TIMER-11: slots that came due while this fire ran. `skip` fires none; `once`
        // is left to `fire_due`, which fires the newest.
        let sched = &def.spec.schedule;
        if let Some(n) = st.next.filter(|&n| n <= now && sched.is_slotted())
            && def.spec.misfire == Misfire::Skip
            && st.queued.is_none()
        {
            st.misses += u64::from(sched.slots_due(n, now, SLOT_CAP).0);
            st.next = sched.slot_after(now);
        }
        alerts
    }

    /// A cancel waits for every owed outcome, then removal starts.
    fn after_owed(&mut self) {
        let Some(st) = self.v.st.clone() else {
            return;
        };
        if let Life::Cancelling(m) = &st.life
            && !st.owes()
            && st.fire.is_none()
        {
            self.remove(Some(m.clone()));
        }
    }

    fn resume_due(&mut self) {
        let now = self.now();
        let Some(mut st) = self.v.st.clone() else {
            return;
        };
        if st.paused_until.is_some_and(|u| now >= u) {
            st.paused_until = None;
            self.rearm_after_pause(&mut st);
            self.put_st(st);
        }
    }

    fn rearm_after_pause(&self, st: &mut St) {
        let now = self.now();
        let Some(def) = self.v.def.as_ref() else {
            return;
        };
        if st.next.is_some_and(|n| n < now) {
            st.next = match &def.spec.schedule {
                s if s.is_slotted() => s.slot_after(now),
                Schedule::After { .. } => Some(now),
                _ => st.next,
            };
        }
    }

    /// TIMER-11, TIMER-12: what fires now, if anything.
    fn fire_due(&mut self) {
        let now = self.now();
        let (Some(mut st), Some(def)) = (self.v.st.clone(), self.v.def.clone()) else {
            return;
        };
        if st.fire.is_some() || st.paused_until.is_some() {
            return;
        }
        // A finished one-shot fires only the manual fire queued behind its last one.
        let finished = matches!(st.life, Life::Finished { .. });
        if !(st.life == Life::Live || finished && st.queued.is_some()) {
            return;
        }
        let sched = &def.spec.schedule;
        if let Some(m) = st.queued.take() {
            // A queued manual fire goes in place of the catch-up.
            if let Some(n) = st.next.filter(|&n| n <= now && sched.is_slotted()) {
                let (count, _) = sched.slots_due(n, now, SLOT_CAP);
                st.misses += u64::from(count);
                st.next = sched.slot_after(now);
            }
            self.allocate(st, now, false, Some(Manual::Queued(m)));
            return;
        }
        let Some(next) = st.next.filter(|&n| n <= now) else {
            return;
        };
        match sched {
            Schedule::After { .. } => {
                st.next = None;
                self.allocate(st, now, true, None);
            }
            Schedule::At { at } => {
                st.next = None;
                if now - at > def.spec.not_after {
                    st.seq += 1;
                    let seq = st.seq;
                    st.push(Entry {
                        r#gen: st.r#gen,
                        seq,
                        due: *at,
                        fired_at: now,
                        status: Status::Missed,
                        timed_out: false,
                        report: None,
                        done_at: None,
                        late: false,
                        stream_seqs: Vec::new(),
                    });
                    st.life = Life::Finished { at: now };
                    let r#gen = st.r#gen;
                    self.put_st(st);
                    self.out.push(Effect::Alert(Alert::Missed { r#gen, seq }));
                } else {
                    self.allocate(st, *at, true, None);
                }
            }
            _ => {
                let (count, newest) = sched.slots_due(next, now, SLOT_CAP);
                let newest = newest.unwrap_or(next);
                let on_time = now - newest <= def.spec.grace;
                let fire = on_time && (def.spec.misfire == Misfire::Once || count == 1);
                st.misses += u64::from(count) - u64::from(fire);
                st.next = sched.slot_after(now);
                if fire {
                    self.allocate(st, newest, true, None);
                } else {
                    self.put_st(st);
                }
            }
        }
    }

    /// TIMER-10 steps 1 to 3: the fenced allocation, the publish, `running`.
    fn allocate(&mut self, mut st: St, due: Secs, scheduled: bool, manual: Option<Manual>) {
        let now = self.now();
        let Some(def) = self.v.def.clone() else {
            return;
        };
        let due = if scheduled && matches!(def.spec.schedule, Schedule::After { .. }) {
            now
        } else if scheduled {
            due
        } else {
            now
        };
        let recipients = match &def.spec.delivery {
            Delivery::Call { .. } => Vec::new(),
            Delivery::Note { to, .. } => self.recipients(to),
        };
        st.seq += 1;
        let f = InFlight {
            seq: st.seq,
            due,
            fired_at: now,
            deadline: now + def.spec.max_run,
            not_after: now + def.spec.not_after,
            report_by: None,
            claimed_at: None,
            admits: 0,
            scheduled,
            recipients: recipients.clone(),
        };
        // A direct request is answered with its `seq`; a queued one keeps the answer
        // it was given and its age, so a purged `queued` is never written again.
        let marker = manual.map(|m| match m {
            Manual::Direct(key) => Marker {
                key,
                answer: Answer::Fired { seq: f.seq },
                at: now,
            },
            Manual::Queued(m) => m,
        });
        st.request = marker.clone().or(st.request.take());
        let note = matches!(def.spec.delivery, Delivery::Note { .. });
        if note && recipients.is_empty() {
            // TIMER-3: none live is `no-target`, settled in the allocating write itself.
            // Nothing is published and no fire is ever in flight, so no restart can
            // find one to publish or to admit.
            let alerts = self.close(&mut st, &f, Status::NoTarget, None, false, Vec::new());
            self.put_st(st);
            if let Some(m) = &marker {
                self.answer_marker(m);
            }
            self.out.extend(alerts.into_iter().map(Effect::Alert));
            return;
        }
        st.phase = Phase::Firing;
        st.fire = Some(f.clone());
        self.put_st(st.clone());
        if let Some(m) = &marker {
            self.answer_marker(m);
        }
        self.publish(&st, &f);
        if !note {
            st.phase = Phase::Running;
            self.put_st(st);
        }
    }

    fn recipients(&self, to: &NoteTarget) -> Vec<String> {
        let mut out: Vec<String> = match to {
            NoteTarget::Seat(s) => vec![s.clone()],
            NoteTarget::All => self.env.seats.iter().map(|(s, _)| s.clone()).collect(),
            NoteTarget::Role(r) => self
                .env
                .seats
                .iter()
                .filter(|(_, role)| role == r)
                .map(|(s, _)| s.clone())
                .collect(),
        };
        out.sort();
        out.dedup();
        out
    }

    fn check_armed(&mut self) {
        let Some(st) = self.v.st.as_ref() else {
            return;
        };
        if !armed(st) {
            self.out.push(Effect::Alert(Alert::Unarmed));
        }
    }

    fn notes_acked(&mut self, r#gen: Gen, seq: u64, stream_seqs: &[u64]) {
        let Some(st) = self.v.st.clone() else {
            return;
        };
        let current = self.is_note()
            && self.v.def.as_ref().is_some_and(|d| d.r#gen == r#gen)
            && st.r#gen == r#gen
            && st.phase == Phase::Firing
            && st.fire.as_ref().is_some_and(|f| f.seq == seq);
        if !current {
            return;
        }
        self.settle(Status::Published, None, false, stream_seqs.to_vec());
        self.after_owed();
        self.fire_due();
    }

    // ---- removal ------------------------------------------------------------------

    /// TIMER-4's removal from step 1, for a timer that owes nothing.
    fn remove(&mut self, marker: Option<Marker>) {
        let Some(mut st) = self.v.st.clone() else {
            return;
        };
        if st.owes() {
            return;
        }
        if let Some(f) = st.fire.take() {
            // Unclaimed: settled at once, so a paused registrant is refused.
            st.push(superseded(st.r#gen, &f));
        }
        st.phase = Phase::Idle;
        st.next = None;
        st.queued = None;
        st.life = Life::Removing(marker);
        self.put_st(st);
        self.continue_removal();
    }

    /// Steps 2 to 5, from whatever a stop left (TIMER-4). Each marker deleted with its
    /// record is answered first by [`Ctx::write`].
    fn continue_removal(&mut self) {
        let Some(st) = self.v.st.clone() else {
            return;
        };
        let Life::Removing(marker) = &st.life else {
            return;
        };
        let r#gen = st.r#gen;
        let now = self.now();
        if let Some(w) = self.v.win.clone().filter(|w| w.r#gen == r#gen)
            && w.level.until != Some(now)
        {
            let mut level = w.level;
            level.until = Some(now);
            self.write(Write::Win(Win { r#gen, level }));
        }
        if self.v.def.as_ref().is_some_and(|d| d.r#gen == r#gen) {
            self.write(Write::DeleteDef { r#gen });
        }
        if let Some(m) = marker {
            self.answer_marker(m);
        }
        if self.v.win.as_ref().is_some_and(|w| w.r#gen == r#gen) {
            self.write(Write::DeleteWin { r#gen });
        }
        self.write(Write::DeleteSt { r#gen });
    }

    // ---- requests -----------------------------------------------------------------

    fn request(&mut self, r: &Request) {
        // A retried request finds its result.
        if self.v.req.contains_key(&r.key) {
            return;
        }
        // A stop between `def` and `st` is repaired before anything is answered.
        self.reconcile();
        // A command's own answer survives the change it made, and is given before any
        // check of its age or its generation (TIMER-4); but only while its result is
        // kept: a repeat after the purge is expired, never answered afresh (TIMER-22).
        if let Some(m) = markers(&self.v)
            .into_iter()
            .find(|m| m.key == r.key && self.now() - m.at < RESULT_KEEP)
        {
            self.answer(&r.key, m.answer);
            return;
        }
        if r.command.expires() && self.now() - r.signed_at > REQUEST_VALID {
            self.answer(&r.key, Answer::Refused(Refusal::Expired));
            return;
        }
        match &r.command {
            Command::Put { r#gen, spec } => self.put(r, *r#gen, spec),
            Command::Cancel { r#gen } => self.cancel(r, *r#gen),
            Command::Fire { r#gen } => self.manual_fire(r, *r#gen),
            Command::Pause { r#gen, until } => self.pause(r, *r#gen, Some(*until)),
            Command::Resume { r#gen } => self.pause(r, *r#gen, None),
            Command::Claim { r#gen, seq, lease } => self.claim(r, *r#gen, *seq, *lease),
            Command::Done { r#gen, seq, report } => self.done(r, *r#gen, *seq, report),
        }
    }

    /// The timer's current generation, if `gen` names it and it is live.
    fn current(&self, r#gen: Gen) -> Result<St, Refusal> {
        match (&self.v.def, &self.v.st) {
            (Some(d), Some(s)) if d.r#gen == r#gen && s.r#gen == r#gen => match s.life {
                Life::Cancelling(_) | Life::Removing(_) => Err(Refusal::Busy),
                _ => Ok(s.clone()),
            },
            _ => Err(Refusal::Stale),
        }
    }

    fn put(&mut self, r: &Request, r#gen: Option<Gen>, spec: &Spec) {
        if let Err(e) = spec.check() {
            self.answer(&r.key, Answer::Refused(Refusal::Invalid(e)));
            return;
        }
        if spec.schedule.first_next(self.now()).is_none() {
            let e = "the schedule has no next fire".to_string();
            self.answer(&r.key, Answer::Refused(Refusal::Invalid(e)));
            return;
        }
        // A put during a removal is taken after the removal ends.
        self.continue_removal();
        let def = self.v.def.clone();
        let st = self.v.st.clone();
        if st
            .as_ref()
            .is_some_and(|s| matches!(s.life, Life::Cancelling(_)))
        {
            self.answer(&r.key, Answer::Refused(Refusal::Busy));
            return;
        }
        match (&def, r#gen) {
            (None, Some(_)) => {
                self.answer(&r.key, Answer::Refused(Refusal::Stale));
                return;
            }
            (Some(d), Some(g)) if d.r#gen != g => {
                self.answer(&r.key, Answer::Refused(Refusal::Stale));
                return;
            }
            (Some(d), _) if d.spec == *spec => {
                self.reconcile();
                self.answer(&r.key, Answer::Unchanged { r#gen: d.r#gen });
                return;
            }
            (Some(_), None) => {
                self.answer(&r.key, Answer::Refused(Refusal::Exists));
                return;
            }
            _ => {}
        }
        // A stop between an earlier `def` and its `st` is repaired first.
        self.reconcile();
        let st = self.v.st.clone();
        // One displaced fire at a time; and a queued manual fire belongs to the
        // generation it named, so an edit waits until it has gone (TIMER-11).
        if st
            .as_ref()
            .is_some_and(|s| s.prev.is_some() || s.queued.is_some())
        {
            self.answer(&r.key, Answer::Refused(Refusal::Busy));
            return;
        }
        // The marker about to be replaced gets its answer before the generation is
        // taken: the `def` write must be the very next one.
        if let Some(m) = def.as_ref().and_then(|d| d.last_request.clone()) {
            self.answer_marker(&m);
        }
        // The `def` write takes the next sequence: that is its generation.
        let new_gen = Gen {
            created: self.v.created,
            rev: self.v.seq + 1,
        };
        let answer = Answer::Accepted { r#gen: new_gen };
        let def = Def {
            r#gen: new_gen,
            spec: spec.clone(),
            at: self.now(),
            last_request: Some(Marker {
                key: r.key.clone(),
                answer: answer.clone(),
                at: self.now(),
            }),
            signer: r.signer.clone(),
        };
        self.write(Write::Def(def.clone()));
        debug_assert_eq!(self.v.seq, new_gen.rev);
        let st = self.rebase(st, &def);
        self.put_st(st);
        self.window_level();
        self.answer(&r.key, answer);
    }

    fn cancel(&mut self, r: &Request, r#gen: Gen) {
        let st = match self.current(r#gen) {
            Ok(s) => s,
            Err(Refusal::Busy) => {
                // Already cancelling this generation: the same outcome.
                self.answer(&r.key, Answer::Cancelling { r#gen });
                return;
            }
            Err(e) => {
                self.answer(&r.key, Answer::Refused(e));
                return;
            }
        };
        let mut st = st;
        if let Some(f) = st.fire.clone().filter(|f| f.claimed_at.is_none()) {
            // Unclaimed: settled at once.
            st.fire = None;
            st.phase = Phase::Idle;
            st.push(superseded(r#gen, &f));
        }
        if st.owes() {
            let answer = Answer::Cancelling { r#gen };
            let m = Marker {
                key: r.key.clone(),
                answer: answer.clone(),
                at: self.now(),
            };
            st.life = Life::Cancelling(m);
            st.next = None;
            st.queued = None;
            self.put_st(st);
            self.answer(&r.key, answer);
        } else {
            let m = Marker {
                key: r.key.clone(),
                answer: Answer::Accepted { r#gen },
                at: self.now(),
            };
            self.v.st = Some(st);
            self.remove(Some(m));
        }
    }

    fn manual_fire(&mut self, r: &Request, r#gen: Gen) {
        let mut st = match self.current(r#gen) {
            Ok(s) => s,
            Err(e) => {
                self.answer(&r.key, Answer::Refused(e));
                return;
            }
        };
        if st.fire.is_some() {
            // At most one queued; a second request joins it. A one-shot's too: it goes
            // when the fire in flight ends, finished or not (TIMER-11).
            if st.queued.is_none() {
                st.queued = Some(Marker {
                    key: r.key.clone(),
                    answer: Answer::Queued,
                    at: self.now(),
                });
                self.put_st(st);
            }
            self.answer(&r.key, Answer::Queued);
            return;
        }
        if matches!(st.life, Life::Finished { .. }) {
            self.answer(&r.key, Answer::Refused(Refusal::Fire));
            return;
        }
        let now = self.now();
        self.allocate(st, now, false, Some(Manual::Direct(r.key.clone())));
    }

    /// `pause` and `resume`: the change and its marker in one write, so a repeat is
    /// answered from it and never applied twice.
    fn pause(&mut self, r: &Request, r#gen: Gen, until: Option<Secs>) {
        let mut st = match self.current(r#gen) {
            Ok(s) => s,
            Err(e) => {
                self.answer(&r.key, Answer::Refused(e));
                return;
            }
        };
        st.paused_until = until;
        if until.is_none() {
            self.rearm_after_pause(&mut st);
        }
        let answer = if until.is_some() {
            Answer::Paused
        } else {
            Answer::Resumed
        };
        st.request = Some(Marker {
            key: r.key.clone(),
            answer: answer.clone(),
            at: self.now(),
        });
        self.put_st(st);
        self.answer(&r.key, answer);
        self.fire_due();
    }

    /// Admission (TIMER-10): a fenced write of `claimed_at` and `admits`, then the answer.
    fn claim(&mut self, r: &Request, r#gen: Gen, seq: u64, lease: u64) {
        let now = self.now();
        if r.signer != self.env.owner {
            self.answer(&r.key, Answer::Refused(Refusal::Signer));
            return;
        }
        let Some(mut st) = self.v.st.clone() else {
            self.answer(&r.key, Answer::Refused(Refusal::Fire));
            return;
        };
        let live = matches!(st.life, Life::Live | Life::Finished { .. });
        // Only a call is ever claimed: decided by the delivery, not by the fire.
        let call = matches!(self.delivery(), Some(Delivery::Call { .. }));
        let def_ok = call && self.v.def.as_ref().is_some_and(|d| d.r#gen == r#gen);
        let fire = st
            .fire
            .clone()
            .filter(|f| st.r#gen == r#gen && f.seq == seq);
        let Some(mut f) = fire.filter(|_| live && def_ok) else {
            self.answer(&r.key, Answer::Refused(Refusal::Fire));
            return;
        };
        if now >= f.deadline || (f.claimed_at.is_none() && now > f.not_after) {
            self.answer(&r.key, Answer::Refused(Refusal::Fire));
            return;
        }
        if self.env.reg_lease != Some(lease) {
            self.answer(&r.key, Answer::Refused(Refusal::Holder));
            return;
        }
        f.claimed_at = f.claimed_at.or(Some(now));
        f.admits += 1;
        let n = f.admits;
        st.fire = Some(f.clone());
        st.phase = Phase::Running;
        self.put_st(st);
        let start_within = START_WITHIN.min(f.deadline - now);
        self.answer(
            &r.key,
            Answer::Admitted {
                r#gen,
                seq,
                n,
                start_within,
            },
        );
    }

    /// `done` is decided by the fire it names, not by the request (TIMER-10).
    fn done(&mut self, r: &Request, r#gen: Gen, seq: u64, report: &Report) {
        let now = self.now();
        if r.signer != self.env.owner {
            self.answer(&r.key, Answer::Refused(Refusal::Signer));
            return;
        }
        let Some(mut st) = self.v.st.clone() else {
            self.answer(&r.key, Answer::Refused(Refusal::Stale));
            return;
        };
        let report = Report {
            detail: crate::redact::single_line(&report.detail, DETAIL_MAX),
            ..report.clone()
        };
        // A reported result already recorded: the same answer, rebuilt.
        if let Some(e) = st.entry(r#gen, seq).filter(|e| e.done_at.is_some()) {
            let a = e.done_answer();
            self.answer(&r.key, a);
            return;
        }
        if matches!(st.life, Life::Removing(_)) {
            self.answer(&r.key, Answer::Refused(Refusal::Stale));
            return;
        }
        let claimed_now = st.r#gen == r#gen
            && st
                .fire
                .as_ref()
                .is_some_and(|f| f.seq == seq && f.claimed_at.is_some());
        if claimed_now {
            self.settle(report.outcome.into(), Some(report), false, Vec::new());
            self.answer(&r.key, Answer::Recorded);
            self.after_owed();
            self.fire_due();
            return;
        }
        if let Some(e) = st
            .entry_mut(r#gen, seq)
            .filter(|e| e.timed_out && e.done_at.is_none())
        {
            // The first late `done`: filed in its entry; the schedule is not moved.
            e.done_at = Some(now);
            e.late = true;
            if e.status == Status::Timeout {
                e.status = report.outcome.into();
            }
            e.report = Some(report);
            let a = e.done_answer();
            self.put_st(st);
            self.answer(&r.key, a);
            return;
        }
        if let Some(p) = st.prev.clone().filter(|p| p.r#gen == r#gen && p.seq == seq) {
            st.push(Entry {
                r#gen,
                seq,
                due: p.due,
                fired_at: p.fired_at,
                status: Status::Superseded,
                timed_out: false,
                report: Some(report),
                done_at: Some(now),
                late: false,
                stream_seqs: Vec::new(),
            });
            st.prev = None;
            self.put_st(st);
            self.answer(&r.key, Answer::RecordedSuperseded);
            self.after_owed();
            return;
        }
        st.stale_reports += 1;
        self.put_st(st);
        self.answer(&r.key, Answer::Refused(Refusal::Stale));
    }
}

/// A manual fire to allocate: asked now, or taken from the queue.
enum Manual {
    Direct(ReqKey),
    Queued(Marker),
}

/// The `failing` alert of the run in `st`, by the fire that began it.
fn failing(st: &St) -> Option<Alert> {
    st.fails_since.map(|(r#gen, seq)| Alert::Failing {
        r#gen,
        seq,
        fails: st.fails,
    })
}

/// The entry of an unclaimed fire that a cancel, a removal or an edit ends at once.
fn superseded(r#gen: Gen, f: &InFlight) -> Entry {
    Entry {
        r#gen,
        seq: f.seq,
        due: f.due,
        fired_at: f.fired_at,
        status: Status::Superseded,
        timed_out: false,
        report: None,
        done_at: None,
        late: false,
        stream_seqs: Vec::new(),
    }
}

/// TIMER-6: an `st` that may be written. Enabled, not paused and without `next` only
/// with its fire in flight (a one-shot or `after`), or a finished or removed timer.
pub fn armed(st: &St) -> bool {
    if st.life != Life::Live || st.paused_until.is_some() || st.next.is_some() {
        return true;
    }
    st.fire.is_some()
}
