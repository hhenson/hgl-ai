//! The stage, both main refs and the forge acknowledgement are distinct evidence.
use super::*;

mod dispatch;

fn posts(r: &Rig) -> usize {
    r.fx.fake
        .calls()
        .iter()
        .filter(|c| c.method == Method::Post && c.path.ends_with("/pulls/7/merge"))
        .count()
}

async fn pending(r: &Rig, main: &str) {
    assert_eq!(r.fx.repos.main(), main);
    assert_eq!(r.fx.repos.staged(7).as_deref(), Some(main));
    assert!(logged(&r.b, 7).await.is_empty());
    assert!(intent(r).await.service_ask.is_some());
    let record = &r.records().await[0];
    assert_eq!(record["state"], "partial");
    assert_eq!(record["active"], true);
}

#[tokio::test]
async fn closed_replacement_after_staging_alone_releases_the_peer() {
    let mut r = Box::pin(staged_only()).await;
    let repos = r.fx.repos.clone();
    repos.push_to_pull(7);
    r.fx.fake.set(|repo| repo.issue(7).closed = true);
    queue_peer(&mut r, &repos.base).await;
    r.round().await;
    r.round().await;
    let records = r.records().await;
    let old = records.iter().find(|v| v["pr"] == 7).unwrap();
    assert_eq!(old["state"], "closed");
    assert_eq!(old["active"], false);
    assert_eq!(posts(&r), 0);
    assert!(logged(&r.b, 7).await.is_empty());
    assert!(r.notices().await.is_empty());
    assert_landed_once(&r.fx, 8, &repos.base);
    assert_eq!(repos.landings(), 1);
}

#[tokio::test]
async fn a_missing_main_is_not_proof_of_staging_alone() {
    let r = Box::pin(staged_only()).await;
    let repos = &r.fx.repos;
    let staged = repos.staged(7).unwrap();
    repos.push_to_pull(7);
    r.fx.fake.set(|repo| repo.issue(7).closed = true);
    // The PR API still serves its previous base while a Git ref is absent.
    r.fx.fake.state().pulls.get_mut(&7).unwrap().base = Some(repos.base.clone());
    for host in [&repos.mirror, &repos.forge] {
        git(host, &["update-ref", "-d", "refs/heads/main", &repos.base]);
        r.round().await;
        assert_eq!(repos.staged(7).as_ref(), Some(&staged));
        assert_eq!(r.records().await[0]["active"], true);
        assert!(intent(&r).await.service_ask.is_some());
        git(host, &["update-ref", "refs/heads/main", &repos.base, ""]);
    }
    r.round().await;
    assert_eq!(r.records().await[0]["state"], "closed");
    assert_eq!(posts(&r), 0);
}

#[tokio::test]
async fn missing_mirror_main_after_primary_is_created_only_for_a_verified_repair() {
    let (r, main) = Box::pin(stopped_after_primary()).await;
    let repos = &r.fx.repos;
    r.withdraw().await;
    git(
        &repos.mirror,
        &["update-ref", "-d", "refs/heads/main", &repos.base],
    );
    // Neither an alleged acknowledgement nor a different base authorizes creation.
    r.fx.fake.state().pulls.get_mut(&7).unwrap().merged = Some(main.clone());
    r.round().await;
    assert_eq!(repos.at(&repos.mirror, "refs/heads/main"), None);
    pending(&r, &main).await;
    r.fx.fake.state().pulls.get_mut(&7).unwrap().merged = None;
    retarget(&r);
    r.round().await;
    assert_eq!(repos.at(&repos.mirror, "refs/heads/main"), None);
    assert_eq!(posts(&r), 0);
    pending(&r, &main).await;

    r.fx.fake.state().pulls.get_mut(&7).unwrap().base_ref = None;
    r.round().await;
    r.round().await;
    assert_eq!(
        repos.at(&repos.mirror, "refs/heads/main").as_ref(),
        Some(&main)
    );
    r.assert_once().await;
    assert_eq!(posts(&r), 1);
}

