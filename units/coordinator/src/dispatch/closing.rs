//! The end of a task. One landing or one confirmed closure ends it. The
//! end and its recipients are saved with the pool, so the place in N and
//! every limit are free before any note is sent. Delivery then resumes from
//! that record. The bridge clears each worker, and roles owns its last turn.
use super::*;
use crate::{
    events::{AskedBy, Landing},
    review::IssueState,
};
use futures::future::BoxFuture;
use hgl_ai_kit::{About, Draft, EventStep, Place, Seat, Time, hub::EVENTS};
use serde_json::json;
use sha2::{Digest, Sha256};

const SEATS: &str = "doc.bridge.seat.";

#[derive(Default, Serialize, Deserialize)]
pub(super) struct Closing {
    // Where this lifetime began, after an earlier one ended.
    pub(super) started: u64,
    // The EVT that this place is of.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    started_in: Option<Origin>,
    // Pull requests of earlier lifetimes. One that is opened again after the
    // issue was leaves this set.
    pub(super) retired: BTreeSet<u64>,
    // Those of them that merged or landed, which is final.
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    merged: BTreeSet<u64>,
    // This lifetime's events through here are folded, while those that came
    // before it began here are still being read again.
    #[serde(default)]
    pub(super) replay: Option<u64>,
    // The EVT that this place is of.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    replay_in: Option<Origin>,
    // The event whose delivery finished that.
    #[serde(default)]
    pub(super) replayed: u64,
    // The newest end's place, and the PRs that were over by it. Another PR
    // that is retired can still be open.
    #[serde(default)]
    gone: (u64, BTreeSet<u64>),
    // The EVT that this place is of.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    gone_in: Option<Origin>,
    end: Option<End>,
}

#[derive(Serialize, Deserialize)]
struct End {
    // The place of the landing or closure itself.
    trigger: u64,
    // The EVT that this place is of.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    trigger_in: Option<Origin>,
    // What tells its ID from that of any other end, also at the same place.
    // One that an earlier version saved keeps the ID that it had.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    mark: Option<String>,
    // The event that let it end the task, if that came later.
    #[serde(default)]
    by: u64,
    landing: Option<Landing>,
    // The end without a landing that this one corrects.
    supersedes: Option<String>,
    // The decision is on record.
    decided: bool,
    recipients: Vec<Recipient>,
    // Binds asked before the end, with no known outcome.
    binds: Vec<Asked>,
    // A send-back or a repeated review request whose note may be out with no
    // decision that names it.
    told: Option<routing::Order>,
    // The same of a contract read.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    read: Option<Box<routing::Order>>,
    // The operator ended it by `step TASK closed`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    word: Option<Box<Word>>,
}

/// The operator's word that ends a task, and the merged PRs that the lander
/// had no record of then.
#[derive(Serialize, Deserialize)]
struct Word {
    by: AskedBy,
    merged: Vec<u64>,
}

impl Word {
    fn pulls(&self) -> String {
        let all: Vec<_> = self.merged.iter().map(|n| format!("#{n}")).collect();
        all.join(", ")
    }

    fn set_aside(&self) -> Vec<String> {
        if self.merged.is_empty() {
            return Vec::new();
        }
        vec![format!(
            "the lander has no record of the merge of {}",
            self.pulls()
        )]
    }
}

#[derive(Serialize, Deserialize)]
struct Recipient {
    seat: Seat,
    sent: bool,
}

#[derive(Serialize, Deserialize)]
struct Asked {
    id: String,
    trigger: u64,
    worker: Worker,
    binding: Binding,
    // What records the bind, should it have been written.
    about: About,
    body: Value,
}

impl Asked {
    fn new((b, decision): (Bind<'_>, Draft)) -> Self {
        Self {
            id: b.id,
            trigger: b.trigger,
            worker: b.worker.clone(),
            binding: b.binding.clone(),
            about: decision.about.unwrap_or_default(),
            body: decision.body,
        }
    }
    fn decision(&self) -> Draft {
        Draft::new("evt.coordinator.decision", self.body.clone())
            .v(2)
            .id(&self.id)
            .about(self.about.clone())
    }
    fn bind(&self) -> Bind<'_> {
        Bind {
            id: self.id.clone(),
            trigger: self.trigger,
            trigger_in: None,
            worker: &self.worker,
            binding: &self.binding,
            life: None,
            over: false,
        }
    }
}

fn digest(s: &str) -> String {
    format!("{:x}", Sha256::digest(s))[..16].to_owned()
}

impl End {
    fn at(&self) -> At {
        At {
            seq: self.trigger,
            origin: self.trigger_in,
        }
    }

    fn id(&self, task: &Task) -> String {
        let scope = crate::review::scope(task);
        match self.word() {
            Some(word) => format!("end-{}-{scope}", word.by.key()),
            None => match &self.mark {
                Some(mark) => format!("end-{}-{mark}-{scope}", self.trigger),
                None => format!("end-{}-{scope}", self.trigger),
            },
        }
    }

    /// The operator's word, until the lander's record corrects the end.
    fn word(&self) -> Option<&Word> {
        self.word.as_deref().filter(|_| self.landing.is_none())
    }

