//! What a pull request cost (`doc.usage.cost.v1`), folded per pull request from
//! `evt.bridge.turn` (v2 and v3), `evt.roles.run.v2`, `evt.roles.receipt.v2`,
//! `evt.roles.escaped.v1`, `evt.lander.landed.v1`, and `evt.forge.pr.v1`
//! (hgl-ai#2398, hgl-ai#2449, hgl-ai#5369).
//!
//! Three private document kinds keep the fold idempotent across restarts, redeliveries and
//! out-of-order events:
//! - `doc.usage.cost-pr.<repo>.<pr>`: PR-level state (linked task issues, direct turns,
//!   review receipts, escaped defects, landing metadata, and folded place).
//! - `doc.usage.cost-task.<repo>.<issue>`: per-task turns and their runs, plus the PRs
//!   linked to that task.
//! - `doc.usage.cost-head.<repo>.<sha>`: commit index mapping branch heads to PRs/tasks,
//!   merge commits to PRs, and head-only `evt.roles.escaped` events awaiting their PR.

use std::collections::{BTreeMap, BTreeSet};

use anyhow::{Context, Result};
use hgl_ai_kit::clock::utc_stamp;
use hgl_ai_kit::hub::{is_head, is_repo};
use hgl_ai_kit::{About, Doc, Hub, HubError, Message, Seat, key_token};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use crate::run::{ProviderTurnUsage, RunSeat};
use crate::schema;
use crate::seat::{TURN, short_model};
use crate::task::{Earlier, RUN, Task, Tokens, bridge_host};

pub const RECEIPT: &str = "evt.roles.receipt";
pub const ESCAPED: &str = "evt.roles.escaped";
pub const LANDED: &str = "evt.lander.landed";
pub const PR: &str = "evt.forge.pr";

/// Present once the events from before the first start with this fold are counted.
const HISTORY: &str = "doc.usage.cost-history";

/// Roles admitted by `doc.usage.cost.v1`'s `turns[].role` enum.
const COST_ROLES: [&str; 10] = [
    "controller",
    "architect",
    "triage",
    "implementor",
    "reviewer",
    "debugger",
    "test-writer",
    "pin-updater",
    "screen",
    "deputy",
];

/// Public document key `doc.usage.cost.<repo>.<pr>`.
pub fn cost_doc_name(repo: &str, pr: u64) -> Result<String> {
    let repo = key_token(repo).map_err(anyhow::Error::msg)?;
    Ok(format!("doc.usage.cost.{repo}.{pr}"))
}

fn pr_state_name(repo: &str, pr: u64) -> Result<String> {
    let repo = key_token(repo).map_err(anyhow::Error::msg)?;
    Ok(format!("doc.usage.cost-pr.{repo}.{pr}"))
}

fn task_state_name(repo: &str, issue: u64) -> Result<String> {
    let repo = key_token(repo).map_err(anyhow::Error::msg)?;
    Ok(format!("doc.usage.cost-task.{repo}.{issue}"))
}

fn head_state_name(repo: &str, sha: &str) -> Result<String> {
    let repo = key_token(repo).map_err(anyhow::Error::msg)?;
    Ok(format!("doc.usage.cost-head.{repo}.{sha}"))
}

/// The event with the highest place that was folded.
#[derive(Debug, Clone, Default, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
struct Folded {
    place: u64,
    id: String,
}

/// One turn's end metadata from `evt.bridge.turn` (`ended` or `failed`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct TurnEnd {
    /// Earliest EVT place wins if two ends arrive for one turn id.
    place: u64,
    seat: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    role: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    runtime: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    family: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    model: Option<String>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    not_started: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    started_at: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    ended_at: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    duration_ms: Option<u64>,
    outcome: String,
}

/// One provider run from `evt.roles.run.v2` attached to a turn.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct RunInfo {
    place: u64,
    runtime: String,
    account: String,
    provider: String,
    family: String,
    model: String,
    tokens: Tokens,
}

/// One turn in private state: runs can arrive before or after the turn's end.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
struct TurnEntry {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    end: Option<TurnEnd>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    runs: BTreeMap<String, RunInfo>,
}

impl TurnEntry {
    fn tokens(&self) -> Result<Tokens, String> {
        let mut sum = Tokens::default();
        for run in self.runs.values() {
            sum.add(run.tokens)?;
        }
        Ok(sum)
    }

    fn apply_end(&mut self, end: &TurnEnd) -> bool {
        let new = self.end.as_ref().is_none_or(|held| end.place < held.place);
        if new {
            self.end = Some(end.clone());
        }
        new
    }

    fn apply_run(&mut self, event_id: &str, run: &RunInfo) -> Result<bool, String> {
        if self.runs.contains_key(event_id) {
            return Ok(false);
        }
        let mut sum = self.tokens()?;
        sum.add(run.tokens)?;
        self.runs.insert(event_id.to_owned(), run.clone());
        Ok(true)
    }

    fn merge(&mut self, more: &Self) {
        if let Some(end) = &more.end {
            self.apply_end(end);
        }
        for (eid, run) in &more.runs {
            self.runs.entry(eid.clone()).or_insert_with(|| run.clone());
        }
    }

