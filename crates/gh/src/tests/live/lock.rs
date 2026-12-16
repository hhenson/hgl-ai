use super::*;

#[tokio::test]
async fn mixed_case_train_order_cannot_displace_a_bump() {
    use crate::{release::ReleaseLock, testutil::forgejo::Fixture, train};

    let Some(h) = hub() else { return };
    let (a, b) = (bus(&h).await, bus(&h).await);
    let bump = LandLock::acquire(&a, "tool", "bump", Duration::ZERO)
        .await
        .unwrap();
    let epoch = a.build_revision("landing.tool").await.unwrap();
    let fx = Fixture::new(&["tool"]);
    let edit = fx
        .run(train::edit_order(
            &fx.gh,
            &fx.s,
            &b,
            "Tool",
            train::OrderEdit::Set(vec![12]),
        ))
        .await;
    assert!(matches!(edit, Err(Error::Invalid(msg)) if msg.contains("Use tool")));
    let alias = LandLock::acquire_named(&b, "lock.land.Tool", "other", Duration::ZERO).await;
    assert!(matches!(alias, Err(Error::Invalid(_))));
    assert_eq!(a.build_revision("landing.tool").await.unwrap(), epoch);
    assert!(b.state_get("landing.Tool.e").await.unwrap().is_none());
    bump.confirm("recording the release report").await.unwrap();
    bump.build_fence()
        .unwrap()
        .update(&a, "bump.tool", b"checkpoint", 0)
        .await
        .unwrap();
    bump.release().await;
}

/// The landing lock is the hub's, so two connections (two hosts) exclude each other; it is
/// released after a landing however the landing ends.
#[tokio::test]
async fn the_landing_lock_excludes_across_connections() {
    let Some(h) = hub() else { return };
    let (a, b) = (bus(&h).await, bus(&h).await);
    let one = LandLock::acquire(&a, "alpha", "build-1 pid 1 (land alpha#7)", Duration::ZERO)
        .await
        .unwrap();
    assert_eq!(one.name(), "lock.land.alpha");
    let m = locked(LandLock::acquire(&b, "alpha", "build-2", Duration::ZERO).await);
    assert!(
        m.contains("lock.land.alpha is held by build-1 pid 1 (land alpha#7)"),
        "{m}"
    );
    // Another repository's lock is free.
    LandLock::acquire(&b, "beta", "build-2", Duration::ZERO)
        .await
        .unwrap()
        .release()
        .await;
    // A waiter gets it once the holder releases.
    let waiter = tokio::spawn(async move {
        let l = LandLock::acquire(&b, "alpha", "build-2", Duration::from_secs(20)).await;
        (l.map(|l| l.name().to_string()), b)
    });
    tokio::time::sleep(Duration::from_millis(300)).await;
    one.release().await;
    let (got, b) = waiter.await.unwrap();
    assert_eq!(got.unwrap(), "lock.land.alpha");

    // The waiter's guard was dropped without `release`: the lease still goes.
    let end = Instant::now() + Duration::from_secs(10);
    let again = loop {
        match LandLock::acquire(&a, "alpha", "build-1", Duration::ZERO).await {
            Ok(l) => break l,
            Err(Error::Locked(_)) if Instant::now() < end => {
                tokio::time::sleep(Duration::from_millis(100)).await
            }
            Err(e) => panic!("{e}"),
        }
    };

    // `merge-if-clean` is refused before any GitHub call while another landing holds it.
    let s = settings();
    let gh = FakeGh::default();
    let o = land::LandOpts::default();
    let r = land::merge_once(
        &gh,
        &s,
        &b,
        "alpha",
        7,
        HEAD,
        &land::LandOpts {
            lock_wait: Duration::ZERO,
            ..o.clone()
        },
    )
    .await;
    assert!(matches!(r, Err(Error::Locked(_))), "{:?}", r.err());
    assert!(gh.calls().is_empty(), "{:?}", gh.calls());
    again.release().await;

    // A landing that fails part way releases the lock before it returns.
    let r = land::merge_once(&gh, &s, &b, "alpha", 7, HEAD, &o).await;
    assert!(matches!(r, Err(Error::Command { .. })), "{:?}", r.err());
    assert!(!gh.calls().is_empty());
    LandLock::acquire(&a, "alpha", "build-1", Duration::ZERO)
        .await
        .expect("released after the failed landing")
        .release()
        .await;
}

