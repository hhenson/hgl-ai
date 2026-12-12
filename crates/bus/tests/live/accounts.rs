use super::*;

#[tokio::test]
async fn tracked_send_distinguishes_a_rejected_note() {
    let Some(hub) = Hub::start(Layout::Accounts) else {
        return;
    };
    let seat = hub.ready().await;
    let denied = seat
        .send_tracked(&note("owner", "w1", "forbidden"))
        .await
        .unwrap_err();
    assert!(
        matches!(
            denied,
            hgl_ai_bus::NoteSendError::Rejected(BusError::Denied { .. })
        ),
        "{denied}"
    );

    let proxy = SlowAck::start(&hub.url).await;
    let sender = hub.connect_at(&proxy.url, HubRole::Seat).await;
    let n = note("w1", "w2", "delayed ack");
    proxy.delay_next_subject(n.subject(), Duration::from_secs(30));
    let delayed = sender.send_tracked(&n).await.unwrap_err();
    assert!(
        matches!(delayed, hgl_ai_bus::NoteSendError::Unconfirmed(_)),
        "{delayed}"
    );
    assert!(
        seat.send(&n).await.unwrap().duplicate,
        "the first send committed"
    );
}

#[tokio::test]
async fn accounts_verdict_keys_lists_live_matches_in_order() {
    let Some(hub) = Hub::start(Layout::Accounts) else {
        return;
    };
    let seat = hub.ready().await;
    let builder = hub.as_role(HubRole::Builder).await;
    for key in ["verdict.test.z", "verdict.other.a", "verdict.test.a"] {
        builder.verdict_put(key, "present").await.unwrap();
    }
    builder
        .verdict_put("verdict.test.deleted", "present")
        .await
        .unwrap();
    builder.verdict_del("verdict.test.deleted").await.unwrap();

    assert_eq!(
        seat.verdict_keys("verdict.test.").await.unwrap(),
        ["verdict.test.a", "verdict.test.z"],
    );
}

#[tokio::test]
async fn accounts_verdict_writes_report_permission_denied() {
    use hgl_ai_proto::build::KV_VERDICTS;

    let Some(hub) = Hub::start(Layout::Accounts) else {
        return;
    };
    let seat = hub.ready().await;
    let coord = hub.as_role(HubRole::Coord).await;
    let builder = hub.as_role(HubRole::Builder).await;
    let revision = builder
        .verdict_put("verdict.test.update", "present")
        .await
        .unwrap();
    builder
        .verdict_put("verdict.test.delete", "present")
        .await
        .unwrap();

    let (put, create, update, delete) = tokio::join!(
        seat.verdict_put("verdict.test.put", "forbidden"),
        seat.verdict_create("verdict.test.create", "forbidden"),
        seat.verdict_update("verdict.test.update", "forbidden", revision),
        coord.verdict_del("verdict.test.delete"),
    );
    for (key, error) in [
        ("verdict.test.put", put.unwrap_err()),
        ("verdict.test.create", create.unwrap_err()),
        ("verdict.test.update", update.unwrap_err()),
        ("verdict.test.delete", delete.unwrap_err()),
    ] {
        let expected = format!("{HUB_API_PREFIX}.$KV.{KV_VERDICTS}.{key}");
        assert!(
            matches!(&error, BusError::Denied { subject, .. } if subject == &expected),
            "{error:?}"
        );
    }
}
