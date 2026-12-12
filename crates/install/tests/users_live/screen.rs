use super::*;

#[tokio::test]
async fn shadow_intake_and_digest_use_scoped_grants_on_both_layouts() {
    for accounts in [false, true] {
        let Some(hub) = Hub::start_layout(accounts, &[], |_, conf| conf) else {
            return;
        };
        let admin = hub.bus("hub-admin").await;
        let controller = seat("tier-two");
        admin.provision().await.unwrap();
        let screen = hub.bus("screen").await;
        assert!(screen.shadow_inbox(&controller).await.is_err());
        let seat_bus = hub.bus("build-1").await;
        let mut original_inbox = seat_bus.inbox(&controller).await.unwrap();
        let retained = Note::new(
            seat("w5"),
            controller.clone(),
            Kind::Note,
            "Before activation",
        );
        let prior = seat_bus.send(&retained).await.unwrap().seq;
        let seen = original_inbox
            .fetch(1, Duration::from_secs(2))
            .await
            .unwrap()
            .pop()
            .unwrap();
        assert_eq!(seen.seq, prior);
        seen.ack().await.unwrap();
        admin
            .provision_screen_inbox(Some(&controller))
            .await
            .unwrap();
        let original = Note::new(seat("w5"), controller.clone(), Kind::Note, "Progress");
        let seq = seat_bus.send(&original).await.unwrap().seq;
        // A second provision keeps the cursor, including notes queued after activation.
        admin
            .provision_screen_inbox(Some(&controller))
            .await
            .unwrap();
        let mut intake = screen.shadow_inbox(&controller).await.unwrap();
        let found = intake
            .fetch(1, Duration::from_secs(2))
            .await
            .unwrap()
            .pop()
            .unwrap();
        assert_eq!(found.seq, seq);
        assert_eq!(found.note, original);
        found.ack().await.unwrap();
        let unchanged = original_inbox
            .fetch(1, Duration::from_secs(2))
            .await
            .unwrap()
            .pop()
            .unwrap();
        assert_eq!(unchanged.seq, seq);
        assert_eq!(unchanged.note, original);
        unchanged.ack().await.unwrap();

        let log = hgl_ai_proto::screen::ScreenLog {
            seq,
            rule: None,
            action: hgl_ai_proto::screen::ScreenAction::Wake,
            reply: String::new(),
            mode: hgl_ai_proto::screen::ScreenMode::Shadow,
            model: "none".into(),
        };
        screen.screen_log_put(&log).await.unwrap();
        assert_eq!(screen.screen_log_get(seq).await.unwrap(), Some(log.clone()));
        let delivery = hgl_ai_proto::screen::ScreenLog {
            action: hgl_ai_proto::screen::ScreenAction::Defer,
            mode: hgl_ai_proto::screen::ScreenMode::Act,
            rule: Some("routing-digest".into()),
            ..log.clone()
        };
        seat_bus.screen_delivery(&delivery).await.unwrap();
        seat_bus.screen_turn(Kind::Tick, seq).await.unwrap();
        seat_bus.screen_turn(Kind::Note, seq + 1).await.unwrap();
        let reader = hub.bus("screen-rules").await;
        assert_eq!(reader.screen_log(0).await.unwrap(), [delivery, log]);
        assert_eq!(
            reader.screen_turn_counts(0).await.unwrap(),
            [("tick".into(), 1), ("note".into(), 1)].into()
        );
        assert_eq!(
            reader.screen_turn_counts(seq).await.unwrap(),
            [("note".into(), 1)].into()
        );
        let digest = Note::new(Seat::screen(), controller, Kind::Note, format!("seq {seq}"));
        assert!(matches!(
            seat_bus.send(&digest).await,
            Err(BusError::Denied { .. })
        ));
        for _ in 0..2 {
            screen
                .screen_send_digest(&seat_bus, &digest, "shadow-recovery")
                .await
                .unwrap();
        }
        let sent = original_inbox
            .fetch(2, Duration::from_secs(2))
            .await
            .unwrap();
        assert_eq!(sent.len(), 1);
        assert_eq!(sent[0].note, digest);
        assert!(intake.fetch(1, Duration::ZERO).await.unwrap().is_empty());
    }
}

