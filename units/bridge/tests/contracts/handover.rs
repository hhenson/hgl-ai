//! Two bridges of one host on one data directory, as in a handover (hgl-ai#4953).
use super::super::{outage::Away, standby::Served};
use super::*;
use hgl_ai_kit::hub::memory::Gate;
use std::{fs::OpenOptions, time::Duration};
use tokio::sync::oneshot;

/// Hang guard for event waits in handover tests (hgl-ai#5593).
const WAIT_LIMIT: Duration = Duration::from_secs(60);

/// An exclusive flock held by a test, unlocked on drop as `FileLock` is: closing the
/// descriptor alone leaves the lock held while a sibling test's forked child has not
/// yet called `exec` (hgl-ai#5593).
struct HeldLock(std::fs::File);

impl HeldLock {
    fn lock(path: std::path::PathBuf) -> Self {
        let file = std::fs::File::create(path).unwrap();
        file.try_lock().unwrap();
        Self(file)
    }
}

impl Drop for HeldLock {
    fn drop(&mut self) {
        let _ = self.0.unlock();
    }
}

async fn try_within<T>(fut: impl std::future::Future<Output = T>) -> Option<T> {
    // test-sleeps: exception: hang guard around an event wait in handover tests (hgl-ai#5593)
    tokio::time::timeout(WAIT_LIMIT, fut).await.ok()
}

fn probe_lock(path: &std::path::Path) -> String {
    let mut open = OpenOptions::new();
    let file = match open.read(true).write(true).open(path) {
        Ok(file) => file,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return "missing".into(),
        Err(e) => return format!("open error: {e}"),
    };
    match file.try_lock() {
        Ok(()) => {
            let _ = file.unlock();
            "free".into()
        }
        Err(std::fs::TryLockError::WouldBlock) => "locked".into(),
        Err(std::fs::TryLockError::Error(e)) => format!("lock error: {e}"),
    }
}

struct HoldDiag {
    hub: MemoryHub,
    data_dir: std::path::PathBuf,
    host: String,
}

impl HoldDiag {
    fn of(h: &H) -> Self {
        Self {
            hub: h.p.hub.clone(),
            data_dir: h.opts.data_dir.clone(),
            host: h.opts.host.clone(),
        }
    }

    async fn wait<T>(&self, what: &str, fut: impl std::future::Future<Output = T>) -> T {
        let Some(value) = try_within(fut).await else {
            panic!("{}", self.report(what, None));
        };
        value
    }

    async fn wait_with<T>(
        &self,
        what: &str,
        running: &Running,
        fut: impl std::future::Future<Output = T>,
    ) -> T {
        let Some(value) = try_within(fut).await else {
            panic!("{}", self.report(what, Some(&running.status())));
        };
        value
    }

    fn report(&self, what: &str, status: Option<&kit::Status>) -> String {
        let writes = self.hub.writes();
        let latest = |name: &str| {
            let found = writes.iter().rev().find(|w| w.name == name)?;
            Some(json!({"revision": found.revision.0, "value": found.value}))
        };
        let bodies = |kind: &str| -> Vec<Value> {
            let all = messages(&self.hub, kind);
            all.into_iter().map(|m| m.body).collect()
        };
        let drains_key = format!("doc.bridge.drains.{}", self.host);
        let alive_key = format!("doc.bridge.alive.{}", self.host);
        let rules_doc = latest(RULES);
        let drain_doc = latest(&drains_key);
        let seat_doc = latest(SEAT);
        let alive_doc = latest(&alive_key);
        let up_events = bodies("evt.bridge.up");
        let seat_events = bodies("evt.bridge.seat");
        let drain_events = bodies("evt.bridge.drain");
        let raw_replies = self.hub.replies();
        let replies: Vec<Value> = raw_replies.into_iter().map(|(_, m)| m.body).collect();
        let finishing_lock = probe_lock(&self.data_dir.join("bridge.finishing"));
        let seat_lock = probe_lock(&self.data_dir.join("seats/desk.lock"));
        let lines = [
            format!("timed out after {WAIT_LIMIT:?} waiting for {what}"),
            format!("finishing lock: {finishing_lock}; desk lock: {seat_lock}"),
            format!("rules doc: {rules_doc:?}"),
            format!("drain doc ({drains_key}): {drain_doc:?}"),
            format!("seat doc ({SEAT}): {seat_doc:?}"),
            format!("alive doc ({alive_key}): {alive_doc:?}"),
            format!("evt.bridge.up ({}): {up_events:?}", up_events.len()),
            format!("evt.bridge.seat ({}): {seat_events:?}", seat_events.len()),
            format!(
                "evt.bridge.drain ({}): {drain_events:?}",
                drain_events.len()
            ),
            format!("replies ({}): {replies:?}", replies.len()),
            format!("service status: {status:?}"),
        ];
        lines.join("\n")
    }
}

