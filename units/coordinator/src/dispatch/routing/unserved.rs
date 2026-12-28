//! A Ready that the forge adaptor refused (#3613). It is handed back once: to
//! the task's bound implementor if the worker can put it right, else to the
//! controller. There is often no pull request yet, so it goes by the task and
//! not by a candidate.
//!
//! What to say is saved in the task's row first, under IDs made from the
//! refusal's place, so a cut hand-back is finished and never made twice.
use super::sendback::{Item, fit};
use super::*;
use crate::{dispatch::step::noted, events::Unserved, redact::quoted};
use hgl_ai_kit::{Place, hub::NOTES};

const RULE: &str = "ready-refused";
/// What `note.escalate.v1` allows for its text.
pub(super) const ESCALATION: usize = 8192;

/// Kept until its decision and its note are out.
#[derive(Clone, Serialize, Deserialize)]
pub(in crate::dispatch) struct HandBack {
    /// The refusal's EVT place.
    trigger: u64,
    /// The refused Ready's EVT place.
    ready: u64,
    /// The EVT that this place is of.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    ready_in: Option<Origin>,
    head: String,
    pr: Option<u64>,
    /// The implementor or the controller. None if the rules name no controller.
    to: Option<Seat>,
    reason: String,
    text: String,
}

fn id(task: &Task, trigger: u64) -> String {
    format!("unserved-{trigger}-{}", crate::review::scope(task))
}

