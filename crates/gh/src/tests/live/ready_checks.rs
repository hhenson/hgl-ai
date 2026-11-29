use super::*;
use crate::Settings;
use crate::exec::Gh;
use crate::routing::{CheckRequest, Judgement, JudgementResult};
use crate::table::PrInfo;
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
                manual: false,
            },
        );
        register_pr_author(&bus, "alpha").await;
        let host=serde_json::from_value(json!({"host":"test","seats":[{"seat":"r1","role":"reviewer","runtime":"claude","family":"claude","model":"test"}],"memcap_gb":16,"work_root_free_gb":32,"updated_at":hgl_ai_proto::utc_now_stamp()})).unwrap();
        bus.host_put(&host).await.unwrap();
        let rules: Vec<_> = rules.iter().map(|(id,kind,status)|json!({"id":id,"kind":kind,"status":status,"catches":"x","check":"x","ask":"x","example":"x","sources":["x"],"applies":["*"]})).collect();
        bus.precheck_rules_set(&json!({"reason":"test","rules":rules}).to_string(), 0)
            .await
            .unwrap();
        let infos=crate::table::parse_batch(&json!({"data":{"rateLimit":{"remaining":1000},"r0":{"pullRequests":{"nodes":[{"number":7,"headRefOid":HEAD,"headRefName":"codex/980-format-patterns","baseRefName":"main"}]}}}}),&s.repos,&s.review_bot,&s.note_authors,&s.owner,"").unwrap().0;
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
        let body = format!("[codex] (w1) Ready: alpha#7 at {HEAD}\n{body}");
        self.comment("fleet", &body);
        let mut note = Note::new(
            Seat::new("w1").unwrap(),
            self.settings.coord_seat.clone(),
            Kind::Ready,
            body,
        );
        note.repo = Some("alpha".into());
        note.issue = 980;
        note.head = Some(HEAD.into());
        self.bus.send(&note).await.unwrap().seq
    }
    fn gh(&self, base: FakeGh) -> FakeGh {
        base.on(
            "issues/7/comments?per_page",
            &json!(self.comments).to_string(),
        )
        .on("pulls/7/reviews", "[]")
        .on(
            "git/ref/heads/main",
            &json!({"object":{"sha":"a".repeat(40)}}).to_string(),
        )
        .on("pulls/7", &fixture("pr-open.json"))
    }
    async fn run(&self, gh: &FakeGh, judge: &impl Judgement) -> crate::Result<()> {
        crate::routing::round_with(gh, &self.settings, &self.bus, &self.infos, judge).await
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
struct Judge(AtomicUsize);
impl Judgement for Judge {
    async fn check(
        &self,
        _: &impl Gh,
        _: &Bus,
        _: &Settings,
        _: CheckRequest,
    ) -> crate::Result<JudgementResult> {
        self.0.fetch_add(1, Ordering::Relaxed);
        Ok(JudgementResult::Finished(
            [
                ("PC-10".into(), "missing restart test".into()),
                ("PC-11".into(), "trial only".into()),
            ]
            .into(),
        ))
    }
}
fn post(gh: &FakeGh) -> String {
    let inputs = gh.inputs.lock().unwrap();
    assert_eq!(inputs.len(), 1);
    serde_json::from_str::<Value>(&inputs[0].1).unwrap()["body"]
        .as_str()
        .unwrap()
        .into()
}

#[tokio::test]
async fn mechanical_lost_post_race_replay_and_two_round_limit() {
    let Some(mut f) = Flow::new(&[("PC-5", "mechanical", "active")]).await else {
        return;
    };
    let judge = Judge::default();
    let seq = f.ready("missing validation").await;
    let gh = f.gh(FakeGh::default().fail("-X POST", "lost response"));
    assert!(f.run(&gh, &judge).await.is_err());
    assert_eq!(judge.0.load(Ordering::Relaxed), 0);
    assert!(!gh.calls().iter().any(|c| c.contains("/reviews")));
    let body = post(&gh);
    assert!(body.contains("PC-5"));
    let checkpoint = f
        .bus
        .state_get("coord.routing")
        .await
        .unwrap()
        .unwrap()
        .value;
    f.comment("foreign", &body);
    let retry = f.gh(FakeGh::default().fail("-X POST", "lost response"));
    assert!(f.run(&retry, &judge).await.is_err());
    assert_eq!(
        post(&retry),
        body,
        "foreign marker cannot acknowledge the POST"
    );
    f.comment("fleet", &body);
    let recovered = f.gh(FakeGh::default());
    let (a, b) = tokio::join!(f.run(&recovered, &judge), f.run(&recovered, &judge));
    a.unwrap();
    b.unwrap();
    // The publish succeeded but its cursor update was lost.
    f.bus.state_put("coord.routing", &checkpoint).await.unwrap();
    f.run(&recovered, &judge).await.unwrap();
    assert!(recovered.inputs.lock().unwrap().is_empty());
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
    let second = f.gh(FakeGh::default().on("-X POST", "{}"));
    f.run(&second, &judge).await.unwrap();
    f.comment("fleet", &post(&second));
    f.ready("gpt-6.2-astra unit tests passed\nPC-5 disputed: still disagree")
        .await;
    let capped = f.gh(FakeGh::default());
    f.run(&capped, &judge).await.unwrap();
    let notes = f.outputs(seq).await;
    assert_eq!(notes.iter().filter(|n| n.kind == Kind::Sendback).count(), 2);
    let review = notes.iter().find(|n| n.kind == Kind::Review).unwrap();
    assert!(review.body.contains("PC-5") && review.body.contains("pending"));
    assert!(capped.inputs.lock().unwrap().is_empty());

    // Independent review findings still get the ordinary first review sendback.
    let r = hgl_ai_proto::ReviewReceipt {
        repo: "alpha".into(),
        pr: 7,
        head: HEAD.into(),
        main: "a".repeat(40),
        reviewer: Seat::new("r1").unwrap(),
        family: hgl_ai_proto::Family::Claude,
        model: "test".into(),
        verdict: hgl_ai_proto::Verdict::Findings,
        evidence: "separate review finding".into(),
        limitations: "unit".into(),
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
    let normal = f.gh(FakeGh::default().on("-X POST", "{}"));
    f.run(&normal, &judge).await.unwrap();
    assert!(post(&normal).contains("separate review finding"));
}

#[tokio::test]
async fn pending_bot_survives_restart_then_routes_with_dispute() {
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
    f.comment("foreign",&format!("codex-review-state:v1 {{\"first\":{{\"commit_sha\":\"{HEAD}\",\"has_any_findings\":false}}}}"));
    let waiting = f.gh(FakeGh::default());
    f.run(&waiting, &judge).await.unwrap();
    f.run(&waiting, &judge).await.unwrap();
    assert_eq!(judge.0.load(Ordering::Relaxed), 1);
    assert!(f.outputs(seq).await.is_empty());

    f.comment("testbot",&format!("codex-review-state:v1 {{\"first\":{{\"commit_sha\":\"{HEAD}\",\"has_any_findings\":false}}}}"));
    let gh = f.gh(FakeGh::default().on("-X POST", "{}"));
    f.run(&gh, &judge).await.unwrap();
    let body = post(&gh);
    assert!(body.contains("PC-10") && !body.contains("PC-11"));
    f.comment("fleet", &body);
    f.ready("unit tests\nPC-10 disputed: the old code covers this")
        .await;
    f.comment(
        "foreign",
        &format!("[codex] Ready: alpha#7 at {HEAD}\nPC-10 disputed: foreign text"),
    );
    f.run(&f.gh(FakeGh::default()), &judge).await.unwrap();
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
async fn pending_ready_rechecks_head_and_current_implementor_before_delivery() {
    for moved_head in [true, false] {
        let Some(mut f) = Flow::new(&[]).await else {
            return;
        };
        let seq = f.ready("unit").await;
        f.run(&f.gh(FakeGh::default()), &()).await.unwrap();
        let mut gh = FakeGh::default();
        if moved_head {
            gh = gh.on(
                "pulls/7",
                &fixture("pr-open.json").replace(HEAD, &"b".repeat(40)),
            );
        } else {
            let mut tree = f.bus.trees().await.unwrap().pop().unwrap();
            tree.seat = Seat::new("w2").unwrap();
            tree.handoff_seq = Some(seq + 1);
            f.bus.tree_put(&tree).await.unwrap();
        }
        f.comment("testbot", "reached your Codex usage limits");
        let gh = f.gh(gh);
        f.run(&gh, &()).await.unwrap();
        assert!(f.outputs(seq).await.is_empty());
        assert!(gh.inputs.lock().unwrap().is_empty());
    }
}

#[tokio::test]
async fn bot_limit_and_configured_deadline_route_without_a_clean_round() {
    for limit in [true, false] {
        let Some(mut f) = Flow::new(&[]).await else {
            return;
        };
        let seq = f.ready("unit").await;
        if limit {
            f.comment("testbot", "reached your Codex usage limits");
        } else {
            f.settings.precheck_bot_wait = Duration::ZERO;
        }
        f.run(&f.gh(FakeGh::default()), &()).await.unwrap();
        let sent = f.outputs(seq).await;
        assert_eq!(sent[0].kind, Kind::Review);
        assert!(
            sent[0]
                .body
                .contains(if limit { "quota limit" } else { "pending" })
        );
    }
}

#[tokio::test]
async fn only_foreign_ready_fails_pc1_without_echoing_its_text() {
    let Some(mut f) = Flow::new(&[("PC-1", "mechanical", "active")]).await else {
        return;
    };
    let seq = f.ready("unit tests").await;
    f.comments[0]["user"]["login"] = json!("outsider");
    let secret = format!("ghp_{}", "K".repeat(30));
    f.comments[0]["body"] = json!(format!("[codex] Ready: alpha#7 at {HEAD}\n{secret}"));
    let gh = f.gh(FakeGh::default().on("-X POST", "{}"));
    f.run(&gh, &()).await.unwrap();
    assert!(post(&gh).contains("PC-1"));
    assert!(!post(&gh).contains(&secret));
    let sent = f.outputs(seq).await;
    assert_eq!(sent.len(), 1);
    assert!(!sent[0].body.contains(&secret));
}

#[tokio::test]
async fn bot_and_active_findings_share_one_comment_without_a_bot_rule() {
    let Some(mut f) = Flow::new(&[
        ("PC-10", "judgement", "active"),
        ("PC-11", "judgement", "trial"),
    ])
    .await
    else {
        return;
    };
    let seq = f.ready("unit tests").await;
    let gh = f.gh(FakeGh::default().on("-X POST", "{}").on(
        "pulls/7/reviews",
        &json!([{"user":{"login":"testbot[bot]"},"commit_id":HEAD,"state":"COMMENTED"}])
            .to_string(),
    ));
    f.run(&gh, &Judge::default()).await.unwrap();
    let posted = post(&gh);
    assert!(posted.contains("PC-10") && posted.contains("bot findings in the PR review threads"));
    assert!(!posted.contains("- BOT") && !posted.contains("PC-11"));
    assert_eq!(f.outputs(seq).await.len(), 1);
}

#[tokio::test]
async fn parked_ready_allows_other_notes_and_requires_the_current_signer() {
    let Some(mut f) = Flow::new(&[]).await else {
        return;
    };
    let seq = f.ready("unit").await;
    f.run(&f.gh(FakeGh::default()), &()).await.unwrap();
    let other = Note::new(
        Seat::new("w2").unwrap(),
        f.settings.coord_seat.clone(),
        Kind::Note,
        "unrelated",
    );
    f.bus.send(&other).await.unwrap();
    f.run(&f.gh(FakeGh::default()), &()).await.unwrap();
    let outputs = f.outputs(seq).await;
    assert_eq!(outputs.len(), 1);
    assert_eq!(outputs[0].body.trim(), "unrelated");

    f.comments[0]["body"] = json!(format!("[codex] (w2) Ready: alpha#7 at {HEAD}"));
    f.comment("testbot", "reached your Codex usage limits");
    f.run(&f.gh(FakeGh::default()), &()).await.unwrap();
    assert_eq!(f.outputs(seq).await.len(), 1);
}