async fn check_loop_guarded(h: &mut H, running: &mut Running, diag: &HoldDiag, what: &str) {
    let body = json!({"turn":"gone","decision":{"action":"end"},"reason":"cancel"});
    let id = h.p.ask("bridge", "run", body).unwrap();
    let wait = format!("{what} (request {id})");
    let answered = running.wait(|s| s.answered.contains(&id));
    if try_within(answered).await.is_none() {
        panic!("{}", diag.report(&wait, Some(&running.status())));
    }
    assert_eq!(h.p.reply(&id).unwrap().body["state"], "done");
}

/// Start a second bridge beside the one that runs. The first one's service is kept busy
/// until the gate opens, so the second one is given each request. Its loop has looked at
/// every seat once this returns.
async fn beside(h: &mut H) -> (Gate, Running) {
    let busy = h.p.hub.gate("get:doc.bridge.seat.control.missing");
    h.p.ask("bridge", "run", cancel("other", "missing"))
        .unwrap();
    busy.reached().await;
    let mut second = h.start().await;
    h.check_loop(&mut second).await;
    (busy, second)
}

/// The lock file of a bridge that ends its last turns.
fn finishing(h: &H) -> HeldLock {
    HeldLock::lock(h.opts.data_dir.join("bridge.finishing"))
}

/// The lock of a seat, as another bridge of this host has it.
fn has_seat(h: &H, name: &str) -> HeldLock {
    let seats = h.opts.data_dir.join("seats");
    std::fs::create_dir_all(&seats).unwrap();
    HeldLock::lock(seats.join(format!("{name}.lock")))
}

/// A worker's turn that has prepared and waits for a word: its note and its document.
async fn running_turn(w: &W) -> (Place, Value) {
    w.bind("impl", 1).await;
    w.roles.hold(1);
    w.roles.pipes_reply(1);
    let place = w.assign("long").await;
    w.roles.replied(&w.h.p.hub, 1).await;
    w.h.until(|hub| !messages(hub, "evt.bridge.turn").is_empty())
        .await;
    (place, w.h.doc(DOC).await)
}

#[cfg(feature = "integration")]
#[tokio::test(start_paused = true)]
async fn a_second_bridge_only_reads_a_seat_and_passes_the_end_of_its_turn_on() {
    let mut w = W::new().await;
    let first = w.start().await;
    let (place, doc) = running_turn(&w).await;
    let bound = w.seats("bound").len();
    let (busy, mut second) = beside(&mut w.h).await;
    // The beat tries the lock again, and comes before the request that follows it.
    w.beats(1).await;
    w.h.check_loop(&mut second).await;
    assert_eq!(w.h.doc(DOC).await, doc);
    assert_eq!(w.h.events("evt.bridge.turn").len(), 1);
    assert_eq!(w.seats("bound").len(), bound);
    let end = json!({"turn":doc["turn"]["id"],"decision":{"action":"end"},"reason":"stop"});
    let end = w.h.p.ask("bridge", "run", end).unwrap();
    second.wait(|s| s.answered.contains(&end)).await;
    assert_eq!(w.h.p.reply(&end).unwrap().body["state"], "accepted");
    w.h.ack(&place).await;
    assert_eq!(w.roles.runs().len(), 1);
    let turns = w.h.events("evt.bridge.turn");
    assert_eq!(turns.len(), 2);
    assert_ne!(turns[1].body["ending"]["kind"], "restart");
    busy.open();
    second.stop().await.unwrap();
    first.stop().await.unwrap();
    w.check();
}

#[cfg(feature = "integration")]
#[tokio::test(start_paused = true)]
async fn the_second_bridge_recovers_the_turn_at_its_beat_once_the_first_is_gone() {
    let mut w = W::new().await;
    let first = w.start().await;
    let (place, doc) = running_turn(&w).await;
    let alone = json!({"outcome":"clean","messages":[],"owed_end":paid(H1, true)});
    w.roles.answer(2, alone);
    let (busy, second) = beside(&mut w.h).await;
    busy.open();
    first.stop().await.unwrap();
    assert_eq!(w.h.doc(DOC).await["turn"]["id"], doc["turn"]["id"]);
    w.h.p.clock.advance(chrono::Duration::seconds(31));
    let ended = w
        .until(DOC, |d| d["turns"][0]["owed"]["done"]["published"] == true)
        .await;
    w.h.ack(&place).await;
    let failed = &ended["turns"][0]["body"];
    assert_eq!(failed["id"], doc["turn"]["id"]);
    assert_eq!(failed["ending"]["kind"], "restart");
    assert_eq!(w.roles.runs()[1]["owed"]["turn"], doc["turn"]["end_id"]);
    second.stop().await.unwrap();
    w.check();
}

