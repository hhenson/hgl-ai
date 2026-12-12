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
            "- Worker pool: w1; free below 2 active tasks.",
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
}
