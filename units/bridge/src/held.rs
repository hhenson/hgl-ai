//! The notes that an inbox has given and no turn has taken. A worker's inbox
//! gives later notes while earlier ones are unacknowledged (hgl-ai#2538), so a
//! reply or a closure passes a note that waits. Here are the bounds that
//! follow: the order of the other notes, and how many stay whole in memory.
use super::*;
use kit::hub::{NoteInbox, nats::ACK_WAIT};

/// The kinds that can end a wait or a task (unit.toml). They stay whole, and
/// they pass the notes that wait.
pub(super) fn reply(msg: &Message) -> bool {
    matches!(
        msg.env.kind.as_str(),
        "note.build" | "note.test" | "note.answer" | "note.report" | "note.closed" | "note.landed"
    )
}

/// Put `d` into `queue` at its place in the stream: a note given again, as
/// after a restart, can come after later ones.
pub(super) fn queue(queue: &mut VecDeque<Delivery>, d: Delivery) {
    let seq = d.place().seq;
    let after = queue.iter().rposition(|p| p.place().seq < seq);
    queue.insert(after.map_or(0, |i| i + 1), d);
}

/// Keep the first `window` other notes of `queue` whole. A later one keeps its
/// envelope, which says whether it waits, and [`whole`] reads it again when a
/// turn takes it.
pub(super) fn trim(queue: &mut VecDeque<Delivery>, window: u32) {
    let mut kept = 0;
    for d in queue {
        let Ok(msg) = &mut d.message else {
            continue;
        };
        if reply(msg) || msg.body.is_null() {
            continue;
        }
        if kept < window {
            kept += 1;
        } else {
            msg.body = Value::Null;
        }
    }
}

/// `msg` with the body that [`trim`] let go. None: the hub holds it no longer. A
/// stream that was made again, or restored to an earlier position, can have
/// another record at the note's place: then the note is found by its id.
pub(super) async fn whole(bus: &Bus, msg: &Message) -> Result<Option<Message>> {
    if !msg.body.is_null() {
        return Ok(Some(msg.clone()));
    }
    let id = &msg.env.id;
    let ours = |m: &Message| m.env.id == *id && m.env.kind.starts_with("note.");
    let read = match bus.hub.read_at(&msg.place).await?.filter(ours) {
        None => bus.hub.fetch(id).await?.filter(ours),
        read => read,
    };
    // The place stays the one that the delivery gave.
    Ok(read.map(|read| Message {
        body: read.body,
        ..msg.clone()
    }))
}

/// What an inbox had given and not settled when it opened, as after a bridge
/// that stopped. Each comes again once its acknowledgement wait ends. Until all
/// have, only replies pass, so that the other notes keep their order.
#[derive(Default)]
pub(super) struct Owed {
    count: usize,
    through: u64,
    given: std::collections::BTreeSet<u64>,
    /// No acknowledgement wait that began before the opening goes on past this.
    until: Time,
    /// The inbox was not read for a time before this: what came meanwhile is all here
    /// from then on.
    behind: Time,
}

impl Owed {
    pub fn open(inbox: &NoteInbox, now: Time) -> Self {
        Self {
            count: inbox.opened_pending,
            through: inbox.opened_through,
            given: Default::default(),
            until: now + ACK_WAIT,
            behind: now,
        }
    }

    /// The inbox is read again after a hold. What it gave meanwhile can have to come again.
    pub fn resumed(&mut self, now: Time) {
        self.behind = now + ACK_WAIT;
    }

    /// Whether every note that the inbox had is here.
    pub fn current(&self, now: Time) -> bool {
        !self.out(now) && now >= self.behind
    }

    pub fn given(&mut self, d: &Delivery) {
        let seq = d.place().seq;
        if d.delivered > 1 && seq <= self.through {
            self.given.insert(seq);
        }
    }

    /// Whether some are still to come.
    pub fn out(&self, now: Time) -> bool {
        self.given.len() < self.count && now < self.until
    }

