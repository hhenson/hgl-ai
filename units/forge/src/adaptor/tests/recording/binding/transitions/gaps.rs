use super::*;
mod first;
mod lost;
mod revisions;

// The same payload and REST responses also describe an unseen later
// cycle. Recovery requires a head with a single, distinct transition.
pub(super) async fn recover_on_distinct_head(
    bus: &MemoryHub,
    state: &Arc<StdMutex<Forge>>,
    ingress: &Ingress,
    ambiguous: &Message,
    last: u64,
) {
    assert!(matches!(apply(ingress, ambiguous).await, Handled::Stuck(_)));
    assert!(
        !snapshots(bus)
            .iter()
            .any(|event| event.body["push"] == last)
    );
    let fresh = fresh_head(ingress, state, last + 1);
    delivery(ingress, sync_hook(state)).await.unwrap();
    assert_eq!(snapshots(bus).last().unwrap().body["push"], last + 1);
    let restarted = start(bus, state);
    delivery(&restarted, sync_hook(state)).await.unwrap();
    assert_eq!(apply(&restarted, &fresh).await, Handled::Done);
    let events = snapshots(bus);
    assert_eq!(
        events.iter().filter(|e| e.body["push"] == last + 1).count(),
        1
    );
    let bound = events.last().unwrap();
    assert_eq!(bound.body["kind"], "pull-request-opened");
    assert_eq!(bound.body["whole"], true);
    assert_eq!(
        bound.env.about.as_ref().unwrap().head.as_deref(),
        Some(FRESH)
    );
}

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
        delivery(&restarted, sync_hook(&state)).await.unwrap();
        assert!(matches!(
            apply(&restarted, &current).await,
            Handled::Stuck(_)
        ));
        assert!(!snapshots(&bus).iter().any(|event| event.body["push"] == 88));
        // A lagging activity feed must not spend the resolving delivery.
        let fresh = fresh_head(&restarted, &state, 89);
        state.lock().unwrap().ref_updates.truncate(5);
        assert_eq!(
            delivery(&restarted, sync_hook(&state)).await,
            Err(StatusCode::BAD_GATEWAY)
        );
        histories(&state, 88);
        fresh_head(&restarted, &state, 89);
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
        assert_eq!(snapshots(&bus).last().unwrap().body["push"], 89);
        assert_eq!(apply(&start(&bus, &state), &fresh).await, Handled::Done);
        let events = snapshots(&bus);
        assert_eq!(events.iter().filter(|e| e.body["push"] == 89).count(), 1);
        let bound = events.last().unwrap();
        assert_eq!(bound.body["kind"], "pull-request-opened");
        assert_eq!(bound.body["whole"], true);
        assert_eq!(
            bound.env.about.as_ref().unwrap().head.as_deref(),
            Some(FRESH)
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
    recover_on_distinct_head(&bus, &state, &restarted, &current, 88).await;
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
    recover_on_distinct_head(&bus, &state, &restarted, &current, 88).await;
}

// Separate authors let the older A hook resolve even after B's row
// appears in the same second.
fn authored_histories(state: &StdMutex<Forge>, last: u64) {
    histories(state, last);
    let mut f = state.lock().unwrap();
    for row in f.timeline.as_array_mut().unwrap() {
        if matches!(row["id"].as_u64(), Some(85 | 87)) {
            row["user"]["id"] = json!(9);
        }
    }
}

fn a_hook(state: &StdMutex<Forge>) -> Request {
    let mut pull = state.lock().unwrap().pulls[1].clone();
    pull["head"]["sha"] = json!(HEAD);
    signed(
        "pull_request",
        json!({"repository":{"full_name":REPO}, "action":"synchronized",
        "sender":{"id":9}, "pull_request":pull}),
    )
}

#[tokio::test(start_paused = true)]
async fn first_pending_move_preserves_the_bound_head_for_return_detection() {
    let (bus, state, ingress, _) = gap_after_83().await;
    let current = at(&ingress, &state, HEAD);
    authored_histories(&state, 85);
    delivery(&ingress, a_hook(&state)).await.unwrap();
    let restarted = start(&bus, &state);
    assert!(matches!(
        apply(&restarted, &current).await,
        Handled::Stuck(_)
    ));
    assert!(!snapshots(&bus).iter().any(|event| event.body["push"] == 85));
    authored_histories(&state, 87);
    delivery(&restarted, a_hook(&state)).await.unwrap();
    recover_on_distinct_head(&bus, &state, &restarted, &current, 87).await;
}

