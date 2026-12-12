//! Scripted PRs, real commits and JetStream. The parked builder lets the test
//! choose which runs have started and when verdicts arrive.
use super::*;
use crate::builds::{
    VerdictState,
    ahead::{Queue, Report, Target},
};
use hgl_ai_build::store as runs;
use hgl_ai_proto::build::{BuildStatus, Summary, builder_inbox};

#[path = "ahead/coordinator.rs"]
mod coordinator;

struct Rig {
    r: GateRig,
    s: crate::Settings,
    main: String,
    b: String,
    c: String,
}

impl Rig {
    async fn start(live: bool) -> Self {
        let r = GateRig::start_with_slots(if live { 3 } else { 0 })
            .await
            .unwrap();
        if !live {
            super::train::parked_builder(&r).await;
        }
        let mut s = settings();
        s.clone_url = r._tmp.path().join("origin.git").display().to_string();
        s.gates.entry("demo".into()).or_default().verdicts = vec![r.name.into()];
        let b = commit_on(&r.seed, "b", &r.m1, "b.txt", "b");
        let c = commit_on(&r.seed, "c", &r.m1, "c.txt", "c");
        // All three heads diverge from main, so even B needs a synthetic base.
        let main = commit_on(&r.seed, "main", &r.m1, "main.txt", "main");
        Self { r, s, main, b, c }
    }

    fn forge(&self, main: &str) -> FakeGh {
        let mut gh = FakeGh::default().on(
            "git/ref/heads/main",
            &serde_json::json!({"object":{"sha":main}}).to_string(),
        );
        for (pr, head) in [(7, &self.r.head), (8, &self.b), (9, &self.c)] {
            gh = gh.on(&format!("pulls/{pr}"), &pull(pr, head));
        }
        gh
    }

    async fn poll(&self, queue: &mut Queue, gh: &FakeGh, list: &str) -> crate::Result<Report> {
        let forge = crate::forge::for_repo(gh, &self.s, "demo")?;
        let targets: Vec<Target> = list
            .split_whitespace()
            .map(|x| x.parse().unwrap())
            .collect();
        Box::pin(queue.poll(
            &forge,
            &self.s,
            &self.r.b,
            &controller_builds(),
            "demo",
            &targets,
        ))
        .await
    }

    async fn ask(&self, list: &str) -> Report {
        self.poll(&mut Queue::default(), &self.forge(&self.main), list)
            .await
            .unwrap()
    }

    async fn gate(&self, main: &str, pr: u64) -> VerdictState {
        Box::pin(crate::builds::gate(
            &self.forge(main),
            &self.s,
            &self.r.b,
            &controller_builds(),
            "demo",
            pr,
            None,
        ))
        .await
        .unwrap()
        .2
        .remove(0)
        .1
    }

    async fn jobs(&self) -> Vec<BuildJob> {
        let inbox = builder_inbox("parked").unwrap();
        self.r
            .b
            .read_page(&[inbox], 1, 100)
            .await
            .unwrap()
            .0
            .into_iter()
            .filter(|i| i.note.kind == Kind::Build)
            .map(|i| serde_json::from_str(&i.note.body).unwrap())
            .collect()
    }

    async fn run(&self, job: &BuildJob) -> Summary {
        runs::run_get(&self.r.b, &job.id).await.unwrap().unwrap()
    }

    fn land(&self, base: &str, head: &str) -> String {
        git(&self.r.seed, &["checkout", "-B", "main", base]);
        git(&self.r.seed, &["merge", "--no-ff", "-m", "land", head]);
        git(&self.r.seed, &["push", "--force", "origin", "main"]);
        git(&self.r.seed, &["rev-parse", "HEAD"])
    }
}

fn pull(pr: u64, head: &str) -> String {
    fixture("pr-open.json")
        .replace(HEAD, head)
        .replace("\"number\": 7", &format!("\"number\": {pr}"))
}