#[tokio::test(start_paused = true)]
async fn a_wait_ends_at_the_bridge_that_has_the_seat() {
    let mut h = H::new(json!([])).await;
    let ask = json!({"kind":"build","id":"old","task":{"repo":"demo","issue":12}});
    let desk = json!({"seat":{"kind":"control","name":"desk"},"asks":[ask]});
    let bridge = h.p.connect(&h.p.identity("bridge"));
    bridge.doc_create(SEAT, desk).await.unwrap();
    let first = h.start().await;
    h.state("waiting", None).await;
    let (busy, mut second) = beside(&mut h).await;
    let end = h.p.ask("bridge", "run", cancel("old", "desk")).unwrap();
    second.wait(|s| s.answered.contains(&end)).await;
    assert_eq!(h.p.reply(&end).unwrap().body["state"], "done");
    assert_eq!(h.record().await["asks"], json!([]));
    let slot = format!("doc.bridge.run.{PLAYED_HOST}");
    let asked = |w: &hgl_ai_kit::hub::memory::Write| {
        w.name == slot && w.value["request"]["env"]["id"] == end.as_str()
    };
    assert!(h.p.hub.writes().iter().any(asked));
    busy.open();
    second.stop().await.unwrap();
    first.stop().await.unwrap();
    h.check();
}

#[test]
fn test_lock_releases_despite_a_cloned_descriptor() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("bridge.finishing");
    let held = HeldLock::lock(path.clone());
    // A sibling test's fork shares this open file description until exec.
    let _copy = held.0.try_clone().unwrap();
    drop(held);
    let mut open = OpenOptions::new();
    let probe = open.read(true).write(true).open(&path).unwrap();
    probe.try_lock().unwrap();
    let _ = probe.unlock();
}

#[tokio::test(start_paused = true)]
async fn a_restart_hold_gets_no_stopped_while_a_bridge_is_finishing() {
    let Some(mut h) = try_within(H::new(json!([restart()]))).await else {
        panic!("timed out after {WAIT_LIMIT:?} waiting for fixture setup");
    };
    let held = finishing(&h);
    let diag = HoldDiag::of(&h);
    let mut running = diag.wait("bridge start", h.start()).await;
    let held_state = h.state("held", None);
    let wait = "seat state held";
    diag.wait_with(wait, &running, held_state).await;
    // Each request is a step of the loop, and each step looks at the drain.
    for step in 1..=2 {
        let what = format!("loop step {step} while finishing");
        check_loop_guarded(&mut h, &mut running, &diag, &what).await;
    }
    assert!(h.events("evt.bridge.drain").is_empty());
    drop(held);
    let after = "loop step after finishing lock released";
    check_loop_guarded(&mut h, &mut running, &diag, after).await;
    let has_drain = |hub: &MemoryHub| !messages(hub, "evt.bridge.drain").is_empty();
    let drained = h.p.hub.until(has_drain);
    let wait = "evt.bridge.drain after finishing lock released";
    diag.wait_with(wait, &running, drained).await;
    assert_eq!(h.events("evt.bridge.drain")[0].body["outcome"], "stopped");
    diag.wait("bridge stop", running.stop()).await.unwrap();
    h.check();
}

/// Both write the one drain record of their host.
#[tokio::test(start_paused = true)]
async fn two_bridges_answer_a_restart_hold_once() {
    let mut h = H::new(json!([])).await;
    let first = h.start().await;
    h.state("idle", None).await;
    let held = finishing(&h);
    let (busy, mut second) = beside(&mut h).await;
    h.change(rules(json!([restart()]))).await;
    h.state("held", None).await;
    h.check_loop(&mut second).await;
    assert!(h.events("evt.bridge.drain").is_empty());
    h.change(rules(json!([]))).await;
    h.p.hub
        .until(|hub| !messages(hub, "evt.bridge.drain").is_empty())
        .await;
    h.check_loop(&mut second).await;
    let drains = h.events("evt.bridge.drain");
    assert_eq!(drains.len(), 1);
    assert_eq!(drains[0].body["outcome"], "not-stopped");
    drop(held);
    busy.open();
    // A loop that ended would be an error here.
    second.stop().await.unwrap();
    first.stop().await.unwrap();
    h.check();
}

#[tokio::test(start_paused = true)]
async fn a_worker_bound_at_the_other_bridge_is_served_here_once_its_lock_is_free() {
    let mut w = W::new().await;
    let mut running = w.start().await;
    w.h.check_loop(&mut running).await;
    let held = has_seat(&w.h, "worker.impl.demo.12");
    let doc = json!({"seat":worker("impl"),"repo":"demo","issue":12,
        "bindings":[{"number":1,"host":PLAYED_HOST,"account":"login","model":"model-a",
            "step":"dec-impl-1","request":"r"}]});
    let bridge = w.h.p.connect(&w.h.p.identity("bridge"));
    bridge.doc_create(DOC, doc.clone()).await.unwrap();
    w.beats(1).await;
    w.h.check_loop(&mut running).await;
    assert!(w.seats("bound").is_empty());
    assert_eq!(w.h.doc(DOC).await, doc);
    drop(held);
    w.h.p.clock.advance(chrono::Duration::seconds(31));
    let bound = |m: &Message| m.body["state"] == "bound" && m.body["seat"] == json!(worker("impl"));
    w.h.p
        .hub
        .until(|hub| messages(hub, "evt.bridge.seat").iter().any(bound))
        .await;
    running.stop().await.unwrap();
    w.check();
}

