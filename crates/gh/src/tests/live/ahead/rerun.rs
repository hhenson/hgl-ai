//! Gate, placement and Land regressions on retained JetStream requests.
use super::*;

async fn publish_request(bus: &Bus, job: &BuildJob, msg: &str) -> u64 {
    let note = hgl_ai_build::request::note_to(
        settings().coord_seat,
        builder_inbox("parked").unwrap(),
        job,
    )
    .unwrap();
    job.check(&note).unwrap();
    bus.send_with_id(&note, msg).await.unwrap().seq
}

async fn gate_request(bus: &Bus, job: &BuildJob) -> u64 {
    let (notes, _) = bus
        .read_page(&[builder_inbox("parked").unwrap()], 1, 100)
        .await
        .unwrap();
    notes
        .into_iter()
        .find(|n| serde_json::from_str::<BuildJob>(&n.note.body).ok().as_ref() == Some(job))
        .unwrap()
        .seq
}

#[tokio::test]
async fn rerun_skips_only_unrepresentable_mac_aliases() {
    use hgl_ai_proto::build::{Platform, StepStatus, StepSummary, reply_seat, verdict_key};
    let t = Rig::manual(false).await;
    let bus = &t.r.b;
    let report = t.ask("7").await;
    let mut gate = t.jobs().await.remove(0);
    let mut run = t.run(&gate).await;
    let repo = "example-test-repo-name";
    let (_, recipe) = runs::recipe_put(bus, &GATE_RECIPE.replace("demo", repo), None)
        .await
        .unwrap();
    run.platform = Platform::Macos;
    run.tree = Some(report.positions[0].tree.clone());
    run.base_sha.clone_from(&gate.base);
    run.total_steps = Some(1);
    run.steps.push(StepSummary::new("check", StepStatus::Fail));
    run.recipe_rev = Some(recipe);
    gate.repo = repo.into();
    run.repo = repo.into();
    for (pr, name, len) in [(12, "macos", 64), (123, "mac", 65), (1234, "mac", 66)] {
        let alias = verdict_key(repo, pr, "macos", &gate.head, &t.main, recipe);
        assert_eq!(alias.len(), len);
        gate.issue = pr;
        gate.verdict = Some(name.into());
        gate.id = format!("20261214-111111-{pr:06x}");
        gate.reply_to = reply_seat(&gate.id).unwrap();
        run.issue = Some(pr);
        run.id.clone_from(&gate.id);
        run.status = BuildStatus::Fail;
        run.steps[0].status = StepStatus::Fail;
        let mut job = gate.clone();
        job.at_ready = false;
        job.verdict = None;
        job.id = format!("20261214-222222-{pr:06x}");
        job.reply_to = reply_seat(&job.id).unwrap();
        // A normal --issue dispatch checks placement even without a gate.
        assert!(
            !runs::rerun::needs_projection(bus, &job, run.platform)
                .await
                .unwrap()
        );
        assert!(
            runs::verdict_put_claimed(bus, &gate, &run, None, pr)
                .await
                .unwrap()
        );
        assert!(runs::run_put_claimed(bus, &run, &gate, pr).await.unwrap());
        run.id.clone_from(&job.id);
        run.status = BuildStatus::Pass;
        run.steps[0].status = StepStatus::Pass;
        assert!(
            runs::run_put_claimed(bus, &run, &job, pr + 1)
                .await
                .unwrap()
        );
        let hint = runs::rerun::key(repo, pr, &gate.id);
        assert_eq!(bus.verdict_get(&hint).await.unwrap().unwrap().value, job.id);
        let state =
            crate::builds::verdict_state(Some(bus), None, repo, pr, name, &gate.head, &t.main)
                .await
                .unwrap();
        assert!(matches!(state, VerdictState::Pass(raw) if raw.contains(&job.id)));
        let mut fx = Fixture::with_clone_url(repo, &t.git.url);
        fx.s.gates.entry(repo.into()).or_default().verdicts = vec![name.into()];
        fx.api.set(|r| {
            r.main.clone_from(&t.main);
            r.pull(pr, &gate.head);
        });
        fx.run(async {
            let forge = crate::forge::for_repo(&fx.gh, &fx.s, repo).unwrap();
            let ids = [job.id.clone(), gate.id.clone()].into_iter().collect();
            crate::land::citations::verify(&forge, &fx.s, bus, repo, pr, &gate.head, &ids)
                .await
                .unwrap();
        })
        .await;
    }
    t.r.stop().await;
}

enum Publication {
    BeforeFence,
    AfterFence,
    AfterEviction,
}

#[tokio::test]
async fn rerun_eviction_and_terminal_publication_preserve_the_only_pass() {
    for order in [
        Publication::BeforeFence,
        Publication::AfterFence,
        Publication::AfterEviction,
    ] {
        let t = Rig::manual(false).await;
        Box::pin(eviction_race(&t, order)).await;
        t.r.stop().await;
    }
}

