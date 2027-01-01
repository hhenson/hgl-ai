use axum::http::StatusCode;
use chrono::{DateTime, FixedOffset};
use serde_json::Value;
use std::collections::BTreeMap;

use crate::fact::exact_commit;
use crate::{ForgejoForge, MAX_JSON, MAX_LIST, PAGE_LIMIT, http, sha_at};

use super::{Activity, Anchor, Hole, NO_PUSH, Origin, Target, UPSTREAM, Unplaced};

/// One PR's branch in the activity feed of its repository.
pub(super) struct Feed<'a> {
    repo: &'a ForgejoForge,
    api: String,
    pr: u64,
    opener: i64,
    pull: &'a Value,
    /// The most bytes that one walk reads.
    limit: usize,
    pages: usize,
}

fn activity(row: &Value) -> Option<Activity> {
    let created = match &row["created"] {
        Value::Null => None,
        date => Some(super::date(date)?.timestamp()),
    };
    Some(Activity {
        created,
        activity: row["id"].as_u64().filter(|id| *id > 0)?,
    })
}

// Page numbers are offsets into a moving list. Remember the last complete
// row so that a changed total cannot cause a gap or count a push twice.
#[derive(Default)]
struct Cursor {
    last: Option<(Activity, Value)>,
    total: Option<usize>,
    width: usize,
    remaining: usize,
    seeking: bool,
    older_page: Option<usize>,
    page: usize,
}

impl Cursor {
    // None asks for another page before any row can be accepted.
    fn resume(
        &mut self,
        total: usize,
        rows: &[Value],
        ids: &[Activity],
    ) -> Result<Option<usize>, &'static str> {
        let changed = self.total.replace(total).is_some_and(|old| old != total);
        if changed {
            self.older_page = None;
        }
        let mut start = 0;
        if let Some((id, cursor)) = &self.last {
            // Inserts and removals can cancel in the count. Accept overlap
            // only when the boundary agrees and the page advances past it.
            let overlap = !changed && !self.seeking && ids.first().is_some_and(|first| first >= id);
            if overlap && ids.last().is_some_and(|last| last >= id) {
                return Err("activity rows out of order across pages");
            }
            if changed || self.seeking || overlap {
                self.seeking = true;
                let offset = ids.partition_point(|row| row > id);
                if ids.get(offset) == Some(id) {
                    if &rows[offset] != cursor {
                        return Err("activity changed at page boundary");
                    }
                    start = offset + 1;
                    self.seeking = false;
                    self.older_page = None;
                    self.remaining = total.saturating_sub((self.page - 1) * self.width + start);
                } else if offset == 0 && self.page > 1 {
                    self.older_page = Some(self.page);
                    self.page -= 1;
                    return Ok(None);
                } else if offset == rows.len() && !rows.is_empty() {
                    if self.older_page == Some(self.page + 1) {
                        return Err("missing activity between adjacent pages");
                    }
                    self.page += 1;
                    return Ok(None);
                } else {
                    return Err("missing activity at page boundary");
                }
            }
        } else {
            self.width = rows.len();
            self.remaining = total;
        }
        let (&id, row) = ids.last().zip(rows.last()).ok_or("empty page")?;
        self.last = Some((id, row.clone()));
        self.remaining = self.remaining.saturating_sub(rows.len() - start);
        self.page += 1;
        Ok(Some(start))
    }
}

struct History {
    /// The tip before `updates`. `None`: the feed has no row of the branch
    /// from before the PR, so the first update is the opening itself.
    before: Option<String>,
    updates: Vec<Value>,
    // A later reopen need not have a push of its own. Keep the feed
    // position of each reopen keyed by both timeline comment IDs.
    reopens: BTreeMap<(u64, u64), Activity>,
    /// The number of verified updates that precede `updates`.
    base: u64,
    /// The rows up to here are the opening's, or were verified before.
    settled: Activity,
    /// The last row of the first page. A row is seen late only near the top.
    recent: Activity,
    /// The read limit or the oldest kept row came before the anchor.
    cut: bool,
    /// Read past the PR's creation to the end of the feed, or to the start of
    /// the branch's task.
    whole: bool,
}

/// How the branch came to the live head.
#[derive(Debug)]
pub(super) struct Proof {
    /// The branch updates since the opening.
    pub updates: u64,
    pub anchor: Anchor,
}

/// As [`History`], with the opening proved.
struct Opened {
    initial: String,
    updates: Vec<Value>,
    reopens: BTreeMap<(u64, u64), Activity>,
    base: u64,
    settled: Activity,
    recent: Activity,
    /// As in [`History`].
    cut: bool,
}

impl Opened {
    fn reopen_action(&self, close: u64, reopen: u64) -> Option<(u64, Activity)> {
        self.reopens
            .get(&(close, reopen))
            .map(|&action| (reopen, action))
    }

    /// How many updates come before the reopen that this row follows, if the feed has
    /// shown that reopen.
    fn after_reopen(&self, row: &Target, progress: &super::Progress) -> Option<usize> {
        let (close, reopen) = row.reopen?;
        let (_, action) = progress
            .reopen_action
            .filter(|(id, _)| *id == reopen)
            .or_else(|| self.reopen_action(close, reopen))?;
        let before = |row: &Value| activity(row) <= Some(action);
        Some(self.updates.partition_point(before))
    }
}

impl History {
    // Two kinds of opening row can follow the create row in the feed, since
    // Forgejo queues them. After a 201 at the base, the missing opening row
    // needs the complete edge to that exact head. Where the branch has no
    // earlier row at all, its first push must be the head that the create
    // reply or the opening timeline row names. Neither is guessed.
    fn reconcile(
        mut self,
        origin: &Origin,
        opening: Option<&str>,
    ) -> Result<Opened, (StatusCode, &'static str)> {
        let verified = origin.anchor.is_some();
        let initial = match self.before.take() {
            Some(initial) if verified => initial,
            Some(initial) => match origin.empty.as_deref() {
                Some(opening) if initial != opening => {
                    self.settle(|first| transition(first, &initial).ok().filter(|h| h == opening))?
                }
                _ => initial,
            },
            None if self.whole && self.updates.is_empty() => {
                return Err((NO_PUSH, "no opening push"));
            }
            None => {
                let known = origin
                    .empty
                    .as_deref()
                    .or(origin.opening.as_deref())
                    .or(opening)
                    .ok_or((UPSTREAM, "unknown opening head"))?;
                self.settle(|first| {
                    sha_at(&push(first)?, "/HeadCommit/Sha1")
                        .filter(|head| *head == known)
                        .map(str::to_owned)
                })?
            }
        };
        Ok(Opened {
            initial,
            updates: self.updates,
            reopens: self.reopens,
            base: self.base,
            settled: self.settled,
            recent: self.recent,
            cut: self.cut,
        })
    }

    // Take the first update as the opening.
    fn settle(
        &mut self,
        head: impl FnOnce(&Value) -> Option<String>,
    ) -> Result<String, (StatusCode, &'static str)> {
        let first = self
            .updates
            .first()
            .ok_or((UPSTREAM, "missing first opening edge"))?;
        let opening = head(first).ok_or((UPSTREAM, "first edge conflicts with opening head"))?;
        self.settled = self
            .settled
            .max(activity(first).ok_or((UPSTREAM, "invalid opening activity"))?);
        self.updates.remove(0);
        Ok(opening)
    }
}