#[tokio::test(start_paused = true)]
async fn delayed_pair_cannot_confirm_the_live_return() {
    delayed_pair(false, 86).await;
}

#[tokio::test(start_paused = true)]
async fn delayed_pair_cannot_confirm_the_scanned_return() {
    delayed_pair(true, 86).await;
}

#[tokio::test(start_paused = true)]
async fn extra_matching_rows_in_one_history_do_not_prove_the_return() {
    delayed_pair(true, 88).await;
}

#[tokio::test(start_paused = true)]
async fn a_scan_cannot_turn_a_lagging_prefix_into_a_visit_identity() {
    let (bus, state, ingress, _) = gap_after_83().await;
    let current = at(&ingress, &state, NEXT);
    histories(&state, 86);
    ingress.reconcile().await.unwrap();
    assert!(!snapshots(&bus).iter().any(|event| event.body["push"] == 86));
    let restarted = start(&bus, &state);
    histories(&state, 88);
    delivery(&restarted, sync_hook(&state)).await.unwrap();
    recover_on_distinct_head(&bus, &state, &restarted, &current, 88).await;
}

async fn delayed_pair(scan: bool, lagging: u64) {
    let (bus, state, ingress, delayed) = gap_after_83().await;
    let current = at(&ingress, &state, NEXT);
    authored_histories(&state, lagging);
    if scan {
        ingress.reconcile().await.unwrap();
    }
    delivery(&ingress, a_hook(&state)).await.unwrap();
    let restarted = start(&bus, &state);
    delivery(&restarted, delayed).await.unwrap();
    assert!(matches!(
        apply(&restarted, &current).await,
        Handled::Stuck(_)
    ));
    assert!(
        !snapshots(&bus)
            .iter()
            .any(|event| event.body["push"] == lagging)
    );
    authored_histories(&state, lagging + 2);
    delivery(&restarted, sync_hook(&state)).await.unwrap();
    recover_on_distinct_head(&bus, &state, &restarted, &current, lagging + 2).await;
}

#[tokio::test(start_paused = true)]
async fn failed_activity_lookup_does_not_pin_the_next_return() {
    failed_activity(false).await;
}

#[tokio::test(start_paused = true)]
async fn failed_activity_lookup_does_not_pin_the_next_scanned_return() {
    failed_activity(true).await;
}

async fn failed_activity(scan: bool) {
    let (bus, state, ingress, delayed) = gap_after_83().await;
    authored_histories(&state, 86);
    delivery(&ingress, delayed).await.unwrap();
    authored_histories(&state, 87);
    state.lock().unwrap().ref_updates.pop();
    assert_eq!(
        delivery(&ingress, a_hook(&state)).await,
        Err(StatusCode::BAD_GATEWAY)
    );

    let current = at(&ingress, &state, NEXT);
    authored_histories(&state, 88);
    // A different sender distinguishes the genuine 88 from a retry of
    // 86 even with identical head SHAs and provider timestamps.
    state.lock().unwrap().timeline[7]["user"]["id"] = json!(10);
    let genuine = || {
        signed(
            "pull_request",
            json!({"repository":{"full_name":REPO},
        "action":"synchronized", "sender":{"id":10},
        "pull_request":state.lock().unwrap().pulls[1]}),
        )
    };
    if scan {
        ingress.reconcile().await.unwrap();
    }
    delivery(&ingress, a_hook(&state)).await.unwrap();
    delivery(&ingress, sync_hook(&state)).await.unwrap();
    assert!(matches!(apply(&ingress, &current).await, Handled::Stuck(_)));
    delivery(&ingress, genuine()).await.unwrap();
    let restarted = start(&bus, &state);
    delivery(&restarted, genuine()).await.unwrap();
    recover_on_distinct_head(&bus, &state, &restarted, &current, 88).await;
}

#[tokio::test(start_paused = true)]
async fn advancing_prefixes_do_not_identify_the_live_visit() {
    let (bus, state, ingress, _) = gap_after_83().await;
    at(&ingress, &state, NEXT);
    let delayed = sync_hook(&state);
    // Two unobserved pushes leave the live SHA at B90. Both feeds
    // advance after restart but the signed B88 is still an old visit.
    at(&ingress, &state, HEAD);
    let current = at(&ingress, &state, NEXT);
    histories(&state, 86);
    assert!(matches!(apply(&ingress, &current).await, Handled::Stuck(_)));
    let restarted = start(&bus, &state);
    histories(&state, 88);
    delivery(&restarted, delayed).await.unwrap();
    assert!(!snapshots(&bus).iter().any(|event| event.body["push"] == 88));
    assert!(matches!(
        apply(&restarted, &current).await,
        Handled::Stuck(_)
    ));
}

