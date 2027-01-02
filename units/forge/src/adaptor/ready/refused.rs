//! `evt.forge.refused.v1`: a refused Ready is published once, before it is settled.
//! The refusal is saved first. So the Ready stays refused after a stop, also if
//! what was wrong is put right meanwhile, and no other event is made for it.
use super::{Attempt, Hub, Result, Stop, digest, hub_away, read_doc};
use crate::adaptor::read::{backoff, transient_lookup};
use hgl_ai_kit::{About, Draft, redact::redact};
use serde::{Deserialize, Serialize};
use serde_json::json;

const KIND: &str = "evt.forge.refused";
/// The contract's: so many paths are named.
const MOST_PATHS: usize = 20;

/// The contract says what each means.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub(super) enum Cause {
    NotServed,
    Unbound,
    NoScope,
    Outside,
    Branch,
    Moved,
    Comparison,
    Closed,
    Forge,
}

/// Who can put it right.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub(super) enum To {
    Worker,
    Operator,
}

/// The event's body without the Ready's id.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(in crate::adaptor) struct Refusal {
    cause: Cause,
    to: To,
    /// The task's claimed branch, only where the worker's bridge can mend the Ready.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    expected_branch: Option<String>,
    pub line: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    paths: Vec<String>,
    /// The operator is told as well as the worker, by an event of its own. This is not
    /// in the event.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    both: bool,
}

fn clean(line: &str) -> String {
    redact(line).replace(char::is_control, " ")
}

impl Refusal {
    pub(super) fn new(cause: Cause, line: String) -> Self {
        let to = match cause {
            Cause::Outside | Cause::Moved => To::Worker,
            _ => To::Operator,
        };
        Self {
            cause,
            to,
            expected_branch: None,
            line: clean(&line),
            paths: Vec::new(),
            both: false,
        }
    }

    /// Mask a refusal loaded from an earlier record before returning,
    /// persisting or publishing it.
    pub(super) fn redacted(mut self) -> Self {
        self.mask();
        self
    }

    /// Mask this refusal in place.
    pub(super) fn mask(&mut self) {
        self.line = clean(&self.line);
    }

    pub(super) fn to(mut self, to: To) -> Self {
        self.to = to;
        self
    }

    /// To the worker, whose bridge mends the Ready onto `branch` without a model turn.
    pub(super) fn expecting(mut self, branch: &str) -> Self {
        self.expected_branch = Some(branch.to_owned());
        self.to(To::Worker)
    }

    /// To the worker, and to the operator too.
    pub(super) fn for_both(mut self) -> Self {
        self.both = true;
        self.to(To::Worker)
    }

    pub(super) fn paths<'a>(mut self, paths: impl Iterator<Item = &'a String>) -> Self {
        self.paths = paths.take(MOST_PATHS).cloned().collect();
        self
    }
}

#[derive(Serialize, Deserialize)]
struct Saved {
    refusal: Refusal,
    /// The hub has the event.
    sent: bool,
}

fn key(id: &str) -> String {
    format!("doc.forge.refused.{id}")
}

pub(super) fn event_id(id: &str) -> String {
    format!("refused-{}", digest(id))
}

/// Of the operator's event, where both are told.
fn operators_id(id: &str) -> String {
    format!("refused-{}", digest(&(id, "operator")))
}

/// Whether the hub has this event, for an unskip: an error would end it for good.
async fn is_told(hub: &dyn Hub, event: &str) -> Result<bool> {
    loop {
        match hub.fetch(event).await {
            Ok(event) => return Ok(event.is_some()),
            Err(e) if transient_lookup(&e) => backoff(hub).await,
            Err(_) => return Err(hub_away()),
        }
    }
}

/// An error if an earlier attempt refused this Ready. An operator who gives it
/// again asks once more, unless the hub has the event: then the answer is out.
pub(super) async fn earlier(hub: &dyn Hub, id: &str, attempt: Attempt) -> Result<()> {
    let Some(doc) = read_doc(hub, &key(id), attempt).await? else {
        return Ok(());
    };
    let saved: Saved = serde_json::from_value(doc.value).map_err(|_| hub_away())?;
    // The mark can have been lost after the hub took the event.
    if attempt == Attempt::Unskip && !saved.sent {
        // One of two is an answer too, and the other still follows it.
        let mut told = is_told(hub, &event_id(id)).await?;
        if !told && saved.refusal.both {
            told = is_told(hub, &operators_id(id)).await?;
        }
        if !told {
            return Ok(());
        }
    }
    Err(Stop::Refused(saved.refusal.redacted()))
}

/// The refusal of which only the operator's event of two may have gone out: the worker's
/// follows. The refusal that an unskip gives has no event of its own.
pub(super) async fn complete(hub: &dyn Hub, id: &str, about: About) -> Result<Option<Refusal>> {
    let Some(doc) = read_doc(hub, &key(id), Attempt::Unskip).await? else {
        return Ok(None);
    };
    let saved: Saved = serde_json::from_value(doc.value).map_err(|_| hub_away())?;
    if !saved.sent && saved.refusal.both && is_told(hub, &operators_id(id)).await? {
        return publish(hub, id, about, saved.refusal).await.map(Some);
    }
    Ok(None)
}

/// The refusal that holds, once the hub has its event.
pub(super) async fn publish(
    hub: &dyn Hub,
    id: &str,
    about: About,
    refusal: Refusal,
) -> Result<Refusal> {
    let untold = |_| Stop::Stuck("the hub did not take the refusal of the Ready".into());
    let key = key(id);
    let (mut saved, revision, new) = match hub.doc_get(&key).await.map_err(untold)? {
        Some(doc) => {
            let mut saved = serde_json::from_value::<Saved>(doc.value).map_err(|_| hub_away())?;
            saved.refusal = saved.refusal.redacted();
            (saved, doc.revision, false)
        }
        None => {
            let saved = Saved {
                refusal: refusal.redacted(),
                sent: false,
            };
            let made = hub.doc_create(&key, json!(saved)).await;
            (saved, made.map_err(untold)?, true)
        }
    };
    if saved.sent {
        return Ok(saved.refusal);
    }
    // The worker's is the last: a reader that keeps one of them keeps that.
    let operators = saved.refusal.both.then(|| (operators_id(id), To::Operator));
    for (event, to) in operators
        .into_iter()
        .chain([(event_id(id), saved.refusal.to)])
    {
        // The answer to an earlier attempt can have been lost. The hub knows a
        // repeated id for a short time only, and this read is of the whole stream.
        if new || hub.fetch(&event).await.map_err(untold)?.is_none() {
            let told = Refusal {
                to,
                both: false,
                ..saved.refusal.clone()
            };
            let mut body = json!(told);
            body["ready"] = json!(id);
            let draft = Draft::new(KIND, body).id(event).about(about.clone());
            hub.publish(draft).await.map_err(untold)?;
        }
    }
    saved.sent = true;
    let marked = hub.doc_update(&key, json!(saved), revision).await;
    marked.map_err(untold)?;
    Ok(saved.refusal)
}
