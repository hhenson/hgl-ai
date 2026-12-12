use super::*;
use crate::builds::ahead::Coordinator;
use hgl_ai_proto::{Family, Verdict};
use serde_json::{Value, json};

impl Rig {
    fn queue_forge(&self, landed: bool) -> FakeGh {
        let mut gh = FakeGh::default()
            .on("git/ref/heads/main", &json!({"object":{"sha":self.main}}).to_string())
            .on("reviewThreads", r#"{"data":{"repository":{"pullRequest":{"reviewThreads":{"pageInfo":{"hasNextPage":false},"nodes":[]}}}}}"#);
        let mut open = Vec::new();
        for (pr, head) in [(9, &self.c), (8, &self.b), (7, &self.r.head)] {
            let mut p: Value = serde_json::from_str(&pull(pr, head)).unwrap();
            p["labels"] = json!([]);
            if landed && pr == 7 {
                p["merged"] = json!(true);
                p["state"] = json!("closed");
            } else {
                open.push(p.clone());
            }
            gh = gh.on(&format!("pulls/{pr}"), &p.to_string());
        }
        gh.on("pulls?state=open", &json!(open).to_string())
    }

    async fn review(&self, pr: u64, head: &str, verdict: Verdict) {
        let bus = &self.r.b;
        crate::authors::record(bus, "demo", pr, [pr], [Family::Gpt])
            .await
            .unwrap();
        let mut r = state::parse_receipt(&fixture("receipt.json")).unwrap();
        r.pr = pr;
        r.repo = "demo".into();
        r.main.clone_from(&self.main);
        r.head = head.to_owned();
        r.verdict = verdict;
        let mut n = Note::new(
            r.reviewer.clone(),
            self.s.controller.clone(),
            Kind::Receipt,
            serde_json::to_string(&r).unwrap(),
        );
        n.repo = Some(r.repo);
        n.head = Some(r.head);
        n.issue = pr;
        bus.send(&n).await.unwrap();
    }

    async fn reconcile(&self, coordinator: &mut Coordinator, landed: bool) -> crate::Result<()> {
        let gh = self.queue_forge(landed);
        let forge = crate::forge::for_repo(&gh, &self.s, "demo")?;
        Box::pin(coordinator.look(&forge, &self.s, &self.r.b, &self.s.coord_seat, "demo")).await
    }

    async fn snapshot(&self) -> Value {
        serde_json::from_str(
            &self
                .r
                .b
                .state_get("coord.ahead.demo")
                .await
                .unwrap()
                .unwrap()
                .value,
        )
        .unwrap()
    }

    async fn finish(&self, job: &BuildJob, tree: &Value, status: BuildStatus) {
        let mut run = self.run(job).await;
        run.status = status;
        run.base_sha.clone_from(&job.base);
        run.tree = Some(tree.as_str().unwrap().to_owned());
        runs::verdict_put(&self.r.b, job, &run, None).await.unwrap();
        runs::run_put(&self.r.b, &run).await.unwrap();
    }
}

#[tokio::test]
async fn clean_receipts_drive_replacements_and_a_landing_preserves_running_work() {
    let mut t = Rig::start(false).await;
    let mut coord = Coordinator::default();
    t.review(7, &t.r.head, Verdict::Clean).await;
    t.reconcile(&mut coord, false).await.unwrap();
    assert!(t.jobs().await.is_empty());
    t.review(8, &t.b, Verdict::Clean).await;
    let mut other = Coordinator::default();
    let (a, b) = tokio::join!(
        t.reconcile(&mut coord, false),
        t.reconcile(&mut other, false)
    );
    assert!(a.is_ok() || b.is_ok(), "{a:?} {b:?}");
    let jobs = t.jobs().await;
    assert_eq!(jobs.iter().map(|j| j.issue).collect::<Vec<_>>(), [7, 8]);
    let two = t.snapshot().await;
    t.review(9, &t.c, Verdict::Clean).await;
    t.reconcile(&mut coord, false).await.unwrap();
    let jobs = t.jobs().await;
    assert_eq!(jobs.len(), 3);
    assert_eq!(
        jobs[2].train_base,
        [&t.main, &t.r.head, &t.b].map(String::clone)
    );
    // Crash after dispatch, before recording completion. Then restart and
    // read the same retained receipts twice.
    t.r.b
        .state_put("coord.ahead.demo", &two.to_string())
        .await
        .unwrap();
    t.reconcile(&mut Coordinator::default(), false)
        .await
        .unwrap();
    t.reconcile(&mut coord, false).await.unwrap();
    assert_eq!(t.jobs().await.len(), 3);
    let three = t.snapshot().await;
    let mut run = t.run(&jobs[1]).await;
    run.status = BuildStatus::Running;
    runs::run_put(&t.r.b, &run).await.unwrap();
    t.main = t.land(&t.main, &t.r.head);
    t.reconcile(&mut coord, true).await.unwrap();
    assert_eq!(t.jobs().await.len(), 3);
    assert_eq!(t.run(&jobs[2]).await.status, BuildStatus::Queued);
    t.finish(&jobs[1], &three["trees"]["8"], BuildStatus::Pass)
        .await;
    assert!(matches!(t.gate(&t.main, 8).await, VerdictState::Pass(_)));
    t.review(8, &t.b, Verdict::Findings).await;
    t.reconcile(&mut coord, true).await.unwrap();
    let new = t.jobs().await;
    assert_eq!(new.len(), 4);
    assert_eq!(new[3].issue, 9);
    assert_eq!(new[3].base.as_ref(), Some(&t.main));
    assert!(new[3].train_base.is_empty());
    t.r.stop().await;
}

#[tokio::test]
async fn only_the_current_tree_can_fail_and_the_next_receipt_readmits_it() {
    let mut t = Rig::start(false).await;
    let mut coord = Coordinator::default();
    let author = Seat::new("w1").unwrap();
    let mut ready = Note::new(
        author.clone(),
        t.s.controller.clone(),
        Kind::Ready,
        "[codex] Ready",
    );
    ready.repo = Some("demo".into());
    ready.issue = 9;
    ready.head = Some(t.c.clone());
    t.r.b.send(&ready).await.unwrap();
    for (pr, head) in [(7, &t.r.head), (8, &t.b), (9, &t.c)] {
        t.review(pr, head, Verdict::Clean).await;
    }
    t.s.gates.get_mut("demo").unwrap().ahead = false;
    t.reconcile(&mut coord, false).await.unwrap();
    assert!(t.jobs().await.is_empty());
    assert!(t.r.b.state_get("coord.ahead.demo").await.unwrap().is_none());
    t.s.gates.get_mut("demo").unwrap().ahead = true;
    t.reconcile(&mut coord, false).await.unwrap();
    let first = t.snapshot().await;
    let jobs = t.jobs().await;
    let mut run = t.run(&jobs[2]).await;
    run.status = BuildStatus::Running;
    runs::run_put(&t.r.b, &run).await.unwrap();
    t.review(8, &t.b, Verdict::Findings).await;
    t.reconcile(&mut coord, false).await.unwrap();
    let second = t.snapshot().await;
    assert_ne!(first["trees"]["9"], second["trees"]["9"]);
    t.finish(&jobs[2], &first["trees"]["9"], BuildStatus::Fail)
        .await;
    t.reconcile(&mut coord, false).await.unwrap();
    assert_eq!(second, t.snapshot().await);
    let notes = || t.r.b.read_page(std::slice::from_ref(&author), 1, 10);
    assert!(notes().await.unwrap().0.is_empty());
    let jobs = t.jobs().await;
    assert_eq!(jobs.len(), 4);
    t.finish(&jobs[3], &second["trees"]["9"], BuildStatus::Fail)
        .await;
    t.reconcile(&mut coord, false).await.unwrap();
    t.reconcile(&mut Coordinator::default(), false)
        .await
        .unwrap();
    assert!(t.snapshot().await["trees"]["9"].is_null());
    let inbox = notes().await.unwrap().0;
    assert_eq!(inbox.len(), 1);
    assert!(inbox[0].note.body.contains(&jobs[3].id));
    t.review(9, &t.c, Verdict::Clean).await;
    t.reconcile(&mut coord, false).await.unwrap();
    assert_eq!(t.snapshot().await["trees"], second["trees"]);
    assert_eq!(notes().await.unwrap().0.len(), 1);
    t.r.stop().await;
}

#[tokio::test]
async fn land_citations_require_the_live_merge_tree_and_accept_a_projected_base() {
    use crate::land::citations::verify;

    let mut t = Rig::start(false).await;
    let report = t.ask("7 8").await;
    let jobs = t.jobs().await;
    let pos = &report.positions[1];
    let mut run = t.run(&jobs[1]).await;
    run.status = BuildStatus::Pass;
    run.base_sha = Some(pos.base.clone());
    run.tree = Some(pos.tree.clone());
    let bus = &t.r.b;
    runs::run_put(bus, &run).await.unwrap();
    let good = run.id.clone();
    let head_only = git(&t.r.seed, &["rev-parse", &format!("{}^{{tree}}", t.b)]);
    run.id = "20261212-100000-2333a1".into();
    run.tree = Some(head_only.clone());
    run.base_sha = None;
    runs::run_put(bus, &run).await.unwrap();
    let older = git(&t.r.seed, &["merge-tree", "--write-tree", &t.main, &t.b]);
    run.id = "20261212-100000-02e064".into();
    run.tree = Some(older.clone());
    run.base_sha = Some(t.main.clone());
    runs::run_put(bus, &run).await.unwrap();

    t.main = t.land(&t.main, &t.r.head);
    assert_ne!(t.main, pos.base);
    let gh = t.queue_forge(true);
    let forge = crate::forge::for_repo(&gh, &t.s, "demo").unwrap();
    let ids = [good.clone(), "2333a1".into(), run.id.clone()]
        .into_iter()
        .collect();
    let err = verify(&forge, &t.s, bus, "demo", 8, &t.b, &ids)
        .await
        .unwrap_err()
        .to_string();
    for expected in [&pos.tree, &head_only, &older, "2333a1", "02e064"] {
        assert!(err.contains(expected), "{err}");
    }
    assert!(!err.contains(&good));
    let ids = [good].into_iter().collect();
    let verified = verify(&forge, &t.s, bus, "demo", 8, &t.b, &ids)
        .await
        .unwrap();
    assert_eq!(verified.tree, pos.tree);
    assert!(verified.text().contains(&format!("base_sha {}", pos.base)));
    let moved = FakeGh::default()
        .once(
            "git/ref/heads/main",
            &json!({"object":{"sha":t.main}}).to_string(),
        )
        .on(
            "git/ref/heads/main",
            &json!({"object":{"sha":t.c}}).to_string(),
        )
        .on(
            "pulls/8",
            &pull(8, &t.b).replace("\"number\": 8", "\"labels\": [], \"number\": 8"),
        );
    let moved = crate::forge::for_repo(&moved, &t.s, "demo").unwrap();
    assert!(
        verify(&moved, &t.s, bus, "demo", 8, &t.b, &ids)
            .await
            .unwrap_err()
            .to_string()
            .contains("main moved")
    );
    t.r.stop().await;
}
