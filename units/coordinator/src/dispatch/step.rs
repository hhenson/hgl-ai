//! An operator's step (#3644). `override step TASK assign` starts a named task
//! now, or gives the worker that a task has one more turn. `override step TASK
//! land` asks for the landing once more at the same head (#3908). `override step
//! TASK review` asks the reviewer of a change again (#3722). `read` asks the
//! designer again (#7703). `override step TASK
//! closed` ends a task whose merge the lander never records (#4308, closing.rs).
//! The step is saved in the task's row before anything goes out, under IDs made from its request, so a
//! cut one is finished and never taken twice.
use super::*;
use crate::{
    again::{self, Later, STEP},
    events::AskedBy,
    redact::single_line,
    worker::Named,
};
use hgl_ai_kit::{
    About, Draft, Place, Record, Seat, Time,
    hub::NOTES,
    way::{Changed, Outcome},
};
use serde_json::json;

pub(super) const WAYS: [&str; 2] = ["step", "unblock"];

/// The last step for the task that the operator or the controller asked for.
#[derive(Serialize, Deserialize)]
pub(super) struct Stepped {
    asked: AskedBy,
    class: Option<Complexity>,
    set_aside: Vec<String>,
    /// The order that asks a reviewer again. Keep it off the stack of
    /// every task row, especially during replay of a reopened task.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    review: Option<Box<routing::Order>>,
    /// The new order is in routing.read so that even an early answer counts.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    read: Option<Box<routing::Renewal>>,
    /// Its note and its decision are out.
    done: bool,
}

/// An open bind that a request made void. A refusal of the same request names
/// it, also after a restart.
#[derive(Serialize, Deserialize)]
pub(super) struct Voided {
    request: String,
    what: String,
}

fn with_void(why: String, voided: Option<&str>, limit: usize) -> String {
    match voided {
        Some(v) => format!("{why}; already set aside: {}", single_line(v, limit)),
        None => why,
    }
}

/// The kit's durable answer is already formatted for the operator.
async fn recorded(hub: &dyn Hub, request: &str) -> Result<Option<WayOutcome>> {
    let key = format!("doc.coordinator.override.{request}");
    let Some(doc) = hub.doc_get(&key).await? else {
        return Ok(None);
    };
    let record: Record = serde_json::from_value(doc.value)?;
    ensure!(
        record.request == request,
        "override record names another request"
    );
    Ok(Some(match record.outcome {
        Outcome::Done => WayOutcome::Done(record.changed),
        Outcome::Refused => WayOutcome::Refused(record.refusal.context("missing refusal")?),
    }))
}

impl Stepped {
    /// The repeated review request that is not on record yet.
    pub(super) fn open_review(&self) -> Option<&routing::Order> {
        self.review.as_deref().filter(|_| !self.done)
    }

    /// An operator's step or a turn for the worker that the task has.
    pub(super) fn turn(
        asked: AskedBy,
        class: Option<Complexity>,
        set_aside: Vec<String>,
        review: Option<routing::Order>,
    ) -> Self {
        Self {
            asked,
            class,
            set_aside,
            review: review.map(Box::new),
            read: None,
            done: false,
        }
    }

    /// Whether it gave the worker the merge of this `main` for this head.
    pub(super) fn gave(&self, head: &str, base: &str) -> bool {
        let conflict = self.asked.conflict.as_deref();
        conflict.is_some_and(|c| c.head == head && c.base == base)
    }

    pub(super) fn open(&self) -> bool {
        !self.done
    }

    /// The role of the worker that it gives a turn.
    pub(super) fn role(&self) -> String {
        let order = self.review.as_ref();
        let role = order.and_then(|o| o.reviewer_role());
        role.unwrap_or("impl").to_owned()
    }

    /// Whether it is open and starts a worker whose wait is over.
    pub(super) fn wakes(&self) -> bool {
        self.open() && self.asked.wait
    }

    pub(super) fn opened_by(&self, request: &str) -> bool {
        self.open() && self.asked.request == request
    }
}

/// What the request asks for.
struct Ask {
    task: Task,
    account: Option<String>,
    model: Option<String>,
    reason: String,
    /// The change to land, as the operator read it: its PR and head.
    land: Option<(u64, String)>,
    /// The change whose reviewer is asked again: its PR and head.
    review: Option<(u64, String)>,
    read: Option<(u64, String)>,
    writer_aside: Option<String>,
    /// The task is to end.
    closes: bool,
    /// The bridge of the worker's host does not answer.
    over: bool,
}

