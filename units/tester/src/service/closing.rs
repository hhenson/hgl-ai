//! When a task is over. Its closure fences each run that is left, and one that comes
//! late. The coordinator can give a task out again after its issue is opened again, and
//! from then on its runs count (hgl-ai#4311). Each document names the places of the
//! decisions in the stream, so that an old one that is given again changes nothing.
use super::*;

/// The steps that give a task's worker something to do.
const WORK: [&str; 5] = ["assign", "sendback", "review", "debug", "write-tests"];
/// In a placed Ready claim, the place of the decision that had last given its task out.
const OPENING: &str = "opening";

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

/// Whether the last closure of the task came after the placed Ready claim `r` was made. The
/// document keeps the place of the closure once the task is open again, and the claim has
/// that of the opening it was made under. One without a place is from before every closure.
fn outlived(d: &Doc, r: &Value) -> bool {
    at(d, "at") > Some(r[OPENING].as_u64().unwrap_or(0))
}

/// Whether the placed Ready claim `r` is over with its task, which can be open again.
pub(super) async fn ended(h: &dyn Hub, r: &Value) -> Result<bool> {
    let Some(t) = task(r) else { return Ok(false) };
    let doc = h.doc_get(&closed(&t)).await?;
    Ok(doc.is_some_and(|d| at(&d, "opened").is_none() || outlived(&d, r)))
}

/// Whether the task was given out again after the decision at `place`.
pub(super) async fn opened_since(h: &dyn Hub, t: &Value, place: u64) -> Result<bool> {
    let doc = h.doc_get(&closed(t)).await?;
    Ok(doc.is_some_and(|d| at(&d, "opened") > Some(place)))
}

impl Worker {
    /// The decision at `place` ended the task. First the placed Ready claims are
    /// invalidated at their revisions, of each tester, so that a fence or a start under way
    /// loses (`stays_open`). Then the tombstone is written. If this is interrupted, the
    /// decision is given again, and the claims that are marked end on their own.
    pub(super) async fn close_task(&self, h: &dyn Hub, t: &Value, place: u64) -> Result<()> {
        let mut over = t.clone();
        over["at"] = place.into();
        loop {
            let doc = h.doc_get(&closed(t)).await?;
            let decided = |d: &Doc| at(d, "opened").max(at(d, "at")) >= Some(place);
            if doc.as_ref().is_some_and(decided) {
                break;
            }
            self.close_claims(h, t, place).await?;
            let written = match doc {
                None => h.doc_create(&closed(t), over.clone()).await,
                Some(d) => h.doc_update(&d.name, over.clone(), d.revision).await,
            };
            match written {
                Ok(_) => break,
                Err(HubError::Conflict { .. }) => {}
                Err(e) => return Err(e.into()),
            }
        }
        // Also what was claimed before the tombstone could be seen.
        self.close_claims(h, t, place).await
    }

    /// Mark the claims that the decision at `place` ended. One of them can be of a tester
    /// that is away. Its place alone keeps one that is not marked from a start.
    async fn close_claims(&self, h: &dyn Hub, t: &Value, place: u64) -> Result<()> {
        if h.host().is_none() {
            return Ok(());
        }
        let claims = self.history(h).await?;
        // Once a later decision has given the task out, only a closure that was written
        // ends claims.
        let doc = h.doc_get(&closed(t)).await?;
        let written = doc.as_ref().and_then(|d| at(d, "at"));
        let reopened = doc.as_ref().is_some_and(|d| at(d, "opened") > Some(place));
        let end = match reopened {
            true => written,
            false => written.max(Some(place)),
        };
        let ended = |r: &Value| {
            plan::ready_release(r)
                && r["closed"] != true
                && (pending(r) || r["ready_rebuild"] == true)
                && task(r).as_ref() == Some(t)
                && end > Some(r[OPENING].as_u64().unwrap_or(0))
        };
        for d in claims.values().filter(|d| ended(&d.value)) {
            if self.placement(h, &d.value).await?.is_none() {
                continue;
            }
            amend(h, field(&d.value, "id")?, |r| {
                let ends = ended(r);
                if ends {
                    r["closed"] = true.into();
                }
                Ok(ends)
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
                let rows = self.history(h).await?;
                lock.by_task = Some(HashMap::new());
                for d in rows.values() {
                    self.track_output(&mut lock, &d.value);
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

/// Whether the task of the placed Ready claim `r` is open, and was since the claim, up to
/// the next write of the caller. That starts the claim, or ends it for another reason than
/// closure. The write here makes a closure that is under way look for claims again before
/// its tombstone, and that changes the revision of the claim.
pub(super) async fn stays_open(h: &dyn Hub, r: &Value) -> Result<bool> {
    let t = &task(r).context("Ready without a task")?;
    loop {
        let written = match h.doc_get(&closed(t)).await? {
            None => {
                let mut open = t.clone();
                open["opened"] = 0.into();
                h.doc_create(&closed(t), open).await
            }
            Some(d) if at(&d, "opened").is_none() || outlived(&d, r) => return Ok(false),
            Some(d) => h.doc_update(&d.name, d.value, d.revision).await,
        };
        match written {
            Ok(_) => return Ok(true),
            Err(HubError::Conflict { .. }) => {}
            Err(e) => return Err(e.into()),
        }
    }
}

/// Record in the placed Ready `r` which opening of its task it is made under. A closed task
/// has none, and a claim made then is over for good.
pub(super) async fn date(h: &dyn Hub, r: &mut Value) -> Result<()> {
    let Some(t) = task(r) else { return Ok(()) };
    let doc = h.doc_get(&closed(&t)).await?;
    r[OPENING] = doc.and_then(|d| at(&d, "opened")).unwrap_or(0).into();
    Ok(())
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
    let dir = tempfile::tempdir().unwrap();
    let cfg = json!({"host":"test-a","root":dir.path()});
    let w = Worker::new(Lane::new(serde_json::from_value(cfg).unwrap()).unwrap());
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
            false => w.close_task(&h, &t, place).await.unwrap(),
        }
        assert_eq!(is_closed(&h, &t).await.unwrap(), over, "{place}");
    }
    assert!(opened_since(&h, &t, 11).await.unwrap());
    assert!(!opened_since(&h, &t, 15).await.unwrap());
    // The latest place counts, also of a task that was open already.
    open_again(&h, &t, 17).await.unwrap();
    assert!(opened_since(&h, &t, 15).await.unwrap());
    w.close_task(&h, &t, 16).await.unwrap();
    assert!(!is_closed(&h, &t).await.unwrap());
    // One that an older tester closed does not say where.
    let t = json!({"repo":"demo","issue":13});
    h.doc_create(&closed(&t), t.clone()).await.unwrap();
    assert!(is_closed(&h, &t).await.unwrap());
    open_again(&h, &t, 1).await.unwrap();
    assert!(!is_closed(&h, &t).await.unwrap());
}
