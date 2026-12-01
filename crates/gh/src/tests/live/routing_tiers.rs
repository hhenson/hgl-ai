use super::*;
use hgl_ai_config::ReviewPool;
use hgl_ai_proto::{
    Family, HostRecord, Role, Runtime, SeatRecord, TaskKey, TreeRecord, utc_now_stamp,
};
use serde_json::json;

const MAIN: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const NEXT: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
const BRANCH: &str = "codex/q980-fix";

fn scripted(s: &crate::Settings, head: &str, path: &str) -> FakeGh {
    let mut pr = crate::testutil::tiered_pr(s, head, MAIN, &[]);
    pr["head"]["ref"] = BRANCH.into();
    for side in ["base", "head"] {
        pr[side]["repo"]["full_name"] = s.full("alpha").into();
    }
    FakeGh::default()
        .on("git/ref/heads/main", &json!({"object": {"sha": MAIN}}).to_string())
        .on("pulls/7", &pr.to_string())
        .on(&format!("compare/{MAIN}...{head}?per_page=1"), &json!({"files": [{"filename": path, "status": "modified", "additions": 1, "deletions": 0}]}).to_string())
        .on("closingIssuesReferences", &json!({"data":{"repository":{"pullRequest":{"closingIssuesReferences":{"nodes":[]}}}}}).to_string())
        .on("/events?per_page=100", "[]")
        .on("issues/980", &json!({"number":980,"labels":[],"repository_url":format!("https://api.github.com/repos/{}", s.full("alpha"))}).to_string())
}

fn infos(s: &crate::Settings, head: &str) -> Vec<crate::table::PrInfo> {
    let response = json!({"data": {"rateLimit":{"cost":1,"remaining":1000,"resetAt":"2100-01-01T00:00:00Z"},"r0":{"pullRequests":{"nodes":[{"number":7,"headRefOid":head,"headRefName":BRANCH,"baseRefName":"main"}]}}}});
    crate::table::parse_batch(
        &response,
        &s.repos,
        &s.review_bot,
        &s.note_authors,
        &s.owner,
        &utc_now_stamp(),
    )
    .unwrap()
    .0
}

async fn setup(b: &Bus) -> (crate::Settings, Seat, Seat, Seat) {
    let mut s = settings();
    s.repos = vec!["alpha".into()];
    s.gates.entry("alpha".into()).or_default().tier3_paths = Some(vec!["sensitive/".into()]);
    let (author, r1, r2) = (
        Seat::new("w1").unwrap(),
        Seat::new("r1").unwrap(),
        Seat::new("r2").unwrap(),
    );
    s.review_pools.insert(
        "alpha".into(),
        ReviewPool {
            tier2: Some(vec![r1.clone()]),
            tier3: Some(vec![r2.clone()]),
            ..Default::default()
        },
    );
    b.host_put(&HostRecord {
        host: "test".into(),
        seats: [r1.clone(), r2.clone()]
            .into_iter()
            .map(|seat| SeatRecord {
                seat,
                role: Role::Reviewer,
                runtime: Runtime::Agy,
                family: Family::Claude,
                model: "test".into(),
                effort: None,
                turn: None,
            })
            .collect(),
        memcap_gb: 64,
        work_root_free_gb: 200,
        updated_at: utc_now_stamp(),
        bridge: None,
        accounts_capable: false,
    })
    .await
    .unwrap();
    b.tree_put(&TreeRecord {
        host: "test".into(),
        seat: author.clone(),
        task: TaskKey {
            repo: "alpha".into(),
            issue: 980,
        },
        review: false,
        path: "tree".into(),
        branch: Some(BRANCH.into()),
        created_at: utc_now_stamp(),
        size_bytes: 0,
        families: vec![Family::Gpt],
        class: None,
        class_seq: None,
        seq: Some(1),
        handoff_seq: Some(1),
    })
    .await
    .unwrap();
    (s, author, r1, r2)
}

fn ready(s: &crate::Settings, author: &Seat, head: &str) -> Note {
    let mut n = Note::new(author.clone(), s.coord_seat.clone(), Kind::Ready, "Ready");
    n.repo = Some("alpha".into());
    n.issue = 980;
    n.head = Some(head.into());
    n
}