#[tokio::test]
async fn the_gate_finds_each_projected_pass_after_real_merges_but_not_after_a_push() {
    let t = Rig::start(false).await;
    let report = t.ask(&format!("7@{} 8 9", t.r.head)).await;
    assert_eq!(report.stopped, None);
    let jobs = t.jobs().await;
    assert_eq!(jobs.len(), 3);
    assert_eq!(jobs[0].base.as_ref(), Some(&t.main));
    assert!(jobs[0].train_base.is_empty());
    assert_eq!(jobs[1].train_base, [&t.main, &t.r.head].map(String::clone));
    assert_eq!(
        jobs[2].train_base,
        [&t.main, &t.r.head, &t.b].map(String::clone)
    );
    for (job, pos) in jobs.iter().zip(&report.positions) {
        assert!(job.at_ready);
        assert_eq!(job.issue, pos.pr);
        assert_eq!(job.head, pos.head);
        assert_eq!(job.base.as_ref(), Some(&pos.base));
        let mut run = t.run(job).await;
        run.base_sha.clone_from(&job.base);
        run.status = BuildStatus::Pass;
        run.tree = Some(pos.tree.clone());
        runs::verdict_put(&t.r.b, job, &run, None).await.unwrap();
        runs::run_put(&t.r.b, &run).await.unwrap();
    }
    let a = t.land(&t.main, &t.r.head);
    assert_ne!(report.positions[1].base, a);
    assert!(matches!(t.gate(&a, 8).await, VerdictState::Pass(raw) if raw.contains(&jobs[1].id)));
    let b = t.land(&a, &t.b);
    assert!(matches!(t.gate(&b, 9).await, VerdictState::Pass(raw) if raw.contains(&jobs[2].id)));
    assert_eq!(t.jobs().await.len(), 3);
    let pushed = commit_on(&t.r.seed, "b", &t.b, "b.txt", "changed");
    let other = t.land(&a, &pushed);
    assert!(matches!(t.gate(&other, 9).await, VerdictState::Building(_)));
    assert_eq!(t.jobs().await.len(), 4);
    t.r.stop().await;
}

#[tokio::test]
async fn order_sensitive_merge_builds_the_landing_but_stops_its_follower() {
    let mut t = Rig::start(false).await;
    let seed = &t.r.seed;
    let attrs = commit_on(seed, "attrs", &t.r.m1, ".gitattributes", "u merge=union\n");
    let shared = commit_on(seed, "shared", &attrs, "u", "x\n");
    t.main = commit_on(seed, "main", &shared, "u", "x\nbase\n");
    t.r.head = commit_on(seed, "feature", &shared, "u", "x\nhead\n");
    let report = t.ask("7 8").await;
    assert_eq!(report.positions.len(), 1);
    assert!(
        report
            .stopped
            .unwrap()
            .contains("#8: projected base after #7")
    );
    assert_eq!(t.jobs().await.len(), 1);
    let a = t.land(&t.main, &t.r.head);
    assert_eq!(
        report.positions[0].tree,
        git(seed, &["rev-parse", &format!("{a}^{{tree}}")])
    );
    t.r.stop().await;
}

#[tokio::test]
async fn a_push_closure_or_draft_during_projection_invalidates_the_suffix() {
    let t = Rig::start(false).await;
    let original = pull(7, &t.r.head);
    for (second, reason) in [
        (pull(7, &t.c), "head changed"),
        (original.replace("\"open\"", "\"closed\""), "not open"),
        (
            original.replace("\"draft\": false", "\"draft\": true"),
            "draft",
        ),
    ] {
        let gh = FakeGh::default()
            .on(
                "git/ref/heads/main",
                &serde_json::json!({"object":{"sha":t.main}}).to_string(),
            )
            .once("pulls/7", &original)
            .on("pulls/7", &second)
            .on("pulls/8", &pull(8, &t.b));
        let report = t
            .poll(&mut Queue::default(), &gh, &format!("7@{} 8", t.r.head))
            .await
            .unwrap();
        assert_eq!(report.stopped, Some(format!("demo #7: {reason}")));
        assert!(report.positions.is_empty());
    }
    assert!(t.jobs().await.is_empty());
    t.r.stop().await;
}

