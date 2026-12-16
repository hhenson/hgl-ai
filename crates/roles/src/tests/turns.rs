use super::*;

#[cfg(feature = "integration-tests")]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_legacy_link_cannot_redirect_the_next_turn_prompt() {
    let h = harness();
    let outside = h.root.join("outside");
    std::fs::write(&outside, "unchanged").unwrap();
    h.script(
        "codex",
        &format!(
            r#"
if [ "$n" = 1 ]; then
    ln -sf '{}' "$HGL_AI_TASK_DIR/turn.lock" || exit 1
fi
cat '{}'
"#,
            outside.display(),
            fixture("codex-ok.jsonl")
        ),
    );
    let (tx, j) = h.start(&["w1"]);
    let first = h.bus.push("w1", note(Kind::Assign, "w1", 7, "first turn"));
    assert_eq!(h.bus.wait_settled(first).await, [Ev::Ack]);
    let dir = h.work().join("w1/demo-7");
    assert_eq!(std::fs::read_link(dir.join("turn.lock")).unwrap(), outside);
    let next = h
        .bus
        .push("w1", note(Kind::Question, "w1", 7, "second prompt"));
    assert_eq!(h.bus.wait_settled(next).await, [Ev::Ack]);
    stop(tx, j).await;
    assert_eq!(std::fs::read_to_string(outside).unwrap(), "unchanged");
    assert!(h.calls("codex")[1].stdin.contains("second prompt"));
}

fn scripted_output(runtime: Runtime, capture: bool, lines: &str) -> hgl_ai_seats::TurnOutput {
    use hgl_ai_seats::{
        adapter::{Parser, capture::Capture},
        proc::{Ended, Run},
    };
    let mut parser = Parser::new(runtime);
    let mut captured = Capture::new(runtime, capture);
    for line in lines.lines() {
        parser.line(line);
        captured.line(line);
    }
    hgl_ai_seats::TurnOutput {
        run: Run {
            ended: Ended::Exited(0),
            stderr_tail: String::new(),
            long_lines: 0,
            reaped: true,
        },
        parsed: parser.finish(true, ""),
        captured: captured.finish(),
    }
}

fn codex_ok() -> Launcher {
    Arc::new(|_, runtime, capture| {
        assert_eq!(runtime, Runtime::Codex);
        scripted_output(
            runtime,
            capture,
            include_str!("../../../seats/fixtures/codex-ok.jsonl"),
        )
    })
}

#[tokio::test(start_paused = true)]
async fn pinned_launch_and_recorded_author_use_the_same_family() {
    let mut h = harness();
    h.cfg.seats[0].binding = Binding {
        runtime: Runtime::Agy,
        profile: None,
        family: Some(Family::Gemini),
        model: Some("claude-test-frontier".into()),
        tier: None,
        effort: Some("high".into()),
    };
    assert!(h.cfg.validate().is_err());
    h.cfg.seats[0].binding.family = Some(Family::Claude);
    h.cfg.validate().unwrap();
    let calls = Arc::new(std::sync::Mutex::new(Vec::new()));
    let launched = calls.clone();
    h.launcher = Some(Arc::new(move |spec, runtime, capture| {
        assert_eq!(runtime, Runtime::Agy);
        assert!(spec.program.ends_with("agy"));
        launched.lock().unwrap().push(spec.args.clone());
        scripted_output(
            runtime,
            capture,
            include_str!("../../../seats/fixtures/agy-ok.jsonl"),
        )
    }));
    let (tx, j) = h.start(&["w1"]);
    let seq = h
        .bus
        .push("w1", note(Kind::Assign, "w1", 14, "Pinned model"));
    assert_eq!(h.bus.wait_settled(seq).await, [Ev::Ack]);
    stop_after_fetch(tx, j).await;
    let calls = calls.lock().unwrap();
    assert_eq!(calls.len(), 1);
    assert!(
        calls[0]
            .windows(2)
            .any(|a| a == ["--model", "claude-test-frontier-high"])
    );
    let file = hgl_ai_tree::read_task(&h.work().join("w1/demo-14")).unwrap();
    assert_eq!(file.families, [Family::Claude]);
    assert_eq!(
        h.bus.trees()["build-1.w1.demo-14"].families,
        [Family::Claude]
    );
}

/// hgl-ai#728 phase 3/4: a captured seat's turn publishes one record with its trigger,
/// the runtime's summary and thinking, the CLI audit's semantic action and the turn id as
/// the processes' `HGL_AI_TURN` marker. The stream's guess at the same `hgl-ai` operation
/// is dropped, and thinking is redacted like every other free-text field.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_captured_turn_publishes_one_merged_record() {
    let mut h = harness();
    h.cfg.seats[0].role = Role::Architect;
    h.cfg.validate().unwrap();
    let secret = "ghp_abcdefghijklmnopqrst";
    let home = format!("/{}/{}", "home", "someone");
    h.script(
        "codex",
        &format!(
            "printf '%s' \"$HGL_AI_TURN\" > \"$HGL_AI_TASK_DIR/seen-turn\"\n\
             cat '{f}'\n\
             echo '{{\"type\":\"item.completed\",\"item\":{{\"type\":\"reasoning\",\"text\":\"weigh {secret} at {home}/notes\"}}}}'\n\
             echo '{{\"type\":\"item.completed\",\"item\":{{\"type\":\"command_execution\",\"command\":\"cargo test -p hgl-ai-proto\",\"exit_code\":0}}}}'\n\
             echo '{{\"type\":\"item.completed\",\"item\":{{\"type\":\"command_execution\",\"command\":\"hgl-ai note send --to controller --kind note\",\"exit_code\":0}}}}'\n\
             echo '{{\"kind\":\"note\",\"at\":\"20261202T143205Z\",\"note_kind\":\"note\",\"to\":\"controller\",\"repo\":\"demo\",\"issue\":6}}' >> \"$HGL_AI_TASK_DIR/turn-audit.jsonl\"\n\
             echo '{{\"kind\":\"decision\",\"at\":\"20261202T143206Z\",\"text\":\"prefer the stream\"}}' >> \"$HGL_AI_TASK_DIR/turn-audit.jsonl\"",
            f = fixture("codex-ok.jsonl")
        ),
    );
    let (tx, j) = h.start(&["w1"]);
    let id = h.bus.push(
        "w1",
        note(Kind::Question, "w1", 6, "[claude] Question: why?"),
    );
    eventually("turn acked", || h.bus.events(id) == [Ev::Ack]).await;
    let turns = h.bus.turns();
    assert_eq!(turns.len(), 1, "{turns:?}");
    let r = &turns[0];
    r.validate().unwrap();
    assert_eq!(r.seat.as_str(), "w1");
    assert_eq!(r.role, Role::Architect);
    assert_eq!(r.outcome, "clean");
    assert_eq!(r.summary.as_deref(), Some("OK"));
    let thinking = r.thinking.as_ref().expect("the reasoning item is recorded");
    assert_eq!(thinking.kind, "summary");
    assert!(thinking.text.contains("weigh"), "{thinking:?}");
    let json = serde_json::to_string(r).unwrap();
    assert!(!json.contains(secret), "{json}");
    assert!(!json.contains(&home), "{json}");
    assert_eq!(r.runbook, None, "only controller turns name a runbook");
    assert_eq!(r.trigger.len(), 1);
    assert_eq!(r.trigger[0].seq, id);
    assert_eq!(r.trigger[0].kind, Kind::Question);
    let seen = std::fs::read_to_string(h.work().join("w1/_inbox/seen-turn")).unwrap();
    assert_eq!(seen, r.id, "the record id is the processes' HGL_AI_TURN");
    assert!(r.actions.iter().any(|a| matches!(a,
        hgl_ai_proto::turns::TurnAction::Command { argv, exit, .. }
            if argv == "cargo test -p hgl-ai-proto" && *exit == Some(0))));
    assert!(
        r.actions
            .iter()
            .any(|a| matches!(a, hgl_ai_proto::turns::TurnAction::Note { .. }))
    );
    assert!(r.actions.iter().any(|a| matches!(a,
        hgl_ai_proto::turns::TurnAction::Decision { text, .. } if text == "prefer the stream")));
    assert!(
        !r.actions.iter().any(|a| matches!(a,
            hgl_ai_proto::turns::TurnAction::Command { argv, .. } if argv.contains("hgl-ai note"))),
        "the audit wins over the stream's guess: {:?}",
        r.actions
    );
    stop(tx, j).await;
}

/// A captured turn whose runtime exposed no thinking publishes the honest `none` state
/// rather than omitting the field.
#[tokio::test(start_paused = true)]
async fn a_captured_turn_without_thinking_says_none() {
    let mut h = harness();
    h.cfg.seats[0].role = Role::Architect;
    h.cfg.validate().unwrap();
    h.launcher = Some(codex_ok());
    let (tx, j) = h.start(&["w1"]);
    let id = h.bus.push(
        "w1",
        note(Kind::Question, "w1", 6, "[claude] Question: why?"),
    );
    assert_eq!(h.bus.wait_settled(id).await, [Ev::Ack]);
    let turns = h.bus.turns();
    assert_eq!(turns.len(), 1, "{turns:?}");
    let thinking = turns[0].thinking.as_ref().expect("thinking state");
    assert_eq!(thinking.kind, "none");
    assert!(thinking.text.is_empty());
    stop_after_fetch(tx, j).await;
}

/// A seat outside the capture scope publishes nothing.
#[tokio::test(start_paused = true)]
async fn an_uncaptured_seat_publishes_no_record() {
    let mut h = harness();
    h.launcher = Some(codex_ok());
    let (tx, j) = h.start(&["w1"]);
    let id = h.bus.push(
        "w1",
        note(Kind::Question, "w1", 6, "[claude] Question: why?"),
    );
    assert_eq!(h.bus.wait_settled(id).await, [Ev::Ack]);
    assert!(h.bus.turns().is_empty());
    stop_after_fetch(tx, j).await;
}

