#[cfg(feature = "integration")]
#[tokio::test(start_paused = true)]
async fn declared_reads_cover_a_control_inbox_opened_on_reload() {
    let mut h = H::new(json!([])).await;
    h.change(json!({})).await;
    let mut running = h.start().await;
    h.check_loop(&mut running).await;
    h.change(rules(json!([]))).await;
    h.check_loop(&mut running).await;
    assert!(h.p.hub.refused_reads().is_empty());
    assert_eq!(h.record().await["serving"], PLAYED_HOST);
    let place = h.send("reload").await;
    h.ack(&place).await;
    running.stop().await.unwrap();
    h.check();
}

#[cfg(feature = "integration")]
#[tokio::test(start_paused = true)]
async fn beats_and_turns_use_the_resolved_binding_and_reject_empty_effort() {
    let mut h = H::new(json!([])).await;
    let mut config = rules(json!([]));
    config["seat"][0] = json!({"name":"desk","role":"designer","runtime":"codex",
        "profile":"login","model":"model-a","effort":"high"});
    config["fleet"] = json!({"bridge_hosts":{(PLAYED_HOST):["desk"]}});
    assert!(
        h.p.contracts
            .check_value("doc.rules.v2", &config)
            .is_empty()
    );
    h.change(config.clone()).await;
    let running = h.start().await;
    let place = h.send("bound").await;
    h.ack(&place).await;
    let binding = &h.roles.runs()[0]["request"]["binding"];
    for beat in h.events("evt.bridge.seat") {
        for key in ["runtime", "family", "account", "profile", "model", "effort"] {
            assert_eq!(beat.body[key], binding[key], "{key}");
        }
    }
    for turn in h.events("evt.bridge.turn") {
        assert_eq!(turn.body["effort"], "high");
    }
    config["seat"][0]["effort"] = json!("");
    h.change(config).await;
    h.state("held", Some(0)).await;
    assert_eq!(
        h.events("evt.bridge.seat").last().unwrap().body["effort"],
        "high"
    );
    running.stop().await.unwrap();
    h.check();
}

#[cfg(feature = "integration")]
#[tokio::test(start_paused = true)]
async fn a_parts_addressed_note_needs_no_legacy_to() {
    let mut h = H::new(json!([])).await;
    let running = h.start().await;
    let (env, body) = Draft::new("note.assign", json!({"text":"work"}))
        .id("parts")
        .stamp("coordinator", &h.p.clock);
    assert!(env.to.is_none());
    let place = h.p.hub.inject(
        "note.control.desk",
        serde_json::to_vec(&json!({"env":env,"body":body})).unwrap(),
    );
    h.until(|hub| !hub.events(&place).is_empty()).await;
    assert!(h.p.hub.events(&place).contains(&Ev::Ack));
    let runs = h.roles.runs();
    assert_eq!(runs.len(), 1);
    let note =
        h.p.connect(&h.p.identity("bridge"))
            .doc_get("doc.bridge.note.parts")
            .await
            .unwrap()
            .unwrap();
    assert_eq!(note.value["end"]["turn"], runs[0]["request"]["turn_id"]);
    running.stop().await.unwrap();
    h.check();
}

#[cfg(feature = "integration")]
#[tokio::test(start_paused = true)]
async fn a_note_has_one_turn_and_one_end_under_the_reserved_id() {
    let mut h = H::new(json!([])).await;
    let running = h.start().await;
    let place = h.send("first").await;
    h.ack(&place).await;
    running.stop().await.unwrap();
    let runs = h.roles.runs();
    assert_eq!(runs.len(), 1);
    let request = &runs[0]["request"];
    assert_eq!(request["notes"][0]["note"]["body"]["text"], "private");
    assert_eq!(request["seat"], json!({"kind":"control","name":"desk"}));
    assert!(request.get("topic").is_none() && request["binding"].get("number").is_none());
    let events = h.events("evt.bridge.turn");
    assert_eq!(events.len(), 2);
    let writes = h.p.hub.writes();
    let start = writes
        .iter()
        .find(|w| w.name == SEAT && w.value.get("turn").is_some())
        .unwrap();
    let note = writes
        .iter()
        .find(|w| w.name == "doc.bridge.note.first")
        .unwrap();
    assert!(start.revision.0 < note.revision.0);
    assert_eq!(note.value["end"]["turn"], request["turn_id"]);
    assert_eq!(start.value["turn"]["end_id"], events[1].env.id);
    assert_eq!(events[0].body["id"], events[1].body["id"]);
    assert_eq!(events[1].body["outcome"], "clean");
    let ends: Vec<_> = writes
        .iter()
        .filter(|w| w.name == SEAT && w.value["turns"][0].is_object())
        .collect();
    assert_eq!(ends[0].value["turns"][0]["published"], false);
    assert_eq!(ends[1].value["turns"][0]["published"], true);
    assert_eq!(ends[0].value["turns"][0]["body"], events[1].body);
    let notes = h.events("evt.bridge.note");
    assert_eq!(notes.len(), 2);
    for n in notes {
        assert_eq!(n.body["sender"], "coordinator");
        assert_eq!(n.body["kind"], "note.assign");
        assert!(!n.body.to_string().contains("private"));
    }
    h.check();
}

#[cfg(feature = "integration")]
#[tokio::test(start_paused = true)]
async fn a_moved_note_does_not_delay_eligible_work_on_clear() {
    let mut h = H::new(json!([hold()])).await;
    let running = h.start().await;
    // From here on only the hold keeps the notes.
    h.p.hub
        .until(|hub| messages(hub, "evt.bridge.account").len() == 2)
        .await;
    let moved = h.send("moved").await;
    let local = h.send("local").await;
    h.state("held", Some(2)).await;
    h.p.connect(&h.p.identity("bridge"))
        .doc_create(
            "doc.bridge.note.moved",
            json!({"note":"moved","seat":{"kind":"control","name":"elsewhere"}}),
        )
        .await
        .unwrap();
    let before = h.events("evt.bridge.seat").len();
    h.change(rules(json!([]))).await;
    h.p.hub
        .until(|hub| messages(hub, "evt.bridge.seat").len() > before)
        .await;
    assert_eq!(h.events("evt.bridge.seat")[before].body["state"], "busy");
    h.ack(&local).await;
    assert!(h.p.hub.events(&moved).is_empty());
    assert_eq!(h.roles.runs().len(), 1);
    running.stop().await.unwrap();
    h.check();
}

