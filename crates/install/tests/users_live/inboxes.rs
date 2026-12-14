use super::*;

/// Every hub user subscribes to its own inbox prefix only (hgl-ai#111): no seat, builder,
/// coordinator, Slack adapter or console sees another user's JetStream and KV replies,
/// such as the console's reads of its sessions, or a seat's of the notes.
#[tokio::test]
async fn no_user_sees_another_users_replies() {
    let Some(hub) = Hub::start() else { return };
    let admin = hub.bus("hub-admin").await;
    admin.provision().await.unwrap();
    let console = hub.bus("console").await;
    console
        .console_put("session.x", &serde_json::json!({"csrf": SECRET}))
        .await
        .unwrap();
    let seat_bus = hub.bus("build-1").await;
    seat_bus.state_put("mode", SECRET).await.unwrap();

    let mut spies = Vec::new();
    for who in [
        "build-1",
        "lab2",
        "hub-coord",
        "lab1-builder",
        "hub-slack",
        "console",
    ] {
        let (c, mut rx) = spy(&hub, who).await;
        let mut wild = vec!["_INBOX.>".to_string(), ">".into(), "_INBOX.*.>".into()];
        for victim in ["console", "build-1"] {
            if victim != who {
                wild.push(format!("{}.>", hub.inbox(victim)));
            }
        }
        let mut subs = Vec::new();
        for w in &wild {
            subs.push(c.subscribe(w.clone()).await.unwrap());
        }
        c.flush().await.unwrap();
        let got = refusals(&mut rx, wild.len()).await;
        for w in &wild {
            assert!(
                got.iter().any(|e| e.contains(&format!("\"{w}\""))),
                "{who} may subscribe to {w}: {got:?}"
            );
        }
        spies.push((who, c, subs));
    }

    // The console reads its sessions, a seat its state; nobody else sees the replies.
    for _ in 0..3 {
        let s: Option<serde_json::Value> = console.console_get("session.x").await.unwrap();
        assert!(s.unwrap().to_string().contains(SECRET));
        console
            .console_list::<serde_json::Value>("session.")
            .await
            .unwrap();
        let m = seat_bus.state_get("mode").await.unwrap().unwrap();
        assert_eq!(m.value, SECRET);
    }
    for (who, c, subs) in spies {
        // A round trip on this connection follows all the reads above.
        // Closing the receivers still leaves any queued replies to inspect.
        let probe = if who == "hub-slack" {
            "$JS.API.STREAM.INFO.KV_HGL_SLACK"
        } else {
            "$JS.API.INFO"
        };
        let r = c.request(probe, "".into()).await.unwrap();
        assert!(
            !String::from_utf8_lossy(&r.payload).contains("\"error\""),
            "{who}: {:?}",
            r.payload
        );
        for mut sub in subs {
            sub.unsubscribe().await.unwrap();
            assert!(sub.next().await.is_none(), "{who} saw a reply");
        }
    }

    // A seat's direct publish to the console's inbox is refused. JetStream replies and
    // consumer deliver subjects are not checked until hgl-ai#141.
    let c = hub.raw("console").await;
    let into = format!("{}.forged", hub.inbox("console"));
    let mut own = c.subscribe(into.clone()).await.unwrap();
    c.flush().await.unwrap();
    let (s, mut rx) = spy(&hub, "build-1").await;
    s.publish(into.clone(), "forged".into()).await.unwrap();
    s.flush().await.unwrap();
    let got = refusals(&mut rx, 1).await;
    assert!(got.iter().any(|e| e.contains(&into)), "{got:?}");
    c.request("$JS.API.INFO", "".into()).await.unwrap();
    own.unsubscribe().await.unwrap();
    assert!(own.next().await.is_none(), "the forged reply arrived");

    // A client on the shared `_INBOX` (one that predates this) gets no replies.
    let Credential::Nkey { seed, .. } = hub.creds["build-1"].clone() else {
        unreachable!()
    };
    let (tx, mut events) = tokio::sync::mpsc::unbounded_channel();
    let old = async_nats::ConnectOptions::with_nkey(seed)
        .event_callback(move |e| {
            let tx = tx.clone();
            async move {
                let text = e.to_string();
                if text.to_ascii_lowercase().contains("permissions violation") {
                    let _ = tx.send(text);
                }
            }
        })
        .connect(&hub.url)
        .await
        .unwrap();
    tokio::select! {
        result = old.request("$JS.API.INFO", "".into()) => panic!("expected a subscription refusal, got {result:?}"),
        refusal = events.recv() => assert!(refusal.unwrap().contains("_INBOX.")),
    }

    // `doctor`'s probe: an upgraded hub refuses `_INBOX.>`; the admin and a bare seed
    // cannot tell.
    for who in ["build-1", "console", "hub-coord", "hub-slack", "viewer"] {
        assert_eq!(hub.shared_inbox(who, false).await, Some(false), "{who}");
    }
    assert_eq!(hub.shared_inbox("hub-admin", false).await, None);
    assert_eq!(hub.shared_inbox("build-1", true).await, None);
}

