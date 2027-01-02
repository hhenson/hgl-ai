//! A stop of the tester with runs under way (hgl-ai#4091).
use super::stated::{CHECK, GATE_RUN, Gate, another, run_of, runs_unit, start_gated, until, waits};
use super::*;

#[tokio::test]
async fn a_stopped_standby_releases_the_lock_with_lease_reads_held() {
    use crate::lock::FileLock;

    let e = Examples::new();
    let p = Player::new(&e.roots()).unwrap();
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("tester.lock");
    let holder = FileLock::lock(&path).unwrap();
    let h = p.connect("tester");
    let row = json!({"host":"test-a","slot_pid":42});
    let resources = "doc.tester.resources.test-a";
    h.doc_create(resources, row).await.unwrap();
    let name = "doc.tester.standby.test-a";
    let mut lease = h.doc_watch(name).await.unwrap();
    let cfg = json!({"host":"test-a","root":dir.path()});
    let cfg = serde_json::from_value(cfg).unwrap();
    let (stop, signals) = futures::channel::mpsc::unbounded();
    let served = tokio::spawn(crate::cli::serve_lane(h, cfg, signals, Lane::new));
    until(&mut lease, |r| r["standby_pid"].is_number()).await;

    // Hold both the cleanup after grant and any retry on exit.
    let point = format!("get:{name}");
    let clear = p.hub.gate(&point);
    let _retry = p.hub.gate(&point);
    drop(holder);
    clear.reached().await;
    stop.unbounded_send(()).unwrap();
    served.await.unwrap().unwrap();
    assert!(FileLock::try_lock(&path).unwrap().is_some());
}

#[tokio::test]
async fn a_stop_during_the_second_replacement_leaves_the_first_queued() {
    use crate::lock::FileLock;

    let e = Examples::new();
    for standby in [false, true] {
        let p = Player::new(&e.roots()).unwrap();
        let h = p.connect("tester");
        let dir = tempfile::tempdir().unwrap();
        let first = "20261219-080000-000001";
        let second = "20261219-080000-000002";
        for (old, next) in [
            ("20261218-172240-000001", first),
            ("20261218-172240-000002", second),
        ] {
            let mut leader = fixture(&p, "doc.tester.run.v1", "ready-from-built.json");
            leader["id"] = old.into();
            leader["published"] = true.into();
            let mut run = crate::plan::repeat(h.as_ref(), "test-a", next, &leader);
            run["replaces"] = old.into();
            leader["replacement"] = run;
            leader["replaced"] = json!({"by":next,"override":format!("fresh-{next}")});
            h.doc_create(&format!("doc.tester.run.{old}"), leader)
                .await
                .unwrap();
        }
        let blocked = p.hub.gate(&format!("create:doc.tester.run.{second}"));
        let cfg = json!({"host":"test-a","root":dir.path()});
        let cfg = serde_json::from_value(cfg).unwrap();
        let (stop, signals) = futures::channel::mpsc::unbounded();
        let served = crate::cli::serve_lane(h.clone(), cfg, signals, Lane::new);
        tokio::pin!(served);
        if standby {
            let lock = FileLock::try_lock(&dir.path().join("tester.lock"))
                .unwrap()
                .unwrap();
            assert!(futures::poll!(&mut served).is_pending());
            drop(lock);
        }
        tokio::select! {
            _ = blocked.reached() => {}
            _ = &mut served => panic!("startup ended before the second submission"),
        }
        stop.unbounded_send(()).unwrap();
        served.await.unwrap();
        let name = format!("doc.tester.run.{first}");
        let saved = h.doc_get(&name).await.unwrap().unwrap().value;
        assert_eq!(saved["status"], "queued", "{saved}");

        // The successor has both. Quiet, it shows its queue before any run begins.
        let next = worker(dir.path());
        next.quiesce();
        next.start(h.clone()).await.unwrap();
        for id in [first, second] {
            let name = format!("doc.tester.run.{id}");
            let row = h.doc_get(&name).await.unwrap().unwrap().value;
            assert_eq!(row["status"], "queued", "{row}");
        }
        next.shutdown().await;
        assert!(events(&p, "evt.tester.run").is_empty());
        assert!(events(&p, "evt.tester.not_run").is_empty());
    }
}

