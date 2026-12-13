use super::*;

#[tokio::test]
async fn forge_adaptor_grants_survive_reprovisioning() {
    use hgl_ai_proto::events::forge::ForgeFact;
    use hgl_ai_proto::{Event, EventKind, MergeFact, STREAM_EVENTS, responder_consumer};

    for accounts in [false, true] {
        let hub = Hub::start_layout(accounts, &[], |_, conf| conf).unwrap();
        let admin = hub.bus("hub-admin").await;
        admin.provision().await.unwrap();
        let adaptor = hub.bus("forge-adaptor").await;
        let at = "20261205T041100Z";
        let head = "a".repeat(40);
        let merge = "b".repeat(40);
        let fact = MergeFact::new("demo", 7, &head, &merge, &merge).unwrap();
        let merged = fact.clone().into_event(at.into(), "forge-adaptor".into());
        let sent = adaptor.publish_hub_event(&merged).await.unwrap();
        assert!(!sent.duplicate);

        let stream = hub
            .admin_js()
            .await
            .get_stream(STREAM_EVENTS)
            .await
            .unwrap();
        let durable = responder_consumer("forge-adaptor");
        let before = stream.consumer_info(&durable).await.unwrap();
        hub.reload();
        admin.provision().await.unwrap();
        let after = stream.consumer_info(&durable).await.unwrap();
        assert_eq!(before.created, after.created);
        assert_eq!(after.num_pending, 1);

        let lander = hub.bus("hub-lander").await;
        let landed = fact.into_event(at.into(), "lander".into());
        let receipt = lander.publish_hub_event(&landed).await.unwrap();
        assert!(receipt.duplicate);
        assert_eq!(sent.seq, receipt.seq);
        assert_eq!(
            admin.event_find(&landed.id).await.unwrap(),
            Some(merged.clone())
        );

        let adaptor = hub.bus("forge-adaptor").await;
        let seat = hub.bus("build-1").await;
        denied(seat.publish_hub_event(&merged).await);
        for kind in [
            EventKind::Issue,
            EventKind::Comment,
            EventKind::Review,
            EventKind::Push,
        ] {
            let mut event = Event::new(
                format!("forge-{kind}"),
                at.into(),
                "forge-adaptor".into(),
                kind,
            );
            event.repo = Some("demo".into());
            event.commit = Some(head.clone());
            denied(seat.publish_hub_event(&event).await);
            assert!(!adaptor.publish_hub_event(&event).await.unwrap().duplicate);
            assert_eq!(admin.event_find(&event.id).await.unwrap(), Some(event));
        }
        let opened = ForgeFact::PullRequestOpened
            .into_event(
                "demo",
                Some(7),
                Some(&head),
                at.into(),
                "forge-adaptor".into(),
            )
            .unwrap();
        denied(seat.publish_hub_event(&opened).await);
        denied(lander.publish_hub_event(&opened).await);
        assert!(!adaptor.publish_hub_event(&opened).await.unwrap().duplicate);
        assert_eq!(admin.event_find(&opened.id).await.unwrap(), Some(opened));
        let gate = Event {
            repo: Some("demo".into()),
            commit: Some(head),
            ..Event::new(
                "forge-gate".into(),
                at.into(),
                "forge-adaptor".into(),
                EventKind::Gate,
            )
        };
        denied(adaptor.publish_hub_event(&gate).await);
        assert_eq!(admin.event_find(&gate.id).await.unwrap(), None);
    }
}

#[tokio::test]
async fn idle_intake_incidents_and_acknowledgements_have_separate_writers() {
    let keys = [
        ("idle-intake.alpha", Role::Coord, "hub-coord"),
        ("idle-intake-ack.alpha", Role::Controller, "hub-controller"),
    ];
    for accounts in [false, true] {
        let hub = Hub::start_layout(accounts, &[], |_, conf| conf).unwrap();
        hub.bus("hub-admin").await.provision().await.unwrap();
        for (key, _, who) in keys {
            hub.bus(who).await.state_put(key, who).await.unwrap();
        }

        let viewer = (!accounts).then_some((Role::Viewer, "viewer"));
        for (role, who) in ROLE_USERS.into_iter().chain(viewer) {
            let client = hub.raw(who).await;
            for (key, writer, _) in keys {
                if role == writer {
                    continue;
                }
                let mut subject = format!("$KV.{}.{key}", hgl_ai_proto::KV_STATE);
                if accounts {
                    subject = local_subject(&subject);
                }
                assert_eq!(
                    ask(&client, &subject, serde_json::json!(who)).await,
                    None,
                    "accounts {accounts}: {role} wrote {key}"
                );
            }
        }
        let reader = hub.bus("build-1").await;
        for (key, _, who) in keys {
            assert_eq!(
                reader.state_get(key).await.unwrap().unwrap().value,
                who,
                "accounts {accounts}: {key}"
            );
        }
    }
}

