//! The place of a finished task goes once, however often its end is carried out, and a
//! checkout that was opened since stays (hgl-ai#6654).
use super::*;
use crate::lane::scripted::{Place, Script};
use faulty::{Fault, Faulty};
use hgl_ai_kit::clock::ScriptedClock;
use hgl_ai_kit::testing::player::{UnitToml, doc_contracts_of};

const TASK: &str = "host-a=demo=12";
const ROW: &str = "doc.builder.landing.demo.12";
const EVENT: &str = "evt.coordinator.decision";

struct Ended {
    _root: tempfile::TempDir,
    memory: MemoryHub,
    clock: ScriptedClock,
    h: Bus,
    worker: Worker,
    script: Arc<Script>,
}

impl Ended {
    /// The task has a place, in the opening `first`.
    async fn new() -> Self {
        let (memory, clock) = MemoryHub::scripted();
        let (memory, h) = on(memory);
        let root = tempfile::tempdir().unwrap();
        let worker = worker(root.path()).await;
        let script = worker.lane.cfg.script.clone().unwrap();
        script.tree.lock().unwrap().place = Some(Place::default());
        let site = Self {
            _root: root,
            memory,
            clock,
            h,
            worker,
            script,
        };
        site.open("first");
        site
    }

    /// [`Self::new`], for a task that ended before in this EVT, so that its closure counts.
    async fn again() -> Self {
        let site = Self::new().await;
        ended_once((&site.memory, site.h.as_ref()), ("demo", 12)).await;
        site.clock.advance(chrono::Duration::seconds(2));
        site
    }

    fn open(&self, opening: &str) {
        let mut tree = self.script.tree.lock().unwrap();
        tree.place.as_mut().unwrap().opening = Some(opening.into());
    }

    /// The opening that stands, and how many removals tree has carried out.
    fn place(&self) -> (Option<String>, usize) {
        let tree = self.script.tree.lock().unwrap();
        let removed = &tree.removed;
        assert!(removed.iter().all(|place| place == TASK), "{removed:?}");
        let opening = tree.place.as_ref().unwrap().opening.clone();
        (opening, removed.len())
    }

    async fn made(&self) -> hgl_ai_kit::StreamState {
        self.h.stream_state(EVENT).await.unwrap()
    }

    /// A build that is asked for now, and has the place in `opening` at once.
    async fn build(&self, id: &str, status: &str, life: Option<u64>, opening: Option<&str>) {
        let mut r = record(id, status);
        r["issue"] = 12.into();
        r["started_at"] = utc_stamp(self.h.clock().now()).into();
        r["asked"] = json!({"request":{"body":{"life":life}}});
        let evt = self.made().await;
        r["admitted"] = json!({"evt":evt.created,"seen":evt.last});
        if let Some(opening) = opening {
            r["openings"]["host-a"] = json!({"id":opening,"evt":evt.created,"seen":evt.last});
        }
        self.h.doc_create(&key(id), r).await.unwrap();
        self.clock.advance(chrono::Duration::seconds(2));
    }

    /// The decision on the end by the event at `seq`.
    async fn end(&self, action: &str, seq: u64) -> Message {
        let at = (&self.memory, self.h.as_ref());
        let end = decided(at, action, ("demo", 12), seq).await;
        self.clock.advance(chrono::Duration::seconds(2));
        end
    }

    /// Store `event` at the place `seq` of EVT.
    async fn event(&self, seq: u64, kind: &str, about: Value, body: Value) {
        for _ in self.made().await.last + 1..seq {
            pass_place(&self.memory);
        }
        let event = json!({"env":{"id":format!("event-{seq}"),"kind":kind,"v":1,
            "time":"20261218T000000Z","sender":"forge","about":about},"body":body});
        let place = self.memory.inject(kind, event.to_string().into_bytes());
        assert_eq!(place.seq, seq);
    }

    /// Change the record of the build `id`.
    async fn change(&self, id: &str, change: impl FnOnce(&mut Value)) {
        let mut d = get(self.h.as_ref(), id).await.unwrap();
        change(&mut d.value);
        let update = self.h.doc_update(&d.name, d.value, d.revision);
        update.await.unwrap();
    }

    /// An artifact build of the landing that is kept under `number`.
    async fn artifact(&self, number: u64) {
        let mut r = record(THIRD, "running");
        r["purpose"] = "artifact".into();
        r["landing"] = number.into();
        self.h.doc_create(&key(THIRD), r).await.unwrap();
    }

    /// The landing at the place `seq`, kept under `number`, with these artifact builds.
    async fn land(&self, number: u64, seq: u64, builds: Value) {
        let evt = self.made().await.created;
        let part = json!({"builds":builds,"landed_seq":seq,"landed_evt":evt});
        let h = self.h.as_ref();
        let landed = self.worker.record_landing(h, "demo", number, part);
        landed.await.unwrap();
    }

    async fn handle(&self, m: &Message) {
        self.worker.handle(self.h.clone(), m).await.unwrap();
    }

    async fn look(&self) {
        self.worker.resume_landings(self.h.as_ref()).await.unwrap();
    }

    async fn restart(&self) {
        let lane = Lane::new(self.worker.lane.cfg.clone()).await.unwrap();
        let worker = Worker::new(lane);
        worker.resume_landings(self.h.as_ref()).await.unwrap();
    }

    /// Save a decision in EVT without delivering it to this build home.
    async fn tell(&self, m: &Message) -> Message {
        let at = self.memory.inject(EVENT, m.encode());
        self.h.read_at(&at).await.unwrap().unwrap()
    }

    async fn row(&self) -> Value {
        self.h.doc_get(ROW).await.unwrap().unwrap().value
    }

    async fn saved(&self, id: &str) -> Value {
        get(self.h.as_ref(), id).await.unwrap().value
    }

    /// The end took the first build's outputs, and left the second build alone.
    async fn only_first_is_gone(&self) {
        let (first, second) = (self.saved(FIRST).await, self.saved(SECOND).await);
        assert_eq!(first["gone"], true, "{first}");
        assert_eq!(second["status"], "running", "{second}");
        assert!(second["gone"].is_null(), "{second}");
    }
}

fn stands(opening: &str, removals: usize) -> (Option<String>, usize) {
    (Some(opening.into()), removals)
}

#[tokio::test(start_paused = true)]
async fn the_first_closure_names_its_evt_as_an_instant() {
    let site = Ended::new().await;
    site.build(FIRST, "pass", None, Some("first")).await;
    let mut end = site.end("closed", 50).await;
    let evt = site.made().await.created;
    end.body["trigger_evt_created"] = evt
        .to_rfc3339_opts(chrono::SecondsFormat::Nanos, true)
        .into();
    site.handle(&end).await;
    let row = site.row().await;
    assert_eq!(row["ended_evt"], json!(evt));
    assert_eq!(row["ended_seq"], 50);
    assert_eq!(row["done"], true);
    site.open("second");
    site.build(SECOND, "running", Some(52), Some("second"))
        .await;
    site.handle(&end).await;
    assert_eq!(site.row().await, row);
    assert_eq!(site.place(), stands("second", 1));
    site.only_first_is_gone().await;
}

#[tokio::test(start_paused = true)]
async fn a_stamp_cannot_replace_the_trigger_or_fall_back_to_a_previous_end() {
    for action in ["closed", "landed"] {
        for bad in ["zero", "wrong", "invalid", "nanosecond"] {
            let site = Ended::again().await;
            site.build(FIRST, "running", None, Some("first")).await;
            let mut end = site.end(action, 50).await;
            let evt = site.made().await.created;
            end.body["trigger_evt_created"] = json!(evt);
            match bad {
                "zero" => end.body["trigger"] = 0.into(),
                "wrong" if action == "closed" => end.body["trigger"] = 1.into(),
                "wrong" => end.env.about.as_mut().unwrap().head = Some("b".repeat(40)),
                "invalid" => end.body["trigger_evt_created"] = Value::Null,
                _ => {
                    end.body["trigger_evt_created"] = json!(evt + chrono::Duration::nanoseconds(1))
                }
            }
            if action == "landed" {
                site.land(12, 50, json!([])).await;
            }
            site.handle(&end).await;
            assert!(site.row().await["left"].is_string());
            assert_eq!(site.place(), stands("first", 0));
            assert_eq!(site.saved(FIRST).await["status"], "running");
        }
    }
}

/// A:50 is told in B, where the issue was closed with a PR open at the same
/// place. Even a lower ended_told in B cannot validate A's explicit stamp.
#[tokio::test(start_paused = true)]
async fn a_replayed_closure_cannot_end_the_reopening_in_another_evt() {
    for new_bucket in [false, true] {
        for late in [false, true] {
            let site = Ended::new().await;
            let mut old = site.end("closed", 50).await;
            old.body["trigger_evt_created"] = json!(site.made().await.created);
            site.memory.remake_stream("EVT");
            if new_bucket {
                site.memory.remake_stream("KV_doc_builder");
            }
            ended_once((&site.memory, site.h.as_ref()), ("demo", 12)).await;
            site.build(FIRST, "pass", None, Some("first")).await;
            let mut correction = site.end("landed", 10).await;
            correction.body["trigger_evt_created"] = json!(site.made().await.created);
            site.event(40, "evt.demo.other", Value::Null, json!({}))
                .await;
            site.open("second");
            site.build(SECOND, "running", Some(40), Some("second"))
                .await;
            site.end("closed", 50).await;
            if late {
                site.event(59, "evt.demo.other", Value::Null, json!({}))
                    .await;
            }
            let replay = site.tell(&old).await;
            assert_eq!(replay.place.seq, if late { 60 } else { 51 });
            if !late {
                site.handle(&replay).await;
                assert_eq!(site.saved(SECOND).await["status"], "running");
                site.event(60, "evt.demo.other", Value::Null, json!({}))
                    .await;
            }
            let correction = site.tell(&correction).await;
            assert_eq!(correction.place.seq, 61);
            site.handle(&correction).await;
            site.land(12, 10, json!([])).await;
            if late {
                site.handle(&replay).await;
            }
            site.restart().await;
            assert_eq!(site.row().await["ended_seq"], 10);
            assert_eq!(site.place(), stands("second", 0));
            site.only_first_is_gone().await;
        }
    }
}

#[tokio::test(start_paused = true)]
async fn a_home_that_missed_the_end_removes_only_the_recorded_opening_once() {
    for reopen in [false, true] {
        let site = Ended::new().await;
        site.build(FIRST, "pass", None, Some("first")).await;
        let mut end = site.end("closed", 50).await;
        end.body["trigger_evt_created"] = json!(site.made().await.created);
        site.tell(&end).await;
        assert!(site.h.doc_get(ROW).await.unwrap().is_none());
        if reopen {
            let script = Arc::downgrade(&site.script);
            *site.script.remove.lock().unwrap() = Some(Box::new(move || {
                let script = script.upgrade().unwrap();
                let mut tree = script.tree.lock().unwrap();
                tree.place.as_mut().unwrap().opening = Some("second".into());
            }));
        }
        site.restart().await;
        let row = site.row().await;
        assert_eq!(row["ended_seq"], 50);
        assert_eq!(row["ended_by"], end.env.id);
        assert_eq!(row["done"], true);
        if !reopen {
            assert_eq!(site.place(), (None, 1));
            site.open("second");
        }
        site.build(SECOND, "running", Some(52), Some("second"))
            .await;
        site.restart().await;
        assert_eq!(site.row().await, row);
        assert_eq!(site.place(), stands("second", usize::from(!reopen)));
        site.only_first_is_gone().await;
    }
}

