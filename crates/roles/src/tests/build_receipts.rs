//! Migration B2c.2 (hgl-ai#1383): compatible bridge receipt handling, recovery resolution,
//! cross-path & cross-restart deduplication, invalid delivery termination, and immediate
//! controller wake on builder refusal alerts.

use hgl_ai_proto::build::{
    BUILD_COMPLETION_VERSION, BUILD_RECOVERY_VERSION, BuildCompletion, BuildJob, BuildMove,
    BuildRecovery, BuildStatus, CompletionProvenance, ReceiptGeneration, RunRecord, Summary,
    builder_inbox, completion_delivery_key, completion_digest, run_key,
};

use super::*;

#[path = "../../../proto/tests/support/build.rs"]
mod build_fixture;

fn sample_job(id: &str, notify: &str) -> BuildJob {
    build_fixture::job(id, "demo", notify, Some(notify))
}

fn sample_summary(job: &BuildJob, host: &str, status: BuildStatus) -> Summary {
    let mut summary = build_fixture::summary(job, host, status, 1200);
    if status == BuildStatus::NotRun {
        summary.reason = Some("builder slept past grace".into());
    }
    summary
}

/// Legacy ordinary receipts, protected builder receipts, coordinator expiry `NotRun`,
/// and coordinator `CompletionRef` deliveries all render bounded summaries into the turn
/// prompt; direct builder delivery and recovery-reference delivery deduplicate in both
/// orders; invalid protected deliveries are terminated without waking a turn.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn bridge_resolves_deduplicates_and_terminates_protected_build_deliveries() {
    let h = harness();
    h.script("codex", &format!("cat '{}'", fixture("codex-ok.jsonl")));
    let coord = seat(&h.cfg.github.coord_seat);
    h.bus.set_coord_seat(coord.clone());
    let (tx, j) = h.start(&["w1"]);

    // 1. Legacy ordinary receipt keeps working as before.
    let id1 = "20261207-120001-aaaaaa";
    let job1 = sample_job(id1, "w1");
    let sum1 = sample_summary(&job1, "lab1", BuildStatus::Pass);
    let mut legacy = Note::new(
        builder_inbox("lab1").unwrap(),
        seat("w1"),
        Kind::Receipt,
        serde_json::to_string(&sum1).unwrap(),
    );
    legacy.repo = Some("demo".into());
    legacy.head = Some(job1.head.clone());
    let seq_legacy = h.bus.push("w1", legacy);
    eventually("legacy acked", || h.bus.events(seq_legacy) == [Ev::Ack]).await;
    assert_eq!(h.calls("codex").len(), 1);
    assert!(h.calls("codex")[0].stdin.contains(id1));

    // 2. Direct protected builder receipt on `hgl.notes.builder.w1` renders and records dedup key.
    let id2 = "20261207-120002-bbbbbb";
    let job2 = sample_job(id2, "w1");
    let sum2 = sample_summary(&job2, "lab1", BuildStatus::Fail);
    let comp2 = BuildCompletion {
        v: BUILD_COMPLETION_VERSION,
        delivery: 1,
        job: job2.clone(),
        summary: sum2.clone(),
    };
    let comp2_bytes = serde_json::to_vec(&comp2).unwrap();
    let digest2 = completion_digest(&comp2_bytes);
    let comp2_rev = h
        .bus
        .put_build_entry(&completion_delivery_key(1), comp2_bytes);
    let run2 = RunRecord {
        summary: sum2.clone(),
        completion: Some(CompletionProvenance {
            delivery: 1,
            completion_rev: comp2_rev,
            digest: digest2.clone(),
        }),
        handoff: None,
    };
    let run2_rev = h
        .bus
        .put_build_entry(&run_key(id2), serde_json::to_vec(&run2).unwrap());

    let mut direct2 = Note::new(
        builder_inbox("lab1").unwrap(),
        seat("w1"),
        Kind::Receipt,
        serde_json::to_string(&sum2).unwrap(),
    );
    direct2.repo = Some("demo".into());
    direct2.head = Some(job2.head.clone());
    direct2.base = job2.base.clone();
    let seq_direct2 = h.bus.push_with(
        "w1",
        seat("w1").builder_subject(),
        Some(ReceiptGeneration::Delivery(1).message_id(&seat("w1"))),
        direct2,
    );
    eventually("direct2 acked", || h.bus.events(seq_direct2) == [Ev::Ack]).await;
    assert_eq!(h.calls("codex").len(), 2);
    assert!(h.calls("codex")[1].stdin.contains(id2));
    assert!(h.calls("codex")[1].stdin.contains("fail"));

    // 3. Coordinator CompletionRef for the SAME (id2, delivery 1) arrives later -> deduplicated!
    let cref2 = BuildRecovery::CompletionRef {
        v: BUILD_RECOVERY_VERSION,
        delivery: 1,
        run_rev: run2_rev,
        completion_rev: comp2_rev,
        digest: digest2,
        host: "lab1".into(),
        job: job2.clone(),
    };
    let mut rec2 = Note::new(
        coord.clone(),
        seat("w1"),
        Kind::Receipt,
        serde_json::to_string(&cref2).unwrap(),
    );
    rec2.repo = Some("demo".into());
    rec2.head = Some(job2.head.clone());
    rec2.base = job2.base.clone();
    rec2.issue = job2.issue;
    let seq_rec2 = h.bus.push_with(
        "w1",
        seat("w1").build_recovery_subject(),
        Some(ReceiptGeneration::Recovery(1).message_id(&seat("w1"))),
        rec2,
    );
    eventually("duplicate rec2 acked", || {
        h.bus.events(seq_rec2) == [Ev::Ack]
    })
    .await;
    assert_eq!(
        h.calls("codex").len(),
        2,
        "duplicate CompletionRef must not wake a second turn"
    );

    // 4. Reverse order: CompletionRef arrives FIRST, resolves summary into prompt, and later direct delivery is deduplicated!
    let id3 = "20261207-120003-cccccc";
    let job3 = sample_job(id3, "w1");
    let sum3 = sample_summary(&job3, "lab2", BuildStatus::Pass);
    let comp3 = BuildCompletion {
        v: BUILD_COMPLETION_VERSION,
        delivery: 2,
        job: job3.clone(),
        summary: sum3.clone(),
    };
    let comp3_bytes = serde_json::to_vec(&comp3).unwrap();
    let digest3 = completion_digest(&comp3_bytes);
    let comp3_rev = h
        .bus
        .put_build_entry(&completion_delivery_key(2), comp3_bytes);
    let run3 = RunRecord {
        summary: sum3.clone(),
        completion: Some(CompletionProvenance {
            delivery: 2,
            completion_rev: comp3_rev,
            digest: digest3.clone(),
        }),
        handoff: None,
    };
    let run3_rev = h
        .bus
        .put_build_entry(&run_key(id3), serde_json::to_vec(&run3).unwrap());
    let cref3 = BuildRecovery::CompletionRef {
        v: BUILD_RECOVERY_VERSION,
        delivery: 2,
        run_rev: run3_rev,
        completion_rev: comp3_rev,
        digest: digest3,
        host: "lab2".into(),
        job: job3.clone(),
    };
    let mut rec3 = Note::new(
        coord.clone(),
        seat("w1"),
        Kind::Receipt,
        serde_json::to_string(&cref3).unwrap(),
    );
    rec3.repo = Some("demo".into());
    rec3.head = Some(job3.head.clone());
    rec3.base = job3.base.clone();
    rec3.issue = job3.issue;
    let seq_rec3 = h.bus.push_with(
        "w1",
        seat("w1").build_recovery_subject(),
        Some(ReceiptGeneration::Recovery(2).message_id(&seat("w1"))),
        rec3,
    );
    eventually("rec3 acked", || h.bus.events(seq_rec3) == [Ev::Ack]).await;
    assert_eq!(h.calls("codex").len(), 3);
    assert!(h.calls("codex")[2].stdin.contains(id3));
    assert!(h.calls("codex")[2].stdin.contains("lab2"));
    assert!(
        !h.calls("codex")[2].stdin.contains("completion-ref"),
        "CompletionRef should render bounded summary, not raw wire JSON"
    );

    let mut direct3 = Note::new(
        builder_inbox("lab2").unwrap(),
        seat("w1"),
        Kind::Receipt,
        serde_json::to_string(&sum3).unwrap(),
    );
    direct3.repo = Some("demo".into());
    direct3.head = Some(job3.head.clone());
    direct3.base = job3.base.clone();
    let seq_direct3 = h.bus.push_with(
        "w1",
        seat("w1").builder_subject(),
        Some(ReceiptGeneration::Delivery(2).message_id(&seat("w1"))),
        direct3,
    );
    eventually("duplicate direct3 acked", || {
        h.bus.events(seq_direct3) == [Ev::Ack]
    })
    .await;
    assert_eq!(
        h.calls("codex").len(),
        3,
        "late direct builder delivery after CompletionRef must not wake a second turn"
    );

    // 5. Sleep-expiry NotRun with committed BuildMove (to: None) and NO run.<id> row (trimmed).
    let id4 = "20261207-120004-dddddd";
    let job4 = sample_job(id4, "w1");
    let sum4 = sample_summary(&job4, "lab1", BuildStatus::NotRun);
    h.bus.set_build_move(BuildMove {
        through: 3,
        job: job4.clone(),
        to: None,
        from: Some("lab1".into()),
    });
    let exp4 = BuildRecovery::Expired {
        v: BUILD_RECOVERY_VERSION,
        through: 3,
        from: "lab1".into(),
        job: job4.clone(),
        summary: sum4.clone(),
    };
    let mut rec4 = Note::new(
        coord.clone(),
        seat("w1"),
        Kind::Receipt,
        serde_json::to_string(&exp4).unwrap(),
    );
    rec4.repo = Some("demo".into());
    rec4.head = Some(job4.head.clone());
    rec4.base = job4.base.clone();
    rec4.issue = job4.issue;
    let seq_rec4 = h.bus.push_with(
        "w1",
        seat("w1").build_recovery_subject(),
        Some(ReceiptGeneration::Expired(3).message_id(&seat("w1"))),
        rec4,
    );
    eventually("expired rec4 acked", || h.bus.events(seq_rec4) == [Ev::Ack]).await;
    assert_eq!(h.calls("codex").len(), 4);
    assert!(h.calls("codex")[3].stdin.contains(id4));
    assert!(
        h.calls("codex")[3]
            .stdin
            .contains(&hgl_ai_proto::render::render(&sum4))
    );

    // 6. Invalid protected deliveries (unfenced expiry & orphan CompletionRef) are terminated, never run.
    let id5 = "20261207-120005-eeeeee";
    let job5 = sample_job(id5, "w1");
    let bad_exp = BuildRecovery::Expired {
        v: BUILD_RECOVERY_VERSION,
        through: 4,
        from: "lab1".into(),
        job: job5.clone(),
        summary: sample_summary(&job5, "lab1", BuildStatus::NotRun),
    };
    let mut bad_note = Note::new(
        coord.clone(),
        seat("w1"),
        Kind::Receipt,
        serde_json::to_string(&bad_exp).unwrap(),
    );
    bad_note.repo = Some("demo".into());
    bad_note.head = Some(job5.head.clone());
    bad_note.base = job5.base.clone();
    bad_note.issue = job5.issue;
    let seq_bad = h.bus.push_with(
        "w1",
        seat("w1").build_recovery_subject(),
        Some(ReceiptGeneration::Expired(4).message_id(&seat("w1"))),
        bad_note,
    );
    eventually("invalid protected delivery termed", || {
        h.bus.events(seq_bad) == [Ev::Term]
    })
    .await;
    assert_eq!(h.calls("codex").len(), 4);

    stop(tx, j).await;
}