#[cfg(feature = "integration-tests")]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_oversized_line_is_skipped_and_the_next_line_is_parsed() {
    let h = harness();
    h.script(
        "codex",
        &format!(
            "head -c 3000000 /dev/zero | tr '\\0' x; echo\n\
             cat '{f}'",
            f = fixture("codex-ok.jsonl")
        ),
    );
    let (tx, j) = h.start(&["w1"]);
    let a = h.bus.push(
        "w1",
        note(Kind::Assign, "w1", 6, "[claude] Assign: demo#6 Six"),
    );
    eventually("the oversized-output turn acked", || {
        h.bus.events(a) == [Ev::Ack]
    })
    .await;
    stop(tx, j).await;
    assert_eq!(h.calls("codex").len(), 1);
    assert!(h.bus.failed_events().is_empty());
    let tf = hgl_ai_tree::read_task(&h.work().join("w1/demo-6")).unwrap();
    assert_eq!(
        tf.sessions.get("codex").map(String::as_str),
        Some(THREAD),
        "the line after the long one was parsed"
    );
}

#[cfg(feature = "integration-tests")]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_hang_is_killed_and_turns_never_overlap() {
    let mut h = harness();
    h.opts.turn_timeout = Duration::from_secs(2);
    let c = h.calls.display().to_string();
    h.script(
        "codex",
        &format!(
            "echo $$ >> '{c}/pids'\n\
             sleep 60 & echo $! >> '{c}/pids'\n\
             sleep 60"
        ),
    );
    let pids = || {
        std::fs::read_to_string(h.calls.join("pids"))
            .unwrap_or_default()
            .lines()
            .map(|l| l.parse().unwrap())
            .collect::<Vec<i32>>()
    };
    let (tx, j) = h.start(&["w1"]);
    let a = h.bus.push(
        "w1",
        note(Kind::Assign, "w1", 6, "[claude] Assign: demo#6 Six"),
    );
    eventually("the first turn and its helper recorded their pids", || {
        pids().len() == 2
    })
    .await;
    eventually("the first turn failed and settled", || {
        h.bus.events(a) == [Ev::Ack] && h.bus.failed_events().len() == 1
    })
    .await;
    for p in pids() {
        assert!(!alive(p), "{p} outlived the first turn");
    }
    let lock = FileLock::try_turn(&h.work(), &h.work().join("w1/demo-6"))
        .unwrap()
        .expect("no process from the first turn still holds its turn lock");
    drop(lock);

    let q = h.bus.push(
        "w1",
        note(Kind::Question, "w1", 6, "[claude] Question: why?"),
    );
    eventually("the second turn and its helper recorded their pids", || {
        pids().len() == 4
    })
    .await;
    eventually("the second turn failed and settled", || {
        h.bus.events(q) == [Ev::Ack] && h.bus.failed_events().len() == 2
    })
    .await;
    stop(tx, j).await;
    assert_eq!(h.calls("codex").len(), 2, "one turn each, no blind retry");
    assert_eq!(pids().len(), 4);
    for p in pids() {
        assert!(!alive(p), "{p} outlived its turn");
    }
}

#[tokio::test(start_paused = true)]
async fn a_held_turn_lock_defers_the_turn() {
    let h = harness();
    h.script("codex", &format!("cat '{}'", fixture("codex-ok.jsonl")));
    let (tx, j) = h.start(&["w1"]);
    let a = h.bus.push(
        "w1",
        note(Kind::Assign, "w1", 7, "[claude] Assign: demo#7 Seven"),
    );
    paused_until("assign acked", || h.bus.events(a) == [Ev::Ack]).await;
    let held = turn_lock_paused(&h.work().join("w1/demo-7")).await;
    let q = h.bus.push(
        "w1",
        note(Kind::Question, "w1", 7, "[claude] Question: why?"),
    );
    settle(Duration::from_millis(800)).await;
    assert_eq!(
        h.calls("codex").len(),
        1,
        "no second turn while the lock is held"
    );
    assert!(
        h.bus.events(q).is_empty(),
        "the note waits; it is neither acked nor naked"
    );
    assert!(h.bus.progressed(q), "and kept alive");
    assert_eq!(
        h.bus
            .sent_containing("still holds the turn lock of demo#7")
            .len(),
        1
    );
    drop(held);
    paused_until("question acked", || h.bus.events(q) == [Ev::Ack]).await;
    assert_eq!(h.calls("codex").len(), 2);
    stop_paused(tx, j).await;
}

#[tokio::test(start_paused = true)]
async fn shutdown_stops_a_running_turn_after_the_grace_and_naks() {
    let h = harness();
    let pid = h.calls.join("pid");
    h.script(
        "codex",
        &format!(
            "echo $$ > '{p}.new' && mv '{p}.new' '{p}'; sleep 60",
            p = pid.display()
        ),
    );
    let (tx, j) = h.start(&["w1"]);
    let a = h.bus.push(
        "w1",
        note(Kind::Assign, "w1", 8, "[claude] Assign: demo#8 Eight"),
    );
    paused_until("turn running", || pid.exists()).await;
    stop_paused(tx, j).await;
    assert_eq!(h.bus.events(a), [Ev::Nak(Duration::from_millis(50))]);
    let p: i32 = std::fs::read_to_string(&pid)
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    assert!(!alive(p));
}

/// The inbox fetcher ending under a running turn (the race behind a shutdown that left the
/// turn running): the turn is stopped and its note naked, as at shutdown.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_failed_inbox_fetcher_stops_the_running_turn() {
    let h = harness();
    let pid = h.calls.join("pid");
    h.script(
        "codex",
        &format!(
            "echo $$ > '{p}.new' && mv '{p}.new' '{p}'; sleep 60",
            p = pid.display()
        ),
    );
    let (tx, j) = h.start(&["w1"]);
    let a = h.bus.push(
        "w1",
        note(Kind::Assign, "w1", 9, "[claude] Assign: demo#9 Nine"),
    );
    eventually("turn running", || pid.exists()).await;
    h.bus.break_inbox();
    eventually("the turn's note naked", || {
        h.bus.events(a) == [Ev::Nak(Duration::from_millis(50))]
    })
    .await;
    let p: i32 = std::fs::read_to_string(&pid)
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    eventually("the turn stopped", || !alive(p)).await;
    stop(tx, j).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn startup_report_and_heartbeat() {
    let h = harness();
    std::fs::create_dir_all(h.work().join("w1/demo-12/src")).unwrap();
    let (tx, j) = h.start(&[]);
    eventually("report", || {
        !h.bus.sent_containing("work_root uses").is_empty()
    })
    .await;
    let r = &h.bus.sent_containing("work_root uses")[0];
    assert_eq!(
        (r.sender.as_str(), r.recipient.as_str(), r.kind),
        ("build-1", "claude", Kind::Note)
    );
    assert!(r.body.contains("1 trees"), "{}", r.body);
    eventually("both seats advertised", || {
        h.bus.last_host().is_some_and(|r| r.seats.len() == 2)
    })
    .await;
    let host = h.bus.last_host().unwrap();
    assert_eq!(host.host, "build-1");
    assert_eq!(host.memcap_gb, 96, "the default turn cap");
    assert_eq!(host.work_root_free_gb, 1000);
    assert_eq!(host.seats[0].seat.as_str(), "r1");
    assert_eq!(host.seats[0].effort.as_deref(), Some("xhigh"));
    assert_eq!(host.seats[1].effort.as_deref(), Some("high"));
    assert_eq!(
        (host.seats[1].seat.as_str(), host.seats[1].family),
        ("w1", Family::Gpt)
    );
    stop(tx, j).await;
}

/// A note at the bus's size limit reaches each CLI whole, on stdin: no argument carries it
/// (Linux caps one at 128 KiB), and the turn's prompt is kept in its directory.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_note_at_the_bus_limit_reaches_each_cli_whole_on_stdin() {
    let h = harness();
    let mut cfg = h.cfg.clone();
    cfg.seats.push(SeatConfig {
        name: seat("g1"),
        role: Role::Implementor,
        binding: Binding {
            profile: None,
            runtime: Runtime::Agy,
            family: Some(Family::Gemini),
            tier: Some(Tier::Frontier),
            model: None,
            effort: None,
        },
        cost: None,
        qualities: Vec::new(),
        fallback: vec![],
        memcap_gb: None,
        headless: false,
    });
    cfg.validate().unwrap();
    for rt in ["claude", "codex", "agy"] {
        h.script(rt, &format!("cat '{}'", fixture(&format!("{rt}-ok.jsonl"))));
    }
    let (tx, j) = h.start_with(&cfg, &["w1", "r1", "g1"]);
    for (s, rt) in [("w1", "codex"), ("r1", "claude"), ("g1", "agy")] {
        let n = near_limit(s);
        let whole = format!("---\n{}\n", n.body.trim_end());
        let q = h.bus.push(s, n);
        eventually("acked", || h.bus.events(q) == [Ev::Ack]).await;
        let calls = h.calls(rt);
        assert_eq!(calls.len(), 1, "{rt}");
        let c = &calls[0];
        assert!(
            c.args.iter().all(|a| a.len() < 4096),
            "{rt}: no argument carries the prompt"
        );
        let prompt = if rt == "agy" {
            if cfg!(target_os = "macos") {
                assert_eq!(
                    c.env
                        .get("AGY_CLI_FORCE_FILE_TOKEN_STORAGE")
                        .map(String::as_str),
                    Some("1")
                );
            }
            assert_eq!(c.stdin.lines().count(), 1, "one stream-json line");
            let v: serde_json::Value = serde_json::from_str(&c.stdin).unwrap();
            assert_eq!(v["event"], "user");
            v["message"]["content"].as_str().unwrap().to_string()
        } else {
            c.stdin.clone()
        };
        assert!(prompt.contains(&whole), "{rt}: the note arrives whole");
        assert!(!prompt.contains("truncated by the bridge"), "{rt}");
        let dir = h.work().join(s).join("_inbox/prompts");
        let recorded: Vec<_> = std::fs::read_dir(&dir).unwrap().flatten().collect();
        assert_eq!(recorded.len(), 1, "{rt}");
        assert!(
            std::fs::read_to_string(recorded[0].path()).unwrap() == prompt,
            "{rt}: the prompt recorded is the one sent"
        );
    }
    stop(tx, j).await;
}

