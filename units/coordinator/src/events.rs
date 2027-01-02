//! Facts for admission. Unknown fields are ignored. Refuse an incomplete
//! writer stamp before it can change review eligibility.
use crate::{
    Complexity, Recommendation, Refusal, Requirement, Task, Worker,
    dispatch::main_results,
    evt::{At, Origin, unique},
};
use anyhow::{Context, Result, bail, ensure};
use hgl_ai_kit::{
    About, Draft, Hub, Message, Seat, Time,
    clock::parse_stamp,
    hub::{is_head, is_host, is_id, is_repo, is_seat, new_id},
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::BTreeSet;

/// What a landing's own note says of it.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub(crate) struct Landing {
    pub repo: String,
    pub issue: Option<u64>,
    pub pr: Option<u64>,
    pub head: String,
    /// The merge commit on main.
    pub base: String,
}

/// A Ready that the forge adaptor does not act on, as the adaptor wrote it.
pub(crate) struct Unserved {
    /// The Ready's event ID.
    pub ready: String,
    pub head: String,
    pub pr: Option<u64>,
    pub cause: String,
    /// Present only where the sole refusal is `intent.branch != work.branch`.
    pub expected_branch: Option<String>,
    /// The worker can put it right.
    pub worker: bool,
    pub line: String,
    pub paths: Vec<String>,
}

/// A build or a test run that a worker asked for and that was not run.
pub(crate) struct NotRun {
    pub worker: Worker,
    /// A test run, and not a build.
    pub test: bool,
    /// The build or the run.
    pub id: String,
    pub retry_of: Option<String>,
    /// The worker's first ask. It is the same after each new try.
    pub ask: Option<String>,
    pub head: Option<String>,
    pub cause: Option<String>,
    /// A Ready build. It names no steps, so what is invalid in it is the change.
    pub ready: bool,
    pub reason: String,
}

impl NotRun {
    /// Whether the builder refused a Ready for the change itself.
    pub fn refused_change(&self) -> bool {
        self.ready && self.cause.as_deref() == Some("invalid-request")
    }
}

/// A passing release run of a worker's Ready build, by the tester's verdict.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct Tested {
    pub run: String,
    pub head: String,
    /// The verdict's EVT place.
    pub seq: u64,
    /// The EVT that `seq` is of, once dispatch has read it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub origin: Option<Origin>,
}

impl Tested {
    pub fn at(&self) -> At {
        At::of(self.seq, self.origin)
    }
}

/// The designer's word on one step of this unit (#2693): done, or blocked.
pub(crate) struct Said {
    pub id: String,
    pub seq: u64,
    /// The EVT that `seq` is of, once dispatch has read it.
    pub origin: Option<Origin>,
    pub sender: String,
    pub seat: Seat,
    pub step: String,
    /// The note, if it names that too.
    pub note: Option<String>,
    /// The note that it answers, which a done has to name.
    pub ask: Option<String>,
    pub pr: u64,
    pub head: String,
    pub text: String,
    /// The designer objects, or could not read the change.
    pub objects: bool,
}

impl Said {
    /// None if the message is not a designer topic's, or names no step, PR
    /// and head: such words answer no request.
    fn read(m: &Message, objects: bool) -> Result<Option<(Task, Self)>> {
        let seat = m.env.seat_parts.as_ref().map(|p| p.seat.clone());
        let (Some(seat @ Seat::Topic { .. }), Some(about)) = (seat, &m.env.about) else {
            return Ok(None);
        };
        let (Some(step), Some(pr), Some(head)) = (&about.step, about.pr, &about.head) else {
            return Ok(None);
        };
        if m.env.role.as_deref() != Some("designer") {
            return Ok(None);
        }
        ensure!(
            m.env.sender.strip_prefix("bridge.").is_some_and(is_host),
            "designer's word from an unverified sender"
        );
        let task: Task = serde_json::from_value(json!(seat))?;
        ensure!(
            about.repo.as_ref() == Some(&task.repo) && about.issue == Some(task.issue),
            "designer's word for another task"
        );
        let said = Self {
            id: m.env.id.clone(),
            seq: m.place.seq,
            origin: None,
            sender: m.env.sender.clone(),
            seat,
            step: step.clone(),
            note: about.note.clone(),
            ask: about.ask.clone(),
            pr,
            head: head.clone(),
            text: m.body["text"].as_str().unwrap_or_default().to_owned(),
            objects,
        };
        Ok(Some((task, said)))
    }

    /// Its EVT place.
    pub fn at(&self) -> At {
        At {
            seq: self.seq,
            origin: self.origin,
        }
    }
}

/// A role's ask for a debugger or a test writer.
pub(crate) struct HelperAsk {
    /// The envelope ID, by which the bridge knows the wait.
    pub id: String,
    pub task: Task,
    pub asker: Seat,
    /// For tests, and not for a debug.
    pub tests: bool,
    /// `build` or `run`, and its ID.
    pub work: (&'static str, String),
}

pub(crate) enum Fact {
    Rules(Vec<String>),
    Receipt(Task, Box<crate::proof::Seen>),
    Seat(Worker),
    Ready(Task),
    Unserved(Task, Unserved),
    Pull(crate::pull::Observation),
    // The lander names the PR. Its task comes from the verified binding.
    Refusal(crate::refusal::Refusal),
    Lander(crate::lander::Answer),
    Labelled(Task, Option<Complexity>),
    // A landing names its task here, or its PR alone.
    Landed(Landing),
    // The issue closed, or with a landing the change is on main.
    Closed(Task, Option<Landing>),
    Reopened(Task),
    // A bridge wrote a binding for a worker or a topic.
    Bound(Task, Seat),
    // A bridge cleared a worker that is no reviewer.
    Cleared(Worker),
    /// A bridge starts no turn of an implementor, whose account is spent.
    Limited(Worker),
    Turn(Task),
    // A worker says that it cannot go on.
    Blocked(Worker),
    /// An architect objects to a head. Without a task its PR names it.
    Withheld(Option<Task>, Box<crate::proof::Withheld>),
    // A worker's own build or test run was not run.
    NotRun(Box<NotRun>),
    /// The release tests of a worker's Ready build passed.
    Tested(Task, Box<Tested>),
    /// The designer's answer to a contract read.
    Said(Task, Box<Said>),
    WriterConflict(Task),
    // Whether either copy is an architect signoff, and each copy's PR and head.
    ReceiptConflict(Task, bool, Vec<(u64, String)>),
    // The task timeline caught up with a parked row (wake.rs).
    Wake(Task),
    /// A `Retry` wait record's `until` has come (waiting/due.rs).
    WaitAgain(Task),
    /// A land ask is due again.
    Again(Task),
    /// An account can be used again, for a task that waits.
    Allowance,
    /// A bridge read a login. Usage keeps the figures of one that is signed in.
    Reading(crate::allowance::Reading),
    /// A step of the operator or the controller is still open.
    StepAgain(Task),
    /// A bind that no bridge answered is due again.
    BindAgain(Task),
    /// A question to the owner that held the task is over.
    Answered(Task),
    /// A question to the owner holds the task, which has a worker.
    Asked(Task),
    Done(Worker, String),
    /// A role asks for a helper.
    HelperAsked(Box<HelperAsk>),
    Other,
}

impl Fact {
    pub(crate) fn task(&self) -> Option<&Task> {
        match self {
            Self::Ready(t)
            | Self::Unserved(t, _)
            | Self::Labelled(t, _)
            | Self::Closed(t, _)
            | Self::Reopened(t)
            | Self::Bound(t, _)
            | Self::Turn(t)
            | Self::WriterConflict(t)
            | Self::ReceiptConflict(t, _, _)
            | Self::Wake(t)
            | Self::WaitAgain(t)
            | Self::Again(t)
            | Self::StepAgain(t)
            | Self::BindAgain(t)
            | Self::Answered(t)
            | Self::Asked(t)
            | Self::Tested(t, _) => Some(t),
            Self::Receipt(t, _) => Some(t),
            Self::Said(t, _) => Some(t),
            Self::Withheld(t, _) => t.as_ref(),
            Self::Seat(w) | Self::Cleared(w) | Self::Blocked(w) | Self::Done(w, _) => Some(&w.task),
            Self::NotRun(n) => Some(&n.worker.task),
            Self::HelperAsked(a) => Some(&a.task),
            Self::Rules(_)
            | Self::Limited(_)
            | Self::Allowance
            | Self::Reading(_)
            | Self::Other
            | Self::Pull(_)
            | Self::Refusal(_)
            | Self::Lander(_)
            | Self::Landed(_) => None,
        }
    }
}

pub(crate) fn timestamp(v: &Value) -> bool {
    v.as_str()
        .is_some_and(|s| s.ends_with('Z') && chrono::DateTime::parse_from_rfc3339(s).is_ok())
}

pub(crate) fn revision(v: &Value) -> bool {
    timestamp(&v["updated_at"])
        && v["fingerprint"].as_str().is_some_and(|s| {
            s.len() == 64
                && s.bytes()
                    .all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase())
        })
}