/// The bind is written by the bridge that is asked. What it leaves to be said is said by
/// the one that has the worker.
#[cfg(feature = "integration")]
#[tokio::test(start_paused = true)]
async fn a_bind_without_the_lock_publishes_nothing_of_the_turn_that_it_ends() {
    let mut w = W::new().await;
    let (turn, mut doc) = running_worker(&w, false).await;
    // Its host is gone: no bind writes over a turn of the host that it binds to.
    doc["bindings"][0]["host"] = json!("third");
    // It prepared, so a bridge that has the worker states its start at once.
    doc["turn"]["prepared"] = json!({});
    let bridge = w.h.p.connect(&w.h.p.identity("bridge"));
    let at = bridge.doc_get(DOC).await.unwrap().unwrap().revision;
    bridge.doc_update(DOC, doc, at).await.unwrap();
    let held = has_seat(&w.h, "worker.impl.demo.12");
    let mut running = w.start().await;
    let mut over = here("impl", 2);
    over["over"] = json!(true);
    let reply = w.ask(over).await;
    assert_eq!(reply["state"], "done", "{reply}");
    w.h.check_loop(&mut running).await;
    let doc = w.h.doc(DOC).await;
    assert!(doc.get("turn").is_none());
    assert_eq!(doc["bindings"][1]["number"], 2);
    assert!(w.h.events("evt.bridge.turn").is_empty());
    assert!(w.seats("bound").is_empty());
    drop(held);
    w.h.p.clock.advance(chrono::Duration::seconds(31));
    w.h.p
        .hub
        .until(|hub| messages(hub, "evt.bridge.turn").len() == 2)
        .await;
    let turns = w.h.events("evt.bridge.turn");
    assert_eq!(turns[0].body["phase"], "started");
    assert_eq!(turns[1].body["outcome"], "displaced");
    assert!(turns.iter().all(|t| t.body["id"] == turn["id"]));
    running.stop().await.unwrap();
    w.check();
}

/// The other bridge read newer rules and wrote the hold that they have.
#[tokio::test(start_paused = true)]
async fn a_hold_of_newer_rules_is_not_answered_from_older_ones() {
    let mut h = H::new(json!([])).await;
    let now = kit::clock::utc_stamp(h.p.clock.now());
    let row = json!({"id":"drain-seven","body":{"hold":7,"rules":999_999,"host":PLAYED_HOST,
        "draining_since":now,"boot":now}});
    let key = format!("doc.bridge.drains.{PLAYED_HOST}");
    let bridge = h.p.connect(&h.p.identity("bridge"));
    bridge.doc_create(&key, json!({"7":row})).await.unwrap();
    let mut running = h.start().await;
    h.check_loop(&mut running).await;
    assert!(h.events("evt.bridge.drain").is_empty());
    assert!(h.doc(&key).await["7"]["body"].get("outcome").is_none());
    running.stop().await.unwrap();
    h.check();
}

/// Nothing here holds the desk's document, so its bridge can write a wait after the look
/// at it, and before the turn is written.
#[cfg(feature = "integration")]
#[tokio::test(start_paused = true)]
async fn a_turn_is_taken_back_where_the_other_bridges_desk_waits_on_its_tree_meanwhile() {
    for legacy in [false, true] {
        desk_wait_during_admission(legacy).await;
    }
}

#[cfg(feature = "integration")]
async fn desk_wait_during_admission(legacy: bool) {
    let mut w = W::new().await;
    let bridge = w.h.p.connect(&w.h.p.identity("bridge"));
    let desk = json!({"seat":{"kind":"control","name":"desk"},"serving":PLAYED_HOST,"asks":[]});
    let at = bridge.doc_create(SEAT, desk.clone()).await.unwrap();
    let _held = has_seat(&w.h, "desk");
    let mut running = w.start().await;
    w.bind("impl", 1).await;
    // A writer's turn with no round end would owe one, which runs alone after it.
    w.roles.answers(wrote(H1));
    let start = w.h.p.hub.gate(&format!("put:{DOC}"));
    let place = w.assign("raced").await;
    start.reached().await;
    let mut waits = desk.clone();
    waits["asks"] = if legacy {
        json!([legacy_build(&w.h.p, &desk["seat"]).await])
    } else {
        json!([{"id":"req-0104-7c1e","kind":"build","task":{"repo":"demo","issue":12}}])
    };
    let at = bridge.doc_update(SEAT, waits, at).await.unwrap();
    start.open();
    w.h.p
        .hub
        .until(|hub| {
            let writes = hub.writes();
            let mut of = writes.iter().filter(|w| w.name == DOC);
            of.any(|w| w.value.get("turn").is_some()) && of.any(|w| w.value.get("turn").is_none())
        })
        .await;
    // A beat looks at the desk again, and comes before the request that follows it.
    w.h.p.clock.advance(chrono::Duration::seconds(31));
    w.h.check_loop(&mut running).await;
    assert!(w.h.doc(DOC).await.get("turn").is_none());
    assert!(w.roles.runs().is_empty());
    assert!(w.h.events("evt.bridge.turn").is_empty());
    let note = bridge.doc_get("doc.bridge.note.raced").await.unwrap();
    assert!(note.is_none_or(|note| note.value.get("end").is_none()));
    // The wait is over, and the note runs.
    bridge.doc_update(SEAT, desk, at).await.unwrap();
    w.h.p.clock.advance(chrono::Duration::seconds(31));
    w.h.ack(&place).await;
    assert_eq!(w.roles.runs().len(), 1);
    running.stop().await.unwrap();
    w.check();
}