/// A CLI that is not installed: the note is dropped at once, not naked until `max_deliver`
/// drops it, and the controller hears which.
#[tokio::test(start_paused = true)]
async fn a_missing_cli_drops_the_note_once_and_tells_the_controller() {
    let mut h = harness();
    h.opts
        .bins
        .insert(Runtime::Codex, h.bin.join("missing-codex"));
    let (tx, j) = h.start(&["w1"]);
    let n = h.bus.push(
        "w1",
        Note::new(seat("claude"), seat("w1"), Kind::Note, "hello"),
    );
    paused_until("terminated", || h.bus.events(n) == [Ev::Term]).await;
    settle(Duration::from_millis(300)).await;
    assert_eq!(h.bus.events(n), [Ev::Term], "not retried");
    let told = h
        .bus
        .sent_containing("cannot start a turn in the inbox directory");
    assert_eq!(told.len(), 1);
    assert_eq!(told[0].recipient.as_str(), "claude");
    for part in [
        "missing-codex: no such executable".to_string(),
        format!("seq {n} note from claude"),
    ] {
        assert!(told[0].body.contains(&part), "{part}: {}", told[0].body);
    }
    // The startup check told the controller first, before the note was dropped
    // (hgl-ai#713), naming only the runtime that is missing.
    let sent = h.bus.sent();
    let alert = sent
        .iter()
        .position(|n| n.body.contains("at startup, cannot start"))
        .expect("a startup alert");
    let dropped = sent
        .iter()
        .position(|n| n.body.contains("cannot start a turn in"))
        .unwrap();
    assert!(alert < dropped, "the alert precedes the drop");
    let alert = &sent[alert];
    assert_eq!(alert.recipient.as_str(), "claude");
    assert_eq!(alert.sender.as_str(), "w1");
    assert!(alert.body.contains("codex (") && alert.body.contains("missing-codex"));
    assert!(!alert.body.contains("agy ("), "{}", alert.body);
    assert!(alert.body.contains("these runtimes"), "{}", alert.body);
    assert_eq!(h.bus.sent_containing("at startup, cannot start").len(), 1);
    stop_paused(tx, j).await;
}

/// Every runtime of every served seat starts: no startup alert (hgl-ai#713).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn installed_clis_raise_no_startup_alert() {
    let h = harness();
    let (tx, j) = h.start(&["w1", "r1"]);
    eventually("the startup report", || {
        !h.bus.sent_containing("work_root uses").is_empty()
    })
    .await;
    assert!(h.bus.sent_containing("at startup, cannot start").is_empty());
    stop(tx, j).await;
}

/// The bridge's notes (cleanup receipts, gate changes, reports) go to the configured
/// controller seat, `[github] controller`, and each prompt names it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_bridges_notes_go_to_the_configured_controller() {
    let mut h = harness();
    h.cfg.github.controller = "boss".into();
    h.script("codex", &format!("cat '{}'", fixture("codex-ok.jsonl")));
    let (tx, j) = h.start(&["w1"]);
    eventually("the startup report", || {
        !h.bus.sent_containing("work_root uses").is_empty()
    })
    .await;
    let a = h.bus.push(
        "w1",
        note(Kind::Assign, "w1", 60, "[claude] Assign: demo#60 Sixty"),
    );
    eventually("assign acked", || h.bus.events(a) == [Ev::Ack]).await;
    assert!(
        h.calls("codex")[0]
            .stdin
            .contains("The controller is seat `boss`.")
    );
    let l = h.bus.push("w1", landed_for(&h, "w1", 60, false));
    eventually("landed acked", || h.bus.events(l) == [Ev::Ack]).await;
    h.bus.set_state("mode", "drain");
    h.bus.push(
        "w1",
        note(Kind::Assign, "w1", 61, "[claude] Assign: demo#61 Held"),
    );
    eventually("the gate change", || {
        !h.bus.sent_containing("mode is drain").is_empty()
    })
    .await;
    assert_eq!(h.bus.sent_containing("Cleanup: demo#60").len(), 1);
    let sent = h.bus.sent();
    assert!(sent.len() >= 3);
    for n in &sent {
        assert_eq!(n.recipient.as_str(), "boss", "{}", n.body);
    }
    stop(tx, j).await;
}

/// hgl-ai#1023 (R2, seats.md 6): a crash publishes one `failed` event with the task, the
/// note and the progress so far, and the note is settled at once: no written rule, no
/// second run.
#[tokio::test(start_paused = true)]
async fn a_crash_publishes_one_failed_event_with_its_task_and_no_second_run() {
    let h = harness();
    h.script("codex", "echo boom >&2; exit 2");
    let (tx, j) = h.start(&["w1"]);
    let a = h.bus.push(
        "w1",
        note(Kind::Assign, "w1", 5, "[claude] Assign: demo#5 Five"),
    );
    paused_until("the failed event and the settled note", || {
        h.bus.failed_events().len() == 1 && h.bus.events(a) == [Ev::Ack]
    })
    .await;
    let events = h.bus.failed_events();
    let e = &events[0];
    assert_eq!(
        (e.by.as_str(), e.kind),
        ("w1", hgl_ai_proto::EventKind::Failed)
    );
    assert_eq!(
        e.task.as_ref().map(|t| (t.repo.as_str(), t.issue)),
        Some(("demo", 5))
    );
    assert_eq!(
        e.note.as_ref().map(|n| (n.seq, n.kind, n.from.as_str())),
        Some((a, Kind::Assign, "claude"))
    );
    assert_eq!(
        e.ending,
        Some(hgl_ai_proto::EventEnding::Crashed {
            exit: Some(2),
            why: None,
        })
    );
    assert!(
        e.progress.as_deref().is_some_and(|p| !p.trim().is_empty()),
        "{e:?}"
    );
    assert!(e.retry.is_none(), "only a written rule retries");
    // Settled means no redelivery; a redelivery would be a second run.
    settle(Duration::from_secs(20)).await;
    assert_eq!(h.calls("codex").len(), 1);
    stop_paused(tx, j).await;
}

/// hgl-ai#1023: a listed network error is retried by its rule (its count and wait), then
/// failed. Both attempts are published; the note runs exactly twice.
#[tokio::test(start_paused = true)]
async fn a_listed_network_error_is_retried_by_its_rule_then_failed() {
    let mut h = harness();
    h.opts.retry = vec![hgl_ai_config::RetryRule {
        cause: hgl_ai_config::RetryCause::Network,
        count: 1,
        wait: "5s".into(),
    }];
    h.script(
        "codex",
        r#"printf '%s\n' '{"type":"turn.failed","error":{"message":"network error: connection reset by peer"}}'; exit 1"#,
    );
    let (tx, j) = h.start(&["w1"]);
    let a = h.bus.push(
        "w1",
        note(Kind::Assign, "w1", 6, "[claude] Assign: demo#6 Six"),
    );
    paused_until("the retrying event and the naked note", || {
        h.bus.failed_events().len() == 1
            && h.bus.events(a).contains(&Ev::Nak(Duration::from_secs(5)))
    })
    .await;
    let first = &h.bus.failed_events()[0];
    assert_eq!(
        first
            .retry
            .as_ref()
            .map(|r| (r.cause.as_str(), r.attempt, r.count, r.wait_secs)),
        Some(("network", 1, 1, 5))
    );
    paused_until("the final event after the retry", || {
        h.bus.failed_events().len() == 2 && h.bus.events(a).last() == Some(&Ev::Ack)
    })
    .await;
    assert_eq!(h.calls("codex").len(), 2, "one retry by the rule");
    let second = &h.bus.failed_events()[1];
    assert!(second.retry.is_none(), "the retries are spent");
    assert_eq!(
        second.ending,
        Some(hgl_ai_proto::EventEnding::Crashed {
            exit: Some(1),
            why: None,
        })
    );
    stop_paused(tx, j).await;
}

/// hgl-ai#1023: a stop at the run's hard time limit is published as a `failed` event that
/// names the limit, and it is not run again.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_stop_at_the_time_limit_is_published_and_not_run_again() {
    let mut h = harness();
    h.opts.turn_timeout = Duration::from_secs(2);
    h.opts.kill_grace = Duration::from_millis(500);
    h.script("codex", "exec sleep 60");
    let (tx, j) = h.start(&["w1"]);
    let a = h.bus.push(
        "w1",
        note(Kind::Assign, "w1", 7, "[claude] Assign: demo#7 Seven"),
    );
    eventually("the time-limit event and the settled note", || {
        h.bus.failed_events().len() == 1 && h.bus.events(a) == [Ev::Ack]
    })
    .await;
    let e = &h.bus.failed_events()[0];
    assert_eq!(
        e.ending,
        Some(hgl_ai_proto::EventEnding::Limit {
            limit: hgl_ai_proto::EventLimit::Time
        })
    );
    assert!(e.retry.is_none(), "a limit is not a passing cause");
    assert_eq!(h.calls("codex").len(), 1);
    stop(tx, j).await;
}

/// hgl-ai#1023 (roles.md 8): a controller turn carries the failed runs since its last
/// clean turn, with the task and the note, and leaves a cursor for the next batch.
#[tokio::test(start_paused = true)]
async fn a_controller_batch_carries_failed_runs_and_advances_its_cursor() {
    let mut h = harness();
    let mut controller = h.cfg.seats[0].clone();
    controller.name = seat("claude");
    controller.role = Role::Controller;
    controller.headless = true;
    h.cfg.seats.push(controller);
    h.cfg.validate().unwrap();
    h.script("codex", &format!("cat '{}'", fixture("codex-ok.jsonl")));
    let failed = hgl_ai_proto::Event {
        v: hgl_ai_proto::EVENT_VERSION,
        id: "w5-failed-41".into(),
        at: "20261206T120000Z".into(),
        by: "w5".into(),
        kind: hgl_ai_proto::EventKind::Failed,
        repo: Some("demo".into()),
        commit: None,
        pr: None,
        merge: None,
        forge: None,
        task: Some(hgl_ai_proto::EventTask {
            repo: "demo".into(),
            issue: 40,
        }),
        note: Some(hgl_ai_proto::EventNoteRef {
            seq: 12,
            kind: Kind::Assign,
            from: seat("claude"),
        }),
        turn: None,
        ending: Some(hgl_ai_proto::EventEnding::Crashed {
            exit: Some(2),
            why: None,
        }),
        progress: Some("two files edited, nothing pushed".into()),
        retry: None,
        tick: None,
        usage: None,
        refusal: None,
    };
    h.bus.push_event(failed);
    let (tx, j) = h.start(&["claude"]);
    let q = h.bus.push(
        "claude",
        note(Kind::Question, "claude", 6, "[claude] Question: why?"),
    );
    paused_until("the controller turn acked", || h.bus.events(q) == [Ev::Ack]).await;
    let prompt = &h.calls("codex")[0].stdin;
    for part in [
        "Failed runs since your last batch",
        "`w5-failed-41`",
        "demo#40",
        "note seq 12 (assign from claude)",
        "crashed (exit 2)",
        "two files edited, nothing pushed",
        "; final",
    ] {
        assert!(prompt.contains(part), "{part}: {prompt}");
    }
    let cursor = h
        .bus
        .state("failed.seen.claude")
        .expect("the controller's cursor");
    assert!(cursor.contains("\"seq\":1"), "{cursor}");
    stop_paused(tx, j).await;
}

