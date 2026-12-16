//! Scripted headless controller turns (OWN-7, hgl-ai#721): each trigger runs one inbox turn
//! whose prompt carries the runbook and the fleet policy.

use super::*;

fn controller_config(h: &H) -> Config {
    let mut cfg = h.cfg.clone();
    cfg.seats.push(SeatConfig {
        name: seat("claude"),
        role: Role::Controller,
        binding: Binding {
            profile: None,
            runtime: Runtime::Codex,
            family: None,
            tier: Some(Tier::Frontier),
            model: None,
            effort: None,
        },
        cost: None,
        qualities: Vec::new(),
        fallback: vec![],
        memcap_gb: None,
        headless: true,
    });
    cfg.fleet.open_prs.insert("demo".into(), 3);
    cfg.fleet.status_post_every = Some("3h".into());
    cfg.github.implementor_pool.seats = vec![seat("w1")];
    cfg.validate().unwrap();
    cfg
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_headless_controller_turn_per_trigger_carries_runbook_and_policy() {
    let h = harness();
    h.script("codex", &format!("cat '{}'", fixture("codex-ok.jsonl")));
    let cfg = controller_config(&h);
    let (tx, j) = h.start_with(&cfg, &["claude"]);

    let head = "a".repeat(40);
    let mut ready = Note::new(
        seat("w1"),
        seat("claude"),
        Kind::Ready,
        "[codex] Ready: demo#7",
    );
    ready.repo = Some("demo".into());
    ready.issue = 7;
    ready.head = Some(head.clone());
    let mut receipt = Note::new(
        seat("r1"),
        seat("claude"),
        Kind::Receipt,
        format!(r#"{{"repo":"demo","pr":7,"head":"{head}","verdict":"findings"}}"#),
    );
    receipt.repo = Some("demo".into());
    receipt.issue = 7;
    receipt.head = Some(head.clone());
    let free_slot = Note::new(
        Seat::console(),
        seat("claude"),
        Kind::Tick,
        "[console] Tick (demo has 1 of 3 open PRs)",
    );
    let stuck_car = Note::new(
        Seat::console(),
        seat("claude"),
        Kind::Tick,
        "[console] Tick (front car demo#7 merged, record stuck)",
    );
    let cases = [
        (ready, "ready", "ready reaching you (no routing decision"),
        (
            receipt,
            "receipt",
            "Findings: `hgl-ai gh sendback` with the full head",
        ),
        (
            free_slot,
            "tick",
            "5. Free capacity per repository under its open-PR cap",
        ),
        (stuck_car, "tick", "4. A train front car whose PR merged"),
    ];
    for (i, (n, trigger, line)) in cases.into_iter().enumerate() {
        let body = n.body.clone();
        let id = h.bus.push("claude", n);
        eventually("served", || h.bus.events(id) == [Ev::Ack]).await;
        let calls = h.calls("codex");
        let c = &calls[i];
        assert_eq!(c.cwd, h.work().join("claude/_inbox").display().to_string());
        assert_eq!(c.env["HGL_AI_ROLE"], "controller");
        assert_eq!(c.env["HGL_AI_RUNBOOK_REVISION"], "0", "no hub runbook yet");
        for needle in [
            "You are the headless controller (OWN-7)",
            "Runbook revision 0: the bridge's built-in fallback",
            "never run `hgl-ai note wait`",
            &format!("Triggers in this turn: {trigger}.\n"),
            line,
            "Tick checklist:",
            "Never record a ruling from a non-answer",
            "Fleet policy (this host's configuration):",
            "- Ticks: the console's `status_every`; status post every 3h (tick step 7 decides from `hgl-ai status list`).",
            "- Open-PR caps: demo 3 (cap not read); other repositories uncapped.",
            "- Worker pool: w1; free below 1 active task.",
            "- Owner-only (escalate; never do): specification and language rulings;",
            &body,
        ] {
            assert!(
                c.stdin.contains(needle),
                "turn {i}: missing {needle:?} in\n{}",
                c.stdin
            );
        }
        assert!(!c.stdin.contains("PC-10 Restart:"), "no author checklist");
    }

    // A published runbook: the next turn runs under it and records its revision.
    let doc = hgl_ai_proto::runbook::Runbook {
        v: 1,
        revision: 4,
        author: "controller".into(),
        date: "20261202T140000Z".into(),
        source: "demo@0123abcd skill/controller-runbook.md".into(),
        reason: "test".into(),
        status_post_secs: None,
        text: "HUB RUNBOOK: tick step 8 tracks demo#9.\n".into(),
    };
    h.bus.set_state(hgl_ai_proto::runbook::KEY, &doc.to_json());
    h.bus
        .set_state(&hgl_ai_proto::runbook::revision_key(4), &doc.to_json());
    let tick = Note::new(
        Seat::console(),
        seat("claude"),
        Kind::Tick,
        "[console] Tick",
    );
    let id = h.bus.push("claude", tick);
    eventually("served", || h.bus.events(id) == [Ev::Ack]).await;
    let c = &h.calls("codex")[4];
    assert_eq!(c.env["HGL_AI_RUNBOOK_REVISION"], "4");
    assert!(
        c.stdin.contains("Runbook revision 4 from hub state"),
        "{}",
        c.stdin
    );
    assert!(c.stdin.contains("HUB RUNBOOK: tick step 8 tracks demo#9."));
    assert!(!c.stdin.contains("built-in fallback"));
    stop(tx, j).await;

    // Restart after the active CAS, before its archive. The previous
    // every-tick policy must win over both local (3h) and pending (1h).
    let pending = hgl_ai_proto::runbook::Runbook {
        revision: 5,
        status_post_secs: Some(3600),
        text: "NEW HUB POLICY".into(),
        ..doc
    };
    h.bus
        .set_state(hgl_ai_proto::runbook::KEY, &pending.to_json());
    let (tx, j) = h.start_with(&cfg, &["claude"]);
    for (revision, interval, policy) in [
        ("4", "20261202T023000Z", "HUB RUNBOOK: tick step 8"),
        ("5", "20261202T020000Z", "NEW HUB POLICY"),
    ] {
        if revision == "5" {
            h.bus
                .set_state(&hgl_ai_proto::runbook::revision_key(5), &pending.to_json());
        }
        let mut tick = Note::new(
            Seat::console(),
            seat("claude"),
            Kind::Tick,
            "[console] Tick",
        );
        tick.created_at = "20261202T023000Z".into();
        let id = h.bus.push("claude", tick);
        assert_eq!(h.bus.wait_settled(id).await, [Ev::Ack]);
        let calls = h.calls("codex");
        let call = calls.last().unwrap();
        assert_eq!(call.env["HGL_AI_RUNBOOK_REVISION"], revision);
        assert!(call.stdin.contains(policy));
        assert!(
            call.stdin
                .contains(&format!("periodic status interval is {interval}."))
        );
    }
    stop(tx, j).await;
}

/// hgl-ai#1944: a headless controller turn never binds to an existing task tree on disk,
/// so explicit `--repo`, `--issue` and `--head` headers on outgoing notes (such as a Land
/// ask at a newer head or a sendback for another issue) are kept intact.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_headless_controller_turn_never_binds_to_a_stale_task_tree() {
    let h = harness();
    let cfg = controller_config(&h);
    let stale = "6d027623".repeat(5);
    let fresh = "4e888802".repeat(5);
    // Seed a stale review tree for controller on demo#1872.
    let stale_dir = h.work().join("claude/demo-1872-review");
    std::fs::create_dir_all(stale_dir.join("src")).unwrap();
    let stale_task: hgl_ai_tree::TaskFile = serde_json::from_value(serde_json::json!({
        "seat": "claude",
        "repo": "demo",
        "issue": 1872,
        "review": true,
        "head": stale,
        "branch": "review/pr",
        "base": "origin/main",
        "start": stale,
        "created_at": "20261213T000000Z",
    }))
    .unwrap();
    hgl_ai_tree::write_task(&stale_dir, &stale_task).unwrap();

    // Send two notes through the turn's bridge endpoint: one for demo#1872 at `fresh`,
    // and one for another issue demo#999.
    let send = |to: &str, kind: &str, issue: u64, head: &str, body: &str| {
        format!(
            r#"bash -c 'exec 3<>"/dev/tcp/${{HGL_AI_NOTE_ENDPOINT%:*}}/${{HGL_AI_NOTE_ENDPOINT#*:}}" || exit 1
printf "{{\"token\":\"%s\",\"draft\":{{\"to\":\"{to}\",\"kind\":\"{kind}\",\"repo\":\"demo\",\"issue\":{issue},\"head\":\"{head}\",\"body\":\"{body}\"}}}}\n" "$HGL_AI_NOTE_TOKEN" >&3
read -r reply <&3; case $reply in *\"ok\"*) ;; *) echo "$reply" >&2; exit 1;; esac'"#
        )
    };
    let script = format!(
        "{} && {} && cat '{}'",
        send(
            "w1",
            "sendback",
            1872,
            &fresh,
            &format!("[claude] Sendback at {fresh}"),
        ),
        send("w1", "closed", 999, &fresh, "[claude] Closed demo#999"),
        fixture("codex-ok.jsonl"),
    );
    h.script("codex", &script);
    let (tx, j) = h.start_with(&cfg, &["claude"]);

    let mut receipt = Note::new(
        seat("r1"),
        seat("claude"),
        Kind::Receipt,
        format!(r#"{{"repo":"demo","pr":1872,"head":"{fresh}","verdict":"clean"}}"#),
    );
    receipt.repo = Some("demo".into());
    receipt.issue = 1872;
    receipt.head = Some(fresh.clone());
    let id = h.bus.push("claude", receipt);
    assert_eq!(h.bus.wait_settled(id).await, [Ev::Ack]);

    let calls = h.calls("codex");
    assert_eq!(calls.len(), 1);
    assert_eq!(
        calls[0].cwd,
        h.work().join("claude/_inbox").display().to_string(),
        "controller turn must run in _inbox, never in a stale task tree"
    );
    let sent = h.bus.sent();
    let sendback = sent
        .iter()
        .find(|n| n.kind == Kind::Sendback)
        .expect("sendback sent");
    assert_eq!(sendback.repo.as_deref(), Some("demo"));
    assert_eq!(sendback.issue, 1872);
    assert_eq!(sendback.head.as_deref(), Some(fresh.as_str()));
    let closed = sent
        .iter()
        .find(|n| n.kind == Kind::Closed)
        .expect("closed sent");
    assert_eq!(closed.repo.as_deref(), Some("demo"));
    assert_eq!(closed.issue, 999);
    assert_eq!(closed.head.as_deref(), Some(fresh.as_str()));
    stop(tx, j).await;
}