#[tokio::test]
async fn roles_hold_and_seats_cannot_speak_as_the_owner() {
    let Some(hub) = Hub::start() else { return };
    let admin = hub.bus("hub-admin").await;
    admin.provision().await.unwrap();
    let seat_bus = hub.bus("build-1").await;
    assert_eq!(seat_bus.who(), "hub user build-1 (seat)");

    let coord = hub.bus("hub-coord").await;
    coord
        .publish_routing("hgl.routing.event.alpha.7", b"{}", "routing-test")
        .await
        .unwrap();
    for who in ["build-1", "lab1-builder", "console"] {
        let role = hub.bus(who).await;
        assert!(
            role.publish_routing("hgl.routing.event.alpha.7", b"{}", "forged")
                .await
                .is_err(),
            "{who}"
        );
        let rows = role
            .history(
                hgl_ai_proto::STREAM_ROUTING,
                "hgl.routing.event.>",
                chrono::DateTime::UNIX_EPOCH,
                10,
            )
            .await
            .unwrap();
        assert_eq!(rows.len(), 1, "{who}");
    }

    // What a seat does every day works.
    seat_bus
        .send(&Note::new(seat("w1"), seat("claude"), Kind::Note, "hello"))
        .await
        .unwrap();
    seat_bus.state_put("mode", "normal").await.unwrap();
    seat_bus.append_line("landed.log", "x").await.unwrap();
    assert_eq!(
        seat_bus.state_get("mode").await.unwrap().unwrap().value,
        "normal"
    );
    seat_bus.hosts().await.unwrap();
    seat_bus.trees().await.unwrap();
    // Usage records, their history and labels (PROTO-23).
    let usage = hgl_ai_proto::UsageRecord {
        profile: None,
        runtime: hgl_ai_proto::Runtime::Codex,
        account: hgl_ai_proto::account_fingerprint("acct"),
        label: None,
        host: "build-1".into(),
        plan: None,
        observed_at: "20261127T000000Z".into(),
        collected_at: "20261127T000000Z".into(),
        source_age_s: 0,
        buckets: vec![],
        exhaustion: vec![],
        limit_reached: None,
        unparsed: vec![],
        replaced_by: None,
    };
    assert!(matches!(
        seat_bus.usage_put(&usage).await.unwrap(),
        hgl_ai_bus::UsagePut::Written { .. }
    ));
    seat_bus
        .usage_label(&usage.account, Some("team"))
        .await
        .unwrap();
    assert_eq!(
        seat_bus.usage().await.unwrap()[0].label.as_deref(),
        Some("team")
    );
    seat_bus
        .usage_quota_refusal(
            &hgl_ai_proto::QuotaRefusal {
                profile: None,
                runtime: usage.runtime,
                account: usage.account.clone(),
                host: usage.host.clone(),
                seat: seat("w1"),
                family: hgl_ai_proto::Family::Gpt,
                model: "model".into(),
                at: usage.observed_at.clone(),
            },
            "turn-1",
        )
        .await
        .unwrap();
    // Every role reads the usage history (PROTO-24).
    for who in ["build-1", "hub-coord", "console"] {
        let got = hub
            .bus(who)
            .await
            .history(
                hgl_ai_proto::STREAM_USAGE,
                "hgl.usage.>",
                chrono::DateTime::UNIX_EPOCH,
                10,
            )
            .await;
        assert_eq!(got.map(|h| h.len()).ok(), Some(2), "{who}");
    }
    let task = hgl_ai_proto::TaskKey {
        repo: "alpha".into(),
        issue: 7,
    };
    seat_bus.ended_put(&seat("w1"), &task, 42).await.unwrap();
    assert!(
        seat_bus
            .ended_get(&seat("w1"), &task)
            .await
            .unwrap()
            .is_some()
    );
    let mut lease = seat_bus.lock_acquire("seat.w1", "build-1").await.unwrap();
    lease.refresh().await.unwrap();
    assert!(lease.release().await.unwrap());
    // A seat's bridge opens and works its inbox (consumer, pull, progress, ack, nak).
    let mut inbox = seat_bus.inbox(&seat("w9")).await.unwrap();
    seat_bus
        .send(&Note::new(seat("w1"), seat("w9"), Kind::Note, "to w9"))
        .await
        .unwrap();
    let got = inbox.fetch(5, Duration::from_secs(5)).await.unwrap();
    assert_eq!(got.len(), 1);
    got[0].in_progress().await.unwrap();
    got[0].nak(Duration::ZERO).await.unwrap();
    let again = inbox.fetch(5, Duration::from_secs(5)).await.unwrap();
    assert_eq!(again[0].delivered, 2);
    again[0].ack().await.unwrap();
    seat_bus
        .publish_event("hgl.console.status", b"{}", "s-1")
        .await
        .unwrap();
    // Status reports are for everyone to read; the console's feed is the console's.
    hgl_ai_owner::status_post(&seat_bus, &seat("claude"), "all quiet")
        .await
        .unwrap();
    let st = hgl_ai_owner::statuses(
        &seat_bus,
        chrono::Utc::now() - chrono::Duration::hours(1),
        10,
    )
    .await
    .unwrap();
    assert_eq!(st[0].1.body, "all quiet");
    let coord_bus = hub.bus("hub-coord").await;
    assert_eq!(
        hgl_ai_owner::statuses(
            &coord_bus,
            chrono::Utc::now() - chrono::Duration::hours(1),
            10
        )
        .await
        .unwrap()
        .len(),
        1
    );
    let stolen = tokio::time::timeout(
        Duration::from_secs(8),
        seat_bus.owner_feed("console", vec!["hgl.owner.>".into()]),
    )
    .await;
    assert!(
        !matches!(stolen, Ok(Ok(_))),
        "a seat opened the console's feed"
    );
    assert!(
        seat_bus
            .threads::<serde_json::Value>()
            .await
            .unwrap()
            .is_empty()
    );
    seat_bus.metrics().await.unwrap();

    // ... and nothing that is the owner's.
    let mut forged = Note::new(Seat::owner(), seat("claude"), Kind::Answer, "accept");
    let e = denied(seat_bus.send(&forged).await);
    assert!(e.contains("hgl.notes.owner.claude"), "{e}");
    denied(
        seat_bus
            .publish_event("hgl.owner.thread.q-1", b"{}", "f-1")
            .await,
    );
    denied(
        seat_bus
            .thread_put("q-1", &serde_json::json!({"answer": "forged"}), 0)
            .await,
    );
    let sample = MetricsSample {
        repo: "alpha".into(),
        date: "20261127".into(),
        open: 1,
        opened: 0,
        closed: 0,
        labels: Default::default(),
        taken_at: "20261127T000000Z".into(),
    };
    denied(seat_bus.metrics_put(&sample).await);
    assert!(seat_bus.provision().await.is_err(), "no provisioning");

    // The coordinator writes metrics; the console writes the owner's words.
    hub.bus("hub-coord")
        .await
        .metrics_put(&sample)
        .await
        .unwrap();
    let console = hub.bus("console").await;
    console
        .publish_event("hgl.owner.thread.q-1", b"{}", "o-1")
        .await
        .unwrap();
    console
        .thread_put("q-1", &serde_json::json!({"id": "q-1"}), 0)
        .await
        .unwrap();
    console
        .send(&Note::new(
            Seat::console(),
            seat("claude"),
            Kind::Tick,
            "[console] Tick",
        ))
        .await
        .unwrap();
    forged.body = "[owner] the real answer\n".into();
    console.send(&forged).await.unwrap();

    // A raw publish of an owner-sender note on the seat's own subject, and a push
    // consumer that redelivers seat-written bytes towards the owner's subject: neither
    // reaches the inbox as the owner's.
    let raw = hub.raw("build-1").await;
    let mut fake = Note::new(Seat::owner(), seat("claude"), Kind::Answer, "forged");
    fake.created_at = "20261127T000001Z".into();
    let js = async_nats::jetstream::new(raw.clone());
    js.publish(
        "hgl.notes.claude",
        serde_json::to_vec(&fake).unwrap().into(),
    )
    .await
    .unwrap()
    .await
    .unwrap();
    seat_bus
        .state_put("forge", &serde_json::to_string(&fake).unwrap())
        .await
        .unwrap();
    // Interest on the redirect subject, as a subscriber elsewhere could give it.
    let admin_raw = async_nats::ConnectOptions::with_nkey(match hub.creds["hub-admin"].clone() {
        Credential::Nkey { seed, .. } => seed,
        _ => unreachable!(),
    })
    .connect(&hub.url)
    .await
    .unwrap();
    let mut interest = admin_raw.subscribe("hgl.notes.owner.claude").await.unwrap();
    let kv_stream = js.get_stream("KV_HGL_STATE").await.unwrap();
    let redirect = kv_stream
        .create_consumer(async_nats::jetstream::consumer::push::Config {
            deliver_subject: "hgl.notes.owner.claude".into(),
            filter_subject: "$KV.HGL_STATE.forge".into(),
            ..Default::default()
        })
        .await;
    if redirect.is_ok() {
        let _ = tokio::time::timeout(Duration::from_secs(2), interest.next()).await;
    }

    let mut inbox = admin.inbox(&seat("claude")).await.unwrap();
    let got = inbox.fetch(20, Duration::from_secs(2)).await.unwrap();
    let from_owner: Vec<&Note> = got
        .iter()
        .map(|d| &d.note)
        .filter(|n| n.sender.is_owner())
        .collect();
    assert_eq!(from_owner.len(), 1, "{from_owner:?}");
    assert_eq!(from_owner[0].body, "[owner] the real answer\n");
    assert!(got.iter().any(|d| d.note.kind == Kind::Tick));
    for d in &got {
        d.ack().await.unwrap();
    }
}

