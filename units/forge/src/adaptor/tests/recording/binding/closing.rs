use super::*;

#[tokio::test(start_paused = true)]
async fn ready_updates_the_generated_closing_block() {
    for (text, expected) in [
        ("Closes #41,#43", "Closes #12\nAlso settles #41, #43"),
        ("Closes #41, #43", "Closes #12\nAlso settles #41, #43"),
        ("Closes #404, #405 after review", "Closes #12"),
        ("Closes the gap, #404", "Closes #12"),
        (
            "Closes #41\nAlso settles #43, #41\nCloses #12",
            "Closes #12\nAlso settles #41, #43",
        ),
        ("Refs #12", "Part of #12"),
        (
            "Closes https://forge.example/Owner/demo/issues/41",
            "Closes #12\nAlso settles #41",
        ),
        ("Part of #12\nCloses #41", "Part of #12\nAlso settles #41"),
        ("Ready.", "Closes #12"),
        (
            "Ready.\n\n```text <!-- example -->\nCloses #404\n```",
            "Closes #12",
        ),
        (
            "Ready.\n\n<!-- hidden\nCloses #404\n-->\n    Closes #404",
            "Closes #12",
        ),
        ("Ready.\n\n```text\nCloses #404\n```", "Closes #12"),
        (
            "<!-- first\n--> <!-- second\nCloses #404\n```\n-->\nCloses #41",
            "Closes #12\nAlso settles #41",
        ),
    ] {
        let (bus, _) = MemoryHub::scripted();
        let state = Arc::new(StdMutex::new(Forge::default()));
        let ingress = start(&bus, &state);
        let first = ready_note(&ingress);
        assert_eq!(apply(&ingress, &first).await, Handled::Done);
        let rest = {
            let mut state = state.lock().unwrap();
            let body = state.pulls.iter_mut().find(|p| p["number"] == 40).unwrap()["body"]
                .as_str()
                .unwrap();
            let marker = body.strip_prefix("Closes #12\n\n").unwrap();
            let rest = format!("Scope details.\n\n{marker}\n\nMore details.");
            state.pulls.iter_mut().find(|p| p["number"] == 40).unwrap()["body"] =
                json!(format!("Closes #12\n\n{rest}"));
            rest
        };
        let mut second = ready_note(&ingress);
        second.env.id = "closing-ready".into();
        second.body["text"] = json!(text);
        assert_eq!(apply(&ingress, &second).await, Handled::Done, "{text}");
        let expected_body = format!("{expected}\n\n{rest}");
        let state = state.lock().unwrap();
        assert_eq!(state.pulls.last().unwrap()["body"], expected_body);
        assert_eq!(
            state.written.contains(&"PATCH pulls/40".into()),
            expected != "Closes #12"
        );
    }
}

#[tokio::test(start_paused = true)]
async fn invalid_closing_targets_are_refused_to_the_worker_before_creating_a_pr() {
    for (line, reason) in [
        ("Closes #404", "#404 is not an issue in demo"),
        ("Closes #404, #405", "#404 is not an issue in demo"),
        ("Closes #41, #404", "#404 is not an issue in demo"),
        (
            "Closes other/repo#41, #43",
            "must name issues in this repository",
        ),
        (
            "Closes https://forge.example/other/repo/issues/41",
            "must name issues in this repository",
        ),
        (
            "Closes other/repo#41",
            "must name issues in this repository",
        ),
    ] {
        let (bus, _) = MemoryHub::scripted();
        let state = Arc::new(StdMutex::new(Forge::default()));
        let ingress = start(&bus, &state);
        let mut ready = ready_note(&ingress);
        ready.body["text"] = json!(line);
        let result = ready::handle(&ingress, ingress.hub.as_ref(), &ready).await;
        assert!(matches!(result, Handled::Refused(why) if why.contains(reason)));
        let events = super::refused::events(&bus);
        assert_eq!(events[0].body["to"], "worker");
        assert_eq!(state.lock().unwrap().posts, 0);
    }
}

