//! hgl-ai#1741: the coordinator asks for a pull request's gate builds at its Ready, beside
//! the review. Time is scripted and nothing is built: a builder is a record whose queue the
//! test reads, and its verdicts are written by hand.

use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};

use chrono::{DateTime, TimeDelta, Utc};
use hgl_ai_proto::build::{BuildJob, BuildStatus, StepStatus, builder_inbox};

use super::train::parked_builder;
use super::*;
use crate::builds::at_ready::{self, Clock, Ports, Pull};
use crate::builds::{GateBuilds, VerdictState};
use crate::testutil::forgejo::{Fixture, Hook};

struct Scripted(Mutex<DateTime<Utc>>);

impl Scripted {
    fn new() -> Scripted {
        Scripted(Mutex::new("2026-12-11T12:00:00Z".parse().unwrap()))
    }
    fn advance(&self, by: TimeDelta) {
        *self.0.lock().unwrap() += by;
    }
}

impl Clock for Scripted {
    fn now(&self) -> DateTime<Utc> {
        *self.0.lock().unwrap()
    }
}

/// The forge a test scripts, and the gate as `build gate` reaches it.
/// What runs once, as the gate call begins: the rest of the world while an ask is in flight.
type Before<'a> =
    Box<dyn FnOnce() -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + 'a>> + 'a>;

struct TestPorts<'a> {
    fx: &'a Fixture,
    s: &'a crate::Settings,
    before: Mutex<Option<Before<'a>>>,
    /// Cancellations that fail, as a hub that does not answer.
    cancel_fails: &'a AtomicUsize,
}

async fn read_pull(fx: &Fixture, repo: &str, pr: u64) -> crate::Result<Pull> {
    let p = fx
        .run(crate::gate::fetch_pr(&fx.gh, &fx.s, repo, pr))
        .await?;
    Ok(Pull {
        open: !p.merged && p.state == "open",
        head: p.head,
    })
}

impl Ports for TestPorts<'_> {
    async fn pull(&self, repo: &str, pr: u64) -> crate::Result<Pull> {
        read_pull(self.fx, repo, pr).await
    }

    async fn gate(
        &self,
        bus: &Bus,
        builds: &GateBuilds,
        repo: &str,
        pr: u64,
        head: &str,
    ) -> crate::Result<(String, Vec<(String, VerdictState)>)> {
        let before = self.before.lock().unwrap().take();
        if let Some(before) = before {
            before().await;
        }
        let (_, main, states) = self
            .fx
            .run(crate::builds::gate(
                &self.fx.gh,
                self.s,
                bus,
                builds,
                repo,
                pr,
                Some(head),
            ))
            .await?;
        Ok((main, states))
    }

    async fn before_cancel(&self) -> crate::Result<()> {
        // One test task: the load and the subtraction are not raced.
        if self.cancel_fails.load(Ordering::SeqCst) > 0 {
            self.cancel_fails.fetch_sub(1, Ordering::SeqCst);
            return Err(crate::Error::Bus(hgl_ai_bus::BusError::Nats(
                "the hub did not answer".into(),
            )));
        }
        Ok(())
    }
}

struct Rig {
    r: GateRig,
    s: crate::Settings,
    clock: Scripted,
    cancel_fails: AtomicUsize,
}

/// Drive the Ready ledger on the ahead fixture's real Git histories.
pub(super) async fn look_at_ready(fx: &Fixture, bus: &Bus, ready: Option<(u64, &str)>) {
    let clock = Scripted::new();
    if let Some((pr, head)) = ready {
        let mut note = Note::new(
            Seat::new("w1").unwrap(),
            fx.s.controller.clone(),
            Kind::Ready,
            "[codex] Ready",
        );
        note.repo = Some("demo".into());
        note.issue = pr;
        note.head = Some(head.into());
        note.created_at = hgl_ai_proto::utc_stamp(clock.now());
        bus.send(&note).await.unwrap();
    }
    let ports = TestPorts {
        fx,
        s: &fx.s,
        cancel_fails: &AtomicUsize::new(0),
        before: Mutex::new(None),
    };
    at_ready::look(&ports, bus, &fx.s, &fx.s.coord_seat, &clock)
        .await
        .unwrap();
}

impl Rig {
    async fn start() -> Option<Rig> {
        let r = GateRig::start(false).await?;
        parked_builder(&r).await;
        let mut s = settings();
        s.repos = vec!["demo".into(), "other".into()];
        for repo in ["demo", "other"] {
            crate::testutil::on_forgejo(&mut s, repo, r._tmp.path());
        }
        s.gates.entry("demo".into()).or_default().verdicts = vec![r.name.into()];
        Some(Rig {
            r,
            s,
            clock: Scripted::new(),
            cancel_fails: AtomicUsize::new(0),
        })
    }

    /// A separate Forgejo snapshot for each concurrent view of the pull request.
    fn forge(&self, head: &str, main: &str) -> Fixture {
        let fx = Fixture::new(&["demo", "other"]);
        fx.api.set(|r| {
            r.main = main.into();
            r.pull(7, head);
        });
        fx
    }

    fn closed_forge(&self, head: &str) -> Fixture {
        let fx = self.forge(head, &self.r.m1);
        fx.api.set(|r| r.issue(7).closed = true);
        fx
    }

    /// A `ready` note from `w1` to the controller, as the clock stands.
    async fn ready(&self, head: &str, body: &str) {
        self.ready_for(7, head, body).await;
    }

    async fn ready_for(&self, pr: u64, head: &str, body: &str) -> u64 {
        let mut n = Note::new(
            Seat::new("w1").unwrap(),
            Seat::new("controller").unwrap(),
            Kind::Ready,
            body,
        );
        n.repo = Some("demo".into());
        n.issue = pr;
        n.head = Some(head.into());
        n.created_at = hgl_ai_proto::utc_stamp(self.clock.now());
        self.r.b.send(&n).await.unwrap().seq
    }

    async fn look(&self, fx: &Fixture) {
        self.try_look(fx).await.unwrap();
    }

    async fn try_look(&self, fx: &Fixture) -> crate::Result<()> {
        let ports = TestPorts {
            fx,
            s: &self.s,
            cancel_fails: &self.cancel_fails,
            before: Mutex::new(None),
        };
        at_ready::look(&ports, &self.r.b, &self.s, &self.s.coord_seat, &self.clock).await
    }

    /// The build jobs sent to the builder, oldest first, and the run each one has.
    async fn jobs(&self) -> Vec<(BuildJob, Option<hgl_ai_proto::build::Summary>)> {
        let inbox = builder_inbox("parked").unwrap();
        let (notes, _) = self.r.b.read_page(&[inbox], 1, 100).await.unwrap();
        let mut out = Vec::new();
        for item in notes.into_iter().filter(|i| i.note.kind == Kind::Build) {
            let job: BuildJob = serde_json::from_str(&item.note.body).unwrap();
            let run = hgl_ai_build::store::run_get(&self.r.b, &job.id)
                .await
                .unwrap();
            out.push((job, run));
        }
        out
    }

    async fn ledger(&self) -> String {
        self.r
            .b
            .state_get(at_ready::KEY)
            .await
            .unwrap()
            .map(|e| e.value)
            .unwrap_or_default()
    }

    async fn put_ledger(&self, v: serde_json::Value) {
        self.r
            .b
            .state_put(at_ready::KEY, &v.to_string())
            .await
            .unwrap();
    }

    async fn notes_to(&self, seat: &str) -> Vec<Note> {
        self.r
            .b
            .read_page(&[Seat::new(seat).unwrap()], 1, 100)
            .await
            .unwrap()
            .0
            .into_iter()
            .map(|i| i.note)
            .collect()
    }

    /// The landing's view of the gate: it asks as `gh land` does.
    async fn landing(&self, head: &str, main: &str) -> VerdictState {
        let builds = GateBuilds::new(Seat::new("controller").unwrap(), "controller");
        crate::builds::verdict_state(
            Some(&self.r.b),
            Some(&builds),
            "demo",
            7,
            self.r.name,
            head,
            main,
        )
        .await
        .unwrap()
    }
}

fn queued(run: &Option<hgl_ai_proto::build::Summary>) -> bool {
    run.as_ref()
        .is_some_and(|s| s.status == BuildStatus::Queued)
}

#[tokio::test]
async fn ready_queues_the_gate_builds_once_and_a_newer_ready_stops_them() {
    let Some(t) = Rig::start().await else { return };
    let (h1, m1) = (t.r.head.clone(), t.r.m1.clone());
    // Ready at H1: its build is queued with no controller note beyond the Ready itself.
    t.ready(&h1, "[codex] Ready one").await;
    t.look(&t.forge(&h1, &m1)).await;
    let jobs = t.jobs().await;
    assert_eq!(jobs.len(), 1);
    let (job, run) = &jobs[0];
    assert!(job.at_ready && job.head == h1 && job.base.as_deref() == Some(m1.as_str()));
    assert_eq!(job.verdict.as_deref(), Some(t.r.name));
    assert!(queued(run), "{run:?}");
    assert_eq!(t.notes_to("controller").await.len(), 1);
    // Looking again, a Ready sent again, and the same Ready forwarded: one build.
    t.look(&t.forge(&h1, &m1)).await;
    t.ready(&h1, "[codex] Ready again").await;
    t.look(&t.forge(&h1, &m1)).await;
    assert_eq!(t.jobs().await.len(), 1);
    // The pull request moves to H2 and its Ready arrives: H1's queued build is stopped
    // and H2's queued.
    let h2 = commit_on(&t.r.seed, "feature", &m1, "g.txt", "two\n");
    t.ready(&h2, "[codex] Ready two").await;
    t.look(&t.forge(&h2, &m1)).await;
    let jobs = t.jobs().await;
    assert_eq!(jobs.len(), 2);
    assert_eq!(jobs[0].1.as_ref().unwrap().status, BuildStatus::NotRun);
    assert_eq!(
        jobs[0].1.as_ref().unwrap().reason.as_deref(),
        Some(hgl_ai_build::store::CANCELLED)
    );
    assert!(jobs[1].0.head == h2 && jobs[1].0.at_ready && queued(&jobs[1].1));
    // A Ready at H1 now asks for nothing: H1 is not the head (PC-1).
    t.ready(&h1, "[codex] Ready three").await;
    t.look(&t.forge(&h2, &m1)).await;
    assert_eq!(t.jobs().await.len(), 2);
    t.r.stop().await;
}

async fn task_job(t: &Rig, measurement: bool) -> BuildJob {
    use hgl_ai_proto::build::{BUILD_VERSION, new_build_id, reply_seat};
    let seat = Seat::new("w1").unwrap();
    let id = new_build_id();
    BuildJob {
        v: if measurement {
            hgl_ai_proto::build::MEASUREMENT_BUILD_VERSION
        } else {
            BUILD_VERSION
        },
        reply_to: reply_seat(&id).unwrap(),
        id,
        repo: "demo".into(),
        issue: 980,
        head: t.r.head.clone(),
        base: None,
        steps: None,
        recipe_rev: Some(t.r.rev().await),
        requester: seat.to_string(),
        notify: Some(seat.clone()),
        measurement,
        worktree_trigger: None,
        at_ready: false,
        train_base: Vec::new(),
        keep_going: false,
        cold: false,
        worktree: false,
        source: None,
        verdict: None,
        full: false,
    }
}

fn task_forge(head: &str) -> Fixture {
    let fx = Fixture::new(&["demo"]);
    fx.api.set(|r| {
        r.pull(7, head).branch = Some("codex/980-format-patterns".into());
    });
    fx
}

async fn task_round(fx: &Fixture, b: &Bus) {
    let (infos, _, _) = fx.run(crate::coord::round(&fx.gh, &fx.s)).await.unwrap();
    fx.run(crate::coord::superseded::tasks(
        crate::forge::by_repo(&fx.gh, &fx.s, b),
        &fx.s,
        b,
        &infos,
    ))
    .await
    .unwrap();
}

#[tokio::test]
async fn only_the_winning_delivery_on_an_observed_pr_head_authorizes_a_stop() {
    use hgl_ai_build::{request, store};
    let Some(t) = Rig::start().await else { return };
    let b = &t.r.b;
    register_pr_author(b, "demo").await;
    let builder = parked_builder(&t.r).await;
    let author = Seat::new("w1").unwrap();
    let mut unrelated = task_job(&t, false).await;
    unrelated.head.clone_from(&t.r.m1);
    request::send_recorded(b, author.clone(), &builder, &unrelated)
        .await
        .unwrap();
    let foreign = task_job(&t, false).await;
    request::send_recorded(b, Seat::new("w2").unwrap(), &builder, &foreign)
        .await
        .unwrap();
    let measured = task_job(&t, true).await;
    let seq = b
        .send(&request::note(author.clone(), &builder, &measured).unwrap())
        .await
        .unwrap()
        .seq;
    let mut run = request::queued(&measured, &builder);
    run.status = BuildStatus::Running;
    assert!(
        store::run_put_claimed(b, &run, &measured, seq)
            .await
            .unwrap()
    );
    let mut duplicate = measured.clone();
    duplicate.measurement = false;
    duplicate.v = hgl_ai_proto::build::BUILD_VERSION;
    request::send(b, author.clone(), &builder, &duplicate)
        .await
        .unwrap();

    // The first invalid row must not prevent retirement of a later job.
    let mut bad = task_job(&t, false).await;
    bad.id = "20000101-000000-000001".into();
    bad.reply_to = hgl_ai_proto::build::reply_seat(&bad.id).unwrap();
    request::send(b, author.clone(), &builder, &bad)
        .await
        .unwrap();
    b.build_put(&hgl_ai_proto::build::run_key(&bad.id), b"{")
        .await
        .unwrap();
    let good = task_job(&t, false).await;
    request::send_recorded(b, author, &builder, &good)
        .await
        .unwrap();
    task_round(&task_forge(&t.r.head), b).await;
    task_round(&task_forge(MERGE), b).await;
    for job in [&foreign, &unrelated] {
        assert!(queued(&store::run_get(b, &job.id).await.unwrap()));
    }
    assert_eq!(store::run_get(b, &run.id).await.unwrap(), Some(run));
    assert_eq!(
        store::run_get(b, &good.id).await.unwrap().unwrap().status,
        BuildStatus::NotRun
    );
    t.r.stop().await;
}