#[tokio::test(start_paused = true)]
async fn ready_cannot_bind_a_return_before_the_second_scan() {
    let (bus, state, ingress) = opened().await;
    for (id, head) in [(82, NEXT), (83, HEAD)] {
        histories(&state, id);
        assert_eq!(
            apply(&ingress, &at(&ingress, &state, head)).await,
            Handled::Done
        );
    }
    // B86 has no row yet. Before a second scan, live A87 can already
    // match the older A85 at the end of both histories.
    at(&ingress, &state, NEXT);
    ingress.reconcile().await.unwrap();
    let current = at(&ingress, &state, HEAD);
    histories(&state, 85);
    let before = bus.stored().len();
    assert!(matches!(apply(&ingress, &current).await, Handled::Stuck(_)));
    assert_eq!(bus.stored().len(), before);
    // A scan must not erase the pending move on a matching prefix.
    ingress.reconcile().await.unwrap();
    let restarted = start(&bus, &state);
    delivery(&restarted, sync_hook(&state)).await.unwrap();
    assert!(matches!(
        apply(&restarted, &current).await,
        Handled::Stuck(_)
    ));
    histories(&state, 87);
    recover_on_distinct_head(&bus, &state, &restarted, &current, 87).await;
    // The verified distinct transition ends this gap. A subsequent
    // ordinary push can reuse the SHA and bind a new comparison.
    let again = at(&restarted, &state, HEAD);
    {
        let mut f = state.lock().unwrap();
        f.timeline.as_array_mut().unwrap().push(push(89, HEAD));
        f.ref_updates.push(HEAD);
    }
    assert_eq!(apply(&restarted, &again).await, Handled::Done);
    assert_eq!(snapshots(&bus).last().unwrap().body["push"], 89);
}

#[tokio::test(start_paused = true)]
async fn deferred_ready_remembers_the_reversal_across_restart() {
    let (bus, state, ingress) = opened().await;
    at(&ingress, &state, NEXT);
    ingress.reconcile().await.unwrap();
    let back = at(&ingress, &state, HEAD);
    assert!(matches!(apply(&ingress, &back).await, Handled::Stuck(_)));

    // The PR cursor still says B. A deferred Ready was the only live
    // observation of A before this B, so B82 cannot prove the new B.
    let restarted = start(&bus, &state);
    let again = at(&restarted, &state, NEXT);
    histories(&state, 82);
    assert!(matches!(apply(&restarted, &again).await, Handled::Stuck(_)));
    histories(&state, 84);
    delivery(&restarted, sync_hook(&state)).await.unwrap();
    recover_on_distinct_head(&bus, &state, &restarted, &again, 84).await;
}

#[tokio::test(start_paused = true)]
async fn a_head_repeated_only_in_the_ref_history_cannot_end_the_gap() {
    const THIRD: &str = "dddddddddddddddddddddddddddddddddddddddd";
    let (bus, state, ingress, _) = gap_after_83().await;
    histories(&state, 87);
    let current = at(&ingress, &state, THIRD);
    {
        let mut f = state.lock().unwrap();
        // The first C has no target in the timeline. Its branch activity
        // still makes the later C ambiguous.
        let mut empty = push(88, THIRD);
        empty["body"] = json!(json!({"is_force_push":false,"commit_ids":[]}).to_string());
        empty["user"]["id"] = json!(9);
        f.timeline
            .as_array_mut()
            .unwrap()
            .extend([empty, push(89, HEAD), push(90, THIRD)]);
        f.ref_updates.extend([THIRD, HEAD, THIRD]);
    }
    delivery(&ingress, sync_hook(&state)).await.unwrap();
    recover_on_distinct_head(&bus, &state, &ingress, &current, 90).await;
}

#[tokio::test(start_paused = true)]
async fn first_deferred_ready_keeps_the_missing_move_across_restart() {
    let (bus, state, ingress) = opened().await;
    deferred_move(bus, state, ingress).await;
}

async fn lost_create() -> (MemoryHub, Arc<StdMutex<Forge>>, Arc<Ingress>) {
    let (bus, _) = MemoryHub::scripted();
    let state = Arc::new(StdMutex::new(Forge {
        lose_reply: true,
        ..Default::default()
    }));
    let ingress = start(&bus, &state);
    assert!(matches!(
        apply(&ingress, &ready_note(&ingress)).await,
        Handled::Stuck(_)
    ));
    (bus, state, ingress)
}