#[tokio::test]
async fn missing_pr_keeps_the_prefix_and_only_a_definitive_stop_replaces_the_queue() {
    let t = Rig::start(false).await;
    t.ask("7 8 9").await;
    let jobs = t.jobs().await;
    let failed = t
        .forge(&t.main)
        .fail("pulls/123456", "gh: Server Error (HTTP 502)");
    assert!(
        t.poll(&mut Queue::default(), &failed, "7 123456 9")
            .await
            .is_err()
    );
    for job in &jobs {
        assert_eq!(t.run(job).await.status, BuildStatus::Queued);
    }
    let missing = t
        .forge(&t.main)
        .fail("pulls/123456", "gh: Not Found (HTTP 404)");
    let report = t
        .poll(&mut Queue::default(), &missing, "7 123456 9")
        .await
        .unwrap();
    assert_eq!(report.stopped.as_deref(), Some("demo #123456: not found"));
    assert_eq!(report.positions.len(), 1);
    assert_eq!(report.positions[0].pr, 7);
    assert_eq!(t.run(&jobs[0]).await.status, BuildStatus::Queued);
    for job in &jobs[1..] {
        assert_eq!(t.run(job).await.reason.as_deref(), Some(runs::CANCELLED));
    }
    assert_eq!(t.jobs().await.len(), 3);
    t.r.stop().await;
}

#[tokio::test]
async fn replacing_a_blocked_list_with_its_prefix_fences_the_old_waiter() {
    let t = Rig::start(false).await;
    let mut waiting = Queue::default();
    let draft = FakeGh::default()
        .on(
            "git/ref/heads/main",
            &serde_json::json!({"object":{"sha":t.main}}).to_string(),
        )
        .on("pulls/7", &pull(7, &t.r.head))
        .on(
            "pulls/8",
            &pull(8, &t.b).replace("\"draft\": false", "\"draft\": true"),
        );
    let first = t.poll(&mut waiting, &draft, "7 8").await.unwrap();
    assert_eq!(first.stopped.as_deref(), Some("demo #8: draft"));
    assert_eq!(first.positions.len(), 1);
    t.ask("7").await;
    // The pairs didn't change, but the newer caller dropped #8.
    assert!(matches!(
        t.poll(&mut waiting, &t.forge(&t.main), "7 8").await,
        Err(Error::Locked(_))
    ));
    assert_eq!(t.jobs().await.len(), 1);
    t.r.stop().await;
}

#[tokio::test]
async fn moved_main_preserves_the_queue_even_when_the_first_merge_conflicted() {
    let t = Rig::start(false).await;
    t.ask("7").await;
    let job = t.jobs().await.pop().unwrap();
    let conflicting = commit_on(&t.r.seed, "other", &t.r.m1, "g.txt", "conflict");
    let gh = FakeGh::default()
        .once(
            "git/ref/heads/main",
            &serde_json::json!({"object":{"sha":conflicting}}).to_string(),
        )
        .on(
            "git/ref/heads/main",
            &serde_json::json!({"object":{"sha":t.main}}).to_string(),
        )
        .on("pulls/7", &pull(7, &t.r.head));
    assert!(matches!(
        t.poll(&mut Queue::default(), &gh, "7").await,
        Err(Error::Locked(reason)) if reason.contains("main moved")
    ));
    assert_eq!(t.run(&job).await.status, BuildStatus::Queued);
    assert_eq!(t.jobs().await.len(), 1);
    t.r.stop().await;
}

