//! The per-repository landing stack (hgl-ai#2617): one gate per car on main
//! plus every car ahead of it, landing in order without a re-gate.
use super::*;

impl Rig {
    /// The forge after `prs` landed, in order, onto the rig's current main.
    fn merged_forge(&self, prs: &[u64]) -> Fixture {
        let fx = self.forge(&self.main);
        for pr in prs {
            fx.api.state().pulls.get_mut(pr).unwrap().merged = Some(self.main.clone());
        }
        fx
    }

    async fn roomy_builder(&self) {
        let mut builder = Self::idle_builder(&self.r).await;
        builder.slots = 8;
        self.r.b.builder_put(&builder).await.unwrap();
    }

    async fn running(&self, job: &BuildJob, seq: u64) {
        let mut run = self.run(job).await;
        run.status = BuildStatus::Running;
        assert!(
            runs::run_put_claimed(&self.r.b, &run, job, seq)
                .await
                .unwrap()
        );
    }
}

impl Rig {
    /// The dispatch key whose current attempt is `job`.
    async fn pair_of(&self, job: &BuildJob) -> String {
        for key in self.r.b.state_keys("gate.build.").await.unwrap() {
            let value = self.r.b.state_get(&key).await.unwrap().unwrap().value;
            let d: Value = serde_json::from_str(&value).unwrap();
            if d["asked"]["id"] == job.id.as_str() {
                return key;
            }
        }
        panic!("no dispatch for {}", job.id)
    }

    async fn adopt(&self, main: &str) -> VerdictState {
        self.adopt_result(main).await.unwrap()
    }

    /// A landing on the old main asks for #7's pair and adopts its job.
    /// Like a real landing it reads the forge, so it can restore a retirement.
    async fn adopt_result(&self, main: &str) -> crate::Result<VerdictState> {
        let fx = self.queue_forge(false);
        let builds = controller_builds();
        fx.run(async {
            let forge = crate::forge::for_repo(&fx.gh, &fx.s, "demo").unwrap();
            crate::builds::verdict_state_checked(
                Some(&self.r.b),
                crate::builds::Requests::Landing(Some(&builds)),
                None,
                Some(&forge),
                "demo",
                7,
                self.r.name,
                &self.r.head,
                main,
            )
            .await
        })
        .await
    }

    /// Three ordered clean cars with running gates, then main moves under them.
    async fn running_stack(&mut self) -> (Vec<BuildJob>, String) {
        self.r
            .b
            .state_put("train.order.demo", "7 8 9")
            .await
            .unwrap();
        for (pr, head) in [(7, &self.r.head), (8, &self.b), (9, &self.c)] {
            self.review(pr, head, Verdict::Clean).await;
        }
        self.reconcile(&mut Coordinator::default(), false)
            .await
            .unwrap();
        let jobs = self.jobs().await;
        for (seq, job) in jobs.iter().enumerate() {
            self.running(job, seq as u64 + 1).await;
        }
        let old = self.main.clone();
        self.main = commit_on(&self.r.seed, "main", &self.main, "other.txt", "other");
        (jobs, old)
    }
}

fn bases(jobs: &[BuildJob]) -> Vec<(u64, Vec<String>)> {
    jobs.iter()
        .map(|j| (j.issue, j.train_base.clone()))
        .collect()
}

#[tokio::test]
async fn clean_prs_gate_once_each_on_their_stacked_base_and_land_in_order() {
    let mut t = Rig::start(false).await;
    let mut coord = Coordinator::default();
    t.r.b.state_put("train.order.demo", "7 8 9").await.unwrap();
    for (pr, head) in [(7, &t.r.head), (8, &t.b), (9, &t.c)] {
        t.review(pr, head, Verdict::Clean).await;
    }
    t.reconcile(&mut coord, false).await.unwrap();
    let jobs = t.jobs().await;
    let (a, b) = (t.r.head.clone(), t.b.clone());
    assert_eq!(
        bases(&jobs),
        [
            (7, vec![]),
            (8, vec![t.main.clone(), a.clone()]),
            (9, vec![t.main.clone(), a.clone(), b.clone()]),
        ]
    );
    let snapshot = t.snapshot().await;
    for (i, job) in jobs.iter().enumerate() {
        t.finish(job, &snapshot["positions"][i]["tree"], BuildStatus::Pass)
            .await;
    }
    // Repeated looks on an unchanged stack ask for nothing.
    t.reconcile(&mut coord, false).await.unwrap();
    assert_eq!(t.jobs().await.len(), 3);
    // Each landing gates the next car on its tested tree: no re-gate.
    t.main = t.land(&t.main, &a);
    t.look(&mut coord, &t.merged_forge(&[7])).await.unwrap();
    assert_eq!(t.jobs().await.len(), 3);
    assert!(
        matches!(t.gate(&t.main, 8).await, VerdictState::Pass(raw) if raw.contains(&jobs[1].id))
    );
    t.main = t.land(&t.main, &b);
    t.look(&mut coord, &t.merged_forge(&[7, 8])).await.unwrap();
    assert_eq!(t.jobs().await.len(), 3);
    assert!(
        matches!(t.gate(&t.main, 9).await, VerdictState::Pass(raw) if raw.contains(&jobs[2].id))
    );
    t.r.stop().await;
}

