//! hgl-ai#1905: the Ready comment as `hgl-ai note send` prints it is read as Ready at the
//! head on a Forgejo pull request and gets its tier label in the coordinator's round; a
//! comment that starts with the stamped header is not read as Ready and is reported once.
//! Scope: live NATS JetStream, the in-memory Forgejo fixture.

use hgl_ai_bridge::note_send::Sent;
use serde_json::json;

use super::*;
use crate::testutil::forgejo::Fixture;

const HEAD: &str = "1111111111111111111111111111111111111111";

/// The comment head `note send --kind ready` prints for `hgl-ai#7` at `head`.
fn printed(head: &str) -> String {
    let mut note = Note::new(
        Seat::new("w1").unwrap(),
        Seat::new("controller").unwrap(),
        Kind::Ready,
        "[claude] Ready",
    );
    note.repo = Some("hgl-ai".into());
    note.issue = 7;
    note.head = Some(head.into());
    Sent {
        seq: 1,
        duplicate: false,
        note,
        main: Some("a".repeat(40)),
        family: "claude".into(),
        model: "claude-opus-5-5".into(),
        runtime: "claude".into(),
    }
    .comment_head()
    .unwrap()
}

fn fixture(body: &str) -> Fixture {
    let fx = Fixture::new(&["hgl-ai"]);
    let author = fx.s.note_authors[0].clone();
    fx.api.set(|r| {
        r.labels = (1..)
            .zip(["tier-1", "tier-2", "tier-3"].map(String::from))
            .collect();
        r.pull(7, HEAD);
        r.issue(7)
            .comments
            .push(json!({"id": 1, "body": body, "user": {"login": author},
            "created_at": "2026-12-12T10:00:00Z", "updated_at": "2026-12-12T10:00:00Z"}));
    });
    fx
}

async fn round(fx: &Fixture, b: &Bus) {
    let options = CoordOpts {
        once: true,
        dry_run: false,
        interval: coord::MIN_INTERVAL,
    };
    Box::pin(fx.run(coord::run(
        &fx.gh,
        &fx.s,
        Some(b),
        &options,
        &mut Vec::new(),
    )))
    .await
    .unwrap();
}

fn labels(fx: &Fixture) -> Vec<String> {
    fx.api.set(|r| {
        r.issue(7)
            .labels
            .clone()
            .iter()
            .map(|id| r.labels[id].clone())
            .collect()
    })
}

async fn alerts(fx: &Fixture, b: &Bus) -> Vec<Note> {
    b.read_notes(
        std::slice::from_ref(&fx.s.controller),
        0,
        100,
        Duration::ZERO,
    )
    .await
    .unwrap()
    .into_iter()
    .map(|n| n.note)
    .filter(|n| n.body.contains("stamped header"))
    .collect()
}

#[tokio::test]
async fn a_ready_posted_as_printed_is_read_at_the_head_and_gets_its_tier_label() {
    let Some(h) = hub() else { return };
    let b = bus(&h).await;
    let fx = fixture(&format!("{}\n\nChecks pass.", printed(HEAD)));
    Box::pin(round(&fx, &b)).await;
    let prs = b.state_get(state::KEY_PRS).await.unwrap().unwrap().value;
    assert!(prs.contains(&format!("hgl-ai\t7\t{HEAD}")), "{prs}");
    assert_eq!(labels(&fx), ["tier-2"], "an empty diff is tier 2");
    assert!(alerts(&fx, &b).await.is_empty());
}

#[tokio::test]
async fn a_comment_led_by_the_stamped_header_is_not_ready_and_is_reported_once() {
    let Some(h) = hub() else { return };
    let b = bus(&h).await;
    let header = printed(HEAD).lines().nth(1).unwrap().to_string();
    let fx = fixture(&format!("{header}\n\n[claude] Ready. Checks pass."));
    Box::pin(round(&fx, &b)).await;
    Box::pin(round(&fx, &b)).await;
    assert!(labels(&fx).is_empty());
    let sent = alerts(&fx, &b).await;
    assert_eq!(sent.len(), 1, "{sent:?}");
    assert_eq!(sent[0].repo.as_deref(), Some("hgl-ai"));
    assert_eq!(sent[0].issue, 7);
    assert_eq!(sent[0].head.as_deref(), Some(HEAD));
    assert!(sent[0].body.contains("not a note line"), "{}", sent[0].body);
}
