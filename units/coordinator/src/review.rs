//! Ready order from candidates.rs. One review input step per owning task.
//! Order by the hub's EVT place, not a sender's clock.
use crate::{
    Assessment, LandingSettings, Requirement, Rules, Task,
    events::{Fact, Landing, fact},
    evt::{At, Origin},
    landings::Landings,
    pull::{Current, Observation, Pull},
    writers::Writers,
};
use hgl_ai_kit::{About, Draft, Hub, Message};
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::collections::{BTreeMap, BTreeSet};

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub(crate) struct History {
    ready: BTreeMap<String, Vec<Ready>>,
    seen: BTreeSet<String>,
    // The PR that is followed, and the task's others by number.
    pull: Option<Pull>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    others: BTreeMap<u64, Pull>,
    // PRs of earlier lifetimes that were not opened again in this one, as far
    // as is known. They count for nothing yet.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    former: BTreeMap<u64, Pull>,
    // Landings of those, by EVT place, until the PR's opening is known.
    #[serde(default, skip_serializing_if = "Landings::is_empty")]
    former_landings: Landings,
    // The PRs of an earlier lifetime that opened again in this one. What landed
    // before that is of the earlier one, however late it comes.
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    returned: BTreeSet<u64>,
    // Where a later PR that was followed before this one closed.
    #[serde(default)]
    followed_from: u64,
    // The EVT that this place is of.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    followed_from_in: Option<Origin>,
    // Landings at a head that the forge has yet to state, by EVT place.
    #[serde(default, skip_serializing_if = "Landings::is_empty")]
    landings: Landings,
    issue_labels: Option<Vec<String>>,
    issue_risk_high: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    lander_floor: Option<(u64, String, At)>,
    #[serde(default)]
    pub issue_state: IssueState,
    pub writers: Writers,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub writer_aside: Option<WriterAside>,
    pub step: Option<ReviewDecision>,
}

/// An operator's decision for one PR head and one detached writer line.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct WriterAside {
    pub pr: u64,
    pub head: String,
    pub commit: String,
    pub asked: crate::events::AskedBy,
    #[serde(default)]
    pub published: bool,
}

impl WriterAside {
    pub fn decision(&self, task: &Task) -> Draft {
        let mut body = json!({"trigger":0,"action":"superseded","state":"applied","to":null,
            "candidates":[],"detached_writer_head":self.commit,
            "reason":format!("set aside detached writer line at {}; the operator: {}",
                self.commit, self.asked.reason)});
        self.asked.mark(&mut body);
        Draft::new("evt.coordinator.decision", body)
            .v(2)
            .id(format!("writers-{}", self.asked.key()))
            .about(About {
                repo: Some(task.repo.clone()),
                issue: Some(task.issue),
                pr: Some(self.pr),
                head: Some(self.head.clone()),
                ..Default::default()
            })
    }
}

/// The EVT places of the issue's newest opening and closure. The later one
/// holds, in whatever order they come.
#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize)]
pub(crate) struct IssueState {
    opened: u64,
    closed: u64,
    // The EVT of each of these places.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    opened_in: Option<Origin>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    closed_in: Option<Origin>,
    // The forge's own time of that closure, in nanoseconds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    closed_at: Option<i64>,
}

fn nanos(at: &str) -> Option<i64> {
    let at = chrono::DateTime::parse_from_rfc3339(at).ok()?;
    at.timestamp_nanos_opt()
}

impl IssueState {
    /// Whether the forge has stated neither an opening nor a closure.
    pub fn unknown(&self) -> bool {
        self.opened == 0 && self.closed == 0
    }
    /// The place of the newest opening.
    pub fn opened(&self) -> At {
        At {
            seq: self.opened,
            origin: self.opened_in,
        }
    }
    fn closure(&self) -> At {
        At {
            seq: self.closed,
            origin: self.closed_in,
        }
    }
    pub fn closed(&self) -> bool {
        self.closure().newer(&self.opened())
    }
    /// True if this opening is the newest.
    pub fn open(&mut self, at: At) -> bool {
        let newer = at.newer(&self.opened());
        if newer {
            (self.opened, self.opened_in) = (at.seq, at.origin);
        }
        newer
    }
    /// The same of a closure, with the forge's own time of it.
    pub fn close(&mut self, at: At, closed_at: &serde_json::Value) -> bool {
        let newer = at.newer(&self.closure());
        if newer {
            (self.closed, self.closed_in) = (at.seq, at.origin);
            self.closed_at = closed_at.as_str().and_then(nanos);
        }
        newer
    }
    /// Find the EVT of each place that an earlier version saved without it.
    async fn date(&mut self, hub: &dyn Hub, task: &Task) -> anyhow::Result<()> {
        if self.opened > 0 && self.opened_in.is_none() {
            self.opened_in = Some(opened_at(hub, task, self.opened).await?);
        }
        if self.closed > 0 && self.closed_in.is_none() {
            let known = self.closed_at;
            let same = |m: &Message| {
                let at = m.body["closed_at"].as_str().and_then(nanos);
                matches!(fact(m), Ok(Fact::Closed(t, None)) if t == *task)
                    && (known.is_none() || known == at)
            };
            let found = Origin::of_place(hub, &["evt.forge.issue"], self.closed, same).await?;
            self.closed_in = Some(found);
        }
        Ok(())
    }
    /// Whether it was opened again after this closure, or after a later one.
    pub fn opened_after(&self, closed_at: &str) -> bool {
        let asked = nanos(closed_at);
        !self.closed() && asked.is_some() && self.closed_at >= asked
    }
    /// Whether a closure came after this place.
    pub fn closed_since(&self, at: At) -> bool {
        self.closure().newer(&at)
    }
}

