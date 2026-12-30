//! An implementor with a result to work on, whose account has no allowance for
//! long, goes to another account. One that waits for review or landing stays (#7128).
use super::quota::{binds, offered, reviewing, writing};
use super::*;
use crate::review::routing::landing::{asked, give};
use crate::step::{assign, full_for, limited, request, set_aside, take};

const TIMELINE: &str = "doc.state.timeline.demo.12";
const DESK: &str = "controller";

/// A failed test run is sent to the implementor.
async fn sent(p: &Player) -> String {
    let fail = event("roles/note.test.v1.examples/ok/fail", 0);
    let seat: Seat = serde_json::from_value(worker().unwrap()).unwrap();
    let note = Draft::new("note.test", fail.body)
        .id("test-result")
        .about(fail.env.about.unwrap());
    let tester = p.connect("tester.tester-a");
    tester.send_note_to(&seat, note).await.unwrap();
    "test-result".into()
}

/// The same, and state's timeline has that the bridge took the note. The coordinator
/// itself is told nothing, as before a start.
async fn result(p: &Player) -> String {
    let id = sent(p).await;
    row(p, json!({"state":"taken","seat":worker().unwrap()})).await;
    id
}

/// The bridge says this of that note, and state has yet to fold it.
fn bridge_says(p: &Player, state: &str, edit: impl FnOnce(&mut Value)) {
    let mut m = event("bridge/evt.bridge.note.v1.examples/ok/taken", 0);
    m.env.id = format!("result-{state}");
    m.body["note"] = json!("test-result");
    m.body["kind"] = json!("note.test");
    m.body["sender"] = json!("tester.tester-a");
    m.body["seat"] = worker().unwrap();
    m.body["state"] = json!(state);
    edit(&mut m.body);
    inject(p, &mut m);
}

/// The next row of the timeline says this of that note.
async fn row(p: &Player, says: Value) {
    caught_up(p, 0).await;
    revise(p, "state", TIMELINE, |doc| {
        let rows = doc["rows"].as_array_mut().unwrap();
        let place = rows.len() + 1;
        let mut note = json!({"id":"test-result","kind":"note.test","sender":"tester.tester-a"});
        note.as_object_mut()
            .unwrap()
            .extend(says.as_object().unwrap().clone());
        rows.push(
            json!({"place":place,"id":format!("said-{place}"),"kind":"evt.bridge.note",
            "sender":"bridge.host-a","at":"20261218T000000Z","state":"CODING","note":note}),
        );
    })
    .await;
}

/// The bridge's document of the note names this seat.
async fn seat_is(p: &Player, seat: Value) {
    let doc = json!({"note":"test-result","seq":1,"seat":seat});
    let key = "doc.bridge.note.test-result";
    let bridge = p.connect("bridge.host-a");
    if bridge.doc_get(key).await.unwrap().is_some() {
        revise(p, "bridge.host-a", key, |d| *d = doc).await;
    } else {
        bridge.doc_create(key, doc).await.unwrap();
    }
}

async fn says(p: &Player, ctx: &Ctx, id: &str) {
    let mut m = limited(0, "demo", 12, "claude-a");
    m.env.id = id.into();
    inject(p, &mut m);
    give(ctx, &m).await;
}

#[tokio::test]
async fn a_result_goes_with_the_implementor_and_no_note_goes_out() {
    let (mut p, unit, ctx) = writing(&["claude-a", "claude-b"]).await;
    let answering = p.answer_requests(&unit).await;
    full_for(&p, &ctx, "claude-a", 480).await;
    says(&p, &ctx, "limited-1").await;
    assert!(binds(&p).is_empty(), "nothing waits");
    let id = result(&p).await;
    says(&p, &ctx, "limited-2").await;
    let bound = binds(&p);
    assert_eq!(bound.len(), 1);
    assert_eq!(bound[0].body["account"], "claude-b");
    assert_eq!(bound[0].body["number"], 2);
    let moved = decisions(&p, "assign");
    assert_eq!(moved.len(), 1);
    assert_eq!(moved[0].body["rule"], "account-wait");
    let why = moved[0].body["reason"].as_str().unwrap();
    assert!(why.contains(&id), "{why}");
    assert!(all(&p, "note.assign").is_empty());
    assert!(answering.findings().is_empty());
    assert_eq!(p.check_published(&unit), Vec::<String>::new());
}

#[tokio::test]
async fn a_result_that_a_turn_took_holds_no_account() {
    let (p, unit, ctx) = writing(&["claude-a", "claude-b"]).await;
    let answering = p.answer_requests(&unit).await;
    full_for(&p, &ctx, "claude-a", 480).await;
    result(&p).await;
    row(
        &p,
        json!({"state":"ended","end":"turn","seat":worker().unwrap()}),
    )
    .await;
    says(&p, &ctx, "limited-1").await;
    assert!(binds(&p).is_empty());
    assert!(answering.findings().is_empty());
}