#[tokio::test]
async fn a_missing_lane_keeps_observed_heads_until_the_runs_settle() {
    use hgl_ai_build::{request, store};
    let Some(t) = Rig::start().await else { return };
    let b = &t.r.b;
    register_pr_author(b, "demo").await;
    let builder = parked_builder(&t.r).await;
    let seat = Seat::new("w1").unwrap();
    let queued = task_job(&t, false).await;
    let pending = task_job(&t, false).await;
    request::send_recorded(b, seat.clone(), &builder, &queued)
        .await
        .unwrap();
    request::send(b, seat, &builder, &pending).await.unwrap();
    task_round(&task_forge(&t.r.head), b).await;
    b.builder_del(&builder.label).await.unwrap();
    let moved = task_forge(MERGE);
    task_round(&moved, b).await;
    b.builder_put(&builder).await.unwrap();
    task_round(&moved, b).await;
    for job in [&queued, &pending] {
        assert_eq!(
            store::run_get(b, &job.id).await.unwrap().unwrap().status,
            BuildStatus::NotRun
        );
    }
    b.builder_del(&builder.label).await.unwrap();
    task_round(&moved, b).await;
    assert_eq!(
        b.state_get(hgl_ai_proto::KEY_COORD_TASK_HEADS)
            .await
            .unwrap()
            .unwrap()
            .value,
        "{}"
    );
    t.r.stop().await;
}

#[tokio::test]
async fn a_reoffer_preserves_the_original_submitter_and_measurement() {
    use crate::power::reoffer;
    use hgl_ai_build::{request, store};
    let Some(t) = Rig::start().await else { return };
    let b = &t.r.b;
    register_pr_author(b, "demo").await;
    let source = parked_builder(&t.r).await;
    let mut peer = source.clone();
    peer.label = "spare".into();
    peer.inbox = builder_inbox(&peer.label).unwrap();
    peer.busy = 0;
    peer.slots = 3;
    b.builder_put(&peer).await.unwrap();
    let fx = task_forge(&t.r.head);
    let mut jobs = Vec::new();
    for (sender, measurement) in [("w1", false), ("w2", false), ("w1", true)] {
        let job = task_job(&t, measurement).await;
        let note = request::note(Seat::new(sender).unwrap(), &source, &job).unwrap();
        b.send_with_id(&note, &format!("auto-build-{}", job.id))
            .await
            .unwrap();
        jobs.push(job);
    }
    let load = request::load(b, source).await.unwrap();
    assert_eq!(load.queued.len(), 3);
    for q in &load.queued {
        assert!(reoffer::commit(b, &load, q, &peer, 0).await.unwrap());
        reoffer::recover(b, &fx.s.coord_seat).await.unwrap();
    }
    let moved = b.builder_deliveries(&peer.inbox).await.unwrap();
    assert_eq!(moved.len(), 3);
    for hgl_ai_bus::BuildDelivery {
        seq, job, sender, ..
    } in moved
    {
        assert_eq!(sender, fx.s.coord_seat);
        assert!(jobs.contains(&job));
        assert!(
            store::run_put_queued(b, &request::queued(&job, &peer), &job, seq)
                .await
                .unwrap()
        );
    }
    task_round(&fx, b).await;
    task_round(&task_forge(MERGE), b).await;
    assert_eq!(
        store::run_get(b, &jobs[0].id)
            .await
            .unwrap()
            .unwrap()
            .status,
        BuildStatus::NotRun
    );
    for protected in &jobs[1..] {
        assert!(queued(&store::run_get(b, &protected.id).await.unwrap()));
    }
    t.r.stop().await;
}

#[tokio::test]
async fn a_pinned_task_can_be_stopped_after_sleep_handoff() {
    use hgl_ai_build::{request, store};
    use hgl_ai_bus::power::ActiveBuild;
    let Some(t) = Rig::start().await else { return };
    let b = &t.r.b;
    register_pr_author(b, "demo").await;
    let source = parked_builder(&t.r).await;
    let mut spare = source.clone();
    spare.label = "spare".into();
    spare.inbox = builder_inbox(&spare.label).unwrap();
    spare.busy = 0;
    b.builder_put(&spare).await.unwrap();
    let job = task_job(&t, false).await;
    let note = request::note(Seat::new("w1").unwrap(), &source, &job).unwrap();
    let seq = b.send(&note).await.unwrap().seq;
    task_round(&task_forge(&job.head), b).await;
    let active = ActiveBuild {
        seq,
        job: job.clone(),
    };
    crate::power::recover_build(b, &t.s, &source, &active)
        .await
        .unwrap();
    let moved = b.builder_deliveries(&spare.inbox).await.unwrap().remove(0);
    let seq = moved.seq;
    assert_eq!(moved.job, job);
    let mut run = request::queued(&job, &spare);
    run.status = BuildStatus::Running;
    assert!(store::run_put_claimed(b, &run, &job, seq).await.unwrap());
    task_round(&task_forge(MERGE), b).await;
    assert!(store::cancelling(
        &store::run_get(b, &job.id).await.unwrap().unwrap()
    ));
    t.r.stop().await;
}

#[tokio::test]
async fn a_run_conflict_requires_fresh_confirmation_even_on_first_claim() {
    use hgl_ai_build::{request, store};
    let Some(t) = Rig::start().await else { return };
    let b = &t.r.b;
    register_pr_author(b, "demo").await;
    let builder = parked_builder(&t.r).await;
    for claimed in [false, true] {
        let job = task_job(&t, false).await;
        let note = request::note(Seat::new("w1").unwrap(), &builder, &job).unwrap();
        let seq = b.send(&note).await.unwrap().seq;
        let mut run = request::queued(&job, &builder);
        run.status = BuildStatus::Running;
        if claimed {
            assert!(store::run_put_claimed(b, &run, &job, seq).await.unwrap());
        }
        task_round(&task_forge(&job.head), b).await;
        let fx = task_forge(MERGE);
        let pause = b.pause_write_fixture(&hgl_ai_proto::build::run_key(&job.id), 0);
        let restore = async {
            pause.wait().await;
            fx.api
                .set(|r| r.pulls.get_mut(&7).unwrap().head.clone_from(&job.head));
            assert!(store::run_put_claimed(b, &run, &job, seq).await.unwrap());
            pause.wait().await;
        };
        tokio::join!(task_round(&fx, b), restore);
        assert_eq!(store::run_get(b, &job.id).await.unwrap(), Some(run));
    }
    t.r.stop().await;
}

#[tokio::test]
async fn rate_limit_during_a_stop_keeps_the_new_heads_seen_in_that_round() {
    use hgl_ai_build::{request, store};
    let Some(t) = Rig::start().await else { return };
    let b = &t.r.b;
    register_pr_author(b, "demo").await;
    let builder = parked_builder(&t.r).await;
    let send = |job: &BuildJob| request::note(Seat::new("w1").unwrap(), &builder, job).unwrap();
    let old = task_job(&t, false).await;
    b.send(&send(&old)).await.unwrap();
    task_round(&task_forge(&old.head), b).await;
    let mut new = task_job(&t, false).await;
    new.head = MERGE.into();
    b.send(&send(&new)).await.unwrap();
    let fx = task_forge(&new.head);
    let (infos, _, _) = fx.run(crate::coord::round(&fx.gh, &fx.s)).await.unwrap();
    let forge = crate::forge::by_repo(&fx.gh, &fx.s, b);
    let result = crate::coord::superseded::tasks(
        move |repo| {
            if repo == "demo" {
                Err(crate::Error::RateLimited("confirming head".into()))
            } else {
                forge(repo)
            }
        },
        &fx.s,
        b,
        &infos,
    )
    .await;
    assert!(matches!(result, Err(crate::Error::RateLimited(_))));
    task_round(&task_forge(&old.head), b).await;
    assert_eq!(
        store::run_get(b, &new.id).await.unwrap().unwrap().status,
        BuildStatus::NotRun
    );
    t.r.stop().await;
}

#[tokio::test]
async fn a_cancel_conflict_rechecks_the_owner_branch_and_delivery_generation() {
    use hgl_ai_build::{request, store};
    use hgl_ai_proto::build::{BuildMove, move_key, run_key};
    let Some(t) = Rig::start().await else { return };
    let b = &t.r.b;
    register_pr_author(b, "demo").await;
    let builder = parked_builder(&t.r).await;
    let job = task_job(&t, false).await;
    let note = request::note(Seat::new("w1").unwrap(), &builder, &job).unwrap();
    let seq = b.send(&note).await.unwrap().seq;
    let mut run = request::queued(&job, &builder);
    run.status = BuildStatus::Running;
    assert!(store::run_put_claimed(b, &run, &job, seq).await.unwrap());
    task_round(&task_forge(&t.r.head), b).await;
    let mut original = b.trees().await.unwrap().remove(0);
    for change in ["branch", "owner", "delivery"] {
        let fx = task_forge(MERGE);
        let pause = b.pause_write_fixture(&run_key(&job.id), 0);
        let change_owner = async {
            pause.wait().await;
            // A progress revision beats the stop, forcing it to retry.
            assert!(store::run_put_claimed(b, &run, &job, seq).await.unwrap());
            if change == "delivery" {
                let handoff = BuildMove {
                    through: seq,
                    job: job.clone(),
                    from: Some("other".into()),
                    to: Some(builder.label.clone()),
                };
                b.state_put(
                    &move_key(&job.id),
                    &serde_json::to_string(&handoff).unwrap(),
                )
                .await
                .unwrap();
            } else {
                let mut changed = original.clone();
                if change == "owner" {
                    changed.seat = Seat::new("w2").unwrap();
                    changed.handoff_seq = Some(1);
                } else {
                    changed.branch = Some("another-branch".into());
                }
                b.tree_put(&changed).await.unwrap();
            }
            pause.wait().await;
        };
        tokio::join!(task_round(&fx, b), change_owner);
        assert_eq!(
            store::run_get(b, &job.id).await.unwrap().as_ref(),
            Some(&run)
        );
        if change == "owner" {
            original.handoff_seq = Some(2);
        }
        b.tree_put(&original).await.unwrap();
    }
    t.r.stop().await;
}

#[tokio::test]
async fn replaced_task_head_stops_only_the_authors_unmarked_jobs_on_its_branch() {
    use hgl_ai_build::{request, store};

    let Some(t) = Rig::start().await else { return };
    let b = &t.r.b;
    register_pr_author(b, "demo").await;
    let builder = parked_builder(&t.r).await;
    let seat = Seat::new("w1").unwrap();
    let mut jobs = Vec::new();
    for measurement in [false, false, true, false] {
        let job = task_job(&t, measurement).await;
        if jobs.len() == 3 {
            request::send(b, seat.clone(), &builder, &job)
                .await
                .unwrap();
        } else {
            request::send_recorded(b, seat.clone(), &builder, &job)
                .await
                .unwrap();
        }
        jobs.push(job);
    }
    let mut run = request::queued(&jobs[0], &builder);
    run.status = BuildStatus::Running;
    let seq = b.builder_deliveries(&builder.inbox).await.unwrap()[0].seq;
    assert!(
        store::run_put_claimed(b, &run, &jobs[0], seq)
            .await
            .unwrap()
    );

    let fx = task_forge(&t.r.head);
    task_round(&fx, b).await;
    fx.api
        .set(|r| r.pulls.get_mut(&7).unwrap().head = MERGE.into());
    let (infos, _, _) = fx.run(crate::coord::round(&fx.gh, &fx.s)).await.unwrap();
    assert_eq!(infos.len(), 1);
    let sweep = || {
        fx.run(crate::coord::superseded::tasks(
            crate::forge::by_repo(&fx.gh, &fx.s, b),
            &fx.s,
            b,
            &infos,
        ))
    };
    // A head restored after the round invalidates the cancellation.
    fx.api
        .set(|r| r.pulls.get_mut(&7).unwrap().head.clone_from(&t.r.head));
    sweep().await.unwrap();
    assert_eq!(store::run_get(b, &run.id).await.unwrap(), Some(run));
    fx.api
        .set(|r| r.pulls.get_mut(&7).unwrap().head = MERGE.into());
    sweep().await.unwrap();
    let jobs = t.jobs().await;
    assert!(store::cancelling(jobs[0].1.as_ref().unwrap()));
    assert_eq!(jobs[1].1.as_ref().unwrap().status, BuildStatus::NotRun);
    assert!(queued(&jobs[2].1));
    assert_eq!(jobs[3].1.as_ref().unwrap().status, BuildStatus::NotRun);
    t.r.stop().await;
}

