//! Scripted ticks and shared-evaluator fixtures; no hub, no wall clock (hgl-ai#305).

use std::collections::{BTreeSet, VecDeque};
use std::sync::{Arc, Mutex};

use hgl_ai_bus::{ScriptedClock, TickDelivery, TickSource};
use hgl_ai_proto::timer::secs_to_stamp;
use hgl_ai_proto::{Event, EventKind, Seat, TickEvent};

use super::*;

const START: i64 = 1_800_000_000;

/// What the fake hub keeps between rounds, and what a restart keeps.
#[derive(Default)]
struct World {
    /// Hosts the policy expects: with an empty snapshot each is a missing bridge.
    expected: Vec<&'static str>,
    ledger: Option<(String, u64)>,
    notes: Vec<(String, String)>,
    fail_read: bool,
    fail_send: bool,
    fail_save_after_send: bool,
}

#[derive(Clone, Default)]
struct Fake(Arc<Mutex<World>>);

impl Fake {
    fn expect(&self, hosts: &[&'static str]) {
        self.0.lock().unwrap().expected = hosts.to_vec();
    }

    fn notes(&self) -> Vec<(String, String)> {
        self.0.lock().unwrap().notes.clone()
    }

    fn edit(&self, f: impl FnOnce(&mut World)) {
        f(&mut self.0.lock().unwrap());
    }

    fn ledger(&self) -> Ledger {
        let world = self.0.lock().unwrap();
        world
            .ledger
            .as_ref()
            .map(|(v, _)| serde_json::from_str(v).unwrap())
            .unwrap_or_default()
    }
}

impl Hub for Fake {
    async fn findings(
        &self,
        now: DateTime<Utc>,
        _: &Ledger,
        _: &OverdueLedger,
    ) -> Result<Observations> {
        let world = self.0.lock().unwrap();
        if world.fail_read {
            return Err(invalid("hub unreadable"));
        }
        let policy = Fleet {
            bridge_hosts: world
                .expected
                .iter()
                .map(|h| ((*h).to_string(), BTreeSet::from([Seat::new("w1").unwrap()])))
                .collect(),
            ..Fleet::default()
        };
        let findings = fleet_health::evaluate(
            &policy,
            Duration::from_secs(3600),
            &fleet_health::Snapshot::default(),
            now,
        );
        Ok(Observations {
            findings,
            ..Observations::default()
        })
    }

    async fn load(&self) -> Result<(Ledger, u64)> {
        let world = self.0.lock().unwrap();
        Ok(world
            .ledger
            .as_ref()
            .map_or((Ledger::default(), 0), |(v, r)| {
                (serde_json::from_str(v).unwrap(), *r)
            }))
    }

    async fn save(&self, ledger: &Ledger, revision: u64) -> Result<u64> {
        let mut world = self.0.lock().unwrap();
        let current = world.ledger.as_ref().map_or(0, |(_, r)| *r);
        if current != revision {
            return Err(invalid("revision conflict"));
        }
        if world.fail_save_after_send && !world.notes.is_empty() && revision > 0 {
            world.fail_save_after_send = false;
            return Err(invalid("hub unreachable"));
        }
        world.ledger = Some((serde_json::to_string(ledger).unwrap(), revision + 1));
        Ok(revision + 1)
    }

    async fn load_overdue(&self) -> Result<(OverdueLedger, u64)> {
        Ok((OverdueLedger::default(), 0))
    }

    async fn save_overdue(&self, _: &OverdueLedger, _: u64) -> Result<u64> {
        panic!("this fixture only supplies bridge findings")
    }

    async fn sent(&self, note_id: &str) -> Result<bool> {
        Ok(self
            .0
            .lock()
            .unwrap()
            .notes
            .iter()
            .any(|(id, _)| id == note_id))
    }

    async fn send(&self, note_id: &str, finding: &Finding, since: &str) -> Result<()> {
        let mut world = self.0.lock().unwrap();
        if world.fail_send {
            return Err(invalid("hub unreachable"));
        }
        world
            .notes
            .push((note_id.to_string(), body(finding, since)));
        Ok(())
    }
}

struct Message {
    seq: u64,
    payload: Vec<u8>,
    acked: Arc<Mutex<Vec<(u64, bool)>>>,
}

impl TickMessage for Message {
    fn seq(&self) -> u64 {
        self.seq
    }

    fn subject(&self) -> &str {
        "hgl.events.tick"
    }

    fn published_at(&self) -> DateTime<Utc> {
        DateTime::from_timestamp(START, 0).unwrap()
    }

    fn payload(&self) -> &[u8] {
        &self.payload
    }

    async fn ack(&self) -> hgl_ai_bus::Result<()> {
        self.acked.lock().unwrap().push((self.seq, true));
        Ok(())
    }

    async fn nak(&self, _: Duration) -> hgl_ai_bus::Result<()> {
        self.acked.lock().unwrap().push((self.seq, false));
        Ok(())
    }
}

#[derive(Default)]
struct Source(Arc<Mutex<VecDeque<Message>>>);

impl TickSource for Source {
    type Msg = Message;

    fn is_durable(&self) -> bool {
        true
    }

