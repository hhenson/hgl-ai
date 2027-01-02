/// Two builds of one idle implementor: the answer of one starts no turn that
/// changes the tree under the other. Both answered, each has its turn, and
/// the work queued before them comes last (item 1).
#[cfg(feature = "integration")]
#[tokio::test(start_paused = true)]
async fn a_worker_runs_only_once_every_build_it_awaits_is_answered() {
    let mut w = W::new().await;
    w.roles.answers(wrote(H1));
    let running = w.start().await;
    w.bind("impl", 1).await;
    // Written while no bridge runs: the next one reads both as it takes the
    // worker, and not from a watch that a note can overtake.
    running.stop().await.unwrap();
    w.amend(PLAYED_HOST, DOC, |d| {
        d["asks"] = json!([build(ASK), build(OTHER)])
    })
    .await;
    let running = w.start().await;
    let work = w.assign("work").await;
    let one = w.built(&worker("impl"), "one", ASK).await;
    w.taken("one").await;
    // Loop steps past the one that took it.
    w.bind("impl", 1).await;
    w.beats(2).await;
    assert!(w.roles.runs().is_empty());
    let doc = w.h.doc(DOC).await;
    assert!(doc.get("turn").is_none());
    assert_eq!(doc["asks"].as_array().unwrap().len(), 2);
    let two = w.built(&worker("impl"), "two", OTHER).await;
    for place in [&one, &two, &work] {
        w.h.ack(place).await;
    }
    assert_eq!(
        notes_of(&w.roles.runs()),
        [json!("one"), json!("two"), json!("work")]
    );
    assert_eq!(w.h.doc(DOC).await["asks"], json!([]));
    running.stop().await.unwrap();
    w.check();
}

/// The bridge stops between the end of the answer's note and the write that
/// ends its ask, and the hub lets the note go. The turn's reservation says
/// what it answered, to a restart and to a bind over it (item 2).
#[cfg(feature = "integration")]
#[tokio::test(start_paused = true)]
async fn an_ask_ends_with_its_admitted_answer_though_the_note_is_gone() {
    for displaced in [false, true] {
        let mut w = W::new().await;
        // A writer's turn with no round end would owe one, which runs alone after it.
        w.roles.answers(wrote(H1));
        let running = w.start().await;
        w.bind("impl", 1).await;
        w.amend(PLAYED_HOST, DOC, |d| d["asks"] = json!([build(ASK)]))
            .await;
        let starts = w.h.p.hub.gate(&format!("put:{DOC}"));
        w.built(&worker("impl"), "built", ASK).await;
        starts.reached().await;
        let settles = w.h.p.hub.gate(&format!("put:{DOC}"));
        starts.open();
        settles.reached().await;
        running.stop().await.unwrap();
        settles.open();
        let doc = w.h.doc(DOC).await;
        assert_eq!(doc["turn"]["answers"], json!([ASK]));
        assert_eq!(doc["asks"][0]["id"], ASK);
        let (running, theirs) = if displaced {
            let (second, theirs) = w.second_on(vec!["built"]).await;
            let mut over = there("impl", 2);
            over["over"] = json!(true);
            let reply = w.ask(over).await;
            assert_eq!(reply["state"], "done", "{reply}");
            (second, Some(theirs))
        } else {
            let hub = Lossy::new(&w, PLAYED_HOST, vec!["built"]);
            (w.start_on(hub, w.h.opts.clone()).await, None)
        };
        let doc = w.until(DOC, |d| d["turns"][0]["published"] == true).await;
        assert_eq!(doc["asks"], json!([]), "displaced: {displaced}");
        // Nothing holds the tree: the next work runs.
        let next = w.assign("next").await;
        w.h.ack(&next).await;
        let runs = theirs.as_ref().unwrap_or(&w.roles).runs();
        assert_eq!(notes_of(&runs), [json!("next")]);
        running.stop().await.unwrap();
        w.check();
    }
}

