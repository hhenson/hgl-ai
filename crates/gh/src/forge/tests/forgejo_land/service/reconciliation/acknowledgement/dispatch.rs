//! Cross the service/direct Land boundary while the shared intent is unresolved.
use super::*;

async fn direct_before_ack() -> (Rig, String) {
    let r = Rig::new().await;
    r.receipt(&r.head).await;
    r.fx.fake.on(
        Method::Post,
        "pulls/7/merge",
        1,
        Hook::Fail(Reply::new(500, "{}")),
    );
    assert!(matches!(
        try_direct_land(&r).await,
        Err(crate::Error::LandingIncomplete(_))
    ));
    assert!(intent(&r).await.service_ask.is_none());
    let main = r.fx.repos.main();
    r.review_at(7, &r.head, &main, SOL).await;
    r.verdict(&main, "pass").await;
    r.ask().await;
    (r, main)
}

#[tokio::test]
async fn service_can_finish_a_direct_landing_that_stopped_before_acknowledgement() {
    let (r, main) = Box::pin(direct_before_ack()).await;
    r.round().await;
    r.round().await;
    r.assert_once().await;
    assert_after_steps(&r, &main, true).await;
}

#[tokio::test]
async fn direct_handoff_preserves_the_old_merge_across_a_lost_head_move_write() {
    let (mut r, main) = Box::pin(direct_before_ack()).await;
    let old = r.head.clone();
    let (arrived, held) = oneshot::channel();
    let (resume, wait) = oneshot::channel();
    r.fx.fake
        .on(Method::Post, "pulls/7/merge", 2, Hook::Hold(arrived, wait));
    let mut pass = Box::pin(r.round());
    tokio::select! {
        _ = &mut pass => panic!("missed handoff to the service"),
        result = held => result.unwrap(),
    }
    let bound = intent(&r).await;
    let stage = bound.staged.as_ref().unwrap();
    assert_eq!(stage.base, r.fx.repos.base);
    assert_eq!(stage.merge, main);
    assert_eq!(stage.adopted_on.as_ref(), Some(&main));
    assert_eq!(bound.head, old);
    assert!(bound.pending_dispatch());
    let replacement = r.fx.repos.push_to_pull(7);
    r.b.state_put("test.fault.intent", "1").await.unwrap();
    resume.send(()).unwrap();
    pass.await;
    assert_eq!(r.fx.fake.merged(7).as_ref(), Some(&main));
    let record = &r.records().await[0];
    assert_eq!(record["state"], "head_moved");
    assert_eq!(record["repair_move"], true);
    assert_eq!(r.notices().await.len(), 1);
    r.head = replacement;
    // Another service and a direct retry arrive while writes still fail.
    r.round().await;
    assert_eq!(r.records().await[0]["repair_move"], true);
    assert_eq!(
        direct_land(&r).await.outcome.kind(),
        crate::gate::Kind::Blocked
    );
    assert_eq!(intent(&r).await, bound);
    assert_after_steps(&r, &main, false).await;
    r.b.state_del("test.fault.intent").await.unwrap();
    r.round().await;
    r.round().await;
    assert!(r.records().await[0].get("repair_move").is_none());
    for _ in 0..2 {
        assert_eq!(
            direct_land(&r).await.outcome.kind(),
            crate::gate::Kind::Blocked
        );
        assert_after_steps(&r, &main, false).await;
    }
    let p = intent(&r).await;
    assert_eq!(p.head, old);
    assert_eq!(p.verified_closure().unwrap().merge, main);
    assert_eq!(r.notices().await.len(), 1);
    assert_eq!(posts(&r), 2);
}

#[tokio::test]
async fn direct_handoff_requires_a_durable_binding_before_the_mark() {
    let (r, main) = Box::pin(direct_before_ack()).await;
    let prior = intent(&r).await;
    r.b.state_put("test.fault.intent", "1").await.unwrap();
    r.round().await;
    assert_eq!(intent(&r).await, prior);
    assert_eq!(posts(&r), 1);
    assert_eq!(r.fx.fake.merged(7), None);
    assert_after_steps(&r, &main, false).await;
    r.b.state_del("test.fault.intent").await.unwrap();
    r.round().await;
    r.assert_once().await;
    assert_eq!(posts(&r), 2);
}