    fn add(&mut self, seat: Seat) {
        if !self.recipients.iter().any(|r| r.seat == seat) {
            self.recipients.push(Recipient { seat, sent: false });
        }
    }

    fn about(&self, task: &Task) -> About {
        let landing = self.landing.as_ref();
        About {
            repo: Some(task.repo.clone()),
            issue: Some(task.issue),
            pr: landing.and_then(|l| l.pr),
            head: landing.map(|l| l.head.clone()),
            ..About::default()
        }
    }

    fn action(&self) -> &'static str {
        if self.landing.is_some() {
            "landed"
        } else {
            "closed"
        }
    }

    // As v2's landed_body, less its pointer to the state keys.
    fn text(&self, task: &Task) -> String {
        let Task { repo, issue } = task;
        match &self.landing {
            Some(l) => {
                let pr = l.pr.map_or(format!("{repo}#{issue}"), |n| format!("#{n}"));
                format!(
                    "Landed on {repo} main: {pr} at {}. Closes #{issue}.",
                    &l.base[..8]
                )
            }
            None => match self.word() {
                Some(word) if word.merged.is_empty() => format!(
                    "Closed {repo}#{issue} with no landing, by the operator's word: {}",
                    word.by.reason
                ),
                Some(word) => format!(
                    "Closed {repo}#{issue} by the operator's word. {} was merged, and the lander \
                     has no record of a landing: {}",
                    word.pulls(),
                    word.by.reason
                ),
                None => format!("Closed {repo}#{issue}: the issue was closed with no landing."),
            },
        }
    }

    fn decision(&self, task: &Task) -> Draft {
        let mut body = json!({"trigger":self.trigger,"rule":"task-end","action":self.action(),
            "state":"applied","to":null,"candidates":[],"reason":self.text(task)});
        if let Some(old) = &self.supersedes {
            body["supersedes"] = json!(old);
        }
        if let Some(word) = self.word() {
            // It answers no event.
            body["trigger"] = json!(0);
            word.by.mark(&mut body);
        } else if self.trigger != 0
            && let Some(created) = self.trigger_in.and_then(Origin::created)
        {
            body["trigger_evt_created"] = json!(created);
        }
        Draft::new("evt.coordinator.decision", body)
            .v(2)
            .id(self.id(task))
            .about(self.about(task))
    }

    fn note(&self, task: &Task, seat: &Seat) -> Result<Draft> {
        let mut body = json!({"text":format!("[coord] {}\n", self.text(task))});
        if let Some(l) = &self.landing {
            body["base"] = json!(l.base);
        }
        let key = seat.key().map_err(anyhow::Error::msg)?;
        Ok(Draft::new(format!("note.{}", self.action()), body)
            .id(format!("{}-{}", self.id(task), digest(&key)))
            .about(About {
                step: Some(self.id(task)),
                ..self.about(task)
            }))
    }
}

/// Whether the document shows this worker or topic of the task in force. One
/// whose key or task is not its seat's shows nothing.
fn in_force(key: &str, doc: &Value, task: &Task) -> Option<Seat> {
    let seat = Seat::from_key(key.strip_prefix(SEATS)?).ok()?;
    if !owns(&seat, task) || !names(doc, task) || doc["cleared"] == true {
        return None;
    }
    // Parts that cannot be read leave the key, and stop no other task's end.
    if Seat::deserialize(&doc["seat"]).is_ok_and(|parts| parts != seat) {
        return None;
    }
    let bound = match &doc["bindings"] {
        Value::Array(all) => all.iter().any(|entry| entry["void"] != true),
        // In doubt, its worker is told.
        other => !other.is_null(),
    };
    (bound || matches!(seat, Seat::Topic { .. })).then_some(seat)
}

/// The worker's own document. One that names another task or other parts
/// proves nothing of it.
pub(super) async fn worker_doc(hub: &dyn Hub, w: &Worker) -> Result<Option<Value>> {
    let doc = hub.doc_get(&doc_key(&w.seat())?).await?.map(|d| d.value);
    Ok(doc.filter(|doc| is_of(doc, w)))
}

pub(super) fn is_of(doc: &Value, w: &Worker) -> bool {
    Worker::deserialize(&doc["seat"]).is_ok_and(|seat| seat == *w) && names(doc, &w.task)
}

fn names(doc: &Value, task: &Task) -> bool {
    json!({"repo":doc["repo"],"issue":doc["issue"]}) == json!(task)
}

pub(super) fn doc_key(seat: &Seat) -> Result<String> {
    let key = seat.key().map_err(anyhow::Error::msg)?;
    Ok(format!("{SEATS}{key}"))
}

fn owns(seat: &Seat, task: &Task) -> bool {
    matches!(seat, Seat::Worker { repo, issue, .. } | Seat::Topic { repo, issue, .. }
        if *repo == task.repo && *issue == task.issue)
}

