use super::*;
use chrono::{DateTime, Utc};
use hgl_ai_bus::{InboxCheck, InboxCheckResult, inbox_check_key};
use hgl_ai_owner::{self as owner, event::status_subject};

use crate::tasks::inbox_watch::check as check_controller_inbox;

async fn owner_reports(bus: &Bus) -> Vec<owner::Status> {
    owner::statuses(bus, DateTime::UNIX_EPOCH, 10)
        .await
        .unwrap()
        .into_iter()
        .rev()
        .map(|(_, report)| report)
        .collect()
}

#[tokio::test]
async fn stopped_controller_alerts_once_and_clears_after_the_last_overdue_note() {
    let Some(h) = hub() else { return };
    let bus = bus(&h).await;
    let concurrent = Bus::connect_url(&h.url, None).await.unwrap();
    let s = settings();
    let key = inbox_check_key(&s.controller);
    let check = async |bus: &Bus| {
        check_controller_inbox(bus, &s.controller, &s.coord_seat, Duration::from_millis(20)).await
    };
    let mut first = Note::new(
        Seat::new("w1").unwrap(),
        s.controller.clone(),
        Kind::Note,
        "\u{1b}[31m sensitive note details https://example.invalid/?token=do-not-copy",
    );
    first.created_at = "20990101T000000Z".into();
    let first = bus.send(&first).await.unwrap();
    let second = bus
        .send(&Note::new(
            Seat::new("w2").unwrap(),
            s.controller.clone(),
            Kind::Note,
            "second",
        ))
        .await
        .unwrap();

    check_controller_inbox(
        &bus,
        &s.controller,
        &s.coord_seat,
        Duration::from_secs(3600),
    )
    .await
    .unwrap();
    assert!(
        owner_reports(&bus).await.is_empty(),
        "a fresh note can wait until the threshold"
    );

    // Leave the controller stopped. A future-dated envelope still ages by hub time.
    tokio::time::sleep(Duration::from_millis(30)).await;
    let (a, b) = tokio::join!(check(&bus), check(&concurrent));
    a.unwrap();
    b.unwrap();
    let reports = owner_reports(&bus).await;
    assert_eq!(reports.len(), 1);
    assert_eq!(reports[0].sender, s.coord_seat);
    assert!(
        reports[0]
            .body
            .contains(&format!("unread note #{}", first.seq))
    );
    assert!(!reports[0].body.contains(['\u{1b}', '\n']));
    assert!(!reports[0].body.contains("do-not-copy"));

    check(&bus).await.unwrap();
    assert_eq!(owner_reports(&bus).await.len(), 1);
    let mut inbox = bus.inbox(&s.controller).await.unwrap();
    let notes = inbox.fetch(10, Duration::ZERO).await.unwrap();
    assert_eq!(
        notes
            .iter()
            .map(|n| (n.seq, n.delivered))
            .collect::<Vec<_>>(),
        [(first.seq, 1), (second.seq, 1)]
    );
    notes[0].ack().await.unwrap();
    check(&bus).await.unwrap();
    assert_eq!(
        owner_reports(&bus).await.len(),
        1,
        "the second note is still overdue"
    );
    let result = async || {
        let entry = bus.state_get(&key).await.unwrap().unwrap();
        serde_json::from_value::<InboxCheck>(
            serde_json::from_str::<serde_json::Value>(&entry.value).unwrap()["check"].clone(),
        )
        .unwrap()
    };
    let overdue = result().await;
    assert!(matches!(overdue.result, InboxCheckResult::Overdue(note) if note.seq == second.seq));
    notes[1].ack().await.unwrap();
    let (a, b) = tokio::join!(check(&bus), check(&concurrent));
    a.unwrap();
    b.unwrap();
    check(&bus).await.unwrap();
    let clear = result().await;
    assert_eq!(clear.result, InboxCheckResult::Clear);
    assert!(clear.checked_at > overdue.checked_at);
    let reports = owner_reports(&bus).await;
    assert_eq!(reports.len(), 2);
    assert!(reports[1].body.starts_with("Controller inbox clear"));
}

