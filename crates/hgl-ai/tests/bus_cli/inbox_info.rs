use hgl_ai_config::{Binding, SeatConfig};
use hgl_ai_proto::{Kind, Note, STREAM_NOTES, Tier};

use super::*;

fn configured_seat(seat: Seat) -> SeatConfig {
    SeatConfig {
        name: seat,
        role: Role::Implementor,
        binding: Binding {
            runtime: Runtime::Codex,
            profile: None,
            family: None,
            tier: Some(Tier::Fast),
            model: None,
            effort: None,
        },
        cost: None,
        qualities: Vec::new(),
        fallback: Vec::new(),
        memcap_gb: None,
        headless: false,
    }
}

#[derive(Debug, PartialEq, Eq)]
struct ConsumerState {
    config: async_nats::jetstream::consumer::Config,
    ack_stream: u64,
    ack_consumer: u64,
    delivered: u64,
    ack_pending: usize,
    pending: u64,
}

async fn consumer_state(hub: &Hub, consumer: &str) -> ConsumerState {
    let client = async_nats::ConnectOptions::with_token(hub.token())
        .connect(&hub.url)
        .await
        .unwrap();
    let js = async_nats::jetstream::new(client);
    let info = js
        .get_stream(STREAM_NOTES)
        .await
        .unwrap()
        .consumer_info(consumer)
        .await
        .unwrap();
    ConsumerState {
        config: info.config,
        ack_stream: info.ack_floor.stream_sequence,
        ack_consumer: info.ack_floor.consumer_sequence,
        delivered: info.delivered.stream_sequence,
        ack_pending: info.num_ack_pending,
        pending: info.num_pending,
    }
}

