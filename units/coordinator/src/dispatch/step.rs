//! An operator's step. `override step TASK assign` (#3644) starts a named task
//! now, or gives the worker that a task has one more turn. `override step TASK
//! review` (#3722) asks the reviewer of a change again. The step is saved in
//! the task's row before anything goes out, under IDs made from its request,
//! so a cut one is finished and never taken twice.
use super::*;
use crate::{
    again::{self, Later, STEP},
    events::AskedBy,
    redact::single_line,
    worker::Named,
};
use hgl_ai_kit::{About, Draft, Place, Seat, Time, hub::NOTES, way::Changed};
use serde_json::json;

pub(super) const WAYS: [&str; 2] = ["step", "unblock"];

/// The operator's last step for the task.
#[derive(Serialize, Deserialize)]
pub(super) struct Stepped {
    asked: AskedBy,
    class: Option<Complexity>,
    set_aside: Vec<String>,
    /// The order that asks a reviewer again.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    review: Option<routing::Order>,
    /// Its note and its decision are out.
    done: bool,
}

impl Stepped {
    /// The repeated review request that is not on record yet.
    pub(super) fn open_review(&self) -> Option<&routing::Order> {
        self.review.as_ref().filter(|_| !self.done)
    }
}

/// What the request asks for.
struct Ask {
    task: Task,
    /// The pull request and the head whose reviewer is asked again. None for
    /// an assign.
    review: Option<(u64, String)>,
    account: Option<String>,
    model: Option<String>,
    reason: String,
}

fn read(req: &Message) -> Result<Ask, String> {
    let b = &req.body;
    if req.env.sender != "operator" {
        return Err("only the operator takes a step".into());
    }
    if req.env.v != 2 || !crate::schema::accepts("override.coordinator.v2", b) {
        return Err("not an override.coordinator.v2".into());
    }
    if b["way"] != "step" {
        return Err(format!("the way {} is not served yet", b["way"]));
    }
    let value = &b["value"];
    let (named, unserved): (&str, &[&str]) = match value["step"].as_str() {
        Some("assign") => ("an assign", &["to", "over", "carried", "wrote"]),
        Some("review") => (
            "a review",
            &["to", "over", "carried", "wrote", "account", "model"],
        ),
        _ => return Err(format!("the step {} is not served yet", value["step"])),
    };
    for part in unserved {
        if value.get(part).is_some_and(|v| *v != false) {
            return Err(format!("{named} with {part:?} is not served yet"));
        }
    }
    let item = &b["item"];
    let text = |v: &Value| v.as_str().map(str::to_owned);
    let review = if value["step"] == "review" {
        let change = item["pr"].as_u64().zip(text(&item["head"]));
        Some(change.ok_or("a review names its pull request and head")?)
    } else if item.get("pr").is_some() || item.get("head").is_some() {
        return Err("an assign acts on no change: name no pull request and no head".into());
    } else {
        None
    };
    Ok(Ask {
        task: serde_json::from_value(json!({"repo":item["repo"],"issue":item["issue"]}))
            .map_err(|_| "it names no task")?,
        review,
        account: text(&value["account"]),
        model: text(&value["model"]),
        reason: text(&b["reason"]).unwrap_or_default(),
    })
}

/// Why state leaves an issue with these labels out of the queue.
fn unqueued(labels: &[String]) -> String {
    let has = |name: &str| labels.iter().any(|l| l.eq_ignore_ascii_case(name));
    let out = ["claimed", "blocked", "needs-owner", "pr-ready"];
    match out.into_iter().find(|name| has(name)) {
        Some(name) => format!("it is not in the queue: its label {name}"),
        None if !has("ready") => "it is not in the queue: no label ready".into(),
        None => "it is not in the queue".into(),
    }
}

/// A note as a decision names it.
pub(super) fn noted(note: &Message) -> Value {
    json!({"stream":note.place.stream,"seq":note.place.seq,"id":note.env.id,
        "time":hgl_ai_kit::clock::utc_stamp(note.env.time)})
}

