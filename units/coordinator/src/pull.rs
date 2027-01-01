//! Retain unbound webhook facts by PR, never by commit. The first verified
//! association freezes this document as the initial value for the task row.
//! From then on all changes (including an unbound close) go through the pool.
use crate::{
    Task,
    events::{Landing, commit, timestamp},
    evt::{At, Origin, in_order},
    landings::Landings,
    proof::Withheld,
    refusal::Refusals,
};
use anyhow::{Context, Result, bail, ensure};
use futures::future::BoxFuture;
use hgl_ai_kit::{Hub, Message, hub::is_repo};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};

pub(crate) struct Observation {
    pub repo: String,
    pub number: u64,
    pub indexed: bool,
    id: String,
    issue: Option<u64>,
    head: Option<String>,
    seq: u64,
    /// The EVT that `seq` is of, once dispatch has read it.
    pub origin: Option<Origin>,
    change: Change,
    text_only: bool,
    mergeable: Option<bool>,
    files: Option<Vec<String>>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
enum Change {
    Open { compared: bool, push: Option<u64> },
    Read(bool),
    Labels(Vec<String>),
    Close { merged: bool },
    Edit,
}

/// Whose a PR is, as far as the forge's events that were folded show.
pub(crate) enum Owner {
    Task(Task),
    /// A later event can still prove it.
    Unproved,
    /// It has merged, and was proved to be of no task.
    Nobody,
}

/// A PR as its own record has it.
pub(crate) struct Seen {
    pub task: Option<Task>,
    pub merged: bool,
    /// Closed without a merge.
    pub gone: bool,
    /// The commit of a landing that came before its task was proved.
    pub landed: Option<String>,
}

impl Observation {
    pub fn read(m: &Message) -> Result<Self> {
        let a = m.env.about.as_ref().context("missing PR identity")?;
        let repo = a
            .repo
            .as_deref()
            .filter(|r| is_repo(r))
            .context("missing repository")?;
        let number = a.pr.filter(|n| *n > 0).context("missing PR")?;
        ensure!(
            m.env.sender == "forge" && a.issue != Some(0) && a.issue != Some(number),
            "invalid PR origin"
        );
        let b = &m.body;
        let head = a.head.clone();
        let known = head.as_deref().is_some_and(commit);
        let mut files = None;
        let change = match b["kind"].as_str() {
            Some("pull-request-opened" | "pull-request-synchronized") => {
                ensure!(
                    known
                        && b.get("mergeable")
                            .is_none_or(|v| v.is_null() || v.is_boolean()),
                    "invalid open"
                );
                let push = if b["kind"] == "pull-request-synchronized" {
                    Some(
                        b["push"]
                            .as_u64()
                            .filter(|n| *n > 0)
                            .context("missing push")?,
                    )
                } else {
                    None
                };
                let compared = match (b.get("files"), b.get("whole")) {
                    (None, None) => false,
                    (Some(paths), Some(whole)) => {
                        let paths: Vec<String> = serde_json::from_value(paths.clone())?;
                        ensure!(paths.iter().all(|p| !p.is_empty()), "invalid file");
                        files = whole
                            .as_bool()
                            .context("invalid comparison")?
                            .then_some(paths);
                        true
                    }
                    _ => bail!("incomplete comparison fields"),
                };
                Change::Open { compared, push }
            }
            Some("pull-request-read") => {
                ensure!(
                    known
                        && matches!(
                            b["bot"].as_str(),
                            Some("clean" | "findings" | "running" | "requested" | "none" | "limit")
                        )
                        && matches!(
                            b["checks"].as_str(),
                            Some("pass" | "fail" | "pending" | "none")
                        )
                        && b["unresolved"].is_u64()
                        && b.get("counts")
                            .is_none_or(|c| c["passed"].is_u64() && c["total"].is_u64()),
                    "invalid PR read"
                );
                Change::Read(b["draft"].as_bool().context("missing draft")?)
            }
            Some("pull-request-labelled") => {
                let labels = b["labels"].as_array().context("missing labels")?;
                let names: Vec<String> = serde_json::from_value(b["names"].clone())?;
                ensure!(
                    timestamp(&b["updated_at"])
                        && labels.len() == names.len()
                        && labels.iter().all(|l| l.as_u64().is_some_and(|n| n > 0)),
                    "invalid PR labels"
                );
                Change::Labels(crate::tier::pr_floors(&names))
            }
            Some("pull-request-closed") if timestamp(&b["closed_at"]) => {
                Change::Close { merged: false }
            }
            Some("pull-request-merged") => {
                ensure!(
                    known
                        && ["merge_commit", "resulting_main"]
                            .iter()
                            .all(|key| b["merge"][key].as_str().is_some_and(commit)),
                    "invalid PR merge"
                );
                Change::Close { merged: true }
            }
            Some("pull-request-edited")
                if crate::events::revision(&b["revision"])
                    && b.get("base_changed").is_none_or(Value::is_boolean) =>
            {
                Change::Edit
            }
            _ => bail!("invalid PR event"),
        };
        // A push is stated before the forge has checked its head against `main`,
        // so what it says of that counts for nothing.
        let mergeable = match change {
            Change::Open { push: None, .. } => b["mergeable"].as_bool(),
            _ => None,
        };
        Ok(Self {
            id: m.env.id.clone(),
            indexed: false,
            repo: repo.into(),
            number,
            issue: a.issue,
            head,
            seq: m.place.seq,
            origin: None,
            text_only: matches!(change, Change::Edit) && b["base_changed"] == false,
            change,
            mergeable,
            files,
        })
    }

