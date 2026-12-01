use hgl_ai_proto::{Family, HostRecord, ReceiptKind, Role, Runtime, SeatRecord, utc_now_stamp};
use serde_json::json;

use super::*;
use crate::gate::{self, Opts};
use crate::verdict::{self, SignoffRequest, VerdictOutcome};

const MAIN: &str = "0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a";
const STALE: &str = "9999999999999999999999999999999999999999";

fn owner_bar() -> crate::Settings {
    let mut s = settings();
    s.repos = vec!["alpha".into()];
    s.gates.entry("alpha".into()).or_default().owner_bar = true;
    s
}

async fn register_seats(b: &Bus, s: &crate::Settings) {
    let record = |seat: &str, role: Role| SeatRecord {
        seat: Seat::new(seat).unwrap(),
        role,
        runtime: Runtime::Claude,
        family: Family::Claude,
        model: "test-model".into(),
        effort: None,
        turn: None,
    };
    b.host_put(&HostRecord {
        policy: Default::default(),
        power: Default::default(),
        host: s.host.clone(),
        seats: vec![
            record("architect", Role::Architect),
            record("r2", Role::Reviewer),
        ],
        memcap_gb: 64,
        work_root_free_gb: 200,
        updated_at: utc_now_stamp(),
        bridge: None,
        accounts_capable: false,
    })
    .await
    .unwrap();
}

fn github() -> FakeGh {
    FakeGh::default()
        .on("pulls/7/reviews?", "[]")
        .on("issues/7/comments", "{}")
        .on("api repos/hhenson/alpha/pulls/7", &fixture("pr-open.json"))
        .on(
            "git/ref/heads/main",
            &json!({"object":{"sha":MAIN}}).to_string(),
        )
        .on(
            "reviewThreads",
            r#"{"data":{"repository":{"pullRequest":{"reviewThreads":{"nodes":[]}}}}}"#,
        )
        .on("compare/", r#"{"ahead_by":0,"files":[]}"#)
        .on(
            "git/commits/",
            &json!({"parents":[{"sha":STALE}]}).to_string(),
        )
}

#[tokio::test]
async fn command_refuses_foreign_stale_and_author_seats_before_commenting() {
    let Some(h) = hub() else { return };
    let b = bus(&h).await;
    let s = owner_bar();
    register_seats(&b, &s).await;
    let gh = github();
    let sign = async |seat: &Seat, head: &str| {
        verdict::signoff(
            &gh,
            &s,
            &b,
            SignoffRequest {
                repo: "alpha",
                pr: 7,
                head,
                seat,
                evidence: "Matches the approved design.",
                dry_run: false,
            },
        )
        .await
    };
    let architect = Seat::new("architect").unwrap();
    assert!(sign(&Seat::new("r2").unwrap(), HEAD).await.is_err());
    assert!(matches!(
        sign(&architect, STALE).await.unwrap(),
        VerdictOutcome::Refused(_)
    ));
    register_pr_author(&b, "alpha").await;
    let mut author = b.trees().await.unwrap().pop().unwrap();
    author.seat = architect.clone();
    b.tree_put(&author).await.unwrap();
    assert!(matches!(
        sign(&architect, HEAD).await.unwrap(),
        VerdictOutcome::Refused(_)
    ));
    assert!(
        gh.calls()
            .iter()
            .all(|call| !call.contains("issues/7/comments"))
    );

    b.tree_del(&author.key()).await.unwrap();
    assert!(matches!(
        sign(&architect, HEAD).await.unwrap(),
        VerdictOutcome::Sent(_)
    ));
    assert_eq!(
        gh.calls()
            .iter()
            .filter(|call| call.contains("issues/7/comments"))
            .count(),
        1
    );
    let notes = b
        .read_notes(&[s.controller], 1, 10, Duration::ZERO)
        .await
        .unwrap();
    assert_eq!(notes.len(), 1);
    let n = &notes[0].note;
    assert_eq!(n.sender, architect);
    let r = state::parse_receipt(&n.body).unwrap();
    assert_eq!(r.kind, ReceiptKind::Signoff);
    assert_eq!(r.head, HEAD);
    assert!(state::routed_receipt(&s.owner, n).is_none());
}

#[tokio::test]
async fn owner_bar_excludes_spoofs_and_prior_heads_and_uses_the_architect_family() {
    let Some(h) = hub() else { return };
    let b = bus(&h).await;
    let s = owner_bar();
    let gh = github();
    register_seats(&b, &s).await;
    let send = async |seat: &str, reviewer: &str, head: &str, kind: ReceiptKind| {
        let mut r = state::parse_receipt(&fixture("receipt.json")).unwrap();
        r.kind = kind;
        r.reviewer = Seat::new(reviewer).unwrap();
        r.head = head.into();
        r.family = Family::Claude;
        let mut n = Note::new(
            Seat::new(seat).unwrap(),
            s.controller.clone(),
            Kind::Receipt,
            serde_json::to_string(&r).unwrap(),
        );
        n.repo = Some("alpha".into());
        n.issue = 7;
        n.head = Some(head.into());
        b.send(&n).await.unwrap();
    };
    let run = async || {
        let p = gate::fetch_pr(&gh, &s, "alpha", 7).await.unwrap();
        gate::evaluate(
            &gh,
            &s,
            Some(&b),
            "alpha",
            7,
            HEAD,
            p,
            &Opts::default(),
            false,
            None,
            None,
        )
        .await
        .unwrap()
    };
    send("r2", "architect", HEAD, ReceiptKind::Signoff).await;
    send("r2", "r2", HEAD, ReceiptKind::Signoff).await;
    send("architect", "architect", STALE, ReceiptKind::Signoff).await;
    send("r2", "r2", HEAD, ReceiptKind::Review).await;
    assert!(run().await.line.contains("needs architect sign-off"));

    register_pr_author(&b, "alpha").await;
    let mut author = b.trees().await.unwrap().pop().unwrap();
    // Keep the original tree out of the later external-PR family check.
    b.tree_del(&author.key()).await.unwrap();
    author.seat = Seat::new("architect").unwrap();
    b.tree_put(&author).await.unwrap();
    send("architect", "architect", HEAD, ReceiptKind::Signoff).await;
    assert!(run().await.line.contains("needs architect sign-off"));
    b.tree_del(&author.key()).await.unwrap();
    let line = run().await.line;
    assert!(line.contains("authors' family (claude)"), "{line}");
}
