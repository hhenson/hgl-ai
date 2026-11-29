use super::*;

/// Alerts from consecutive failed rounds survive a restart, even after the table advances.
#[tokio::test]
async fn alerts_from_consecutive_failed_rounds_survive_a_restart() {
    let Some(h) = hub() else { return };
    let b = bus(&h).await;
    let mut s = settings();
    s.repos = ["alpha", "beta", "gamma"].map(String::from).to_vec();
    store::put_latest(&b, state::KEY_PRS, &fixture("coord-prev.prs"))
        .await
        .unwrap();
    let prs = fixture("coord-batch.json");
    let gh = |prs: &str| {
        FakeGh::default()
            .on("auth status", "")
            .on("query Backlog", &fixture("backlog-batch.json"))
            .on("query Intake", &empty_intake(3).to_string())
            .on("graphql", prs)
    };
    let o = CoordOpts {
        once: true,
        dry_run: false,
        interval: coord::MIN_INTERVAL,
    };
    let reply = js_api(&h.url, "$JS.API.STREAM.DELETE.HGL_NOTES", "");
    assert!(reply.contains("\"success\":true"), "{reply}");
    let first = prs.replace("\"state\": \"FAILURE\"", "\"state\": \"SUCCESS\"");
    let mut ids = Vec::new();
    for (snapshot, expected) in [(&first, vec![11]), (&prs, vec![11, 12])] {
        let r = coord::run(&gh(snapshot), &s, Some(&b), &o, &mut Vec::new()).await;
        assert!(r.is_err(), "the sends failed");
        let t = Table::parse(&b.state_get(state::KEY_PRS).await.unwrap().unwrap().value);
        assert_eq!(t.rows.len(), 6);
        let kept = b.state_get(coord::KEY_UNSENT).await.unwrap().unwrap().value;
        let kept: Vec<hgl_ai_proto::Note> = serde_json::from_str(&kept).unwrap();
        assert_eq!(kept.iter().map(|n| n.issue).collect::<Vec<_>>(), expected);
        let stored_ids: Vec<_> = kept.iter().map(hgl_ai_proto::Note::msg_id).collect();
        assert!(stored_ids.starts_with(&ids), "the retry keeps the same ID");
        ids = stored_ids;
    }

    // The stream is back; a new run (a restarted service) sends them.
    b.provision().await.unwrap();
    let controller = Seat::new("controller").unwrap();
    let mut inbox = b.inbox(&controller).await.unwrap();
    let offline = FakeGh::default()
        .on("auth status", "")
        .fail("graphql", "gh: Server Error (HTTP 502)");
    assert!(
        coord::run(&offline, &s, Some(&b), &o, &mut Vec::new())
            .await
            .is_err()
    );
    let got = inbox.fetch(10, Duration::from_secs(5)).await.unwrap();
    let firsts: Vec<String> = got
        .iter()
        .map(|d| d.note.body.lines().next().unwrap_or("").to_string())
        .collect();
    assert_eq!(got.len(), 2, "{firsts:?}");
    assert_eq!(got.iter().map(|d| d.note.msg_id()).collect::<Vec<_>>(), ids);
    assert!(
        firsts[0].starts_with("[coord] Alert: alpha#11"),
        "{firsts:?}"
    );
    assert!(b.state_get(coord::KEY_UNSENT).await.unwrap().is_none());
    for d in &got {
        d.ack().await.unwrap();
    }
    // After recovery, an unchanged round sends nothing.
    coord::run(&gh(&prs), &s, Some(&b), &o, &mut Vec::new())
        .await
        .unwrap();
    assert!(
        inbox
            .fetch(10, Duration::from_millis(300))
            .await
            .unwrap()
            .is_empty()
    );
}

