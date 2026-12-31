mod gaps;
use super::*;

pub(super) async fn opened() -> (MemoryHub, Arc<StdMutex<Forge>>, Arc<Ingress>) {
    let (bus, _) = MemoryHub::scripted();
    let state = Arc::new(StdMutex::new(Forge::default()));
    let ingress = start(&bus, &state);
    assert_eq!(apply(&ingress, &ready_note(&ingress)).await, Handled::Done);
    (bus, state, ingress)
}

pub(super) fn at(ingress: &Ingress, state: &StdMutex<Forge>, head: &'static str) -> Message {
    let mut f = state.lock().unwrap();
    f.head = head;
    f.pulls[1]["head"]["sha"] = json!(head);
    let mut msg = ready_note(ingress);
    msg.env.about.as_mut().unwrap().head = Some(head.into());
    msg
}

fn sync_hook(state: &StdMutex<Forge>) -> Request {
    signed(
        "pull_request",
        json!({"repository":{"full_name":REPO}, "action":"synchronized",
            "sender":{"id":8}, "pull_request":state.lock().unwrap().pulls[1]}),
    )
}

const FRESH: &str = "ffffffffffffffffffffffffffffffffffffffff";

fn fresh_head(ingress: &Ingress, state: &StdMutex<Forge>, id: u64) -> Message {
    let msg = at(ingress, state, FRESH);
    let mut f = state.lock().unwrap();
    f.timeline.as_array_mut().unwrap().push(push(id, FRESH));
    f.ref_updates.push(FRESH);
    msg
}

pub(super) fn snapshots(bus: &MemoryHub) -> Vec<Message> {
    bus.stored()
        .into_iter()
        .filter(|m| m.subject == "evt.forge.pr")
        .map(|m| m.decode().unwrap())
        .filter(|m| m.body["kind"] != "pull-request-labelled")
        .collect()
}

#[tokio::test(start_paused = true)]
async fn delayed_webhook_cannot_replay_a_ready_push_after_another_move() {
    let (bus, state, ingress) = opened().await;
    state.lock().unwrap().first_push();
    let next = at(&ingress, &state, NEXT);
    let delayed = sync_hook(&state);
    assert_eq!(apply(&ingress, &next).await, Handled::Done);
    let mut back = push(83, HEAD);
    back["user"]["id"] = json!(9);
    state.lock().unwrap().timeline = json!([push(81, HEAD), push(82, NEXT), back]);
    state.lock().unwrap().ref_updates.push(HEAD);
    assert_eq!(
        apply(&ingress, &at(&ingress, &state, HEAD)).await,
        Handled::Done
    );
    let events = snapshots(&bus);
    assert_eq!(events.len(), 3);
    assert_eq!(events[1].body["push"], 82);
    assert_eq!(events[2].body["push"], 83);
    let before = bus.stored().len();
    delivery(&start(&bus, &state), delayed).await.unwrap();
    assert_eq!(bus.stored().len(), before);
}

#[tokio::test(start_paused = true)]
async fn webhook_first_still_allows_ready_to_supply_the_comparison() {
    let (bus, state, ingress) = opened().await;
    state.lock().unwrap().first_push();
    let next = at(&ingress, &state, NEXT);
    delivery(&ingress, sync_hook(&state)).await.unwrap();
    assert_eq!(apply(&ingress, &next).await, Handled::Done);
    delivery(&ingress, sync_hook(&state)).await.unwrap();
    let events = snapshots(&bus);
    assert_eq!(events.len(), 3);
    assert_eq!(events[1].body["push"], 82);
    let supplement = &events[2];
    assert_eq!(supplement.body["kind"], "pull-request-opened");
    assert_eq!(supplement.env.about.as_ref().unwrap().issue, Some(12));
    assert_eq!(supplement.body["files"], json!(["units/demo/src/lib.rs"]));
    assert_eq!(supplement.body["whole"], true);
}