#[tokio::test]
async fn two_coordinators_and_a_restart_ask_once() {
    let Some(t) = Rig::start().await else { return };
    let (h1, m1) = (t.r.head.clone(), t.r.m1.clone());
    t.ready(&h1, "[codex] Ready").await;
    let fx = t.forge(&h1, &m1);
    // Two looks at once: the lease and the claim leave one build.
    let ports = TestPorts {
        fx: &fx,
        s: &t.s,
        cancel_fails: &t.cancel_fails,
        before: Mutex::new(None),
    };
    let (a, b) = tokio::join!(
        at_ready::look(&ports, &t.r.b, &t.s, &t.s.coord_seat, &t.clock),
        at_ready::look(&ports, &t.r.b, &t.s, &t.s.coord_seat, &t.clock)
    );
    a.unwrap();
    b.unwrap();
    assert_eq!(t.jobs().await.len(), 1);
    // A restart after the claim and before the ask: the record says claimed, not asked.
    // The ask is made again and attaches to the dispatch intent the first one made.
    let (ledger, revision) = (
        t.r.b.state_get(at_ready::KEY).await.unwrap().unwrap().value,
        t.r.b
            .state_get(at_ready::KEY)
            .await
            .unwrap()
            .unwrap()
            .revision,
    );
    let mut json: serde_json::Value = serde_json::from_str(&ledger).unwrap();
    json["cursor"] = 1.into();
    json["prs"]["demo#7"]["asked"] = false.into();
    t.r.b
        .state_replace(at_ready::KEY, &json.to_string(), revision)
        .await
        .unwrap();
    // Within the minute its coordinator may still be in the ask: nothing is asked again.
    t.look(&fx).await;
    assert!(!t.ledger().await.contains("\"asked\":true"));
    t.clock.advance(TimeDelta::seconds(61));
    t.look(&fx).await;
    assert_eq!(t.jobs().await.len(), 1);
    assert!(t.ledger().await.contains("\"asked\":true"));
    t.r.stop().await;
}

#[tokio::test]
async fn repeated_resume_failures_leave_other_claims_cancellations_and_verdicts_live() {
    use crate::forge::http::{Method, Reply};

    let Some(t) = Rig::start().await else { return };
    let fx = t.forge(&t.r.head, &t.r.m1);
    let h8 = commit_on(&t.r.seed, "eight", &t.r.m1, "eight", "8");
    let h9 = commit_on(&t.r.seed, "nine", &t.r.m1, "nine", "9");
    t.ready(&t.r.head, "[codex] Ready").await;
    for (pr, head) in [(8, &h8), (9, &h9)] {
        fx.api.set(|r| {
            r.pull(pr, head);
        });
        t.ready_for(pr, head, "[codex] Ready").await;
        // The initial lookup succeeds. The gate fails after claiming.
        fx.api.on(
            Method::Get,
            &format!("pulls/{pr}"),
            2,
            forgejo_bad_gateway(),
        );
    }
    t.look(&fx).await;
    assert_eq!(t.jobs().await.len(), 1);
    fx.api
        .set(|r| r.pulls.get_mut(&7).unwrap().head = MERGE.into());
    fx.api.on(
        Method::Get,
        "pulls/8",
        3,
        Hook::Fail(Reply::new(429, "slow down")),
    );
    t.clock.advance(TimeDelta::seconds(61));
    assert!(matches!(t.try_look(&fx).await, Err(Error::RateLimited(_))));
    let jobs = t.jobs().await;
    assert_eq!(jobs.len(), 1);
    assert!(queued(&jobs[0].1));

    // PR 8 keeps failing its head read. PR 9 retries and PR 7 retires.
    for read in [4, 5] {
        fx.api
            .on(Method::Get, "pulls/8", read, forgejo_bad_gateway());
    }
    t.look(&fx).await;
    let jobs = t.jobs().await;
    assert_eq!(jobs.len(), 2);
    assert_eq!(jobs[0].1.as_ref().unwrap().status, BuildStatus::NotRun);
    assert_eq!(jobs[1].0.issue, 9);
    let rev = t.r.rev().await;
    let key = hgl_ai_proto::build::verdict_key("demo", 9, t.r.name, &h9, &t.r.m1, rev);
    let value = format!("{h9} {} pass {} parked r{rev}", t.r.m1, jobs[1].0.id);
    t.r.b.state_put(&key, &value).await.unwrap();
    t.clock.advance(TimeDelta::seconds(61));
    t.look(&fx).await;
    let ledger: serde_json::Value = serde_json::from_str(&t.ledger().await).unwrap();
    assert_eq!(ledger["prs"]["demo#8"]["asked"], false);
    assert!(ledger["prs"].get("demo#9").is_none(), "{ledger}");
    t.look(&fx).await;
    assert_eq!(t.jobs().await.len(), 3);
    assert_eq!(t.jobs().await[2].0.issue, 8);
    t.r.stop().await;
}

#[tokio::test]
async fn a_bad_deferred_order_leaves_other_repositories_and_sweeps_live() {
    let Some(mut t) = Rig::start().await else {
        return;
    };
    let fx = t.forge(&t.r.head, &t.r.m1);
    t.ready(&t.r.head, "[codex] Ready").await;
    t.look(&fx).await;
    let next = commit_on(&t.r.seed, "eight", &t.r.m1, "eight", "8");
    fx.api.set(|r| {
        r.pulls.get_mut(&7).unwrap().head = MERGE.into();
        r.pull(8, &next);
    });
    t.s.repos.push("alpha".into());
    let gate = t.s.gates.entry("alpha".into()).or_default();
    gate.train = true;
    gate.ahead = true;
    gate.verdicts = vec![t.r.name.into()];
    let at = hgl_ai_proto::utc_stamp(t.clock.now());
    let mut ledger: serde_json::Value = serde_json::from_str(&t.ledger().await).unwrap();
    ledger["prs"]["alpha#7"] = serde_json::json!({
        "head": t.r.head, "main":t.r.m1, "author":"w1", "at":at
    });
    ledger["prs"]["demo#8"] = serde_json::json!({
        "head":next, "main":t.r.m1, "author":"w1", "at":at
    });
    t.put_ledger(ledger).await;
    t.r.b.state_put("train.order.alpha", "8 8").await.unwrap();
    t.look(&fx).await;
    let jobs = t.jobs().await;
    assert_eq!(jobs.len(), 2);
    assert_eq!(jobs[0].1.as_ref().unwrap().status, BuildStatus::NotRun);
    assert_eq!(jobs[1].0.issue, 8);
    let rev = t.r.rev().await;
    let key = hgl_ai_proto::build::verdict_key("demo", 8, t.r.name, &next, &t.r.m1, rev);
    let value = format!("{next} {} pass {} parked r{rev}", t.r.m1, jobs[1].0.id);
    t.r.b.state_put(&key, &value).await.unwrap();
    t.look(&fx).await;
    let ledger: serde_json::Value = serde_json::from_str(&t.ledger().await).unwrap();
    assert_eq!(ledger["prs"]["alpha#7"]["asked"], false);
    assert!(ledger["prs"].get("demo#8").is_none(), "{ledger}");
    t.r.stop().await;
}

#[tokio::test]
async fn repairing_the_order_immediately_releases_an_open_ready() {
    let Some(mut t) = Rig::start().await else {
        return;
    };
    let gate = t.s.gates.get_mut("demo").unwrap();
    gate.train = true;
    gate.ahead = true;
    let fx = t.forge(&t.r.head, &t.r.m1);
    let bus = &t.r.b;
    bus.state_put("train.order.demo", "7 7").await.unwrap();
    t.ready(&t.r.head, "[codex] Ready").await;
    t.look(&fx).await;
    assert!(t.jobs().await.is_empty());
    let ledger: serde_json::Value = serde_json::from_str(&t.ledger().await).unwrap();
    assert_eq!(ledger["prs"]["demo#7"]["asked"], false);
    assert_eq!(ledger["prs"]["demo#7"]["main"], t.r.m1);
    // A readable order naming #7 makes it the coordinator's (hgl-ai#2617).
    bus.state_put("train.order.demo", "7").await.unwrap();
    t.look(&fx).await;
    assert!(t.jobs().await.is_empty());
    // One without it releases the Ready at once.
    bus.state_put("train.order.demo", "8").await.unwrap();
    t.look(&fx).await;
    assert_eq!(t.jobs().await.len(), 1);
    t.look(&fx).await;
    assert_eq!(t.jobs().await.len(), 1);
    t.r.stop().await;
}

#[tokio::test]
async fn a_released_closed_claim_retires_only_at_the_observed_revision() {
    use crate::forge::http::Method;
    let Some(t) = Rig::start().await else { return };
    let fx = t.closed_forge(&t.r.head);
    let claim = serde_json::json!({"prs":{"demo#7":{
        "head":t.r.head, "author":"w1", "main":t.r.m1,
        "at":hgl_ai_proto::utc_stamp(t.clock.now())
    }}});
    t.put_ledger(claim.clone()).await;
    let (arrived, held) = tokio::sync::oneshot::channel();
    let (resume, wait) = tokio::sync::oneshot::channel();
    fx.api
        .on(Method::Get, "pulls/7", 1, Hook::Hold(arrived, wait));
    let mut look = Box::pin(t.look(&fx));
    tokio::select! {
        _ = &mut look => panic!("missed closure read"),
        result = held => result.unwrap(),
    }
    // A new claim can have the very same head and second-resolution stamp.
    t.put_ledger(claim).await;
    let replacement = t.r.b.state_get(at_ready::KEY).await.unwrap().unwrap();
    resume.send(()).unwrap();
    look.await;
    let current = t.r.b.state_get(at_ready::KEY).await.unwrap().unwrap();
    assert_eq!(current.revision, replacement.revision);
    t.look(&fx).await;
    t.look(&fx).await;
    assert_eq!(pulls_read(&fx), 2);
    assert!(!t.ledger().await.contains("demo#7"));
    assert!(t.jobs().await.is_empty());
    t.r.stop().await;
}

/// The loser of a claim moves the cursor past the Ready and the winner stops after the
/// claim: the claim is asked once, by a later look, not by the Ready.
#[tokio::test]
async fn a_claim_left_unasked_is_asked_once_whatever_the_cursor_says() {
    let Some(t) = Rig::start().await else { return };
    let (h1, m1) = (t.r.head.clone(), t.r.m1.clone());
    let fx = t.forge(&h1, &m1);
    let at = hgl_ai_proto::utc_stamp(t.clock.now());
    t.put_ledger(serde_json::json!({
        "cursor": 1_000_000,
        "prs": {"demo#7": {"head": h1, "author": "w1", "at": at}},
    }))
    .await;
    t.look(&fx).await;
    assert!(t.jobs().await.is_empty(), "inside the minute");
    t.clock.advance(TimeDelta::seconds(61));
    t.look(&fx).await;
    t.look(&fx).await;
    assert_eq!(t.jobs().await.len(), 1);
    assert!(t.ledger().await.contains("\"asked\":true"));
    // A claim at a head the pull request has left is not asked at all.
    let h2 = commit_on(&t.r.seed, "feature", &m1, "g.txt", "two\n");
    let moved = t.forge(&h2, &m1);
    t.put_ledger(serde_json::json!({
        "cursor": 1_000_000,
        "prs": {"demo#7": {"head": h1, "author": "w1", "at": hgl_ai_proto::utc_stamp(t.clock.now())}},
    }))
    .await;
    t.clock.advance(TimeDelta::seconds(61));
    t.look(&moved).await;
    assert_eq!(t.jobs().await.len(), 1);
    t.r.stop().await;
}

/// The build was sent and the process stopped before it recorded the build: a newer Ready
/// still stops it, because the build is found by its dispatch intent.
#[tokio::test]
async fn a_build_sent_before_a_restart_is_still_stopped_by_a_newer_ready() {
    let Some(t) = Rig::start().await else { return };
    let (h1, m1) = (t.r.head.clone(), t.r.m1.clone());
    let fx = t.forge(&h1, &m1);
    let ports = TestPorts {
        fx: &fx,
        s: &t.s,
        cancel_fails: &t.cancel_fails,
        before: Mutex::new(None),
    };
    let builds = GateBuilds::at_ready(t.s.coord_seat.clone(), "lost");
    ports.gate(&t.r.b, &builds, "demo", 7, &h1).await.unwrap();
    drop(builds);
    t.put_ledger(serde_json::json!({
        "cursor": 1,
        "prs": {"demo#7": {"head": h1, "author": "w1", "at": hgl_ai_proto::utc_stamp(t.clock.now())}},
    }))
    .await;
    let h2 = commit_on(&t.r.seed, "feature", &m1, "g.txt", "two\n");
    t.ready(&h2, "[codex] Ready two").await;
    t.look(&t.forge(&h2, &m1)).await;
    let jobs = t.jobs().await;
    assert_eq!(jobs.len(), 2);
    assert_eq!(jobs[0].1.as_ref().unwrap().status, BuildStatus::NotRun);
    assert!(jobs[1].0.head == h2 && queued(&jobs[1].1));
    t.r.stop().await;
}

