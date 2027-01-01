//! Where the activity feed has the branch's history, and how far to read.
use super::transitions::{at, opened, snapshots};
use super::*;

const LAST: &str = "dddddddddddddddddddddddddddddddddddddddd";

fn late(change: impl FnOnce(&mut Forge)) -> (MemoryHub, Arc<StdMutex<Forge>>, Arc<Ingress>) {
    let (bus, _) = MemoryHub::scripted();
    let mut forge = Forge {
        late_branch: true,
        ..Default::default()
    };
    change(&mut forge);
    let state = Arc::new(StdMutex::new(forge));
    let ingress = start(&bus, &state);
    (bus, state, ingress)
}

// Forgejo gives the PR and its opening row the same time.
fn opening_row(state: &StdMutex<Forge>, head: &str, created: &str) {
    let mut f = state.lock().unwrap();
    f.pulls[1]["created_at"] = json!(created);
    let mut row = push(81, head);
    row["user"]["id"] = json!(7);
    f.timeline = json!([row]);
}

async fn push_and_bind(bus: &MemoryHub, state: &Arc<StdMutex<Forge>>) {
    {
        let mut f = state.lock().unwrap();
        f.timeline.as_array_mut().unwrap().push(push(82, NEXT));
        f.ref_updates = vec![NEXT];
    }
    let restarted = start(bus, state);
    let next = at(&restarted, state, NEXT);
    assert_eq!(apply(&restarted, &next).await, Handled::Done);
    let events = snapshots(bus);
    assert_eq!(events.len(), 2);
    assert_eq!(events[1].body["push"], 82);
    assert_eq!(state.lock().unwrap().posts, 1);
}

#[tokio::test(start_paused = true)]
async fn a_first_push_recorded_after_the_pr_is_its_opening() {
    let (bus, state, ingress) = late(|_| {});
    assert_eq!(apply(&ingress, &ready_note(&ingress)).await, Handled::Done);
    push_and_bind(&bus, &state).await;
}

#[tokio::test(start_paused = true)]
async fn background_history_unblocks_the_first_ready_snapshot() {
    let (bus, state, ingress) = late(|_| {});
    let ready = ready_note(&ingress);
    let target = ("demo".into(), 40);
    ingress.anchors.put(target.clone());
    assert!(
        matches!(apply(&ingress, &ready).await, Handled::Stuck(why) if why.contains("history is pending"))
    );

    record::anchors::once(&ingress).await;
    let hub = ingress.hub.as_ref();
    let repo = ingress.repos.values().next().unwrap();
    let cursor = hub.doc_get(&open_key()).await.unwrap().unwrap();
    assert_eq!(cursor.value["progress"]["anchor"]["head"], HEAD);
    assert!(record::published(hub, repo, 40).await.unwrap().is_none());

    // The next read can already be queued when Ready retries.
    ingress.anchors.put(target);
    assert_eq!(apply(&ingress, &ready).await, Handled::Done);
    assert_eq!(snapshots(&bus).len(), 1);
    assert_eq!(state.lock().unwrap().posts, 1);
}

#[tokio::test(start_paused = true)]
async fn a_later_push_before_the_first_binding_is_not_the_opening() {
    // The reply names the opening, but the first Ready cannot read the feed.
    let (bus, state, ingress) = late(|f| f.activity_unavailable = true);
    let first = ready_note(&ingress);
    assert!(matches!(apply(&ingress, &first).await, Handled::Stuck(_)));
    {
        let mut f = state.lock().unwrap();
        f.activity_unavailable = false;
        f.first_push();
    }
    let restarted = start(&bus, &state);
    let next = at(&restarted, &state, NEXT);
    assert_eq!(apply(&restarted, &next).await, Handled::Done);
    let events = snapshots(&bus);
    assert_eq!(events.len(), 1);
    let about = events[0].env.about.as_ref().unwrap();
    assert_eq!(about.head.as_deref(), Some(NEXT));
    assert_eq!(state.lock().unwrap().posts, 1);
}

#[tokio::test(start_paused = true)]
async fn after_a_lost_reply_the_opening_row_names_the_first_push() {
    let (bus, state, ingress) = late(|f| f.lose_reply = true);
    let ready = ready_note(&ingress);
    assert!(matches!(apply(&ingress, &ready).await, Handled::Stuck(_)));
    opening_row(&state, HEAD, DATE);
    let restarted = start(&bus, &state);
    assert_eq!(apply(&restarted, &ready).await, Handled::Done);
    push_and_bind(&bus, &state).await;
}