/// hgl-ai#6359: the run has ended and its verdict is sent again beside it. A stop waits
/// for a send under way, but not for the time of the next one, which the successor makes.
#[tokio::test]
async fn a_stop_keeps_the_lock_until_a_retried_verdict_is_sent() {
    use crate::lock::FileLock;
    const VERDICT: &str = "evt.tester.verdict";

    let e = Examples::new();
    for sending in [true, false] {
        let mut p = Player::new(&e.roots()).unwrap();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("tester.lock");
        let lock = FileLock::try_lock(&path).unwrap().unwrap();
        let (built, server) = pack(&p).await;
        let h = p.connect("tester");
        let cut = cut::Cut::new(h.clone());
        let (w, mut service) = start_on(cut.clone(), &e, dir.path()).await;
        w.finish_discovery().await;
        p.hub.cut(VERDICT, 0);
        p.hub.cut(VERDICT, 0);
        deliver_build(&mut p, &mut service, &built).await;
        w.drained().await;
        assert_eq!(cut.attempts(VERDICT), 2);
        if sending {
            let held = p.hub.gate(&format!("publish:{VERDICT}"));
            p.clock.advance(chrono::Duration::seconds(1));
            held.reached().await;
            assert_eq!(cut.attempts(VERDICT), 3);
            // As `serve_lane` stops: nothing is at work, and yet the send is.
            w.quiesce();
            service.stop().await.unwrap();
            w.drained().await;
            {
                let stopped = async {
                    w.shutdown().await;
                    drop(lock);
                };
                tokio::pin!(stopped);
                assert!(futures::poll!(&mut stopped).is_pending());
                assert!(FileLock::try_lock(&path).unwrap().is_none());
                assert!(events(&p, VERDICT).is_empty());
                held.open();
                stopped.await;
            }
        } else {
            w.quiesce();
            service.stop().await.unwrap();
            // The hub clock stands still.
            w.shutdown().await;
            drop(lock);
            assert_eq!(cut.attempts(VERDICT), 2);
        }
        let run = format!("doc.tester.run.{GATE_RUN}");
        let left = h.doc_get(&run).await.unwrap().unwrap().value;
        assert_eq!(left["published"] == true, sending, "{left}");

        let _lock = FileLock::try_lock(&path).unwrap().unwrap();
        let (next, service) = start_on(cut.clone(), &e, dir.path()).await;
        next.drained().await;
        service.stop().await.unwrap();
        next.shutdown().await;
        assert_eq!(cut.attempts(VERDICT), 3);
        let verdicts = events(&p, VERDICT);
        assert_eq!(verdicts.len(), 1);
        assert_eq!(verdicts[0].body["id"], GATE_RUN);
        let run = h.doc_get(&run).await.unwrap().unwrap().value;
        assert_eq!(run["published"], true, "{run}");
        assert_eq!(run["status"], "pass", "{run}");
        server.abort();
    }
}

/// The kit has not published up yet, but recovered work is already fetching.
/// Stop must interrupt both waits. Losing the return write's reply and the
/// next read must leave the durable queue intact.
#[tokio::test]
async fn stop_during_service_start_reconciles_a_lost_return_to_the_queue() {
    let e = Examples::new();
    let p = Player::new(&e.roots()).unwrap();
    let dir = tempfile::tempdir().unwrap();
    let h = p.connect("tester");
    let (built, _) = pack_files(&p, BTreeMap::new()).await;
    let tester = Tester::new(Contracts::open(&e.roots()).unwrap(), worker(dir.path()));
    let ctx = Ctx {
        unit: "tester".into(),
        hub: h.clone(),
    };
    assert_eq!(tester.handle(&ctx, &message(&built)).await, Handled::Done);
    let cut = cut::Cut::new(h.clone());
    cut.stall_publish("evt.tester.up");
    let mut reads = p.connect("builder").requests("builder").await.unwrap();
    let (stop, signals) = futures::channel::mpsc::unbounded();
    let cfg = json!({"host":"test-a","root":dir.path()});
    let cfg = serde_json::from_value(cfg).unwrap();
    let slot = crate::cli::serve_lane(cut.clone(), cfg, signals, Lane::new);
    let served = tokio::spawn(slot);
    cut.publish_stalled.notified().await;
    reads.next().await.unwrap().unwrap().ack().await.unwrap();
    let name = format!("doc.tester.run.{GATE_RUN}");
    let mut record = h.doc_watch(&name).await.unwrap();
    until(&mut record, |r| r["fetching"]["file"] == 1).await;
    cut.lose_update_and_readback(&name);
    stop.unbounded_send(()).unwrap();
    cut.read_failed.notified().await;
    p.clock.advance(chrono::Duration::seconds(1));
    served.await.unwrap().unwrap();
    let row = h.doc_get(&name).await.unwrap().unwrap().value;
    assert_eq!(row["status"], "queued", "{row}");
    assert!(row["taking"].is_null());
    assert!(row.get("fetching").is_none());
    assert!(events(&p, "evt.tester.not_run").is_empty());
}