#[cfg(feature = "integration")]
#[tokio::test(start_paused = true)]
async fn a_held_seat_keeps_its_notes_until_the_clear() {
    let mut h = H::new(json!([hold()])).await;
    let running = h.start().await;
    let id = "n".repeat(160);
    let place = h.send(&id).await;
    h.state("held", Some(1)).await;
    assert!(h.roles.runs().is_empty() && h.p.hub.events(&place).is_empty());
    // Each beat keeps a note that waits from being given again.
    h.p.clock.advance(chrono::Duration::seconds(31));
    h.p.hub.until(|hub| hub.progress_count(&place) > 0).await;
    let notes = h.events("evt.bridge.note");
    assert_eq!(notes.len(), 1);
    assert_eq!(notes[0].body["state"], "taken");
    assert_eq!(notes[0].body["note"], id);
    assert!(kit::hub::is_id(&notes[0].env.id));
    assert!(h.events("evt.bridge.turn").is_empty());
    running.stop().await.unwrap();
    let before = h.events("evt.bridge.seat").len();
    let running = h.start().await;
    h.p.hub
        .until(|hub| {
            messages(hub, "evt.bridge.seat")
                .iter()
                .skip(before)
                .any(|m| m.body["held"]["queued"] == 1)
        })
        .await;
    h.change(rules(json!([]))).await;
    h.ack(&place).await;
    assert_eq!(h.roles.runs().len(), 1);
    let events = h.events("evt.bridge.note");
    assert_eq!(events.len(), 2);
    assert_eq!(events[0].env.id, notes[0].env.id);
    assert_eq!(events[1].body["state"], "ended");
    running.stop().await.unwrap();
    h.check();
}

/// The hub drops a note at the age limit of its stream, also one that a held seat has
/// taken (#3539). Each still has its turn, with its text, however many wait.
#[cfg(feature = "integration")]
#[tokio::test(start_paused = true)]
async fn a_held_seat_gives_each_note_its_turn_though_the_hub_dropped_it() {
    // One more than the notes that once stayed whole.
    const NOTES: usize = 65;
    let mut h = H::new(json!([hold()])).await;
    let running = h.start().await;
    let ids: Vec<String> = (0..NOTES).map(|n| format!("held-{n:02}")).collect();
    let mut places = Vec::new();
    for id in &ids {
        places.push(h.send(id).await);
    }
    h.state("held", Some(NOTES as u64)).await;
    for place in &places {
        h.p.hub.remove(place);
    }
    h.change(rules(json!([]))).await;
    for place in &places {
        h.ack(place).await;
    }
    let runs = h.roles.runs();
    assert_eq!(runs.len(), NOTES);
    for (run, id) in runs.iter().zip(&ids) {
        let run = run.to_string();
        assert!(run.contains(id) && run.contains("private"), "{id}: {run}");
    }
    let ended = h.events("evt.bridge.note");
    let ended = ended.iter().filter(|m| m.body["state"] == "ended");
    assert_eq!(ended.count(), NOTES);
    running.stop().await.unwrap();
    h.check();
}

#[cfg(feature = "integration")]
#[tokio::test(start_paused = true)]
async fn a_stopped_answer_survives_a_clear_and_a_bridge_restart_for_that_boot() {
    let mut h = H::new(json!([restart()])).await;
    let running = h.start().await;
    h.state("stopped", None).await;
    h.change(rules(json!([]))).await;
    let place = h.send("later").await;
    h.p.hub
        .until(|hub| {
            let notes = messages(hub, "evt.bridge.note");
            notes.iter().any(|m| m.body["note"] == "later")
        })
        .await;
    running.stop().await.unwrap();
    let n = h.events("evt.bridge.seat").len();
    let running = h.start().await;
    h.p.hub
        .until(|hub| messages(hub, "evt.bridge.seat").len() > n)
        .await;
    assert_eq!(
        h.events("evt.bridge.seat").last().unwrap().body["state"],
        "stopped"
    );
    assert!(h.roles.runs().is_empty());
    assert!(h.p.hub.events(&place).is_empty());
    let drains = h.events("evt.bridge.drain");
    assert_eq!(drains.len(), 1);
    assert_eq!(drains[0].body["outcome"], "stopped");
    running.stop().await.unwrap();
    h.p.clock.advance(chrono::Duration::hours(1));
    let running = h.start().await;
    h.ack(&place).await;
    assert_eq!(h.roles.runs().len(), 1);
    running.stop().await.unwrap();
    h.check();
}

#[cfg(feature = "integration")]
#[tokio::test(start_paused = true)]
async fn a_start_cut_between_writes_keeps_the_note_and_the_hold() {
    let mut h = H::new(json!([])).await;
    let running = h.start().await;
    h.state("idle", None).await;
    let gate = h.p.hub.gate(&format!("wrote:{SEAT}"));
    let place = h.send("cut").await;
    gate.reached().await;
    running.stop().await.unwrap();
    h.change(rules(json!([hold()]))).await;
    let running = h.start().await;
    h.state("held", Some(1)).await;
    assert!(h.record().await.get("turn").is_none());
    assert!(h.events("evt.bridge.turn").is_empty());
    h.change(rules(json!([]))).await;
    h.ack(&place).await;
    assert_eq!(h.roles.runs().len(), 1);
    running.stop().await.unwrap();
    h.check();
}

#[cfg(feature = "integration")]
#[tokio::test(start_paused = true)]
async fn restart_fails_an_admitted_turn_once_without_another_command() {
    let mut h = H::new(json!([])).await;
    h.roles.answer("assign.json").unwrap();
    let running = h.start().await;
    let place = h.send("admitted").await;
    h.until_without_crash(|hub| !messages(hub, "req.builder.run").is_empty())
        .await;
    let end_id = h.record().await["turn"]["end_id"].clone();
    assert!(h.p.hub.events(&place).is_empty());
    running.stop().await.unwrap();
    let running = h.start().await;
    h.ack(&place).await;
    let turns = h.events("evt.bridge.turn");
    assert_eq!(turns.len(), 2);
    assert_eq!(turns[1].env.id, end_id);
    assert_eq!(turns[1].body["ending"]["kind"], "restart");
    assert_eq!(h.roles.runs().len(), 1);
    assert_eq!(h.record().await["turns"][0]["published"], true);
    running.stop().await.unwrap();
    h.check();
}

#[cfg(feature = "integration")]
#[tokio::test(start_paused = true)]
async fn final_event_ids_are_stable_across_a_rerun() {
    let _tree = scope::shared(&contracts(), false);
    for after in [false, true] {
        let mut h = H::new(json!([])).await;
        let running = h.start().await;
        h.state("idle", None).await;
        let first = h.p.hub.gate(&format!("wrote:{SEAT}"));
        let place = h.send("replay").await;
        first.reached().await;
        let end = h.p.hub.gate(&format!("wrote:{SEAT}"));
        first.open();
        end.reached().await;
        let decision = h.record().await["turns"][0].clone();
        assert_eq!(decision["published"], false);
        let mark = h.p.hub.gate(&format!("put:{SEAT}"));
        if after {
            end.open();
            mark.reached().await;
        }
        assert!(h.p.hub.events(&place).is_empty());
        running.stop().await.unwrap();
        mark.open();
        let running = h.start().await;
        h.ack(&place).await;
        let turns = h.events("evt.bridge.turn");
        assert_eq!(turns.len(), 2);
        assert_eq!(turns[1].env.id, decision["id"]);
        assert_eq!(turns[1].body, decision["body"]);
        assert_eq!(h.roles.runs().len(), 1);
        running.stop().await.unwrap();
        h.check();
    }
}

