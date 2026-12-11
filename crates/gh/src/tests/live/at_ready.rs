//! hgl-ai#1741: the coordinator asks for a pull request's gate builds at its Ready, beside
//! the review. Time is scripted and nothing is built: a builder is a record whose queue the
//! test reads, and its verdicts are written by hand.

use std::sync::Mutex;

use chrono::{DateTime, TimeDelta, Utc};
use hgl_ai_proto::build::{BuildJob, BuildStatus, StepStatus, builder_inbox};

use super::train::parked_builder;
use super::*;
use crate::builds::at_ready::{self, Clock, Ports, Pull};
use crate::builds::{GateBuilds, VerdictState};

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
struct TestPorts<'a> {
    gh: &'a FakeGh,
    s: &'a crate::Settings,
}

impl Ports for TestPorts<'_> {
    async fn pull(&self, repo: &str, pr: u64) -> crate::Result<Pull> {
        let p = crate::gate::fetch_pr(self.gh, self.s, repo, pr).await?;
        Ok(Pull {
            open: !p.merged && p.state == "open",
            head: p.head,
        })
    }

    async fn gate(
        &self,
        bus: &Bus,
        builds: &GateBuilds,
        repo: &str,
        pr: u64,
        head: &str,
    ) -> crate::Result<(String, Vec<(String, VerdictState)>)> {
        let (_, main, states) =
            crate::builds::gate(self.gh, self.s, bus, builds, repo, pr, Some(head)).await?;
        Ok((main, states))
    }
}

struct Rig {
    r: GateRig,
    s: crate::Settings,
    clock: Scripted,
}

impl Rig {
    async fn start() -> Option<Rig> {
        let r = GateRig::start(false).await?;
        parked_builder(&r).await;
        let mut s = settings();
        s.repos = vec!["demo".into()];
        s.gates.entry("demo".into()).or_default().verdicts = vec![r.name.into()];
        Some(Rig {
            r,
            s,
            clock: Scripted::new(),
        })
    }

    /// GitHub with the pull request at `head` and `main` at `main`.
    fn forge(&self, head: &str, main: &str) -> FakeGh {
        let pr = fixture("pr-open.json").replace(HEAD, head);
        FakeGh::default().on("pulls/7", &pr).on(
            "git/ref/heads/main",
            &format!("{{\"object\":{{\"sha\":\"{main}\"}}}}"),
        )
    }

    /// A `ready` note from `w1` to the controller, as the clock stands.
    async fn ready(&self, head: &str, body: &str) {
        let mut n = Note::new(
            Seat::new("w1").unwrap(),
            Seat::new("controller").unwrap(),
            Kind::Ready,
            body,
        );
        n.repo = Some("demo".into());
        n.issue = 7;
        n.head = Some(head.into());
        n.created_at = hgl_ai_proto::utc_stamp(self.clock.now());
        self.r.b.send(&n).await.unwrap();
    }

    async fn look(&self, gh: &FakeGh) {
        let ports = TestPorts { gh, s: &self.s };
        at_ready::look(&ports, &self.r.b, &self.s, &self.s.coord_seat, &self.clock)
            .await
            .unwrap();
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

#[tokio::test]
async fn two_coordinators_and_a_restart_ask_once() {
    let Some(t) = Rig::start().await else { return };
    let (h1, m1) = (t.r.head.clone(), t.r.m1.clone());
    t.ready(&h1, "[codex] Ready").await;
    let gh = t.forge(&h1, &m1);
    // Two looks at once: the lease and the claim leave one build.
    let ports = TestPorts { gh: &gh, s: &t.s };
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
    t.look(&gh).await;
    assert_eq!(t.jobs().await.len(), 1);
    let kept = t.r.b.state_get(at_ready::KEY).await.unwrap().unwrap().value;
    assert!(kept.contains("\"asked\":true"), "{kept}");
    t.r.stop().await;
}

#[tokio::test]
async fn a_landing_goes_ahead_of_a_build_asked_at_ready_and_never_loses_one_it_asked() {
    let Some(t) = Rig::start().await else { return };
    let (h1, m1) = (t.r.head.clone(), t.r.m1.clone());
    t.ready(&h1, "[codex] Ready").await;
    let gh = t.forge(&h1, &m1);
    t.look(&gh).await;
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
    let gh = t.forge(&h1, &m1);
    t.look(&gh).await;
    t.look(&gh).await;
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
    t.look(&gh).await;
    t.look(&gh).await;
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
    let gh = t.forge(&h1, &m1);
    // Off for the repository: no build.
    t.s.gates.get_mut("demo").unwrap().at_ready = false;
    t.ready(&h1, "[codex] Ready").await;
    t.look(&gh).await;
    assert!(t.jobs().await.is_empty());
    // On again after the window: that Ready is older than it, and is the controller's to
    // start by hand.
    t.s.gates.get_mut("demo").unwrap().at_ready = true;
    t.clock.advance(TimeDelta::hours(7));
    t.look(&gh).await;
    assert!(t.jobs().await.is_empty());
    // One at the head and in the window is asked; its record goes after the window of
    // scripted time, build or not.
    t.ready(&h1, "[codex] Ready now").await;
    t.look(&gh).await;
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
    t.look(&gh).await;
    let kept = t.r.b.state_get(at_ready::KEY).await.unwrap().unwrap().value;
    assert!(!kept.contains("demo#7"), "{kept}");
    t.r.stop().await;
}
