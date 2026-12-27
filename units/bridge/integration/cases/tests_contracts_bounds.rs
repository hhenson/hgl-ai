/// A stop between the decision and the publishing, and one between that and the
/// mark. The end before, which was marked, went in the write that decided this one.
#[cfg(feature = "integration")]
#[tokio::test(start_paused = true)]
async fn an_end_takes_the_place_of_the_marked_one_and_a_cut_loses_neither() {
    let _tree = scope::shared(&contracts(), false);
    for published in [false, true] {
        let mut h = H::new(json!([])).await;
        let running = h.start().await;
        let place = h.send("earlier").await;
        h.ack(&place).await;
        let earlier = h.record().await["turns"][0]["id"].clone();
        let start = h.p.hub.gate(&format!("wrote:{SEAT}"));
        let place = h.send("cut").await;
        start.reached().await;
        let decide = h.p.hub.gate(&format!("wrote:{SEAT}"));
        start.open();
        decide.reached().await;
        let decided = h.record().await["turns"].clone();
        assert_eq!(decided.as_array().unwrap().len(), 1, "{decided}");
        assert_eq!(decided[0]["published"], false);
        let mark = h.p.hub.gate(&format!("put:{SEAT}"));
        if published {
            decide.open();
            mark.reached().await;
        }
        running.stop().await.unwrap();
        mark.open();
        let running = h.start().await;
        h.ack(&place).await;
        let kept = h.record().await["turns"].clone();
        assert_eq!(kept.as_array().unwrap().len(), 1, "{kept}");
        assert_eq!(kept[0]["id"], decided[0]["id"]);
        assert_eq!(kept[0]["published"], true);
        let events = h.events("evt.bridge.turn");
        let ends = events.iter().filter(|e| e.body["phase"] != "started");
        let ends: Vec<_> = ends.map(|e| json!(e.env.id)).collect();
        assert_eq!(ends, [earlier, decided[0]["id"].clone()]);
        assert_eq!(h.roles.runs().len(), 2);
        running.stop().await.unwrap();
        h.check();
    }
}
