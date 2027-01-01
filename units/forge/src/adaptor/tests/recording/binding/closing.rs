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
        let state = state.lock().unwrap();
        let said = text.starts_with("Ready.\n\n") || text.starts_with("<!--");
        let mut expected_body = format!("{expected}\n\n{rest}");
        if said {
            // The words have tests of their own. Here they stand right above the marker.
            let body = state.pulls.last().unwrap()["body"].as_str().unwrap();
            let (_, part) = body.split_once("<!-- forge-ready ").unwrap();
            let (part, _) = part.split_once("<!-- /forge-ready -->").unwrap();
            let part = format!("<!-- forge-ready {part}<!-- /forge-ready -->\n\n");
            expected_body = expected_body.replace("<!-- forge-task", &(part + "<!-- forge-task"));
        }
        assert_eq!(state.pulls.last().unwrap()["body"], expected_body);
        assert_eq!(
            state.written.contains(&"PATCH pulls/40".into()),
            said || expected != "Closes #12"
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

fn says(ingress: &Ingress, id: &str, words: &str) -> Message {
    let mut ready = ready_note(ingress);
    ready.env.id = id.into();
    ready.body["text"] = json!(format!(
        "[claude] Ready for task demo#12 at {HEAD}\n\n{words}"
    ));
    ready
}

/// The part with that number and these words above the marker of `body`, up to the
/// marker's own id.
fn part(body: &str, number: u64, words: &str) -> String {
    let (_, marker) = body.rsplit_once("<!-- forge-task-").unwrap();
    let (marker, _) = marker.split_once(" -->").unwrap();
    let digest = crate::fact::digest(&(marker, number, words));
    format!(
        "<!-- forge-ready {number} {digest} -->\n{words}\n<!-- /forge-ready -->\n\n<!-- forge-task-"
    )
}

fn description(state: &StdMutex<Forge>) -> String {
    let state = state.lock().unwrap();
    let pull = state.pulls.iter().find(|p| p["number"] == 40).unwrap();
    pull["body"].as_str().unwrap().to_owned()
}

#[tokio::test(start_paused = true)]
async fn a_later_ready_at_the_same_head_replaces_only_the_authors_words() {
    let (bus, _) = MemoryHub::scripted();
    let state = Arc::new(StdMutex::new(Forge::default()));
    let ingress = start(&bus, &state);
    let first = says(&ingress, "first", "- #41 done.\n\nAlso settles #41");
    assert_eq!(apply(&ingress, &first).await, Handled::Done);
    let made = description(&state);
    let words = part(&made, 1, "- #41 done.");
    let head = format!("Closes #12\nAlso settles #41\n\n{words}");
    assert!(made.starts_with(&head), "{made}");
    assert!(state.lock().unwrap().written.is_empty());

    // Somebody writes around them, and changes the closing lines too.
    let marker = &made[made.find("<!-- forge-task-").unwrap()..];
    let old = part(&made, 1, "- #41 done.");
    let old = old.strip_suffix("<!-- forge-task-").unwrap();
    let above = format!("Closes #12, by hand\n\nAbove.\n\n{old}Between.\n\n");
    let edited = format!("{above}{marker}\n\nBelow.");
    state.lock().unwrap().pulls.last_mut().unwrap()["body"] = json!(edited);
    // The old part can be a copy now, so it stays. From then on the new one is known.
    let added = |number, words: &str| {
        let words = part(&made, number, words);
        let words = words.strip_suffix("<!-- forge-task-").unwrap();
        format!("{above}{words}{marker}\n\nBelow.")
    };
    for (id, words) in [
        ("same", "- #41 done."),
        ("second", "- #41 left out."),
        ("third", "- #41 again."),
        ("none", ""),
    ] {
        let ready = says(&ingress, id, words);
        assert_eq!(apply(&ingress, &ready).await, Handled::Done, "{id}");
        let shown = match id {
            "same" => edited.clone(),
            "second" => added(2, "- #41 left out."),
            _ => added(3, "- #41 again."),
        };
        assert_eq!(description(&state), shown, "{id}");
        let writes = match id {
            "same" => 0,
            "second" => 1,
            _ => 2,
        };
        assert_eq!(state.lock().unwrap().written.len(), writes, "{id}");
    }
    assert_eq!(state.lock().unwrap().posts, 1);
    // The head has not moved, so no event says that it has.
    let stored = bus.stored();
    let mut events = stored.iter().map(|s| s.decode().unwrap());
    assert!(!events.any(|m| m.body["kind"] == "pull-request-synchronized"));
}

#[tokio::test(start_paused = true)]
async fn words_whose_create_or_edit_has_no_answer_are_replaced_once_it_is_found() {
    for lose_create in [true, false] {
        let (bus, _) = MemoryHub::scripted();
        let state = Arc::new(StdMutex::new(Forge {
            lose_reply: lose_create,
            ..Default::default()
        }));
        let ingress = start(&bus, &state);
        let first = says(&ingress, "first", "One.");
        let answer = apply(&ingress, &first).await;
        assert_eq!(matches!(answer, Handled::Stuck(_)), lose_create);
        if !lose_create {
            state.lock().unwrap().write_answers = vec![None];
        }
        let second = says(&ingress, "second", "Two.");
        let answer = apply(&ingress, &second).await;
        assert_eq!(matches!(answer, Handled::Stuck(_)), !lose_create);
        assert_eq!(apply(&ingress, &second).await, Handled::Done);
        let body = description(&state);
        let words = part(&body, 2, "Two.");
        assert!(
            body.starts_with(&format!("Closes #12\n\n{words}")),
            "{body}"
        );
        let state = state.lock().unwrap();
        assert_eq!(state.posts, 1);
        assert_eq!(state.written, ["PATCH pulls/40"]);
    }
}

#[tokio::test(start_paused = true)]
async fn a_description_without_the_marker_takes_no_words_and_holds_no_ready() {
    let (bus, _) = MemoryHub::scripted();
    let state = Arc::new(StdMutex::new(Forge::default()));
    let ingress = start(&bus, &state);
    assert_eq!(apply(&ingress, &ready_note(&ingress)).await, Handled::Done);
    state.lock().unwrap().pulls.last_mut().unwrap()["body"] = json!("All new.");
    let ready = says(&ingress, "words", "One.");
    assert_eq!(apply(&ingress, &ready).await, Handled::Done);
    assert_eq!(description(&state), "All new.");
    assert!(state.lock().unwrap().written.is_empty());
}

#[tokio::test(start_paused = true)]
async fn what_somebody_wrote_beside_a_broken_part_stays() {
    for first_line in [true, false] {
        let (bus, _) = MemoryHub::scripted();
        let state = Arc::new(StdMutex::new(Forge::default()));
        let ingress = start(&bus, &state);
        let first = says(&ingress, "first", "One.");
        assert_eq!(apply(&ingress, &first).await, Handled::Done);
        let body = description(&state);
        let (above, marker) = body.split_once("\n\n<!-- forge-task-").unwrap();
        let begins = above.lines().find(|l| l.starts_with("<!-- forge-ready "));
        let broken = match first_line {
            true => format!("{}\n", begins.unwrap()),
            false => "<!-- /forge-ready -->\n".to_owned(),
        };
        let above = format!("{above}\n").replace(&broken, "") + "\nBy hand.\n\n";
        state.lock().unwrap().pulls.last_mut().unwrap()["body"] =
            json!(format!("{above}<!-- forge-task-{marker}"));
        for (number, words) in [(2, "Two."), (3, "Three."), (4, "Four.")] {
            let id = format!("later-{number}");
            let ready = says(&ingress, &id, words);
            assert_eq!(apply(&ingress, &ready).await, Handled::Done);
            let expected = format!("{above}{}{marker}", part(&body, number, words));
            assert_eq!(description(&state), expected, "{broken}{id}");
        }
    }
}

#[tokio::test(start_paused = true)]
async fn an_older_part_that_somebody_put_back_stays_though_the_edits_answer_was_lost() {
    for tried_again in [true, false] {
        let (bus, _) = MemoryHub::scripted();
        let state = Arc::new(StdMutex::new(Forge::default()));
        let ingress = start(&bus, &state);
        let first = says(&ingress, "first", "One.");
        assert_eq!(apply(&ingress, &first).await, Handled::Done);
        let old = description(&state);
        state.lock().unwrap().write_answers = vec![None];
        let second = says(&ingress, "second", "Two.");
        assert!(matches!(apply(&ingress, &second).await, Handled::Stuck(_)));
        assert!(description(&state).contains("Two."));
        if tried_again {
            assert_eq!(apply(&ingress, &second).await, Handled::Done);
        }
        // The forge gives the time in whole seconds, so it can be the same one.
        state.lock().unwrap().pulls.last_mut().unwrap()["body"] = json!(old);
        assert_eq!(apply(&ingress, &second).await, Handled::Done);
        let third = says(&ingress, "third", "Three.");
        assert_eq!(apply(&ingress, &third).await, Handled::Done);
        let now = description(&state);
        let (above, marker) = old.split_once("<!-- forge-task-").unwrap();
        // A Ready that is done is not tried again.
        let number = if tried_again { 3 } else { 4 };
        let expected = format!("{above}{}{marker}", part(&old, number, "Three."));
        assert_eq!(now, expected, "{tried_again}");
    }
}

#[tokio::test(start_paused = true)]
async fn an_edit_that_was_refused_leaves_the_earlier_part() {
    let (bus, _) = MemoryHub::scripted();
    let state = Arc::new(StdMutex::new(Forge::default()));
    let ingress = start(&bus, &state);
    let first = says(&ingress, "first", "One.");
    assert_eq!(apply(&ingress, &first).await, Handled::Done);
    let old = description(&state);
    state.lock().unwrap().write_answers = vec![Some(500)];
    let second = says(&ingress, "second", "Two.");
    assert!(matches!(apply(&ingress, &second).await, Handled::Stuck(_)));
    assert_eq!(description(&state), old);
    assert_eq!(apply(&ingress, &second).await, Handled::Done);
    let (above, marker) = old.split_once("<!-- forge-task-").unwrap();
    let expected = format!("{above}{}{marker}", part(&old, 3, "Two."));
    assert_eq!(description(&state), expected);
}

#[tokio::test(start_paused = true)]
async fn an_edit_that_was_not_sent_is_made_in_place_by_the_next_attempt() {
    let (bus, _) = MemoryHub::scripted();
    let state = Arc::new(StdMutex::new(Forge::default()));
    let ingress = start(&bus, &state);
    let first = says(&ingress, "first", "One.");
    assert_eq!(apply(&ingress, &first).await, Handled::Done);
    // Somebody changes the closing line before each read in turn, also the one right before
    // the edit. That line is not of what stands around the words.
    let (mut nth, mut again) = (1, 0);
    loop {
        state.lock().unwrap().change = Some(("pulls/40", nth, |f| {
            let pull = f.pulls.last_mut().unwrap();
            let body = pull["body"].as_str().unwrap();
            let (verb, rest) = body.split_once(" #12\n\n").unwrap();
            let verb = if verb == "Closes" {
                "Part of"
            } else {
                "Closes"
            };
            pull["body"] = json!(format!("{verb} #12\n\n{rest}"));
        }));
        let ready = says(&ingress, &format!("try-{nth}"), &format!("Try {nth}."));
        if apply(&ingress, &ready).await != Handled::Done {
            again += 1;
            assert_eq!(apply(&ingress, &ready).await, Handled::Done);
        }
        let now = description(&state);
        assert_eq!(now.matches("<!-- /forge-ready -->").count(), 1, "{now}");
        assert!(now.contains(&format!("Try {nth}.")), "{now}");
        if state.lock().unwrap().change.is_some() {
            break;
        }
        nth += 1;
    }
    assert!(again > 0);
}

#[tokio::test(start_paused = true)]
async fn an_edit_of_the_closing_lines_keeps_the_words_known() {
    let (bus, _) = MemoryHub::scripted();
    let state = Arc::new(StdMutex::new(Forge::default()));
    let ingress = start(&bus, &state);
    let first = says(&ingress, "first", "Closes");
    assert_eq!(apply(&ingress, &first).await, Handled::Done);
    // One edit of the closing lines alone, and one with new words.
    for (id, text, closes, number, shown) in [
        ("alone", "Part of #12", "Part of #12", 1, "Closes"),
        (
            "both",
            "Two.\n\nAlso settles #41",
            "Closes #12\nAlso settles #41",
            2,
            "Two.",
        ),
    ] {
        let ready = says(&ingress, id, text);
        assert_eq!(apply(&ingress, &ready).await, Handled::Done, "{id}");
        let now = description(&state);
        let expected = format!("{closes}\n\n{}", part(&now, number, shown));
        assert!(now.starts_with(&expected), "{now}");
        assert_eq!(now.matches("<!-- /forge-ready -->").count(), 1, "{now}");
    }
}

#[tokio::test(start_paused = true)]
async fn closing_lines_are_left_alone_if_the_marker_is_only_in_a_code_block() {
    for end in ["\n```", ""] {
        let (bus, _) = MemoryHub::scripted();
        let state = Arc::new(StdMutex::new(Forge::default()));
        let ingress = start(&bus, &state);
        assert_eq!(apply(&ingress, &ready_note(&ingress)).await, Handled::Done);
        let made = description(&state);
        let marker = made.strip_prefix("Closes #12\n\n").unwrap();
        let body = format!("Closes #12\n\n```md\n{marker}{end}");
        state.lock().unwrap().pulls.last_mut().unwrap()["body"] = json!(body);
        let ready = says(&ingress, "closes", "One.\n\nAlso settles #41");
        let answer = ready::handle(&ingress, ingress.hub.as_ref(), &ready).await;
        let refused = matches!(&answer, Handled::Refused(why) if why.contains("code block"));
        assert!(refused, "{answer:?}");
        assert_eq!(description(&state), body);
        assert!(state.lock().unwrap().written.is_empty());
    }
}

#[tokio::test(start_paused = true)]
async fn a_pin_updaters_ready_leaves_the_authors_words() {
    let (bus, _) = MemoryHub::scripted();
    let state = Arc::new(StdMutex::new(Forge::default()));
    let ingress = start(&bus, &state);
    let mut ready = says(&ingress, "pins", "Merge loss check\ncheck incomplete: one.");
    let seat = json!(ready.env.seat_parts).to_string();
    let seat = seat.replace("\"impl\"", "\"pin\"");
    ready.env.seat_parts = serde_json::from_str(&seat).unwrap();
    ready.env.role = Some("pin-updater".into());
    let work = ready::slot_for_test(&ingress, &ready).await;
    assert_eq!(work["worker"], "pin");
    assert!(work.get("said").is_none(), "{work}");
}

#[tokio::test(start_paused = true)]
async fn a_full_description_stays_and_its_ready_goes_on() {
    let (bus, _) = MemoryHub::scripted();
    let state = Arc::new(StdMutex::new(Forge::default()));
    let ingress = start(&bus, &state);
    assert_eq!(apply(&ingress, &ready_note(&ingress)).await, Handled::Done);
    let full = format!("{}\n\n{}", description(&state), "x".repeat(60_000));
    state.lock().unwrap().pulls.last_mut().unwrap()["body"] = json!(full);
    let ready = says(&ingress, "words", "One.");
    assert_eq!(apply(&ingress, &ready).await, Handled::Done);
    assert_eq!(description(&state), full);
    assert!(state.lock().unwrap().written.is_empty());
    // Its closing lines are written all the same.
    let ready = says(&ingress, "closes", "One.\n\nAlso settles #41");
    assert_eq!(apply(&ingress, &ready).await, Handled::Done);
    let closes = full.replacen("Closes #12\n", "Closes #12\nAlso settles #41\n", 1);
    assert_eq!(description(&state), closes);
}