#[tokio::test]
async fn single_account_screen_rules_direct_permissions() {
    let Some(hub) = Hub::start() else { return };
    let admin = seeded(&hub).await;
    let rules = hub.raw("screen-rules").await;
    let log = "$JS.API.DIRECT.GET.KV_HGL_SCREEN.$KV.HGL_SCREEN.log.seed";
    assert_eq!(rules.request(log, "".into()).await.unwrap().payload, "seed");
    let js = jetstream::new(rules);
    let allowed = "$KV.HGL_SCREEN.rule.allowed";
    js.publish(allowed, "rule".into())
        .await
        .unwrap()
        .await
        .unwrap();
    assert!(stored(&admin, allowed).await);

    for (who, subjects) in [
        ("build-1", &["$KV.HGL_SCREEN.rule.seat"][..]),
        ("screen", &["$KV.HGL_SCREEN.rule.screen"][..]),
        (
            "screen-rules",
            &[
                "$KV.HGL_SCREEN.log.denied",
                "$KV.HGL_SCREEN.other",
                "$KV.HGL_STATE.denied",
                "hgl.notes.screen.denied",
            ][..],
        ),
    ] {
        let (client, mut denied) = spy(&hub, who).await;
        for &subject in subjects {
            client.publish(subject, "denied".into()).await.unwrap();
        }
        client.flush().await.unwrap();
        let errors = refusals(&mut denied, subjects.len()).await;
        for &subject in subjects {
            assert!(
                errors.iter().any(|e| e.contains(&format!("\"{subject}\""))),
                "{who}: {subject}"
            );
            assert!(!stored(&admin, subject).await, "{who}: {subject}");
        }
    }
}

#[tokio::test]
async fn screen_notes_require_the_screen_sender_subject_and_kind_on_both_layouts() {
    for accounts in [false, true] {
        let Some(hub) = Hub::start_layout(accounts, &[], |_, conf| conf) else {
            return;
        };
        let admin = hub.bus("hub-admin").await;
        admin.provision().await.unwrap();
        let js = hub.admin_js().await;
        let worker = seat("w1");
        let mut inbox = admin.inbox(&worker).await.unwrap();
        let answer = Note::new(
            Seat::screen(),
            worker.clone(),
            Kind::Answer,
            "screen answer",
        );
        let digest = Note::new(Seat::screen(), worker.clone(), Kind::Note, "screen digest");
        let worker_note = Note::new(seat("w2"), worker.clone(), Kind::Note, "seat note");
        let wrong_kind = Note::new(Seat::screen(), worker.clone(), Kind::Question, "question");
        let wrong_recipient = Note::new(Seat::screen(), seat("w2"), Kind::Note, "wrong recipient");
        // Use the admin only to seed malformed envelopes that the receiver must reject.
        for (subject, note) in [
            (worker.subject(), &answer),
            (worker.owner_subject(), &answer),
            (worker.screen_subject(), &worker_note),
            (worker.screen_subject(), &wrong_kind),
            (worker.screen_subject(), &wrong_recipient),
        ] {
            js.publish(subject, serde_json::to_vec(note).unwrap().into())
                .await
                .unwrap()
                .await
                .unwrap();
        }
        let screen = hub.bus("screen").await;
        let w2 = hub.bus("build-1").await;
        assert!(matches!(
            w2.send(&answer).await,
            Err(BusError::Denied { .. })
        ));
        screen.send(&answer).await.unwrap();
        screen.send(&digest).await.unwrap();
        w2.send(&worker_note).await.unwrap();

        let expected = [&answer, &digest, &worker_note];
        let peek = admin.peek(&worker, 20, Duration::ZERO).await.unwrap();
        assert_eq!(peek.iter().map(|n| &n.note).collect::<Vec<_>>(), expected);
        let delivered = inbox.fetch(20, Duration::from_secs(2)).await.unwrap();
        assert_eq!(
            delivered.iter().map(|d| &d.note).collect::<Vec<_>>(),
            expected
        );
        for d in delivered {
            d.ack().await.unwrap();
        }
        let info = js
            .get_stream("HGL_NOTES")
            .await
            .unwrap()
            .consumer_info(worker.consumer())
            .await
            .unwrap();
        assert_eq!(
            info.num_ack_pending, 0,
            "malformed deliveries are terminated"
        );
        if !accounts {
            let intake = Note::new(seat("w2"), Seat::screen(), Kind::Question, "intake");
            w2.send(&intake).await.unwrap();
            let mut inbox = screen.inbox(&Seat::screen()).await.unwrap();
            let mut delivered = inbox.fetch(1, Duration::from_secs(2)).await.unwrap();
            let delivery = delivered.pop().unwrap();
            assert_eq!(delivery.note, intake);
            delivery.ack().await.unwrap();
        }
    }
}