/// The EVT of an opening of the task's issue that was saved by its place alone.
pub(crate) async fn opened_at(hub: &dyn Hub, task: &Task, seq: u64) -> anyhow::Result<Origin> {
    let same = |m: &Message| matches!(fact(m), Ok(Fact::Reopened(t)) if t == *task);
    Origin::of_place(hub, &["evt.forge.issue"], seq, same).await
}

/// One stay of a PR at a head.
pub(crate) struct Visit {
    pub pr: u64,
    pub head: String,
    /// A distinct push of the same SHA can leave all three boundaries intact.
    pub push: Option<u64>,
    /// The EVT place of the push that returned to the head, or 0.
    pub from: At,
    /// The EVT place after which evidence can belong to it.
    pub after: At,
    /// A reopening needs a new Ready even when it keeps the same head.
    pub ready_after: At,
}

impl Visit {
    /// Whether something that rests on this EVT place belongs here. Compare
    /// places, never two visits: an earlier event that comes late can show
    /// that this visit is a return, or move the place it starts after.
    pub fn holds(&self, at: At) -> bool {
        !self.from.newer(&at)
    }
}

/// The topic seat and the role that a Ready came from.
fn topic(m: &Message) -> Option<(String, String)> {
    match m.env.seat_parts.as_ref().map(|p| &p.seat) {
        Some(hgl_ai_kit::Seat::Topic { name, .. }) => Some((name.clone(), m.env.role.clone()?)),
        _ => None,
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct Ready {
    at: u64,
    /// The EVT that `at` is of.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    origin: Option<Origin>,
    /// The preceding place of this claim, even if routing was held for both.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    previous: Option<At>,
    pr: Option<u64>,
    topic: Option<(String, String)>,
}

impl Ready {
    fn place(&self) -> At {
        At {
            seq: self.at,
            origin: self.origin,
        }
    }
}

/// The newest of these.
fn newest<'a>(claims: impl IntoIterator<Item = &'a Ready>) -> Option<&'a Ready> {
    let newer = |a: &'a Ready, b: &'a Ready| if a.place().newer(&b.place()) { a } else { b };
    claims.into_iter().reduce(newer)
}

#[derive(Clone, Debug, Serialize, Deserialize, Eq, PartialEq)]
pub struct Candidate {
    pub pr: u64,
    pub head: String,
    pub ready_at: u64,
    pub class: Requirement,
    pub assessment: Assessment,
    #[serde(default, skip_serializing_if = "crate::Area::plain")]
    pub area: crate::Area,
    pub writers: BTreeSet<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize, Eq, PartialEq)]
pub struct ReviewDecision {
    pub task: Task,
    pub trigger: u64,
    pub head: String,
    pub pr: Option<u64>,
    pub choice: Result<Candidate, String>,
    supersedes: Option<String>,
    // One trigger can fold several tasks, for a same-ID writer conflict.
    // Each task then needs its own decision ID, and so does a new lifetime
    // whose trigger the one before can have used.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) scope: Option<String>,
    // No other decision has it, also none of another task at the same place of
    // another EVT. One that an earlier version saved keeps the ID that it had.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    mark: Option<String>,
    // The ID of the untold decision that this one took the place of. It goes out
    // under that same ID, of which the hub keeps one, whoever publishes first.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    recalled: Option<String>,
}

/// A stable ID fragment for one task, for IDs shared by a trigger.
pub(crate) fn scope(task: &Task) -> String {
    use sha2::{Digest, Sha256};
    let digest = format!(
        "{:x}",
        Sha256::digest(format!("{}#{}", task.repo, task.issue))
    );
    digest[..16].to_owned()
}

impl History {
    pub fn seen(&self, id: &str) -> bool {
        self.seen.contains(id)
    }

    pub fn issue(&mut self, id: &str, names: Vec<String>, current: bool) {
        self.seen.insert(id.to_owned());
        // No actor is stamped on a label snapshot. Only proof of an owner
        // removal could clear the observed risk-high floor.
        self.issue_risk_high |= crate::tier::has_label(&names, "risk-high");
        if current {
            self.issue_labels = Some(names);
        }
        if self.issue_risk_high
            && let Some(labels) = &mut self.issue_labels
            && !crate::tier::has_label(labels, "risk-high")
        {
            labels.push("risk-high".into());
        }
    }