/// The task that the adaptor named when it opened the PR.
fn task_of(pull: &Value) -> Option<u64> {
    let body = pull["body"].as_str()?;
    let (header, _) = body.split_once("\n\n")?;
    if !body
        .lines()
        .any(|line| line.starts_with("<!-- forge-task-") && line.ends_with(" -->"))
    {
        return None;
    }
    let task = header.lines().next()?;
    task.strip_prefix("Closes #")
        .or_else(|| task.strip_prefix("Refs #"))
        .or_else(|| task.strip_prefix("Part of #"))?
        .parse()
        .ok()
}

/// The head in the timeline row that Forgejo writes with the PR itself. A
/// first push has the same shape, so only the PR's own time tells them apart.
fn opening_row<'a>(timeline: &'a Value, pull: &Value, opener: i64) -> Option<String> {
    let row: &'a Value = timeline
        .as_array()?
        .iter()
        .find(|row| row["type"] == "pull_push")?;
    let push: super::Push = serde_json::from_str(row["body"].as_str()?).ok()?;
    (super::actor(&row["user"]) == Some(opener)
        && !push.is_force_push
        && super::date(&row["created_at"])? == super::date(&pull["created_at"])?)
    .then(|| push.commit_ids.last().cloned())
    .flatten()
}

pub(in crate::adaptor) async fn opening_head(
    repo: &ForgejoForge,
    pr: u64,
    pull: &Value,
) -> Result<String, StatusCode> {
    let mut feed = Feed::new(repo, pr, pull)?;
    Ok(feed.opened(None, &Origin::default()).await?.initial)
}

// A reopen delivery can already see post-reopen updates before their
// push rows exist. Never infer the end of the closure from the feed tip.
pub(in crate::adaptor) async fn reopen_boundary(
    repo: &ForgejoForge,
    pr: u64,
    pull: &Value,
    close: u64,
    origin: &Origin,
) -> Result<Option<(u64, Activity)>, StatusCode> {
    if !local_head(repo, pull) {
        return Ok(None);
    }
    let mut feed = Feed::new(repo, pr, pull)?;
    let timeline = super::timeline(repo, &feed.api, pr).await?;
    let mut rows = timeline
        .as_array()
        .ok_or(UPSTREAM)?
        .iter()
        .rev()
        .filter(|row| matches!(row["type"].as_str(), Some("close" | "reopen")));
    let (Some(reopened), Some(closed)) = (rows.next(), rows.next()) else {
        return Ok(None);
    };
    if closed["type"] != "close" || closed["id"] != close || reopened["type"] != "reopen" {
        return Ok(None);
    }
    let id = reopened["id"]
        .as_u64()
        .filter(|id| *id > close)
        .ok_or(UPSTREAM)?;
    let opened = feed.opened(Some(&timeline), origin).await?;
    Ok(opened.reopen_action(close, id))
}

// Open periods have one row per update, including empty ranges. Only
// between periods can activity lack a row. Match entire contiguous runs,
// leaving enough edges for every later run. The final run must end at
// the live tip, including when it already contains a published push.
fn positions(
    tips: &[String],
    feed: &Opened,
    targets: &[Target],
    progress: &super::Progress,
) -> Result<Vec<usize>, StatusCode> {
    let updates = &feed.updates;
    let mut positions = Vec::with_capacity(targets.len());
    let mut consumed = 0;
    for run in targets.chunk_by(|_, next| next.reopen.is_none()) {
        let remaining = targets.len() - positions.len();
        let latest = updates.len().checked_sub(remaining).ok_or(UPSTREAM)?;
        // A hook or scan can publish a timeline ID before its activity
        // position is verified. Locate the earliest complete match for
        // a published run independently of the live tip. The final
        // length check then rejects activity beyond that match until
        // the missing timeline rows arrive.
        let mut first = if remaining == run.len() && run[0].id > progress.through {
            latest
        } else {
            consumed
        };
        // The activity pair can arrive after the reopen snapshot.
        // With no matching pair, retain the earliest candidate.
        if let Some(prefix) = feed.after_reopen(&run[0], progress) {
            first = first.max(prefix);
        }
        let last = if run[0].reopen.is_some() { latest } else { 0 };
        let start = (first..=last)
            .find(|&start| {
                run.iter().enumerate().all(|(offset, row)| {
                    let edge = start + offset;
                    row.before.as_ref().is_none_or(|sha| sha == &tips[edge])
                        && row.head.as_ref().is_none_or(|sha| sha == &tips[edge + 1])
                        && progress.verified_position.is_none_or(|(id, count)| {
                            row.id != id || count == feed.base + (edge + 1) as u64
                        })
                })
            })
            .ok_or(UPSTREAM)?;
        consumed = start + run.len();
        positions.extend(start..consumed);
    }
    if consumed != updates.len() {
        return Err(UPSTREAM);
    }
    Ok(positions)
}

// Forgejo can record a push in the feed and never write its timeline row, so waiting
// for the row does not end (hgl-ai#7278). The feed is still the whole chain of
// updates. Where the last row is of the push to the live head, and the branch was
// there only once, no other visit can be meant. The rows before it take the latest
// updates that they fit, in order. The rest of the updates have no row.
fn positions_with_lost_rows(
    tips: &[String],
    feed: &Opened,
    targets: &[Target],
    progress: &super::Progress,
) -> Option<Vec<usize>> {
    let (tip, earlier) = tips.split_last()?;
    let last = targets.last()?;
    // Unread activity is not a lost row.
    if feed.cut || last.head.as_ref() != Some(tip) || earlier.contains(tip) {
        return None;
    }
    let mut positions = Vec::with_capacity(targets.len());
    let mut end = feed.updates.len();
    for row in targets.iter().rev() {
        // A visit of the closed period is none of a push after it.
        let first = match row.reopen {
            Some(_) => feed.after_reopen(row, progress)?,
            None => 0,
        };
        let edge = (first..end).rev().find(|&edge| {
            row.before.as_ref().is_none_or(|sha| sha == &tips[edge])
                && row.head.as_ref().is_none_or(|sha| sha == &tips[edge + 1])
                && progress.verified_position.is_none_or(|(id, count)| {
                    row.id != id || count == feed.base + (edge + 1) as u64
                })
        })?;
        positions.push(edge);
        end = edge;
    }
    positions.reverse();
    (positions.last() == Some(&(feed.updates.len() - 1))).then_some(positions)
}

