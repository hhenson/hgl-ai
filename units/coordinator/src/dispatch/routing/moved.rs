//! A note that waits for its worker's account (#7128). The bridge states
//! `limited` for an implementor whose account is spent, at each of its state
//! beats. If the end of that wait is stated and further off than
//! `account_wait_seconds`, and the mix offers another account with room, the
//! worker is bound anew there.
//!
//! No note goes out for it. A note is its worker's and not its account's, so the
//! bridge of the new binding gives all that waits, with its findings and results.
//!
//! Which notes wait is read from the task's timeline, which state keeps, so a result
//! of the builder or the tester counts as well as this unit's own notes, also one from
//! before this unit started. The bridge's document of each note then decides.
use super::*;
use crate::{allowance::Offered, events::Moved};
use hgl_ai_kit::clock::utc_stamp;

/// A note for this worker that a bridge took and that is still not over, or that was
/// moved here. The end of a task is no work, and no account holds it up.
async fn still_taken(
    hub: &dyn Hub,
    worker: &Worker,
    open: crate::timeline::OpenNotes,
) -> Result<Option<String>> {
    let is_worker = |seat: &Value| Worker::deserialize(seat).is_ok_and(|w| w == *worker);
    for (id, note) in open.0 {
        if matches!(note["kind"].as_str(), Some("note.landed" | "note.closed")) {
            continue;
        }
        let doc = hub.doc_get(&format!("doc.bridge.note.{id}")).await?;
        let here = match &doc {
            Some(doc) if doc.value["end"].is_object() => false,
            // A move writes the seat here. The timeline names the first one alone.
            Some(doc) => is_worker(&doc.value["seat"]),
            None => is_worker(&note["seat"]),
        };
        if here && hub.fetch(&id).await?.is_some() {
            return Ok(Some(id));
        }
    }
    Ok(None)
}

impl Row {
    /// A note of the implementor that no turn has taken: this unit's last one, or
    /// else another's, such as a result. A step that sends a note of its own where there
    /// is none cannot take that back, so it also goes by what state has yet to fold.
    pub(in crate::dispatch) async fn waiting_note(
        &self,
        hub: &dyn Hub,
        doc: &Value,
        reads: usize,
    ) -> Result<Option<String>> {
        if let Some(id) = self.open_note(hub, doc).await? {
            return Ok(Some(id));
        }
        let open = crate::timeline::open_notes(hub, &self.task, Some(reads)).await?;
        let open = open.context("the task's timeline moved while it was read")?;
        still_taken(hub, &self.task.worker("impl"), open).await
    }

    /// The same, if it is work. A change that waits for review or landing gives its
    /// author none, unless this unit itself asks for it.
    async fn waiting_work(&self, hub: &dyn Hub, doc: &Value) -> Result<Option<String>> {
        if self.review.awaits_record() {
            return Ok(None);
        }
        if let Some(id) = self.open_note(hub, doc).await? {
            return Ok(Some(id));
        }
        let now = self.review.visit().map(|v| v.head);
        let ready = self.review.newest_ready().map(|(_, head)| head.to_owned());
        if self.in_hand(now.or(ready).as_deref()) {
            return Ok(None);
        }
        // The bridge's next statement finds what state has yet to fold.
        let Some(open) = crate::timeline::open_notes(hub, &self.task, None).await? else {
            return Ok(None);
        };
        still_taken(hub, &self.task.worker("impl"), open).await
    }

    /// Whether nothing else has this worker's next step in hand.
    fn can_move(&self) -> bool {
        !self.work.ended
            && self.closing.replay.is_none()
            && self.pending.is_none()
            // The request of a spent turn finds its account itself (quota.rs).
            && self.spent.is_none()
    }
}

/// Where the implementor's note waits, and until when at the least.
struct Wait {
    note: String,
    binding: Binding,
    account: String,
    until: Time,
}

