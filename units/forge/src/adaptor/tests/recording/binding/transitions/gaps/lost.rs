//! The webhook of a push is lost, and its Ready comes (hgl-ai#7278).
use super::*;
use futures::StreamExt;
use hgl_ai_kit::ScriptedClock;

type Rig = (MemoryHub, ScriptedClock, Arc<StdMutex<Forge>>, Arc<Ingress>);

/// As [`opened`], with the clock.
async fn clocked() -> Rig {
    let (bus, clock) = MemoryHub::scripted();
    let state = Arc::new(StdMutex::new(Forge::default()));
    let ingress = start(&bus, &state);
    assert_eq!(apply(&ingress, &ready_note(&ingress)).await, Handled::Done);
    (bus, clock, state, ingress)
}

fn seconds(n: i64) -> chrono::Duration {
    chrono::Duration::seconds(n)
}

/// The webhook of the push to NEXT comes while the pull request is still at HEAD,
/// with a revision of the push's own second, and is answered 502.
async fn lost_push() -> (Rig, Message) {
    let (bus, clock, state, ingress) = clocked().await;
    let next = at(&ingress, &state, NEXT);
    let hook = sync_hook(&state);
    let second = json!("2026-12-18T17:00:01Z");
    {
        let mut f = state.lock().unwrap();
        f.first_push();
        f.timeline[1]["created_at"] = second.clone();
        f.pulls[1]["head"]["sha"] = json!(HEAD);
        f.pulls[1]["updated_at"] = second;
    }
    assert_eq!(delivery(&ingress, hook).await, Err(StatusCode::BAD_GATEWAY));
    state.lock().unwrap().pulls[1]["head"]["sha"] = json!(NEXT);
    ((bus, clock, state, ingress), next)
}

#[tokio::test(start_paused = true)]
async fn a_later_push_settles_what_a_lost_webhook_left_open() {
    let ((bus, _, state, ingress), next) = lost_push().await;
    assert!(matches!(apply(&ingress, &next).await, Handled::Stuck(_)));
    let fresh = fresh_head(&ingress, &state, 83);
    {
        let mut f = state.lock().unwrap();
        let later = json!("2026-12-18T17:00:02Z");
        f.timeline[2]["created_at"] = later.clone();
        f.pulls[1]["updated_at"] = later;
    }
    assert_eq!(apply(&ingress, &fresh).await, Handled::Done);
    let last = snapshots(&bus).pop().unwrap();
    assert_eq!(
        (&last.body["push"], &last.body["whole"]),
        (&json!(83), &json!(true))
    );
}

fn stuck(outcome: Handled) -> String {
    match outcome {
        Handled::Stuck(why) => why,
        other => panic!("not stuck: {other:?}"),
    }
}

#[tokio::test(start_paused = true)]
async fn a_second_read_after_the_pause_settles_the_lost_webhook() {
    let ((bus, clock, _state, ingress), next) = lost_push().await;
    for _ in 0..2 {
        let why = stuck(apply(&ingress, &next).await);
        assert!(why.contains(&format!("{BRANCH} came to {NEXT}")), "{why}");
    }
    clock.advance(seconds(59));
    stuck(apply(&ingress, &next).await);
    clock.advance(seconds(1));
    assert_eq!(apply(&ingress, &next).await, Handled::Done);
    let last = snapshots(&bus).pop().unwrap();
    assert_eq!(
        (&last.body["push"], &last.body["whole"]),
        (&json!(82), &json!(true))
    );
    assert!(refused::events(&bus).is_empty());
}

