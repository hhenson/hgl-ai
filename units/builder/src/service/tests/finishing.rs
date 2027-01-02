//! A builder beside others that still finish their builds (hgl-ai#4955). A registry of
//! files stands for such a process: what it held is free once it is dropped, as after a
//! kill.
use super::*;
use crate::live::Live;

/// What a start does with the builds of others, without its takeover of the lane.
async fn begin(worker: &Worker, h: &Bus) -> beside::Beside {
    let beside = worker.look_beside(h.as_ref()).await.unwrap();
    worker.reconcile_runs(h.clone()).await.unwrap();
    beside
}

async fn save(h: &Bus, id: &str, status: &str) {
    let mut r = record(id, status);
    r["head"] = "1".repeat(40).into();
    h.doc_create(&key(id), r).await.unwrap();
}

/// The other builder states `status` in the record of its build.
async fn state(h: &Bus, id: &str, status: &str) {
    let mut d = get(h.as_ref(), id).await.unwrap();
    d.value["status"] = status.into();
    d.value["published"] = true.into();
    h.doc_update(&d.name, d.value, d.revision).await.unwrap();
}

/// `end`, while `worker` follows the others.
async fn following<T>(
    worker: &Worker,
    h: &Bus,
    beside: beside::Beside,
    end: impl Future<Output = T>,
) -> T {
    tokio::select! {
        ended = worker.follow_beside(h, beside) => panic!("{ended:?}"),
        got = end => got,
    }
}

#[tokio::test]
async fn a_build_of_another_process_is_left_alone_until_that_lets_it_go() {
    let (_memory, h) = hub();
    let root = tempfile::tempdir().unwrap();
    let worker = worker(root.path()).await;
    let old = Live::new(root.path());
    assert!(old.take(FIRST).unwrap());
    save(&h, FIRST, "running").await;
    save(&h, SECOND, "queued").await;
    let before = get(h.as_ref(), FIRST).await.unwrap();
    let beside = begin(&worker, &h).await;
    worker.dispatch(h.clone(), FIRST.into());
    let own: Vec<_> = worker.active.lock().unwrap().keys().cloned().collect();
    assert_eq!(own, [SECOND]);
    let now = get(h.as_ref(), FIRST).await.unwrap();
    assert_eq!(now.revision, before.revision);
    // It has the one place of the host.
    assert_eq!(worker.slots.available_permits(), 0);
    let row = get(h.as_ref(), SECOND).await.unwrap().value;
    assert_eq!(row["status"], "queued", "{row}");

    state(&h, FIRST, "pass").await;
    old.release(FIRST);
    following(&worker, &h, beside, worker.drained()).await;
    let row = get(h.as_ref(), FIRST).await.unwrap().value;
    assert_eq!(row["status"], "pass", "{row}");
    // It has started, and this lane has no tree.
    let row = get(h.as_ref(), SECOND).await.unwrap().value;
    assert_eq!(row["status"], "not-run", "{row}");
    assert_eq!(worker.slots.available_permits(), 1);
}

#[tokio::test]
async fn a_build_whose_process_is_gone_is_ended_without_a_restart() {
    let (_memory, h) = hub();
    let root = tempfile::tempdir().unwrap();
    let worker = worker(root.path()).await;
    let old = Live::new(root.path());
    assert!(old.take(FIRST).unwrap());
    save(&h, FIRST, "running").await;
    let artifacts = root.path().join("artifacts");
    std::fs::create_dir_all(&artifacts).unwrap();
    let stage = crate::pack::stage(&artifacts, FIRST).unwrap().0.keep();
    let beside = begin(&worker, &h).await;
    assert!(stage.exists());
    let row = get(h.as_ref(), FIRST).await.unwrap().value;
    assert_eq!(row["status"], "running", "{row}");

    let mut settled = worker.finished.subscribe();
    drop(old);
    let ended = following(&worker, &h, beside, settled.changed()).await;
    ended.unwrap();
    assert!(!stage.exists());
    let row = get(h.as_ref(), FIRST).await.unwrap().value;
    assert_eq!(row["reason"], "builder restarted", "{row}");
    assert_eq!(worker.slots.available_permits(), 1);
}