    /// The task proved to own the PR that the lander answered for. Until one
    /// is proved, keep the answer with the PR's other facts.
    pub async fn answered(
        hub: &dyn Hub,
        (repo, pr): (&str, u64),
        keep: impl FnOnce(&mut Refusals) -> bool,
    ) -> Result<Option<Task>> {
        Self::owner(hub, (repo, pr), |s| keep(&mut s.refusals)).await
    }

    /// The task proved to own the PR that has landed. Until one is proved,
    /// keep a landing that names no task with the PR, so that the proof can
    /// still end the task by it.
    pub async fn landed(
        hub: &dyn Hub,
        (repo, pr): (&str, u64),
        at: At,
        l: &Landing,
    ) -> Result<Option<Task>> {
        let keep = |s: &mut Stage| l.issue.is_none() && s.landings.keep(at, l.clone());
        Self::owner(hub, (repo, pr), keep).await
    }

    /// The task proved to own the PR that an architect objects to. Until one is
    /// proved, keep the objection with the PR.
    pub async fn withheld(
        hub: &dyn Hub,
        (repo, pr): (&str, u64),
        id: &str,
        said: &Withheld,
    ) -> Result<Option<Task>> {
        let keep = |s: &mut Stage| s.withheld.insert(id.into(), said.clone()).is_none();
        Self::owner(hub, (repo, pr), keep).await
    }

    /// The task proved to own this PR.
    pub async fn task_of(hub: &dyn Hub, (repo, pr): (&str, u64)) -> Result<Owner> {
        let key = stage_key(repo, pr)?;
        let staged = crate::evidence::recover::<Stage>(hub, &key).await?;
        let Some((staged, _)) = staged else {
            return Ok(Owner::Unproved);
        };
        Ok(match staged.issue {
            Some(issue) => Owner::Task(Task {
                repo: repo.into(),
                issue,
            }),
            // A merge is final, and proves nothing after it.
            None if staged.pull.merged.is_some() => Owner::Nobody,
            None => Owner::Unproved,
        })
    }

    /// What was kept of this PR by the time that its task was proved, or by now if
    /// none is. None if the number is of no PR that the forge has stated.
    pub async fn seen(hub: &dyn Hub, (repo, pr): (&str, u64)) -> Result<Option<Seen>> {
        let key = stage_key(repo, pr)?;
        let staged = crate::evidence::recover::<Stage>(hub, &key).await?;
        let Some((s, _)) = staged else {
            return Ok(None);
        };
        // One that the forge contradicts ends nothing.
        let landed = s.landings.all().into_iter().rev().map(|(_, l)| l);
        let holds = |l: &Landing| s.pull.merged.as_ref().is_none_or(|head| *head == l.head);
        let landed = landed.into_iter().find(holds).map(|l| l.base);
        // An answer of the lander alone can have made the record.
        let stated = s.pull.number == pr || landed.is_some();
        Ok(stated.then(|| Seen {
            task: s.issue.map(|issue| Task {
                repo: repo.into(),
                issue,
            }),
            landed: landed.filter(|_| s.issue.is_none()),
            merged: s.pull.merged.is_some(),
            gone: s.pull.gone(),
        }))
    }

    async fn owner(
        hub: &dyn Hub,
        (repo, pr): (&str, u64),
        keep: impl FnOnce(&mut Stage) -> bool,
    ) -> Result<Option<Task>> {
        let key = stage_key(repo, pr)?;
        let (mut staged, revision) = match crate::evidence::recover::<Stage>(hub, &key).await? {
            Some((stage, rev)) => (stage, Some(rev)),
            None => (Stage::default(), None),
        };
        if let Some(issue) = staged.issue {
            let repo = repo.into();
            return Ok(Some(Task { repo, issue }));
        }
        // The asks go by the PR's own events, so those are dated first.
        staged.pull.date(hub, repo).await?;
        let born = staged.pull.born();
        staged.refusals.date(hub, None, |_| born).await?;
        if keep(&mut staged) {
            crate::evidence::save(hub, &key, revision, serde_json::to_value(&staged)?).await?;
        }
        Ok(None)
    }