/// hgl-ai#1023 r14 7038 P1: the final `failed` event is published before the notes are
/// settled. A transient publish failure leaves them unacknowledged; the event is retried
/// with the same id, and only its confirmation settles the run (which is not rerun).
#[tokio::test(start_paused = true)]
async fn a_transient_failed_event_publish_failure_holds_the_note_until_confirmed() {
    let mut h = harness();
    h.opts.hub_retry = Duration::from_secs(1);
    h.script("codex", "echo boom >&2; exit 2");
    h.bus.fail_event_publishes(1);
    let (tx, j) = h.start(&["w1"]);
    let assign = note(Kind::Assign, "w1", 8, "[claude] Assign: demo#8 Eight");
    let a = h.bus.push("w1", assign.clone());
    paused_until("the turn failed without a published event", || {
        h.bus.remaining_event_failures() == 0
    })
    .await;
    h.bus.fail_ack(a, 1);
    h.bus.redeliver("w1", a, assign.clone());
    settle(Duration::from_millis(200)).await;
    assert!(h.bus.failed_events().is_empty());
    assert!(
        h.bus.events(a).is_empty(),
        "the note is not settled before its failed event is confirmed"
    );
    paused_until("terminal report confirmed but ACK failed", || {
        h.bus.failed_events().len() == 1 && h.bus.last_ack_attempt(a) == Some(2)
    })
    .await;
    assert!(h.bus.events(a).is_empty());
    h.bus.deliver_again("w1", a, 3, assign.clone());
    h.bus.deliver_again("w1", a, 4, assign);
    paused_until("both buffered deliveries settled", || {
        h.bus.events(a) == [Ev::Ack, Ev::Ack]
    })
    .await;
    assert_eq!(h.bus.last_ack_attempt(a), Some(4));
    assert_eq!(h.bus.failed_events().len(), 1);
    assert_eq!(
        h.calls("codex").len(),
        1,
        "the run is not repeated to publish"
    );
    stop_paused(tx, j).await;
}

/// hgl-ai#1023 r14 7038 P1: when the publish commits but its reply is lost, the bridge
/// holds the note; after a restart the note redelivers, the rerun publishes the same
/// final event id (the hub drops it), and then settles.
#[tokio::test(start_paused = true)]
async fn a_lost_failed_event_publish_reply_is_deduped_across_a_restart() {
    let mut h = harness();
    h.opts.hub_retry = Duration::from_secs(3600);
    h.opts.nak_delay = Duration::from_millis(10);
    h.script("codex", "echo boom >&2; exit 2");
    h.bus.lose_event_publish_replies(1);
    let (tx, j) = h.start(&["w1"]);
    let a = h.bus.push(
        "w1",
        note(Kind::Assign, "w1", 9, "[claude] Assign: demo#9 Nine"),
    );
    paused_until("the event committed and its reply was lost", || {
        h.bus.failed_events().len() == 1 && h.bus.events(a).is_empty()
    })
    .await;
    stop_paused(tx, j).await;

    // The held note is handed back; the rerun's publish is the same id and is dropped.
    h.opts.hub_retry = Duration::from_millis(50);
    let (tx, j) = h.start(&["w1"]);
    paused_until("the rerun settled after the deduplicated publish", || {
        h.calls("codex").len() == 2 && h.bus.events(a).last() == Some(&Ev::Ack)
    })
    .await;
    assert_eq!(
        h.bus.failed_events().len(),
        1,
        "one report stands by its stable id"
    );
    stop_paused(tx, j).await;
}

/// hgl-ai#1023 r14 7038 P3: a controller batch carries the oldest failed events first,
/// pages the rest into the next batch, and says when more follow.
#[tokio::test(start_paused = true)]
async fn a_controller_batch_pages_failed_events_oldest_first() {
    let mut h = harness();
    let mut controller = h.cfg.seats[0].clone();
    controller.name = seat("claude");
    controller.role = Role::Controller;
    controller.headless = true;
    h.cfg.seats.push(controller);
    h.cfg.validate().unwrap();
    h.script("codex", &format!("cat '{}'", fixture("codex-ok.jsonl")));
    h.opts.controller_failed_max = 2;
    h.bus.set_state(
        "failed.seen.claude",
        "{\"seq\":0,\"at\":\"2026-01-01T00:00:00Z\"}",
    );
    for (id, issue) in [
        ("w5-failed-a", 40),
        ("w5-failed-b", 41),
        ("w5-failed-c", 42),
    ] {
        h.bus.push_event(hgl_ai_proto::Event {
            v: hgl_ai_proto::EVENT_VERSION,
            id: id.into(),
            at: "20261206T120000Z".into(),
            by: "w5".into(),
            kind: hgl_ai_proto::EventKind::Failed,
            repo: Some("demo".into()),
            commit: None,
            pr: None,
            merge: None,
            forge: None,
            task: Some(hgl_ai_proto::EventTask {
                repo: "demo".into(),
                issue,
            }),
            note: None,
            turn: None,
            ending: Some(hgl_ai_proto::EventEnding::Crashed {
                exit: Some(2),
                why: None,
            }),
            progress: Some("two files edited".into()),
            retry: None,
            tick: None,
            usage: None,
            refusal: None,
        });
    }
    let (tx, j) = h.start(&["claude"]);
    let q1 = h.bus.push(
        "claude",
        note(Kind::Question, "claude", 6, "[claude] Question: first"),
    );
    paused_until("the first controller turn acked", || {
        h.bus.events(q1) == [Ev::Ack]
    })
    .await;
    let first = &h.calls("codex")[0].stdin;
    for part in ["`w5-failed-a`", "`w5-failed-b`"] {
        assert!(first.contains(part), "{part}: {first}");
    }
    assert!(!first.contains("w5-failed-c"), "the third waits: {first}");
    assert!(
        first.contains("more failed events follow in the next batch"),
        "{first}"
    );
    let cursor = h.bus.state("failed.seen.claude").unwrap();
    assert!(cursor.contains("\"seq\":2"), "{cursor}");

    let q2 = h.bus.push(
        "claude",
        note(Kind::Question, "claude", 7, "[claude] Question: second"),
    );
    paused_until("the second controller turn acked", || {
        h.bus.events(q2) == [Ev::Ack]
    })
    .await;
    let second = &h.calls("codex")[1].stdin;
    assert!(second.contains("`w5-failed-c`"), "{second}");
    assert!(!second.contains("w5-failed-a"), "{second}");
    stop_paused(tx, j).await;
}

/// hgl-ai#1670: after committed pages, a transient cursor read error neither replays the
/// bootstrap window nor advances the cursor. The next healthy intake resumes after it.
#[tokio::test(start_paused = true)]
async fn a_cursor_read_error_leaves_committed_pages_pending_without_rewind() {
    let mut h = harness();
    let mut controller = h.cfg.seats[0].clone();
    controller.name = seat("claude");
    controller.role = Role::Controller;
    controller.headless = true;
    h.cfg.seats.push(controller);
    h.cfg.validate().unwrap();
    h.script("codex", &format!("cat '{}'", fixture("codex-ok.jsonl")));
    h.opts.controller_failed_max = 2;
    h.bus.set_state(
        "failed.seen.claude",
        "{\"seq\":0,\"at\":\"2026-01-01T00:00:00Z\"}",
    );
    for (id, issue) in [
        ("w5-failed-a", 40),
        ("w5-failed-b", 41),
        ("w5-failed-c", 42),
        ("w5-failed-d", 43),
        ("w5-failed-e", 44),
    ] {
        let mut event = hgl_ai_proto::Event::new(
            id.into(),
            "20261206T120000Z".into(),
            "w5".into(),
            hgl_ai_proto::EventKind::Failed,
        );
        event.task = Some(hgl_ai_proto::EventTask {
            repo: "demo".into(),
            issue,
        });
        event.ending = Some(hgl_ai_proto::EventEnding::Crashed {
            exit: Some(2),
            why: None,
        });
        h.bus.push_event(event);
    }
    let (tx, j) = h.start(&["claude"]);

    let q1 = h.bus.push(
        "claude",
        note(Kind::Question, "claude", 6, "[claude] Question: page one"),
    );
    paused_until("the first committed page", || h.bus.events(q1) == [Ev::Ack]).await;
    let first = &h.calls("codex")[0].stdin;
    assert!(first.contains("w5-failed-a") && first.contains("w5-failed-b"));
    assert!(!first.contains("w5-failed-c"));
    assert!(
        h.bus
            .state("failed.seen.claude")
            .unwrap()
            .contains("\"seq\":2")
    );

    let q2 = h.bus.push(
        "claude",
        note(Kind::Question, "claude", 6, "[claude] Question: page two"),
    );
    paused_until("the second committed page", || {
        h.bus.events(q2) == [Ev::Ack]
    })
    .await;
    let second = &h.calls("codex")[1].stdin;
    assert!(second.contains("w5-failed-c") && second.contains("w5-failed-d"));
    assert!(!second.contains("w5-failed-e"));
    let saved = h.bus.state("failed.seen.claude").unwrap();
    assert!(saved.contains("\"seq\":4"), "{saved}");

    h.bus.fail_state_get("failed.seen.claude", 1);
    let q3 = h.bus.push(
        "claude",
        note(
            Kind::Question,
            "claude",
            6,
            "[claude] Question: read failure",
        ),
    );
    paused_until("the read-failed batch completed without events", || {
        h.bus.events(q3) == [Ev::Ack]
    })
    .await;
    let failed_read = &h.calls("codex")[2].stdin;
    assert!(!failed_read.contains("w5-failed-"), "{failed_read}");
    assert_eq!(
        h.bus.state("failed.seen.claude").as_deref(),
        Some(saved.as_str())
    );

    let q4 = h.bus.push(
        "claude",
        note(
            Kind::Question,
            "claude",
            6,
            "[claude] Question: healthy read",
        ),
    );
    paused_until("the healthy batch resumed", || {
        h.bus.events(q4) == [Ev::Ack]
    })
    .await;
    let resumed = &h.calls("codex")[3].stdin;
    assert!(resumed.contains("w5-failed-e"), "{resumed}");
    assert!(!resumed.contains("w5-failed-a"), "{resumed}");
    assert!(
        h.bus
            .state("failed.seen.claude")
            .unwrap()
            .contains("\"seq\":5")
    );
    stop_paused(tx, j).await;
}

