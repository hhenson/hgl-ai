use super::*;

async fn lander_retirement_expires_only_the_observed_ask_and_its_marker(layout: Layout) {
    use hgl_ai_proto::{KV_STATE, LANDER_ASK_PREFIX};
    let Some(hub) = Hub::start(layout) else {
        return;
    };
    // Upgrade a populated state bucket and provision again as on restart.
    let js = hub.raw().await;
    let kv = js
        .create_key_value(jetstream::kv::Config {
            bucket: KV_STATE.into(),
            history: hgl_ai_bus::STATE_HISTORY,
            ..Default::default()
        })
        .await
        .unwrap();
    let other = kv.put("prs", "keep".into()).await.unwrap();
    let clock = hub.ready().await;
    hub.as_role(HubRole::Admin).await.provision().await.unwrap();
    let lander = hub.as_role(HubRole::Lander).await;
    let key = format!("{LANDER_ASK_PREFIX}1.42");
    let old = lander.state_replace(&key, "inactive", 0).await.unwrap();
    let new = lander.state_replace(&key, "owed", old).await.unwrap();
    assert!(matches!(
        lander.retire_landing_record(&key, old).await,
        Err(BusError::Conflict { .. })
    ));
    assert_eq!(lander.state_get(&key).await.unwrap().unwrap().revision, new);
    let done = lander.state_replace(&key, "done", new).await.unwrap();
    lander.retire_landing_record(&key, done).await.unwrap();
    assert!(lander.state_get(&key).await.unwrap().is_none());
    redelivery_after(&clock, Duration::from_secs(2)).await;
    assert_eq!(lander.state_last(&key).await.unwrap(), (None, 0));
    assert_eq!(
        lander.state_get("prs").await.unwrap().unwrap().revision,
        other
    );
}

// The lander can reach the slot through overlapping account imports. The
// returned revision must still be the one a stopped dispatch can replace.
async fn fenced_submission_returns_one_revision_per_call(layout: Layout) {
    let Some(hub) = Hub::start(layout) else {
        return;
    };
    hub.ready().await;
    let bus = hub.as_role(HubRole::Lander).await;
    let filter = Bus::state_filter("landing.alpha.");
    let epoch = bus.state_put("landing.alpha.e", "first").await.unwrap();
    bus.fence_check(&filter, "landing.alpha.p").await.unwrap();
    let key = format!("{}1.alpha", hgl_ai_proto::LANDER_SUBMISSION_PREFIX);
    let submit = || bus.fenced_write(&key, Some("pending"), &filter, epoch);
    let first = submit().await.unwrap();
    assert_eq!(bus.state_get(&key).await.unwrap().unwrap().revision, first);
    let next = submit().await.unwrap();
    assert!(next > first);
    assert!(matches!(
        bus.state_update(&key, "stopped", first).await,
        Err(BusError::Conflict { .. })
    ));
    bus.state_update(&key, "stopped", next).await.unwrap();
    bus.state_put("landing.alpha.e", "second").await.unwrap();
    assert!(matches!(submit().await, Err(BusError::Fenced { .. })));
}

async fn state_put_get_delete_with_revisions(layout: Layout) {
    let Some(hub) = Hub::start(layout) else {
        return;
    };
    let bus = hub.ready().await;
    assert_eq!(bus.state_get("prs").await.unwrap(), None);
    let r1 = bus
        .state_put("prs", "# read 20261127T041100Z\n")
        .await
        .unwrap();
    let e = bus.state_get("prs").await.unwrap().unwrap();
    assert_eq!(
        (e.value.as_str(), e.revision),
        ("# read 20261127T041100Z\n", r1)
    );
    let r2 = bus.state_put("prs", "second").await.unwrap();
    assert!(r2 > r1);
    assert_eq!(bus.state_get("prs").await.unwrap().unwrap().revision, r2);

    assert_eq!(
        bus.state_put("prs", "").await.unwrap(),
        0,
        "an empty value deletes"
    );
    assert_eq!(bus.state_get("prs").await.unwrap(), None);

    bus.state_put("hold", "20261127T060000Z").await.unwrap();
    bus.state_del("hold").await.unwrap();
    assert_eq!(bus.state_get("hold").await.unwrap(), None);
    bus.state_del("hold").await.unwrap();

    bus.state_put("landed.log", "x").await.unwrap();
    assert!(bus.state_get("landed.log").await.unwrap().is_some());
    assert!(matches!(
        bus.state_put("a b", "x").await,
        Err(BusError::Proto(_))
    ));
}