#[cfg(feature = "integration")]
#[tokio::test(start_paused = true)]
async fn a_malformed_failure_ending_crashes_only_its_own_turn() {
    let mut h = H::new(json!([])).await;
    let root = h.opts.data_dir.join("roles-examples");
    copy_fixtures(&contracts().join("roles"), &root);
    let path = root.join("cmd.roles.turn.v3.examples/ok/failed.json");
    let mut example: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    example["result"]["failure"]["ending"] = json!({"kind":"unexpected"});
    assert!(
        h.p.contracts
            .check_value("cmd.roles.turn.v3", &example)
            .is_empty()
    );
    std::fs::write(path, example.to_string()).unwrap();
    let roles = CommandPlayer::new(
        &[root],
        "cmd.roles.turn.v3",
        &h.opts.data_dir.join("malformed"),
    )
    .unwrap();
    roles.answer("failed.json").unwrap();
    h.opts.roles = roles.program().into();
    let running = h.start().await;
    let first = h.send("malformed").await;
    h.ack(&first).await;
    assert_eq!(
        h.events("evt.bridge.turn")[1].body["ending"],
        json!({"kind":"crashed"})
    );
    roles.answer(CLEAN).unwrap();
    let next = h.send("following").await;
    h.ack(&next).await;
    assert_eq!(h.events("evt.bridge.turn")[3].body["outcome"], "clean");
    running.stop().await.unwrap();
    h.check();
}

/// The host cannot start the command: the end of the turn says why.
#[cfg(feature = "integration")]
#[tokio::test(start_paused = true)]
async fn a_command_that_does_not_start_ends_its_turn_with_the_reason() {
    let mut h = H::new(json!([])).await;
    h.opts.roles = h.opts.data_dir.join("absent");
    let running = h.start().await;
    let place = h.send("first").await;
    let acked = |hub: &MemoryHub| hub.events(&place).contains(&Ev::Ack);
    h.p.hub.until(acked).await;
    let end = h.events("evt.bridge.turn").pop().unwrap().body;
    assert_eq!(end["ending"], json!({"kind":"crashed"}));
    let error = end["error"].as_str().unwrap();
    assert!(error.starts_with(NOT_STARTED), "{error}");
    assert!(error.contains("os error 2"), "{error}");
    running.stop().await.unwrap();
    h.check();
}

/// A test that waits for such a turn fails with that reason.
#[cfg(feature = "integration")]
#[tokio::test(start_paused = true)]
#[should_panic(expected = "the turn's command did not start")]
async fn a_wait_for_a_turn_whose_command_does_not_start_fails_with_the_reason() {
    let mut h = H::new(json!([])).await;
    h.opts.roles = h.opts.data_dir.join("absent");
    let _running = h.start().await;
    let place = h.send("first").await;
    h.ack(&place).await;
}

/// Waiting for a turn's request on the hub fails at once when its command cannot start.
#[cfg(feature = "integration")]
#[tokio::test(start_paused = true)]
#[should_panic(expected = "the turn's command did not start")]
async fn waiting_for_a_turns_request_fails_when_the_command_does_not_start() {
    let mut h = H::new(json!([])).await;
    h.opts.roles = h.opts.data_dir.join("absent");
    let _running = h.start().await;
    h.send("first").await;
    h.until_without_crash(|hub| !messages(hub, "req.builder.run").is_empty())
        .await;
}

/// Waiting for a turn's request on the hub also fails at once when the stand-in exits
/// without giving a result (producing a bare `crashed` ending).
#[cfg(feature = "integration")]
#[tokio::test(start_paused = true)]
#[should_panic(expected = "crashed with no result")]
async fn waiting_for_a_turns_request_fails_when_the_command_exits_without_a_result() {
    use std::os::unix::fs::PermissionsExt;
    let mut h = H::new(json!([])).await;
    let exit_one = h._dir.path().join("exit-one");
    std::fs::write(&exit_one, "#!/usr/bin/env bash\nexit 1\n").unwrap();
    std::fs::set_permissions(&exit_one, std::fs::Permissions::from_mode(0o755)).unwrap();
    h.opts.roles = exit_one;
    let _running = h.start().await;
    h.send("first").await;
    h.until_without_crash(|hub| !messages(hub, "req.builder.run").is_empty())
        .await;
}

/// Waiting on a service's request stream fails at once when the turn's command cannot start.
#[cfg(feature = "integration")]
#[tokio::test(start_paused = true)]
#[should_panic(expected = "the turn's command did not start")]
async fn a_request_wait_fails_when_a_turns_command_does_not_start() {
    let mut h = H::new(json!([])).await;
    h.opts.roles = h.opts.data_dir.join("absent");
    let builder = h.p.connect(&h.p.identity("builder"));
    let mut requests = builder.requests("builder").await.unwrap();
    let _running = h.start().await;
    h.send("first").await;
    h.next_delivery(&mut requests).await;
}

/// hgl-ai#8587: a command that fails ends its turn with the error that it printed, in the event
/// and in the log. One that printed none ends it with no reason.
#[cfg(feature = "integration")]
#[tokio::test(start_paused = true)]
async fn a_command_that_fails_ends_its_turn_with_the_error_that_it_printed() {
    use std::os::unix::fs::PermissionsExt;
    let (log, _logging) = workers::Log::start();
    for (print, error) in [
        (
            r#"echo '{"error":"the tree is gone"}'"#,
            Some("roles turn failed: the tree is gone"),
        ),
        ("", None),
    ] {
        let mut h = H::new(json!([])).await;
        let fails = h._dir.path().join("fails");
        std::fs::write(&fails, format!("#!/usr/bin/env bash\n{print}\nexit 1\n")).unwrap();
        std::fs::set_permissions(&fails, std::fs::Permissions::from_mode(0o755)).unwrap();
        h.opts.roles = fails;
        let running = h.start().await;
        let place = h.send("first").await;
        h.ack(&place).await;
        let end = h.events("evt.bridge.turn").pop().unwrap().body;
        assert_eq!(end["ending"], json!({"kind":"crashed"}));
        assert_eq!(end.get("error").and_then(Value::as_str), error);
        running.stop().await.unwrap();
        h.check();
        let said = log.take();
        let line = format!("gave no result: {}\n", error.unwrap_or("roles turn failed"));
        assert!(said.contains(&line), "{said}");
    }
}

#[cfg(feature = "integration")]
#[tokio::test(start_paused = true)]
async fn a_failed_command_and_a_forbidden_ready_each_end_and_ack_once() {
    let mut h = H::new(json!([])).await;
    let running = h.start().await;
    for (example, id) in [
        ("bad-request.json", "bad"),
        ("ready-override.json", "forged"),
        ("failed.json", "failed"),
    ] {
        h.roles.answer(example).unwrap();
        let place = h.send(id).await;
        h.ack(&place).await;
        let event = h.events("evt.bridge.turn").pop().unwrap();
        assert_eq!(event.body["phase"], "failed");
        if id == "failed" {
            // The example names a different turn. Never apply its exit code.
            assert_eq!(event.body["ending"], json!({"kind":"crashed"}));
        }
    }
    assert!(h.events("evt.roles.ready").is_empty());
    assert_eq!(h.roles.runs().len(), 3);
    running.stop().await.unwrap();
    h.check();
}