pub(crate) fn commit(s: &str) -> bool {
    is_head(s) && s.bytes().any(|c| c != b'0')
}

fn seat(v: &Value) -> bool {
    if let Some(s) = v.as_str() {
        return is_seat(s);
    }
    let task =
        v["repo"].as_str().is_some_and(is_repo) && v["issue"].as_u64().is_some_and(|n| n > 0);
    match v["kind"].as_str() {
        Some("worker") => task && v["role"].is_string(),
        Some("control") => v["name"].as_str().is_some_and(is_seat),
        Some("topic") => task && v["name"].as_str().is_some_and(is_seat),
        _ => false,
    }
}

fn turn(b: &Value, v: u32) -> Result<()> {
    let schema = format!("evt.bridge.turn.v{v}");
    let id = b["id"].as_str().context("missing turn id")?;
    let (stamp, suffix) = id.split_once('-').context("turn id")?;
    ensure!(
        parse_stamp(stamp).is_some()
            && is_id(suffix)
            && suffix.len() <= 143
            && seat(&b["seat"])
            && b["host"].is_string()
            && b.get("family")
                .is_some_and(|f| f.is_null() || f.is_string()),
        "turn identity"
    );
    // A round end names no role. Any other name must be the contract's.
    ensure!(
        b.get("role").is_none_or(|role| crate::schema::accepts_at(
            &schema,
            "#/properties/role",
            role
        )),
        "unknown turn role"
    );
    if let Some(idle) = b.get("idle") {
        ensure!(
            b["phase"] == "ended"
                && b["outcome"] == "clean"
                && b["seat"]["kind"] == "worker"
                && b["notes"].as_array().is_some_and(|n| !n.is_empty())
                && crate::schema::accepts_at(&schema, "#/properties/idle", idle),
            "invalid idle"
        );
    }
    // Of v3 only, as the refused Ready below. Nothing here reads them.
    for field in ["summary_truncated", "last_message_parts"] {
        let place = format!("#/properties/{field}");
        ensure!(
            v != 3
                || b.get(field)
                    .is_none_or(|x| crate::schema::accepts_at(&schema, &place, x)),
            "invalid {field}"
        );
    }
    // Of v3 only: to a v2 turn it is a field that a reader ignores.
    if let Some(mend) = b.get("mend").filter(|_| v == 3) {
        ensure!(
            crate::schema::accepts_at(&schema, "#/properties/mend", mend)
                && matches!(b["phase"].as_str(), Some("started" | "ended" | "failed"))
                && b["seat"]["kind"] == "worker"
                && b["seat"]["role"] == "impl"
                && b["role"] == "implementor"
                && b["notes"].as_array().is_some_and(Vec::is_empty)
                && b["can_write"] == false
                && b["family"].is_null()
                && b.get("note").is_none()
                && b.get("trigger")
                    .is_none_or(|t| t.as_array().is_some_and(Vec::is_empty))
                && b.get("override").is_none()
                && b.get("from_turn").is_none()
                && b.get("runtime").is_none()
                && b.get("model").is_none()
                && b["forge_has"] != false
                && b.get("owed_host").is_none(),
            "invalid mend turn"
        );
    }
    // Of v3 only: to a v2 turn it is a field that a reader ignores.
    if let Some(refused) = b.get("ready_refused").filter(|_| v == 3) {
        let pushed = match b.get("end_head") {
            None if b["can_write"] == false => b.get("start_head"),
            end => end,
        };
        ensure!(
            b["phase"] == "failed"
                && b["outcome"] == "failed"
                && b["role"] == "implementor"
                && crate::schema::accepts_at(&schema, "#/properties/ready_refused", refused)
                && refused.get("head") == pushed,
            "invalid refused Ready"
        );
    }
    if b["phase"] == "round-end-done" {
        ensure!(
            b["forge_has"] == true
                && b["from_turn"].as_str().is_some_and(is_id)
                && b["binding"].is_u64()
                && b["end_head"].is_string(),
            "incomplete round end"
        );
        return Ok(());
    }
    ensure!(
        b["can_write"].is_boolean() && b["started_at"].is_string(),
        "turn start"
    );
    for note in b["notes"].as_array().context("turn notes")? {
        ensure!(
            note["id"].as_str().is_some_and(is_id) && note.get("from").is_none_or(seat),
            "invalid note"
        );
    }
    for trigger in b["trigger"].as_array().into_iter().flatten() {
        ensure!(
            seat(&trigger["to"]) && seat(&trigger["from"]),
            "trigger seat"
        );
    }
    if b["phase"] == "started" {
        return Ok(());
    }
    ensure!(
        b["ended_at"].is_string() && b["outcome"].is_string(),
        "missing end"
    );
    match b["phase"].as_str() {
        Some("ended") => ensure!(b["duration_ms"].is_u64(), "missing duration"),
        Some("failed") => ensure!(
            b["ending"]["kind"].is_string()
                && (b["ending"]["kind"] != "limit" || b["ending"].get("limit").is_some())
                && (b["ending"]["kind"] != "refused"
                    || b["ending"]["why"]
                        .as_str()
                        .is_some_and(|why| !why.is_empty())),
            "missing ending"
        ),
        _ => bail!("unknown phase"),
    }
    Ok(())
}

// A landing can free a place even while state's picture is behind, so a
// body that breaks its contract never closes a task. Review evidence belongs
// to a landing by the rules alone. As in v2 check_merge_sha, the all-zero
// head is not a landing, which the body's schema cannot say.
fn landed(b: &Value, about: &About) -> Result<()> {
    ensure!(
        about.head.as_deref().is_some_and(commit),
        "invalid landed head"
    );
    // The mark `followed` has the owner's shape: `previous_main` is optional,
    // and an override or a review is refused.
    let owner = (b["mark"] == "followed").then(|| {
        let mut owner = b.clone();
        owner["mark"] = json!("owner");
        owner
    });
    ensure!(
        crate::schema::accepts("evt.lander.landed.v1", owner.as_ref().unwrap_or(b)),
        "invalid landing"
    );
    // One distinct original receipt for each stage of the path, as in the
    // lander's valid_success. The body's schema cannot say it.
    if let Some(review) = b.get("review") {
        let stages = review["stages"].as_array().context("missing stages")?;
        let (mut names, mut receipts) = (BTreeSet::new(), BTreeSet::new());
        ensure!(
            !stages.is_empty()
                && stages.iter().all(|s| {
                    s["stage"].as_str().is_some_and(|n| names.insert(n))
                        && s["seq"].as_u64().is_some_and(|n| receipts.insert(n))
                }),
            "inconsistent landing review"
        );
    }
    Ok(())
}

/// Whether the sender is this unit, on whatever host.
fn sent_by(m: &Message, unit: &str) -> bool {
    let rest = m.env.sender.strip_prefix(unit);
    rest.is_some_and(|rest| rest.is_empty() || rest.strip_prefix('.').is_some_and(is_host))
}

/// The worker whose own build or test run this event of the builder or the
/// tester is of. None for a gate, a release's tests or a topic's work.
fn result_for_worker(m: &Message) -> Result<Option<Worker>> {
    let (kind, b) = (&m.env.kind, &m.body);
    let unit = kind.split('.').nth(1).unwrap_or_default();
    ensure!(
        sent_by(m, unit) && crate::schema::accepts(&format!("{kind}.v{}", m.env.v), b),
        "invalid result of the {unit}"
    );
    if b["notify_parts"]["kind"] != "worker" {
        return Ok(None);
    }
    let worker: Worker = serde_json::from_value(b["notify_parts"].clone())?;
    let a = m.env.about.as_ref().context("missing about")?;
    ensure!(
        a.repo.as_deref() == Some(worker.task.repo.as_str())
            && is_repo(&worker.task.repo)
            && a.issue == Some(worker.task.issue)
            && worker.task.issue > 0,
        "result for another task"
    );
    Ok(Some(worker))
}

