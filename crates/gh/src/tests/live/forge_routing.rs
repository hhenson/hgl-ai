//! Typed Ready and receipts on forge pull requests (hgl-ai#838): the coordinator's
//! routing reads and writes a Forgejo-served repository through its provider, with every
//! GitHub call failing. A Ready is routed to a reviewer by rule; a receipt with findings
//! goes back to the author; a Ready at the new head is routed again; a clean receipt is
//! recorded. The same with a pre-check rule list installed; a Ready or receipt at a head
//! that is no longer the pull request's is not acted on (PC-1); and in a fleet with one
//! Forgejo and one GitHub repository each is served by its own provider.
//! Scope: live NATS JetStream, a loopback Forgejo (a stateful fake transport).

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use hgl_ai_config::{Config, ReviewPool};
use hgl_ai_proto::{
    Family, HostRecord, ReceiptKind, ReviewReceipt, Role, Runtime, SeatRecord, TaskKey, TreeRecord,
    Verdict, utc_now_stamp,
};
use serde_json::{Value, json};

use super::*;
use crate::Settings;
use crate::forge::FleetReads as _;
use crate::forge::http::{Boxed, Method, Reply, Request, Transport};
use crate::testutil::FORGEJO_API;

const MAIN: &str = "0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a";
const H1: &str = "1111111111111111111111111111111111111111";
const H2: &str = "2222222222222222222222222222222222222222";
const BRANCH: &str = "codex/q980-fix";
const FLEET: &str = "fleet-bot";

// ---------------------------------------------------------------------------------------
// A stateful Forgejo serving one repository's pull request 7
// ---------------------------------------------------------------------------------------

#[derive(Default)]
struct State {
    full: String,
    head: String,
    comments: Vec<Value>,
    next: u64,
    clock: u64,
    /// Every request, relative to the API, with its method.
    calls: Vec<String>,
    /// Requests the fake does not serve.
    unscripted: Vec<String>,
}

struct Forgejo {
    state: Mutex<State>,
}

impl Forgejo {
    fn new(full: &str) -> Arc<Self> {
        Arc::new(Self {
            state: Mutex::new(State {
                full: full.into(),
                head: H1.into(),
                next: 100,
                ..State::default()
            }),
        })
    }

    fn set_head(&self, head: &str) {
        self.state.lock().unwrap().head = head.into();
    }

    /// A comment by `login` on pull request 7, as a seat's Ready comment.
    fn comment(&self, login: &str, body: &str) {
        let mut s = self.state.lock().unwrap();
        Self::add(&mut s, login, body);
    }

    fn add(s: &mut State, login: &str, body: &str) -> Value {
        s.next += 1;
        s.clock += 1;
        let at = format!("2026-12-06T10:{:02}:{:02}Z", s.clock / 60, s.clock % 60);
        let c = json!({"id": s.next, "body": body, "user": {"login": login},
            "created_at": at, "updated_at": at,
            "html_url": format!("{}/{}/pulls/7#issuecomment-{}", web(), s.full, s.next)});
        s.comments.push(c.clone());
        c
    }

    fn posted(&self) -> Vec<String> {
        self.state
            .lock()
            .unwrap()
            .comments
            .iter()
            .filter(|c| c["user"]["login"] == FLEET)
            .filter_map(|c| c["body"].as_str().map(str::to_owned))
            .collect()
    }

    fn calls(&self) -> Vec<String> {
        self.state.lock().unwrap().calls.clone()
    }

    fn unscripted(&self) -> Vec<String> {
        self.state.lock().unwrap().unscripted.clone()
    }

    fn pull(s: &State) -> Value {
        json!({
            "id": 7007, "number": 7, "state": "open", "merged": false, "mergeable": true,
            "draft": false, "merge_commit_sha": null, "title": "Fix the retry",
            "body": "Fixes #980.",
            "html_url": format!("{}/{}/pulls/7", web(), s.full),
            "head": {"ref": BRANCH, "sha": s.head, "repo": {"full_name": s.full}},
            "base": {"ref": "main", "sha": MAIN, "repo": {"full_name": s.full}},
            "labels": [], "user": {"login": FLEET},
            "changed_files": 1, "additions": 1, "deletions": 0,
            "merged_at": null, "merge_base": MAIN,
            "created_at": "2026-12-06T09:00:00Z", "updated_at": "2026-12-06T09:00:00Z",
        })
    }

    fn page(items: Vec<Value>) -> Reply {
        let n = items.len();
        Reply::new(200, Value::Array(items).to_string()).with_header("x-total-count", n.to_string())
    }

