//! Handoff at the service dispatch and acknowledgement boundaries.
use super::*;
use crate::lock::LandLock;
use std::time::Duration;
use tokio::sync::oneshot;

mod acknowledgement;

pub(super) async fn take_over(r: &Rig) -> LandLock {
    let old = r.b.lock_snapshot("lock.land.alpha").await.unwrap().unwrap();
    assert!(old.release_unchanged().await.unwrap());
    LandLock::acquire(&r.b, "alpha", "successor", Duration::ZERO)
        .await
        .unwrap()
}

async fn intent(r: &Rig) -> crate::progress::Progress {
    crate::progress::read(&r.b, r.fx.repo, 7)
        .await
        .unwrap()
        .unwrap()
}

#[tokio::test]
async fn takeover_during_dispatch_checks_stops_the_old_owner() {
    let r = staged_only().await;
    r.round().await;
    r.assert_once().await;
}

async fn staged_only() -> Rig {
    use crate::land::check::dispatch_fixture::BEFORE_HOLDS;
    let r = Rig::new().await;
    r.receipt(&r.head).await;
    r.ask().await;
    let barrier = Arc::new(tokio::sync::Barrier::new(2));
    let mut pass = Box::pin(BEFORE_HOLDS.scope(barrier.clone(), r.round()));
    tokio::select! {
        _ = &mut pass => panic!("missed the final hold read"),
        _ = barrier.wait() => {}
    }
    let successor = take_over(&r).await;
    let repos = &r.fx.repos;
    let staged = repos.staged(7).unwrap();
    assert_eq!(repos.main(), repos.base);
    tokio::join!(barrier.wait(), pass);
    successor.confirm("checking takeover").await.unwrap();
    assert_eq!(repos.main(), repos.base);
    assert_eq!(repos.mirror_main(), repos.base);
    assert_eq!(repos.staged(7), Some(staged));
    assert!(r.notices().await.is_empty());
    successor.release().await;
    r
}

#[tokio::test]
async fn takeover_during_acknowledgement_leaves_the_notice_to_the_successor() {
    lost_ownership_at_ack(true).await;
}

#[tokio::test]
async fn a_fenced_journal_write_cannot_fall_back_to_an_ask_checkpoint() {
    lost_ownership_at_ack(false).await;
}

async fn lost_ownership_at_ack(take_lease: bool) {
    let r = Rig::new().await;
    r.receipt(&r.head).await;
    r.ask().await;
    let (arrived, held) = oneshot::channel();
    let (resume, wait) = oneshot::channel();
    r.fx.fake
        .on(Method::Post, "pulls/7/merge", 1, Hook::Hold(arrived, wait));
    let mut pass = Box::pin(r.round());
    tokio::select! {
        _ = &mut pass => panic!("missed the acknowledgement"),
        result = held => result.unwrap(),
    }
    let repos = &r.fx.repos;
    let main = repos.main();
    let new = repos.push_to_pull(7);
    let successor = if take_lease {
        Some(take_over(&r).await)
    } else {
        // Move only the journal fence. A lease refresh still succeeds,
        // but the conditional journal write itself must report lease loss.
        crate::progress::put_for_test(&r.b, "alpha", 7, &intent(&r).await)
            .await
            .unwrap();
        None
    };
    resume.send(()).unwrap();
    pass.await;
    assert!(r.notices().await.is_empty());
    let active = &r.records().await[0];
    assert_eq!(active["active"], true);
    assert_eq!(active["state"], "waiting");
    let p = intent(&r).await;
    assert!(p.head_moved.is_none());
    assert_eq!(repos.staged(7).as_ref(), Some(&main));
    if let Some(successor) = successor {
        successor.confirm("checking takeover").await.unwrap();
        successor.release().await;
    }
    r.round().await;
    r.round().await;
    let notices = r.notices().await;
    assert_eq!(notices.len(), 1);
    assert!(notices[0].contains("reopen"));
    assert!(notices[0].contains(crate::short(&new)));
    assert_eq!(
        intent(&r).await.head_moved.unwrap().ask,
        p.service_ask.unwrap()
    );
    assert_eq!(repos.staged(7), None);
    assert_eq!(repos.landings(), 1);
    assert_eq!(repos.main(), main);
    assert_eq!(repos.mirror_main(), main);
}

