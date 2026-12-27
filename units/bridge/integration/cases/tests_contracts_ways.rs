/// Bound an event wait independently of the paused Tokio clock.
async fn await_way<T>(operation: &str, event: impl std::future::Future<Output = T>) -> T {
    const LIMIT: std::time::Duration = std::time::Duration::from_secs(90);
    let (cancel, cancelled) = std::sync::mpsc::channel::<()>();
    let (expired, watchdog) = tokio::sync::oneshot::channel();
    let _ = std::thread::spawn(move || {
        // test-sleeps: exception: real-time hang guard for a paused contract event wait
        if cancelled.recv_timeout(LIMIT) == Err(std::sync::mpsc::RecvTimeoutError::Timeout) {
            let _ = expired.send(());
        }
    });
    let result = tokio::select! {
        biased;
        value = event => value,
        _ = watchdog => panic!("waiting for {operation} exceeded {LIMIT:?}"),
    };
    drop(cancel);
    result
}

#[cfg(feature = "integration")]
#[tokio::test(start_paused = true)]
async fn deliver_takes_one_note_past_the_hold_of_a_control_seat() {
    let mut h = H::new(json!([hold()])).await;
    let running = h.start().await;
    let first = h.send("first").await;
    let second = h.send("second").await;
    h.state("held", Some(2)).await;
    beat(&h).await;
    let row = listed(&h).await;
    for part in [
        "desk: held by hold 7 (maintenance)",
        "first --at none",
        "second --at none",
        "hgl-ai bridge override deliver|move|drop NOTE --at REVISION --reason REASON",
    ] {
        assert!(row.contains(part), "{row}");
    }
    let body = override_of("deliver", at("second", "none"));
    let asked = ask(&h, "r1", body.clone());
    wrote_doc(&h, &note_doc("second"), |d| {
        d["overrides"][0]["way"] == "deliver"
    })
    .await;
    beat(&h).await;
    h.ack(&second).await;
    let reply = answer(&h, asked).await;
    assert_eq!(reply["state"], "done", "{reply}");
    let doc = h.doc(&note_doc("second")).await;
    assert_eq!(doc["end"]["kind"], "turn");
    assert_eq!(
        doc["overrides"],
        json!([{"request":"r1","way":"deliver","outcome":"done"}])
    );
    let record = record(&h, "r1").await;
    assert_eq!(record["before"], Value::Null);
    assert_eq!(record["set_aside"][0], "the dispatch hold of desk");
    // Once: the other note waits on, and the request asked again acts no more.
    let again = answer(&h, ask(&h, "r1", body)).await;
    assert_eq!(again["state"], "done", "{again}");
    beat(&h).await;
    assert_eq!(h.roles.runs().len(), 1);
    assert!(!h.p.hub.events(&first).contains(&Ev::Ack));
    running.stop().await.unwrap();
    h.check();
}

/// A note about a task, which goes to the seat's topic.
#[cfg(feature = "integration")]
#[tokio::test(start_paused = true)]
async fn deliver_takes_one_note_of_a_topic_past_its_hold() {
    let mut h = H::new(json!([hold()])).await;
    let running = h.start().await;
    let first = h.send_task("first").await;
    let second = h.send_task("second").await;
    h.state("held", Some(2)).await;
    done(&h, "r1", override_of("deliver", at("second", "none"))).await;
    h.ack(&second).await;
    let doc = h.doc(TOPIC).await;
    assert_eq!(doc["turns"][0]["body"]["notes"][0]["id"], "second");
    assert_eq!(h.roles.runs().len(), 1);
    assert!(!h.p.hub.events(&first).contains(&Ev::Ack));
    running.stop().await.unwrap();
    h.check();
}