async fn hosts_and_trees_round_trip(layout: Layout) {
    let Some(hub) = Hub::start(layout) else {
        return;
    };
    let bus = hub.ready().await;
    assert!(bus.hosts().await.unwrap().is_empty());
    let host = HostRecord {
        policy: Default::default(),
        power: Default::default(),
        host: "build-1".into(),
        seats: vec![SeatRecord {
            profile: None,
            seat: seat("w3"),
            role: Role::Implementor,
            runtime: Runtime::Codex,
            family: Family::Gpt,
            model: "gpt-6.1-sol".into(),
            effort: None,
            turn: None,
            held: None,
            activity: None,
        }],
        memcap_gb: 64,
        work_root_free_gb: 812,
        min_free_gb: None,
        free_measured: false,
        updated_at: "20261127T083000Z".into(),
        bridge: None,
        accounts_capable: true,
        seat_builds: None,
    };
    let other = HostRecord {
        policy: Default::default(),
        power: Default::default(),
        host: "build-0".into(),
        seats: vec![],
        bridge: None,
        accounts_capable: false,
        ..host.clone()
    };
    bus.host_put(&host).await.unwrap();
    let mut legacy = serde_json::to_value(&other).unwrap();
    legacy.as_object_mut().unwrap().remove("accounts_capable");
    hub.raw()
        .await
        .get_key_value(hgl_ai_proto::KV_HOSTS)
        .await
        .unwrap()
        .put(&other.host, serde_json::to_vec(&legacy).unwrap().into())
        .await
        .unwrap();
    assert_eq!(
        bus.hosts().await.unwrap(),
        vec![other.clone(), host.clone()]
    );
    bus.host_del("build-0").await.unwrap();
    assert_eq!(bus.hosts().await.unwrap(), vec![host.clone()]);
    let refreshed = HostRecord {
        memcap_gb: 32,
        ..host.clone()
    };
    bus.host_put(&refreshed).await.unwrap();
    bus.host_del_if_unchanged(&host).await.unwrap();
    assert_eq!(bus.hosts().await.unwrap(), vec![refreshed.clone()]);
    bus.host_del_if_unchanged(&refreshed).await.unwrap();
    assert!(bus.hosts().await.unwrap().is_empty());

    let tree = |s: &str, issue: u64, review: bool| TreeRecord {
        host: "build-1".into(),
        seat: seat(s),
        task: TaskKey {
            repo: "hgl-compiler".into(),
            issue,
        },
        review,
        path: format!("work/{s}/hgl-compiler-{issue}"),
        branch: (!review).then(|| format!("codex/{issue}-x")),
        created_at: "20261127T083000Z".into(),
        size_bytes: 42,
        families: Vec::new(),
        class: None,
        class_seq: None,
        class_stream: None,
        created_stream: None,
        seq: None,
        notes_stream: None,
        handoff_seq: None,
        assign_seq: None,
        assign_done_stream: None,
        assign_done_seq: None,
        sequence_start: None,
    };
    let a = tree("w1", 992, false);
    let b = tree("r1", 992, true);
    bus.tree_put(&a).await.unwrap();
    bus.tree_put(&b).await.unwrap();
    assert_eq!(
        bus.trees().await.unwrap(),
        vec![b.clone(), a.clone()],
        "ordered by key"
    );
    bus.tree_del(&b.key()).await.unwrap();
    assert_eq!(bus.trees().await.unwrap(), vec![a.clone()]);
    bus.tree_del(&b.key()).await.unwrap();

    // hgl-ai#51: a merge of a stale listing keeps the fresher record's fields.
    let mut fresh = a.clone();
    fresh.handoff_seq = Some(9);
    fresh.families = vec![Family::Claude];
    bus.tree_put(&fresh).await.unwrap();
    let mut stale = a.clone();
    stale.handoff_seq = Some(3);
    stale.families = vec![Family::Gpt];
    stale.size_bytes = 50;
    let held = bus.tree_merge(&stale).await.unwrap();
    assert_eq!(held.handoff_seq, Some(9));
    assert_eq!(held.families, [Family::Gpt, Family::Claude]);
    assert_eq!(held.size_bytes, 50);
    assert_eq!(bus.trees().await.unwrap(), vec![held.clone()]);
    // r3 on #57: a stale snapshot of an older tree at this key writes nothing over the
    // newer tree's record.
    let mut newer = held.clone();
    newer.seq = Some(20);
    newer.created_at = "20261127T090000Z".into();
    newer.families = vec![Family::Gemini];
    bus.tree_put(&newer).await.unwrap();
    let mut old = a.clone();
    old.seq = Some(1);
    assert_eq!(bus.tree_merge(&old).await.unwrap(), newer);
    bus.repair_tree_assignment(&old, 1).await.unwrap();
    assert_eq!(bus.trees().await.unwrap(), vec![newer.clone()]);
    bus.repair_tree_assignment(&newer, 20).await.unwrap();
    assert_eq!(
        bus.tree_entry(&newer.key())
            .await
            .unwrap()
            .unwrap()
            .record
            .assign_done_seq,
        Some(20)
    );
    // A newer tree's listing replaces an older tree's record.
    let mut newest = a.clone();
    newest.seq = Some(30);
    assert_eq!(bus.tree_merge(&newest).await.unwrap(), newest);
    assert_eq!(bus.trees().await.unwrap(), vec![newest.clone()]);
    // Absent: the merge creates it.
    bus.tree_del(&a.key()).await.unwrap();
    assert_eq!(bus.tree_merge(&a).await.unwrap(), a);
    assert_eq!(bus.trees().await.unwrap(), vec![a.clone()]);

    // A manual deregistration deletes only the exact revision read. A replacement with the
    // same generation fields but a newer revision conflicts and remains registered.
    let key = a.key();
    let observed = bus.tree_entry(&key).await.unwrap().unwrap();
    assert_eq!(observed.record, a);
    let mut replacement = a.clone();
    replacement.branch = Some("codex/992-replacement".into());
    assert_eq!(
        (&replacement.created_at, replacement.seq),
        (&a.created_at, a.seq)
    );
    bus.tree_put(&replacement).await.unwrap();
    assert!(matches!(
        bus.tree_del_at(&key, observed.revision).await,
        Err(BusError::Conflict { key: k, expected }) if k == key && expected == observed.revision
    ));
    let current = bus.tree_entry(&key).await.unwrap().unwrap();
    assert_eq!(current.record, replacement);
    assert!(current.revision > observed.revision);
    bus.tree_del_at(&key, current.revision).await.unwrap();
    bus.repair_tree_assignment(&current.record, 30)
        .await
        .unwrap();
    assert!(bus.tree_entry(&key).await.unwrap().is_none());

    // Local republishing can heal malformed data. Exact reads for CAS
    // and manual deregistration still reject it.
    hub.raw()
        .await
        .get_key_value(hgl_ai_proto::KV_TREES)
        .await
        .unwrap()
        .put(&key, b"{".as_slice().into())
        .await
        .unwrap();
    assert!(bus.tree_entry(&key).await.is_err());
    assert_eq!(bus.tree_for_republish(&key).await.unwrap(), None);
    bus.tree_put(&a).await.unwrap();
    assert_eq!(bus.tree_for_republish(&key).await.unwrap(), Some(a));
}

