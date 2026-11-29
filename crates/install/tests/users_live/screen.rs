use super::*;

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