/// The bridge that has the worker clears it while the other one binds it again: the new
/// life waits until the clearing is stated.
#[tokio::test(start_paused = true)]
async fn a_bind_again_does_not_write_over_a_clearing_that_is_not_stated() {
    let mut w = W::new().await;
    let _held = has_seat(&w.h, "worker.impl.demo.12");
    let mut doc = json!({"seat":worker("impl"),"repo":"demo","issue":12,
        "bindings":[{"number":1,"host":PLAYED_HOST,"account":"login","model":"model-a",
            "step":"dec-impl-1","request":"r"}]});
    let bridge = w.h.p.connect(&w.h.p.identity("bridge"));
    let at = bridge.doc_create(DOC, doc.clone()).await.unwrap();
    let running = w.start().await;
    let save = w.h.p.hub.gate(&format!("put:{DOC}"));
    let coordinator = w.h.p.connect("coordinator");
    let until = w.h.p.clock.now() + chrono::Duration::seconds(600);
    let bind = Draft::new("req.bridge.bind", again(here("impl", 2)));
    let asked = tokio::spawn(async move { coordinator.request(bind, until).await });
    save.reached().await;
    doc["cleared"] = json!(true);
    let at = bridge.doc_update(DOC, doc.clone(), at).await.unwrap();
    save.open();
    // The bind is asked again at a beat, and the clearing is still not stated.
    w.beats(2).await;
    assert_eq!(w.h.doc(DOC).await, doc);
    doc["cleared_by"] = json!({"revision":at.0});
    bridge.doc_update(DOC, doc, at).await.unwrap();
    w.h.p.clock.advance(chrono::Duration::seconds(31));
    let Answer::Reply(reply) = asked.await.unwrap().unwrap() else {
        panic!("no answer")
    };
    assert_eq!(reply.body["state"], "done", "{}", reply.body);
    let doc = w.h.doc(DOC).await;
    assert_eq!(doc["bindings"][1]["number"], 2);
    assert!(doc.get("cleared").is_none());
    running.stop().await.unwrap();
    w.check();
}

/// The turn is written and its note is not claimed yet: a number made void at the other
/// bridge fences no note, so the turn starts.
#[tokio::test(start_paused = true)]
async fn a_void_number_leaves_a_turn_that_starts_at_the_other_bridge() {
    let mut w = W::new().await;
    let (_, mut doc) = running_worker(&w, false).await;
    doc["turn"]["notes"] = json!(["unclaimed"]);
    let bridge = w.h.p.connect(&w.h.p.identity("bridge"));
    let at = bridge.doc_get(DOC).await.unwrap().unwrap().revision;
    bridge.doc_update(DOC, doc.clone(), at).await.unwrap();
    let _held = has_seat(&w.h, "worker.impl.demo.12");
    let running = w.start().await;
    let void = json!({"worker":worker("impl"),"number":2,"host":PLAYED_HOST,"step":"dec-void",
        "void":true});
    let reply = w.ask(void).await;
    assert_eq!(reply["state"], "done", "{reply}");
    let note = bridge.doc_get("doc.bridge.note.unclaimed").await.unwrap();
    assert!(note.is_none());
    doc["voided"] = json!([2]);
    assert_eq!(w.h.doc(DOC).await, doc);
    running.stop().await.unwrap();
    w.check();
}

/// The lock of the task's tree, by the name that roles gives its claim.
fn tree_lock() -> String {
    format!("{PLAYED_HOST}=demo=12")
}

/// To free a claim the other bridge takes the lock that a role needs, so a turn would end
/// busy, and its note with it (hgl-ai#5032).
#[cfg(feature = "integration")]
#[tokio::test(start_paused = true)]
async fn a_note_waits_while_the_other_bridge_frees_a_claim_on_its_tree() {
    let mut w = W::new().await;
    let mut running = w.start().await;
    w.bind("impl", 1).await;
    let freeing = has_seat(&w.h, &tree_lock());
    let place = w.assign("waits").await;
    w.taken("waits").await;
    // A beat tries again, and comes before the request that follows it.
    w.beats(1).await;
    w.h.check_loop(&mut running).await;
    assert!(w.h.doc(DOC).await.get("turn").is_none());
    assert!(w.roles.runs().is_empty());
    let bridge = w.h.p.connect(&w.h.p.identity("bridge"));
    let note = bridge.doc_get("doc.bridge.note.waits").await.unwrap();
    assert!(note.is_none_or(|note| note.value.get("end").is_none()));
    drop(freeing);
    w.h.p.clock.advance(chrono::Duration::seconds(31));
    w.h.ack(&place).await;
    assert_eq!(w.roles.runs().len(), 1);
    running.stop().await.unwrap();
    w.check();
}

