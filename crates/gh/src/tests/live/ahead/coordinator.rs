use super::*;
use crate::builds::ahead::Coordinator;
use hgl_ai_bus::power::ActiveBuild;
use hgl_ai_proto::{Family, Verdict};
use serde_json::{Value, json};

#[path = "order.rs"]
mod order;
#[path = "stack.rs"]
mod stack;

impl Rig {
    /// With `ahead` enabled a lone draft is the outsider a manual gate still
    /// checks on main alone (hgl-ai#2617).
    async fn ask_draft(&self, pr: u64) -> Report {
        let fx = self.forge(&self.main);
        fx.api.set(|r| r.pulls.get_mut(&pr).unwrap().draft = true);
        self.poll(&mut Queue::default(), &fx, &pr.to_string())
            .await
            .unwrap()
    }

    /// Heads ejected at a gate failure: the outsiders a manual gate still
    /// checks on main alone, for readmission (hgl-ai#2617).
    async fn eject(&self, heads: &[(u64, &String)]) {
        let failed: serde_json::Map<String, Value> = heads
            .iter()
            .map(|(pr, head)| (pr.to_string(), json!({"head": head, "ejected_at": 0})))
            .collect();
        self.r
            .b
            .state_put("coord.ahead.demo", &json!({ "failed": failed }).to_string())
            .await
            .unwrap();
    }

    fn queue_forge(&self, landed: bool) -> Fixture {
        let fx = self.forge(&self.main);
        if landed {
            fx.api.state().pulls.get_mut(&7).unwrap().merged = Some(self.main.clone());
        }
        fx
    }

    async fn look(&self, coordinator: &mut Coordinator, fx: &Fixture) -> crate::Result<()> {
        fx.run(async {
            let forge = crate::forge::for_repo(&fx.gh, &fx.s, "demo")?;
            Box::pin(coordinator.look(&forge, &fx.s, &self.r.b, &fx.s.coord_seat, "demo")).await
        })
        .await
    }

    async fn review(&self, pr: u64, head: &str, verdict: Verdict) {
        let bus = &self.r.b;
        crate::authors::record(bus, "demo", pr, [pr], [Family::Kimi])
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
        // Identical reviews in the same second must be distinct deliveries.
        let (_, _, last) = bus.notes_window().await.unwrap();
        bus.send_with_id(&n, &format!("review-{pr}-after-{last}"))
            .await
            .unwrap();
    }

    async fn reconcile(&self, coordinator: &mut Coordinator, landed: bool) -> crate::Result<()> {
        self.look(coordinator, &self.queue_forge(landed)).await
    }