/// The forge refuses every path that a writer left: its round end commits
/// nothing, and the head that the repair starts at is the one the forge had
/// before. The repair is accepted, the debt stays owed there, and the
/// repair's push covers it (item 3).
#[cfg(feature = "integration")]
#[tokio::test(start_paused = true)]
async fn a_repair_of_refused_paths_alone_starts_at_the_head_before_them() {
    let mut w = W::new().await;
    let running = w.start().await;
    w.bind("impl", 1).await;
    let first = w.assign("first").await;
    w.h.ack(&first).await;
    let left = json!({"head":"START_HEAD","pushed":false,"refusal":"hook declined","commits":[]});
    w.roles.answer(
        2,
        failed(json!({"round_end":left,
            "run":{"session":"model-a-[impl-demo#12]","result_ok":true}})),
    );
    let mut alone = left.clone();
    alone["turn"] = json!("OWED_ID");
    alone["head"] = json!(H1);
    w.roles.answer(3, failed(json!({"owed_end":alone})));
    let mut repair = wrote(H2);
    repair["owed_end"] = paid(H1, false);
    repair["owed_end"]["commits"] = json!([]);
    w.roles.answer(4, repair);
    w.roles.hold(4);
    w.roles.pipes_reply(4);
    w.assign("owing").await;
    w.until(DOC, |d| d["turns"][2]["published"] == true).await;
    let next = w.assign("repair").await;
    let doc = w.until(DOC, |d| d["turn"]["prepared"].is_object()).await;
    let owing = &doc["turns"][1];
    assert_eq!(owing["body"]["start_head"], H1);
    assert!(owing["owed"].is_object() && owing["owed"].get("done").is_none());
    // That the forge has the head is no word on the paths left in the tree.
    assert_eq!(doc["turn"]["proved"], false);
    assert_eq!(doc["turn"]["start"]["start_head"], H1);
    assert!(w.turns("round-end-done").is_empty());
    let turn = doc["turn"]["id"].clone();
    w.h.until(|hub| {
        messages(hub, "evt.bridge.turn")
            .iter()
            .any(|t| t.body["id"] == turn)
    })
    .await;
    assert!(w.roles.replied(&w.h.p.hub, 4).await["accepted"].is_object());
    w.end_turn(&turn).await;
    w.h.ack(&next).await;
    let done = w.turns("round-end-done");
    assert_eq!(done.len(), 1);
    assert_eq!(done[0].body["from_turn"], owing["id"]);
    assert_eq!(done[0].body["end_head"], H1);
    running.stop().await.unwrap();
    w.check();
}

/// A close that fails before it acts, its preparation's exchange lost on
/// either side of the save, has not closed. It runs again with the handoff
/// kept, and each layer goes once (item 4).
#[cfg(feature = "integration")]
#[tokio::test(start_paused = true)]
async fn a_close_that_fails_before_it_acts_runs_again() {
    for saved in [false, true] {
        let mut w = W::new().await;
        let running = w.start().await;
        w.bind("impl", 1).await;
        let first = w.assign("first").await;
        w.h.ack(&first).await;
        w.roles
            .answers(json!({"outcome":"clean","place_removed":true,
                "messages":[layer("project"),layer("role")]}));
        if saved {
            w.h.p.hub.cut("evt.bridge.turn", 0);
        } else {
            // The start's write goes, and the save's does not.
            w.h.p.hub.cut(DOC, 1);
        }
        let landed = w
            .note("impl", "landed", "note.landed", json!({"text":"Landed"}))
            .await;
        w.h.ack(&landed).await;
        let doc = w.until(DOC, |d| d["closing"].is_object()).await;
        let end = &doc["turns"][1];
        assert_eq!(end["body"]["outcome"], "prep-failed", "{end:#}");
        assert_eq!(end["prepared"] == true, saved, "{end:#}");
        assert!(w.roles.reply(2)["error"].is_string());
        assert!(doc.get("ended").is_none() && doc["handoff"].is_object());
        assert_eq!(w.h.doc(HANDOFF).await["role"]["head"], H1);
        assert!(w.layers().is_empty());
        w.beats(1).await;
        w.until(DOC, |d| d.get("cleared_by").is_some()).await;
        assert_eq!(w.layers(), [json!("project"), json!("role")]);
        running.stop().await.unwrap();
        w.check();
    }
}