/// An `end` writes nothing for such a build. One that goes back to the queue does not start.
#[tokio::test]
async fn an_end_waits_until_another_process_has_let_the_build_go() {
    for last in ["queued", "running"] {
        let (_memory, h) = hub();
        let root = tempfile::tempdir().unwrap();
        let worker = worker(root.path()).await;
        let old = Live::new(root.path());
        assert!(old.take(FIRST).unwrap());
        let mut r = record(FIRST, "running");
        r["landing"] = 12.into();
        h.doc_create(&key(FIRST), r).await.unwrap();
        let landed = ended_with(h.as_ref(), 9, json!([FIRST])).await;
        let landed = worker.record_landing(h.as_ref(), "demo", 12, landed);
        landed.await.unwrap();
        let beside = begin(&worker, &h).await;
        let mut end = Box::pin(worker.end(h.as_ref(), FIRST, None));
        assert!(end.as_mut().now_or_never().is_none());
        let row = get(h.as_ref(), FIRST).await.unwrap().value;
        assert_eq!(row["status"], "running", "{row}");

        let mut d = get(h.as_ref(), FIRST).await.unwrap();
        d.value["status"] = last.into();
        h.doc_update(&d.name, d.value, d.revision).await.unwrap();
        // What the look at the landing above has left.
        let _ = worker.retry_landing.notified().now_or_never();
        if last == "queued" {
            old.release(FIRST);
        } else {
            drop(old);
        }
        let ended = following(&worker, &h, beside, end).await.unwrap().value;
        assert_eq!(ended["status"], "not-run", "{ended}");
        assert_eq!(ended["not_run_cause"], "ended", "{ended}");
        // The landing was looked at again, and waits for another try of the build.
        let looked = worker.retry_landing.notified().now_or_never();
        assert!(looked.is_some(), "{last}");
        assert!(worker.active.lock().unwrap().is_empty());
        assert_eq!(worker.slots.available_permits(), 1);
    }
}

/// Neither the start nor a build of another task waits until that build goes.
#[tokio::test(start_paused = true)]
async fn a_landing_whose_task_another_process_still_builds_does_not_hold_up_the_start() {
    let mut site = Looks::new().await;
    site.worker.slots.resize(2, BTreeMap::new());
    let script = site.worker.lane.cfg.script.clone().unwrap();
    let (makes, made) = tokio::sync::oneshot::channel();
    *script.make.lock().unwrap() = Some(Box::new(move || {
        let _ = makes.send(());
    }));
    let old = Live::new(&site.worker.lane.cfg.root);
    assert!(old.take(FIRST).unwrap());
    let mut r = record(FIRST, "running");
    r["issue"] = 12.into();
    let r = placed(site.h.as_ref(), r).await;
    site.h.doc_create(&key(FIRST), r).await.unwrap();
    let mut landed = ended_with(site.h.as_ref(), 9, json!([])).await;
    landed["repo"] = "demo".into();
    landed["issue"] = 12.into();
    site.h.doc_create(Looks::LANDING, landed).await.unwrap();
    let mut other = record(SECOND, "queued");
    other["head"] = "1".repeat(40).into();
    other["issue"] = 13.into();
    site.h.doc_create(&key(SECOND), other).await.unwrap();
    let ownership = site.worker.start(site.h.clone()).await.unwrap();
    made.await.unwrap();
    assert!(site.worker.held_beside(FIRST));

    let wish = handover::end_doc(FIRST);
    let mut wishes = site.h.doc_watch(&wish).await.unwrap();
    site.next_look().await;
    while wishes.next().await.unwrap().unwrap().value.is_null() {}
    let landing = site.h.doc_get(Looks::LANDING).await.unwrap().unwrap().value;
    assert!(landing["done"].is_null(), "{landing}");
    // The other process does as it is asked.
    state(&site.h, FIRST, "pass").await;
    old.release(FIRST);
    site.done().await;
    assert!(site.h.doc_get(&wish).await.unwrap().is_none());
    ownership.abort();
}