// What the pause is for: both histories were behind a return of the branch.
#[tokio::test(start_paused = true)]
async fn a_return_that_shows_during_the_pause_is_not_settled_by_it() {
    let ((bus, clock, state, ingress), next) = lost_push().await;
    stuck(apply(&ingress, &next).await);
    clock.advance(seconds(30));
    {
        let mut f = state.lock().unwrap();
        f.ref_updates.extend([HEAD, NEXT]);
        let rows = f.timeline.as_array_mut().unwrap();
        rows.extend([push(83, HEAD), push(84, NEXT)]);
        f.pulls[1]["updated_at"] = json!("2026-12-18T17:00:01Z");
    }
    clock.advance(seconds(31));
    stuck(apply(&ingress, &next).await);
    assert!(!snapshots(&bus).iter().any(|e| e.body["push"] == 82));
}

// Two moves outran both histories, so only a signed push ended this before.
#[tokio::test(start_paused = true)]
async fn the_pause_stands_in_for_a_signed_push_that_never_comes() {
    let (bus, clock, state, ingress) = clocked().await;
    for head in [NEXT, RETURN] {
        at(&ingress, &state, head);
        ingress.reconcile().await.unwrap();
    }
    let last = at(&ingress, &state, RETURN);
    {
        let mut f = state.lock().unwrap();
        f.ref_updates = vec![NEXT, RETURN];
        f.timeline = json!([push(81, HEAD), push(82, NEXT), push(83, RETURN)]);
    }
    stuck(apply(&ingress, &last).await);
    // A restart begins the pause again.
    let restarted = start(&bus, &state);
    clock.advance(seconds(60));
    stuck(apply(&restarted, &last).await);
    clock.advance(seconds(60));
    assert_eq!(apply(&restarted, &last).await, Handled::Done);
    assert_eq!(snapshots(&bus).last().unwrap().body["whole"], true);
}

#[tokio::test(start_paused = true)]
async fn a_forge_that_is_away_refuses_no_ready() {
    let (bus, clock, state, ingress) = clocked().await;
    state.lock().unwrap().first_push();
    let next = at(&ingress, &state, NEXT);
    state.lock().unwrap().timeline_unavailable = true;
    for _ in 0..3 {
        let why = stuck(apply(&ingress, &next).await);
        assert!(why.contains("no usable answer"), "{why}");
        clock.advance(seconds(400));
    }
    state.lock().unwrap().timeline_unavailable = false;
    assert_eq!(apply(&ingress, &next).await, Handled::Done);
    assert!(refused::events(&bus).is_empty());
}

#[tokio::test(start_paused = true)]
async fn a_push_notice_that_failed_is_tried_again_until_it_is_taken() {
    let (bus, clock, state, ingress) = clocked().await;
    state.lock().unwrap().first_push();
    at(&ingress, &state, NEXT);
    let hook = sync_hook(&state);
    state.lock().unwrap().timeline_unavailable = true;
    assert_eq!(delivery(&ingress, hook).await, Err(StatusCode::BAD_GATEWAY));
    state.lock().unwrap().timeline_unavailable = false;
    let hub = ingress.hub.clone();
    let key = crate::fact::digest(&("demo", None::<u64>, 40, "push"));
    let mut taken = hub.doc_watch(&format!("doc.forge.last.{key}")).await;
    let taken = taken.as_mut().unwrap();
    assert_eq!(taken.next().await.unwrap().unwrap().value, 81);
    let pushed = taken.next();
    let work = resend::work(ingress.clone());
    tokio::pin!(work, pushed);
    // It waits for its first pause.
    assert!(futures::poll!(work.as_mut()).is_pending());
    clock.advance(seconds(1));
    tokio::select! {
        () = &mut work => unreachable!("the worker ended"),
        doc = &mut pushed => assert_eq!(doc.unwrap().unwrap().value, 82),
    }
    let events = snapshots(&bus);
    assert_eq!(events.last().unwrap().body["push"], 82);
}

