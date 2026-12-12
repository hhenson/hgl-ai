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
    gh: &'a FakeGh,
    s: &'a crate::Settings,
    before: Mutex<Option<Before<'a>>>,
    /// Cancellations that fail, as a hub that does not answer.
    cancel_fails: &'a AtomicUsize,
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
        let before = self.before.lock().unwrap().take();
        if let Some(before) = before {
            before().await;
        }
        let (_, main, states) =
            crate::builds::gate(self.gh, self.s, bus, builds, repo, pr, Some(head)).await?;
        Ok((main, states))
    }

    async fn cancel(&self, bus: &Bus, id: &str) -> crate::Result<()> {
        // One test task: the load and the subtraction are not raced.
        if self.cancel_fails.load(Ordering::SeqCst) > 0 {
            self.cancel_fails.fetch_sub(1, Ordering::SeqCst);
            return Err(crate::Error::Bus(hgl_ai_bus::BusError::Nats(
                "the hub did not answer".into(),
            )));
        }
        hgl_ai_build::store::cancel_queued(bus, id)
            .await
            .map(drop)
            .map_err(|e| crate::Error::Invalid(e.to_string()))
    }
}

struct Rig {
    r: GateRig,
    s: crate::Settings,
    clock: Scripted,
    cancel_fails: AtomicUsize,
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
            cancel_fails: AtomicUsize::new(0),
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
        let ports = TestPorts {
            gh,
            s: &self.s,
            cancel_fails: &self.cancel_fails,
            before: Mutex::new(None),
        };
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

#[tokio::test]
async fn two_coordinators_and_a_restart_ask_once() {
    let Some(t) = Rig::start().await else { return };
    let (h1, m1) = (t.r.head.clone(), t.r.m1.clone());
    t.ready(&h1, "[codex] Ready").await;
    let gh = t.forge(&h1, &m1);
    // Two looks at once: the lease and the claim leave one build.
    let ports = TestPorts {
        gh: &gh,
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
    t.look(&gh).await;
    assert!(!t.ledger().await.contains("\"asked\":true"));
    t.clock.advance(TimeDelta::seconds(61));
    t.look(&gh).await;
    assert_eq!(t.jobs().await.len(), 1);
    assert!(t.ledger().await.contains("\"asked\":true"));
    t.r.stop().await;
}

/// The loser of a claim moves the cursor past the Ready and the winner stops after the
/// claim: the claim is asked once, by a later look, not by the Ready.
#[tokio::test]
async fn a_claim_left_unasked_is_asked_once_whatever_the_cursor_says() {
    let Some(t) = Rig::start().await else { return };
    let (h1, m1) = (t.r.head.clone(), t.r.m1.clone());
    let gh = t.forge(&h1, &m1);
    let at = hgl_ai_proto::utc_stamp(t.clock.now());
    t.put_ledger(serde_json::json!({
        "cursor": 1_000_000,
        "prs": {"demo#7": {"head": h1, "author": "w1", "at": at}},
    }))
    .await;
    t.look(&gh).await;
    assert!(t.jobs().await.is_empty(), "inside the minute");
    t.clock.advance(TimeDelta::seconds(61));
    t.look(&gh).await;
    t.look(&gh).await;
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
    let gh = t.forge(&h1, &m1);
    let ports = TestPorts {
        gh: &gh,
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

/// A cancellation the hub did not answer is kept and tried again; a build already started
/// is told apart and not kept.
#[tokio::test]
async fn a_failed_cancellation_is_retried_and_a_started_build_is_let_go() {
    let Some(t) = Rig::start().await else { return };
    let (h1, m1) = (t.r.head.clone(), t.r.m1.clone());
    t.ready(&h1, "[codex] Ready").await;
    t.look(&t.forge(&h1, &m1)).await;
    let h2 = commit_on(&t.r.seed, "feature", &m1, "g.txt", "two\n");
    // A look tries three times: at the claim, after its ask, and at its end.
    t.cancel_fails.store(3, Ordering::SeqCst);
    t.ready(&h2, "[codex] Ready two").await;
    t.look(&t.forge(&h2, &m1)).await;
    let jobs = t.jobs().await;
    assert_eq!(jobs.len(), 2);
    assert!(queued(&jobs[0].1), "the obsolete build is still queued");
    assert!(t.ledger().await.contains("\"stopping\":[{"));
    t.look(&t.forge(&h2, &m1)).await;
    let jobs = t.jobs().await;
    assert_eq!(jobs[0].1.as_ref().unwrap().status, BuildStatus::NotRun);
    assert!(queued(&jobs[1].1));
    assert!(t.ledger().await.contains("\"stopping\":[]"));
    // A third head, whose predecessor a builder has started: not cancellable, so settled.
    let h3 = commit_on(&t.r.seed, "feature", &m1, "g.txt", "three\n");
    let mut run = jobs[1].1.clone().unwrap();
    run.status = BuildStatus::Running;
    hgl_ai_build::store::run_put(&t.r.b, &run).await.unwrap();
    t.ready(&h3, "[codex] Ready three").await;
    t.look(&t.forge(&h3, &m1)).await;
    let jobs = t.jobs().await;
    assert_eq!(jobs.len(), 3);
    assert_eq!(jobs[1].1.as_ref().unwrap().status, BuildStatus::Running);
    assert!(t.ledger().await.contains("\"stopping\":[]"));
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

/// Two repositories with a pull request of the same number at the same head: a newer Ready
/// in one stops only its own build.
#[tokio::test]
async fn a_stop_never_reaches_another_repositorys_build_at_the_same_number_and_head() {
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
    t.look(&t.forge(&h2, &m1)).await;
    let jobs = t.jobs().await;
    assert_eq!(jobs[0].1.as_ref().unwrap().status, BuildStatus::NotRun);
    let theirs = hgl_ai_build::store::run_get(&t.r.b, &job.id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(theirs.status, BuildStatus::Queued, "{theirs:?}");
    t.r.stop().await;
}

/// A newer Ready overtakes an ask that is still in the gate: its stop is kept past an
/// empty scan, and cancels the build that appears late; with nothing by the grace's end
/// it goes.
#[tokio::test]
async fn a_stop_is_kept_while_the_older_ask_may_still_send_a_build() {
    let Some(t) = Rig::start().await else { return };
    let (h1, m1) = (t.r.head.clone(), t.r.m1.clone());
    let at = hgl_ai_proto::utc_stamp(t.clock.now());
    // The older claim, its ask not finished and no dispatch yet.
    t.put_ledger(serde_json::json!({
        "cursor": 1,
        "prs": {"demo#7": {"head": h1, "author": "w1", "at": at}},
    }))
    .await;
    let h2 = commit_on(&t.r.seed, "feature", &m1, "g.txt", "two\n");
    t.ready(&h2, "[codex] Ready two").await;
    t.look(&t.forge(&h2, &m1)).await;
    assert_eq!(t.jobs().await.len(), 1, "only the newer head's build");
    assert!(
        t.ledger().await.contains("\"open\":true"),
        "an empty scan is not the end of the stop: {}",
        t.ledger().await
    );
    // The older ask comes out of the gate late and sends its build.
    let late = t.forge(&h1, &m1);
    let ports = TestPorts {
        gh: &late,
        s: &t.s,
        cancel_fails: &t.cancel_fails,
        before: Mutex::new(None),
    };
    let builds = GateBuilds::at_ready(t.s.coord_seat.clone(), "late");
    ports.gate(&t.r.b, &builds, "demo", 7, &h1).await.unwrap();
    assert_eq!(t.jobs().await.len(), 2);
    t.look(&t.forge(&h2, &m1)).await;
    let jobs = t.jobs().await;
    assert_eq!(jobs[1].1.as_ref().unwrap().status, BuildStatus::NotRun);
    assert!(queued(&jobs[0].1));
    // Still open until the grace passes; then it is let go.
    assert!(t.ledger().await.contains("\"open\":true"));
    t.clock.advance(TimeDelta::minutes(11));
    t.look(&t.forge(&h2, &m1)).await;
    assert!(t.ledger().await.contains("\"stopping\":[]"));
    t.r.stop().await;
}

/// An ask is in the gate while a newer Ready claims, its stop passes its grace and goes:
/// the ask, coming out, finds its claim gone and cancels what it sent.
#[tokio::test]
async fn a_late_ask_cancels_its_own_build_after_its_stop_is_gone() {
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
    let h2_built = h2.clone();
    let newer = TestPorts {
        gh: &new,
        s: &t.s,
        cancel_fails: &t.cancel_fails,
        before: Mutex::new(None),
    };
    let older = TestPorts {
        gh: &old,
        s: &t.s,
        cancel_fails: &t.cancel_fails,
        before: Mutex::new(None),
    };
    let (t_ref, newer_ref) = (&t, &newer);
    *older.before.lock().unwrap() = Some(Box::new(move || {
        Box::pin(async move {
            // While the older ask waits in the gate: the newer Ready claims and orders
            // the stop, the grace passes with nothing to find, and the stop goes.
            t_ref.ready(&h2, "[codex] Ready two").await;
            let look = || {
                at_ready::look(
                    newer_ref,
                    &t_ref.r.b,
                    &t_ref.s,
                    &t_ref.s.coord_seat,
                    &t_ref.clock,
                )
            };
            look().await.unwrap();
            assert!(t_ref.ledger().await.contains("\"open\":true"));
            t_ref.clock.advance(TimeDelta::minutes(11));
            look().await.unwrap();
            assert!(t_ref.ledger().await.contains("\"stopping\":[]"));
        })
    }));
    at_ready::look(&older, &t.r.b, &t.s, &t.s.coord_seat, &t.clock)
        .await
        .unwrap();
    let jobs = t.jobs().await;
    assert_eq!(jobs.len(), 2, "{jobs:?}");
    let by_head = |h: &str| jobs.iter().find(|(j, _)| j.head == h).unwrap();
    assert_eq!(
        by_head(&t.r.head).1.as_ref().unwrap().status,
        BuildStatus::NotRun
    );
    assert!(queued(&by_head(&h2_built).1));
    drop(older);
    drop(newer);
    t.r.stop().await;
}