#[cfg(feature = "integration")]
#[tokio::test(start_paused = true)]
async fn a_clear_during_a_turn_answers_not_stopped_and_the_build_answer_goes_first() {
    let mut h = H::new(json!([])).await;
    h.roles.answer("assign.json").unwrap();
    let builder = h.p.connect(&h.p.identity("builder"));
    let mut requests = builder.requests("builder").await.unwrap();
    let running = h.start().await;
    let first = h.send_task("asking").await;
    let d = h.next_delivery(&mut requests).await;
    let request = d.message.as_ref().unwrap();
    let id = &request.env.id;
    assert_eq!(request.env.sender, h.p.identity("bridge"));
    assert_eq!(request.env.role.as_deref(), Some("designer"));
    assert!(request.env.seat.is_none() && request.body.get("notify").is_none());
    let topic = json!({"kind":"topic","name":"desk","repo":"demo","issue":12});
    assert_eq!(json!(request.env.from_seat()), topic);
    assert_eq!(h.doc(TOPIC).await["asks"][0]["id"], *id);
    h.p.hub.redeliver(&first);
    h.change(rules(json!([restart()]))).await;
    h.p.hub
        .until(|hub| {
            hub.writes()
                .iter()
                .any(|w| w.name.starts_with("doc.bridge.drains."))
        })
        .await;
    assert!(h.events("evt.bridge.drain").is_empty());
    assert_eq!(
        h.events("evt.bridge.seat").last().unwrap().body["state"],
        "busy"
    );
    let mut clear = rules(json!([]));
    let mut other = clear["seat"][0].clone();
    other["name"] = json!("other");
    other["effort"] = json!("");
    clear["seat"].as_array_mut().unwrap().push(other);
    h.change(clear).await;
    h.p.hub
        .until(|hub| !messages(hub, "evt.bridge.drain").is_empty())
        .await;
    assert_eq!(
        h.events("evt.bridge.drain")[0].body["outcome"],
        "not-stopped"
    );
    h.roles.answer(CLEAN).unwrap();
    builder
        .answer(
            request,
            json!({"id":id,"state":"accepted","value":{"id":request.body["id"]}}),
        )
        .await
        .unwrap();
    d.ack().await.unwrap();
    h.ack(&first).await;
    h.until(|hub| {
        messages(hub, "evt.bridge.seat")
            .iter()
            .any(|m| m.body["seat"]["name"] == "desk" && m.body["state"] == "waiting")
    })
    .await;
    let later = h.send_task("queued").await;
    let mut example = ready_pass(&h);
    example["env"]["about"]["ask"] = json!(id);
    tester_wrote(&h.p, &topic, id, &example["body"]).await;
    // The topic asked, so the tester answers the topic.
    let answer = "tested";
    let about = serde_json::from_value(example["env"]["about"].clone()).unwrap();
    let note = Draft::new("note.test", example["body"].clone())
        .id(answer)
        .about(about);
    let tester = h.p.connect(&h.p.identity("tester"));
    let asker = serde_json::from_value(topic.clone()).unwrap();
    let place = tester.send_note_to(&asker, note).await.unwrap().place;
    h.ack(&place).await;
    h.ack(&later).await;
    assert_eq!(h.doc(TOPIC).await["asks"], json!([]));
    let runs = h.roles.runs();
    assert_eq!(runs.len(), 3);
    assert_eq!(runs[1]["request"]["notes"][0]["note"]["env"]["id"], answer);
    assert_eq!(
        runs[2]["request"]["notes"][0]["note"]["env"]["id"],
        "queued"
    );
    running.stop().await.unwrap();
    h.check();
}

#[cfg(feature = "integration")]
#[tokio::test(start_paused = true)]
async fn a_restart_read_before_a_cut_seat_read_is_answered_after_clear() {
    let mut h = H::new(json!([restart()])).await;
    let gate = h.p.hub.gate(&format!("get:{SEAT}"));
    let running = h.start().await;
    gate.reached().await;
    h.change(rules(json!([]))).await;
    running.stop().await.unwrap();
    for _ in 0..2 {
        let mut running = h.start().await;
        h.check_loop(&mut running).await;
        running.stop().await.unwrap();
    }
    let drains = h.events("evt.bridge.drain");
    assert_eq!(drains.len(), 1);
    assert_eq!(drains[0].body["hold"], restart()["id"]);
    assert_eq!(drains[0].body["outcome"], "not-stopped");
    h.check();
}

#[cfg(feature = "integration")]
#[tokio::test(start_paused = true)]
async fn end_wait_is_scoped_to_the_ask_and_task() {
    for legacy in [false, true] {
        scoped_end(legacy).await;
    }
}

#[cfg(feature = "integration")]
async fn scoped_end(legacy: bool) {
    let mut h = H::new(json!([])).await;
    let run = "20261217-020000-000001";
    let seat = json!({"kind":"control","name":"desk"});
    let row = json!({"kind":"test","id":"old","ref":run,
        "request":{"about":{"repo":"demo","issue":12,"ask":"old"},
            "body":{"repo":"demo","id":run,"kind":"custom","build":"20261217-000000-aaaaaa",
                    "steps":["unit"]}}});
    let ask = if legacy {
        replies::direct_wrote(&h.p, &seat, &row).await;
        json!({"id":"old","kind":"test","ref":run})
    } else {
        json!({"id":"old","kind":"test","task":{"repo":"demo","issue":12}})
    };
    h.p.connect(&h.p.identity("bridge"))
        .doc_create(SEAT, json!({"seat":seat,"asks":[ask]}))
        .await
        .unwrap();
    let mut running = h.start().await;
    let place = if legacy {
        h.send_task("later").await
    } else {
        h.send("later").await
    };
    h.state("waiting", None).await;
    if legacy {
        // The blocked note stays behind its own wait while another task
        // passes it. Recovering the scope must not change the ask on disk.
        let note = Draft::new("note.assign", json!({"text":"other"}))
            .id("other-task")
            .about(kit::About {
                issue: Some(13),
                ..demo()
            });
        let other =
            h.p.connect("coordinator")
                .send_note("desk", note)
                .await
                .unwrap();
        h.ack(&other.place).await;
        assert!(!h.p.hub.events(&place).contains(&Ev::Ack));
        assert_eq!(h.record().await["asks"], json!([ask]));
    }
    let request = |seat: &str, issue: u64, ask: &str| {
        json!({"wait":{"seat":{"kind":"control","name":seat},
            "task":{"repo":"demo","issue":issue},"ask":ask},"decision":{"action":"end"},"reason":"cancel"})
    };
    for body in [
        request("desk", 11, "old"),
        request("desk", 12, "other"),
        request("elsewhere", 12, "old"),
        worker_wait()["body"].clone(),
    ] {
        let id = h.p.ask("bridge", "run", body.clone()).unwrap();
        running.wait(|s| s.answered.contains(&id)).await;
        let reply = h.p.reply(&id).unwrap();
        assert_eq!(reply.body["state"], "refused");
        if body["wait"]["seat"]["name"] == "desk" {
            assert!(reply.body["reason"].as_str().unwrap().contains("old"));
        }
        assert_eq!(h.record().await["asks"][0]["id"], "old");
    }
    for expected in ["done", "refused"] {
        let id =
            h.p.ask("bridge", "run", request("desk", 12, "old"))
                .unwrap();
        running.wait(|s| s.answered.contains(&id)).await;
        assert_eq!(h.p.reply(&id).unwrap().body["state"], expected);
    }
    h.ack(&place).await;
    assert_eq!(h.record().await["asks"], json!([]));
    running.stop().await.unwrap();
    h.check();
}