pub(crate) fn fact(m: &Message) -> Result<Fact> {
    let b = &m.body;
    let about = || m.env.about.as_ref().context("missing about");
    let task = |n: Option<u64>| -> Result<Task> {
        Ok(Task {
            repo: about()?
                .repo
                .clone()
                .filter(|r| is_repo(r))
                .context("missing repository")?,
            issue: n.filter(|n| *n > 0).context("missing issue")?,
        })
    };
    let bridge = m.env.sender.strip_prefix("bridge.").is_some_and(is_host);
    match (m.env.kind.as_str(), m.env.v) {
        ("evt.rules.changed", 1) => {
            ensure!(
                crate::schema::accepts("evt.rules.changed.v1", b)
                    && m.env.sender == "rules"
                    && b["revision"].as_u64().is_some_and(|r| r > 0),
                "invalid rules event"
            );
            let keys: Vec<String> = serde_json::from_value(b["keys"].clone())?;
            Ok(Fact::Rules(keys))
        }
        ("evt.lander.status" | "evt.lander.override", 1) => {
            Ok(crate::lander::read(m)?.map_or(Fact::Other, Fact::Lander))
        }
        ("evt.lander.refused", 1) => Ok(Fact::Refusal(crate::refusal::Refusal::read(m)?)),
        ("evt.roles.receipt" | "evt.roles.signoff", 2) => {
            let schema = if m.env.kind == "evt.roles.receipt" {
                "evt.roles.receipt.v2"
            } else {
                "evt.roles.signoff.v2"
            };
            ensure!(
                bridge && crate::schema::accepts(schema, b),
                "invalid bridge review event"
            );
            // A targeted bridge finding can set the cutoff even when
            // its reviewer stamp cannot prove a checkout or a round.
            let finding = m.env.kind == "evt.roles.receipt" && b["verdict"] == "findings";
            if about()?.issue.is_none()
                || b.get("batch").is_some()
                || (!finding && (!b["reviewer"].is_object() || m.env.from_seat().is_none()))
            {
                return Ok(Fact::Other);
            }
            let t = task(about()?.issue)?;
            let proof = crate::proof::Seen::read(m, &t)?;
            Ok(Fact::Receipt(t, Box::new(proof)))
        }
        ("evt.bridge.seat", 1) => {
            ensure!(
                bridge
                    && b["host"].as_str() == m.env.sender.strip_prefix("bridge.")
                    && crate::schema::accepts("evt.bridge.seat.v1", b),
                "invalid seat event"
            );
            if b["seat"]["kind"] != "worker" || b["role"] != "reviewer" {
                if b["state"] == "bound"
                    && let seat @ (Seat::Worker { .. } | Seat::Topic { .. }) =
                        serde_json::from_value(b["seat"].clone())?
                {
                    let t: Task = serde_json::from_value(b["seat"].clone())?;
                    ensure!(
                        b.get("task").is_none_or(|own| *own == json!(t)),
                        "wrong seat task"
                    );
                    return Ok(Fact::Bound(t, seat));
                }
                if b["state"] == "cleared" && b["seat"]["kind"] == "worker" {
                    let w: Worker = serde_json::from_value(b["seat"].clone())?;
                    ensure!(b["task"] == json!(w.task), "wrong seat task");
                    return Ok(Fact::Cleared(w));
                }
                if b["state"] == "limited"
                    && let Ok(w) = serde_json::from_value::<Worker>(b["seat"].clone())
                    && w.role == "impl"
                {
                    ensure!(
                        b.get("task").is_none_or(|t| *t == json!(w.task)),
                        "wrong seat task"
                    );
                    return Ok(Fact::Limited(w));
                }
                return Ok(Fact::Other);
            }
            let w: Worker = serde_json::from_value(b["seat"].clone())?;
            ensure!(
                b.get("task").is_none_or(|t| *t == json!(w.task)),
                "wrong seat task"
            );
            Ok(Fact::Seat(w))
        }
        ("evt.bridge.account", 1) => {
            ensure!(
                bridge && crate::schema::accepts("evt.bridge.account.v1", b),
                "invalid account event"
            );
            let text = |name: &str| b[name].as_str().with_context(|| format!("missing {name}"));
            // A signed-out report can omit the host. Its bridge always names it.
            let host = m.env.sender.strip_prefix("bridge.");
            let login = crate::allowance::Login {
                host: host.context("missing host")?.into(),
                login: text("login")?.into(),
            };
            let account = if b["signed_in"] == true {
                let (runtime, account) = (text("runtime")?, text("account")?);
                Some(crate::allowance::account(runtime, account))
            } else {
                None
            };
            Ok(Fact::Reading(crate::allowance::Reading { login, account }))
        }
        // Only the notes to triage need these two (dispatch/triage.rs, refill.rs).
        ("evt.bridge.note", 1) => {
            ensure!(
                bridge && crate::schema::accepts("evt.bridge.note.v1", b),
                "invalid note event"
            );
            Ok(Fact::Other)
        }
        ("evt.scheduler.tick", 1) => {
            ensure!(
                m.env.sender == "scheduler" && crate::schema::accepts("evt.scheduler.tick.v1", b),
                "invalid tick"
            );
            Ok(Fact::Other)
        }
        // Only the search for more work reads it (dispatch/refill.rs).
        ("evt.roles.refilled", 1) => {
            ensure!(
                bridge && crate::schema::accepts("evt.roles.refilled.v1", b),
                "invalid answer to a refill"
            );
            Ok(Fact::Other)
        }
        ("evt.forge.pr", 1) => Ok(Fact::Pull(crate::pull::Observation::read(m)?)),
        ("evt.roles.ready", 1) => {
            let a = about()?;
            let t = task(a.issue)?;
            ensure!(
                bridge
                    && a.head.as_deref().is_some_and(commit)
                    && a.pr != Some(0)
                    && a.pr != a.issue
                    && b["text"].as_str().is_some_and(|s| !s.is_empty())
                    && b.get("branch")
                        .is_none_or(|v| v.as_str().is_some_and(|s| !s.is_empty()))
                    && b.get("override")
                        .is_none_or(|id| id.as_str().is_some_and(is_id))
                    // The row of `flow` it went by (hgl-ai#6694).
                    && b.get("rule").is_none_or(|row| {
                        crate::schema::accepts_at("evt.roles.ready.v1", "#/properties/rule", row)
                    })
                    // The run that made it (hgl-ai#7206).
                    && b.get("tested").is_none_or(|run| {
                        crate::schema::accepts_at("evt.roles.ready.v1", "#/properties/tested", run)
                    }),
                "invalid Ready"
            );
            if let Some(parts) = &m.env.seat_parts {
                let (repo, issue) = match &parts.seat {
                    Seat::Worker { repo, issue, role }
                        if matches!(
                            (role.as_str(), m.env.role.as_deref()),
                            ("impl", Some("implementor")) | ("pin", Some("pin-updater"))
                        ) =>
                    {
                        (repo, issue)
                    }
                    Seat::Topic { repo, issue, .. }
                        if matches!(
                            m.env.role.as_deref(),
                            Some("designer" | "controller" | "architect" | "triage")
                        ) =>
                    {
                        (repo, issue)
                    }
                    _ => bail!("not a writer"),
                };
                ensure!(
                    repo == &t.repo && *issue == t.issue,
                    "Ready for another task"
                );
            } else {
                ensure!(
                    m.env.role.as_deref() == Some("implementor"),
                    "not an implementor"
                );
            }
            // Validate legacy stamps for v1 compatibility. Never use their families.
            if let Some(old) = b.get("ready_authors") {
                ensure!(
                    serde_json::from_value::<Task>(old["task"].clone())? == t
                        && old["families"].as_array().is_some_and(|a| a
                            .iter()
                            .all(|v| v.as_str().is_some_and(crate::worker::valid_family))),
                    "invalid legacy authors"
                );
            }
            Ok(Fact::Ready(t))
        }
        ("evt.forge.refused", 1) => {
            let a = about()?;
            ensure!(
                m.env.sender == "forge"
                    && a.head.as_deref().is_some_and(commit)
                    && a.pr != Some(0)
                    && crate::schema::accepts("evt.forge.refused.v1", b),
                "invalid refusal of a Ready"
            );
            if let Some(branch) = b.get("expected_branch") {
                ensure!(
                    b["cause"] == "branch"
                        && b["to"] == "worker"
                        && branch.as_str().is_some_and(|s| s != "main"),
                    "invalid expected_branch refusal"
                );
            }
            let text = |k: &str| b[k].as_str().unwrap_or_default().to_owned();
            let refusal = Unserved {
                ready: text("ready"),
                head: a.head.clone().context("missing head")?,
                pr: a.pr,
                cause: text("cause"),
                expected_branch: b["expected_branch"].as_str().map(str::to_owned),
                worker: b["to"] == "worker",
                line: text("line"),
                paths: match b.get("paths") {
                    Some(paths) => serde_json::from_value(paths.clone())?,
                    None => Vec::new(),
                },
            };
            Ok(Fact::Unserved(task(a.issue)?, refusal))
        }
        ("evt.lander.landed", 1) => {
            let about = about()?;
            ensure!(m.env.sender == "lander", "invalid landing sender");
            landed(b, about)?;
            ensure!(
                about.issue != Some(0) && about.pr != Some(0),
                "invalid landing task"
            );
            Ok(Fact::Landed(Landing {
                repo: about
                    .repo
                    .clone()
                    .filter(|r| is_repo(r))
                    .context("missing repository")?,
                issue: about.issue,
                pr: about.pr,
                head: about.head.clone().context("missing landed head")?,
                base: b["merge"]["merge_commit"]
                    .as_str()
                    .context("missing merge commit")?
                    .into(),
            }))
        }
        ("evt.forge.issue", 1) => {
            ensure!(m.env.sender == "forge", "invalid issue sender");
            let t = task(b["number"].as_u64())?;
            match b["kind"].as_str() {
                Some("issue-labelled") => {
                    ensure!(
                        timestamp(&b["created_at"])
                            && timestamp(&b["updated_at"])
                            && b["labels"].is_array(),
                        "invalid labels"
                    );
                    let labels: Vec<String> = serde_json::from_value(b["names"].clone())?;
                    Ok(Fact::Labelled(
                        t,
                        Requirement::parse(&labels).map(|r| r.complexity),
                    ))
                }
                Some("issue-closed") if timestamp(&b["closed_at"]) => Ok(Fact::Closed(t, None)),
                Some("issue-opened") => {
                    if let Some(title) = b.get("title") {
                        ensure!(
                            title
                                .as_str()
                                .is_some_and(|s| (1..=1024).contains(&s.len())),
                            "invalid issue title"
                        );
                    }
                    // The adaptor states a reopened issue the same way.
                    Ok(Fact::Reopened(t))
                }
                Some("issue-edited") if revision(&b["revision"]) => Ok(Fact::Other),
                _ => bail!("invalid issue event"),
            }
        }
        ("evt.bridge.turn", v @ (2 | 3)) => {
            ensure!(bridge, "invalid turn sender");
            turn(b, v)?;
            // The deputy answers the owner. Its turn can name the task that
            // the thread is about, yet is no work on it. One that claims to
            // write goes on, so that the task's writers refuse it.
            if b["role"] == "deputy" && b["can_write"] != true && b["phase"] != "round-end-done" {
                return Ok(Fact::Other);
            }
            match crate::cap::turn_task(b) {
                Ok(task) => {
                    if b["can_write"] == true || b["phase"] == "round-end-done" {
                        if let Some(a) = &m.env.about {
                            ensure!(
                                a.repo.as_ref().is_none_or(|r| r == &task.repo)
                                    && a.issue.is_none_or(|n| n == task.issue),
                                "turn task mismatch"
                            );
                        }
                        if matches!(b["seat"]["kind"].as_str(), Some("worker" | "topic")) {
                            ensure!(
                                b["seat"]["repo"] == task.repo && b["seat"]["issue"] == task.issue,
                                "foreign turn seat"
                            );
                        }
                    }
                    Ok(Fact::Turn(task))
                }
                Err(_) if b["can_write"] != true => Ok(Fact::Other),
                Err(e) => Err(e.into()),
            }
        }
        ("evt.roles.blocked", 1) => {
            ensure!(
                bridge && crate::schema::accepts("evt.roles.blocked.v1", b),
                "invalid blocked event"
            );
            if let Some((task, said)) = Said::read(m, true)? {
                return Ok(Fact::Said(task, Box::new(said)));
            }
            if let Some((task, said)) = crate::proof::Withheld::read(m) {
                return Ok(Fact::Withheld(task, Box::new(said)));
            }
            // A control seat's own words must never be escalated back to it.
            let Some(seat @ Seat::Worker { .. }) = m.env.seat_parts.as_ref().map(|p| &p.seat)
            else {
                return Ok(Fact::Other);
            };
            let w: Worker = serde_json::from_value(json!(seat))?;
            ensure!(task(about()?.issue)? == w.task, "blocked for another task");
            Ok(Fact::Blocked(w))
        }
        // dispatch/main_results.rs takes them. They are of no task.
        _ if main_results::of_main(m) => {
            main_results::check(m)?;
            Ok(Fact::Other)
        }
        ("evt.builder.not_run" | "evt.tester.not_run", 1) => {
            let test = m.env.kind == "evt.tester.not_run";
            let Some(worker) = result_for_worker(m)? else {
                return Ok(Fact::Other);
            };
            let a = about()?;
            let text = |k: &str| b[k].as_str().map(str::to_owned);
            Ok(Fact::NotRun(Box::new(NotRun {
                worker,
                test,
                id: text("id").filter(|id| is_id(id)).context("missing id")?,
                retry_of: text("retry_of"),
                ask: a.ask.clone(),
                head: a.head.clone(),
                cause: text("not_run_cause"),
                ready: !test && b["purpose"] == "ready",
                reason: text("reason").unwrap_or_default(),
            })))
        }
        ("evt.tester.verdict", 1 | 2) => {
            let Some(worker) = result_for_worker(m)? else {
                return Ok(Fact::Other);
            };
            // Only what a worker's Ready rests on.
            if b["purpose"] != "ready" || b["status"] != "pass" {
                return Ok(Fact::Other);
            }
            let head = b["head"].as_str().filter(|h| commit(h));
            let named = about()?.head.as_deref();
            ensure!(
                b["repo"] == worker.task.repo.as_str() && (named.is_none() || named == head),
                "verdict for another change"
            );
            let run = Tested {
                run: b["id"].as_str().context("missing id")?.to_owned(),
                head: head.context("missing head")?.to_owned(),
                seq: m.place.seq,
                origin: None,
            };
            Ok(Fact::Tested(worker.task, Box::new(run)))
        }
        ("evt.roles.done", 2) => {
            ensure!(
                b["text"].as_str().is_some_and(|s| !s.is_empty()),
                "missing text"
            );
            if b.get("for").is_none() && b.get("ask").is_none() {
                return Ok(match Said::read(m, false)? {
                    Some((task, said)) => Fact::Said(task, Box::new(said)),
                    None => Fact::Other,
                });
            }
            let about = about()?;
            let ask = b["ask"]
                .as_str()
                .filter(|id| is_id(id) && about.ask.as_deref() == Some(*id))
                .context("ask mismatch")?;
            let role = match (b["for"].as_str(), m.env.role.as_deref()) {
                (Some("debug"), Some("debugger")) => "debug",
                (Some("tests"), Some("test-writer")) => "test",
                _ => bail!("wrong role for completion"),
            };
            Ok(Fact::Done(task(about.issue)?.worker(role), ask.into()))
        }
        ("evt.roles.asked", 1) => {
            ensure!(
                bridge && crate::schema::accepts("evt.roles.asked.v1", b),
                "invalid ask for a helper"
            );
            let task = task(about()?.issue)?;
            let asker = m.env.from_seat().context("missing asker")?;
            if let Seat::Worker { repo, issue, .. } | Seat::Topic { repo, issue, .. } = &asker {
                ensure!(
                    *repo == task.repo && *issue == task.issue,
                    "ask for another task"
                );
            }
            let work = ["build", "run"]
                .into_iter()
                .find_map(|field| Some((field, b[field].as_str()?.to_owned())));
            Ok(Fact::HelperAsked(Box::new(HelperAsk {
                id: m.env.id.clone(),
                task,
                asker,
                tests: b["ask"] == "tests",
                work: work.context("missing work")?,
            })))
        }
        ("evt.coordinator.decision", 2) if m.env.sender == "coordinator" => {
            ensure!(
                crate::schema::accepts("evt.coordinator.decision.v2", b),
                "invalid decision"
            );
            if crate::wake::wakes_by(&b["rule"]) && b["state"] == "not-acted" {
                Ok(Fact::Wake(task(about()?.issue)?))
            } else if b["rule"] == crate::waiting::due::RULE && b["state"] == "not-acted" {
                Ok(Fact::WaitAgain(task(about()?.issue)?))
            } else if [&crate::again::LAND, &crate::again::RUN]
                .iter()
                .any(|list| b["rule"] == list.rule)
                && b["state"] == "not-acted"
            {
                Ok(Fact::Again(task(about()?.issue)?))
            } else if b["rule"] == crate::again::STEP.rule && b["state"] == "not-acted" {
                Ok(Fact::StepAgain(task(about()?.issue)?))
            } else if b["rule"] == crate::again::BIND.rule && b["state"] == "not-acted" {
                Ok(Fact::BindAgain(task(about()?.issue)?))
            } else if (b["rule"] == crate::question::OVER
                || b["rule"] == crate::waits_for::THREAD_OVER)
                && b["state"] == "not-acted"
            {
                Ok(Fact::Answered(task(about()?.issue)?))
            } else if b["rule"] == crate::question::ASKED && b["state"] == "not-acted" {
                Ok(Fact::Asked(task(about()?.issue)?))
            } else if b["rule"] == crate::allowance::RULE && b["state"] == "not-acted" {
                Ok(Fact::Allowance)
            } else {
                Ok(Fact::Other)
            }
        }
        _ => bail!("unsupported event"),
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct OfferRevision(
    pub hgl_ai_kit::Revision,
    pub u64,
    #[serde(default, skip_serializing_if = "Option::is_none")] pub Option<Origin>,
);

impl OfferRevision {
    /// An old pair has no origin. Zero means no login change at all.
    pub async fn date(
        &mut self,
        hub: &dyn Hub,
        saved: Option<Time>,
        binding: Option<&crate::Binding>,
        changes: &mut Option<crate::allowance::LoginChanges>,
    ) -> Result<()> {
        if self.1 == 0 || self.2.is_some() {
            return Ok(());
        }
        // The offer can be newer than the login it references. A change
        // after the offer, however, must have reused its place.
        if let Some(binding) = binding {
            if changes.is_none() {
                *changes = Some(crate::allowance::admission_state(hub).await?.2);
            }
            if let Some(change) = changes.as_ref().and_then(|m| m.get(&binding.into()))
                && change.seq == self.1
                && let Some(origin) = change.origin
            {
                self.2 = Some(if saved.is_some_and(|at| !origin.can_answer_at(at)) {
                    Origin::GONE
                } else {
                    origin
                });
                return Ok(());
            }
        }
        let state = hub.stream_state("evt.forge.pr").await?;
        self.2 = Some(Origin::legacy(&state, self.1, saved));
        Ok(())
    }

    pub fn matches(self, other: Self) -> bool {
        self.0 == other.0 && At::of(self.1, self.2).is(&At::of(other.1, other.2))
    }
}

#[derive(Debug, Serialize, Deserialize)]
pub(crate) struct Step {
    pub trigger: u64,
    // The EVT that this place is of.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub trigger_in: Option<Origin>,
    // What no other assignment has in its IDs, also one at the same place of
    // another EVT. One that an earlier version saved keeps the IDs that it had.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mark: Option<String>,
    // Latest matching turn end acknowledged while this bind was uncertain.
    pub completed: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub completed_in: Option<Origin>,
    // A reservation still needs its last complete class for capacity
    // planning. An unstarted task cannot use that class after a void.
    #[serde(default)]
    pub incomplete_labels: bool,
    // Original delivery when this step replaces a voided bind.
    pub replay: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delivered_in: Option<Origin>,
    // The task, where another one's event made the room. That event can admit
    // several, each under its own IDs.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scope: Option<String>,
    // An operator's step, which no event gives. Its IDs are its request's.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub asked: Option<AskedBy>,
    // The request of a turn that ran out of allowance, for another account.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resent: Option<Box<Resent>>,
    // Its note waits for the account that it had, and follows it to this one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub moved: Option<Box<Moved>>,
    pub worker: Worker,
    pub class: Complexity,
    pub choice: Result<Recommendation, Refusal>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub offer_revision: Option<OfferRevision>,
}

/// A worker that is bound anew for a note that waits (#7128). The bridge gives the
/// note under the new binding, so none goes out with it.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct Moved {
    pub note: String,
    /// The decision that bound the worker before.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub supersedes: Option<String>,
}

/// The rule of such a bind.
const ACCOUNT_WAIT: &str = "account-wait";

/// What the implementor was asked when its turn ended on a spent allowance
/// (#4135) or failed (#3645), or the send-back of a refused commit (#4243). Its
/// IDs come from that event, so the request goes out once.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct Resent {
    /// The EVT place of the turn's end, or of the commit's refusal.
    pub at: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub at_in: Option<Origin>,
    pub kind: String,
    pub body: Value,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pr: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub head: Option<String>,
    /// The decision that bound the worker before.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub supersedes: Option<String>,
    /// After a failed turn: which try in a row this is.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub again: Option<usize>,
    /// That turn ended `busy` (#5040).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub busy: bool,
    /// The send-back of a refused commit, and no repeat of a request.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub refused: bool,
}

