use super::*;
use hgl_ai_bridge::lock::FileLock;
use hgl_ai_bus::{HOSTS_TTL, power::PowerEvent};
use hgl_ai_proto::{HostRecord, TreeRecord, build::builder_key, utc_now_stamp};

#[test]
fn relabel_previews_and_counts_a_destination_only_origin_repair() {
    let d = Scratch::new("relabel-repair");
    let Some(hub) = Hub::start(&d.0) else { return };
    let token = d.0.join("hub.token");
    std::fs::write(&token, &hub.token).unwrap();
    let (_, path) = seat_host(&d.0, &hub, &token, "old-host", "");
    let init = hgl(&path, &["init"]).output().unwrap();
    assert!(init.status.success(), "{}", err(&init));
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let store = rt.block_on(async {
        let client = async_nats::ConnectOptions::with_token(hub.token.clone())
            .connect(&hub.url)
            .await
            .unwrap();
        async_nats::jetstream::new(client)
            .get_key_value(hgl_ai_proto::KV_TREES)
            .await
            .unwrap()
    });
    let mut tree: TreeRecord = serde_json::from_value(serde_json::json!({
        "host":"old-host", "seat":"w1", "task":{"repo":"demo","issue":1},
        "path":"unused", "branch":"work", "seq":4, "created_at":"20260401T080000Z"
    }))
    .unwrap();
    let old = hgl_ai_proto::capacity::tree_id(&tree);
    tree.host = "new-host".into();
    let mut copy = serde_json::to_value(&tree).unwrap();
    copy["notes_streams"][&old] = 123.into();
    let revision = rt
        .block_on(store.put(tree.key(), copy.to_string().into()))
        .unwrap();
    std::fs::write(
        path.with_extension("toml.relabel"),
        r#"{"old":"old-host","new":"new-host","builder_only":false}"#,
    )
    .unwrap();
    let rename = |extra: &[&str]| {
        hgl(&path, &[&["client", "relabel", "new-host"], extra].concat())
            .output()
            .unwrap()
    };
    let preview = rename(&["--dry-run"]);
    assert!(preview.status.success(), "{}", err(&preview));
    assert!(out(&preview).contains(&format!("would repair HGL_TREES/{}", tree.key())));
    assert!(!out(&preview).contains("would move"));
    assert!(out(&preview).contains("HGL_TREES moves 0 repairs 1"));
    assert_eq!(
        rt.block_on(store.entry(tree.key()))
            .unwrap()
            .unwrap()
            .revision,
        revision
    );
    let changed = rename(&[]);
    assert!(changed.status.success(), "{}", err(&changed));
    assert!(out(&changed).contains("moved 0 HGL_TREES records"));
    assert!(out(&changed).contains("repaired 1 HGL_TREES records"));
    let repaired: serde_json::Value =
        serde_json::from_slice(&rt.block_on(store.get(tree.key())).unwrap().unwrap()).unwrap();
    assert_eq!(
        repaired["notes_streams"][hgl_ai_proto::capacity::tree_id(&tree)],
        123
    );
    assert!(repaired["notes_streams"].get(old).is_none());
}