#[cfg(feature = "integration")]
#[tokio::test(start_paused = true)]
async fn a_task_hold_is_visible_behind_a_moved_note() {
    let rule = json!({"id":8,"by":"operator","reason":"pause","at":"20261219T120000Z",
        "covers":{"kind":"task","task":{"repo":"demo","issue":12}}});
    let mut h = H::new(json!([rule])).await;
    h.p.connect(&h.p.identity("bridge"))
        .doc_create(
            "doc.bridge.note.moved",
            json!({"note":"moved","seat":{"kind":"control","name":"elsewhere"}}),
        )
        .await
        .unwrap();
    let running = h.start().await;
    h.p.connect("coordinator")
        .send_note(
            "desk",
            Draft::new("note.assign", json!({"text":"other"})).id("moved"),
        )
        .await
        .unwrap();
    let place = h.send_task("paused").await;
    h.state("held", Some(2)).await;
    assert_eq!(
        h.events("evt.bridge.seat").last().unwrap().body["held"]["id"],
        8
    );
    let notes = h.events("evt.bridge.note");
    assert_eq!(notes.len(), 1);
    assert_eq!(notes[0].body["note"], "paused");
    h.change(rules(json!([]))).await;
    h.ack(&place).await;
    running.stop().await.unwrap();
    h.check();
}

#[cfg(feature = "integration")]
#[tokio::test(start_paused = true)]
async fn an_unreadable_hold_holds_and_a_fleet_hold_covers_the_seat() {
    let mut h = H::new(json!([])).await;
    let running = h.start().await;
    h.state("idle", None).await;
    h.change(rules(json!("broken"))).await;
    h.state("held", Some(0)).await;
    let place = h.send_task("wait").await;
    h.state("held", Some(1)).await;
    for (n, scope) in [
        json!({"kind":"fleet"}),
        json!({"kind":"account","account":"login"}),
        json!({"kind":"role","role":"designer"}),
        json!({"kind":"host","host":PLAYED_HOST}),
        json!({"kind":"task","task":{"repo":"demo","issue":12}}),
        json!({"kind":"seat","seat":{"kind":"control","name":"desk"}}),
        json!({"kind":"seat","seat":{"kind":"control","name":"desk","display":"Design"}}),
    ]
    .into_iter()
    .enumerate()
    {
        let rule =
            json!({"id":n,"by":"operator","reason":"hold","at":"20261219T120000Z","covers":scope});
        h.change(rules(json!([rule]))).await;
        h.p.hub
            .until(|hub| {
                messages(hub, "evt.bridge.seat")
                    .last()
                    .is_some_and(|m| m.body["held"]["id"] == n)
            })
            .await;
    }
    assert!(h.roles.runs().is_empty());
    h.change(rules(json!([]))).await;
    h.ack(&place).await;
    running.stop().await.unwrap();
    h.check();
}

#[cfg(feature = "integration")]
#[tokio::test(start_paused = true)]
async fn a_lost_takeover_retries_without_stopping_other_seats() {
    let mut h = H::new(json!([])).await;
    let mut config = rules(json!([]));
    let mut other = config["seat"][0].clone();
    other["name"] = json!("other");
    config["seat"].as_array_mut().unwrap().push(other);
    h.change(config).await;
    let gate = h.p.hub.gate(&format!("get:{SEAT}"));
    let mut running = h.start().await;
    gate.reached().await;
    h.p.connect("bridge.previous")
        .doc_create(SEAT, json!({"seat":{"kind":"control","name":"desk"}}))
        .await
        .unwrap();
    gate.open();
    h.check_loop(&mut running).await;
    let beats = h.events("evt.bridge.seat");
    assert!(!beats.is_empty());
    assert!(beats.iter().all(|e| e.body["seat"]["name"] == "other"));
    let place = h.send("retry").await;
    h.p.clock.advance(chrono::Duration::seconds(30));
    h.ack(&place).await;
    assert_eq!(h.record().await["serving"], PLAYED_HOST);
    running.stop().await.unwrap();
    h.check();
}

#[cfg(feature = "integration")]
#[tokio::test(start_paused = true)]
async fn a_seat_whose_lease_another_bridge_holds_is_not_served() {
    let mut h = H::new(json!([])).await;
    let old = h.p.connect("bridge.other");
    let mut row = json!({"seat":{"kind":"control","name":"desk"},"serving":"other"});
    let revision = old.doc_create(SEAT, row.clone()).await.unwrap();
    let mut running = h.start().await;
    let place = h.send("leased").await;
    // A request runs in the host loop after the initial rules revision.
    let id =
        h.p.ask(
            "bridge",
            "run",
            json!({"turn":"old","decision":{"action":"end"},"reason":"stop"}),
        )
        .unwrap();
    running.wait(|s| s.answered.contains(&id)).await;
    assert!(h.events("evt.bridge.seat").is_empty());
    assert!(h.roles.runs().is_empty());
    row.as_object_mut().unwrap().remove("serving");
    old.doc_update(SEAT, row, revision).await.unwrap();
    h.p.clock.advance(chrono::Duration::seconds(30));
    h.ack(&place).await;
    assert_eq!(h.roles.runs().len(), 1);
    running.stop().await.unwrap();
    h.check();
}

#[cfg(feature = "integration")]
#[tokio::test(start_paused = true)]
async fn a_seat_reload_takes_only_local_control_rows_and_the_current_rules_text() {
    let mut h = H::new(json!([])).await;
    let mut config = rules(json!([]));
    config["accounts"]["login"]["host"] = json!("other");
    config["seat"]
        .as_array_mut()
        .unwrap()
        .push(json!({"name":"worker","role":"implementor","model":"model-c","runtime":"codex"}));
    h.change(config).await;
    let mut running = h.start().await;
    let place = h.send("waiting-here").await;
    let id =
        h.p.ask(
            "bridge",
            "run",
            json!({"turn":"old","decision":{"action":"end"},"reason":"stop"}),
        )
        .unwrap();
    running.wait(|s| s.answered.contains(&id)).await;
    assert!(h.events("evt.bridge.seat").is_empty());
    let mut config = rules(json!([]));
    config["seat"][0]["role"] = json!("controller");
    let (examples, _) = h.p.contracts.examples("doc.rules.v2").unwrap();
    config["runbook"] = examples
        .iter()
        .find_map(|e| e.value.get("runbook"))
        .unwrap()
        .clone();
    h.change(config.clone()).await;
    h.ack(&place).await;
    let request = &h.roles.runs()[0]["request"];
    assert_eq!(request["role"], "controller");
    assert_eq!(request["rules"]["text"], config["runbook"]["text"]);
    assert!(request["rules"]["revision"].is_u64());
    running.stop().await.unwrap();
    h.check();
}