#[tokio::test]
async fn a_push_to_one_car_regates_only_that_car_and_those_behind_it() {
    let mut t = Rig::start(false).await;
    t.roomy_builder().await;
    let mut coord = Coordinator::default();
    t.r.b.state_put("train.order.demo", "7 8 9").await.unwrap();
    for (pr, head) in [(7, &t.r.head), (8, &t.b), (9, &t.c)] {
        t.review(pr, head, Verdict::Clean).await;
    }
    t.reconcile(&mut coord, false).await.unwrap();
    let first = t.jobs().await;
    assert_eq!(first.len(), 3);
    t.b = commit_on(&t.r.seed, "b", &t.b, "b2.txt", "pushed");
    t.review(8, &t.b, Verdict::Clean).await;
    t.reconcile(&mut coord, false).await.unwrap();
    let jobs = t.jobs().await;
    let a = t.r.head.clone();
    assert_eq!(
        bases(&jobs[3..]),
        [
            (8, vec![t.main.clone(), a.clone()]),
            (9, vec![t.main.clone(), a, t.b.clone()]),
        ]
    );
    // The car ahead keeps its build; the replaced ones are retired.
    assert_eq!(t.run(&first[0]).await.status, BuildStatus::Queued);
    for job in &first[1..] {
        assert_eq!(t.run(job).await.reason.as_deref(), Some(runs::SUPERSEDED));
    }
    t.r.stop().await;
}

#[tokio::test]
async fn a_car_ejected_at_a_gate_failure_rejoins_after_a_fresh_pass_on_main() {
    let t = Rig::start(false).await;
    let mut coord = Coordinator::default();
    t.review(7, &t.r.head, Verdict::Clean).await;
    t.review(8, &t.b, Verdict::Clean).await;
    t.reconcile(&mut coord, false).await.unwrap();
    let old = t.snapshot().await;
    let jobs = t.jobs().await;
    t.finish(&jobs[1], &old["positions"][1]["tree"], BuildStatus::Fail)
        .await;
    t.reconcile(&mut coord, false).await.unwrap();
    assert_eq!(t.snapshot().await["targets"], json!([old["targets"][0]]));
    // The car ahead leaves. The ejected car stays out until it passes.
    t.review(7, &t.r.head, Verdict::Findings).await;
    t.reconcile(&mut coord, false).await.unwrap();
    assert_eq!(t.snapshot().await["targets"], json!([]));
    // A fresh pass on main alone readmits it without another receipt.
    let tree = git(&t.r.seed, &["merge-tree", "--write-tree", &t.main, &t.b]);
    t.pass(8, t.r.name, &t.b, &t.main, &tree).await;
    t.reconcile(&mut coord, false).await.unwrap();
    let back = t.snapshot().await;
    assert_eq!(back["targets"], json!([old["targets"][1]]));
    assert_eq!(back["positions"][0]["tree"], tree);
    assert!(back["failed"]["8"]["readmitted"].as_bool().unwrap());
    t.r.stop().await;
}