#[tokio::test]
async fn repeated_and_concurrent_queues_share_dispatch_and_replacement_stops_only_obsolete_jobs() {
    let t = Rig::start(false).await;
    let mut waiting = Queue::default();
    let gh = t.forge(&t.main);
    let (first, second) = tokio::join!(t.poll(&mut waiting, &gh, "7 8 9"), t.ask("7 8 9"));
    assert_eq!(first.unwrap().positions.len(), 3);
    assert_eq!(second.positions.len(), 3);
    t.ask("7 8 9").await;
    let jobs = t.jobs().await;
    assert_eq!(jobs.len(), 3);
    assert!(t.ask("7 9").await.still_running.is_empty());
    assert_eq!(t.run(&jobs[0]).await.status, BuildStatus::Queued);
    for old in &jobs[1..] {
        let run = t.run(old).await;
        assert_eq!(run.status, BuildStatus::NotRun);
        assert_eq!(run.reason.as_deref(), Some(runs::CANCELLED));
    }
    assert!(matches!(
        t.poll(&mut waiting, &gh, "7 8 9").await,
        Err(Error::Locked(_))
    ));
    let now = t.jobs().await;
    assert_eq!(now.len(), 4);
    assert_eq!(now[3].issue, 9);
    assert_eq!(now[3].base, jobs[1].base);
    // A landing promotes a queued job and keeps ownership on replacement.
    assert!(matches!(
        t.gate(&t.main, 7).await,
        VerdictState::Building(_)
    ));
    let promoted = t.jobs().await.pop().unwrap();
    assert!(!promoted.at_ready);
    t.ask("9").await;
    assert_eq!(t.run(&promoted).await.status, BuildStatus::Queued);
    t.r.stop().await;
}

#[tokio::test]
async fn takeover_recovers_the_priority_of_a_delivery_published_during_the_ask() {
    let t = Rig::start(false).await;
    t.ask("7").await;
    let job = t.jobs().await.pop().unwrap();
    assert!(job.at_ready);
    let queued = t.run(&job).await;
    let bus = &t.r.b;
    let key = bus.state_keys("gate.build.").await.unwrap().remove(0);
    let entry = bus.state_get(&key).await.unwrap().unwrap();
    let mut d: serde_json::Value = serde_json::from_str(&entry.value).unwrap();
    d["sent"] = false.into();
    bus.state_put(&key, &d.to_string()).await.unwrap();
    // Reproduce the two observations in the race: no run at takeover,
    // then the original sender's retained job at dispatch recovery.
    bus.build_del(&hgl_ai_proto::build::run_key(&job.id))
        .await
        .unwrap();
    assert!(
        matches!(t.gate(&t.main, 7).await, VerdictState::Building(msg) if msg.contains(&job.id))
    );
    assert_eq!(t.jobs().await.len(), 1);
    runs::run_put(bus, &queued).await.unwrap();
    assert!(matches!(
        t.gate(&t.main, 7).await,
        VerdictState::Building(_)
    ));
    assert_eq!(t.run(&job).await.reason.as_deref(), Some(runs::CANCELLED));
    let jobs = t.jobs().await;
    assert_eq!(jobs.len(), 2);
    assert!(!jobs[1].at_ready);
    t.r.stop().await;
}

#[tokio::test]
async fn landing_promotes_a_running_ahead_job_requeued_after_takeover() {
    let t = Rig::start(false).await;
    t.ask("7").await;
    let job = t.jobs().await.pop().unwrap();
    assert!(job.at_ready);
    let (queued, revision) = runs::run_revision(&t.r.b, &job.id).await.unwrap().unwrap();
    let mut run = queued.clone();
    run.status = BuildStatus::Running;
    runs::run_put(&t.r.b, &run).await.unwrap();
    assert!(
        matches!(t.gate(&t.main, 7).await, VerdictState::Building(msg) if msg.contains(&job.id))
    );
    run.status = BuildStatus::Queued;
    run.reason = Some(runs::SHUTDOWN_REQUEUE.into());
    runs::run_put(&t.r.b, &run).await.unwrap();
    // A replacement paused after its ownership check must lose the CAS
    // even though the run is queued again with the same ID.
    assert!(matches!(
        runs::cancel_queued_revision(&t.r.b, queued, revision).await,
        Err(runs::StoreError::Bus(hgl_ai_bus::BusError::Conflict { .. }))
    ));
    // Only the landing may now cancel the requeued job.
    t.ask("8").await;
    assert_eq!(t.run(&job).await.status, BuildStatus::Queued);
    assert!(matches!(
        t.gate(&t.main, 7).await,
        VerdictState::Building(_)
    ));
    assert_eq!(t.run(&job).await.reason.as_deref(), Some(runs::CANCELLED));
    let jobs = t.jobs().await;
    assert_eq!(jobs.len(), 3);
    assert_eq!(jobs[2].issue, 7);
    assert!(!jobs[2].at_ready);
    t.r.stop().await;
}