/// What roles gets for the controller's note of a failure of main, as the bridge delivers it
/// (contracts/README.md, "The controller's note of a failure").
#[cfg(feature = "integration")]
#[tokio::test(start_paused = true)]
async fn a_failure_of_main_reaches_roles_as_the_controllers_own_turn() {
    let mut h = H::new(json!([])).await;
    let mut config = rules(json!([]));
    config["seat"][0]["role"] = json!("controller");
    h.change(config).await;
    let (examples, _) = h.p.contracts.examples("note.main-failure.v1").unwrap();
    assert!(!examples.is_empty());
    let running = h.start().await;
    for (n, example) in examples.into_iter().enumerate() {
        let note = example.value;
        let (env, body) = (&note["env"], &note["body"]);
        let draft = Draft::new("note.main-failure", body.clone())
            .id(env["id"].as_str().unwrap())
            .about(serde_json::from_value(env["about"].clone()).unwrap());
        let hub = h.p.connect("coordinator");
        let place = hub.send_note("desk", draft).await.unwrap().place;
        h.ack(&place).await;
        let runs = h.roles.runs();
        assert_eq!(runs.len(), n + 1);
        let request = &runs[n]["request"];
        assert_eq!(request["seat"], json!({"kind":"control","name":"desk"}));
        assert_eq!(request["role"], "controller");
        assert_eq!(request["target"], json!({"kind":"inbox"}));
        for none in ["topic", "thread", "life"] {
            assert!(request.get(none).is_none(), "{none}: {request}");
        }
        assert!(request["binding"].get("number").is_none());
        let topics = request.get("topics").and_then(Value::as_array);
        assert!(topics.is_none_or(Vec::is_empty), "{request}");
        assert_eq!(request["notes"].as_array().unwrap().len(), 1);
        let given = &request["notes"][0];
        assert_eq!(given["seq"], place.seq);
        for key in ["id", "kind", "v", "sender", "about"] {
            assert_eq!(given["note"]["env"][key], env[key], "{key}");
        }
        assert_eq!(given["note"]["body"], *body);
    }
    running.stop().await.unwrap();
    h.check();
}

#[cfg(feature = "integration")]
#[tokio::test(start_paused = true)]
async fn a_held_running_turn_finishes_before_the_drain_answer() {
    let mut h = H::new(json!([])).await;
    h.roles.answer("assign.json").unwrap();
    let builder = h.p.connect(&h.p.identity("builder"));
    let mut requests = builder.requests("builder").await.unwrap();
    let running = h.start().await;
    let first = h.send("before").await;
    let d = h.next_delivery(&mut requests).await;
    let request = d.message.as_ref().unwrap();
    h.change(rules(json!([restart()]))).await;
    let next = h.send("after").await;
    h.p.hub
        .until(|hub| {
            hub.writes()
                .iter()
                .any(|w| w.name.starts_with("doc.bridge.drains."))
        })
        .await;
    assert!(h.events("evt.bridge.drain").is_empty());
    builder
        .answer(
            request,
            kit::Reply::refused("no builder").body(&request.env.id),
        )
        .await
        .unwrap();
    d.ack().await.unwrap();
    h.ack(&first).await;
    h.state("stopped", None).await;
    assert!(h.p.hub.events(&next).is_empty());
    assert_eq!(h.record().await["asks"], json!([]));
    let held = h
        .events("evt.bridge.seat")
        .into_iter()
        .find(|e| e.body["state"] == "held")
        .unwrap();
    let drain = h.events("evt.bridge.drain");
    assert_eq!(drain.len(), 1);
    assert!(
        h.events("evt.bridge.turn")[1].place.seq < held.place.seq
            && held.place.seq < drain[0].place.seq
    );
    assert_eq!(h.roles.runs().len(), 1);
    running.stop().await.unwrap();
    h.check();
}

#[cfg(feature = "integration")]
#[tokio::test(start_paused = true)]
async fn a_retired_seat_recovers_admission_and_unpublished_ends_without_new_work() {
    let _tree = scope::shared(&contracts(), false);
    for (decided, conflict) in [(false, false), (true, false), (false, true), (true, true)] {
        let mut h = H::new(json!([])).await;
        let running = h.start().await;
        h.state("idle", None).await;
        h.p.connect(&h.p.identity("bridge"))
            .doc_create(
                "doc.bridge.note.cut",
                json!({"note":"cut","seat":{"kind":"control","name":"desk"}}),
            )
            .await
            .unwrap();
        let admitted = h.p.hub.gate("wrote:doc.bridge.note.cut");
        h.send("cut").await;
        admitted.reached().await;
        let turn = h.record().await["turn"].clone();
        if decided {
            let gate = h.p.hub.gate(&format!("wrote:{SEAT}"));
            admitted.open();
            gate.reached().await;
        }
        running.stop().await.unwrap();
        let extra = h.send("extra").await;
        let mut running = if conflict {
            // Lose takeover, then retire the seat before the next beat.
            let gate = h.p.hub.gate(&format!("put:{SEAT}"));
            let mut running = h.start().await;
            gate.reached().await;
            let previous = h.p.connect(&h.p.identity("bridge"));
            let old = previous.doc_get(SEAT).await.unwrap().unwrap();
            previous
                .doc_update(SEAT, old.value, old.revision)
                .await
                .unwrap();
            gate.open();
            h.check_loop(&mut running).await;
            assert_eq!(h.record().await["serving"], PLAYED_HOST);
            h.change(json!({"dispatch_hold":{"holds":[restart()]}}))
                .await;
            h.p.hub
                .until(|hub| !messages(hub, "evt.bridge.drain").is_empty())
                .await;
            assert_eq!(h.events("evt.bridge.drain")[0].body["outcome"], "stopped");
            running
        } else {
            h.change(json!({})).await;
            h.start().await
        };
        h.check_loop(&mut running).await;
        let events = h.events("evt.bridge.turn");
        assert_eq!(events.len(), 2);
        assert_eq!(events[1].env.id, turn["end_id"]);
        if decided {
            assert_eq!(events[1].body["outcome"], "clean");
        } else {
            assert_eq!(events[1].body["ending"]["kind"], "restart");
        }
        let record = h.record().await;
        assert!(record.get("serving").is_none());
        assert_eq!(record["turns"][0]["published"], true);
        assert_eq!(h.roles.runs().len(), usize::from(decided));
        assert!(h.p.hub.events(&extra).is_empty());
        running.stop().await.unwrap();
        h.check();
    }
}

