use super::*;

async fn provision_is_idempotent_and_corrects_settings(layout: Layout) {
    let Some(hub) = Hub::start(layout) else {
        return;
    };
    let js = hub.raw().await;
    // A stream that exists with the wrong retention is brought to §3.
    js.create_stream(jetstream::stream::Config {
        name: "HGL_NOTES".into(),
        subjects: vec!["hgl.notes.>".into()],
        max_age: Duration::from_secs(3600),
        ..Default::default()
    })
    .await
    .unwrap();
    let bus = hub.as_role(HubRole::Admin).await;
    bus.provision().await.unwrap();
    bus.provision().await.unwrap();

    let info = js
        .get_stream("HGL_NOTES")
        .await
        .unwrap()
        .cached_info()
        .clone();
    assert_eq!(info.config.max_age, Duration::from_secs(14 * 86_400));
    assert_eq!(info.config.duplicate_window, Duration::from_secs(86_400));
    assert_eq!(info.config.storage, jetstream::stream::StorageType::File);
    assert_eq!(info.config.subjects, vec!["hgl.notes.>".to_string()]);

    let routing = js
        .get_stream("HGL_ROUTING")
        .await
        .unwrap()
        .cached_info()
        .config
        .clone();
    assert_eq!(routing.max_age, Duration::from_secs(30 * 86_400));

    let kv = |b: &'static str| {
        let js = js.clone();
        async move {
            js.get_stream(format!("KV_{b}"))
                .await
                .unwrap()
                .cached_info()
                .config
                .clone()
        }
    };
    let state = kv("HGL_STATE").await;
    assert_eq!(
        (state.max_messages_per_subject, state.storage),
        (5, jetstream::stream::StorageType::File)
    );
    let verdicts = kv("HGL_VERDICTS").await;
    assert_eq!(
        (
            verdicts.max_messages_per_subject,
            verdicts.storage,
            verdicts.max_age
        ),
        (5, jetstream::stream::StorageType::File, Duration::ZERO)
    );
    let hosts = kv("HGL_HOSTS").await;
    assert_eq!(hosts.storage, jetstream::stream::StorageType::Memory);
    assert_eq!(hosts.max_age, Duration::from_secs(120));
    let trees = kv("HGL_TREES").await;
    assert_eq!(
        (trees.max_messages_per_subject, trees.storage),
        (1, jetstream::stream::StorageType::File)
    );
    let locks = kv("HGL_LOCKS").await;
    assert_eq!(
        (locks.max_messages_per_subject, locks.storage, locks.max_age),
        (
            1,
            jetstream::stream::StorageType::File,
            Duration::from_secs(5 * 60)
        )
    );
    let ended = kv("HGL_ENDED").await;
    assert_eq!(
        (ended.max_messages_per_subject, ended.storage, ended.max_age),
        (
            1,
            jetstream::stream::StorageType::File,
            Duration::from_secs(15 * 86_400)
        )
    );
}

async fn connect_with_config_reads_the_token_file(layout: Layout) {
    let Some(hub) = Hub::start(layout) else {
        return;
    };
    let dir = tempfile::tempdir().unwrap();
    let token_file = dir.path().join("hub.token");
    std::fs::write(&token_file, &hub.credentials[&HubRole::Seat]).unwrap();
    let mut cfg = hgl_ai_config::Config::new("test-host");
    cfg.hub.url = hub.url.clone();
    cfg.hub.token_file = token_file.display().to_string();
    let bus = Bus::connect(&cfg).await.unwrap();
    hub.ready().await;
    bus.state_put("config", "connected").await.unwrap();
    assert_eq!(bus.url(), hub.url);

    cfg.hub.token_file = dir.path().join("missing").display().to_string();
    assert!(matches!(
        Bus::connect(&cfg).await,
        Err(BusError::Token { .. })
    ));
}

async fn invalid_coordinator_keeps_ordinary_intake_connected(layout: Layout) {
    let Some(hub) = Hub::start(layout) else {
        return;
    };
    let sender = hub.ready().await;
    let token_file = hub.dir().join("hub.token");
    std::fs::write(&token_file, &hub.credentials[&HubRole::Seat]).unwrap();
    let mut cfg = hgl_ai_config::Config::new("worker");
    cfg.hub.url.clone_from(&hub.url);
    cfg.hub.token_file = token_file.display().to_string();
    cfg.github.coord_seat = "bad seat".into();
    cfg.github.repos = vec!["demo".into()];
    cfg.github.review_pools.insert(
        "demo".into(),
        hgl_ai_config::ReviewPool {
            seats: vec![seat("reviewer")],
            ..Default::default()
        },
    );
    assert!(cfg.github.routes_notes("demo"));
    let bus = Bus::connect(&cfg).await.unwrap();
    assert!(bus.coord_seat().is_none());
    let controller = cfg.controller().unwrap();
    let mut inbox = bus.inbox(&controller).await.unwrap();
    let mut ready = note("worker", controller.as_str(), "Ready: demo#1");
    ready.repo = Some("demo".into());
    ready.issue = 1;
    let id = ready.msg_id();
    let seq = sender.send(&ready).await.unwrap().seq;
    let delivery = inbox.fetch(1, Duration::MAX).await.unwrap().pop().unwrap();
    assert_eq!((delivery.seq, &delivery.note), (seq, &ready));
    delivery.ack().await.unwrap();
    assert_eq!(
        bus.retained_note_on(&controller.subject(), seq, &id)
            .await
            .unwrap()
            .unwrap()
            .seq,
        seq
    );
}

async fn refused_or_absent_hub_is_unreachable(layout: Layout) {
    let Some(hub) = Hub::start(layout) else {
        return;
    };
    let wrong = Bus::connect_url(&hub.url, Some("wrong".into())).await;
    assert!(
        matches!(wrong, Err(BusError::Unreachable { .. })),
        "wrong token"
    );
    let none = Bus::connect_url(&hub.url, None).await;
    assert!(
        matches!(none, Err(BusError::Unreachable { .. })),
        "no token"
    );
    let port = TcpListener::bind("127.0.0.1:0")
        .and_then(|l| l.local_addr())
        .unwrap()
        .port();
    let closed = Bus::connect_url(&format!("nats://127.0.0.1:{port}"), None).await;
    assert!(
        matches!(closed, Err(BusError::Unreachable { .. })),
        "nothing listening"
    );
}

async fn unprovisioned_hub_says_to_run_init(layout: Layout) {
    let Some(hub) = Hub::start(layout) else {
        return;
    };
    let bus = hub.bus().await;
    let hint = |r: Result<(), BusError>| {
        let e = r.unwrap_err().to_string();
        assert!(e.contains("hgl-ai init"), "{e}");
    };
    hint(bus.send(&note("w1", "claude", "x")).await.map(|_| ()));
    hint(bus.inbox(&seat("claude")).await.map(|_| ()));
    hint(bus.state_get("prs").await.map(|_| ()));
    hint(bus.hosts().await.map(|_| ()));
}

live_cases! { shared_token: Token, single_account: Users, role_accounts: Accounts; {
    provision_is_idempotent_and_corrects_settings,
    connect_with_config_reads_the_token_file,
    invalid_coordinator_keeps_ordinary_intake_connected,
    refused_or_absent_hub_is_unreachable,
    unprovisioned_hub_says_to_run_init,
} }