#[tokio::test]
async fn screen_cannot_read_or_reconfigure_other_notes_on_accounts_layout() {
    let Some(hub) = Hub::accounts() else { return };
    let admin = seeded(&hub).await;
    let stream = admin.get_stream("HGL_NOTES").await.unwrap();
    let other = stream
        .create_consumer(consumer::pull::Config {
            durable_name: Some("other".into()),
            filter_subject: "hgl.notes.seed".into(),
            ..Default::default()
        })
        .await
        .unwrap();
    assert_eq!(other.cached_info().num_pending, 2);
    let (screen, _) = hub.js_of("screen").await;
    let p = hgl_ai_proto::HUB_API_PREFIX;
    let notes = "HGL_NOTES";
    let intake = Seat::screen().consumer();
    let create = serde_json::json!({
        "stream_name": notes,
        "config": {"durable_name": intake, "ack_policy": "explicit"}
    });
    unanswered(
        &screen,
        vec![
            (
                format!("{p}.CONSUMER.CREATE.{notes}.{intake}"),
                create.clone(),
            ),
            (
                format!("{p}.CONSUMER.DURABLE.CREATE.{notes}.{intake}"),
                create,
            ),
            (
                format!("{p}.CONSUMER.MSG.NEXT.{notes}.other"),
                serde_json::json!({"batch": 1}),
            ),
            (
                format!("{p}.STREAM.MSG.GET.{notes}"),
                serde_json::json!({"seq": 1}),
            ),
            (
                format!("{p}.STREAM.INFO.{notes}"),
                serde_json::json!({"subjects_filter": ">"}),
            ),
            (format!("{p}.STREAM.INFO.HGL_OWNER"), serde_json::json!({})),
            (
                format!("{p}.STREAM.INFO.KV_HGL_THREADS"),
                serde_json::json!({}),
            ),
            (
                format!("{p}.STREAM.INFO.KV_HGL_LOCKS"),
                serde_json::json!({}),
            ),
            (
                format!("{p}.STREAM.INFO.KV_HGL_BUILD"),
                serde_json::json!({}),
            ),
        ],
    )
    .await;
    assert_eq!(stream.consumer_info(&intake).await.unwrap().num_pending, 2);
    assert_eq!(stream.consumer_info("other").await.unwrap().num_pending, 2);
}

