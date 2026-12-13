//! Prepare a turn's worktree, run the seat, and record the result.

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::Ordering;

use hgl_ai_config::RetryCause;
#[cfg(test)]
use hgl_ai_proto::Runtime;
use hgl_ai_proto::redact::single_line;
use hgl_ai_proto::{Kind, Note, Role, Seat, TaskClass, TaskKey, TreeRecord};
use hgl_ai_tree::{Create, Refresh, TASK_FILE};

use crate::record::{self, Draft};
use hgl_ai_bridge::BusApi;
use hgl_ai_bridge::adapter::TurnInput;
use hgl_ai_bridge::adapter::capture::LiveCapture;
#[cfg(test)]
use hgl_ai_bridge::adapter::{self, Parser};
use hgl_ai_bridge::lock::{self, FileLock};
use hgl_ai_bridge::proc::{self, Ended, Limits, Stop};
use hgl_ai_bridge::turn::{Ending, Failure, Job, Outcome, Plan, Target, TurnOut};
use hgl_ai_bridge::{Bridge, Options};
use hgl_ai_config::{Config, SeatConfig};
use hgl_ai_seats::{self as seats, Turn, TurnAuth, TurnOutput, TurnRun};
use tokio::sync::watch;

use crate::{Deps, IssueTitle, Service, prompt, soft_limit};

/// PR numbers explicitly named in this task's notes, bounded before GitHub lookups.
fn named_prs(notes: &[(u64, u64, Note)], repo: &str) -> Vec<u64> {
    let prefix = format!("{repo}#");
    let mut numbers = Vec::new();
    for (_, _, note) in notes {
        for word in note.body.split_whitespace() {
            let word = word
                .trim_matches(|c: char| matches!(c, '(' | ')' | '[' | ']' | ',' | '.' | ':' | ';'));
            let digits = word
                .strip_prefix(&prefix)
                .or_else(|| word.strip_prefix('#'));
            if let Some(n) = digits
                .and_then(|v| v.parse::<u64>().ok())
                .filter(|n| *n > 0)
                && !numbers.contains(&n)
            {
                numbers.push(n);
                if numbers.len() == 16 {
                    return numbers;
                }
            }
        }
    }
    numbers
}

/// The prep-failed text for a task-PR lookup that failed: the step and its error, as the
/// lookup reported them (hgl-ai#1215).
fn task_pr_error(why: &str) -> String {
    format!("could not check whether the task is a PR: {why}")
}

fn candidate_head(
    lookup: &dyn IssueTitle,
    repo: &str,
    issue: u64,
    branch: &str,
    prs: &[u64],
) -> std::result::Result<Option<String>, String> {
    if let Some(head) = lookup.task_branch_head(repo, issue, branch)? {
        return Ok(Some(head));
    }
    for &pr in prs {
        if pr != issue
            && let Some((name, head)) = lookup.task_pr(repo, pr)?
            && name == branch
        {
            return Ok(Some(head));
        }
    }
    Ok(None)
}

/// What lets a tree's checkout replace its recorded branch.
enum Adoption {
    /// An open task PR on the checked-out branch, at this exact head.
    Pr(String),
    /// The recorded branch's PR has merged: the checkout's own task branch follows it
    /// (hgl-ai#1094).
    Merged,
}

/// `candidate`'s proof: an open task PR, else the merged PR, and no open one, of the
/// recorded `registered` branch. A failed lookup is no proof.
fn adoption_proof(
    lookup: &dyn IssueTitle,
    repo: &str,
    issue: u64,
    candidate: &str,
    prs: &[u64],
    registered: Option<&str>,
) -> Option<Adoption> {
    if let Ok(Some(head)) = candidate_head(lookup, repo, issue, candidate, prs) {
        return Some(Adoption::Pr(head));
    }
    let registered = registered.filter(|b| *b != candidate)?;
    // Done: a merged PR, and none open on the branch since.
    (matches!(lookup.branch_merged(repo, registered), Ok(true))
        && matches!(lookup.open_branch_head(repo, registered), Ok(None)))
    .then_some(Adoption::Merged)
}

/// Of a group's creates, by the stream sequence of the note asking, whatever order they
/// arrived in (a naked note comes back after later ones): the review sent last (the latest
/// head), else the latest PR verdict's branch with every verdict head to check, else
/// the implement sent first. A new implementor tree still starts at the earliest
/// creating note's sequence.
pub fn choose_create(creates: Vec<(u64, Option<Create>)>) -> Option<(u64, Create)> {
    let mut review: Option<(u64, Create)> = None;
    let mut implement: Option<(u64, Create)> = None;
    let mut pr = None;
    let mut verdict_heads = Vec::new();
    let mut first = u64::MAX;
    for (seq, c) in creates {
        if c.is_some() {
            first = first.min(seq);
        }
        match c {
            Some(c @ Create::Review { .. }) if review.as_ref().is_none_or(|(s, _)| seq > *s) => {
                review = Some((seq, c))
            }
            Some(c @ Create::Implement { .. })
                if implement.as_ref().is_none_or(|(s, _)| seq < *s) =>
            {
                implement = Some((seq, c))
            }
            Some(Create::PullRequest {
                branch,
                base,
                verdict_heads: heads,
            }) => {
                verdict_heads.extend(heads);
                if pr.as_ref().is_none_or(|(s, _, _)| seq > *s) {
                    pr = Some((seq, branch, base));
                }
            }
            _ => {}
        }
    }
    review
        .or_else(|| {
            pr.map(|(_, branch, base)| {
                (
                    first,
                    Create::PullRequest {
                        branch,
                        verdict_heads,
                        base,
                    },
                )
            })
        })
        .or(implement)
}

/// A task's class and the stream sequence of the note that set it (PROTO-21).
pub type Classed = (Option<TaskClass>, Option<u64>);

/// The task's class after these notes (docs/roles.md §3), in stream order: an `assign`
/// sets it (triage may reclass a task by assigning it again); a `sendback` only moves it up
/// (ROLE-15). A note no newer than the one that last set it (an older note delivered again,
/// in this turn or a later one) changes nothing. The note at `made_by` made the tree of a
/// task that moved here (a `sendback --to` this seat): its class sets the class, as an
/// `assign` would, over the record it moved from.
pub fn task_class(recorded: Classed, notes: &[(u64, u64, Note)], made_by: Option<u64>) -> Classed {
    let mut by_seq: Vec<&(u64, u64, Note)> = notes.iter().collect();
    by_seq.sort_by_key(|(seq, _, _)| *seq);
    by_seq.iter().fold(recorded, |(c, at), (seq, _, n)| {
        if at.is_some_and(|a| *seq <= a) {
            return (c, at);
        }
        match (n.kind, n.class) {
            (_, Some(new)) if made_by == Some(*seq) => (Some(new), Some(*seq)),
            (Kind::Assign, Some(new)) => (Some(new), Some(*seq)),
            (Kind::Sendback, Some(new)) if c.is_none_or(|c| new > c) => (Some(new), Some(*seq)),
            _ => (c, at),
        }
    })
}

/// The task's class in these `HGL_TREES` records: of its implementor trees on any host and
/// seat, the one a note set last, by stream sequence (as `TreeRecord::merge_held` orders it).
pub fn newest_class(recs: &[TreeRecord], task: &TaskKey) -> Classed {
    recs.iter()
        .filter(|r| &r.task == task && !r.review && r.class.is_some())
        .max_by_key(|r| (r.class_seq, r.created_at.clone()))
        .map_or((None, None), |r| (r.class, r.class_seq))
}

/// Where a kept implementor tree's class starts from when a turn brings it newer handoffs
/// (`handoffs`, hgl-ai#55), and the note that moved the task here, if one did. The start is
/// the newer, by stream sequence, of its own class (`own`) and the task's in `recs`, so the
/// class follows the newest handoff and its sequence never goes back. When another tree of
/// the task took a handoff after this tree's last (`own_handoff`) and before the newest of
/// `handoffs`, the task was there in between: the first of `handoffs` after the latest such
/// handoff moved it back, and its class sets the class, as for a tree made anew (the first
/// by sequence, as [`choose_create`] picks, and as turns one note at a time would).
pub fn reused_start(
    own: Classed,
    own_handoff: Option<u64>,
    own_key: &str,
    recs: &[TreeRecord],
    task: &TaskKey,
    handoffs: &[u64],
) -> (Classed, Option<u64>) {
    let newest = newest_class(recs, task);
    let from = if newest.1 > own.1 { newest } else { own };
    let Some(&last) = handoffs.iter().max() else {
        return (from, None);
    };
    let between = recs
        .iter()
        .filter(|r| &r.task == task && !r.review && r.key() != own_key)
        .filter_map(|r| r.handoff_seq.or(r.seq))
        .filter(|h| *h < last && own_handoff.is_none_or(|o| *h > o))
        .max();
    let made_by = between.and_then(|b| handoffs.iter().copied().filter(|h| *h > b).min());
    (from, made_by)
}

/// The stream sequence of the newest `assign` or `sendback` among these notes: a handoff
/// that moved the task to this seat (PROTO-21).
pub fn newest_handoff(notes: &[(u64, u64, Note)]) -> Option<u64> {
    handoffs(notes).max()
}

/// The stream sequences of the `assign` and `sendback` notes among these.
fn handoffs(notes: &[(u64, u64, Note)]) -> impl Iterator<Item = u64> + '_ {
    notes
        .iter()
        .filter(|(_, _, n)| matches!(n.kind, Kind::Assign | Kind::Sendback))
        .map(|(seq, _, _)| *seq)
}

/// The title naming a new branch of `task` (WORK §2 step 3), trimmed; `None`, with the
/// reason logged, names it from the note's line.
pub(crate) fn new_title(
    lookup: Option<&(dyn IssueTitle + Send + Sync)>,
    task: &TaskKey,
) -> Option<String> {
    let Some(lookup) = lookup else {
        tracing::info!(%task, "hold: naming the new branch from the note");
        return None;
    };
    match lookup.issue_title(&task.repo, task.issue) {
        Ok(t) if !t.trim().is_empty() => Some(t.trim().to_string()),
        Ok(_) => {
            tracing::warn!(%task, "the issue title is empty; naming the new branch from the note");
            None
        }
        Err(why) => {
            tracing::warn!(%task, %why, "issue title unknown; naming the new branch from the note");
            None
        }
    }
}

fn first_line(body: &str) -> String {
    body.lines().next().unwrap_or("").to_string()
}

impl Service {
    pub(crate) fn plan(&self, seat: &SeatConfig, n: &Note) -> Plan {
        let inbox = Plan {
            target: Target::Inbox,
            create: None,
        };
        // Controller turns are always inbox turns, never bound to a task tree (hgl-ai#1944).
        if seat.role == Role::Controller {
            return inbox;
        }
        let Some(task) = n.task() else { return inbox };
        let tree = |review| Target::Tree {
            task: task.clone(),
            review,
        };
        match n.kind {
            Kind::Assign => Plan {
                target: tree(false),
                create: Some(Create::Implement {
                    title: first_line(&n.body),
                    base: n.base.clone(),
                }),
            },
            Kind::Review => match &n.head {
                Some(h) => Plan {
                    target: tree(true),
                    create: Some(Create::Review {
                        head: h.clone(),
                        base: n.base.clone(),
                        stamp: n.review.clone(),
                    }),
                },
                None => inbox,
            },
            Kind::Sendback | Kind::Approved
                if seat.role == Role::Implementor
                    && let (Some(branch), Some(head)) = (&n.branch, &n.head) =>
            {
                Plan {
                    target: tree(false),
                    create: Some(Create::PullRequest {
                        branch: branch.clone(),
                        verdict_heads: vec![head.clone()],
                        base: n.base.clone(),
                    }),
                }
            }
            _ if self.trees.existing(&seat.name, &task, true).is_some() => Plan {
                target: tree(true),
                create: None,
            },
            _ if self.trees.existing(&seat.name, &task, false).is_some() => Plan {
                target: tree(false),
                create: None,
            },
            // A sendback or approval for a tree this host no longer has (a moved seat):
            // recreate it; the pushed branch is resumed.
            Kind::Sendback | Kind::Approved if seat.role == Role::Implementor => Plan {
                target: tree(false),
                create: Some(Create::Implement {
                    title: first_line(&n.body),
                    base: n.base.clone(),
                }),
            },
            _ => inbox,
        }
    }
}

/// Remove a seat's review tree of `task` and its record, so a new request starts fresh.
async fn clear_review<B: BusApi>(
    host: &Bridge<B>,
    bus: &B,
    trees: &Arc<hgl_ai_tree::Trees>,
    seat: &Seat,
    task: &TaskKey,
) -> Result<(), String> {
    let (trees, s, t) = (trees.clone(), seat.clone(), task.clone());
    match tokio::task::spawn_blocking(move || trees.remove(&s, &t, true)).await {
        Ok(Ok(Some(rm))) => {
            let _reg = host.registry_lock(&rm.key).await;
            let _ = bus.tree_del(&rm.key).await;
            Ok(())
        }
        Ok(Ok(None)) => Ok(()),
        Ok(Err(e)) => Err(format!("removing the previous review tree: {e}")),
        Err(e) => Err(e.to_string()),
    }
}

