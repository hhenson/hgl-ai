//! When a task is over. Its closure fences each run that is left, and one that comes
//! late. The coordinator can give a task out again after its issue is opened again, and
//! from then on its runs count (hgl-ai#4311). Each document names the places of the
//! decisions in the stream, so that an old one that is given again changes nothing.
use super::*;

/// The steps that give a task's worker something to do.
const WORK: [&str; 5] = ["assign", "sendback", "review", "debug", "write-tests"];

pub(super) fn closed(t: &Value) -> String {
    format!("doc.tester.closed.{}", hex::encode(t.to_string()))
}

/// The task of a decision, if that names one.
pub(super) fn decided(m: &Message) -> Option<Value> {
    let a = m.env.about.as_ref()?;
    (a.repo.is_some() && a.issue.is_some()).then(|| json!({"repo":a.repo,"issue":a.issue}))
}

pub(super) fn gives_work(m: &Message) -> bool {
    let action = m.body["action"].as_str();
    m.body["state"] == "applied" && action.is_some_and(|a| WORK.contains(&a))
}

fn at(d: &Doc, k: &str) -> Option<u64> {
    d.value[k].as_u64()
}

/// Whether the task is over now.
pub(super) async fn is_closed(h: &dyn Hub, t: &Value) -> Result<bool> {
    let doc = h.doc_get(&closed(t)).await?;
    Ok(doc.is_some_and(|d| at(&d, "opened").is_none()))
}

/// Whether the task was given out again after the decision at `place`.
pub(super) async fn opened_since(h: &dyn Hub, t: &Value, place: u64) -> Result<bool> {
    let doc = h.doc_get(&closed(t)).await?;
    Ok(doc.is_some_and(|d| at(&d, "opened") > Some(place)))
}

impl Worker {
    /// Foreign claims own no output here. Invalidate their revision
    /// under intake before a later opening can hide the tombstone.
    pub(super) async fn close_foreign_ready(&self, h: &dyn Hub, t: &Value) -> Result<()> {
        if h.host().is_none() {
            return Ok(());
        }
        let foreign = |r: &Value| {
            !self.owns(r)
                && plan::ready_release(r)
                && r["closed"] != true
                && (pending(r) || r["ready_rebuild"] == true)
                && task(r).as_ref() == Some(t)
        };
        for d in self
            .history(h)
            .await?
            .values()
            .filter(|d| foreign(&d.value))
        {
            if self.placed_build(h, &d.value).await?.is_none() {
                continue;
            }
            amend(h, field(&d.value, "id")?, |r| {
                if !foreign(r) {
                    return Ok(false);
                }
                r["closed"] = true.into();
                Ok(true)
            })
            .await?;
        }
        Ok(())
    }

    /// Hold intake from the last check of this task through the closure write.
    /// A create or transfer is resolved by a new revision or by the end of
    /// its writer. Neither wait may block intake for unrelated tasks.
    pub(super) async fn intake_for_close(
        &self,
        h: &dyn Hub,
        t: &Value,
        place: u64,
    ) -> Result<Option<tokio::sync::MutexGuard<'_, Intake>>> {
        let name = t.to_string();
        let mut checked = BTreeMap::new();
        let mut lock = self.intake.lock().await;
        loop {
            // Check again after every wait. A later assignment takes priority.
            if opened_since(h, t, place).await? {
                return Ok(None);
            }
            // A handler used before start has no snapshot yet.
            if lock.by_task.is_none() {
                let rows = records(h).await?;
                lock.by_task = Some(HashMap::new());
                for r in &rows {
                    self.track_output(&mut lock, r);
                }
                continue;
            }
            let Some(ids) = lock.creating.get(&name) else {
                return Ok(Some(lock));
            };
            let pending = ids.iter().find(|&(id, rev)| checked.get(id) != Some(rev));
            let Some((id, &previous)) = pending else {
                return Ok(Some(lock));
            };
            let id = id.clone();
            drop(lock);
            let doc = key(&id);
            let queue = self.queues.get(id.clone());
            let (row, _permit) = tokio::select! {
                biased;
                permit = queue.acquire() => {
                    // A failed create can leave no row. Keep a new attempt
                    // out until we have removed the old entry.
                    let permit = permit?;
                    (h.doc_get(&doc).await?, Some(permit))
                }
                visible = visible_after(h, &doc, previous) => (Some(visible?), None),
            };
            lock = self.intake.lock().await;
            // Another writer can have registered a different revision while
            // intake was free. Resolve that write separately.
            if lock.creating.get(&name).and_then(|ids| ids.get(&id)) != Some(&previous) {
                continue;
            }
            if let Some(row) = row {
                if task(&row.value).as_ref() == Some(t) {
                    self.track_output(&mut lock, &row.value);
                }
                checked.insert(id, previous);
            } else {
                lock.finish_create(&name, &id);
            }
        }
    }
}

