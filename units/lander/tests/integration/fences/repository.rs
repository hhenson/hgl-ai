//! A second repository can hold every commit and the same PR number.
//! Only the mark chain tells the primaries apart (from w59's salvage).
use super::*;

async fn twins() -> Result<(Rig, Rig)> {
    let a = Rig::new().await?;
    let b = Rig::new().await?;
    assert_eq!(a.staged, b.staged);
    assert_eq!(a.visit, b.visit);
    assert_ne!(a.mark, b.mark);
    Ok((a, b))
}

async fn refuse_recovery(journal: &mut Journal, hub: &MemoryHub, wrong: &Remotes) -> Result<()> {
    let h = hub.connect("lander");
    let before = h.doc_get(KEY).await?.unwrap().value;
    let record = journal.record().unwrap().clone();
    let err = journal.recover(wrong).await.unwrap_err();
    assert!(
        err.to_string().contains("not bound to this primary"),
        "{err}"
    );
    assert_eq!(journal.record(), Some(&record));
    assert_eq!(h.doc_get(KEY).await?.unwrap().value, before);
    assert!(journal.queue().asks()[0].under_way);
    assert!(h.fetch(&record.landed_id()).await?.is_none());
    Ok(())
}

#[tokio::test]
async fn a_later_attempt_cannot_dispatch_to_another_primary() -> Result<()> {
    let (hub, _) = MemoryHub::scripted();
    let (a, b) = twins().await?;
    let (mut journal, peers) = ready(&hub, &a).await?;
    hub.cut(KEY, 3);
    let gate = peers.gate();
    let position = async || Ok(peers.events.len() as u64);
    assert!(
        journal
            .attempt(&a.remote, a.staged.clone(), a.mark.clone(), &gate, position)
            .await
            .is_err()
    );
    missed(&mut journal, &a).await?;
    let h = hub.connect("lander");
    let before = h.doc_get(KEY).await?.unwrap().value;
    let record = journal.record().unwrap().clone();
    let mark_b = b.remote.advance_mark().await?;
    let err = journal
        .attempt(&b.remote, b.staged.clone(), mark_b.clone(), &gate, position)
        .await
        .unwrap_err();
    assert!(
        err.to_string().contains("not bound to this primary"),
        "{err}"
    );
    assert_eq!(h.doc_get(KEY).await?.unwrap().value, before);
    assert_eq!(journal.record(), Some(&record));
    assert_eq!(b.primary.resolve_commit(MAIN).await?, b.staged.main);
    assert_eq!(b.primary.resolve_commit(MARK).await?, mark_b);
    let correct = a.restart().await?;
    let mark_a = correct.advance_mark().await?;
    let staged = correct
        .stage(34, &a.staged.main, &a.staged.head, Time::UNIX_EPOCH)
        .await?;
    assert_eq!(staged, a.staged);
    journal
        .attempt(&correct, staged, mark_a, &gate, position)
        .await?;
    assert_eq!(a.primary.resolve_commit(MAIN).await?, a.staged.merge);
    Ok(())
}