fn primary(repos: &Repos, old: &str, new: &str) {
    git(&repos.forge, &["update-ref", "refs/heads/main", new, old]);
}

#[tokio::test]
async fn fresh_ask_cannot_replace_an_unconfirmed_dispatch() {
    let (mut r, key, main, new) = Box::pin(changed_open_pull_without_checkpoints()).await;
    let repos = &r.fx.repos;
    primary(repos, &main, &repos.base);
    r.round().await;
    assert_eq!(r.records().await[0]["state"], "partial");
    r.head = new;
    r.receipt(&r.head).await;
    r.verdict(&repos.base, "pass").await;
    r.ask().await;
    r.round().await;
    assert_eq!(repos.main(), repos.base);
    assert_eq!(repos.mirror_main(), main);
    assert_eq!(repos.staged(7).as_ref(), Some(&main));
    assert_eq!(intent(&r).await.service_ask.as_ref(), Some(&key));
    let records = r.records().await;
    assert_eq!(records.len(), 2);
    let replacement = records.iter().find(|v| v["head"] == r.head).unwrap();
    assert_eq!(replacement["state"], "waiting");
    assert_eq!(replacement["reason"], "awaiting reconciliation of #7");
    assert!(r.notices().await.is_empty());
    r.withdraw().await;
    primary(repos, &repos.base, &main);
    r.round().await;
    r.round().await;
    assert_eq!(intent(&r).await.head_moved.unwrap().ask, key);
    let notices = r.notices().await;
    assert_eq!(notices.len(), 1);
    assert!(notices[0].contains("left open"));
    assert_eq!(repos.landings(), 1);
    assert_eq!(repos.staged(7), None);
}

async fn stopped_after_primary() -> (Rig, String) {
    let r = Rig::new().await;
    r.receipt(&r.head).await;
    r.ask().await;
    let repos = &r.fx.repos;
    // Allow staging, but stop the second push at Git's ref transaction.
    let lock = repos.mirror.join("refs/heads/main.lock");
    std::fs::write(&lock, "").unwrap();
    r.round().await;
    std::fs::remove_file(lock).unwrap();
    let main = repos.main();
    assert_eq!(
        repos.parents(&repos.forge, &main),
        [repos.base.clone(), r.head.clone()]
    );
    assert_eq!(repos.mirror_main(), repos.base);
    assert_eq!(repos.staged(7).as_ref(), Some(&main));
    assert_eq!(r.fx.fake.merged(7), None);
    assert_eq!(r.records().await[0]["state"], "partial");
    (r, main)
}

#[tokio::test]
async fn restart_after_primary_finishes_the_unchanged_head_after_withdrawal() {
    let (r, main) = stopped_after_primary().await;
    r.withdraw().await;
    r.round().await;
    r.round().await;
    r.assert_once().await;
    assert_eq!(r.fx.repos.main(), main);
}