#[tokio::test]
async fn interrupted_direct_handoff_cannot_be_reclassified_as_staging_only() {
    let (r, main) = Box::pin(direct_before_ack()).await;
    r.fx.fake.on(
        Method::Post,
        "pulls/7/merge",
        2,
        Hook::Fail(Reply::new(500, "{}")),
    );
    r.round().await;
    let bound = intent(&r).await;
    let repos = &r.fx.repos;
    for host in [&repos.forge, &repos.mirror] {
        git(host, &["update-ref", "refs/heads/main", &repos.base, &main]);
    }
    r.round().await;
    assert_eq!(r.records().await[0]["state"], "partial");
    assert_eq!(intent(&r).await, bound);
    assert_eq!(posts(&r), 2);
    assert!(logged(&r.b, 7).await.is_empty());
    for host in [&repos.forge, &repos.mirror] {
        git(host, &["update-ref", "refs/heads/main", &main, &repos.base]);
    }
    r.withdraw().await;
    r.round().await;
    r.assert_once().await;
    assert_eq!(posts(&r), 3);
}

#[tokio::test]
async fn staging_only_keeps_a_refusal_across_the_thirty_minute_boundary() {
    let r = Box::pin(staged_only()).await;
    let key = intent(&r).await.service_ask.unwrap();
    // The previous refusal survives the in-progress dispatch checkpoint.
    let mut prior = r.records().await.remove(0);
    assert_eq!(prior["active"], true);
    prior["state"] = json!("refused");
    prior["refused_since"] = json!("1970-01-01T00:00:00Z");
    r.b.state_put(&key, &prior.to_string()).await.unwrap();
    r.fx.fake.set(|repo| repo.set_labels(7, &["freeze"]));
    for second in [1800, 1801] {
        r.at(second).await;
        let current = &r.records().await[0];
        assert_eq!(current["active"], false);
        assert_eq!(current["state"], "refused");
        assert_eq!(current["refused_since"], prior["refused_since"]);
        assert_eq!(
            current["last_check"],
            json!(DateTime::<Utc>::UNIX_EPOCH + chrono::Duration::seconds(second))
        );
    }
    assert_eq!(r.fx.repos.main(), r.fx.repos.base);
    assert_eq!(r.fx.repos.mirror_main(), r.fx.repos.base);
    assert_eq!(posts(&r), 0);
}

#[tokio::test]
async fn missing_stage_reconciles_the_original_merge_even_with_a_new_verdict() {
    let r = failed_ack().await;
    let repos = &r.fx.repos;
    let main = repos.main();
    git(
        &repos.mirror,
        &["update-ref", "-d", "refs/landing/7", &main],
    );
    r.verdict_for(7, &r.head, &main, "pass").await;
    r.round().await;
    r.round().await;
    assert_eq!(repos.main(), main);
    r.assert_once().await;
    assert_after_steps(&r, &main, true).await;
}

#[tokio::test]
async fn lost_mark_checkpoint_and_stage_require_the_dispatched_sha_on_both_hosts() {
    let r = Rig::new().await;
    r.receipt(&r.head).await;
    r.ask().await;
    r.b.state_put("test.fault.merged", "1").await.unwrap();
    r.round().await;
    r.b.state_del("test.fault.merged").await.unwrap();
    let repos = &r.fx.repos;
    let main = repos.main();
    let saved = intent(&r).await;
    let stage = saved.staged.as_ref().unwrap();
    assert_eq!(stage.base, repos.base);
    assert_eq!(stage.merge, main);
    assert_eq!(saved.head, r.head);
    assert_eq!(r.fx.fake.merged(7).as_ref(), Some(&main));
    git(
        &repos.mirror,
        &["update-ref", "-d", "refs/landing/7", &main],
    );
    git(
        &repos.mirror,
        &["update-ref", "refs/heads/main", &repos.base, &main],
    );
    r.withdraw().await;
    r.round().await;
    assert_eq!(
        direct_land(&r).await.outcome.kind(),
        crate::gate::Kind::Blocked
    );
    assert_eq!(intent(&r).await, saved);
    assert!(logged(&r.b, 7).await.is_empty());
    git(
        &repos.mirror,
        &["update-ref", "refs/heads/main", &main, &repos.base],
    );
    r.round().await;
    r.round().await;
    r.assert_once().await;
    assert_after_steps(&r, &main, true).await;
    assert_eq!(posts(&r), 1);
}

