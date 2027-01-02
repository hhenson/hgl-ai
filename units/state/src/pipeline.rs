//! v2 gh/table.rs Row, task_prs and gh/pipeline.rs View and judge.
//! A lander status supplies the gate's own lines. Never run a gate here.
use super::*;
use crate::redact::single_line;
use serde::{Deserialize, Serialize};

// Each test run that a retry took the place of, with that retry.
pub(super) type Retries = BTreeMap<String, String>;
type ActivePr = (u64, (String, u64));
// The last retry in the chain from `id`, which stands in its place.
pub(super) fn heir<'a>(retries: &'a Retries, id: &'a str) -> &'a str {
    let mut last = id;
    // Bounded, as links that contradict each other could form a ring.
    for _ in 0..retries.len() {
        let Some(next) = retries.get(last) else { break };
        last = next;
    }
    last
}

#[derive(Clone, Default, Serialize, Deserialize)]
pub struct Table {
    #[serde(with = "saved::pairs")]
    rows: BTreeMap<(String, u64), Row>,
    // Publish gate_replaced even before a live head is known. These
    // documents cannot participate in PR selection or task attribution.
    #[serde(with = "saved::pairs")]
    replacement_only: BTreeMap<(String, u64), Row>,
    #[serde(with = "saved::pairs")]
    links: BTreeMap<(String, u64), Task>,
    #[serde(with = "saved::pairs")]
    history: BTreeMap<((String, u64), String), Task>,
    #[serde(with = "saved::pairs")]
    pending_ready: BTreeMap<(String, u64), BTreeMap<String, ReadyCandidates>>,
    #[serde(with = "saved::pairs")]
    first_link: BTreeMap<(String, u64), Task>,
    #[serde(with = "saved::pairs")]
    first_head_link: BTreeMap<((String, u64), String), Task>,
    #[serde(with = "saved::pairs")]
    review_tasks: BTreeMap<((String, u64), u64), Task>,
    #[serde(with = "saved::pairs")]
    // None: it is on the pull request, and no task is known for it.
    comment_tasks: BTreeMap<((String, u64), u64), Option<Task>>,
    // The review that the first event to name a comment's pull request gives it,
    // until that event is folded: for the edits before it.
    #[serde(with = "saved::pairs")]
    comment_reviews: BTreeMap<((String, u64), u64), u64>,
    // Findings whose parent review has not yet identified its task.
    #[serde(with = "saved::pairs")]
    pending_findings: BTreeMap<((String, u64), u64), BTreeSet<u64>>,
    // The place of the first event of each comment whose review is not known
    // then: its task is a guess until the review settles it.
    #[serde(with = "saved::pairs")]
    guessed: BTreeMap<Comment, u64>,
    // The tasks that reviews gave to comments guessed to be of another. A fold
    // again has them from the first event of the comment.
    #[serde(with = "saved::pairs")]
    foreseen: BTreeMap<Comment, Task>,
    heads: Heads,
    #[serde(with = "saved::pairs")]
    lifecycle: BTreeMap<(String, u64), Lifecycle>,
    // Active rows in opening order. Historical joins still use rows.
    #[serde(with = "saved::pairs")]
    active: BTreeMap<Task, BTreeSet<ActivePr>>,
    orphans: BTreeSet<(String, u64)>,
    // They are no replaced work, so `gate_replaced` does not list them.
    retried: Retries,
    unresolved_heads: BTreeSet<((String, u64), String)>,
    // Every PR that an event named.
    seen: BTreeSet<(String, u64)>,
    // An event took its task from a later link of its head, where the first
    // link of its PR names another. A fold before that link had it there.
    #[serde(skip)]
    pub(super) moved: bool,
}
// One PR head can have a pending Ready from each task that owned the PR
// before Forge confirmed the push. The PR key already identifies the repo.
#[derive(Clone, Default, Serialize, Deserialize)]
struct ReadyCandidates {
    by_issue: BTreeMap<u64, PendingReady>,
}
impl ReadyCandidates {
    fn record(&mut self, ready: PendingReady) {
        // A head-only Ready cannot replace this task's explicit PR link
        // or move its position past a newer park.
        let issue = ready.task.issue;
        if !ready.numbered && self.by_issue.get(&issue).is_some_and(|r| r.numbered) {
            return;
        }
        self.by_issue.insert(issue, ready);
    }
    fn confirm(mut self, named: Option<Task>, linked: Option<&Task>) -> Option<PendingReady> {
        if let Some(task) = named {
            return self.by_issue.remove(&task.issue);
        }
        // Without a Forge issue, only a numbered Ready can change the link.
        self.by_issue
            .into_values()
            .filter(|r| r.numbered || Some(&r.task) == linked)
            .max_by_key(|r| (r.numbered, r.place))
    }
}
// A PR can open and close before there is a live head to publish.
#[derive(Clone, Serialize, Deserialize)]
enum Lifecycle {
    Open(u64),
    // The old row still identifies the PR, but its head came from before
    // the reopen. Keep the opening order while awaiting Forge's head.
    Reopening(u64),
    Closed,
}
// A result of a gate's test, in the order of EVT.
#[derive(Clone, Serialize, Deserialize)]
struct GateTest {
    // As in `Row.items`. A verdict has no reason.
    item: Value,
    replaces: Value,
    not_run: bool,
    // False for a verdict, and for an item that was dropped for good.
    stands: bool,
}
impl GateTest {
    fn same_slot(&self, other: &Self) -> bool {
        ["main", "platform"]
            .iter()
            .all(|k| self.item[k] == other.item[k])
    }
    // A stop takes the slot. A verdict settles the stops of its own build.
    fn takes(&self, old: &Self) -> bool {
        self.same_slot(old) && (self.not_run || self.item["build"] == old.item["build"])
    }
}
#[derive(Clone, Default, Serialize, Deserialize)]
struct Row {
    doc: Value,
    authoritative: bool,
    items: Vec<Value>,
    // They tell which item stands once a retry takes the place of a run that
    // had displaced another.
    tests: Vec<GateTest>,
    #[serde(with = "saved::one")]
    active: Option<Value>,
    #[serde(with = "saved::one")]
    wait: Option<Value>,
    // The wait is a failed `holds` line: it goes before `items`.
    held: bool,
}
// The lander's `holds` line that fails: a label holds the landing. A missing
// line can mean "not judged", so it is no hold.
pub(super) fn landing_hold(b: &Value) -> Option<&Value> {
    rows(&b["lines"])
        .iter()
        .find(|l| l["name"] == "holds" && l["status"] == "fails")
}
fn forge_action<'a>(e: &Event<'a>) -> &'a str {
    if e.kind == "evt.forge.pr" {
        text(&e.b["kind"])
    } else {
        ""
    }
}
fn has_comparison(e: &Event) -> bool {
    matches!(
        forge_action(e),
        "pull-request-opened" | "pull-request-synchronized"
    ) && e.b["files"].is_array()
}
// The lander can report the merged head before the forge reports its push.
fn names_head(e: &Event) -> bool {
    e.kind == "evt.lander.landed"
        || matches!(
            forge_action(e),
            "pull-request-read"
                | "pull-request-synchronized"
                | "pull-request-opened"
                | "pull-request-closed"
                | "pull-request-merged"
        )
}

