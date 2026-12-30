//! A note that waits for its worker's account (#7128). The bridge states
//! `limited` for an implementor whose account is spent, at each of its state
//! beats. If the end of that wait is stated and further off than
//! `account_wait_seconds`, and the mix offers another account with room, the
//! worker is bound anew there.
//!
//! No note goes out for it. A note is its worker's and not its account's, so the
//! bridge of the new binding gives all that waits, with its findings and results.
//!
//! `doc.coordinator.notes.<seat>` holds the notes that a bridge took for an
//! implementor and that have no end, so that a result of the builder or the tester
//! counts as well as this unit's own notes.
use super::*;
use crate::{allowance::Offered, dispatch::step::note_open, events::Moved};
use hgl_ai_kit::clock::utc_stamp;

const NOTES: &str = "doc.coordinator.notes.";

/// What a bridge took for a worker and has not ended.
#[derive(Default, Serialize, Deserialize)]
struct Taken {
    notes: BTreeSet<String>,
}

fn key(w: &Worker) -> Result<String> {
    let seat = w.seat().key().map_err(anyhow::Error::msg)?;
    Ok(format!("{NOTES}{seat}"))
}

/// Keep that a bridge took this note for an implementor, or that it ended. The end
/// of a task is no work, and no account holds it up.
pub(in crate::dispatch) async fn note_taken(hub: &dyn Hub, m: &Message) -> Result<()> {
    let b = &m.body;
    let Ok(worker) = Worker::deserialize(&b["seat"]) else {
        return Ok(());
    };
    let taken = b["state"] == "taken";
    let ends = matches!(b["kind"].as_str(), Some("note.landed" | "note.closed"));
    if worker.role != "impl" || (taken && ends) {
        return Ok(());
    }
    let id = b["note"].as_str().context("missing note")?;
    let key = key(&worker)?;
    let old = hub.doc_get(&key).await?;
    let mut now: Taken = match &old {
        Some(doc) => serde_json::from_value(doc.value.clone())?,
        None => Taken::default(),
    };
    let changed = if taken {
        now.notes.insert(id.to_owned())
    } else {
        now.notes.remove(id)
    };
    if !changed {
        return Ok(());
    }
    match old {
        Some(doc) if now.notes.is_empty() => hub.doc_delete(&key, doc.revision).await?,
        Some(doc) => {
            hub.doc_update(&key, json!(now), doc.revision).await?;
        }
        None => {
            hub.doc_create(&key, json!(now)).await?;
        }
    }
    Ok(())
}

/// A note that a bridge took for this worker and that is still not over. The
/// bridge's record of each decides, as an event can come again.
async fn still_taken(hub: &dyn Hub, worker: &Worker) -> Result<Option<String>> {
    let Some(doc) = hub.doc_get(&key(worker)?).await? else {
        return Ok(None);
    };
    for id in serde_json::from_value::<Taken>(doc.value)?.notes {
        if note_open(hub, &id).await? {
            return Ok(Some(id));
        }
    }
    Ok(None)
}

impl Row {
    /// A note of the implementor that no turn has taken: this unit's last one, or
    /// else another's, such as a result.
    pub(in crate::dispatch) async fn waiting_note(
        &self,
        hub: &dyn Hub,
        doc: &Value,
    ) -> Result<Option<String>> {
        match self.open_note(hub, doc).await? {
            Some(id) => Ok(Some(id)),
            None => still_taken(hub, &self.task.worker("impl")).await,
        }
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
        still_taken(hub, &self.task.worker("impl")).await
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
        s.tasks.insert(task.clone(), j.row.work.clone());
        let rules = rules(hub).await?;
        let review = Some((&rules, &self.landing, self.tuning.get()));
        self.reading.restore(hub, task, &mut s, review).await?;
        let usage = self.reading.usage(hub).await?;
        let (signed_out, waiting) = allowance::state(hub).await?;
        s.waiting_offers = waiting;
        let pool = Pool {
            rules: &rules,
            snapshot: &s,
            usage: &usage,
            signed_out: &signed_out,
            now: hub.clock().now(),
        };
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
        j.reserve(worker, &pick.binding)?;
        j.row.pending = Some(Step {
            trigger,
            trigger_in: from.origin,
            mark: Step::new_mark(from, false),
            completed: None,
            completed_in: None,
            incomplete_labels: false,
            replay: None,
            delivered_in: None,
            scope: None,
            asked: None,
            resent: None,
            moved: Some(Box::new(Moved {
                note,
                supersedes: crate::dispatch::step::bound_by(&doc).map(str::to_owned),
            })),
            worker: worker.clone(),
            class,
            choice: Ok(pick),
            offer_revision: None,
        });
        let mut rev = j.save(hub, Some(rev)).await?;
        self.bind_next(hub, &mut j, &mut rev, trigger, false).await
    }

    /// The implementor's note that waits longer for its account than the setting
    /// allows. This only reads.
    async fn waits_long(&self, hub: &dyn Hub, row: &Row, worker: &Worker) -> Result<Option<Wait>> {
        // A document that cannot be read shows no binding to leave.
        if !row.can_move() || unread_worker(hub, worker).await?.is_some() {
            return Ok(None);
        }
        // The note is read before the turn: one that starts in between is then seen
        // by either.
        let Some(doc) = closing::worker_doc(hub, worker).await? else {
            return Ok(None);
        };
        let Some(note) = row.waiting_work(hub, &doc).await? else {
            return Ok(None);
        };
        let Some(doc) = closing::worker_doc(hub, worker).await? else {
            return Ok(None);
        };
        if doc["cleared"] == true || doc.get("ended").is_some() || doc["turn"]["id"].is_string() {
            return Ok(None);
        }
        let mut seats = Snapshot::default();
        seats.seat(doc)?;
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
        let until = rules.spent_until(&offered, &binding.host, &usage, now);
        Ok(until.filter(|at| *at > now + limit).map(|until| Wait {
            note,
            binding,
            account,
            until,
        }))
    }
}
