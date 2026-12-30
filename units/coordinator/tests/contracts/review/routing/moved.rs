//! An implementor with a result to work on, whose account has no allowance for
//! long, goes to another account. One that waits for review or landing stays (#7128).
use super::quota::{binds, offered, reviewing, writing};
use super::*;
use crate::review::routing::landing::{asked, give};
use crate::step::{full_for, limited};

const NOTES: &str = "doc.coordinator.notes.worker.impl.demo.12";

/// A failed test run comes to the implementor, and its bridge takes the note.
async fn result(p: &Player, ctx: &Ctx) -> String {
    let fail = event("roles/note.test.v1.examples/ok/fail", 0);
    let seat: Seat = serde_json::from_value(worker().unwrap()).unwrap();
    let note = Draft::new("note.test", fail.body)
        .id("test-result")
        .about(fail.env.about.unwrap());
    let tester = p.connect("tester.tester-a");
    tester.send_note_to(&seat, note).await.unwrap();
    give(ctx, &told_of(p, "taken", |_| ())).await;
    "test-result".into()
}

/// What the bridge says of that note.
fn told_of(p: &Player, state: &str, edit: impl FnOnce(&mut Value)) -> Message {
    let mut m = event("bridge/evt.bridge.note.v1.examples/ok/taken", 0);
    m.env.id = format!("result-{state}");
    m.body["note"] = json!("test-result");
    m.body["kind"] = json!("note.test");
    m.body["sender"] = json!("tester.tester-a");
    m.body["seat"] = worker().unwrap();
    m.body["state"] = json!(state);
    edit(&mut m.body);
    inject(p, &mut m);
    m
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
    let id = result(&p, &ctx).await;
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
    result(&p, &ctx).await;
    assert!(ctx.hub.doc_get(NOTES).await.unwrap().is_some());
    let ended = told_of(&p, "ended", |b| {
        b["end"] = json!("turn");
        b["turn"] = json!("20261218T170000Z-host-a-impl-demo-12-1-1");
    });
    for _ in 0..2 {
        give(&ctx, &ended).await;
        assert!(ctx.hub.doc_get(NOTES).await.unwrap().is_none());
    }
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
        result(&p, &ctx).await;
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
