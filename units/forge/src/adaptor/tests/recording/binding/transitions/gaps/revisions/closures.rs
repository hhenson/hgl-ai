use super::*;

mod boundaries;

const D: &str = RETURN;
const E: &str = "eeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee";

fn update(state: &StdMutex<Forge>, head: &'static str, row: Option<u64>) {
    let mut f = state.lock().unwrap();
    f.ref_updates.push(head);
    if let Some(id) = row {
        f.timeline.as_array_mut().unwrap().push(push(id, head));
    }
}

fn range(force: bool, commits: &[&str]) -> Value {
    json!(json!({"is_force_push":force,"commit_ids":commits}).to_string())
}

async fn reopened_with_push(
    closed: &[&'static str],
    head: &'static str,
    body: Value,
) -> (MemoryHub, Arc<StdMutex<Forge>>, Arc<Ingress>, Message) {
    let (bus, state, ingress) = bound_after_empty_opening(8).await;
    delivery(&ingress, lifecycle(&state, "closed"))
        .await
        .unwrap();
    for &tip in closed {
        at(&ingress, &state, tip);
        update(&state, tip, None);
    }
    delivery(&ingress, lifecycle(&state, "reopened"))
        .await
        .unwrap();
    let ready = at(&ingress, &state, head);
    update(&state, head, Some(85));
    state.lock().unwrap().timeline[3]["body"] = body;
    (bus, state, ingress, ready)
}

async fn distinct_push_after_reopen(bus: &MemoryHub, state: &Arc<StdMutex<Forge>>, count: u64) {
    let restarted = start(bus, state);
    let ready = fresh_head(&restarted, state, 86);
    // Make the signed delivery distinct even when 85 omitted its target.
    {
        let mut f = state.lock().unwrap();
        let later = json!("2026-12-18T17:00:01Z");
        f.timeline[4]["created_at"] = later.clone();
        f.pulls[1]["updated_at"] = later;
    }
    delivery(&restarted, sync_hook(state)).await.unwrap();
    let recovered = start(bus, state);
    delivery(&recovered, sync_hook(state)).await.unwrap();
    assert_eq!(apply(&recovered, &ready).await, Handled::Done);
    let events = snapshots(bus);
    assert_eq!(events.iter().filter(|e| e.body["push"] == 86).count(), 1);
    let whole = events.last().unwrap();
    assert_eq!(whole.body["whole"], true);
    assert_eq!(
        whole.env.about.as_ref().unwrap().head.as_deref(),
        Some(FRESH)
    );
    let seen = saved_progress(&recovered).await;
    assert_eq!(seen["through"], 86);
    assert_eq!(seen["updates"], count);
}

#[tokio::test(start_paused = true)]
async fn force_push_after_reopen_cannot_consume_a_closed_visit_to_its_target() {
    let (bus, state, ingress, d) = reopened_with_push(&[D, E], D, range(true, &[E, D])).await;
    assert!(matches!(apply(&ingress, &d).await, Handled::Stuck(_)));
    assert_eq!(saved_progress(&ingress).await["through"], 82);
    distinct_push_after_reopen(&bus, &state, 5).await;
    assert!(!snapshots(&bus).iter().any(|e| e.body["push"] == 85));
}

#[tokio::test(start_paused = true)]
async fn a_return_that_outran_the_feed_still_needs_the_distinct_signed_push() {
    let (bus, state, ingress, d) = reopened_with_push(&[D, E], D, range(true, &[E, D])).await;
    state.lock().unwrap().ref_updates.pop();
    ingress.reconcile().await.unwrap();
    assert_eq!(saved_progress(&ingress).await["needs_sync"], true);
    state.lock().unwrap().ref_updates.push(D);
    delivery(&ingress, sync_hook(&state)).await.unwrap();
    assert!(matches!(apply(&ingress, &d).await, Handled::Stuck(_)));
    let restarted = start(&bus, &state);
    let fresh = fresh_head(&restarted, &state, 86);
    assert!(matches!(apply(&restarted, &fresh).await, Handled::Stuck(_)));
    assert_eq!(saved_progress(&restarted).await["through"], 82);
    delivery(&restarted, sync_hook(&state)).await.unwrap();
    assert_eq!(apply(&start(&bus, &state), &fresh).await, Handled::Done);
    let events = snapshots(&bus);
    assert!(!events.iter().any(|event| event.body["push"] == 85));
    assert_eq!(
        events
            .iter()
            .filter(|event| event.body["push"] == 86)
            .count(),
        1
    );
}

#[tokio::test(start_paused = true)]
async fn empty_range_after_reopen_needs_one_edge_before_the_distinct_push() {
    let (bus, state, ingress, e) = reopened_with_push(&[D], E, range(false, &[])).await;
    assert!(matches!(apply(&ingress, &e).await, Handled::Stuck(_)));
    distinct_push_after_reopen(&bus, &state, 4).await;
}

#[tokio::test(start_paused = true)]
async fn a_force_push_must_start_at_the_previous_activity_head() {
    let (bus, state, ingress, d) = reopened_with_push(&[E], D, range(true, &[NEXT, D])).await;
    assert!(matches!(apply(&ingress, &d).await, Handled::Stuck(_)));
    assert_eq!(saved_progress(&ingress).await["through"], 82);
    state.lock().unwrap().timeline[3]["body"] = range(true, &[E, D]);
    assert_eq!(apply(&start(&bus, &state), &d).await, Handled::Done);
    assert_eq!(snapshots(&bus).last().unwrap().body["push"], 85);
}

#[tokio::test(start_paused = true)]
async fn later_push_controls_without_an_earlier_matching_edge() {
    let (bus, state, _, _) = reopened_with_push(&[E], D, range(true, &[E, D])).await;
    distinct_push_after_reopen(&bus, &state, 4).await;
    let (bus, state, _, _) = reopened_with_push(&[D], E, range(false, &[E])).await;
    distinct_push_after_reopen(&bus, &state, 4).await;
}

#[tokio::test(start_paused = true)]
async fn a_verified_post_reopen_row_cannot_slide_to_a_later_visit() {
    let (bus, state, ingress, e) = reopened_with_push(&[D], E, range(false, &[E])).await;
    assert_eq!(apply(&ingress, &e).await, Handled::Done);
    // Activity has reached E87. The timeline still stops at E85.
    update(&state, NEXT, None);
    update(&state, E, None);
    let restarted = start(&bus, &state);
    let again = at(&restarted, &state, E);
    let before = bus.stored().len();
    assert!(matches!(apply(&restarted, &again).await, Handled::Stuck(_)));
    assert_eq!(bus.stored().len(), before);
    state
        .lock()
        .unwrap()
        .timeline
        .as_array_mut()
        .unwrap()
        .extend([push(86, NEXT), push(87, E)]);
    assert_eq!(apply(&restarted, &again).await, Handled::Done);
    assert_eq!(saved_progress(&restarted).await["through"], 87);
}

async fn published_after_reopen(
    scan: bool,
    closed: &[&'static str],
) -> (MemoryHub, Arc<StdMutex<Forge>>) {
    let (bus, state, ingress, _) = reopened_with_push(closed, E, range(false, &[E])).await;
    publish_e(&bus, &state, &ingress, scan).await;
    (bus, state)
}

async fn publish_e(bus: &MemoryHub, state: &StdMutex<Forge>, ingress: &Ingress, scan: bool) {
    if scan {
        assert!(ingress.reconcile().await.unwrap().is_empty());
    } else {
        delivery(ingress, sync_hook(state)).await.unwrap();
    }
    assert_eq!(saved_progress(ingress).await["through"], 85);
    let events = snapshots(bus);
    let published = events.last().unwrap();
    assert_eq!(
        published.env.about.as_ref().unwrap().head.as_deref(),
        Some(E)
    );
    assert!(published.env.about.as_ref().unwrap().issue.is_none());
}

async fn bind_after_closed_round_trip(scan: bool, intermediate: &'static str) {
    let (bus, state) = published_after_reopen(scan, &[intermediate, NEXT]).await;
    bind_e(bus, state).await;
}

async fn bind_e(bus: MemoryHub, state: Arc<StdMutex<Forge>>) {
    let restarted = start(&bus, &state);
    let ready = at(&restarted, &state, E);
    let before = snapshots(&bus).len();
    assert_eq!(apply(&restarted, &ready).await, Handled::Done);
    let stored = bus.stored().len();
    let retry = start(&bus, &state);
    assert_eq!(apply(&retry, &ready).await, Handled::Done);
    assert_eq!(bus.stored().len(), stored);
    assert_eq!(
        saved_progress(&retry).await["verified_position"],
        json!([85, 4])
    );
    let events = snapshots(&bus);
    assert_eq!(events.len(), before + 1);
    let bound = events.last().unwrap();
    assert_eq!(bound.env.about.as_ref().unwrap().head.as_deref(), Some(E));
    assert_eq!(bound.env.about.as_ref().unwrap().issue, Some(12));
    assert_eq!(bound.body["whole"], true);
}

#[tokio::test(start_paused = true)]
async fn signed_push_revisiting_a_closed_head_binds_after_restart() {
    bind_after_closed_round_trip(false, E).await;
}

#[tokio::test(start_paused = true)]
async fn scanned_push_revisiting_a_closed_head_binds_after_restart() {
    bind_after_closed_round_trip(true, E).await;
}

#[tokio::test(start_paused = true)]
async fn a_different_closed_head_does_not_block_the_first_published_push() {
    for scan in [false, true] {
        bind_after_closed_round_trip(scan, D).await;
    }
}

#[tokio::test(start_paused = true)]
async fn a_closed_round_trip_does_not_hide_the_next_incomplete_open_round_trip() {
    for scan in [false, true] {
        let (bus, state) = published_after_reopen(scan, &[E, NEXT]).await;
        // Even a feed regressing to the closed E still matches the live SHA.
        state.lock().unwrap().ref_updates.truncate(3);
        let restarted = start(&bus, &state);
        let ready = at(&restarted, &state, E);
        assert!(matches!(apply(&restarted, &ready).await, Handled::Stuck(_)));
        state.lock().unwrap().ref_updates.extend([NEXT, E, NEXT, E]);
        assert!(matches!(apply(&restarted, &ready).await, Handled::Stuck(_)));
        assert_eq!(
            saved_progress(&restarted).await["verified_position"],
            json!([82, 1])
        );
        state
            .lock()
            .unwrap()
            .timeline
            .as_array_mut()
            .unwrap()
            .extend([push(86, NEXT), push(87, E)]);
        let caught_up = start(&bus, &state);
        assert_eq!(apply(&caught_up, &ready).await, Handled::Done);
        assert_eq!(
            saved_progress(&caught_up).await["verified_position"],
            json!([87, 6])
        );
    }
}

#[tokio::test(start_paused = true)]
async fn a_delayed_reopen_can_already_see_the_first_push_in_activity() {
    let (bus, state, ingress) = bound_after_empty_opening(8).await;
    delivery(&ingress, lifecycle(&state, "closed"))
        .await
        .unwrap();
    let reopen = lifecycle(&state, "reopened");
    let ready = at(&ingress, &state, E);
    update(&state, E, None);
    delivery(&ingress, reopen).await.unwrap();
    state
        .lock()
        .unwrap()
        .timeline
        .as_array_mut()
        .unwrap()
        .push(push(85, E));
    let restarted = start(&bus, &state);
    delivery(&restarted, sync_hook(&state)).await.unwrap();
    assert_eq!(apply(&start(&bus, &state), &ready).await, Handled::Done);
    assert_eq!(
        saved_progress(&restarted).await["verified_position"],
        json!([85, 2])
    );
}

fn catch_up_return(state: &StdMutex<Forge>) {
    state
        .lock()
        .unwrap()
        .timeline
        .as_array_mut()
        .unwrap()
        .extend([push(86, HEAD), push(87, E)]);
}

async fn lag_after_publication(scan: bool) {
    for retry_return in [true, false] {
        let (bus, state) = published_after_reopen(scan, &[]).await;
        // E85 was already published. The feed now ends at E87, while
        // the two new timeline rows are still waiting to be written.
        update(&state, HEAD, None);
        update(&state, E, None);
        let restarted = start(&bus, &state);
        let ready = at(&restarted, &state, E);
        let before = bus.stored().len();
        assert!(matches!(apply(&restarted, &ready).await, Handled::Stuck(_)));
        assert_eq!(bus.stored().len(), before);
        let seen = saved_progress(&restarted).await;
        assert_eq!(seen["through"], 85);
        assert_eq!(seen["verified_position"], json!([82, 1]));

        catch_up_return(&state);
        let recovered = start(&bus, &state);
        if retry_return {
            assert_eq!(apply(&recovered, &ready).await, Handled::Done);
            let count = bus.stored().len();
            assert_eq!(apply(&start(&bus, &state), &ready).await, Handled::Done);
            assert_eq!(bus.stored().len(), count);
            assert_eq!(
                saved_progress(&recovered).await["verified_position"],
                json!([87, 4])
            );
        }
        let fresh = fresh_head(&recovered, &state, 88);
        delivery(&recovered, sync_hook(&state)).await.unwrap();
        let replay = start(&bus, &state);
        delivery(&replay, sync_hook(&state)).await.unwrap();
        assert_eq!(apply(&replay, &fresh).await, Handled::Done);
        assert_eq!(apply(&start(&bus, &state), &fresh).await, Handled::Done);
        let events = snapshots(&bus);
        assert_eq!(events.iter().filter(|e| e.body["push"] == 88).count(), 1);
        assert_eq!(events.last().unwrap().body["whole"], true);
        assert_eq!(
            saved_progress(&replay).await["verified_position"],
            json!([88, 5])
        );
    }
}

#[tokio::test(start_paused = true)]
async fn signed_publication_before_ready_keeps_its_post_reopen_position() {
    lag_after_publication(false).await;
}

#[tokio::test(start_paused = true)]
async fn scan_publication_before_ready_keeps_its_post_reopen_position() {
    lag_after_publication(true).await;
}

#[tokio::test(start_paused = true)]
async fn a_partial_timeline_cannot_move_the_published_row_and_its_successor_together() {
    let (bus, state) = published_after_reopen(false, &[]).await;
    update(&state, HEAD, Some(86));
    update(&state, E, None);
    update(&state, HEAD, None);
    let restarted = start(&bus, &state);
    let ready = at(&restarted, &state, HEAD);
    // Both E -> HEAD sequences match rows 85 and 86. The second one
    // cannot give the published E85 a different activity position.
    assert!(matches!(apply(&restarted, &ready).await, Handled::Stuck(_)));
    assert_eq!(saved_progress(&restarted).await["through"], 85);
    assert!(!snapshots(&bus).iter().any(|e| e.body["push"] == 86));
    state
        .lock()
        .unwrap()
        .timeline
        .as_array_mut()
        .unwrap()
        .extend([push(87, E), push(88, HEAD)]);
    let fresh = fresh_head(&restarted, &state, 89);
    delivery(&restarted, sync_hook(&state)).await.unwrap();
    let recovered = start(&bus, &state);
    assert_eq!(apply(&recovered, &fresh).await, Handled::Done);
    assert_eq!(
        saved_progress(&recovered).await["verified_position"],
        json!([89, 6])
    );
}

#[tokio::test(start_paused = true)]
async fn published_reopen_row_allows_ready_when_the_histories_agree() {
    for scan in [false, true] {
        for returned in [false, true] {
            let (bus, state) = published_after_reopen(scan, &[]).await;
            if returned {
                update(&state, HEAD, None);
                update(&state, E, None);
                catch_up_return(&state);
            }
            let restarted = start(&bus, &state);
            let ready = at(&restarted, &state, E);
            assert_eq!(apply(&restarted, &ready).await, Handled::Done);
            let position = if returned {
                json!([87, 4])
            } else {
                json!([85, 2])
            };
            assert_eq!(
                saved_progress(&restarted).await["verified_position"],
                position
            );
            assert_eq!(snapshots(&bus).last().unwrap().body["whole"], true);
        }
    }
}

#[tokio::test(start_paused = true)]
async fn an_interior_open_period_needs_a_contiguous_match_before_the_next_close() {
    let (bus, state, ingress, _) = reopened_with_push(&[D], E, range(false, &[])).await;
    update(&state, HEAD, Some(86));
    at(&ingress, &state, HEAD);
    delivery(&ingress, lifecycle_at(&state, "closed", 87))
        .await
        .unwrap();
    update(&state, NEXT, None);
    at(&ingress, &state, NEXT);
    delivery(&ingress, lifecycle_at(&state, "reopened", 88))
        .await
        .unwrap();
    let restarted = start(&bus, &state);
    let ready = fresh_head(&restarted, &state, 89);
    // The earlier empty range is from another author, so the signed
    // push is unambiguous in this second.
    state.lock().unwrap().timeline[3]["user"]["id"] = json!(9);
    delivery(&restarted, sync_hook(&state)).await.unwrap();
    assert_eq!(snapshots(&bus).last().unwrap().body["push"], 89);
    assert_eq!(apply(&restarted, &ready).await, Handled::Done);
    assert_eq!(saved_progress(&restarted).await["updates"], 6);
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
    let restarted = unlisted(&bus, &state);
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
    delivery(&unlisted(&bus, &state), sync()).await.unwrap();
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

/// The task was opened again before the sync came, and its claim is of the later life.
#[tokio::test(start_paused = true)]
async fn a_late_opener_sync_is_verified_also_after_the_task_was_opened_again() {
    // The later life's create is put off, so its claim has sent nothing, or its answer
    // is lost.
    for put_off in [true, false] {
        let (bus, state, ingress) = empty_claim(7).await;
        first_change(&ingress, &state);
        state.lock().unwrap().timeline[0]["user"]["id"] = json!(7);
        let pull = state.lock().unwrap().pulls[1].clone();
        delivery(&ingress, lifecycle(&state, "closed"))
            .await
            .unwrap();

        life::reopen(&bus, "host-b").await;
        let task = state.lock().unwrap().task;
        life::next_pull(&state, life::LATER);
        let head = {
            let mut f = state.lock().unwrap();
            f.rejected = put_off.then(|| Ok(Reply::new(429, "")));
            f.delay_commit = true;
            f.head
        };
        let mut msg = life::later(&ingress, "second", life::LATER, "host-b");
        msg.env.about.as_mut().unwrap().head = Some(head.into());
        assert!(matches!(apply(&ingress, &msg).await, Handled::Stuck(_)));
        let claim = life::claim(&ingress).await;
        assert_eq!(claim["unsent"], put_off);
        assert_eq!(claim["past"], json!([{"pr":40,"empty_opening":BASE}]));
        {
            let mut f = state.lock().unwrap();
            (f.task, f.head) = (task, head);
        }

        for service in [ingress, unlisted(&bus, &state)] {
            let sync = signed(
                "pull_request",
                json!({
                    "repository":{"full_name":REPO}, "action":"synchronized",
                    "sender":{"id":7}, "pull_request":pull
                }),
            );
            delivery(&service, sync).await.unwrap();
            let writes = bus.writes();
            let pushes = writes.iter().filter(|w| w.value["historical_push"] == 82);
            assert_eq!(pushes.count(), 1, "{put_off}");
        }
    }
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
