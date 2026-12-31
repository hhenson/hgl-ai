//! A Ready that the forge adaptor refused (#3613). It is handed back once: to
//! the task's bound implementor if the worker can put it right, else to the
//! controller. There is often no pull request yet, so it goes by the task and
//! not by a candidate.
//!
//! What to say is saved in the task's row first, under IDs made from the
//! refusal's place, so a cut hand-back is finished and never made twice.
use super::sendback::{Item, fit};
use super::*;
use crate::{
    dispatch::step::noted,
    events::Unserved,
    evt::{step_at, steps_between},
    redact::quoted,
};
use hgl_ai_kit::{EventStep, Place, Time, hub::NOTES};

const REFUSED: &str = "evt.forge.refused";

const RULE: &str = "ready-refused";
/// What `note.escalate.v1` allows for its text.
pub(super) const ESCALATION: usize = 8192;

/// Kept until its decision and its note are out.
#[derive(Clone, Serialize, Deserialize)]
pub(in crate::dispatch) struct HandBack {
    /// The refusal's EVT place.
    trigger: u64,
    /// The EVT that this place is of.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    trigger_in: Option<Origin>,
    /// What tells its IDs from those of a refusal at the same place of another
    /// EVT. One that an earlier version saved keeps the IDs that it had.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    mark: Option<String>,
    /// The refused Ready's EVT place.
    ready: u64,
    /// The EVT that this place is of.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    ready_in: Option<Origin>,
    head: String,
    /// None if an earlier version saved it and EVT no longer holds the refusal.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    cause: Option<String>,
    pr: Option<u64>,
    /// The implementor or the controller. None if the rules name no controller.
    to: Option<Seat>,
    reason: String,
    text: String,
}

/// The decision's ID. An earlier version gave it no `mark`.
fn id(task: &Task, trigger: u64, mark: Option<&str>) -> String {
    let scope = crate::review::scope(task);
    match mark {
        Some(mark) => format!("unserved-{trigger}-{mark}-{scope}"),
        None => format!("unserved-{trigger}-{scope}"),
    }
}

/// How the note names a refusal: its Ready, its cause and its own place.
fn stated(ready: u64, cause: &str, trigger: u64) -> String {
    format!("The forge adaptor refused the Ready at EVT {ready}, cause {cause} (EVT {trigger}):")
}

impl HandBack {
    fn new(
        task: &Task,
        (place, ready): (At, At),
        r: &Unserved,
        (to, again): (Option<Seat>, bool),
        tuning: &Tuning,
    ) -> Self {
        let trigger = place.seq;
        let shown = |s: &str| quoted(&single_line(s, tuning.lander_text_bytes), usize::MAX);
        let mut parts = vec![format!("\n{}", shown(&r.line))];
        if !r.paths.is_empty() {
            parts.push("\nPaths:\n\n".into());
            parts.extend(r.paths.iter().map(|p| shown(p)));
        }
        let item = Item {
            seq: trigger,
            head: format!("\n{}\n", stated(ready.seq, &r.cause, trigger)),
            parts,
        };
        let Task { repo, issue } = task;
        let worker = matches!(to, Some(Seat::Worker { .. }));
        let (title, room) = if worker {
            let title = format!(
                "[coord] Sendback {repo}#{issue} at {}: refused Ready. It stays refused: \
                 put it right and send a new Ready.\n",
                r.head
            );
            (title, tuning.sendback_note_bytes)
        } else {
            let title = format!(
                "[coord] Escalated to controller: {repo}#{issue} at {}.\n",
                r.head
            );
            (title, tuning.sendback_note_bytes.min(ESCALATION))
        };
        let who = match &to {
            Some(seat) if worker => format!("; {} stays bound", seat.written()),
            _ if again => "; its worker was told of this cause at this head before".into(),
            _ if r.worker => "; no worker is bound to put it right".into(),
            _ => String::new(),
        };
        let reason = format!("the forge refused the Ready, {}{who}: {}", r.cause, r.line);
        Self {
            trigger,
            trigger_in: place.origin,
            mark: place.mark(),
            ready: ready.seq,
            ready_in: ready.origin,
            head: r.head.clone(),
            cause: Some(r.cause.clone()),
            pr: r.pr,
            to,
            reason: single_line(&reason, tuning.escalation_bytes),
            text: fit(title, &[item], room),
        }
    }