#[tokio::test]
async fn controller_inbox_report_recovers_on_each_side_of_the_status_write() {
    let Some(h) = hub() else { return };
    let bus = bus(&h).await;
    let s = settings();
    let key = inbox_check_key(&s.controller);
    let check = async |bus: &Bus| {
        check_controller_inbox(bus, &s.controller, &s.coord_seat, Duration::ZERO).await
    };
    bus.send(&Note::new(
        Seat::new("w1").unwrap(),
        s.controller.clone(),
        Kind::Note,
        "waiting",
    ))
    .await
    .unwrap();

    let reply = js_api(&h.url, "$JS.API.STREAM.DELETE.HGL_OWNER", "");
    assert!(reply.contains("\"success\":true"), "{reply}");
    assert!(check(&bus).await.is_err());
    let waiting = bus.state_get(&key).await.unwrap().unwrap().value;
    let waiting: serde_json::Value = serde_json::from_str(&waiting).unwrap();
    assert!(waiting["check"]["result"].get("overdue").is_some());
    assert!(waiting["pending"]["after"].is_null());
    drop(bus);

    let bus = Bus::connect_url(&h.url, None).await.unwrap();
    bus.provision().await.unwrap();
    let info = js_api(&h.url, "$JS.API.STREAM.INFO.HGL_OWNER", "");
    let info: serde_json::Value = serde_json::from_str(&info).unwrap();
    let mut read_only_status = info["config"].clone();
    read_only_status["subjects"] = serde_json::json!(["hgl.owner.>", "hgl.console.thread.>"]);
    let update_owner = |config: &serde_json::Value| {
        let reply = js_api(
            &h.url,
            "$JS.API.STREAM.UPDATE.HGL_OWNER",
            &config.to_string(),
        );
        assert!(!reply.contains("\"error\""), "{reply}");
    };
    update_owner(&read_only_status);
    assert!(check(&bus).await.is_err());
    let staged = bus.state_get(&key).await.unwrap().unwrap().value;
    assert!(
        bus.owner_event_last(&status_subject())
            .await
            .unwrap()
            .is_none()
    );
    drop(bus);

    update_owner(&info["config"]);
    let bus = Bus::connect_url(&h.url, None).await.unwrap();
    let checkpoint = Some(owner::ReviewCheckpoint {
        controller: s.controller.clone(),
        through: format!("alpha#25@{HEAD}"),
    });
    owner::status_post_after(
        &bus,
        &s.controller,
        "A concurrent status report",
        checkpoint.clone(),
        0,
    )
    .await
    .unwrap();
    check(&bus).await.unwrap();
    assert_eq!(owner_reports(&bus).await.len(), 2);

    // Restore the exact outbox contents at the first checkpoint after the competing
    // status. This is the durable state a crashed process leaves after publishing.
    let mut staged: serde_json::Value = serde_json::from_str(&staged).unwrap();
    let first_status = bus
        .owner_event_next(&status_subject(), 0)
        .await
        .unwrap()
        .unwrap();
    staged["pending"]["after"] = serde_json::json!(first_status.seq);
    bus.state_put(&key, &staged.to_string()).await.unwrap();
    owner::status_post(&bus, &s.controller, "A newer status report")
        .await
        .unwrap();
    drop(bus);
    let restarted = Bus::connect_url(&h.url, None).await.unwrap();
    check(&restarted).await.unwrap();
    let reports = owner_reports(&restarted).await;
    assert_eq!(reports.len(), 3, "the persisted report was already sent");
    assert!(reports[1].body.starts_with("Controller inbox overdue"));
    assert!(
        reports
            .iter()
            .all(|report| report.review_checkpoint == checkpoint)
    );

    // Simulate the end of the hourly window while the inbox remains overdue.
    let entry = restarted.state_get(&key).await.unwrap().unwrap();
    let mut record: serde_json::Value = serde_json::from_str(&entry.value).unwrap();
    record["last_alert"] = serde_json::json!(Utc::now() - chrono::Duration::hours(1));
    restarted
        .state_update(&key, &record.to_string(), entry.revision)
        .await
        .unwrap();
    check(&restarted).await.unwrap();
    check(&restarted).await.unwrap();
    let reports = owner_reports(&restarted).await;
    assert_eq!(reports.len(), 4);
    assert!(reports[3].body.starts_with("Controller inbox overdue"));
}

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
