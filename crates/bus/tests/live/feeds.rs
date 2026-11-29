use super::*;

async fn owner_history_and_durable_feeds(layout: Layout) {
    let Some(hub) = Hub::start(layout) else {
        return;
    };
    let seat = hub.ready().await;
    let coord = hub.as_role(HubRole::Coord).await;
    let console = hub.as_role(HubRole::Console).await;
    let slack = hub.as_role(HubRole::Slack).await;
    let client = hub.admin_client().await;
    let admin = jetstream::new(client.clone());
    let mut stream = admin.get_stream(STREAM_OWNER).await.unwrap();
    let epoch = chrono::DateTime::UNIX_EPOCH;
    let status = "hgl.console.status";
    assert!(
        seat.history(STREAM_OWNER, status, epoch, 10)
            .await
            .unwrap()
            .is_empty()
    );

    let first = coord
        .publish_event_after(status, b"first", 0)
        .await
        .unwrap()
        .seq;
    let deleted = console
        .publish_event("hgl.owner.thread.other", b"other", "other")
        .await
        .unwrap()
        .seq;
    for n in 0..64 {
        coord
            .publish_event(
                "hgl.console.thread.other",
                b"unrelated",
                &format!("other-{n}"),
            )
            .await
            .unwrap();
    }
    let reply = slack
        .publish_event("hgl.owner.thread.a.slack.b.c.d", b"reply", "reply")
        .await
        .unwrap()
        .seq;
    let last = coord
        .publish_event(status, b"last", "last")
        .await
        .unwrap()
        .seq;
    assert_eq!(
        coord
            .owner_event_next(status, first)
            .await
            .unwrap()
            .unwrap()
            .seq,
        last
    );
    stream.delete_message(deleted).await.unwrap();
    let message = seat.owner_event_at(first).await.unwrap();
    assert_eq!(
        (
            message.seq,
            message.subject.as_str(),
            message.payload.as_slice()
        ),
        (first, status, b"first".as_slice())
    );
    assert!(seat.owner_event_at(deleted).await.is_err());
    assert_eq!(
        seat.history(
            STREAM_OWNER,
            status,
            message.time + chrono::Duration::nanoseconds(1),
            10
        )
        .await
        .unwrap()
        .iter()
        .map(|m| m.seq)
        .collect::<Vec<_>>(),
        [last],
    );
    let filters = vec![
        "hgl.*.status".into(),
        "hgl.owner.thread.a.slack.>".into(),
        status.into(),
    ];
    let mut requests = client
        .subscribe(format!("$JS.API.STREAM.MSG.GET.{STREAM_OWNER}"))
        .await
        .unwrap();
    client.flush().await.unwrap();
    for reader in [&seat, &coord, &console, &slack] {
        assert_eq!(
            reader
                .history_filtered(STREAM_OWNER, filters.clone(), epoch, 2)
                .await
                .unwrap()
                .iter()
                .map(|m| m.seq)
                .collect::<Vec<_>>(),
            [reply, last],
        );
    }
    client.flush().await.unwrap();
    requests.unsubscribe().await.unwrap();
    let mut count = 0;
    while let Some(request) = requests.next().await {
        let fields: serde_json::Value = serde_json::from_slice(&request.payload).unwrap();
        let filter = fields["next_by_subj"]
            .as_str()
            .expect("history request has a subject filter");
        assert!(filters.iter().any(|f| f == filter), "{filter}");
        count += 1;
    }
    assert_eq!(
        count, 24,
        "six matching reads per role, regardless of unrelated events"
    );
    let latest = console.owner_event_last(status).await.unwrap().unwrap();
    assert_eq!(latest.seq, last);
    let mut window = Vec::new();
    console
        .owner_window(filters, epoch, latest.time, |m| window.push(m.seq))
        .await
        .unwrap();
    assert_eq!(window, [first, reply]);
    assert_eq!(stream.info().await.unwrap().state.consumer_count, 0);

    let mut owner_feed = console
        .owner_feed("console", vec!["hgl.console.>".into()])
        .await
        .unwrap();
    let m = owner_feed.next(LONG).await.unwrap().unwrap();
    assert_eq!(m.seq, first);
    m.ack().await.unwrap();
    let mut slack_feed = slack
        .owner_feed(SLACK_FEED, vec![SLACK_OWNER_FILTER.into()])
        .await
        .unwrap();
    let m = slack_feed.next(LONG).await.unwrap().unwrap();
    assert_eq!(m.seq, reply);
    m.ack().await.unwrap();
    assert_eq!(
        stream
            .consumer_info(SLACK_FEED)
            .await
            .unwrap()
            .ack_floor
            .stream_sequence,
        reply
    );

    let link = "links.a.b";
    assert!(console.slack_get::<String>(link).await.unwrap().is_none());
    let revision = slack.slack_put(link, &"permalink", 0).await.unwrap();
    assert_eq!(
        console.slack_get::<String>(link).await.unwrap(),
        Some(("permalink".into(), revision)),
    );
}

live_cases! { shared_token: Token, single_account: Users, role_accounts: Accounts; {
    owner_history_and_durable_feeds,
} }