    pub fn lander_tier(&mut self, answer: &crate::lander::Answer) {
        if answer.minimum_tier == Some(3)
            && let Some(visit) = self.visit()
            && visit.pr == answer.pr
            && Some(&visit.head) == answer.head.as_ref()
            && answer.at().newer(&visit.after)
            && self
                .lander_floor
                .as_ref()
                .is_none_or(|(_, _, at)| answer.at().newer(at))
        {
            self.lander_floor = Some((visit.pr, visit.head, answer.at()));
        }
    }

    /// The issue's newest labels.
    pub fn labels(&self) -> &[String] {
        self.issue_labels.as_deref().unwrap_or_default()
    }

    /// The place and the head of the task's newest Ready.
    pub fn newest_ready(&self) -> Option<(At, &str)> {
        let heads = self.ready.iter();
        let each = heads.filter_map(|(head, claims)| Some((newest(claims)?, head)));
        let last = each.reduce(|a, b| {
            if a.0.place().newer(&b.0.place()) {
                a
            } else {
                b
            }
        });
        last.map(|(ready, head)| (ready.place(), head.as_str()))
    }

    /// The head of the newest Ready, unless the open PR has moved on from it.
    pub fn unstated_ready(&self) -> Option<&str> {
        let (at, head) = self.newest_ready()?;
        let open = self.pull.as_ref().filter(|p| !p.closed);
        open.is_none_or(|p| !p.left(head, at)).then_some(head)
    }

    /// The place of the newest Ready at this head, if it can still be
    /// reviewed. One whose push the forge has yet to state can.
    pub fn waiting_ready(&self, head: &str) -> Option<At> {
        let ready = newest(self.ready.get(head)?)?;
        let at = ready.place();
        let waits = self.pull.as_ref().is_none_or(|p| {
            let now = p.current();
            if p.closed {
                p.shut().is_some_and(|closed| ready.place().newer(&closed))
            } else if now.head.is_some_and(|h| h == head) {
                ready.place().newer(&now.ready_after)
            } else {
                self.newest_ready() == Some((ready.place(), head))
            }
        });
        waits.then_some(at)
    }

    /// Merged or landed. Only the record that is still to come ends the task.
    pub fn awaits_record(&self) -> bool {
        !self.landings.is_empty() || self.pulls().any(|p| p.merged.is_some())
    }

    pub fn evidence_after(&self) -> At {
        let pull = self.pull.as_ref();
        pull.map_or_else(At::default, |p| p.current().evidence_after)
    }

    /// The open PR's current visit. Evidence and decisions for another one
    /// never apply to it.
    pub fn visit(&self) -> Option<Visit> {
        let pull = self.pull.as_ref().filter(|p| !p.closed)?;
        let current = pull.current();
        Some(Visit {
            pr: pull.number,
            head: current.head?.clone(),
            push: current.push,
            from: current.returned,
            after: current.evidence_after,
            ready_after: current.ready_after,
        })
    }

    /// A conflicting head read retains the prior visit until a distinct push.
    pub fn awaits_push(&self) -> bool {
        self.pull
            .as_ref()
            .filter(|p| !p.closed)
            .is_some_and(|p| p.current().awaiting_push)
    }