async fn eviction_race(t: &Rig, order: Publication) {
    use hgl_ai_proto::build::{StepStatus, StepSummary, reply_seat, run_key};
    let bus = &t.r.b;
    let report = t.ask("7").await;
    let mut job = t.jobs().await.remove(0);
    let mut run = t.run(&job).await;
    run.tree = Some(report.positions[0].tree.clone());
    run.base_sha.clone_from(&job.base);
    run.total_steps = Some(1);
    run.steps.push(StepSummary::new("check", StepStatus::Fail));
    run.status = BuildStatus::Fail;
    assert!(
        runs::verdict_put_claimed(bus, &job, &run, None, 41)
            .await
            .unwrap()
    );
    assert!(runs::run_put_claimed(bus, &run, &job, 41).await.unwrap());
    let failed = job.id.clone();
    let hint = runs::rerun::key("demo", 7, &failed);
    job.at_ready = false;
    job.verdict = None;
    run.status = BuildStatus::Pass;
    run.steps[0].status = StepStatus::Pass;
    let candidate = |seq: u64| {
        let mut job = job.clone();
        job.id = format!("20261214-123456-{seq:06x}");
        job.reply_to = reply_seat(&job.id).unwrap();
        let mut run = run.clone();
        run.id.clone_from(&job.id);
        (job, run)
    };
    // Hold the oldest publisher at its terminal CAS. Cover both an
    // absent run and a previously published progress row.
    let (first, pass) = candidate(42);
    if matches!(order, Publication::AfterEviction) {
        let mut progress = pass.clone();
        progress.status = BuildStatus::Running;
        runs::run_put(bus, &progress).await.unwrap();
    }
    let key = run_key(&first.id);
    let publish = bus.pause_write_fixture(&key, 0);
    let oldest = runs::run_put_claimed(bus, &pass, &first, 42);
    tokio::pin!(oldest);
    tokio::select! {
        _ = publish.wait() => {}
        result = &mut oldest => panic!("missed first terminal CAS: {result:?}"),
    }
    for seq in 43..=49 {
        let (job, run) = candidate(seq);
        let pause = bus.pause_write_fixture(&run_key(&job.id), 0);
        tokio::select! {
            _ = pause.wait() => {}
            result = runs::run_put_claimed(bus, &run, &job, seq) => panic!("missed pending CAS: {result:?}"),
        }
    }
    let (ninth, pending) = candidate(50);
    let read = bus.pause_write_fixture(&format!("after-read:{key}"), 0);
    let compact = runs::run_put_claimed(bus, &pending, &ninth, 50);
    tokio::pin!(compact);
    tokio::select! {
        _ = read.wait() => {}
        result = &mut compact => panic!("missed compaction read: {result:?}"),
    }
    let visible = async || {
        let ids = bus.verdict_get(&hint).await.unwrap().unwrap().value;
        assert_eq!(ids.split_whitespace().count(), 8);
        assert!(
            matches!(t.gate(&t.main, 7).await, VerdictState::Pass(raw)
                if raw.contains(&first.id) && raw.contains(&failed)),
            "{ids}"
        );
        let ask = format!(
            "Land: demo#7 head {}\nBuilds: {} {}\nEarlier failure {failed}",
            t.r.head, t.r.name, first.id
        );
        verify_ask(&t.queue_forge(false), bus, 7, &t.r.head, ask)
            .await
            .unwrap()
            .unwrap();
    };
    // Also exercise a publisher retry after the run fence while the
    // original index still contains its ID. Refreshing that reservation
    // must invalidate the outstanding eviction.
    let resume = if matches!(order, Publication::AfterFence) {
        let (arrived, resume) = bus.pause_delete_reply_fixture(&key);
        tokio::select! {
            _ = async { read.wait().await; arrived.await.unwrap(); } => {}
            result = &mut compact => panic!("missed run fence: {result:?}"),
        }
        Some(resume)
    } else {
        None
    };
    if !matches!(order, Publication::AfterEviction) {
        let (_, result) = tokio::join!(publish.wait(), &mut oldest);
        assert!(result.unwrap());
        visible().await;
    }
    // Interrupt the ninth publisher after it has changed the index.
    let stop = bus.pause_write_fixture(&run_key(&ninth.id), 0);
    tokio::select! {
        _ = async {
            if let Some(resume) = resume {
                resume.send(()).unwrap();
            } else {
                read.wait().await;
            }
            stop.wait().await;
        } => {}
        result = &mut compact => panic!("missed ninth terminal CAS: {result:?}"),
    }
    if matches!(order, Publication::AfterEviction) {
        let (_, result) = tokio::join!(publish.wait(), &mut oldest);
        assert!(result.unwrap());
    }
    runs::trim(bus, 0).await.unwrap();
    visible().await;
}