async fn assert_closed_stage(r: &Rig, main: &str) {
    assert_eq!(r.fx.repos.main(), main);
    assert_eq!(r.fx.repos.mirror_main(), main);
    assert_eq!(r.fx.repos.staged(7), None);
    assert_eq!(r.fx.repos.landings(), 1);
    assert_eq!(posts(r), 0);
    assert!(logged(&r.b, 7).await.is_empty());
    let record = &r.records().await[0];
    assert_eq!(record["state"], "closed");
    assert_eq!(record["active"], false);
    assert!(record["reason"].as_str().unwrap().contains(main));
}

fn conflict_after_read(r: &Rig, offset: usize) {
    let fake = Arc::downgrade(&r.fx.fake);
    let other = r.fx.repos.head(8);
    let reads =
        r.fx.fake
            .calls()
            .iter()
            .filter(|c| c.method == Method::Get && c.path.ends_with("/pulls/7"))
            .count();
    r.fx.fake.on(
        Method::Get,
        "pulls/7",
        reads + offset,
        Hook::After(Box::new(move |reply| {
            fake.upgrade()
                .unwrap()
                .state()
                .pulls
                .get_mut(&7)
                .unwrap()
                .merged = Some(other);
            Ok(reply)
        })),
    );
}

#[tokio::test]
async fn recovered_closure_cannot_adopt_a_conflicting_next_read() {
    let (r, main) = Box::pin(stopped_after_primary()).await;
    r.withdraw().await;
    r.fx.fake.set(|repo| repo.issue(7).closed = true);
    // Recovery read, pre-repair read, then the closed read after both pushes.
    conflict_after_read(&r, 3);
    r.round().await;
    assert_eq!(r.fx.fake.merged(7), Some(r.fx.repos.head(8)));
    assert_closed_stage(&r, &main).await;
}

#[tokio::test]
async fn verified_mark_cannot_be_replaced_after_recovery() {
    let r = failed_ack().await;
    r.withdraw().await;
    // Recovery read, pre-mark read, then the verified read-back.
    conflict_after_read(&r, 3);
    r.round().await;
    assert_verified_mark(&r).await;
}

#[tokio::test]
async fn verified_mark_cannot_be_replaced_after_a_fresh_push() {
    let r = Rig::new().await;
    r.receipt(&r.head).await;
    r.ask().await;
    let (arrived, held) = oneshot::channel();
    let (resume, wait) = oneshot::channel();
    r.fx.fake
        .on(Method::Post, "pulls/7/merge", 1, Hook::Hold(arrived, wait));
    let mut pass = Box::pin(r.round());
    tokio::select! {
        _ = &mut pass => panic!("missed first mark"),
        result = held => result.unwrap(),
    }
    conflict_after_read(&r, 1);
    resume.send(()).unwrap();
    pass.await;
    assert_verified_mark(&r).await;
}

async fn assert_verified_mark(r: &Rig) {
    let main = r.fx.repos.main();
    assert_eq!(r.fx.fake.merged(7), Some(r.fx.repos.head(8)));
    assert!(logged(&r.b, 7).await.is_empty());
    r.round().await;
    assert!(logged(&r.b, 7).await.is_empty());
    assert_eq!(r.records().await[0]["state"], "partial");
    let count = posts(r);
    r.fx.fake.state().pulls.get_mut(&7).unwrap().merged = Some(main);
    r.round().await;
    r.assert_once().await;
    assert_eq!(posts(r), count);
}

#[tokio::test]
async fn failed_closure_journal_keeps_the_stage_for_the_next_owner() {
    let (r, main) = Box::pin(stopped_after_primary()).await;
    r.fx.fake.set(|repo| repo.issue(7).closed = true);
    r.b.state_put("test.fault.intent", "1").await.unwrap();
    r.round().await;
    pending(&r, &main).await;
    assert_eq!(r.fx.repos.mirror_main(), main);
    assert!(intent(&r).await.closed_stage.is_none());
    r.b.state_del("test.fault.intent").await.unwrap();
    r.round().await;
    assert_closed_stage(&r, &main).await;
}