#[tokio::test]
async fn the_controllers_order_supplies_members_without_receipts() {
    let t = Rig::start(false).await;
    let mut coord = Coordinator::default();
    for pr in [7, 8, 9] {
        crate::authors::record(&t.r.b, "demo", pr, [pr], [Family::Kimi])
            .await
            .unwrap();
    }
    // Nothing is reviewed and nothing is ordered: no queue.
    t.reconcile(&mut coord, false).await.unwrap();
    assert!(t.jobs().await.is_empty());
    t.r.b.state_put("train.order.demo", "8 7").await.unwrap();
    t.reconcile(&mut coord, false).await.unwrap();
    let jobs = t.jobs().await;
    assert_eq!(
        bases(&jobs),
        [(8, vec![]), (7, vec![t.main.clone(), t.b.clone()])]
    );
    // An unanswered findings receipt at the head still excludes a member.
    t.review(8, &t.b, Verdict::Findings).await;
    t.reconcile(&mut coord, false).await.unwrap();
    let only_7 = json!([{"pr": 7, "expected": t.r.head}]);
    assert_eq!(t.snapshot().await["targets"], only_7);
    // A later clean from the author's own family is no answer.
    t.review(8, &t.b, Verdict::Clean).await;
    crate::authors::record(&t.r.b, "demo", 8, [8], [Family::Claude])
        .await
        .unwrap();
    t.reconcile(&mut coord, false).await.unwrap();
    assert_eq!(t.snapshot().await["targets"], only_7);
    t.r.stop().await;
}

#[tokio::test]
async fn ready_waits_for_the_stacked_gate_of_a_newly_ordered_pr() {
    let t = Rig::start(false).await;
    let bus = &t.r.b;
    let mut coord = Coordinator::default();
    bus.state_put("train.order.demo", "7").await.unwrap();
    t.review(7, &t.r.head, Verdict::Clean).await;
    t.reconcile(&mut coord, false).await.unwrap();
    assert_eq!(t.jobs().await.len(), 1);
    // The controller orders #8 after the projection and before its Ready.
    bus.state_put("train.order.demo", "7 8").await.unwrap();
    let fx = t.queue_forge(false);
    super::super::super::at_ready::look_at_ready(&fx, bus, Some((8, &t.b))).await;
    assert_eq!(t.jobs().await.len(), 1);
    t.reconcile(&mut coord, false).await.unwrap();
    let jobs = t.jobs().await;
    assert_eq!(
        bases(&jobs),
        [(7, vec![]), (8, vec![t.main.clone(), t.r.head.clone()])]
    );
    t.r.stop().await;
}

#[tokio::test]
async fn a_main_move_stops_running_gates_but_a_landing_keeps_them() {
    let mut t = Rig::start(false).await;
    let mut coord = Coordinator::default();
    t.r.b.state_put("train.order.demo", "7 8 9").await.unwrap();
    for (pr, head) in [(7, &t.r.head), (8, &t.b), (9, &t.c)] {
        t.review(pr, head, Verdict::Clean).await;
    }
    t.reconcile(&mut coord, false).await.unwrap();
    let jobs = t.jobs().await;
    for (seq, job) in jobs.iter().enumerate() {
        t.running(job, seq as u64 + 1).await;
    }
    t.main = t.land(&t.main, &t.r.head);
    t.look(&mut coord, &t.merged_forge(&[7])).await.unwrap();
    for job in &jobs[1..] {
        assert!(!runs::cancelling(&t.run(job).await), "{}", job.id);
    }
    // Main moves under the stack: those trees can never land.
    t.main = commit_on(&t.r.seed, "main", &t.main, "other.txt", "other");
    t.look(&mut coord, &t.merged_forge(&[7])).await.unwrap();
    let reason = format!("cancelled by {}", t.s.coord_seat);
    for job in &jobs[1..] {
        let run = t.run(job).await;
        assert_eq!(runs::stop_reason(&run), Some(reason.as_str()), "{}", job.id);
    }
    t.r.stop().await;
}

/// A Ready gate for #7 on the current main, which the queue reuses.
async fn ready_gate(t: &Rig) {
    let ready = crate::builds::GateBuilds::at_ready(t.s.coord_seat.clone(), "ready");
    crate::builds::verdict_state(
        Some(&t.r.b),
        Some(&ready),
        "demo",
        7,
        t.r.name,
        &t.r.head,
        &t.main,
    )
    .await
    .unwrap();
}

#[tokio::test]
async fn a_main_move_stops_a_lone_ready_gate_the_queue_reused() {
    let mut t = Rig::start(false).await;
    ready_gate(&t).await;
    t.review(7, &t.r.head, Verdict::Clean).await;
    let mut coord = Coordinator::default();
    t.reconcile(&mut coord, false).await.unwrap();
    // Nothing is missing, so the lone queue records no pair of its own.
    assert_eq!(t.snapshot().await["active"], false);
    assert!(t.r.b.state_get("gate.ahead.demo").await.unwrap().is_none());
    let jobs = t.jobs().await;
    assert_eq!(jobs.len(), 1);
    assert!(!jobs[0].requester.ends_with(", ahead"));
    t.running(&jobs[0], 1).await;
    t.main = commit_on(&t.r.seed, "main", &t.main, "other.txt", "other");
    t.reconcile(&mut coord, false).await.unwrap();
    let reason = format!("cancelled by {}", t.s.coord_seat);
    assert_eq!(
        runs::stop_reason(&t.run(&jobs[0]).await),
        Some(reason.as_str())
    );
    t.r.stop().await;
}