#[tokio::test]
async fn missing_stage_preserves_parents_and_refuses_a_different_ack() {
    let r = failed_ack().await;
    let repos = &r.fx.repos;
    let main = repos.main();
    git(
        &repos.mirror,
        &["update-ref", "-d", "refs/landing/7", &main],
    );
    r.fx.fake.state().pulls.get_mut(&7).unwrap().merged = Some(repos.head(8));
    r.round().await;
    assert!(logged(&r.b, 7).await.is_empty());
    let record = &r.records().await[0];
    assert_eq!(record["main"], repos.base);
    assert_eq!(record["state"], "partial");
    r.fx.fake.state().pulls.get_mut(&7).unwrap().merged = Some(main.clone());
    r.round().await;
    r.round().await;
    r.assert_once().await;
    assert_eq!(posts(&r), 1);
}

#[tokio::test]
async fn direct_land_cannot_publish_a_conflict_or_skip_the_mirror() {
    for behind in [false, true] {
        let (r, main) = if behind {
            Box::pin(stopped_after_primary()).await
        } else {
            let r = Box::pin(failed_ack()).await;
            let main = r.fx.repos.main();
            (r, main)
        };
        let repos = &r.fx.repos;
        let ack = if behind { main.clone() } else { repos.head(8) };
        r.fx.fake.state().pulls.get_mut(&7).unwrap().merged = Some(ack);
        let original = intent(&r).await;
        assert_eq!(
            direct_land(&r).await.outcome.kind(),
            crate::gate::Kind::Blocked
        );
        assert_eq!(intent(&r).await, original);
        assert!(logged(&r.b, 7).await.is_empty());
        if behind {
            assert_eq!(repos.mirror_main(), repos.base);
            git(
                &repos.mirror,
                &["update-ref", "refs/heads/main", &main, &repos.base],
            );
        }
        r.fx.fake.state().pulls.get_mut(&7).unwrap().merged = Some(main);
        r.round().await;
        r.assert_once().await;
    }
}

#[tokio::test]
async fn direct_land_cannot_retire_dispatch_before_replication() {
    for replaced in [false, true] {
        let (mut r, main) = Box::pin(stopped_after_primary()).await;
        let repos = &r.fx.repos;
        if replaced {
            repos.push_to_pull(7);
            r.head = repos.head(7);
        } else {
            r.fx.fake.set(|repo| repo.issue(7).closed = true);
        }
        let original = intent(&r).await;
        assert_eq!(
            direct_land(&r).await.outcome.kind(),
            crate::gate::Kind::Blocked
        );
        assert_eq!(intent(&r).await, original);
        r.round().await;
        assert_eq!(repos.main(), main);
        assert_eq!(repos.mirror_main(), main);
        assert_eq!(posts(&r), 0);
        assert!(logged(&r.b, 7).await.is_empty());
    }
}

#[tokio::test]
async fn notified_head_move_never_attributes_the_merge_to_the_replacement() {
    let (mut r, _, main) = Box::pin(lose_ask_checkpoint(true, false)).await;
    r.round().await;
    assert_eq!(r.notices().await.len(), 1);
    r.head = r.fx.repos.head(7);
    assert_eq!(r.fx.fake.merged(7), Some(main.clone()));
    for _ in 0..2 {
        assert_eq!(
            direct_land(&r).await.outcome.kind(),
            crate::gate::Kind::Blocked
        );
        assert!(logged(&r.b, 7).await.is_empty());
    }
    assert_eq!(r.fx.repos.main(), main);
    assert_eq!(r.fx.repos.landings(), 1);
    assert_after_steps(&r, &main, false).await;
}

