//! Positive evidence of EVT history. An acknowledgement floor cannot give
//! it: a place can be passed by without a delivery, by a filter, an expiry
//! or an operator. Read the places themselves.
//! A place orders the events of one EVT alone. `At` also orders them across an
//! EVT that was deleted and made again, whose places start anew.
use anyhow::Result;
use futures::{StreamExt, future::BoxFuture};
use hgl_ai_kit::{EventStep, Hub, Message, Place, Time, hub::EVENTS};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::cmp::Ordering;

/// Whether the EVT that was made at `created` gave this message its place. An
/// `unskip` gives a message again with its old place, also after EVT is
/// remade. Older set-asides can lack the hub's acceptance time altogether.
pub(crate) async fn holds(hub: &dyn Hub, m: &Message, created: Time) -> Result<bool> {
    Ok(m.place.stream == EVENTS
        && match m.accepted_at() {
            Some(at) => at >= created,
            None => hub
                .doc_get(&format!("doc.coordinator.aside.{}", m.env.id))
                .await?
                .is_none(),
        })
}

/// The EVT that a place is of, as far as that was known when it was read.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Origin {
    /// When that EVT was made. `None` if it had gone by then.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    created: Option<Time>,
    /// When the hub took the message.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    taken: Option<Time>,
}

impl Origin {
    /// Of an EVT that has gone, and nothing tells when.
    pub const GONE: Self = Self {
        created: None,
        taken: None,
    };

    /// Of a place in the EVT that was made at `created`.
    pub fn of(created: Time) -> Self {
        Self {
            created: Some(created),
            taken: None,
        }
    }

    /// Stream creation time, never the acceptance time of a message.
    pub fn created(self) -> Option<Time> {
        self.created
    }

    /// Each origin in this record whose EVT is known.
    pub fn all_in(record: &Value) -> Vec<Self> {
        match record {
            Value::Object(fields) => {
                let own = fields.keys().all(|key| key == "created" || key == "taken");
                if own && fields.contains_key("created") {
                    return Self::deserialize(record).into_iter().collect();
                }
                fields.values().flat_map(Self::all_in).collect()
            }
            Value::Array(items) => items.iter().flat_map(Self::all_in).collect(),
            _ => Vec::new(),
        }
    }

    /// Of a place in today's EVT.
    pub async fn today(hub: &dyn Hub) -> Result<Self> {
        Ok(Self::of(hub.stream_state("evt.forge.pr").await?.created))
    }

    /// The origin of a saved place with nothing that tells what was there. Past
    /// the end of today's EVT it is of one that has gone. Else it is not known.
    pub async fn past_end(hub: &dyn Hub, seq: u64) -> Result<Option<Self>> {
        Self::left(hub, seq, None).await
    }

    /// The same of a place in a record that was `saved` then. All places in one
    /// from before today's EVT was made are of one that has gone.
    pub async fn left(hub: &dyn Hub, seq: u64, saved: Option<Time>) -> Result<Option<Self>> {
        let state = hub.stream_state("evt.forge.pr").await?;
        Ok(Self::gone(&state, seq, saved).then_some(Self::GONE))
    }

    fn gone(state: &hgl_ai_kit::StreamState, seq: u64, saved: Option<Time>) -> bool {
        seq > state.last || saved.is_some_and(|at| at < state.created)
    }

    /// Date a legacy place against one snapshot, before rewriting the
    /// document loses its timestamp. A later write can preserve old places.
    pub fn legacy(state: &hgl_ai_kit::StreamState, seq: u64, saved: Option<Time>) -> Self {
        if Self::gone(state, seq, saved) {
            Self::GONE
        } else {
            Self::of(state.created)
        }
    }

    /// The origin of a place that an earlier version saved without one. It is
    /// of today's EVT only if that holds an event of these kinds there which
    /// `is` tells to say the same. Another event can have taken the place.
    pub async fn of_place(
        hub: &dyn Hub,
        kinds: &[&str],
        seq: u64,
        is: impl Fn(&Message) -> bool,
    ) -> Result<Self> {
        let state = hub.stream_state("evt.forge.pr").await?;
        if seq == 0 || seq > state.last {
            return Ok(Self::GONE);
        }
        let filters: Vec<_> = kinds.iter().map(|k| (*k).to_owned()).collect();
        let (after, at) = (Place::new(EVENTS, seq - 1), Place::new(EVENTS, seq));
        Ok(match hub.event_next(&filters, &after, &at).await? {
            EventStep::Event(m) if is(&m) => Self {
                created: Some(state.created),
                taken: m.accepted_at(),
            },
            _ => Self::GONE,
        })
    }