/// A hold of the control seat keeps an old note while its task is closed, opened again
/// and bound anew (hgl-ai#4612). `delivered`: the operator lets the closure and the new
/// life's sign-off pass it. Else all three wait for the end of the hold.
async fn old_note_held_into_the_next_life(delivered: bool) {
    let mut w = W::new().await;
    let running = await_way("bridge startup", w.start()).await;
    await_way(
        "first worker life to clear",
        w.live_and_clear(here("impl", 1), "closed"),
    )
    .await;
    let open = w.h.send_task("open").await;
    await_way("open note acknowledgement", w.h.ack(&open)).await;
    let mut held = worker_rules();
    held["dispatch_hold"] = json!({"holds":[hold()]});
    w.h.change(held).await;
    await_way("desk hold", w.h.state("held", None)).await;
    let ran = w.roles.runs().len();
    let old = w.h.send_task("old").await;
    let coordinator = w.h.p.connect("coordinator");
    let send = async |kind: &str, id: &str| {
        let note = Draft::new(kind, json!({"text":id})).id(id).about(demo());
        coordinator.send_note("desk", note).await.unwrap().place
    };
    let closed = send("note.closed", "desk-closed").await;
    await_way("two held notes", w.h.state("held", Some(2))).await;
    if delivered {
        // The closure passes the hold and ends the topic, whose clearing drops it with
        // no turn: a `deliver` with no turn is answered as refused.
        let body = override_of("deliver", at("desk-closed", "none"));
        let why = refused(&w.h, "r1", body).await;
        assert!(why.contains("dropped before its turn"), "{why}");
        w.h.ack(&closed).await;
        assert_eq!(w.h.doc(TOPIC).await["cleared"], true);
    }
    let reply = await_way("second worker binding", w.ask(again(here("impl", 2)))).await;
    assert_eq!(reply["state"], "done", "{reply}");
    let sign = send("note.signoff", "sign").await;
    if delivered {
        let taken = |e: &Message| e.body["note"] == "sign" && e.body["state"] == "taken";
        let hub = &w.h.p.hub;
        hub.until(|hub| messages(hub, "evt.bridge.note").iter().any(taken))
            .await;
        done(&w.h, "r2", override_of("deliver", at("sign", "none"))).await;
        w.h.ack(&sign).await;
        assert!(!w.h.p.hub.events(&old).contains(&Ev::Ack));
    } else {
        await_way("three held notes", w.h.state("held", Some(3))).await;
        assert_eq!(w.roles.runs().len(), ran);
    }
    w.h.change(worker_rules()).await;
    for (id, place) in [("old", &old), ("desk-closed", &closed), ("sign", &sign)] {
        await_way(&format!("{id} acknowledgement"), w.h.ack(place)).await;
    }
    // Only the sign-off is of the new life. The old note ran in its own, or not at all.
    let mut runs = w.roles.runs().split_off(ran);
    let last = runs.pop().unwrap();
    assert_eq!(notes_of(std::slice::from_ref(&last)), ["sign"]);
    assert_eq!(last["life"], LIFE);
    assert_eq!(last["binding"]["number"], 2);
    let end = w.h.doc(&note_doc("old")).await["end"].clone();
    if delivered {
        assert!(runs.is_empty(), "{runs:?}");
        assert!(end["cleared"]["revision"].is_u64(), "{end}");
    } else {
        assert_eq!(notes_of(&runs), ["old"]);
        assert!(runs[0].get("life").is_none());
        assert_eq!(runs[0]["binding"]["number"], 1);
        assert_eq!(end["kind"], "turn");
    }
    let doc = w.h.doc(TOPIC).await;
    assert_eq!(doc["life"], LIFE);
    assert!(doc.get("cleared").is_none() && doc.get("ended").is_none());
    await_way("bridge shutdown", running.stop()).await.unwrap();
    w.check();
}

#[cfg(feature = "integration")]
#[tokio::test(start_paused = true)]
async fn a_note_ahead_of_a_held_closure_takes_no_later_life() {
    old_note_held_into_the_next_life(false).await;
}

