use super::*;

async fn one_of_two_concurrent_acquirers_holds_the_lease(layout: Layout) {
    let Some(hub) = Hub::start(layout) else {
        return;
    };
    hub.ready().await;
    let (a, b) = (hub.bus().await, hub.bus().await);
    let (ra, rb) = tokio::join!(
        a.lock_acquire(LAND, "build-1 pid 1 (land #1)"),
        b.lock_acquire(LAND, "build-2 pid 2 (land #2)")
    );
    let (won, lost, loser) = match (ra, rb) {
        (Ok(l), Err(e)) => (l, e, "build-2"),
        (Err(e), Ok(l)) => (l, e, "build-1"),
        (Ok(_), Ok(_)) => panic!("both acquired {LAND}"),
        (Err(x), Err(y)) => panic!("neither acquired {LAND}: {x}; {y}"),
    };
    match &lost {
        BusError::Held {
            name,
            holder,
            since,
        } => {
            assert_eq!(name, LAND);
            assert_eq!(holder, &won.record().holder);
            assert!(!holder.starts_with(loser), "{holder}");
            assert_eq!(since, &won.record().acquired_at);
        }
        other => panic!("not Held: {other}"),
    }
    assert!(lost.to_string().contains("is held by"), "{lost}");
    // Other names are independent.
    a.lock_acquire("lock.land.hgl_spec", "x")
        .await
        .unwrap()
        .release()
        .await
        .unwrap();
    assert!(won.release().await.unwrap());
}

async fn a_released_lease_can_be_taken_again(layout: Layout) {
    let Some(hub) = Hub::start(layout) else {
        return;
    };
    let bus = hub.ready().await;
    assert_eq!(bus.lock_get(LAND).await.unwrap(), None);
    let first = bus.lock_acquire(LAND, "first").await.unwrap();
    assert_eq!(
        bus.lock_get(LAND).await.unwrap().as_ref(),
        Some(first.record())
    );
    assert!(matches!(
        bus.lock_acquire(LAND, "second").await,
        Err(BusError::Held { .. })
    ));
    assert!(first.release().await.unwrap());
    assert_eq!(bus.lock_get(LAND).await.unwrap(), None);
    let second = bus.lock_acquire(LAND, "second").await.unwrap();
    assert_eq!(second.record().holder, "second");
    assert!(matches!(
        bus.lock_acquire(LAND, "third").await,
        Err(BusError::Held { holder, .. }) if holder == "second"
    ));
    // Taken over only from the holder named as dead, and only once.
    assert!(matches!(
        bus.lock_take_over(LAND, "third", "first").await,
        Err(BusError::Held { holder, .. }) if holder == "second"
    ));
    let (a, b) = tokio::join!(
        bus.lock_take_over(LAND, "third", "second"),
        bus.lock_take_over(LAND, "fourth", "second")
    );
    assert!(a.is_ok() != b.is_ok(), "one takes it over");
    let third = a.or(b).unwrap();
    assert!(
        !second.release().await.unwrap(),
        "the dead holder's lease is gone"
    );
    assert_eq!(
        bus.lock_get(LAND).await.unwrap().map(|r| r.holder),
        Some(third.record().holder.clone())
    );
    assert!(third.release().await.unwrap());
    let fresh = bus.lock_take_over(LAND, "fifth", "gone").await.unwrap();
    assert_eq!(
        fresh.record().holder,
        "fifth",
        "absent: taken as by lock_acquire"
    );
    assert!(fresh.release().await.unwrap());
    assert!(matches!(
        bus.lock_acquire("bad..name", "x").await,
        Err(BusError::Nats(_))
    ));
}

async fn a_refreshed_lease_outlives_max_age_and_an_abandoned_one_expires(layout: Layout) {
    let Some(hub) = Hub::start(layout) else {
        return;
    };
    let max_age = Duration::from_secs(1);
    hub.as_role(HubRole::Admin)
        .await
        .provision_with(ProvisionOptions {
            locks_max_age: max_age,
        })
        .await
        .unwrap();
    let bus = hub.bus().await;
    let other = hub.bus().await;

    // Refreshed well within max_age, it is kept for several times max_age.
    let mut held = bus.lock_acquire(LAND, "build-1 pid 1").await.unwrap();
    let start = Instant::now();
    while start.elapsed() < max_age * 3 {
        tokio::time::sleep(max_age / 4).await;
        let before = held.revision();
        held.refresh().await.unwrap();
        assert!(held.revision() > before);
        assert!(
            matches!(
                other.lock_acquire(LAND, "build-2 pid 2").await,
                Err(BusError::Held { .. })
            ),
            "taken at {:?} despite refreshes",
            start.elapsed()
        );
    }

    // Abandoned (a dead holder), it expires and another host takes it.
    let mut taken = None;
    within(15, "the abandoned lease expires", async || {
        match other.lock_acquire(LAND, "build-2 pid 2").await {
            Ok(l) => {
                taken = Some(l);
                true
            }
            Err(BusError::Held { .. }) => false,
            Err(e) => panic!("{e}"),
        }
    })
    .await;
    let taken = taken.unwrap();
    assert_eq!(taken.record().holder, "build-2 pid 2");
    // The old holder can neither keep it nor delete the new holder's lease.
    assert!(matches!(
        held.refresh().await,
        Err(BusError::LeaseLost { .. })
    ));
    assert!(!held.release().await.unwrap());
    assert!(matches!(
        bus.lock_acquire(LAND, "build-1 pid 1").await,
        Err(BusError::Held { holder, .. }) if holder == "build-2 pid 2"
    ));
    assert!(taken.release().await.unwrap());
}