/// Length of what a note says of a failed turn before its request, in bytes.
const FAILURE_LEAD: &str = "retry_failure_lead_bytes";
/// Byte offset of the failed build or test that the text of a repeated note ends with.
pub(crate) const FAILURE_LOG_OFFSET: &str = "retry_failure_log_offset";

/// Begin the text of this note with `lead`, in place of one that it has.
pub(crate) fn lead_with(body: &mut Value, lead: Option<&str>) {
    let size = |v: &Value| v.as_u64().and_then(|n| usize::try_from(n).ok());
    let Some(text) = body["text"].as_str() else {
        return;
    };
    let old = size(&body[FAILURE_LEAD]).unwrap_or(0);
    let lead = lead.unwrap_or_default();
    let text = format!("{lead}{}", text.get(old..).unwrap_or(text));
    if let Some(log) = size(&body[FAILURE_LOG_OFFSET]) {
        body[FAILURE_LOG_OFFSET] = json!(log.saturating_sub(old) + lead.len());
    }
    body["text"] = json!(text);
    if !lead.is_empty() {
        body[FAILURE_LEAD] = json!(lead.len());
    } else if let Some(body) = body.as_object_mut() {
        body.remove(FAILURE_LEAD);
    }
}

/// The rule of what follows a refused commit.
pub(crate) const COMMIT_REFUSED: &str = "commit-refused";

