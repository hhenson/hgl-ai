//! Ordered items attached to an existing task. Observation reads Forge and the landing log.

mod dispatch;
mod evidence;
mod intent;
pub mod responder;

use std::collections::BTreeSet;

use chrono::{DateTime, Utc};
use hgl_ai_bus::{Bus, BusError, StateEntry};
use hgl_ai_proto::{SEQUENCE_PREFIX, Seat, TaskKey, TreeRecord, check_head, repo_key, utc_stamp};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::forge::closing::{ClosingKind, branch_task_issue, find_closing_matches};
use crate::forge::{Forge, IssueRef, PullIdentity};
use crate::{Result, Settings, invalid, state};

pub use dispatch::{Assignment, Block, Dispatch, Verdict};
pub use evidence::{LandingProof, Observation, reconcile};
pub use intent::{Delivery, Intent, Start};
pub use responder::{Outcome, Recorded, Reported};

#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Item {
    pub id: String,
    pub instructions: String,
    /// Additional issues or pull requests in the parent repository for owner-question checks.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub related_issues: Vec<u64>,
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Priority {
    pub level: String,
    pub source: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Plan {
    pub seat: Seat,
    pub priority: Priority,
    pub items: Vec<Item>,
}

impl Plan {
    fn check(&self) -> Result<()> {
        if self.seat.is_reserved()
            || !valid_id(&self.priority.level)
            || !valid_text(&self.priority.source, 1024)
            || self.items.is_empty()
            || self.items.len() > 128
        {
            return Err(invalid(
                "expected an assigned seat, a priority level and source, and 1–128 items",
            ));
        }
        let mut ids = BTreeSet::new();
        for item in &self.items {
            if !valid_id(&item.id) || !valid_text(&item.instructions, 4096) {
                return Err(invalid("each item needs a stable ID and instructions"));
            }
            if !ids.insert(&item.id) {
                return Err(invalid("duplicate sequence item ID"));
            }
            if item.related_issues.len() > 32 || item.related_issues.contains(&0) {
                return Err(invalid(
                    "expected up to 32 nonzero related issue or pull request numbers",
                ));
            }
        }
        Ok(())
    }
}

fn valid_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 64
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"_.-".contains(&b))
}

