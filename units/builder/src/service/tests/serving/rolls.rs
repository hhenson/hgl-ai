//! hgl-ai#4955: a builder that stops lets `builder.lock` go and finishes its builds.
use super::*;
use crate::lock::FileLock;
use futures::future::LocalBoxFuture;
use hgl_ai_kit::command::Done;
use std::path::PathBuf;

const LINT: &str = "[[step]]\nname='lint'\nrun='true'\n";

/// What [`Worker::start`] gives, for a worker that was never started.
fn no_owner_task() -> tokio::task::JoinHandle<Result<()>> {
    tokio::spawn(std::future::pending())
}

fn exited(site: &Site) -> bool {
    let tree = site.script.tree.lock().unwrap();
    tree.events.contains(&json!("exited"))
}

/// The program that runs [`FIRST`], whose step is held.
struct Serving {
    served: LocalBoxFuture<'static, Result<Done>>,
    stop: futures::channel::mpsc::UnboundedSender<()>,
    lock: PathBuf,
    /// Lets the step pass, and so does a drop.
    go: oneshot::Sender<()>,
}

impl Site {
    async fn serving(&self) -> Serving {
        let (up, go) = self.hold_step();
        let row = self.ask(FIRST);
        self.h.doc_create(&key(FIRST), row).await.unwrap();
        let (stop, stops) = futures::channel::mpsc::unbounded();
        let cfg = self.worker.lane.cfg.clone();
        let lock = cfg.root.join("builder.lock");
        let mut served: LocalBoxFuture<_> = Box::pin(crate::cli::serve(
            self.h.clone(),
            cfg,
            stops,
            Default::default(),
        ));
        tokio::select! {
            ended = &mut served => panic!("{:?}", ended.err()),
            row = self.ended(FIRST) => panic!("ended before the step started: {row}"),
            up = up => up.unwrap(),
        }
        Serving {
            served,
            stop,
            lock,
            go,
        }
    }

    /// Once another builder is asked to end the build `id`.
    async fn end_wished(&self, id: &str) {
        let wish = handover::end_doc(id);
        let mut wishes = self.h.doc_watch(&wish).await.unwrap();
        while wishes.next().await.unwrap().unwrap().value.is_null() {}
    }
}

impl Serving {
    /// Stop it, and wait until another builder could take work.
    async fn hand_over(&mut self) {
        self.stop.unbounded_send(()).unwrap();
        tokio::select! {
            ended = &mut self.served => panic!("{:?}", ended.err()),
            lock = standby::lock(self.lock.clone()) => drop(lock.unwrap()),
        }
    }
}

/// A new owner document ends the builds only while this builder has the lock: then it is of
/// a builder with another root or on another machine.
#[tokio::test(start_paused = true)]
async fn a_new_owner_ends_the_builds_only_until_the_lock_is_let_go() {
    for free in [false, true] {
        let site = Site::new(LINT).await;
        let mut old = site.serving().await;
        assert!(FileLock::try_lock(&old.lock).unwrap().is_none());
        if free {
            old.hand_over().await;
        }
        let owner = owner::owner_doc("host-a");
        owner::replace(site.h.as_ref(), &owner, json!({"epoch":i64::MAX}))
            .await
            .unwrap();
        if free {
            old.go.send(()).unwrap();
            old.served.await.unwrap();
            assert_eq!(site.saved(FIRST).await["status"], "pass");
        } else {
            // Nobody lets the step go on: the cancel ends it.
            let error = old.served.await.err().unwrap().to_string();
            assert_eq!(error, "successor took over");
            assert_eq!(site.saved(FIRST).await["status"], "running");
        }
        assert_eq!(exited(&site), !free);
    }
}

/// A builder with another root takes the record after the lock was let go.
#[tokio::test(start_paused = true)]
async fn a_later_owner_of_a_build_ends_its_step_also_after_the_lock_is_let_go() {
    let site = Site::new(LINT).await;
    let mut old = site.serving().await;
    old.hand_over().await;
    let mut d = get(site.h.as_ref(), FIRST).await.unwrap();
    let later = 1_u64 << 40;
    d.value["owner"] = later.into();
    let taken = site.h.doc_update(&d.name, d.value, d.revision).await;
    taken.unwrap();
    // Nobody lets the step go on.
    old.served.await.unwrap();
    assert!(exited(&site));
    let row = site.saved(FIRST).await;
    assert_eq!(row["status"], "running", "{row}");
    assert_eq!(row["owner"], later, "{row}");
}

