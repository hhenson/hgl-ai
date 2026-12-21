use super::*;

fn histories(state: &StdMutex<Forge>, last: u64) {
    let mut f = state.lock().unwrap();
    f.ref_updates = [NEXT, HEAD]
        .into_iter()
        .cycle()
        .take((last - 81) as usize)
        .collect();
    f.timeline = json!(
        (81..=last)
            .map(|id| push(id, if id % 2 == 0 { NEXT } else { HEAD }))
            .collect::<Vec<_>>()
    );
}

#[tokio::test(start_paused = true)]
async fn delayed_same_sha_hook_cannot_resolve_a_later_live_visit() {
    for reconcile in [false, true] {
        let (bus, state, ingress) = opened().await;
        for (id, head) in [(82, NEXT), (83, HEAD)] {
            histories(&state, id);
            assert_eq!(
                apply(&ingress, &at(&ingress, &state, head)).await,
                Handled::Done
            );
        }
        // Live B at 86 and A at 87 both outrun the two histories.
        histories(&state, 84);
        at(&ingress, &state, NEXT);
        let delayed = sync_hook(&state);
        ingress.reconcile().await.unwrap();
        at(&ingress, &state, HEAD);
        ingress.reconcile().await.unwrap();

        let current = at(&ingress, &state, NEXT);
        histories(&state, 86);
        if reconcile {
            ingress.reconcile().await.unwrap();
        }
        assert!(matches!(apply(&ingress, &current).await, Handled::Stuck(_)));
        delivery(&ingress, delayed).await.unwrap();
        let restarted = start(&bus, &state);
        assert!(
            matches!(apply(&restarted, &current).await, Handled::Stuck(_)),
            "reconcile={reconcile}"
        );
        assert!(!snapshots(&bus).iter().any(|event| event.body["push"] == 86));

        histories(&state, 88);
        assert!(matches!(
            apply(&restarted, &current).await,
            Handled::Stuck(_)
        ));
        // A lagging activity feed must not spend the resolving delivery.
        state.lock().unwrap().ref_updates.truncate(5);
        assert_eq!(
            delivery(&restarted, sync_hook(&state)).await,
            Err(StatusCode::BAD_GATEWAY)
        );
        histories(&state, 88);
        if reconcile {
            let key = format!(
                "doc.forge.last.{}",
                crate::fact::digest(&("demo", None::<u64>, 40, "push"))
            );
            bus.cut(&key, 0);
            assert_eq!(
                delivery(&restarted, sync_hook(&state)).await,
                Err(StatusCode::SERVICE_UNAVAILABLE)
            );
        } else {
            delivery(&restarted, sync_hook(&state)).await.unwrap();
        }
        assert_eq!(snapshots(&bus).last().unwrap().body["push"], 88);
        assert_eq!(apply(&start(&bus, &state), &current).await, Handled::Done);
        let events = snapshots(&bus);
        assert_eq!(events.iter().filter(|e| e.body["push"] == 88).count(), 1);
        let bound = events.last().unwrap();
        assert_eq!(bound.body["kind"], "pull-request-opened");
        assert_eq!(bound.body["whole"], true);
        assert_eq!(
            bound.env.about.as_ref().unwrap().head.as_deref(),
            Some(NEXT)
        );
    }
}

#[tokio::test(start_paused = true)]
async fn later_activity_does_not_advance_the_count_for_an_earlier_pr_snapshot() {
    const THIRD: &str = "dddddddddddddddddddddddddddddddddddddddd";
    let (bus, state, ingress) = opened().await;
    at(&ingress, &state, NEXT);
    // The PR read returns B but by the history reads the ref is at C.
    {
        let mut f = state.lock().unwrap();
        f.ref_updates = vec![NEXT, THIRD];
        f.timeline = json!([push(81, HEAD), push(82, NEXT), push(83, THIRD)]);
    }
    ingress.reconcile().await.unwrap();
    assert_eq!(
        snapshots(&bus)
            .last()
            .unwrap()
            .env
            .about
            .as_ref()
            .unwrap()
            .head
            .as_deref(),
        Some(NEXT)
    );
    let current = at(&ingress, &state, THIRD);
    delivery(&ingress, sync_hook(&state)).await.unwrap();
    assert_eq!(snapshots(&bus).last().unwrap().body["push"], 83);
    assert_eq!(apply(&start(&bus, &state), &current).await, Handled::Done);
    let events = snapshots(&bus);
    let bound = events.last().unwrap();
    assert_eq!(bound.body["kind"], "pull-request-opened");
    assert_eq!(bound.body["whole"], true);
    assert_eq!(
        bound.env.about.as_ref().unwrap().head.as_deref(),
        Some(THIRD)
    );
}

#[tokio::test(start_paused = true)]
async fn lag_behind_both_visits_requires_independent_evidence_for_the_return() {
    delayed_return(false).await;
}

#[tokio::test(start_paused = true)]
async fn reconciling_the_return_does_not_let_a_delayed_hook_confirm_it() {
    delayed_return(true).await;
}

