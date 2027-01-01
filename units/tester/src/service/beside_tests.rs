//! Two testers of one root in a roll, with no program run: `Lane::play` stands for the
//! preparation and the steps of a run.
use super::*;
use crate::examples::{Examples, example, message};
use crate::{live, lock::FileLock};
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
        let path = self.dir.path().join("tester.work");
        FileLock::try_lock(&path).unwrap().is_some()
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

/// An older standby, one with other settings, and a host whose places count one tester alone.
#[tokio::test(start_paused = true)]
async fn the_work_stays_where_the_next_tester_cannot_do_it_beside_this_one() {
    let pool = json!({"slots":2,"concurrency":1});
    for (resources, beside) in [
        (pool.clone(), Value::Null),
        (pool.clone(), "2 pool=false scratch=none".into()),
        // It does not say in turn that it lost a command (hgl-ai#8186).
        (pool, "1 pool=true scratch=none".into()),
        (json!({"slots":2}), "2 pool=false scratch=none".into()),
    ] {
        let mut site = Site::new(resources);
        let mut old = site.slot();
        site.build(1).await;
        old.begun.recv().await.unwrap();
        let end = site.h.clock().now() + chrono::Duration::hours(1);
        let lease = json!({"standby_pid":1,"standby_until":utc_stamp(end),"beside":beside});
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

/// The size of the scratch in memory can change while a tester runs, its directory cannot.
#[test]
fn two_testers_need_one_scratch_directory_but_not_one_size() {
    let (root, dirs) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let stated = |dir: &str, gib: u32| {
        let cfg = json!({"host":"test-a","root":root.path(),"scratch":dirs.path().join(dir),
            "scratch_memory_gib":gib});
        let lane = Lane::new(serde_json::from_value(cfg).unwrap()).unwrap();
        lane.beside().to_owned()
    };
    assert_eq!(stated("a", 0), stated("a", 1));
    assert_ne!(stated("a", 0), stated("b", 0));
}

/// A tester from before hgl-ai#7288 waits for `tester.lock` alone, and nothing on the hub
/// has to tell of it. It gets that once no run is left, also where the tester that took the
/// work is gone long before.
#[tokio::test(start_paused = true)]
async fn an_older_tester_that_waits_gets_nothing_while_any_run_goes_on() {
    let mut site = Site::new(json!({"slots":2,"concurrency":1}));
    let mut old = site.slot();
    let a = site.build(1).await;
    old.begun.recv().await.unwrap();
    let path = site.dir.path().join("tester.lock");
    let older = tokio::spawn(FileLock::wait(path.clone()));
    let mut new = site.standby().await;
    old.stop();
    let b = site.build(2).await;
    assert_eq!(new.begun.recv().await.unwrap(), b);
    new.stop();
    new.go.notify_one();
    new.end().await;
    assert!(site.lock_is_free());
    assert_eq!(site.run_of(&a).await["status"], "running");
    assert!(!older.is_finished());
    assert!(FileLock::try_lock(&path).unwrap().is_none());
    old.go.notify_one();
    old.end().await;
    older.await.unwrap().unwrap();
    assert_eq!(site.sent("evt.tester.verdict"), 2);
}

/// The tester between has ended, so the work is free.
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
    // The place that is free takes no run either: it stays queued.
    assert!(w.line.borrow().fenced);
    assert_eq!(w.line.borrow().running(), [RUN]);
    let run = get(site.h.as_ref(), RUN).await.unwrap().value;
    assert_eq!(run["status"], "running");
    w.shutdown().await;
}

/// The earlier tester lost a command of a run and goes on, as with another run or while the
/// hub does not take the result (hgl-ai#8186).
#[tokio::test(start_paused = true)]
async fn a_command_that_a_live_tester_lost_stops_the_next_ones_starts() {
    let site = Site::new(json!({"slots":3,"concurrency":1}));
    let earlier = site.lane();
    let held = site.former(&earlier).await;
    let (command, _) = command(&earlier);
    let w = Worker::new(site.lane());
    w.start(site.h.clone()).await.unwrap();
    assert!(!w.lane.launcher.fenced());
    let mut line = w.line.subscribe();
    // All that `Launch::finish` leaves of a cap without a result.
    drop(command);
    site.p.clock.advance(chrono::Duration::seconds(1));
    line.wait_for(|l| l.fenced).await.unwrap();
    assert!(w.lane.launcher.fenced() && w.is_beside(RUN));
    assert_eq!(w.line.borrow().running(), [RUN]);
    drop(held);
    w.shutdown().await;
}

/// Nobody has looked since, and the clock stands: the start of the run itself finds it.
#[tokio::test(start_paused = true)]
async fn no_run_keeps_a_place_that_it_took_after_a_command_was_lost() {
    let site = Site::new(json!({"slots":3,"concurrency":1}));
    let earlier = site.lane();
    let _held = site.former(&earlier).await;
    let (command, _) = command(&earlier);
    let w = counting(&site).await;
    let (clock, cancel) = (site.h.clock(), Cancel::default());
    let first = w.enter_run("first", "demo", false);
    w.take_place(clock.as_ref(), &first, &cancel).await.unwrap();
    drop(command);
    let next = w.enter_run("next", "demo", false);
    let mut line = w.line.subscribe();
    tokio::select! {
        biased;
        taken = w.take_place(clock.as_ref(), &next, &cancel) => panic!("{taken:?}"),
        fenced = line.wait_for(|l| l.fenced && l.running().len() == 2) => drop(fenced.unwrap()),
    }
    assert_eq!(w.line.borrow().running(), [RUN, "first"]);
}

/// The watch found a lost command after the look of the start and before its answer.
#[tokio::test(start_paused = true)]
async fn a_clean_look_admits_no_run_once_the_fence_is_up() {
    let site = Site::new(json!({}));
    let w = Worker::new(site.lane());
    assert!(w.admits(Ok(true)));
    w.lane.launcher.fenced.raise();
    assert!(!w.admits(Ok(true)));
    assert!(w.line.borrow().fenced);
}

/// A stop drops the run that waits. Its look, on a thread of its own, must not go on.
#[tokio::test(start_paused = true)]
async fn the_look_of_a_dropped_start_ends_before_the_root_is_free() {
    let site = Site::new(json!({}));
    let _held = site.former(&site.lane()).await;
    let mut w = counting(&site).await;
    let records = site.dir.path().join("records");
    std::fs::create_dir_all(&records).unwrap();
    let _other = FileLock::try_dir(&records).unwrap().unwrap();
    let (tell, mut waits) = mpsc::unbounded_channel();
    let (go, gone) = std::sync::mpsc::channel::<()>();
    let gone = Mutex::new(gone);
    Arc::get_mut(&mut w.lane).unwrap().launcher.pause = Some(Arc::new(move || {
        let _ = tell.send(());
        let _ = gone.lock().unwrap().recv();
    }));
    let cancel = Cancel::default();
    tokio::select! {
        clear = w.none_lost(&cancel) => panic!("{clear}"),
        waiting = waits.recv() => assert!(waiting.is_some()),
    }
    assert!(w.root_cleanup.try_lock().is_err());
    drop(go);
    w.root_free().await;
    assert!(!cancel.is_cancelled());
}

/// The steps of the run have ended and its result cannot be sent, so its file stays.
#[tokio::test(start_paused = true)]
async fn a_look_that_failed_is_made_again_after_the_steps_of_the_run() {
    let site = Site::new(json!({}));
    let held = site.former(&site.lane()).await;
    let w = counting(&site).await;
    let records = site.dir.path().join("records");
    std::fs::write(&records, b"").unwrap();
    assert!(w.lane.launcher.take_over_beside().is_err());
    w.line.send_modify(|line| line.fenced = true);
    held.note_ended().unwrap();
    std::fs::remove_file(&records).unwrap();
    let clock = site.h.clock();
    let mut line = w.line.subscribe();
    tokio::select! {
        () = w.free_place(clock.as_ref(), RUN) => {}
        lifted = line.wait_for(|l| !l.fenced) => drop(lifted.unwrap()),
    }
    assert!(!w.lane.launcher.fenced() && w.line.borrow().running().is_empty());
}

/// The disk of the earlier tester stays mounted, whatever size this one is set to.
#[tokio::test(start_paused = true)]
async fn the_scratch_disk_of_an_earlier_tester_counts_with_its_own_size() {
    let site = Site::new(json!({"slots":2,"concurrency":1}));
    let scratch = tempfile::tempdir().unwrap();
    let lane = || {
        let cfg = json!({"host":HOST,"root":site.dir.path(),"resources":site.resources,
            "scratch":scratch.path(),"scratch_memory_gib":1});
        Lane::with_ram(serde_json::from_value(cfg).unwrap(), 64 << 30).unwrap()
    };
    let held = site.former(&lane()).await;
    let w = Worker::new(lane());
    *w.lane.disk_gib.lock().unwrap() = 2;
    assert_eq!(w.lane.figures().scratch_memory_gib, 1);
    w.start(site.h.clone()).await.unwrap();
    assert_eq!(w.lane.figures().scratch_memory_gib, 2);
    drop(held);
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

/// A run whose tester has its result. The hub takes no write of `name` for it yet.
async fn unsent(site: &Site, earlier: &Worker, held: live::Run, name: &str) {
    for _ in 0..2 {
        site.p.hub.cut(name, 0);
    }
    let summary = example(&site.p, "doc.tester.run.v2", "ready-worker.json");
    let summary = serde_json::from_value(summary).unwrap();
    let send = earlier.finish_job(site.h.clone(), RUN, Ok(summary), Some(held));
    send.await;
    assert_eq!(site.sent("evt.tester.verdict"), 0);
}

/// A result that the hub did not take is still the earlier tester's to send.
#[tokio::test(start_paused = true)]
async fn the_file_of_a_run_is_held_until_its_result_is_sent() {
    let site = Site::new(json!({}));
    let earlier = Worker::new(site.lane());
    let held = site.former(&earlier.lane).await;
    unsent(&site, &earlier, held, "evt.tester.verdict").await;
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
    let name = "evt.tester.verdict";
    unsent(&site, &earlier, held, name).await;
    refuse_again(&site, name);
    let mut line = w.line.subscribe();
    site.p.clock.advance(chrono::Duration::seconds(1));
    line.wait_for(|l| l.running().is_empty()).await.unwrap();
    assert!(w.is_beside(RUN));
    assert_eq!(site.sent(name), 0);
    earlier.shutdown().await;
    w.shutdown().await;
}

/// The next try of the earlier tester, in the same second as the look, fails too.
fn refuse_again(site: &Site, name: &str) {
    for _ in 0..2 {
        site.p.hub.cut(name, 0);
    }
}

/// A tester that has counted the held run and looks at nothing by itself.
async fn counting(site: &Site) -> Worker {
    let row = get(site.h.as_ref(), RUN).await.unwrap().value;
    let w = Worker::new(site.lane());
    w.beside.lock().unwrap().insert(RUN.into());
    w.count_beside([&row].into_iter());
    assert_eq!(w.line.borrow().running(), [RUN]);
    w
}

/// The next look, a second after the last one, frees the place.
async fn frees(site: &Site, w: &Worker, free: impl Future<Output = ()>) {
    assert_eq!(w.line.borrow().running(), [RUN]);
    let mut line = w.line.subscribe();
    site.p.clock.advance(chrono::Duration::seconds(1));
    tokio::select! {
        () = free => {}
        freed = line.wait_for(|l| l.running().is_empty()) => drop(freed.unwrap()),
    }
}

/// The hub can also be away before the record has the result: then nothing on it changes.
#[tokio::test(start_paused = true)]
async fn steps_that_end_after_a_look_free_the_place_without_the_hub() {
    for name in ["evt.tester.verdict", &key(RUN)] {
        let site = Site::new(json!({}));
        let earlier = Worker::new(site.lane());
        let held = site.former(&earlier.lane).await;
        let w = counting(&site).await;
        let clock = site.h.clock();
        let mut free = std::pin::pin!(w.free_place(clock.as_ref(), RUN));
        assert!(futures::poll!(&mut free).is_pending());
        unsent(&site, &earlier, held, name).await;
        refuse_again(&site, name);
        frees(&site, &w, free).await;
        assert_eq!(site.sent("evt.tester.verdict"), 0);
        earlier.shutdown().await;
    }
}

/// While the hub was away another host took the run over and ended it. Its steps go on here.
#[tokio::test(start_paused = true)]
async fn a_result_from_elsewhere_does_not_free_the_place_of_a_held_run() {
    let site = Site::new(json!({}));
    let held = site.former(&site.lane()).await;
    let ended = |r: &mut Value| {
        r["status"] = "pass".into();
        r["published"] = true.into();
        Ok(true)
    };
    amend(site.h.as_ref(), RUN, ended).await.unwrap();
    let w = counting(&site).await;
    let clock = site.h.clock();
    let mut free = std::pin::pin!(w.free_place(clock.as_ref(), RUN));
    assert!(futures::poll!(&mut free).is_pending());
    held.note_ended().unwrap();
    frees(&site, &w, free).await;
}

/// While a command may still run, only a run that came to its steps can have left it.
#[tokio::test(start_paused = true)]
async fn the_fence_keeps_the_place_of_a_run_that_came_to_its_steps() {
    let site = Site::new(json!({}));
    let w = Worker::new(site.lane());
    let held = Some(site.former(&w.lane).await);
    std::fs::write(site.dir.path().join("records"), b"").unwrap();
    assert!(w.lane.launcher.take_over_beside().is_err());
    w.executes(RUN);
    w.note_ended(&held);
    assert!(!w.lane.live.has_ended(RUN));
    w.executing.send_replace(BTreeSet::new());
    w.note_ended(&held);
    assert!(w.lane.live.has_ended(RUN));
}

/// A tester marks the output of a run outside a task after the result is sent. One that
/// died between the two left that to the next, whose start could not do it yet.
#[tokio::test(start_paused = true)]
async fn the_output_of_a_sent_run_ages_out_once_its_tester_lets_go() {
    for (status, marker) in [("pass", "published"), ("not-run", "not-run-published")] {
        let site = Site::new(json!({}));
        let held = site.former(&site.lane()).await;
        let sent = |r: &mut Value| {
            r["about"] = json!({});
            r["purpose"] = "nightly".into();
            r["status"] = status.into();
            r["published"] = true.into();
            Ok(true)
        };
        amend(site.h.as_ref(), RUN, sent).await.unwrap();
        let output = site.dir.path().join("logs").join(RUN);
        std::fs::create_dir_all(&output).unwrap();
        let w = Worker::new(site.lane());
        w.start(site.h.clone()).await.unwrap();
        assert!(!output.join(marker).exists());
        drop(held);
        join_retries(&w.retries).await;
        assert!(output.join(marker).is_file());
        w.shutdown().await;
    }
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
    line.wait_for(|l| l.fenced).await.unwrap();
    assert!(w.lane.launcher.fenced());
    assert_eq!(w.line.borrow().running(), [RUN]);
    // The tester looks again by itself: nobody has to restart the host.
    let said = cap_check(&w.lane).unwrap().line();
    assert!(
        said.contains("cannot be read") && !said.contains("restart"),
        "{said}"
    );

    std::fs::remove_file(&records).unwrap();
    let mut rows = site.watch(&key(RUN)).await;
    site.p.clock.advance(chrono::Duration::seconds(1));
    until(&mut rows, |r| r["published"] == true).await;
    assert!(cap_check(&w.lane).is_none());
    assert!(!w.line.borrow().fenced && w.line.borrow().running().is_empty());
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

/// The first try fails before the record says that the run has ended. Recovery and removal
/// are one piece of work, so the next one does both.
#[tokio::test(start_paused = true)]
async fn a_closed_run_that_never_ended_is_recovered_and_removed_by_one_retry() {
    let site = Site::new(json!({}));
    let h = site.h.as_ref();
    let earlier = site.lane();
    drop(site.former(&earlier).await);
    publish::mark(h, RUN, "closed").await.unwrap();
    site.p.hub.cut(&key(RUN), 0);
    let w = Worker::new(site.lane());
    w.start(site.h.clone()).await.unwrap();
    let mut rows = site.watch(&key(RUN)).await;
    // The next try is due a second after the first began.
    site.p.clock.advance(chrono::Duration::seconds(1));
    let gone = until(&mut rows, |r| r["gone"] == true).await;
    assert_eq!(gone["status"], "not-run");
    assert_eq!(gone["published"], true);
    assert!(!earlier.has_output(RUN).unwrap());
    assert_eq!(site.sent("evt.tester.not_run"), 1);
    w.shutdown().await;
}