#[tokio::test]
async fn malformed_receipts_alert_controller_and_reviewer_once() {
    let Some(h) = hub() else { return };
    let b = bus(&h).await;
    let s = settings();
    let reviewer = Seat::new("r1").unwrap();
    let receipt = |sender: Seat, recipient: Seat, body: &str| {
        let mut n = Note::new(sender, recipient, Kind::Receipt, body);
        n.repo = Some("alpha".into());
        n.issue = 7;
        n.head = Some(HEAD.into());
        n
    };
    let first = b
        .send(&receipt(
            reviewer.clone(),
            s.coord_seat.clone(),
            "[kimi] Receipt: alpha#7 clean (raw body)",
        ))
        .await
        .unwrap()
        .seq;
    let second = b
        .send(&receipt(
            reviewer.clone(),
            s.controller.clone(),
            r#"{"repo":"alpha","pr":7}"#,
        ))
        .await
        .unwrap()
        .seq;
    for (sender, body) in [
        ("r1", fixture("receipt.json")),
        (
            "desk",
            "[desk] Sets: alpha#7 at 1f461fa7 on main 0a0a0a0a, exit 0: report".into(),
        ),
        ("builder-linux", r#"{"id":"build-1"}"#.into()),
    ] {
        b.send(&receipt(
            Seat::new(sender).unwrap(),
            s.controller.clone(),
            &body,
        ))
        .await
        .unwrap();
    }
    let gh = FakeGh::default();
    crate::routing::round(&gh, &s, &b, &[]).await.unwrap();

    // Replay a persisted rejection after its messages were published.
    b.state_put(
        "coord.routing",
        &json!({
            "after": second - 1,
            "digest": [],
            "outbox": {
                "seq": second,
                "action": {"RejectReceipt": {"to": reviewer, "diagnostic": "PROTO-19 JSON"}},
                "line": null
            }
        })
        .to_string(),
    )
    .await
    .unwrap();
    crate::routing::round(&gh, &s, &b, &[]).await.unwrap();

    let notes = b
        .read_notes(&[reviewer.clone(), s.controller], first, 20, Duration::ZERO)
        .await
        .unwrap();
    let alerts: Vec<_> = notes.iter().filter(|n| n.note.kind == Kind::Note).collect();
    assert_eq!(alerts.len(), 4);
    for seq in [first, second] {
        let matching: Vec<_> = alerts
            .iter()
            .filter(|n| n.note.body.contains(&format!("sequence {seq}.")))
            .collect();
        assert_eq!(matching.len(), 2);
        assert_ne!(matching[0].note.recipient, matching[1].note.recipient);
        for n in matching {
            assert_eq!(n.note.sender, s.coord_seat);
            assert!(n.note.body.contains("Review receipt from r1 rejected"));
            assert!(n.note.body.contains("PROTO-19 JSON"));
            assert!(!n.note.body.contains("raw body"));
        }
    }
    assert!(gh.calls().is_empty());
}

#[tokio::test]
async fn tier_change_retargets_and_unsent_outbox_replans() {
    let Some(h) = hub() else { return };
    let b = bus(&h).await;
    let (s, author, r1, r2) = setup(&b).await;
    let first = b.send(&ready(&s, &author, HEAD)).await.unwrap().seq;
    crate::routing::round(&scripted(&s, HEAD, "src/lib.rs"), &s, &b, &infos(&s, HEAD))
        .await
        .unwrap();
    let reviews = b
        .read_notes(&[r1.clone(), r2.clone()], first, 10, Duration::ZERO)
        .await
        .unwrap();
    assert_eq!(reviews.len(), 1);
    assert_eq!(reviews[0].note.recipient, r1);
    let seq = b.send(&ready(&s, &author, NEXT)).await.unwrap().seq;
    // Simulate a restart after the old tier's review plan was persisted, before delivery.
    b.state_put("coord.routing", &json!({"after":seq-1,"digest":[],"outbox":{"seq":seq,"action":{"Review":{"pr":7,"to":r1,"earlier":null,"url":""}},"line":"old plan"}}).to_string()).await.unwrap();
    let gh = scripted(&s, NEXT, "sensitive/gate.rs");
    crate::routing::round(&gh, &s, &b, &infos(&s, NEXT))
        .await
        .unwrap();
    let reviews = b
        .read_notes(&[r1.clone(), r2.clone()], seq, 10, Duration::ZERO)
        .await
        .unwrap();
    assert_eq!(reviews.len(), 1);
    assert_eq!(reviews[0].note.recipient, r2);
    assert_eq!(reviews[0].note.head.as_deref(), Some(NEXT));
    assert!(reviews[0].note.body.contains("r1"));
    assert!(gh.calls().iter().any(|c| c.contains("compare/")));
    crate::routing::round(&gh, &s, &b, &infos(&s, NEXT))
        .await
        .unwrap();
    assert_eq!(
        b.read_notes(&[r1, r2], seq, 10, Duration::ZERO)
            .await
            .unwrap()
            .len(),
        1
    );
}

#[tokio::test]
async fn tier_read_rate_limit_retries_and_other_errors_forward() {
    let Some(h) = hub() else { return };
    let b = bus(&h).await;
    let (s, author, r1, r2) = setup(&b).await;
    let seq = b.send(&ready(&s, &author, HEAD)).await.unwrap().seq;
    let limited = FakeGh::default().fail("git/ref/heads/main", "HTTP 429: secret-token");
    let error = crate::routing::round(&limited, &s, &b, &infos(&s, HEAD))
        .await
        .unwrap_err()
        .to_string();
    assert!(!error.contains("secret-token"), "{error}");
    assert!(
        b.read_notes(
            &[r1.clone(), r2.clone(), s.controller.clone()],
            seq,
            10,
            Duration::ZERO
        )
        .await
        .unwrap()
        .is_empty()
    );
    crate::routing::round(&scripted(&s, HEAD, "src/lib.rs"), &s, &b, &infos(&s, HEAD))
        .await
        .unwrap();
    let notes = b
        .read_notes(
            &[r1.clone(), r2.clone(), s.controller.clone()],
            seq,
            10,
            Duration::ZERO,
        )
        .await
        .unwrap();
    assert_eq!(
        notes
            .iter()
            .filter(|n| n.note.kind == Kind::Review && n.note.recipient == r1)
            .count(),
        1
    );
    let seq = b.send(&ready(&s, &author, NEXT)).await.unwrap().seq;
    let broken = FakeGh::default().fail("git/ref/heads/main", "HTTP 500: secret-token");
    crate::routing::round(&broken, &s, &b, &infos(&s, NEXT))
        .await
        .unwrap();
    let notes = b
        .read_notes(&[r1, r2, s.controller.clone()], seq, 10, Duration::ZERO)
        .await
        .unwrap();
    let forwarded: Vec<_> = notes
        .iter()
        .filter(|n| n.note.kind == Kind::Ready)
        .collect();
    assert_eq!(forwarded.len(), 1);
    assert_eq!(forwarded[0].note.recipient, s.controller);
    assert!(notes.iter().all(|n| !n.note.body.contains("secret-token")));
}