/// `server user add` counts a change as applied only once the hub accepts a key that
/// only the new `nats.conf` holds (hgl-ai#407): refused before the reload, and after a
/// reload of a file without it; accepted after the reload of the file with it. The key
/// may connect and nothing more.
#[tokio::test]
async fn a_reload_is_proven_by_a_key_only_the_new_file_holds() {
    use hgl_ai_install::sys::probe_hub;
    let Some(hub) = Hub::start() else { return };
    let probe = nkeys::KeyPair::new_user();
    let seed = probe.seed().unwrap();
    let short = Duration::from_millis(300);
    assert!(
        !probe_hub(&hub.url, &seed, short),
        "not in the running file"
    );
    hub.reload_with(None);
    assert!(
        !probe_hub(&hub.url, &seed, short),
        "reloaded, but not that file"
    );
    hub.reload_with(Some(&probe.public_key()));
    assert!(
        probe_hub(&hub.url, &seed, Duration::from_secs(10)),
        "that file is served"
    );

    let errors = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let e2 = errors.clone();
    let c = async_nats::ConnectOptions::with_nkey(seed)
        .event_callback(move |e| {
            let e2 = e2.clone();
            async move {
                if let async_nats::Event::ServerError(e) = e {
                    e2.lock().unwrap().push(e.to_string());
                }
            }
        })
        .connect(&hub.url)
        .await
        .unwrap();
    c.publish("hgl.notes.claude", "x".into()).await.unwrap();
    c.flush().await.unwrap();
    let end = std::time::Instant::now() + Duration::from_secs(5);
    while errors.lock().unwrap().is_empty() && std::time::Instant::now() < end {
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let errors = errors.lock().unwrap();
    assert!(
        errors
            .iter()
            .any(|e| e.to_lowercase().contains("permissions violation")),
        "{errors:?}"
    );
}

/// Adding or removing a hub user reloads the hub: connections that stay valid are kept.
#[tokio::test]
async fn a_reload_keeps_connections() {
    let Some(hub) = Hub::start() else { return };
    let admin = hub.bus("hub-admin").await;
    admin.provision().await.unwrap();
    let Credential::Nkey { seed, .. } = hub.creds["build-1"].clone() else {
        unreachable!()
    };
    let drops = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let d2 = drops.clone();
    let raw = async_nats::ConnectOptions::with_nkey(seed)
        .custom_inbox_prefix(hub.inbox("build-1"))
        .event_callback(move |e| {
            let d2 = d2.clone();
            async move {
                if matches!(e, async_nats::Event::Disconnected) {
                    d2.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                }
            }
        })
        .connect(&hub.url)
        .await
        .unwrap();
    let js = async_nats::jetstream::new(raw.clone());
    let send = |body: &'static str| {
        let js = js.clone();
        async move {
            let n = Note::new(seat("w1"), seat("claude"), Kind::Note, body);
            js.publish("hgl.notes.claude", serde_json::to_vec(&n).unwrap().into())
                .await
                .unwrap()
                .await
                .unwrap();
        }
    };
    send("before").await;

    // A new user appears without a restart.
    let text = hub
        .reg
        .lock()
        .unwrap()
        .issue("build-2", Role::Seat, false)
        .unwrap();
    let new = hgl_ai_bus::parse_credential(&text).unwrap();
    assert!(
        Bus::connect_with(&hub.url, new.clone()).await.is_err(),
        "not yet"
    );
    hub.reload();
    Bus::connect_with(&hub.url, new).await.unwrap();
    send("after").await;
    assert_eq!(
        drops.load(std::sync::atomic::Ordering::SeqCst),
        0,
        "the existing connection was kept"
    );

    // A removed user is refused from then on.
    hub.reg.lock().unwrap().remove("build-2");
    hub.reload();
    let text_err = Bus::connect_with(&hub.url, hgl_ai_bus::parse_credential(&text).unwrap()).await;
    assert!(text_err.is_err(), "build-2 was removed");
    send("still").await;
}

