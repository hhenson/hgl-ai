use super::*;

async fn undiscovered() -> (MemoryHub, Arc<StdMutex<Forge>>) {
    let (bus, state, ingress) = lost_create().await;
    let c = at(&ingress, &state, RETURN);
    at(&ingress, &state, NEXT);
    state.lock().unwrap().fail_after_post = true;
    assert!(matches!(apply(&ingress, &c).await, Handled::Stuck(_)));
    state.lock().unwrap().fail_after_post = false;
    assert!(bus.stored().is_empty());
    (bus, state)
}

#[tokio::test(start_paused = true)]
async fn ready_first_keeps_the_claim_tip_across_discovery_and_restart() {
    let (bus, state) = undiscovered().await;
    // No hook or scan has opened this PR. The claim alone saw B83.
    let restarted = start(&bus, &state);
    let c = at(&restarted, &state, RETURN);
    {
        let mut f = state.lock().unwrap();
        f.timeline = json!([push(81, HEAD), push(82, RETURN)]);
        f.ref_updates = vec![RETURN];
    }
    assert!(matches!(apply(&restarted, &c).await, Handled::Stuck(_)));
    assert!(bus.stored().is_empty());
    // Restart again after the claim was transferred to PR tracking.
    reject_old_push(bus, state.clone(), false).await;
    assert_eq!(state.lock().unwrap().posts, 1);
}

#[tokio::test(start_paused = true)]
async fn first_publication_recovers_once_when_histories_explain_the_claim() {
    let (bus, state) = undiscovered().await;
    let restarted = start(&bus, &state);
    let c = at(&restarted, &state, RETURN);
    assert!(matches!(apply(&restarted, &c).await, Handled::Stuck(_)));
    // Here the next distinct tip really is C83 after B82.
    {
        let mut f = state.lock().unwrap();
        f.timeline = json!([push(81, HEAD), push(82, NEXT), push(83, RETURN)]);
        f.ref_updates = vec![NEXT, RETURN];
    }
    bus.cut("evt.forge.pr", 0);
    assert!(matches!(
        apply(&start(&bus, &state), &c).await,
        Handled::Stuck(_)
    ));
    let recovered = start(&bus, &state);
    assert_eq!(apply(&recovered, &c).await, Handled::Done);
    assert_eq!(apply(&recovered, &c).await, Handled::Done);
    let events = snapshots(&bus);
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].body["kind"], "pull-request-opened");
    assert_eq!(events[0].body["whole"], true);
    let about = events[0].env.about.as_ref().unwrap();
    assert_eq!(about.head.as_deref(), Some(RETURN));
    assert_eq!(about.issue, Some(12));
    assert_eq!(state.lock().unwrap().posts, 1);
}

#[tokio::test(start_paused = true)]
async fn a_newer_snapshot_of_the_published_head_survives_restart() {
    let (bus, state, ingress) = opened().await;
    let b = at(&ingress, &state, NEXT);
    // A83 shares A81's SHA but has a later provider revision. The
    // exact refs B82 and B84 cannot identify the visit by themselves.
    {
        let mut f = state.lock().unwrap();
        f.pulls[1]["head"]["sha"] = json!(HEAD);
        f.pulls[1]["updated_at"] = json!("2026-12-18T17:00:03Z");
    }
    assert!(matches!(apply(&ingress, &b).await, Handled::Stuck(_)));
    let restarted = start(&bus, &state);
    let current = at(&restarted, &state, NEXT);
    state.lock().unwrap().pulls[1]["updated_at"] = json!("2026-12-18T17:00:04Z");
    histories(&state, 82);
    let before = bus.stored().len();
    assert!(matches!(
        apply(&restarted, &current).await,
        Handled::Stuck(_)
    ));
    assert_eq!(bus.stored().len(), before);
    delivery(&restarted, sync_hook(&state)).await.unwrap();
    assert!(!snapshots(&bus).iter().any(|event| event.body["push"] == 82));
    histories(&state, 84);
    recover_on_distinct_head(&bus, &state, &restarted, &current, 84).await;
}

#[tokio::test(start_paused = true)]
async fn a_scan_at_the_claim_tip_cannot_retire_the_unverified_move() {
    let (bus, state) = undiscovered().await;
    let restarted = unlisted(&bus, &state);
    restarted.reconcile().await.unwrap();
    let events = snapshots(&bus);
    assert_eq!(events.len(), 1);
    let about = events[0].env.about.as_ref().unwrap();
    assert_eq!(about.issue, None);
    assert_eq!(about.head.as_deref(), Some(NEXT));
    reject_old_push(bus, state, false).await;
}

#[tokio::test(start_paused = true)]
async fn a_saved_create_number_also_preserves_the_first_deferred_tip() {
    let (bus, _) = MemoryHub::scripted();
    let state = Arc::new(StdMutex::new(Forge {
        fail_after_post: true,
        ..Default::default()
    }));
    let ingress = start(&bus, &state);
    assert!(matches!(
        apply(&ingress, &ready_note(&ingress)).await,
        Handled::Stuck(_)
    ));
    // The 201 was saved, but PR discovery still fails at B83.
    let b = at(&ingress, &state, NEXT);
    assert!(matches!(apply(&ingress, &b).await, Handled::Stuck(_)));
    state.lock().unwrap().fail_after_post = false;
    assert!(bus.stored().is_empty());
    reject_old_push(bus, state, false).await;
}

#[tokio::test(start_paused = true)]
async fn interrupted_claim_transfer_replays_from_the_last_saved_tip() {
    let key = format!(
        "doc.forge.last.{}",
        crate::fact::digest(&("demo", None::<u64>, 40, "open"))
    );
    // Stop before establishing PR tracking, before importing B, or
    // after importing B but before importing C. Retry with a fresh worker.
    for after in 0..=2 {
        let (bus, state) = undiscovered().await;
        let restarted = start(&bus, &state);
        let c = at(&restarted, &state, RETURN);
        {
            let mut f = state.lock().unwrap();
            f.timeline = json!([push(81, HEAD), push(82, RETURN)]);
            f.ref_updates = vec![RETURN];
        }
        bus.cut(&key, after);
        assert!(matches!(apply(&restarted, &c).await, Handled::Stuck(_)));
        assert!(bus.stored().is_empty());
        reject_old_push(bus, state, false).await;
    }
}