/// The decision at `place` ended the task.
pub(super) async fn close(h: &dyn Hub, t: &Value, place: u64) -> Result<()> {
    let mut over = t.clone();
    over["at"] = place.into();
    loop {
        let written = match h.doc_get(&closed(t)).await? {
            None => h.doc_create(&closed(t), over.clone()).await,
            Some(d) if at(&d, "opened").max(at(&d, "at")) >= Some(place) => return Ok(()),
            Some(d) => h.doc_update(&d.name, over.clone(), d.revision).await,
        };
        match written {
            Ok(_) => return Ok(()),
            Err(HubError::Conflict { .. }) => {}
            Err(e) => return Err(e.into()),
        }
    }
}

/// The decision at `place` gives the task out. One that was over is open again. The latest
/// place is kept also for a task that is open: a closure from before it can still come, as
/// by `unskip` (hgl-ai#4642).
pub(super) async fn open_again(h: &dyn Hub, t: &Value, place: u64) -> Result<()> {
    loop {
        let mut over = false;
        let written = match h.doc_get(&closed(t)).await? {
            None => {
                let mut open = t.clone();
                open["opened"] = place.into();
                h.doc_create(&closed(t), open).await
            }
            Some(d) if at(&d, "opened").max(at(&d, "at")) >= Some(place) => return Ok(()),
            Some(mut d) => {
                over = at(&d, "opened").is_none();
                d.value["opened"] = place.into();
                h.doc_update(&d.name, d.value, d.revision).await
            }
        };
        match written {
            Ok(_) => {
                if over {
                    tracing::info!(task = %t, "the task is given out again: its runs count");
                }
                return Ok(());
            }
            Err(HubError::Conflict { .. }) => {}
            Err(e) => return Err(e.into()),
        }
    }
}

#[cfg(test)]
#[tokio::test(start_paused = true)]
async fn only_a_later_decision_opens_or_closes_a_task() {
    let (hub, _) = hgl_ai_kit::hub::memory::MemoryHub::scripted();
    let h = hub.connect("tester");
    let t = json!({"repo":"demo","issue":12});
    open_again(&h, &t, 1).await.unwrap();
    assert!(!is_closed(&h, &t).await.unwrap());
    assert!(opened_since(&h, &t, 0).await.unwrap());
    for (place, opens, over) in [
        (5, false, true),
        (3, true, true),
        (8, true, false),
        (5, false, false),
        (8, true, false),
        (11, false, true),
        (8, true, true),
        (14, true, false),
    ] {
        match opens {
            true => open_again(&h, &t, place).await.unwrap(),
            false => close(&h, &t, place).await.unwrap(),
        }
        assert_eq!(is_closed(&h, &t).await.unwrap(), over, "{place}");
    }
    assert!(opened_since(&h, &t, 11).await.unwrap());
    assert!(!opened_since(&h, &t, 15).await.unwrap());
    // The latest place counts, also of a task that was open already.
    open_again(&h, &t, 17).await.unwrap();
    assert!(opened_since(&h, &t, 15).await.unwrap());
    close(&h, &t, 16).await.unwrap();
    assert!(!is_closed(&h, &t).await.unwrap());
    // One that an older tester closed does not say where.
    let t = json!({"repo":"demo","issue":13});
    h.doc_create(&closed(&t), t.clone()).await.unwrap();
    assert!(is_closed(&h, &t).await.unwrap());
    open_again(&h, &t, 1).await.unwrap();
    assert!(!is_closed(&h, &t).await.unwrap());
}