impl Row {
    /// Whether an operator's step waits to hear of this seat's bind.
    pub(super) fn binds_for_operator(&self, seat: &Seat) -> bool {
        let step = self.pending.as_ref().filter(|p| p.asked.is_some());
        step.is_some_and(|p| p.worker.seat() == *seat)
    }

    /// The coordinator's last note to its implementor, if it is not over. The
    /// bridge's record of the note says so, and one that the hub never took
    /// starts nothing.
    pub(super) async fn open_note(&self, hub: &dyn Hub, doc: &Value) -> Result<Option<String>> {
        let bound = || {
            let step = bound_by(doc)?;
            Some(match step.strip_prefix("route-") {
                Some(key) => format!("assign-{key}"),
                None => format!("note-{step}"),
            })
        };
        let Some(id) = self.last_note.clone().or_else(bound) else {
            return Ok(None);
        };
        Ok(note_open(hub, &id).await?.then_some(id))
    }
}

/// Whether a note is out and its end is not on the bridge's record.
pub(super) async fn note_open(hub: &dyn Hub, id: &str) -> Result<bool> {
    let ended = hub
        .doc_get(&format!("doc.bridge.note.{id}"))
        .await?
        .is_some_and(|d| d.value["end"].is_object());
    Ok(!ended && hub.fetch(id).await?.is_some())
}

/// What a step sets aside if a hold covers the worker in its binding. The
/// bridge reads the same hold, and starts no turn under it.
pub(super) async fn held(hub: &dyn Hub, w: &Worker, b: &Binding) -> Result<Option<String>> {
    let holds = &rules(hub).await?.dispatch_hold;
    let covered = holds.covers(w, &b.host, b.account.as_deref());
    Ok(covered.then(|| "dispatch hold: the note waits until it ends".into()))
}

/// The decision of the binding in force.
fn bound_by(doc: &Value) -> Option<&str> {
    let mut bindings = doc["bindings"].as_array()?.iter().rev();
    bindings.find(|b| b["void"] != true)?["step"].as_str()
}

impl Dispatch {
    /// The kit takes one answer, for good. So try again here while the outcome
    /// is not known, and leave the rest to the row.
    pub(super) async fn take_step(&self, hub: &dyn Hub, req: &Message, _: &Override) -> WayOutcome {
        let ask = match read(req) {
            Ok(ask) => ask,
            Err(why) => return WayOutcome::Refused(why),
        };
        let tuning = self.tuning.get();
        let mut last = String::new();
        for _ in 0..tuning.step_tries {
            match Box::pin(self.step(hub, &req.env.id, &ask)).await {
                Ok(Ok(set_aside)) => {
                    return WayOutcome::Done(Changed {
                        set_aside,
                        ..Changed::default()
                    });
                }
                Ok(Err(why)) => {
                    return WayOutcome::Refused(single_line(&why, tuning.escalation_bytes));
                }
                Err(e) => last = e.to_string(),
            }
        }
        // For the health check alone: the entry is there since before the bind.
        if let Err(e) = again::silent(&STEP, hub, &ask.task).await {
            last = format!("{last}; {e}");
        }
        let Task { repo, issue } = &ask.task;
        WayOutcome::Refused(format!(
            "no outcome after {} tries: {}. If the step is still open, it is tried again each {} \
             seconds, and an open bind keeps its place. The health check `{}` shows it until then, and \
             `hgl-ai coordinator why {repo}#{issue}` each new try",
            tuning.step_tries,
            single_line(&last, tuning.escalation_bytes),
            tuning.step_retry_seconds,
            STEP.check,
        ))
    }

    /// When an open step is tried again, from now on.
    fn step_due(&self, hub: &dyn Hub) -> Time {
        let seconds = self.tuning.get().step_retry_seconds as i64;
        hub.clock().now() + chrono::Duration::seconds(seconds)
    }