    /// The PRs proved to be the task's, each as it was then. A cut between
    /// that proof and the task's row leaves one known only here.
    pub async fn proved(hub: &dyn Hub, task: &Task) -> Result<Vec<Staged>> {
        let mut found = Vec::new();
        backfill(hub, &task.repo).await?;
        let prefix = format!("doc.coordinator.pull-owner.{}.", task.key());
        for candidate in hub.doc_keys(&prefix).await? {
            let number = candidate
                .strip_prefix(&prefix)
                .context("wrong owner key")?
                .parse()?;
            let key = stage_key(&task.repo, number)?;
            let belongs = |s: &Value| s["issue"] == task.issue && s["pull"]["number"] == number;
            if let Some(s) = crate::evidence::recover_if::<Stage>(hub, &key, belongs).await? {
                found.push(s.into());
            }
        }
        Ok(found)
    }

    // Refusal is permanent. A CAS miss instead leaves the event for redelivery.
    pub async fn stage(
        &self,
        hub: &dyn Hub,
    ) -> Result<Result<Option<(Task, Staged)>, &'static str>> {
        let key = stage_key(&self.repo, self.number)?;
        let (mut staged, revision) = match crate::evidence::recover::<Stage>(hub, &key).await? {
            Some((stage, rev)) => (stage, Some(rev)),
            None => (Stage::default(), None),
        };
        if let Some(issue) = staged.issue {
            if self.issue.is_some_and(|n| n != issue) {
                return Ok(Err("conflicting PR owner"));
            }
        } else if staged.pull.apply(hub, self).await? {
            if !staged.pull.closed {
                let current = staged.pull.current();
                staged.issue = current
                    .issue
                    .filter(|&issue| !current.awaiting_push && current.agrees(issue));
                // A cut before the stage CAS leaves only a candidate. A cut
                // after it must never hide an owner from issue closure.
                if let Some(issue) = staged.issue {
                    index(hub, &self.repo, issue, self.number).await?;
                }
            }
            crate::evidence::save(hub, &key, revision, serde_json::to_value(&staged)?).await?;
        }
        let task = staged.issue.map(|issue| Task {
            repo: self.repo.clone(),
            issue,
        });
        Ok(Ok(task.map(|task| (task, staged.into()))))
    }
}

async fn mark(hub: &dyn Hub, key: &str) -> Result<()> {
    match hub.doc_create(key, Value::Bool(true)).await {
        Ok(_) | Err(hgl_ai_kit::HubError::Conflict { .. }) => Ok(()),
        Err(e) => Err(e.into()),
    }
}

async fn index(hub: &dyn Hub, repo: &str, issue: u64, number: u64) -> Result<()> {
    let task = Task {
        repo: repo.into(),
        issue,
    };
    mark(
        hub,
        &format!("doc.coordinator.pull-owner.{}.{number}", task.key()),
    )
    .await
}

// Only old stages can lack a candidate. New owners index before committing,
// so a concurrent proof needs no second pass over the repository.
async fn backfill(hub: &dyn Hub, repo: &str) -> Result<()> {
    let prefix = stage_prefix(repo)?;
    let token = hgl_ai_kit::key_token(repo).map_err(anyhow::Error::msg)?;
    let done = format!("doc.coordinator.pull-indexed.{token}");
    if hub.doc_get(&done).await?.is_some_and(|d| d.value == true) {
        return Ok(());
    }
    for key in hub.doc_keys(&prefix).await? {
        let number = key
            .strip_prefix(&prefix)
            .context("wrong stage key")?
            .parse()?;
        let Some(doc) = hub.doc_get(&key).await? else {
            continue;
        };
        let record = crate::evidence::metadata(hub, doc.value).await?;
        let issue: Option<u64> = serde_json::from_value(record["issue"].clone())?;
        if let Some(issue) = issue {
            index(hub, repo, issue, number).await?;
        }
    }
    mark(hub, &done).await
}

fn stage_prefix(repo: &str) -> Result<String> {
    Ok(format!(
        "doc.coordinator.pull.{}.",
        hgl_ai_kit::key_token(repo).map_err(anyhow::Error::msg)?
    ))
}

fn stage_key(repo: &str, number: u64) -> Result<String> {
    Ok(format!("{}{number}", stage_prefix(repo)?))
}

#[derive(Default, Serialize, Deserialize)]
struct Stage {
    issue: Option<u64>,
    pull: Pull,
    #[serde(default)]
    refusals: Refusals,
    // Landings that named the PR alone, by EVT place.
    #[serde(default, skip_serializing_if = "Landings::is_empty")]
    landings: Landings,
    // Objections of an architect that named the PR alone, by event ID.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    withheld: BTreeMap<String, Withheld>,
}

/// What a task takes over with its PR.
pub(crate) struct Staged {
    pub pull: Pull,
    pub refusals: Refusals,
    pub landings: Landings,
    pub withheld: BTreeMap<String, Withheld>,
}

impl Staged {
    /// Find the EVT of each place that an earlier version saved without it.
    pub async fn date(&mut self, hub: &dyn Hub, repo: &str) -> Result<()> {
        self.pull.date(hub, repo).await?;
        let born = self.pull.born();
        self.refusals.date(hub, None, |_| born).await?;
        self.landings.date(hub).await?;
        for (id, said) in &mut self.withheld {
            // It named the pull request alone.
            said.date(hub, id, None).await?;
        }
        Ok(())
    }
}