#[tokio::test]
async fn rerun_compaction_keeps_citations_and_the_winner_during_interrupted_publication() {
    use hgl_ai_proto::build::{StepStatus, StepSummary, reply_seat, run_key};
    let t = Rig::manual(false).await;
    let bus = &t.r.b;
    let report = t.ask("7").await;
    let mut job = t.jobs().await.remove(0);
    let mut run = t.run(&job).await;
    run.tree = Some(report.positions[0].tree.clone());
    run.base_sha.clone_from(&job.base);
    run.total_steps = Some(1);
    run.steps.push(StepSummary::new("check", StepStatus::Fail));
    run.status = BuildStatus::Fail;
    assert!(
        runs::verdict_put_claimed(bus, &job, &run, None, 41)
            .await
            .unwrap()
    );
    assert!(runs::run_put_claimed(bus, &run, &job, 41).await.unwrap());
    let failed = job.id.clone();
    let hint = runs::rerun::key("demo", 7, &failed);
    job.at_ready = false;
    job.verdict = None;
    run.status = BuildStatus::Pass;
    run.steps[0].status = StepStatus::Pass;
    let id = |seq: u64| format!("20261214-123456-{seq:06x}");
    for seq in 42..=60 {
        job.id = id(seq);
        job.reply_to = reply_seat(&job.id).unwrap();
        run.id.clone_from(&job.id);
        if seq <= 43 {
            assert!(runs::run_put_claimed(bus, &run, &job, seq).await.unwrap());
        } else {
            let pause = bus.pause_write_fixture(&run_key(&job.id), 0);
            tokio::select! {
                _ = pause.wait() => {}
                result = runs::run_put_claimed(bus, &run, &job, seq) => panic!("missed run CAS: {result:?}"),
            }
        }
    }
    let value = bus.verdict_get(&hint).await.unwrap().unwrap().value;
    assert!(value.split_whitespace().count() <= 8, "{value}");
    assert!(!value.contains(&id(42)));
    runs::trim(bus, 0).await.unwrap();
    assert!(matches!(t.gate(&t.main, 7).await, VerdictState::Pass(raw) if raw.contains(&id(43))));
    let fx = t.queue_forge(false);
    let ask = format!(
        "Land: demo#7 head {}\nBuilds: {} {}\nEarlier failure {failed}",
        t.r.head,
        t.r.name,
        id(42)
    );
    verify_ask(&fx, bus, 7, &t.r.head, ask.clone())
        .await
        .unwrap()
        .unwrap();
    assert!(runs::run_put_claimed(bus, &run, &job, 60).await.unwrap());
    assert!(matches!(t.gate(&t.main, 7).await, VerdictState::Pass(raw) if raw.contains(&job.id)));
    // Land needs the winner (60) and the cited run (42), never the other
    // candidates. Trap a read of the previous winner, still in the index.
    let reader = crate::live_tests::bus(&t.r.h).await;
    let pause = reader.pause_write_fixture(&format!("before-read:{}", run_key(&id(43))), 0);
    tokio::select! {
        _ = pause.wait() => panic!("read an uncited older candidate"),
        result = verify_ask(&fx, &reader, 7, &t.r.head, ask.clone()) => { result.unwrap().unwrap(); }
    }
    // The reverse link alone must never authorize a compacted citation.
    let key = run_key(&id(42));
    let mut row: Value =
        serde_json::from_slice(&bus.build_get(&key).await.unwrap().unwrap().value).unwrap();
    row["completion"]["digest"] = json!("0".repeat(64));
    bus.build_put(&key, &serde_json::to_vec(&row).unwrap())
        .await
        .unwrap();
    assert!(verify_ask(&fx, bus, 7, &t.r.head, ask).await.is_err());
    bus.verdict_del(&hint).await.unwrap();
    runs::trim(bus, 0).await.unwrap();
    assert!(runs::run_get(bus, &id(42)).await.unwrap().is_none());
    t.r.stop().await;
}

#[tokio::test]
async fn rerun_prefers_the_targets_reusable_pass_before_shared_failure() {
    use hgl_ai_proto::build::reply_seat;
    let t = Rig::manual(false).await;
    let bus = &t.r.b;
    let report = t.ask("7").await;
    let mut job = t.jobs().await.remove(0);
    let mut run = t.run(&job).await;
    run.tree = Some(report.positions[0].tree.clone());
    run.status = BuildStatus::Fail;
    run.base_sha.clone_from(&job.base);
    assert!(runs::verdict_put(bus, &job, &run, None).await.unwrap());
    assert!(matches!(
        crate::builds::verdict_state(Some(bus), None, "demo", 8, t.r.name, &t.r.head, &t.main)
            .await
            .unwrap(),
        VerdictState::Fail(_)
    ));
    let fx = t.queue_forge(false);
    fx.api
        .set(|r| r.pulls.get_mut(&8).unwrap().head.clone_from(&t.r.head));
    job.issue = 8;
    job.base = Some(t.b.clone());
    job.id = "20261214-120000-0abcde".into();
    job.reply_to = reply_seat(&job.id).unwrap();
    run.id.clone_from(&job.id);
    run.issue = Some(8);
    run.base.clone_from(&job.base);
    run.base_sha.clone_from(&job.base);
    run.status = BuildStatus::Pass;
    assert!(runs::verdict_put(bus, &job, &run, None).await.unwrap());
    runs::run_put(bus, &run).await.unwrap();
    let state = fx
        .run(crate::builds::gate(
            &fx.gh,
            &fx.s,
            bus,
            &controller_builds(),
            "demo",
            8,
            None,
        ))
        .await
        .unwrap()
        .2
        .remove(0)
        .1;
    assert!(matches!(state, VerdictState::Pass(raw) if raw.contains(&job.id)));
    let ask = format!(
        "Land: demo#8 head {}\nBuilds: {} {}\n",
        t.r.head, t.r.name, job.id
    );
    verify_ask(&fx, bus, 8, &t.r.head, ask)
        .await
        .unwrap()
        .unwrap();
    t.r.stop().await;
}