#[tokio::test]
async fn a_failed_cancellation_is_retried_and_a_started_build_is_signalled() {
    let Some(t) = Rig::start().await else { return };
    let (h1, m1) = (t.r.head.clone(), t.r.m1.clone());
    t.ready(&h1, "[codex] Ready").await;
    t.look(&t.forge(&h1, &m1)).await;
    let h2 = commit_on(&t.r.seed, "feature", &m1, "g.txt", "two\n");
    // The look cancels once; the hub does not answer.
    t.cancel_fails.store(1, Ordering::SeqCst);
    t.ready(&h2, "[codex] Ready two").await;
    t.look(&t.forge(&h2, &m1)).await;
    let jobs = t.jobs().await;
    assert_eq!(jobs.len(), 2);
    assert!(queued(&jobs[0].1), "the obsolete build is still queued");
    t.look(&t.forge(&h2, &m1)).await;
    let jobs = t.jobs().await;
    assert_eq!(jobs[0].1.as_ref().unwrap().status, BuildStatus::NotRun);
    assert!(queued(&jobs[1].1));
    // A third head, whose predecessor a builder has started: signal its owner.
    let h3 = commit_on(&t.r.seed, "feature", &m1, "g.txt", "three\n");
    let mut run = jobs[1].1.clone().unwrap();
    run.status = BuildStatus::Running;
    // An old owner does not advertise running stops. The coordinator
    // leaves the run untouched until an upgraded owner claims it.
    hgl_ai_build::store::run_put(&t.r.b, &run).await.unwrap();
    t.ready(&h3, "[codex] Ready three").await;
    t.look(&t.forge(&h3, &m1)).await;
    assert_eq!(t.jobs().await[1].1.as_ref(), Some(&run));
    assert!(
        hgl_ai_build::store::run_put_claimed(&t.r.b, &run, &jobs[1].0, 1)
            .await
            .unwrap()
    );
    t.look(&t.forge(&h3, &m1)).await;
    let jobs = t.jobs().await;
    assert_eq!(jobs.len(), 3);
    assert_eq!(
        hgl_ai_build::store::stop_reason(jobs[1].1.as_ref().unwrap()),
        Some(format!("superseded by a Ready at {}", &h3[..12]).as_str())
    );
    assert!(queued(&jobs[2].1));
    t.r.stop().await;
}

#[tokio::test]
async fn a_landing_goes_ahead_of_a_build_asked_at_ready_and_never_loses_one_it_asked() {
    let Some(t) = Rig::start().await else { return };
    let (h1, m1) = (t.r.head.clone(), t.r.m1.clone());
    t.ready(&h1, "[codex] Ready").await;
    let fx = t.forge(&h1, &m1);
    t.look(&fx).await;
    let at_ready_id = t.jobs().await[0].0.id.clone();
    // The landing asks for the pair still queued at Ready: that build is taken over, so
    // the landing's is a job a builder starts before every one asked at Ready.
    match t.landing(&h1, &m1).await {
        VerdictState::Building(why) => assert!(why.contains("; asked "), "{why}"),
        other => panic!("{other:?}"),
    }
    let jobs = t.jobs().await;
    assert_eq!(jobs.len(), 2);
    assert_eq!(jobs[0].0.id, at_ready_id);
    assert_eq!(jobs[0].1.as_ref().unwrap().status, BuildStatus::NotRun);
    assert!(!jobs[1].0.at_ready && queued(&jobs[1].1));
    // A newer Ready stops builds it asked and none the landing asked.
    let h2 = commit_on(&t.r.seed, "feature", &m1, "g.txt", "two\n");
    t.ready(&h2, "[codex] Ready two").await;
    t.look(&t.forge(&h2, &m1)).await;
    let jobs = t.jobs().await;
    assert_eq!(jobs.len(), 3);
    assert!(queued(&jobs[1].1), "the landing's build stays queued");
    assert!(jobs[2].0.at_ready && queued(&jobs[2].1));
    // A later look must leave a running landing alone too.
    let mut landing = jobs[1].1.clone().unwrap();
    landing.status = BuildStatus::Running;
    hgl_ai_build::store::run_put(&t.r.b, &landing)
        .await
        .unwrap();
    t.look(&t.forge(&h2, &m1)).await;
    assert_eq!(t.jobs().await[1].1.as_ref(), Some(&landing));
    // A build that has started is waited for, not asked again.
    let mut run = jobs[2].1.clone().unwrap();
    run.status = BuildStatus::Running;
    hgl_ai_build::store::run_put(&t.r.b, &run).await.unwrap();
    match t.landing(&h2, &m1).await {
        VerdictState::Building(why) => assert!(why.contains(&jobs[2].0.id), "{why}"),
        other => panic!("{other:?}"),
    }
    assert_eq!(t.jobs().await.len(), 3);
    // The builder passes it: the landing reads that verdict, and a `main` that has moved is
    // another key, asked again.
    let rev = t.r.rev().await;
    let key = hgl_ai_proto::build::verdict_key("demo", 7, t.r.name, &h2, &m1, rev);
    let value = format!("{h2} {m1} pass {} parked r{rev}", jobs[2].0.id);
    t.r.b.state_put(&key, &value).await.unwrap();
    assert_eq!(t.landing(&h2, &m1).await, VerdictState::Pass(value));
    let m2 = "2".repeat(40);
    match t.landing(&h2, &m2).await {
        VerdictState::Building(why) => assert!(why.starts_with("asked "), "{why}"),
        other => panic!("{other:?}"),
    }
    assert_eq!(t.jobs().await.len(), 4);
    t.r.stop().await;
}

#[tokio::test]
async fn a_failed_build_goes_to_the_author_once_whatever_the_review_says() {
    let Some(t) = Rig::start().await else { return };
    let (h1, m1) = (t.r.head.clone(), t.r.m1.clone());
    t.ready(&h1, "[codex] Ready").await;
    let fx = t.forge(&h1, &m1);
    t.look(&fx).await;
    t.look(&fx).await;
    assert!(t.notes_to("w1").await.is_empty(), "nothing has failed yet");
    // The builder's summary and verdict: the step `check` failed.
    let jobs = t.jobs().await;
    let id = &jobs[0].0.id;
    let mut run = jobs[0].1.clone().unwrap();
    run.status = BuildStatus::Fail;
    let mut step = run.steps.first().cloned().unwrap_or_else(|| {
        serde_json::from_value(serde_json::json!({"name":"check","status":"fail"})).unwrap()
    });
    step.name = "check".into();
    step.status = StepStatus::Fail;
    run.steps = vec![step];
    hgl_ai_build::store::run_put(&t.r.b, &run).await.unwrap();
    let rev = t.r.rev().await;
    let key = hgl_ai_proto::build::verdict_key("demo", 7, t.r.name, &h1, &m1, rev);
    let value = format!("{h1} {m1} fail {id} parked r{rev} step check failed");
    t.r.b.state_put(&key, &value).await.unwrap();
    let mut loser = OnPull::new(TestPorts {
        fx: &fx,
        s: &t.s,
        before: Mutex::new(None),
        cancel_fails: &t.cancel_fails,
    });
    loser.deferred.push("demo".into());
    at_ready::look(&loser, &t.r.b, &t.s, &t.s.coord_seat, &t.clock)
        .await
        .unwrap();
    assert!(t.notes_to("w1").await.is_empty());
    assert!(t.ledger().await.contains("demo#7"));
    t.look(&fx).await;
    t.look(&fx).await;
    let told = t.notes_to("w1").await;
    assert_eq!(told.len(), 1, "{told:?}");
    assert_eq!(told[0].sender.as_str(), t.s.coord_seat.as_str());
    assert!(told[0].body.contains("Gate build failed") && told[0].body.contains("check"));
    assert_eq!(told[0].head.as_deref(), Some(h1.as_str()));
    // The pull request's record is closed once every verdict is settled.
    let kept = t.r.b.state_get(at_ready::KEY).await.unwrap().unwrap().value;
    assert!(!kept.contains("demo#7"), "{kept}");
    t.r.stop().await;
}

#[tokio::test]
async fn a_repository_may_turn_it_off_and_an_old_ready_is_left_alone() {
    let Some(mut t) = Rig::start().await else {
        return;
    };
    let (h1, m1) = (t.r.head.clone(), t.r.m1.clone());
    let fx = t.forge(&h1, &m1);
    // Off for the repository: no build.
    t.s.gates.get_mut("demo").unwrap().at_ready = false;
    t.ready(&h1, "[codex] Ready").await;
    t.look(&fx).await;
    assert!(t.jobs().await.is_empty());
    // On again after the window: that Ready is older than it, and is the controller's to
    // start by hand.
    t.s.gates.get_mut("demo").unwrap().at_ready = true;
    t.clock.advance(TimeDelta::hours(7));
    t.look(&fx).await;
    assert!(t.jobs().await.is_empty());
    // One at the head and in the window is asked; its record goes after the window of
    // scripted time, build or not.
    t.ready(&h1, "[codex] Ready now").await;
    t.look(&fx).await;
    assert_eq!(t.jobs().await.len(), 1);
    assert!(
        t.r.b
            .state_get(at_ready::KEY)
            .await
            .unwrap()
            .unwrap()
            .value
            .contains("demo#7")
    );
    t.clock.advance(TimeDelta::hours(49));
    t.look(&fx).await;
    let kept = t.r.b.state_get(at_ready::KEY).await.unwrap().unwrap().value;
    assert!(!kept.contains("demo#7"), "{kept}");
    t.r.stop().await;
}

/// Two repositories with a pull request of the same number at the same head: a newer Ready
/// in one cancels only its own build.
#[tokio::test]
async fn an_obsolete_cancel_never_reaches_another_repositorys_build_at_the_same_number_and_head() {
    let Some(t) = Rig::start().await else { return };
    let (h1, m1) = (t.r.head.clone(), t.r.m1.clone());
    t.ready(&h1, "[codex] Ready").await;
    t.look(&t.forge(&h1, &m1)).await;
    // The other repository's build: the same intent and job, its own repository and id.
    let (mut job, run) = t.jobs().await.remove(0);
    let key = t.r.b.state_keys("gate.build.").await.unwrap().remove(0);
    let mut intent: serde_json::Value =
        serde_json::from_str(&t.r.b.state_get(&key).await.unwrap().unwrap().value).unwrap();
    assert_eq!(intent["repo"], "demo");
    job.repo = "other".into();
    job.id = hgl_ai_proto::build::new_build_id();
    intent["repo"] = "other".into();
    intent["asked"]["id"] = job.id.clone().into();
    t.r.b
        .state_put("gate.build.other", &intent.to_string())
        .await
        .unwrap();
    let mut other = run.unwrap();
    other.id = job.id.clone();
    other.repo = "other".into();
    hgl_ai_build::store::run_put(&t.r.b, &other).await.unwrap();
    let h2 = commit_on(&t.r.seed, "feature", &m1, "g.txt", "two\n");
    t.ready(&h2, "[codex] Ready two").await;
    // The other repository's pull request is read as its own: still open at that head.
    let forge = t.forge(&h2, &m1);
    let other = forge.s.full("other");
    forge.api.repo(&other).pull(7, &h1);
    t.look(&forge).await;
    assert!(
        forge
            .api
            .calls()
            .iter()
            .any(|c| c.path == format!("repos/{other}/pulls/7"))
    );
    let jobs = t.jobs().await;
    assert_eq!(jobs[0].1.as_ref().unwrap().status, BuildStatus::NotRun);
    let theirs = hgl_ai_build::store::run_get(&t.r.b, &job.id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(theirs.status, BuildStatus::Queued, "{theirs:?}");
    t.r.stop().await;
}

/// The gate as a process that sends its build and then fails to return: the hub or the
/// process went away after the send.
/// Its pull requests are read from the forge as it stood (`.0`) until the gate has run, and
/// as it stands later (`.1`) after.
struct ErrAfterSend<'a>(TestPorts<'a>, &'a Fixture, std::sync::atomic::AtomicBool);

impl Ports for ErrAfterSend<'_> {
    async fn pull(&self, repo: &str, pr: u64) -> crate::Result<Pull> {
        if !self.2.load(Ordering::SeqCst) {
            return self.0.pull(repo, pr).await;
        }
        read_pull(self.1, repo, pr).await
    }

    async fn gate(
        &self,
        bus: &Bus,
        builds: &GateBuilds,
        repo: &str,
        pr: u64,
        head: &str,
    ) -> crate::Result<(String, Vec<(String, VerdictState)>)> {
        self.0.gate(bus, builds, repo, pr, head).await?;
        self.2.store(true, Ordering::SeqCst);
        Err(crate::Error::Invalid("the hub went away".into()))
    }

    async fn before_cancel(&self) -> crate::Result<()> {
        self.0.before_cancel().await
    }
}

