//! Two testers of one root in a roll, with no program run: `Lane::play` stands for the
//! preparation and the steps of a run.
use super::*;
use crate::examples::{Examples, example, message};
use crate::live;
use futures::channel::mpsc::UnboundedSender;
use hgl_ai_kit::{Revisions, testing::player::Player};
use tokio::sync::{Notify, mpsc};

const HOST: &str = "test-a";
const ROW: &str = "doc.tester.resources.test-a";
const LEASE: &str = "doc.tester.standby.test-a";
const RUN: &str = "20261220-020200-cd0000";

struct Site {
    _e: Examples,
    p: Player,
    h: Bus,
    dir: tempfile::TempDir,
    resources: Value,
}

/// One `serve` and the runs that it has begun, each of which waits for `go`.
struct Slot {
    stop: UnboundedSender<()>,
    begun: mpsc::UnboundedReceiver<String>,
    go: Arc<Notify>,
    served: tokio::task::JoinHandle<Result<()>>,
}

impl Slot {
    fn stop(&self) {
        self.stop.unbounded_send(()).unwrap();
    }
    async fn end(self) {
        self.served.await.unwrap().unwrap();
    }
}

impl Site {
    fn new(resources: Value) -> Self {
        let e = Examples::new();
        let p = Player::new(&e.roots()).unwrap();
        let h = p.connect("tester");
        let dir = tempfile::tempdir().unwrap();
        Self {
            _e: e,
            p,
            h,
            dir,
            resources,
        }
    }
    fn lane(&self) -> Lane {
        let cfg = json!({"host":HOST,"root":self.dir.path(),"resources":self.resources});
        let mut lane = Lane::new(serde_json::from_value(cfg).unwrap()).unwrap();
        lane.here = crate::config::Peer {
            platform: "linux".into(),
            arch: "x86_64".into(),
        };
        lane
    }
    fn slot(&self) -> Slot {
        let (stop, stops) = futures::channel::mpsc::unbounded();
        let (begin, begun) = mpsc::unbounded_channel();
        let go = Arc::new(Notify::new());
        let pass = example(&self.p, "doc.tester.run.v2", "ready-worker.json");
        let wait = go.clone();
        let play: lane::Play = Arc::new(move |r| {
            begin.send(r["build"].as_str().unwrap().to_owned()).unwrap();
            let (wait, mut summary) = (wait.clone(), pass.clone());
            summary["id"] = r["id"].clone();
            Box::pin(async move {
                wait.notified().await;
                Ok(serde_json::from_value(summary)?)
            })
        });
        let lane = self.lane();
        *lane.play.lock().unwrap() = Some(play);
        let cfg = json!({"host":HOST,"root":self.dir.path()});
        let cfg = serde_json::from_value(cfg).unwrap();
        let served = crate::cli::serve_lane(self.h.clone(), cfg, stops, |_| Ok(lane));
        let served = tokio::spawn(async move { served.await.map(drop) });
        Slot {
            stop,
            begun,
            go,
            served,
        }
    }
    /// A slot that waits for `tester.lock` and has said so.
    async fn standby(&self) -> Slot {
        let mut lease = self.watch(LEASE).await;
        let slot = self.slot();
        until(&mut lease, |r| r["standby_pid"].is_number()).await;
        slot
    }
    /// A Ready build of the issue `n` has passed. Its ID.
    async fn build(&mut self, n: u64) -> String {
        let id = format!("20261220-02010{n}-ab0000");
        let ask = format!("ask-{n}");
        let mut doc = example(&self.p, "doc.builder.build.v2", "ready-worker.json");
        doc["id"] = id.clone().into();
        doc["notify_parts"]["issue"] = n.into();
        let request = &mut doc["asked"]["request"];
        request["env"]["id"] = ask.clone().into();
        request["env"]["about"]["issue"] = n.into();
        request["env"]["seat_parts"]["issue"] = n.into();
        request["body"]["id"] = id.clone().into();
        request["body"]["issue"] = n.into();
        let builder = self.p.connect("builder");
        let name = format!("{}{id}", lane::BUILDS);
        builder.doc_create(&name, doc).await.unwrap();
        let mut built = example(&self.p, "evt.builder.built.v2", "ready-worker.json");
        built["env"]["id"] = format!("built-{n}").into();
        built["env"]["about"]["issue"] = n.into();
        built["env"]["about"]["ask"] = ask.into();
        built["body"]["id"] = id.clone().into();
        built["body"]["notify_parts"]["issue"] = n.into();
        self.p.give_raw("evt.builder.built.v2", &built).unwrap();
        id
    }
    async fn watch(&self, name: &str) -> Revisions {
        self.h.doc_watch(name).await.unwrap()
    }
    async fn run_of(&self, build: &str) -> Value {
        let runs = records(self.h.as_ref()).await.unwrap();
        runs.into_iter().find(|r| r["build"] == *build).unwrap()
    }
    fn sent(&self, kind: &str) -> usize {
        let stored = self.p.hub.stored();
        let kinds = stored.iter().filter_map(|s| s.decode().ok());
        kinds.filter(|m| m.env.kind == kind).count()
    }
    fn lock_is_free(&self) -> bool {
        let path = self.dir.path().join("tester.lock");
        crate::lock::FileLock::try_lock(&path).unwrap().is_some()
    }
    /// A run of issue 7 that an earlier tester has begun, and its file.
    async fn former(&self, earlier: &Lane) -> live::Run {
        let ready = example(&self.p, "doc.tester.run.v2", "ready-worker.json");
        let mut run = plan::repeat(self.h.as_ref(), HOST, RUN, &ready);
        run["about"] = json!({"repo":"demo","issue":7});
        run["status"] = "running".into();
        run["taking"] = true.into();
        run["sent_start"] = true.into();
        earlier.take(&run).unwrap();
        self.h.doc_create(&key(RUN), run).await.unwrap();
        earlier.live.register(RUN, 1).unwrap()
    }
}