#[tokio::test]
async fn rerun_reoffered_after_the_failure_counts_by_delivery() {
    use hgl_ai_proto::build::{StepStatus, StepSummary, move_key, reply_seat};
    let t = Rig::manual(false).await;
    let bus = &t.r.b;
    let report = t.ask("7").await;
    let mut gate = t.jobs().await.remove(0);
    let mut run = t.run(&gate).await;
    run.tree = Some(report.positions[0].tree.clone());
    run.base_sha.clone_from(&gate.base);
    run.total_steps = Some(1);
    run.steps.push(StepSummary::new("check", StepStatus::Pass));
    let mut job = gate.clone();
    job.verdict = None;
    job.at_ready = false;
    job.recipe_rev = run.recipe_rev;
    job.id = "20261214-130000-0abcde".into();
    job.reply_to = reply_seat(&job.id).unwrap();
    let first = publish_request(bus, &job, &format!("auto-build-{}", job.id)).await;
    gate.id = "20261214-130001-0abcde".into();
    gate.reply_to = reply_seat(&gate.id).unwrap();
    let seq = publish_request(bus, &gate, &format!("train-build-{}", gate.id)).await;
    run.id.clone_from(&gate.id);
    run.status = BuildStatus::Fail;
    assert!(
        runs::verdict_put_claimed(bus, &gate, &run, None, seq)
            .await
            .unwrap()
    );
    assert!(runs::run_put_claimed(bus, &run, &gate, seq).await.unwrap());
    let hint = runs::rerun::key("demo", 7, &gate.id);
    run.id.clone_from(&job.id);
    run.status = BuildStatus::Pass;
    let delivery = publish_request(bus, &job, &format!("reoffer-{}-{first}", job.id)).await;
    assert!(first < seq && seq < delivery);
    for early in [first, seq] {
        assert!(
            runs::rerun::failures(bus, &job, run.platform, t.r.rev().await, Some(early))
                .await
                .unwrap()
                .is_empty()
        );
    }
    let movement = json!({"through":first,"job":job,"from":"source","to":run.host});
    bus.state_put(&move_key(&job.id), &movement.to_string())
        .await
        .unwrap();
    let failed = runs::rerun::failures(bus, &job, run.platform, t.r.rev().await, Some(delivery))
        .await
        .unwrap();
    assert_eq!(failed.len(), 1);
    assert!(
        runs::run_put_claimed(bus, &run, &job, delivery)
            .await
            .unwrap()
    );
    assert_eq!(bus.verdict_get(&hint).await.unwrap().unwrap().value, job.id);
    assert!(
        matches!(t.gate(&t.main,7).await,VerdictState::Pass(raw) if raw.contains(&gate.id) && raw.contains(&job.id))
    );
    let ask = format!(
        "Land: demo#7 head {}\nBuilds: {} {}\n",
        t.r.head, t.r.name, job.id
    );
    verify_ask(&t.queue_forge(false), bus, 7, &t.r.head, ask)
        .await
        .unwrap()
        .unwrap();
    t.r.stop().await;
}

#[tokio::test]
async fn rerun_allows_a_supplemental_cold_comparison_but_requires_the_warm_replacement() {
    use hgl_ai_proto::build::{COLD_BUILD_VERSION, StepStatus, StepSummary, reply_seat};
    let t = Rig::manual(false).await;
    let bus = &t.r.b;
    let report = t.ask("7").await;
    let gate = t.jobs().await.remove(0);
    let mut run = t.run(&gate).await;
    run.tree = Some(report.positions[0].tree.clone());
    run.base_sha.clone_from(&gate.base);
    run.total_steps = Some(1);
    run.steps.push(StepSummary::new("check", StepStatus::Fail));
    run.status = BuildStatus::Fail;
    assert!(
        runs::verdict_put_claimed(bus, &gate, &run, None, 41)
            .await
            .unwrap()
    );
    assert!(runs::run_put_claimed(bus, &run, &gate, 41).await.unwrap());

    let mut retry = gate.clone();
    retry.verdict = None;
    retry.at_ready = false;
    retry.id = "20261215-123400-00002a".into();
    retry.reply_to = reply_seat(&retry.id).unwrap();
    run.id.clone_from(&retry.id);
    run.status = BuildStatus::Pass;
    run.steps[0].status = StepStatus::Pass;
    assert!(runs::run_put_claimed(bus, &run, &retry, 42).await.unwrap());

    let mut cold = gate.clone();
    cold.v = COLD_BUILD_VERSION;
    cold.cold = true;
    cold.at_ready = false;
    cold.id = "20261215-123401-00002b".into();
    cold.reply_to = reply_seat(&cold.id).unwrap();
    run.id.clone_from(&cold.id);
    assert!(
        runs::verdict_put_claimed(bus, &cold, &run, None, 43)
            .await
            .unwrap()
    );
    assert!(runs::run_put_claimed(bus, &run, &cold, 43).await.unwrap());

    let fx = t.queue_forge(false);
    let ask = |required: &str, extra: &str| {
        format!(
            "Land: demo#7 head {}\nBuilds: {} {required}\n{extra}",
            t.r.head, t.r.name
        )
    };
    for body in [
        ask(&retry.id, &format!("Cold comparison {}", cold.id)),
        ask(&format!("{} {}", retry.id, cold.id), ""),
    ] {
        let verified = verify_ask(&fx, bus, 7, &t.r.head, body)
            .await
            .unwrap()
            .unwrap();
        for id in [&gate.id, &retry.id, &cold.id] {
            assert!(verified.text().contains(id));
        }
    }
    for extra in ["", &format!("Rerun {}", retry.id)] {
        let err = verify_ask(&fx, bus, 7, &t.r.head, ask(&cold.id, extra))
            .await
            .unwrap_err();
        assert!(
            err.to_string().contains("missing gate verdict citations"),
            "{err}"
        );
    }
    t.r.stop().await;
}

