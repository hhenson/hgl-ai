use super::*;
use crate::Settings;
use crate::exec::Gh;
use crate::forge::http::{Method, Reply};
use crate::routing::{CheckRequest, Judgement, JudgementEvaluation, JudgementResult};
use crate::table::PrInfo;
use crate::testutil::forgejo::{Fixture, Hook};
use hgl_ai_config::ReviewPool;
use serde_json::{Value, json};
use std::sync::atomic::{AtomicUsize, Ordering};

struct Flow {
    _hub: Hub,
    bus: Bus,
    settings: Settings,
    infos: Vec<PrInfo>,
    comments: Vec<Value>,
}

impl Flow {
    async fn new(rules: &[(&str, &str, &str)]) -> Option<Self> {
        let hub = hub()?;
        let bus = bus(&hub).await;
        let mut s = settings();
        s.repos = vec!["alpha".into()];
        s.review_bot = "testbot".into();
        s.note_authors = vec!["fleet".into()];
        s.review_pools.insert(
            "alpha".into(),
            ReviewPool {
                seats: vec![Seat::new("r1").unwrap()],
                review_window_minutes: 0,
                ..Default::default()
            },
        );
        register_pr_author(&bus, "alpha").await;
        let host=serde_json::from_value(json!({"host":"test","seats":[{"seat":"r1","role":"reviewer","runtime":"claude","family":"claude","model":"test"}],"memcap_gb":16,"work_root_free_gb":32,"updated_at":hgl_ai_proto::utc_now_stamp()})).unwrap();
        bus.host_put(&host).await.unwrap();
        let rules: Vec<_> = rules.iter().map(|(id,kind,status)|json!({"id":id,"kind":kind,"status":status,"catches":"x","check":"x","ask":"x","example":"x","sources":["x"],"applies":["*"]})).collect();
        bus.precheck_rules_set(&json!({"reason":"test","rules":rules}).to_string(), 0)
            .await
            .unwrap();
        let infos=crate::table::parse_batch(&json!({"data":{"rateLimit":{"remaining":1000},"r0":{"pullRequests":{"pageInfo":{"hasNextPage":false},"nodes":[{"number":7,"headRefOid":HEAD,"headRefName":"codex/980-format-patterns","baseRefName":"main"}]}}}}),&s.repos,&s.review_bot,&s.note_authors,&s.owner,"").unwrap().0;
        Some(Self {
            _hub: hub,
            bus,
            settings: s,
            infos,
            comments: vec![],
        })
    }
    fn comment(&mut self, author: &str, body: &str) {
        let id = self.comments.len() + 1;
        self.comments.push(json!({"user":{"login":author},"body":body,"id":id,"created_at":format!("2026-01-01T00:00:{id:02}Z")}));
    }
    async fn ready(&mut self, body: &str) -> u64 {
        self.ready_at(HEAD, body).await
    }
    async fn ready_at(&mut self, head: &str, body: &str) -> u64 {
        let note = self.ready_note(head, body);
        self.bus.send(&note).await.unwrap().seq
    }
    fn ready_note(&mut self, head: &str, body: &str) -> Note {
        let body = format!("[codex] (w1) Ready: alpha#7 at {head}\n{body}");
        self.comment("fleet", &body);
        let mut note = Note::new(
            Seat::new("w1").unwrap(),
            self.settings.coord_seat.clone(),
            Kind::Ready,
            body,
        );
        note.repo = Some("alpha".into());
        note.issue = 980;
        note.head = Some(head.into());
        note
    }
    async fn aged_ready(&mut self, note_age_minutes: i64, comment_age_minutes: i64) -> u64 {
        let mut note = self.ready_note(HEAD, "test Ready");
        let now = chrono::Utc::now();
        note.created_at =
            hgl_ai_proto::utc_stamp(now - chrono::Duration::minutes(note_age_minutes));
        let comment_at = (now - chrono::Duration::minutes(comment_age_minutes)).to_rfc3339();
        self.comments.last_mut().unwrap()["created_at"] = json!(comment_at);
        self.infos[0].note = Some(crate::bot::NoteState::Ready);
        self.infos[0].ready_at = Some(comment_at);
        self.bus.send(&note).await.unwrap().seq
    }
    fn fixture(&self) -> Fixture {
        let fx = forgejo::gate(&self.settings, "alpha");
        fx.api.set(|r| {
            r.main = "a".repeat(40);
            r.parents.clear();
            let head = self.infos[0].row.head.clone();
            r.pulls.get_mut(&7).unwrap().head = head.clone();
            r.parents.insert(head, vec![]);
            r.issue(7).comments.clone_from(&self.comments);
        });
        fx
    }

    fn lost_post(&self) -> Fixture {
        let fx = self.fixture();
        fx.api.on(
            Method::Post,
            "issues/7/comments",
            1,
            Hook::After(Box::new(|reply| {
                assert_eq!(reply.status, 201);
                Err(Error::Invalid("lost response".into()))
            })),
        );
        fx
    }

    async fn run(&self, fx: &Fixture, judge: &impl Judgement) -> crate::Result<()> {
        self.run_at(fx, judge, chrono::Utc::now()).await
    }
    async fn run_at(
        &self,
        fx: &Fixture,
        judge: &impl Judgement,
        at: chrono::DateTime<chrono::Utc>,
    ) -> crate::Result<()> {
        fx.run(Box::pin(crate::routing::round_with(
            &fx.gh,
            &fx.s,
            &self.bus,
            &self.infos,
            judge,
            at,
        )))
        .await
    }
    async fn landed_line(
        &self,
        fx: &Fixture,
        merged: &crate::landing::LandedMerge,
        lock: &LandLock,
    ) -> String {
        fx.run(async {
            let forge = crate::forge::for_repo(&fx.gh, &fx.s, "alpha").unwrap();
            crate::review_record::landed_line(&forge, &fx.s, &self.bus, "alpha", 7, merged, lock)
                .await
                .unwrap()
        })
        .await
    }

    async fn outputs(&self, seq: u64) -> Vec<Note> {
        let seats = ["w1", "r1", "controller"].map(|s| Seat::new(s).unwrap());
        self.bus
            .read_notes(&seats, seq, 15, Duration::ZERO)
            .await
            .unwrap()
            .into_iter()
            .map(|i| i.note)
            .collect()
    }
}

#[derive(Default)]
struct Judge {
    calls: AtomicUsize,
    clean: bool,
    out_of_scope: bool,
}

struct Pending;
impl Judgement for Pending {
    async fn check(
        &self,
        _: &impl Gh,
        _: &Bus,
        _: &Settings,
        _: CheckRequest,
    ) -> crate::Result<JudgementResult> {
        Ok(JudgementResult::Pending)
    }
}

struct FailedOpen;
impl Judgement for FailedOpen {
    async fn check(
        &self,
        _: &impl Gh,
        _: &Bus,
        _: &Settings,
        _: CheckRequest,
    ) -> crate::Result<JudgementResult> {
        Ok(JudgementResult::Finished(JudgementEvaluation {
            missing_round: true,
            ..Default::default()
        }))
    }
}

impl Judgement for Judge {
    async fn check(
        &self,
        _: &impl Gh,
        _: &Bus,
        _: &Settings,
        _: CheckRequest,
    ) -> crate::Result<JudgementResult> {
        self.calls.fetch_add(1, Ordering::Relaxed);
        if self.out_of_scope {
            return Ok(JudgementResult::Finished(JudgementEvaluation {
                checked_rules: ["PC-10".into()].into(),
                ..JudgementEvaluation::default()
            }));
        }
        Ok(JudgementResult::Finished(JudgementEvaluation {
            checked_rules: ["PC-10".into(), "PC-11".into()].into(),
            missing_round: false,
            findings: if self.clean {
                Default::default()
            } else {
                [
                    ("PC-10".into(), "missing restart test".into()),
                    ("PC-11".into(), "trial only".into()),
                ]
                .into()
            },
        }))
    }
}
fn post(fx: &Fixture) -> String {
    let calls = fx.api.calls();
    let writes = calls
        .iter()
        .filter(|c| c.method != Method::Get)
        .collect::<Vec<_>>();
    let [call] = writes.as_slice() else {
        panic!("{writes:?}")
    };
    assert_eq!(call.method, Method::Post);
    assert!(call.path.ends_with("issues/7/comments"));
    call.body.as_ref().unwrap()["body"].as_str().unwrap().into()
}

#[tokio::test]
async fn trial_mechanical_and_judgement_receipts_count_catches_without_misses() {
    for receipt_main in [Some("a"), Some("b"), None] {
        let Some(mut f) = Flow::new(&[
            ("PC-5", "mechanical", "trial"),
            ("PC-11", "judgement", "trial"),
        ])
        .await
        else {
            return;
        };
        let seq = f.ready("missing validation").await;
        let fx = f.fixture();
        let judge = Judge::default();
        f.run(&fx, &judge).await.unwrap();

        let delivered = f.outputs(seq).await;
        assert_eq!(delivered.len(), 1);
        assert_eq!(delivered[0].kind, Kind::Review);
        assert!(!delivered[0].body.contains("PC-5"));
        assert!(!delivered[0].body.contains("PC-11"));
        fx.api.assert_read_only();
        assert_eq!(judge.calls.load(Ordering::Relaxed), 1);

        if let Some(main) = receipt_main {
            let reviewer = delivered[0].recipient.clone();
            let mut note = Note::new(
                reviewer.clone(), f.settings.coord_seat.clone(), Kind::Receipt,
                json!({
                    "repo": "alpha", "pr": 7, "head": HEAD, "main": main.repeat(40),
                    "reviewer": reviewer, "family": "claude", "model": "test", "verdict": "findings",
                    "evidence": "review confirmed the missing validation",
                    "findings": [{"rule": "PC-5"}, {"rule": "PC-11"}],
                }).to_string(),
            );
            note.repo = Some("alpha".into());
            note.issue = 7;
            note.head = Some(HEAD.into());
            f.bus.send(&note).await.unwrap();
        }

        let mut merged = crate::landing::LandedMerge::for_test(HEAD, &"c".repeat(40));
        merged.merged_at = Some(chrono::Utc::now());
        let lock = crate::lock::LandLock::acquire(&f.bus, "alpha", "test", Duration::ZERO)
            .await
            .unwrap();
        let line = f.landed_line(&fx, &merged, &lock).await;
        lock.release().await;
        f.bus.append_line(state::KEY_LANDED, &line).await.unwrap();
        let report: Value = serde_json::from_str(
            &crate::review_record::precheck_report(&f.bus, None, true)
                .await
                .unwrap(),
        )
        .unwrap();
        for id in ["PC-5", "PC-11"] {
            let counts = &report["rules"][id];
            assert_eq!(counts["misses"], 0, "{id} at main {receipt_main:?}");
            assert_eq!(counts["fires"], 1, "{id} at main {receipt_main:?}");
            assert_eq!(
                counts["catches"],
                u64::from(receipt_main == Some("a")),
                "{id} at main {receipt_main:?}",
            );
        }
    }
}

