//! What a pull request cost (`doc.usage.cost.v1`), folded per pull request from
//! `evt.bridge.turn` (v2 and v3), `evt.roles.run.v2`, `evt.roles.receipt.v2`,
//! `evt.roles.escaped.v1`, `evt.lander.landed.v1`, and `evt.forge.pr.v1`
//! (hgl-ai#2398, hgl-ai#2449, hgl-ai#5369).
//!
//! Four private document kinds keep the fold idempotent across restarts, redeliveries and
//! out-of-order events:
//! - `doc.usage.cost-pr.<repo>.<pr>`: PR-level state (explicit and inferred task links,
//!   direct turns, review receipts, direct and head-resolved escaped defects, landing
//!   metadata, and PR events).
//! - `doc.usage.cost-task.<repo>.<issue>`: per-task turns, runs, pending `round-end-done`
//!   completions, and linked PRs with their known branch heads.
//! - `doc.usage.cost-head.<repo>.<sha>`: commit index mapping branch heads to PRs/tasks,
//!   landed heads/merge commits to landed PRs, and head-only `evt.roles.escaped` events.
//! - `doc.usage.cost-control.<seat>.<YYYYMMDD>`: per-day control-seat turn runs and targets
//!   so control runs without `env.about` join PR- or task-attributed turns by turn id.

use std::collections::{BTreeMap, BTreeSet};

use anyhow::Result;
use hgl_ai_kit::clock::utc_stamp;
use hgl_ai_kit::hub::{is_head, is_repo};
use hgl_ai_kit::{About, Doc, Hub, HubError, Message, Revision, Seat, key_token};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use crate::run::{ProviderTurnUsage, RunSeat};
use crate::schema;
use crate::seat::{TURN, short_model};
use crate::store::{load, put_rev};
use crate::task::{RUN, Task, Tokens, bridge_host};

pub const RECEIPT: &str = "evt.roles.receipt";
pub const ESCAPED: &str = "evt.roles.escaped";
pub const LANDED: &str = "evt.lander.landed";
pub const PR: &str = "evt.forge.pr";

/// Present once the events from before the first start with this fold are counted.
const HISTORY: &str = "doc.usage.cost-history";

const PR_STATE_PREFIX: &str = "doc.usage.cost-pr.";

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

fn control_day_name(seat: &str, day: &str) -> Result<String> {
    let seat = key_token(seat).map_err(anyhow::Error::msg)?;
    Ok(format!("doc.usage.cost-control.{seat}.{day}"))
}

fn day_of(turn_id: &str) -> Result<String, String> {
    turn_id
        .get(..8)
        .map(str::to_owned)
        .ok_or_else(|| "no day in turn id".into())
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
    event_id: String,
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
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    can_write: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    start_head: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    target_head: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    written_head: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pr: Option<u64>,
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
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pr: Option<u64>,
}

/// A resolved non-stationary `round-end-done` attached to its owing turn.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct RoundEndMeta {
    head: String,
    folded: Folded,
}

/// One turn in private state: runs can arrive before or after the turn's end.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
struct TurnEntry {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    end: Option<TurnEnd>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    runs: BTreeMap<String, RunInfo>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    round_end: Option<RoundEndMeta>,
}

/// Compute the deterministic EVT-ordered subset of `runs` whose token sums fit in `u64`.
fn retained_runs(runs: &BTreeMap<String, RunInfo>) -> BTreeMap<String, RunInfo> {
    let mut ordered: Vec<(&String, &RunInfo)> = runs.iter().collect();
    ordered.sort_by(|(a_id, a), (b_id, b)| a.place.cmp(&b.place).then_with(|| a_id.cmp(b_id)));

    let mut retained = BTreeMap::new();
    let mut sum_in: Option<u64> = None;
    let mut sum_out: Option<u64> = None;
    for (eid, info) in ordered {
        let next_in = match (sum_in, info.tokens.0) {
            (Some(a), Some(b)) => a.checked_add(b).map(Some),
            (a, b) => Some(a.or(b)),
        };
        let next_out = match (sum_out, info.tokens.1) {
            (Some(a), Some(b)) => a.checked_add(b).map(Some),
            (a, b) => Some(a.or(b)),
        };
        if let (Some(ni), Some(no)) = (next_in, next_out) {
            sum_in = ni;
            sum_out = no;
            retained.insert(eid.clone(), info.clone());
        }
    }
    retained
}

/// Record `run` as a candidate and return whether it is retained in EVT `(place, event_id)` order.
fn record_run_candidate(
    runs: &mut BTreeMap<String, RunInfo>,
    event_id: &str,
    run: &RunInfo,
) -> bool {
    runs.entry(event_id.to_owned())
        .or_insert_with(|| run.clone());
    retained_runs(runs).contains_key(event_id)
}

/// Sum tokens across `retained` runs. Because `doc.usage.cost.v1` has no partial-reading flag,
/// a side stays `None` (`null`) unless every retained run of the turn reported a known reading
/// for that side (and at least one retained run exists).
fn sum_tokens(retained: &BTreeMap<String, RunInfo>) -> Result<Tokens, String> {
    if retained.is_empty() {
        return Ok(Tokens(None, None));
    }
    let mut input: Option<u64> = Some(0);
    let mut output: Option<u64> = Some(0);
    for run in retained.values() {
        input = match (input, run.tokens.0) {
            (Some(a), Some(b)) => {
                let next = a
                    .checked_add(b)
                    .ok_or_else(|| "the tokens are too many to count".to_owned())?;
                Some(next)
            }
            _ => None,
        };
        output = match (output, run.tokens.1) {
            (Some(a), Some(b)) => {
                let next = a
                    .checked_add(b)
                    .ok_or_else(|| "the tokens are too many to count".to_owned())?;
                Some(next)
            }
            _ => None,
        };
    }
    Ok(Tokens(input, output))
}

impl TurnEntry {
    fn retained(&self) -> BTreeMap<String, RunInfo> {
        retained_runs(&self.runs)
    }

    fn apply_end(&mut self, end: &TurnEnd) -> bool {
        let new = self.end.as_ref().is_none_or(|held| end.place < held.place);
        if new {
            self.end = Some(end.clone());
        }
        new
    }

    fn record_run(&mut self, event_id: &str, run: &RunInfo) -> bool {
        record_run_candidate(&mut self.runs, event_id, run)
    }

    fn apply_round_end(&mut self, meta: &RoundEndMeta) -> bool {
        let new = self
            .round_end
            .as_ref()
            .is_none_or(|held| meta.folded.place < held.folded.place);
        if new {
            self.round_end = Some(meta.clone());
        }
        new
    }

    fn merge(&mut self, more: &Self) {
        if let Some(end) = &more.end {
            self.apply_end(end);
        }
        if let Some(re) = &more.round_end {
            self.apply_round_end(re);
        }
        for (eid, run) in &more.runs {
            self.runs.entry(eid.clone()).or_insert_with(|| run.clone());
        }
    }

    fn explicit_pr(&self) -> Option<u64> {
        self.end.as_ref().and_then(|end| end.pr).or_else(|| {
            self.retained()
                .iter()
                .filter_map(|(eid, r)| Some((r.place, eid, r.pr?)))
                .min_by(|(ap, aid, _), (bp, bid, _)| ap.cmp(bp).then_with(|| aid.cmp(bid)))
                .map(|(_, _, pr)| pr)
        })
    }

    fn written_head(&self) -> Option<&str> {
        self.end
            .as_ref()
            .and_then(|end| end.written_head.as_deref())
            .or_else(|| self.round_end.as_ref().map(|re| re.head.as_str()))
    }

    /// Commit head used to scope a turn across a task's active PRs. Writer turns use their
    /// committed `written_head`; read-only turns (e.g. reviewers, where the bridge stamps
    /// `start_head` from `roles` preparation and/or `target.head` without `env.about`) use
    /// their checked-out head without creating branch-head task links.
    fn scope_head(&self) -> Option<&str> {
        self.written_head().or_else(|| {
            let end = self.end.as_ref()?;
            (!end.can_write)
                .then(|| end.start_head.as_deref().or(end.target_head.as_deref()))
                .flatten()
        })
    }