fn read(req: &Message) -> Result<Ask, String> {
    let b = &req.body;
    if req.env.sender != "operator" {
        return Err("only the operator takes a step".into());
    }
    // v3 has the ways of v2 as they were, and those of a standing role (place.rs).
    let contract = match req.env.v {
        3 => "override.coordinator.v3",
        4 => "override.coordinator.v4",
        _ => "override.coordinator.v2",
    };
    if !(2..=4).contains(&req.env.v) || !crate::schema::accepts(contract, b) {
        return Err(format!("not an {contract}"));
    }
    if b["way"] != "step" {
        return Err(format!("the way {} is not served yet", b["way"]));
    }
    let value = &b["value"];
    let step = value["step"].as_str().unwrap_or_default();
    if req.env.v != 4 && step == "read" {
        return Err("the designer's read requires v4".into());
    }
    let others = match step {
        "assign" => &["to", "carried", "wrote"][..],
        "land" | "review" | "read" | "closed" => {
            &["to", "over", "carried", "wrote", "account", "model"]
        }
        _ => return Err(format!("the step {step:?} is not served yet")),
    };
    for part in others {
        if value.get(part).is_some_and(|v| *v != false) {
            return Err(format!("{step} with {part:?} is not served yet"));
        }
    }
    let item = &b["item"];
    let text = |v: &Value| v.as_str().map(str::to_owned);
    let change = item["pr"].as_u64().zip(text(&item["head"]));
    let (land, review, read) = match step {
        "land" => {
            let change = change.ok_or("a landing names its pull request and its head")?;
            (Some(change), None, None)
        }
        "review" => {
            let change = change.ok_or("a review names its pull request and its head")?;
            (None, Some(change), None)
        }
        "read" => {
            let change = change.ok_or("a read names its pull request and its head")?;
            (None, None, Some(change))
        }
        _ if item.get("pr").is_some() || item.get("head").is_some() => {
            return Err(format!(
                "the step {step:?} acts on no change: name no pull request and no head"
            ));
        }
        _ => (None, None, None),
    };
    let writer_aside = match value.get("set_aside") {
        Some(v) if step == "review" => Some(
            v.as_str()
                .filter(|s| hgl_ai_kit::hub::is_head(s))
                .ok_or("set-aside commit must be a full commit")?
                .to_owned(),
        ),
        Some(_) => return Err("a writer line can only be set aside for review".into()),
        None => None,
    };
    if writer_aside.is_some() && b["reason"].as_str().is_none_or(|s| s.trim().is_empty()) {
        return Err("setting aside a writer line needs a reason".into());
    }
    let over = value["over"] == true;
    if over && value.get("account").is_none() {
        return Err("--over needs --account: one on a host whose bridge answers".into());
    }
    Ok(Ask {
        task: serde_json::from_value(json!({"repo":item["repo"],"issue":item["issue"]}))
            .map_err(|_| "it names no task")?,
        account: text(&value["account"]),
        model: text(&value["model"]),
        reason: text(&b["reason"]).unwrap_or_default(),
        land,
        review,
        read,
        writer_aside,
        closes: step == "closed",
        over,
    })
}