#[tokio::test(start_paused = true)]
async fn discovery_scans_once_for_all_tasks_and_skips_gaps() {
    let site = Ended::new().await;
    site.build(FIRST, "pass", None, Some("first")).await;
    site.build(SECOND, "running", None, Some("other")).await;
    site.change(SECOND, |r| r["issue"] = 13.into()).await;
    let mut end = site.end("closed", 5).await;
    end.body["trigger_evt_created"] = json!(site.made().await.created);
    site.tell(&end).await;
    for seq in [2, 3] {
        site.memory.remove(&hgl_ai_kit::Place::new("EVT", seq));
    }
    let reads = Arc::new(Mutex::new(Vec::new()));
    let seen = reads.clone();
    let hub = Faulty::picked(&site.h, move |call, _, value| {
        if call == "next" {
            seen.lock().unwrap().push(value.as_u64().unwrap());
        }
        Fault::No
    });
    for _ in 0..2 {
        site.worker.resume_landings(hub.as_ref()).await.unwrap();
    }
    assert_eq!(*reads.lock().unwrap(), [0, 1, 3, 4, 5]);
    assert_eq!(site.place(), (None, 1));
    site.only_first_is_gone().await;
}

#[tokio::test(start_paused = true)]
async fn a_moved_builds_settled_opening_does_not_keep_discover_ends_scanning() {
    let site = Ended::new().await;
    site.build(FIRST, "pass", None, Some("first")).await;
    // Build moves to another host, keeping `openings["host-a"]`.
    site.change(FIRST, |r| {
        r["host"] = "host-b".into();
        r["moved"] = json!([{"from":"host-a","at":"20261218T170000Z"}]);
    })
    .await;
    let mut end = site.end("closed", 50).await;
    end.body["trigger_evt_created"] = json!(site.made().await.created);
    site.tell(&end).await;
    site.look().await;
    assert_eq!(site.row().await["done"], true);
    assert_eq!(site.place(), (None, 1));
    // `host-b` marks the moved build gone on its own side; `r["host"]` stays `"host-b"`.
    site.change(FIRST, |r| r["gone"] = true.into()).await;
    // More events arrive on EVT after cleanup settled.
    for seq in 52..=54 {
        site.event(seq, "evt.demo.other", Value::Null, json!({}))
            .await;
    }
    let reads = Arc::new(Mutex::new(Vec::new()));
    let seen = reads.clone();
    let hub = Faulty::picked(&site.h, move |call, _, value| {
        if call == "next" {
            seen.lock().unwrap().push(value.as_u64().unwrap());
        }
        Fault::No
    });
    // Neither periodic ticks nor a fresh restart scan EVT for the settled opening.
    site.worker.discover_ends(hub.as_ref()).await.unwrap();
    let restarted = Worker::new(Lane::new(site.worker.lane.cfg.clone()).await.unwrap());
    restarted.resume_landings(hub.as_ref()).await.unwrap();
    assert!(
        reads.lock().unwrap().is_empty(),
        "{:?}",
        reads.lock().unwrap()
    );

    // A later reopening on `host-a` is still discovered from its own opening (not from 0).
    site.open("second");
    site.build(SECOND, "pass", Some(54), Some("second")).await;
    let mut second_end = site.end("closed", 60).await;
    second_end.body["trigger_evt_created"] = json!(site.made().await.created);
    site.tell(&second_end).await;
    restarted.resume_landings(hub.as_ref()).await.unwrap();
    assert_eq!(site.row().await["ended_seq"], 60);
    assert_eq!(site.place(), (None, 2));
    assert!(
        reads.lock().unwrap().iter().all(|&seq| seq >= 54),
        "{:?}",
        reads.lock().unwrap()
    );
}

#[tokio::test(start_paused = true)]
async fn a_late_opening_rewinds_the_shared_scan_on_the_same_worker() {
    let site = Ended::new().await;
    site.build(SECOND, "running", None, Some("other")).await;
    site.change(SECOND, |r| r["issue"] = 13.into()).await;
    site.event(40, "evt.demo.other", Value::Null, json!({}))
        .await;
    site.build(FIRST, "pass", None, None).await;
    let evt = site.made().await;
    let mut end = site.end("closed", 50).await;
    end.body["trigger_evt_created"] = json!(evt.created);
    assert_eq!(site.tell(&end).await.place.seq, 51);
    site.look().await;
    assert!(site.h.doc_get(ROW).await.unwrap().is_none());

    // The opening was sampled at 40 but first written after the look through 51.
    site.change(FIRST, |r| {
        r["openings"]["host-a"] = json!({"id":"first","evt":evt.created,"seen":evt.last});
    })
    .await;
    site.look().await;
    assert_eq!(site.place(), (None, 1));
    site.only_first_is_gone().await;
}

#[tokio::test(start_paused = true)]
async fn a_quiet_owner_finds_an_end_missed_after_startup() {
    let site = Ended::new().await;
    site.script.tree.lock().unwrap().list = Some(json!([]));
    site.build(FIRST, "pass", None, Some("first")).await;
    site.change(FIRST, |r| r["published"] = true.into()).await;
    let owner = site.worker.start(site.h.clone()).await.unwrap();
    site.worker.slots.first_look().await;
    let mut rows = site.h.doc_watch(ROW).await.unwrap();
    let mut end = site.end("closed", 50).await;
    end.body["trigger_evt_created"] = json!(site.made().await.created);
    site.tell(&end).await;
    let interval = site.worker.lane.cfg.waits.get().kept_retry;
    site.clock
        .advance(chrono::Duration::from_std(interval).unwrap());
    while rows.next().await.unwrap().unwrap().value["done"] != true {}
    owner.abort();
    assert_eq!(site.place(), (None, 1));
    assert_eq!(site.saved(FIRST).await["gone"], true);
}

#[tokio::test(start_paused = true)]
async fn a_missed_landing_needs_no_local_half_only_when_it_proves_no_artifacts() {
    for (body, empty) in [
        (json!({"units":[]}), true),
        (json!({"units":[{"unit":"demo","platforms":[]}]}), true),
        (
            json!({"units":[{"unit":"demo","platforms":["linux-arm64"]}]}),
            false,
        ),
        (json!({"units":[{"unit":"demo"}]}), false),
        (json!({}), false),
    ] {
        let site = Ended::new().await;
        site.build(FIRST, "pass", None, Some("first")).await;
        let about = json!({"repo":"demo","issue":12,"pr":40,"head":"a".repeat(40)});
        site.event(20, "evt.lander.landed", about, body).await;
        let mut end = site.end("landed", 20).await;
        end.body["trigger_evt_created"] = json!(site.made().await.created);
        site.tell(&end).await;
        for _ in 0..2 {
            site.restart().await;
            let row = site.row().await;
            assert_eq!(row["ended_seq"], 20);
            if empty {
                assert_eq!(row["builds"], json!([]));
                assert_eq!(row["done"], true);
                assert_eq!(site.place(), (None, 1));
            } else {
                assert!(row["builds"].is_null() && row["done"].is_null());
                assert_eq!(site.place(), stands("first", 0));
            }
        }
    }
}

#[tokio::test(start_paused = true)]
async fn discovery_continues_past_a_batch_and_waits_for_the_landing() {
    let site = Ended::new().await;
    site.build(FIRST, "pass", None, Some("first")).await;
    let mut end = site.end("landed", 512).await;
    end.body["trigger_evt_created"] = json!(site.made().await.created);
    site.tell(&end).await;
    site.look().await;
    assert!(site.h.doc_get(ROW).await.unwrap().is_none());
    site.look().await;
    assert_eq!(site.row().await["ended_seq"], 512);
    assert_eq!(site.place(), stands("first", 0));
    site.artifact(12).await;
    site.land(12, 512, json!([THIRD])).await;
    site.restart().await;
    assert_eq!(site.place(), stands("first", 0));
    site.change(THIRD, |r| r["status"] = "pass".into()).await;
    site.restart().await;
    assert_eq!(site.place(), (None, 1));
    assert_eq!(site.row().await["done"], true);
}

#[tokio::test(start_paused = true)]
async fn a_forge_closure_alone_or_a_decision_without_a_trigger_proves_nothing() {
    let site = Ended::new().await;
    site.build(FIRST, "running", None, Some("first")).await;
    let mut end = site.end("closed", 50).await;
    site.restart().await;
    end.body["trigger"] = 0.into();
    end.body["trigger_evt_created"] = json!(site.made().await.created);
    site.tell(&end).await;
    site.restart().await;
    assert_eq!(site.place(), stands("first", 0));
    assert_eq!(site.saved(FIRST).await["status"], "running");
    assert!(site.h.doc_get(ROW).await.unwrap().is_none());
}

/// Case 1: the row is written and the answer lost, so the event comes again. Case 2: the row
/// is not written, and a look at all rows comes between.
#[tokio::test(start_paused = true)]
async fn an_end_that_comes_again_leaves_the_checkout_that_was_opened_since() {
    for (fault, looks) in [
        (Fault::Lost, false),
        (Fault::Lost, true),
        (Fault::Away, true),
    ] {
        // Opened again by a later life, or by hand in the same one.
        for life in [Some(52), None] {
            let site = Ended::again().await;
            site.build(FIRST, "pass", None, Some("first")).await;
            let end = site.end("closed", 50).await;
            let away = Faulty::at(&site.h, "put", ROW, fault, 1);
            site.worker.handle(away, &end).await.unwrap_err();
            assert_eq!(site.place(), stands("first", 0));

            site.open("second");
            site.build(SECOND, "running", life, Some("second")).await;
            if looks {
                site.look().await;
            }
            site.handle(&end).await;
            assert_eq!(site.place(), stands("second", 0));
            assert_eq!(site.row().await["done"], true);
            site.only_first_is_gone().await;
        }
    }
}

/// Case 3: the place is removed, by this builder or by another service before it, and the
/// row does not say so. By then the place was opened again.
#[tokio::test(start_paused = true)]
async fn an_unsaved_outcome_removes_no_second_checkout() {
    for (gone, life) in [
        (false, Some(52)),
        (false, None),
        (true, Some(52)),
        (true, None),
    ] {
        let site = Ended::again().await;
        site.build(FIRST, "pass", None, Some("first")).await;
        if gone {
            let mut tree = site.script.tree.lock().unwrap();
            tree.place.as_mut().unwrap().opening = None;
        }
        let end = site.end("closed", 50).await;
        let away = Faulty::picked(&site.h, |call, name, value| {
            match (call, name) == ("put", ROW) && value["done"] == true {
                true => Fault::Away,
                false => Fault::No,
            }
        });
        site.worker.handle(away, &end).await.unwrap();
        let removals = usize::from(!gone);
        assert_eq!(site.place(), (None, removals));
        assert!(site.row().await["done"].is_null());

        site.open("second");
        site.build(SECOND, "running", life, Some("second")).await;
        site.look().await;
        site.handle(&end).await;
        assert_eq!(site.place(), stands("second", removals));
        assert_eq!(site.row().await["done"], true);
        site.only_first_is_gone().await;
    }
}