/// A displaced note's copy at the old host is acknowledged whichever read of
/// the seat fails there while its command is out (item 6).
#[cfg(feature = "integration")]
#[tokio::test(start_paused = true)]
async fn a_displaced_note_is_acknowledged_by_both_hosts_through_a_lost_look_at_its_end() {
    displaced_through_each_lost_read(DOC, true).await;
}

/// The same while its start is under way, after the note's end is written.
#[cfg(feature = "integration")]
#[tokio::test(start_paused = true)]
async fn a_displaced_note_is_acknowledged_by_both_hosts_through_a_lost_look_at_its_start() {
    displaced_through_each_lost_read(DOC, false).await;
}

/// The same where the read of the note's own document fails.
#[cfg(feature = "integration")]
#[tokio::test(start_paused = true)]
async fn a_displaced_note_is_acknowledged_by_both_hosts_through_a_lost_look_at_the_note() {
    displaced_through_each_lost_read("doc.bridge.note.moved", false).await;
}

/// The order that hung (#3342): the other host ends the turn and takes its
/// copy first, and only then does the old host's look fail. The old host's
/// next beat looks again, and its copy is acknowledged.
#[cfg(feature = "integration")]
#[tokio::test(start_paused = true)]
async fn a_look_that_fails_after_the_other_host_ended_the_turn_is_taken_again_at_a_beat() {
    let mut w = W::new().await;
    w.roles.answers(quiet());
    let hub = Lossy::new(&w, PLAYED_HOST, vec![]);
    let running = w.start_on(hub.clone(), w.h.opts.clone()).await;
    let (second, _theirs) = w.second().await;
    w.bind("impl", 1).await;
    w.roles.hold(1);
    let place = w.assign("moved").await;
    w.until(DOC, |d| d["turn"]["prepared"].is_object()).await;
    hub.open.send_replace(false);
    hub.lose(DOC, 0);
    let mut over = there("impl", 2);
    over["over"] = json!(true);
    assert_eq!(w.ask(over).await["state"], "done");
    hub.made().await;
    w.until(DOC, |d| d["turns"][0]["published"] == true).await;
    w.acked_by(&place, 1).await;
    hub.open.send_replace(true);
    w.beats(1).await;
    w.acked_by(&place, 2).await;
    running.stop().await.unwrap();
    second.stop().await.unwrap();
    w.check();
}

