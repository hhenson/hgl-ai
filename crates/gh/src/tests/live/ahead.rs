//! Scripted PRs, real commits and JetStream. The parked builder lets the test
//! choose which runs have started and when verdicts arrive.
use super::git_http::GitHttp;
use super::*;
use crate::builds::{
    VerdictState,
    ahead::{Queue, Report, Target},
};
use crate::forge::http::{Method, Reply};
use crate::testutil::forgejo::{Fixture, Hook};
use hgl_ai_build::store as runs;
use hgl_ai_proto::build::{BuildStatus, Summary, builder_inbox};

#[path = "ahead/coordinator.rs"]
mod coordinator;
#[path = "ahead/landing_tree.rs"]
mod landing_tree;

struct Rig {
    s: crate::Settings,
    git: GitHttp,
    r: GateRig,
    main: String,
    b: String,
    c: String,
}

impl Rig {
    async fn idle_builder(r: &GateRig) -> hgl_ai_proto::build::BuilderRecord {
        let mut builder = super::train::parked_builder(r).await;
        builder.busy = 0;
        builder.slots = 3;
        r.b.builder_put(&builder).await.unwrap();
        builder
    }

    async fn manual(live: bool) -> Self {
        let mut rig = Self::start(live).await;
        rig.s.gates.get_mut("demo").unwrap().ahead = false;
        rig
    }

    async fn start(live: bool) -> Self {
        let r = GateRig::start_with_slots(if live { 3 } else { 0 })
            .await
            .unwrap();
        if !live {
            Self::idle_builder(&r).await;
        }
        let mut s = settings();
        s.gates.entry("demo".into()).or_default().verdicts = vec![r.name.into()];
        let b = commit_on(&r.seed, "b", &r.m1, "b.txt", "b");
        let c = commit_on(&r.seed, "c", &r.m1, "c.txt", "c");
        // All three heads diverge from main, so even B needs a synthetic base.
        let main = commit_on(&r.seed, "main", &r.m1, "main.txt", "main");
        let git = GitHttp::start(r._tmp.path().join("origin.git")).await;
        Self {
            s,
            git,
            r,
            main,
            b,
            c,
        }
    }

    fn forge(&self, main: &str) -> Fixture {
        let mut fx = Fixture::with_clone_url("demo", &self.git.url);
        fx.s.gates.clone_from(&self.s.gates);
        fx.api.set(|r| {
            r.main = main.into();
            for (pr, head) in [(7, &self.r.head), (8, &self.b), (9, &self.c)] {
                r.pull(pr, head);
            }
        });
        fx
    }

    async fn poll(&self, queue: &mut Queue, fx: &Fixture, list: &str) -> crate::Result<Report> {
        let targets: Vec<Target> = list
            .split_whitespace()
            .map(|x| x.parse().unwrap())
            .collect();
        Box::pin(fx.run(async {
            let forge = crate::forge::for_repo(&fx.gh, &fx.s, "demo")?;
            queue
                .poll(
                    &forge,
                    &fx.s,
                    &self.r.b,
                    &controller_builds(),
                    "demo",
                    &targets,
                )
                .await
        }))
        .await
    }

    async fn ask(&self, list: &str) -> Report {
        self.poll(&mut Queue::default(), &self.forge(&self.main), list)
            .await
            .unwrap()
    }