/// A command of `lane` that was not yet allowed to run its test, and the file of its cap.
fn command(lane: &Lane) -> (crate::exec::record::Held, std::path::PathBuf) {
    use crate::exec::record::{Container, Record};
    let record = Record {
        nonce: crate::exec::launch::new_nonce().unwrap(),
        what: "step".into(),
        owner: std::process::id(),
        container: Container::CapSetup,
        roots: vec![],
        boot: None,
    };
    let held = lane.launcher.records().unwrap().create(record).unwrap();
    let cap = held.evidence();
    (held, cap)
}

async fn until(rows: &mut Revisions, is: impl Fn(&Value) -> bool) -> Value {
    loop {
        let doc = rows.next().await.unwrap().unwrap();
        if is(&doc.value) {
            return doc.value;
        }
    }
}

/// Two places, and a pool that counts the steps of both testers. The old one has its stop
/// and still runs `a`. The new one has begun `b`.
struct Roll {
    site: Site,
    old: Slot,
    new: Slot,
    a: String,
    b: String,
}

impl Roll {
    async fn begun() -> Self {
        let mut site = Site::new(json!({"slots":2,"concurrency":1}));
        let mut old = site.slot();
        let a = site.build(1).await;
        assert_eq!(old.begun.recv().await.unwrap(), a);
        let mut new = site.standby().await;
        old.stop();
        let b = site.build(2).await;
        assert_eq!(new.begun.recv().await.unwrap(), b);
        assert!(!old.served.is_finished());
        Self {
            site,
            old,
            new,
            a,
            b,
        }
    }
}

#[tokio::test(start_paused = true)]
async fn a_new_tester_starts_a_run_while_the_old_one_finishes_its_own() {
    let Roll {
        mut site,
        old,
        mut new,
        a,
        b,
    } = Roll::begun().await;
    let (first, second) = (site.run_of(&a).await, site.run_of(&b).await);
    assert_eq!(first["status"], "running", "{first}");
    let mut row = site.watch(ROW).await;
    let both = until(&mut row, |r| r["used"] == 2 && r["draining"] == false).await;
    let ids = both["running"].as_array().unwrap();
    assert!(ids.contains(&first["id"]) && ids.contains(&second["id"]));

    // A third run waits for the place that the old tester still has.
    let c = site.build(3).await;
    until(&mut row, |r| r["waiting"] == 1).await;
    assert_eq!(site.run_of(&c).await["status"], "queued");
    assert!(new.begun.try_recv().is_err());
    old.go.notify_one();
    old.end().await;
    assert_eq!(site.run_of(&a).await["published"], true);
    assert_eq!(new.begun.recv().await.unwrap(), c);

    // Both wait by now, or the one left takes the word that is kept for it.
    new.go.notify_one();
    until(&mut row, |r| r["used"] == 1).await;
    new.go.notify_one();
    new.stop();
    new.end().await;
    assert_eq!(site.sent("evt.tester.verdict"), 3);
    assert_eq!(site.sent("evt.tester.not_run"), 0);
}