/// hgl-ai#1809, review 8708: the older ask sends its build after the newer Ready's claim,
/// long after any stop would have gone, and its process ends before it writes anything
/// more. A look by another coordinator cancels that build and leaves the newer head's.
#[tokio::test]
async fn an_older_ask_that_sends_and_stops_is_cancelled_by_another_coordinators_look() {
    let Some(t) = Rig::start().await else { return };
    let (h1, m1) = (t.r.head.clone(), t.r.m1.clone());
    let h2 = commit_on(&t.r.seed, "feature", &m1, "g.txt", "two\n");
    let at = hgl_ai_proto::utc_stamp(t.clock.now());
    t.put_ledger(serde_json::json!({
        "cursor": 1,
        "prs": {"demo#7": {"head": h1, "author": "w1", "at": at}},
    }))
    .await;
    // The newer Ready claims and asks while the older ask is in the gate.
    t.ready(&h2, "[codex] Ready two").await;
    t.look(&t.forge(&h2, &m1)).await;
    assert_eq!(t.jobs().await.len(), 1, "only the newer head's build");
    t.clock.advance(TimeDelta::minutes(30));
    // The older ask comes out of the gate and sends; its process ends with nothing written.
    let late = t.forge(&h1, &m1);
    let ports = TestPorts {
        fx: &late,
        s: &t.s,
        cancel_fails: &t.cancel_fails,
        before: Mutex::new(None),
    };
    let builds = GateBuilds::at_ready(t.s.coord_seat.clone(), "late");
    ports.gate(&t.r.b, &builds, "demo", 7, &h1).await.unwrap();
    let jobs = t.jobs().await;
    assert_eq!(jobs.len(), 2);
    assert!(jobs.iter().all(|(_, run)| queued(run)));
    // Another coordinator's look.
    let fx = t.forge(&h2, &m1);
    t.look(&fx).await;
    let jobs = t.jobs().await;
    let by_head = |h: &str| jobs.iter().find(|(j, _)| j.head == h).unwrap();
    assert_eq!(by_head(&h1).1.as_ref().unwrap().status, BuildStatus::NotRun);
    assert!(
        queued(&by_head(&h2).1),
        "the newer head's build stays queued"
    );
    t.r.stop().await;
}

/// The same when the gate returns an error after the send; a cancellation the hub does not
/// answer is left for the next look.
#[tokio::test]
async fn an_older_ask_whose_gate_fails_after_the_send_is_cancelled_by_a_look() {
    let Some(t) = Rig::start().await else { return };
    let (h1, m1) = (t.r.head.clone(), t.r.m1.clone());
    let h2 = commit_on(&t.r.seed, "feature", &m1, "g.txt", "two\n");
    t.put_ledger(serde_json::json!({
        "cursor": 1,
        "prs": {"demo#7": {"head": h1, "author": "w1", "at": hgl_ai_proto::utc_stamp(t.clock.now())}},
    }))
    .await;
    t.clock.advance(TimeDelta::seconds(61));
    let (old, new) = (t.forge(&h1, &m1), t.forge(&h2, &m1));
    let newer = TestPorts {
        fx: &new,
        s: &t.s,
        cancel_fails: &t.cancel_fails,
        before: Mutex::new(None),
    };
    let older = ErrAfterSend(
        TestPorts {
            fx: &old,
            s: &t.s,
            cancel_fails: &t.cancel_fails,
            before: Mutex::new(None),
        },
        &new,
        std::sync::atomic::AtomicBool::new(false),
    );
    let (t_ref, newer_ref) = (&t, &newer);
    let h2_ready = h2.clone();
    *older.0.before.lock().unwrap() = Some(Box::new(move || {
        Box::pin(async move {
            // While the older ask waits in the gate, the newer Ready claims and asks.
            t_ref.ready(&h2_ready, "[codex] Ready two").await;
            at_ready::look(
                newer_ref,
                &t_ref.r.b,
                &t_ref.s,
                &t_ref.s.coord_seat,
                &t_ref.clock,
            )
            .await
            .unwrap();
            t_ref.clock.advance(TimeDelta::minutes(30));
        })
    }));
    // The older process's own look sees the pull request at H2, and its cancellation of
    // the build it sent fails: the hub does not answer.
    t.cancel_fails.store(1, Ordering::SeqCst);
    at_ready::look(&older, &t.r.b, &t.s, &t.s.coord_seat, &t.clock)
        .await
        .unwrap();
    let jobs = t.jobs().await;
    assert_eq!(jobs.len(), 2, "{jobs:?}");
    let by_head = |h: &str| jobs.iter().find(|(j, _)| j.head == h).unwrap();
    assert!(queued(&by_head(&h1).1), "left for the next look");
    assert!(queued(&by_head(&h2).1));
    t.look(&t.forge(&h2, &m1)).await;
    let jobs = t.jobs().await;
    let by_head = |h: &str| jobs.iter().find(|(j, _)| j.head == h).unwrap();
    assert_eq!(by_head(&h1).1.as_ref().unwrap().status, BuildStatus::NotRun);
    assert!(queued(&by_head(&h2).1));
    drop(older);
    drop(newer);
    t.r.stop().await;
}

/// The forge as a test scripts it, with something done in the middle of a look: the rest of
/// the world during its forge read, after it has read a build's dispatch, and just before it
/// cancels.
struct OnPull<'a> {
    deferred: Vec<String>,
    inner: TestPorts<'a>,
    during: Mutex<Option<Before<'a>>>,
    after_read: Mutex<Option<Before<'a>>>,
    on_cancel: Mutex<Option<Before<'a>>>,
}

impl<'a> OnPull<'a> {
    fn new(inner: TestPorts<'a>) -> Self {
        OnPull {
            deferred: Vec::new(),
            inner,
            during: Mutex::new(None),
            after_read: Mutex::new(None),
            on_cancel: Mutex::new(None),
        }
    }
}

impl Ports for OnPull<'_> {
    async fn ahead(&self, _bus: &Bus, _sender: &Seat) -> Vec<String> {
        self.deferred.clone()
    }

    async fn pull(&self, repo: &str, pr: u64) -> crate::Result<Pull> {
        let during = self.during.lock().unwrap().take();
        if let Some(during) = during {
            during().await;
        }
        self.inner.pull(repo, pr).await
    }

    async fn gate(
        &self,
        bus: &Bus,
        builds: &GateBuilds,
        repo: &str,
        pr: u64,
        head: &str,
    ) -> crate::Result<(String, Vec<(String, VerdictState)>)> {
        self.inner.gate(bus, builds, repo, pr, head).await
    }

    async fn after_read(&self, _id: &str) {
        let hook = self.after_read.lock().unwrap().take();
        if let Some(hook) = hook {
            hook().await;
        }
    }

    async fn before_cancel(&self) -> crate::Result<()> {
        let hook = self.on_cancel.lock().unwrap().take();
        if let Some(hook) = hook {
            hook().await;
        }
        self.inner.before_cancel().await
    }
}

fn pulls_read(fx: &Fixture) -> usize {
    fx.api
        .calls()
        .iter()
        .filter(|c| c.path.ends_with("/pulls/7"))
        .count()
}

/// What a look reads, and what it leaves: a pull request that is open at an older head
/// keeps that head's build, a closed one loses it, one forge read per pull request with a
/// queued at-Ready build, none without one.
#[tokio::test]
async fn a_look_reads_the_forge_once_for_a_queued_build_and_leaves_an_open_head() {
    let Some(t) = Rig::start().await else { return };
    let (h1, m1) = (t.r.head.clone(), t.r.m1.clone());
    t.ready(&h1, "[codex] Ready").await;
    t.look(&t.forge(&h1, &m1)).await;
    let quiet = t.forge(&h1, &m1);
    t.look(&quiet).await;
    assert_eq!(pulls_read(&quiet), 1, "one read for the queued build");
    assert!(queued(&t.jobs().await[0].1));
    // The claim names a head the pull request does not have; the pull request is at H1
    // again: H1's build is kept.
    let h2 = "2".repeat(40);
    t.put_ledger(serde_json::json!({
        "cursor": 1_000_000,
        "prs": {"demo#7": {"head": h2, "author": "w1", "at": hgl_ai_proto::utc_stamp(t.clock.now()), "asked": true}},
    }))
    .await;
    let back = t.forge(&h1, &m1);
    t.look(&back).await;
    assert_eq!(pulls_read(&back), 1);
    assert!(queued(&t.jobs().await[0].1));
    // Nothing queued is left: no read.
    let closed = t.closed_forge(&h1);
    t.look(&closed).await;
    assert_eq!(pulls_read(&closed), 2, "confirm after fencing the dispatch");
    assert_eq!(
        t.jobs().await[0].1.as_ref().unwrap().status,
        BuildStatus::NotRun
    );
    let after = t.forge(&h1, &m1);
    t.look(&after).await;
    assert_eq!(pulls_read(&after), 0);
    t.r.stop().await;
}

/// The pull request moves to another head, or closes, with no newer Ready: the claim still
/// names the head, and the queued build is cancelled all the same.
#[tokio::test]
async fn a_head_move_or_a_closure_cancels_the_build_its_claim_still_names() {
    let Some(t) = Rig::start().await else { return };
    let (h1, m1) = (t.r.head.clone(), t.r.m1.clone());
    t.ready(&h1, "[codex] Ready").await;
    t.look(&t.forge(&h1, &m1)).await;
    assert!(queued(&t.jobs().await[0].1));
    assert!(t.ledger().await.contains(&h1));
    // The head moves to H2: no Ready, the claim stays at H1.
    let h2 = commit_on(&t.r.seed, "feature", &m1, "g.txt", "two\n");
    t.look(&t.forge(&h2, &m1)).await;
    assert_eq!(
        t.jobs().await[0].1.as_ref().unwrap().status,
        BuildStatus::NotRun
    );
    assert!(
        t.ledger().await.contains(&h1),
        "the claim is not what cancelled it"
    );
    // A closure, the same way: a build for another pull request state at H1, asked again
    // from a claim, goes when the pull request closes.
    t.put_ledger(serde_json::json!({
        "cursor": 1_000_000,
        "prs": {"demo#7": {"head": h2, "author": "w1", "at": hgl_ai_proto::utc_stamp(t.clock.now())}},
    }))
    .await;
    t.clock.advance(TimeDelta::seconds(61));
    t.look(&t.forge(&h2, &m1)).await;
    let jobs = t.jobs().await;
    assert_eq!(jobs.len(), 2);
    assert!(queued(&jobs[1].1));
    t.look(&t.closed_forge(&h2)).await;
    assert_eq!(
        t.jobs().await[1].1.as_ref().unwrap().status,
        BuildStatus::NotRun
    );
    t.r.stop().await;
}

/// hgl-ai#1810 review: a landing takes a pair over while a look has the build read as
/// queued at Ready. The look reads the dispatch again before it cancels, so a job the
/// landing owns is not cancelled; and a landing that took an unsent pair over leaves a
/// marker that no later look cancels against.
#[tokio::test]
async fn a_look_never_cancels_a_build_a_landing_took_over() {
    let Some(t) = Rig::start().await else { return };
    let (h1, m1) = (t.r.head.clone(), t.r.m1.clone());
    t.ready(&h1, "[codex] Ready").await;
    t.look(&t.forge(&h1, &m1)).await;
    let key = t.r.b.state_keys("gate.build.").await.unwrap().remove(0);
    // The landing writes its marker between the look's read of the run and its cancel.
    let fx = t.forge(&"2".repeat(40), &m1);
    let (b, dkey) = (&t.r.b, key.clone());
    let during = async move {
        let e = b.state_get(&dkey).await.unwrap().unwrap();
        let mut d: serde_json::Value = serde_json::from_str(&e.value).unwrap();
        d["at_ready"] = false.into();
        b.state_put(&dkey, &d.to_string()).await.unwrap();
    };
    let ports = OnPull::new(TestPorts {
        fx: &fx,
        s: &t.s,
        cancel_fails: &t.cancel_fails,
        before: Mutex::new(None),
    });
    *ports.during.lock().unwrap() = Some(Box::new(move || Box::pin(during)));
    at_ready::look(&ports, &t.r.b, &t.s, &t.s.coord_seat, &t.clock)
        .await
        .unwrap();
    assert!(queued(&t.jobs().await[0].1), "the landing's job is kept");
    drop(ports);
    // And every later look.
    t.look(&fx).await;
    assert!(queued(&t.jobs().await[0].1));
    t.r.stop().await;
}

/// A landing that finds the pair's intent unsent takes it over as its own: the intent
/// leaves Ready, and a pull request that has moved on does not cancel the landing's job.
#[tokio::test]
async fn a_landing_that_takes_an_unsent_pair_over_marks_it_before_it_sends() {
    let Some(t) = Rig::start().await else { return };
    let (h1, m1) = (t.r.head.clone(), t.r.m1.clone());
    t.ready(&h1, "[codex] Ready").await;
    t.look(&t.forge(&h1, &m1)).await;
    // The asking process stopped after the send and before it recorded it.
    let key = t.r.b.state_keys("gate.build.").await.unwrap().remove(0);
    let e = t.r.b.state_get(&key).await.unwrap().unwrap();
    let mut d: serde_json::Value = serde_json::from_str(&e.value).unwrap();
    d["sent"] = false.into();
    t.r.b.state_put(&key, &d.to_string()).await.unwrap();
    t.landing(&h1, &m1).await;
    let e = t.r.b.state_get(&key).await.unwrap().unwrap();
    let d: serde_json::Value = serde_json::from_str(&e.value).unwrap();
    assert!(d.get("at_ready").is_none(), "{d}");
    assert_eq!(d["sent"], true);
    t.look(&t.forge(&"2".repeat(40), &m1)).await;
    assert!(queued(&t.jobs().await[0].1));
    t.r.stop().await;
}

