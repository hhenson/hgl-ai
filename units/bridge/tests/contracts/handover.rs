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
        let seat_lock = if seat_free(&self.data_dir, "desk") {
            "free"
        } else {
            "locked"
        };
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

/// Whether no bridge has the seat, by its byte of the file that all seats share. Two
/// versions of the bridge meet there, so its place is written out here once more.
pub(crate) fn seat_free(data: &Path, name: &str) -> bool {
    use sha2::Digest as _;
    use std::os::fd::AsRawFd as _;
    let mut open = OpenOptions::new();
    let open = open.read(true).write(true).create(true).truncate(false);
    let file = open.open(data.join("bridge.seats")).unwrap();
    let hash = sha2::Sha256::digest(name);
    // SAFETY: `flock` is plain integers, and fcntl(2) is given a descriptor and a range
    // that both outlive the call.
    unsafe {
        let mut range: libc::flock = std::mem::zeroed();
        range.l_type = libc::F_WRLCK as _;
        range.l_whence = libc::SEEK_SET as _;
        range.l_start = (u64::from_be_bytes(hash[..8].try_into().unwrap()) >> 2) as _;
        range.l_len = 1;
        let asked = libc::fcntl(
            file.as_raw_fd(),
            libc::F_OFD_GETLK,
            std::ptr::from_mut(&mut range),
        );
        assert_eq!(asked, 0, "{}", std::io::Error::last_os_error());
        range.l_type == libc::F_UNLCK as libc::c_short
    }
}

/// The lock of a seat, as another bridge of this host has it whose version knows only the
/// seat's own file. That of a tree, as any other bridge has it.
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

crate::integration_items!("tests_contracts_handover.rs");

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

/// The first bridge with a worker's turn, which was told to stop, and the second one, which
/// serves beside it. Each is its stop and its end.
struct Rolled {
    first: Served,
    stop: oneshot::Sender<()>,
    second: Served,
    turn: Value,
    place: Place,
}

/// The lock files of seats and trees that this process has open.
#[cfg(target_os = "linux")]
fn open_locks(data: &Path) -> Vec<String> {
    let seats = data.canonicalize().unwrap().join("seats");
    let open = std::fs::read_dir("/proc/self/fd").unwrap();
    let open = open.filter_map(|fd| std::fs::read_link(fd.ok()?.path()).ok());
    let open = open.filter(|path| path.parent() == Some(&seats));
    open.map(|path| path.file_name().unwrap().to_string_lossy().into_owned())
        .collect()
}

/// It has its seat all the same (hgl-ai#8045).
#[cfg(target_os = "linux")]
#[tokio::test(start_paused = true)]
async fn a_worker_that_waits_keeps_no_lock_file_open() {
    let mut w = W::new().await;
    let running = w.start().await;
    let (place, doc) = running_turn(&w).await;
    let data = w.h.opts.data_dir.clone();
    let name = "worker.impl.demo.12";
    let mut open = open_locks(&data);
    open.sort();
    let of_turn = [".lock", ".turns.lock", "=write.user.lock"];
    assert_eq!(open, of_turn.map(|end| format!("{}{end}", tree_lock())));
    assert!(!seat_free(&data, name));
    w.end_turn(&doc["turn"]["id"]).await;
    w.h.ack(&place).await;
    assert!(open_locks(&data).is_empty());
    assert!(!seat_free(&data, name));
    running.stop().await.unwrap();
    assert!(seat_free(&data, name));
    w.check();
}

/// The note comes while two bridges are up, and then once the first has ended.
#[tokio::test(start_paused = true)]
async fn a_worker_that_waits_is_woken_by_the_bridge_that_has_it() {
    let mut w = W::new().await;
    let first = w.start().await;
    w.bind("impl", 1).await;
    let second = w.start().await;
    w.beats(1).await;
    let place = w.assign("beside").await;
    w.h.ack(&place).await;
    // A round end that a turn owes runs without a note.
    let notes = |w: &W| {
        let mut notes = notes_of(&w.roles.runs());
        notes.retain(|note| !note.is_null());
        notes
    };
    assert_eq!(notes(&w), ["beside"]);
    first.stop().await.unwrap();
    let place = w.assign("after").await;
    w.h.p.clock.advance(chrono::Duration::seconds(31));
    w.h.ack(&place).await;
    assert_eq!(notes(&w), ["beside", "after"]);
    second.stop().await.unwrap();
    w.check();
}

/// The next one may be of an older version, as where a release is taken back: that one
/// looks at a seat's own file alone.
#[tokio::test(start_paused = true)]
async fn a_bridge_that_leaves_has_the_own_file_of_a_seat_with_a_turn() {
    let mut w = W::new().await;
    let r = rolled(&w).await;
    let file = |name: &str| w.h.opts.data_dir.join(format!("seats/{name}.lock"));
    assert_eq!(probe_lock(&file("worker.impl.demo.12")), "locked");
    assert_eq!(probe_lock(&file(&tree_lock())), "locked");
    w.end_turn(&r.turn).await;
    w.h.ack(&r.place).await;
    r.first.await.unwrap().unwrap();
    assert_eq!(probe_lock(&file("worker.impl.demo.12")), "free");
    r.stop.send(()).unwrap();
    r.second.await.unwrap().unwrap();
    w.check();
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
