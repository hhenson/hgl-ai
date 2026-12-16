use super::*;

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn quota_refusal_naks_fails_over_and_tells_the_controller() {
    let mut h = harness();
    h.cfg.seats[0].fallback[0].effort = Some("low".into());
    let home = h.opts.usage_sources.codex_home.as_ref().unwrap();
    std::fs::write(
        home.join("auth.json"),
        r#"{"tokens":{"account_id":"codex-account","access_token":"fixture"}}"#,
    )
    .unwrap();
    h.script(
        "codex",
        &format!("cat '{}'; exit 1", fixture("codex-quota.synthetic.jsonl")),
    );
    h.script("agy", &format!("cat '{}'", fixture("agy-ok.jsonl")));
    // The refused family remains eligible to review the fallback's work.
    h.bus.put_host(hgl_ai_proto::HostRecord {
        policy: Default::default(),
        power: Default::default(),
        host: "build-2".into(),
        seats: vec![hgl_ai_proto::SeatRecord {
            profile: None,
            seat: seat("r9"),
            role: Role::Reviewer,
            runtime: Runtime::Codex,
            family: Family::Gpt,
            model: "gpt-6.2-astra".into(),
            effort: None,
            turn: None,
            held: None,
            activity: None,
        }],
        memcap_gb: 64,
        work_root_free_gb: 500,
        min_free_gb: None,
        free_measured: false,
        updated_at: hgl_ai_proto::utc_now_stamp(),
        bridge: None,
        accounts_capable: false,
        seat_builds: None,
    });
    let (tx, j) = h.start(&["w1"]);
    let a = h.bus.push(
        "w1",
        note(Kind::Assign, "w1", 3, "[claude] Assign: demo#3 Three"),
    );
    // Held, not naked: the refusal spends no delivery (PROTO-8).
    eventually("acked once moved", || h.bus.events(a) == [Ev::Ack]).await;
    eventually("refusal published without a usage observation", || {
        h.bus.quota_refusals().len() == 1
    })
    .await;
    let refusals = h.bus.quota_refusals();
    let refusal = &refusals[0];
    assert_eq!(refusal.runtime, Runtime::Codex);
    assert_eq!(
        refusal.account,
        hgl_ai_proto::account_fingerprint("codex-account")
    );
    assert_eq!(refusal.seat, seat("w1"));
    assert_eq!(refusal.family, Family::Gpt);
    assert_eq!(refusal.model, "gpt-test-frontier");
    assert!(h.bus.usage().is_empty());
    let tf = hgl_ai_tree::read_task(&h.work().join("w1/demo-3")).unwrap();
    assert_eq!(tf.families, [Family::Claude]);
    assert_eq!(
        h.bus.trees()["build-1.w1.demo-3"].families,
        [Family::Claude]
    );
    let moved = h.bus.sent_containing(
        "moved from codex gpt/gpt-test-frontier to agy claude/claude-test-frontier",
    );
    assert_eq!(moved.len(), 1);
    assert_eq!(
        (moved[0].kind, moved[0].recipient.as_str()),
        (Kind::Note, "claude")
    );
    let agy = h.calls("agy");
    assert_eq!(agy.len(), 1);
    let i = agy[0].args.iter().position(|a| a == "--model").unwrap();
    assert_eq!(agy[0].args[i + 1], "claude-test-frontier-low");
    assert!(
        !agy[0].args.contains(&"--conversation".to_string()),
        "no agy session yet"
    );
    eventually("host record shows the new binding", || {
        h.bus.last_host().is_some_and(|r| {
            r.seats.iter().any(|s| {
                s.seat.as_str() == "w1"
                    && s.runtime == Runtime::Agy
                    && s.family == Family::Claude
                    && s.effort.as_deref() == Some("low")
            })
        })
    })
    .await;
    stop(tx, j).await;
}