#[tokio::test]
async fn ending_a_restored_run_fences_dispatch_or_stops_its_step() {
    let e = Examples::new();
    for end_first in [true, false] {
        let mut p = Player::new(&e.roots()).unwrap();
        let dir = tempfile::tempdir().unwrap();
        let mut gate = Gate::new();
        let own = BTreeMap::from([(CHECK.to_owned(), gate.program.clone())]);
        let (built, server) = pack_with(&p, own).await;
        let h = p.connect("tester");
        let seed = worker(dir.path());
        let tester = Tester::new(Contracts::open(&e.roots()).unwrap(), seed);
        let ctx = Ctx {
            unit: "tester".into(),
            hub: h.clone(),
        };
        assert_eq!(tester.handle(&ctx, &message(&built)).await, Handled::Done);

        // The previous holder removed the partial files but its queue
        // update never reached the hub.
        let name = format!("doc.tester.run.{GATE_RUN}");
        let mut d = h.doc_get(&name).await.unwrap().unwrap();
        d.value["status"] = "running".into();
        d.value["taking"] = true.into();
        h.doc_update(&name, d.value, d.revision).await.unwrap();
        let index = dir.path().join("index");
        std::fs::create_dir_all(&index).unwrap();
        let marker = index.join(format!("{GATE_RUN}.return"));
        std::fs::write(&marker, b"").unwrap();
        let restore = p.hub.gate(&format!("put:{name}"));
        let (w, mut service) = start_gated(&p, &e, dir.path(), &[&gate]).await;
        restore.reached().await;
        let mut rows = h.doc_watch(&name).await.unwrap();
        let mut ov = fixture(&p, "override.tester.v2", "end.json");
        ov["body"]["item"]["id"] = GATE_RUN.into();
        let reply = if end_first {
            // Let named read the run. Hold end's read after it looked
            // for a job, then allow the restore to register one.
            let read = format!("get:{name}");
            p.hub.gate(&read).open();
            let settling = p.hub.gate(&read);
            let before = p.hub.replies().len();
            let place = p.give_raw("override.tester.v2", &ov).unwrap();
            settling.reached().await;
            assert!(w.at_work().is_empty());
            restore.open();
            until(&mut rows, |r| r["status"] == "queued").await;
            assert_eq!(w.at_work(), [GATE_RUN]);
            assert!(marker.exists(), "dispatch entered the run during end");
            settling.open();
            let reply = answer(&p, &mut service, &ov, before, place).await;
            w.drained().await;
            assert!(events(&p, "req.builder.artifact").is_empty());
            reply
        } else {
            restore.open();
            gate.reached(until(&mut rows, |r| r["published"] == true))
                .await;
            let cancel = w.run_cancel(GATE_RUN);
            let reply = ask(&mut p, &mut service, "override.tester.v2", &ov).await;
            assert!(cancel.is_cancelled());
            assert!(w.at_work().is_empty());
            reply
        };
        assert_eq!(reply, Reply::done());
        let ended = h.doc_get(&name).await.unwrap().unwrap().value;
        assert_eq!(ended["status"], "not-run");
        assert_eq!(ended["reason"], "ended");
        if !end_first {
            assert_eq!(ended["steps"][0]["status"], "stopped");
        }
        assert!(!marker.exists());
        service.stop().await.unwrap();
        w.shutdown().await;
        server.abort();
    }
}