/// A refresh whose PubAck comes after the caller's timeout dropped it, though the hub
/// committed the write, keeps the lease: the next refresh takes the committed revision
/// rather than reporting it lost (hgl-ai#132).
async fn a_refresh_whose_answer_came_late_keeps_the_lease(layout: Layout) {
    let Some(hub) = Hub::start(layout) else {
        return;
    };
    let direct = hub.ready().await;
    let proxy = SlowAck::start(&hub.url).await;
    let bus = hub.connect_at(&proxy.url, HubRole::Seat).await;
    let name = "builder.slow-ack";
    let mut lease = bus.lock_acquire(name, "builder-1 pid 1").await.unwrap();
    let kv = hub.raw().await.get_key_value("HGL_LOCKS").await.unwrap();
    let on_hub = async || kv.entry(name).await.unwrap().unwrap().revision;

    // The caller gives up on the refresh; the hub commits it and answers late.
    let before = lease.revision();
    proxy.delay_next_lease_write(layout, name, Duration::from_millis(1500));
    assert!(
        tokio::time::timeout(Duration::from_millis(300), lease.refresh())
            .await
            .is_err(),
        "the refresh was answered in time"
    );
    within(10, "the late answer is passed on", async || {
        proxy.late() == 1
    })
    .await;
    assert_eq!(
        on_hub().await,
        before + 1,
        "the dropped refresh was committed"
    );
    assert_eq!(lease.revision(), before);

    // The next refresh keeps it, at the hub's revision.
    lease
        .refresh()
        .await
        .expect("a late answer is not a lost lease");
    assert_eq!(lease.revision(), on_hub().await);
    assert_eq!(lease.revision(), before + 2);
    lease.refresh().await.unwrap();
    assert_eq!(lease.revision(), before + 3);
    assert!(matches!(
        direct.lock_acquire(name, "builder-2 pid 2").await,
        Err(BusError::Held { holder, .. }) if holder == "builder-1 pid 1"
    ));

    // A lease another holder wrote over is still lost.
    let other = direct
        .lock_take_over(name, "builder-2 pid 2", "builder-1 pid 1")
        .await
        .unwrap();
    assert!(matches!(
        lease.refresh().await,
        Err(BusError::LeaseLost { .. })
    ));
    assert!(!lease.release().await.unwrap());
    assert!(other.release().await.unwrap());
}

/// A release whose lease was moved on by a refresh the caller dropped (the hub committed
/// it; its answer came late) still deletes the lease, rather than leaving it to expire
/// after `max_age` (hgl-ai#134).
async fn a_release_after_a_refresh_whose_answer_came_late_deletes_the_lease(layout: Layout) {
    let Some(hub) = Hub::start(layout) else {
        return;
    };
    let direct = hub.ready().await;
    let proxy = SlowAck::start(&hub.url).await;
    let bus = hub.connect_at(&proxy.url, HubRole::Seat).await;
    let name = "seat.slow-release";
    let mut lease = bus.lock_acquire(name, "bridge-1 pid 1").await.unwrap();
    let before = lease.revision();
    proxy.delay_next_lease_write(layout, name, Duration::from_millis(1500));
    assert!(
        tokio::time::timeout(Duration::from_millis(300), lease.refresh())
            .await
            .is_err(),
        "the refresh was answered in time"
    );
    within(10, "the late answer is passed on", async || {
        proxy.late() == 1
    })
    .await;
    let kv = hub.raw().await.get_key_value("HGL_LOCKS").await.unwrap();
    assert_eq!(
        kv.entry(name).await.unwrap().unwrap().revision,
        before + 1,
        "the dropped refresh was committed"
    );
    assert_eq!(lease.revision(), before);

    assert!(lease.release().await.unwrap(), "released, not leaked");
    assert_eq!(direct.lock_get(name).await.unwrap(), None);
    let next = direct.lock_acquire(name, "bridge-2 pid 2").await.unwrap();

    // A lease another holder wrote over is not deleted by the old holder's release.
    let taker = direct
        .lock_take_over(name, "bridge-3 pid 3", "bridge-2 pid 2")
        .await
        .unwrap();
    assert!(!next.release().await.unwrap());
    assert_eq!(
        direct.lock_get(name).await.unwrap().as_ref(),
        Some(taker.record())
    );
    assert!(taker.release().await.unwrap());
}

