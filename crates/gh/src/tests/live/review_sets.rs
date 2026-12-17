//! hgl-ai#1769: round 1 Readys of a repository wait in a review set for a window, then go
//! to one reviewer, one `review` note each. Live NATS JetStream, scripted round times.
//!
//! alpha's pool has r1 and r2, a 10 minute window and sets of at most 3. w1 (kimi) owns
//! alpha#980, #981 and #982, open as PRs 7, 8 and 9; w2 (claude) owns #983 as PR 10.

use chrono::{DateTime, Utc};
use hgl_ai_bus::StreamNote;
use hgl_ai_config::ReviewPool;
use hgl_ai_proto::{
    Family, HostRecord, ReviewReceipt, Role, Runtime, SeatRecord, TaskKey, TreeRecord, Verdict,
    utc_now_stamp,
};

use super::*;

const MAIN: &str = "0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a";

fn head(c: char) -> String {
    c.to_string().repeat(40)
}

fn seat(name: &str) -> Seat {
    Seat::new(name).unwrap()
}

/// Minutes after the first round.
fn at(minute: i64) -> DateTime<Utc> {
    DateTime::from_timestamp(1_800_000_000 + minute * 60, 0).unwrap()
}

/// PR number, issue, author seat and branch.
const PULLS: [(u64, u64, &str, &str); 4] = [
    (7, 980, "w1", "codex/q980-a"),
    (8, 981, "w1", "codex/q981-b"),
    (9, 982, "w1", "codex/q982-c"),
    (10, 983, "w2", "codex/q983-d"),
];

struct Sets {
    _h: Hub,
    b: Bus,
    s: crate::Settings,
    /// Each open PR's head.
    heads: std::collections::BTreeMap<u64, String>,
}

impl Sets {
    /// The fixture with reviewers r1 and r2 of these families.
    async fn new(r1: Family, r2: Family) -> Option<Self> {
        let h = hub()?;
        let b = bus(&h).await;
        let mut s = settings();
        s.repos = vec!["alpha".into()];
        s.review_pools.insert(
            "alpha".into(),
            ReviewPool {
                seats: vec![seat("r1"), seat("r2")],
                review_window_minutes: 10,
                review_set_max: 3,
                ..Default::default()
            },
        );
        let record = |name: &str, family: Family| SeatRecord {
            profile: None,
            seat: seat(name),
            role: Role::Reviewer,
            runtime: Runtime::Agy,
            family,
            model: family.to_string(),
            effort: None,
            turn: None,
            held: None,
            activity: None,
        };
        b.host_put(&HostRecord {
            policy: Default::default(),
            power: Default::default(),
            host: "test".into(),
            seats: vec![record("r1", r1), record("r2", r2)],
            memcap_gb: 64,
            work_root_free_gb: 200,
            min_free_gb: None,
            free_measured: false,
            updated_at: utc_now_stamp(),
            bridge: None,
            accounts_capable: false,
            seat_builds: None,
        })
        .await
        .unwrap();
        for (_, issue, author, branch) in PULLS {
            b.tree_put(&TreeRecord {
                host: "test".into(),
                seat: seat(author),
                task: TaskKey {
                    repo: "alpha".into(),
                    issue,
                },
                review: false,
                path: format!("tree-{issue}"),
                branch: Some(branch.into()),
                created_at: utc_now_stamp(),
                size_bytes: 0,
                families: vec![if author == "w1" {
                    Family::Kimi
                } else {
                    Family::Claude
                }],
                class: None,
                class_seq: None,
                class_stream: None,
                created_stream: None,
                seq: Some(1),
                notes_stream: None,
                handoff_seq: Some(1),
                assign_seq: None,
                assign_done_stream: None,
                assign_done_seq: None,
                sequence_start: None,
            })
            .await
            .unwrap();
        }
        let heads = PULLS
            .iter()
            .map(|(pr, ..)| (*pr, HEAD.to_owned()))
            .collect();
        Some(Self { _h: h, b, s, heads })
    }