impl Opened {
    // Leave the rows of the newest page to be read again. Their order in
    // the feed is not yet certain, unlike the order of the branch updates.
    fn anchor(
        &self,
        tips: &[String],
        targets: &[Target],
        positions: &[usize],
        push: u64,
        lost_rows: bool,
    ) -> Anchor {
        let mut place = self.settled.max(self.recent);
        let mut edges = self
            .updates
            .partition_point(|row| activity(row) <= Some(place));
        let last = targets
            .iter()
            .zip(positions)
            .take_while(|(_, position)| **position < edges)
            .last()
            .map(|(target, position)| (target.id, position + 1));
        // The row of an update can come after all. Then it needs that update.
        if lost_rows {
            let matched = last.map_or(0, |(_, edges)| edges);
            if matched < edges {
                edges = matched;
                let before = edges.checked_sub(1).map(|edge| &self.updates[edge]);
                place = before.and_then(activity).unwrap_or(self.settled);
            }
        }
        let last = last.map(|(push, _)| push);
        // Without a push row an unread opening row could follow.
        let push = last.unwrap_or(push);
        if edges > 0 && push == 0 {
            place = self.settled;
            edges = 0;
        }
        // A replay with missing timeline rows needs the reopen even when
        // the retained updates all follow it. Drop pairs once the saved
        // push has passed them. Newer activities will be read again.
        let reopens = self
            .reopens
            .iter()
            .filter_map(|(&pair, &action)| {
                (pair.1 > push && action <= place).then_some((pair, action))
            })
            .collect();
        Anchor {
            place,
            head: tips[edges].clone(),
            updates: self.base + edges as u64,
            push,
            reopens,
        }
    }
}

impl<'a> Feed<'a> {
    pub(super) fn new(
        repo: &'a ForgejoForge,
        pr: u64,
        pull: &'a Value,
    ) -> Result<Self, StatusCode> {
        Ok(Self {
            repo,
            api: repo.repo_api(&repo.repo).map_err(|_| UPSTREAM)?,
            pr,
            opener: super::actor(&pull["user"]).ok_or(UPSTREAM)?,
            pull,
            limit: MAX_LIST,
            pages: 0,
        })
    }

    async fn opened(
        &mut self,
        timeline: Option<&Value>,
        origin: &Origin,
    ) -> Result<Opened, StatusCode> {
        let history = self.history(origin.anchor.as_ref()).await?;
        let failed = |(status, reason)| {
            self.failed(reason);
            status
        };
        let known = origin.empty.is_some() || origin.opening.is_some();
        if !history.cut && (history.before.is_some() || known) {
            return history.reconcile(origin, None).map_err(failed);
        }
        let read;
        let timeline = if let Some(timeline) = timeline {
            timeline
        } else {
            read = super::timeline(self.repo, &self.api, self.pr).await?;
            &read
        };
        // Rows after the anchor can be missing. Updates to an open PR have
        // their own timeline rows, which then stay unmatched. Those to a
        // closed PR do not, so a closure since the anchor settles nothing.
        if history.cut
            && let Some(anchor) = &origin.anchor
            && timeline.as_array().ok_or(UPSTREAM)?.iter().any(|row| {
                row["type"] == "close" && row["id"].as_u64().is_none_or(|id| id > anchor.push)
            })
        {
            return Err(self.failed("read cut before closure"));
        }
        let opening = opening_row(timeline, self.pull, self.opener);
        history
            .reconcile(origin, opening.as_deref())
            .map_err(failed)
    }

    pub(super) async fn prove_first_push(
        &mut self,
        timeline: &Value,
        mut origin: Origin,
        after_reopen: bool,
    ) -> Result<(), StatusCode> {
        // A later anchor has left the first push behind.
        origin.anchor = origin.anchor.filter(|anchor| anchor.updates == 0);
        let history = self.opened(Some(timeline), &origin).await?;
        let mut tip = history.initial;
        for action in &history.updates {
            tip = transition(action, &tip)?;
            if self.pull["head"]["sha"] == tip {
                return (action["act_user_id"].as_i64() == Some(self.opener))
                    .then_some(())
                    .ok_or(UPSTREAM);
            }
            if !after_reopen {
                break;
            }
        }
        Err(UPSTREAM)
    }

    // The live ref can visit B repeatedly while the timeline still ends at
    // an earlier B. Check the full chain of ref updates and match every
    // PR push in order before using the final ID for a binding.
    pub(super) async fn prove_current(
        &mut self,
        timeline: &Value,
        targets: &[Target],
        progress: &super::Progress,
        preserve_visits: bool,
    ) -> Result<Option<Proof>, Unplaced> {
        let pull = self.pull;
        let origin = progress.origin();
        let mut feed = self.opened(Some(timeline), &origin).await?;
        let updates = &feed.updates;
        // A published opening row can disappear from a later timeline.
        // A background proof can also be ahead of publication. Never skip
        // that prefix until this timeline confirms the unpublished push.
        let mut matched_push = origin.anchor.as_ref().map_or(0, |anchor| anchor.push);
        let prefix = targets.partition_point(|row| row.id <= matched_push);
        if matched_push > progress.through
            && targets[..prefix]
                .last()
                .is_none_or(|row| row.id != matched_push)
        {
            self.failed("timeline missing the anchored push");
            return Err(Unplaced::Unproved);
        }
        let targets = &targets[prefix..];
        // Forgejo can include an opening snapshot as the first pull_push.
        // An empty range occupies a row but supplies no target.
        let targets = match targets {
            [opening, rest @ ..]
                if feed.base == 0
                    && opening.reopen.is_none()
                    && opening.before.is_none()
                    && (opening.head.as_ref() == Some(&feed.initial)
                        || (opening.head.is_none() && rest.len() == updates.len())) =>
            {
                matched_push = opening.id;
                rest
            }
            rows => rows,
        };
        let mut tips = vec![feed.initial.clone()];
        for (index, action) in updates.iter().enumerate() {
            let tip = tips.last().ok_or(UPSTREAM)?;
            // Every later history has this row too, so another push does not help.
            edge(action).ok_or_else(|| self.failed("invalid push range"))?;
            let next = transition(action, tip).map_err(|_| {
                // Rows past the read limit are unread, not missing.
                self.failed("disconnected push range");
                let later = &updates[index + 1..];
                let hole = (!feed.cut).then(|| hole(action, tip, later)).flatten();
                hole.map_or(Unplaced::Unproved, Unplaced::Hole)
            })?;
            tips.push(next);
        }
        let tip = tips.last().ok_or(UPSTREAM)?;
        if pull["head"]["sha"] != *tip {
            self.failed("feed tip differs from live head");
            return Err(Unplaced::Unproved);
        }
        let (positions, lost_rows) = match positions(&tips, &feed, targets, progress) {
            Ok(positions) => (positions, false),
            Err(_) => positions_with_lost_rows(&tips, &feed, targets, progress)
                .map(|positions| (positions, true))
                .ok_or_else(|| {
                    self.failed("timeline does not match activity");
                    Unplaced::Unproved
                })?,
        };
        if preserve_visits {
            // Only edges through the last published target are settled.
            // The first edge after it may itself lack a timeline row.
            let published = targets.partition_point(|row| row.id <= progress.through);
            let first = positions[..published].last().map_or(0, |edge| edge + 1);
            if let Some(row) = updates.get(first) {
                let mut before = activity(row).ok_or(UPSTREAM)?;
                // IDs are positive. This exclusive boundary retains the
                // push even when it has aged off the newest page.
                before.activity -= 1;
                feed.recent = feed.recent.min(before);
            }
        }
        let anchor = feed.anchor(&tips, targets, &positions, matched_push, lost_rows);
        let mut remaining = targets.iter().zip(positions).peekable();
        let mut visits = 0;
        let mut pending = progress.moves.as_slice();
        // A legacy cursor may name a later publication than the original
        // opening. Never count the opening itself as a pending ref move.
        let mut indexed = progress.indexed.clone();
        // The preceding head, where the pull request was shown at it not earlier than the
        // first new push. It can have lagged, or the branch can have been there again:
        // the histories have no such return, but they can both be behind.
        let mut doubt = None;
        let mut first = true;
        let mut unmatched = false;
        for (edge, pair) in tips.windows(2).enumerate() {
            let &(target, position) = remaining.peek().ok_or(UPSTREAM)?;
            let matched = edge == position;
            if matched {
                remaining.next();
            } else if target.id > progress.through {
                unmatched = true;
            }
            // Only the first transition beyond the saved position can
            // explain a revision at the preceding head without a return.
            // One that is not older than that push can be a return. A later
            // push to another head shows both histories past its time, so a
            // return would be among the updates here.
            if first && target.id > progress.through {
                first = false;
                // A push with no row is not later than the next one that has a row.
                if (matched || lost_rows)
                    && let Some(&at) = progress.revisions.get(&pair[0])
                    && indexed.remove(&pair[0])
                {
                    let later = targets
                        .last()
                        .is_some_and(|last| last.created > at && last.head != target.head);
                    doubt = (at >= target.created && !later).then_some(&pair[0]);
                }
            }
            // The ref transition supplies the target even if the timeline
            // range was empty. It still counts as a visit in the gap.
            if target.id > progress.through {
                indexed.remove(&pair[1]);
                doubt = doubt.filter(|head| *head != &pair[1]);
                if tip == &pair[1] {
                    visits += 1;
                }
                if let Some((next, rest)) = pending.split_first()
                    && next == &pair[1]
                {
                    pending = rest;
                }
            }
        }
        let reason = if !indexed.is_empty() {
            Some("unmatched indexed head")
        } else if !pending.is_empty() {
            Some("unmatched observed move")
        } else if doubt.is_some() {
            Some("ambiguous revision before push")
        } else if unmatched && visits > 1 {
            Some("repeated visit with missing push")
        } else if !progress.identifies_visit(tip, visits) {
            Some("ambiguous visit to live head")
        } else {
            None
        };
        if let Some(reason) = reason {
            self.failed(reason);
            return Ok(None);
        }
        Ok(Some(Proof {
            updates: feed.base + updates.len() as u64,
            anchor,
        }))
    }