/// The topic was cleared before the hold, so the closure behind the note is of the new
/// life, which the note opens. The implementor's own closure has not come yet.
#[cfg(feature = "integration")]
#[tokio::test(start_paused = true)]
async fn a_note_ahead_of_the_next_lifes_closure_opens_a_cleared_topic() {
    let mut w = W::new().await;
    let running = w.start().await;
    w.live_and_clear(here("impl", 1), "closed").await;
    let coordinator = w.h.p.connect("coordinator");
    let send = async |kind: &str, id: &str| {
        let note = Draft::new(kind, json!({"text":id})).id(id).about(demo());
        coordinator.send_note("desk", note).await.unwrap().place
    };
    w.h.ack(&w.h.send_task("open").await).await;
    w.h.ack(&send("note.closed", "desk-closed").await).await;
    let reply = w.ask(again(here("impl", 2))).await;
    assert_eq!(reply["state"], "done", "{reply}");
    let ran = w.roles.runs().len();
    let mut held = worker_rules();
    held["dispatch_hold"] = json!({"holds":[hold()]});
    w.h.change(held).await;
    w.h.state("held", None).await;
    let next = w.h.send_task("next").await;
    let closed = send("note.closed", "desk-closed-again").await;
    w.h.state("held", Some(2)).await;
    assert_eq!(w.roles.runs().len(), ran);
    w.h.change(worker_rules()).await;
    w.h.ack(&next).await;
    w.h.ack(&closed).await;
    let runs = w.roles.runs().split_off(ran);
    assert_eq!(notes_of(&runs), ["next"]);
    assert_eq!(runs[0]["life"], LIFE);
    assert_eq!(runs[0]["binding"]["number"], 2);
    // That closure ended the new life, and not the one before once more.
    let doc = w.h.doc(TOPIC).await;
    assert_eq!(doc["cleared"], true);
    assert_eq!(doc["life"], LIFE);
    assert_eq!(doc["ended"]["seq"], closed.seq);
    running.stop().await.unwrap();
    w.check();
}

#[cfg(feature = "integration")]
#[tokio::test(start_paused = true)]
async fn a_note_that_a_delivered_closure_passed_is_dropped_in_the_next_life() {
    old_note_held_into_the_next_life(true).await;
}

#[cfg(feature = "integration")]
#[tokio::test(start_paused = true)]
async fn deliver_takes_one_note_of_a_worker_past_its_hold() {
    let mut w = W::new().await;
    w.roles.answers(quiet());
    let running = w.start().await;
    w.bind("impl", 1).await;
    w.h.change(held_workers()).await;
    w.h.state("held", None).await;
    let first = w.assign("first").await;
    let second = w.assign("second").await;
    w.beats(2).await;
    assert!(w.roles.runs().is_empty());
    let row = listed(&w.h).await;
    assert!(row.contains("worker.impl.demo.12: held by hold 7"), "{row}");
    let body = override_of("deliver", at("second", "none"));
    done(&w.h, "r1", body).await;
    w.h.ack(&second).await;
    assert_eq!(notes_of(&w.roles.runs()), ["second"]);
    assert!(!w.h.p.hub.events(&first).contains(&Ev::Ack));
    running.stop().await.unwrap();
    w.check();
}

#[cfg(feature = "integration")]
#[tokio::test(start_paused = true)]
async fn deliver_takes_one_note_past_a_login_that_is_signed_out() {
    let mut w = W::new().await;
    let out = json!({"code":"not_signed_in","error":"not signed in"});
    std::fs::write(w.h.opts.data_dir.join("usage.login"), out.to_string()).unwrap();
    // A writer's turn with no round end would owe one, which runs alone after it.
    w.roles.answers(wrote(H1));
    let running = w.start().await;
    w.bind("impl", 1).await;
    let place = w.assign("first").await;
    w.beats(2).await;
    assert!(w.roles.runs().is_empty());
    let row = listed(&w.h).await;
    assert!(row.contains("login login"), "{row}");
    done(&w.h, "r1", override_of("deliver", at("first", "none"))).await;
    w.h.ack(&place).await;
    assert_eq!(notes_of(&w.roles.runs()), ["first"]);
    running.stop().await.unwrap();
    w.check();
}

/// The note that nothing can start is given up, whole and with its reason, and
/// the one behind it goes on.
#[cfg(feature = "integration")]
#[tokio::test(start_paused = true)]
async fn drop_gives_a_note_up_and_the_next_one_goes_on() {
    let mut h = H::new(json!([hold()])).await;
    let running = h.start().await;
    let stuck = h.send("stuck").await;
    let next = h.send("next").await;
    h.state("held", Some(2)).await;
    let changed = done(&h, "r1", override_of("drop", at("stuck", "none"))).await;
    assert_eq!(changed["aside"], "stuck");
    beat(&h).await;
    h.ack(&stuck).await;
    let doc = h.doc(&note_doc("stuck")).await;
    assert_eq!(doc["end"]["kind"], "drop");
    assert_eq!(doc["end"]["request"], "r1");
    let kept = h.doc("doc.bridge.aside.stuck").await;
    assert_eq!(kept["message"]["body"]["text"], "private");
    assert!(kept.get("skip").is_none());
    let ended = h.events("evt.bridge.note");
    let ended = ended
        .iter()
        .find(|e| e.body["note"] == "stuck" && e.body["state"] == "ended")
        .unwrap();
    assert_eq!(ended.body["reason"], "it stands still");
    h.change(rules(json!([]))).await;
    h.ack(&next).await;
    assert_eq!(h.roles.runs().len(), 1);
    // It is over for good.
    let why = refused(&h, "r2", override_of("deliver", at("stuck", "none"))).await;
    assert_eq!(why, "stuck waits no longer: it was dropped");
    running.stop().await.unwrap();
    h.check();
}