    fn render(&self, id: &str) -> Result<Option<Value>, String> {
        let Some(end) = &self.end else {
            return Ok(None);
        };
        let tokens = self.tokens()?;
        let first_run = self
            .runs
            .iter()
            .min_by(|(a_id, a), (b_id, b)| a.place.cmp(&b.place).then_with(|| a_id.cmp(b_id)))
            .map(|(_, run)| run);
        let ran = !end.not_started || !self.runs.is_empty();
        let mut row = json!({
            "id": id,
            "seat": end.seat,
            "outcome": end.outcome,
            "input_tokens": tokens.0,
            "output_tokens": tokens.1,
        });
        if let Some(role) = &end.role
            && COST_ROLES.contains(&role.as_str())
        {
            row["role"] = json!(role);
        }
        if let Some(runtime) = end
            .runtime
            .as_deref()
            .or_else(|| first_run.map(|r| r.runtime.as_str()))
        {
            row["runtime"] = json!(runtime);
        }
        if let Some(family) = end
            .family
            .as_deref()
            .or_else(|| first_run.map(|r| r.family.as_str()))
        {
            row["family"] = json!(family);
        }
        if ran
            && let Some(model) = end
                .model
                .as_deref()
                .or_else(|| first_run.map(|r| r.model.as_str()))
        {
            row["model"] = json!(model);
        }
        if let Some(run) = first_run {
            row["account"] = json!(run.account);
            row["provider"] = json!(run.provider);
        }
        if let Some(started_at) = &end.started_at {
            row["started_at"] = json!(started_at);
        }
        if let Some(ended_at) = &end.ended_at {
            row["ended_at"] = json!(ended_at);
        }
        if let Some(duration_ms) = end.duration_ms {
            row["duration_ms"] = json!(duration_ms);
        }
        Ok(Some(row))
    }
}

/// Landing metadata from `evt.lander.landed.v1`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct LandedInfo {
    /// Earliest EVT place wins for arrival-order independence.
    place: u64,
    merge_commit: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    at: Option<String>,
}

/// `doc.usage.cost-pr.<repo>.<pr>`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
struct PrState {
    repo: String,
    pr: u64,
    /// Linked task issues in `repo`: issue -> earliest link place.
    #[serde(default)]
    tasks: BTreeMap<u64, u64>,
    /// Turns directly attributed to this PR without a task (e.g. control seat turns).
    #[serde(default)]
    direct_turns: BTreeMap<String, TurnEntry>,
    /// Review receipts folded for this PR, keyed by event id.
    #[serde(default)]
    receipts: BTreeMap<String, Folded>,
    /// Escaped defects folded for this PR, keyed by event id.
    #[serde(default)]
    escaped: BTreeMap<String, Folded>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    landed: Option<LandedInfo>,
    /// `evt.forge.pr` event ids already folded.
    #[serde(default)]
    pr_events: BTreeSet<String>,
    #[serde(default)]
    folded: Folded,
}

impl PrState {
    fn link_task(&mut self, issue: u64, link_place: u64) {
        self.tasks
            .entry(issue)
            .and_modify(|held| *held = (*held).min(link_place))
            .or_insert(link_place);
    }

    fn note_folded(&mut self, folded: &Folded) {
        if *folded > self.folded {
            self.folded = folded.clone();
        }
    }

    fn add_escaped(&mut self, event_id: String, folded: Folded) {
        if !self.escaped.contains_key(&event_id) {
            self.note_folded(&folded);
            self.escaped.insert(event_id, folded);
        }
    }
}

/// `doc.usage.cost-task.<repo>.<issue>`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
struct TaskCostState {
    repo: String,
    issue: u64,
    /// PRs in `repo` linked to this task.
    #[serde(default)]
    prs: BTreeSet<u64>,
    /// Turns of this task, keyed by turn id.
    #[serde(default)]
    turns: BTreeMap<String, TurnEntry>,
    #[serde(default)]
    folded: Folded,
}

impl TaskCostState {
    fn note_folded(&mut self, folded: &Folded) {
        if *folded > self.folded {
            self.folded = folded.clone();
        }
    }
}

/// `doc.usage.cost-head.<repo>.<sha>`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
struct HeadState {
    /// PRs whose branch head is this commit: pr -> earliest EVT place.
    #[serde(default)]
    branch_prs: BTreeMap<u64, u64>,
    /// PRs whose merge commit is this commit: pr -> earliest EVT place.
    #[serde(default)]
    merged_prs: BTreeMap<u64, u64>,
    /// Tasks whose writer turn produced this commit: issue -> earliest EVT place.
    #[serde(default)]
    tasks: BTreeMap<u64, u64>,
    /// Head-only `evt.roles.escaped` events awaiting a PR naming this commit.
    #[serde(default)]
    escaped: BTreeMap<String, Folded>,
}

/// One PR entry from a single or batch `evt.roles.receipt.v2`.
#[derive(Debug, Clone, PartialEq, Eq)]
struct ReceiptMember {
    pr: u64,
    head: String,
    issue: Option<u64>,
}

/// What one event adds to PR cost folding.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Change {
    what: What,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum What {
    TaskTurn {
        task: Task,
        pr: Option<u64>,
        written_head: Option<String>,
        turn: String,
        end: Box<TurnEnd>,
        folded: Folded,
    },
    TaskHead {
        task: Task,
        head: String,
        folded: Folded,
    },
    DirectTurn {
        repo: String,
        pr: u64,
        turn: String,
        end: Box<TurnEnd>,
        folded: Folded,
    },
    TaskRun {
        task: Task,
        pr: Option<u64>,
        turn: String,
        run: Box<RunInfo>,
        folded: Folded,
    },
    DirectRun {
        repo: String,
        pr: u64,
        turn: String,
        run: Box<RunInfo>,
        folded: Folded,
    },
    PrEvent {
        repo: String,
        pr: u64,
        issue: Option<u64>,
        head: Option<String>,
        merge_commit: Option<String>,
        folded: Folded,
    },
    Receipt {
        repo: String,
        members: Vec<ReceiptMember>,
        folded: Folded,
    },
    Escaped {
        repo: String,
        pr: Option<u64>,
        head: Option<String>,
        folded: Folded,
    },
    Landed {
        repo: String,
        pr: u64,
        issue: Option<u64>,
        head: String,
        landed: LandedInfo,
        folded: Folded,
    },
}