#[tokio::test]
async fn wrong_primary_cannot_erase_a_lost_success_or_publish_the_owed_event() -> Result<()> {
    let (hub, clock) = MemoryHub::scripted();
    let (a, b) = twins().await?;
    let (mut journal, peers) = ready(&hub, &a).await?;
    journal
        .attempt(
            &a.remote,
            a.staged.clone(),
            a.mark.clone(),
            &peers.gate(),
            async || Ok(peers.events.len() as u64),
        )
        .await?;
    // The success reply is lost. The record still says dispatched.
    let id = journal.record().unwrap().landed_id();
    let accepted = a.primary.resolve_commit(MARK).await?;
    assert_ne!(accepted, a.mark);
    drop(journal);
    clock.advance(TTL);
    let h = Arc::new(hub.connect("lander"));
    let mut next = Journal::acquire(h.clone(), "demo", "second", TTL).await?;
    refuse_recovery(&mut next, &hub, &b.restart().await?).await?;
    assert_eq!(b.primary.resolve_commit(MAIN).await?, b.staged.main);
    assert_eq!(b.primary.resolve_commit(MARK).await?, b.mark);
    assert_eq!(a.primary.resolve_commit(MAIN).await?, a.staged.merge);
    assert_eq!(a.primary.resolve_commit(MARK).await?, accepted);

    // A source move after acceptance cannot alter which primary landed.
    let later = commit(&a.primary, &[&a.staged.head], "later").await?;
    a.primary
        .run_checked(&["update-ref", SOURCE, &later], None, None)
        .await?;
    let correct = a.restart().await?;
    assert!(next.recover(&correct).await?.is_some());
    // The second host is brought up apart from that, and never from another primary.
    let merge = &a.staged.merge;
    b.remote.mirror_main(merge, &a.receiver).await?;
    let shown = b.remote.ws.remote_ref(&b.remote.mirror, MAIN).await?;
    assert_eq!(shown, None);
    correct.mirror_main(merge, &a.receiver).await?;
    assert_eq!(
        correct.ws.remote_ref(&correct.mirror, MAIN).await?,
        Some(a.staged.merge.clone())
    );
    // Even an identical merge on B cannot let B finish A's record.
    b.push(&b.remote, &b.staged, &b.mark).await?;
    let mark_b = b.primary.resolve_commit(MARK).await?;
    refuse_recovery(&mut next, &hub, &b.restart().await?).await?;
    assert!(next.finish(&b.restart().await?).await.is_err());
    assert_eq!(b.primary.resolve_commit(MARK).await?, mark_b);
    assert!(
        b.remote
            .ws
            .remote_ref(&b.remote.mirror, MAIN)
            .await?
            .is_none()
    );
    assert!(h.fetch(&id).await?.is_none());
    next.finish(&correct).await?;
    let event = h.fetch(&id).await?.unwrap();
    assert_eq!(event.body["merge"]["merge_commit"], a.staged.merge);
    assert!(next.recover(&correct).await?.is_none());
    assert!(next.queue().asks().is_empty());
    assert_eq!(
        hub.sent_calls()
            .iter()
            .filter(|(_, key)| key == &id)
            .count(),
        1
    );
    Ok(())
}

#[tokio::test]
async fn a_merge_on_another_primary_cannot_turn_a_miss_into_a_landing() -> Result<()> {
    let (hub, clock) = MemoryHub::scripted();
    let (a, b) = twins().await?;
    let (mut journal, peers) = ready(&hub, &a).await?;
    hub.cut(KEY, 3);
    assert!(
        journal
            .attempt(
                &a.remote,
                a.staged.clone(),
                a.mark.clone(),
                &peers.gate(),
                async || Ok(peers.events.len() as u64),
            )
            .await
            .is_err()
    );
    let id = journal.record().unwrap().landed_id();
    let mark_b = b.push(&b.remote, &b.staged, &b.mark).await?;
    drop(journal);
    clock.advance(TTL);
    let h = Arc::new(hub.connect("lander"));
    let mut next = Journal::acquire(h.clone(), "demo", "second", TTL).await?;
    refuse_recovery(&mut next, &hub, &b.restart().await?).await?;
    assert_eq!(b.primary.resolve_commit(MARK).await?, mark_b);
    assert_eq!(b.primary.resolve_commit(MAIN).await?, b.staged.merge);
    assert!(
        b.remote
            .ws
            .remote_ref(&b.remote.mirror, MAIN)
            .await?
            .is_none()
    );
    missed(&mut next, &a).await?;
    assert!(h.fetch(&id).await?.is_none());
    Ok(())
}