/// A note's document that cannot be read holds that note alone.
#[cfg(feature = "integration")]
#[tokio::test(start_paused = true)]
async fn drop_gets_past_a_document_that_cannot_be_read() {
    let h = H::new(json!([])).await;
    let bad = json!({"note":"bad","seat":"desk"});
    let hub = h.p.connect(&h.p.identity("bridge"));
    let revision = hub.doc_create(&note_doc("bad"), bad.clone()).await.unwrap();
    let running = h.start().await;
    let place = h.send("bad").await;
    let next = h.send("next").await;
    h.ack(&next).await;
    beat(&h).await;
    let row = listed(&h).await;
    let of = format!("bad --at {}", revision.0);
    assert!(
        row.contains("its document cannot be read") && row.contains(&of),
        "{row}"
    );
    let why = refused(&h, "r1", override_of("deliver", at("bad", revision.0))).await;
    assert!(why.contains("hgl-ai bridge override drop bad"), "{why}");
    done(&h, "r2", override_of("drop", at("bad", revision.0))).await;
    beat(&h).await;
    h.ack(&place).await;
    assert_eq!(h.roles.runs().len(), 1);
    assert_eq!(h.doc(&note_doc("bad")).await["end"]["kind"], "drop");
    assert_eq!(record(&h, "r2").await["before"], bad);
    running.stop().await.unwrap();
}

/// The seat that has the note is held. Another one takes it, once, and the
/// first one's wait for the answer that it brings is over.
#[cfg(feature = "integration")]
#[tokio::test(start_paused = true)]
async fn move_gives_a_note_and_the_wait_it_answers_to_another_control_seat() {
    let mut h = H::new(json!([])).await;
    h.change(with_deputy(json!([hold()]))).await;
    let bridge = h.p.connect(&h.p.identity("bridge"));
    let ask = json!({"kind":"question","id":"q-0123abcd"});
    let desk = json!({"seat":{"kind":"control","name":"desk"},"asks":[ask]});
    bridge.doc_create(SEAT, desk).await.unwrap();
    let running = h.start().await;
    h.state("held", None).await;
    let owner = h.p.connect(&h.p.identity("owner"));
    let about = kit::About {
        ask: Some("q-0123abcd".into()),
        ..Default::default()
    };
    let said = Draft::new("note.answer", json!({"text":"yes"}))
        .id("one")
        .about(about);
    let place = owner.send_note_to(&seat("desk"), said).await.unwrap().place;
    h.state("held", Some(1)).await;
    let mut body = override_of("move", at("one", "none"));
    body["value"] = json!(seat("deputy"));
    done(&h, "r1", body.clone()).await;
    // The first copy is settled at the beat after the turn that took the note began.
    wrote_doc(&h, &note_doc("one"), |d| d["end"]["kind"] == "turn").await;
    beat(&h).await;
    h.ack(&place).await;
    // The played roles is a process of its own: its run is written by the time that the
    // copy of the turn is settled, at the turn's end.
    let copies = messages(&h.p.hub, "note.control.deputy");
    assert_eq!(copies.len(), 1);
    h.ack(&copies[0].place).await;
    let runs = h.roles.runs();
    assert_eq!(runs.len(), 1);
    let request = &runs[0]["request"];
    assert_eq!(request["seat"], json!(seat("deputy")));
    assert_eq!(request["notes"][0]["note"]["env"]["id"], "one");
    let doc = h.doc(&note_doc("one")).await;
    assert_eq!(doc["seat"], json!(seat("deputy")));
    assert_eq!(doc["moves"][0]["request"], "r1");
    assert_eq!(h.record().await["asks"], json!([]));
    body["value"] = json!(seat("nobody"));
    let why = refused(&h, "r2", body).await;
    assert!(why.contains("waits no longer"), "{why}");
    running.stop().await.unwrap();
    h.check();
}

