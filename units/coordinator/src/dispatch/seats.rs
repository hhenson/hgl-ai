//! What a bridge says again of a seat (#4679). It states what each seat does
//! now, over and over. A statement that says nothing new for its task changes
//! no proof and routes nothing, so it costs one look at two documents.
//!
//! `doc.coordinator.seat.<seat>` holds the last statement of a reviewer that
//! was taken up whole. It is saved after the route, so a cut, a restart or a
//! redelivery takes the statement up again.
use super::*;
use serde_json::json;

const SEEN: &str = "doc.coordinator.seat.";

#[derive(Serialize, Deserialize)]
struct Seen {
    /// The EVT place of the statement.
    at: u64,
    says: Value,
}

/// A binding that is written, cleared or released is said once, and is always
/// taken up. Any other state is what the seat does now.
fn of_now(m: &Message) -> bool {
    let state = m.body["state"].as_str();
    m.env.kind == "evt.bridge.seat"
        && !matches!(state, None | Some("bound" | "cleared" | "released"))
}

/// The statement without the times of its turns, by which nothing is judged.
fn says(m: &Message) -> Value {
    let mut says = m.body.clone();
    if let Some(says) = says.as_object_mut() {
        says.remove("activity");
    }
    says
}

fn key(w: &Worker) -> Result<String> {
    let seat = w.seat().key().map_err(anyhow::Error::msg)?;
    Ok(format!("{SEEN}{seat}"))
}

async fn seen(hub: &dyn Hub, w: &Worker) -> Result<Option<(Seen, Revision)>> {
    Ok(match hub.doc_get(&key(w)?).await? {
        Some(doc) => Some((serde_json::from_value(doc.value)?, doc.revision)),
        None => None,
    })
}

/// Whether this event says nothing new for its task. A task whose bind waits
/// for a bridge, or for a document that can be read, takes up each statement.
pub(super) async fn repeated(hub: &dyn Hub, m: &Message) -> Result<bool> {
    if !of_now(m) {
        return Ok(false);
    }
    let w = match fact(m) {
        Ok(Fact::Seat(w)) => w,
        // Only a reviewer's proof can rest on it.
        Ok(_) => return Ok(true),
        // It is refused as any event is.
        Err(_) => return Ok(false),
    };
    let (seen, waits) = futures::try_join!(seen(hub, &w), again::lists(&BIND, hub, &w.task))?;
    Ok(!waits && seen.is_some_and(|(seen, _)| seen.says == says(m)))
}

/// Keep this statement, now that all that it causes is done. The end of its
/// worker removes it.
pub(super) async fn taken_up(hub: &dyn Hub, m: &Message) -> Result<()> {
    let cleared = m.env.kind == "evt.bridge.seat" && m.body["state"] == "cleared";
    if !cleared && !of_now(m) {
        return Ok(());
    }
    let Ok(Fact::Seat(w)) = fact(m) else {
        return Ok(());
    };
    let old = seen(hub, &w).await?;
    // One that comes late says nothing of now.
    if old.as_ref().is_some_and(|(old, _)| old.at >= m.place.seq) {
        return Ok(());
    }
    let (key, now) = (key(&w)?, json!({"at":m.place.seq,"says":says(m)}));
    match old {
        Some((_, r)) if cleared => hub.doc_delete(&key, r).await?,
        None if cleared => (),
        Some((_, r)) => {
            hub.doc_update(&key, now, r).await?;
        }
        None => {
            hub.doc_create(&key, now).await?;
        }
    }
    Ok(())
}