async fn unbound_opening() -> (MemoryHub, Arc<StdMutex<Forge>>, Arc<Ingress>) {
    let (bus, state, ingress) = lost_create().await;
    ingress.reconcile().await.unwrap();
    let events = snapshots(&bus);
    assert_eq!(events.len(), 1);
    let about = events[0].env.about.as_ref().unwrap();
    assert_eq!(about.issue, None);
    assert_eq!(about.head.as_deref(), Some(HEAD));
    (bus, state, ingress)
}

#[tokio::test(start_paused = true)]
async fn unbound_opening_keeps_the_first_deferred_move_across_restart() {
    let (bus, state, ingress) = unbound_opening().await;
    deferred_move(bus, state, ingress).await;
}

const RETURN: &str = "dddddddddddddddddddddddddddddddddddddddd";

#[tokio::test(start_paused = true)]
async fn a_disagreeing_index_can_be_a_newer_visit_between_exact_reads() {
    let (bus, state, ingress) = opened().await;
    let b = at(&ingress, &state, NEXT);
    // B82 and B84 are indistinguishable at the ref endpoint. Only the
    // PR snapshot witnesses C83, and neither history includes it yet.
    state.lock().unwrap().pulls[1]["head"]["sha"] = json!(RETURN);
    assert!(matches!(apply(&ingress, &b).await, Handled::Stuck(_)));
    let restarted = start(&bus, &state);
    let current = at(&restarted, &state, NEXT);
    histories(&state, 82);
    let before = bus.stored().len();
    assert!(matches!(
        apply(&restarted, &current).await,
        Handled::Stuck(_)
    ));
    assert_eq!(bus.stored().len(), before);
    delivery(&restarted, sync_hook(&state)).await.unwrap();
    assert!(!snapshots(&bus).iter().any(|event| event.body["push"] == 82));
    {
        let mut f = state.lock().unwrap();
        f.ref_updates.extend([RETURN, NEXT]);
        f.timeline
            .as_array_mut()
            .unwrap()
            .extend([push(83, RETURN), push(84, NEXT)]);
    }
    recover_on_distinct_head(&bus, &state, &restarted, &current, 84).await;
}

#[tokio::test(start_paused = true)]
async fn history_can_explain_an_unseen_index_head_before_the_exact_tip() {
    let (bus, state, ingress) = opened().await;
    let b = at(&ingress, &state, NEXT);
    state.lock().unwrap().pulls[1]["head"]["sha"] = json!(RETURN);
    assert!(matches!(apply(&ingress, &b).await, Handled::Stuck(_)));
    // Both histories now explain the mismatch as C82 followed by B83.
    // Requiring B -> C -> B would manufacture a second visit to B.
    let restarted = start(&bus, &state);
    let current = at(&restarted, &state, NEXT);
    {
        let mut f = state.lock().unwrap();
        f.ref_updates = vec![RETURN, NEXT];
        f.timeline = json!([push(81, HEAD), push(82, RETURN), push(83, NEXT)]);
    }
    assert_eq!(apply(&restarted, &current).await, Handled::Done);
    let events = snapshots(&bus);
    assert_eq!(events.last().unwrap().body["push"], 83);
    assert_eq!(events.last().unwrap().body["whole"], true);
}

#[tokio::test(start_paused = true)]
async fn expired_legacy_return_is_not_the_original_opening() {
    let (bus, state, ingress) = opened().await;
    // The last published head is B83, even though both histories end
    // at D82. Its expired cursor no longer contains the head.
    {
        let mut f = state.lock().unwrap();
        f.ref_updates = vec![RETURN];
        f.timeline = json!([push(81, HEAD), push(82, RETURN)]);
    }
    at(&ingress, &state, NEXT);
    ingress.reconcile().await.unwrap();
    legacy_cursor(&ingress, true).await;
    let a = at(&ingress, &state, HEAD);
    state.lock().unwrap().unavailable = true;
    assert!(matches!(apply(&ingress, &a).await, Handled::Stuck(_)));
    state.lock().unwrap().unavailable = false;
    let restarted = start(&bus, &state);
    let d = at(&restarted, &state, RETURN);
    let before = bus.stored().len();
    assert!(matches!(apply(&restarted, &d).await, Handled::Stuck(_)));
    assert_eq!(bus.stored().len(), before);
    {
        let mut f = state.lock().unwrap();
        f.ref_updates.extend([NEXT, HEAD, RETURN]);
        f.timeline.as_array_mut().unwrap().extend([
            push(83, NEXT),
            push(84, HEAD),
            push(85, RETURN),
        ]);
    }
    recover_on_distinct_head(&bus, &state, &restarted, &d, 85).await;
}

