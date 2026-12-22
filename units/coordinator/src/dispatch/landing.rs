//! One land ask per change, from candidates.rs and routing.rs. The lander's
//! queue holds the asks and only its typed answers end one. Save the step
//! and its request before asking. A retry asks again under the same id.
use super::routing::published;
use super::*;
use crate::{
    Candidate,
    lander::{Answer as Said, Review, What},
    proof::Checked,
    refusal::Refusal,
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
    visit: u64,
    pr: u64,
    head: String,
    revision: Revision,
    reason: String,
    supersedes: Option<String>,
    // The step's one request. The hub delivers an id once and keeps its
    // reply, so a lost reply is asked for again under the same id.
    request: String,
    // When the first wait for that reply ends, in seconds. The lander takes
    // nothing in from a request that it reads later than this.
    until: i64,
    // The request that made the lander's entry. An ask for a listed head
    // changes the entry and keeps its first request.
    entry: Option<String>,
    // The entry before a renewal: a drop can still name it.
    prior: Option<String>,
    // Evidence through this place did not give the lander its review.
    denied_at: u64,
    // Families that wrote the change, by the lander's chain of turns.
    wrote: BTreeSet<String>,
    // The newest status, and the head at which it finds that chain broken.
    status: (u64, Option<String>),
    // The watcher reported the gate as not run. The next step then asks
    // again, although the lander's queue still lists the change.
    again: bool,
    renews: bool,
    state: Standing,
}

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

    fn covers(&self, pr: u64, head: &str, visit: u64) -> bool {
        self.pr == pr && self.head == head && self.visit == visit
    }

    /// Whether this request made the step's ask or the entry it stands in.
    fn names(&self, request: Option<&str>) -> bool {
        request.is_some_and(|r| r == self.request || Some(r) == self.entry.as_deref())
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
            What::Dropped
                if (own || a.request.is_some() && a.request == self.prior)
                    && !matches!(self.state, Standing::Landed(_) | Standing::Closed(_)) =>
            {
                self.state = Standing::Dropped;
                self.again = false;
            }
            // The watcher names the change alone, so an older step's report
            // is told by its place.
            What::NotRun if a.seq > self.trigger => {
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
            // Only the watcher's report renews a gate that was not run.
            Standing::Queued => self.again,
            Standing::Refused(r) if r.failure == "build_not_run" => self.again,
            // Only a new head mends an author's fault.
            Standing::Refused(r) if r.fault().is_some() => false,
            Standing::Refused(r) if waits(r) => {
                moved(&r.main) || (r.failure == "review" && evidence > r.seq)
            }
            Standing::Refused(r) => evidence > r.seq,
            Standing::Denied { seq, main, .. } => evidence > *seq || moved(main),
            // The operator's word holds for this head.
            Standing::Dropped => false,
            Standing::Asking | Standing::Landed(_) | Standing::Closed(_) => false,
        }
    }

    fn stands(&self, ask: &Ask<'_>, visit: u64) -> bool {
        self.covers(ask.change.pr, &ask.change.head, visit) && !self.renewed(ask.evidence, ask.main)
    }

    /// An ask that no evidence, watcher or author will move on.
    fn attention(&self) -> Option<String> {
        match &self.state {
            Standing::Queued => self.status.1.as_ref().map(|at| {
                format!("the lander cannot tell who wrote the change: its turns break at {at}")
            }),
            Standing::Denied { reason, .. } => Some(format!("land ask not taken: {reason}")),
            Standing::Refused(r)
                if r.failure != "build_not_run" && r.fault().is_none() && !waits(r) =>
            {
                Some(format!(
                    "land refused ({} {}): {}",
                    r.failure, r.kind, r.line
                ))
            }
            _ => None,
        }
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

    /// The operator's drop, as the decision in force at this head.
    fn withdrawn(&self, t: &Task) -> Draft {
        let reason = "the operator dropped the land ask: it waits for a new head";
        let id = format!("drop-{}", self.id);
        let mut event = self.event(t, &id, "land-dropped", ["park", "not-acted", reason]);
        event.body["supersedes"] = json!(self.id);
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

/// Another landing or a moved `main` ends this wait. Without the `main`
/// that the lander saw, no move can be told.
fn waits(r: &Refusal) -> bool {
    r.main.is_some() && (matches!(r.kind.as_str(), "WAIT" | "BEHIND") || r.failure == "stacked")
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
    pub(super) fn answered(&mut self, a: Said) {
        if let Some(land) = &mut self.land {
            land.answered(&a);
        }
        let newest = self.heard.as_ref().is_none_or(|h| a.seq > h.seq);
        if matches!(a.what, What::Status(_)) && newest {
            self.heard = Some(a);
        }
    }

    /// The families that wrote this head by the lander's account.
    pub(super) fn wrote(&self, c: &Candidate, visit: u64) -> BTreeSet<String> {
        let land = self.land.as_ref();
        land.filter(|l| l.covers(c.pr, &c.head, visit))
            .map_or_else(BTreeSet::new, |l| l.wrote.clone())
    }

    /// Receipts through this place cannot stand on a possible carry.
    pub(super) fn denied(&self, c: &Candidate, visit: u64) -> u64 {
        self.land
            .as_ref()
            .filter(|l| l.covers(c.pr, &c.head, visit))
            .map_or(0, |l| l.denied_at)
    }

    /// Why the change waits for the controller, when no step can renew it.
    pub(super) fn attention(&self, ask: &Ask<'_>, visit: u64) -> Option<String> {
        self.land
            .as_ref()
            .filter(|l| l.stands(ask, visit))?
            .attention()
    }
}

impl Dispatch {
    /// Record an operator's drop once, whatever else the change waits for.
    pub(super) async fn show_drop(&self, hub: &dyn Hub, row: &Row) -> Result<()> {
        if let Some(land) = &row.routing.land
            && matches!(land.state, Standing::Dropped)
        {
            let event = land.withdrawn(&row.task);
            if published(hub, &event, None).await?.is_none() {
                hub.publish(event).await?;
            }
        }
        Ok(())
    }

    /// Take the change's one ask as far as the lander's record allows. True
    /// if the lander refused the request itself, which nothing else reports.
    pub(super) async fn land(
        &self,
        hub: &dyn Hub,
        j: &mut Journal,
        mut rev: Revision,
        trigger: u64,
        ask: &Ask<'_>,
    ) -> Result<bool> {
        let (task, c) = (j.row.task.clone(), ask.change);
        let visit = j.row.review.visit_id();
        // The lander's record comes before our memory of what we asked.
        let entry = listed(hub, &task, c).await?;
        let mut land = match &j.row.routing.land {
            Some(l) if l.stands(ask, visit) => l.clone(),
            // Its ask has left the queue. An operator's drop leaves the queue
            // before its event is out, so wait for the event that says why.
            Some(l)
                if l.covers(c.pr, &c.head, visit)
                    && matches!(l.state, Standing::Queued)
                    && entry.is_none() =>
            {
                return Ok(false);
            }
            old => {
                let supersedes = match old {
                    Some(l) if hub.fetch(&l.id).await?.is_some() => Some(l.id.clone()),
                    Some(l) => l.supersedes.clone(),
                    None => None,
                };
                let same = old.as_ref().filter(|l| l.covers(c.pr, &c.head, visit));
                let next = Land {
                    id: format!("land-{trigger}-{}-{}", rev.0, crate::review::scope(&task)),
                    trigger,
                    visit,
                    pr: c.pr,
                    head: c.head.clone(),
                    revision: ask.rules,
                    reason: format!("Ready at {}, tier {}", c.ready_at, c.assessment.tier),
                    supersedes,
                    request: new_id(),
                    until: 0,
                    entry: None,
                    prior: same.map(|l| l.entry.clone().unwrap_or_else(|| l.request.clone())),
                    denied_at: j.row.routing.denied(c, visit),
                    wrote: j.row.routing.wrote(c, visit),
                    status: (0, None),
                    renews: same.is_some_and(|l| l.again),
                    again: false,
                    state: Standing::Asking,
                };
                rev = put(hub, j, &next, rev).await?;
                next
            }
        };
        if !land.open() {
            return Ok(false);
        }
        let asking = matches!(land.state, Standing::Asking);
        if let Some(Entry { task: Some(n), .. }) = &entry
            && asking
        {
            let reason = format!("the lander's queue holds this head for {}#{n}", task.repo);
            land.denied(ask, trigger, reason);
            put(hub, j, &land, rev).await?;
            return Ok(true);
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
        if !asking {
            if let Some(Entry {
                request,
                task: None,
            }) = entry
                && land.entry.as_ref() != Some(&request)
            {
                land.adopt(request, j.row.routing.heard.as_ref());
                put(hub, j, &land, rev).await?;
            }
            return Ok(false);
        }
        // A gate that was not run needs our own ask, although an entry stands.
        if let Some(Entry { request, .. }) = entry
            && (!land.renews || request == land.request)
        {
            land.adopt(request, j.row.routing.heard.as_ref());
            put(hub, j, &land, rev).await?;
            return Ok(false);
        }
        let tuning = self.tuning.get();
        let wait = std::time::Duration::from_secs(tuning.land_ask_seconds as u64);
        let until = hub.clock().now() + wait;
        if land.until == 0 {
            // The envelope carries a whole second, never an earlier one.
            land.until = until.timestamp() + i64::from(until.timestamp_subsec_nanos() > 0);
            rev = put(hub, j, &land, rev).await?;
        }
        unchanged(hub, ask.rules, rev).await?;
        let Answer::Reply(answer) = hub.request(land.ask(&task), until).await? else {
            bail!("land ask unanswered")
        };
        let (reply_id, reply) = Reply::of(&answer.body).context("invalid lander reply")?;
        ensure!(land.request == reply_id, "land reply id mismatch");
        match reply.state {
            State::Done | State::Accepted => {
                land.state = Standing::Queued;
                // The entry can be the one that this ask renewed.
                if let Some(Entry {
                    request,
                    task: None,
                }) = listed(hub, &task, c).await?
                {
                    land.adopt(request, j.row.routing.heard.as_ref());
                }
                put(hub, j, &land, rev).await?;
                Ok(false)
            }
            // The one delivery came too late to be read, so nothing was
            // asked under this id. Its reply stays, so take a new one.
            State::Refused if answer.env.time.timestamp() >= land.until => {
                land.request = new_id();
                land.until = 0;
                put(hub, j, &land, rev).await?;
                bail!("land ask answered late")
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
    /// The step stands in this entry of the lander's queue.
    fn adopt(&mut self, request: String, heard: Option<&Said>) {
        self.state = Standing::Queued;
        self.entry = Some(request);
        if let Some(a) = heard.filter(|a| a.seq > self.status.0) {
            self.answered(a);
        }
    }

    fn denied(&mut self, ask: &Ask<'_>, trigger: u64, reason: String) {
        self.state = Standing::Denied {
            seq: trigger.max(ask.evidence),
            main: ask.main.map(str::to_owned),
            reason,
        };
    }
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
    let at = land.trigger.max(j.row.review.ready_after() + 1);
    j.row.refusals.asked(&land.request, at);
    j.row.routing.land = Some(land.clone());
    j.save(hub, Some(rev)).await
}

/// What the lander's queue holds for this exact change.
struct Entry {
    request: String,
    /// The task it was asked for, if that is not ours.
    task: Option<u64>,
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
        task: (issue != task.issue).then_some(issue),
    }))
}
