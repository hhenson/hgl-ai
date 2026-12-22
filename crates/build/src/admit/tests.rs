//! Admission on a scripted hub and paused Tokio time (hgl-ai#305): no wall clock.

use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::rc::Rc;

use hgl_ai_proto::build::{BUILD_VERSION, Platform, Tests};
use hgl_ai_proto::{Seat, utc_stamp};

use super::*;

const HEAD: &str = "1111111111111111111111111111111111111111";
const BASE: &str = "2222222222222222222222222222222222222222";

/// The hub's records, shared by every job of a test, and the live builders.
#[derive(Default)]
struct World {
    records: BTreeMap<String, (Admission, u64)>,
    results: BTreeMap<String, Summary>,
    live: BTreeSet<String>,
    /// Writes that take effect and then report an error (a lost reply).
    lose_replies: u32,
    /// Record reads that fail (a hub that does not answer).
    fail_reads: u32,
    writes: u32,
    lose_result_reply: bool,
    /// Handoffs: a moved build's new owner label and the last delivery it fenced.
    moved: BTreeMap<String, (String, u64)>,
    /// What the next attachments publish; then [`Renewal::Unbounded`].
    renewals: std::collections::VecDeque<Renewal>,
    /// How much virtual time each attachment's publication takes.
    renewal_takes: Duration,
    /// Liveness reads never answer (a partitioned hub).
    stall_live: bool,
    /// Record writes that find the record changed by another writer first.
    conflicts: u32,
}

#[derive(Clone)]
pub(crate) struct Fake {
    world: Rc<RefCell<World>>,
    start: DateTime<Utc>,
    t0: tokio::time::Instant,
    followed: Rc<RefCell<Vec<String>>>,
    /// Signalled when a job starts to follow a leader: a test waits on that event.
    attached: Rc<tokio::sync::Notify>,
}

impl Fake {
    pub(crate) fn new() -> Fake {
        let world = World {
            live: ["lab1", "lab2"].map(String::from).into(),
            ..World::default()
        };
        Fake {
            world: Rc::new(RefCell::new(world)),
            start: DateTime::parse_from_rfc3339("2026-12-11T10:00:00Z")
                .unwrap()
                .with_timezone(&Utc),
            t0: tokio::time::Instant::now(),
            followed: Rc::default(),
            attached: Rc::default(),
        }
    }

    /// Wait until a job follows a leader (one signal per follow).
    pub(crate) async fn a_job_follows(&self) {
        self.attached.notified().await;
    }

    /// How many times jobs started to follow a leader.
    pub(crate) fn follows(&self) -> usize {
        self.followed.borrow().len()
    }

    /// A handoff moves build `id` to `to`, fencing its deliveries through `through`.
    pub(crate) fn move_build(&self, id: &str, to: &str, through: u64) {
        self.world
            .borrow_mut()
            .moved
            .insert(id.to_string(), (to.to_string(), through));
    }

    /// The next attachments publish these, in order (a gate's `running` bound).
    pub(crate) fn renew(&self, renewals: impl IntoIterator<Item = Renewal>) {
        self.world.borrow_mut().renewals.extend(renewals);
    }

    /// Each attachment's publication takes `d` of virtual time.
    pub(crate) fn renewals_take(&self, d: Duration) {
        self.world.borrow_mut().renewal_takes = d;
    }

    /// The next `n` record writes find the record just changed by another writer.
    pub(crate) fn conflict_next_writes(&self, n: u32) {
        self.world.borrow_mut().conflicts = n;
    }

    /// Liveness reads never answer from now on.
    pub(crate) fn stall_live(&self) {
        self.world.borrow_mut().stall_live = true;
    }

    /// The leaders attached to, in order.
    pub(crate) fn attachments(&self) -> Vec<String> {
        self.followed.borrow().clone()
    }

    /// Replace record `key` as another writer would.
    pub(crate) fn put_record(&self, key: &str, a: Admission) {
        let mut w = self.world.borrow_mut();
        w.writes += 1;
        let next = u64::from(w.writes) + 100;
        w.records.insert(key.to_string(), (a, next));
    }

    /// The next `n` record reads fail, as a hub that does not answer.
    pub(crate) fn fail_next_reads(&self, n: u32) {
        self.world.borrow_mut().fail_reads = n;
    }

    pub(crate) fn record(&self, key: &str) -> Option<Admission> {
        self.world.borrow().records.get(key).map(|(a, _)| a.clone())
    }
}

impl Hub for Fake {
    async fn read(&mut self, key: &str) -> Result<Option<(Admission, u64)>, StoreError> {
        let mut w = self.world.borrow_mut();
        if w.fail_reads > 0 {
            w.fail_reads -= 1;
            return Err(StoreError::Other("no answer".into()));
        }
        Ok(w.records.get(key).cloned())
    }

    async fn write(&mut self, key: &str, a: &Admission, revision: u64) -> Result<bool, StoreError> {
        let mut w = self.world.borrow_mut();
        if w.conflicts > 0
            && let Some((a, _)) = w.records.get(key).cloned()
        {
            w.conflicts -= 1;
            w.writes += 1;
            let next = u64::from(w.writes) + 100;
            w.records.insert(key.to_string(), (a, next));
            return Ok(false);
        }
        let current = w.records.get(key).map_or(0, |(_, r)| *r);
        if current != revision {
            return Ok(false);
        }
        w.writes += 1;
        let next = w.writes as u64 + 100;
        w.records.insert(key.to_string(), (a.clone(), next));
        if w.lose_replies > 0 {
            w.lose_replies -= 1;
            return Err(StoreError::Other("no answer".into()));
        }
        Ok(true)
    }

    async fn result(&mut self, key: &str) -> Result<Option<Summary>, StoreError> {
        Ok(self.world.borrow().results.get(key).cloned())
    }

    async fn put_result(&mut self, key: &str, s: &Summary) -> Result<(), StoreError> {
        self.world
            .borrow_mut()
            .results
            .insert(key.to_string(), s.clone());
        if std::mem::take(&mut self.world.borrow_mut().lose_result_reply) {
            return Err(StoreError::Other("lost result reply".into()));
        }
        Ok(())
    }

    async fn live(&mut self, label: &str) -> Result<bool, StoreError> {
        if self.world.borrow().stall_live {
            std::future::pending::<()>().await;
        }
        Ok(self.world.borrow().live.contains(label))
    }