#[tokio::test]
async fn no_open_finding_routes_clear_unknown_and_off_rules() {
    for (status, failed_open, checked) in [
        ("active", false, true),
        ("trial", false, true),
        ("active", true, false),
        ("trial", true, false),
        ("retired", false, false),
    ] {
        let Some(mut f) = Flow::new(&[("PC-10", "judgement", status)]).await else {
            return;
        };
        let seq = f.ready("unit tests passed").await;
        let fx = f.fixture();
        if failed_open {
            f.run(&fx, &FailedOpen).await.unwrap();
        } else {
            f.run(
                &fx,
                &Judge {
                    clean: status != "retired",
                    ..Judge::default()
                },
            )
            .await
            .unwrap();
        }
        let routed = f.outputs(seq).await;
        assert_eq!(routed.len(), 1);
        assert_eq!(routed[0].kind, Kind::Review);
        assert_eq!(
            routed[0].body.contains("Judgement round missing."),
            failed_open
        );
        fx.api.assert_read_only();

        let keys = f.bus.state_keys("precheck.ready.").await.unwrap();
        assert_eq!(keys.len(), 1);
        let entry = f.bus.state_get(&keys[0]).await.unwrap().unwrap();
        let observed: Value = serde_json::from_str(&entry.value).unwrap();
        assert_eq!(observed["fired"], json!([]));
        assert_eq!(observed["outstanding"], json!([]));
        assert_eq!(
            observed["enabled"]
                .as_array()
                .unwrap()
                .contains(&json!("PC-10")),
            status != "retired"
        );
        assert_eq!(
            observed["checked"]
                .as_array()
                .unwrap()
                .contains(&json!("PC-10")),
            checked
        );
    }
}

#[tokio::test]
async fn parked_merge_only_ready_routes_instead_of_waiting_forever() {
    for trusted_mirror in [true, false] {
        let Some(mut f) = Flow::new(&[]).await else {
            return;
        };
        let previous = "b".repeat(40);
        let main = "a".repeat(40);
        let body = format!("[codex] (w1) Ready: alpha#7 at {HEAD} (merge only)\nunit tests");
        f.comment("fleet", &body);
        if !trusted_mirror {
            f.comments[0]["user"]["login"] = json!("outsider");
        }
        let mut note = Note::new(
            Seat::new("w1").unwrap(),
            f.settings.coord_seat.clone(),
            Kind::Ready,
            body,
        );
        note.repo = Some("alpha".into());
        note.issue = 980;
        note.head = Some(HEAD.into());
        note.created_at = "20261213T120000Z".into();
        let after_grace = hgl_ai_proto::parse_stamp("20261213T120100Z").unwrap();
        let seq = f.bus.send(&note).await.unwrap().seq;
        f.run_at(&f.fixture(), &Pending, after_grace).await.unwrap();
        assert!(f.outputs(seq).await.is_empty());

        let mut review = Note::new(
            f.settings.controller.clone(),
            Seat::new("r1").unwrap(),
            Kind::Review,
            "Review",
        );
        review.repo = Some("alpha".into());
        review.issue = 7;
        review.head = Some(previous.clone());
        f.bus.send(&review).await.unwrap();
        let mut receipt = Note::new(
            Seat::new("r1").unwrap(),
            f.settings.controller.clone(),
            Kind::Receipt,
            json!({
                "repo": "alpha", "pr": 7, "head": previous, "main": main,
                "reviewer": "r1", "family": "claude", "model": "test", "verdict": "clean",
                "evidence": "reviewed", "limitations": "test"
            })
            .to_string(),
        );
        receipt.repo = Some("alpha".into());
        receipt.issue = 7;
        receipt.head = Some(previous.clone());
        f.bus.send(&receipt).await.unwrap();

        let fx = f.fixture();
        fx.api.set(|r| {
            r.main = main.clone();
            r.parents
                .insert(HEAD.into(), vec![previous.clone(), main.clone()]);
            r.change_file(7, "src/changed.rs", "", "after");
        });
        f.run_at(&fx, &(), after_grace)
            .await
            .unwrap_or_else(|error| panic!("{error:?}: {:?}", fx.api.calls()));
        let outputs = f.outputs(seq).await;
        let routed: Vec<_> = outputs
            .iter()
            .filter(|note| note.kind == Kind::Review && note.head.as_deref() == Some(HEAD))
            .collect();
        if trusted_mirror {
            assert_eq!(routed.len(), 1, "{outputs:?}");
            assert_eq!(routed[0].recipient.as_str(), "r1");
            assert!(routed[0].body.contains(&format!(
                "Review only the merge of {main} and its resolution since {previous}"
            )));
            assert_eq!(
                f.bus.routing_last(seq).await.unwrap().unwrap().rule,
                "ready-merge-only-review"
            );
        } else {
            assert!(routed.is_empty(), "{outputs:?}");
            assert!(
                outputs.iter().any(|note| {
                    note.kind == Kind::Ready && note.recipient == f.settings.controller
                }),
                "{outputs:?}"
            );
            assert_eq!(
                f.bus.routing_last(seq).await.unwrap().unwrap().rule,
                "ready-merge-only-forward"
            );
        }
        let key = f
            .bus
            .state_keys("precheck.ready.")
            .await
            .unwrap()
            .into_iter()
            .find(|key| key.ends_with(&format!(".{seq}")))
            .unwrap();
        let observation: Value =
            serde_json::from_str(&f.bus.state_get(&key).await.unwrap().unwrap().value).unwrap();
        assert!(
            !observation["delivered"].is_null(),
            "trusted mirror: {trusted_mirror}"
        );
        assert_eq!(
            observation["expected"]["kind"],
            json!(if trusted_mirror { "review" } else { "ready" })
        );
        f.run_at(&fx, &(), after_grace).await.unwrap();
        assert_eq!(f.outputs(seq).await, outputs);
    }
}

/// PR #1957 finding 6 (r23): a pre-check job parked for Trial E must resume through
/// `checks::Job` (checking the current snapshot, appending missing-judgement / finding
/// details, and writing `observation` + `book.pending_route`) once Trial E falls back to a
/// focused `MergeReview`.
#[tokio::test]
async fn deferred_checked_merge_only_ready_resumes_precheck_when_trial_e_fails() {
    use crate::testutil::forgejo::git::Repos;

    let Some(mut f) = Flow::new(&[]).await else {
        return;
    };
    let repos = std::sync::Arc::new(Repos::new());
    let original: String = (1..=40).map(|i| format!("line {i}\n")).collect();
    super::git(&repos.work, &["switch", "main"]);
    std::fs::write(repos.work.join("code"), &original).unwrap();
    super::git(&repos.work, &["add", "code"]);
    super::git(&repos.work, &["commit", "-qm", "code"]);
    let base = super::git(&repos.work, &["rev-parse", "HEAD"]);

    super::git(&repos.work, &["checkout", "-qb", "pr-e", &base]);
    std::fs::write(repos.work.join("code"), original.replace("line 10", "pr")).unwrap();
    super::git(&repos.work, &["commit", "-qam", "pr"]);
    let reviewed = super::git(&repos.work, &["rev-parse", "HEAD"]);

    super::git(&repos.work, &["switch", "main"]);
    std::fs::write(repos.work.join("code"), original.replace("line 30", "main")).unwrap();
    super::git(&repos.work, &["commit", "-qam", "main"]);
    let main = super::git(&repos.work, &["rev-parse", "HEAD"]);

    super::git(&repos.work, &["switch", "pr-e"]);
    super::git(&repos.work, &["merge", "--no-edit", "main"]);
    let head = super::git(&repos.work, &["rev-parse", "HEAD"]);
    let tree = super::git(&repos.work, &["rev-parse", &format!("{head}^{{tree}}")]);
    super::git(
        &repos.work,
        &[
            "push",
            "-q",
            "-f",
            repos.forge.to_str().unwrap(),
            "main:refs/heads/main",
            &format!("{head}:refs/pull/7/head"),
        ],
    );
    let http = super::git_http::GitHttp::start(repos.forge.clone()).await;

    {
        let gate = f.settings.gates.entry("alpha".into()).or_default();
        gate.train = false;
        gate.at_ready = true;
        gate.verdicts = vec!["linux".into()];
        gate.carry_same_patch = true;
    }
    let (_, rev) =
        hgl_ai_build::store::recipe_put(&f.bus, &super::GATE_RECIPE.replace("demo", "alpha"), None)
            .await
            .unwrap();
    let vkey = hgl_ai_proto::build::verdict_key("alpha", 7, "linux", &head, &main, rev);

    // Prior clean receipt on `reviewed`.
    let mut review = Note::new(
        f.settings.controller.clone(),
        Seat::new("r1").unwrap(),
        Kind::Review,
        "Review",
    );
    review.repo = Some("alpha".into());
    review.issue = 7;
    review.head = Some(reviewed.clone());
    f.bus.send(&review).await.unwrap();
    let mut receipt = Note::new(
        Seat::new("r1").unwrap(),
        f.settings.controller.clone(),
        Kind::Receipt,
        json!({
            "repo": "alpha", "pr": 7, "head": reviewed, "main": main,
            "reviewer": "r1", "family": "claude", "model": "test", "verdict": "clean",
            "evidence": "reviewed", "limitations": "test"
        })
        .to_string(),
    );
    receipt.repo = Some("alpha".into());
    receipt.issue = 7;
    receipt.head = Some(reviewed.clone());
    f.bus.send(&receipt).await.unwrap();

    f.infos[0].row.head.clone_from(&head);
    let body = format!("[codex] (w1) Ready: alpha#7 at {head} (merge only)\nunit tests");
    f.comment("fleet", &body);
    let mut ready_note = Note::new(
        Seat::new("w1").unwrap(),
        f.settings.coord_seat.clone(),
        Kind::Ready,
        body,
    );
    ready_note.repo = Some("alpha".into());
    ready_note.issue = 7;
    ready_note.head = Some(head.clone());
    let seq = f.bus.send(&ready_note).await.unwrap().seq;

    let mut fx = f.fixture();
    fx.s.gates.clone_from(&f.settings.gates);
    fx.s.resolved_repos.get_mut("alpha").unwrap().clone_url = http.url.clone();
    fx.api.set(|r| {
        r.local = Some(repos.clone());
        r.main = main.clone();
        let pr = r.pull(7, &head);
        pr.branch = Some("codex/980-format-patterns".into());
        pr.base = Some(main.clone());
        pr.files =
            vec![json!({"filename": "code", "status": "changed", "additions": 1, "deletions": 1})];
    });

    struct MissingJudgement;
    impl Judgement for MissingJudgement {
        fn enforces(&self) -> bool {
            true
        }
        async fn check(
            &self,
            _: &impl Gh,
            _: &Bus,
            _: &Settings,
            _: CheckRequest,
        ) -> crate::Result<JudgementResult> {
            Ok(JudgementResult::Finished(JudgementEvaluation {
                missing_round: true,
                ..Default::default()
            }))
        }
    }

    // Pass 1: Trial E proof holds and landing builds pending -> parks without asking review.
    f.run(&fx, &MissingJudgement).await.unwrap();
    assert!(f.outputs(seq).await.is_empty());

    // Landing build fails -> next routing pass resumes pre-check job, writes observation, and
    // includes pre-check judgement details on the focused MergeReview request.
    f.bus
        .state_put(
            &vkey,
            &format!("{head} {main} fail b-1 linux-1 r{rev} tree={tree}"),
        )
        .await
        .unwrap();
    f.run(&fx, &MissingJudgement).await.unwrap();

    let outputs = f.outputs(seq).await;
    let reviews: Vec<_> = outputs
        .iter()
        .filter(|note| note.kind == Kind::Review && note.head.as_deref() == Some(head.as_str()))
        .collect();
    assert_eq!(reviews.len(), 1, "{outputs:?}");
    assert!(
        reviews[0].body.contains(&format!(
            "Review only the merge of {main} and its resolution since {reviewed}"
        )),
        "{}",
        reviews[0].body
    );
    assert!(
        reviews[0].body.contains("Judgement round missing."),
        "resumed pre-check details missing from focused review: {}",
        reviews[0].body
    );
    let key = f
        .bus
        .state_keys("precheck.ready.")
        .await
        .unwrap()
        .into_iter()
        .find(|key| key.ends_with(&format!(".{seq}")))
        .expect("precheck observation written on resumed fallback");
    let observation: Value =
        serde_json::from_str(&f.bus.state_get(&key).await.unwrap().unwrap().value).unwrap();
    assert_eq!(observation["expected"]["kind"], json!("review"));
    assert!(!observation["delivered"].is_null());
}