#[tokio::test]
async fn withdrawn_primary_push_survives_a_stale_read_before_mirror_repair() {
    let (r, main) = Box::pin(stopped_after_primary()).await;
    let repos = &r.fx.repos;
    let dispatched = intent(&r).await;
    let partial = r.records().await[0]["partial_since"].clone();
    r.withdraw().await;
    primary(repos, &main, &repos.base);
    r.round().await;
    assert_eq!(r.records().await[0]["state"], "partial");
    assert_eq!(r.records().await[0]["primary_merge"], main);
    assert_eq!(r.records().await[0]["partial_since"], partial);
    assert_eq!(intent(&r).await, dispatched);
    assert_eq!(repos.staged(7).as_ref(), Some(&main));
    assert_eq!(repos.main(), repos.base);
    assert_eq!(repos.mirror_main(), repos.base);
    assert_eq!(posts(&r), 0);
    assert!(logged(&r.b, 7).await.is_empty());
    primary(repos, &repos.base, &main);
    r.round().await;
    r.round().await;
    r.assert_once().await;
    assert_eq!(posts(&r), 1);
    assert_after_steps(&r, &main, true).await;
}

#[tokio::test]
async fn primary_proof_survives_either_checkpoint_loss_and_a_missing_stage() {
    use crate::land::check::dispatch_fixture::BEFORE_HOLDS;
    for lose_ask in [false, true] {
        let r = Rig::new().await;
        r.receipt(&r.head).await;
        r.ask().await;
        let repos = &r.fx.repos;
        let lock = repos.mirror.join("refs/heads/main.lock");
        std::fs::write(&lock, "").unwrap();
        let barrier = Arc::new(tokio::sync::Barrier::new(2));
        let mut pass = Box::pin(BEFORE_HOLDS.scope(barrier.clone(), r.round()));
        tokio::select! {
            _ = &mut pass => panic!("missed dispatch"),
            _ = barrier.wait() => {}
        }
        let key = intent(&r).await.service_ask.unwrap();
        if lose_ask {
            let active = r.b.state_get(&key).await.unwrap().unwrap();
            r.b.state_put(&key, &active.value).await.unwrap();
        } else {
            r.b.state_put("test.fault.intent", "1").await.unwrap();
        }
        tokio::join!(barrier.wait(), pass);
        std::fs::remove_file(lock).unwrap();
        if !lose_ask {
            r.b.state_del("test.fault.intent").await.unwrap();
        }
        let main = repos.main();
        assert_ne!(main, repos.base);
        assert_eq!(repos.mirror_main(), repos.base);
        let dispatched = intent(&r).await;
        assert_eq!(dispatched.staged.as_ref().unwrap().pushed(), lose_ask);
        assert_eq!(
            r.records().await[0]["primary_merge"].as_str(),
            (!lose_ask).then_some(main.as_str())
        );
        git(
            &repos.mirror,
            &["update-ref", "-d", "refs/landing/7", &main],
        );
        r.withdraw().await;
        primary(repos, &main, &repos.base);
        r.round().await;
        assert_eq!(r.records().await[0]["state"], "partial");
        assert_eq!(intent(&r).await, dispatched);
        assert_eq!(posts(&r), 0);
        primary(repos, &repos.base, &main);
        r.round().await;
        r.round().await;
        r.assert_once().await;
        assert_eq!(posts(&r), 1);
        assert_after_steps(&r, &main, true).await;
    }
}

async fn interrupted_before_confirmation() -> Rig {
    use crate::land::check::dispatch_fixture::BEFORE_PRIMARY_CONFIRMATION;
    let r = Rig::new().await;
    r.receipt(&r.head).await;
    r.ask().await;
    let barrier = Arc::new(tokio::sync::Barrier::new(2));
    let mut pass = Box::pin(BEFORE_PRIMARY_CONFIRMATION.scope(barrier.clone(), r.round()));
    tokio::select! {
        _ = &mut pass => panic!("missed the accepted primary push"),
        _ = barrier.wait() => {}
    }
    let successor = take_over(&r).await;
    drop(pass);
    successor.release().await;
    r
}

#[tokio::test]
async fn withdrawn_push_interrupted_before_primary_confirmation_keeps_its_dispatch() {
    let r = Box::pin(interrupted_before_confirmation()).await;
    assert_interrupted_push(&r, false).await;
}