/// hgl-ai#15: a `build` note at an agent seat starts no turn; it is terminated and its
/// sender told.
#[tokio::test(start_paused = true)]
async fn a_build_note_at_an_agent_seat_is_refused() {
    let h = harness();
    h.script("codex", "echo should-not-run");
    let (tx, j) = h.start(&["w1"]);
    let mut n = Note::new(seat("w2"), seat("w1"), Kind::Build, "{\"v\":1}");
    n.repo = Some("demo".into());
    n.head = Some("a".repeat(40));
    let b = h.bus.push("w1", n);
    paused_until("terminated", || h.bus.events(b) == [Ev::Term]).await;
    paused_until("the sender told", || {
        !h.bus.sent_containing("[bridge] Not a builder").is_empty()
    })
    .await;
    let told = &h.bus.sent_containing("[bridge] Not a builder")[0];
    assert_eq!((told.recipient.as_str(), told.kind), ("w2", Kind::Note));
    assert!(
        told.body.contains("hgl-ai build run --platform"),
        "{}",
        told.body
    );
    settle(Duration::from_millis(200)).await;
    assert!(h.calls("codex").is_empty(), "no turn");
    stop_paused(tx, j).await;
}

/// The host record shows a seat's running turn, its task and when it started, and drops
/// it when the turn ends (hgl-ai#173).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_host_record_shows_the_running_turn() {
    let h = harness();
    let (started, release) = (h.calls.join("started"), h.calls.join("release"));
    h.script(
        "codex",
        &format!(
            "touch '{s}'; i=0; while [ ! -e '{r}' ]; do i=$((i+1)); [ \"$i\" -ge 400 ] && exit 1; sleep 0.05; done; cat '{f}'",
            s = started.display(),
            r = release.display(),
            f = fixture("codex-ok.jsonl")
        ),
    );
    let (tx, j) = h.start(&["w1"]);
    let turn = || {
        h.bus
            .last_host()
            .and_then(|r| r.seats.into_iter().find(|s| s.seat.as_str() == "w1"))
            .and_then(|s| s.turn)
    };
    eventually("advertised idle", || {
        h.bus.last_host().is_some_and(|r| r.seats.len() == 1)
    })
    .await;
    assert_eq!(turn(), None);
    let a = h.bus.push(
        "w1",
        note(
            Kind::Assign,
            "w1",
            31,
            "[claude] Assign: demo#31 Thirty-one",
        ),
    );
    eventually("turn running", || started.exists()).await;
    eventually("the turn advertised", || turn().is_some()).await;
    let t = turn().unwrap();
    assert_eq!(
        t.task,
        Some(TaskKey {
            repo: "demo".into(),
            issue: 31
        })
    );
    assert!(!t.review);
    assert_eq!(t.handoff_seq, Some(a));
    assert_eq!(t.through, Some(a));
    assert!(hgl_ai_proto::parse_stamp(&t.started_at).is_some(), "{t:?}");
    std::fs::write(&release, "").unwrap();
    eventually("assign acked", || h.bus.events(a) == [Ev::Ack]).await;
    eventually("idle again", || turn().is_none()).await;
    stop(tx, j).await;
}

/// A turn that cannot run is never shown as running (r5 on #230): a note whose repository
/// is a path, which the tree rejects, and an inbox note while the inbox's turn lock is held
/// elsewhere leave the seat idle in every host record, and the runtime is never called.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_turn_that_cannot_run_is_never_shown_running() {
    let h = harness();
    h.script("codex", &format!("cat '{}'", fixture("codex-ok.jsonl")));
    let inbox = h.work().join("w1/_inbox");
    std::fs::create_dir_all(&inbox).unwrap();
    let held = hgl_ai_bridge::lock::FileLock::try_turn(&h.work(), &inbox)
        .unwrap()
        .expect("the inbox's turn lock, held here");
    let (tx, j) = h.start(&["w1"]);
    eventually("advertised", || {
        h.bus.last_host().is_some_and(|r| r.seats.len() == 1)
    })
    .await;
    let mut bad = note(
        Kind::Note,
        "w1",
        5,
        "[claude] Note: a repository that is a path",
    );
    bad.repo = Some("../outside".into());
    h.bus.push("w1", bad);
    h.bus.push(
        "w1",
        Note::new(seat("claude"), seat("w1"), Kind::Note, "to the inbox"),
    );
    // Long enough for several beats, each of which would show a mark made too early.
    let n = h.bus.host_records().len();
    eventually("more heartbeats", || h.bus.host_records().len() >= n + 8).await;
    let shown: Vec<_> = h
        .bus
        .host_records()
        .into_iter()
        .flat_map(|r| r.seats)
        .filter_map(|s| s.turn)
        .collect();
    assert!(shown.is_empty(), "shown as running: {shown:?}");
    assert!(h.calls("codex").is_empty(), "the runtime never ran");
    drop(held);
    stop(tx, j).await;
}

/// A worktree build receipt resumes its existing task session with a rendered summary.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_builder_receipt_resumes_the_existing_task_session() {
    let h = harness();
    h.script("codex", &format!("cat '{}'", fixture("codex-ok.jsonl")));
    let (tx, j) = h.start(&["w1"]);
    let assigned = h.bus.push(
        "w1",
        note(Kind::Assign, "w1", 7, "[claude] Assign: demo#7 Seven"),
    );
    eventually("assign acked", || h.bus.events(assigned) == [Ev::Ack]).await;
    let summary = serde_json::json!({
        "v": 3, "id": "20261207-120000-abcdef", "repo": "demo",
        "head": "a".repeat(40), "host": "build-1", "platform": "linux",
        "executor": "local", "status": "pass", "worktree": true,
        "started_at": "", "log_dir": "",
        "steps": [{"name": "test", "status": "pass", "wall_ms": 1}],
    });
    let mut receipt = note(Kind::Receipt, "w1", 7, &summary.to_string());
    receipt.sender = seat("builder-build-1");
    receipt.head = Some("a".repeat(40));
    let received = h.bus.push("w1", receipt);
    eventually("receipt acked", || h.bus.events(received) == [Ev::Ack]).await;
    let calls = h.calls("codex");
    assert_eq!(calls.len(), 2);
    assert_eq!(&calls[1].args[..2], ["exec", "resume"]);
    assert!(calls[1].args.contains(&THREAD.to_string()));
    assert_eq!(
        calls[1].cwd,
        h.work().join("w1/demo-7/src").display().to_string()
    );
    assert!(calls[1].stdin.contains("build 20261207-120000-abcdef"));
    assert!(
        calls[1]
            .stdin
            .contains("steps: 1 passed, 0 failed, 0 skipped")
    );
    assert!(!calls[1].stdin.contains("\"steps\""));
    stop(tx, j).await;
}

/// Only an opted-in turn may create or write the snapshot directory.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn worktree_snapshot_root_is_writable_in_the_codex_profile() {
    check_snapshot_root(true).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_separate_builder_user_needs_no_snapshot_grant_for_a_local_turn() {
    check_snapshot_root(false).await;
}

async fn check_snapshot_root(worktree: bool) {
    let mut h = harness();
    h.cfg.builder.worktree = worktree;
    h.cfg.builder.user = Some("fixture-builder".into());
    let root = h.root.join("work/snapshots");
    let write = if worktree && cfg!(target_os = "macos") {
        format!("printf granted > '{}/probe'\n", root.display())
    } else {
        String::new()
    };
    h.script(
        "codex",
        &format!("{write}cat '{}'", fixture("codex-ok.jsonl")),
    );
    let (tx, j) = h.start(&["w1"]);
    let assigned = h.bus.push(
        "w1",
        note(Kind::Assign, "w1", 7, "[claude] Assign: demo#7 Seven"),
    );
    eventually("assign acked", || h.bus.events(assigned) == [Ev::Ack]).await;
    let calls = h.calls("codex");
    assert_eq!(calls.len(), 1);
    if !worktree {
        assert!(!root.exists());
        assert!(!calls[0].args.iter().any(|arg| arg.contains("/snapshots")));
        stop(tx, j).await;
        return;
    }
    let root = root.canonicalize().unwrap();
    let expected = format!("\"{}\"=\"write\"", root.display());
    if cfg!(target_os = "macos") {
        assert_eq!(
            std::fs::read_to_string(root.join("probe")).unwrap(),
            "granted",
            "the Seatbelt seat really wrote the snapshot root"
        );
    } else {
        assert!(
            calls[0].args.iter().any(|arg| arg.contains(&expected)),
            "missing {expected}: {:?}",
            calls[0].args
        );
    }
    stop(tx, j).await;
}