/// A bridge can keep the exact note it took, even after NOTES expires it.
async fn kept_close(hub: &dyn Hub, seat: &Seat, draft: &Draft) -> Result<bool> {
    let Some(doc) = hub.doc_get(&doc_key(seat)?).await? else {
        return Ok(false);
    };
    let kept = &doc.value;
    let active = &kept["turn"];
    let waiting = &kept["closing"];
    let notes = [
        (&active["ends_task"], &active["closing_note"]),
        (&waiting["seq"], &waiting["message"]),
    ];
    for (seq, message) in notes {
        let Some(seq) = seq.as_u64().filter(|&n| n > 0) else {
            continue;
        };
        let Ok(note) = Message::decode(
            &serde_json::to_vec(message)?,
            Place::new(hgl_ai_kit::hub::NOTES, seq),
        ) else {
            continue;
        };
        if routing::matches_draft(hub, &note, draft, Some(seat)) {
            return Ok(true);
        }
    }
    Ok(false)
}

impl Closing {
    /// Where this lifetime began, after an earlier one ended.
    pub(super) fn began(&self) -> At {
        At {
            seq: self.started,
            origin: self.started_in,
        }
    }

    /// Find the EVT of each place that an earlier version saved without it. The
    /// issue's state has to be dated first.
    pub(super) async fn date(
        &mut self,
        hub: &dyn Hub,
        task: &Task,
        issue: &IssueState,
    ) -> Result<()> {
        if self.started > 0 && self.started_in.is_none() {
            let opened = issue.opened();
            self.started_in = if opened.seq == self.started {
                opened.origin
            } else {
                Some(crate::review::opened_at(hub, task, self.started).await?)
            };
        }
        if let Some(end) = self.end.as_mut().filter(|e| e.trigger_in.is_none()) {
            end.trigger_in = match &end.landing {
                Some(l) => Some(crate::landings::landed_at(hub, end.trigger, l).await?),
                None => Origin::past_end(hub, end.trigger).await?,
            };
        }
        Ok(())
    }

    /// Events of an earlier lifetime, delivered late, and those of a PR that
    /// ended with it. When another old PR opened and closed still counts.
    pub(super) fn stale(&self, at: At, fact: &Fact) -> bool {
        let (pr, pull) = match fact {
            Fact::Closed(_, Some(l)) => (l.pr, false),
            Fact::Pull(o) => (Some(o.number), true),
            _ => (None, false),
        };
        pr.is_some_and(|n| self.merged.contains(&n))
            || (self.began().newer(&at) && !(pull && self.retires(pr)))
    }

    pub(super) fn retires(&self, pr: Option<u64>) -> bool {
        pr.is_some_and(|n| self.retired.contains(&n))
    }

    /// Whether this PR is over by an end that state, folded through this
    /// place, does not show yet. A PR opened again since has a later place.
    /// State names no EVT with it: `written`, the time of its document, tells
    /// whether that is of `today`'s. An end of any other EVT frees nothing: what
    /// state shows can then have come after it.
    pub(super) fn released(&self, pr: u64, (folded, written): (u64, Time), today: &Origin) -> bool {
        self.gone.1.contains(&pr)
            && self.gone_in.is_some_and(|o| o.same_evt(today))
            && (folded < self.gone.0 || !today.since(written))
    }

    /// The newest end is at this place, and these PRs were over by it.
    fn let_go(&mut self, at: At, pulls: BTreeSet<u64>) {
        self.gone = (at.seq, pulls);
        self.gone_in = at.origin;
    }

    /// Ended with no landing, which the lander's record can still correct.
    pub(super) fn unlanded(&self) -> bool {
        self.end.as_ref().is_some_and(|e| e.landing.is_none())
    }

    /// The commit that this pull request landed as, if it ended the task.
    pub(super) fn landed_pull(&self, pr: u64) -> Option<&str> {
        let landing = self.end.as_ref()?.landing.as_ref()?;
        (landing.pr == Some(pr)).then_some(landing.base.as_str())
    }

    /// Whether this pull request merged in an earlier lifetime.
    pub(super) fn merged_pull(&self, pr: u64) -> bool {
        self.merged.contains(&pr)
    }

    pub(super) fn ended_at(&self, trigger: u64) -> bool {
        // A landing that was kept can have a later place than what let it end
        // the task. A row from before `by` has only the trigger.
        let end = self.end.as_ref();
        end.is_some_and(|e| trigger == if e.by > 0 { e.by } else { e.trigger })
    }
}

/// What a landing means for the task.
pub(super) enum Lands {
    Ends,
    /// The forge has not yet stated the head that it names.
    Early,
    Refused(&'static str),
}

/// What became of the landings that waited.
#[derive(PartialEq)]
pub(super) enum Taken {
    /// None is settled. One is counted for this lifetime now, or not any more.
    Sorted,
    /// One of them ended the task, corrected its end or was refused.
    Settled,
}

/// How a task ended, for one that waits for it.
pub(super) enum Ending<'a> {
    /// The commit on `main`.
    Landed(&'a str),
    /// By the operator's word, with these pull requests merged.
    Merged(String),
    Closed,
}

impl Row {
    /// None while the task goes on, also where its issue was opened again.
    pub(super) fn ending(&self) -> Option<Ending<'_>> {
        if !self.work.ended || self.reopens() {
            return None;
        }
        let end = self.closing.end.as_ref()?;
        Some(match (&end.landing, end.word()) {
            (Some(landing), _) => Ending::Landed(&landing.base),
            (None, Some(word)) if !word.merged.is_empty() => Ending::Merged(word.pulls()),
            (None, _) => Ending::Closed,
        })
    }