#[tokio::test]
async fn restart_after_primary_mirrors_the_old_head_and_releases_the_repository() {
    for withdraw in [true, false] {
        let (mut r, main) = Box::pin(stopped_after_primary()).await;
        let repos = &r.fx.repos;
        let owner = intent(&r).await.service_ask.unwrap();
        let replacement = repos.push_to_pull(7);
        if withdraw {
            r.withdraw().await;
        }
        r.round().await;
        r.round().await;
        assert_eq!(repos.mirror_main(), main);
        assert_eq!(repos.main(), main);
        assert_eq!(repos.landings(), 1);
        assert_eq!(repos.staged(7), None);
        let p = intent(&r).await;
        assert_eq!(p.head, r.head);
        assert_eq!(p.head_moved.unwrap().ask, owner);
        let record = &r.records().await[0];
        assert_eq!(record["state"], "head_moved");
        assert_eq!(record["active"], false);
        let notices = r.notices().await;
        let mut moves = notices.iter().filter(|n| n.contains("left open"));
        let notice = moves.next().unwrap();
        for sha in [&main, &r.head, &replacement] {
            assert!(notice.contains(crate::short(sha)), "{notice}");
        }
        assert!(moves.next().is_none());

        // A new ask on this repository can land without acknowledging #7.
        r.head = repos.head(8);
        crate::authors::record(&r.b, "alpha", 8, [8], [hgl_ai_proto::Family::Gpt])
            .await
            .unwrap();
        for reviewer in [SOL, ASTRA] {
            r.review_at(8, &r.head, &main, reviewer).await;
        }
        r.verdict_for(8, &r.head, &main, "pass").await;
        r.ask_for(8).await;
        r.round().await;
        assert_landed_once(&r.fx, 8, &main);
        assert_eq!(repos.landings(), 2);
        assert_eq!(r.fx.fake.merged(7), None);
        assert!(
            !r.fx
                .fake
                .calls()
                .iter()
                .any(|c| c.method == Method::Post && c.path.ends_with("/pulls/7/merge"))
        );
    }
}

#[tokio::test]
async fn closed_replacement_releases_a_waiting_peer_after_primary_only() {
    recover_closed_replacement(false).await;
}

#[tokio::test]
async fn closed_replacement_releases_a_waiting_peer_after_both_pushes() {
    recover_closed_replacement(true).await;
}

async fn recover_closed_replacement(mirrored: bool) {
    let (r, main) = Box::pin(stopped_after_primary()).await;
    let repos = &r.fx.repos;
    if mirrored {
        git(
            &repos.mirror,
            &["update-ref", "refs/heads/main", &main, &repos.base],
        );
    }
    let replacement = repos.push_to_pull(7);
    r.fx.fake.set(|repo| repo.issue(7).closed = true);
    assert_replacement_releases_peer(r, main, replacement, true).await;
}

fn retarget(r: &Rig) {
    r.fx.fake.state().pulls.get_mut(&7).unwrap().base_ref = Some("release".into());
}

#[tokio::test]
async fn retargeted_replacement_after_dispatch_does_not_block_the_checkpoint() {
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
    let replacement = r.fx.repos.push_to_pull(7);
    retarget(&r);
    tokio::join!(barrier.wait(), pass);
    let main = r.fx.repos.main();
    assert_eq!(r.fx.repos.mirror_main(), main);
    assert_eq!(r.fx.repos.parents(&r.fx.repos.forge, &main)[1], r.head);
    assert_eq!(r.records().await[0]["state"], "head_moved");
    assert_replacement_releases_peer(r, main, replacement, false).await;
}

#[tokio::test]
async fn retargeted_replacement_releases_a_waiting_peer_after_lost_checkpoints() {
    let (r, _, main, replacement) = Box::pin(changed_open_pull_without_checkpoints()).await;
    retarget(&r);
    assert_replacement_releases_peer(r, main, replacement, false).await;
}

#[tokio::test]
async fn retargeted_replacement_cannot_authorize_repair_or_override_a_conflicting_ack() {
    let (r, main) = Box::pin(stopped_after_primary()).await;
    let repos = &r.fx.repos;
    let replacement = repos.push_to_pull(7);
    retarget(&r);
    r.withdraw().await;
    r.round().await;
    assert_eq!(repos.mirror_main(), repos.base);
    assert_eq!(repos.staged(7).as_ref(), Some(&main));
    assert!(intent(&r).await.head_moved.is_none());
    assert_eq!(r.records().await[0]["state"], "partial");

    git(
        &repos.mirror,
        &["update-ref", "refs/heads/main", &main, &repos.base],
    );
    r.fx.fake.set(|repo| {
        let pull = repo.pulls.get_mut(&7).unwrap();
        pull.base_ref = None;
        pull.merged = Some(replacement);
    });
    r.round().await;
    assert_eq!(repos.staged(7).as_ref(), Some(&main));
    assert!(intent(&r).await.head_moved.is_none());
    assert_eq!(r.records().await[0]["state"], "partial");
    assert!(
        !r.notices()
            .await
            .iter()
            .any(|n| n.contains("before acknowledgement"))
    );
}