// The forge answers all but the histories.
#[tokio::test(start_paused = true)]
async fn histories_that_stay_unread_are_told() {
    let (bus, clock, state, ingress) = clocked().await;
    state.lock().unwrap().first_push();
    let next = at(&ingress, &state, NEXT);
    state.lock().unwrap().timeline_unavailable = true;
    for _ in 0..3 {
        stuck(apply(&ingress, &next).await);
        clock.advance(seconds(100));
    }
    let Handled::Refused(why) = apply(&ingress, &next).await else {
        panic!("not refused");
    };
    for part in ["no usable answer", NEXT, "Another commit does not help"] {
        assert!(why.contains(part), "{why}");
    }
    drop(bus);
}

const LAST: &str = "eeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee";

/// The feed has the pushes A, B and C, and the timeline has A and C.
fn lost_row(state: &StdMutex<Forge>) {
    let mut f = state.lock().unwrap();
    f.ref_updates = vec![NEXT, RETURN, LAST];
    f.timeline = json!([push(81, HEAD), push(82, NEXT), push(84, LAST)]);
}

// As on pull request 7247. The clock does not move, so no pause is in this.
#[tokio::test(start_paused = true)]
async fn a_push_with_no_timeline_row_does_not_hold_the_next_ones() {
    // Whether a Ready was at B, and whether the webhook of C comes first.
    for (ready, hook) in [(false, false), (true, false), (false, true), (true, true)] {
        let (bus, _, state, ingress) = clocked().await;
        state.lock().unwrap().first_push();
        let a = at(&ingress, &state, NEXT);
        assert_eq!(apply(&ingress, &a).await, Handled::Done);
        // The row of B is not there, and never comes. B is the live head.
        let b = at(&ingress, &state, RETURN);
        state.lock().unwrap().ref_updates.push(RETURN);
        if ready {
            stuck(apply(&ingress, &b).await);
        }
        let c = at(&ingress, &state, LAST);
        lost_row(&state);
        if hook {
            assert_eq!(delivery(&ingress, sync_hook(&state)).await, Ok(()));
        }
        assert_eq!(apply(&ingress, &c).await, Handled::Done);
        let pushes = |bus: &MemoryHub| -> Vec<Value> {
            let events = snapshots(bus).into_iter();
            let pushes = events.map(|e| e.body["push"].clone());
            pushes.filter(|push| !push.is_null()).collect()
        };
        assert_eq!(pushes(&bus), [82, 84], "B has no event of its own");
        let last = snapshots(&bus).pop().unwrap();
        assert_eq!(last.body["whole"], true);
        assert_eq!(last.env.about.unwrap().head.as_deref(), Some(LAST));
        // Nor does it hold a later push, also after a restart.
        let restarted = start(&bus, &state);
        let d = fresh_head(&restarted, &state, 85);
        assert_eq!(apply(&restarted, &d).await, Handled::Done);
        assert_eq!(pushes(&bus), [82, 84, 85]);
    }
}

// Nor where the webhook of B failed while the pull request was still at A.
#[tokio::test(start_paused = true)]
async fn a_push_with_no_row_and_a_failed_webhook_does_not_hold_the_next_one() {
    let (bus, _, state, ingress) = clocked().await;
    state.lock().unwrap().first_push();
    let a = at(&ingress, &state, NEXT);
    assert_eq!(apply(&ingress, &a).await, Handled::Done);
    at(&ingress, &state, RETURN);
    let hook = sync_hook(&state);
    {
        let mut f = state.lock().unwrap();
        f.pulls[1]["head"]["sha"] = json!(NEXT);
        f.pulls[1]["updated_at"] = json!("2026-12-18T17:00:01Z");
    }
    assert_eq!(delivery(&ingress, hook).await, Err(StatusCode::BAD_GATEWAY));
    let c = at(&ingress, &state, LAST);
    lost_row(&state);
    {
        let mut f = state.lock().unwrap();
        let later = json!("2026-12-18T17:00:02Z");
        f.timeline[2]["created_at"] = later.clone();
        f.pulls[1]["updated_at"] = later;
    }
    assert_eq!(apply(&ingress, &c).await, Handled::Done);
    assert_eq!(snapshots(&bus).last().unwrap().body["whole"], true);
}