/// A client with its own inbox still works on a hub whose `nats.conf` predates them and
/// allows every user `_INBOX.>`: upgrade clients first, then the hub (hgl-ai#111).
#[tokio::test]
async fn own_inboxes_work_on_an_older_hub() {
    let Some(hub) = Hub::start_with(|reg, mut conf| {
        for u in &reg.users {
            conf = conf.replace(&format!("\"_INBOX.{}.>\"", u.nkey), "\"_INBOX.>\"");
        }
        assert!(!conf.contains("\"_INBOX.U"), "{conf}");
        conf
    }) else {
        return;
    };
    hub.bus("hub-admin").await.provision().await.unwrap();
    let seat_bus = hub.bus("build-1").await;
    seat_bus.state_put("mode", "normal").await.unwrap();
    assert_eq!(
        seat_bus.state_get("mode").await.unwrap().unwrap().value,
        "normal"
    );
    seat_bus.hosts().await.unwrap();
    let console = hub.bus("console").await;
    console
        .console_put("session.y", &serde_json::json!({"csrf": "y"}))
        .await
        .unwrap();
    assert!(
        console
            .console_get::<serde_json::Value>("session.y")
            .await
            .unwrap()
            .is_some()
    );
    // `doctor`'s probe sees the open `_INBOX.>`.
    for who in ["build-1", "console", "hub-slack"] {
        assert_eq!(hub.shared_inbox(who, false).await, Some(true), "{who}");
    }
}

#[tokio::test]
async fn single_user_intake_authenticates_seat_and_repository_before_delivery() {
    let Some(hub) = Hub::accounts() else { return };
    hub.bus("hub-admin").await.provision().await.unwrap();
    let controller = Seat::new("controller").unwrap();
    let local = Seat::new("worker").unwrap();
    let allowed = hub.bus("build-1").await;
    let foreign = hub.bus("lab2").await;
    let console = hub.bus("console").await;
    let mut cfg = hgl_ai_config::Config::new("client");
    cfg.github.repos = vec!["sample".into()];
    cfg.github.note_authors = vec!["fleet".into()];
    cfg.hub.url = hub.url.clone();
    cfg.single_user = Some(hgl_ai_config::SingleUser {
        fleet_bot: "fleet".into(),
        seat_keys: [(
            controller.clone(),
            nkeys::KeyPair::from_seed(&hub.seed("build-1"))
                .unwrap()
                .public_key(),
        )]
        .into(),
        ..Default::default()
    });
    cfg.validate().unwrap();
    let reader = Bus::connect_configured(&cfg, Some(hub.creds["lab2"].clone()))
        .await
        .unwrap();
    let mut inbox = reader.inbox(&local).await.unwrap();
    let mut note = Note::new(controller, local.clone(), Kind::Assign, "work");
    note.repo = Some("sample".into());
    note.issue = 1;
    let mut spoof = note.clone();
    spoof.body = "pretends to be the controller".into();
    foreign.send(&spoof).await.unwrap();
    let mut outside = note.clone();
    outside.repo = Some("elsewhere".into());
    allowed.send(&outside).await.unwrap();
    allowed.send(&note).await.unwrap();
    let owner = Note::new(Seat::owner(), local.clone(), Kind::Note, "owner");
    assert!(foreign.send(&owner).await.is_err());
    console.send(&owner).await.unwrap();
    let ds = inbox.fetch(4, Duration::from_secs(1)).await.unwrap();
    let got: Vec<_> = ds.iter().map(|d| &d.note).collect();
    assert_eq!(got, [&note, &owner]);
    for d in ds {
        d.ack().await.unwrap();
    }
    let read = reader
        .read_notes(&[local], 1, 8, Duration::ZERO)
        .await
        .unwrap();
    assert_eq!(read.into_iter().map(|d| d.note).collect::<Vec<_>>(), [note]);
}