async fn compare_and_set(layout: Layout) {
    let Some(hub) = Hub::start(layout) else {
        return;
    };
    let bus = hub.ready().await;
    let r1 = bus.state_create("main", "updated x\n").await.unwrap();
    assert!(matches!(
        bus.state_create("main", "again").await,
        Err(BusError::Conflict { expected: 0, .. })
    ));
    let r2 = bus.state_update("main", "updated y\n", r1).await.unwrap();
    assert!(r2 > r1);
    let stale = bus.state_update("main", "lost", r1).await;
    assert!(
        matches!(stale, Err(BusError::Conflict { expected, .. }) if expected == r1),
        "{stale:?}"
    );
    assert_eq!(
        bus.state_get("main").await.unwrap().unwrap().value,
        "updated y\n"
    );
    // A blind put in between makes the next update conflict.
    bus.state_put("main", "blind").await.unwrap();
    assert!(matches!(
        bus.state_update("main", "late", r2).await,
        Err(BusError::Conflict { .. })
    ));
    // Delete under a condition; then the key can be created again.
    let cur = bus.state_get("main").await.unwrap().unwrap().revision;
    assert!(matches!(
        bus.state_update("main", "", r1).await,
        Err(BusError::Conflict { .. })
    ));
    assert_eq!(bus.state_update("main", "", cur).await.unwrap(), 0);
    assert_eq!(bus.state_get("main").await.unwrap(), None);
    let r = bus.state_update("main", "fresh", 0).await.unwrap();
    assert_eq!(bus.state_get("main").await.unwrap().unwrap().revision, r);
}

async fn concurrent_tree_merges_lose_nothing(layout: Layout) {
    let Some(hub) = Hub::start(layout) else {
        return;
    };
    hub.ready().await;
    let rec = TreeRecord {
        host: "build-1".into(),
        seat: Seat::new("w1").unwrap(),
        task: TaskKey {
            repo: "hgl-compiler".into(),
            issue: 51,
        },
        review: false,
        path: "work/w1/hgl-compiler-51".into(),
        branch: Some("codex/q51-x".into()),
        created_at: "20261127T083000Z".into(),
        size_bytes: 1,
        families: Vec::new(),
        class: None,
        class_seq: None,
        class_stream: None,
        created_stream: None,
        seq: Some(1),
        notes_stream: None,
        handoff_seq: None,
        assign_seq: None,
        assign_done_stream: None,
        assign_done_seq: None,
        sequence_start: None,
    };
    let mut tasks = Vec::new();
    for (i, f) in [Family::Gemini, Family::Gpt, Family::Claude, Family::Gpt]
        .into_iter()
        .enumerate()
    {
        let bus = hub.bus().await;
        let mut r = rec.clone();
        r.families = vec![f];
        r.handoff_seq = Some(i as u64 + 1);
        tasks.push(tokio::spawn(
            async move { bus.tree_merge(&r).await.unwrap() },
        ));
    }
    for t in tasks {
        t.await.unwrap();
    }
    let bus = hub.bus().await;
    let got = &bus.trees().await.unwrap()[0];
    assert_eq!(got.handoff_seq, Some(4), "the newest handoff");
    assert_eq!(got.families.len(), 3, "{:?}", got.families);
}

async fn concurrent_appends_keep_every_line(layout: Layout) {
    let Some(hub) = Hub::start(layout) else {
        return;
    };
    hub.ready().await;
    let mut buses = Vec::new();
    for _ in 0..4 {
        buses.push(std::sync::Arc::new(hub.bus().await));
    }
    let mut tasks = Vec::new();
    for i in 0..20 {
        let bus = buses[i % buses.len()].clone();
        tasks.push(tokio::spawn(async move {
            bus.append_line(
                "landed.log",
                &format!("20261127T0800{i:02}Z hgl-compiler #{i} abc\n"),
            )
            .await
            .unwrap()
        }));
    }
    for t in tasks {
        t.await.unwrap();
    }
    let value = buses[0]
        .state_get("landed.log")
        .await
        .unwrap()
        .unwrap()
        .value;
    let lines: Vec<&str> = value.lines().collect();
    assert_eq!(lines.len(), 20, "{value}");
    for i in 0..20 {
        let want = format!("20261127T0800{i:02}Z hgl-compiler #{i} abc");
        assert_eq!(lines.iter().filter(|l| **l == want).count(), 1, "{want}");
    }
    assert!(value.ends_with('\n'));
}