/// The operator as the one who asks for it.
fn asked_by(request: &str, ask: &Ask, max_bytes: usize) -> AskedBy {
    AskedBy {
        request: request.into(),
        reason: single_line(&ask.reason, max_bytes),
        seat: None,
        supersedes: None,
        conflict: None,
        failed: None,
        over: ask.over,
        keeps: None,
        wait: false,
    }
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
    fn voided_by(&self, request: &str) -> Option<&str> {
        self.voided
            .as_ref()
            .filter(|v| v.request == request)
            .map(|v| v.what.as_str())
    }

    /// Keep the complete answer with its request. A later takeover or
    /// reopening can replace the row's last void before the kit records it.
    pub(super) fn bind_refusal(&self, request: &str, why: &str, limit: usize) -> String {
        with_void(single_line(why, limit), self.voided_by(request), limit)
    }

    /// Once the kit has recorded an answer it handles repeats itself. A
    /// missing or unreadable record leaves the refusal in the next save.
    async fn keep_unanswered(&mut self, hub: &dyn Hub) {
        for (id, why) in std::mem::take(&mut self.refused_binds) {
            if !matches!(recorded(hub, &id).await, Ok(Some(_))) {
                self.refused_binds.insert(id, why);
            }
        }
    }

    /// The next save clears the obligation. Until then the step ID makes
    /// publishing it again harmless.
    pub(super) async fn renew_wait(&mut self, hub: &dyn Hub) -> Result<()> {
        if let (Some(through), Some(step)) = (self.awaits, self.renewal.take()) {
            Box::pin(crate::wake::renew(hub, &self.task, through, &step)).await?;
        }
        Ok(())
    }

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

/// The bridge's document of the task's implementor, or what stands in the way
/// of one more note to it. With `over` a turn does not: it is on a host that
/// does not answer, and the bind is written over it.
pub(super) async fn at_rest(
    hub: &dyn Hub,
    row: &Row,
    worker: &Worker,
    over: bool,
) -> Result<Result<Value, String>> {
    // Read the note before the turn: one that starts in between is then seen
    // by either.
    let doc = closing::worker_doc(hub, worker).await?;
    let doc = doc.context("the worker's document moved")?;
    if let Some(id) = row.open_note(hub, &doc).await? {
        return Ok(Err(format!("its worker's last note is not over: {id}")));
    }
    no_turn(hub, worker, over).await
}

/// The same, whatever note waits.
async fn no_turn(hub: &dyn Hub, worker: &Worker, over: bool) -> Result<Result<Value, String>> {
    let doc = closing::worker_doc(hub, worker).await?;
    let doc = doc.context("the worker's document moved")?;
    if doc["cleared"] == true || doc.get("ended").is_some() {
        return Ok(Err("the task is over".into()));
    }
    if let Some(id) = doc["turn"]["id"].as_str().filter(|_| !over) {
        return Ok(Err(format!(
            "a turn of its worker runs: {id}. If its host does not answer, --over with --account \
             binds the worker on another host"
        )));
    }
    Ok(Ok(doc))
}

/// What a step sets aside if a hold covers the worker in its binding. The
/// bridge reads the same hold, and starts no turn under it.
pub(super) async fn held(hub: &dyn Hub, w: &Worker, b: &Binding) -> Result<Option<String>> {
    let holds = &rules(hub).await?.dispatch_hold;
    let covered = holds.covers(w, &b.host, b.account.as_deref());
    Ok(covered.then(|| "dispatch hold: the note waits until it ends".into()))
}

/// The decision of the binding in force.
pub(super) fn bound_by(doc: &Value) -> Option<&str> {
    let mut bindings = doc["bindings"].as_array()?.iter().rev();
    bindings.find(|b| b["void"] != true)?["step"].as_str()
}

impl Handling<'_> {
    /// The kit takes one answer, for good. So try again here while the outcome
    /// is not known, and leave the rest to the row.
    pub(super) async fn take_step(&self, hub: &dyn Hub, req: &Message, _: &Override) -> WayOutcome {
        let ask = match read(req) {
            Ok(ask) => ask,
            Err(why) => return WayOutcome::Refused(why),
        };
        // An end starts and lands nothing, so it is taken for any repository.
        if let Some(why) = self.not_served(&ask.task).filter(|_| !ask.closes) {
            return WayOutcome::Refused(why);
        }
        let tuning = self.tuning.get();
        let mut last = None;
        // Kept here too, for when the row that names it cannot be saved.
        let mut voided = None;
        for _ in 0..tuning.step_tries {
            self.reading.end();
            match Box::pin(self.try_step(hub, &req.env.id, &ask, &mut voided)).await {
                Ok(answer) => return answer,
                Err(e) => last = Some(e),
            }
        }
        let last = last.unwrap_or_else(|| anyhow::anyhow!("no try"));
        if ask.land.is_some() || ask.closes {
            return WayOutcome::Refused(format!(
                "no outcome after {} tries: {}",
                tuning.step_tries,
                single_line(&last.to_string(), tuning.escalation_bytes),
            ));
        }
        // Even the last try can save a refusal and then fail to publish
        // its wake. Read without taking up the timer's work.
        if let Ok(row) = Row::newest(hub, &ask.task).await
            && let Some(why) = row.refused_binds.get(&req.env.id)
        {
            return WayOutcome::Refused(why.clone());
        }
        let why = self.no_outcome(hub, &ask.task, last).await;
        WayOutcome::Refused(with_void(why, voided.as_deref(), tuning.escalation_bytes))
    }

    async fn try_step(
        &self,
        hub: &dyn Hub,
        request: &str,
        ask: &Ask,
        voided: &mut Option<String>,
    ) -> Result<WayOutcome> {
        let tuning = self.tuning.get();
        let task = &ask.task;
        let result = match &ask.land {
            _ if ask.closes => {
                let asked = asked_by(request, ask, tuning.step_reason_bytes);
                Box::pin(self.close_by_word(hub, task, asked)).await?
            }
            Some(change) => Box::pin(self.land_again(hub, request, ask, change)).await?,
            None => {
                let (mut j, rev) =
                    Journal::load(hub, &self.reading, task, None, tuning.history_reads).await?;
                // Another delivery may have finished since the kit read no
                // answer. Recheck after loading the revision that could have
                // dropped the refusal, before making a new reservation.
                if let Some(answer) = recorded(hub, request).await? {
                    return Ok(answer);
                }
                let rev = match rev {
                    Some(rev) => rev,
                    None => j.save(hub, None).await?,
                };
                // A timer may have saved a refusal but stopped before its park.
                let rev = self.park(hub, &mut j, rev).await?;
                if let Some(why) = j.row.refused_binds.get(request) {
                    // Loading recovered the wake. Leave any timer to its owner.
                    return Ok(WayOutcome::Refused(why.clone()));
                }
                Box::pin(self.step(hub, request, ask, voided, j, rev)).await?
            }
        };
        let limit = tuning.escalation_bytes;
        Ok(match result {
            Ok(set_aside) => WayOutcome::Done(Changed {
                set_aside,
                ..Changed::default()
            }),
            Err(why) => WayOutcome::Refused(with_void(
                single_line(&why, limit),
                voided.as_deref(),
                limit,
            )),
        })
    }

    /// Why no step is taken for a task of this repository, if none is.
    pub(super) fn not_served(&self, task: &Task) -> Option<String> {
        self.landing.followed(&task.repo).then(|| {
            format!(
                "the landing settings say that {} is followed: v3 starts and lands nothing there",
                task.repo
            )
        })
    }

    /// What is said of a step whose outcome is not known after its tries.
    pub(super) async fn no_outcome(
        &self,
        hub: &dyn Hub,
        task: &Task,
        error: anyhow::Error,
    ) -> String {
        let tuning = self.tuning.get();
        // For the health check alone: the entry is there since before the bind.
        let mut last = error.to_string();
        let reason =
            (!error.is::<Unanswered>()).then(|| single_line(&last, tuning.step_reason_bytes));
        match again::step_error(hub, task, reason).await {
            Ok(true) => {
                if let Err(e) = self.sync_wait(hub, task).await {
                    last = format!("{last}; {e}");
                }
            }
            Ok(false) => (),
            Err(e) => last = format!("{last}; {e}"),
        }
        let Task { repo, issue } = task;
        format!(
            "no outcome after {} tries: {}. If the step is still open, it is tried again each \
             {} seconds, and an open bind keeps its place. The health check `{}` shows it until \
             then, and `hgl-ai coordinator why {repo}#{issue}` each new try",
            tuning.step_tries,
            single_line(&last, tuning.escalation_bytes),
            tuning.step_retry_seconds,
            STEP.check,
        )
    }

    /// Ask for the landing of this change once more, at the same head and with
    /// no new review. The lander's answer has to have ended the last ask.
    async fn land_again(
        &self,
        hub: &dyn Hub,
        request: &str,
        ask: &Ask,
        (pr, head): &(u64, String),
    ) -> Result<Result<Vec<String>, String>> {
        let tuning = self.tuning.get();
        let task = &ask.task;
        let refused = |why: String| Ok(Err(why));
        let load =
            async || Journal::load(hub, &self.reading, task, None, tuning.history_reads).await;
        let (mut j, rev) = load().await?;
        let Some(rev) = rev else {
            return refused("the coordinator has no such task".into());
        };
        if j.row.work.ended {
            return refused("the task is over".into());
        }
        let Some(now) = j.row.review.visit() else {
            return refused("it has no open pull request with a known head".into());
        };
        if (now.pr, &now.head) != (*pr, head) {
            return refused(format!(
                "the change has moved: it is #{} at {} now",
                now.pr, now.head
            ));
        }
        let waits = crate::question::aside(&j.row.asks_owner(hub, &self.reading).await?);
        if !j.row.routing.lands_by(request) {
            let mut asked = asked_by(request, ask, tuning.step_reason_bytes);
            if let Some(waits) = &waits {
                asked.reason += &format!("; set aside: {waits}");
            }
            let dropped = !j.row.refusals.drops(&now, task.issue).is_empty();
            if let Err(why) = j
                .row
                .routing
                .want_landing(&now, dropped, asked, waits.is_some())
            {
                return refused(why.into());
            }
            // Saved before anything goes out. A cut one is taken up by the
            // next event of the task as well.
            j.save(hub, Some(rev)).await?;
        }
        let tail = hub.events_tail().await?.seq;
        Box::pin(self.route(hub, task, tail)).await?;
        let (mut j, rev) = load().await?;
        let now = j.row.review.visit();
        if j.row.routing.unwanted(request, now.as_ref()) {
            j.save(hub, rev).await?;
            if let Some(wait) = j.row.routing.group_wait(now.as_ref()) {
                return refused(wait.why(task));
            }
            return refused(
                "a required join proof no longer holds at this head, or an answer to its \
                 review stands in the way: see hgl-ai coordinator why"
                    .into(),
            );
        }
        Ok(Ok(waits.into_iter().collect()))
    }

    /// When an open step, or a bind with no answer, is tried again from now on.
    pub(super) fn step_due(&self, hub: &dyn Hub) -> Time {
        let seconds = self.tuning.get().step_retry_seconds as i64;
        hub.clock().now() + chrono::Duration::seconds(seconds)
    }

    /// Take up a step that is still open. One that gets no answer again waits
    /// on in the list, and never holds back other events. Once it is over, the
    /// tasks that wait are offered what room there is.
    pub(super) async fn step_again(&self, hub: &dyn Hub, task: &Task, trigger: u64) -> Result<()> {
        let tuning = self.tuning.get();
        let (mut j, rev) =
            Journal::load(hub, &self.reading, task, None, tuning.history_reads).await?;
        // The end of a task takes its open binds over.
        let open = !j.row.work.ended
            && (j.row.pending.as_ref().is_some_and(|p| p.asked.is_some())
                || j.row.stepped.as_ref().is_some_and(|s| !s.done));
        match rev {
            Some(rev) if open => match self.resume(hub, &mut j, rev, Some(trigger)).await {
                Ok((_, rev)) => {
                    self.park(hub, &mut j, rev).await?;
                }
                Err(e) if !e.is::<Unanswered>() => {
                    let reason = single_line(&e.to_string(), tuning.step_reason_bytes);
                    if again::failed_step(hub, task, rev, trigger, self.step_due(hub), reason)
                        .await?
                    {
                        self.sync_wait(hub, task).await?;
                    }
                    return Ok(());
                }
                Err(_) => {
                    let later = Later::Unanswered(self.step_due(hub));
                    if again::step(hub, task, rev, trigger, Some(later)).await? {
                        self.sync_wait(hub, task).await?;
                    }
                    return Ok(());
                }
            },
            Some(rev) if again::lists(&STEP, hub, task).await? => {
                // A stop between listing and saving can leave just the timer.
                // Fence that save before removing its entry.
                let saved = j.save(hub, Some(rev)).await?;
                if again::step(hub, task, saved, trigger, None).await? {
                    self.sync_wait(hub, task).await?;
                }
            }
            _ => (),
        }
        // The timer can have found that the start of a worker is refused.
        if Row::newest(hub, task).await?.waits.owed.is_some() {
            Box::pin(self.route(hub, task, trigger)).await?;
        }
        Box::pin(self.fill_room(hub, trigger, false)).await
    }

    /// Finish an open repeat of a read or review before the task is routed on.
    pub(super) async fn finish_review(
        &self,
        hub: &dyn Hub,
        j: &mut Journal,
        rev: Revision,
        trigger: u64,
    ) -> Result<Revision> {
        let step = j.row.stepped.as_ref();
        let open = step.is_some_and(|s| s.open() && (s.read.is_some() || s.review.is_some()));
        // A cut can have come between its refusal and the park.
        let refused = j.row.unassigned.as_ref();
        let owed = refused.is_some_and(|u| (u.review || u.turn) && !u.told);
        if j.row.work.ended || !(open || owed) {
            return Ok(rev);
        }
        // The row keeps one refusal, so an older one goes on record first.
        let rev = self.park(hub, j, rev).await?;
        if !open {
            return Ok(rev);
        }
        let (_, rev) = self.resume(hub, j, rev, Some(trigger)).await?;
        self.park(hub, j, rev).await
    }

    /// What it set aside, or why it is refused. `voided` is the open bind that
    /// this request made void, in this try or an earlier one.
    async fn step(
        &self,
        hub: &dyn Hub,
        request: &str,
        ask: &Ask,
        voided: &mut Option<String>,
        mut j: Journal,
        mut rev: Revision,
    ) -> Result<Result<Vec<String>, String>> {
        let tuning = self.tuning.get();
        let refused = |why: String| Ok(Err(why));
        let task = &ask.task;
        let own = |j: &Journal| {
            let step = j.row.stepped.as_ref();
            step.filter(|s| s.asked.request == request)
                .map(|s| (s.done, s.set_aside.clone()))
        };
        let mine = own(&j);
        if let Some((true, set_aside)) = mine {
            return Ok(Ok(set_aside));
        }
        if let Some(v) = j.row.voided_by(request) {
            *voided = Some(v.to_owned());
        }
        j.row.keep_unanswered(hub).await;
        if ask.over && mine.is_none() {
            let done = self.void_elsewhere(hub, &mut j, &mut rev, (request, ask), voided);
            if let Err(why) = Box::pin(done).await? {
                return refused(why);
            }
        }
        let mut set_aside: Vec<_> = voided.iter().cloned().collect();
        // Finish what is open first: this step, or what stands before it.
        if j.row.pending.is_some() || j.row.stepped.as_ref().is_some_and(|s| !s.done) {
            let assigns = j.row.pending.as_ref().is_none_or(|p| p.choice.is_ok());
            // The answer tells of this step's own refusal, and of no other's.
            let park = match &mine {
                Some(_) => None,
                None => Some(hub.events_tail().await?.seq),
            };
            let (outcome, next) = self.resume(hub, &mut j, rev, park).await?;
            rev = self.park(hub, &mut j, next).await?;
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
        let mut s = j.taken(hub).await?;
        if let Some(unread) = j.unread(&s) {
            return refused(unread.to_string());
        }
        if let Some(seat) = &j.row.work.control
            && ask.review.is_none()
        {
            return refused(format!("the control seat {seat} works this task"));
        }
        if let Some(landed) = &j.row.routing.landed
            && ask.review.is_none()
        {
            return refused(landed.what());
        }
        let tasks = self.reading.slots(hub, &mut s).await?;
        if let Some(labels) = tasks.labels(task, j.row.labelled()) {
            s.labels.insert(task.clone(), labels);
        }
        let docs = tasks.of(task);
        let Some(state) = docs.first().map(|doc| &doc.value) else {
            return refused("state has no such task".into());
        };
        if state.get("closed_at").is_some() || state.get("landed").is_some() {
            return refused("the task is over".into());
        }
        let mut asked = asked_by(request, ask, tuning.step_reason_bytes);
        if let Some((pr, head)) = &ask.read {
            if let Some(current) = state.get("pr")
                && (current["number"].as_u64() != Some(*pr)
                    || current["head"].as_str() != Some(head))
            {
                return refused("state shows another pull request or head".into());
            }
            let change = (*pr, head.as_str());
            let renewal =
                match Box::pin(self.reserve_read(hub, &mut j.row, rev, change, &asked)).await? {
                    Ok(renewal) => renewal,
                    Err(why) => return refused(why),
                };
            let mut step = Stepped::turn(asked, None, Vec::new(), None);
            step.read = Some(Box::new(renewal));
            return Box::pin(self.take_up(hub, j, rev, step)).await;
        }
        if let Some((pr, head)) = &ask.review {
            let change = (*pr, head.as_str());
            if let Some(commit) = &ask.writer_aside {
                return Box::pin(self.set_aside_writers(hub, j, rev, change, commit, asked)).await;
            }
            let waits = crate::question::aside(&j.row.asks_owner(hub, &self.reading).await?);
            if Self::first_review(&j.row, request, waits.is_some()) {
                if let Some(waits) = &waits {
                    asked.reason += &format!("; set aside: {waits}");
                }
                let asked = (asked, waits.into_iter().collect());
                return Box::pin(self.review_past(hub, j, rev, change, asked)).await;
            }
            let order = Box::pin(self.again(hub, &mut j.row, &s, change, asked.clone())).await?;
            let order = match order {
                Ok(order) => order,
                Err(why) => return refused(why.into()),
            };
            let step = Stepped {
                asked,
                class: None,
                set_aside: order.set_aside().to_vec(),
                review: Some(Box::new(order)),
                read: None,
                done: false,
            };
            return Box::pin(self.take_up(hub, j, rev, step)).await;
        }
        let main = routing::newest_main(hub, &task.repo).await?;
        let main = main.as_ref().map(|(at, main)| (*at, main.as_str()));
        asked.conflict = j.row.conflicted(main).map(Box::new);
        asked.failed = j.row.failed_lead();
        let worker = task.worker("impl");
        if s.pending.contains_key(&worker) {
            return refused("a bind of its worker is still open".into());
        }
        let history = s.workers.get(&worker);
        if history.is_some_and(|h| h.set_aside) {
            return refused(crate::worker::NOT_CLEARED.into());
        }
        if history.is_some_and(|h| h.cleared && !h.again) {
            return refused("the bridge cleared its worker".into());
        }
        let history = history.filter(|h| !h.cleared);
        let bound = history.is_some_and(|h| h.current.is_some());
        let mut unsent = None;
        if bound {
            let found = if ask.account.is_some() {
                // What waits for the worker goes with it, and is the turn that the
                // step gives. As in `at_rest`, it is read before the turn.
                let doc = closing::worker_doc(hub, &worker).await?;
                let doc = doc.context("the worker's document moved")?;
                asked.keeps = j.row.waiting_note(hub, &doc, tuning.history_reads).await?;
                no_turn(hub, &worker, ask.over).await?
            } else {
                at_rest(hub, &j.row, &worker, ask.over).await?
            };
            if asked.keeps.is_some() {
                // These are for a note of the step's own. The decision has the first.
                (unsent, asked.failed) = (asked.conflict.take(), None);
            }
            let doc = match found {
                Ok(doc) => doc,
                Err(why) => return refused(why),
            };
            if let Some(id) = doc["turn"]["id"].as_str() {
                set_aside.push(format!(
                    "the turn {id}, on a host that does not answer: until that turn ends there it \
                     can still push"
                ));
            }
            if ask.account.is_some() {
                asked.supersedes = bound_by(&doc).map(str::to_owned);
            }
        }
        set_aside.extend(crate::question::aside(
            &j.row.asks_owner(hub, &self.reading).await?,
        ));
        let class = j.row.work.class;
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
            let rules_at = self.reading.pick_rules(hub).await?;
            let rules = &rules_at.rules;
            if !bound {
                if !state["queue"].is_object() {
                    set_aside.push(unqueued(j.row.review.labels()));
                }
                // State keeps a member in the queue.
                if crate::tier::has_label(j.row.review.labels(), "bundled") {
                    set_aside.push("its label bundled: its bundle is assigned instead".into());
                }
                if !rules.starts(&task.repo, j.row.review.labels()) {
                    set_aside.push("start_labels has none of its labels alone".into());
                }
            }
            let accounts = self
                .accounts(hub, rules_at.rules.clone(), &j.row, &mut s)
                .await?;
            let pool = accounts.pool(&s);
            let named = Named {
                account: ask.account.as_deref(),
                model: ask.model.as_deref(),
                over: ask.over,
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
            if let Some(note) = &asked.keeps {
                pick.reason += &format!("; {note} waits, and goes with the worker");
            }
            if let Some(c) = &unsent {
                pick.reason += &format!(
                    "; not sent back: the merge conflict of {} with {}",
                    c.head, c.base
                );
            }
            pick.reason += &format!("; the operator: {}", asked.reason);
            j.reserve(&worker, &pick.binding)?;
            j.row.pending = Some(Step {
                trigger: 0,
                trigger_in: None,
                mark: None,
                completed: None,
                completed_in: None,
                incomplete_labels: false,
                replay: None,
                delivered_in: None,
                scope: None,
                asked: Some(asked.clone()),
                resent: None,
                moved: None,
                worker,
                class,
                choice: Ok(pick),
                offer_revision: None,
            });
        }
        let step = Stepped {
            asked,
            class,
            set_aside,
            review: None,
            read: None,
            done: false,
        };
        Box::pin(self.take_up(hub, j, rev, step)).await
    }

    async fn set_aside_writers(
        &self,
        hub: &dyn Hub,
        mut j: Journal,
        rev: Revision,
        (pr, head): (u64, &str),
        commit: &str,
        asked: AskedBy,
    ) -> Result<Result<Vec<String>, String>> {
        let task = j.row.task.clone();
        let review = &mut j.row.review;
        let already_saved = review
            .writer_aside
            .as_ref()
            .is_some_and(|aside| aside.asked.request == asked.request);
        if !already_saved {
            let Some(now) = review.visit() else {
                return Ok(Err(
                    "the task has no open pull request with a known head".into()
                ));
            };
            if (now.pr, now.head.as_str()) != (pr, head) || review.awaits_push() {
                return Ok(Err("the pull request or head is no longer current".into()));
            }
            let rules = self.reading.rules(hub).await?;
            let rules = &rules.rules;
            if review.writers.chain(&task, head, rules).is_ok() {
                return Ok(Err("no detached writer line to set aside".into()));
            }
            if let Err(why) = review.writers.chain_with(&task, head, rules, Some(commit)) {
                return Ok(Err(why));
            }
            review.writer_aside = Some(crate::review::WriterAside {
                pr,
                head: head.into(),
                commit: commit.into(),
                asked,
                published: false,
            });
            let trigger = hub.events_tail().await?.seq;
            review.refresh(&task, trigger, None, rules, &self.landing);
            j.save(hub, Some(rev)).await?;
        }
        let trigger = hub.events_tail().await?.seq;
        Box::pin(self.route(hub, &task, trigger)).await?;
        Ok(Ok(vec![format!("detached writer line at {commit}")]))
    }

    /// `--over`, where a bind of the worker is open on a host whose bridge does
    /// not answer: the bridge of the account's host makes its number void, so
    /// that it binds nothing if it still arrives. `voided` then says so.
    async fn void_elsewhere(
        &self,
        hub: &dyn Hub,
        j: &mut Journal,
        rev: &mut Revision,
        (request, ask): (&str, &Ask),
        voided: &mut Option<String>,
    ) -> Result<Result<(), String>> {
        let Some(step) = &j.row.pending else {
            return Ok(Ok(()));
        };
        let Ok(pick) = &step.choice else {
            return Ok(Ok(()));
        };
        let rules = self.reading.rules(hub).await?;
        let account = ask.account.as_deref().unwrap_or_default();
        let Some(host) = rules.rules.accounts.get(account).map(|a| a.host.as_str()) else {
            return Ok(Err(format!("the rules have no account {account}")));
        };
        // One on this host is finished by its own bridge, and so is one whose
        // decision is out.
        if pick.binding.host == host || hub.fetch(&step.id()).await?.is_some() {
            return Ok(Ok(()));
        }
        let bind = step.request().of_life(j.row.life());
        let mut evidence = reconcile((hub, &self.reading), &bind, "", &mut None).await?;
        if evidence == Evidence::Unknown {
            let until = hub.clock().now() + chrono::Duration::seconds(self.bind_seconds().into());
            let answer = self.reading.ask(hub, bind.void_at(host), until).await?;
            evidence = reconcile((hub, &self.reading), &bind, "", &mut None).await?;
            ensure!(
                evidence != Evidence::Unknown || !matches!(answer, Answer::NoAnswer { .. }),
                "the bridge of {host} did not answer"
            );
        }
        match evidence {
            Evidence::Unknown => bail!("the bridge of {host} did not make the open bind void"),
            // It was written after all. On record, it is finished as any other.
            Evidence::Written => {
                hub.publish(step.decision_event()).await?;
                return Ok(Ok(()));
            }
            Evidence::Voided => (),
        }
        let (worker, binding) = (step.worker.clone(), pick.binding.clone());
        let what = format!(
            "the open bind {} on {}, whose bridge does not answer: its number is void",
            binding.number, binding.host
        );
        *voided = Some(what.clone());
        let (asked, in_place) = (step.asked.is_some(), step.in_place());
        let incomplete = step.incomplete_labels && !in_place;
        j.reservations
            .retain(|(w, b)| *w != worker || *b != binding);
        if incomplete {
            j.row.work.class = None;
        }
        if !asked && !in_place {
            // If this step is refused, the task waits on for a place.
            j.row.wants_room = true;
        }
        j.row.voided = Some(Box::new(Voided {
            request: request.into(),
            what,
        }));
        j.row.renewal = j.row.awaits.map(|_| step.id());
        j.row.pending = None;
        j.row.deferred = None;
        if asked {
            j.row.stepped = None;
        }
        *rev = j.save(hub, Some(*rev)).await?;
        j.row.renew_wait(hub).await?;
        let task = &j.row.task;
        let changed = again::step(hub, task, *rev, 0, None).await?;
        self.bind_over(hub, task).await?;
        if changed {
            self.sync_wait(hub, task).await?;
        }
        Ok(Ok(()))
    }

    /// Save a new step, then carry it out.
    pub(super) async fn take_up(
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
        if again::step(hub, &j.row.task, rev, tail, Some(later)).await? {
            self.reading.invalidate_retries();
        }
        let rev = j.save(hub, Some(rev)).await?;
        let (outcome, _) = self.carry_out(hub, &mut j, rev, false, None).await?;
        Ok(match outcome {
            Handled::Done => Ok(set_aside),
            Handled::Refused(why) | Handled::Stuck(why) => Err(why),
        })
    }

    /// Take up the row's open step, whose bind or note may be out already. With
    /// `park`, an event's place, the row keeps a refusal until it is on record.
    pub(super) async fn resume(
        &self,
        hub: &dyn Hub,
        j: &mut Journal,
        rev: Revision,
        park: Option<u64>,
    ) -> Result<(Handled, Revision)> {
        self.carry_out(hub, j, rev, true, park).await
    }

    async fn carry_out(
        &self,
        hub: &dyn Hub,
        j: &mut Journal,
        mut rev: Revision,
        retry: bool,
        park: Option<u64>,
    ) -> Result<(Handled, Revision)> {
        let open = j.row.stepped.as_ref().and_then(|s| s.open_review());
        let order = open.cloned();
        let step = j.row.stepped.as_ref().filter(|s| !s.done);
        let turn = step.is_some_and(|s| s.asked.seat.is_some());
        let waited = step.filter(|s| s.asked.wait).map(Stepped::role);
        let admission = j.row.pending.as_ref().and_then(Step::admission);
        let outcome = if let Some(renewal) = step.and_then(|s| s.read.as_deref()) {
            let push = renewal.push;
            Box::pin(self.send_read(hub, j, &mut rev, push)).await?
        } else if let Some(order) = &order {
            Box::pin(self.ask_again(hub, j, order)).await?
        } else if let Some(pending) = &j.row.pending {
            // A refusal clears the pending step. Keep its stable ID for the wake.
            let renewal = (retry && j.row.awaits.is_some()).then(|| pending.id());
            let outcome = self.resolve(hub, j, &mut rev, retry).await?;
            if outcome != Handled::Done {
                j.row.renewal = renewal;
            }
            outcome
        } else {
            self.one_more_turn(hub, j).await?
        };
        if let Some(step) = j.row.stepped.as_mut().filter(|s| !s.done) {
            if outcome == Handled::Done {
                step.done = true;
                step.review = None;
                step.read = None;
            } else {
                if let Some(renewal) = step.read.take() {
                    j.row.routing.read = Some(renewal.previous);
                    if let Handled::Refused(why) = &outcome {
                        j.row
                            .refused_binds
                            .insert(step.asked.request.clone(), why.clone());
                    }
                }
                // The controller's word gave no turn, so it can be given again.
                j.row.one_more.take_back(&step.asked.request);
                j.row.stepped = None;
            }
        }
        if let (Some(role), Handled::Refused(why) | Handled::Stuck(why)) = (waited, &outcome) {
            j.row.owe_refused(role, why);
        } else if let (Some(at), Handled::Refused(why) | Handled::Stuck(why)) = (park, &outcome) {
            j.row.unassigned = Some(Unassigned {
                admission,
                review: order.is_some(),
                turn,
                ..self.unassigned(at, why, false)
            });
        }
        j.row.drop_stale_wait();
        rev = j.save(hub, Some(rev)).await?;
        self.state_wait(hub, j, &mut rev).await?;
        // An earlier publication could be consumed with the bind still open.
        // Keep the timer until the saved refusal's wake is out.
        j.row.renew_wait(hub).await?;
        let changed = again::step(hub, &j.row.task, rev, 0, None).await?;
        self.bind_over(hub, &j.row.task).await?;
        if changed {
            self.sync_wait(hub, &j.row.task).await?;
        }
        Ok((outcome, rev))
    }

    /// The note first, then the decision that names it, as for a send-back.
    async fn one_more_turn(&self, hub: &dyn Hub, j: &mut Journal) -> Result<Handled> {
        let task = &j.row.task;
        let step = j.row.stepped.as_ref().context("no open step")?;
        let to = task.worker("impl").seat();
        let note = step.asked.note(task, step.class);
        let id = note.id.clone();
        let seq = match self.kept.on_record_to(hub, &note, Some(&to)).await? {
            Some(seq) => seq,
            None if j.row.work.ended => return Ok(Handled::Refused("the task is over".into())),
            None if !j.row.one_more.stands(&step.asked) => {
                return Ok(Handled::Refused(routing::GONE.into()));
            }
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
        reason += &format!("; {}: {}", step.asked.who(), step.asked.reason);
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
        if self.kept.on_record(hub, &decision).await?.is_none() {
            self.kept.publish(hub, decision).await?;
        }
        j.row.last_note = id;
        Ok(Handled::Done)
    }
}