/// A ledger an earlier release wrote, with its stop list, loads and is not written back.
#[tokio::test]
async fn a_ledger_with_a_stopping_list_loads() {
    let Some(t) = Rig::start().await else { return };
    let (h1, m1) = (t.r.head.clone(), t.r.m1.clone());
    t.put_ledger(serde_json::json!({
        "cursor": 1,
        "prs": {},
        "stopping": [{"key": "demo#7", "head": h1, "at": "20261211T110000Z", "open": true}],
    }))
    .await;
    t.ready(&h1, "[codex] Ready").await;
    t.look(&t.forge(&h1, &m1)).await;
    assert_eq!(t.jobs().await.len(), 1);
    assert!(queued(&t.jobs().await[0].1));
    assert!(!t.ledger().await.contains("stopping"));
    t.r.stop().await;
}

/// Drop the sender between queuing the run and publishing the build note.
async fn queued_unsent(t: &Rig) -> (String, Fixture) {
    let (h1, m1) = (t.r.head.clone(), t.r.m1.clone());
    t.ready(&h1, "[codex] Ready").await;
    let fx = t.forge(&h1, &m1);
    let pause =
        t.r.b
            .pause_write_fixture(&builder_inbox("parked").unwrap().subject(), 0);
    tokio::select! {
        _ = pause.wait() => {}
        () = t.look(&fx) => panic!("sender missed the publish barrier"),
    }
    assert!(t.jobs().await.is_empty());
    let key = t.r.b.state_keys("gate.build.").await.unwrap().remove(0);
    (key, t.forge(&"2".repeat(40), &m1))
}

async fn running_ready(t: &Rig) -> hgl_ai_proto::build::Summary {
    t.ready(&t.r.head, "[codex] Ready").await;
    t.look(&t.forge(&t.r.head, &t.r.m1)).await;
    let (job, run) = t.jobs().await.remove(0);
    let mut run = run.unwrap();
    run.status = BuildStatus::Running;
    assert!(
        hgl_ai_build::store::run_put_claimed(&t.r.b, &run, &job, 1)
            .await
            .unwrap()
    );
    run
}

#[tokio::test]
async fn replay_after_retirement_release_keeps_the_provisional_claims_queue_age() {
    use hgl_ai_build::{fleet_health, store};
    use hgl_ai_proto::build::run_key;

    let Some(t) = Rig::start().await else { return };
    let b = &t.r.b;
    let restored = t.forge(&t.r.head, &t.r.m1);
    t.ready(&t.r.head, "[codex] Ready").await;
    t.look(&restored).await;
    let (job, run) = t.jobs().await.remove(0);
    let queued = run.unwrap();
    let key = run_key(&job.id);
    let inbox = builder_inbox(&queued.host).unwrap();
    let delivery = b.builder_deliveries(&inbox).await.unwrap().remove(0);
    assert_eq!(delivery.job.id, job.id);
    let seq = delivery.seq;
    let mut running = queued.clone();
    running.status = BuildStatus::Running;
    let base = b.build_revision(&key).await.unwrap();
    let claim = store::claim_running(b, &running, base, seq).await.unwrap();

    // Crash before the second gate check. Interrupt the retirement after
    // the dispatch CAS, then restore the head before builder replay.
    let stop = b.pause_write_fixture(&key, 0);
    let moved = t.forge(MERGE, &t.r.m1);
    tokio::select! {
        _ = stop.wait() => {}
        () = t.look(&moved) => panic!("missed the retirement stop"),
    }
    t.look(&restored).await;
    let fence = b.build_revision(&key).await.unwrap();
    assert_ne!(fence, claim);
    assert!(store::rollback_claim(b, &queued, claim, seq).await.is_err());
    store::rollback_claim(b, &queued, fence, seq).await.unwrap();
    let history = b.build_history(&key).await.unwrap();
    let latest = history.last().unwrap();
    let row: serde_json::Value = serde_json::from_slice(&latest.value).unwrap();
    assert_eq!(row["stop_delivery"], seq);
    assert_eq!(row["rolled_back_claim"], fence);
    assert!(matches!(
        store::queue_origin(latest.revision, &history),
        Some(store::QueueOrigin::Dispatch)
    ));

    let now = hgl_ai_proto::parse_stamp(&delivery.dispatched_at).unwrap() + TimeDelta::seconds(960);
    let snapshot = fleet_health::read(b, now).await.unwrap();
    let findings = fleet_health::evaluate(
        &Default::default(),
        Duration::from_secs(3600),
        &snapshot,
        now,
    );
    assert!(findings.iter().any(|f| matches!(f,
        fleet_health::Finding::QueuedBuild { build_id, elapsed_secs: 960, .. } if build_id == &job.id
    )));
    t.r.stop().await;
}

#[tokio::test]
async fn a_landing_on_a_sleeping_run_takes_ownership_before_waiting() {
    let Some(t) = Rig::start().await else { return };
    let b = &t.r.b;
    let run = running_ready(&t).await;
    let mut lane = parked_builder(&t.r).await;
    lane.power = hgl_ai_proto::Power::Sleeping {
        since: 1,
        grace_until: 3,
    };
    b.builder_put(&lane).await.unwrap();
    let landing = crate::builds::verdict_state(
        Some(b),
        Some(&controller_builds()),
        "demo",
        8,
        t.r.name,
        &t.r.head,
        &t.r.m1,
    )
    .await
    .unwrap();
    assert!(
        matches!(landing, VerdictState::Building(msg) if msg.starts_with("paused ") && msg.contains(&run.id))
    );
    t.look(&t.forge(MERGE, &t.r.m1)).await;
    assert_eq!(
        hgl_ai_build::store::run_get(b, &run.id).await.unwrap(),
        Some(run)
    );
    t.r.stop().await;
}

#[tokio::test]
async fn a_landing_replaces_a_sleeping_queued_ready_at_landing_priority() {
    let Some(t) = Rig::start().await else { return };
    let b = &t.r.b;
    t.ready(&t.r.head, "[codex] Ready").await;
    t.look(&t.forge(&t.r.head, &t.r.m1)).await;
    let (old, _) = t.jobs().await.remove(0);
    let mut spare = parked_builder(&t.r).await;
    let mut sleeping = spare.clone();
    sleeping.power = hgl_ai_proto::Power::Sleeping {
        since: 1,
        grace_until: 3,
    };
    b.builder_put(&sleeping).await.unwrap();
    spare.label = "spare".into();
    spare.inbox = builder_inbox(&spare.label).unwrap();
    spare.busy = 0;
    b.builder_put(&spare).await.unwrap();
    let state = t.landing(&t.r.head, &t.r.m1).await;
    let replacement = b
        .builder_deliveries(&spare.inbox)
        .await
        .unwrap()
        .remove(0)
        .job;
    assert!(matches!(state, VerdictState::Building(msg) if msg.contains(&replacement.id)));
    assert!(!replacement.at_ready);
    assert_ne!(replacement.id, old.id);
    assert_eq!(
        t.jobs().await[0].1.as_ref().unwrap().status,
        BuildStatus::NotRun
    );
    t.r.stop().await;
}

#[tokio::test]
async fn ready_publication_of_an_unsent_ahead_intent_is_still_coordinator_owned() {
    use hgl_ai_build::{request, store};
    let Some(t) = Rig::start().await else { return };
    let b = &t.r.b;
    let (key, moved) = queued_unsent(&t).await;
    let mut d: serde_json::Value =
        serde_json::from_str(&b.state_get(&key).await.unwrap().unwrap().value).unwrap();
    d["asked_ahead"] = true.into();
    d["ahead_priority"] = true.into();
    d["at_ready"] = false.into();
    b.state_put(&key, &d.to_string()).await.unwrap();
    let ready = GateBuilds::at_ready(
        t.s.coord_seat.clone(),
        format!("{}, at Ready", t.s.coord_seat),
    );
    crate::builds::verdict_state(
        Some(b),
        Some(&ready),
        "demo",
        7,
        t.r.name,
        &t.r.head,
        &t.r.m1,
    )
    .await
    .unwrap();
    let (job, _) = t.jobs().await.remove(0);
    assert_eq!(job.id, d["asked"]["id"]);
    assert!(job.requester.ends_with(", at Ready"));
    let mut run = request::queued(&job, &parked_builder(&t.r).await);
    run.status = BuildStatus::Running;
    assert!(store::run_put_claimed(b, &run, &job, 1).await.unwrap());
    t.look(&moved).await;
    assert!(store::cancelling(
        &store::run_get(b, &job.id).await.unwrap().unwrap()
    ));
    t.r.stop().await;
}

#[tokio::test]
async fn running_ready_restoration_rechecks_a_marker_written_during_discovery() {
    let Some(t) = Rig::start().await else { return };
    let run = running_ready(&t).await;
    let mut fx = t.forge(&t.r.head, &t.r.m1);
    fx.s.gates.clone_from(&t.s.gates);
    restore_across_marker(&fx, &t.r, &run).await;
    assert_eq!(t.jobs().await.len(), 1);
    t.r.stop().await;
}

pub(super) async fn restore_across_marker(
    fx: &Fixture,
    r: &GateRig,
    run: &hgl_ai_proto::build::Summary,
) {
    use crate::forge::http::Method;
    use tokio::sync::oneshot;

    let bus = &r.b;
    let key = bus.state_keys("gate.build.").await.unwrap().remove(0);
    for early in [false, true] {
        fx.api
            .set(|r| r.pulls.get_mut(&7).unwrap().head = MERGE.into());
        let mut restore = Box::pin(look_at_ready(fx, bus, None));
        let (resume, wait) = oneshot::channel();
        if early {
            // B discovered the run before A's marker. Hold its first PR read.
            let (arrived, held) = oneshot::channel();
            fx.api.on(
                Method::Get,
                "pulls/7",
                pulls_read(fx) + 1,
                Hook::Hold(arrived, wait),
            );
            tokio::select! {
                result = held => result.unwrap(),
                () = &mut restore => panic!("missed discovery"),
            }
        }
        let pause = bus.pause_write_fixture(&hgl_ai_proto::build::run_key(&run.id), 0);
        let mut stop = Box::pin(look_at_ready(fx, bus, None));
        tokio::select! {
            _ = pause.wait() => {}
            () = &mut stop => panic!("missed the run write"),
        }
        // A confirmed H2. B now observes H1 and must fence A in either order.
        fx.api
            .set(|repo| repo.pulls.get_mut(&7).unwrap().head.clone_from(&r.head));
        if early {
            resume.send(()).unwrap();
        }
        restore.await;
        tokio::join!(stop, pause.wait());
        assert_eq!(
            hgl_ai_build::store::run_get(bus, &run.id)
                .await
                .unwrap()
                .as_ref(),
            Some(run),
            "early={early}"
        );
        let raw = bus.state_get(&key).await.unwrap().unwrap().value;
        let dispatch: serde_json::Value = serde_json::from_str(&raw).unwrap();
        assert_eq!(dispatch["asked"]["id"], run.id);
        assert!(dispatch.get("retiring").is_none(), "{raw}");
    }
    let landing = checked_landing(r, fx, 7, run.base.as_deref().unwrap(), false).await;
    assert!(matches!(landing, VerdictState::Building(msg) if msg.contains(&run.id)));
}

#[tokio::test]
async fn a_delayed_retirement_spares_the_restored_running_build() {
    delayed_retirement(false).await;
}

#[tokio::test]
async fn another_pr_joins_the_restored_run_before_retirement_confirmation() {
    delayed_retirement(true).await;
}

