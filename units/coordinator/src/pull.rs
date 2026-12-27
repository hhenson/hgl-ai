//! Retain unbound webhook facts by PR, never by commit. The first verified
//! association freezes this document as the initial value for the task row.
//! From then on all changes (including an unbound close) go through the pool.
use crate::{
    Task,
    events::{Landing, commit, timestamp},
    evt::{At, Origin},
    proof::Withheld,
    refusal::Refusals,
};
use anyhow::{Context, Result, bail, ensure};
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
        at: u64,
        l: &Landing,
    ) -> Result<Option<Task>> {
        let keep = |s: &mut Stage| l.issue.is_none() && s.landings.insert(at, l.clone()).is_none();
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
        staged.refusals.date(hub).await?;
        if keep(&mut staged) {
            crate::evidence::save(hub, &key, revision, serde_json::to_value(&staged)?).await?;
        }
        Ok(None)
    }

    /// The PRs proved to be the task's, each as it was then. A cut between
    /// that proof and the task's row leaves one known only here.
    pub async fn proved(hub: &dyn Hub, task: &Task) -> Result<Vec<Staged>> {
        let mut found = Vec::new();
        for key in hub.doc_keys(&stage_prefix(&task.repo)?).await? {
            if let Some((s, _)) = crate::evidence::recover::<Stage>(hub, &key).await?
                && s.issue == Some(task.issue)
            {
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
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    landings: BTreeMap<u64, Landing>,
    // Objections of an architect that named the PR alone, by event ID.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    withheld: BTreeMap<String, Withheld>,
}

/// What a task takes over with its PR.
pub(crate) struct Staged {
    pub pull: Pull,
    pub refusals: Refusals,
    pub landings: BTreeMap<u64, Landing>,
    pub withheld: BTreeMap<String, Withheld>,
}

impl Staged {
    /// Find the EVT of each place that an earlier version saved without it.
    pub async fn date(&mut self, hub: &dyn Hub) -> Result<()> {
        self.refusals.date(hub).await?;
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
    seen: BTreeSet<String>,
    timeline: BTreeMap<u64, Stamp>,
    // Keep the paths separate from the small stamps needed to reconstruct
    // return pushes. A comparison without a retained payload cannot pass.
    files: BTreeMap<u64, Vec<String>>,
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
    /// An opening, or a supplement to one. A push is neither.
    fn opens(&self) -> bool {
        matches!(self.change, Change::Open { push: None, .. })
    }
}

#[derive(Default)]
pub(crate) struct Current<'a> {
    pub head: Option<&'a String>,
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
    comparison: Option<(u64, &'a Stamp)>,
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

impl Pull {
    pub async fn apply(&mut self, hub: &dyn Hub, o: &Observation) -> Result<bool> {
        if !self.seen.insert(o.id.clone()) {
            return Ok(false);
        }
        if self.merged.is_some() {
            return Ok(self.after_close(o));
        }
        self.number = o.number;
        if matches!(o.change, Change::Close { .. }) {
            // A reopening can come before the close that it follows.
            for (&at, _) in self.timeline.iter().filter(|(_, s)| s.opens()) {
                self.states.insert(at, true);
            }
            self.after_close(o);
            self.settle(hub, &o.repo).await?;
            return Ok(true);
        }
        if self.closed || !self.states.is_empty() {
            self.after_close(o);
        }
        if let Change::Labels(names) = &o.change {
            self.risk_high |= crate::tier::has_label(names, "risk-high");
        }
        self.timeline.insert(
            o.seq,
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
        if let Some(paths) = &o.files {
            self.files.insert(o.seq, paths.clone());
        }
        self.settle(hub, &o.repo).await?;
        Ok(true)
    }

    /// Whether it is closed now, and the paths that it needs. An opening
    /// placed after the last close starts it again (#2970). A merge is final.
    async fn settle(&mut self, hub: &dyn Hub, repo: &str) -> Result<()> {
        self.closed = self.merged.is_some()
            || match self.last_close() {
                Some(at) => !self.timeline.range(at..).any(|(_, s)| s.opens()),
                None => self.closed,
            };
        if self.closed {
            self.files.clear();
            return Ok(());
        }
        self.reconcile_files(hub, repo).await
    }

    fn last_close(&self) -> Option<u64> {
        let mut states = self.states.iter().rev();
        states.find(|(_, open)| !**open).map(|(&at, _)| at)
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
            ..Self::default()
        }
    }

    /// Where a former PR was opened again after `began`. The forge states a
    /// Ready's supplement as an opening, too, so only one that finds the PR
    /// closed is a reopening. One stated after the merge is none.
    pub fn returned(&self, began: u64) -> Option<u64> {
        let last = self.states.values().next_back();
        if self.merged.is_some() && last.is_some_and(|open| *open) {
            return None;
        }
        let mut was_open = false;
        self.states.iter().find_map(|(&at, &open)| {
            let before = std::mem::replace(&mut was_open, open);
            (open && !before && at > began).then_some(at)
        })
    }

    /// Record whether this shows the PR open, and the head that merged. That
    /// also decides how its task ends, and can correct an end.
    pub fn after_close(&mut self, o: &Observation) -> bool {
        let open = match o.change {
            Change::Close { merged } => {
                if merged && self.merged.is_none() {
                    self.merged.clone_from(&o.head);
                }
                false
            }
            // A push can be stated after the close that it preceded.
            Change::Open { push: None, .. } => true,
            _ => return false,
        };
        self.states.insert(o.seq, open).is_none()
    }

    /// Closed, not opened again since, and not merged. The forge states a
    /// merge onto main as one, and never as a close alone.
    pub fn gone(&self) -> bool {
        let last = self.states.last_key_value();
        self.closed && self.merged.is_none() && last.is_some_and(|(_, open)| !open)
    }

    /// Where this PR gave way to one first seen at `from`: the close that
    /// held then, else the next one. What became of it later moves nothing.
    pub fn gave_way(&self, from: u64) -> Option<u64> {
        match self.states.range(..=from).next_back() {
            Some((&at, false)) => Some(at),
            _ => {
                let mut later = self.states.range(from..);
                later.find(|(_, open)| !**open).map(|(&at, _)| at)
            }
        }
    }

    /// Where its present opening began: the first one after its last close,
    /// or else the first place that names it.
    pub fn began(&self) -> u64 {
        let after = self.last_close().unwrap_or_default();
        let mut opened = self.timeline.range(after..).filter(|(_, s)| s.opens());
        match opened.next() {
            Some((&at, _)) if after > 0 => at,
            _ => self.first(),
        }
    }

    /// The first EVT place that names this PR.
    pub fn first(&self) -> u64 {
        self.timeline.keys().next().copied().unwrap_or_default()
    }

    // A skipped push can make even a same-head supplement stale. Cache
    // the selected payload, and recover a reselected original by EVT ID.
    // EVT can expire before the journal. Missing paths leave the decision
    // waiting for a new comparison, without holding up the consumer.
    async fn reconcile_files(&mut self, hub: &dyn Hub, repo: &str) -> Result<()> {
        let selected = self.current().comparison.map(|(at, _)| at);
        self.files.retain(|&at, _| Some(at) == selected);
        if let Some(at) = selected
            && !self.files.contains_key(&at)
            && let Some(id) = &self.timeline[&at].source
            && let Some(m) = hub.fetch(id).await?
            // A replay under the same ID cannot replace the expired original.
            && m.place.stream == "EVT" && m.place.seq == at
        {
            let original = Observation::read(&m)?;
            let stamp = &self.timeline[&at];
            ensure!(
                original.id == *id
                    && original.repo == repo
                    && original.number == self.number
                    && original.head == stamp.head
                    && original.issue == stamp.issue,
                "inconsistent original comparison"
            );
            self.files
                .insert(at, original.files.context("missing whole comparison")?);
        }
        Ok(())
    }

    // Reconcile in EVT order even when a skipped push is delivered last.
    // Reads can precede the push they describe. Only a distinct push
    // establishes a return to a retired SHA.
    pub fn current(&self) -> Current<'_> {
        self.through(u64::MAX)
    }

    /// A close at the bound counts even without a later timeline stamp.
    /// Keep the closed head in current() for a late landing.
    pub fn open_at(&self, at: u64) -> Option<Current<'_>> {
        if self
            .states
            .range(..=at)
            .next_back()
            .is_some_and(|(_, open)| !open)
        {
            return None;
        }
        Some(self.through(at))
    }

    fn through(&self, through: u64) -> Current<'_> {
        let mut c = Current::default();
        let mut retired = BTreeSet::new();
        // A pending visit can have a binding or read even after the read
        // itself expires. Only a different observed head ends that history.
        let mut pending_head = None;
        let mut pending_read: Option<&Stamp> = None;
        let mut last_push = 0;
        let mut last_head_at = At::default();
        let mut established = false;
        let mut closes = self.states.iter().filter(|(_, open)| !**open).peekable();
        let mut shut = false;
        for (&at, stamp) in self.timeline.range(..=through) {
            let place = At {
                seq: at,
                origin: stamp.origin,
            };
            while closes.next_if(|(close, _)| **close < at).is_some() {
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
                        c.comparison = Some((at, stamp));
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

    /// Find the EVT of the places that bound the current visit, where an earlier
    /// version saved them without it.
    pub async fn date(&mut self, hub: &dyn Hub, repo: &str) -> Result<()> {
        let now = self.current();
        let bounds = [now.ready_after, now.evidence_after, now.returned];
        let bounds: BTreeSet<u64> = bounds.iter().map(|at| at.seq).collect();
        for seq in bounds {
            let Some(stamp) = self.timeline.get_mut(&seq) else {
                continue;
            };
            if stamp.origin.is_some() {
                continue;
            }
            let (seen, number) = (&self.seen, self.number);
            let same = |m: &Message| {
                seen.contains(&m.env.id)
                    && Observation::read(m).is_ok_and(|o| {
                        (o.repo.as_str(), o.number) == (repo, number)
                            && (&o.head, o.issue) == (&stamp.head, stamp.issue)
                    })
            };
            let found = Origin::of_place(hub, &["evt.forge.pr"], seq, same).await?;
            stamp.origin = Some(found);
        }
        Ok(())
    }

    pub fn paths(&self, current: &Current<'_>) -> Option<&[String]> {
        let (at, _) = current.comparison?;
        self.files.get(&at).map(Vec::as_slice)
    }

    pub fn labels(&self, current: &Current<'_>) -> Option<Vec<String>> {
        let mut names = current.labels?.to_vec();
        if self.risk_high && !crate::tier::has_label(&names, "risk-high") {
            names.push("risk-high".into());
        }
        Some(names)
    }
}
