//! The end of a task. One landing or one confirmed closure ends it. The
//! end and its recipients are saved with the pool, so the place in N and
//! every limit are free before any note is sent. Delivery then resumes from
//! that record. The bridge clears each worker, and roles owns its last turn.
use super::*;
use crate::events::Landing;
use hgl_ai_kit::{About, Draft, Seat};
use serde_json::json;
use sha2::{Digest, Sha256};

#[derive(Default, Serialize, Deserialize)]
pub(super) struct Closing {
    // The newest opening of the issue. An older closure is out of date.
    opened: u64,
    // Where this lifetime began, after an earlier one ended.
    started: u64,
    // Pull requests of earlier lifetimes.
    retired: BTreeSet<u64>,
    end: Option<End>,
}

#[derive(Serialize, Deserialize)]
struct End {
    trigger: u64,
    landing: Option<Landing>,
    recipients: Vec<Recipient>,
    // Binds asked before the end, with no known outcome.
    binds: Vec<Asked>,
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
}

impl Asked {
    fn new(b: Bind<'_>) -> Self {
        Self {
            id: b.id,
            trigger: b.trigger,
            worker: b.worker.clone(),
            binding: b.binding.clone(),
        }
    }
    fn bind(&self) -> Bind<'_> {
        Bind {
            id: self.id.clone(),
            trigger: self.trigger,
            worker: &self.worker,
            binding: &self.binding,
        }
    }
}

fn digest(s: &str) -> String {
    format!("{:x}", Sha256::digest(s))[..16].to_owned()
}