/// A worker is set aside with a note that the hub has dropped, while an older reader's
/// note is still to come. The dropped one is not in the count of the inbox that is
/// opened again, so it does not stand for the other: that one keeps its place (#3539).
#[cfg(feature = "integration")]
#[tokio::test(start_paused = true)]
async fn a_dropped_note_hides_no_other_that_is_still_to_come() {
    use futures::StreamExt;
    use sha2::{Digest, Sha256};
    let mut w = W::new().await;
    w.roles.answers(wrote(H1));
    let running = w.start().await;
    w.bind("impl", 1).await;
    running.stop().await.unwrap();
    w.h.change(all_held()).await;
    let kept = w.assign("kept").await;
    let late = w.assign("late").await;
    // The stopped bridge's inbox had both. One comes at once, the other after more
    // than three beats.
    let reader = w.h.p.hub.connect(&format!("bridge.{PLAYED_HOST}"));
    let durable = format!("seat-{:x}", Sha256::digest("worker.impl.demo.12"));
    let mut inbox = reader.note_inbox(&durable, &worker("impl")).await.unwrap();
    let one = inbox.deliveries.next().await.unwrap().unwrap();
    let two = inbox.deliveries.next().await.unwrap().unwrap();
    assert_eq!((one.place(), two.place()), (&kept, &late));
    one.nak(std::time::Duration::ZERO).await.unwrap();
    two.nak(std::time::Duration::from_secs(120)).await.unwrap();
    drop(inbox);
    let new = w.assign("new").await;

    let hub = Lossy::new(&w, PLAYED_HOST, vec![]);
    let running = w.start_on(hub.clone(), w.h.opts.clone()).await;
    w.h.p.hub.until(|hub| held_with_two(hub) > 0).await;
    w.h.p.hub.remove(&kept);
    let before = held_with_two(&w.h.p.hub);
    hub.lose("doc.bridge.note.kept", 0);
    w.beats(1).await;
    hub.made().await;
    w.beats(1).await;
    w.h.p.hub.until(|hub| held_with_two(hub) > before).await;
    w.h.change(worker_rules()).await;
    // Loop steps past the end of the hold.
    w.bind("review", 1).await;
    w.beats(1).await;
    assert!(w.roles.runs().is_empty());
    w.beats(1).await;
    for place in [&kept, &late, &new] {
        w.acked_by(place, 1).await;
    }
    assert_eq!(notes_of(&w.roles.runs()), ["kept", "late", "new"]);
    running.stop().await.unwrap();
    w.check();
}

/// The hub has dropped a note that waits at a held worker, and then a read of the
/// note's document fails: at a beat, and as its turn is admitted. The worker keeps
/// the note through both, and each note has its turn, in order (#3539).
#[cfg(feature = "integration")]
#[tokio::test(start_paused = true)]
async fn a_worker_set_aside_keeps_the_notes_that_the_hub_dropped() {
    const NOTE: &str = "doc.bridge.note.kept";
    let mut w = W::new().await;
    // A writer's turn with no round end would owe one, which runs alone in between.
    w.roles.answers(wrote(H1));
    let hub = Lossy::new(&w, PLAYED_HOST, vec![]);
    let running = w.start_on(hub.clone(), w.h.opts.clone()).await;
    w.bind("impl", 1).await;
    w.h.change(all_held()).await;
    let kept = w.assign("kept").await;
    let later = w.assign("later").await;
    w.h.p.hub.until(|hub| held_with_two(hub) > 0).await;
    w.h.p.hub.remove(&kept);

    let before = held_with_two(&w.h.p.hub);
    hub.lose(NOTE, 0);
    w.beats(1).await;
    hub.made().await;
    w.beats(1).await;
    // It says so again once its inbox is open again.
    w.h.p.hub.until(|hub| held_with_two(hub) > before).await;
    hub.made.send_replace(false);
    hub.lose(NOTE, 0);
    w.h.change(worker_rules()).await;
    hub.made().await;
    w.beats(2).await;
    for place in [&kept, &later] {
        w.acked_by(place, 1).await;
        // The host's late inbox ends its own copy, and nobody returned one.
        let events = w.h.p.hub.events(place);
        let returned = events.iter().any(|e| matches!(e, Ev::Nak(_)));
        assert!(!returned, "{events:?}");
    }
    let runs = w.roles.runs();
    assert_eq!(notes_of(&runs), ["kept", "later"]);
    assert_eq!(runs[0]["notes"][0]["note"]["body"], json!({"text":"work"}));
    running.stop().await.unwrap();
    w.check();
}