    /// The same for the event with this ID. A remade EVT can hold another event
    /// under the ID of an old one, so `is` tells here too.
    pub async fn of_event(
        hub: &dyn Hub,
        seq: u64,
        id: &str,
        is: impl Fn(&Message) -> bool,
    ) -> Result<Self> {
        match hub.fetch(id).await? {
            Some(m) if m.place == Place::new(EVENTS, seq) && is(&m) => Self::read(hub, &m).await,
            _ => Ok(Self::GONE),
        }
    }

    pub async fn read(hub: &dyn Hub, m: &Message) -> Result<Self> {
        let created = hub.stream_state("evt.forge.pr").await?.created;
        Ok(Self {
            created: holds(hub, m, created).await?.then_some(created),
            taken: m.accepted_at(),
        })
    }

    /// Whether this one, of an EVT that had gone, is older than the EVT made
    /// at `created`.
    fn before(&self, created: Time) -> bool {
        self.taken.is_none_or(|at| at < created)
    }

    /// Whether its EVT was there at this time.
    pub fn since(&self, at: Time) -> bool {
        self.created.is_some_and(|created| at >= created)
    }

    /// A reply cannot predate the trigger. Older deliveries may only
    /// establish the lower bound given by the creation of the stream.
    pub fn can_answer_at(&self, at: Time) -> bool {
        self.since(at) && self.taken.is_none_or(|taken| at >= taken)
    }

    /// Whether its EVT is known to be made after this time.
    pub fn after(&self, at: Time) -> bool {
        self.created.is_some_and(|created| at < created)
    }

    /// What tells the IDs of this EVT from those of any other, the same at each
    /// reading. A redelivery finds by it what was sent. None if nothing tells
    /// which EVT it is.
    pub fn mark(&self) -> Option<String> {
        let at = self.created.or(self.taken)?;
        // To the nanosecond, as two of them are told apart elsewhere.
        let (seconds, nanos) = (at.timestamp(), at.timestamp_subsec_nanos());
        Some(format!("{seconds:x}{nanos:08x}"))
    }

    /// Whether both are known to be of one EVT.
    pub fn same_evt(&self, other: &Self) -> bool {
        self.created.is_some() && self.created == other.created
    }

    /// Whether this one is of an EVT that is known to be made after the other's.
    pub fn remade_since(&self, other: &Self) -> bool {
        match (self.created, other.created) {
            (Some(a), Some(b)) => a > b,
            (Some(a), None) => other.before(a),
            _ => false,
        }
    }

    fn order(&self, other: &Self) -> Ordering {
        match (self.created, other.created) {
            (Some(a), Some(b)) => a.cmp(&b),
            (None, Some(b)) if self.before(b) => Ordering::Less,
            (Some(a), None) if other.before(a) => Ordering::Greater,
            // Both can be of one EVT that has gone since. The hub's times then
            // tell what the places cannot. One without a time is not known to
            // be newer than one that has it.
            _ => self.taken.cmp(&other.taken),
        }
    }
}

/// A place of EVT with its origin. Without one, as for no place at all, it is
/// compared as it is.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct At {
    pub seq: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub origin: Option<Origin>,
}

impl At {
    /// A place as it is saved, beside its origin.
    pub fn of(seq: u64, origin: Option<Origin>) -> Self {
        Self { seq, origin }
    }

    /// What tells the IDs that are made from this place from those of another EVT.
    pub fn mark(&self) -> Option<String> {
        self.origin.and_then(|origin| origin.mark())
    }

    /// The place of this event.
    pub async fn read(hub: &dyn Hub, m: &Message) -> Result<Self> {
        Ok(Self {
            seq: m.place.seq,
            origin: Some(Origin::read(hub, m).await?),
        })
    }

    /// The order by origin alone.
    pub fn origins(&self, other: &Self) -> Ordering {
        match (&self.origin, &other.origin) {
            (Some(a), Some(b)) => a.order(b),
            _ => Ordering::Equal,
        }
    }

    /// Whether both are known to be one place of one EVT. Two of EVTs that
    /// have gone, with nothing to tell when, are not.
    pub fn same_place(&self, other: &Self) -> bool {
        let known = self.origin != Some(Origin::GONE);
        self.seq == other.seq && known && self.origins(other).is_eq()
    }

    /// Whether both name one item. Two that were saved alike do, also where
    /// nothing tells which EVT they are of.
    pub fn is(&self, other: &Self) -> bool {
        self.seq == other.seq && (self.origin == other.origin || self.same_place(other))
    }

    pub fn newer(&self, other: &Self) -> bool {
        self.origins(other).then(self.seq.cmp(&other.seq)) == Ordering::Greater
    }

