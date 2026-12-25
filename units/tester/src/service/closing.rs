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
