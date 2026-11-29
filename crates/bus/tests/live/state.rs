use super::*;

#[tokio::test]
async fn state_put_get_delete_with_revisions() {
    let Some(hub) = Hub::start() else { return };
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

#[tokio::test]
async fn hosts_and_trees_round_trip() {
    let Some(hub) = Hub::start() else { return };
    let bus = hub.ready().await;
    assert!(bus.hosts().await.unwrap().is_empty());
    let host = HostRecord {
        host: "build-1".into(),
        seats: vec![SeatRecord {
            seat: seat("w3"),
            role: Role::Implementor,
            runtime: Runtime::Codex,
            family: Family::Gpt,
            model: "gpt-6.1-sol".into(),
        }],
        memcap_gb: 64,
        work_root_free_gb: 812,
        updated_at: "20261127T083000Z".into(),
    };
    let other = HostRecord {
        host: "build-0".into(),
        seats: vec![],
        ..host.clone()
    };
    bus.host_put(&host).await.unwrap();
    bus.host_put(&other).await.unwrap();
    assert_eq!(
        bus.hosts().await.unwrap(),
        vec![other.clone(), host.clone()]
    );
    bus.host_del("build-0").await.unwrap();
    assert_eq!(bus.hosts().await.unwrap(), vec![host.clone()]);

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
        seq: None,
        handoff_seq: None,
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
    assert_eq!(bus.trees().await.unwrap(), vec![newer.clone()]);
    // A newer tree's listing replaces an older tree's record.
    let mut newest = a.clone();
    newest.seq = Some(30);
    assert_eq!(bus.tree_merge(&newest).await.unwrap(), newest);
    assert_eq!(bus.trees().await.unwrap(), vec![newest.clone()]);
    // Absent: the merge creates it.
    bus.tree_del(&a.key()).await.unwrap();
    assert_eq!(bus.tree_merge(&a).await.unwrap(), a);
    assert_eq!(bus.trees().await.unwrap(), vec![a.clone()]);
}

#[tokio::test]
async fn compare_and_set() {
    let Some(hub) = Hub::start() else { return };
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

#[tokio::test]
async fn concurrent_tree_merges_lose_nothing() {
    let Some(hub) = Hub::start() else { return };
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
        seq: Some(1),
        handoff_seq: None,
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

#[tokio::test]
async fn concurrent_appends_keep_every_line() {
    let Some(hub) = Hub::start() else { return };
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

#[tokio::test]
async fn bridge_host_names_the_serving_host() {
    let Some(hub) = Hub::start() else { return };
    let bus = hub.ready().await;
    assert_eq!(bus.bridge_host(&seat("w3")).await.unwrap(), None);
    let host = HostRecord {
        host: "build-1".into(),
        seats: vec![SeatRecord {
            seat: seat("w3"),
            role: Role::Implementor,
            runtime: Runtime::Codex,
            family: Family::Gpt,
            model: "gpt-6.1-sol".into(),
        }],
        memcap_gb: 64,
        work_root_free_gb: 812,
        updated_at: "20261127T083000Z".into(),
    };
    bus.host_put(&host).await.unwrap();
    assert_eq!(
        bus.bridge_host(&seat("w3")).await.unwrap().as_deref(),
        Some("build-1")
    );
    assert_eq!(bus.bridge_host(&seat("claude")).await.unwrap(), None);
}

#[tokio::test]
async fn ended_tasks_are_shared_and_a_later_end_stands() {
    let Some(hub) = Hub::start() else { return };
    let bus = hub.ready().await;
    let other = hub.bus().await;
    let t = TaskKey {
        repo: "hgl-compiler".into(),
        issue: 992,
    };
    assert_eq!(bus.ended_get(&seat("w1"), &t).await.unwrap(), None);
    assert_eq!(bus.ended_put(&seat("w1"), &t, 10).await.unwrap(), 10);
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