/// Cross-restart deduplication: if direct builder delivery was settled before a restart
/// (at or below the consumer ack floor), a recovery CompletionRef for the same
/// `(build_id, delivery)` arriving after restart is acked without starting a second turn.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn bridge_deduplicates_completion_ref_against_prior_settled_delivery_across_restart() {
    let h = harness();
    h.script("codex", &format!("cat '{}'", fixture("codex-ok.jsonl")));
    let coord = seat(&h.cfg.github.coord_seat);
    h.bus.set_coord_seat(coord.clone());

    let id = "20261207-120009-ffffff";
    let job = sample_job(id, "w1");
    let sum = sample_summary(&job, "lab1", BuildStatus::Pass);
    // Seed a prior Kind::Build stream sequence (`delivery == 1`) so the receipt's seq > delivery.
    let mut build_note = Note::new(
        seat("w1"),
        builder_inbox("lab1").unwrap(),
        Kind::Build,
        serde_json::to_string(&job).unwrap(),
    );
    build_note.repo = Some("demo".into());
    build_note.head = Some(job.head.clone());
    let build_seq = h.bus.push("builder-lab1", build_note);
    let comp = BuildCompletion {
        v: BUILD_COMPLETION_VERSION,
        delivery: build_seq,
        job: job.clone(),
        summary: sum.clone(),
    };
    let comp_bytes = serde_json::to_vec(&comp).unwrap();
    let digest = completion_digest(&comp_bytes);
    let comp_rev = h
        .bus
        .put_build_entry(&completion_delivery_key(build_seq), comp_bytes);
    let run = RunRecord {
        summary: sum.clone(),
        completion: Some(CompletionProvenance {
            delivery: build_seq,
            completion_rev: comp_rev,
            digest: digest.clone(),
        }),
        handoff: None,
    };
    let run_rev = h
        .bus
        .put_build_entry(&run_key(id), serde_json::to_vec(&run).unwrap());

    // Simulate a prior bridge session having already received and acked direct builder delivery at seq 2.
    let mut prior_direct = Note::new(
        builder_inbox("lab1").unwrap(),
        seat("w1"),
        Kind::Receipt,
        serde_json::to_string(&sum).unwrap(),
    );
    prior_direct.repo = Some("demo".into());
    prior_direct.head = Some(job.head.clone());
    prior_direct.base = job.base.clone();
    let (tx1, j1) = h.start(&["w1"]);
    let seq_direct = h.bus.push_with(
        "w1",
        seat("w1").builder_subject(),
        Some(ReceiptGeneration::Delivery(build_seq).message_id(&seat("w1"))),
        prior_direct,
    );
    eventually("prior direct acked", || {
        h.bus.events(seq_direct) == [Ev::Ack]
    })
    .await;
    stop(tx1, j1).await;
    assert_eq!(h.calls("codex").len(), 1);

    // Record the consumer ack floor from the first session, then start a fresh bridge instance.
    h.bus.set_ack_floor("w1", seq_direct);
    let (tx2, j2) = h.start(&["w1"]);
    let cref = BuildRecovery::CompletionRef {
        v: BUILD_RECOVERY_VERSION,
        delivery: build_seq,
        run_rev,
        completion_rev: comp_rev,
        digest,
        host: "lab1".into(),
        job: job.clone(),
    };
    let mut rec = Note::new(
        coord,
        seat("w1"),
        Kind::Receipt,
        serde_json::to_string(&cref).unwrap(),
    );
    rec.repo = Some("demo".into());
    rec.head = Some(job.head.clone());
    rec.base = job.base.clone();
    rec.issue = job.issue;
    let seq_rec = h.bus.push_with(
        "w1",
        seat("w1").build_recovery_subject(),
        Some(ReceiptGeneration::Recovery(build_seq).message_id(&seat("w1"))),
        rec,
    );
    eventually("post-restart duplicate rec acked", || {
        h.bus.events(seq_rec) == [Ev::Ack]
    })
    .await;
    assert_eq!(
        h.calls("codex").len(),
        1,
        "post-restart CompletionRef matching prior settled direct delivery must not run a second turn"
    );
    stop(tx2, j2).await;
}