#[tokio::test(start_paused = true)]
async fn returning_head_waits_for_a_new_push_after_a_live_read() {
    for webhook in [false, true] {
        let (bus, state, ingress) = opened().await;
        state.lock().unwrap().first_push();
        let next = at(&ingress, &state, NEXT);
        if webhook {
            delivery(&ingress, sync_hook(&state)).await.unwrap();
        } else {
            assert_eq!(apply(&ingress, &next).await, Handled::Done);
        }
        at(&ingress, &state, HEAD);
        ingress.reconcile().await.unwrap();
        let before = bus.stored().len();
        let again = at(&ingress, &state, NEXT);
        state.lock().unwrap().ref_updates.extend([HEAD, NEXT]);
        assert!(matches!(apply(&ingress, &again).await, Handled::Stuck(_)));
        assert_eq!(bus.stored().len(), before);
        state.lock().unwrap().timeline = json!([
            push(81, HEAD),
            push(82, NEXT),
            push(83, HEAD),
            push(84, NEXT)
        ]);
        assert!(matches!(apply(&ingress, &again).await, Handled::Stuck(_)));
        assert_eq!(bus.stored().len(), before);
        let fresh = fresh_head(&ingress, &state, 85);
        assert_eq!(apply(&ingress, &fresh).await, Handled::Done);
        let events = snapshots(&bus);
        assert_eq!(events.len(), 4);
        assert_eq!(events[3].body["push"], 85);
        assert_eq!(events[3].body["whole"], true);
    }
}

#[tokio::test(start_paused = true)]
async fn ordered_ready_can_pass_an_earlier_empty_range_in_the_same_second() {
    let (bus, state, ingress) = opened().await;
    state.lock().unwrap().first_push();
    let next = at(&ingress, &state, NEXT);
    let mut empty = push(82, HEAD);
    empty["body"] = json!(json!({"is_force_push":false,"commit_ids":[]}).to_string());
    state.lock().unwrap().timeline = json!([empty, push(83, NEXT)]);
    // A signed webhook from this author could be for either push.
    assert_eq!(
        delivery(&ingress, sync_hook(&state)).await,
        Err(StatusCode::BAD_GATEWAY)
    );
    empty["user"]["id"] = json!(9);
    state.lock().unwrap().timeline = json!([empty, push(83, NEXT)]);
    assert_eq!(apply(&ingress, &next).await, Handled::Done);
    assert_eq!(snapshots(&bus)[1].body["push"], 83);
}

#[tokio::test(start_paused = true)]
async fn expired_legacy_opening_distinguishes_a_supplement_from_a_move() {
    for (scan, head) in [(false, HEAD), (false, NEXT), (true, HEAD), (true, NEXT)] {
        let (bus, state, ingress) = opened().await;
        let key = format!(
            "doc.forge.last.{}",
            crate::fact::digest(&("demo", None::<u64>, 40, "open"))
        );
        let saved = ingress.hub.doc_get(&key).await.unwrap().unwrap();
        let legacy = json!({"id":"forge-expired","value":saved.value["value"]});
        ingress
            .hub
            .doc_update(&key, legacy, saved.revision)
            .await
            .unwrap();
        let restarted = start(&bus, &state);
        if scan {
            restarted.reconcile().await.unwrap();
            record::anchors::once(&restarted).await;
            // A later mergeability update changes the snapshot digest
            // even when the checked branch hasn't moved.
            state.lock().unwrap().pulls[1]["mergeable"] = json!(true);
        }
        if head == NEXT {
            state.lock().unwrap().first_push();
        }
        let msg = at(&restarted, &state, head);
        assert_eq!(apply(&restarted, &msg).await, Handled::Done);
        let events = snapshots(&bus);
        assert_eq!(events.len(), 2);
        if head == HEAD {
            assert_eq!(events[1].body["kind"], "pull-request-opened");
        } else {
            assert_eq!(events[1].body["push"], 82);
        }
        assert_eq!(events[1].body["whole"], true);
    }
}