/// A hub fault after a chore is that seat's alone. The loop of them all goes
/// on, and the chore comes again after a beat (#3342). Here the cleared
/// topic's removal from its seat's list fails.
#[cfg(feature = "integration")]
#[tokio::test(start_paused = true)]
async fn a_fault_after_a_chore_leaves_the_loop_running_and_is_made_good_at_a_beat() {
    let mut w = W::new().await;
    w.roles.answers(json!({"outcome":"clean","messages":[],
        "run":{"session":"model-a-[desk-demo#12]","result_ok":true}}));
    let running = w.start().await;
    let place = w.h.send_task("open").await;
    w.h.ack(&place).await;
    w.h.p.hub.cut(SEAT, 0);
    let note = Draft::new("note.landed", json!({"text":"Landed"}))
        .id("landed")
        .about(demo());
    let coordinator = w.h.p.connect("coordinator");
    let landed = coordinator.send_note("desk", note).await.unwrap().place;
    w.until(TOPIC, |d| d.get("cleared_by").is_some()).await;
    // Answered by a loop that still runs, after it took the chore's end.
    w.bind("review", 1).await;
    assert_eq!(w.h.record().await["topics"].as_array().unwrap().len(), 1);
    w.beats(1).await;
    w.until(SEAT, |d| d["topics"] == json!([])).await;
    w.h.ack(&landed).await;
    running.stop().await.unwrap();
    w.check();
}

/// A debt paid and not yet stated so keeps the tree: another worker starts
/// only once the done is on the hub, and it is paid once (item 7).
#[cfg(feature = "integration")]
#[tokio::test(start_paused = true)]
async fn a_tree_is_kept_until_the_done_of_its_debt_is_out() {
    let mut w = W::new().await;
    let running = w.start().await;
    w.bind("impl", 1).await;
    w.bind("review", 1).await;
    w.roles.answer(1, refused(H1));
    w.roles.answer(2, alone(H1));
    w.roles.answers(quiet());
    w.roles.hold(2);
    w.assign("owing").await;
    let doc = w.until(DOC, |d| d["turn"].get("owed").is_some()).await;
    let review = w
        .note("review", "look", "note.review", json!({"text":"look"}))
        .await;
    w.taken("look").await;
    w.h.p.hub.cut("evt.bridge.turn", 0);
    w.end_turn(&doc["turn"]["id"]).await;
    w.until(DOC, |d| d["turns"][0]["owed"]["done"]["published"] == false)
        .await;
    running.stop().await.unwrap();
    // The next bridge's first publication of it fails too.
    w.h.p.hub.cut("evt.bridge.turn", 0);
    let running = w.start().await;
    w.taken("look").await;
    w.bind("review", 1).await;
    w.bind("review", 1).await;
    assert!(w.turns("round-end-done").is_empty());
    assert_eq!(w.roles.runs().len(), 2);
    let reviewer = w.h.doc("doc.bridge.seat.worker.review.demo.12").await;
    assert!(reviewer.get("turn").is_none(), "{reviewer:#}");
    w.beats(1).await;
    w.h.ack(&review).await;
    let done = w.turns("round-end-done");
    assert_eq!(done.len(), 1);
    let started = w.turns("started").pop().unwrap();
    assert_eq!(started.body["seat"], json!(worker("review")));
    assert!(done[0].place.seq < started.place.seq);
    assert_eq!(
        notes_of(&w.roles.runs()),
        [json!("owing"), Value::Null, json!("look")]
    );
    running.stop().await.unwrap();
    w.check();
}

/// A result that only holds messages is an effect too: without a preparation
/// none goes out, an implementor's done or a close's layers, and the close
/// comes again (item 9).
#[cfg(feature = "integration")]
#[tokio::test(start_paused = true)]
async fn messages_alone_of_an_unprepared_turn_are_not_sent() {
    let mut w = W::new().await;
    let running = w.start().await;
    w.bind("impl", 1).await;
    let mut says = quiet();
    says["messages"] = json!([{"kind":"evt.roles.done","body":{"text":"done"}}]);
    w.roles.answer(1, says);
    w.roles.stops(1);
    let first = w.assign("first").await;
    w.h.ack(&first).await;
    let end = &w.turns("failed")[0].body;
    assert_eq!(end["error"], "the turn acted without preparing");
    assert!(w.h.events("evt.roles.done").is_empty());
    let closes = json!({"outcome":"clean","place_removed":true,"messages":[layer("project")]});
    w.roles.answers(closes);
    w.roles.stops(2);
    let landed = w
        .note("impl", "landed", "note.landed", json!({"text":"Landed"}))
        .await;
    w.h.ack(&landed).await;
    let doc = w.until(DOC, |d| d["closing"].is_object()).await;
    assert!(doc.get("ended").is_none());
    assert!(w.layers().is_empty());
    w.beats(1).await;
    w.until(DOC, |d| d.get("cleared_by").is_some()).await;
    assert_eq!(w.layers(), [json!("project")]);
    running.stop().await.unwrap();
    w.check();
}