// What a missing row does not prove.
#[tokio::test(start_paused = true)]
async fn a_missing_row_proves_no_repeated_or_unrecorded_head() {
    for (updates, rows) in [
        // C twice: the row can be of either.
        (vec![NEXT, LAST, RETURN, LAST], vec![(82, NEXT), (84, LAST)]),
        // The last row is not of the live head.
        (vec![NEXT, RETURN, LAST], vec![(82, NEXT), (83, RETURN)]),
        // A row that the feed has no update for.
        (vec![NEXT, LAST], vec![(82, NEXT), (83, RETURN), (84, LAST)]),
        (
            vec![RETURN, NEXT, LAST],
            vec![(82, NEXT), (83, RETURN), (84, LAST)],
        ),
    ] {
        let (bus, _, state, ingress) = clocked().await;
        let c = at(&ingress, &state, LAST);
        {
            let mut f = state.lock().unwrap();
            f.ref_updates = updates.clone();
            let rows = rows.iter().map(|(id, head)| push(*id, head));
            f.timeline = json!([vec![push(81, HEAD)], rows.collect()].concat());
        }
        stuck(apply(&ingress, &c).await);
        assert_eq!(snapshots(&bus).len(), 1, "{updates:?} {rows:?}");
    }
}

/// The Ready is refused, and the line has all of `parts`.
fn told(outcome: Handled, parts: &[&str]) {
    let Handled::Refused(why) = outcome else {
        panic!("not refused: {outcome:?}");
    };
    for part in parts {
        assert!(why.contains(part), "{why}");
    }
}

// Both histories are behind a return for longer than the pause. The operator's rule
// takes the last activity and the last row at the live head for proof (hgl-ai#7278).
// The event is of the live head all the same, and what comes later goes on from it.
#[tokio::test(start_paused = true)]
async fn a_return_that_both_histories_lack_after_the_pause_is_made_good_later() {
    let ((bus, clock, state, ingress), next) = lost_push().await;
    stuck(apply(&ingress, &next).await);
    // The branch goes to HEAD and back to NEXT, and neither history has it.
    clock.advance(seconds(61));
    assert_eq!(apply(&ingress, &next).await, Handled::Done);
    let last = snapshots(&bus).pop().unwrap();
    assert_eq!(last.body["push"], 82);
    assert_eq!(last.env.about.unwrap().head.as_deref(), Some(NEXT));
    {
        let mut f = state.lock().unwrap();
        f.ref_updates.extend([HEAD, NEXT]);
        let rows = f.timeline.as_array_mut().unwrap();
        rows.extend([push(83, HEAD), push(84, NEXT)]);
    }
    assert_eq!(delivery(&ingress, sync_hook(&state)).await, Ok(()));
    let last = snapshots(&bus).pop().unwrap();
    assert_eq!(last.body["push"], 84);
    assert_eq!(last.env.about.unwrap().head.as_deref(), Some(NEXT));
    let fresh = fresh_head(&ingress, &state, 85);
    assert_eq!(apply(&ingress, &fresh).await, Handled::Done);
    let last = snapshots(&bus).pop().unwrap();
    assert_eq!(
        (&last.body["push"], &last.body["whole"]),
        (&json!(85), &json!(true))
    );
}

#[tokio::test(start_paused = true)]
async fn restarts_do_not_put_off_the_word_on_an_unproved_head() {
    let (bus, clock, state, ingress) = clocked().await;
    let next = at(&ingress, &state, NEXT);
    stuck(apply(&ingress, &next).await);
    for pause in [200, 99] {
        clock.advance(seconds(pause));
        stuck(apply(&start(&bus, &state), &next).await);
    }
    clock.advance(seconds(1));
    let outcome = apply(&start(&bus, &state), &next).await;
    told(outcome, &[NEXT, "push a distinct commit"]);
}