    async fn owns(
        &mut self,
        leader: &str,
        label: &str,
        delivery: Option<u64>,
    ) -> Result<bool, StoreError> {
        Ok(match self.world.borrow().moved.get(leader) {
            None => true,
            Some((to, through)) => delivery.is_some_and(|seq| *through < seq && to == label),
        })
    }

    async fn following(&mut self, leader: &Admission) -> Renewal {
        self.followed.borrow_mut().push(leader.leader.clone());
        self.attached.notify_one();
        let (next, takes) = {
            let mut w = self.world.borrow_mut();
            (w.renewals.pop_front(), w.renewal_takes)
        };
        // Virtual time passes a second at a time, so a deadline can end the wait.
        for _ in 0..takes.as_secs() {
            tokio::time::advance(Duration::from_secs(1)).await;
        }
        next.unwrap_or(Renewal::Unbounded)
    }

    fn now(&self) -> DateTime<Utc> {
        self.start + chrono::Duration::from_std(self.t0.elapsed()).unwrap()
    }
}

pub(crate) fn job(id: &str) -> BuildJob {
    BuildJob {
        measurement: false,
        worktree_trigger: None,
        at_ready: false,
        train_base: Vec::new(),
        v: BUILD_VERSION,
        id: id.into(),
        repo: "demo".into(),
        head: HEAD.into(),
        base: None,
        issue: 7,
        steps: None,
        recipe_rev: None,
        keep_going: false,
        cold: false,
        worktree: false,
        source: None,
        verdict: None,
        full: false,
        reply_to: Seat::new("r-x").unwrap(),
        notify: None,
        requester: "w1".into(),
    }
}

fn facts() -> LaneFacts {
    LaneFacts {
        label: "lab1".into(),
        sdks: BTreeMap::new(),
        sdk_commits: BTreeMap::new(),
        platform: "linux".into(),
        arch: "x86_64".into(),
        executor: "local".into(),
        image_digest: None,
        toolchains: [("rustc".to_string(), "1.92.0".to_string())].into(),
    }
}

fn ident(j: &BuildJob) -> Identity {
    Identity::of(j, 5, &["fmt", "test"], &facts()).unwrap()
}

fn me(id: &str, label: &str) -> Me {
    Me {
        handover: None,
        has_slot: true,
        gate: false,
        delivery: None,
        fresh: false,
        bound: None,
        id: id.into(),
        label: label.into(),
        budget: Duration::from_secs(3600),
    }
}

const POLICY: Policy = Policy {
    dedupe: true,
    reuse_pass: Some(Duration::from_secs(4 * 3600)),
};

pub(crate) fn summary(id: &str, host: &str, status: BuildStatus, ended: DateTime<Utc>) -> Summary {
    Summary {
        v: 1,
        id: id.into(),
        repo: "demo".into(),
        head: Some(HEAD.into()),
        source_head: None,
        checkout_sha: Some(HEAD.into()),
        tree: Some("3".repeat(40)),
        base: None,
        base_sha: None,
        base_tree: None,
        dirty: false,
        host: host.into(),
        platform: Platform::Linux,
        executor: "local".into(),
        proxy: None,
        requester: Some("w1".into()),
        issue: Some(7),
        builder_job: true,
        slot: None,
        worktree: false,
        reused: None,
        reoffered_from: None,
        queued_ms: None,
        queue_position: None,
        attempt: None,
        previous_attempts: Vec::new(),
        status,
        reason: None,
        not_run_cause: None,
        recipe_rev: Some(5),
        started_at: utc_stamp(ended - chrono::Duration::minutes(20)),
        ended_at: Some(utc_stamp(ended)),
        wall_ms: 1_200_000,
        log_dir: format!("/logs/{id}"),
        steps: Vec::new(),
        total_steps: Some(2),
        errors: Vec::new(),
        errors_total: 0,
        tests: Tests::default(),
        warnings_total: 0,
        warnings: BTreeMap::new(),
        admission: None,
    }
}

pub(crate) async fn run(hub: &mut Fake, id: &str, label: &str, j: &BuildJob) -> Outcome {
    admit(hub, &me(id, label), &ident(j), &POLICY, None, || false)
        .await
        .unwrap()
        .unwrap()
}

#[tokio::test(start_paused = true)]
async fn the_first_job_leads_and_records_itself() {
    let mut hub = Fake::new();
    let j = job("a");
    let key = ident(&j).key();
    assert_eq!(
        run(&mut hub, "a", "lab1", &j).await,
        Outcome::Run(Some(key.clone()))
    );
    let a = hub.record(&key).unwrap();
    assert_eq!((a.leader.as_str(), a.label.as_str()), ("a", "lab1"));
    assert!(a.ended.is_none());
}

/// A resubmit loop with fresh ids from two seats, racing before and while the leader
/// runs: one execution, every other job attached to it, each answered once.
#[tokio::test(start_paused = true)]
async fn identical_jobs_attach_to_the_one_running_build() {
    let hub = Fake::new();
    let j = job("a");
    let key = ident(&j).key();
    let leader = run(&mut hub.clone(), "a", "lab1", &j).await;
    assert_eq!(leader, Outcome::Run(Some(key.clone())));
    let followers: Vec<_> = ["b", "c", "d"]
        .into_iter()
        .map(|id| {
            let mut hub = hub.clone();
            let mut j = job(id);
            j.requester = format!("seat-{id}");
            j.issue = 9;
            async move { run(&mut hub, id, "lab2", &j).await }
        })
        .collect();
    let ended = {
        let mut hub = hub.clone();
        let key = key.clone();
        async move {
            tokio::time::sleep(Duration::from_secs(600)).await;
            let s = summary("a", "lab1", BuildStatus::Fail, hub.now());
            conclude(&mut hub, &key, &s).await.unwrap();
        }
    };
    let (answers, ()) = tokio::join!(futures::future::join_all(followers), ended);
    for a in answers {
        match a {
            Outcome::Answer(s, ReuseKind::Attached) => {
                assert_eq!((s.id.as_str(), s.status), ("a", BuildStatus::Fail));
            }
            other => panic!("not attached: {other:?}"),
        }
    }
    assert_eq!(hub.followed.borrow().len(), 3);
    // One record write for the leader and one for its end: no follower wrote.
    assert_eq!(hub.world.borrow().writes, 2);
}