#[tokio::test(start_paused = true)]
async fn failed_pr_discovery_preserves_the_tip_after_lost_create() {
    failed_discovery(false).await;
}

#[tokio::test(start_paused = true)]
async fn delayed_hook_replays_the_tip_saved_before_pr_discovery() {
    failed_discovery(true).await;
}

async fn failed_discovery(hook_first: bool) {
    let (bus, state, ingress) = unbound_opening().await;
    let c = at(&ingress, &state, RETURN);
    let delayed = sync_hook(&state);
    at(&ingress, &state, NEXT);
    state.lock().unwrap().fail_after_post = true;
    assert!(matches!(apply(&ingress, &c).await, Handled::Stuck(_)));
    state.lock().unwrap().fail_after_post = false;
    if hook_first {
        let restarted = unlisted(&bus, &state);
        at(&restarted, &state, RETURN);
        {
            let mut f = state.lock().unwrap();
            f.timeline = json!([push(81, HEAD), push(82, RETURN)]);
            f.ref_updates = vec![RETURN];
        }
        delivery(&restarted, delayed).await.unwrap();
        assert!(!snapshots(&bus).iter().any(|event| event.body["push"] == 82));
    }
    reject_old_push(bus, state.clone(), false).await;
    assert_eq!(state.lock().unwrap().posts, 1);
}

#[tokio::test(start_paused = true)]
async fn ready_does_not_count_a_lagging_pr_as_two_more_moves() {
    lagging_index(false).await;
}

#[tokio::test(start_paused = true)]
async fn startup_does_not_rewind_to_the_lagging_pr_between_ready_attempts() {
    lagging_index(true).await;
}

async fn lagging_index(scan: bool) {
    let (bus, state, ingress) = opened().await;
    let b = at(&ingress, &state, NEXT);
    assert!(matches!(apply(&ingress, &b).await, Handled::Stuck(_)));
    let c = at(&ingress, &state, RETURN);
    state.lock().unwrap().pulls[1]["head"]["sha"] = json!(NEXT);
    // The ref is at C83 throughout Ready, while the PR still shows B82.
    assert!(matches!(apply(&ingress, &c).await, Handled::Stuck(_)));
    let restarted = start(&bus, &state);
    if scan {
        let before = bus.stored().len();
        let scan = unlisted(&bus, &state);
        let deferred = scan.reconcile().await.unwrap();
        assert_eq!(deferred.len(), 1);
        assert_eq!(deferred[0].1, 40);
        assert_eq!(
            delivery(&scan, sync_hook(&state)).await,
            Err(StatusCode::BAD_GATEWAY)
        );
        assert_eq!(bus.stored().len(), before);
    }
    {
        let mut f = state.lock().unwrap();
        f.pulls[1]["head"]["sha"] = json!(RETURN);
        f.timeline = json!([push(81, HEAD), push(82, NEXT), push(83, RETURN)]);
        f.ref_updates = vec![NEXT, RETURN];
    }
    delivery(&restarted, sync_hook(&state)).await.unwrap();
    assert_eq!(apply(&restarted, &c).await, Handled::Done);
    let events = snapshots(&bus);
    assert_eq!(events.iter().filter(|e| e.body["push"] == 83).count(), 1);
    let bound = events.last().unwrap();
    assert_eq!(
        bound.env.about.as_ref().unwrap().head.as_deref(),
        Some(RETURN)
    );
    assert_eq!(bound.body["whole"], true);
}

#[tokio::test(start_paused = true)]
async fn lost_create_reply_keeps_a_stale_readys_tip_across_restart() {
    let (bus, state, ingress) = unbound_opening().await;
    let c = at(&ingress, &state, RETURN);
    at(&ingress, &state, NEXT);
    assert!(matches!(apply(&ingress, &c).await, Handled::Refused(_)));
    reject_old_push(bus, state.clone(), false).await;
    assert_eq!(state.lock().unwrap().posts, 1);
}

#[tokio::test(start_paused = true)]
async fn stale_ready_keeps_the_final_branch_tip_across_restart() {
    let (bus, state, ingress) = opened().await;
    let c = at(&ingress, &state, RETURN);
    // The PR endpoint still has C82. Only the final exact ref read sees B83.
    state.lock().unwrap().move_during_compare = true;
    assert!(matches!(apply(&ingress, &c).await, Handled::Refused(_)));
    state.lock().unwrap().move_during_compare = false;
    reject_old_push(bus, state, false).await;
}

