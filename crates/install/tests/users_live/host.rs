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
async fn deploy_has_one_record_one_tick_feed_and_one_note_recipient() {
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
    assert!(
        !deploy
            .send_with_id(&note, "deploy/fixture")
            .await
            .unwrap()
            .duplicate
    );
    assert!(
        deploy
            .send_with_id(&note, "deploy/fixture")
            .await
            .unwrap()
            .duplicate
    );
    let sha = "a".repeat(40);
    let store = hub.admin_js().await.get_key_value(KV_HOSTS).await.unwrap();
    let builder = json!({
        "label":"lab", "running_commit":sha, "platform":"linux", "inbox":"builder-lab",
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
    assert!(!deploy.deploy_daemons("lab", &sha, 0, true).await.unwrap());
    admin
        .state_put(LANDER_HEARTBEAT, &json!({"running_commit":sha}).to_string())
        .await
        .unwrap();
    assert!(deploy.deploy_daemons("lab", &sha, 0, true).await.unwrap());
    assert!(
        !deploy
            .deploy_daemons("lab", &sha, i64::MAX, true)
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
        ],
    )
    .await;
}