impl Resent {
    pub fn place(&self) -> At {
        At::of(self.at, self.at_in)
    }

    pub fn rule(&self) -> &'static str {
        match self.again {
            _ if self.refused => COMMIT_REFUSED,
            Some(_) => "failed-turn-again",
            None => "allowance-spent",
        }
    }

    fn key_with(&self, task: &Task, mark: Option<&str>) -> String {
        let cause = match self.again {
            _ if self.refused => "refused",
            Some(_) => "failed",
            None => "quota",
        };
        // A saved request without a stream mark keeps both old IDs.
        let mark = mark.map(|m| format!("-{m}")).unwrap_or_default();
        format!("{cause}-{}{mark}-{}", self.at, crate::review::scope(task))
    }

    fn key(&self, task: &Task) -> String {
        self.key_with(task, self.place().mark().as_deref())
    }

    /// An unmarked decision may have finished a saved request from a lost EVT.
    /// It must follow this event, and its note cannot have started this turn.
    pub async fn decided(&self, hub: &dyn Hub, task: &Task, taken: &[String]) -> Result<bool> {
        if self.place().mark().is_some() && hub.fetch(&self.id(task)).await?.is_some() {
            return Ok(true);
        }
        let key = self.key_with(task, None);
        let Some(route) = hub.fetch(&format!("route-{key}")).await? else {
            return Ok(false);
        };
        let Some(origin) = self.at_in else {
            return Ok(false);
        };
        let body = &route.body;
        if route.env.sender != hub.identity()
            || route.env.kind != "evt.coordinator.decision"
            || route.env.v != 2
            || !route
                .env
                .about
                .as_ref()
                .is_some_and(|a| a.repo.as_ref() == Some(&task.repo) && a.issue == Some(task.issue))
            || body["rule"] != self.rule()
            || body["state"] != "applied"
            || route.place.seq <= self.at
            || !origin.same_evt(&Origin::read(hub, &route).await?)
        {
            return Ok(false);
        }
        let id = format!("assign-{key}");
        if taken.contains(&id) {
            return Ok(false);
        }
        // A rebind names the event that made room, and sends its note later.
        if !body["binding"].is_object() && (body["trigger"] != self.at || body["note"]["id"] != id)
        {
            return Ok(false);
        }
        // Even a decision published late in this EVT can name an older note.
        if let Some(note) = hub.fetch(&id).await? {
            return Ok(note.env.sender == hub.identity()
                && note.env.recipient() == Some(task.worker("impl").seat())
                && note.env.about.as_ref().and_then(|a| a.step.as_ref()) == Some(&route.env.id)
                && note
                    .accepted_at()
                    .is_some_and(|at| origin.can_answer_at(at)));
        }
        // NOTES may have expired while the decision is still retained.
        Ok(true)
    }

    pub fn id(&self, task: &Task) -> String {
        format!("route-{}", self.key(task))
    }

    pub fn note(&self, task: &Task) -> Draft {
        Draft::new(self.kind.as_str(), self.body.clone())
            .id(format!("assign-{}", self.key(task)))
            .about(About {
                step: Some(self.id(task)),
                repo: Some(task.repo.clone()),
                issue: Some(task.issue),
                pr: self.pr,
                head: self.head.clone(),
                ..About::default()
            })
    }
}

/// The request of an operator's step, `override step TASK assign` or `review`,
/// or of the controller's one more turn (#3683).
#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct AskedBy {
    pub request: String,
    /// The asker's reason, masked and cut.
    pub reason: String,
    /// The control seat that asked by `req.coordinator.again`. None is the
    /// operator.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub seat: Option<Seat>,
    /// The decision that bound the worker before, or the escalation that the
    /// controller answers.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub supersedes: Option<String>,
    /// The conflict that an `assign` sends back to the worker. Saved with the
    /// step, so that a note which may be out never changes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub conflict: Option<Box<crate::refusal::Conflicted>>,
    /// What the note says first of the worker's failed turn. Saved with the step
    /// as well.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub failed: Option<String>,
    /// `--over`: the bridge of the worker's host does not answer, so the bind
    /// is written over the turn, or the owed round end, that is shown there.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub over: bool,
    /// A note that waits for the worker as it is bound anew. It follows the worker,
    /// so the step sends none of its own.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub keeps: Option<String>,
    /// Nobody asked: what the worker waited for is over, and `reason` says how.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub wait: bool,
}