async fn lost_closure_checkpoint() -> (Rig, String) {
    let (r, main) = Box::pin(stopped_after_primary()).await;
    let key = intent(&r).await.service_ask.unwrap();
    let saved = r.b.state_get(&key).await.unwrap().unwrap();
    r.withdraw().await;
    r.fx.fake.set(|repo| repo.issue(7).closed = true);
    let pause = r.lander.pause_write_fixture(&key, 0);
    let mut pass = Box::pin(r.round());
    tokio::select! {
        _ = &mut pass => panic!("missed closure checkpoint"),
        _ = pause.wait() => {}
    }
    assert_eq!(r.fx.repos.mirror_main(), main);
    assert_eq!(r.fx.repos.staged(7), None);
    let closed = intent(&r).await.closed_stage.unwrap();
    assert_eq!(closed.ask, key);
    assert_eq!(closed.merge, main);
    r.b.state_put(&key, &saved.value).await.unwrap();
    pause.wait().await;
    pass.await;
    assert_eq!(r.records().await[0]["active"], true);
    (r, main)
}

#[tokio::test]
async fn recovered_closure_survives_a_lost_ask_checkpoint_and_conflicting_restart() {
    let (r, main) = Box::pin(lost_closure_checkpoint()).await;
    r.fx.fake.state().pulls.get_mut(&7).unwrap().merged = Some(r.fx.repos.head(8));
    r.round().await;
    r.round().await;
    assert_closed_stage(&r, &main).await;
}

async fn direct_land(r: &Rig) -> crate::land::Landing {
    try_direct_land(r).await.unwrap()
}

async fn try_direct_land(r: &Rig) -> crate::Result<crate::land::Landing> {
    forge::test_transport::CURRENT
        .scope(
            r.fx.fake.clone(),
            Box::pin(crate::land::land(
                &crate::exec::GhCli::no_github(),
                &r.s,
                &r.b,
                "alpha",
                7,
                &r.head,
                &crate::land::LandOpts {
                    lock_wait: Duration::ZERO,
                    timeout: Duration::ZERO,
                    ..Default::default()
                },
            )),
        )
        .await
}

async fn assert_publication(r: &Rig, main: &str, published: bool) {
    assert_eq!(posts(r), 0);
    assert_after_steps(r, main, published).await;
}

async fn assert_after_steps(r: &Rig, main: &str, published: bool) {
    assert_eq!(r.fx.repos.main(), main);
    assert_eq!(r.fx.repos.mirror_main(), main);
    assert_eq!(r.fx.repos.landings(), 1);
    let expected = published.then_some(main.to_owned());
    assert_eq!(logged(&r.b, 7).await, expected.as_slice());
    let notes: Vec<_> =
        r.b.read_page(&[Seat::broadcast()], 1, 100)
            .await
            .unwrap()
            .0
            .into_iter()
            .filter(|m| m.note.kind == NoteKind::Landed)
            .collect();
    let comments: Vec<_> =
        r.fx.fake
            .calls()
            .into_iter()
            .filter(|c| c.method == Method::Post && c.path.ends_with("/issues/7/comments"))
            .collect();
    assert_eq!(notes.len(), usize::from(published));
    assert_eq!(comments.len(), notes.len());
    if published {
        assert_eq!(notes[0].note.base, expected);
        assert_eq!(notes[0].note.head.as_ref(), Some(&r.head));
        assert!(notes[0].note.body.contains(crate::short(main)));
        assert_eq!(
            comments[0].body.as_ref().unwrap()["body"],
            notes[0].note.body
        );
        assert!(
            r.b.state_get(crate::state::KEY_MAIN)
                .await
                .unwrap()
                .unwrap()
                .value
                .contains(main)
        );
    }
}