/// hgl-ai#475: each turn carries a loopback send endpoint and a random per-turn token, so
/// in-turn `hgl-ai note send` submits to the bridge instead of publishing itself.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_turn_gets_a_private_note_send_endpoint() {
    let h = harness();
    h.script(
        "codex",
        &format!(
            "printf '%s\\n%s\\n' \"$HGL_AI_NOTE_ENDPOINT\" \"$HGL_AI_NOTE_TOKEN\" \
             > \"$HGL_AI_TASK_DIR/send-endpoint\"\ncat '{}'",
            fixture("codex-ok.jsonl")
        ),
    );
    let (tx, j) = h.start(&["w1"]);
    let id = h.bus.push(
        "w1",
        note(Kind::Question, "w1", 6, "[claude] Question: why?"),
    );
    eventually("turn acked", || h.bus.events(id) == [Ev::Ack]).await;
    let text = std::fs::read_to_string(h.work().join("w1/_inbox/send-endpoint")).unwrap();
    let mut lines = text.lines();
    let endpoint = lines.next().expect("endpoint");
    let token = lines.next().expect("token");
    let addr: std::net::SocketAddr = endpoint.parse().expect("an address");
    assert!(addr.ip().is_loopback(), "{endpoint}");
    assert_eq!(token.len(), 64, "{token}");
    assert!(token.chars().all(|c| c.is_ascii_hexdigit()), "{token}");
    stop(tx, j).await;
}

/// hgl-ai#1864: a Claude turn that ends well but leaves its task with nobody is a
/// `failed` event. An assigned task needs a note, an owner question or a pending build;
/// any turn needs one when the runtime stopped background tasks it left.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_claude_turn_that_leaves_no_handoff_is_a_failed_event() {
    let ok = format!("cat '{}'", fixture("claude-ok.jsonl"));
    let stopped = format!(
        "echo 'Background tasks still running 10m after the last turn; stopping them.' >&2; {ok}"
    );
    // A note sent as `hgl-ai note send` does, through the turn's endpoint.
    let send = |to: &str, kind: &str, body: &str, then: &str| {
        format!(
            r#"bash -c 'exec 3<>"/dev/tcp/${{HGL_AI_NOTE_ENDPOINT%:*}}/${{HGL_AI_NOTE_ENDPOINT#*:}}" || exit 1
printf "{{\"token\":\"%s\",\"draft\":{{\"to\":\"{to}\",\"kind\":\"{kind}\",\"body\":\"{body}\"}}}}\n" "$HGL_AI_NOTE_TOKEN" >&3
read -r reply <&3; case $reply in *\"ok\"*) ;; *) echo "$reply" >&2; exit 1;; esac' && {then}"#
        )
    };
    let ready = send("claude", "note", "Ready: demo#24 head abc", &stopped);
    let blocked = send("claude", "blocked", "No SDK", &ok);
    let aside = send("r1", "note", "Ready: for your information", &ok);
    let progress = send("claude", "note", "Still looking", &ok);
    // More audited actions before the Ready than the turn record keeps.
    let long = format!(
        r#"i=0; while [ $i -lt 200 ]; do echo '{{"kind":"status","at":"20260101T000000Z"}}' >> "$HGL_AI_TASK_DIR/turn-audit.jsonl"; i=$((i+1)); done; {}"#,
        send("claude", "note", "Ready: demo#28", &ok)
    );
    let pending = format!(r#"echo build > "$HGL_AI_TASK_DIR/turn-pending"; {ok}"#);
    let silent = "no handoff: the turn ended with no handoff note, owner question or pending build";
    let cut = "no handoff: the runtime stopped background tasks the turn left running";
    for (issue, kind, body, why) in [
        (20, Kind::Assign, &ok, Some(silent)),
        (21, Kind::Sendback, &ok, Some(silent)),
        (22, Kind::Question, &ok, None),
        (23, Kind::Question, &stopped, Some(cut)),
        (24, Kind::Assign, &ready, None),
        (25, Kind::Assign, &pending, None),
        (26, Kind::Assign, &blocked, None),
        (27, Kind::Assign, &aside, Some(silent)),
        (28, Kind::Assign, &long, None),
        (29, Kind::Sendback, &progress, Some(silent)),
    ] {
        let mut h = harness();
        h.cfg.seats[0].binding = h.cfg.seats[1].binding.clone();
        h.cfg.seats[0].fallback.clear();
        h.script("claude", body);
        let (tx, j) = h.start(&["w1"]);
        let a = h.bus.push("w1", note(kind, "w1", issue, "Work"));
        eventually("the note is settled", || h.bus.events(a) == [Ev::Ack]).await;
        let endings: Vec<_> = h
            .bus
            .failed_events()
            .into_iter()
            .map(|e| e.ending)
            .collect();
        let want = why.map(|why| {
            Some(hgl_ai_proto::EventEnding::Crashed {
                exit: None,
                why: Some(why.into()),
            })
        });
        assert_eq!(endings, want.into_iter().collect::<Vec<_>>(), "{issue}");
        assert_eq!(h.calls("claude").len(), 1, "{issue}");
        stop(tx, j).await;
    }
}