pub(crate) struct Execution<'a, B: BusApi> {
    pub host: &'a Bridge<B>,
    pub cfg: &'a Config,
    pub opts: &'a Options,
    pub bus: &'a B,
    pub trees: &'a Arc<hgl_ai_tree::Trees>,
    pub deps: &'a Deps,
    pub review_importer: Option<&'a dyn crate::ReviewImporter>,
    pub assignments: Option<crate::AssignmentPublisher>,
    pub land_check: Option<std::sync::Arc<dyn crate::LandCheck>>,
}

impl<B: BusApi> Execution<'_, B> {
    /// The `HGL_TREES` records, for the task's class (a task moves with its seat, or to
    /// another seat); none when the hub cannot be read.
    async fn tree_records(&self, task: &TaskKey) -> Vec<TreeRecord> {
        self.bus.trees().await.unwrap_or_else(|e| {
            tracing::warn!(%task, "reading HGL_TREES for the task's class: {e}");
            Vec::new()
        })
    }

    /// The other review trees of a review set (hgl-ai#1769): each made fresh, as a
    /// review's own tree is, and registered, with its turn lock held for the turn. A tree
    /// another process still holds is left as it is and the set's turn is `Busy`, so the
    /// whole set waits and runs again.
    async fn set_trees(
        &self,
        seat: &Seat,
        job: &Job,
    ) -> Result<(Vec<(PathBuf, hgl_ai_tree::TaskFile)>, Vec<FileLock>), Outcome> {
        let mut dirs = Vec::with_capacity(job.set_trees.len());
        let mut locks = Vec::with_capacity(job.set_trees.len());
        // Every existing tree's lock first: a busy one stops the set before any is touched.
        for (_, task, _) in &job.set_trees {
            let dir = self
                .trees
                .layout()
                .task_dir(seat, task, true)
                .map_err(|e| Outcome::PrepFailed(e.to_string()))?;
            if dir.exists() {
                locks.push(take_lock(&dir).await?);
            }
            dirs.push(dir);
        }
        let mut made = Vec::with_capacity(job.set_trees.len());
        for ((seq, task, create), dir) in job.set_trees.iter().zip(&dirs) {
            if dir.join(TASK_FILE).exists() {
                clear_review(self.host, self.bus, self.trees, seat, task)
                    .await
                    .map_err(Outcome::PrepFailed)?;
            }
            let trees = self.trees.clone();
            let (s, t, c, seq) = (seat.clone(), task.clone(), create.clone(), *seq);
            let created = tokio::task::spawn_blocking(move || {
                trees.create_for_checked(&s, &t, &c, seq, &|| None, &|_| Ok(true))
            })
            .await
            .map_err(|e| Outcome::PrepFailed(e.to_string()))?
            .map_err(|e| Outcome::PrepFailed(format!("the review tree of {task}: {e}")))?;
            if !created.reused
                && let Err(e) = self.bus.tree_put(&created.record).await
            {
                tracing::warn!(key = %created.record.key(), "registering: {e}");
            }
            // The new tree's own lock file; the old one went with the old tree.
            if !locks
                .iter()
                .any(|l| same_file(l, &created.dir.join(lock::TURN_LOCK)))
            {
                locks.push(take_lock(&created.dir).await?);
            }
            made.push((created.dir, created.file));
        }
        Ok((made, locks))
    }

    pub(crate) async fn turn(&self, mut job: Job) -> TurnOut {
        let binding_idx = job.binding_idx;
        let turn_id = job.turn_id.clone();
        let mut draft = Draft::new(
            self.cfg,
            job.seat.config(),
            &job.target,
            &job.notes,
            turn_id.clone(),
        );
        let outcome = self.turn_inner(&mut job, &turn_id, &mut draft).await;
        // A busy or hold-deferred attempt ran no finished turn: the bridge retries it.
        if draft.capture && !matches!(outcome, Outcome::Busy(_) | Outcome::Deferred(_)) {
            draft.finish(&outcome);
            if let Err(e) = self.bus.turn_put(&draft.record).await {
                tracing::warn!(seat = %job.seat.name(), turn = %turn_id, "publishing the turn record: {e}");
            }
        }
        // The controller carried these failed events; only a clean turn has answered
        // them, so a failed one leaves them for the next batch (hgl-ai#1023).
        if matches!(outcome, Outcome::Clean) {
            if let Some((seq, at)) = draft.failed_cursor.take() {
                self.host
                    .record_failed_cursor(job.seat.name(), seq, at)
                    .await;
            }
            if let Some((seq, at)) = draft.soft_limit_cursor.take() {
                self.host
                    .record_soft_limit_cursor(job.seat.name(), seq, at)
                    .await;
            }
        }
        TurnOut {
            outcome,
            binding_idx,
        }
    }

    async fn turn_inner(&self, job: &mut Job, turn_id: &str, draft: &mut Draft) -> Outcome {
        let seat = &job.seat;
        let name = seat.name().clone();
        let pr_verdict = matches!(job.create, Some((_, Create::PullRequest { .. })));
        let mut pushed_pr_head = None;
        // The directory, its tree, and its turn lock.
        let (dir, held, file, start) = match &job.target {
            Target::Inbox => {
                let trees = self.trees.clone();
                let n = name.clone();
                let dir = match tokio::task::spawn_blocking(move || trees.ensure_inbox(&n)).await {
                    Ok(Ok(d)) => d,
                    Ok(Err(e)) => return Outcome::PrepFailed(e.to_string()),
                    Err(e) => return Outcome::PrepFailed(e.to_string()),
                };
                match take_lock(&dir).await {
                    Ok(l) => (dir, l, None, None),
                    Err(o) => return o,
                }
            }
            Target::Tree { task, review } => {
                let dir = match self.trees.layout().task_dir(&name, task, *review) {
                    Ok(d) => d,
                    Err(e) => return Outcome::PrepFailed(e.to_string()),
                };
                let mut held = None;
                if dir.exists() {
                    match take_lock(&dir).await {
                        Ok(l) => held = Some(l),
                        Err(o) => return o,
                    }
                }
                if *review
                    && matches!(job.create, Some((_, Create::Review { .. })))
                    && dir.join(TASK_FILE).exists()
                {
                    // Each review starts from a fresh tree and session.
                    let trees = self.trees.clone();
                    let (s, t) = (name.clone(), task.clone());
                    match tokio::task::spawn_blocking(move || trees.remove(&s, &t, true)).await {
                        Ok(Ok(Some(rm))) => {
                            let _reg = self.host.registry_lock(&rm.key).await;
                            let _ = self.bus.tree_del(&rm.key).await;
                        }
                        Ok(Ok(None)) => {}
                        Ok(Err(e)) => {
                            return Outcome::PrepFailed(format!(
                                "removing the previous review tree: {e}"
                            ));
                        }
                        Err(e) => return Outcome::PrepFailed(e.to_string()),
                    }
                }
                // A tree made anew may continue a task begun on another host or seat: its
                // class is in that tree's record (PROTO-21). With the note that made it.
                let mut start: Option<(Classed, Option<u64>)> = None;
                let mut made = false;
                let mut file = match &job.create {
                    Some((seq, c)) => {
                        let trees = self.trees.clone();
                        let (s, t, c, seq) = (name.clone(), task.clone(), c.clone(), *seq);
                        // No GitHub call during a hold (ROLE-19).
                        let lookup = job.hold.is_none().then(|| self.deps.title.clone());
                        match tokio::task::spawn_blocking(move || {
                            let c = if let (Create::Implement { base, .. }, Some(lookup)) = (&c, lookup.as_ref()) {
                                match lookup.task_pr(&t.repo, t.issue).map_err(|e| hgl_ai_tree::TreeError::Invalid(task_pr_error(&e)))? {
                                    Some((branch, head)) => Create::PullRequest { branch, verdict_heads: vec![head], base: base.clone() },
                                    None => c,
                                }
                            } else { c };
                            trees.create_for_checked(&s, &t, &c, seq, &|| new_title(lookup.as_deref(), &t), &|branch| {
                                let lookup = lookup.as_ref().ok_or_else(|| hgl_ai_tree::TreeError::Invalid("cannot check merged branches during a hold".into()))?;
                                lookup.branch_merged(&t.repo, branch)
                                    .map(|merged| !merged)
                                    .map_err(|_| hgl_ai_tree::TreeError::Invalid("could not check whether the branch has a merged PR".into()))
                            })
                        })
                        .await
                        {
                            Ok(Ok(created)) => {
                                pushed_pr_head = created.pushed_pr_head;
                                made = !created.reused;
                                // Read before this tree's own record replaces the old one.
                                if made && !*review && created.file.class.is_none() {
                                    let recs = self.tree_records(task).await;
                                    start = Some((newest_class(&recs, task), Some(seq)));
                                }
                                if !created.reused
                                    && let Err(e) = self.bus.tree_put(&created.record).await
                                {
                                    tracing::warn!(key = %created.record.key(), "registering: {e}");
                                }
                                created.file
                            }
                            Ok(Err(hgl_ai_tree::TreeError::BranchBlocked(why))) => {
                                return Outcome::Blocked(why);
                            }
                            Ok(Err(e)) => return Outcome::PrepFailed(e.to_string()),
                            Err(e) => return Outcome::PrepFailed(e.to_string()),
                        }
                    }
                    None => match hgl_ai_tree::read_task(&dir) {
                        Ok(f) => f,
                        Err(e) => return Outcome::PrepFailed(e.to_string()),
                    },
                };
                // The tree may be new (or recreated): hold the lock of the file now there.
                let held = match held.filter(|l| same_file(l, &dir.join(lock::TURN_LOCK))) {
                    Some(l) => l,
                    None => match take_lock(&dir).await {
                        Ok(l) => l,
                        Err(o) => return o,
                    },
                };
                // A kept implementor tree a newer handoff reaches (hgl-ai#55): the task may
                // have been elsewhere since its last, so its class follows the newest
                // record, and its branch the commits pushed there.
                // A tree whose first turn never finished has no handoff yet: the note that
                // made it is one of these.
                let newer: Vec<u64> = if made || *review {
                    Vec::new()
                } else {
                    handoffs(&job.notes)
                        .filter(|n| file.handoff_seq.is_none_or(|h| *n > h))
                        .collect()
                };
                // After a restart a follow-up can precede redelivery. Before
                // republishing this tree, recover any completion that only
                // reached the registry (#1613).
                let check_done =
                    !made && !*review && file.assign_done_seq < file.handoff_seq.max(file.seq);
                if check_done {
                    let key = hgl_ai_proto::tree_key(self.trees.host(), &name, task, false);
                    let registered = match self.bus.tree_record(&key).await {
                        Ok(rec) => rec,
                        Err(e) => {
                            return Outcome::PrepFailed(format!(
                                "checking assignment completion: {e}"
                            ));
                        }
                    };
                    if let Some(rec) = registered
                        && rec.key() == key
                        && rec.seq == file.seq
                        && rec.created_at == file.created_at
                        && rec.assign_done_seq > file.assign_done_seq
                    {
                        file.assign_done_seq = rec.assign_done_seq;
                        if let Err(e) = hgl_ai_tree::write_task(&dir, &file) {
                            return Outcome::PrepFailed(format!(
                                "repairing assignment completion: {e}"
                            ));
                        }
                    }
                }
                if !newer.is_empty() {
                    let recs = self.tree_records(task).await;
                    let own = hgl_ai_proto::tree_key(self.trees.host(), &name, task, false);
                    start = Some(reused_start(
                        (file.class, file.class_seq),
                        file.handoff_seq,
                        &own,
                        &recs,
                        task,
                        &newer,
                    ));
                }
                // Before every turn of an implementor tree, new or kept (TREE-START, hgl-ai#89):
                // never one on a stale tree. One whose HEAD is off its own branch, or that
                // cannot be brought to the pushed branch, holds its notes and tells the
                // controller.
                if !*review && !pr_verdict {
                    // A different checkout needs an open task PR and an exact origin head.
                    if job.hold.is_none()
                        && let Ok(Some(branch)) = self.trees.adoption_candidate(&dir, &file)
                    {
                        let lookup = self.deps.title.clone();
                        let repo = task.repo.clone();
                        let candidate = branch.clone();
                        let task_issue = task.issue;
                        let prs = named_prs(&job.notes, &repo);
                        let registered = file.branch.clone();
                        let proof = tokio::task::spawn_blocking(move || {
                            adoption_proof(
                                lookup.as_ref(),
                                &repo,
                                task_issue,
                                &candidate,
                                &prs,
                                registered.as_deref(),
                            )
                        })
                        .await;
                        if let Ok(Some(proof)) = proof {
                            let key = self.trees.record(&dir, &file, 0).key();
                            let size_dir = dir.clone();
                            let size = tokio::task::spawn_blocking(move || {
                                hgl_ai_tree::dir_size(&size_dir)
                            })
                            .await
                            .unwrap_or(0);
                            let _local = self.host.registry_lock(&key).await;
                            let _shared =
                                match FileLock::registry(self.trees.layout().root(), &key).await {
                                    Ok(lock) => lock,
                                    Err(_) => {
                                        return Outcome::PrepFailed(
                                            "locking the tree record failed".into(),
                                        );
                                    }
                                };
                            let (trees, d, mut f, b) =
                                (self.trees.clone(), dir.clone(), file.clone(), branch);
                            match tokio::task::spawn_blocking(move || {
                                match proof {
                                    Adoption::Pr(head) => trees.adopt_branch(&d, &mut f, &b, &head),
                                    Adoption::Merged => trees.follow_branch(&d, &mut f, &b),
                                }
                                .map(|adopted| (adopted, f))
                            })
                            .await
                            {
                                Ok(Ok((true, updated))) => {
                                    file = updated;
                                    let rec = self.trees.record(&dir, &file, size);
                                    if self.bus.tree_put(&rec).await.is_err() {
                                        return Outcome::PrepFailed(
                                            "registering the adopted branch failed".into(),
                                        );
                                    }
                                }
                                Ok(Ok((false, _))) => {}
                                _ => {
                                    return Outcome::PrepFailed(
                                        "could not verify the pushed PR branch".into(),
                                    );
                                }
                            }
                        }
                    }
                    let (trees, d, f) = (self.trees.clone(), dir.clone(), file.clone());
                    match tokio::task::spawn_blocking(move || trees.refresh_branch(&d, &f)).await {
                        Ok(Ok(Refresh::Current)) => {}
                        Ok(Ok(Refresh::Forwarded(head))) => {
                            tracing::info!(seat = %name, %task, %head, "fast-forwarded to the pushed branch");
                        }
                        Ok(Ok(Refresh::Blocked {
                            why,
                            files,
                            omitted_files,
                        })) => {
                            let mut paths = files.join(", ");
                            if omitted_files > 0 {
                                paths.push_str(&format!(", and {omitted_files} more"));
                            }
                            let mut message = format!(
                                "{} cannot be brought to its pushed branch: {why}",
                                dir.to_string_lossy().escape_debug()
                            );
                            if !paths.is_empty() {
                                message.push_str(&format!(" ({paths})"));
                            }
                            return Outcome::Blocked(message);
                        }
                        Ok(Err(e)) => {
                            return Outcome::PrepFailed(format!(
                                "refreshing the branch: {}",
                                single_line(&e.to_string(), 512)
                            ));
                        }
                        Err(e) => return Outcome::PrepFailed(single_line(&e.to_string(), 512)),
                    }
                }
                (dir, held, Some(file), start)
            }
        };
        // The turn's directory, for the audit file and the record's `$TASK` redaction.
        draft.set_task_dir(&dir);
        match job.stop.borrow().clone() {
            Stop::Now => return Outcome::Stopped,
            Stop::SoftLimitEnd(reason) => {
                return Outcome::Failed(Box::new(Failure {
                    why: format!("controller ended: {reason}"),
                    ending: Ending::ControllerEnded { reason },
                    cause: None,
                    progress: String::new(),
                    note: None,
                    task: job.target.task().cloned(),
                    turn_id: turn_id.into(),
                }));
            }
            Stop::Graceful(_) => return Outcome::Shutdown,
            Stop::None => {}
        }
        // The task's class (docs/roles.md §3), recorded in its tree; an inbox turn has none.
        let mut file = file;
        // A review set's other trees, each made fresh beside this one (hgl-ai#1769).
        // `_set_locks` lives to the end of the turn, as the turn's own lock does.
        let (set_trees, _set_locks) = match self.set_trees(&name, job).await {
            Ok(trees) => trees,
            Err(outcome) => return outcome,
        };
        if let Some(f) = file.as_mut().filter(|_| !set_trees.is_empty()) {
            f.set = set_trees
                .iter()
                .map(|(_, t)| hgl_ai_proto::SetMember {
                    pr: t.issue,
                    head: t.head.clone().unwrap_or_default(),
                })
                .collect();
            if let Err(e) = hgl_ai_tree::write_task(&dir, f) {
                return Outcome::PrepFailed(format!("recording the review set: {e}"));
            }
        }
        let (class, class_seq) = match (file.as_ref(), start) {
            (Some(_), Some((from, made_by))) => task_class(from, &job.notes, made_by),
            (Some(f), None) => task_class((f.class, f.class_seq), &job.notes, None),
            (None, _) => (None, None),
        };
        // The class picks the seat, not the model (PROTO-21): the seat's binding runs it.
        let binding = seat.binding_at(job.binding_idx);
        let r = match self.cfg.resolve(&binding) {
            Ok(r) => r,
            Err(e) => return Outcome::PrepFailed(format!("seat binding: {e}")),
        };
        draft.set_binding(&r);
        let (cwd, mut writable) = match &job.target {
            Target::Inbox => (dir.clone(), vec![dir.clone()]),
            Target::Tree { task, .. } => {
                let mut w = vec![dir.clone()];
                if let Ok(c) = self.trees.layout().clone_dir(&task.repo) {
                    w.push(c);
                }
                (dir.join("src"), w)
            }
        };
        writable.extend(set_trees.iter().map(|(d, _)| d.clone()));
        if self.cfg.builder.worktree {
            match self
                .cfg
                .snapshot_dir()
                .map_err(|e| e.to_string())
                .and_then(|dir| {
                    hgl_ai_tree::layout::ensure_snapshot_root(&dir).map_err(|e| e.to_string())
                }) {
                Ok(root) => writable.push(root),
                Err(e) => {
                    return Outcome::PrepFailed(format!(
                        "provisioning the worktree snapshot root: {e}"
                    ));
                }
            }
        }
        let auth = match TurnAuth::resolve(self.cfg, &r, &writable) {
            Ok(auth) => auth,
            Err(e) => return Outcome::PrepFailed(e),
        };
        let mut added_author = false;
        if let Some(f) = file.as_mut() {
            let implementor = !matches!(job.target, Target::Tree { review: true, .. });
            added_author = implementor && !f.families.contains(&r.family);
            if added_author {
                f.families.push(r.family);
            }
            // The newest handoff this tree ran, even one reusing it after another seat's
            // tree was made: verdicts go to that tree's seat (PROTO-21).
            let handoff = implementor
                .then(|| newest_handoff(&job.notes))
                .flatten()
                .filter(|n| f.handoff_seq.is_none_or(|h| *n > h));
            if let Some(n) = handoff {
                f.handoff_seq = Some(n);
            }
            let admitted = implementor && job.sequence_start.is_some();
            if admitted {
                f.sequence_start.clone_from(&job.sequence_start);
            }
            let reclassed = (f.class, f.class_seq) != (class, class_seq);
            if reclassed {
                tracing::info!(seat = %name, target = %job.target, from = ?f.class, to = ?class, ?class_seq, "task class");
                f.class = class;
                f.class_seq = class_seq;
            }
            if (added_author || reclassed || handoff.is_some() || admitted)
                && let Err(e) = hgl_ai_tree::write_task(&dir, f)
            {
                return Outcome::PrepFailed(format!("recording the family and class: {e}"));
            }
            // Publish on every attempt: a previous attempt may have saved task.json but
            // failed to publish it, and the gate must see the author before the turn.
            let d = dir.clone();
            let size = tokio::task::spawn_blocking(move || hgl_ai_tree::dir_size(&d))
                .await
                .unwrap_or(0);
            let rec = self.trees.record(&dir, f, size);
            // A report may have read the legacy branch just before this reconciliation.
            // Publish behind that report, so it cannot restore the old branch.
            let _registry = if pr_verdict {
                let key = rec.key();
                let local = self.host.registry_lock(&key).await;
                match FileLock::registry(self.trees.layout().root(), &key).await {
                    Ok(shared) => Some((local, shared)),
                    Err(e) => {
                        return Outcome::PrepFailed(format!("locking the PR tree record: {e}"));
                    }
                }
            } else {
                None
            };
            if let Err(e) = self.bus.tree_put(&rec).await {
                return Outcome::PrepFailed(format!(
                    "registering the task's families and class: {e}"
                ));
            }
        }
        let session_key = r
            .profile
            .as_ref()
            .map_or_else(|| r.runtime.to_string(), |p| format!("{}@{p}", r.runtime));
        let resume = file
            .as_ref()
            .and_then(|f| f.sessions.get(&session_key))
            .cloned();
        // An implementor tree whose branch the bridge commits (PROTO-28): the turn stamp is
        // recorded first, and what the last step held opens the prompt.
        let work = match (&job.target, file.as_ref()) {
            (Target::Tree { review: false, .. }, Some(_))
                if self.cfg.bridge.work.bridge_commits() =>
            {
                let stamp = hgl_ai_tree::work::Stamp {
                    seat: name.to_string(),
                    family: r.family.to_string(),
                    model: r.model.clone(),
                };
                let (trees, d) = (self.trees.clone(), dir.clone());
                match tokio::task::spawn_blocking(move || trees.work_begin(&d, stamp)).await {
                    Ok(Ok(rec)) => Some(rec),
                    Ok(Err(e)) => {
                        return Outcome::PrepFailed(format!(
                            "recording the turn stamp: {}",
                            single_line(&e.to_string(), 512)
                        ));
                    }
                    Err(e) => return Outcome::PrepFailed(single_line(&e.to_string(), 512)),
                }
            }
            _ => None,
        };
        let tick_items: Vec<_> = job.tick_notes.iter().map(|(s, d, n)| (*s, *d, n)).collect();
        let items: Vec<prompt::Item> = job.notes.iter().map(|(s, d, n)| (*s, *d, n)).collect();
        let controller = self.cfg.controller().ok();
        let author_checklist = if seat.config().role == Role::Implementor {
            prompt::load_author_checklist(
                self.bus,
                &name,
                &self.cfg.github.owner,
                file.as_ref().map(|f| f.repo.as_str()),
            )
            .await
        } else {
            None
        };
        // The hub's versioned runbook and fleet policy, or the built-in fallback (OWN-7).
        let runbook = if seat.config().role == Role::Controller {
            Some(prompt::load_controller_runbook(self.bus, &name, self.cfg).await)
        } else {
            None
        };
        // How each host's seats build, from the live host records (hgl-ai#1797).
        let seat_builds = if seat.config().role == Role::Controller {
            match self.bus.hosts().await {
                Ok(hosts) => hgl_ai_proto::seat_builds_line(&hosts),
                Err(e) => {
                    tracing::warn!(seat = %name, error = %single_line(&e.to_string(), 256), "could not read the host records for the seat builds line");
                    None
                }
            }
        } else {
            None
        };
        if let Some(runbook) = &runbook {
            // The revision the prompt was built under; a later publish never relabels it.
            draft.set_runbook(runbook.revision);
        }
        // A controller's batch carries the failed runs since its last clean turn
        // (hgl-ai#1023); the cursor moves only once this turn completes cleanly.
        let failed_events = if seat.config().role == Role::Controller {
            self.host.controller_failed_events(&name).await
        } else {
            Vec::new()
        };
        if let Some((seq, at, _)) = failed_events.last() {
            draft.failed_cursor = Some((*seq, *at));
        }
        let soft_limit_events = if seat.config().role == Role::Controller {
            self.host.controller_soft_limit_events(&name).await
        } else {
            Vec::new()
        };
        if let Some((seq, at, _)) = soft_limit_events.last() {
            draft.soft_limit_cursor = Some((*seq, *at));
        }
        let text = prompt::build(
            &prompt::Context {
                deferred: &tick_items,
                host: &self.cfg.host,
                seat: &name,
                controller: controller.as_ref(),
                role: seat.config().role,
                runtime: r.runtime,
                family: r.family,
                model: &r.model,
                class,
                task: file.as_ref(),
                pushed_pr_head: pushed_pr_head.as_deref(),
                hold: job.hold.as_deref(),
                mode: job.mode.as_deref(),
                author_checklist: author_checklist.as_deref(),
                work: work.as_ref().map(|w| prompt::Work {
                    held: w.held.as_deref(),
                }),
                controller_runbook: runbook.as_ref().map(|r| r.text.as_str()),
                status_post_secs: runbook.as_ref().and_then(|r| r.status_post_secs),
                failed_events: &failed_events,
                soft_limit_events: &soft_limit_events,
                controller_failed_max: self.opts.controller_failed_max,
                resolved_receipts: &job.resolved_receipts,
                builder_worktree: self.cfg.builder.worktree,
                seat_builds: seat_builds.as_deref(),
                set: &set_trees,
            },
            &items,
        );
        let program = self
            .opts
            .bins
            .get(&r.runtime)
            .cloned()
            .unwrap_or_else(|| PathBuf::from(r.runtime.as_str()));
        let input = TurnInput {
            prompt: &text,
            resolved: &r,
            resume: resume.as_deref(),
            cwd: &cwd,
            writable: &writable,
            capture: draft.capture,
        };
        let mut turn = Turn::new(&auth, &program, &input);
        let spec = &mut turn.spec;
        let env: [(&str, OsString); 5] = [
            ("TMPDIR", dir.join("tmp").into()),
            ("CARGO_TARGET_DIR", dir.join("build").into()),
            ("HGL_AI_TASK_DIR", dir.clone().into()),
            ("HGL_AI_SEAT", name.as_str().into()),
            ("HGL_AI_ROLE", seat.config().role.as_str().into()),
        ];
        spec.env.extend(env.into_iter().map(|(k, v)| (k.into(), v)));
        // The bridge's PID namespace: a commit step the turn runs checks it runs there
        // (PROTO-28).
        if let Some(ns) = hgl_ai_tree::work::own_pid_ns() {
            spec.env
                .push((hgl_ai_tree::work::PIDNS_ENV.into(), ns.into()));
        }
        if let Some(revision) = runbook.as_ref().map(|r| r.revision) {
            // The revision this turn runs under, for its turn record (hgl-ai#728).
            spec.env.push((
                "HGL_AI_RUNBOOK_REVISION".into(),
                revision.to_string().into(),
            ));
        }
        // The turn's private note send endpoint (hgl-ai#475): `hgl-ai note send` inside the
        // turn submits a draft here, and the bridge stamps the headers it knows.
        let endpoint = match hgl_ai_bridge::note_send::Endpoint::bind().await {
            Ok(endpoint) => endpoint,
            Err(e) => return Outcome::PrepFailed(format!("the note send endpoint: {e}")),
        };
        let controller_seat = match self.cfg.controller() {
            Ok(controller) => controller,
            Err(e) => return Outcome::PrepFailed(format!("github.controller: {e}")),
        };
        let coord = Seat::new(&self.cfg.github.coord_seat)
            .ok()
            .filter(|coord| !coord.is_reserved() && *coord != controller_seat);
        let turn_send = crate::note_send::TurnContext {
            seat: name.clone(),
            task: file.clone(),
            set: set_trees.iter().map(|(_, t)| t.clone()).collect(),
            checkout: cwd.clone(),
            git: self.trees.git().clone(),
            owner: self.cfg.github.owner.clone(),
            family: r.family.to_string(),
            model: r.model.clone(),
            runtime: r.runtime.as_str().to_string(),
            controller: controller_seat,
            coord,
            land_check: self.land_check.clone(),
            triage: seat.config().role == Role::Triage,
            handed_on: Default::default(),
            ready_sent: Default::default(),
        };
        spec.env.push((
            hgl_ai_bridge::note_send::ENDPOINT_ENV.into(),
            endpoint.address().into(),
        ));
        spec.env.push((
            hgl_ai_bridge::note_send::TOKEN_ENV.into(),
            endpoint.token().into(),
        ));
        let mem_gb = seat.config().memcap_gb.unwrap_or(self.cfg.limits.memcap_gb);
        let stem = format!("{}-{}", hgl_ai_proto::utc_now_stamp(), session_key);
        let (out_log, err_log) = open_logs(&dir.join("log"), &stem, self.opts.keep_logs);
        if let Err(e) = record_prompt(&dir.join("prompts"), &stem, &text, self.opts.keep_logs) {
            tracing::warn!(dir = %dir.display(), "recording the prompt: {e}");
        }
        tracing::info!(seat = %name, target = %job.target, runtime = %r.runtime, model = %r.model, resume = resume.is_some(), "turn starting");
        // The turn id is the marker of the turn's processes (`HGL_AI_TURN`) and the id of
        // its record; the CLI audit uses the marker's presence.
        let marker = turn_id.to_string();
        // A previous turn's audit lines must never be read as this turn's actions.
        record::reset_audit(&dir);
        let before = if added_author { clean_head(&cwd) } else { None };
        let trigger_seq = job.notes.iter().map(|(s, _, _)| *s).min().unwrap_or(0);
        let note_ref = job
            .notes
            .iter()
            .min_by_key(|(seq, _, _)| *seq)
            .map(|(seq, _, n)| (*seq, n.kind, n.sender.clone()));
        // hgl-ai#1945: before spawning an implementor turn, resume any persisted pending
        // Ready recovery (lost-ack / restart / hold-deferred) or reconstruct an owed
        // Ready from an interrupted attempt of the same trigger; otherwise persist the
        // pre-turn forge comment watermark so attribution never depends on wall clocks.
        if seat.config().role == Role::Implementor
            && let (
                Some(f),
                Target::Tree {
                    task,
                    review: false,
                },
            ) = (file.as_mut(), &job.target)
            && let Some(outcome) = self
                .prepare_ready_recovery(
                    &name,
                    &dir,
                    f,
                    task,
                    &turn_send,
                    job,
                    pr_verdict,
                    trigger_seq,
                    &note_ref,
                    turn_id,
                )
                .await
        {
            return outcome;
        }
        // Running from here: the task is valid, its tree ready and its lock ours (hgl-ai#173).
        let _running = self.host.mark_turn(
            &job.seat,
            &job.target,
            job.notes.iter().map(|n| n.0).max(),
            draft.runbook.clone(),
        );
        if self.cfg.power.can_sleep
            && !self
                .host
                .power_event(hgl_ai_bus::power::PowerEvent::Heartbeat)
                .await
                .is_ok_and(|p| p.awake())
        {
            return Outcome::Busy("waiting for an awake claim".into());
        }
        let launch = seats::seatbelt::LaunchOptions::new(
            self.opts.require_seatbelt,
            &program,
            self.opts.config_path.as_deref(),
        );
        #[cfg(test)]
        let launch = launch.with_test_profile(
            self.opts.scripted_cli_root.as_deref(),
            crate::tests::scripted_seat,
        );
        let sandbox = match turn.sandbox(self.cfg, &launch, &dir, &writable) {
            Ok(sandbox) => sandbox,
            Err(e) => {
                // A missing agent cannot acquire a program grant. Keep the same
                // terminal outcome as a direct spawn instead of retrying setup.
                return match proc::missing_program(&turn.spec) {
                    Some(why) => Outcome::CannotStart(why),
                    None => Outcome::PrepFailed(format!("Seatbelt seat: {e}")),
                };
            }
        };
        // The note that started the turn and its task, as its events name them.
        let note = job
            .notes
            .iter()
            .min_by_key(|(seq, _, _)| *seq)
            .map(|(seq, _, n)| (*seq, n.kind, n.sender.clone()));
        let task = match &job.target {
            Target::Tree { task, .. } => Some(task.clone()),
            Target::Inbox => None,
        };
        // The agent and its note send endpoint run together. Both finish before
        // the bridge records the result and releases the checkout lock.
        let TurnOutput {
            run,
            parsed,
            captured,
        } = {
            let live = LiveCapture::default();
            let started = tokio::time::Instant::now();
            let limits = Limits {
                mem_bytes: mem_gb.saturating_mul(1 << 30),
                deadline: started + self.opts.turn_timeout,
                kill_grace: self.opts.kill_grace,
                max_line: self.opts.max_line,
                method: self.opts.cap_method,
            };
            let run = turn.run(
                &self.opts.usage_sources.credentials,
                sandbox.as_ref(),
                TurnRun {
                    limits,
                    stop: job.stop.clone(),
                    lock: &held,
                    marker: &marker,
                    slot: &job.slot,
                    out_log,
                    err_log,
                    live: &live,
                },
            );
            // The soft limit counts from the same start as the hard one (hgl-ai#1572).
            let soft = self.opts.turn_soft_timeout;
            let control = soft_limit::Control {
                turn_id: turn_id.into(),
                started,
                hard_at: limits.deadline,
                stop: job.stop_control.clone(),
                replies: job
                    .soft_limit_replies
                    .take()
                    .expect("one live-turn reply receiver"),
            };
            let run = soft_limit::beside(
                run,
                self.bus,
                soft,
                self.opts.hub_retry,
                control,
                |warning, current_soft| {
                    let progress = soft_limit::progress(
                        current_soft,
                        self.opts.turn_timeout,
                        file.as_ref(),
                        &live.so_far(),
                        &record::read_audit(&dir),
                        Some(&dir.to_string_lossy()),
                    );
                    soft_limit::event(
                        &name,
                        turn_id,
                        warning,
                        task.as_ref(),
                        note.as_ref(),
                        progress,
                    )
                },
            );
            tokio::pin!(run);
            let (send_stop, send_stopped) = watch::channel(false);
            let handler = crate::note_send::TurnHandler {
                context: &turn_send,
                assignments: self.assignments.map(|publish| (self.cfg, publish)),
                bus: self.bus,
                review: self.review_importer.zip(file.as_ref().filter(|file| {
                    sandbox.is_some()
                        && seat.config().role == Role::Implementor
                        && !file.review
                        && file.seat == name
                        && matches!(&job.target, Target::Tree { task, review: false } if *task == file.task())
                })),
            };
            let serve = endpoint.serve(send_stopped, &handler);
            tokio::pin!(serve);
            let mut serving = true;
            let run = loop {
                tokio::select! {
                    run = &mut run => break run,
                    () = &mut serve, if serving => {
                        serving = false;
                        tracing::warn!(seat = %name, "the note send endpoint stopped; later sends in this turn fail");
                    }
                }
            };
            let _ = send_stop.send(true);
            if serving {
                // The endpoint bounds ordinary exchanges and drains assignments
                // through the broker acknowledgement, including on turn exit.
                serve.await;
            }
            run
        };
        drop(endpoint);
        draft.set_captured(captured);
        draft.add_audit(record::read_audit(&dir));
        // Tracked beside the audit, which is bounded for display (hgl-ai#1864).
        let mut handed_off =
            turn_send.handed_on.load(Ordering::Relaxed) || record::left_pending(&dir);
        if seat.config().headless
            && !matches!(run.ended, Ended::CannotStart(_) | Ended::SpawnFailed(_))
        {
            // One event per launch, even for coalesced wakes. A console tick takes
            // precedence; otherwise the oldest waking note names the trigger.
            if let Some((seq, _, trigger)) = job
                .notes
                .iter()
                .find(|(_, _, n)| n.kind == Kind::Tick && n.sender == Seat::console())
                .or_else(|| job.notes.first())
                && let Err(e) = self.bus.screen_turn(trigger.kind, *seq).await
            {
                tracing::warn!(seq, "recording controller turn trigger: {e}");
            }
        }
        if run.long_lines > 0 {
            tracing::warn!(seat = %name, lines = run.long_lines, "over-long output lines were skipped");
        }
        let exited_ok = run.ended.success();
        // Only remove a newly recorded author when the stream and checkout both prove
        // that this refusal did no work. Unknown state retains the author.
        let mut rollback_error = None;
        if added_author
            && matches!(run.ended, Ended::Exited(_))
            && parsed.quota
            && !parsed.activity
            && run.long_lines == 0
            && before.is_some()
            && before == clean_head(&cwd)
            && let Some(f) = file.as_mut()
        {
            let rec = self.trees.record(&dir, f, 0);
            let _reg = self.host.registry_lock(&rec.key()).await;
            f.families.retain(|family| *family != r.family);
            if let Err(e) = hgl_ai_tree::write_task(&dir, f) {
                rollback_error = Some(format!("rolling back the family: {e}"));
            } else {
                let d = dir.clone();
                let size = tokio::task::spawn_blocking(move || hgl_ai_tree::dir_size(&d))
                    .await
                    .unwrap_or(0);
                let rec = self.trees.record(&dir, f, size);
                if let Err(e) = self.bus.tree_put(&rec).await {
                    rollback_error = Some(format!("registering the family rollback: {e}"));
                    // Restore the conservative local record if publication failed.
                    f.families.push(r.family);
                    if let Err(e) = hgl_ai_tree::write_task(&dir, f) {
                        tracing::error!("restoring the family after failed rollback: {e}");
                    }
                }
            }
        }
        // A verified task PR may replace the recorded branch, and so may the task's own
        // pushed branch (hgl-ai#1859). The common case does not acquire registry locks, so
        // a report cannot delay a finished turn.
        if run.reaped
            && let (
                Some(f),
                Target::Tree {
                    task,
                    review: false,
                },
            ) = (file.as_mut(), &job.target)
            && let Ok(Some(branch)) = self.trees.adoption_candidate(&dir, f)
        {
            // The dispatch hold defers forge lookups; the pushed branch needs none.
            let proof = if job.hold.is_none() {
                let lookup = self.deps.title.clone();
                let repo = task.repo.clone();
                let candidate = branch.clone();
                let task_issue = task.issue;
                let prs = named_prs(&job.notes, &repo);
                let registered = f.branch.clone();
                tokio::task::spawn_blocking(move || {
                    adoption_proof(
                        lookup.as_ref(),
                        &repo,
                        task_issue,
                        &candidate,
                        &prs,
                        registered.as_deref(),
                    )
                })
                .await
                .ok()
                .flatten()
            } else {
                None
            };
            let key = self.trees.record(&dir, f, 0).key();
            let size_dir = dir.clone();
            let size = tokio::task::spawn_blocking(move || hgl_ai_tree::dir_size(&size_dir))
                .await
                .unwrap_or(0);
            let _local = self.host.registry_lock(&key).await;
            if let Ok(_shared) = FileLock::registry(self.trees.layout().root(), &key).await {
                let (trees, d, mut updated) = (self.trees.clone(), dir.clone(), f.clone());
                let registered = tokio::task::spawn_blocking(move || {
                    match proof {
                        Some(Adoption::Pr(head)) => {
                            trees.adopt_branch(&d, &mut updated, &branch, &head)
                        }
                        Some(Adoption::Merged) => trees.follow_branch(&d, &mut updated, &branch),
                        None => trees
                            .register_pushed_branch(&d, &mut updated)
                            .map(|branch| branch.is_some()),
                    }
                    .map(|adopted| (adopted, updated))
                })
                .await;
                match registered {
                    Ok(Ok((true, adopted))) => {
                        *f = adopted;
                        tracing::info!(seat = %name, task = %f.task(), branch = ?f.branch, "turn end: registered the tree's new branch");
                        let rec = self.trees.record(&dir, f, size);
                        if let Err(e) = self.bus.tree_put(&rec).await {
                            tracing::warn!("registering the adopted branch: {e}");
                        }
                    }
                    Ok(Ok((false, _))) => {}
                    Ok(Err(e)) => {
                        tracing::warn!(seat = %name, "turn end: the new branch is not registered: {}", single_line(&e.to_string(), 512));
                    }
                    Err(e) => tracing::warn!(seat = %name, "turn end: registering the branch: {e}"),
                }
            }
        }
        // Turn end (PROTO-28): what the turn left is committed and pushed, under the turn
        // lock still held. Not for a turn stopped by an ending note or a shutdown, nor while
        // a process of the turn may still write to the tree.
        if work.is_some()
            && run.reaped
            && matches!(
                run.ended,
                Ended::Exited(_) | Ended::TimedOut | Ended::MemoryCap
            )
            && let Some(f) = file.as_ref()
        {
            self.work_turn_end(&name, &dir, f).await;
        }
        if let (Some(id), Target::Tree { .. }) = (&parsed.session_id, &job.target) {
            if let Err(e) = save_session(&dir, &session_key, id) {
                tracing::warn!(dir = %dir.display(), "saving the session id: {e}");
            } else if let Some(f) = file.as_mut() {
                f.sessions.insert(session_key.clone(), id.clone());
            }
        }
        // A turn that owes its task an answer (hgl-ai#1864).
        let owes = seat.config().role == Role::Implementor
            && matches!(job.target, Target::Tree { review: false, .. })
            && (!job.resolved_receipts.is_empty()
                || job
                    .notes
                    .iter()
                    .any(|(_, _, n)| matches!(n.kind, Kind::Assign | Kind::Sendback)));
        let silent_before_recovery = (hgl_ai_bridge::adapter::leaves_background_tasks(r.runtime)
            && !handed_off)
            .then(|| silent_ending(owes, &run.stderr_tail))
            .flatten();
        // hgl-ai#1945: if an implementor turn posted a standing Ready comment on its PR
        // at the pushed head without confirming a Ready handoff for that PR and head,
        // send the fenced Ready note with a stable msg_id, defer under a forge hold, or
        // fail naming the lookup/send failure.
        let mut ready_send_error: Option<String> = None;
        let mut ready_deferred: Option<String> = None;
        if run.reaped
            && matches!(run.ended, Ended::Exited(_))
            && parsed.success(exited_ok)
            && rollback_error.is_none()
            && seat.config().role == Role::Implementor
            && let (
                Some(f),
                Target::Tree {
                    task,
                    review: false,
                },
            ) = (file.as_mut(), &job.target)
        {
            match self
                .recover_posted_ready(
                    &name,
                    &dir,
                    f,
                    task,
                    &turn_send,
                    job,
                    trigger_seq,
                    false,
                    silent_before_recovery.map(String::from),
                )
                .await
            {
                ReadyRecovery::Recovered => {
                    handed_off = true;
                }
                ReadyRecovery::AlreadyConfirmed
                | ReadyRecovery::NonePosted
                | ReadyRecovery::Withdrawn => {}
                ReadyRecovery::Deferred(why) => {
                    ready_deferred = Some(why);
                }
                ReadyRecovery::Failed(why) => {
                    ready_send_error = Some(why);
                }
            }
        }
        if !run.reaped {
            tracing::error!(seat = %name, "a process of the turn survived; the turn lock stays held by it");
        }
        drop(held);
        let quota =
            matches!(run.ended, Ended::Exited(_)) && parsed.quota && !parsed.success(exited_ok);
        if !matches!(
            run.ended,
            Ended::CannotStart(_) | Ended::SpawnFailed(_) | Ended::ShutdownKilled
        ) {
            let refusal = quota.then(|| hgl_ai_seats::usage::RefusedTurn {
                profile: r.profile.clone(),
                seat: name.clone(),
                family: r.family,
                model: r.model.clone(),
                at: hgl_ai_proto::utc_now_stamp(),
                id: marker.clone(),
            });
            if !matches!(auth, TurnAuth::Provider(_))
                && (matches!(auth, TurnAuth::Native) || refusal.is_some())
            {
                seat.usage()[&r.runtime].after_turn(r.runtime, refusal);
            }
        }
        if let Some(provider) = &r.profile
            && matches!(auth, TurnAuth::Provider(_))
            && !matches!(
                run.ended,
                Ended::CannotStart(_) | Ended::SpawnFailed(_) | Ended::ShutdownKilled
            )
        {
            let event = hgl_ai_proto::ProviderTurnUsage {
                runtime: r.runtime,
                account: hgl_ai_proto::account_fingerprint(&format!(
                    "provider:{}:{}",
                    self.cfg.host, provider
                )),
                host: self.cfg.host.clone(),
                seat: name.clone(),
                provider: provider.clone(),
                family: r.family,
                model: r.model.clone(),
                at: hgl_ai_proto::utc_now_stamp(),
                input_tokens: parsed.input_tokens,
                output_tokens: parsed.output_tokens,
            };
            if let Err(e) = self.bus.provider_turn(&event, &marker).await {
                tracing::warn!(seat = %name, "publishing provider usage: {e}");
            }
        }
        let err = parsed.error.clone().unwrap_or_default();
        let progress = failure_progress(draft, file.as_ref(), &run);
        let network = (!parsed.success(exited_ok) && parsed.network).then_some(RetryCause::Network);
        let fail = |why: String, ending: Ending, cause: Option<RetryCause>| {
            Outcome::Failed(Box::new(Failure {
                why,
                ending,
                cause,
                progress: progress.clone(),
                note: note.clone(),
                task: task.clone(),
                turn_id: turn_id.to_string(),
            }))
        };
        // A Claude turn that ends well can still leave its task with nobody (hgl-ai#1864).
        let silent = (hgl_ai_bridge::adapter::leaves_background_tasks(r.runtime) && !handed_off)
            .then(|| silent_ending(owes, &run.stderr_tail))
            .flatten();
        match run.ended {
            Ended::Stopped => Outcome::Stopped,
            Ended::ControllerEnded(reason) => fail(
                format!("controller ended: {reason}"),
                Ending::ControllerEnded { reason },
                None,
            ),
            Ended::ShutdownKilled => Outcome::Shutdown,
            Ended::TimedOut => fail(
                format!("time limit {:?}", self.opts.turn_timeout),
                Ending::Limit(hgl_ai_proto::EventLimit::Time),
                None,
            ),
            Ended::MemoryCap => fail(
                format!("memory cap {mem_gb} GiB reached"),
                Ending::Limit(hgl_ai_proto::EventLimit::Memory),
                None,
            ),
            Ended::SpawnFailed(e) => fail(
                e.clone(),
                Ending::StartFailed { why: e },
                Some(RetryCause::Spawn),
            ),
            Ended::CannotStart(e) => Outcome::CannotStart(e),
            Ended::Exited(_) if rollback_error.is_some() => {
                Outcome::PrepFailed(rollback_error.unwrap())
            }
            Ended::Exited(_) if parsed.success(exited_ok) => {
                if let Some(why) = ready_deferred {
                    Outcome::Deferred(why)
                } else if let Some(why) = ready_send_error {
                    fail(why.clone(), Ending::NoHandoff { why }, None)
                } else if let Some(why) = silent {
                    fail(why.into(), Ending::NoHandoff { why: why.into() }, None)
                } else {
                    Outcome::Clean
                }
            }
            Ended::Exited(code) if quota => {
                // A vendor rate limit is a passing cause when a written rule says so;
                // otherwise the refusal keeps today's fallback path (until hgl-ai#1028).
                let rate_limited =
                    parsed.rate_limit && self.retry_rule(RetryCause::RateLimit).is_some();
                if rate_limited {
                    fail(
                        if err.is_empty() {
                            "rate limit refusal".into()
                        } else {
                            err
                        },
                        Ending::Crashed {
                            exit: (code != 0).then_some(code),
                        },
                        Some(RetryCause::RateLimit),
                    )
                } else {
                    Outcome::Quota(if err.is_empty() {
                        "quota refusal".into()
                    } else {
                        err
                    })
                }
            }
            Ended::Exited(code) => {
                let why = seats::exit_diagnostic(
                    r.runtime,
                    code,
                    &err,
                    &run.stderr_tail,
                    sandbox.is_some(),
                );
                fail(
                    why,
                    Ending::Crashed {
                        exit: (code != 0).then_some(code),
                    },
                    network,
                )
            }
        }
    }

    /// The recipient for a turn-end Ready note: the coordinator when `repo` routes
    /// notes automatically, otherwise the controller (matching `routing::redirect`).
    fn ready_recipient(&self, repo: &str, controller: &Seat) -> Seat {
        if self.cfg.github.routes_notes(repo)
            && let Ok(coord) = Seat::new(&self.cfg.github.coord_seat)
            && !coord.is_reserved()
            && coord != *controller
        {
            return coord;
        }
        controller.clone()
    }

    #[allow(clippy::too_many_arguments)]
    async fn prepare_ready_recovery(
        &self,
        name: &Seat,
        dir: &Path,
        f: &mut hgl_ai_tree::TaskFile,
        task: &TaskKey,
        turn_send: &crate::note_send::TurnContext,
        job: &Job,
        pr_verdict: bool,
        trigger_seq: u64,
        note_ref: &Option<(u64, Kind, Seat)>,
        turn_id: &str,
    ) -> Option<Outcome> {
        let fail_outcome = |why: String, f: &hgl_ai_tree::TaskFile| {
            Outcome::Failed(Box::new(Failure {
                why: why.clone(),
                ending: Ending::NoHandoff { why },
                cause: None,
                progress: tree_progress(f),
                note: note_ref.clone(),
                task: Some(task.clone()),
                turn_id: turn_id.to_string(),
            }))
        };
        // 1. Resume any pending Ready recovery persisted before hub send or lost ack.
        if let Some(pending) = f.pending_ready.clone() {
            match self
                .finish_pending_ready(name, dir, f, task, turn_send, job, &pending)
                .await
            {
                ReadyRecovery::Recovered => return Some(Outcome::Clean),
                ReadyRecovery::Deferred(why) => return Some(Outcome::Deferred(why)),
                ReadyRecovery::Failed(why) => return Some(fail_outcome(why, f)),
                ReadyRecovery::Withdrawn
                | ReadyRecovery::AlreadyConfirmed
                | ReadyRecovery::NonePosted => {}
            }
        }
        // 2. Redelivery / hold-deferred retry of the same trigger: preserve the original
        //    pre-turn watermark and check whether the previous attempt already posted Ready.
        if let Some(baseline) = f.ready_baseline.clone()
            && baseline.seq == trigger_seq
        {
            if job.hold.is_some() {
                if baseline.deferred_head.is_some() {
                    return Some(Outcome::Deferred(
                        "forge hold active; Ready recovery deferred".into(),
                    ));
                }
                return None;
            }
            match self
                .recover_posted_ready(
                    name,
                    dir,
                    f,
                    task,
                    turn_send,
                    job,
                    trigger_seq,
                    true,
                    baseline.deferred_silent.clone(),
                )
                .await
            {
                ReadyRecovery::Recovered => return Some(Outcome::Clean),
                ReadyRecovery::Deferred(why) => return Some(Outcome::Deferred(why)),
                ReadyRecovery::Failed(why) => return Some(fail_outcome(why, f)),
                ReadyRecovery::Withdrawn
                | ReadyRecovery::NonePosted
                | ReadyRecovery::AlreadyConfirmed => {
                    if baseline.deferred_head.is_some() {
                        f.ready_baseline = None;
                        let _ = hgl_ai_tree::write_task(dir, f);
                        return Some(match baseline.deferred_silent {
                            Some(why) => fail_outcome(why, f),
                            None => Outcome::Clean,
                        });
                    }
                    return None;
                }
            }
        }
        // 3. New turn: snapshot the pre-turn forge comment watermark for any known PR so
        //    attribution uses monotonic forge comment ids instead of wall clocks.
        let known_pr = f
            .ready_pr
            .or_else(|| unique_named_pr(&job.notes, &task.repo))
            .or_else(|| pr_verdict.then_some(task.issue));
        let mut comment_id = if known_pr.is_some() && f.ready_pr == known_pr {
            f.ready_comment_id.unwrap_or(0)
        } else {
            0
        };
        if let Some(pr) = known_pr
            && job.hold.is_none()
        {
            let lookup = self.deps.title.clone();
            let repo = task.repo.clone();
            match tokio::task::spawn_blocking(move || lookup.pr_comment_watermark(&repo, pr)).await
            {
                Ok(Ok(wm)) => {
                    comment_id = comment_id.max(wm);
                    f.ready_pr = Some(pr);
                    f.ready_comment_id = Some(comment_id);
                }
                Ok(Err(e)) => {
                    tracing::warn!(
                        seat = %name,
                        task = %task,
                        pr,
                        error = %single_line(&e, 240),
                        "pre-turn: could not snapshot PR comment watermark"
                    );
                }
                Err(e) => {
                    tracing::warn!(seat = %name, task = %task, pr, "pre-turn: watermark task failed: {e}");
                }
            }
        }
        let before_head = turn_send.tree_head().await.ok();
        f.ready_baseline = Some(hgl_ai_proto::task_tree::ReadyBaseline {
            seq: trigger_seq,
            pr: known_pr,
            comment_id,
            head: before_head,
            deferred_head: None,
            deferred_silent: None,
        });
        if let Err(e) = hgl_ai_tree::write_task(dir, f) {
            tracing::warn!(seat = %name, task = %task, "persisting ready baseline: {e}");
        }
        None
    }

    #[allow(clippy::too_many_arguments)]
    async fn recover_posted_ready(
        &self,
        name: &Seat,
        dir: &Path,
        f: &mut hgl_ai_tree::TaskFile,
        task: &TaskKey,
        turn_send: &crate::note_send::TurnContext,
        job: &Job,
        trigger_seq: u64,
        is_pre_turn: bool,
        deferred_silent: Option<String>,
    ) -> ReadyRecovery {
        let baseline = f.ready_baseline.clone();
        let keep_baseline_on_none =
            is_pre_turn && baseline.as_ref().is_none_or(|b| b.deferred_head.is_none());
        let clear_baseline = |f: &mut hgl_ai_tree::TaskFile| {
            if !keep_baseline_on_none && f.ready_baseline.take().is_some() {
                let _ = hgl_ai_tree::write_task(dir, f);
            }
        };
        let head = match turn_send.check_push_state(f).await {
            Ok(crate::note_checks::PushState::Pushed(head)) => head,
            Ok(crate::note_checks::PushState::NotPushed) => {
                clear_baseline(f);
                return ReadyRecovery::NonePosted;
            }
            Err(why) => {
                return ReadyRecovery::Failed(format!(
                    "no handoff: could not verify pushed head for Ready recovery: {}",
                    single_line(&why, 240)
                ));
            }
        };
        let Some(branch) = f.branch.clone().filter(|b| !b.is_empty()) else {
            clear_baseline(f);
            return ReadyRecovery::NonePosted;
        };
        let known_pr = f
            .ready_pr
            .or_else(|| baseline.as_ref().and_then(|b| b.pr))
            .or_else(|| unique_named_pr(&job.notes, &task.repo));
        if turn_send.has_confirmed_ready_for_known(known_pr, &head) {
            clear_baseline(f);
            return ReadyRecovery::AlreadyConfirmed;
        }
        if job.hold.is_some() {
            let mut b = baseline.unwrap_or(hgl_ai_proto::task_tree::ReadyBaseline {
                seq: trigger_seq,
                pr: known_pr,
                comment_id: if known_pr.is_some() && f.ready_pr == known_pr {
                    f.ready_comment_id.unwrap_or(0)
                } else {
                    0
                },
                head: None,
                deferred_head: None,
                deferred_silent: None,
            });
            b.deferred_head = Some(head);
            b.deferred_silent = deferred_silent;
            f.ready_baseline = Some(b);
            if let Err(e) = hgl_ai_tree::write_task(dir, f) {
                return ReadyRecovery::Failed(format!(
                    "no handoff: could not persist deferred Ready recovery under forge hold: {e}"
                ));
            }
            return ReadyRecovery::Deferred("forge hold active; Ready recovery deferred".into());
        }
        let after_comment_id = match known_pr {
            Some(pr) => {
                let from_baseline = baseline
                    .as_ref()
                    .filter(|b| b.pr == Some(pr))
                    .map_or(0, |b| b.comment_id);
                let from_task = if f.ready_pr == Some(pr) {
                    f.ready_comment_id.unwrap_or(0)
                } else {
                    0
                };
                from_baseline.max(from_task)
            }
            None => 0,
        };
        let allow_branch_scan = known_pr.is_none()
            && (baseline
                .as_ref()
                .and_then(|b| b.head.as_deref())
                .is_some_and(|before| before != head.as_str())
                || head != f.start);
        let lookup = self.deps.title.clone();
        let repo = task.repo.clone();
        let head_for_lookup = head.clone();
        let seat_name = name.as_str().to_string();
        let found = tokio::task::spawn_blocking(move || {
            lookup.posted_ready(
                &repo,
                &branch,
                &head_for_lookup,
                &seat_name,
                known_pr,
                after_comment_id,
                allow_branch_scan,
            )
        })
        .await;
        let posted = match found {
            Ok(Ok(Some(posted))) => posted,
            Ok(Ok(None)) => {
                clear_baseline(f);
                return ReadyRecovery::NonePosted;
            }
            Ok(Err(e)) => {
                tracing::warn!(
                    seat = %name,
                    task = %task,
                    head = %head,
                    error = %single_line(&e, 240),
                    "turn end: could not check for a posted Ready comment"
                );
                return ReadyRecovery::Failed(format!(
                    "no handoff: checking for a posted Ready comment at {} failed: {}",
                    &head[..8.min(head.len())],
                    single_line(&e, 240),
                ));
            }
            Err(e) => {
                tracing::warn!(
                    seat = %name,
                    task = %task,
                    "turn end: posted Ready check failed: {e}"
                );
                return ReadyRecovery::Failed(format!(
                    "no handoff: checking for a posted Ready comment failed: {}",
                    single_line(&e.to_string(), 240),
                ));
            }
        };
        f.ready_pr = Some(posted.pr);
        if turn_send.has_confirmed_ready_for(posted.pr, &posted.head) {
            f.ready_comment_id = Some(f.ready_comment_id.unwrap_or(0).max(posted.comment_id));
            f.ready_baseline = None;
            let _ = hgl_ai_tree::write_task(dir, f);
            return ReadyRecovery::AlreadyConfirmed;
        }
        let recipient = self.ready_recipient(&task.repo, &turn_send.controller);
        let msg_id = ready_recovery_msg_id(
            name,
            &task.repo,
            task.issue,
            posted.pr,
            &posted.head,
            posted.comment_id,
        );
        let body = format!(
            "[{}] ({}) Ready: {}#{} at {} (family {}, model {})\n\
             Ready comment {} posted on {}#{} at {} (task #{}); handoff note sent by \
             bridge at turn end.",
            turn_send.runtime,
            name,
            task.repo,
            posted.pr,
            posted.head,
            turn_send.family,
            turn_send.model,
            posted.comment_id,
            task.repo,
            posted.pr,
            posted.head,
            task.issue,
        );
        let pending = hgl_ai_proto::task_tree::PendingReady {
            pr: posted.pr,
            head: posted.head,
            comment_id: posted.comment_id,
            msg_id,
            recipient,
            body,
            floor: trigger_seq.max(1),
        };
        f.pending_ready = Some(pending.clone());
        if let Err(e) = hgl_ai_tree::write_task(dir, f) {
            return ReadyRecovery::Failed(format!(
                "no handoff: PR {}#{} has a Ready comment at {}, but persisting recovery state failed: {e}",
                task.repo,
                pending.pr,
                &pending.head[..8.min(pending.head.len())],
            ));
        }
        self.finish_pending_ready(name, dir, f, task, turn_send, job, &pending)
            .await
    }

    #[allow(clippy::too_many_arguments)]
    async fn finish_pending_ready(
        &self,
        name: &Seat,
        dir: &Path,
        f: &mut hgl_ai_tree::TaskFile,
        task: &TaskKey,
        turn_send: &crate::note_send::TurnContext,
        job: &Job,
        pending: &hgl_ai_proto::task_tree::PendingReady,
    ) -> ReadyRecovery {
        // Reconcile retained publication first (covers lost ack beyond the duplicate window).
        match self
            .bus
            .retained_note(&pending.recipient, pending.floor.max(1), &pending.msg_id)
            .await
        {
            Ok(Some(_seq)) => {
                f.ready_pr = Some(pending.pr);
                f.ready_comment_id = Some(f.ready_comment_id.unwrap_or(0).max(pending.comment_id));
                f.pending_ready = None;
                f.ready_baseline = None;
                let _ = hgl_ai_tree::write_task(dir, f);
                return ReadyRecovery::Recovered;
            }
            Ok(None) => {}
            Err(e) => {
                return ReadyRecovery::Failed(format!(
                    "no handoff: checking retained Ready note for {}#{} failed: {}",
                    task.repo,
                    pending.pr,
                    single_line(&e.to_string(), 240),
                ));
            }
        }
        if job.hold.is_some() {
            return ReadyRecovery::Deferred(
                "forge hold active while confirming pending Ready recovery".into(),
            );
        }
        match turn_send.check_push_state(f).await {
            Ok(crate::note_checks::PushState::Pushed(head))
                if head.eq_ignore_ascii_case(&pending.head) => {}
            Ok(_) => {
                f.ready_pr = Some(pending.pr);
                f.ready_comment_id = Some(f.ready_comment_id.unwrap_or(0).max(pending.comment_id));
                f.pending_ready = None;
                f.ready_baseline = None;
                let _ = hgl_ai_tree::write_task(dir, f);
                return ReadyRecovery::Withdrawn;
            }
            Err(why) => {
                return ReadyRecovery::Failed(format!(
                    "no handoff: could not verify pushed head for Ready recovery: {}",
                    single_line(&why, 240)
                ));
            }
        }
        let Some(branch) = f.branch.clone().filter(|b| !b.is_empty()) else {
            f.pending_ready = None;
            f.ready_baseline = None;
            let _ = hgl_ai_tree::write_task(dir, f);
            return ReadyRecovery::Withdrawn;
        };
        // Fence immediately before hub publication: PR must still be open at exact head and
        // `comment_id` must still be the standing Ready (not withdrawn by a same-head sendback).
        let lookup = self.deps.title.clone();
        let repo = task.repo.clone();
        let pr = pending.pr;
        let head = pending.head.clone();
        let seat_name = name.as_str().to_string();
        let comment_id = pending.comment_id;
        let confirmed = tokio::task::spawn_blocking(move || {
            lookup.confirm_ready(&repo, pr, &branch, &head, &seat_name, comment_id)
        })
        .await;
        match confirmed {
            Ok(Ok(true)) => {}
            Ok(Ok(false)) => {
                tracing::info!(
                    seat = %name,
                    task = %task,
                    pr = pending.pr,
                    head = %pending.head,
                    comment_id = pending.comment_id,
                    "Ready recovery fenced: PR closed, moved, or Ready comment withdrawn before send"
                );
                f.ready_pr = Some(pending.pr);
                f.ready_comment_id = Some(f.ready_comment_id.unwrap_or(0).max(pending.comment_id));
                f.pending_ready = None;
                f.ready_baseline = None;
                let _ = hgl_ai_tree::write_task(dir, f);
                return ReadyRecovery::Withdrawn;
            }
            Ok(Err(e)) => {
                return ReadyRecovery::Failed(format!(
                    "no handoff: could not confirm posted Ready comment on {}#{} at {}: {}",
                    task.repo,
                    pending.pr,
                    &pending.head[..8.min(pending.head.len())],
                    single_line(&e, 240),
                ));
            }
            Err(e) => {
                return ReadyRecovery::Failed(format!(
                    "no handoff: confirming posted Ready comment on {}#{} failed: {}",
                    task.repo,
                    pending.pr,
                    single_line(&e.to_string(), 240),
                ));
            }
        }
        match turn_send
            .publish_recovered_ready(self.bus, f, pending)
            .await
        {
            Ok(published) => {
                tracing::info!(
                    seat = %name,
                    task = %task,
                    pr = pending.pr,
                    head = %pending.head,
                    comment_id = pending.comment_id,
                    published,
                    "turn end: delivered Ready handoff note for PR comment"
                );
                f.ready_pr = Some(pending.pr);
                f.ready_comment_id = Some(f.ready_comment_id.unwrap_or(0).max(pending.comment_id));
                f.pending_ready = None;
                f.ready_baseline = None;
                let _ = hgl_ai_tree::write_task(dir, f);
                ReadyRecovery::Recovered
            }
            Err(e) => ReadyRecovery::Failed(format!(
                "no handoff: PR {}#{} has a Ready comment at {}, but sending the Ready handoff \
                 note failed: {}",
                task.repo,
                pending.pr,
                &pending.head[..8.min(pending.head.len())],
                single_line(&e, 240),
            )),
        }
    }

    /// The rule a passing cause is retried by, if the configuration writes one
    /// (hgl-ai#1023, seats.md 6).
    fn retry_rule(&self, cause: RetryCause) -> Option<&hgl_ai_config::RetryRule> {
        self.opts.retry.iter().find(|rule| rule.cause == cause)
    }
}