#[tokio::test(start_paused = true)]
async fn a_first_push_without_matching_evidence_defers() {
    // The reply named another head than the first push in the feed.
    let (bus, state, ingress) = late(|f| f.activity_unavailable = true);
    let ready = ready_note(&ingress);
    assert!(matches!(apply(&ingress, &ready).await, Handled::Stuck(_)));
    {
        let mut f = state.lock().unwrap();
        f.activity_unavailable = false;
        f.opening = NEXT;
        f.ref_updates = vec![HEAD];
    }
    let restarted = start(&bus, &state);
    assert!(matches!(apply(&restarted, &ready).await, Handled::Stuck(_)));
    // Without the reply, a row of another head or time is no evidence.
    for (head, created) in [(NEXT, DATE), (HEAD, "2026-12-18T16:59:58Z")] {
        let (_bus, state, ingress) = late(|f| f.lose_reply = true);
        let ready = ready_note(&ingress);
        assert!(matches!(apply(&ingress, &ready).await, Handled::Stuck(_)));
        opening_row(&state, head, created);
        assert!(matches!(apply(&ingress, &ready).await, Handled::Stuck(_)));
    }
}

#[tokio::test(start_paused = true)]
async fn a_ready_stops_reading_at_the_last_verified_position() {
    let (bus, state, _) = opened().await;
    // The second Ready reads back to the first one's place on page three.
    state.lock().unwrap().unrelated = 120;
    push_and_bind(&bus, &state).await;
    // The PR's creation is now out of reach.
    {
        let mut f = state.lock().unwrap();
        f.feed_pages = 2;
        f.timeline.as_array_mut().unwrap().push(push(83, LAST));
        f.ref_updates.push(LAST);
    }
    let restarted = start(&bus, &state);
    let last = at(&restarted, &state, LAST);
    assert_eq!(apply(&restarted, &last).await, Handled::Done);
    let events = snapshots(&bus);
    assert_eq!(events.len(), 3);
    assert_eq!(events[2].body["push"], 83);
}

// Each new row moves the older ones on by one place, also past a whole page.
#[tokio::test(start_paused = true)]
async fn rows_that_arrive_during_the_read_do_not_end_it() {
    let more: [fn(&mut Forge); 2] = [|f| f.unrelated += 1, |f| f.unrelated += 60];
    for more in more {
        let (bus, _) = MemoryHub::scripted();
        let state = Arc::new(StdMutex::new(Forge {
            unrelated: 60,
            change: Some(("activities/feeds?page=2", 1, more)),
            ..Default::default()
        }));
        let ingress = start(&bus, &state);
        assert_eq!(apply(&ingress, &ready_note(&ingress)).await, Handled::Done);
        assert!(state.lock().unwrap().change.is_none());
        assert_eq!(snapshots(&bus).len(), 1);
    }
}

// Forgejo leaves the rows out and gives no error (#3657).
#[tokio::test(start_paused = true)]
async fn a_feed_with_no_push_of_the_branch_says_so_and_goes_on_once_they_are_seen() {
    let why = |outcome| match outcome {
        Handled::Stuck(why) => why,
        other => panic!("not stuck: {other:?}"),
    };
    for lose_reply in [false, true] {
        let (_bus, state, ingress) = late(|f| {
            f.unseen = true;
            f.lose_reply = lose_reply;
        });
        let ready = ready_note(&ingress);
        let first = why(apply(&ingress, &ready).await);
        assert_eq!(first.contains("was lost"), lose_reply, "{first}");
        if lose_reply {
            opening_row(&state, HEAD, DATE);
        }
        let again = why(apply(&ingress, &ready).await);
        for part in [
            "activity feed has no push of branch tasks/demo-12",
            "may not be allowed to see the pusher's activity",
        ] {
            assert!(again.contains(part), "{again}");
        }
        // A read that failed is another case, and is named too.
        state.lock().unwrap().activity_unavailable = true;
        let failed = why(apply(&ingress, &ready).await);
        assert!(!failed.contains("may not be allowed"), "{failed}");
        assert!(failed.contains("no usable answer on the "), "{failed}");
        {
            let mut f = state.lock().unwrap();
            f.activity_unavailable = false;
            f.unseen = false;
        }
        assert_eq!(apply(&ingress, &ready).await, Handled::Done);
        assert_eq!(state.lock().unwrap().posts, 1);
    }
}