    fn ready(&self) -> At {
        At {
            seq: self.ready,
            origin: self.ready_in,
        }
    }

    /// The place of the refusal.
    fn place(&self) -> At {
        At {
            seq: self.trigger,
            origin: self.trigger_in,
        }
    }

    /// The refusal itself, if today's EVT holds it.
    async fn refusal(&self, hub: &dyn Hub) -> Result<Option<Box<Message>>> {
        let EventStep::Event(m) = step_at(hub, REFUSED, self.trigger).await? else {
            return Ok(None);
        };
        let head = m.env.about.as_ref().and_then(|a| a.head.as_ref());
        let same = head == Some(&self.head) && At::read(hub, &m).await?.is(&self.place());
        Ok(same.then_some(m))
    }

    /// The causes of its Ready that a controller has a note of, by the other
    /// refusals of it in EVT: an earlier version did not keep them.
    async fn escalated_already(
        &self,
        hub: &dyn Hub,
        task: &Task,
        reads: usize,
    ) -> Result<Vec<(String, Seat)>> {
        let mut found = Vec::new();
        let Some(own) = self.refusal(hub).await? else {
            return Ok(found);
        };
        for m in self.others(hub, task, &own, reads).await? {
            let Some(cause) = m.body["cause"].as_str() else {
                continue;
            };
            if let Some(to) = self.escalated_to(hub, task, &m, cause).await? {
                found.push((cause.to_owned(), to));
            }
        }
        Ok(found)
    }

    /// The other refusals of its Ready. The task's timeline has the decision on
    /// each, wherever it is. State can have yet to fold it, so without one there
    /// the places beside this refusal are read: the forge publishes the two in a
    /// row. How long EVT is does not matter to either.
    async fn others(
        &self,
        hub: &dyn Hub,
        task: &Task,
        own: &Message,
        reads: usize,
    ) -> Result<Vec<Box<Message>>> {
        let other = |step: EventStep| match step {
            EventStep::Event(m)
                if m.body["ready"] == own.body["ready"] && m.place.seq != self.trigger =>
            {
                Some(m)
            }
            _ => None,
        };
        let mut others = Vec::new();
        let (rows, _) = crate::timeline::events(hub, task, "evt.coordinator.decision").await?;
        for (id, _) in rows {
            let place = id
                .strip_prefix("unserved-")
                .and_then(|id| id.split('-').next());
            if let Some(seq) = place.and_then(|seq| seq.parse().ok()) {
                others.extend(other(step_at(hub, REFUSED, seq).await?));
            }
        }
        if others.is_empty() {
            let near = reads as u64;
            let through = hub.events_tail().await?.seq.min(self.trigger + near);
            let range = (self.trigger.saturating_sub(near + 1), through);
            let each = |step| others.extend(other(step));
            steps_between(hub, REFUSED, range, reads, each).await?;
        }
        Ok(others)
    }

    /// The controller that has the note of this refusal `m` of the same Ready.
    async fn escalated_to(
        &self,
        hub: &dyn Hub,
        task: &Task,
        m: &Message,
        cause: &str,
    ) -> Result<Option<Seat>> {
        let at = At::read(hub, m).await?;
        let mark = at.mark();
        for mark in [mark.as_deref(), None] {
            let id = format!("note-{}", id(task, at.seq, mark));
            let Some(note) = hub.fetch(&id).await? else {
                continue;
            };
            // Without a mark it can be of a refusal at this place of an EVT that
            // has gone.
            let named = stated(self.ready, cause, at.seq);
            let own = mark.is_some()
                || at
                    .origin
                    .zip(note.accepted_at())
                    .is_some_and(|(o, t)| o.can_answer_at(t))
                    && note.env.about.as_ref().and_then(|a| a.head.as_ref()) == Some(&self.head)
                    && note.body["text"]
                        .as_str()
                        .is_some_and(|t| t.contains(&named));
            if let Some(to @ Seat::Control { .. }) = note.env.recipient().filter(|_| own) {
                return Ok(Some(to));
            }
        }
        Ok(None)
    }