    fn json(status: u16, v: Value) -> Reply {
        Reply::new(status, v.to_string())
    }

    fn serve(&self, method: Method, url: &str, body: Option<&Value>) -> Reply {
        let rel = url
            .strip_prefix(&format!("{FORGEJO_API}/"))
            .unwrap_or(url)
            .to_owned();
        let (path, _) = rel.split_once('?').unwrap_or((&rel, ""));
        let mut s = self.state.lock().unwrap();
        s.calls.push(format!("{method:?} {rel}"));
        if path.ends_with("/missing") {
            return Self::json(404, json!({"message": "not found"}));
        }
        let r = format!("repos/{}", s.full);
        let rest = if path == r {
            ""
        } else {
            match path.strip_prefix(&format!("{r}/")) {
                Some(rest) => rest,
                None => {
                    s.unscripted.push(format!("{method:?} {rel}"));
                    return Self::json(404, json!({"message": "not found"}));
                }
            }
        };
        let parts: Vec<&str> = rest.split('/').collect();
        match (method, parts.as_slice()) {
            (Method::Get, [""]) => Self::json(200, json!({"full_name": s.full, "archived": false})),
            (Method::Get, ["branches", "main"]) => {
                Self::json(200, json!({"name": "main", "commit": {"id": MAIN}}))
            }
            (Method::Get, ["pulls"]) => Self::page(vec![Self::pull(&s)]),
            (Method::Get, ["pulls", "7"]) => Self::json(200, Self::pull(&s)),
            (Method::Get, ["pulls", "7", "reviews"]) => Self::page(Vec::new()),
            (Method::Get, ["pulls", "7.diff"]) => Reply::new(
                200,
                "diff --git a/src/a.rs b/src/a.rs\n--- a/src/a.rs\n+++ b/src/a.rs\n@@ -1 +1,2 @@\n fn a() {}\n+fn b() {}\n",
            ),
            // `main` is in every head: no commit of it is missing from the head.
            (Method::Get, ["commits"]) if rel.contains(&format!("sha={MAIN}&not=")) => {
                Self::page(Vec::new())
            }
            (Method::Get, ["issues", "7", "comments"]) => Self::page(s.comments.clone()),
            (Method::Post, ["issues", "7", "comments"]) => {
                let text = body.and_then(|b| b["body"].as_str()).unwrap_or_default();
                let c = Self::add(&mut s, FLEET, text);
                Self::json(201, c)
            }
            (Method::Get, ["git", "commits", sha]) if *sha == s.head => Self::json(
                200,
                json!({"sha": sha, "commit": {"message": "Fix the retry"},
                    "author": {"login": FLEET}, "parents": [{"sha": MAIN}]}),
            ),
            (Method::Get, ["commits", sha, "status"]) if *sha == s.head => {
                Self::json(200, json!({"statuses": [], "total_count": 0}))
            }
            _ => {
                s.unscripted.push(format!("{method:?} {rel}"));
                Self::json(599, json!({"unscripted": rel}))
            }
        }
    }
}

impl Transport for Forgejo {
    fn send<'a>(&'a self, request: Request<'a>) -> Boxed<'a, crate::Result<Reply>> {
        Box::pin(async move { Ok(self.serve(request.method, request.url, request.body)) })
    }
}

fn web() -> &'static str {
    FORGEJO_API.trim_end_matches("/api/v1")
}

// ---------------------------------------------------------------------------------------
// The fleet
// ---------------------------------------------------------------------------------------

fn seat(name: &str) -> Seat {
    Seat::new(name).unwrap()
}

/// A coordinator's configuration routing `repos` to reviewers r1 (Claude) and r2 (Gemini),
/// with `alpha` on Forgejo; what `note send` redirects with and the coordinator reads.
fn fleet(repos: &[&str], dir: &std::path::Path) -> (Config, Settings) {
    let mut cfg = Config::new("test");
    cfg.paths.data_dir = "/nonexistent/hgl-ai-test".into();
    cfg.github.repos = repos.iter().map(|r| r.to_string()).collect();
    cfg.github.note_authors = vec![FLEET.into()];
    for r in repos {
        cfg.github.review_pools.insert(
            r.to_string(),
            ReviewPool {
                seats: vec![seat("r1"), seat("r2")],
                // These cases test the review sent at Ready: no review set window.
                review_window_minutes: 0,
                ..Default::default()
            },
        );
    }
    let mut s = Settings::from_config(&cfg).unwrap();
    s.api_retry = Duration::from_millis(5);
    crate::testutil::on_forgejo(&mut s, "alpha", dir);
    (cfg, s)
}