/// Each acquisition has its own token, so a lease never mistakes another for its own: not
/// one taken over by the same holder, nor one with the same holder and `acquired_at` (an
/// expired lease re-acquired in the same second). Before the token the two ping-ponged,
/// each refresh adopting the other's write (hgl-ai#134).
async fn a_lease_with_the_same_holder_and_second_is_not_ours(layout: Layout) {
    let Some(hub) = Hub::start(layout) else {
        return;
    };
    let bus = hub.ready().await;
    let name = "builder.same-second";
    let mut old = bus.lock_acquire(name, "builder-1 pid 1").await.unwrap();
    assert_eq!(old.record().token.len(), 32);

    // The same holder takes it over (a restart that found its own lease).
    let mut new = bus
        .lock_take_over(name, "builder-1 pid 1", "builder-1 pid 1")
        .await
        .unwrap();
    assert_eq!(new.record().holder, old.record().holder);
    assert_ne!(new.record().token, old.record().token);
    assert!(matches!(
        old.refresh().await,
        Err(BusError::LeaseLost { .. })
    ));
    new.refresh().await.unwrap();
    assert!(matches!(
        old.refresh().await,
        Err(BusError::LeaseLost { .. })
    ));

    // The same holder and second, another token: what a re-acquire of an expired lease
    // in the same second writes. Written directly, so the second is the same for sure.
    let kv = hub.raw().await.get_key_value("HGL_LOCKS").await.unwrap();
    let twin = hgl_ai_proto::LockRecord {
        token: "0".repeat(32),
        ..new.record().clone()
    };
    let at = kv
        .put(name, serde_json::to_vec(&twin).unwrap().into())
        .await
        .unwrap();
    assert!(matches!(
        new.refresh().await,
        Err(BusError::LeaseLost { .. })
    ));
    assert!(!new.release().await.unwrap());
    assert!(!old.release().await.unwrap());
    let entry = kv.entry(name).await.unwrap().unwrap();
    assert_eq!(entry.revision, at, "neither old lease wrote over it");
    assert_eq!(bus.lock_get(name).await.unwrap(), Some(twin));
}

live_cases! { shared_token: Token, single_account: Users, role_accounts: Accounts; {
    one_of_two_concurrent_acquirers_holds_the_lease,
    a_released_lease_can_be_taken_again,
    a_refreshed_lease_outlives_max_age_and_an_abandoned_one_expires,
    a_refresh_whose_answer_came_late_keeps_the_lease,
    a_release_after_a_refresh_whose_answer_came_late_deletes_the_lease,
    a_lease_with_the_same_holder_and_second_is_not_ours,
} }

#[tokio::test]
async fn an_account_seat_confirms_its_reserved_generation_after_a_jetstream_restart() {
    use hgl_ai_bus::power::{PowerEvent, Presence, ServiceRecord};
    let Some(mut h) = Hub::start(Layout::Accounts) else {
        return;
    };
    let b = h.ready().await;
    let lease = b.lock_acquire("seat.w1", "first").await.unwrap();
    let rec: HostRecord = serde_json::from_value(serde_json::json!({"host":"worker",
        "can_sleep":true,"seats":[{"seat":"w1","role":"implementor","runtime":"codex","family":"gpt","model":"worker"}],
        "memcap_gb":1,"work_root_free_gb":1,"updated_at":"now"})).unwrap();
    let p = Presence {
        member: ServiceRecord::Bridge(Box::new(rec)),
        claims: vec![lease.claim()],
        grace_secs: 2700,
        power: Default::default(),
        released: false,
        jobs: vec![],
        recovery: None,
    };
    b.power_event("restart", p.clone(), PowerEvent::Heartbeat)
        .await
        .unwrap();
    let sleep = b
        .power_event("restart", p.clone(), PowerEvent::Sleep)
        .await
        .unwrap();
    // Remove the underlying message as MaxAge would, without a delete marker.
    let stream = h.raw().await.get_stream("KV_HGL_LOCKS").await.unwrap();
    stream
        .purge()
        .filter("$KV.HGL_LOCKS.seat.w1")
        .await
        .unwrap();
    drop(b);
    h.restart();
    let worker = h.ready().await;
    assert_eq!(worker.hosts().await.unwrap()[0].power, sleep);
    assert!(worker.lock_get("seat.w1").await.unwrap().is_none());
    assert!(matches!(
        worker.lock_acquire("seat.w1", "second").await,
        Err(BusError::Held { .. })
    ));
    worker
        .power_event("restart", p, PowerEvent::Wake)
        .await
        .unwrap();
    assert_eq!(
        worker.lock_get("seat.w1").await.unwrap().as_ref(),
        Some(lease.record())
    );
}