// Forge can send the comparison separately for an opening or a push.
// Follow the same head transitions during discovery and publication.
#[derive(Clone, Serialize, Deserialize)]
struct Head {
    sha: String,
    authoritative: bool,
    push: Option<u64>,
}
#[derive(Clone, Default, Serialize, Deserialize)]
pub struct Heads {
    replaced: BTreeMap<String, Vec<Value>>,
    #[serde(with = "saved::pairs")]
    current: BTreeMap<(String, u64), Head>,
    // Any displaced head rules out a delayed opening comparison. The
    // value records whether Forge confirmed it before a later Ready.
    #[serde(with = "saved::pairs")]
    seen: BTreeMap<((String, u64), String), bool>,
    unmerged: BTreeSet<(String, u64)>,
    merged: BTreeSet<(String, u64)>,
    pushes: BTreeSet<((String, u64), u64)>,
}
impl Heads {
    // Discovery and publication must see the same replacements in EVT
    // order. A replacement can identify its work without naming a PR.
    fn record_replacement(&mut self, e: &Event) -> Option<&[Value]> {
        if !is_result(e.kind) || !e.b["replaces"].is_string() {
            return None;
        }
        let ids = self.replaced.entry(e.repo()?.into()).or_default();
        if ids.contains(&e.b["replaces"]) {
            return None;
        }
        ids.push(e.b["replaces"].clone());
        Some(ids)
    }

    fn obsolete(&self, e: &Event, repo: &str) -> bool {
        is_result(e.kind)
            && self
                .replaced
                .get(repo)
                .is_some_and(|ids| ResultWork::read(e).replaced(ids))
    }