#[test]
fn inbox_info_verifies_b2c_filters_without_changing_consumer_state() {
    let Some(hub) = Hub::start("inbox-info") else {
        return;
    };
    ok(&hub.run(&["init"]));
    let w1 = Seat::new("w1").unwrap();
    let w9 = Seat::new("w9").unwrap();
    let controller = Seat::new("tier-two").unwrap();
    let mut cfg = hgl_ai_config::Config::load(&hub.config).unwrap();
    for seat in [w1.clone(), w9.clone()] {
        cfg.seats.push(configured_seat(seat));
    }
    cfg.github.controller = controller.to_string();
    cfg.github.screen_intake = Some(Seat::screen());
    cfg.save(&hub.config).unwrap();

    let rt = tokio::runtime::Runtime::new().unwrap();
    let (w1_before, screen_before) = rt.block_on(async {
        let bus = hgl_ai_bus::Bus::connect_url(&hub.url, Some(hub.token()))
            .await
            .unwrap();
        let mut w1_inbox = bus.inbox(&w1).await.unwrap();
        bus.send(&Note::new(
            Seat::new("w2").unwrap(),
            w1.clone(),
            Kind::Note,
            "set the seat ack floor",
        ))
        .await
        .unwrap();
        for delivery in w1_inbox.fetch(1, Duration::from_secs(2)).await.unwrap() {
            delivery.ack().await.unwrap();
        }
        drop(w1_inbox);

        let client = async_nats::ConnectOptions::with_token(hub.token())
            .connect(&hub.url)
            .await
            .unwrap();
        let js = async_nats::jetstream::new(client);
        let stream = js.get_stream(STREAM_NOTES).await.unwrap();
        stream
            .create_consumer(async_nats::jetstream::consumer::pull::Config {
                durable_name: Some(w1.consumer()),
                deliver_policy: async_nats::jetstream::consumer::DeliverPolicy::All,
                ack_policy: async_nats::jetstream::consumer::AckPolicy::Explicit,
                filter_subjects: vec![
                    w1.subject(),
                    w1.owner_subject(),
                    w1.screen_subject(),
                    Seat::broadcast().subject(),
                ],
                ..Default::default()
            })
            .await
            .unwrap();

        bus.provision_screen_inbox(Some(&controller)).await.unwrap();
        bus.send(&Note::new(
            Seat::new("w2").unwrap(),
            controller.clone(),
            Kind::Note,
            "set the screen ack floor",
        ))
        .await
        .unwrap();
        let mut screen = bus.shadow_inbox(&controller).await.unwrap();
        for delivery in screen.fetch(1, Duration::from_secs(2)).await.unwrap() {
            delivery.ack().await.unwrap();
        }
        (
            consumer_state(&hub, &w1.consumer()).await,
            consumer_state(&hub, &Seat::screen().consumer()).await,
        )
    });
    assert_ne!(w1_before.ack_stream, 0);
    assert_ne!(screen_before.ack_stream, 0);

    let legacy = hub.run(&["--json", "note", "inbox-info"]);
    assert_eq!(legacy.status.code(), Some(3), "{}", err(&legacy));
    let rows: Vec<serde_json::Value> = serde_json::from_str(&out(&legacy)).unwrap();
    assert_eq!(rows.len(), 3);
    let missing_row = rows.iter().find(|row| row["seat"] == "w9").unwrap();
    assert_eq!(missing_row["consumer"], "inbox-w9");
    assert_eq!(missing_row["missing"], true);
    assert_eq!(missing_row["ready"], false);
    assert_eq!(missing_row["ack_floor"], serde_json::Value::Null);
    assert_eq!(missing_row["max_ack_pending"], serde_json::Value::Null);
    assert_eq!(
        missing_row["missing_b2c_subjects"],
        serde_json::json!([w9.builder_subject(), w9.build_recovery_subject()])
    );
    let seat_row = rows.iter().find(|row| row["seat"] == "w1").unwrap();
    assert_eq!(seat_row["consumer"], "inbox-w1");
    assert_eq!(seat_row["missing"], false);
    assert_eq!(
        seat_row["max_ack_pending"],
        w1_before.config.max_ack_pending
    );
    assert_eq!(seat_row["ack_floor"], w1_before.ack_stream);
    assert_eq!(seat_row["shadow_start"], serde_json::Value::Null);
    assert_eq!(seat_row["b2c_present"], false);
    assert_eq!(seat_row["ready"], false);
    assert_eq!(
        seat_row["missing_b2c_subjects"],
        serde_json::json!([w1.builder_subject(), w1.build_recovery_subject()])
    );
    let screen_row = rows.iter().find(|row| row["seat"] == "screen").unwrap();
    assert_eq!(screen_row["controller"], "tier-two");
    assert_eq!(screen_row["missing"], false);
    assert_eq!(screen_row["max_ack_pending"], 1);
    assert_eq!(screen_row["ack_floor"], screen_before.ack_stream);
    assert_eq!(
        screen_row["shadow_start"].as_u64(),
        screen_before
            .config
            .metadata
            .get("hgl-shadow-after")
            .map(|start| start.parse().unwrap())
    );
    assert_eq!(screen_row["b2c_present"], true);
    assert_eq!(screen_row["ready"], true);
    let filters: Vec<_> = screen_row["filter_subjects"]
        .as_array()
        .unwrap()
        .iter()
        .map(|subject| subject.as_str().unwrap())
        .collect();
    assert!(filters.contains(&controller.builder_subject().as_str()));
    assert!(filters.contains(&controller.build_recovery_subject().as_str()));

    let text = hub.run(&["note", "inbox-info", "w1"]);
    assert_eq!(text.status.code(), Some(3));
    assert!(out(&text).contains("ack_floor="), "{}", out(&text));
    assert!(out(&text).contains("b2c=false ready=false"));
    assert!(out(&text).contains(&w1.builder_subject()));
    let missing_text = hub.run(&["note", "inbox-info", "w9"]);
    assert_eq!(missing_text.status.code(), Some(3));
    assert!(out(&missing_text).contains("inbox-w9"));
    assert!(out(&missing_text).contains("missing=true"));
    ok(&hub.run(&["note", "inbox-info", "screen"]));

    rt.block_on(async {
        assert_eq!(consumer_state(&hub, &w1.consumer()).await, w1_before);
        assert_eq!(
            consumer_state(&hub, &Seat::screen().consumer()).await,
            screen_before
        );
        let bus = hgl_ai_bus::Bus::connect_url(&hub.url, Some(hub.token()))
            .await
            .unwrap();
        assert!(matches!(
            bus.inbox_info(&w9).await,
            Err(hgl_ai_bus::BusError::ConsumerNotFound(_))
        ));
        drop(bus.inbox(&w1).await.unwrap());
        drop(bus.inbox(&w9).await.unwrap());
    });

    let upgraded: Vec<serde_json::Value> =
        serde_json::from_str(&ok(&hub.run(&["--json", "note", "inbox-info"]))).unwrap();
    assert!(upgraded.iter().all(|row| row["ready"] == true));
    let upgraded_seat = upgraded.iter().find(|row| row["seat"] == "w1").unwrap();
    assert_eq!(upgraded_seat["ack_floor"], w1_before.ack_stream);
    assert_eq!(upgraded_seat["b2c_present"], true);
    rt.block_on(async {
        let after = consumer_state(&hub, &w1.consumer()).await;
        assert_eq!(after.ack_stream, w1_before.ack_stream);
        assert_eq!(after.ack_consumer, w1_before.ack_consumer);
        assert_eq!(after.delivered, w1_before.delivered);
        assert_eq!(after.ack_pending, w1_before.ack_pending);
        assert_eq!(after.pending, w1_before.pending);
        assert_eq!(
            consumer_state(&hub, &Seat::screen().consumer()).await,
            screen_before
        );
    });

    ok(&hub.run(&[
        "note",
        "send",
        "--from",
        "w2",
        "--to",
        "w1",
        "--kind",
        "note",
        "--body",
        "reopen the durable",
    ]));
    let reopened = hub
        .cmd(&["note", "wait", "w1", "--timeout", "5s"])
        .env("HGL_AI_LOG", "warn,hgl_ai_bus::inbox=info")
        .output()
        .unwrap();
    ok(&reopened);
    let log = err(&reopened);
    assert_eq!(log.matches("updated durable consumer in place").count(), 1);
    for expected in [
        "inbox-w1",
        "ack_floor",
        "shadow_start",
        "None",
        "filter_subjects",
        "hgl.notes.builder.w1",
        "hgl.notes.build-recovery.w1",
    ] {
        assert!(log.contains(expected), "missing {expected:?}: {log}");
    }
}