#[tokio::test(start_paused = true)]
async fn submission_hits_are_rechecked_and_cannot_take_a_slot() {
    let mut hub = Fake::new();
    let j = job("a");
    let identity = ident(&j);
    let mut sub = me("b", "lab1");
    sub.has_slot = false;
    run(&mut hub, "a", "lab1", &j).await;
    assert_eq!(
        matching(&mut hub, &sub, &identity, &POLICY).await.unwrap(),
        Match::Hit("a".into(), ReuseKind::Attached)
    );
    let disabled = Policy {
        dedupe: false,
        ..POLICY
    };
    assert_eq!(
        matching(&mut hub, &sub, &identity, &disabled)
            .await
            .unwrap(),
        Match::Miss(None)
    );
    let mut s = summary("a", "lab1", BuildStatus::Pass, hub.now());
    conclude(&mut hub, &identity.key(), &s).await.unwrap();
    assert_eq!(
        matching(&mut hub, &sub, &identity, &POLICY).await.unwrap(),
        Match::Hit("a".into(), ReuseKind::Pass)
    );
    tokio::time::advance(POLICY.reuse_pass.unwrap()).await;
    assert_eq!(
        admit(&mut hub, &sub, &identity, &POLICY, None, || false)
            .await
            .unwrap(),
        None
    );
    assert_eq!(hub.record(&identity.key()).unwrap().leader, "a");

    // A legacy result naming only HEAD cannot be evidence.
    let mut hub = Fake::new();
    run(&mut hub, "a", "lab1", &j).await;
    s.tree = None;
    conclude(&mut hub, &identity.key(), &s).await.unwrap();
    assert_eq!(
        matching(&mut hub, &sub, &identity, &POLICY).await.unwrap(),
        Match::Miss(Some("a".into()))
    );
    assert_eq!(
        run(&mut hub, "b", "lab1", &job("b")).await,
        Outcome::Run(Some(identity.key()))
    );
}

/// A second outgoing slot still drains, so no last-release poll intervenes.
#[tokio::test(start_paused = true)]
async fn the_claim_observes_a_leader_that_started_and_ended_between_polls() {
    let policy = Policy {
        reuse_pass: None,
        ..POLICY
    };
    for verdict in [BuildStatus::Pass, BuildStatus::Fail] {
        let mut hub = Fake::new();
        let identity = ident(&job("a"));
        let mut repeat = me("b", "lab1");
        let Match::Miss(previous) = matching(&mut hub, &repeat, &identity, &policy)
            .await
            .unwrap()
        else {
            panic!("expected an empty record");
        };
        repeat.handover = Some(HandoverCheck { previous });
        run(&mut hub, "a", "lab1", &job("a")).await;
        let judged = summary("a", "lab1", verdict, hub.now());
        conclude(&mut hub, &identity.key(), &judged).await.unwrap();
        let answer = admit(&mut hub, &repeat, &identity, &policy, None, || false)
            .await
            .unwrap();
        assert!(
            matches!(answer, Some(Outcome::Answer(s, ReuseKind::Attached)) if s.id == "a" && s.status == verdict)
        );
        // The same result was already visible to a later request. Neither
        // a failure nor a pass outside the reuse policy may answer it.
        let mut later = me("c", "lab1");
        let Match::Miss(previous) = matching(&mut hub, &later, &identity, &policy)
            .await
            .unwrap()
        else {
            panic!("a new request got a stale answer");
        };
        later.handover = Some(HandoverCheck { previous });
        assert_eq!(
            admit(&mut hub, &later, &identity, &policy, None, || false)
                .await
                .unwrap(),
            Some(Outcome::Run(Some(identity.key())))
        );
    }
}

#[tokio::test(start_paused = true)]
async fn a_handover_attachment_cannot_inherit_a_replacements_failure() {
    let policy = Policy {
        reuse_pass: None,
        ..POLICY
    };
    for supplied in [false, true] {
        let mut hub = Fake::new();
        let id = ident(&job("a"));
        let key = id.key();
        let mut repeat = me("b", "lab1");
        repeat.handover = Some(HandoverCheck { previous: None });
        run(&mut hub, "a", "lab1", &job("a")).await;
        let mut writer = hub.clone();
        let replace = async {
            let a = summary("a", "lab1", BuildStatus::Pass, writer.now());
            conclude(&mut writer, &key, &a).await.unwrap();
            let c = admit(&mut writer, &me("c", "lab1"), &id, &policy, None, || false)
                .await
                .unwrap();
            assert_eq!(c, Some(Outcome::Run(Some(key.clone()))));
            let c = summary("c", "lab1", BuildStatus::Fail, writer.now());
            conclude(&mut writer, &key, &c).await.unwrap();
        };
        let attached = supplied.then(|| "a".to_string());
        let claim = admit(&mut hub, &repeat, &id, &policy, attached, || false);
        let outcome = if supplied {
            // The queue already attached B to A before the first claim read.
            replace.await;
            claim.await
        } else {
            // Poll B first so it follows A, then replace A before B wakes.
            let (answer, ()) = tokio::join!(biased; claim, replace);
            assert_eq!(*hub.followed.borrow(), ["a"]);
            answer
        };
        assert_eq!(outcome.unwrap(), Some(Outcome::Run(Some(key))));
    }
}

#[test]
fn unchanged_nightlies_and_releases_cannot_attach_to_a_previous_pass() {
    use hgl_ai_proto::build::Trigger;
    let mut j = job("a");
    j.issue = 0;
    j.recipe_rev = Some(5);
    for trigger in [Trigger::Nightly, Trigger::ReleaseTag] {
        j.worktree_trigger = Some(trigger);
        assert!(Identity::of(&j, 5, &["test"], &facts()).is_none());
    }
}

#[test]
fn an_explicit_trigger_is_part_of_the_snapshot_identity() {
    use hgl_ai_proto::build::Trigger;
    let mut j = job("a");
    j.worktree = true;
    let pr = ident(&j);
    j.worktree_trigger = Some(Trigger::Full);
    let main = ident(&j);
    assert_ne!(pr, main);
    j.issue = 0;
    assert_eq!(main, ident(&j));
    j.worktree_trigger = Some(Trigger::Nightly);
    assert_ne!(main, ident(&j));
}