#[tokio::test]
async fn rerun_at_or_below_the_failure_delivery_cannot_clear_it() {
    use hgl_ai_proto::build::{StepStatus, StepSummary, move_key, reply_seat, run_key};
    let t = Rig::manual(false).await;
    let bus = &t.r.b;
    let report = t.ask("7").await;
    let gate = t.jobs().await.remove(0);
    let mut run = t.run(&gate).await;
    run.tree = Some(report.positions[0].tree.clone());
    run.base_sha.clone_from(&gate.base);
    run.total_steps = Some(1);
    run.steps.push(StepSummary::new("check", StepStatus::Fail));
    run.status = BuildStatus::Fail;
    assert!(
        runs::verdict_put_claimed(bus, &gate, &run, None, 41)
            .await
            .unwrap()
    );
    assert!(runs::run_put_claimed(bus, &run, &gate, 41).await.unwrap());
    let hint = runs::rerun::key("demo", 7, &gate.id);
    let fx = t.queue_forge(false);
    run.status = BuildStatus::Pass;
    run.steps[0].status = StepStatus::Pass;
    let mut job = gate.clone();
    job.verdict = None;
    job.at_ready = false;
    job.recipe_rev = run.recipe_rev;
    job.id = "20261214-130000-000028".into();
    job.reply_to = reply_seat(&job.id).unwrap();
    run.id.clone_from(&job.id);
    // A fabricated earlier gate origin cannot make this completion later.
    let moved = json!({"through":39,"original":1,"job":gate,"from":"source","to":run.host});
    bus.state_put(&move_key(&gate.id), &moved.to_string())
        .await
        .unwrap();
    // Only one job can own completion.41. Check equality at selection.
    for delivery in [40, 41] {
        assert!(
            runs::rerun::failures(bus, &job, run.platform, t.r.rev().await, Some(delivery))
                .await
                .unwrap()
                .is_empty()
        );
    }
    // Both protected completions exist. Only their order rules out this pass.
    assert!(runs::run_put_claimed(bus, &run, &job, 40).await.unwrap());
    assert!(bus.verdict_get(&hint).await.unwrap().is_none());
    // Even with a stale hint, the protected completion decides the order.
    bus.verdict_put(&hint, &job.id).await.unwrap();
    let ask = format!(
        "Land: demo#7 head {}\nBuilds: {} {}\n",
        t.r.head, t.r.name, job.id
    );
    assert!(matches!(t.gate(&t.main, 7).await, VerdictState::Fail(_)));
    assert!(
        verify_ask(&fx, bus, 7, &t.r.head, ask.clone())
            .await
            .is_err()
    );
    let key = run_key(&job.id);
    let mut row: Value =
        serde_json::from_slice(&bus.build_get(&key).await.unwrap().unwrap().value).unwrap();
    row["completion"]["delivery"] = json!(65);
    bus.build_put(&key, &serde_json::to_vec(&row).unwrap())
        .await
        .unwrap();
    assert!(matches!(t.gate(&t.main, 7).await, VerdictState::Fail(_)));
    assert!(verify_ask(&fx, bus, 7, &t.r.head, ask).await.is_err());
    t.r.stop().await;
}

#[tokio::test]
async fn rerun_rejects_an_unauthenticated_legacy_failure_delivery() {
    use hgl_ai_proto::build::{StepStatus, StepSummary, reply_seat};
    let t = Rig::manual(false).await;
    let bus = &t.r.b;
    let report = t.ask("7").await;
    let gate = t.jobs().await.remove(0);
    let mut failed = t.run(&gate).await;
    failed.tree = Some(report.positions[0].tree.clone());
    failed.base_sha.clone_from(&gate.base);
    failed.total_steps = Some(1);
    failed
        .steps
        .push(StepSummary::new("check", StepStatus::Fail));
    failed.status = BuildStatus::Fail;
    assert!(
        runs::verdict_put_claimed(bus, &gate, &failed, None, 41)
            .await
            .unwrap()
    );
    assert!(
        runs::run_put_claimed(bus, &failed, &gate, 41)
            .await
            .unwrap()
    );

    // A role-account seat can write the legacy verdict. Make the pass at 40
    // look later than the gate by changing only the failed delivery.
    let key = t.r.key(&gate.head, &t.main).await;
    let raw = bus.verdict_get(&key).await.unwrap().unwrap().value;
    let forged = raw.replace("@41 ", "@39 ");
    assert_ne!(raw, forged);
    bus.verdict_del(&key).await.unwrap();
    bus.state_put(&key, &forged).await.unwrap();
    let mut job = gate.clone();
    job.verdict = None;
    job.at_ready = false;
    job.recipe_rev = failed.recipe_rev;
    job.id = "20261214-130000-0abcde".into();
    job.reply_to = reply_seat(&job.id).unwrap();
    let mut pass = failed.clone();
    pass.id.clone_from(&job.id);
    pass.status = BuildStatus::Pass;
    pass.steps[0].status = StepStatus::Pass;
    let hint = runs::rerun::key("demo", 7, &gate.id);
    let fx = t.queue_forge(false);
    let ask = format!(
        "Land: demo#7 head {}\nBuilds: {} {}\n",
        t.r.head, t.r.name, job.id
    );
    for mirrored in [false, true] {
        if mirrored {
            // A real completion for another gate at 39 cannot authenticate
            // the copied value either.
            let mut other = gate.clone();
            other.issue = 8;
            other.id = "20261214-125959-0abcde".into();
            other.reply_to = reply_seat(&other.id).unwrap();
            let mut unrelated = failed.clone();
            unrelated.issue = Some(8);
            unrelated.id.clone_from(&other.id);
            assert!(
                runs::run_put_claimed(bus, &unrelated, &other, 39)
                    .await
                    .unwrap()
            );
            assert!(
                !runs::verdict_put_claimed(bus, &gate, &failed, None, 41)
                    .await
                    .unwrap()
            );
            assert_eq!(bus.verdict_get(&key).await.unwrap().unwrap().value, forged);
        }
        assert_eq!(
            runs::read_recorded(bus, &key, &gate.head, &t.main)
                .await
                .unwrap()
                .0,
            forged
        );
        assert!(
            runs::rerun::failures(bus, &job, pass.platform, t.r.rev().await, Some(40))
                .await
                .unwrap()
                .is_empty()
        );
        if !mirrored {
            assert!(runs::run_put_claimed(bus, &pass, &job, 40).await.unwrap());
            assert!(bus.verdict_get(&hint).await.unwrap().is_none());
            // Force a stale index so readers must independently reject it.
            bus.verdict_put(&hint, &job.id).await.unwrap();
        }
        assert!(matches!(t.gate(&t.main, 7).await, VerdictState::Fail(_)));
        assert!(
            verify_ask(&fx, bus, 7, &t.r.head, ask.clone())
                .await
                .is_err()
        );
    }
    t.r.stop().await;
}

