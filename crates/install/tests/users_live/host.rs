use super::*;
use hgl_ai_proto::host::{BUCKET, ORDERS, consumer, subject};

#[tokio::test]
async fn provisioned_hosts_are_isolated_and_order_publishers_are_separate() {
    let hub = Hub::accounts().unwrap();
    let admin = hub.bus("hub-admin").await;
    admin.provision().await.unwrap();
    for label in ["alpha", "beta"] {
        admin.provision_host(label).await.unwrap();
    }
    let (_, controller) = hub.js_of("hub-controller").await;
    let (_, coord) = hub.js_of("hub-coord").await;
    let (_, operator) = hub.js_of("operator").await;
    controller
        .publish(subject("beta", false), "install".into())
        .await
        .unwrap()
        .await
        .unwrap();
    operator
        .publish(subject("alpha", true), "restart".into())
        .await
        .unwrap()
        .await
        .unwrap();
    let (c, mut rx) = spy(&hub, "hub-controller").await;
    refuse_publishes(&c, &mut rx, "controller", &[subject("beta", true)]).await;
    let (c, mut rx) = spy(&hub, "hub-coord").await;
    refuse_publishes(
        &c,
        &mut rx,
        "coordinator",
        &[subject("beta", false), subject("beta", true)],
    )
    .await;
    let (c, mut rx) = spy(&hub, "operator").await;
    refuse_publishes(
        &c,
        &mut rx,
        "operator",
        &[
            subject("beta", false),
            local_subject(&format!("$KV.{BUCKET}.host.beta")),
            local_subject("$KV.HGL_STATE.probe"),
            "hgl.notes.example".into(),
        ],
    )
    .await;
    let (c, mut rx) = spy(&hub, "alpha-host").await;
    let denied = [
        format!("$JS.API.STREAM.MSG.GET.{ORDERS}"),
        format!("$JS.API.CONSUMER.CREATE.{ORDERS}"),
        format!("$JS.API.CONSUMER.INFO.{ORDERS}.host-beta"),
        format!("$JS.API.CONSUMER.MSG.NEXT.{ORDERS}.host-beta"),
        format!("$JS.ACK.{ORDERS}.host-beta.1.1.1.1.0"),
        format!("$KV.{BUCKET}.host.beta"),
        format!("$KV.{BUCKET}.host.beta.result.id"),
    ]
    .map(|s| local_subject(&s));
    refuse_publishes(&c, &mut rx, "alpha", &denied).await;
    for (label, expected) in [("alpha", "restart"), ("beta", "install")] {
        let (_, js) = hub.js_of(&format!("{label}-host")).await;
        let feed = js
            .get_consumer_from_stream(consumer(label), ORDERS)
            .await
            .unwrap();
        assert_eq!(
            feed.cached_info().config.ack_wait,
            hgl_ai_bus::INBOX_ACK_WAIT
        );
        let batch = pull(&feed, 1).await;
        assert_eq!(batch[0].payload, expected);
        batch[0].double_ack().await.unwrap();
        js.publish(
            local_subject(&format!("$KV.{BUCKET}.host.{label}")),
            "ready".into(),
        )
        .await
        .unwrap()
        .await
        .unwrap();
        for reader in [&controller, &operator, &coord] {
            assert_eq!(
                reader
                    .get_key_value(BUCKET)
                    .await
                    .unwrap()
                    .get(format!("host.{label}"))
                    .await
                    .unwrap()
                    .unwrap(),
                "ready"
            );
        }
    }
}