fn folded(msg: &Message) -> Folded {
    Folded {
        place: msg.place.seq,
        id: msg.env.id.clone(),
    }
}

fn nonzero_head(s: &str) -> bool {
    is_head(s) && s.bytes().any(|b| b != b'0')
}

/// Short seat label fitting `doc.usage.cost.v1` (`^[a-z0-9][a-z0-9_-]{0,31}$`).
fn seat_label(seat: &Seat) -> String {
    match seat {
        Seat::Control { name } | Seat::Topic { name, .. } => name.clone(),
        Seat::Worker { role, .. } => {
            if role.len() <= 32 {
                role.clone()
            } else {
                let digest = format!("{:x}", Sha256::digest(role.as_bytes()));
                format!("{}-{}", &role[..23], &digest[..8])
            }
        }
    }
}

/// Parse and validate `msg` for `doc.usage.cost.v1` folding. `Ok(None)`: valid event that
/// adds nothing to any pull request. `Err`: refused.
pub fn read(msg: &Message) -> Result<Option<Change>, String> {
    let kind = msg.env.kind.as_str();
    let v = msg.env.v;
    let supported = match kind {
        TURN => v == 2 || v == 3,
        RUN | RECEIPT => v == 2,
        ESCAPED | LANDED | PR => v == 1,
        _ => return Err(format!("{kind} is not counted by pull request")),
    };
    if !supported {
        return Err(format!("unsupported {kind} v{v}"));
    }
    if !schema::accepts(&format!("{kind}.v{v}"), &msg.body) {
        return Err(format!("invalid {kind}.v{v}"));
    }
    match kind {
        TURN => read_turn(msg),
        RUN => read_run(msg),
        PR => read_pr(msg),
        RECEIPT => read_receipt(msg),
        ESCAPED => read_escaped(msg),
        LANDED => read_landed(msg),
        _ => Err(format!("{kind} is not counted by pull request")),
    }
}

fn turn_task(seat: &Seat, body: &Value, about: Option<&About>) -> Result<Option<Task>, String> {
    let from_seat = match seat {
        Seat::Worker { repo, issue, .. } | Seat::Topic { repo, issue, .. } => Some(Task {
            repo: repo.clone(),
            issue: *issue,
        }),
        Seat::Control { .. } => None,
    };
    let from_body: Option<Task> = match body.get("task") {
        Some(v) if !v.is_null() => Some(
            serde_json::from_value(v.clone()).map_err(|e| format!("invalid turn task: {e}"))?,
        ),
        _ => None,
    };
    let from_target = match body.get("target") {
        Some(t) if t["kind"] == "tree" => {
            let repo = t["repo"].as_str().ok_or("no target repo")?;
            let issue = t["issue"].as_u64().ok_or("no target issue")?;
            Some(Task {
                repo: repo.to_owned(),
                issue,
            })
        }
        _ => None,
    };
    let from_about = about.and_then(|a| {
        let (repo, issue) = (a.repo.as_deref()?, a.issue?);
        Some(Task {
            repo: repo.to_owned(),
            issue,
        })
    });
    let mut chosen: Option<Task> = None;
    for candidate in [from_seat, from_body, from_target, from_about]
        .into_iter()
        .flatten()
    {
        if !is_repo(&candidate.repo) || candidate.issue == 0 {
            return Err("invalid task in turn".into());
        }
        if let Some(held) = &chosen
            && held != &candidate
        {
            return Err("turn names contradicting tasks".into());
        }
        chosen = Some(candidate);
    }
    Ok(chosen)
}

