//! One land ask per change, from candidates.rs and routing.rs. The lander's
//! queue holds the asks and only its typed answers end one. Save the step
//! and its request before asking. A retry asks again under the same id,
//! whatever the reply to an earlier try was.
use super::routing::published;
use super::*;
use crate::{
    Candidate,
    lander::{Answer as Said, Review, What},
    proof::Checked,
    refusal::Refusal,
    review::Visit,
    review_judge::judge,
    review_policy::PolicyDoc,
    tuning::Tuning,
};
use hgl_ai_kit::{About, Draft, hub::new_id};
use serde_json::json;

#[derive(Clone, Serialize, Deserialize)]
pub(super) struct Land {
    id: String,
    trigger: u64,
    // The Ready that the step rests on.
    visit: u64,
    pr: u64,
    head: String,
    revision: Revision,
    reason: String,
    supersedes: Option<String>,
    // The step's one request, which never changes: any try of it can still
    // reach the lander, and a second id beside it could undo a drop.
    request: String,
    // The request that made the lander's entry, once that is seen. An ask
    // for a listed head changes the entry and keeps its first request.
    entry: Option<String>,
    // The entry of the step before, which the lander's refusal ended.
    prior: Option<String>,
    // Evidence through this place did not give the lander its review.
    denied_at: u64,
    // Families that wrote the change, by the lander's chain of turns.
    wrote: BTreeSet<String>,
    // The newest status, and the head at which it finds that chain broken.
    status: (u64, Option<String>),
    // The watcher reported the gate as not run. The next step asks again
    // once the lander has ended this ask for it.
    again: bool,
    // The newest of the watcher's reports seen. One renews one ask.
    reported: u64,
    state: Standing,
}

/// The newest status of each ask, by its request.
pub(super) type Heard = BTreeMap<String, Said>;

#[derive(Clone, Serialize, Deserialize)]
enum Standing {
    /// An ask is due, or was sent without a known answer.
    Asking,
    /// The lander took the ask. Only its own events end it.
    Queued,
    /// The lander did not take the request itself.
    Denied {
        seq: u64,
        main: Option<String>,
        reason: String,
    },
    Refused(Refusal),
    Dropped,
    Landed(u64),
    Closed(u64),
}

impl Land {
    fn open(&self) -> bool {
        matches!(self.state, Standing::Asking | Standing::Queued)
    }

    fn covers(&self, now: &Visit) -> bool {
        self.pr == now.pr && self.head == now.head && now.holds(self.visit)
    }

    /// Whether this request made the entry that the step stands in. A new
    /// entry replaces one that ended, whose late events say nothing of it.
    fn names(&self, request: Option<&str>) -> bool {
        request == Some(self.entry.as_ref().unwrap_or(&self.request))
    }

    fn answered(&mut self, a: &Said) {
        if a.pr != self.pr || a.head.as_ref() != Some(&self.head) {
            return;
        }
        let own = self.names(a.request.as_deref());
        match &a.what {
            What::Status(review) if own && self.open() => {
                self.state = Standing::Queued;
                if let Review::Wrote(wrote) = review {
                    self.wrote.extend(wrote.iter().cloned());
                }
                // Another review mends no broken chain.
                if matches!(review, Review::Missing | Review::Wrote(_)) {
                    self.denied_at = self.denied_at.max(a.seq);
                }
                if a.seq > self.status.0 {
                    let breaks = match review {
                        Review::Breaks(at) => Some(at.clone()),
                        _ => None,
                    };
                    self.status = (a.seq, breaks);
                }
            }
            What::Dropped(_)
                if own && !matches!(self.state, Standing::Landed(_) | Standing::Closed(_)) =>
            {
                self.state = Standing::Dropped;
                self.again = false;
            }
            // The watcher names the change alone, so an older step's report
            // is told by its place.
            What::NotRun if a.seq > self.trigger.max(self.reported) => {
                self.reported = a.seq;
                self.again |= match &self.state {
                    Standing::Refused(r) => r.failure == "build_not_run",
                    _ => self.open(),
                }
            }
            _ => (),
        }
    }

    pub(super) fn refused(&mut self, r: &Refusal) {
        if !self.open() || r.pr != self.pr || r.head != self.head || !self.names(Some(&r.request)) {
            return;
        }
        if r.failure == "review" {
            self.denied_at = self.denied_at.max(r.seq);
        }
        // The lander keeps an ask that it will try again.
        self.state = if r.retry {
            Standing::Queued
        } else {
            Standing::Refused(r.clone())
        };
    }