/// Neither the hub nor the other process holds up a second stop.
#[tokio::test(start_paused = true)]
async fn a_second_stop_ends_a_landing_that_waits_for_another_process() {
    for away in [false, true] {
        let mut site = Looks::new().await;
        let old = Live::new(&site.worker.lane.cfg.root);
        assert!(old.take(FIRST).unwrap());
        let mut r = record(FIRST, "running");
        r["issue"] = 12.into();
        site.h.doc_create(&key(FIRST), r).await.unwrap();
        let mut landed = ended_with(site.h.as_ref(), 9, json!([])).await;
        landed["repo"] = "demo".into();
        landed["issue"] = 12.into();
        site.h.doc_create(Looks::LANDING, landed).await.unwrap();
        let asks = Arc::new(tokio::sync::Notify::new());
        let (asked, wish) = (asks.clone(), handover::end_doc(FIRST));
        let h = faulty::Faulty::picked(&site.h, move |_, name, _| {
            if name != wish {
                return faulty::Fault::No;
            }
            asked.notify_one();
            if away {
                faulty::Fault::Away
            } else {
                faulty::Fault::No
            }
        });
        let mut ownership = site.worker.start(h.clone()).await.unwrap();
        site.next_look().await;
        asks.notified().await;
        let mut handing = Box::pin(site.worker.hand_over(h.as_ref(), &mut ownership));
        assert!(handing.as_mut().now_or_never().is_none());
        site.worker.end_running();
        assert!(!handing.await);
        site.worker.drained().await;
        let row = get(site.h.as_ref(), FIRST).await.unwrap().value;
        assert_eq!(row["status"], "running", "{row}");
        ownership.abort();
    }
}

/// Both builders were killed after the wish: before the build's end was written, or after.
#[tokio::test]
async fn a_start_forgets_the_wish_to_end_a_build_that_has_ended() {
    let (_memory, h) = hub();
    let root = tempfile::tempdir().unwrap();
    let worker = worker(root.path()).await;
    let old = Live::new(root.path());
    assert!(old.take(THIRD).unwrap());
    for id in [FIRST, SECOND, THIRD] {
        save(&h, id, "running").await;
        worker.ask_end(h.as_ref(), id, None).await.unwrap();
    }
    state(&h, SECOND, "pass").await;
    let _beside = begin(&worker, &h).await;
    let row = get(h.as_ref(), FIRST).await.unwrap().value;
    assert_eq!(row["not_run_cause"], "ended", "{row}");
    // Another process still runs the third one, and is to see it.
    for (id, stays) in [(FIRST, false), (SECOND, false), (THIRD, true)] {
        let asked = worker.end_asked(h.as_ref(), id).await.unwrap();
        assert_eq!(asked, stays, "{id}");
    }
}

/// The look at the start comes while the system still ends that process: the build's file is
/// free already, and the process's own is not.
#[tokio::test]
async fn a_build_of_a_dying_process_is_not_settled_before_that_is_gone() {
    let (_memory, h) = hub();
    let root = tempfile::tempdir().unwrap();
    let worker = worker(root.path()).await;
    let old = Live::new(root.path());
    assert!(old.take(FIRST).unwrap());
    save(&h, FIRST, "running").await;
    old.lose(FIRST);
    let before = get(h.as_ref(), FIRST).await.unwrap();
    let beside = begin(&worker, &h).await;
    let now = get(h.as_ref(), FIRST).await.unwrap();
    assert_eq!(now.revision, before.revision);
    assert!(worker.held_beside(FIRST));
    assert_eq!(worker.slots.available_permits(), 0);

    let mut settled = worker.finished.subscribe();
    drop(old);
    let ended = following(&worker, &h, beside, settled.changed()).await;
    ended.unwrap();
    let row = get(h.as_ref(), FIRST).await.unwrap().value;
    assert_eq!(row["reason"], "builder restarted", "{row}");
    assert_eq!(worker.slots.available_permits(), 1);
}

/// The builder that follows it ends too, before the process is gone.
#[tokio::test]
async fn a_build_of_a_dying_process_is_still_held_for_the_next_builder() {
    let (memory, h) = hub();
    let root = tempfile::tempdir().unwrap();
    let first = worker(root.path()).await;
    let old = Live::new(root.path());
    assert!(old.take(FIRST).unwrap());
    save(&h, FIRST, "running").await;
    old.lose(FIRST);
    let before = get(h.as_ref(), FIRST).await.unwrap();
    let beside = begin(&first, &h).await;
    let mut waits = first.beside.waits.subscribe();
    // For the process, and for its build.
    let both = async { waits.wait_for(|waits| *waits == 2).await.map(drop) };
    following(&first, &h, beside, both).await.unwrap();
    let others = Live::new(root.path()).others().unwrap();
    let builds: Vec<_> = others.builds.iter().map(|held| &held.build).collect();
    assert_eq!(builds, [FIRST]);
    drop(others);

    let next = worker(root.path()).await;
    let beside = begin(&next, &h).await;
    let now = get(h.as_ref(), FIRST).await.unwrap();
    assert_eq!(now.revision, before.revision);
    assert!(next.held_beside(FIRST));
    let mut settled = next.finished.subscribe();
    drop(old);
    let ended = following(&next, &h, beside, settled.changed()).await;
    ended.unwrap();
    let row = get(h.as_ref(), FIRST).await.unwrap().value;
    assert_eq!(row["reason"], "builder restarted", "{row}");
    let told = memory.stored();
    let told = told.iter().filter(|s| s.subject == "evt.builder.not_run");
    assert_eq!(told.count(), 1);
    assert!(Live::new(root.path()).others().unwrap().builds.is_empty());
}