    fn max_folded(&self) -> Folded {
        let mut best = Folded::default();
        if let Some(end) = &self.end {
            let f = Folded {
                place: end.place,
                id: end.event_id.clone(),
            };
            if f > best {
                best = f;
            }
        }
        for (eid, run) in self.retained() {
            let f = Folded {
                place: run.place,
                id: eid,
            };
            if f > best {
                best = f;
            }
        }
        if let Some(re) = &self.round_end
            && re.folded > best
        {
            best = re.folded.clone();
        }
        best
    }

    fn render(&self, id: &str) -> Result<Option<Value>, String> {
        let Some(end) = &self.end else {
            return Ok(None);
        };
        let retained = self.retained();
        let tokens = sum_tokens(&retained)?;
        let first_run = retained
            .iter()
            .min_by(|(a_id, a), (b_id, b)| a.place.cmp(&b.place).then_with(|| a_id.cmp(b_id)))
            .map(|(_, run)| run);
        let ran = !end.not_started || !retained.is_empty();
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
    folded: Folded,
}

/// `doc.usage.cost-pr.<repo>.<pr>`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
struct PrState {
    repo: String,
    pr: u64,
    /// Explicit task links (`about.issue` or reviewer worker/topic seat): issue -> place.
    #[serde(default)]
    explicit_tasks: BTreeMap<u64, u64>,
    /// Explicit task links contributed by retained `evt.roles.run` events:
    /// event id -> (issue, place). Removed if an earlier overflowing run displaces the run.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    run_explicit_tasks: BTreeMap<String, (u64, u64)>,
    /// Branch-head inferred task links: used only when no explicit task is active.
    #[serde(default)]
    inferred_tasks: BTreeMap<u64, u64>,
    /// Branch head SHAs observed for this PR.
    #[serde(default)]
    heads: BTreeSet<String>,
    /// Turns directly attributed to this PR without a task (e.g. control seat turns).
    #[serde(default)]
    direct_turns: BTreeMap<String, TurnEntry>,
    /// Review receipts folded for this PR, keyed by event id.
    #[serde(default)]
    receipts: BTreeMap<String, Folded>,
    /// Direct `evt.roles.escaped` events naming `about.pr`, keyed by event id.
    #[serde(default)]
    direct_escaped: BTreeMap<String, Folded>,
    /// Head-only `evt.roles.escaped` events resolved to this landed PR, keyed by event id.
    #[serde(default)]
    head_escaped: BTreeMap<String, Folded>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    landed: Option<LandedInfo>,
    /// `evt.forge.pr` events folded for this PR, keyed by event id.
    #[serde(default)]
    pr_events: BTreeMap<String, Folded>,
}

impl PrState {
    fn link_explicit_task(&mut self, issue: u64, place: u64) {
        self.explicit_tasks
            .entry(issue)
            .and_modify(|held| *held = (*held).min(place))
            .or_insert(place);
    }

    fn link_inferred_task(&mut self, issue: u64, place: u64) {
        self.inferred_tasks
            .entry(issue)
            .and_modify(|held| *held = (*held).min(place))
            .or_insert(place);
    }

    fn all_explicit_tasks(&self) -> BTreeMap<u64, u64> {
        let mut out = self.explicit_tasks.clone();
        for &(issue, place) in self.run_explicit_tasks.values() {
            out.entry(issue)
                .and_modify(|held| *held = (*held).min(place))
                .or_insert(place);
        }
        out
    }

    fn is_run_explicit_task(&self, issue: u64) -> bool {
        self.run_explicit_tasks.values().any(|&(i, _)| i == issue)
    }

    /// Explicit task bindings take precedence over branch-head inferences.
    fn active_tasks(&self) -> BTreeMap<u64, u64> {
        let explicit = self.all_explicit_tasks();
        if !explicit.is_empty() {
            explicit
        } else {
            self.inferred_tasks.clone()
        }
    }

    /// Inferred tasks currently excluded because at least one explicit task is present.
    fn inactive_inferred_tasks(&self) -> Vec<u64> {
        let explicit = self.all_explicit_tasks();
        if explicit.is_empty() {
            return Vec::new();
        }
        self.inferred_tasks
            .keys()
            .copied()
            .filter(|issue| !explicit.contains_key(issue))
            .collect()
    }

    fn escaped_count(&self) -> usize {
        self.direct_escaped.len()
            + self
                .head_escaped
                .keys()
                .filter(|k| !self.direct_escaped.contains_key(*k))
                .count()
    }

    fn own_folded(&self) -> Folded {
        let mut best = Folded::default();
        for f in self
            .pr_events
            .values()
            .chain(self.receipts.values())
            .chain(self.direct_escaped.values())
            .chain(self.head_escaped.values())
            .chain(self.landed.iter().map(|l| &l.folded))
        {
            if *f > best {
                best = f.clone();
            }
        }
        best
    }
}

/// Pending or joined `round-end-done` record on a task, keyed by `from_turn`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct RoundEndInfo {
    turn: String,
    end_head: String,
    folded: Folded,
}

/// `doc.usage.cost-task.<repo>.<issue>`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
struct TaskCostState {
    repo: String,
    issue: u64,
    /// Permanent explicit PRs in `repo` linked to this task.
    #[serde(default)]
    explicit_prs: BTreeSet<u64>,
    /// PRs linked by retained `evt.roles.run` events: event id -> pr.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    run_explicit_prs: BTreeMap<String, u64>,
    /// PRs ever linked by a run of this task (retained or displaced), kept so retries after
    /// a failed corrective delete still reconcile them without entering `active_prs()`.
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    past_run_prs: BTreeSet<u64>,
    /// Branch-head inferred PRs in `repo` linked to this task.
    #[serde(default)]
    inferred_prs: BTreeSet<u64>,
    /// PRs whose permanent explicit binding excluded this task, blocking stale inferred links.
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    revoked_inferred_prs: BTreeSet<u64>,
    /// Branch head SHAs known for each actively linked PR.
    #[serde(default)]
    pr_heads: BTreeMap<u64, BTreeSet<String>>,
    /// Turns of this task, keyed by turn id.
    #[serde(default)]
    turns: BTreeMap<String, TurnEntry>,
    /// `round-end-done` events keyed by their owing end's envelope id (`from_turn`).
    #[serde(default)]
    round_ends: BTreeMap<String, RoundEndInfo>,
}

impl TaskCostState {
    fn active_prs(&self) -> BTreeSet<u64> {
        let mut out = self.explicit_prs.clone();
        out.extend(self.run_explicit_prs.values().copied());
        for &pr in &self.inferred_prs {
            if !self.revoked_inferred_prs.contains(&pr) {
                out.insert(pr);
            }
        }
        out
    }

    fn has_active_pr(&self, pr: u64) -> bool {
        self.explicit_prs.contains(&pr)
            || self.run_explicit_prs.values().any(|&p| p == pr)
            || (self.inferred_prs.contains(&pr) && !self.revoked_inferred_prs.contains(&pr))
    }

    fn publish_prs(&self) -> BTreeSet<u64> {
        let mut out = self.active_prs();
        out.extend(self.past_run_prs.iter().copied());
        out
    }

    fn publish_siblings(&self, exclude_pr: u64) -> BTreeSet<u64> {
        let mut out = self.publish_prs();
        out.remove(&exclude_pr);
        out
    }
}

/// `doc.usage.cost-head.<repo>.<sha>`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
struct HeadState {
    /// PRs whose branch head is this commit: pr -> earliest EVT place.
    #[serde(default)]
    branch_prs: BTreeMap<u64, u64>,
    /// PRs that landed (`evt.lander.landed`) with this commit as `about.head`: pr -> place.
    #[serde(default)]
    landed_head_prs: BTreeMap<u64, u64>,
    /// PRs that landed (`evt.lander.landed`) with this commit as `merge.merge_commit`.
    #[serde(default)]
    landed_merge_prs: BTreeMap<u64, u64>,
    /// Tasks whose non-stationary writer turn produced this commit: issue -> place.
    #[serde(default)]
    tasks: BTreeMap<u64, u64>,
    /// Head-only `evt.roles.escaped` events naming this commit: event id -> Folded.
    #[serde(default)]
    escaped: BTreeMap<String, Folded>,
}