    /// Keep how the change ended, for the closure that follows a landing.
    pub(super) fn ended(&mut self, m: &Message) {
        let landed = m.env.kind == "evt.lander.landed"
            && m.env
                .about
                .as_ref()
                .is_some_and(|a| a.pr == Some(self.pr) && a.head.as_ref() == Some(&self.head));
        self.state = if landed {
            Standing::Landed(m.place.seq)
        } else {
            Standing::Closed(m.place.seq)
        };
    }

    /// Whether something that this answer lacked has since arrived.
    fn renewed(&self, evidence: u64, main: Option<&str>) -> bool {
        let moved = |old: &Option<String>| main.is_some() && main != old.as_deref();
        match &self.state {
            // Only the watcher's report renews a gate that was not run, and
            // only once the lander's refusal has ended the ask. A listed ask
            // can be dropped before a renewal reaches the lander.
            Standing::Refused(r) if r.failure == "build_not_run" => self.again,
            // Only a new head mends an author's fault.
            Standing::Refused(r) if r.fault().is_some() => false,
            Standing::Refused(r) if waits(r) => {
                (r.main.is_some() && moved(&r.main)) || (r.failure == "review" && evidence > r.seq)
            }
            Standing::Refused(r) => evidence > r.seq,
            Standing::Denied { seq, main, .. } => evidence > *seq || moved(main),
            // The operator's word holds for this head.
            Standing::Dropped => false,
            Standing::Asking | Standing::Queued | Standing::Landed(_) | Standing::Closed(_) => {
                false
            }
        }
    }

    fn stands(&self, ask: &Ask<'_>, now: &Visit) -> bool {
        self.covers(now) && !self.renewed(ask.evidence, ask.main)
    }

    /// An ask that no evidence, watcher or author will move on. A `dropped`
    /// head has an operator's drop of any of its entries.
    fn attention(&self, dropped: bool) -> Option<String> {
        match &self.state {
            Standing::Queued if dropped && self.listed_ours() => Some(format!(
                "an operator dropped this head, but our land ask {} went out before that was known and is in the lander's queue: drop it too",
                self.request
            )),
            Standing::Queued => self.broken(),
            Standing::Denied { reason, .. } => Some(format!("land ask not taken: {reason}")),
            Standing::Refused(r)
                if r.failure != "build_not_run"
                    && r.fault().is_none()
                    && !(waits(r) && r.main.is_some()) =>
            {
                Some(format!(
                    "land refused ({} {}): {}",
                    r.failure, r.kind, r.line
                ))
            }
            _ => None,
        }
    }

    /// Whether the entry that the step stands in is of its own request.
    fn listed_ours(&self) -> bool {
        self.entry.as_ref() == Some(&self.request)
    }

    /// Why no review can help, by the newest status of the listed ask.
    fn broken(&self) -> Option<String> {
        let at = self.status.1.as_ref();
        at.filter(|_| matches!(self.state, Standing::Queued))
            .map(|at| {
                format!("the lander cannot tell who wrote the change: its turns break at {at}")
            })
    }

    fn about(&self, t: &Task) -> About {
        About {
            repo: Some(t.repo.clone()),
            issue: Some(t.issue),
            pr: Some(self.pr),
            head: Some(self.head.clone()),
            ..Default::default()
        }
    }

    fn event(&self, t: &Task, id: &str, rule: &str, body: [&str; 3]) -> Draft {
        let [action, state, reason] = body;
        let mut body = json!({"trigger":self.trigger,"action":action,"rule":rule,"state":state,
            "to":null,"candidates":[],"reason":reason});
        if let Some(old) = &self.supersedes {
            body["supersedes"] = json!(old);
        }
        Draft::new("evt.coordinator.decision", body)
            .v(2)
            .id(id)
            .about(self.about(t))
    }

    fn decision(&self, t: &Task) -> Draft {
        let reason = format!("rules r{}: {}", self.revision.0, self.reason);
        self.event(t, &self.id, "ready-review", ["land", "applied", &reason])
    }

    /// The operator's drop, as the decision in force at this head. It
    /// supersedes the step's own decision, if that was `shown`.
    fn withdrawn(&self, t: &Task, shown: bool) -> Draft {
        let reason = "the operator dropped the land ask: it waits for a new head";
        let id = format!("drop-{}", self.id);
        let mut event = self.event(t, &id, "land-dropped", ["park", "not-acted", reason]);
        if shown {
            event.body["supersedes"] = json!(self.id);
        }
        event
    }

    fn ask(&self, t: &Task) -> Draft {
        Draft::new("req.lander.land", json!({}))
            .id(&self.request)
            .about(About {
                step: Some(self.id.clone()),
                ..self.about(t)
            })
    }
}