/// A turn that prepared nothing states no handoff and no layers of its own.
/// The run alone of a debt has a handoff, and keeps it beside a message that
/// it may not send.
#[cfg(feature = "integration")]
#[tokio::test(start_paused = true)]
async fn an_unprepared_turn_hands_over_only_the_debt_that_it_recovered() {
    let mut w = W::new().await;
    let running = w.start().await;
    w.bind("impl", 1).await;
    let handoff = json!({"role":{"turn":"TURN_ID","head":H1,"commits":[H1],"asked":[]}});
    let mut states = quiet();
    states["handoff"] = handoff.clone();
    states["layers"] = json!({"core":H1,"project":H2,"role":H3});
    w.roles.answer(1, states);
    w.roles.stops(1);
    let first = w.assign("first").await;
    w.h.ack(&first).await;
    let doc = w.h.doc(DOC).await;
    assert!(doc.get("handoff").is_none(), "{doc:#}");
    assert!(doc["bindings"][0].get("layers").is_none(), "{doc:#}");

    w.roles.answer(2, refused(H1));
    let mut pays = alone(H1);
    pays["handoff"] = handoff;
    pays["messages"] = json!([{"kind":"evt.roles.done","body":{"text":"done"}}]);
    w.roles.answer(3, pays);
    w.assign("owing").await;
    let doc = w.until(DOC, |d| d["turns"][2]["published"] == true).await;
    let run = &doc["turns"][2]["body"];
    assert_eq!(run["error"], "the turn acted without preparing");
    assert_eq!(doc["turns"][1]["owed"]["done"]["body"]["end_head"], H1);
    assert_eq!(doc["handoff"]["turn"], run["id"]);
    assert_eq!(w.h.doc(HANDOFF).await["role"]["head"], H1);
    assert!(w.h.events("evt.roles.done").is_empty());
    running.stop().await.unwrap();
    w.check();
}

/// A turn that prepared to run no model and says that one ran is a crash. It
/// proves no binding and keeps no session (item 9).
#[cfg(feature = "integration")]
#[tokio::test(start_paused = true)]
async fn a_model_that_was_not_prepared_proves_no_binding() {
    let mut w = W::new().await;
    let running = w.start().await;
    w.bind("impl", 1).await;
    let path = contracts().join("roles/note.test.v1.examples/ok/ready-pass.json");
    let pass: Value = serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
    let mut ran = with_usage(H1);
    ran.as_object_mut().unwrap().remove("round_end");
    w.roles.answer(1, ran);
    let note = Draft::new("note.test", pass["body"].clone())
        .id("pass")
        .about(demo());
    let tester = w.h.p.connect("tester");
    let sent = tester.send_note_to(&worker("impl"), note).await.unwrap();
    w.h.ack(&sent.place).await;
    assert!(w.roles.reply(1)["accepted"].is_object());
    let end = &w.turns("failed")[0].body;
    assert_eq!(
        end["error"],
        "the turn ran a model that it had not prepared"
    );
    let doc = w.h.doc(DOC).await;
    assert_eq!(doc["bindings"][0]["proven"], false);
    assert!(doc["bindings"][0].get("session").is_none());
    assert!(w.h.events("evt.roles.run").is_empty());
    running.stop().await.unwrap();
    w.check();
}