#[tokio::test(start_paused = true)]
async fn with_one_place_the_next_run_waits_for_the_old_testers() {
    let mut site = Site::new(json!({"slots":1,"short_slots":0}));
    let mut old = site.slot();
    let a = site.build(1).await;
    old.begun.recv().await.unwrap();
    let mut new = site.standby().await;
    let mut row = site.watch(ROW).await;
    old.stop();
    // The new tester's row, with the old one's run.
    let shown = until(&mut row, |r| r["draining"] == true).await;
    assert_eq!(shown["used"], 1);
    until(&mut row, |r| r["draining"] == false && r["used"] == 1).await;
    let b = site.build(2).await;
    until(&mut row, |r| r["waiting"] == 1).await;
    assert!(new.begun.try_recv().is_err());
    old.go.notify_one();
    assert_eq!(new.begun.recv().await.unwrap(), b);
    old.end().await;
    assert_eq!(site.run_of(&a).await["status"], "pass");
    new.stop();
    new.go.notify_one();
    new.end().await;
    assert_eq!(site.sent("evt.tester.verdict"), 2);
}

/// The lease of a tester that can have the lock of one like `lane`.
fn lease(site: &Site, lane: &Lane) -> Value {
    let end = site.h.clock().now() + chrono::Duration::hours(1);
    let pid = std::process::id();
    json!({"standby_pid":pid,"slot_pid":pid,"standby_until":utc_stamp(end),
        "beside":lane.beside()})
}

/// An older standby, one with other settings, one that waited for another tester, one that
/// was killed, one beside an older one, and a host whose places count one tester alone.
#[tokio::test(start_paused = true)]
async fn the_lock_stays_where_the_next_tester_cannot_work_beside_this_one() {
    let pool = json!({"slots":2,"concurrency":1});
    let later = "20991231T000000Z";
    for (resources, change) in [
        (&pool, json!({"beside":null})),
        (&pool, json!({"beside":"1 pool=false scratch=none"})),
        (&pool, json!({"slot_pid":1})),
        // No system gives such an ID.
        (&pool, json!({"standby_pid":i32::MAX})),
        (&pool, json!({"other_until":later})),
        (&json!({"slots":2}), json!({})),
    ] {
        let mut site = Site::new(resources.clone());
        let mut old = site.slot();
        site.build(1).await;
        old.begun.recv().await.unwrap();
        let mut lease = lease(&site, &site.lane());
        let change = change.as_object().unwrap().clone();
        lease.as_object_mut().unwrap().extend(change);
        site.h.doc_create(LEASE, lease).await.unwrap();
        let mut row = site.watch(ROW).await;
        old.stop();
        until(&mut row, |r| r["draining"] == true).await;
        // The run ends first, and only then the lock is free.
        assert!(!site.lock_is_free());
        assert!(!old.served.is_finished());
        old.go.notify_one();
        old.end().await;
        assert!(site.lock_is_free());
        assert_eq!(site.sent("evt.tester.verdict"), 1);
    }
}

/// The cleanup between the two looks can take long.
#[tokio::test(start_paused = true)]
async fn a_standby_that_went_during_the_cleanup_does_not_get_the_lock() {
    let site = Site::new(json!({"slots":2,"concurrency":1}));
    let h = site.h.as_ref();
    let w = Worker::new(site.lane());
    let fit = lease(&site, &w.lane);
    let first = h.doc_create(LEASE, fit.clone()).await.unwrap();
    w.quiesce();
    w.can_hand_over(h).await;
    w.hand_over().await;
    let mut older = fit.clone();
    older["beside"] = Value::Null;
    let older = h.doc_update(LEASE, older, first).await.unwrap();
    {
        let give_up = w.give_up(h);
        tokio::pin!(give_up);
        assert!(futures::poll!(&mut give_up).is_pending());
        assert!(*w.reports.lock().await);
        h.doc_update(LEASE, fit, older).await.unwrap();
        give_up.await;
    }
    assert!(!*w.reports.lock().await);
    w.shutdown().await;
}