/// Another landing or a moved `main` ends this wait, and no evidence does.
/// Without the `main` that the lander saw, no move can be told.
fn waits(r: &Refusal) -> bool {
    matches!(r.kind.as_str(), "WAIT" | "BEHIND") || r.failure == "stacked"
}

/// Judge what the lander could count (#2409): a receipt that `main` or a
/// merge of `main` has since passed may still carry. Only the lander can
/// establish it, so ask first and review again where it names the review.
pub(super) fn reviewed(doc: Option<&PolicyDoc>, facts: &Checked<'_>, tuning: &Tuning) -> bool {
    match doc {
        // Whatever the policy asks after findings, an open one stops the ask.
        _ if facts.conflict || facts.open_finding => false,
        Some(doc) => judge(Ok(doc), &facts.change, &facts.receipts, tuning).holds(),
        None => true,
    }
}

/// A change with its review and signoff, and the newest place of either.
pub(super) struct Ask<'a> {
    pub change: &'a Candidate,
    pub evidence: u64,
    pub rules: Revision,
    pub main: Option<&'a str>,
}

impl routing::Routing {
    /// Take the lander's or the watcher's word on an ask.
    pub(super) fn answered(&mut self, a: Said, now: Option<&Visit>) {
        if let Some(land) = &mut self.land {
            land.answered(&a);
        }
        if let (What::Status(_), Some(request)) = (&a.what, a.request.clone()) {
            // An entry can outlast a visit, and a status can come before
            // the push of its head. The rest is of heads that have gone.
            if let Some(now) = now {
                self.heard
                    .retain(|_, h| h.head.as_ref() == Some(&now.head) || h.seq > now.after);
            }
            let newest = self.heard.get(&request).is_none_or(|h| a.seq > h.seq);
            if newest {
                self.heard.insert(request, a);
            }
        }
    }

    /// The families that wrote this head by the lander's account.
    pub(super) fn wrote(&self, now: Option<&Visit>) -> BTreeSet<String> {
        self.step(now)
            .map_or_else(BTreeSet::new, |l| l.wrote.clone())
    }

    /// Receipts through this place cannot stand on a possible carry.
    pub(super) fn denied(&self, now: Option<&Visit>) -> u64 {
        self.step(now).map_or(0, |l| l.denied_at)
    }

    /// Why another review of this visit cannot help.
    pub(super) fn broken(&self, now: Option<&Visit>) -> Option<String> {
        self.step(now)?.broken()
    }

    /// Why the change waits for the controller, when no step can renew it.
    pub(super) fn attention(
        &self,
        ask: &Ask<'_>,
        now: Option<&Visit>,
        dropped: bool,
    ) -> Option<String> {
        self.step(now)
            .filter(|l| !l.renewed(ask.evidence, ask.main))?
            .attention(dropped)
    }

    /// The land step of this visit.
    fn step(&self, now: Option<&Visit>) -> Option<&Land> {
        self.land
            .as_ref()
            .filter(|l| now.is_some_and(|v| l.covers(v)))
    }
}

impl Dispatch {
    /// Record an operator's drop once, whatever else the change waits for.
    pub(super) async fn show_drop(&self, hub: &dyn Hub, row: &Row) -> Result<()> {
        if let Some(land) = &row.routing.land
            && matches!(land.state, Standing::Dropped)
        {
            let shown = hub.fetch(&land.id).await?.is_some();
            let event = land.withdrawn(&row.task, shown);
            if published(hub, &event, None).await?.is_none() {
                hub.publish(event).await?;
            }
        }
        Ok(())
    }