#[tokio::test]
async fn revision_only_stop_cannot_retire_a_legacy_dispatch() {
    let r = Box::pin(interrupted_before_confirmation()).await;
    let mut legacy = json!(intent(&r).await);
    let staged = legacy["staged"].as_object_mut().unwrap();
    let revision = staged.remove("submission_id").unwrap()["revision"]
        .as_u64()
        .unwrap();
    staged.insert("submission".into(), json!(revision));
    r.b.state_put(&crate::progress::key("alpha", 7), &legacy.to_string())
        .await
        .unwrap();
    let key = format!("{}alpha", hgl_ai_proto::LANDER_SUBMISSION_PREFIX);
    r.b.state_put(&key, &format!("stopped {revision}"))
        .await
        .unwrap();
    assert_interrupted_push(&r, true).await;
}

#[tokio::test]
async fn withdrawn_push_without_confirmation_writes_or_stage_keeps_its_dispatch() {
    use crate::land::check::dispatch_fixture::BEFORE_PRIMARY_CONFIRMATION;
    let r = Rig::new().await;
    r.receipt(&r.head).await;
    r.ask().await;
    let lock = r.fx.repos.mirror.join("refs/heads/main.lock");
    std::fs::write(&lock, "").unwrap();
    let barrier = Arc::new(tokio::sync::Barrier::new(2));
    let mut pass = Box::pin(BEFORE_PRIMARY_CONFIRMATION.scope(barrier.clone(), r.round()));
    tokio::select! {
        _ = &mut pass => panic!("missed the accepted primary push"),
        _ = barrier.wait() => {}
    }
    let key = intent(&r).await.service_ask.unwrap();
    let active = r.b.state_get(&key).await.unwrap().unwrap();
    r.b.state_put(&key, &active.value).await.unwrap();
    r.b.state_put("test.fault.intent", "1").await.unwrap();
    tokio::join!(barrier.wait(), pass);
    std::fs::remove_file(lock).unwrap();
    r.b.state_del("test.fault.intent").await.unwrap();
    assert_interrupted_push(&r, true).await;
}

async fn assert_interrupted_push(r: &Rig, lose_stage: bool) {
    let repos = &r.fx.repos;
    let main = repos.main();
    let original = intent(r).await;
    let stage = original.staged.as_ref().unwrap();
    assert_eq!(stage.merge, main);
    assert_eq!(stage.base, repos.base);
    assert_eq!(original.head, r.head);
    assert!(!stage.before_push);
    assert!(!stage.pushed());
    assert!(r.records().await[0].get("primary_merge").is_none());
    assert_eq!(repos.mirror_main(), repos.base);
    assert_eq!(repos.staged(7).as_ref(), Some(&main));
    if lose_stage {
        git(
            &repos.mirror,
            &["update-ref", "-d", "refs/landing/7", &main],
        );
    }
    r.withdraw().await;
    primary(repos, &main, &repos.base);
    for second in [1, 2] {
        r.at(second).await;
        let record = &r.records().await[0];
        assert_eq!(record["state"], "partial");
        assert_eq!(record["active"], true);
        assert_eq!(intent(r).await, original);
        assert_eq!(repos.main(), repos.base);
        assert_eq!(repos.mirror_main(), repos.base);
        assert_eq!(posts(r), 0);
        assert!(logged(&r.b, 7).await.is_empty());
    }
    primary(repos, &repos.base, &main);
    r.at(3).await;
    r.at(4).await;
    r.assert_once().await;
    assert_eq!(posts(r), 1);
    assert_after_steps(r, &main, true).await;
}

#[tokio::test]
async fn displaced_before_submission_releases_peer_after_withdrawal() {
    use crate::land::check::dispatch_fixture::AFTER_START_PUSH;
    let r = Rig::new().await;
    r.receipt(&r.head).await;
    r.ask().await;
    let barrier = Arc::new(tokio::sync::Barrier::new(2));
    let mut pass = Box::pin(AFTER_START_PUSH.scope(barrier.clone(), r.round()));
    tokio::select! {
        _ = &mut pass => panic!("missed the durable start of dispatch"),
        _ = barrier.wait() => {}
    }
    let original = intent(&r).await;
    assert!(!original.staged.as_ref().unwrap().before_push);
    let successor = take_over(&r).await;
    tokio::join!(barrier.wait(), pass);
    successor.confirm("checking displacement").await.unwrap();
    assert_eq!(intent(&r).await, original);
    successor.release().await;
    Box::pin(assert_unsubmitted_releases_peer(r)).await;
}