    fn cursor(&self) -> Option<u64> {
        None
    }

    async fn next_raw(&mut self, _: Duration) -> hgl_ai_bus::Result<Option<Message>> {
        Ok(self.0.lock().unwrap().pop_front())
    }
}

/// A subscriber over scripted ticks, as one process incarnation would hold it.
struct Run {
    queue: Arc<Mutex<VecDeque<Message>>>,
    subscriber: TickSubscriber<Source, ScriptedClock>,
    clock: ScriptedClock,
    outcomes: Arc<Mutex<Vec<(u64, bool)>>>,
    next_seq: u64,
}

impl Run {
    fn new() -> Self {
        let clock = ScriptedClock::new(START);
        let queue = Arc::<Mutex<VecDeque<Message>>>::default();
        Self {
            subscriber: TickSubscriber::with_parts(
                Source(Arc::clone(&queue)),
                clock.clone(),
                [SCHEDULE_FLEET_HEALTH],
            )
            .unwrap(),
            queue,
            clock,
            outcomes: Arc::default(),
            next_seq: 1,
        }
    }

    /// Queue the schedule's next tick.
    fn tick(&mut self) {
        let seq = self.next_seq;
        self.next_seq += 1;
        self.deliver(seq);
    }

    /// Queue tick `seq`, as the hub does for a first delivery or a redelivery.
    fn deliver(&mut self, seq: u64) {
        let mut event = Event::new(
            format!("tick-{SCHEDULE_FLEET_HEALTH}-1-g1-{seq}"),
            secs_to_stamp(START),
            "scheduler".into(),
            EventKind::Tick,
        );
        event.tick = Some(TickEvent {
            schedule: SCHEDULE_FLEET_HEALTH.into(),
            seq,
            due: secs_to_stamp(START),
            not_after: secs_to_stamp(START + 3600),
            manual: false,
        });
        self.queue.lock().unwrap().push_back(Message {
            seq,
            payload: serde_json::to_vec(&event).unwrap(),
            acked: Arc::clone(&self.outcomes),
        });
    }

    /// Deliver the queued tick; true when one was handled.
    async fn handle(&mut self, hub: &Fake) -> bool {
        let Some(tick): Option<TickDelivery<Message>> =
            self.subscriber.next(Duration::ZERO).await.unwrap()
        else {
            return false;
        };
        step(&tick, hub, &self.clock).await.unwrap();
        self.clock.advance(300);
        true
    }

    /// One new tick, handled.
    async fn run(&mut self, hub: &Fake) {
        self.tick();
        assert!(self.handle(hub).await);
    }

