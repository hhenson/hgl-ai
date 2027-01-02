//! Two testers of one root in a roll, with no program run: `Lane::play` stands for the
//! preparation and the steps of a run.
use super::*;
use crate::examples::{Examples, example, message};
use crate::{driver::admission::Host as Pool, live, lock::FileLock};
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
    pool: Option<Arc<Pool>>,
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
        let mut lane = self.lane();
        *lane.play.lock().unwrap() = Some(play);
        // The free memory of this machine decides nothing here.
        if let Some(pool) = &mut lane.admission {
            *pool = Pool::scripted(&self.dir.path().join("ledger"));
        }
        let pool = lane.admission.clone();
        let cfg = json!({"host":HOST,"root":self.dir.path()});
        let cfg = serde_json::from_value(cfg).unwrap();
        let served = crate::cli::serve_lane(self.h.clone(), cfg, stops, |_| Ok(lane));
        let served = tokio::spawn(async move { served.await.map(drop) });
        Slot {
            stop,
            begun,
            go,
            pool,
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

/// hgl-ai#8360: the last release of a tester that gave the work up is written part way, and
/// it reserves nothing more.
#[tokio::test(start_paused = true)]
async fn a_tester_that_handed_over_repairs_its_torn_pool_record() {
    let Roll {
        site: _site,
        old,
        new,
        ..
    } = Roll::begun().await;
    let (torn, peer) = (old.pool.clone().unwrap(), new.pool.clone().unwrap());
    let last = torn.hold(70).unwrap();
    torn.fail_writes(true);
    drop(last);
    assert!(peer.hold(1).is_none(), "the record is no byte count");

    torn.fail_writes(false);
    torn.repaired.notified().await;
    assert!(!old.served.is_finished(), "its run goes on");
    assert!(peer.hold(100).is_some());

    for slot in [old, new] {
        slot.stop();
        slot.go.notify_one();
        slot.end().await;
    }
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
        _ = async { tokio::join!(w.free_place(clock.as_ref(), RUN), w.watch_host_commands(&site.h)) } => {}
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

/// The old tester of a roll with one run past its preparation, and the new one, which has
/// the work. `cancel` is that of the run.
struct Ends {
    site: Site,
    old: Worker,
    new: Worker,
    held: Option<live::Run>,
    cancel: Cancel,
    done: tokio::sync::watch::Sender<bool>,
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum By {
    Cancel,
    End,
    Closure,
}
const ALL: [By; 3] = [By::Cancel, By::End, By::Closure];

impl Ends {
    /// The new tester has the work, and the old one does not watch for an end yet.
    async fn new() -> Self {
        let site = Site::new(json!({}));
        let old = Worker::new(site.lane());
        let held = Some(site.former(&old.lane).await);
        let (cancel, (done, ended)) = (Cancel::default(), tokio::sync::watch::channel(false));
        let job = (cancel.clone(), ended);
        old.active.lock().unwrap().insert(RUN.into(), job);
        old.executes(RUN);
        *old.serving.lock().unwrap() = Some(site.h.clone());
        let new = Worker::new(site.lane());
        new.start(site.h.clone()).await.unwrap();
        new.finish_discovery().await;
        Self {
            site,
            old,
            new,
            held,
            cancel,
            done,
        }
    }
    async fn handed_over() -> Self {
        let ends = Self::new().await;
        ends.old.quiesce();
        ends.old.hand_over().await;
        ends
    }
    fn h(&self) -> &dyn Hub {
        self.site.h.as_ref()
    }
    async fn run(&self) -> Value {
        get(self.h(), RUN).await.unwrap().value
    }
    fn task(&self) -> Value {
        json!({"repo":"demo","issue":7})
    }
    fn end(&self) -> Message {
        let mut ov = example(&self.site.p, "override.tester.v2", "end.json");
        ov["body"]["item"]["id"] = RUN.into();
        message(&ov)
    }
    fn tester(&self, hub: Bus) -> (Tester, Ctx) {
        let unit = "tester".into();
        let tester = Tester::new(Contracts::built().unwrap(), self.new.clone());
        (tester, Ctx { unit, hub })
    }
    /// One delivery of the lander's request `m`. Whether it is accepted; else the kit gives
    /// it again.
    async fn accepts(&self, hub: Bus, m: &Message) -> bool {
        let (tester, ctx) = self.tester(hub);
        let reply = tester.request(&ctx, m).await;
        if reply.state == hgl_ai_kit::State::Accepted {
            // The example came by no request stream, so it cannot be answered here.
            assert!(self.new.later.lock().unwrap().is_empty());
            return true;
        }
        assert!(!tester.answer_or_later(&ctx, m, reply).await.unwrap());
        false
    }
    /// What the kit gets for `override end`.
    async fn way(&self) -> Option<WayOutcome> {
        self.way_by(self.site.h.clone()).await
    }
    async fn way_by(&self, hub: Bus) -> Option<WayOutcome> {
        let m = self.end();
        let ov: Override = serde_json::from_value(m.body.clone()).unwrap();
        let (tester, ctx) = self.tester(hub);
        tester.way_or_later(&ctx, &m, &ov).await
    }
    /// The new tester is told to end the run.
    async fn tell(&self, by: By) {
        match by {
            By::Cancel => {
                let m = self.cancel().await;
                self.new.cancel_work(self.h(), &m).await.unwrap();
            }
            By::End => assert_eq!(self.way().await, None),
            By::Closure => self.close().await,
        }
    }
    /// The lander saves its reason, and then asks.
    async fn cancel(&self) -> Message {
        let build = self.run().await["build"].clone();
        let name = format!("doc.lander.cancel.{}", build.as_str().unwrap());
        let reason = format!("ended: replaced by {}", "a".repeat(40));
        let lander = self.site.p.connect("lander");
        let saved = json!({"id":build,"reason":reason});
        lander.doc_create(&name, saved).await.unwrap();
        let mut m = example(&self.site.p, "req.tester.cancel.v1", "replaced.json");
        m["body"] = json!({"id":RUN,"reason":reason});
        message(&m)
    }
    fn closure(&self) -> Message {
        let mut close = example(&self.site.p, "evt.coordinator.decision.v2", "assign.json");
        close["env"]["about"] = self.task();
        close["body"]["action"] = "closed".into();
        message(&close)
    }
    async fn close(&self) {
        let m = self.closure();
        self.new.handle(self.h(), &m).await.unwrap();
    }
    async fn asked(&self) -> bool {
        let name = format!("doc.tester.end.{RUN}");
        self.h().doc_get(&name).await.unwrap().is_some()
    }
    /// The steps end with a pass, whatever they were told.
    async fn pass(&mut self) {
        let result = self.summary();
        let (h, held) = (self.site.h.clone(), self.held.take());
        self.old.finish_job(h, RUN, Ok(result), held).await;
        self.old.active.lock().unwrap().remove(RUN);
        self.done.send_replace(true);
    }
    fn summary(&self) -> Summary {
        let mut pass = example(&self.site.p, "doc.tester.run.v2", "ready-worker.json");
        pass["id"] = RUN.into();
        serde_json::from_value(pass).unwrap()
    }
    /// A step of the old tester is about to start. Whether it does.
    async fn launches(&self) -> bool {
        let run = self.run().await;
        self.old.may_start(self.h(), &run, &self.cancel).await
    }
    /// The start of a step that has looked at the hub before. Whether it does start.
    fn launch(&self, run: &Value) -> tokio::task::JoinHandle<bool> {
        let cancel = Cancel::default();
        let h = &self.site.h;
        self.old.guard_launches(h, run, &cancel).unwrap();
        tokio::task::spawn_blocking(move || {
            // Held back, it asks before it is made ready again.
            while cancel
                .launch(|| Ok::<_, ()>(((), || {})))
                .unwrap()
                .is_none()
            {
                if !cancel.goes_on() {
                    return false;
                }
            }
            true
        })
    }
    async fn starts(&self) -> bool {
        self.launch(&self.run().await).await.unwrap()
    }
    fn mark(&self) -> std::path::PathBuf {
        self.old.lane.live.dir().join(format!(".end-{RUN}"))
    }
    /// A hub for the new tester that refuses it every write but those before an end.
    fn denied(&self) -> Bus {
        let before = "doc.tester.override-before.>";
        self.site.p.hub.grant("lander", before);
        self.site.p.connect("lander")
    }
    /// The lock of the steps of the run, if nobody has it.
    fn launch_lock(&self) -> Option<FileLock> {
        FileLock::try_lock(&self.old.launch_file(RUN)).unwrap()
    }
    async fn is_over(&self, by: By) {
        let run = self.run().await;
        assert_eq!(run["status"], "not-run", "{by:?}: {run}");
        assert_eq!(run["not_run_cause"], "ended");
        assert_eq!(run["published"], true);
        let why = run["reason"].as_str().unwrap();
        assert_eq!(why.contains("replaced by"), by == By::Cancel, "{why}");
        assert!(by == By::Cancel || why == "ended", "{why}");
        assert!(!self.asked().await, "{by:?}");
        assert_eq!(self.site.sent("evt.tester.verdict"), 0);
        assert_eq!(self.site.sent("evt.tester.not_run"), 1);
    }
    async fn stop(self) {
        drop(self.held);
        self.old.active.lock().unwrap().remove(RUN);
        self.done.send_replace(true);
        self.old.shutdown().await;
        self.new.shutdown().await;
    }
}

#[tokio::test(start_paused = true)]
async fn each_end_stops_a_run_of_the_old_tester() {
    for by in ALL {
        let mut ends = Ends::handed_over().await;
        ends.tell(by).await;
        cancelled(&ends.cancel).await;
        assert_eq!(ends.run().await["status"], "running");
        ends.pass().await;
        ends.is_over(by).await;
        if by == By::End {
            let Some(WayOutcome::Done(change)) = ends.way().await else {
                panic!("the end is done");
            };
            assert_eq!(change.before.unwrap()["status"], "running");
            assert_eq!(change.after.unwrap()["status"], "not-run");
        }
        ends.stop().await;
    }
}

/// The new tester can be told before the old one watches.
#[tokio::test(start_paused = true)]
async fn an_end_from_before_the_watch_is_seen() {
    for by in ALL {
        let mut ends = Ends::new().await;
        ends.tell(by).await;
        assert!(!ends.cancel.is_cancelled());
        ends.old.quiesce();
        ends.old.hand_over().await;
        cancelled(&ends.cancel).await;
        ends.pass().await;
        ends.is_over(by).await;
        ends.stop().await;
    }
}

#[tokio::test(start_paused = true)]
async fn a_pass_from_before_the_end_stands() {
    for by in ALL {
        let mut ends = Ends::handed_over().await;
        ends.pass().await;
        match by {
            By::End => {
                let Some(WayOutcome::Refused(why)) = ends.way().await else {
                    panic!("the run has a result");
                };
                assert!(why.starts_with("run already has a result"), "{why}");
            }
            by => ends.tell(by).await,
        }
        assert_eq!(ends.run().await["status"], "pass", "{by:?}");
        assert!(!ends.asked().await);
        assert_eq!(ends.site.sent("evt.tester.verdict"), 1);
        ends.stop().await;
    }
}

/// The old tester holds the fence while it saves, so the end waits, and then finds a result.
#[tokio::test(start_paused = true)]
async fn an_end_waits_for_a_result_that_is_being_saved() {
    let mut ends = Ends::handed_over().await;
    let run = ends.run().await;
    let (new, h) = (ends.new.clone(), ends.site.h.clone());
    let save = ends.site.p.hub.gate(&format!("put:{}", key(RUN)));
    let end = async {
        save.reached().await;
        let mut ask = std::pin::pin!(new.cancel_beside(h.as_ref(), &run));
        assert!(futures::poll!(&mut ask).is_pending());
        save.open();
        ask.await.unwrap();
    };
    tokio::join!(ends.pass(), end);
    assert_eq!(ends.run().await["status"], "pass");
    assert!(!ends.asked().await);
    ends.stop().await;
}

#[tokio::test(start_paused = true)]
async fn no_step_starts_after_an_end() {
    for by in ALL {
        let ends = Ends::handed_over().await;
        assert!(ends.launches().await);
        ends.tell(by).await;
        // Whatever the watch has done by now: the look at the hub alone says so.
        let run = ends.run().await;
        let step = Cancel::default();
        assert!(!ends.old.may_start(ends.h(), &run, &step).await, "{by:?}");
        ends.stop().await;
    }
}

/// A step that has its permit counts as started. The closure comes after it.
#[tokio::test(start_paused = true)]
async fn a_closure_waits_for_a_step_that_is_starting() {
    let ends = Ends::handed_over().await;
    let starting = ends.launch_lock();
    assert!(starting.is_some());
    {
        let mut close = std::pin::pin!(ends.close());
        assert!(futures::poll!(&mut close).is_pending());
        let t = ends.task();
        assert!(!closing::is_closed(ends.h(), &t).await.unwrap());
        drop(starting);
        close.await;
        assert!(closing::is_closed(ends.h(), &t).await.unwrap());
    }
    assert!(!ends.starts().await);
    cancelled(&ends.cancel).await;
    ends.stop().await;
}

#[tokio::test(start_paused = true)]
async fn a_closed_run_stays_over_when_its_task_is_open_again() {
    let mut ends = Ends::handed_over().await;
    ends.close().await;
    // As if the end itself were lost: the mark of the closure is enough.
    ends::clear(ends.h(), RUN).await.unwrap();
    let t = ends.task();
    closing::open_again(ends.h(), &t, 1 << 40).await.unwrap();
    assert!(!closing::is_closed(ends.h(), &t).await.unwrap());
    let run = ends.run().await;
    let step = Cancel::default();
    assert!(!ends.old.may_start(ends.h(), &run, &step).await);
    ends.pass().await;
    ends.is_over(By::Closure).await;
    ends.stop().await;
}

/// The mark comes first, so a closure that fails after it is given again, and ends the run.
#[tokio::test(start_paused = true)]
async fn a_closure_that_was_cut_short_still_ends_the_run() {
    let ends = Ends::handed_over().await;
    let t = ends.task();
    ends.site.p.hub.cut(&closing::closed(&t), 0);
    let close = ends.closure();
    ends.new.handle(ends.h(), &close).await.unwrap_err();
    assert_eq!(ends.run().await["closed"], true);
    assert!(!closing::is_closed(ends.h(), &t).await.unwrap());
    ends.new.handle(ends.h(), &close).await.unwrap();
    assert!(closing::is_closed(ends.h(), &t).await.unwrap());
    cancelled(&ends.cancel).await;
    ends.stop().await;
}

/// The old tester had saved a pass on its disk and died before it was on the hub.
#[tokio::test(start_paused = true)]
async fn an_end_holds_after_the_death_of_the_old_tester() {
    for by in ALL {
        let mut ends = Ends::new().await;
        let dir = ends.old.lane.attempt_dir(&ends.run().await);
        let dir = dir.unwrap().unwrap();
        let mut saved = ends.summary();
        saved.recipe_rev = ends.run().await["recipe_rev"].as_u64();
        crate::store::write_final(&dir, &saved).unwrap();
        ends.tell(by).await;
        let mut rows = ends.site.watch(&key(RUN)).await;
        drop(ends.held.take());
        until(&mut rows, |r| r["published"] == true).await;
        ends.is_over(by).await;
        ends.stop().await;
    }
}

/// The old tester gave the run back to the queue and was asked to end it meanwhile.
#[tokio::test(start_paused = true)]
async fn a_queued_run_with_an_end_does_not_start() {
    let mut ends = Ends::new().await;
    ends.tell(By::End).await;
    let back = |r: &mut Value| {
        r["status"] = "queued".into();
        Ok(true)
    };
    amend(ends.h(), RUN, back).await.unwrap();
    let mut rows = ends.site.watch(&key(RUN)).await;
    drop(ends.held.take());
    until(&mut rows, |r| r["published"] == true).await;
    ends.is_over(By::End).await;
    ends.stop().await;
}

/// A run outside a task has a fence of its own.
#[tokio::test(start_paused = true)]
async fn the_fence_is_one_for_each_task_and_leaves_no_file() {
    let site = Site::new(json!({}));
    let (old, new) = (Worker::new(site.lane()), Worker::new(site.lane()));
    let of = |issue: u64| json!({"id":RUN,"repo":"demo","about":{"issue":issue}});
    let held = old.fence_run(&of(7)).await.unwrap();
    let alone = json!({"id":RUN,"repo":"demo","about":{}});
    drop(new.fence_run(&of(8)).await.unwrap());
    drop(new.fence_run(&alone).await.unwrap());
    let second = of(7);
    let mut second = std::pin::pin!(new.fence_run(&second));
    assert!(futures::poll!(&mut second).is_pending());
    drop(held);
    drop(second.await.unwrap());
    let dir = old.lane.live.dir();
    assert_eq!(std::fs::read_dir(dir).unwrap().count(), 0);

    // What a kill leaves goes at the next start, but not a file that is in use.
    let held = old.fence_run(&of(7)).await.unwrap();
    std::fs::write(dir.join(".task-00"), b"").unwrap();
    std::fs::write(dir.join(format!(".end-{RUN}")), b"").unwrap();
    std::fs::write(old.launch_file(RUN), b"").unwrap();
    ends::sweep(dir, &BTreeSet::from([RUN.to_owned()])).unwrap();
    assert_eq!(std::fs::read_dir(dir).unwrap().count(), 3);
    ends::sweep(dir, &BTreeSet::new()).unwrap();
    assert_eq!(std::fs::read_dir(dir).unwrap().count(), 1);
    drop(held);
}

/// Cap can wait for the memory of the host between the two looks of a step. An end does not
/// wait for that, and no step starts after it.
#[tokio::test(start_paused = true)]
async fn an_end_while_cap_waits_for_memory_is_answered_and_keeps_the_step_from_starting() {
    for by in ALL {
        let mut ends = Ends::handed_over().await;
        let run = Cancel::default();
        let row = ends.run().await;
        ends.old.guard_launches(&ends.site.h, &row, &run).unwrap();
        let step = Cancel::default().for_worker(&run);
        let look = step.clone();
        let goes_on = tokio::task::spawn_blocking(move || look.goes_on());
        assert!(goes_on.await.unwrap());
        // Cap waits here. Nothing of the step is in the way of the end.
        ends.tell(by).await;
        // The watch has the cancel of the run itself, and here none reached the step.
        assert!(!run.is_cancelled());
        let started = step.launch(|| Ok::<_, ()>(((), || {}))).unwrap();
        assert!(started.is_none(), "{by:?}");
        let goes_on = tokio::task::spawn_blocking(move || step.goes_on());
        assert!(!goes_on.await.unwrap());
        assert!(run.is_cancelled());
        ends.pass().await;
        ends.is_over(by).await;
        for file in [".end-", ".launch-"] {
            let file = ends.old.lane.live.dir().join(format!("{file}{RUN}"));
            assert!(!file.exists());
        }
        ends.stop().await;
    }
}

/// The launch itself asks nothing of the hub where nobody wants to end the run.
#[tokio::test(start_paused = true)]
async fn a_step_that_was_let_through_starts_without_the_hub() {
    let ends = Ends::handed_over().await;
    let run = Cancel::default();
    let row = ends.run().await;
    ends.old.guard_launches(&ends.site.h, &row, &run).unwrap();
    let _task = ends.new.fence_run(&row).await.unwrap();
    let _away = ends.site.p.hub.gate(&format!("get:{}", key(RUN)));
    let started = run.launch(|| Ok::<_, ()>(((), || {}))).unwrap();
    assert!(started.is_some());
    drop(started);
    drop(_task);
    _away.open();
    ends.stop().await;
}

/// The hub can still have a write whose sender got no answer and has let the fence go.
#[tokio::test(start_paused = true)]
async fn a_pass_that_lands_after_an_end_is_refused() {
    for by in ALL {
        let mut ends = Ends::handed_over().await;
        let mut late = get(ends.h(), RUN).await.unwrap();
        late.value["status"] = "pass".into();
        ends.tell(by).await;
        let written = ends.h().doc_update(&late.name, late.value, late.revision);
        let refused = written.await.unwrap_err();
        assert!(matches!(refused, HubError::Conflict { .. }), "{refused}");
        ends.pass().await;
        ends.is_over(by).await;
        ends.stop().await;
    }
}

/// Each is told once, and the document that wakes the old tester is not written at first.
#[tokio::test(start_paused = true)]
async fn an_end_whose_wake_fails_is_accepted_and_still_stops_the_run() {
    for by in ALL {
        for restart in [false, true] {
            let mut ends = Ends::handed_over().await;
            ends.site.p.hub.cut(&format!("doc.tester.end.{RUN}"), 0);
            ends.tell(by).await;
            assert!(!ends.asked().await && !ends.cancel.is_cancelled());
            if restart {
                ends.new.shutdown().await;
                ends.new = Worker::new(ends.site.lane());
                ends.new.start(ends.site.h.clone()).await.unwrap();
            }
            ends.site.p.clock.advance(chrono::Duration::seconds(1));
            cancelled(&ends.cancel).await;
            ends.pass().await;
            ends.is_over(by).await;
            ends.stop().await;
        }
    }
}

/// The step has looked at the hub before, and nobody has woken its tester.
#[tokio::test(start_paused = true)]
async fn no_step_starts_from_before_the_end_is_on_the_hub() {
    for by in ALL {
        let mut ends = Ends::handed_over().await;
        ends.site.p.hub.cut(&format!("doc.tester.end.{RUN}"), 0);
        let mark = ends.site.p.hub.gate(&format!("put:{}", key(RUN)));
        tokio::join!(ends.tell(by), async {
            mark.reached().await;
            let run = ends.run().await;
            assert!(run["ending"].is_null() && run["closed"].is_null());
            // A step would be held back here.
            assert!(ends.launch_lock().is_none(), "{by:?}");
            mark.open();
        });
        assert!(!ends.starts().await, "{by:?}");
        assert!(!ends.cancel.is_cancelled());
        ends.pass().await;
        ends.is_over(by).await;
        ends.stop().await;
    }
}

/// As on a full disk: the end is refused, and nothing of it is on the hub.
#[tokio::test(start_paused = true)]
async fn an_end_that_cannot_stop_the_steps_changes_nothing() {
    for by in ALL {
        let mut ends = Ends::handed_over().await;
        let before = ends.run().await;
        let file = ends.mark();
        // A file cannot be made through this link, and it does not count as one.
        std::os::unix::fs::symlink("missing/file", &file).unwrap();
        match by {
            By::Cancel => {
                let refused = ends.new.cancel_beside(ends.h(), &before).await;
                refused.unwrap_err();
            }
            By::End => assert!(matches!(ends.way().await, Some(WayOutcome::Refused(_)))),
            By::Closure => {
                let m = ends.closure();
                ends.new.handle(ends.h(), &m).await.unwrap_err();
                let t = ends.task();
                assert!(!closing::is_closed(ends.h(), &t).await.unwrap());
            }
        }
        assert_eq!(ends.run().await, before, "{by:?}");
        assert!(!ends.asked().await);
        assert!(ends.starts().await);

        std::fs::remove_file(&file).unwrap();
        ends.tell(by).await;
        assert!(!ends.starts().await);
        cancelled(&ends.cancel).await;
        ends.pass().await;
        ends.is_over(by).await;
        ends.stop().await;
    }
}

/// The hub refuses the end once the steps were told to ask, or the new tester dies there. A
/// step that starts meanwhile, or later, is not stopped by it.
#[tokio::test(start_paused = true)]
async fn an_end_that_is_not_on_the_hub_stops_no_step() {
    for by in ALL {
        for refused in [true, false] {
            let mut ends = Ends::handed_over().await;
            let hub = ends.denied();
            let run = ends.run().await;
            let mark = ends.site.p.hub.gate(&format!("put:{}", key(RUN)));
            let closure = ends.closure();
            let launch = {
                let mut end = std::pin::pin!(async {
                    match by {
                        By::Cancel => ends.new.cancel_beside(hub.as_ref(), &run).await.is_err(),
                        By::Closure => ends.new.handle(hub.as_ref(), &closure).await.is_err(),
                        By::End => {
                            let way = ends.way_by(hub.clone()).await;
                            matches!(way, Some(WayOutcome::Refused(_)))
                        }
                    }
                });
                tokio::select! {
                    _ = &mut end => panic!("the hub has not answered"),
                    () = mark.reached() => {}
                }
                let launch = ends.launch(&run);
                if refused {
                    mark.open();
                    assert!(end.await, "{by:?}");
                    assert!(!ends.mark().exists());
                }
                launch
            };
            assert!(launch.await.unwrap(), "{by:?}");
            assert!(ends.starts().await);
            assert_eq!(ends.run().await, run);
            assert!(!ends.cancel.is_cancelled() && !ends.mark().exists());

            ends.tell(by).await;
            assert!(!ends.starts().await);
            ends.pass().await;
            ends.is_over(by).await;
            ends.stop().await;
        }
    }
}

/// An end that got no answer is tried again, which needs the lock of the steps.
#[tokio::test(start_paused = true)]
async fn a_step_that_cannot_ask_the_hub_waits_without_the_lock() {
    let ends = Ends::handed_over().await;
    std::fs::write(ends.mark(), b"").unwrap();
    ends.site.p.hub.cut(&key(RUN), 0);
    let asks = ends.site.p.hub.gate(&format!("put:{}", key(RUN)));
    let launch = ends.launch(&ends.run().await);
    asks.reached().await;
    assert!(ends.launch_lock().is_none());
    asks.open();
    // It asks again only once the clock goes on.
    drop(FileLock::wait(ends.old.launch_file(RUN)).await.unwrap());
    assert!(ends.mark().exists());
    ends.site.p.clock.advance(chrono::Duration::seconds(1));
    assert!(launch.await.unwrap());
    assert!(!ends.mark().exists());
    ends.stop().await;
}

/// The write of a closure got no answer, and lands after a step has read the run, or once
/// the step was let through.
#[tokio::test(start_paused = true)]
async fn an_end_that_lands_late_is_seen_or_refused() {
    for seen in [true, false] {
        let mut ends = Ends::handed_over().await;
        let mut late = get(ends.h(), RUN).await.unwrap();
        late.value["closed"] = true.into();
        late.value["ending"] = "closed".into();
        ends.site.p.hub.cut(&key(RUN), 0);
        let closure = ends.closure();
        ends.new.handle(ends.h(), &closure).await.unwrap_err();
        assert!(ends.mark().exists());

        let run = ends.run().await;
        let asks = ends.site.p.hub.gate(&format!("put:{}", key(RUN)));
        let launch = ends.launch(&run);
        asks.reached().await;
        let lands = || {
            ends.h()
                .doc_update(&late.name, late.value.clone(), late.revision)
        };
        if seen {
            lands().await.unwrap();
        }
        asks.open();
        assert_eq!(launch.await.unwrap(), !seen);
        if !seen {
            let refused = lands().await.unwrap_err();
            assert!(matches!(refused, HubError::Conflict { .. }), "{refused}");
            assert_eq!(ends.run().await, run);
        }
        ends.new.handle(ends.h(), &closure).await.unwrap();
        assert!(!ends.starts().await);
        ends.pass().await;
        ends.is_over(By::Closure).await;
        ends.stop().await;
    }
}

/// The kit gives the request again while the old tester stops the run.
#[tokio::test(start_paused = true)]
async fn a_second_delivery_of_an_end_that_stands_is_not_refused() {
    let mut ends = Ends::handed_over().await;
    ends.tell(By::End).await;
    // Neither the disk nor the hub takes anything more.
    std::fs::remove_file(ends.mark()).unwrap();
    std::os::unix::fs::symlink("missing/file", ends.mark()).unwrap();
    let hub = ends.site.p.connect("lander");
    assert_eq!(ends.way_by(hub.clone()).await, None);
    ends.pass().await;
    ends.is_over(By::End).await;
    let Some(WayOutcome::Done(change)) = ends.way_by(hub).await else {
        panic!("the end is done");
    };
    assert_eq!(change.before.unwrap()["status"], "running");
    assert_eq!(change.after.unwrap(), ends.run().await);
    ends.stop().await;
}

/// The first write got no answer, and the hub refuses the next one.
#[tokio::test(start_paused = true)]
async fn an_end_that_may_stand_is_refused_only_once_it_cannot_land() {
    for landed in [true, false] {
        let mut ends = Ends::handed_over().await;
        let hub = ends.denied();
        ends.site.p.hub.cut(&key(RUN), 0);
        {
            let mut way = Box::pin(ends.way_by(hub.clone()));
            assert!(futures::poll!(&mut way).is_pending());
            if landed {
                let by = ends.end().env.id;
                let land = |r: &mut Value| {
                    r["ending"] = by.clone().into();
                    Ok(true)
                };
                amend(ends.h(), RUN, land).await.unwrap();
            }
            ends.site.p.clock.advance(chrono::Duration::seconds(1));
            assert_eq!(way.await, None);
        }
        assert_eq!(ends.way_by(hub.clone()).await, None);
        // A step settles it.
        assert_eq!(ends.starts().await, !landed);
        let again = ends.way_by(hub).await;
        match landed {
            true => assert_eq!(again, None),
            false => assert!(matches!(again, Some(WayOutcome::Refused(_)))),
        }
        ends.pass().await;
        let status = if landed { "not-run" } else { "pass" };
        assert_eq!(ends.run().await["status"], status);
        ends.stop().await;
    }
}

/// The hub can still have the first write of the document, which got no answer. It refuses
/// that once the name was written again and removed, so the retry does both in any case.
#[tokio::test(start_paused = true)]
async fn a_wake_without_an_answer_is_settled_after_the_run_is_over() {
    for lands in [true, false] {
        let mut ends = Ends::handed_over().await;
        let name = format!("doc.tester.end.{RUN}");
        ends.site.p.hub.cut(&name, 0);
        ends.tell(By::Cancel).await;
        ends.pass().await;
        ends.is_over(By::Cancel).await;
        let again = ends.site.p.hub.gate(&format!("create:{name}"));
        let mut docs = ends.site.watch(&name).await;
        ends.site.p.clock.advance(chrono::Duration::seconds(1));
        again.reached().await;
        if lands {
            let first = json!({"id":RUN,"by":"cancel"});
            ends.h().doc_create(&name, first).await.unwrap();
        }
        again.open();
        while !docs.next().await.unwrap().unwrap().is_deleted() {}
        assert!(!ends.asked().await);
        let writes = ends.site.p.hub.writes();
        assert_eq!(writes.iter().filter(|w| w.name == name).count(), 1);
        ends.stop().await;
    }
}

/// The old tester finishes the run while the wake is being written again.
#[tokio::test(start_paused = true)]
async fn a_late_wake_leaves_no_document_of_a_run_that_is_over() {
    let mut ends = Ends::handed_over().await;
    let name = format!("doc.tester.end.{RUN}");
    ends.site.p.hub.cut(&name, 0);
    ends.tell(By::Cancel).await;
    let wake = ends.site.p.hub.gate(&format!("create:{name}"));
    let mut docs = ends.site.watch(&name).await;
    ends.site.p.clock.advance(chrono::Duration::seconds(1));
    wake.reached().await;
    ends.pass().await;
    ends.is_over(By::Cancel).await;
    wake.open();
    // It was written, and removed again. The watch can show the last change alone.
    while !docs.next().await.unwrap().unwrap().is_deleted() {}
    assert!(!ends.asked().await);
    ends.stop().await;
}

/// What else can happen to the run before its cancel is on the hub.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Meanwhile {
    Nothing,
    Restart,
    /// The old tester sent a pass before the lander saved its reason, and got no answer.
    Pass,
    Step,
}

/// The first write of a cancel gets no answer, and the hub refuses the next one. The lander
/// hears nothing until the run cannot pass any more, and other requests go on.
#[tokio::test(start_paused = true)]
async fn a_cancel_is_accepted_only_once_it_stands_and_holds_up_no_other_request() {
    use Meanwhile::*;
    for meanwhile in [Nothing, Restart, Pass, Step] {
        let mut ends = Ends::handed_over().await;
        let hub = ends.site.p.connect("lander");
        let mut pass = get(ends.h(), RUN).await.unwrap();
        pass.value["status"] = "pass".into();
        let cancel = ends.cancel().await;
        ends.site.p.hub.cut(&key(RUN), 0);
        for _ in 0..2 {
            assert!(!ends.accepts(hub.clone(), &cancel).await);
            assert!(ends.run().await["ending"].is_null() && ends.mark().exists());
        }
        let other = json!({"repo":"demo","issue":8});
        let mut close = ends.closure();
        close.env.about = serde_json::from_value(other.clone()).unwrap();
        ends.new.handle(ends.h(), &close).await.unwrap();
        assert!(closing::is_closed(ends.h(), &other).await.unwrap());
        assert!(!ends.cancel.is_cancelled());

        let lands = || {
            let h = ends.site.h.clone();
            let (name, value, revision) = (pass.name.clone(), pass.value.clone(), pass.revision);
            async move { h.doc_update(&name, value, revision).await }
        };
        match meanwhile {
            Nothing => {}
            Restart => {
                ends.new.shutdown().await;
                ends.new = Worker::new(ends.site.lane());
                ends.new.start(ends.site.h.clone()).await.unwrap();
            }
            // It came first, as nobody was told otherwise.
            Pass => drop(lands().await.unwrap()),
            // The reason alone keeps it from starting, and the mark stays.
            Step => assert!(!ends.starts().await && ends.mark().exists()),
        }
        assert!(ends.accepts(ends.site.h.clone(), &cancel).await);
        if meanwhile == Pass {
            assert_eq!(ends.run().await["status"], "pass");
        } else {
            let refused = lands().await.unwrap_err();
            assert!(matches!(refused, HubError::Conflict { .. }), "{refused}");
            assert!(!ends.starts().await);
            cancelled(&ends.cancel).await;
            ends.pass().await;
            ends.is_over(By::Cancel).await;
        }
        ends.stop().await;
    }
}

/// The kit gives `override end` again and again while the document cannot be written.
#[tokio::test(start_paused = true)]
async fn an_end_that_comes_again_adds_no_second_wake() {
    let mut ends = Ends::handed_over().await;
    let hub = ends.denied();
    ends.site.p.hub.grant("lander", "doc.tester.run.>");
    *ends.new.serving.lock().unwrap() = Some(hub.clone());
    let waking = || ends.new.retries.lock().unwrap().len();
    let before = waking();
    for _ in 0..3 {
        assert_eq!(ends.way_by(hub.clone()).await, None);
        assert_eq!(waking(), before + 1);
    }
    ends.site.p.hub.grant("lander", "doc.tester.end.>");
    ends.site.p.clock.advance(chrono::Duration::seconds(1));
    cancelled(&ends.cancel).await;
    ends.pass().await;
    ends.is_over(By::End).await;
    ends.stop().await;
}

/// An old tester from before hgl-ai#7289 leaves the document, and the one that wrote it can
/// be gone by then.
#[tokio::test(start_paused = true)]
async fn a_start_removes_the_ends_of_runs_that_are_over() {
    for over in [true, false] {
        let mut ends = Ends::handed_over().await;
        ends.tell(By::End).await;
        ends.new.shutdown().await;
        if over {
            let pass = |r: &mut Value| {
                r["status"] = "pass".into();
                r["published"] = true.into();
                Ok(true)
            };
            amend(ends.h(), RUN, pass).await.unwrap();
            drop(ends.held.take());
        }
        ends.new = Worker::new(ends.site.lane());
        ends.new.start(ends.site.h.clone()).await.unwrap();
        ends.new.finish_discovery().await;
        assert_eq!(ends.asked().await, !over);
        ends.stop().await;
    }
}

fn lose_cap_record(w: &Worker, evidence: &[u8]) -> std::path::PathBuf {
    use crate::exec::record::{Container, Record};
    let nonce = crate::exec::launch::new_nonce().unwrap();
    let rec = w
        .lane
        .launcher
        .records()
        .unwrap()
        .create(Record {
            nonce,
            what: "step".into(),
            owner: std::process::id(),
            container: Container::Cap { pid: 1, leader: 1 },
            roots: vec![],
            boot: hgl_ai_kit::way::boot_id(),
        })
        .unwrap();
    let cap = rec.evidence();
    std::fs::write(&cap, evidence).unwrap();
    rec.lose(&FileLock::try_file, &|| {}, || {
        w.lane.launcher.fenced.mark_pending();
    });
    cap
}

/// A cap result rejected on a status mismatch leaves a valid cap proof on disk and raises a
/// recoverable `Pending` fence. The active tester recovers it while the run's owner still
/// holds `Live`, after which the owner finishes publication and both resume without restart.
#[tokio::test(start_paused = true)]
async fn a_recoverable_cap_loss_clears_before_live_is_released_without_restart() {
    let site = Site::new(json!({"slots":2,"concurrency":1}));
    let earlier = Worker::new(site.lane());
    let held = site.former(&earlier.lane).await;
    let active = Worker::new(site.lane());
    let mut looks = active.lane.launcher.fenced.looks();
    active.start(site.h.clone()).await.unwrap();
    looks.wait_for(|&n| n >= 1).await.unwrap();

    // Create a Cap record with a valid saved cap result, then lose it under the records lock.
    let cap = lose_cap_record(
        &earlier,
        b"{\"cap\":\"result\",\"status\":99,\"command_status\":99,\
          \"memory_limit\":false,\"time_limit\":false,\"stopped\":false}\n",
    );
    assert!(earlier.lane.launcher.fenced());

    // Owner finishes with supervision error: complete() retains Live while Pending.
    earlier
        .finish_job(
            site.h.clone(),
            RUN,
            Err(anyhow::anyhow!("test supervision failed")),
            Some(held),
        )
        .await;
    let before = get(site.h.as_ref(), RUN).await.unwrap().value;
    assert_eq!(before["status"], "not-run");
    assert_ne!(before["published"], true);
    assert!(active.lane.live.others().unwrap().runs.contains_key(RUN));

    // Active tester's watcher recovers the saved cap result while Live is still held.
    let pub_gate = site.p.hub.gate("publish:evt.tester.not_run");
    let before_look = *looks.borrow_and_update();
    site.p.clock.advance(chrono::Duration::seconds(1));
    looks.wait_for(|&n| n > before_look).await.unwrap();
    assert!(
        !cap.exists() && !active.lane.launcher.fenced(),
        "saved cap proof cleared without restart"
    );
    assert!(cap_check(&active.lane).is_none());
    // If the owner's 1s retry raced recovery and backed off to +2s, wake it now.
    site.p.clock.advance(chrono::Duration::seconds(2));
    pub_gate.reached().await;
    assert!(
        active.lane.live.others().unwrap().runs.contains_key(RUN),
        "recovery completed before Live was released"
    );
    pub_gate.open();

    let mut rows = site.watch(&key(RUN)).await;
    until(&mut rows, |r| r["published"] == true).await;
    assert!(cap_check(&earlier.lane).is_none());
    assert!(earlier.lane.launcher.start("step", &[]).is_ok());
    earlier.shutdown().await;
    active.shutdown().await;
}

/// An unproven cap exit blocks launches and reports the required restart in `health` across
/// all three live testers (draining, active, and standby). An orphan `.cap`/`.lock` without
/// `.json` (crash between removals, hgl-ai#6191) is cleared and blocks nothing.
#[tokio::test(start_paused = true)]
async fn an_unproven_cap_loss_blocks_and_reports_restart_in_all_three_testers() {
    let site = Site::new(json!({"slots":2,"concurrency":1}));
    let first = Worker::new(site.lane());
    let held = site.former(&first.lane).await;
    let second = Worker::new(site.lane());
    second.start(site.h.clone()).await.unwrap();
    let third = Worker::new(site.lane()); // standby, not started

    // Crash leftover: orphan .cap and .lock with no .json must not block anyone.
    let dir = first.lane.launcher.records().unwrap().dir().to_owned();
    std::fs::create_dir_all(&dir).unwrap();
    let orphan = crate::exec::launch::new_nonce().unwrap();
    std::fs::write(dir.join(format!("{orphan}.cap")), b"").unwrap();
    std::fs::write(dir.join(format!("{orphan}.lock")), b"").unwrap();
    assert!(cap_check(&first.lane).is_none());
    assert!(cap_check(&second.lane).is_none());
    assert!(cap_check(&third.lane).is_none());
    second.lane.launcher.take_over_beside().unwrap();
    assert!(!dir.join(format!("{orphan}.cap")).exists());
    assert!(!dir.join(format!("{orphan}.lock")).exists());

    // Now leave an unproven Cap record (empty .cap file).
    let _cap = lose_cap_record(&first, b"");

    let mut line = second.line.subscribe();
    site.p.clock.advance(chrono::Duration::seconds(1));
    line.wait_for(|l| l.fenced).await.unwrap();

    for (name, w) in [("first", &first), ("second", &second), ("third", &third)] {
        let check = cap_check(&w.lane).unwrap_or_else(|| panic!("{name} missing cap recovery"));
        assert!(
            check.line().contains("restart"),
            "{name} health check: {}",
            check.line()
        );
        assert!(
            w.lane.launcher.start("step", &[]).is_err(),
            "{name} must not launch past unproven exit"
        );
    }
    drop(held);
    first.shutdown().await;
    second.shutdown().await;
    third.shutdown().await;
}

/// An idle `watch_host_commands` (with `beside` empty) must not lose a wakeup when a local
/// step marks `Pending` or when `health_why` / `recheck` sees an unproven record; and a busy
/// `records/` directory gate must not trigger a false `cap recovery` health warning.
#[tokio::test(start_paused = true)]
async fn idle_watcher_wakes_without_losing_pending_and_busy_gate_is_healthy() {
    let site = Site::new(json!({"slots":2,"concurrency":1}));
    let active = Worker::new(site.lane());
    let mut looks = active.lane.launcher.fenced.looks();
    active.start(site.h.clone()).await.unwrap();

    // Holding the records directory gate (as during a normal launch) must not warn in health.
    let dir = active.lane.launcher.records().unwrap().dir().to_owned();
    std::fs::create_dir_all(&dir).unwrap();
    let gate = FileLock::try_dir(&dir).unwrap().unwrap();
    assert!(cap_check(&active.lane).is_none());
    drop(gate);

    // Local recoverable cap loss while `beside` is empty wakes the idle watcher immediately
    // without advancing the clock, clearing `Pending` and removing the cap record.
    let before = *looks.borrow_and_update();
    let cap = lose_cap_record(
        &active,
        b"{\"cap\":\"result\",\"status\":99,\"command_status\":99,\
          \"memory_limit\":false,\"time_limit\":false,\"stopped\":false}\n",
    );
    looks.wait_for(|&n| n > before).await.unwrap();
    assert!(!cap.exists());
    assert!(!active.lane.launcher.fenced());
    assert!(cap_check(&active.lane).is_none());

    // A transition to `Unproven` observed by `health_why` also wakes the idle watcher and
    // raises `line.fenced`.
    let mut line = active.line.subscribe();
    let bad = active
        .lane
        .launcher
        .records()
        .unwrap()
        .create(crate::exec::record::Record {
            nonce: crate::exec::launch::new_nonce().unwrap(),
            what: "step".into(),
            owner: std::process::id(),
            container: crate::exec::record::Container::Cap { pid: 1, leader: 1 },
            roots: vec![],
            boot: hgl_ai_kit::way::boot_id(),
        })
        .unwrap();
    std::fs::write(bad.evidence(), b"").unwrap();
    drop(bad);
    assert_eq!(active.lane.launcher.health_why(), Some(Why::Unproven));
    line.wait_for(|l| l.fenced).await.unwrap();
    active.shutdown().await;
}

/// During a transient `Why::Pending` cap loss with `beside` empty, `none_lost` recovers
/// instead of bypassing the fence, `check_open` waits for recovery instead of failing
/// `not-run`, and `note_ended` clears stale `Pending` once recovery removes the dead record.
#[tokio::test(start_paused = true)]
async fn pending_cap_loss_waits_for_recovery_without_failing_sibling_runs() {
    let site = Site::new(json!({"slots":2,"concurrency":1}));
    let w = Worker::new(site.lane());
    let run = example(&site.p, "doc.tester.run.v2", "ready-worker.json");
    let cancel = Cancel::default();

    // Mark a recoverable Pending cap loss on an unstarted worker (watcher not running).
    let cap = lose_cap_record(
        &w,
        b"{\"cap\":\"result\",\"status\":99,\"command_status\":99,\
          \"memory_limit\":false,\"time_limit\":false,\"stopped\":false}\n",
    );
    assert_eq!(w.lane.launcher.why(), Some(Why::Pending));

    // `check_open` waits while Pending rather than failing immediately as `not-run`.
    let open = w.check_open(site.h.as_ref(), &run, &cancel);
    tokio::pin!(open);
    assert!(futures::poll!(&mut open).is_pending());

    // Once recovery clears the record (as `none_lost` or `watch_host_commands` does),
    // `check_open` succeeds and `note_ended` clears stale `Pending` on a draining slot.
    assert!(w.none_lost(&cancel).await);
    assert!(!cap.exists());
    open.await.unwrap();

    // Cross-process `DeadState::Pending`: an active worker whose in-memory `why()` is `None`
    // waits in `check_open` instead of failing as `not-run`, and wakes `watch_host_commands`.
    let other = Worker::new(site.lane());
    let cross_cap = lose_cap_record(
        &other,
        b"{\"cap\":\"result\",\"status\":99,\"command_status\":99,\
          \"memory_limit\":false,\"time_limit\":false,\"stopped\":false}\n",
    );
    let peer = Worker::new(site.lane());
    assert_eq!(peer.lane.launcher.why(), None);
    let cross_open = peer.check_open(site.h.as_ref(), &run, &cancel);
    tokio::pin!(cross_open);
    assert!(futures::poll!(&mut cross_open).is_pending());
    assert_eq!(peer.lane.launcher.why(), Some(Why::Pending));
    assert!(peer.none_lost(&cancel).await);
    assert!(!cross_cap.exists());
    cross_open.await.unwrap();

    // Stale `Pending` on a draining tester clears via `recheck()` inside `note_ended`.
    let draining = Worker::new(site.lane());
    let held = Some(site.former(&draining.lane).await);
    draining.executes(RUN);
    draining.lane.launcher.fenced.mark_pending();
    draining.note_ended(&held);
    assert!(draining.lane.live.has_ended(RUN));
    assert!(!draining.lane.launcher.fenced());
    drop(held);
}