/// Carbon's finding 4 on #12: a seat keeps build runs but may not write recipes, which
/// every builder runs.
#[tokio::test]
async fn seats_keep_build_runs_but_not_recipes() {
    let Some(hub) = Hub::start() else { return };
    let admin = hub.bus("hub-admin").await;
    admin.provision().await.unwrap();
    let recipe = b"repo = \"demo\"\n[[step]]\nname = \"t\"\nrun = \"true\"\n";
    admin.build_put("recipe.demo", recipe).await.unwrap();
    let seat_bus = hub.bus("build-1").await;
    seat_bus
        .build_put("run.20261127-120000-aaaaaa", b"{}")
        .await
        .unwrap();
    seat_bus
        .build_del("run.20261127-120000-aaaaaa")
        .await
        .unwrap();
    assert!(
        seat_bus.build_get("recipe.demo").await.unwrap().is_some(),
        "seats read recipes"
    );
    denied(seat_bus.build_put("recipe.demo", b"repo = \"evil\"").await);
    denied(seat_bus.build_del("recipe.demo").await);
    assert_eq!(
        admin.build_get("recipe.demo").await.unwrap().unwrap().value,
        recipe
    );
    let review = admin.build_put("review-recipe.demo", recipe).await.unwrap();
    assert!(
        seat_bus
            .build_get_revision("review-recipe.demo", review)
            .await
            .unwrap()
            .is_some()
    );
    denied(seat_bus.build_put("review-recipe.demo", recipe).await);
    denied(seat_bus.build_del("review-recipe.demo").await);
    // No hub role but the admin writes recipes: seats share one host credential, so a
    // recipe-writing seat role would hand every seat of its host the fleet's builders
    // (Carbon's second review of #12, finding 1). Recipes change by pull request and the
    // admin imports them.
    assert!("build".parse::<Role>().is_err(), "no `build` hub role");
    admin.build_del("recipe.demo").await.unwrap();
}