    pub fn open_at(&self, head: &str, at: At) -> Option<Current<'_>> {
        let then = self.pull.as_ref()?.open_at(at)?;
        (!then.awaiting_push && then.head.is_some_and(|h| h == head)).then_some(then)
    }

    /// The open PR's visit, if the forge says that its head does not merge with
    /// `main`, and the EVT place that says so. It says the same of any draft.
    pub fn unmergeable(&self) -> Option<(Visit, At)> {
        let now = self.visit()?;
        let current = self.pull.as_ref()?.current();
        let (at, _) = current.mergeable.filter(|(_, merges)| !merges)?;
        let counts = !current.awaiting_push && current.draft() == Some(false);
        counts.then_some((now, at))
    }

    /// Whether the forge said after this EVT place that the open PR's head
    /// merges with `main`, and nothing else since.
    pub fn merges_since(&self, at: At) -> bool {
        let open = self.pull.as_ref().filter(|p| !p.closed);
        let said = open.and_then(|p| p.current().mergeable);
        said.is_some_and(|(said, merges)| merges && said.newer(&at))
    }

    /// The EVT of the oldest event that is known of this PR.
    pub fn born(&self, pr: u64) -> Option<Origin> {
        self.pulls().find(|p| p.number == pr)?.born()
    }

    /// The place where the forge said whether the PR merges, with the EVT of that.
    pub fn mergeable_at(&self, seq: u64) -> Option<At> {
        self.pull.as_ref()?.mergeable_at(seq)
    }

    /// A Ready at a head that does not merge. The forge may never confirm it,
    /// so its paths, its tier and its writers can stay unknown: only a send-back
    /// may go by this.
    pub fn stuck(&self, task: &Task, rules: &Rules) -> Option<Candidate> {
        let (now, _) = self.unmergeable()?;
        let (.., ready) = self.claimed(task, rules).ok()?;
        Some(Candidate {
            pr: now.pr,
            head: now.head,
            ready_at: ready.at,
            class: Requirement::parse(self.issue_labels.as_ref()?)?,
            assessment: Assessment {
                tier: 3,
                review_receipt: true,
                bar: None,
            },
            area: crate::Area::default(),
            writers: BTreeSet::new(),
        })
    }

    /// The open PR lacks its read alone, which is on its way.
    pub fn awaits_read(&self) -> bool {
        let open = self.pull.as_ref().filter(|p| !p.closed);
        open.is_some_and(|p| p.current().awaits_read())
    }

    pub fn active(&self) -> bool {
        self.pull.is_some() || !self.ready.is_empty()
    }

    pub fn current(
        &self,
        task: &Task,
        rules: &Rules,
        settings: &LandingSettings,
    ) -> Option<ReviewDecision> {
        if settings.followed(&task.repo) {
            return None;
        }
        let mut step = self.step.clone()?;
        step.choice = self.plan_item(task, rules, settings);
        Some(step)
    }

    fn pulls(&self) -> impl Iterator<Item = &Pull> {
        self.pull.iter().chain(self.others.values())
    }

    pub fn numbers(&self) -> impl Iterator<Item = u64> {
        self.pulls().map(|p| p.number)
    }

    /// The PRs that were seen before this place, or all.
    pub fn first_before(&self, at: Option<At>) -> impl Iterator<Item = u64> {
        let old = self
            .pulls()
            .filter(move |p| at.is_none_or(|at| at.newer(&p.first())));
        old.map(|p| p.number)
    }

    /// The PRs that merged, also those of earlier lifetimes.
    pub fn merged(&self) -> impl Iterator<Item = u64> {
        let all = self.pulls().chain(self.former.values());
        all.filter(|p| p.merged.is_some()).map(|p| p.number)
    }

    /// These PRs, as the next lifetime starts with them.
    pub fn retire<'a>(&mut self, old: &Self, numbers: impl Iterator<Item = &'a u64>) {
        for &n in numbers {
            let mut known = old.pulls().chain(old.former.values());
            let known = known.find(|p| p.number == n);
            self.former.insert(n, Pull::former(n, known));
        }
    }

    /// Whether this PR of the task has merged, and whether it is closed without.
    pub fn pull_now(&self, pr: u64) -> Option<(bool, bool)> {
        let mut all = self.pulls().chain(self.former.values());
        let pull = all.find(|p| p.number == pr)?;
        Some((pull.merged.is_some(), pull.gone()))
    }

    pub fn knows(&self, pr: u64) -> bool {
        self.numbers().any(|n| n == pr)
    }

    /// Whether the issue is closed and no landing can follow. A PR that is
    /// open can still have merged, and a merged one waits for the lander.
    pub fn over(&self) -> bool {
        self.issue_state.closed() && self.pulls().all(Pull::gone)
    }

    /// A PR that can still land, as far as the forge has said.
    pub fn open_pull(&self) -> Option<u64> {
        let mut open = self.pulls().filter(|p| p.merged.is_none() && !p.gone());
        open.next().map(|p| p.number)
    }

    /// The same with the paths that it changes, where they are known whole.
    pub fn open_files(&self) -> Option<(u64, Option<&[String]>)> {
        let mut open = self.pulls().filter(|p| p.merged.is_none() && !p.gone());
        open.next().map(|p| (p.number, p.compared()))
    }

    /// The PRs of this lifetime that merged. While the task goes on, the lander
    /// has no landing on record for them.
    pub fn unrecorded(&self) -> Vec<u64> {
        let merged = self.pulls().filter(|p| p.merged.is_some());
        merged.map(|p| p.number).collect()
    }

    /// Whether the landing is of this task's PR, at the head that merged.
    /// False if the forge has not yet stated that head.
    pub fn lands(&self, l: &Landing) -> Result<bool, &'static str> {
        if self.pulls().next().is_none() {
            return Ok(true);
        }
        let other = "landing at another head than its PR's merge";
        match self.of_landing(l) {
            Some(p) if p.merged.is_some() && !p.at_head(l) => Err(other),
            Some(p) => Ok(p.at_head(l)),
            None if l.pr.is_some() => Err("landing of another PR for task"),
            None if self.pulls().any(|p| p.merged.is_some()) => Err(other),
            None => Ok(false),
        }
    }

    /// The PR that this landing is of. One that names no PR is of a merge that is
    /// known, or else of the PR that is followed, if that is at its head. The head
    /// of a PR that gave way to another says nothing.
    fn of_landing(&self, l: &Landing) -> Option<&Pull> {
        if let Some(n) = l.pr {
            return self.pulls().find(|p| p.number == n);
        }
        let mut merged = self.pulls().filter(|p| p.merged.is_some()).peekable();
        if merged.peek().is_some() {
            return merged.find(|p| p.at_head(l));
        }
        self.pull.as_ref().filter(|p| p.at_head(l))
    }

    /// Keep a landing until the forge states the head that it names.
    pub fn hold(&mut self, at: At, l: Landing) {
        self.landings.keep(at, l);
    }

    /// Those that are kept, in the order of EVT.
    pub fn held(&self) -> Vec<(At, Landing)> {
        self.landings.all()
    }

    pub fn release(&mut self, at: At, l: &Landing) {
        self.landings.remove(at, l);
    }

    /// Take in a PR that was proved to be the task's while its row was not
    /// saved.
    pub fn adopt(&mut self, pull: Pull) {
        self.others.insert(pull.number, pull);
        self.follow();
    }

    /// What became of a PR after the task's end.
    pub fn after_end(&mut self, o: &Observation) -> bool {
        let pull = self.others.get_mut(&o.number);
        pull.is_some_and(|p| p.after_close(o))
    }

    /// Keep the landing of a PR of an earlier lifetime. Its opening in this
    /// one can come later.
    pub fn hold_former(&mut self, at: At, l: Landing) {
        self.former_landings.keep(at, l);
    }

    /// Take in an event of a PR of an earlier lifetime. Once it is known to
    /// have opened again after `began`, the PR is the task's again, with all
    /// that this lifetime has on it.
    pub async fn returns(
        &mut self,
        hub: &dyn Hub,
        o: &Observation,
        began: At,
    ) -> anyhow::Result<Option<Pull>> {
        let new = || Pull::former(o.number, None);
        let pull = self.former.entry(o.number).or_insert_with(new);
        pull.apply(hub, o).await?;
        if pull.returned(began).is_none() {
            return Ok(None);
        }
        self.returned.insert(o.number);
        Ok(self.former.remove(&o.number))
    }

    /// Whether this landing is from before its PR opened again in the lifetime
    /// that `began` there, as far as the forge's events show by now.
    pub fn before_return(&self, at: At, l: &Landing, began: At) -> bool {
        let pull = self.of_landing(l);
        let pull = pull.filter(|p| self.returned.contains(&p.number));
        let opened = pull.and_then(|p| p.reopened(began));
        opened.is_some_and(|opened| !at.newer(&opened))
    }

    /// An event can show an earlier opening of a PR, or change which PR a landing
    /// is of. Keep apart what is from before the opening, and take back what is
    /// not. True if one moved, which says nothing of what lands.
    pub fn sort_landings(&mut self, began: At) -> bool {
        let mut moved = false;
        for (at, l) in self.landings.all() {
            if self.before_return(at, &l, began) {
                self.landings.remove(at, &l);
                self.former_landings.keep(at, l);
                moved = true;
            }
        }
        for (at, l) in self.former_landings.all() {
            // It can come to match a PR that is new in this lifetime, too.
            let known = self.of_landing(&l).is_some() && !began.newer(&at);
            if known && !self.before_return(at, &l, began) {
                self.former_landings.remove(at, &l);
                self.landings.keep(at, l);
                moved = true;
            }
        }
        moved
    }

    // A closed PR that did not merge gives way to the task's next one.
    fn follow(&mut self) -> bool {
        if let Some(p) = &self.pull
            && (!p.closed || p.merged.is_some())
        {
            return false;
        }
        let open = self.others.values().find(|p| !p.closed);
        let next = open.or(self.others.values().next().filter(|_| self.pull.is_none()));
        let Some(next) = next.map(|p| p.number) else {
            return false;
        };
        let next = self.others.remove(&next);
        if let Some(old) = std::mem::replace(&mut self.pull, next) {
            if self.pull.as_ref().is_some_and(|p| p.number < old.number) {
                let from = self.followed_from();
                let from = from.or_newer(old.shut().unwrap_or_default());
                (self.followed_from, self.followed_from_in) = (from.seq, from.origin);
            }
            self.others.insert(old.number, old);
        }
        true
    }

    fn followed_from(&self) -> At {
        At {
            seq: self.followed_from,
            origin: self.followed_from_in,
        }
    }

    // A Ready that names no PR belongs to the one followed at its place.
    // The close of an earlier PR can come late, and so can the Ready.
    // What becomes of that PR once it has given way takes no Ready back.
    fn unnamed_after(&self, pull: &Pull) -> At {
        self.others
            .range(..pull.number)
            .filter_map(|(_, p)| p.gave_way(pull.began()))
            .fold(self.followed_from(), At::or_newer)
    }

    /// Whether a Ready at this place can count for the PR's current visit.
    pub fn counts(&self, pr: Option<u64>, at: At) -> bool {
        let Some(pull) = &self.pull else {
            return false;
        };
        at.newer(&pull.current().ready_after)
            && match pr {
                Some(n) => n == pull.number,
                None => at.newer(&self.unnamed_after(pull)),
            }
    }

    /// Another PR of the task is kept while one is open, and refused so that
    /// it is seen. It is followed once the first has closed.
    pub async fn observe(
        &mut self,
        hub: &dyn Hub,
        o: &Observation,
        initial: Pull,
    ) -> anyhow::Result<Result<bool, &'static str>> {
        let first = !self.knows(o.number);
        let pull = match &mut self.pull {
            Some(pull) if pull.number == o.number => pull,
            _ => self.others.entry(o.number).or_insert(initial),
        };
        let changed = pull.apply(hub, o).await?;
        let moved = self.follow();
        let open = |p: Option<&Pull>| p.is_some_and(|p| !p.closed);
        if open(self.pull.as_ref()) && open(self.others.get(&o.number)) {
            return Ok(Err("conflicting PR for task"));
        }
        Ok(Ok(first || changed || moved))
    }

    /// Find the EVT of each Ready that an earlier version saved without it, and
    /// of what was seen of the issue, of each PR and of each landing.
    pub async fn date(&mut self, hub: &dyn Hub, task: &Task) -> anyhow::Result<()> {
        self.issue_state.date(hub, task).await?;
        self.landings.date(hub).await?;
        self.former_landings.date(hub).await?;
        let others = self.others.values_mut().chain(self.former.values_mut());
        for pull in self.pull.iter_mut().chain(others) {
            pull.date(hub, &task.repo).await?;
        }
        if self.followed_from > 0 && self.followed_from_in.is_none() {
            let closed = self.pulls().find_map(|p| p.closed_at(self.followed_from));
            self.followed_from_in = match closed {
                Some(at) => at.origin,
                None => Origin::past_end(hub, self.followed_from).await?,
            };
        }
        let seen = &self.seen;
        for (head, claims) in &mut self.ready {
            for r in claims.iter_mut().filter(|r| r.origin.is_none()) {
                // Another Ready there, also of another task, was not seen.
                let same = |m: &Message| {
                    let about = m.env.about.as_ref();
                    seen.contains(&m.env.id)
                        && about.is_some_and(|a| a.head.as_ref() == Some(head) && a.pr == r.pr)
                        && topic(m) == r.topic
                };
                let found = Origin::of_place(hub, &["evt.roles.ready"], r.at, same).await?;
                r.origin = Some(found);
            }
        }
        Ok(())
    }

    /// The EVT of a Ready at this head that something rests on, which an earlier
    /// version saved by its place alone. The claims have to be dated first.
    pub async fn ready_origin(
        &self,
        hub: &dyn Hub,
        head: &str,
        seq: u64,
    ) -> anyhow::Result<Option<Origin>> {
        if seq == 0 {
            return Ok(None);
        }
        let mut claims = self.ready.get(head).into_iter().flatten();
        if let Some(r) = claims.find(|r| r.at == seq) {
            return Ok(r.origin);
        }
        // A newer one at the head can have taken its claim.
        let same = |m: &Message| {
            let about = m.env.about.as_ref();
            self.seen.contains(&m.env.id) && about.is_some_and(|a| a.head.as_deref() == Some(head))
        };
        let found = Origin::of_place(hub, &["evt.roles.ready"], seq, same).await?;
        Ok(Some(found))
    }

    /// The place of the Ready that this candidate was selected by, with its
    /// EVT. If that Ready is not known any more, its EVT is taken as gone.
    pub fn ready_place(&self, task: &Task, rules: &Rules, c: &Candidate) -> At {
        let gone = At {
            seq: c.ready_at,
            origin: Some(Origin::GONE),
        };
        match self.claimed(task, rules) {
            Ok((pull, now, ready))
                if pull.number == c.pr && now.head == Some(&c.head) && ready.at == c.ready_at =>
            {
                ready.place()
            }
            _ => gone,
        }
    }

    pub fn ready(&mut self, m: &Message, new: At) -> Result<bool, &'static str> {
        let about = m.env.about.as_ref().unwrap();
        let head = about.head.as_ref().unwrap();
        if !self.seen.insert(m.env.id.clone()) {
            return Ok(false);
        }
        let topic = topic(m);
        let claims = self.ready.entry(head.clone()).or_default();
        if let Some(claim) = claims
            .iter_mut()
            .find(|r| r.pr == about.pr && r.topic == topic)
        {
            let last = claim.place();
            if new.newer(&last) {
                claim.previous = Some(last);
                (claim.at, claim.origin) = (new.seq, new.origin);
            } else if last.newer(&new) && claim.previous.is_none_or(|at| new.newer(&at)) {
                claim.previous = Some(new);
            }
        } else {
            claims.push(Ready {
                pr: about.pr,
                at: new.seq,
                origin: new.origin,
                previous: None,
                topic,
            });
        }
        // It is kept for when its own PR is followed.
        let followed = self.pull.as_ref().filter(|p| !p.closed);
        match (followed, about.pr) {
            (Some(pull), Some(n)) if n != pull.number => Err("Ready names another PR"),
            _ => Ok(true),
        }
    }

    /// Either Ready can omit the PR. Check each place against its own cutoff,
    /// since a late push or reopening can put it outside this visit.
    pub fn repeated_ready(&self, head: &str, ready: At) -> bool {
        let claims = self.ready.get(head).into_iter().flatten();
        let Some(current) = claims.clone().find(|r| r.place().same_place(&ready)) else {
            return false;
        };
        claims.filter(|r| r.topic == current.topic).any(|r| {
            std::iter::once(r.place())
                .chain(r.previous)
                .any(|at| ready.newer(&at) && self.counts(r.pr, at))
        })
    }

    /// The followed PR, as it is now, and the newest Ready that counts for it.
    fn claimed(
        &self,
        task: &Task,
        rules: &Rules,
    ) -> Result<(&Pull, Current<'_>, &Ready), &'static str> {
        let pull = self
            .pull
            .as_ref()
            .ok_or("waiting for verified task and PR")?;
        if !self.landings.is_empty() {
            return Err("landed, waiting for the forge to state the landed head");
        }
        let merged = self.pulls().any(|p| p.merged.is_some());
        if self.issue_state.closed() {
            return Err(if merged {
                "issue closed, waiting for the lander's record of the merge. If none comes: \
                 hgl-ai coordinator override step REPO#N closed --reason TEXT"
            } else {
                "issue closed, waiting for the PR to close or land"
            });
        }
        if merged {
            return Err(
                "PR merged, waiting for the lander's record. If none comes, close the issue, then: \
                 hgl-ai coordinator override step REPO#N closed --reason TEXT",
            );
        }
        if pull.closed {
            return Err("PR closed");
        }
        let current = pull.current();
        if !current.agrees(task.issue) {
            return Err("conflicting PR owner");
        }
        let head = current.head.ok_or("unknown PR head")?;
        let mut claims = self
            .ready
            .get(head)
            .into_iter()
            .flatten()
            .filter(|r| {
                r.place().newer(&current.ready_after)
                    && (r.pr.is_some() || r.place().newer(&self.unnamed_after(pull)))
            })
            .peekable();
        claims.peek().ok_or("waiting for Ready at current head")?;
        if current.awaiting_push {
            return Err("waiting for a new push after conflicting PR heads");
        }
        let mut matching = claims
            .filter(|r| r.pr.is_none_or(|n| n == pull.number))
            .peekable();
        matching.peek().ok_or("Ready names another PR")?;
        let authors = matching.filter(|r| {
            r.topic
                .as_ref()
                .is_none_or(|(name, role)| self.writers.author(name, role, rules))
        });
        let ready = newest(authors).ok_or("waiting for control author")?;
        Ok((pull, current, ready))
    }

    /// The class and what it asks for by these settings. It needs no rules.
    fn assessed(
        &self,
        task: &Task,
        (pull, current): (&Pull, &Current<'_>),
        files: &[String],
        settings: &LandingSettings,
    ) -> Result<(Requirement, Assessment), &'static str> {
        let labels = self.issue_labels.as_ref().ok_or("missing issue labels")?;
        let class = Requirement::parse(labels).ok_or("missing or ambiguous complexity and risk")?;
        let mut pr_labels = pull.labels(current).ok_or("missing PR labels")?;
        if self.lander_floor.as_ref().is_some_and(|(pr, head, at)| {
            *pr == pull.number && current.head == Some(head) && at.newer(&current.evidence_after)
        }) {
            pr_labels.push("tier-3".into());
        }
        let assessment = settings.for_routing(&task.repo, files, labels, &pr_labels, class)?;
        Ok((class, assessment))
    }

    /// What these settings ask for, if that is a lower tier than the step names.
    pub fn lowered(&self, settings: &LandingSettings) -> Option<Assessment> {
        let step = self.step.as_ref()?;
        let told = step.choice.as_ref().ok()?;
        let pull = self.pull.as_ref().filter(|p| p.number == told.pr)?;
        let current = pull.current();
        if current.head != Some(&told.head) {
            return None;
        }
        let files = pull.paths(&current)?;
        let now = self.assessed(&step.task, (pull, &current), files, settings);
        let (_, now) = now.ok()?;
        (now.tier < told.assessment.tier).then_some(now)
    }

    /// Put this in place of what the step asks for, under the same ID. Only for a
    /// step that is not on record.
    pub fn recall(&mut self, now: Assessment) {
        let Some(step) = &mut self.step else {
            return;
        };
        let id = step.id();
        if let Ok(told) = &mut step.choice {
            told.assessment = now;
            step.recalled = Some(id);
            step.scope = Some(format!("tier-{}", scope(&step.task)));
        }
    }

    /// The decision that this step was to take the place of is on record after all,
    /// by an older handler. So this one follows it. False: it took no such place.
    pub fn outrun(&mut self) -> bool {
        let Some(step) = &mut self.step else {
            return false;
        };
        let Some(id) = step.recalled.take() else {
            return false;
        };
        step.supersedes = Some(id);
        step.mark = Some(crate::evt::unique());
        true
    }

    fn plan_item(
        &self,
        task: &Task,
        rules: &Rules,
        settings: &LandingSettings,
    ) -> Result<Candidate, String> {
        let (pull, current, ready) = self.claimed(task, rules)?;
        let head = current.head.ok_or("unknown PR head")?;
        let files = pull
            .paths(&current)
            .ok_or("missing complete head comparison")?;
        if current.draft().ok_or("unknown draft at current head")? {
            return Err("draft PR".into());
        }
        let (class, assessment) = self.assessed(task, (pull, &current), files, settings)?;
        let area = settings.area(&task.repo, files);
        let aside = self
            .writer_aside
            .as_ref()
            .filter(|a| a.pr == pull.number && a.head == *head)
            .map(|a| a.commit.as_str());
        let writers = self.writers.chain_with(task, head, rules, aside)?;
        Ok(Candidate {
            pr: pull.number,
            head: head.clone(),
            ready_at: ready.at,
            class,
            assessment,
            area,
            writers,
        })
    }

    /// Whether the tier on record is not the one of these settings. They can
    /// change with no event of the task.
    pub fn retiered(&self, task: &Task, rules: &Rules, settings: &LandingSettings) -> bool {
        let Some(step) = &self.step else {
            return false;
        };
        let Ok(now) = self.plan_item(task, rules, settings) else {
            return false;
        };
        match &step.choice {
            Ok(told) => told.assessment.tier != now.assessment.tier,
            Err(why) => crate::tier::unsettled(why),
        }
    }

    pub fn refresh(
        &mut self,
        task: &Task,
        trigger: u64,
        scope: Option<String>,
        rules: &Rules,
        settings: &LandingSettings,
    ) {
        // Its reviews and its landing are another's (#3110).
        if settings.followed(&task.repo) {
            return;
        }
        let Some(head) = self
            .pull
            .as_ref()
            .and_then(|p| p.current().head)
            .or_else(|| {
                let (_, head) = self.newest_ready()?;
                self.ready.get_key_value(head).map(|(h, _)| h)
            })
            .cloned()
        else {
            return;
        };
        let choice = self.plan_item(task, rules, settings);
        let pr = self.pull.as_ref().map(|p| p.number);
        if self
            .step
            .as_ref()
            .is_some_and(|s| s.head == head && s.pr == pr && s.choice == choice)
        {
            return;
        }
        self.step = Some(ReviewDecision {
            task: task.clone(),
            trigger,
            head,
            pr,
            choice,
            supersedes: self.step.as_ref().map(ReviewDecision::id),
            scope,
            mark: Some(crate::evt::unique()),
            recalled: None,
        });
    }

    pub fn close(&mut self, trigger: u64) {
        if let Some(step) = &mut self.step {
            step.supersedes = Some(step.id());
            step.recalled = None;
            step.trigger = trigger;
            step.scope = None;
            step.mark = Some(crate::evt::unique());
            step.choice = Err("task closed".into());
        }
        self.ready.clear();
        // A landing can still show that one of them merged.
        if let Some(pull) = self.pull.take() {
            self.others.insert(pull.number, pull);
        }
        self.writers = Writers::default();
    }
}