    async fn race(
        &self,
        coordinator: &mut Coordinator,
        pr: u64,
        head: &str,
        reads: usize,
        change: &str,
    ) {
        let fx = self.queue_forge(false);
        assert_eq!(fx.api.state().pulls[&pr].head, head);
        let draft = change == "draft";
        fx.api
            .change_on_read(&format!("pulls/{pr}"), reads + 1, move |r| {
                if draft {
                    r.pulls.get_mut(&pr).unwrap().draft = true;
                } else {
                    r.set_labels(pr, &["hold"]);
                }
            });
        let result = self.look(coordinator, &fx).await;
        assert!(matches!(result, Err(crate::Error::Locked(_))), "{result:?}");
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

    /// A coordinator with nothing kept projects the places of `warm`. Without a checkpoint
    /// it has no positions to copy.
    async fn same_when_fresh(&self, warm: &Value) {
        self.r.b.state_del("coord.ahead.demo").await.unwrap();
        self.reconcile(&mut Coordinator::default(), false)
            .await
            .unwrap();
        assert_eq!(self.snapshot().await["positions"], warm["positions"]);
        self.git.fetches();
        self.git.wanted();
    }

    async fn finish(&self, job: &BuildJob, tree: &Value, status: BuildStatus) {
        self.finish_on(job, tree, None, status).await;
    }

    /// `base_tree` is what an updated builder records of its prepared base (hgl-ai#2932).
    async fn finish_on(
        &self,
        job: &BuildJob,
        tree: &Value,
        base_tree: Option<&str>,
        status: BuildStatus,
    ) {
        let mut run = self.run(job).await;
        run.status = status;
        run.base_sha.clone_from(&job.base);
        run.base_tree = base_tree.map(str::to_owned);
        run.tree = Some(tree.as_str().unwrap().to_owned());
        if !status.is_final() {
            runs::run_put(&self.r.b, &run).await.unwrap();
            return;
        }
        super::publish(&self.r.b, job, &run).await;
    }

    async fn pass(&self, pr: u64, name: &str, head: &str, base: &str, tree: &str) {
        let recipe = self.r.rev().await;
        let key = hgl_ai_proto::build::verdict_key("demo", pr, name, head, base, recipe);
        let raw = format!("{head} {base} pass 20261212-100000-aaa123 parked r{recipe} tree={tree}");
        self.r.b.verdict_put(&key, &raw).await.unwrap();
    }
}

#[tokio::test]
async fn full_first_builder_keeps_queued_and_running_trees_on_the_second_tick() {
    let mut t = Rig::start(false).await;
    let bus = &t.r.b;
    let mut first = Rig::idle_builder(&t.r).await;
    t.review(7, &t.r.head, Verdict::Clean).await;
    t.review(8, &t.b, Verdict::Clean).await;
    t.reconcile(&mut Coordinator::default(), false)
        .await
        .unwrap();
    let jobs = t.jobs().await;
    assert_eq!(jobs.len(), 2);
    let before = t.snapshot().await;
    let mut run = t.run(&jobs[1]).await;
    run.status = BuildStatus::Running;
    run.tree = Some(before["positions"][1]["tree"].as_str().unwrap().into());
    runs::run_put(bus, &run).await.unwrap();
    let mut spare = first.clone();
    first.busy = first.slots;
    bus.builder_put(&first).await.unwrap();
    spare.label = "spare".into();
    spare.inbox = builder_inbox("spare").unwrap();
    bus.builder_put(&spare).await.unwrap();
    let other = second_platform(&mut t.s, spare.clone());
    bus.builder_put(&other).await.unwrap();

    // Both exact keys change without changing either tree. The queued
    // leader has no checkout yet, so only the projection knows its tree.
    git(&t.r.seed, &["checkout", "main"]);
    git(&t.r.seed, &["commit", "--allow-empty", "-m", "advance"]);
    git(&t.r.seed, &["push", "origin", "main"]);
    t.main = git(&t.r.seed, &["rev-parse", "HEAD"]);
    t.reconcile(&mut Coordinator::default(), false)
        .await
        .unwrap();
    let joined = t.ask("7 8").await;
    assert_eq!(joined.stopped, None);
    for (pos, job) in joined.positions.iter().zip(&jobs) {
        assert!(matches!(&pos.states[0].1, VerdictState::Building(id) if id == &job.id));
        assert!(matches!(&pos.states[1].1, VerdictState::Building(id) if id != &job.id));
    }
    let after = t.snapshot().await;
    for i in [0, 1] {
        assert_ne!(
            before["positions"][i]["base"],
            after["positions"][i]["base"]
        );
        assert_eq!(
            before["positions"][i]["tree"],
            after["positions"][i]["tree"]
        );
    }
    t.reconcile(&mut Coordinator::default(), false)
        .await
        .unwrap();
    assert!(
        bus.read_page(&[spare.inbox], 1, 10)
            .await
            .unwrap()
            .0
            .is_empty()
    );
    assert_eq!(t.jobs().await.len(), 2);
    assert_eq!(
        bus.read_page(&[other.inbox], 1, 10).await.unwrap().0.len(),
        2
    );
    assert_eq!(t.run(&jobs[0]).await.status, BuildStatus::Queued);
    assert_eq!(t.run(&jobs[1]).await.status, BuildStatus::Running);
    // A terminal cancellation frees just its own platform and tree.
    runs::cancel_queued(bus, &jobs[0].id).await.unwrap();
    t.reconcile(&mut Coordinator::default(), false)
        .await
        .unwrap();
    let retry = bus
        .read_page(&[builder_inbox("spare").unwrap()], 1, 10)
        .await
        .unwrap()
        .0;
    assert_eq!(retry.len(), 1);
    assert_eq!(retry[0].note.issue, 7);
    // A vanished lane is lost under BUILD-15. Only the follower needs
    // replacement, because the leader has already moved.
    bus.builder_del(&first.label).await.unwrap();
    t.reconcile(&mut Coordinator::default(), false)
        .await
        .unwrap();
    let jobs = bus
        .read_page(&[builder_inbox("spare").unwrap()], 1, 10)
        .await
        .unwrap()
        .0;
    assert_eq!(jobs.len(), 2);
    assert_eq!(jobs[1].note.issue, 8);
    t.r.stop().await;
}

#[tokio::test]
async fn an_unreachable_queue_and_expired_run_fail_over_to_a_spare() {
    let t = Rig::start(false).await;
    let bus = &t.r.b;
    let mut coord = Coordinator::default();
    t.review(7, &t.r.head, Verdict::Clean).await;
    t.review(8, &t.b, Verdict::Clean).await;
    t.reconcile(&mut coord, false).await.unwrap();
    let jobs = t.jobs().await;
    let mut run = t.run(&jobs[1]).await;
    run.status = BuildStatus::Running;
    assert!(runs::run_put_claimed(bus, &run, &jobs[1], 1).await.unwrap());
    runs::verdict_put(bus, &jobs[1], &run, Some("20000101T000000Z".into()))
        .await
        .unwrap();
    let mut first = Rig::idle_builder(&t.r).await;
    let mut spare = first.clone();
    first.reachable = false;
    bus.builder_put(&first).await.unwrap();
    spare.busy = 0;
    spare.label = "spare".into();
    spare.inbox = builder_inbox("spare").unwrap();
    bus.builder_put(&spare).await.unwrap();
    t.reconcile(&mut coord, false).await.unwrap();
    t.reconcile(&mut coord, false).await.unwrap();
    let replacements = bus.read_page(&[spare.inbox], 1, 10).await.unwrap().0;
    assert_eq!(
        replacements
            .iter()
            .map(|n| n.note.issue)
            .collect::<Vec<_>>(),
        [7, 8]
    );
    assert_eq!(t.run(&jobs[0]).await.status, BuildStatus::NotRun);
    // Expiry replaced the dispatch but did not stop the first process.
    // Its original PR owns both attempts when the old builder returns.
    first.reachable = true;
    bus.builder_put(&first).await.unwrap();
    let replacement: BuildJob = serde_json::from_str(&replacements[1].note.body).unwrap();
    let fx = t.queue_forge(false);
    fx.api
        .set(|r| r.pulls.get_mut(&8).unwrap().head = MERGE.into());
    super::super::at_ready::look_at_ready(&fx, bus, None).await;
    assert!(runs::cancelling(&t.run(&jobs[1]).await));
    assert_eq!(t.run(&replacement).await.status, BuildStatus::NotRun);
    t.r.stop().await;
}

#[tokio::test]
async fn stale_and_retired_builders_release_ready_and_ahead_jobs() {
    let t = Rig::start(false).await;
    let bus = &t.r.b;
    let mut coord = Coordinator::default();
    let builds = crate::builds::GateBuilds::at_ready(t.s.coord_seat.clone(), "ready");
    crate::builds::verdict_state(
        Some(bus),
        Some(&builds),
        "demo",
        7,
        t.r.name,
        &t.r.head,
        &t.main,
    )
    .await
    .unwrap();
    t.review(7, &t.r.head, Verdict::Clean).await;
    t.review(8, &t.b, Verdict::Clean).await;
    t.reconcile(&mut coord, false).await.unwrap();
    let jobs = t.jobs().await;
    assert_eq!(jobs.len(), 2);
    let mut first = Rig::idle_builder(&t.r).await;
    let mut spare = first.clone();
    first.updated_at = "20000101T000000Z".into();
    bus.builder_put(&first).await.unwrap();
    spare.label = "spare".into();
    spare.inbox = builder_inbox("spare").unwrap();
    bus.builder_put(&spare).await.unwrap();
    t.reconcile(&mut coord, false).await.unwrap();
    assert_eq!(
        bus.read_page(std::slice::from_ref(&spare.inbox), 1, 10)
            .await
            .unwrap()
            .0
            .len(),
        2
    );
    for job in &jobs {
        assert_eq!(t.run(job).await.status, BuildStatus::NotRun);
    }
    spare.state = "retired".into();
    bus.builder_put(&spare).await.unwrap();
    Rig::idle_builder(&t.r).await;
    t.reconcile(&mut coord, false).await.unwrap();
    assert_eq!(t.jobs().await.len(), 4);
    t.r.stop().await;
}

#[tokio::test]
async fn identical_trees_on_distinct_pairs_need_each_prs_verdict() {
    let mut t = Rig::start(false).await;
    t.b.clone_from(&t.r.head);
    let mut coord = Coordinator::default();
    t.review(7, &t.r.head, Verdict::Clean).await;
    t.review(8, &t.b, Verdict::Clean).await;
    t.reconcile(&mut coord, false).await.unwrap();
    let positions = &t.snapshot().await["positions"];
    assert_eq!(positions[0]["tree"], positions[1]["tree"]);
    assert_ne!(positions[0]["base"], positions[1]["base"]);
    let jobs = t.jobs().await;
    assert_eq!(jobs.len(), 2);
    t.review(9, &t.c, Verdict::Clean).await;
    t.reconcile(&mut coord, false).await.unwrap();
    assert_eq!(t.jobs().await.len(), 3);
    assert_eq!(t.run(&jobs[0]).await.status, BuildStatus::Queued);
    assert_eq!(t.run(&jobs[1]).await.status, BuildStatus::Queued);
    t.r.stop().await;
}

#[tokio::test]
async fn replaced_heads_stop_coordinator_ahead_jobs_without_another_ready() {
    let t = Rig::start(false).await;
    let bus = &t.r.b;
    t.review(7, &t.r.head, Verdict::Clean).await;
    t.review(8, &t.b, Verdict::Clean).await;
    t.review(9, &t.c, Verdict::Clean).await;
    t.reconcile(&mut Coordinator::default(), false)
        .await
        .unwrap();
    let jobs = t.jobs().await;
    assert_eq!(jobs.len(), 3);
    for job in &jobs[..2] {
        let mut run = t.run(job).await;
        assert!(job.requester.ends_with(", ahead"));
        run.status = BuildStatus::Running;
        assert!(runs::run_put_claimed(bus, &run, job, 1).await.unwrap());
    }
    let mut fx = t.queue_forge(false);
    fx.s.gates.get_mut("demo").unwrap().at_ready = false;
    super::super::at_ready::look_at_ready(&fx, bus, None).await;
    assert!(!runs::cancelling(&t.run(&jobs[1]).await));

    // A landing may still adopt a running ahead dispatch. Once adopted,
    // its priority bit and original requester must not authorize a stop.
    let landing = crate::builds::verdict_state(
        Some(bus),
        Some(&controller_builds()),
        "demo",
        7,
        t.r.name,
        &t.r.head,
        &t.main,
    )
    .await
    .unwrap();
    assert!(matches!(landing, VerdictState::Building(msg) if msg.contains(&jobs[0].id)));
    fx.api.set(|r| {
        for pr in [7, 8, 9] {
            r.pulls.get_mut(&pr).unwrap().head = MERGE.into();
        }
    });
    super::super::at_ready::look_at_ready(&fx, bus, None).await;
    assert!(!runs::cancelling(&t.run(&jobs[0]).await));
    assert!(runs::cancelling(&t.run(&jobs[1]).await));
    assert_eq!(t.run(&jobs[2]).await.status, BuildStatus::NotRun);
    t.r.stop().await;
}

#[tokio::test]
async fn running_ahead_restoration_rechecks_a_marker_written_during_discovery() {
    let t = Rig::start(false).await;
    t.review(7, &t.r.head, Verdict::Clean).await;
    t.reconcile(&mut Coordinator::default(), false)
        .await
        .unwrap();
    let job = t.jobs().await.remove(0);
    assert!(job.requester.ends_with(", ahead"));
    let mut run = t.run(&job).await;
    run.status = BuildStatus::Running;
    assert!(runs::run_put_claimed(&t.r.b, &run, &job, 1).await.unwrap());
    let mut fx = t.queue_forge(false);
    fx.s.gates.get_mut("demo").unwrap().at_ready = false;
    super::super::at_ready::restore_across_marker(&fx, &t.r, &run).await;
    assert_eq!(t.jobs().await.len(), 1);
    t.r.stop().await;
}

#[tokio::test]
async fn train_recovers_a_retiring_third_attempt_before_the_sweep() {
    retiring_third_attempt(Retirement::Restored).await;
}

#[tokio::test]
async fn train_exhausts_a_third_attempt_when_the_stop_won() {
    retiring_third_attempt(Retirement::Stopped).await;
}

#[tokio::test]
async fn train_adopts_a_shared_third_attempt_after_the_origin_returns() {
    retiring_third_attempt(Retirement::Shared).await;
}

#[tokio::test]
async fn train_refuses_a_shared_third_attempt_while_the_origin_is_superseded() {
    retiring_third_attempt(Retirement::Superseded).await;
}

#[tokio::test]
async fn train_follows_a_third_attempt_handed_off_between_placement_and_run_reads() {
    retiring_third_attempt(Retirement::Handoff).await;
}

#[tokio::test]
async fn train_discards_the_expired_verdict_when_a_third_attempt_moves_before_placement() {
    retiring_third_attempt(Retirement::AfterVerdict).await;
}

#[tokio::test]
async fn train_rejects_a_third_attempt_when_the_current_delivery_has_expired() {
    retiring_third_attempt(Retirement::Expired).await;
}

#[tokio::test]
async fn train_follows_a_third_attempt_that_returns_during_placement_revalidation() {
    retiring_third_attempt(Retirement::Return).await;
}

#[tokio::test]
async fn train_rejects_an_unconfirmed_builder_change_on_a_retiring_third_attempt() {
    retiring_third_attempt(Retirement::WrongBuilder).await;
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Retirement {
    Restored,
    Stopped,
    Shared,
    Superseded,
    Handoff,
    AfterVerdict,
    Expired,
    Return,
    WrongBuilder,
}

async fn last_build_delivery(bus: &Bus, inbox: Seat, expected: usize) -> ActiveBuild {
    let (mut notes, _) = bus.read_page(&[inbox], 1, expected + 1).await.unwrap();
    assert_eq!(notes.len(), expected);
    let delivery = notes.pop().unwrap();
    let job: BuildJob = serde_json::from_str(&delivery.note.body).unwrap();
    job.check(&delivery.note).unwrap();
    ActiveBuild {
        seq: delivery.seq,
        job,
    }
}

async fn register_spare(t: &Rig) {
    let mut spare = Rig::idle_builder(&t.r).await;
    spare.label = "spare".into();
    spare.inbox = builder_inbox(&spare.label).unwrap();
    t.r.b.builder_put(&spare).await.unwrap();
}

async fn move_running_attempt(
    t: &Rig,
    active: &ActiveBuild,
    dest: &str,
    count: usize,
) -> ActiveBuild {
    let bus = &t.r.b;
    let host = t.run(&active.job).await.host;
    let source = bus
        .builders()
        .await
        .unwrap()
        .into_iter()
        .find(|b| b.label == host)
        .unwrap();
    crate::power::recover_build(bus, &t.s, &source, active)
        .await
        .unwrap();
    let next = last_build_delivery(bus, builder_inbox(dest).unwrap(), count).await;
    assert_eq!(next.job, active.job);
    assert!(next.seq > active.seq);
    let mut run = t.run(&next.job).await;
    assert_eq!(run.host, dest);
    run.status = BuildStatus::Running;
    run.recipe_rev = Some(t.r.rev().await);
    assert!(
        runs::run_put_claimed(bus, &run, &next.job, next.seq)
            .await
            .unwrap()
    );
    next
}

async fn retire_third_attempt(t: &Rig, stopped: bool) -> (Fixture, ActiveBuild) {
    use super::super::at_ready::look_at_ready;

    let bus = &t.r.b;
    let mut coord = Coordinator::default();
    t.review(7, &t.r.head, Verdict::Clean).await;
    for attempt in 1..=2 {
        t.reconcile(&mut coord, false).await.unwrap();
        let jobs = t.jobs().await;
        assert_eq!(jobs.len(), attempt);
        runs::cancel_queued(bus, &jobs[attempt - 1].id)
            .await
            .unwrap();
    }
    t.reconcile(&mut coord, false).await.unwrap();
    let active = last_build_delivery(bus, builder_inbox("parked").unwrap(), 3).await;
    let ActiveBuild { seq, job } = &active;
    let mut run = t.run(job).await;
    run.status = BuildStatus::Running;
    assert!(runs::run_put_claimed(bus, &run, job, *seq).await.unwrap());

    let mut fx = t.queue_forge(false);
    fx.s = without_receipts(fx.s, &["demo"]);
    fx.api.set(|r| {
        r.commit(MERGE, &t.main);
        r.pulls.get_mut(&7).unwrap().head = MERGE.into();
    });
    if stopped {
        look_at_ready(&fx, bus, None).await;
        assert!(runs::cancelling(&t.run(job).await));
    } else {
        // Interrupt retirement after the dispatch CAS, before the run CAS.
        let pause = bus.pause_write_fixture(&hgl_ai_proto::build::run_key(&job.id), 0);
        tokio::select! {
            _ = pause.wait() => {}
            () = look_at_ready(&fx, bus, None) => panic!("missed run CAS"),
        }
    }
    (fx, active)
}

async fn retiring_third_attempt(case: Retirement) {
    use super::super::train::test_car;
    use crate::train::{CarGate, GateAdapter, Inspect};
    use Retirement::*;

    let t = Rig::start(false).await;
    let bus = &t.r.b;
    let (fx, active) = retire_third_attempt(&t, case == Stopped).await;
    let job = &active.job;
    let mut run = t.run(job).await;

    // PR 6 wants the same pair. Only the writer can confirm whether PR 7
    // returned to H1 before the next coordinator sweep.
    let shared = matches!(case, Shared | Superseded);
    fx.api.set(|r| {
        if case != Superseded {
            r.pulls.get_mut(&7).unwrap().head.clone_from(&t.r.head);
        }
        if shared {
            r.pull(6, &t.r.head);
        }
    });
    if case == WrongBuilder {
        run.host = "spare".into();
        runs::run_put(bus, &run).await.unwrap();
    }
    if matches!(case, AfterVerdict | Expired) {
        assert!(
            runs::verdict_put_claimed(bus, job, &run, Some("20000101T000000Z".into()), active.seq)
                .await
                .unwrap()
        );
    }
    let car = test_car(if shared { 6 } else { 7 }, &t.r.head);
    let gate = GateAdapter {
        gh: &fx.gh,
        settings: &fx.s,
        bus,
        repo: "demo",
        url: &t.git.url,
        builds: None,
    };
    let lost = CarGate::Failed(crate::gate::GateFailure::BuildNotRun);
    let (reader, writer) = match case {
        Restored | Shared | Handoff | AfterVerdict | Return => {
            (CarGate::BuildWait, CarGate::BuildWait)
        }
        Superseded => (CarGate::BuildWait, lost),
        Stopped | Expired | WrongBuilder => (lost.clone(), lost),
    };
    let key = bus.state_keys("gate.build.").await.unwrap().remove(0);
    let revision = bus.state_get(&key).await.unwrap().unwrap().revision;
    let mut before = runs::run_revision(bus, &job.id).await.unwrap();
    let inspect = fx.run(Box::pin(gate.inspect(&car, &t.main)));
    let result = if matches!(case, Handoff | AfterVerdict | Return) {
        use crate::builds::{AFTER_PLACEMENT, AFTER_SUMMARY, AFTER_VERDICT};
        use std::cell::Cell;

        register_spare(&t).await;
        // Start on an already moved delivery so returning to the same
        // builder changes only the generation of the observed placement.
        let mut delivery = if case == Return {
            move_running_attempt(&t, &active, "spare", 1).await
        } else {
            active.clone()
        };
        let first_seq = delivery.seq;
        let pause = std::sync::Arc::new(crate::builds::ReadPause::default());
        let first = if case == AfterVerdict {
            &AFTER_VERDICT
        } else {
            &AFTER_PLACEMENT
        };
        let inspect = first.scope(Cell::new(Some(pause.clone())), inspect);
        let mut read = Box::pin(
            AFTER_SUMMARY.scope(Cell::new((case == Return).then(|| pause.clone())), inspect),
        );
        let hops: &[(&str, usize)] = if case == Return {
            &[("parked", 4), ("spare", 2)]
        } else {
            &[("spare", 1)]
        };
        for &(dest, count) in hops {
            tokio::select! {
                _ = pause.reached.notified() => {}
                result = &mut read => panic!("missed handoff to {dest}: {result:?}"),
            }
            delivery = move_running_attempt(&t, &delivery, dest, count).await;
            pause.resume.notify_one();
        }
        run = t.run(job).await;
        if case == Return {
            // The first delivery on spare cannot set the returning claim's deadline.
            assert_eq!(run.host, "spare");
            assert!(
                !runs::verdict_put_claimed(
                    bus,
                    job,
                    &run,
                    Some("20000101T000000Z".into()),
                    first_seq
                )
                .await
                .unwrap()
            );
        }
        before = runs::run_revision(bus, &job.id).await.unwrap();
        read.await
    } else {
        inspect.await
    };
    assert_eq!(result.unwrap(), reader);
    assert_eq!(
        bus.state_get(&key).await.unwrap().unwrap().revision,
        revision
    );
    assert_eq!(runs::run_revision(bus, &job.id).await.unwrap(), before);

    let lock = crate::lock::LandLock::acquire(bus, "demo", "train", Duration::ZERO)
        .await
        .unwrap();
    let builds = controller_builds();
    let acting = GateAdapter {
        builds: Some((&builds, &lock)),
        ..gate
    };
    let result = fx
        .run(Box::pin(acting.inspect(&car, &t.main)))
        .await
        .unwrap();
    lock.release().await;
    assert_eq!(result, writer);
    let dispatch: Value =
        serde_json::from_str(&bus.state_get(&key).await.unwrap().unwrap().value).unwrap();
    assert_eq!(dispatch["asked"]["id"], job.id);
    assert_eq!(dispatch["asked"]["asks"], 3);
    if writer == CarGate::BuildWait {
        assert!(dispatch.get("retiring").is_none());
        assert!(dispatch.get("asked_ahead").is_none());
        assert_eq!(t.run(job).await, run);
    } else {
        assert_eq!(dispatch["retiring"], true);
        assert_eq!(dispatch["asked_ahead"], true);
    }
    if case == Superseded {
        // Close the refused peer so the stack check lets PR 7 reach
        // its own build gate when it returns before the stop commits.
        fx.api.set(|r| {
            r.issue(6).closed = true;
            r.pulls.get_mut(&7).unwrap().head.clone_from(&t.r.head);
        });
        let origin = test_car(7, &t.r.head);
        let inspect_origin = || fx.run(Box::pin(gate.inspect(&origin, &t.main)));
        assert_eq!(inspect_origin().await.unwrap(), CarGate::BuildWait);
        assert_eq!(dispatch["exhausted"], false);
        Box::pin(super::super::at_ready::look_at_ready(&fx, bus, None)).await;
        assert_eq!(inspect_origin().await.unwrap(), CarGate::BuildWait);
        let restored: Value =
            serde_json::from_str(&bus.state_get(&key).await.unwrap().unwrap().value).unwrap();
        assert!(restored.get("retiring").is_none());
        assert_eq!(restored["asked"]["id"], job.id);
        assert_eq!(restored["asked"]["asks"], 3);
        assert_eq!(t.run(job).await, run);
    }
    // A return to parked redelivers the third job, without a fourth ask.
    let jobs = t.jobs().await;
    assert_eq!(jobs.len(), if case == Return { 4 } else { 3 });
    assert!(jobs[2..].iter().all(|j| j == job));
    t.r.stop().await;
}

#[tokio::test]
async fn train_writer_follows_a_third_attempt_claimed_by_a_new_builder() {
    writer_handoff(Destination::New).await;
}

#[tokio::test]
async fn train_writer_follows_a_third_attempt_claimed_by_a_known_builder() {
    writer_handoff(Destination::Known).await;
}

#[tokio::test]
async fn train_writer_exhausts_a_third_attempt_when_the_destination_is_gone() {
    writer_handoff(Destination::Gone).await;
}

#[derive(PartialEq, Eq)]
enum Destination {
    New,
    Known,
    Gone,
}

async fn writer_handoff(destination: Destination) {
    use super::super::train::test_car;
    use crate::builds::{ReadPause, WRITER_AFTER_VERDICT};
    use crate::train::{CarGate, GateAdapter, Inspect};

    let t = Rig::start(false).await;
    let bus = &t.r.b;
    let (fx, active) = retire_third_attempt(&t, false).await;
    let job = &active.job;
    fx.api
        .set(|r| r.pulls.get_mut(&7).unwrap().head.clone_from(&t.r.head));
    if destination == Destination::Known {
        register_spare(&t).await;
    }
    let car = test_car(7, &t.r.head);
    let lock = crate::lock::LandLock::acquire(bus, "demo", "train", Duration::ZERO)
        .await
        .unwrap();
    let builds = controller_builds();
    let gate = GateAdapter {
        gh: &fx.gh,
        settings: &fx.s,
        bus,
        repo: "demo",
        url: &t.git.url,
        builds: Some((&builds, &lock)),
    };
    let inspect = || fx.run(Box::pin(gate.inspect(&car, &t.main)));
    let pause = std::sync::Arc::new(ReadPause::default());
    let mut writer =
        Box::pin(WRITER_AFTER_VERDICT.scope(std::cell::Cell::new(Some(pause.clone())), inspect()));
    // Let the read-only check defer and the writer restore the dispatch
    // before the first running verdict for this attempt is published.
    tokio::select! {
        _ = pause.reached.notified() => {}
        result = &mut writer => panic!("missed train writer: {result:?}"),
    }
    let key = bus.state_keys("gate.build.").await.unwrap().remove(0);
    let restored: Value =
        serde_json::from_str(&bus.state_get(&key).await.unwrap().unwrap().value).unwrap();
    assert!(restored.get("retiring").is_none());
    if destination != Destination::Known {
        register_spare(&t).await;
    }
    let delivery = move_running_attempt(&t, &active, "spare", 1).await;
    let run = t.run(job).await;
    let until = "29990101T000000Z";
    assert!(
        runs::verdict_put_claimed(bus, job, &run, Some(until.into()), delivery.seq)
            .await
            .unwrap()
    );
    // A successful put can skip publication if the builder never read its recipe.
    let verdict_key = t.r.key(&t.r.head, &t.main).await;
    let current = bus
        .verdict_get(&verdict_key)
        .await
        .unwrap()
        .expect("running verdict");
    let mirror = bus
        .state_get(&verdict_key)
        .await
        .unwrap()
        .expect("legacy verdict");
    assert_eq!(current.value, mirror.value);
    let verdict = runs::effective_verdict(bus, &current.value)
        .await
        .unwrap()
        .unwrap();
    assert!(verdict.is_for(&t.r.head, &t.main));
    assert_eq!(verdict.word, hgl_ai_proto::build::VerdictWord::Running);
    assert_eq!(verdict.id.as_ref(), Some(&job.id));
    assert_eq!(verdict.builder.as_deref(), Some("spare"));
    assert_eq!(verdict.recipe, Some(t.r.rev().await));
    assert_eq!(verdict.delivery, Some(delivery.seq));
    assert_eq!(verdict.until.as_deref(), Some(until));
    let gone = destination == Destination::Gone;
    let expected = if gone {
        bus.builder_del("spare").await.unwrap();
        CarGate::Failed(crate::gate::GateFailure::BuildNotRun)
    } else {
        CarGate::BuildWait
    };
    pause.resume.notify_one();
    let first = writer.await.unwrap();
    let second = inspect().await.unwrap();
    lock.release().await;
    assert_eq!((first, second), (expected.clone(), expected));
    let dispatch: Value =
        serde_json::from_str(&bus.state_get(&key).await.unwrap().unwrap().value).unwrap();
    assert_eq!(dispatch["exhausted"], gone);
    assert_eq!(dispatch["asked"]["id"], job.id);
    assert_eq!(dispatch["asked"]["asks"], 3);
    assert_eq!(t.run(job).await, run);
    assert_eq!(t.jobs().await.len(), 3);
    t.r.stop().await;
}

#[tokio::test]
async fn a_landing_after_retirement_gets_its_own_run_and_restart_stops_the_old_attempt() {
    let t = Rig::start(false).await;
    let bus = &t.r.b;
    t.review(7, &t.r.head, Verdict::Clean).await;
    t.reconcile(&mut Coordinator::default(), false)
        .await
        .unwrap();
    let job = t.jobs().await.remove(0);
    let mut run = t.run(&job).await;
    run.status = BuildStatus::Running;
    assert!(runs::run_put_claimed(bus, &run, &job, 1).await.unwrap());
    let fx = t.queue_forge(false);
    fx.api.set(|r| {
        r.pulls.get_mut(&7).unwrap().head = MERGE.into();
        r.pulls.get_mut(&8).unwrap().head.clone_from(&t.r.head);
    });
    let pause = bus.pause_write_fixture(&hgl_ai_proto::build::run_key(&job.id), 0);
    tokio::select! {
        _ = pause.wait() => {}
        () = super::super::at_ready::look_at_ready(&fx, bus, None) => panic!("missed run CAS"),
    }
    // The first coordinator died after its dispatch CAS. Without a forge
    // lookup PR 8 cannot tell whether PR 7 has restored the pair.
    let unchecked = crate::builds::verdict_state(
        Some(bus),
        Some(&controller_builds()),
        "demo",
        8,
        t.r.name,
        &t.r.head,
        &t.main,
    )
    .await
    .unwrap();
    assert!(matches!(unchecked, VerdictState::Missing(_)));
    assert_eq!(t.jobs().await.len(), 1);
    // Once PR 7's move is confirmed, PR 8 can ask for its own run.
    let landing = super::super::at_ready::checked_landing(&t.r, &fx, 8, &t.main, false).await;
    let jobs = t.jobs().await;
    assert_eq!(jobs.len(), 2, "{landing:?}");
    assert!(matches!(landing, VerdictState::Building(msg) if msg.contains(&jobs[1].id)));
    assert_eq!(t.run(&job).await, run);
    super::super::at_ready::look_at_ready(&fx, bus, None).await;
    assert!(runs::cancelling(&t.run(&job).await));
    assert_eq!(t.run(&jobs[1]).await.status, BuildStatus::Queued);
    t.r.stop().await;
}

#[tokio::test]
async fn closure_stops_ready_promoted_and_superseded_deliveries_by_id() {
    let t = Rig::start(false).await;
    let bus = &t.r.b;
    let mut coord = Coordinator::default();
    let builds = crate::builds::GateBuilds::at_ready(t.s.coord_seat.clone(), "ready");
    crate::builds::verdict_state(Some(bus), Some(&builds), "demo", 8, t.r.name, &t.b, &t.main)
        .await
        .unwrap();
    t.review(7, &t.r.head, Verdict::Clean).await;
    t.review(8, &t.b, Verdict::Clean).await;
    t.reconcile(&mut coord, false).await.unwrap();
    let jobs = t.jobs().await;
    assert_eq!(jobs.len(), 3);
    let mut earlier = jobs[1].clone();
    earlier.id = "20261213-080000-bbbbbb".into();
    earlier.reply_to = hgl_ai_proto::build::reply_seat(&earlier.id).unwrap();
    let first = super::super::train::parked_builder(&t.r).await;
    hgl_ai_build::request::send_recorded(bus, t.s.coord_seat.clone(), &first, &earlier)
        .await
        .unwrap();
    let mut expected = Vec::new();
    for job in jobs.iter().chain([&earlier]) {
        let mut run = t.run(job).await;
        run.status = BuildStatus::Running;
        runs::run_put(bus, &run).await.unwrap();
        expected.push(job.id.clone());
    }
    assert!(matches!(
        t.gate(&t.main, 7).await,
        VerdictState::Building(_)
    ));
    let fx = t.queue_forge(false);
    fx.api.set(|r| {
        r.issue(7).closed = true;
        r.issue(8).closed = true;
    });
    t.look(&mut coord, &fx).await.unwrap();
    expected.sort();
    assert_eq!(t.snapshot().await["stopping"], json!(expected));
    t.r.stop().await;
}

#[tokio::test]
async fn empty_queue_tracks_superseded_ids_through_heartbeat_loss_and_completion() {
    let t = Rig::start(false).await;
    let bus = &t.r.b;
    let mut coord = Coordinator::default();
    t.review(7, &t.r.head, Verdict::Clean).await;
    t.review(8, &t.b, Verdict::Clean).await;
    t.reconcile(&mut coord, false).await.unwrap();
    let jobs = t.jobs().await;
    let mut run = t.run(&jobs[1]).await;
    run.status = BuildStatus::Running;
    runs::run_put(bus, &run).await.unwrap();
    t.review(7, &t.r.head, Verdict::Findings).await;
    t.review(8, &t.b, Verdict::Findings).await;
    t.reconcile(&mut coord, false).await.unwrap();
    assert_eq!(t.snapshot().await["targets"], json!([]));
    assert_eq!(
        t.run(&jobs[0]).await.reason.as_deref(),
        Some(runs::SUPERSEDED)
    );
    bus.builder_del("parked").await.unwrap();
    let fx = t.queue_forge(false);
    fx.api.set(|r| r.issue(8).closed = true);
    t.look(&mut Coordinator::default(), &fx).await.unwrap();
    assert_eq!(t.snapshot().await["stopping"], json!([run.id]));
    run.status = BuildStatus::Stopped;
    runs::run_put(bus, &run).await.unwrap();
    t.look(&mut coord, &fx).await.unwrap();
    let record: Value = serde_json::from_str(
        &bus.state_get("gate.ahead.demo")
            .await
            .unwrap()
            .unwrap()
            .value,
    )
    .unwrap();
    assert_eq!(record["running"], json!({}));
    assert_eq!(t.snapshot().await["stopping"], json!([]));
    t.r.stop().await;
}

#[tokio::test]
async fn landing_cancels_the_queued_leader_and_closure_stops_the_running_survivor() {
    let mut t = Rig::start(false).await;
    let mut coord = Coordinator::default();
    t.review(7, &t.r.head, Verdict::Clean).await;
    t.review(8, &t.b, Verdict::Clean).await;
    t.reconcile(&mut coord, false).await.unwrap();
    let jobs = t.jobs().await;
    let mut run = t.run(&jobs[1]).await;
    run.status = BuildStatus::Running;
    runs::run_put(&t.r.b, &run).await.unwrap();
    t.main = t.land(&t.main, &t.r.head);
    t.reconcile(&mut coord, true).await.unwrap();
    assert_eq!(t.run(&jobs[0]).await.status, BuildStatus::NotRun);
    assert_eq!(t.run(&jobs[0]).await.reason.as_deref(), Some(runs::CLOSED));
    assert_eq!(t.run(&jobs[1]).await.status, BuildStatus::Running);
    let fx = t.queue_forge(true);
    fx.api.set(|r| r.issue(8).closed = true);
    t.look(&mut coord, &fx).await.unwrap();
    assert_eq!(t.snapshot().await["stopping"], json!([jobs[1].id]));
    assert_eq!(t.jobs().await.len(), 2);
    t.r.stop().await;
}

#[tokio::test]
async fn carried_same_patch_review_joins_behind_the_existing_car_after_a_pass() {
    let mut t = Rig::start(false).await;
    let mut builder = super::super::train::parked_builder(&t.r).await;
    builder.busy = 0;
    t.r.b.builder_put(&builder).await.unwrap();
    let seed = &t.r.seed;
    // Main and the reviewed branch touch opposite ends of the same file.
    let base = commit_on(
        seed,
        "main",
        &t.main,
        "rule",
        "one\na\nb\nc\nd\ne\nf\ng\nlast\n",
    );
    let reviewed = commit_on(
        seed,
        "feature",
        &base,
        "rule",
        "pr\na\nb\nc\nd\ne\nf\ng\nlast\n",
    );
    t.main = commit_on(
        seed,
        "main",
        &base,
        "rule",
        "one\na\nb\nc\nd\ne\nf\ng\nnew\n",
    );
    git(seed, &["checkout", "feature"]);
    git(seed, &["merge", "--no-edit", "main"]);
    git(seed, &["push", "origin", "feature"]);
    t.r.head = git(seed, &["rev-parse", "HEAD"]);
    let tree = git(seed, &["rev-parse", "HEAD^{tree}"]);
    t.review(7, &reviewed, Verdict::Clean).await;
    t.review(8, &t.b, Verdict::Clean).await;
    assert!(matches!(
        t.gate(&t.main, 7).await,
        VerdictState::Building(_)
    ));
    let mut coord = Coordinator::default();
    t.reconcile(&mut coord, false).await.unwrap();
    let before = t.snapshot().await;
    assert_eq!(before["targets"], json!([{"pr":8,"expected":t.b}]));
    let jobs = t.jobs().await;
    assert_eq!(jobs.len(), 1);
    assert_eq!(jobs[0].issue, 7);
    t.finish(&jobs[0], &json!(tree), BuildStatus::Pass).await;
    t.reconcile(&mut coord, false).await.unwrap();
    let after = t.snapshot().await;
    assert_eq!(before["positions"][0], after["positions"][0]);
    assert_ne!(after["positions"][1]["tree"], tree);
    assert_eq!(
        after["targets"],
        json!([
            {"pr":8,"expected":t.b}, {"pr":7,"expected":t.r.head}
        ])
    );
    let jobs = t.jobs().await;
    assert_eq!(jobs.len(), 2);
    assert_eq!(jobs[1].issue, 8);
    assert_eq!(jobs[1].base.as_ref(), Some(&t.main));
    t.finish(&jobs[1], &after["positions"][0]["tree"], BuildStatus::Pass)
        .await;
    t.reconcile(&mut Coordinator::default(), false)
        .await
        .unwrap();
    let jobs = t.jobs().await;
    assert_eq!(jobs[2].issue, 7);
    assert_eq!(jobs[2].train_base, [t.main.clone(), t.b.clone()]);
    t.r.stop().await;
}

#[tokio::test]
async fn clean_receipts_drive_replacements_and_a_landing_preserves_running_work() {
    let mut t = Rig::start(false).await;
    let mut coord = Coordinator::default();
    let mut builder = super::super::train::parked_builder(&t.r).await;
    t.review(7, &t.r.head, Verdict::Clean).await;
    t.reconcile(&mut coord, false).await.unwrap();
    assert!(t.jobs().await.is_empty());
    // Same receipt and main. The first free slot must suffice even before
    // there's a second candidate or a manual gate.
    builder.busy = 0;
    t.r.b.builder_put(&builder).await.unwrap();
    t.reconcile(&mut coord, false).await.unwrap();
    let first = t.jobs().await;
    assert_eq!(first.len(), 1);
    assert_eq!(first[0].issue, 7);
    assert_eq!(first[0].base.as_ref(), Some(&t.main));
    assert!(first[0].at_ready);
    t.review(8, &t.b, Verdict::Clean).await;
    // The queued request already owns the advertised slot. A repeated
    // idle heartbeat cannot spend it again, even after a restart.
    t.r.b.builder_put(&builder).await.unwrap();
    t.reconcile(&mut coord, false).await.unwrap();
    assert_eq!(t.jobs().await.len(), 1);
    let waiting = t.ask("8").await;
    assert!(waiting.awaiting_refill);
    assert!(matches!(
        waiting.positions[0].states[0].1,
        VerdictState::Missing(_)
    ));
    let mut leader = t.run(&first[0]).await;
    leader.status = BuildStatus::Running;
    runs::run_put(&t.r.b, &leader).await.unwrap();
    builder.slots = 2;
    builder.busy = 1;
    t.r.b.builder_put(&builder).await.unwrap();
    let mut other = Coordinator::default();
    let (a, b) = tokio::join!(
        t.reconcile(&mut coord, false),
        t.reconcile(&mut other, false)
    );
    assert!(a.is_ok() || b.is_ok(), "{a:?} {b:?}");
    let jobs = t.jobs().await;
    assert_eq!(jobs.iter().map(|j| j.issue).collect::<Vec<_>>(), [7, 8]);
    assert_eq!(jobs[0].id, first[0].id);
    assert_eq!(jobs[1].train_base, [t.main.clone(), t.r.head.clone()]);
    let started = t.ask("8").await;
    assert!(!started.awaiting_refill);
    assert!(
        matches!(&started.positions[0].states[0].1, VerdictState::Building(id) if id == &jobs[1].id)
    );
    let two = t.snapshot().await;
    t.finish(&jobs[0], &two["positions"][0]["tree"], BuildStatus::Pass)
        .await;
    builder.busy = 0;
    t.r.b.builder_put(&builder).await.unwrap();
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
    let stale = t.ask("8").await;
    assert!(stale.awaiting_refill && stale.positions.is_empty());
    assert!(stale.stopped.unwrap().contains("refresh"));
    t.reconcile(&mut coord, true).await.unwrap();
    assert_eq!(t.jobs().await.len(), 3);
    assert_eq!(t.run(&jobs[2]).await.status, BuildStatus::Queued);
    t.finish(&jobs[1], &three["positions"][1]["tree"], BuildStatus::Pass)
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
async fn only_the_current_tree_can_fail_and_a_new_receipt_alone_cannot_readmit_it() {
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
    assert_ne!(
        first["positions"][2]["tree"],
        second["positions"][1]["tree"]
    );
    t.finish(&jobs[2], &first["positions"][2]["tree"], BuildStatus::Fail)
        .await;
    t.reconcile(&mut coord, false).await.unwrap();
    assert_eq!(second, t.snapshot().await);
    let notes = || t.r.b.read_page(std::slice::from_ref(&author), 1, 10);
    assert!(notes().await.unwrap().0.is_empty());
    let jobs = t.jobs().await;
    assert_eq!(jobs.len(), 4);
    t.finish(&jobs[3], &second["positions"][1]["tree"], BuildStatus::Fail)
        .await;
    // The same head can become ineligible while the follower is failing.
    t.race(&mut coord, 7, &t.r.head, 1, "hold").await;
    assert_eq!(second, t.snapshot().await);
    assert!(notes().await.unwrap().0.is_empty());
    t.reconcile(&mut coord, false).await.unwrap();
    t.reconcile(&mut Coordinator::default(), false)
        .await
        .unwrap();
    assert!(t.snapshot().await["positions"][1].is_null());
    let inbox = notes().await.unwrap().0;
    assert_eq!(inbox.len(), 1);
    assert!(inbox[0].note.body.contains(&jobs[3].id));
    let expected_on = format!(
        "on main {} + #7 {}",
        crate::short(&t.main),
        crate::short(&t.r.head)
    );
    assert!(
        inbox[0].note.body.contains(&expected_on),
        "{}",
        inbox[0].note.body
    );
    t.review(9, &t.c, Verdict::Clean).await;
    t.reconcile(&mut coord, false).await.unwrap();
    assert_eq!(
        t.snapshot().await["positions"],
        json!([second["positions"][0]])
    );
    // A later car now owns the second place. A pass on main lets the
    // ejected PR join behind it, without reusing that pass on the stack.
    t.b = commit_on(&t.r.seed, "b", &t.b, "fix", "fixed");
    t.review(8, &t.b, Verdict::Clean).await;
    t.reconcile(&mut coord, false).await.unwrap();
    let before = t.snapshot().await;
    let alone = t.ask("9").await;
    let jobs = t.jobs().await;
    let job = jobs.last().unwrap();
    assert_eq!(job.issue, 9);
    assert_eq!(job.base.as_ref(), Some(&t.main));
    t.finish(job, &json!(alone.positions[0].tree), BuildStatus::Pass)
        .await;
    t.reconcile(&mut Coordinator::default(), false)
        .await
        .unwrap();
    let after = t.snapshot().await;
    assert_eq!(
        &after["positions"].as_array().unwrap()[..2],
        before["positions"].as_array().unwrap()
    );
    assert_eq!(after["targets"][2]["pr"], 9);
    assert_ne!(after["positions"][2]["tree"], alone.positions[0].tree);
    assert_eq!(notes().await.unwrap().0.len(), 1);
    t.r.stop().await;
}

#[tokio::test]
async fn merge_only_keeps_its_place_but_a_new_tree_or_a_hold_joins_last() {
    // A carried review needs the forge's own comparison of the reviewed
    // parent and main, in addition to the automatic tree in the scratch.
    let updated = |t: &Rig, parent: &str| {
        let fx = t.queue_forge(false);
        fx.api.set(|r| {
            r.commit(parent, &t.r.m1);
            r.commit(&t.main, &t.r.m1);
            for rev in [parent, &t.main, &t.r.m1] {
                r.root_from_git(&t.r.seed, rev, rev);
            }
        });
        fx
    };
    let mut t = Rig::start(false).await;
    let mut coord = Coordinator::default();
    t.review(7, &t.r.head, Verdict::Clean).await;
    t.review(8, &t.b, Verdict::Clean).await;
    t.reconcile(&mut coord, false).await.unwrap();
    let old = t.snapshot().await;
    git(&t.r.seed, &["checkout", "-B", "feature", &t.r.head]);
    git(&t.r.seed, &["merge", "--no-edit", "main"]);
    git(&t.r.seed, &["push", "origin", "feature"]);
    let reviewed = t.r.head.clone();
    t.r.head = git(&t.r.seed, &["rev-parse", "HEAD"]);
    t.look(&mut coord, &updated(&t, &reviewed)).await.unwrap();
    let merge = t.snapshot().await;
    assert_eq!(merge["targets"][0]["expected"], t.r.head);
    assert_eq!(merge["positions"][0]["tree"], old["positions"][0]["tree"]);
    assert_eq!(merge["positions"][1]["tree"], old["positions"][1]["tree"]);
    assert_eq!(t.jobs().await.len(), 2);

    t.r.head = commit_on(&t.r.seed, "feature", &t.r.head, "change", "changed");
    t.review(7, &t.r.head, Verdict::Clean).await;
    t.review(8, &t.b, Verdict::Clean).await;
    t.reconcile(&mut coord, false).await.unwrap();
    let changed = t.snapshot().await;
    assert_eq!(changed["targets"][0]["pr"], 8);
    assert_eq!(changed["targets"][1]["pr"], 7);
    // Recover the H1 order when the coordinator died before checkpoint.
    t.r.b
        .state_put("coord.ahead.demo", &merge.to_string())
        .await
        .unwrap();
    // The new front merges main before recovery. Its old place behind
    // #7 had a different tree, so only H1 can prove this is the same one.
    git(&t.r.seed, &["checkout", "b"]);
    git(&t.r.seed, &["merge", "--no-edit", "main"]);
    git(&t.r.seed, &["push", "origin", "b"]);
    let reviewed = t.b.clone();
    t.b = git(&t.r.seed, &["rev-parse", "HEAD"]);
    t.review(9, &t.c, Verdict::Clean).await;
    t.look(&mut Coordinator::default(), &updated(&t, &reviewed))
        .await
        .unwrap();
    let restarted = t.snapshot().await;
    assert_eq!(restarted["targets"][0]["expected"], t.b);
    for i in 0..2 {
        assert_eq!(
            restarted["positions"][i]["tree"],
            changed["positions"][i]["tree"]
        );
    }
    let held = updated(&t, &reviewed);
    held.api.set(|r| r.set_labels(8, &["hold"]));
    t.look(&mut coord, &held).await.unwrap();
    let without = t.snapshot().await;
    assert_eq!(without["targets"].as_array().unwrap().len(), 2);
    t.look(&mut Coordinator::default(), &updated(&t, &reviewed))
        .await
        .unwrap();
    let released = t.snapshot().await;
    assert_eq!(
        &released["positions"].as_array().unwrap()[..2],
        without["positions"].as_array().unwrap()
    );
    assert_eq!(released["targets"][2]["pr"], 8);
    t.r.stop().await;
}

#[tokio::test]
async fn an_ejected_pr_rejoins_behind_the_survivors_on_a_new_head() {
    let mut t = Rig::start(false).await;
    let mut coord = Coordinator::default();
    t.review(7, &t.r.head, Verdict::Clean).await;
    t.review(8, &t.b, Verdict::Clean).await;
    t.reconcile(&mut coord, false).await.unwrap();
    let old = t.snapshot().await;
    t.finish(
        &t.jobs().await[0],
        &old["positions"][0]["tree"],
        BuildStatus::Fail,
    )
    .await;
    t.reconcile(&mut coord, false).await.unwrap();
    let survivor = t.snapshot().await;
    assert_eq!(survivor["targets"], json!([old["targets"][1]]));
    // A new receipt at the failed head alone does not readmit it.
    t.review(7, &t.r.head, Verdict::Clean).await;
    t.reconcile(&mut coord, false).await.unwrap();
    assert_eq!(t.snapshot().await["targets"], survivor["targets"]);
    // A new head does (hgl-ai#2617), with no standalone pass. It is gated
    // on its stacked base behind the survivor, not on main alone.
    let failed = t.r.head.clone();
    t.r.head = commit_on(&t.r.seed, "feature", &failed, "fix", "fixed");
    t.review(7, &t.r.head, Verdict::Clean).await;
    t.reconcile(&mut coord, false).await.unwrap();
    let joined = t.snapshot().await;
    assert_eq!(joined["positions"][0], survivor["positions"][0]);
    assert_eq!(joined["targets"][1]["expected"], t.r.head);
    let alone = git(
        &t.r.seed,
        &["merge-tree", "--write-tree", &t.main, &t.r.head],
    );
    assert_ne!(joined["positions"][1]["tree"], alone);
    let job = t.jobs().await.last().unwrap().clone();
    assert_eq!(job.issue, 7);
    assert_eq!(job.train_base, [t.main.clone(), t.b.clone()]);
    // Failing there ejects it again; the survivor keeps its place and job.
    t.finish(&job, &joined["positions"][1]["tree"], BuildStatus::Fail)
        .await;
    t.reconcile(&mut coord, false).await.unwrap();
    assert_eq!(t.snapshot().await["targets"], survivor["targets"]);

    // A path-exempt fix returns on its new head and skips its build.
    t.s.gates.get_mut("demo").unwrap().verdicts_skip_paths = vec!["^notes".into()];
    t.r.head = commit_on(&t.r.seed, "feature", &t.main, "notes", "docs");
    t.review(7, &t.r.head, Verdict::Clean).await;
    t.reconcile(&mut coord, false).await.unwrap();
    let skipped = t.snapshot().await;
    assert_eq!(skipped["positions"][1]["head"], t.r.head);
    assert_eq!(skipped["positions"][1]["skip"], true);
    t.r.stop().await;
}

#[tokio::test]
async fn a_carried_receipt_cannot_readmit_an_ejected_merge_only_head() {
    let mut t = Rig::start(false).await;
    let mut coord = Coordinator::default();
    t.review(7, &t.r.head, Verdict::Clean).await;
    t.review(8, &t.b, Verdict::Clean).await;
    t.reconcile(&mut coord, false).await.unwrap();
    let old = t.snapshot().await;
    t.finish(
        &t.jobs().await[1],
        &old["positions"][1]["tree"],
        BuildStatus::Fail,
    )
    .await;
    t.reconcile(&mut coord, false).await.unwrap();
    t.review(9, &t.c, Verdict::Clean).await;
    t.reconcile(&mut coord, false).await.unwrap();
    let survivors = t.snapshot().await;
    assert_eq!(
        survivors["targets"],
        json!([old["targets"][0], {"pr":9,"expected":t.c}])
    );

    // Merging main carries #8's original review, even with a new standalone pass.
    git(&t.r.seed, &["checkout", "b"]);
    git(&t.r.seed, &["merge", "--no-edit", "main"]);
    git(&t.r.seed, &["push", "origin", "b"]);
    t.b = git(&t.r.seed, &["rev-parse", "HEAD"]);
    assert_ne!(old["targets"][1]["expected"], t.b);
    let tree = git(&t.r.seed, &["rev-parse", "HEAD^{tree}"]);
    t.pass(8, t.r.name, &t.b, &t.main, &tree).await;
    t.reconcile(&mut Coordinator::default(), false)
        .await
        .unwrap();
    assert_eq!(t.snapshot().await["targets"], survivors["targets"]);
    t.review(8, &t.b, Verdict::Clean).await;
    t.reconcile(&mut coord, false).await.unwrap();
    let returned = t.snapshot().await;
    assert_eq!(returned["targets"][2]["expected"], t.b);
    assert_eq!(
        &returned["positions"].as_array().unwrap()[..2],
        survivors["positions"].as_array().unwrap()
    );
    t.r.stop().await;
}

#[tokio::test]
async fn waiting_for_an_open_ancestor_protects_the_independent_prefix() {
    let mut t = Rig::start(false).await;
    t.r.head = commit_on(&t.r.seed, "feature", &t.b, "child", "dependent");
    t.review(7, &t.r.head, Verdict::Clean).await;
    t.review(9, &t.c, Verdict::Clean).await;
    let mut coord = Coordinator::default();
    t.reconcile(&mut coord, false).await.unwrap();
    let before = t.snapshot().await;
    assert_eq!(before["targets"], json!([{"pr":9,"expected":t.c}]));
    t.review(8, &t.b, Verdict::Clean).await;
    t.reconcile(&mut coord, false).await.unwrap();
    let after = t.snapshot().await;
    assert_eq!(before["positions"][0], after["positions"][0]);
    assert_eq!(after["targets"][1]["pr"], 8);
    assert_eq!(after["targets"][2]["pr"], 7);
    // A held duplicate of the predecessor cannot require a second copy
    // of a commit the prefix already contains.
    t.c.clone_from(&t.b);
    t.review(9, &t.c, Verdict::Clean).await;
    let held = t.queue_forge(false);
    held.api.set(|r| r.set_labels(9, &["hold"]));
    t.look(&mut coord, &held).await.unwrap();
    assert_eq!(
        t.snapshot().await["targets"],
        json!([
            {"pr":8,"expected":t.b}, {"pr":7,"expected":t.r.head}
        ])
    );
    t.r.stop().await;
}

#[tokio::test]
async fn a_later_review_of_the_winning_sibling_keeps_the_independent_base() {
    let mut t = Rig::start(false).await;
    let parent = t.b.clone();
    t.r.head = commit_on(&t.r.seed, "feature", &parent, "left", "left");
    t.b = commit_on(&t.r.seed, "b", &parent, "right", "right");
    t.review(8, &t.b, Verdict::Clean).await;
    t.review(9, &t.c, Verdict::Clean).await;
    let mut coord = Coordinator::default();
    t.reconcile(&mut coord, false).await.unwrap();
    let before = t.snapshot().await;
    assert_eq!(before["targets"], json!([{"pr":9,"expected":t.c}]));
    t.review(7, &t.r.head, Verdict::Clean).await;
    t.reconcile(&mut coord, false).await.unwrap();
    let after = t.snapshot().await;
    assert_eq!(after["positions"][0], before["positions"][0]);
    assert_eq!(after["targets"][1]["pr"], 7);
    assert_eq!(after["targets"][2]["pr"], 8);
    t.r.stop().await;
}

#[tokio::test]
async fn equal_heads_wait_for_the_lower_pr_without_rebasing_the_independent_car() {
    let mut t = Rig::start(false).await;
    t.b.clone_from(&t.r.head);
    t.review(8, &t.b, Verdict::Clean).await;
    t.review(9, &t.c, Verdict::Clean).await;
    let mut coord = Coordinator::default();
    t.reconcile(&mut coord, false).await.unwrap();
    let before = t.snapshot().await;
    assert_eq!(before["targets"], json!([{"pr":9,"expected":t.c}]));

    t.review(7, &t.r.head, Verdict::Clean).await;
    t.reconcile(&mut coord, false).await.unwrap();
    let after = t.snapshot().await;
    assert_eq!(
        after["targets"],
        json!([
            {"pr":9,"expected":t.c},
            {"pr":7,"expected":t.r.head},
            {"pr":8,"expected":t.b}
        ])
    );
    assert_eq!(after["positions"][0], before["positions"][0]);
    t.r.stop().await;
}

#[tokio::test]
async fn identical_dispatch_pins_still_checkpoint_a_return_before_the_next_join() {
    let t = Rig::start(false).await;
    let bus = &t.r.b;
    let mut coord = Coordinator::default();
    t.review(8, &t.b, Verdict::Clean).await;
    t.reconcile(&mut coord, false).await.unwrap();
    let mut checkpoint = t.snapshot().await;
    t.review(9, &t.c, Verdict::Clean).await;
    t.reconcile(&mut coord, false).await.unwrap();
    let two = t.snapshot().await;
    let revision = two["queue_revision"].as_u64().unwrap();
    // H1 has both pins, the coordinator stopped at the ejection write.
    let (stream, _, through) = bus.notes_window().await.unwrap();
    checkpoint["failed"]["9"] = json!({
        "ejected_at":revision, "through":through, "stream":stream, "head":t.c,
        "seen":["failed"], "pending":{"failed":{"tree":two["positions"][1]["tree"]}}
    });
    bus.state_put("coord.ahead.demo", &checkpoint.to_string())
        .await
        .unwrap();
    t.review(9, &t.c, Verdict::Clean).await;
    let alone = git(&t.r.seed, &["merge-tree", "--write-tree", &t.main, &t.c]);
    t.pass(9, t.r.name, &t.c, &t.main, &alone).await;
    t.reconcile(&mut coord, false).await.unwrap();
    let returned = t.snapshot().await;
    assert_eq!(returned["targets"], two["targets"]);
    assert!(returned["queue_revision"].as_u64().unwrap() > revision);
    // Lose the coordinator checkpoint again. A smaller PR cannot cut in.
    bus.state_put("coord.ahead.demo", &checkpoint.to_string())
        .await
        .unwrap();
    t.review(7, &t.r.head, Verdict::Clean).await;
    t.reconcile(&mut Coordinator::default(), false)
        .await
        .unwrap();
    let mut three = t.snapshot().await;
    assert_eq!(three["targets"][1]["pr"], 9);
    assert_eq!(three["targets"][2]["pr"], 7);
    // Simulate upgrade with the undelivered notice the old coordinator
    // kept after readmission when no author could be found.
    let f = &mut three["failed"]["9"];
    assert!(f["pending"]["failed"].is_object());
    for key in ["ejected_at", "readmitted", "rejected"] {
        f.as_object_mut().unwrap().remove(key);
    }
    bus.state_put("coord.ahead.demo", &three.to_string())
        .await
        .unwrap();
    // Treat a pending legacy notice as an ejection. With its own pass
    // and a later clean receipt, #9 joins behind #7.
    t.review(9, &t.c, Verdict::Clean).await;
    t.reconcile(&mut Coordinator::default(), false)
        .await
        .unwrap();
    assert_eq!(
        t.snapshot().await["targets"],
        json!([
            three["targets"][0],
            three["targets"][2],
            three["targets"][1]
        ])
    );
    // An identical legacy pin can instead be the interrupted ejection.
    // A receipt after the checkpoint cannot prove a completed return.
    three["failed"]["9"]["through"] = json!(bus.notes_window().await.unwrap().2);
    bus.verdict_del(&hgl_ai_proto::build::verdict_key(
        "demo",
        9,
        t.r.name,
        &t.c,
        &t.main,
        t.r.rev().await,
    ))
    .await
    .unwrap();
    bus.state_put("coord.ahead.demo", &three.to_string())
        .await
        .unwrap();
    t.review(9, &t.c, Verdict::Clean).await;
    let held = t.queue_forge(false);
    held.api.set(|r| r.set_labels(8, &["hold"]));
    t.look(&mut Coordinator::default(), &held).await.unwrap();
    assert_eq!(t.snapshot().await["targets"], json!([three["targets"][2]]));
    t.r.stop().await;
}

#[tokio::test]
async fn a_prefix_failure_invalidates_a_cached_rejection_before_the_next_join() {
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
    let alone = git(&t.r.seed, &["merge-tree", "--write-tree", &t.main, &t.b]);
    t.pass(8, t.r.name, &t.b, &t.main, &alone).await;
    t.review(8, &t.b, Verdict::Clean).await;
    t.reconcile(&mut coord, false).await.unwrap();
    let rejected = t.snapshot().await;
    assert_eq!(rejected["targets"], json!([old["targets"][0]]));
    assert_eq!(
        rejected["failed"]["8"]["rejected"]["tree"],
        old["positions"][1]["tree"]
    );
    t.finish(&jobs[0], &old["positions"][0]["tree"], BuildStatus::Fail)
        .await;
    t.review(9, &t.c, Verdict::Clean).await;
    t.reconcile(&mut Coordinator::default(), false)
        .await
        .unwrap();
    let after = t.snapshot().await;
    assert_eq!(
        after["targets"],
        json!([old["targets"][1], {"pr":9,"expected":t.c}])
    );
    assert_eq!(after["positions"][0]["tree"], alone);
    t.r.stop().await;
}

#[tokio::test]
async fn retry_incomplete_projections_and_reconcile_an_interrupted_replacement() {
    let mut t = Rig::start(false).await;
    let mut coord = Coordinator::default();
    let bus = &t.r.b;
    let mut builder = Rig::idle_builder(&t.r).await;
    builder.projected_bases = false;
    bus.builder_put(&builder).await.unwrap();
    t.review(7, &t.r.head, Verdict::Clean).await;
    t.review(8, &t.b, Verdict::Clean).await;
    // Candidate read, projection, eligibility confirmation, then final pin read.
    t.race(&mut coord, 8, &t.b, 3, "draft").await;
    assert!(bus.state_get("coord.ahead.demo").await.unwrap().is_none());
    t.reconcile(&mut coord, false).await.unwrap();
    assert_eq!(t.jobs().await.len(), 1);
    builder.projected_bases = true;
    bus.builder_put(&builder).await.unwrap();
    t.reconcile(&mut coord, false).await.unwrap();
    assert_eq!(t.jobs().await.len(), 2);
    let two = t.snapshot().await;
    t.review(9, &t.c, Verdict::Clean).await;
    t.reconcile(&mut coord, false).await.unwrap();
    let jobs = t.jobs().await;
    assert_eq!(jobs.len(), 3);
    bus.state_put("coord.ahead.demo", &two.to_string())
        .await
        .unwrap();
    t.review(9, &t.c, Verdict::Findings).await;
    t.reconcile(&mut Coordinator::default(), false)
        .await
        .unwrap();
    assert_eq!(t.run(&jobs[2]).await.status, BuildStatus::NotRun);
    assert_eq!(t.jobs().await.len(), 3);

    t.s.gates.get_mut("demo").unwrap().verdicts_skip_paths = vec![".*".into()];
    t.reconcile(&mut coord, false).await.unwrap();
    assert_eq!(t.run(&jobs[1]).await.status, BuildStatus::NotRun);
    assert_eq!(t.snapshot().await["positions"][1]["skip"], true);
    t.r.stop().await;
}

async fn unsent_follower(t: &Rig) -> (Value, &'static str) {
    let bus = &t.r.b;
    let mut builder = Rig::idle_builder(&t.r).await;
    builder.projected_bases = false;
    bus.builder_put(&builder).await.unwrap();
    t.review(7, &t.r.head, Verdict::Clean).await;
    t.review(8, &t.b, Verdict::Clean).await;
    t.reconcile(&mut Coordinator::default(), false)
        .await
        .unwrap();
    let checkpoint = t.snapshot().await;
    let record: Value = serde_json::from_str(
        &bus.state_get("gate.ahead.demo")
            .await
            .unwrap()
            .unwrap()
            .value,
    )
    .unwrap();
    let mut missing = Vec::new();
    for pair in record["pairs"].as_array().unwrap() {
        let key = pair.as_str().unwrap();
        if bus.state_get(key).await.unwrap().is_none() {
            missing.push(key);
        }
    }
    assert_eq!(missing.len(), 1);
    assert_eq!(t.jobs().await.len(), 1);
    builder.projected_bases = true;
    bus.builder_put(&builder).await.unwrap();
    // Stop H1's retry after saving the intent but before publishing the job.
    let id = "20261212-120000-7abcde";
    let intent = json!({
        "asked": {"head": t.b, "main": checkpoint["positions"][1]["base"],
            "recipe": checkpoint["recipe"], "id": id, "builder": builder.label, "asks": 1},
        "pr": 8, "repo": "demo", "name": t.r.name,
        "sent": false, "asked_ahead": true, "ahead_priority": true
    });
    bus.state_put(missing[0], &intent.to_string())
        .await
        .unwrap();
    (checkpoint, id)
}

#[tokio::test]
async fn restart_finishes_an_unsent_follower_with_the_same_online_builder_and_id() {
    let t = Rig::start(false).await;
    let (checkpoint, id) = unsent_follower(&t).await;
    // The queued summary is durable, the build note is not.
    let mut pending = t.run(&t.jobs().await[0]).await;
    pending.id = id.into();
    pending.issue = Some(8);
    pending.head = Some(t.b.clone());
    pending.base = Some(checkpoint["positions"][1]["base"].as_str().unwrap().into());
    runs::run_put(&t.r.b, &pending).await.unwrap();
    let mut builder = super::super::train::parked_builder(&t.r).await;
    assert!(t.ask("8").await.awaiting_refill);
    builder.state = "draining".into();
    t.r.b.builder_put(&builder).await.unwrap();
    let blocked = t.ask("8").await;
    assert!(!blocked.awaiting_refill);
    assert!(
        matches!(&blocked.positions[0].states[0].1, VerdictState::Missing(Some(why)) if why.contains("parked"))
    );
    Rig::idle_builder(&t.r).await;
    for _ in 0..2 {
        t.reconcile(&mut Coordinator::default(), false)
            .await
            .unwrap();
    }
    let jobs = t.jobs().await;
    assert_eq!(jobs.len(), 2);
    assert_eq!(jobs[1].id, id);
    assert_eq!(jobs[1].train_base, [t.main.clone(), t.r.head.clone()]);
    assert_eq!(checkpoint, t.snapshot().await);
    t.r.stop().await;
}

#[tokio::test]
async fn approved_front_survives_a_hold_restart_and_competing_manual_gates() {
    let t = Rig::start(false).await;
    let bus = &t.r.b;
    // A protected standalone pass already exists for the future front.
    let front = t.ask_draft(8).await.positions.remove(0);
    let protected = &t.jobs().await[0];
    t.finish(protected, &json!(front.tree), BuildStatus::Pass)
        .await;
    for (pr, head) in [(7, &t.r.head), (8, &t.b), (9, &t.c)] {
        t.review(pr, head, Verdict::Clean).await;
    }
    let held = t.queue_forge(false);
    held.api.set(|r| r.set_labels(9, &["hold"]));
    t.look(&mut Coordinator::default(), &held).await.unwrap();
    let old = t.snapshot().await;
    let jobs = t.jobs().await;
    assert_eq!(jobs.len(), 3);
    let mut running = t.run(&jobs[1]).await;
    running.status = BuildStatus::Running;
    runs::run_put(bus, &running).await.unwrap();

    crate::train::edit_order(
        &held.gh,
        &held.s,
        bus,
        "demo",
        crate::train::OrderEdit::Set(vec![9, 8, 7]),
    )
    .await
    .unwrap();
    let stale = t.poll(&mut Queue::default(), &held, "7 8").await.unwrap();
    assert!(
        stale.awaiting_refill && stale.positions.is_empty(),
        "{stale:?}"
    );
    assert!(stale.messages.iter().any(|m| m.contains("order changed")));
    t.look(&mut Coordinator::default(), &held).await.unwrap();
    let next = t.snapshot().await;
    assert_eq!(
        next["targets"],
        json!([
            {"pr":8,"expected":t.b}, {"pr":7,"expected":t.r.head}
        ])
    );
    assert_eq!(next["positions"][0]["tree"], front.tree);
    assert_eq!(next["positions"][0]["base"], t.main);
    assert_ne!(next["positions"][1]["tree"], old["positions"][0]["tree"]);
    assert_eq!(t.run(&jobs[1]).await.status, BuildStatus::Running);
    assert_eq!(t.run(&jobs[2]).await.status, BuildStatus::NotRun);
    let updated = t.jobs().await;
    assert_eq!(updated.len(), 4);
    assert_eq!(updated[3].issue, 7);
    assert_eq!(updated[3].train_base, [t.main.clone(), t.b.clone()]);

    // Replacement committed, checkpoint lost. A restart must adopt its IDs.
    bus.state_put("coord.ahead.demo", &old.to_string())
        .await
        .unwrap();
    t.look(&mut Coordinator::default(), &held).await.unwrap();
    let (mut first, mut second) = (Queue::default(), Queue::default());
    let (joined, rejected) = tokio::join!(
        t.poll(&mut first, &held, "8 7"),
        t.poll(&mut second, &held, "7 8")
    );
    let (joined, rejected) = (joined.unwrap(), rejected.unwrap());
    assert!(rejected.stopped.unwrap().contains("order differs"));
    assert!(
        joined
            .messages
            .iter()
            .any(|m| m.contains("Approved order has #9"))
    );
    assert!(
        matches!(&joined.positions[0].states[0].1, VerdictState::Pass(raw) if raw.contains(&protected.id))
    );
    assert!(
        matches!(&joined.positions[1].states[0].1, VerdictState::Building(id) if id == &updated[3].id)
    );
    assert_eq!(t.jobs().await.len(), 4);
    assert_eq!(t.snapshot().await, next);
    t.r.stop().await;
}

#[tokio::test]
async fn order_edit_cannot_cross_manual_publication_and_matching_tail_keeps_its_job() {
    let t = Rig::start(false).await;
    let bus = &t.r.b;
    let fx = t.queue_forge(false);
    let edit = || {
        crate::train::edit_order(
            &fx.gh,
            &fx.s,
            bus,
            "demo",
            crate::train::OrderEdit::Set(vec![8]),
        )
    };
    let pause = bus.pause_write_fixture(&builder_inbox("parked").unwrap().subject(), 0);
    let mut manual = Box::pin(t.ask_draft(7));
    tokio::select! {
        _ = pause.wait() => {}
        report = &mut manual => panic!("manual gate missed publication barrier: {report:?}"),
    }
    assert!(matches!(edit().await, Err(crate::Error::Locked(_))));
    assert!(
        crate::train::preferred_order(bus, "demo")
            .await
            .unwrap()
            .is_empty()
    );
    let (report, _) = tokio::join!(manual, pause.wait());
    assert!(report.stopped.is_none());
    for (pr, head) in [(7, &t.r.head), (8, &t.b), (9, &t.c)] {
        t.review(pr, head, Verdict::Clean).await;
    }
    let mut coordinator = Coordinator::default();
    t.look(&mut coordinator, &fx).await.unwrap();
    let before = t.snapshot().await;
    let tail = &t.jobs().await[2];
    assert_eq!(tail.issue, 9);
    // A malformed edit must not fall back to the persisted places.
    bus.state_put("train.order.demo", "8 8").await.unwrap();
    assert!(matches!(
        t.look(&mut coordinator, &fx).await,
        Err(crate::Error::Invalid(_))
    ));
    assert!(matches!(
        t.poll(&mut Queue::default(), &fx, "8").await,
        Err(crate::Error::Invalid(_))
    ));
    assert_eq!(t.snapshot().await, before);
    assert_eq!(t.jobs().await.len(), 3);
    edit().await.unwrap();
    t.look(&mut coordinator, &fx).await.unwrap();
    let after = t.snapshot().await;
    assert_eq!(after["targets"][0]["pr"], 8);
    assert_eq!(after["targets"][1]["pr"], 7);
    assert_ne!(
        after["positions"][2]["base"],
        before["positions"][2]["base"]
    );
    assert_eq!(
        after["positions"][2]["tree"],
        before["positions"][2]["tree"]
    );
    let joined = t.ask("9").await;
    assert!(
        matches!(&joined.positions[0].states[0].1, VerdictState::Building(id) if id == &tail.id)
    );
    assert_eq!(t.run(tail).await.status, BuildStatus::Queued);
    assert_eq!(t.jobs().await.iter().filter(|j| j.issue == 9).count(), 1);
    t.r.stop().await;
}

#[tokio::test]
async fn strict_ancestry_overrides_receipt_order_and_divergence_breaks_the_cycle() {
    let mut t = Rig::start(false).await;
    let parent = t.b.clone();
    t.r.head = commit_on(&t.r.seed, "feature", &parent, "child", "child");
    t.r.b.state_put("train.order.demo", "7 8").await.unwrap();
    t.review(7, &t.r.head, Verdict::Clean).await;
    t.review(8, &t.b, Verdict::Clean).await;
    let held = t.queue_forge(false);
    held.api.set(|r| r.set_labels(8, &["hold"]));
    t.look(&mut Coordinator::default(), &held).await.unwrap();
    assert_eq!(t.snapshot().await["targets"], json!([]));
    assert!(t.jobs().await.is_empty());
    t.reconcile(&mut Coordinator::default(), false)
        .await
        .unwrap();
    let jobs = t.jobs().await;
    assert_eq!([jobs[0].issue, jobs[1].issue], [8, 7]);
    t.reconcile(&mut Coordinator::default(), false)
        .await
        .unwrap();
    assert_eq!(t.snapshot().await["targets"][1]["pr"], 7);
    // With no strict ancestry left, the earlier PR wins the shared-history
    // tie even though its latest receipt is the later of the two.
    t.r.b.state_del("train.order.demo").await.unwrap();
    t.b = commit_on(&t.r.seed, "b", &parent, "other", "other");
    t.review(8, &t.b, Verdict::Clean).await;
    t.review(7, &t.r.head, Verdict::Clean).await;
    t.reconcile(&mut Coordinator::default(), false)
        .await
        .unwrap();
    let order = t.snapshot().await;
    assert_eq!(order["targets"][0]["pr"], 7);
    assert_eq!(order["targets"][1]["pr"], 8);
    // The older #8 head is in both branches. Neither current tip contains
    // the other. The approved order breaks this tie at projection and landing.
    t.r.b.state_put("train.order.demo", "8 7").await.unwrap();
    let fx = t.queue_forge(false);
    fx.api.set(|r| {
        r.commit(&t.r.head, &parent);
        r.commit(&t.b, &parent);
        r.commit(&parent, &t.r.m1);
        r.commit(&t.c, &t.r.m1);
        r.commit(&t.main, &t.r.m1);
    });
    t.look(&mut Coordinator::default(), &fx).await.unwrap();
    assert_eq!(
        t.snapshot().await["targets"],
        json!([
            {"pr":8,"expected":t.b}, {"pr":7,"expected":t.r.head}
        ])
    );
    fx.run(async {
        let forge = crate::forge::for_repo(&fx.gh, &fx.s, "demo").unwrap();
        for (pr, head, expected) in [(8, &t.b, None), (7, &t.r.head, Some(8))] {
            assert_eq!(
                crate::gate::stack::predecessor(
                    &forge,
                    "demo",
                    pr,
                    head,
                    &t.main,
                    None,
                    &crate::gate::order::Preference::read(&t.r.b, "demo")
                        .await
                        .unwrap()
                )
                .await
                .unwrap(),
                expected
            );
        }
    })
    .await;
    t.r.stop().await;
}

#[tokio::test]
async fn a_marked_ready_does_not_join_a_manual_job_on_an_old_base() {
    let mut t = Rig::start(false).await;
    let recipe = format!("{GATE_RECIPE}env = {{ HGL_AI_REQUIRES_BASE = '1' }}\n");
    runs::recipe_put(&t.r.b, &recipe, None).await.unwrap();
    // Only an ejected outsider is gated on main alone (hgl-ai#2617).
    t.eject(&[(9, &t.c)]).await;
    let original = t.ask("9").await;
    git(&t.r.seed, &["checkout", "main"]);
    git(&t.r.seed, &["commit", "--allow-empty", "-m", "advance"]);
    git(&t.r.seed, &["push", "origin", "main"]);
    t.main = git(&t.r.seed, &["rev-parse", "HEAD"]);
    let fx = t.queue_forge(false);
    super::super::at_ready::look_at_ready(&fx, &t.r.b, Some((9, &t.c))).await;
    let jobs = t.jobs().await;
    assert_eq!(jobs.len(), 2);
    assert_ne!(jobs[0].base, jobs[1].base);
    assert_eq!(jobs[1].base.as_ref(), Some(&t.main));
    let gate = t.ask("9").await;
    assert_eq!(original.positions[0].tree, gate.positions[0].tree);
    assert!(
        matches!(&gate.positions[0].states[0].1, VerdictState::Building(id) if id == &jobs[1].id)
    );
    t.r.stop().await;
}

#[tokio::test]
async fn manual_and_ready_share_jobs_across_lease_takeover_and_main_changes() {
    use super::super::at_ready::look_at_ready;

    let mut t = Rig::start(false).await;
    t.eject(&[(7, &t.r.head), (8, &t.b), (9, &t.c)]).await;
    let report = t.ask("9").await;
    let job = &t.jobs().await[0];
    // An outsider's Ready job has neither a queue projection nor a checkout.
    let ready = crate::builds::GateBuilds::at_ready(t.s.coord_seat.clone(), "ready");
    let fx = t.queue_forge(false);
    let bus = &t.r.b;
    fx.run(crate::builds::gate(
        &fx.gh,
        &fx.s,
        bus,
        &ready,
        "demo",
        8,
        Some(&t.b),
    ))
    .await
    .unwrap();
    let pending = &t.jobs().await[1];
    assert!(pending.at_ready && t.run(pending).await.tree.is_none());
    // Pause a second Ready inside the broker client after the final lease check.
    let pause = bus.pause_write_fixture(&builder_inbox("parked").unwrap().subject(), 0);
    let publish = fx.run(crate::builds::gate(
        &fx.gh,
        &fx.s,
        bus,
        &ready,
        "demo",
        7,
        Some(&t.r.head),
    ));
    let mut publish = Box::pin(publish);
    tokio::select! {
        _ = pause.wait() => {}
        result = &mut publish => panic!("Ready missed the publish barrier: {result:?}"),
    }
    assert_eq!(t.jobs().await.len(), 2);
    assert!(matches!(
        bus.lock_acquire("lock.gate.ahead.demo", "manual").await,
        Err(hgl_ai_bus::BusError::Held { .. })
    ));
    // Displace the lease without waiting for its TTL. The new owner
    // sees no delivery for #7 and can publish on the new main.
    assert!(
        bus.lock_snapshot("lock.gate.ahead.demo")
            .await
            .unwrap()
            .unwrap()
            .release_unchanged()
            .await
            .unwrap()
    );
    git(&t.r.seed, &["checkout", "main"]);
    git(&t.r.seed, &["commit", "--allow-empty", "-m", "advance"]);
    git(&t.r.seed, &["push", "origin", "main"]);
    t.main = git(&t.r.seed, &["rev-parse", "HEAD"]);
    let queued = t.ask("9 8 7").await;
    assert_eq!(queued.stopped, None);
    let jobs = t.jobs().await;
    assert_eq!(jobs.len(), 3);
    assert_eq!(jobs[2].issue, 7);
    assert_eq!(jobs[2].base.as_ref(), Some(&t.main));
    let (published, _) = tokio::join!(publish, pause.wait());
    assert!(
        matches!(published, Err(crate::Error::LeaseLost(_))),
        "{published:?}"
    );
    assert_eq!(t.jobs().await.len(), 3);
    assert!(
        matches!(&queued.positions[1].states[0].1, VerdictState::Building(id) if id == &pending.id)
    );
    assert!(
        matches!(&queued.positions[0].states[0].1, VerdictState::Building(id) if id == &job.id)
    );
    // Reverse the order. Ready must also see the manual job across bases.
    let fx = t.queue_forge(false);
    look_at_ready(&fx, bus, Some((9, &t.c))).await;
    assert_eq!(t.jobs().await.len(), 3);
    // A new Ready supersedes the claim, but the manual job survives.
    // Both commit IDs have now moved without changing the landing tree.
    git(&t.r.seed, &["checkout", "c"]);
    git(&t.r.seed, &["commit", "--allow-empty", "-m", "advance PR"]);
    git(&t.r.seed, &["push", "origin", "c"]);
    t.c = git(&t.r.seed, &["rev-parse", "HEAD"]);
    assert_ne!(t.c, job.head);
    let fx = t.queue_forge(false);
    look_at_ready(&fx, bus, Some((9, &t.c))).await;
    assert_eq!(t.jobs().await.iter().filter(|j| j.issue == 9).count(), 1);
    let ledger = bus
        .state_get(crate::builds::at_ready::KEY)
        .await
        .unwrap()
        .unwrap();
    let ledger: Value = serde_json::from_str(&ledger.value).unwrap();
    assert_eq!(ledger["prs"]["demo#9"]["head"], t.c);
    t.finish(job, &json!(report.positions[0].tree), BuildStatus::Fail)
        .await;
    look_at_ready(&fx, bus, None).await;
    look_at_ready(&fx, bus, None).await;
    let notes = bus
        .read_page(&[Seat::new("w1").unwrap()], 1, 10)
        .await
        .unwrap()
        .0;
    assert_eq!(notes.len(), 1);
    assert_eq!(notes[0].note.head.as_ref(), Some(&job.head));
    assert!(notes[0].note.body.contains(&job.id));
    let on = crate::short(job.base.as_ref().unwrap());
    assert!(notes[0].note.body.contains(&format!("on {on})")));
    let tree = json!(queued.positions[1].tree);
    t.finish(pending, &tree, BuildStatus::Pass).await;
    let joined = t.ask("8").await;
    assert!(
        matches!(&joined.positions[0].states[0].1, VerdictState::Pass(raw) if raw.contains(&pending.id))
    );
    assert_eq!(t.jobs().await.len(), 3);
    t.main = commit_on(&t.r.seed, "main", &t.main, "change", "changed");
    let changed = t.ask("8").await;
    assert_ne!(changed.positions[0].tree, tree);
    let jobs = t.jobs().await;
    assert_eq!(jobs.len(), 4);
    runs::cancel_queued(&t.r.b, &jobs[3].id).await.unwrap();
    let retry = t.ask("8").await;
    let jobs = t.jobs().await;
    assert_eq!(jobs.len(), 5);
    assert!(
        matches!(&retry.positions[0].states[0].1, VerdictState::Building(id) if id.contains(&jobs[4].id))
    );
    assert!(t.r.b.state_get("gate.ahead.demo").await.unwrap().is_none());
    t.r.stop().await;
}

#[tokio::test]
async fn manual_gate_dispatches_a_lone_candidate_but_leaves_an_active_survivor_to_the_queue() {
    let t = Rig::start(false).await;
    super::super::train::parked_builder(&t.r).await;
    let mut coord = Coordinator::default();
    t.review(7, &t.r.head, Verdict::Clean).await;
    t.reconcile(&mut coord, false).await.unwrap();
    let lone = t.snapshot().await;
    assert_eq!(lone["active"], false);
    assert!(t.jobs().await.is_empty());

    let report = t.ask("7").await;
    let jobs = t.jobs().await;
    assert_eq!(jobs.len(), 1);
    let first = &jobs[0];
    assert_eq!(first.base.as_ref(), Some(&t.main));
    assert!(!first.at_ready && first.train_base.is_empty());
    assert!(
        matches!(&report.positions[0].states[0].1, VerdictState::Building(id) if id.contains(&first.id))
    );
    let repeat = t.ask(&format!("7@{}", t.r.head)).await;
    assert!(
        matches!(&repeat.positions[0].states[0].1, VerdictState::Building(id) if id == &first.id)
    );
    assert_eq!(t.jobs().await.len(), 1);
    assert_eq!(t.snapshot().await, lone);
    assert!(t.r.b.state_get("gate.ahead.demo").await.unwrap().is_none());

    Rig::idle_builder(&t.r).await;
    t.review(8, &t.b, Verdict::Clean).await;
    t.reconcile(&mut coord, false).await.unwrap();
    t.review(7, &t.r.head, Verdict::Findings).await;
    t.reconcile(&mut coord, false).await.unwrap();
    let survivor = t.snapshot().await;
    assert_eq!(survivor["active"], true);
    assert_eq!(survivor["targets"], json!([{"pr":8,"expected":t.b}]));
    let jobs = t.jobs().await;
    let last = jobs.last().unwrap();
    assert_eq!(last.base.as_ref(), Some(&t.main));
    runs::cancel_queued(&t.r.b, &last.id).await.unwrap();
    let report = t.ask("8").await;
    assert!(matches!(
        report.positions[0].states[0].1,
        VerdictState::Missing(_)
    ));
    assert_eq!(t.jobs().await.len(), jobs.len());
    let draft = t.queue_forge(false);
    draft.api.set(|r| r.pulls.get_mut(&8).unwrap().draft = true);
    let report = t.poll(&mut Queue::default(), &draft, "8").await.unwrap();
    assert_eq!(report.stopped, None);
    assert_eq!(report.positions[0].base, t.main);
    assert_eq!(t.snapshot().await, survivor);
    let independent = t.jobs().await;
    assert_eq!(independent.len(), jobs.len() + 1);
    assert!(!independent.last().unwrap().at_ready);
    t.r.stop().await;
}

/// hgl-ai#2441: the manual gate (`build gate`) and the Ready gate hold a release cut to the
/// nightly's steps as the merge gate does: a path exemption does not skip its builds, and a
/// reduced pass of its pair is not a pass.
#[tokio::test]
async fn the_manual_and_ready_gates_hold_a_release_cut_to_the_nightlys_steps() {
    let mut t = Rig::manual(false).await;
    t.s.gates.get_mut("demo").unwrap().verdicts_skip_paths = vec![r"^g\.txt$".into()];
    let ready = async |t: &Rig| {
        let fx = t.forge(&t.main);
        // What the provider shows of PR 7's change against main: the file g.txt.
        let (main, head) = (t.main.clone(), t.r.head.clone());
        fx.api.set(|r| {
            r.commit(&head, &main);
            r.file(&main, "a.txt", "a");
            r.file(&head, "a.txt", "a");
            r.file(&head, "g.txt", "g\n");
        });
        Box::pin(fx.run(crate::builds::gate(
            &fx.gh,
            &fx.s,
            &t.r.b,
            &controller_builds(),
            "demo",
            7,
            None,
        )))
        .await
        .unwrap()
        .2
    };
    // PR 7 adds only g.txt, which the exemption covers: no build is wanted by either gate.
    assert!(t.ask("7").await.positions[0].states.is_empty());
    assert!(ready(&t).await.is_empty());
    // The recipe names g.txt a release path: both want the build.
    let recipe = format!("{GATE_RECIPE}[release]\npaths = [\"g.txt\"]\nsteps = [\"check\"]\n");
    hgl_ai_build::store::recipe_put(&t.r.b, &recipe, None)
        .await
        .unwrap();
    let report = t.ask("7").await;
    let pos = &report.positions[0];
    assert_eq!(pos.states.len(), 1, "{:?}", pos.states);
    assert_eq!(ready(&t).await.len(), 1);
    // A reduced pass of the pair, made where it was no cut, is no pass of this one.
    t.pass(7, t.r.name, &pos.head, &pos.base, &pos.tree).await;
    let again = t.ask("7").await;
    assert!(
        matches!(&again.positions[0].states[0].1, VerdictState::NotRun(why) if why.contains("release cut")),
        "{:?}",
        again.positions[0].states
    );
    assert!(
        matches!(&ready(&t).await[0].1, VerdictState::NotRun(why) if why.contains("release cut"))
    );
    t.r.stop().await;
}

/// hgl-ai#2441: the coordinator's look holds a release cut to the nightly's steps: a
/// reduced pass of its tree under another base is no pass of it, so the build is scheduled.
#[tokio::test]
async fn the_coordinator_asks_for_the_nightlys_steps_of_a_release_cut_a_reduced_pass_does_not_hold()
{
    let t = Rig::start(false).await;
    let recipe = format!("{GATE_RECIPE}[release]\npaths = [\"g.txt\"]\nsteps = [\"check\"]\n");
    hgl_ai_build::store::recipe_put(&t.r.b, &recipe, None)
        .await
        .unwrap();
    // A reduced pass of PR 7's landing tree, made for another base.
    let tree = git(
        &t.r.seed,
        &["merge-tree", "--write-tree", &t.main, &t.r.head],
    );
    t.pass(7, t.r.name, &t.r.head, &"1".repeat(40), &tree).await;
    t.review(7, &t.r.head, Verdict::Clean).await;
    t.reconcile(&mut Coordinator::default(), false)
        .await
        .unwrap();
    assert_eq!(t.jobs().await.len(), 1, "the release build is scheduled");
    t.r.stop().await;
}

/// The same pass is reused where the recipe declares no release gate.
#[tokio::test]
async fn the_coordinator_reuses_a_reduced_pass_where_the_recipe_declares_no_release() {
    let t = Rig::start(false).await;
    let tree = git(
        &t.r.seed,
        &["merge-tree", "--write-tree", &t.main, &t.r.head],
    );
    t.pass(7, t.r.name, &t.r.head, &"1".repeat(40), &tree).await;
    t.review(7, &t.r.head, Verdict::Clean).await;
    t.reconcile(&mut Coordinator::default(), false)
        .await
        .unwrap();
    assert!(t.jobs().await.is_empty());
    t.r.stop().await;
}

/// hgl-ai#2441: a pass read through a shared dispatch (the build was asked for another pull
/// request) is judged as the pair's own: a reduced one is none of a release cut.
#[tokio::test]
async fn a_pass_of_a_shared_dispatch_is_judged_for_a_release_cut_by_the_queue_and_by_ready() {
    let t = Rig::start(false).await;
    let bus = &t.r.b;
    let recipe = format!("{GATE_RECIPE}[release]\npaths = [\"g.txt\"]\nsteps = [\"check\"]\n");
    hgl_ai_build::store::recipe_put(bus, &recipe, None)
        .await
        .unwrap();
    let report = t.ask_draft(7).await;
    let pos = &report.positions[0];
    // The dispatch of the pair belongs to another pull request, whose reduced pass it reads.
    for key in bus.state_keys("gate.build.").await.unwrap() {
        let mut dispatch: Value =
            serde_json::from_str(&bus.state_get(&key).await.unwrap().unwrap().value).unwrap();
        dispatch["pr"] = json!(80);
        bus.state_put(&key, &dispatch.to_string()).await.unwrap();
    }
    t.pass(80, t.r.name, &pos.head, &pos.base, &pos.tree).await;
    // The queue's gate, which follows the active job, and the Ready ask on main.
    let again = t.ask_draft(7).await;
    assert!(
        matches!(&again.positions[0].states[0].1, VerdictState::NotRun(why) if why.contains("release cut")),
        "{:?}",
        again.positions[0].states
    );
    let ready = t.gate(&t.main, 7).await;
    assert!(
        matches!(&ready, VerdictState::NotRun(why) if why.contains("release cut")),
        "{ready:?}"
    );
    t.r.stop().await;
}

#[tokio::test]
async fn manual_gate_publishes_a_lone_candidates_unsent_ready_intent_once_at_ready_priority() {
    use sha2::{Digest, Sha256};

    let t = Rig::start(false).await;
    super::super::train::parked_builder(&t.r).await;
    let bus = &t.r.b;
    t.review(7, &t.r.head, Verdict::Clean).await;
    t.reconcile(&mut Coordinator::default(), false)
        .await
        .unwrap();
    let lone = t.snapshot().await;
    assert_eq!(lone["active"], false);

    // The Ready requester stopped before writing the queued run or publishing.
    let id = hgl_ai_proto::build::new_build_id();
    let recipe = lone["recipe"].as_u64().unwrap();
    let pair = Sha256::digest(format!(
        "demo {} {} r{recipe} {}",
        t.r.head, t.main, t.r.name
    ));
    let key = format!("gate.build.{}", hex::encode(&pair[..16]));
    let intent = json!({
        "asked": {"head": t.r.head, "main": t.main, "recipe": recipe,
                  "id": id, "builder": "parked", "asks": 1},
        "pr": 7, "repo": "demo", "name": t.r.name, "sent": false, "at_ready": true
    });
    bus.state_put(&key, &intent.to_string()).await.unwrap();
    assert!(runs::run_get(bus, &id).await.unwrap().is_none());
    assert!(t.jobs().await.is_empty());

    let report = t.ask("7").await;
    assert!(
        matches!(&report.positions[0].states[0].1, VerdictState::Building(msg) if msg.contains(&id))
    );
    let entry = bus.state_get(&key).await.unwrap().unwrap();
    let sent: Value = serde_json::from_str(&entry.value).unwrap();
    assert_eq!(sent["sent"], true);
    assert_eq!(sent["at_ready"], true);
    assert_eq!(sent["asked"], intent["asked"]);
    t.ask("7").await;
    let jobs = t.jobs().await;
    assert_eq!(jobs.len(), 1);
    assert_eq!(jobs[0].id, id);
    assert!(jobs[0].at_ready);
    assert_eq!(t.run(&jobs[0]).await.status, BuildStatus::Queued);
    assert_eq!(t.snapshot().await, lone);
    t.r.stop().await;
}

#[tokio::test]
async fn manual_gate_reuses_then_replaces_an_expired_ready_build_for_a_lone_candidate() {
    let t = Rig::start(false).await;
    let bus = &t.r.b;
    let builds = crate::builds::GateBuilds::at_ready(t.s.coord_seat.clone(), "ready");
    crate::builds::verdict_state(
        Some(bus),
        Some(&builds),
        "demo",
        7,
        t.r.name,
        &t.r.head,
        &t.main,
    )
    .await
    .unwrap();
    t.review(7, &t.r.head, Verdict::Clean).await;
    t.reconcile(&mut Coordinator::default(), false)
        .await
        .unwrap();
    let first = &t.jobs().await[0];
    let live = t.ask("7").await;
    assert!(
        matches!(&live.positions[0].states[0].1, VerdictState::Building(id) if id == &first.id)
    );
    let mut run = t.run(first).await;
    run.status = BuildStatus::Running;
    runs::run_put(bus, &run).await.unwrap();
    runs::verdict_put(bus, first, &run, Some("20000101T000000Z".into()))
        .await
        .unwrap();
    let retry = t.ask("7").await;
    let jobs = t.jobs().await;
    assert_eq!(jobs.len(), 2);
    assert_eq!(jobs[1].base.as_ref(), Some(&t.main));
    assert!(
        matches!(&retry.positions[0].states[0].1, VerdictState::Building(id) if id.contains(&jobs[1].id))
    );
    assert!(bus.state_get("gate.ahead.demo").await.unwrap().is_none());
    t.r.stop().await;
}

#[tokio::test]
async fn manual_gates_join_the_queue_and_refuse_outsiders_on_main_alone() {
    let t = Rig::start(false).await;
    t.review(7, &t.r.head, Verdict::Clean).await;
    t.review(8, &t.b, Verdict::Clean).await;
    t.reconcile(&mut Coordinator::default(), false)
        .await
        .unwrap();
    let bus = &t.r.b;
    let before = bus.state_last("gate.ahead.demo").await.unwrap().1;
    let jobs = t.jobs().await;
    // Simulate a stop between publishing the follower and saving the first snapshot.
    let snapshot = t.snapshot().await;
    bus.state_del("coord.ahead.demo").await.unwrap();
    let interrupted = t.ask("8").await;
    assert!(interrupted.awaiting_refill);
    assert!(interrupted.stopped.unwrap().contains("refresh"));
    assert!(interrupted.positions.is_empty());
    assert_eq!(t.jobs().await.len(), 2);
    bus.state_put("coord.ahead.demo", &snapshot.to_string())
        .await
        .unwrap();
    let reversed = t.ask("9 8 7").await;
    assert!(!reversed.awaiting_refill);
    assert!(reversed.messages[0].contains("#7 #8"));
    assert!(reversed.stopped.unwrap().contains("order differs"));
    let pushed = t.queue_forge(false);
    pushed
        .api
        .set(|r| r.pulls.get_mut(&7).unwrap().head.clone_from(&t.c));
    let follower = t.poll(&mut Queue::default(), &pushed, "8").await.unwrap();
    assert!(follower.stopped.unwrap().contains("#7: head changed"));
    let held = t.queue_forge(false);
    held.api.set(|r| r.set_labels(7, &["hold"]));
    let follower = t.poll(&mut Queue::default(), &held, "8").await.unwrap();
    assert!(follower.stopped.unwrap().contains("#7: held"));
    assert!(follower.positions.is_empty());
    let late = t.queue_forge(false);
    late.api
        .change_on_read("pulls/7", 2, |r| r.pulls.get_mut(&7).unwrap().draft = true);
    let follower = t.poll(&mut Queue::default(), &late, "8").await.unwrap();
    assert!(follower.stopped.unwrap().contains("#7: draft"));
    assert!(follower.positions.is_empty());
    let promoted = t.queue_forge(false);
    promoted
        .api
        .set(|r| r.pulls.get_mut(&8).unwrap().draft = true);
    promoted
        .api
        .change_on_read("pulls/8", 3, |r| r.pulls.get_mut(&8).unwrap().draft = false);
    let changed = t.poll(&mut Queue::default(), &promoted, "8").await.unwrap();
    assert!(changed.stopped.is_some() && changed.positions.is_empty());
    let stale = t.ask(&format!("8@{}", t.c)).await;
    assert!(stale.stopped.unwrap().contains("head changed"));
    assert_eq!(t.jobs().await.len(), 2);

    for list in ["7", "8", "7 8"] {
        let report = t.ask(list).await;
        assert_eq!(report.stopped, None);
        for pos in report.positions {
            let job = jobs.iter().find(|j| j.issue == pos.pr).unwrap();
            assert_eq!(Some(pos.base), job.base);
            assert!(matches!(&pos.states[0].1, VerdictState::Building(id) if id.contains(&job.id)));
        }
    }
    // An outsider is never gated on main alone (hgl-ai#2617).
    let report = t.ask("7 9").await;
    assert!(report.stopped.unwrap().contains("no clean receipt"));
    assert!(report.messages[1].contains("not gated on main alone"));
    assert!(report.positions.is_empty() && !report.awaiting_refill);
    let fx = t.queue_forge(false);
    fx.api.set(|r| r.set_labels(9, &["hold"]));
    let held = t.poll(&mut Queue::default(), &fx, "9").await.unwrap();
    assert!(held.stopped.unwrap().contains("held"));
    t.review(9, &t.c, Verdict::Clean).await;
    let waiting = t.ask("9").await;
    assert!(waiting.messages[1].contains("waiting to join"));
    assert!(waiting.awaiting_refill && waiting.positions.is_empty());
    assert_eq!(t.jobs().await.len(), 2);
    assert_eq!(before, bus.state_last("gate.ahead.demo").await.unwrap().1);
    // It joins the stack instead.
    t.reconcile(&mut Coordinator::default(), false)
        .await
        .unwrap();
    let jobs = t.jobs().await;
    assert_eq!(jobs.len(), 3);
    assert_eq!(jobs[2].issue, 9);
    assert_eq!(
        jobs[2].train_base,
        [&t.main, &t.r.head, &t.b].map(String::clone)
    );
    t.r.stop().await;
}

#[tokio::test]
async fn manual_gate_follows_the_coordinators_train_flag_not_the_callers() {
    let t = Rig::start(false).await;
    let bus = &t.r.b;
    assert!(!t.s.train_allowed("demo"));
    t.review(7, &t.r.head, Verdict::Clean).await;
    t.review(8, &t.b, Verdict::Clean).await;
    // The coordinator runs without the train and saves its projection.
    t.reconcile(&mut Coordinator::default(), false)
        .await
        .unwrap();
    assert_eq!(t.snapshot().await["train_revision"], 0);
    // The train's own state has a revision, which a caller reading it would
    // compare against the snapshot's 0 (hgl-ai#2463).
    bus.state_put("train.demo", r#"{"cars":[],"left":[]}"#)
        .await
        .unwrap();
    let caller = {
        let mut fx = t.queue_forge(false);
        fx.s.gates.get_mut("demo").unwrap().train = true;
        fx
    };
    assert!(caller.s.train_allowed("demo"));
    let read = crate::gate::order::Preference::for_gate(bus, "demo", true)
        .await
        .unwrap();
    assert_ne!(read.train_revision, 0);
    let report = t.poll(&mut Queue::default(), &caller, "7 8").await.unwrap();
    assert!(!report.awaiting_refill, "{report:?}");
    assert!(
        report
            .messages
            .iter()
            .all(|m| !m.contains("Landing order changed")),
        "{:?}",
        report.messages
    );
    assert_eq!(report.stopped, None);
    t.r.stop().await;
}

#[tokio::test]
async fn an_idle_queue_saves_once_when_the_coordinators_train_flag_changes() {
    let t = Rig::start(false).await;
    let bus = &t.r.b;
    let mut coordinator = Coordinator::default();
    let plain = t.queue_forge(false);
    let mut trained = t.queue_forge(false);
    trained.s.gates.get_mut("demo").unwrap().train = true;
    // Nothing is clean: the queue is idle and no snapshot exists yet.
    t.look(&mut coordinator, &plain).await.unwrap();
    assert!(bus.state_get("coord.ahead.demo").await.unwrap().is_none());
    // Each flip below leaves the train revision at 0 on both sides, so only
    // the flag can force the save.
    t.look(&mut coordinator, &trained).await.unwrap();
    assert_eq!(t.snapshot().await["train"], true);
    assert_eq!(t.snapshot().await["train_revision"], 0);
    t.look(&mut coordinator, &plain).await.unwrap();
    assert_eq!(t.snapshot().await["train"], false);
    t.look(&mut coordinator, &trained).await.unwrap();
    assert_eq!(t.snapshot().await["train"], true);
    // Now the train has state: the snapshot moves to its revision.
    bus.state_put("train.demo", r#"{"cars":[],"left":[]}"#)
        .await
        .unwrap();
    t.look(&mut coordinator, &trained).await.unwrap();
    let current = t.snapshot().await;
    assert_eq!(current["train"], true);
    assert_ne!(current["train_revision"], 0);
    // An older snapshot (no `train` field) at that same revision: only the
    // flag differs, and the queue is idle.
    let mut older = current.clone();
    older.as_object_mut().unwrap().remove("train");
    bus.state_put("coord.ahead.demo", &older.to_string())
        .await
        .unwrap();
    t.look(&mut coordinator, &trained).await.unwrap();
    assert_eq!(t.snapshot().await, current);
    // A caller that does not read the train still proceeds.
    let report = t.poll(&mut Queue::default(), &plain, "7").await.unwrap();
    assert!(
        report
            .messages
            .iter()
            .all(|m| !m.contains("Landing order changed")),
        "{:?}",
        report.messages
    );
    assert!(!report.awaiting_refill, "{report:?}");
    t.r.stop().await;
}

#[tokio::test]
async fn an_order_that_shrinks_to_empty_waits_naming_revisions_until_the_coordinator_saves() {
    let t = Rig::start(false).await;
    let bus = &t.r.b;
    bus.state_put("train.order.demo", "8").await.unwrap();
    t.review(7, &t.r.head, Verdict::Clean).await;
    t.review(8, &t.b, Verdict::Clean).await;
    t.reconcile(&mut Coordinator::default(), false)
        .await
        .unwrap();
    let saved = t.snapshot().await["order_revision"].as_u64().unwrap();
    // The prune empties the order (hgl-ai#2463).
    let live = bus.state_put("train.order.demo", " ").await.unwrap();
    let stale = t.ask("7 8").await;
    assert!(stale.awaiting_refill, "{stale:?}");
    let message = stale.messages.join("\n");
    assert!(
        message.contains(&format!("order revision {live} saved {saved}")),
        "{message}"
    );
    assert!(message.contains("train revision 0 saved 0"), "{message}");
    t.reconcile(&mut Coordinator::default(), false)
        .await
        .unwrap();
    let fresh = t.ask("7 8").await;
    assert!(!fresh.awaiting_refill, "{fresh:?}");
    assert!(
        fresh
            .messages
            .iter()
            .all(|m| !m.contains("Landing order changed")),
        "{:?}",
        fresh.messages
    );
    t.r.stop().await;
}

#[tokio::test]
async fn a_clean_reply_after_interrupted_eviction_still_needs_a_pass() {
    let t = Rig::start(false).await;
    let bus = &t.r.b;
    let author = Seat::new("w1").unwrap();
    let mut ready = Note::new(
        author.clone(),
        t.s.controller.clone(),
        Kind::Ready,
        "[codex] Ready",
    );
    ready.repo = Some("demo".into());
    ready.issue = 8;
    ready.head = Some(t.b.clone());
    bus.send(&ready).await.unwrap();
    t.review(7, &t.r.head, Verdict::Clean).await;
    t.review(8, &t.b, Verdict::Clean).await;
    let mut coordinator = Coordinator::default();
    t.reconcile(&mut coordinator, false).await.unwrap();
    let old = t.snapshot().await;
    let job = &t.jobs().await[1];
    t.finish(job, &old["positions"][1]["tree"], BuildStatus::Fail)
        .await;
    // Invalidate the replacement after the failure has been published.
    t.race(&mut coordinator, 7, &t.r.head, 2, "hold").await;
    let notes = || bus.read_page(std::slice::from_ref(&author), 1, 10);
    assert_eq!(notes().await.unwrap().0.len(), 1);
    let interrupted = t.snapshot().await;
    let failure = &interrupted["failed"]["8"];
    assert_eq!(interrupted["targets"], old["targets"]);
    assert_eq!(failure["seen"], json!([job.id]));
    assert_eq!(
        failure["pending"][&job.id]["tree"],
        old["positions"][1]["tree"]
    );
    t.review(8, &t.b, Verdict::Clean).await;
    t.reconcile(&mut Coordinator::default(), false)
        .await
        .unwrap();
    let resumed = t.snapshot().await;
    assert_eq!(resumed["targets"], json!([old["targets"][0]]));
    assert_eq!(resumed["failed"]["8"]["through"], failure["through"]);
    assert_eq!(resumed["failed"]["8"]["pending"], json!({}));
    assert_eq!(notes().await.unwrap().0.len(), 1);
    t.r.stop().await;
}

#[tokio::test]
async fn refill_sdk_refusal_after_landing_keeps_the_projected_retry_budget() {
    use hgl_ai_proto::build::{StepStatus, StepSummary};

    let mut t = Rig::start(false).await;
    let bus = &t.r.b;
    let recipe = "repo = 'demo'\n[[step]]\nname = 'check'\nrun = 'true'\nneeds = ['sdk:tools']\n";
    runs::recipe_put(bus, recipe, None).await.unwrap();
    let mut builder = Rig::idle_builder(&t.r).await;
    builder.sdks = Some(["tools".into()].into());
    bus.builder_put(&builder).await.unwrap();
    t.review(7, &t.r.head, Verdict::Clean).await;
    t.review(8, &t.b, Verdict::Clean).await;
    let mut coord = Coordinator::default();
    t.reconcile(&mut coord, false).await.unwrap();
    let follower = &t.jobs().await[1];
    t.main = t.land(&t.main, &t.r.head);
    t.reconcile(&mut coord, true).await.unwrap();
    let refuse = async |job: &BuildJob| {
        let mut run = t.run(job).await;
        run.status = BuildStatus::NotRun;
        let mut step = StepSummary::new("check", StepStatus::NotRun);
        step.reason = Some(hgl_ai_build::request::missing_sdk_reason("tools"));
        run.steps = vec![step];
        runs::verdict_put(bus, job, &run, None).await.unwrap();
        runs::run_put(bus, &run).await.unwrap();
    };
    refuse(follower).await;
    // The refusing builder still advertises tools. The spare must also
    // explicitly advertise the SDK before it can take the single retry.
    let mut spare = builder.clone();
    spare.label = "spare".into();
    spare.inbox = builder_inbox("spare").unwrap();
    spare.sdks = None;
    bus.builder_put(&spare).await.unwrap();
    t.reconcile(&mut coord, true).await.unwrap();
    assert_eq!(t.jobs().await.len(), 2);
    let inbox = [spare.inbox.clone()];
    assert!(bus.read_page(&inbox, 1, 10).await.unwrap().0.is_empty());
    let blocked = t.ask("8").await;
    assert!(!blocked.awaiting_refill);
    assert!(
        matches!(&blocked.positions[0].states[0].1, VerdictState::Missing(Some(why)) if why.contains("sdk:tools"))
    );
    spare.sdks = builder.sdks;
    bus.builder_put(&spare).await.unwrap();
    assert!(t.ask("8").await.awaiting_refill);
    t.reconcile(&mut coord, true).await.unwrap();
    let (notes, _) = bus.read_page(&inbox, 1, 10).await.unwrap();
    assert_eq!(notes.len(), 1);
    let retry: BuildJob = serde_json::from_str(&notes[0].note.body).unwrap();
    assert_eq!(retry.issue, 8);
    assert_eq!(retry.base, follower.base);
    refuse(&retry).await;
    t.reconcile(&mut Coordinator::default(), true)
        .await
        .unwrap();
    assert_eq!(t.jobs().await.len(), 2);
    assert_eq!(bus.read_page(&inbox, 1, 10).await.unwrap().0.len(), 1);
    let terminal = t.ask("8").await;
    assert!(!terminal.awaiting_refill);
    assert!(matches!(
        &terminal.positions[0].states[0].1,
        VerdictState::NotRun(_)
    ));
    t.r.stop().await;
}

#[tokio::test]
async fn refill_without_a_matching_sdk_leaves_a_lone_gate_manual() {
    let t = Rig::start(false).await;
    let bus = &t.r.b;
    let recipe = "repo = 'demo'\n[[step]]\nname = 'check'\nrun = 'true'\nneeds = ['sdk:tools']\n";
    runs::recipe_put(bus, recipe, None).await.unwrap();
    let mut busy = super::super::train::parked_builder(&t.r).await;
    busy.sdks = Some(["tools".into()].into());
    bus.builder_put(&busy).await.unwrap();
    let mut idle = busy.clone();
    idle.label = "idle".into();
    idle.inbox = builder_inbox("idle").unwrap();
    idle.busy = 0;
    idle.sdks = Some(Default::default());
    bus.builder_put(&idle).await.unwrap();
    t.review(7, &t.r.head, Verdict::Clean).await;
    t.reconcile(&mut Coordinator::default(), false)
        .await
        .unwrap();
    assert!(bus.state_keys("gate.build.").await.unwrap().is_empty());
    assert_eq!(t.snapshot().await["active"], false);
    // Restart with only the queue record durable, before checkpointing.
    bus.state_del("coord.ahead.demo").await.unwrap();
    t.reconcile(&mut Coordinator::default(), false)
        .await
        .unwrap();
    assert_eq!(t.snapshot().await["active"], false);
    let report = t.ask("7").await;
    assert_eq!(report.stopped, None);
    let jobs = t.jobs().await;
    assert_eq!(jobs.len(), 1);
    assert_eq!(jobs[0].issue, 7);
    assert!(!jobs[0].at_ready);
    // Retire the tentative queue without cancelling the manual job.
    t.review(7, &t.r.head, Verdict::Findings).await;
    t.reconcile(&mut Coordinator::default(), false)
        .await
        .unwrap();
    let record = bus.state_get("gate.ahead.demo").await.unwrap().unwrap();
    assert_eq!(
        serde_json::from_str::<Value>(&record.value).unwrap()["targets"],
        json!([])
    );
    assert_eq!(t.run(&jobs[0]).await.status, BuildStatus::Queued);
    t.r.stop().await;
}

#[tokio::test]
async fn refill_defers_the_platform_if_the_leader_loses_the_lease() {
    let mut t = Rig::start(false).await;
    let mut coord = Coordinator::default();
    let bus = &t.r.b;
    let mut builder = Rig::idle_builder(&t.r).await;
    builder.slots = 1;
    bus.builder_put(&builder).await.unwrap();
    let other = second_platform(&mut t.s, builder.clone());
    bus.builder_put(&other).await.unwrap();
    t.review(7, &t.r.head, Verdict::Clean).await;
    t.review(8, &t.b, Verdict::Clean).await;
    let key = format!("lock.build.ahead.{}", builder.platform);
    let lease = bus.lock_acquire(&key, "other").await.unwrap();
    crate::builds::ahead::RELEASE_AFTER_LEADER
        .scope(
            std::cell::Cell::new(Some(lease)),
            t.reconcile(&mut coord, false),
        )
        .await
        .unwrap();
    assert!(bus.lock_get(&key).await.unwrap().is_none());
    assert!(t.jobs().await.is_empty());
    let (notes, _) = bus.read_page(&[other.inbox], 1, 10).await.unwrap();
    assert_eq!(notes.len(), 1);
    assert_eq!(notes[0].note.issue, 7);
    t.reconcile(&mut coord, false).await.unwrap();
    let jobs = t.jobs().await;
    assert_eq!(jobs.len(), 1);
    assert_eq!(jobs[0].issue, 7);
    // An ordinary refusal must release the only slot even across a restart.
    let tree = &t.snapshot().await["positions"][0]["tree"];
    t.finish(&jobs[0], tree, BuildStatus::NotRun).await;
    t.reconcile(&mut Coordinator::default(), false)
        .await
        .unwrap();
    let refilled = t.jobs().await;
    assert_eq!(refilled.len(), 2);
    assert_eq!(refilled[1].issue, 8);
    let refused = t.ask("7").await;
    assert!(matches!(
        refused.positions[0].states[0].1,
        VerdictState::NotRun(_)
    ));
    assert!(!refused.awaiting_refill);
    // Two lanes both missing the cache must not alternate forever across looks.
    let mut spare = builder.clone();
    spare.label = "spare".into();
    spare.inbox = builder_inbox("spare").unwrap();
    bus.builder_put(&spare).await.unwrap();
    let miss = async |job: &BuildJob| {
        let mut run = t.run(job).await;
        run.status = BuildStatus::NotRun;
        run.reason = Some(runs::CARGO_CACHE_MISS.into());
        runs::run_put(bus, &run).await.unwrap();
        t.reconcile(&mut Coordinator::default(), false)
            .await
            .unwrap();
    };
    miss(&refilled[1]).await;
    let inbox = [spare.inbox];
    let (notes, _) = bus.read_page(&inbox, 1, 10).await.unwrap();
    assert_eq!(notes.len(), 1);
    let retry: BuildJob = serde_json::from_str(&notes[0].note.body).unwrap();
    assert_eq!(retry.issue, 8);
    miss(&retry).await;
    let third = &t.jobs().await[2];
    assert_eq!(third.issue, 8);
    miss(third).await;
    assert_eq!(bus.read_page(&inbox, 1, 10).await.unwrap().0.len(), 1);
    let exhausted = t.ask("8").await;
    assert!(matches!(
        exhausted.positions[0].states[0].1,
        VerdictState::NotRun(_)
    ));
    t.r.stop().await;
}

fn second_platform(
    s: &mut crate::Settings,
    mut other: hgl_ai_proto::build::BuilderRecord,
) -> hgl_ai_proto::build::BuilderRecord {
    use hgl_ai_proto::build::Platform;
    other.label = "other".into();
    other.inbox = builder_inbox("other").unwrap();
    other.platform = if other.platform == Platform::Linux {
        Platform::Macos
    } else {
        Platform::Linux
    };
    s.gates
        .get_mut("demo")
        .unwrap()
        .verdicts
        .push(other.platform.to_string());
    other
}

#[tokio::test]
async fn a_marked_gate_replaces_a_projected_job_when_its_predecessor_lands() {
    for finished in [true, false] {
        let mut t = Rig::start(false).await;
        let recipe = format!("{GATE_RECIPE}env = {{ HGL_AI_REQUIRES_BASE = '1' }}\n");
        runs::recipe_put(&t.r.b, &recipe, None).await.unwrap();
        let mut coord = Coordinator::default();
        t.review(7, &t.r.head, Verdict::Clean).await;
        t.review(8, &t.b, Verdict::Clean).await;
        t.reconcile(&mut coord, false).await.unwrap();
        let jobs = t.jobs().await;
        let original = t.snapshot().await;
        let tree = &original["positions"][1]["tree"];
        t.finish(
            &jobs[0],
            &original["positions"][0]["tree"],
            BuildStatus::Pass,
        )
        .await;
        if finished {
            t.finish(&jobs[1], tree, BuildStatus::Pass).await;
        }
        t.main = t.land(&t.main, &t.r.head);
        assert_ne!(jobs[1].base.as_ref(), Some(&t.main));
        t.reconcile(&mut coord, true).await.unwrap();
        let current = t.snapshot().await;
        assert_eq!(current["positions"][0]["tree"], *tree);
        assert_eq!(current["positions"][0]["base"], t.main);
        let jobs = t.jobs().await;
        assert_eq!(jobs.len(), 3, "finished={finished}");
        assert_eq!(jobs[2].base.as_ref(), Some(&t.main));
        t.finish(&jobs[2], tree, BuildStatus::Pass).await;
        let gate = t.ask("8").await;
        assert!(
            matches!(&gate.positions[0].states[0].1, VerdictState::Pass(v) if v.contains(&jobs[2].id))
        );
        t.r.stop().await;
    }
}

/// A gate whose step compares against the base, by tree or tied to its commit.
fn marked_recipe(by_tree: bool) -> String {
    let opt_in = if by_tree {
        ", HGL_AI_BASE_COMPARISON = 'tree'"
    } else {
        ""
    };
    format!("{GATE_RECIPE}env = {{ HGL_AI_REQUIRES_BASE = '1'{opt_in} }}\n")
}

/// hgl-ai#2932: the landed main has the projected base's tree, so the finished
/// pass of the same merge tree on that projection still judges the successor. Another base
/// tree, a recipe that has not opted in, or a running build, whose base tree only a
/// seat-writable summary names, asks again.
#[tokio::test]
async fn a_marked_gate_keeps_a_projected_job_whose_base_tree_landed() {
    for (finished, recorded, kept) in [
        (true, "same", true),
        (false, "same", false),
        (true, "other", false),
        (true, "bound", false),
    ] {
        let case = format!("finished={finished} recorded={recorded}");
        let mut t = Rig::start(false).await;
        let recipe = marked_recipe(recorded != "bound");
        runs::recipe_put(&t.r.b, &recipe, None).await.unwrap();
        let mut coord = Coordinator::default();
        t.review(7, &t.r.head, Verdict::Clean).await;
        t.review(8, &t.b, Verdict::Clean).await;
        t.reconcile(&mut coord, false).await.unwrap();
        let jobs = t.jobs().await;
        let original = t.snapshot().await;
        let [first, second] = [0, 1].map(|n| &original["positions"][n]);
        let base_tree = second["base_tree"].as_str().unwrap();
        // The successor's base holds exactly what the first landing makes.
        assert_eq!(base_tree, first["tree"]);
        let recorded = match recorded {
            "other" => first["base_tree"].as_str(),
            _ => Some(base_tree),
        };
        t.finish(&jobs[0], &first["tree"], BuildStatus::Pass).await;
        let status = if finished {
            BuildStatus::Pass
        } else {
            BuildStatus::Running
        };
        t.finish_on(&jobs[1], &second["tree"], recorded, status)
            .await;
        t.main = t.land(&t.main, &t.r.head);
        assert_ne!(jobs[1].base.as_ref(), Some(&t.main));
        t.reconcile(&mut coord, true).await.unwrap();
        let current = t.snapshot().await;
        assert_eq!(current["positions"][0]["base"], t.main, "{case}");
        assert_eq!(current["positions"][0]["base_tree"], base_tree, "{case}");
        assert_eq!(t.jobs().await.len(), if kept { 2 } else { 3 }, "{case}");
        if kept {
            t.reconcile(&mut coord, true).await.unwrap();
            let gate = t.ask("8").await;
            assert!(
                matches!(&gate.positions[0].states[0].1, VerdictState::Pass(v) if v.contains(&jobs[1].id)),
                "{case}: {:?}",
                gate.positions[0].states
            );
            assert_eq!(t.jobs().await.len(), 2, "{case}");
        }
        t.r.stop().await;
    }
}

#[tokio::test]
async fn after_landing_follow_the_original_dispatch_and_the_new_gate_pair() {
    use hgl_ai_proto::build::verdict_key;
    let mut t = Rig::start(false).await;
    let mut coord = Coordinator::default();
    let bus = &t.r.b;
    let other = second_platform(&mut t.s, Rig::idle_builder(&t.r).await);
    t.review(7, &t.r.head, Verdict::Clean).await;
    t.review(8, &t.b, Verdict::Clean).await;
    t.reconcile(&mut coord, false).await.unwrap();
    let original = t.snapshot().await;
    let tree = original["positions"][1]["tree"].as_str().unwrap();
    t.main = t.land(&t.main, &t.r.head);
    // The missing platform replays the same projection after the landing.
    bus.builder_put(&other).await.unwrap();
    t.reconcile(&mut coord, true).await.unwrap();
    assert_eq!(t.jobs().await.len(), 2);

    // The original builder disappears. Recover B alone, once.
    let mut spare = Rig::idle_builder(&t.r).await;
    bus.builder_del(&spare.label).await.unwrap();
    spare.label = "spare".into();
    spare.inbox = builder_inbox("spare").unwrap();
    bus.builder_put(&spare).await.unwrap();
    for _ in 0..2 {
        t.reconcile(&mut Coordinator::default(), true)
            .await
            .unwrap();
    }
    let (notes, _) = bus.read_page(&[spare.inbox], 1, 10).await.unwrap();
    assert_eq!(notes.len(), 1);
    let job: BuildJob = serde_json::from_str(&notes[0].note.body).unwrap();
    assert_eq!(job.issue, 8);
    let (notes, _) = bus.read_page(&[other.inbox], 1, 10).await.unwrap();
    assert_eq!(notes.len(), 1);
    let refill: BuildJob = serde_json::from_str(&notes[0].note.body).unwrap();
    assert_eq!(refill.issue, 8);
    assert_eq!(
        refill.base.as_deref(),
        original["positions"][1]["base"].as_str()
    );
    assert_eq!(
        refill.train_base,
        [original["main"].as_str().unwrap(), &t.r.head]
    );
    assert_eq!(job.base, refill.base);
    assert_eq!(job.train_base, refill.train_base);

    // A gate on real main now finds a failure outside the verdict bucket.
    let recipe = t.r.rev().await;
    let key = verdict_key("demo", 8, t.r.name, &t.b, &t.main, recipe);
    let raw = format!(
        "{} {} fail 20261212-100000-bba001 spare r{recipe} tree={tree}",
        t.b, t.main
    );
    bus.state_put(&key, &raw).await.unwrap();
    let report = t.ask("8").await;
    assert!(matches!(&report.positions[0].states[0].1, VerdictState::Fail(v) if v == &raw));
    t.reconcile(&mut coord, true).await.unwrap();
    assert_eq!(t.snapshot().await["targets"], json!([]));
    t.r.stop().await;
}

/// hgl-ai#2441: a failed release cut is readmitted only by passes of the nightly's steps.
#[tokio::test]
async fn a_failed_release_cut_is_readmitted_only_by_the_nightlys_steps() {
    use hgl_ai_proto::build::verdict_key;
    let mut t = Rig::start(false).await;
    let release = format!("{GATE_RECIPE}[release]\npaths = [\"b.txt\"]\nsteps = [\"check\"]\n");
    hgl_ai_build::store::recipe_put(&t.r.b, &release, None)
        .await
        .unwrap();
    let mut coord = Coordinator::default();
    let bus = &t.r.b;
    t.review(7, &t.r.head, Verdict::Clean).await;
    t.review(8, &t.b, Verdict::Clean).await;
    t.reconcile(&mut coord, false).await.unwrap();
    let old = t.snapshot().await;
    let pos = &old["positions"][1];
    let base = pos["base"].as_str().unwrap();
    let tree = pos["tree"].as_str().unwrap();
    let recipe = t.r.rev().await;
    let other = if t.r.name == "linux" { "mac" } else { "linux" };
    t.s.gates
        .get_mut("demo")
        .unwrap()
        .verdicts
        .push(other.into());
    // The first platform's exact-pair dispatch belongs to another PR.
    // It has already finished, so no queued run is subject to cancellation.
    let job = &t.jobs().await[1];
    let mut run = t.run(job).await;
    run.status = BuildStatus::Fail;
    runs::run_put(bus, &run).await.unwrap();
    for key in bus.state_keys("gate.build.").await.unwrap() {
        let mut dispatch: Value =
            serde_json::from_str(&bus.state_get(&key).await.unwrap().unwrap().value).unwrap();
        if dispatch["pr"] == 8 {
            dispatch["pr"] = json!(80);
            bus.state_put(&key, &dispatch.to_string()).await.unwrap();
        }
    }
    for (pr, name, suffix) in [(80, t.r.name, "aabc01"), (8, other, "aabc02")] {
        let key = verdict_key("demo", pr, name, &t.b, base, recipe);
        let raw = format!(
            "{} {base} fail 20261212-100000-{suffix} parked r{recipe} tree={tree}",
            t.b
        );
        bus.state_put(&key, &raw).await.unwrap();
    }
    t.reconcile(&mut coord, false).await.unwrap();
    assert_eq!(
        t.snapshot().await["failed"]["8"]["pending"]
            .as_object()
            .unwrap()
            .len(),
        2
    );
    let author = Seat::new("w1").unwrap();
    let mut ready = Note::new(
        author.clone(),
        t.s.controller.clone(),
        Kind::Ready,
        "[codex] Ready",
    );
    ready.repo = Some("demo".into());
    ready.issue = 8;
    ready.head = Some(t.b.clone());
    bus.send(&ready).await.unwrap();
    t.reconcile(&mut Coordinator::default(), false)
        .await
        .unwrap();
    assert_eq!(t.snapshot().await["targets"].as_array().unwrap().len(), 1);
    let notes = || bus.read_page(std::slice::from_ref(&author), 1, 10);
    assert_eq!(notes().await.unwrap().0.len(), 2);
    t.review(8, &t.b, Verdict::Clean).await;
    let alone = git(&t.r.seed, &["merge-tree", "--write-tree", &t.main, &t.b]);
    t.pass(8, t.r.name, &t.b, &t.main, &alone).await;
    t.reconcile(&mut coord, false).await.unwrap();
    assert_eq!(t.snapshot().await["targets"].as_array().unwrap().len(), 1);
    t.pass(8, other, &t.b, &t.main, &alone).await;
    // The rejected projection is reusable, the verdict must be reread.
    // The reduced passes of the tree alone are no readmission of a release cut, though
    // nothing fails it now.
    t.reconcile(&mut coord, false).await.unwrap();
    for (pr, name) in [(80, t.r.name), (8, other)] {
        bus.state_del(&verdict_key("demo", pr, name, &t.b, base, recipe))
            .await
            .unwrap();
    }
    t.reconcile(&mut coord, false).await.unwrap();
    assert_eq!(t.snapshot().await["targets"].as_array().unwrap().len(), 1);
    // The nightly's steps passed on its own: it is readmitted.
    for name in [t.r.name, other] {
        let key = verdict_key("demo", 8, name, &t.b, &t.main, recipe);
        let raw = format!(
            "{} {} pass 20261212-100000-aaa124 parked r{recipe} tree={alone} scope=release",
            t.b, t.main
        );
        bus.verdict_put(&key, &raw).await.unwrap();
    }
    t.reconcile(&mut coord, false).await.unwrap();
    assert_eq!(t.snapshot().await["targets"], old["targets"]);
    t.r.stop().await;
}

#[tokio::test]
async fn legacy_and_second_platform_failures_wait_for_the_author_and_both_passes() {
    use hgl_ai_proto::build::verdict_key;
    let mut t = Rig::start(false).await;
    let mut coord = Coordinator::default();
    let bus = &t.r.b;
    t.review(7, &t.r.head, Verdict::Clean).await;
    t.review(8, &t.b, Verdict::Clean).await;
    t.reconcile(&mut coord, false).await.unwrap();
    let old = t.snapshot().await;
    let pos = &old["positions"][1];
    let base = pos["base"].as_str().unwrap();
    let tree = pos["tree"].as_str().unwrap();
    let recipe = t.r.rev().await;
    let other = if t.r.name == "linux" { "mac" } else { "linux" };
    t.s.gates
        .get_mut("demo")
        .unwrap()
        .verdicts
        .push(other.into());
    // The first platform's exact-pair dispatch belongs to another PR.
    // It has already finished, so no queued run is subject to cancellation.
    let job = &t.jobs().await[1];
    let mut run = t.run(job).await;
    run.status = BuildStatus::Fail;
    runs::run_put(bus, &run).await.unwrap();
    for key in bus.state_keys("gate.build.").await.unwrap() {
        let mut dispatch: Value =
            serde_json::from_str(&bus.state_get(&key).await.unwrap().unwrap().value).unwrap();
        if dispatch["pr"] == 8 {
            dispatch["pr"] = json!(80);
            bus.state_put(&key, &dispatch.to_string()).await.unwrap();
        }
    }
    for (pr, name, suffix) in [(80, t.r.name, "aabc01"), (8, other, "aabc02")] {
        let key = verdict_key("demo", pr, name, &t.b, base, recipe);
        let raw = format!(
            "{} {base} fail 20261212-100000-{suffix} parked r{recipe} tree={tree}",
            t.b
        );
        bus.state_put(&key, &raw).await.unwrap();
    }
    t.reconcile(&mut coord, false).await.unwrap();
    assert_eq!(
        t.snapshot().await["failed"]["8"]["pending"]
            .as_object()
            .unwrap()
            .len(),
        2
    );
    let author = Seat::new("w1").unwrap();
    let mut ready = Note::new(
        author.clone(),
        t.s.controller.clone(),
        Kind::Ready,
        "[codex] Ready",
    );
    ready.repo = Some("demo".into());
    ready.issue = 8;
    ready.head = Some(t.b.clone());
    bus.send(&ready).await.unwrap();
    t.reconcile(&mut Coordinator::default(), false)
        .await
        .unwrap();
    assert_eq!(t.snapshot().await["targets"].as_array().unwrap().len(), 1);
    let notes = || bus.read_page(std::slice::from_ref(&author), 1, 10);
    assert_eq!(notes().await.unwrap().0.len(), 2);
    t.review(8, &t.b, Verdict::Clean).await;
    let alone = git(&t.r.seed, &["merge-tree", "--write-tree", &t.main, &t.b]);
    t.pass(8, t.r.name, &t.b, &t.main, &alone).await;
    t.reconcile(&mut coord, false).await.unwrap();
    assert_eq!(t.snapshot().await["targets"].as_array().unwrap().len(), 1);
    t.pass(8, other, &t.b, &t.main, &alone).await;
    // The rejected projection is reusable, the verdict must be reread.
    t.reconcile(&mut coord, false).await.unwrap();
    let rejected = t.snapshot().await;
    assert_eq!(rejected["failed"]["8"]["rejected"]["tree"], tree);
    let fx = t.queue_forge(false);
    fx.api.change_on_read("pulls/8", 2, |_| {
        panic!("reprojected or reconfirmed unchanged failure")
    });
    t.look(&mut coord, &fx).await.unwrap();
    assert_eq!(t.snapshot().await, rejected);
    for (pr, name) in [(80, t.r.name), (8, other)] {
        bus.state_del(&verdict_key("demo", pr, name, &t.b, base, recipe))
            .await
            .unwrap();
    }
    t.reconcile(&mut coord, false).await.unwrap();
    assert_eq!(t.snapshot().await["targets"], old["targets"]);
    assert_eq!(notes().await.unwrap().0.len(), 2);

    // A different build at the same pair gets its own note.
    let key = verdict_key("demo", 8, other, &t.b, base, recipe);
    let raw = format!(
        "{} {base} fail 20261212-100000-aabc03 parked r{recipe} tree={tree}",
        t.b
    );
    bus.state_put(&key, &raw).await.unwrap();
    t.reconcile(&mut coord, false).await.unwrap();
    assert_eq!(notes().await.unwrap().0.len(), 3);
    let mut snapshot = t.snapshot().await;
    snapshot["failed"]["8"]["stream"] = json!("prior stream");
    bus.state_put("coord.ahead.demo", &snapshot.to_string())
        .await
        .unwrap();
    t.reconcile(&mut coord, false).await.unwrap();
    assert_eq!(t.snapshot().await["targets"].as_array().unwrap().len(), 1);
    assert_eq!(notes().await.unwrap().0.len(), 3);
    t.r.stop().await;
}

async fn verify(
    fx: &Fixture,
    bus: &Bus,
    pr: u64,
    head: &str,
    ids: &std::collections::BTreeSet<String>,
) -> crate::Result<crate::land::citations::Verified> {
    fx.run(async {
        let forge = crate::forge::for_repo(&fx.gh, &fx.s, "demo")?;
        Box::pin(crate::land::citations::verify(
            &forge, &fx.s, bus, "demo", pr, head, ids,
        ))
        .await
    })
    .await
}

async fn verify_ask(
    fx: &Fixture,
    bus: &Bus,
    pr: u64,
    head: &str,
    body: String,
) -> crate::Result<Option<crate::land::citations::Verified>> {
    let mut note = Note::new(
        fx.s.controller.clone(),
        Seat::new("operator").unwrap(),
        Kind::Note,
        body,
    );
    note.repo = Some("demo".into());
    note.issue = pr;
    note.head = Some(head.into());
    let parsed =
        crate::land::citations::from_note(&note, &fx.s.controller)?.expect("Land ask parses");
    fx.run(async {
        let forge = crate::forge::for_repo(&fx.gh, &fx.s, "demo")?;
        Box::pin(crate::land::citations::verify_ask(
            &forge, &fx.s, bus, &parsed,
        ))
        .await
    })
    .await
}

#[tokio::test]
async fn follower_failure_notes_name_main_and_all_preceding_prs_while_leader_stays_short() {
    let t = Rig::start(false).await;
    let mut coord = Coordinator::default();
    let bus = &t.r.b;
    let author = Seat::new("w1").unwrap();
    for (pr, head) in [(7, &t.r.head), (9, &t.c)] {
        let mut ready = Note::new(
            author.clone(),
            t.s.controller.clone(),
            Kind::Ready,
            "[codex] Ready",
        );
        ready.repo = Some("demo".into());
        ready.issue = pr;
        ready.head = Some(head.clone());
        bus.send(&ready).await.unwrap();
    }
    for (pr, head) in [(7, &t.r.head), (8, &t.b), (9, &t.c)] {
        t.review(pr, head, Verdict::Clean).await;
    }
    t.reconcile(&mut coord, false).await.unwrap();
    let snap = t.snapshot().await;
    let jobs = t.jobs().await;
    // Fail the 2nd follower (#9, behind #7 and #8) first, then the leader (#7).
    t.finish(&jobs[2], &snap["positions"][2]["tree"], BuildStatus::Fail)
        .await;
    t.reconcile(&mut coord, false).await.unwrap();
    t.finish(&jobs[0], &snap["positions"][0]["tree"], BuildStatus::Fail)
        .await;
    t.reconcile(&mut coord, false).await.unwrap();
    let inbox = bus
        .read_page(std::slice::from_ref(&author), 1, 10)
        .await
        .unwrap()
        .0;
    assert_eq!(inbox.len(), 2);
    let leader_note = inbox
        .iter()
        .find(|n| n.note.issue == 7)
        .expect("leader note");
    assert!(
        leader_note
            .note
            .body
            .contains(&format!("on {}).", crate::short(&t.main))),
        "{}",
        leader_note.note.body
    );
    assert!(
        !leader_note.note.body.contains("on main "),
        "{}",
        leader_note.note.body
    );
    let follower_note = inbox
        .iter()
        .find(|n| n.note.issue == 9)
        .expect("follower note");
    let expected = format!(
        "on main {} + #7 {}, #8 {}).",
        crate::short(&t.main),
        crate::short(&t.r.head),
        crate::short(&t.b)
    );
    assert!(
        follower_note.note.body.contains(&expected),
        "{}",
        follower_note.note.body
    );
    t.r.stop().await;
}

#[tokio::test]
async fn delayed_failure_from_an_earlier_projection_names_its_main_and_ahead() {
    let mut t = Rig::start(false).await;
    let mut coord = Coordinator::default();
    let bus = &t.r.b;
    let author = Seat::new("w1").unwrap();
    let mut ready = Note::new(
        author.clone(),
        t.s.controller.clone(),
        Kind::Ready,
        "[codex] Ready",
    );
    ready.repo = Some("demo".into());
    ready.issue = 8;
    ready.head = Some(t.b.clone());
    bus.send(&ready).await.unwrap();

    let h7_first = t.r.head.clone();
    t.review(7, &h7_first, Verdict::Clean).await;
    t.review(8, &t.b, Verdict::Clean).await;
    t.reconcile(&mut coord, false).await.unwrap();
    let snap1 = t.snapshot().await;
    let b1 = snap1["positions"][1]["base"].as_str().unwrap().to_owned();
    let tree = snap1["positions"][1]["tree"].as_str().unwrap().to_owned();
    let jobs = t.jobs().await;
    assert_eq!(jobs.len(), 2);
    let mut run = t.run(&jobs[1]).await;
    run.status = BuildStatus::Running;
    runs::run_put(bus, &run).await.unwrap();

    // #7 pushes an empty commit (same tree, new head) so #8 moves to a new
    // projected base B2 while keeping the exact same landing tree.
    git(&t.r.seed, &["checkout", &h7_first]);
    git(&t.r.seed, &["commit", "--allow-empty", "-m", "retrigger"]);
    git(&t.r.seed, &["push", "origin", "HEAD:refs/heads/feature"]);
    t.r.head = git(&t.r.seed, &["rev-parse", "HEAD"]);
    t.review(7, &t.r.head, Verdict::Clean).await;
    t.review(8, &t.b, Verdict::Clean).await;
    t.reconcile(&mut coord, false).await.unwrap();
    let snap2 = t.snapshot().await;
    let b2 = snap2["positions"][1]["base"].as_str().unwrap().to_owned();
    assert_ne!(b1, b2);
    assert_eq!(snap2["positions"][1]["tree"].as_str().unwrap(), tree);

    // The earlier job on B1 now fails; tree_verdicts picks it up.
    t.finish(&jobs[1], &json!(tree), BuildStatus::Fail).await;
    t.reconcile(&mut coord, false).await.unwrap();
    let snap3 = t.snapshot().await;
    assert_eq!(
        snap3["targets"].as_array().unwrap().len(),
        1,
        "snap3={snap3}"
    );
    let inbox = bus
        .read_page(std::slice::from_ref(&author), 1, 10)
        .await
        .unwrap()
        .0;
    assert_eq!(inbox.len(), 1);
    let expected = format!(
        "on main {} + #7 {}).",
        crate::short(&t.main),
        crate::short(&h7_first)
    );
    assert!(
        inbox[0].note.body.contains(&expected),
        "{}",
        inbox[0].note.body
    );
    t.r.stop().await;
}

#[tokio::test]
async fn a_hold_blocks_even_an_uncited_ask_and_the_operators_final_check() {
    let t = Rig::start(false).await;
    let mut fx = t.queue_forge(false);
    fx.s.gates.get_mut("demo").unwrap().verdicts.clear();
    let ask = format!("Land: demo#7 head {}", t.r.head);
    let bus = &t.r.b;
    assert!(
        verify_ask(&fx, bus, 7, &t.r.head, ask.clone())
            .await
            .unwrap()
            .is_none()
    );
    fx.api.set(|r| r.set_labels(7, &["HoLd"]));
    assert!(
        verify_ask(&fx, bus, 7, &t.r.head, ask.clone())
            .await
            .unwrap_err()
            .to_string()
            .contains("hold label")
    );
    assert!(
        verify(&fx, bus, 7, &t.r.head, &Default::default())
            .await
            .unwrap_err()
            .to_string()
            .contains("hold label")
    );
    fx.api.set(|r| r.set_labels(7, &[]));
    assert!(
        verify_ask(&fx, bus, 7, &t.r.head, ask)
            .await
            .unwrap()
            .is_none()
    );
    t.r.stop().await;
}

/// hgl-ai#2441: the land guard holds a release cut to the nightly's steps as the merge gate
/// does: a reduced pass of its tree is no citation, and `Builds: none` is no exemption.
#[tokio::test]
async fn land_citations_hold_a_release_cut_to_the_nightlys_steps() {
    let t = Rig::manual(false).await;
    let report = t.ask("8").await;
    let pos = &report.positions[0];
    let jobs = t.jobs().await;
    let mut run = t.run(&jobs[0]).await;
    run.status = BuildStatus::Pass;
    run.base_sha = Some(pos.base.clone());
    run.tree = Some(pos.tree.clone());
    let bus = &t.r.b;
    runs::run_put(bus, &run).await.unwrap();
    runs::verdict_put(bus, &jobs[0], &run, None).await.unwrap();
    let good = run.id.clone();
    let fx = t.queue_forge(false);
    let ask = format!(
        "Land: demo#8 head {} onto main {}\nBuilds: {} {good}\n",
        t.b, t.main, t.r.name
    );
    // No release declaration: the reduced pass is a citation.
    assert!(
        verify_ask(&fx, bus, 8, &t.b, ask.clone())
            .await
            .unwrap()
            .is_some()
    );
    // The recipe names b.txt, which PR 8 adds, a release path: it is not.
    let recipe = format!("{GATE_RECIPE}[release]\npaths = [\"b.txt\"]\nsteps = [\"check\"]\n");
    hgl_ai_build::store::recipe_put(bus, &recipe, None)
        .await
        .unwrap();
    let err = verify_ask(&fx, bus, 8, &t.b, ask)
        .await
        .unwrap_err()
        .to_string();
    assert!(err.contains("release cut"), "{err}");
    // An exemption that covers the change does not skip the builds of a cut.
    let mut exempt = t.queue_forge(false);
    exempt.api.set(|r| {
        r.change_file(8, "b.txt", "before\n", "b\n");
    });
    exempt.s.gates.get_mut("demo").unwrap().verdicts_skip_paths = vec![r"^b\.txt$".into()];
    let err = verify_ask(
        &exempt,
        bus,
        8,
        &t.b,
        format!("Land: demo#8 head {}\nBuilds: none\n", t.b),
    )
    .await
    .unwrap_err()
    .to_string();
    assert!(err.contains("requires gate build verdicts"), "{err}");
    t.r.stop().await;
}

#[tokio::test]
async fn a_marked_land_citation_needs_the_live_base_even_for_the_same_tree() {
    let mut t = Rig::manual(false).await;
    let recipe = format!("{GATE_RECIPE}env = {{ HGL_AI_REQUIRES_BASE = '1' }}\n");
    runs::recipe_put(&t.r.b, &recipe, None).await.unwrap();
    let report = t.ask("7 8").await;
    let jobs = t.jobs().await;
    let tree = json!(report.positions[1].tree);
    t.finish(&jobs[1], &tree, BuildStatus::Pass).await;
    t.main = t.land(&t.main, &t.r.head);
    assert_ne!(jobs[1].base.as_ref(), Some(&t.main));
    let fx = t.queue_forge(true);
    let ask = |job: &BuildJob| {
        let body = format!(
            "Land: demo#8 head {}\nBuilds: {} {}\n",
            t.b, t.r.name, job.id
        );
        verify_ask(&fx, &t.r.b, 8, &t.b, body)
    };
    let err = ask(&jobs[1]).await.unwrap_err().to_string();
    assert!(err.contains("no matching builder verdict"), "{err}");
    let report = t.ask("8").await;
    assert_eq!(json!(report.positions[0].tree), tree);
    let jobs = t.jobs().await;
    assert_eq!(jobs[2].base.as_ref(), Some(&t.main));
    t.finish(&jobs[2], &tree, BuildStatus::Pass).await;
    assert!(ask(&jobs[2]).await.unwrap().is_some());
    t.r.stop().await;
}

/// hgl-ai#2932: after the predecessor lands, a Land ask, `land verify-builds` with and
/// without build IDs and the gate make one decision on a pass from the projected base.
#[tokio::test]
async fn every_landing_check_takes_a_marked_pass_of_the_landed_base_tree() {
    for case in [
        "same",
        "other",
        "none",
        "vetoed",
        "unwritten",
        "bound",
        "forged",
        "unproven",
    ] {
        let mut t = Rig::manual(false).await;
        let bus = &t.r.b;
        runs::recipe_put(bus, &marked_recipe(case != "bound"), None)
            .await
            .unwrap();
        let report = t.ask("7 8").await;
        let jobs = t.jobs().await;
        let pos = &report.positions[1];
        let recorded = match case {
            "none" => None,
            "other" | "forged" => report.positions[0].base_tree.as_deref(),
            _ => pos.base_tree.as_deref(),
        };
        assert_eq!(recorded.is_none(), case == "none");
        let job = &jobs[1];
        t.finish_on(job, &json!(pos.tree), recorded, BuildStatus::Pass)
            .await;
        let rev = t.r.rev().await;
        let key =
            |base: &str| hgl_ai_proto::build::verdict_key("demo", 8, t.r.name, &t.b, base, rev);
        match case {
            // Another base's failure of this very tree.
            "vetoed" => {
                let base = "f".repeat(40);
                let raw = format!(
                    "{} {base} fail 20261212-100000-bba001 parked r{rev} tree={}",
                    t.b, pos.tree
                );
                bus.verdict_put(&key(&base), &raw).await.unwrap();
            }
            // The builder's row, altered to name the landed base tree, or that row without
            // the delivery that finds its completion. Its mirror can carry either.
            "forged" | "unproven" => {
                let row = key(&pos.base);
                let raw = bus.verdict_get(&row).await.unwrap().unwrap().value;
                let mut v = hgl_ai_proto::build::VerdictValue::parse(&raw).unwrap();
                v.base_tree.clone_from(&pos.base_tree);
                if case == "unproven" {
                    v.delivery = None;
                }
                assert_ne!(v.render(), raw);
                bus.verdict_put(&row, &v.render()).await.unwrap();
                bus.state_put(&row, &v.render()).await.unwrap();
            }
            // Only the seat-writable run says that the gate passed.
            "unwritten" => {
                let raw = format!("{} {} not-run {} parked r{rev}", t.b, pos.base, job.id);
                bus.verdict_put(&key(&pos.base), &raw).await.unwrap();
                bus.state_put(&key(&pos.base), &raw).await.unwrap();
            }
            _ => {}
        }
        t.main = t.land(&t.main, &t.r.head);
        assert_ne!(job.base.as_ref(), Some(&t.main));
        let fx = t.queue_forge(true);
        let ask = format!(
            "Land: demo#8 head {}\nBuilds: {} {}\n",
            t.b, t.r.name, job.id
        );
        let asked = verify_ask(&fx, bus, 8, &t.b, ask).await;
        let cited = verify(&fx, bus, 8, &t.b, &[job.id.clone()].into_iter().collect()).await;
        let uncited = fx
            .run(async {
                let forge = crate::forge::for_repo(&fx.gh, &fx.s, "demo")?;
                Box::pin(crate::land::citations::verify_landing(
                    &forge, &fx.s, bus, "demo", 8, &t.b,
                ))
                .await
            })
            .await;
        let accepted = case == "same";
        assert_eq!(asked.is_ok(), accepted, "{case}: {asked:?}");
        assert_eq!(cited.is_ok(), accepted, "{case}: {cited:?}");
        assert_eq!(uncited.is_ok(), accepted, "{case}: {uncited:?}");
        if accepted {
            let found = uncited.unwrap();
            assert_eq!((&found.main, &found.tree), (&t.main, &pos.tree));
            assert!(found.builds.iter().any(|b| b.starts_with(&job.id)));
        }
        let gate = t.ask("8").await;
        let state = &gate.positions[0].states[0].1;
        assert_eq!(
            matches!(state, VerdictState::Pass(v) if v.contains(&job.id)),
            accepted,
            "{case}: {state:?}"
        );
        assert_eq!(t.jobs().await.len(), if accepted { 2 } else { 3 }, "{case}");
        t.r.stop().await;
    }
}

/// hgl-ai#2932: a pass of an older recipe on the projected base never covers a required
/// platform in a Land ask: the gate asks the active recipe, whose failure of the tree
/// vetoes. The build is still a true citation where neither recipe compares bases.
#[tokio::test]
async fn a_projected_pass_covers_a_land_ask_only_as_the_gate_would_reuse_it() {
    for marked in [true, false] {
        for (moved, failed) in [(false, false), (true, false), (true, true)] {
            let case = format!("marked={marked} moved={moved} failed={failed}");
            let mut t = Rig::manual(false).await;
            let bus = &t.r.b;
            let recipe = if marked {
                marked_recipe(true)
            } else {
                GATE_RECIPE.to_owned()
            };
            runs::recipe_put(bus, &recipe, None).await.unwrap();
            let report = t.ask("7 8").await;
            let jobs = t.jobs().await;
            let (pos, job) = (&report.positions[1], &jobs[1]);
            let base_tree = pos.base_tree.as_deref();
            t.finish_on(job, &json!(pos.tree), base_tree, BuildStatus::Pass)
                .await;
            if moved {
                let next = format!("{recipe}[[step]]\nname = 'more'\nrun = 'true'\n");
                runs::recipe_put(bus, &next, None).await.unwrap();
            }
            if failed {
                let (rev, base) = (t.r.rev().await, "f".repeat(40));
                let key = hgl_ai_proto::build::verdict_key("demo", 8, t.r.name, &t.b, &base, rev);
                let raw = format!(
                    "{} {base} fail 20261212-100000-bba001 parked r{rev} tree={}",
                    t.b, pos.tree
                );
                bus.verdict_put(&key, &raw).await.unwrap();
            }
            t.main = t.land(&t.main, &t.r.head);
            let fx = t.queue_forge(true);
            let ask = format!(
                "Land: demo#8 head {}\nBuilds: {} {}\n",
                t.b, t.r.name, job.id
            );
            let asked = verify_ask(&fx, bus, 8, &t.b, ask).await;
            assert_eq!(asked.is_ok(), !moved, "{case}: {asked:?}");
            let cited = verify(&fx, bus, 8, &t.b, &[job.id.clone()].into_iter().collect()).await;
            assert_eq!(cited.is_ok(), !moved || !marked, "{case}: {cited:?}");
            let gate = t.ask("8").await;
            let state = &gate.positions[0].states[0].1;
            let reused = matches!(state, VerdictState::Pass(v) if v.contains(&job.id));
            assert_eq!(reused, !moved, "{case}: {state:?}");
            t.r.stop().await;
        }
    }
}

/// hgl-ai#2932: citations are counted under one recipe revision. One activated before the
/// check ends refuses it, or two platforms could count under two recipes.
#[tokio::test]
async fn a_recipe_activated_during_a_citation_check_refuses_it() {
    for case in ["ask", "cited", "none"] {
        let mut t = Rig::manual(false).await;
        let bus = &t.r.b;
        let report = t.ask("7 8").await;
        let jobs = t.jobs().await;
        let (pos, job) = (&report.positions[1], &jobs[1]);
        let base_tree = pos.base_tree.as_deref();
        t.finish_on(job, &json!(pos.tree), base_tree, BuildStatus::Pass)
            .await;
        t.main = t.land(&t.main, &t.r.head);
        let forge = || {
            let mut fx = t.queue_forge(true);
            if case == "none" {
                fx.api.set(|r| r.change_file(8, "b.txt", "before\n", "b\n"));
                fx.s.gates.get_mut("demo").unwrap().verdicts_skip_paths = vec![r"^b\.txt$".into()];
            }
            fx
        };
        let check = async |fx: &Fixture| {
            let builds = match case {
                "cited" => {
                    let ids = [job.id.clone()].into_iter().collect();
                    return verify(fx, bus, 8, &t.b, &ids).await.map(|_| ());
                }
                "ask" => format!("{} {}", t.r.name, job.id),
                _ => "none".into(),
            };
            let ask = format!("Land: demo#8 head {}\nBuilds: {builds}\n", t.b);
            verify_ask(fx, bus, 8, &t.b, ask).await.map(|_| ())
        };
        check(&forge())
            .await
            .unwrap_or_else(|e| panic!("{case}: {e}"));
        // At the last forge read, after every citation was counted.
        let fx = forge();
        let next = format!("{GATE_RECIPE}[[step]]\nname = 'more'\nrun = 'true'\n");
        super::landing_tree::switch_recipe_on_read(&t, &fx, "branches/main", 2, next).await;
        let err = check(&fx).await.unwrap_err().to_string();
        assert!(err.contains("recipe changed"), "{case}: {err}");
        t.r.stop().await;
    }
}

/// hgl-ai#2932: a pass on this very main under an older recipe is a true citation, but the
/// gate asks the active recipe, so it covers no required platform.
#[tokio::test]
async fn an_exact_pass_of_an_older_recipe_covers_no_land_ask() {
    let t = Rig::manual(false).await;
    let bus = &t.r.b;
    let report = t.ask("7").await;
    let job = t.jobs().await.remove(0);
    assert_eq!(job.base.as_ref(), Some(&t.main));
    t.finish(&job, &json!(report.positions[0].tree), BuildStatus::Pass)
        .await;
    let fx = t.queue_forge(false);
    let ids = [job.id.clone()].into_iter().collect();
    let ask = format!(
        "Land: demo#7 head {}\nBuilds: {} {}\n",
        t.r.head, t.r.name, job.id
    );
    verify_ask(&fx, bus, 7, &t.r.head, ask.clone())
        .await
        .unwrap();
    let next = format!("{GATE_RECIPE}[[step]]\nname = 'more'\nrun = 'true'\n");
    runs::recipe_put(bus, &next, None).await.unwrap();
    let err = verify_ask(&fx, bus, 7, &t.r.head, ask)
        .await
        .unwrap_err()
        .to_string();
    assert!(err.contains("missing gate verdict citations"), "{err}");
    verify(&fx, bus, 7, &t.r.head, &ids).await.unwrap();
    let gate = t.ask("7").await;
    let state = &gate.positions[0].states[0].1;
    assert!(!matches!(state, VerdictState::Pass(_)), "{state:?}");
    t.r.stop().await;
}

/// hgl-ai#2932: a failure of the tree recorded after a projected pass was counted vetoes it
/// before the check accepts, as it does at the gate.
#[tokio::test]
async fn a_failure_recorded_during_a_citation_check_vetoes_a_projected_pass() {
    for asked in [true, false] {
        let mut t = Rig::manual(false).await;
        let bus = &t.r.b;
        let report = t.ask("7 8").await;
        let jobs = t.jobs().await;
        let (pos, job) = (&report.positions[1], &jobs[1]);
        t.finish(job, &json!(pos.tree), BuildStatus::Pass).await;
        t.main = t.land(&t.main, &t.r.head);
        let check = async |fx: &Fixture| {
            if asked {
                let ask = format!(
                    "Land: demo#8 head {}\nBuilds: {} {}\n",
                    t.b, t.r.name, job.id
                );
                return verify_ask(fx, bus, 8, &t.b, ask).await.map(|_| ());
            }
            let ids = [job.id.clone()].into_iter().collect();
            verify(fx, bus, 8, &t.b, &ids).await.map(|_| ())
        };
        check(&t.queue_forge(true)).await.unwrap();
        // At the last forge read, after the citation was counted.
        let (rev, base) = (t.r.rev().await, "f".repeat(40));
        let key = hgl_ai_proto::build::verdict_key("demo", 8, t.r.name, &t.b, &base, rev);
        let raw = format!(
            "{} {base} fail 20261212-100000-bba001 parked r{rev} tree={}",
            t.b, pos.tree
        );
        let other = Bus::connect_url(&t.r.h.url, None).await.unwrap();
        let fx = t.queue_forge(true);
        fx.api.on(
            Method::Get,
            "branches/main",
            2,
            Hook::BeforeAsync(Box::pin(async move {
                other.verdict_put(&key, &raw).await.unwrap();
            })),
        );
        let err = check(&fx).await.unwrap_err().to_string();
        assert!(err.contains("no longer covers"), "asked={asked}: {err}");
        t.r.stop().await;
    }
}

#[tokio::test]
async fn land_citations_require_the_live_merge_tree_and_accept_a_projected_base() {
    let mut t = Rig::manual(false).await;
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
    let projected = run.clone();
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
    let fx = t.queue_forge(true);
    let empty = verify(&fx, bus, 8, &t.b, &Default::default())
        .await
        .unwrap();
    assert_eq!(empty.tree, pos.tree);
    assert!(empty.builds.is_empty());
    let untrusted = [good.clone()].into_iter().collect();
    let err = verify(&fx, bus, 8, &t.b, &untrusted)
        .await
        .unwrap_err()
        .to_string();
    assert!(err.contains("no matching builder verdict"), "{err}");
    runs::verdict_put(bus, &jobs[1], &projected, None)
        .await
        .unwrap();
    let ids = [good.clone(), "2333a1".into(), run.id.clone()]
        .into_iter()
        .collect();
    let err = verify(&fx, bus, 8, &t.b, &ids)
        .await
        .unwrap_err()
        .to_string();
    for expected in [&pos.tree, &head_only, &older, "2333a1", "02e064"] {
        assert!(err.contains(expected), "{err}");
    }
    assert!(!err.contains(&good));
    let ids = [good.clone()].into_iter().collect();
    let verified = verify(&fx, bus, 8, &t.b, &ids).await.unwrap();
    assert_eq!(verified.tree, pos.tree);
    assert!(verified.text().contains(&format!("base_sha {}", pos.base)));

    // End-to-end ask verification refuses prose-only asks and unskipped `Builds: none`,
    // accepts `Builds: none` when verdicts_skip_paths covers the PR, and accepts `Builds:`.
    let prose_ask = format!(
        "Land: demo#8 head {}\nBuilds 2333a1 and 1c9cff passed.\n",
        t.b
    );
    assert!(
        verify_ask(&fx, bus, 8, &t.b, prose_ask)
            .await
            .unwrap_err()
            .to_string()
            .contains("Builds:")
    );
    let mut skipped_fx = t.queue_forge(true);
    skipped_fx.api.set(|r| {
        r.change_file(8, "b.txt", "before\n", "b\n");
    });
    skipped_fx
        .s
        .gates
        .get_mut("demo")
        .unwrap()
        .verdicts_skip_paths = vec![r"^docs/".into()];
    assert!(
        verify_ask(
            &skipped_fx,
            bus,
            8,
            &t.b,
            format!("Land: demo#8 head {}\nBuilds: none\n", t.b)
        )
        .await
        .unwrap_err()
        .to_string()
        .contains("verdicts_skip_paths")
    );
    skipped_fx
        .s
        .gates
        .get_mut("demo")
        .unwrap()
        .verdicts_skip_paths = vec![r"^b\.txt$".into()];
    assert!(
        verify_ask(
            &skipped_fx,
            bus,
            8,
            &t.b,
            format!("Land: demo#8 head {}\nBuilds: none\n", t.b)
        )
        .await
        .unwrap()
        .is_some()
    );
    let valid_ask = format!(
        "Land: demo#8 head {} onto main {}\nBuilds: {} {good}\n",
        t.b, t.main, t.r.name
    );
    assert!(
        verify_ask(&fx, bus, 8, &t.b, valid_ask)
            .await
            .unwrap()
            .is_some()
    );

    // A Builds: none check must fail if main moves between the skip read and completion.
    let mut moved_skip = t.queue_forge(true);
    moved_skip.api.set(|r| {
        r.change_file(8, "b.txt", "before\n", "b\n");
    });
    moved_skip
        .s
        .gates
        .get_mut("demo")
        .unwrap()
        .verdicts_skip_paths = vec![r"^b\.txt$".into()];
    let changed = t.c.clone();
    moved_skip
        .api
        .change_on_read("branches/main", 2, move |r| r.main = changed);
    assert!(
        verify_ask(
            &moved_skip,
            bus,
            8,
            &t.b,
            format!("Land: demo#8 head {}\nBuilds: none\n", t.b)
        )
        .await
        .unwrap_err()
        .to_string()
        .contains("main moved")
    );

    // When the gate requires multiple verdicts, citing only one or using a
    // non-gate completion for the missing platform is refused.
    let other = if t.r.name == "linux" { "mac" } else { "linux" };
    let mut multi_fx = t.queue_forge(true);
    multi_fx
        .s
        .gates
        .get_mut("demo")
        .unwrap()
        .verdicts
        .push(other.into());
    assert!(
        verify_ask(
            &multi_fx,
            bus,
            8,
            &t.b,
            format!("Land: demo#8 head {}\nBuilds: {} {good}\n", t.b, t.r.name)
        )
        .await
        .unwrap_err()
        .to_string()
        .contains(&format!("missing gate verdict citations for: {other}"))
    );
    let other_platform = if other == "mac" {
        hgl_ai_proto::build::Platform::Macos
    } else {
        hgl_ai_proto::build::Platform::Linux
    };
    let mut nongate_job = jobs[1].clone();
    nongate_job.id = "20261212-100000-445566".into();
    nongate_job.reply_to = hgl_ai_proto::build::reply_seat(&nongate_job.id).unwrap();
    nongate_job.verdict = None;
    let mut nongate_run = projected.clone();
    nongate_run.id.clone_from(&nongate_job.id);
    nongate_run.platform = other_platform;
    let completion = write_completion(bus, &nongate_job, &nongate_run, 91).await;
    let nongate_record = hgl_ai_proto::build::RunRecord {
        summary: nongate_run.clone(),
        completion: Some(completion),
        handoff: None,
    };
    bus.build_put(
        &hgl_ai_proto::build::run_key(&nongate_run.id),
        &serde_json::to_vec(&nongate_record).unwrap(),
    )
    .await
    .unwrap();
    assert!(
        verify_ask(
            &multi_fx,
            bus,
            8,
            &t.b,
            format!(
                "Land: demo#8 head {}\nBuilds: {} {good}, {other} {}\n",
                t.b, t.r.name, nongate_run.id
            )
        )
        .await
        .unwrap_err()
        .to_string()
        .contains(&format!("missing gate verdict citations for: {other}"))
    );
    let mut other_job = jobs[1].clone();
    other_job.id = "20261212-100000-778899".into();
    other_job.verdict = Some(other.into());
    let mut other_run = projected.clone();
    other_run.id.clone_from(&other_job.id);
    other_run.platform = other_platform;
    runs::run_put(bus, &other_run).await.unwrap();
    runs::verdict_put(bus, &other_job, &other_run, None)
        .await
        .unwrap();
    // A full ID for the other platform in prose only (omitted from Builds:)
    // is still verified, but does not satisfy the Builds: verdict coverage check.
    assert!(
        verify_ask(
            &multi_fx,
            bus,
            8,
            &t.b,
            format!(
                "Land: demo#8 head {}\nEvidence {}\nBuilds: {} {good}\n",
                t.b, other_run.id, t.r.name
            )
        )
        .await
        .unwrap_err()
        .to_string()
        .contains(&format!("missing gate verdict citations for: {other}"))
    );
    assert!(
        verify_ask(
            &multi_fx,
            bus,
            8,
            &t.b,
            format!(
                "Land: demo#8 head {}\nBuilds: {} {good}, {other} {}\n",
                t.b, t.r.name, other_run.id
            )
        )
        .await
        .unwrap()
        .is_some()
    );

    let moved = t.queue_forge(true);
    let changed = t.c.clone();
    moved
        .api
        .change_on_read("branches/main", 2, move |r| r.main = changed);
    assert!(
        verify(&moved, bus, 8, &t.b, &ids)
            .await
            .unwrap_err()
            .to_string()
            .contains("main moved")
    );
    t.r.stop().await;
}

async fn write_completion(
    bus: &Bus,
    job: &BuildJob,
    summary: &Summary,
    delivery: u64,
) -> hgl_ai_proto::build::CompletionProvenance {
    use hgl_ai_proto::build::{
        BUILD_COMPLETION_VERSION, BuildCompletion, CompletionProvenance, completion_delivery_key,
        completion_digest,
    };
    let completion = BuildCompletion {
        v: BUILD_COMPLETION_VERSION,
        delivery,
        job: job.clone(),
        summary: summary.clone(),
    };
    completion.check().unwrap();
    let bytes = serde_json::to_vec(&completion).unwrap();
    CompletionProvenance {
        delivery,
        completion_rev: bus
            .build_put(&completion_delivery_key(delivery), &bytes)
            .await
            .unwrap(),
        digest: completion_digest(&bytes),
    }
}

#[tokio::test]
async fn a_passing_gate_completion_cannot_override_another_runs_final_failure() {
    use hgl_ai_proto::build::{RunRecord, reply_seat, run_key};

    let t = Rig::manual(false).await;
    let report = t.ask("7").await;
    let bus = &t.r.b;
    let mut job = t.jobs().await.remove(0);
    let mut summary = t.run(&job).await;
    summary.tree = Some(report.positions[0].tree.clone());
    summary.base_sha.clone_from(&job.base);
    summary.status = BuildStatus::Fail;
    assert!(
        runs::verdict_put_claimed(bus, &job, &summary, None, 41)
            .await
            .unwrap()
    );

    // A second build of the same pair keeps its pass but loses the verdict.
    job.id = "20261212-130000-aa1234".into();
    job.reply_to = reply_seat(&job.id).unwrap();
    summary.id.clone_from(&job.id);
    summary.status = BuildStatus::Pass;
    assert!(
        !runs::verdict_put_claimed(bus, &job, &summary, None, 42)
            .await
            .unwrap()
    );
    let record = RunRecord {
        completion: Some(write_completion(bus, &job, &summary, 42).await),
        summary,
        handoff: None,
    };
    bus.build_put(&run_key(&job.id), &serde_json::to_vec(&record).unwrap())
        .await
        .unwrap();
    let fx = t.queue_forge(false);
    let ids = [job.id.clone()].into_iter().collect();
    let error = verify(&fx, bus, 7, &t.r.head, &ids)
        .await
        .unwrap_err()
        .to_string();
    assert!(
        error.contains(&job.id)
            && error.contains("no matching builder verdict")
            && error.contains("completion carries a job verdict"),
        "{error}"
    );
    t.r.stop().await;
}

#[path = "rerun.rs"]
mod rerun;

#[tokio::test]
async fn a_non_gate_citation_needs_the_winning_unfenced_builder_completion() {
    use hgl_ai_proto::build::{BuildMove, RunRecord, move_key, run_key};

    let t = Rig::manual(false).await;
    let report = t.ask("7").await;
    let bus = &t.r.b;
    let mut job = t.jobs().await.remove(0);
    job.verdict = None;
    job.at_ready = false;
    job.issue = 0;
    let mut summary = t.run(&job).await;
    summary.issue = None;
    summary.status = BuildStatus::Pass;
    summary.tree = Some(report.positions[0].tree.clone());
    summary.base_sha.clone_from(&job.base);
    let delivery = 42;
    let proof = write_completion(bus, &job, &summary, delivery).await;
    let key = run_key(&job.id);
    let fx = t.queue_forge(false);
    let ids = [job.id.clone()].into_iter().collect();
    let check = || verify(&fx, bus, 7, &t.r.head, &ids);
    let mut record = RunRecord {
        summary,
        completion: None,
        handoff: None,
    };
    // Orphan protected bytes and a seat-written pass are insufficient.
    bus.build_put(&key, &serde_json::to_vec(&record).unwrap())
        .await
        .unwrap();
    let err = check().await.unwrap_err().to_string();
    assert!(err.contains("no completion proof"), "{err}");

    let mut wrong = proof.clone();
    wrong.digest = "0".repeat(64);
    record.completion = Some(wrong);
    bus.build_put(&key, &serde_json::to_vec(&record).unwrap())
        .await
        .unwrap();
    let err = check().await.unwrap_err().to_string();
    assert!(err.contains("completion digest mismatch"), "{err}");

    let mut rev_zero = proof.clone();
    rev_zero.completion_rev = 0;
    record.completion = Some(rev_zero);
    bus.build_put(&key, &serde_json::to_vec(&record).unwrap())
        .await
        .unwrap();
    let err = check().await.unwrap_err().to_string();
    assert!(err.contains("completion_rev is 0"), "{err}");

    let mut missing_rev = proof.clone();
    missing_rev.completion_rev = 1;
    record.completion = Some(missing_rev);
    bus.build_put(&key, &serde_json::to_vec(&record).unwrap())
        .await
        .unwrap();
    let err = check().await.unwrap_err().to_string();
    assert!(err.contains("missing completion proof"), "{err}");

    let mut bad_delivery = proof.clone();
    bad_delivery.delivery = delivery + 1;
    let bad_del_rev = bus
        .build_put(
            &hgl_ai_proto::build::completion_delivery_key(bad_delivery.delivery),
            &bus.build_get_revision(
                &hgl_ai_proto::build::completion_delivery_key(delivery),
                proof.completion_rev,
            )
            .await
            .unwrap()
            .unwrap()
            .value,
        )
        .await
        .unwrap();
    bad_delivery.completion_rev = bad_del_rev;
    record.completion = Some(bad_delivery);
    bus.build_put(&key, &serde_json::to_vec(&record).unwrap())
        .await
        .unwrap();
    let err = check().await.unwrap_err().to_string();
    assert!(err.contains("completion delivery mismatch"), "{err}");

    let invalid_json_rev = bus
        .build_put(
            &hgl_ai_proto::build::completion_delivery_key(delivery + 2),
            b"not-json",
        )
        .await
        .unwrap();
    record.completion = Some(hgl_ai_proto::build::CompletionProvenance {
        delivery: delivery + 2,
        completion_rev: invalid_json_rev,
        digest: hgl_ai_proto::build::completion_digest(b"not-json"),
    });
    bus.build_put(&key, &serde_json::to_vec(&record).unwrap())
        .await
        .unwrap();
    let err = check().await.unwrap_err().to_string();
    assert!(err.contains("invalid completion record JSON"), "{err}");

    let mut summary_diff = record.summary.clone();
    summary_diff.wall_ms += 1;
    let diff_proof = write_completion(bus, &job, &summary_diff, delivery + 3).await;
    record.completion = Some(diff_proof);
    bus.build_put(&key, &serde_json::to_vec(&record).unwrap())
        .await
        .unwrap();
    let err = check().await.unwrap_err().to_string();
    assert!(
        err.contains("completion summary differs from run record"),
        "{err}"
    );

    let mut rev_above = proof.clone();
    rev_above.completion_rev = u64::MAX;
    record.completion = Some(rev_above);
    bus.build_put(&key, &serde_json::to_vec(&record).unwrap())
        .await
        .unwrap();
    let err = check().await.unwrap_err().to_string();
    assert!(err.contains("not below run revision"), "{err}");

    record.completion = Some(proof.clone());
    record.handoff = Some(BuildMove {
        through: delivery,
        job: job.clone(),
        from: Some(record.summary.host.clone()),
        to: Some("spare".into()),
    });
    bus.build_put(&key, &serde_json::to_vec(&record).unwrap())
        .await
        .unwrap();
    let err = check().await.unwrap_err().to_string();
    assert!(err.contains("run record has a pending handoff"), "{err}");
    record.handoff = None;

    record.completion = Some(proof);
    bus.build_put(&key, &serde_json::to_vec(&record).unwrap())
        .await
        .unwrap();
    assert_eq!(check().await.unwrap().tree, report.positions[0].tree);
    let handoff = BuildMove {
        through: delivery,
        job: job.clone(),
        from: Some(record.summary.host),
        to: Some("spare".into()),
    };
    bus.state_put(
        &move_key(&job.id),
        &serde_json::to_string(&handoff).unwrap(),
    )
    .await
    .unwrap();
    let err = check().await.unwrap_err().to_string();
    assert!(
        err.contains("no matching builder verdict or completion")
            && err.contains("movement does not own delivery"),
        "{err}"
    );
    t.r.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn land_accepts_a_finished_recipe_run_without_a_gate_verdict() {
    use hgl_ai_proto::build::{BUILD_VERSION, new_build_id, reply_seat};

    let t = Rig::start(true).await;
    let mut fx = t.queue_forge(false);
    fx.s.gates.get_mut("demo").unwrap().verdicts.clear();
    let bus = &t.r.b;
    let builder = bus.builders().await.unwrap().remove(0);
    let id = new_build_id();
    let job = BuildJob {
        v: BUILD_VERSION,
        id: id.clone(),
        repo: "demo".into(),
        head: t.r.head.clone(),
        base: Some(t.main.clone()),
        issue: 7,
        steps: None,
        recipe_rev: Some(t.r.rev().await),
        keep_going: false,
        cold: false,
        worktree: false,
        measurement: false,
        worktree_trigger: None,
        source: None,
        verdict: None,
        full: false,
        at_ready: false,
        train_base: Vec::new(),
        reply_to: reply_seat(&id).unwrap(),
        notify: None,
        requester: "w1".into(),
    };
    let mut replies = bus.inbox(&job.reply_to).await.unwrap();
    hgl_ai_build::request::send(bus, Seat::new("w1").unwrap(), &builder, &job)
        .await
        .unwrap();
    let reply = replies
        .fetch(1, Duration::MAX)
        .await
        .unwrap()
        .pop()
        .unwrap();
    let run = runs::parse_receipt(&reply.note, &id).unwrap();
    assert_eq!(run.status, BuildStatus::Pass, "{run:?}");
    assert_eq!(
        t.r.state(None, &t.r.head, &t.main).await,
        VerdictState::Missing(None)
    );

    let ask = format!(
        "Land: demo#7 head {} onto main {}\nBuilds: {} {id}\n",
        t.r.head, t.main, t.r.name
    );
    let verified = verify_ask(&fx, bus, 7, &t.r.head, ask)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(Some(verified.tree), run.tree);
    assert_eq!(verified.builds.len(), 1);
    assert!(verified.builds[0].contains(&id));
    t.r.stop().await;
}

#[tokio::test]
async fn a_passing_nongate_repo_build_verifies_via_builder_completion_and_names_missing_proof() {
    let t = Rig::manual(false).await;
    let report = t.ask("7").await;
    let bus = &t.r.b;
    let mut job = t.jobs().await.remove(0);
    job.verdict = None;
    job.at_ready = false;
    let mut summary = t.run(&job).await;
    summary.status = BuildStatus::Pass;
    summary.tree = Some(report.positions[0].tree.clone());
    summary.base_sha.clone_from(&job.base);
    summary.executor = "local".into();

    // Repository with no configured local verdicts (like hgraph).
    let mut fx = t.queue_forge(false);
    fx.s.gates.get_mut("demo").unwrap().verdicts.clear();

    // Without builder completion provenance (what refused 20261213-030516-0d1c0e,
    // 20261213-030516-20d042 and 20261213-030517-aa5c1d), verify_ask refuses and names why.
    runs::run_put(bus, &summary).await.unwrap();
    let ask = format!(
        "Land: demo#7 head {} onto main {}\nBuilds: {} {}\n",
        t.r.head, t.main, t.r.name, job.id
    );
    let err = verify_ask(&fx, bus, 7, &t.r.head, ask.clone())
        .await
        .unwrap_err()
        .to_string();
    assert!(
        err.contains(&job.id) && err.contains("no completion proof") && !err.contains("foreground"),
        "{err}"
    );

    // A foreground run and a native builder both use the local executor.
    let mut foreground = summary.clone();
    foreground.builder_job = false;
    foreground.issue = None;
    foreground.base = None;
    foreground.base_sha = None;
    foreground.tree = Some(git(
        &t.r.seed,
        &["rev-parse", &format!("{}^{{tree}}", t.r.head)],
    ));
    assert_ne!(foreground.tree, summary.tree);
    runs::run_put(bus, &foreground).await.unwrap();
    let err = verify_ask(&fx, bus, 7, &t.r.head, ask.clone())
        .await
        .unwrap_err()
        .to_string();
    assert!(
        err.contains(&job.id)
            && err.contains("foreground run has no builder job")
            && err.contains(&format!(
                "hgl-ai build run demo --platform {} --head {} --base {} --issue 7",
                foreground.platform, t.r.head, t.main
            )),
        "{err}"
    );

    // When published through the builder's claimed run writer (`run_put_claimed`),
    // builder completion evidence is written and the passing build verifies.
    assert!(
        runs::run_put_claimed(bus, &summary, &job, 99)
            .await
            .unwrap()
    );
    let verified = verify_ask(&fx, bus, 7, &t.r.head, ask)
        .await
        .unwrap()
        .expect("ask with cited build ID verifies");
    assert_eq!(verified.tree, report.positions[0].tree);
    assert_eq!(verified.builds.len(), 1);
    assert!(verified.builds[0].contains(&job.id));
    t.r.stop().await;
}

#[tokio::test]
async fn foreground_citations_recommend_gate_only_for_required_builds() {
    let mut t = Rig::manual(false).await;
    t.r.head = commit_on(&t.r.seed, "feature", &t.main, "g.txt", "g\n");
    let report = t.ask("7").await;
    let bus = &t.r.b;
    let job = t.jobs().await.remove(0);
    let mut run = t.run(&job).await;
    run.id = "20261212-100000-2333a1".into();
    run.builder_job = false;
    run.executor = "local".into();
    run.issue = None;
    run.base = None;
    run.status = BuildStatus::Pass;
    run.tree = Some(report.positions[0].tree.clone());
    runs::run_put(bus, &run).await.unwrap();

    // The PR head already includes this base, so a clean run has the merge tree.
    let mut fx = t.queue_forge(false);
    fx.api.set(|r| r.change_file(7, "g.txt", "", "g\n"));
    let ask = format!("Land: demo#7 head {}\nBuilds: {}\n", t.r.head, run.id);
    let gate = "hgl-ai build gate demo 7";
    let build = format!(
        "hgl-ai build run demo --platform {} --head {} --base {} --issue 7",
        run.platform, t.r.head, t.main
    );
    let err = verify_ask(&fx, bus, 7, &t.r.head, ask.clone())
        .await
        .unwrap_err()
        .to_string();
    assert!(err.contains(gate) && !err.contains(&build), "{err}");

    t.finish(&job, &json!(run.tree), BuildStatus::Pass).await;
    run.dirty = true;
    run.tree = None;
    runs::run_put(bus, &run).await.unwrap();
    let prose = format!(
        "Land: demo#7 head {}\nBuilds: {}\nAlso ran {}\n",
        t.r.head, job.id, run.id
    );
    let err = verify_ask(&fx, bus, 7, &t.r.head, prose)
        .await
        .unwrap_err()
        .to_string();
    assert!(err.contains(&build) && !err.contains(gate), "{err}");

    fx.s.gates.get_mut("demo").unwrap().verdicts_skip_paths = vec![r"^g\.txt$".into()];
    let err = verify_ask(&fx, bus, 7, &t.r.head, ask)
        .await
        .unwrap_err()
        .to_string();
    assert!(err.contains(&build) && !err.contains(gate), "{err}");
    t.r.stop().await;
}

/// hgl-ai#3047: each change of the queue fetched every head twice and merged them all again.
#[tokio::test]
async fn a_changed_queue_fetches_only_what_the_checkout_lacks() {
    let mut t = Rig::start(false).await;
    let mut coord = Coordinator::default();
    t.review(7, &t.r.head, Verdict::Clean).await;
    t.review(8, &t.b, Verdict::Clean).await;
    t.git.fetches();
    t.reconcile(&mut coord, false).await.unwrap();
    assert_eq!(t.git.fetches(), 1, "one checkout serves the whole look");
    // #9 is open, so its head is already here when it joins, and when it leaves.
    t.review(9, &t.c, Verdict::Clean).await;
    t.reconcile(&mut coord, false).await.unwrap();
    let joined = t.snapshot().await;
    assert_eq!(joined["targets"].as_array().unwrap().len(), 3);
    t.review(9, &t.c, Verdict::Findings).await;
    t.reconcile(&mut coord, false).await.unwrap();
    assert_eq!(t.git.fetches(), 0, "the queue changed twice, no commit did");
    let left = t.snapshot().await;
    assert_eq!(left["targets"].as_array().unwrap().len(), 2);
    assert_eq!(left["positions"][1], joined["positions"][1]);
    t.same_when_fresh(&left).await;

    // A new head, then a new main: one incremental fetch each.
    t.b = commit_on(&t.r.seed, "b", &t.b, "b.txt", "again");
    t.review(8, &t.b, Verdict::Clean).await;
    t.reconcile(&mut coord, false).await.unwrap();
    assert_eq!(t.git.fetches(), 1);
    assert_eq!(t.git.wanted(), [t.b.clone()]);
    let moved = t.snapshot().await;
    assert_eq!(moved["positions"][1]["head"], json!(t.b));
    assert_eq!(moved["positions"][0], left["positions"][0]);
    t.same_when_fresh(&moved).await;
    t.main = commit_on(&t.r.seed, "main", &t.main, "main.txt", "again");
    t.reconcile(&mut coord, false).await.unwrap();
    assert_eq!(t.git.fetches(), 1);
    assert_eq!(t.git.wanted(), [t.main.clone()]);
    let landed = t.snapshot().await;
    assert_eq!(landed["main"], json!(t.main));
    assert_eq!(landed["positions"].as_array().unwrap().len(), 2);
    assert_ne!(landed["positions"][0], moved["positions"][0]);
    t.same_when_fresh(&landed).await;
    t.r.stop().await;
}

/// A release recipe classifies each exempt candidate in the checkout, not from the remote.
#[tokio::test]
async fn a_release_recipe_adds_no_fetch_to_a_look() {
    let mut t = Rig::start(false).await;
    t.s.gates.get_mut("demo").unwrap().verdicts_skip_paths = vec![r"\.txt$".into()];
    let recipe = format!("{GATE_RECIPE}[release]\npaths = [\"g.txt\"]\nsteps = [\"check\"]\n");
    hgl_ai_build::store::recipe_put(&t.r.b, &recipe, None)
        .await
        .unwrap();
    let mut coord = Coordinator::default();
    t.review(7, &t.r.head, Verdict::Clean).await;
    t.review(8, &t.b, Verdict::Clean).await;
    t.git.fetches();
    t.reconcile(&mut coord, false).await.unwrap();
    assert_eq!(t.git.fetches(), 1);
    let first = t.snapshot().await;
    assert_eq!(first["positions"][0]["skip"], json!(false), "a release cut");
    assert_eq!(first["positions"][1]["skip"], json!(true));
    t.review(9, &t.c, Verdict::Clean).await;
    t.reconcile(&mut coord, false).await.unwrap();
    assert_eq!(t.git.fetches(), 0, "every commit is held");
    let joined = t.snapshot().await;
    assert_eq!(joined["targets"].as_array().unwrap().len(), 3);
    t.same_when_fresh(&joined).await;
    t.r.stop().await;
}

/// Main moves apart from a reviewed head: its carry is compared once for the whole look, and
/// not again when the queue changes. Heads, receipts and holds are still read each time.
#[tokio::test]
async fn a_disjoint_main_advance_is_compared_once() {
    let mut t = Rig::start(false).await;
    t.review(7, &t.r.head, Verdict::Clean).await;
    t.review(8, &t.b, Verdict::Clean).await;
    let reviewed = t.main.clone();
    t.main = commit_on(&t.r.seed, "main", &reviewed, "main.txt", "again");
    let forge = || {
        let fx = t.queue_forge(false);
        fx.api.set(|r| {
            r.commit(&reviewed, &t.r.m1);
            r.commit(&t.main, &reviewed);
            r.file(&t.main, "main.txt", "again");
            for (head, path) in [(&t.r.head, "g.txt"), (&t.b, "b.txt"), (&t.c, "c.txt")] {
                r.commit(head, &t.r.m1);
                r.file(head, path, "head");
            }
        });
        fx
    };
    // Whether each forge read is a comparison, up to the second read of #7 and after it.
    let split = |fx: &Fixture| {
        let calls = fx.api.calls();
        let compares = |c: &crate::testutil::forgejo::Call| {
            c.path.ends_with("/commits") || c.path.contains("/git/")
        };
        let pulls = calls.iter().enumerate();
        let pulls: Vec<_> = pulls
            .filter(|(_, c)| c.path.ends_with("/pulls/7"))
            .collect();
        assert!(pulls.len() > 1, "the look confirms its queue");
        let (first, after) = calls.split_at(pulls[1].0);
        [first, after].map(|calls| calls.iter().filter(|c| compares(c)).count())
    };
    let mut coord = Coordinator::default();
    let fx = forge();
    t.look(&mut coord, &fx).await.unwrap();
    let [compared, again] = split(&fx);
    assert!(compared > 0, "both receipts name the earlier main");
    assert_eq!(again, 0, "confirmation repeats no comparison");
    assert_eq!(t.snapshot().await["targets"].as_array().unwrap().len(), 2);

    // #9 was reviewed on the new main. Its joining compares nothing.
    t.review(9, &t.c, Verdict::Clean).await;
    let fx = forge();
    t.look(&mut coord, &fx).await.unwrap();
    assert_eq!(split(&fx), [0, 0]);
    assert_eq!(t.snapshot().await["targets"].as_array().unwrap().len(), 3);

    // A hold set before the confirmation still stops the look.
    t.review(9, &t.c, Verdict::Findings).await;
    let fx = forge();
    fx.api
        .change_on_read("pulls/8", 2, |r| r.set_labels(8, &["hold"]));
    let held = t.look(&mut coord, &fx).await;
    assert!(matches!(held, Err(crate::Error::Locked(_))), "{held:?}");
    t.r.stop().await;
}