async fn rejected_primary() -> Rig {
    let r = Rig::new().await;
    reject_push(&r).await;
    r
}

async fn reject_push(r: &Rig) {
    r.receipt(&r.head).await;
    r.ask().await;
    let repos = &r.fx.repos;
    let lock = repos.forge.join("refs/heads/main.lock");
    std::fs::write(&lock, "").unwrap();
    r.round().await;
    std::fs::remove_file(lock).unwrap();
    let stage = intent(r).await.staged.unwrap();
    assert_eq!(repos.staged(7), Some(stage.merge));
    assert_eq!(repos.main(), repos.base);
    assert_eq!(repos.mirror_main(), repos.base);
    assert_eq!(posts(r), 0);
}

#[tokio::test]
async fn dispatch_with_production_length_repository_names() {
    for (repo, accounts) in [("app_spec", false), ("app-compiler", true)] {
        let r = Rig::for_repo(repo, accounts).await;
        reject_push(&r).await;
        let stage = intent(&r).await.staged.unwrap();
        assert!(!stage.before_push, "{repo} never reached Git submission");
        let id = stage.submission_id.unwrap();
        let slot = crate::land::service::submission_key(repo, id.store);
        let entry = r.b.state_get(&slot).await.unwrap().unwrap();
        assert_eq!(entry.value, format!("stopped {}", id.revision));
        r.at(1).await;
        r.at(2).await;
        r.assert_once().await;
    }
}

#[tokio::test]
async fn rejected_primary_allows_the_same_current_ask_to_retry() {
    let r = Box::pin(rejected_primary()).await;
    let key = intent(&r).await.service_ask.unwrap();
    r.at(1).await;
    r.at(2).await;
    assert_eq!(r.records().await.len(), 1);
    assert_eq!(r.records().await[0]["state"], "landed", "{key}");
    r.assert_once().await;
    assert_after_steps(&r, &r.fx.repos.main(), true).await;
}

#[tokio::test]
async fn rejected_primary_cannot_release_an_accepted_retry_of_the_same_ask() {
    use crate::land::check::dispatch_fixture::BEFORE_PRIMARY_CONFIRMATION;
    let r = Box::pin(rejected_primary()).await;
    let rejected = intent(&r).await;
    let first = rejected.staged.unwrap().submission_id.unwrap();
    let barrier = Arc::new(tokio::sync::Barrier::new(2));
    let mut pass = Box::pin(BEFORE_PRIMARY_CONFIRMATION.scope(barrier.clone(), r.at(1)));
    tokio::select! {
        _ = &mut pass => panic!("missed accepted retry"),
        _ = barrier.wait() => {}
    }
    let retry = intent(&r).await;
    assert_eq!(retry.service_ask, rejected.service_ask);
    let second = retry.staged.unwrap().submission_id.unwrap();
    assert_eq!(second.store, first.store);
    assert_ne!(second.revision, first.revision);
    let successor = take_over(&r).await;
    drop(pass);
    assert!(matches!(
        crate::land::service::stopped_submission(&r.lander, "alpha", first).await,
        Err(crate::Error::Bus(hgl_ai_bus::BusError::Conflict { .. }))
    ));
    successor.release().await;
    Box::pin(assert_interrupted_push(&r, true)).await;
}

