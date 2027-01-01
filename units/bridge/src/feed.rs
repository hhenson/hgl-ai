//! The hub's events from the first to the last that there is now, for a reader that keeps
//! no durable name: `bridge status`, and a drain record that is written again. Each place
//! is one call to the hub, so stretches of the stream are read side by side.
use super::*;
use kit::{
    Place,
    hub::{EVENTS, EventStep},
};

/// How many stretches are read at once, and how many places each has.
pub(super) const AHEAD: usize = 32;
const STRETCH: u64 = 256;

/// The events that a read found, in the hub's order.
#[derive(Default)]
pub(super) struct Feed {
    pub events: Vec<Message>,
    /// The first and the last place of each stretch whose events are not known: the hub
    /// holds them no longer, or the kit cannot read them.
    pub gaps: Vec<(u64, u64)>,
    /// Those of them that the hub holds, and the kit cannot read.
    pub unread: Vec<u64>,
}

impl Feed {
    /// The first event found after `place`.
    pub fn after(&self, place: u64) -> Option<&Message> {
        let next = self.events.partition_point(|m| m.place.seq <= place);
        self.events.get(next)
    }
}

pub(super) async fn read(hub: &dyn Hub, filters: &[String]) -> kit::hub::Result<Feed> {
    let tail = hub.events_tail().await?.seq;
    range(hub, filters, 0, tail).await
}

pub(super) async fn range(
    hub: &dyn Hub,
    filters: &[String],
    from: u64,
    tail: u64,
) -> kit::hub::Result<Feed> {
    let mut all = Feed::default();
    pages(hub, filters, from, tail, |part| {
        all.events.extend(part.events);
        all.gaps.extend(part.gaps);
        all.unread.extend(part.unread);
    })
    .await?;
    Ok(all)
}

/// Deliver each page in order, retaining only the in-flight stretches.
pub(super) async fn pages(
    hub: &dyn Hub,
    filters: &[String],
    from: u64,
    tail: u64,
    mut take: impl FnMut(Feed),
) -> kit::hub::Result<()> {
    let starts = (from..tail).step_by(STRETCH as usize);
    let mut parts = futures::stream::iter(starts)
        .map(|from| stretch(hub, filters, from, tail.min(from.saturating_add(STRETCH))))
        .buffered(AHEAD);
    while let Some(part) = parts.next().await {
        take(part?);
    }
    Ok(())
}

/// The events after `from`, up to and including `through`.
async fn stretch(
    hub: &dyn Hub,
    filters: &[String],
    from: u64,
    through: u64,
) -> kit::hub::Result<Feed> {
    let through = Place::new(EVENTS, through);
    let mut at = Place::new(EVENTS, from);
    let mut found = Feed::default();
    loop {
        match hub.event_next(filters, &at, &through).await? {
            EventStep::End => return Ok(found),
            EventStep::Passed(place) => at = place,
            EventStep::Gap { first, last } => {
                found.gaps.push((first.seq, last.seq));
                at = last;
            }
            EventStep::Unread(message) => {
                at = message.place;
                found.gaps.push((at.seq, at.seq));
                found.unread.push(at.seq);
            }
            EventStep::Event(message) => {
                at = message.place.clone();
                found.events.push(*message);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use kit::testing::player::Player;

    /// Over the end of a stretch, with an event that no filter takes and one that is gone.
    #[tokio::test(start_paused = true)]
    async fn a_read_has_every_event_in_order_and_names_what_is_gone() {
        let p = Player::new(&["../../contracts".into()]).unwrap();
        let hub = p.hub.connect("bridge.one");
        let none = read(&hub, &["evt.bridge.>".into()]).await.unwrap();
        assert!(none.events.is_empty() && none.gaps.is_empty());
        let mut places = Vec::new();
        for n in 0..STRETCH + 3 {
            let kind = ["evt.bridge.note", "evt.bridge.seat"][usize::from(n == 1)];
            let draft = Draft::new(kind, json!({ "n": n })).id(format!("e-{n}"));
            places.push(hub.publish(draft).await.unwrap().place);
        }
        p.hub.remove(&places[4]);
        let feed = read(&hub, &["evt.bridge.note".into()]).await.unwrap();
        let found: Vec<_> = feed.events.iter().map(|m| m.place.seq).collect();
        let mut kept: Vec<_> = places.iter().map(|p| p.seq).collect();
        kept.remove(4);
        kept.remove(1);
        assert_eq!(found, kept);
        assert_eq!(feed.gaps, [(places[4].seq, places[4].seq)]);
        let next = feed.after(places[4].seq).unwrap();
        assert_eq!(next.place, places[5]);
        assert!(feed.after(places.last().unwrap().seq).is_none());
    }
}
