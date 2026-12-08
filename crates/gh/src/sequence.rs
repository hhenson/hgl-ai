//! Ordered items attached to an existing task. Observation reads Forge and the landing log.

mod evidence;

use std::collections::BTreeSet;

use hgl_ai_bus::{Bus, BusError, StateEntry};
use hgl_ai_proto::{SEQUENCE_PREFIX, Seat, TaskKey, TreeRecord, check_head, repo_key};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::forge::closing::{ClosingKind, branch_task_issue, find_closing_matches};
use crate::forge::{Forge, IssueRef, PullIdentity};
use crate::{Result, invalid, state};

pub use evidence::{LandingProof, Observation, reconcile};

#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Item {
    pub id: String,
    pub instructions: String,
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

#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
struct Sequence {
    version: u8,
    task: TaskKey,
    plan: Plan,
    /// Completed prefix in plan order. A successor adoption records the outgoing proof.
    completed: Vec<LandingProof>,
    binding: Option<Binding>,
}

impl Sequence {
    fn check(&self, task: &TaskKey) -> Result<()> {
        self.plan.check()?;
        if self.version != VERSION
            || &self.task != task
            || self.completed.len() >= self.plan.items.len()
            || (!self.completed.is_empty() && self.binding.is_none())
        {
            return Err(invalid("invalid task sequence record"));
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

/// One key per task, including repositories whose names would exceed the KV key limit.
pub fn key(task: &TaskKey) -> String {
    let digest = Sha256::digest(format!("{}#{}", repo_key(&task.repo), task.issue));
    format!("{SEQUENCE_PREFIX}{}", hex::encode(&digest[..20]))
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
            },
            Some(mut sequence) => {
                let started = sequence.completed.len() + usize::from(sequence.binding.is_some());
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
                sequence.plan = plan;
                sequence
            }
        };
        self.save(&sequence, revision).await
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
    pub async fn bind(&self, revision: u64, item: &str, mut binding: Binding) -> Result<u64> {
        binding.check(self.task)?;
        binding.head.make_ascii_lowercase();
        let mut sequence = self
            .edit_at(revision)
            .await?
            .ok_or_else(|| invalid("register the sequence first"))?;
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
        }
        match self.reconcile(&binding, &pull, &log) {
            Observation::Open => (),
            Observation::Confirmed(_)
                if next
                    || sequence
                        .binding
                        .as_ref()
                        .is_none_or(|held| held == &binding) =>
            {
                ()
            }
            Observation::Confirmed(_) => {
                return Err(invalid(
                    "refresh a bound head while its pull request is open",
                ));
            }
            Observation::Unconfirmed { reason } => return Err(invalid(reason)),
        }
        if sequence.completed.len() + 1 < sequence.plan.items.len() {
            self.keep_parent_open(&pull)?;
        }
        sequence.binding = Some(binding);
        self.save(&sequence, revision).await
    }

    /// Read-only. A confirmed item stays current until an explicit successor adoption.
    pub async fn status(&self) -> Result<Option<Status>> {
        let Some(entry) = self.bus.state_get(&key(self.task)).await? else {
            return Ok(None);
        };
        let revision = entry.revision;
        let sequence = self.decode(entry)?;
        let current = sequence.completed.len();
        let evidence = match &sequence.binding {
            Some(binding) => match self.forge.pull_identity(&self.task.repo, binding.pr).await {
                Ok(pull) => Some(self.reconcile(binding, &pull, &self.log().await?)),
                Err(_) => Some(Observation::Unconfirmed {
                    reason: "could not verify the pull request on Forge",
                }),
            },
            None => None,
        };
        let next = sequence.plan.items.get(current + 1);
        let phase = match &evidence {
            Some(Observation::Confirmed(_)) if next.is_none() => Phase::Complete,
            _ if !self.parent_open().await? => Phase::ParentClosed,
            Some(Observation::Confirmed(_)) => Phase::Due,
            Some(Observation::Open) => Phase::Waiting,
            Some(Observation::Unconfirmed { .. }) => Phase::WaitingForConfirmation,
            None => Phase::Unbound,
        };
        let next_due = if phase == Phase::Due {
            next.cloned()
        } else {
            None
        };
        Ok(Some(Status {
            task: sequence.task,
            revision,
            seat: sequence.plan.seat,
            priority: sequence.plan.priority,
            current: sequence.plan.items[current].clone(),
            binding: sequence.binding,
            next_due,
            phase,
            evidence,
        }))
    }
}