async fn idempotent_append_retries_a_committed_line(layout: Layout) {
    let Some(hub) = Hub::start(layout) else {
        return;
    };
    hub.ready().await;
    let bus = hub.bus().await;
    let first = bus
        .append_line_once("landed.log", r#"{"id":"stable","put_back":"one"}"#)
        .await
        .unwrap();
    let retry = bus
        .append_line_once("landed.log", r#"{"id":"stable","put_back":"one"}"#)
        .await
        .unwrap();
    assert_eq!(retry, first);
    bus.append_line_once("landed.log", r#"{"id":"next","put_back":"two"}"#)
        .await
        .unwrap();
    let value = bus.state_get("landed.log").await.unwrap().unwrap().value;
    assert_eq!(
        value.lines().collect::<Vec<_>>(),
        [
            r#"{"id":"stable","put_back":"one"}"#,
            r#"{"id":"next","put_back":"two"}"#
        ]
    );
}

async fn bridge_host_names_the_serving_host(layout: Layout) {
    let Some(hub) = Hub::start(layout) else {
        return;
    };
    let bus = hub.ready().await;
    assert_eq!(bus.bridge_host(&seat("w3")).await.unwrap(), None);
    let host = HostRecord {
        policy: Default::default(),
        power: Default::default(),
        host: "build-1".into(),
        seats: vec![SeatRecord {
            profile: None,
            seat: seat("w3"),
            role: Role::Implementor,
            runtime: Runtime::Codex,
            family: Family::Gpt,
            model: "gpt-6.1-sol".into(),
            effort: None,
            turn: None,
            held: None,
            activity: None,
        }],
        memcap_gb: 64,
        work_root_free_gb: 812,
        min_free_gb: None,
        free_measured: false,
        updated_at: "20261127T083000Z".into(),
        bridge: None,
        accounts_capable: false,
        seat_builds: None,
    };
    bus.host_put(&host).await.unwrap();
    assert_eq!(
        bus.bridge_host(&seat("w3")).await.unwrap().as_deref(),
        Some("build-1")
    );
    assert_eq!(bus.bridge_host(&seat("claude")).await.unwrap(), None);
}

/// An older bridge's unstamped completion proves only its own sequence on
/// the stream it was written in, while that stream is live (PROTO §8).
async fn a_legacy_completion_counts_only_on_its_live_stream(layout: Layout) {
    let Some(hub) = Hub::start(layout) else {
        return;
    };
    let bus = hub.ready().await;
    let other = hub.bus().await;
    let (worker, t) = (
        seat("w1"),
        TaskKey {
            repo: "hgl-compiler".into(),
            issue: 993,
        },
    );
    let js = hub.raw().await;
    let created = |info: &jetstream::stream::Info| info.created.unix_timestamp_nanos();
    let mut notes = js.get_stream("HGL_NOTES").await.unwrap();
    let first = created(notes.info().await.unwrap());
    let at = |stream_created, seq| hgl_ai_bus::DeliveryStamp {
        stream_created,
        seq,
    };
    // An older bridge wrote the marker without its stream.
    js.get_key_value("HGL_ENDED")
        .await
        .unwrap()
        .put(
            "w1.hgl-compiler-993.assign",
            r#"{"seq":9,"ended_at":"20261217T000000Z"}"#.into(),
        )
        .await
        .unwrap();
    assert!(
        other
            .legacy_completion(&worker, &t, at(first, 9))
            .await
            .unwrap()
    );
    assert!(
        !other
            .legacy_completion(&worker, &t, at(first, 8))
            .await
            .unwrap()
    );
    let stamped = seat("w2");
    bus.assign_done_delivery(&stamped, &t, at(first, 9))
        .await
        .unwrap();
    assert!(
        !other
            .legacy_completion(&stamped, &t, at(first, 9))
            .await
            .unwrap()
    );

    // The replacement reuses sequences. The old marker proves neither.
    let config = notes.cached_info().config.clone();
    js.delete_stream("HGL_NOTES").await.unwrap();
    notes = js.create_stream(config).await.unwrap();
    let second = created(notes.cached_info());
    assert!(second > first);
    for stream in [first, second] {
        assert!(
            !other
                .legacy_completion(&worker, &t, at(stream, 9))
                .await
                .unwrap()
        );
    }
}

async fn ended_tasks_are_shared_and_a_later_end_stands(layout: Layout) {
    let Some(hub) = Hub::start(layout) else {
        return;
    };
    let bus = hub.ready().await;
    let other = hub.bus().await;
    let t = TaskKey {
        repo: "hgl-compiler".into(),
        issue: 992,
    };
    assert_eq!(bus.assign_done_put(&seat("w1"), &t, 9).await.unwrap(), 9);
    assert_eq!(
        other.assign_done_get(&seat("w1"), &t).await.unwrap(),
        Some(9)
    );
    assert_eq!(other.assign_done_put(&seat("w1"), &t, 8).await.unwrap(), 9);
    assert_eq!(bus.assign_done_get(&seat("w2"), &t).await.unwrap(), None);
    // A later Sendback advances the latest handoff while repair of
    // the Assign is interrupted. Another host can still prove both.
    let worker = seat("w2");
    let stream = bus.notes_created().await.unwrap();
    let stamp = |seq| hgl_ai_bus::DeliveryStamp {
        stream_created: stream,
        seq,
    };
    for seq in [1, 2, 1] {
        bus.assign_done_delivery(&worker, &t, stamp(seq))
            .await
            .unwrap();
    }
    assert_eq!(other.assign_done_get(&worker, &t).await.unwrap(), Some(2));
    for seq in [1, 2] {
        assert!(
            other
                .completed_in_stream(&worker, &t, seq, stream)
                .await
                .unwrap()
        );
    }
    assert!(
        !other
            .completed_in_stream(&worker, &t, 1, stream + 1)
            .await
            .unwrap()
    );
    assert!(
        !other
            .completed_in_stream(&worker, &t, 3, stream)
            .await
            .unwrap()
    );
    assert_eq!(bus.ended_get(&seat("w1"), &t).await.unwrap(), None);
    assert_eq!(bus.ended_put(&seat("w1"), &t, 10).await.unwrap(), 10);
    assert_eq!(
        other.assign_done_get(&seat("w1"), &t).await.unwrap(),
        Some(9)
    );
    // Another connection (another host) reads it.
    let r = other.ended_get(&seat("w1"), &t).await.unwrap().unwrap();
    assert_eq!(r.seq, 10);
    assert_eq!(r.ended_at.len(), "20261127T041100Z".len());
    assert_eq!(other.ended_put(&seat("w1"), &t, 8).await.unwrap(), 10);
    assert_eq!(
        bus.ended_get(&seat("w1"), &t).await.unwrap().unwrap().seq,
        10
    );
    assert_eq!(other.ended_put(&seat("w1"), &t, 12).await.unwrap(), 12);
    assert_eq!(
        bus.ended_get(&seat("w1"), &t).await.unwrap().unwrap().seq,
        12
    );
    // Per seat.
    assert_eq!(bus.ended_get(&seat("w2"), &t).await.unwrap(), None);
    // Concurrent ends: the later one stands.
    let u = TaskKey {
        repo: "hgl_spec".into(),
        issue: 3,
    };
    let w1 = seat("w1");
    let (a, b) = tokio::join!(bus.ended_put(&w1, &u, 20), other.ended_put(&w1, &u, 21));
    assert!(a.unwrap() >= 20 && b.unwrap() == 21);
    assert_eq!(
        bus.ended_get(&seat("w1"), &u).await.unwrap().unwrap().seq,
        21
    );
}

async fn admission_lease_release_before_and_after_subscription(layout: Layout) {
    let Some(hub) = Hub::start(layout) else {
        return;
    };
    let owner = hub.ready().await;
    let writer = hub.bus().await;
    let task = TaskKey {
        repo: "demo".into(),
        issue: 2268,
    };
    let worker = seat("w1");
    for (seq, target) in [(1, "admission:subscribe"), (2, "admission:waiting")] {
        let mut lease = owner
            .lock_acquire("lock.dispatch.commit", "owner")
            .await
            .unwrap();
        let pause = writer.pause_write_fixture(target, 0);
        let mut write = Box::pin(writer.ended_put(&worker, &task, seq));
        tokio::select! {
            _ = pause.wait() => {}
            result = &mut write => panic!("missed {target}: {result:?}"),
        }
        lease.refresh().await.unwrap();
        assert!(lease.release().await.unwrap());
        let (_, result) = tokio::join!(pause.wait(), write);
        assert_eq!(result.unwrap(), seq);
        assert_eq!(
            owner.ended_get(&worker, &task).await.unwrap().unwrap().seq,
            seq
        );
    }
}

async fn kv_snapshots(layout: Layout) {
    let Some(hub) = Hub::start(layout) else {
        return;
    };
    let seat = hub.ready().await;
    assert!(seat.state_keys("").await.unwrap().is_empty());
    let mut expected = Vec::new();
    for n in 0..270 {
        let key = format!("listed.{n:03}");
        seat.state_put(&key, "present").await.unwrap();
        expected.push(key);
    }
    seat.state_put("unlisted", "present").await.unwrap();
    seat.state_put(&expected[0], "new revision").await.unwrap();
    seat.state_del(&expected.remove(1)).await.unwrap();
    assert_eq!(seat.state_keys("listed.").await.unwrap(), expected);

    let builder = hub.as_role(HubRole::Builder).await;
    let first = builder.build_put("run.a", b"first").await.unwrap();
    builder.build_put("run.b", b"other key").await.unwrap();
    let second = builder.build_put("run.a", b"second").await.unwrap();
    let entries = seat.build_history("run.a").await.unwrap();
    assert_eq!(
        entries
            .iter()
            .map(|e| (e.revision, e.value.as_slice()))
            .collect::<Vec<_>>(),
        [(first, b"first".as_slice()), (second, b"second".as_slice())],
    );
    builder.build_del("run.a").await.unwrap();
    assert!(seat.build_history("run.a").await.unwrap().is_empty());
    assert_eq!(seat.build_keys("run.").await.unwrap(), ["run.b"]);
    let run = "run.20261201-230000-aaaaaa";
    builder.build_put(run, b"day boundary").await.unwrap();
    if matches!(layout, Layout::OldUsers | Layout::Users) {
        assert_eq!(
            seat.build_run_keys_in(|at| at.format("%Y%m%d").to_string() == "20261202")
                .await
                .unwrap(),
            [run]
        );
    }
    assert!(seat.build_run_keys_in(|_| false).await.unwrap().is_empty());

    let console = hub.as_role(HubRole::Console).await;
    console.console_put("session.z", &2).await.unwrap();
    console.console_put("session.a", &1).await.unwrap();
    console.console_put("other", &3).await.unwrap();
    assert_eq!(
        console.console_list::<i32>("session.").await.unwrap(),
        [("session.a".into(), 1), ("session.z".into(), 2)],
    );
}

#[tokio::test]
async fn deployed_single_account_kv_grants_still_work() {
    kv_snapshots(Layout::OldUsers).await;
}

/// Wait until the server has logged every refused publish made so far on each
/// connection. The server answers `-ERR` before it logs the violation, but logs
/// it before it reads the connection's next request (hgl-ai#244).
async fn logged(readers: &[&Bus]) {
    for reader in readers {
        reader.hosts().await.unwrap();
    }
}

async fn coordination_reads_use_granted_subjects(layout: Layout) {
    let Some(hub) = Hub::start(layout) else {
        return;
    };
    let bus = hub.ready().await;
    let coord = hub.as_role(HubRole::Coord).await;
    let log = hub.dir().join("nats.log");
    // Start after the connection-time account layout probes.
    logged(&[&bus, &coord]).await;
    let start = std::fs::read(&log).unwrap().len();

    let host = HostRecord {
        policy: Default::default(),
        power: Default::default(),
        host: "host-a".into(),
        seats: vec![],
        memcap_gb: 32,
        work_root_free_gb: 100,
        min_free_gb: None,
        free_measured: false,
        updated_at: "20261129T040000Z".into(),
        bridge: None,
        accounts_capable: true,
        seat_builds: None,
    };
    let tree = TreeRecord {
        host: host.host.clone(),
        seat: seat("w1"),
        task: TaskKey {
            repo: "example".into(),
            issue: 1,
        },
        review: false,
        path: "work/example-1".into(),
        branch: Some("codex/example-1".into()),
        created_at: host.updated_at.clone(),
        size_bytes: 0,
        families: vec![],
        class: None,
        class_seq: None,
        class_stream: None,
        created_stream: None,
        seq: None,
        notes_stream: None,
        handoff_seq: None,
        assign_seq: None,
        assign_done_stream: None,
        assign_done_seq: None,
        sequence_start: None,
    };
    bus.host_put(&host).await.unwrap();
    bus.tree_put(&tree).await.unwrap();
    let rev = bus.build_put("run.example", b"summary").await.unwrap();
    let id = "run.20261201-230000-aaaaaa";
    bus.build_put(id, b"window").await.unwrap();
    for reader in [&bus, &coord] {
        assert_eq!(reader.build_run_keys_in(|_| true).await.unwrap(), [id]);
        assert!(
            reader
                .build_run_keys_in(|_| false)
                .await
                .unwrap()
                .is_empty()
        );
    }
    let message = note("w1", "controller", "ready to read");
    let receipt = bus.send(&message).await.unwrap();

    for reader in [&bus, &coord] {
        assert_eq!(reader.hosts().await.unwrap(), std::slice::from_ref(&host));
        assert_eq!(reader.trees().await.unwrap(), std::slice::from_ref(&tree));
        assert_eq!(
            reader.build_keys("run.").await.unwrap(),
            [id, "run.example"]
        );
        let entries = reader.build_history("run.example").await.unwrap();
        assert_eq!(entries.len(), 1);
        assert_eq!(
            (entries[0].revision, entries[0].value.as_slice()),
            (rev, b"summary".as_slice())
        );
        let notes = reader
            .read_notes(
                std::slice::from_ref(&message.recipient),
                1,
                1,
                Duration::ZERO,
            )
            .await
            .unwrap();
        assert_eq!(notes.len(), 1);
        assert_eq!(notes[0].seq, receipt.seq);
        assert_eq!(notes[0].note, message);
    }

    logged(&[&bus, &coord]).await;
    let log = std::fs::read(&log).unwrap();
    let log = String::from_utf8_lossy(&log[start..]);
    let violations: Vec<_> = log
        .lines()
        .filter(|line| {
            line.contains("Publish Violation")
                || line.contains("Subscription Violation")
                || line.contains("Permissions Violation")
        })
        .collect();
    assert!(violations.is_empty(), "{}", violations.join("\n"));
}

/// `state_exists` (r5 on hgl-ai#241, finding 12): true for any value there, one that is
/// not UTF-8 included, which `state_get` cannot decode; false when absent or deleted.
async fn state_exists_does_not_decode(layout: Layout) {
    let Some(hub) = Hub::start(layout) else {
        return;
    };
    let bus = hub.ready().await;
    let key = "landing.alpha.7";
    assert!(!bus.state_exists(key).await.unwrap());
    hub.raw()
        .await
        .get_key_value(hgl_ai_proto::KV_STATE)
        .await
        .unwrap()
        .put(key, vec![0xff, 0xfe, 0x00].into())
        .await
        .unwrap();
    assert!(bus.state_get(key).await.is_err(), "not UTF-8: undecodable");
    assert!(bus.state_exists(key).await.unwrap(), "but there");
    bus.state_del(key).await.unwrap();
    assert!(!bus.state_exists(key).await.unwrap(), "deleted");
    bus.state_put(key, "{}").await.unwrap();
    assert!(bus.state_exists(key).await.unwrap());
}

/// The landing fence (hgl-ai#123, the fencing design, section 1; the spike's cases): once
/// a second holder writes its epoch, the first holder's update, create of an absent key and
/// purge are each refused; the current holder's pass and return its next token; a write
/// outside the filter does not move it, a dotted repository's (`landing.alpha.docs.<pr>`,
/// r6's finding 4 on #254) included. No fenced write before the check passed.
async fn the_fence_refuses_a_former_holder(layout: Layout) {
    let Some(hub) = Hub::start(layout) else {
        return;
    };
    let bus = hub.ready().await;
    let filter = Bus::state_filter("landing.alpha.");
    let first = bus.state_put("landing.alpha.e", "first").await.unwrap();
    let r = bus
        .fenced_write("landing.alpha.7", Some("intent"), &filter, first)
        .await;
    assert!(matches!(r, Err(BusError::FenceUnsupported(_))), "{r:?}");
    bus.fence_check(&filter, "landing.alpha.p").await.unwrap();
    let t1 = bus
        .fenced_write("landing.alpha.7", Some("intent"), &filter, first)
        .await
        .unwrap();
    assert!(t1 > first);
    // A write outside the filter does not move it.
    bus.state_put("landing.beta.7", "x").await.unwrap();
    bus.state_put("landing.alpha.docs.e", "x").await.unwrap();
    bus.state_put("landing.alpha.docs.7", "x").await.unwrap();
    bus.state_put("main", "x").await.unwrap();
    let t2 = bus
        .fenced_write("landing.alpha.7", Some("sent"), &filter, t1)
        .await
        .unwrap();
    // A fenced write outside the filter (e.g. the `train.<repo>` console mirror) asserts
    // the filter's sequence without advancing it, and is refused once a successor's epoch lands.
    let mirror = bus
        .fenced_write("train.alpha", Some("v1"), &filter, t2)
        .await
        .unwrap();
    assert!(mirror > t2);
    // The filter's newest sequence is still `t2`, so a follow-up write under it passes.
    let t2b = bus
        .fenced_write("landing.alpha.t", Some("v1"), &filter, t2)
        .await
        .unwrap();
    assert!(t2b > mirror);
    // A second holder's epoch.
    let second = bus.state_put("landing.alpha.e", "second").await.unwrap();
    for (what, key, value) in [
        ("update", "landing.alpha.7", Some("stale")),
        ("create", "landing.alpha.8", Some("stale")),
        ("purge", "landing.alpha.7", None),
        ("train", "landing.alpha.t", Some("stale")),
        ("mirror", "train.alpha", Some("stale")),
    ] {
        let r = bus.fenced_write(key, value, &filter, t2b).await;
        assert!(matches!(r, Err(BusError::Fenced { .. })), "{what}: {r:?}");
    }
    assert_eq!(
        bus.state_get("landing.alpha.t")
            .await
            .unwrap()
            .unwrap()
            .value,
        "v1"
    );
    assert_eq!(
        bus.state_get("train.alpha").await.unwrap().unwrap().value,
        "v1"
    );
    assert_eq!(
        bus.state_get("landing.alpha.7")
            .await
            .unwrap()
            .unwrap()
            .value,
        "sent"
    );
    assert_eq!(bus.state_get("landing.alpha.8").await.unwrap(), None);
    // The second holder's writes and purge pass.
    let t3 = bus
        .fenced_write("landing.alpha.7", Some("merged"), &filter, second)
        .await
        .unwrap();
    let t4 = bus
        .fenced_write("landing.alpha.7", None, &filter, t3)
        .await
        .unwrap();
    assert!(t4 > t3);
    assert_eq!(bus.state_get("landing.alpha.7").await.unwrap(), None);
    // Another repository's filter is its own.
    let b = Bus::state_filter("landing.beta.");
    let rev = bus
        .state_get("landing.beta.7")
        .await
        .unwrap()
        .unwrap()
        .revision;
    bus.fenced_write("landing.beta.7", Some("y"), &b, rev)
        .await
        .unwrap();
    // The check passes on this server, and is kept; its refused probe wrote nothing.
    bus.fence_check(&filter, "landing.alpha.p").await.unwrap();
    assert_eq!(bus.state_last("landing.alpha.p").await.unwrap(), (None, 0));
}

/// [`Bus::fence_check`] fails closed when its stale write is accepted: here a filter with
/// no message, where asserting the probe key's own sequence is not stale (as an old server
/// would treat any filter). The probe is removed; a failure is not kept (a second check
/// fails too, and no fenced write is made); a filter with its epoch passes.
async fn the_fence_check_fails_closed(layout: Layout) {
    let Some(hub) = Hub::start(layout) else {
        return;
    };
    let bus = hub.ready().await;
    let empty = Bus::state_filter("landing.gamma.");
    for _ in 0..2 {
        let r = bus.fence_check(&empty, "landing.gamma.p").await;
        assert!(matches!(r, Err(BusError::FenceUnsupported(_))), "{r:?}");
        assert_eq!(bus.state_get("landing.gamma.p").await.unwrap(), None);
        let r = bus
            .fenced_write("landing.gamma.7", Some("x"), &empty, 0)
            .await;
        assert!(matches!(r, Err(BusError::FenceUnsupported(_))), "{r:?}");
    }
    bus.state_put("landing.gamma.e", "e").await.unwrap();
    bus.fence_check(&empty, "landing.gamma.p").await.unwrap();
}

/// r6's finding 3 on #254: the check is kept for the server it passed on. After the hub is
/// replaced at the same address (a new server id) and the connection reconnects, a fenced
/// write is refused until the check passes again, on the new server.
async fn a_reconnect_checks_the_fence_again(layout: Layout) {
    let Some(mut hub) = Hub::start(layout) else {
        return;
    };
    let bus = hub.ready().await;
    let filter = Bus::state_filter("landing.alpha.");
    let epoch = bus.state_put("landing.alpha.e", "first").await.unwrap();
    bus.fence_check(&filter, "landing.alpha.p").await.unwrap();
    let mut connections = bus.connections();
    hub.restart_same_port();
    connections.wait_for(|n| *n >= 2).await.unwrap();
    let r = bus
        .fenced_write("landing.alpha.7", Some("x"), &filter, epoch)
        .await;
    assert!(matches!(r, Err(BusError::FenceUnsupported(_))), "{r:?}");
    assert_eq!(bus.state_get("landing.alpha.7").await.unwrap(), None);
    bus.fence_check(&filter, "landing.alpha.p").await.unwrap();
    bus.fenced_write("landing.alpha.7", Some("x"), &filter, epoch)
        .await
        .unwrap();
}

/// [`Bus::state_last`] keeps a deleted key's revision, and [`Bus::state_replace`] asserts
/// it strictly: at 0 only while the key has no message at all (r6's finding 9 on #254), at
/// a delete marker's revision only while that marker is the newest.
async fn state_replace_is_strict(layout: Layout) {
    let Some(hub) = Hub::start(layout) else {
        return;
    };
    let bus = hub.ready().await;
    let key = "strict.k";
    assert_eq!(bus.state_last(key).await.unwrap(), (None, 0));
    let r1 = bus.state_replace(key, "a", 0).await.unwrap();
    let (e, rev) = bus.state_last(key).await.unwrap();
    assert_eq!((e.unwrap().value.as_str(), rev), ("a", r1));
    bus.state_del(key).await.unwrap();
    let (e, marker) = bus.state_last(key).await.unwrap();
    assert!(e.is_none() && marker > r1, "{marker}");
    let r = bus.state_replace(key, "b", 0).await;
    assert!(matches!(r, Err(BusError::Conflict { .. })), "{r:?}");
    let r = bus.state_replace(key, "b", r1).await;
    assert!(matches!(r, Err(BusError::Conflict { .. })), "{r:?}");
    bus.state_replace(key, "b", marker).await.unwrap();
    assert_eq!(bus.state_get(key).await.unwrap().unwrap().value, "b");
}

async fn bridge_sightings_survive_presence_and_retire_on_relabel(layout: Layout) {
    let Some(hub) = Hub::start(layout) else {
        return;
    };
    let bus = hub.ready().await;
    let old = "20261127T082900Z";
    let new = "20261127T083000Z";
    let (a, b) = tokio::join!(
        bus.remember_bridge_seen("build-1", new),
        bus.remember_bridge_seen("build-1", old),
    );
    a.unwrap();
    b.unwrap();
    assert_eq!(
        bus.bridge_sightings()
            .await
            .unwrap()
            .get("build-1")
            .map(String::as_str),
        Some(new)
    );
    assert!(bus.hosts().await.unwrap().is_empty());
    let plan = bus.plan_host_relabel("build-1", &[], true).await.unwrap();
    assert_eq!(plan.bridge_sighting_key(), Some("bridge-seen.build-1"));
    plan.apply().await.unwrap();
    assert!(bus.bridge_sightings().await.unwrap().is_empty());
}

live_cases! { deployed_single_account: OldUsers; {
    coordination_reads_use_granted_subjects,
    admission_lease_release_before_and_after_subscription,
} }

live_cases! { shared_token: Token, single_account: Users, role_accounts: Accounts; {
    lander_retirement_expires_only_the_observed_ask_and_its_marker,
    fenced_submission_returns_one_revision_per_call,
    state_put_get_delete_with_revisions,
    state_exists_does_not_decode,
    the_fence_refuses_a_former_holder,
    the_fence_check_fails_closed,
    a_reconnect_checks_the_fence_again,
    state_replace_is_strict,
    hosts_and_trees_round_trip,
    bridge_sightings_survive_presence_and_retire_on_relabel,
    compare_and_set,
    concurrent_tree_merges_lose_nothing,
    concurrent_appends_keep_every_line,
    idempotent_append_retries_a_committed_line,
    bridge_host_names_the_serving_host,
    a_legacy_completion_counts_only_on_its_live_stream,
    ended_tasks_are_shared_and_a_later_end_stands,
    admission_lease_release_before_and_after_subscription,
    kv_snapshots,
    coordination_reads_use_granted_subjects,
} }