/// The first writer states what the task was carried from, though the bind
/// that said so never ran a turn and a later one repeats none of it, or the
/// head alone (item 12).
#[cfg(feature = "integration")]
#[tokio::test(start_paused = true)]
async fn a_rebind_before_the_first_writer_keeps_what_was_carried() {
    for repeats in [false, true] {
        let mut w = W::new().await;
        let running = w.start().await;
        let mut carries = here("impl", 1);
        carries["carried"] = json!(H0);
        carries["wrote"] = json!(["claude", "kimi"]);
        assert_eq!(w.ask(carries).await["state"], "done");
        w.roles.stops(1);
        w.roles.answer(
            1,
            json!({"outcome":"cannot-start","why":"no login","messages":[]}),
        );
        let first = w.assign("first").await;
        w.h.ack(&first).await;
        let mut again = here("impl", 2);
        if repeats {
            again["carried"] = json!(H0);
        }
        assert_eq!(w.ask(again).await["state"], "done");
        let doc = w.h.doc(DOC).await;
        assert_eq!(doc["bindings"][0]["void"], true);
        assert_eq!(doc["bindings"][1].get("carried").is_some(), repeats);
        assert!(doc["bindings"][1].get("wrote").is_none());
        for (note, head) in [("second", H1), ("third", H2)] {
            w.roles.answers(wrote(head));
            let place = w.assign(note).await;
            w.h.ack(&place).await;
        }
        let started = w.turns("started");
        let writers: Vec<_> = started
            .iter()
            .filter(|t| t.body["can_write"] == true)
            .collect();
        assert_eq!(writers.len(), 2);
        assert_eq!(writers[0].body["binding"], 2);
        assert_eq!(writers[0].body["carried"], H0);
        assert_eq!(writers[0].body["wrote"], json!(["claude", "kimi"]));
        assert!(writers[1].body.get("carried").is_none() && writers[1].body.get("wrote").is_none());
        running.stop().await.unwrap();
        w.check();
    }
}

/// The figures of the host file hold from the next beat, without a restart,
/// and one that is not valid leaves the last good ones in force.
#[cfg(feature = "integration")]
#[tokio::test(start_paused = true)]
async fn a_changed_figure_holds_from_the_next_beat_and_a_bad_one_does_not() {
    let mut w = W::new().await;
    let file = w.h.opts.data_dir.join("host.toml");
    let text = |tuning: &str| {
        let o = &w.h.opts;
        format!(
            "[bridge]\nhost='{}'\nroles='{}'\ndata_dir='{}'\n\
            [bridge.adaptors]\ncodex='{}'\n[bridge.tuning]\n{tuning}\n",
            o.host,
            o.roles.display(),
            o.data_dir.display(),
            w.adaptor.program().display()
        )
    };
    std::fs::write(&file, text("close_again_s=3600")).unwrap();
    let mut read = Options::load_from(&file).unwrap();
    read.tree = w.h.opts.tree.clone();
    read.played_tree = w.h.opts.played_tree.clone();
    let running = w.start_as(read).await;
    w.bind("impl", 1).await;
    let busy = json!({"outcome":"busy","why":"in-use","place_removed":false,"messages":[]});
    w.roles.answers(busy);
    w.note("impl", "landed", "note.landed", json!({"text":"Landed"}))
        .await;
    w.until(DOC, |d| d["closing"].is_object()).await;
    w.beats(3).await;
    assert_eq!(w.roles.runs().len(), 1);
    std::fs::write(&file, text("close_again_s=0")).unwrap();
    w.beats(3).await;
    assert_eq!(w.roles.runs().len(), 1);
    w.roles
        .answers(json!({"outcome":"clean","messages":[],"place_removed":true}));
    std::fs::write(&file, text("close_again_s=60")).unwrap();
    w.beats(1).await;
    w.until(DOC, |d| d.get("cleared_by").is_some()).await;
    assert_eq!(w.roles.runs().len(), 2);
    running.stop().await.unwrap();
    w.check();
}
