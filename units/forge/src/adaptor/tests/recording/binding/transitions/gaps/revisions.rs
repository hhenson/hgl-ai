use super::*;
mod closures;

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
        let scan = unlisted(&bus, &state);
        let deferred = scan.reconcile().await.unwrap();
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
        let hooked = unlisted(&bus, &state);
        delivery(&hooked, sync_hook(&state)).await.unwrap();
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
async fn a_same_second_retitle_waits_for_a_distinct_later_push() {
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
    let retry = start(&bus, &state);
    assert!(matches!(apply(&retry, &b).await, Handled::Stuck(_)));
    assert_eq!(bus.stored().len(), before);
    // A distinct transition in a later second resolves the tie without
    // ever assigning 83 to the ambiguous visit.
    let fresh = fresh_head(&retry, &state, 84);
    {
        let mut f = state.lock().unwrap();
        f.pulls[1]["updated_at"] = json!("2026-12-18T17:00:02Z");
        f.timeline[3]["created_at"] = json!("2026-12-18T17:00:02Z");
    }
    assert_eq!(apply(&retry, &fresh).await, Handled::Done);
    assert_eq!(snapshots(&bus).last().unwrap().body["push"], 84);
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
    drop(ingress);
    let scan = unlisted(&bus, &state);
    let deferred = scan.reconcile().await.unwrap();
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

#[tokio::test(start_paused = true)]
async fn delayed_opening_at_main_does_not_spend_the_first_real_push() {
    delayed_opening(false).await;
}

#[tokio::test(start_paused = true)]
async fn an_unbound_scan_preserves_the_delayed_opening_across_restart() {
    delayed_opening(true).await;
}

async fn delayed_opening(scan: bool) {
    let (bus, _) = MemoryHub::scripted();
    let state = Arc::new(StdMutex::new(Forge {
        opening: BASE,
        timeline: json!([]),
        fail_after_post: true,
        ..Default::default()
    }));
    let ingress = start(&bus, &state);
    // POST sees the branch at main, so the opening has no comparison
    // row. The queued branch update is recorded after the create action.
    assert!(matches!(
        apply(&ingress, &ready_note(&ingress)).await,
        Handled::Stuck(_)
    ));
    let b = at(&ingress, &state, BASE);
    assert!(matches!(apply(&ingress, &b).await, Handled::Stuck(_)));
    assert!(bus.stored().is_empty());
    {
        let mut f = state.lock().unwrap();
        f.opening = HEAD;
        f.ref_updates = vec![BASE];
        f.fail_after_post = false;
    }
    if scan {
        ingress.reconcile().await.unwrap();
        assert_eq!(snapshots(&bus).len(), 1);
    }
    let restarted = start(&bus, &state);
    let c = at(&restarted, &state, NEXT);
    {
        let mut f = state.lock().unwrap();
        f.ref_updates.push(NEXT);
        f.timeline = json!([push(82, NEXT)]);
    }
    assert_eq!(apply(&restarted, &c).await, Handled::Done);
    let recovered = start(&bus, &state);
    assert_eq!(apply(&recovered, &c).await, Handled::Done);
    let events = snapshots(&bus);
    assert_eq!(events.len(), if scan { 2 } else { 1 });
    let bound = events.last().unwrap();
    if scan {
        assert_eq!(bound.body["kind"], "pull-request-synchronized");
        assert_eq!(bound.body["push"], 82);
    } else {
        assert_eq!(bound.body["kind"], "pull-request-opened");
    }
    let about = bound.env.about.as_ref().unwrap();
    assert_eq!(about.issue, Some(12));
    assert_eq!(about.head.as_deref(), Some(NEXT));
    assert_eq!(bound.body["whole"], true);
    let progress = saved_progress(&recovered).await;
    assert_eq!(progress["through"], 82);
    assert_eq!(progress["updates"], 1);
    let next = fresh_head(&recovered, &state, 83);
    assert_eq!(apply(&recovered, &next).await, Handled::Done);
    assert_eq!(snapshots(&bus).last().unwrap().body["push"], 83);
    assert_eq!(state.lock().unwrap().posts, 1);
}

#[tokio::test(start_paused = true)]
async fn same_second_title_change_does_not_identify_a_return_after_restart() {
    let (bus, state, ingress) = opened().await;
    let b = at(&ingress, &state, NEXT);
    let second = "2026-12-18T17:00:01Z";
    let row = |id, head| {
        let mut p = push(id, head);
        p["created_at"] = json!(second);
        p
    };
    {
        let mut f = state.lock().unwrap();
        f.pulls[1]["title"] = json!("Rename");
        f.pulls[1]["updated_at"] = json!(second);
        f.pulls[1]["head"]["sha"] = json!(HEAD);
        f.ref_updates = vec![NEXT];
        f.timeline = json!([push(81, HEAD),
            {"type":"change_title","id":82,"created_at":second},
            row(83, NEXT)]);
    }
    // The snapshot is A84, the ref is B85. The rename at 82 does not
    // prove that the snapshot describes the earlier visit to A.
    assert!(matches!(apply(&ingress, &b).await, Handled::Stuck(_)));
    let restarted = start(&bus, &state);
    let current = at(&restarted, &state, NEXT);
    let before = bus.stored().len();
    assert!(matches!(
        apply(&restarted, &current).await,
        Handled::Stuck(_)
    ));
    assert_eq!(bus.stored().len(), before);
    delivery(&restarted, sync_hook(&state)).await.unwrap();
    assert!(!snapshots(&bus).iter().any(|event| event.body["push"] == 83));
    {
        let mut f = state.lock().unwrap();
        f.timeline
            .as_array_mut()
            .unwrap()
            .extend([row(84, HEAD), row(85, NEXT)]);
        f.ref_updates.extend([HEAD, NEXT]);
    }
    recover_on_distinct_head(&bus, &state, &restarted, &current, 85).await;
}

#[tokio::test(start_paused = true)]
async fn opening_scan_before_the_create_reply_is_saved_does_not_count_the_opening_twice() {
    let (bus, state) = scans_before_reply(None).await;
    assert_eq!(snapshots(&bus).len(), 1);
    let restarted = start(&bus, &state);
    let c = fresh_head(&restarted, &state, 82);
    assert_eq!(apply(&restarted, &c).await, Handled::Done);
    let events = snapshots(&bus);
    assert_eq!(events.len(), 2);
    assert_eq!(events[1].body["push"], 82);
    assert_eq!(events[1].body["whole"], true);
}

async fn scans_before_reply(
    second_feed: Option<&[&'static str]>,
) -> (MemoryHub, Arc<StdMutex<Forge>>) {
    let (bus, _) = MemoryHub::scripted();
    let state = Arc::new(StdMutex::new(Forge {
        opening: BASE,
        timeline: json!([]),
        ..Default::default()
    }));
    let ingress = start(&bus, &state);
    let key = format!("doc.forge.binding.{}", crate::fact::digest(&("demo", 12)));
    let claim = bus.gate(&format!("wrote:{key}"));
    let scan = async {
        claim.reached().await;
        let response = bus.gate(&format!("put:{key}"));
        claim.open();
        response.reached().await;
        {
            let mut f = state.lock().unwrap();
            f.opening = HEAD;
            f.ref_updates = vec![BASE];
        }
        ingress.reconcile().await.unwrap();
        if let Some(feed) = second_feed {
            first_change(&ingress, &state);
            state.lock().unwrap().ref_updates = feed.to_vec();
            ingress.reconcile().await.unwrap();
        }
        response.open();
    };
    let ready = ready_note(&ingress);
    let (outcome, ()) = tokio::join!(apply(&ingress, &ready), scan);
    assert!(matches!(outcome, Handled::Stuck(_)));
    (bus, state)
}

fn first_change(ingress: &Ingress, state: &StdMutex<Forge>) -> Message {
    let c = at(ingress, state, NEXT);
    let mut f = state.lock().unwrap();
    f.opening = HEAD;
    f.ref_updates = vec![BASE, NEXT];
    f.timeline = json!([push(82, NEXT)]);
    c
}

async fn saved_progress(ingress: &Ingress) -> Value {
    let key = format!(
        "doc.forge.last.{}",
        crate::fact::digest(&("demo", None::<u64>, 40, "open"))
    );
    ingress.hub.doc_get(&key).await.unwrap().unwrap().value["progress"].clone()
}

#[tokio::test(start_paused = true)]
async fn two_scans_before_the_create_reply_allow_ready_at_the_first_push() {
    let (bus, state) = scans_before_reply(Some(&[BASE, NEXT])).await;
    let restarted = start(&bus, &state);
    let c = at(&restarted, &state, NEXT);
    assert_eq!(snapshots(&bus).len(), 2);
    assert_eq!(apply(&restarted, &c).await, Handled::Done);
    let progress = saved_progress(&restarted).await;
    assert_eq!(progress["through"], 82);
    assert_eq!(progress["updates"], 1);
    let events = snapshots(&bus);
    assert_eq!(events.len(), 3);
    assert_eq!(events[2].body["kind"], "pull-request-opened");
    assert_eq!(events[2].body["whole"], true);
    let recovered = start(&bus, &state);
    let d = fresh_head(&recovered, &state, 83);
    assert_eq!(apply(&recovered, &d).await, Handled::Done);
    assert_eq!(snapshots(&bus).last().unwrap().body["push"], 83);
}

#[tokio::test(start_paused = true)]
async fn two_scans_before_the_create_reply_allow_the_next_distinct_push_directly() {
    let (bus, state) = scans_before_reply(Some(&[BASE, NEXT])).await;
    let restarted = start(&bus, &state);
    let d = fresh_head(&restarted, &state, 83);
    assert_eq!(apply(&restarted, &d).await, Handled::Done);
    assert_eq!(apply(&start(&bus, &state), &d).await, Handled::Done);
    let events = snapshots(&bus);
    assert_eq!(events.len(), 3);
    assert_eq!(events[2].body["push"], 83);
    assert_eq!(events[2].body["whole"], true);
    assert_eq!(saved_progress(&restarted).await["updates"], 2);
    assert_eq!(state.lock().unwrap().posts, 1);
}

#[tokio::test(start_paused = true)]
async fn claim_replay_only_rebases_counts_that_include_the_opening() {
    // The same two scans see B and C. The feed can still end at B,
    // match C or have advanced beyond the live read when fetched.
    for feed in [&[BASE][..], &[BASE, NEXT], &[BASE, NEXT, RETURN]] {
        let (bus, state) = scans_before_reply(Some(feed)).await;
        let restarted = start(&bus, &state);
        let c = at(&restarted, &state, NEXT);
        state.lock().unwrap().unavailable = true;
        assert!(matches!(apply(&restarted, &c).await, Handled::Stuck(_)));
        let progress = saved_progress(&restarted).await;
        assert_eq!(progress["empty_opening"], BASE);
        assert_eq!(progress["updates"], 1);
        assert_eq!(progress["activity_length"], feed.len() - 1);
        {
            let mut f = state.lock().unwrap();
            f.unavailable = false;
            f.ref_updates = vec![BASE, NEXT, RETURN];
            f.timeline = json!([push(82, NEXT), push(83, RETURN)]);
        }
        let retry = start(&bus, &state);
        let ready = at(&retry, &state, RETURN);
        assert_eq!(apply(&retry, &ready).await, Handled::Done);
        assert_eq!(snapshots(&bus).len(), 3);
        assert_eq!(saved_progress(&retry).await["through"], 83);
    }
}

async fn empty_claim(actor: u64) -> (MemoryHub, Arc<StdMutex<Forge>>, Arc<Ingress>) {
    let (bus, _) = MemoryHub::scripted();
    let state = Arc::new(StdMutex::new(Forge {
        opening: BASE,
        activity_actor: actor,
        timeline: json!([]),
        ..Default::default()
    }));
    let ingress = start(&bus, &state);
    assert!(matches!(
        apply(&ingress, &ready_note(&ingress)).await,
        Handled::Stuck(_)
    ));
    (bus, state, ingress)
}

async fn bound_after_empty_opening(actor: u64) -> (MemoryHub, Arc<StdMutex<Forge>>, Arc<Ingress>) {
    let (bus, state, ingress) = empty_claim(actor).await;
    let c = first_change(&ingress, &state);
    state.lock().unwrap().timeline[0]["user"]["id"] = json!(actor);
    assert_eq!(apply(&ingress, &c).await, Handled::Done);
    assert_eq!(saved_progress(&ingress).await["through"], 82);
    (bus, state, ingress)
}

fn lifecycle(state: &StdMutex<Forge>, action: &str) -> Request {
    lifecycle_at(state, action, if action == "closed" { 83 } else { 84 })
}

fn lifecycle_at(state: &StdMutex<Forge>, action: &str, id: u64) -> Request {
    let mut f = state.lock().unwrap();
    let updates = f.ref_updates.len();
    let row = match action {
        "closed" => {
            f.status_actions.push((updates, "close_pull_request", id));
            f.pulls[1]["state"] = json!("closed");
            f.pulls[1]["closed_at"] = json!(DATE);
            json!({"id":id,"type":"close","created_at":DATE})
        }
        "reopened" => {
            f.status_actions.push((updates, "reopen_pull_request", id));
            f.pulls[1]["state"] = json!("open");
            f.pulls[1]["closed_at"] = Value::Null;
            json!({"id":id,"type":"reopen","created_at":DATE})
        }
        _ => unreachable!(),
    };
    f.timeline.as_array_mut().unwrap().push(row);
    signed(
        "pull_request",
        json!({
            "repository":{"full_name":REPO}, "action":action, "pull_request":f.pulls[1]
        }),
    )
}

#[tokio::test(start_paused = true)]
async fn closing_and_reopening_preserves_the_verified_empty_opening() {
    let (bus, state, ingress) = bound_after_empty_opening(8).await;
    delivery(&ingress, lifecycle(&state, "closed"))
        .await
        .unwrap();
    assert_eq!(
        snapshots(&bus).last().unwrap().body["kind"],
        "pull-request-closed"
    );
    let restarted = start(&bus, &state);
    delivery(&restarted, lifecycle(&state, "reopened"))
        .await
        .unwrap();
    assert_eq!(
        snapshots(&bus).last().unwrap().body["kind"],
        "pull-request-opened"
    );
    let d = fresh_head(&restarted, &state, 85);
    assert_eq!(apply(&restarted, &d).await, Handled::Done);
    assert_eq!(apply(&start(&bus, &state), &d).await, Handled::Done);
    let events = snapshots(&bus);
    assert_eq!(events.len(), 4);
    assert_eq!(events[3].body["push"], 85);
    assert_eq!(events[3].env.about.as_ref().unwrap().issue, Some(12));
    assert_eq!(events[3].body["whole"], true);
    let progress = saved_progress(&restarted).await;
    assert_eq!(progress["updates"], 2);
    assert_eq!(progress["empty_opening"], BASE);
    assert_eq!(state.lock().unwrap().posts, 1);
}

#[tokio::test(start_paused = true)]
async fn a_return_before_reopen_publication_cannot_borrow_the_first_visit() {
    const E: &str = "eeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee";
    // Deliver reopen before, between or after the deferred reads,
    // or withhold it until after the return and restart.
    for publish_after in [None, Some(0), Some(1), Some(2)] {
        let (bus, state, ingress) = bound_after_empty_opening(8).await;
        delivery(&ingress, lifecycle(&state, "closed"))
            .await
            .unwrap();
        let mut reopen = Some(lifecycle(&state, "reopened"));
        if publish_after == Some(0) {
            delivery(&ingress, reopen.take().unwrap()).await.unwrap();
        }
        for (index, head) in [RETURN, E].into_iter().enumerate() {
            let ready = at(&ingress, &state, head);
            assert!(matches!(apply(&ingress, &ready).await, Handled::Stuck(_)));
            if publish_after == Some(index + 1) {
                delivery(&ingress, reopen.take().unwrap()).await.unwrap();
            }
        }
        let restarted = start(&bus, &state);
        let current = at(&restarted, &state, RETURN);
        {
            let mut f = state.lock().unwrap();
            f.ref_updates.push(RETURN);
            f.timeline.as_array_mut().unwrap().push(push(85, RETURN));
        }
        let before = bus.stored().len();
        assert!(
            matches!(apply(&restarted, &current).await, Handled::Stuck(_)),
            "{publish_after:?}"
        );
        assert_eq!(bus.stored().len(), before);
        assert_eq!(saved_progress(&restarted).await["through"], 82);
        if let Some(hook) = reopen {
            delivery(&restarted, hook).await.unwrap();
        }
        {
            let mut f = state.lock().unwrap();
            f.ref_updates.extend([E, RETURN]);
            f.timeline
                .as_array_mut()
                .unwrap()
                .extend([push(86, E), push(87, RETURN)]);
        }
        recover_on_distinct_head(&bus, &state, &restarted, &current, 87).await;
    }
}

#[tokio::test(start_paused = true)]
async fn a_branch_read_while_closed_is_not_a_reopened_visit() {
    let (bus, state, ingress) = bound_after_empty_opening(8).await;
    delivery(&ingress, lifecycle(&state, "closed"))
        .await
        .unwrap();
    let closed = at(&ingress, &state, RETURN);
    assert!(matches!(
        apply(&ingress, &closed).await,
        Handled::Refused(_)
    ));
    at(&ingress, &state, NEXT);
    let reopen = lifecycle(&state, "reopened");
    let restarted = start(&bus, &state);
    let fresh = fresh_head(&restarted, &state, 85);
    assert_eq!(apply(&restarted, &fresh).await, Handled::Done);
    delivery(&restarted, reopen).await.unwrap();
    let events = snapshots(&bus);
    assert_eq!(events.len(), 3);
    assert_eq!(events[2].body["kind"], "pull-request-opened");
    assert_eq!(events[2].body["whole"], true);
    assert_eq!(saved_progress(&restarted).await["through"], 85);
}

#[tokio::test(start_paused = true)]
async fn a_failed_comparison_keeps_the_reopen_snapshot_and_exact_tip() {
    const E: &str = "eeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee";
    let (bus, state, ingress) = bound_after_empty_opening(8).await;
    delivery(&ingress, lifecycle(&state, "closed"))
        .await
        .unwrap();
    let reopen = lifecycle(&state, "reopened");
    let d = at(&ingress, &state, RETURN);
    {
        let mut f = state.lock().unwrap();
        f.unavailable = true;
        f.pulls[1]["head"]["sha"] = json!(E);
    }
    assert!(matches!(apply(&ingress, &d).await, Handled::Stuck(_)));
    {
        let mut f = state.lock().unwrap();
        f.unavailable = false;
        f.ref_updates.push(RETURN);
        f.timeline.as_array_mut().unwrap().push(push(85, RETURN));
    }
    let restarted = start(&bus, &state);
    let current = at(&restarted, &state, RETURN);
    assert!(matches!(
        apply(&restarted, &current).await,
        Handled::Stuck(_)
    ));
    assert_eq!(snapshots(&bus).len(), 2);
    delivery(&restarted, reopen).await.unwrap();
    assert_eq!(saved_progress(&restarted).await["through"], 82);
}

#[tokio::test(start_paused = true)]
async fn opener_sync_across_restart_preserves_the_closure_in_either_order() {
    for close_first in [false, true] {
        let (bus, state, ingress) = bound_after_empty_opening(7).await;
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
        delivery(&ingress, sync()).await.unwrap();
        let close = lifecycle(&state, "closed");
        let restarted = start(&bus, &state);
        let pair = if close_first {
            [close, sync()]
        } else {
            [sync(), close]
        };
        for hook in pair {
            delivery(&restarted, hook).await.unwrap();
            let events = snapshots(&bus);
            assert_eq!(events.len(), 2);
            assert_eq!(events[1].body["kind"], "pull-request-closed");
        }
        let recovered = start(&bus, &state);
        delivery(&recovered, sync()).await.unwrap();
        assert_eq!(snapshots(&bus).len(), 2);
        delivery(&recovered, lifecycle(&state, "reopened"))
            .await
            .unwrap();
        let fresh = fresh_head(&recovered, &state, 85);
        assert_eq!(apply(&recovered, &fresh).await, Handled::Done);
        assert_eq!(snapshots(&bus).last().unwrap().body["push"], 85);
    }
}