/// The coordinator tells of a landing only once the forge has said which head merged. The
/// issue can be open again by then.
#[tokio::test(start_paused = true)]
async fn a_decision_after_the_next_opening_ends_only_what_was_before_the_landing() {
    for life in [Some(22), None] {
        let site = Ended::new().await;
        site.build(FIRST, "pass", None, Some("first")).await;
        let mut end = site.end("landed", 20).await;
        site.open("second");
        pass_place(&site.memory);
        pass_place(&site.memory);
        site.build(SECOND, "running", life, Some("second")).await;
        end.place = hgl_ai_kit::Place::new("EVT", 24);
        let part = json!({"builds":[],"landed_seq":20,"landed_evt":site.made().await.created});
        let landed = site
            .worker
            .record_landing(site.h.as_ref(), "demo", 12, part);
        landed.await.unwrap();
        site.handle(&end).await;
        assert_eq!(site.place(), stands("second", 0));
        assert_eq!(site.row().await["ended_seq"], 20);
        site.only_first_is_gone().await;
        let mut second = site.saved(SECOND).await;
        let over = site.worker.task_over(site.h.as_ref(), &second).await;
        assert!(!over.unwrap());
        second["asked"]["request"]["body"]["life"] = 19.into();
        assert!(
            site.worker
                .task_over(site.h.as_ref(), &second)
                .await
                .unwrap()
        );
    }
}

/// Nothing but tree can compare the opening with the one that stands at the removal.
#[tokio::test(start_paused = true)]
async fn a_checkout_that_is_opened_during_the_cleanup_stays() {
    let site = Ended::again().await;
    site.build(FIRST, "pass", None, Some("first")).await;
    let end = site.end("closed", 50).await;
    let script = Arc::downgrade(&site.script);
    *site.script.remove.lock().unwrap() = Some(Box::new(move || {
        let script = script.upgrade().unwrap();
        let mut tree = script.tree.lock().unwrap();
        tree.place.as_mut().unwrap().opening = Some("second".into());
    }));
    site.handle(&end).await;
    assert_eq!(site.place(), stands("second", 0));
    assert_eq!(site.row().await["done"], true);
}

/// The places of an EVT that was made again start anew, so an opening at 20 is later than an
/// end at 60, and an opening of life 100 is earlier than an end at 40.
#[tokio::test(start_paused = true)]
async fn an_end_and_an_opening_of_two_evts_are_not_compared_by_place() {
    let site = Ended::again().await;
    site.build(FIRST, "pass", None, Some("first")).await;
    let end = site.end("closed", 60).await;
    site.handle(&end).await;
    assert_eq!(site.place(), (None, 1));
    site.memory.remake_stream("EVT");
    site.open("second");
    site.build(SECOND, "running", Some(20), Some("second"))
        .await;
    let over = async |id| {
        let r = site.saved(id).await;
        site.worker.task_over(site.h.as_ref(), &r).await.unwrap()
    };
    assert!(over(FIRST).await);
    assert!(!over(SECOND).await);
    site.look().await;
    site.handle(&end).await;
    assert_eq!(site.place(), stands("second", 1));
    site.only_first_is_gone().await;

    let site = Ended::new().await;
    site.build(FIRST, "pass", Some(100), Some("first")).await;
    site.memory.remake_stream("EVT");
    let end = site.end("landed", 40).await;
    site.handle(&end).await;
    site.land(12, 40, json!([])).await;
    assert_eq!(site.place(), (None, 1));
    assert_eq!(site.row().await["done"], true);
}

#[tokio::test(start_paused = true)]
async fn an_owed_removal_is_dropped_once_evt_is_another_one() {
    let site = Ended::again().await;
    site.build(FIRST, "pass", None, Some("first")).await;
    let end = site.end("closed", 60).await;
    let away = Faulty::at(&site.h, "put", ROW, Fault::Lost, 1);
    site.worker.handle(away, &end).await.unwrap_err();
    site.memory.remake_stream("EVT");
    for _ in 0..2 {
        site.look().await;
        let row = site.row().await;
        assert!(row["left"].is_string() && row["done"].is_null(), "{row}");
        assert_eq!(site.place(), stands("first", 0));
    }
    // An end in today's EVT is another matter, also at a lower place.
    let end = site.end("landed", 40).await;
    site.handle(&end).await;
    site.land(12, 40, json!([])).await;
    assert_eq!(site.place(), (None, 1));
    let row = site.row().await;
    assert!(row["left"].is_null() && row["done"] == true, "{row}");
}

/// The decision and the landing of the second life come in either order, after the cleanup of
/// the first, and also at a lower place of an EVT that was made again.
#[tokio::test(start_paused = true)]
async fn a_second_end_waits_for_the_artifacts_of_its_own_landing() {
    for remade in [false, true] {
        for landing_first in [false, true] {
            let site = Ended::again().await;
            let h = site.h.as_ref();
            site.build(FIRST, "pass", None, Some("first")).await;
            let first = site.end("closed", 50).await;
            site.handle(&first).await;
            assert_eq!(site.place(), (None, 1));
            if remade {
                site.memory.remake_stream("EVT");
            }
            site.open("second");
            site.build(SECOND, "pass", Some(9), Some("second")).await;
            let at = if remade { 30 } else { 80 };
            let second = site.end("landed", at).await;
            let mut artifact = record(THIRD, "running");
            artifact["purpose"] = "artifact".into();
            artifact["landing"] = 12.into();
            let made = h.doc_create(&key(THIRD), artifact.clone()).await.unwrap();
            let evt = site.made().await.created;
            let part = json!({"builds":[THIRD],"landed_seq":at,"landed_evt":evt});
            let land = async || {
                let part = part.clone();
                let landed = site.worker.record_landing(h, "demo", 12, part);
                landed.await.unwrap();
            };
            if landing_first {
                land().await;
                site.handle(&second).await;
            } else {
                site.handle(&second).await;
                land().await;
            }
            site.look().await;
            assert_eq!(site.place(), stands("second", 1), "{remade}");
            assert_eq!(site.row().await["builds"], json!([THIRD]));

            artifact["status"] = "pass".into();
            h.doc_update(&key(THIRD), artifact, made).await.unwrap();
            site.look().await;
            assert_eq!(site.place(), (None, 2), "{remade} {landing_first}");
            // Neither half of an end that is carried out says anything new.
            let row = site.row().await;
            assert_eq!(row["done"], true);
            site.open("third");
            land().await;
            site.handle(&second).await;
            assert_eq!(site.row().await, row);
            assert_eq!(site.place(), stands("third", 2));
        }
    }
}

fn salvage_request(site: &Ended) -> (Message, Override) {
    site.script.tree.lock().unwrap().list = Some(json!([{"key":TASK,"life":7}]));
    let body = json!({"way":"tree-remove","item":{"host":"host-a","id":TASK},"reason":"save"});
    (message(&body), serde_json::from_value(body).unwrap())
}

#[tokio::test(start_paused = true)]
async fn an_unlisted_place_that_appears_while_saving_the_plan_is_left_alone() {
    let site = Ended::new().await;
    let (ask, ov) = salvage_request(&site);
    site.script.tree.lock().unwrap().list = Some(json!([]));
    let write = site.memory.gate("create:doc.builder.salvage.ask");
    let change = async {
        write.reached().await;
        assert!(site.worker.lane.is_fenced(TASK));
        site.open("second");
        site.script.tree.lock().unwrap().list = Some(json!([{"key":TASK,"life":0}]));
        write.open();
    };
    let removal = site.worker.way(site.h.clone(), &ask, &ov);
    let (result, ()) = tokio::join!(removal, change);
    assert!(result.is_err());
    assert_eq!(site.place(), stands("second", 0));
    assert!(!site.worker.lane.is_fenced(TASK));
}

#[tokio::test(start_paused = true)]
async fn a_plan_without_an_answer_cannot_remove_a_manual_reopening() {
    for (listed, acted) in [(true, false), (false, false), (true, true)] {
        let site = Ended::new().await;
        let (ask, ov) = salvage_request(&site);
        if !listed {
            site.script.tree.lock().unwrap().list = Some(json!([]));
        }
        // Either the plan's acknowledgement or the answer itself is lost.
        let (call, fault) = if acted {
            ("put", Fault::Away)
        } else {
            ("create", Fault::Lost)
        };
        let lost = Faulty::at(&site.h, call, "doc.builder.salvage.ask", fault, 1);
        let error = site.worker.way(lost, &ask, &ov).await.unwrap_err();
        assert!(error.to_string().contains("no recorded answer from tree"));
        if !acted {
            assert_eq!(site.place(), stands("first", 0));
            let mut other = ask.clone();
            other.env.id = "other".into();
            site.worker.way(site.h.clone(), &other, &ov).await.unwrap();
        }
        site.open("second");
        {
            let mut tree = site.script.tree.lock().unwrap();
            tree.list = Some(json!([{"key":TASK,"life":7}]));
            tree.place.as_mut().unwrap().unpushed = true;
        }
        let next = Worker::new(Lane::new(site.worker.lane.cfg.clone()).await.unwrap());
        *site.script.remove.lock().unwrap() = Some(Box::new(|| panic!("asked tree again")));
        let replay = next.way(site.h.clone(), &ask, &ov).await;
        let error = replay.unwrap_err().to_string();
        let args = ["--salvage".into(), ask.env.id.clone()];
        let status = crate::cli::client(site.h.as_ref(), "status", &args, None)
            .await
            .unwrap();
        assert_eq!(status.value["request"], ask.env.id);
        assert_eq!(status.value["task"], TASK);
        for text in [error.as_str(), status.text.as_str()] {
            assert!(text.contains("no recorded answer from tree"), "{text}");
            assert!(text.contains("ask") && text.contains(TASK), "{text}");
        }
        assert!(
            error.contains("request ask")
                && error.contains("tree remove")
                && error.contains("by hand")
        );
        assert!(site.script.remove.lock().unwrap().is_some());
        let tree = site.script.tree.lock().unwrap();
        assert_eq!(tree.removed.len(), 1);
        let place = tree.place.as_ref().unwrap();
        assert_eq!(place.opening.as_deref(), Some("second"));
        assert!(place.unpushed);
    }
}