/// hgl-ai#1945: an implementor turn that pushes its branch with a standing PR Ready comment
/// without a hub-confirmed matching Ready note fails via `Ending::NoHandoff` naming the PR,
/// full SHA, recipient, and what the turn confirmed (zero synthetic sends); matching routed
/// typed Ready and forge Ready notes pass; mismatched sends, hold, ls-remote, and lookup
/// errors surface cleanly (even outside `owes`); non-qualifying/withdrawn Ready preserves
/// ordinary behavior.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_turn_that_posts_ready_on_pr_without_note_fails_naming_send() {
    #[derive(Clone, Debug)]
    struct ReadyQuery {
        head: String,
    }
    struct ReadyOnPr {
        reply: std::sync::Mutex<Result<Option<u64>, String>>,
        asked: Arc<std::sync::Mutex<Vec<ReadyQuery>>>,
    }
    impl ReadyOnPr {
        fn standing(pr: u64, asked: Arc<std::sync::Mutex<Vec<ReadyQuery>>>) -> Self {
            Self {
                reply: std::sync::Mutex::new(Ok(Some(pr))),
                asked,
            }
        }
        fn none(asked: Arc<std::sync::Mutex<Vec<ReadyQuery>>>) -> Self {
            Self {
                reply: std::sync::Mutex::new(Ok(None)),
                asked,
            }
        }
        fn err(msg: &str, asked: Arc<std::sync::Mutex<Vec<ReadyQuery>>>) -> Self {
            Self {
                reply: std::sync::Mutex::new(Err(msg.to_string())),
                asked,
            }
        }
    }
    impl crate::ReadyLookup for ReadyOnPr {
        fn posted_ready(
            &self,
            _: &str,
            _: &str,
            head: &str,
            _: &str,
        ) -> Result<Option<crate::PostedReady>, String> {
            self.asked.lock().unwrap().push(ReadyQuery {
                head: head.to_string(),
            });
            match self.reply.lock().unwrap().clone()? {
                Some(pr) => Ok(Some(crate::PostedReady {
                    pr,
                    head: head.to_string(),
                })),
                None => Ok(None),
            }
        }
    }

    const GIT_COMMIT: &str = "git -c user.name=test -c user.email=test@example.invalid commit -q";
    let push_and = |fixture_name: &str| {
        format!(
            "echo done > work.txt && git add work.txt && {GIT_COMMIT} -m work && \
             git push -q origin HEAD && cat '{}'",
            fixture(fixture_name)
        )
    };
    let send_via_endpoint = |to: &str, kind: &str, body: &str| {
        format!(
            r#"bash -c 'test "$HGL_AI_NOTE_ROUTES_READY" = 1 || exit 1
exec 3<>"/dev/tcp/${{HGL_AI_NOTE_ENDPOINT%:*}}/${{HGL_AI_NOTE_ENDPOINT#*:}}" || exit 1
printf "{{\"token\":\"%s\",\"draft\":{{\"to\":\"{to}\",\"kind\":\"{kind}\",\"body\":\"{body}\"}}}}\n" "$HGL_AI_NOTE_TOKEN" >&3
read -r reply <&3; case $reply in *\"ok\"*) ;; *) echo "$reply" >&2; exit 1;; esac'"#
        )
    };
    let try_send_via_endpoint = |to: &str, kind: &str, body: &str| {
        format!(
            r#"bash -c 'exec 3<>"/dev/tcp/${{HGL_AI_NOTE_ENDPOINT%:*}}/${{HGL_AI_NOTE_ENDPOINT#*:}}" || exit 1
printf "{{\"token\":\"%s\",\"draft\":{{\"to\":\"{to}\",\"kind\":\"{kind}\",\"body\":\"{body}\"}}}}\n" "$HGL_AI_NOTE_TOKEN" >&3
read -r _reply <&3 || true'"#
        )
    };
    let failed_why = |bus: &FakeBus| -> Vec<String> {
        bus.failed_events()
            .into_iter()
            .map(|ev| match ev.ending {
                Some(hgl_ai_proto::EventEnding::Crashed {
                    exit: None,
                    why: Some(why),
                }) => why,
                other => panic!("expected Ending::NoHandoff failed event, got: {other:?}"),
            })
            .collect()
    };

    // 1. Unmatched standing Ready on Claude (`owes`) fails via Ending::NoHandoff naming
    //    repo#PR, full SHA, and "missing or unconfirmed Ready note send to <recipient>",
    //    with zero synthetic Ready notes sent.
    {
        let mut h = harness();
        let asked = Arc::new(std::sync::Mutex::new(Vec::new()));
        h.ready = Arc::new(ReadyOnPr::standing(1943, asked.clone()));
        h.cfg.seats[0].binding = h.cfg.seats[1].binding.clone();
        h.cfg.seats[0].fallback.clear();
        h.script("claude", &push_and("claude-ok.jsonl"));
        let (tx, j) = h.start(&["w1"]);
        let a = h.bus.push("w1", note(Kind::Assign, "w1", 1941, "Work"));
        assert_eq!(h.bus.wait_settled(a).await, [Ev::Ack]);
        assert!(
            h.bus.sent().iter().all(|n| n.kind != Kind::Ready),
            "must send zero synthetic Ready notes: {:?}",
            h.bus.sent()
        );
        let pushed_head = asked
            .lock()
            .unwrap()
            .first()
            .unwrap_or_else(|| {
                panic!(
                    "expected posted_ready lookup; failed events: {:?}",
                    h.bus.failed_events()
                )
            })
            .head
            .clone();
        let whys = failed_why(&h.bus);
        assert_eq!(whys.len(), 1, "{whys:?}");
        let why = &whys[0];
        assert!(
            why.contains("demo#1943")
                && why.contains(&pushed_head)
                && why.contains("missing or unconfirmed Ready note send to claude")
                && why.contains("this turn confirmed no matching Ready"),
            "unexpected failure diagnostic: {why}"
        );
        stop(tx, j).await;
    }

    let enable_routing = |cfg: &mut hgl_ai_config::Config| {
        cfg.github.coord_seat = "coord".into();
        if !cfg.github.repos.iter().any(|r| r == "demo") {
            cfg.github.repos.push("demo".into());
        }
        cfg.github.review_pools.insert(
            "demo".into(),
            hgl_ai_config::ReviewPool {
                seats: vec![seat("r1")],
                ..Default::default()
            },
        );
    };

    // 2. Typed Ready routes to the coordinator. Forge text to the controller
    //    still confirms the handoff when the automatic route is invalid.
    for (to, kind) in [("claude", "ready"), ("claude", "note")] {
        let mut h = harness();
        enable_routing(&mut h.cfg);
        if kind == "note" {
            h.cfg.github.coord_seat = "bad seat".into();
        }
        let asked = Arc::new(std::sync::Mutex::new(Vec::new()));
        h.ready = Arc::new(ReadyOnPr::standing(1943, asked.clone()));
        let script = format!(
            "echo done > work.txt && git add work.txt && {GIT_COMMIT} -m work && \
             git push -q origin HEAD && {} && cat '{}'",
            send_via_endpoint(to, kind, "[codex] Ready: demo#1943"),
            fixture("codex-ok.jsonl")
        );
        h.script("codex", &script);
        let (tx, j) = h.start(&["w1"]);
        let a = h.bus.push("w1", note(Kind::Assign, "w1", 1942, "Work"));
        assert_eq!(h.bus.wait_settled(a).await, [Ev::Ack]);
        assert!(
            h.bus.failed_events().is_empty(),
            "matching {kind} to {to} must pass: {:?}",
            h.bus.failed_events()
        );
        let sent = h
            .bus
            .sent()
            .into_iter()
            .find(|n| n.body.contains("Ready: demo#1943"))
            .unwrap();
        assert_eq!(
            sent.recipient.as_str(),
            if kind == "ready" { "coord" } else { "claude" }
        );
        assert_eq!(asked.lock().unwrap().len(), 1);
        stop(tx, j).await;
    }

    // 2b. Mixed-forge config (passing production validation): repo's resolved forge owner
    //     overrides legacy `github.owner` for confirmed Ready notes (`actual-owner/demo#1943`
    //     passes; `<legacy-owner>/demo#1943` fails).
    {
        let configure_mixed = |cfg: &mut hgl_ai_config::Config, tok: &std::path::Path| -> String {
            std::fs::create_dir_all(tok.parent().unwrap()).unwrap();
            std::fs::write(tok, "tok-test\n").unwrap();
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt as _;
                std::fs::set_permissions(tok, std::fs::Permissions::from_mode(0o600)).unwrap();
            }
            let legacy_owner = cfg.github.owner.clone();
            if !cfg.github.repos.iter().any(|r| r == "demo") {
                cfg.github.repos.push("demo".into());
            }
            cfg.github
                .profile_tokens
                .insert("alt".into(), tok.display().to_string());
            let mut profiles = std::collections::BTreeMap::new();
            profiles.insert(
                "alt".into(),
                hgl_ai_config::ForgeProfile {
                    provider: hgl_ai_config::ForgeProvider::Forgejo,
                    owner: "actual-owner".into(),
                    web_base: "https://forge.example.test/forge".into(),
                    api_base: "https://forge.example.test/forge/api/v1".into(),
                    clone_url: cfg.github.clone_url.clone(),
                },
            );
            let mut repos = std::collections::BTreeMap::new();
            repos.insert(
                "demo".into(),
                hgl_ai_config::ForgeRepoOverride {
                    profile: Some("alt".into()),
                    owner: None,
                },
            );
            cfg.forge = Some(hgl_ai_config::Forge {
                default_profile: Some("alt".into()),
                profiles,
                repos,
                ..Default::default()
            });
            cfg.validate().expect("valid production mixed-forge config");
            let resolved = cfg
                .resolve_forge_repos()
                .expect("production forge repo resolution succeeds");
            assert!(
                cfg.profile_token_file(&resolved["demo"]).is_some(),
                "active Forgejo profile must name a token file"
            );
            legacy_owner
        };
        for expect_pass in [true, false] {
            let mut h = harness();
            // No local pool. Even a draft naming this configured address must
            // reach the controller and confirm there, never broadcast.
            h.cfg.github.coord_seat = "all".into();
            let tok = h.work().join("forgejo-alt.tok");
            let legacy_owner = configure_mixed(&mut h.cfg, &tok);
            let body = if expect_pass {
                "[codex] Ready: actual-owner/demo#1943".to_string()
            } else {
                format!("[codex] Ready: {legacy_owner}/demo#1943")
            };
            let asked = Arc::new(std::sync::Mutex::new(Vec::new()));
            h.ready = Arc::new(ReadyOnPr::standing(1943, asked.clone()));
            let script = format!(
                "echo done > work.txt && git add work.txt && {GIT_COMMIT} -m work && \
                 git push -q origin HEAD && {} && cat '{}'",
                send_via_endpoint("all", "ready", &body),
                fixture("codex-ok.jsonl")
            );
            h.script("codex", &script);
            let (tx, j) = h.start(&["w1"]);
            let a = h.bus.push("w1", note(Kind::Assign, "w1", 1951, "Work"));
            assert_eq!(h.bus.wait_settled(a).await, [Ev::Ack]);
            let sent = h
                .bus
                .sent()
                .into_iter()
                .find(|n| n.kind == Kind::Ready)
                .unwrap();
            assert_eq!(sent.recipient.as_str(), "claude");
            if expect_pass {
                assert!(
                    h.bus.failed_events().is_empty(),
                    "resolved repo owner must confirm Ready: {:?}",
                    h.bus.failed_events()
                );
            } else {
                let whys = failed_why(&h.bus);
                assert_eq!(
                    whys.len(),
                    1,
                    "legacy owner must not confirm Ready: {whys:?}"
                );
                assert!(
                    whys[0].contains("demo#1943")
                        && whys[0].contains("missing or unconfirmed Ready note send to claude"),
                    "{}",
                    whys[0]
                );
            }
            stop(tx, j).await;
        }
    }

    // 3a. Detached build (`turn-pending`) + earlier Ready for head A cannot cover head B:
    //     fails naming demo#1943, full head B, recipient, and what the turn confirmed,
    //     with zero synthetic sends.
    {
        let mut h = harness();
        let asked = Arc::new(std::sync::Mutex::new(Vec::new()));
        h.ready = Arc::new(ReadyOnPr::standing(1943, asked.clone()));
        let script = format!(
            "echo a > work.txt && git add work.txt && {GIT_COMMIT} -m a && \
             git push -q origin HEAD && {} && \
             echo build > \"$HGL_AI_TASK_DIR/turn-pending\" && \
             echo b > work.txt && git add work.txt && {GIT_COMMIT} -m b && \
             git push -q origin HEAD && cat '{}'",
            send_via_endpoint("claude", "ready", "[codex] Ready: demo#1943"),
            fixture("codex-ok.jsonl")
        );
        h.script("codex", &script);
        let (tx, j) = h.start(&["w1"]);
        let a = h.bus.push("w1", note(Kind::Assign, "w1", 1943, "Work"));
        assert_eq!(h.bus.wait_settled(a).await, [Ev::Ack]);
        let ready: Vec<_> = h
            .bus
            .sent()
            .into_iter()
            .filter(|n| n.kind == Kind::Ready)
            .collect();
        assert_eq!(ready.len(), 1, "zero synthetic Ready sends: {ready:?}");
        let head_a = ready[0].head.as_deref().unwrap();
        let head_b = asked.lock().unwrap()[0].head.clone();
        assert_ne!(head_a, head_b);
        let whys = failed_why(&h.bus);
        assert_eq!(whys.len(), 1, "{whys:?}");
        let why = &whys[0];
        assert!(
            why.contains("demo#1943")
                && why.contains(&head_b)
                && why.contains("missing or unconfirmed Ready note send to claude")
                && why.contains(&head_a[..12]),
            "unexpected head-A/head-B diagnostic: {why}"
        );
        stop(tx, j).await;
    }

    // 3b. Mismatched PR (`demo#9999`), foreign repo (`other#17`), and wrong recipient
    //     (`Kind::Ready` to an unrelated seat) all fail with
    //     zero synthetic sends.
    for (to, body) in [
        ("coord", "[codex] Ready: demo#9999"),
        ("coord", "[codex] Ready: other#17"),
        ("w2", "[codex] Ready: demo#1943"),
    ] {
        let mut h = harness();
        enable_routing(&mut h.cfg);
        let asked = Arc::new(std::sync::Mutex::new(Vec::new()));
        h.ready = Arc::new(ReadyOnPr::standing(1943, asked.clone()));
        let script = format!(
            "echo done > work.txt && git add work.txt && {GIT_COMMIT} -m work && \
             git push -q origin HEAD && {} && cat '{}'",
            send_via_endpoint(to, "ready", body),
            fixture("codex-ok.jsonl")
        );
        h.script("codex", &script);
        let (tx, j) = h.start(&["w1"]);
        let a = h.bus.push("w1", note(Kind::Assign, "w1", 1944, "Work"));
        assert_eq!(h.bus.wait_settled(a).await, [Ev::Ack]);
        assert_eq!(
            h.bus
                .sent()
                .iter()
                .filter(|n| n.kind == Kind::Ready)
                .count(),
            1,
            "zero synthetic sends for {to}/{body}"
        );
        let pushed_head = asked
            .lock()
            .unwrap()
            .first()
            .unwrap_or_else(|| {
                panic!(
                    "expected posted_ready lookup; failed events: {:?}",
                    h.bus.failed_events()
                )
            })
            .head
            .clone();
        let whys = failed_why(&h.bus);
        assert_eq!(whys.len(), 1, "{to}/{body}: {whys:?}");
        assert!(
            whys[0].contains("demo#1943")
                && whys[0].contains(&pushed_head)
                && whys[0].contains("missing or unconfirmed Ready note send to coord"),
            "{to}/{body}: {}",
            whys[0]
        );
        stop(tx, j).await;
    }

    // 3c. Failed / unacknowledged hub send leaves Ready unconfirmed -> fails naming
    //     "missing or unconfirmed Ready note send to claude" with zero synthetic sends.
    {
        let mut h = harness();
        let asked = Arc::new(std::sync::Mutex::new(Vec::new()));
        h.ready = Arc::new(ReadyOnPr::standing(1943, asked.clone()));
        h.bus.fail_sends(Kind::Ready, 1);
        let script = format!(
            "echo done > work.txt && git add work.txt && {GIT_COMMIT} -m work && \
             git push -q origin HEAD && {} && cat '{}'",
            try_send_via_endpoint("claude", "ready", "[codex] Ready: demo#1943"),
            fixture("codex-ok.jsonl")
        );
        h.script("codex", &script);
        let (tx, j) = h.start(&["w1"]);
        let a = h.bus.push("w1", note(Kind::Assign, "w1", 1945, "Work"));
        assert_eq!(h.bus.wait_settled(a).await, [Ev::Ack]);
        assert!(
            h.bus.sent().iter().all(|n| n.kind != Kind::Ready),
            "unconfirmed send must produce zero synthetic Ready notes"
        );
        let pushed_head = asked
            .lock()
            .unwrap()
            .first()
            .unwrap_or_else(|| {
                panic!(
                    "expected posted_ready lookup; failed events: {:?}",
                    h.bus.failed_events()
                )
            })
            .head
            .clone();
        let whys = failed_why(&h.bus);
        assert_eq!(whys.len(), 1, "{whys:?}");
        assert!(
            whys[0].contains("demo#1943")
                && whys[0].contains(&pushed_head)
                && whys[0].contains("missing or unconfirmed Ready note send to claude"),
            "{}",
            whys[0]
        );
        stop(tx, j).await;
    }

    // 4. Withdrawn / foreign / non-qualifying Ready (`posted_ready` returns `Ok(None)`)
    //    preserves ordinary Clean behavior with zero failed events and zero synthetic sends.
    {
        let mut h = harness();
        let asked = Arc::new(std::sync::Mutex::new(Vec::new()));
        h.ready = Arc::new(ReadyOnPr::none(asked.clone()));
        h.script("codex", &push_and("codex-ok.jsonl"));
        let (tx, j) = h.start(&["w1"]);
        let a = h.bus.push("w1", note(Kind::Assign, "w1", 1946, "Work"));
        assert_eq!(h.bus.wait_settled(a).await, [Ev::Ack]);
        assert!(h.bus.failed_events().is_empty());
        assert!(h.bus.sent().iter().all(|n| n.kind != Kind::Ready));
        assert_eq!(asked.lock().unwrap().len(), 1);
        stop(tx, j).await;
    }

    // 5. Hold raised while the agent is running (dispatch snapshot had no hold) is rechecked
    //    at turn end, skips forge calls, and surfaces "Ready send unverified" with cause and
    //    known identifiers, even on a follow-up outside `owes`.
    {
        let mut h = harness();
        let asked = Arc::new(std::sync::Mutex::new(Vec::new()));
        h.ready = Arc::new(ReadyOnPr::none(asked.clone()));
        h.script("codex", &push_and("codex-ok.jsonl"));
        let (tx, j) = h.start(&["w1"]);
        // Seed the pushed branch cleanly before the follow-up turn.
        let a = h.bus.push("w1", note(Kind::Assign, "w1", 1947, "Work"));
        assert_eq!(h.bus.wait_settled(a).await, [Ev::Ack]);
        assert!(h.bus.failed_events().is_empty());
        let pushed_head = asked
            .lock()
            .unwrap()
            .first()
            .unwrap_or_else(|| {
                panic!(
                    "expected posted_ready lookup; failed events: {:?}",
                    h.bus.failed_events()
                )
            })
            .head
            .clone();
        asked.lock().unwrap().clear();

        // Dispatch a follow-up Question (outside `owes`) with NO hold; raise hold mid-turn
        // on the event-driven TCP handshake before letting the agent finish.
        let gate = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = gate.local_addr().unwrap().port();
        h.script(
            "codex",
            &format!(
                "bash -c 'exec 3<>/dev/tcp/127.0.0.1/{port}; read -r _ <&3 || true' && cat '{}'",
                fixture("codex-ok.jsonl")
            ),
        );
        let q = h
            .bus
            .push("w1", note(Kind::Question, "w1", 1947, "Check demo#1943"));
        let (sock, _) = gate.accept().await.unwrap();
        h.bus.set_state("hold", "rate-limit");
        drop(sock);
        assert_eq!(h.bus.wait_settled(q).await, [Ev::Ack]);
        assert!(
            asked.lock().unwrap().is_empty(),
            "forge must not be called under hold: {:?}",
            asked.lock().unwrap()
        );
        let whys = failed_why(&h.bus);
        assert_eq!(whys.len(), 1, "{whys:?}");
        assert!(
            whys[0].contains("Ready send unverified")
                && whys[0].contains("forge hold active (rate-limit)")
                && whys[0].contains("demo#1947")
                && whys[0].contains(&pushed_head)
                && whys[0].contains("claude")
                && whys[0].contains("demo#1943"),
            "unexpected hold diagnostic: {}",
            whys[0]
        );
        assert!(h.bus.sent().iter().all(|n| n.kind != Kind::Ready));
        stop(tx, j).await;
    }

    // 6. Operational `ls-remote` error on Codex and forge lookup / ambiguity errors on a
    //    follow-up Question (outside `owes`) surface "Ready send unverified" with cause and
    //    known identifiers, and zero synthetic sends.
    {
        let mut h = harness();
        let asked = Arc::new(std::sync::Mutex::new(Vec::new()));
        h.ready = Arc::new(ReadyOnPr::standing(1943, asked.clone()));
        let break_remote = format!(
            "echo done > work.txt && git add work.txt && {GIT_COMMIT} -m work && \
             git push -q origin HEAD && git remote set-url origin /nonexistent-remote-1945 && \
             cat '{}'",
            fixture("codex-ok.jsonl")
        );
        h.script("codex", &break_remote);
        let (tx, j) = h.start(&["w1"]);
        let a = h.bus.push("w1", note(Kind::Assign, "w1", 1948, "Work"));
        assert_eq!(h.bus.wait_settled(a).await, [Ev::Ack]);
        assert!(asked.lock().unwrap().is_empty());
        let whys = failed_why(&h.bus);
        assert_eq!(whys.len(), 1, "{whys:?}");
        assert!(
            whys[0].contains("Ready send unverified")
                && whys[0].contains("demo#1948")
                && whys[0].contains("cannot read the pushed head"),
            "unexpected ls-remote diagnostic: {}",
            whys[0]
        );
        assert!(h.bus.sent().iter().all(|n| n.kind != Kind::Ready));
        stop(tx, j).await;
    }
    for err_msg in [
        "forge 503",
        "multiple open PRs on this branch at this head (demo#1943, demo#1944)",
    ] {
        let mut h = harness();
        let asked = Arc::new(std::sync::Mutex::new(Vec::new()));
        h.ready = Arc::new(ReadyOnPr::err(err_msg, asked.clone()));
        h.script("codex", &push_and("codex-ok.jsonl"));
        let (tx, j) = h.start(&["w1"]);
        let a = h.bus.push("w1", note(Kind::Assign, "w1", 1949, "Work"));
        assert_eq!(h.bus.wait_settled(a).await, [Ev::Ack]);
        h.script("codex", &format!("cat '{}'", fixture("codex-ok.jsonl")));
        let q = h
            .bus
            .push("w1", note(Kind::Question, "w1", 1949, "Still ok?"));
        assert_eq!(h.bus.wait_settled(q).await, [Ev::Ack]);
        let pushed_head = asked
            .lock()
            .unwrap()
            .first()
            .unwrap_or_else(|| {
                panic!(
                    "expected posted_ready lookup; failed events: {:?}",
                    h.bus.failed_events()
                )
            })
            .head
            .clone();
        let whys = failed_why(&h.bus);
        assert_eq!(whys.len(), 2, "{err_msg}: {whys:?}");
        assert!(
            whys[1].contains("Ready send unverified")
                && whys[1].contains(err_msg)
                && whys[1].contains("demo#1949")
                && whys[1].contains(&pushed_head),
            "{err_msg}: {}",
            whys[1]
        );
        assert!(h.bus.sent().iter().all(|n| n.kind != Kind::Ready));
        stop(tx, j).await;
    }

    // 6b. Even when the turn sends a confirmed Ready for PR A (`demo#1943`), branch
    //     ambiguity across two open PRs at the same `(branch, head)` still surfaces
    //     "Ready send unverified" naming both PRs.
    {
        let mut h = harness();
        let asked = Arc::new(std::sync::Mutex::new(Vec::new()));
        let ambig = "multiple open PRs on this branch at this head (demo#1943, demo#1944)";
        h.ready = Arc::new(ReadyOnPr::err(ambig, asked.clone()));
        let script = format!(
            "echo done > work.txt && git add work.txt && {GIT_COMMIT} -m work && \
             git push -q origin HEAD && {} && cat '{}'",
            send_via_endpoint("claude", "ready", "[codex] Ready: demo#1943"),
            fixture("codex-ok.jsonl")
        );
        h.script("codex", &script);
        let (tx, j) = h.start(&["w1"]);
        let a = h.bus.push("w1", note(Kind::Assign, "w1", 1952, "Work"));
        assert_eq!(h.bus.wait_settled(a).await, [Ev::Ack]);
        let pushed_head = asked
            .lock()
            .unwrap()
            .first()
            .unwrap_or_else(|| {
                panic!(
                    "expected posted_ready lookup; failed events: {:?}",
                    h.bus.failed_events()
                )
            })
            .head
            .clone();
        let whys = failed_why(&h.bus);
        assert_eq!(whys.len(), 1, "{whys:?}");
        assert!(
            whys[0].contains("Ready send unverified")
                && whys[0].contains(ambig)
                && whys[0].contains(&pushed_head),
            "ambiguity must surface even with a confirmed Ready for PR A: {}",
            whys[0]
        );
        stop(tx, j).await;
    }
}