#[tokio::test(start_paused = true)]
async fn a_lease_says_how_long_an_older_standby_may_still_wait() {
    let site = Site::new(json!({"slots":2,"concurrency":1}));
    let h = site.h.as_ref();
    let row = json!({"slot_pid":std::process::id()});
    h.doc_create(ROW, row).await.unwrap();
    let end = h.clock().now() + chrono::Duration::seconds(30);
    let end = utc_stamp(end);
    let older = json!({"standby_pid":1,"standby_until":end});
    h.doc_create(LEASE, older).await.unwrap();
    let lane = site.lane();
    for _ in 0..2 {
        // It stays through a refresh of its own.
        resources::standby(h, &lane, true).await.unwrap();
        let lease = h.doc_get(LEASE).await.unwrap().unwrap().value;
        assert_eq!(lease["other_until"], end);
        assert!(!resources::succeeds(h, &lane).await.unwrap());
    }
    site.p.clock.advance(chrono::Duration::seconds(30));
    resources::standby(h, &lane, true).await.unwrap();
    assert!(resources::succeeds(h, &lane).await.unwrap());
}

/// Without that, the next tester could start with other settings beside the first run.
#[tokio::test(start_paused = true)]
async fn an_idle_tester_keeps_the_lock_while_an_earlier_one_has_a_run() {
    let Roll {
        site, old, new, a, ..
    } = Roll::begun().await;
    let mut row = site.watch(ROW).await;
    new.go.notify_one();
    until(&mut row, |r| r["used"] == 1).await;
    new.stop();
    until(&mut row, |r| r["draining"] == true).await;
    assert!(!site.lock_is_free() && !new.served.is_finished());
    assert_eq!(site.run_of(&a).await["status"], "running");
    old.go.notify_one();
    old.end().await;
    new.end().await;
    assert!(site.lock_is_free());
    assert_eq!(site.sent("evt.tester.verdict"), 2);
}

/// The tester between was killed, so `tester.lock` is free.
#[tokio::test(start_paused = true)]
async fn a_tester_with_other_settings_starts_only_after_the_run_of_an_earlier_one() {
    let mut site = Site::new(json!({}));
    let earlier = site.lane();
    let held = site.former(&earlier).await;
    site.resources = json!({"slots":2,"concurrency":1});
    let mut new = site.slot();
    site.p.hub.until(|_| site.sent("evt.tester.up") == 1).await;
    let b = site.build(1).await;
    assert!(new.begun.try_recv().is_err());
    let before = get(site.h.as_ref(), RUN).await.unwrap().value;
    assert_eq!(before["status"], "running");
    assert!(!site.lock_is_free());
    drop(held);
    assert_eq!(new.begun.recv().await.unwrap(), b);
    let former = get(site.h.as_ref(), RUN).await.unwrap().value;
    assert_eq!(former["reason"], "tester restarted");
    new.stop();
    new.go.notify_one();
    new.end().await;
}

#[tokio::test(start_paused = true)]
async fn a_second_stop_ends_the_runs_of_a_tester_that_gave_the_lock_up() {
    let Roll {
        site, old, new, a, ..
    } = Roll::begun().await;
    old.stop();
    // What stands for the steps here does not see a cancel. The result says it was.
    old.go.notify_one();
    old.end().await;
    let ended = site.run_of(&a).await;
    assert_eq!(ended["status"], "not-run", "{ended}");
    assert_eq!(ended["published"], true);
    new.stop();
    new.go.notify_one();
    new.end().await;
}

#[tokio::test(start_paused = true)]
async fn a_run_of_an_earlier_tester_is_left_alone_until_that_lets_it_go() {
    let site = Site::new(json!({}));
    let h = site.h.as_ref();
    let earlier = site.lane();
    let held = site.former(&earlier).await;
    let (command, cap) = command(&earlier);
    let before = get(h, RUN).await.unwrap().revision;
    let w = Worker::new(site.lane());
    w.start(site.h.clone()).await.unwrap();
    w.finish_discovery().await;
    assert_eq!(get(h, RUN).await.unwrap().revision, before);
    assert_eq!(w.line.borrow().running(), [RUN]);
    let records = earlier.launcher.records().unwrap();
    assert_eq!(records.live().unwrap(), 1);
    assert!(!w.lane.launcher.fenced());

    // Neither `end` nor a repair of its result is for this tester.
    let refused = w.end(h, RUN).await.unwrap_err().to_string();
    assert!(refused.starts_with("the tester that this one replaced"));
    w.recover(h, RUN).await.unwrap();
    w.complete(h, RUN).await.unwrap();
    assert_eq!(get(h, RUN).await.unwrap().revision, before);

    // That tester is killed: its run ends as after any crash.
    let mut rows = site.watch(&key(RUN)).await;
    std::fs::write(&cap, b"").unwrap();
    drop((command, held));
    let ended = until(&mut rows, |r| r["published"] == true).await;
    assert_eq!(ended["status"], "not-run");
    assert_eq!(ended["reason"], "tester restarted");
    assert!(w.line.borrow().running().is_empty());
    assert!(!cap.exists() && !w.lane.launcher.fenced());
    w.shutdown().await;
}

