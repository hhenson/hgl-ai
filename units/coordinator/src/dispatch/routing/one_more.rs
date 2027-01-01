//! `req.coordinator.again` (#3683): the controller gives a worker that stands
//! still one more turn, in answer to its escalation (report.rs). The worker
//! stays in the binding that it has, and gets one such turn at one head. After
//! that the owner decides.
//!
//! The turn is a step of the task like the operator's (step.rs), with IDs made
//! from the request. It is saved as given before anything goes out.
use super::failed::not_run;
use super::quota::took_notes_after;
use super::report::{Decides, WORKER_RULES};
use super::*;
use crate::{
    dispatch::step::{Stepped, at_rest, held},
    events::AskedBy,
};
use hgl_ai_kit::{Time, hub::is_host};

/// Why an escalation can be answered no more.
pub(in crate::dispatch) const GONE: &str = "the escalation does not stand: a later turn of its \
     worker has started, or it is of no implementor and no reviewer with a request";

/// A worker that stands still, as its escalation left it.
#[derive(Clone, Serialize, Deserialize)]
struct Stall {
    /// The escalation's ID.
    id: String,
    /// The EVT place of the event that it tells of.
    trigger: u64,
    /// The EVT that this place is of.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    trigger_in: Option<Origin>,
    worker: Worker,
    /// The number of the binding that the worker had.
    binding: u64,
    /// The turn that it is of, if the bridge showed it.
    turn: Option<String>,
    /// The review request that the reviewer had.
    order: Option<String>,
}

/// One turn that the controller gave.
#[derive(Clone, Serialize, Deserialize)]
struct Given {
    request: String,
    escalation: String,
    decision: String,
    role: String,
    /// The worker's head then. None if it could not be read.
    head: Option<String>,
}

#[derive(Default, Serialize, Deserialize)]
pub(in crate::dispatch) struct OneMore {
    /// Kept until the worker's next turn starts.
    stalls: Vec<Stall>,
    given: Vec<Given>,
    /// The implementor's last known head, and the EVT place that stated or
    /// ended its turn.
    head: Option<String>,
    head_at: u64,
    /// The EVT that this place is of.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    head_in: Option<Origin>,
    /// The implementor's last turn that could write, and the EVT place that
    /// showed it, also where it stated no head. A round end alone and a turn
    /// that was not prepared write nothing. None in a row from before this was
    /// kept.
    turn: Option<(u64, String)>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    turn_in: Option<Origin>,
    /// The newest EVT place of a `started` turn of the implementor.
    #[serde(default)]
    started_at: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    started_in: Option<Origin>,
}

impl OneMore {
    fn head_place(&self) -> At {
        At {
            seq: self.head_at,
            origin: self.head_in,
        }
    }

    fn turn_place(&self) -> At {
        At {
            seq: self.turn.as_ref().map_or(0, |(at, _)| *at),
            origin: self.turn_in,
        }
    }

    fn started_place(&self) -> At {
        At {
            seq: self.started_at,
            origin: self.started_in,
        }
    }

    /// Find the EVT of each place that an earlier version saved without it, as
    /// far as can be told.
    pub(in crate::dispatch) async fn date(
        &mut self,
        hub: &dyn Hub,
        saved: Option<Time>,
    ) -> Result<()> {
        let turn = self.turn_place().seq;
        let mut places = vec![
            (self.head_at, &mut self.head_in),
            (turn, &mut self.turn_in),
            (self.started_at, &mut self.started_in),
        ];
        for s in &mut self.stalls {
            places.push((s.trigger, &mut s.trigger_in));
        }
        for (at, origin) in places {
            if at > 0 && origin.is_none() {
                *origin = Origin::left(hub, at, saved).await?;
            }
        }
        Ok(())
    }