/// The host of the worker is away. A worker of the same task on this one takes
/// its note, and no worker of another task does.
#[cfg(feature = "integration")]
#[tokio::test(start_paused = true)]
async fn move_gives_a_note_of_an_away_host_to_a_worker_of_its_task() {
    let mut w = W::new().await;
    w.roles.answers(quiet());
    let bindings = json!([{"number":1,"host":"second","account":"other","model":"model-b",
        "level":"task-only","proven":true,"step":"seeded"}]);
    let bridge = w.h.p.connect(&w.h.p.identity("bridge"));
    let away = json!({"seat":worker("impl"),"repo":"demo","issue":12,"bindings":bindings});
    bridge.doc_create(DOC, away).await.unwrap();
    let running = w.start().await;
    w.bind("debug", 1).await;
    note(&w.h, &worker("impl"), "one").await;
    w.beats(2).await;
    assert!(w.roles.runs().is_empty());
    let mut body = override_of("move", at("one", "none"));
    body["value"] = json!({"kind":"worker","role":"debug","repo":"demo","issue":13});
    let why = refused(&w.h, "r1", body.clone()).await;
    assert!(why.contains("a worker of another task"), "{why}");
    body["value"] = json!(worker("debug"));
    done(&w.h, "r2", body).await;
    let end = |d: &Value| d["end"]["kind"] == "turn";
    w.until(&note_doc("one"), end).await;
    w.until("doc.bridge.seat.worker.debug.demo.12", |d| {
        d["turns"][0]["published"] == true
    })
    .await;
    let runs = w.roles.runs();
    assert_eq!(notes_of(&runs), ["one"]);
    assert_eq!(runs[0]["seat"], json!(worker("debug")));
    running.stop().await.unwrap();
    w.check();
}

/// Moved away and back before a turn: one turn, at the first seat.
#[cfg(feature = "integration")]
#[tokio::test(start_paused = true)]
async fn a_note_moved_away_and_back_has_one_turn() {
    let mut h = H::new(json!([])).await;
    h.change(with_deputy(json!([hold_all()]))).await;
    let running = await_way("bridge startup", h.start()).await;
    let place = note_about(&h, &seat("desk"), "one", Default::default()).await;
    await_way("one held note", h.state("held", Some(1))).await;
    let mut body = override_of("move", at("one", "none"));
    body["value"] = json!(seat("deputy"));
    let changed = await_way("move to deputy", done(&h, "r1", body.clone())).await;
    body["item"]["at"] = changed["revision"].clone();
    body["value"] = json!(seat("desk"));
    await_way("move back to desk", done(&h, "r2", body)).await;
    await_way("control seat lease write", beat(&h)).await;
    h.change(with_deputy(json!([]))).await;
    await_way("moved note acknowledgement", h.ack(&place)).await;
    await_way("control seat lease write", beat(&h)).await;
    let runs = h.roles.runs();
    assert_eq!(runs.len(), 1);
    assert_eq!(runs[0]["request"]["seat"], json!(seat("desk")));
    await_way("bridge shutdown", running.stop()).await.unwrap();
    h.check();
}