#[tokio::test]
async fn parked_ready_without_a_supported_route_is_escalated() {
    let Some(mut f) = Flow::new(&[]).await else {
        return;
    };
    let seq = f.ready("unit tests").await;
    f.run(&f.fixture(), &Pending).await.unwrap();
    assert!(f.outputs(seq).await.is_empty());

    // Only the coordinator snapshot moved. The live pull is still at HEAD.
    let fx = f.fixture();
    f.infos[0].row.head = "b".repeat(40);
    f.run(&fx, &()).await.unwrap();
    let outputs = f.outputs(seq).await;
    let forwarded: Vec<_> = outputs
        .iter()
        .filter(|note| note.kind == Kind::Ready && note.recipient == f.settings.controller)
        .collect();
    assert_eq!(forwarded.len(), 1, "{outputs:?}");
    assert!(forwarded[0].body.contains("no automatic review route"));
    assert_eq!(
        f.bus.routing_last(seq).await.unwrap().unwrap().rule,
        "ready-no-automatic-route"
    );
    f.run(&fx, &()).await.unwrap();
    assert_eq!(f.outputs(seq).await, outputs);
}

#[tokio::test]
async fn parked_third_substantive_round_escalates_before_precheck_sendback() {
    let Some(mut f) = Flow::new(&[("PC-10", "judgement", "active")]).await else {
        return;
    };
    let seq = f.ready("unit tests").await;
    f.run(&f.fixture(), &Pending).await.unwrap();
    assert!(f.outputs(seq).await.is_empty());

    for head in ["b".repeat(40), "c".repeat(40)] {
        let mut review = Note::new(
            f.settings.controller.clone(),
            Seat::new("r1").unwrap(),
            Kind::Review,
            "Review",
        );
        review.repo = Some("alpha".into());
        review.issue = 7;
        review.head = Some(head.clone());
        f.bus.send(&review).await.unwrap();
        let mut receipt = Note::new(
            Seat::new("r1").unwrap(),
            f.settings.controller.clone(),
            Kind::Receipt,
            json!({
                "repo": "alpha", "pr": 7, "head": head, "main": "a".repeat(40),
                "reviewer": "r1", "family": "claude", "model": "test", "verdict": "clean",
                "evidence": "reviewed", "limitations": "test"
            })
            .to_string(),
        );
        receipt.repo = Some("alpha".into());
        receipt.issue = 7;
        receipt.head = Some(head);
        f.bus.send(&receipt).await.unwrap();
    }

    let fx = f.fixture();
    f.run(&fx, &Judge::default()).await.unwrap();
    let outputs = f.outputs(seq).await;
    assert!(outputs.iter().all(|note| note.kind != Kind::Sendback));
    assert!(outputs.iter().any(|note| {
        note.kind == Kind::Ready
            && note.recipient == f.settings.controller
            && note.body.contains("repeat review escalation; round 3")
    }));
    fx.api.assert_read_only();
}