#[tokio::test]
async fn seat_writes_cannot_reach_orders_or_management_by_either_route() {
    let hub = Hub::accounts().unwrap();
    let admin = seeded(&hub).await;
    let (c, mut rx) = spy(&hub, "build-1").await;
    let js = jetstream::with_prefix(c.clone(), hgl_ai_proto::HUB_API_PREFIX);
    js.get_key_value(hgl_ai_proto::KV_STATE)
        .await
        .unwrap()
        .put("probe", "seat".into())
        .await
        .unwrap();
    let read = local_subject("$JS.API.DIRECT.GET.KV_HGL_STATE.$KV.HGL_STATE.probe");
    let targets = [
        subject("alpha", false),
        subject("alpha", true),
        format!("$KV.{BUCKET}.host.alpha"),
        format!("$KV.{BUCKET}.settings.alpha"),
    ];
    let mut denied = targets.to_vec();
    denied.extend(targets[2..].iter().map(|s| local_subject(s)));
    refuse_publishes(&c, &mut rx, "seat", &denied).await;
    for target in denied {
        c.publish_with_reply(read.clone(), target, "".into())
            .await
            .unwrap();
    }
    assert_eq!(c.request(read, "".into()).await.unwrap().payload, "seat");
    for target in targets {
        assert!(!stored(&admin, &target).await, "{target}");
    }
}

/// Negative controls on isolated fixtures. With the label restriction removed,
/// the same pull, acknowledgement and write really reach the other host.
#[tokio::test]
async fn host_isolation_depends_on_the_user_row() {
    let hub = Hub::start_layout(true, &[], |reg, conf| {
        let changed = conf
            .replace(".host-alpha", ".host-beta")
            .replace(".host.alpha", ".host.beta");
        assert!(
            !hgl_ai_install::users::audit(&changed, reg)
                .unwrap()
                .problems
                .is_empty()
        );
        changed
    })
    .unwrap();
    let admin = hub.bus("hub-admin").await;
    admin.provision().await.unwrap();
    admin.provision_host("beta").await.unwrap();
    let js = hub.admin_js().await;
    js.publish(subject("beta", false), "control".into())
        .await
        .unwrap()
        .await
        .unwrap();
    let (_, alpha) = hub.js_of("alpha-host").await;
    let feed = alpha
        .get_consumer_from_stream(consumer("beta"), ORDERS)
        .await
        .unwrap();
    let batch = pull(&feed, 1).await;
    assert_eq!(batch[0].payload, "control");
    batch[0].double_ack().await.unwrap();
    alpha
        .publish(
            local_subject(&format!("$KV.{BUCKET}.host.beta")),
            "control".into(),
        )
        .await
        .unwrap()
        .await
        .unwrap();
    assert!(stored(&js, &format!("$KV.{BUCKET}.host.beta")).await);
}

#[tokio::test]
async fn single_account_control_does_not_isolate_the_reply_route() {
    let hub = Hub::start().unwrap();
    let admin = seeded(&hub).await;
    let c = hub.raw("build-1").await;
    let js = jetstream::new(c.clone());
    js.get_key_value(hgl_ai_proto::KV_STATE)
        .await
        .unwrap()
        .put("probe", "control".into())
        .await
        .unwrap();
    let read = "$JS.API.DIRECT.GET.KV_HGL_STATE.$KV.HGL_STATE.probe";
    for target in [subject("alpha", false), format!("$KV.{BUCKET}.host.alpha")] {
        c.publish_with_reply(read, target.clone(), "".into())
            .await
            .unwrap();
        assert_eq!(c.request(read, "".into()).await.unwrap().payload, "control");
        assert!(stored(&admin, &target).await, "{target}");
    }
}

