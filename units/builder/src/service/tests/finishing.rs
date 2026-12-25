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
    let beside = begin(&worker, &h).await;
    let row = get(h.as_ref(), FIRST).await.unwrap().value;
    assert_eq!(row["status"], "running", "{row}");

    let mut settled = worker.finished.subscribe();
    drop(old);
    let ended = following(&worker, &h, beside, settled.changed()).await;
    ended.unwrap();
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
        save(&h, FIRST, "running").await;
        let beside = begin(&worker, &h).await;
        let mut end = Box::pin(worker.end(h.as_ref(), FIRST));
        assert!(end.as_mut().now_or_never().is_none());
        let row = get(h.as_ref(), FIRST).await.unwrap().value;
        assert_eq!(row["status"], "running", "{row}");

        let mut d = get(h.as_ref(), FIRST).await.unwrap();
        d.value["status"] = last.into();
        h.doc_update(&d.name, d.value, d.revision).await.unwrap();
        if last == "queued" {
            old.release(FIRST);
        } else {
            drop(old);
        }
        let ended = following(&worker, &h, beside, end).await.unwrap().value;
        assert_eq!(ended["status"], "not-run", "{ended}");
        assert_eq!(ended["not_run_cause"], "ended", "{ended}");
        assert!(worker.active.lock().unwrap().is_empty());
        assert_eq!(worker.slots.available_permits(), 1);
    }
}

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
    let mut waits = Box::pin(places.both(1, Turn::Asked, task, &end));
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
    let runs = places.both(1, Turn::Asked, task(1), &end).await.unwrap();
    let mut stopped = Box::pin(places.stopped());
    assert!(stopped.as_mut().now_or_never().is_none());
    let mut waits = Box::pin(places.both(2, Turn::Asked, task(2), &end));
    assert!(waits.as_mut().now_or_never().is_none());
    drop(runs);
    let stopped = stopped.await;
    assert!(waits.as_mut().now_or_never().is_none());
    drop(stopped);
    assert!(waits.await.is_ok());
}

/// What the next builder sees of a build here. A checkout that is not free keeps the build
/// held after its end.
#[tokio::test(start_paused = true)]
async fn a_build_is_held_before_its_record_says_so_and_until_its_result_is_out() {
    // The first is refused before it needs a checkout. This lane has no tree to free the
    // checkout of the second.
    for (platform, kept) in [("windows", false), (std::env::consts::OS, true)] {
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