/// The other seat has its turn for the moved reply, or the operator dropped it there,
/// and the first seat's hold ends before its next beat: the wait that the reply
/// answers is over there too.
#[cfg(feature = "integration")]
#[tokio::test(start_paused = true)]
async fn a_moved_reply_with_an_end_ends_its_wait_at_the_seat_whose_hold_ends() {
    let _tree = scope::shared(&contracts(), false);
    let task = || Some(json!({"repo":"demo","issue":12}));
    for (task, end) in [
        (None, "turn"),
        (task(), "turn"),
        (None, "drop"),
        (task(), "drop"),
    ] {
        let mut h = H::new(json!([])).await;
        let held = match end {
            "turn" => hold_of(json!(seat("desk"))),
            _ => hold_all(),
        };
        h.change(with_deputy(json!([held]))).await;
        // Of the seat's own document, as one from before its topics is.
        let mut row = json!({"kind":"build","id":ASK,"ref":"20261217-000000-aaaaaa",
            "purpose":"iterate","expected":"build","turn":"20261217T000000Z-gone"});
        let mut about = json!({"ask":ASK});
        if let Some(task) = &task {
            row["task"] = task.clone();
            about = json!({"repo":"demo","issue":12,"ask":ASK});
        }
        let bridge = h.p.connect(&h.p.identity("bridge"));
        let desk = json!({"seat":seat("desk"),"asks":[row]});
        bridge.doc_create(SEAT, desk).await.unwrap();
        let built = builder_wrote(&h.p, &json!(seat("desk")), ASK, &row, "pass").await;
        let running = h.start().await;
        h.state("held", None).await;
        let reply = Draft::new("note.build", built)
            .id("built")
            .about(serde_json::from_value(about).unwrap());
        let builder = h.p.connect(&h.p.identity("builder"));
        let place = builder
            .send_note_to(&seat("desk"), reply)
            .await
            .unwrap()
            .place;
        h.state("held", Some(1)).await;
        let mut body = override_of("move", at("built", "none"));
        body["value"] = json!(seat("deputy"));
        let asked = ask(&h, "r1", body);
        let note = note_doc("built");
        if end == "drop" {
            wrote_doc(&h, &note, |d| d["moves"][0]["request"] == "r1").await;
            let now = bridge.doc_get(&note).await.unwrap().unwrap().revision.0;
            let dropped = ask(&h, "r2", override_of("drop", at("built", now)));
            let reply = dropped.await.unwrap();
            assert_eq!(reply["state"], "done", "{reply}");
        }
        wrote_doc(&h, &note, |d| d["end"]["kind"] == end).await;
        // No beat has come since the move.
        h.change(with_deputy(json!([]))).await;
        h.state("waiting", None).await;
        beat(&h).await;
        h.ack(&place).await;
        beat(&h).await;
        assert_eq!(h.record().await["asks"], json!([]), "{task:?} {end}");
        let reply = answer(&h, asked).await;
        assert_eq!(reply["state"], "done", "{reply}");
        // What waited behind it goes on.
        let next = h.send("next").await;
        h.ack(&next).await;
        running.stop().await.unwrap();
        h.check();
    }
}

/// The move refused the `deliver`. The seat was busy and had read it, and the
/// note came back before its next beat: it waits for the hold as any other.
#[cfg(feature = "integration")]
#[tokio::test(start_paused = true)]
async fn a_deliver_that_a_move_refused_passes_no_hold_when_the_note_is_back() {
    let topic = || Seat::Topic {
        name: "desk".into(),
        repo: "demo".into(),
        issue: 12,
    };
    for (to, about) in [
        (worker("impl"), demo()),
        (topic(), demo()),
        (seat("desk"), Default::default()),
    ] {
        let mut w = W::new().await;
        let mut rules = worker_rules();
        rules["seat"] = with_deputy(json!([]))["seat"].clone();
        w.h.change(rules.clone()).await;
        w.roles.answers(quiet());
        w.roles.hold(1);
        let running = w.start().await;
        w.bind("impl", 1).await;
        note_about(&w.h, &to, "first", about.clone()).await;
        w.h.p
            .hub
            .until(|hub| !messages(hub, "evt.bridge.turn").is_empty())
            .await;
        rules["dispatch_hold"] = json!({"holds":[hold_all()]});
        w.h.change(rules.clone()).await;
        let place = note_about(&w.h, &to, "one", about).await;
        let taken = |hub: &MemoryHub| {
            let notes = messages(hub, "evt.bridge.note");
            notes.iter().any(|m| m.body["note"] == "one")
        };
        w.h.p.hub.until(taken).await;
        let deliver = ask(&w.h, "r1", override_of("deliver", at("one", "none")));
        let doc = note_doc("one");
        wrote_doc(&w.h, &doc, |d| d["overrides"][0]["way"] == "deliver").await;
        w.beats(2).await;
        // Both moves come between two beats.
        for (id, seat) in [("r2", seat("deputy")), ("r3", to.clone())] {
            let hub = w.h.p.connect(&w.h.p.identity("bridge"));
            let now = hub.doc_get(&doc).await.unwrap().unwrap().revision.0;
            let mut body = override_of("move", at("one", now));
            body["value"] = json!(seat);
            if matches!(seat, Seat::Topic { .. }) {
                body["value"] = json!(self::seat("desk"));
            }
            let reply = ask(&w.h, id, body).await.unwrap();
            assert_eq!(reply["state"], "done", "{reply}");
        }
        let turn = w.turns("started")[0].body["id"].clone();
        w.end_turn(&turn).await;
        w.h.p
            .hub
            .until(|hub| {
                let turns = messages(hub, "evt.bridge.turn");
                turns.iter().any(|t| t.body["phase"] != "started")
            })
            .await;
        w.beats(2).await;
        assert_eq!(notes_of(&w.roles.runs()), ["first"], "{to:?}");
        assert!(w.h.doc(&doc).await.get("end").is_none());
        let reply = answer(&w.h, deliver).await;
        assert_eq!(reply["state"], "refused", "{reply}");
        // It goes on with the others, once.
        rules["dispatch_hold"] = json!({"holds":[]});
        w.h.change(rules).await;
        w.h.ack(&place).await;
        // The end of a cut turn has a run alone, which has no note.
        let mut ran = notes_of(&w.roles.runs());
        ran.retain(|id| !id.is_null());
        assert_eq!(ran, ["first", "one"], "{to:?}");
        running.stop().await.unwrap();
        w.check();
    }
}