#[tokio::test(start_paused = true)]
async fn a_pull_request_that_stays_behind_its_branch_is_told() {
    for mended in [false, true] {
        let (bus, clock, state, ingress) = clocked().await;
        state.lock().unwrap().first_push();
        let next = at(&ingress, &state, NEXT);
        state.lock().unwrap().pulls[1]["head"]["sha"] = json!(HEAD);
        let why = stuck(apply(&ingress, &next).await);
        assert!(why.contains(&format!("at {HEAD}")), "{why}");
        clock.advance(seconds(299));
        stuck(apply(&ingress, &next).await);
        clock.advance(seconds(1));
        if mended {
            state.lock().unwrap().pulls[1]["head"]["sha"] = json!(NEXT);
            assert_eq!(apply(&ingress, &next).await, Handled::Done);
            assert_eq!(snapshots(&bus).last().unwrap().body["push"], 82);
        } else {
            let outcome = apply(&ingress, &next).await;
            told(outcome, &[HEAD, NEXT, "queue of pull request updates"]);
        }
    }
}

// Each later timeline has the row too.
#[tokio::test(start_paused = true)]
async fn rows_out_of_order_ask_for_no_other_commit() {
    let (_bus, clock, state, ingress) = clocked().await;
    let next = at(&ingress, &state, NEXT);
    {
        let mut f = state.lock().unwrap();
        f.ref_updates = vec![RETURN, NEXT];
        f.timeline = json!([push(81, HEAD), push(83, RETURN), push(82, NEXT)]);
    }
    for _ in 0..3 {
        stuck(apply(&ingress, &next).await);
        clock.advance(seconds(100));
    }
    let outcome = apply(&ingress, &next).await;
    told(
        outcome,
        &["no usable answer", "Another commit does not help"],
    );
}

// Deliveries do not come in the order of their pushes.
#[tokio::test(start_paused = true)]
async fn an_older_push_notice_leaves_a_newer_one_that_failed() {
    for older in [true, false] {
        let (_bus, clock, state, ingress) = clocked().await;
        state.lock().unwrap().first_push();
        at(&ingress, &state, NEXT);
        let a = || sync_hook(&state);
        let first = a();
        let again = a();
        fresh_head(&ingress, &state, 83);
        {
            let mut f = state.lock().unwrap();
            let later = json!("2026-12-18T17:00:02Z");
            f.timeline[2]["created_at"] = later.clone();
            f.pulls[1]["updated_at"] = later;
        }
        let b = a();
        let kept = || ingress.kept.items().len();
        state.lock().unwrap().timeline_unavailable = true;
        assert_eq!(delivery(&ingress, b).await, Err(StatusCode::BAD_GATEWAY));
        assert_eq!(kept(), 1);
        state.lock().unwrap().timeline_unavailable = !older;
        let outcome = delivery(&ingress, first).await;
        assert_eq!(outcome.is_ok(), older, "{outcome:?}");
        // The newer one stays, also where the older one is kept beside it.
        assert_eq!(kept(), if older { 1 } else { 2 });
        if !older {
            // The same notice once more is no other one.
            assert!(delivery(&ingress, again).await.is_err());
            assert_eq!(kept(), 2);
        }
        // The newer one is tried again until it is taken.
        state.lock().unwrap().timeline_unavailable = false;
        let key = crate::fact::digest(&("demo", None::<u64>, 40, "push"));
        let hub = ingress.hub.clone();
        let mut taken = hub.doc_watch(&format!("doc.forge.last.{key}")).await;
        let taken = taken.as_mut().unwrap();
        let newer = async { while taken.next().await.unwrap().unwrap().value != 83 {} };
        let work = resend::work(ingress.clone());
        tokio::pin!(work);
        // Each waits for its first pause.
        assert!(futures::poll!(work.as_mut()).is_pending());
        clock.advance(seconds(1));
        tokio::select! {
            () = &mut work => unreachable!("the worker ended"),
            () = newer => (),
        }
    }
}