impl AskedBy {
    /// Its part of the step's IDs. A request's own ID can be as long as one
    /// may be.
    pub fn key(&self) -> String {
        use sha2::{Digest, Sha256};
        let digest = format!("{:x}", Sha256::digest(&self.request));
        let by = match self.seat {
            Some(_) => "asked",
            None if self.wait => "wait",
            None => "override",
        };
        format!("{by}-{}", &digest[..32])
    }

    pub fn who(&self) -> &'static str {
        match self.seat {
            Some(_) => "the controller",
            None if self.wait => "what it waited for is over",
            None => "the operator",
        }
    }

    /// Mark a decision as this request's.
    pub fn mark(&self, body: &mut Value) {
        match &self.seat {
            Some(seat) => {
                body["rule"] = json!("asked");
                body["asked"] = json!({"request":self.request,"seat":seat});
            }
            None if self.wait => body["rule"] = json!(crate::waits_for::OVER),
            None => {
                body["rule"] = json!("override");
                body["override"] = json!({"request":self.request});
                if self.over {
                    body["override"]["over"] = json!(true);
                }
            }
        }
        if let Some(old) = &self.supersedes {
            body["supersedes"] = json!(old);
        }
    }

    /// An assignment, or a send-back where the change conflicts with `main`:
    /// the role merges the named `main` for a send-back alone.
    pub fn note(&self, task: &Task, class: Option<Complexity>) -> Draft {
        let id = format!("route-{}", self.key());
        let conflict = self.conflict.as_deref();
        let (kind, mut body) = match conflict {
            Some(c) => {
                let text = format!(
                    "[coord] Sendback {}#{} at {}, by the operator's word: {}\n\n\
                     This head has a merge conflict with {}.",
                    task.repo, c.pr, c.head, self.reason, c.base
                );
                let body = json!({"text":text,"conflict":{"base":c.base}});
                ("note.sendback", body)
            }
            None if self.wait => {
                let text = format!(
                    "[coord] Assign {}#{}. What it waited for is over: {}",
                    task.repo, task.issue, self.reason
                );
                ("note.assign", json!({"text":text}))
            }
            None => {
                let text = format!(
                    "[coord] Assign {}#{}, by {}'s word: {}",
                    task.repo,
                    task.issue,
                    self.who(),
                    self.reason
                );
                ("note.assign", json!({"text":text}))
            }
        };
        if let Some(class) = class {
            body["class"] = json!(class);
        }
        lead_with(&mut body, self.failed.as_deref());
        Draft::new(kind, body)
            .id(format!("assign-{}", self.key()))
            .about(About {
                step: Some(id),
                repo: Some(task.repo.clone()),
                issue: Some(task.issue),
                pr: conflict.map(|c| c.pr),
                head: conflict.map(|c| c.head.clone()),
                ..About::default()
            })
    }
}

impl Step {
    /// A bind of the task's worker to another account, for the event at this place.
    /// The caller adds what it is for.
    pub fn rebind(at: At, worker: Worker, class: Complexity, pick: Recommendation) -> Self {
        Self {
            trigger: at.seq,
            trigger_in: at.origin,
            mark: None,
            completed: None,
            completed_in: None,
            incomplete_labels: false,
            replay: None,
            delivered_in: None,
            scope: None,
            asked: None,
            resent: None,
            moved: None,
            worker,
            class,
            choice: Ok(pick),
            offer_revision: None,
        }
    }

    /// The place of the event that it is made for.
    pub fn at(&self) -> At {
        At {
            seq: self.trigger,
            origin: self.trigger_in,
        }
    }

    /// The place of the event whose delivery finishes it.
    pub fn delivery(&self) -> At {
        match self.replay {
            Some(seq) => At {
                seq,
                origin: self.delivered_in,
            },
            None => self.at(),
        }
    }

    pub fn completed(&self) -> Option<At> {
        self.completed.map(|seq| At {
            seq,
            origin: self.completed_in,
        })
    }

    /// Keep this end of a turn, if it is the newest.
    pub fn complete(&mut self, at: At) {
        let newest = self.completed().map_or(at, |old| old.or_newer(at));
        (self.completed, self.completed_in) = (Some(newest.seq), newest.origin);
    }

    /// Find the EVT of each place that an earlier version saved without it, as
    /// far as can be told. An operator's step has no place.
    pub async fn date(
        &mut self,
        hub: &dyn Hub,
        saved: Option<Time>,
        changes: &mut Option<crate::allowance::LoginChanges>,
    ) -> Result<()> {
        if let Some(revision) = &mut self.offer_revision {
            let binding = self.choice.as_ref().ok().map(|pick| &pick.binding);
            revision.date(hub, saved, binding, changes).await?;
        }
        if self.trigger > 0 && self.trigger_in.is_none() {
            self.trigger_in = Origin::left(hub, self.trigger, saved).await?;
        }
        if let Some(at) = self.replay.filter(|_| self.delivered_in.is_none()) {
            self.delivered_in = Origin::left(hub, at, saved).await?;
        }
        if let Some(at) = self.completed.filter(|_| self.completed_in.is_none()) {
            self.completed_in = Origin::left(hub, at, saved).await?;
        }
        Ok(())
    }

    /// The mark of a new step for the event at this place. An offer of room is
    /// looked up by its ID when its event comes again, so its mark is the EVT's.
    pub fn new_mark(at: At, offer: bool) -> Option<String> {
        if offer { at.mark() } else { Some(unique()) }
    }

    fn key_of(trigger: u64, mark: Option<&str>, scope: Option<&str>) -> String {
        let mut key = trigger.to_string();
        for part in [mark, scope].into_iter().flatten() {
            key = format!("{key}-{part}");
        }
        key
    }

    /// The ID that the decision on an offer of room by this event has, and the
    /// one that an earlier version gave it.
    pub fn offer_ids(at: At, task: &Task) -> [String; 2] {
        let scope = crate::review::scope(task);
        let mark = Self::new_mark(at, true);
        let own = Self::key_of(at.seq, mark.as_deref(), Some(&scope));
        let before = Self::key_of(at.seq, None, Some(&scope));
        [format!("route-{own}"), format!("route-{before}")]
    }

    fn key(&self) -> String {
        if let Some(asked) = &self.asked {
            return asked.key();
        }
        if let Some(resent) = &self.resent {
            return resent.key(&self.worker.task);
        }
        Self::key_of(self.trigger, self.mark.as_deref(), self.scope.as_deref())
    }

    pub fn id(&self) -> String {
        format!("route-{}", self.key())
    }

    /// The note that waits for the worker and follows it to this binding. The step
    /// then has none of its own.
    pub fn keeps(&self) -> Option<&str> {
        let asked = self.asked.as_ref().and_then(|a| a.keeps.as_deref());
        asked.or(self.moved.as_deref().map(|m| m.note.as_str()))
    }

    /// Whether it is for a task that has its worker, by no event of its own that
    /// could make it anew.
    pub fn in_place(&self) -> bool {
        self.resent.is_some() || self.moved.is_some()
    }

    fn about(&self) -> About {
        About {
            repo: Some(self.worker.task.repo.clone()),
            issue: Some(self.worker.task.issue),
            ..About::default()
        }
    }
    pub fn request(&self) -> Bind<'_> {
        Bind {
            id: self.id(),
            trigger: self.trigger,
            trigger_in: self.trigger_in,
            worker: &self.worker,
            binding: &self.choice.as_ref().unwrap().binding,
            life: None,
            over: self.asked.as_ref().is_some_and(|a| a.over),
        }
    }
    pub fn decision_event(&self) -> Draft {
        let mut event = json!({"trigger":self.trigger,"rule":"queue-assign","state":"applied","to":null,"candidates":[]});
        match &self.choice {
            Ok(pick) => {
                event["action"] = json!("assign");
                event["binding"] = self.request().parts();
                event["reason"] = json!(pick.reason);
            }
            Err(why) => {
                event["action"] = json!("park");
                event["reason"] = json!(why.why);
                if why.word() == Some(crate::For::Pause) {
                    event["for"] = json!("hold");
                    event["paused"] = json!(true);
                } else if let Some(word) = why.word() {
                    event["for"] = json!(word);
                }
            }
        }
        if let Some(asked) = &self.asked {
            asked.mark(&mut event);
        }
        if let Some(resent) = &self.resent {
            event["rule"] = json!(resent.rule());
            if let Some(old) = &resent.supersedes {
                event["supersedes"] = json!(old);
            }
        }
        if let Some(moved) = &self.moved {
            event["rule"] = json!(ACCOUNT_WAIT);
            if let Some(old) = &moved.supersedes {
                event["supersedes"] = json!(old);
            }
        }
        Draft::new("evt.coordinator.decision", event)
            .v(2)
            .id(self.id())
            .about(self.about())
    }
    pub fn note(&self) -> Draft {
        if let Some(asked) = &self.asked {
            return asked.note(&self.worker.task, Some(self.class));
        }
        if let Some(resent) = &self.resent {
            return resent.note(&self.worker.task);
        }
        let about = About {
            step: Some(self.id()),
            ..self.about()
        };
        let t = &self.worker.task;
        let text = format!("[coord] Assign {}#{}", t.repo, t.issue);
        Draft::new("note.assign", json!({"text":text,"class":self.class}))
            .id(format!("assign-{}", self.key()))
            .about(about)
    }
}