#[tokio::test(start_paused = true)]
async fn unseen_older_push_cannot_follow_a_newer_published_push() {
    const THIRD: &str = "dddddddddddddddddddddddddddddddddddddddd";
    for repeated in [false, true] {
        let (bus, state, ingress) = opened().await;
        state.lock().unwrap().first_push();
        let next = at(&ingress, &state, NEXT);
        let delayed = sync_hook(&state);
        let mut rows = vec![push(81, HEAD), push(82, NEXT)];
        if repeated {
            // The signed revision for 84 also matches the unseen row 82.
            rows.extend([push(83, HEAD), push(84, NEXT)]);
            state.lock().unwrap().ref_updates.extend([HEAD, NEXT]);
            state.lock().unwrap().timeline = json!(rows);
            assert_eq!(apply(&ingress, &next).await, Handled::Done);
        }
        let (id, head) = if repeated { (85, HEAD) } else { (83, THIRD) };
        let mut later = push(id, head);
        later["user"]["id"] = json!(9);
        rows.push(later);
        state.lock().unwrap().ref_updates.push(head);
        state.lock().unwrap().timeline = json!(rows);
        let moved = at(&ingress, &state, head);
        // Lose the order write after the event and its receipt. The
        // pending batch must finish that write before the next handler.
        let key = format!(
            "doc.forge.last.{}",
            crate::fact::digest(&("demo", None::<u64>, 40, "push"))
        );
        bus.cut(&key, 0);
        assert!(matches!(apply(&ingress, &moved).await, Handled::Stuck(_)));
        let ingress = start(&bus, &state);
        assert_eq!(apply(&ingress, &moved).await, Handled::Done);
        assert_eq!(snapshots(&bus).last().unwrap().body["push"], id);
        // A same-head supplement must not erase provider order.
        assert_eq!(
            apply(&ingress, &at(&ingress, &state, head)).await,
            Handled::Done
        );
        let before = bus.stored().len();
        let restarted = start(&bus, &state);
        delivery(&restarted, delayed).await.unwrap();
        assert_eq!(bus.stored().len(), before, "repeated={repeated}");
        assert!(
            bus.writes()
                .iter()
                .any(|w| w.value["historical_push"] == 82)
        );
    }
}

#[tokio::test(start_paused = true)]
async fn live_reads_without_push_receipts_still_require_a_new_return() {
    for earlier_visit in [false, true] {
        live_return(earlier_visit).await;
    }
}

async fn live_return(earlier_visit: bool) {
    let (bus, state, ingress) = opened().await;
    state.lock().unwrap().first_push();
    let mut rows = vec![push(81, HEAD), push(82, NEXT)];
    if earlier_visit {
        // Even a complete older B/A pair cannot stand in for the pair
        // we are about to observe at the tip.
        rows.extend([push(83, HEAD), push(84, NEXT)]);
        state.lock().unwrap().ref_updates.extend([HEAD, NEXT]);
    }
    state.lock().unwrap().timeline = json!(rows);
    for head in [NEXT, HEAD] {
        if head == HEAD {
            // The activity feed sees the return before the PR timeline.
            state.lock().unwrap().ref_updates.push(HEAD);
        }
        at(&ingress, &state, head);
        ingress.reconcile().await.unwrap();
    }
    let before = bus.stored().len();
    let restarted = start(&bus, &state);
    let again = at(&restarted, &state, NEXT);
    state.lock().unwrap().ref_updates.push(NEXT);
    assert!(matches!(apply(&restarted, &again).await, Handled::Stuck(_)));
    assert_eq!(bus.stored().len(), before);
    let id = if earlier_visit { 86 } else { 84 };
    rows.extend([push(id - 1, HEAD), push(id, NEXT)]);
    state.lock().unwrap().timeline = json!(rows);
    assert!(matches!(apply(&restarted, &again).await, Handled::Stuck(_)));
    assert_eq!(bus.stored().len(), before);
    let fresh = fresh_head(&restarted, &state, id + 1);
    assert_eq!(apply(&restarted, &fresh).await, Handled::Done);
    let events = snapshots(&bus);
    assert_eq!(events.len(), 4);
    assert_eq!(events[3].body["push"], id + 1);
    assert_eq!(events[3].body["whole"], true);
}

#[tokio::test(start_paused = true)]
async fn a_lagging_timeline_must_account_for_intervening_live_moves_in_order() {
    let (bus, state, ingress) = opened().await;
    state.lock().unwrap().timeline = json!([]);
    for head in [NEXT, HEAD] {
        state.lock().unwrap().ref_updates.push(head);
        at(&ingress, &state, head);
        ingress.reconcile().await.unwrap();
    }
    let again = at(&ingress, &state, NEXT);
    state.lock().unwrap().ref_updates.push(NEXT);
    state.lock().unwrap().timeline = json!([push(81, HEAD), push(82, NEXT)]);
    assert!(matches!(apply(&ingress, &again).await, Handled::Stuck(_)));
    state.lock().unwrap().timeline = json!([
        push(81, HEAD),
        push(82, NEXT),
        push(83, HEAD),
        push(84, NEXT)
    ]);
    assert!(matches!(apply(&ingress, &again).await, Handled::Stuck(_)));
    let fresh = fresh_head(&ingress, &state, 85);
    assert_eq!(apply(&ingress, &fresh).await, Handled::Done);
    assert_eq!(snapshots(&bus).last().unwrap().body["push"], 85);
}