// A copy of the refs and objects of A. It holds the same marks,
// main and PR refs, but its receiver has another identity.
async fn stale_copy(r: &Rig) -> Result<(GitWorkspace, Remotes)> {
    let copy = GitWorkspace::new().await?;
    let source = r.primary.path().to_str().unwrap();
    copy.run_checked(
        &[
            "fetch",
            "--quiet",
            "--no-tags",
            "--",
            source,
            "+refs/*:refs/*",
        ],
        None,
        None,
    )
    .await?;
    for name in [MAIN, MARK, "refs/pull/34/head", SOURCE, VISIT] {
        assert_eq!(
            copy.resolve_commit(name).await?,
            r.primary.resolve_commit(name).await?
        );
    }
    receive(&copy).await?;
    let forge = GitEndpoint::unauthenticated(copy.path().to_str().unwrap());
    let remote = Remotes::new(forge, r.remote.mirror.clone()).await?;
    Ok((copy, remote))
}

// A's own workspace, whose forge endpoint now names the copy.
async fn redirect(a: &Rig, stale: &Remotes) -> Result<Remotes> {
    let mut remote = a.restart().await?;
    remote.forge = stale.forge.clone();
    Ok(remote)
}

async fn copy_refs(remote: &Remotes) -> Result<[Option<String>; 2]> {
    Ok([
        remote.ws.remote_ref(&remote.forge, MAIN).await?,
        remote.ws.remote_ref(&remote.forge, MARK).await?,
    ])
}

#[tokio::test]
async fn a_stale_copy_sharing_the_mark_cannot_settle_a_lost_success() -> Result<()> {
    let (hub, _) = MemoryHub::scripted();
    let a = Rig::new().await?;
    let (mut journal, peers) = ready(&hub, &a).await?;
    let (_copy, stale) = stale_copy(&a).await?;
    journal
        .attempt(
            &a.remote,
            a.staged.clone(),
            a.mark.clone(),
            &peers.gate(),
            async || Ok(peers.events.len() as u64),
        )
        .await?;
    // A accepted and the reply was lost. The copy still shows the saved
    // mark and the old main, which would otherwise read as a miss.
    let shown = copy_refs(&stale).await?;
    assert_eq!(shown, [Some(a.staged.main.clone()), Some(a.mark.clone())]);
    let id = journal.record().unwrap().landed_id();
    for _ in 0..2 {
        refuse_recovery(&mut journal, &hub, &stale).await?;
        assert_eq!(copy_refs(&stale).await?, shown);
    }
    let correct = a.restart().await?;
    assert!(journal.recover(&correct).await?.is_some());
    refuse_recovery(&mut journal, &hub, &stale).await?;
    assert!(journal.finish(&stale).await.is_err());
    assert_eq!(copy_refs(&stale).await?, shown);
    journal.finish(&correct).await?;
    assert!(hub.connect("lander").fetch(&id).await?.is_some());
    Ok(())
}

#[tokio::test]
async fn a_later_attempt_cannot_move_a_copy_of_the_primary() -> Result<()> {
    let (hub, _) = MemoryHub::scripted();
    let a = Rig::new().await?;
    let (mut journal, peers) = ready(&hub, &a).await?;
    hub.cut(KEY, 3);
    let gate = peers.gate();
    let position = async || Ok(peers.events.len() as u64);
    assert!(
        journal
            .attempt(&a.remote, a.staged.clone(), a.mark.clone(), &gate, position)
            .await
            .is_err()
    );
    missed(&mut journal, &a).await?;
    // The copy shares the chain, including the mark recovery advanced.
    let (_copy, stale) = stale_copy(&a).await?;
    let redirected = redirect(&a, &stale).await?;
    let shown = copy_refs(&stale).await?;
    let mark = shown[1].clone().unwrap();
    let h = hub.connect("lander");
    let before = h.doc_get(KEY).await?.unwrap();
    let record = journal.record().unwrap().clone();
    let on_a = copy_refs(&a.remote).await?;
    let asked = peers.adaptor.asked();
    for remote in [&stale, &redirected] {
        let staged = remote
            .stage(34, &a.staged.main, &a.staged.head, Time::UNIX_EPOCH)
            .await?;
        for _ in 0..2 {
            let err = journal
                .attempt(remote, staged.clone(), mark.clone(), &gate, position)
                .await
                .unwrap_err();
            assert!(
                err.to_string().contains("not bound to this primary"),
                "{err}"
            );
            assert_eq!(h.doc_get(KEY).await?.unwrap(), before);
            assert_eq!(journal.record(), Some(&record));
            // Nor is the forge asked to read the risk for a copy.
            assert_eq!(peers.adaptor.asked(), asked);
            assert_eq!(copy_refs(&stale).await?, shown);
            assert_eq!(copy_refs(&a.remote).await?, on_a);
        }
    }
    let correct = a.restart().await?;
    let staged = correct
        .stage(34, &a.staged.main, &a.staged.head, Time::UNIX_EPOCH)
        .await?;
    journal
        .attempt(&correct, staged, mark, &gate, position)
        .await?;
    assert_eq!(a.primary.resolve_commit(MAIN).await?, a.staged.merge);
    assert_eq!(copy_refs(&stale).await?, shown);
    Ok(())
}