/// Outcome of checking or finishing turn-end Ready recovery (hgl-ai#1945).
enum ReadyRecovery {
    Recovered,
    AlreadyConfirmed,
    NonePosted,
    Withdrawn,
    Deferred(String),
    Failed(String),
}

fn unique_named_pr(notes: &[(u64, u64, Note)], repo: &str) -> Option<u64> {
    let prs = named_prs(notes, repo);
    (prs.len() == 1).then(|| prs[0])
}

fn ready_recovery_msg_id(
    seat: &Seat,
    repo: &str,
    issue: u64,
    pr: u64,
    head: &str,
    comment_id: u64,
) -> String {
    format!(
        "ready-recovery-{seat}-{repo}-{issue}-{pr}-{}-{comment_id}",
        &head[..12.min(head.len())]
    )
}

/// Why a turn that ended well with no handoff is still a failure: the runtime stopped
/// background tasks it left running, or it `owes` its task an answer.
fn silent_ending(owes: bool, stderr_tail: &str) -> Option<&'static str> {
    let stopped = stderr_tail
        .lines()
        .any(|l| l.contains("Background tasks still running") && l.contains("stopping them"));
    if stopped {
        Some("no handoff: the runtime stopped background tasks the turn left running")
    } else {
        owes.then_some(
            "no handoff: the turn ended with no handoff note, owner question or pending build",
        )
    }
}