    /// Take in a turn of one of the task's workers.
    pub(super) fn observe(&mut self, task: &Task, m: &Message, at: At) {
        let b = &m.body;
        if m.env.kind != "evt.bridge.turn" {
            return;
        }
        let implementor = b["seat"] == json!(task.worker("impl").seat());
        // The round end of an earlier turn can be stated once a later one has
        // moved on: its head is not the worker's any more.
        let done = b["phase"] == "round-end-done";
        let last = self.turn.as_ref();
        if implementor && done && last.is_some_and(|(_, turn)| b["id"] != turn.as_str()) {
            return;
        }
        if implementor
            && b["can_write"] == true
            && at.newer(&self.turn_place())
            && let Some(turn) = b["id"].as_str()
        {
            self.turn = Some((at.seq, turn.to_owned()));
            self.turn_in = at.origin;
        }
        let newer = implementor && at.newer(&self.head_place());
        if newer {
            // Where the turn before it ended: the head of a turn that was given
            // while that could not be read.
            let known = b["start_head"].as_str().or_else(|| b["end_head"].as_str());
            if let Some(known) = known {
                let unread = |g: &&mut Given| g.role == "impl" && g.head.is_none();
                for g in self.given.iter_mut().filter(unread) {
                    g.head = Some(known.to_owned());
                }
            }
        }
        match b["phase"].as_str() {
            // A round end that runs alone takes up no note, and the worker
            // still stands.
            Some("started") => {
                if b["notes"].as_array().is_some_and(|n| !n.is_empty()) {
                    self.stalls.retain(|s| {
                        let later = At::of(s.trigger, s.trigger_in).newer(&at);
                        later || json!(s.worker.seat()) != b["seat"]
                    });
                }
                if implementor && at.newer(&self.started_place()) {
                    (self.started_at, self.started_in) = (at.seq, at.origin);
                }
                if newer && let Some(head) = b["start_head"].as_str() {
                    (self.head_at, self.head_in) = (at.seq, at.origin);
                    self.head = Some(head.to_owned());
                }
            }
            // A turn that states no `end_head` leaves any head already known in
            // place, also against its own `start_head`: its round end can have
            // been stated before it. One that was not prepared moves nothing.
            Some("ended" | "failed" | "round-end-done")
                if newer && !(not_run(b) && b["end_head"].is_null()) =>
            {
                (self.head_at, self.head_in) = (at.seq, at.origin);
                if let Some(head) = b["end_head"].as_str() {
                    self.head = Some(head.to_owned());
                } else if self.head.is_none() {
                    self.head = b["start_head"].as_str().map(str::to_owned);
                }
            }
            _ => (),
        }
    }

    /// Whether this worker had such a turn at this head. One that cannot be
    /// read counts as the same.
    fn used(&self, role: &str, head: Option<&str>) -> bool {
        self.given.iter().any(|g| {
            let other = g.head.as_deref().zip(head).is_some_and(|(a, b)| a != b);
            g.role == role && !other
        })
    }

    /// Whether what a worker says at this place, in a turn that is not over, is
    /// judged only once that turn's end gives its head.
    pub(super) fn waits_for_head(&self, worker: &Worker, at: At) -> bool {
        let given = self.given.iter().any(|g| g.role == worker.role);
        worker.role == "impl" && given && at.newer(&self.head_place())
    }

    /// The decision of the first turn given that this picks.
    fn decision(&self, picks: impl Fn(&Given) -> bool) -> Option<String> {
        let found = self.given.iter().find(|g| picks(g))?;
        Some(found.decision.clone())
    }

    /// Whether what this step answers still stands. An operator's answers
    /// nothing.
    pub(in crate::dispatch) fn stands(&self, asked: &AskedBy) -> bool {
        let answers = asked.supersedes.as_ref();
        asked.seat.is_none() || self.stalls.iter().any(|s| Some(&s.id) == answers)
    }

    /// The turn of this request did not go out.
    pub(in crate::dispatch) fn take_back(&mut self, request: &str) {
        self.given.retain(|g| g.request != request);
    }