#[tokio::test]
async fn mechanical_sendback_carries_a_judgement_fix_until_evaluated() {
    let Some(mut f) = Flow::new(&[
        ("PC-5", "mechanical", "active"),
        ("PC-10", "judgement", "active"),
    ])
    .await
    else {
        return;
    };
    let judge = Judge::default();
    f.ready("gpt-6.2-astra unit tests passed").await;
    let fx = f.fixture();
    f.run(&fx, &judge).await.unwrap();
    let first = post(&fx);
    assert!(first.contains("PC-10"));
    f.comment("fleet", &first);

    let seq = f
        .ready(&format!("missing validation\nPC-10 fixed in {HEAD}"))
        .await;
    let fx = f.fixture();
    f.run(&fx, &judge).await.unwrap();
    assert_eq!(judge.calls.load(Ordering::Relaxed), 1);
    let second = post(&fx);
    assert!(second.contains("PC-5"));

    let key = f
        .bus
        .state_keys("precheck.ready.")
        .await
        .unwrap()
        .into_iter()
        .find(|key| key.ends_with(&format!(".{seq}")))
        .unwrap();
    let observation: Value =
        serde_json::from_str(&f.bus.state_get(&key).await.unwrap().unwrap().value).unwrap();
    assert_eq!(observation["fixed"], json!([]));
    assert_eq!(observation["sent"], json!(["PC-5"]));
    assert!(!second.contains("PC-10"));
    f.comment("fleet", &second);

    let seq = f
        .ready(&format!(
            "gpt-6.2-astra unit tests passed\nPC-5 fixed in {HEAD}\nPC-10 fixed in {}",
            "b".repeat(40)
        ))
        .await;
    let checked = Judge {
        clean: true,
        ..Judge::default()
    };
    let fx = f.fixture();
    f.run(&fx, &checked).await.unwrap();
    assert_eq!(checked.calls.load(Ordering::Relaxed), 1);
    let delivered = f.outputs(seq).await;
    assert_eq!(delivered.len(), 1);
    assert_eq!(delivered[0].kind, Kind::Review);

    let mut merged = crate::landing::LandedMerge::for_test(HEAD, &"c".repeat(40));
    merged.merged_at = Some(chrono::Utc::now());
    let lock = crate::lock::LandLock::acquire(&f.bus, "alpha", "test", Duration::ZERO)
        .await
        .unwrap();
    let line = f.landed_line(&fx, &merged, &lock).await;
    lock.release().await;
    f.bus.append_line(state::KEY_LANDED, &line).await.unwrap();
    let report: Value = serde_json::from_str(
        &crate::review_record::precheck_report(&f.bus, None, true)
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(report["rules"]["PC-10"]["fires"], 1);
    assert_eq!(report["rules"]["PC-10"]["catches"], 1);
}

#[tokio::test]
async fn failed_open_routes_without_listing_and_carries_to_the_next_head() {
    let Some(mut f) = Flow::new(&[("PC-10", "judgement", "active")]).await else {
        return;
    };
    f.ready("unit tests passed").await;
    let fx = f.fixture();
    f.run(&fx, &Judge::default()).await.unwrap();
    f.comment("fleet", &post(&fx));

    let second = f
        .ready(&format!("unit tests passed\nPC-10 fixed in {HEAD}"))
        .await;
    let fx = f.fixture();
    f.run(&fx, &FailedOpen).await.unwrap();
    let routed = f.outputs(second).await;
    assert_eq!(routed.len(), 1);
    assert_eq!(routed[0].kind, Kind::Review);
    assert!(!routed[0].body.contains("PC-10"));
    fx.api.assert_read_only();
    let key = f
        .bus
        .state_keys("precheck.ready.")
        .await
        .unwrap()
        .into_iter()
        .find(|key| key.ends_with(&format!(".{second}")))
        .unwrap();
    let entry = f.bus.state_get(&key).await.unwrap().unwrap();
    let mut observed: Value = serde_json::from_str(&entry.value).unwrap();
    assert_eq!(observed["fixed"], json!([]));
    assert_eq!(observed["checked"], json!([]));
    assert_eq!(observed["outstanding"], json!(["PC-10"]));

    // Lose the delivery marker and cursor update after publishing the review.
    observed["delivered"] = Value::Null;
    f.bus
        .state_update(&key, &observed.to_string(), entry.revision)
        .await
        .unwrap();
    let entry = f.bus.state_get("coord.routing").await.unwrap().unwrap();
    let mut cursor: Value = serde_json::from_str(&entry.value).unwrap();
    cursor["waiting"] = json!({second.to_string(): 7});
    f.bus
        .state_update("coord.routing", &cursor.to_string(), entry.revision)
        .await
        .unwrap();
    f.run(&fx, &FailedOpen).await.unwrap();
    assert_eq!(f.outputs(second).await.len(), 1);

    let next = "b".repeat(40);
    f.infos[0].row.head.clone_from(&next);
    let third = f.ready_at(&next, "unit tests passed after rebase").await;
    let fx = f.fixture();
    f.run(
        &fx,
        &Judge {
            clean: true,
            ..Judge::default()
        },
    )
    .await
    .unwrap();
    let routed = f.outputs(third).await;
    assert_eq!(routed.len(), 1);
    assert_eq!(routed[0].kind, Kind::Review);
    let key = f
        .bus
        .state_keys("precheck.ready.")
        .await
        .unwrap()
        .into_iter()
        .find(|key| key.ends_with(&format!(".{third}")))
        .unwrap();
    let observed: Value =
        serde_json::from_str(&f.bus.state_get(&key).await.unwrap().unwrap().value).unwrap();
    assert_eq!(observed["fixed"], json!(["PC-10"]));
}

#[tokio::test]
async fn verified_scope_exit_clears_a_judgement_fix_before_sendback_cap() {
    let Some(mut f) = Flow::new(&[("PC-10", "judgement", "active")]).await else {
        return;
    };
    f.ready("gpt-6.2-astra unit tests passed").await;
    let fx = f.fixture();
    f.run(&fx, &Judge::default()).await.unwrap();
    f.comment("fleet", &post(&fx));

    let seq = f
        .ready(&format!(
            "gpt-6.2-astra unit tests passed\nPC-10 fixed in {HEAD}"
        ))
        .await;
    let fx = f.fixture();
    let judge = Judge {
        out_of_scope: true,
        ..Judge::default()
    };
    f.run(&fx, &judge).await.unwrap();
    let delivered = f.outputs(seq).await;
    assert_eq!(delivered.len(), 1);
    assert_eq!(delivered[0].kind, Kind::Review);
    fx.api.assert_read_only();

    let key = f
        .bus
        .state_keys("precheck.ready.")
        .await
        .unwrap()
        .into_iter()
        .find(|key| key.ends_with(&format!(".{seq}")))
        .unwrap();
    let observation: Value =
        serde_json::from_str(&f.bus.state_get(&key).await.unwrap().unwrap().value).unwrap();
    assert_eq!(observation["fixed"], json!(["PC-10"]));
}

#[tokio::test]
async fn mechanical_lost_post_race_replay_and_two_round_limit() {
    let Some(mut f) = Flow::new(&[("PC-5", "mechanical", "active")]).await else {
        return;
    };
    let judge = Judge::default();
    let seq = f.ready("missing validation").await;
    let fx = f.lost_post();
    assert!(f.run(&fx, &judge).await.is_err());
    assert_eq!(judge.calls.load(Ordering::Relaxed), 0);
    assert!(!fx.api.calls().iter().any(|c| c.path.contains("/reviews")));
    let events = f
        .bus
        .history(
            hgl_ai_proto::STREAM_ROUTING,
            "hgl.routing.event.alpha.7",
            chrono::DateTime::UNIX_EPOCH,
            100,
        )
        .await
        .unwrap();
    assert_eq!(
        events.len(),
        1,
        "decision is recorded before the failed comment"
    );
    let event: hgl_ai_proto::routing::RoutingEvent =
        serde_json::from_slice(&events[0].payload).unwrap();
    assert_eq!(
        (event.trigger, event.action.as_str(), event.to.as_deref()),
        (seq, "sendback", Some("w1"))
    );
    assert!(!String::from_utf8_lossy(&events[0].payload).contains("missing validation"));
    let body = post(&fx);
    assert!(body.contains("PC-5"));
    let checkpoint = f
        .bus
        .state_get("coord.routing")
        .await
        .unwrap()
        .unwrap()
        .value;
    f.comment("foreign", &body);
    let retry = f.lost_post();
    assert!(f.run(&retry, &judge).await.is_err());
    assert_eq!(
        post(&retry),
        body,
        "foreign marker cannot acknowledge the POST"
    );
    f.comment("fleet", &body);
    let recovered = f.fixture();
    let (a, b) = tokio::join!(f.run(&recovered, &judge), f.run(&recovered, &judge));
    a.unwrap();
    b.unwrap();
    // The publish succeeded but its cursor update was lost.
    f.bus.state_put("coord.routing", &checkpoint).await.unwrap();
    f.run(&recovered, &judge).await.unwrap();
    recovered.api.assert_read_only();
    let events = f
        .bus
        .history(
            hgl_ai_proto::STREAM_ROUTING,
            "hgl.routing.event.alpha.7",
            chrono::DateTime::UNIX_EPOCH,
            100,
        )
        .await
        .unwrap();
    assert_eq!(
        events.len(),
        1,
        "retries and concurrent rounds retain one decision"
    );
    let sent = f.outputs(seq).await;
    assert_eq!(sent.len(), 1);
    assert_eq!(
        sent[0].sendback_class,
        Some(hgl_ai_proto::SendbackClass::Precheck)
    );
    assert!(sent[0].class.is_none());
    assert_eq!((sent[0].issue, sent[0].recipient.as_str()), (980, "w1"));

    // Even after the original mechanical failure is fixed it requires a fixed
    // answer. A mechanical finding cannot be disputed.
    f.ready("gpt-6.2-astra unit tests passed\nPC-5 disputed: no issue")
        .await;
    let second = f.fixture();
    f.run(&second, &judge).await.unwrap();
    f.comment("fleet", &post(&second));
    f.ready("missing validation\nPC-5 disputed: still disagree")
        .await;
    let capped = f.fixture();
    f.run(&capped, &Pending).await.unwrap();
    assert!(f.outputs(seq).await.iter().all(|n| n.kind != Kind::Review));
    assert!(
        !capped
            .api
            .calls()
            .iter()
            .any(|c| c.path.contains("/reviews"))
    );
    f.run(&capped, &judge).await.unwrap();
    let notes = f.outputs(seq).await;
    assert_eq!(notes.iter().filter(|n| n.kind == Kind::Sendback).count(), 2);
    let review = notes.iter().find(|n| n.kind == Kind::Review).unwrap();
    assert!(review.body.contains("PC-5"));
    capped.api.assert_read_only();

    // Independent review findings still get the ordinary first review sendback.
    let r = hgl_ai_proto::ReviewReceipt {
        kind: hgl_ai_proto::ReceiptKind::Review,
        repo: "alpha".into(),
        pr: 7,
        head: HEAD.into(),
        main: "a".repeat(40),
        review_base: None,
        reviewer: Seat::new("r1").unwrap(),
        family: hgl_ai_proto::Family::Claude,
        model: "test".into(),
        verdict: hgl_ai_proto::Verdict::Findings,
        evidence: "separate review finding".into(),
        limitations: "unit".into(),
        findings: Vec::new(),
        disputes: Default::default(),
    };
    let mut receipt = Note::new(
        r.reviewer.clone(),
        f.settings.coord_seat.clone(),
        Kind::Receipt,
        serde_json::to_string(&r).unwrap(),
    );
    receipt.repo = Some(r.repo);
    receipt.issue = 7;
    receipt.head = Some(r.head);
    f.bus.send(&receipt).await.unwrap();
    let normal = f.fixture();
    f.run(&normal, &judge).await.unwrap();
    assert!(post(&normal).contains("separate review finding"));
}

#[tokio::test]
async fn judgement_sendback_and_dispute_do_not_need_a_bot_round() {
    let Some(mut f) = Flow::new(&[
        ("PC-10", "judgement", "active"),
        ("PC-11", "judgement", "trial"),
    ])
    .await
    else {
        return;
    };
    let seq = f.ready("unit tests passed").await;
    let judge = Judge::default();
    let fx = f.fixture();
    f.run(&fx, &judge).await.unwrap();
    let body = post(&fx);
    assert!(body.contains("PC-10") && !body.contains("PC-11"));
    f.comment("fleet", &body);
    f.ready(
        "unit tests\n- PC-10 Restart — replay passed\n- PC-10 disputed: the old code covers this",
    )
    .await;
    f.comment(
        "foreign",
        &format!("[codex] Ready: alpha#7 at {HEAD}\nPC-10 disputed: foreign text"),
    );
    f.run(&f.fixture(), &judge).await.unwrap();
    let sent = f.outputs(seq).await;
    assert_eq!(sent.len(), 2);
    assert_eq!(sent[1].kind, Kind::Review);
    assert!(
        sent[1]
            .body
            .contains("PC-10 disputed: the old code covers this")
    );
    assert!(!sent[1].body.contains("foreign text"));
}

#[tokio::test]
async fn pending_ready_rechecks_pr_owner_and_withdrawal_even_with_risk_high() {
    let Some(mut f) = Flow::new(&[]).await else {
        return;
    };
    for (case, risk_high) in [
        ("moved head", false),
        ("moved head", true),
        ("draft", true),
        ("retargeted base", true),
        ("withdrawn", true),
        ("foreign withdrawal", true),
        ("new implementor", false),
    ] {
        f.comments.clear();
        f.infos[0].risk_high = false;
        let seq = f.ready(&format!("unit {case}, risk {risk_high}")).await;
        f.run(&f.fixture(), &Pending).await.unwrap();
        assert!(f.outputs(seq).await.is_empty(), "parked {case}");

        f.infos[0].risk_high = risk_high;
        let mut pr = crate::testutil::json("pr-open.json");
        // Change only the fields this withdrawal case exercises.
        match case {
            "moved head" => pr["head"]["sha"] = json!("b".repeat(40)),
            "draft" => pr["draft"] = json!(true),
            "retargeted base" => pr["base"]["ref"] = json!("release"),
            "withdrawn" | "foreign withdrawal" => {
                let author = if case == "withdrawn" {
                    "fleet"
                } else {
                    "foreign"
                };
                f.comment(author, &format!("[codex] Blocked: alpha#7 at {HEAD}"));
                f.comments.last_mut().unwrap()["created_at"] = json!("2100-01-01T00:00:00Z");
            }
            "new implementor" => {
                let mut tree = f.bus.trees().await.unwrap().pop().unwrap();
                tree.seat = Seat::new("w2").unwrap();
                tree.handoff_seq = Some(seq + 1);
                f.bus.tree_put(&tree).await.unwrap();
            }
            _ => unreachable!(),
        }
        let fx = f.fixture();
        fx.api.edit_reply("pulls/7", 1, move |p| {
            p["head"]["sha"] = pr["head"]["sha"].clone();
            p["base"]["ref"] = pr["base"]["ref"].clone();
            p["draft"] = pr["draft"].clone();
        });
        let parked = f.bus.state_get("coord.routing").await.unwrap().unwrap();
        f.run(&fx, &()).await.unwrap();
        let outputs = f.outputs(seq).await;
        if case == "foreign withdrawal" {
            assert_eq!(outputs.len(), 2);
            assert_eq!(outputs[0].kind, Kind::Ready);
            assert_eq!(outputs[0].recipient, f.settings.controller);
            assert!(
                outputs[0]
                    .body
                    .starts_with("[coord] Escalated to controller:")
            );
            assert!(outputs[1].body.contains("forwarded to controller"));
            // Restart after forwarding the Ready with the previous checkpoint.
            f.bus
                .state_put("coord.routing", &parked.value)
                .await
                .unwrap();
            f.run(&fx, &()).await.unwrap();
            assert_eq!(f.outputs(seq).await, outputs);
        } else {
            assert!(outputs.is_empty(), "{case}: {outputs:?}");
        }
        fx.api.assert_read_only();
    }
}

#[tokio::test]
async fn absent_running_or_limited_bot_rounds_route_immediately() {
    let running = format!(
        r#"codex-review-state:v1 {{"first":{{"commit_sha":"{HEAD}","status":"running"}}}}"#
    );
    for (state, disabled, unavailable) in [
        (None, false, false),
        (Some("reached your Codex usage limits"), false, false),
        (Some(running.as_str()), false, false),
        (None, false, true),
        (None, true, false),
    ] {
        let Some(mut f) = Flow::new(&[]).await else {
            return;
        };
        let seq = f.ready("unit").await;
        if let Some(body) = state {
            f.comment("testbot", body);
        }
        if disabled {
            f.settings.review_bot.clear();
        }
        let fx = f.fixture();
        if unavailable {
            fx.api.on(
                Method::Get,
                "pulls/7/reviews",
                1,
                Hook::Fail(Reply::new(502, "private response")),
            );
        }
        f.run(&fx, &()).await.unwrap();
        let sent = f.outputs(seq).await;
        assert_eq!(sent.len(), 1);
        assert_eq!(sent[0].kind, Kind::Review);
        assert_eq!(sent[0].body.contains("could not be listed"), unavailable);
        assert!(!sent[0].body.contains("private response"));
        // Forgejo lists reviews for the advisory threads. There must be no
        // additional review read to wait for a bot round.
        assert_eq!(
            fx.api
                .calls()
                .iter()
                .filter(|c| c.path.ends_with("/reviews"))
                .count(),
            usize::from(!disabled)
        );
        assert!(f.bus.state_keys("botreq.").await.unwrap().is_empty());
    }
}

#[tokio::test]
async fn only_foreign_ready_fails_pc1_without_echoing_its_text() {
    let Some(mut f) = Flow::new(&[("PC-1", "mechanical", "active")]).await else {
        return;
    };
    let mut note = f.ready_note(HEAD, "unit tests");
    note.created_at = "20261213T120000Z".into();
    let seq = f.bus.send(&note).await.unwrap().seq;
    f.comments[0]["user"]["login"] = json!("outsider");
    let secret = format!("ghp_{}", "K".repeat(30));
    f.comments[0]["body"] = json!(format!("[codex] Ready: alpha#7 at {HEAD}\n{secret}"));
    let fx = f.fixture();
    f.run_at(
        &fx,
        &(),
        hgl_ai_proto::parse_stamp("20261213T120100Z").unwrap(),
    )
    .await
    .unwrap();
    assert!(post(&fx).contains("PC-1"));
    assert!(!post(&fx).contains(&secret));
    let sent = f.outputs(seq).await;
    assert_eq!(sent.len(), 1);
    assert!(!sent[0].body.contains(&secret));
}

#[tokio::test]
async fn open_bot_threads_go_to_the_reviewer_without_a_precheck_sendback() {
    let Some(mut f) = Flow::new(&[("PC-6", "mechanical", "active")]).await else {
        return;
    };
    let seq = f.ready("unit tests").await;
    let thread = |id, login, author_type, sha, resolved, priority| {
        json!({"id":format!("PRRT_{id}"),"isResolved":resolved,"comments":{"nodes":[{
            "author":{"login":login,"__typename":author_type},
            "originalCommit":{"oid":sha},
            "commit":{"oid":HEAD},
            "url":format!("https://untrusted.invalid/#discussion_r{id}"),
            "body":format!("![{priority} Badge](x) untrusted bot text")
        }]}})
    };
    let stale = "0".repeat(40);
    let nodes = [
        thread(100, "testbot", "Bot", HEAD, false, "P1"),
        thread(200, "testbot[bot]", "Bot", HEAD, false, "P2"),
        thread(300, "testbot", "Bot", HEAD, true, "P1"),
        thread(400, "testbot", "Bot", stale.as_str(), false, "P1"),
        thread(500, "stranger", "Bot", HEAD, false, "P1"),
        thread(600, "testbot", "User", HEAD, false, "P1"),
    ];
    let response = json!({"data":{"repository":{"pullRequest":{"reviewThreads":{"pageInfo":{"hasNextPage":false},"nodes":nodes}}}}});
    // #1782: only GitHub reports Bot authors and discussion_r links.
    let github = FakeGh::default()
        .on("reviewThreads", &response.to_string())
        .on("issues/7/comments?per_page", &json!(f.comments).to_string())
        .on("pulls/7/reviews", "[]")
        .on(
            "git/ref/heads/main",
            &json!({"object":{"sha":"a".repeat(40)}}).to_string(),
        )
        .on("pulls/7", &fixture("pr-open.json"))
        .on(
            "git/commits/",
            &json!({"sha":HEAD,"parents":[]}).to_string(),
        );
    crate::routing::round_with(
        &github,
        &f.settings,
        &f.bus,
        &f.infos,
        &(),
        chrono::Utc::now(),
    )
    .await
    .unwrap();
    let sent = f.outputs(seq).await;
    assert_eq!(sent.len(), 1);
    let note = &sent[0];
    assert_eq!(note.kind, Kind::Review);
    for id in [100, 200] {
        assert!(note.body.contains(&format!(
            "https://github.com/{}/pull/7#discussion_r{id}",
            f.settings.full("alpha")
        )));
    }
    for id in [300, 400, 500, 600] {
        assert!(!note.body.contains(&format!("discussion_r{id}")));
    }
    assert!(note.body.contains("Reply to each thread"));
    assert!(!note.body.contains("untrusted"));
    assert!(github.inputs.lock().unwrap().is_empty());
    assert!(f.bus.state_keys("botreq.").await.unwrap().is_empty());
}

#[tokio::test]
async fn parked_ready_allows_other_notes_and_requires_the_current_signer() {
    let Some(mut f) = Flow::new(&[]).await else {
        return;
    };
    let seq = f.ready("unit").await;
    f.run(&f.fixture(), &Pending).await.unwrap();
    let other = Note::new(
        Seat::new("w2").unwrap(),
        f.settings.coord_seat.clone(),
        Kind::Note,
        "unrelated",
    );
    f.bus.send(&other).await.unwrap();
    f.run(&f.fixture(), &Pending).await.unwrap();
    let outputs = f.outputs(seq).await;
    assert_eq!(outputs.len(), 1);
    assert_eq!(outputs[0].body.trim(), "unrelated");

    f.comments[0]["body"] = json!(format!("[codex] (w2) Ready: alpha#7 at {HEAD}"));
    f.run(&f.fixture(), &()).await.unwrap();
    assert_eq!(f.outputs(seq).await.len(), 1);
}

#[tokio::test]
async fn lost_post_with_advanced_main_delivers_ready_to_controller_once() {
    let Some(mut f) = Flow::new(&[("PC-5", "mechanical", "active")]).await else {
        return;
    };
    let seq = f.ready("missing validation").await;
    let failed = f.lost_post();
    assert!(f.run(&failed, &()).await.is_err());
    f.comment("fleet", &post(&failed));
    let recovered = f.fixture();
    recovered.api.state().main = "b".repeat(40);
    let checkpoint = f.bus.state_get("coord.routing").await.unwrap().unwrap();
    f.run(&recovered, &()).await.unwrap();
    f.bus
        .state_put("coord.routing", &checkpoint.value)
        .await
        .unwrap();
    f.run(&recovered, &()).await.unwrap();
    recovered.api.assert_read_only();
    let outputs = f.outputs(seq).await;
    assert_eq!(outputs.len(), 2);
    assert_eq!(outputs[0].kind, Kind::Ready);
    assert_eq!(outputs[0].recipient.as_str(), "controller");
    assert!(
        outputs[0]
            .body
            .starts_with("[coord] Escalated to controller:")
    );
}

#[tokio::test]
async fn later_ready_without_a_trusted_mirror_gets_pc1() {
    let Some(mut f) = Flow::new(&[("PC-1", "mechanical", "active")]).await else {
        return;
    };
    for body in ["first Ready", "second Ready"] {
        let mut note = f.ready_note(HEAD, body);
        note.created_at = "20261213T120000Z".into();
        let seq = f.bus.send(&note).await.unwrap().seq;
        f.comments.pop();
        let fx = f.fixture();
        f.run_at(
            &fx,
            &(),
            hgl_ai_proto::parse_stamp("20261213T120100Z").unwrap(),
        )
        .await
        .unwrap();
        let body = post(&fx);
        assert!(body.contains("PC-1") && body.contains("full 40-character SHA"));
        f.comment("fleet", &body);
        let outputs = f.outputs(seq).await;
        assert_eq!(outputs.len(), 1);
        assert_eq!(outputs[0].kind, Kind::Sendback);
    }
}

#[tokio::test]
async fn narrowed_rule_scope_does_not_charge_another_sendback() {
    for (id, kind) in [("PC-5", "mechanical"), ("PC-10", "judgement")] {
        let Some(mut f) = Flow::new(&[(id, kind, "active")]).await else {
            return;
        };
        let judge = Judge::default();
        f.ready("first Ready").await;
        let first = f.fixture();
        f.run(&first, &judge).await.unwrap();
        let sendback = post(&first);
        assert!(sendback.contains(id));
        f.comment("fleet", &sendback);

        let (stored, revision) = f.bus.precheck_rules_get().await.unwrap().unwrap();
        let mut rules: Value = serde_json::from_str(&stored).unwrap();
        rules["rules"][0]["repos"] = json!(["other"]);
        f.bus
            .precheck_rules_set(&rules.to_string(), revision)
            .await
            .unwrap();

        let seq = f.ready("second Ready without a fix or dispute").await;
        let second = f.fixture();
        f.run(&second, &judge).await.unwrap();
        let notes = f.outputs(seq).await;
        assert_eq!(notes.len(), 1);
        assert_eq!(notes[0].kind, Kind::Review, "{id}");
        assert!(!notes[0].body.contains(id));
        second.api.assert_read_only();
    }
}

#[tokio::test]
async fn disputed_rule_stays_out_of_outstanding_findings() {
    let Some(mut f) = Flow::new(&[
        ("PC-10", "judgement", "active"),
        ("PC-11", "judgement", "active"),
    ])
    .await
    else {
        return;
    };
    let judge = Judge::default();
    for body in [
        "unit tests",
        "- PC-10 Restart — covered\n- PC-10 disputed: covered by replay",
    ] {
        f.ready(body).await;
        let fx = f.fixture();
        f.run(&fx, &judge).await.unwrap();
        f.comment("fleet", &post(&fx));
    }
    let seq = f.ready("unit tests rerun after round two").await;
    f.run(&f.fixture(), &judge).await.unwrap();
    let outputs = f.outputs(seq).await;
    assert_eq!(outputs.len(), 1);
    assert_eq!(outputs[0].kind, Kind::Review);
    assert!(
        outputs[0]
            .body
            .contains("PC-10 disputed: covered by replay")
    );
    assert!(!outputs[0].body.contains("- PC-10:"));
    assert!(outputs[0].body.contains("- PC-11:"));
}

#[tokio::test]
async fn rate_limits_preserve_the_hold_signal_without_diagnostics() {
    let Some(mut f) = Flow::new(&[("PC-5", "mechanical", "active")]).await else {
        return;
    };
    let seq = f.ready("missing validation").await;
    for (method, endpoint) in [
        (Method::Get, "pulls/7"),
        (Method::Get, "issues/7/comments"),
        (Method::Get, "branches/main"),
        (Method::Post, "issues/7/comments"),
    ] {
        let fx = f.fixture();
        fx.api.on(
            method,
            endpoint,
            1,
            Hook::Fail(Reply::new(429, "foreign diagnostic")),
        );
        let err = f.run(&fx, &()).await.unwrap_err();
        assert!(matches!(err, crate::Error::RateLimited(_)), "{err}");
        assert!(!err.to_string().contains("foreign diagnostic"));
        assert!(f.outputs(seq).await.is_empty());
    }
}

#[tokio::test]
async fn advancing_main_during_forward_keeps_ready_for_retry() {
    let Some(mut f) = Flow::new(&[]).await else {
        return;
    };
    let seq = f.ready("unit tests").await;
    f.run(&f.fixture(), &Pending).await.unwrap();
    let mut host = f
        .bus
        .hosts()
        .await
        .unwrap()
        .into_iter()
        .find(|h| h.seats.iter().any(|s| s.seat.as_str() == "r1"))
        .unwrap();
    host.seats.retain(|s| s.seat.as_str() != "r1");
    f.bus.host_put(&host).await.unwrap();
    // Change main on the final check after the planner loses its reviewer.
    let endpoint = "branches/main";
    let fx = f.fixture();
    fx.api
        .change_on_read(endpoint, 5, |r| r.main = "b".repeat(40));
    f.run(&fx, &()).await.unwrap();
    assert_eq!(
        fx.api
            .calls()
            .iter()
            .filter(|c| c.path.contains(endpoint))
            .count(),
        5
    );
    assert!(f.outputs(seq).await.is_empty());
    f.run(&fx, &()).await.unwrap();
    let outputs = f.outputs(seq).await;
    assert_eq!(outputs.len(), 2);
    assert_eq!(outputs[0].kind, Kind::Ready);
    assert_eq!(outputs[0].recipient.as_str(), "controller");
    assert!(outputs[0].body.contains("Controller review required"));
}

#[tokio::test]
async fn capacity_handoff_survives_interruptions_and_concurrent_rounds() {
    let Some(mut f) = Flow::new(&[]).await else {
        return;
    };
    let r1 = Seat::new("r1").unwrap();
    for pr in [8, 9] {
        let mut info = f.infos[0].clone();
        info.row.number = pr;
        info.branch = format!("codex/q{pr}");
        f.infos.push(info);
    }
    for (pr, head) in [(7, "b".repeat(40)), (8, HEAD.into()), (9, HEAD.into())] {
        let mut review = Note::new(
            f.settings.controller.clone(),
            r1.clone(),
            Kind::Review,
            "Review",
        );
        review.repo = Some("alpha".into());
        review.issue = pr;
        review.head = Some(head);
        f.bus.send(&review).await.unwrap();
    }
    let fx = f.fixture();
    for published in [false, true] {
        let seq = f
            .ready(&format!(
                "test capacity, routed output already published: {published}"
            ))
            .await;
        let (notes, _) = f
            .bus
            .read_page(std::slice::from_ref(&f.settings.coord_seat), seq, 1)
            .await
            .unwrap();
        let mut forwarded = notes[0].note.clone();
        forwarded.recipient = f.settings.controller.clone();
        forwarded.body = format!(
            "[coord] Escalated to controller: alpha#7 at {HEAD}. Controller review required (prior reviewer full; round 1; prior reviewer r1).\n\n{}",
            forwarded.body
        );
        let action = if published {
            f.bus
                .send_with_id(&forwarded, &crate::routing::routed_id(seq))
                .await
                .unwrap();
            json!({"Forward": {"to": f.settings.controller, "ready": {
                "pr": 7, "reason": "PriorReviewerFull", "round": 1, "prior": r1
            }}})
        } else {
            json!({"Review": {"pr": 7, "to": r1, "earlier": null, "url": ""}})
        };
        f.bus
            .state_put(
                "coord.routing",
                &json!({
                    "after": seq - 1,
                    "digest": [],
                    "outbox": {"seq": seq, "action": action, "line": null}
                })
                .to_string(),
            )
            .await
            .unwrap();
        let (first, second) = tokio::join!(f.run(&fx, &()), f.run(&fx, &()));
        first.unwrap();
        second.unwrap();
        let outputs = f.outputs(seq).await;
        assert_eq!(outputs.len(), 2, "{outputs:?}");
        assert_eq!(outputs[0], forwarded);
        assert!(outputs[1].body.contains(&format!(
            "alpha#7 at {HEAD} → forwarded to controller (prior reviewer full; round 1; prior reviewer r1)"
        )));
        f.run(&fx, &()).await.unwrap();
        assert_eq!(f.outputs(seq).await, outputs);
    }
    assert!(fx.api.calls().is_empty());
}

#[tokio::test]
async fn no_review_alert_survives_a_cursor_advance_and_a_controller_handoff() {
    let Some(mut f) = Flow::new(&[]).await else {
        return;
    };
    let now = chrono::Utc::now();
    let old = (now - chrono::Duration::hours(2)).to_rfc3339();
    let other = "b".repeat(40);
    let prs = [
        (7, HEAD, "fleet", &old),
        (8, HEAD, "fleet", &old),
        (9, HEAD, "foreign", &old),
        (10, HEAD, "fleet", &old),
        (11, other.as_str(), "fleet", &old),
        (12, HEAD, "fleet", &now.to_rfc3339()),
    ]
    .map(|(pr, head, login, at)| {
        json!({
            "number": pr, "headRefOid": head, "headRefName": format!("codex/q{pr}"),
            "baseRefName": "main",
            "late": {"nodes": [{"databaseId": pr, "author": {"login": login}, "createdAt": at,
                "body": format!("[codex] Ready: alpha#{pr} at {head}\nprivate Ready text")}]}
        })
    });
    f.infos = crate::table::parse_batch(
        &json!({"data":{"rateLimit":{"remaining":1000},"r0":{"pullRequests":{"pageInfo":{"hasNextPage":false},"nodes":prs}}}}),
        &f.settings.repos,
        &f.settings.review_bot,
        &f.settings.note_authors,
        &f.settings.owner,
        "",
    )
    .unwrap()
    .0;
    for (pr, head) in [(7, &other), (10, &HEAD.to_owned())] {
        let mut review = Note::new(
            f.settings.controller.clone(),
            Seat::new("r1").unwrap(),
            Kind::Review,
            "Review",
        );
        review.repo = Some("alpha".into());
        review.issue = pr;
        review.head = Some(head.clone());
        f.bus.send(&review).await.unwrap();
    }
    f.ready("test already consumed").await;
    let mut original = Note::new(
        Seat::new("w1").unwrap(),
        f.settings.coord_seat.clone(),
        Kind::Ready,
        "Ready for review",
    );
    original.repo = Some("alpha".into());
    original.issue = 11;
    original.head = Some(other.clone());
    let seq = f.bus.send(&original).await.unwrap().seq;
    let mut forwarded = original.clone();
    forwarded.recipient = f.settings.controller.clone();
    forwarded.body = "[coord] Escalated to controller: alpha#11".into();
    f.bus
        .send_routed(
            &hgl_ai_bus::StreamNote::new(seq, original),
            &forwarded,
            &crate::routing::routed_id(seq),
        )
        .await
        .unwrap();
    f.bus
        .state_put(
            "coord.routing",
            &json!({"after": seq, "digest": []}).to_string(),
        )
        .await
        .unwrap();
    let fx = f.fixture();
    fx.api.set(|r| {
        for n in [8, 11] {
            r.pull(n, &other).branch = Some("codex/980-format-patterns".into());
        }
    });
    f.run(&fx, &()).await.unwrap();
    f.run(&fx, &()).await.unwrap();
    let outputs = f.outputs(seq).await;
    let alerts: Vec<_> = outputs.iter().filter(|n| n.kind == Kind::Note).collect();
    assert_eq!(alerts.len(), 2, "{outputs:?}");
    assert_eq!(alerts[0].issue, 7);
    assert_eq!(alerts[0].head.as_deref(), Some(HEAD));
    assert_eq!(alerts[1].issue, 11);
    assert_eq!(alerts[1].head.as_deref(), Some(other.as_str()));
    assert!(
        alerts
            .iter()
            .all(|n| n.body.contains("without a review request"))
    );
    assert!(!alerts[0].body.contains("private Ready text"));
    assert_eq!(
        fx.api
            .calls()
            .iter()
            .filter(|c| c.path.contains("pulls/7"))
            .count(),
        1
    );
}

#[tokio::test]
async fn prechecks_keep_the_first_review_window() {
    let Some(mut f) = Flow::new(&[]).await else {
        return;
    };
    f.settings
        .review_pools
        .get_mut("alpha")
        .unwrap()
        .review_window_minutes = 10;
    f.settings
        .gates
        .entry("alpha".into())
        .or_default()
        .small_lines = 0;
    let seq = f.ready("unit tests").await;
    let fx = f.fixture();
    let pass = async |stamp: &str| {
        fx.run(crate::routing::round_at(
            &fx.gh,
            &fx.s,
            &f.bus,
            &f.infos,
            hgl_ai_proto::parse_stamp(stamp).unwrap(),
        ))
        .await
        .unwrap();
    };
    pass("20261213T120000Z").await;
    let checkpoint = f.bus.state_get("coord.routing").await.unwrap().unwrap();
    let state: Value = serde_json::from_str(&checkpoint.value).unwrap();
    assert_eq!(state["sets"]["alpha"]["members"][0]["seq"], seq);
    assert!(state.get("waiting").is_none());
    pass("20261213T121000Z").await;
    pass("20261213T121100Z").await;
    assert_eq!(
        f.outputs(seq)
            .await
            .iter()
            .filter(|n| n.kind == Kind::Review)
            .count(),
        1
    );
}

#[tokio::test]
async fn a_sent_back_member_leaves_before_the_review_set_is_stamped() {
    let Some(mut f) = Flow::new(&[("PC-5", "mechanical", "active")]).await else {
        return;
    };
    f.settings
        .review_pools
        .get_mut("alpha")
        .unwrap()
        .review_window_minutes = 10;
    f.settings
        .gates
        .entry("alpha".into())
        .or_default()
        .small_lines = 0;
    let seq = f.ready("missing validation").await;
    let mut tree = f.bus.trees().await.unwrap().pop().unwrap();
    tree.task.issue = 981;
    tree.branch = Some("codex/981-other".into());
    tree.path = "tree-981".into();
    f.bus.tree_put(&tree).await.unwrap();
    let head = "c".repeat(40);
    let mut other = f.infos[0].clone();
    other.row.head.clone_from(&head);
    other.row.number = 8;
    other.branch = tree.branch.unwrap();
    f.infos.push(other);
    let mut note = f.ready_note(&head, "gpt-6.2-astra unit tests passed");
    note.issue = 981;
    note.body = note.body.replace("alpha#7", "alpha#8");
    let mut mirror = f.comments.pop().unwrap();
    mirror["body"] = json!(note.body);
    f.bus.send(&note).await.unwrap();
    let fx = f.fixture();
    fx.api.set(|r| {
        r.pull(8, &head).branch = Some("codex/981-other".into());
        r.issue(8).comments.push(mirror);
    });
    let pass = async |at| {
        fx.run(Box::pin(crate::routing::round_at(
            &fx.gh,
            &fx.s,
            &f.bus,
            &f.infos,
            hgl_ai_proto::parse_stamp(at).unwrap(),
        )))
        .await
        .unwrap();
    };
    pass("20261213T120000Z").await;
    let notes = f.outputs(seq).await;
    assert!(
        notes
            .iter()
            .any(|n| n.kind == Kind::Sendback && n.issue == 980),
        "{notes:?}"
    );
    assert!(!notes.iter().any(|n| n.kind == Kind::Review));
    pass("20261213T121000Z").await;
    pass("20261213T121100Z").await;
    let reviews: Vec<_> = f
        .outputs(seq)
        .await
        .into_iter()
        .filter(|n| n.kind == Kind::Review)
        .collect();
    assert_eq!(reviews.len(), 1, "{reviews:?}");
    assert_eq!(reviews[0].issue, 8);
    assert!(reviews[0].review.as_ref().unwrap().set.is_none());
}

#[tokio::test]
async fn watcher_rebuilds_consumed_hand_readys_and_retries_after_a_busy_lease() {
    use crate::routing::{Coordinator, ready::Wake};
    let Some(mut f) = Flow::new(&[]).await else {
        return;
    };
    f.settings.review_pools.clear();
    f.settings.coord_seat = f.settings.controller.clone();
    let mut note = f.ready_note(HEAD, "first");
    note.created_at = "20261213T120000Z".into();
    f.bus.send(&note).await.unwrap();
    note.created_at = "20261213T121400Z".into();
    note.body = "resend".into();
    let seq = f.bus.send(&note).await.unwrap().seq;
    f.bus
        .state_put(
            "coord.routing",
            &json!({"after":seq,"digest":[]}).to_string(),
        )
        .await
        .unwrap();
    f.comments.clear();
    f.comment("fleet", &format!("[codex] Approved at {}", "b".repeat(40)));
    let fx = f.fixture();
    let router = Coordinator::new(&fx.gh, &fx.s, &f.bus, &());
    let mut wake = Wake::default();
    let at = || hgl_ai_proto::parse_stamp("20261213T121500Z").unwrap();
    let batch = wake.next_at(&fx.s, &f.bus, at).await.unwrap();
    assert!(batch.seqs.is_empty());
    let lease = LandLock::acquire_named(&f.bus, "lock.coord.routing", "round", Duration::ZERO)
        .await
        .unwrap();
    let handled = fx.run(Box::pin(router.route_ready(&batch))).await.unwrap();
    assert!(!handled);
    assert!(fx.api.calls().is_empty());
    wake.finish(batch, handled, at().timestamp());
    lease.release().await;
    let retry = wake
        .next_at(&fx.s, &f.bus, || {
            hgl_ai_proto::parse_stamp("20261213T121600Z").unwrap()
        })
        .await
        .unwrap();
    assert_eq!(retry.repo, "alpha");
    // A scheduled pass also has to alert in this deployment, on the earlier
    // typed Ready despite the old approval and the resend.
    f.infos[0].note = Some(crate::bot::NoteState::Approved);
    fx.run(Box::pin(router.route_through(&f.infos, at(), seq)))
        .await
        .unwrap();
    let alerts = f.outputs(seq + 1).await;
    assert_eq!(alerts.len(), 1, "{alerts:?}");
    assert!(alerts[0].body.contains("manual review by controller"));
    assert!(fx.run(Box::pin(router.route_ready(&retry))).await.unwrap());
    assert_eq!(f.outputs(seq + 1).await, alerts);
}

#[tokio::test]
async fn a_direct_ready_without_a_pool_or_mirror_has_one_reasoned_alert() {
    let Some(mut f) = Flow::new(&[]).await else {
        return;
    };
    f.settings.review_pools.clear();
    let mut note = f.ready_note(HEAD, "private text");
    note.recipient = f.settings.controller.clone();
    note.created_at = "20261213T120000Z".into();
    let seq = f.bus.send(&note).await.unwrap().seq;
    f.comments.clear();
    let fx = f.fixture();
    for stamp in ["20261213T121500Z", "20261213T122500Z"] {
        fx.run(crate::routing::round_at(
            &fx.gh,
            &fx.s,
            &f.bus,
            &f.infos,
            hgl_ai_proto::parse_stamp(stamp).unwrap(),
        ))
        .await
        .unwrap();
    }
    let alerts = f.outputs(seq + 1).await;
    assert_eq!(alerts.len(), 1, "{alerts:?}");
    assert_eq!(alerts[0].issue, 7);
    assert_eq!(alerts[0].head.as_deref(), Some(HEAD));
    assert!(alerts[0].body.contains("no review pool"));
    assert!(!alerts[0].body.contains("private text"));
    let keys = f.bus.state_keys("coord.ready-stalled.").await.unwrap();
    assert_eq!(keys.len(), 1);
    // Model a restart between the alert publish and its durable marker.
    f.bus.state_del(&keys[0]).await.unwrap();
    // Only a later mirror remains visible to the watchdog. Its timestamp
    // must not change the durable identity of this head's alert.
    f.infos[0].note = Some(crate::bot::NoteState::Ready);
    f.infos[0].ready_cleared = Some("2026-12-13T12:01:00Z".into());
    f.infos[0].ready_at = Some("2026-12-13T12:02:00Z".into());
    fx.run(Box::pin(crate::routing::round_at(
        &fx.gh,
        &fx.s,
        &f.bus,
        &f.infos,
        hgl_ai_proto::parse_stamp("20261213T123000Z").unwrap(),
    )))
    .await
    .unwrap();
    assert_eq!(f.outputs(seq + 1).await, alerts);
    assert!(f.bus.state_exists(&keys[0]).await.unwrap());
    assert_eq!(
        f.bus
            .state_keys("coord.ready-stalled.")
            .await
            .unwrap()
            .len(),
        1
    );
}

#[tokio::test]
async fn watchdog_reports_a_parked_ready_without_a_bot_deadline() {
    let Some(mut f) = Flow::new(&[]).await else {
        return;
    };
    let seq = f.aged_ready(5, 60).await;
    let fx = f.fixture();
    f.run(&fx, &Pending).await.unwrap();
    let checkpoint = f.bus.state_get("coord.routing").await.unwrap().unwrap();
    let state: Value = serde_json::from_str(&checkpoint.value).unwrap();
    assert_eq!(state["waiting"][seq.to_string()], 7);
    f.run(&fx, &Pending).await.unwrap();
    let outputs = f.outputs(seq).await;
    assert_eq!(outputs.len(), 1);
    assert!(outputs[0].body.contains("without a review request"));
    assert!(outputs[0].body.contains("pre-check pending"));
}

#[tokio::test]
async fn watchdog_recognizes_sendback_of_a_ready_sent_before_its_github_comment() {
    let Some(mut f) = Flow::new(&[("PC-5", "mechanical", "active")]).await else {
        return;
    };
    let seq = f.aged_ready(120, 60).await;
    let fx = f.fixture();
    f.run(&fx, &()).await.unwrap();
    let outputs = f.outputs(seq).await;
    assert_eq!(outputs.len(), 1, "{outputs:?}");
    assert_eq!(outputs[0].kind, Kind::Sendback);
    assert_eq!(outputs[0].head.as_deref(), Some(HEAD));
    assert!(
        outputs[0].created_at.as_str()
            >= hgl_ai_proto::utc_stamp(
                crate::table::parse_time(f.infos[0].ready_at.as_deref().unwrap()).unwrap()
            )
            .as_str()
    );
    // The next pass can still see the old GitHub snapshot after a restart.
    f.run(&fx, &()).await.unwrap();
    assert_eq!(f.outputs(seq).await, outputs);
    assert_eq!(
        fx.api
            .calls()
            .iter()
            .filter(|c| c.method == Method::Post && c.path.ends_with("/comments"))
            .count(),
        1
    );
}

fn purge_routing_lease(url: &str) {
    let purged: Value = serde_json::from_str(&js_api(
        url,
        "$JS.API.STREAM.PURGE.KV_HGL_LOCKS",
        r#"{"filter":"$KV.HGL_LOCKS.lock.coord.routing"}"#,
    ))
    .unwrap();
    assert_eq!(purged["purged"], 1, "{purged}");
}

#[tokio::test]
async fn watchdog_stops_before_rechecks_if_routing_loses_the_lease_or_auth() {
    for first_read in [
        None,
        Some("HTTP 502"),
        Some("Bad credentials (HTTP 401): private response"),
    ] {
        let Some(mut f) = Flow::new(&[]).await else {
            return;
        };
        let note_age = if first_read.is_none() { 5 } else { 120 };
        let seq = f.aged_ready(note_age, 60).await;
        let fx = f.fixture();
        let trigger = if first_read.is_none() {
            "pulls/7/reviews"
        } else {
            "pulls/7"
        };
        let auth = first_read.is_some_and(|error| error.contains("401"));
        let url = f._hub.url.clone();
        let hook = if first_read.is_some() {
            fx.api
                .on(Method::Get, trigger, 2, Hook::Fail(Reply::new(429, "")));
            Hook::After(Box::new(move |_| {
                if !auth {
                    purge_routing_lease(&url);
                }
                Ok(Reply::new(if auth { 401 } else { 502 }, "private response"))
            }))
        } else {
            Hook::Before(Box::new(move || purge_routing_lease(&url)))
        };
        fx.api.on(Method::Get, trigger, 1, hook);
        let err = f.run(&fx, &()).await.unwrap_err();
        if auth {
            assert!(matches!(err, Error::Auth(_)), "{err}");
            assert!(!err.to_string().contains("private response"));
        } else {
            assert!(matches!(err, Error::LeaseLost(_)), "{err}");
        }
        let calls = fx.api.calls();
        assert!(calls.last().unwrap().path.ends_with(trigger), "{calls:?}");
        if first_read.is_some() {
            assert_eq!(calls.len(), 1, "{calls:?}");
        }
        assert!(f.outputs(seq).await.is_empty());
    }
}

#[tokio::test]
async fn watchdog_recheck_rate_limit_cannot_hide_a_lost_routing_lease() {
    let Some(mut f) = Flow::new(&[]).await else {
        return;
    };
    let seq = f.aged_ready(120, 60).await;
    f.bus
        .state_put(
            "coord.routing",
            &json!({"after": seq, "digest": []}).to_string(),
        )
        .await
        .unwrap();
    let url = f._hub.url.clone();
    let fx = f.fixture();
    fx.api.on(
        Method::Get,
        "pulls/7",
        1,
        Hook::After(Box::new(move |_| {
            purge_routing_lease(&url);
            Ok(Reply::new(429, ""))
        })),
    );
    let err = f.run(&fx, &()).await.unwrap_err();
    assert!(matches!(err, Error::LeaseLost(_)), "{err}");
    assert_eq!(fx.api.calls().len(), 1);
    assert!(f.outputs(seq).await.is_empty());
}

#[tokio::test]
async fn precheck_ledger_replays_once_and_counts_only_exact_authenticated_receipts() {
    let Some(mut f) = Flow::new(&[
        ("PC-5", "mechanical", "active"),
        ("PC-10", "judgement", "active"),
        ("PC-12", "judgement", "trial"),
        ("PC-13", "judgement", "trial"),
        ("PC-14", "judgement", "trial"),
    ])
    .await
    else {
        return;
    };
    let judge = Judge::default();
    let seq = f.ready("missing validation").await;
    let failed = f.lost_post();
    assert!(f.run(&failed, &judge).await.is_err());
    let checkpoint = f
        .bus
        .state_get("coord.routing")
        .await
        .unwrap()
        .unwrap()
        .value;
    f.comment("fleet", &post(&failed));
    let fx = f.fixture();
    f.run(&fx, &judge).await.unwrap();

    // Stop after publishing the sendback but before the observation or waiting
    // queue acknowledges it. Two coordinators resume the same Ready.
    let keys = f.bus.state_keys("precheck.ready.").await.unwrap();
    assert_eq!(keys.len(), 1);
    let entry = f.bus.state_get(&keys[0]).await.unwrap().unwrap();
    let mut observation: Value = serde_json::from_str(&entry.value).unwrap();
    observation["delivered"] = Value::Null;
    f.bus
        .state_update(&keys[0], &observation.to_string(), entry.revision)
        .await
        .unwrap();
    f.bus.state_put("coord.routing", &checkpoint).await.unwrap();
    let (a, b) = tokio::join!(f.run(&fx, &judge), f.run(&fx, &judge));
    a.unwrap();
    b.unwrap();
    assert_eq!(f.outputs(seq).await.len(), 1);
    let recovered = f.bus.state_get(&keys[0]).await.unwrap().unwrap();
    assert!(!serde_json::from_str::<Value>(&recovered.value).unwrap()["delivered"].is_null());

    f.ready(&format!(
        "gpt-6.2-astra unit tests passed\nPC-5 fixed in {HEAD}"
    ))
    .await;
    let fx = f.fixture();
    f.run(&fx, &judge).await.unwrap();
    f.comment("fleet", &post(&fx));
    let last = f
        .ready("gpt-6.2-astra unit tests passed\nPC-10 disputed: already tested")
        .await;
    let fx = f.fixture();
    f.run(&fx, &judge).await.unwrap();
    assert!(f.outputs(seq).await.iter().any(|n| n.kind == Kind::Review));

    let reviewer = Seat::new("r1").unwrap();
    for (sender, main, rule) in [
        (Seat::new("foreign").unwrap(), "a", "PC-13"),
        (reviewer.clone(), "b", "PC-13"),
        (reviewer.clone(), "a", "PC-12"),
    ] {
        let mut note = Note::new(
            sender, f.settings.coord_seat.clone(), Kind::Receipt,
            json!({
                "repo": "alpha", "pr": 7, "head": HEAD, "main": main.repeat(40),
                "reviewer": reviewer, "family": "claude", "model": "test", "verdict": "findings",
                "evidence": "review", "findings": [{"rule": rule}, {"rule": rule}, {"rule":"PC-99"}, {"rule":"PC-14"}],
                "disputes": {"PC-10": "false-positive", "PC-5": "upheld"}
            }).to_string(),
        );
        note.repo = Some("alpha".into());
        note.issue = 7;
        note.head = Some(HEAD.into());
        f.bus.send(&note).await.unwrap();
    }

    let ready_key = f
        .bus
        .state_keys("precheck.ready.")
        .await
        .unwrap()
        .into_iter()
        .find(|key| key.ends_with(&format!(".{last}")))
        .unwrap();
    let entry = f.bus.state_get(&ready_key).await.unwrap().unwrap();
    let mut observation: Value = serde_json::from_str(&entry.value).unwrap();
    let request: CheckRequest = serde_json::from_value(observation["request"].clone()).unwrap();
    observation.as_object_mut().unwrap().remove("checked");
    f.bus
        .state_update(&ready_key, &observation.to_string(), entry.revision)
        .await
        .unwrap();
    for (hex, seat, tokens, shadow, findings) in [
        (
            "a",
            "cheap",
            19,
            true,
            json!([
                {"rule": "PC-10", "file": "lib.rs", "line": 10},
                {"rule": "PC-12", "file": "lib.rs", "line": 12},
                {"rule": "PC-13", "file": "lib.rs", "line": 13}
            ]),
        ),
        ("b", "stale", 200, true, json!([])),
        (
            "c",
            "enforcing",
            9,
            false,
            json!([
                {"rule": "PC-10", "file": "lib.rs", "line": 10},
                {"rule": "PC-14", "file": "lib.rs", "line": 14},
                {"rule": "PC-99", "file": "lib.rs", "line": 99}
            ]),
        ),
        (
            "d",
            "second",
            4,
            true,
            json!([
                {"rule": "PC-12", "file": "lib.rs", "line": 12}
            ]),
        ),
    ] {
        let mut snapshot = request.clone();
        if hex == "b" {
            snapshot.ready_digest = "older Ready".into();
        }
        let key = format!("precheck.judgement.{}", hex.repeat(40));
        crate::review_record::index_judgement(
            &f.bus,
            &f.settings.full("alpha"),
            &snapshot,
            &key,
            shadow,
        )
        .await
        .unwrap();
        f.bus
            .state_create(
                &key,
                &json!({
                    "head": HEAD, "main": request.main, "rules_version": request.rules_version,
                    "ready_comment": request.ready_comment, "seat": seat, "model": "example-model",
                    "status": "complete", "tokens": {"input": tokens, "output": 1},
                    "findings": findings,
                })
                .to_string(),
            )
            .await
            .unwrap();
    }
    let fx = f.fixture();
    for (login, line) in [("testbot[bot]", 12), ("foreign", 13)] {
        fx.api.thread(7, login);
        fx.api.set(|r| {
            let c = &mut r.reviews.last_mut().unwrap().2;
            c["position"] = json!(line);
            c["path"] = json!("lib.rs");
            c["created_at"] = json!("2026-01-01T00:00:00Z");
        });
    }
    let mut merged = crate::landing::LandedMerge::for_test(HEAD, &"c".repeat(40));
    merged.merged_at = Some(chrono::Utc::now());
    merged.review_tier = Some(2);
    let lock = crate::lock::LandLock::acquire(&f.bus, "alpha", "test", Duration::ZERO)
        .await
        .unwrap();
    let line = f.landed_line(&fx, &merged, &lock).await;
    // Stop before appending the landing line, then retry the aggregation.
    let again = f.landed_line(&fx, &merged, &lock).await;
    assert_eq!(line, again);
    lock.release().await;
    f.bus.append_line(state::KEY_LANDED, &line).await.unwrap();
    let report: Value = serde_json::from_str(
        &crate::review_record::precheck_report(&f.bus, None, true)
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(report["rules"]["PC-5"]["fires"], 1);
    assert_eq!(report["rules"]["PC-5"]["catches"], 1);
    assert_eq!(report["rules"]["PC-10"]["fires"], 1);
    assert_eq!(report["rules"]["PC-10"]["catches"], 0);
    assert_eq!(report["rules"]["PC-10"]["false_positives"], 1);
    assert_eq!(report["rules"]["PC-12"]["fires"], 0);
    assert_eq!(report["rules"]["PC-12"]["catches"], 0);
    assert_eq!(report["rules"]["PC-12"]["misses"], 0);
    assert_eq!(report["rules"]["PC-13"]["fires"], 0);
    assert_eq!(report["rules"]["PC-13"]["misses"], 0);
    // A stored model run supplies a fire missing from the older Ready record.
    assert_eq!(report["rules"]["PC-14"]["fires"], 1);
    assert_eq!(report["rules"]["PC-14"]["catches"], 1);
    assert_eq!(report["rules"]["PC-14"]["misses"], 0);
    assert!(report["rules"].get("PC-99").is_none());
    assert_eq!(report["tiers"]["2"]["prs"], 1);
    assert_eq!(report["tiers"]["2"]["precheck_tokens"], 35);
    let model = &report["shadow"]["cheap (example-model)"];
    assert_eq!(report["shadow_prs"], 1);
    assert_eq!(model["bot_catches"], 1);
    assert_eq!(model["reviewer_catches"], 1);
    assert_eq!(model["unconfirmed"], 1);
    assert_eq!(model["false_positives"], 1);
    assert_eq!(report["shadow"]["second (example-model)"]["bot_catches"], 1);
    assert_eq!(report["shadow"].as_object().unwrap().len(), 2);
    let tomorrow = merged.merged_at.unwrap().date_naive().succ_opt();
    let filtered: Value = serde_json::from_str(
        &crate::review_record::precheck_report(&f.bus, tomorrow, true)
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(filtered["rules"]["PC-5"]["fires"], 0);
    assert_eq!(filtered["shadow_prs"], 0);
}

#[tokio::test]
async fn tier_one_controller_adjudication_survives_a_later_head() {
    let Some(mut f) = Flow::new(&[("PC-10", "judgement", "active")]).await else {
        return;
    };
    let judge = Judge::default();
    f.ready("gpt-6.2-astra unit tests passed").await;
    let fx = f.fixture();
    f.run(&fx, &judge).await.unwrap();
    f.comment("fleet", &post(&fx));

    let seq = f
        .ready("gpt-6.2-astra unit tests passed\nPC-10 disputed: covered")
        .await;
    f.run(&f.fixture(), &Pending).await.unwrap();
    let checkpoint = f
        .bus
        .state_get("coord.routing")
        .await
        .unwrap()
        .unwrap()
        .value;
    let mut host = f.bus.hosts().await.unwrap().pop().unwrap();
    host.seats.clear();
    f.bus.host_put(&host).await.unwrap();
    let fx = f.fixture();
    f.run(&fx, &judge).await.unwrap();
    f.bus.state_put("coord.routing", &checkpoint).await.unwrap();
    f.run(&fx, &judge).await.unwrap();
    let forwarded = f.outputs(seq).await;
    assert_eq!(forwarded.len(), 2);
    assert_eq!(forwarded[0].kind, Kind::Ready);
    assert_eq!(forwarded[0].recipient, f.settings.controller);
    assert!(forwarded[0].body.contains("Controller review required"));
    assert!(forwarded[0].body.contains("Disputed pre-check findings:"));
    let mut note = Note::new(
        f.settings.controller.clone(),
        f.settings.controller.clone(),
        Kind::Receipt,
        json!({
            "repo": "alpha", "pr": 7, "head": HEAD, "main": "a".repeat(40),
            "reviewer": f.settings.controller, "family": "claude", "model": "test",
            "verdict": "clean", "evidence": "tier 1", "disputes": {"PC-10": "upheld"}
        })
        .to_string(),
    );
    note.repo = Some("alpha".into());
    note.issue = 7;
    note.head = Some(HEAD.into());
    f.bus.send(&note).await.unwrap();

    let merged_head = "b".repeat(40);
    let mut merged = crate::landing::LandedMerge::for_test(&merged_head, &"c".repeat(40));
    merged.merged_at = Some(chrono::Utc::now());
    merged.review_tier = Some(1);
    let lock = crate::lock::LandLock::acquire(&f.bus, "alpha", "test", Duration::ZERO)
        .await
        .unwrap();
    let line = f.landed_line(&fx, &merged, &lock).await;
    lock.release().await;
    f.bus.append_line(state::KEY_LANDED, &line).await.unwrap();
    let report: Value = serde_json::from_str(
        &crate::review_record::precheck_report(&f.bus, None, true)
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(report["rules"]["PC-10"]["fires"], 1);
    assert_eq!(report["rules"]["PC-10"]["catches"], 1);
    assert_eq!(report["tiers"]["1"]["reviewer_rounds"], 0);
}

#[tokio::test]
async fn landing_recovers_only_the_expected_retained_precheck_delivery() {
    for mismatch in [None, Some("sender"), Some("recipient"), Some("issue")] {
        let Some(mut f) = Flow::new(&[("PC-5", "mechanical", "active")]).await else {
            return;
        };
        let seq = f.ready("missing validation").await;
        let failed = f.lost_post();
        assert!(f.run(&failed, &()).await.is_err());

        let mut sendback = Note::new(
            f.settings.coord_seat.clone(),
            Seat::new("w1").unwrap(),
            Kind::Sendback,
            post(&failed),
        );
        sendback.repo = Some("alpha".into());
        sendback.head = Some(HEAD.into());
        sendback.issue = 980;
        sendback.sendback_class = Some(hgl_ai_proto::SendbackClass::Precheck);
        match mismatch {
            Some("sender") => sendback.sender = Seat::new("foreign").unwrap(),
            Some("recipient") => sendback.recipient = Seat::new("w2").unwrap(),
            Some("issue") => sendback.issue = 7,
            _ => {}
        }
        f.bus
            .send_with_id(&sendback, &crate::routing::routed_id(seq))
            .await
            .unwrap();

        let mut merged = crate::landing::LandedMerge::for_test(HEAD, &"c".repeat(40));
        merged.merged_at = Some(chrono::Utc::now());
        let lock = crate::lock::LandLock::acquire(&f.bus, "alpha", "test", Duration::ZERO)
            .await
            .unwrap();
        let fx = f.fixture();
        let line = f.landed_line(&fx, &merged, &lock).await;
        lock.release().await;
        f.bus.append_line(state::KEY_LANDED, &line).await.unwrap();
        let report: Value = serde_json::from_str(
            &crate::review_record::precheck_report(&f.bus, None, true)
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(
            report["rules"]["PC-5"]["fires"],
            u64::from(mismatch.is_none()),
            "retained delivery mismatch: {mismatch:?}"
        );
    }
}