#[tokio::test]
async fn direct_land_cannot_adopt_a_conflict_before_the_closure_checkpoint() {
    let (r, main) = Box::pin(lost_closure_checkpoint()).await;
    let original = intent(&r).await;
    r.fx.fake.state().pulls.get_mut(&7).unwrap().merged = Some(r.fx.repos.head(8));
    let result = direct_land(&r).await;
    assert_publication(&r, &main, false).await;
    assert_eq!(result.outcome.kind(), crate::gate::Kind::Blocked);
    assert_eq!(intent(&r).await, original);
    r.round().await;
    assert_closed_stage(&r, &main).await;
    assert_publication(&r, &main, false).await;
}

#[tokio::test]
async fn direct_land_still_requires_the_recorded_merge_after_terminal_closure() {
    let (r, main) = Box::pin(lost_closure_checkpoint()).await;
    r.fx.fake.state().pulls.get_mut(&7).unwrap().merged = Some(r.fx.repos.head(8));
    assert_eq!(
        direct_land(&r).await.outcome.kind(),
        crate::gate::Kind::Blocked
    );
    r.round().await;
    assert_closed_stage(&r, &main).await;
    r.round().await;
    let result = direct_land(&r).await;
    assert_publication(&r, &main, false).await;
    assert_eq!(result.outcome.kind(), crate::gate::Kind::Blocked);
    assert!(
        !crate::intent::record_exists(&r.b, "alpha", 7)
            .await
            .unwrap()
    );

    // The ask may age out. Only a matching acknowledgement can publish.
    let ask = intent(&r).await.service_ask.unwrap();
    r.b.state_del(&ask).await.unwrap();
    assert_eq!(
        direct_land(&r).await.outcome.kind(),
        crate::gate::Kind::Blocked
    );
    r.fx.fake.state().pulls.get_mut(&7).unwrap().merged = Some(main.clone());
    assert!(direct_land(&r).await.outcome.is_landed());
    assert_eq!(
        direct_land(&r).await.outcome.kind(),
        crate::gate::Kind::AlreadyMerged
    );
    assert!(
        crate::progress::read(&r.b, "alpha", 7)
            .await
            .unwrap()
            .is_none()
    );
    r.fx.fake.state().pulls.get_mut(&7).unwrap().merged = Some(r.fx.repos.head(8));
    assert_eq!(
        direct_land(&r).await.outcome.kind(),
        crate::gate::Kind::Blocked
    );
    assert_publication(&r, &main, true).await;
}

async fn reopen(r: &mut Rig, main: &str) {
    let repos = &r.fx.repos;
    git(
        &repos.forge,
        &["update-ref", "refs/pull/7/head", main, &r.head],
    );
    r.head = repos.push_to_pull(7);
    r.fx.fake.set(|repo| repo.issue(7).closed = false);
    r.verdict(main, "pass").await;
}

async fn assert_reopened_landing(r: &Rig, old_merge: &str) {
    let merge = assert_landed_once(&r.fx, 7, old_merge);
    assert_eq!(r.fx.repos.landings(), 2);
    assert_eq!(posts(r), 1);
    assert_eq!(logged(&r.b, 7).await, [merge]);
    assert!(r.b.build_keys("run.").await.unwrap().is_empty());
    let old_head = &r.fx.repos.parents(&r.fx.repos.forge, old_merge)[1];
    assert_eq!(
        crate::progress::closed_pushes(&r.b, "alpha", 7)
            .await
            .unwrap(),
        BTreeMap::from([(old_head.clone(), old_merge.to_string())])
    );
}