impl HeadState {
    /// Resolve a head-only escape to at most one landed PR. Merge-commit landings take
    /// precedence over branch-head landings; within a set, the latest landing at or before
    /// `esc_place` wins, falling back to the earliest landing if all are later.
    fn resolve_escape(&self, esc_place: u64) -> Option<u64> {
        let candidates = if !self.landed_merge_prs.is_empty() {
            &self.landed_merge_prs
        } else if !self.landed_head_prs.is_empty() {
            &self.landed_head_prs
        } else {
            return None;
        };
        let before = candidates
            .iter()
            .filter(|&(_, &lp)| lp <= esc_place)
            .max_by_key(|&(&pr, &lp)| (lp, pr))
            .map(|(&pr, _)| pr);
        before.or_else(|| {
            candidates
                .iter()
                .min_by_key(|&(&pr, &lp)| (lp, pr))
                .map(|(&pr, _)| pr)
        })
    }

    fn all_landed_prs(&self) -> BTreeSet<u64> {
        self.landed_merge_prs
            .keys()
            .chain(self.landed_head_prs.keys())
            .copied()
            .collect()
    }
}

/// Target of a PR- or task-attributed control-seat turn.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "lowercase")]
enum ControlTarget {
    Task {
        repo: String,
        issue: u64,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pr: Option<u64>,
    },
    Pr {
        repo: String,
        pr: u64,
    },
}

/// One control-seat turn's target and runs in `doc.usage.cost-control.<seat>.<YYYYMMDD>`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
struct ControlTurnLink {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    target: Option<(u64, ControlTarget)>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    runs: BTreeMap<String, RunInfo>,
}