#[tokio::test]
async fn deploy_stops_and_confirms_an_alert_from_the_largest_legacy_cas() {
    use hgl_ai_proto::host::{DEPLOY_KEY, DEPLOY_SCHEDULE, DeployRecord, DeployState};
    let hub = Hub::accounts().unwrap();
    let admin = hub.bus("hub-admin").await;
    admin.provision().await.unwrap();
    let deploy = hub.bus("deploy_chief").await;
    let id = hgl_ai_proto::host::deploy_stop_id(0, hgl_ai_proto::host::DEPLOY_HISTORY_FULL);
    let mut record = DeployRecord {
        installed: Some("a".repeat(40)),
        last_round: "20261205T041100Z".into(),
        ..Default::default()
    };
    // Seed the old JSON via a real CAS. Verify its exact ceiling, including
    // the expected-revision header, independently of the new writer.
    let store = hub.admin_js().await.get_key_value(BUCKET).await.unwrap();
    let headers = b"NATS/1.0\r\nNats-Expected-Last-Subject-Sequence: 0\r\n\r\n";
    let max = hgl_ai_bus::MAX_VALUE_BYTES - headers.len();
    record.unconfirmed.insert("c".repeat(40));
    // Long reasons and few IDs defeat compaction based on the ID count.
    for i in 0..250 {
        record.failed.insert(format!("{i:040x}"), "x".repeat(4100));
    }
    let remaining = max - serde_json::to_vec(&record).unwrap().len();
    record
        .failed
        .values_mut()
        .next()
        .unwrap()
        .push_str(&"x".repeat(remaining));
    let mut legacy = serde_json::to_vec(&record).unwrap();
    assert_eq!(legacy.len(), max);
    legacy.push(b' ');
    assert!(
        store
            .update(DEPLOY_KEY, legacy.clone().into(), 0)
            .await
            .is_err()
    );
    legacy.pop();
    let rev = store.update(DEPLOY_KEY, legacy.into(), 0).await.unwrap();
    assert!(deploy.deploy_record().await.unwrap() == (Some(record.clone()), rev));

    record.state = DeployState::Broken;
    record.reason = Some("deploy history full, operator required".into());
    record.pending = Some(id.clone());
    assert!(serde_json::to_vec(&record).unwrap().len() > max);
    let rev = deploy.deploy_replace(&record, rev).await.unwrap();
    let raw = store.get(DEPLOY_KEY).await.unwrap().unwrap();
    assert!(raw.len() <= max - 19);
    assert!(serde_json::from_slice::<DeployRecord>(&raw).is_err());
    assert!(deploy.deploy_record().await.unwrap() == (Some(record.clone()), rev));
    let chief = seat("chief");
    let note = Note::new(
        seat(DEPLOY_SCHEDULE),
        chief.clone(),
        Kind::Note,
        "Hub deployment stopped",
    );
    deploy.send_deploy_alert(&note, &id).await.unwrap();
    assert!(deploy.deploy_alert_confirmed(&chief, &id).await.unwrap());
    record.pending = None;
    let rev = deploy.deploy_replace(&record, rev).await.unwrap();
    assert!(admin.deploy_record().await.unwrap() == (Some(record), rev));
}