fn valid_text(text: &str, max: usize) -> bool {
    !text.trim().is_empty()
        && text.len() <= max
        && !text
            .chars()
            .any(|ch| ch.is_control() && !matches!(ch, '\n' | '\t' | '\r'))
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
pub struct Binding {
    pub pr: u64,
    pub head: String,
}

impl Binding {
    fn check(&self, task: &TaskKey) -> Result<()> {
        if self.pr == 0 || self.pr == task.issue || check_head(&self.head).is_err() {
            return Err(invalid(
                "expected a separate pull request number and its full 40-hex head",
            ));
        }
        Ok(())
    }
}

const VERSION: u8 = 1;

fn first_generation() -> u64 {
    1
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
struct Sequence {
    version: u8,
    task: TaskKey,
    plan: Plan,
    /// Completed prefix in plan order. A successor adoption or claim records the outgoing proof.
    completed: Vec<LandingProof>,
    binding: Option<Binding>,
    /// Advances when the assigned seat changes, so a start for another seat has a new ID.
    #[serde(default = "first_generation")]
    generation: u64,
    /// The coordinator responder starts successors only when switched on for this sequence.
    #[serde(default)]
    responder: bool,
    /// The automatic or manual start of the current item, claimed with its predecessor's proof.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    intent: Option<Intent>,
}

impl Sequence {
    fn check(&self, task: &TaskKey) -> Result<()> {
        self.plan.check()?;
        if self.version != VERSION
            || &self.task != task
            || self.generation == 0
            || self.completed.len() >= self.plan.items.len()
            || (!self.completed.is_empty() && self.binding.is_none() && self.intent.is_none())
        {
            return Err(invalid("invalid task sequence record"));
        }
        if let Some(intent) = &self.intent {
            intent.check()?;
            if self.completed.is_empty()
                || intent.item != self.plan.items[self.completed.len()].id
                || intent.generation > self.generation
            {
                return Err(invalid("invalid task sequence record"));
            }
        }
        let mut prs = BTreeSet::new();
        for proof in &self.completed {
            proof.check(task)?;
            if !prs.insert(proof.binding.pr) {
                return Err(invalid("a pull request belongs to more than one item"));
            }
        }
        if let Some(binding) = &self.binding {
            binding.check(task)?;
            if !prs.insert(binding.pr) {
                return Err(invalid("a pull request belongs to more than one item"));
            }
        }
        Ok(())
    }
}

/// The explicit priority a registered sequence records for its task (hgl-ai#1467). Only
/// the controller, the console and the coordinator write sequences.
pub fn recorded_priority(task: &TaskKey, value: &str) -> Result<Priority> {
    let sequence: Sequence =
        serde_json::from_str(value).map_err(|_| invalid("invalid task sequence record"))?;
    sequence.check(task)?;
    Ok(sequence.plan.priority)
}

/// One key per task, including repositories whose names would exceed the KV key limit.
pub fn key(task: &TaskKey) -> String {
    format!("{SEQUENCE_PREFIX}{}", digest(task))
}

fn digest(task: &TaskKey) -> String {
    let digest = Sha256::digest(format!("{}#{}", repo_key(&task.repo), task.issue));
    hex::encode(&digest[..20])
}

fn lease_name(task: &TaskKey) -> String {
    format!("sequence-start.{}", digest(task))
}

enum StartEdit {
    Transfer(Plan),
    RetryAmbiguous,
    /// Already validated at the revision rechecked under the lease.
    Bind {
        binding: Binding,
        completed: Vec<LandingProof>,
    },
}

#[derive(Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Phase {
    Unbound,
    Waiting,
    WaitingForConfirmation,
    Due,
    Complete,
    ParentClosed,
    ParentUnavailable,
}

#[derive(Debug, PartialEq, Eq, Serialize)]
pub struct Status {
    pub task: TaskKey,
    pub revision: u64,
    pub seat: Seat,
    pub priority: Priority,
    pub current: Item,
    pub binding: Option<Binding>,
    pub next_due: Option<Item>,
    pub phase: Phase,
    pub evidence: Option<Observation>,
    pub dispatch: Dispatch,
    pub responder: bool,
    pub generation: u64,
    pub intent: Option<Intent>,
    /// The blockers the responder last persisted and reported, if any.
    pub recorded: Option<Recorded>,
    /// A dispatch hold covering the assigned seat, which also suppresses the idle
    /// priority-seat exception (hgl-ai#1467).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hold: Option<String>,
}

/// The existing Forge and hub ports for one parent task.
pub struct TaskSequence<'a, F> {
    pub bus: &'a Bus,
    pub forge: &'a F,
    pub task: &'a TaskKey,
    pub full_repo: &'a str,
    pub target_branch: &'a str,
    pub branch_prefix: &'a str,
}