/// Only the second slot can get the files. A stalled queue update must
/// not delay the other runs, and all sixteen ids must get verdicts.
#[tokio::test]
async fn a_pair_hands_sixteen_pending_reads_to_the_next_slot() {
    let e = Examples::new();
    let p = Player::new(&e.roots()).unwrap();
    let dir = tempfile::tempdir().unwrap();
    let h = p.connect("tester");
    let (built, mut files) = pack_files(&p, BTreeMap::new()).await;
    let mut gate = Gate::new();
    let pipes = gate.pipes();
    let step = std::time::Duration::from_secs(60);
    let recipe = files.get_mut("artifacts/pack/tests.toml").unwrap();
    let text = std::str::from_utf8(recipe).unwrap();
    let command = format!("name='unit'\ntime='{}s'", step.as_secs());
    *recipe = text.replace("name='unit'", &command).into_bytes();
    let seed = worker(dir.path());
    seed.quiesce();
    let tester = Tester::new(Contracts::open(&e.roots()).unwrap(), seed);
    let ctx = Ctx {
        unit: "tester".into(),
        hub: h.clone(),
    };
    for i in 1..=16 {
        let id = format!("20261219-0905{i:02}-ab12cd");
        let event = another(&p, &built, &id, |b| {
            b["purpose"] = "artifact".into();
            b["base_sha"] = b["head"].clone();
            b["version"] = b["head"].clone();
        })
        .await;
        assert_eq!(tester.handle(&ctx, &message(&event)).await, Handled::Done);
    }
    let runs = crate::service::records(h.as_ref()).await.unwrap();
    assert_eq!(runs.len(), 16);
    assert!(runs.iter().all(|r| r["status"] == "queued"));

    let build = runs[0]["build"].as_str().unwrap();
    files.insert(format!("{build}:{CHECK}"), gate.program.clone());
    let start_slot = || {
        let cfg = json!({"host":"test-a","root":dir.path(),"resources":{"slots":16}});
        let (signal, signals) = futures::channel::mpsc::unbounded();
        let cfg = serde_json::from_value(cfg).unwrap();
        let pipes = pipes.clone();
        let slot = crate::cli::serve_lane(h.clone(), cfg, signals, move |cfg| {
            let mut lane = Lane::new(cfg)?;
            lane.launcher.marks.push(pipes);
            Ok(lane)
        });
        (signal, tokio::spawn(slot))
    };
    // A pending stop and an immediately available root must choose the stop.
    let (stop, offered) = start_slot();
    stop.unbounded_send(()).unwrap();
    offered.await.unwrap().unwrap();
    assert!(events(&p, "evt.tester.run").is_empty());

    let slow = p.connect("builder");
    let mut reads = slow.requests("builder").await.unwrap();
    let (stop, first) = start_slot();
    for _ in 0..16 {
        let delivery = reads.next().await.unwrap().unwrap();
        // The builder took the request but has not sent a single byte.
        delivery.ack().await.unwrap();
    }
    let mut resources = h.doc_watch("doc.tester.resources.test-a").await.unwrap();
    until(&mut resources, |r| r["used"] == 16).await;
    let mut lease = h.doc_watch("doc.tester.standby.test-a").await.unwrap();
    let (end, second) = start_slot();
    until(&mut lease, |r| r["standby_pid"].is_number()).await;
    let shown = crate::cli::client(h.as_ref(), "resources", &[], None)
        .await
        .unwrap();
    assert_eq!(shown.value[0]["running"].as_array().unwrap().len(), 16);
    let id = runs[0]["id"].as_str().unwrap();
    let status = crate::cli::client(h.as_ref(), "status", &[id.into()], None)
        .await
        .unwrap();
    assert!(status.value["handover"].as_str().unwrap().contains(id));
    assert!(status.text.contains("fetching artifact"));

    let mut record = h.doc_watch(&format!("doc.tester.run.{id}")).await.unwrap();
    drop(reads);
    // Hold a different run's return through both attempts at ownership.
    let stalled = runs[1]["id"].as_str().unwrap();
    let put = format!("put:doc.tester.run.{stalled}");
    let outgoing = p.hub.gate(&put);
    let incoming = p.hub.gate(&put);
    let before = std::time::Instant::now();
    stop.unbounded_send(()).unwrap();
    outgoing.reached().await;
    p.clock.advance(chrono::Duration::seconds(5));
    first.await.unwrap().unwrap();
    incoming.reached().await;
    let server = builder(&p, files).await;
    // A pipe from inside the successor's packed program proves a real step
    // has started. Compare the entire pause with that step's recipe budget.
    gate.reached(until(&mut record, |r| r["published"] == true))
        .await;
    let pause = before.elapsed();
    incoming.open();
    gate.open();
    // test-sleeps: exception: #6265 measures the real pause after the step signals its start.
    assert!(pause < step, "handover took {pause:?}, step limit {step:?}");
    for r in runs {
        let key = format!("doc.tester.run.{}", r["id"].as_str().unwrap());
        let mut record = h.doc_watch(&key).await.unwrap();
        let done = until(&mut record, |r| r["published"] == true).await;
        assert_eq!(done["status"], "pass", "{done}");
    }
    end.unbounded_send(()).unwrap();
    second.await.unwrap().unwrap();
    server.abort();
    assert_eq!(events(&p, "evt.tester.verdict").len(), 16);
    assert_eq!(events(&p, "evt.tester.run").len(), 32);
    assert!(events(&p, "evt.tester.not_run").is_empty());
}

#[tokio::test(start_paused = true)]
async fn standby_stop_before_or_during_grant_skips_takeover() {
    use crate::lock::FileLock;
    for before in [true, false] {
        let e = Examples::new();
        let p = Player::new(&e.roots()).unwrap();
        let dir = tempfile::tempdir().unwrap();
        let w = worker(dir.path());
        let h = p.connect("tester");
        let stop = tokio::sync::Notify::new();
        if before {
            stop.notify_one();
        }
        let path = dir.path().join("tester.lock");
        let grant = async {
            assert!(!before, "polled a grant with stop already ready");
            let guard = FileLock::lock(&path)?;
            stop.notify_one();
            Ok(guard)
        };
        let mut lock = None;
        let mut stops = crate::cli::service_stop(stop.notified());
        let active = crate::cli::take_over(&w, &h, &mut stops, &mut lock, grant)
            .await
            .unwrap();
        assert!(!active && w.at_work().is_empty());
        assert!(
            h.doc_get("doc.tester.resources.test-a")
                .await
                .unwrap()
                .is_none()
        );
        w.shutdown().await;
        drop(lock);
        assert!(FileLock::try_lock(&path).unwrap().is_some());
    }
}

#[tokio::test(start_paused = true)]
async fn stop_in_last_recovery_read_leaves_work_queued() {
    for standby in [false, true] {
        stop_during_recovery(standby).await;
    }
}

async fn stop_during_recovery(standby: bool) {
    use crate::lock::FileLock;
    let e = Examples::new();
    let p = Player::new(&e.roots()).unwrap();
    let dir = tempfile::tempdir().unwrap();
    let w = worker(dir.path());
    let h = cut::Cut::new(p.connect("tester"));
    let key = format!("doc.tester.run.{GATE_RUN}");
    let row = json!({"id":GATE_RUN,"host":"test-a","status":"queued"});
    h.doc_create(&key, row.clone()).await.unwrap();
    let stop = Arc::new(tokio::sync::Notify::new());
    // Recovery reads the queue in one held snapshot. Signal in the poll
    // that opens it and returns the queued rows to the worker.
    *h.stop_on_hold.lock().unwrap() = Some(("doc.tester.run.".into(), stop.clone()));
    let mut lock = None;
    let path = dir.path().join("tester.lock");
    let hub: Arc<dyn Hub> = h.clone();
    let active = if standby {
        let mut stops = crate::cli::service_stop(stop.notified());
        let grant = async { FileLock::lock(&path) };
        crate::cli::take_over(&w, &hub, &mut stops, &mut lock, grant).await
    } else {
        lock = Some(FileLock::lock(&path).unwrap());
        crate::cli::begin_unless_stopped(&w, &hub, stop.notified()).await
    }
    .unwrap();
    assert!(lock.is_some());
    assert!(h.stop_on_hold.lock().unwrap().is_none());
    assert!(w.at_work().is_empty(), "dispatched {:?}", w.at_work());
    assert!(!active);
    w.shutdown().await;
    assert_eq!(h.doc_get(&key).await.unwrap().unwrap().value, row);
}