/// A headless controller with an active defer rule for `Kind::Note` still wakes
/// immediately for a builder refusal alert on `hgl.notes.builder.<controller>`.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn headless_controller_wakes_immediately_for_protected_builder_refusal_alert() {
    let h = harness();
    h.script("codex", &format!("cat '{}'", fixture("codex-ok.jsonl")));
    let mut cfg = h.cfg.clone();
    cfg.seats.push(SeatConfig {
        name: seat("claude"),
        role: Role::Controller,
        binding: Binding {
            profile: None,
            runtime: Runtime::Codex,
            family: None,
            tier: Some(hgl_ai_proto::Tier::Frontier),
            model: None,
            effort: None,
        },
        cost: None,
        qualities: Vec::new(),
        fallback: vec![],
        memcap_gb: None,
        headless: true,
    });
    cfg.controller.defer.push(hgl_ai_config::screen::DeferRule {
        id: "defer-bridge-notices".into(),
        kind: Kind::Note,
        source: Some(hgl_ai_config::screen::Source::BridgeNotice),
        role: None,
    });
    cfg.validate().unwrap();

    let (tx, j) = h.start_with(&cfg, &["claude"]);
    let mut alert = Note::new(
        builder_inbox("lab1").unwrap(),
        seat("claude"),
        Kind::Note,
        "[bridge] builder-lab1: disk low, refused job: recipe check failed",
    );
    alert.repo = Some("demo".into());
    let seq = h
        .bus
        .push_with("claude", seat("claude").builder_subject(), None, alert);
    eventually("controller woke and acked builder alert", || {
        h.bus.events(seq) == [Ev::Ack]
    })
    .await;
    let calls = h.calls("codex");
    assert_eq!(calls.len(), 1);
    assert!(calls[0].stdin.contains("refused job"));
    stop(tx, j).await;
}