    fn outcomes(&self) -> Vec<(u64, bool)> {
        self.outcomes.lock().unwrap().clone()
    }
}

fn hosts_in(fake: &Fake) -> Vec<String> {
    fake.notes()
        .iter()
        .map(|(_, body)| {
            let line = body.lines().next().unwrap();
            line.split("bridge ")
                .nth(1)
                .unwrap()
                .split(' ')
                .next()
                .unwrap()
                .into()
        })
        .collect()
}

#[tokio::test]
async fn a_new_fault_sends_one_priority_note_and_stays_silent() {
    let hub = Fake::default();
    let mut run = Run::new();
    hub.expect(&["host-a"]);
    for _ in 0..4 {
        run.run(&hub).await;
    }
    let notes = hub.notes();
    assert_eq!(notes.len(), 1, "continued ticks stay silent");
    assert!(
        notes[0]
            .1
            .starts_with("[coord] Priority: fleet-health fault: bridge host-a")
    );
    assert!(notes[0].1.contains("First seen "));
    assert!(run.outcomes().iter().all(|(_, acked)| *acked));
    assert_eq!(run.outcomes().len(), 4);
}

#[tokio::test]
async fn healthy_ticks_send_nothing_and_keep_no_ledger() {
    let hub = Fake::default();
    let mut run = Run::new();
    for _ in 0..3 {
        run.run(&hub).await;
    }
    assert!(hub.notes().is_empty());
    assert!(hub.0.lock().unwrap().ledger.is_none());
}

#[tokio::test]
async fn a_recurrence_after_clearing_is_a_new_fault() {
    let hub = Fake::default();
    let mut run = Run::new();
    hub.expect(&["host-a"]);
    run.run(&hub).await;
    run.run(&hub).await;
    hub.expect(&[]);
    run.run(&hub).await;
    assert!(
        hub.ledger().active.is_empty(),
        "a cleared fault is forgotten"
    );
    hub.expect(&["host-a"]);
    run.run(&hub).await;
    run.run(&hub).await;
    let notes = hub.notes();
    assert_eq!(notes.len(), 2);
    assert_ne!(notes[0].0, notes[1].0, "each fault has its own note id");
}

#[tokio::test]
async fn simultaneous_faults_are_tracked_independently() {
    let hub = Fake::default();
    let mut run = Run::new();
    hub.expect(&["host-a"]);
    run.run(&hub).await;
    hub.expect(&["host-a", "host-b"]);
    run.run(&hub).await;
    assert_eq!(hosts_in(&hub), ["host-a", "host-b"]);
    // host-a clears while host-b continues; host-a returns while host-b is still silent.
    hub.expect(&["host-b"]);
    run.run(&hub).await;
    hub.expect(&["host-a", "host-b"]);
    run.run(&hub).await;
    run.run(&hub).await;
    assert_eq!(hosts_in(&hub), ["host-a", "host-b", "host-a"]);
}

#[tokio::test]
async fn redelivery_of_a_handled_tick_sends_nothing_more() {
    let hub = Fake::default();
    let mut run = Run::new();
    hub.expect(&["host-a"]);
    run.run(&hub).await;
    // The hub redelivers tick 1 to the restarted process: the ack was lost with the
    // connection, and the new subscriber has no memory of it.
    let mut restarted = Run::new();
    restarted.deliver(1);
    assert!(restarted.handle(&hub).await);
    assert_eq!(restarted.outcomes(), [(1, true)]);
    assert_eq!(hub.notes().len(), 1);
    assert_eq!(hub.ledger().active.len(), 1);
}

#[tokio::test]
async fn a_restart_keeps_suppression_and_the_clearing_state() {
    let hub = Fake::default();
    hub.expect(&["host-a"]);
    Run::new().run(&hub).await;
    // A new process: new subscriber, nothing in memory, the same hub state.
    let mut restarted = Run::new();
    restarted.run(&hub).await;
    assert_eq!(hub.notes().len(), 1);
    hub.expect(&[]);
    restarted.run(&hub).await;
    let mut again = Run::new();
    hub.expect(&["host-a"]);
    again.run(&hub).await;
    assert_eq!(hub.notes().len(), 2, "clearing survived the restart");
}

#[tokio::test]
async fn a_failed_send_retries_the_tick_and_sends_once_when_delivery_recovers() {
    let hub = Fake::default();
    let mut run = Run::new();
    hub.expect(&["host-a", "host-b"]);
    hub.edit(|w| w.fail_send = true);
    run.run(&hub).await;
    assert_eq!(
        run.outcomes(),
        [(1, false)],
        "the tick is retried, not acked"
    );
    assert!(hub.notes().is_empty());
    assert!(hub.ledger().active.values().all(|f| !f.notified));
    // The next tick (or the redelivery) finds both faults unannounced.
    hub.edit(|w| w.fail_send = false);
    run.run(&hub).await;
    run.run(&hub).await;
    assert_eq!(hosts_in(&hub), ["host-a", "host-b"]);
    assert!(hub.ledger().active.values().all(|f| f.notified));
}

#[tokio::test]
async fn a_note_sent_before_its_record_was_saved_is_not_sent_again() {
    let hub = Fake::default();
    let mut run = Run::new();
    hub.expect(&["host-a"]);
    // The first save (the fault recorded) succeeds, the send succeeds, the second save fails.
    hub.edit(|w| w.fail_save_after_send = true);
    run.tick();
    assert!(run.handle(&hub).await);
    assert_eq!(run.outcomes(), [(1, false)]);
    assert_eq!(hub.notes().len(), 1);
    assert!(hub.ledger().active.values().all(|f| !f.notified));
    // The hub redelivers the retried tick.
    run.deliver(1);
    assert!(run.handle(&hub).await);
    assert_eq!(run.outcomes(), [(1, false), (1, true)]);
    assert_eq!(
        hub.notes().len(),
        1,
        "the retained note is found, not resent"
    );
    assert!(hub.ledger().active.values().all(|f| f.notified));
}

#[tokio::test]
async fn an_unreadable_hub_neither_clears_nor_raises_faults() {
    let hub = Fake::default();
    let mut run = Run::new();
    hub.expect(&["host-a"]);
    run.run(&hub).await;
    hub.edit(|w| w.fail_read = true);
    hub.expect(&[]);
    run.run(&hub).await;
    assert_eq!(run.outcomes(), [(1, true), (2, false)]);
    hub.edit(|w| w.fail_read = false);
    hub.expect(&["host-a"]);
    run.run(&hub).await;
    assert_eq!(hub.notes().len(), 1, "the fault never cleared");
}

#[test]
fn incident_keys_name_the_subject_not_the_moving_evidence() {
    let at = |s| hgl_ai_proto::parse_stamp(s).unwrap();
    let stale = |heartbeat| Finding::StaleBridge {
        host: "host-a".into(),
        last_heartbeat: at(heartbeat),
        unserved_seats: vec![],
    };
    assert_eq!(
        stale("20261208T110000Z").incident_key(),
        stale("20261208T113000Z").incident_key()
    );
    let requeues = |ids: &[&str]| Finding::ShutdownRequeues {
        builder: "b1".into(),
        build_ids: ids.iter().map(|s| (*s).to_string()).collect(),
    };
    assert_eq!(
        requeues(&["r1", "r2"]).incident_key(),
        requeues(&["r1", "r2", "r3"]).incident_key()
    );
    assert_ne!(
        Finding::UnreachableBuilder {
            builder: "b1".into()
        }
        .incident_key(),
        Finding::NonActiveBuilder {
            builder: "b1".into(),
            state: "draining".into()
        }
        .incident_key()
    );
}
