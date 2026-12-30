//! What a bridge says again of a seat (#4679). It states what each seat does
//! now, over and over. A route tries again what an earlier one could not do,
//! so a repeat still routes its task, but once in `seat_repeat_s` and not at
//! each beat. Any other costs one read.
//!
//! `doc.coordinator.seat.<seat>` holds the last statement of a reviewer that
//! was taken up whole. It is saved after the route, so a cut, a restart or a
//! redelivery takes the statement up again.
use super::*;
use hgl_ai_kit::Time;

const SEEN: &str = "doc.coordinator.seat.";

#[derive(Serialize, Deserialize)]
struct Seen {
    /// The EVT place of the statement.
    at: u64,
    /// The EVT that this place is of.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    origin: Option<Origin>,
    /// The time of the statement.
    time: Time,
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

/// The record, with the time when it was saved.
async fn seen(hub: &dyn Hub, w: &Worker) -> Result<Option<(Seen, Revision, Time)>> {
    Ok(match hub.doc_get(&key(w)?).await? {
        Some(doc) => Some((
            serde_json::from_value(doc.value)?,
            doc.revision,
            doc.created,
        )),
        None => None,
    })
}

/// What a statement is worth.
pub(super) enum Now {
    /// It is taken up as any event is.
    New,
    /// It repeats one of the same EVT that was.
    Again,
    /// No proof can rest on it.
    Aside,
}

/// Whether this event repeats a statement that was taken up less than so many
/// `seconds` before it. The two events' own times count and no clock does, so
/// a backlog of repeats is as cheap as they are when they come in time. The first
/// one in an EVT is taken up all the same, so that the task's row knows of that.
pub(super) async fn says_now(
    hub: &dyn Hub,
    m: &Message,
    seconds: usize,
    today: Option<Origin>,
) -> Result<Now> {
    if !of_now(m) {
        return Ok(Now::New);
    }
    let w = match fact(m) {
        Ok(Fact::Seat(w)) => w,
        // Each one looks again for an account with room (moved.rs).
        Ok(Fact::Limited(_)) => return Ok(Now::New),
        // Only a reviewer's proof can rest on it.
        Ok(_) => return Ok(Now::Aside),
        // It is refused as any event is.
        Err(_) => return Ok(Now::New),
    };
    let Some((seen, ..)) = seen(hub, &w).await? else {
        return Ok(Now::New);
    };
    // One from before the record's shows a clock that was put right.
    let age = (m.env.time - seen.time).num_seconds();
    if !(0..seconds as i64).contains(&age) || seen.says != says(m) {
        return Ok(Now::New);
    }
    let same = seen.origin.zip(today).is_some_and(|(a, b)| a.same_evt(&b));
    Ok(if same { Now::Again } else { Now::New })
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
    let at = At::read(hub, m).await?;
    if let Some((old, _, saved)) = &old {
        let origin = match old.origin {
            Some(origin) => Some(origin),
            None => Origin::left(hub, old.at, Some(*saved)).await?,
        };
        let seq = old.at;
        // One that comes late says nothing of now.
        if !at.newer(&At { seq, origin }) {
            return Ok(());
        }
    }
    let now = Seen {
        at: at.seq,
        origin: at.origin,
        time: m.env.time,
        says: says(m),
    };
    let (key, now) = (key(&w)?, serde_json::to_value(now)?);
    match old {
        Some((_, r, _)) if cleared => hub.doc_delete(&key, r).await?,
        None if cleared => (),
        Some((_, r, _)) => {
            hub.doc_update(&key, now, r).await?;
        }
        None => {
            hub.doc_create(&key, now).await?;
        }
    }
    Ok(())
}