#[tokio::test]
async fn replacement_names_each_obsolete_running_build_and_leaves_it_to_finish() {
    let t = Rig::start(false).await;
    t.ask("7 8 9").await;
    let jobs = t.jobs().await;
    for job in &jobs {
        let mut run = t.run(job).await;
        run.status = BuildStatus::Running;
        runs::run_put(&t.r.b, &run).await.unwrap();
    }
    let mut reported = t.ask("7 9").await.still_running;
    reported.sort();
    let mut expected = [jobs[1].id.clone(), jobs[2].id.clone()];
    expected.sort();
    assert_eq!(reported, expected);
    // A client that lost the response can recover both IDs after the write.
    let mut retry = t.ask("7 9").await.still_running;
    retry.sort();
    assert_eq!(retry, expected);
    for job in &jobs {
        assert_eq!(t.run(job).await.status, BuildStatus::Running);
    }
    // Reinstating the list attaches to both jobs still running.
    assert!(t.ask("7 8 9").await.still_running.is_empty());
    assert_eq!(t.jobs().await.len(), 4);
    t.r.stop().await;
}

#[tokio::test]
async fn stale_draft_closed_and_conflicting_positions_end_the_prefix() {
    let mut t = Rig::start(false).await;
    for (field, replacement) in [
        ("\"draft\": false", "\"draft\": true"),
        ("\"open\"", "\"closed\""),
    ] {
        let gh = FakeGh::default()
            .on(
                "git/ref/heads/main",
                &serde_json::json!({"object":{"sha":t.main}}).to_string(),
            )
            .on("pulls/7", &pull(7, &t.r.head).replace(field, replacement));
        let report = t.poll(&mut Queue::default(), &gh, "7 8 9").await.unwrap();
        assert!(report.stopped.unwrap().contains("#7"));
    }
    assert!(
        t.ask(&format!("7@{} 8", t.b))
            .await
            .stopped
            .unwrap()
            .contains("#7")
    );
    assert!(t.jobs().await.is_empty());
    t.b = commit_on(&t.r.seed, "b", &t.r.m1, "g.txt", "conflict");
    let report = t.ask("7 8 9").await;
    assert!(report.stopped.unwrap().contains("#8: merge conflict"));
    assert_eq!(t.jobs().await.len(), 1);
    t.r.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn live_builder_checks_the_synthetic_base_and_builds_the_projected_tree() {
    let t = Rig::start(true).await;
    let report = t.ask("7 8").await;
    let pos = &report.positions[1];
    let key =
        hgl_ai_proto::build::verdict_key("demo", 8, t.r.name, &t.b, &pos.base, t.r.rev().await);
    let run = tokio::time::timeout(Duration::from_secs(120), async {
        loop {
            if let Some(entry) = t.r.b.verdict_get(&key).await.unwrap() {
                let v = hgl_ai_proto::build::VerdictValue::parse(&entry.value).unwrap();
                let id = v.id.unwrap();
                let run = runs::run_get(&t.r.b, &id).await.unwrap().unwrap();
                if run.status.is_final() {
                    break run;
                }
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    })
    .await
    .unwrap();
    assert_eq!(run.status, BuildStatus::Pass, "{run:?}");
    assert_eq!(run.base_sha.as_ref(), Some(&pos.base));
    assert_eq!(run.tree.as_ref(), Some(&pos.tree));
    let main = t.land(&t.main, &t.r.head);
    assert!(matches!(t.gate(&main, 8).await, VerdictState::Pass(raw) if raw.contains(&run.id)));
    t.r.stop().await;
}