    fn observe(&mut self, key: &(String, u64), e: &Event) -> bool {
        let authoritative = names_head(e);
        let action = forge_action(e);
        if let Some(h) = e.head() {
            let current = self.current.get(key);
            let closed = self.unmerged.contains(key);
            // Before forge confirms a head, the first row and subsequent
            // Ready events can supply it. A pending Ready cannot displace it.
            if !authoritative
                && (closed
                    || self.merged.contains(key)
                    || current.is_some_and(|c| c.authoritative || e.kind != "evt.roles.ready"))
            {
                return true;
            }
            let head = (key.clone(), h.to_owned());
            let push = if action == "pull-request-synchronized" {
                e.b["push"].as_u64()
            } else {
                None
            };
            let current_push = current.filter(|c| c.sha == h).and_then(|c| c.push);
            // A return push can have the same SHA as an earlier push. Only
            // the current push can still receive a second delivery.
            if let Some(id) = push
                && !self.pushes.insert((key.clone(), id))
                && current_push != Some(id)
            {
                return false;
            }
            // The fold ignores Forge's late deliveries after a merge, and its
            // late pushes while closed. Neither can move the closing head.
            if e.kind == "evt.forge.pr" && self.merged.contains(key) {
                return !has_comparison(e);
            }
            if closed && action == "pull-request-synchronized" {
                // A close can also outrun the push of its own head. Keep that
                // push's id, as its comparison may come after a reopen.
                if let Some(current) = self.current.get_mut(key).filter(|c| c.sha == h) {
                    current.push = push;
                }
                // The head is known, so a late opening cannot return to it.
                self.seen.entry(head).or_default();
                return true;
            }
            if has_comparison(e)
                && let Some(current) = current
            {
                // A second delivery can bind the task and replace the comparison.
                let supplement = current.sha == h && !closed;
                // Forge also used "opened" for Ready head moves (#2791) and
                // uses it for reopens. Only a distinct push can return to an old head.
                let opening = action == "pull-request-opened"
                    && !self.seen.contains_key(&head)
                    && (!current.authoritative || closed || e.task().is_some());
                if !(supplement || push.is_some() || opening) {
                    return false;
                }
            }
            // A close alone still permits the first opening at that head.
            // Once displaced, even a close-only or provisional head is old.
            if authoritative && action != "pull-request-closed" {
                self.seen.insert(head, true);
            }
            let next = Head {
                sha: h.into(),
                authoritative,
                push: push.or(current_push),
            };
            if let Some(old) = self.current.insert(key.clone(), next)
                && old.sha != h
            {
                *self.seen.entry((key.clone(), old.sha)).or_default() |= old.authoritative;
            }
        }
        // Open and close can also arrive without a head.
        if action == "pull-request-merged" || e.kind == "evt.lander.landed" {
            self.merged.insert(key.clone());
            self.unmerged.remove(key);
        } else if action == "pull-request-closed" && !self.merged.contains(key) {
            self.unmerged.insert(key.clone());
            if let Some(current) = self.current.get_mut(key) {
                current.push = None;
            }
        } else if matches!(action, "pull-request-opened" | "pull-request-read") {
            self.unmerged.remove(key);
        }
        true
    }
}
// The task that an event names for its PR, if the event counts at its place.
struct LateLink {
    key: (String, u64),
    head: Option<((String, u64), String)>,
    // It is for the head that the PR has, so it links the PR as a whole.
    current: bool,
    task: Task,
}
impl LateLink {
    fn find(e: &Event, heads: &mut Heads) -> Option<Self> {
        heads.record_replacement(e);
        let key = e.pr()?;
        if heads.obsolete(e, &key.0) || !heads.observe(&key, e) {
            return None;
        }
        Self::read(e, key, heads)
    }
    // `heads` has observed the event.
    fn read(e: &Event, key: (String, u64), heads: &Heads) -> Option<Self> {
        let task = e.task().filter(|t| t.repo == key.0)?;
        let head = e.head();
        // Also before Forge confirms the head: a Ready that moves it has
        // done so by now, and the fold takes any other head as stale.
        let current = head
            .zip(heads.current.get(&key))
            .is_none_or(|(h, c)| c.sha == h);
        Some(Self {
            head: head.map(|h| (key.clone(), h.into())),
            key,
            current,
            task,
        })
    }
}
impl Table {
    pub fn replaced(&self, repo: &str) -> &[Value] {
        self.heads
            .replaced
            .get(repo)
            .map(Vec::as_slice)
            .unwrap_or_default()
    }
    pub(super) fn retried(&self, result: &ResultWork) -> bool {
        self.retried.contains_key(&result.id)
    }
    pub fn heads(&self) -> Heads {
        self.heads.clone()
    }
    pub fn unseen(&self, key: &(String, u64)) -> bool {
        !self.seen.contains(key)
    }
    // Events of this PR or head were folded without an owner.
    fn unowned(&self, e: &Event) -> bool {
        let Some(key) = e.pr() else { return false };
        e.task().is_some()
            && (self.orphans.contains(&key)
                || e.head()
                    .is_some_and(|h| self.unresolved_heads.contains(&(key, h.into()))))
    }
    // Whether the next event links events that were folded without an owner.
    // One whose link does not count, such as a replaced result, moves nothing.
    pub fn needs_discovery(&self, e: &Event) -> bool {
        if !self.unowned(e) {
            return false;
        }
        let mut heads = self.heads.clone();
        LateLink::find(e, &mut heads).is_some_and(|link| {
            link.head
                .is_some_and(|h| !self.first_head_link.contains_key(&h))
                || (link.current && !self.first_link.contains_key(&link.key))
        })
    }
    // A link can arrive after comments or reviews. Discover it before
    // replay, subject to the same forge head that was known at its place.
    // True: it is new to events that this table has folded already.
    pub fn discover(&mut self, e: &Event, heads: &mut Heads) -> bool {
        // An edit before this event can leave out the pull request.
        if let Some(comment) = e.comment()
            && !e.about["pr"].is_null()
        {
            let review = e.field("review").as_u64();
            if !self.comment_tasks.contains_key(&comment) {
                self.comment_tasks.insert(comment.clone(), None);
                self.comment_reviews
                    .extend(review.map(|review| (comment, review)));
            }
        }
        let unowned = self.unowned(e);
        LateLink::find(e, heads).is_some_and(|link| self.keep_link(link)) && unowned
    }
    fn keep_link(&mut self, link: LateLink) -> bool {
        let known = self.first_head_link.len() + self.first_link.len();
        if let Some(head) = link.head {
            self.first_head_link
                .entry(head)
                .or_insert_with(|| link.task.clone());
        }
        if link.current {
            self.first_link.entry(link.key).or_insert(link.task);
        }
        self.first_head_link.len() + self.first_link.len() > known
    }
    pub fn link(&self, key: &(String, u64)) -> Option<&Task> {
        self.links.get(key).or_else(|| self.first_link.get(key))
    }
    pub fn closed(&self, key: &(String, u64)) -> bool {
        matches!(self.lifecycle.get(key), Some(Lifecycle::Closed))
    }
    fn reopening(&self, key: &(String, u64)) -> bool {
        matches!(self.lifecycle.get(key), Some(Lifecycle::Reopening(_)))
    }
    pub fn open_owner(&self, key: &(String, u64)) -> Option<Task> {
        if self.closed(key) {
            return None;
        }
        self.rows
            .get(key)
            .and_then(|row| Task::read(&row.doc["task"]))
            .or_else(|| self.links.get(key).cloned())
    }
    // The comment of its first event, if its review can still give it to
    // another task. A creation says whether it is of a review. An edit does not.
    fn first_guess(&self, e: &Event) -> Option<Comment> {
        if e.kind != "evt.forge.comment" {
            return None;
        }
        let (key, id) = (e.pr()?, e.b["comment"].as_u64()?);
        let open = match e.field("review").as_u64().or(e.parent) {
            Some(review) => !self.review_tasks.contains_key(&(key.clone(), review)),
            None => e.b["kind"] != "comment-created",
        };
        let comment = (key, id);
        let first = !self.guessed.contains_key(&comment)
            && !matches!(self.comment_tasks.get(&comment), Some(Some(_)));
        (open && first).then_some(comment)
    }
    // As `first_guess`, if a picture from before the event is worth a copy: the
    // pull request has had several tasks, and no finding of the same review,
    // which has the same task, came before.
    pub fn needs_point(&self, e: &Event) -> Option<Comment> {
        let (key, id) = self.first_guess(e)?;
        let link = self.link(&key)?;
        let several = self
            .history
            .range((key.clone(), String::new())..)
            .take_while(|((pr, _), _)| *pr == key)
            .any(|(_, task)| task != link);
        let review = e.field("review").as_u64().or(e.parent);
        let another = review.is_some_and(|r| self.pending_findings.contains_key(&(key.clone(), r)));
        (several && !another).then_some((key, id))
    }
    // The comments that `e` gives to another task than their earlier events
    // have, and that task. `e` is as the fold has it, and is not folded yet.
    pub fn finds_owners(&self, e: &Event) -> BTreeMap<Comment, Task> {
        let found = || {
            let key = e.pr()?;
            let review = e.field("review").as_u64().or(e.parent)?;
            let (ids, task) = match e.kind {
                "evt.forge.review" => {
                    let ids = self.pending_findings.get(&(key.clone(), review))?;
                    (ids.clone(), self.review_owner(&key, review, e)?)
                }
                "evt.forge.comment" => {
                    let task = self.review_tasks.get(&(key.clone(), review))?;
                    (BTreeSet::from([e.b["comment"].as_u64()?]), task.clone())
                }
                _ => return None,
            };
            let comments = ids.into_iter().map(|id| (key.clone(), id));
            let moved = comments.filter(|comment| {
                let old = self.comment_tasks.get(comment).and_then(Option::as_ref);
                old.is_some_and(|old| *old != task) && !self.foreseen.contains_key(comment)
            });
            Some(moved.map(|comment| (comment, task.clone())).collect())
        };
        found().unwrap_or_default()
    }
    // The same of an event that was folded.
    pub fn found_owners(&self, e: &Event) -> BTreeMap<Comment, Task> {
        let mut found = BTreeMap::new();
        if let Some(key) = e.pr() {
            for (id, _, task) in &e.moved_comments {
                let comment = (key.clone(), *id);
                if !self.foreseen.contains_key(&comment) {
                    found.entry(comment).or_insert_with(|| task.clone());
                }
            }
        }
        found
    }
    pub fn foreseen(&self) -> &BTreeMap<Comment, Task> {
        &self.foreseen
    }
    pub fn foresee(&mut self, owners: BTreeMap<Comment, Task>) {
        self.foreseen.extend(owners);
    }
    // Where the first of `comments` has its first event. None: one is unknown.
    pub fn first_place<'a>(&self, comments: impl Iterator<Item = &'a Comment>) -> Option<u64> {
        let places: Option<Vec<_>> = comments.map(|c| self.guessed.get(c).copied()).collect();
        places?.into_iter().min()
    }
    // The task of this head, or else of the PR, at this place. Without one, that
    // of a later link of the head.
    fn head_tasks(
        &self,
        key: &(String, u64),
        head: Option<&((String, u64), String)>,
    ) -> (Option<&Task>, Option<&Task>) {
        let history = head
            .and_then(|k| self.history.get(k))
            .or_else(|| self.links.get(key));
        let later = head
            .filter(|_| history.is_none())
            .and_then(|k| self.first_head_link.get(k));
        (history, later)
    }
    fn owner(&self, key: &(String, u64), e: &Event) -> Option<Task> {
        let head = e.head().map(|h| (key.clone(), h.to_owned()));
        let (history, later) = self.head_tasks(key, head.as_ref());
        let known = history.or(later).or_else(|| self.first_link.get(key));
        e.task().or_else(|| known.cloned())
    }
    // The first event of a review decides.
    fn review_owner(&self, key: &(String, u64), review: u64, e: &Event) -> Option<Task> {
        let known = self.review_tasks.get(&(key.clone(), review));
        known.cloned().or_else(|| self.owner(key, e))
    }
    // A landing can relink even the same head. Keep the review's owner
    // and correct a comment's provisional task once its review is known.
    fn historical_task(&mut self, key: &(String, u64), e: &mut Event) -> Option<Task> {
        // Discovered links are lookahead for orphans only. They cannot
        // override a task already associated at this event's place.
        let head = e.head().map(|h| (key.clone(), h.to_owned()));
        let (history, later) = self.head_tasks(key, head.as_ref());
        let moved = later
            .zip(self.first_link.get(key))
            .is_some_and(|(a, b)| a != b);
        let history = history.or(later).cloned();
        self.moved |= moved;
        // A review joined only by PR number can still acquire an exact
        // head link later. Resolve it again even after the PR has an owner.
        if history.is_none()
            && e.task().is_none()
            && matches!(e.kind, "evt.forge.review" | "evt.forge.comment")
            && let Some(head) = head
        {
            self.unresolved_heads.insert(head);
        }
        match e.kind {
            "evt.forge.review" => {
                let id = e.field("review").as_u64()?;
                let task = self.review_owner(key, id, e)?;
                let review = (key.clone(), id);
                self.review_tasks.insert(review.clone(), task.clone());
                if let Some(ids) = self.pending_findings.remove(&review) {
                    for id in ids {
                        self.link_comment(key, id, &task, e);
                    }
                }
                Some(task)
            }
            "evt.forge.comment" => {
                let id = e.b["comment"].as_u64()?;
                let comment = (key.clone(), id);
                if e.parent.is_none() {
                    self.comment_reviews.remove(&comment);
                }
                if let Some(parent) = e.field("review").as_u64().or(e.parent) {
                    let review = (key.clone(), parent);
                    if let Some(task) = self.review_tasks.get(&review).cloned() {
                        self.link_comment(key, id, &task, e);
                        return Some(task);
                    }
                    self.pending_findings.entry(review).or_default().insert(id);
                } else if e.b["kind"] == "comment-created" {
                    // It is of no review, so no review can move it.
                    self.settle_guess(&comment, e);
                }
                if let Some(Some(task)) = self.comment_tasks.get(&comment) {
                    return Some(task.clone());
                }
                let foreseen = self.foreseen.get(&comment).cloned();
                let task = foreseen.or_else(|| self.owner(key, e));
                // With no task there is nothing that a review could move.
                if task.is_some()
                    && let Some(comment) = self.first_guess(e)
                {
                    self.guessed.insert(comment, e.msg.place.seq);
                }
                self.comment_tasks.insert(comment, task.clone());
                task
            }
            _ => history,
        }
    }
    pub fn has_comment(&self, key: &(String, u64), id: u64) -> bool {
        self.comment_tasks.contains_key(&(key.clone(), id))
    }
    pub fn comment_review(&self, key: &(String, u64), id: u64) -> Option<u64> {
        self.comment_reviews.get(&(key.clone(), id)).copied()
    }
    fn settle_guess(&mut self, comment: &Comment, e: &mut Event) {
        if self.guessed.remove(comment).is_some() {
            e.settled_comments.push(comment.clone());
        }
    }
    fn link_comment(&mut self, key: &(String, u64), id: u64, task: &Task, e: &mut Event) {
        self.settle_guess(&(key.clone(), id), e);
        if let Some(old) = self
            .comment_tasks
            .insert((key.clone(), id), Some(task.clone()))
            .flatten()
            && old != *task
        {
            e.moved_comments.push((id, old, task.clone()));
        }
    }
    fn active_row(&self, key: &(String, u64)) -> Option<(Task, u64)> {
        let (Lifecycle::Open(place) | Lifecycle::Reopening(place)) = self.lifecycle.get(key)?
        else {
            return None;
        };
        Some((Task::read(&self.rows.get(key)?.doc["task"])?, *place))
    }
    fn candidates(&self, task: &Task) -> impl Iterator<Item = &(String, u64)> {
        self.active
            .get(task)
            .into_iter()
            .flat_map(|rows| rows.iter().rev().map(|(_, key)| key))
    }
    pub fn task_pr(&self, t: &Task) -> Option<&Value> {
        self.rows
            .get(self.candidates(t).next()?)
            .map(|row| &row.doc)
    }
    pub fn gate_waits(&self, repo: &str, pr: u64) -> impl Iterator<Item = &Value> {
        self.rows
            .get(&(repo.to_owned(), pr))
            .into_iter()
            .flat_map(|row| {
                row.items
                    .iter()
                    .filter(|item| Some(&item["main"]) == row.active.as_ref())
            })
    }
    pub fn confirms_head(&self, t: &Task, pr: &Value, head: &str) -> bool {
        pr["head"] == head
            && pr["number"].as_u64().is_some_and(|n| {
                matches!(
                    self.lifecycle.get(&(t.repo.clone(), n)),
                    Some(Lifecycle::Open(_))
                )
            })
    }
    // A PR may acquire its first head on the close itself. Such a PR
    // belongs to its linked task even though it was never selectable.
    pub fn closed_for(&self, t: &Task, e: &Event) -> bool {
        let Some(key) = e.pr() else { return false };
        self.closed(&key) && self.link(&key) == Some(t)
    }
    // Before first selection, a headless result can wait for its own PR.
    // Once selected, only that PR may supply a task's work waits.
    pub fn accepts_pr(&self, t: &Task, number: u64, selected: Option<&Value>) -> bool {
        if let Some(pr) = selected {
            return pr["number"] == number;
        }
        let key = (t.repo.clone(), number);
        !self.closed(&key) && self.open_owner(&key).is_none_or(|owner| &owner == t)
    }
    // Historical reviews still belong to the task. Only the current PR
    // and head can change its review and landing state.
    pub fn current(&self, t: &Task, e: &Event) -> bool {
        if e.kind == "evt.lander.landed" {
            return e.task().as_ref() == Some(t);
        }
        let Some(key) = e.pr() else { return true };
        let selected = self.task_pr(t);
        key.0 == t.repo
            && self.accepts_pr(t, key.1, selected)
            && match selected {
                Some(pr) => e.head().is_none_or(|h| self.confirms_head(t, pr, h)),
                None => !self.rows.contains_key(&key) && !self.reopening(&key),
            }
    }
    // A head-only Ready can wait for the selected PR or a single linked
    // PR closed at this head. It cannot establish a new task link.
    fn ready_target(&self, t: &Task, head: &str) -> Option<(String, u64)> {
        if let Some(pr) = self.task_pr(t) {
            return Some((t.repo.clone(), pr["number"].as_u64()?));
        }
        let mut candidates = self.rows.iter().filter(|(key, row)| {
            self.closed(key) && row.doc["head"] == head && self.link(key) == Some(t)
        });
        let (key, _) = candidates.next()?;
        candidates.next().is_none().then(|| key.clone())
    }
    // Ready can outrun a push or the confirmation of a reopen. Never
    // carry an old head's Ready across a later return push.
    fn defer_ready(&mut self, e: &Event) {
        let (Some(h), Some(task)) = (e.head(), e.task()) else {
            return;
        };
        let pr = e.pr();
        let Some(key) = pr.or_else(|| self.ready_target(&task, h)) else {
            return;
        };
        if self.heads.merged.contains(&key) {
            return;
        }
        if self.heads.current.get(&key).is_some_and(|c| c.sha == h) {
            // Ready on the current open head takes effect immediately.
            if !self.closed(&key) && !self.reopening(&key) {
                return;
            }
        } else if self.heads.seen.get(&(key.clone(), h.into())) == Some(&true) {
            // A provisional move may have preceded the first real push.
            // Only a previously confirmed head makes this a stale Ready.
            return;
        }
        self.pending_ready
            .entry(key)
            .or_default()
            .entry(h.into())
            .or_default()
            .record(PendingReady::from_event(task, e));
    }
    pub fn fold(&mut self, e: &mut Event, out: &mut BTreeMap<String, Value>) -> Option<Task> {
        let b = e.b;
        let repo = e.repo()?;
        if !hgl_ai_kit::hub::is_repo(repo) {
            return None;
        }
        let pr = e.pr();
        if let Some(key) = &pr
            && self.unseen(key)
        {
            self.seen.insert(key.clone());
        }
        if pr.is_none() && e.kind == "evt.roles.ready" {
            self.defer_ready(e);
            return None;
        }
        if let Some(replaced) = self.heads.record_replacement(e) {
            for ((r, _), row) in self.rows.iter_mut().chain(&mut self.replacement_only) {
                if r == repo {
                    let live =
                        |i: &Value| !replaced.contains(&i["id"]) && !replaced.contains(&i["build"]);
                    row.keep(live);
                    row.publish(e, replaced, out);
                }
            }
        }
        if e.unit == "tester"
            && is_result(e.kind)
            && let Some(old) = e.b["retry_of"].as_str()
        {
            let work = ResultWork::read(e);
            self.retried.insert(old.into(), work.id.clone());
            // This one can be out of force itself, and is then not folded
            // below. The attempt that it names is out of force all the same.
            if self.retried.contains_key(&work.id) || self.heads.obsolete(e, repo) {
                let replaced = self.heads.replaced.get(repo);
                let replaced = replaced.map(Vec::as_slice).unwrap_or_default();
                for ((r, _), row) in &mut self.rows {
                    if r == repo && row.retire(old, &self.retried) {
                        row.publish(e, replaced, out);
                    }
                }
            }
        }
        if self.heads.obsolete(e, repo) {
            // Keep the replacement list visible even on first sight of
            // the PR. A replaced result cannot establish a task link or
            // constrain the first live head.
            if let (Some(key), Some(head)) = (pr, e.head())
                && !self.closed(&key)
                && !self.rows.contains_key(&key)
                && !self.replacement_only.contains_key(&key)
            {
                let mut row = Row {
                    doc: json!({"repo":repo,"number":key.1,"head":head}),
                    ..Default::default()
                };
                row.publish(e, self.replaced(repo), out);
                self.replacement_only.insert(key, row);
            }
            return None;
        }
        let key = pr?;
        let merged = self.heads.merged.contains(&key);
        if !self.heads.observe(&key, e) {
            return None;
        }
        // A replay has found it already.
        if let Some(link) = LateLink::read(e, key.clone(), &self.heads) {
            self.keep_link(link);
        }
        let historical = if e.kind == "evt.lander.landed" {
            // Picture folds the named task. Reconcile the displaced
            // task's current PR from the actual row, even without discovery.
            self.rows
                .get(&key)
                .and_then(|row| Task::read(&row.doc["task"]))
        } else if e.kind == "evt.forge.pr" && names_head(e) {
            // A push back to a previous commit still follows the
            // current PR owner, regardless of the old head's history.
            None
        } else {
            self.historical_task(&key, e)
        };
        let repo = key.0.as_str();
        let pr = key.1;
        let action = forge_action(e);
        // An open snapshot can confirm a same-head reopen after a file
        // comparison. Neither it nor a late close can undo a merge.
        let was_closed = self.closed(&key);
        let reopening = self.reopening(&key);
        let opens = !merged
            && (action == "pull-request-opened" || (was_closed && action == "pull-request-read"));
        let closes = (!merged && matches!(action, "pull-request-closed" | "pull-request-merged"))
            || e.kind == "evt.lander.landed";
        let authoritative = names_head(e);
        let stale = self.rows.get(&key).is_some_and(|row| {
            e.head().is_some_and(|h| row.doc["head"] != h)
                && !(authoritative || (!row.authoritative && e.kind == "evt.roles.ready"))
        });
        if (was_closed && !opens && !closes) || stale || (reopening && e.kind == "evt.roles.ready")
        {
            if e.kind == "evt.roles.ready" {
                self.defer_ready(e);
            }
            if self.link(&key).is_none() {
                self.orphans.insert(key.clone());
            }
            return historical.or_else(|| self.link(&key).cloned());
        }
        let previous = self.active_row(&key);
        if closes {
            self.lifecycle.insert(key.clone(), Lifecycle::Closed);
            self.pending_ready.remove(&key);
        } else if opens && was_closed {
            let state = if e.head().is_some() {
                Lifecycle::Open(e.msg.place.seq)
            } else {
                Lifecycle::Reopening(e.msg.place.seq)
            };
            self.lifecycle.insert(key.clone(), state);
        } else if let Some(Lifecycle::Reopening(place)) = self.lifecycle.get(&key) {
            if authoritative && e.head().is_some() {
                self.lifecycle.insert(key.clone(), Lifecycle::Open(*place));
            }
        } else if opens || action == "pull-request-read" || e.head().is_some() {
            // A read or push can supply the first head long after opening.
            self.lifecycle
                .entry(key.clone())
                .or_insert(Lifecycle::Open(e.msg.place.seq));
        }
        if !closes
            && let Some(h) = e.head()
            && let Some(heads) = self.pending_ready.get_mut(&key)
        {
            if authoritative {
                // A read can lag a provisional head. Retire a displaced
                // head's pending Ready events only if Forge had confirmed it.
                let candidates = heads.remove(h);
                if let Some(old) = self.rows.get(&key)
                    && old.authoritative
                {
                    heads.remove(text(&old.doc["head"]));
                }
                e.confirmed_ready =
                    candidates.and_then(|pending| pending.confirm(e.task(), self.link(&key)));
            } else if e.kind == "evt.roles.ready"
                && let Some(task) = e.task()
                && let Some(pending) = heads.get_mut(h)
            {
                // Only this task's Ready took effect on the provisional head.
                pending.by_issue.remove(&task.issue);
                if pending.by_issue.is_empty() {
                    heads.remove(h);
                }
            }
        }
        let head = e.head();
        if let Some(t) = e
            .task()
            .or_else(|| {
                e.confirmed_ready
                    .as_ref()
                    .filter(|ready| ready.numbered)
                    .map(|ready| ready.task.clone())
            })
            .filter(|t| t.repo == repo)
        {
            self.links.insert(key.clone(), t);
        }
        // A push carries the existing task onto the new head even when
        // the push itself does not name an issue.
        if let (Some(h), Some(t)) = (head, self.links.get(&key)) {
            self.history.insert((key.clone(), h.into()), t.clone());
        }
        let task = self.link(&key).cloned();
        let replaced = self
            .heads
            .replaced
            .get(repo)
            .map(Vec::as_slice)
            .unwrap_or_default();
        if task.is_none() {
            self.orphans.insert(key.clone());
        }
        if let Some(head) = head {
            self.replacement_only.remove(&key);
            let row = self.rows.entry(key.clone()).or_default();
            if row.doc["head"] != head || (opens && was_closed) {
                *row = Row {
                    doc: json!({"repo":repo,"number":pr,"head":head}),
                    ..Default::default()
                };
            }
            row.authoritative |= authoritative;
        }
        let row = if let Some(row) = self.rows.get_mut(&key) {
            if let Some(t) = &task {
                row.doc["task"] = t.value();
            }
            row
        } else if (opens || closes)
            && let Some(row) = self.replacement_only.get_mut(&key)
        {
            // Headless lifecycle events still update the visible closed flag.
            row
        } else {
            return historical.or(task);
        };
        if opens {
            remove(&mut row.doc, &["closed", "landed"]);
        }
        if closes {
            row.doc["closed"] = json!(true);
            row.keep(|_| false);
            row.wait = None;
        }
        match e.kind {
            "evt.forge.pr" if head.is_some() && has_comparison(e) => {
                extend(&mut row.doc, pick(b, &["files", "whole"]));
            }
            "evt.forge.pr" if b["kind"] == "pull-request-read" => {
                extend(
                    &mut row.doc,
                    pick(b, &["draft", "bot", "unresolved", "checks"]),
                );
                remove(&mut row.doc, &["detail"]);
                if b.get("counts").is_some() {
                    row.doc["detail"] = pick(b, &["counts"]);
                }
                row.doc["updated"] = json!(e.stamp);
            }
            "evt.lander.landed" => {
                row.keep(|_| false);
                row.wait = None;
                row.doc["landed"] = json!({"merge":b["merge"]["merge_commit"],"main":b["merge"]["resulting_main"],"at":e.at});
            }
            "evt.lander.status" | "evt.lander.refused" => row.judge(e),
            "evt.builder.not_run"
            | "evt.tester.not_run"
            | "evt.builder.built"
            | "evt.tester.verdict"
                if head.is_some() && !self.retried.contains_key(&ResultWork::read(e).id) =>
            {
                row.result(e);
                if e.unit == "tester"
                    && let Some(old) = b["retry_of"].as_str()
                {
                    row.items.retain(|i| i["id"] != old);
                }
            }
            _ => {}
        }
        row.publish(e, replaced, out);
        let current = self.active_row(&key);
        if previous != current {
            if let Some((owner, place)) = previous
                && let Some(rows) = self.active.get_mut(&owner)
            {
                rows.remove(&(place, key.clone()));
                if rows.is_empty() {
                    self.active.remove(&owner);
                }
            }
            if let Some((owner, place)) = current {
                self.active.entry(owner).or_default().insert((place, key));
            }
        }
        historical.or(task)
    }
}
pub(super) fn is_result(kind: &str) -> bool {
    matches!(
        kind,
        "evt.builder.built" | "evt.builder.not_run" | "evt.tester.verdict" | "evt.tester.not_run"
    )
}