/// One run runs, one waits for its place and one for its result. After the
/// stop the first finishes, and the next start has the two others.
#[tokio::test]
async fn a_stop_finishes_what_runs_and_leaves_what_waits_to_the_next_start() {
    let e = Examples::new();
    let manifest = UnitToml::load(&e.manifest()).unwrap();
    let mut p = Player::new(&e.roots()).unwrap();
    p.limit_reads(&manifest);
    let dir = tempfile::tempdir().unwrap();
    let mut gate = Gate::new();
    let own = BTreeMap::from([(CHECK.to_owned(), gate.program.clone())]);
    let (built, server) = pack_with(&p, own).await;
    let h = p.connect("tester");
    let (w, mut service) = start_gated(&p, &e, dir.path(), &[&gate]).await;
    deliver_build(&mut p, &mut service, &built).await;
    let first = format!("doc.tester.run.{GATE_RUN}");
    let mut first = h.doc_watch(&first).await.unwrap();
    until(&mut first, runs_unit).await;

    let artifact = another(&p, &built, "20261219-090503-ab12cd", |b| {
        b["purpose"] = "artifact".into();
        b["base_sha"] = b["head"].clone();
        b["version"] = b["head"].clone();
    });
    let artifact = artifact.await;
    deliver_build(&mut p, &mut service, &artifact).await;
    let place = "waits for a free place: test-a has 1 test run at a time";
    let second = run_of(h.as_ref(), &artifact["body"]["id"]).await;
    let mut second = h.doc_watch(&second).await.unwrap();
    until(&mut second, |r| waits(r, Some(1), place)).await;
    let of = built["body"]["id"].clone();
    let same = another(&p, &built, "20261219-090501-ab12cd", |b| {
        b["reused"] = json!({"from":of,"host":"host-a","how":"pass"});
    });
    let same = same.await;
    deliver_build(&mut p, &mut service, &same).await;
    let third = run_of(h.as_ref(), &same["body"]["id"]).await;
    let mut third = h.doc_watch(&third).await.unwrap();
    let result = format!("waits for test run {GATE_RUN} of the same build");
    until(&mut third, |r| waits(r, None, &result)).await;

    w.quiesce();
    service.stop().await.unwrap();
    // A place, or the result, is free for the others from here on.
    gate.open();
    w.drained().await;
    let passed = until(&mut first, |r| r["status"] != "running").await;
    assert_eq!(passed["status"], "pass", "{passed}");
    assert_eq!(events(&p, "evt.tester.verdict").len(), 1);
    // Its start and its end. Nothing else began, or ended.
    assert_eq!(events(&p, "evt.tester.run").len(), 2);
    assert!(events(&p, "evt.tester.not_run").is_empty());
    w.shutdown().await;
    for build in [&artifact, &same] {
        let name = run_of(h.as_ref(), &build["body"]["id"]).await;
        let row = h.doc_get(&name).await.unwrap().unwrap().value;
        assert_eq!(row["status"], "queued", "{row}");
    }

    let (w, service) = start_gated(&p, &e, dir.path(), &[&gate]).await;
    until(&mut second, runs_unit).await;
    gate.open();
    until(&mut second, |r| r["status"] == "pass").await;
    let answered = until(&mut third, |r| r["status"] == "pass").await;
    assert_eq!(answered["reused"]["from"], GATE_RUN);
    w.drained().await;
    service.stop().await.unwrap();
    w.shutdown().await;
    server.abort();
    let errors = p.check_published(&manifest);
    assert!(errors.is_empty(), "{errors:?}");
}