#[cfg(feature = "integration")]
#[tokio::test(start_paused = true)]
async fn a_second_host_routes_turn_and_wait_requests_to_the_owner() {
    let mut h = H::new(json!([])).await;
    h.roles.answer("assign.json").unwrap();
    let builder = h.p.connect(&h.p.identity("builder"));
    let mut builds = builder.requests("builder").await.unwrap();
    let owner = h.start().await;
    h.state("idle", None).await;
    // Keep the owner's kit request consumer busy. Its seat loop handles
    // forwarded decisions independently of the shared request consumer.
    let gate = h.p.hub.gate("get:doc.bridge.seat.control.missing");
    h.p.ask("bridge", "run", cancel("other", "missing"))
        .unwrap();
    gate.reached().await;
    // Queue the end after admission, while the played command has yet
    // to start. The control channel is live when the owner takes it.
    h.p.connect(&h.p.identity("bridge"))
        .doc_create(
            "doc.bridge.note.asking",
            json!({"note":"asking","seat":{"kind":"control","name":"desk"}}),
        )
        .await
        .unwrap();
    let admitted = h.p.hub.gate("wrote:doc.bridge.note.asking");
    let place = h.send("asking").await;
    admitted.reached().await;
    let turn = h.record().await["turn"]["id"].clone();
    let opts = on(&h.opts, "second");
    let mut second = Bridge::start(h.p.connect("bridge.second"), opts, h.p.clock.now(), None)
        .await
        .unwrap();
    let end =
        h.p.ask(
            "bridge",
            "run",
            json!({"turn":turn,"decision":{"action":"end"},"reason":"stop"}),
        )
        .unwrap();
    h.p.hub
        .until(|hub| {
            hub.writes().iter().any(|w| {
                w.name == format!("doc.bridge.run.{PLAYED_HOST}")
                    && w.value["request"]["env"]["id"] == end
            })
        })
        .await;
    admitted.open();
    second.wait(|s| s.answered.contains(&end)).await;
    assert_eq!(h.p.reply(&end).unwrap().body["state"], "accepted");
    let d = h.next_delivery(&mut builds).await;
    let build = d.message.as_ref().unwrap();
    let wait =
        h.p.ask("bridge", "run", cancel(&build.env.id, "desk"))
            .unwrap();
    second.wait(|s| s.answered.contains(&wait)).await;
    assert_eq!(h.p.reply(&wait).unwrap().body["state"], "done");
    assert_eq!(h.record().await["asks"], json!([]));
    gate.open();
    builder
        .answer(build, kit::Reply::refused("no build").body(&build.env.id))
        .await
        .unwrap();
    d.ack().await.unwrap();
    h.ack(&place).await;
    second.stop().await.unwrap();
    owner.stop().await.unwrap();
    h.check();
}

#[cfg(feature = "integration")]
#[tokio::test(start_paused = true)]
async fn a_restart_reuses_the_ask_id_before_send_and_after_a_lost_reply() {
    for sent in [false, true] {
        replay_after_cut(sent, false).await;
    }
}

#[cfg(feature = "integration")]
#[tokio::test(start_paused = true)]
async fn a_moved_seat_replays_unsent_and_unconfirmed_asks_through_the_original_sender() {
    for sent in [false, true] {
        replay_after_cut(sent, true).await;
    }
}

#[cfg(feature = "integration")]
#[tokio::test(start_paused = true)]
async fn a_moved_seat_resumes_the_test_task_while_the_builder_is_silent() {
    let mut h = H::new(json!([])).await;
    let sender = h.p.identity("bridge");
    let row = |id: &str, kind: &str, issue: u64, body: Value| {
        json!({"id":id,"kind":kind,"task":{"repo":"demo","issue":issue},"ref":body["id"],
            "request":{"sender":sender,"role":"designer",
                "about":{"repo":"demo","issue":issue,"ask":id},"body":body}})
    };
    let build = row(
        "build-x",
        "build",
        11,
        json!({
            "id":"20261219-085000-4c2a19","repo":"demo","issue":11,
            "head":"0e9d8c7b6a5f4e3d2c1b0a99887766554433221f",
            "purpose":"ready","unit":"demo","test":{"release":true},"notify":"desk"
        }),
    );
    let test = row(
        "test-y",
        "test",
        12,
        json!({
            "repo":"demo","id":"20261218-170500-9c2e41","kind":"custom",
            "build":"20261127-083000-3fa9c1","steps":["unit"],"notify":"desk"
        }),
    );
    h.p.connect(&sender)
        .doc_create(
            SEAT,
            json!({
                "seat":{"kind":"control","name":"desk"},"serving":PLAYED_HOST,"asks":[build,test]
            }),
        )
        .await
        .unwrap();
    let mut config = rules(json!([]));
    config["accounts"]["login"]["host"] = json!("second");
    h.change(config).await;
    let mut first = h.start().await;
    h.check_loop(&mut first).await;
    assert!(h.record().await.get("serving").is_none());

    let builder = h.p.connect(&h.p.identity("builder"));
    let mut builds = builder.requests("builder").await.unwrap();
    let tester = h.p.connect(&h.p.identity("tester"));
    let mut tests = tester.requests("tester").await.unwrap();
    let mut opts = on(&h.opts, "second");
    opts.data_dir.push("second");
    let second = Bridge::start(h.p.connect("bridge.second"), opts, h.p.clock.now(), None)
        .await
        .unwrap();

    // Neither service replies until both drafts arrive on the same clock tick.
    let silent = h.next_delivery(&mut builds).await;
    assert_eq!(silent.message.as_ref().unwrap().env.id, "build-x");
    let delivery = h.next_delivery(&mut tests).await;
    let m = delivery.message.as_ref().unwrap();
    assert_eq!(m.env.sender, sender);
    assert_eq!(m.env.id, "test-y");
    let queued = h.send_task("queued-y").await;
    tester
        .answer(
            m,
            json!({"id":m.env.id,"state":"accepted","value":{"id":m.body["id"]}}),
        )
        .await
        .unwrap();
    delivery.ack().await.unwrap();
    h.p.hub
        .until(|hub| {
            hub.writes().iter().any(|w| {
                w.name == SEAT
                    && w.value["asks"][1]["id"] == "test-y"
                    && w.value["asks"][1].get("request").is_none()
            })
        })
        .await;
    assert!(h.roles.runs().is_empty());
    let (examples, _) = h.p.contracts.examples("note.test.v1").unwrap();
    let mut answer = examples[0].value.clone();
    answer["env"]["about"]["ask"] = json!("test-y");
    let desk = json!({"kind":"control","name":"desk"});
    answer["body"] = direct_wrote(&h.p, &desk, &test).await;
    answer["env"]["about"]["head"] = answer["body"]["head"].clone();
    h.p.seat = "desk".into();
    let (_, place) = h.p.give(&answer, false).unwrap();
    h.ack(&place).await;
    h.ack(&queued).await;
    let runs = h.roles.runs();
    assert_eq!(runs.len(), 2);
    assert_eq!(
        runs[1]["request"]["notes"][0]["note"]["env"]["id"],
        "queued-y"
    );
    assert_eq!(h.record().await["asks"], json!([build]));
    second.stop().await.unwrap();
    first.stop().await.unwrap();
    h.check();
}

#[cfg(feature = "integration")]
#[tokio::test(start_paused = true)]
async fn a_turn_reports_the_uncertain_event_and_recovers_without_restart() {
    let mut h = H::new(json!([])).await;
    event_turn(
        &mut h,
        json!({"kind":"evt.roles.question","about":{"ask":"q-0123abcd"},
        "body":{"type":"ask","priority":"p2","title":"Check","question":"Continue?"}}),
    );
    let running = h.start().await;
    h.p.hub.cut("evt.roles.question", 0);
    let place = h.send("question").await;
    h.ack(&place).await;
    h.p.hub
        .until(|hub| {
            hub.writes()
                .iter()
                .rev()
                .find(|w| w.name == SEAT)
                .is_some_and(|w| w.value.get("events").is_none())
        })
        .await;
    let record = h.record().await;
    let events = h.events("evt.roles.question");
    assert_eq!(events.len(), 1);
    let error = record["turns"][0]["body"]["error"].as_str().unwrap();
    assert!(error.contains("unknown") && error.contains(&events[0].env.id));
    assert_eq!(record["asks"][0]["id"], "q-0123abcd");
    running.stop().await.unwrap();
    h.check();
}