#[tokio::test(start_paused = true)]
async fn stale_ready_keeps_the_initial_branch_tip_across_restart() {
    let (bus, state, ingress) = opened().await;
    let c = at(&ingress, &state, RETURN);
    state.lock().unwrap().head = NEXT;
    assert!(matches!(apply(&ingress, &c).await, Handled::Refused(_)));
    reject_old_push(bus, state, false).await;
}

#[tokio::test(start_paused = true)]
async fn failed_comparison_keeps_the_confirmed_branch_tip_across_restart() {
    let (bus, state, ingress) = opened().await;
    at(&ingress, &state, RETURN);
    let b = at(&ingress, &state, NEXT);
    state.lock().unwrap().unavailable = true;
    assert!(matches!(apply(&ingress, &b).await, Handled::Stuck(_)));
    state.lock().unwrap().unavailable = false;
    reject_old_push(bus, state, false).await;
}

async fn deferred_scan(ingress: &Ingress, state: &StdMutex<Forge>) {
    state.lock().unwrap().pull_unavailable = true;
    let deferred = ingress.reconcile().await.unwrap();
    state.lock().unwrap().pull_unavailable = false;
    assert_eq!(deferred.len(), 1);
    assert_eq!(deferred[0].1, 40);
}

#[tokio::test(start_paused = true)]
async fn legacy_opening_keeps_the_first_move_despite_deferred_scans() {
    legacy_move(false).await;
}

#[tokio::test(start_paused = true)]
async fn expired_legacy_opening_keeps_the_first_move_despite_deferred_scans() {
    legacy_move(true).await;
}

async fn legacy_cursor(ingress: &Ingress, expired: bool) -> String {
    let key = format!(
        "doc.forge.last.{}",
        crate::fact::digest(&("demo", None::<u64>, 40, "open"))
    );
    let saved = ingress.hub.doc_get(&key).await.unwrap().unwrap();
    let mut legacy = json!({"id":saved.value["id"],"value":saved.value["value"]});
    if expired {
        legacy["id"] = json!("forge-expired");
    }
    ingress
        .hub
        .doc_update(&key, legacy, saved.revision)
        .await
        .unwrap();
    key
}

#[tokio::test(start_paused = true)]
async fn expired_legacy_opening_is_not_a_post_opening_move() {
    let (bus, state, ingress) = opened().await;
    legacy_cursor(&ingress, true).await;
    // The exact A81 observation survives, but comparison fails before
    // the PR snapshot can confirm that the legacy digest still matches.
    state.lock().unwrap().unavailable = true;
    assert!(matches!(
        apply(&ingress, &ready_note(&ingress)).await,
        Handled::Stuck(_)
    ));
    state.lock().unwrap().unavailable = false;
    let restarted = start(&bus, &state);
    let b = at(&restarted, &state, NEXT);
    histories(&state, 82);
    delivery(&restarted, sync_hook(&state)).await.unwrap();
    record::anchors::once(&restarted).await;
    assert_eq!(apply(&restarted, &b).await, Handled::Done);
    let events = snapshots(&bus);
    assert_eq!(events.iter().filter(|e| e.body["push"] == 82).count(), 1);
    let bound = events.last().unwrap();
    assert_eq!(
        bound.env.about.as_ref().unwrap().head.as_deref(),
        Some(NEXT)
    );
    assert_eq!(bound.body["whole"], true);
}

async fn legacy_move(expired: bool) {
    let (bus, state, ingress) = opened().await;
    let key = legacy_cursor(&ingress, expired).await;
    let restarted = start(&bus, &state);
    at(&restarted, &state, RETURN);
    let b = at(&restarted, &state, NEXT);
    deferred_scan(&restarted, &state).await;
    assert!(matches!(apply(&restarted, &b).await, Handled::Stuck(_)));
    let observed = restarted.hub.doc_get(&key).await.unwrap().unwrap();
    reject_old_push(bus, state, true).await;
    assert_eq!(observed.value["observed_head"], NEXT);
    if expired {
        assert!(observed.value.get("open_head").is_none());
    } else {
        assert_eq!(observed.value["open_head"], HEAD);
    }
}

async fn deferred_move(bus: MemoryHub, state: Arc<StdMutex<Forge>>, ingress: Arc<Ingress>) {
    // C82, B83 and C84 outrun the histories. Only Ready sees B83.
    at(&ingress, &state, RETURN);
    let b = at(&ingress, &state, NEXT);
    assert!(matches!(apply(&ingress, &b).await, Handled::Stuck(_)));
    reject_old_push(bus, state, false).await;
}