#[test]
fn naming_every_step_bypasses_base_path_selection() {
    let mut j = job("a");
    j.base = Some(BASE.into());
    let filtered = ident(&j);
    j.steps = Some(vec!["fmt".into(), "test".into()]);
    assert_ne!(filtered, ident(&j));
}

#[tokio::test(start_paused = true)]
async fn a_recent_pass_answers_until_the_window_closes() {
    let mut hub = Fake::new();
    let j = job("a");
    let key = ident(&j).key();
    run(&mut hub, "a", "lab1", &j).await;
    let s = summary("a", "lab1", BuildStatus::Pass, hub.now());
    conclude(&mut hub, &key, &s).await.unwrap();
    // Just inside four hours from its end.
    tokio::time::advance(Duration::from_secs(4 * 3600 - 1)).await;
    match run(&mut hub, "b", "lab2", &job("b")).await {
        Outcome::Answer(s, ReuseKind::Pass) => assert_eq!(s.id, "a"),
        other => panic!("{other:?}"),
    }
    // At four hours, one new run.
    tokio::time::advance(Duration::from_secs(1)).await;
    assert_eq!(
        run(&mut hub, "c", "lab2", &job("c")).await,
        Outcome::Run(Some(key.clone()))
    );
    assert_eq!(hub.record(&key).unwrap().leader, "c");
    // Attach-only policy: no pass reuse at all.
    let mut hub = Fake::new();
    run(&mut hub, "a", "lab1", &j).await;
    conclude(
        &mut hub.clone(),
        &key,
        &summary("a", "lab1", BuildStatus::Pass, hub.now()),
    )
    .await
    .unwrap();
    let attach_only = Policy {
        reuse_pass: None,
        ..POLICY
    };
    let out = admit(
        &mut hub,
        &me("b", "lab2"),
        &ident(&j),
        &attach_only,
        None,
        || false,
    )
    .await
    .unwrap();
    assert_eq!(out, Some(Outcome::Run(Some(key))));
}

/// A failure, a build that did not run, and a later failure over an earlier pass never
/// answer a new job.
#[tokio::test(start_paused = true)]
async fn only_a_pass_answers_a_new_job() {
    for status in [BuildStatus::Fail, BuildStatus::NotRun, BuildStatus::Stopped] {
        let mut hub = Fake::new();
        let j = job("a");
        let key = ident(&j).key();
        run(&mut hub, "a", "lab1", &j).await;
        conclude(
            &mut hub.clone(),
            &key,
            &summary("a", "lab1", status, hub.now()),
        )
        .await
        .unwrap();
        assert_eq!(
            run(&mut hub, "b", "lab2", &job("b")).await,
            Outcome::Run(Some(key.clone())),
            "{status:?}"
        );
    }
    // Pass, then the identity runs again (window closed) and fails: the failure is the
    // record, and the older pass answers nothing.
    let mut hub = Fake::new();
    let j = job("a");
    let key = ident(&j).key();
    run(&mut hub, "a", "lab1", &j).await;
    conclude(
        &mut hub.clone(),
        &key,
        &summary("a", "lab1", BuildStatus::Pass, hub.now()),
    )
    .await
    .unwrap();
    tokio::time::advance(Duration::from_secs(4 * 3600)).await;
    run(&mut hub, "b", "lab1", &job("b")).await;
    conclude(
        &mut hub.clone(),
        &key,
        &summary("b", "lab1", BuildStatus::Fail, hub.now()),
    )
    .await
    .unwrap();
    // A delayed end of the superseded leader changes nothing.
    conclude(
        &mut hub.clone(),
        &key,
        &summary("a", "lab1", BuildStatus::Pass, hub.now()),
    )
    .await
    .unwrap();
    assert_eq!(
        hub.record(&key).unwrap().ended.unwrap().status,
        BuildStatus::Fail
    );
    assert_eq!(
        run(&mut hub, "c", "lab1", &job("c")).await,
        Outcome::Run(Some(key))
    );
}

/// A follower whose leader ends without a verdict runs the build itself.
#[tokio::test(start_paused = true)]
async fn a_follower_runs_when_its_leader_did_not_judge() {
    let hub = Fake::new();
    let j = job("a");
    let key = ident(&j).key();
    run(&mut hub.clone(), "a", "lab1", &j).await;
    let follower = {
        let mut hub = hub.clone();
        async move { run(&mut hub, "b", "lab2", &job("b")).await }
    };
    let ended = {
        let mut hub = hub.clone();
        let key = key.clone();
        async move {
            tokio::time::sleep(Duration::from_secs(60)).await;
            let s = summary("a", "lab1", BuildStatus::NotRun, hub.now());
            conclude(&mut hub, &key, &s).await.unwrap();
        }
    };
    let (out, ()) = tokio::join!(follower, ended);
    assert_eq!(out, Outcome::Run(Some(key.clone())));
    assert_eq!(hub.record(&key).unwrap().leader, "b");
}

/// A leader whose builder left the hub, or whose time ran out, is replaced once.
#[tokio::test(start_paused = true)]
async fn a_gone_leader_is_taken_over() {
    let hub = Fake::new();
    let j = job("a");
    let key = ident(&j).key();
    run(&mut hub.clone(), "a", "lab1", &j).await;
    hub.world.borrow_mut().live.remove("lab1");
    let racers: Vec<_> = ["b", "c"]
        .into_iter()
        .map(|id| {
            let mut hub = hub.clone();
            async move { run(&mut hub, id, "lab2", &job(id)).await }
        })
        .collect();
    let at = tokio::time::Instant::now();
    let outs = futures::future::join_all(racers);
    let ended = {
        let mut hub = hub.clone();
        let key = key.clone();
        async move {
            // The new leader's end answers the job that lost the race.
            loop {
                tokio::time::sleep(Duration::from_secs(1)).await;
                if let Some(a) = hub.record(&key)
                    && a.leader != "a"
                {
                    let s = summary(&a.leader, "lab2", BuildStatus::Pass, hub.now());
                    conclude(&mut hub, &key, &s).await.unwrap();
                    return a.leader;
                }
            }
        }
    };
    let (outs, winner) = tokio::join!(outs, ended);
    assert!(at.elapsed() >= FOLLOW_POLL * ABSENT_READS);
    let ran: Vec<_> = outs
        .iter()
        .filter(|o| matches!(o, Outcome::Run(Some(_))))
        .collect();
    assert_eq!(ran.len(), 1, "{outs:?}");
    assert!(
        outs.iter()
            .any(|o| matches!(o, Outcome::Answer(s, _) if s.id == winner))
    );

    // A live builder past the leader's `until`.
    let mut hub = Fake::new();
    let short = Me {
        budget: Duration::from_secs(120),
        ..me("a", "lab1")
    };
    admit(&mut hub, &short, &ident(&j), &POLICY, None, || false)
        .await
        .unwrap();
    let at = tokio::time::Instant::now();
    assert_eq!(
        run(&mut hub, "b", "lab2", &job("b")).await,
        Outcome::Run(Some(key))
    );
    assert!(at.elapsed() >= Duration::from_secs(120));
}