#[tokio::test(start_paused = true)]
async fn the_next_builder_has_a_build_ended_by_the_one_that_runs_it() {
    let site = Site::new(LINT).await;
    let h = site.h.as_ref();
    let Serving {
        served,
        stop,
        lock,
        go: _go,
    } = site.serving().await;
    stop.unbounded_send(()).unwrap();
    let next = &site.worker;
    let ending = async {
        let _lock = standby::lock(lock).await.unwrap();
        let ownership = next.start(site.h.clone()).await.unwrap();
        assert!(next.held_beside(FIRST));
        assert_eq!(site.saved(FIRST).await["status"], "running");
        let ended = next.end(h, FIRST, None).await.unwrap().value;
        assert_eq!(ended["status"], "not-run", "{ended}");
        assert_eq!(ended["reason"], "ended", "{ended}");
        assert!(!next.held_beside(FIRST));
        ownership.abort();
    };
    let (served, ()) = tokio::join!(served, ending);
    served.unwrap();
    // The builder that ran it did it.
    assert!(exited(&site));
    assert!(!next.end_asked(h, FIRST).await.unwrap());
    let told = site.memory.stored();
    let told = told.iter().filter(|s| s.subject == "evt.builder.not_run");
    assert_eq!(told.count(), 1);
}

/// Its end was asked for while the other builder put it back in the queue, and the one that
/// asked was killed. The start finds the build, or a late wake.
#[tokio::test(start_paused = true)]
async fn a_queued_build_whose_end_was_asked_for_does_not_start() {
    for start in [true, false] {
        let site = Site::new(LINT).await;
        let h = site.h.as_ref();
        h.doc_create(&key(FIRST), site.ask(FIRST)).await.unwrap();
        site.worker.ask_end(h, FIRST, None).await.unwrap();
        if start {
            site.worker.reconcile_runs(site.h.clone()).await.unwrap();
        } else {
            site.worker.adopt(&site.h).await.unwrap();
        }
        site.worker.drained().await;
        let row = site.saved(FIRST).await;
        assert_eq!(row["status"], "not-run", "{row}");
        assert_eq!(row["reason"], "ended", "{row}");
        assert!(!site.worker.end_asked(h, FIRST).await.unwrap());
    }
}

/// The builder that asked is killed once the build is back in the queue and before it has
/// written the end.
#[tokio::test(start_paused = true)]
async fn the_wish_to_end_a_build_stays_until_its_end_is_written() {
    let site = Site::new(LINT).await;
    let h = site.h.as_ref();
    let old = crate::live::Live::new(&site.worker.lane.cfg.root);
    assert!(old.take(FIRST).unwrap());
    let mut row = site.ask(FIRST);
    row["status"] = "running".into();
    h.doc_create(&key(FIRST), row).await.unwrap();
    let beside = site.worker.look_beside(h).await.unwrap();
    {
        let mut end = std::pin::pin!(site.worker.end(h, FIRST, None));
        let mut follows = std::pin::pin!(site.worker.follow_beside(&site.h, beside));
        tokio::select! {
            ended = &mut end => panic!("{ended:?}"),
            ended = &mut follows => panic!("{ended:?}"),
            () = site.end_wished(FIRST) => {}
        }
        let mut d = get(h, FIRST).await.unwrap();
        d.value["status"] = "queued".into();
        h.doc_update(&d.name, d.value, d.revision).await.unwrap();
        let write = site.memory.gate(&format!("put:{}", key(FIRST)));
        old.release(FIRST);
        tokio::select! {
            ended = &mut end => panic!("{ended:?}"),
            ended = &mut follows => panic!("{ended:?}"),
            () = write.reached() => {}
        }
        assert!(site.worker.end_asked(h, FIRST).await.unwrap());
    }
    drop(old);
    assert_eq!(site.saved(FIRST).await["status"], "queued");

    let next = Worker::new(Lane::new(site.worker.lane.cfg.clone()).await.unwrap());
    next.reconcile_runs(site.h.clone()).await.unwrap();
    next.drained().await;
    let row = site.saved(FIRST).await;
    assert_eq!(row["reason"], "ended", "{row}");
    assert!(!next.end_asked(h, FIRST).await.unwrap());
}