/// hgl-ai#1084: agy refusing a Claude model for its third-party quota (exit 3) is a spent
/// allowance, not a failure. The seat moves to its fallback at once and the note runs
/// there; the refusal reaches usage and the controller; nothing is dead-lettered.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_agy_third_party_quota_refusal_moves_the_seat_to_its_fallback() {
    let mut h = harness();
    h.cfg.seats[0].binding.runtime = Runtime::Agy;
    h.cfg.seats[0].binding.family = Some(Family::Claude);
    h.cfg.seats[0].binding.effort = None;
    h.cfg.seats[0].fallback[0].family = Some(Family::Gemini);
    // A refusal counted as a failure would publish a `failed` event (hgl-ai#1023).
    let agy_home = h.opts.usage_sources.agy_home.as_ref().unwrap();
    std::fs::create_dir_all(agy_home.join("log")).unwrap();
    std::fs::write(
        agy_home.join("log/cli-test.log"),
        "applyAuthResult: email=example@example.test\n",
    )
    .unwrap();
    h.script(
        "agy",
        &format!(
            "case \"$*\" in *claude-test-frontier*) cat '{quota}'; cat '{err}' >&2; exit 3;; esac\ncat '{ok}'",
            quota = fixture("agy-third-party-quota.jsonl"),
            err = fixture("agy-third-party-quota.stderr"),
            ok = fixture("agy-ok.jsonl"),
        ),
    );
    let (tx, j) = h.start(&["w1"]);
    let a = h.bus.push(
        "w1",
        note(Kind::Assign, "w1", 3, "[claude] Assign: demo#3 Three"),
    );
    eventually("ran on the fallback", || h.bus.events(a) == [Ev::Ack]).await;
    let models: Vec<String> = h
        .calls("agy")
        .iter()
        .map(|c| {
            let i = c.args.iter().position(|a| a == "--model").unwrap();
            c.args[i + 1].clone()
        })
        .collect();
    assert_eq!(models, ["claude-test-frontier", "gemini-test-frontier"]);
    eventually("refusal published", || h.bus.quota_refusals().len() == 1).await;
    let refusal = &h.bus.quota_refusals()[0];
    assert_eq!(
        (refusal.runtime, refusal.family, refusal.seat.as_str()),
        (Runtime::Agy, Family::Claude, "w1")
    );
    let moved = h.bus.sent_containing(
        "moved from agy claude/claude-test-frontier to agy gemini/gemini-test-frontier",
    );
    assert_eq!(moved.len(), 1);
    assert!(
        moved[0].body.contains("Third-party quota reached"),
        "{}",
        moved[0].body
    );
    assert_eq!(moved[0].recipient.as_str(), "claude");
    assert!(
        h.bus.failed_events().is_empty(),
        "a refusal is not a failure"
    );
    stop(tx, j).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn usage_runs_periodically_and_only_for_the_finished_turns_runtime() {
    let mut h = harness();
    h.opts.usage_every = Duration::from_millis(500);
    h.opts.usage_min_every = Duration::from_millis(100);
    let usage_sources = &h.opts.usage_sources;
    let agy_home = usage_sources.agy_home.as_ref().unwrap();
    std::fs::create_dir_all(agy_home.join("log")).unwrap();
    std::fs::write(
        agy_home.join("log/cli-test.log"),
        "applyAuthResult: email=example@example.test\n",
    )
    .unwrap();
    h.script(
        "agy-usage",
        &format!(
            "cat <<'JSON'\n{}JSON",
            include_str!("../../../usage/fixtures/agy-usage.json")
        ),
    );
    h.script("claude-usage", "exit 1");
    let (tx, j) = h.start(&["w1"]);
    eventually("two periodic agy probes", || h.bus.usage().len() >= 2).await;
    stop(tx, j).await;
    assert!(
        h.calls("claude-usage").is_empty(),
        "only the unserved r1 uses Claude"
    );

    // With the next tick far off, a Codex turn adds only a Codex observation.
    h.opts.usage_every = Duration::from_secs(900);
    let home = h.opts.usage_sources.codex_home.as_ref().unwrap();
    std::fs::create_dir_all(home.join("sessions")).unwrap();
    std::fs::write(
        home.join("auth.json"),
        r#"{"tokens":{"account_id":"codex-account","access_token":"fixture"}}"#,
    )
    .unwrap();
    h.script(
        "codex",
        &format!(
            "cat > '{}' <<'EOF'\n{{\"timestamp\":\"2026-11-27T10:00:00Z\",\"type\":\"event_msg\",\"payload\":{{\"type\":\"token_count\",\"rate_limits\":{{\"primary\":{{\"used_percent\":20,\"window_minutes\":300}}}}}}}}\nEOF\ncat '{}'",
            home.join("sessions/rollout-test.jsonl").display(),
            fixture("codex-ok.jsonl")
        ),
    );
    let before = h.bus.usage().len();
    let (tx, j) = h.start(&["w1"]);
    let a = h.bus.push(
        "w1",
        note(Kind::Assign, "w1", 3, "[claude] Assign: demo#3 Three"),
    );
    eventually("turn acknowledged", || h.bus.events(a) == [Ev::Ack]).await;
    eventually("post-turn Codex observation", || {
        h.bus.usage().len() > before
    })
    .await;
    stop(tx, j).await;
    let usage = h.bus.usage();
    assert_eq!(usage.len(), before + 1);
    assert_eq!(usage[before].runtime, Runtime::Codex);
    assert!(h.bus.quota_refusals().is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_slow_probe_cannot_hold_turns_or_refusals_and_a_claude_refusal_reuses_auth() {
    let mut h = harness();
    h.opts.usage_min_every = Duration::from_millis(100);
    h.slow_claude_usage();
    h.script(
        "claude",
        &format!(
            "if [ \"$n\" -le 2 ]; then cat '{}'; else cat '{}'; exit 1; fi",
            fixture("claude-ok.jsonl"),
            fixture("claude-quota.synthetic.jsonl"),
        ),
    );
    let (tx, j) = h.start(&["r1"]);
    let send = |body| h.bus.push("r1", note(Kind::Note, "r1", 1, body));
    let first = send("start a usage probe");
    eventually("first turn settled and its probe is blocked", || {
        h.bus.events(first) == [Ev::Ack] && h.claude_usage_calls(["-p", "/usage"]) == 1
    })
    .await;
    let second = send("another turn during the probe");
    eventually("second turn acknowledged with the probe blocked", || {
        h.bus.events(second) == [Ev::Ack]
    })
    .await;
    send("refuse the third turn during the probe");
    eventually("refusal published with the probe blocked", || {
        h.bus.quota_refusals().len() == 1
    })
    .await;
    let refusal = h.bus.quota_refusals().pop().unwrap();
    assert_eq!(refusal.runtime, Runtime::Claude);
    assert_eq!(
        refusal.account,
        hgl_ai_proto::account_fingerprint("test-org/usage@example.test")
    );
    assert!(h.bus.usage().is_empty());
    assert_eq!(h.claude_usage_calls(["-p", "/usage"]), 1);

    std::fs::write(h.root.join("release-probe"), "").unwrap();
    eventually(
        "the blocked probe and one coalesced probe published",
        || h.bus.usage().len() == 2,
    )
    .await;
    stop(tx, j).await;
    assert_eq!(h.claude_usage_calls(["-p", "/usage"]), 2);
    assert_eq!(h.claude_usage_calls(["auth", "status"]), 2);
    assert!(h.bus.usage().iter().all(|r| {
        r.account == refusal.account && r.plan.as_deref() == Some("max") && r.buckets.len() == 1
    }));
}

#[tokio::test(start_paused = true)]
async fn shutdown_cancels_a_slow_probe_and_drains_queued_refusals() {
    let mut h = harness();
    h.cfg.seats[0].binding = h.cfg.seats[1].binding.clone();
    h.cfg.seats[0].fallback.clear();
    h.slow_claude_usage();
    h.script(
        "claude",
        &format!(
            "if [ \"$n\" -eq 1 ]; then cat '{}'; else cat '{}'; exit 1; fi",
            fixture("claude-ok.jsonl"),
            fixture("claude-quota.synthetic.jsonl"),
        ),
    );
    let (tx, j) = h.start(&["r1", "w1"]);
    let first = h.bus.push("r1", note(Kind::Note, "r1", 1, "start a probe"));
    paused_until("first turn settled and its probe is blocked", || {
        h.bus.events(first) == [Ev::Ack] && h.claude_usage_calls(["-p", "/usage"]) == 1
    })
    .await;
    let hold_auth = h.root.join("hold-auth");
    std::fs::write(&hold_auth, "").unwrap();
    h.bus.push("r1", note(Kind::Note, "r1", 1, "first refusal"));
    paused_until(
        "the refusal worker is waiting on auth during the probe",
        || h.claude_usage_calls(["auth", "status"]) == 2,
    )
    .await;
    h.bus
        .push("w1", note(Kind::Note, "w1", 1, "second refusal"));
    paused_until("both seats handled their quota outcomes", || {
        h.bus.sent_containing("has no fallback left").len() == 2
    })
    .await;

    tx.send(RunState::Shutdown).unwrap();
    paused_until("the bridge shut down its seats", || {
        !h.bus.deleted_hosts().is_empty()
    })
    .await;
    // The drain is blocked on the real auth probe (its child loops on the hold file), so
    // the bridge cannot finish however far the virtual clock runs.
    settle(Duration::from_millis(2200)).await;
    assert!(
        !j.is_finished(),
        "the started and queued refusals still need draining"
    );
    assert!(h.bus.quota_refusals().is_empty());
    std::fs::remove_file(hold_auth).unwrap();
    join_paused("draining refusals finishes while the probe is blocked", j).await;
    let refused: Vec<Seat> = h.bus.quota_refusals().into_iter().map(|r| r.seat).collect();
    assert_eq!(refused, [seat("r1"), seat("w1")]);
    assert_eq!(h.claude_usage_calls(["-p", "/usage"]), 1);
    assert_eq!(h.claude_usage_calls(["auth", "status"]), 3);
    assert!(h.bus.usage().is_empty());
}

/// hgl-ai#1023: a crash is published as a `failed` event and settled; it neither moves
/// the seat nor keeps the note naked for a blind retry.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_crash_fails_without_failover() {
    let h = harness();
    h.script("codex", "echo boom >&2; exit 2");
    let (tx, j) = h.start(&["w1"]);
    let a = h.bus.push(
        "w1",
        note(Kind::Assign, "w1", 4, "[claude] Assign: demo#4 Four"),
    );
    eventually("the failed event and the settled note", || {
        h.bus.failed_events().len() == 1 && h.bus.events(a) == [Ev::Ack]
    })
    .await;
    assert!(h.bus.sent_containing("Failover").is_empty());
    assert!(h.calls("agy").is_empty());
    let tf = hgl_ai_tree::read_task(&h.work().join("w1/demo-4")).unwrap();
    assert_eq!(tf.families, [Family::Gpt]);
    assert_eq!(h.bus.trees()["build-1.w1.demo-4"].families, [Family::Gpt]);
    stop(tx, j).await;
}

/// Carbon's check 3 (hgl-ai PR 1): a seat refused for quota with no binding left keeps its
/// notes held, alive and undelivered, and tries again; nothing is dropped.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_quota_refusal_with_no_fallback_holds_the_notes() {
    let mut h = harness();
    h.opts.quota_retry = Duration::from_millis(400);
    let flag = h.calls.join("ok");
    h.script(
        "claude",
        &format!(
            "if [ -e '{ok}' ]; then cat '{good}'; else cat '{quota}'; exit 1; fi",
            ok = flag.display(),
            good = fixture("claude-ok.jsonl"),
            quota = fixture("claude-quota.synthetic.jsonl")
        ),
    );
    let (tx, j) = h.start(&["r1"]);
    let mut rv = note(Kind::Review, "r1", 6, "[claude] Review: demo#6");
    rv.head = Some(
        h.git
            .run(&h.seed, ["rev-parse", "HEAD"])
            .unwrap()
            .trim()
            .to_string(),
    );
    let r = h.bus.push("r1", rv);
    eventually("refused twice", || h.calls("claude").len() >= 2).await;
    assert!(h.bus.events(r).is_empty(), "{:?}", h.bus.events(r));
    assert!(h.bus.progressed(r), "kept alive");
    let told = h.bus.sent_containing("has no fallback left");
    assert_eq!(told.len(), 1, "told once");
    std::fs::write(&flag, "").unwrap();
    eventually("acked once allowed", || h.bus.events(r) == [Ev::Ack]).await;
    stop(tx, j).await;
}