/// The commands of that process may still write in the roots that all share.
#[tokio::test]
async fn no_build_starts_until_the_commands_of_a_killed_process_are_ended() {
    let (_memory, h) = hub();
    let root = tempfile::tempdir().unwrap();
    let mut worker = worker(root.path()).await;
    worker.slots = queue::Places::new(3);
    let old = Live::new(root.path());
    assert!(old.take(FIRST).unwrap());
    save(&h, FIRST, "running").await;
    let beside = begin(&worker, &h).await;
    let end = Cancel::default();
    let task = Some(("demo".to_owned(), 1));
    let mut waits = Box::pin(worker.slots.both(1, rank::of("iterate"), task, &end));
    let check = async {
        let ending = worker.beside.leaving.lock().await;
        drop(old);
        worker.slots.paused().await;
        assert!(worker.held_beside(FIRST));
        assert!(waits.as_mut().now_or_never().is_none());
        drop(ending);
        waits.await.unwrap()
    };
    let _runs = following(&worker, &h, beside, check).await;
}

/// The thread cannot be stopped, so neither a build nor another builder may start before it
/// has finished.
#[tokio::test]
async fn a_recovery_that_nobody_waits_for_keeps_the_places_closed_until_it_has_finished() {
    let (_memory, h) = hub();
    let root = tempfile::tempdir().unwrap();
    let worker = worker(root.path()).await;
    let (begun, mut begins) = tokio::sync::mpsc::unbounded_channel();
    let (go, going) = std::sync::mpsc::channel::<()>();
    let going = Arc::new(Mutex::new(going));
    let recovery = Arc::new(worker.recovery().await);
    let work = move |_: &Lane| {
        begun.send(()).unwrap();
        going.lock().unwrap().recv().unwrap();
        Ok(())
    };
    tokio::select! {
        done = worker.until_done(h.as_ref(), &recovery, work) => panic!("{done:?}"),
        begun = begins.recv() => begun.unwrap(),
    }
    drop(recovery);
    let end = Cancel::default();
    let mut waits = Box::pin(worker.slots.both(1, rank::of("iterate"), None, &end));
    let mut ended = Box::pin(worker.recovery_ended());
    assert!(waits.as_mut().now_or_never().is_none());
    assert!(ended.as_mut().now_or_never().is_none());
    go.send(()).unwrap();
    ended.await;
    assert!(waits.await.is_ok());
}

/// The owner task can end with an error of the hub, which fences nothing. The stop follows
/// only later.
#[tokio::test]
async fn once_the_others_are_not_followed_no_build_starts_and_no_end_waits() {
    for control in ["active", "draining"] {
        let (_memory, h) = hub();
        let root = tempfile::tempdir().unwrap();
        let worker = worker(root.path()).await;
        let old = Live::new(root.path());
        assert!(old.take(FIRST).unwrap());
        let state = json!({"state":control});
        let doc = "doc.builder.control.host-a";
        h.doc_create(doc, state).await.unwrap();
        save(&h, FIRST, "running").await;
        save(&h, SECOND, "queued").await;
        let beside = begin(&worker, &h).await;
        // For the place that FIRST has, or for the end of the drain.
        let mut rows = h.doc_watch(&key(SECOND)).await.unwrap();
        while rows.next().await.unwrap().unwrap().value["queue_position"].is_null() {}
        let mut end = Box::pin(worker.end(h.as_ref(), FIRST, None));
        assert!(end.as_mut().now_or_never().is_none());
        let mut follows = Box::pin(worker.follow_beside(&h, beside));
        assert!(follows.as_mut().now_or_never().is_none());
        drop(follows);
        let error = end.await.unwrap_err().to_string();
        assert!(error.contains("this builder stops"), "{error}");
        // The place is free, and the queued build neither takes it nor waits for the stop.
        worker.drained().await;
        assert_eq!(worker.slots.available_permits(), 1);
        let row = get(h.as_ref(), SECOND).await.unwrap().value;
        assert_eq!(row["status"], "queued", "{row}");
        let row = get(h.as_ref(), FIRST).await.unwrap().value;
        assert_eq!(row["status"], "running", "{row}");
    }
}