/// Stop before the kit redelivers. Even losing the first build update
/// leaves the journalled answer and the original set of builds to finish.
#[tokio::test(start_paused = true)]
async fn an_override_replayed_by_a_successor_keeps_the_reopened_place() {
    #[derive(Clone, Copy, PartialEq)]
    enum Stop {
        Graceful,
        BeforeMark,
        Unlisted,
        UnprovenEnd,
        PendingPrune,
    }
    use Stop::*;
    for stop in [Graceful, BeforeMark, Unlisted, UnprovenEnd, PendingPrune] {
        let lost = stop != Graceful;
        let listed = stop != Unlisted;
        let site = Ended::new().await;
        let (ask, ov) = salvage_request(&site);
        site.build(FIRST, "pass", None, Some("first")).await;
        if stop == UnprovenEnd {
            let row = json!({"repo":"demo","issue":12,"left":"unproven","left_by":"decision"});
            site.h.doc_create(ROW, row).await.unwrap();
        }
        if !listed {
            // A retired place can still have work for tree to save.
            site.script.tree.lock().unwrap().list = Some(json!([]));
        }
        let before_mark = lost && listed;
        let write = if before_mark {
            site.memory.gate(&format!("put:{}", key(FIRST)))
        } else {
            site.memory.gate("create:doc.builder.tree-result.ask")
        };
        let start = site.worker.tree_override(site.h.clone(), &ask, &ov);
        assert!(start.await.is_none());
        write.reached().await;
        site.worker.quiesce();
        if lost {
            site.worker.end_running();
        } else {
            write.open();
        }
        site.worker.finish_tree_overrides().await;
        assert_eq!(site.saved(FIRST).await["gone"] == true, !before_mark);
        if stop == UnprovenEnd {
            let row = site.row().await;
            assert_eq!(row["done"], true);
            assert_eq!(row["salvaged_by"], ask.env.id);
            assert!(row["left_by"].is_null());
        }
        if stop == PendingPrune {
            site.change(FIRST, |row| {
                row["gone"] = true.into();
                row["prune_pending"] = true.into();
            })
            .await;
        }
        let original = get(site.h.as_ref(), FIRST).await.unwrap();
        site.open("second");
        {
            let mut tree = site.script.tree.lock().unwrap();
            tree.place.as_mut().unwrap().unpushed = true;
            tree.list = Some(json!([{"key":TASK,"life":8}]));
        }
        site.build(SECOND, "pass", None, Some("second")).await;
        let next = Worker::new(Lane::new(site.worker.lane.cfg.clone()).await.unwrap());
        *site.script.remove.lock().unwrap() = Some(Box::new(|| panic!("asked tree again")));
        let replay = || next.tree_override(site.h.clone(), &ask, &ov);
        if lost {
            assert!(replay().await.is_none());
            next.finish_tree_overrides().await;
        }
        // A failed kit record can ask for the outcome yet again.
        for _ in 0..2 {
            let Some(WayOutcome::Done(change)) = replay().await else {
                panic!("missing durable removal outcome");
            };
            assert_eq!(change.after.unwrap(), json!({"key":TASK,"marked":true}));
        }
        assert_eq!(site.saved(FIRST).await["gone"], true);
        if stop == PendingPrune {
            let after = get(site.h.as_ref(), FIRST).await.unwrap();
            assert_eq!(after.revision, original.revision);
            assert_eq!(after.value["prune_pending"], true);
        }
        assert!(site.saved(SECOND).await["gone"].is_null());
        let tree = site.script.tree.lock().unwrap();
        let life = if listed { " --life 7" } else { "" };
        assert_eq!(tree.removed, [format!("{TASK} --salvage --id ask{life}")]);
        let place = tree.place.as_ref().unwrap();
        assert_eq!(place.opening.as_deref(), Some("second"));
        assert!(place.unpushed);
    }
}

#[tokio::test(start_paused = true)]
async fn a_salvage_retries_the_same_end_but_never_marks_a_later_end() {
    for later_end in [false, true] {
        let site = Ended::new().await;
        let h = site.h.as_ref();
        let (ask, ov) = salvage_request(&site);
        let mut row = ended_with(h, 50, json!([])).await;
        row["repo"] = "demo".into();
        row["issue"] = 12.into();
        row["waiting_for_salvage"] = true.into();
        h.doc_create(ROW, row).await.unwrap();
        let write = site.memory.gate(&format!("put:{ROW}"));
        let update = async {
            write.reached().await;
            let part = if later_end {
                ended_with(h, 60, json!([])).await
            } else {
                json!({"landed_seq":60,"landed_evt":site.made().await.created,"builds":[]})
            };
            site.worker
                .queue_landing(h, "demo", 12, part)
                .await
                .unwrap();
            write.open();
        };
        let removal = site.worker.way(site.h.clone(), &ask, &ov);
        let (result, ()) = tokio::join!(removal, update);
        result.unwrap();
        let row = site.row().await;
        if later_end {
            assert_eq!(row["ended_seq"], 60);
            assert!(row["salvaged"].is_null() && row["done"].is_null());
        } else {
            assert_eq!(row["landings"][0]["seq"], 60);
            assert_eq!(row["salvaged"], true);
            assert_eq!(row["done"], true);
        }
        assert_eq!(site.script.tree.lock().unwrap().removed.len(), 1);
    }
}

/// The operator's override took the place, and the outputs were not all cleared. The retry
/// comes in the next life.
#[tokio::test(start_paused = true)]
async fn a_salvage_that_is_finished_late_clears_no_later_build() {
    let site = Ended::again().await;
    site.build(FIRST, "pass", None, Some("first")).await;
    let tree = |unpushed: bool| {
        let mut tree = site.script.tree.lock().unwrap();
        tree.place.as_mut().unwrap().unpushed = unpushed;
    };
    tree(true);
    let end = site.end("closed", 50).await;
    site.handle(&end).await;
    assert_eq!(site.place(), stands("first", 0));
    assert_eq!(site.row().await["waiting_for_salvage"], true);
    assert!(site.saved(FIRST).await["gone"].is_null());

    let away = Faulty::at(&site.h, "put", &key(FIRST), Fault::Away, 1);
    let target = site
        .worker
        .salvage_target(site.h.as_ref(), "demo", 12)
        .await
        .unwrap();
    let salvaged = site
        .worker
        .finish_salvage(away.as_ref(), "demo", 12, &target, "salvage");
    salvaged.await.unwrap_err();
    assert!(site.row().await["done"].is_null());
    tree(false);
    site.open("second");
    site.build(SECOND, "running", Some(52), Some("second"))
        .await;
    site.look().await;
    assert_eq!(site.row().await["done"], true);
    assert_eq!(site.place(), stands("second", 0));
    site.only_first_is_gone().await;
}

/// Without a proof the place and the builds stay, and the row says that they do.
#[tokio::test(start_paused = true)]
async fn an_end_that_nothing_proves_is_left_to_the_operator() {
    // The operator's word names no event. Others name one of another task, or one that comes
    // after them, as after EVT was made again.
    for trigger in [0, 49, 90] {
        let site = Ended::again().await;
        site.build(FIRST, "running", None, Some("first")).await;
        let mut end = site.end("closed", 50).await;
        end.body["trigger"] = trigger.into();
        for _ in 0..2 {
            site.handle(&end).await;
            site.look().await;
        }
        assert_eq!(site.place(), stands("first", 0));
        assert_eq!(site.saved(FIRST).await["status"], "running");
        let row = site.row().await;
        assert!(row["left"].is_string() && row["done"].is_null(), "{row}");
        // It hides no end that is proven.
        end.body["trigger"] = 50.into();
        end.env.id = "proven".into();
        let mut first = get(site.h.as_ref(), FIRST).await.unwrap();
        first.value["status"] = "pass".into();
        let update = site.h.doc_update(&first.name, first.value, first.revision);
        update.await.unwrap();
        site.handle(&end).await;
        assert_eq!(site.place(), (None, 1));
        assert_eq!(site.row().await["done"], true);
    }
}

/// A build from before tree told openings has none on record, and one that was given the
/// place after the event of the end proves nothing.
#[tokio::test(start_paused = true)]
async fn a_place_without_a_proven_opening_is_left_until_the_operator_has_it_removed() {
    for late in [false, true] {
        let site = Ended::again().await;
        site.build(FIRST, "pass", None, None).await;
        let end = site.end("closed", 50).await;
        if late {
            let mut first = get(site.h.as_ref(), FIRST).await.unwrap();
            let evt = site.made().await;
            first.value["openings"]["host-a"] =
                json!({"id":"first","evt":evt.created,"seen":evt.last});
            let update = site.h.doc_update(&first.name, first.value, first.revision);
            update.await.unwrap();
        }
        site.handle(&end).await;
        assert_eq!(site.place(), stands("first", 0));
        let row = site.row().await;
        assert!(row["left"].is_string() && row["done"].is_null(), "{row}");
        assert!(site.saved(FIRST).await["gone"].is_null());

        let h = site.h.as_ref();
        let target = site.worker.salvage_target(h, "demo", 12).await.unwrap();
        assert!(
            site.worker
                .finish_salvage(h, "demo", 12, &target, "salvage")
                .await
                .unwrap()
        );
        let row = site.row().await;
        assert!(row["left"].is_null() && row["done"] == true, "{row}");
        assert_eq!(site.saved(FIRST).await["gone"], true);
    }
}

/// Its record goes with it, and the place stays behind.
#[tokio::test(start_paused = true)]
async fn the_place_of_a_build_that_moved_to_another_host_goes_too() {
    let site = Ended::again().await;
    site.build(FIRST, "pass", None, Some("first")).await;
    let mut first = get(site.h.as_ref(), FIRST).await.unwrap();
    first.value["host"] = "host-b".into();
    let update = site.h.doc_update(&first.name, first.value, first.revision);
    update.await.unwrap();
    let end = site.end("closed", 50).await;
    site.handle(&end).await;
    assert_eq!(site.place(), (None, 1));
    assert!(site.saved(FIRST).await["gone"].is_null());
}

/// EVT is made again after the first look at it, and a task of the same life number has taken
/// the place, so tree would find the old opening (hgl-ai#6658).
#[tokio::test(start_paused = true)]
async fn each_removal_looks_at_evt_again_and_keeps_new_builds_off_the_place() {
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering::SeqCst};
    for remade in [false, true] {
        let site = Ended::again().await;
        site.build(FIRST, "pass", None, Some("first")).await;
        let end = site.end("closed", 50).await;
        let fenced = Arc::new(AtomicBool::new(false));
        let (lane, seen) = (site.worker.lane.clone(), fenced.clone());
        *site.script.remove.lock().unwrap() = Some(Box::new(move || {
            seen.store(lane.is_fenced("host-a=demo=12=gate"), SeqCst);
        }));
        let (memory, looks) = (site.memory.clone(), AtomicUsize::new(0));
        let h = Faulty::picked(&site.h, move |call, name, _| {
            // The decision's, the cleanup's, and the one just before tree is asked.
            if (call, name) == ("stream", EVENT) && looks.fetch_add(1, SeqCst) == 2 && remade {
                memory.remake_stream("EVT");
            }
            Fault::No
        });
        site.worker.handle(h, &end).await.unwrap();
        assert!(!site.worker.lane.is_fenced(TASK));
        assert_eq!(fenced.load(SeqCst), !remade);
        let row = site.row().await;
        if remade {
            assert_eq!(site.place(), stands("first", 0));
            assert!(row["left"].is_string() && row["done"].is_null(), "{row}");
            assert!(site.saved(FIRST).await["gone"].is_null());
        } else {
            assert_eq!(site.place(), (None, 1));
            assert_eq!(row["done"], true);
        }
    }
}