/// After a failover the seat returns to its primary binding once the cool-down is over.
#[tokio::test(start_paused = true)]
async fn a_failed_over_seat_returns_to_its_primary_after_the_cool_down() {
    let mut h = harness();
    h.cfg.turns.seats.push(seat("w1"));
    h.opts.failover_cooldown = Duration::from_millis(300);
    let flag = h.calls.join("ok");
    h.script(
        "codex",
        &format!(
            "if [ -e '{ok}' ]; then cat '{good}'; else cat '{quota}'; exit 1; fi",
            ok = flag.display(),
            good = fixture("codex-ok.jsonl"),
            quota = fixture("codex-quota.synthetic.jsonl")
        ),
    );
    h.script("agy", &format!("cat '{}'", fixture("agy-ok.jsonl")));
    let (tx, j) = h.start(&["w1"]);
    let a = h.bus.push(
        "w1",
        note(Kind::Assign, "w1", 7, "[claude] Assign: demo#7 Seven"),
    );
    paused_until("run on the fallback", || h.bus.events(a) == [Ev::Ack]).await;
    // A failed turn can also settle the assignment (#2298).
    let turns = h.bus.turns();
    let outcomes: Vec<_> = turns
        .iter()
        .filter(|r| r.outcome != "prep-failed")
        .map(|r| (r.runtime, r.outcome.as_str()))
        .collect();
    assert_eq!(
        outcomes,
        [(Runtime::Codex, "quota"), (Runtime::Agy, "clean")],
        "failed={:?}, codex={}, agy={}",
        h.bus.failed_events(),
        h.calls("codex").len(),
        h.calls("agy").len()
    );
    assert_eq!(h.calls("agy").len(), 1);
    std::fs::write(&flag, "").unwrap();
    settle(Duration::from_millis(400)).await;
    let q = h.bus.push(
        "w1",
        note(Kind::Question, "w1", 7, "[claude] Question: done?"),
    );
    paused_until("run on the primary again", || h.bus.events(q) == [Ev::Ack]).await;
    let failed = h.bus.failed_events();
    assert!(failed.is_empty(), "{failed:?}");
    assert_eq!(h.calls("agy").len(), 1);
    assert_eq!(h.calls("codex").len(), 2);
    assert_eq!(
        h.bus
            .sent_containing("to its primary codex gpt/gpt-test-frontier after")
            .len(),
        1
    );
    // Both families worked on the task: its authors (ROLE-11).
    let tf = hgl_ai_tree::read_task(&h.work().join("w1/demo-7")).unwrap();
    assert_eq!(tf.families, [Family::Claude, Family::Gpt]);
    let rec = h.bus.trees()["build-1.w1.demo-7"].clone();
    assert_eq!(rec.families, [Family::Claude, Family::Gpt]);
    stop_paused(tx, j).await;
}