    /// Find the EVT of its Ready if an earlier version saved it without, and
    /// that of the refusal as far as can be told. Its cause is read there.
    pub(in crate::dispatch) async fn date(
        &mut self,
        hub: &dyn Hub,
        history: &History,
        saved: Option<Time>,
    ) -> Result<()> {
        if self.ready_in.is_none() {
            self.ready_in = history.ready_origin(hub, &self.head, self.ready).await?;
        }
        if self.trigger_in.is_none() {
            self.trigger_in = Origin::left(hub, self.trigger, saved).await?;
        }
        if self.cause.is_none()
            && let Some(m) = self.refusal(hub).await?
        {
            self.cause = m.body["cause"].as_str().map(str::to_owned);
        }
        Ok(())
    }

    fn worker(&self) -> Option<&Seat> {
        self.to
            .as_ref()
            .filter(|s| matches!(s, Seat::Worker { .. }))
    }

    fn about(&self, task: &Task) -> About {
        About {
            repo: Some(task.repo.clone()),
            issue: Some(task.issue),
            pr: self.pr,
            head: Some(self.head.clone()),
            ..About::default()
        }
    }

    fn id(&self, task: &Task) -> String {
        id(task, self.trigger, self.mark.as_deref())
    }

    fn note_id(&self, task: &Task) -> String {
        format!("note-{}", self.id(task))
    }

    fn addressed(&self, task: &Task, note: Draft) -> Draft {
        note.id(self.note_id(task)).about(About {
            step: Some(self.id(task)),
            ..self.about(task)
        })
    }

    /// A send-back's decision names its note. An escalation's comes first.
    fn decision(&self, task: &Task, note: Option<&Message>) -> Draft {
        let to = match &self.to {
            Some(Seat::Control { name }) => Some(name),
            _ => None,
        };
        let mut body = json!({"trigger":self.trigger,"rule":RULE,"action":"escalate","to":to,
            "reason":self.reason,"candidates":[],
            "state":if self.to.is_some() {"applied"} else {"not-acted"}});
        if let Some(note) = note {
            body["action"] = json!("sendback");
            body["worker"] = json!(self.to);
            body["note"] = noted(note);
        }
        Draft::new("evt.coordinator.decision", body)
            .v(2)
            .id(self.id(task))
            .about(self.about(task))
    }
}

/// The newest Ready that the forge refused, and whether its worker was told.
#[derive(Serialize, Deserialize)]
pub(in crate::dispatch) struct RefusedReady {
    at: u64,
    /// The EVT that this place is of.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    origin: Option<Origin>,
    pub to_worker: bool,
    #[serde(default)]
    head: String,
    #[serde(default)]
    cause: String,
    /// The causes at this head whose note the worker has.
    #[serde(default)]
    causes: BTreeSet<String>,
    /// The causes of this one Ready that a controller has a note of, each with
    /// its seat. The forge can state one refusal to both seats (#7358). None if
    /// an earlier version saved it: then the hub tells.
    #[serde(default)]
    escalated: Option<Vec<(String, Seat)>>,
    /// The refusals of this Ready that made no note since the controller had one.
    /// Given again, they are not judged anew, whoever is bound then.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    settled: Vec<At>,
}

impl RefusedReady {
    /// The place of the Ready.
    pub(super) fn ready(&self) -> At {
        At {
            seq: self.at,
            origin: self.origin,
        }
    }

    /// Whether the controller that this is for has a note of the same refusal.
    fn has_told(&self, back: &HandBack) -> bool {
        let mut told = self.escalated.iter().flatten();
        self.ready().is(&back.ready())
            && told.any(|(c, to)| back.cause.as_ref() == Some(c) && back.to.as_ref() == Some(to))
    }

    /// Its seat has the note.
    fn told(&mut self, back: &HandBack) {
        let Some(cause) = back.cause.clone() else {
            return;
        };
        if !self.ready().is(&back.ready()) || self.has_told(back) {
            return;
        }
        if back.worker().is_some() {
            self.causes.insert(cause);
        } else if let (Some(told), Some(to)) = (&mut self.escalated, &back.to) {
            told.push((cause, to.clone()));
        }
    }