/// A decision that was cut short can come in the next EVT, where another event has the place.
#[tokio::test(start_paused = true)]
async fn an_event_that_only_has_the_place_of_the_end_ends_nothing() {
    let pull = |head: &str| json!({"repo":"demo","pr":40,"head":head.repeat(40)});
    for (kind, action, about, body) in [
        // An open PR.
        (
            "evt.forge.pr",
            "closed",
            pull("a"),
            json!({"kind":"pull-request-read"}),
        ),
        (
            "evt.lander.landed",
            "landed",
            pull("b"),
            json!({"units":[]}),
        ),
    ] {
        let site = Ended::again().await;
        site.build(FIRST, "running", None, Some("first")).await;
        site.change(FIRST, |r| {
            r["asked"]["request"]["env"]["about"]["pr"] = 40.into()
        })
        .await;
        site.event(50, kind, about, body).await;
        let mut end = site.end(action, 50).await;
        if action == "landed" {
            end.env.about.as_mut().unwrap().head = Some("a".repeat(40));
        }
        site.handle(&end).await;
        assert_eq!(site.place(), stands("first", 0));
        assert_eq!(site.saved(FIRST).await["status"], "running");
        assert!(site.row().await["left"].is_string());
    }
}

/// The decision on a closure in the EVT before was cut short. The issue is closed again at the
/// very place in this one, with its PR still open. The builder's bucket can be made again too,
/// so its age proves nothing. Builds name no life after a reopening by hand.
#[tokio::test(start_paused = true)]
async fn a_closure_counts_only_after_another_end_in_the_same_evt() {
    let cases: [&[&str]; 4] = [
        &[],
        &["EVT"],
        &["KV_doc_builder"],
        &["EVT", "KV_doc_builder"],
    ];
    for life in [None, Some(20)] {
        for remade in cases {
            for before in [false, true] {
                let site = Ended::new().await;
                for stream in remade {
                    // Else the new EVT is dated after the events that it takes now.
                    site.clock.advance(chrono::Duration::seconds(2));
                    site.memory.remake_stream(stream);
                }
                if before {
                    let landed = site.end("landed", 10).await;
                    site.handle(&landed).await;
                    site.land(12, 10, json!([])).await;
                    assert_eq!(site.row().await["done"], true);
                }
                site.event(40, "evt.demo.other", Value::Null, json!({}))
                    .await;
                site.build(FIRST, "pass", life, Some("first")).await;
                let end = site.end("closed", 50).await;
                for _ in 0..2 {
                    site.handle(&end).await;
                    site.look().await;
                }
                let row = site.row().await;
                if before {
                    assert_eq!(site.place(), (None, 1), "{life:?} {remade:?}");
                    assert!(row["left"].is_null() && row["done"] == true, "{row}");
                } else {
                    assert_eq!(site.place(), stands("first", 0), "{life:?} {remade:?}");
                    assert!(row["left"].is_string() && row["done"].is_null(), "{row}");
                    assert!(site.saved(FIRST).await["gone"].is_null());
                }
            }
        }
    }
}

/// A closure was saved in the EVT before and is told in this one, where another closure has its
/// place. The landing that corrects it is told after it. The builder can get the two in either
/// order, as a delivery that was set aside comes later.
#[tokio::test(start_paused = true)]
async fn a_closure_that_was_told_before_the_end_on_record_ends_nothing() {
    let cases: [&[&str]; 2] = [&["EVT"], &["EVT", "KV_doc_builder"]];
    for remade in cases {
        for (life, late) in [
            (None, false),
            (None, true),
            (Some(20), false),
            (Some(20), true),
        ] {
            let site = Ended::new().await;
            for stream in remade {
                site.clock.advance(chrono::Duration::seconds(2));
                site.memory.remake_stream(stream);
            }
            site.build(FIRST, "pass", None, Some("first")).await;
            let mut landed = site.end("landed", 10).await;
            site.open("second");
            site.event(40, "evt.demo.other", Value::Null, json!({}))
                .await;
            site.build(SECOND, "running", life, Some("second")).await;
            let mut closed = site.end("closed", 50).await;
            closed.place = hgl_ai_kit::Place::new("EVT", 60);
            landed.place = hgl_ai_kit::Place::new("EVT", 61);
            if !late {
                site.handle(&closed).await;
                assert!(site.row().await["left"].is_string());
            }
            site.handle(&landed).await;
            site.land(12, 10, json!([])).await;
            assert_eq!(site.row().await["done"], true);
            if late {
                for _ in 0..2 {
                    site.handle(&closed).await;
                    site.look().await;
                }
                assert!(site.row().await["left"].is_string());
            }
            assert_eq!(site.place(), stands("second", 0), "{life:?} {remade:?}");
            site.only_first_is_gone().await;
        }
    }
}

/// The coordinator had not saved that it told of the end, and tells of it again under the same
/// ID in the next EVT.
#[tokio::test(start_paused = true)]
async fn a_closure_that_is_told_again_in_the_next_evt_ends_nothing_there() {
    for life in [None, Some(20)] {
        let site = Ended::again().await;
        site.build(FIRST, "pass", None, Some("first")).await;
        let end = site.end("closed", 50).await;
        site.handle(&end).await;
        assert_eq!(site.place(), (None, 1));
        site.memory.remake_stream("EVT");
        site.clock.advance(chrono::Duration::seconds(2));
        site.open("second");
        site.build(SECOND, "running", life, Some("second")).await;
        let again = site.end("closed", 50).await;
        assert_eq!(again.env.id, end.env.id);
        site.handle(&again).await;
        site.look().await;
        assert_eq!(site.place(), stands("second", 1), "{life:?}");
        site.only_first_is_gone().await;
    }
}

/// The builder's clock can be slow or fast, and has whole seconds.
#[tokio::test(start_paused = true)]
async fn the_order_of_evt_tells_which_builds_an_end_covers() {
    for (first, second) in [
        ("20991231T000000Z", "20000101T000000Z"),
        ("20261218T000000Z", "20261218T000000Z"),
    ] {
        let site = Ended::again().await;
        site.build(FIRST, "pass", None, Some("first")).await;
        site.change(FIRST, |r| r["started_at"] = first.into()).await;
        let end = site.end("closed", 50).await;
        site.open("second");
        site.build(SECOND, "running", Some(50), Some("second"))
            .await;
        site.change(SECOND, |r| r["started_at"] = second.into())
            .await;
        site.handle(&end).await;
        assert_eq!(site.place(), stands("second", 0));
        site.only_first_is_gone().await;
    }
    // Each ask is dated so.
    let site = Ended::new().await;
    pass_place(&site.memory);
    let (h, evt) = (site.h.as_ref(), site.made().await);
    let asked = json!({"request":{"body":{"repo":"demo","unit":"demo","purpose":"ready"}}});
    let mut r = site.worker.initial(h, FIRST, asked);
    site.worker.stamp(h, &mut r).await.unwrap();
    assert_eq!(r["admitted"], json!({"evt":evt.created,"seen":evt.last}));
}

/// Its builder kept no place in EVT. The hub dates its last write.
#[tokio::test(start_paused = true)]
async fn a_build_of_an_earlier_builder_is_ended_only_if_its_record_is_older_than_the_end() {
    for touched in [false, true] {
        let site = Ended::again().await;
        site.build(FIRST, "pass", None, Some("first")).await;
        let undate = |r: &mut Value| {
            r.as_object_mut().unwrap().remove("admitted");
        };
        site.change(FIRST, undate).await;
        site.clock.advance(chrono::Duration::seconds(2));
        let end = site.end("closed", 50).await;
        if touched {
            site.change(FIRST, |r| r["published"] = true.into()).await;
        }
        site.handle(&end).await;
        assert_eq!(site.place(), (None, 1));
        assert_eq!(site.saved(FIRST).await["gone"] == true, !touched);
    }
}

/// The coordinator finds the task of a landing that names only its PR.
#[tokio::test(start_paused = true)]
async fn a_landing_that_names_only_its_pr_is_joined_to_the_end_of_its_task() {
    for per_host in [false, true] {
        for (landing_first, built) in [(false, false), (false, true), (true, false), (true, true)] {
            let mut site = Ended::new().await;
            let mut name = ROW;
            if per_host {
                site.memory.unit("builder", "builder", true);
                site.h = Arc::new(site.memory.connect("builder.host-a"));
                name = "doc.builder.retire.host-a.demo.12";
            }
            site.build(FIRST, "pass", None, Some("first")).await;
            let about = json!({"repo":"demo","pr":40,"head":"a".repeat(40)});
            site.event(20, "evt.lander.landed", about, json!({"units":[]}))
                .await;
            let end = site.end("landed", 20).await;
            let mut builds = json!([]);
            if built {
                site.artifact(40).await;
                builds = json!([THIRD]);
                let claim = json!({"host":"host-a","asked":null,"landing":40});
                let id = landing::claim_doc(THIRD);
                site.h.doc_create(&id, claim).await.unwrap();
            }
            if landing_first {
                site.land(40, 20, builds).await;
                site.look().await;
                assert_eq!(site.place(), stands("first", 0));
                site.handle(&end).await;
            } else {
                site.handle(&end).await;
                site.look().await;
                assert_eq!(site.place(), stands("first", 0));
                site.land(40, 20, builds).await;
            }
            site.look().await;
            if built {
                assert_eq!(site.place(), stands("first", 0));
                assert!(site.saved(FIRST).await["gone"].is_null());
                site.change(THIRD, |r| r["status"] = "pass".into()).await;
                site.look().await;
            }
            let case = format!("{per_host} {landing_first} {built}");
            assert_eq!(site.place(), (None, 1), "{case}");
            let row = site.h.doc_get(name).await.unwrap().unwrap().value;
            assert_eq!(row["done"], true, "{case}: {row}");
        }
    }
}

/// The task ended again before the landing of its former life came.
#[tokio::test(start_paused = true)]
async fn a_later_end_waits_for_the_artifacts_of_a_landing_that_is_not_known_yet() {
    let site = Ended::new().await;
    site.build(FIRST, "pass", None, Some("first")).await;
    let landed = site.end("landed", 20).await;
    site.handle(&landed).await;
    let closed = site.end("closed", 40).await;
    site.handle(&closed).await;
    let waits = async || {
        site.look().await;
        assert_eq!(site.place(), stands("first", 0));
        assert!(site.saved(FIRST).await["gone"].is_null());
        assert!(site.row().await["done"].is_null());
    };
    waits().await;
    site.artifact(12).await;
    for _ in 0..2 {
        site.land(12, 20, json!([THIRD])).await;
        waits().await;
    }
    site.change(THIRD, |r| r["status"] = "pass".into()).await;
    site.look().await;
    assert_eq!(site.place(), (None, 1));
    assert_eq!(site.row().await["done"], true);
}