#[tokio::test]
async fn rerun_cannot_skip_a_step_that_failed_without_a_path_comparison() {
    use hgl_ai_proto::build::{StepSelection, StepStatus, StepSummary, reply_seat};

    let t = Rig::manual(false).await;
    let bus = &t.r.b;
    let recipe = format!(
        "{GATE_RECIPE}
[[step]]
name = 'docs'
paths = ['docs/**']
run = 'true'
"
    );
    runs::recipe_put(bus, &recipe, None).await.unwrap();
    let report = t.ask("7").await;
    let mut job = t.jobs().await.remove(0);
    let mut run = t.run(&job).await;
    run.tree = Some(report.positions[0].tree.clone());
    run.base_sha.clone_from(&job.base);
    run.status = BuildStatus::Fail;
    run.total_steps = Some(2);
    run.steps.push(StepSummary::new("check", StepStatus::Pass));
    let mut docs = StepSummary::new("docs", StepStatus::Fail);
    docs.selection = Some(StepSelection::Unavailable);
    run.steps.push(docs);
    let seq = gate_request(bus, &job).await;
    assert!(
        runs::verdict_put_claimed(bus, &job, &run, None, seq)
            .await
            .unwrap()
    );
    assert!(runs::run_put_claimed(bus, &run, &job, seq).await.unwrap());
    let hint = runs::rerun::key("demo", 7, &job.id);

    job.verdict = None;
    job.at_ready = false;
    job.recipe_rev = run.recipe_rev;
    job.id = "20261214-134615-cfc8ae".into();
    job.reply_to = reply_seat(&job.id).unwrap();
    run.id.clone_from(&job.id);
    run.status = BuildStatus::Pass;
    run.steps[1].status = StepStatus::Skipped;
    run.steps[1].selection = Some(StepSelection::Unrelated);
    let delivery = publish_request(bus, &job, &format!("auto-build-{}", job.id)).await;
    assert!(
        runs::run_put_claimed(bus, &run, &job, delivery)
            .await
            .unwrap()
    );
    assert!(bus.verdict_get(&hint).await.unwrap().is_none());
    // Even a valid candidate ID cannot substitute for coverage.
    bus.verdict_put(&hint, &job.id).await.unwrap();
    assert!(matches!(t.gate(&t.main, 7).await, VerdictState::Fail(_)));
    t.r.stop().await;
}