#[tokio::test]
async fn replacement_state_reusing_a_revision_isolates_a_delayed_stop() {
    use crate::land::check::dispatch_fixture::BEFORE_PRIMARY_CONFIRMATION;
    use crate::land::service::{stopped_submission, submission_key};

    let r = Rig::new().await;
    r.receipt(&r.head).await;
    r.ask().await;
    let hgl_ai_bus::Credential::Nkey { seed, .. } = &r.admin else {
        unreachable!()
    };
    let client = async_nats::ConnectOptions::with_nkey(seed.clone())
        .connect(r.b.url())
        .await
        .unwrap();
    let js = async_nats::jetstream::new(client);
    let mut initial = Vec::new();
    for key in r.b.state_keys("").await.unwrap() {
        initial.push((
            key.clone(),
            r.b.state_get(&key).await.unwrap().unwrap().value,
        ));
    }
    // Replay the same initial state twice. The ask and staged SHA survive
    // independently of the bucket, whose revision counter starts over.
    let replace = || async {
        js.delete_key_value(hgl_ai_proto::KV_STATE).await.unwrap();
        r.b.provision().await.unwrap();
        for (key, value) in &initial {
            r.b.state_put(key, value).await.unwrap();
        }
    };
    replace().await;
    let lock = r.fx.repos.forge.join("refs/heads/main.lock");
    std::fs::write(&lock, "").unwrap();
    r.round().await;
    std::fs::remove_file(lock).unwrap();
    let old = intent(&r).await;
    let rejected = old.staged.unwrap();
    let first = rejected.submission_id.unwrap();
    let slot = submission_key("alpha", first.store);
    let pause = r.lander.pause_write_fixture(&slot, 0);
    let mut delayed = Box::pin(stopped_submission(&r.lander, "alpha", first));
    tokio::select! {
        _ = &mut delayed => panic!("missed delayed stop"),
        _ = pause.wait() => {}
    }
    replace().await;
    let barrier = Arc::new(tokio::sync::Barrier::new(2));
    let mut pass = Box::pin(BEFORE_PRIMARY_CONFIRMATION.scope(barrier.clone(), r.at(1)));
    tokio::select! {
        _ = &mut pass => panic!("missed the accepted retry"),
        _ = barrier.wait() => {}
    }
    let current = intent(&r).await;
    let accepted = current.staged.unwrap();
    assert_eq!(current.service_ask, old.service_ask);
    assert_eq!(accepted.merge, rejected.merge);
    let second = accepted.submission_id.unwrap();
    assert_eq!(second.revision, first.revision);
    assert_ne!(second.store, first.store);
    let successor = take_over(&r).await;
    drop(pass);
    let (_, result) = tokio::join!(pause.wait(), delayed);
    successor.release().await;
    let pending =
        r.b.state_get(&submission_key("alpha", second.store))
            .await
            .unwrap()
            .unwrap();
    assert_eq!(pending.revision, second.revision);
    assert_eq!(pending.value, "pending");
    Box::pin(assert_interrupted_push(&r, true)).await;
    assert!(matches!(
        result,
        Err(crate::Error::Bus(hgl_ai_bus::BusError::Conflict { .. }))
    ));
}

#[tokio::test]
async fn rejected_primary_releases_peer_after_withdrawal() {
    let r = Box::pin(rejected_primary()).await;
    Box::pin(assert_unsubmitted_releases_peer(r)).await;
}

async fn assert_unsubmitted_releases_peer(mut r: Rig) {
    let repos = r.fx.repos.clone();
    assert_eq!(repos.main(), repos.base);
    assert_eq!(repos.mirror_main(), repos.base);
    r.withdraw().await;
    queue_peer(&mut r, &repos.base).await;
    git(
        &repos.mirror,
        &["update-ref", "-d", "refs/heads/main", &repos.base],
    );
    r.at(1).await;
    assert_eq!(
        r.records().await.iter().find(|v| v["pr"] == 7).unwrap()["active"],
        true
    );
    assert_eq!(repos.staged(8), None);
    git(
        &repos.mirror,
        &["update-ref", "refs/heads/main", &repos.base, ""],
    );
    r.at(2).await;
    r.at(3600).await;
    let records = r.records().await;
    let old = records.iter().find(|v| v["pr"] == 7).unwrap();
    assert_eq!(old["state"], "closed", "{old}");
    assert_eq!(old["active"], false);
    assert_eq!(posts(&r), 0);
    assert!(logged(&r.b, 7).await.is_empty());
    assert_landed_once(&r.fx, 8, &repos.base);
    assert_eq!(repos.landings(), 1);
}

#[tokio::test]
async fn failed_start_push_checkpoint_prevents_submission_and_allows_retry() {
    let r = Rig::new().await;
    r.receipt(&r.head).await;
    r.ask().await;
    r.b.state_put("test.fault.start_push", "1").await.unwrap();
    r.round().await;
    let repos = &r.fx.repos;
    let staged = intent(&r).await.staged.unwrap();
    assert!(staged.before_push);
    assert_eq!(repos.staged(7), Some(staged.merge));
    assert_eq!(repos.main(), repos.base);
    assert_eq!(repos.mirror_main(), repos.base);
    assert_eq!(posts(&r), 0);
    r.b.state_del("test.fault.start_push").await.unwrap();
    r.round().await;
    r.round().await;
    r.assert_once().await;
}

