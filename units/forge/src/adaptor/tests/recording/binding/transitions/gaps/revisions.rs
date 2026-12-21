use super::*;

#[tokio::test(start_paused = true)]
async fn created_head_is_the_opening_when_the_branch_moves_during_post() {
    opening_during_post(false).await;
}

#[tokio::test(start_paused = true)]
async fn activity_identifies_the_opening_after_a_lost_create_reply() {
    opening_during_post(true).await;
}

async fn opening_during_post(lose_reply: bool) {
    let (bus, _) = MemoryHub::scripted();
    let state = Arc::new(StdMutex::new(Forge {
        opening: NEXT,
        timeline: json!([push(81, NEXT)]),
        fail_after_post: true,
        lose_reply,
        ..Default::default()
    }));
    let ingress = start(&bus, &state);
    // Preflight saw A. Forgejo created the PR at B. Discovery fails
    // after another Ready observes B, before any opening is published.
    assert!(matches!(
        apply(&ingress, &ready_note(&ingress)).await,
        Handled::Stuck(_)
    ));
    let b = at(&ingress, &state, NEXT);
    assert!(matches!(apply(&ingress, &b).await, Handled::Stuck(_)));
    assert!(bus.stored().is_empty());

    let restarted = start(&bus, &state);
    let c = at(&restarted, &state, RETURN);
    {
        let mut f = state.lock().unwrap();
        f.fail_after_post = false;
        f.timeline = json!([push(81, NEXT), push(82, RETURN)]);
        f.ref_updates = vec![RETURN];
    }
    assert_eq!(apply(&restarted, &c).await, Handled::Done);
    assert_eq!(apply(&start(&bus, &state), &c).await, Handled::Done);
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
async fn startup_retitle_before_the_first_move_allows_the_signed_push_after_restart() {
    retitle(true).await;
}

#[tokio::test(start_paused = true)]
async fn lagging_retitled_index_allows_ready_after_restart() {
    retitle(false).await;
}

async fn retitle(scan: bool) {
    let (bus, state, ingress) = opened().await;
    let b = at(&ingress, &state, NEXT);
    {
        let mut f = state.lock().unwrap();
        let pr = &mut f.pulls[1];
        pr["title"] = json!("New title at A");
        pr["updated_at"] = json!("2026-12-18T17:00:01Z");
        pr["head"]["sha"] = json!(HEAD);
    }
    let before = bus.stored().len();
    if scan {
        let deferred = ingress.reconcile().await.unwrap();
        assert_eq!(deferred.len(), 1);
    } else {
        assert!(matches!(apply(&ingress, &b).await, Handled::Stuck(_)));
    }
    assert_eq!(bus.stored().len(), before);
    let restarted = start(&bus, &state);
    {
        let mut f = state.lock().unwrap();
        f.pulls[1]["head"]["sha"] = json!(NEXT);
        f.pulls[1]["updated_at"] = json!("2026-12-18T17:00:02Z");
        f.first_push();
        f.timeline[1]["created_at"] = json!("2026-12-18T17:00:02Z");
    }
    if scan {
        delivery(&restarted, sync_hook(&state)).await.unwrap();
        assert_eq!(snapshots(&bus).last().unwrap().body["push"], 82);
    }
    assert_eq!(apply(&restarted, &b).await, Handled::Done);
    assert_eq!(apply(&start(&bus, &state), &b).await, Handled::Done);
    let events = snapshots(&bus);
    assert_eq!(events.iter().filter(|e| e.body["push"] == 82).count(), 1);
    let bound = events.last().unwrap();
    assert_eq!(
        bound.env.about.as_ref().unwrap().head.as_deref(),
        Some(NEXT)
    );
    assert_eq!(bound.body["whole"], true);
}

#[tokio::test(start_paused = true)]
async fn a_same_second_retitle_needs_ordered_evidence_before_the_push() {
    let (bus, state, ingress) = opened().await;
    let b = at(&ingress, &state, NEXT);
    let at_edit = "2026-12-18T17:00:01Z";
    {
        let mut f = state.lock().unwrap();
        f.pulls[1]["title"] = json!("Rename");
        f.pulls[1]["updated_at"] = json!(at_edit);
        f.pulls[1]["head"]["sha"] = json!(HEAD);
    }
    assert!(matches!(apply(&ingress, &b).await, Handled::Stuck(_)));
    let restarted = start(&bus, &state);
    {
        let mut f = state.lock().unwrap();
        f.pulls[1]["head"]["sha"] = json!(NEXT);
        f.timeline = json!([push(81, HEAD), push(83, NEXT)]);
        f.timeline[1]["created_at"] = json!(at_edit);
        f.ref_updates = vec![NEXT];
    }
    let before = bus.stored().len();
    assert!(matches!(apply(&restarted, &b).await, Handled::Stuck(_)));
    assert_eq!(bus.stored().len(), before);
    state
        .lock()
        .unwrap()
        .timeline
        .as_array_mut()
        .unwrap()
        .insert(
            1,
            json!({"type":"change_title","id":82,"created_at":at_edit}),
        );
    assert_eq!(apply(&start(&bus, &state), &b).await, Handled::Done);
    assert_eq!(snapshots(&bus).last().unwrap().body["push"], 83);
}

#[tokio::test(start_paused = true)]
async fn a_later_revision_cannot_be_explained_by_an_earlier_push_after_restart() {
    let (bus, state, ingress) = opened().await;
    let b = at(&ingress, &state, NEXT);
    for second in [1, 3, 1] {
        {
            let mut f = state.lock().unwrap();
            f.pulls[1]["head"]["sha"] = json!(HEAD);
            f.pulls[1]["updated_at"] = json!(format!("2026-12-18T17:00:0{second}Z"));
        }
        assert!(matches!(apply(&ingress, &b).await, Handled::Stuck(_)));
    }
    let restarted = start(&bus, &state);
    {
        let mut f = state.lock().unwrap();
        f.pulls[1]["head"]["sha"] = json!(NEXT);
        f.pulls[1]["updated_at"] = json!("2026-12-18T17:00:04Z");
        f.first_push();
        f.timeline[1]["created_at"] = json!("2026-12-18T17:00:02Z");
    }
    assert!(matches!(apply(&restarted, &b).await, Handled::Stuck(_)));
    delivery(&restarted, sync_hook(&state)).await.unwrap();
    assert!(!snapshots(&bus).iter().any(|event| event.body["push"] == 82));
}

#[tokio::test(start_paused = true)]
async fn failed_opening_lookup_defers_only_the_undiscovered_pr() {
    let (bus, state, ingress) = lost_create().await;
    state.lock().unwrap().activity_unavailable = true;
    let deferred = ingress.reconcile().await.unwrap();
    assert_eq!(deferred.len(), 1);
    assert_eq!(deferred[0].1, 40);
    assert!(bus.stored().is_empty());
    state.lock().unwrap().activity_unavailable = false;
    let restarted = start(&bus, &state);
    assert_eq!(
        apply(&restarted, &ready_note(&restarted)).await,
        Handled::Done
    );
    assert_eq!(snapshots(&bus).len(), 1);
    assert_eq!(state.lock().unwrap().posts, 1);
}

#[tokio::test(start_paused = true)]
async fn a_changed_create_response_is_a_tip_if_the_history_opened_elsewhere() {
    let (bus, _) = MemoryHub::scripted();
    let state = Arc::new(StdMutex::new(Forge {
        opening: NEXT,
        ..Default::default()
    }));
    let ingress = start(&bus, &state);
    assert!(matches!(
        apply(&ingress, &ready_note(&ingress)).await,
        Handled::Stuck(_)
    ));
    // The create response saw B, but the activity feed places the
    // opening at A. B must still be accounted for before live C.
    state.lock().unwrap().opening = HEAD;
    reject_old_push(bus, state, false).await;
}