async fn queue_peer(r: &mut Rig, main: &str) {
    r.head = r.fx.repos.head(8);
    crate::authors::record(&r.b, "alpha", 8, [8], [hgl_ai_proto::Family::Gpt])
        .await
        .unwrap();
    for reviewer in [SOL, ASTRA] {
        r.review_at(8, &r.head, main, reviewer).await;
    }
    r.verdict_for(8, &r.head, main, "pass").await;
    r.ask_for(8).await;
}

async fn assert_replacement_releases_peer(
    mut r: Rig,
    main: String,
    replacement: String,
    closed: bool,
) {
    let original = r.head.clone();
    let owner = intent(&r).await.service_ask.unwrap();
    r.withdraw().await;
    queue_peer(&mut r, &main).await;
    let repos = &r.fx.repos;
    r.round().await;
    r.round().await;
    let p = intent(&r).await;
    assert_eq!(p.head, original);
    assert_eq!(p.head_moved.expect("old ask was not journaled").ask, owner);
    let records = r.records().await;
    let old = records.iter().find(|v| v["pr"] == 7).unwrap();
    assert_eq!(old["state"], "head_moved");
    assert_eq!(old["active"], false);
    assert_eq!(repos.staged(7), None);
    assert_landed_once(&r.fx, 8, &main);
    assert_eq!(repos.landings(), 2);
    assert_eq!(repos.head(7), replacement);
    assert_eq!(r.fx.fake.set(|repo| repo.issue(7).closed), closed);
    assert_eq!(
        r.fx.fake.state().pulls[&7].base_ref.as_deref(),
        (!closed).then_some("release")
    );
    assert_eq!(r.fx.fake.merged(7), None);
    assert!(
        !r.fx
            .fake
            .calls()
            .iter()
            .any(|c| c.method == Method::Post && c.path.ends_with("/pulls/7/merge"))
    );
    let notices = r.notices().await;
    let changes: Vec<_> = notices
        .iter()
        .filter(|n| n.contains("before acknowledgement"))
        .collect();
    assert_eq!(changes.len(), 1, "{notices:?}");
    let state = if closed {
        "closed unmerged"
    } else {
        "left open"
    };
    assert!(changes[0].contains(state), "{notices:?}");
    for sha in [&main, &original, &replacement] {
        assert!(changes[0].contains(crate::short(sha)));
    }
}

#[tokio::test]
async fn restart_after_primary_preserves_a_divergent_mirror_and_a_later_primary() {
    for closed in [false, true] {
        recover_divergent_mirror(closed).await;
    }
}

async fn recover_divergent_mirror(closed: bool) {
    let (r, main) = Box::pin(stopped_after_primary()).await;
    let repos = &r.fx.repos;
    repos.push_to_pull(7);
    r.fx.fake.set(|repo| repo.issue(7).closed = closed);
    let later = repos.advance_main();
    let divergent = repos.head(8);
    git(
        &repos.work,
        &[
            "push",
            "-q",
            repos.mirror.to_str().unwrap(),
            &format!("{divergent}:refs/heads/main"),
        ],
    );
    r.round().await;
    assert_eq!(repos.main(), later);
    assert_eq!(repos.mirror_main(), divergent);
    assert_eq!(repos.staged(7).as_ref(), Some(&main));
    assert!(intent(&r).await.head_moved.is_none());
    assert_eq!(r.records().await[0]["state"], "partial");

    // Once the divergence is reconciled, copy only the staged merge.
    git(
        &repos.mirror,
        &["update-ref", "refs/heads/main", &repos.base, &divergent],
    );
    r.round().await;
    assert_eq!(repos.main(), later);
    assert_eq!(repos.mirror_main(), main);
    assert_eq!(repos.staged(7), None);
    assert_eq!(r.fx.fake.merged(7), None);
    assert_eq!(r.fx.fake.set(|repo| repo.issue(7).closed), closed);
    assert_eq!(r.records().await[0]["state"], "head_moved");
}