    /// Whether the implementor started a turn after this place, by this row's
    /// recorded start or by an open writing turn from an older row.
    pub(super) fn impl_started_after(
        &self,
        place: At,
        has_ended: impl FnOnce(&str) -> bool,
    ) -> bool {
        if self.started_place().newer(&place) {
            return true;
        }
        let later = self.turn_place().newer(&place);
        self.turn
            .as_ref()
            .is_some_and(|(_, id)| later && !has_ended(id))
    }
}

impl Row {
    /// Where this turn of the implementor left its head. One that was not
    /// prepared can state none: it is still where the turn before it ended.
    pub(super) fn end_head<'a>(&'a self, b: &'a Value) -> Option<&'a str> {
        let stated = b["end_head"].as_str();
        if stated.is_none() && not_run(b) {
            return self.one_more.head.as_deref();
        }
        stated
    }

    /// The head that this worker works at now, as far as it is known.
    pub(super) fn head_of(&self, worker: &Worker) -> Option<&str> {
        if crate::worker::review(&worker.role) {
            return self
                .requests_of(worker)
                .next()
                .map(|o| o.intent.head.as_str());
        }
        self.one_more.head.as_deref()
    }

    /// Keep that this worker stands still, and say who decides what is next.
    /// The controller gives no turn while the repository is not `served`. `told`
    /// is the ID of what is told of it, and the place of its event.
    pub(super) fn stalled(
        &mut self,
        told: (String, At),
        worker: &Worker,
        (binding, turn): (u64, Option<String>),
        to: Option<Seat>,
        served: bool,
    ) -> Decides {
        if self.one_more.used(&worker.role, self.head_of(worker)) {
            return Decides::Owner;
        }
        let Some(to) = to else {
            return Decides::Control(None);
        };
        let order = self.requests_of(worker).next().map(|o| o.id.clone());
        // Nothing can be asked again of a helper, or without a request.
        if worker.role != "impl" && order.is_none() {
            return Decides::Control(Some(to));
        }
        // The same words again stand under the escalation that told them first.
        self.one_more.stalls.retain(|s| s.id != told.0);
        self.one_more.stalls.push(Stall {
            id: told.0,
            trigger: told.1.seq,
            trigger_in: told.1.origin,
            worker: worker.clone(),
            binding,
            turn,
            order,
        });
        if served {
            Decides::Again(to)
        } else {
            Decides::Control(Some(to))
        }
    }
}

/// What the controller asks for.
struct Ask {
    request: String,
    task: Task,
    seat: Seat,
    escalation: String,
    reason: String,
}

fn read(m: &Message) -> Result<Ask, String> {
    if m.env.kind != "req.coordinator.again" {
        return Err(format!("{} is not a request of this unit", m.env.kind));
    }
    if m.env.v != 1 || !crate::schema::accepts("req.coordinator.again.v1", &m.body) {
        return Err("not a req.coordinator.again.v1".into());
    }
    let about = m.env.about.clone().unwrap_or_default();
    let (Some(repo), Some(issue)) = (about.repo, about.issue) else {
        return Err("it names no task".into());
    };
    let task = Task { repo, issue };
    let seat = m.env.from_seat().filter(|seat| match seat {
        Seat::Control { .. } => true,
        Seat::Topic { repo, issue, .. } => *repo == task.repo && *issue == task.issue,
        Seat::Worker { .. } => false,
    });
    let bridge = m.env.sender.strip_prefix("bridge.").is_some_and(is_host);
    let Some(seat) = seat.filter(|_| bridge && m.env.role.as_deref() == Some("controller")) else {
        return Err("only the controller gives a worker one more turn".into());
    };
    let text = |k: &str| m.body[k].as_str().unwrap_or_default().to_owned();
    let reason = text("reason");
    if reason.trim().is_empty() {
        return Err("it gives no reason".into());
    }
    Ok(Ask {
        request: m.env.id.clone(),
        task,
        seat,
        escalation: text("escalation"),
        reason,
    })
}