#[tokio::test]
async fn the_table_waits_for_a_durable_alert_queue() {
    let Some(h) = hub() else { return };
    let b = bus(&h).await;
    let mut s = settings();
    s.repos = ["alpha", "beta", "gamma"].map(String::from).to_vec();
    let previous = fixture("coord-prev.prs");
    store::put_latest(&b, state::KEY_PRS, &previous)
        .await
        .unwrap();
    let gh = FakeGh::default()
        .on("auth status", "")
        .on("query Backlog", &fixture("backlog-batch.json"))
        .on("query Intake", &empty_intake(3).to_string())
        .on("graphql", &fixture("coord-batch.json"));
    let o = CoordOpts {
        once: true,
        dry_run: false,
        interval: coord::MIN_INTERVAL,
    };
    let controller = Seat::new("controller").unwrap();
    let mut inbox = b.inbox(&controller).await.unwrap();

    // Keep the table writable while the stream refuses the alert queue subject.
    let info = js_api(&h.url, "$JS.API.STREAM.INFO.KV_HGL_STATE", "");
    let info: serde_json::Value = serde_json::from_str(&info).unwrap();
    let mut config = info["config"].clone();
    config["subjects"] = serde_json::json!(["$KV.HGL_STATE.prs", "$KV.HGL_STATE.hold"]);
    let reply = js_api(
        &h.url,
        "$JS.API.STREAM.UPDATE.KV_HGL_STATE",
        &config.to_string(),
    );
    assert!(!reply.contains("\"error\""), "{reply}");

    let r = coord::run(&gh, &s, Some(&b), &o, &mut Vec::new()).await;
    assert!(r.is_err(), "writing the alert queue should fail");
    assert_eq!(
        b.state_get(state::KEY_PRS).await.unwrap().unwrap().value,
        previous
    );
    assert!(
        inbox
            .fetch(10, Duration::from_millis(300))
            .await
            .unwrap()
            .is_empty()
    );

    let reply = js_api(
        &h.url,
        "$JS.API.STREAM.UPDATE.KV_HGL_STATE",
        &info["config"].to_string(),
    );
    assert!(!reply.contains("\"error\""), "{reply}");
    coord::run(&gh, &s, Some(&b), &o, &mut Vec::new())
        .await
        .unwrap();
    assert_eq!(
        inbox.fetch(10, Duration::from_secs(2)).await.unwrap().len(),
        2
    );
}

#[tokio::test]
async fn an_overflowing_alert_queue_drops_the_oldest_and_drains_during_hold() {
    let Some(h) = hub() else { return };
    let b = bus(&h).await;
    let mut s = settings();
    s.repos = ["alpha", "beta", "gamma"].map(String::from).to_vec();
    let previous = fixture("coord-prev.prs");
    b.state_create(state::KEY_PRS, &previous).await.unwrap();
    let large = "\"é".repeat(130_000);
    let legacy: Vec<_> = (1..=2)
        .map(|issue| {
            let mut note = Note::new(
                s.coord_seat.clone(),
                s.controller.clone(),
                Kind::Note,
                &large,
            );
            note.issue = issue;
            note
        })
        .collect();
    let saved = serde_json::to_string(&legacy).unwrap();
    b.state_create(coord::KEY_UNSENT, &saved).await.unwrap();
    let url = "https://github.com/o/alpha/pull/12";
    let prs = fixture("coord-batch.json").replace(
        &format!("\"{url}\""),
        &format!("\"{url}/{}\"", "x".repeat(12_000)),
    );
    let gh = FakeGh::default().on("auth status", "").on("graphql", &prs);
    let opts = CoordOpts {
        once: true,
        dry_run: false,
        interval: coord::MIN_INTERVAL,
    };
    let reply = js_api(&h.url, "$JS.API.STREAM.DELETE.HGL_NOTES", "");
    assert!(reply.contains("\"success\":true"), "{reply}");

    assert!(
        coord::run(&gh, &s, Some(&b), &opts, &mut Vec::new())
            .await
            .is_err()
    );
    let current = b.state_get(state::KEY_PRS).await.unwrap().unwrap().value;
    assert_ne!(
        previous, current,
        "the bounded queue lets the table advance"
    );
    let entry = b.state_get(coord::KEY_UNSENT).await.unwrap().unwrap();
    assert!(entry.value.len() <= hgl_ai_bus::MAX_VALUE_BYTES);
    let kept: Vec<Note> = serde_json::from_str(&entry.value).unwrap();
    assert_eq!(
        kept.iter().map(|n| n.issue).collect::<Vec<_>>(),
        [2, 11, 12, 0]
    );
    assert!(kept[3].body.contains("dropped 1 oldest"));

    b.provision().await.unwrap();
    let mut inbox = b.inbox(&s.controller).await.unwrap();
    b.state_create(state::KEY_HOLD, "2100-01-01T00:00:00Z")
        .await
        .unwrap();
    let held = FakeGh::default().on("auth status", "");
    coord::run(&held, &s, Some(&b), &opts, &mut Vec::new())
        .await
        .unwrap();
    assert_eq!(held.calls().len(), 1, "hold suppressed all GitHub reads");
    let got = inbox.fetch(10, Duration::from_secs(2)).await.unwrap();
    assert_eq!(got.into_iter().map(|d| d.note).collect::<Vec<_>>(), kept);
    assert!(b.state_get(coord::KEY_UNSENT).await.unwrap().is_none());
}