#[tokio::test]
async fn single_user_requires_imported_role_api_even_with_a_labelled_nkey() {
    for accounts in [false, true] {
        let Some(hub) = (if accounts {
            Hub::accounts()
        } else {
            Hub::start()
        }) else {
            return;
        };
        let mut cfg = hgl_ai_config::Config::new("client");
        cfg.hub.url = hub.url.clone();
        cfg.single_user = Some(Default::default());
        let mut mislabeled = hub.creds["hub-admin"].clone();
        if let Credential::Nkey { role, .. } = &mut mislabeled {
            *role = Some("seat".into());
        }
        for (cred, allowed) in [(hub.creds["lab2"].clone(), accounts), (mislabeled, false)] {
            let result = Bus::connect_configured(&cfg, Some(cred)).await;
            if allowed {
                result.unwrap();
            } else {
                assert!(matches!(result, Err(BusError::Nats(s)) if s.contains("role-account hub")));
            }
        }
    }
}

#[tokio::test]
async fn restricted_controller_accepts_verified_forwards_and_console_ticks() {
    use hgl_ai_bus::StreamNote;
    let Some(hub) = Hub::accounts() else { return };
    hub.bus("hub-admin").await.provision().await.unwrap();
    let mut cfg = hgl_ai_config::Config::new("client");
    cfg.hub.url = hub.url.clone();
    cfg.github.coord_seat = "router".into();
    cfg.github.controller = "lead".into();
    cfg.github.note_authors.push("fleet".into());
    cfg.github.repos = vec!["sample".into()];
    let controller = cfg.controller().unwrap();
    let router = Seat::new(&cfg.github.coord_seat).unwrap();
    let worker = Seat::new("worker").unwrap();
    let public = |user| {
        nkeys::KeyPair::from_seed(&hub.seed(user))
            .unwrap()
            .public_key()
    };
    cfg.single_user = Some(hgl_ai_config::SingleUser {
        fleet_bot: "fleet".into(),
        seat_keys: [
            (worker.clone(), public("build-1")),
            (router.clone(), public("hub-coord")),
            (Seat::console(), public("console")),
        ]
        .into(),
        ..Default::default()
    });
    cfg.validate().unwrap();
    let reader = Bus::connect_configured(&cfg, Some(hub.creds["lab2"].clone()))
        .await
        .unwrap();
    let mut inbox = reader.inbox(&controller).await.unwrap();
    let coord = hub.bus("hub-coord").await;
    let publisher = hub.bus("build-1").await;
    let console = hub.bus("console").await;
    let mut expected = Vec::new();
    for kind in [Kind::Ready, Kind::Receipt] {
        let mut original = Note::new(worker.clone(), router.clone(), kind, "review handoff");
        original.repo = Some("sample".into());
        original.issue = 5;
        original.head = Some("a".repeat(40));
        for (sender, trusted) in [(&reader, false), (&publisher, true)] {
            let id = format!("original-{kind}-{trusted}");
            let seq = sender.send_with_id(&original, &id).await.unwrap().seq;
            let source = StreamNote::new(seq, original.clone());
            let mut forwarded = original.clone();
            forwarded.recipient = controller.clone();
            if kind == Kind::Ready {
                forwarded.body = format!("coordinator escalation\n\n{}", original.body);
            }
            coord
                .send_routed(&source, &forwarded, &format!("coord-routing-{seq}"))
                .await
                .unwrap();
            if trusted {
                expected.push(forwarded.clone());
                // Both the original publisher and the forwarder must be authorized.
                reader
                    .send_routed(&source, &forwarded, &format!("foreign-router-{seq}"))
                    .await
                    .unwrap();
            }
        }
    }
    let tick = Note::new(
        Seat::console(),
        controller.clone(),
        Kind::Tick,
        "report due",
    );
    reader.send_with_id(&tick, "foreign-tick").await.unwrap();
    console.send(&tick).await.unwrap();
    expected.push(tick);
    let wrong_kind = Note::new(
        Seat::console(),
        controller.clone(),
        Kind::Note,
        "ordinary note",
    );
    console.send(&wrong_kind).await.unwrap();
    let seen = reader.peek(&controller, 20, Duration::ZERO).await.unwrap();
    assert_eq!(
        seen.into_iter().map(|d| d.note).collect::<Vec<_>>(),
        expected
    );
    let seen = inbox.fetch(20, Duration::from_secs(2)).await.unwrap();
    assert_eq!(
        seen.iter().map(|d| &d.note).collect::<Vec<_>>(),
        expected.iter().collect::<Vec<_>>()
    );
    for d in seen {
        d.ack().await.unwrap();
    }
}