#[tokio::test(start_paused = true)]
async fn a_command_that_may_still_run_keeps_the_place_and_the_claim() {
    let site = Site::new(json!({}));
    let earlier = site.lane();
    let held = site.former(&earlier).await;
    let (command, _) = command(&earlier);
    let w = Worker::new(site.lane());
    w.start(site.h.clone()).await.unwrap();
    // Without the file of its cap nothing proves that it has ended.
    drop((command, held));
    join_retries(&w.retries).await;
    assert!(w.lane.launcher.fenced());
    assert_eq!(w.line.borrow().running(), [RUN]);
    let run = get(site.h.as_ref(), RUN).await.unwrap().value;
    assert_eq!(run["status"], "running");
    w.shutdown().await;
}

#[tokio::test(start_paused = true)]
async fn a_closed_task_keeps_the_output_of_a_run_that_an_earlier_tester_has() {
    let site = Site::new(json!({}));
    let h = site.h.as_ref();
    let earlier = site.lane();
    let held = site.former(&earlier).await;
    let w = Worker::new(site.lane());
    w.start(site.h.clone()).await.unwrap();
    w.finish_discovery().await;
    let mut close = example(&site.p, "evt.coordinator.decision.v2", "assign.json");
    close["env"]["about"] = json!({"repo":"demo","issue":7});
    close["body"]["action"] = "closed".into();
    // The service goes on to the next event at once.
    w.handle(h, &message(&close)).await.unwrap();
    let run = get(h, RUN).await.unwrap().value;
    assert_eq!(
        (&run["status"], &run["closed"]),
        (&json!("running"), &json!(true))
    );
    assert!(earlier.has_output(RUN).unwrap());

    // The earlier tester has a pass, which comes too late.
    let former = Worker::new(site.lane());
    let summary = example(&site.p, "doc.tester.run.v2", "ready-worker.json");
    let summary = serde_json::from_value(summary).unwrap();
    let mut rows = site.watch(&key(RUN)).await;
    former
        .finish_job(site.h.clone(), RUN, Ok(summary), Some(held))
        .await;
    let gone = until(&mut rows, |r| r["gone"] == true).await;
    assert_eq!(gone["status"], "not-run", "{gone}");
    assert_eq!(gone["not_run_cause"], "ended");
    assert!(!earlier.has_output(RUN).unwrap());
    assert_eq!(site.sent("evt.tester.verdict"), 0);
    assert_eq!(site.sent("evt.tester.not_run"), 1);
    w.shutdown().await;
}

/// A result that the hub did not take is still the earlier tester's to send.
#[tokio::test(start_paused = true)]
async fn the_file_of_a_run_is_held_until_its_result_is_sent() {
    let site = Site::new(json!({}));
    let earlier = Worker::new(site.lane());
    let held = site.former(&earlier.lane).await;
    let summary = example(&site.p, "doc.tester.run.v2", "ready-worker.json");
    let summary = serde_json::from_value(summary).unwrap();
    for _ in 0..2 {
        site.p.hub.cut("evt.tester.verdict", 0);
    }
    let send = earlier.finish_job(site.h.clone(), RUN, Ok(summary), Some(held));
    send.await;
    earlier.quiesce();
    earlier.hand_over().await;
    let next = site.lane().live;
    assert!(next.others().unwrap().runs.contains_key(RUN));
    let mut rows = site.watch(&key(RUN)).await;
    site.p.clock.advance(chrono::Duration::seconds(1));
    until(&mut rows, |r| r["published"] == true).await;
    earlier.shutdown().await;
    assert!(next.others().unwrap().runs.is_empty());
    assert_eq!(site.sent("evt.tester.verdict"), 1);
}