async fn delayed_retirement(other_landing: bool) {
    use crate::forge::http::Method;
    use tokio::sync::oneshot;

    let Some(t) = Rig::start().await else { return };
    let b = &t.r.b;
    let run = running_ready(&t).await;
    let key = b.state_keys("gate.build.").await.unwrap().remove(0);
    let fx = t.forge(MERGE, &t.r.m1);
    let pause = b.pause_write_fixture(&key, 0);
    let mut stop = Box::pin(t.look(&fx));
    tokio::select! {
        _ = pause.wait() => {}
        () = &mut stop => panic!("missed the retirement write"),
    }
    // Both reads saw the replacement. The restored look finishes
    // before the old coordinator can mark the dispatch retiring.
    assert_eq!(pulls_read(&fx), 2);
    fx.api.set(|r| {
        r.pull(7, &t.r.head);
        r.pull(8, &t.r.head);
    });
    t.look(&fx).await;
    if other_landing {
        // PR 8 wants the same pair after the marker becomes visible,
        // while the coordinator is still confirming PR 7.
        let (arrived, held) = oneshot::channel();
        let (resume, wait) = oneshot::channel();
        fx.api.on(
            Method::Get,
            "pulls/7",
            pulls_read(&fx) + 1,
            Hook::Hold(arrived, wait),
        );
        tokio::select! {
            () = async { pause.wait().await; held.await.unwrap(); } => {}
            () = &mut stop => panic!("missed the confirmation read"),
        }
        let landing = checked_landing(&t.r, &fx, 8, &t.r.m1, false).await;
        assert_eq!(t.jobs().await.len(), 1, "{landing:?}");
        assert!(
            matches!(&landing, VerdictState::Building(msg) if msg.contains(&run.id)),
            "{landing:?}"
        );
        let raw = b.state_get(&key).await.unwrap().unwrap().value;
        let dispatch: serde_json::Value = serde_json::from_str(&raw).unwrap();
        assert_eq!(dispatch["asked"]["id"], run.id);
        assert!(dispatch.get("retiring").is_none());
        assert!(dispatch.get("at_ready").is_none());
        resume.send(()).unwrap();
        stop.await;
        t.look(&fx).await;
    } else {
        tokio::join!(stop, pause.wait());
    }
    assert_eq!(t.jobs().await[0].1.as_ref(), Some(&run));
    let raw = b.state_get(&key).await.unwrap().unwrap().value;
    let dispatch: serde_json::Value = serde_json::from_str(&raw).unwrap();
    assert!(dispatch.get("retiring").is_none(), "{raw}");
    let landing = t.landing(&t.r.head, &t.r.m1).await;
    assert!(matches!(landing, VerdictState::Building(msg) if msg.contains(&run.id)));
    assert_eq!(t.jobs().await.len(), 1);
    t.r.stop().await;
}

#[tokio::test]
async fn ready_retries_a_failed_origin_read_and_replaces_a_superseded_run() {
    shared_ready_after_error(Recovery::Replace, forgejo_bad_gateway()).await;
}

#[tokio::test]
async fn ready_retries_a_failed_origin_read_and_joins_the_restored_run() {
    shared_ready_after_error(Recovery::Reuse, forgejo_bad_gateway()).await;
}

fn forgejo_bad_gateway() -> Hook {
    Hook::Fail(crate::forge::http::Reply::new(502, "Bad Gateway"))
}

// Use the actual GitHub open-head error for the failing read. All other
// reads follow the same script as the Forgejo recovery cases.
async fn github_failure(stderr: &str, status: u16) -> Hook {
    let stdout = format!("HTTP/2.0 {status}\r\nContent-Type: application/json\r\n\r\n{{}}");
    github_failed_output(stdout, stderr, Some(status)).await
}

async fn github_failed_output(stdout: String, stderr: &str, status: Option<u16>) -> Hook {
    use crate::builds::OpenHead;

    let gh = entry_reads_gh(0, |gh| gh);
    let out = crate::exec::Output {
        ok: false,
        stdout,
        stderr: stderr.into(),
    };
    gh.rules
        .lock()
        .unwrap()
        .insert(0, ("pulls/7".into(), out, true));
    let s = settings();
    let forge = crate::forge::for_repo(&gh, &s, "demo").unwrap();
    let error = forge.open_head("demo", 7).await.unwrap_err();
    assert!(gh.calls().iter().any(|call| call.contains("--include")));
    if status == Some(429) {
        assert!(matches!(error, Error::RateLimited(_)));
    } else {
        assert!(matches!(error, Error::Command { http_status, .. } if http_status == status));
    }
    Hook::After(Box::new(move |_| Err(error)))
}

const BAD_GATEWAY: &str = "gh: Gateway / upstream unavailable (HTTP 502)";
const MULTILINE_GATEWAY: &str =
    "gh: Gateway / upstream returned (HTTP 404)\nupstream unavailable (HTTP 502)";

#[tokio::test]
async fn github_transport_failure_resumes_the_same_ready() {
    for recovery in [Recovery::Reuse, Recovery::Replace] {
        shared_ready_after_error(
            recovery,
            github_failed_output(String::new(), "gh: unexpected EOF", None).await,
        )
        .await;
    }
}

#[tokio::test]
async fn github_eof_after_success_headers_resumes_the_same_ready() {
    for recovery in [Recovery::Reuse, Recovery::Replace] {
        let partial = "HTTP/1.1 200 OK\r\nContent-Length: 128\r\n\r\n{\"number\":7,";
        let failure = github_failed_output(partial.into(), "gh: unexpected EOF", Some(200)).await;
        shared_ready_after_error(recovery, failure).await;
    }
}

#[tokio::test]
async fn github_408_resumes_the_same_ready() {
    for recovery in [Recovery::Reuse, Recovery::Replace] {
        shared_ready_after_error(
            recovery,
            github_failure("gh: Request Timeout (HTTP 408)", 408).await,
        )
        .await;
    }
}

#[tokio::test]
async fn forgejo_transport_failure_resumes_the_same_ready() {
    for recovery in [Recovery::Reuse, Recovery::Replace] {
        let failure = Hook::After(Box::new(|_| {
            Err(Error::Response {
                what: "forge request".into(),
                msg: "timed out".into(),
            })
        }));
        shared_ready_after_error(recovery, failure).await;
    }
}

#[tokio::test]
async fn forgejo_408_resumes_the_same_ready() {
    for recovery in [Recovery::Reuse, Recovery::Replace] {
        let failure = Hook::Fail(crate::forge::http::Reply::new(408, "Request Timeout"));
        shared_ready_after_error(recovery, failure).await;
    }
}

#[tokio::test]
async fn github_multiline_502_reuses_the_restored_run() {
    shared_ready_after_error(
        Recovery::Reuse,
        github_failure(MULTILINE_GATEWAY, 502).await,
    )
    .await;
}

#[tokio::test]
async fn github_multiline_502_replaces_the_superseded_run() {
    shared_ready_after_error(
        Recovery::Replace,
        github_failure(MULTILINE_GATEWAY, 502).await,
    )
    .await;
}

#[tokio::test]
async fn github_429_during_retirement_resumes_the_restored_run() {
    let failure = github_failure("gh: upstream (HTTP 502)\nslow down (HTTP 429)", 429).await;
    shared_ready_after_error(Recovery::RateLimited, failure).await;
}

#[tokio::test]
async fn github_502_during_retirement_retries_and_replaces_a_superseded_run() {
    shared_ready_after_error(Recovery::Replace, github_failure(BAD_GATEWAY, 502).await).await;
}

#[tokio::test]
async fn github_502_during_retirement_retries_and_joins_the_restored_run() {
    shared_ready_after_error(Recovery::Reuse, github_failure(BAD_GATEWAY, 502).await).await;
}

#[tokio::test]
async fn github_404_quoting_a_502_releases_the_claim_without_a_retry() {
    let failure = github_failure("gh: upstream (HTTP 502) / not found (HTTP 404)", 404).await;
    shared_ready_after_error(Recovery::Release, failure).await;
}

enum Recovery {
    Reuse,
    RateLimited,
    Replace,
    Release,
}

async fn shared_ready_after_error(recovery: Recovery, failure: Hook) {
    use crate::forge::http::Method;
    use hgl_ai_build::store;

    let Some(t) = Rig::start().await else { return };
    let run = running_ready(&t).await;
    let moved = t.forge(MERGE, &t.r.m1);
    // Interrupt PR 7's retirement after the dispatch write.
    let pause =
        t.r.b
            .pause_write_fixture(&hgl_ai_proto::build::run_key(&run.id), 0);
    tokio::select! {
        _ = pause.wait() => {}
        () = t.look(&moved) => panic!("missed the run write"),
    }

    let fx = t.forge(MERGE, &t.r.m1);
    fx.api.set(|r| {
        r.pull(8, &t.r.head);
    });
    let seq = t.ready_for(8, &t.r.head, "[codex] Ready").await;
    // Only the originating PR lookup in PR 8's ask fails. The sweep
    // then sees either the restored head or the confirmed replacement.
    fx.api.on(Method::Get, "pulls/7", 1, failure);
    if matches!(recovery, Recovery::Reuse | Recovery::RateLimited) {
        let head = t.r.head.clone();
        fx.api.change_on_read("pulls/7", 2, move |r| {
            r.pull(7, &head);
        });
    }
    if matches!(recovery, Recovery::RateLimited) {
        assert!(matches!(t.try_look(&fx).await, Err(Error::RateLimited(_))));
        let ledger: serde_json::Value = serde_json::from_str(&t.ledger().await).unwrap();
        assert_eq!(ledger["prs"]["demo#8"]["asked"], false, "{ledger}");
        assert!(ledger["cursor"].as_u64().unwrap() <= seq);
    }
    t.look(&fx).await;
    let ledger: serde_json::Value = serde_json::from_str(&t.ledger().await).unwrap();
    assert!(ledger["cursor"].as_u64().unwrap() > seq);
    if matches!(recovery, Recovery::Release) {
        assert!(ledger["prs"].get("demo#8").is_none(), "{ledger}");
    } else {
        assert_eq!(ledger["prs"]["demo#8"]["asked"], false, "{ledger}");
    }
    assert_eq!(t.jobs().await.len(), 1);

    // No new Ready. Only a durable claim resumes. Check idempotence too.
    t.clock.advance(TimeDelta::seconds(61));
    t.look(&fx).await;
    t.look(&fx).await;
    let ledger: serde_json::Value = serde_json::from_str(&t.ledger().await).unwrap();
    let jobs = t.jobs().await;
    match recovery {
        Recovery::Release => {
            assert!(ledger["prs"].get("demo#8").is_none(), "{ledger}");
            assert_eq!(jobs.len(), 1);
        }
        Recovery::Reuse | Recovery::RateLimited => {
            assert_eq!(ledger["prs"]["demo#8"]["asked"], true, "{ledger}");
            assert_eq!(jobs.len(), 1);
            assert_eq!(jobs[0].1.as_ref(), Some(&run));
        }
        Recovery::Replace => {
            assert_eq!(ledger["prs"]["demo#8"]["asked"], true, "{ledger}");
            assert_eq!(jobs.len(), 2);
            assert!(store::cancelling(jobs[0].1.as_ref().unwrap()));
            assert_eq!(jobs[1].0.issue, 8);
            assert!(jobs[1].0.at_ready && queued(&jobs[1].1));
        }
    }
    t.r.stop().await;
}

#[tokio::test]
async fn a_failed_confirmation_after_retirement_defers_the_stop_to_the_next_look() {
    use crate::forge::http::{Method, Reply};
    use hgl_ai_build::store;

    let Some(t) = Rig::start().await else { return };
    let run = running_ready(&t).await;
    let fx = t.forge(MERGE, &t.r.m1);
    fx.api.on(
        Method::Get,
        "pulls/7",
        3,
        Hook::Fail(Reply::new(502, "Server Error")),
    );
    t.look(&fx).await;
    assert_eq!(t.jobs().await[0].1.as_ref(), Some(&run));
    t.look(&fx).await;
    let stopped = store::run_get(&t.r.b, &run.id).await.unwrap().unwrap();
    assert_eq!(
        store::stop_reason(&stopped),
        Some(format!("superseded by a Ready at {}", &MERGE[..12]).as_str())
    );
    t.r.stop().await;
}

#[tokio::test]
async fn restored_head_releases_retirement_and_fences_a_delayed_stop() {
    restore_during_stop(First::Sweep).await;
}

#[tokio::test]
async fn fresh_ready_at_a_restored_head_reuses_the_running_build() {
    restore_during_stop(First::Ready).await;
}

#[tokio::test]
async fn landing_at_a_restored_head_reuses_the_running_build_before_the_sweep() {
    restore_during_stop(First::Landing).await;
}

#[tokio::test]
async fn train_at_a_restored_head_reuses_the_running_build_before_the_sweep() {
    restore_during_stop(First::Train).await;
}

enum First {
    Sweep,
    Ready,
    Landing,
    Train,
}

pub(super) async fn checked_landing(
    r: &GateRig,
    fx: &Fixture,
    pr: u64,
    main: &str,
    train: bool,
) -> VerdictState {
    use crate::builds::Requests;
    let b = &r.b;
    let builds = controller_builds();
    let lock = if train {
        Some(
            crate::lock::LandLock::acquire(b, "demo", "restore", Duration::ZERO)
                .await
                .unwrap(),
        )
    } else {
        None
    };
    let requests = match &lock {
        Some(lock) => Requests::Train(Some((&builds, lock))),
        None => Requests::Landing(Some(&builds)),
    };
    let state = fx
        .run(async {
            let forge = crate::forge::for_repo(&fx.gh, &fx.s, "demo").unwrap();
            crate::builds::verdict_state_checked(
                Some(b),
                requests,
                None,
                Some(&forge),
                "demo",
                pr,
                r.name,
                &r.head,
                main,
            )
            .await
            .unwrap()
        })
        .await;
    if let Some(lock) = lock {
        lock.release().await;
    }
    state
}

#[tokio::test]
async fn direct_takeover_conflict_rechecks_the_open_head() {
    takeover_conflict(false, false).await;
    takeover_conflict(false, true).await;
}

#[tokio::test]
async fn train_takeover_conflict_rechecks_the_open_head() {
    takeover_conflict(true, false).await;
    takeover_conflict(true, true).await;
}