/// A failover that would leave the task no reviewer of another family (ROLE-11) is not
/// taken: the seat holds its notes instead.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_failover_that_breaks_role_9_is_not_taken() {
    let mut h = harness();
    h.opts.quota_retry = Duration::from_secs(3600);
    h.script(
        "codex",
        &format!("cat '{}'; exit 1", fixture("codex-quota.synthetic.jsonl")),
    );
    h.script("agy", &format!("cat '{}'", fixture("agy-ok.jsonl")));
    // The fleet's only reviewer is of the fallback's family, claude.
    h.bus.put_host(hgl_ai_proto::HostRecord {
        policy: Default::default(),
        power: Default::default(),
        host: "build-2".into(),
        seats: vec![hgl_ai_proto::SeatRecord {
            profile: None,
            seat: seat("r9"),
            role: Role::Reviewer,
            runtime: Runtime::Claude,
            family: Family::Claude,
            model: "claude-opus-5-5".into(),
            effort: None,
            turn: None,
            held: None,
            activity: None,
        }],
        memcap_gb: 64,
        work_root_free_gb: 500,
        min_free_gb: None,
        free_measured: false,
        updated_at: hgl_ai_proto::utc_now_stamp(),
        bridge: None,
        accounts_capable: false,
        seat_builds: None,
    });
    let (tx, j) = h.start(&["w1"]);
    let a = h.bus.push(
        "w1",
        note(Kind::Assign, "w1", 8, "[claude] Assign: demo#8 Eight"),
    );
    eventually("held", || {
        !h.bus.sent_containing("has no fallback left").is_empty()
    })
    .await;
    let told = &h.bus.sent_containing("has no fallback left")[0];
    assert!(
        told.body
            .contains("every live reviewer family (claude) would then be among the task's authors"),
        "{}",
        told.body
    );
    assert!(h.calls("agy").is_empty());
    assert!(h.bus.events(a).is_empty());
    stop(tx, j).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn author_registration_failure_blocks_and_retries_before_starting() {
    let mut h = harness();
    h.opts.prep_retry = Duration::from_millis(100);
    h.script("codex", &format!("cat '{}'", fixture("codex-ok.jsonl")));
    h.bus.set_tree_put_down(true);
    let (tx, j) = h.start(&["w1"]);
    let seq = h.bus.push(
        "w1",
        note(Kind::Assign, "w1", 981, "[claude] Assign: demo#981"),
    );
    eventually("registration failure", || {
        !h.bus
            .sent_containing("could not prepare demo#981")
            .is_empty()
    })
    .await;
    assert!(h.calls("codex").is_empty());
    assert!(h.bus.events(seq).is_empty());
    h.bus.set_tree_put_down(false);
    eventually("turn after registration", || h.bus.events(seq) == [Ev::Ack]).await;
    assert_eq!(h.calls("codex").len(), 1);
    assert!(
        h.bus
            .trees()
            .values()
            .any(|r| r.task.issue == 981 && r.families.contains(&Family::Gpt))
    );
    stop(tx, j).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn refusal_after_tool_activity_keeps_the_author() {
    let h = harness();
    h.script("codex", &format!("echo '{{\"type\":\"item.started\",\"item\":{{\"type\":\"command_execution\"}}}}'; cat '{}'; exit 1", fixture("codex-quota.synthetic.jsonl")));
    h.script("agy", &format!("cat '{}'", fixture("agy-ok.jsonl")));
    let (tx, j) = h.start(&["w1"]);
    let seq = h.bus.push(
        "w1",
        note(Kind::Assign, "w1", 982, "[claude] Assign: demo#982"),
    );
    eventually("fallback completed", || h.bus.events(seq) == [Ev::Ack]).await;
    let f = hgl_ai_tree::read_task(&h.work().join("w1/demo-982")).unwrap();
    assert!(f.families.contains(&Family::Gpt));
    assert!(f.families.contains(&Family::Claude));
    stop(tx, j).await;
}

#[tokio::test(start_paused = true)]
async fn a_followup_before_redelivery_preserves_registry_only_completion() {
    let h = harness();
    h.script("codex", &format!("cat '{}'", fixture("codex-ok.jsonl")));
    let assign = note(Kind::Assign, "w1", 985, "Original");
    let seq = h.bus.push("w1", assign.clone());
    h.bus.lose_ack_reply(seq);
    let (tx, j) = h.start(&["w1"]);
    paused_until("first ACK", || h.bus.events(seq) == [Ev::Ack]).await;
    stop_paused(tx, j).await;

    // Recreate a registry-only completion at restart.
    let dir = h.work().join("w1/demo-985");
    let mut file = hgl_ai_tree::read_task(&dir).unwrap();
    file.assign_done_seq = None;
    hgl_ai_tree::write_task(&dir, &file).unwrap();
    let scans = h.bus.tree_scans();
    h.bus.set_tree_read_down(true);
    let (tx, j) = h.start(&["w1"]);
    let followup = h.bus.push("w1", note(Kind::Note, "w1", 985, "Follow-up"));
    paused_until("read failure defers follow-up", || {
        !h.bus
            .sent_containing("checking assignment completion")
            .is_empty()
    })
    .await;
    assert!(h.bus.events(followup).is_empty());
    assert_eq!(h.calls("codex").len(), 1);
    h.bus.set_tree_read_down(false);
    paused_until("follow-up", || h.bus.events(followup) == [Ev::Ack]).await;
    assert_eq!(h.bus.tree_scans(), scans, "only the local key is needed");
    assert_eq!(
        hgl_ai_tree::read_task(&dir).unwrap().assign_done_seq,
        Some(seq)
    );
    assert_eq!(
        h.bus.trees()["build-1.w1.demo-985"].assign_done_seq,
        Some(seq)
    );
    h.bus.redeliver("w1", seq, assign);
    paused_until("second ACK", || h.bus.events(seq) == [Ev::Ack, Ev::Ack]).await;
    assert_eq!(h.calls("codex").len(), 2);
    stop_paused(tx, j).await;
}

#[tokio::test(start_paused = true)]
async fn unreadable_task_file_keeps_the_assignment_pending_until_repaired() {
    let mut h = harness();
    h.opts.hub_retry = Duration::from_millis(200);
    h.script("codex", &format!("cat '{}'", fixture("codex-ok.jsonl")));
    let assign = note(Kind::Assign, "w1", 986, "Original");
    let seq = h.bus.push("w1", assign.clone());
    h.bus.lose_ack_reply(seq);
    let (tx, j) = h.start(&["w1"]);
    paused_until("first ACK", || h.bus.events(seq) == [Ev::Ack]).await;
    stop_paused(tx, j).await;

    let dir = h.work().join("w1/demo-986");
    let mut file = hgl_ai_tree::read_task(&dir).unwrap();
    file.assign_done_seq = None;
    std::fs::write(dir.join(hgl_ai_tree::TASK_FILE), "{").unwrap();
    let scans = h.bus.tree_scans();
    let (tx, j) = h.start(&["w1"]);
    h.bus.redeliver("w1", seq, assign);
    paused_until("replay deferred and retried", || {
        h.bus.tree_scans() >= scans + 2
    })
    .await;
    assert_eq!(h.bus.events(seq), [Ev::Ack]);
    #[cfg(unix)]
    {
        // A loop makes stat fail even for a privileged test runner.
        let path = dir.join(hgl_ai_tree::TASK_FILE);
        std::fs::remove_file(&path).unwrap();
        std::os::unix::fs::symlink(hgl_ai_tree::TASK_FILE, &path).unwrap();
        assert!(path.metadata().is_err());
        let scans = h.bus.tree_scans();
        paused_until("metadata failure also defers replay", || {
            h.bus.tree_scans() >= scans + 2
        })
        .await;
        assert_eq!(h.bus.events(seq), [Ev::Ack]);
        std::fs::remove_file(path).unwrap();
    }
    hgl_ai_tree::write_task(&dir, &file).unwrap();
    paused_until("repaired before ACK", || {
        h.bus.events(seq) == [Ev::Ack, Ev::Ack]
    })
    .await;
    assert_eq!(
        hgl_ai_tree::read_task(&dir).unwrap().assign_done_seq,
        Some(seq)
    );
    assert_eq!(h.calls("codex").len(), 1);
    stop_paused(tx, j).await;
}

enum Recovery {
    Retry,
    Restart,
    Handover,
    ScopedLanding,
    ScopedOutage,
}

#[tokio::test(start_paused = true)]
async fn registry_outage_after_clean_turn_does_not_repeat_agent() {
    check_assignment_repair(false, Recovery::Retry).await;
    check_assignment_repair(false, Recovery::Restart).await;
}

#[tokio::test(start_paused = true)]
async fn handover_before_registry_repair_never_repeats_the_assignment() {
    check_assignment_repair(false, Recovery::Handover).await;
}

#[tokio::test(start_paused = true)]
async fn scoped_landing_retires_the_pending_repair_and_allows_reassignment() {
    check_assignment_repair(true, Recovery::ScopedLanding).await;
}

#[tokio::test(start_paused = true)]
async fn scoped_landing_holds_reassignment_until_the_receipt_can_be_written() {
    check_assignment_repair(true, Recovery::ScopedOutage).await;
}

#[tokio::test(start_paused = true)]
async fn task_write_failure_after_clean_turn_does_not_repeat_agent() {
    check_assignment_repair(true, Recovery::Retry).await;
    check_assignment_repair(true, Recovery::Restart).await;
}

/// Stop between the two markers or let the seat repair them in place.
/// After ACK loss a different host must see the completed assignment (#1613).
async fn check_assignment_repair(disk_failure: bool, recovery: Recovery) {
    let mut h = harness();
    h.opts.hub_retry = if matches!(recovery, Recovery::ScopedLanding) {
        Duration::from_secs(3600)
    } else {
        Duration::from_millis(200)
    };
    let flag = h.root.join("release-clean");
    h.script(
        "codex",
        &format!(
            "while [ ! -e '{}' ]; do sleep 0.05; done; cat '{}'",
            flag.display(),
            fixture("codex-ok.jsonl")
        ),
    );
    let dir = h.work().join("w1/demo-984");
    let tmp = dir.join("task.json.tmp");
    let key = "build-1.w1.demo-984";
    let assign = note(Kind::Assign, "w1", 984, "Original");
    let (tx, j) = h.start(&["w1"]);
    let seq = h.bus.push("w1", assign.clone());
    paused_until("started", || !h.calls("codex").is_empty()).await;
    let outage = matches!(recovery, Recovery::ScopedOutage);
    if outage {
        h.bus.ended_down(false, true);
    }
    if disk_failure {
        std::fs::create_dir(&tmp).unwrap();
    } else {
        h.bus.set_tree_put_down(true);
    }
    std::fs::write(flag, "").unwrap();
    let local = || hgl_ai_tree::read_task(&dir).unwrap().assign_done_seq;
    let registered = || h.bus.trees()[key].assign_done_seq;
    paused_until("one completion write succeeded", || {
        local() == Some(seq) || registered() == Some(seq)
    })
    .await;
    if matches!(recovery, Recovery::ScopedLanding) || outage {
        let review = h.work().join("w1/demo-984-review");
        std::fs::create_dir(&review).unwrap();
        let mut file = hgl_ai_tree::read_task(&dir).unwrap();
        file.review = true;
        file.head = Some("b".repeat(40));
        hgl_ai_tree::write_task(&review, &file).unwrap();
        let landed = h.bus.push("w1", landed_for(&h, "w1", 984, false));
        paused_until("scoped landing", || h.bus.events(landed) == [Ev::Ack]).await;
        assert!(review.exists() && !dir.exists());
        assert_eq!(h.bus.ended("w1", "demo", 984), None);
        if !outage {
            assert_eq!(h.bus.events(seq), [Ev::Ack]);
        }
        let again = h.bus.push("w1", assign);
        if outage {
            paused_until("new intent kept alive", || h.bus.progressed(again)).await;
            assert!(h.bus.events(seq).is_empty());
            assert!(h.bus.events(again).is_empty());
            assert_eq!(h.calls("codex").len(), 1);
            h.bus.ended_down(false, false);
        }
        paused_until("new assignment", || h.bus.events(again) == [Ev::Ack]).await;
        assert_eq!(h.bus.events(seq), [Ev::Ack]);
        assert_eq!(local(), Some(again));
        assert_eq!(h.calls("codex").len(), 2);
        stop_paused(tx, j).await;
        return;
    }
    let (tx, j) = if matches!(recovery, Recovery::Handover) {
        assert_eq!(registered(), None);
        tx.send(RunState::Handover(
            tokio::time::Instant::now() + Duration::from_secs(30),
        ))
        .unwrap();
        join_paused("hand over the seat", j).await;
        assert_eq!(h.bus.events(seq), [Ev::Nak(Duration::ZERO)]);
        let scans = h.bus.tree_scans();
        let next = h.start_with(&h.other_host("build-2"), &["w1"]);
        paused_until("successor retried the repair", || {
            h.bus.tree_scans() >= scans + 2
        })
        .await;
        assert!(!h.root.join("build-2/work/w1/demo-984").exists());
        next
    } else if matches!(recovery, Recovery::Restart) {
        stop_paused(tx, j).await;
        assert_eq!(h.bus.events(seq), [Ev::Nak(h.opts.nak_delay)]);
        h.start(&["w1"])
    } else {
        h.bus.redeliver("w1", seq, assign.clone());
        (tx, j)
    };
    settle(h.opts.hub_retry * 3).await;
    assert_eq!(local(), (!disk_failure).then_some(seq));
    assert_eq!(registered(), disk_failure.then_some(seq));
    assert!(!h.bus.events(seq).contains(&Ev::Ack));
    h.bus.lose_ack_reply(seq);
    if disk_failure {
        std::fs::remove_dir(tmp).unwrap();
    } else {
        h.bus.set_tree_put_down(false);
    }
    paused_until("completion repaired and ack attempted", || {
        h.bus.events(seq).contains(&Ev::Ack)
    })
    .await;
    assert_eq!((local(), registered()), (Some(seq), Some(seq)));
    assert_eq!(h.bus.last_ack_attempt(seq), Some(2));
    stop_paused(tx, j).await;

    let other = h.other_host("build-2");
    let (tx, j) = h.start_with(&other, &["w1"]);
    h.bus.redeliver("w1", seq, assign);
    paused_until("settled on the new host", || {
        h.bus.events(seq).iter().filter(|e| **e == Ev::Ack).count() == 2
    })
    .await;
    assert_eq!(h.calls("codex").len(), 1);
    assert!(!h.root.join("build-2/work/w1/demo-984").exists());
    stop_paused(tx, j).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn rollback_publication_failure_holds_notes_and_author() {
    let mut h = harness();
    h.opts.prep_retry = Duration::from_secs(60);
    let flag = h.root.join("release");
    h.script(
        "codex",
        &format!(
            "while [ ! -e '{}' ]; do sleep 0.05; done; cat '{}'; exit 1",
            flag.display(),
            fixture("codex-quota.synthetic.jsonl")
        ),
    );
    let (tx, j) = h.start(&["w1"]);
    let seq = h.bus.push(
        "w1",
        note(Kind::Assign, "w1", 983, "[claude] Assign: demo#983"),
    );
    eventually("started", || !h.calls("codex").is_empty()).await;
    h.bus.set_tree_put_down(true);
    std::fs::write(flag, "").unwrap();
    eventually("rollback failed", || {
        !h.bus
            .sent_containing("registering the family rollback")
            .is_empty()
    })
    .await;
    assert!(h.bus.events(seq).is_empty());
    assert!(h.calls("agy").is_empty());
    assert!(
        hgl_ai_tree::read_task(&h.work().join("w1/demo-983"))
            .unwrap()
            .families
            .contains(&Family::Gpt)
    );
    assert!(
        h.bus.trees()["build-1.w1.demo-983"]
            .families
            .contains(&Family::Gpt)
    );
    stop(tx, j).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn same_family_fallback_after_refusal_still_checks_reviewers() {
    let mut h = harness();
    h.opts.quota_retry = Duration::from_secs(3600);
    h.cfg.seats[0].fallback[0].family = Some(Family::Gpt);
    h.script(
        "codex",
        &format!("cat '{}'; exit 1", fixture("codex-quota.synthetic.jsonl")),
    );
    h.bus.put_host(hgl_ai_proto::HostRecord {
        policy: Default::default(),
        power: Default::default(),
        host: "build-2".into(),
        seats: vec![hgl_ai_proto::SeatRecord {
            profile: None,
            seat: seat("r9"),
            role: Role::Reviewer,
            runtime: Runtime::Codex,
            family: Family::Gpt,
            model: "test".into(),
            effort: None,
            turn: None,
            held: None,
            activity: None,
        }],
        memcap_gb: 64,
        work_root_free_gb: 500,
        min_free_gb: None,
        free_measured: false,
        updated_at: hgl_ai_proto::utc_now_stamp(),
        bridge: None,
        accounts_capable: false,
        seat_builds: None,
    });
    let (tx, j) = h.start(&["w1"]);
    let seq = h.bus.push(
        "w1",
        note(Kind::Assign, "w1", 984, "[claude] Assign: demo#984"),
    );
    eventually("fallback blocked", || {
        !h.bus.sent_containing("has no fallback left").is_empty()
    })
    .await;
    assert!(h.bus.events(seq).is_empty());
    assert!(
        hgl_ai_tree::read_task(&h.work().join("w1/demo-984"))
            .unwrap()
            .families
            .is_empty()
    );
    assert!(h.bus.trees()["build-1.w1.demo-984"].families.is_empty());
    stop(tx, j).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn recorded_authors_are_checked_for_failover() {
    let mut h = harness();
    h.opts.quota_retry = Duration::from_secs(3600);
    h.script(
        "codex",
        &format!(
            "if [ \"$n\" = 1 ]; then cat '{}'; else cat '{}'; exit 1; fi",
            fixture("codex-ok.jsonl"),
            fixture("codex-quota.synthetic.jsonl")
        ),
    );
    h.bus.put_host(hgl_ai_proto::HostRecord {
        policy: Default::default(),
        power: Default::default(),
        host: "build-2".into(),
        seats: vec![
            hgl_ai_proto::SeatRecord {
                profile: None,
                seat: seat("r8"),
                role: Role::Reviewer,
                runtime: Runtime::Codex,
                family: Family::Gpt,
                model: "test".into(),
                effort: None,
                turn: None,
                held: None,
                activity: None,
            },
            hgl_ai_proto::SeatRecord {
                profile: None,
                seat: seat("r9"),
                role: Role::Reviewer,
                runtime: Runtime::Claude,
                family: Family::Claude,
                model: "test".into(),
                effort: None,
                turn: None,
                held: None,
                activity: None,
            },
        ],
        memcap_gb: 64,
        work_root_free_gb: 500,
        min_free_gb: None,
        free_measured: false,
        updated_at: hgl_ai_proto::utc_now_stamp(),
        bridge: None,
        accounts_capable: false,
        seat_builds: None,
    });
    let (tx, j) = h.start(&["w1"]);
    let seq = h.bus.push(
        "w1",
        note(Kind::Assign, "w1", 985, "[claude] Assign: demo#985"),
    );
    eventually("first turn", || h.bus.events(seq) == [Ev::Ack]).await;
    let next = h.bus.push(
        "w1",
        note(Kind::Question, "w1", 985, "[claude] Question: continue"),
    );
    eventually("fallback blocked", || {
        !h.bus.sent_containing("has no fallback left").is_empty()
    })
    .await;
    assert!(h.bus.events(next).is_empty());
    assert!(h.calls("agy").is_empty());
    assert_eq!(
        hgl_ai_tree::read_task(&h.work().join("w1/demo-985"))
            .unwrap()
            .families,
        [Family::Gpt]
    );
    stop(tx, j).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn refusal_after_checkout_change_keeps_the_author() {
    let h = harness();
    h.script(
        "codex",
        &format!(
            "echo changed > work.txt; cat '{}'; exit 1",
            fixture("codex-quota.synthetic.jsonl")
        ),
    );
    h.script("agy", &format!("cat '{}'", fixture("agy-ok.jsonl")));
    let (tx, j) = h.start(&["w1"]);
    let seq = h.bus.push(
        "w1",
        note(Kind::Assign, "w1", 986, "[claude] Assign: demo#986"),
    );
    eventually("fallback completed", || h.bus.events(seq) == [Ev::Ack]).await;
    let f = hgl_ai_tree::read_task(&h.work().join("w1/demo-986")).unwrap();
    assert!(f.families.contains(&Family::Gpt));
    stop(tx, j).await;
}

#[tokio::test(start_paused = true)]
async fn handover_stops_periodic_probes_and_returns_quota_work_without_failover() {
    let mut h = harness();
    h.opts.report_every = Duration::from_millis(100);
    h.opts.usage_every = Duration::from_millis(100);
    h.opts.usage_min_every = Duration::from_millis(50);
    let agy_home = h.opts.usage_sources.agy_home.as_ref().unwrap();
    std::fs::create_dir_all(agy_home.join("log")).unwrap();
    std::fs::write(
        agy_home.join("log/cli-test.log"),
        "applyAuthResult: email=example@example.test\n",
    )
    .unwrap();
    h.script(
        "agy-usage",
        &format!(
            "cat <<'JSON'\n{}JSON",
            include_str!("../../../usage/fixtures/agy-usage.json")
        ),
    );
    let release = h.root.join("release");
    let done = h.root.join("codex-done");
    h.script(
        "codex",
        &format!(
            "while [ ! -e '{}' ]; do sleep 0.05; done\ncat '{}'; touch '{}'; exit 1",
            release.display(),
            fixture("codex-quota.synthetic.jsonl"),
            done.display(),
        ),
    );
    let (tx, j) = h.start(&["w1"]);
    let seq = h.bus.push(
        "w1",
        Note::new(seat("claude"), seat("w1"), Kind::Note, "hello"),
    );
    let counts = || {
        (
            h.bus.sent_containing("work_root uses").len(),
            h.bus.usage().len(),
        )
    };
    paused_until("turn and periodic probes", || {
        let (reports, probes) = counts();
        h.calls("codex").len() == 1 && reports >= 2 && probes >= 2
    })
    .await;
    tx.send(RunState::Handover(
        tokio::time::Instant::now() + Duration::from_secs(10),
    ))
    .unwrap();
    paused_until("upgrading heartbeat", || {
        h.bus
            .last_host()
            .and_then(|host| host.bridge)
            .is_some_and(|bridge| bridge.upgrading)
    })
    .await;
    settle(Duration::from_millis(200)).await;
    let at = counts();
    settle(Duration::from_millis(450)).await;
    assert_eq!(counts(), at);
    std::fs::write(release, "").unwrap();
    // The scripted turn ends in real time (it reads the refusal and exits), while the
    // handover deadline is virtual: wait for the script's marker in real time, without
    // advancing the clock. Advancing first lets the deadline beat the real process under
    // parallel load; the turn is then killed and its note naked with the ordinary delay
    // instead of immediately (hgl-ai#1184).
    let mut polls = 0;
    while !done.exists() {
        assert!(
            polls < 4000,
            "timed out waiting for: the codex script to finish (real time)"
        );
        polls += 1;
        tokio::task::yield_now().await;
        std::thread::sleep(Duration::from_millis(5));
    }
    join_paused("the handover returns the quota work and stops", j).await;
    let events = h.bus.events(seq);
    assert!(events.contains(&Ev::Nak(Duration::ZERO)), "{events:?}");
    assert!(h.bus.sent_containing("Failover").is_empty());
    assert!(h.bus.sent_containing("quota refusal").is_empty());
    assert!(h.calls("agy").is_empty());
}
