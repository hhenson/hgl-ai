#[cfg(feature = "integration")]
#[tokio::test(start_paused = true)]
async fn a_triage_note_has_a_turn_of_no_task_whose_end_is_on_the_hub() {
    let mut h = H::new(json!([])).await;
    h.change(triage_rules(json!([]))).await;
    let running = h.start().await;
    let place = pass(&h, "clean", "demo").await;
    h.ack(&place).await;
    h.roles.answer("failed.json").unwrap();
    let place = pass(&h, "failed", "demo").await;
    h.ack(&place).await;
    let runs = h.roles.runs();
    assert_eq!(runs.len(), 2);
    for (run, id) in runs.iter().zip(["clean", "failed"]) {
        let request = &run["request"];
        assert_eq!(request["seat"], json!({"kind":"control","name":"desk"}));
        assert_eq!(request["role"], "triage");
        assert_eq!(request["target"], json!({"kind":"inbox"}));
        assert!(request.get("topic").is_none() && request["binding"].get("number").is_none());
        let env = &request["notes"][0]["note"]["env"];
        assert_eq!(
            (&env["id"], &env["kind"]),
            (&json!(id), &json!("note.triage"))
        );
        assert_eq!(env["about"], json!({"repo":"demo"}));
    }
    let turns = turns(&h, &["clean", "failed"]);
    assert_eq!(turns[0].1.body["phase"], "ended");
    assert_eq!(turns[0].1.body["outcome"], "clean");
    assert_eq!(turns[1].1.body["phase"], "failed");
    opened_no_topic(&h);
    running.stop().await.unwrap();
    h.check();
}

#[cfg(feature = "integration")]
#[tokio::test(start_paused = true)]
async fn a_triage_turn_that_a_restart_cuts_ends_once_on_the_hub() {
    let mut h = H::new(json!([])).await;
    h.change(triage_rules(json!([]))).await;
    // Its build request gets no answer, so the turn still runs at the stop.
    h.roles.answer("assign.json").unwrap();
    let running = h.start().await;
    let place = pass(&h, "cut", "demo").await;
    wait_for_build_request(&h).await;
    let end_id = h.record().await["turn"]["end_id"].clone();
    assert!(h.p.hub.events(&place).is_empty());
    running.stop().await.unwrap();
    let running = h.start().await;
    h.ack(&place).await;
    let turns = turns(&h, &["cut"]);
    let end = &turns[0].1;
    assert_eq!(end.env.id, end_id);
    assert_eq!(end.body["phase"], "failed");
    assert_eq!(end.body["ending"], json!({"kind":"restart"}));
    assert_eq!(h.roles.runs().len(), 1);
    opened_no_topic(&h);
    running.stop().await.unwrap();
    h.check();
}

/// Waiting for a triage turn's build request fails at once when its command cannot start.
#[cfg(feature = "integration")]
#[tokio::test(start_paused = true)]
#[should_panic(expected = "the turn's command did not start")]
async fn a_triage_request_wait_fails_when_the_command_does_not_start() {
    let mut h = H::new(json!([])).await;
    h.change(triage_rules(json!([]))).await;
    h.opts.roles = h.opts.data_dir.join("absent");
    let _running = h.start().await;
    pass(&h, "cut", "demo").await;
    wait_for_build_request(&h).await;
}

/// Both wait for the seat's hold, as any other note of it does. The session that the
/// first one's run left is kept nowhere, so the second one's turn has a new one.
#[cfg(feature = "integration")]
#[tokio::test(start_paused = true)]
async fn triage_notes_of_two_repositories_run_one_after_the_other() {
    const SESSION: &str = "model-a-[left-by-a-pass]";
    let mut h = H::new(json!([])).await;
    let run = json!({"session":SESSION,"result_ok":true});
    h.roles = turn_result(&mut h, "run", run);
    h.change(triage_rules(json!([hold()]))).await;
    let running = h.start().await;
    let first = pass(&h, "one", "demo").await;
    let second = pass(&h, "two", "other").await;
    h.state("held", Some(2)).await;
    assert!(h.roles.runs().is_empty());
    h.change(triage_rules(json!([]))).await;
    h.ack(&first).await;
    h.ack(&second).await;
    // In this order on the hub, so the second starts after the end of the first.
    let turns = turns(&h, &["one", "two"]);
    assert_ne!(turns[0].0.body["id"], turns[1].0.body["id"]);
    let runs = h.roles.runs();
    let repos: Vec<_> = runs
        .iter()
        .map(|run| run["request"]["notes"][0]["note"]["env"]["about"]["repo"].clone())
        .collect();
    assert_eq!(repos, ["demo", "other"]);
    for run in &runs {
        assert!(run["request"]["binding"].get("session").is_none());
        assert!(!run["request"].to_string().contains(SESSION));
    }
    // The seat keeps its newest end.
    let ended = h.record().await["turns"].clone();
    assert_eq!(ended.as_array().unwrap().len(), 1);
    assert_eq!(ended[0]["body"]["notes"][0]["id"], "two");
    for write in h.p.hub.writes() {
        // The bridge read the run that names the session.
        if write.name == SEAT {
            let mut ends = write.value["turns"].as_array().into_iter().flatten();
            assert!(ends.all(|t| t["model_ran"] == true));
        }
        assert!(!write.value.to_string().contains(SESSION), "{}", write.name);
    }
    opened_no_topic(&h);
    running.stop().await.unwrap();
    h.check();
}