async fn hosts_and_trees(b: &Bus, repos: &[&str]) {
    let record = |name: &str, role, family: Family| SeatRecord {
        profile: None,
        seat: seat(name),
        role,
        runtime: Runtime::Claude,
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
        seats: vec![
            record("r1", Role::Reviewer, Family::Claude),
            record("r2", Role::Reviewer, Family::Gemini),
            record("w1", Role::Implementor, Family::Kimi),
        ],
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
    for repo in repos {
        b.tree_put(&TreeRecord {
            host: "test".into(),
            seat: seat("w1"),
            task: TaskKey {
                repo: (*repo).into(),
                issue: 980,
            },
            review: false,
            path: format!("tree-{repo}"),
            branch: Some(BRANCH.into()),
            created_at: utc_now_stamp(),
            size_bytes: 0,
            families: vec![Family::Kimi],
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
}

/// A note as `hgl-ai note send` sends it: redirected by the configuration first.
async fn send(b: &Bus, cfg: &Config, mut n: Note) -> u64 {
    crate::routing::redirect(&cfg.github, &mut n, &[]).unwrap();
    b.send(&n).await.unwrap().seq
}

fn ready(repo: &str, head: &str) -> Note {
    let mut n = Note::new(
        seat("w1"),
        seat("controller"),
        Kind::Ready,
        "Ready to review",
    );
    n.repo = Some(repo.into());
    n.issue = 7;
    n.head = Some(head.into());
    n
}

/// A receipt from `reviewer` (r1 is Claude, r2 Gemini).
fn receipt(reviewer: &Seat, repo: &str, head: &str, verdict: Verdict) -> Note {
    let family = if reviewer.as_str() == "r1" {
        Family::Claude
    } else {
        Family::Gemini
    };
    let r = ReviewReceipt {
        kind: ReceiptKind::Review,
        repo: repo.into(),
        pr: 7,
        head: head.into(),
        main: MAIN.into(),
        review_base: None,
        reviewer: reviewer.clone(),
        family,
        model: format!("{family}-test"),
        verdict,
        evidence: "The retry loses a checkpoint.".into(),
        limitations: "Linux unit tests".into(),
        findings: Vec::new(),
        disputes: Default::default(),
    };
    let mut n = Note::new(
        reviewer.clone(),
        seat("controller"),
        Kind::Receipt,
        serde_json::to_string(&r).unwrap(),
    );
    n.repo = Some(repo.into());
    n.issue = 7;
    n.head = Some(head.into());
    n
}

/// The coordinator's read of the fleet's open pull requests and one routing round, both
/// with the Forgejo transport serving `alpha`.
async fn round(gh: &FakeGh, s: &Settings, b: &Bus, forgejo: &Arc<Forgejo>) {
    let transport: Arc<dyn Transport> = forgejo.clone();
    crate::forge::test_transport::CURRENT
        .scope(transport, async {
            let read = crate::forge::for_fleet(gh, s)
                .unwrap()
                .open_pull_requests()
                .await
                .unwrap();
            let infos = crate::table::rows(
                &read,
                &s.review_bot,
                &s.note_authors,
                &s.owner,
                &utc_now_stamp(),
            );
            crate::routing::round(gh, s, b, &infos).await.unwrap();
        })
        .await;
    assert!(
        forgejo.unscripted().is_empty(),
        "{:?}",
        forgejo.unscripted()
    );
}

/// The event reader is independent of inbox delivery and uses the scheduled
/// round's checkpoint.
async fn event(gh: &impl crate::exec::Gh, s: &Settings, b: &Bus, forgejo: &Arc<Forgejo>, seq: u64) {
    let transport: Arc<dyn Transport> = forgejo.clone();
    crate::forge::test_transport::CURRENT
        .scope(transport, async {
            crate::routing::ready::next(s, b, &mut Some(seq - 1), false)
                .await
                .unwrap();
            Box::pin(crate::routing::Coordinator::new(gh, s, b, &()).route_ready())
                .await
                .unwrap();
        })
        .await;
    assert!(
        forgejo.unscripted().is_empty(),
        "{:?}",
        forgejo.unscripted()
    );
}

async fn notes_since(b: &Bus, seq: u64, seats: &[&str]) -> Vec<Note> {
    let seats: Vec<Seat> = seats.iter().map(|s| seat(s)).collect();
    b.read_notes(&seats, seq, 20, Duration::ZERO)
        .await
        .unwrap()
        .into_iter()
        .map(|n| n.note)
        .collect()
}

fn of_kind(notes: &[Note], kind: Kind) -> Vec<&Note> {
    notes.iter().filter(|n| n.kind == kind).collect()
}

/// Every GitHub call fails.
fn no_github() -> FakeGh {
    FakeGh::default().fail("", "gh: connection refused")
}

const ALL: &[&str] = &["r1", "r2", "w1", "controller"];

/// The whole review path on a Forgejo pull request, GitHub failing throughout; `rules`
/// installs a pre-check rule list first.
async fn review_path(rules: Option<&str>) {
    let Some(h) = hub() else { return };
    let b = bus(&h).await;
    let dir = tempfile::tempdir().unwrap();
    let (cfg, s) = fleet(&["alpha"], dir.path());
    if let Some(rules) = rules {
        b.precheck_rules_set(rules, 0).await.unwrap();
    }
    hosts_and_trees(&b, &["alpha"]).await;
    let forgejo = Forgejo::new(&s.full("alpha"));
    let gh = no_github();

    if rules.is_some() {
        // A Ready whose comment names no model or validation scope: the pre-check's
        // findings go back to the author, posted on the forge.
        forgejo.comment(FLEET, &format!("[gpt] Ready: alpha#7 at {H1}\nAll done."));
        let mut early = ready("alpha", H1);
        early.body = "Ready, first try".into();
        let seq = send(&b, &cfg, early).await;
        round(&gh, &s, &b, &forgejo).await;
        let notes = notes_since(&b, seq, ALL).await;
        assert!(of_kind(&notes, Kind::Review).is_empty(), "{notes:#?}");
        let back = of_kind(&notes, Kind::Sendback);
        assert_eq!(back.len(), 1, "{notes:#?}");
        assert_eq!(back[0].recipient.as_str(), "w1");
        assert!(back[0].body.contains("PC-5"), "{}", back[0].body);
        let posted = forgejo.posted();
        assert!(posted.iter().any(|c| c.contains("PC-5")), "{posted:#?}");
    }

    // A typed Ready at H1, with its one comment on the pull request: routed by rule.
    // With a rule list, it answers the pre-check's finding.
    forgejo.comment(
        FLEET,
        &format!("[gpt] Ready: alpha#7 at {H1}\nmodel: gpt-test; unit tests\nPC-5: fixed in {H1}"),
    );
    // The event must process the eligible prefix, including non-Ready traffic.
    let mut unrelated = Note::new(
        seat("w1"),
        s.coord_seat.clone(),
        Kind::Note,
        "unrelated input",
    );
    unrelated.repo = Some("beta".into());
    unrelated.issue = 12;
    let other = b.send(&unrelated).await.unwrap().seq;
    let first = send(&b, &cfg, ready("alpha", H1)).await;
    // A scheduled read that began before Ready must leave the new note alone.
    Box::pin(
        crate::routing::Coordinator::new(&gh, &s, &b, &()).route_through(
            &[],
            chrono::Utc::now(),
            other - 1,
        ),
    )
    .await
    .unwrap();
    assert!(notes_since(&b, first, ALL).await.is_empty());
    let mut fleet = s.clone();
    fleet.repos.push("missing".into());
    crate::testutil::on_forgejo(&mut fleet, "missing", dir.path());
    event(&gh, &fleet, &b, &forgejo, first).await;
    assert!(
        forgejo
            .calls()
            .iter()
            .any(|path| path.ends_with("/missing"))
    );
    let requests = notes_since(&b, first, ALL).await;
    assert_eq!(of_kind(&requests, Kind::Review).len(), 1);
    assert_eq!(
        requests.iter().filter(|n| n.body == unrelated.body).count(),
        1
    );
    round(&gh, &s, &b, &forgejo).await;
    let notes = notes_since(&b, first, ALL).await;
    assert_eq!(notes.iter().filter(|n| n.body == unrelated.body).count(), 1);
    let reviews = of_kind(&notes, Kind::Review);
    assert_eq!(reviews.len(), 1, "{notes:#?}");
    let reviewer = reviews[0].recipient.clone();
    assert!(["r1", "r2"].contains(&reviewer.as_str()), "{reviewer}");
    assert_eq!(reviews[0].issue, 7);
    assert_eq!(reviews[0].head.as_deref(), Some(H1));
    assert!(
        reviews[0]
            .body
            .contains(&format!("{}/{}/pulls/7", web(), s.full("alpha"))),
        "{}",
        reviews[0].body
    );

    // A receipt with findings at H1: back to the author, with one comment on the forge.
    let seq = send(&b, &cfg, receipt(&reviewer, "alpha", H1, Verdict::Findings)).await;
    round(&gh, &s, &b, &forgejo).await;
    let notes = notes_since(&b, seq, ALL).await;
    let back = of_kind(&notes, Kind::Sendback);
    assert_eq!(back.len(), 1, "{notes:#?}");
    assert_eq!(back[0].recipient.as_str(), "w1");
    assert_eq!(back[0].head.as_deref(), Some(H1));
    assert_eq!(back[0].branch.as_deref(), Some(BRANCH));
    let posted = forgejo.posted();
    assert!(
        posted
            .iter()
            .any(|c| c.contains("Sent back") && c.contains("The retry loses a checkpoint.")),
        "{posted:#?}"
    );

    // A receipt at a head the pull request has left, and a Ready there: not acted on.
    forgejo.set_head(H2);
    let mut late = receipt(&reviewer, "alpha", H1, Verdict::Findings);
    late.body = late.body.replace("loses a checkpoint", "drops a lease");
    let stale = send(&b, &cfg, late).await;
    let mut again = ready("alpha", H1);
    again.body = "Ready again".into();
    let stale_ready = send(&b, &cfg, again).await;
    let posted = forgejo.posted().len();
    round(&gh, &s, &b, &forgejo).await;
    let notes = notes_since(&b, stale, ALL).await;
    assert!(stale_ready > stale, "neither is a replay");
    assert!(of_kind(&notes, Kind::Review).is_empty(), "{notes:#?}");
    assert!(of_kind(&notes, Kind::Sendback).is_empty(), "{notes:#?}");
    let digest: Vec<&str> = notes.iter().map(|n| n.body.as_str()).collect();
    for kind in ["receipt", "ready"] {
        assert!(
            digest.iter().any(
                |b| b.contains(&format!("alpha#7 at {H1} → dropped {kind} from"))
                    && b.contains("superseded by 22222222")
            ),
            "{digest:#?}"
        );
    }
    assert_eq!(forgejo.posted().len(), posted, "nothing posted for them");

    // A Ready at the new head: routed again, to the earlier reviewer.
    forgejo.comment(
        FLEET,
        &format!("[gpt] Ready: alpha#7 at {H2}\nmodel: gpt-test; unit tests"),
    );
    let seq = send(&b, &cfg, ready("alpha", H2)).await;
    event(&gh, &s, &b, &forgejo, seq).await;
    let requests = notes_since(&b, seq, ALL).await;
    let request = of_kind(&requests, Kind::Review)[0];
    let stamp = request.review.as_ref().unwrap();
    assert_eq!(stamp.round, 2);
    assert_eq!(stamp.earlier.as_deref(), Some(H1));
    assert!(!stamp.findings.is_empty());
    round(&gh, &s, &b, &forgejo).await;
    let notes = notes_since(&b, seq, ALL).await;
    let reviews = of_kind(&notes, Kind::Review);
    assert_eq!(reviews.len(), 1, "{notes:#?}");
    assert_eq!(reviews[0].recipient, reviewer);
    assert_eq!(reviews[0].head.as_deref(), Some(H2));

    // A clean receipt at H2: recorded for that head and handed to the controller.
    let seq = send(&b, &cfg, receipt(&reviewer, "alpha", H2, Verdict::Clean)).await;
    round(&gh, &s, &b, &forgejo).await;
    let notes = notes_since(&b, seq, &["controller", "w1"]).await;
    assert!(
        notes
            .iter()
            .any(|n| n.recipient.as_str() == "controller" && n.body.contains("landing candidate")),
        "{notes:#?}"
    );
    let receipts = crate::gate::receipts(&b, &s, "alpha", 7).await.unwrap();
    assert!(
        receipts
            .iter()
            .any(|r| r.receipt.head == H2 && r.receipt.verdict == Verdict::Clean),
        "{receipts:#?}"
    );

    assert!(gh.calls().is_empty(), "{:?}", gh.calls());
    let full = s.full("alpha");
    let calls = forgejo.calls();
    assert!(
        calls.iter().all(|c| c.contains(&format!("repos/{full}"))
            || c == &format!("Get repos/{}", fleet.full("missing"))),
        "{calls:?}"
    );
    if rules.is_some() {
        // The mechanical rules read the comparison with `main`, the diff and the text.
        for read in [
            format!("Get repos/{full}/commits?sha={MAIN}&not="),
            format!("Get repos/{full}/pulls/7.diff"),
            format!("Get repos/{full}/pulls/7"),
        ] {
            assert!(
                calls.iter().any(|c| c.starts_with(&read)),
                "{read}: {calls:?}"
            );
        }
    }
}

#[tokio::test]
async fn direct_ready_before_its_comment_survives_a_hold_and_racing_round() {
    let Some(h) = hub() else { return };
    let b = bus(&h).await;
    let dir = tempfile::tempdir().unwrap();
    let (_, s) = fleet(&["alpha"], dir.path());
    b.precheck_rules_set(&mechanical_rules(), 0).await.unwrap();
    hosts_and_trees(&b, &["alpha"]).await;
    let forgejo = Forgejo::new(&s.full("alpha"));
    let gh = no_github();
    let mut note = ready("alpha", H1);
    note.created_at = "20261213T120000Z".into();
    let seq = b.send(&note).await.unwrap().seq;
    b.state_put(crate::state::KEY_HOLD, "2100-01-01T00:00:00Z")
        .await
        .unwrap();
    event(&gh, &s, &b, &forgejo, seq).await;
    assert!(forgejo.calls().is_empty());
    b.state_del(crate::state::KEY_HOLD).await.unwrap();
    // A busy event leaves the input for the scheduled pass.
    let lease = LandLock::acquire_named(&b, "lock.coord.routing", "round", Duration::ZERO)
        .await
        .unwrap();
    event(&gh, &s, &b, &forgejo, seq).await;
    assert!(b.state_get("coord.routing").await.unwrap().is_none());
    lease.release().await;
    // The scheduled pass wins the lease after publication, before the mirror.
    let transport: Arc<dyn Transport> = forgejo.clone();
    let router = crate::routing::Coordinator::new(&gh, &s, &b, &());
    let parked = crate::forge::test_transport::CURRENT
        .scope(transport, async {
            let through = b.notes_tail().await.unwrap().1;
            let (infos, _, _) = crate::coord::round(&gh, &s).await.unwrap();
            let now = hgl_ai_proto::parse_stamp("20261213T120005Z").unwrap();
            Box::pin(router.route_through(&infos, now, through))
                .await
                .unwrap()
        })
        .await;
    assert!(parked);
    let notes = notes_since(&b, seq, ALL).await;
    assert!(of_kind(&notes, Kind::Review).is_empty());
    assert!(of_kind(&notes, Kind::Sendback).is_empty());
    assert!(forgejo.posted().is_empty());
    forgejo.comment(
        FLEET,
        &format!("[gpt] Ready: alpha#7 at {H1}\nmodel: gpt-test; unit tests"),
    );
    let transport: Arc<dyn Transport> = forgejo.clone();
    let retry =
        crate::forge::test_transport::CURRENT.scope(transport, Box::pin(router.route_ready()));
    let (result, ()) = tokio::join!(retry, Box::pin(round(&gh, &s, &b, &forgejo)));
    result.unwrap();
    round(&gh, &s, &b, &forgejo).await;
    let notes = notes_since(&b, seq, ALL).await;
    assert_eq!(of_kind(&notes, Kind::Review).len(), 1, "{notes:?}");
    assert!(of_kind(&notes, Kind::Sendback).is_empty());
}

#[tokio::test]
async fn a_forgejo_pull_request_is_reviewed_by_rule_with_github_failing() {
    review_path(None).await;
}

/// A pre-check list with every mechanical rule that reads the forge.
fn mechanical_rules() -> String {
    let rules = json!({"reason": "test", "rules": [
        {"id": "PC-1", "status": "active", "kind": "mechanical", "catches": "x", "check": "x",
         "applies": ["*"], "ask": "x", "example": "x", "sources": ["x"]},
        {"id": "PC-5", "status": "active", "kind": "mechanical", "catches": "x", "check": "x",
         "applies": ["*"], "ask": "x", "example": "x", "sources": ["x"]}
    ]});
    // Every mechanical rule that reads the forge: comments, the comparison with `main`,
    // the diff and the pull request's text.
    let mut rules = rules;
    for id in ["PC-2", "PC-4", "PC-7", "PC-8"] {
        let mut rule = rules["rules"][0].clone();
        rule["id"] = id.into();
        rules["rules"].as_array_mut().unwrap().push(rule);
    }
    rules.to_string()
}

#[tokio::test]
async fn a_forgejo_pull_request_is_reviewed_by_rule_with_a_precheck_list_installed() {
    review_path(Some(&mechanical_rules())).await;
}

/// hgl-ai#1738: the pre-check of a Forgejo pull request reads the hub's rules and the forge
/// and runs to its verdict with no `gh` run.
#[tokio::test]
async fn a_forgejo_pull_request_is_prechecked_with_no_gh_run() {
    let Some(h) = hub() else { return };
    let b = bus(&h).await;
    let dir = tempfile::tempdir().unwrap();
    let (_, s) = fleet(&["alpha"], dir.path());
    b.precheck_rules_set(&mechanical_rules(), 0).await.unwrap();
    let forgejo = Forgejo::new(&s.full("alpha"));
    // The Ready the rules ask for, by the fleet account on the pull request.
    forgejo.comment(FLEET, &format!("[gpt] Ready: alpha#7 at {H1}\nAll done."));
    let gh = no_github();
    let transport: Arc<dyn Transport> = forgejo.clone();
    let assessment = crate::forge::test_transport::CURRENT
        .scope(
            transport,
            crate::precheck::evaluate(&gh, &s, &b, "alpha", 7, H1),
        )
        .await
        .unwrap();
    // The Ready names no model or validation scope: the rules found it (PC-5), reading
    // the pull request, `main` and its comments through the forge.
    assert_eq!(assessment.verdict, "findings", "{:?}", assessment.findings);
    assert!(
        assessment.findings.iter().any(|f| f.rule == "PC-5"),
        "{:?}",
        assessment.findings
    );
    assert!(gh.calls().is_empty(), "{:?}", gh.calls());
    assert!(
        forgejo.unscripted().is_empty(),
        "{:?}",
        forgejo.unscripted()
    );
}

/// The Forgejo target's runner refuses unscoped calls. The snapshot still reads
/// the other repository through its GitHub adapter with that profile's token.
#[tokio::test]
async fn a_forgejo_landing_reads_a_mixed_main_snapshot() {
    use crate::exec::{Gh as _, GhCli, test_merge_fixture};
    use crate::guard::{Checked, Guard};

    let dir = tempfile::tempdir().unwrap();
    let (_, mut s) = fleet(&["alpha", "beta"], dir.path());
    s.pins.clear();
    crate::testutil::on_second_github_profile(&mut s, "beta", dir.path());
    std::fs::write(dir.path().join("beta.token"), "beta-only").unwrap();
    let script = test_merge_fixture(
        dir.path(),
        r#"
test "$GH_ENTERPRISE_TOKEN" = beta-only
case "$*" in
    *ghe.example/api/v3/repos/*/beta/git/ref/heads/main*)
        echo '{"object":{"sha":"2222222222222222222222222222222222222222"}}' ;;
    *) exit 1 ;;
esac
"#,
    );
    let gh = GhCli {
        program: script.program,
        ..GhCli::no_github()
    }
    .for_landing(&s);
    assert!(matches!(
        gh.exec(vec!["auth".into(), "status".into()], None).await,
        Err(crate::Error::Auth(_))
    ));
    let checked = Checked::new(&gh, Guard::new(None, None));
    let forgejo = Forgejo::new(&s.full("alpha"));
    let snapshot = crate::forge::test_transport::CURRENT
        .scope(forgejo, crate::land::main_text(&checked, &s))
        .await
        .unwrap();
    assert!(
        snapshot.contains(&format!("alpha main {MAIN}")),
        "{snapshot}"
    );
    assert!(snapshot.contains(&format!("beta main {H2}")), "{snapshot}");
}

/// One Forgejo and one GitHub repository: each Ready is routed, each read and write going
/// to its repository's own provider.
#[tokio::test]
async fn a_mixed_fleet_serves_each_repository_from_its_own_provider() {
    let Some(h) = hub() else { return };
    let b = bus(&h).await;
    let dir = tempfile::tempdir().unwrap();
    let (cfg, s) = fleet(&["alpha", "beta"], dir.path());
    hosts_and_trees(&b, &["alpha", "beta"]).await;
    let forgejo = Forgejo::new(&s.full("alpha"));
    let batch = json!({"data": {
        "rateLimit": {"cost": 1, "remaining": 4000, "resetAt": "2100-01-01T00:00:00Z"},
        "r0": {"pullRequests": {"totalCount": 1, "pageInfo": {"hasNextPage": false}, "nodes": [
            {"number": 7, "headRefOid": H1, "headRefName": BRANCH, "baseRefName": "main",
             "isDraft": false, "title": "Fix the retry", "url": format!("https://github.com/{}/pull/7", s.full("beta"))}
        ]}}
    }});
    let gh = FakeGh::default().on("graphql", &batch.to_string());
    let alpha = send(&b, &cfg, ready("alpha", H1)).await;
    send(&b, &cfg, ready("beta", H1)).await;
    round(&gh, &s, &b, &forgejo).await;
    let notes = notes_since(&b, alpha, ALL).await;
    let reviews = of_kind(&notes, Kind::Review);
    let repos: BTreeMap<String, u64> = reviews
        .iter()
        .map(|n| (n.repo.clone().unwrap(), n.issue))
        .collect();
    assert_eq!(
        repos,
        BTreeMap::from([("alpha".into(), 7), ("beta".into(), 7)]),
        "{notes:#?}"
    );
    let full = s.full("alpha");
    assert!(!forgejo.calls().is_empty());
    assert!(
        forgejo
            .calls()
            .iter()
            .all(|c| c.contains(&format!("repos/{full}"))),
        "{:?}",
        forgejo.calls()
    );
    assert!(
        gh.calls().iter().all(|c| !c.contains(&full)),
        "GitHub was asked about the Forgejo repository: {:?}",
        gh.calls()
    );
}

/// `hgl-ai gh approve` and `hgl-ai gh sendback` on a Forgejo pull request: one comment on
/// the forge and one note to the author, GitHub failing; a head that moved is refused.
#[tokio::test]
async fn approve_and_sendback_comment_on_the_forge_and_refuse_a_moved_head() {
    let Some(h) = hub() else { return };
    let b = bus(&h).await;
    let dir = tempfile::tempdir().unwrap();
    let (_, s) = fleet(&["alpha"], dir.path());
    hosts_and_trees(&b, &["alpha"]).await;
    let forgejo = Forgejo::new(&s.full("alpha"));
    let gh = no_github();
    let verdict = |kind, head: &'static str| {
        let (gh, s, b, forgejo) = (&gh, &s, &b, forgejo.clone());
        async move {
            let opts = crate::verdict::VerdictOpts {
                kind,
                to: Vec::new(),
                issue: None,
                body: format!("{kind} by the controller."),
                class: None,
                comment: true,
                dry_run: false,
            };
            let transport: Arc<dyn Transport> = forgejo;
            crate::forge::test_transport::CURRENT
                .scope(
                    transport,
                    crate::verdict::verdict(gh, s, Some(b), "alpha", 7, head, &opts),
                )
                .await
                .unwrap()
        }
    };
    for kind in [Kind::Sendback, Kind::Approved] {
        let seq = b
            .send(&Note::new(
                seat("x1"),
                seat("x2"),
                Kind::Note,
                format!("mark {kind}"),
            ))
            .await
            .unwrap()
            .seq;
        let out = verdict(kind, H1).await;
        assert!(
            matches!(out, crate::verdict::VerdictOutcome::Sent(_)),
            "{out:?}"
        );
        let notes = notes_since(&b, seq, &["w1"]).await;
        assert_eq!(notes.len(), 1, "{notes:#?}");
        assert_eq!((notes[0].kind, notes[0].head.as_deref()), (kind, Some(H1)));
        let posted = forgejo.posted();
        let first = if kind == Kind::Approved {
            "Approved: alpha#7"
        } else {
            "Sent back: alpha#7"
        };
        assert_eq!(
            posted.iter().filter(|c| c.contains(first)).count(),
            1,
            "{posted:#?}"
        );
        // A retry posts nothing more.
        verdict(kind, H1).await;
        assert_eq!(
            forgejo
                .posted()
                .iter()
                .filter(|c| c.contains(first))
                .count(),
            1
        );
    }
    // PC-1: the head moved; nothing is posted or sent.
    forgejo.set_head(H2);
    let posted = forgejo.posted().len();
    let out = verdict(Kind::Approved, H1).await;
    assert!(
        matches!(out, crate::verdict::VerdictOutcome::Refused(_)),
        "{out:?}"
    );
    assert_eq!(forgejo.posted().len(), posted);
    assert!(gh.calls().is_empty(), "{:?}", gh.calls());
    assert!(
        forgejo.unscripted().is_empty(),
        "{:?}",
        forgejo.unscripted()
    );
}