/// The service itself: it ends with its run, or at the second signal without.
#[tokio::test]
async fn serve_ends_with_its_run_or_at_the_second_signal() {
    for again in [false, true] {
        let e = Examples::new();
        let mut p = Player::new(&e.roots()).unwrap();
        let dir = tempfile::tempdir().unwrap();
        let mut gate = Gate::new();
        let own = BTreeMap::from([(CHECK.to_owned(), gate.program.clone())]);
        let (built, server) = pack_with(&p, own).await;
        let h = p.connect("tester");
        let cfg = json!({"host":"test-a","root":dir.path()});
        let cfg = serde_json::from_value(cfg).unwrap();
        let (signal, signals) = futures::channel::mpsc::unbounded();
        let pipes = gate.pipes();
        let granted = |cfg| -> anyhow::Result<Lane> {
            let mut lane = Lane::new(cfg)?;
            lane.launcher.marks.push(pipes);
            Ok(lane)
        };
        let served = tokio::spawn(crate::cli::serve_lane(h.clone(), cfg, signals, granted));
        let run = format!("doc.tester.run.{GATE_RUN}");
        let mut record = h.doc_watch(&run).await.unwrap();
        p.give_raw("evt.builder.built.v1", &built).unwrap();
        until(&mut record, runs_unit).await;
        // The signal finds the program at its gate.
        let ended = until(&mut record, |r| r["published"] == true);
        gate.reached(ended).await;
        signal.unbounded_send(()).unwrap();
        if again {
            signal.unbounded_send(()).unwrap();
        } else {
            gate.open();
        }
        let done = served.await.unwrap().unwrap();
        assert_eq!(done.value, json!({"stopped":true}));
        let ended = h.doc_get(&run).await.unwrap().unwrap().value;
        assert_eq!(ended["published"], true, "{ended}");
        if again {
            assert_eq!(ended["status"], "not-run");
            assert_eq!(ended["not_run_cause"], "ended");
            assert_eq!(ended["steps"][0]["status"], "stopped");
        } else {
            assert_eq!(ended["status"], "pass", "{ended}");
        }
        server.abort();
    }
}

/// Give the build of an artifact after `built`, and wait until there are `verdicts`.
async fn tested_next(p: &mut Player, built: &Value, verdicts: usize) -> Value {
    let next = another(p, built, "20261219-090503-ab12cd", |b| {
        b["purpose"] = "artifact".into();
        b["base_sha"] = b["head"].clone();
        b["version"] = b["head"].clone();
    })
    .await;
    p.give_raw("evt.builder.built.v1", &next).unwrap();
    p.hub
        .until(|_| events(p, "evt.tester.verdict").len() >= verdicts)
        .await;
    next
}

/// A service stop must wait even for publication. The standby shares the
/// root and consumer, so recovery must not issue the old verdict again.
#[tokio::test]
async fn service_roll_publishes_once_then_the_standby_runs_the_next_build() {
    use crate::cli::{serve_lane, service_stop};
    use tokio::sync::Notify;

    let e = Examples::new();
    let mut p = Player::new(&e.roots()).unwrap();
    let dir = tempfile::tempdir().unwrap();
    let (built, server) = pack(&p).await;
    let h = p.connect("tester");
    let slot = |stop: Arc<Notify>| {
        let cfg = serde_json::from_value(json!({"host":"test-a","root":dir.path()})).unwrap();
        serve_lane(
            h.clone(),
            cfg,
            service_stop(stop.notified_owned()),
            Lane::new,
        )
    };
    let stop = Arc::new(Notify::new());
    let old = slot(stop.clone());
    tokio::pin!(old);
    let publishing = p.hub.gate("publish:evt.tester.verdict");
    p.give_raw("evt.builder.built.v1", &built).unwrap();
    tokio::select! {
        () = publishing.reached() => {}
        ended = &mut old => panic!("old tester ended early: {ended:?}"),
    }
    let end = Arc::new(Notify::new());
    let new = tokio::spawn(slot(end.clone()));
    p.hub
        .until(|_| events(&p, "evt.tester.up").len() == 2)
        .await;
    stop.notify_one();
    assert!(futures::poll!(&mut old).is_pending());
    assert!(
        crate::lock::FileLock::try_lock(&dir.path().join("tester.lock"))
            .unwrap()
            .is_none()
    );
    publishing.open();
    old.await.unwrap();
    assert_eq!(events(&p, "evt.tester.verdict")[0].body["id"], GATE_RUN);

    let next = tested_next(&mut p, &built, 2).await;
    end.notify_one();
    new.await.unwrap().unwrap();
    let verdicts = events(&p, "evt.tester.verdict");
    assert_eq!(verdicts.len(), 2);
    assert_eq!(verdicts[1].body["build"], next["body"]["id"]);
    assert!(verdicts.iter().all(|m| m.body["status"] == "pass"));
    assert_eq!(
        p.hub
            .sent_calls()
            .iter()
            .filter(|(s, _)| s == "evt.tester.verdict")
            .count(),
        2
    );
    server.abort();
}