/// A redelivered leader (a restart, a handover, a lost reply) leads its record again.
#[tokio::test(start_paused = true)]
async fn a_redelivered_leader_keeps_its_record() {
    let mut hub = Fake::new();
    let j = job("a");
    let key = ident(&j).key();
    hub.world.borrow_mut().lose_replies = 1;
    let lost = admit(
        &mut hub,
        &me("a", "lab1"),
        &ident(&j),
        &POLICY,
        None,
        || false,
    )
    .await;
    assert!(lost.is_err(), "the lost reply is an error: the job retries");
    // The record was written: the redelivery finds itself the leader.
    assert_eq!(
        run(&mut hub, "a", "lab2", &j).await,
        Outcome::Run(Some(key.clone()))
    );
    assert_eq!(hub.record(&key).unwrap().label, "lab2");
}

#[tokio::test(start_paused = true)]
async fn a_cancelled_follower_returns_its_job() {
    let mut hub = Fake::new();
    let j = job("a");
    run(&mut hub, "a", "lab1", &j).await;
    let stop = std::cell::Cell::new(false);
    let (mut other, b, id) = (hub.clone(), me("b", "lab2"), ident(&j));
    let follow = admit(&mut other, &b, &id, &POLICY, None, || stop.get());
    let cancel = async {
        tokio::time::sleep(Duration::from_secs(30)).await;
        stop.set(true);
    };
    let (out, ()) = tokio::join!(follow, cancel);
    assert_eq!(out.unwrap(), None);
}

#[test]
fn the_identity_holds_what_the_result_depends_on() {
    let j = job("a");
    let base = ident(&j);
    // Who asked, under which id and issue, does not divide identical work.
    let mut same = job("zzz");
    same.requester = "w9".into();
    same.issue = 42;
    same.notify = Some(Seat::new("w9").unwrap());
    assert_eq!(ident(&same), base);
    // Each input that can change the result does.
    let differs: [fn(&mut BuildJob); 7] = [
        |j| j.head = "4".repeat(40),
        |j| j.base = Some(BASE.into()),
        |j| j.repo = "other".into(),
        |j| j.issue = 0,
        |j| j.keep_going = true,
        |j| j.cold = true,
        |j| j.worktree = true,
    ];
    for f in differs {
        let mut k = job("a");
        f(&mut k);
        assert_ne!(ident(&k), base, "{k:?}");
    }
    assert_ne!(
        Identity::of(&j, 6, &["fmt", "test"], &facts()),
        Some(base.clone())
    );
    assert_ne!(Identity::of(&j, 5, &["fmt"], &facts()), Some(base.clone()));
    for f in [
        |l: &mut LaneFacts| l.platform = "macos".into(),
        |l: &mut LaneFacts| l.arch = "aarch64".into(),
        |l: &mut LaneFacts| l.executor = "ssh".into(),
        |l: &mut LaneFacts| l.image_digest = Some("sha256:x".into()),
        |l: &mut LaneFacts| {
            l.toolchains.insert("rustc".into(), "1.93.0".into());
        },
    ] {
        let mut l = facts();
        f(&mut l);
        assert_ne!(
            Identity::of(&j, 5, &["fmt", "test"], &l),
            Some(base.clone())
        );
    }
    // Not admitted: gate builds, a projected train base, a base that can move.
    for f in [
        |j: &mut BuildJob| j.verdict = Some("linux".into()),
        |j: &mut BuildJob| j.measurement = true,
        |j: &mut BuildJob| j.full = true,
        |j: &mut BuildJob| j.train_base = vec![BASE.into()],
        |j: &mut BuildJob| j.base = Some("main".into()),
    ] {
        let mut k = job("a");
        f(&mut k);
        assert_eq!(Identity::of(&k, 5, &["fmt", "test"], &facts()), None);
    }
}

#[test]
fn an_answer_carries_the_leaders_result_under_its_own_id() {
    let now = DateTime::parse_from_rfc3339("2026-12-11T10:00:00Z")
        .unwrap()
        .with_timezone(&Utc);
    let mut leader = summary("a", "lab1", BuildStatus::Fail, now);
    leader.errors_total = 3;
    leader.slot = Some(hgl_ai_proto::build::SlotUse::Warm);
    let mut own = summary("b", "lab2", BuildStatus::Running, now);
    own.requester = Some("w9".into());
    own.issue = Some(9);
    own.ended_at = None;
    own.started_at = utc_stamp(now - chrono::Duration::seconds(30));
    let s = answer(own, &leader, ReuseKind::Attached, now);
    assert_eq!((s.id.as_str(), s.host.as_str()), ("b", "lab2"));
    assert_eq!((s.requester.as_deref(), s.issue), (Some("w9"), Some(9)));
    assert_eq!((s.status, s.errors_total), (BuildStatus::Fail, 3));
    assert_eq!(s.wall_ms, 30_000, "its own time, not the leader's");
    assert_eq!(
        s.reused,
        Some(Reused {
            from: "a".into(),
            host: "lab1".into(),
            how: ReuseKind::Attached
        })
    );
}