async fn delayed_return(reconcile: bool) {
    let (bus, state, ingress, delayed) = gap_after_83().await;
    let current = at(&ingress, &state, NEXT);
    histories(&state, 86);
    if reconcile {
        ingress.reconcile().await.unwrap();
    }
    assert!(matches!(apply(&ingress, &current).await, Handled::Stuck(_)));
    delivery(&ingress, delayed).await.unwrap();
    let restarted = start(&bus, &state);
    delivery(&restarted, sync_hook(&state)).await.unwrap();
    assert!(
        matches!(apply(&restarted, &current).await, Handled::Stuck(_)),
        "reconcile={reconcile}"
    );
    assert!(!snapshots(&bus).iter().any(|event| event.body["push"] == 86));
    histories(&state, 88);
    delivery(&restarted, sync_hook(&state)).await.unwrap();
    assert_eq!(snapshots(&bus).last().unwrap().body["push"], 88);
    assert_eq!(apply(&restarted, &current).await, Handled::Done);
}

#[tokio::test(start_paused = true)]
async fn a_proved_live_move_is_not_required_again_after_its_position() {
    let (bus, state, ingress) = opened().await;
    histories(&state, 82);
    at(&ingress, &state, NEXT);
    ingress.reconcile().await.unwrap();
    let back = at(&ingress, &state, HEAD);
    ingress.reconcile().await.unwrap();
    histories(&state, 83);
    delivery(&ingress, sync_hook(&state)).await.unwrap();
    let restarted = start(&bus, &state);
    delivery(&restarted, sync_hook(&state)).await.unwrap();
    assert_eq!(apply(&restarted, &back).await, Handled::Done);
    let events = snapshots(&bus);
    assert_eq!(events.iter().filter(|e| e.body["push"] == 83).count(), 1);
    assert_eq!(events.last().unwrap().body["whole"], true);
}

#[tokio::test(start_paused = true)]
async fn a_delayed_hook_cannot_recount_an_update_already_seen_by_a_live_read() {
    const D: &str = "dddddddddddddddddddddddddddddddddddddddd";
    const C: &str = "eeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee";
    let (bus, state, ingress) = opened().await;
    at(&ingress, &state, D);
    let delayed = sync_hook(&state);
    at(&ingress, &state, NEXT);
    {
        let mut f = state.lock().unwrap();
        f.timeline = json!([push(81, HEAD), push(82, D)]);
        f.ref_updates = vec![D, NEXT];
    }
    ingress.reconcile().await.unwrap();
    let current = at(&ingress, &state, C);
    {
        let mut f = state.lock().unwrap();
        let mut b = push(83, NEXT);
        b["user"]["id"] = json!(9);
        let mut c = push(84, C);
        c["user"]["id"] = json!(9);
        f.timeline = json!([push(81, HEAD), push(82, D), b, c]);
        f.ref_updates.push(C);
    }
    delivery(&ingress, delayed).await.unwrap();
    let latest = signed(
        "pull_request",
        json!({"repository":{"full_name":REPO}, "action":"synchronized",
        "sender":{"id":9}, "pull_request":state.lock().unwrap().pulls[1]}),
    );
    delivery(&ingress, latest).await.unwrap();
    let restarted = start(&bus, &state);
    assert_eq!(apply(&restarted, &current).await, Handled::Done);
    let events = snapshots(&bus);
    assert!(!events.iter().any(|event| event.body["push"] == 82));
    assert_eq!(events.last().unwrap().body["whole"], true);
}

async fn gap_after_83() -> (MemoryHub, Arc<StdMutex<Forge>>, Arc<Ingress>, Request) {
    let (bus, state, ingress) = opened().await;
    for (id, head) in [(82, NEXT), (83, HEAD)] {
        histories(&state, id);
        assert_eq!(
            apply(&ingress, &at(&ingress, &state, head)).await,
            Handled::Done
        );
    }
    // Neither live visit (B86, A87) has appeared in either history.
    at(&ingress, &state, NEXT);
    let early = sync_hook(&state);
    ingress.reconcile().await.unwrap();
    at(&ingress, &state, HEAD);
    ingress.reconcile().await.unwrap();
    (bus, state, ingress, early)
}

#[tokio::test(start_paused = true)]
async fn a_hook_seen_before_the_live_return_cannot_confirm_it() {
    let (bus, state, ingress, early) = gap_after_83().await;
    // Hook 84 was seen while the live head was still A at 87.
    histories(&state, 84);
    delivery(&ingress, early).await.unwrap();
    let current = at(&ingress, &state, NEXT);
    histories(&state, 86);
    delivery(&ingress, sync_hook(&state)).await.unwrap();
    let restarted = start(&bus, &state);
    assert!(matches!(
        apply(&restarted, &current).await,
        Handled::Stuck(_)
    ));
    assert!(!snapshots(&bus).iter().any(|event| event.body["push"] == 86));
    histories(&state, 88);
    delivery(&restarted, sync_hook(&state)).await.unwrap();
    assert_eq!(snapshots(&bus).last().unwrap().body["push"], 88);
    assert_eq!(apply(&restarted, &current).await, Handled::Done);
}