    /// When the task of the PR was made. Its branch is not older.
    async fn task_made(&self) -> Result<Option<DateTime<FixedOffset>>, StatusCode> {
        let Some(issue) = task_of(self.pull) else {
            return Ok(None);
        };
        let path = format!("{}/issues/{issue}", self.api);
        let issue = self
            .repo
            .get_opt("task of a PR", &path, MAX_JSON)
            .await
            .map_err(crate::adaptor::read::provider_error)?;
        Ok(issue.and_then(|issue| super::date(&issue["created_at"])))
    }

    fn failed(&self, reason: &'static str) -> StatusCode {
        tracing::warn!(repo=%self.repo.repo, pr=self.pr, pages=self.pages, reason, "branch activity read failed");
        UPSTREAM
    }

    // Read the newest-first feed through the last ref activity before
    // creation, or to the anchor. Rows that arrive during the read move the
    // older ones to later pages: go on after the last row that was taken, so
    // that no move is counted twice. The read shows the feed as its first page
    // found it.
    async fn history(&mut self, anchor: Option<&Anchor>) -> Result<History, StatusCode> {
        // The base repo token only reads the configured repository's own feed.
        if !local_head(self.repo, self.pull) {
            return Err(self.failed("head outside repository"));
        }
        let branch = self.pull["head"]["ref"]
            .as_str()
            .ok_or_else(|| self.failed("missing branch"))?;
        let reference = format!("refs/heads/{branch}");
        let number = self.pr.to_string();
        let mut found = History {
            before: anchor.map(|anchor| anchor.head.clone()),
            updates: Vec::new(),
            reopens: anchor
                .into_iter()
                .flat_map(|a| a.reopens.iter().copied())
                .collect(),
            base: anchor.map_or(0, |anchor| anchor.updates),
            settled: anchor.map(|anchor| anchor.place).unwrap_or_default(),
            recent: Activity::default(),
            cut: false,
            whole: false,
        };
        let finish = |mut found: History| {
            found.updates.reverse();
            Ok(found)
        };
        let mut pending_reopen = None;
        let mut opened = false;
        // The branch's own creation has an empty row. No push precedes it.
        let mut born = false;
        let mut passed = false;
        let mut cursor = Cursor {
            page: 1,
            ..Default::default()
        };
        let mut bytes = 0usize;
        self.pages = 0;
        let mut limit = "page limit";
        let made = super::date(&self.pull["created_at"]);
        let mut task = None;
        let mut opened_on = 0;
        while self.pages < http::MAX_PAGES {
            self.pages += 1;
            let pages = self.pages;
            let failed = |reason| self.failed(reason);
            if opened && pages == opened_on + 2 {
                task = self.task_made().await.map_err(|_| failed("task lookup"))?;
            }
            let page = cursor.page;
            let url = self.repo.url(&format!(
                "{}/activities/feeds?page={page}&limit={PAGE_LIMIT}",
                self.api
            ));
            let reply = self
                .repo
                .fetch(&url, http::JSON, MAX_JSON, "adaptor PR ref activity")
                .await
                .inspect_err(crate::adaptor::read::remember)
                .map_err(|_| failed("page request"))?
                .ok_or_else(|| failed("missing page"))?;
            let total = reply
                .header("x-total-count")
                .and_then(|count| count.parse::<usize>().ok())
                .ok_or_else(|| failed("invalid total"))?;
            bytes = bytes.saturating_add(reply.body.len());
            if bytes > self.limit {
                limit = "byte limit";
                break;
            }
            let rows: Vec<Value> =
                serde_json::from_str(&reply.body).map_err(|_| failed("invalid page"))?;
            let ids = rows
                .iter()
                .map(activity)
                .collect::<Option<Vec<_>>>()
                .ok_or_else(|| failed("invalid activity ID or creation time"))?;
            if ids.windows(2).any(|pair| pair[0] <= pair[1]) {
                return Err(failed("activity rows out of order"));
            }
            let Some(start) = cursor.resume(total, &rows, &ids).map_err(failed)? else {
                continue;
            };
            if pages == 1 {
                found.recent = *ids.last().ok_or_else(|| failed("empty first page"))?;
            }
            for (row, id) in rows.into_iter().zip(ids).skip(start) {
                passed = anchor.is_some_and(|anchor| id <= anchor.place);
                // Only the close of a reopen above the anchor is still wanted.
                if passed && pending_reopen.is_none() {
                    return finish(found);
                }
                let since = if opened { task } else { made };
                if anchor.is_none()
                    && let (Some(since), Some(at)) = (since, super::date(&row["created"]))
                    && at < since
                {
                    if !opened {
                        return Err(failed("missing PR creation"));
                    }
                    found.whole = true;
                    return finish(found);
                }
                let this_pr = || {
                    row["content"].as_str().is_some_and(|text| {
                        serde_json::from_str::<Vec<String>>(text)
                            .ok()
                            .is_some_and(|fields| fields.first() == Some(&number))
                    })
                };
                // Newest first, so a reopen precedes its close. Pair only
                // adjacent status actions for this PR, even across pages.
                if !opened && row["op_type"] == "reopen_pull_request" && this_pr() {
                    pending_reopen = row["comment_id"].as_u64().map(|comment| (comment, id));
                } else if !opened && row["op_type"] == "close_pull_request" && this_pr() {
                    if let (Some((reopen, action)), Some(close)) =
                        (pending_reopen.take(), row["comment_id"].as_u64())
                        && close > 0
                        && close < reopen
                        && found.reopens.insert((close, reopen), action).is_some()
                    {
                        return Err(failed("duplicate reopen"));
                    }
                } else if passed {
                    continue;
                } else if row["op_type"] == "create_pull_request"
                    && row["act_user_id"].as_i64() == Some(self.opener)
                    && this_pr()
                {
                    if opened {
                        return Err(failed("duplicate PR creation"));
                    }
                    opened = true;
                    opened_on = pages;
                    found.settled = id;
                    if born {
                        return finish(found);
                    }
                } else if row["ref_name"] == reference {
                    // An older row now belongs to a branch that was deleted
                    // and made again. Its updates do not form one history.
                    if born {
                        return Err(failed("recreated branch"));
                    }
                    if row["op_type"] == "commit_repo" && row["content"] == "" {
                        if anchor.is_some() {
                            return Err(failed("branch created after anchor"));
                        }
                        born = true;
                        if opened {
                            return finish(found);
                        }
                    } else if opened {
                        let prior = push(&row).ok_or_else(|| failed("invalid opening push"))?;
                        let initial = sha_at(&prior, "/HeadCommit/Sha1")
                            .ok_or_else(|| failed("invalid opening head"))?;
                        found.before = Some(initial.to_owned());
                        return finish(found);
                    } else {
                        found.updates.push(row);
                    }
                }
            }
            if cursor.remaining == 0 {
                if opened {
                    found.whole = true;
                    return finish(found);
                }
                limit = "end of feed before opening or anchor";
                break;
            }
        }
        if anchor.is_none() || cursor.seeking {
            return Err(self.failed(limit));
        }
        found.cut = !passed;
        finish(found)
    }
}

