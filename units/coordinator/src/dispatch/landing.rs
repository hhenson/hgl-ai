//! One land ask per change, from candidates.rs and routing.rs. The lander's
//! queue holds the asks and only its typed answers end one. Save the step
//! before asking. Each attempt is a new request under the same step.
use super::routing::published;
use super::*;
use crate::{
    Candidate,
    lander::{Answer as Said, What},
    proof::Checked,
    refusal::Refusal,
    review_judge::judge,
    review_policy::PolicyDoc,
    tuning::Tuning,
};
use hgl_ai_kit::{About, Draft, hub::new_id};
use serde_json::json;

/// The coordinator's own marker. Every event before it has been folded once
/// it is delivered, so an ask absent from the queue has no answer to come.
pub(crate) const RECHECK: &str = "land-recheck";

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
    // The latest request written, or the one the lander's queue names.
    request: Option<String>,
    // Evidence through this place did not give the lander its review.
    denied_at: u64,
    // The watcher reported the gate as not run. The next step then asks
    // again, although the lander's queue still lists the change.
    again: bool,
    renews: bool,
    state: Standing,
}

#[derive(Clone, Serialize, Deserialize)]
enum Standing {
    /// An ask is due, or was written without a known answer.
    Asking,
    Queued,
    Checking {
        marker: String,
        passed: bool,
    },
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
        matches!(
            self.state,
            Standing::Asking | Standing::Queued | Standing::Checking { .. }
        )
    }

    fn covers(&self, pr: u64, head: &str, visit: u64) -> bool {
        self.pr == pr && self.head == head && self.visit == visit
    }

    /// An answer to an earlier step at this head precedes this trigger.
    fn answers(&self, pr: u64, head: Option<&str>, seq: u64) -> bool {
        self.pr == pr && head == Some(self.head.as_str()) && seq > self.trigger
    }

    pub(super) fn answered(&mut self, a: &Said) {
        if !self.answers(a.pr, a.head.as_deref(), a.seq) {
            return;
        }
        let open = self.open();
        match a.what {
            What::Status { review_missing } if open => {
                self.state = Standing::Queued;
                if review_missing {
                    self.denied_at = self.denied_at.max(a.seq);
                }
            }
            What::Dropped if open => self.state = Standing::Dropped,
            What::NotRun => {
                self.again |= match &self.state {
                    Standing::Refused(r) => r.failure == "build_not_run",
                    _ => open,
                }
            }
            _ => (),
        }
    }

    pub(super) fn refused(&mut self, r: &Refusal) {
        if !self.open() || !self.answers(r.pr, Some(&r.head), r.seq) {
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

    pub(super) fn rechecked(&mut self, id: &str) {
        if let Standing::Checking { marker, passed } = &mut self.state
            && marker == id
        {
            *passed = true;
        }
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
        self.again
            || match &self.state {
                Standing::Denied { seq, main, .. } => evidence > *seq || moved(main),
                // Only the watcher's report renews a gate that was not run,
                // and only a new head an author's fault.
                Standing::Refused(r) if r.failure == "build_not_run" || r.fault().is_some() => {
                    false
                }
                Standing::Refused(r) => evidence > r.seq || (waits(r) && moved(&r.main)),
                _ => false,
            }
    }

    fn stands(&self, ask: &Ask<'_>, visit: u64) -> bool {
        self.covers(ask.change.pr, &ask.change.head, visit) && !self.renewed(ask.evidence, ask.main)
    }

    /// An ended ask that no evidence, watcher or author will renew.
    fn attention(&self) -> Option<String> {
        match &self.state {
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
        if rule != RECHECK
            && let Some(old) = &self.supersedes
        {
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

    fn recheck(&self, t: &Task, marker: &str) -> Draft {
        let reason = "the lander's queue does not list the ask";
        self.event(t, marker, RECHECK, ["again", "not-acted", reason])
    }

    /// The operator's drop, as the decision in force at this head.
    fn withdrawn(&self, t: &Task) -> Draft {
        let reason = "the operator dropped the land ask: it waits for a new head";
        let id = format!("drop-{}", self.id);
        let mut event = self.event(t, &id, "land-dropped", ["park", "not-acted", reason]);
        event.body["supersedes"] = json!(self.id);
        event
    }

    fn ask(&self, t: &Task, id: &str) -> Draft {
        Draft::new("req.lander.land", json!({}))
            .id(id)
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
        _ if facts.conflict => false,
        Some(doc) => judge(Ok(doc), &facts.change, &facts.receipts, tuning).holds(),
        None => !facts.open_finding,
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

    /// Take the change's one ask as far as the lander's record allows.
    pub(super) async fn land(
        &self,
        hub: &dyn Hub,
        j: &mut Journal,
        mut rev: Revision,
        trigger: u64,
        ask: &Ask<'_>,
    ) -> Result<()> {
        let (task, c) = (j.row.task.clone(), ask.change);
        let visit = j.row.review.ready_after();
        let place = |rev: Revision| format!("{trigger}-{}-{}", rev.0, crate::review::scope(&task));
        let mut land = match &j.row.routing.land {
            Some(l) if l.stands(ask, visit) => l.clone(),
            old => {
                let supersedes = match old {
                    Some(l) if hub.fetch(&l.id).await?.is_some() => Some(l.id.clone()),
                    Some(l) => l.supersedes.clone(),
                    None => None,
                };
                let next = Land {
                    id: format!("land-{}", place(rev)),
                    trigger,
                    visit,
                    pr: c.pr,
                    head: c.head.clone(),
                    revision: ask.rules,
                    reason: format!("Ready at {}, tier {}", c.ready_at, c.assessment.tier),
                    supersedes,
                    request: None,
                    denied_at: j.row.routing.denied(c, visit),
                    renews: old.as_ref().is_some_and(|l| l.again),
                    again: false,
                    state: Standing::Asking,
                };
                rev = put(hub, j, &next, rev).await?;
                next
            }
        };
        if !land.open() {
            return Ok(());
        }
        if published(hub, &land.decision(&task), None).await?.is_none() {
            // An unpublished step can stand under the new rules.
            if land.revision != ask.rules {
                land.revision = ask.rules;
                rev = put(hub, j, &land, rev).await?;
            }
            ensure!(
                hub.doc_get(RULES)
                    .await?
                    .is_some_and(|d| d.revision == ask.rules)
                    && hub.doc_get(KEY).await?.is_some_and(|d| d.revision == rev),
                "landing inputs changed"
            );
            hub.publish(land.decision(&task)).await?;
        }
        // The lander's record comes before our memory of what we asked.
        let entry = listed(hub, &task.repo, c.pr, &c.head).await?;
        let asking = matches!(land.state, Standing::Asking);
        match (entry, &land.state) {
            // A not-run gate needs a new ask, although the entry stands.
            (Some(_), _) if land.renews && asking => (),
            (Some(request), state) => {
                if !matches!(state, Standing::Queued) || land.request.as_ref() != Some(&request) {
                    land.request = Some(request);
                    land.state = Standing::Queued;
                    put(hub, j, &land, rev).await?;
                }
                return Ok(());
            }
            (None, Standing::Checking { passed: true, .. }) => (),
            (None, Standing::Checking { marker, .. }) => {
                let event = land.recheck(&task, marker);
                if published(hub, &event, None).await?.is_none() {
                    hub.publish(event).await?;
                }
                return Ok(());
            }
            // An answer to the earlier request may still wait in EVT.
            (None, _) if land.request.is_some() => {
                let marker = format!("land-check-{}", place(rev));
                let event = land.recheck(&task, &marker);
                land.state = Standing::Checking {
                    marker,
                    passed: false,
                };
                put(hub, j, &land, rev).await?;
                hub.publish(event).await?;
                return Ok(());
            }
            (None, _) => (),
        }
        let id = new_id();
        land.request = Some(id.clone());
        land.state = Standing::Asking;
        rev = put(hub, j, &land, rev).await?;
        let tuning = self.tuning.get();
        let wait = std::time::Duration::from_secs(tuning.land_ask_seconds as u64);
        let until = hub.clock().now() + wait;
        let Answer::Reply(answer) = hub.request(land.ask(&task, &id), until).await? else {
            bail!("land ask unanswered")
        };
        let (reply_id, reply) = Reply::of(&answer.body).context("invalid lander reply")?;
        ensure!(id == reply_id, "land reply id mismatch");
        land.state = match reply.state {
            State::Done | State::Accepted => Standing::Queued,
            // A request refused as late says nothing of an earlier copy.
            State::Refused if hub.clock().now() >= until => bail!("land ask answered late"),
            State::Refused => Standing::Denied {
                seq: trigger,
                main: ask.main.map(str::to_owned),
                reason: crate::redact::single_line(
                    &reply.reason.unwrap_or_default(),
                    tuning.lander_text_bytes,
                ),
            },
        };
        put(hub, j, &land, rev).await?;
        Ok(())
    }
}

async fn put(hub: &dyn Hub, j: &mut Journal, land: &Land, rev: Revision) -> Result<Revision> {
    j.row.routing.land = Some(land.clone());
    j.save(hub, Some(rev)).await
}

/// The request that the lander's queue names for this exact change.
async fn listed(hub: &dyn Hub, repo: &str, pr: u64, head: &str) -> Result<Option<String>> {
    let key = format!(
        "doc.lander.queue.{}",
        hgl_ai_kit::key_token(repo).map_err(anyhow::Error::msg)?
    );
    let Some(doc) = hub.doc_get(&key).await? else {
        return Ok(None);
    };
    ensure!(
        crate::schema::accepts("doc.lander.queue.v1", &doc.value) && doc.value["repo"] == repo,
        "unreadable lander queue"
    );
    Ok(doc.value["asks"]
        .as_array()
        .into_iter()
        .flatten()
        .find(|a| a["pr"] == pr && a["head"] == head)
        .and_then(|a| a["request"].as_str())
        .map(str::to_owned))
}