impl From<Stage> for Staged {
    fn from(s: Stage) -> Self {
        Self {
            pull: s.pull,
            refusals: s.refusals,
            landings: s.landings,
            withheld: s.withheld,
        }
    }
}

#[derive(Clone, Default, Debug, Serialize, Deserialize)]
pub(crate) struct Pull {
    pub number: u64,
    // Merged, or closed with no opening on record after its last close.
    pub closed: bool,
    // The head that merged. Only the lander's record then ends the task.
    #[serde(default)]
    pub merged: Option<String>,
    // From its first close on: whether each EVT place that says so shows it
    // open.
    #[serde(default)]
    states: BTreeMap<u64, bool>,
    // The EVT of each of these places. Beside them, so that an earlier version
    // still reads the row.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    states_in: BTreeMap<u64, Origin>,
    // Those whose place an event of a later EVT has taken.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    earlier_states: Vec<(At, bool)>,
    seen: BTreeSet<String>,
    timeline: BTreeMap<u64, Stamp>,
    // As `earlier_states`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    earlier: Vec<(u64, Stamp)>,
    // Keep the paths separate from the small stamps needed to reconstruct
    // return pushes. A comparison without a retained payload cannot pass.
    files: BTreeMap<u64, Vec<String>>,
    // The EVT of the one comparison that they are kept for.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    files_in: Option<Origin>,
    risk_high: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct Stamp {
    // The EVT that its place is of.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    origin: Option<Origin>,
    head: Option<String>,
    issue: Option<u64>,
    change: Change,
    // An edit that left the base as it was. Beside `Edit`, so that an earlier
    // version still reads the row.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    text_only: bool,
    // Whether the head merges with `main`, where the forge says so.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    mergeable: Option<bool>,
    // Only a whole comparison found on EVT can be fetched again.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    source: Option<String>,
}

impl Stamp {
    fn at(&self, seq: u64) -> At {
        At {
            seq,
            origin: self.origin,
        }
    }

    /// An opening, or a supplement to one. A push is neither.
    fn opens(&self) -> bool {
        matches!(self.change, Change::Open { push: None, .. })
    }
}

#[derive(Default)]
pub(crate) struct Current<'a> {
    pub head: Option<&'a String>,
    /// The EVT place that made this the head.
    since: At,
    pub push: Option<u64>,
    pub ready_after: At,
    /// The EVT place after which receipts and refusals can count. An opening
    /// after a close needs a new Ready, but keeps what was said of its head.
    pub evidence_after: At,
    /// The EVT place of the push that returned to this head, or 0 on the
    /// head's first visit. History that comes late can set it, too.
    pub returned: At,
    pub awaiting_push: bool,
    /// Whether the head merges with `main`, as the forge said last, and the EVT
    /// place that says so.
    pub mergeable: Option<(At, bool)>,
    // Visit history survives invalidation of the usable evidence below.
    had_binding_or_read: bool,
    issue: Option<u64>,
    push_issue: Option<u64>,
    read: Option<&'a Stamp>,
    comparison: Option<(At, &'a Stamp)>,
    labels: Option<&'a [String]>,
}

impl Current<'_> {
    fn interrupt(&mut self, stamp: &Stamp) {
        // A provisional unbound comparison can still get its first
        // read after an unbound read of an earlier head. A binding
        // on either side of the contradiction rules this out.
        if matches!(stamp.change, Change::Read(_))
            && stamp.issue.is_none()
            && !self.had_binding_or_read
        {
            return;
        }
        self.awaiting_push = true;
        self.mergeable = None;
        self.comparison = None;
        self.read = None;
        self.labels = None;
    }

    // Only opens and reads prove ownership. Other evidence may omit
    // the task, but cannot name a different one, even before binding.
    pub fn agrees(&self, issue: u64) -> bool {
        [
            self.issue,
            self.push_issue,
            self.comparison.and_then(|(_, s)| s.issue),
            self.read.and_then(|s| s.issue),
        ]
        .into_iter()
        .flatten()
        .all(|n| n == issue)
    }

    /// Only the read is missing, as after an edit of the text. The adaptor
    /// states one after it.
    pub fn awaits_read(&self) -> bool {
        self.comparison.is_some() && self.read.is_none()
    }

    pub fn draft(&self) -> Option<bool> {
        match self.read?.change {
            Change::Read(draft) => Some(draft),
            _ => None,
        }
    }
}

impl Observation {
    fn at(&self) -> At {
        At {
            seq: self.seq,
            origin: self.origin,
        }
    }

    /// Whether this shows the PR open or closed, if it shows either.
    fn shows(&self) -> Option<bool> {
        match self.change {
            Change::Close { .. } => Some(false),
            // A push can be stated after the close that it preceded.
            Change::Open { push: None, .. } => Some(true),
            _ => None,
        }
    }
}