// Neither history has the push to NEXT, but the next one starts from it (#4545).
#[tokio::test(start_paused = true)]
async fn a_push_missing_from_the_feed_is_named_with_those_on_both_sides() {
    let (bus, state, ingress) = opened().await;
    {
        let mut f = state.lock().unwrap();
        f.timeline = json!([push(81, HEAD), push(83, LAST)]);
        f.ref_updates = vec![NEXT, LAST];
        f.lost_push = Some(NEXT);
    }
    let last = at(&ingress, &state, LAST);
    let Handled::Stuck(why) = apply(&ingress, &last).await else {
        panic!("not stuck");
    };
    for part in [
        format!("no push of branch {BRANCH} to commit {NEXT}"),
        format!("the recorded push before it is to {HEAD}"),
        format!("the next one goes from {NEXT} to {LAST}"),
    ] {
        assert!(why.contains(&part), "{why}");
    }
    assert!(!why.contains("no usable answer"), "{why}");
    assert_eq!(snapshots(&bus).len(), 1);
    // The forge shows the push after all.
    {
        let mut f = state.lock().unwrap();
        f.timeline = json!([push(81, HEAD), push(82, NEXT), push(83, LAST)]);
        f.lost_push = None;
    }
    assert_eq!(apply(&ingress, &last).await, Handled::Done);
    assert_eq!(snapshots(&bus).last().unwrap().body["push"], 83);
}

#[tokio::test(start_paused = true)]
async fn a_start_goes_on_past_an_open_pull_request_with_an_unseen_pusher() {
    let (bus, _) = MemoryHub::scripted();
    let state = Arc::new(StdMutex::new(Forge {
        unseen: true,
        lose_reply: true,
        open_items: json!([{"number":40},{"number":41}]),
        ..Default::default()
    }));
    let ingress = start(&bus, &state);
    let ready = ready_note(&ingress);
    assert!(matches!(apply(&ingress, &ready).await, Handled::Stuck(_)));

    let restarted = start(&bus, &state);
    let deferred = restarted.reconcile().await.unwrap();
    let numbers: Vec<_> = deferred.iter().map(|(_, number)| *number).collect();
    assert_eq!(numbers, [40]);
    let hub = restarted.hub.as_ref();
    let (repo, number) = deferred[0];
    // The case is this one, and not a read that failed.
    let read = restarted.read(hub, repo, number, None).await;
    assert_eq!(read, Err(sync::NO_PUSH));
    assert!(snapshots(&bus).is_empty());
    assert!(bus.stored().iter().any(|m| m.subject == "evt.forge.issue"
        && m.decode().unwrap().env.about.unwrap().issue == Some(41)));

    state.lock().unwrap().unseen = false;
    let read = restarted.read(hub, repo, number, None).await;
    assert_eq!(read, Ok(()));
    assert_eq!(snapshots(&bus).len(), 1);
}

#[tokio::test(start_paused = true)]
async fn a_scan_warms_a_moving_feed_before_ready_even_across_restart() {
    let (bus, state, ingress) = opened().await;
    let key = open_key();
    let hub = ingress.hub.as_ref();
    let mut doc = hub.doc_get(&key).await.unwrap().unwrap();
    // A cursor from before the upgrade has only the activity ID.
    doc.value["progress"]["anchor"]
        .as_object_mut()
        .unwrap()
        .remove("created");
    hub.doc_update(&key, doc.value, doc.revision).await.unwrap();
    state.lock().unwrap().growing = Some(30_000);
    let scan = start(&bus, &state);
    assert!(scan.reconcile().await.unwrap().is_empty());
    assert_eq!(state.lock().unwrap().growing, Some(30_000));
    // Ready reaches this PR before the worker has taken its turn.
    let ready = ready_note(&scan);
    assert!(
        matches!(apply(&scan, &ready).await, Handled::Stuck(why) if why.contains("history is pending"))
    );
    assert_eq!(state.lock().unwrap().growing, Some(30_000));
    state.lock().unwrap().activity_unavailable = true;
    record::anchors::once(&scan).await;
    state.lock().unwrap().activity_unavailable = false;
    assert!(matches!(apply(&scan, &ready).await, Handled::Stuck(_)));
    assert_eq!(state.lock().unwrap().growing, Some(30_000));
    record::anchors::once(&scan).await;
    assert!(state.lock().unwrap().growing.unwrap() > 30_600);
    assert!(hub.doc_get(&key).await.unwrap().unwrap().value["progress"]["anchor"].is_object());
    // A second pass covers the rows that arrived during the first.
    record::anchors::once(&scan).await;
    let before = state.lock().unwrap().growing.unwrap();
    state.lock().unwrap().growing_push = Some(before);
    push_and_bind(&bus, &state).await;
    let pages = state.lock().unwrap().growing.unwrap() - before;
    assert!((1..=2).contains(&pages), "{pages}");
}

