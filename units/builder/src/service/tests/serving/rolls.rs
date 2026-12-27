//! hgl-ai#4955: a builder that stops lets `builder.lock` go and finishes its builds.
use super::*;
use crate::lock::FileLock;

const LINT: &str = "[[step]]\nname='lint'\nrun='true'\n";

/// What [`Worker::start`] gives, for a worker that was never started.
fn no_owner_task() -> tokio::task::JoinHandle<Result<()>> {
    tokio::spawn(std::future::pending())
}

fn exited(site: &Site) -> bool {
    let tree = site.script.tree.lock().unwrap();
    tree.events.contains(&json!("exited"))
}

/// A new owner document ends the builds only while this builder has the lock: then it is of
/// a builder with another root or on another machine.
#[tokio::test(start_paused = true)]
async fn a_new_owner_ends_the_builds_only_until_the_lock_is_let_go() {
    for free in [false, true] {
        let site = Site::new(LINT).await;
        let h = site.h.as_ref();
        let (up, go) = site.hold_step();
        h.doc_create(&key(FIRST), site.ask(FIRST)).await.unwrap();
        let (stop, stops) = futures::channel::mpsc::unbounded();
        let cfg = site.worker.lane.cfg.clone();
        let lock = cfg.root.join("builder.lock");
        let mut served = std::pin::pin!(crate::cli::serve(site.h.clone(), cfg, stops));
        tokio::select! {
            ended = &mut served => panic!("{:?}", ended.err()),
            row = site.ended(FIRST) => panic!("ended before the step started: {row}"),
            up = up => up.unwrap(),
        }
        assert!(FileLock::try_lock(&lock).unwrap().is_none());
        if free {
            stop.unbounded_send(()).unwrap();
            tokio::select! {
                ended = &mut served => panic!("{:?}", ended.err()),
                lock = standby::lock(lock) => drop(lock.unwrap()),
            }
        }
        let owner = owner::owner_doc("host-a");
        owner::replace(h, &owner, json!({"epoch":i64::MAX}))
            .await
            .unwrap();
        if free {
            go.send(()).unwrap();
            served.await.unwrap();
            assert_eq!(site.saved(FIRST).await["status"], "pass");
        } else {
            // Nobody lets the step go on: the cancel ends it.
            let error = served.await.err().unwrap().to_string();
            assert_eq!(error, "successor took over");
            assert_eq!(site.saved(FIRST).await["status"], "running");
        }
        assert_eq!(exited(&site), !free);
    }
}

#[tokio::test(start_paused = true)]
async fn the_next_builder_has_a_build_ended_by_the_one_that_runs_it() {
    let site = Site::new(LINT).await;
    let h = site.h.as_ref();
    let (up, _go) = site.hold_step();
    h.doc_create(&key(FIRST), site.ask(FIRST)).await.unwrap();
    let (stop, stops) = futures::channel::mpsc::unbounded();
    let cfg = site.worker.lane.cfg.clone();
    let lock = cfg.root.join("builder.lock");
    let mut served = std::pin::pin!(crate::cli::serve(site.h.clone(), cfg, stops));
    tokio::select! {
        ended = &mut served => panic!("{:?}", ended.err()),
        row = site.ended(FIRST) => panic!("ended before the step started: {row}"),
        up = up => up.unwrap(),
    }
    stop.unbounded_send(()).unwrap();
    let next = &site.worker;
    let ending = async {
        let _lock = standby::lock(lock).await.unwrap();
        let ownership = next.start(site.h.clone()).await.unwrap();
        assert!(next.held_beside(FIRST));
        assert_eq!(site.saved(FIRST).await["status"], "running");
        let ended = next.end(h, FIRST).await.unwrap().value;
        assert_eq!(ended["status"], "not-run", "{ended}");
        assert_eq!(ended["reason"], "ended", "{ended}");
        assert!(!next.held_beside(FIRST));
        ownership.abort();
    };
    let (served, ()) = tokio::join!(served, ending);
    served.unwrap();
    // The builder that ran it did it.
    assert!(exited(&site));
    let wish = h.doc_get(&handover::end_doc(FIRST)).await.unwrap();
    assert!(wish.is_none(), "{wish:?}");
    let told = site.memory.stored();
    let told = told.iter().filter(|s| s.subject == "evt.builder.not_run");
    assert_eq!(told.count(), 1);
}

/// Its end was asked for while the other builder put it back in the queue, and the one that
/// asked was killed.
#[tokio::test(start_paused = true)]
async fn a_queued_build_whose_end_was_asked_for_does_not_start() {
    let site = Site::new(LINT).await;
    let h = site.h.as_ref();
    h.doc_create(&key(FIRST), site.ask(FIRST)).await.unwrap();
    site.worker.ask_end(h, FIRST).await.unwrap();
    site.worker.reconcile_runs(site.h.clone()).await.unwrap();
    site.worker.drained().await;
    let row = site.saved(FIRST).await;
    assert_eq!(row["status"], "not-run", "{row}");
    assert_eq!(row["reason"], "ended", "{row}");
    assert!(!site.worker.end_asked(h, FIRST).await.unwrap());
}

/// It has let its place go to wait for another build, which gives no result.
#[tokio::test(start_paused = true)]
async fn a_build_that_needs_a_place_again_is_left_to_the_next_builder() {
    let site = Site::new(LINT).await;
    let h = site.h.as_ref();
    let (_, _busy) = follower_behind_a_failed_leader(&site).await;
    let mut task = no_owner_task();
    assert!(site.worker.hand_over(h, &mut task).await);
    site.worker.finish_held(h).await;
    let row = site.saved(SECOND).await;
    assert_eq!(row["status"], "queued", "{row}");
    assert!(!site.worker.live.holds(SECOND));

    let next = Worker::new(Lane::new(site.worker.lane.cfg.clone()).await.unwrap());
    next.reconcile_runs(site.h.clone()).await.unwrap();
    next.drained().await;
    let row = site.saved(SECOND).await;
    assert_eq!(row["status"], "pass", "{row}");
}

/// A stop overtakes the claim: the record says `running` once more, and then `queued`.
#[tokio::test(start_paused = true)]
async fn the_lock_stays_while_a_build_can_still_take_its_file() {
    let site = Site::new(LINT).await;
    let h = site.h.as_ref();
    h.doc_create(&key(FIRST), site.ask(FIRST)).await.unwrap();
    let claim = site.memory.gate(&format!("put:{}", key(FIRST)));
    site.worker.dispatch(site.h.clone(), FIRST.into());
    claim.reached().await;
    assert!(site.worker.live.holds(FIRST));
    let mut task = no_owner_task();
    let mut handing = Box::pin(site.worker.hand_over(h, &mut task));
    assert!(handing.as_mut().now_or_never().is_none());
    assert!(!site.worker.handed_over());
    claim.open();
    assert!(handing.await);
    site.worker.finish_held(h).await;
    let row = site.saved(FIRST).await;
    assert_eq!(row["status"], "queued", "{row}");
    assert!(!site.worker.live.holds(FIRST));
}

/// Nothing runs, so the stop does not wait for the hub.
#[tokio::test(start_paused = true)]
async fn an_idle_builder_lets_the_lock_go_while_the_hub_is_away() {
    let site = Site::new(LINT).await;
    let away = Faulty::picked(&site.h, |_, _, _| Fault::Away);
    let started = &site.worker.generation;
    started.store(1, std::sync::atomic::Ordering::SeqCst);
    let mut task = no_owner_task();
    assert!(site.worker.hand_over(away.as_ref(), &mut task).await);
}