    /// Take up a step that is still open. One that gets no answer again waits
    /// on in the list, and never holds back other events. Once it is over, the
    /// tasks that wait are offered what room there is.
    pub(super) async fn step_again(&self, hub: &dyn Hub, task: &Task, trigger: u64) -> Result<()> {
        let tuning = self.tuning.get();
        let (mut j, rev) = Journal::load(hub, task, None, tuning.history_reads).await?;
        // The end of a task takes its open binds over.
        let open = !j.row.work.ended
            && (j.row.pending.as_ref().is_some_and(|p| p.asked.is_some())
                || j.row.stepped.as_ref().is_some_and(|s| !s.done));
        let review = j
            .row
            .stepped
            .as_ref()
            .is_some_and(|s| s.open_review().is_some());
        match rev.filter(|_| open) {
            Some(rev) => match self.resume(hub, &mut j, rev).await {
                Ok((Handled::Refused(why) | Handled::Stuck(why), _)) => {
                    let why = single_line(&why, tuning.escalation_bytes);
                    if review {
                        crate::wake::unasked(hub, task, trigger, &why).await?;
                    } else {
                        crate::wake::unassigned(hub, task, trigger, &why).await?;
                    }
                }
                Ok((Handled::Done, _)) => (),
                Err(_) => {
                    let later = Later::Unanswered(self.step_due(hub));
                    return again::set(&STEP, hub, task, trigger, Some(later)).await;
                }
            },
            None => again::set(&STEP, hub, task, trigger, None).await?,
        }
        Box::pin(self.fill_room(hub, trigger)).await
    }

    /// Finish an open repeat of a review request before the task is routed on.
    pub(super) async fn finish_review(
        &self,
        hub: &dyn Hub,
        j: &mut Journal,
        rev: Revision,
        trigger: u64,
    ) -> Result<Revision> {
        let step = j.row.stepped.as_ref().filter(|_| !j.row.work.ended);
        if step.is_none_or(|s| s.open_review().is_none()) {
            return Ok(rev);
        }
        let (outcome, rev) = self.resume(hub, j, rev).await?;
        if let Handled::Refused(why) | Handled::Stuck(why) = outcome {
            crate::wake::unasked(hub, &j.row.task, trigger, &why).await?;
        }
        Ok(rev)
    }