    /// The newer of the two.
    pub fn or_newer(self, other: Self) -> Self {
        if other.newer(&self) { other } else { self }
    }
}

/// A part of an ID that no other one has, for what is saved before it goes out.
/// The place of an event alone does not do: an EVT that is made again gives it to
/// another, and what an ID stands for can outlive that.
pub(crate) fn unique() -> String {
    hgl_ai_kit::hub::new_id()[..16].to_owned()
}

/// These in the order of their places, across an EVT that was remade. Those of
/// one place keep their order.
pub(crate) fn in_order<T>(items: impl IntoIterator<Item = T>, at: impl Fn(&T) -> At) -> Vec<T> {
    let mut found: Vec<T> = Vec::new();
    for item in items {
        let place = at(&item);
        let before = found.iter().rposition(|f| !at(f).newer(&place));
        found.insert(before.map_or(0, |i| i + 1), item);
    }
    found
}

/// These with a number for each that orders them where no EVT is known. In one
/// EVT it is the place. Across two it goes on above the older one's, so that no
/// two places get one number.
pub(crate) fn ranks(places: impl IntoIterator<Item = At>) -> Vec<(At, u64)> {
    let mut found: Vec<(At, u64)> = Vec::new();
    for at in in_order(places, |at| *at) {
        let rank = match found.last() {
            Some((last, rank)) if at.newer(last) => at.seq.max(rank + 1),
            Some((_, rank)) => *rank,
            None => at.seq,
        };
        found.push((at, rank));
    }
    found
}

/// The event at this place, unless its EVT is known to have gone. Another event
/// can have taken the place since.
pub(crate) fn event_at(hub: &dyn Hub, at: At) -> BoxFuture<'_, Result<Option<Message>>> {
    Box::pin(async move {
        if let Some(origin) = at.origin
            && origin.created != Origin::today(hub).await?.created
        {
            return Ok(None);
        }
        Ok(hub.read_at(&Place::new(EVENTS, at.seq)).await?)
    })
}

/// Read every EVT place after `after` through `through`, in order, with
/// `ahead` places asked for at once. Gives the first place that holds no
/// readable event, where the read stops.
pub async fn read_history(
    hub: &dyn Hub,
    after: u64,
    through: u64,
    ahead: usize,
    mut each: impl FnMut(Message),
) -> Result<Option<u64>> {
    let mut places = futures::stream::iter(after..through)
        .map(|before| async move {
            let place = Place::new(EVENTS, before + 1);
            (place.seq, hub.read_at(&place).await)
        })
        .buffered(ahead);
    while let Some((seq, read)) = places.next().await {
        match read? {
            Some(m) => each(m),
            None => return Ok(Some(seq)),
        }
    }
    Ok(None)
}

/// What is at the place `seq`, for a reader of this kind of event.
pub(crate) async fn step_at(
    hub: &dyn Hub,
    kind: &str,
    seq: u64,
) -> hgl_ai_kit::hub::Result<EventStep> {
    let after = Place::new(EVENTS, seq.saturating_sub(1));
    let through = Place::new(EVENTS, seq);
    hub.event_next(&[kind.to_owned()], &after, &through).await
}

