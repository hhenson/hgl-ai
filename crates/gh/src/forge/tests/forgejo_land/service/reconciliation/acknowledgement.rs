//! The stage, both main refs and the forge acknowledgement are distinct evidence.
use super::*;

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
    use crate::land::check::dispatch_fixture::BEFORE_HOLDS;
    let r = Rig::new().await;
    r.receipt(&r.head).await;
    r.ask().await;
    let barrier = Arc::new(tokio::sync::Barrier::new(2));
    let mut pass = Box::pin(BEFORE_HOLDS.scope(barrier.clone(), r.round()));
    tokio::select! {
        _ = &mut pass => panic!("missed dispatch"),
        _ = barrier.wait() => {}
    }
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