#[tokio::test]
async fn restricted_controller_reads_digests_and_answers_signed_by_the_screen() {
    let Some(hub) = Hub::accounts() else { return };
    let admin = hub.bus("hub-admin").await;
    admin.provision().await.unwrap();
    let controller = seat("controller");
    let screen = hub.bus("screen").await;
    let host = hub.bus("build-1").await;
    let mut cfg = hgl_ai_config::Config::new("client");
    cfg.github.note_authors.push("fleet".into());
    cfg.hub.url = hub.url.clone();
    cfg.single_user = Some(hgl_ai_config::SingleUser {
        fleet_bot: "fleet".into(),
        seat_keys: [(
            Seat::screen(),
            nkeys::KeyPair::from_seed(&hub.seed("screen"))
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
    let mut inbox = reader.inbox(&controller).await.unwrap();
    let digest = Note::new(
        Seat::screen(),
        controller.clone(),
        Kind::Note,
        "screen digest",
    );
    let answer = Note::new(
        Seat::screen(),
        controller.clone(),
        Kind::Answer,
        "screen answer",
    );
    // The admin can publish on the protected subject. Its own signature must
    // still fail the receiver's check, even for a well-formed screen envelope.
    let wrong = Note::new(
        Seat::screen(),
        controller.clone(),
        Kind::Note,
        "wrong signer",
    );
    admin.send(&wrong).await.unwrap();
    screen
        .screen_send_digest(&host, &digest, "signed-digest")
        .await
        .unwrap();
    screen.send(&answer).await.unwrap();
    let peek = reader.peek(&controller, 4, Duration::ZERO).await.unwrap();
    assert_eq!(
        peek.iter().map(|d| &d.note).collect::<Vec<_>>(),
        [&digest, &answer]
    );
    let deliveries = inbox.fetch(4, Duration::from_secs(2)).await.unwrap();
    assert_eq!(
        deliveries.iter().map(|d| &d.note).collect::<Vec<_>>(),
        [&digest, &answer]
    );
    for d in deliveries {
        d.ack().await.unwrap();
    }
}

#[tokio::test]
async fn console_reads_rules_and_counts_but_not_intake_or_writes_on_both_layouts() {
    for accounts in [false, true] {
        let Some(hub) = Hub::start_layout(accounts, &[], |_, conf| conf) else {
            return;
        };
        hub.bus("hub-admin").await.provision().await.unwrap();
        let rule: hgl_ai_proto::screen::ScreenRule = serde_json::from_str(
            r#"{
            "id":"progress", "kinds":["note"], "roles":["implementor"],
            "when":"The note reports routine progress.", "action":"close",
            "cites":"hgl-ai#185", "expires":"20300101T000000Z"
        }"#,
        )
        .unwrap();
        hub.bus("screen-rules")
            .await
            .screen_rule_update(&rule, 0, None)
            .await
            .unwrap();
        hub.bus("screen")
            .await
            .screen_log_put(&hgl_ai_proto::screen::ScreenLog {
                seq: 7,
                rule: Some("progress".into()),
                action: hgl_ai_proto::screen::ScreenAction::Close,
                reply: String::new(),
                mode: hgl_ai_proto::screen::ScreenMode::Shadow,
                model: "none".into(),
            })
            .await
            .unwrap();
        // Intake is the screen's: written by seats, read by the screen alone.
        let js = hub.admin_js().await;
        js.publish("$KV.HGL_SCREEN.intake.note-9".to_owned(), "intake".into())
            .await
            .unwrap()
            .await
            .unwrap();
        let console = hub.bus("console").await;
        let raw = hub.raw("console").await;
        let api = if accounts {
            hgl_ai_proto::HUB_API_PREFIX
        } else {
            "$JS.API"
        };
        // The same direct get answers for a rule and not for an intake record, nor for
        // the bucket's records by subject filter.
        assert!(
            ask(
                &raw,
                &format!("{api}.DIRECT.GET.KV_HGL_SCREEN.$KV.HGL_SCREEN.rule.progress"),
                serde_json::json!({}),
            )
            .await
            .is_some_and(|rule| rule.contains("progress")),
            "accounts: {accounts}"
        );
        unanswered(
            &raw,
            vec![
                (
                    format!("{api}.DIRECT.GET.KV_HGL_SCREEN.$KV.HGL_SCREEN.intake.note-9"),
                    serde_json::json!({}),
                ),
                (
                    format!("{api}.DIRECT.GET.KV_HGL_SCREEN"),
                    serde_json::json!({"last_by_subj": "$KV.HGL_SCREEN.intake.note-9"}),
                ),
                (
                    format!("{api}.STREAM.MSG.GET.KV_HGL_SCREEN"),
                    serde_json::json!({"last_by_subj": "$KV.HGL_SCREEN.intake.note-9"}),
                ),
            ],
        )
        .await;
        assert_eq!(
            console.screen_rules().await.unwrap(),
            std::slice::from_ref(&rule)
        );
        let counts = hub
            .bus("screen-rules")
            .await
            .screen_rule_counts()
            .await
            .unwrap();
        assert_eq!(counts["progress"].decisions, 1);
        // The console counts the log by new records, not by key: no key listing or log
        // read, and only a consumer in the filtered create form.
        let mut tally = hgl_ai_bus::RuleTally::default();
        refresh(&console, &mut tally).await;
        assert_eq!(tally.counts(), &counts);
        // A second, independent tally (another console, or a restart) starts from the
        // beginning too, never from the first one's position.
        let mut second = hgl_ai_bus::RuleTally::default();
        refresh(&console, &mut second).await;
        assert_eq!(second.counts(), &counts);
        // A consumer of another purpose on the stream, holding intake: the console may
        // not pull it, delete it or make one like it.
        js.get_stream("KV_HGL_SCREEN")
            .await
            .unwrap()
            .create_consumer(jetstream::consumer::pull::Config {
                name: Some("foreign-intake".into()),
                ack_policy: jetstream::consumer::AckPolicy::None,
                filter_subject: "$KV.HGL_SCREEN.intake.>".into(),
                ..Default::default()
            })
            .await
            .unwrap();
        let foreign = format!("{api}.CONSUMER.MSG.NEXT.KV_HGL_SCREEN.foreign-intake");
        assert_eq!(
            pull_once(&raw, &foreign).await,
            None,
            "accounts: {accounts}"
        );
        unanswered(
            &raw,
            vec![
                (
                    format!("{api}.CONSUMER.DELETE.KV_HGL_SCREEN.foreign-intake"),
                    serde_json::json!({}),
                ),
                (
                    format!("{api}.CONSUMER.CREATE.KV_HGL_SCREEN.other.$KV.HGL_SCREEN.log.>"),
                    serde_json::json!({
                        "stream_name": "KV_HGL_SCREEN",
                        "config": {"name": "other", "filter_subject": "$KV.HGL_SCREEN.log.>"}
                    }),
                ),
                (
                    format!("{api}.DIRECT.GET.KV_HGL_SCREEN.$KV.HGL_SCREEN.log.7"),
                    serde_json::json!({}),
                ),
                (
                    format!("{api}.CONSUMER.CREATE.KV_HGL_SCREEN"),
                    serde_json::json!({"stream_name": "KV_HGL_SCREEN", "config": {}}),
                ),
                (
                    format!("{api}.CONSUMER.CREATE.KV_HGL_SCREEN.x.$KV.HGL_SCREEN.intake.>"),
                    serde_json::json!({
                        "stream_name": "KV_HGL_SCREEN",
                        "config": {"name": "x", "filter_subject": "$KV.HGL_SCREEN.intake.>"}
                    }),
                ),
            ],
        )
        .await;
        // A record with a lower note sequence, written later, is still counted once.
        let screen = hub.bus("screen").await;
        screen
            .screen_log_put(&hgl_ai_proto::screen::ScreenLog {
                seq: 3,
                rule: Some("progress".into()),
                action: hgl_ai_proto::screen::ScreenAction::Close,
                reply: String::new(),
                mode: hgl_ai_proto::screen::ScreenMode::Shadow,
                model: "none".into(),
            })
            .await
            .unwrap();
        refresh(&console, &mut tally).await;
        assert_eq!(tally.counts()["progress"].decisions, 2);
        screen
            .screen_log_put(&hgl_ai_proto::screen::ScreenLog {
                seq: 9,
                rule: Some("progress".into()),
                action: hgl_ai_proto::screen::ScreenAction::Close,
                reply: String::new(),
                mode: hgl_ai_proto::screen::ScreenMode::Shadow,
                model: "none".into(),
            })
            .await
            .unwrap();
        refresh(&console, &mut tally).await;
        assert_eq!(tally.counts()["progress"].decisions, 3);
        assert_eq!(tally.counts()["progress"].shadow, 3);
        refresh(&console, &mut tally).await;
        assert_eq!(tally.counts()["progress"].decisions, 3);
        // Two identical creates that overlap: both counters exist before either pulls, so
        // they share one consumer. Each tally gets the full history or stays as it was.
        let full = tally.counts().clone();
        let mut a = hgl_ai_bus::RuleTally::default();
        let mut b = hgl_ai_bus::RuleTally::default();
        let first = counter(&console, &a).await;
        let second = console.screen_rule_counter(&b).await.unwrap();
        let (ra, rb) = tokio::join!(first.read(&mut a), second.read(&mut b));
        assert!(ra.is_err() || rb.is_err(), "one consumer, read by one");
        for (result, tally) in [(ra, &a), (rb, &b)] {
            match result {
                Ok(()) => assert_eq!(tally.counts(), &full),
                Err(_) => assert!(tally.counts().is_empty()),
            }
        }
        refresh(&console, &mut a).await;
        refresh(&console, &mut b).await;
        assert_eq!((a.counts(), b.counts()), (&full, &full));
        // A split: the other reader takes the first record between this one's create and
        // its pull, so this one is sent only the rest.
        let mut c = hgl_ai_bus::RuleTally::default();
        let split = counter(&console, &c).await;
        let next = format!("{api}.CONSUMER.MSG.NEXT.KV_HGL_SCREEN.screen-log-counter");
        assert!(pull_once(&raw, &next).await.is_some());
        assert!(split.read(&mut c).await.is_err());
        assert!(c.counts().is_empty());
        refresh(&console, &mut c).await;
        assert_eq!(c.counts(), &full);
        assert!(console.screen_rule_update(&rule, 1, None).await.is_err());
        assert!(
            console
                .screen_log_put(&hgl_ai_proto::screen::ScreenLog {
                    seq: 8,
                    rule: None,
                    action: hgl_ai_proto::screen::ScreenAction::Wake,
                    reply: String::new(),
                    mode: hgl_ai_proto::screen::ScreenMode::Shadow,
                    model: "none".into(),
                })
                .await
                .is_err()
        );
    }
}

/// Bring `tally` up to date. The hub refuses to make the counter consumer again until the
/// last one has expired, so a read right after another waits for that (a generous watchdog,
/// not a deadline).
async fn refresh(console: &Bus, tally: &mut hgl_ai_bus::RuleTally) {
    let watchdog = Instant::now() + Duration::from_secs(60);
    loop {
        match console.screen_rule_tally(tally).await {
            Ok(()) => return,
            Err(e) => {
                assert!(
                    Instant::now() < watchdog,
                    "the counter never came back: {e}"
                );
                tokio::time::sleep(Duration::from_millis(500)).await;
            }
        }
    }
}

/// A counter for `tally`, waiting for the last one to expire as [`refresh`] does.
async fn counter<'a>(
    console: &'a Bus,
    tally: &hgl_ai_bus::RuleTally,
) -> hgl_ai_bus::RuleCounter<'a> {
    let watchdog = Instant::now() + Duration::from_secs(60);
    loop {
        match console.screen_rule_counter(tally).await {
            Ok(counter) => return counter,
            Err(e) => {
                assert!(
                    Instant::now() < watchdog,
                    "the counter never came back: {e}"
                );
                tokio::time::sleep(Duration::from_millis(500)).await;
            }
        }
    }
}