    /// An issue opened again after the end starts the next lifetime, in
    /// whatever order the two come. A landing is itself the end. Otherwise
    /// the closure is, and the later event that let it end the task is not.
    pub(super) fn reopens(&self) -> bool {
        let issue = self.review.issue_state;
        let landed = self.closing.end.as_ref().filter(|e| e.landing.is_some());
        !issue.closed() && landed.is_none_or(|e| issue.opened().newer(&e.at()))
    }

    /// Whether this landing is of an earlier lifetime of the task or of its PR, as
    /// far as is known.
    pub(super) fn of_before(&self, at: At, l: &Landing) -> bool {
        let began = self.closing.began();
        began.newer(&at) || self.review.before_return(at, l, began)
    }

    /// Whether the next lifetime waits for a bind of this one.
    pub(super) fn reopens_after_bind(&self) -> bool {
        let end = self.closing.end.as_ref();
        self.work.ended && self.reopens() && end.is_some_and(|e| !e.binds.is_empty())
    }

    /// Take in each PR that is proved to be the task's and is not in its
    /// row. True if there was one.
    pub(super) async fn reconcile_pulls(&mut self, hub: &dyn Hub) -> Result<bool> {
        let mut found = false;
        for mut staged in crate::pull::Observation::proved(hub, &self.task).await? {
            let n = staged.pull.number;
            if !self.review.knows(n) && !self.closing.retires(Some(n)) {
                staged.date(hub, &self.task.repo).await?;
                let pull = self.absorb(staged);
                self.review.adopt(pull);
                found = true;
            }
        }
        Ok(found)
    }

    /// Take over what came before this PR's task was proved.
    pub(super) fn absorb(&mut self, staged: crate::pull::Staged) -> crate::pull::Pull {
        self.refusals.absorb(staged.refusals, self.task.issue);
        for (at, l) in staged.landings.all() {
            // It could not be told before the PR's task was known.
            if !self.closing.began().newer(&at) {
                self.review.hold(at, l);
            }
        }
        for (id, said) in staged.withheld {
            self.proofs.withhold(&id, said);
        }
        staged.pull
    }

    pub(super) async fn next(&mut self, hub: &dyn Hub, reading: &Reading) -> Result<()> {
        let mut seats = reading.seats(hub, &[&self.task]).await?;
        // Without its last number the earlier worker could pass for a new one.
        if let Some(why) = seats.unread.remove(&self.task) {
            return Err(Unreadable(why).into());
        }
        let mut next = Self::new(&self.task);
        next.work.prior = std::mem::take(&mut self.work.prior);
        for (w, h) in seats.workers {
            if w.task == self.task && !h.cleared && h.current.is_some() {
                next.work.prior.insert(w.role, h.last_number);
            }
        }
        next.review.issue_state = self.review.issue_state;
        next.landed_answers = std::mem::take(&mut self.landed_answers);
        next.refused_binds = std::mem::take(&mut self.refused_binds);
        next.closing.retired = std::mem::take(&mut self.closing.retired);
        next.closing.merged = std::mem::take(&mut self.closing.merged);
        let landing = self.closing.end.as_ref().and_then(|e| e.landing.as_ref());
        let merged = self.review.merged().chain(landing.and_then(|l| l.pr));
        // One from after the landing is of the next lifetime.
        let merged = merged.filter(|n| next.closing.retired.contains(n));
        next.closing.merged.extend(merged);
        next.closing.gone = std::mem::take(&mut self.closing.gone);
        next.closing.gone_in = self.closing.gone_in;
        let began = next.review.issue_state.opened();
        (next.closing.started, next.closing.started_in) = (began.seq, began.origin);
        let old = next.closing.retired.difference(&next.closing.merged);
        next.review.retire(&self.review, old);
        // An old PR can have opened or closed between the end and the opening.
        // All of today's EVT comes after a place of one that has gone.
        let today = Origin::today(hub).await?;
        let from = |at: At| {
            let own = at.origin.is_none_or(|origin| origin.same_evt(&today));
            if own { at.seq } else { 0 }
        };
        let end = self.closing.end.as_ref().map(End::at);
        let started = from(began);
        next.closing.replay = Some(end.map_or(started, |at| from(at).min(started)));
        next.closing.replay_in = Some(today);
        *self = next;
        Ok(())
    }

    /// Whether this is the landing of a PR of the task. The event that states
    /// its head comes later in EVT, so an early one is kept in the row and
    /// never holds the stream (#3407).
    pub(super) async fn lands(&mut self, hub: &dyn Hub, l: &Landing) -> Result<Lands> {
        // A PR can be proved to be the task's and not be in its row yet. What
        // the forge said of its head counts all the same (#3389).
        if l.pr.is_none_or(|n| !self.review.knows(n)) {
            self.reconcile_pulls(hub).await?;
        }
        Ok(match self.review.lands(l) {
            Ok(true) => Lands::Ends,
            Ok(false) => Lands::Early,
            Err(why) => Lands::Refused(why),
        })
    }

    /// The landing of a PR of a task that ended without one.
    pub(super) fn corrects(&self, l: &Landing) -> bool {
        self.closing.unlanded() && l.pr.is_some_and(|n| self.review.knows(n))
    }
}