/// The old builder lets such a build go, could not free the checkout that it had, and goes on
/// with another one. Tree does not answer at first.
#[tokio::test(start_paused = true)]
async fn the_checkout_of_a_build_that_moved_to_a_peer_is_freed_once_it_is_let_go() {
    let mut site = Site::new(LINT).await;
    let none = tokio::sync::mpsc::unbounded_channel().1;
    let mut armed = std::mem::replace(&mut site.armed, none);
    site.script.tree.lock().unwrap().list = None;
    let (h, next) = (site.h.as_ref(), &site.worker);
    let old = crate::live::Live::new(&next.lane.cfg.root);
    assert!(old.take(FIRST).unwrap());
    let mut row = site.ask(FIRST);
    row["host"] = "host-b".into();
    row["status"] = "running".into();
    row["moved"] = json!([{"from":"host-a","at":"20261218T170000Z"}]);
    h.doc_create(&key(FIRST), row.clone()).await.unwrap();
    let beside = next.look_beside(h).await.unwrap();
    let freed = async {
        let mut finished = next.finished.subscribe();
        old.release(FIRST);
        let retry = crate::waits::Waits::default().kept_retry;
        let retry = chrono::Duration::from_std(retry).unwrap();
        while armed.recv().await.unwrap() != retry {}
        // Its place stays taken until tree has said what is left.
        assert_eq!(next.slots.available_permits(), 0);
        site.list_build();
        site.clock.advance(retry);
        while next.held_beside(FIRST) || next.slots.available_permits() == 0 {
            finished.changed().await.unwrap();
        }
    };
    tokio::select! {
        ended = next.follow_beside(&site.h, beside) => panic!("{ended:?}"),
        () = freed => {}
    }
    let events = site.script.tree.lock().unwrap().events.clone();
    assert_eq!(events.len(), 1, "{events:?}");
    assert_eq!(events[0]["user"]["build"], FIRST);
    assert!(!next.kept.has(FIRST));
    assert_eq!(site.saved(FIRST).await, row);
}

/// hgl-ai#6013: the cleanup of a lost build never returns. A regression hangs in `end`, as
/// the program would.
#[test]
fn the_program_ends_beside_a_cleanup_of_a_lost_build_that_never_returns() {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .start_paused(true)
        .build()
        .unwrap();
    let left = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let (root, _dir, _go) = runtime.block_on(async {
        let site = Site::new(LINT).await;
        let h = site.h.as_ref();
        h.doc_create(&key(FIRST), site.ask(FIRST)).await.unwrap();
        let cfg = site.worker.lane.cfg.clone();
        let root = cfg.root.clone();
        let stops = futures::stream::pending();
        let served = crate::cli::serve(site.h.clone(), cfg, stops, left.clone());
        let mut served = Box::pin(served);
        let make = tokio::select! {
            ended = &mut served => panic!("{:?}", ended.err()),
            make = site.hold_phase(&site.script.make, FIRST, async {}) => make,
        };
        site.list_build();
        let (entered, freeing) = oneshot::channel();
        let (go, wait) = mpsc::channel::<()>();
        *site.script.free.lock().unwrap() = Some(Box::new(move || {
            let _ = entered.send(());
            let _ = wait.recv();
        }));
        // Another owner takes the lane, which also stops this one.
        let owner = owner::owner_doc("host-a");
        owner::replace(h, &owner, json!({"epoch":i64::MAX}))
            .await
            .unwrap();
        drop(make);
        tokio::select! {
            ended = &mut served => panic!("{:?}", ended.err()),
            freeing = freeing => freeing.unwrap(),
        }
        site.clock.advance(chrono::Duration::minutes(15));
        let error = served.await.err().unwrap().to_string();
        assert_eq!(error, "successor took over");
        (root, site.root, go)
    });
    assert!(left.load(std::sync::atomic::Ordering::SeqCst));
    crate::cli::end(runtime, &left);
    // Its thread still has the checkout, and no other builder gets the build.
    let next = crate::live::Live::new(&root);
    assert!(!next.take(FIRST).unwrap());
}