impl HandBack {
    fn new(
        task: &Task,
        (trigger, ready): (u64, At),
        r: &Unserved,
        (to, again): (Option<Seat>, bool),
        tuning: &Tuning,
    ) -> Self {
        let shown = |s: &str| quoted(&single_line(s, tuning.lander_text_bytes), usize::MAX);
        let mut parts = vec![format!("\n{}", shown(&r.line))];
        if !r.paths.is_empty() {
            parts.push("\nPaths:\n\n".into());
            parts.extend(r.paths.iter().map(|p| shown(p)));
        }
        let item = Item {
            seq: trigger,
            head: format!(
                "\nThe forge adaptor refused the Ready at EVT {}, cause {} (EVT {trigger}):\n",
                ready.seq, r.cause
            ),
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
            ready: ready.seq,
            ready_in: ready.origin,
            head: r.head.clone(),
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

    /// Find the EVT of its Ready if an earlier version saved it without.
    pub(in crate::dispatch) async fn date(
        &mut self,
        hub: &dyn Hub,
        history: &History,
    ) -> Result<()> {
        if self.ready_in.is_none() {
            self.ready_in = history.ready_origin(hub, &self.head, self.ready).await?;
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

    fn note_id(&self, task: &Task) -> String {
        format!("note-{}", id(task, self.trigger))
    }

    fn addressed(&self, task: &Task, note: Draft) -> Draft {
        note.id(self.note_id(task)).about(About {
            step: Some(id(task, self.trigger)),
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
            .id(id(task, self.trigger))
            .about(self.about(task))
    }
}

/// The newest Ready that the forge refused, and whether its worker was told.
#[derive(Serialize, Deserialize)]
pub(in crate::dispatch) struct RefusedReady {
    pub at: u64,
    pub to_worker: bool,
    #[serde(default)]
    head: String,
    #[serde(default)]
    cause: String,
    /// The causes at this head whose note the worker has.
    #[serde(default)]
    causes: BTreeSet<String>,
}

enum Handed {
    /// Nothing is left to do. True if the implementor has the note.
    Over(bool),
    /// It would go out, but by an old reading of what holds the task.
    Unsure,
    /// Escalations are held back, the settings only follow the repository, or a
    /// question to the owner is open.
    Waits,
}

impl Row {
    /// Drop any pending refused-Ready escalation whose decision is already out
    /// once a later turn of the implementor has started.
    pub(super) async fn drop_unserved_escalations(
        &mut self,
        hub: &dyn Hub,
        trigger: u64,
        seat: &Value,
    ) -> Result<()> {
        if *seat != json!(self.task.worker("impl").seat()) {
            return Ok(());
        }
        let mut keep = Vec::with_capacity(self.unserved.len());
        for back in std::mem::take(&mut self.unserved) {
            let pending = back.worker().is_none()
                && back.trigger <= trigger
                && hub.fetch(&id(&self.task, back.trigger)).await?.is_some();
            if !pending {
                keep.push(back);
            }
        }
        self.unserved = keep;
        Ok(())
    }

    /// Whether a later turn of the implementor started after `trigger`, across
    /// both newly folded turns and persisted pre-#3677 rows.
    async fn impl_started_after(&self, hub: &dyn Hub, trigger: u64) -> Result<bool> {
        if self
            .one_more
            .impl_started_after(trigger, |id| self.review.writers.has_ended(id))
        {
            return Ok(true);
        }
        let worker = self.task.worker("impl");
        let seat = json!(worker.seat());
        if self
            .review
            .writers
            .started_after(hub, &seat, trigger)
            .await?
        {
            return Ok(true);
        }
        let (rows, _) = crate::timeline::events(hub, &self.task, "evt.bridge.turn").await?;
        for (id, at) in rows {
            if at > trigger
                && let Some(m) = hub.fetch(&id).await?
                && m.body["phase"] == "started"
                && m.body["seat"] == seat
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
        trigger: u64,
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
            // EVT has dropped it. The row still knows the head of the newest.
            None => match newest {
                Some((at, head)) if head == r.head => at,
                _ => return Ok(None),
            },
        };
        if j.row.closing.stale(at, &Fact::Other)
            || newest.is_some_and(|(newest, _)| newest.newer(&at))
            || j.row.unserved.iter().any(|h| h.trigger == trigger)
            || hub.fetch(&id(&task, trigger)).await?.is_some()
        {
            return Ok(None);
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
        let causes = old.map(|old| old.causes).unwrap_or_default();
        let again = r.worker && causes.contains(&r.cause);
        let to_worker = bound && !again;
        let to = if to_worker {
            Some(worker.seat())
        } else {
            control(&rules(hub).await?, "controller")
        };
        let to = (to, again);
        let back = HandBack::new(&task, (trigger, at), r, to, &self.tuning.get());
        j.row.refused_ready = Some(RefusedReady {
            at: at.seq,
            to_worker,
            head: r.head.clone(),
            cause: r.cause.clone(),
            causes,
        });
        j.row.unserved.push(back);
        Ok(None)
    }

    /// Send what is kept. A newer Ready or the task's end takes back what did
    /// not go out; a note that did still gets its decision.
    pub(in crate::dispatch) async fn hand_back(
        &self,
        hub: &dyn Hub,
        j: &mut Journal,
        rev: &mut Revision,
        trigger: u64,
    ) -> Result<()> {
        let mut at = 0;
        while let Some(back) = j.row.unserved.get(at).cloned() {
            let newest = j.row.review.newest_ready();
            let current =
                !j.row.work.ended && newest.is_none_or(|(at, _)| !at.newer(&back.ready()));
            let held = self.landing.followed(&j.row.task.repo) || j.row.held;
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
                        j.row.last_note = Some(back.note_id(&j.row.task));
                        let refused = j.row.refused_ready.as_mut();
                        if let Some(r) = refused.filter(|r| r.at == back.ready) {
                            r.causes.insert(r.cause.clone());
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
        if decided && j.row.impl_started_after(hub, back.trigger).await? {
            return Ok(Handed::Over(false));
        }
        if control(&rules(hub).await?, "controller").as_ref() != Some(to) {
            return Ok(Handed::Over(false));
        }
        let Some(note) = self.notes.escalation(json!({"text":back.text})) else {
            return Ok(Handed::Waits);
        };
        let note = back.addressed(task, note);
        if published(hub, &note, Some(to)).await?.is_none() {
            if held {
                return Ok(Handed::Waits);
            }
            self.notes.send(hub, to, note).await?;
        }
        Ok(Handed::Over(false))
    }
}