async fn failed_ack() -> Rig {
    let r = Rig::new().await;
    r.receipt(&r.head).await;
    r.ask().await;
    r.fx.fake.on(
        Method::Post,
        "pulls/7/merge",
        1,
        Hook::Fail(Reply::new(500, "{}")),
    );
    r.round().await;
    assert_eq!(r.records().await[0]["state"], "partial");
    r
}

#[tokio::test]
async fn retry_and_withdrawal_wait_for_primary_even_with_the_same_head() {
    for withdrawn in [false, true] {
        let r = failed_ack().await;
        let repos = &r.fx.repos;
        let main = repos.main();
        if withdrawn {
            r.withdraw().await;
        }
        primary(repos, &main, &repos.base);
        r.round().await;
        assert_eq!(repos.main(), repos.base);
        assert_eq!(repos.mirror_main(), main);
        assert_eq!(repos.staged(7).as_ref(), Some(&main));
        assert_eq!(r.fx.fake.merged(7), None);
        assert!(logged(&r.b, 7).await.is_empty());
        let record = &r.records().await[0];
        assert_eq!(record["state"], "partial");
        assert_eq!(record["active"], true);
        primary(repos, &repos.base, &main);
        r.round().await;
        r.round().await;
        r.assert_once().await;
        assert_eq!(repos.main(), main);
        assert_eq!(repos.staged(7), None);
        assert!(r.notices().await.is_empty());
    }
}

#[tokio::test]
async fn partial_deferrals_refresh_the_check_without_moving_the_recovery_base() {
    let r = failed_ack().await;
    let repos = &r.fx.repos;
    let main = repos.main();
    let initial = intent(&r).await;
    r.b.state_put("hold", "2100-01-01T00:00:00Z").await.unwrap();
    r.at(60).await;
    let held = &r.records().await[0];
    assert_eq!(held["last_check"], "1970-01-01T00:01:00Z");
    assert_eq!(held["reason"], "forge hold");
    r.b.state_del("hold").await.unwrap();
    // Losing the stage must not divert recovery into a new report. Make
    // the original acknowledgement fail again while both mains hold it.
    git(
        &repos.mirror,
        &["update-ref", "-d", "refs/landing/7", &main],
    );
    r.fx.fake.on(
        Method::Post,
        "pulls/7/merge",
        2,
        Hook::Fail(Reply::new(502, "{}")),
    );
    r.at(120).await;
    let unread = &r.records().await[0];
    assert_eq!(unread["last_check"], "1970-01-01T00:02:00Z");
    assert_eq!(unread["reason"], "forge acknowledgement incomplete");
    for record in [held, unread] {
        assert_eq!(record["active"], true);
        assert_eq!(record["state"], "partial");
        assert_eq!(record["partial_since"], "1970-01-01T00:00:00Z");
        assert_eq!(record["main"], repos.base);
    }
    assert_eq!(intent(&r).await, initial);
    git(&repos.mirror, &["update-ref", "refs/landing/7", &main]);
    r.at(600).await;
    r.at(601).await;
    r.assert_once().await;
    assert_eq!(r.notices().await.len(), 1);
}