/// r24 finding: the leader a job attached to ends (fail, or a pass under attach-only)
/// and a new job replaces the record before the follower reads it again. Its leader's
/// failure still answers it. Its leader's pass never does once the record moved on (r6
/// review 8637): the follower is admitted afresh and follows the new leader.
#[tokio::test(start_paused = true)]
async fn a_follower_keeps_its_leaders_result_when_the_record_moves_on() {
    for (status, policy) in [
        (BuildStatus::Fail, POLICY),
        (
            BuildStatus::Pass,
            Policy {
                reuse_pass: None,
                ..POLICY
            },
        ),
    ] {
        let hub = Fake::new();
        let j = job("a");
        let key = ident(&j).key();
        admit(
            &mut hub.clone(),
            &me("a", "lab1"),
            &ident(&j),
            &policy,
            None,
            || false,
        )
        .await
        .unwrap();
        let follower = {
            let (mut hub, id) = (hub.clone(), ident(&j));
            async move {
                admit(&mut hub, &me("b", "lab2"), &id, &policy, None, || false)
                    .await
                    .unwrap()
                    .unwrap()
            }
        };
        let others = {
            let (mut hub, key, id) = (hub.clone(), key.clone(), ident(&j));
            async move {
                // Inside the follower's poll: A ends and C takes the record.
                tokio::time::sleep(Duration::from_secs(1)).await;
                let a = summary("a", "lab1", status, hub.now());
                conclude(&mut hub, &key, &a).await.unwrap();
                let c = admit(&mut hub, &me("c", "lab1"), &id, &policy, None, || false)
                    .await
                    .unwrap();
                assert_eq!(c, Some(Outcome::Run(Some(key.clone()))));
                // C ends otherwise later.
                tokio::time::sleep(Duration::from_secs(30)).await;
                let other = if status == BuildStatus::Pass {
                    BuildStatus::Fail
                } else {
                    BuildStatus::Pass
                };
                let c = summary("c", "lab1", other, hub.now());
                conclude(&mut hub, &key, &c).await.unwrap();
            }
        };
        let (out, ()) = tokio::join!(follower, others);
        // A's fail; or, A having passed, C's later fail, never A's pass.
        let want = if status == BuildStatus::Fail {
            "a"
        } else {
            "c"
        };
        match out {
            Outcome::Answer(s, ReuseKind::Attached) => {
                assert_eq!((s.id.as_str(), s.status), (want, BuildStatus::Fail));
            }
            other => panic!("{status:?}: {other:?}"),
        }
        assert_eq!(hub.record(&key).unwrap().leader, "c");
    }
}

/// r24 finding: the sweep keeps a record whose leader may still run however old, and
/// removes only what no pass window can still use.
#[test]
fn the_sweep_keeps_what_a_window_or_a_running_leader_needs() {
    let now = DateTime::parse_from_rfc3339("2026-12-11T10:00:00Z")
        .unwrap()
        .with_timezone(&Utc);
    let keep = i64::try_from(ADMISSION_KEEP.as_secs()).unwrap();
    assert!(
        keep >= i64::from(hgl_ai_config::builder::MAX_REUSE_PASS_HOURS) * 3600 + 86_400,
        "a day beyond the longest pass window"
    );
    let (now_s, cutoff) = (now.timestamp(), now.timestamp() - keep);
    let old = cutoff - 1;
    let j = job("a");
    let leader = |until: DateTime<Utc>| {
        let mut a = lead(
            &ident(&j),
            &me("a", "lab1"),
            now - chrono::Duration::days(3),
        );
        a.until = utc_stamp(until);
        serde_json::to_vec(&a).unwrap()
    };
    // A long leader, still inside its time: kept.
    let running = leader(now + chrono::Duration::hours(1));
    assert!(!expired(&running, old, cutoff, now_s));
    // Past its time and old: removed. Young: kept.
    let gone = leader(now - chrono::Duration::hours(1));
    assert!(expired(&gone, old, cutoff, now_s));
    assert!(!expired(&gone, cutoff, cutoff, now_s));
    // An ended record or a leader's result: by age alone.
    let mut a = lead(&ident(&j), &me("a", "lab1"), now);
    a.ended = Some(Box::new(summary("a", "lab1", BuildStatus::Pass, now)));
    let ended = serde_json::to_vec(&a).unwrap();
    assert!(expired(&ended, old, cutoff, now_s));
    assert!(!expired(&ended, cutoff, cutoff, now_s));
    let result = serde_json::to_vec(&summary("a", "lab1", BuildStatus::Pass, now)).unwrap();
    assert!(expired(&result, old, cutoff, now_s));
    assert!(!expired(&result, cutoff, cutoff, now_s));
}

#[test]
fn the_pass_window_is_bounded_by_the_retention() {
    let mut b = hgl_ai_config::builder::Builder {
        reuse_pass_hours: hgl_ai_config::builder::MAX_REUSE_PASS_HOURS,
        ..Default::default()
    };
    assert!(hgl_ai_config::builder::validate(&b, "lab1").is_ok());
    b.reuse_pass_hours += 1;
    assert!(
        hgl_ai_config::builder::validate(&b, "lab1")
            .unwrap_err()
            .contains("reuse_pass_hours")
    );
    // Even unchecked, the builder never uses a longer window.
    assert_eq!(
        Policy::from_config(&b).reuse_pass,
        Some(Duration::from_secs(
            u64::from(hgl_ai_config::builder::MAX_REUSE_PASS_HOURS) * 3600
        ))
    );
}