#[test]
fn relabel_keeps_existing_checkouts_and_refuses_busy_clients() {
    let d = Scratch::new("relabel");
    let Some(hub) = Hub::start(&d.0) else { return };
    let token = d.0.join("hub.token");
    std::fs::write(&token, &hub.token).unwrap();
    let (dir, path) = seat_host(&d.0, &hub, &token, "old-host", "");
    let g = git(&d.0);
    let (origin, _) = remote(&g, &d.0, "demo");
    let head = g.run(&origin, ["rev-parse", "refs/heads/main"]).unwrap();
    let head = head.trim();
    let mut cfg = Config::load(&path).unwrap();
    let mut w2 = cfg.seats[0].clone();
    w2.name = Seat::new("w2").unwrap();
    let mut reviewer = w2.clone();
    reviewer.name = Seat::new("r1").unwrap();
    reviewer.role = Role::Reviewer;
    cfg.seats.extend([w2, reviewer]);
    cfg.save(&path).unwrap();
    let config_text = format!(
        "# Keep this comment\n{}",
        std::fs::read_to_string(&path).unwrap()
    );
    std::fs::write(&path, &config_text).unwrap();
    let o = hgl(&path, &["init"]).output().unwrap();
    assert!(o.status.success(), "{}", err(&o));
    let trees = trees_of(&cfg, g);
    let task = |issue| TaskKey {
        repo: "demo".into(),
        issue,
    };
    let implement = Create::Implement {
        title: "Existing".into(),
        base: None,
    };
    let work = [
        trees
            .create(&Seat::new("w1").unwrap(), &task(1), &implement)
            .unwrap(),
        trees
            .create(&Seat::new("w2").unwrap(), &task(2), &implement)
            .unwrap(),
        trees
            .create(
                &Seat::new("r1").unwrap(),
                &task(3),
                &Create::Review {
                    head: head.into(),
                    base: None,
                    stamp: None,
                },
            )
            .unwrap(),
    ];
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let bus = rt.block_on(hub.bus());
    let instance = HostRecord {
        host: cfg.host.clone(),
        policy: Default::default(),
        power: Default::default(),
        bridge: None,
        seats: vec![],
        memcap_gb: 4,
        work_root_free_gb: 100,
        min_free_gb: Some(1),
        free_measured: true,
        updated_at: utc_now_stamp(),
        accounts_capable: true,
        seat_builds: None,
    };
    let records: Vec<_> = work
        .iter()
        .map(|tree| {
            std::fs::write(tree.dir.join("src/relabel-marker"), tree.record.key()).unwrap();
            let mut record = tree.record.clone();
            // Exercise fields only the registry has. Rebuilding from disk would lose them.
            record.handoff_seq = Some(72);
            record.families.push(hgl_ai_proto::Family::Claude);
            // The bridge's first report will refresh the size of each adopted tree.
            record.size_bytes = 0;
            record
        })
        .collect();
    rt.block_on(async {
        bus.host_put(&instance).await.unwrap();
        bus.build_put("run.history", br#"{"host":"old-host"}"#)
            .await
            .unwrap();
        for record in &records {
            bus.tree_put(record).await.unwrap();
        }
    });
    let registered = || rt.block_on(bus.trees()).unwrap();
    let before = registered();
    let rename = |extra: &[&str]| {
        hgl(&path, &[&["client", "relabel", "new-host"], extra].concat())
            .output()
            .unwrap()
    };
    let preview = rename(&["--dry-run"]);
    assert!(preview.status.success(), "{}", err(&preview));
    for rec in &records {
        assert!(out(&preview).contains(&rec.key()), "{}", out(&preview));
    }
    assert_eq!(registered(), before);
    assert_eq!(rt.block_on(bus.hosts()).unwrap(), [instance]);
    assert_eq!(std::fs::read_to_string(&path).unwrap(), config_text);
    assert!(!path.with_extension("toml.relabel").exists());

    let config_in_use = std::fs::File::open(&dir).unwrap();
    config_in_use.try_lock_shared().unwrap();
    let refused = rename(&[]);
    assert_eq!(refused.status.code(), Some(3), "{}", err(&refused));
    assert!(
        err(&refused).contains("using this configuration"),
        "{}",
        err(&refused)
    );
    drop(config_in_use);
    let lock = FileLock::try_turn(trees.layout().root(), &work[0].dir)
        .unwrap()
        .unwrap();
    let refused = rename(&[]);
    assert_eq!(refused.status.code(), Some(3), "{}", err(&refused));
    assert!(
        err(&refused).contains("turn lock is held"),
        "{}",
        err(&refused)
    );
    drop(lock);
    let lease = rt
        .block_on(bus.lock_acquire(&builder_key("old-host"), "old-host pid 1 (builder)"))
        .unwrap();
    let refused = rename(&[]);
    assert_eq!(refused.status.code(), Some(3), "{}", err(&refused));
    assert!(err(&refused).contains("service lease"), "{}", err(&refused));
    assert!(rt.block_on(lease.release()).unwrap());
    assert_eq!(registered(), before);
    assert_eq!(std::fs::read_to_string(&path).unwrap(), config_text);

    let mut collision = records[0].clone();
    collision.host = "new-host".into();
    rt.block_on(bus.tree_put(&collision)).unwrap();
    let refused = rename(&[]);
    assert!(
        err(&refused).contains("already has tree records"),
        "{}",
        err(&refused)
    );
    assert_eq!(Config::load(&path).unwrap().host, "old-host");
    assert!(registered().contains(&collision));
    rt.block_on(bus.tree_del(&collision.key())).unwrap();
    assert_eq!(registered(), before);

    let changed = rename(&[]);
    assert!(changed.status.success(), "{}", err(&changed));
    assert!(
        out(&changed).contains("moved 3 HGL_TREES records"),
        "{}",
        out(&changed)
    );
    let config_new = config_text.replace("host = \"old-host\"", "host = \"new-host\"");
    assert_eq!(std::fs::read_to_string(&path).unwrap(), config_new);
    assert!(rt.block_on(bus.hosts()).unwrap().is_empty());
    assert_eq!(
        rt.block_on(bus.build_get("run.history"))
            .unwrap()
            .unwrap()
            .value
            .as_slice(),
        br#"{"host":"old-host"}"#
    );
    let expected: Vec<TreeRecord> = before
        .into_iter()
        .map(|mut r| {
            r.host = "new-host".into();
            r
        })
        .collect();
    assert_eq!(registered(), expected);

    let builder_dir = d.0.join("builder");
    std::fs::create_dir(&builder_dir).unwrap();
    let (_, builder_path) = config(&builder_dir, &hub.url, &token);
    let mut builder_cfg = Config::load(&builder_path).unwrap();
    builder_cfg.host = "old-host".into();
    builder_cfg.save(&builder_path).unwrap();
    let o = hgl(
        &builder_path,
        &["client", "relabel", "new-host", "--builder-only"],
    )
    .output()
    .unwrap();
    assert!(o.status.success(), "{}", err(&o));
    assert_eq!(Config::load(&builder_path).unwrap().host, "new-host");
    assert_eq!(registered(), expected);

    let (hosts, trees) = rt.block_on(async {
        let client = async_nats::ConnectOptions::with_token(hub.token.clone())
            .connect(&hub.url)
            .await
            .unwrap();
        let js = jetstream::new(client);
        let hosts = watch_bucket(&js, hgl_ai_proto::KV_HOSTS).await;
        let trees = watch_bucket(&js, hgl_ai_proto::KV_TREES).await;
        (hosts, trees)
    });
    let daemon = start_isolated_bridge(&d.0, &dir, &path, &[]);
    let log = || std::fs::read_to_string(dir.join("bridge.log")).unwrap_or_default();
    rt.block_on(wait_for_update(
        hosts,
        "the renamed bridge lists all seats",
        20,
        &log,
        async || {
            bus.hosts()
                .await
                .unwrap()
                .iter()
                .any(|h| h.host == "new-host" && h.seats.len() == 3)
        },
    ));
    // Reconcile via the real bridge's startup report. The change in size proves it
    // adopted each checkout under the new key while retaining registry-only fields.
    rt.block_on(wait_for_update(
        trees,
        "the renamed bridge refreshed all three records",
        20,
        &log,
        async || {
            let mut refreshed = bus.trees().await.unwrap();
            if refreshed.iter().any(|r| r.size_bytes == 0) {
                return false;
            }
            for record in &mut refreshed {
                record.size_bytes = 0;
            }
            refreshed == expected
        },
    ));
    stop_bridge(daemon, &log);
    for tree in &work {
        assert_eq!(
            std::fs::read_to_string(tree.dir.join("src/relabel-marker"))
                .unwrap_or_else(|e| panic!("{} lost its marker: {e}", tree.record.key())),
            tree.record.key()
        );
        assert_eq!(
            hgl_ai_tree::read_task(&tree.dir).unwrap().created_at,
            tree.file.created_at
        );
    }
    let after_turns = registered();
    assert_eq!(after_turns.len(), 3);
    assert!(after_turns.iter().all(|r| r.host == "new-host"));

    // Resume after copying all but one record and retiring one old key.
    let recovery = path.with_extension("toml.relabel");
    std::fs::write(
        &recovery,
        br#"{"old":"new-host","new":"old-host","builder_only":false}"#,
    )
    .unwrap();
    let restored: Vec<_> = after_turns
        .iter()
        .cloned()
        .map(|mut r| {
            r.host = "old-host".into();
            r
        })
        .collect();
    rt.block_on(async {
        bus.tree_put(&restored[0]).await.unwrap();
        bus.tree_del(&after_turns[0].key()).await.unwrap();
        bus.tree_put(&restored[1]).await.unwrap();
    });
    let interrupted = hgl(&path, &["bridge", "run"]).output().unwrap();
    assert_eq!(interrupted.status.code(), Some(3), "{}", err(&interrupted));
    assert!(err(&interrupted).contains("interrupted client relabel"));
    let o = hgl(&path, &["client", "relabel", "old-host"])
        .output()
        .unwrap();
    assert!(o.status.success(), "{}", err(&o));
    assert_eq!(registered(), restored);
    assert_eq!(std::fs::read_to_string(&path).unwrap(), config_text);
    assert!(!recovery.exists());
}

#[test]
fn relabel_retires_main_node_clients_and_preserves_the_coordinator() {
    let d = Scratch::new("relabel-main");
    let Some(hub) = Hub::start(&d.0) else { return };
    let token = d.0.join("hub.token");
    std::fs::write(&token, &hub.token).unwrap();
    let (_, path) = config(&d.0, &hub.url, &token);
    let init = hgl(&path, &["init"]).output().unwrap();
    assert!(init.status.success(), "{}", err(&init));
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let bus = rt.block_on(hub.bus());

    let now = 1_000;
    for (old, keep_coordinator) in [("client-main", false), ("shared-main", true)] {
        let mut cfg = Config::load(&path).unwrap();
        cfg.host = old.into();
        cfg.power.main_node = true;
        cfg.save(&path).unwrap();
        let new = format!("{old}-new");
        let key = format!("mainnode.{old}");
        rt.block_on(async {
            if keep_coordinator {
                bus.main_event(old, false, "coordinator", PowerEvent::Heartbeat, now)
                    .await
                    .unwrap();
            }
            bus.main_event(old, true, "bridge-id", PowerEvent::Heartbeat, now + 1)
                .await
                .unwrap();
            let event = if keep_coordinator {
                PowerEvent::Sleep
            } else {
                PowerEvent::Heartbeat
            };
            bus.main_event(old, true, "builder-id", event, now + 2)
                .await
                .unwrap();
        });
        let before = rt.block_on(bus.state_get(&key)).unwrap().unwrap();
        let preview = hgl(&path, &["client", "relabel", &new, "--dry-run"])
            .output()
            .unwrap();
        assert!(preview.status.success(), "{}", err(&preview));
        assert!(out(&preview).contains(&key), "{}", out(&preview));
        let after = rt.block_on(bus.state_get(&key)).unwrap().unwrap();
        assert_eq!(before.revision, after.revision);
        let changed = hgl(&path, &["client", "relabel", &new]).output().unwrap();
        assert!(changed.status.success(), "{}", err(&changed));

        if keep_coordinator {
            let nodes = rt.block_on(bus.main_nodes()).unwrap();
            let node = nodes.iter().find(|n| n.host == old).unwrap();
            assert_eq!(node.last_seen(), Some(now));
            assert!(!node.record().policy.portable);
            assert_eq!(node.alerts.len(), 1, "the pending sleep alert survives");
            assert!(node.alerts[0].explicit);
            assert_eq!(node.alerts[0].at, now + 2);
        } else {
            // An observer past the heartbeat TTL cannot report an outage for a retired label.
            rt.block_on(bus.main_check(old, now + 2 + HOSTS_TTL.as_secs() as i64))
                .unwrap();
            assert!(rt.block_on(bus.state_get(&key)).unwrap().is_none());
            assert!(rt.block_on(bus.hosts()).unwrap().is_empty());
            let reused = hgl(&path, &["client", "relabel", old]).output().unwrap();
            assert!(reused.status.success(), "{}", err(&reused));
        }
    }
}
