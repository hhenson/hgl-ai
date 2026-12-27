use hgl_ai_kit::{hub::relay::RelayHub, testing::relay::PlayedRelay};
/// The record is bounded, and `show` has every word: long texts, and the messages that
/// the record no longer holds.
#[tokio::test]
async fn every_word_is_kept() {
    let fleet = Fleet::new().await;
    let mut up = fleet.start().await;
    fleet.question(&mut up).await;
    let long = format!("{}END", "w".repeat(200 << 10));
    fleet.said("r-long", say(Q, &long)).await;
    let texts = fleet.texts(Q).await;
    assert!(texts[0].len() <= 16 << 10 && texts[0].contains("shortened in the record"));
    let note = fleet.notes(1).await.remove(0);
    assert!(note.2["text"].as_str().unwrap().contains(&long));
    let mut expected = vec![long];
    for i in 0..60 {
        let text = format!("message {i}");
        fleet.said(&format!("r-{i}"), say(Q, &text)).await;
        expected.push(text);
    }
    let t = fleet.thread(Q).await;
    assert_eq!(
        (t["messages"].as_array().unwrap().len(), &t["older"]),
        (50, &json!(11))
    );
    let full = fleet.show(&["show", Q]).await.unwrap().value;
    let all = full["messages"].as_array().unwrap();
    let bodies: Vec<_> = all.iter().map(|m| m["body"].as_str().unwrap()).collect();
    assert_eq!(bodies, expected);
    assert!(full["older"].is_null() && full["cut"].is_null());

    // In a control seat's turn the bridge reads the record alone, and that is said.
    let bridge = fleet.bus.connect("bridge.host-a");
    fleet
        .bus
        .reads("bridge", &["doc.owner.thread.>".to_owned()]);
    let relay = PlayedRelay::serve(Arc::new(bridge), "seat-ctl", "controller", &[]).await;
    let relay = relay.unwrap();
    let hub = RelayHub::of(&relay.env(), Arc::new(fleet.clock.clone()));
    let hub = hub.unwrap().unwrap();
    let list = command::parse(&["list"]).unwrap();
    let list = command::read(&hub, &list, None).await.unwrap();
    assert!(list.text.starts_with(Q), "{}", list.text);
    let show = command::parse(&["show", Q]).unwrap();
    let shown = command::read(&hub, &show, None).await.unwrap();
    assert_eq!(shown.value, t);
    assert!(
        shown.text.contains("11 older messages are left out"),
        "{}",
        shown.text
    );

    // A request that the record has dropped is known too.
    let limits = Live::default().refresh().limits();
    let stored = fleet.bus.stored();
    let old = stored.iter().find_map(|m| {
        let m = m.decode().ok()?;
        (m.env.id == "r-3" && m.env.kind == "req.owner.answer").then_some(m)
    });
    let taken = store::take(fleet.owner().as_ref(), &old.unwrap(), &limits, None).await;
    let Ok(store::Outcome::Taken(taken)) = taken else {
        panic!("{taken:?}")
    };
    assert!(taken.repeated);
    assert_eq!(fleet.thread(Q).await["older"], 11);

    // More than a note holds is refused, and nothing is written.
    let huge = "\"".repeat(MAX_MESSAGE_BYTES / 2 - 2000);
    let refused = fleet.owner_says("console", "r-huge", say(Q, &huge)).await;
    assert!(refusal(&refused).contains("too long to deliver"));
    assert_eq!(fleet.thread(Q).await["older"], 11);
}