// Restatements identify the original work. A test also depends on
// the build that supplied its artifacts, even without a known base.
#[derive(Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub(super) struct ResultWork {
    pub id: String,
    build: Option<String>,
}
impl ResultWork {
    pub fn read(e: &Event) -> Self {
        Self {
            id: text(e.b["reused"].get("from").unwrap_or(&e.b["id"])).into(),
            build: e.b["build"]
                .as_str()
                .filter(|_| e.unit == "tester")
                .map(str::to_owned),
        }
    }
    pub fn uses(&self, id: &str) -> bool {
        self.id == id || self.build.as_deref() == Some(id)
    }
    pub fn replaced(&self, ids: &[Value]) -> bool {
        ids.iter().any(|id| self.uses(text(id)))
    }
}

// Only these results have enough information for the PR gate to
// reconcile different work IDs for the same platform and base.
pub(super) fn gate_result(e: &Event) -> bool {
    let b = e.b;
    b["purpose"] == "gate"
        && (e.unit != "tester" || b["kind"] == "release")
        && b["base_sha"].is_string()
        && matches!(text(&b["arch"]), "aarch64" | "arm64" | "x86_64")
        && matches!(text(&b["platform"]), "linux" | "macos" | "windows")
        && e.head().is_some()
        && e.pr().is_some()
}
impl Row {
    fn judge(&mut self, e: &Event) {
        let b = e.b;
        if b["main"].is_string() {
            self.doc["gate_main"] = b["main"].clone();
            self.keep(|v| v["main"] == b["main"]);
            self.active = Some(b["main"].clone());
        }
        if matches!(text(&b["outcome"]), "ready" | "fails")
            || (e.kind == "evt.lander.refused" && b["failure"] != "build_not_run")
        {
            self.keep(|_| false);
        }
        self.wait = None;
        let hold = landing_hold(b);
        self.held = hold.is_some();
        if b["outcome"] == "ready" {
            return;
        }
        let line = hold.or_else(|| rows(&b["lines"]).iter().find(|x| x["status"] != "holds"));
        let on = match line.map(|l| text(&l["name"])) {
            Some("receipt") => "review",
            Some("sign-off") => "signoff",
            Some("gate") => "gate",
            Some("holds") => "hold",
            _ => "landing",
        };
        let reason = line
            .and_then(|v| v["record"].as_str())
            .or(b["summary"].as_str())
            .unwrap_or(text(&b["line"]));
        let mut wait = json!({"on":on,"since":e.stamp});
        if !reason.is_empty() {
            wait["detail"] = json!(single_line(reason, 200));
        }
        if let Some(q) = b.get("queue") {
            wait["queue"] = q.clone();
        }
        self.wait = Some(wait);
    }
    // Drop each item that is not live. Its run still displaced what it did.
    fn keep(&mut self, live: impl Fn(&Value) -> bool) {
        self.items.retain(|i| live(i));
        for test in &mut self.tests {
            test.stands &= live(&test.item);
        }
    }
    // A retry took the place of the run `old`. False: nothing changed.
    fn retire(&mut self, old: &str, retries: &Retries) -> bool {
        let Some(gone) = self.tests.iter().find(|t| t.item["id"] == old) else {
            return false;
        };
        // What a run displaced stays displaced once the run is retried, but
        // not what came after the last retry of its chain, or after the fresh
        // run for that one: then the retried run was only delivered late.
        let displaces = |by: &GateTest, n: usize| {
            let id = text(&by.item["id"]);
            if !retries.contains_key(id) {
                return true;
            }
            let last = heir(retries, id);
            let place = |t: &GateTest| t.item["id"] == last || t.replaces == last;
            self.tests.iter().position(place).is_none_or(|at| at > n)
        };
        let back = self.tests.iter().enumerate().find(|(n, t)| {
            t.stands
                && t.same_slot(gone)
                && !retries.contains_key(text(&t.item["id"]))
                && !self.tests[n + 1..]
                    .iter()
                    .any(|by| by.takes(t) && displaces(by, *n))
        });
        let back = back.map(|(_, t)| t.item.clone());
        let slot = self.items.iter().position(|i| {
            ["work", "main", "platform"]
                .iter()
                .all(|k| i[k] == gone.item[k])
        });
        match (slot, back) {
            (Some(n), Some(item)) if self.items[n] == item => return false,
            (Some(n), Some(item)) => self.items[n] = item,
            (Some(n), None) => {
                self.items.remove(n);
            }
            (None, Some(item)) => self.items.push(item),
            (None, None) => return false,
        }
        true
    }
    fn result(&mut self, e: &Event) {
        let b = e.b;
        let test = e.unit == "tester";
        if !gate_result(e) {
            return;
        }
        // The lander ends automatic work for the displaced head. Its test
        // can report that stop after the PR returns to the same head and main.
        if e.kind == "evt.tester.not_run"
            && b["not_run_cause"] == "ended"
            && text(&b["reason"])
                .strip_prefix("ended: replaced by ")
                .is_some_and(hgl_ai_kit::hub::is_head)
        {
            return;
        }
        let id = ResultWork::read(e).id;
        let main = &b["base_sha"];
        let platform = format!(
            "{}-{}",
            text(&b["platform"]),
            match text(&b["arch"]) {
                "aarch64" => "arm64",
                s => s,
            }
        );
        let work = if test { "test" } else { "build" };
        let same = |i: &Value| i["work"] == work && i["main"] == *main && i["platform"] == platform;
        let settled = |i: &Value| same(i) && (!test || i["build"] == b["build"]);
        if !e.kind.ends_with("not_run") {
            if test {
                self.tests.push(GateTest {
                    item: json!({"id":id,"work":work,"main":main,"platform":platform,"build":b["build"]}),
                    replaces: b["replaces"].clone(),
                    not_run: false,
                    stands: false,
                });
            }
            self.items.retain(|i| !settled(i));
            return;
        }
        let since = self
            .items
            .iter()
            .find(|v| v["main"] == *main)
            .map(|v| text(&v["since"]))
            .unwrap_or(&e.stamp);
        let opened = self
            .items
            .iter()
            .find(|item| same(item))
            .map_or(e.at.as_str(), |item| text(&item["opened"]));
        let mut item = json!({"id":id,"work":work,"main":main,"platform":platform,"reason":b["reason"],"since":since,"opened":opened});
        if test {
            item["build"] = b["build"].clone();
        }
        if let Some(cause) = b.get("not_run_cause") {
            item["cause"] = cause.clone();
        }
        if test {
            self.tests.push(GateTest {
                item: item.clone(),
                replaces: b["replaces"].clone(),
                not_run: true,
                stands: true,
            });
        }
        if let Some(old) = self.items.iter_mut().find(|i| same(i)) {
            *old = item;
        } else {
            self.items.push(item);
        }
    }
    fn publish(&mut self, e: &Event, replaced: &[Value], out: &mut BTreeMap<String, Value>) {
        let d = &mut self.doc;
        if d["gate_main"].is_null()
            && !self
                .items
                .iter()
                .any(|i| Some(&i["main"]) == self.active.as_ref())
        {
            self.active = self.items.first().map(|i| i["main"].clone());
        }
        let (current, mut held): (Vec<_>, Vec<_>) = self
            .items
            .iter()
            .cloned()
            .partition(|i| Some(&i["main"]) == self.active.as_ref());
        for item in &mut held {
            remove(item, &["opened"]);
        }
        list(d, "gate_held", held);
        list(d, "gate_replaced", replaced.to_vec());
        remove(d, &["waits"]);
        if let Some(wait) = self.wait.as_ref().filter(|_| self.held) {
            d["waits"] = wait.clone();
        } else if let Some(first) = current.first() {
            let platforms: Vec<_> = current
                .iter()
                .map(|i| pick(i, &["work", "platform", "id", "reason", "cause", "build"]))
                .collect();
            d["waits"] = json!({"on":"gate","since":first["since"],"result":"not-run","main":first["main"],"platforms":platforms});
        } else if let Some(wait) = &self.wait {
            d["waits"] = wait.clone();
        }
        d["folded"] = e.folded.clone();
        out.insert(
            format!("doc.state.pr.{}.{}", token(text(&d["repo"])), d["number"]),
            d.clone(),
        );
    }
}

