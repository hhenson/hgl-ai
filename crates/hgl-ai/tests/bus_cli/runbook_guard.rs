use super::*;
use hgl_ai_proto::runbook::{KEY, Runbook, revision_key};
use hgl_ai_roles::prompt::load_controller_runbook;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn runbook_guard_checks_base_render_and_archive_repair() {
    let hub = Hub::start("runbook").unwrap();
    ok(&hub.run(&["init"]));
    let bus = Bus::connect_url(&hub.url, Some(hub.token())).await.unwrap();
    let cadence = |duration: &str| {
        let mut cfg = hgl_ai_config::Config::load(&hub.config).unwrap();
        cfg.fleet.status_post_every = Some(duration.into());
        cfg.save(&hub.config).unwrap();
    };
    cadence("3h");
    let file = hub.dir.0.join("source.md");
    std::fs::write(&file, "first").unwrap();
    let publish = |author: &str, extra: &[&str]| {
        hub.cmd(&[
            "runbook",
            "publish",
            "--file",
            file.to_str().unwrap(),
            "--reason",
            "test",
            "--source",
            "merged",
            "--author",
            author,
            "--json",
        ])
        .args(extra)
        .output()
        .unwrap()
    };
    let digest = |o: Output| {
        let value: serde_json::Value = serde_json::from_str(&ok(&o)).unwrap();
        value["approval"].as_str().unwrap().to_owned()
    };
    let a = digest(publish("first", &["--preview"]));
    assert!(!publish("first", &[]).status.success());
    cadence("1h");
    assert!(!publish("first", &["--approve", &a]).status.success());
    cadence("3h");
    std::fs::write(&file, "changed").unwrap();
    assert!(!publish("first", &["--approve", &a]).status.success());
    assert!(bus.state_get(KEY).await.unwrap().is_none());
    assert!(bus.state_get(&revision_key(1)).await.unwrap().is_none());
    let b = digest(publish("second", &["--preview"]));
    ok(&publish("second", &["--approve", &b]));
    std::fs::write(&file, "first").unwrap();
    assert!(!publish("first", &["--approve", &a]).status.success());
    let entry = bus.state_get(KEY).await.unwrap().unwrap();
    let mut doc = Runbook::parse(&entry.value).unwrap();
    assert_eq!(doc.author, "second");
    assert_eq!(doc.status_post_secs, Some(10800));
    assert_eq!(
        entry.value,
        bus.state_get(&revision_key(1))
            .await
            .unwrap()
            .unwrap()
            .value
    );

    // Interrupt the archive CAS with unrelated state traffic after the
    // active write. A restarted reader has no in-memory copy of revision 1.
    let previous = doc.clone();
    doc.revision = 2;
    doc.text.push_str(" recovered");
    doc.status_post_secs = Some(7200);
    let identity = bus.state_identity().await.unwrap();
    let value = doc.to_json();
    bus.runbook_cas(KEY, &value, entry.revision, identity)
        .await
        .unwrap();
    let key = revision_key(2);
    let pause = bus.pause_write_fixture(&key, 0);
    let (result, ()) = tokio::join!(bus.runbook_cas(&key, &value, 0, identity), async {
        pause.wait().await;
        bus.state_put("unrelated", "traffic").await.unwrap();
        pause.wait().await;
    });
    assert!(matches!(result, Err(hgl_ai_bus::BusError::Conflict { .. })));
    drop(bus);
    cadence("1h");
    let cfg = hgl_ai_config::Config::load(&hub.config).unwrap();
    let seat = Seat::new("controller").unwrap();
    let bus = Bus::connect_url(&hub.url, Some(hub.token())).await.unwrap();
    let served = load_controller_runbook(&bus, &seat, &cfg).await;
    assert_eq!(served.revision, 1);
    assert_eq!(served.status_post_secs, Some(10800));
    assert!(served.text.contains(previous.text.trim_end()));
    assert!(!served.text.contains(" recovered"));

    // The general and landing skills use the same two raw reads on takeover.
    // Only explicit absence permits checking the immediate predecessor.
    let active = || Runbook::parse(&ok(&hub.run(&["runbook", "show", "--json"]))).unwrap();
    let archive = |n: u64| hub.run(&["runbook", "show", "--revision", &n.to_string(), "--json"]);
    let pending = active();
    assert_eq!(pending, doc);
    let missing = archive(pending.revision);
    assert_eq!(missing.status.code(), Some(1));
    assert!(err(&missing).contains(&format!("no {key}")));
    let prior = Runbook::parse(&ok(&archive(pending.revision - 1))).unwrap();
    assert_eq!(prior, previous);
    assert_eq!(prior.revision, served.revision);
    assert_eq!(prior.status_post_secs, served.status_post_secs);

    let repair = || digest(hub.run(&["runbook", "repair", "--preview"]));
    let stale = repair();
    doc.text.push_str(" again");
    bus.state_put(KEY, &doc.to_json()).await.unwrap();
    let before = bus.state_last(KEY).await.unwrap().1;
    assert!(
        !hub.run(&["runbook", "repair", "--approve", &stale])
            .status
            .success()
    );
    assert!(!publish("first", &["--preview"]).status.success());
    assert!(bus.state_get(&revision_key(2)).await.unwrap().is_none());
    assert_eq!(load_controller_runbook(&bus, &seat, &cfg).await, served);
    ok(&hub.run(&["runbook", "repair", "--approve", &repair()]));
    let repaired = load_controller_runbook(&bus, &seat, &cfg).await;
    assert_eq!(repaired.revision, 2);
    assert_eq!(repaired.status_post_secs, Some(7200));
    assert!(repaired.text.contains(" recovered again"));
    let current = active();
    assert_eq!(current, doc);
    assert_eq!(
        Runbook::parse(&ok(&archive(current.revision))).unwrap(),
        current
    );
    assert_eq!(current.revision, repaired.revision);
    assert!(repaired.text.contains(current.text.trim_end()));
    assert_eq!(current.status_post_secs, repaired.status_post_secs);
    assert_eq!(before, bus.state_last(KEY).await.unwrap().1);
    for key in [KEY.to_owned(), revision_key(2)] {
        assert_eq!(
            bus.state_get(&key).await.unwrap().unwrap().value,
            doc.to_json()
        );
    }
    assert!(bus.state_get(&revision_key(3)).await.unwrap().is_none());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn runbook_guard_rejects_another_hub_with_identical_state() {
    let a = Hub::start("source-hub").unwrap();
    let b = Hub::start("other-hub").unwrap();
    ok(&a.run(&["init"]));
    ok(&b.run(&["init"]));
    let source = a.dir.0.join("source.md");
    std::fs::write(&source, "same source").unwrap();
    let publish = [
        "runbook",
        "publish",
        "--file",
        source.to_str().unwrap(),
        "--reason",
        "test",
        "--source",
        "merged",
        "--author",
        "operator",
    ];
    let reject_transfer = |args: &[&str]| {
        let preview = |h: &Hub| {
            let output = ok(&h.cmd(args).arg("--preview").output().unwrap());
            let v: serde_json::Value = serde_json::from_str(&output).unwrap();
            assert!(v["destination"].is_string());
            v
        };
        let mut left = preview(&a);
        let mut right = preview(&b);
        assert_ne!(left["destination"], right["destination"]);
        let digest = left["approval"].as_str().unwrap().to_owned();
        for v in [&mut left, &mut right] {
            v.as_object_mut().unwrap().remove("destination");
            v.as_object_mut().unwrap().remove("approval");
        }
        assert_eq!(left, right);
        let result = b.cmd(args).args(["--approve", &digest]).output().unwrap();
        assert_eq!(result.status.code(), Some(3), "{}", err(&result));
    };
    reject_transfer(&publish);
    let doc = Runbook {
        v: 1,
        revision: 1,
        author: "operator".into(),
        date: "20261215T000000Z".into(),
        source: "merged".into(),
        reason: "test".into(),
        text: "same source".into(),
        status_post_secs: Some(10800),
    };
    for h in [&a, &b] {
        let bus = Bus::connect_url(&h.url, Some(h.token())).await.unwrap();
        assert!(bus.state_get(KEY).await.unwrap().is_none());
        assert!(bus.state_get(&revision_key(1)).await.unwrap().is_none());
        bus.state_put(KEY, &doc.to_json()).await.unwrap();
    }
    reject_transfer(&["runbook", "repair"]);
    let bus = Bus::connect_url(&b.url, Some(b.token())).await.unwrap();
    assert!(bus.state_get(&revision_key(1)).await.unwrap().is_none());
    assert_eq!(
        bus.state_get(KEY).await.unwrap().unwrap().value,
        doc.to_json()
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn runbook_guard_refuses_replacement_after_final_read() {
    for key in [KEY.to_owned(), revision_key(1)] {
        let hub = Hub::start("replace-runbook").unwrap();
        ok(&hub.run(&["init"]));
        let bus = Bus::connect_url(&hub.url, Some(hub.token())).await.unwrap();
        let admin = async_nats::ConnectOptions::with_token(hub.token())
            .connect(&hub.url)
            .await
            .unwrap();
        let js = async_nats::jetstream::new(admin);
        let identity = bus.state_identity().await.unwrap();
        let rev = bus.state_put(KEY, "original").await.unwrap();
        let expected = if key == KEY { rev } else { 0 };
        let pause = bus.pause_write_fixture(&key, 0);
        let write = bus.runbook_cas(&key, "stale", expected, identity);
        let replace = async {
            pause.wait().await;
            js.delete_key_value(hgl_ai_proto::KV_STATE).await.unwrap();
            ok(&hub.run(&["init"]));
            assert_ne!(bus.state_identity().await.unwrap(), identity);
            assert_eq!(bus.state_put(KEY, "replacement").await.unwrap(), rev);
            // Reuse both the target revision and the stream tip sequence.
            bus.state_put("controller.runbook.fence", "fence")
                .await
                .unwrap();
            pause.wait().await;
        };
        let (result, ()) = tokio::join!(write, replace);
        assert!(
            matches!(result, Err(hgl_ai_bus::BusError::Conflict { .. })),
            "{result:?}"
        );
        assert_eq!(
            bus.state_get(KEY).await.unwrap().unwrap().value,
            "replacement"
        );
        assert!(bus.state_get(&revision_key(1)).await.unwrap().is_none());
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn runbook_guard_marker_does_not_replace_key_cas() {
    let hub = Hub::start("same-stream").unwrap();
    ok(&hub.run(&["init"]));
    let bus = Bus::connect_url(&hub.url, Some(hub.token())).await.unwrap();
    let identity = bus.state_identity().await.unwrap();
    let rev = bus.state_put(KEY, "original").await.unwrap();
    bus.state_put(KEY, "winner").await.unwrap();
    bus.state_put(&revision_key(1), "history").await.unwrap();
    for (key, expected) in [(KEY.to_owned(), rev), (revision_key(1), 0)] {
        assert!(matches!(
            bus.runbook_cas(&key, "stale", expected, identity).await,
            Err(hgl_ai_bus::BusError::Conflict { .. })
        ));
    }
    assert_eq!(bus.state_get(KEY).await.unwrap().unwrap().value, "winner");
    assert_eq!(
        bus.state_get(&revision_key(1))
            .await
            .unwrap()
            .unwrap()
            .value,
        "history"
    );
}