#[tokio::test(start_paused = true)]
async fn a_new_pull_request_is_created_with_its_closing_block() {
    for (text, expected) in [
        ("Closes #41", "Closes #12\nAlso settles #41"),
        ("Part of #12", "Part of #12"),
        ("Closes #12", "Closes #12"),
    ] {
        let (bus, _) = MemoryHub::scripted();
        let state = Arc::new(StdMutex::new(Forge::default()));
        let ingress = start(&bus, &state);
        let mut ready = ready_note(&ingress);
        ready.body["text"] = json!(text);
        assert_eq!(apply(&ingress, &ready).await, Handled::Done, "{text}");
        let state = state.lock().unwrap();
        assert_eq!(state.posts, 1);
        assert!(state.written.is_empty(), "{:?}", state.written);
        let body = state.pulls.last().unwrap()["body"].as_str().unwrap();
        assert!(
            body.starts_with(&format!("{expected}\n\n<!-- forge-task-")),
            "{body}"
        );
    }
}

#[tokio::test(start_paused = true)]
async fn a_lost_closing_edit_reply_is_recovered() {
    let (bus, _) = MemoryHub::scripted();
    let state = Arc::new(StdMutex::new(Forge::default()));
    let ingress = start(&bus, &state);
    assert_eq!(apply(&ingress, &ready_note(&ingress)).await, Handled::Done);
    state.lock().unwrap().write_answers = vec![None];
    let mut ready = ready_note(&ingress);
    ready.env.id = "closing-ready".into();
    ready.body["text"] = json!("Closes #41");
    assert!(matches!(apply(&ingress, &ready).await, Handled::Stuck(_)));
    assert_eq!(apply(&ingress, &ready).await, Handled::Done);
    let state = state.lock().unwrap();
    assert_eq!(state.written, ["PATCH pulls/40"]);
    assert!(
        state.pulls.last().unwrap()["body"]
            .as_str()
            .unwrap()
            .starts_with("Closes #12\nAlso settles #41\n\n<!-- forge-task-")
    );
}

#[tokio::test(start_paused = true)]
async fn a_lost_create_reply_keeps_the_closing_block_known() {
    let (bus, _) = MemoryHub::scripted();
    let state = Arc::new(StdMutex::new(Forge {
        lose_reply: true,
        ..Default::default()
    }));
    let ingress = start(&bus, &state);
    let mut first = ready_note(&ingress);
    first.body["text"] = json!("Closes #41");
    assert!(matches!(apply(&ingress, &first).await, Handled::Stuck(_)));
    let mut second = ready_note(&ingress);
    second.env.id = "closing-ready".into();
    second.body["text"] = json!("Closes #43");
    assert_eq!(apply(&ingress, &second).await, Handled::Done);
    let state = state.lock().unwrap();
    assert_eq!(state.posts, 1);
    assert_eq!(state.written, ["PATCH pulls/40"]);
    let body = state.pulls.last().unwrap()["body"].as_str().unwrap();
    assert!(
        body.starts_with("Closes #12\nAlso settles #43\n\n<!-- forge-task-"),
        "{body}"
    );
}

#[tokio::test(start_paused = true)]
async fn an_edit_by_somebody_before_any_read_is_kept() {
    let mut nth = 1;
    loop {
        let (bus, _) = MemoryHub::scripted();
        let state = Arc::new(StdMutex::new(Forge::default()));
        let ingress = start(&bus, &state);
        assert_eq!(apply(&ingress, &ready_note(&ingress)).await, Handled::Done);
        state.lock().unwrap().change = Some(("pulls/40", nth, |f| {
            let pull = f.pulls.last_mut().unwrap();
            let body = pull["body"].as_str().unwrap();
            pull["body"] = json!(format!("{body}\n\nSomebody's words."));
        }));
        let mut ready = ready_note(&ingress);
        ready.env.id = "closing-ready".into();
        ready.body["text"] = json!("Closes #41");
        if apply(&ingress, &ready).await != Handled::Done {
            assert_eq!(apply(&ingress, &ready).await, Handled::Done, "read {nth}");
        }
        let state = state.lock().unwrap();
        assert_eq!(state.written, ["PATCH pulls/40"], "read {nth}");
        if state.change.is_some() {
            break;
        }
        let body = state.pulls.last().unwrap()["body"].as_str().unwrap();
        assert!(body.starts_with("Closes #12\nAlso settles #41\n\n<!-- forge-task-"));
        assert!(body.ends_with("-->\n\nSomebody's words."), "read {nth}");
        nth += 1;
    }
    // At least the first read, the one before the write and the one after it.
    assert!(nth > 3, "{nth}");
}