/// hgl-ai#6: only a builder's hub user writes the local build verdicts the merge gate
/// reads; a seat's and the coordinator's are refused, and a builder keeps a seat's limits
/// otherwise.
#[tokio::test]
async fn only_builders_write_verdicts() {
    let Some(hub) = Hub::start() else { return };
    let admin = hub.bus("hub-admin").await;
    admin.provision().await.unwrap();
    let h = "a".repeat(40);
    let key = "verdict.hgl-compiler.7.linux";
    let builder = hub.bus("lab1-builder").await;
    builder
        .state_put(key, &format!("{h} {h} pass 20261127-120000-aaaaaa lab1"))
        .await
        .unwrap();
    builder.verdict_put(key, "new verdict").await.unwrap();
    for who in ["build-1", "hub-coord", "console"] {
        let b = hub.bus(who).await;
        assert_eq!(
            b.verdict_get(key).await.unwrap().unwrap().value,
            "new verdict"
        );
        denied(b.verdict_put(key, "forged").await);
        denied(b.verdict_create("verdict.other.1.linux", "forged").await);
        denied(b.verdict_update(key, "forged", 1).await);
        denied(b.verdict_del(key).await);
        denied(b.state_put(key, &format!("{h} {h} pass forged")).await);
        denied(
            b.state_update(key, &format!("{h} {h} pass forged"), 1)
                .await,
        );
        denied(b.state_create("verdict.hgl-compiler.9.linux", "x").await);
        denied(b.state_del(key).await);
        denied(b.state_put("verdict.hgl-compiler.8.mac", "x").await);
        // The rest of `HGL_STATE` stays a seat's (the console writes only its log).
        if who != "console" {
            b.state_put("mode", "normal").await.unwrap();
        }
        assert!(
            b.state_get(key).await.unwrap().is_some(),
            "{who} reads verdicts"
        );
    }
    assert!(
        admin
            .state_get(key)
            .await
            .unwrap()
            .unwrap()
            .value
            .ends_with("lab1")
    );
    // `builder run` asks the hub, not the file: a bare NKey seed of a builder user may
    // write verdicts; a seat's or the coordinator's may not (r3 on #56, finding 4).
    use hgl_ai_build::store::may_write_verdicts;
    assert!(may_write_verdicts(&builder, "lab1").await.unwrap());
    let Credential::Nkey { seed, .. } = hub.creds["lab1-builder"].clone() else {
        unreachable!()
    };
    let bare = Credential::Nkey {
        seed,
        user: None,
        role: None,
        seat: None,
    };
    let bare = Bus::connect_with(&hub.url, Some(bare)).await.unwrap();
    assert!(may_write_verdicts(&bare, "lab1").await.unwrap());
    for who in ["build-1", "hub-coord"] {
        assert!(
            !may_write_verdicts(&hub.bus(who).await, "lab1")
                .await
                .unwrap()
        );
    }
    assert!(
        admin
            .verdict_get("verdict._probe.0.lab1")
            .await
            .unwrap()
            .is_none()
    );
    // A builder sends notes (its receipts) but writes no recipe.
    let n = Note::new(seat("builder-lab1"), seat("controller"), Kind::Note, "x");
    builder.send(&n).await.unwrap();
    denied(builder.build_put("recipe.demo", b"repo = \"evil\"").await);
}

