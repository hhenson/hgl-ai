//! What a step gives its commit, and what no commit takes.

use std::collections::HashSet;

use serde_json::Value;

use super::out::ASK_WINDOW;
use super::record::prefix;
use crate::clock::Time;
use crate::hub::nats::check_doc;
use crate::hub::{Draft, For, Hub, HubError, Place, Result, Seat, new_id, preflight};

/// What a step has happen once. The journal gives an event and a note its id. A wake or a watch replaces an earlier one of its tag.
// As the units write it: each is made once and goes into its commit.
#[allow(clippy::large_enum_variant)]
#[derive(Debug, Clone, PartialEq)]
pub enum Effect {
    /// An event of the unit.
    Publish(Draft),
    Note {
        to: Seat,
        note: Draft,
    },
    /// A request. Its reply, or that none came by `until`, is a [`Cause::Answer`](super::Cause).
    /// It is asked by [`Lane::wait`](super::Lane::wait). `until` is at most 5 minutes away:
    /// an installed hub may keep a reply and know a repeated request for as little as 10
    /// minutes (`reply_age_seconds`), past which an ask repeated after a stop would run again.
    /// It may have an id, for a state that names it: that of an earlier ask asks that again.
    Ask {
        request: Draft,
        until: Time,
    },
    /// A [`Cause::Wake`](super::Cause) at `at`.
    Wake {
        tag: String,
        at: Time,
    },
    /// A [`Cause::Changed`](super::Cause) for the document as it is, where there is one, and
    /// as it changes, until the lane is closed.
    Watch {
        tag: String,
        doc: String,
    },
    /// A [`Cause::Handed`](super::Cause) in another lane of the unit, or in this one.
    Hand {
        lane: String,
        tag: String,
        body: Value,
    },
}

impl Effect {
    /// [`Lane::wait`](super::Lane::wait) has what comes of it.
    pub(super) fn is_awaited(&self) -> bool {
        matches!(
            self,
            Self::Ask { .. } | Self::Wake { .. } | Self::Watch { .. }
        )
    }
}

/// What became of one effect.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Sent {
    /// The id of the message; of an effect that sends none, its own.
    pub id: String,
    /// Where the hub put the event or the note.
    pub place: Option<Place>,
}

/// Give each effect its id, and refuse one that the hub never takes: once committed, it
/// would stop the lane. `asked`: the ids that the lane waits for.
pub(super) fn checked(
    hub: &dyn Hub,
    unit: &str,
    out: Vec<Effect>,
    mut asked: HashSet<String>,
) -> Result<Vec<(String, Effect)>> {
    let invalid = |why: String| Err(HubError::Invalid(why));
    let mut all = Vec::new();
    for mut effect in out {
        let id = match &mut effect {
            Effect::Publish(draft) => {
                if !draft.kind.starts_with(&format!("evt.{unit}.")) {
                    return invalid(format!("{} is no event of {unit}", draft.kind));
                }
                own(hub, draft, For::Events)?
            }
            Effect::Note { to, note } => own(hub, note, For::Seat(to))?,
            Effect::Ask { request, until } => {
                if *until > hub.clock().now() + ASK_WINDOW {
                    return invalid(format!("{} waits for more than 5 minutes", request.kind));
                }
                let id = named(hub, request, For::Unit(*until))?;
                if !asked.insert(id.clone()) {
                    return invalid(format!("{id} is the id of two asks"));
                }
                id
            }
            Effect::Watch { doc, .. } => check_doc(doc).map(|_| new_id())?,
            Effect::Hand { lane, .. } => {
                check_doc(&format!("{}{lane}", prefix(unit))).map(|_| new_id())?
            }
            Effect::Wake { .. } => new_id(),
        };
        all.push((id, effect));
    }
    Ok(all)
}

/// Of a message that the hub knows by its id alone: a used one would be taken for what the
/// hub has under it, and never sent.
fn own(hub: &dyn Hub, draft: &mut Draft, to: For<'_>) -> Result<String> {
    if let Some(id) = &draft.id {
        let why = format!("{} has the id {id}: the journal gives it one", draft.kind);
        return Err(HubError::Invalid(why));
    }
    named(hub, draft, to)
}

fn named(hub: &dyn Hub, draft: &mut Draft, to: For<'_>) -> Result<String> {
    if draft.expected_events_tail.is_some() {
        let why = format!("{} is sent again later: it can expect no tail", draft.kind);
        return Err(HubError::Invalid(why));
    }
    let id = preflight(hub, draft, to)?;
    draft.id = Some(id.clone());
    Ok(id)
}