/// `doc.usage.cost-control.<seat>.<YYYYMMDD>`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
struct ControlDayState {
    #[serde(default)]
    turns: BTreeMap<String, ControlTurnLink>,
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
        control_seat: Option<String>,
        turn: String,
        end: Box<TurnEnd>,
        folded: Folded,
    },
    TaskHead {
        task: Task,
        turn: String,
        from_turn: String,
        head: String,
        folded: Folded,
    },
    DirectTurn {
        repo: String,
        pr: u64,
        control_seat: Option<String>,
        turn: String,
        end: Box<TurnEnd>,
        folded: Folded,
    },
    TaskRun {
        task: Task,
        turn: String,
        run: Box<RunInfo>,
        folded: Folded,
    },
    ControlRun {
        seat: String,
        target: Option<ControlTarget>,
        turn: String,
        run: Box<RunInfo>,
        folded: Folded,
    },
    PrEvent {
        repo: String,
        pr: u64,
        issue: Option<u64>,
        head: Option<String>,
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
        Some(v) if !v.is_null() => {
            Some(serde_json::from_value(v.clone()).map_err(|e| format!("invalid turn task: {e}"))?)
        }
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
    let Some(task) = from_seat.or(from_body).or(from_target).or(from_about) else {
        return Ok(None);
    };
    if !is_repo(&task.repo) || task.issue == 0 {
        return Err("invalid task in turn".into());
    }
    Ok(Some(task))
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
        let turn = body["id"]
            .as_str()
            .ok_or("no turn id on round-end-done")?
            .to_owned();
        let from_turn = body["from_turn"]
            .as_str()
            .ok_or("no from_turn on round-end-done")?
            .to_owned();
        let head = body["end_head"]
            .as_str()
            .filter(|h| is_head(h))
            .ok_or("invalid end_head on round-end-done")?
            .to_owned();
        let what = What::TaskHead {
            task,
            turn,
            from_turn,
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
    let can_write = body["can_write"].as_bool().unwrap_or(false);
    let start_head = body["start_head"]
        .as_str()
        .filter(|h| is_head(h))
        .map(str::to_owned);
    let target_head = body["target"]["head"]
        .as_str()
        .filter(|h| is_head(h))
        .map(str::to_owned);
    let written_head = body["end_head"]
        .as_str()
        .filter(|eh| can_write && is_head(eh) && start_head.as_deref() != Some(*eh))
        .map(str::to_owned);
    let control_seat = match &seat {
        Seat::Control { name } => Some(name.clone()),
        _ => None,
    };

    if let Some(task) = task {
        let pr = about.and_then(|a| {
            let same_repo = a.repo.as_deref().is_none_or(|r| r == task.repo);
            same_repo.then_some(a.pr).flatten().filter(|&n| n > 0)
        });
        let end = TurnEnd {
            place: msg.place.seq,
            event_id: msg.env.id.clone(),
            seat: seat_label(&seat),
            role: text("role").or_else(|| msg.env.role.clone()),
            runtime: text("runtime"),
            family: text("family"),
            model: text("model").filter(|m| !m.is_empty()),
            not_started,
            can_write,
            start_head,
            target_head,
            written_head,
            pr,
            started_at: text("started_at"),
            ended_at: text("ended_at"),
            duration_ms: body["duration_ms"].as_u64(),
            outcome,
        };
        let what = What::TaskTurn {
            task,
            pr,
            control_seat,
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
        let end = TurnEnd {
            place: msg.place.seq,
            event_id: msg.env.id.clone(),
            seat: seat_label(&seat),
            role: text("role").or_else(|| msg.env.role.clone()),
            runtime: text("runtime"),
            family: text("family"),
            model: text("model").filter(|m| !m.is_empty()),
            not_started,
            can_write,
            start_head,
            target_head,
            written_head,
            pr: Some(pr),
            started_at: text("started_at"),
            ended_at: text("ended_at"),
            duration_ms: body["duration_ms"].as_u64(),
            outcome,
        };
        let what = What::DirectTurn {
            repo: repo.to_owned(),
            pr,
            control_seat,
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
            let info = RunInfo {
                place: msg.place.seq,
                runtime: run.runtime.as_str().to_owned(),
                account: run.account,
                provider: run.provider,
                family: run.family,
                model: short_model(run.model, &msg.env.id),
                tokens: Tokens(run.input_tokens, run.output_tokens),
                pr,
            };
            let what = What::TaskRun {
                task,
                turn,
                run: Box::new(info),
                folded: folded(msg),
            };
            Ok(Some(Change { what }))
        }
        (RunSeat::Parts(Seat::Control { name }), None) => {
            let mut target = None;
            let mut pr_opt = None;
            if let Some(about) = about
                && let Some(repo) = about.repo.as_deref()
            {
                if !is_repo(repo) {
                    return Err("invalid about repo".into());
                }
                if let Some(issue) = about.issue {
                    if issue == 0 {
                        return Err("invalid about issue".into());
                    }
                    pr_opt = about.pr.filter(|&n| n > 0);
                    target = Some(ControlTarget::Task {
                        repo: repo.to_owned(),
                        issue,
                        pr: pr_opt,
                    });
                } else if let Some(pr) = about.pr {
                    if pr == 0 {
                        return Err("invalid about pr".into());
                    }
                    pr_opt = Some(pr);
                    target = Some(ControlTarget::Pr {
                        repo: repo.to_owned(),
                        pr,
                    });
                }
            }
            let info = RunInfo {
                place: msg.place.seq,
                runtime: run.runtime.as_str().to_owned(),
                account: run.account,
                provider: run.provider,
                family: run.family,
                model: short_model(run.model, &msg.env.id),
                tokens: Tokens(run.input_tokens, run.output_tokens),
                pr: pr_opt,
            };
            let what = What::ControlRun {
                seat: name,
                target,
                turn,
                run: Box::new(info),
                folded: folded(msg),
            };
            Ok(Some(Change { what }))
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
    if kind == "pull-request-merged" {
        if !head.is_some_and(nonzero_head) {
            return Err("pull-request-merged requires a non-zero about.head".into());
        }
        let valid_mc = msg.body["merge"]["merge_commit"]
            .as_str()
            .is_some_and(nonzero_head);
        if !valid_mc {
            return Err("invalid merge_commit on pull-request-merged".into());
        }
    }
    let issue = about.issue.filter(|&n| n > 0);
    let what = What::PrEvent {
        repo: repo.to_owned(),
        pr,
        issue,
        head: head.map(str::to_owned),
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

    // Dispatch by the validated `oneOf` variant rather than presence of `pr` alone,
    // since a batch receipt may carry extra fields.
    let single_keys = [
        "repo", "pr", "head", "main", "reviewer", "family", "model", "verdict", "evidence",
    ];
    let batch_keys = [
        "repo", "batch", "tip", "main", "members", "reviewer", "family", "model",
    ];
    let is_single = single_keys.into_iter().all(|k| body.get(k).is_some());
    let is_batch = batch_keys.into_iter().all(|k| body.get(k).is_some());

    let members = match (is_single, is_batch) {
        (true, false) => {
            let pr = body["pr"]
                .as_u64()
                .filter(|&n| n > 0)
                .ok_or("missing or invalid pr on evt.roles.receipt")?;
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
        }
        (false, true) => {
            let arr = body["members"]
                .as_array()
                .ok_or("missing members on batch receipt")?;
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
        }
        _ => return Err("receipt does not match one receipt variant".into()),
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
    let event_folded = folded(msg);
    let what = What::Landed {
        repo: repo.to_owned(),
        pr,
        issue,
        head: head.to_owned(),
        landed: LandedInfo {
            place: msg.place.seq,
            merge_commit: merge_commit.to_owned(),
            at,
            folded: event_folded.clone(),
        },
        folded: event_folded,
    };
    Ok(Some(Change { what }))
}

async fn put(hub: &dyn Hub, name: &str, held: Option<&Doc>, value: Value) -> Result<bool> {
    Ok(put_rev(hub, name, held, value).await?.is_some())
}

async fn record_branch_head(
    hub: &dyn Hub,
    repo: &str,
    sha: &str,
    pr: u64,
    place: u64,
) -> Result<BTreeMap<u64, u64>> {
    let name = head_state_name(repo, sha)?;
    loop {
        let (doc, mut state) = load::<HeadState>(hub, &name).await?;
        state
            .branch_prs
            .entry(pr)
            .and_modify(|p| *p = (*p).min(place))
            .or_insert(place);
        if put(hub, &name, doc.as_ref(), json!(state)).await? {
            return Ok(state.tasks);
        }
    }
}

async fn record_landed_head(
    hub: &dyn Hub,
    repo: &str,
    sha: &str,
    pr: u64,
    place: u64,
    is_merge_commit: bool,
) -> Result<BTreeMap<u64, u64>> {
    let name = head_state_name(repo, sha)?;
    loop {
        let (doc, mut state) = load::<HeadState>(hub, &name).await?;
        if is_merge_commit {
            state
                .landed_merge_prs
                .entry(pr)
                .and_modify(|p| *p = (*p).min(place))
                .or_insert(place);
        } else {
            state
                .branch_prs
                .entry(pr)
                .and_modify(|p| *p = (*p).min(place))
                .or_insert(place);
            state
                .landed_head_prs
                .entry(pr)
                .and_modify(|p| *p = (*p).min(place))
                .or_insert(place);
        }
        if put(hub, &name, doc.as_ref(), json!(state)).await? {
            return Ok(state.tasks);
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

async fn record_escaped_head(hub: &dyn Hub, repo: &str, sha: &str, esc: &Folded) -> Result<()> {
    let name = head_state_name(repo, sha)?;
    loop {
        let (doc, mut state) = load::<HeadState>(hub, &name).await?;
        state
            .escaped
            .entry(esc.id.clone())
            .or_insert_with(|| esc.clone());
        if put(hub, &name, doc.as_ref(), json!(state)).await? {
            return Ok(());
        }
    }
}

async fn sync_head_escapes(hub: &dyn Hub, repo: &str, sha: &str) -> Result<Result<(), String>> {
    let head_key = head_state_name(repo, sha)?;
    'reconcile: loop {
        let (head_doc, head_state) = load::<HeadState>(hub, &head_key).await?;
        let head_rev = head_doc.as_ref().map(|d| d.revision);
        if head_state.escaped.is_empty() {
            return Ok(Ok(()));
        }
        let winners: BTreeMap<&String, Option<u64>> = head_state
            .escaped
            .iter()
            .map(|(eid, f)| (eid, head_state.resolve_escape(f.place)))
            .collect();
        for pr in head_state.all_landed_prs() {
            let current_rev = hub.doc_get(&head_key).await?.map(|d| d.revision);
            if current_rev != head_rev {
                continue 'reconcile;
            }
            let res = apply_pr_update(hub, repo, pr, |state| {
                for (eid, esc_folded) in &head_state.escaped {
                    if winners[eid] == Some(pr) {
                        state
                            .head_escaped
                            .entry(eid.clone())
                            .or_insert_with(|| esc_folded.clone());
                    } else {
                        state.head_escaped.remove(eid);
                    }
                }
                Ok(())
            })
            .await?;
            if let Err(why) = res {
                return Ok(Err(why));
            }
        }
        let latest_rev = hub.doc_get(&head_key).await?.map(|d| d.revision);
        if latest_rev == head_rev {
            return Ok(Ok(()));
        }
    }
}

async fn link_task_pr(
    hub: &dyn Hub,
    repo: &str,
    issue: u64,
    pr: u64,
    heads: &BTreeSet<String>,
    explicit: bool,
) -> Result<BTreeSet<u64>> {
    let name = task_state_name(repo, issue)?;
    loop {
        let (doc, mut state) = load::<TaskCostState>(hub, &name).await?;
        state.repo = repo.to_owned();
        state.issue = issue;
        if explicit {
            state.explicit_prs.insert(pr);
        } else if state.revoked_inferred_prs.contains(&pr) {
            return Ok(BTreeSet::new());
        } else {
            state.inferred_prs.insert(pr);
        }
        if !heads.is_empty() {
            let entry = state.pr_heads.entry(pr).or_default();
            for sha in heads {
                entry.insert(sha.clone());
            }
        }
        // Always return all sibling PRs (including displaced run PRs) so a retry after a
        // failed sibling publish or corrective delete still reconciles every affected PR.
        let siblings = state.publish_siblings(pr);
        if put(hub, &name, doc.as_ref(), json!(state)).await? {
            return Ok(siblings);
        }
    }
}

async fn sync_task_pr_heads(
    hub: &dyn Hub,
    repo: &str,
    issue: u64,
    pr: u64,
    heads: &BTreeSet<String>,
) -> Result<BTreeSet<u64>> {
    let name = task_state_name(repo, issue)?;
    loop {
        let (doc, mut state) = load::<TaskCostState>(hub, &name).await?;
        state.repo = repo.to_owned();
        state.issue = issue;
        if state.has_active_pr(pr) && !heads.is_empty() {
            let entry = state.pr_heads.entry(pr).or_default();
            for sha in heads {
                entry.insert(sha.clone());
            }
        }
        let siblings = state.publish_siblings(pr);
        if put(hub, &name, doc.as_ref(), json!(state)).await? {
            return Ok(siblings);
        }
    }
}

async fn unlink_inferred_task_pr(
    hub: &dyn Hub,
    repo: &str,
    issue: u64,
    pr: u64,
    permanent_revoke: bool,
) -> Result<BTreeSet<u64>> {
    let name = task_state_name(repo, issue)?;
    loop {
        let (doc, mut state) = load::<TaskCostState>(hub, &name).await?;
        state.repo = repo.to_owned();
        state.issue = issue;
        if permanent_revoke {
            state.revoked_inferred_prs.insert(pr);
        }
        state.inferred_prs.remove(&pr);
        // Protect explicit and run-explicit PR links against stale inferred revocations.
        if !state.has_active_pr(pr) {
            state.pr_heads.remove(&pr);
        }
        let remaining = state.publish_siblings(pr);
        if put(hub, &name, doc.as_ref(), json!(state)).await? {
            return Ok(remaining);
        }
    }
}

#[derive(Clone, Copy)]
enum TaskPrLinkKind {
    PermanentExplicit,
    RunExplicit,
    Inferred,
}

struct PrTaskLink {
    is_active: bool,
    kind: Option<TaskPrLinkKind>,
    permanent_revoke: bool,
    inactive_inferred: Vec<u64>,
    heads: BTreeSet<String>,
}

const PENDING: &str = "doc.usage.cost-pending.";

/// Separate overlapping publishers. A stale create can still succeed *after*
/// another writer has deleted the output and cleared its own marker.
struct Pending {
    name: String,
    revision: Revision,
}

impl Pending {
    async fn begin(hub: &dyn Hub, repo: &str, pr: u64) -> Result<Self> {
        let base = format!(
            "{PENDING}{}.{pr}",
            key_token(repo).map_err(anyhow::Error::msg)?
        );
        let mut name = base.clone();
        loop {
            match hub.doc_create(&name, json!((repo, pr))).await {
                Ok(revision) => return Ok(Self { name, revision }),
                Err(HubError::Conflict { .. }) => {
                    name = format!("{base}.{}", hgl_ai_kit::hub::new_id())
                }
                Err(e) => return Err(e.into()),
            }
        }
    }

    async fn clear(self, hub: &dyn Hub) -> Result<()> {
        match hub.doc_delete(&self.name, self.revision).await {
            Ok(()) | Err(HubError::Conflict { .. }) => Ok(()),
            Err(e) => Err(e.into()),
        }
    }
}

fn may_be_empty(state: &PrState) -> bool {
    state.own_folded().place == 0 && state.active_tasks().is_empty()
}

/// Journal a possible last-link removal before changing the private state.
async fn put_pr(hub: &dyn Hub, name: &str, held: Option<&Doc>, state: &PrState) -> Result<bool> {
    let value = json!(state);
    if !may_be_empty(state) || held.is_none_or(|doc| doc.value == value) {
        return put(hub, name, held, value).await;
    }
    let marker = Pending::begin(hub, &state.repo, state.pr).await?;
    let written = put(hub, name, held, value).await?;
    if written {
        publish_pr(hub, &state.repo, state.pr)
            .await?
            .map_err(anyhow::Error::msg)?;
    }
    marker.clear(hub).await?;
    Ok(written)
}

async fn link_pr_task(
    hub: &dyn Hub,
    repo: &str,
    pr: u64,
    issue: u64,
    link_place: u64,
    explicit: bool,
) -> Result<PrTaskLink> {
    let name = pr_state_name(repo, pr)?;
    loop {
        let (doc, mut state) = load::<PrState>(hub, &name).await?;
        state.repo = repo.to_owned();
        state.pr = pr;
        if explicit {
            state.link_explicit_task(issue, link_place);
        } else {
            state.link_inferred_task(issue, link_place);
        }
        let active = state.active_tasks();
        let is_active = active.contains_key(&issue);
        let kind = if !is_active {
            None
        } else if state.explicit_tasks.contains_key(&issue) {
            Some(TaskPrLinkKind::PermanentExplicit)
        } else if state.is_run_explicit_task(issue) {
            Some(TaskPrLinkKind::RunExplicit)
        } else {
            Some(TaskPrLinkKind::Inferred)
        };
        let permanent_revoke = !state.explicit_tasks.is_empty();
        let inactive_inferred = state.inactive_inferred_tasks();
        let heads = state.heads.clone();
        if put_pr(hub, &name, doc.as_ref(), &state).await? {
            return Ok(PrTaskLink {
                is_active,
                kind,
                permanent_revoke,
                inactive_inferred,
                heads,
            });
        }
    }
}

async fn link_explicit_pr(
    hub: &dyn Hub,
    repo: &str,
    pr: u64,
    issue: u64,
    link_place: u64,
) -> Result<BTreeSet<u64>> {
    let link = link_pr_task(hub, repo, pr, issue, link_place, true).await?;
    let mut affected = link_task_pr(hub, repo, issue, pr, &link.heads, true).await?;
    for old_issue in link.inactive_inferred {
        let rem = unlink_inferred_task_pr(hub, repo, old_issue, pr, link.permanent_revoke).await?;
        affected.extend(rem);
    }
    Ok(affected)
}

async fn reconcile_run_pr_link(
    hub: &dyn Hub,
    repo: &str,
    issue: u64,
    event_id: &str,
    pr: u64,
    place: u64,
) -> Result<BTreeSet<u64>> {
    let name = pr_state_name(repo, pr)?;
    let (inactive_inferred, permanent_revoke, heads) = loop {
        let (doc, mut state) = load::<PrState>(hub, &name).await?;
        state.repo = repo.to_owned();
        state.pr = pr;
        state
            .run_explicit_tasks
            .insert(event_id.to_owned(), (issue, place));
        let inactive = state.inactive_inferred_tasks();
        let perm = !state.explicit_tasks.is_empty();
        let heads = state.heads.clone();
        if put_pr(hub, &name, doc.as_ref(), &state).await? {
            break (inactive, perm, heads);
        }
    };
    let mut affected = sync_task_pr_heads(hub, repo, issue, pr, &heads).await?;
    affected.insert(pr);
    for old_issue in inactive_inferred {
        let rem = unlink_inferred_task_pr(hub, repo, old_issue, pr, permanent_revoke).await?;
        affected.extend(rem);
    }
    Ok(affected)
}

async fn reconcile_displaced_run_pr_link(
    hub: &dyn Hub,
    repo: &str,
    event_id: &str,
    pr: u64,
) -> Result<BTreeSet<u64>> {
    let name = pr_state_name(repo, pr)?;
    let (restore_inferred, heads) = loop {
        let (doc, mut state) = load::<PrState>(hub, &name).await?;
        if doc.is_none() {
            return Ok(BTreeSet::new());
        }
        state.run_explicit_tasks.remove(event_id);
        let restore: Vec<u64> = if state.all_explicit_tasks().is_empty() {
            state.inferred_tasks.keys().copied().collect()
        } else {
            Vec::new()
        };
        let heads = state.heads.clone();
        if put_pr(hub, &name, doc.as_ref(), &state).await? {
            break (restore, heads);
        }
    };
    let mut affected = BTreeSet::new();
    affected.insert(pr);
    for issue in restore_inferred {
        let more = link_task_pr(hub, repo, issue, pr, &heads, false).await?;
        affected.extend(more);
    }
    Ok(affected)
}

async fn set_control_target(
    hub: &dyn Hub,
    seat: &str,
    turn: &str,
    place: u64,
    target: &ControlTarget,
) -> Result<Result<BTreeMap<String, RunInfo>, String>> {
    let day = match day_of(turn) {
        Ok(day) => day,
        Err(why) => return Ok(Err(why)),
    };
    let name = control_day_name(seat, &day)?;
    loop {
        let (doc, mut state) = load::<ControlDayState>(hub, &name).await?;
        let link = state.turns.entry(turn.to_owned()).or_default();
        let replace = link
            .target
            .as_ref()
            .is_none_or(|(held_place, _)| place < *held_place);
        if replace {
            link.target = Some((place, target.clone()));
        }
        let runs = link.runs.clone();
        if put(hub, &name, doc.as_ref(), json!(state)).await? {
            return Ok(Ok(runs));
        }
    }
}

async fn record_control_run(
    hub: &dyn Hub,
    seat: &str,
    turn: &str,
    event_id: &str,
    run: &RunInfo,
    target: Option<&ControlTarget>,
) -> Result<Result<Option<(ControlTarget, BTreeMap<String, RunInfo>)>, String>> {
    let day = match day_of(turn) {
        Ok(day) => day,
        Err(why) => return Ok(Err(why)),
    };
    let name = control_day_name(seat, &day)?;
    loop {
        let (doc, mut state) = load::<ControlDayState>(hub, &name).await?;
        let link = state.turns.entry(turn.to_owned()).or_default();
        let accepted = record_run_candidate(&mut link.runs, event_id, run);
        if accepted && let Some(t) = target {
            let replace = link
                .target
                .as_ref()
                .is_none_or(|(held_place, _)| run.place < *held_place);
            if replace {
                link.target = Some((run.place, t.clone()));
            }
        }
        let resolved = if accepted {
            link.target
                .as_ref()
                .map(|(_, t)| (t.clone(), link.runs.clone()))
        } else {
            None
        };
        if put(hub, &name, doc.as_ref(), json!(state)).await? {
            if !accepted {
                return Ok(Err("the tokens are too many to count".into()));
            }
            return Ok(Ok(resolved));
        }
    }
}

fn turn_applies_to_pr(entry: &TurnEntry, pr_state: &PrState, task_state: &TaskCostState) -> bool {
    // 1. Explicit per-turn PR attribution scopes the turn to that PR alone.
    if let Some(target_pr) = entry.explicit_pr() {
        return target_pr == pr_state.pr;
    }
    let active_prs = task_state.active_prs();
    // 2. A turn whose committed or reviewed head is known on specific active PR(s) of the
    //    task belongs there.
    if let Some(sha) = entry.scope_head() {
        let matched: Vec<u64> = task_state
            .pr_heads
            .iter()
            .filter(|(pr, heads)| active_prs.contains(pr) && heads.contains(sha))
            .map(|(&pr, _)| pr)
            .collect();
        if !matched.is_empty() {
            return matched.contains(&pr_state.pr);
        }
    }
    // 3. Unassigned fallback: once a PR lands and the task has another active PR, post-landing
    //    turns do not leak back onto the already-landed PR.
    if let Some(landed) = &pr_state.landed
        && active_prs.len() > 1
    {
        if let Some(end) = &entry.end
            && end.place > landed.place
        {
            return false;
        }
        if entry.end.is_none() {
            let retained = entry.retained();
            if !retained.is_empty() && retained.values().all(|r| r.place > landed.place) {
                return false;
            }
        }
    }
    true
}

fn render_pr(pr_state: &PrState, task_states: &[TaskCostState]) -> Result<Option<Value>, String> {
    let mut folded = pr_state.own_folded();
    let mut merged: BTreeMap<String, TurnEntry> = pr_state.direct_turns.clone();
    for entry in pr_state.direct_turns.values() {
        let f = entry.max_folded();
        if f > folded {
            folded = f;
        }
    }
    for task_state in task_states {
        for (turn_id, entry) in &task_state.turns {
            if !turn_applies_to_pr(entry, pr_state, task_state) {
                continue;
            }
            let f = entry.max_folded();
            if f > folded {
                folded = f;
            }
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
    let active = pr_state.active_tasks();
    let primary = active.iter().min_by_key(|&(&i, &p)| (p, i));
    if let Some((&issue, _)) = primary {
        body["task"] = json!({"repo": pr_state.repo, "issue": issue});
    }
    if !pr_state.receipts.is_empty() {
        body["review_rounds"] = json!(pr_state.receipts.len());
    }
    let escaped = pr_state.escaped_count();
    if escaped > 0 {
        body["escaped"] = json!(escaped);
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

async fn inputs_unchanged(
    hub: &dyn Hub,
    pr_key: &str,
    pr_rev: Option<Revision>,
    task_revs: &[(String, Option<Revision>)],
) -> Result<bool> {
    if hub.doc_get(pr_key).await?.map(|d| d.revision) != pr_rev {
        return Ok(false);
    }
    for (tkey, trev) in task_revs {
        if hub.doc_get(tkey).await?.map(|d| d.revision) != *trev {
            return Ok(false);
        }
    }
    Ok(true)
}

async fn publish_pr(hub: &dyn Hub, repo: &str, pr: u64) -> Result<Result<(), String>> {
    let pr_key = pr_state_name(repo, pr)?;
    let out_key = cost_doc_name(repo, pr)?;
    let mut marker = None;
    let result = publish_snapshot(hub, repo, pr, &pr_key, &out_key, &mut marker).await?;
    if let Some(marker) = marker
        && result.is_ok()
    {
        marker.clear(hub).await?;
    }
    Ok(result)
}

async fn publish_snapshot(
    hub: &dyn Hub,
    repo: &str,
    pr: u64,
    pr_key: &str,
    out_key: &str,
    marker: &mut Option<Pending>,
) -> Result<Result<(), String>> {
    loop {
        // Read output revision before private inputs so a concurrent update forces a retry
        // with a fresh snapshot rather than overwriting newer state.
        let held = hub.doc_get(out_key).await?;
        let (pr_doc, pr_state) = load::<PrState>(hub, pr_key).await?;
        let pr_rev = pr_doc.as_ref().map(|d| d.revision);
        let mut task_revs = Vec::new();
        let body = if pr_state.repo.is_empty() {
            None
        } else {
            let active = pr_state.active_tasks();
            let mut task_states = Vec::with_capacity(active.len());
            for &issue in active.keys() {
                let tkey = task_state_name(repo, issue)?;
                let (tdoc, tstate) = load::<TaskCostState>(hub, &tkey).await?;
                task_revs.push((tkey, tdoc.as_ref().map(|d| d.revision)));
                task_states.push(tstate);
            }
            match render_pr(&pr_state, &task_states) {
                Ok(body) => body,
                Err(why) => return Ok(Err(why)),
            }
        };
        match body {
            Some(body) => {
                let created = held.is_none();
                if created && marker.is_none() {
                    *marker = Some(Pending::begin(hub, repo, pr).await?);
                }
                if !put(hub, out_key, held.as_ref(), body).await? {
                    continue;
                }
                // Revalidate private inputs after a create: a concurrent delete can make an
                // absent key appear reusable (ABA) for a stale snapshot.
                if !created || inputs_unchanged(hub, pr_key, pr_rev, &task_revs).await? {
                    return Ok(Ok(()));
                }
            }
            None => match held {
                None => return Ok(Ok(())),
                Some(doc) => match hub.doc_delete(out_key, doc.revision).await {
                    Ok(()) => {
                        if inputs_unchanged(hub, pr_key, pr_rev, &task_revs).await? {
                            return Ok(Ok(()));
                        }
                    }
                    Err(HubError::Conflict { .. }) => continue,
                    Err(e) => return Err(e.into()),
                },
            },
        }
    }
}

async fn reconcile_task_turn_run_links(
    hub: &dyn Hub,
    task: &Task,
    turn: &str,
) -> Result<Result<(), String>> {
    let tkey = task_state_name(&task.repo, task.issue)?;
    let repo = &task.repo;
    'reconcile: loop {
        let (task_doc, state) = load::<TaskCostState>(hub, &tkey).await?;
        let task_rev = task_doc.as_ref().map(|d| d.revision);
        let mut retained_links = Vec::new();
        let mut displaced_links = Vec::new();
        if let Some(entry) = state.turns.get(turn) {
            let retained = entry.retained();
            for (eid, info) in &entry.runs {
                let Some(run_pr) = info.pr else {
                    continue;
                };
                if retained.contains_key(eid) {
                    retained_links.push((eid.clone(), run_pr, info.place));
                } else {
                    displaced_links.push((eid.clone(), run_pr));
                }
            }
        }
        let mut all_prs = state.publish_prs();
        for (_, run_pr) in &displaced_links {
            all_prs.insert(*run_pr);
        }
        for (eid, run_pr) in &displaced_links {
            if hub.doc_get(&tkey).await?.map(|d| d.revision) != task_rev {
                continue 'reconcile;
            }
            let more = reconcile_displaced_run_pr_link(hub, repo, eid, *run_pr).await?;
            all_prs.extend(more);
        }
        for (eid, run_pr, at) in &retained_links {
            if hub.doc_get(&tkey).await?.map(|d| d.revision) != task_rev {
                continue 'reconcile;
            }
            let more = reconcile_run_pr_link(hub, repo, task.issue, eid, *run_pr, *at).await?;
            all_prs.extend(more);
        }
        if hub.doc_get(&tkey).await?.map(|d| d.revision) != task_rev {
            continue 'reconcile;
        }
        for pr in all_prs {
            if let Err(why) = publish_pr(hub, repo, pr).await? {
                return Ok(Err(why));
            }
        }
        if hub.doc_get(&tkey).await?.map(|d| d.revision) == task_rev {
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
    let (active_issues, inactive_inferred, permanent_revoke, heads) = loop {
        let (doc, mut state) = load::<PrState>(hub, &pr_key).await?;
        state.repo = repo.to_owned();
        state.pr = pr;
        if let Err(why) = update(&mut state) {
            return Ok(Err(why));
        }
        let active_issues: Vec<(u64, TaskPrLinkKind)> = state
            .active_tasks()
            .keys()
            .copied()
            .map(|i| {
                let kind = if state.explicit_tasks.contains_key(&i) {
                    TaskPrLinkKind::PermanentExplicit
                } else if state.is_run_explicit_task(i) {
                    TaskPrLinkKind::RunExplicit
                } else {
                    TaskPrLinkKind::Inferred
                };
                (i, kind)
            })
            .collect();
        let inactive_inferred = state.inactive_inferred_tasks();
        let permanent_revoke = !state.explicit_tasks.is_empty();
        let heads = state.heads.clone();
        if put_pr(hub, &pr_key, doc.as_ref(), &state).await? {
            break (active_issues, inactive_inferred, permanent_revoke, heads);
        }
    };
    let mut siblings = BTreeSet::new();
    for (issue, kind) in active_issues {
        let more = match kind {
            TaskPrLinkKind::PermanentExplicit => {
                link_task_pr(hub, repo, issue, pr, &heads, true).await?
            }
            TaskPrLinkKind::RunExplicit => sync_task_pr_heads(hub, repo, issue, pr, &heads).await?,
            TaskPrLinkKind::Inferred => link_task_pr(hub, repo, issue, pr, &heads, false).await?,
        };
        siblings.extend(more);
    }
    for old_issue in inactive_inferred {
        let rem = unlink_inferred_task_pr(hub, repo, old_issue, pr, permanent_revoke).await?;
        siblings.extend(rem);
    }
    if let Err(why) = publish_pr(hub, repo, pr).await? {
        return Ok(Err(why));
    }
    for other_pr in siblings {
        if let Err(why) = publish_pr(hub, repo, other_pr).await? {
            return Ok(Err(why));
        }
    }
    Ok(Ok(()))
}

async fn link_writer_heads(
    hub: &dyn Hub,
    task: &Task,
    writer_heads: &[(String, u64)],
) -> Result<BTreeSet<u64>> {
    let mut affected = BTreeSet::new();
    for (sha, place) in writer_heads {
        let head_prs = record_task_head(hub, task, sha, *place).await?;
        for (head_pr, pr_place) in head_prs {
            let link_place = (*place).max(pr_place);
            let link =
                link_pr_task(hub, &task.repo, head_pr, task.issue, link_place, false).await?;
            if link.is_active {
                let mut heads = link.heads;
                heads.insert(sha.clone());
                let siblings = match link.kind {
                    Some(TaskPrLinkKind::PermanentExplicit) => {
                        link_task_pr(hub, &task.repo, task.issue, head_pr, &heads, true).await?
                    }
                    Some(TaskPrLinkKind::RunExplicit) => {
                        sync_task_pr_heads(hub, &task.repo, task.issue, head_pr, &heads).await?
                    }
                    Some(TaskPrLinkKind::Inferred) | None => {
                        link_task_pr(hub, &task.repo, task.issue, head_pr, &heads, false).await?
                    }
                };
                affected.insert(head_pr);
                affected.extend(siblings);
            } else {
                let rem = unlink_inferred_task_pr(
                    hub,
                    &task.repo,
                    task.issue,
                    head_pr,
                    link.permanent_revoke,
                )
                .await?;
                affected.extend(rem);
            }
        }
    }
    Ok(affected)
}

async fn apply_task_update<F>(
    hub: &dyn Hub,
    task: &Task,
    explicit_pr: Option<(u64, u64)>,
    mut update: F,
) -> Result<Result<(), String>>
where
    F: FnMut(&mut TaskCostState) -> Result<Vec<(String, u64)>, String>,
{
    let tkey = task_state_name(&task.repo, task.issue)?;
    let (mut all_prs, writer_heads) = loop {
        let (doc, mut state) = load::<TaskCostState>(hub, &tkey).await?;
        state.repo = task.repo.clone();
        state.issue = task.issue;
        if let Some((pr, _)) = explicit_pr {
            state.explicit_prs.insert(pr);
        }
        let writer_heads = match update(&mut state) {
            Ok(heads) => heads,
            Err(why) => return Ok(Err(why)),
        };
        let prs = state.publish_prs();
        if put(hub, &tkey, doc.as_ref(), json!(state)).await? {
            break (prs, writer_heads);
        }
    };
    if let Some((pr, link_place)) = explicit_pr {
        let more = link_explicit_pr(hub, &task.repo, pr, task.issue, link_place).await?;
        all_prs.extend(more);
    }
    let head_linked = link_writer_heads(hub, task, &writer_heads).await?;
    all_prs.extend(head_linked);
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
            control_seat,
            turn,
            end,
            folded,
        } => {
            let pending_runs = if let Some(seat) = control_seat {
                let target = ControlTarget::Task {
                    repo: task.repo.clone(),
                    issue: task.issue,
                    pr: *pr,
                };
                match set_control_target(hub, seat, turn, folded.place, &target).await? {
                    Ok(runs) => runs,
                    Err(why) => return Ok(Err(why)),
                }
            } else {
                BTreeMap::new()
            };
            let explicit_pr = pr.map(|pr| (pr, folded.place));
            apply_task_update(hub, task, explicit_pr, |state| {
                let mut writer_heads = Vec::new();
                if let Some(sha) = &end.written_head {
                    writer_heads.push((sha.clone(), end.place));
                }
                let matched = state.round_ends.get(&end.event_id).cloned();
                let entry = state.turns.entry(turn.clone()).or_default();
                entry.apply_end(end);
                for (eid, run) in &pending_runs {
                    entry.record_run(eid, run);
                }
                if let Some(re) = matched
                    && end.can_write
                    && end.start_head.as_deref() != Some(re.end_head.as_str())
                {
                    let meta = RoundEndMeta {
                        head: re.end_head.clone(),
                        folded: re.folded.clone(),
                    };
                    entry.apply_round_end(&meta);
                    writer_heads.push((re.end_head, re.folded.place));
                }
                Ok(writer_heads)
            })
            .await
        }
        What::TaskHead {
            task,
            turn,
            from_turn,
            head,
            folded,
        } => {
            apply_task_update(hub, task, None, |state| {
                let info = RoundEndInfo {
                    turn: turn.clone(),
                    end_head: head.clone(),
                    folded: folded.clone(),
                };
                state
                    .round_ends
                    .entry(from_turn.clone())
                    .and_modify(|held| {
                        if info.folded.place < held.folded.place {
                            *held = info.clone();
                        }
                    })
                    .or_insert(info);
                let mut writer_heads = Vec::new();
                if let Some(entry) = state.turns.get_mut(turn)
                    && let Some(end) = &entry.end
                    && end.event_id == *from_turn
                    && end.can_write
                    && end.start_head.as_deref() != Some(head.as_str())
                {
                    let meta = RoundEndMeta {
                        head: head.clone(),
                        folded: folded.clone(),
                    };
                    entry.apply_round_end(&meta);
                    writer_heads.push((head.clone(), folded.place));
                }
                Ok(writer_heads)
            })
            .await
        }
        What::DirectTurn {
            repo,
            pr,
            control_seat,
            turn,
            end,
            folded,
        } => {
            let pending_runs = if let Some(seat) = control_seat {
                let target = ControlTarget::Pr {
                    repo: repo.clone(),
                    pr: *pr,
                };
                match set_control_target(hub, seat, turn, folded.place, &target).await? {
                    Ok(runs) => runs,
                    Err(why) => return Ok(Err(why)),
                }
            } else {
                BTreeMap::new()
            };
            apply_pr_update(hub, repo, *pr, |state| {
                let entry = state.direct_turns.entry(turn.clone()).or_default();
                entry.apply_end(end);
                for (eid, run) in &pending_runs {
                    entry.record_run(eid, run);
                }
                Ok(())
            })
            .await
        }
        What::TaskRun {
            task,
            turn,
            run,
            folded,
        } => {
            let tkey = task_state_name(&task.repo, task.issue)?;
            let accepted = loop {
                let (doc, mut state) = load::<TaskCostState>(hub, &tkey).await?;
                state.repo = task.repo.clone();
                state.issue = task.issue;
                let entry = state.turns.entry(turn.clone()).or_default();
                let accepted = entry.record_run(&folded.id, run);
                let retained = entry.retained();
                let mut displaced_prs = Vec::new();
                for (eid, info) in &entry.runs {
                    let Some(run_pr) = info.pr else {
                        continue;
                    };
                    state.past_run_prs.insert(run_pr);
                    if retained.contains_key(eid) {
                        state.run_explicit_prs.insert(eid.clone(), run_pr);
                    } else {
                        state.run_explicit_prs.remove(eid);
                        displaced_prs.push(run_pr);
                    }
                }
                for run_pr in displaced_prs {
                    if !state.has_active_pr(run_pr) {
                        state.pr_heads.remove(&run_pr);
                    }
                }
                if put(hub, &tkey, doc.as_ref(), json!(state)).await? {
                    break accepted;
                }
            };
            if !accepted {
                if run.pr.is_some() {
                    let _ = reconcile_task_turn_run_links(hub, task, turn).await?;
                }
                return Ok(Err("the tokens are too many to count".into()));
            }
            reconcile_task_turn_run_links(hub, task, turn).await
        }
        What::ControlRun {
            seat,
            target,
            turn,
            run,
            folded,
        } => {
            let tgt = target.as_ref();
            let res = record_control_run(hub, seat, turn, &folded.id, run, tgt).await?;
            let resolved = match res {
                Ok(Some(resolved)) => resolved,
                Ok(None) => return Ok(Ok(())),
                Err(why) => return Ok(Err(why)),
            };
            match resolved {
                (ControlTarget::Pr { repo, pr }, runs) => {
                    apply_pr_update(hub, &repo, pr, |state| {
                        let entry = state.direct_turns.entry(turn.clone()).or_default();
                        for (eid, info) in &runs {
                            entry.record_run(eid, info);
                        }
                        Ok(())
                    })
                    .await
                }
                (ControlTarget::Task { repo, issue, pr }, runs) => {
                    let task = Task { repo, issue };
                    let explicit_pr = pr.map(|pr| (pr, folded.place));
                    apply_task_update(hub, &task, explicit_pr, |state| {
                        let entry = state.turns.entry(turn.clone()).or_default();
                        for (eid, info) in &runs {
                            entry.record_run(eid, info);
                        }
                        Ok(Vec::new())
                    })
                    .await
                }
            }
        }
        What::PrEvent {
            repo,
            pr,
            issue,
            head,
            folded,
        } => {
            let head_tasks = if let Some(sha) = head {
                record_branch_head(hub, repo, sha, *pr, folded.place).await?
            } else {
                BTreeMap::new()
            };
            apply_pr_update(hub, repo, *pr, |state| {
                if let Some(sha) = head {
                    state.heads.insert(sha.clone());
                }
                if let Some(issue) = *issue {
                    state.link_explicit_task(issue, folded.place);
                }
                for (&task_issue, &task_place) in &head_tasks {
                    state.link_inferred_task(task_issue, folded.place.max(task_place));
                }
                state
                    .pr_events
                    .entry(folded.id.clone())
                    .or_insert_with(|| folded.clone());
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
                let head_tasks =
                    record_branch_head(hub, repo, &member.head, member.pr, folded.place).await?;
                let applied = apply_pr_update(hub, repo, member.pr, |state| {
                    state.heads.insert(member.head.clone());
                    if let Some(issue) = member.issue {
                        state.link_explicit_task(issue, folded.place);
                    }
                    for (&task_issue, &task_place) in &head_tasks {
                        state.link_inferred_task(task_issue, folded.place.max(task_place));
                    }
                    state
                        .receipts
                        .entry(folded.id.clone())
                        .or_insert_with(|| folded.clone());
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
                    state
                        .direct_escaped
                        .entry(folded.id.clone())
                        .or_insert_with(|| folded.clone());
                    Ok(())
                })
                .await;
            }
            if let Some(sha) = head {
                record_escaped_head(hub, repo, sha, folded).await?;
                return sync_head_escapes(hub, repo, sha).await;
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
            let head_tasks = record_landed_head(hub, repo, head, *pr, folded.place, false).await?;
            let mc = &landed.merge_commit;
            let _ = record_landed_head(hub, repo, mc, *pr, folded.place, true).await?;
            let applied = apply_pr_update(hub, repo, *pr, |state| {
                state.heads.insert(head.clone());
                if let Some(issue) = *issue {
                    state.link_explicit_task(issue, folded.place);
                }
                for (&task_issue, &task_place) in &head_tasks {
                    state.link_inferred_task(task_issue, folded.place.max(task_place));
                }
                let new = state
                    .landed
                    .as_ref()
                    .is_none_or(|held| landed.place < held.place);
                if new {
                    state.landed = Some(landed.clone());
                }
                Ok(())
            })
            .await?;
            if let Err(why) = applied {
                return Ok(Err(why));
            }
            if let Err(why) = sync_head_escapes(hub, repo, head).await? {
                return Ok(Err(why));
            }
            sync_head_escapes(hub, repo, mc).await
        }
    }
}

/// Legacy writers do not leave markers. Compare names only, excluding PRs
/// with permanent evidence. A run link and a head-only escape can disappear,
/// so neither can certify that a projection will stay nonempty.
async fn settle_unmarked(hub: &dyn Hub) -> Result<()> {
    const PUBLIC: &str = "doc.usage.cost.";
    const PERMANENT: &str = "doc.usage.cost-permanent.";
    let permanent: BTreeSet<_> = hub.doc_keys(PERMANENT).await?.into_iter().collect();
    for output in hub.doc_keys(PUBLIC).await? {
        let Some(suffix) = output.strip_prefix(PUBLIC) else {
            continue;
        };
        let proof = format!("{PERMANENT}{suffix}");
        if permanent.contains(&proof) {
            continue;
        }
        let key = format!("{PR_STATE_PREFIX}{suffix}");
        let Some(doc) = hub.doc_get(&key).await? else {
            continue;
        };
        let Ok(state) = serde_json::from_value::<PrState>(doc.value) else {
            tracing::warn!(key, "skipping an unreadable cost-pr state during settle");
            continue;
        };
        if state.repo.is_empty() || pr_state_name(&state.repo, state.pr)? != key {
            continue;
        }
        if !state.pr_events.is_empty()
            || !state.receipts.is_empty()
            || !state.direct_escaped.is_empty()
            || state.landed.is_some()
            || !state.explicit_tasks.is_empty()
            || !state.inferred_tasks.is_empty()
        {
            match hub.doc_create(&proof, json!(true)).await {
                Ok(_) | Err(HubError::Conflict { .. }) => {}
                Err(e) => return Err(e.into()),
            }
        } else if may_be_empty(&state) {
            publish_pr(hub, &state.repo, state.pr)
                .await?
                .map_err(anyhow::Error::msg)?;
        }
    }
    Ok(())
}

pub async fn settle_pending(hub: &dyn Hub) -> Result<()> {
    for name in hub.doc_keys(PENDING).await? {
        let Some(doc) = hub.doc_get(&name).await? else {
            continue;
        };
        let (repo, pr): (String, u64) = serde_json::from_value(doc.value)?;
        let (_, state) = load::<PrState>(hub, &pr_state_name(&repo, pr)?).await?;
        if !state.repo.is_empty() && may_be_empty(&state) {
            // A create can be in flight even after another publisher deleted
            // the output. Only its writer can retire this marker while absent.
            if hub.doc_get(&cost_doc_name(&repo, pr)?).await?.is_none() {
                continue;
            }
            publish_pr(hub, &repo, pr)
                .await?
                .map_err(anyhow::Error::msg)?;
        }
        Pending {
            name,
            revision: doc.revision,
        }
        .clear(hub)
        .await?;
    }
    // Also covers a late create after its snapshot looked nonempty above.
    settle_unmarked(hub).await
}

/// Once: count the events that the hub still has from before usage folded `doc.usage.cost`,
/// as [`crate::task::count_history`] and [`crate::seat::count_history`] do. The marker is
/// written last, so a stop on the way starts it over and counts nothing twice.
pub async fn count_history(hub: &dyn Hub) -> Result<()> {
    crate::store::count_history(
        hub,
        HISTORY,
        &[RUN, TURN, RECEIPT, ESCAPED, LANDED, PR],
        read,
        |change| async move { count(hub, &change).await },
    )
    .await
}