/// The task tree's branch and recorded head, for a run's progress.
pub(crate) fn tree_progress(file: &hgl_ai_tree::TaskFile) -> String {
    let branch = file
        .branch
        .as_deref()
        .map_or_else(|| "detached".to_string(), |b| format!("branch {b}"));
    let head = file.head.as_deref().unwrap_or(&file.start);
    format!("{branch} at {}", head.get(..8).unwrap_or(head))
}

/// What the role knows of a failed run's progress (roles.md 8): the runtime's closing
/// summary and actions where the seat is captured, the tree's branch, and how long the
/// turn ran. Redacted and bounded like every event text; never model secrets.
fn failure_progress(
    draft: &record::Draft,
    file: Option<&hgl_ai_tree::TaskFile>,
    run: &proc::Run,
) -> String {
    let mut parts: Vec<String> = Vec::new();
    if let Some(summary) = draft.record.summary.as_deref()
        && !summary.trim().is_empty()
    {
        parts.push(format!("summary: {}", summary.trim()));
    }
    if !draft.record.actions.is_empty() {
        parts.push(format!("{} actions", draft.record.actions.len()));
    }
    if let Some(file) = file {
        parts.push(tree_progress(file));
    }
    let tail = run
        .stderr_tail
        .lines()
        .rev()
        .find(|l| !l.trim().is_empty())
        .unwrap_or("");
    if !tail.trim().is_empty() {
        parts.push(format!("last stderr: {}", tail.trim()));
    }
    let text = if parts.is_empty() {
        "no progress exposed".to_string()
    } else {
        parts.join("; ")
    };
    hgl_ai_proto::turns::sanitize_text(&text, None, 2048)
}

