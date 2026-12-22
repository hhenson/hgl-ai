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