// The PR was read before the feed. Only an update to the observed head
// can bound its position. Retain the full length separately to tell if
// the feed advanced between live reads.
pub(in crate::adaptor) async fn activity_position(
    repo: &ForgejoForge,
    pr: u64,
    pull: &Value,
    origin: &Origin,
) -> Result<(u64, u64, Option<String>), StatusCode> {
    let mut feed = Feed::new(repo, pr, pull)?;
    let opened = feed.opened(None, origin).await?;
    let mut tip = opened.initial;
    let mut position = if pull["head"]["sha"] == tip {
        opened.base
    } else {
        0
    };
    let mut first = None;
    for (index, action) in opened.updates.iter().enumerate() {
        tip = transition(action, &tip)?;
        // Claim replay may later prove this edge was the opening.
        if index == 0 && origin.empty.is_none() && origin.anchor.is_none() {
            first = Some(tip.clone());
        }
        if pull["head"]["sha"] == tip {
            position = opened.base + index as u64 + 1;
        }
    }
    Ok((position, opened.base + opened.updates.len() as u64, first))
}

fn transition(action: &Value, previous: &str) -> Result<String, StatusCode> {
    let (before, head) = edge(action).ok_or(UPSTREAM)?;
    if head == previous || before != previous {
        return Err(UPSTREAM);
    }
    Ok(head)
}

/// The heads that the row says the branch went from and to.
fn edge(action: &Value) -> Option<(String, String)> {
    let after = push(action)?;
    let head = sha_at(&after, "/HeadCommit/Sha1")?;
    let (_, range) = after["CompareURL"].as_str()?.rsplit_once("/compare/")?;
    let (before, to) = range.split_once("...")?;
    (to == head).then(|| (before.to_owned(), head.to_owned()))
}

/// The row starts at another head than `previous`, where the row before it ended.
/// A push to that head among the `later` rows can be out of order, so none is missing.
fn hole(action: &Value, previous: &str, later: &[Value]) -> Option<Hole> {
    let (missing, after) = edge(action)?;
    let shown = later
        .iter()
        .filter_map(edge)
        .any(|(_, head)| head == missing);
    (missing != previous && !shown && exact_commit(&missing)).then(|| Hole {
        before: previous.to_owned(),
        missing,
        after,
    })
}

fn push(action: &Value) -> Option<Value> {
    if action["op_type"] != "commit_repo" {
        return None;
    }
    serde_json::from_str(action["content"].as_str()?).ok()
}

pub(in crate::adaptor) fn local_head(repo: &ForgejoForge, pull: &Value) -> bool {
    pull["head"]["repo"]["full_name"]
        .as_str()
        .is_some_and(|name| name.eq_ignore_ascii_case(&repo.full(&repo.repo)))
}

#[cfg(test)]
mod tests {
    use super::super::{Progress, observe};
    use super::*;
    use crate::{http::scripted::Scripted, provider};
    use serde_json::json;
    use std::sync::Arc;

    const A: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    const B: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
    const C: &str = "cccccccccccccccccccccccccccccccccccccccc";
    const AT: &str = "2026-12-18T17:00:01Z";

    async fn current_position(
        repo: &ForgejoForge,
        pr: u64,
        pull: &Value,
        seen: &Progress,
        moved: bool,
        signed: Option<u64>,
    ) -> Result<(Option<u64>, u64), StatusCode> {
        super::super::current_position(repo, pr, pull, seen, moved, signed)
            .await
            .map(|found| (found.push, found.updates))
            .map_err(StatusCode::from)
    }

    // The branch was made at A before PR 7, and B is its one verified push.
    // The walk stops after one page, which is newer than the anchor.
    async fn cut(updates: Vec<Value>, timeline: Value, head: &str) -> Option<(u64, Anchor)> {
        let mut feed = updates;
        feed.push(json!({"id":30,"op_type":"commit_repo","act_user_id":9,
            "ref_name":"refs/heads/other","content":""}));
        let page = json!(feed).to_string();
        let path = "repos/Owner/alpha/activities/feeds";
        let script = Scripted::new("https://forge.example.test/api/v1")
            .page(&format!("{path}?page=1&limit=50"), &page, 90, None)
            .page(&format!("{path}?page=2&limit=50"), &page, 90, None);
        let repo = provider(Arc::new(script));
        let pull = json!({"user":{"id":7},"updated_at":AT,"head":{"sha":head,"ref":"work",
            "repo":{"full_name":"Owner/alpha"}}});
        let progress = serde_json::from_value(json!({"through":82,"updates":1,"moves":[],
            "anchor":{"activity":13,"head":B,"updates":1,"push":82}}))
        .unwrap();
        let mut feed = Feed::new(&repo, 7, &pull).unwrap();
        feed.limit = page.len();
        let targets: Vec<_> = timeline
            .as_array()
            .unwrap()
            .iter()
            .filter(|row| row["type"] == "pull_push")
            .map(|row| Target {
                id: row["id"].as_u64().unwrap(),
                before: None,
                head: serde_json::from_str::<super::super::Push>(row["body"].as_str().unwrap())
                    .unwrap()
                    .commit_ids
                    .pop(),
                created: super::super::date(&row["created_at"]).unwrap(),
                reopen: None,
            })
            .collect();
        let proof = feed
            .prove_current(&timeline, &targets, &progress, false)
            .await;
        // What was not read is not missing.
        assert!(!matches!(proof, Err(Unplaced::Hole(_))), "{proof:?}");
        let proof = proof.ok().flatten()?;
        Some((proof.updates, proof.anchor))
    }