/// The other bridge frees no claim there meanwhile.
#[cfg(feature = "integration")]
#[tokio::test(start_paused = true)]
async fn a_turn_has_the_lock_of_its_tree_until_its_command_ends() {
    let mut w = W::new().await;
    let running = w.start().await;
    let (place, doc) = running_turn(&w).await;
    let file = format!("seats/{}.lock", tree_lock());
    let lock = std::fs::File::open(w.h.opts.data_dir.join(file)).unwrap();
    assert!(lock.try_lock().is_err());
    w.end_turn(&doc["turn"]["id"]).await;
    w.h.ack(&place).await;
    lock.try_lock().unwrap();
    running.stop().await.unwrap();
    w.check();
}

/// The first bridge with a worker's turn, which was told to stop, and the second one, which
/// serves beside it. Each is its stop and its end.
struct Rolled {
    first: Served,
    stop: oneshot::Sender<()>,
    second: Served,
    turn: Value,
    place: Place,
}

async fn rolled(w: &W) -> Rolled {
    let hub = || std::sync::Arc::new(w.h.p.hub.connect(&format!("bridge.{PLAYED_HOST}")));
    let (stop_first, first) = w.h.serve_on(hub());
    w.h.ups(1).await;
    let (place, doc) = running_turn(w).await;
    let (stop, second) = w.h.serve_on(hub());
    w.h.ups(2).await;
    stop_first.send(()).unwrap();
    // The standby takes the lock, and comes up again.
    w.h.ups(3).await;
    Rolled {
        first,
        stop,
        second,
        turn: doc["turn"]["id"].clone(),
        place,
    }
}

/// Step the clock one beat, until the bridge that runs the turn on the note at `place` has
/// kept that note, and `other` holds too.
async fn beat_of(w: &W, place: &Place, other: impl Fn(&MemoryHub) -> bool) {
    let kept = w.h.p.hub.progress_count(place);
    w.h.p.clock.advance(chrono::Duration::seconds(31));
    let beaten = |hub: &MemoryHub| hub.progress_count(place) > kept && other(hub);
    w.h.p.hub.until(beaten).await;
}

fn leases(hub: &MemoryHub) -> usize {
    hub.writes().iter().filter(|w| w.name == SEAT).count()
}

/// The same for both bridges: the new one refreshes the lease of the desk.
async fn beat_both(w: &W, place: &Place) {
    let seen = leases(&w.h.p.hub);
    beat_of(w, place, |hub| leases(hub) > seen).await;
}

/// The same for the new one alone.
async fn beat_desk(w: &W) {
    let seen = leases(&w.h.p.hub);
    w.h.p.clock.advance(chrono::Duration::seconds(31));
    w.h.p.hub.until(|hub| leases(hub) > seen).await;
}

/// The old bridge ends its turn as if nobody had told it to stop. A request about that turn
/// comes to the new one, which has the other seats meanwhile.
#[cfg(feature = "integration")]
#[tokio::test(start_paused = true)]
async fn a_bridge_told_to_stop_ends_its_turn_beside_the_next_one() {
    let mut w = W::new().await;
    w.roles.answer(2, quiet());
    w.roles.answer(3, quiet());
    let r = rolled(&w).await;
    let own = w.h.send("own").await;
    w.h.ack(&own).await;
    let next = w.assign("next").await;
    // Several leases long. The old one keeps its worker, and the note waits.
    for _ in 0..6 {
        beat_both(&w, &r.place).await;
    }
    assert!(!r.first.is_finished());
    assert_eq!(notes_of(&w.roles.runs()), ["long", "own"]);
    assert_eq!(w.h.doc(DOC).await["turn"]["id"], r.turn);
    w.end_turn(&r.turn).await;
    w.h.ack(&r.place).await;
    r.first.await.unwrap().unwrap();
    let ended = w.turns("ended");
    let ended = ended.iter().find(|t| t.body["id"] == r.turn).unwrap();
    assert_eq!(ended.body["outcome"], "clean", "{}", ended.body);
    w.h.p.clock.advance(chrono::Duration::seconds(31));
    w.h.ack(&next).await;
    assert_eq!(notes_of(&w.roles.runs()), ["long", "own", "next"]);
    assert!(w.turns("failed").is_empty());
    r.stop.send(()).unwrap();
    r.second.await.unwrap().unwrap();
    w.check();
}

