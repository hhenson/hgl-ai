use super::*;

async fn closed() -> (MemoryHub, Arc<StdMutex<Forge>>, Arc<Ingress>) {
    let (bus, state, ingress) = bound_after_empty_opening(8).await;
    delivery(&ingress, lifecycle(&state, "closed"))
        .await
        .unwrap();
    (bus, state, ingress)
}

async fn reopen_without_push(scan: bool) -> (MemoryHub, Arc<StdMutex<Forge>>) {
    let (bus, state) = published_after_reopen(scan, &[E, NEXT]).await;
    let ingress = start(&bus, &state);
    delivery(&ingress, lifecycle_at(&state, "closed", 86))
        .await
        .unwrap();
    delivery(&ingress, lifecycle_at(&state, "reopened", 87))
        .await
        .unwrap();
    let progress = saved_progress(&ingress).await;
    assert_eq!(progress["through"], 85);
    assert_eq!(progress["verified_position"], json!([82, 1]));
    assert_eq!(progress["reopen_action"][0], 87);
    (bus, state)
}

async fn bind_after_second_reopen(scan: bool) {
    let (bus, state) = reopen_without_push(scan).await;
    // E85 still belongs to 83/84 even though the cursor now holds 87.
    bind_e(bus.clone(), state.clone()).await;

    let restarted = start(&bus, &state);
    let ready = fresh_head(&restarted, &state, 88);
    delivery(&restarted, sync_hook(&state)).await.unwrap();
    let replay = start(&bus, &state);
    delivery(&replay, sync_hook(&state)).await.unwrap();
    assert_eq!(apply(&replay, &ready).await, Handled::Done);
    let stored = bus.stored().len();
    let retry = start(&bus, &state);
    assert_eq!(apply(&retry, &ready).await, Handled::Done);
    assert_eq!(bus.stored().len(), stored);
    assert_eq!(
        saved_progress(&retry).await["verified_position"],
        json!([88, 5])
    );
    assert_eq!(
        snapshots(&bus)
            .iter()
            .filter(|e| e.body["push"] == 88)
            .count(),
        1
    );
}

#[tokio::test(start_paused = true)]
async fn signed_push_keeps_its_activity_pair_across_another_reopen() {
    bind_after_second_reopen(false).await;
}

#[tokio::test(start_paused = true)]
async fn scanned_push_keeps_its_activity_pair_across_another_reopen() {
    bind_after_second_reopen(true).await;
}

#[tokio::test(start_paused = true)]
async fn the_newer_pair_cannot_replace_either_missing_comment_id() {
    let (bus, state) = reopen_without_push(false).await;
    let before = bus.stored().len();
    for index in [0, 1] {
        let original = state.lock().unwrap().status_actions[index].2;
        state.lock().unwrap().status_actions[index].2 = 0;
        let restarted = start(&bus, &state);
        let ready = at(&restarted, &state, E);
        assert!(matches!(apply(&restarted, &ready).await, Handled::Stuck(_)));
        assert_eq!(bus.stored().len(), before);
        state.lock().unwrap().status_actions[index].2 = original;
    }
}

async fn delayed_reopen(scan: bool, evidence: bool) {
    let (bus, state, ingress) = closed().await;
    let reopen = lifecycle(&state, "reopened");
    // The branch has already returned to the closed head by delivery.
    // Only the activity ordering distinguishes this from a closed trip.
    update(&state, E, None);
    update(&state, NEXT, None);
    if !evidence {
        state.lock().unwrap().status_actions.clear();
    }
    delivery(&ingress, reopen).await.unwrap();
    let ready = at(&ingress, &state, E);
    update(&state, E, Some(85));
    publish_e(&bus, &state, &ingress, scan).await;
    let before = bus.stored().len();
    for _ in 0..2 {
        let restarted = start(&bus, &state);
        assert!(matches!(apply(&restarted, &ready).await, Handled::Stuck(_)));
        assert_eq!(
            saved_progress(&restarted).await["verified_position"],
            json!([82, 1])
        );
        assert_eq!(bus.stored().len(), before);
    }
    state
        .lock()
        .unwrap()
        .timeline
        .as_array_mut()
        .unwrap()
        .extend([push(86, NEXT), push(87, E)]);
    let fresh = fresh_head(&ingress, &state, 88);
    delivery(&start(&bus, &state), sync_hook(&state))
        .await
        .unwrap();
    let replay = start(&bus, &state);
    delivery(&replay, sync_hook(&state)).await.unwrap();
    assert_eq!(apply(&replay, &fresh).await, Handled::Done);
    let delivered = bus.stored().len();
    assert_eq!(apply(&start(&bus, &state), &fresh).await, Handled::Done);
    assert_eq!(bus.stored().len(), delivered);
    assert_eq!(
        saved_progress(&replay).await["verified_position"],
        json!([88, 5])
    );
    assert_eq!(
        snapshots(&bus)
            .iter()
            .filter(|e| e.body["push"] == 88)
            .count(),
        1
    );
}