    #[tokio::test(start_paused = true)]
    async fn an_anchor_beyond_the_read_limit_needs_the_timeline_to_show_no_loss() {
        let rows = |more: &[Value]| json!([&[push(81, A), push(82, B)], more].concat());
        // Nothing moved, or every move is on the page that was read.
        let (count, anchor) = cut(vec![], rows(&[]), B).await.unwrap();
        assert_eq!((count, anchor.place.activity, anchor.push), (1, 30, 82));
        let (count, anchor) = cut(vec![action(31, B, C)], rows(&[push(83, C)]), C)
            .await
            .unwrap();
        assert_eq!((count, anchor.updates, anchor.push), (2, 1, 82));
        // The missing rows held a move, a round trip or a closed period.
        let close = json!({"type":"close","id":83,"user":{"id":7},"created_at":AT});
        for (updates, more, head) in [
            (vec![], vec![push(83, C)], C),
            (vec![], vec![push(83, C), push(84, B)], B),
            (vec![action(31, A, C)], vec![push(83, A), push(84, C)], C),
            (vec![], vec![close], B),
        ] {
            assert_eq!(cut(updates, rows(&more), head).await, None, "{more:?}");
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_shrinking_feed_resumes_at_the_same_row_or_rejects_a_changed_one() {
        let path = |page| format!("repos/Owner/alpha/activities/feeds?page={page}&limit=50");
        let pull = json!({"user":{"id":7},"head":{"sha":B,"ref":"work",
            "repo":{"full_name":"Owner/alpha"}}});
        let made = json!({"id":12, "op_type":"create_pull_request", "act_user_id":7,
            "content":"[\"7\",\"Task\"]"});
        for changed in [false, true] {
            let update = action(13, A, B);
            let repeated = if changed {
                action(13, C, B)
            } else {
                update.clone()
            };
            let first = json!([{"id":14}, update]);
            let second = json!([action(11, C, A)]);
            let script = Scripted::new("https://forge.example.test/api/v1")
                .page(&path(1), &first.to_string(), 4, None)
                .page(&path(2), &second.to_string(), 3, None)
                .page(&path(1), &json!([repeated, made]).to_string(), 3, None)
                .page(&path(2), &second.to_string(), 3, None);
            let repo = provider(Arc::new(script));
            let read = opening_head(&repo, 7, &pull).await;
            assert_eq!(read, if changed { Err(UPSTREAM) } else { Ok(A.into()) });
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_branch_created_again_after_the_anchor_is_not_a_continuation() {
        let mut born = action(14, B, B);
        born["content"] = json!("");
        let (repo, pull, seen) = restart(
            json!({"through":82,"updates":1,"moves":[],
                   "anchor":{"activity":13,"head":B,"updates":1,"push":82}}),
            C,
            json!([push(82, B), push(83, C)]),
            vec![action(15, B, C), born, action(13, A, B)],
        );
        assert_eq!(
            current_position(&repo, 7, &pull, &seen, true, None).await,
            Err(UPSTREAM)
        );
    }

    // The pusher's rows are not shown, so nothing before the PR ends the read.
    #[tokio::test(start_paused = true)]
    async fn a_read_past_the_opening_ends_at_the_start_of_the_task() {
        const FEED: &str = "repos/Owner/alpha/activities/feeds";
        const TASK: &str = "repos/Owner/alpha/issues/12";
        const TIMELINE: &str = "repos/Owner/alpha/issues/7/timeline?page=0";
        const API: &str = "https://forge.example.test/api/v1";
        let page = |number: u64| format!("{FEED}?page={number}&limit=50");
        let other = |id: u64, hour: u64| {
            json!([{"id":id,"op_type":"commit_repo","act_user_id":9,"content":"",
                "ref_name":"refs/heads/other","created":format!("2026-12-18T{hour}:00:00Z")}])
            .to_string()
        };
        let made = json!([{"id":90,"op_type":"create_pull_request","act_user_id":7,
            "content":"[\"7\",\"Task\"]","created":AT}])
        .to_string();
        let pull = json!({"user":{"id":7},"created_at":AT,"updated_at":AT,
            "body":"Closes #12\n\n<!-- forge-task-x -->",
            "head":{"sha":A,"ref":"work","repo":{"full_name":"Owner/alpha"}}});
        let script = Arc::new(
            Scripted::new(API)
                .page(&page(1), &made, 50_000, None)
                .page(&page(2), &other(80, 16), 50_000, None)
                .ok(TASK, r#"{"number":12,"created_at":"2026-12-18T12:00:00Z"}"#)
                .page(&page(3), &other(70, 11), 50_000, None)
                .ok(TIMELINE, "[]"),
        );
        let read = opening_head(&provider(script.clone()), 7, &pull).await;
        assert_eq!(read, Err(NO_PUSH));
        let calls = [page(1), page(2), TASK.into(), page(3), TIMELINE.into()];
        assert_eq!(script.calls(), calls);
        // A row from before the PR shows that the PR's own is missing.
        let script = Scripted::new(API).page(&page(1), &other(80, 16), 50_000, None);
        let script = Arc::new(script);
        let read = opening_head(&provider(script.clone()), 7, &pull).await;
        assert_eq!(read, Err(UPSTREAM));
        assert_eq!(script.calls(), [page(1)]);
    }

    fn action(id: u64, before: &str, after: &str) -> Value {
        json!({"id":id,"op_type":"commit_repo","act_user_id":7,"ref_name":"refs/heads/work",
            "content":json!({"HeadCommit":{"Sha1":after},
                "CompareURL":format!("Owner/alpha/compare/{before}...{after}")}).to_string()})
    }

    fn push(id: u64, head: &str) -> Value {
        json!({"type":"pull_push","id":id,"user":{"id":7},"created_at":AT,
            "body":json!({"is_force_push":false,"commit_ids":[head]}).to_string()})
    }

    fn restart(
        saved: Value,
        head: &str,
        timeline: Value,
        mut feed: Vec<Value>,
    ) -> (ForgejoForge, Value, Progress) {
        feed.push(
            json!({"id":12,"op_type":"create_pull_request","act_user_id":7,
            "content":"[\"7\",\"Task\"]"}),
        );
        feed.push(action(11, C, A));
        let mut script = Scripted::new("https://forge.example.test/api/v1");
        for _ in 0..2 {
            script = script
                .ok(
                    "repos/Owner/alpha/issues/7/timeline?page=0",
                    &timeline.to_string(),
                )
                .page(
                    "repos/Owner/alpha/activities/feeds?page=1&limit=50",
                    &json!(feed).to_string(),
                    feed.len(),
                    None,
                );
        }
        let pull = json!({"user":{"id":7},"updated_at":AT,"head":{"sha":head,"ref":"work",
            "repo":{"full_name":"Owner/alpha"}}});
        (
            provider(Arc::new(script)),
            pull,
            serde_json::from_value(saved).unwrap(),
        )
    }

    // The first page ends at the push to P2, whose row is not there when P3 is proved. It
    // comes before the next Ready, also after a restart.
    #[tokio::test(start_paused = true)]
    async fn a_row_that_comes_late_still_finds_its_update_past_a_page_boundary() {
        const P: [&str; 5] = [
            A,
            B,
            C,
            "dddddddddddddddddddddddddddddddddddddddd",
            "eeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee",
        ];
        let made = json!({"id":12,"op_type":"create_pull_request","act_user_id":7,
            "content":"[\"7\",\"Task\"]"});
        let update = |n: usize| action(12 + n as u64, P[n - 1], P[n]);
        let read = async |head: &str, rows: Value, pages: [Value; 2], seen: Value| {
            let feed = "repos/Owner/alpha/activities/feeds";
            let timeline = "repos/Owner/alpha/issues/7/timeline?page=0";
            let mut script =
                Scripted::new("https://forge.example.test/api/v1").ok(timeline, &rows.to_string());
            for (page, rows) in (1..).zip(&pages) {
                let path = format!("{feed}?page={page}&limit=50");
                script = script.page(&path, &rows.to_string(), 7, None);
            }
            let pull = json!({"user":{"id":7},"updated_at":AT,"head":{"sha":head,"ref":"work",
                "repo":{"full_name":"Owner/alpha"}}});
            let seen: Progress = serde_json::from_value(seen).unwrap();
            let repo = provider(Arc::new(script));
            super::super::current_position(&repo, 7, &pull, &seen, true, None)
                .await
                .unwrap()
        };
        let found = read(
            P[3],
            json!([push(81, P[0]), push(82, P[1]), push(84, P[3])]),
            [
                json!([update(3), update(2)]),
                json!([update(1), made, action(11, C, A)]),
            ],
            json!({"through":82,"updates":1,"moves":[],"verified_position":[82,1]}),
        )
        .await;
        assert_eq!((found.push, found.updates), (Some(84), 3));
        let found = read(
            P[4],
            json!([
                push(81, P[0]),
                push(82, P[1]),
                push(83, P[2]),
                push(84, P[3]),
                push(85, P[4])
            ]),
            [
                json!([update(4), update(3)]),
                json!([update(2), update(1), made]),
            ],
            json!({"through":84,"updates":3,"moves":[],"verified_position":[84,3],
                "anchor":found.anchor}),
        )
        .await;
        assert_eq!((found.push, found.updates), (Some(85), 4));
    }

    #[tokio::test(start_paused = true)]
    async fn growing_pages_cross_a_second_and_restart_at_the_saved_pair() {
        let timed = |mut row: Value, second: u64| {
            row["created"] = json!(format!("2026-12-18T17:10:{second:02}Z"));
            row
        };
        let path = |page| format!("repos/Owner/alpha/activities/feeds?page={page}&limit=50");
        let boundary = timed(json!({"id":181155}), 39);
        let update = timed(action(181156, A, B), 38);
        let opening = timed(
            json!({"id":181154,"op_type":"create_pull_request",
            "act_user_id":7,"content":"[\"7\",\"Task\"]"}),
            37,
        );
        let pull = json!({"user":{"id":7},"updated_at":AT,"head":{"sha":B,"ref":"work",
            "repo":{"full_name":"Owner/alpha"}}});
        let script = || {
            Scripted::new("https://forge.example.test/api/v1").ok(
                "repos/Owner/alpha/issues/7/timeline?page=0",
                &json!([push(81, A), push(82, B)]).to_string(),
            )
        };
        let first = json!([timed(json!({"id":181157}), 40), boundary]);
        let repo = provider(Arc::new(
            script()
                .page(&path(1), &first.to_string(), 5, None)
                .page(&path(2), &json!([boundary, update]).to_string(), 6, None)
                .page(
                    &path(3),
                    &json!([opening, timed(action(181153, C, A), 36)]).to_string(),
                    6,
                    None,
                ),
        ));
        let found =
            super::super::current_position(&repo, 7, &pull, &Progress::default(), false, None)
                .await
                .unwrap();
        let saved = json!({"through":82,"updates":1,"moves":[],"anchor":found.anchor});
        assert_eq!(saved["anchor"]["activity"], 181155);
        assert_eq!(saved["anchor"]["push"], 82);
        assert_eq!(saved["anchor"]["updates"], 1);
        assert!(saved["anchor"]["created"].is_i64());
        let seen = serde_json::from_value(saved).unwrap();
        // Only the newest page is available after the restart.
        let repo = provider(Arc::new(script().page(
            &path(1),
            &first.to_string(),
            6,
            None,
        )));
        assert_eq!(
            current_position(&repo, 7, &pull, &seen, false, None).await,
            Ok((Some(82), 1))
        );
    }

    #[tokio::test(start_paused = true)]
    async fn an_anchored_return_cannot_use_a_regressed_timeline() {
        // Both moves have aged past the first page. The background proof
        // advances the anchor without publishing either push.
        let progress = serde_json::from_value(json!({"through":81,"moves":[],
            "anchor":{"activity":12,"created":null,"head":A,"updates":0,"push":81}}))
        .unwrap();
        let pull = json!({"user":{"id":7},"updated_at":AT,"head":{"sha":A,"ref":"work",
            "repo":{"full_name":"Owner/alpha"}}});
        let script = Scripted::new("https://forge.example.test/api/v1")
            .ok(
                "repos/Owner/alpha/issues/7/timeline?page=0",
                &json!([push(81, A), push(82, B), push(83, A)]).to_string(),
            )
            .page(
                "repos/Owner/alpha/activities/feeds?page=1&limit=50",
                &json!([{"id":17},{"id":16},{"id":15}]).to_string(),
                6,
                None,
            )
            .page(
                "repos/Owner/alpha/activities/feeds?page=2&limit=50",
                &json!([action(14,B,A),action(13,A,B),{"id":12}]).to_string(),
                6,
                None,
            );
        let repo = provider(Arc::new(script));
        let found = super::super::current_position(&repo, 7, &pull, &progress, false, None)
            .await
            .unwrap();
        let saved = json!({"through":81,"moves":[],"anchor":found.anchor});
        assert_eq!(saved["anchor"]["push"], 83);
        let (repo, pull, seen) = restart(
            saved,
            A,
            json!([push(81, A)]),
            vec![json!({"id":15}), action(14, B, A)],
        );
        assert_eq!(
            current_position(&repo, 7, &pull, &seen, false, None).await,
            Err(UPSTREAM)
        );
    }

    #[test]
    fn an_insert_and_a_removal_can_leave_a_partial_overlap_at_the_same_total() {
        for changed in [false, true] {
            let mut cursor = Cursor {
                page: 1,
                ..Default::default()
            };
            let mut page = |rows: [Value; 2]| {
                let keys = rows.each_ref().map(|row| activity(row).unwrap());
                cursor.resume(5, &rows, &keys)
            };
            assert_eq!(page([json!({"id":5}), json!({"id":4})]), Ok(Some(0)));
            let mut boundary = json!({"id":4});
            if changed {
                boundary["content"] = json!("different");
            }
            let result = page([boundary, json!({"id":3})]);
            if changed {
                assert_eq!(result, Err("activity changed at page boundary"));
            } else {
                assert_eq!(result, Ok(Some(1)));
                assert_eq!(cursor.remaining, 1);
            }
        }
    }

    #[test]
    fn a_missing_boundary_between_stable_pages_fails_on_the_first_bracket() {
        let mut cursor = Cursor {
            page: 1,
            ..Default::default()
        };
        let mut page = |total, ids: [u64; 2]| {
            let rows = ids.map(|id| json!({"id":id}));
            let positions = rows.each_ref().map(|row| activity(row).unwrap());
            cursor.resume(total, &rows, &positions)
        };
        assert_eq!(page(5, [5, 4]), Ok(Some(0)));
        assert_eq!(page(4, [3, 2]), Ok(None));
        assert_eq!(
            page(4, [6, 5]),
            Err("missing activity between adjacent pages")
        );
    }

    #[test]
    fn a_rising_second_with_falling_id_is_not_a_new_page() {
        let mut cursor = Cursor {
            page: 1,
            ..Default::default()
        };
        let rows = [
            json!({"id":100,"created":"2026-12-18T17:10:05Z"}),
            json!({"id":101,"created":"2026-12-18T17:10:04Z"}),
        ];
        let keys = rows.each_ref().map(|row| activity(row).unwrap());
        assert_eq!(cursor.resume(4, &rows, &keys), Ok(Some(0)));
        assert_eq!(
            cursor.resume(4, &rows, &keys),
            Err("activity rows out of order across pages")
        );
    }

    // Two rows of other branches got their IDs against the order of their seconds.
    #[tokio::test(start_paused = true)]
    async fn rows_written_at_the_turn_of_a_second_do_not_end_the_read() {
        let other = |id: u64, second: u64| {
            json!({"id":id,"op_type":"commit_repo","act_user_id":9,"content":"",
                "ref_name":"refs/heads/other","created":format!("2026-12-18T17:10:{second}Z")})
        };
        let read = async |rows: [Value; 3]| {
            let (repo, pull, seen) = restart(
                json!({"through":0,"moves":[],"empty_opening":B}),
                C,
                json!([push(82, C)]),
                [&rows[..], &[action(14, B, C), action(13, A, B)]].concat(),
            );
            super::super::current_position(&repo, 7, &pull, &seen, true, None).await
        };
        let sorted = read([other(27, 39), other(26, 38), other(25, 37)]).await;
        assert!(sorted.is_ok(), "{sorted:?}");
        let crossed = read([other(26, 39), other(27, 38), other(25, 37)]).await;
        assert_eq!(crossed, sorted);
        // A row that comes twice, or a later one in the same second, is no such case.
        for rows in [
            [other(27, 39), other(27, 39), other(25, 37)],
            [other(26, 39), other(27, 39), other(25, 37)],
        ] {
            assert_eq!(read(rows).await, Err(Unplaced::Status(UPSTREAM)));
        }
    }

    // Another push leaves the row where it is.
    #[tokio::test(start_paused = true)]
    async fn an_unreadable_activity_is_an_answer_that_is_not_usable() {
        let mut bad = action(14, B, C);
        bad["content"] = json!(json!({"HeadCommit":{"Sha1":C}}).to_string());
        let (repo, pull, seen) = restart(
            json!({"through":0,"moves":[],"empty_opening":B}),
            C,
            json!([push(82, C)]),
            vec![bad, action(13, A, B)],
        );
        let found = super::super::current_position(&repo, 7, &pull, &seen, true, None).await;
        assert_eq!(found, Err(Unplaced::Status(UPSTREAM)));
    }

    #[tokio::test(start_paused = true)]
    async fn restored_empty_opening_keeps_the_openers_first_sync_and_ready_on_the_same_row() {
        let (repo, pull, seen) = restart(
            json!({"through":0,"moves":[],"empty_opening":B}),
            C,
            json!([push(82, C)]),
            vec![action(14, B, C), action(13, A, B)],
        );
        let hook = json!({"sender":{"id":7},"pull_request":pull});
        let rows = observe(&repo, 7, &hook, &seen.origin()).await.unwrap();
        assert_eq!(rows, [(82, C.to_owned())]);
        assert_eq!(
            current_position(&repo, 7, &pull, &seen, true, None).await,
            Ok((Some(82), 1))
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_missing_row_requires_both_the_saved_opening_and_a_matching_first_action() {
        // With no saved opening, B is a push with no row of its own.
        let counted = Ok((Some(82), 2));
        for (opening, first, found) in [
            (None, action(13, A, B), counted),
            (Some(B), action(13, C, B), Err(UPSTREAM)),
            (Some(B), action(13, A, C), Err(UPSTREAM)),
        ] {
            let (repo, pull, seen) = restart(
                json!({"through":0,"moves":[],"empty_opening":opening}),
                C,
                json!([push(82, C)]),
                vec![action(14, B, C), first],
            );
            assert_eq!(
                current_position(&repo, 7, &pull, &seen, true, None).await,
                found
            );
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_push_missing_between_two_others_is_named() {
        for needs_sync in [false, true] {
            let (repo, pull, seen) = restart(
                json!({"through":0,"moves":[],"needs_sync":needs_sync}),
                A,
                json!([push(82, B), push(84, A)]),
                vec![action(15, C, A), action(13, A, B)],
            );
            let found = super::super::current_position(&repo, 7, &pull, &seen, true, None).await;
            let hole = Hole {
                before: B.into(),
                missing: C.into(),
                after: A.into(),
            };
            assert_eq!(found.err(), Some(Unplaced::Hole(hole)));
            // The webhook of a push is deferred as by any history without proof.
            assert_eq!(
                current_position(&repo, 7, &pull, &seen, true, Some(84)).await,
                Err(UPSTREAM)
            );
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_push_that_the_feed_shows_out_of_order_is_not_missing() {
        let (repo, pull, seen) = restart(
            json!({"through":0,"moves":[]}),
            C,
            json!([push(82, B), push(84, C)]),
            vec![action(15, A, B), action(13, B, C)],
        );
        let found = super::super::current_position(&repo, 7, &pull, &seen, true, None).await;
        assert_eq!(found.err(), Some(Unplaced::Unproved));
    }

    #[tokio::test(start_paused = true)]
    async fn restored_tied_revision_blocks_both_ready_and_the_delayed_signed_push() {
        let (repo, pull, seen) = restart(
            json!({"through":81,"moves":[],"indexed":[A],"revisions":{(A):AT}}),
            B,
            json!([push(81,A),{"id":82,"type":"change_title","created_at":AT},push(83,B)]),
            vec![action(13, A, B)],
        );
        assert_eq!(
            current_position(&repo, 7, &pull, &seen, true, None).await,
            Err(UPSTREAM)
        );
        assert_eq!(
            current_position(&repo, 7, &pull, &seen, true, Some(83)).await,
            Ok((None, 0))
        );
    }
}

#[cfg(test)]
#[test]
fn generated_body_names_the_task_even_if_the_title_was_edited() {
    for header in ["Closes #12", "Refs #12", "Part of #12\nAlso settles #41"] {
        let pull = serde_json::json!({
            "title": "Task #41",
            "body": format!("{header}\n\n<!-- forge-task-x -->"),
        });
        assert_eq!(task_of(&pull), Some(12));
    }
}