#[tokio::test(start_paused = true)]
async fn same_head_ready_retires_unseen_intervening_pushes() {
    let (bus, state, ingress) = opened().await;
    state.lock().unwrap().first_push();
    at(&ingress, &state, NEXT);
    let delayed = sync_hook(&state);
    let mut back = push(83, HEAD);
    back["user"]["id"] = json!(9);
    {
        let mut f = state.lock().unwrap();
        f.timeline = json!([push(81, HEAD), push(82, NEXT), back]);
        f.ref_updates = vec![NEXT, HEAD];
    }
    let fresh = at(&ingress, &state, HEAD);
    assert_eq!(apply(&ingress, &fresh).await, Handled::Done);
    let events = snapshots(&bus);
    assert_eq!(events.len(), 2);
    assert_eq!(events[1].body["kind"], "pull-request-opened");
    assert_eq!(events[1].body["whole"], true);
    let before = bus.stored().len();
    delivery(&start(&bus, &state), delayed).await.unwrap();
    assert_eq!(bus.stored().len(), before);
    assert!(
        bus.writes()
            .iter()
            .any(|w| w.value["historical_push"] == 82)
    );
}

#[tokio::test(start_paused = true)]
async fn partial_timeline_matching_an_earlier_visit_cannot_bind_the_return() {
    let (bus, state, ingress) = opened().await;
    let rows = (81..=88)
        .map(|id| push(id, if id % 2 == 0 { NEXT } else { HEAD }))
        .collect::<Vec<_>>();
    let expose = |live: usize, visible: usize| {
        let mut f = state.lock().unwrap();
        f.ref_updates = [NEXT, HEAD].into_iter().cycle().take(live - 81).collect();
        f.timeline = json!(&rows[..visible - 80]);
    };
    expose(82, 82);
    assert_eq!(
        apply(&ingress, &at(&ingress, &state, NEXT)).await,
        Handled::Done
    );
    expose(83, 83);
    assert_eq!(
        apply(&ingress, &at(&ingress, &state, HEAD)).await,
        Handled::Done
    );
    // Both reads are ahead of the timeline. In particular B at 86
    // looks like B at 84, even with the same author and timestamp.
    for (id, head) in [(86, NEXT), (87, HEAD)] {
        expose(id, 84);
        at(&ingress, &state, head);
        ingress.reconcile().await.unwrap();
    }
    let restarted = start(&bus, &state);
    let again = at(&restarted, &state, NEXT);
    expose(88, 86);
    let before = bus.stored().len();
    assert!(matches!(apply(&restarted, &again).await, Handled::Stuck(_)));
    assert_eq!(bus.stored().len(), before);
    expose(88, 88);
    assert!(matches!(apply(&restarted, &again).await, Handled::Stuck(_)));
    assert_eq!(bus.stored().len(), before);
    let fresh = fresh_head(&restarted, &state, 89);
    assert_eq!(apply(&restarted, &fresh).await, Handled::Done);
    let events = snapshots(&bus);
    assert_eq!(events.last().unwrap().body["push"], 89);
    assert_eq!(events.last().unwrap().body["whole"], true);
}

#[tokio::test(start_paused = true)]
async fn ready_waits_for_a_consistent_branch_history_across_activity_pages() {
    let (bus, state, ingress) = opened().await;
    state.lock().unwrap().first_push();
    let next = at(&ingress, &state, NEXT);
    let before = bus.stored().len();
    // An opening without any later ref activity, and then an update
    // with the right position but a different target.
    for updates in [vec![], vec![BASE]] {
        state.lock().unwrap().ref_updates = updates;
        assert!(matches!(apply(&ingress, &next).await, Handled::Stuck(_)));
        assert_eq!(bus.stored().len(), before);
    }
    state.lock().unwrap().ref_updates = vec![NEXT];
    assert_eq!(apply(&ingress, &next).await, Handled::Done);
    assert_eq!(snapshots(&bus).last().unwrap().body["push"], 82);
}