#[test]
fn inbox_info_admin_override_works_with_single_user_intake() {
    for accounts in [false, true] {
        let mut registry = Registry::default();
        let admin = registry.issue("test-admin", HubRole::Admin, false).unwrap();
        let seat = registry.issue("test-seat", HubRole::Seat, false).unwrap();
        let auth = if accounts {
            Auth::Accounts(&registry)
        } else {
            Auth::Users(&registry)
        };
        let Some(hub) = Hub::start_conf("inbox-info-single-user", &seat, |dir| {
            let store = dir.join("store");
            std::fs::create_dir_all(&store).unwrap();
            render_conf("127.0.0.1", 0, &store, &auth)
        }) else {
            return;
        };
        let admin_cred = hub.dir.0.join("admin.cred");
        std::fs::write(&admin_cred, &admin).unwrap();
        ok(&hub
            .cmd(&["init"])
            .env("HGL_AI_HUB_CREDENTIAL", &admin_cred)
            .output()
            .unwrap());

        let w1 = Seat::new("w1").unwrap();
        let rt = tokio::runtime::Runtime::new().unwrap();
        rt.block_on(async {
            let bus = Bus::connect_with(&hub.url, parse_credential(&admin).unwrap())
                .await
                .unwrap();
            drop(bus.inbox(&w1).await.unwrap());
        });
        let mut cfg = hgl_ai_config::Config::load(&hub.config).unwrap();
        cfg.seats.push(configured_seat(w1.clone()));
        cfg.github.repos = vec!["sample".into()];
        cfg.github.note_authors = vec!["fleet".into()];
        cfg.single_user = Some(hgl_ai_config::SingleUser {
            fleet_bot: "fleet".into(),
            ..Default::default()
        });
        cfg.save(&hub.config).unwrap();

        let inspected = hub
            .cmd(&["--json", "note", "inbox-info", "w1"])
            .env("HGL_AI_HUB_CREDENTIAL", &admin_cred)
            .output()
            .unwrap();
        let rows: Vec<serde_json::Value> = serde_json::from_str(&ok(&inspected)).unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0]["consumer"], "inbox-w1");
        assert_eq!(rows[0]["missing"], false);
        assert_eq!(rows[0]["ready"], true);

        let ordinary_admin = hub
            .cmd(&["note", "peek", "w1"])
            .env("HGL_AI_HUB_CREDENTIAL", &admin_cred)
            .output()
            .unwrap();
        assert_eq!(ordinary_admin.status.code(), Some(1));
        assert!(
            err(&ordinary_admin).contains("single-user intake requires a role-specific hub NKey"),
            "{}",
            err(&ordinary_admin)
        );

        let host = hub.run(&["note", "inbox-info", "w1"]);
        if accounts {
            ok(&host);
        } else {
            assert_eq!(host.status.code(), Some(1));
            assert!(
                err(&host).contains("single-user intake requires a role-account hub"),
                "{}",
                err(&host)
            );
        }
    }
}