impl<B: BusApi> Execution<'_, B> {
    /// Commit and push what a turn left; the outcome goes to `work.json` and the log.
    async fn work_turn_end(&self, seat: &Seat, dir: &Path, file: &hgl_ai_tree::TaskFile) {
        let rules = match hgl_ai_tree::work::Rules::new(self.cfg) {
            Ok(r) => r,
            Err(e) => {
                tracing::warn!(%seat, "turn end: no commit: {e}");
                return;
            }
        };
        let (trees, d, f) = (self.trees.clone(), dir.to_path_buf(), file.clone());
        match tokio::task::spawn_blocking(move || trees.work_turn_end(&d, &f, &rules)).await {
            Ok(Ok(Ok(done))) => {
                if done.commit.is_some() || done.pushed {
                    tracing::info!(%seat, task = %file.task(), head = %done.head, commit = ?done.commit, pushed = done.pushed, "turn end: committed and pushed");
                }
            }
            Ok(Ok(Err(refused))) => {
                tracing::warn!(%seat, task = %file.task(), "turn end: {refused}");
            }
            Ok(Err(e)) => {
                tracing::warn!(%seat, task = %file.task(), "turn end: {}", single_line(&e.to_string(), 512))
            }
            Err(e) => tracing::warn!(%seat, task = %file.task(), "turn end: {e}"),
        }
    }
}

