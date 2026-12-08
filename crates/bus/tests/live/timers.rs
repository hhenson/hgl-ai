use hgl_ai_bus::scheduler::{BusSchedulerBackend, SchedulerEngine};
use hgl_ai_bus::timers::{
    KV_TIMERS, REQ_PURGE_TTL, TIMER_EPOCH_KEY, TIMER_GENERATOR_LEASE, TIMER_PROBE_KEY, TimerStore,
    bucket_config,
};

use super::*;

async fn setup_timers_hub(layout: Layout, locks_max_age: Duration) -> Option<(Hub, Bus)> {
    let hub = Hub::start(layout)?;
    let admin = hub.as_role(HubRole::Admin).await;
    admin
        .provision_with(ProvisionOptions { locks_max_age })
        .await
        .unwrap();
    Some((hub, admin))
}

/// TIMER-18: a holder that confirms its lease, stalls, and resumes after a successor
/// installs its epoch has its `st` write refused by the store CAS and stops; another
/// holder that confirms, stalls before its first `def` write, and resumes after a
/// successor's epoch has that first `def` write refused by the store CAS too.
async fn stalled_holder_is_fenced_on_st_and_first_def_and_stops(layout: Layout) {
    let Some((hub, direct)) = setup_timers_hub(layout, Duration::from_secs(1)).await else {
        return;
    };
    let proxy = SlowAck::start(&hub.url).await;
    let a = hub.connect_at(&proxy.url, HubRole::Admin).await;
    let b = hub.connect_at(&proxy.url, HubRole::Admin).await;
    let c = hub.as_role(HubRole::Admin).await;

    let mut store_a = TimerStore::try_acquire(&a, "gen-a").await.unwrap();
    let def_rev = store_a
        .put(&a, "def.coord.t1", br#"{"gen":1}"#)
        .await
        .unwrap();
    let st_rev = store_a
        .put(&a, "st.coord.t1", br#"{"phase":"idle"}"#)
        .await
        .unwrap();
    assert!(st_rev > def_rev);

    // A confirms its lease, starts its `st` write inside the confirmation window, and
    // stalls in flight while its lease expires and B installs B's epoch.
    store_a.refresh().await.unwrap();
    let gen_a = store_a.generation();
    let (intercepted, release) = proxy.hold_next_outbound(format!("$KV.{KV_TIMERS}.st.coord.t1"));
    let a_write = tokio::spawn(async move {
        let r = store_a
            .put(&a, "st.coord.t1", br#"{"phase":"stale"}"#)
            .await;
        (a, store_a, r)
    });
    tokio::time::timeout(Duration::from_secs(10), intercepted)
        .await
        .expect("A sent st HPUB")
        .unwrap();

    let mut store_b = None;
    within(
        15,
        "successor B acquires timer.generator",
        async || match TimerStore::try_acquire(&b, "gen-b").await {
            Ok(s) => {
                store_b = Some(s);
                true
            }
            Err(BusError::Held { .. }) => false,
            Err(e) => panic!("unexpected acquire error: {e}"),
        },
    )
    .await;
    let mut store_b = store_b.unwrap();
    assert!(store_b.generation() > gen_a);

    // A resumes: store refuses `st` with Fenced, value unchanged, A stops.
    release.send(()).unwrap();
    let (a, mut store_a, err) = a_write.await.unwrap();
    let err = err.unwrap_err();
    assert!(matches!(err, BusError::Fenced { .. }), "{err:?}");
    assert!(store_a.is_stopped());
    assert_eq!(
        direct
            .timers_get("st.coord.t1")
            .await
            .unwrap()
            .unwrap()
            .value,
        br#"{"phase":"idle"}"#
    );
    // Once stopped, A refuses every further write/delete/purge/refresh without writing.
    assert!(matches!(
        store_a.put(&a, "def.coord.after_stop", br#"{}"#).await,
        Err(BusError::LeaseLost { .. })
    ));
    assert!(matches!(
        store_a.delete(&a, "st.coord.t1").await,
        Err(BusError::LeaseLost { .. })
    ));
    assert!(matches!(
        store_a.purge_req(&a, "req.coord.r1").await,
        Err(BusError::LeaseLost { .. })
    ));
    assert!(matches!(
        store_a.refresh().await,
        Err(BusError::LeaseLost { .. })
    ));
    assert_eq!(
        direct.timers_get("def.coord.after_stop").await.unwrap(),
        None
    );

    // Now B confirms its lease, starts its first `def` write for a new timer, and stalls
    // in flight while C takes over and installs C's epoch.
    store_b.refresh().await.unwrap();
    let gen_b = store_b.generation();
    let (intercepted, release) =
        proxy.hold_next_outbound(format!("$KV.{KV_TIMERS}.def.coord.brand-new"));
    let b_write = tokio::spawn(async move {
        let r = store_b
            .put(&b, "def.coord.brand-new", br#"{"gen":2}"#)
            .await;
        (store_b, r)
    });
    tokio::time::timeout(Duration::from_secs(10), intercepted)
        .await
        .expect("B sent def HPUB")
        .unwrap();

    let mut store_c = None;
    within(
        15,
        "successor C acquires timer.generator",
        async || match TimerStore::try_acquire(&c, "gen-c").await {
            Ok(s) => {
                store_c = Some(s);
                true
            }
            Err(BusError::Held { .. }) => false,
            Err(e) => panic!("unexpected acquire error: {e}"),
        },
    )
    .await;
    let mut store_c = store_c.unwrap();
    assert!(store_c.generation() > gen_b);

    // B resumes: store refuses its first `def` write, nothing created, B stops.
    release.send(()).unwrap();
    let (store_b, err) = b_write.await.unwrap();
    let err = err.unwrap_err();
    assert!(matches!(err, BusError::Fenced { .. }), "{err:?}");
    assert!(store_b.is_stopped());
    assert_eq!(c.timers_get("def.coord.brand-new").await.unwrap(), None);

    // C's writes and deletes work, and key listing creates no consumers on KV_HGL_TIMERS.
    store_c
        .put(&c, "def.coord.brand-new", br#"{"gen":3}"#)
        .await
        .unwrap();
    store_c.delete(&c, "def.coord.t1").await.unwrap();
    assert_eq!(c.timers_get("def.coord.t1").await.unwrap(), None);
    assert_eq!(
        c.timers_keys("").await.unwrap(),
        vec!["def.coord.brand-new", "st.coord.t1"]
    );
    assert_eq!(
        c.timers_keys("def.").await.unwrap(),
        vec!["def.coord.brand-new"]
    );
    let stream = hub
        .raw()
        .await
        .get_stream(format!("KV_{KV_TIMERS}"))
        .await
        .unwrap();
    let consumers: Vec<_> = stream.consumer_names().map(|r| r.unwrap()).collect().await;
    assert!(
        consumers.is_empty(),
        "timers_keys must create no consumer on KV_HGL_TIMERS: {consumers:?}"
    );
    assert!(store_c.release().await.unwrap());
}

async fn key_history_count(stream: &mut jetstream::stream::Stream, key: &str) -> usize {
    let subject = format!("$KV.{KV_TIMERS}.{key}");
    let counts: Vec<(String, usize)> = stream
        .info_with_subjects(subject)
        .await
        .unwrap()
        .map(|r| r.unwrap())
        .collect()
        .await;
    counts.into_iter().map(|(_, n)| n).sum()
}

/// TIMER-18 & TIMER-22: a purged `req` key rolls up its history immediately and leaves no
/// history or subject after its marker TTL expires; after 32 purge markers expire at the
/// tip of `KV_HGL_TIMERS`, the current holder's next fenced write still succeeds while a
/// former holder's write and purge are refused.
async fn writes_succeed_after_32_purge_markers_expire_at_the_tip_and_req_leaves_no_history(
    layout: Layout,
) {
    let Some((hub, a)) = setup_timers_hub(layout, Duration::from_secs(1)).await else {
        return;
    };
    let b = hub.as_role(HubRole::Admin).await;
    let js = hub.raw().await;
    let kv = js.get_key_value(KV_TIMERS).await.unwrap();

    // Hold a stale predecessor A whose lease expires so we can verify it stays fenced
    // even after 32 purge markers expire at the tip.
    let mut stale_a = TimerStore::try_acquire(&a, "gen-a").await.unwrap();
    let mut store_b = None;
    within(
        15,
        "successor B acquires timer.generator",
        async || match TimerStore::try_acquire(&b, "gen-b").await {
            Ok(s) => {
                store_b = Some(s);
                true
            }
            Err(BusError::Held { .. }) => false,
            Err(e) => panic!("unexpected acquire error: {e}"),
        },
    )
    .await;
    let mut store_b = store_b.unwrap();

    let mut stream = js.get_stream(format!("KV_{KV_TIMERS}")).await.unwrap();

    // Standard 1 h req purge (TIMER-22 default): accepted and rolls up prior history.
    store_b
        .put(&b, "req.alice.long-ttl", br#"{"ok":1}"#)
        .await
        .unwrap();
    store_b
        .put(&b, "req.alice.long-ttl", br#"{"ok":2}"#)
        .await
        .unwrap();
    assert_eq!(
        key_history_count(&mut stream, "req.alice.long-ttl").await,
        2
    );
    let purge_long_seq = store_b.purge_req(&b, "req.alice.long-ttl").await.unwrap();
    assert_eq!(b.timers_get("req.alice.long-ttl").await.unwrap(), None);
    assert_eq!(
        key_history_count(&mut stream, "req.alice.long-ttl").await,
        1,
        "prior revisions rolled up immediately"
    );
    let long_entry = kv.entry("req.alice.long-ttl").await.unwrap().unwrap();
    assert_eq!(long_entry.operation, jetstream::kv::Operation::Purge);
    assert_eq!(long_entry.revision, purge_long_seq);
    assert_eq!(REQ_PURGE_TTL, Duration::from_secs(3600));

    // Multi-revision `req` key purged with short marker TTL (1 s): prior revisions rolled
    // up immediately, then after 1 s the purge marker itself expires leaving no history.
    for n in 1..=3 {
        store_b
            .put(&b, "req.alice.multi", format!("{{\"v\":{n}}}").as_bytes())
            .await
            .unwrap();
    }
    assert_eq!(key_history_count(&mut stream, "req.alice.multi").await, 3);
    store_b
        .purge_req_with_ttl(&b, "req.alice.multi", Duration::from_secs(1))
        .await
        .unwrap();
    assert_eq!(b.timers_get("req.alice.multi").await.unwrap(), None);
    assert_eq!(key_history_count(&mut stream, "req.alice.multi").await, 1);
    let mid_entry = kv.entry("req.alice.multi").await.unwrap().unwrap();
    assert_eq!(mid_entry.operation, jetstream::kv::Operation::Purge);

    // Write 32 `req` keys, then purge all 32 right at the tip of `KV_HGL_TIMERS` with 1 s
    // marker TTL and write nothing after them.
    for i in 0..32 {
        store_b
            .put(
                &b,
                &format!("req.batch.r{i}"),
                format!("{{\"i\":{i}}}").as_bytes(),
            )
            .await
            .unwrap();
    }
    for i in 0..32 {
        store_b
            .purge_req_with_ttl(&b, &format!("req.batch.r{i}"), Duration::from_secs(1))
            .await
            .unwrap();
    }
    let tip_seq = store_b.token().unwrap();
    // Refresh B's lease while waiting for the 1 s markers to expire.
    store_b.refresh().await.unwrap();

    within(15, "all 32+1 short-TTL purge markers expire", async || {
        store_b.refresh().await.unwrap();
        let subjects: Vec<String> = stream
            .info_with_subjects(format!("$KV.{KV_TIMERS}.req.batch.*"))
            .await
            .unwrap()
            .map(|r| r.unwrap().0)
            .collect()
            .await;
        let multi = kv.entry("req.alice.multi").await.unwrap();
        subjects.is_empty() && multi.is_none()
    })
    .await;

    // A purged `req` key leaves no entry, no history, and no subject in the stream.
    assert!(kv.entry("req.alice.multi").await.unwrap().is_none());
    assert_eq!(key_history_count(&mut stream, "req.alice.multi").await, 0);
    assert!(
        stream
            .get_first_raw_message_by_subject(format!("$KV.{KV_TIMERS}.req.alice.multi"), 1)
            .await
            .is_err(),
        "no stored message left for req.alice.multi"
    );
    for i in 0..32 {
        let key = format!("req.batch.r{i}");
        assert!(
            kv.entry(&key).await.unwrap().is_none(),
            "{key} still present"
        );
    }
    let all_subjects: Vec<String> = stream
        .info_with_subjects(format!("$KV.{KV_TIMERS}.>"))
        .await
        .unwrap()
        .map(|r| r.unwrap().0)
        .collect()
        .await;
    assert_eq!(
        all_subjects.len(),
        3,
        "only incarnation anchor, epoch, and req.alice.long-ttl remain: {all_subjects:?}"
    );
    // The stream's last sequence never went back after the 32 markers expired at the tip.
    let info = stream.info().await.unwrap();
    assert_eq!(info.state.last_sequence, tip_seq);

    // With nothing written since the 32 markers expired, B's next fenced write succeeds.
    let next_seq = store_b
        .put(&b, "st.alice.after-expiry", br#"{"ok":true}"#)
        .await
        .unwrap();
    assert_eq!(next_seq, tip_seq + 1);
    assert_eq!(
        b.timers_get("st.alice.after-expiry")
            .await
            .unwrap()
            .unwrap()
            .value,
        br#"{"ok":true}"#
    );

    // A former holder's purge after its lease expired is refused and stops the holder.
    let stale_err = stale_a
        .purge_req_with_ttl(&a, "req.batch.r0", Duration::from_secs(1))
        .await
        .unwrap_err();
    assert!(
        matches!(
            stale_err,
            BusError::Fenced { .. } | BusError::LeaseLost { .. }
        ),
        "{stale_err:?}"
    );
    assert!(stale_a.is_stopped());

    assert!(store_b.release().await.unwrap());
}

/// PC-11: two generators contend for `timer.generator` — one holds and writes while the
/// second waits until the first releases, then takes over with a higher generation.
async fn two_generators_one_holds_the_other_waits(layout: Layout) {
    let Some((hub, a)) = setup_timers_hub(layout, Duration::from_secs(30)).await else {
        return;
    };
    let b = hub.as_role(HubRole::Admin).await;

    let mut store_a = TimerStore::try_acquire(&a, "gen-a").await.unwrap();
    let gen_a = store_a.generation();

    // Immediate contention fails with Held naming gen-a.
    let held = TimerStore::try_acquire(&b, "gen-b").await;
    assert!(
        matches!(
            held,
            Err(BusError::Held { ref name, ref holder, .. })
                if name == TIMER_GENERATOR_LEASE && holder == "gen-a"
        ),
        "{held:?}"
    );

    // Second generator waits in the background while A writes and refreshes.
    let (acquired_tx, mut acquired_rx) = tokio::sync::oneshot::channel::<u64>();
    let waiter = tokio::spawn(async move {
        let mut store_b = TimerStore::acquire_with_poll(
            &b,
            "gen-b",
            Duration::from_secs(15),
            Duration::from_millis(50),
        )
        .await
        .unwrap();
        let gen_b = store_b.generation();
        let _ = acquired_tx.send(gen_b);
        store_b
            .put(&b, "st.u.t1", br#"{"owner":"gen-b"}"#)
            .await
            .unwrap();
        assert!(store_b.release().await.unwrap());
        gen_b
    });

    store_a
        .put(&a, "def.u.t1", br#"{"owner":"gen-a"}"#)
        .await
        .unwrap();
    store_a.refresh().await.unwrap();
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(
        acquired_rx.try_recv().is_err(),
        "second generator must keep waiting while first holds"
    );

    // First generator releases; second acquires promptly with a higher generation.
    assert!(store_a.release().await.unwrap());
    let gen_b = tokio::time::timeout(Duration::from_secs(10), waiter)
        .await
        .expect("waiter finished in time")
        .unwrap();
    assert!(gen_b > gen_a);
    assert_eq!(
        a.timers_get("st.u.t1").await.unwrap().unwrap().value,
        br#"{"owner":"gen-b"}"#
    );
    assert_eq!(a.timers_epoch().await.unwrap().unwrap().holder, "gen-b");
}

/// Bucket identity binding and epoch order:
/// 1. A delayed holder whose lease expired before installing its epoch cannot install over
///    a successor's epoch.
/// 2. Recreating `HGL_LOCKS` invalidates the old holder's writes and release.
/// 3. Recreating `HGL_TIMERS` invalidates the old holder's writes even if the new bucket
///    reaches the exact same stream sequence number.
async fn delayed_former_holder_cannot_install_epoch_or_hijack_recreated_buckets(layout: Layout) {
    // (1) Delayed epoch installation.
    {
        let Some((hub, a)) = setup_timers_hub(layout, Duration::from_secs(1)).await else {
            return;
        };
        let b = hub.as_role(HubRole::Admin).await;
        let raw_lease_a = a
            .lock_acquire(TIMER_GENERATOR_LEASE, "gen-a")
            .await
            .unwrap();
        let mut store_b = None;
        within(
            15,
            "B acquires after A's lease expires",
            async || match TimerStore::try_acquire(&b, "gen-b").await {
                Ok(s) => {
                    store_b = Some(s);
                    true
                }
                Err(BusError::Held { .. }) => false,
                Err(e) => panic!("{e}"),
            },
        )
        .await;
        let mut store_b = store_b.unwrap();
        store_b.put(&b, "st.u.t1", br#"{"by":"b"}"#).await.unwrap();

        let late = TimerStore::from_lease(&a, raw_lease_a).await;
        assert!(matches!(late, Err(BusError::LeaseLost { .. })), "{late:?}");
        assert_eq!(b.timers_epoch().await.unwrap().unwrap().holder, "gen-b");
        assert_eq!(
            b.timers_get("st.u.t1").await.unwrap().unwrap().value,
            br#"{"by":"b"}"#
        );
        // B's lease and token are untouched.
        store_b.put(&b, "st.u.t1", br#"{"by":"b2"}"#).await.unwrap();
        assert!(store_b.release().await.unwrap());
    }

    // (2) Recreating HGL_LOCKS invalidates A's writes and release.
    {
        let Some((hub, a)) = setup_timers_hub(layout, Duration::from_secs(30)).await else {
            return;
        };
        let b = hub.as_role(HubRole::Admin).await;
        let mut store_a = TimerStore::try_acquire(&a, "gen-a").await.unwrap();
        let js = hub.raw().await;
        js.delete_stream(format!("KV_{KV_LOCKS}")).await.unwrap();
        b.provision_with(ProvisionOptions {
            locks_max_age: Duration::from_secs(30),
        })
        .await
        .unwrap();
        let lease_b = b
            .lock_acquire(TIMER_GENERATOR_LEASE, "gen-b")
            .await
            .unwrap();

        let err = store_a.put(&a, "st.u.t1", br#"{"stale":true}"#).await;
        assert!(matches!(err, Err(BusError::LeaseLost { .. })), "{err:?}");
        assert!(store_a.is_stopped());
        assert_eq!(b.timers_get("st.u.t1").await.unwrap(), None);
        assert!(
            !store_a.release().await.unwrap(),
            "A must not delete B's lease in recreated HGL_LOCKS"
        );
        assert_eq!(
            b.lock_get(TIMER_GENERATOR_LEASE)
                .await
                .unwrap()
                .unwrap()
                .holder,
            "gen-b"
        );
        assert!(lease_b.release().await.unwrap());
    }

    // (3) Recreating HGL_TIMERS invalidates A's writes even at the exact same sequence.
    {
        let Some((hub, a)) = setup_timers_hub(layout, Duration::from_secs(30)).await else {
            return;
        };
        let b = hub.as_role(HubRole::Admin).await;
        let mut store_a = TimerStore::try_acquire(&a, "gen-a").await.unwrap();
        let seq_a = store_a.put(&a, "st.u.t1", br#"{"v":1}"#).await.unwrap();
        assert_eq!(seq_a, 3);

        let js = hub.raw().await;
        js.delete_stream(format!("KV_{KV_TIMERS}")).await.unwrap();
        js.create_stream(bucket_config()).await.unwrap();
        // Bring the recreated KV_HGL_TIMERS to the exact same sequence (3) so only the
        // bucket identity / incarnation check prevents A's stale write from succeeding!
        let kv = js.get_key_value(KV_TIMERS).await.unwrap();
        kv.put("inc.other", b"other".as_slice().into())
            .await
            .unwrap();
        kv.put(TIMER_EPOCH_KEY, br#"{"holder":"other"}"#.as_slice().into())
            .await
            .unwrap();
        let new_seq = kv
            .put("st.u.t1", br#"{"v":"new-bucket"}"#.as_slice().into())
            .await
            .unwrap();
        assert_eq!(new_seq, seq_a);

        let err = store_a
            .put(&a, "st.u.t1", br#"{"v":"hijacked"}"#)
            .await
            .unwrap_err();
        assert!(matches!(err, BusError::LeaseLost { .. }), "{err:?}");
        assert!(store_a.is_stopped());
        assert_eq!(
            b.timers_get("st.u.t1").await.unwrap().unwrap().value,
            br#"{"v":"new-bucket"}"#
        );
        assert!(store_a.release().await.unwrap());
    }
}

/// Fail-closed stream fence check on an empty bucket, and automatic re-check after
/// reconnecting to a restarted server on the same port and store.
async fn timers_fence_check_fails_closed_and_rechecks_after_reconnect(layout: Layout) {
    let Some((mut hub, bus)) = setup_timers_hub(layout, Duration::from_secs(30)).await else {
        return;
    };
    // Empty bucket: Probe 1 rejects with 10071 without committing anything, and Probe 2
    // fails closed because no non-probe subject exists to distinguish revisions.
    for _ in 0..2 {
        let err = bus.timers_fence_check().await;
        assert!(matches!(err, Err(BusError::FenceUnsupported(_))), "{err:?}");
        assert_eq!(bus.timers_get(TIMER_PROBE_KEY).await.unwrap(), None);
        assert_eq!(bus.timers_last_sequence().await.unwrap(), 0);
    }

    // Acquiring writes the epoch and passes the stream fence check.
    let mut store = TimerStore::try_acquire(&bus, "gen-a").await.unwrap();
    store.put(&bus, "st.u.t1", br#"{"v":1}"#).await.unwrap();

    // Restart nats-server on the same port and store (new server_id): the next write
    // re-runs the stream fence check on the new server and succeeds.
    hub.restart_same_port();
    let deadline = Instant::now() + Duration::from_secs(20);
    while bus.timers_get("st.u.t1").await.is_err() {
        assert!(Instant::now() < deadline, "no reconnect");
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    store.put(&bus, "st.u.t2", br#"{"v":2}"#).await.unwrap();
    assert_eq!(
        bus.timers_get("st.u.t2").await.unwrap().unwrap().value,
        br#"{"v":2}"#
    );
    assert!(store.release().await.unwrap());
}

/// PC-10: a fenced write that gets no answer (PubAck times out) returns Unreachable and
/// stops the holder so no later write can proceed with an unknown fence token.
async fn unanswered_fenced_write_stops_the_holder(layout: Layout) {
    let Some((hub, direct)) = setup_timers_hub(layout, Duration::from_secs(30)).await else {
        return;
    };
    let proxy = SlowAck::start(&hub.url).await;
    let bus = hub.connect_at(&proxy.url, HubRole::Admin).await;
    let mut store = TimerStore::try_acquire(&bus, "gen-slow").await.unwrap();

    proxy.delay_next_subject(format!("$KV.{KV_TIMERS}.st.u.slow"), Duration::from_secs(7));
    let err = store
        .put(&bus, "st.u.slow", br#"{"phase":"firing"}"#)
        .await
        .unwrap_err();
    assert!(matches!(err, BusError::Unreachable { .. }), "{err:?}");
    assert!(store.is_stopped());

    // Even after the delayed write actually landed on the hub, the holder refuses any
    // subsequent write because its token became unknown.
    assert!(matches!(
        store.put(&bus, "st.u.after", br#"{"phase":"idle"}"#).await,
        Err(BusError::LeaseLost { .. })
    ));
    assert_eq!(direct.timers_get("st.u.after").await.unwrap(), None);
    assert!(store.release().await.unwrap());
}

/// Finding 1 (P1): a stale purge or delayed epoch install paused after its identity reads
/// cannot land in a recreated `KV_HGL_TIMERS` stream even at an equal sequence number; the
/// successor's stored data and subsequent writes remain intact.
async fn recreated_stream_rejects_in_flight_purge_and_delayed_epoch_preserving_successor_data(
    layout: Layout,
) {
    // Part A: in-flight stale purge expecting sequence 2 after B recreates HGL_TIMERS,
    // installs its epoch at 1, and writes its request at 2.
    {
        let Some((hub, direct)) = setup_timers_hub(layout, Duration::from_secs(1)).await else {
            return;
        };
        let proxy = SlowAck::start(&hub.url).await;
        let a = hub.connect_at(&proxy.url, HubRole::Admin).await;
        let b = hub.as_role(HubRole::Admin).await;

        let mut store_a = TimerStore::try_acquire(&a, "gen-a").await.unwrap();
        let seq_a = store_a
            .put(&a, "req.u.r1", br#"{"owner":"a"}"#)
            .await
            .unwrap();
        assert_eq!(seq_a, 3);

        // Hold A's purge HPUB right after A finishes its pre-publish identity checks.
        let (intercepted, release) = proxy.hold_next_outbound(format!("$KV.{KV_TIMERS}.req.u.r1"));
        let a_purge = tokio::spawn(async move {
            let res = store_a
                .purge_req_with_ttl(&a, "req.u.r1", Duration::from_secs(1))
                .await;
            (store_a, res)
        });
        tokio::time::timeout(Duration::from_secs(10), intercepted)
            .await
            .expect("A sent purge HPUB")
            .unwrap();

        // While A's purge is paused in flight: wait for A's lease to expire, recreate
        // HGL_TIMERS, let B install its incarnation anchor (1) + epoch (2), and write B's
        // request at seq 3 (equal sequence!).
        let js = hub.raw().await;
        js.delete_stream(format!("KV_{KV_TIMERS}")).await.unwrap();
        js.create_stream(bucket_config()).await.unwrap();
        let mut store_b = None;
        within(
            15,
            "B acquires after A's lease expires",
            async || match TimerStore::try_acquire(&b, "gen-b").await {
                Ok(s) => {
                    store_b = Some(s);
                    true
                }
                Err(BusError::Held { .. }) => false,
                Err(e) => panic!("{e}"),
            },
        )
        .await;
        let mut store_b = store_b.unwrap();
        let seq_b = store_b
            .put(&b, "req.u.r1", br#"{"owner":"b"}"#)
            .await
            .unwrap();
        assert_eq!(seq_b, 3, "equal sequence in recreated stream");

        // Release A's paused purge HPUB.
        release.send(()).unwrap();
        let (store_a, res_a) = a_purge.await.unwrap();
        assert!(
            matches!(res_a, Err(BusError::LeaseLost { .. })),
            "A must fail with LeaseLost: {res_a:?}"
        );
        assert!(store_a.is_stopped());

        // Regression check on successor's stored data and next write.
        let b_entry = direct
            .timers_get("req.u.r1")
            .await
            .unwrap()
            .expect("B's request must not be erased by A's stale purge");
        assert_eq!(b_entry.value, br#"{"owner":"b"}"#);
        assert_eq!(b_entry.revision, 3);
        let b_next = store_b
            .put(&b, "st.u.after", br#"{"ok":true}"#)
            .await
            .expect("B's next write must not be fenced");
        assert_eq!(b_next, 4);
        assert!(store_b.release().await.unwrap());
    }

    // Part B: delayed epoch install expecting sequence 2 after B recreates HGL_TIMERS and
    // installs its incarnation anchor (1) + epoch (2).
    {
        let Some((hub, direct)) = setup_timers_hub(layout, Duration::from_secs(1)).await else {
            return;
        };
        // Seed old stream with inc (1) + epoch (2) so A's epoch install expects seq 2.
        let seed = TimerStore::try_acquire(&direct, "seed").await.unwrap();
        assert_eq!(seed.token(), Some(2));
        assert!(seed.release().await.unwrap());

        let proxy = SlowAck::start(&hub.url).await;
        let a = hub.connect_at(&proxy.url, HubRole::Admin).await;
        let b = hub.as_role(HubRole::Admin).await;

        let lease_a = a
            .lock_acquire(TIMER_GENERATOR_LEASE, "gen-a")
            .await
            .unwrap();
        let (intercepted, release) =
            proxy.hold_next_outbound(format!("$KV.{KV_TIMERS}.{TIMER_EPOCH_KEY}"));
        let a_install = tokio::spawn(async move { TimerStore::from_lease(&a, lease_a).await });
        tokio::time::timeout(Duration::from_secs(10), intercepted)
            .await
            .expect("A sent epoch HPUB")
            .unwrap();

        // While A's epoch install is paused in flight: recreate HGL_TIMERS, wait for A's
        // 1 s lease to expire, and let B install its incarnation anchor (1) + epoch (2).
        let js = hub.raw().await;
        js.delete_stream(format!("KV_{KV_TIMERS}")).await.unwrap();
        js.create_stream(bucket_config()).await.unwrap();
        let mut store_b = None;
        within(
            15,
            "B acquires in recreated stream",
            async || match TimerStore::try_acquire(&b, "gen-b").await {
                Ok(s) => {
                    store_b = Some(s);
                    true
                }
                Err(BusError::Held { .. }) => false,
                Err(e) => panic!("{e}"),
            },
        )
        .await;
        let mut store_b = store_b.unwrap();
        assert_eq!(store_b.token(), Some(2));

        // Release A's delayed epoch HPUB.
        release.send(()).unwrap();
        let res_a = a_install.await.unwrap();
        assert!(
            matches!(res_a, Err(BusError::LeaseLost { .. })),
            "delayed epoch install must fail with LeaseLost: {res_a:?}"
        );

        // B's epoch and subsequent write are completely untouched.
        let ep = direct.timers_epoch().await.unwrap().unwrap();
        assert_eq!(ep.holder, "gen-b");
        assert_eq!(direct.timers_last_sequence().await.unwrap(), 2);
        let b_next = store_b
            .put(&b, "st.u.after-epoch", br#"{"ok":true}"#)
            .await
            .expect("B's next write must succeed");
        assert_eq!(b_next, 3);
        assert!(store_b.release().await.unwrap());
    }
}

/// Finding 2 (P1): a delayed lease-refresh reply during epoch install cannot hand out a
/// writer for a lost lease, and an unanswered `refresh()` returning `Unreachable` prevents
/// writes under a successor's lease before the successor installs its epoch.
async fn delayed_or_unanswered_refresh_cannot_yield_writer_or_write_under_successor_lease(
    layout: Layout,
) {
    // Part A: delayed refresh reply during epoch install while B takes timer.generator.
    {
        let Some((hub, direct)) = setup_timers_hub(layout, Duration::from_secs(1)).await else {
            return;
        };
        let proxy = SlowAck::start(&hub.url).await;
        let a = hub.connect_at(&proxy.url, HubRole::Admin).await;
        let b = hub.as_role(HubRole::Admin).await;

        let lease_a = a
            .lock_acquire(TIMER_GENERATOR_LEASE, "gen-a")
            .await
            .unwrap();
        // Delay A's lease-refresh PubAck past the 1 s max_age (still under the 5 s timeout).
        proxy.delay_next_subject(
            format!("$KV.{KV_LOCKS}.{TIMER_GENERATOR_LEASE}"),
            Duration::from_millis(1600),
        );
        let a_install = tokio::spawn(async move { TimerStore::from_lease(&a, lease_a).await });

        // Wait for A's 1 s lease to expire and have B acquire timer.generator WITHOUT
        // installing B's epoch yet.
        let mut lease_b = None;
        within(
            15,
            "B acquires timer.generator during A's delayed refresh",
            async || match b.lock_acquire(TIMER_GENERATOR_LEASE, "gen-b").await {
                Ok(l) => {
                    lease_b = Some(l);
                    true
                }
                Err(BusError::Held { .. }) => false,
                Err(e) => panic!("{e}"),
            },
        )
        .await;
        let lease_b = lease_b.unwrap();

        let res_a = a_install.await.unwrap();
        assert!(
            matches!(res_a, Err(BusError::LeaseLost { .. })),
            "from_lease must not return a writer for a lost lease: {res_a:?}"
        );

        // B installs its epoch and writes normally.
        let mut store_b = TimerStore::from_lease(&b, lease_b).await.unwrap();
        store_b.put(&b, "def.u.t1", br#"{"by":"b"}"#).await.unwrap();
        store_b.put(&b, "st.u.t1", br#"{"by":"b"}"#).await.unwrap();
        assert_eq!(
            direct.timers_epoch().await.unwrap().unwrap().holder,
            "gen-b"
        );
        assert!(store_b.release().await.unwrap());
    }

    // Part B: unanswered refresh returning Unreachable leaves A unable to write under B's
    // lease even before B installs its epoch.
    {
        let Some((hub, direct)) = setup_timers_hub(layout, Duration::from_secs(1)).await else {
            return;
        };
        let proxy = SlowAck::start(&hub.url).await;
        let a = hub.connect_at(&proxy.url, HubRole::Admin).await;
        let b = hub.as_role(HubRole::Admin).await;

        let mut store_a = TimerStore::try_acquire(&a, "gen-a").await.unwrap();
        // Hold refresh reply past the 5 s timeout so refresh() returns Unreachable.
        proxy.delay_next_subject(
            format!("$KV.{KV_LOCKS}.{TIMER_GENERATOR_LEASE}"),
            Duration::from_secs(7),
        );
        let refresh_err = store_a.refresh().await.unwrap_err();
        assert!(
            matches!(refresh_err, BusError::Unreachable { .. }),
            "{refresh_err:?}"
        );

        // B takes timer.generator (has not installed its epoch yet).
        let mut lease_b = None;
        within(
            15,
            "B acquires timer.generator after A's unanswered refresh",
            async || match b.lock_acquire(TIMER_GENERATOR_LEASE, "gen-b").await {
                Ok(l) => {
                    lease_b = Some(l);
                    true
                }
                Err(BusError::Held { .. }) => false,
                Err(e) => panic!("{e}"),
            },
        )
        .await;
        let lease_b = lease_b.unwrap();

        // A must reconfirm ownership and fail with LeaseLost without writing to HGL_TIMERS.
        let put_err = store_a
            .put(&a, "st.u.under-b", br#"{"stale":true}"#)
            .await
            .unwrap_err();
        assert!(matches!(put_err, BusError::LeaseLost { .. }), "{put_err:?}");
        assert!(store_a.is_stopped());
        assert_eq!(direct.timers_get("st.u.under-b").await.unwrap(), None);

        // B installs its epoch and writes normally.
        let mut store_b = TimerStore::from_lease(&b, lease_b).await.unwrap();
        store_b.put(&b, "st.u.b", br#"{"by":"b"}"#).await.unwrap();
        assert!(store_b.release().await.unwrap());
    }
}

/// Finding 3 (P2): `from_lease` binds the destination bus to the lease's hub before
/// touching `HGL_TIMERS` and derives the epoch holder from the lease record.
async fn from_lease_binds_destination_hub_and_derives_holder_from_lease(layout: Layout) {
    let Some((_hub_a, bus_a)) = setup_timers_hub(layout, Duration::from_secs(30)).await else {
        return;
    };
    let Some((_hub_b, bus_b)) = setup_timers_hub(layout, Duration::from_secs(30)).await else {
        return;
    };

    let mut store_b = TimerStore::try_acquire(&bus_b, "gen-b").await.unwrap();
    assert_eq!(store_b.holder(), store_b.lease_record().holder);
    let b_seq = store_b
        .put(&bus_b, "st.u.b", br#"{"by":"b"}"#)
        .await
        .unwrap();
    let epoch_before = bus_b.timers_get(TIMER_EPOCH_KEY).await.unwrap().unwrap();

    // Valid lease from hub A passed with bus B must fail without touching hub B.
    let lease_a = bus_a
        .lock_acquire(TIMER_GENERATOR_LEASE, "gen-a")
        .await
        .unwrap();
    let cross = TimerStore::from_lease(&bus_b, lease_a).await;
    assert!(
        matches!(cross, Err(BusError::LeaseLost { .. })),
        "{cross:?}"
    );

    // Hub B's epoch, stored data, and active generator are completely untouched.
    let epoch_after = bus_b.timers_get(TIMER_EPOCH_KEY).await.unwrap().unwrap();
    assert_eq!(epoch_after.revision, epoch_before.revision);
    assert_eq!(epoch_after.value, epoch_before.value);
    assert_eq!(bus_b.timers_last_sequence().await.unwrap(), b_seq);
    let b_next = store_b
        .put(&bus_b, "st.u.b2", br#"{"by":"b2"}"#)
        .await
        .expect("hub B's active generator must not be fenced");
    assert_eq!(b_next, b_seq + 1);
    assert!(store_b.release().await.unwrap());
}

/// Finding 4 (P2): generic `delete` rejects `req.*` keys so no permanent TTL-less purge
/// marker can be written for a request result (TIMER-22).
async fn delete_rejects_req_keys_without_leaving_permanent_marker(layout: Layout) {
    let Some((_hub, bus)) = setup_timers_hub(layout, Duration::from_secs(30)).await else {
        return;
    };
    let mut store = TimerStore::try_acquire(&bus, "gen-a").await.unwrap();
    store
        .put(&bus, "req.alice.r1", br#"{"ok":true}"#)
        .await
        .unwrap();
    let err = store.delete(&bus, "req.alice.r1").await.unwrap_err();
    assert!(matches!(err, BusError::Nats(_)), "{err:?}");
    assert!(!store.is_stopped(), "local validation must not stop holder");
    assert_eq!(
        bus.timers_get("req.alice.r1").await.unwrap().unwrap().value,
        br#"{"ok":true}"#
    );
    store
        .purge_req_with_ttl(&bus, "req.alice.r1", Duration::from_secs(1))
        .await
        .unwrap();
    assert_eq!(bus.timers_get("req.alice.r1").await.unwrap(), None);
    assert!(store.release().await.unwrap());
}

/// Finding 5 (P2): direct-get timeouts on epoch and probe reads preserve
/// `BusError::Unreachable` (exit 10) instead of collapsing into `BusError::Nats`.
async fn epoch_and_probe_read_timeouts_preserve_unreachable(layout: Layout) {
    let Some((hub, direct)) = setup_timers_hub(layout, Duration::from_secs(30)).await else {
        return;
    };
    let proxy = SlowAck::start(&hub.url).await;
    let bus = hub.connect_at(&proxy.url, HubRole::Admin).await;

    // Timeout reading `epoch` during acquisition (async-nats client request_timeout is 10 s).
    proxy.delay_next_subject(
        format!("$JS.API.DIRECT.GET.KV_{KV_TIMERS}.$KV.{KV_TIMERS}.{TIMER_EPOCH_KEY}"),
        Duration::from_secs(12),
    );
    let err = TimerStore::try_acquire(&bus, "gen-timeout")
        .await
        .unwrap_err();
    assert!(
        matches!(err, BusError::Unreachable { .. }),
        "epoch read timeout must be Unreachable: {err:?}"
    );
    // Acquisition released the lease on failure.
    assert_eq!(direct.lock_get(TIMER_GENERATOR_LEASE).await.unwrap(), None);

    // Timeout reading `epoch.p` during stream fence check.
    proxy.delay_next_subject(
        format!("$JS.API.DIRECT.GET.KV_{KV_TIMERS}.$KV.{KV_TIMERS}.{TIMER_PROBE_KEY}"),
        Duration::from_secs(12),
    );
    let probe_err = bus.timers_fence_check().await.unwrap_err();
    assert!(
        matches!(probe_err, BusError::Unreachable { .. }),
        "probe read timeout must be Unreachable: {probe_err:?}"
    );
}

/// r5 round 2 Finding 1 (P1): delayed epoch install after (a) expired tip + JetStream
/// restart, and (b) failed `timers_fence_check()` on an empty bucket, cannot overwrite a
/// successor in a recreated stream at an equal sequence.
async fn expired_restart_and_empty_probe_tips_cannot_overwrite_recreated_successor(layout: Layout) {
    // Part A: expired purge marker at tip + JetStream restart + stream recreation.
    {
        let Some((mut hub, direct)) = setup_timers_hub(layout, Duration::from_secs(1)).await else {
            return;
        };
        let mut seed = TimerStore::try_acquire(&direct, "seed").await.unwrap();
        seed.put(&direct, "req.u.r1", br#"{"ok":1}"#).await.unwrap();
        let purged_seq = seed
            .purge_req_with_ttl(&direct, "req.u.r1", Duration::from_secs(1))
            .await
            .unwrap();
        assert_eq!(purged_seq, 4);
        assert!(seed.release().await.unwrap());

        let js = hub.raw().await;
        let kv = js.get_key_value(KV_TIMERS).await.unwrap();
        within(15, "req.u.r1 purge marker expires", async || {
            kv.entry("req.u.r1").await.unwrap().is_none()
        })
        .await;
        hub.restart();

        let proxy = SlowAck::start(&hub.url).await;
        let a = hub.connect_at(&proxy.url, HubRole::Admin).await;
        let b = hub.as_role(HubRole::Admin).await;
        let direct2 = hub.as_role(HubRole::Admin).await;

        let lease_a = a
            .lock_acquire(TIMER_GENERATOR_LEASE, "gen-a")
            .await
            .unwrap();
        let (intercepted, release) =
            proxy.hold_next_outbound(format!("$KV.{KV_TIMERS}.{TIMER_EPOCH_KEY}"));
        let a_install = tokio::spawn(async move { TimerStore::from_lease(&a, lease_a).await });
        tokio::time::timeout(Duration::from_secs(10), intercepted)
            .await
            .expect("A sent epoch HPUB after expired tip + restart")
            .unwrap();

        // While A's epoch HPUB (expecting seq 4) is held: recreate HGL_TIMERS, wait for
        // A's 1 s lease to expire, and let B bring the replacement stream to exact seq 4!
        let js2 = hub.raw().await;
        js2.delete_stream(format!("KV_{KV_TIMERS}")).await.unwrap();
        js2.create_stream(bucket_config()).await.unwrap();
        let mut store_b = None;
        within(
            15,
            "B acquires in recreated stream",
            async || match TimerStore::try_acquire(&b, "gen-b").await {
                Ok(s) => {
                    store_b = Some(s);
                    true
                }
                Err(BusError::Held { .. }) => false,
                Err(e) => panic!("{e}"),
            },
        )
        .await;
        let mut store_b = store_b.unwrap();
        store_b.put(&b, "def.u.b", br#"{"b":1}"#).await.unwrap();
        let seq_b = store_b.put(&b, "st.u.b", br#"{"b":2}"#).await.unwrap();
        assert_eq!(seq_b, purged_seq, "replacement stream at equal sequence 4");

        // Release A's delayed epoch HPUB: refused at commit by the incarnation anchor!
        release.send(()).unwrap();
        let res_a = a_install.await.unwrap();
        assert!(
            matches!(res_a, Err(BusError::LeaseLost { .. })),
            "{res_a:?}"
        );

        assert_eq!(
            direct2.timers_epoch().await.unwrap().unwrap().holder,
            "gen-b"
        );
        assert_eq!(direct2.timers_last_sequence().await.unwrap(), purged_seq);
        assert_eq!(
            direct2.timers_get("st.u.b").await.unwrap().unwrap().value,
            br#"{"b":2}"#
        );
        let next_b = store_b
            .put(&b, "st.u.b2", br#"{"b":3}"#)
            .await
            .expect("B's next write must succeed");
        assert_eq!(next_b, purged_seq + 1);
        assert!(store_b.release().await.unwrap());
    }

    // Part B: a tagged probe tip at seq 1; holding A's incarnation-anchor install while B
    // recreates HGL_TIMERS to equal sequence must refuse A at commit without fencing B.
    {
        let Some((hub, direct)) = setup_timers_hub(layout, Duration::from_secs(1)).await else {
            return;
        };
        let old_id = direct.timers_identity().await.unwrap();
        let js = hub.raw().await;
        let mut h = async_nats::HeaderMap::new();
        h.insert(
            async_nats::header::NATS_MESSAGE_ID,
            async_nats::HeaderValue::from(format!("hgl.probe.{old_id}.interrupted")),
        );
        js.publish_with_headers(
            format!("$KV.{KV_TIMERS}.{TIMER_PROBE_KEY}"),
            h,
            b"fence probe".as_slice().into(),
        )
        .await
        .unwrap()
        .await
        .unwrap();
        assert_eq!(direct.timers_last_sequence().await.unwrap(), 1);

        let proxy = SlowAck::start(&hub.url).await;
        let a = hub.connect_at(&proxy.url, HubRole::Admin).await;
        let b = hub.as_role(HubRole::Admin).await;

        let lease_a = a
            .lock_acquire(TIMER_GENERATOR_LEASE, "gen-a")
            .await
            .unwrap();
        let (intercepted, release) =
            proxy.hold_next_outbound_prefix(format!("$KV.{KV_TIMERS}.inc.{old_id}."));
        let a_install = tokio::spawn(async move { TimerStore::from_lease(&a, lease_a).await });
        tokio::time::timeout(Duration::from_secs(10), intercepted)
            .await
            .expect("A sent inc anchor HPUB")
            .unwrap();

        js.delete_stream(format!("KV_{KV_TIMERS}")).await.unwrap();
        js.create_stream(bucket_config()).await.unwrap();
        let mut store_b = None;
        within(
            15,
            "B acquires in recreated stream",
            async || match TimerStore::try_acquire(&b, "gen-b").await {
                Ok(s) => {
                    store_b = Some(s);
                    true
                }
                Err(BusError::Held { .. }) => false,
                Err(e) => panic!("{e}"),
            },
        )
        .await;
        let mut store_b = store_b.unwrap();
        assert_eq!(store_b.token(), Some(2));

        release.send(()).unwrap();
        let res_a = a_install.await.unwrap();
        assert!(
            matches!(res_a, Err(BusError::LeaseLost { .. })),
            "{res_a:?}"
        );

        assert_eq!(
            direct.timers_epoch().await.unwrap().unwrap().holder,
            "gen-b"
        );
        assert_eq!(direct.timers_last_sequence().await.unwrap(), 2);
        let next_b = store_b
            .put(&b, "st.u.after-probe", br#"{"ok":true}"#)
            .await
            .expect("B's next write must succeed");
        assert_eq!(next_b, 3);
        assert!(store_b.release().await.unwrap());
    }
}

/// r5 round 2 Finding 2 (P1): pausing the final `STREAM.INFO.KV_HGL_TIMERS` after A's
/// post-epoch lease confirmation past `locks_max_age` while B takes `timer.generator`
/// (without installing B's epoch) must refuse to return a writer.
async fn expired_confirmation_during_final_stream_info_cannot_return_writer(layout: Layout) {
    let Some((hub, direct)) = setup_timers_hub(layout, Duration::from_secs(1)).await else {
        return;
    };
    // Seed inc + epoch and pre-warm A's `timers_fence_check` on this server_id so
    // `from_lease` makes a deterministic number of STREAM.INFO.KV_HGL_TIMERS calls:
    //   skip 0: loop `stream_state`
    //   skip 1: `find_incarnation_anchor` (`info_with_subjects`)
    //   skip 2: post-epoch `stream_identity`
    //   skip 3: FINAL `stream_state` right after post-epoch `confirm_lease_on_bus`!
    let seed = TimerStore::try_acquire(&direct, "seed").await.unwrap();
    assert!(seed.release().await.unwrap());

    let proxy = SlowAck::start(&hub.url).await;
    let a = hub.connect_at(&proxy.url, HubRole::Admin).await;
    let b = hub.as_role(HubRole::Admin).await;
    a.timers_fence_check().await.unwrap();

    let lease_a = a
        .lock_acquire(TIMER_GENERATOR_LEASE, "gen-a")
        .await
        .unwrap();
    let (intercepted, release) =
        proxy.hold_nth_outbound(format!("$JS.API.STREAM.INFO.KV_{KV_TIMERS}"), 3);
    let a_install = tokio::spawn(async move { TimerStore::from_lease(&a, lease_a).await });
    tokio::time::timeout(Duration::from_secs(10), intercepted)
        .await
        .expect("A sent final STREAM.INFO.KV_HGL_TIMERS")
        .unwrap();

    // While A's final STREAM.INFO is paused: wait for A's 1 s lease to expire and have B
    // acquire timer.generator WITHOUT installing B's epoch.
    let mut lease_b = None;
    within(
        15,
        "B acquires timer.generator during final STREAM.INFO pause",
        async || match b.lock_acquire(TIMER_GENERATOR_LEASE, "gen-b").await {
            Ok(l) => {
                lease_b = Some(l);
                true
            }
            Err(BusError::Held { .. }) => false,
            Err(e) => panic!("{e}"),
        },
    )
    .await;
    let lease_b = lease_b.unwrap();

    // Release A's final STREAM.INFO: A's confirmation deadline has expired -> LeaseLost!
    release.send(()).unwrap();
    let res_a = a_install.await.unwrap();
    assert!(
        matches!(res_a, Err(BusError::LeaseLost { .. })),
        "expired confirmation during final STREAM.INFO must fail with LeaseLost: {res_a:?}"
    );
    assert_eq!(
        direct
            .lock_get(TIMER_GENERATOR_LEASE)
            .await
            .unwrap()
            .unwrap()
            .holder,
        "gen-b"
    );

    // B installs its epoch and writes normally.
    let mut store_b = TimerStore::from_lease(&b, lease_b).await.unwrap();
    store_b.put(&b, "def.u.b", br#"{"by":"b"}"#).await.unwrap();
    assert!(store_b.release().await.unwrap());
}

/// r5 round 2 Finding 3 (P2): a sequence race (10071) on the message-id capability probe
/// must NOT be accepted as proof of 10070 (`WrongLastMessageId`); persistent races fail
/// closed without caching success, while a clean retry succeeds.
async fn fence_check_requires_10070_on_msg_id_probe_and_fails_closed_on_races(layout: Layout) {
    let Some((hub, direct)) = setup_timers_hub(layout, Duration::from_secs(30)).await else {
        return;
    };
    let mut seed = TimerStore::try_acquire(&direct, "seed").await.unwrap();
    let proxy = SlowAck::start(&hub.url).await;
    let bus = hub.connect_at(&proxy.url, HubRole::Admin).await;

    // Hold Probe 3's HPUB (skip 0 = Probe 1 on `epoch.p`; Probe 2 targets `inc.<id>.<nonce>`;
    // skip 1 = Probe 3 attempt 1 on `epoch.p`).
    // Advance the stream on ALL 4 retry attempts of Probe 3 so every attempt gets 10071.
    let mut hold = Some(proxy.hold_nth_outbound(format!("$KV.{KV_TIMERS}.{TIMER_PROBE_KEY}"), 1));
    let check_task = tokio::spawn(async move {
        let r = bus.timers_fence_check().await;
        (bus, r)
    });
    for attempt in 0..4 {
        let (intercepted, release) = hold.take().unwrap();
        tokio::time::timeout(Duration::from_secs(10), intercepted)
            .await
            .unwrap_or_else(|_| panic!("Probe 3 attempt {attempt} intercepted"))
            .unwrap();
        // Advance stream tip while Probe 3 is held so Probe 3 gets 10071 instead of 10070.
        seed.put(
            &direct,
            &format!("st.race.{attempt}"),
            format!("{{\"a\":{attempt}}}").as_bytes(),
        )
        .await
        .unwrap();
        if attempt < 3 {
            hold = Some(proxy.hold_next_outbound(format!("$KV.{KV_TIMERS}.{TIMER_PROBE_KEY}")));
        }
        release.send(()).unwrap();
    }
    let (bus, res) = check_task.await.unwrap();
    assert!(
        matches!(res, Err(BusError::FenceUnsupported(_))),
        "four 10071 races on msg-id probe must fail closed: {res:?}"
    );

    // Failure was NOT cached: once contention stops, a subsequent check succeeds cleanly.
    bus.timers_fence_check().await.unwrap();
    assert!(seed.release().await.unwrap());
}

/// r5 round 2 Finding 4 (P2): delaying the initial `STREAM.INFO.KV_HGL_TIMERS` on a cold
/// `Bus` preserves `BusError::Unreachable` (exit 10), and succeeds once the hub answers.
async fn cold_bucket_open_timeout_preserves_unreachable(layout: Layout) {
    let Some((hub, direct)) = setup_timers_hub(layout, Duration::from_secs(30)).await else {
        return;
    };
    let seed = TimerStore::try_acquire(&direct, "seed").await.unwrap();
    assert!(seed.release().await.unwrap());

    let proxy = SlowAck::start(&hub.url).await;
    let cold = hub.connect_at(&proxy.url, HubRole::Admin).await;
    proxy.delay_next_subject(
        format!("$JS.API.STREAM.INFO.KV_{KV_TIMERS}"),
        Duration::from_secs(12),
    );
    let err = cold.timers_get(TIMER_EPOCH_KEY).await.unwrap_err();
    assert!(
        matches!(err, BusError::Unreachable { .. }),
        "cold STREAM.INFO timeout must be Unreachable: {err:?}"
    );

    // Once the hub answers, the same cold Bus opens the bucket and reads the epoch.
    let entry = cold.timers_get(TIMER_EPOCH_KEY).await.unwrap().unwrap();
    assert!(!entry.value.is_empty());
}

/// r5 round 3 Finding 1 (P1): a delayed bootstrap anchor from A (`inc.<id1>.<nonce_A>`)
/// landing at seq 1 of a recreated stream (`id2`) cannot validate B's stale in-flight
/// definition (which asserts B's distinct `inc.<id1>.<nonce_B>`) after C reaches seq 3;
/// verify B's definition is absent and C's next write succeeds.
async fn delayed_bootstrap_anchor_cannot_validate_stale_definition_across_recreation(
    layout: Layout,
) {
    let Some((hub, direct)) = setup_timers_hub(layout, Duration::from_secs(1)).await else {
        return;
    };
    let old_id = direct.timers_identity().await.unwrap();
    assert_eq!(direct.timers_last_sequence().await.unwrap(), 0);

    let proxy_a = SlowAck::start(&hub.url).await;
    let a = hub.connect_at(&proxy_a.url, HubRole::Admin).await;
    let proxy_b = SlowAck::start(&hub.url).await;
    let b = hub.connect_at(&proxy_b.url, HubRole::Admin).await;
    let c = hub.as_role(HubRole::Admin).await;

    // A acquires on empty stream `id1` and starts bootstrapping; hold A's anchor HPUB.
    let lease_a = a
        .lock_acquire(TIMER_GENERATOR_LEASE, "gen-a")
        .await
        .unwrap();
    let (a_inc_seen, a_inc_release) =
        proxy_a.hold_next_outbound_prefix(format!("$KV.{KV_TIMERS}.inc.{old_id}."));
    let a_task = tokio::spawn(async move { TimerStore::from_lease(&a, lease_a).await });
    tokio::time::timeout(Duration::from_secs(10), a_inc_seen)
        .await
        .expect("A sent bootstrap anchor HPUB")
        .unwrap();

    // After A's 1 s lease expires, B bootstraps `id1` with its own anchor nonce (seq 1),
    // installs epoch (seq 2), and writes st (seq 3).
    let mut store_b = None;
    within(
        15,
        "B acquires on id1",
        async || match TimerStore::try_acquire(&b, "gen-b").await {
            Ok(s) => {
                store_b = Some(s);
                true
            }
            Err(BusError::Held { .. }) => false,
            Err(e) => panic!("{e}"),
        },
    )
    .await;
    let mut store_b = store_b.unwrap();
    assert_eq!(
        store_b.put(&b, "st.u.t1", br#"{"by":"b"}"#).await.unwrap(),
        3
    );

    // Hold B's in-flight `def.u.stale` HPUB (asserting token 3 and B's anchor at rev 1).
    let (b_def_seen, b_def_release) =
        proxy_b.hold_next_outbound(format!("$KV.{KV_TIMERS}.def.u.stale"));
    let b_task = tokio::spawn(async move {
        let r = store_b.put(&b, "def.u.stale", br#"{"by":"b-stale"}"#).await;
        (store_b, r)
    });
    tokio::time::timeout(Duration::from_secs(10), b_def_seen)
        .await
        .expect("B sent def.u.stale HPUB")
        .unwrap();

    // Recreate KV_HGL_TIMERS as `id2` (empty, seq 0), then release A's delayed anchor HPUB
    // so A's anchor lands at seq 1 of `id2`.
    let js = hub.raw().await;
    js.delete_stream(format!("KV_{KV_TIMERS}")).await.unwrap();
    js.create_stream(bucket_config()).await.unwrap();
    a_inc_release.send(()).unwrap();
    within(
        10,
        "A's delayed anchor landed at seq 1 of id2",
        async || direct.timers_last_sequence().await.unwrap_or(0) >= 1,
    )
    .await;
    assert_eq!(direct.timers_last_sequence().await.unwrap(), 1);
    let res_a = a_task.await.unwrap();
    assert!(
        matches!(res_a, Err(BusError::LeaseLost { .. })),
        "A's bootstrap must fail with LeaseLost: {res_a:?}"
    );

    // After B's 1 s lease expires, C acquires on `id2`: installs C's anchor at seq 2 and
    // C's epoch at seq 3 (matching B's expected stream sequence 3!).
    let mut store_c = None;
    within(
        15,
        "C acquires on id2",
        async || match TimerStore::try_acquire(&c, "gen-c").await {
            Ok(s) => {
                store_c = Some(s);
                true
            }
            Err(BusError::Held { .. }) => false,
            Err(e) => panic!("{e}"),
        },
    )
    .await;
    let mut store_c = store_c.unwrap();
    assert_eq!(store_c.token(), Some(3), "id2 reached seq 3 matching B");

    // Release B's delayed `def.u.stale` HPUB: B's anchor nonce is absent in `id2` so
    // JetStream rejects it with 10071.
    b_def_release.send(()).unwrap();
    let (store_b, res_b) = b_task.await.unwrap();
    assert!(
        matches!(
            res_b,
            Err(BusError::Fenced { .. } | BusError::LeaseLost { .. })
        ),
        "B's delayed def must be rejected: {res_b:?}"
    );
    assert!(store_b.is_stopped());

    // Check BOTH stored value AND C's next write: B's stale def is absent and C is unfenced.
    assert_eq!(direct.timers_get("def.u.stale").await.unwrap(), None);
    assert_eq!(direct.timers_last_sequence().await.unwrap(), 3);
    let seq_c = store_c
        .put(&c, "def.u.c", br#"{"by":"c"}"#)
        .await
        .expect("C's next write must succeed without being fenced");
    assert_eq!(seq_c, 4);
    assert_eq!(
        direct.timers_get("def.u.c").await.unwrap().unwrap().value,
        br#"{"by":"c"}"#
    );
    assert!(store_c.release().await.unwrap());
}

/// r5 round 3 Findings 2 & 3 (P2):
/// - Probe 1 rejects on a healthy empty stream without committing anything (`last_seq == 0`).
/// - Cancelling an empty-bucket check before its ack returns leaves acquisition working.
/// - Even if an interrupted tagged probe message is left at seq 1, a fresh generator recovers.
/// - No cleanup write is emitted even when a probe is unexpectedly accepted.
async fn empty_bucket_probe_rejects_cleanly_with_no_cleanup_and_interrupted_probe_recovers(
    layout: Layout,
) {
    // Part A: interrupted empty-bucket check with lost ack commits nothing and never blocks
    // a fresh generator.
    {
        let Some((hub, direct)) = setup_timers_hub(layout, Duration::from_secs(30)).await else {
            return;
        };
        let proxy = SlowAck::start(&hub.url).await;
        let bus = hub.connect_at(&proxy.url, HubRole::Admin).await;
        proxy.delay_next_subject(
            format!("$KV.{KV_TIMERS}.{TIMER_PROBE_KEY}"),
            Duration::from_secs(60),
        );
        let (seen, release) =
            proxy.hold_next_outbound(format!("$KV.{KV_TIMERS}.{TIMER_PROBE_KEY}"));
        let task = tokio::spawn(async move { bus.timers_fence_check().await });
        tokio::time::timeout(Duration::from_secs(10), seen)
            .await
            .expect("empty-bucket Probe 1 sent")
            .unwrap();
        release.send(()).unwrap();
        // Give the hub time to process Probe 1, then cancel before the delayed ack arrives.
        tokio::time::sleep(Duration::from_millis(200)).await;
        task.abort();
        let _ = task.await;

        assert_eq!(
            direct.timers_last_sequence().await.unwrap(),
            0,
            "Probe 1 on healthy empty stream must reject without committing"
        );
        assert_eq!(direct.timers_get(TIMER_PROBE_KEY).await.unwrap(), None);

        let mut gen_a = TimerStore::try_acquire(&direct, "gen-a")
            .await
            .expect("fresh generator must acquire after interrupted empty-bucket probe");
        gen_a
            .put(&direct, "st.u.ok", br#"{"ok":true}"#)
            .await
            .unwrap();
        assert!(gen_a.release().await.unwrap());
    }

    // Part B: even if an interrupted tagged probe message WERE committed at seq 1, a fresh
    // generator recovers cleanly (anchors inc at 2, installs epoch at 3, writes at 4).
    {
        let Some((hub, direct)) = setup_timers_hub(layout, Duration::from_secs(30)).await else {
            return;
        };
        let id = direct.timers_identity().await.unwrap();
        let js = hub.raw().await;
        let mut h = async_nats::HeaderMap::new();
        h.insert(
            async_nats::header::NATS_MESSAGE_ID,
            async_nats::HeaderValue::from(format!("hgl.probe.{id}.lost-ack")),
        );
        js.publish_with_headers(
            format!("$KV.{KV_TIMERS}.{TIMER_PROBE_KEY}"),
            h,
            b"fence probe".as_slice().into(),
        )
        .await
        .unwrap()
        .await
        .unwrap();
        assert_eq!(direct.timers_last_sequence().await.unwrap(), 1);

        let mut gen_b = TimerStore::try_acquire(&direct, "gen-b")
            .await
            .expect("fresh generator must recover after tagged probe at seq 1");
        assert_eq!(gen_b.token(), Some(3));
        assert_eq!(
            gen_b
                .put(&direct, "st.u.recovered", br#"{"ok":true}"#)
                .await
                .unwrap(),
            4
        );
        assert!(gen_b.release().await.unwrap());
    }
}

/// r5 round 3 Findings 3 & 4 (P2) & review 5608 (P1): Probe 2 targets ONLY the
/// incarnation-private anchor `inc.<bucket_id>.<nonce>` at its nonzero revision against a
/// fresh random absent selector (`inc.probe.<nonce>`). A healthy connection passes without
/// advancing the stream; a proxy stripping `Nats-Expected-Last-Subject-Sequence-Subject`
/// causes Probe 2 to be accepted on `inc.<bucket_id>.<nonce>` and fail closed WITHOUT
/// emitting any cleanup write or touching `epoch`; a bucket lacking an incarnation anchor
/// fails closed before publishing Probe 2.
async fn incarnation_capability_probe_distinguishes_subject_selector_from_destination(
    layout: Layout,
) {
    let Some((hub, direct)) = setup_timers_hub(layout, Duration::from_secs(30)).await else {
        return;
    };
    let seed = TimerStore::try_acquire(&direct, "seed").await.unwrap();
    let seq_before = direct.timers_last_sequence().await.unwrap();
    let epoch_before = direct.timers_get(TIMER_EPOCH_KEY).await.unwrap().unwrap();
    assert_eq!(seq_before, 2);

    // Control 1 (healthy server honoring the subject selector, `cur_own == 0`): passes
    // cleanly without advancing the stream.
    let proxy_ok = SlowAck::start(&hub.url).await;
    let bus_ok = hub.connect_at(&proxy_ok.url, HubRole::Admin).await;
    bus_ok.timers_fence_check().await.unwrap();
    assert_eq!(direct.timers_last_sequence().await.unwrap(), seq_before);

    // Control 2 (strip `Nats-Expected-Last-Subject-Sequence-Subject` across HGL_TIMERS):
    // the server falls back to checking `inc.<id>.<nonce>`'s own revision (1 == 1), accepts
    // Probe 2, and `timers_fence_check()` fails closed WITHOUT emitting any cleanup purge
    // or touching `epoch`.
    let proxy_bad = SlowAck::start(&hub.url).await;
    proxy_bad.strip_outbound_header(
        format!("$KV.{KV_TIMERS}."),
        "Nats-Expected-Last-Subject-Sequence-Subject".into(),
    );
    let bus_bad = hub.connect_at(&proxy_bad.url, HubRole::Admin).await;
    let err = bus_bad.timers_fence_check().await.unwrap_err();
    assert!(
        matches!(err, BusError::FenceUnsupported(_)),
        "ignoring subject selector must fail closed: {err:?}"
    );
    // Exactly +1 from the accepted Probe 2 — NO +2 cleanup write!
    assert_eq!(
        direct.timers_last_sequence().await.unwrap(),
        seq_before + 1,
        "unexpectedly accepted probe must emit zero cleanup writes"
    );
    assert_eq!(
        direct.timers_get(TIMER_EPOCH_KEY).await.unwrap().unwrap(),
        epoch_before,
        "unexpectedly accepted Probe 2 must not touch epoch"
    );

    // Control 3 (`cur_own > 0`: pre-existing `epoch.p` at rev 4): Probe 2 still targets the
    // incarnation-private anchor, healthy server passes without advancing, and stripping the
    // selector STILL fails closed without touching `epoch`.
    let js = hub.raw().await;
    let id = direct.timers_identity().await.unwrap();
    let mut h = async_nats::HeaderMap::new();
    h.insert(
        async_nats::header::NATS_MESSAGE_ID,
        async_nats::HeaderValue::from(format!("hgl.probe.{id}.preexisting")),
    );
    js.publish_with_headers(
        format!("$KV.{KV_TIMERS}.{TIMER_PROBE_KEY}"),
        h,
        b"fence probe".as_slice().into(),
    )
    .await
    .unwrap()
    .await
    .unwrap();
    let seq_with_probe = direct.timers_last_sequence().await.unwrap();
    assert_eq!(seq_with_probe, seq_before + 2);

    let proxy_ok2 = SlowAck::start(&hub.url).await;
    let bus_ok2 = hub.connect_at(&proxy_ok2.url, HubRole::Admin).await;
    bus_ok2.timers_fence_check().await.unwrap();
    assert_eq!(direct.timers_last_sequence().await.unwrap(), seq_with_probe);

    let proxy_bad2 = SlowAck::start(&hub.url).await;
    proxy_bad2.strip_outbound_header(
        format!("$KV.{KV_TIMERS}."),
        "Nats-Expected-Last-Subject-Sequence-Subject".into(),
    );
    let bus_bad2 = hub.connect_at(&proxy_bad2.url, HubRole::Admin).await;
    let err2 = bus_bad2.timers_fence_check().await.unwrap_err();
    assert!(
        matches!(err2, BusError::FenceUnsupported(_)),
        "ignoring subject selector with cur_own > 0 must fail closed: {err2:?}"
    );
    assert_eq!(
        direct.timers_last_sequence().await.unwrap(),
        seq_with_probe + 1,
        "unexpectedly accepted probe with cur_own > 0 must emit zero cleanup writes"
    );
    assert_eq!(
        direct.timers_get(TIMER_EPOCH_KEY).await.unwrap().unwrap(),
        epoch_before,
        "unexpectedly accepted Probe 2 with cur_own > 0 must not touch epoch"
    );
    assert!(seed.release().await.unwrap());

    // Control 4: bucket without an incarnation anchor (only `epoch` / user keys, no
    // `inc.<cur_id>.*`) fails closed BEFORE publishing Probe 2 (zero writes).
    js.delete_stream(format!("KV_{KV_TIMERS}")).await.unwrap();
    js.create_stream(bucket_config()).await.unwrap();
    let kv = js.get_key_value(KV_TIMERS).await.unwrap();
    kv.put(TIMER_EPOCH_KEY, br#"{"holder":"manual"}"#.as_slice().into())
        .await
        .unwrap();
    let proxy_no_anchor = SlowAck::start(&hub.url).await;
    let bus_no_anchor = hub.connect_at(&proxy_no_anchor.url, HubRole::Admin).await;
    let err3 = bus_no_anchor.timers_fence_check().await.unwrap_err();
    assert!(
        matches!(err3, BusError::FenceUnsupported(_)),
        "anchorless bucket must fail closed before Probe 2: {err3:?}"
    );
    assert_eq!(direct.timers_last_sequence().await.unwrap(), 1);
}

/// r5 reviews 5580, 5594 & 5608 (P1/P2 `fence.rs`): delayed capability probes (Probe 2 when
/// `cur_own == 0` and `cur_own > 0`, both direct and during `from_lease`, under BOTH healthy
/// and selector-ignoring connections, plus Probe 1 and Probe 3) are side-effect-free across
/// ALL replacement stream states:
/// - active successor at matching revision & nonzero tip (with selector honored AND with
///   selector stripped — checking successor's exact stored `epoch` bytes and next write),
/// - empty purged replacement retaining the matching nonzero tip (`messages == 0`,
///   `last_sequence == cur_tip`), and
/// - fresh empty replacement at tip 0.
async fn delayed_capability_probes_cannot_advance_replacement_stream_or_fence_successor(
    layout: Layout,
) {
    // Part A: delayed Probe 2 (`cur_own == 0`, direct `timers_fence_check`) hits an active
    // replacement bucket at matching tip (2) under BOTH:
    //   A1: healthy connection (selector honored), and
    //   A2: broken connection with `Nats-Expected-Last-Subject-Sequence-Subject` stripped
    //       (r5 review 5608 combined condition!).
    // In BOTH cases, successor B's stored `epoch` bytes and revision are unchanged, the
    // stream does not advance, and B's next fenced write succeeds.
    for strip_selector in [false, true] {
        let Some((hub, direct)) = setup_timers_hub(layout, Duration::from_secs(30)).await else {
            return;
        };
        let seed = TimerStore::try_acquire(&direct, "seed").await.unwrap();
        let old_id = direct.timers_identity().await.unwrap();
        assert_eq!(direct.timers_last_sequence().await.unwrap(), 2);
        assert!(seed.release().await.unwrap());

        let proxy = SlowAck::start(&hub.url).await;
        if strip_selector {
            proxy.strip_outbound_header(
                format!("$KV.{KV_TIMERS}."),
                "Nats-Expected-Last-Subject-Sequence-Subject".into(),
            );
        }
        let a = hub.connect_at(&proxy.url, HubRole::Admin).await;
        let b = hub.as_role(HubRole::Admin).await;

        // Hold Probe 2's HPUB (targets incarnation-private `inc.<old_id>.<nonce>`).
        let (probe2_seen, probe2_release) =
            proxy.hold_next_outbound_prefix(format!("$KV.{KV_TIMERS}.inc.{old_id}."));
        let a_check = tokio::spawn(async move { a.timers_fence_check().await });
        tokio::time::timeout(Duration::from_secs(10), probe2_seen)
            .await
            .expect("A sent Probe 2 HPUB")
            .unwrap();

        // Recreate HGL_TIMERS and let successor B reach the exact same tip (2) and rev (1/2).
        let js = hub.raw().await;
        js.delete_stream(format!("KV_{KV_TIMERS}")).await.unwrap();
        js.create_stream(bucket_config()).await.unwrap();
        let mut store_b = TimerStore::try_acquire(&b, "gen-b").await.unwrap();
        assert_eq!(store_b.token(), Some(2));
        let epoch_b_before = direct.timers_get(TIMER_EPOCH_KEY).await.unwrap().unwrap();

        // Release A's delayed Probe 2 HPUB against the replacement stream.
        probe2_release.send(()).unwrap();
        let res_a = a_check.await.unwrap();
        assert!(
            matches!(res_a, Err(BusError::FenceUnsupported(_))),
            "stream replacement mid-check must fail closed without retrying on replacement (strip={strip_selector}): {res_a:?}"
        );

        // Replacement stream was never advanced, successor B's exact `epoch` bytes and
        // revision are untouched, and B's next fenced write succeeds.
        assert_eq!(direct.timers_get(TIMER_PROBE_KEY).await.unwrap(), None);
        assert_eq!(direct.timers_last_sequence().await.unwrap(), 2);
        assert_eq!(
            direct.timers_get(TIMER_EPOCH_KEY).await.unwrap().unwrap(),
            epoch_b_before,
            "successor B's stored epoch bytes must be untouched (strip={strip_selector})"
        );
        assert_eq!(
            direct.timers_epoch().await.unwrap().unwrap().holder,
            "gen-b"
        );
        let next_b = store_b
            .put(&b, "st.u.after-probe2", br#"{"ok":true}"#)
            .await
            .unwrap_or_else(|e| {
                panic!("successor B's next write must succeed (strip={strip_selector}): {e:?}")
            });
        assert_eq!(next_b, 3);
        assert!(store_b.release().await.unwrap());
    }

    // Part B: delayed Probe 2 inside `TimerStore::from_lease` (`cur_own == 0`, with selector
    // honored AND stripped) hits an active replacement bucket at equal tip (2). A fails with
    // LeaseLost, B's stored `epoch` bytes are untouched, and B's next write succeeds.
    for strip_selector in [false, true] {
        let Some((hub, direct)) = setup_timers_hub(layout, Duration::from_secs(1)).await else {
            return;
        };
        let old_id = direct.timers_identity().await.unwrap();
        let proxy = SlowAck::start(&hub.url).await;
        if strip_selector {
            proxy.strip_outbound_header(
                format!("$KV.{KV_TIMERS}.inc.{old_id}."),
                "Nats-Expected-Last-Subject-Sequence-Subject".into(),
            );
        }
        let a = hub.connect_at(&proxy.url, HubRole::Admin).await;
        let b = hub.as_role(HubRole::Admin).await;

        let lease_a = a
            .lock_acquire(TIMER_GENERATOR_LEASE, "gen-a")
            .await
            .unwrap();
        // Hold Probe 2's HPUB on `inc.<old_id>.` (skip 0 = bootstrap anchor, skip 1 = Probe 2).
        let (probe2_seen, probe2_release) =
            proxy.hold_nth_outbound_prefix(format!("$KV.{KV_TIMERS}.inc.{old_id}."), 1);
        let a_install = tokio::spawn(async move { TimerStore::from_lease(&a, lease_a).await });
        tokio::time::timeout(Duration::from_secs(10), probe2_seen)
            .await
            .expect("A sent Probe 2 during from_lease")
            .unwrap();

        // Recreate HGL_TIMERS, wait for A's 1 s lease to expire, and let B acquire at tip 2.
        let js = hub.raw().await;
        js.delete_stream(format!("KV_{KV_TIMERS}")).await.unwrap();
        js.create_stream(bucket_config()).await.unwrap();
        let mut store_b = None;
        within(
            15,
            "B acquires on replacement bucket",
            async || match TimerStore::try_acquire(&b, "gen-b").await {
                Ok(s) => {
                    store_b = Some(s);
                    true
                }
                Err(BusError::Held { .. }) => false,
                Err(e) => panic!("{e}"),
            },
        )
        .await;
        let mut store_b = store_b.unwrap();
        assert_eq!(store_b.token(), Some(2));
        let epoch_b_before = direct.timers_get(TIMER_EPOCH_KEY).await.unwrap().unwrap();

        probe2_release.send(()).unwrap();
        let res_a = a_install.await.unwrap();
        assert!(
            matches!(res_a, Err(BusError::LeaseLost { .. })),
            "from_lease after stream replacement must fail with LeaseLost (strip={strip_selector}): {res_a:?}"
        );

        assert_eq!(direct.timers_get(TIMER_PROBE_KEY).await.unwrap(), None);
        assert_eq!(direct.timers_last_sequence().await.unwrap(), 2);
        assert_eq!(
            direct.timers_get(TIMER_EPOCH_KEY).await.unwrap().unwrap(),
            epoch_b_before,
            "successor B's stored epoch bytes must be untouched (strip={strip_selector})"
        );
        let next_b = store_b
            .put(&b, "st.u.after-from-lease-probe2", br#"{"ok":true}"#)
            .await
            .unwrap_or_else(|e| {
                panic!("successor B's next write must succeed (strip={strip_selector}): {e:?}")
            });
        assert_eq!(next_b, 3);
        assert!(store_b.release().await.unwrap());
    }

    // Part C (r5 review 5594): empty purged replacement retaining the exact same nonzero
    // tip (`messages == 0`, `last_sequence == 2`). Delayed Probe 2 (both healthy AND
    // stripped selector) and delayed Probe 3 must be completely side-effect-free: zero
    // stored messages, unchanged `last_sequence`, and no persistent `epoch` or `epoch.p`.
    {
        let Some((hub, direct)) = setup_timers_hub(layout, Duration::from_secs(30)).await else {
            return;
        };
        let js = hub.raw().await;

        for strip_selector in [false, true] {
            js.delete_stream(format!("KV_{KV_TIMERS}")).await.unwrap();
            js.create_stream(bucket_config()).await.unwrap();
            let seed = TimerStore::try_acquire(&direct, "seed").await.unwrap();
            let old_id = direct.timers_identity().await.unwrap();
            assert_eq!(direct.timers_last_sequence().await.unwrap(), 2);
            assert!(seed.release().await.unwrap());

            let proxy = SlowAck::start(&hub.url).await;
            if strip_selector {
                proxy.strip_outbound_header(
                    format!("$KV.{KV_TIMERS}."),
                    "Nats-Expected-Last-Subject-Sequence-Subject".into(),
                );
            }
            let a = hub.connect_at(&proxy.url, HubRole::Admin).await;
            let (probe2_seen, probe2_release) =
                proxy.hold_next_outbound_prefix(format!("$KV.{KV_TIMERS}.inc.{old_id}."));
            let a_check = tokio::spawn(async move { a.timers_fence_check().await });
            tokio::time::timeout(Duration::from_secs(10), probe2_seen)
                .await
                .expect("A sent Probe 2 HPUB")
                .unwrap();

            js.delete_stream(format!("KV_{KV_TIMERS}")).await.unwrap();
            let mut replacement = js.create_stream(bucket_config()).await.unwrap();
            let kv = js.get_key_value(KV_TIMERS).await.unwrap();
            kv.put("k1", b"v1".as_slice().into()).await.unwrap();
            kv.put("k2", b"v2".as_slice().into()).await.unwrap();
            replacement.purge().await.unwrap();
            let before = replacement.info().await.unwrap();
            assert_eq!(before.state.messages, 0);
            assert_eq!(before.state.last_sequence, 2);

            probe2_release.send(()).unwrap();
            let res_a = a_check.await.unwrap();
            assert!(
                matches!(res_a, Err(BusError::FenceUnsupported(_))),
                "empty purged replacement must fail closed (strip={strip_selector}): {res_a:?}"
            );
            let after = replacement.info().await.unwrap();
            assert_eq!(
                after.state.messages, 0,
                "delayed Probe 2 must leave zero messages in empty purged replacement (strip={strip_selector})"
            );
            assert_eq!(
                after.state.last_sequence, 2,
                "delayed Probe 2 must not advance empty purged replacement sequence (strip={strip_selector})"
            );
            assert_eq!(direct.timers_get(TIMER_PROBE_KEY).await.unwrap(), None);
            assert_eq!(direct.timers_get(TIMER_EPOCH_KEY).await.unwrap(), None);
            assert!(direct.timers_keys("").await.unwrap().is_empty());
        }

        // C2: delayed Probe 3 against an empty purged replacement at matching tip 2.
        js.delete_stream(format!("KV_{KV_TIMERS}")).await.unwrap();
        js.create_stream(bucket_config()).await.unwrap();
        let seed2 = TimerStore::try_acquire(&direct, "seed2").await.unwrap();
        assert_eq!(direct.timers_last_sequence().await.unwrap(), 2);
        assert!(seed2.release().await.unwrap());

        let proxy3 = SlowAck::start(&hub.url).await;
        let a3 = hub.connect_at(&proxy3.url, HubRole::Admin).await;
        // Skip 0 = Probe 1 on `epoch.p`; skip 1 = Probe 3 on `epoch.p`.
        let (probe3_seen, probe3_release) =
            proxy3.hold_nth_outbound(format!("$KV.{KV_TIMERS}.{TIMER_PROBE_KEY}"), 1);
        let a3_check = tokio::spawn(async move { a3.timers_fence_check().await });
        tokio::time::timeout(Duration::from_secs(10), probe3_seen)
            .await
            .expect("A3 sent Probe 3 HPUB")
            .unwrap();

        js.delete_stream(format!("KV_{KV_TIMERS}")).await.unwrap();
        let mut replacement3 = js.create_stream(bucket_config()).await.unwrap();
        let kv3 = js.get_key_value(KV_TIMERS).await.unwrap();
        kv3.put("k1", b"v1".as_slice().into()).await.unwrap();
        kv3.put("k2", b"v2".as_slice().into()).await.unwrap();
        replacement3.purge().await.unwrap();
        let before3 = replacement3.info().await.unwrap();
        assert_eq!(before3.state.messages, 0);
        assert_eq!(before3.state.last_sequence, 2);

        probe3_release.send(()).unwrap();
        let res_a3 = a3_check.await.unwrap();
        assert!(
            matches!(res_a3, Err(BusError::FenceUnsupported(_))),
            "stream replacement mid-Probe-3 must fail closed: {res_a3:?}"
        );
        let after3 = replacement3.info().await.unwrap();
        assert_eq!(
            after3.state.messages, 0,
            "delayed Probe 3 must leave zero messages in empty purged replacement"
        );
        assert_eq!(
            after3.state.last_sequence, 2,
            "delayed Probe 3 must not advance empty purged replacement sequence"
        );
        assert_eq!(direct.timers_get(TIMER_PROBE_KEY).await.unwrap(), None);
        assert!(direct.timers_keys("").await.unwrap().is_empty());
    }

    // Part D: delayed Probe 1 (against an empty replacement bucket at seq 0) AND delayed
    // Probe 2 when `cur_own > 0` (with selector stripped against an active successor at
    // matching tip 3) leave the replacement bucket untouched and the successor unfenced.
    {
        let Some((hub, direct)) = setup_timers_hub(layout, Duration::from_secs(30)).await else {
            return;
        };
        let seed = TimerStore::try_acquire(&direct, "seed").await.unwrap();
        assert_eq!(direct.timers_last_sequence().await.unwrap(), 2);
        assert!(seed.release().await.unwrap());

        // D1: delayed Probe 1 against an empty replacement bucket (tip == 0).
        let proxy1 = SlowAck::start(&hub.url).await;
        let a1 = hub.connect_at(&proxy1.url, HubRole::Admin).await;
        let b = hub.as_role(HubRole::Admin).await;

        let (probe1_seen, probe1_release) =
            proxy1.hold_next_outbound(format!("$KV.{KV_TIMERS}.{TIMER_PROBE_KEY}"));
        let a1_check = tokio::spawn(async move { a1.timers_fence_check().await });
        tokio::time::timeout(Duration::from_secs(10), probe1_seen)
            .await
            .expect("A1 sent Probe 1 HPUB")
            .unwrap();

        let js = hub.raw().await;
        js.delete_stream(format!("KV_{KV_TIMERS}")).await.unwrap();
        js.create_stream(bucket_config()).await.unwrap();

        probe1_release.send(()).unwrap();
        let res_a1 = a1_check.await.unwrap();
        assert!(
            matches!(res_a1, Err(BusError::FenceUnsupported(_))),
            "empty replacement bucket fails closed after Probe 1: {res_a1:?}"
        );
        assert_eq!(direct.timers_get(TIMER_PROBE_KEY).await.unwrap(), None);
        assert_eq!(direct.timers_last_sequence().await.unwrap(), 0);

        // D2: `cur_own > 0` (pre-existing `epoch.p` at seq 1, inc at 2, epoch at 3) WITH
        // stripped selector; hold Probe 2 (targets `inc.<id_d2>.`) while recreating
        // HGL_TIMERS and bringing successor B to matching tip 3.
        let id_d2 = direct.timers_identity().await.unwrap();
        let mut h = async_nats::HeaderMap::new();
        h.insert(
            async_nats::header::NATS_MESSAGE_ID,
            async_nats::HeaderValue::from(format!("hgl.probe.{id_d2}.preexisting")),
        );
        js.publish_with_headers(
            format!("$KV.{KV_TIMERS}.{TIMER_PROBE_KEY}"),
            h,
            b"fence probe".as_slice().into(),
        )
        .await
        .unwrap()
        .await
        .unwrap();
        let seed2 = TimerStore::try_acquire(&direct, "seed2").await.unwrap();
        assert_eq!(direct.timers_last_sequence().await.unwrap(), 3);
        assert!(seed2.release().await.unwrap());

        let proxy2 = SlowAck::start(&hub.url).await;
        proxy2.strip_outbound_header(
            format!("$KV.{KV_TIMERS}."),
            "Nats-Expected-Last-Subject-Sequence-Subject".into(),
        );
        let a2 = hub.connect_at(&proxy2.url, HubRole::Admin).await;
        let (probe2_seen, probe2_release) =
            proxy2.hold_next_outbound_prefix(format!("$KV.{KV_TIMERS}.inc.{id_d2}."));
        let a2_check = tokio::spawn(async move { a2.timers_fence_check().await });
        tokio::time::timeout(Duration::from_secs(10), probe2_seen)
            .await
            .expect("A2 sent Probe 2 HPUB with cur_own > 0")
            .unwrap();

        js.delete_stream(format!("KV_{KV_TIMERS}")).await.unwrap();
        js.create_stream(bucket_config()).await.unwrap();
        let mut store_b = TimerStore::try_acquire(&b, "gen-b").await.unwrap();
        assert_eq!(
            store_b.put(&b, "def.u.b", br#"{"ok":1}"#).await.unwrap(),
            3,
            "replacement bucket reached matching tip 3"
        );
        let epoch_b_before = direct.timers_get(TIMER_EPOCH_KEY).await.unwrap().unwrap();

        probe2_release.send(()).unwrap();
        let res_a2 = a2_check.await.unwrap();
        assert!(
            matches!(res_a2, Err(BusError::FenceUnsupported(_))),
            "stream replacement with cur_own > 0 and stripped selector must fail closed: {res_a2:?}"
        );
        assert_eq!(direct.timers_get(TIMER_PROBE_KEY).await.unwrap(), None);
        assert_eq!(direct.timers_last_sequence().await.unwrap(), 3);
        assert_eq!(
            direct.timers_get(TIMER_EPOCH_KEY).await.unwrap().unwrap(),
            epoch_b_before
        );
        let next_b = store_b
            .put(&b, "st.u.after-cur-own-probe2", br#"{"ok":2}"#)
            .await
            .expect("successor B's next write must succeed after delayed cur_own > 0 Probe 2");
        assert_eq!(next_b, 4);
        assert!(store_b.release().await.unwrap());
    }
}

/// r5 reviews 5780 (P1 `fence.rs:1049`) & 5806 (P2 `timers.rs:488`, `fence.rs:1066`):
/// replacing `HGL_TIMERS` in the entry window between the caller's identity check
/// (`install_stream_epoch` / `TimerStore::fenced_write`) and `stream_fence_check_checked`'s
/// baseline read must NOT allow the fence check to adopt the replacement bucket as its
/// baseline AND must NOT depend on a follow-up `STREAM.INFO` to classify `LeaseLost`.
/// Covers both reachable-successor and timed-out follow-up `STREAM.INFO` cases on both
/// paths while stripping `Nats-Expected-Last-Subject-Sequence-Subject`: both return
/// `LeaseLost` immediately, stop/clear the old writer token, leave the successor's anchor
/// revision, epoch bytes, and stream tip untouched, and let the successor write at seq 3.
async fn entry_boundary_replacement_before_fence_check_preserves_successor(layout: Layout) {
    // Helper to read the single incarnation anchor `(key, revision)` for `bucket_id`.
    async fn anchor_rev(hub: &Hub, bucket_id: i128) -> (String, u64) {
        let js = hub.raw().await;
        let stream = js.get_stream(format!("KV_{KV_TIMERS}")).await.unwrap();
        let subjects: Vec<String> = stream
            .info_with_subjects(format!("$KV.{KV_TIMERS}.inc.{bucket_id}.*"))
            .await
            .unwrap()
            .map(|r| r.unwrap().0)
            .collect()
            .await;
        assert_eq!(
            subjects.len(),
            1,
            "expected 1 anchor for {bucket_id}: {subjects:?}"
        );
        let key = subjects[0]
            .strip_prefix(&format!("$KV.{KV_TIMERS}."))
            .unwrap()
            .to_string();
        let kv = js.get_key_value(KV_TIMERS).await.unwrap();
        let entry = kv.entry(&key).await.unwrap().unwrap();
        (key, entry.revision)
    }

    // Path 1: `install_stream_epoch` (`TimerStore::from_lease`) entry boundary, with both
    // reachable follow-up (`false`) and timed-out follow-up `STREAM.INFO` (`true`).
    for timeout_followup in [false, true] {
        let Some((hub, direct)) = setup_timers_hub(layout, Duration::from_secs(1)).await else {
            return;
        };
        let proxy = SlowAck::start(&hub.url).await;
        // Strip the selector on ALL `inc.` publishes (including any replacement bucket's
        // anchor!) while allowing `epoch` installation to reach `stream_fence_check_checked`.
        proxy.strip_outbound_header(
            format!("$KV.{KV_TIMERS}.inc."),
            "Nats-Expected-Last-Subject-Sequence-Subject".into(),
        );
        let a = hub.connect_at(&proxy.url, HubRole::Admin).await;
        let b = hub.as_role(HubRole::Admin).await;

        let lease_a = a
            .lock_acquire(TIMER_GENERATOR_LEASE, "gen-a")
            .await
            .unwrap();
        // Pause right after `install_stream_epoch` verified `stream_identity == id1` and
        // right before `stream_fence_check_checked` reads `stream_state_with_messages`.
        let (entry_seen, entry_release) = proxy.hold_next_outbound(format!(
            "$JS.API.DIRECT.GET.KV_{KV_TIMERS}.$KV.{KV_TIMERS}.{TIMER_PROBE_KEY}"
        ));
        let a_install = tokio::spawn(async move { TimerStore::from_lease(&a, lease_a).await });
        tokio::time::timeout(Duration::from_secs(10), entry_seen)
            .await
            .expect("A entered stream_fence_check during from_lease")
            .unwrap();

        // Recreate HGL_TIMERS as `id2`, wait for A's 1 s lease to expire, and let B acquire.
        let js = hub.raw().await;
        js.delete_stream(format!("KV_{KV_TIMERS}")).await.unwrap();
        js.create_stream(bucket_config()).await.unwrap();
        let mut store_b = None;
        within(
            15,
            "B acquires on replacement bucket during from_lease entry window",
            async || match TimerStore::try_acquire(&b, "gen-b").await {
                Ok(s) => {
                    store_b = Some(s);
                    true
                }
                Err(BusError::Held { .. }) => false,
                Err(e) => panic!("{e}"),
            },
        )
        .await;
        let mut store_b = store_b.unwrap();
        let id2 = store_b.timers_identity();
        assert_eq!(store_b.token(), Some(2));
        let (anchor_key_b, anchor_rev_before) = anchor_rev(&hub, id2).await;
        assert_eq!(anchor_rev_before, 1);
        let epoch_b_before = direct.timers_get(TIMER_EPOCH_KEY).await.unwrap().unwrap();

        if timeout_followup {
            // Allow skip 0 (`stream_state_with_messages` observing `id2`), then delay any
            // follow-up `STREAM.INFO.KV_HGL_TIMERS` past the 10 s request timeout.
            proxy.delay_nth_subject(
                format!("$JS.API.STREAM.INFO.KV_{KV_TIMERS}"),
                1,
                Duration::from_secs(12),
            );
        }

        // Release A: `stream_fence_check_checked` returns `BucketReplaced` directly and
        // `from_lease` returns `LeaseLost` immediately without a follow-up `STREAM.INFO`.
        entry_release.send(()).unwrap();
        let res_a = tokio::time::timeout(Duration::from_secs(5), a_install)
            .await
            .expect("from_lease must classify LeaseLost immediately without waiting on follow-up STREAM.INFO")
            .unwrap();
        assert!(
            matches!(res_a, Err(BusError::LeaseLost { .. })),
            "from_lease entry-boundary replacement must return LeaseLost (timeout_followup={timeout_followup}): {res_a:?}"
        );
        if timeout_followup {
            assert_eq!(
                proxy.delayed(),
                0,
                "no follow-up STREAM.INFO.KV_HGL_TIMERS should be sent after observed replacement"
            );
        }

        let (anchor_key_after, anchor_rev_after) = anchor_rev(&hub, id2).await;
        assert_eq!(anchor_key_after, anchor_key_b);
        assert_eq!(
            anchor_rev_after, anchor_rev_before,
            "successor B's anchor revision must not be rewritten"
        );
        assert_eq!(direct.timers_last_sequence().await.unwrap(), 2);
        assert_eq!(direct.timers_get(TIMER_PROBE_KEY).await.unwrap(), None);
        assert_eq!(
            direct.timers_get(TIMER_EPOCH_KEY).await.unwrap().unwrap(),
            epoch_b_before
        );
        let next_b = store_b
            .put(&b, "st.u.after-entry-from-lease", br#"{"ok":true}"#)
            .await
            .expect("successor B's next write must succeed");
        assert_eq!(next_b, 3);
        assert!(store_b.release().await.unwrap());
    }

    // Path 2: `TimerStore::fenced_write` entry boundary on an uncached `Bus`, with both
    // reachable follow-up (`false`) and timed-out follow-up `STREAM.INFO` (`true`).
    for timeout_followup in [false, true] {
        let Some((hub, direct)) = setup_timers_hub(layout, Duration::from_secs(1)).await else {
            return;
        };
        let a_init = hub.as_role(HubRole::Admin).await;
        let b = hub.as_role(HubRole::Admin).await;
        let mut store_a = TimerStore::try_acquire(&a_init, "gen-a").await.unwrap();

        let proxy = SlowAck::start(&hub.url).await;
        // Strip the selector on ALL HGL_TIMERS publishes on the uncached Bus.
        proxy.strip_outbound_header(
            format!("$KV.{KV_TIMERS}."),
            "Nats-Expected-Last-Subject-Sequence-Subject".into(),
        );
        let a_uncached = hub.connect_at(&proxy.url, HubRole::Admin).await;

        // Pause right after `fenced_write` verified `bus.timers_identity() == self.timers_identity`
        // and right before `timers_fence_check_for` reads `stream_state_with_messages`.
        let (entry_seen, entry_release) = proxy.hold_next_outbound(format!(
            "$JS.API.DIRECT.GET.KV_{KV_TIMERS}.$KV.{KV_TIMERS}.{TIMER_PROBE_KEY}"
        ));
        let a_write = tokio::spawn(async move {
            let res = store_a
                .put(&a_uncached, "st.u.stale-entry", br#"{"stale":true}"#)
                .await;
            (store_a, res)
        });
        tokio::time::timeout(Duration::from_secs(10), entry_seen)
            .await
            .expect("A entered timers_fence_check_for during fenced_write")
            .unwrap();

        // Recreate HGL_TIMERS as `id2`, wait for A's 1 s lease to expire, and let B acquire.
        let js = hub.raw().await;
        js.delete_stream(format!("KV_{KV_TIMERS}")).await.unwrap();
        js.create_stream(bucket_config()).await.unwrap();
        let mut store_b = None;
        within(
            15,
            "B acquires on replacement bucket during fenced_write entry window",
            async || match TimerStore::try_acquire(&b, "gen-b").await {
                Ok(s) => {
                    store_b = Some(s);
                    true
                }
                Err(BusError::Held { .. }) => false,
                Err(e) => panic!("{e}"),
            },
        )
        .await;
        let mut store_b = store_b.unwrap();
        let id2 = store_b.timers_identity();
        assert_eq!(store_b.token(), Some(2));
        let (anchor_key_b, anchor_rev_before) = anchor_rev(&hub, id2).await;
        assert_eq!(anchor_rev_before, 1);
        let epoch_b_before = direct.timers_get(TIMER_EPOCH_KEY).await.unwrap().unwrap();

        if timeout_followup {
            // Allow skip 0 (`stream_state_with_messages` observing `id2`), then delay any
            // follow-up `STREAM.INFO.KV_HGL_TIMERS` past the 10 s request timeout.
            proxy.delay_nth_subject(
                format!("$JS.API.STREAM.INFO.KV_{KV_TIMERS}"),
                1,
                Duration::from_secs(12),
            );
        }

        // Release A: `timers_fence_check_for` returns `BucketReplaced` directly;
        // `fenced_write` immediately stops `store_a`, clears its token, and returns `LeaseLost`.
        entry_release.send(()).unwrap();
        let (store_a, res_a) = tokio::time::timeout(Duration::from_secs(5), a_write)
            .await
            .expect("fenced_write must classify LeaseLost immediately without waiting on follow-up STREAM.INFO")
            .unwrap();
        assert!(
            matches!(res_a, Err(BusError::LeaseLost { .. })),
            "fenced_write entry-boundary replacement must return LeaseLost (timeout_followup={timeout_followup}): {res_a:?}"
        );
        assert!(store_a.is_stopped());
        assert_eq!(store_a.token(), None);
        if timeout_followup {
            assert_eq!(
                proxy.delayed(),
                0,
                "no follow-up STREAM.INFO.KV_HGL_TIMERS should be sent after observed replacement"
            );
        }

        let (anchor_key_after, anchor_rev_after) = anchor_rev(&hub, id2).await;
        assert_eq!(anchor_key_after, anchor_key_b);
        assert_eq!(
            anchor_rev_after, anchor_rev_before,
            "successor B's anchor revision must not be rewritten"
        );
        assert_eq!(direct.timers_last_sequence().await.unwrap(), 2);
        assert_eq!(direct.timers_get(TIMER_PROBE_KEY).await.unwrap(), None);
        assert_eq!(direct.timers_get("st.u.stale-entry").await.unwrap(), None);
        assert_eq!(
            direct.timers_get(TIMER_EPOCH_KEY).await.unwrap().unwrap(),
            epoch_b_before
        );
        let next_b = store_b
            .put(&b, "st.u.after-entry-fenced-write", br#"{"ok":true}"#)
            .await
            .expect("successor B's next write must succeed");
        assert_eq!(next_b, 3);
        assert!(store_b.release().await.unwrap());
    }
}

/// r5 reviews 5818 (P2 `fence.rs:779`, `:231`) & 5826 (P2 `fence.rs:241`, `:1054`):
/// replacing `HGL_TIMERS` immediately before a filtered anchor lookup (`info_with_subjects`)
/// must compare `InfoWithSubjects.info.created` against the pinned identity BEFORE polling
/// the subject iterator and propagate `BucketReplaced` directly as `LeaseLost` across:
/// - Path 1: Probe 2 inside `install_stream_epoch` (`from_lease`) — empty first page,
///   non-empty first page (seeded stale old-ID anchor triggering offset-1 if polled), and
///   initial filtered reply timeout (`Unreachable`).
/// - Path 2: Probe 2 inside uncached `TimerStore::fenced_write` — empty first page,
///   non-empty first page with delayed offset-1 reply, and initial filtered reply timeout.
/// - Path 3: pre-publish anchor lookup in `install_stream_epoch` (after `epoch` read,
///   before publish) — empty and non-empty first page with delayed next `STREAM.INFO`.
///
/// In all cases, the successor retains its anchor revision, exact epoch bytes/revision,
/// and stream tip, and its next fenced write succeeds.
async fn filtered_anchor_lookup_replacement_and_timeout_handling(layout: Layout) {
    #[derive(Clone, Copy)]
    enum Mode {
        EmptyPageDelayFollowup,
        NonEmptyPageDelayOffset1,
        TimeoutInitialFilter,
    }

    async fn anchor_rev(hub: &Hub, bucket_id: i128) -> (String, u64) {
        let js = hub.raw().await;
        let stream = js.get_stream(format!("KV_{KV_TIMERS}")).await.unwrap();
        let subjects: Vec<String> = stream
            .info_with_subjects(format!("$KV.{KV_TIMERS}.inc.{bucket_id}.*"))
            .await
            .unwrap()
            .map(|r| r.unwrap().0)
            .collect()
            .await;
        assert_eq!(
            subjects.len(),
            1,
            "expected 1 anchor for {bucket_id}: {subjects:?}"
        );
        let key = subjects[0]
            .strip_prefix(&format!("$KV.{KV_TIMERS}."))
            .unwrap()
            .to_string();
        let kv = js.get_key_value(KV_TIMERS).await.unwrap();
        let entry = kv.entry(&key).await.unwrap().unwrap();
        (key, entry.revision)
    }

    async fn seed_old_anchor_in_replacement(hub: &Hub, old_id: i128) {
        let js = hub.raw().await;
        let mut h = async_nats::HeaderMap::new();
        h.insert(
            async_nats::header::NATS_MESSAGE_ID,
            async_nats::HeaderValue::from(format!("hgl.inc.{old_id}.delayed-bootstrap")),
        );
        js.publish_with_headers(
            format!("$KV.{KV_TIMERS}.inc.{old_id}.stale"),
            h,
            old_id.to_string().into_bytes().into(),
        )
        .await
        .unwrap()
        .await
        .unwrap();
    }

    // Path 1: Probe 2 inside `install_stream_epoch` (`TimerStore::from_lease`).
    for mode in [
        Mode::EmptyPageDelayFollowup,
        Mode::NonEmptyPageDelayOffset1,
        Mode::TimeoutInitialFilter,
    ] {
        let Some((hub, direct)) = setup_timers_hub(layout, Duration::from_secs(1)).await else {
            return;
        };
        let old_id = direct.timers_identity().await.unwrap();
        let proxy = SlowAck::start(&hub.url).await;
        let a = hub.connect_at(&proxy.url, HubRole::Admin).await;
        let b = hub.as_role(HubRole::Admin).await;

        let lease_a = a
            .lock_acquire(TIMER_GENERATOR_LEASE, "gen-a")
            .await
            .unwrap();
        // Skip 0 = `last_revision(epoch.p)` at `stream_fence_check_checked` entry;
        // skip 1 = `last_revision(epoch.p)` inside Probe 2 right before `info_with_subjects`!
        let (before_filter_seen, before_filter_release) = proxy.hold_nth_outbound(
            format!("$JS.API.DIRECT.GET.KV_{KV_TIMERS}.$KV.{KV_TIMERS}.{TIMER_PROBE_KEY}"),
            1,
        );
        let mut a_install = tokio::spawn(async move { TimerStore::from_lease(&a, lease_a).await });
        tokio::time::timeout(Duration::from_secs(10), before_filter_seen)
            .await
            .expect("A reached Probe 2 right before filtered anchor lookup")
            .unwrap();

        let js = hub.raw().await;
        js.delete_stream(format!("KV_{KV_TIMERS}")).await.unwrap();
        js.create_stream(bucket_config()).await.unwrap();
        if matches!(mode, Mode::NonEmptyPageDelayOffset1) {
            seed_old_anchor_in_replacement(&hub, old_id).await;
        }
        let mut store_b = None;
        within(
            15,
            "B acquires on replacement bucket before filtered anchor lookup",
            async || match TimerStore::try_acquire(&b, "gen-b").await {
                Ok(s) => {
                    store_b = Some(s);
                    true
                }
                Err(BusError::Held { .. }) => false,
                Err(e) => panic!("{e}"),
            },
        )
        .await;
        let mut store_b = store_b.unwrap();
        let id2 = store_b.timers_identity();
        let expected_tip = if matches!(mode, Mode::NonEmptyPageDelayOffset1) {
            3
        } else {
            2
        };
        assert_eq!(store_b.token(), Some(expected_tip));
        let (anchor_key_b, anchor_rev_before) = anchor_rev(&hub, id2).await;
        assert_eq!(anchor_rev_before, expected_tip - 1);
        let epoch_b_before = direct.timers_get(TIMER_EPOCH_KEY).await.unwrap().unwrap();

        match mode {
            Mode::TimeoutInitialFilter => {
                proxy.delay_nth_subject(
                    format!("$JS.API.STREAM.INFO.KV_{KV_TIMERS}"),
                    0,
                    Duration::from_secs(12),
                );
            }
            Mode::EmptyPageDelayFollowup | Mode::NonEmptyPageDelayOffset1 => {
                // Allow skip 0 = page 1 of filtered `info_with_subjects`, and delay skip 1
                // (any offset-1 page or follow-up `STREAM.INFO`) past the 10 s timeout.
                proxy.delay_nth_subject(
                    format!("$JS.API.STREAM.INFO.KV_{KV_TIMERS}"),
                    1,
                    Duration::from_secs(12),
                );
            }
        }

        before_filter_release.send(()).unwrap();
        if matches!(mode, Mode::TimeoutInitialFilter) {
            let res_a = loop {
                tokio::select! {
                    r = &mut a_install => break r.unwrap(),
                    _ = tokio::time::sleep(Duration::from_millis(300)) => {
                        store_b.refresh().await.unwrap();
                    }
                }
            };
            assert!(
                matches!(res_a, Err(BusError::Unreachable { .. })),
                "timed-out filtered lookup must preserve Unreachable: {res_a:?}"
            );
        } else {
            let res_a = tokio::time::timeout(Duration::from_secs(5), a_install)
                .await
                .expect("from_lease must return LeaseLost immediately from page 1 reply")
                .unwrap();
            assert!(
                matches!(res_a, Err(BusError::LeaseLost { .. })),
                "observed replacement in filtered reply must return LeaseLost: {res_a:?}"
            );
            assert_eq!(
                proxy.delayed(),
                0,
                "no offset-1 or follow-up STREAM.INFO should be issued after page 1 observed replacement"
            );
        }

        let (anchor_key_after, anchor_rev_after) = anchor_rev(&hub, id2).await;
        assert_eq!(anchor_key_after, anchor_key_b);
        assert_eq!(anchor_rev_after, anchor_rev_before);
        assert_eq!(direct.timers_last_sequence().await.unwrap(), expected_tip);
        assert_eq!(direct.timers_get(TIMER_PROBE_KEY).await.unwrap(), None);
        assert_eq!(
            direct.timers_get(TIMER_EPOCH_KEY).await.unwrap().unwrap(),
            epoch_b_before
        );
        let next_b = store_b
            .put(&b, "st.u.after-filtered-from-lease", br#"{"ok":true}"#)
            .await
            .expect("successor B's next write must succeed");
        assert_eq!(next_b, expected_tip + 1);
        assert!(store_b.release().await.unwrap());
    }

    // Path 2: Probe 2 inside uncached `TimerStore::fenced_write`.
    for mode in [
        Mode::EmptyPageDelayFollowup,
        Mode::NonEmptyPageDelayOffset1,
        Mode::TimeoutInitialFilter,
    ] {
        let Some((hub, direct)) = setup_timers_hub(layout, Duration::from_secs(1)).await else {
            return;
        };
        let old_id = direct.timers_identity().await.unwrap();
        let a_init = hub.as_role(HubRole::Admin).await;
        let b = hub.as_role(HubRole::Admin).await;
        let mut store_a = TimerStore::try_acquire(&a_init, "gen-a").await.unwrap();

        let proxy = SlowAck::start(&hub.url).await;
        let a_uncached = hub.connect_at(&proxy.url, HubRole::Admin).await;

        let (before_filter_seen, before_filter_release) = proxy.hold_nth_outbound(
            format!("$JS.API.DIRECT.GET.KV_{KV_TIMERS}.$KV.{KV_TIMERS}.{TIMER_PROBE_KEY}"),
            1,
        );
        let mut a_write = tokio::spawn(async move {
            let res = store_a
                .put(&a_uncached, "st.u.stale-filtered", br#"{"stale":true}"#)
                .await;
            (store_a, res)
        });
        tokio::time::timeout(Duration::from_secs(10), before_filter_seen)
            .await
            .expect("A reached Probe 2 right before filtered anchor lookup in fenced_write")
            .unwrap();

        let js = hub.raw().await;
        js.delete_stream(format!("KV_{KV_TIMERS}")).await.unwrap();
        js.create_stream(bucket_config()).await.unwrap();
        if matches!(mode, Mode::NonEmptyPageDelayOffset1) {
            seed_old_anchor_in_replacement(&hub, old_id).await;
        }
        let mut store_b = None;
        within(
            15,
            "B acquires on replacement bucket before filtered anchor lookup",
            async || match TimerStore::try_acquire(&b, "gen-b").await {
                Ok(s) => {
                    store_b = Some(s);
                    true
                }
                Err(BusError::Held { .. }) => false,
                Err(e) => panic!("{e}"),
            },
        )
        .await;
        let mut store_b = store_b.unwrap();
        let id2 = store_b.timers_identity();
        let expected_tip = if matches!(mode, Mode::NonEmptyPageDelayOffset1) {
            3
        } else {
            2
        };
        assert_eq!(store_b.token(), Some(expected_tip));
        let (anchor_key_b, anchor_rev_before) = anchor_rev(&hub, id2).await;
        assert_eq!(anchor_rev_before, expected_tip - 1);
        let epoch_b_before = direct.timers_get(TIMER_EPOCH_KEY).await.unwrap().unwrap();

        match mode {
            Mode::TimeoutInitialFilter => {
                proxy.delay_nth_subject(
                    format!("$JS.API.STREAM.INFO.KV_{KV_TIMERS}"),
                    0,
                    Duration::from_secs(12),
                );
            }
            Mode::EmptyPageDelayFollowup | Mode::NonEmptyPageDelayOffset1 => {
                proxy.delay_nth_subject(
                    format!("$JS.API.STREAM.INFO.KV_{KV_TIMERS}"),
                    1,
                    Duration::from_secs(12),
                );
            }
        }

        before_filter_release.send(()).unwrap();
        if matches!(mode, Mode::TimeoutInitialFilter) {
            let (_store_a, res_a) = loop {
                tokio::select! {
                    r = &mut a_write => break r.unwrap(),
                    _ = tokio::time::sleep(Duration::from_millis(300)) => {
                        store_b.refresh().await.unwrap();
                    }
                }
            };
            assert!(
                matches!(res_a, Err(BusError::Unreachable { .. })),
                "timed-out filtered lookup in fenced_write must preserve Unreachable: {res_a:?}"
            );
        } else {
            let (store_a, res_a) = tokio::time::timeout(Duration::from_secs(5), a_write)
                .await
                .expect("fenced_write must return LeaseLost immediately from page 1 reply")
                .unwrap();
            assert!(
                matches!(res_a, Err(BusError::LeaseLost { .. })),
                "observed replacement in filtered reply must return LeaseLost: {res_a:?}"
            );
            assert!(store_a.is_stopped());
            assert_eq!(store_a.token(), None);
            assert_eq!(
                proxy.delayed(),
                0,
                "no offset-1 or follow-up STREAM.INFO should be issued after page 1 observed replacement"
            );
        }

        let (anchor_key_after, anchor_rev_after) = anchor_rev(&hub, id2).await;
        assert_eq!(anchor_key_after, anchor_key_b);
        assert_eq!(anchor_rev_after, anchor_rev_before);
        assert_eq!(direct.timers_last_sequence().await.unwrap(), expected_tip);
        assert_eq!(direct.timers_get(TIMER_PROBE_KEY).await.unwrap(), None);
        assert_eq!(
            direct.timers_get("st.u.stale-filtered").await.unwrap(),
            None
        );
        assert_eq!(
            direct.timers_get(TIMER_EPOCH_KEY).await.unwrap().unwrap(),
            epoch_b_before
        );
        let next_b = store_b
            .put(&b, "st.u.after-filtered-fenced-write", br#"{"ok":true}"#)
            .await
            .expect("successor B's next write must succeed");
        assert_eq!(next_b, expected_tip + 1);
        assert!(store_b.release().await.unwrap());
    }

    // Path 3 (r5 review 5826 P2 `fence.rs:1054`): pre-publish anchor lookup in
    // `install_stream_epoch` (after `epoch` read, before publish) on a nonempty bucket.
    // Tests both empty and non-empty first page with any subsequent `STREAM.INFO` delayed
    // past 10 s: `from_lease` must return `LeaseLost` directly without looping.
    for seed_stale_old_anchor in [false, true] {
        let Some((hub, direct)) = setup_timers_hub(layout, Duration::from_secs(1)).await else {
            return;
        };
        let seed = TimerStore::try_acquire(&direct, "seed").await.unwrap();
        let old_id = direct.timers_identity().await.unwrap();
        assert_eq!(direct.timers_last_sequence().await.unwrap(), 2);
        assert!(seed.release().await.unwrap());

        let proxy = SlowAck::start(&hub.url).await;
        let a = hub.connect_at(&proxy.url, HubRole::Admin).await;
        let b = hub.as_role(HubRole::Admin).await;
        // Open `a`'s cached `kv::Store` handle first so `from_lease` makes deterministic
        // `STREAM.INFO.KV_HGL_TIMERS` requests:
        //   skip 0: `install_stream_epoch` `stream_state` (reads old_id, seq 2), then reads `epoch`
        //   skip 1: pre-publish `find_incarnation_anchor` filtered `info_with_subjects`!
        assert_eq!(a.timers_identity().await.unwrap(), old_id);

        let lease_a = a
            .lock_acquire(TIMER_GENERATOR_LEASE, "gen-a")
            .await
            .unwrap();
        let (pre_pub_seen, pre_pub_release) =
            proxy.hold_nth_outbound(format!("$JS.API.STREAM.INFO.KV_{KV_TIMERS}"), 1);
        let a_install = tokio::spawn(async move { TimerStore::from_lease(&a, lease_a).await });
        tokio::time::timeout(Duration::from_secs(10), pre_pub_seen)
            .await
            .expect("A sent pre-publish filtered STREAM.INFO in install_stream_epoch")
            .unwrap();

        let js = hub.raw().await;
        js.delete_stream(format!("KV_{KV_TIMERS}")).await.unwrap();
        js.create_stream(bucket_config()).await.unwrap();
        if seed_stale_old_anchor {
            seed_old_anchor_in_replacement(&hub, old_id).await;
        }
        let mut store_b = None;
        within(
            15,
            "B acquires on replacement bucket during pre-publish anchor lookup",
            async || match TimerStore::try_acquire(&b, "gen-b").await {
                Ok(s) => {
                    store_b = Some(s);
                    true
                }
                Err(BusError::Held { .. }) => false,
                Err(e) => panic!("{e}"),
            },
        )
        .await;
        let mut store_b = store_b.unwrap();
        let id2 = store_b.timers_identity();
        let expected_tip = if seed_stale_old_anchor { 3 } else { 2 };
        assert_eq!(store_b.token(), Some(expected_tip));
        let (anchor_key_b, anchor_rev_before) = anchor_rev(&hub, id2).await;
        assert_eq!(anchor_rev_before, expected_tip - 1);
        let epoch_b_before = direct.timers_get(TIMER_EPOCH_KEY).await.unwrap().unwrap();

        // The paused filtered `STREAM.INFO` already passed `armed`; delay the VERY NEXT
        // `STREAM.INFO.KV_HGL_TIMERS` (offset-1 or retry loop) past the 10 s timeout.
        proxy.delay_next_subject(
            format!("$JS.API.STREAM.INFO.KV_{KV_TIMERS}"),
            Duration::from_secs(12),
        );

        pre_pub_release.send(()).unwrap();
        let res_a = tokio::time::timeout(Duration::from_secs(5), a_install)
            .await
            .expect("pre-publish BucketReplaced must return LeaseLost directly without looping")
            .unwrap();
        assert!(
            matches!(res_a, Err(BusError::LeaseLost { .. })),
            "pre-publish anchor lookup replacement must return LeaseLost (stale_old={seed_stale_old_anchor}): {res_a:?}"
        );
        assert_eq!(
            proxy.delayed(),
            0,
            "no follow-up or offset-1 STREAM.INFO should be issued after pre-publish replacement"
        );

        let (anchor_key_after, anchor_rev_after) = anchor_rev(&hub, id2).await;
        assert_eq!(anchor_key_after, anchor_key_b);
        assert_eq!(anchor_rev_after, anchor_rev_before);
        assert_eq!(direct.timers_last_sequence().await.unwrap(), expected_tip);
        assert_eq!(direct.timers_get(TIMER_PROBE_KEY).await.unwrap(), None);
        assert_eq!(
            direct.timers_get(TIMER_EPOCH_KEY).await.unwrap().unwrap(),
            epoch_b_before
        );
        let next_b = store_b
            .put(&b, "st.u.after-pre-publish-lookup", br#"{"ok":true}"#)
            .await
            .expect("successor B's next write must succeed");
        assert_eq!(next_b, expected_tip + 1);
        assert!(store_b.release().await.unwrap());
    }

    // Path 4 moved to `between_page_replacement_during_filtered_anchor_lookup_returns_lease_lost`.
}

/// r5 review 5839 (P2 `fence.rs:249`): bucket replacement BETWEEN filtered `STREAM.INFO`
/// pages (page 0 from `id1` reports `total: 2`, triggering an offset-1 page 1 request
/// answered by replacement bucket `id2`). Both pre-publish `from_lease` and uncached
/// `TimerStore::fenced_write` must check `page.created` on the actual offset-1 reply and
/// return `LeaseLost` immediately with zero follow-up `STREAM.INFO` requests, clearing the
/// old writer token and leaving B able to write.
async fn between_page_replacement_during_filtered_anchor_lookup_returns_lease_lost(layout: Layout) {
    async fn anchor_rev(hub: &Hub, bucket_id: i128) -> (String, u64) {
        let js = hub.raw().await;
        let stream = js.get_stream(format!("KV_{KV_TIMERS}")).await.unwrap();
        let subjects: Vec<String> = stream
            .info_with_subjects(format!("$KV.{KV_TIMERS}.inc.{bucket_id}.*"))
            .await
            .unwrap()
            .map(|r| r.unwrap().0)
            .collect()
            .await;
        assert_eq!(
            subjects.len(),
            1,
            "expected 1 anchor for {bucket_id}: {subjects:?}"
        );
        let key = subjects[0]
            .strip_prefix(&format!("$KV.{KV_TIMERS}."))
            .unwrap()
            .to_string();
        let kv = js.get_key_value(KV_TIMERS).await.unwrap();
        let entry = kv.entry(&key).await.unwrap().unwrap();
        (key, entry.revision)
    }

    {
        // 4A: Pre-publish lookup in `install_stream_epoch` (`from_lease`).
        let Some((hub, direct)) = setup_timers_hub(layout, Duration::from_secs(1)).await else {
            return;
        };
        let seed = TimerStore::try_acquire(&direct, "seed").await.unwrap();
        let old_id = direct.timers_identity().await.unwrap();
        assert_eq!(direct.timers_last_sequence().await.unwrap(), 2);
        assert!(seed.release().await.unwrap());

        let proxy = SlowAck::start(&hub.url).await;
        let a = hub.connect_at(&proxy.url, HubRole::Admin).await;
        let b = hub.as_role(HubRole::Admin).await;
        assert_eq!(a.timers_identity().await.unwrap(), old_id);

        let lease_a = a
            .lock_acquire(TIMER_GENERATOR_LEASE, "gen-a")
            .await
            .unwrap();
        // skip 0: `install_stream_epoch` `stream_state`;
        // skip 1: pre-publish `find_incarnation_anchor` page 0 (rewrite total -> 2);
        // skip 2: pre-publish `find_incarnation_anchor` page 1 (`offset: 1`, held).
        proxy.rewrite_nth_reply_total(format!("$JS.API.STREAM.INFO.KV_{KV_TIMERS}"), 1, 2);
        let (page1_seen, page1_release) =
            proxy.hold_nth_outbound(format!("$JS.API.STREAM.INFO.KV_{KV_TIMERS}"), 2);
        let a_install = tokio::spawn(async move { TimerStore::from_lease(&a, lease_a).await });
        tokio::time::timeout(Duration::from_secs(10), page1_seen)
            .await
            .expect("A sent offset-1 filtered STREAM.INFO after page 0 from id1")
            .unwrap();

        let js = hub.raw().await;
        js.delete_stream(format!("KV_{KV_TIMERS}")).await.unwrap();
        js.create_stream(bucket_config()).await.unwrap();
        let mut store_b = None;
        within(
            15,
            "B acquires on replacement bucket between filtered pages",
            async || match TimerStore::try_acquire(&b, "gen-b").await {
                Ok(s) => {
                    store_b = Some(s);
                    true
                }
                Err(BusError::Held { .. }) => false,
                Err(e) => panic!("{e}"),
            },
        )
        .await;
        let mut store_b = store_b.unwrap();
        let id2 = store_b.timers_identity();
        assert_eq!(store_b.token(), Some(2));
        let (anchor_key_b, anchor_rev_before) = anchor_rev(&hub, id2).await;
        assert_eq!(anchor_rev_before, 1);
        let epoch_b_before = direct.timers_get(TIMER_EPOCH_KEY).await.unwrap().unwrap();

        // Delay any follow-up `STREAM.INFO` after the paused offset-1 request past 10 s.
        proxy.delay_next_subject(
            format!("$JS.API.STREAM.INFO.KV_{KV_TIMERS}"),
            Duration::from_secs(12),
        );

        page1_release.send(()).unwrap();
        let res_a = tokio::time::timeout(Duration::from_secs(5), a_install)
            .await
            .expect("between-page replacement in from_lease must return LeaseLost immediately")
            .unwrap();
        assert!(
            matches!(res_a, Err(BusError::LeaseLost { .. })),
            "between-page replacement in from_lease must return LeaseLost: {res_a:?}"
        );
        assert_eq!(
            proxy.delayed(),
            0,
            "no follow-up STREAM.INFO should be issued after offset-1 page observed replacement"
        );

        let (anchor_key_after, anchor_rev_after) = anchor_rev(&hub, id2).await;
        assert_eq!(anchor_key_after, anchor_key_b);
        assert_eq!(anchor_rev_after, anchor_rev_before);
        assert_eq!(direct.timers_last_sequence().await.unwrap(), 2);
        assert_eq!(direct.timers_get(TIMER_PROBE_KEY).await.unwrap(), None);
        assert_eq!(
            direct.timers_get(TIMER_EPOCH_KEY).await.unwrap().unwrap(),
            epoch_b_before
        );
        let next_b = store_b
            .put(&b, "st.u.after-between-pages-from-lease", br#"{"ok":true}"#)
            .await
            .expect("successor B's next write must succeed");
        assert_eq!(next_b, 3);
        assert!(store_b.release().await.unwrap());
    }

    {
        // 4B: Probe 2 inside uncached `TimerStore::fenced_write`, replacement between page 0
        // and offset-1 page 1.
        let Some((hub, direct)) = setup_timers_hub(layout, Duration::from_secs(1)).await else {
            return;
        };
        let a_init = hub.as_role(HubRole::Admin).await;
        let b = hub.as_role(HubRole::Admin).await;
        let mut store_a = TimerStore::try_acquire(&a_init, "gen-a").await.unwrap();

        let proxy = SlowAck::start(&hub.url).await;
        let a_uncached = hub.connect_at(&proxy.url, HubRole::Admin).await;

        let (before_filter_seen, before_filter_release) = proxy.hold_nth_outbound(
            format!("$JS.API.DIRECT.GET.KV_{KV_TIMERS}.$KV.{KV_TIMERS}.{TIMER_PROBE_KEY}"),
            1,
        );
        let a_write = tokio::spawn(async move {
            let res = store_a
                .put(
                    &a_uncached,
                    "st.u.stale-between-pages",
                    br#"{"stale":true}"#,
                )
                .await;
            (store_a, res)
        });
        tokio::time::timeout(Duration::from_secs(10), before_filter_seen)
            .await
            .expect("A reached Probe 2 right before filtered lookup in fenced_write")
            .unwrap();

        // Still on `id1`: rewrite page 0's `total` -> 2 and hold page 1 (`offset: 1`).
        proxy.rewrite_nth_reply_total(format!("$JS.API.STREAM.INFO.KV_{KV_TIMERS}"), 0, 2);
        let (page1_seen, page1_release) =
            proxy.hold_nth_outbound(format!("$JS.API.STREAM.INFO.KV_{KV_TIMERS}"), 1);
        before_filter_release.send(()).unwrap();
        tokio::time::timeout(Duration::from_secs(10), page1_seen)
            .await
            .expect("A sent offset-1 filtered STREAM.INFO after page 0 from id1")
            .unwrap();

        let js = hub.raw().await;
        js.delete_stream(format!("KV_{KV_TIMERS}")).await.unwrap();
        js.create_stream(bucket_config()).await.unwrap();
        let mut store_b = None;
        within(
            15,
            "B acquires on replacement bucket between filtered pages in fenced_write",
            async || match TimerStore::try_acquire(&b, "gen-b").await {
                Ok(s) => {
                    store_b = Some(s);
                    true
                }
                Err(BusError::Held { .. }) => false,
                Err(e) => panic!("{e}"),
            },
        )
        .await;
        let mut store_b = store_b.unwrap();
        let id2 = store_b.timers_identity();
        assert_eq!(store_b.token(), Some(2));
        let (anchor_key_b, anchor_rev_before) = anchor_rev(&hub, id2).await;
        assert_eq!(anchor_rev_before, 1);
        let epoch_b_before = direct.timers_get(TIMER_EPOCH_KEY).await.unwrap().unwrap();

        proxy.delay_next_subject(
            format!("$JS.API.STREAM.INFO.KV_{KV_TIMERS}"),
            Duration::from_secs(12),
        );

        page1_release.send(()).unwrap();
        let (store_a, res_a) = tokio::time::timeout(Duration::from_secs(5), a_write)
            .await
            .expect("between-page replacement in fenced_write must return LeaseLost immediately")
            .unwrap();
        assert!(
            matches!(res_a, Err(BusError::LeaseLost { .. })),
            "between-page replacement in fenced_write must return LeaseLost: {res_a:?}"
        );
        assert!(store_a.is_stopped());
        assert_eq!(store_a.token(), None);
        assert_eq!(
            proxy.delayed(),
            0,
            "no follow-up STREAM.INFO should be issued after offset-1 page observed replacement"
        );

        let (anchor_key_after, anchor_rev_after) = anchor_rev(&hub, id2).await;
        assert_eq!(anchor_key_after, anchor_key_b);
        assert_eq!(anchor_rev_after, anchor_rev_before);
        assert_eq!(direct.timers_last_sequence().await.unwrap(), 2);
        assert_eq!(direct.timers_get(TIMER_PROBE_KEY).await.unwrap(), None);
        assert_eq!(
            direct.timers_get("st.u.stale-between-pages").await.unwrap(),
            None
        );
        assert_eq!(
            direct.timers_get(TIMER_EPOCH_KEY).await.unwrap().unwrap(),
            epoch_b_before
        );
        let next_b = store_b
            .put(
                &b,
                "st.u.after-between-pages-fenced-write",
                br#"{"ok":true}"#,
            )
            .await
            .expect("successor B's next write must succeed");
        assert_eq!(next_b, 3);
        assert!(store_b.release().await.unwrap());
    }
}

/// hgl-ai#1018: hub provisioning makes `KV_HGL_TIMERS` (file-backed, history 5,
/// per-message TTL) idempotently across a same-store hub restart, and does NOT create
/// the retired `HGL_TIMER` memory stream or per-registrant consumers.
async fn timer_bucket_provisioning_is_idempotent_across_restart_and_omits_hgl_timer(
    layout: Layout,
) {
    let Some((mut hub, _)) = setup_timers_hub(layout, Duration::from_secs(30)).await else {
        return;
    };
    let js = hub.raw().await;
    assert!(
        js.get_stream("HGL_TIMER").await.is_err(),
        "retired HGL_TIMER stream must not exist"
    );
    let kv_before = js
        .get_stream(format!("KV_{KV_TIMERS}"))
        .await
        .unwrap()
        .cached_info()
        .clone();
    assert_eq!(
        kv_before.config.storage,
        jetstream::stream::StorageType::File
    );
    assert_eq!(kv_before.config.max_messages_per_subject, 5);
    assert!(kv_before.config.allow_message_ttl);
    assert_eq!(kv_before.config.subject_delete_marker_ttl, None);

    let kv = js.get_key_value(KV_TIMERS).await.unwrap();
    let rev = kv.put("st.watch", "{\"seq\":1}".into()).await.unwrap();

    // Repeat provisioning changes nothing.
    hub.as_role(HubRole::Admin)
        .await
        .provision_timer(&mut |_| {})
        .await
        .unwrap();
    let kv_again = js
        .get_stream(format!("KV_{KV_TIMERS}"))
        .await
        .unwrap()
        .cached_info()
        .clone();
    assert_eq!(kv_again.created, kv_before.created);
    assert_eq!(kv.entry("st.watch").await.unwrap().unwrap().revision, rev);

    // Same-store restart keeps KV_HGL_TIMERS and its keys.
    hub.restart_graceful();
    hub.as_role(HubRole::Admin)
        .await
        .provision_timer(&mut |_| {})
        .await
        .unwrap();
    let js = hub.raw().await;
    assert!(js.get_stream("HGL_TIMER").await.is_err());
    let kv = js.get_key_value(KV_TIMERS).await.unwrap();
    assert_eq!(
        kv.entry("st.watch").await.unwrap().unwrap().value,
        b"{\"seq\":1}".as_slice()
    );
}

/// hgl-ai#1018 & #786: end-to-end ticks-only scheduler on live NATS JetStream under
/// `Role::Scheduler`, verifying:
/// - `Role::Scheduler` acquires `timer.generator`, writes `HGL_TIMERS`, reads
///   `HGL_STATE/schedule.>`, publishes `EventKind::Tick` to `HGL_EVENTS`.
/// - `Controller` and `Console` can add/trigger/remove dynamic schedules; `Seat` is
///   denied writing `HGL_STATE/schedule.>` or `HGL_TIMERS` (on Users/Accounts layouts).
/// - `Role::Scheduler` is denied writing `HGL_STATE` or non-tick events (on Users/Accounts).
/// - A hub restart preserves schedule state and loses/doubles no ticks.
async fn live_scheduler_ticks_manual_trigger_and_role_boundaries(layout: Layout) {
    use hgl_ai_proto::timer::{
        DesiredSchedule, Schedule, ScheduleDef, ScheduleSource, ScheduleSpec, TimerName,
        TriggerRequest, secs_to_stamp,
    };
    use hgl_ai_proto::{EventKind, STREAM_EVENTS};

    let Some((mut hub, _admin)) = setup_timers_hub(layout, Duration::from_secs(30)).await else {
        return;
    };
    let sched_bus = hub.as_role(HubRole::Scheduler).await;
    let controller = hub.as_role(HubRole::Controller).await;
    let console = hub.as_role(HubRole::Console).await;
    let seat = hub.as_role(HubRole::Seat).await;
    let coord = hub.as_role(HubRole::Coord).await;

    let dynamic_def = ScheduleDef {
        name: TimerName::new("dyn-check").unwrap(),
        spec: ScheduleSpec {
            schedule: Schedule::Every {
                period: 60,
                offset: 0,
            },
            not_after: 120,
            grace: 60,
        },
        by: "controller".into(),
        at: secs_to_stamp(100),
    };

    // Role boundaries on NKey layouts: Seat cannot write schedules; Scheduler cannot write HGL_STATE.
    if !matches!(layout, Layout::Token) {
        let err = seat.schedule_def_put(&dynamic_def).await.unwrap_err();
        assert!(matches!(err, BusError::Denied { .. }), "seat add: {err}");
        let err = sched_bus.state_put("mode", "drain").await.unwrap_err();
        assert!(
            matches!(err, BusError::Denied { .. }),
            "scheduler state write: {err}"
        );
    }

    // Controller adds dynamic schedule; Console triggers config schedule later.
    controller.schedule_def_put(&dynamic_def).await.unwrap();

    let config_schedules = vec![DesiredSchedule {
        name: TimerName::new("watch").unwrap(),
        source: ScheduleSource::Config,
        spec: ScheduleSpec {
            schedule: Schedule::Every {
                period: 300,
                offset: 0,
            },
            not_after: 120,
            grace: 60,
        },
        registered_at: None,
    }];

    // Scheduler acquires lease under `Role::Scheduler` and reconciles at t=100.
    let store = TimerStore::try_acquire(&sched_bus, "hub-1:1")
        .await
        .expect("scheduler acquires timer.generator lease");
    let mut backend = BusSchedulerBackend::new(&sched_bus, store);
    let mut engine = SchedulerEngine::new("hub-1:1", config_schedules.clone());

    let s = engine.step(&mut backend, 100).await.unwrap();
    assert_eq!(s.ticks_published, 0);

    // Coord (watcher) and Seat can read schedule states and heartbeat without consumers.
    let listed = coord.schedule_list().await.unwrap();
    assert_eq!(listed.len(), 2);
    assert_eq!(listed[0].name.as_str(), "dyn-check");
    assert_eq!(listed[0].next, Some(120));
    assert_eq!(listed[1].name.as_str(), "watch");
    assert_eq!(listed[1].next, Some(300));
    assert_eq!(seat.scheduler_hb().await.unwrap().unwrap().schedules, 2);

    // Advance scripted clock to t=120: `dyn-check` ticks once.
    let s = engine.step(&mut backend, 120).await.unwrap();
    assert_eq!(s.ticks_published, 1);

    // Console manually triggers `watch` at t=150.
    console
        .schedule_trigger_put(
            &TimerName::new("watch").unwrap(),
            &TriggerRequest {
                id: "trig-live-1".into(),
                by: "owner".into(),
                at: secs_to_stamp(150),
            },
        )
        .await
        .unwrap();
    let s = engine.step(&mut backend, 150).await.unwrap();
    assert_eq!(s.manual_ticks_published, 1);
    assert_eq!(s.ticks_published, 0);

    // Release lease, gracefully restart hub on same store, start a new scheduler instance.
    assert!(backend.into_store().release().await.unwrap());
    hub.restart_graceful();

    let sched_bus2 = hub.as_role(HubRole::Scheduler).await;
    let store2 = TimerStore::try_acquire(&sched_bus2, "hub-1:2")
        .await
        .unwrap();
    let mut backend2 = BusSchedulerBackend::new(&sched_bus2, store2);
    let mut engine2 = SchedulerEngine::new("hub-1:2", config_schedules);

    // At t=160 after restart: neither the already-fired tick nor the manual trigger doubles!
    let s = engine2.step(&mut backend2, 160).await.unwrap();
    assert_eq!(s.ticks_published, 0);
    assert_eq!(s.manual_ticks_published, 0);

    // At t=300: `watch` fires its scheduled tick (manual trigger did not shift next=300),
    // and `dyn-check` (slots 180, 240, 300; newest=300 within grace) emits AT MOST ONE catch-up tick.
    let s = engine2.step(&mut backend2, 300).await.unwrap();
    assert_eq!(s.ticks_published, 2);
    assert_eq!(s.missed_slots, 2);

    let admin = hub.as_role(HubRole::Admin).await;
    let rows = admin
        .history(
            STREAM_EVENTS,
            &EventKind::Tick.subject(),
            chrono::DateTime::UNIX_EPOCH,
            20,
        )
        .await
        .unwrap();
    let ticks: Vec<hgl_ai_proto::Event> = rows
        .into_iter()
        .map(|m| serde_json::from_slice(&m.payload).unwrap())
        .collect();
    assert_eq!(ticks.len(), 4, "1 dyn + 1 manual watch + 2 at t=300");
    assert_eq!(ticks[0].tick.as_ref().unwrap().schedule, "dyn-check");
    assert!(!ticks[0].tick.as_ref().unwrap().manual);
    assert_eq!(ticks[1].tick.as_ref().unwrap().schedule, "watch");
    assert!(ticks[1].tick.as_ref().unwrap().manual);

    // Controller removes dynamic schedule; scheduler deletes its state.
    let controller2 = hub.as_role(HubRole::Controller).await;
    controller2
        .schedule_def_del(&TimerName::new("dyn-check").unwrap())
        .await
        .unwrap();
    engine2.step(&mut backend2, 305).await.unwrap();
    assert_eq!(admin.schedule_list().await.unwrap().len(), 1);

    // Re-add dynamic schedule under the same name within JetStream's 24h dedup window:
    // its fresh generation gives a distinct event id so the broker accepts the new seq=1 tick.
    let recreated_def = ScheduleDef {
        at: secs_to_stamp(310),
        ..dynamic_def.clone()
    };
    controller2.schedule_def_put(&recreated_def).await.unwrap();
    engine2.step(&mut backend2, 310).await.unwrap();
    let s = engine2.step(&mut backend2, 360).await.unwrap();
    assert_eq!(s.ticks_published, 1);
    let rows_after = admin
        .history(
            STREAM_EVENTS,
            &EventKind::Tick.subject(),
            chrono::DateTime::UNIX_EPOCH,
            20,
        )
        .await
        .unwrap();
    assert_eq!(
        rows_after.len(),
        5,
        "recreated schedule's seq=1 tick must not be dropped by JetStream dedup"
    );
    let last_ev: hgl_ai_proto::Event = serde_json::from_slice(&rows_after[4].payload).unwrap();
    assert_eq!(last_ev.tick.as_ref().unwrap().schedule, "dyn-check");
    assert_eq!(last_ev.tick.as_ref().unwrap().seq, 1);
    assert_ne!(last_ev.id, ticks[0].id);

    assert!(backend2.into_store().release().await.unwrap());
}

/// S4a: configured schedules appear in `schedule list` (`last_ran`, `next`), and
/// `schedule trigger` delivers manual `EventKind::Tick` events through both durable
/// responder (`events_feed`) and broadcast/per-host sequence cursor (`event_next`) modes.
async fn tick_subscriber_delivers_manual_and_scheduled_ticks_in_both_modes(layout: Layout) {
    use hgl_ai_bus::{ScriptedClock, TickSubscriber};
    use hgl_ai_proto::timer::{
        DesiredSchedule, SCHEDULE_BRIDGE_REPORT, SCHEDULE_BUILDER_SWEEP, SCHEDULE_FORGE_BACKUP,
        SCHEDULE_PRECHECK_HARVEST, Schedule, ScheduleSource, ScheduleSpec, TimerName,
        TriggerRequest, secs_to_stamp,
    };
    use hgl_ai_proto::{Event, EventKind, STREAM_EVENTS, responder_consumer};

    let Some((hub, admin)) = setup_timers_hub(layout, Duration::from_secs(30)).await else {
        return;
    };
    let sched_bus = hub.as_role(HubRole::Scheduler).await;
    let console = hub.as_role(HubRole::Console).await;
    let coord = hub.as_role(HubRole::Coord).await;
    let seat = hub.as_role(HubRole::Seat).await;
    let builder = hub.as_role(HubRole::Builder).await;

    let desired = |name: &str, period: i64, not_after: i64| DesiredSchedule {
        name: TimerName::new(name).unwrap(),
        source: ScheduleSource::Config,
        spec: ScheduleSpec {
            schedule: Schedule::Every { period, offset: 0 },
            not_after,
            grace: 60,
        },
        registered_at: None,
    };
    let config_schedules = vec![
        desired(SCHEDULE_PRECHECK_HARVEST, 300, 120),
        desired(SCHEDULE_BUILDER_SWEEP, 300, 120),
        desired(SCHEDULE_BRIDGE_REPORT, 300, 120),
        desired(SCHEDULE_FORGE_BACKUP, 300, 120),
    ];

    let store = TimerStore::try_acquire(&sched_bus, "hub-s4a:1")
        .await
        .expect("scheduler acquires timer.generator lease");
    let mut backend = BusSchedulerBackend::new(&sched_bus, store);
    let mut engine = SchedulerEngine::new("hub-s4a:1", config_schedules);

    // Reconcile at t=1000 and emit one scheduled round at t=1200 before sequence subscribers open.
    engine.step(&mut backend, 1000).await.unwrap();
    let listed = coord.schedule_list().await.unwrap();
    assert_eq!(listed.len(), 4);
    for st in &listed {
        assert_eq!(st.last_ran, None);
        assert_eq!(st.next, Some(1200));
    }

    // Seed an unrelated non-tick event so durable subscriber must ack non-matching events cleanly.
    let mut unrelated = Event::new(
        "s4a-unrelated-ready".into(),
        secs_to_stamp(1150),
        "w5".into(),
        EventKind::Ready,
    );
    unrelated.repo = Some("hgl-ai".into());
    unrelated.commit = Some("0123456789abcdef0123456789abcdef01234567".into());
    admin.publish_hub_event(&unrelated).await.unwrap();

    // Advance to t=1200: scheduled ticks fire (`last_ran = Some(1200)`, `next = Some(1500)`).
    let s = engine.step(&mut backend, 1200).await.unwrap();
    assert_eq!(s.ticks_published, 4);
    let listed_after_tick = seat.schedule_list().await.unwrap();
    for st in &listed_after_tick {
        assert_eq!(st.last_ran, Some(1200));
        assert_eq!(st.next, Some(1500));
    }

    // Sequence-cursor subscribers open at t=1240 (cold start = stream tail, so t=1200 ticks are skipped).
    let clock = ScriptedClock::new(1350);
    let mut seq_seat = TickSubscriber::sequence(&seat, [SCHEDULE_BRIDGE_REPORT], None)
        .await
        .unwrap()
        .with_clock(clock.clone());
    let mut seq_builder = TickSubscriber::sequence(&builder, [SCHEDULE_BUILDER_SWEEP], None)
        .await
        .unwrap()
        .with_clock(clock.clone());
    assert!(seq_seat.next(SHORT).await.unwrap().is_none());
    assert!(seq_builder.next(SHORT).await.unwrap().is_none());

    // Durable responder opens on `coordinator` with clock=1350 (`now > 1200 + 120 = 1320`),
    // so the earlier t=1200 ticks are stale and acknowledged cleanly without delivery.
    let mut durable_coord =
        TickSubscriber::durable(&coord, "coordinator", [SCHEDULE_PRECHECK_HARVEST])
            .await
            .unwrap()
            .with_clock(clock.clone());
    assert!(durable_coord.next(SHORT).await.unwrap().is_none());

    // Trigger manual ticks at t=1340 (`not_after = 1460 > 1350`, so fresh).
    for (i, name) in [
        SCHEDULE_FORGE_BACKUP,
        SCHEDULE_PRECHECK_HARVEST,
        SCHEDULE_BRIDGE_REPORT,
        SCHEDULE_BUILDER_SWEEP,
    ]
    .iter()
    .enumerate()
    {
        console
            .schedule_trigger_put(
                &TimerName::new(*name).unwrap(),
                &TriggerRequest {
                    id: format!("trig-s4a-{i}"),
                    by: "owner".into(),
                    at: secs_to_stamp(1340),
                },
            )
            .await
            .unwrap();
    }
    let s = engine.step(&mut backend, 1340).await.unwrap();
    assert_eq!(s.manual_ticks_published, 4);

    // Durable responder delivers only `precheck-harvest` manual tick and acks `forge-backup`.
    let d_durable = durable_coord.next(SHORT).await.unwrap().unwrap();
    assert_eq!(d_durable.schedule(), SCHEDULE_PRECHECK_HARVEST);
    assert!(d_durable.is_manual());
    d_durable.ack().await.unwrap();
    assert!(durable_coord.next(SHORT).await.unwrap().is_none());

    let coord_info = hub
        .raw()
        .await
        .get_stream(STREAM_EVENTS)
        .await
        .unwrap()
        .consumer_info(&responder_consumer("coordinator"))
        .await
        .unwrap();
    assert_eq!(
        (coord_info.num_pending, coord_info.num_ack_pending),
        (0, 0),
        "non-matching, stale, and matched ticks must all be acknowledged cleanly"
    );

    // Broadcast sequence subscribers each receive their matching manual tick independently.
    let d_seat = seq_seat.next(SHORT).await.unwrap().unwrap();
    assert_eq!(d_seat.schedule(), SCHEDULE_BRIDGE_REPORT);
    assert!(d_seat.is_manual());
    let saved_seat_cursor = seq_seat.cursor().unwrap();
    assert!(seq_seat.next(SHORT).await.unwrap().is_none());

    let d_builder = seq_builder.next(SHORT).await.unwrap().unwrap();
    assert_eq!(d_builder.schedule(), SCHEDULE_BUILDER_SWEEP);
    assert!(d_builder.is_manual());
    assert!(seq_builder.next(SHORT).await.unwrap().is_none());

    // Restart sequence subscriber with persisted cursor, then trigger one more manual tick.
    drop(seq_seat);
    console
        .schedule_trigger_put(
            &TimerName::new(SCHEDULE_BRIDGE_REPORT).unwrap(),
            &TriggerRequest {
                id: "trig-s4a-restart".into(),
                by: "controller".into(),
                at: secs_to_stamp(1345),
            },
        )
        .await
        .unwrap();
    let s = engine.step(&mut backend, 1345).await.unwrap();
    assert_eq!(s.manual_ticks_published, 1);

    let mut seq_seat_restarted =
        TickSubscriber::sequence(&seat, [SCHEDULE_BRIDGE_REPORT], Some(saved_seat_cursor))
            .await
            .unwrap()
            .with_clock(clock);
    let d_seat2 = seq_seat_restarted.next(SHORT).await.unwrap().unwrap();
    assert_eq!(d_seat2.schedule(), SCHEDULE_BRIDGE_REPORT);
    assert!(d_seat2.is_manual());
    assert!(d_seat2.stream_seq() > saved_seat_cursor);
    assert!(seq_seat_restarted.next(SHORT).await.unwrap().is_none());

    assert!(backend.into_store().release().await.unwrap());
}

live_cases! { shared_token: Token, single_account: Users, role_accounts: Accounts; {
    timer_bucket_provisioning_is_idempotent_across_restart_and_omits_hgl_timer,
    live_scheduler_ticks_manual_trigger_and_role_boundaries,
    tick_subscriber_delivers_manual_and_scheduled_ticks_in_both_modes,
    stalled_holder_is_fenced_on_st_and_first_def_and_stops,
    writes_succeed_after_32_purge_markers_expire_at_the_tip_and_req_leaves_no_history,
    two_generators_one_holds_the_other_waits,
    delayed_former_holder_cannot_install_epoch_or_hijack_recreated_buckets,
    timers_fence_check_fails_closed_and_rechecks_after_reconnect,
    unanswered_fenced_write_stops_the_holder,
    recreated_stream_rejects_in_flight_purge_and_delayed_epoch_preserving_successor_data,
    delayed_or_unanswered_refresh_cannot_yield_writer_or_write_under_successor_lease,
    from_lease_binds_destination_hub_and_derives_holder_from_lease,
    delete_rejects_req_keys_without_leaving_permanent_marker,
    epoch_and_probe_read_timeouts_preserve_unreachable,
    expired_restart_and_empty_probe_tips_cannot_overwrite_recreated_successor,
    expired_confirmation_during_final_stream_info_cannot_return_writer,
    fence_check_requires_10070_on_msg_id_probe_and_fails_closed_on_races,
    cold_bucket_open_timeout_preserves_unreachable,
    delayed_bootstrap_anchor_cannot_validate_stale_definition_across_recreation,
    empty_bucket_probe_rejects_cleanly_with_no_cleanup_and_interrupted_probe_recovers,
    incarnation_capability_probe_distinguishes_subject_selector_from_destination,
    delayed_capability_probes_cannot_advance_replacement_stream_or_fence_successor,
    entry_boundary_replacement_before_fence_check_preserves_successor,
    filtered_anchor_lookup_replacement_and_timeout_handling,
    between_page_replacement_during_filtered_anchor_lookup_returns_lease_lost,
} }