#[tokio::test]
async fn a_competing_advance_rules_out_the_original_conditional_push() {
    use crate::land::check::dispatch_fixture::BEFORE_HOLDS;
    let mut r = Rig::new().await;
    r.receipt(&r.head).await;
    r.ask().await;
    let repos = r.fx.repos.clone();
    let barrier = Arc::new(tokio::sync::Barrier::new(2));
    let mut pass = Box::pin(BEFORE_HOLDS.scope(barrier.clone(), r.round()));
    tokio::select! {
        _ = &mut pass => panic!("missed dispatch"),
        _ = barrier.wait() => {}
    }
    let main = repos.advance_main();
    tokio::join!(barrier.wait(), pass);
    let stage = intent(&r).await.staged.unwrap();
    assert!(!stage.before_push && !stage.pushed());
    // Losing the rejection record still permits proof from a competing tip.
    r.b.state_del(&crate::land::service::submission_key(
        "alpha",
        stage.submission_id.unwrap().store,
    ))
    .await
    .unwrap();
    assert_eq!(repos.main(), main);
    assert_ne!(stage.merge, main);
    r.withdraw().await;
    queue_peer(&mut r, &main).await;
    r.round().await;
    r.round().await;
    assert_eq!(posts(&r), 0);
    assert!(logged(&r.b, 7).await.is_empty());
    assert_landed_once(&r.fx, 8, &main);
}

#[tokio::test]
async fn withdrawn_missing_stage_releases_a_peer_only_after_both_mains_exclude_it() {
    let mut r = Box::pin(staged_only()).await;
    let repos = r.fx.repos.clone();
    let dispatched = intent(&r).await;
    let staged = repos.staged(7).unwrap();
    git(
        &repos.mirror,
        &["update-ref", "-d", "refs/landing/7", &staged],
    );
    r.withdraw().await;
    queue_peer(&mut r, &repos.base).await;
    git(
        &repos.mirror,
        &["update-ref", "-d", "refs/heads/main", &repos.base],
    );
    r.round().await;
    assert_eq!(intent(&r).await, dispatched);
    assert_eq!(repos.main(), repos.base);
    assert_eq!(repos.staged(8), None);
    git(
        &repos.mirror,
        &["update-ref", "refs/heads/main", &repos.base, ""],
    );
    r.round().await;
    r.round().await;
    let records = r.records().await;
    let old = records.iter().find(|v| v["pr"] == 7).unwrap();
    assert_eq!(old["state"], "closed");
    assert_eq!(old["active"], false);
    assert!(
        crate::progress::read(&r.b, "alpha", 7)
            .await
            .unwrap()
            .is_none()
    );
    assert_eq!(posts(&r), 0);
    assert!(logged(&r.b, 7).await.is_empty());
    assert_landed_once(&r.fx, 8, &repos.base);
    assert_eq!(repos.landings(), 1);
}

#[tokio::test]
async fn staging_alone_leaves_the_ask_waiting_without_fencing_a_peer() {
    let mut r = Box::pin(staged_only()).await;
    let repos = r.fx.repos.clone();
    let main = repos.advance_main();
    let before_peer = repos.landings();
    git(
        &repos.work,
        &[
            "push",
            "-q",
            repos.mirror.to_str().unwrap(),
            &format!("{main}:refs/heads/main"),
        ],
    );
    r.review_at(7, &r.head, &main, SOL).await;
    r.round().await;
    assert_eq!(r.records().await[0]["state"], "waiting");
    queue_peer(&mut r, &main).await;
    r.round().await;
    r.round().await;
    let records = r.records().await;
    let old = records.iter().find(|v| v["pr"] == 7).unwrap();
    assert_eq!(old["active"], false, "{old}");
    // The peer advanced main again. The original full review is now stale.
    assert_eq!(old["state"], "refused", "{old}");
    assert_eq!(posts(&r), 0);
    assert_landed_once(&r.fx, 8, &main);
    assert_eq!(repos.landings(), before_peer + 1);
}