/// hgl-ai#7288: the program of the old tester runs on, with its cap, while the new one
/// takes over and tests another build.
#[tokio::test]
async fn a_program_of_the_old_tester_outlasts_the_start_of_the_next() {
    let e = Examples::new();
    let mut p = Player::new(&e.roots()).unwrap();
    let dir = tempfile::tempdir().unwrap();
    let mut gate = Gate::new();
    // Both steps fit in the memory that a busy host has left.
    let recipe = "repo='demo'\n[[step]]\nname='unit'\nrun='tests/check'\n\
        parser='cargo'\nmemcap_gb=1\n";
    let own = BTreeMap::from([("artifacts/pack/tests.toml".into(), recipe.into())]);
    let (built, mut files) = pack_files(&p, own).await;
    let build = built["body"]["id"].as_str().unwrap();
    files.insert(format!("{build}:{CHECK}"), gate.program.clone());
    let server = builder(&p, files).await;
    let h = p.connect("tester");
    let slot = || {
        let resources = json!({"slots":2,"concurrency":1,"step_reserve_gib":0});
        let cfg = json!({"host":"test-a","root":dir.path(),"resources":resources});
        let (signal, signals) = futures::channel::mpsc::unbounded();
        let pipes = gate.pipes();
        let served = crate::cli::serve_lane(
            h.clone(),
            serde_json::from_value(cfg).unwrap(),
            signals,
            move |cfg| {
                let mut lane = Lane::new(cfg)?;
                lane.launcher.marks.push(pipes);
                Ok(lane)
            },
        );
        (signal, tokio::spawn(served))
    };
    let (stop, old) = slot();
    let run = format!("doc.tester.run.{GATE_RUN}");
    let mut first = h.doc_watch(&run).await.unwrap();
    let mut lease = h.doc_watch("doc.tester.standby.test-a").await.unwrap();
    p.give_raw("evt.builder.built.v1", &built).unwrap();
    until(&mut first, runs_unit).await;
    let (end, new) = slot();
    until(&mut lease, |r| r["standby_pid"].is_number()).await;
    gate.reached(until(&mut first, |r| r["published"] == true))
        .await;
    stop.unbounded_send(()).unwrap();

    let next = tested_next(&mut p, &built, 1).await;
    let verdict = &events(&p, "evt.tester.verdict")[0];
    assert_eq!(verdict.body["build"], next["body"]["id"]);
    assert_eq!(verdict.body["status"], "pass");
    assert!(!old.is_finished());
    let row = h.doc_get(&run).await.unwrap().unwrap().value;
    assert_eq!(row["status"], "running", "{row}");

    gate.open();
    old.await.unwrap().unwrap();
    let row = h.doc_get(&run).await.unwrap().unwrap().value;
    assert_eq!(
        (&row["status"], &row["published"]),
        (&json!("pass"), &json!(true))
    );
    end.unbounded_send(()).unwrap();
    new.await.unwrap().unwrap();
    assert_eq!(events(&p, "evt.tester.verdict").len(), 2);
    assert!(events(&p, "evt.tester.not_run").is_empty());
    server.abort();
}

/// hgl-ai#4642: a stop while the start waits for the cap of a former tester. The next
/// tester could not start beside that wait, so `tester.lock` is held to its end.
#[tokio::test]
async fn a_stop_keeps_the_lock_until_the_takeover_has_ended() {
    use crate::exec::record::{Container, Record, Records};
    use crate::lock::FileLock;
    use futures::StreamExt;
    use tokio::sync::Notify;

    let e = Examples::new();
    let p = Player::new(&e.roots()).unwrap();
    let dir = tempfile::tempdir().unwrap();
    let records = Records::new(dir.path().join("records"));
    let nonce = crate::exec::launch::new_nonce().unwrap();
    let left = records.create(Record {
        nonce: nonce.clone(),
        what: "step".into(),
        owner: std::process::id(),
        container: Container::CapSetup,
        roots: vec![],
        boot: None,
    });
    drop(left.unwrap());
    // As the cap does until it exits.
    let cap_path = records.dir().join(format!("{nonce}.cap"));
    let cap = FileLock::try_lock(&cap_path).unwrap().unwrap();

    let cfg = json!({"host":"test-a","root":dir.path()});
    let cfg = serde_json::from_value(cfg).unwrap();
    let (signal, signals) = futures::channel::mpsc::unbounded();
    let (waiting, taken) = (Arc::new(Notify::new()), Arc::new(Notify::new()));
    let (waits, takes) = (waiting.clone(), taken.clone());
    let program = crate::exec::own::running().unwrap();
    // The lane of `serve`, whose takeover tells that it waits for the cap.
    let lane = move |cfg| {
        let mut lane = Lane::of_service(cfg, program)?;
        lane.launcher.pause = Some(Arc::new(move || {
            waits.notify_one();
            drop(FileLock::lock(&cap_path).unwrap());
        }));
        Ok(lane)
    };
    let signals = signals.inspect(move |()| takes.notify_one());
    let served = crate::cli::serve_lane(p.connect("tester"), cfg, signals, lane);
    tokio::pin!(served);
    tokio::select! {
        done = &mut served => panic!("ended before the cap: {:?}", done.map(|d| d.value)),
        () = waiting.notified() => {}
    }
    signal.unbounded_send(()).unwrap();
    // `served` first: an end in the poll that takes the stop is shown.
    tokio::select! {
        biased;
        done = &mut served => panic!("ended before the cap: {:?}", done.map(|d| d.value)),
        () = taken.notified() => {}
    }
    let [lock, work] = ["tester.lock", "tester.work"].map(|name| dir.path().join(name));
    assert!(FileLock::try_lock(&lock).unwrap().is_none());
    // Shared by all that have not ended. This one says who takes work.
    assert!(FileLock::try_lock(&work).unwrap().is_none());
    drop(cap);
    let done = served.await.unwrap();
    assert_eq!(done.value, json!({"stopped":true}));
    assert!(FileLock::try_lock(&lock).unwrap().is_some());
    assert!(records.dead().unwrap().is_empty());
}

