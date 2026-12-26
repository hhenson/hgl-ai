//! What a seat's document keeps of turns and waits that are over (hgl-ai#2539). A
//! worker and a topic keep every end: `workers.rs` counts them.
use super::*;

/// The seat desk waits on `count` builds, `ask-0` the first.
async fn waits(h: &H, count: usize) {
    let task = json!({"repo":"demo","issue":12});
    let asks: Vec<_> = (0..count)
        .map(|n| json!({"kind":"build","id":format!("ask-{n}"),"task":task}))
        .collect();
    let seat = json!({"seat":{"kind":"control","name":"desk"},"asks":asks});
    let bridge = h.p.connect(&h.p.identity("bridge"));
    bridge.doc_create(SEAT, seat).await.unwrap();
}

/// End the wait `ask-<n>`: the request's id.
async fn end(h: &mut H, running: &mut Running, n: usize) -> String {
    let body = cancel(&format!("ask-{n}"), "desk");
    let id = h.p.ask("bridge", "run", body).unwrap();
    running.wait(|s| s.answered.contains(&id)).await;
    let reply = h.p.reply(&id).unwrap().body;
    assert_eq!(reply["state"], "done", "{reply}");
    id
}

/// The answer to the request `id` as the hub gives it a second time.
async fn again(h: &H, running: &mut Running, id: &str) -> Value {
    let mut stored = h.p.hub.stored().into_iter();
    let sent = stored.find(|s| {
        s.subject == "req.bridge.run" && s.decode().is_ok_and(|m| m.env.id.as_str() == id)
    });
    let sent = sent.unwrap();
    h.p.hub.inject(&sent.subject, sent.bytes);
    running
        .wait(|s| s.answered.iter().filter(|a| a.as_str() == id).count() == 2)
        .await;
    h.p.reply_last(id).unwrap().body
}

/// The document holds the receipts of `ids` and no other.
async fn assert_receipts(h: &H, ids: &[String]) {
    let record = h.record().await;
    let mut held: Vec<_> = record["wait_ends"].as_object().unwrap().keys().collect();
    let mut ids: Vec<_> = ids.iter().collect();
    held.sort();
    ids.sort();
    assert_eq!(held, ids);
}

#[tokio::test(start_paused = true)]
async fn the_33rd_ended_wait_drops_the_oldest_receipt() {
    let mut h = H::new(json!([])).await;
    waits(&h, 33).await;
    let mut running = h.start().await;
    let mut ids = Vec::new();
    for n in 0..33 {
        ids.push(end(&mut h, &mut running, n).await);
    }
    assert_receipts(&h, &ids[1..]).await;
    let before = h.record().await;
    let newest = again(&h, &mut running, &ids[32]).await;
    assert_eq!(newest["state"], "done", "{newest}");
    assert_eq!(newest["repeated"], true, "{newest}");
    let dropped = again(&h, &mut running, &ids[0]).await;
    assert_eq!(dropped["state"], "refused", "{dropped}");
    assert_eq!(h.record().await, before);
    running.stop().await.unwrap();
    h.check();
}

/// Two requests with a field that no contract bounds: each fits a message of the
/// hub, and both together no document.
#[tokio::test(start_paused = true)]
async fn large_cancellations_leave_a_small_document_and_are_still_known() {
    let mut h = H::new(json!([])).await;
    waits(&h, 2).await;
    let mut running = h.start().await;
    let mut ids = Vec::new();
    for ask in ["ask-0", "ask-1"] {
        let mut body = cancel(ask, "desk");
        body["later"] = json!("x".repeat(600_000));
        let id = h.p.ask("bridge", "run", body).unwrap();
        running.wait(|s| s.answered.contains(&id)).await;
        let reply = h.p.reply(&id).unwrap().body;
        assert_eq!(reply["state"], "done", "{reply}");
        ids.push(id);
    }
    assert_receipts(&h, &ids).await;
    let record = h.record().await;
    assert_eq!(record["asks"], json!([]));
    let written = h.p.hub.writes();
    let seat = written.iter().filter(|w| w.name == SEAT);
    let most = seat.map(|w| w.value.to_string().len()).max().unwrap();
    assert!(most < 10_000, "{most}");
    for id in &ids {
        let reply = again(&h, &mut running, id).await;
        assert_eq!(reply["state"], "done", "{reply}");
        assert_eq!(reply["repeated"], true, "{reply}");
    }
    assert_eq!(h.record().await, record);
    running.stop().await.unwrap();
    h.check();
}

/// The seat's lease is written again at each beat, after the figures are read.
async fn beat(h: &H) {
    let leases = |hub: &MemoryHub| hub.writes().iter().filter(|w| w.name == SEAT).count();
    let seen = leases(&h.p.hub);
    h.p.clock.advance(chrono::Duration::seconds(31));
    h.p.hub.until(|hub| leases(hub) > seen).await;
}

/// What health says of the figures in force.
async fn settings(h: &H) -> String {
    let hub = h.p.connect("operator");
    let until = h.p.clock.now() + chrono::Duration::hours(1);
    let draft = Draft::new("req.bridge.health", json!({}));
    let kit::Answer::Reply(m) = hub.request(draft, until).await.unwrap() else {
        panic!("no answer")
    };
    let checks = m.body["value"]["checks"].as_array().unwrap();
    let row = checks.iter().find(|c| c["name"] == "settings");
    row.unwrap().to_string()
}

#[tokio::test(start_paused = true)]
async fn a_lowered_number_of_receipts_holds_from_the_next_ended_wait() {
    let mut h = H::new(json!([])).await;
    waits(&h, 5).await;
    let opts = h.opts.clone();
    let file = opts.data_dir.join("host.toml");
    let set = |receipts: u32| {
        let (roles, data) = (opts.roles.display(), opts.data_dir.display());
        let text = format!(
            "[bridge]\nhost='{}'\nroles='{roles}'\ndata_dir='{data}'\n\
             [bridge.tuning]\nwait_receipts={receipts}\n",
            opts.host
        );
        std::fs::write(&file, text).unwrap();
    };
    set(4);
    let mut read = Options::load_from(&file).unwrap();
    read.tree = opts.tree.clone();
    let hub = h.p.connect(&h.p.identity("bridge"));
    let mut running = Bridge::start(hub, read, h.p.clock.now(), None)
        .await
        .unwrap();
    let mut ids = Vec::new();
    for n in 0..3 {
        ids.push(end(&mut h, &mut running, n).await);
    }
    set(2);
    beat(&h).await;
    assert_receipts(&h, &ids).await;
    ids.push(end(&mut h, &mut running, 3).await);
    assert_receipts(&h, &ids[2..]).await;
    for (bad, why) in [(0, "wait_receipts is 0"), (65, "wait_receipts is over 64")] {
        set(bad);
        beat(&h).await;
        let said = settings(&h).await;
        assert!(said.contains("wait_receipts 2,"), "{said}");
        assert!(said.contains(why), "{said}");
    }
    ids.push(end(&mut h, &mut running, 4).await);
    assert_receipts(&h, &ids[3..]).await;
    running.stop().await.unwrap();
    h.check();
}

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