/// An earlier builder kept the artifacts without the place of their landing.
#[tokio::test(start_paused = true)]
async fn artifacts_without_a_place_count_for_the_landing_that_they_were_made_by() {
    for own in [false, true] {
        let site = Ended::new().await;
        site.build(FIRST, "pass", None, Some("first")).await;
        site.artifact(12).await;
        let by = if own { "event-20" } else { "event-10" };
        site.change(THIRD, |r| r["asked"]["event"]["id"] = by.into())
            .await;
        let row = json!({"repo":"demo","issue":12,"builds":[THIRD]});
        site.h.doc_create(ROW, row).await.unwrap();
        let end = site.end("landed", 20).await;
        site.handle(&end).await;
        site.look().await;
        assert_eq!(site.place(), stands("first", 0));
        site.change(THIRD, |r| r["status"] = "pass".into()).await;
        site.look().await;
        if !own {
            // Its own artifacts are still to come.
            assert_eq!(site.place(), stands("first", 0));
            site.land(12, 20, json!([])).await;
        }
        assert_eq!(site.place(), (None, 1), "{own}");
        assert_eq!(site.row().await["done"], true);
    }
}

/// It does not say which place ended, and still which work is over.
#[tokio::test(start_paused = true)]
async fn the_row_of_an_earlier_builder_removes_nothing_and_starts_no_old_work() {
    let site = Ended::new().await;
    site.build(FIRST, "pass", None, Some("first")).await;
    site.build(SECOND, "queued", Some(100), None).await;
    let row = json!({"repo":"demo","issue":12,"builds":[],"ended":true,"ended_seq":50});
    site.h.doc_create(ROW, row).await.unwrap();
    for _ in 0..2 {
        for (id, is_over) in [(FIRST, true), (SECOND, false)] {
            let r = site.saved(id).await;
            let over = site.worker.task_over(site.h.as_ref(), &r).await;
            assert_eq!(over.unwrap(), is_over, "{id}");
        }
        site.look().await;
        assert_eq!(site.place(), stands("first", 0));
        assert!(site.row().await["left"].is_string());
    }
}

/// The opening of a build that was cleared before says nothing of the one that stands.
#[tokio::test(start_paused = true)]
async fn an_older_opening_on_record_does_not_hide_a_missing_one() {
    let site = Ended::again().await;
    site.build(FIRST, "pass", None, Some("first")).await;
    site.change(FIRST, |r| r["gone"] = true.into()).await;
    site.open("second");
    site.build(SECOND, "pass", None, None).await;
    let end = site.end("closed", 50).await;
    site.handle(&end).await;
    assert_eq!(site.place(), stands("second", 0));
    let row = site.row().await;
    assert!(row["left"].is_string() && row["done"].is_null(), "{row}");
    assert!(site.saved(SECOND).await["gone"].is_null());
}

/// A builder claims an artifact for another host, which has not submitted it by the end.
#[tokio::test(start_paused = true)]
async fn artifacts_without_a_place_are_known_by_their_claim_before_they_are_submitted() {
    let mut site = Ended::new().await;
    site.memory.unit("builder", "builder", true);
    site.h = Arc::new(site.memory.connect("builder.host-a"));
    let h = site.h.as_ref();
    site.build(FIRST, "pass", None, Some("first")).await;
    let asked = json!({"event":{"id":"event-20"}});
    let claim = json!({"host":"host-b","asked":asked,"landing":12});
    let id = landing::claim_doc(THIRD);
    h.doc_create(&id, claim).await.unwrap();
    let name = "doc.builder.retire.host-a.demo.12";
    let row = json!({"repo":"demo","issue":12,"builds":[THIRD]});
    h.doc_create(name, row).await.unwrap();
    let end = site.end("landed", 20).await;
    site.handle(&end).await;
    site.look().await;
    assert_eq!(site.place(), stands("first", 0));
    // The landing leaves EVT before the build ends, and what it told is kept.
    site.memory.remove(&hgl_ai_kit::Place::new("EVT", 20));
    site.artifact(12).await;
    site.change(THIRD, |r| r["asked"] = asked.clone()).await;
    site.look().await;
    assert_eq!(site.place(), stands("first", 0));
    site.change(THIRD, |r| r["status"] = "pass".into()).await;
    site.look().await;
    assert_eq!(site.place(), (None, 1));
    assert_eq!(h.doc_get(name).await.unwrap().unwrap().value["done"], true);
}

/// The place of an end in a former EVT is no measure for the lives of this one, also after this
/// builder wrote to the row.
#[tokio::test(start_paused = true)]
async fn the_row_of_an_earlier_builder_holds_back_no_work_of_an_evt_that_was_made_since() {
    let site = Ended::new().await;
    let row = json!({"repo":"demo","issue":12,"builds":[],"ended":true,"ended_seq":60});
    site.h.doc_create(ROW, row).await.unwrap();
    site.build(FIRST, "queued", Some(20), None).await;
    site.memory.remake_stream("EVT");
    site.clock.advance(chrono::Duration::seconds(2));
    site.build(SECOND, "queued", Some(20), None).await;
    for _ in 0..2 {
        for (id, is_over) in [(FIRST, true), (SECOND, false)] {
            let r = site.saved(id).await;
            let over = site.worker.task_over(site.h.as_ref(), &r).await;
            assert_eq!(over.unwrap(), is_over, "{id}");
        }
        site.look().await;
        assert!(site.row().await["left"].is_string());
    }
}

/// Nothing can tell of the artifacts any more, so no look waits for them again.
#[tokio::test(start_paused = true)]
async fn an_end_whose_landing_left_evt_with_no_artifacts_on_record_is_left() {
    for listed in [false, true] {
        let site = Ended::new().await;
        site.build(FIRST, "pass", None, Some("first")).await;
        let end = site.end("landed", 20).await;
        if listed {
            // No build or claim says of which landing it is.
            site.artifact(12).await;
            let row = json!({"repo":"demo","issue":12,"builds":[THIRD]});
            site.h.doc_create(ROW, row).await.unwrap();
        }
        site.handle(&end).await;
        site.look().await;
        assert!(site.row().await["left"].is_null());
        site.memory.remove(&hgl_ai_kit::Place::new("EVT", 20));
        site.look().await;
        assert_eq!(site.place(), stands("first", 0));
        let row = site.row().await;
        assert!(row["left"].is_string() && row["done"].is_null(), "{row}");
    }
}

/// State's document of the task, closed or open.
async fn state_says(site: &Ended, issue: u64, closed: bool) {
    let mut task = json!({"repo":"demo","issue":issue,"folded":{"place":1,"id":"e"}});
    if closed {
        task["closed_at"] = "2026-12-28T10:00:00Z".into();
    }
    let name = format!("doc.state.task.demo.{issue}");
    let state = site.memory.connect("state");
    owner::replace(&state, &name, task).await.unwrap();
}

/// Tree's row of a place of 1 MiB below `root`.
fn standing(root: &std::path::Path, issue: u64) -> Value {
    let dir = root.join(format!("demo-{issue}"));
    std::fs::create_dir_all(dir.join("build")).unwrap();
    std::fs::write(dir.join("build/out"), vec![1; 1 << 20]).unwrap();
    json!({"key":format!("host-a=demo={issue}"),"kind":"task","host":"host-a","path":dir,
        "task":{"repo":"demo","issue":issue},"created_at":"20261228T090000Z","life":0})
}

async fn left_doc(site: &Ended) -> Value {
    let before = site.memory.writes().len();
    site.worker.look_at_left(site.h.as_ref()).await.unwrap();
    let name = format!("{}host-a", left::LEFT);
    let told = site.h.doc_get(&name).await.unwrap().unwrap().value;
    // As the contract player asks of each document that another unit can read.
    let unit: UnitToml = toml::from_str(include_str!("../../../unit.toml")).unwrap();
    assert_eq!(doc_contracts_of(&unit, &name), ["doc.builder.left.v1"]);
    // Each revision of this look: the list goes out before the sizes that are due.
    let mut contracts = Contracts::built().unwrap();
    let writes = site.memory.writes().split_off(before);
    let revisions: Vec<_> = writes.iter().filter(|w| w.name == name).collect();
    assert_eq!(revisions.last().unwrap().value, told);
    for w in revisions {
        let errors = contracts.check_value("doc.builder.left.v1", &w.value);
        assert!(errors.is_empty(), "{errors:?}");
    }
    told
}

/// hgl-ai#8289: the writer is done, and a reader still works in a checkout of its own.
#[tokio::test(start_paused = true)]
async fn a_place_where_only_a_reader_works_is_in_use_and_counts_its_checkout() {
    const MIB: u64 = 1 << 20;
    let site = Ended::new().await;
    let places = tempfile::tempdir().unwrap();
    let free = undated(&site, places.path()).await;
    let list = |row: &Value| site.script.tree.lock().unwrap().list = Some(json!([row]));
    let read = places.path().join("demo-12-read-1");
    std::fs::create_dir_all(&read).unwrap();
    std::fs::write(read.join("out"), vec![1; 2 << 20]).unwrap();
    let seat = json!({"kind":"worker","role":"review","repo":"demo","issue":12});
    let mut works = free.clone();
    works["reads"] = json!([{"path":read,"user":{"kind":"turn","seat":seat,"turn":"t"}}]);
    let mut idle = free.clone();
    idle["reads"] = json!([{"path":read}]);

    // No time passes, so an idle size that is remembered would still count.
    for (what, row, in_use, size) in [
        ("a reader at the first look", &works, true, 3 * MIB),
        ("the reader is done", &idle, false, 3 * MIB),
        ("its checkout is gone", &free, false, MIB),
        ("an idle one that is new", &idle, false, 3 * MIB),
        ("gone again", &free, false, MIB),
        ("a reader after an idle size", &works, true, 3 * MIB),
    ] {
        list(row);
        let told = left_doc(&site).await;
        let place = &told["places"][0];
        assert_eq!(place["in_use"], in_use, "{what}");
        assert_eq!(place["size_bytes"], size, "{what}");
        assert_eq!(told["size_bytes"], size, "{what}");
    }

    // With the same checkouts an idle size is kept, and work in one of them ends that.
    list(&idle);
    left_doc(&site).await;
    std::fs::write(read.join("more"), vec![1; 1 << 20]).unwrap();
    assert_eq!(left_doc(&site).await["size_bytes"], 3 * MIB);
    list(&works);
    assert_eq!(left_doc(&site).await["size_bytes"], 4 * MIB);
}