async fn takeover_conflict(train: bool, restored: bool) {
    let Some(t) = Rig::start().await else { return };
    let b = &t.r.b;
    let run = running_ready(&t).await;
    let key = b.state_keys("gate.build.").await.unwrap().remove(0);
    let takeover = b.pause_write_fixture(&key, 0);
    let fx = t.forge(&t.r.head, &t.r.m1);
    let mut landing = Box::pin(checked_landing(&t.r, &fx, 7, &t.r.m1, train));
    tokio::select! {
        _ = takeover.wait() => {}
        state = &mut landing => panic!("missed takeover CAS: {state:?}"),
    }
    // H2 wins retirement while the landing still holds H1. Retry the
    // landing before the coordinator can write its stop to the run.
    fx.api
        .set(|r| r.pulls.get_mut(&7).unwrap().head = MERGE.into());
    let moved = t.forge(MERGE, &t.r.m1);
    let stop = b.pause_write_fixture(&hgl_ai_proto::build::run_key(&run.id), 0);
    let retry = async {
        stop.wait().await;
        let fenced = b.state_get(&key).await.unwrap().unwrap();
        if restored {
            fx.api
                .set(|r| r.pulls.get_mut(&7).unwrap().head.clone_from(&t.r.head));
        }
        let (_, state) = tokio::join!(takeover.wait(), landing);
        assert_eq!(pulls_read(&fx), 1);
        if restored {
            assert!(matches!(state, VerdictState::Building(msg) if msg.contains(&run.id)));
        } else {
            assert!(matches!(state, VerdictState::Missing(_)), "{state:?}");
            assert_eq!(
                b.state_get(&key).await.unwrap().unwrap().revision,
                fenced.revision
            );
        }
        stop.wait().await;
    };
    tokio::join!(t.look(&moved), retry);
    let jobs = t.jobs().await;
    assert_eq!(jobs.len(), 1);
    assert_eq!(jobs[0].0.id, run.id);
    if restored {
        assert_eq!(jobs[0].1.as_ref(), Some(&run));
    } else {
        assert!(hgl_ai_build::store::cancelling(jobs[0].1.as_ref().unwrap()));
    }
    t.r.stop().await;
}

async fn restore_during_stop(first: First) {
    let Some(t) = Rig::start().await else { return };
    let b = &t.r.b;
    let run = running_ready(&t).await;
    let key = b.state_keys("gate.build.").await.unwrap().remove(0);
    let h2 = commit_on(&t.r.seed, "feature", &t.r.m1, "g.txt", "two\n");
    t.ready(&h2, "[codex] Ready two").await;
    let moved = t.forge(&h2, &t.r.m1);
    let pause = b.pause_write_fixture(&hgl_ai_proto::build::run_key(&run.id), 0);
    let restore = async {
        pause.wait().await;
        assert!(t.ledger().await.contains(&h2));
        let raw = b.state_get(&key).await.unwrap().unwrap().value;
        // The old gate writer requires this field and must fail closed.
        #[derive(serde::Deserialize)]
        struct Legacy {
            #[serde(rename = "sent")]
            _sent: bool,
        }
        assert!(serde_json::from_str::<Legacy>(&raw).is_err());
        // H1 is back, but the sweep has not seen the restoration yet.
        match first {
            First::Sweep => {}
            First::Ready => t.ready(&t.r.head, "[codex] Ready restored head").await,
            First::Landing | First::Train => {
                let fx = t.forge(&t.r.head, &t.r.m1);
                let state =
                    checked_landing(&t.r, &fx, 7, &t.r.m1, matches!(first, First::Train)).await;
                assert!(
                    matches!(&state, VerdictState::Building(msg) if msg.contains(&run.id)),
                    "{state:?}"
                );
                assert_eq!(t.jobs().await.len(), 2);
                let raw = b.state_get(&key).await.unwrap().unwrap().value;
                let dispatch: serde_json::Value = serde_json::from_str(&raw).unwrap();
                assert_eq!(dispatch["asked"]["id"], run.id);
                assert!(dispatch.get("retiring").is_none());
                assert!(dispatch.get("at_ready").is_none());
            }
        }
        t.look(&t.forge(&t.r.head, &t.r.m1)).await;
        if matches!(first, First::Ready) {
            assert!(t.ledger().await.contains(&t.r.head));
        }
        let jobs = t.jobs().await;
        let ids: Vec<_> = jobs
            .iter()
            .filter(|(j, _)| j.head == t.r.head)
            .map(|(j, _)| &j.id)
            .collect();
        assert_eq!(ids, [&run.id]);
        let landing = t.landing(&t.r.head, &t.r.m1).await;
        assert!(matches!(landing, VerdictState::Building(msg) if msg.contains(&run.id)));
        pause.wait().await;
    };
    tokio::join!(t.look(&moved), restore);
    assert_eq!(t.jobs().await.len(), 2);
    assert_eq!(
        hgl_ai_build::store::run_get(b, &run.id).await.unwrap(),
        Some(run)
    );
    t.r.stop().await;
}

#[tokio::test]
async fn a_recovered_ready_claim_and_landing_win_over_an_in_flight_queue_stop() {
    use hgl_ai_build::store;
    let Some(t) = Rig::start().await else { return };
    let b = &t.r.b;
    let (key, moved) = queued_unsent(&t).await;
    let intent: serde_json::Value =
        serde_json::from_str(&b.state_get(&key).await.unwrap().unwrap().value).unwrap();
    let id = intent["asked"]["id"].as_str().unwrap();
    let pause = b.pause_write_fixture(&hgl_ai_proto::build::run_key(id), 0);
    let recover = async {
        pause.wait().await;
        let ready = GateBuilds::at_ready(t.s.coord_seat.clone(), "ready");
        crate::builds::verdict_state(
            Some(b),
            Some(&ready),
            "demo",
            8,
            t.r.name,
            &t.r.head,
            &t.r.m1,
        )
        .await
        .unwrap();
        let (job, run) = t.jobs().await.remove(0);
        assert_eq!(job.id, id);
        let mut run = run.unwrap();
        run.status = BuildStatus::Running;
        assert!(store::run_put_claimed(b, &run, &job, 1).await.unwrap());
        let landing = crate::builds::verdict_state(
            Some(b),
            Some(&controller_builds()),
            "demo",
            8,
            t.r.name,
            &t.r.head,
            &t.r.m1,
        )
        .await
        .unwrap();
        assert!(matches!(landing, VerdictState::Building(msg) if msg.contains(id)));
        pause.wait().await;
        run
    };
    let ((), running) = tokio::join!(t.look(&moved), recover);
    t.look(&moved).await;
    assert_eq!(store::run_get(b, id).await.unwrap(), Some(running));
    t.r.stop().await;
}

#[tokio::test]
async fn a_builder_claim_during_closure_keeps_the_run_available_on_reopen() {
    let Some(t) = Rig::start().await else { return };
    let (head, main) = (&t.r.head, &t.r.m1);
    t.ready(head, "[codex] Ready").await;
    t.look(&t.forge(head, main)).await;
    let (job, run) = t.jobs().await.remove(0);
    let mut running = run.unwrap();
    running.status = BuildStatus::Running;
    let b = &t.r.b;
    let closed = t.closed_forge(head);
    let pause = b.pause_write_fixture(&hgl_ai_proto::build::run_key(&job.id), 0);
    let claim = async {
        pause.wait().await;
        assert!(
            hgl_ai_build::store::run_put_claimed(b, &running, &job, 1)
                .await
                .unwrap()
        );
        pause.wait().await;
    };
    tokio::join!(t.look(&closed), claim);
    t.look(&t.forge(head, main)).await;
    let state = t.landing(head, main).await;
    assert!(matches!(state, VerdictState::Building(msg) if msg.contains(&job.id)));
    assert_eq!(t.jobs().await, vec![(job, Some(running))]);
    t.r.stop().await;
}

#[tokio::test]
async fn restart_between_the_adoption_fence_and_cancellation_recovers_the_send() {
    let Some(t) = Rig::start().await else { return };
    let (key, moved) = queued_unsent(&t).await;
    let intent = async || {
        serde_json::from_str::<serde_json::Value>(
            &t.r.b.state_get(&key).await.unwrap().unwrap().value,
        )
        .unwrap()
    };
    let id = intent().await["asked"]["id"].as_str().unwrap().to_owned();
    let pause =
        t.r.b
            .pause_write_fixture(&hgl_ai_proto::build::run_key(&id), 0);
    tokio::select! {
        _ = pause.wait() => {}
        () = t.look(&moved) => panic!("look missed the cancellation barrier"),
    }
    assert_eq!(intent().await["sent"], true);
    assert!(t.jobs().await.is_empty());
    let restored = t.forge(&t.r.head, &t.r.m1);
    t.clock.advance(TimeDelta::seconds(61));
    t.look(&restored).await;
    t.look(&restored).await;
    let jobs = t.jobs().await;
    assert_eq!(jobs.len(), 1);
    assert_eq!(jobs[0].0.id, id);
    assert!(jobs[0].0.at_ready && queued(&jobs[0].1));
    assert!(intent().await.get("recover_send").is_none());
    t.r.stop().await;
}

#[tokio::test]
async fn restoring_the_head_after_the_dispatch_fence_spares_its_job() {
    let Some(t) = Rig::start().await else { return };
    let (key, fx) = queued_unsent(&t).await;
    let ports = OnPull::new(TestPorts {
        fx: &fx,
        s: &t.s,
        cancel_fails: &t.cancel_fails,
        before: Mutex::new(None),
    });
    *ports.on_cancel.lock().unwrap() = Some(Box::new(|| {
        Box::pin(async {
            fx.api.set(|r| {
                r.pull(7, &t.r.head);
            });
        })
    }));
    at_ready::look(&ports, &t.r.b, &t.s, &t.s.coord_seat, &t.clock)
        .await
        .unwrap();
    let d: serde_json::Value =
        serde_json::from_str(&t.r.b.state_get(&key).await.unwrap().unwrap().value).unwrap();
    assert_eq!(d["sent"], false);
    assert!(t.jobs().await.is_empty());
    assert!(matches!(
        t.landing(&t.r.head, &t.r.m1).await,
        VerdictState::Building(_)
    ));
    let jobs = t.jobs().await;
    assert_eq!(jobs.len(), 1);
    assert_eq!(jobs[0].0.id, d["asked"]["id"]);
    assert!(queued(&jobs[0].1));
    drop(ports);
    t.r.stop().await;
}

/// hgl-ai#1810, review 8720: a landing takes the unsent pair over, adopting the queued run,
/// after the look has read the dispatch and before it fences it. The look's swap fails on
/// the revision and the adopted job is left.
#[tokio::test]
async fn a_takeover_after_the_look_read_the_dispatch_leaves_the_adopted_job() {
    let Some(t) = Rig::start().await else { return };
    let (h1, m1) = (t.r.head.clone(), t.r.m1.clone());
    let (key, fx) = queued_unsent(&t).await;
    let t_ref = &t;
    let ports = OnPull::new(TestPorts {
        fx: &fx,
        s: &t.s,
        cancel_fails: &t.cancel_fails,
        before: Mutex::new(None),
    });
    *ports.after_read.lock().unwrap() = Some(Box::new(move || {
        Box::pin(async move {
            t_ref.landing(&h1, &m1).await;
        })
    }));
    at_ready::look(&ports, &t.r.b, &t.s, &t.s.coord_seat, &t.clock)
        .await
        .unwrap();
    let jobs = t.jobs().await;
    assert_eq!(jobs.len(), 1, "the landing adopted the queued job");
    assert!(queued(&jobs[0].1), "and it was not cancelled");
    let d: serde_json::Value =
        serde_json::from_str(&t.r.b.state_get(&key).await.unwrap().unwrap().value).unwrap();
    assert!(d.get("at_ready").is_none(), "{d}");
    drop(ports);
    t.look(&fx).await;
    assert!(queued(&t.jobs().await[0].1));
    t.r.stop().await;
}

/// A landing after the fence of a sent job cancels it and asks for its own.
#[tokio::test]
async fn a_takeover_after_the_look_fenced_the_dispatch_asks_its_own_job() {
    let Some(t) = Rig::start().await else { return };
    let (h1, m1) = (t.r.head.clone(), t.r.m1.clone());
    t.ready(&h1, "[codex] Ready").await;
    t.look(&t.forge(&h1, &m1)).await;
    let fx = t.forge(&"2".repeat(40), &m1);
    let t_ref = &t;
    let ports = OnPull::new(TestPorts {
        fx: &fx,
        s: &t.s,
        cancel_fails: &t.cancel_fails,
        before: Mutex::new(None),
    });
    *ports.on_cancel.lock().unwrap() = Some(Box::new(move || {
        Box::pin(async move {
            t_ref.landing(&h1, &m1).await;
        })
    }));
    at_ready::look(&ports, &t.r.b, &t.s, &t.s.coord_seat, &t.clock)
        .await
        .unwrap();
    let jobs = t.jobs().await;
    assert_eq!(jobs.len(), 2, "{jobs:?}");
    assert_eq!(jobs[0].1.as_ref().unwrap().status, BuildStatus::NotRun);
    assert!(
        !jobs[1].0.at_ready && queued(&jobs[1].1),
        "the landing's own job"
    );
    drop(ports);
    t.look(&fx).await;
    assert!(queued(&t.jobs().await[1].1));
    t.r.stop().await;
}