    /// Find the EVT of its Ready if an earlier version saved it without. A row
    /// that names no head either is compared by the place.
    pub(in crate::dispatch) async fn date(
        &mut self,
        hub: &dyn Hub,
        history: &History,
    ) -> Result<()> {
        if self.origin.is_none() && !self.head.is_empty() {
            self.origin = history.ready_origin(hub, &self.head, self.at).await?;
        }
        Ok(())
    }
}

enum Handed {
    /// Nothing is left to do. True if its seat has the note.
    Over(bool),
    /// It would go out, but by an old reading of what holds the task.
    Unsure,
    /// Escalations are held back, the settings only follow the repository, or a
    /// question to the owner is open.
    Waits,
}

/// The head that the forge has of the worker's branch, by the last turn that
/// proves its push. A turn that cannot write can be a probe on its own branch.
fn pushed(doc: &Value) -> Option<&str> {
    let turns = doc["turns"].as_array()?.iter().rev();
    turns
        .filter(|turn| turn["body"]["can_write"] == true)
        .find_map(pin::pushed_head)
}

impl Row {
    /// Whether this refusal is of a head that the branch has left (`moved`), and
    /// the present head has a Ready build or its release run that is open or has
    /// passed. Its answer moves the task on, and a turn for the refusal would
    /// only move the head again (#7316).
    async fn moved_on(&self, hub: &dyn Hub, back: &HandBack, reads: usize) -> Result<bool> {
        let refused = self.refused_ready.as_ref();
        if !refused.is_some_and(|r| r.cause == "moved" && r.ready().is(&back.ready())) {
            return Ok(false);
        }
        let worker = self.task.worker("impl");
        let Some(doc) = closing::worker_doc(hub, &worker).await? else {
            return Ok(false);
        };
        let now = pushed(&doc);
        for ask in doc["asks"].as_array().into_iter().flatten() {
            if ask["kind"] == "build"
                && ask["purpose"] == "ready"
                && self
                    .builds_now(hub, &doc, ask, (now, &back.head), reads)
                    .await?
            {
                return Ok(true);
            }
        }
        let Some(now) = now.filter(|now| *now != back.head) else {
            return Ok(false);
        };
        // The running turn took in the pass, and its Ready is still to come.
        let matched = doc["turn"]["matched"].as_object();
        let matched = matched.into_iter().flat_map(|m| m.values());
        let admitted: Vec<_> = matched.filter(|ask| ask["purpose"] == "ready").collect();
        tested::passed_at(hub, &self.routing.tested, &admitted, now, reads).await
    }

    /// Whether this open ask is for the present head and still gets an answer.
    async fn builds_now(
        &self,
        hub: &dyn Hub,
        doc: &Value,
        ask: &Value,
        (now, refused): (Option<&str>, &str),
        reads: usize,
    ) -> Result<bool> {
        let Some(head) = rerun::builds_at(hub, ask, &self.reruns, reads).await? else {
            return Ok(false);
        };
        // A turn asks at the head that it pushed, before its own end is on record.
        let running = ask["turn"].is_string() && ask["turn"] == doc["turn"]["id"];
        Ok(head != refused && (running || now == Some(head.as_str())))
    }

    /// Drop any pending refused-Ready escalation whose decision is already out
    /// once a later turn of the implementor has started.
    pub(super) async fn drop_unserved_escalations(
        &mut self,
        hub: &dyn Hub,
        started: At,
        seat: &Value,
    ) -> Result<()> {
        if *seat != json!(self.task.worker("impl").seat()) {
            return Ok(());
        }
        let mut keep = Vec::with_capacity(self.unserved.len());
        for back in std::mem::take(&mut self.unserved) {
            let pending = back.worker().is_none()
                && !back.place().newer(&started)
                && hub.fetch(&back.id(&self.task)).await?.is_some();
            if !pending {
                keep.push(back);
                continue;
            }
            // The answer to its note can have been lost.
            let note = hub.fetch(&back.note_id(&self.task)).await?;
            if note.is_some_and(|n| n.env.recipient() == back.to)
                && let Some(refused) = &mut self.refused_ready
            {
                refused.told(&back);
            }
        }
        self.unserved = keep;
        Ok(())
    }

