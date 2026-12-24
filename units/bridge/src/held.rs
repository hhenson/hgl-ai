//! The notes that an inbox has given and no turn has taken. A worker's inbox
//! gives later notes while earlier ones are unacknowledged (hgl-ai#2538), so a
//! reply or a closure passes a note that waits. Here is the order of the
//! others. Each stays whole in memory until it has its end: the hub drops a
//! note at the age limit of its stream, also one that waits (hgl-ai#3539).
use super::*;
use kit::hub::{NoteInbox, nats::ACK_WAIT};

/// The kinds that can end a wait or a task (unit.toml). They pass the
/// notes that wait.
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

    /// `d` was here before the inbox was opened again, and does not come again.
    pub fn here(&mut self, d: &Delivery) {
        let seq = d.place().seq;
        if seq <= self.through {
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

    #[test]
    fn a_queue_is_in_stream_order() {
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
        let places: Vec<_> = notes.iter().map(|d| d.place().seq).collect();
        assert_eq!(places, [1, 2, 3, 4, 5, 6]);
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

        // One that was kept here since before the opening is not waited for.
        let mut owed = Owed::open(&inbox, now);
        owed.here(&delivery("note.assign", 3, 1));
        owed.here(&delivery("note.assign", 8, 1));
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