#[tokio::test(start_paused = true)]
async fn same_head_ready_waits_for_the_missing_return_before_retiring_older_hooks() {
    let (bus, state, ingress) = opened().await;
    state.lock().unwrap().first_push();
    at(&ingress, &state, NEXT);
    let delayed = sync_hook(&state);
    let fresh = at(&ingress, &state, HEAD);
    {
        let mut f = state.lock().unwrap();
        f.timeline = json!([push(81, HEAD), push(82, NEXT)]);
        f.ref_updates = vec![NEXT, HEAD];
    }
    let before = bus.stored().len();
    assert!(matches!(apply(&ingress, &fresh).await, Handled::Stuck(_)));
    assert_eq!(bus.stored().len(), before);
    let mut back = push(83, HEAD);
    back["user"]["id"] = json!(9);
    state.lock().unwrap().timeline = json!([push(81, HEAD), push(82, NEXT), back]);
    assert_eq!(apply(&ingress, &fresh).await, Handled::Done);
    assert_eq!(snapshots(&bus).last().unwrap().body["whole"], true);
    let before = bus.stored().len();
    delivery(&start(&bus, &state), delayed).await.unwrap();
    assert_eq!(bus.stored().len(), before);
}

#[tokio::test(start_paused = true)]
async fn matching_lagging_histories_cannot_reuse_an_earlier_live_visit() {
    for activity_at_a in [84, 85, 86, 87] {
        let (bus, state, ingress) = opened().await;
        let expose = |activity: usize, timeline: usize| {
            let mut f = state.lock().unwrap();
            f.ref_updates = [NEXT, HEAD]
                .into_iter()
                .cycle()
                .take(activity - 81)
                .collect();
            f.timeline = json!(
                (81..=timeline as u64)
                    .map(|id| push(id, if id % 2 == 0 { NEXT } else { HEAD }))
                    .collect::<Vec<_>>()
            );
        };
        for (id, head) in [(82, NEXT), (83, HEAD)] {
            expose(id, id);
            assert_eq!(
                apply(&ingress, &at(&ingress, &state, head)).await,
                Handled::Done
            );
        }
        for (activity, head) in [(activity_at_a.min(86), NEXT), (activity_at_a, HEAD)] {
            expose(activity, 84);
            at(&ingress, &state, head);
            ingress.reconcile().await.unwrap();
        }
        let stale = signed(
            "pull_request",
            json!({"repository":{"full_name":REPO}, "action":"synchronized",
                "sender":{"id":9}, "pull_request":state.lock().unwrap().pulls[1]}),
        );
        let restarted = start(&bus, &state);
        let again = at(&restarted, &state, NEXT);
        expose(86, 86);
        let before = bus.stored().len();
        assert!(matches!(apply(&restarted, &again).await, Handled::Stuck(_)));
        assert_eq!(bus.stored().len(), before);
        expose(88, 88);
        state.lock().unwrap().timeline[6]["user"]["id"] = json!(9);
        // No arriving hook identifies which B is live, even when the
        // activity feed was ahead of the timeline during the A scan.
        assert!(matches!(apply(&restarted, &again).await, Handled::Stuck(_)));
        assert_eq!(bus.stored().len(), before);
        delivery(&restarted, stale).await.unwrap();
        restarted.reconcile().await.unwrap();
        assert!(matches!(apply(&restarted, &again).await, Handled::Stuck(_)));
        delivery(&restarted, sync_hook(&state)).await.unwrap();
        gaps::recover_on_distinct_head(&bus, &state, &restarted, &again, 88).await;
    }
}

#[tokio::test(start_paused = true)]
async fn a_delayed_hook_cannot_move_a_bound_cursor_away_from_the_live_head() {
    let (bus, state, ingress) = opened().await;
    state.lock().unwrap().first_push();
    at(&ingress, &state, NEXT);
    let delayed = sync_hook(&state);
    at(&ingress, &state, HEAD);
    // The original Ready predates both pushes. No newer Ready or
    // intervening live read supplies a timeline watermark.
    let mut back = push(83, HEAD);
    back["user"]["id"] = json!(9);
    state.lock().unwrap().timeline = json!([push(81, HEAD), push(82, NEXT), back]);
    state.lock().unwrap().ref_updates.push(HEAD);
    let before = bus.stored().len();
    delivery(&start(&bus, &state), delayed).await.unwrap();
    assert_eq!(bus.stored().len(), before);
    assert!(
        bus.writes()
            .iter()
            .any(|w| w.value["historical_push"] == 82)
    );
}