#[tokio::test(start_paused = true)]
async fn first_sight_saves_history_without_claiming_the_pr_or_spending_a_push() {
    let (bus, _) = MemoryHub::scripted();
    let mut forge = Forge::default();
    forge.pulls.push(pull(40, BRANCH));
    forge.unrelated = 120;
    let state = Arc::new(StdMutex::new(forge));
    let scan = start(&bus, &state);
    assert!(scan.reconcile().await.unwrap().is_empty());
    record::anchors::once(&scan).await;
    let restarted = start(&bus, &state);
    let repo = restarted.repos.values().next().unwrap();
    let hub = restarted.hub.as_ref();
    let published = record::published(hub, repo, 40).await.unwrap().unwrap();
    assert_eq!(published.push, 0);
    assert!(published.progress.is_none());
    let origin = record::saved_origin(hub, repo, 40).await.unwrap();
    assert!(origin.anchor.is_some());
    assert_eq!(snapshots(&bus).len(), 1);
}

fn open_key() -> String {
    format!(
        "doc.forge.last.{}",
        crate::fact::digest(&("demo", None::<u64>, 40, "open"))
    )
}

async fn cold() -> (
    MemoryHub,
    hgl_ai_kit::ScriptedClock,
    Arc<StdMutex<Forge>>,
    Arc<Ingress>,
) {
    let (bus, clock) = MemoryHub::scripted();
    let state = Arc::new(StdMutex::new(Forge::default()));
    let ingress = start(&bus, &state);
    assert_eq!(apply(&ingress, &ready_note(&ingress)).await, Handled::Done);
    let mut doc = ingress.hub.doc_get(&open_key()).await.unwrap().unwrap();
    doc.value["progress"]["anchor"] = Value::Null;
    ingress
        .hub
        .doc_update(&open_key(), doc.value, doc.revision)
        .await
        .unwrap();
    let scan = start(&bus, &state);
    assert!(scan.reconcile().await.unwrap().is_empty());
    (bus, clock, state, scan)
}

#[tokio::test(start_paused = true)]
async fn a_push_before_the_first_turn_stays_pending_for_ready() {
    let (bus, _, state, scan) = cold().await;
    {
        let mut f = state.lock().unwrap();
        f.first_push();
        f.growing = Some(30_000);
        f.growing_push = Some(29_930);
    }
    let ready = at(&scan, &state, NEXT);
    assert!(
        matches!(apply(&scan, &ready).await, Handled::Stuck(why) if why.contains("history is pending"))
    );
    assert_eq!(state.lock().unwrap().growing, Some(30_000));
    record::anchors::once(&scan).await;
    let doc = scan.hub.doc_get(&open_key()).await.unwrap().unwrap();
    let progress = &doc.value["progress"];
    assert_eq!(progress["anchor"]["head"], HEAD);
    assert_eq!(progress["anchor"]["push"], 81);
    assert_eq!(progress["through"], 81);
    assert_eq!(doc.value["observed_head"], NEXT);
    assert_eq!(snapshots(&bus).len(), 1);
    let before = state.lock().unwrap().growing.unwrap();
    assert!(before > 30_600);
    assert_eq!(apply(&scan, &ready).await, Handled::Done);
    assert!(state.lock().unwrap().growing.unwrap() - before < 20);
    assert_eq!(snapshots(&bus).last().unwrap().body["push"], 82);
}