#[tokio::test]
async fn an_invalid_alert_becomes_a_durable_dead_letter_after_five_failures() {
    let Some(h) = hub() else { return };
    let b = bus(&h).await;
    let s = settings();
    let mut invalid = Note::new(
        s.coord_seat.clone(),
        s.controller.clone(),
        Kind::Note,
        "bad alert",
    );
    invalid.v = 0;
    invalid.repo = Some("alpha".to_string());
    invalid.issue = 11;
    let good = Note::new(
        s.coord_seat.clone(),
        s.controller.clone(),
        Kind::Note,
        "good alert",
    );
    b.state_create(
        coord::KEY_UNSENT,
        &serde_json::to_string(&[invalid, good.clone()]).unwrap(),
    )
    .await
    .unwrap();
    b.state_create(state::KEY_HOLD, "2100-01-01T00:00:00Z")
        .await
        .unwrap();
    let gh = FakeGh::default().on("auth status", "");
    let opts = CoordOpts {
        once: true,
        dry_run: false,
        interval: coord::MIN_INTERVAL,
    };
    let mut inbox = b.inbox(&s.controller).await.unwrap();
    for _ in 0..5 {
        let error = coord::run(&gh, &s, Some(&b), &opts, &mut Vec::new())
            .await
            .unwrap_err();
        assert!(matches!(error, Error::Bus(hgl_ai_bus::BusError::Proto(_))));
    }
    let entry = b.state_get(coord::KEY_UNSENT).await.unwrap().unwrap();
    let queued: Vec<Note> = serde_json::from_str(&entry.value).unwrap();
    let [report] = queued.as_slice() else {
        panic!("expected just the dead letter")
    };
    assert_eq!(report.issue, 11);
    assert!(report.body.starts_with("[coord] Dead letter:"));
    assert!(report.body.contains("unsupported version 0"));
    assert!(report.body.contains("bad alert"));

    let signed_out = FakeGh::default().fail("auth status", "bad credentials");
    let error = coord::run(&signed_out, &s, Some(&b), &opts, &mut Vec::new())
        .await
        .unwrap_err();
    assert!(matches!(error, Error::Auth(_)));
    let got = inbox.fetch(10, Duration::from_secs(2)).await.unwrap();
    assert_eq!(
        got.into_iter().map(|d| d.note).collect::<Vec<_>>(),
        [good, report.clone()]
    );
    assert!(b.state_get(coord::KEY_UNSENT).await.unwrap().is_none());
}