    /// Take the change's one ask as far as the lander's record allows. True
    /// if what the lander said here can change the route: it refused the
    /// request itself, or a status it gave earlier now counts.
    pub(super) async fn land(
        &self,
        hub: &dyn Hub,
        j: &mut Journal,
        mut rev: Revision,
        trigger: u64,
        ask: &Ask<'_>,
    ) -> Result<bool> {
        let (task, c) = (j.row.task.clone(), ask.change);
        let now = j.row.review.visit().context("missing visit")?;
        // The lander's record comes before our memory of what we asked.
        let entry = listed(hub, &task, c).await?;
        let mut fresh = false;
        let mut land = match &j.row.routing.land {
            Some(l) if l.stands(ask, &now) => l.clone(),
            // Its ask has left the queue. An operator's drop leaves the queue
            // before its event is out, so wait for the event that says why.
            Some(l) if l.covers(&now) && matches!(l.state, Standing::Queued) && entry.is_none() => {
                return Ok(false);
            }
            old => {
                let supersedes = match old {
                    Some(l) if hub.fetch(&l.id).await?.is_some() => Some(l.id.clone()),
                    Some(l) => l.supersedes.clone(),
                    None => None,
                };
                let same = old.as_ref().filter(|l| l.covers(&now));
                fresh = true;
                Land {
                    id: format!("land-{trigger}-{}-{}", rev.0, crate::review::scope(&task)),
                    trigger,
                    visit: c.ready_at,
                    pr: c.pr,
                    head: c.head.clone(),
                    revision: ask.rules,
                    reason: format!("Ready at {}, tier {}", c.ready_at, c.assessment.tier),
                    supersedes,
                    request: new_id(),
                    entry: None,
                    prior: same
                        .filter(|l| matches!(l.state, Standing::Refused(_)))
                        .map(|l| l.entry.clone().unwrap_or_else(|| l.request.clone())),
                    denied_at: same.map_or(0, |l| l.denied_at),
                    wrote: same.map_or_else(BTreeSet::new, |l| l.wrote.clone()),
                    status: (0, None),
                    again: false,
                    reported: old.as_ref().map_or(0, |l| l.reported),
                    state: Standing::Asking,
                }
            }
        };
        // The operator's word can come before the step, or before the step
        // knows its entry. Then it is the step's end, and nothing is asked.
        let drops = j.row.refusals.drops(&now, task.issue);
        if land.dropped_by(&drops, entry.as_ref()) {
            land.state = Standing::Dropped;
            land.again = false;
            put(hub, j, &land, rev).await?;
            self.show_drop(hub, &j.row).await?;
            return Ok(false);
        }
        // Save what the queue shows with the step, before anything is sent.
        // A drop can empty the queue before a replay reads it again.
        let met = match &entry {
            Some(entry) if land.open() => land.meet(entry, ask, trigger, &j.row.routing.heard),
            _ => None,
        };
        if fresh || met.is_some() {
            rev = put(hub, j, &land, rev).await?;
        }
        // Our own entry cannot be meant to follow a drop. Say so at once.
        let changed = met.is_some_and(|new| new || (!drops.is_empty() && land.listed_ours()));
        if !land.open() {
            return Ok(changed);
        }
        if published(hub, &land.decision(&task), None).await?.is_none() {
            // An unpublished step can stand under the new rules.
            if land.revision != ask.rules {
                land.revision = ask.rules;
                rev = put(hub, j, &land, rev).await?;
            }
            unchanged(hub, ask.rules, rev).await?;
            hub.publish(land.decision(&task)).await?;
        }
        if !matches!(land.state, Standing::Asking) {
            return Ok(changed);
        }
        // The refusal that ended the last ask took it out of the queue.
        ensure!(
            entry.is_none(),
            "waiting for the ended land ask to leave the lander's queue"
        );
        let tuning = self.tuning.get();
        let wait = std::time::Duration::from_secs(tuning.land_ask_seconds as u64);
        unchanged(hub, ask.rules, rev).await?;
        let (clock, sent) = (hub.clock(), hub.clock().now());
        let answer = tokio::select! {
            biased;
            answer = hub.request(land.ask(&task), sent + ASK_LASTS) => answer?,
            () = clock.until(sent + wait) => bail!("land ask unanswered"),
        };
        let Answer::Reply(answer) = answer else {
            bail!("land ask unanswered")
        };
        let (reply_id, reply) = Reply::of(&answer.body).context("invalid lander reply")?;
        ensure!(land.request == reply_id, "land reply id mismatch");
        match reply.state {
            State::Done | State::Accepted => {
                land.state = Standing::Queued;
                // Another request can have made the entry first.
                let changed = match listed(hub, &task, c).await? {
                    Some(Entry {
                        request,
                        task: None,
                    }) => land.adopt(request, &j.row.routing.heard),
                    _ => false,
                };
                put(hub, j, &land, rev).await?;
                Ok(changed)
            }
            // It answers an earlier try. The one just sent can still be taken.
            State::Refused if late(&reply) => {
                bail!("an earlier try of the land ask came late: waiting for this one")
            }
            State::Refused => {
                let reason = reply.reason.unwrap_or_default();
                let reason = crate::redact::single_line(&reason, tuning.lander_text_bytes);
                land.denied(ask, trigger, reason);
                put(hub, j, &land, rev).await?;
                Ok(true)
            }
        }
    }
}