#[tokio::test]
async fn reopened_service_ask_needs_fresh_reviews_and_lands_once() {
    let (mut r, main) = Box::pin(lost_closure_checkpoint()).await;
    r.round().await;
    assert_closed_stage(&r, &main).await;
    reopen(&mut r, &main).await;
    let old = intent(&r).await;
    r.ask().await;
    r.round().await;
    assert_eq!(intent(&r).await, old);
    assert_publication(&r, &main, false).await;
    r.review_at(7, &r.head, &main, SOL).await;
    r.round().await;
    r.round().await;
    let records = r.records().await;
    let state = |head: &str| records.iter().find(|v| v["head"] == head).unwrap();
    assert_eq!(state(&old.head)["state"], "closed");
    assert_eq!(state(&r.head)["state"], "landed", "{records:?}");
    assert_reopened_landing(&r, &main).await;
}

#[tokio::test]
async fn reopened_direct_land_needs_fresh_reviews_and_lands_once() {
    let (mut r, main) = Box::pin(lost_closure_checkpoint()).await;
    r.round().await;
    assert_closed_stage(&r, &main).await;
    reopen(&mut r, &main).await;
    let old = intent(&r).await;
    assert!(!direct_land(&r).await.outcome.is_landed());
    assert_eq!(intent(&r).await, old);
    assert_publication(&r, &main, false).await;
    r.review_at(7, &r.head, &main, SOL).await;
    let landed = direct_land(&r).await;
    assert!(landed.outcome.is_landed(), "{landed:?}");
    r.round().await;
    assert_eq!(
        direct_land(&r).await.outcome.kind(),
        crate::gate::Kind::AlreadyMerged
    );
    assert_reopened_landing(&r, &main).await;
}

#[tokio::test]
async fn reopened_head_waits_for_the_old_ask_and_recovers_a_failed_intent_write() {
    let (mut r, main) = Box::pin(lost_closure_checkpoint()).await;
    reopen(&mut r, &main).await;
    let old = intent(&r).await;
    r.review_at(7, &r.head, &main, SOL).await;
    let attempt = direct_land(&r).await;
    assert_eq!(attempt.outcome.kind(), crate::gate::Kind::Blocked);
    assert!(
        attempt
            .outcome
            .line
            .contains("previous Land ask still active")
    );
    assert_eq!(intent(&r).await, old);
    r.round().await;
    assert_closed_stage(&r, &main).await;
    Box::pin(retry_reopened_intent(&r, &main)).await;
}

async fn retry_reopened_intent(r: &Rig, main: &str) {
    let old = intent(r).await;
    r.ask().await;
    // Interrupt between the fenced archive and replacement intent writes.
    r.b.state_put("test.fault.intent", "1").await.unwrap();
    r.round().await;
    assert_eq!(intent(r).await, old);
    assert_eq!(
        crate::progress::closed_pushes(&r.b, "alpha", 7)
            .await
            .unwrap()[&old.head],
        main
    );
    assert_publication(r, main, false).await;
    r.b.state_del("test.fault.intent").await.unwrap();
    r.round().await;
    r.round().await;
    assert_reopened_landing(r, main).await;
}

#[tokio::test]
async fn direct_land_preserves_pending_closure_until_the_exact_merge_is_acknowledged() {
    let (r, main) = Box::pin(lost_closure_checkpoint()).await;
    let original = intent(&r).await;
    assert_eq!(
        direct_land(&r).await.outcome.kind(),
        crate::gate::Kind::Blocked
    );
    assert_eq!(intent(&r).await, original);
    assert_publication(&r, &main, false).await;
    r.fx.fake.state().pulls.get_mut(&7).unwrap().merged = Some(main.clone());
    assert!(direct_land(&r).await.outcome.is_landed());
    r.round().await;
    r.round().await;
    assert_eq!(r.records().await[0]["state"], "landed");
    assert_publication(&r, &main, true).await;
}