    fn infos(&self) -> Vec<crate::table::PrInfo> {
        let nodes: Vec<_> = PULLS
            .iter()
            .map(|(pr, _, _, branch)| {
                serde_json::json!({"number": pr, "headRefOid": self.heads[pr],
                    "headRefName": branch, "baseRefName": "main"})
            })
            .collect();
        let response = serde_json::json!({"data": {
            "rateLimit": {"cost": 1, "remaining": 1000, "resetAt": "2100-01-01T00:00:00Z"},
            "r0": {"pullRequests": {"nodes": nodes}}
        }});
        let s = &self.s;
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

    /// The author's Ready for the PR at its current head.
    async fn ready(&self, pr: u64) -> u64 {
        let (_, issue, author, _) = PULLS.iter().find(|p| p.0 == pr).unwrap();
        let mut n = Note::new(
            seat(author),
            self.s.coord_seat.clone(),
            Kind::Ready,
            "[codex] Ready",
        );
        n.repo = Some("alpha".into());
        n.issue = *issue;
        n.head = Some(self.heads[&pr].clone());
        self.b.send(&n).await.unwrap().seq
    }

    async fn try_round(&self, gh: &FakeGh, minute: i64) -> crate::Result<()> {
        crate::routing::round_at(gh, &self.s, &self.b, &self.infos(), at(minute)).await
    }

    async fn round(&self, gh: &FakeGh, minute: i64) {
        self.try_round(gh, minute).await.unwrap();
    }

    async fn sent(&self) -> Vec<StreamNote> {
        self.b
            .read_notes(
                &[seat("r1"), seat("r2"), self.s.controller.clone()],
                1,
                200,
                Duration::ZERO,
            )
            .await
            .unwrap()
    }

    async fn reviews(&self) -> Vec<Note> {
        self.sent()
            .await
            .into_iter()
            .map(|n| n.note)
            .filter(|n| n.kind == Kind::Review)
            .collect()
    }

    async fn checkpoint(&self) -> serde_json::Value {
        serde_json::from_str(
            &self
                .b
                .state_get("coord.routing")
                .await
                .unwrap()
                .unwrap()
                .value,
        )
        .unwrap()
    }
}

/// Each review names a distinct PR at its current head, and none goes to its author's family.
fn assert_once_each(f: &Sets, reviews: &[Note], families: &[(&str, Family)]) {
    let mut prs: Vec<u64> = reviews.iter().map(|n| n.issue).collect();
    prs.sort_unstable();
    let len = prs.len();
    prs.dedup();
    assert_eq!(prs.len(), len, "a PR asked for review twice: {reviews:?}");
    for n in reviews {
        n.validate().unwrap();
        assert_eq!(n.head.as_deref(), Some(f.heads[&n.issue].as_str()));
        let author = if n.issue == 10 {
            Family::Claude
        } else {
            Family::Kimi
        };
        let reviewer = families
            .iter()
            .find(|(s, _)| *s == n.recipient.as_str())
            .unwrap()
            .1;
        assert_ne!(reviewer, author, "{n:?}");
    }
}

#[tokio::test]
async fn a_set_of_one_waits_for_its_window_then_goes_as_an_ordinary_review() {
    let Some(f) = Sets::new(Family::Claude, Family::Gemini).await else {
        return;
    };
    let gh = FakeGh::default();
    f.ready(7).await;
    f.round(&gh, 0).await;
    assert!(f.reviews().await.is_empty());
    let c = f.checkpoint().await;
    assert_eq!(c["sets"]["alpha"]["members"][0]["pr"], 7);
    assert_eq!(c["sets"]["alpha"]["opened"], at(0).timestamp());
    f.round(&gh, 9).await;
    assert!(f.reviews().await.is_empty(), "inside its window");
    f.round(&gh, 10).await;
    let reviews = f.reviews().await;
    assert_eq!(reviews.len(), 1);
    assert_eq!(reviews[0].issue, 7);
    let stamp = reviews[0].review.as_ref().unwrap();
    assert_eq!(stamp.round, 1);
    assert!(stamp.set.is_none(), "a set of one is an ordinary request");
    let c = f.checkpoint().await;
    assert!(c.get("sets").is_none() && c.get("sending").is_none(), "{c}");
    // The round that sent it read no note: its digest still goes out, under its own id.
    let digests: Vec<String> = f
        .sent()
        .await
        .into_iter()
        .map(|n| n.note.body)
        .filter(|b| b.starts_with("[coord] Review routing"))
        .collect();
    assert!(
        digests
            .iter()
            .any(|d| d.contains("alpha#7") && d.contains("→ review by")),
        "{digests:?}"
    );
    f.round(&gh, 20).await;
    assert_eq!(f.reviews().await.len(), 1);
    // The digest says the Ready waited and where it went.
    let digests: Vec<String> = f
        .sent()
        .await
        .into_iter()
        .map(|n| n.note.body)
        .filter(|b| b.starts_with("[coord] Review routing"))
        .collect();
    assert!(
        digests
            .iter()
            .any(|d| d.contains("waiting for a review set (1 of 3"))
    );
}

#[tokio::test]
async fn a_set_that_fills_goes_at_once_to_one_reviewer_one_note_and_one_receipt_each() {
    let Some(f) = Sets::new(Family::Claude, Family::Gemini).await else {
        return;
    };
    let gh = FakeGh::default();
    f.ready(7).await;
    f.ready(8).await;
    f.round(&gh, 0).await;
    assert!(f.reviews().await.is_empty());
    f.ready(9).await;
    f.round(&gh, 1).await;
    let reviews = f.reviews().await;
    assert_eq!(reviews.len(), 3, "full at 3: sent before the window ends");
    assert_once_each(
        &f,
        &reviews,
        &[("r1", Family::Claude), ("r2", Family::Gemini)],
    );
    let to = &reviews[0].recipient;
    assert!(reviews.iter().all(|n| &n.recipient == to), "one reviewer");
    let set = reviews[0].review.as_ref().unwrap().set.clone().unwrap();
    assert_eq!(
        set.members.iter().map(|m| m.pr).collect::<Vec<_>>(),
        [7, 8, 9]
    );
    for n in &reviews {
        assert_eq!(n.review.as_ref().unwrap().set.as_ref(), Some(&set));
        assert!(n.body.contains("One of a review set of 3"), "{}", n.body);
    }
    // One receipt for each member, in today's form, from the set's reviewer: every one is
    // routed, the second member's as much as the first's.
    let family = if to.as_str() == "r1" {
        Family::Claude
    } else {
        Family::Gemini
    };
    for pr in [7, 8, 9] {
        let body = serde_json::to_string(&ReviewReceipt {
            kind: hgl_ai_proto::ReceiptKind::Review,
            repo: "alpha".into(),
            pr,
            head: HEAD.into(),
            main: MAIN.into(),
            review_base: None,
            reviewer: to.clone(),
            family,
            model: family.to_string(),
            verdict: Verdict::Clean,
            evidence: "Read the diff.".into(),
            limitations: "Linux".into(),
            findings: Vec::new(),
            disputes: Default::default(),
        })
        .unwrap();
        let mut receipt = Note::new(to.clone(), f.s.coord_seat.clone(), Kind::Receipt, body);
        receipt.repo = Some("alpha".into());
        receipt.issue = pr;
        receipt.head = Some(HEAD.into());
        f.b.send(&receipt).await.unwrap();
    }
    f.round(&gh, 2).await;
    let digests: String = f
        .sent()
        .await
        .into_iter()
        .map(|n| n.note.body)
        .filter(|b| b.starts_with("[coord] Review routing"))
        .collect();
    for pr in [7, 8, 9] {
        assert!(
            digests.contains(&format!("alpha#{pr} at {HEAD} → landing candidate")),
            "{digests}"
        );
    }
}

#[tokio::test]
async fn mixed_author_families_split_by_family_and_no_member_reaches_its_authors_family() {
    // r1 is claude and r2 kimi: PR 7 (kimi) may go only to r1, PR 10 (claude) only to r2.
    let Some(f) = Sets::new(Family::Claude, Family::Kimi).await else {
        return;
    };
    let gh = FakeGh::default();
    f.ready(7).await;
    f.ready(8).await;
    f.ready(10).await;
    f.round(&gh, 0).await;
    let reviews = f.reviews().await;
    assert_eq!(reviews.len(), 3, "full");
    assert_once_each(
        &f,
        &reviews,
        &[("r1", Family::Claude), ("r2", Family::Kimi)],
    );
    let by_pr = |pr| reviews.iter().find(|n| n.issue == pr).unwrap();
    assert_eq!(by_pr(7).recipient.as_str(), "r1");
    assert_eq!(by_pr(8).recipient.as_str(), "r1");
    assert_eq!(by_pr(10).recipient.as_str(), "r2");
    let kimi_part = by_pr(7).review.as_ref().unwrap().set.clone().unwrap();
    assert_eq!(
        kimi_part.members.iter().map(|m| m.pr).collect::<Vec<_>>(),
        [7, 8]
    );
    assert!(by_pr(10).review.as_ref().unwrap().set.is_none());
}

#[tokio::test]
async fn a_head_that_moves_while_waiting_leaves_and_its_new_ready_joins_as_a_new_member() {
    let Some(mut f) = Sets::new(Family::Claude, Family::Gemini).await else {
        return;
    };
    let gh = FakeGh::default();
    f.ready(7).await;
    f.ready(8).await;
    f.round(&gh, 0).await;
    f.heads.insert(7, head('b'));
    f.ready(7).await;
    f.round(&gh, 3).await;
    let c = f.checkpoint().await;
    let members = c["sets"]["alpha"]["members"].as_array().unwrap();
    assert_eq!(members.len(), 2);
    assert_eq!(members[1]["pr"], 7);
    assert_eq!(members[1]["head"], head('b'));
    assert_eq!(c["sets"]["alpha"]["opened"], at(0).timestamp());
    f.round(&gh, 10).await;
    let reviews = f.reviews().await;
    assert_eq!(reviews.len(), 2, "{reviews:?}");
    assert_once_each(
        &f,
        &reviews,
        &[("r1", Family::Claude), ("r2", Family::Gemini)],
    );
    assert!(
        reviews
            .iter()
            .all(|n| n.head.as_deref() != Some(HEAD) || n.issue != 7),
        "never at the head it left"
    );
}

#[tokio::test]
async fn a_restart_between_the_window_end_and_the_send_asks_each_member_once() {
    let Some(f) = Sets::new(Family::Claude, Family::Gemini).await else {
        return;
    };
    let gh = FakeGh::default();
    f.ready(7).await;
    f.ready(8).await;
    f.round(&gh, 0).await;
    f.b.state_put("test.fault.set-send", "1").await.unwrap();
    assert!(f.try_round(&gh, 10).await.is_err());
    assert_eq!(f.reviews().await.len(), 1, "stopped after the first member");
    assert!(f.checkpoint().await.get("sending").is_some());
    f.b.state_del("test.fault.set-send").await.unwrap();
    f.round(&gh, 10).await;
    f.round(&gh, 11).await;
    let reviews = f.reviews().await;
    assert_eq!(reviews.len(), 2, "{reviews:?}");
    assert_once_each(
        &f,
        &reviews,
        &[("r1", Family::Claude), ("r2", Family::Gemini)],
    );
    assert_eq!(reviews[0].recipient, reviews[1].recipient);
    assert_eq!(
        reviews[0].review.as_ref().unwrap().set,
        reviews[1].review.as_ref().unwrap().set
    );
    assert!(f.checkpoint().await.get("sending").is_none());
}

#[tokio::test]
async fn two_coordinators_ask_each_member_once() {
    let Some(f) = Sets::new(Family::Claude, Family::Gemini).await else {
        return;
    };
    let gh = FakeGh::default();
    f.ready(7).await;
    f.ready(8).await;
    f.round(&gh, 0).await;
    let other = bus(&f._h).await;
    let infos = f.infos();
    let (a, b) = tokio::join!(
        f.try_round(&gh, 10),
        crate::routing::round_at(&gh, &f.s, &other, &infos, at(10)),
    );
    a.unwrap();
    b.unwrap();
    crate::routing::round_at(&gh, &f.s, &other, &infos, at(11))
        .await
        .unwrap();
    f.round(&gh, 12).await;
    let reviews = f.reviews().await;
    assert_eq!(reviews.len(), 2, "{reviews:?}");
    assert_once_each(
        &f,
        &reviews,
        &[("r1", Family::Claude), ("r2", Family::Gemini)],
    );
}

#[tokio::test]
async fn a_window_of_zero_sends_each_ready_at_once() {
    let Some(mut f) = Sets::new(Family::Claude, Family::Gemini).await else {
        return;
    };
    f.s.review_pools
        .get_mut("alpha")
        .unwrap()
        .review_window_minutes = 0;
    let gh = FakeGh::default();
    f.ready(7).await;
    f.round(&gh, 0).await;
    let reviews = f.reviews().await;
    assert_eq!(reviews.len(), 1);
    assert!(reviews[0].review.as_ref().unwrap().set.is_none());
    assert!(f.checkpoint().await.get("sets").is_none());
}

#[tokio::test]
async fn a_small_ready_goes_at_once_and_a_member_that_shrinks_to_small_leaves_the_set() {
    let Some(mut f) = Sets::new(Family::Claude, Family::Gemini).await else {
        return;
    };
    let small = head('5');
    let files = |n| {
        serde_json::json!({"files": [{"filename": "src/a.rs", "status": "modified", "additions": n, "deletions": 1}]})
            .to_string()
    };
    f.heads.insert(8, small.clone());
    let gh = FakeGh::default()
        .on(
            "git/ref/heads/main",
            &format!("{{\"object\":{{\"sha\":\"{MAIN}\"}}}}"),
        )
        .on(&format!("compare/{MAIN}...{HEAD}?per_page=1"), &files(200))
        .on(&format!("compare/{MAIN}...{small}?per_page=1"), &files(3));
    f.ready(7).await;
    f.round(&gh, 0).await;
    assert!(f.reviews().await.is_empty(), "200 lines: it waits");
    // A small Ready while a set waits: sent at once; the set is not sent early.
    f.ready(8).await;
    f.round(&gh, 1).await;
    let reviews = f.reviews().await;
    assert_eq!(reviews.len(), 1);
    assert_eq!(reviews[0].issue, 8);
    assert!(reviews[0].review.as_ref().unwrap().set.is_none());
    let c = f.checkpoint().await;
    assert_eq!(c["sets"]["alpha"]["members"].as_array().unwrap().len(), 1);
    // A member that shrinks to small leaves the set and is sent at once.
    f.heads.insert(7, small.clone());
    f.ready(7).await;
    f.round(&gh, 2).await;
    let reviews = f.reviews().await;
    assert_eq!(reviews.len(), 2);
    assert_eq!(reviews[1].issue, 7);
    assert_eq!(reviews[1].head.as_deref(), Some(small.as_str()));
    assert!(
        f.checkpoint().await.get("sets").is_none(),
        "emptied: closed"
    );
    f.round(&gh, 10).await;
    assert_eq!(f.reviews().await.len(), 2, "asked once each");
    assert_once_each(
        &f,
        &f.reviews().await,
        &[("r1", Family::Claude), ("r2", Family::Gemini)],
    );
}