#[tokio::test]
async fn a_complete_rerun_supersedes_only_its_failed_gate() {
    use crate::land::check::{Status, check};
    use hgl_ai_proto::build::{
        COLD_BUILD_VERSION, StepSelection, StepStatus, StepSummary, TriggerSkip, reply_seat,
    };

    let t = Rig::manual(false).await;
    let recipe = format!(
        "{GATE_RECIPE}
[[step]]
name = 'docs'
paths = ['docs/**']
run = 'true'
[[step]]
name = 'package'
on = ['main']
run = 'true'
"
    );
    runs::recipe_put(&t.r.b, &recipe, None).await.unwrap();
    let report = t.ask("7").await;
    let bus = &t.r.b;
    let mut job = t.jobs().await.remove(0);
    let mut run = t.run(&job).await;
    run.tree = Some(report.positions[0].tree.clone());
    run.base_sha.clone_from(&job.base);
    run.status = BuildStatus::Fail;
    run.total_steps = Some(3);
    run.steps.push(StepSummary::new("check", StepStatus::Fail));
    let mut docs = StepSummary::new("docs", StepStatus::Skipped);
    docs.selection = Some(StepSelection::Unrelated);
    let mut package = StepSummary::new("package", StepStatus::Skipped);
    package.trigger_skip = Some(TriggerSkip::MainOnly);
    run.steps.extend([docs, package]);
    let gate_seq = gate_request(bus, &job).await;
    assert!(
        runs::verdict_put_claimed(bus, &job, &run, None, gate_seq)
            .await
            .unwrap()
    );
    assert!(
        runs::run_put_claimed(bus, &run, &job, gate_seq)
            .await
            .unwrap()
    );
    let failed = job.id.clone();
    runs::trim(bus, 0).await.unwrap();
    assert!(runs::run_get(bus, &failed).await.unwrap().is_none());
    // A newer final legacy mirror must not change the failure being retried.
    let key = t.r.key(&job.head, &t.main).await;
    let raw = bus.verdict_get(&key).await.unwrap().unwrap().value;
    bus.state_put(&key, &raw.replace(&failed, "20261214-120000-000abc"))
        .await
        .unwrap();
    let mut fx = t.queue_forge(false);
    let other = second_platform(&mut fx.s, Rig::idle_builder(&t.r).await);
    fx.s.gates.get_mut("demo").unwrap().verdicts.reverse();
    let mut peer = job.clone();
    peer.verdict = Some(other.platform.to_string());
    peer.id = "20261214-121253-dd178f".into();
    peer.reply_to = reply_seat(&peer.id).unwrap();
    let mut passed = run.clone();
    passed.id.clone_from(&peer.id);
    passed.host = other.label;
    passed.platform = other.platform;
    passed.status = BuildStatus::Pass;
    passed.steps[0].status = StepStatus::Pass;
    runs::verdict_put(bus, &peer, &passed, None).await.unwrap();
    runs::run_put(bus, &passed).await.unwrap();
    let peer_key = peer.verdict_key(t.r.rev().await).unwrap();
    let raw = bus.verdict_get(&peer_key).await.unwrap().unwrap().value;
    bus.verdict_put(&peer_key, &format!("{raw} {}", "skipped ".repeat(80)))
        .await
        .unwrap();
    let gate_line = async || {
        fx.run(async {
            let forge = crate::forge::for_repo(&fx.gh, &fx.s, "demo").unwrap();
            Box::pin(check(&forge, &fx.s, bus, "demo", 7, Some(&t.r.head)))
                .await
                .unwrap()
                .lines
                .remove(4)
        })
        .await
    };
    let line = gate_line().await;
    assert_eq!(line.status, Status::Fails, "{line:?}");
    assert!(line.record.contains(&failed));

    // Ordinary cold build run, with no right to overwrite the gate key.
    job.verdict = None;
    job.at_ready = false;
    job.cold = true;
    job.v = COLD_BUILD_VERSION;
    job.recipe_rev = run.recipe_rev;
    job.id = "20261214-124615-cfc8ae".into();
    job.reply_to = reply_seat(&job.id).unwrap();
    run.id.clone_from(&job.id);
    run.status = BuildStatus::Pass;
    run.steps[0].status = StepStatus::Pass;
    let hint = runs::rerun::key("demo", 7, &failed);
    for (i, case) in [
        "head",
        "base",
        "resolved base",
        "tree",
        "recipe",
        "platform",
        "steps",
        "omitted",
        "narrowed",
        "skipped",
    ]
    .iter()
    .enumerate()
    {
        let mut other = job.clone();
        let mut result = run.clone();
        other.id = format!("20261214-130000-{i:06x}");
        other.reply_to = reply_seat(&other.id).unwrap();
        result.id.clone_from(&other.id);

        match *case {
            "head" => {
                other.head.clone_from(&t.b);
                result.head = Some(t.b.clone());
            }
            "base" => {
                other.base = Some(t.b.clone());
                result.base.clone_from(&other.base);
                result.base_sha.clone_from(&other.base);
            }
            "resolved base" => result.base_sha = Some(t.b.clone()),
            "tree" => result.tree = Some("f".repeat(40)),
            "recipe" => {
                other.recipe_rev = Some(123456);
                result.recipe_rev = other.recipe_rev;
            }
            "platform" => result.platform = hgl_ai_proto::build::Platform::Windows,
            "steps" => other.steps = Some(vec!["check".into()]),
            "omitted" => result.steps.clear(),
            "narrowed" => result.steps[0].changed_paths = Some(12),
            "skipped" => result.steps[0].status = StepStatus::Skipped,
            _ => unreachable!(),
        }
        let seq = gate_seq + 1 + i as u64;
        assert!(
            runs::run_put_claimed(bus, &result, &other, seq)
                .await
                .unwrap()
        );
        assert!(bus.verdict_get(&hint).await.unwrap().is_none(), "{case}");
        // Even a stale index must never substitute for checking the completion.
        bus.verdict_put(&hint, &other.id).await.unwrap();
        assert!(
            matches!(
                t.r.state(None, &t.r.head, &t.main).await,
                VerdictState::Fail(_)
            ),
            "{case}"
        );
        bus.verdict_del(&hint).await.unwrap();
    }
    let ask = format!(
        "Land: demo#7 head {}\nBuilds: {} {}, {} {}\n",
        t.r.head, t.r.name, job.id, passed.platform, peer.id
    );
    runs::run_put(bus, &run).await.unwrap();
    // The delivery and completion remain sufficient without retained notes.
    let seq = gate_seq + 20;
    bus.verdict_put(&hint, &run.id).await.unwrap();
    assert!(matches!(t.gate(&t.main, 7).await, VerdictState::Fail(_)));
    assert!(
        verify_ask(&fx, bus, 7, &t.r.head, ask.clone())
            .await
            .is_err()
    );
    bus.verdict_del(&hint).await.unwrap();
    assert!(runs::run_put_claimed(bus, &run, &job, seq).await.unwrap());
    let state = t.gate(&t.main, 7).await;
    assert!(
        matches!(&state, VerdictState::Pass(raw) if raw.contains(&failed) && raw.contains(&job.id)),
        "{state:?}"
    );
    let line = gate_line().await;
    assert_eq!(line.status, Status::Holds, "{line:?}");
    assert!(line.record.contains(&failed) && line.record.contains(&job.id));
    let verified = verify_ask(&fx, bus, 7, &t.r.head, ask.clone())
        .await
        .unwrap()
        .unwrap();
    assert!(verified.text().contains(&failed) && verified.text().contains(&job.id));
    verify_ask(
        &fx,
        bus,
        7,
        &t.r.head,
        format!("{ask}Earlier failure {failed}"),
    )
    .await
    .unwrap()
    .unwrap();
    // A newer publisher stalls before committing its run, then completes.
    let mut next = job.clone();
    next.id = "20261214-144615-cfc8ae".into();
    next.reply_to = reply_seat(&next.id).unwrap();
    let mut second = run.clone();
    second.id.clone_from(&next.id);
    let next_seq = seq + 1;
    let first = bus.verdict_get(&hint).await.unwrap().unwrap().value;
    bus.verdict_put(&hint, &format!("{first} {}", next.id))
        .await
        .unwrap();
    assert!(matches!(t.gate(&t.main,7).await,VerdictState::Pass(raw) if raw.contains(&job.id)));
    bus.verdict_put(&hint, &first).await.unwrap();
    assert!(
        runs::run_put_claimed(bus, &second, &next, next_seq)
            .await
            .unwrap()
    );
    assert!(matches!(t.gate(&t.main,7).await,VerdictState::Pass(raw) if raw.contains(&next.id)));
    verify_ask(&fx, bus, 7, &t.r.head, ask.clone())
        .await
        .unwrap()
        .unwrap();

    // PR 8 shares the dispatch of 7. Keep both winners through normal run trim.
    let shared = t.queue_forge(false);
    shared
        .api
        .set(|r| r.pulls.get_mut(&8).unwrap().head.clone_from(&t.r.head));
    let shared_ask = format!(
        "Land: demo#8 head {}\nBuilds: {} {}\nEarlier failure {failed}",
        t.r.head, t.r.name, job.id
    );
    runs::trim(bus, 0).await.unwrap();
    assert!(matches!(t.gate(&t.main,7).await,VerdictState::Pass(raw) if raw.contains(&next.id)));
    verify_ask(&shared, bus, 8, &t.r.head, shared_ask)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        t.jobs()
            .await
            .iter()
            .filter(|j| j.verdict.is_some())
            .count(),
        1
    );
    t.r.stop().await;
}