#[tokio::test(start_paused = true)]
async fn a_background_anchor_keeps_the_reopen_for_a_missing_row_after_restart() {
    const MIDDLE: &str = "eeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee";
    let (bus, _, state, scan) = cold().await;
    {
        let mut f = state.lock().unwrap();
        f.timeline = json!([
            push(81, HEAD),
            {"id":82,"type":"close","created_at":DATE},
            {"id":83,"type":"reopen","created_at":DATE},
            push(84, NEXT),
            push(86, LAST)
        ]);
        f.status_actions = vec![
            (0, "close_pull_request", 82),
            (0, "reopen_pull_request", 83),
        ];
        f.ref_updates = vec![NEXT, MIDDLE, LAST];
        // All three moves and both status actions have aged off page one.
        f.status_actions
            .extend((0..50).map(|_| (3, "comment_issue", 0)));
    }
    let ready = at(&scan, &state, LAST);
    record::anchors::once(&scan).await;
    let doc = scan.hub.doc_get(&open_key()).await.unwrap().unwrap();
    let progress = &doc.value["progress"];
    assert_eq!(progress["anchor"]["push"], 81);
    assert_eq!(progress["anchor"]["reopens"][0][0], json!([82, 83]));
    assert!(progress["reopen_action"].is_null());
    assert_eq!(snapshots(&bus).len(), 1);
    record::anchors::once(&scan).await;

    let restarted = start(&bus, &state);
    assert_eq!(apply(&restarted, &ready).await, Handled::Done);
    assert_eq!(snapshots(&bus).last().unwrap().body["push"], 86);
    let doc = restarted.hub.doc_get(&open_key()).await.unwrap().unwrap();
    assert_eq!(doc.value["progress"]["anchor"]["push"], 86);
    assert!(doc.value["progress"]["anchor"]["reopens"].is_null());
}

#[tokio::test(start_paused = true)]
async fn a_background_hole_names_the_missing_push_and_waits_for_a_fresh_failure() {
    let (_, clock, state, scan) = cold().await;
    {
        let mut f = state.lock().unwrap();
        f.timeline = json!([push(81, HEAD), push(83, LAST)]);
        f.ref_updates = vec![NEXT, LAST];
        f.lost_push = Some(NEXT);
    }
    let ready = at(&scan, &state, LAST);
    record::anchors::once(&scan).await;
    scan.anchors.put(("demo".into(), 40));
    let Handled::Stuck(why) = apply(&scan, &ready).await else {
        panic!("missing background failure")
    };
    for sha in [HEAD, NEXT, LAST] {
        assert!(why.contains(sha), "{why}");
    }
    clock.advance(chrono::Duration::seconds(301));
    assert!(
        matches!(apply(&scan, &ready).await, Handled::Stuck(why) if why.contains("history is pending"))
    );
    record::anchors::once(&scan).await;
    assert!(matches!(apply(&scan, &ready).await, Handled::Refused(why) if why.contains(NEXT)));
}

#[tokio::test(start_paused = true)]
async fn pending_replay_discards_an_id_only_anchor_but_keeps_the_verified_push() {
    let (bus, state, ingress) = opened().await;
    state.lock().unwrap().first_push();
    let next = at(&ingress, &state, NEXT);
    bus.cut("evt.forge.pr", 0);
    assert!(matches!(apply(&ingress, &next).await, Handled::Stuck(_)));
    let hub = ingress.hub.as_ref();
    let key = record::key("demo", 40);
    for key in [&key, &open_key()] {
        let mut doc = hub.doc_get(key).await.unwrap().unwrap();
        let saved = if doc.value.get("progress").is_some() {
            &mut doc.value["progress"]
        } else {
            &mut doc.value
        };
        saved["anchor"].as_object_mut().unwrap().remove("created");
        hub.doc_update(key, doc.value, doc.revision).await.unwrap();
    }
    let restarted = start(&bus, &state);
    record::resume(restarted.hub.as_ref(), &restarted.docs, &key)
        .await
        .unwrap();
    let doc = hub.doc_get(&open_key()).await.unwrap().unwrap();
    let progress = &doc.value["progress"];
    assert!(progress["anchor"].is_null(), "{progress}");
    assert_eq!(progress["through"], 82);
    assert_eq!(progress["updates"], 1);
    assert_eq!(snapshots(&bus).last().unwrap().body["push"], 82);
}