/// Every step of today's EVT after the place `after`, in order, with `ahead` asked for
/// at once. What has aged out since is passed over as one gap, however long.
pub(crate) async fn steps_since(
    hub: &dyn Hub,
    kind: &str,
    after: u64,
    ahead: usize,
    mut each: impl FnMut(EventStep),
) -> Result<()> {
    let tail = hub.events_tail().await?;
    let first = Place::new(EVENTS, after);
    let from = match hub.event_next(&[kind.to_owned()], &first, &tail).await? {
        EventStep::Gap { last, .. } => last.seq,
        _ => after,
    };
    let mut steps = futures::stream::iter(from..tail.seq)
        .map(|before| async move { step_at(hub, kind, before + 1).await })
        .buffered(ahead);
    while let Some(step) = steps.next().await {
        each(step?);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn time(s: i64) -> Time {
        Time::UNIX_EPOCH + chrono::Duration::seconds(s)
    }
    fn at(seq: u64, created: Option<i64>, taken: Option<i64>) -> At {
        let origin = Some(Origin {
            created: created.map(time),
            taken: taken.map(time),
        });
        At { seq, origin }
    }
    fn older(a: At, b: At) {
        assert!(b.newer(&a) && !a.newer(&b), "{a:?} {b:?}");
    }

    #[test]
    fn a_place_counts_only_within_its_own_evt() {
        let fresh = at(52, Some(100), Some(110));
        // Read while its EVT was there, or given again after that had gone.
        older(at(91, Some(0), Some(50)), fresh);
        older(at(91, None, Some(50)), fresh);
        older(at(91, None, None), fresh);
        // One EVT: the place alone.
        older(fresh, at(53, Some(100), Some(110)));
        older(fresh, at(53, Some(100), None));
        assert!(!fresh.newer(&fresh));
    }

    #[test]
    fn a_restored_place_can_be_newer_than_one_of_an_evt_that_has_gone() {
        let saved = at(91, Some(0), Some(50));
        older(saved, at(95, None, Some(60)));
        older(at(88, None, Some(40)), saved);
        // Of an EVT between that one and today's.
        older(saved, at(3, None, Some(70)));
        // Both had gone, and the undated one can be of any EVT.
        older(at(91, None, None), at(53, None, Some(50)));
        older(at(90, None, None), at(91, None, None));
        // The same message again.
        let again = at(91, None, Some(50));
        assert!(!again.newer(&saved) && !saved.newer(&again));
    }

    #[test]
    fn places_are_put_in_order_across_evts() {
        let given = [
            at(54, Some(100), Some(120)),
            at(81, Some(0), Some(50)),
            at(52, Some(100), Some(110)),
            at(7, Some(0), Some(10)),
            at(90, None, None),
        ];
        let found: Vec<_> = in_order(given, |a| *a).iter().map(|a| a.seq).collect();
        assert_eq!(found, [90, 7, 81, 52, 54]);
    }

    #[test]
    fn only_a_known_evt_makes_two_places_one() {
        let (old, gone) = (at(81, Some(0), Some(50)), at(81, None, None));
        assert!(old.same_place(&at(81, Some(0), None)));
        assert!(old.same_place(&at(81, None, Some(50))));
        for other in [gone, at(81, Some(100), Some(110)), at(80, Some(0), None)] {
            assert!(!old.same_place(&other) && !other.same_place(&old));
        }
        assert!(!gone.same_place(&gone));
    }

    #[test]
    fn an_evt_is_later_only_if_it_is_known_to_be() {
        let of = |created, taken| at(1, created, taken).origin.unwrap();
        let fresh = of(Some(100), Some(110));
        for old in [of(Some(0), Some(50)), of(None, Some(50)), Origin::GONE] {
            assert!(fresh.remade_since(&old) && !old.remade_since(&fresh));
        }
        assert!(!fresh.remade_since(&of(Some(100), Some(105))));
        assert!(!of(None, Some(60)).remade_since(&of(None, Some(50))));
    }

    #[test]
    fn ranks_keep_the_places_of_one_evt_and_put_a_newer_one_above() {
        let numbers = |given: &[At]| -> Vec<u64> {
            let found = ranks(given.iter().copied());
            found.iter().map(|(_, rank)| *rank).collect()
        };
        let new = |seq| at(seq, Some(100), Some(110));
        let old = |seq| at(seq, Some(0), Some(50));
        assert_eq!(numbers(&[new(54), new(52), new(90)]), [52, 54, 90]);
        assert_eq!(numbers(&[new(1), old(81), old(80)]), [80, 81, 82]);
        assert_eq!(
            numbers(&[new(53), old(53), old(7), new(90)]),
            [7, 53, 54, 90]
        );
        assert_eq!(numbers(&[new(53), new(53)]), [53, 53]);
    }

    #[test]
    fn an_item_is_told_from_another_at_its_place() {
        let (old, gone) = (at(53, Some(0), Some(50)), at(53, None, None));
        assert!(old.is(&old) && gone.is(&gone));
        assert!(old.is(&at(53, None, Some(50))));
        for other in [at(53, Some(100), Some(110)), gone, at(52, Some(0), None)] {
            assert!(!old.is(&other) && !other.is(&old));
        }
    }

    #[test]
    fn the_mark_of_an_evt_is_the_same_at_each_reading_and_no_others() {
        let mark = |created, taken| at(1, created, taken).origin.unwrap().mark();
        let fresh = mark(Some(100), Some(110));
        assert!(fresh.is_some());
        assert_eq!(fresh, mark(Some(100), None));
        assert_ne!(fresh, mark(Some(0), Some(50)));
        assert_ne!(fresh, mark(None, Some(50)));
        let next = Origin::of(time(100) + chrono::Duration::nanoseconds(1));
        assert_ne!(fresh, next.mark());
        assert_eq!(mark(None, None), None);
    }

    #[test]
    fn a_place_without_an_origin_is_compared_as_it_is() {
        let saved = At {
            seq: 91,
            origin: None,
        };
        older(at(90, Some(100), Some(110)), saved);
        older(saved, at(92, None, None));
    }
}