#[tokio::test]
async fn unread_carry_defers_a_target_or_batch_peer_until_a_healthy_read() {
    for target in [7, 8] {
        let mut r = Rig::new().await;
        r.s.gates.get_mut("alpha").unwrap().batch_landing = true;
        let repos = &r.fx.repos;
        let parent = repos.head(8);
        let main = repos.advance_main();
        git(&repos.work, &["checkout", "-q", "--detach", &parent]);
        git(
            &repos.work,
            &["merge", "--no-ff", "-m", "merge main", &main],
        );
        git(
            &repos.work,
            &[
                "push",
                "-q",
                repos.forge.to_str().unwrap(),
                "HEAD:refs/pull/8/head",
            ],
        );
        let merged = repos.head(8);
        crate::authors::record(&r.b, "alpha", 8, [8], [hgl_ai_proto::Family::Claude])
            .await
            .unwrap();
        r.review_for(8, &parent, SOL).await;
        r.verdict_for(8, &merged, &main, "pass").await;
        r.review_at(7, &r.head, &main, SOL).await;
        r.verdict(&main, "pass").await;
        if target == 8 {
            r.head = merged;
        }
        r.ask_for(target).await;
        let path = format!("git/trees/{parent}");
        r.fx.fake
            .on(Method::Get, &path, 1, Hook::Fail(Reply::new(502, "{}")));
        r.round().await;
        assert!(r.fx.fake.calls().iter().any(|c| c.path.ends_with(&path)));
        assert_eq!(repos.main(), main);
        assert_eq!(r.heartbeat().await["errors"], json!(["forge Git"]));
        assert_eq!(r.records().await[0]["state"], "waiting");
        assert!(r.notices().await.is_empty());
        r.round().await;
        let record = &r.records().await[0];
        assert_eq!(r.heartbeat().await["errors"], json!([]));
        assert!(
            record["reason"].as_str().unwrap().contains("also ready"),
            "{record}"
        );
        assert_eq!(repos.main(), main);
        if target == 7 {
            // The next commit is not a merge of main. The healthy check
            // now proves that #8 has no applicable receipt.
            let changed = repos.push_to_pull(8);
            r.verdict_for(8, &changed, &main, "pass").await;
            r.round().await;
            assert_eq!(r.heartbeat().await["errors"], json!([]));
            assert_landed_once(&r.fx, 7, &main);
        }
    }
}

#[tokio::test]
async fn another_service_with_an_older_snapshot_cannot_dispatch_a_peer() {
    let mut r = Rig::with_accounts(true).await;
    let repos = &r.fx.repos;
    r.receipt(&r.head).await;
    let peer = repos.head(8);
    crate::authors::record(&r.b, "alpha", 8, [8], [hgl_ai_proto::Family::Gpt])
        .await
        .unwrap();
    for reviewer in [SOL, ASTRA] {
        r.review_for(8, &peer, reviewer).await;
    }
    let original = std::mem::replace(&mut r.head, peer.clone());
    r.ask_for(8).await;
    r.head = original;

    // Service A has only #8 in its snapshot and has not acquired the lock.
    let (arrived, held) = oneshot::channel();
    let (resume, wait) = oneshot::channel();
    r.fx.fake
        .on(Method::Get, "pulls/8", 1, Hook::Hold(arrived, wait));
    let mut first = Box::pin(r.round());
    tokio::select! {
        _ = &mut first => panic!("missed confirmation"),
        result = held => result.unwrap(),
    }
    // Service B waits for #8's verdict and pushes #7 instead. Lose the ack.
    r.fx.fake.on(
        Method::Post,
        "pulls/7/merge",
        1,
        Hook::Fail(Reply::new(500, "{}")),
    );
    r.ask().await;
    r.round().await;
    let main = repos.main();
    assert_ne!(main, repos.base);
    assert_eq!(
        repos.staged(7).as_ref(),
        Some(&main),
        "{:?}",
        r.records().await
    );
    primary(repos, &main, &repos.base);
    r.verdict_for(8, &peer, &repos.base, "pass").await;
    resume.send(()).unwrap();
    first.await;
    assert_eq!(repos.main(), repos.base);
    assert_eq!(repos.mirror_main(), main);
    assert_eq!(repos.staged(7).as_ref(), Some(&main));
    assert_eq!(repos.staged(8), None);
    let records = r.records().await;
    let peer = records.iter().find(|v| v["pr"] == 8).unwrap();
    assert_eq!(peer["reason"], "awaiting reconciliation of #7");
}