impl Handling<'_> {
    /// Bind this implementor to another account, if its note would wait too long
    /// for the one that it has. Each statement of the bridge asks again.
    pub(in crate::dispatch) async fn move_worker(
        &self,
        hub: &dyn Hub,
        worker: &Worker,
        trigger: u64,
    ) -> Result<()> {
        let task = &worker.task;
        // A bind that had no answer is tried again at its own time.
        if self.landing.followed(&task.repo) || again::held(&BIND, hub).await?.contains(task) {
            return Ok(());
        }
        match Box::pin(self.try_move(hub, worker, trigger)).await {
            Ok(()) => self.bind_over(hub, task).await,
            Err(e) => self.bind_later(hub, task, trigger, e).await,
        }
    }

    async fn try_move(&self, hub: &dyn Hub, worker: &Worker, trigger: u64) -> Result<()> {
        let task = &worker.task;
        let row = Box::pin(Row::newest(hub, task)).await?;
        let reads = self.tuning.get().history_reads;
        if row.pending.as_ref().is_some_and(|p| p.moved.is_some()) {
            // A cut one. Its bind may be out already.
            let (mut j, rev) = Journal::load(hub, &self.reading, task, None, reads).await?;
            let mut rev = rev.context("missing task pool")?;
            return self.bind_next(hub, &mut j, &mut rev, trigger, true).await;
        }
        let Some(wait) = self.waits_long(hub, &row, worker).await? else {
            return Ok(());
        };
        let (mut j, rev) = Journal::load(hub, &self.reading, task, None, reads).await?;
        // A step of the operator can have come between.
        let Some(rev) = rev.filter(|_| j.row.can_move()) else {
            return Ok(());
        };
        // The row keeps one refusal, so an older one goes on record first.
        let rev = self.park(hub, &mut j, rev).await?;
        // What the pick goes by is read after its journal.
        self.reading.end();
        let mut s = j.snapshot(hub).await?;
        let history = s.workers.get(worker).filter(|h| !h.cleared);
        if history.and_then(|h| h.current.as_ref()) != Some(&wait.binding) {
            return Ok(());
        }
        let Some(class) = j.row.work.class else {
            return Ok(());
        };
        let rules = rules(hub).await?;
        let accounts = self.accounts(hub, rules, &j.row, &mut s).await?;
        let pool = accounts.pool(&s);
        // With no room elsewhere the note waits where it is.
        let Ok(mut pick) = pool.recommend(worker, class, Request::Failover, None) else {
            return Ok(());
        };
        let Some(doc) = closing::worker_doc(hub, worker).await? else {
            return Ok(());
        };
        let Wait {
            note,
            account,
            until,
            ..
        } = wait;
        pick.reason += &format!(
            "; {note} waits for {account}, which has no allowance before {}",
            utc_stamp(until)
        );
        let from = self.place_of(hub, trigger).await?;
        let mut rev = rev;
        let step = Step {
            mark: Step::new_mark(from, false),
            moved: Some(Box::new(Moved {
                note,
                supersedes: crate::dispatch::step::bound_by(&doc).map(str::to_owned),
            })),
            ..Step::rebind(from, worker.clone(), class, pick)
        };
        self.bind_elsewhere(hub, &mut j, &mut rev, step).await
    }

    /// The implementor's note that waits longer for its account than the setting
    /// allows. This only reads.
    async fn waits_long(&self, hub: &dyn Hub, row: &Row, worker: &Worker) -> Result<Option<Wait>> {
        // A document that cannot be read shows no binding to leave.
        if !row.can_move() || unread_worker(hub, worker).await?.is_some() {
            return Ok(None);
        }
        let Some(doc) = closing::worker_doc(hub, worker).await? else {
            return Ok(None);
        };
        let mut seats = Snapshot::default();
        seats.seat(doc.clone())?;
        seats.set_aside(&row.task, &row.work.prior, row.reopened());
        let history = seats.workers.get(worker).filter(|h| !h.cleared);
        let Some(binding) = history.and_then(|h| h.current.clone()) else {
            return Ok(None);
        };
        let Some((account, model)) = binding.account.clone().zip(binding.model.clone()) else {
            return Ok(None);
        };
        let rules = rules(hub).await?;
        let usage = self.reading.usage(hub).await?;
        let now = hub.clock().now();
        let offered = Offered {
            account: account.clone(),
            model,
        };
        let limit = chrono::Duration::seconds(self.tuning.get().account_wait_seconds as i64);
        let until = rules.spent_until(&row.task, &offered, &binding.host, &usage, now);
        let Some(until) = until.filter(|at| *at > now + limit) else {
            return Ok(None);
        };
        // The note is read before the turn: one that starts in between is then seen
        // by either.
        let Some(note) = row.waiting_work(hub, &doc).await? else {
            return Ok(None);
        };
        let Some(doc) = closing::worker_doc(hub, worker).await? else {
            return Ok(None);
        };
        if doc["cleared"] == true || doc.get("ended").is_some() || doc["turn"]["id"].is_string() {
            return Ok(None);
        }
        Ok(Some(Wait {
            note,
            binding,
            account,
            until,
        }))
    }
}