#[tokio::test]
async fn unchanged_closed_pull_finishes_replication_without_marking_or_blocking_a_peer() {
    let (mut r, main) = Box::pin(stopped_after_primary()).await;
    r.fx.fake.set(|repo| repo.issue(7).closed = true);
    r.round().await;
    assert_eq!(r.fx.repos.main(), main);
    assert_eq!(r.fx.repos.mirror_main(), main);
    assert_eq!(r.fx.repos.staged(7), None);
    assert_eq!(r.records().await[0]["state"], "closed");
    queue_peer(&mut r, &main).await;
    r.round().await;
    assert_landed_once(&r.fx, 8, &main);
    assert_eq!(r.fx.repos.landings(), 2);
    assert!(r.fx.fake.set(|repo| repo.issue(7).closed));
    assert_eq!(r.fx.fake.merged(7), None);
    assert_eq!(posts(&r), 0);
    assert!(logged(&r.b, 7).await.is_empty());
}

#[tokio::test]
async fn unchanged_head_requires_the_staged_sha_and_both_hosts_after_acknowledgement() {
    let r = failed_ack().await;
    let repos = &r.fx.repos;
    let main = repos.main();
    r.fx.fake.state().pulls.get_mut(&7).unwrap().merged = Some(repos.head(8));
    r.round().await;
    pending(&r, &main).await;
    r.fx.fake.state().pulls.get_mut(&7).unwrap().merged = Some(main.clone());
    for host in [&repos.mirror, &repos.forge] {
        git(host, &["update-ref", "refs/heads/main", &repos.base, &main]);
        r.round().await;
        assert_eq!(repos.staged(7).as_ref(), Some(&main));
        assert_eq!(r.records().await[0]["state"], "partial");
        assert!(logged(&r.b, 7).await.is_empty());
        git(host, &["update-ref", "refs/heads/main", &main, &repos.base]);
    }
    r.round().await;
    r.assert_once().await;
    assert_eq!(posts(&r), 1);
}

#[tokio::test]
async fn unchanged_head_retargeted_after_primary_cannot_repair_the_mirror() {
    let (r, main) = Box::pin(stopped_after_primary()).await;
    r.withdraw().await;
    retarget(&r);
    r.round().await;
    assert_eq!(r.fx.repos.mirror_main(), r.fx.repos.base);
    assert_eq!(posts(&r), 0);
    pending(&r, &main).await;
    r.fx.fake.state().pulls.get_mut(&7).unwrap().base_ref = None;
    r.round().await;
    r.assert_once().await;
}

#[tokio::test]
async fn base_only_retarget_after_both_pushes_releases_the_peer_on_restart() {
    let mut r = failed_ack().await;
    let repos = r.fx.repos.clone();
    let main = repos.main();
    let original = r.head.clone();
    retarget(&r);
    r.withdraw().await;
    queue_peer(&mut r, &main).await;
    for host in [&repos.mirror, &repos.forge] {
        git(host, &["update-ref", "refs/heads/main", &repos.base, &main]);
        r.round().await;
        assert_eq!(repos.staged(7).as_ref(), Some(&main));
        assert_eq!(
            repos.at(host, "refs/heads/main").as_ref(),
            Some(&repos.base)
        );
        assert!(logged(&r.b, 8).await.is_empty());
        git(host, &["update-ref", "refs/heads/main", &main, &repos.base]);
    }
    r.round().await;
    r.round().await;
    let records = r.records().await;
    let old = records.iter().find(|v| v["pr"] == 7).unwrap();
    assert_eq!(old["state"], "closed");
    assert_eq!(old["active"], false);
    assert!(old["reason"].as_str().unwrap().contains("retarget"));
    assert!(old["reason"].as_str().unwrap().contains(&main));
    assert_eq!(repos.staged(7), None);
    assert_eq!(repos.head(7), original);
    assert_eq!(
        r.fx.fake.state().pulls[&7].base_ref.as_deref(),
        Some("release")
    );
    assert!(!r.fx.fake.set(|repo| repo.issue(7).closed));
    assert_eq!(r.fx.fake.merged(7), None);
    assert_eq!(posts(&r), 1);
    assert!(logged(&r.b, 7).await.is_empty());
    assert_landed_once(&r.fx, 8, &main);
    assert_eq!(repos.landings(), 2);
}