/// A stop during startup cleanup holds the root until the scratch can be reused.
#[tokio::test]
async fn a_stop_keeps_the_lock_until_startup_scratch_cleanup_has_ended() {
    use crate::lock::FileLock;
    use tokio::sync::oneshot;

    let e = Examples::new();
    let p = Player::new(&e.roots()).unwrap();
    let dir = tempfile::tempdir().unwrap();
    let scratch = tempfile::tempdir().unwrap();
    let cfg = json!({
        "host": "test-a",
        "root": dir.path(),
        "scratch": scratch.path(),
        "scratch_free_gib": 0,
    });
    let (signal, signals) = futures::channel::mpsc::unbounded();
    let (reached, cleanup) = oneshot::channel();
    let (release, resume) = oneshot::channel();
    let granted = |cfg| -> anyhow::Result<Lane> {
        let mut lane = Lane::new(cfg)?;
        lane.place(GATE_RUN)?.expect("configured scratch");
        *lane.before_startup_clear.get_mut().unwrap() = Some(Box::new(move || {
            reached.send(()).unwrap();
            let _ = resume.blocking_recv();
        }));
        Ok(lane)
    };
    let served = crate::cli::serve_lane(
        p.connect("tester"),
        serde_json::from_value(cfg.clone()).unwrap(),
        signals,
        granted,
    );
    tokio::pin!(served);
    tokio::select! {
        cleanup = cleanup => cleanup.unwrap(),
        done = &mut served => panic!("serve ended before scratch cleanup: {:?}", done.err()),
    }
    signal.unbounded_send(()).unwrap();
    assert!(futures::poll!(&mut served).is_pending());
    let [lock, work] = ["tester.lock", "tester.work"].map(|name| dir.path().join(name));
    assert!(FileLock::try_lock(&lock).unwrap().is_none());
    // Shared by all that have not ended. This one says who takes work.
    assert!(FileLock::try_lock(&work).unwrap().is_none());

    release.send(()).unwrap();
    let done = served.await.unwrap();
    assert_eq!(done.value, json!({"stopped":true}));
    let _successor_lock = FileLock::try_lock(&lock).unwrap().unwrap();
    assert!(scratch.path().read_dir().unwrap().next().is_none());
    let successor = Lane::new(serde_json::from_value(cfg).unwrap()).unwrap();
    let fresh = successor.place(GATE_RUN).unwrap().unwrap();
    assert!(fresh.dir().is_dir());
}

/// What the kit's standby does while another tester has the lock, and after it opens.
#[tokio::test]
async fn a_standby_is_given_health_alone_until_it_is_opened() {
    use hgl_ai_kit::hub::memory::Ev;
    use std::time::Duration;

    let e = Examples::new();
    let mut p = Player::new(&e.roots()).unwrap();
    let dir = tempfile::tempdir().unwrap();
    let (built, server) = pack(&p).await;
    let h = p.connect("tester");
    let w = worker(dir.path());
    let (open, live) = tokio::sync::watch::channel(false);
    let mut service = Tester::service(h.clone())
        .boot(h.clock().now(), Some("test-a"))
        .host_file(&dir.path().join("host.toml"))
        .standby(live)
        .start(Tester::new(Contracts::open(&e.roots()).unwrap(), w.clone()))
        .await
        .unwrap();

    let built_place = p.give_raw("evt.builder.built.v1", &built).unwrap();
    let log = fixture(&p, "req.tester.log.v1", "step.json");
    let log = p.give_raw("req.tester.log.v1", &log).unwrap();
    let (asker, until) = (
        p.connect("operator"),
        h.clock().now() + chrono::Duration::minutes(5),
    );
    let health = hgl_ai_kit::Draft::new("req.tester.health", json!({}));
    let answer = asker.request(health, until).await.unwrap();
    let hgl_ai_kit::Answer::Reply(reply) = answer else {
        panic!("expected health reply");
    };
    assert!(reply.body["value"].to_string().contains("standby"));
    p.hub
        .until(|hub| hub.events(&log) == [Ev::Nak(Duration::from_secs(2))])
        .await;
    assert!(service.status().handled.is_empty());
    // The other tester would still be given the event.
    let filters = ["evt.builder.built".to_owned()];
    let mut other = h.consume("tester", &filters).await.unwrap();
    drop(other.next().await.unwrap().unwrap());
    drop(other);

    w.start(h.clone()).await.unwrap();
    open.send_replace(true);
    service
        .wait(|s| s.handled.iter().any(|(place, _, _)| place == &built_place))
        .await;
    // The hub has the returned request again after `[kit] return_after_s` (default 2 s).
    assert!(!service.status().settled.contains(&log));
    p.clock.advance(chrono::Duration::seconds(2));
    service.wait(|s| s.settled.contains(&log)).await;
    service.stop().await.unwrap();
    w.shutdown().await;
    server.abort();
}