pub(crate) struct Bind<'a> {
    pub id: String,
    pub trigger: u64,
    /// The EVT that `trigger` is of, if that is known.
    pub trigger_in: Option<Origin>,
    pub worker: &'a Worker,
    pub binding: &'a crate::Binding,
    /// The EVT place of the event that opened the task's issue again. None in
    /// the first life. With one, a cleared worker can be bound.
    pub life: Option<u64>,
    /// Write over what a host that does not answer left open.
    pub over: bool,
}

impl Bind<'_> {
    /// Rules refusals from the bridge's bind check can outlive a fenced number.
    pub fn choice_refused(&self, reason: &str) -> bool {
        let (Some(account), Some(model)) = (&self.binding.account, &self.binding.model) else {
            return false;
        };
        let role = json!(self.worker.role);
        let effort = self
            .binding
            .effort
            .as_ref()
            .map_or_else(String::new, |effort| format!(" at effort {effort}"));
        reason == format!("the mix gives {role} no {model}{effort} on {account}")
            || reason == format!("account {account} is not on {}", self.binding.host)
            || reason == format!("model {model} has no family")
    }

    pub fn of_life(self, life: Option<u64>) -> Self {
        Self { life, ..self }
    }
    pub fn parts(&self) -> Value {
        let mut body = json!(self.binding);
        body["worker"] = self.worker.parts();
        body
    }
    pub fn bind(&self) -> Draft {
        let mut body = self.parts();
        body["step"] = json!(self.id);
        if let Some(life) = self.life {
            body["again"] = json!(true);
            body["life"] = json!(life);
        }
        if self.over {
            body["over"] = json!(true);
        }
        let request = Draft::new("req.bridge.bind", body)
            .id(new_id())
            .about(About {
                step: Some(self.id.clone()),
                repo: Some(self.worker.task.repo.clone()),
                issue: Some(self.worker.task.issue),
                ..Default::default()
            });
        if self.worker.role == "impl" {
            request
        } else {
            request.host(&self.binding.host)
        }
    }
    pub fn void(&self) -> Draft {
        let mut request = self.bind();
        let body = request.body.as_object_mut().expect("binding object");
        body.remove("account");
        body.remove("model");
        body.remove("effort");
        body.remove("again");
        body.remove("life");
        body.remove("over");
        body.insert("void".into(), json!(true));
        request
    }
    /// The same, asked of the bridge of another host: the worker's document is
    /// one for all, and any bridge can make a number void that is not written.
    pub fn void_at(&self, host: &str) -> Draft {
        let mut request = self.void();
        request.body["host"] = json!(host);
        request.host(host)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use hgl_ai_kit::Place;

    /// This good Ready is taken, and is refused with any of these values of the field.
    /// Gives the good one back.
    fn ready_refuses(good: &str, field: &str, bad: &[Value]) -> Value {
        let good: Value = serde_json::from_str(good).unwrap();
        assert!(matches!(ready_fact(&good), Ok(Fact::Ready(_))));
        for value in bad {
            let mut event = good.clone();
            event["body"][field] = value.clone();
            assert!(ready_fact(&event).is_err(), "accepted {field} {value}");
        }
        good
    }

    fn ready_fact(event: &Value) -> Result<Fact> {
        let bytes = serde_json::to_vec(event).unwrap();
        let message = Message::decode(&bytes, Place::new("EVT", 1)).unwrap();
        fact(&message)
    }

    #[test]
    fn ready_rule_is_checked_against_the_contract() {
        let good = include_str!(
            "../../../contracts/roles/evt.roles.ready.v1.examples/ok/rule-no-tests.json"
        );
        let bad = [
            json!({"id":"bad id","rev":812,"needs":[]}),
            json!({"id":"compiler","rev":812,"needs":[false]}),
            json!({"id":"compiler","rev":812,"needs":["tested-alone","Bad"]}),
        ];
        let mut event = ready_refuses(good, "rule", &bad);
        event["body"]["rule"]["rev"] = json!(0);
        event["body"]["rule"]["needs"] = json!(["future-proof"]);
        assert!(matches!(ready_fact(&event), Ok(Fact::Ready(_))));
        event["body"].as_object_mut().unwrap().remove("rule");
        assert!(matches!(ready_fact(&event), Ok(Fact::Ready(_))));
    }

    #[test]
    fn a_ready_with_a_malformed_tested_is_refused() {
        let good = include_str!(
            "../../../contracts/roles/evt.roles.ready.v1.examples/ok/names-its-run.json"
        );
        let (run, build) = ("20261219-085500-cd0012", "20261219-085000-4c2a19");
        let bad = [
            json!(null),
            json!(run),
            json!({"run":run}),
            json!({"build":build}),
            json!({"run":run,"build":null}),
            json!({"run":"run-1","build":build}),
        ];
        ready_refuses(good, "tested", &bad);
    }

    fn assigned(at: At, mark: Option<String>) -> Step {
        let worker = json!({"kind":"worker","role":"impl","repo":"demo","issue":12});
        let binding = json!({"number":1,"host":"host-a"});
        let step = json!({"trigger":at.seq,"trigger_in":at.origin,"mark":mark,"completed":null,
            "replay":null,"worker":worker,"class":"complex",
            "choice":{"Ok":{"binding":binding,"reason":"first"}}});
        serde_json::from_value(step).unwrap()
    }

    /// What a restart has of it.
    fn saved(step: &Step) -> Step {
        serde_json::from_value(json!(step)).unwrap()
    }

    #[tokio::test]
    async fn a_legacy_pending_offer_keeps_the_login_change_of_its_evt() {
        use hgl_ai_kit::{Revision, hub::memory::MemoryHub};
        let (bus, _) = MemoryHub::scripted();
        let hub = bus.connect("coordinator");
        let origin = Origin::today(&hub).await.unwrap();
        let mut step = assigned(At::of(1, Some(origin)), None);
        step.choice.as_mut().unwrap().binding.account = Some("claude-a".into());
        step.offer_revision = Some(serde_json::from_value(json!([7, 1])).unwrap());
        let when = origin.created();
        let key = crate::allowance::WAITS;
        let login = |at| {
            json!({"waits":[],"logins":[{
                "host":"host-a","login":"claude-a","at":1,"signed_in":true,"origin":at
            }]})
        };
        let rev = hub.doc_create(key, login(origin)).await.unwrap();
        for remade in [false, true] {
            if remade {
                bus.remake_stream("EVT");
            }
            bus.inject("evt.bridge.account", vec![]);
            let current = Origin::today(&hub).await.unwrap();
            if remade {
                // A newer pool row can still name the old login.
                let mut later = saved(&step);
                later
                    .date(&hub, current.created(), &mut None)
                    .await
                    .unwrap();
                let revision = later.offer_revision.unwrap();
                assert!(revision.matches(OfferRevision(Revision(7), 1, Some(origin))));
                assert!(!revision.matches(OfferRevision(Revision(7), 1, Some(current))));
                // Now the login really did change at the reused place.
                hub.doc_update(key, login(current), rev).await.unwrap();
            }
            let mut pending = saved(&step);
            pending.date(&hub, when, &mut None).await.unwrap();
            let revision = saved(&pending).offer_revision.unwrap();
            assert!(revision.2.is_some());
            assert_eq!(
                revision.matches(OfferRevision(Revision(7), 1, Some(current))),
                !remade
            );
            assert!(!revision.matches(OfferRevision(Revision(8), 1, Some(current))));
        }
    }

    #[test]
    fn only_v3_checks_the_summary_truncated_flag() {
        let mut example: Value = serde_json::from_str(include_str!(
            "../../../contracts/bridge/evt.bridge.turn.v3.examples/ok/ended-with-cut-summary.json"
        ))
        .unwrap();
        let body = &mut example["body"];
        turn(body, 3).unwrap();
        body["summary_truncated"] = json!("true");
        assert!(turn(body, 3).is_err());
        turn(body, 2).unwrap();
    }

    #[test]
    fn v3_requires_a_positive_count_when_a_shared_message_is_referenced() {
        let example: Value = serde_json::from_str(include_str!(
            "../../../contracts/bridge/evt.bridge.turn.v3.examples/ok/ended-with-shared-message.json"
        ))
        .unwrap();
        let mut body = example["body"].clone();
        body.as_object_mut().unwrap().remove("last_message_parts");
        turn(&body, 3).unwrap();
        body["last_message_parts"] = json!(1);
        turn(&body, 3).unwrap();
        for invalid in [json!(0), json!(-1), json!(1.5), json!("1"), Value::Null] {
            body["last_message_parts"] = invalid;
            assert!(turn(&body, 3).is_err());
            turn(&body, 2).unwrap();
        }
    }

    #[test]
    fn a_refused_ready_is_an_implementors_and_names_its_pushed_head() {
        macro_rules! example {
            ($path:literal) => {{
                let text = include_str!(concat!("../../../contracts/bridge/", $path));
                serde_json::from_str::<Value>(text).unwrap()["body"].clone()
            }};
        }
        let sent = example!("evt.bridge.turn.v3.examples/ok/failed-ready-refused.json");
        let kept = example!("evt.bridge.turn.v3.examples/ok/failed-kept-ready-refused.json");
        for good in [&sent, &kept] {
            turn(good, 3).unwrap();
            for (place, value) in [
                ("/role", json!("reviewer")),
                ("/ready_refused/head", json!("ab".repeat(20))),
            ] {
                let mut bad = good.clone();
                *bad.pointer_mut(place).unwrap() = value;
                assert!(turn(&bad, 3).is_err(), "{place}");
            }
        }
        let mut start = sent.clone();
        start["ready_refused"]["head"] = start["start_head"].clone();
        assert!(turn(&start, 3).is_err());
        let mut writer = kept.clone();
        writer["can_write"] = json!(true);
        assert!(turn(&writer, 3).is_err());

        let mut old = example!("evt.bridge.turn.v2.examples/ok/failed.json");
        old["ready_refused"] = json!({"head": "x"});
        turn(&old, 2).unwrap();
    }

    #[test]
    fn expected_branch_refusal_checks_cause_recipient_and_main() {
        let decode = |v: &Value| {
            Message::decode(
                &serde_json::to_vec(v).unwrap(),
                hgl_ai_kit::Place::new("EVT", 1),
            )
            .unwrap()
        };
        let good: Value = serde_json::from_str(include_str!(
            "../../../contracts/forge/evt.forge.refused.v1.examples/ok/wrong-branch-for-the-service-to-mend.json"
        ))
        .unwrap();
        match fact(&decode(&good)).unwrap() {
            Fact::Unserved(_, u) => {
                assert_eq!(u.cause, "branch");
                assert!(u.worker);
                assert_eq!(u.expected_branch.as_deref(), Some("v3/q12-task"));
            }
            _ => panic!("expected Unserved"),
        }

        let reader_bad: Value = serde_json::from_str(include_str!(
            "../../../contracts/forge/evt.forge.refused.v1.examples/reader-bad/expected-branch-for-main.json"
        ))
        .unwrap();
        assert!(fact(&decode(&reader_bad)).is_err());

        for (field, value) in [
            ("expected_branch", json!("main")),
            ("to", json!("operator")),
            ("cause", json!("outside")),
        ] {
            let mut bad = good.clone();
            bad["body"][field] = value;
            assert!(fact(&decode(&bad)).is_err(), "{field}");
        }

        let mut plain_branch = good;
        plain_branch["body"]
            .as_object_mut()
            .unwrap()
            .remove("expected_branch");
        plain_branch["body"]["to"] = json!("operator");
        match fact(&decode(&plain_branch)).unwrap() {
            Fact::Unserved(_, u) => {
                assert_eq!(u.cause, "branch");
                assert!(!u.worker);
                assert_eq!(u.expected_branch, None);
            }
            _ => panic!("expected Unserved"),
        }
    }

    #[test]
    fn mend_turn_enforces_reader_checks_in_v3_only() {
        macro_rules! example {
            ($path:literal) => {{
                let text = include_str!(concat!("../../../contracts/bridge/", $path));
                serde_json::from_str::<Value>(text).unwrap()["body"].clone()
            }};
        }
        let failed = example!("evt.bridge.turn.v3.examples/ok/failed-mend.json");
        let uncertain = example!("evt.bridge.turn.v3.examples/ok/failed-mend-uncertain-push.json");
        turn(&failed, 3).unwrap();
        turn(&uncertain, 3).unwrap();

        let mut started = failed.clone();
        started["phase"] = json!("started");
        for key in [
            "ended_at",
            "outcome",
            "ending",
            "end_head",
            "forge_has",
            "error",
            "ready_refused",
        ] {
            started.as_object_mut().unwrap().remove(key);
        }
        turn(&started, 3).unwrap();

        for outcome in ["clean", "prep-failed", "busy"] {
            let mut ended = started.clone();
            ended["phase"] = json!("ended");
            ended["ended_at"] = json!("20261219T091100Z");
            ended["duration_ms"] = json!(60000);
            ended["outcome"] = json!(outcome);
            turn(&ended, 3).unwrap();
        }

        for (label, edit) in [
            (
                "empty-mend",
                (|b: &mut Value| b["mend"] = json!("")) as fn(&mut Value),
            ),
            ("bad-mend-id", |b| b["mend"] = json!("has space")),
            ("non-empty-notes", |b| b["notes"] = json!([{"id":"n-1"}])),
            ("can-write", |b| b["can_write"] = json!(true)),
            ("non-null-family", |b| b["family"] = json!("claude")),
            ("wrong-role", |b| b["role"] = json!("reviewer")),
            ("wrong-seat-role", |b| b["seat"]["role"] = json!("review")),
            ("wrong-seat-kind", |b| {
                b["seat"] = json!({"kind":"topic","name":"controller","repo":"demo","issue":12});
            }),
            ("with-note", |b| {
                b["note"] = json!({"seq":1,"kind":"assign","from":"coordinator"})
            }),
            ("with-trigger", |b| {
                b["trigger"] = json!([{
                    "seq":1,"delivery":1,"kind":"assign","from":"coordinator",
                    "to":"worker","at":"20261219T090000Z","preview":"x"
                }]);
            }),
            ("with-override", |b| b["override"] = json!("ovr-1")),
            ("with-from-turn", |b| b["from_turn"] = json!("turn-0")),
            ("with-runtime", |b| b["runtime"] = json!("claude")),
            ("with-model", |b| b["model"] = json!("claude-opus-5-5")),
            ("with-forge-has-false", |b| b["forge_has"] = json!(false)),
            ("with-owed-host", |b| b["owed_host"] = json!("host-a")),
        ] {
            let mut bad = started.clone();
            edit(&mut bad);
            assert!(turn(&bad, 3).is_err(), "{label}");
        }

        let mut done = example!("evt.bridge.turn.v3.examples/ok/round-end-done.json");
        done["mend"] = json!("refused-8865-7c1e");
        assert!(turn(&done, 3).is_err());

        let mut old = example!("evt.bridge.turn.v2.examples/ok/failed.json");
        old["mend"] = json!("refused-8865-7c1e");
        turn(&old, 2).unwrap();
    }

    #[test]
    fn retries_keep_both_ids_across_restart_and_distinguish_evts() {
        for (cause, again, refused) in [
            ("failed", Some(1), false),
            ("quota", None, false),
            ("refused", None, true),
        ] {
            let retry = |origin| {
                let mut step = assigned(At::of(60, origin), None);
                let request = json!({"at":60,"kind":"note.assign","body":{},
                    "again":again,"refused":refused});
                let mut request: Resent = serde_json::from_value(request).unwrap();
                request.at_in = origin;
                step.resent = Some(Box::new(request));
                step
            };
            let old = retry(None);
            let scope = crate::review::scope(&old.worker.task);
            assert_eq!(saved(&old).id(), format!("route-{cause}-60-{scope}"));
            assert_eq!(
                saved(&old).note().id,
                Some(format!("assign-{cause}-60-{scope}"))
            );
            let [a, b] = [0, 1].map(|ns| {
                retry(Some(Origin::of(
                    Time::UNIX_EPOCH + chrono::Duration::nanoseconds(ns),
                )))
            });
            assert_ne!(a.id(), b.id());
            assert_ne!(a.note().id, b.note().id);
            for step in [a, b] {
                let restored = saved(&step);
                assert_eq!(restored.id(), step.id());
                assert_eq!(restored.note().id, step.note().id);
                assert_eq!(restored.note().about.unwrap().step, Some(step.id()));
            }
        }
    }

    #[test]
    fn two_assignments_of_one_task_at_one_place_keep_ids_of_their_own() {
        let evt = |s: i64| Origin::of(Time::UNIX_EPOCH + chrono::Duration::seconds(s));
        let steps = [0, 100].map(|s| {
            let at = At::of(20, Some(evt(s)));
            assigned(at, Step::new_mark(at, false))
        });
        let [first, second] = steps.each_ref().map(Step::note);
        assert_eq!(first.body, second.body);
        assert_ne!(first.id, second.id);
        assert_ne!(steps[0].id(), steps[1].id());
        // Each replay of either finds what it sent.
        for (step, note) in steps.iter().zip([first, second]) {
            let again = saved(step);
            assert_eq!((again.id(), again.note().id), (step.id(), note.id));
            assert_eq!(again.note().body, note.body);
        }
        let old = assigned(At::of(20, None), None);
        assert_eq!(saved(&old).id(), "route-20");
        assert_eq!(saved(&old).note().id.as_deref(), Some("assign-20"));
    }
}