#[tokio::test]
async fn retarget_during_last_read_stops_the_mark() {
    let r = failed_ack().await;
    let main = r.fx.repos.main();
    r.withdraw().await;
    let (held, resume) = r.hold_pull_read(2);
    let mut pass = Box::pin(r.round());
    tokio::select! {
        _ = &mut pass => panic!("missed final PR read"),
        result = held => result.unwrap(),
    }
    retarget(&r);
    resume.send(()).unwrap();
    pass.await;
    assert_eq!(posts(&r), 1);
    assert_eq!(r.fx.fake.merged(7), None);
    pending(&r, &main).await;
}

#[tokio::test]
async fn read_back_of_the_exact_sha_on_release_is_not_an_acknowledgement() {
    let r = failed_ack().await;
    let main = r.fx.repos.main();
    r.withdraw().await;
    let (held, resume) = r.hold_pull_read(3);
    let mut pass = Box::pin(r.round());
    tokio::select! {
        _ = &mut pass => panic!("missed read-back"),
        result = held => result.unwrap(),
    }
    assert_eq!(r.fx.fake.merged(7).as_ref(), Some(&main));
    retarget(&r);
    resume.send(()).unwrap();
    pass.await;
    pending(&r, &main).await;
    r.round().await;
    pending(&r, &main).await;
    assert_eq!(posts(&r), 2);
}

#[tokio::test]
async fn takeover_during_final_read_after_fresh_pushes_leaves_the_mark_to_the_successor() {
    use crate::land::check::dispatch_fixture::BEFORE_PRIMARY_CONFIRMATION;
    let r = Rig::new().await;
    r.receipt(&r.head).await;
    r.ask().await;
    let barrier = Arc::new(tokio::sync::Barrier::new(2));
    let mut pass = Box::pin(BEFORE_PRIMARY_CONFIRMATION.scope(barrier.clone(), r.round()));
    tokio::select! {
        _ = &mut pass => panic!("missed dispatch"),
        _ = barrier.wait() => {}
    }
    assert_ne!(r.fx.repos.main(), r.fx.repos.base);
    let (held, resume) = r.hold_pull_read(1);
    tokio::select! {
        _ = &mut pass => panic!("missed final PR read"),
        _ = async { barrier.wait().await; held.await.unwrap(); } => {}
    }
    let main = r.fx.repos.main();
    assert_ne!(main, r.fx.repos.base);
    assert_eq!(r.fx.repos.mirror_main(), main);
    let successor = take_over(&r).await;
    resume.send(()).unwrap();
    pass.await;
    successor.confirm("checking takeover").await.unwrap();
    assert_eq!(posts(&r), 0);
    assert_eq!(r.fx.repos.staged(7).as_ref(), Some(&main));
    assert!(logged(&r.b, 7).await.is_empty());
    successor.release().await;
    r.round().await;
    r.assert_once().await;
    assert_eq!(posts(&r), 1);
}

#[tokio::test]
async fn takeover_during_final_read_fences_the_mark_even_after_withdrawal() {
    for withdrawn in [true, false] {
        let r = failed_ack().await;
        let main = r.fx.repos.main();
        if withdrawn {
            r.withdraw().await;
        }
        // An open ask also has a queue confirmation before the two recovery reads.
        let (held, resume) = r.hold_pull_read(if withdrawn { 2 } else { 3 });
        let mut pass = Box::pin(r.round());
        tokio::select! {
            _ = &mut pass => panic!("missed final PR read"),
            result = held => result.unwrap(),
        }
        let successor = take_over(&r).await;
        resume.send(()).unwrap();
        pass.await;
        successor.confirm("checking takeover").await.unwrap();
        assert_eq!(posts(&r), 1);
        assert_eq!(r.fx.fake.merged(7), None);
        pending(&r, &main).await;
        successor.release().await;
        r.round().await;
        r.assert_once().await;
        assert_eq!(posts(&r), 2);
    }
}