/// Why this escalation is none that the controller can answer, by its record.
async fn unanswerable(hub: &dyn Hub, ask: &Ask) -> Result<Option<String>> {
    let id = &ask.escalation;
    let found = hub.fetch(id).await?.filter(|e| {
        e.env.sender == hub.identity()
            && e.env.kind == "evt.coordinator.decision"
            && e.body["action"] == "escalate"
    });
    let Some(e) = found else {
        return Ok(Some(format!("there is no escalation {id}")));
    };
    let about = e.env.about.unwrap_or_default();
    if about.repo.as_ref() != Some(&ask.task.repo) || about.issue != Some(ask.task.issue) {
        return Ok(Some(format!("the escalation {id} is of another task")));
    }
    let rule = e.body["rule"].as_str().unwrap_or_default();
    if !WORKER_RULES.contains(&rule) {
        return Ok(Some(format!(
            "its rule is {rule}: one more turn is for a worker that is idle, failed or blocked"
        )));
    }
    if e.body["state"] != "applied" || !e.body["to"].is_string() {
        return Ok(Some("it went to no controller: the owner decides".into()));
    }
    Ok(None)
}

impl Handling<'_> {
    /// The kit takes one answer, for good. So try again here while the outcome
    /// is not known, and leave the rest to the row, as for an operator's step.
    pub(in crate::dispatch) async fn take_again(&self, hub: &dyn Hub, m: &Message) -> Reply {
        let ask = match read(m) {
            Ok(ask) => ask,
            Err(why) => return Reply::refused(why),
        };
        if let Some(why) = self.not_served(&ask.task) {
            return Reply::refused(why);
        }
        let tuning = self.tuning.get();
        let mut last = None;
        for _ in 0..tuning.step_tries {
            self.reading.end();
            match Box::pin(self.one_more(hub, &ask)).await {
                Ok(Ok((decision, before))) => {
                    return Reply {
                        value: Some(json!({"id":decision})),
                        repeated: before,
                        ..Reply::accepted()
                    };
                }
                Ok(Err(why)) => {
                    return Reply::refused(single_line(&why, tuning.escalation_bytes));
                }
                Err(e) => last = Some(e),
            }
        }
        let last = last.unwrap_or_else(|| anyhow::anyhow!("no try"));
        Reply::refused(self.no_outcome(hub, &ask.task, last).await)
    }

    /// The decision that gives the turn, and whether it was there before. Or
    /// why there is none.
    async fn one_more(&self, hub: &dyn Hub, ask: &Ask) -> Result<Result<(String, bool), String>> {
        let tuning = self.tuning.get();
        let refused = |why: String| Ok(Err(why));
        let (mut j, rev) =
            Journal::load(hub, &self.reading, &ask.task, None, tuning.history_reads).await?;
        let mine = j.row.one_more.decision(|g| g.request == ask.request);
        if let (Some(rev), Some(decision)) = (rev, mine) {
            let step = j.row.stepped.as_ref();
            let open = step.is_some_and(|s| s.opened_by(&ask.request));
            if open {
                let (outcome, _) = Box::pin(self.resume(hub, &mut j, rev, None)).await?;
                if let Handled::Refused(why) | Handled::Stuck(why) = outcome {
                    return refused(why);
                }
            }
            return Ok(Ok((decision, !open)));
        }
        if let Some(why) = unanswerable(hub, ask).await? {
            return refused(why);
        }
        let Some(mut rev) = rev else {
            return refused("the coordinator has no such task".into());
        };
        let answer = j.row.one_more.decision(|g| g.escalation == ask.escalation);
        if let Some(decision) = answer {
            return refused(format!("it was answered before, by {decision}"));
        }
        if j.row.work.ended {
            return refused("the task is over".into());
        }
        if j.row.closing.replay.is_some() {
            return refused(
                "the issue was opened again and its events are still being read".into(),
            );
        }
        if let Some(waits) = crate::question::aside(&j.row.asks_owner(hub, &self.reading).await?) {
            return refused(format!("{waits}: ask again after that"));
        }
        // Finish what is open first. Its note then stands in the way below.
        if j.row.pending.is_some() || j.row.stepped.as_ref().is_some_and(Stepped::open) {
            let tail = hub.events_tail().await?.seq;
            let (_, next) = Box::pin(self.resume(hub, &mut j, rev, Some(tail))).await?;
            rev = self.park(hub, &mut j, next).await?;
        }
        ensure!(j.row.pending.is_none(), "an assignment is still open");
        let stalls = &j.row.one_more.stalls;
        let Some(stall) = stalls.iter().find(|s| s.id == ask.escalation).cloned() else {
            return refused(GONE.into());
        };
        let worker = &stall.worker;
        let s = j.taken(hub).await?;
        if let Some(unread) = j.unread(&s) {
            return refused(unread.to_string());
        }
        if s.pending.contains_key(worker) {
            return refused("a bind of its worker is still open".into());
        }
        let history = s.workers.get(worker).filter(|h| !h.cleared);
        let Some(binding) = history.and_then(|h| h.current.clone()) else {
            return refused("the bridge cleared its worker".into());
        };
        if binding.number != stall.binding {
            return refused("its worker was bound again since".into());
        }
        let order = j.row.requests_of(worker).next();
        if order.map(|o| &o.id) != stall.order.as_ref() {
            return refused("the review that its worker was asked for has been replaced".into());
        }
        let change = order.map(|o| (o.intent.pr, o.intent.head.clone()));
        let head = j.row.head_of(worker).map(str::to_owned);
        if j.row.one_more.used(&worker.role, head.as_deref()) {
            return refused(
                "its worker had one more turn at this head before: the owner decides".into(),
            );
        }
        let doc = closing::worker_doc(hub, worker).await?;
        let doc = doc.context("the worker's document moved")?;
        // Its event can be on its way still.
        if let Some(turn) = &stall.turn
            && took_notes_after(&doc, &json!(turn))
        {
            return refused(GONE.into());
        }
        let asked = AskedBy {
            request: ask.request.clone(),
            reason: single_line(&ask.reason, tuning.step_reason_bytes),
            seat: Some(ask.seat.clone()),
            supersedes: Some(stall.id.clone()),
            conflict: None,
            failed: j.row.failed_lead().filter(|_| worker.role == "impl"),
            over: false,
            keeps: None,
            wait: false,
        };
        let (decision, step) = if let Some((pr, head)) = change {
            let again = self.again(hub, &mut j.row, &s, (pr, head.as_str()), asked.clone());
            let order = match Box::pin(again).await? {
                Ok(order) => order,
                Err(why) => return refused(why.into()),
            };
            let aside = order.set_aside().to_vec();
            let id = order.id.clone();
            (id, Stepped::turn(asked, None, aside, Some(order)))
        } else {
            let doc = match at_rest(hub, &j.row, worker, false).await? {
                Ok(doc) => doc,
                Err(why) => return refused(why),
            };
            // The worker can finish another turn while at_rest checks its note.
            if let Some(turn) = &stall.turn
                && took_notes_after(&doc, &json!(turn))
            {
                return refused(GONE.into());
            }
            let aside = held(hub, worker, &binding).await?.into_iter().collect();
            let id = format!("route-{}", asked.key());
            (id, Stepped::turn(asked, j.row.work.class, aside, None))
        };
        // Given from here on, so that a cut one counts too.
        j.row.one_more.given.push(Given {
            request: ask.request.clone(),
            escalation: stall.id.clone(),
            decision: decision.clone(),
            role: worker.role.clone(),
            head,
        });
        let outcome = Box::pin(self.take_up(hub, j, rev, step)).await?;
        Ok(outcome.map(|_| (decision, false)))
    }
}