impl Pull {
    /// What the timeline has, in the order of EVT.
    fn stamps(&self) -> Vec<(At, &Stamp)> {
        let earlier = self.earlier.iter().map(|(seq, s)| (s.at(*seq), s));
        let now = self.timeline.iter().map(|(seq, s)| (s.at(*seq), s));
        in_order(earlier.chain(now), |(at, _)| *at)
    }

    /// Where it was open or closed, in the order of EVT.
    fn marks(&self) -> Vec<(At, bool)> {
        let now = self
            .states
            .iter()
            .map(|(seq, open)| (self.mark_at(*seq), *open));
        in_order(self.earlier_states.iter().copied().chain(now), |(at, _)| {
            *at
        })
    }

    fn mark_at(&self, seq: u64) -> At {
        At {
            seq,
            origin: self.states_in.get(&seq).copied(),
        }
    }

    /// True if nothing was known of this place.
    fn mark(&mut self, at: At, open: bool) -> bool {
        if let Some(known) = self.earlier_states.iter_mut().find(|(k, _)| k.is(&at)) {
            known.1 = open;
            return false;
        }
        let there = self.states.get(&at.seq).copied();
        let there = there.map(|open| (self.mark_at(at.seq), open));
        let new = !there.is_some_and(|(known, _)| known.is(&at));
        if let Some(old) = there.filter(|_| new) {
            if !at.newer(&old.0) {
                self.earlier_states.push((at, open));
                return true;
            }
            self.earlier_states.push(old);
        }
        self.states.insert(at.seq, open);
        match at.origin {
            Some(origin) => self.states_in.insert(at.seq, origin),
            None => self.states_in.remove(&at.seq),
        };
        new
    }

    /// Keep this at its place. The newest one there stays where an earlier
    /// version looks for it.
    fn stamp(&mut self, at: At, stamp: Stamp) {
        if let Some(old) = self.timeline.get(&at.seq)
            && !old.at(at.seq).is(&at)
        {
            if !at.newer(&old.at(at.seq)) {
                self.earlier.push((at.seq, stamp));
                return;
            }
            self.earlier.push((at.seq, old.clone()));
        }
        self.timeline.insert(at.seq, stamp);
    }