// A dirty or unreadable checkout cannot prove that the turn did no work.
fn clean_head(cwd: &Path) -> Option<Vec<u8>> {
    let git = |args: &[&str]| {
        std::process::Command::new("git")
            .current_dir(cwd)
            .args(args)
            .output()
            .ok()
            .filter(|o| o.status.success())
            .map(|o| o.stdout)
    };
    let status = git(&[
        "status",
        "--porcelain=v1",
        "--untracked-files=all",
        "--ignored=matching",
    ])?;
    if !status.is_empty() {
        return None;
    }
    git(&["rev-parse", "HEAD"])
}

/// Take `<dir>/turn.lock`, or the `Busy` outcome when another process holds it.
async fn take_lock(dir: &Path) -> Result<FileLock, Outcome> {
    let p = dir.join(lock::TURN_LOCK);
    match FileLock::turn_patiently(&p).await {
        Ok(Some(l)) => Ok(l),
        Ok(None) => Err(Outcome::Busy(lock::holders(&p))),
        Err(e) => Err(Outcome::PrepFailed(format!("{}: {e}", p.display()))),
    }
}

fn same_file(l: &FileLock, p: &Path) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        std::fs::metadata(p).is_ok_and(|m| l.id() == Some((m.dev(), m.ino())))
    }
    #[cfg(not(unix))]
    {
        let _ = (l, p);
        true
    }
}