impl Land {
    /// Whether one of these drops of the head's entries ends the step. An
    /// entry that was made after the drop stands, and so does the step in it.
    fn dropped_by(&self, drops: &BTreeSet<String>, listed: Option<&Entry>) -> bool {
        if drops.is_empty() || !self.open() {
            return false;
        }
        match listed {
            Some(e) if drops.contains(&e.request) => true,
            Some(e) if e.task.is_none() && self.prior.as_ref() != Some(&e.request) => false,
            _ => self.entry.is_none(),
        }
    }

    /// Take in the entry that the lander's queue shows for this head. `None`
    /// if it is known, or is the ended one that has yet to leave. True if it
    /// can change the route.
    fn meet(&mut self, e: &Entry, ask: &Ask<'_>, trigger: u64, heard: &Heard) -> Option<bool> {
        let asking = matches!(self.state, Standing::Asking);
        if let Some(other) = &e.task {
            return asking.then(|| {
                let reason = format!("the lander's queue holds this head for {other}");
                self.denied(ask, trigger, reason);
                true
            });
        }
        let known = if asking { &self.prior } else { &self.entry };
        (known.as_ref() != Some(&e.request)).then(|| self.adopt(e.request.clone(), heard))
    }

    /// The step stands in this entry of the lander's queue. True if a status
    /// that came before says something new of the review.
    fn adopt(&mut self, request: String, heard: &Heard) -> bool {
        let said = heard.get(&request);
        self.state = Standing::Queued;
        self.entry = Some(request);
        let before = (self.denied_at, self.wrote.len(), self.status.1.clone());
        if let Some(a) = said.filter(|a| a.seq > self.status.0) {
            self.answered(a);
        }
        before != (self.denied_at, self.wrote.len(), self.status.1.clone())
    }

    fn denied(&mut self, ask: &Ask<'_>, trigger: u64, reason: String) {
        self.state = Standing::Denied {
            seq: trigger.max(ask.evidence),
            main: ask.main.map(str::to_owned),
            reason,
        };
    }
}

/// How long the lander can take an ask. It is longer than the day in which the
/// hub takes an id sent again for a repeat: a retry is then either a repeat of
/// an ask that is still good or a good one itself (#3310). The lander judges
/// the change when it takes the ask, so an old one lands nothing unproved.
const ASK_LASTS: chrono::Duration = chrono::Duration::days(14);

/// The kit refuses a late try with this reason and keeps the reply for a day.
/// It still gives the lander a later try of the same id (#3036), so the reply
/// is no proof that the ask is dead.
const LATE: &str = "late: received after its until";

fn late(reply: &Reply) -> bool {
    reply.reason.as_deref() == Some(LATE)
}

/// Every request rests on the rules and the row that were judged.
async fn unchanged(hub: &dyn Hub, rules: Revision, rev: Revision) -> Result<()> {
    let at = async |key| Ok::<_, anyhow::Error>(hub.doc_get(key).await?.map(|d| d.revision));
    ensure!(
        at(RULES).await? == Some(rules) && at(KEY).await? == Some(rev),
        "landing inputs changed"
    );
    Ok(())
}

async fn put(hub: &dyn Hub, j: &mut Journal, land: &Land, rev: Revision) -> Result<Revision> {
    // Our own request belongs to this visit, however old its trigger is.
    let at = land.trigger.max(land.visit);
    j.row.refusals.asked(&land.request, at);
    j.row.routing.land = Some(land.clone());
    j.save(hub, Some(rev)).await
}

/// What the lander's queue holds for this exact change.
struct Entry {
    request: String,
    /// The task it was asked for, as REPO#N, if that is not ours.
    task: Option<String>,
}

async fn listed(hub: &dyn Hub, task: &Task, c: &Candidate) -> Result<Option<Entry>> {
    let key = format!(
        "doc.lander.queue.{}",
        hgl_ai_kit::key_token(&task.repo).map_err(anyhow::Error::msg)?
    );
    let Some(doc) = hub.doc_get(&key).await? else {
        return Ok(None);
    };
    ensure!(
        crate::schema::accepts("doc.lander.queue.v1", &doc.value) && doc.value["repo"] == task.repo,
        "unreadable lander queue"
    );
    let asks = doc.value["asks"].as_array().into_iter().flatten();
    let mut asks = asks.filter(|a| a["pr"] == c.pr && a["head"] == c.head);
    let Some(ask) = asks.next() else {
        return Ok(None);
    };
    ensure!(ask["repo"] == task.repo, "unreadable lander queue");
    // The lander leaves the task out where the PR is its own.
    let issue = ask["issue"].as_u64().unwrap_or(c.pr);
    Ok(ask["request"].as_str().map(|request| Entry {
        request: request.into(),
        task: (issue != task.issue).then(|| format!("{}#{issue}", task.repo)),
    }))
}