#[tokio::test(start_paused = true)]
async fn a_run_with_its_result_keeps_no_place_while_that_is_still_to_be_sent() {
    let site = Site::new(json!({}));
    let earlier = Worker::new(site.lane());
    let held = site.former(&earlier.lane).await;
    let w = Worker::new(site.lane());
    w.start(site.h.clone()).await.unwrap();
    assert_eq!(w.line.borrow().running(), [RUN]);
    for _ in 0..2 {
        site.p.hub.cut("evt.tester.verdict", 0);
    }
    let summary = example(&site.p, "doc.tester.run.v2", "ready-worker.json");
    let summary = serde_json::from_value(summary).unwrap();
    let send = earlier.finish_job(site.h.clone(), RUN, Ok(summary), Some(held));
    send.await;
    let mut line = w.line.subscribe();
    line.wait_for(|l| l.running().is_empty()).await.unwrap();
    assert!(w.is_beside(RUN));
    assert_eq!(site.sent("evt.tester.verdict"), 0);
    earlier.shutdown().await;
    w.shutdown().await;
}

#[tokio::test(start_paused = true)]
async fn no_run_starts_until_the_records_of_a_dead_tester_can_be_read() {
    let site = Site::new(json!({}));
    let earlier = site.lane();
    let held = site.former(&earlier).await;
    let w = Worker::new(site.lane());
    w.start(site.h.clone()).await.unwrap();
    let (records, aside) = (
        site.dir.path().join("records"),
        site.dir.path().join("aside"),
    );
    if records.exists() {
        std::fs::rename(&records, &aside).unwrap();
    }
    std::fs::write(&records, b"").unwrap();
    let mut line = w.line.subscribe();
    drop(held);
    line.wait_for(|l| l.unseen).await.unwrap();
    assert!(w.lane.launcher.fenced());
    assert_eq!(w.line.borrow().running(), [RUN]);

    std::fs::remove_file(&records).unwrap();
    let mut rows = site.watch(&key(RUN)).await;
    site.p.clock.advance(chrono::Duration::seconds(1));
    until(&mut rows, |r| r["published"] == true).await;
    assert!(!w.lane.launcher.fenced());
    assert!(!w.line.borrow().unseen && w.line.borrow().running().is_empty());
    w.shutdown().await;
}

/// The start of the run takes the file that the look at the former run had.
#[tokio::test(start_paused = true)]
async fn a_run_that_went_back_to_the_queue_starts_once_it_is_let_go() {
    let site = Site::new(json!({}));
    let earlier = site.lane();
    let held = site.former(&earlier).await;
    amend(site.h.as_ref(), RUN, |r| {
        r["status"] = "queued".into();
        Ok(true)
    })
    .await
    .unwrap();
    let w = Worker::new(site.lane());
    w.start(site.h.clone()).await.unwrap();
    // The look at its record takes long. The run starts and ends meanwhile, and a file that
    // is still held would be its reason.
    let task = json!({"repo":"demo","issue":7});
    let look = site.p.hub.gate(&format!("get:{}", closing::closed(&task)));
    let mut rows = site.watch(&key(RUN)).await;
    drop(held);
    look.reached().await;
    let ended = until(&mut rows, |r| r["published"] == true).await;
    let reason = ended["reason"].as_str().unwrap();
    assert!(!reason.contains("held by another"), "{reason}");
    look.open();
    w.shutdown().await;
}

#[tokio::test(start_paused = true)]
async fn the_next_start_removes_the_output_of_a_run_that_was_closed_while_held() {
    let site = Site::new(json!({}));
    let h = site.h.as_ref();
    let earlier = Worker::new(site.lane());
    let held = site.former(&earlier.lane).await;
    let between = Worker::new(site.lane());
    between.start(site.h.clone()).await.unwrap();
    publish::mark(h, RUN, "closed").await.unwrap();
    between.shutdown().await;
    let summary = example(&site.p, "doc.tester.run.v2", "ready-worker.json");
    let summary = serde_json::from_value(summary).unwrap();
    let send = earlier.finish_job(site.h.clone(), RUN, Ok(summary), Some(held));
    send.await;
    let ended = get(h, RUN).await.unwrap().value;
    assert_eq!(ended["published"], true);
    assert!(earlier.lane.has_output(RUN).unwrap());

    let mut rows = site.watch(&key(RUN)).await;
    let w = Worker::new(site.lane());
    w.start(site.h.clone()).await.unwrap();
    until(&mut rows, |r| r["gone"] == true).await;
    assert!(!earlier.lane.has_output(RUN).unwrap());
    w.shutdown().await;
}