impl End {
    fn id(&self, task: &Task) -> String {
        format!("end-{}-{}", self.trigger, crate::review::scope(task))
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
            None => format!("Closed {repo}#{issue}: the issue was closed with no landing."),
        }
    }

    fn decision(&self, task: &Task) -> Draft {
        let body = json!({"trigger":self.trigger,"rule":"task-end","action":self.action(),
            "state":"applied","to":null,"candidates":[],"reason":self.text(task)});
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

/// Whether the document shows this worker or topic of the task in force.
fn in_force(doc: &Value, task: &Task) -> Result<Option<Seat>> {
    if !matches!(doc["seat"]["kind"].as_str(), Some("worker" | "topic")) || doc["cleared"] == true {
        return Ok(None);
    }
    let bound = doc["bindings"]
        .as_array()
        .is_some_and(|b| b.iter().any(|entry| entry["void"] != true));
    if doc["seat"]["kind"] == "worker" && !bound {
        return Ok(None);
    }
    let seat: Seat = serde_json::from_value(doc["seat"].clone())?;
    Ok(owns(&seat, task).then_some(seat))
}

fn owns(seat: &Seat, task: &Task) -> bool {
    matches!(seat, Seat::Worker { repo, issue, .. } | Seat::Topic { repo, issue, .. }
        if *repo == task.repo && *issue == task.issue)
}

impl Closing {
    /// Events of an earlier lifetime, delivered late.
    pub(super) fn stale(&self, trigger: u64, fact: &Fact) -> bool {
        trigger < self.started
            || matches!(fact, Fact::Closed(_, None) if trigger < self.opened)
            || matches!(fact, Fact::Closed(_, Some(l)) if self.retires(l.pr))
            || matches!(fact, Fact::Pull(o) if self.retires(Some(o.number)))
    }

    fn retires(&self, pr: Option<u64>) -> bool {
        pr.is_some_and(|n| self.retired.contains(&n))
    }

    pub(super) fn retire(&mut self, pr: u64) {
        self.retired.insert(pr);
    }

    pub(super) fn open(&mut self, trigger: u64) -> bool {
        let newer = trigger > self.opened;
        self.opened = self.opened.max(trigger);
        newer
    }

    /// An issue opened again after the end starts the next lifetime.
    pub(super) fn reopens(&self, trigger: u64) -> bool {
        self.end.as_ref().is_none_or(|e| trigger > e.trigger)
    }

    pub(super) fn ended_at(&self, trigger: u64) -> bool {
        self.end.as_ref().is_some_and(|e| e.trigger == trigger)
    }

    pub(super) fn next(mut self, trigger: u64) -> Self {
        self.opened = trigger;
        self.started = trigger;
        self.end = None;
        self
    }
}

impl Journal {
    /// End the row's task. The caller saves it in one pool revision.
    pub(super) async fn end(
        &mut self,
        hub: &dyn Hub,
        m: &Message,
        landing: Option<Landing>,
    ) -> Result<()> {
        let trigger = m.place.seq;
        let row = &mut self.row;
        let task = row.task.clone();
        let mut binds = Vec::new();
        if let Some(step) = &row.pending
            && step.choice.is_ok()
        {
            binds.push(Asked::new(step.request()));
        }
        binds.extend(row.routing.asked().map(Asked::new));
        let pr = landing.as_ref().and_then(|l| l.pr);
        let mut end = End {
            trigger,
            landing,
            recipients: Vec::new(),
            binds,
        };
        for doc in documents(hub, "doc.bridge.seat.").await? {
            if let Some(seat) = in_force(&doc, &task)? {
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
        row.closing.retired.extend(pr);
        row.closing.retired.extend(row.review.pull_number());
        row.closing.end = Some(end);
        row.review.close(trigger);
        // The land step stays, marked with how its change ended.
        let mut land = row.routing.land.take();
        if let Some(land) = &mut land {
            land.ended(m);
        }
        row.routing = Default::default();
        row.routing.land = land;
        row.refusals = Default::default();
        row.proofs = Default::default();
        row.ended_asks.clear();
        row.pending = None;
        row.deferred = None;
        row.work = Work {
            ended: true,
            ..Work::default()
        };
        Ok(())
    }
}

impl Dispatch {
    /// Send what the end still owes. Each note is recorded once it is sent,
    /// and its ID finds one whose answer was lost.
    pub(super) async fn close_out(
        &self,
        hub: &dyn Hub,
        j: &mut Journal,
        rev: &mut Revision,
    ) -> Result<()> {
        self.notify(hub, j, rev).await?;
        // An outstanding bind can still be written. Void its number, or
        // clear the worker that it made.
        let Some(end) = &j.row.closing.end else {
            return Ok(());
        };
        if end.binds.is_empty() {
            return Ok(());
        }
        let mut open = Vec::new();
        let mut written = Vec::new();
        for asked in &end.binds {
            match self.revoke(hub, asked).await? {
                Evidence::Written => written.push(asked.worker.seat()),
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
        self.notify(hub, j, rev).await
    }

    async fn notify(&self, hub: &dyn Hub, j: &mut Journal, rev: &mut Revision) -> Result<()> {
        let task = j.row.task.clone();
        loop {
            let Some(end) = &j.row.closing.end else {
                return Ok(());
            };
            let Some(i) = end.recipients.iter().position(|r| !r.sent) else {
                return Ok(());
            };
            let decision = end.decision(&task);
            if routing::published(hub, &decision, None).await?.is_none() {
                hub.publish(decision).await?;
            }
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
    async fn revoke(&self, hub: &dyn Hub, asked: &Asked) -> Result<Evidence> {
        let bind = asked.bind();
        if hub.fetch(&asked.id).await?.is_some() {
            return Ok(Evidence::Written);
        }
        let evidence = reconcile(hub, &bind, "", &mut None).await?;
        if evidence != Evidence::Unknown {
            return Ok(evidence);
        }
        let until = hub.clock().now() + chrono::Duration::seconds(self.bind_seconds.into());
        hub.request(bind.void(), until).await?;
        reconcile(hub, &bind, "", &mut None).await
    }

    /// A seat bound after its task ended gets the same note.
    pub(super) async fn late(
        &self,
        hub: &dyn Hub,
        j: &mut Journal,
        rev: &mut Revision,
        seat: Seat,
    ) -> Result<()> {
        let key = seat.key().map_err(anyhow::Error::msg)?;
        let Some(doc) = hub.doc_get(&format!("doc.bridge.seat.{key}")).await? else {
            return Ok(());
        };
        if let Some(seat) = in_force(&doc.value, &j.row.task)?
            && let Some(end) = &mut j.row.closing.end
        {
            end.add(seat);
            *rev = j.save(hub, Some(*rev)).await?;
        }
        Ok(())
    }

    /// The next lifetime uses the same worker names. Settle the last first.
    pub(super) fn settled(&self, j: &Journal) -> Result<()> {
        ensure!(
            j.row
                .closing
                .end
                .as_ref()
                .is_none_or(|e| e.binds.is_empty() && e.recipients.iter().all(|r| r.sent)),
            "waiting for obsolete bind or void"
        );
        Ok(())
    }
}