crate::integration_items!("src_service_tests_finishing.rs");

/// A second roll while the first old builder still finishes: three processes.
#[tokio::test]
async fn the_places_of_all_builders_add_up() {
    let (_memory, h) = hub();
    let root = tempfile::tempdir().unwrap();
    let mut worker = worker(root.path()).await;
    worker.slots = queue::Places::new(3);
    let (first, second) = (Live::new(root.path()), Live::new(root.path()));
    assert!(first.take(FIRST).unwrap() && second.take(SECOND).unwrap());
    save(&h, FIRST, "running").await;
    save(&h, SECOND, "running").await;
    let beside = begin(&worker, &h).await;
    assert_eq!(worker.slots.available_permits(), 1);
    state(&h, FIRST, "pass").await;
    first.release(FIRST);
    let mut settled = worker.finished.subscribe();
    let both = async {
        settled.changed().await.unwrap();
        assert!(worker.held_beside(SECOND) && !worker.held_beside(FIRST));
        assert_eq!(worker.slots.available_permits(), 2);
        drop(second);
        settled.changed().await.unwrap();
        assert_eq!(worker.slots.available_permits(), 3);
    };
    following(&worker, &h, beside, both).await;
}

/// A setting can have fallen, and a build that waits for another's result has no place.
#[tokio::test(start_paused = true)]
async fn more_builds_of_others_than_places_let_none_start_until_enough_have_ended() {
    let places = queue::Places::new(1);
    let task = Some(("demo".to_owned(), 1));
    let (first, second) = (
        places.beside(Some(task.clone())),
        places.beside(Some(task.clone())),
    );
    let end = Cancel::default();
    let mut waits = Box::pin(places.both(1, rank::of("iterate"), task, &end));
    assert!(waits.as_mut().now_or_never().is_none());
    drop(first);
    assert!(waits.as_mut().now_or_never().is_none());
    drop(second);
    assert!(waits.await.is_ok());
}

#[tokio::test(start_paused = true)]
async fn no_build_starts_while_the_roots_are_replaced() {
    let places = queue::Places::new(2);
    let end = Cancel::default();
    let task = |n: u64| Some(("demo".to_owned(), n));
    let runs = places
        .both(1, rank::of("iterate"), task(1), &end)
        .await
        .unwrap();
    let stopped = places.pause();
    assert!(stopped.idle().now_or_never().is_none());
    let mut waits = Box::pin(places.both(2, rank::of("iterate"), task(2), &end));
    assert!(waits.as_mut().now_or_never().is_none());
    drop(runs);
    stopped.idle().await;
    assert!(waits.as_mut().now_or_never().is_none());
    drop(stopped);
    assert!(waits.await.is_ok());
}

/// What the next builder sees of a build here. A checkout that is not free keeps the build
/// held after its end.
#[tokio::test(start_paused = true)]
async fn a_build_is_held_before_its_record_says_so_and_until_its_result_is_out() {
    // The first is refused before it needs a checkout. This lane has no tree to free the
    // checkout of the second. The scripted host is Linux on every machine.
    for (platform, kept) in [("windows", false), ("linux", true)] {
        let (memory, h) = hub();
        let root = tempfile::tempdir().unwrap();
        let worker = worker(root.path()).await;
        let mut r = record(FIRST, "queued");
        r["head"] = "1".repeat(40).into();
        r["asked"] = json!({"request":{"body":{"platform":platform}}});
        h.doc_create(&key(FIRST), r).await.unwrap();
        let held = || Live::new(root.path()).others().unwrap().builds.len();
        let put = format!("put:{}", key(FIRST));
        let mut last = memory.gate(&put);
        worker.dispatch(h.clone(), FIRST.into());
        assert_eq!(held(), 0);
        last.reached().await;
        assert_eq!(held(), 1);
        // The last write says that the result is published.
        while pending(&get(h.as_ref(), FIRST).await.unwrap().value) {
            let next = memory.gate(&put);
            last.open();
            next.reached().await;
            last = next;
        }
        assert_eq!(held(), 1);
        last.open();
        worker.drained().await;
        assert_eq!(worker.kept.has(FIRST), kept);
        assert_eq!(held(), usize::from(kept));
    }
}