#[tokio::test]
async fn a_main_move_stops_a_ready_gate_reused_across_an_empty_main_move() {
    ready_gate_reused_across_an_empty_main_move("other.txt").await;
}

/// M2 conflicts with #7, so the new projection holds no position for it.
#[tokio::test]
async fn a_conflicting_main_move_stops_a_ready_gate_reused_across_an_empty_one() {
    ready_gate_reused_across_an_empty_main_move("g.txt").await;
}

async fn ready_gate_reused_across_an_empty_main_move(file: &str) {
    let mut t = Rig::start(false).await;
    ready_gate(&t).await;
    t.review(7, &t.r.head, Verdict::Clean).await;
    let jobs = t.jobs().await;
    assert_eq!(jobs.len(), 1);
    t.running(&jobs[0], 1).await;
    // An empty commit keeps the tree, so the first look reuses the M0 job
    // under its M0 pair and records the position on M1.
    git(&t.r.seed, &["checkout", "main"]);
    git(&t.r.seed, &["commit", "--allow-empty", "-m", "advance"]);
    git(&t.r.seed, &["push", "origin", "main"]);
    t.main = git(&t.r.seed, &["rev-parse", "HEAD"]);
    let mut coord = Coordinator::default();
    t.reconcile(&mut coord, false).await.unwrap();
    assert_eq!(t.snapshot().await["main"], t.main.as_str());
    assert_eq!(t.jobs().await.len(), 1);
    assert!(!runs::cancelling(&t.run(&jobs[0]).await));
    t.main = commit_on(&t.r.seed, "main", &t.main, file, "other");
    t.reconcile(&mut coord, false).await.unwrap();
    let reason = format!("cancelled by {}", t.s.coord_seat);
    assert_eq!(
        runs::stop_reason(&t.run(&jobs[0]).await),
        Some(reason.as_str())
    );
    t.r.stop().await;
}

#[tokio::test]
async fn a_main_move_cancels_a_queued_ready_gate_and_stops_a_running_follower() {
    let mut t = Rig::start(false).await;
    ready_gate(&t).await;
    t.review(7, &t.r.head, Verdict::Clean).await;
    t.review(8, &t.b, Verdict::Clean).await;
    let mut coord = Coordinator::default();
    t.reconcile(&mut coord, false).await.unwrap();
    let jobs = t.jobs().await;
    assert_eq!(jobs.len(), 2);
    assert!(!jobs[0].requester.ends_with(", ahead"));
    t.running(&jobs[1], 1).await;
    t.main = commit_on(&t.r.seed, "main", &t.main, "other.txt", "other");
    t.reconcile(&mut coord, false).await.unwrap();
    let front = t.run(&jobs[0]).await;
    assert_eq!(front.status, BuildStatus::NotRun);
    assert_eq!(front.reason.as_deref(), Some(runs::SUPERSEDED));
    assert!(runs::cancelling(&t.run(&jobs[1]).await));
    t.r.stop().await;
}

#[tokio::test]
async fn a_landing_that_adopts_before_the_fence_keeps_its_gate() {
    let mut t = Rig::start(false).await;
    let (jobs, old) = t.running_stack().await;
    let pair = t.pair_of(&jobs[0]).await;
    let barrier = t.r.b.pause_write_fixture(&pair, 0);
    let mut coord = Coordinator::default();
    let (look, adopted) = tokio::join!(t.reconcile(&mut coord, false), async {
        barrier.wait().await;
        let adopted = t.adopt(&old).await;
        barrier.wait().await;
        adopted
    });
    look.unwrap();
    assert!(matches!(adopted, VerdictState::Building(id) if id.contains(&jobs[0].id)));
    assert!(!runs::cancelling(&t.run(&jobs[0]).await));
    for job in &jobs[1..] {
        assert!(runs::cancelling(&t.run(job).await), "{}", job.id);
    }
    t.r.stop().await;
}