impl ReviewDecision {
    pub(crate) fn id(&self) -> String {
        if let Some(id) = &self.recalled {
            return id.clone();
        }
        let mut id = format!("inputs-{}", self.trigger);
        if let Some(scope) = &self.scope {
            id = format!("{id}-{scope}");
        }
        if let Some(mark) = &self.mark {
            id = format!("{id}-{mark}");
        }
        // Not the ID of the candidate that named no tier (#3382): a saved row
        // publishes its step again, and the same ID must have the same body.
        if let Ok(c) = &self.choice {
            id = format!("{id}-tier-{}", c.assessment.tier);
        }
        id
    }

    pub(crate) fn decision_event(&self) -> Draft {
        let mut body = json!({"trigger":self.trigger,"rule":"ready-review","state":"not-acted","to":null,"candidates":[]});
        if let Some(old) = &self.supersedes {
            body["supersedes"] = json!(old);
        }
        match &self.choice {
            Ok(c) => {
                // Applied: the forge adaptor puts the tier on the PR.
                body["action"] = json!("candidate");
                body["state"] = json!("applied");
                body["tier"] = json!(c.assessment.tier);
                body["reason"] = json!(format!(
                    "Ready at {} and verified PR, tier {}",
                    c.ready_at, c.assessment.tier
                ));
            }
            Err(reason) => {
                body["action"] = json!("park");
                body["reason"] = json!(reason);
            }
        }
        Draft::new("evt.coordinator.decision", body)
            .v(2)
            .id(self.id())
            .about(About {
                repo: Some(self.task.repo.clone()),
                issue: Some(self.task.issue),
                head: Some(self.head.clone()),
                pr: self.pr,
                ..Default::default()
            })
    }

    pub(crate) fn order(&self, rules: &Rules) -> (usize, u64, &Task) {
        (
            rules.priority(&self.task.repo),
            self.choice.as_ref().map_or(u64::MAX, |c| c.ready_at),
            &self.task,
        )
    }
}