/// hgl-ai#7349: a left place is told with its size and reason until the operator's override
/// removes it. That one saves what is not on the forge.
#[tokio::test(start_paused = true)]
async fn a_left_place_is_told_with_its_reason_and_size_until_it_is_removed() {
    let site = Ended::again().await;
    let places = tempfile::tempdir().unwrap();
    let row = standing(places.path(), 12);
    site.script.tree.lock().unwrap().list = Some(json!([row]));
    assert!(site.worker.left_check().is_none());
    site.build(FIRST, "pass", None, None).await;
    let end = site.end("closed", 50).await;
    site.handle(&end).await;

    let told = left_doc(&site).await;
    assert_eq!(
        (&told["count"], &told["unmeasured"]),
        (&json!(1), &json!(0))
    );
    let place = &told["places"][0];
    assert_eq!(place["place"], TASK);
    assert_eq!(place["reason"], site.row().await["left"]);
    assert!(place["size_bytes"].as_u64().unwrap() >= 1 << 20, "{place}");
    assert_eq!(told["size_bytes"], place["size_bytes"]);
    assert_eq!(told["oldest"], place["since"]);
    let check = site.worker.left_check().unwrap();
    assert_eq!(check.level, hgl_ai_kit::Level::Warn);
    assert!(check.fix.unwrap().contains("tree-remove --left host-a"));

    // A size counts for `waits.left_measure`. What cannot be read then has none.
    std::fs::remove_dir_all(places.path().join("demo-12")).unwrap();
    assert_eq!(left_doc(&site).await["size_bytes"], told["size_bytes"]);
    site.clock.advance(chrono::Duration::hours(6));
    let again = left_doc(&site).await;
    assert_eq!(again["unmeasured"], 1);
    assert!(again["places"][0]["size_bytes"].is_null());
    // The task is open again: its place is not left.
    state_says(&site, 12, false).await;
    assert_eq!(left_doc(&site).await["count"], 0);
    state_says(&site, 12, true).await;
    assert_eq!(left_doc(&site).await["count"], 1);

    let (ask, ov) = salvage_request(&site);
    let unpushed = |set: Option<bool>| {
        let mut tree = site.script.tree.lock().unwrap();
        let place = tree.place.as_mut().unwrap();
        place.unpushed = set.unwrap_or(place.unpushed);
        place.unpushed
    };
    unpushed(Some(true));
    site.worker.way(site.h.clone(), &ask, &ov).await.unwrap();
    let removed = site.script.tree.lock().unwrap().removed.clone();
    assert_eq!(removed, [format!("{TASK} --salvage --id ask --life 7")]);
    assert!(!unpushed(None));
    site.script.tree.lock().unwrap().list = Some(json!([]));
    assert_eq!(left_doc(&site).await["count"], 0);
    assert_eq!(
        site.worker.left_check().unwrap().level,
        hgl_ai_kit::Level::Ok
    );
}

/// The places from before the ends were proven by an opening have no `left` on record. State
/// tells that their tasks are closed, which removes nothing by itself.
#[tokio::test(start_paused = true)]
async fn a_finished_place_that_no_end_is_on_record_for_is_told_too() {
    let site = Ended::new().await;
    let places = tempfile::tempdir().unwrap();
    // 12: no end. 13: done, and it stands. 14: open. 15: a removal is owed. 16: no build here.
    // 17: left, and a new build has not ended. 18: State has no such task. 19: unpushed work.
    // 20: left, and State has no such task.
    let issues = 12..=20;
    let mut rows: Vec<_> = issues.map(|n| standing(places.path(), n)).collect();
    rows[0]["user"] = json!({"kind":"build","build":SECOND});
    let mut gate = standing(places.path(), 12);
    gate["key"] = "host-a=demo=12=gate".into();
    gate["path"] = places.path().join("none").to_str().unwrap().into();
    rows.push(gate);
    let pool = crate::lane::FIRST_POOL_TREE;
    rows.push(standing(places.path(), pool));
    rows.push(json!({"key":"host-a=demo","kind":"main","host":"host-a","repo":"demo"}));
    site.script.tree.lock().unwrap().list = Some(rows.into());
    for n in [12, 13, 14, 15, 17, 18, 19, 20, pool] {
        let id = format!("20261218-163500-{:06x}", n % 1000);
        let status = if n == 17 { "running" } else { "pass" };
        site.build(&id, status, None, None).await;
        site.change(&id, |r| r["issue"] = n.into()).await;
    }
    for n in 12..=19 {
        if n != 18 {
            state_says(&site, n, n != 14).await;
        }
    }
    for (n, fields) in [
        (13, json!({"done":true})),
        (15, json!({})),
        (17, json!({"left":"nothing proves it"})),
        (20, json!({"left":"nothing proves it"})),
        (19, json!({"waiting_for_salvage":true})),
    ] {
        let mut row = ended_with(site.h.as_ref(), 50, json!([])).await;
        row["repo"] = "demo".into();
        row["issue"] = n.into();
        for (k, v) in fields.as_object().unwrap() {
            row[k] = v.clone();
        }
        let name = landing::landing(site.h.as_ref(), "demo", n);
        site.h.doc_create(&name, row).await.unwrap();
    }
    let told = left_doc(&site).await;
    let mut found: Vec<_> = told["places"].as_array().unwrap().iter().collect();
    found.sort_by_key(|p| p["issue"].as_u64());
    let shown: Vec<_> = found
        .iter()
        .map(|p| (p["issue"].as_u64().unwrap(), p["in_use"] == true))
        .collect();
    assert_eq!(shown, [(12, true), (13, false), (19, false), (20, false)]);
    let asked: Vec<_> = found.iter().map(|p| p["ask"].is_string()).collect();
    assert_eq!(asked, [true, true, true, false]);
    assert!(found[3]["hold"].as_str().unwrap().contains("as closed"));
    assert!(found[0]["reason"].as_str().unwrap().contains("no end"));
    assert_eq!(found[0]["since"], "20261228T100000Z");
    assert!(
        found[1]["reason"]
            .as_str()
            .unwrap()
            .contains("still stands")
    );
    assert!(
        found[2]["reason"]
            .as_str()
            .unwrap()
            .contains("not on the forge")
    );
    assert!(site.script.tree.lock().unwrap().removed.is_empty());
}

/// hgl-ai#7349: the request for a listed place waits for the builder. What it was listed by
/// has to hold when the builder comes to it, not when it was asked for.
#[tokio::test(start_paused = true)]
async fn a_listed_place_that_is_used_again_before_its_turn_is_not_removed() {
    for change in [
        "none",
        "opened",
        "made again",
        "to be built",
        "reopened",
        "first opening",
    ] {
        let site = Ended::again().await;
        let places = tempfile::tempdir().unwrap();
        let mut row = standing(places.path(), 12);
        row["life"] = 7.into();
        if change != "first opening" {
            row["opening"] = "first".into();
        }
        let list = |row: &Value| site.script.tree.lock().unwrap().list = Some(json!([row]));
        list(&row);
        site.build(FIRST, "pass", None, None).await;
        let end = site.end("closed", 50).await;
        site.handle(&end).await;
        state_says(&site, 12, true).await;
        let ask = left_doc(&site).await["places"][0]["ask"].clone();
        let ask = format!("{}-0-0", ask.as_str().unwrap());
        assert!(hgl_ai_kit::hub::is_id(&ask), "{ask}");

        let body = json!({"way":"tree-remove","item":{"host":"host-a","id":TASK},"reason":"full"});
        let ov: Override = serde_json::from_value(body.clone()).unwrap();
        let mut m = message(&body);
        m.env.id = ask;
        let other = site.worker.cleanup.clone().lock_owned().await;
        let mut removal = Box::pin(site.worker.way(site.h.clone(), &m, &ov));
        assert!(removal.as_mut().now_or_never().is_none());
        match change {
            "opened" => state_says(&site, 12, false).await,
            "made again" => {
                row["created_at"] = "20261229T090000Z".into();
                list(&row);
            }
            // By hand, in the same life. All else of the row is as it was.
            "reopened" | "first opening" => {
                site.open("second");
                row["opening"] = "second".into();
                list(&row);
            }
            "to be built" => site.build(SECOND, "queued", None, None).await,
            _ => {}
        }
        drop(other);
        let result = removal.await;
        let removed = site.script.tree.lock().unwrap().removed.len();
        if change == "none" {
            result.unwrap();
            // Asked again after a lost answer, it is the same removal.
            site.worker.way(site.h.clone(), &m, &ov).await.unwrap();
            assert_eq!(site.script.tree.lock().unwrap().removed.len(), 1);
            continue;
        }
        let error = result.unwrap_err().to_string();
        assert!(error.contains("no longer as it was listed"), "{error}");
        assert_eq!(removed, 0, "{change}");
        // It was refused before tree was asked.
        let plan = format!("doc.builder.salvage.{}", m.env.id);
        assert!(site.h.doc_get(&plan).await.unwrap().is_none(), "{change}");
        assert!(!site.worker.lane.is_fenced(TASK));
    }
}

/// The place 12 is left, as an earlier builder recorded its end without the event of it.
async fn undated(site: &Ended, root: &std::path::Path) -> Value {
    let mut row = standing(root, 12);
    row["life"] = 7.into();
    site.script.tree.lock().unwrap().list = Some(json!([row]));
    let name = landing::landing(site.h.as_ref(), "demo", 12);
    let left = "an earlier builder recorded the end, without the event of it";
    let end = json!({"repo":"demo","issue":12,"ended":true,"left":left});
    site.h.doc_create(&name, end).await.unwrap();
    state_says(site, 12, true).await;
    row
}

/// Another process, as a bridge, can take the place after the builder's last look at it. Tree
/// is told which one was seen: its opening by tree's list, or else by the record of a build, or
/// else its life.
#[tokio::test(start_paused = true)]
async fn a_place_that_is_replaced_after_the_last_look_is_not_removed() {
    // The last of each: whether a build of the task is on record at all.
    for (listed, recorded, built) in [
        (None, Some("first"), true),
        (None, None, true),
        (None, None, false),
        (Some("first"), None, true),
        (Some("first"), None, false),
        (Some("first"), Some("stale"), true),
    ] {
        let site = Ended::new().await;
        let places = tempfile::tempdir().unwrap();
        let mut row = undated(&site, places.path()).await;
        if let Some(opening) = listed {
            row["opening"] = opening.into();
            site.script.tree.lock().unwrap().list = Some(json!([row]));
        }
        let opening = listed.or(recorded);
        if built {
            site.build(FIRST, "pass", None, recorded).await;
        }
        let seen = left_doc(&site).await["places"][0].clone();
        assert_eq!(seen["opening"], json!(opening));
        let body = json!({"way":"tree-remove","item":{"host":"host-a","id":TASK},"reason":"full"});
        let ov: Override = serde_json::from_value(body.clone()).unwrap();
        let mut m = message(&body);
        m.env.id = format!("{}-0-0", seen["ask"].as_str().unwrap());
        let write = site
            .memory
            .gate(&format!("create:doc.builder.salvage.{}", m.env.id));
        let change = async {
            write.reached().await;
            // In the same life by an opening, and in a later one without.
            if opening.is_some() {
                site.open("second");
                if listed.is_some() {
                    row["opening"] = "second".into();
                }
            } else {
                row["life"] = 8.into();
            }
            site.script.tree.lock().unwrap().list = Some(json!([row]));
            write.open();
        };
        let (result, ()) = tokio::join!(site.worker.way(site.h.clone(), &m, &ov), change);
        if opening.is_some() {
            assert_eq!(result.unwrap_err().to_string(), "other-opening");
            // Asked again, it keeps the opening that it took and asks tree no more.
            *site.script.remove.lock().unwrap() = Some(Box::new(|| panic!("asked tree again")));
            let again = site.worker.way(site.h.clone(), &m, &ov).await;
            assert_eq!(again.unwrap_err().to_string(), "other-opening");
            let plan = format!("doc.builder.salvage.{}", m.env.id);
            let plan = site.h.doc_get(&plan).await.unwrap().unwrap().value;
            assert_eq!(plan["opening"], json!(opening));
            assert_eq!(site.place(), stands("second", 0));
        } else {
            // Tree refuses this life where a later one has the place.
            let removed = site.script.tree.lock().unwrap().removed.clone();
            let ends = format!("{TASK} --salvage --id {} --life 7", m.env.id);
            assert_eq!(removed, [ends]);
        }
    }
}