fn save_session(dir: &Path, runtime: &str, id: &str) -> hgl_ai_tree::Result<()> {
    let mut f = hgl_ai_tree::read_task(dir)?;
    if f.sessions.get(runtime).map(String::as_str) != Some(id) {
        f.sessions.insert(runtime.to_string(), id.to_string());
        hgl_ai_tree::write_task(dir, &f)?;
    }
    Ok(())
}

/// `<dir>/<stem>.out|.err` (`<UTC>-<runtime>`), keeping the newest `keep` turns.
fn open_logs(
    dir: &Path,
    stem: &str,
    keep: usize,
) -> (Option<std::fs::File>, Option<std::fs::File>) {
    if std::fs::create_dir_all(dir).is_err() {
        return (None, None);
    }
    prune(dir, keep.saturating_sub(1) * 2);
    let open = |ext: &str| std::fs::File::create(dir.join(format!("{stem}.{ext}"))).ok();
    (open("out"), open("err"))
}

/// The turn's whole prompt in `<dir>/<stem>.md`, beside its logs; the newest `keep` kept.
fn record_prompt(dir: &Path, stem: &str, prompt: &str, keep: usize) -> std::io::Result<()> {
    std::fs::create_dir_all(dir)?;
    prune(dir, keep.saturating_sub(1));
    std::fs::write(dir.join(format!("{stem}.md")), prompt)
}

