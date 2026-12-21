use super::*;

const D: &str = RETURN;
const E: &str = "eeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee";

fn update(state: &StdMutex<Forge>, head: &'static str, row: Option<u64>) {
    let mut f = state.lock().unwrap();
    f.ref_updates.push(head);
    if let Some(id) = row {
        f.timeline.as_array_mut().unwrap().push(push(id, head));
    }
}

#[tokio::test(start_paused = true)]
async fn reclose_retains_the_provisional_tip_and_the_closing_head() {
    let (bus, state, ingress) = bound_after_empty_opening(8).await;
    delivery(&ingress, lifecycle(&state, "closed"))
        .await
        .unwrap();
    let _held = lifecycle(&state, "reopened");
    let d = at(&ingress, &state, D);
    update(&state, D, Some(85));
    state.lock().unwrap().unavailable = true;
    assert!(matches!(apply(&ingress, &d).await, Handled::Stuck(_)));
    state.lock().unwrap().unavailable = false;
    at(&ingress, &state, E);
    delivery(&ingress, lifecycle_at(&state, "closed", 87))
        .await
        .unwrap();
    let restarted = start(&bus, &state);
    let _held = lifecycle_at(&state, "reopened", 88);
    let current = at(&restarted, &state, D);
    let before = bus.stored().len();
    assert!(matches!(
        apply(&restarted, &current).await,
        Handled::Stuck(_)
    ));
    assert_eq!(bus.stored().len(), before);
    let seen = saved_progress(&restarted).await;
    assert_eq!(seen["through"], 82);
    assert_eq!(seen["moves"], json!([D, E, D]));
    {
        let mut f = state.lock().unwrap();
        f.timeline.as_array_mut().unwrap().insert(4, push(86, E));
        f.ref_updates.push(E);
    }
    update(&state, D, Some(89));
    recover_on_distinct_head(&bus, &state, &restarted, &current, 89).await;
}

#[tokio::test(start_paused = true)]
async fn a_closed_period_branch_update_keeps_later_signed_pushes_and_ready_in_order() {
    let (bus, state, ingress) = bound_after_empty_opening(8).await;
    delivery(&ingress, lifecycle(&state, "closed"))
        .await
        .unwrap();
    at(&ingress, &state, D);
    update(&state, D, None);
    delivery(&ingress, lifecycle(&state, "reopened"))
        .await
        .unwrap();
    for (id, head) in [(85, E), (86, FRESH)] {
        let restarted = start(&bus, &state);
        let ready = at(&restarted, &state, head);
        update(&state, head, Some(id));
        delivery(&restarted, sync_hook(&state)).await.unwrap();
        let recovered = start(&bus, &state);
        delivery(&recovered, sync_hook(&state)).await.unwrap();
        assert_eq!(apply(&recovered, &ready).await, Handled::Done);
        let seen = saved_progress(&recovered).await;
        assert_eq!(seen["through"], id);
        assert_eq!(seen["updates"], id - 82);
        let events = snapshots(&bus);
        assert_eq!(events.iter().filter(|e| e.body["push"] == id).count(), 1);
        let supplement = events.last().unwrap();
        assert_eq!(
            supplement.env.about.as_ref().unwrap().head.as_deref(),
            Some(head)
        );
        assert_eq!(supplement.body["whole"], true);
    }
}

#[tokio::test(start_paused = true)]
async fn a_closed_pr_can_verify_a_late_opener_sync_from_the_create_claim_alone() {
    let (bus, state, ingress) = empty_claim(7).await;
    first_change(&ingress, &state);
    state.lock().unwrap().timeline[0]["user"]["id"] = json!(7);
    let pull = state.lock().unwrap().pulls[1].clone();
    let sync = || {
        signed(
            "pull_request",
            json!({
                "repository":{"full_name":REPO}, "action":"synchronized",
                "sender":{"id":7}, "pull_request":pull
            }),
        )
    };
    assert!(snapshots(&bus).is_empty());
    let close = lifecycle(&state, "closed");
    delivery(&ingress, close).await.unwrap();
    let restarted = start(&bus, &state);
    state.lock().unwrap().pulls[1]["body"] = json!("another task");
    assert_eq!(
        delivery(&restarted, sync()).await,
        Err(StatusCode::BAD_GATEWAY)
    );
    assert!(
        !bus.writes()
            .iter()
            .any(|w| w.value["historical_push"] == 82)
    );
    state.lock().unwrap().pulls[1]["body"] = pull["body"].clone();
    delivery(&restarted, sync()).await.unwrap();
    delivery(&start(&bus, &state), sync()).await.unwrap();
    let events = snapshots(&bus);
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].body["kind"], "pull-request-closed");
    assert_eq!(
        bus.writes()
            .iter()
            .filter(|w| w.value["historical_push"] == 82)
            .count(),
        1
    );
}