#[test]
fn regression_unrelated_task_visits_no_pr_rows() {
    let mut table = Table::default();
    let task = |issue| Task {
        repo: "demo".into(),
        issue,
    };
    let fold = |table: &mut Table, seq, pr, issue, kind: &str| {
        let mut v: Value = serde_json::from_str(include_str!(
            "../../../contracts/forge/evt.forge.pr.v1.examples/ok/read.json"
        ))
        .unwrap();
        v["env"]["about"]["repo"] = json!("demo");
        v["env"]["about"]["pr"] = json!(pr);
        v["env"]["about"]["issue"] = json!(issue);
        v["body"]["kind"] = json!(kind);
        let msg =
            Message::decode(&serde_json::to_vec(&v).unwrap(), Place::new(EVENTS, seq)).unwrap();
        table.fold(&mut Event::new(&msg, String::new()), &mut BTreeMap::new());
    };
    fold(&mut table, 1, 10, 1, "pull-request-read");
    fold(&mut table, 2, 11, 1, "pull-request-read");
    assert_eq!(table.task_pr(&task(1)).unwrap()["number"], 11);
    fold(&mut table, 3, 11, 1, "pull-request-closed");
    assert_eq!(table.task_pr(&task(1)).unwrap()["number"], 10);
    assert_eq!(table.rows.len(), 2);
    assert_eq!(table.candidates(&task(2)).count(), 0);
    fold(&mut table, 4, 11, 1, "pull-request-opened");
    assert_eq!(table.task_pr(&task(1)).unwrap()["number"], 11);
    fold(&mut table, 5, 11, 2, "pull-request-read");
    assert_eq!(table.task_pr(&task(1)).unwrap()["number"], 10);
    assert_eq!(table.task_pr(&task(2)).unwrap()["number"], 11);
}