#[tokio::test]
async fn a_workspace_redirected_to_a_copy_cannot_settle_a_lost_success() -> Result<()> {
    let (hub, _) = MemoryHub::scripted();
    let a = Rig::new().await?;
    let (mut journal, peers) = ready(&hub, &a).await?;
    let (_copy, stale) = stale_copy(&a).await?;
    journal
        .attempt(
            &a.remote,
            a.staged.clone(),
            a.mark.clone(),
            &peers.gate(),
            async || Ok(peers.events.len() as u64),
        )
        .await?;
    let id = journal.record().unwrap().landed_id();
    let redirected = redirect(&a, &stale).await?;
    let shown = copy_refs(&stale).await?;
    let on_a = copy_refs(&a.remote).await?;
    assert_eq!(on_a[0].as_ref(), Some(&a.staged.merge));
    for _ in 0..2 {
        refuse_recovery(&mut journal, &hub, &redirected).await?;
        assert_eq!(copy_refs(&stale).await?, shown);
        assert_eq!(copy_refs(&a.remote).await?, on_a);
    }
    let correct = a.restart().await?;
    assert!(journal.recover(&correct).await?.is_some());
    refuse_recovery(&mut journal, &hub, &redirected).await?;
    assert!(journal.finish(&redirected).await.is_err());
    assert_eq!(copy_refs(&stale).await?, shown);
    journal.finish(&correct).await?;
    assert!(hub.connect("lander").fetch(&id).await?.is_some());
    Ok(())
}

// The public Git entry point checks the saved identity itself, so it
// cannot report a miss from a copy even when called outside the journal.
#[tokio::test]
async fn resume_refuses_a_copy_or_redirected_endpoint_before_any_ref_action() -> Result<()> {
    let a = Rig::new().await?;
    let (_copy, stale) = stale_copy(&a).await?;
    let next = a.push(&a.remote, &a.staged, &a.mark).await?;
    let redirected = redirect(&a, &stale).await?;
    let shown = copy_refs(&stale).await?;
    let on_a = copy_refs(&a.remote).await?;
    assert_eq!(on_a, [Some(a.staged.merge.clone()), Some(next)]);
    let primary = a.receiver.as_str();
    for remote in [&redirected, &stale] {
        for _ in 0..2 {
            let err = remote
                .resume(&a.staged, &a.mark, primary)
                .await
                .unwrap_err();
            assert!(
                err.to_string().contains("not bound to this primary"),
                "{err}"
            );
            assert_eq!(copy_refs(&stale).await?, shown);
            assert_eq!(copy_refs(&a.remote).await?, on_a);
        }
    }
    assert!(
        a.remote
            .ws
            .remote_ref(&a.remote.mirror, MAIN)
            .await?
            .is_none()
    );
    let (_, landed) = a
        .restart()
        .await?
        .resume(&a.staged, &a.mark, primary)
        .await?;
    assert!(landed);
    Ok(())
}