#[tokio::test]
async fn rerun_requires_projection_support_on_reoffer_and_sleep_recovery() {
    use hgl_ai_build::request;
    use hgl_ai_bus::power::ActiveBuild;
    use hgl_ai_proto::build::reply_seat;
    let t = Rig::manual(false).await;
    let bus = &t.r.b;
    let report = t.ask("7 8").await;
    let mut job = t.jobs().await.remove(1);
    let mut run = t.run(&job).await;
    run.status = BuildStatus::Fail;
    run.base_sha.clone_from(&job.base);
    run.tree = Some(report.positions[1].tree.clone());
    let seq = gate_request(bus, &job).await;
    assert!(
        runs::verdict_put_claimed(bus, &job, &run, None, seq)
            .await
            .unwrap()
    );
    assert!(runs::run_put_claimed(bus, &run, &job, seq).await.unwrap());
    assert!(!job.train_base.is_empty());
    job.train_base.clear();
    job.at_ready = false;
    job.verdict = None;
    job.recipe_rev = run.recipe_rev;
    job.id = "20261214-115959-0aaaaa".into();
    job.reply_to = reply_seat(&job.id).unwrap();
    let seq = publish_request(bus, &job, &format!("auto-build-{}", job.id)).await;
    let mut old = Rig::idle_builder(&t.r).await;
    old.busy = old.slots;
    let mut peer = old.clone();
    peer.label = "peer".into();
    peer.inbox = builder_inbox(&peer.label).unwrap();
    peer.busy = 0;
    peer.projected_bases = false;
    bus.builder_put(&peer).await.unwrap();
    let source = request::load(bus, old.clone()).await.unwrap();
    let q = source.queued.iter().find(|q| q.seq == seq).unwrap();
    assert!(
        !crate::power::reoffer::commit(bus, &source, q, &peer, 0)
            .await
            .unwrap()
    );
    let movement = crate::power::prepare_handoff(bus, &old, &ActiveBuild { seq, job })
        .await
        .unwrap()
        .unwrap();
    assert!(movement.to.is_none());
    t.r.stop().await;
}

#[tokio::test]
async fn rerun_recovers_the_gates_projection_and_matches_both_mac_aliases() {
    use hgl_ai_proto::build::{Platform, reply_seat};
    let t = Rig::manual(false).await;
    let bus = &t.r.b;
    let report = t.ask("7 8").await;
    let mut job = t.jobs().await.remove(1);
    let mut run = t.run(&job).await;
    run.status = BuildStatus::Fail;
    run.base_sha.clone_from(&job.base);
    run.tree = Some(report.positions[1].tree.clone());
    run.platform = Platform::Macos;
    let parts = job.train_base.clone();
    assert!(!parts.is_empty());
    let mut gates = Vec::new();
    for (seq, name) in [(41, "macos"), (42, "mac")] {
        job.verdict = Some(name.into());
        job.id = format!("20261214-110000-{seq:06x}");
        job.reply_to = reply_seat(&job.id).unwrap();
        let root = publish_request(bus, &job, &format!("train-build-{}", job.id)).await;
        gates.push((job.clone(), root));
    }
    job.train_base.clear();
    job.at_ready = false;
    job.verdict = None;
    job.id = "20261214-115959-cfc8ae".into();
    job.reply_to = reply_seat(&job.id).unwrap();
    let note = hgl_ai_build::request::note_to(
        settings().coord_seat,
        builder_inbox("parked").unwrap(),
        &job,
    )
    .unwrap();
    let first = bus.send(&note).await.unwrap().seq;
    let seq = publish_request(bus, &job, &format!("sleep-build-{first}")).await;
    // Both requests moved. The gates were requested first but delivered last.
    for (gate, root) in &gates {
        let delivery = publish_request(bus, gate, &format!("reoffer-{}-{root}", gate.id)).await;
        run.id.clone_from(&gate.id);
        assert!(
            runs::verdict_put_claimed(bus, gate, &run, None, delivery)
                .await
                .unwrap()
        );
        assert!(
            runs::run_put_claimed(bus, &run, gate, delivery)
                .await
                .unwrap()
        );
    }
    assert!(
        runs::rerun::failures(bus, &job, run.platform, t.r.rev().await, Some(seq))
            .await
            .unwrap()
            .is_empty()
    );
    let seq = publish_request(bus, &job, &format!("reoffer-{}-{seq}", job.id)).await;
    let failed = runs::rerun::failures(bus, &job, run.platform, t.r.rev().await, Some(seq))
        .await
        .unwrap();
    assert_eq!(failed.len(), 2);
    assert_eq!(runs::rerun::projection(&failed), parts);
    run.status = BuildStatus::Pass;
    run.id.clone_from(&job.id);
    run.total_steps = Some(1);
    run.steps.push(hgl_ai_proto::build::StepSummary::new(
        "check",
        hgl_ai_proto::build::StepStatus::Pass,
    ));
    assert!(runs::run_put_claimed(bus, &run, &job, seq).await.unwrap());
    for (gate, _) in gates {
        let key = runs::rerun::key("demo", 8, &gate.id);
        assert_eq!(bus.verdict_get(&key).await.unwrap().unwrap().value, job.id);
    }
    t.r.stop().await;
}