impl<F: Forge> TaskSequence<'_, F> {
    fn decode(&self, entry: StateEntry) -> Result<Sequence> {
        let sequence: Sequence = serde_json::from_str(&entry.value)
            .map_err(|_| invalid("invalid task sequence record"))?;
        sequence.check(self.task)?;
        Ok(sequence)
    }

    async fn edit_at(&self, expected: u64) -> Result<Option<Sequence>> {
        let (entry, revision) = self.bus.state_last(&key(self.task)).await?;
        if revision != expected {
            return Err(BusError::Conflict {
                key: key(self.task),
                expected,
            }
            .into());
        }
        entry.map(|entry| self.decode(entry)).transpose()
    }

    async fn save(&self, sequence: &Sequence, revision: u64) -> Result<u64> {
        sequence.check(self.task)?;
        let value = serde_json::to_string(sequence).expect("task sequence encodes");
        Ok(self
            .bus
            .state_replace(&key(self.task), &value, revision)
            .await?)
    }

    async fn parent_open(&self) -> Result<bool> {
        Ok(self
            .forge
            .issue(&self.task.repo, self.task.issue)
            .await?
            .is_some_and(|issue| {
                issue.number == self.task.issue && !issue.is_pull_request && issue.state == "open"
            }))
    }

    async fn assignment(&self, seat: &Seat) -> Result<Vec<TreeRecord>> {
        if !self.parent_open().await? {
            return Err(invalid("sequence edits require an open parent issue"));
        }
        let trees = self.bus.trees_strict().await?;
        if state::current_implementor(&trees, &self.task.repo, self.task.issue)
            .is_none_or(|tree| &tree.seat != seat)
        {
            return Err(invalid(
                "the seat must hold the parent task's current implementor tree",
            ));
        }
        Ok(trees)
    }

    /// Register or edit a plan. Any prefix already bound to work keeps its IDs and order.
    pub async fn register(&self, revision: u64, plan: Plan) -> Result<u64> {
        plan.check()?;
        let held = self.edit_at(revision).await?;
        self.assignment(&plan.seat).await?;
        let sequence = match held {
            None => Sequence {
                version: VERSION,
                task: self.task.clone(),
                plan,
                completed: Vec::new(),
                binding: None,
                generation: first_generation(),
                responder: false,
                intent: None,
            },
            Some(mut sequence) => {
                let started = sequence.completed.len()
                    + usize::from(sequence.binding.is_some() || sequence.intent.is_some());
                if !plan.items.starts_with(&sequence.plan.items[..started]) {
                    return Err(invalid("cannot change or reorder started sequence items"));
                }
                if let Some(binding) = &sequence.binding
                    && started == sequence.plan.items.len()
                    && plan.items.len() > started
                {
                    let pull = self
                        .forge
                        .pull_identity(&self.task.repo, binding.pr)
                        .await?;
                    self.keep_parent_open(&pull)?;
                }
                if sequence.plan.seat != plan.seat {
                    return self.edit_start(revision, StartEdit::Transfer(plan)).await;
                }
                sequence.plan = plan;
                sequence
            }
        };
        self.save(&sequence, revision).await
    }

    /// Switch the coordinator responder for this sequence after reconciling the current item.
    /// Switching on also releases an ambiguous start for one fresh, reconciled attempt.
    pub async fn switch(&self, revision: u64, on: bool) -> Result<u64> {
        let mut sequence = self
            .edit_at(revision)
            .await?
            .ok_or_else(|| invalid("register the sequence first"))?;
        if on {
            let trees = self.assignment(&sequence.plan.seat).await?;
            if let Some(binding) = &sequence.binding {
                let pull = self
                    .forge
                    .pull_identity(&self.task.repo, binding.pr)
                    .await?;
                self.check_pull_task(&pull, &trees)?;
                if let Observation::Unconfirmed { reason } =
                    self.reconcile(binding, &pull, &self.log().await?)
                {
                    return Err(invalid(reason));
                }
            }
            if sequence
                .intent
                .as_ref()
                .is_some_and(|i| matches!(i.delivery, Delivery::Ambiguous { .. }))
            {
                return self.edit_start(revision, StartEdit::RetryAmbiguous).await;
            }
        }
        sequence.responder = on;
        self.save(&sequence, revision).await
    }

    /// A CAS alone cannot stop a responder that has already read the old message ID
    /// from publishing it. Hold its lease from reconciliation through the edit.
    async fn edit_start(&self, revision: u64, edit: StartEdit) -> Result<u64> {
        let mut lease = self
            .bus
            .lock_acquire(&lease_name(self.task), "sequence edit")
            .await?;
        let result = async {
            let mut sequence = self
                .edit_at(revision)
                .await?
                .ok_or_else(|| invalid("register the sequence first"))?;
            if let Some(intent) = sequence.intent.as_mut()
                && intent.outstanding()
            {
                intent.delivery = intent.reconcile_delivery(self.bus, &mut lease).await?;
            }
            let retry = matches!(edit, StartEdit::RetryAmbiguous);
            match edit {
                StartEdit::Bind { binding, completed } => {
                    sequence.binding = Some(binding);
                    // Older writers could bind without retiring a start.
                    // A successor adoption must close that reservation too.
                    sequence.intent = sequence
                        .intent
                        .filter(|_| completed.len() == sequence.completed.len())
                        .and_then(Intent::confirmed_publication);
                    sequence.completed = completed;
                    lease.refresh().await?;
                    return self.save(&sequence, revision).await;
                }
                StartEdit::Transfer(plan) => sequence.plan = plan,
                StartEdit::RetryAmbiguous => sequence.responder = true,
            }
            sequence.generation += 1;
            self.observe_start(&mut sequence, Utc::now()).await?;
            // Only an explicit retry can release a start outside retention.
            if let Some(intent) = sequence.intent.as_mut()
                && (intent.delivery == Delivery::Claimed || (retry && intent.outstanding()))
            {
                intent.recipient = sequence.plan.seat.clone();
                // Both edits require the destination's live implementor tree.
                // Its bridge would drop a second assignment as a duplicate.
                intent.start = Start::Note;
                intent.generation = sequence.generation;
                intent.message_id = intent::message_id(
                    &digest(self.task),
                    intent.generation,
                    &intent.item,
                    &intent.recipient,
                );
                intent.claimed_at = utc_stamp(intent::hub_time(&mut lease).await?);
                intent.hub_claim = true;
                intent.delivery = Delivery::Claimed;
            }
            lease.refresh().await?;
            self.save(&sequence, revision).await
        }
        .await;
        if let Err(e) = lease.release().await {
            tracing::warn!(task = %self.task, "releasing the sequence lease: {e}");
        }
        result
    }

    fn keep_parent_open(&self, pull: &PullIdentity) -> Result<()> {
        let parent = IssueRef::new(self.full_repo, self.task.issue);
        if [&pull.pr.title, &pull.pr.body]
            .into_iter()
            .flat_map(|text| find_closing_matches(self.full_repo, text))
            .any(|m| m.issue == parent && m.kind == ClosingKind::Close)
        {
            return Err(invalid(
                "an intermediate pull request must leave the parent issue open",
            ));
        }
        Ok(())
    }

    fn check_pull_task(&self, pull: &PullIdentity, trees: &[TreeRecord]) -> Result<()> {
        let matches = match branch_task_issue(
            self.full_repo,
            &pull.pr.branch,
            self.branch_prefix,
            pull.pr.head_repo.as_deref(),
        ) {
            Some(issue) => issue.number == self.task.issue,
            None => {
                pull.pr.head_is_on(self.full_repo)
                    && state::current_trees(trees, &self.task.repo, self.task.issue)
                        .iter()
                        .any(|tree| tree.branch.as_deref() == Some(pull.pr.branch.as_str()))
                    && !trees.iter().any(|tree| {
                        !tree.review
                            && tree.task.repo == self.task.repo
                            && tree.task != *self.task
                            && tree.branch.as_deref() == Some(pull.pr.branch.as_str())
                    })
            }
        };
        if !matches {
            return Err(invalid(
                "the pull request branch must identify the parent or match its current tree",
            ));
        }
        Ok(())
    }

    async fn log(&self) -> Result<String> {
        Ok(self
            .bus
            .state_get(state::KEY_LANDED)
            .await?
            .map(|e| e.value)
            .unwrap_or_default())
    }

    fn reconcile(&self, binding: &Binding, pull: &PullIdentity, log: &str) -> Observation {
        reconcile(
            &self.task.repo,
            self.full_repo,
            self.target_branch,
            binding,
            pull,
            log,
        )
    }

    /// Bind the current item, refresh its open PR's head, or adopt the immediate successor.
    /// A successor adoption records the predecessor's proof and new binding in one CAS.
    pub async fn bind(&self, revision: u64, item: &str, binding: Binding) -> Result<u64> {
        let mut sequence = self
            .edit_at(revision)
            .await?
            .ok_or_else(|| invalid("register the sequence first"))?;
        let outstanding = sequence.intent.as_ref().is_some_and(Intent::outstanding);
        self.prepare_binding(&mut sequence, item, binding).await?;
        if outstanding {
            let edit = StartEdit::Bind {
                binding: sequence.binding.expect("prepared binding"),
                completed: sequence.completed,
            };
            return self.edit_start(revision, edit).await;
        }
        self.save(&sequence, revision).await
    }

    /// Validate an adoption against the plan that will be committed with it.
    async fn prepare_binding(
        &self,
        sequence: &mut Sequence,
        item: &str,
        mut binding: Binding,
    ) -> Result<()> {
        binding.check(self.task)?;
        binding.head.make_ascii_lowercase();
        let current = sequence.completed.len();
        let next = item != sequence.plan.items[current].id;
        if next
            && sequence
                .plan
                .items
                .get(current + 1)
                .is_none_or(|i| i.id != item)
        {
            return Err(invalid(
                "only the current item or its immediate successor can be bound",
            ));
        }
        if sequence
            .completed
            .iter()
            .any(|proof| proof.binding.pr == binding.pr)
        {
            return Err(invalid("a completed pull request cannot be bound again"));
        }
        let trees = self.assignment(&sequence.plan.seat).await?;
        let pull = self
            .forge
            .pull_identity(&self.task.repo, binding.pr)
            .await?;
        self.check_pull_task(&pull, &trees)?;
        let previous = if next {
            let held = sequence
                .binding
                .as_ref()
                .ok_or_else(|| invalid("bind the current item first"))?;
            if held.pr == binding.pr {
                return Err(invalid("a pull request cannot move to another item"));
            }
            Some((
                held,
                self.forge.pull_identity(&self.task.repo, held.pr).await?,
            ))
        } else {
            if sequence
                .binding
                .as_ref()
                .is_some_and(|held| held.pr != binding.pr)
            {
                return Err(invalid("a bound pull request cannot be replaced"));
            }
            None
        };
        let log = self.log().await?;
        if let Some((held, previous)) = previous {
            let Observation::Confirmed(proof) = self.reconcile(held, &previous, &log) else {
                return Err(invalid(
                    "the current item is still waiting for landing confirmation",
                ));
            };
            sequence.completed.push(proof);
            // The same CAS as a responder claim: whichever lands first starts the item.
            sequence.intent = None;
        }
        match self.reconcile(&binding, &pull, &log) {
            Observation::Confirmed(_)
                if !next
                    && sequence
                        .binding
                        .as_ref()
                        .is_some_and(|held| held != &binding) =>
            {
                return Err(invalid(
                    "refresh a bound head while its pull request is open",
                ));
            }
            Observation::Open | Observation::Confirmed(_) => {}
            Observation::Unconfirmed { reason } => return Err(invalid(reason)),
        }
        if sequence.completed.len() + 1 < sequence.plan.items.len() {
            self.keep_parent_open(&pull)?;
        }
        sequence.binding = Some(binding);
        Ok(())
    }

    /// Read-only. A confirmed item stays current until an explicit successor adoption.
    pub async fn status(
        &self,
        settings: &Settings,
        now: impl Fn() -> DateTime<Utc>,
    ) -> Result<Option<Status>> {
        let Some(entry) = self.bus.state_get(&key(self.task)).await? else {
            return Ok(None);
        };
        let revision = entry.revision;
        let registered_at = DateTime::from_timestamp(entry.created, 0).unwrap_or_else(&now);
        let sequence = self.decode(entry)?;
        let index = sequence.completed.len();
        let current = &sequence.plan.items[index];
        let next = sequence.plan.items.get(index + 1);
        let mut branch = None;
        let evidence = match &sequence.binding {
            Some(binding) => match self.forge.pull_identity(&self.task.repo, binding.pr).await {
                Ok(pull) => {
                    branch = Some(pull.pr.branch.clone());
                    Some(match self.log().await {
                        Ok(log) => self.reconcile(binding, &pull, &log),
                        Err(_) => Observation::Unconfirmed {
                            reason: "could not read landed.log",
                        },
                    })
                }
                Err(_) => Some(Observation::Unconfirmed {
                    reason: "could not verify the pull request on Forge",
                }),
            },
            None => None,
        };
        let blocked = |item, code, reference, detail, clears| {
            Dispatch::new(
                item,
                Verdict::Blocked {
                    reasons: vec![Block::new(
                        code,
                        reference,
                        utc_stamp(registered_at),
                        detail,
                        clears,
                    )],
                },
            )
        };
        let (phase, dispatch) = if matches!(evidence, Some(Observation::Confirmed(_)))
            && next.is_none()
        {
            (Phase::Complete, Dispatch::new(current, Verdict::Complete))
        } else {
            match self.forge.issue(&self.task.repo, self.task.issue).await {
                Ok(Some(parent))
                    if parent.number == self.task.issue
                        && !parent.is_pull_request
                        && matches!(parent.state.as_str(), "open" | "closed") =>
                {
                    match (&evidence, parent.state.as_str()) {
                        (_, "closed") => (
                            Phase::ParentClosed,
                            Dispatch::new(current, Verdict::Complete),
                        ),
                        (Some(Observation::Confirmed(proof)), "open") => {
                            let item = next.expect("the final confirmed item is complete");
                            let mut dispatch = self
                                .due_dispatch(
                                    settings,
                                    now,
                                    &sequence.plan.seat,
                                    item,
                                    proof,
                                    branch.as_deref(),
                                )
                                .await;
                            if !matches!(self.bus.state_get(&key(self.task)).await, Ok(Some(entry)) if entry.revision == revision)
                            {
                                dispatch = blocked(
                                    item,
                                    "sequence_changed",
                                    key(self.task),
                                    "sequence changed or became unreadable during evaluation",
                                    "read the current sequence and recheck dispatch",
                                );
                            }
                            (Phase::Due, dispatch)
                        }
                        (Some(Observation::Open), "open") => (
                            Phase::Waiting,
                            blocked(
                                current,
                                "current_item_open",
                                format!(
                                    "PR #{}",
                                    sequence.binding.as_ref().expect("open bound PR").pr
                                ),
                                "current item has an open pull request",
                                "wait for its confirmed landing",
                            ),
                        ),
                        (Some(Observation::Unconfirmed { reason }), "open") => (
                            Phase::WaitingForConfirmation,
                            blocked(
                                current,
                                "landing_unconfirmed",
                                format!(
                                    "PR #{}",
                                    sequence.binding.as_ref().expect("unconfirmed bound PR").pr
                                ),
                                *reason,
                                "reconcile the bound pull request and landed.log",
                            ),
                        ),
                        (None, "open") => (
                            Phase::Unbound,
                            blocked(
                                current,
                                "item_unbound",
                                key(self.task),
                                "current item has no pull request binding",
                                "bind the current item's pull request",
                            ),
                        ),
                        _ => unreachable!("Forge parent state checked above"),
                    }
                }
                _ => (
                    Phase::ParentUnavailable,
                    blocked(
                        next.filter(|_| matches!(evidence, Some(Observation::Confirmed(_))))
                            .unwrap_or(current),
                        "record_unavailable",
                        format!("{}#{}", self.task.repo, self.task.issue),
                        "could not verify the parent issue",
                        "restore the authoritative parent issue and recheck",
                    ),
                ),
            }
        };
        let next_due = if phase == Phase::Due {
            next.cloned()
        } else {
            None
        };
        let recorded = responder::recorded(self.bus, self.task).await?;
        // Boxed: the responder awaits this future deep in its own (hgl-ai#1467).
        let hold = Box::pin(self.covering_hold(settings, &sequence.plan.seat)).await;
        Ok(Some(Status {
            task: sequence.task,
            revision,
            seat: sequence.plan.seat,
            priority: sequence.plan.priority,
            current: current.clone(),
            binding: sequence.binding,
            next_due,
            phase,
            evidence,
            dispatch,
            responder: sequence.responder,
            generation: sequence.generation,
            intent: sequence.intent,
            recorded,
            hold,
        }))
    }
}
