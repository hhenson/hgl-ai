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
    let snapshot = t.snapshot().await;
    assert_eq!(
        snapshot["targets"],
        json!([{"pr": 7, "expected": t.r.head}])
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