#[tokio::test]
async fn a_landing_that_restores_after_the_fence_keeps_its_gate() {
    let mut t = Rig::start(false).await;
    let (jobs, old) = t.running_stack().await;
    let (arrived, fenced) = tokio::sync::oneshot::channel::<()>();
    let (resume, resumed) = tokio::sync::oneshot::channel::<()>();
    let hook: futures::future::BoxFuture<'static, ()> = Box::pin(async move {
        arrived.send(()).unwrap();
        resumed.await.unwrap();
    });
    let mut coord = Coordinator::default();
    let look = crate::builds::ahead::AFTER_RETIRING_FENCE.scope(
        std::cell::Cell::new(Some(hook)),
        t.reconcile(&mut coord, false),
    );
    let (look, adopted) = tokio::join!(look, async {
        fenced.await.unwrap();
        let adopted = t.adopt(&old).await;
        resume.send(()).unwrap();
        adopted
    });
    look.unwrap();
    assert!(matches!(adopted, VerdictState::Building(id) if id.contains(&jobs[0].id)));
    assert!(!runs::cancelling(&t.run(&jobs[0]).await));
    for job in &jobs[1..] {
        assert!(runs::cancelling(&t.run(job).await), "{}", job.id);
    }
    t.r.stop().await;
}

#[tokio::test]
async fn a_stop_lost_with_the_lease_is_retried_on_the_unchanged_main() {
    let mut t = Rig::start(false).await;
    let (jobs, _) = t.running_stack().await;
    let pair = t.pair_of(&jobs[0]).await;
    let bus = &t.r.b;
    let barrier = bus.pause_write_fixture(&pair, 0);
    let name = "lock.gate.ahead.demo";
    let mut coord = Coordinator::default();
    let (look, stolen) = tokio::join!(t.reconcile(&mut coord, false), async {
        barrier.wait().await;
        let holder = bus.lock_get(name).await.unwrap().unwrap().holder;
        let stolen = bus.lock_take_over(name, "other", &holder).await.unwrap();
        barrier.wait().await;
        stolen
    });
    assert!(look.is_err(), "{look:?}");
    assert!(!runs::cancelling(&t.run(&jobs[0]).await));
    assert!(stolen.release().await.unwrap());
    t.reconcile(&mut coord, false).await.unwrap();
    for job in &jobs {
        assert!(runs::cancelling(&t.run(job).await), "{}", job.id);
    }
    assert_eq!(t.snapshot().await["main"], t.main);
    t.r.stop().await;
}

#[tokio::test]
async fn a_retried_stop_refences_a_restoration_split_across_its_writes() {
    let mut t = Rig::start(false).await;
    let (jobs, old) = t.running_stack().await;
    let pair = t.pair_of(&jobs[0]).await;
    let bus = &t.r.b;
    // Interrupt the first stop after its mark, by losing the lease.
    let barrier = bus.pause_write_fixture(&pair, 0);
    let name = "lock.gate.ahead.demo";
    let mut coord = Coordinator::default();
    let (look, stolen) = tokio::join!(t.reconcile(&mut coord, false), async {
        barrier.wait().await;
        let holder = bus.lock_get(name).await.unwrap().unwrap().holder;
        let stolen = bus.lock_take_over(name, "other", &holder).await.unwrap();
        barrier.wait().await;
        stolen
    });
    assert!(look.is_err(), "{look:?}");
    assert!(stolen.release().await.unwrap());
    let marked: Value =
        serde_json::from_str(&bus.state_get(&pair).await.unwrap().unwrap().value).unwrap();
    assert_eq!(marked["retiring"], true);
    // A landing restores the mark: it rewrites the run, then pauses before
    // clearing the mark. The retry runs in between.
    let barrier = bus.pause_write_fixture(&pair, 0);
    let (adopted, retried) = tokio::join!(t.adopt_result(&old), async {
        barrier.wait().await;
        let retried = t.reconcile(&mut coord, false).await;
        barrier.wait().await;
        retried
    });
    retried.unwrap();
    adopted.unwrap();
    // Never both: a landing that owns the job and a stop of that job.
    let d: Value =
        serde_json::from_str(&bus.state_get(&pair).await.unwrap().unwrap().value).unwrap();
    let kept = d["asked"]["id"] == jobs[0].id.as_str() && d["asked_ahead"] != true;
    let stopped = runs::cancelling(&t.run(&jobs[0]).await);
    assert!(stopped != kept, "stopped {stopped}, kept {kept}: {d}");
    t.r.stop().await;
}