#[cfg(feature = "integration")]
#[tokio::test(start_paused = true)]
async fn an_authorized_replay_defers_its_closure_but_allows_other_work() {
    let mut h = H::new(json!([])).await;
    let sender = h.p.identity("bridge");
    let id = "pending";
    let task = json!({"repo":"demo","issue":12});
    let event = json!({"kind":"evt.roles.asked","v":1,"id":id,"role":"designer","sender":sender,
        "turn":"20261219T120000Z-host-a-desk-1","about":{"repo":"demo","issue":12,"ask":id},
        "body":{"ask":"debug","run":"20261218-170500-9c2e41","text":"Investigate"}});
    h.p.connect(&sender)
        .doc_create(
            SEAT,
            json!({"seat":{"kind":"control","name":"desk"},
        "asks":[{"kind":"debug","id":id,"task":task,"event_id":id}],"events":[event]}),
        )
        .await
        .unwrap();
    let claimed = h.p.hub.gate(&format!("wrote:{SEAT}"));
    let running = h.start().await;
    claimed.reached().await;
    let authorized = h.p.hub.gate(&format!("wrote:{SEAT}"));
    claimed.open();
    authorized.reached().await;
    h.p.hub.gate(&format!("get:{SEAT}")).open(); // Authorize in the recovery journal.
    h.p.hub.gate(&format!("get:{SEAT}")).open(); // Confirm the proposal.
    let publish = h.p.hub.gate(&format!("get:{SEAT}"));
    authorized.open();
    publish.reached().await;
    let closed =
        h.p.contracts
            .examples("note.closed.v1")
            .unwrap()
            .0
            .remove(0)
            .value;
    assert_eq!(closed["env"]["about"], task);
    h.p.seat = "desk".into();
    let (_, closure) = h.p.give(&closed, false).unwrap();
    let another = h.send("unrelated").await;
    h.ack(&another).await;
    assert_eq!(h.record().await["events"][0]["publishing"], true);
    assert!(h.events("evt.roles.asked").is_empty());
    publish.open();
    h.ack(&closure).await;
    assert_eq!(h.events("evt.roles.asked").len(), 1);
    assert_eq!(h.record().await["asks"], json!([]));
    running.stop().await.unwrap();
    h.check();
}

#[cfg(feature = "integration")]
#[tokio::test(start_paused = true)]
async fn role_asks_recover_on_either_side_of_publication() {
    for kind in ["question", "debug", "tests"] {
        for sent in [false, true] {
            recover_event(kind, sent, false).await;
            recover_event(kind, sent, true).await;
        }
    }
}

#[cfg(feature = "integration")]
#[tokio::test(start_paused = true)]
async fn retrying_retirement_does_not_renew_a_moved_seats_lease() {
    let mut h = H::new(json!([])).await;
    let event = json!({"kind":"evt.roles.asked","v":1,"id":"pending","role":"designer",
        "sender":"bridge.first","turn":"20261219T120000Z-first-desk-1",
        "about":{"repo":"demo","issue":12,"ask":"pending"},
        "body":{"ask":"debug","run":"20261218-170500-9c2e41","text":"Investigate"}});
    let ask = json!({"id":"pending","kind":"debug","event_id":"pending",
        "task":{"repo":"demo","issue":12}});
    let holder = h.p.connect(&h.p.identity("bridge"));
    holder
        .doc_create(
            SEAT,
            json!({"seat":{"kind":"control","name":"desk"},
        "serving":PLAYED_HOST,"asks":[ask],"events":[event]}),
        )
        .await
        .unwrap();

    // The middle host retires the seat while its original sender is down.
    h.change(json!({})).await;
    let mut middle = h.start().await;
    let mailbox = "doc.bridge.replay.first";
    h.p.hub
        .until(|hub| hub.writes().iter().any(|w| w.name == mailbox))
        .await;
    let lease = holder.doc_get(SEAT).await.unwrap().unwrap().revision;
    h.p.clock.advance(chrono::Duration::minutes(1));
    h.check_loop(&mut middle).await;

    // Retry after a failed exchange, now with a successor in the rules.
    let mut config = rules(json!([]));
    config["accounts"]["login"]["host"] = json!("third");
    h.change(config).await;
    h.check_loop(&mut middle).await;
    h.p.clock.advance(chrono::Duration::seconds(30));
    h.p.hub
        .until(|hub| hub.writes().iter().filter(|w| w.name == mailbox).count() >= 2)
        .await;
    assert_eq!(holder.doc_get(SEAT).await.unwrap().unwrap().revision, lease);
    // Past its beat: a minute on from an earlier one is its lease deadline.
    h.check_loop(&mut middle).await;
    h.p.clock.advance(chrono::Duration::minutes(1));

    let start = |host: &str| {
        let mut opts = on(&h.opts, host);
        opts.data_dir.push(host);
        Bridge::start(
            h.p.connect(&format!("bridge.{host}")),
            opts,
            h.p.clock.now(),
            None,
        )
    };
    let third = start("third").await.unwrap();
    h.p.hub
        .until(|hub| {
            hub.writes().iter().any(|w| {
                w.name == mailbox
                    && w.value
                        .as_object()
                        .unwrap()
                        .values()
                        .any(|entry| entry["request"]["owner"] == "third")
            })
        })
        .await;
    assert_eq!(h.record().await["serving"], "third");
    assert_eq!(h.record().await["events"], json!([event]));
    let work = h.send("after-move").await;
    h.ack(&work).await;
    let first = start("first").await.unwrap();
    h.p.hub
        .until(|hub| {
            hub.writes().iter().any(|w| {
                w.name == SEAT && w.value["serving"] == "third" && w.value.get("events").is_none()
            })
        })
        .await;
    assert_eq!(h.record().await["asks"], json!([ask]));
    let events = h.events("evt.roles.asked");
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].env.id, "pending");
    assert_eq!(events[0].env.sender, "bridge.first");
    first.stop().await.unwrap();
    middle.stop().await.unwrap();
    third.stop().await.unwrap();
    h.check();
}

#[cfg(feature = "integration")]
#[tokio::test(start_paused = true)]
async fn restart_recovers_a_retired_seats_withdrawal_before_release() {
    retire_with_a_pending_withdrawal(true).await;
}

#[cfg(feature = "integration")]
#[tokio::test(start_paused = true)]
async fn live_retirement_recovers_a_withdrawal_before_release() {
    retire_with_a_pending_withdrawal(false).await;
}

#[cfg(feature = "integration")]
#[tokio::test(start_paused = true)]
async fn a_moved_seat_finishes_only_the_intended_withdrawal() {
    for sent in [false, true] {
        recover_event("withdraw", sent, true).await;
    }
}