#[tokio::test]
async fn deploy_has_one_record_one_tick_feed_and_one_note_recipient() {
    use hgl_ai_bus::DeployCheck;
    use hgl_ai_proto::{
        Event, EventKind, KV_HOSTS, LANDER_HEARTBEAT, TickEvent,
        host::{DEPLOY_KEY, DEPLOY_SCHEDULE},
    };
    use serde_json::json;
    let hub = Hub::accounts().unwrap();
    let admin = hub.bus("hub-admin").await;
    admin.provision().await.unwrap();
    let deploy = hub.bus("deploy_chief").await;
    let report = hgl_ai_proto::host::DeployRecord {
        installed: Some("a".repeat(40)),
        last_round: "20261205T041100Z".into(),
        ..Default::default()
    };
    assert_eq!(deploy.deploy_record().await.unwrap(), (None, 0));
    let rev = deploy.deploy_replace(&report, 0).await.unwrap();
    assert_eq!(
        deploy.deploy_record().await.unwrap(),
        (Some(report.clone()), rev)
    );
    assert!(matches!(
        deploy.deploy_replace(&report, 0).await,
        Err(BusError::Conflict { .. })
    ));
    assert_eq!(
        hub.bus("hub-coord").await.deploy_record().await.unwrap(),
        (Some(report), rev)
    );
    let mut event = Event::new(
        "tick-deploy-1".into(),
        "20261205T041100Z".into(),
        "scheduler".into(),
        EventKind::Tick,
    );
    event.tick = Some(TickEvent {
        schedule: DEPLOY_SCHEDULE.into(),
        seq: 1,
        due: "20261205T041000Z".into(),
        not_after: "20261205T041500Z".into(),
        manual: true,
    });
    hub.bus("scheduler")
        .await
        .publish_hub_event(&event)
        .await
        .unwrap();
    let (_, js) = hub.js_of("deploy_chief").await;
    let consumer = js
        .get_consumer_from_stream(
            hgl_ai_proto::responder_consumer(DEPLOY_SCHEDULE),
            hgl_ai_proto::STREAM_EVENTS,
        )
        .await
        .unwrap();
    let batch = pull(&consumer, 1).await;
    batch[0].double_ack().await.unwrap();
    let note = Note::new(
        seat(DEPLOY_SCHEDULE),
        seat("chief"),
        Kind::Note,
        "check refused",
    );
    let sha = "a".repeat(40);
    let chief = seat("chief");
    let mut inbox = admin.inbox(&chief).await.unwrap();
    let other_note = Note::new(seat("lab2"), seat("other"), Kind::Note, "unrelated");
    admin.send(&other_note).await.unwrap();
    assert!(!deploy.deploy_alert_confirmed(&chief, &sha).await.unwrap());
    let sent = deploy.send_deploy_alert(&note, &sha).await.unwrap();
    assert!(!sent.duplicate);
    assert!(deploy.deploy_alert_confirmed(&chief, &sha).await.unwrap());
    assert!(
        !deploy
            .deploy_alert_confirmed(&chief, &"b".repeat(40))
            .await
            .unwrap()
    );
    let received = inbox
        .fetch(1, std::time::Duration::from_secs(30))
        .await
        .unwrap()
        .pop()
        .unwrap();
    assert_eq!(received.note.body, note.body);
    received.ack().await.unwrap();
    hub.admin_js()
        .await
        .get_stream(hgl_ai_proto::STREAM_NOTES)
        .await
        .unwrap()
        .delete_message(sent.seq)
        .await
        .unwrap();
    assert!(!deploy.deploy_alert_confirmed(&chief, &sha).await.unwrap());
    let store = hub.admin_js().await.get_key_value(KV_HOSTS).await.unwrap();
    let builder = json!({
        "label":"lab", "pid":41, "running_commit":sha, "platform":"linux", "inbox":"builder-lab",
        "executor":"local", "reachable":true, "state":"active", "busy":1, "slots":1,
        "updated_at":"20261205T041100Z"
    });
    let bridge = json!({
        "host":"lab", "bridge":{"id":"0123456789abcdef.abcdef0123456789",
        "pid":1,"upgrading":false,"running_commit":sha}, "seats":[],
        "memcap_gb":64, "work_root_free_gb":64, "updated_at":"20261205T041100Z"
    });
    store
        .put("builder.lab", builder.to_string().into())
        .await
        .unwrap();
    store
        .put(
            "bridge.lab.0123456789abcdef.abcdef0123456789",
            bridge.to_string().into(),
        )
        .await
        .unwrap();
    let lane = hub.bus("lab1-builder").await;
    let ordinary = hub.bus("build-1").await;
    let signer = nkeys::KeyPair::new_service();
    assert!(
        hub.bus("build-1")
            .await
            .with_bridge_signer(&hub.seed("build-1"))
            .is_err()
    );
    let agent = hub
        .bus("build-1")
        .await
        .with_bridge_signer(&signer.seed().unwrap())
        .unwrap();
    assert_eq!(agent.nkey_public(), ordinary.nkey_public());
    let unrelated = hub.bus("lab2").await;
    let services = hgl_ai_config::HubDeploy {
        builder_key: lane.nkey_public().unwrap(),
        bridge_key: signer.public_key(),
        lander: true,
        slack: false,
    };
    let ready = || deploy.deploy_daemons("lab", &sha, 0, &services, DeployCheck::Verify);
    // Even fresh, correctly shaped records written by admin lack daemon proof.
    let mut no_lander = services.clone();
    no_lander.lander = false;
    assert!(
        !deploy
            .deploy_daemons("lab", &sha, 0, &no_lander, DeployCheck::Verify)
            .await
            .unwrap()
    );
    let mut lane_record = serde_json::from_value(builder).unwrap();
    let mut bridge_record = serde_json::from_value(bridge).unwrap();
    lane.builder_put(&lane_record).await.unwrap();
    ordinary.host_put(&bridge_record).await.unwrap();
    assert!(
        !deploy
            .deploy_daemons("lab", &sha, 0, &no_lander, DeployCheck::Verify)
            .await
            .unwrap()
    );
    let other = hub
        .bus("build-1")
        .await
        .with_bridge_signer(&nkeys::KeyPair::new_service().seed().unwrap())
        .unwrap();
    other.host_put(&bridge_record).await.unwrap();
    assert!(
        !deploy
            .deploy_daemons("lab", &sha, 0, &no_lander, DeployCheck::Verify)
            .await
            .unwrap()
    );
    // Bootstrap, replacement and restored build use the same protected pin.
    for commit in [sha.clone(), "b".repeat(40), sha.clone()] {
        lane_record.running_commit = Some(commit.clone());
        bridge_record.bridge.as_mut().unwrap().running_commit = Some(commit.clone());
        lane.builder_put(&lane_record).await.unwrap();
        agent.host_put(&bridge_record).await.unwrap();
        assert!(
            deploy
                .deploy_daemons("lab", &commit, 0, &no_lander, DeployCheck::Verify)
                .await
                .unwrap()
        );
    }
    assert!(!ready().await.unwrap());
    let now = chrono::Utc::now();
    for unhealthy in [
        json!({"running_commit":sha, "last_round": now, "errors":["hub"]}),
        json!({"running_commit":sha, "last_round": now - chrono::Duration::seconds(121), "errors":[]}),
        json!({"running_commit":sha, "errors":[]}),
        json!({"running_commit":sha, "last_round":now}),
        json!({"running_commit":sha, "last_round":null, "errors":[]}),
    ] {
        admin
            .state_put(LANDER_HEARTBEAT, &unhealthy.to_string())
            .await
            .unwrap();
        assert!(!ready().await.unwrap());
    }
    admin
        .state_put(
            LANDER_HEARTBEAT,
            &json!({"running_commit":sha, "last_round":now, "errors":[]}).to_string(),
        )
        .await
        .unwrap();
    assert!(ready().await.unwrap());
    let available = std::cell::Cell::new(true);
    let free = |builder, bridge| {
        assert_eq!((builder, bridge), (41, 1));
        available.get()
    };
    let baseline =
        || deploy.deploy_daemons("lab", &sha, 0, &services, DeployCheck::Baseline(&free));
    assert!(baseline().await.unwrap());
    lane_record.outgoing = Some(hgl_ai_proto::build::OutgoingBuilder { pid: 42, jobs: 1 });
    lane.builder_put(&lane_record).await.unwrap();
    assert!(ready().await.unwrap());
    assert!(!baseline().await.unwrap());
    lane_record.outgoing = None;
    lane.builder_put(&lane_record).await.unwrap();
    let mut sibling = lane_record.clone();
    sibling.label = "sibling".into();
    sibling.inbox = seat("builder-sibling");
    sibling.proxy = Some("lab".into());
    sibling.outgoing = Some(hgl_ai_proto::build::OutgoingBuilder { pid: 42, jobs: 1 });
    unrelated.builder_put(&sibling).await.unwrap();
    assert!(baseline().await.unwrap());
    lane.builder_put(&sibling).await.unwrap();
    assert!(!baseline().await.unwrap());
    assert!(ready().await.unwrap());
    sibling.proxy = None;
    sibling.outgoing = None;
    sibling.takeover_pending = true;
    lane.builder_put(&sibling).await.unwrap();
    assert!(!baseline().await.unwrap());
    sibling.takeover_pending = false;
    // The old process still advertises its busy lane before the new
    // process has published outgoing. Only the local slots know yet.
    lane.builder_put(&sibling).await.unwrap();
    available.set(false);
    assert!(!baseline().await.unwrap());
    assert!(ready().await.unwrap());
    available.set(true);
    lane_record.pid = Some(43);
    lane.builder_put(&lane_record).await.unwrap();
    assert!(!baseline().await.unwrap());
    assert!(ready().await.unwrap());
    lane_record.pid = Some(41);
    lane.builder_put(&lane_record).await.unwrap();
    assert!(baseline().await.unwrap());
    let mut outgoing = bridge_record.clone();
    let slot = outgoing.bridge.as_mut().unwrap();
    slot.id = "fedcba9876543210.0123456789abcdef".into();
    slot.running_commit = Some("b".repeat(40));
    slot.draining_since = Some("20261205T041100Z".into());
    agent.host_put(&outgoing).await.unwrap();
    assert!(ready().await.unwrap());
    assert!(!baseline().await.unwrap());
    agent.host_del(&outgoing.key()).await.unwrap();
    assert!(baseline().await.unwrap());
    unrelated.builder_put(&lane_record).await.unwrap();
    assert!(!ready().await.unwrap());
    lane.builder_put(&lane_record).await.unwrap();
    unrelated.host_put(&bridge_record).await.unwrap();
    assert!(!ready().await.unwrap());
    agent.host_put(&bridge_record).await.unwrap();
    assert!(ready().await.unwrap());
    assert!(
        !deploy
            .deploy_daemons("lab", &sha, i64::MAX, &services, DeployCheck::Verify)
            .await
            .unwrap()
    );
    let (c, mut rx) = spy(&hub, "alpha-host").await;
    refuse_publishes(
        &c,
        &mut rx,
        "host",
        &[
            local_subject(&format!("$KV.{BUCKET}.{DEPLOY_KEY}")),
            local_subject("$JS.API.CONSUMER.INFO.HGL_EVENTS.ev-hub-deploy"),
            "hgl.notes.chief".into(),
            "hgl.notes.deploy.chief".into(),
            local_subject("$JS.API.DIRECT.GET.HGL_NOTES.hgl.notes.deploy.chief"),
            local_subject("$JS.API.STREAM.MSG.GET.HGL_NOTES"),
        ],
    )
    .await;
    let (c, mut rx) = spy(&hub, "deploy_chief").await;
    refuse_publishes(
        &c,
        &mut rx,
        "deploy",
        &[
            local_subject(&format!("$KV.{BUCKET}.host.alpha")),
            local_subject("$JS.API.CONSUMER.INFO.HGL_ORDERS.host-alpha"),
            local_subject("$KV.HGL_STATE.main"),
            "hgl.notes.other".into(),
            "hgl.notes.chief".into(),
            "hgl.notes.deploy.other".into(),
            local_subject("$JS.API.STREAM.MSG.GET.HGL_NOTES"),
            local_subject("$JS.API.DIRECT.GET.HGL_NOTES"),
            local_subject("$JS.API.DIRECT.GET.HGL_NOTES.hgl.notes.other"),
            local_subject("$JS.API.DIRECT.GET.HGL_NOTES.hgl.notes.deploy.other"),
            local_subject("$JS.API.CONSUMER.MSG.NEXT.HGL_NOTES.chief"),
        ],
    )
    .await;
}
