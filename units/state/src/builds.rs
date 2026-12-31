//! Builds that the index shows as running and that have ended. A build of state that
//! refused a result left it out of the index, so nothing there ends the build
//! (hgl-ai#7432). The builder's record says that it ended, and EVT has the result for
//! as long as it keeps events.
use super::*;
use hgl_ai_kit::clock::parse_stamp;

/// What a full read holds of each entry: its time, the message, whether it is folded and
/// the skip after which it was given again.
pub(super) type Past = (String, Message, bool, Option<u64>);

/// EVT keeps an event this long. A result that it does not have can still be published
/// until then, by a builder that was stopped.
const EVT_DAYS: i64 = 14;

/// The builder's record of a build, `doc.builder.build.<id>`.
pub struct Record {
    ended: bool,
    ended_at: Option<String>,
}
/// `None`: there is none. A record that is not of its contract is an error.
pub async fn record(hub: &dyn Hub, name: &str) -> Result<Option<Record>> {
    let Some(doc) = hub.doc_get(name).await? else {
        return Ok(None);
    };
    let v = doc.value;
    ensure!(
        schema::accepts("doc.builder.build.v2", &v),
        "{name} is no record of a build"
    );
    Ok(Some(Record {
        ended: matches!(text(&v["status"]), "pass" | "fail" | "not-run" | "stopped"),
        ended_at: v["ended_at"].as_str().map(str::to_owned),
    }))
}

/// A build that has ended.
pub(super) struct Ended {
    pub id: String,
    /// The place of its last progress.
    told: u64,
    /// Its result with the hub's time of it, also one that state refuses.
    result: Option<(String, Message)>,
    ended_at: Option<String>,
}
impl Ended {
    /// The result, where state takes it.
    pub fn taken(&self) -> Option<(String, Message)> {
        let (at, msg) = self.result.as_ref()?;
        let valid = Event::new(msg, at.clone()).valid();
        valid.then(|| (at.clone(), msg.clone()))
    }
    /// The place of the last event before the end, on which the end is folded.
    pub fn place(&self, history: &[Past]) -> u64 {
        let end = self.ended_at.as_deref().and_then(parse_stamp);
        let before = |at: &str, msg: &Message| match (&self.result, end) {
            (Some((_, result)), _) => msg.place.seq <= result.place.seq,
            (None, Some(end)) => parse_stamp(at).is_some_and(|at| at <= end),
            (None, None) => false,
        };
        // The fold can still leave out a notice or a turn.
        let folded = |msg: &Message| msg.env.kind != "evt.bridge.note" && !has_note_evidence(msg);
        let mut late = history.iter().rev();
        let last = late.find(|(at, msg, applied, _)| *applied && folded(msg) && before(at, msg));
        last.map_or(0, |(_, msg, ..)| msg.place.seq).max(self.told)
    }
}

/// The builds that run by `picture`, whose last entry is at `last`, and have ended. With
/// `whole` a full read is being done, which costs no more with one to end. Else each
/// causes one, so none counts whose result can still come.
pub(super) async fn ended(
    hub: &dyn Hub,
    picture: &Picture,
    last: u64,
    whole: bool,
) -> Result<Vec<Ended>> {
    let mut all = Vec::new();
    let gone = hub.clock().now() - chrono::Duration::days(EVT_DAYS);
    for ((unit, id), tasks) in &picture.running {
        if unit != "builder" || picture.ended_builds.contains(id) {
            continue;
        }
        let shown = tasks.iter().filter_map(|t| picture.work.get(t));
        let Some(told) = shown.filter_map(|work| work.build_told(id)).max() else {
            continue;
        };
        // The rows stay as they were where it cannot be told, which is no reason not
        // to start.
        let known = match record(hub, &format!("doc.builder.build.{id}")).await {
            Ok(known) => known,
            Err(e) if unreachable(&e) => return Err(e),
            Err(error) => {
                tracing::warn!(%id, %error, "cannot read the record of a build");
                None
            }
        };
        // Without a record only a result tells. To look for one reads all of EVT.
        if known.as_ref().map_or(!whole, |known| !known.ended) {
            continue;
        }
        let found = match result(hub, id, last).await {
            Ok(found) => found,
            Err(e) if unreachable(&e) => return Err(e),
            Err(error) => {
                tracing::warn!(%id, %error, "cannot look for the result of a build");
                continue;
            }
        };
        let ended_at = known.and_then(|known| known.ended_at.or(Some(String::new())));
        let result = match (found, &ended_at) {
            (Found::Passed(at, msg), _) => Some((at, *msg)),
            (Found::Nothing, Some(at)) if whole || parse_stamp(at).is_some_and(|at| at < gone) => {
                None
            }
            _ => continue,
        };
        all.push(Ended {
            id: id.clone(),
            told,
            result,
            ended_at,
        });
    }
    Ok(all)
}
fn unreachable(e: &anyhow::Error) -> bool {
    matches!(e.downcast_ref(), Some(HubError::Unreachable { .. }))
}

enum Found {
    Passed(String, Box<Message>),
    /// In EVT, and still to be delivered.
    ToCome,
    Nothing,
}
/// The builder names a result by its build.
async fn result(hub: &dyn Hub, id: &str, last: u64) -> Result<Found> {
    let Some(msg) = hub.fetch(&format!("result-{id}")).await? else {
        return Ok(Found::Nothing);
    };
    // One of another build says nothing of this one.
    if !msg.env.kind.starts_with("evt.builder.")
        || !pipeline::is_result(&msg.env.kind)
        || msg.body["id"] != id
    {
        return Ok(Found::Nothing);
    }
    // At the end of EVT only the consumer tells a refused one from one to come.
    if msg.place.seq >= last && !hub.settled(hub.identity(), "state", &msg.place).await? {
        return Ok(Found::ToCome);
    }
    let at = utc_stamp(msg.accepted_at().unwrap_or(msg.env.time));
    Ok(Found::Passed(at, Box::new(msg)))
}

/// False: the index has another entry at that place.
pub(super) async fn index(hub: &dyn Hub, at: &str, msg: &Message) -> Result<bool> {
    let entry = json!({"message":msg.to_json(),"at":at});
    match hub.doc_create(&entry_key(msg.place.seq), entry).await {
        Ok(_) => {
            tracing::warn!(event = %late::named(msg), "takes a result that was refused before");
            Ok(true)
        }
        Err(HubError::Conflict { .. }) => Ok(false),
        Err(e) => Err(e.into()),
    }
}