impl Journal {
    /// Take up the landings that waited for the forge, now that this event is
    /// folded. The first that holds ends the task, or corrects its end. The
    /// caller saves the row. `None` if nothing changed.
    pub(super) async fn take_landings(&mut self, hub: &dyn Hub, by: At) -> Result<Option<Taken>> {
        let began = self.row.closing.began();
        let moved = self.row.review.sort_landings(began);
        let mut settled = false;
        for (at, l) in self.row.review.held() {
            if self.row.work.ended && !self.row.closing.unlanded() {
                break;
            }
            let lands = self.row.lands(hub, &l).await?;
            if matches!(lands, Lands::Early) {
                continue;
            }
            self.row.review.release(at, &l);
            match lands {
                Lands::Early => (),
                Lands::Ends if self.row.work.ended => self.correct(hub, (at, by), l).await?,
                Lands::Ends => self.end(hub, (at, by), Some(l)).await?,
                Lands::Refused(why) => {
                    crate::wake::unlanded(hub, &self.row.task, at.seq, why).await?;
                }
            }
            settled = true;
        }
        Ok(if settled {
            Some(Taken::Settled)
        } else {
            moved.then_some(Taken::Sorted)
        })
    }

    /// End the row's task: the place of the landing or closure, and of the
    /// event that let it. The caller saves it in one pool revision.
    pub(super) async fn end(
        &mut self,
        hub: &dyn Hub,
        (trigger, by): (At, At),
        landing: Option<Landing>,
    ) -> Result<()> {
        let row = &mut *self.row;
        let task = row.task.clone();
        let mut binds = Vec::new();
        if let Some(step) = &row.pending
            && step.choice.is_ok()
        {
            binds.push(Asked::new((step.request(), step.decision_event())));
        }
        binds.extend(row.routing.asked(&task).map(Asked::new));
        let landed = landing.is_some();
        let pr = landing.as_ref().and_then(|l| l.pr);
        // The land step stays, marked with how its change ended.
        let mut land = row.routing.land.take();
        if let Some(land) = &mut land {
            land.ended(trigger.seq, landing.as_ref());
        }
        let mut end = End {
            trigger: trigger.seq,
            trigger_in: trigger.origin,
            mark: Some(crate::evt::unique()),
            by: by.seq,
            landing,
            supersedes: None,
            decided: false,
            recipients: Vec::new(),
            binds,
            told: row
                .routing
                .told()
                .or_else(|| row.stepped.as_ref()?.open_review())
                .cloned(),
            read: row.routing.untold_read().cloned().map(Box::new),
            word: None,
        };
        for (key, doc) in self.reading.seat_documents(hub).await?.of(&task) {
            if let Some(seat) = in_force(key, doc, &task) {
                end.add(seat);
            }
        }
        // A reservation that no open step holds was written by the bridge.
        for (w, b) in &self.reservations {
            if w.task == task && !end.binds.iter().any(|a| a.worker == *w && a.binding == *b) {
                end.add(w.seat());
            }
        }
        self.reservations.retain(|(w, _)| w.task != task);
        self.reserved_asks.retain(|r| r.worker.task != task);
        // A landing can be folded late. A PR from after it is of the next
        // lifetime, as if the landing had come first. A closure waits until
        // every PR is over.
        let before = landed.then_some(trigger);
        let old: BTreeSet<_> = row.review.first_before(before).chain(pr).collect();
        let gone = if landed {
            pr.into_iter().collect()
        } else {
            old.clone()
        };
        row.closing.let_go(trigger.or_newer(by), gone);
        row.closing.retired.extend(old);
        row.closing.end = Some(end);
        row.review.close(by.seq);
        *row.routing = Default::default();
        row.routing.land = land;
        row.refusals = Default::default();
        row.proofs = Default::default();
        row.ended_asks.clear();
        row.pending = None;
        row.deferred = None;
        row.awaits = None;
        row.short = None;
        row.spent = None;
        row.refused_builds = None;
        row.unbuilt = None;
        row.unjudged.clear();
        row.waits.now = None;
        row.waits.owed = None;
        row.labels_in = None;
        row.work = Work {
            ended: true,
            prior: std::mem::take(&mut row.work.prior),
            ..Work::default()
        };
        Ok(())
    }

    /// A PR that closed can be opened again and land. The lander's record
    /// then corrects an end without a landing. A seat that has its one note
    /// gets no other: the first has started its closing turn.
    pub(super) async fn correct(
        &mut self,
        hub: &dyn Hub,
        (trigger, by): (At, At),
        landing: Landing,
    ) -> Result<()> {
        let row = &mut *self.row;
        let end = row.closing.end.as_mut().context("task has not ended")?;
        let old = end.id(&row.task);
        for i in 0..end.recipients.len() {
            if end.recipients[i].sent {
                continue;
            }
            // A note can be out with its record lost.
            let seat = &end.recipients[i].seat;
            let note = end.note(&row.task, seat)?;
            let out = routing::published(hub, &note, Some(seat)).await?.is_some()
                || kept_close(hub, seat, &note).await?;
            end.recipients[i].sent = out;
        }
        end.supersedes = hub.fetch(&old).await?.map(|_| old);
        if let Some(land) = &mut row.routing.land {
            land.ended(trigger.seq, Some(&landing));
        }
        (end.trigger, end.trigger_in, end.by) = (trigger.seq, trigger.origin, by.seq);
        end.mark = Some(crate::evt::unique());
        let pulls = landing.pr.into_iter().collect();
        end.landing = Some(landing);
        end.decided = false;
        row.closing.let_go(trigger.or_newer(by), pulls);
        Ok(())
    }
}