#[tokio::test]
async fn alert_report_failures_drop_invalid_reports_and_retry_transient_failures() {
    let Some(h) = hub() else { return };
    let b = bus(&h).await;
    let s = settings();
    let invalid = Note::new(
        s.coord_seat.clone(),
        Seat::owner(),
        Kind::Note,
        "[coord] Invalid report recipient",
    );
    let valid = Note::new(
        s.coord_seat.clone(),
        s.controller.clone(),
        Kind::Note,
        "[coord] Dead letter: pending report",
    );
    let report = |note: &Note| {
        let mut value = serde_json::to_value(note).unwrap();
        value["report"] = true.into();
        value
    };
    let saved = serde_json::json!([report(&invalid), report(&valid)]);
    b.state_create(coord::KEY_UNSENT, &saved.to_string())
        .await
        .unwrap();
    b.state_create(state::KEY_HOLD, "2100-01-01T00:00:00Z")
        .await
        .unwrap();
    let reply = js_api(&h.url, "$JS.API.STREAM.DELETE.HGL_NOTES", "");
    assert!(reply.contains("\"success\":true"), "{reply}");
    let gh = FakeGh::default().on("auth status", "");
    let opts = CoordOpts {
        once: true,
        dry_run: false,
        interval: coord::MIN_INTERVAL,
    };

    let result = coord::run(&gh, &s, Some(&b), &opts, &mut Vec::new()).await;
    assert!(matches!(
        result,
        Err(Error::Bus(hgl_ai_bus::BusError::Proto(_)))
    ));
    let kept = b.state_get(coord::KEY_UNSENT).await.unwrap().unwrap();
    let queued: Vec<Note> = serde_json::from_str(&kept.value).unwrap();
    assert_eq!(queued.as_slice(), std::slice::from_ref(&valid));

    let result = coord::run(&gh, &s, Some(&b), &opts, &mut Vec::new()).await;
    assert!(matches!(
        result,
        Err(Error::Bus(hgl_ai_bus::BusError::Nats(_)))
    ));
    let retried = b.state_get(coord::KEY_UNSENT).await.unwrap().unwrap();
    assert_eq!(retried.revision, kept.revision);

    b.provision().await.unwrap();
    let mut inbox = b.inbox(&s.controller).await.unwrap();
    coord::run(&gh, &s, Some(&b), &opts, &mut Vec::new())
        .await
        .unwrap();
    let got = inbox.fetch(10, Duration::from_secs(2)).await.unwrap();
    assert_eq!(got.into_iter().map(|d| d.note).collect::<Vec<_>>(), [valid]);
    assert!(b.state_get(coord::KEY_UNSENT).await.unwrap().is_none());
}

#[tokio::test]
async fn malformed_alert_state_is_replaced_before_advancing_the_table() {
    let Some(h) = hub() else { return };
    let b = bus(&h).await;
    b.state_create(coord::KEY_UNSENT, "{").await.unwrap();
    b.state_create(state::KEY_PRS, &fixture("coord-prev.prs"))
        .await
        .unwrap();
    let mut s = settings();
    s.repos = ["alpha", "beta", "gamma"].map(String::from).to_vec();
    let gh = FakeGh::default()
        .on("auth status", "")
        .on("query Backlog", &fixture("backlog-batch.json"))
        .on("query Intake", &empty_intake(3).to_string())
        .on("graphql", &fixture("coord-batch.json"));
    let opts = CoordOpts {
        once: true,
        dry_run: false,
        interval: coord::MIN_INTERVAL,
    };
    let mut inbox = b.inbox(&s.controller).await.unwrap();
    coord::run(&gh, &s, Some(&b), &opts, &mut Vec::new())
        .await
        .unwrap();
    assert_eq!(
        inbox.fetch(10, Duration::from_secs(2)).await.unwrap().len(),
        2
    );
    assert!(b.state_get(coord::KEY_UNSENT).await.unwrap().is_none());
}