    /// Whether a later turn of the implementor started after this place, across
    /// both newly folded turns and persisted pre-#3677 rows.
    async fn impl_started_after(&self, hub: &dyn Hub, place: At) -> Result<bool> {
        if self
            .one_more
            .impl_started_after(place, |id| self.review.writers.has_ended(id))
        {
            return Ok(true);
        }
        let worker = self.task.worker("impl");
        let seat = json!(worker.seat());
        if self.review.writers.started_after(hub, &seat, place).await? {
            return Ok(true);
        }
        let (rows, _) = crate::timeline::events(hub, &self.task, "evt.bridge.turn").await?;
        for (id, at) in rows {
            if let Some(m) = hub.fetch(&id).await?
                && m.place.seq == at
                && m.body["phase"] == "started"
                && m.body["seat"] == seat
                && At::read(hub, &m).await?.newer(&place)
            {
                return Ok(true);
            }
        }
        Ok(false)
    }
}

impl Handling<'_> {
    /// Judge a refusal and keep what follows from it. Gives why the event
    /// itself is refused.
    pub(in crate::dispatch) async fn unserved(
        &self,
        hub: &dyn Hub,
        j: &mut Journal,
        place: At,
        r: &Unserved,
    ) -> Result<Option<&'static str>> {
        let task = j.row.task.clone();
        let newest = j.row.review.newest_ready();
        let at = match hub.fetch(&r.ready).await? {
            Some(ready) => {
                let head = ready.env.about.as_ref().and_then(|a| a.head.as_ref());
                let own = matches!(fact(&ready), Ok(Fact::Ready(t)) if t == task);
                if !own || head != Some(&r.head) {
                    return Ok(Some("refusal of another task's or head's Ready"));
                }
                At::read(hub, &ready).await?
            }
            // EVT has dropped it. The row still knows the head of the newest, which
            // is another Ready if it came after this refusal.
            None => match newest {
                Some((at, head)) if head == r.head && place.newer(&at) => at,
                _ => return Ok(None),
            },
        };
        if j.row.closing.stale(at, &Fact::Other)
            || newest.is_some_and(|(newest, _)| newest.newer(&at))
            || j.row.unserved.iter().any(|h| h.place().is(&place))
        {
            return Ok(None);
        }
        let refused = j.row.refused_ready.as_ref();
        if refused.is_some_and(|r| r.settled.iter().any(|at| at.is(&place))) {
            return Ok(None);
        }
        let mark = place.mark();
        for mark in [mark.as_deref(), None] {
            if hub.fetch(&id(&task, place.seq, mark)).await?.is_some() {
                return Ok(None);
            }
        }
        let worker = task.worker("impl");
        let bound = r.worker
            && j.taken(hub)
                .await?
                .workers
                .get(&worker)
                .is_some_and(|h| !h.cleared && h.current.is_some());
        // A new Ready at the same head that fails the same way would go back
        // and forth for good.
        let old = j.row.refused_ready.take().filter(|old| old.head == r.head);
        let (causes, escalated, settled) = match old {
            Some(old) if old.ready().is(&at) => (old.causes, old.escalated, old.settled),
            old => {
                let causes = old.map(|old| old.causes).unwrap_or_default();
                (causes, Some(Vec::new()), Vec::new())
            }
        };
        let again = r.worker && causes.contains(&r.cause);
        let to_worker = bound && !again;
        let to = if to_worker {
            Some(worker.seat())
        } else {
            control(&rules(hub).await?, "controller")
        };
        let to = (to, again);
        let back = HandBack::new(&task, (place, at), r, to, &self.tuning.get());
        j.row.refused_ready = Some(RefusedReady {
            at: at.seq,
            origin: at.origin,
            to_worker,
            head: r.head.clone(),
            cause: r.cause.clone(),
            causes,
            escalated,
            settled,
        });
        j.row.unserved.push(back);
        Ok(None)
    }

    /// Send what is kept. A newer Ready, the task's end or, for a Ready that the
    /// branch has left, the Ready work of its present head takes back what did not
    /// go out; a note that did still gets its decision.
    pub(in crate::dispatch) async fn hand_back(
        &self,
        hub: &dyn Hub,
        j: &mut Journal,
        rev: &mut Revision,
        trigger: u64,
    ) -> Result<()> {
        let mut at = 0;
        while let Some(back) = j.row.unserved.get(at).cloned() {
            let reads = self.tuning.get().history_reads;
            let newest = j.row.review.newest_ready();
            let held = self.landing.followed(&j.row.task.repo) || j.row.held;
            let mut current =
                !j.row.work.ended && newest.is_none_or(|(at, _)| !at.newer(&back.ready()));
            // While it is held nothing goes out, and this is asked again after.
            if current && !held {
                current = !Box::pin(j.row.moved_on(hub, &back, reads)).await?;
            }
            let refused = j.row.refused_ready.as_mut();
            if let Some(r) = refused.filter(|r| r.ready().is(&back.ready())) {
                if r.escalated.is_none() && current && !held && back.worker().is_none() {
                    let already = back.escalated_already(hub, &j.row.task, reads).await?;
                    r.escalated = Some(already);
                }
                // The other event of this refusal has told the controller.
                if r.has_told(&back) {
                    r.settled.push(back.place());
                    j.row.unserved.remove(at);
                    *rev = j.save(hub, Some(*rev)).await?;
                    continue;
                }
            }
            match self.hand(hub, j, &back, current, held).await? {
                Handed::Unsure => {
                    self.held_now(hub, j, rev, trigger).await?;
                }
                Handed::Waits => {
                    at += 1;
                    continue;
                }
                Handed::Over(told) => {
                    if told {
                        if back.worker().is_some() {
                            j.row.last_note = Some(back.note_id(&j.row.task));
                        }
                        if let Some(refused) = &mut j.row.refused_ready {
                            refused.told(&back);
                        }
                    }
                    j.row.unserved.remove(at);
                    *rev = j.save(hub, Some(*rev)).await?;
                }
            }
        }
        Ok(())
    }

    async fn hand(
        &self,
        hub: &dyn Hub,
        j: &Journal,
        back: &HandBack,
        current: bool,
        held: bool,
    ) -> Result<Handed> {
        let task = &j.row.task;
        if let Some(to) = back.worker() {
            let note = Draft::new("note.sendback", json!({"text":back.text}));
            let note = back.addressed(task, note);
            let seq = match published(hub, &note, Some(to)).await? {
                Some(seq) => seq,
                None if !current => return Ok(Handed::Over(false)),
                None if held => return Ok(Handed::Waits),
                None if !j.held_fresh() => return Ok(Handed::Unsure),
                None => self.notes.send(hub, to, note).await?,
            };
            let note = hub
                .read_at(&Place::new(NOTES, seq))
                .await?
                .context("send-back note unavailable")?;
            let decision = back.decision(task, Some(&note));
            if published(hub, &decision, None).await?.is_none() {
                hub.publish(decision).await?;
            }
            return Ok(Handed::Over(true));
        }
        let decision = back.decision(task, None);
        let decided = published(hub, &decision, None).await?.is_some();
        if !decided {
            if !current {
                return Ok(Handed::Over(false));
            }
            if held {
                return Ok(Handed::Waits);
            }
            hub.publish(decision).await?;
        }
        let Some(to) = back.to.as_ref().filter(|_| current) else {
            return Ok(Handed::Over(false));
        };
        let note = self.notes.escalation(json!({"text":back.text}));
        let note = note.map(|note| back.addressed(task, note));
        // It can be out from before a cut.
        if let Some(note) = &note
            && published(hub, note, Some(to)).await?.is_some()
        {
            return Ok(Handed::Over(true));
        }
        if decided && j.row.impl_started_after(hub, back.place()).await? {
            return Ok(Handed::Over(false));
        }
        if control(&rules(hub).await?, "controller").as_ref() != Some(to) {
            return Ok(Handed::Over(false));
        }
        let Some(note) = note.filter(|_| !held) else {
            return Ok(Handed::Waits);
        };
        self.notes.send(hub, to, note).await?;
        Ok(Handed::Over(true))
    }
}