/// A note that was moved waits at the seat that its document names. A bridge tells of
/// each seat once, so one that comes back has no second row.
#[tokio::test]
async fn a_result_that_was_moved_counts_where_it_is_now() {
    let (p, unit, ctx) = writing(&["claude-a", "claude-b"]).await;
    let answering = p.answer_requests(&unit).await;
    full_for(&p, &ctx, "claude-a", 480).await;
    result(&p).await;
    let desk = json!({"kind":"control","name":DESK});
    seat_is(&p, desk.clone()).await;
    // State has yet to fold the move, and then it has.
    says(&p, &ctx, "limited-1").await;
    assert!(binds(&p).is_empty());
    row(
        &p,
        json!({"state":"ended","end":"move","seat":worker().unwrap()}),
    )
    .await;
    says(&p, &ctx, "limited-2").await;
    assert!(binds(&p).is_empty());

    row(&p, json!({"state":"ended","end":"move","seat":desk})).await;
    seat_is(&p, worker().unwrap()).await;
    says(&p, &ctx, "limited-3").await;
    let bound = binds(&p);
    assert_eq!(bound.len(), 1);
    assert_eq!(bound[0].body["account"], "claude-b");
    assert!(answering.findings().is_empty());
}

/// The operator's step sends a note of its own only where none waits, also while state is
/// behind the bridge or has no timeline of the task.
#[tokio::test]
async fn an_assign_finds_a_result_that_state_has_yet_to_fold() {
    for (timeline, ended) in [(true, false), (true, true), (false, false)] {
        let (p, unit, ctx) = writing(&["claude-a", "claude-b"]).await;
        let answering = p.answer_requests(&unit).await;
        if timeline {
            caught_up(&p, 0).await;
        }
        let id = sent(&p).await;
        bridge_says(&p, "taken", |_| ());
        if ended {
            bridge_says(&p, "ended", |b| {
                b["end"] = json!("turn");
                b["turn"] = json!("20261218T170000Z-host-a-impl-demo-12-1-1");
            });
        }
        let mut value = assign();
        value["account"] = json!("claude-b");
        let mut ask = request("ov-1", 12, value);
        ask.body["item"]["repo"] = json!("demo");
        set_aside(take(&ctx, &ask).await);
        let case = format!("{timeline} {ended}");
        assert_eq!(binds(&p).len(), 1, "{case}");
        assert_eq!(all(&p, "note.assign").len(), usize::from(ended), "{case}");
        let decision = decisions(&p, "assign").pop().unwrap();
        let why = decision.body["reason"].as_str().unwrap();
        assert_eq!(why.contains(&id), !ended, "{case}: {why}");
        assert!(answering.findings().is_empty());
    }
}

/// The bridge goes by no reservation, so the worker goes on in five minutes.
#[tokio::test]
async fn a_long_reservation_moves_no_worker_whose_window_ends_soon() {
    let (p, unit, ctx) = writing(&["claude-a", "claude-b"]).await;
    let answering = p.answer_requests(&unit).await;
    full_for(&p, &ctx, "claude-a", 5).await;
    let (_, reading) = super::quota::reading(&ctx, "claude-a").await;
    revise(&p, "rules", "doc.rules.rules", |r| {
        r["usage_dispatch"] = json!({"guards":{},"reservations":[{"id":"r-1","seat":DESK,
            "runtime":reading["runtime"],"account":reading["account"],
            "since":"20261217T000000Z","until":"20261219T000000Z"}]});
    })
    .await;
    result(&p).await;
    says(&p, &ctx, "limited-1").await;
    assert!(binds(&p).is_empty());
    assert!(answering.findings().is_empty());
}

#[tokio::test]
async fn a_change_that_waits_for_review_or_landing_keeps_its_author_where_it_is() {
    for verdict in ["clean", "findings"] {
        let (p, unit, ctx, ask) = reviewing(false).await;
        offered(&p, &["claude-a", "claude-b"]).await;
        let answering = p.answer_requests(&unit).await;
        full_for(&p, &ctx, "claude-a", 480).await;
        result(&p).await;
        // The one bind is the reviewer's.
        says(&p, &ctx, "limited-1").await;
        assert_eq!(binds(&p).len(), 1, "{verdict}");

        let mut said = receipt(&ask, 0, NEON, verdict);
        said.env.id = "receipt-1".into();
        inject(&p, &mut said);
        give(&ctx, &said).await;
        says(&p, &ctx, "limited-2").await;
        let bound = binds(&p);
        if verdict == "clean" {
            assert_eq!(asked(&p).len(), 1);
            assert_eq!(bound.len(), 1);
        } else {
            // The findings are work, and go with the worker.
            assert_eq!(all(&p, "note.sendback").len(), 1);
            assert_eq!(bound.len(), 2);
            assert_eq!(bound[1].body["account"], "claude-b");
        }
        assert!(answering.findings().is_empty());
    }
}