fn read_turn(msg: &Message) -> Result<Option<Change>, String> {
    let body = &msg.body;
    if !msg.env.sender.starts_with("bridge.") {
        return Err("missing bridge host".into());
    }
    if body.get("idle").is_some()
        && !(body["phase"] == "ended"
            && body["outcome"] == "clean"
            && body["seat"]["kind"] == "worker"
            && body["notes"].as_array().is_some_and(|n| !n.is_empty()))
    {
        return Err("idle on a turn that cannot state it".into());
    }
    let seat: Seat = serde_json::from_value(body["seat"].clone())
        .map_err(|e| format!("invalid {TURN}.v{}: {e}", msg.env.v))?;
    let phase = body["phase"].as_str().ok_or("no turn phase")?;
    if phase == "started" {
        return Ok(None);
    }
    let about = msg.env.about.as_ref();
    let task = turn_task(&seat, body, about)?;

    if phase == "round-end-done" {
        let Some(task) = task else {
            return Ok(None);
        };
        let head = body["end_head"]
            .as_str()
            .filter(|h| is_head(h))
            .ok_or("invalid end_head on round-end-done")?
            .to_owned();
        let what = What::TaskHead {
            task,
            head,
            folded: folded(msg),
        };
        return Ok(Some(Change { what }));
    }
    if !matches!(phase, "ended" | "failed") {
        return Ok(None);
    }

    let text = |field: &str| body[field].as_str().map(str::to_owned);
    let turn = text("id").ok_or("no turn id")?;
    let outcome = text("outcome").ok_or("no outcome")?;
    let not_started = body["ending"]["kind"] == "start-failed"
        || matches!(outcome.as_str(), "cannot-start" | "prep-failed" | "busy");
    let end = TurnEnd {
        place: msg.place.seq,
        seat: seat_label(&seat),
        role: text("role").or_else(|| msg.env.role.clone()),
        runtime: text("runtime"),
        family: text("family"),
        model: text("model").filter(|m| !m.is_empty()),
        not_started,
        started_at: text("started_at"),
        ended_at: text("ended_at"),
        duration_ms: body["duration_ms"].as_u64(),
        outcome,
    };

    if let Some(task) = task {
        let pr = about.and_then(|a| {
            let same_repo = a.repo.as_deref().is_none_or(|r| r == task.repo);
            same_repo.then_some(a.pr).flatten().filter(|&n| n > 0)
        });
        let can_write = body["can_write"].as_bool().unwrap_or(false);
        let start_head = body["start_head"].as_str();
        let written_head = body["end_head"]
            .as_str()
            .filter(|end_head| can_write && is_head(end_head) && start_head != Some(*end_head))
            .map(str::to_owned);
        let what = What::TaskTurn {
            task,
            pr,
            written_head,
            turn,
            end: Box::new(end),
            folded: folded(msg),
        };
        return Ok(Some(Change { what }));
    }

    if let Some(about) = about
        && let (Some(repo), Some(pr)) = (about.repo.as_deref(), about.pr)
    {
        if !is_repo(repo) || pr == 0 {
            return Err("invalid about repo or pr".into());
        }
        let what = What::DirectTurn {
            repo: repo.to_owned(),
            pr,
            turn,
            end: Box::new(end),
            folded: folded(msg),
        };
        return Ok(Some(Change { what }));
    }

    Ok(None)
}

fn read_run(msg: &Message) -> Result<Option<Change>, String> {
    bridge_host(msg)?;
    let run: ProviderTurnUsage =
        serde_json::from_value(msg.body.clone()).map_err(|e| format!("invalid {RUN}.v2: {e}"))?;
    run.validate().map_err(|e| e.to_string())?;
    let Some(turn) = run.turn else {
        return Ok(None);
    };
    let info = RunInfo {
        place: msg.place.seq,
        runtime: run.runtime.as_str().to_owned(),
        account: run.account,
        provider: run.provider,
        family: run.family,
        model: short_model(run.model, &msg.env.id),
        tokens: Tokens(run.input_tokens, run.output_tokens),
    };
    let about = msg.env.about.as_ref();
    match (run.seat, run.task) {
        (
            RunSeat::Parts(Seat::Worker { repo, issue, .. } | Seat::Topic { repo, issue, .. }),
            Some(task),
        ) => {
            if repo != task.repo || issue != task.issue {
                return Err("the seat is not of the task".into());
            }
            let pr = about.and_then(|a| {
                let same_repo = a.repo.as_deref().is_none_or(|r| r == task.repo);
                same_repo.then_some(a.pr).flatten().filter(|&n| n > 0)
            });
            let what = What::TaskRun {
                task,
                pr,
                turn,
                run: Box::new(info),
                folded: folded(msg),
            };
            Ok(Some(Change { what }))
        }
        (RunSeat::Parts(Seat::Control { .. }), None) => {
            let Some(about) = about else {
                return Ok(None);
            };
            let Some(repo) = about.repo.as_deref() else {
                return Ok(None);
            };
            if !is_repo(repo) {
                return Err("invalid about repo".into());
            }
            if let Some(issue) = about.issue {
                if issue == 0 {
                    return Err("invalid about issue".into());
                }
                let what = What::TaskRun {
                    task: Task {
                        repo: repo.to_owned(),
                        issue,
                    },
                    pr: about.pr.filter(|&n| n > 0),
                    turn,
                    run: Box::new(info),
                    folded: folded(msg),
                };
                return Ok(Some(Change { what }));
            }
            if let Some(pr) = about.pr {
                if pr == 0 {
                    return Err("invalid about pr".into());
                }
                let what = What::DirectRun {
                    repo: repo.to_owned(),
                    pr,
                    turn,
                    run: Box::new(info),
                    folded: folded(msg),
                };
                return Ok(Some(Change { what }));
            }
            Ok(None)
        }
        _ => Ok(None),
    }
}

fn read_pr(msg: &Message) -> Result<Option<Change>, String> {
    if msg.env.sender != "forge" {
        return Err("evt.forge.pr must come from forge".into());
    }
    let about = msg.env.about.as_ref().ok_or("missing env.about")?;
    let repo = about
        .repo
        .as_deref()
        .filter(|r| is_repo(r))
        .ok_or("missing or invalid about.repo on evt.forge.pr")?;
    let pr = about.pr.filter(|&n| n > 0).ok_or("missing about.pr")?;
    let kind = msg.body["kind"].as_str().ok_or("missing kind")?;
    let head = about.head.as_deref();
    if let Some(h) = head
        && !is_head(h)
    {
        return Err("invalid about.head on evt.forge.pr".into());
    }
    if kind == "pull-request-synchronized" && head.is_none() {
        return Err("missing about.head on pull-request-synchronized".into());
    }
    let merge_commit = if kind == "pull-request-merged" {
        if !head.is_some_and(nonzero_head) {
            return Err("pull-request-merged requires a non-zero about.head".into());
        }
        let mc = msg.body["merge"]["merge_commit"]
            .as_str()
            .filter(|s| nonzero_head(s))
            .ok_or("invalid merge_commit on pull-request-merged")?;
        Some(mc.to_owned())
    } else {
        None
    };
    let issue = about.issue.filter(|&n| n > 0);
    let what = What::PrEvent {
        repo: repo.to_owned(),
        pr,
        issue,
        head: head.map(str::to_owned),
        merge_commit,
        folded: folded(msg),
    };
    Ok(Some(Change { what }))
}