    /// Whether `msg` waits for them.
    pub fn holds(&self, msg: &Message, now: Time) -> bool {
        !reply(msg) && self.out(now)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn delivery(kind: &str, seq: u64, delivered: u64) -> Delivery {
        let (env, body) = Draft::new(kind, json!({"text":"x"}))
            .stamp("coordinator", &kit::ScriptedClock::at_epoch());
        let place = kit::Place::new("notes", seq);
        let mut d = Delivery::detached(Message { env, body, place });
        d.delivered = delivered;
        d
    }

    fn places(queue: &VecDeque<Delivery>) -> Vec<(u64, bool)> {
        queue
            .iter()
            .map(|d| {
                let msg = d.message.as_ref().unwrap();
                (msg.place.seq, !msg.body.is_null())
            })
            .collect()
    }

    #[test]
    fn a_queue_is_in_stream_order_with_a_bounded_number_of_bodies() {
        let mut notes = VecDeque::new();
        for (kind, seq) in [
            ("note.assign", 2),
            ("note.assign", 4),
            ("note.test", 5),
            ("note.assign", 1),
            ("note.closed", 6),
            ("note.assign", 3),
        ] {
            queue(&mut notes, delivery(kind, seq, 1));
        }
        trim(&mut notes, 2);
        assert_eq!(
            places(&notes),
            [
                (1, true),
                (2, true),
                (3, false),
                (4, false),
                (5, true),
                (6, true)
            ]
        );
        // A body once let go counts for nothing: the next one is kept.
        notes.pop_front();
        trim(&mut notes, 2);
        assert_eq!(places(&notes)[..3], [(2, true), (3, false), (4, false)]);
    }

    /// The hub's stream was made again or restored: another note, or none, is at the
    /// place that the delivery gave.
    #[tokio::test(start_paused = true)]
    async fn a_body_that_is_read_again_is_of_the_same_note() {
        let paths = [PathBuf::from("../../contracts")];
        let p = kit::testing::player::Player::new(&paths).unwrap();
        let bus = Bus {
            hub: p.connect(&p.identity("bridge")),
            contracts: Arc::new(Mutex::new(Contracts::open(&paths).unwrap())),
            publications: Default::default(),
            bound: Default::default(),
            senders: Default::default(),
            kin: Default::default(),
            link: None,
        };
        let coordinator = p.connect("coordinator");
        let send = async |id: &str| {
            let note = Draft::new("note.assign", json!({"text":id})).id(id);
            coordinator.send_note("desk", note).await.unwrap().place
        };
        let (one, two) = (send("one").await, send("two").await);
        let mut held = bus.hub.fetch("one").await.unwrap().unwrap();
        held.body = Value::Null;
        let read = whole(&bus, &held).await.unwrap().unwrap();
        assert_eq!(read.body, json!({"text":"one"}));
        for place in [two.clone(), kit::Place::new(&two.stream, two.seq + 1)] {
            held.place = place.clone();
            let read = whole(&bus, &held).await.unwrap().unwrap();
            assert_eq!(read.body, json!({"text":"one"}));
            assert_eq!((read.env.id.as_str(), &read.place), ("one", &place));
        }
        held.place = two;
        p.hub.remove(&one);
        assert!(whole(&bus, &held).await.unwrap().is_none());
    }

    #[test]
    fn notes_given_before_the_opening_hold_the_others_until_all_came_again() {
        let now = Time::default();
        let inbox = NoteInbox {
            opened_pending: 2,
            opened_through: 7,
            deliveries: futures::stream::pending().boxed(),
        };
        let mut owed = Owed::open(&inbox, now);
        let message = |kind: &str| delivery(kind, 9, 1).message.unwrap();
        assert!(owed.holds(&message("note.assign"), now));
        for kind in [
            "note.build",
            "note.test",
            "note.answer",
            "note.report",
            "note.closed",
            "note.landed",
        ] {
            assert!(!owed.holds(&message(kind), now), "{kind}");
        }
        // A first delivery, and one after the opening, are none of them.
        owed.given(&delivery("note.assign", 3, 1));
        owed.given(&delivery("note.assign", 8, 2));
        owed.given(&delivery("note.assign", 3, 2));
        owed.given(&delivery("note.assign", 3, 3));
        assert!(owed.out(now));
        owed.given(&delivery("note.assign", 7, 2));
        assert!(!owed.out(now));

        // One that another holder settled never comes: the wait has its end.
        let owed = Owed::open(&inbox, now);
        assert!(owed.out(now + ACK_WAIT - chrono::Duration::seconds(1)));
        assert!(!owed.out(now + ACK_WAIT));

        // An inbox that was not read for a time is behind, and holds no note for that.
        let inbox = NoteInbox {
            opened_pending: 0,
            opened_through: 0,
            deliveries: futures::stream::pending().boxed(),
        };
        let mut owed = Owed::open(&inbox, now);
        assert!(owed.current(now));
        owed.resumed(now);
        assert!(!owed.current(now) && !owed.out(now));
        assert!(owed.current(now + ACK_WAIT));
    }
}