/// Another note's drop under this note's key says nothing of this note.
#[cfg(feature = "integration")]
#[tokio::test(start_paused = true)]
async fn another_notes_drop_ends_no_note() {
    let h = H::new(json!([])).await;
    let other = json!({"note":"other","seat":seat("desk"),
        "end":{"kind":"drop","request":"r9","at":"20261219T120000Z"},
        "overrides":[{"request":"r9","way":"drop","outcome":"done"}]});
    let hub = h.p.connect(&h.p.identity("bridge"));
    let revision = hub.doc_create(&note_doc("one"), other).await.unwrap();
    let running = await_way("bridge startup", h.start()).await;
    let place = h.send("one").await;
    let next = h.send("next").await;
    await_way("next note acknowledgement", h.ack(&next)).await;
    await_way("control seat lease write", beat(&h)).await;
    await_way("control seat lease write", beat(&h)).await;
    assert!(!h.p.hub.events(&place).contains(&Ev::Ack));
    let row = await_way("operator listing", listed(&h)).await;
    assert!(
        row.contains(&format!("one --at {}", revision.0)) && row.contains("cannot be read"),
        "{row}"
    );
    await_way(
        "drop override",
        done(&h, "r1", override_of("drop", at("one", revision.0))),
    )
    .await;
    await_way("control seat lease write", beat(&h)).await;
    await_way("dropped note acknowledgement", h.ack(&place)).await;
    assert_eq!(h.roles.runs().len(), 1);
    await_way("bridge shutdown", running.stop()).await.unwrap();
}

#[cfg(feature = "integration")]
#[tokio::test(start_paused = true)]
async fn a_tree_is_removed_only_after_the_turn_in_it() {
    let mut w = W::new().await;
    let trees = Trees::default();
    w.h.opts.played_tree = Some(trees.played(false));
    w.roles.answers(quiet());
    w.roles.hold(1);
    let running = await_way("bridge startup", w.start()).await;
    await_way("worker binding", w.bind("impl", 1)).await;
    let place = w.assign("first").await;
    let turn = await_way(
        "worker turn to start",
        w.until(DOC, |d| d["turn"]["id"].is_string()),
    )
    .await["turn"]["id"]
        .clone();
    let tree = format!("{PLAYED_HOST}=demo=12");
    let body = override_of("tree-remove", json!({"id":tree,"host":PLAYED_HOST}));
    let why = await_way("tree removal refusal", refused(&w.h, "r1", body.clone())).await;
    let end = format!("`hgl-ai bridge end turn {} ", turn.as_str().unwrap());
    assert!(why.contains(&end), "{why}");
    assert!(trees.asked().is_empty());
    await_way("end-turn reply", w.end_turn(&turn)).await;
    await_way("assignment acknowledgement", w.h.ack(&place)).await;
    await_way(
        "worker turn to clear",
        w.until(DOC, |d| d.get("turn").is_none()),
    )
    .await;
    await_way("tree removal after the turn", done(&w.h, "r2", body)).await;
    assert_eq!(trees.asked(), [format!("remove {tree} --salvage --json")]);
    await_way("bridge shutdown", running.stop()).await.unwrap();
    w.check();
}