async fn reject_old_push(bus: MemoryHub, state: Arc<StdMutex<Forge>>, defer_scan: bool) {
    let restarted = start(&bus, &state);
    let c = at(&restarted, &state, RETURN);
    {
        let mut f = state.lock().unwrap();
        f.timeline = json!([push(81, HEAD), push(82, RETURN)]);
        f.ref_updates = vec![RETURN];
    }
    if defer_scan {
        deferred_scan(&restarted, &state).await;
    }
    let before = bus.stored().len();
    assert!(matches!(apply(&restarted, &c).await, Handled::Stuck(_)));
    assert_eq!(bus.stored().len(), before);
    {
        let mut f = state.lock().unwrap();
        f.timeline
            .as_array_mut()
            .unwrap()
            .extend([push(83, NEXT), push(84, RETURN)]);
        f.ref_updates.extend([NEXT, RETURN]);
    }
    recover_on_distinct_head(&bus, &state, &restarted, &c, 84).await;
}

#[tokio::test(start_paused = true)]
async fn thread_refresh_keeps_the_live_reversal_across_restart() {
    let (bus, state, ingress) = opened().await;
    thread_reversal(bus, state, ingress).await;
}

#[tokio::test(start_paused = true)]
async fn unbound_scan_and_thread_refresh_preserve_moves_before_ready() {
    let (bus, state, _) = unbound_opening().await;
    let ingress = unlisted(&bus, &state);
    thread_reversal(bus, state, ingress).await;
}

async fn thread_reversal(bus: MemoryHub, state: Arc<StdMutex<Forge>>, ingress: Arc<Ingress>) {
    at(&ingress, &state, NEXT);
    let delayed = sync_hook(&state);
    ingress.reconcile().await.unwrap();
    // Only the thread refresh reads the return to A83.
    at(&ingress, &state, HEAD);
    let refresh = signed(
        "pull_request_review_comment",
        json!({"repository":{"full_name":REPO}, "action":"deleted",
            "pull_request":{"number":40}, "comment":{"id":9}}),
    );
    delivery(&ingress, refresh).await.unwrap();
    let count = bus.stored().last().unwrap().decode().unwrap();
    assert_eq!(count.body, json!({"kind":"review-threads","blocking":0}));
    assert_eq!(count.env.about.unwrap().head.as_deref(), Some(HEAD));
    reject_delayed_return(&bus, &state, delayed).await;
}

#[tokio::test(start_paused = true)]
async fn ready_keeps_the_observed_reversal_when_the_final_ref_check_fails() {
    let (bus, state, ingress) = opened().await;
    at(&ingress, &state, NEXT);
    let delayed = sync_hook(&state);
    ingress.reconcile().await.unwrap();
    // The PR still shows A83 when the final branch check sees B84.
    let back = at(&ingress, &state, HEAD);
    state.lock().unwrap().move_during_compare = true;
    assert!(matches!(apply(&ingress, &back).await, Handled::Refused(_)));
    state.lock().unwrap().move_during_compare = false;
    reject_delayed_return(&bus, &state, delayed).await;
}

async fn reject_delayed_return(bus: &MemoryHub, state: &Arc<StdMutex<Forge>>, delayed: Request) {
    let restarted = start(bus, state);
    let current = at(&restarted, state, NEXT);
    histories(state, 82);
    delivery(&restarted, delayed).await.unwrap();
    assert!(!snapshots(bus).iter().any(|event| event.body["push"] == 82));
    assert!(matches!(
        apply(&restarted, &current).await,
        Handled::Stuck(_)
    ));
    histories(state, 84);
    recover_on_distinct_head(bus, state, &restarted, &current, 84).await;
}

#[tokio::test(start_paused = true)]
async fn startup_defers_the_moved_pr_until_activity_recovers() {
    let (bus, state, ingress) = opened().await;
    drop(ingress);
    let restarted = start(&bus, &state);
    let current = at(&restarted, &state, NEXT);
    histories(&state, 82);
    {
        let mut f = state.lock().unwrap();
        f.open_items = json!([{"number":40},{"number":41}]);
        f.activity_unavailable = true;
    }
    let deferred = restarted.reconcile().await.unwrap();
    assert_eq!(deferred.len(), 1);
    let (repo, number) = deferred[0];
    assert_eq!(repo.repo, "demo");
    assert_eq!(number, 40);
    assert_eq!(snapshots(&bus).len(), 1);
    assert!(bus.stored().iter().any(|m| m.subject == "evt.forge.issue"
        && m.decode().unwrap().env.about.unwrap().issue == Some(41)));
    let before = bus.stored().len();
    assert!(matches!(
        apply(&restarted, &current).await,
        Handled::Stuck(_)
    ));
    assert_eq!(bus.stored().len(), before);

    state.lock().unwrap().activity_unavailable = false;
    restarted.refresh(repo, number).await;
    let events = snapshots(&bus);
    let refreshed = events.last().unwrap().env.about.as_ref().unwrap();
    assert_eq!(refreshed.issue, None);
    assert_eq!(refreshed.head.as_deref(), Some(NEXT));
    assert_eq!(apply(&restarted, &current).await, Handled::Done);
    let events = snapshots(&bus);
    let bound = events.last().unwrap();
    assert_eq!(bound.env.about.as_ref().unwrap().issue, Some(12));
    assert_eq!(
        bound.env.about.as_ref().unwrap().head.as_deref(),
        Some(NEXT)
    );
    assert_eq!(bound.body["whole"], true);
}