/// The list gave no opening, so the request was for the one on a build's record. Tree lists an
/// opening only since, and that is a change, also where it is the same one.
#[tokio::test(start_paused = true)]
async fn an_opening_that_is_first_listed_after_the_request_is_refused() {
    let site = Ended::new().await;
    let places = tempfile::tempdir().unwrap();
    let mut row = undated(&site, places.path()).await;
    site.build(FIRST, "pass", None, Some("first")).await;
    let seen = left_doc(&site).await["places"][0].clone();
    assert_eq!(seen["opening"], "first");
    row["opening"] = "first".into();
    site.script.tree.lock().unwrap().list = Some(json!([row]));
    let body = json!({"way":"tree-remove","item":{"host":"host-a","id":TASK},"reason":"full"});
    let ov: Override = serde_json::from_value(body.clone()).unwrap();
    let mut m = message(&body);
    m.env.id = format!("{}-0-0", seen["ask"].as_str().unwrap());
    let error = site.worker.way(site.h.clone(), &m, &ov).await.unwrap_err();
    let error = error.to_string();
    assert!(error.contains("no longer as it was listed"), "{error}");
    let plan = format!("doc.builder.salvage.{}", m.env.id);
    assert!(site.h.doc_get(&plan).await.unwrap().is_none());
    assert_eq!(site.place(), stands("first", 0));
}

/// A request that names the place itself takes the listed opening when the builder comes to it,
/// whatever a build has on record, and keeps it. Any tree of the place that still stands tells it.
#[tokio::test(start_paused = true)]
async fn a_direct_request_removes_only_the_opening_that_tree_listed() {
    for (reopened, suffix) in [(false, ""), (true, ""), (false, "=test"), (true, "=gate")] {
        let site = Ended::new().await;
        let (ask, ov) = salvage_request(&site);
        let list = |opening: &str| {
            let key = format!("{TASK}{suffix}");
            let row = json!({"key":key,"life":7,"opening":opening});
            // The place of another task, whose number begins the same.
            let other = json!({"key":format!("{TASK}0"),"life":9,"opening":"other"});
            site.script.tree.lock().unwrap().list = Some(json!([row, other]));
        };
        list("first");
        site.build(FIRST, "pass", None, Some("stale")).await;
        let write = site.memory.gate("create:doc.builder.salvage.ask");
        let change = async {
            write.reached().await;
            if reopened {
                site.open("second");
                list("second");
            }
            write.open();
        };
        let (result, ()) = tokio::join!(site.worker.way(site.h.clone(), &ask, &ov), change);
        *site.script.remove.lock().unwrap() = Some(Box::new(|| panic!("asked tree again")));
        let again = site.worker.way(site.h.clone(), &ask, &ov).await;
        for result in [result, again] {
            match reopened {
                true => assert_eq!(result.unwrap_err().to_string(), "other-opening"),
                false => drop(result.unwrap()),
            }
        }
        let plan = site.h.doc_get("doc.builder.salvage.ask").await.unwrap();
        assert_eq!(plan.unwrap().value["opening"], "first");
        let tree = site.script.tree.lock().unwrap();
        let stands = tree.place.as_ref().unwrap().opening.as_deref();
        assert_eq!(stands, reopened.then_some("second"));
        assert_eq!(tree.removed.len(), usize::from(!reopened));
    }
}

/// The command for all places twice, through the kit. The first request came while no builder
/// was up, so the kit refuses it as late, for good. The next one is another, and its result can
/// be asked for by its ID once the place is off the list.
#[tokio::test(start_paused = true)]
async fn a_request_that_the_kit_refused_as_late_is_followed_by_another() {
    let mut site = Ended::new().await;
    (site.memory, site.clock) = MemoryHub::scripted();
    site.memory.rights(&crate::rights(true));
    site.memory.only("req.builder.override", &["operator"]);
    site.h = Arc::new(site.memory.connect("builder.host-a"));
    let places = tempfile::tempdir().unwrap();
    undated(&site, places.path()).await;
    site.build(FIRST, "pass", None, Some("first")).await;
    left_doc(&site).await;

    let op = site.memory.connect("operator");
    let run = async |args: &[&str]| {
        let args: Vec<_> = args.iter().map(|s| s.to_string()).collect();
        crate::cli::client(&op, "override", &args, None).await
    };
    let bulk = ["tree-remove", "--left", "host-a", "--reason", "full"];
    let asked = || {
        let all = site.memory.stored().into_iter();
        let all = all.filter_map(|s| s.decode().ok());
        let all = all.filter(|m| m.env.kind == "req.builder.override");
        all.map(|m| m.env.id).collect::<Vec<_>>()
    };
    let silent = async |args: &[&str]| {
        let before = asked().len();
        let time = async {
            site.memory.until(|_| asked().len() > before).await;
            site.clock.advance(chrono::Duration::minutes(6));
            std::future::pending::<()>().await
        };
        tokio::select! {
            done = run(args) => assert!(done.is_err()),
            () = time => unreachable!(),
        }
        asked().pop().unwrap()
    };
    let first = silent(&bulk).await;
    // The kit binds an ID to the reason too.
    let other = silent(&["tree-remove", "--left", "host-a", "--reason", "other"]).await;
    assert_ne!(first, other);

    let mut service = Builder::service(site.h.clone())
        .start(Builder::new(
            Contracts::built().unwrap(),
            site.worker.clone(),
        ))
        .await
        .unwrap();
    site.worker.admit();
    let record = async |id: &str| {
        let name = format!("doc.builder.override.{id}");
        site.h.doc_get(&name).await.unwrap().map(|d| d.value)
    };
    let recorded = |h: &MemoryHub| {
        let all = h.stored().into_iter();
        all.filter(|s| s.subject == "evt.builder.override").count()
    };
    site.memory.until(|h| recorded(h) == 2).await;
    assert_eq!(record(&first).await.unwrap()["outcome"], "refused");
    assert_eq!(site.place(), stands("first", 0));

    let second = format!("{}-1", first.strip_suffix("-0").unwrap());
    let result = format!("doc.builder.tree-result.{second}");
    let mut results = site.h.doc_watch(&result).await.unwrap();
    let removal = async {
        // The kit asks for the outcome again after its wait.
        results.next().await.unwrap().unwrap();
        service.wait(|s| !s.deferred.is_empty()).await;
        site.clock.advance(chrono::Duration::seconds(30));
    };
    let (done, ()) = tokio::join!(run(&bulk), removal);
    let done = done.unwrap();
    assert_eq!(done.value[0]["state"], "removed", "{}", done.text);
    assert_eq!(asked().pop().unwrap(), second);
    assert_eq!(record(&second).await.unwrap()["outcome"], "done");
    site.script.tree.lock().unwrap().list = Some(json!([]));
    assert_eq!(left_doc(&site).await["count"], 0);
    let again = ["tree-remove", TASK, "--reason", "full", "--id", &second];
    run(&again).await.unwrap();
    assert_eq!(site.script.tree.lock().unwrap().removed.len(), 1);
    service.stop().await.unwrap();
}

/// Where tree may have begun on a place, no other request from the list follows, whatever its
/// reason. The place of a later life is another.
#[tokio::test(start_paused = true)]
async fn a_place_whose_removal_has_no_recorded_answer_is_not_asked_for_again() {
    // The plan's acknowledgement is lost, so tree was not asked, or tree's answer is.
    for (call, fault, removed) in [("create", Fault::Lost, 0), ("put", Fault::Away, 1)] {
        let site = Ended::new().await;
        let places = tempfile::tempdir().unwrap();
        let mut row = undated(&site, places.path()).await;
        site.build(FIRST, "pass", None, Some("first")).await;
        let ask = left_doc(&site).await["places"][0]["ask"].clone();
        let ask = ask.as_str().unwrap();
        let request = async |reason: &str| {
            let item = json!({"host":"host-a","id":TASK});
            let body = json!({"way":"tree-remove","item":item,"reason":reason});
            let mut m = message(&body);
            m.env.id = left::request_id(site.h.as_ref(), ask, &body).await.unwrap();
            (m, serde_json::from_value::<Override>(body).unwrap())
        };
        let (first, ov) = request("full").await;
        let plan = format!("doc.builder.salvage.{}", first.env.id);
        let lost = Faulty::at(&site.h, call, &plan, fault, 1);
        let error = site.worker.way(lost, &first, &ov).await.unwrap_err();
        assert!(error.to_string().contains("no recorded answer"), "{error}");
        let count = || site.script.tree.lock().unwrap().removed.len();
        assert_eq!(count(), removed);

        // By the list as it was before, and by the next one.
        let (second, ov) = request("another reason").await;
        assert_ne!(first.env.id, second.env.id);
        let error = site.worker.way(site.h.clone(), &second, &ov).await;
        let error = error.unwrap_err().to_string();
        assert!(error.contains(&first.env.id), "{error}");
        assert_eq!(count(), removed);
        let place = left_doc(&site).await["places"][0].clone();
        assert!(place["ask"].is_null());
        assert!(place["hold"].as_str().unwrap().contains(&first.env.id));

        row["life"] = 8.into();
        site.script.tree.lock().unwrap().list = Some(json!([row]));
        assert!(left_doc(&site).await["places"][0]["ask"].is_string());
    }
}

/// The records of two places that stood on a full host (hgl-ai#7349): one has no event of its
/// end, and one was not known to be open before it. Both are told, with the reason on record.
#[tokio::test(start_paused = true)]
async fn the_places_that_filled_a_host_are_told_with_the_reason_on_record() {
    let site = Ended::new().await;
    let places = tempfile::tempdir().unwrap();
    let undated = "an earlier builder recorded the end, without the event of it";
    let unopened = "no build has on record that the place was opened before the end";
    let rows = [
        (12, json!({"ended":true,"left":undated})),
        (
            13,
            json!({"ended":true,"ended_at":"2026-12-28T13:09:24Z","ended_by":"end-1","left":unopened}),
        ),
    ];
    let list: Vec<_> = rows.iter().map(|r| standing(places.path(), r.0)).collect();
    site.script.tree.lock().unwrap().list = Some(list.into());
    for (n, mut row) in rows {
        row["repo"] = "demo".into();
        row["issue"] = n.into();
        let name = landing::landing(site.h.as_ref(), "demo", n);
        site.h.doc_create(&name, row).await.unwrap();
        state_says(&site, n, true).await;
    }
    let told = left_doc(&site).await;
    assert_eq!(told["reasons"], json!({(undated):1,(unopened):1}));
    let places = told["places"].as_array().unwrap();
    assert!(places.iter().all(|p| p["ask"].is_string()), "{told}");
    // Without a time of its end on record, a place has that of its closure in State.
    let since = |n: usize| (places[n]["issue"].as_u64(), places[n]["since"].as_str());
    assert_eq!(since(0), (Some(12), Some("20261228T100000Z")));
    assert_eq!(since(1), (Some(13), Some("20261228T130924Z")));
}