/// The work is pushed, and no release test passes, so no Ready goes out. The operator's
/// `ready` starts a turn of the implementor that says so, though its seat is held.
#[cfg(feature = "integration")]
#[tokio::test(start_paused = true)]
async fn ready_publishes_the_ready_that_a_test_holds_back_under_a_hold() {
    let mut w = W::new().await;
    let running = w.start().await;
    w.bind("impl", 1).await;
    let place = w.assign("first").await;
    w.h.ack(&place).await;
    pull(&w.h, H1).await;
    w.h.change(held_workers()).await;
    w.h.state("held", None).await;
    // The first try finds the tree elsewhere, and its reason is the refusal.
    w.roles.answer(2, failed(quiet()));
    let reply = ready_ran(&w, "r1").await;
    assert_eq!(reply["state"], "refused", "{reply}");
    let why = reply["reason"].as_str().unwrap();
    assert!(why.contains("made no Ready: push refused"), "{why}");
    assert!(w.h.events("evt.roles.ready").is_empty());

    let about = json!({"repo":"demo","issue":12,"head":H1});
    let body = json!({"text":"[codex] Ready: demo#44\n","branch":"q12","override":"r2"});
    // Roles names no pull request that no note named to it: the bridge does.
    let ready = json!({"kind":"evt.roles.ready","about":about,"body":body});
    w.roles
        .answer(3, json!({"outcome":"clean","messages":[ready]}));
    let reply = ready_ran(&w, "r2").await;
    assert_eq!(reply["state"], "done", "{reply}");
    let changed = record(&w.h, "r2").await;
    let sent = w.h.events("evt.roles.ready");
    assert_eq!(sent.len(), 1);
    assert_eq!(sent[0].body, body);
    assert_eq!(sent[0].env.about.as_ref().unwrap().pr, Some(44));
    assert_eq!(
        sent[0].env.about.as_ref().unwrap().head.as_deref(),
        Some(H1)
    );
    assert_eq!(sent[0].env.from_seat(), Some(worker("impl")));
    assert_eq!(changed["after"]["ready"], sent[0].env.id);
    let set_aside = format!("the release tests of demo#12 at {H1}");
    assert_eq!(changed["set_aside"], json!([set_aside]));

    let runs = w.roles.runs();
    assert_eq!(runs.len(), 3);
    assert!(runs[2].get("notes").is_none());
    let asked = json!({"request":"r2","way":"ready","repo":"demo","issue":12,"head":H1});
    assert_eq!(runs[2]["override"], asked);
    let turns = w.h.events("evt.bridge.turn").into_iter();
    let turns: Vec<_> = turns.filter(|t| t.body["override"] == "r2").collect();
    let phases: Vec<_> = turns.iter().map(|t| &t.body["phase"]).collect();
    assert_eq!(phases, ["started", "ended"]);
    // Asked again it is answered from its record.
    done(&w.h, "r2", ready_at(H1, Some(44))).await;
    assert_eq!(w.h.events("evt.roles.ready").len(), 1);
    running.stop().await.unwrap();
    w.check();
}

/// The same for a close that has a last turn.
#[cfg(feature = "integration")]
#[tokio::test(start_paused = true)]
async fn a_closure_is_not_dropped_while_its_last_turn_is_admitted() {
    let mut w = W::new().await;
    let mut config = worker_rules();
    config["context"] = json!({"distil":["designer"]});
    w.h.change(config).await;
    w.roles.answers(json!({"outcome":"clean","messages":[],
        "run":{"session":"model-a-[desk-demo#12]","result_ok":true}}));
    let running = w.start().await;
    let open = w.h.send_task("open").await;
    w.h.ack(&open).await;
    // The claim creates the document. The turn's admission is its first update.
    let key = note_doc("closed");
    let admits = w.h.p.hub.gate(&format!("put:{key}"));
    let closed = Draft::new("note.closed", json!({"text":"Closed"}))
        .id("closed")
        .about(demo());
    let coordinator = w.h.p.connect("coordinator");
    let place = coordinator.send_note("desk", closed).await.unwrap().place;
    admits.reached().await;
    let bridge = w.h.p.connect(&w.h.p.identity("bridge"));
    let now = bridge.doc_get(&key).await.unwrap().unwrap().revision.0;
    let reply = ask(&w.h, "r1", override_of("drop", at("closed", now)));
    let reply = reply.await.unwrap();
    assert_eq!(reply["state"], "refused", "{reply}");
    admits.open();
    w.h.ack(&place).await;
    w.until(TOPIC, |d| d.get("cleared_by").is_some()).await;
    assert_eq!(w.h.doc(&key).await["end"]["kind"], "turn");
    assert_eq!(w.roles.runs().len(), 2);
    running.stop().await.unwrap();
    w.check();
}