#[tokio::test(start_paused = true)]
async fn failed_sync_normalization_keeps_the_live_reversal_across_restart() {
    let (bus, state, ingress) = opened().await;
    at(&ingress, &state, NEXT);
    let first = sync_hook(&state);
    let delayed = sync_hook(&state);
    ingress.reconcile().await.unwrap();
    // The only read of A83 is in the B82 hook that cannot yet find its row.
    at(&ingress, &state, HEAD);
    assert_eq!(
        delivery(&ingress, first).await,
        Err(StatusCode::BAD_GATEWAY)
    );
    reject_delayed_return(&bus, &state, delayed).await;
}

#[tokio::test(start_paused = true)]
async fn distinct_ready_waits_for_signed_sync_across_restart() {
    let (bus, state, ingress, _) = gap_after_83().await;
    histories(&state, 87);
    let fresh = fresh_head(&ingress, &state, 88);
    let before = bus.stored().len();
    assert!(matches!(apply(&ingress, &fresh).await, Handled::Stuck(_)));
    let restarted = start(&bus, &state);
    assert!(matches!(apply(&restarted, &fresh).await, Handled::Stuck(_)));
    assert_eq!(bus.stored().len(), before);
    delivery(&restarted, sync_hook(&state)).await.unwrap();
    assert_eq!(apply(&start(&bus, &state), &fresh).await, Handled::Done);
    let events = snapshots(&bus);
    assert_eq!(events.iter().filter(|e| e.body["push"] == 88).count(), 1);
    let bound = events.last().unwrap();
    assert_eq!(bound.body["kind"], "pull-request-opened");
    assert_eq!(bound.body["whole"], true);
    assert_eq!(bound.body["files"], json!(["units/demo/src/lib.rs"]));
    let about = bound.env.about.as_ref().unwrap();
    assert_eq!(about.issue, Some(12));
    assert_eq!(about.head.as_deref(), Some(FRESH));
}

#[tokio::test(start_paused = true)]
async fn delayed_intermediate_hook_cannot_erase_the_first_deferred_ready() {
    const D: &str = "dddddddddddddddddddddddddddddddddddddddd";
    const C: &str = "eeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee";
    let (bus, state, ingress) = opened().await;
    at(&ingress, &state, D);
    let delayed = sync_hook(&state);
    at(&ingress, &state, C);
    let b = at(&ingress, &state, NEXT);
    assert!(matches!(apply(&ingress, &b).await, Handled::Stuck(_)));
    let restarted = start(&bus, &state);
    let current = at(&restarted, &state, C);
    {
        let mut f = state.lock().unwrap();
        let mut older = push(83, C);
        older["user"]["id"] = json!(9);
        f.timeline = json!([push(81, HEAD), push(82, D), older]);
        f.ref_updates = vec![D, C];
    }
    delivery(&restarted, delayed).await.unwrap();
    assert!(!snapshots(&bus).iter().any(|event| event.body["push"] == 82));
    assert!(matches!(
        apply(&restarted, &current).await,
        Handled::Stuck(_)
    ));
}

#[tokio::test(start_paused = true)]
async fn first_deferred_ready_remembers_the_preceding_bound_head() {
    let (bus, state, ingress) = opened().await;
    let b = at(&ingress, &state, NEXT);
    assert!(matches!(apply(&ingress, &b).await, Handled::Stuck(_)));
    let restarted = start(&bus, &state);
    let back = at(&restarted, &state, HEAD);
    histories(&state, 83);
    let before = bus.stored().len();
    assert!(matches!(apply(&restarted, &back).await, Handled::Stuck(_)));
    assert_eq!(bus.stored().len(), before);
    recover_on_distinct_head(&bus, &state, &restarted, &back, 83).await;
}