    async fn gate(&self, main: &str, pr: u64) -> VerdictState {
        let fx = self.forge(main);
        Box::pin(fx.run(crate::builds::gate(
            &fx.gh,
            &fx.s,
            &self.r.b,
            &controller_builds(),
            "demo",
            pr,
            None,
        )))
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

#[tokio::test]
async fn the_gate_finds_each_projected_pass_after_real_merges_but_not_after_a_push() {
    let t = Rig::manual(false).await;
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
    let mut t = Rig::manual(false).await;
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
    let t = Rig::manual(false).await;
    for reason in ["head changed", "not open", "draft"] {
        let fx = t.forge(&t.main);
        let pushed = t.c.clone();
        fx.api.change_on_read("pulls/7", 2, move |r| match reason {
            "head changed" => r.pulls.get_mut(&7).unwrap().head = pushed,
            "not open" => r.issue(7).closed = true,
            "draft" => r.pulls.get_mut(&7).unwrap().draft = true,
            _ => unreachable!(),
        });
        let report = t
            .poll(&mut Queue::default(), &fx, &format!("7@{} 8", t.r.head))
            .await
            .unwrap();
        assert_eq!(report.stopped, Some(format!("demo #7: {reason}")));
        assert!(report.positions.is_empty());
    }
    assert!(t.jobs().await.is_empty());
    t.r.stop().await;
}

#[tokio::test]
async fn github_absence_uses_the_response_status_for_main_and_ahead_prs() {
    use crate::forge::Forge as _;

    let s = settings();
    for (status, stderr) in [
        (
            502,
            "gh: upstream rate limit (HTTP 404)\nBad Gateway (HTTP 502)",
        ),
        (404, "gh: upstream (HTTP 502)"),
    ] {
        let gh = entry_reads_gh(0, |gh| gh);
        let out = crate::exec::Output {
            ok: false,
            stdout: format!("HTTP/2.0 {status}\r\nContent-Type: application/json\r\n\r\n{{}}"),
            stderr: stderr.into(),
        };
        gh.rules
            .lock()
            .unwrap()
            .insert(0, ("--include -- ".into(), out, false));
        let forge = crate::forge::for_repo(&gh, &s, "demo").unwrap();
        let main = forge.main_head_if_present("demo").await;
        let pr = forge.fetch_pr("demo", 7).await.unwrap_err();
        assert_eq!(crate::land::queue::missing(&pr), status == 404, "{pr}");
        if status == 404 {
            assert_eq!(main.unwrap(), None);
        } else {
            assert!(
                matches!(
                    main,
                    Err(Error::Command {
                        http_status: Some(502),
                        ..
                    })
                ),
                "{main:?}"
            );
        }
    }
}

#[tokio::test]
async fn missing_pr_keeps_the_prefix_and_only_a_definitive_stop_replaces_the_queue() {
    let t = Rig::manual(false).await;
    t.ask("7 8 9").await;
    let jobs = t.jobs().await;
    let failed = t.forge(&t.main);
    failed.api.on(
        Method::Get,
        "pulls/123456",
        1,
        Hook::Fail(Reply::new(502, "Server Error")),
    );
    assert!(
        t.poll(&mut Queue::default(), &failed, "7 123456 9")
            .await
            .is_err()
    );
    for job in &jobs {
        assert_eq!(t.run(job).await.status, BuildStatus::Queued);
    }
    let missing = t.forge(&t.main);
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
    let t = Rig::manual(false).await;
    let mut waiting = Queue::default();
    let draft = t.forge(&t.main);
    draft.api.set(|r| r.pulls.get_mut(&8).unwrap().draft = true);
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
    let t = Rig::manual(false).await;
    t.ask("7").await;
    let job = t.jobs().await.pop().unwrap();
    let conflicting = commit_on(&t.r.seed, "other", &t.r.m1, "g.txt", "conflict");
    let fx = t.forge(&conflicting);
    let main = t.main.clone();
    fx.api
        .change_on_read("branches/main", 2, move |r| r.main = main);
    assert!(matches!(
        t.poll(&mut Queue::default(), &fx, "7").await,
        Err(Error::Locked(reason)) if reason.contains("main moved")
    ));
    assert_eq!(t.run(&job).await.status, BuildStatus::Queued);
    assert_eq!(t.jobs().await.len(), 1);
    t.r.stop().await;
}

#[tokio::test]
async fn repeated_and_concurrent_queues_share_dispatch_and_replacement_stops_only_obsolete_jobs() {
    let t = Rig::manual(false).await;
    let mut waiting = Queue::default();
    let fx = t.forge(&t.main);
    let (first, second) = tokio::join!(t.poll(&mut waiting, &fx, "7 8 9"), t.ask("7 8 9"));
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
        t.poll(&mut waiting, &fx, "7 8 9").await,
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
    let t = Rig::manual(false).await;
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
    let t = Rig::manual(false).await;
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
    let t = Rig::manual(false).await;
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
    let mut t = Rig::manual(false).await;
    let draft = t.forge(&t.main);
    draft.api.set(|r| r.pulls.get_mut(&7).unwrap().draft = true);
    let closed = t.forge(&t.main);
    closed.api.set(|r| r.issue(7).closed = true);
    for (fx, reason) in [(draft, "draft"), (closed, "not open")] {
        let report = t.poll(&mut Queue::default(), &fx, "7 8 9").await.unwrap();
        assert_eq!(report.stopped, Some(format!("demo #7: {reason}")));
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
    let t = Rig::manual(true).await;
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

/// The stream sequence that delivered `job` to the parked builder.
async fn gate_request(bus: &Bus, job: &BuildJob) -> u64 {
    let (notes, _) = bus
        .read_page(&[builder_inbox("parked").unwrap()], 1, 100)
        .await
        .unwrap();
    notes
        .into_iter()
        .find(|n| serde_json::from_str::<BuildJob>(&n.note.body).ok().as_ref() == Some(job))
        .unwrap()
        .seq
}

/// The builder's own publication: the verdict, then the completion that proves it.
pub(super) async fn publish(bus: &Bus, job: &BuildJob, run: &hgl_ai_proto::build::Summary) {
    let seq = gate_request(bus, job).await;
    assert!(
        runs::verdict_put_claimed(bus, job, run, None, seq)
            .await
            .unwrap()
    );
    assert!(runs::run_put_claimed(bus, run, job, seq).await.unwrap());
}