#[tokio::test(start_paused = true)]
async fn only_an_ordered_closed_interval_can_explain_an_unmatched_update() {
    let (bus, state, ingress) = opened().await;
    let _close = lifecycle(&state, "closed");
    let _reopen = lifecycle(&state, "reopened");
    update(&state, D, None);
    update(&state, E, Some(85));
    let ready = at(&ingress, &state, E);
    // The reopen must follow the close and precede this push.
    for invalid in [82, 85] {
        state.lock().unwrap().timeline[2]["id"] = json!(invalid);
        assert!(matches!(apply(&ingress, &ready).await, Handled::Stuck(_)));
    }
    state.lock().unwrap().timeline[2]["id"] = json!(84);
    assert_eq!(apply(&ingress, &ready).await, Handled::Done);
    assert_eq!(snapshots(&bus).last().unwrap().body["push"], 85);
    // An open-period hole after 85 cannot use the earlier close.
    update(&state, NEXT, None);
    update(&state, FRESH, Some(87));
    let next = at(&ingress, &state, FRESH);
    assert!(matches!(apply(&ingress, &next).await, Handled::Stuck(_)));
    state
        .lock()
        .unwrap()
        .timeline
        .as_array_mut()
        .unwrap()
        .insert(4, push(86, NEXT));
    assert_eq!(apply(&start(&bus, &state), &next).await, Handled::Done);
    assert_eq!(snapshots(&bus).last().unwrap().body["push"], 87);
}

#[tokio::test(start_paused = true)]
async fn a_closed_period_visit_still_counts_for_a_same_second_return() {
    let (bus, state, ingress) = bound_after_empty_opening(8).await;
    delivery(&ingress, lifecycle(&state, "closed"))
        .await
        .unwrap();
    at(&ingress, &state, D);
    update(&state, D, None);
    delivery(&ingress, lifecycle(&state, "reopened"))
        .await
        .unwrap();
    update(&state, E, Some(85));
    update(&state, D, Some(86));
    let restarted = start(&bus, &state);
    let current = at(&restarted, &state, D);
    delivery(&restarted, sync_hook(&state)).await.unwrap();
    recover_on_distinct_head(&bus, &state, &restarted, &current, 86).await;
}

#[tokio::test(start_paused = true)]
async fn first_opener_push_after_reopen_matches_the_post_reopen_action() {
    let (bus, state, ingress) = empty_claim(7).await;
    {
        let mut f = state.lock().unwrap();
        f.opening = HEAD;
        f.ref_updates = vec![BASE];
    }
    delivery(&ingress, lifecycle(&state, "closed"))
        .await
        .unwrap();
    at(&ingress, &state, D);
    update(&state, D, None);
    delivery(&ingress, lifecycle(&state, "reopened"))
        .await
        .unwrap();
    let restarted = start(&bus, &state);
    let ready = at(&restarted, &state, E);
    update(&state, E, Some(85));
    let pull = {
        let mut f = state.lock().unwrap();
        f.timeline[2]["user"]["id"] = json!(7);
        f.pulls[1].clone()
    };
    let hook = signed(
        "pull_request",
        json!({
            "repository":{"full_name":REPO}, "action":"synchronized",
            "sender":{"id":7}, "pull_request":pull
        }),
    );
    delivery(&restarted, hook).await.unwrap();
    assert_eq!(snapshots(&bus).last().unwrap().body["push"], 85);
    assert_eq!(apply(&restarted, &ready).await, Handled::Done);
    assert_eq!(saved_progress(&restarted).await["updates"], 2);
}