/// r6 finding 1: B attaches to A; a read fails and B goes back to the inbox; A fails and
/// C replaces the record and passes. The redelivered B, restoring its attachment from
/// its job directory, answers with A's failure, never C's pass. A restored attachment
/// of another identity is ignored.
#[tokio::test(start_paused = true)]
async fn a_redelivered_follower_keeps_its_leader() {
    let dir = tempfile::tempdir().unwrap();
    let hub = Fake::new();
    let j = job("a");
    let key = ident(&j).key();
    run(&mut hub.clone(), "a", "lab1", &j).await;
    // First attempt: attaches (and records it), then the hub stops answering.
    let first = {
        let (mut hub, id, path) = (hub.clone(), ident(&j), dir.path().to_path_buf());
        async move {
            let mut saving = Saving {
                hub: &mut hub,
                dir: &path,
                key: id.key(),
            };
            admit(&mut saving, &me("b", "lab2"), &id, &POLICY, None, || false).await
        }
    };
    let fail = {
        let hub = hub.clone();
        async move {
            tokio::time::sleep(Duration::from_secs(1)).await;
            hub.world.borrow_mut().fail_reads = 1;
        }
    };
    let (first, ()) = tokio::join!(first, fail);
    assert!(first.is_err(), "the job returns to the inbox: {first:?}");
    // Meanwhile A fails and C leads and passes.
    let mut other = hub.clone();
    let a = summary("a", "lab1", BuildStatus::Fail, other.now());
    conclude(&mut other, &key, &a).await.unwrap();
    assert_eq!(
        run(&mut other, "c", "lab1", &job("c")).await,
        Outcome::Run(Some(key.clone()))
    );
    let c = summary("c", "lab1", BuildStatus::Pass, other.now());
    conclude(&mut other, &key, &c).await.unwrap();
    // The redelivery.
    let restored = restore_attached(dir.path(), &key);
    assert_eq!(restored.as_deref(), Some("a"));
    let again = admit(
        &mut hub.clone(),
        &me("b", "lab2"),
        &ident(&j),
        &POLICY,
        restored,
        || false,
    )
    .await
    .unwrap()
    .unwrap();
    match again {
        Outcome::Answer(s, ReuseKind::Attached) => {
            assert_eq!((s.id.as_str(), s.status), ("a", BuildStatus::Fail));
        }
        other => panic!("{other:?}"),
    }
    // Not restored, it would have taken C's pass: the attachment is what decides.
    let lost = admit(
        &mut hub.clone(),
        &me("b", "lab2"),
        &ident(&j),
        &POLICY,
        None,
        || false,
    )
    .await
    .unwrap()
    .unwrap();
    assert!(matches!(lost, Outcome::Answer(s, ReuseKind::Pass) if s.id == "c"));
    // Another identity (a new recipe revision) restores nothing.
    assert_eq!(restore_attached(dir.path(), &admission_key("other")), None);
}

/// The fake hub, recording attachments in a job directory as the builder does.
struct Saving<'a> {
    hub: &'a mut Fake,
    dir: &'a Path,
    key: String,
}

impl Hub for Saving<'_> {
    async fn read(&mut self, key: &str) -> Result<Option<(Admission, u64)>, StoreError> {
        self.hub.read(key).await
    }
    async fn write(&mut self, key: &str, a: &Admission, revision: u64) -> Result<bool, StoreError> {
        self.hub.write(key, a, revision).await
    }
    async fn result(&mut self, key: &str) -> Result<Option<Summary>, StoreError> {
        self.hub.result(key).await
    }
    async fn put_result(&mut self, key: &str, s: &Summary) -> Result<(), StoreError> {
        self.hub.put_result(key, s).await
    }
    async fn live(&mut self, label: &str) -> Result<bool, StoreError> {
        self.hub.live(label).await
    }
    async fn owns(
        &mut self,
        leader: &str,
        label: &str,
        delivery: Option<u64>,
    ) -> Result<bool, StoreError> {
        self.hub.owns(leader, label, delivery).await
    }
    async fn following(&mut self, leader: &Admission) -> Renewal {
        save_attached(self.dir, &self.key, &leader.leader).unwrap();
        self.hub.following(leader).await
    }
    fn now(&self) -> DateTime<Utc> {
        self.hub.now()
    }
}

/// r6 finding 3: the record an execution led is bound to that execution. A retry clears
/// it before it is admitted again (with dedupe off it stays clear); a judged result
/// under another recipe revision ends no record; an unjudged end always frees it.
#[test]
fn a_saved_result_ends_only_the_record_its_execution_led() {
    let dir = tempfile::tempdir().unwrap();
    let now = DateTime::parse_from_rfc3339("2026-12-11T10:00:00Z")
        .unwrap()
        .with_timezone(&Utc);
    let at = |rev: u64, status: BuildStatus| {
        let mut s = summary("a", "lab1", status, now);
        s.recipe_rev = Some(rev);
        s
    };
    assert_eq!(bound_lead(dir.path(), &at(5, BuildStatus::Pass)), None);
    save_lead(dir.path(), "completion.admit.r5", 5).unwrap();
    assert_eq!(
        bound_lead(dir.path(), &at(5, BuildStatus::Pass)).as_deref(),
        Some("completion.admit.r5")
    );
    // Requeued, then run again at revision 6: its pass is not revision 5's.
    assert_eq!(bound_lead(dir.path(), &at(6, BuildStatus::Pass)), None);
    assert_eq!(bound_lead(dir.path(), &at(6, BuildStatus::Fail)), None);
    // A refusal or a stop frees revision 5's followers.
    assert_eq!(
        bound_lead(dir.path(), &at(6, BuildStatus::NotRun)).as_deref(),
        Some("completion.admit.r5")
    );
    // A reused answer never ends a record.
    let mut answered = at(5, BuildStatus::Pass);
    answered.reused = Some(Reused {
        from: "x".into(),
        host: "lab1".into(),
        how: ReuseKind::Pass,
    });
    assert_eq!(bound_lead(dir.path(), &answered), None);
    // The next attempt (admission off by policy now) clears it: nothing is bound.
    begin_attempt(dir.path()).unwrap();
    assert_eq!(bound_lead(dir.path(), &at(5, BuildStatus::Pass)), None);
    begin_attempt(dir.path()).unwrap();
}

/// hgl-ai#1662 slice 1 (architect's call on #1710): every identity is its lane's. Two
/// lanes alike in everything recorded, down to a needed tool known only as "on PATH",
/// never share; a lane without the SDK a step needs never takes another's pass; on one
/// lane the identity is one.
#[test]
fn every_identity_stays_on_its_lane() {
    let j = job("a");
    let lane = |label: &str, sdks: &[(&str, &str)]| {
        let mut l = LaneFacts {
            label: label.into(),
            sdks: sdks
                .iter()
                .map(|(n, p)| (n.to_string(), p.to_string()))
                .collect(),
            ..facts()
        };
        // The value a lane's probe records for a recipe tool it found on PATH.
        l.toolchains.insert("ninja".into(), "on PATH".into());
        l
    };
    let of = |l: &LaneFacts| Identity::of(&j, 5, &["test"], l).unwrap();
    assert_ne!(of(&lane("lab1", &[])), of(&lane("lab2", &[])));
    assert_eq!(of(&lane("lab1", &[])), of(&lane("lab1", &[])));
    let sdk = [("hgraph-sdks", "/opt/sdks")];
    let mut changed = lane("lab1", &sdk);
    changed.sdk_commits.insert("1.2.3".into(), "a".repeat(40));
    let before = of(&changed);
    changed.sdk_commits.insert("1.2.3".into(), "b".repeat(40));
    assert_ne!(before, of(&changed));
    assert_ne!(of(&lane("lab1", &sdk)), of(&lane("lab2", &[])));
    assert_ne!(of(&lane("lab1", &sdk)), of(&lane("lab2", &sdk)));
    // A remote lane that does not know its architecture is its own lane too.
    let remote = |label: &str| LaneFacts {
        arch: String::new(),
        ..lane(label, &[])
    };
    assert_ne!(of(&remote("mac1")), of(&remote("mac2")));
    assert_eq!(of(&remote("mac1")), of(&remote("mac1")));
}