    /// On the heap: a replay folds a PR deep inside the steps of a delivery.
    pub fn apply<'b>(
        &'b mut self,
        hub: &'b dyn Hub,
        o: &'b Observation,
    ) -> BoxFuture<'b, Result<bool>> {
        Box::pin(async move {
            self.date(hub, &o.repo).await?;
            if !self.seen.insert(o.id.clone()) {
                return Ok(false);
            }
            if self.merged.is_some() {
                return Ok(self.after_close(o));
            }
            self.number = o.number;
            if matches!(o.change, Change::Close { .. }) {
                // A reopening can come before the close that it follows.
                let stamps = self.stamps().into_iter();
                let opened: Vec<_> = stamps
                    .filter(|(_, s)| s.opens())
                    .map(|(at, _)| at)
                    .collect();
                for at in opened {
                    self.mark(at, true);
                }
                self.after_close(o);
                self.settle(hub, &o.repo, None).await?;
                return Ok(true);
            }
            if self.closed || !self.states.is_empty() {
                self.after_close(o);
            }
            if let Change::Labels(names) = &o.change {
                self.risk_high |= crate::tier::has_label(names, "risk-high");
            }
            self.stamp(
                o.at(),
                Stamp {
                    origin: o.origin,
                    head: o.head.clone(),
                    issue: o.issue,
                    change: o.change.clone(),
                    text_only: o.text_only,
                    mergeable: o.mergeable,
                    source: (o.indexed && o.files.is_some()).then(|| o.id.clone()),
                },
            );
            self.settle(hub, &o.repo, Some(o)).await?;
            Ok(true)
        })
    }

    /// Whether it is closed now, and the paths that it needs. An opening
    /// placed after the last close starts it again (#2970). A merge is final.
    async fn settle(&mut self, hub: &dyn Hub, repo: &str, new: Option<&Observation>) -> Result<()> {
        self.closed = self.merged.is_some()
            || match self.last_close() {
                Some(close) => {
                    let mut stamps = self.stamps().into_iter();
                    !stamps.any(|(at, s)| s.opens() && !close.newer(&at))
                }
                None => self.closed,
            };
        if self.closed {
            self.files.clear();
            return Ok(());
        }
        self.reconcile_files(hub, repo, new).await
    }

    fn last_close(&self) -> Option<At> {
        let mut marks = self.marks().into_iter().rev();
        marks.find(|(_, open)| !open).map(|(at, _)| at)
    }

    /// A PR of an earlier lifetime. Only when it was open and closed is taken
    /// over from `old`. One of which nothing is known counts as closed.
    pub fn former(number: u64, old: Option<&Self>) -> Self {
        let mut states = old.map_or_else(BTreeMap::new, |p| p.states.clone());
        if states.is_empty() {
            states.insert(0, old.is_some_and(|p| !p.closed));
        }
        Self {
            number,
            closed: true,
            states,
            states_in: old.map_or_else(BTreeMap::new, |p| p.states_in.clone()),
            earlier_states: old.map_or_else(Vec::new, |p| p.earlier_states.clone()),
            ..Self::default()
        }
    }

    /// Where a former PR was opened again after `began`. The forge states a
    /// Ready's supplement as an opening, too, so only one that finds the PR
    /// closed is a reopening. One stated after the merge is none.
    pub fn returned(&self, began: At) -> Option<At> {
        let marks = self.marks();
        if self.merged.is_some() && marks.last().is_some_and(|(_, open)| *open) {
            return None;
        }
        self.reopened(began)
    }

    /// The same, whatever became of it since.
    pub fn reopened(&self, began: At) -> Option<At> {
        let mut was_open = false;
        self.marks().into_iter().find_map(|(at, open)| {
            let before = std::mem::replace(&mut was_open, open);
            (open && !before && at.newer(&began)).then_some(at)
        })
    }

    /// Record whether this shows the PR open, and the head that merged. That
    /// also decides how its task ends, and can correct an end.
    pub fn after_close(&mut self, o: &Observation) -> bool {
        if matches!(o.change, Change::Close { merged: true }) && self.merged.is_none() {
            self.merged.clone_from(&o.head);
        }
        o.shows().is_some_and(|open| self.mark(o.at(), open))
    }

    /// Whether the landing is at the head that merged, or else at the present one.
    pub fn at_head(&self, l: &Landing) -> bool {
        match &self.merged {
            Some(head) => *head == l.head,
            None => self.current().head == Some(&l.head),
        }
    }

    /// Closed, not opened again since, and not merged. The forge states a
    /// merge onto main as one, and never as a close alone.
    pub fn gone(&self) -> bool {
        let marks = self.marks();
        self.closed && self.merged.is_none() && marks.last().is_some_and(|(_, open)| !open)
    }

    /// Where this PR gave way to one first seen at `from`: the close that
    /// held then, else the next one. What became of it later moves nothing.
    pub fn gave_way(&self, from: At) -> Option<At> {
        let (before, later): (Vec<_>, Vec<_>) = self
            .marks()
            .into_iter()
            .partition(|(at, _)| !at.newer(&from));
        let then = before.last().filter(|(_, open)| !open);
        then.or_else(|| later.iter().find(|(_, open)| !open))
            .map(|(at, _)| *at)
    }

    /// Where it closed, if nothing opened it again.
    pub fn shut(&self) -> Option<At> {
        self.marks()
            .last()
            .filter(|(_, open)| !open)
            .map(|(at, _)| *at)
    }

    /// Its close at this place, with the EVT of that.
    pub fn closed_at(&self, seq: u64) -> Option<At> {
        let mut marks = self.marks().into_iter().rev();
        marks
            .find(|(at, open)| at.seq == seq && !open)
            .map(|(at, _)| at)
    }

    /// The place where the forge said whether it merges, with the EVT of that.
    pub fn mergeable_at(&self, seq: u64) -> Option<At> {
        let mut stamps = self.stamps().into_iter().rev();
        stamps
            .find(|(at, s)| at.seq == seq && s.mergeable.is_some())
            .map(|(at, _)| at)
    }

    /// Where its present opening began: the first one after its last close,
    /// or else the first place that names it.
    pub fn began(&self) -> At {
        let stamps = self.stamps();
        let first = stamps.first().map(|(at, _)| *at).unwrap_or_default();
        let Some(close) = self.last_close().filter(|at| at.seq > 0) else {
            return first;
        };
        let mut opened = stamps.into_iter().filter(|(_, s)| s.opens());
        opened
            .find(|(at, _)| !close.newer(at))
            .map_or(first, |(at, _)| at)
    }

    /// The EVT of the oldest event that is known of this PR.
    pub fn born(&self) -> Option<Origin> {
        self.stamps().first().and_then(|(at, _)| at.origin)
    }

    /// The first place that names this PR.
    pub fn first(&self) -> At {
        self.stamps().first().map(|(at, _)| *at).unwrap_or_default()
    }

    /// Whether the forge has named this head, and the PR has moved on to another one
    /// since this place. An update that comes late brings no head back.
    pub fn left(&self, head: &str, at: At) -> bool {
        let now = self.current();
        let named = |s: &Stamp| s.head.as_ref().is_some_and(|h| h == head);
        now.head.is_some_and(|h| h != head)
            && now.since.newer(&at)
            && self.stamps().iter().any(|(_, s)| named(s))
    }

    // A skipped push can make even a same-head supplement stale. Cache
    // the selected payload, and recover a reselected original by EVT ID.
    // EVT can expire before the journal. Missing paths leave the decision
    // waiting for a new comparison, without holding up the consumer.
    async fn reconcile_files(
        &mut self,
        hub: &dyn Hub,
        repo: &str,
        new: Option<&Observation>,
    ) -> Result<()> {
        let selected = self.current().comparison.map(|(at, s)| (at, s.clone()));
        let Some((at, stamp)) = selected else {
            self.files.clear();
            return Ok(());
        };
        if let Some(o) = new.filter(|o| o.at().is(&at)) {
            // Those at its place can be of another EVT.
            self.files.clear();
            if let Some(paths) = &o.files {
                self.files.insert(at.seq, paths.clone());
            }
        } else if !self.files_at(at.seq).is(&at) {
            self.files.clear();
        }
        self.files.retain(|&seq, _| seq == at.seq);
        self.files_in = at.origin;
        if !self.files.contains_key(&at.seq)
            && let Some(id) = &stamp.source
            && let Some(m) = hub.fetch(id).await?
            // A replay under the same ID cannot replace the expired original, nor
            // can an event of a later EVT that got its ID and its place.
            && m.place.stream == "EVT"
            && at.is(&At {
                seq: m.place.seq,
                origin: Some(Origin::read(hub, &m).await?),
            })
        {
            let original = Observation::read(&m)?;
            ensure!(
                original.id == *id
                    && original.repo == repo
                    && original.number == self.number
                    && original.head == stamp.head
                    && original.issue == stamp.issue,
                "inconsistent original comparison"
            );
            let paths = original.files.context("missing whole comparison")?;
            self.files.insert(at.seq, paths);
        }
        Ok(())
    }

    fn files_at(&self, seq: u64) -> At {
        At {
            seq,
            origin: self.files_in,
        }
    }

    // Reconcile in EVT order even when a skipped push is delivered last.
    // Reads can precede the push they describe. Only a distinct push
    // establishes a return to a retired SHA.
    pub fn current(&self) -> Current<'_> {
        self.through(None)
    }

    /// A close at the bound counts even without a later timeline stamp.
    /// Keep the closed head in current() for a late landing.
    pub fn open_at(&self, at: At) -> Option<Current<'_>> {
        let mut marks = self.marks().into_iter();
        let last = marks.rfind(|(mark, _)| !mark.newer(&at));
        if last.is_some_and(|(_, open)| !open) {
            return None;
        }
        Some(self.through(Some(at)))
    }

    fn through(&self, through: Option<At>) -> Current<'_> {
        let mut c = Current::default();
        let mut retired = BTreeSet::new();
        // A pending visit can have a binding or read even after the read
        // itself expires. Only a different observed head ends that history.
        let mut pending_head = None;
        let mut pending_read: Option<&Stamp> = None;
        let mut last_push = 0;
        let mut last_head_at = At::default();
        let mut established = false;
        let closes = self.marks().into_iter().filter(|(_, open)| !open);
        let mut closes = closes.peekable();
        let mut shut = false;
        for (place, stamp) in self.stamps() {
            if through.is_some_and(|end| place.newer(&end)) {
                break;
            }
            while closes.next_if(|(close, _)| place.newer(close)).is_some() {
                shut = true;
            }
            if shut {
                // Only an opening starts a closed PR again. What is placed
                // between the two belongs to neither visit.
                if !stamp.opens() {
                    continue;
                }
                shut = false;
                let head = stamp.head.as_ref();
                let same = head == c.head && !c.awaiting_push;
                let known = head == c.head || head.is_some_and(|h| retired.contains(h));
                if !same && let Some(old) = c.head {
                    retired.insert(old);
                }
                if let Some(head) = head {
                    retired.remove(head);
                }
                let (returned, evidence_after) = match (same, known) {
                    (true, _) => (c.returned, c.evidence_after),
                    (_, true) => (place, place),
                    _ => (At::default(), last_head_at),
                };
                c = Current {
                    head,
                    since: if same { c.since } else { place },
                    ready_after: place,
                    evidence_after,
                    returned,
                    ..Current::default()
                };
                pending_head = None;
                pending_read = None;
                established = false;
            }
            let binding_or_read = stamp.issue.is_some() || matches!(stamp.change, Change::Read(_));
            if stamp.head.is_some() && stamp.head.as_ref() != pending_head {
                pending_head = None;
                pending_read = None;
            }
            // An interrupted visit keeps its head for the wait decision,
            // but needs a distinct push just like any other retired head.
            let moving = stamp.head.is_some() && (stamp.head.as_ref() != c.head || c.awaiting_push);
            if moving && binding_or_read {
                pending_head = stamp.head.as_ref();
            }
            let push = match stamp.change {
                Change::Open { push, .. } => push,
                _ => None,
            };
            if push.is_some_and(|n| n < last_push || (moving && n == last_push)) {
                // ID replays were removed before this fold. A distinct
                // stale update makes even a same-head read ambiguous.
                // It cannot replace the comparison selected for this SHA.
                pending_read = None;
                if stamp.head.as_ref() != c.head {
                    c.interrupt(stamp);
                } else {
                    c.had_binding_or_read |= stamp.issue.is_some();
                    c.read = None;
                }
                continue;
            }
            if moving {
                let head = stamp.head.as_ref().unwrap();
                let returning = retired.contains(head) || Some(head) == c.head;
                if returning && push.is_none() {
                    match stamp.change {
                        Change::Read(_) => pending_read = Some(stamp),
                        Change::Edit => pending_read = None,
                        _ => (),
                    }
                    c.interrupt(stamp);
                    continue;
                }
                if let Some(old) = c.head {
                    retired.insert(old);
                    // Even before the first binding, a Ready cannot cross
                    // a different observed head. It can precede its own.
                    c = Current {
                        ready_after: last_head_at,
                        evidence_after: last_head_at,
                        ..Current::default()
                    };
                }
                c.had_binding_or_read = pending_head.take().is_some();
                if returning {
                    retired.remove(head);
                    c.ready_after = place;
                    c.evidence_after = place;
                    c.returned = place;
                    if let Some(read) = pending_read
                        && !matches!((read.issue, stamp.issue), (Some(a), Some(b)) if a != b)
                    {
                        c.read = Some(read);
                        c.issue = read.issue;
                    }
                }
                pending_read = None;
                established = false;
                c.head = Some(head);
                c.since = place;
            }
            c.had_binding_or_read |= binding_or_read;
            if let Some(push) = push
                && push > last_push
            {
                // A second push to the same SHA makes the previous read
                // ambiguous. A supplement to the same push does not.
                if established {
                    c.read = None;
                }
                pending_read = None;
                c.push_issue = stamp.issue;
                c.push = Some(push);
                last_push = push;
            } else if push.is_some() {
                // An unbound supplement cannot erase this push's task.
                c.push_issue = stamp.issue.or(c.push_issue);
            }
            if stamp.head.is_some() {
                last_head_at = place;
            }
            if matches!(
                stamp.change,
                Change::Open { push: None, .. } | Change::Read(_)
            ) {
                c.issue = c.issue.or(stamp.issue);
            }
            match &stamp.change {
                Change::Open { compared, .. } => {
                    established = true;
                    if *compared {
                        c.comparison = Some((place, stamp));
                    }
                    if let Some(merges) = stamp.mergeable {
                        c.mergeable = Some((place, merges));
                    }
                }
                Change::Read(_) => {
                    pending_read = None;
                    c.read = Some(stamp);
                }
                Change::Labels(names) => c.labels = Some(names),
                Change::Edit => {
                    pending_read = None;
                    // The paths are against the base. A title can make a
                    // draft, so each edit needs a new read (#3738).
                    if !stamp.text_only {
                        c.comparison = None;
                        c.mergeable = None;
                    }
                    c.read = None;
                }
                _ => (),
            }
        }
        c
    }

    /// Find the EVT of each place that an earlier version saved without it. They
    /// have no order without it once EVT is made again. An event of a later EVT can
    /// have the ID, the place and the head of an old one, but another comparison.
    pub async fn date(&mut self, hub: &dyn Hub, repo: &str) -> Result<()> {
        let (seen, number) = (&self.seen, self.number);
        for (&seq, stamp) in &mut self.timeline {
            if stamp.origin.is_some() {
                continue;
            }
            let paths = self.files.get(&seq);
            let same = |m: &Message| {
                seen.contains(&m.env.id)
                    && Observation::read(m).is_ok_and(|o| {
                        (o.repo.as_str(), o.number) == (repo, number)
                            && (&o.head, o.issue) == (&stamp.head, stamp.issue)
                            && (paths.is_none() || o.files.as_ref() == paths)
                    })
            };
            let found = Origin::of_place(hub, &["evt.forge.pr"], seq, same).await?;
            stamp.origin = Some(found);
            if paths.is_none() {
                // Nothing tells whether that event had the paths that it had.
                stamp.source = None;
            }
        }
        for (&seq, &open) in &self.states {
            // Place 0 stands for what was before anything is known.
            if seq == 0 || self.states_in.contains_key(&seq) {
                continue;
            }
            let same = |m: &Message| {
                // One of an earlier lifetime does not have what it saw.
                (seen.is_empty() || seen.contains(&m.env.id))
                    && Observation::read(m).is_ok_and(|o| {
                        (o.repo.as_str(), o.number) == (repo, number) && o.shows() == Some(open)
                    })
            };
            let found = Origin::of_place(hub, &["evt.forge.pr"], seq, same).await?;
            self.states_in.insert(seq, found);
        }
        Ok(())
    }

    /// The paths that it changes, if a whole comparison of its last push is known.
    pub fn compared(&self) -> Option<&[String]> {
        self.files.values().next_back().map(Vec::as_slice)
    }

    pub fn paths(&self, current: &Current<'_>) -> Option<&[String]> {
        let (at, _) = current.comparison?;
        let files = self.files.get(&at.seq);
        files
            .filter(|_| self.files_at(at.seq).is(&at))
            .map(Vec::as_slice)
    }

    pub fn labels(&self, current: &Current<'_>) -> Option<Vec<String>> {
        let mut names = current.labels?.to_vec();
        if self.risk_high && !crate::tier::has_label(&names, "risk-high") {
            names.push("risk-high".into());
        }
        Some(names)
    }
}