fn read_receipt(msg: &Message) -> Result<Option<Change>, String> {
    if !msg.env.sender.starts_with("bridge.") {
        return Err("evt.roles.receipt must come from a bridge".into());
    }
    let body = &msg.body;
    let about = msg.env.about.as_ref();
    let repo = body["repo"]
        .as_str()
        .filter(|r| is_repo(r))
        .ok_or("missing or invalid repo on evt.roles.receipt")?;
    if let Some(about_repo) = about.and_then(|a| a.repo.as_deref())
        && about_repo != repo
    {
        return Err("env.about.repo does not match receipt repo".into());
    }
    let reviewer_issue = body
        .get("reviewer")
        .filter(|v| v.is_object())
        .and_then(|v| serde_json::from_value::<Seat>(v.clone()).ok())
        .and_then(|seat| match seat {
            Seat::Worker { repo: r, issue, .. } | Seat::Topic { repo: r, issue, .. }
                if r == repo =>
            {
                Some(issue)
            }
            _ => None,
        });
    let about_issue = about.and_then(|a| a.issue.filter(|&n| n > 0));
    if let (Some(a), Some(r)) = (about_issue, reviewer_issue)
        && a != r
    {
        return Err("env.about.issue does not match reviewer seat issue".into());
    }
    let single_issue = about_issue.or(reviewer_issue);

    let members = if let Some(pr) = body["pr"].as_u64() {
        let head = body["head"]
            .as_str()
            .filter(|h| is_head(h))
            .ok_or("missing or invalid head on evt.roles.receipt")?;
        if let Some(about_pr) = about.and_then(|a| a.pr)
            && about_pr != pr
        {
            return Err("env.about.pr does not match receipt pr".into());
        }
        if let Some(about_head) = about.and_then(|a| a.head.as_deref())
            && about_head != head
        {
            return Err("env.about.head does not match receipt head".into());
        }
        vec![ReceiptMember {
            pr,
            head: head.to_owned(),
            issue: single_issue,
        }]
    } else if let Some(arr) = body["members"].as_array() {
        let tip = body["tip"]
            .as_str()
            .filter(|h| is_head(h))
            .ok_or("missing or invalid tip on batch receipt")?;
        if let Some(about_head) = about.and_then(|a| a.head.as_deref())
            && about_head != tip
        {
            return Err("env.about.head does not match batch receipt tip".into());
        }
        let mut out = Vec::with_capacity(arr.len());
        let sole = arr.len() == 1;
        for member in arr {
            let pr = member["pr"]
                .as_u64()
                .filter(|&n| n > 0)
                .ok_or("missing or invalid member pr")?;
            let head = member["head"]
                .as_str()
                .filter(|h| is_head(h))
                .ok_or("missing or invalid member head")?;
            out.push(ReceiptMember {
                pr,
                head: head.to_owned(),
                issue: sole.then_some(single_issue).flatten(),
            });
        }
        out
    } else {
        return Err("receipt has neither pr nor members".into());
    };
    if members.is_empty() {
        return Ok(None);
    }
    let what = What::Receipt {
        repo: repo.to_owned(),
        members,
        folded: folded(msg),
    };
    Ok(Some(Change { what }))
}

fn read_escaped(msg: &Message) -> Result<Option<Change>, String> {
    if !msg.env.sender.starts_with("bridge.") {
        return Err("evt.roles.escaped must come from a bridge".into());
    }
    let about = msg.env.about.as_ref().ok_or("missing env.about")?;
    let repo = about
        .repo
        .as_deref()
        .filter(|r| is_repo(r))
        .ok_or("missing or invalid about.repo on evt.roles.escaped")?;
    let pr = about.pr.filter(|&n| n > 0);
    let head = about.head.as_deref();
    if let Some(h) = head
        && !is_head(h)
    {
        return Err("invalid about.head on evt.roles.escaped".into());
    }
    if pr.is_none() && head.is_none() {
        return Err("evt.roles.escaped requires about.pr or about.head".into());
    }
    let what = What::Escaped {
        repo: repo.to_owned(),
        pr,
        head: head.map(str::to_owned),
        folded: folded(msg),
    };
    Ok(Some(Change { what }))
}