impl Handling<'_> {
    /// `step TASK closed`: end a task whose issue is closed and whose merge the
    /// lander does not record. It states no landing. If the lander records one
    /// after all, that corrects this end as it does any other without one.
    pub(super) async fn close_by_word(
        &self,
        hub: &dyn Hub,
        task: &Task,
        asked: AskedBy,
    ) -> Result<Result<Vec<String>, String>> {
        let refused = |why: String| Ok(Err(why));
        let Task { repo, issue } = task;
        let reads = self.tuning.get().history_reads;
        let (mut j, rev) = Journal::load(hub, &self.reading, task, None, reads).await?;
        let Some(mut rev) = rev else {
            return refused("the coordinator has no such task".into());
        };
        if !j.row.work.ended {
            if j.row.closing.replay.is_some() {
                return refused(
                    "the issue was opened again and its events are still being read".into(),
                );
            }
            // Of an open issue the next lifetime would start at once.
            if !j.row.review.issue_state.closed() {
                return refused(format!(
                    "no event says that the issue is closed: close it first. If it is closed on \
                     the forge: hgl-ai forge override read {repo} {issue} --reason TEXT"
                ));
            }
            j.row.reconcile_pulls(hub).await?;
            if let Some(n) = j.row.review.open_pull() {
                return refused(format!(
                    "pull request #{n} is open: close it, and the task ends by itself. If it is \
                     closed or merged on the forge: hgl-ai forge override read {repo} {n} \
                     --reason TEXT"
                ));
            }
            // The end supersedes the row's review decision, which a stop can
            // have kept off the record.
            let mut at = Some(rev);
            self.publish_owed(hub, &mut j, &mut at).await?;
            let tail = hub.events_tail().await?.seq;
            let word = Word {
                by: asked.clone(),
                merged: j.row.review.unrecorded(),
            };
            let place = At {
                seq: tail,
                origin: Some(Origin::today(hub).await?),
            };
            j.end(hub, (place, place), None).await?;
            let end = j.row.closing.end.as_mut().context("no end")?;
            end.word = Some(Box::new(word));
            // The place is not this step's own, so its ID needs more.
            if let Some(step) = &mut j.row.review.step {
                step.scope = Some(format!("closed-{}", crate::review::scope(task)));
            }
            rev = j.save(hub, at).await?;
        }
        // What the end owes goes out for any request, also after a cut.
        self.publish_review(hub, &j.row).await?;
        let silent = self.close_out(hub, &mut j, &mut rev).await?;
        let end = j.row.closing.end.as_ref().context("no end")?;
        let own = end.word.as_ref();
        let Some(word) = own.filter(|w| w.by.request == asked.request) else {
            return refused("the task is over".into());
        };
        let set_aside = word.set_aside();
        let decision = hub.fetch(&end.id(task)).await?;
        let at = decision.context("the end is not on record")?.place.seq;
        // As after any end: its place is offered to what waits for one.
        Box::pin(self.route(hub, task, at)).await?;
        if let Some(silent) = silent {
            self.bind_later(hub, task, at, silent.into()).await?;
        }
        let look = Look::waiting().touched(BTreeSet::from([
            touch::Key::Hand,
            touch::Key::Cap(task.repo.clone()),
            touch::item(task),
            touch::Key::Fold(task.clone()),
        ]));
        self.route_reviews(hub, at, look, None, None).await?;
        Box::pin(self.wake_waiting(hub, Some(task), at)).await?;
        Box::pin(self.fill_room(hub, at, false)).await?;
        Ok(Ok(set_aside))
    }

    /// Send what the end still owes. Each note is recorded once it is sent,
    /// and its ID finds one whose answer was lost.
    pub(super) async fn close_out(
        &self,
        hub: &dyn Hub,
        j: &mut Journal,
        rev: &mut Revision,
    ) -> Result<Option<Unanswered>> {
        // What was issued before the end is on record before it.
        // The task is over, so nothing new goes out here.
        self.hand_back(hub, j, rev, 0).await?;
        self.tell_controller(hub, j, rev).await?;
        if let Some(order) = j.row.closing.end.as_mut().and_then(|e| e.told.take()) {
            self.record_told(hub, &j.row.task, &order).await?;
            *rev = j.save(hub, Some(*rev)).await?;
        }
        if let Some(order) = j.row.closing.end.as_mut().and_then(|e| e.read.take()) {
            Box::pin(self.record_told(hub, &j.row.task, &order)).await?;
            *rev = j.save(hub, Some(*rev)).await?;
        }
        self.notify(hub, j, rev).await?;
        // An outstanding bind can still be written. Void its number, or
        // clear the worker that it made.
        let Some(end) = &j.row.closing.end else {
            return Ok(None);
        };
        if end.binds.is_empty() {
            return Ok(None);
        }
        let mut silent = None;
        let life = j.row.life();
        let mut open = Vec::new();
        let mut written = Vec::new();
        for asked in &end.binds {
            match self.revoke(hub, asked, life, &mut silent).await? {
                Evidence::Written => {
                    if hub.fetch(&asked.id).await?.is_none() {
                        hub.publish(asked.decision()).await?;
                    }
                    written.push(asked.worker.seat());
                }
                Evidence::Voided => (),
                Evidence::Unknown => open.push(asked.id.clone()),
            }
        }
        let end = j.row.closing.end.as_mut().expect("checked above");
        end.binds.retain(|a| open.contains(&a.id));
        for seat in written {
            end.add(seat);
        }
        *rev = j.save(hub, Some(*rev)).await?;
        self.notify(hub, j, rev).await?;
        Ok(silent)
    }

    async fn notify(&self, hub: &dyn Hub, j: &mut Journal, rev: &mut Revision) -> Result<()> {
        let task = j.row.task.clone();
        if let Some(end) = &mut j.row.closing.end
            && !end.decided
        {
            let mut decision = end.decision(&task);
            if let Some(sent) = hub.fetch(&end.id(&task)).await? {
                // An older publisher could stop before recording delivery.
                // Only the optional creation time was absent from its draft.
                if sent.body.get("trigger_evt_created").is_none() {
                    decision
                        .body
                        .as_object_mut()
                        .unwrap()
                        .remove("trigger_evt_created");
                }
                ensure!(
                    routing::matches_draft(hub, &sent, &decision, None),
                    "review routing id already used"
                );
            } else {
                hub.publish(decision).await?;
            }
            end.decided = true;
            *rev = j.save(hub, Some(*rev)).await?;
        }
        loop {
            let Some(end) = &j.row.closing.end else {
                return Ok(());
            };
            let Some(i) = end.recipients.iter().position(|r| !r.sent) else {
                return Ok(());
            };
            let seat = &end.recipients[i].seat;
            let note = end.note(&task, seat)?;
            if routing::published(hub, &note, Some(seat)).await?.is_none() {
                self.notes.send(hub, seat, note).await?;
            }
            j.row
                .closing
                .end
                .as_mut()
                .expect("checked above")
                .recipients[i]
                .sent = true;
            *rev = j.save(hub, Some(*rev)).await?;
        }
    }

    // A bridge that does not answer leaves the bind open. Should it write
    // the binding later, its evt.bridge.seat brings the worker here.
    async fn revoke(
        &self,
        hub: &dyn Hub,
        asked: &Asked,
        life: Option<u64>,
        silent: &mut Option<Unanswered>,
    ) -> Result<Evidence> {
        let bind = asked.bind().of_life(life);
        if hub.fetch(&asked.id).await?.is_some() {
            return Ok(Evidence::Written);
        }
        let evidence = reconcile((hub, &self.reading), &bind, "", &mut None).await?;
        if evidence != Evidence::Unknown {
            return Ok(evidence);
        }
        let until = hub.clock().now() + chrono::Duration::seconds(self.bind_seconds().into());
        let answer = self.reading.ask(hub, bind.void(), until).await?;
        let evidence = reconcile((hub, &self.reading), &bind, "", &mut None).await?;
        if evidence == Evidence::Unknown && matches!(answer, Answer::NoAnswer { .. }) {
            *silent = Some(Unanswered::of(&bind));
        }
        Ok(evidence)
    }

    /// A seat bound after its task ended gets the same note.
    pub(super) async fn late(
        &self,
        hub: &dyn Hub,
        j: &mut Journal,
        rev: &mut Revision,
        seat: Seat,
    ) -> Result<()> {
        let key = doc_key(&seat)?;
        let Some(doc) = hub.doc_get(&key).await? else {
            return Ok(());
        };
        if let Some(seat) = in_force(&key, &doc.value, &j.row.task)
            && let Some(end) = &mut j.row.closing.end
        {
            end.add(seat);
            *rev = j.save(hub, Some(*rev)).await?;
        }
        Ok(())
    }

    /// Start the next lifetime of an issue that was opened again.
    pub(super) async fn reopen(
        &self,
        hub: &dyn Hub,
        j: &mut Journal,
        rev: &mut Revision,
        trigger: u64,
    ) -> Result<()> {
        let next = Box::pin(self.next_lifetime(hub, j, rev)).await;
        let unread = next.as_ref().is_err_and(|e| e.is::<Unreadable>());
        if next.is_ok() || unread {
            // Also when it has to wait: the row then keeps that the issue is open.
            *rev = j.save(hub, Some(*rev)).await?;
        }
        next?;
        self.replay(hub, &j.row.task, trigger).await
    }

    async fn next_lifetime(
        &self,
        hub: &dyn Hub,
        j: &mut Journal,
        rev: &mut Revision,
    ) -> Result<()> {
        // The row keeps that the issue is open, and `bind_again` comes back here.
        if let Some(silent) = self.close_out(hub, j, rev).await? {
            return Err(silent.into());
        }
        self.settled(j)?;
        j.row.next(hub, &self.reading).await
    }

    /// Fold again what EVT holds of the task from after the opening. The row
    /// of the lifetime before took it, or passed it over (#3389). Nothing but
    /// the row changes on the way: one step and one offer of room follow, for
    /// the delivery at `trigger`. A cut is taken up at the next delivery.
    pub(super) fn replay<'a>(
        &'a self,
        hub: &'a dyn Hub,
        task: &'a Task,
        trigger: u64,
    ) -> BoxFuture<'a, Result<()>> {
        Box::pin(async move {
            let load = async || {
                let reads = self.tuning.get().history_reads;
                Journal::load(hub, &self.reading, task, None, reads).await
            };
            let (j, _) = load().await?;
            let Some(mut at) = j.row.closing.replay else {
                return Ok(());
            };
            let started = j.row.closing.began();
            let today = Origin::today(hub).await?;
            let tail = hub.events_tail().await?;
            // Nothing of an EVT that was made since then has been read. A row of
            // an earlier version does not say which one its place is of.
            let own = j.row.closing.replay_in;
            if own.is_none_or(|origin| !origin.same_evt(&today)) {
                at = 0;
            }
            let kinds = TASK_EVENTS.map(str::to_owned);
            // Checkpoint only after every fact at a place has been handled.
            // Passed places, gaps and unrelated messages count towards the range.
            let range = self.tuning.get().history_reads as u64;
            let mut saved = at;
            let mut folded = false;
            while at < tail.seq {
                if folded || at.saturating_sub(saved) >= range {
                    let (mut j, rev) = load().await?;
                    if j.row.closing.began() != started || j.row.closing.replay.is_none() {
                        return Ok(());
                    }
                    j.row.closing.replay = Some(at);
                    j.row.closing.replay_in = Some(today);
                    j.save(hub, rev).await?;
                    saved = at;
                    folded = false;
                }
                let step = hub
                    .event_next(&kinds, &Place::new(EVENTS, at), &tail)
                    .await?;
                let Some(place) = step.place() else { break };
                at = place.seq;
                let EventStep::Event(m) = step else { continue };
                let facts = match self.read(hub, &m).await {
                    Ok(facts) => facts,
                    Err(Handled::Stuck(why)) => bail!(why),
                    // It was refused when it was delivered, or will be.
                    Err(_) => continue,
                };
                for (m, fact) in facts {
                    let here = At {
                        seq: at,
                        origin: Some(today),
                    };
                    if !here.newer(&started) && !matches!(fact, Fact::Pull(_)) {
                        continue;
                    }
                    let Ok(found) = self.locate(hub, &m, fact).await? else {
                        continue;
                    };
                    if found.task.as_ref() != Some(task) {
                        continue;
                    }
                    self.boxed_fold_one(hub, &m, found.fact, task.clone(), found.staged, true)
                        .await?;
                    folded = true;
                }
            }
            let (mut j, rev) = load().await?;
            if j.row.closing.began() != started || j.row.closing.replay.is_none() {
                return Ok(());
            }
            j.row.closing.replay = None;
            j.row.closing.replay_in = None;
            j.row.closing.replayed = trigger;
            let row = &mut *j.row;
            if !row.work.ended && row.review.active() {
                let scope = format!("again-{}-{}", started.seq, crate::review::scope(task));
                let rules = self.reading.rules(hub).await?;
                row.review
                    .refresh(task, trigger, Some(scope), &rules.rules, &self.landing);
            }
            j.save(hub, rev).await?;
            self.publish_review(hub, &j.row).await
        })
    }

    /// The next lifetime uses the same worker names. Settle the last first.
    fn settled(&self, j: &Journal) -> Result<()> {
        ensure!(
            j.row.closing.end.as_ref().is_none_or(|e| {
                e.decided && e.binds.is_empty() && e.recipients.iter().all(|r| r.sent)
            }),
            "waiting for obsolete bind or void"
        );
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_end_frees_a_pull_only_before_state_folds_what_came_since() {
        let time = |s| Time::UNIX_EPOCH + chrono::Duration::seconds(s);
        let of = |s| Origin::of(time(s));
        let gone = |seq, origin| {
            let mut closing = Closing::default();
            closing.let_go(At { seq, origin }, [40].into());
            closing
        };
        let (old, new) = (of(0), of(100));
        for (end, folded, written, today, over) in [
            // One EVT.
            (gone(60, Some(old)), 59, 50, old, true),
            (gone(60, Some(old)), 60, 50, old, false),
            // The end is of an EVT that has gone, and so can state's fold be.
            (gone(60, Some(old)), 22, 110, new, false),
            (gone(60, Some(old)), 22, 50, new, false),
            (gone(60, Some(old)), 61, 50, new, false),
            // The end is of the new EVT, and state is still behind that.
            (gone(20, Some(new)), 61, 50, new, true),
            (gone(20, Some(new)), 19, 110, new, true),
            (gone(20, Some(new)), 22, 110, new, false),
            // An earlier version saved it.
            (gone(60, None), 22, 110, new, false),
        ] {
            let why = format!("{} {folded} {written}", end.gone.0);
            assert_eq!(
                end.released(40, (folded, time(written)), &today),
                over,
                "{why}"
            );
            assert!(!end.released(41, (folded, time(written)), &today), "{why}");
        }
    }
}