/// Remove the oldest files of `dir` (by name) until `keep` are left.
fn prune(dir: &Path, keep: usize) {
    if let Ok(rd) = std::fs::read_dir(dir) {
        let mut names: Vec<PathBuf> = rd.flatten().map(|e| e.path()).collect();
        names.sort();
        let excess = names.len().saturating_sub(keep);
        for p in names.into_iter().take(excess) {
            let _ = std::fs::remove_file(p);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// hgl-ai#1864: what a turn that ends well with no handoff still fails on.
    #[test]
    fn a_silent_ending_fails_on_stopped_tasks_or_an_owed_answer() {
        let stopped = "note\nBackground tasks still running 10m after the last turn: a, b; \
                       stopping them. Set CLAUDE_CODE_PRINT_BG_WAIT_CEILING_MS=0\n";
        assert!(silent_ending(false, stopped).is_some_and(|w| w.contains("background tasks")));
        assert!(silent_ending(true, "").is_some_and(|w| w.contains("no handoff note")));
        assert_eq!(silent_ending(false, "Background tasks still running"), None);
        assert_eq!(silent_ending(false, ""), None);
    }

    /// hgl-ai#1215: the prep-failed note carries the step and its error.
    #[test]
    fn a_failed_task_pr_lookup_reports_its_step_and_error() {
        assert_eq!(
            task_pr_error("PR lookup: unexpected response from pull request: no head.sha"),
            "could not check whether the task is a PR: PR lookup: unexpected response from \
             pull request: no head.sha"
        );
    }

    #[test]
    fn the_newest_handoff_is_an_assign_or_sendback() {
        let n = |seq, kind| classed(seq, kind, None);
        assert_eq!(newest_handoff(&[]), None);
        assert_eq!(
            newest_handoff(&[
                n(3, Kind::Assign),
                n(9, Kind::Approved),
                n(5, Kind::Sendback)
            ]),
            Some(5)
        );
        assert_eq!(newest_handoff(&[n(9, Kind::Question)]), None);
    }

    /// hgl-ai#1129: a provider's short flag value (`CLAUDE_CODE_ATTRIBUTION_HEADER=0`)
    /// must not corrupt the session id a turn records; the saved id resumes unchanged.
    #[test]
    fn a_short_flag_value_leaves_the_saved_session_id_resumable() {
        let dir = tempfile::tempdir().unwrap();
        let task = hgl_ai_tree::TaskFile {
            seat: Seat::new("w32").unwrap(),
            repo: "hgl-ai".into(),
            issue: 1129,
            review: false,
            head: None,
            branch: Some("codex/q1129-fix".into()),
            base: "origin/main".into(),
            main: None,
            start: "c".repeat(40),
            created_at: "20261205T000000Z".into(),
            conflicts: Vec::new(),
            stamp: None,
            earlier_fetched: false,
            set: Vec::new(),
            sessions: Default::default(),
            seq: None,
            families: Vec::new(),
            class: None,
            class_seq: None,
            handoff_seq: None,
            assign_done_seq: None,
            sequence_start: None,
            local_branch: None,
            ready_pr: None,
            ready_comment_id: None,
            ready_baseline: None,
            pending_ready: None,
        };
        hgl_ai_tree::write_task(dir.path(), &task).unwrap();
        // The masker a provider launch builds: every secret-shaped value of the provider
        // goes through `Masker::add`, the flag `0` among them.
        let mut masker = proc::Masker::default();
        masker.add(b"0");
        masker.add(b"fake-token-123456789");
        let id = "16ce0b0c-0d4f-4a1e-8f0a-9d3e5f7a1bc0";
        let mut parser = Parser::new(Runtime::Claude);
        for line in [
            format!(r#"{{"type":"system","session_id":"{id}"}}"#),
            format!(
                r#"{{"type":"result","subtype":"success","is_error":false,"session_id":"{id}"}}"#
            ),
        ] {
            parser.line(&masker.line(&line));
        }
        let parsed = parser.finish(true, "");
        assert_eq!(
            parsed.session_id.as_deref(),
            Some(id),
            "the stream reached the parser intact"
        );
        save_session(dir.path(), "claude", parsed.session_id.as_deref().unwrap()).unwrap();
        let saved = hgl_ai_tree::read_task(dir.path()).unwrap().sessions["claude"].clone();
        assert_eq!(saved, id, "the saved id is the session's id");
        let resolved = hgl_ai_config::Resolved {
            runtime: Runtime::Claude,
            profile: None,
            family: hgl_ai_proto::Family::Claude,
            model: "claude-opus-5-5".into(),
            effort: None,
        };
        let writable: Vec<PathBuf> = Vec::new();
        let input = TurnInput {
            prompt: "P",
            resolved: &resolved,
            resume: Some(&saved),
            cwd: dir.path(),
            writable: &writable,
            capture: false,
        };
        let args: Vec<String> = adapter::command(Path::new("claude"), &input)
            .args
            .iter()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        let at = args.iter().position(|a| a == "--resume").unwrap();
        assert_eq!(args[at + 1], id, "--resume carries the saved id unchanged");
    }

    /// hgl-ai#55: a kept tree's class follows the newest record, and the handoff that moved
    /// the task back from another tree sets it.
    #[test]
    fn a_kept_tree_starts_from_the_newest_class() {
        use TaskClass::*;
        let task = TaskKey {
            repo: "demo".into(),
            issue: 41,
        };
        let rec = |who: &str, class, class_seq, handoff_seq| TreeRecord {
            host: "build-1".into(),
            seat: hgl_ai_proto::Seat::new(who).unwrap(),
            task: task.clone(),
            review: false,
            path: String::new(),
            branch: None,
            created_at: "20261128T000000Z".into(),
            size_bytes: 0,
            families: Vec::new(),
            class,
            class_seq,
            seq: handoff_seq,
            handoff_seq,
            assign_done_seq: None,
            sequence_start: None,
        };
        let w1 = rec("w1", Some(Simple), Some(3), Some(3));
        let w2 = rec("w2", Some(Complex), Some(7), Some(7));
        let own = (w1.class, w1.class_seq);
        let start =
            |recs: &[TreeRecord], h| reused_start(own, Some(3), &w1.key(), recs, &task, &[h]);
        // Moved to w2 at 7, back at 9: w2's class, and the note at 9 moved it.
        let both = [w1.clone(), w2.clone()];
        assert_eq!(start(&both, 9), ((Some(Complex), Some(7)), Some(9)));
        let sb = |seq, c| classed(seq, Kind::Sendback, c);
        let (from, made_by) = start(&both, 9);
        assert_eq!(
            task_class(from, &[sb(9, None)], made_by),
            (Some(Complex), Some(7)),
            "no class: the interim tree's"
        );
        assert_eq!(
            task_class(from, &[sb(9, Some(Standard))], made_by),
            (Some(Standard), Some(9)),
            "the move's class sets it"
        );
        // Never moved: its own, and a lower sendback leaves it.
        assert_eq!(start(std::slice::from_ref(&w1), 9), (own, None));
        assert_eq!(start(&[], 9), (own, None), "the hub unread");
        // A note older than the other tree's handoff moved nothing, and the class keeps
        // the newer sequence, so the old note changes nothing.
        let (from, made_by) = start(&both, 5);
        assert_eq!((from, made_by), ((Some(Complex), Some(7)), None));
        assert_eq!(task_class(from, &[sb(5, Some(Standard))], made_by), from);
        // The own record newer than the other's: kept.
        let w2_old = rec("w2", Some(Complex), Some(2), Some(2));
        assert_eq!(start(&[w1.clone(), w2_old], 9), (own, None));
        // r1's batches on PR 75: the first handoff after w2's moved it back, as one note at a
        // time would, whatever came after it in the batch.
        let batch = |hs: &[u64]| reused_start(own, Some(3), &w1.key(), &both, &task, hs);
        let (from, made_by) = batch(&[11, 9]);
        assert_eq!(made_by, Some(9));
        assert_eq!(
            task_class(from, &[sb(9, None), sb(11, Some(Simple))], made_by),
            (Some(Complex), Some(7)),
            "a lower sendback after the move does not move it down"
        );
        let (from, made_by) = batch(&[9, 11]);
        assert_eq!(
            task_class(from, &[sb(9, Some(Standard)), sb(11, None)], made_by),
            (Some(Standard), Some(9)),
            "the move's own class"
        );
        assert_eq!(batch(&[]), ((Some(Complex), Some(7)), None));
        // r1's minor 3: a tree whose first turn never finished has no handoff yet; the note
        // that made it, delivered again, still moved the task.
        assert_eq!(
            reused_start(own, None, &w1.key(), &both, &task, &[9]).1,
            Some(9)
        );
        // Its own record again in the listing is not another tree.
        assert_eq!(
            start(&[rec("w1", Some(Simple), Some(3), Some(8))], 9),
            (own, None)
        );
    }

    #[test]
    fn notes_name_prs_only_in_the_same_repository() {
        let mut n = classed(1, Kind::Note, None);
        n.2.body = "Review demo#41, #42 and other/demo#43; #42.".into();
        assert_eq!(named_prs(&[n], "demo"), vec![41, 42]);
    }

    fn classed(seq: u64, kind: Kind, class: Option<TaskClass>) -> (u64, u64, Note) {
        let s = |x: &str| hgl_ai_proto::Seat::new(x).unwrap();
        let mut n = Note::new(s("claude"), s("w1"), kind, "x");
        n.class = class;
        (seq, 1, n)
    }

    #[test]
    fn assign_sets_the_class_and_a_sendback_only_moves_it_up() {
        use TaskClass::*;
        let a = |seq, c| classed(seq, Kind::Assign, Some(c));
        let sb = |seq, c| classed(seq, Kind::Sendback, c);
        let tc = |rec: Option<TaskClass>, notes: &[(u64, u64, Note)]| {
            task_class((rec, None), notes, None).0
        };
        assert_eq!(tc(None, &[a(1, Simple)]), Some(Simple));
        assert_eq!(tc(Some(Standard), &[sb(5, None)]), Some(Standard), "kept");
        assert_eq!(tc(None, &[sb(5, None)]), None, "an unclassed task stays so");
        assert_eq!(tc(Some(Simple), &[sb(5, Some(Standard))]), Some(Standard));
        assert_eq!(
            tc(Some(Complex), &[sb(5, Some(Simple))]),
            Some(Complex),
            "never down"
        );
        assert_eq!(tc(None, &[sb(5, Some(Standard))]), Some(Standard));
        assert_eq!(
            tc(Some(Complex), &[a(9, Simple)]),
            Some(Simple),
            "a new assign reclasses"
        );
        // Stream order, whatever order the batch arrived in.
        assert_eq!(
            tc(None, &[sb(7, Some(Complex)), a(3, Simple)]),
            Some(Complex)
        );
        let note = classed(2, Kind::Question, None);
        assert_eq!(tc(Some(Simple), &[note]), Some(Simple));
        // r3's finding 2: the sequence that set it is kept, and older notes change nothing.
        assert_eq!(
            task_class((None, None), &[a(3, Simple)], None),
            (Some(Simple), Some(3))
        );
        let up = (Some(Complex), Some(5));
        assert_eq!(
            task_class(up, &[a(3, Simple)], None),
            up,
            "an older assign again"
        );
        assert_eq!(
            task_class(up, &[a(5, Simple)], None),
            up,
            "the same note again"
        );
        assert_eq!(
            task_class(up, &[a(6, Simple)], None),
            (Some(Simple), Some(6)),
            "a newer one"
        );
        assert_eq!(
            task_class(up, &[sb(8, Some(Simple))], None),
            up,
            "a lower sendback"
        );
        // The sendback that made the tree of a task moved here sets its class.
        let moved = (Some(Complex), Some(5));
        assert_eq!(
            task_class(moved, &[sb(7, Some(Standard))], Some(7)),
            (Some(Standard), Some(7))
        );
        assert_eq!(task_class(moved, &[sb(7, Some(Standard))], None), moved);
        assert_eq!(
            task_class(moved, &[sb(7, None)], Some(7)),
            moved,
            "no class, no change"
        );
        assert_eq!(Simple.up(), Standard);
        assert_eq!(Standard.up(), Complex);
        assert_eq!(Complex.up(), Complex);
    }

    fn review(h: char) -> Option<Create> {
        Some(Create::Review {
            head: h.to_string().repeat(40),
            base: None,
            stamp: None,
        })
    }

    fn implement(t: &str) -> Option<Create> {
        Some(Create::Implement {
            title: t.into(),
            base: None,
        })
    }

    /// The bot's case (hgl-ai PR 1): an older review naked and delivered again after a
    /// newer one; the newer head is reviewed.
    #[test]
    fn the_latest_review_and_the_first_implement_by_sequence() {
        let head = |c: Option<(u64, Create)>| match c {
            Some((s, Create::Review { head, .. })) => (s, head),
            other => panic!("{other:?}"),
        };
        assert_eq!(
            head(choose_create(vec![(20, review('b')), (10, review('a'))])),
            (20, "b".repeat(40))
        );
        assert_eq!(
            head(choose_create(vec![
                (10, review('a')),
                (20, review('b')),
                (15, None)
            ])),
            (20, "b".repeat(40))
        );
        match choose_create(vec![(20, implement("late")), (10, implement("first"))]) {
            Some((10, Create::Implement { title, .. })) => assert_eq!(title, "first"),
            other => panic!("{other:?}"),
        }
        assert!(choose_create(vec![(1, None)]).is_none());
    }

    #[test]
    fn the_latest_pr_branch_is_prepared_with_all_verdict_heads() {
        let pr = |branch: &str, head: &str| {
            Some(Create::PullRequest {
                branch: branch.into(),
                verdict_heads: vec![head.repeat(40)],
                base: None,
            })
        };
        let Some((
            seq,
            Create::PullRequest {
                branch,
                verdict_heads,
                ..
            },
        )) = choose_create(vec![
            (20, pr("current", "b")),
            (10, pr("earlier", "a")),
            (5, implement("first")),
        ])
        else {
            panic!("expected PR verdict preparation");
        };
        assert_eq!(seq, 5);
        assert_eq!(branch, "current");
        assert_eq!(verdict_heads, ["b".repeat(40), "a".repeat(40)]);
    }

    /// hgl-ai#1944: controller turns are never bound to a task tree, even when a stale
    /// review or implementor tree exists on disk or an assign/review note arrives.
    #[test]
    fn controller_turns_always_plan_for_inbox_even_with_existing_task_trees() {
        struct NoPulls;
        impl hgl_ai_tree::clean::GitHubPulls for NoPulls {
            fn pulls_with(&self, _: &str, _: &str) -> Option<Vec<hgl_ai_tree::clean::Pull>> {
                None
            }
            fn pr_state(&self, _: &str, _: u64) -> Option<hgl_ai_tree::clean::PrState> {
                None
            }
        }
        let tmp = tempfile::tempdir().unwrap();
        let layout = hgl_ai_tree::Layout::new(tmp.path().to_path_buf()).unwrap();
        let cfg = Config::new("h");
        let trees = hgl_ai_tree::Trees::with(layout, "h", &cfg.github, hgl_ai_tree::Git::default());
        let task = TaskKey {
            repo: "demo".into(),
            issue: 1872,
        };
        let seat_cfg = |name: &str, role: Role| SeatConfig {
            name: Seat::new(name).unwrap(),
            role,
            binding: hgl_ai_config::Binding {
                profile: None,
                runtime: Runtime::Claude,
                family: None,
                tier: Some(hgl_ai_proto::Tier::Frontier),
                model: None,
                effort: None,
            },
            cost: None,
            qualities: Vec::new(),
            fallback: Vec::new(),
            memcap_gb: None,
            headless: role == Role::Controller,
        };
        let controller = seat_cfg("controller", Role::Controller);
        let reviewer = seat_cfg("r1", Role::Reviewer);
        // Seed stale review and implementor task directories for controller, plus a review
        // directory for r1, without spawning git.
        let head = "6d027623".repeat(5);
        for (seat_name, review) in [
            (&controller.name, true),
            (&controller.name, false),
            (&reviewer.name, true),
        ] {
            let dir = trees.layout().task_dir(seat_name, &task, review).unwrap();
            std::fs::create_dir_all(&dir).unwrap();
            let file: hgl_ai_tree::TaskFile = serde_json::from_value(serde_json::json!({
                "seat": seat_name.as_str(),
                "repo": "demo",
                "issue": 1872,
                "review": review,
                "head": head,
                "branch": "review/pr",
                "base": "origin/main",
                "start": head,
                "created_at": "20261213T000000Z",
            }))
            .unwrap();
            hgl_ai_tree::write_task(&dir, &file).unwrap();
        }
        let svc = Service::new(
            trees,
            Deps {
                closed: Arc::new(|_: &str, _: u64, _: bool| Some(false)),
                pr: Arc::new(NoPulls),
                title: Arc::new(|_: &str, _: u64| Ok("t".into())),
            },
        );
        for kind in [
            Kind::Note,
            Kind::Receipt,
            Kind::Ready,
            Kind::Review,
            Kind::Assign,
        ] {
            let mut n = Note::new(Seat::new("r1").unwrap(), controller.name.clone(), kind, "x");
            n.repo = Some("demo".into());
            n.issue = 1872;
            n.head = Some("4e888802".repeat(5));
            let plan = svc.plan(&controller, &n);
            assert_eq!(plan.target, Target::Inbox, "controller {kind}");
            assert!(plan.create.is_none(), "controller {kind}");
        }
        // Reviewers with an existing review tree still route to that tree.
        let mut follow = Note::new(
            controller.name.clone(),
            reviewer.name.clone(),
            Kind::Note,
            "x",
        );
        follow.repo = Some("demo".into());
        follow.issue = 1872;
        assert_eq!(
            svc.plan(&reviewer, &follow).target,
            Target::Tree { task, review: true }
        );
    }
}