/// r6 (reviews on 80831a20 and f354f441): attach-only. B attaches to A and goes back to
/// the inbox; A passes; another job then takes the record. The redelivered B, restoring
/// A, never answers with A's pass, whatever followed: C failed (B runs); C still running
/// (B follows C and takes C's result); C failed and D running (B follows D).
#[tokio::test(start_paused = true)]
async fn a_restored_leaders_pass_never_answers_once_the_record_moved_on() {
    let attach_only = Policy {
        reuse_pass: None,
        ..POLICY
    };
    #[derive(Clone, Copy, Debug, PartialEq)]
    enum After {
        CFailed,
        CRunning,
        DRunningAfterCFailed,
    }
    for after in [After::CFailed, After::CRunning, After::DRunningAfterCFailed] {
        let hub = Fake::new();
        let j = job("a");
        let key = ident(&j).key();
        let id = ident(&j);
        let lead_as = |hub: &Fake, who: &'static str| {
            let (mut hub, id) = (hub.clone(), ident(&j));
            async move {
                admit(&mut hub, &me(who, "lab1"), &id, &attach_only, None, || {
                    false
                })
                .await
                .unwrap()
            }
        };
        assert_eq!(
            lead_as(&hub, "a").await,
            Some(Outcome::Run(Some(key.clone())))
        );
        // B attaches, then a read fails: back to the inbox, its leader kept on disk.
        let dir = tempfile::tempdir().unwrap();
        let first = {
            let (mut hub, id, path) = (hub.clone(), ident(&j), dir.path().to_path_buf());
            async move {
                let mut saving = Saving {
                    hub: &mut hub,
                    dir: &path,
                    key: id.key(),
                };
                admit(
                    &mut saving,
                    &me("b", "lab1"),
                    &id,
                    &attach_only,
                    None,
                    || false,
                )
                .await
            }
        };
        let fail = {
            let hub = hub.clone();
            async move {
                tokio::time::sleep(Duration::from_secs(1)).await;
                hub.world.borrow_mut().fail_reads = 1;
            }
        };
        let (first, ()) = tokio::join!(first, fail);
        assert!(first.is_err());
        // A passes; C leads (attach-only: no pass reuse); then, by case, C fails and D
        // leads.
        let mut other = hub.clone();
        let end = |other: &mut Fake, who: &str, status| summary(who, "lab1", status, other.now());
        let a = end(&mut other, "a", BuildStatus::Pass);
        conclude(&mut other, &key, &a).await.unwrap();
        assert_eq!(
            lead_as(&hub, "c").await,
            Some(Outcome::Run(Some(key.clone())))
        );
        if after != After::CRunning {
            let c = end(&mut other, "c", BuildStatus::Fail);
            conclude(&mut other, &key, &c).await.unwrap();
        }
        if after == After::DRunningAfterCFailed {
            assert_eq!(
                lead_as(&hub, "d").await,
                Some(Outcome::Run(Some(key.clone())))
            );
        }
        let restored = restore_attached(dir.path(), &key);
        assert_eq!(restored.as_deref(), Some("a"));
        // The redelivery; the running leader, if any, ends 30 s later with a pass.
        let again = {
            let mut hub = hub.clone();
            async move {
                admit(
                    &mut hub,
                    &me("b", "lab1"),
                    &id,
                    &attach_only,
                    restored,
                    || false,
                )
                .await
                .unwrap()
                .unwrap()
            }
        };
        let running = match after {
            After::CFailed => None,
            After::CRunning => Some("c"),
            After::DRunningAfterCFailed => Some("d"),
        };
        let ender = {
            let (mut hub, key) = (hub.clone(), key.clone());
            async move {
                if let Some(who) = running {
                    tokio::time::sleep(Duration::from_secs(30)).await;
                    let s = summary(who, "lab1", BuildStatus::Pass, hub.now());
                    conclude(&mut hub, &key, &s).await.unwrap();
                }
            }
        };
        let (again, ()) = tokio::join!(again, ender);
        match (after, &again) {
            (After::CFailed, Outcome::Run(Some(k))) => {
                assert_eq!(k, &key);
                assert_eq!(hub.record(&key).unwrap().leader, "b");
            }
            (_, Outcome::Answer(s, ReuseKind::Attached)) if running == Some(s.id.as_str()) => {}
            _ => panic!("{after:?}: {again:?}"),
        }
    }
}

#[tokio::test(start_paused = true)]
async fn restart_after_either_leader_write_concludes_one_admission() {
    for after_record in [false, true] {
        let mut hub = Fake::new();
        let job = job("leader");
        let key = ident(&job).key();
        assert_eq!(
            run(&mut hub, "leader", "lab1", &job).await,
            Outcome::Run(Some(key.clone()))
        );
        let result = summary("leader", "lab1", BuildStatus::Pass, hub.now());
        hub.world.borrow_mut().lose_result_reply = !after_record;
        hub.world.borrow_mut().lose_replies = u32::from(after_record);
        assert!(conclude(&mut hub, &key, &result).await.is_err());
        assert_eq!(hub.world.borrow().results.len(), 1);
        assert_eq!(hub.record(&key).unwrap().ended.is_some(), after_record);
        conclude(&mut hub, &key, &result).await.unwrap();
        assert_eq!(hub.world.borrow().writes, 2);
        assert_eq!(hub.world.borrow().results.len(), 1);
        assert_eq!(
            hub.record(&key).unwrap().ended.as_deref(),
            Some(&crate::summary::bounded(&result))
        );
    }
}
