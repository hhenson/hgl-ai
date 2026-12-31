//! Refuse from the reading only when the task already has exactly that
//! refusal. A possible start, a changed wait or anything to recover goes
//! through the journal and the usual freshness checks.
use super::*;

pub(super) struct Room {
    places: Snapshot,
    accounts: Accounts,
    full: bool,
    spent: bool,
}

impl Handling<'_> {
    async fn room(&self, hub: &dyn Hub, doc: &Doc, first: &Row) -> Result<Option<Box<Room>>> {
        // Use the pool's reservations without moving a candidate into it.
        // The first candidate has no seat. Restore every other worker
        // and its claims, then put each candidate's work in separately.
        let Some(mut j) = self.reading.reservations(hub).await? else {
            return Ok(None);
        };
        *j.row = Row::new(&first.task);
        let mut places = j.taken(hub).await?;
        self.reading.slots(hub, &mut places).await?;
        let rules = serde_json::from_value(doc.value.clone())?;
        let accounts = self.accounts(hub, rules, first, &mut places).await?;
        places.tasks.remove(&j.row.task);
        let full = accounts
            .rules
            .tasks_in_hand
            .is_some_and(|n| places.in_hand().len() >= n);
        let spent = !accounts
            .rules
            .spent(&accounts.usage, &accounts.signed_out, accounts.now)
            .is_empty();
        Ok(Some(Box::new(Room {
            places,
            accounts,
            full,
            spent,
        })))
    }

    /// Some(full) if neither the word nor the usage watch would change.
    pub(super) async fn still_waiting(
        &self,
        hub: &dyn Hub,
        doc: &Doc,
        task: &Task,
        trigger: u64,
        room: &mut Option<Box<Room>>,
    ) -> Result<Option<bool>> {
        let row = self.reading.row(hub, task).await?;
        let Some(class) = row.work.class else {
            return Ok(None);
        };
        if !matches!(row.parked, Some(For::Room | For::Pause))
            || row.pending.is_some()
            || row.begun()
            || row.work.ended
            || row.awaits.is_some()
            || row.renewal.is_some()
            || row.deferred.is_some()
            || row.short.is_some()
            || !row.refused_offers.is_empty()
            || row.closing.replayed == trigger
            || row.routing.landed.is_some()
            || !row.questions.is_empty()
            || !row.wants_room
        {
            return Ok(None);
        }
        // A later fold can hide a relabel. An existing seat can have
        // history that the shared snapshot of live workers leaves out.
        let tasks = self.reading.task_docs(hub).await?;
        let docs = tasks.of(task);
        let [state] = docs.as_slice() else {
            return Ok(None);
        };
        let v = &state.value;
        if !v["queue"].is_object()
            || v["withdrawn"] == true
            || v.get("closed_at").is_some()
            || v.get("landed").is_some()
            || !tasks.caught_up(task, row.labelled())
            || v["folded"]["place"] != row.work.labels_at
            || row.label_id.is_none()
            || v["folded"]["id"].as_str() != row.label_id.as_deref()
            || self
                .reading
                .seat_documents(hub)
                .await?
                .of(task)
                .next()
                .is_some()
            || !row.asks_owner(hub, &self.reading).await?.is_empty()
        {
            return Ok(None);
        }
        if room.is_none() {
            *room = boxed(|| self.room(hub, doc, &row)).await?;
        }
        let Some(room) = room else { return Ok(None) };
        let s = &mut room.places;
        if s.unread.contains_key(task)
            || s.slots.contains(task)
            || row.control(s).is_some()
            || s.pending.keys().any(|worker| &worker.task == task)
        {
            return Ok(None);
        }
        s.tasks.insert(task.clone(), row.work.clone());
        if let Some(labels) = tasks.labels(task, row.labelled()) {
            s.labels.insert(task.clone(), labels);
        }
        let pool = room.accounts.pool(s);
        let choice = pool.recommend(&task.worker("impl"), class, Request::Bind, None);
        s.tasks.remove(task);
        s.labels.remove(task);
        let Err(why) = choice else { return Ok(None) };
        let repo_full = why.cause == Some(crate::Cause::RepoFull);
        if why.word() != row.parked
            || repo_full != row.repo_full
            || (!room.full && !repo_full && room.spent)
        {
            return Ok(None);
        }
        Ok(Some(room.full))
    }
}