/// The host may restart only once neither bridge has a turn.
#[cfg(feature = "integration")]
#[tokio::test(start_paused = true)]
async fn a_restart_hold_in_a_handover_gets_one_stopped_after_both_are_done() {
    let mut w = W::new().await;
    let r = rolled(&w).await;
    let mut held = worker_rules();
    held["dispatch_hold"]["holds"] = json!([restart()]);
    w.h.change(held).await;
    w.h.p
        .hub
        .until(|hub| {
            let states = messages(hub, "evt.bridge.seat");
            states.iter().any(|m| m.body["state"] == "held")
        })
        .await;
    for _ in 0..2 {
        beat_both(&w, &r.place).await;
    }
    assert!(w.h.events("evt.bridge.drain").is_empty());
    w.end_turn(&r.turn).await;
    w.h.ack(&r.place).await;
    r.first.await.unwrap().unwrap();
    w.h.p.clock.advance(chrono::Duration::seconds(31));
    w.h.p
        .hub
        .until(|hub| !messages(hub, "evt.bridge.drain").is_empty())
        .await;
    w.beats(1).await;
    let drains = w.h.events("evt.bridge.drain");
    assert_eq!(drains.len(), 1);
    assert_eq!(drains[0].body["outcome"], "stopped");
    r.stop.send(()).unwrap();
    r.second.await.unwrap().unwrap();
    w.check();
}

/// The stop comes while the seat loop is at a note, which could start a turn in that step.
/// Nor does the service take a request any more, which that loop would not answer.
#[cfg(feature = "integration")]
#[tokio::test(start_paused = true)]
async fn a_stop_during_a_step_starts_no_turn_and_takes_no_request() {
    let mut h = H::new(json!([])).await;
    let hub = h.p.connect(&h.p.identity("bridge"));
    let (stop, served) = h.serve_on(hub.clone());
    h.p.hub
        .until(|hub| messages(hub, "evt.bridge.account").len() == 2)
        .await;
    h.state("idle", None).await;
    let step = h.p.hub.gate("get:doc.bridge.note.one");
    let place = h.send("one").await;
    step.reached().await;
    stop.send(()).unwrap();
    let gone = json!({"turn":"gone","decision":{"action":"end"},"reason":"cancel"});
    let asked = h.p.ask("bridge", "run", gone).unwrap();
    // Its standby cannot serve before the step is over.
    let (stop_next, next) = h.serve_on(hub);
    h.ups(2).await;
    assert!(h.p.reply(&asked).is_none());
    step.open();
    served.await.unwrap().unwrap();
    assert!(h.events("evt.bridge.turn").is_empty());
    let returned = |e: &Ev| matches!(e, Ev::Nak(_));
    assert!(h.p.hub.events(&place).iter().any(returned));
    // The next one answers, once the hub gives again what its standby returned.
    h.ups(3).await;
    h.p.clock.advance(chrono::Duration::seconds(1));
    h.p.hub.until(|_| h.p.reply(&asked).is_some()).await;
    assert_eq!(h.p.reply(&asked).unwrap().body["state"], "done");
    stop_next.send(()).unwrap();
    next.await.unwrap().unwrap();
    h.check();
}

/// The new bridge read the login before the old one's turn spent its allowance.
#[cfg(feature = "integration")]
#[tokio::test(start_paused = true)]
async fn a_last_turn_that_spends_the_allowance_holds_the_next_bridges_notes() {
    let mut w = W::new().await;
    let mut spent = wrote(H1);
    spent["outcome"] = json!("quota");
    spent["why"] = json!("allowance spent");
    spent["run"]["result_ok"] = json!(false);
    w.roles.answer(1, spent);
    w.roles.answer(2, quiet());
    let r = rolled(&w).await;
    // It has its reading, which allows a turn.
    let own = w.h.send("own").await;
    w.h.ack(&own).await;
    w.end_turn(&r.turn).await;
    w.h.ack(&r.place).await;
    r.first.await.unwrap().unwrap();
    // Every later reading here has figures from before that turn.
    let late = w.h.send("late").await;
    w.h.state("limited", None).await;
    beat_desk(&w).await;
    beat_desk(&w).await;
    assert!(!w.h.p.hub.events(&late).contains(&Ev::Ack));
    assert_eq!(notes_of(&w.roles.runs()), ["long", "own"]);
    r.stop.send(()).unwrap();
    r.second.await.unwrap().unwrap();
    w.check();
}