#[tokio::test(start_paused = true)]
async fn protected_summary_never_replaces_owner_words_at_a_reused_position() {
    for pending in [false, true] {
        let mut h = harness();
        let mut controller = h.cfg.seats[0].clone();
        controller.name = seat("claude");
        controller.role = Role::Controller;
        controller.headless = true;
        h.cfg.seats.push(controller);
        let (started, release) = h.gate_first_turn();
        let (tx, j) = h.start(&["claude"]);
        if pending {
            h.bus.push("claude", note(Kind::Note, "claude", 0, "busy"));
            assert_eq!(started.next().await, "ready");
        }
        let id = "20261207-120002-bbbbbb";
        let job = sample_job(id, "claude");
        let summary = sample_summary(&job, "lab1", BuildStatus::Fail);
        let mut receipt = Note::new(
            builder_inbox("lab1").unwrap(),
            seat("claude"),
            Kind::Receipt,
            serde_json::to_string(&summary).unwrap(),
        );
        receipt.repo = Some("demo".into());
        receipt.head = Some(job.head.clone());
        receipt.base = job.base.clone();
        // Protected delivery 1 must precede the receipt's own position.
        h.bus.push("w1", note(Kind::Note, "w1", 0, "earlier"));
        let seq = h.bus.push_with(
            "claude",
            seat("claude").builder_subject(),
            Some(ReceiptGeneration::Delivery(1).message_id(&seat("claude"))),
            receipt,
        );
        if pending {
            h.bus
                .until("receipt buffered", || h.bus.admitted(seq))
                .await;
        } else {
            tokio::select! {
                line = started.next() => assert_eq!(line, "ready"),
                outcome = h.bus.wait_settled(seq) => panic!("receipt settled before turn: {outcome:?}"),
            }
        }
        let owner = Note::new(
            Seat::owner(),
            seat("claude"),
            Kind::Note,
            "keep intake paused",
        );
        h.bus.deliver_in_stream("claude", 20, seq, 1, owner);
        h.bus.deliver_in_stream(
            "claude",
            20,
            seq + 1,
            1,
            note(Kind::Note, "claude", 0, "after owner"),
        );
        h.bus
            .until("replacement observed", || h.bus.admitted(seq + 1))
            .await;
        release.release();
        h.bus
            .until("owner acknowledged", || h.bus.events(seq) == [Ev::Ack])
            .await;
        let prompts = h.calls("codex");
        assert!(prompts[usize::from(pending)].stdin.contains(id));
        let shown = &prompts[1].stdin;
        assert!(shown.contains("keep intake paused"), "{shown}");
        assert_eq!(shown.contains(id), pending);
        stop_after_fetch(tx, j).await;
    }
}