/// Its thread cannot be stopped, and the next builder could have the checkout again.
#[tokio::test(start_paused = true)]
async fn the_lock_stays_while_a_landing_removes_a_checkout_also_after_a_second_stop() {
    let site = Site::new(LINT).await;
    let h = site.h.as_ref();
    had_place(h, "host-a", "hgl-ai", 12).await;
    let mut landed = ended_with(h, 9, json!([])).await;
    landed["repo"] = "hgl-ai".into();
    landed["issue"] = 12.into();
    let landing = "doc.builder.landing.hgl-ai.12";
    h.doc_create(landing, landed).await.unwrap();
    let (begun, begins) = oneshot::channel();
    let (go, going) = mpsc::channel::<()>();
    *site.script.remove.lock().unwrap() = Some(Box::new(move || {
        let _ = begun.send(());
        let _ = going.recv();
    }));
    let (worker, hub) = (site.worker.clone(), site.h.clone());
    let mut task = tokio::spawn(async move {
        worker.look_at_landings(hub.as_ref()).await;
        std::future::pending().await
    });
    begins.await.unwrap();
    let mut handing = Box::pin(site.worker.hand_over(h, &mut task));
    assert!(handing.as_mut().now_or_never().is_none());
    site.worker.end_running();
    assert!(!handing.await);
    // As `serve` does before it exits.
    task.abort();
    assert!(task.await.unwrap_err().is_cancelled());
    let mut ended = Box::pin(site.worker.recovery_ended());
    assert!(ended.as_mut().now_or_never().is_none());
    assert!(site.script.tree.lock().unwrap().removed.is_empty());
    go.send(()).unwrap();
    ended.await;
    assert_eq!(site.script.tree.lock().unwrap().removed, [PLACE]);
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

/// A place is free from the stop on, and the lock is not free yet. The answer to the write
/// that queues the build again is lost, and its limit passes before the next try.
#[tokio::test(start_paused = true)]
async fn a_build_takes_no_place_again_once_its_builder_stops() {
    let mut site = Site::new(LINT).await;
    let lose = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let lost = lose.clone();
    site.h = Faulty::picked(&site.h, move |call, name, row| {
        let again = call == "put" && name == key(SECOND) && row["status"] == "queued";
        if again && lost.swap(false, std::sync::atomic::Ordering::SeqCst) {
            Fault::Lost
        } else {
            Fault::No
        }
    });
    let h = site.h.as_ref();
    let (_, busy) = follower_behind_a_failed_leader(&site).await;
    lose.store(true, std::sync::atomic::Ordering::SeqCst);
    let none = tokio::sync::mpsc::unbounded_channel().1;
    let mut armed = std::mem::replace(&mut site.armed, none);
    let landing = site.worker.cleanup.lock().await;
    let mut task = no_owner_task();
    let mut handing = Box::pin(site.worker.hand_over(h, &mut task));
    assert!(handing.as_mut().now_or_never().is_none());
    drop(busy);
    let retry = crate::waits::Waits::default().result_retry;
    let retry = chrono::Duration::from_std(retry).unwrap();
    tokio::select! {
        () = async { while armed.recv().await.unwrap() != retry {} } => {}
        row = site.ended(SECOND) => panic!("ended and not queued again: {row}"),
    }
    assert!(!lose.load(std::sync::atomic::Ordering::SeqCst));
    site.clock.advance(chrono::Duration::hours(1));
    site.worker.drained().await;
    let row = site.saved(SECOND).await;
    assert_eq!(row["status"], "queued", "{row}");
    drop(landing);
    assert!(handing.await);

    let next = Worker::new(Lane::new(site.worker.lane.cfg.clone()).await.unwrap());
    next.reconcile_runs(site.h.clone()).await.unwrap();
    next.drained().await;
    let row = site.saved(SECOND).await;
    assert_eq!(row["status"], "pass", "{row}");
}

/// It is at the queue when the stop comes, and goes on before its task is ended.
#[tokio::test(start_paused = true)]
async fn a_late_wake_starts_no_job_once_the_builder_hands_over() {
    let site = Site::new(LINT).await;
    let h = site.h.as_ref();
    h.doc_create(&key(FIRST), site.ask(FIRST)).await.unwrap();
    // A job would write this end at once.
    site.worker.ask_end(h, FIRST, None).await.unwrap();
    let read = site.memory.gate(&format!("newest:{PREFIX}"));
    let (looked, looks) = oneshot::channel();
    let (worker, hub) = (site.worker.clone(), site.h.clone());
    let mut task = tokio::spawn(async move {
        worker.adopt(&hub).await?;
        let _ = looked.send(());
        std::future::pending::<Result<()>>().await
    });
    read.reached().await;
    let landing = site.worker.cleanup.lock().await;
    let mut handing = Box::pin(site.worker.hand_over(h, &mut task));
    assert!(handing.as_mut().now_or_never().is_none());
    read.open();
    looks.await.unwrap();
    assert!(site.worker.active.lock().unwrap().is_empty());
    drop(landing);
    assert!(handing.await);
    assert_eq!(site.saved(FIRST).await["status"], "queued");
    assert!(site.worker.end_asked(h, FIRST).await.unwrap());
}

/// An activation that says when it has the main checkout, and waits.
struct Refresh {
    held: Mutex<Option<(oneshot::Sender<()>, mpsc::Receiver<()>)>>,
    done: Arc<std::sync::atomic::AtomicBool>,
}

impl Admin for Refresh {
    fn remove_place(&self, _: &str, _: &str, _: Option<u64>) -> Result<Value> {
        unreachable!()
    }
    fn refresh(&self, _: &str, _: &str) -> Result<()> {
        let (begun, going) = self.held.lock().unwrap().take().unwrap();
        let _ = begun.send(());
        let _ = going.recv();
        self.done.store(true, std::sync::atomic::Ordering::SeqCst);
        Ok(())
    }
}

struct HeldRefresh {
    worker: Worker,
    begins: oneshot::Receiver<()>,
    go: mpsc::Sender<()>,
    done: Arc<std::sync::atomic::AtomicBool>,
    ask: Message,
    ov: Override,
}

fn held_refresh(site: &Site) -> HeldRefresh {
    let (begun, begins) = oneshot::channel();
    let (go, going) = mpsc::channel();
    let done = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let worker = site.worker.clone().with_admin(Arc::new(Refresh {
        held: Mutex::new(Some((begun, going))),
        done: done.clone(),
    }));
    let body = json!({"way":"recipe","item":{"id":"demo"},"reason":"landed"});
    let ask = message(&body);
    let ov = serde_json::from_value(body).unwrap();
    HeldRefresh {
        worker,
        begins,
        go,
        done,
        ask,
        ov,
    }
}

#[tokio::test(start_paused = true)]
async fn a_deferred_override_stays_with_its_builder_until_shutdown() {
    for second_stop in [false, true] {
        let site = Site::new(LINT).await;
        let held = held_refresh(&site);
        let worker = &held.worker;
        assert!(
            worker
                .tree_override(site.h.clone(), &held.ask, &held.ov)
                .await
                .is_none()
        );
        held.begins.await.unwrap();
        worker.quiesce();
        let mut stop = Box::pin(worker.finish_tree_overrides());
        assert!(stop.as_mut().now_or_never().is_none());
        if second_stop {
            worker.end_running();
            stop.await;
            assert!(worker.recovery_ended().now_or_never().is_none());
            held.go.send(()).unwrap();
        } else {
            held.go.send(()).unwrap();
            stop.await;
        }
        worker.recovery_ended().await;
        assert!(held.done.load(std::sync::atomic::Ordering::SeqCst));
    }
}

/// A second stop drops the request, and its thread still uses the checkout of main.
#[tokio::test(start_paused = true)]
async fn the_lock_stays_while_an_activation_uses_the_main_checkout() {
    let site = Site::new(LINT).await;
    let held = held_refresh(&site);
    let worker = &held.worker;
    tokio::select! {
        changed = worker.way(site.h.clone(), &held.ask, &held.ov) => panic!("{:?}", changed.err()),
        begun = held.begins => begun.unwrap(),
    }
    worker.end_running();
    assert!(worker.recovery_ended().now_or_never().is_none());
    let mut task = no_owner_task();
    let mut handing = Box::pin(worker.hand_over(site.h.as_ref(), &mut task));
    assert!(handing.as_mut().now_or_never().is_none());
    held.go.send(()).unwrap();
    assert!(handing.await);
    assert!(held.done.load(std::sync::atomic::Ordering::SeqCst));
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

/// hgl-ai#8800 (1): a follower waiting on a queued leader leaves the build queued on handover
/// even when the reply to the put-back write is lost, disarms its deadline, and does not add
/// `gate_place: null` to a non-gate build.
#[tokio::test(start_paused = true)]
async fn a_follower_of_a_queued_leader_stays_queued_on_handover_when_save_reply_is_lost() {
    let mut site = Site::new(LINT).await;
    site.submit(FIRST).await;
    let old = site.ended(FIRST).await;
    assert_eq!(old["status"], "pass", "{old}");
    site.worker.drained().await;
    let inputs = field(&old, "fingerprint").unwrap().to_owned();
    owner::replace(site.h.as_ref(), &inputs, json!({"id": THIRD}))
        .await
        .unwrap();
    let mut leader = site.ask(THIRD);
    leader["host"] = "host-a".into();
    leader["status"] = "queued".into();
    leader["fingerprint"] = inputs.clone().into();
    site.h.doc_create(&key(THIRD), leader).await.unwrap();

    let (watched_tx, watched_rx) = oneshot::channel();
    let watched_tx = Mutex::new(Some(watched_tx));
    let lose = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let lost = lose.clone();
    site.h = Faulty::picked(&site.h, move |call, name, row| {
        if call == "watch" && name == key(THIRD) {
            if let Some(tx) = watched_tx.lock().unwrap().take() {
                let _ = tx.send(());
            }
            return Fault::No;
        }
        let again = call == "put" && name == key(SECOND) && row["status"] == "queued";
        if again && lost.swap(false, std::sync::atomic::Ordering::SeqCst) {
            Fault::Lost
        } else {
            Fault::No
        }
    });

    site.submit(SECOND).await;
    watched_rx.await.unwrap();
    assert_eq!(site.worker.slots.available_permits(), 1);

    lose.store(true, std::sync::atomic::Ordering::SeqCst);
    let none = tokio::sync::mpsc::unbounded_channel().1;
    let mut armed = std::mem::replace(&mut site.armed, none);
    let landing = site.worker.cleanup.lock().await;
    let mut task = no_owner_task();
    let mut handing = Box::pin(site.worker.hand_over(site.h.as_ref(), &mut task));
    assert!(handing.as_mut().now_or_never().is_none());
    let retry = crate::waits::Waits::default().result_retry;
    let retry = chrono::Duration::from_std(retry).unwrap();
    tokio::select! {
        () = async { while armed.recv().await.unwrap() != retry {} } => {}
        row = site.ended(SECOND) => panic!("ended and not queued again: {row}"),
    }
    assert!(!lose.load(std::sync::atomic::Ordering::SeqCst));
    // Advance past the build limit to confirm the job budget was disarmed.
    site.clock.advance(chrono::Duration::hours(1));
    site.worker.drained().await;
    drop(landing);
    assert!(handing.await);

    let row = site.saved(SECOND).await;
    assert_eq!(row["status"], "queued", "{row}");
    assert!(
        row.get("gate_place").is_none(),
        "non-gate build must not gain gate_place: null: {row}"
    );
    assert!(!site.worker.live.holds(SECOND));
}