#[tokio::test(start_paused = true)]
async fn signed_push_after_delayed_reopen_keeps_its_first_visit() {
    delayed_reopen(false, true).await;
}

#[tokio::test(start_paused = true)]
async fn scanned_push_after_delayed_reopen_keeps_its_first_visit() {
    delayed_reopen(true, true).await;
}

#[tokio::test(start_paused = true)]
async fn missing_status_actions_cannot_prove_a_closed_visit() {
    for scan in [false, true] {
        delayed_reopen(scan, false).await;
    }
}

#[tokio::test(start_paused = true)]
async fn the_activity_pair_can_catch_up_after_reopen_publication() {
    for scan in [false, true] {
        let (bus, state, ingress) = closed().await;
        update(&state, E, None);
        update(&state, NEXT, None);
        let reopen = lifecycle(&state, "reopened");
        // An action for another comment cannot locate this reopen.
        state.lock().unwrap().status_actions[1].2 = 79;
        delivery(&ingress, reopen).await.unwrap();
        let ready = at(&ingress, &state, E);
        update(&state, E, Some(85));
        publish_e(&bus, &state, &ingress, scan).await;
        let before = bus.stored().len();
        assert!(matches!(
            apply(&start(&bus, &state), &ready).await,
            Handled::Stuck(_)
        ));
        assert_eq!(before, bus.stored().len());
        state.lock().unwrap().status_actions[1].2 = 84;
        bind_e(bus, state).await;
    }
}

async fn transient_reopen_failure(timeline: bool) {
    for scan in [false, true] {
        let (bus, state, ingress) = closed().await;
        update(&state, E, None);
        update(&state, NEXT, None);
        let reopen = lifecycle(&state, "reopened");
        let replay = || {
            signed(
                "pull_request",
                json!({
                    "repository":{"full_name":REPO}, "action":"reopened",
                    "pull_request":state.lock().unwrap().pulls[1]
                }),
            )
        };
        {
            let mut f = state.lock().unwrap();
            f.activity_unavailable = !timeline;
            f.timeline_unavailable = timeline;
        }
        let before = bus.stored().len();
        if scan {
            let deferred = ingress.reconcile().await.unwrap();
            assert_eq!(deferred.len(), 1);
            assert_eq!(deferred[0].1, 40);
        } else {
            assert_eq!(
                delivery(&ingress, reopen).await,
                Err(StatusCode::BAD_GATEWAY)
            );
        }
        assert_eq!(bus.stored().len(), before);
        {
            let mut f = state.lock().unwrap();
            f.activity_unavailable = false;
            f.timeline_unavailable = false;
        }
        let restarted = start(&bus, &state);
        if scan {
            assert!(restarted.reconcile().await.unwrap().is_empty());
        } else {
            delivery(&restarted, replay()).await.unwrap();
        }
        let retry = start(&bus, &state);
        delivery(&retry, replay()).await.unwrap();
        at(&retry, &state, E);
        update(&state, E, Some(85));
        publish_e(&bus, &state, &retry, scan).await;
        bind_e(bus, state).await;
    }
}

#[tokio::test(start_paused = true)]
async fn a_failed_activity_read_preserves_the_closed_cursor_for_retry() {
    transient_reopen_failure(false).await;
}

#[tokio::test(start_paused = true)]
async fn a_failed_timeline_read_preserves_the_closed_cursor_for_retry() {
    transient_reopen_failure(true).await;
}