/// The old bridge tells of a spent allowance while the new one is at the note that would
/// start a turn. That step ends in no turn, though the loop has not heard yet.
#[cfg(feature = "integration")]
#[tokio::test(start_paused = true)]
async fn an_allowance_spent_during_an_admission_starts_no_turn() {
    for desk in [true, false] {
        let mut w = W::new().await;
        w.roles.answers(quiet());
        let mut running = w.start().await;
        w.bind("impl", 1).await;
        w.h.p
            .hub
            .until(|hub| messages(hub, "evt.bridge.account").len() == 2)
            .await;
        w.h.check_loop(&mut running).await;
        let step = w.h.p.hub.gate("get:doc.bridge.note.late");
        let place = if desk {
            w.h.send("late").await
        } else {
            w.assign("late").await
        };
        step.reached().await;
        let at = kit::clock::utc_stamp(w.h.p.clock.now());
        let told = json!({"login":{"ended_at":at,"ran_out_at":at}});
        let old = w.h.p.connect(&w.h.p.identity("bridge"));
        let name = format!("doc.bridge.last-turns.{PLAYED_HOST}");
        old.doc_create(&name, told).await.unwrap();
        step.open();
        w.h.state("limited", None).await;
        w.h.check_loop(&mut running).await;
        assert!(w.h.events("evt.bridge.turn").is_empty(), "{desk}");
        assert!(w.roles.runs().is_empty(), "{desk}");
        assert!(!w.h.p.hub.events(&place).contains(&Ev::Ack), "{desk}");
        let doc = w.h.doc(if desk { SEAT } else { DOC }).await;
        assert!(doc.get("turn").is_none(), "{doc}");
        running.stop().await.unwrap();
        w.check();
    }
}

/// A bind gives the worker another login while its last turn still ends. That turn spent
/// the one that it ran under.
#[cfg(feature = "integration")]
#[tokio::test(start_paused = true)]
async fn a_displaced_last_turn_tells_of_the_login_that_it_ran_under() {
    let mut w = W::new().await;
    let mut spent = wrote(H1);
    spent["outcome"] = json!("quota");
    spent["why"] = json!("allowance spent");
    spent["run"]["result_ok"] = json!(false);
    w.roles.answer(1, spent);
    let r = rolled(&w).await;
    let (other, _theirs) = w.second().await;
    let mut over = there("impl", 2);
    over["over"] = json!(true);
    let reply = w.ask(over).await;
    assert_eq!(reply["state"], "done", "{reply}");
    r.first.await.unwrap().unwrap();
    let told =
        w.h.doc(&format!("doc.bridge.last-turns.{PLAYED_HOST}"))
            .await;
    assert!(told["login"]["ran_out_at"].is_string(), "{told}");
    assert!(told.get("other").is_none(), "{told}");
    r.stop.send(()).unwrap();
    r.second.await.unwrap().unwrap();
    other.stop().await.unwrap();
    w.check();
}

/// A stop waits an outage out while a turn runs. The second one does not, and that is no
/// failure either.
#[cfg(feature = "integration")]
#[tokio::test(start_paused = true)]
async fn a_second_stop_in_an_outage_ends_a_bridge_with_a_turn_well() {
    let w = W::new().await;
    let hub = w.h.p.hub.connect(&format!("bridge.{PLAYED_HOST}"));
    let hub = Away::over(std::sync::Arc::new(hub), false);
    let (signal, signals) = tokio::sync::mpsc::unbounded_channel();
    let next = |mut signals: tokio::sync::mpsc::UnboundedReceiver<()>| async move {
        signals.recv().await.map(|()| ((), signals))
    };
    let mut served = tokio::spawn(Bridge::serve_signals(
        std::sync::Arc::new(hub.clone()),
        w.h.opts.clone(),
        w.h.p.clock.now(),
        None,
        futures::stream::unfold(signals, next),
    ));
    w.h.ups(1).await;
    running_turn(&w).await;
    hub.at(|point, value| point == SEAT && value.is_object());
    w.h.p.clock.advance(chrono::Duration::seconds(31));
    // The loop is at the desk's lease, and has not heard of the stop.
    hub.fails(1).await;
    signal.send(()).unwrap();
    tokio::select! {
        ended = &mut served => panic!("the turn was not waited for: {ended:?}"),
        () = hub.stays(&w.h, 20) => {}
    }
    signal.send(()).unwrap();
    tokio::select! {
        ended = served => ended.unwrap().unwrap(),
        () = hub.stays(&w.h, 20) => panic!("the second stop waited for the hub"),
    }
}

/// Another bridge still ends its turns, so this one keeps `bridge.lock` as long as its own
/// turn runs, and lets go of its idle seats all the same.
#[cfg(feature = "integration")]
#[tokio::test(start_paused = true)]
async fn a_bridge_told_to_stop_beside_a_finishing_one_keeps_its_lock() {
    let w = W::new().await;
    let _finishing = finishing(&w.h);
    let hub = std::sync::Arc::new(w.h.p.hub.connect(&format!("bridge.{PLAYED_HOST}")));
    let (stop, served) = w.h.serve_on(hub);
    w.h.ups(1).await;
    let (place, _) = running_turn(&w).await;
    stop.send(()).unwrap();
    for _ in 0..3 {
        beat_of(&w, &place, |_| true).await;
    }
    let free = |file: &str| {
        let file = std::fs::File::open(w.h.opts.data_dir.join(file)).unwrap();
        let free = file.try_lock().is_ok();
        if free {
            let _ = file.unlock();
        }
        free
    };
    assert!(!free("bridge.lock"));
    assert!(!free("seats/worker.impl.demo.12.lock"));
    assert!(free("seats/desk.lock"));
    served.abort();
}