/// A held lock is refreshed in the background, so it outlives the bucket's `max_age`.
#[tokio::test]
async fn a_held_landing_lock_is_refreshed() {
    let Some(h) = hub() else { return };
    let a = Bus::connect_url(&h.url, None).await.unwrap();
    a.provision_with(ProvisionOptions {
        locks_max_age: Duration::from_secs(1),
    })
    .await
    .unwrap();
    let b = Bus::connect_url(&h.url, None).await.unwrap();
    let held = LandLock::acquire_every(
        &a,
        "lock.land.alpha",
        "build-1",
        Duration::ZERO,
        Duration::from_millis(200),
    )
    .await
    .unwrap();
    let start = Instant::now();
    while start.elapsed() < Duration::from_secs(3) {
        locked(LandLock::acquire(&b, "alpha", "build-2", Duration::ZERO).await);
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
    held.release().await;
    LandLock::acquire(&b, "alpha", "build-2", Duration::ZERO)
        .await
        .unwrap()
        .release()
        .await;
}

/// A landing lock that expired and was taken by another holder stops the landing before
/// the merge, and after a merge before `landed.log` and `main` (exit 3 at the command line).
#[tokio::test]
async fn a_lost_landing_lock_stops_the_landing() {
    let Some(h) = hub() else { return };
    let a = Bus::connect_url(&h.url, None).await.unwrap();
    a.provision_with(ProvisionOptions {
        locks_max_age: Duration::from_secs(1),
    })
    .await
    .unwrap();
    let b = Bus::connect_url(&h.url, None).await.unwrap();
    // Never refreshed in the background: it expires after the bucket's max_age.
    let held = LandLock::acquire_every(
        &a,
        "lock.land.alpha",
        "build-1",
        Duration::ZERO,
        Duration::from_secs(3600),
    )
    .await
    .unwrap();
    held.confirm("the test").await.expect("still ours");
    let end = Instant::now() + Duration::from_secs(20);
    let other = loop {
        match LandLock::acquire(&b, "alpha", "build-2", Duration::ZERO).await {
            Ok(l) => break l,
            Err(Error::Locked(_)) if Instant::now() < end => {
                tokio::time::sleep(Duration::from_millis(100)).await
            }
            Err(e) => panic!("{e}"),
        }
    };
    let lost = |r: Result<(), Error>| match r {
        Err(Error::LeaseLost(m)) => m,
        Err(e) => panic!("not LeaseLost: {e}"),
        Ok(()) => panic!("confirmed a lost lease"),
    };
    let m = lost(held.confirm("merging alpha #7").await);
    assert_eq!(
        m,
        "the landing lock lock.land.alpha is no longer ours (it expired or another holder took it); stopped before merging alpha #7"
    );

    // The gate would merge; the lost lock stops it before its first GitHub call (the fencing
    // design's I4: every call under the lock, reads included, after the check).
    let s = without_receipts(settings(), &["alpha"]);
    let gh = mergeable();
    let o = land::LandOpts::default();
    let r = land::merge_locked(&gh, &s, &a, "alpha", 7, HEAD, &o, &held).await;
    assert!(
        matches!(&r, Err(Error::LeaseLost(m)) if m.contains("stopped before `gh api --include -- repos/hhenson/alpha/pulls/7`")),
        "{:?}",
        r.err()
    );
    assert!(gh.calls().is_empty(), "{:?}", gh.calls());
    assert!(
        !gh.calls().iter().any(|c| c.contains("/merge")),
        "{:?}",
        gh.calls()
    );

    // Merged already: nothing is recorded under a lost lock.
    let gh = mergeable().on("contents/", "{}");
    let m = crate::gate::LandedMerge::for_test(HEAD, "01e99ea5e46457bac035ca8a2699b6b6575b32ed");
    let merged = crate::gate::Outcome::landed(crate::gate::Kind::Merged, "merged".into(), &m);
    let mut p = crate::progress::Progress::intent(HEAD);
    let mut lines = Vec::new();
    let r = land::after_merge(
        &gh, &s, &a, "alpha", 7, &merged, &m, &o, &held, &mut p, &mut lines,
    )
    .await;
    // The fencing design: `landed.log` is not fenced (a line from a confirmed merge is true
    // whoever writes it); the record's first write after it is, and stops the landing,
    // before `main` and any GitHub call.
    assert!(matches!(r, Err(Error::LeaseLost(_))), "{:?}", r.err());
    assert!(a.state_get(state::KEY_MAIN).await.unwrap().is_none());
    assert!(gh.calls().is_empty(), "{:?}", gh.calls());
    held.release().await;
    // The release of a lost lock leaves the new holder's lease alone.
    locked(LandLock::acquire(&a, "alpha", "build-1", Duration::ZERO).await);
    other.release().await;
}

/// A hold that outlasts the landing's time stops it without running the gate (exit 3).
#[tokio::test]
async fn a_hold_at_the_deadline_stops_the_landing() {
    let Some(h) = hub() else { return };
    let b = bus(&h).await;
    store::put_latest(&b, state::KEY_HOLD, "2100-01-01T00:00:00Z")
        .await
        .unwrap();
    let s = settings();
    let gh = FakeGh::default();
    let o = land::LandOpts {
        timeout: Duration::from_millis(300),
        interval: Duration::from_millis(100),
        ..land::LandOpts::default()
    };
    let l = land::land(&gh, &s, &b, "alpha", 7, HEAD, &o).await.unwrap();
    assert_eq!(l.outcome.kind(), crate::gate::Kind::Hold);
    assert!(!l.outcome.satisfied());
    assert_eq!(
        l.outcome.line,
        "alpha #7: hold still active at the deadline (hold until 2100-01-01T00:00:00Z) HOLD"
    );
    assert!(l.after.is_empty());
    assert!(gh.calls().is_empty(), "no gate call: {:?}", gh.calls());
    // The lock was released.
    LandLock::acquire(&b, "alpha", "build-1", Duration::ZERO)
        .await
        .unwrap()
        .release()
        .await;
}

/// The landing fence (hgl-ai#123, the fencing design; review check I1): once a second
/// holder has written its epoch, no write of the first under `landing.alpha.` succeeds,
/// update, create of an absent record or delete; the second holder's do. Two connections,
/// a one-second lease.
#[tokio::test]
async fn a_former_holder_is_fenced() {
    let Some(h) = hub() else { return };
    let (a, b) = (bus(&h).await, bus(&h).await);
    a.provision_with(ProvisionOptions {
        locks_max_age: Duration::from_secs(1),
    })
    .await
    .unwrap();
    let p = |head: &str| crate::progress::Progress::intent(head);
    let first = LandLock::acquire_every(
        &a,
        "lock.land.alpha",
        "first",
        Duration::ZERO,
        Duration::from_secs(100),
    )
    .await
    .unwrap();
    crate::progress::write(&a, &first, "alpha", 7, &p(HEAD))
        .await
        .unwrap();
    // The lease expires; a second holder takes it and writes its epoch.
    let second = LandLock::acquire(&b, "alpha", "second", Duration::from_secs(10))
        .await
        .unwrap();
    let stale = [
        crate::progress::write(&a, &first, "alpha", 7, &p(&"b".repeat(40))).await,
        crate::progress::write(&a, &first, "alpha", 8, &p(HEAD)).await,
        crate::progress::delete(&a, &first, "alpha", 7).await,
    ];
    for r in &stale {
        assert!(matches!(r, Err(Error::LeaseLost(_))), "{r:?}");
    }
    let rec = crate::progress::read(&b, "alpha", 7)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(rec.head, HEAD, "untouched");
    assert_eq!(crate::progress::read(&b, "alpha", 8).await.unwrap(), None);
    crate::progress::write(&b, &second, "alpha", 7, &p(&"c".repeat(40)))
        .await
        .unwrap();
    crate::progress::delete(&b, &second, "alpha", 7)
        .await
        .unwrap();
    assert_eq!(crate::progress::read(&b, "alpha", 7).await.unwrap(), None);
    first.release().await;
    second.release().await;
}

/// A landing lock writes its epoch and checks the fence (the probe leaves nothing); a
/// record is written only under a landing lock and only under its own repository; a
/// write made by hand under the filter stops the landing, and so does everything after.
#[tokio::test]
async fn record_writes_need_the_fence() {
    let Some(h) = hub() else { return };
    let b = bus(&h).await;
    let lock = LandLock::acquire(&b, "alpha", "x", Duration::ZERO)
        .await
        .unwrap();
    assert!(
        b.state_get(&crate::lock::epoch_key("alpha"))
            .await
            .unwrap()
            .is_some()
    );
    let keys = b.state_keys("landing.alpha.").await.unwrap();
    assert_eq!(keys, ["landing.alpha.e"], "no probe left");
    let p = crate::progress::Progress::intent(HEAD);
    crate::progress::write(&b, &lock, "alpha", 7, &p)
        .await
        .unwrap();
    let r = crate::progress::write(&b, &lock, "beta", 7, &p).await;
    assert!(
        matches!(r, Err(Error::Invalid(_))),
        "another repository: {r:?}"
    );
    let other = LandLock::acquire_named(&b, "lock.bot.alpha.7", "x", Duration::ZERO)
        .await
        .unwrap();
    let r = crate::progress::write(&b, &other, "alpha", 7, &p).await;
    assert!(
        matches!(r, Err(Error::Invalid(_))),
        "not a landing lock: {r:?}"
    );
    other.release().await;
    // A manual delete moves the fence: the landing stops, for good.
    b.state_del(&crate::progress::key("alpha", 7))
        .await
        .unwrap();
    for _ in 0..2 {
        let r = crate::progress::write(&b, &lock, "alpha", 7, &p).await;
        assert!(matches!(r, Err(Error::LeaseLost(_))), "{r:?}");
    }
    lock.release().await;
}

/// r6's finding 1 on #254: a holder delayed between taking the lease and installing its
/// epoch, while its lease expired and a second holder took it, installed its epoch and
/// wrote a record, cannot install its own after: the second's generation is newer. The
/// second holder's fence holds. An epoch of a newer generation than a lease confirmed ours
/// is from before `HGL_LOCKS` was made again, and is replaced.
#[tokio::test]
async fn a_delayed_former_holder_cannot_install_its_epoch() {
    let Some(h) = hub() else { return };
    let (a, b) = (bus(&h).await, bus(&h).await);
    a.provision_with(ProvisionOptions {
        locks_max_age: Duration::from_secs(1),
    })
    .await
    .unwrap();
    let p = |head: &str| crate::progress::Progress::intent(head);
    let mut first = LandLock::lease_only(&a, "lock.land.alpha", "first", Duration::from_secs(100))
        .await
        .unwrap();
    let second = LandLock::acquire(&b, "alpha", "second", Duration::from_secs(10))
        .await
        .unwrap();
    crate::progress::write(&b, &second, "alpha", 7, &p(HEAD))
        .await
        .unwrap();
    let r = first.install_fence(&a, "alpha", "first").await;
    assert!(matches!(r, Err(Error::LeaseLost(_))), "{r:?}");
    let epoch = b
        .state_get(&crate::lock::epoch_key("alpha"))
        .await
        .unwrap()
        .unwrap()
        .value;
    assert!(epoch.contains("\"second\""), "{epoch}");
    crate::progress::write(&b, &second, "alpha", 7, &p(&"c".repeat(40)))
        .await
        .unwrap();
    crate::progress::delete(&b, &second, "alpha", 7)
        .await
        .unwrap();
    first.release().await;
    second.release().await;
    b.state_put(
        &crate::lock::epoch_key("alpha"),
        "{\"holder\":\"before\",\"generation\":1000000000}",
    )
    .await
    .unwrap();
    let third = LandLock::acquire(&b, "alpha", "third", Duration::from_secs(10))
        .await
        .unwrap();
    crate::progress::write(&b, &third, "alpha", 7, &p(HEAD))
        .await
        .unwrap();
    third.release().await;
}

/// r6 at a29ab713 on #254, finding 1: a holder delayed before installing its epoch while
/// `HGL_LOCKS` was made again, and a second holder took the lease there, installed its
/// epoch and wrote a record, gets LeaseLost: with its generation above the second's, and
/// with its lease at the very revision the second's is at now (its epoch install refreshed
/// it once), so a compare-and-set refresh alone would take the lease back. The lease stays
/// the second's, the first's release included, and so does the record.
#[tokio::test]
async fn a_former_holder_cannot_take_the_fence_back_in_a_bucket_made_again() {
    for higher in [true, false] {
        let Some(h) = hub() else { return };
        let (a, b) = (bus(&h).await, bus(&h).await);
        // Leases written before the first's, kept (no refresher): its revision after them.
        let mut kept = Vec::new();
        for n in 0..if higher { 3 } else { 1 } {
            kept.push(
                a.lock_acquire(&format!("lock.other{n}"), "x")
                    .await
                    .unwrap(),
            );
        }
        let p = |head: &str| crate::progress::Progress::intent(head);
        let mut first =
            LandLock::lease_only(&a, "lock.land.alpha", "first", Duration::from_secs(100))
                .await
                .unwrap();
        js_api(&h.url, "$JS.API.STREAM.DELETE.KV_HGL_LOCKS", "{}");
        b.provision().await.unwrap();
        let second = LandLock::acquire(&b, "alpha", "second", Duration::ZERO)
            .await
            .unwrap();
        let last = js_api(
            &h.url,
            "$JS.API.STREAM.MSG.GET.KV_HGL_LOCKS",
            "{\"last_by_subj\":\"$KV.HGL_LOCKS.lock.land.alpha\"}",
        );
        let now = serde_json::from_str::<serde_json::Value>(&last).unwrap()["message"]["seq"]
            .as_u64()
            .unwrap();
        if higher {
            assert!(first.generation() > second.generation());
        } else {
            assert_eq!(
                first.generation(),
                now,
                "the second's lease is at the first's revision"
            );
        }
        crate::progress::write(&b, &second, "alpha", 7, &p(HEAD))
            .await
            .unwrap();
        let r = first.install_fence(&a, "alpha", "first").await;
        assert!(
            matches!(r, Err(Error::LeaseLost(_))),
            "higher {higher}: {r:?}"
        );
        first.release().await;
        let held = b.lock_get("lock.land.alpha").await.unwrap().unwrap();
        assert_eq!(held.holder, "second", "higher {higher}");
        let rec = crate::progress::read(&b, "alpha", 7)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(rec.head, HEAD, "higher {higher}");
        crate::progress::write(&b, &second, "alpha", 7, &p(&"c".repeat(40)))
            .await
            .unwrap();
        second.release().await;
    }
}

/// r6 at a29ab713 on #254, finding 3: the hub restarted with a fresh store at the same
/// address; a second holder takes the lock there and writes the record, at the sequences
/// the first holder's token had. The first, reconnected, is refused (its lease is in a
/// bucket that is gone), and the second's record stays.
#[tokio::test]
async fn a_fresh_store_does_not_take_an_old_token() {
    let Some(mut h) = hub() else { return };
    let a = bus(&h).await;
    let p = |head: &str| crate::progress::Progress::intent(head);
    let first = LandLock::acquire(&a, "alpha", "first", Duration::ZERO)
        .await
        .unwrap();
    crate::progress::write(&a, &first, "alpha", 7, &p(HEAD))
        .await
        .unwrap();
    h.restart_fresh();
    let b = bus(&h).await;
    let second = LandLock::acquire(&b, "alpha", "second", Duration::ZERO)
        .await
        .unwrap();
    crate::progress::write(&b, &second, "alpha", 7, &p(&"c".repeat(40)))
        .await
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(20);
    while a.state_get("main").await.is_err() {
        assert!(Instant::now() < deadline, "no reconnect");
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let r = crate::progress::write(&a, &first, "alpha", 7, &p(&"b".repeat(40))).await;
    assert!(matches!(r, Err(Error::LeaseLost(_))), "{r:?}");
    let rec = crate::progress::read(&b, "alpha", 7)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(rec.head, "c".repeat(40));
    drop(first);
    second.release().await;
}

/// r6's findings 4 and 5 on #254: a dotted repository's fence is its own, not under its
/// parent's (`landing.alpha.*` is one token), and a parent's lock writes none of its
/// records; a repository as long as a record key allows is fenced (its epoch and probe fit).
#[tokio::test]
async fn dotted_and_long_repositories_have_their_own_fences() {
    let Some(h) = hub() else { return };
    let b = bus(&h).await;
    let p = crate::progress::Progress::intent(HEAD);
    let alpha = LandLock::acquire(&b, "alpha", "x", Duration::ZERO)
        .await
        .unwrap();
    crate::progress::write(&b, &alpha, "alpha", 7, &p)
        .await
        .unwrap();
    let docs = LandLock::acquire(&b, "alpha.docs", "y", Duration::ZERO)
        .await
        .unwrap();
    crate::progress::write(&b, &docs, "alpha.docs", 7, &p)
        .await
        .unwrap();
    // The child's epoch and record did not move the parent's fence.
    crate::progress::write(&b, &alpha, "alpha", 7, &p)
        .await
        .unwrap();
    let r = alpha
        .record_write(&b, &crate::progress::key("alpha.docs", 7), Some("x"))
        .await;
    assert!(matches!(r, Err(Error::Invalid(_))), "{r:?}");
    crate::progress::delete(&b, &docs, "alpha.docs", 7)
        .await
        .unwrap();
    crate::progress::delete(&b, &alpha, "alpha", 7)
        .await
        .unwrap();
    docs.release().await;
    alpha.release().await;
    for n in [32, 54] {
        let repo = "r".repeat(n);
        let l = LandLock::acquire(&b, &repo, "x", Duration::ZERO)
            .await
            .unwrap();
        crate::progress::write(&b, &l, &repo, 1, &p).await.unwrap();
        crate::progress::delete(&b, &l, &repo, 1).await.unwrap();
        l.release().await;
    }
    let r = LandLock::acquire(&b, &"r".repeat(55), "x", Duration::ZERO).await;
    assert!(
        r.is_err(),
        "no record key of a 55-character repository fits"
    );
}

/// r6's finding 8 on #254: a hold raised while `main`'s first GitHub read is in flight,
/// with another writer's `main` making the compare-and-set conflict, stops the step: no
/// further GitHub request (the other repository's read and the retry's are not made).
#[tokio::test]
async fn a_hold_raised_during_the_main_read_stops_its_requests() {
    let Some(h) = hub() else { return };
    let b = bus(&h).await;
    let mut s = settings();
    s.repos = vec!["alpha".into(), "beta".into()];
    s.pins = vec![];
    let other = bus(&h).await;
    let gh = Before::new(
        FakeGh::default().on(
            "git/ref/heads/main",
            "{\"object\":{\"sha\":\"0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a\"}}",
        ),
        "git/ref/heads/main",
        async move {
            store::put_latest(&other, state::KEY_HOLD, "2100-01-01T00:00:00Z")
                .await
                .unwrap();
            store::put_latest(&other, state::KEY_MAIN, "another writer's")
                .await
                .unwrap();
        },
    );
    let lock = LandLock::acquire(&b, "alpha", "x", Duration::ZERO)
        .await
        .unwrap();
    let r = land::record(&gh, &s, &b, "alpha", 7, MERGE, Some(&lock)).await;
    assert!(matches!(r, Err(Error::Held { .. })), "{r:?}");
    let reads = gh
        .gh
        .calls()
        .iter()
        .filter(|c| c.contains("git/ref/heads/main"))
        .count();
    assert_eq!(reads, 1, "only the request in flight: {:?}", gh.gh.calls());
    assert_eq!(
        b.state_get(state::KEY_MAIN).await.unwrap().unwrap().value,
        "another writer's"
    );
    lock.release().await;
}

#[tokio::test]
async fn confirming_a_lease_during_a_hub_outage_is_unreachable() {
    let Some(mut h) = hub() else { return };
    let b = bus(&h).await;
    let lock = LandLock::acquire(&b, "alpha", "x", Duration::ZERO)
        .await
        .unwrap();
    h.kill();
    // The dead hub answers nothing: the request waits out the client's own 10s timeout,
    // here on virtual time (hgl-ai#1257, #305).
    tokio::time::pause();
    let r = lock.confirm("recording the merge").await;
    assert!(
        matches!(r, Err(Error::Bus(hgl_ai_bus::BusError::Unreachable { .. }))),
        "{r:?}"
    );
}

/// r6's finding 6 on #254: a fenced write that gets no answer (the hub stopped after the
/// lock was taken) is the hub unreachable (exit 10), not a plain error; the token is then
/// unknown, so nothing more is written.
#[tokio::test]
async fn an_unanswered_fenced_write_is_the_hub_unreachable() {
    let Some(mut h) = hub() else { return };
    let b = bus(&h).await;
    let lock = LandLock::acquire(&b, "alpha", "x", Duration::ZERO)
        .await
        .unwrap();
    let p = crate::progress::Progress::intent(HEAD);
    h.kill();
    // Each request to the dead hub waits out the client's own 10s timeout: virtual time
    // runs those out at once (hgl-ai#1257, #305).
    tokio::time::pause();
    let r = crate::progress::write(&b, &lock, "alpha", 7, &p).await;
    assert!(
        matches!(r, Err(Error::Bus(hgl_ai_bus::BusError::Unreachable { .. }))),
        "{r:?}"
    );
    let r = crate::progress::write(&b, &lock, "alpha", 7, &p).await;
    assert!(matches!(r, Err(Error::LeaseLost(_))), "{r:?}");
    drop(lock);
}

/// `landed.log`: the line and the trim in one write, none when the line is there; two
/// writers racing keep the line once. `main`: a value read after the revision it replaces;
/// a write between the revision read and GitHub's answer makes it read both again.
#[tokio::test]
async fn landed_log_and_main_rules() {
    let Some(h) = hub() else { return };
    let b = bus(&h).await;
    store::put_latest(&b, state::KEY_LANDED, "l1\nl2\nl3\n")
        .await
        .unwrap();
    let rev = b
        .state_get(state::KEY_LANDED)
        .await
        .unwrap()
        .unwrap()
        .revision;
    let has = |l: &str| l.lines().any(|x| x == "l4");
    assert!(
        store::append_once(&b, state::KEY_LANDED, "l4", 3, has)
            .await
            .unwrap()
    );
    let e = b.state_get(state::KEY_LANDED).await.unwrap().unwrap();
    assert_eq!(
        (e.value.as_str(), e.revision),
        ("l2\nl3\nl4\n", rev + 1),
        "one write"
    );
    assert!(
        !store::append_once(&b, state::KEY_LANDED, "l4", 3, has)
            .await
            .unwrap()
    );
    let (x, y) = tokio::join!(
        store::append_once(&b, state::KEY_LANDED, "l5", 10, |l: &str| l.contains("l5")),
        store::append_once(&b, state::KEY_LANDED, "l5", 10, |l: &str| l.contains("l5")),
    );
    assert_eq!([x.unwrap(), y.unwrap()].iter().filter(|w| **w).count(), 1);
    let log = b.state_get(state::KEY_LANDED).await.unwrap().unwrap().value;
    assert_eq!(log.matches("l5").count(), 1, "{log}");
    // `main`: the first reading is overtaken by a write made while it was read.
    store::put_latest(&b, state::KEY_MAIN, "old").await.unwrap();
    let reads = std::sync::atomic::AtomicUsize::new(0);
    store::put_fresh(&b, state::KEY_MAIN, || async {
        let n = reads.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        if n == 0 {
            store::put_latest(&b, state::KEY_MAIN, "newer")
                .await
                .unwrap();
        }
        Ok(format!("reading {n}"))
    })
    .await
    .unwrap();
    assert_eq!(reads.load(std::sync::atomic::Ordering::SeqCst), 2);
    assert_eq!(
        b.state_get(state::KEY_MAIN).await.unwrap().unwrap().value,
        "reading 1",
        "the reading made after the newer value"
    );
    // r6's finding 9 on #254: from absent (never written, then deleted), a newer value
    // written and cleared during the first reading overtakes it too; nothing is read again
    // at the write.
    for deleted in [false, true] {
        let key = format!("main.test{deleted}");
        if deleted {
            store::put_latest(&b, &key, "old").await.unwrap();
            b.state_del(&key).await.unwrap();
        }
        let reads = std::sync::atomic::AtomicUsize::new(0);
        store::put_fresh(&b, &key, || async {
            let n = reads.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            if n == 0 {
                store::put_latest(&b, &key, "newer").await.unwrap();
                b.state_del(&key).await.unwrap();
            }
            Ok(format!("reading {n}"))
        })
        .await
        .unwrap();
        assert_eq!(reads.load(std::sync::atomic::Ordering::SeqCst), 2, "{key}");
        assert_eq!(
            b.state_get(&key).await.unwrap().unwrap().value,
            "reading 1",
            "{key}"
        );
    }
}