fn read_landed(msg: &Message) -> Result<Option<Change>, String> {
    if msg.env.sender != "lander" {
        return Err("evt.lander.landed must come from lander".into());
    }
    let about = msg.env.about.as_ref().ok_or("missing env.about")?;
    let repo = about
        .repo
        .as_deref()
        .filter(|r| is_repo(r))
        .ok_or("missing or invalid about.repo on evt.lander.landed")?;
    let pr = about.pr.filter(|&n| n > 0).ok_or("missing about.pr")?;
    let head = about
        .head
        .as_deref()
        .filter(|h| nonzero_head(h))
        .ok_or("evt.lander.landed requires a non-zero about.head")?;
    let merge_commit = msg.body["merge"]["merge_commit"]
        .as_str()
        .filter(|s| nonzero_head(s))
        .ok_or("invalid merge_commit on evt.lander.landed")?;
    let at = msg.accepted_at().map(utc_stamp);
    let issue = about.issue.filter(|&n| n > 0);
    let what = What::Landed {
        repo: repo.to_owned(),
        pr,
        issue,
        head: head.to_owned(),
        landed: LandedInfo {
            place: msg.place.seq,
            merge_commit: merge_commit.to_owned(),
            at,
        },
        folded: folded(msg),
    };
    Ok(Some(Change { what }))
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

async fn record_branch_head(
    hub: &dyn Hub,
    repo: &str,
    sha: &str,
    pr: u64,
    place: u64,
) -> Result<(BTreeMap<u64, u64>, BTreeMap<String, Folded>)> {
    let name = head_state_name(repo, sha)?;
    loop {
        let (doc, mut state) = load::<HeadState>(hub, &name).await?;
        state
            .branch_prs
            .entry(pr)
            .and_modify(|p| *p = (*p).min(place))
            .or_insert(place);
        if put(hub, &name, doc.as_ref(), json!(state)).await? {
            return Ok((state.tasks, state.escaped));
        }
    }
}

async fn record_merged_head(
    hub: &dyn Hub,
    repo: &str,
    sha: &str,
    pr: u64,
    place: u64,
) -> Result<BTreeMap<String, Folded>> {
    let name = head_state_name(repo, sha)?;
    loop {
        let (doc, mut state) = load::<HeadState>(hub, &name).await?;
        state
            .merged_prs
            .entry(pr)
            .and_modify(|p| *p = (*p).min(place))
            .or_insert(place);
        if put(hub, &name, doc.as_ref(), json!(state)).await? {
            return Ok(state.escaped);
        }
    }
}

async fn record_task_head(
    hub: &dyn Hub,
    task: &Task,
    sha: &str,
    place: u64,
) -> Result<BTreeMap<u64, u64>> {
    let name = head_state_name(&task.repo, sha)?;
    loop {
        let (doc, mut state) = load::<HeadState>(hub, &name).await?;
        state
            .tasks
            .entry(task.issue)
            .and_modify(|p| *p = (*p).min(place))
            .or_insert(place);
        if put(hub, &name, doc.as_ref(), json!(state)).await? {
            return Ok(state.branch_prs);
        }
    }
}

async fn record_escaped_head(
    hub: &dyn Hub,
    repo: &str,
    sha: &str,
    esc: &Folded,
) -> Result<BTreeSet<u64>> {
    let name = head_state_name(repo, sha)?;
    loop {
        let (doc, mut state) = load::<HeadState>(hub, &name).await?;
        state
            .escaped
            .entry(esc.id.clone())
            .or_insert_with(|| esc.clone());
        if put(hub, &name, doc.as_ref(), json!(state)).await? {
            let prs: BTreeSet<u64> = state
                .branch_prs
                .keys()
                .chain(state.merged_prs.keys())
                .copied()
                .collect();
            return Ok(prs);
        }
    }
}

async fn link_task_pr(hub: &dyn Hub, repo: &str, issue: u64, pr: u64) -> Result<()> {
    let name = task_state_name(repo, issue)?;
    loop {
        let (doc, mut state) = load::<TaskCostState>(hub, &name).await?;
        state.repo = repo.to_owned();
        state.issue = issue;
        state.prs.insert(pr);
        if put(hub, &name, doc.as_ref(), json!(state)).await? {
            return Ok(());
        }
    }
}

async fn link_pr_task(
    hub: &dyn Hub,
    repo: &str,
    pr: u64,
    issue: u64,
    link_place: u64,
) -> Result<()> {
    let name = pr_state_name(repo, pr)?;
    loop {
        let (doc, mut state) = load::<PrState>(hub, &name).await?;
        state.repo = repo.to_owned();
        state.pr = pr;
        state.link_task(issue, link_place);
        if put(hub, &name, doc.as_ref(), json!(state)).await? {
            return Ok(());
        }
    }
}

fn render_pr(pr_state: &PrState, task_states: &[TaskCostState]) -> Result<Option<Value>, String> {
    let mut folded = pr_state.folded.clone();
    let mut merged: BTreeMap<String, TurnEntry> = pr_state.direct_turns.clone();
    for task_state in task_states {
        if task_state.folded > folded {
            folded = task_state.folded.clone();
        }
        for (turn_id, entry) in &task_state.turns {
            merged
                .entry(turn_id.clone())
                .and_modify(|held| held.merge(entry))
                .or_insert_with(|| entry.clone());
        }
    }
    if folded.place == 0 {
        return Ok(None);
    }
    let mut turns = Vec::new();
    for (turn_id, entry) in &merged {
        if let Some(row) = entry.render(turn_id)? {
            turns.push(row);
        }
    }
    let mut body = json!({
        "repo": pr_state.repo,
        "pr": pr_state.pr,
        "turns": turns,
        "folded": folded,
    });
    let primary = pr_state
        .tasks
        .iter()
        .min_by_key(|&(&issue, &place)| (place, issue));
    if let Some((&issue, _)) = primary {
        body["task"] = json!({"repo": pr_state.repo, "issue": issue});
    }
    if !pr_state.receipts.is_empty() {
        body["review_rounds"] = json!(pr_state.receipts.len());
    }
    if !pr_state.escaped.is_empty() {
        body["escaped"] = json!(pr_state.escaped.len());
    }
    if let Some(landed) = &pr_state.landed {
        let mut val = json!({"merge_commit": landed.merge_commit});
        if let Some(at) = &landed.at {
            val["at"] = json!(at);
        }
        body["landed"] = val;
    }
    if !schema::accepts("doc.usage.cost.v1", &body) {
        return Err(format!(
            "the cost of {}#{} does not fit doc.usage.cost.v1",
            pr_state.repo, pr_state.pr
        ));
    }
    Ok(Some(body))
}

async fn publish_pr(hub: &dyn Hub, repo: &str, pr: u64) -> Result<Result<(), String>> {
    let pr_key = pr_state_name(repo, pr)?;
    let out_key = cost_doc_name(repo, pr)?;
    loop {
        let (_, pr_state) = load::<PrState>(hub, &pr_key).await?;
        if pr_state.repo.is_empty() {
            return Ok(Ok(()));
        }
        let mut task_states = Vec::with_capacity(pr_state.tasks.len());
        for &issue in pr_state.tasks.keys() {
            let tkey = task_state_name(repo, issue)?;
            let (_, tstate) = load::<TaskCostState>(hub, &tkey).await?;
            task_states.push(tstate);
        }
        let body = match render_pr(&pr_state, &task_states) {
            Ok(Some(body)) => body,
            Ok(None) => return Ok(Ok(())),
            Err(why) => return Ok(Err(why)),
        };
        let held = hub.doc_get(&out_key).await?;
        if put(hub, &out_key, held.as_ref(), body).await? {
            return Ok(Ok(()));
        }
    }
}

async fn apply_pr_update<F>(
    hub: &dyn Hub,
    repo: &str,
    pr: u64,
    mut update: F,
) -> Result<Result<(), String>>
where
    F: FnMut(&mut PrState) -> Result<(), String>,
{
    let pr_key = pr_state_name(repo, pr)?;
    let issues: Vec<u64> = loop {
        let (doc, mut state) = load::<PrState>(hub, &pr_key).await?;
        state.repo = repo.to_owned();
        state.pr = pr;
        if let Err(why) = update(&mut state) {
            return Ok(Err(why));
        }
        let issues: Vec<u64> = state.tasks.keys().copied().collect();
        if put(hub, &pr_key, doc.as_ref(), json!(state)).await? {
            break issues;
        }
    };
    for issue in issues {
        link_task_pr(hub, repo, issue, pr).await?;
    }
    publish_pr(hub, repo, pr).await
}

async fn apply_task_update<F>(
    hub: &dyn Hub,
    task: &Task,
    linked_prs: &[(u64, u64)],
    mut update: F,
) -> Result<Result<(), String>>
where
    F: FnMut(&mut TaskCostState) -> Result<(), String>,
{
    let tkey = task_state_name(&task.repo, task.issue)?;
    let all_prs: BTreeSet<u64> = loop {
        let (doc, mut state) = load::<TaskCostState>(hub, &tkey).await?;
        state.repo = task.repo.clone();
        state.issue = task.issue;
        for &(pr, _) in linked_prs {
            state.prs.insert(pr);
        }
        if let Err(why) = update(&mut state) {
            return Ok(Err(why));
        }
        let prs = state.prs.clone();
        if put(hub, &tkey, doc.as_ref(), json!(state)).await? {
            break prs;
        }
    };
    for &(pr, link_place) in linked_prs {
        link_pr_task(hub, &task.repo, pr, task.issue, link_place).await?;
    }
    for pr in all_prs {
        if let Err(why) = publish_pr(hub, &task.repo, pr).await? {
            return Ok(Err(why));
        }
    }
    Ok(Ok(()))
}

/// Record `change` in private state and publish affected `doc.usage.cost.<repo>.<pr>`
/// documents. Idempotent across redeliveries, restarts and partial-write recovery.
/// The inner `Err` refuses it.
pub async fn count(hub: &dyn Hub, change: &Change) -> Result<Result<(), String>> {
    match &change.what {
        What::TaskTurn {
            task,
            pr,
            written_head,
            turn,
            end,
            folded,
        } => {
            let mut linked_prs = Vec::new();
            if let Some(pr) = *pr {
                linked_prs.push((pr, folded.place));
            }
            if let Some(sha) = written_head {
                let prs = record_task_head(hub, task, sha, folded.place).await?;
                for (head_pr, pr_place) in prs {
                    linked_prs.push((head_pr, folded.place.max(pr_place)));
                }
            }
            apply_task_update(hub, task, &linked_prs, |state| {
                let entry = state.turns.entry(turn.clone()).or_default();
                if entry.apply_end(end) {
                    state.note_folded(folded);
                }
                Ok(())
            })
            .await
        }
        What::TaskHead { task, head, folded } => {
            let head_prs = record_task_head(hub, task, head, folded.place).await?;
            let linked_prs: Vec<(u64, u64)> = head_prs
                .into_iter()
                .map(|(pr, pr_place)| (pr, folded.place.max(pr_place)))
                .collect();
            if linked_prs.is_empty() {
                return Ok(Ok(()));
            }
            apply_task_update(hub, task, &linked_prs, |_| Ok(())).await
        }
        What::DirectTurn {
            repo,
            pr,
            turn,
            end,
            folded,
        } => {
            apply_pr_update(hub, repo, *pr, |state| {
                let entry = state.direct_turns.entry(turn.clone()).or_default();
                if entry.apply_end(end) {
                    state.note_folded(folded);
                }
                Ok(())
            })
            .await
        }
        What::TaskRun {
            task,
            pr,
            turn,
            run,
            folded,
        } => {
            let linked_prs: Vec<(u64, u64)> = pr.iter().map(|&pr| (pr, folded.place)).collect();
            apply_task_update(hub, task, &linked_prs, |state| {
                let entry = state.turns.entry(turn.clone()).or_default();
                if entry.apply_run(&folded.id, run)? {
                    state.note_folded(folded);
                }
                Ok(())
            })
            .await
        }
        What::DirectRun {
            repo,
            pr,
            turn,
            run,
            folded,
        } => {
            apply_pr_update(hub, repo, *pr, |state| {
                let entry = state.direct_turns.entry(turn.clone()).or_default();
                if entry.apply_run(&folded.id, run)? {
                    state.note_folded(folded);
                }
                Ok(())
            })
            .await
        }
        What::PrEvent {
            repo,
            pr,
            issue,
            head,
            merge_commit,
            folded,
        } => {
            let mut head_tasks = BTreeMap::new();
            let mut pending_escaped = BTreeMap::new();
            if let Some(sha) = head {
                let found = record_branch_head(hub, repo, sha, *pr, folded.place).await?;
                head_tasks = found.0;
                pending_escaped.extend(found.1);
            }
            if let Some(mc) = merge_commit {
                let escaped = record_merged_head(hub, repo, mc, *pr, folded.place).await?;
                pending_escaped.extend(escaped);
            }
            apply_pr_update(hub, repo, *pr, |state| {
                if let Some(issue) = *issue {
                    state.link_task(issue, folded.place);
                }
                for (&task_issue, &task_place) in &head_tasks {
                    state.link_task(task_issue, folded.place.max(task_place));
                }
                for (eid, esc_folded) in &pending_escaped {
                    state.add_escaped(eid.clone(), esc_folded.clone());
                }
                if state.pr_events.insert(folded.id.clone()) {
                    state.note_folded(folded);
                }
                Ok(())
            })
            .await
        }
        What::Receipt {
            repo,
            members,
            folded,
        } => {
            for member in members {
                let (head_tasks, pending_escaped) =
                    record_branch_head(hub, repo, &member.head, member.pr, folded.place).await?;
                let applied = apply_pr_update(hub, repo, member.pr, |state| {
                    if let Some(issue) = member.issue {
                        state.link_task(issue, folded.place);
                    }
                    for (&task_issue, &task_place) in &head_tasks {
                        state.link_task(task_issue, folded.place.max(task_place));
                    }
                    for (eid, esc_folded) in &pending_escaped {
                        state.add_escaped(eid.clone(), esc_folded.clone());
                    }
                    if !state.receipts.contains_key(&folded.id) {
                        state.note_folded(folded);
                        state.receipts.insert(folded.id.clone(), folded.clone());
                    }
                    Ok(())
                })
                .await?;
                if let Err(why) = applied {
                    return Ok(Err(why));
                }
            }
            Ok(Ok(()))
        }
        What::Escaped {
            repo,
            pr,
            head,
            folded,
        } => {
            if let Some(pr) = *pr {
                return apply_pr_update(hub, repo, pr, |state| {
                    state.add_escaped(folded.id.clone(), folded.clone());
                    Ok(())
                })
                .await;
            }
            if let Some(sha) = head {
                let prs = record_escaped_head(hub, repo, sha, folded).await?;
                for pr in prs {
                    let applied = apply_pr_update(hub, repo, pr, |state| {
                        state.add_escaped(folded.id.clone(), folded.clone());
                        Ok(())
                    })
                    .await?;
                    if let Err(why) = applied {
                        return Ok(Err(why));
                    }
                }
            }
            Ok(Ok(()))
        }
        What::Landed {
            repo,
            pr,
            issue,
            head,
            landed,
            folded,
        } => {
            let (head_tasks, mut pending_escaped) =
                record_branch_head(hub, repo, head, *pr, folded.place).await?;
            let merged_escaped =
                record_merged_head(hub, repo, &landed.merge_commit, *pr, folded.place).await?;
            pending_escaped.extend(merged_escaped);
            apply_pr_update(hub, repo, *pr, |state| {
                if let Some(issue) = *issue {
                    state.link_task(issue, folded.place);
                }
                for (&task_issue, &task_place) in &head_tasks {
                    state.link_task(task_issue, folded.place.max(task_place));
                }
                for (eid, esc_folded) in &pending_escaped {
                    state.add_escaped(eid.clone(), esc_folded.clone());
                }
                let new = state
                    .landed
                    .as_ref()
                    .is_none_or(|held| landed.place < held.place);
                if new {
                    state.landed = Some(landed.clone());
                    state.note_folded(folded);
                }
                Ok(())
            })
            .await
        }
    }
}

/// Once: count the events that the hub still has from before usage folded `doc.usage.cost`,
/// as [`crate::task::count_history`] and [`crate::seat::count_history`] do. The marker is
/// written last, so a stop on the way starts it over and counts nothing twice.
pub async fn count_history(hub: &dyn Hub) -> Result<()> {
    if hub.doc_get(HISTORY).await?.is_some() {
        return Ok(());
    }
    let mut earlier = Earlier::open(hub, &[RUN, TURN, RECEIPT, ESCAPED, LANDED, PR]).await?;
    while let Some(msg) = earlier.next(hub).await? {
        let id = &msg.env.id;
        let counted = match read(&msg) {
            Ok(Some(change)) => count(hub, &change).await,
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
            "earlier pull request cost events could not be counted: the hub no longer holds them, or they cannot be read"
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
