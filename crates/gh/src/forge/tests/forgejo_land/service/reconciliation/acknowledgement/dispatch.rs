//! Cross the service/direct Land boundary while the shared intent is unresolved.
use super::*;

#[tokio::test]
async fn service_can_finish_a_direct_landing_that_stopped_before_acknowledgement() {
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
    r.verdict(&main, "pass").await;
    r.ask().await;
    r.round().await;
    r.round().await;
    r.assert_once().await;
    assert_after_steps(&r, &main, true).await;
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
            let r = failed_ack().await;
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
    queue_peer(&mut r, &main).await;
    r.round().await;
    r.round().await;
    let records = r.records().await;
    let old = records.iter().find(|v| v["pr"] == 7).unwrap();
    assert_eq!(old["active"], false, "{old}");
    assert_eq!(old["state"], "waiting");
    assert_eq!(posts(&r), 0);
    assert_landed_once(&r.fx, 8, &main);
    assert_eq!(repos.landings(), before_peer + 1);
}