    /// What it set aside, or why it is refused.
    async fn step(
        &self,
        hub: &dyn Hub,
        request: &str,
        ask: &Ask,
    ) -> Result<Result<Vec<String>, String>> {
        let tuning = self.tuning.get();
        let refused = |why: String| Ok(Err(why));
        let task = &ask.task;
        let (mut j, rev) = Journal::load(hub, task, None, tuning.history_reads).await?;
        let mut rev = match rev {
            Some(rev) => rev,
            None => j.save(hub, None).await?,
        };
        let own = |j: &Journal| {
            let step = j.row.stepped.as_ref();
            step.filter(|s| s.asked.request == request)
                .map(|s| (s.done, s.set_aside.clone()))
        };
        let mine = own(&j);
        if let Some((true, set_aside)) = mine {
            return Ok(Ok(set_aside));
        }
        // Finish what is open first: this step, or what stands before it.
        if j.row.pending.is_some() || j.row.stepped.as_ref().is_some_and(|s| !s.done) {
            let assigns = j.row.pending.as_ref().is_none_or(|p| p.choice.is_ok());
            let (outcome, next) = self.resume(hub, &mut j, rev).await?;
            rev = next;
            match (mine, outcome) {
                (Some((_, set_aside)), Handled::Done) => return Ok(Ok(set_aside)),
                (Some(_), Handled::Refused(why) | Handled::Stuck(why)) => return refused(why),
                (None, Handled::Done) if assigns => {
                    return refused(
                        "an earlier step of this task was open, and is finished now: \
                         its worker has the note"
                            .into(),
                    );
                }
                (None, _) => (),
            }
        }
        // The next try finishes it.
        ensure!(j.row.pending.is_none(), "an assignment is still open");
        if j.row.work.ended {
            return refused("the task is over".into());
        }
        if j.row.closing.replay.is_some() {
            return refused(
                "the issue was opened again and its events are still being read".into(),
            );
        }
        if let Some(seat) = &j.row.work.control
            && ask.review.is_none()
        {
            return refused(format!("the control seat {seat} works this task"));
        }
        let mut s = j.snapshot(hub).await?;
        let tasks = Self::slots(hub, &mut s).await?;
        let Some((_, state)) = tasks.into_iter().find(|(t, _)| t == task) else {
            return refused("state has no such task".into());
        };
        if state.get("closed_at").is_some() || state.get("landed").is_some() {
            return refused("the task is over".into());
        }
        let mut asked = AskedBy {
            request: request.into(),
            reason: single_line(&ask.reason, tuning.step_reason_bytes),
            supersedes: None,
        };
        if let Some((pr, head)) = &ask.review {
            let change = (*pr, head.as_str());
            let order = match self.again(hub, &j.row, &s, change, asked.clone()).await? {
                Ok(order) => order,
                Err(why) => return refused(why),
            };
            let step = Stepped {
                asked,
                class: None,
                set_aside: order.set_aside().to_vec(),
                review: Some(order),
                done: false,
            };
            return self.take_up(hub, j, rev, step).await;
        }
        let worker = task.worker("impl");
        if s.pending.contains_key(&worker) {
            return refused("a bind of its worker is still open".into());
        }
        let history = s.workers.get(&worker);
        if history.is_some_and(|h| h.cleared) {
            return refused("the bridge cleared its worker, or has yet to".into());
        }
        let bound = history.is_some_and(|h| h.current.is_some());
        if bound {
            // Read the note before the turn: one that starts in between is
            // then seen by either.
            let doc = closing::worker_doc(hub, &worker).await?;
            let doc = doc.context("the worker's document moved")?;
            if let Some(id) = j.row.open_note(hub, &doc).await? {
                return refused(format!("its worker's last note is not over: {id}"));
            }
            let doc = closing::worker_doc(hub, &worker).await?;
            let doc = doc.context("the worker's document moved")?;
            if doc["cleared"] == true || doc.get("ended").is_some() {
                return refused("the task is over".into());
            }
            if let Some(id) = doc["turn"]["id"].as_str() {
                return refused(format!("a turn of its worker runs: {id}"));
            }
            if ask.account.is_some() {
                asked.supersedes = bound_by(&doc).map(str::to_owned);
            }
        }
        let class = j.row.work.class;
        let mut set_aside = Vec::new();
        if ask.account.is_none()
            && let Some(b) = history.and_then(|h| h.current.as_ref())
        {
            set_aside.extend(held(hub, &worker, b).await?);
        }
        // A worker that stays as it is gets a note alone.
        if !bound || ask.account.is_some() {
            let Some(class) = class else {
                return refused("the issue has no class: one complexity and one risk label".into());
            };
            let rules = rules(hub).await?;
            if !bound {
                if !state["queue"].is_object() {
                    set_aside.push(unqueued(j.row.review.labels()));
                }
                if !rules.starts(&task.repo, j.row.review.labels()) {
                    set_aside.push("start_labels has none of its labels alone".into());
                }
            }
            s.tasks.insert(task.clone(), j.row.work.clone());
            Self::restore(hub, task, &mut s).await?;
            let usage = Self::usage(hub).await?;
            let pool = Pool {
                rules: &rules,
                snapshot: &s,
                usage: &usage,
                now: hub.clock().now(),
            };
            let named = Named {
                account: ask.account.as_deref(),
                model: ask.model.as_deref(),
            };
            let (mut pick, stood) = match pool.step(&worker, class, named) {
                Ok(found) => found,
                Err(why) => return refused(why),
            };
            set_aside.extend(stood);
            for why in &mut set_aside {
                *why = single_line(why, tuning.escalation_bytes);
            }
            if !set_aside.is_empty() {
                pick.reason += &format!("; set aside: {}", set_aside.join("; "));
            }
            pick.reason += &format!("; the operator: {}", asked.reason);
            j.reservations.push((worker.clone(), pick.binding.clone()));
            j.row.pending = Some(Step {
                trigger: 0,
                completed: None,
                incomplete_labels: false,
                replay: None,
                scope: None,
                asked: Some(asked.clone()),
                worker,
                class,
                choice: Ok(pick),
            });
        }
        let step = Stepped {
            asked,
            class,
            set_aside,
            review: None,
            done: false,
        };
        self.take_up(hub, j, rev, step).await
    }