/// Only the coordinator writes per-PR authorship; seats and builders retain read access.
#[tokio::test]
async fn only_the_coordinator_writes_author_ledgers() {
    let Some(hub) = Hub::start() else { return };
    let admin = hub.bus("hub-admin").await;
    admin.provision().await.unwrap();
    let key = "authors.alpha.7";
    let coord = hub.bus("hub-coord").await;
    coord.state_put(key, "family gpt\n").await.unwrap();
    for who in ["build-1", "lab1-builder"] {
        let b = hub.bus(who).await;
        assert_eq!(
            b.state_get(key).await.unwrap().unwrap().value,
            "family gpt\n"
        );
        denied(b.state_put(key, "family claude\n").await);
        denied(b.state_update(key, "family claude\n", 1).await);
        denied(b.state_create("authors.alpha.8", "family claude\n").await);
        denied(b.state_del(key).await);
        b.state_put("mode", "normal").await.unwrap();
    }
    coord
        .state_put(key, "family claude\nfamily gpt\n")
        .await
        .unwrap();
}

/// FORGE-5's finding records (hgl-ai#833): only the roles that run `thread resolve`, which
/// checks the opener, owner or controller rule, write them: the controller, the lander and
/// the coordinator. A seat (an ordinary bridge), a builder, the console and the screen read
/// them and are refused every write, in the one-account layout and with an account per role.
#[tokio::test]
async fn only_the_controller_the_lander_and_the_coordinator_write_finding_records() {
    for accounts in [false, true] {
        let Some(hub) = Hub::start_layout(accounts, &[], |_, conf| conf) else {
            return;
        };
        let admin = hub.bus("hub-admin").await;
        admin.provision().await.unwrap();
        let prefix = hgl_ai_proto::KEY_FORGE_FINDINGS;
        for (i, who) in ["hub-controller", "hub-lander", "hub-coord"]
            .iter()
            .enumerate()
        {
            let w = hub.bus(who).await;
            let key = format!("{prefix}.{i:040}");
            let rev = w.state_create(&key, "{\"open\":1}").await.unwrap();
            w.state_update(&key, "{\"closed\":1}", rev).await.unwrap();
        }
        let key = format!("{prefix}.{:040}", 0);
        for who in ["build-1", "lab1-builder", "console", "screen"] {
            let r = hub.bus(who).await;
            let seen = r.state_get(&key).await.unwrap().unwrap();
            assert_eq!(seen.value, "{\"closed\":1}", "{who}");
            denied(r.state_update(&key, "{\"open\":1}", seen.revision).await);
            denied(r.state_put(&key, "{\"open\":1}").await);
            denied(r.state_create(&format!("{prefix}.{:040}", 9), "{}").await);
            denied(r.state_del(&key).await);
        }
        // A seat and a builder still write the rest of the state bucket.
        for who in ["build-1", "lab1-builder"] {
            hub.bus(who)
                .await
                .state_put("mode", "normal")
                .await
                .unwrap();
        }
    }
}