    /// Save a new step, then carry it out.
    async fn take_up(
        &self,
        hub: &dyn Hub,
        mut j: Journal,
        rev: Revision,
        step: Stepped,
    ) -> Result<Result<Vec<String>, String>> {
        let set_aside = step.set_aside.clone();
        j.row.stepped = Some(step);
        // Listed before anything goes out, so that no stop leaves it open for good.
        let tail = hub.events_tail().await?.seq;
        let later = Later::Record(self.step_due(hub));
        again::set(&STEP, hub, &j.row.task, tail, Some(later)).await?;
        let rev = j.save(hub, Some(rev)).await?;
        let (outcome, _) = self.carry_out(hub, &mut j, rev, false).await?;
        Ok(match outcome {
            Handled::Done => Ok(set_aside),
            Handled::Refused(why) | Handled::Stuck(why) => Err(why),
        })
    }

    /// Take up the row's open step, whose bind or note may be out already.
    pub(super) async fn resume(
        &self,
        hub: &dyn Hub,
        j: &mut Journal,
        rev: Revision,
    ) -> Result<(Handled, Revision)> {
        self.carry_out(hub, j, rev, true).await
    }

    async fn carry_out(
        &self,
        hub: &dyn Hub,
        j: &mut Journal,
        mut rev: Revision,
        retry: bool,
    ) -> Result<(Handled, Revision)> {
        let review = j.row.stepped.as_ref().and_then(|s| s.open_review());
        let outcome = if let Some(order) = review.cloned() {
            self.ask_again(hub, j, &order).await?
        } else if j.row.pending.is_some() {
            self.resolve(hub, j, &mut rev, retry).await?
        } else {
            self.one_more_turn(hub, j).await?
        };
        if let Some(step) = j.row.stepped.as_mut().filter(|s| !s.done) {
            if outcome == Handled::Done {
                step.done = true;
                step.review = None;
            } else {
                j.row.stepped = None;
            }
        }
        rev = j.save(hub, Some(rev)).await?;
        again::set(&STEP, hub, &j.row.task, 0, None).await?;
        Ok((outcome, rev))
    }

    /// The note first, then the decision that names it, as for a send-back.
    async fn one_more_turn(&self, hub: &dyn Hub, j: &mut Journal) -> Result<Handled> {
        let task = &j.row.task;
        let step = j.row.stepped.as_ref().context("no open step")?;
        let to = task.worker("impl").seat();
        let note = step.asked.note(task, step.class);
        let id = note.id.clone();
        let seq = match routing::published(hub, &note, Some(&to)).await? {
            Some(seq) => seq,
            None if j.row.work.ended => return Ok(Handled::Refused("the task is over".into())),
            None => self.notes.send(hub, &to, note).await?,
        };
        let note = hub
            .read_at(&Place::new(NOTES, seq))
            .await?
            .context("the step's note is unavailable")?;
        let mut reason = "one more turn for the worker it has".to_owned();
        if !step.set_aside.is_empty() {
            reason += &format!("; set aside: {}", step.set_aside.join("; "));
        }
        reason += &format!("; the operator: {}", step.asked.reason);
        let mut body = json!({"trigger":0,"action":"assign","state":"applied","to":null,
            "candidates":[],"reason":reason,"worker":to,"note":noted(&note)});
        if let Some(class) = step.class {
            body["note"]["class"] = json!(class);
        }
        step.asked.mark(&mut body);
        let decision = Draft::new("evt.coordinator.decision", body)
            .v(2)
            .id(format!("route-{}", step.asked.key()))
            .about(About {
                repo: Some(task.repo.clone()),
                issue: Some(task.issue),
                ..About::default()
            });
        if routing::published(hub, &decision, None).await?.is_none() {
            hub.publish(decision).await?;
        }
        j.row.last_note = id;
        Ok(Handled::Done)
    }
}
