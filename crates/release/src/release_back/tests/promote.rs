//! Scripted acceptance for slice 4b (§12.6, FORGE-9, FORGE-11's release replies; #836).
//!
//! Most cases need local bare Git repositories. Credential selection runs in process.

use std::collections::BTreeMap;
#[cfg(feature = "integration-tests")]
use std::process::Command;
use std::sync::Mutex;
#[cfg(feature = "integration-tests")]
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};

#[cfg(feature = "integration-tests")]
use chrono::{DateTime, Duration as ChronoDuration, Utc};
#[cfg(feature = "integration-tests")]
use hgl_ai_config::{CommitIdentity, ReleaseCheck};

#[cfg(feature = "integration-tests")]
use super::super::checks::{JobResult, WorkflowRun, candidate_branch};
#[cfg(feature = "integration-tests")]
use super::super::git::{GitEndpoint, RELEASE_EPOCH_REF};
use super::super::port::BoxFuture;
use super::super::promote::ReleaseAlerts;
#[cfg(feature = "integration-tests")]
use super::super::promote::{PassOpts, PassOutcome, fork_release_ref, release_pass};
#[cfg(feature = "integration-tests")]
use super::super::public::{ItemState, PublicComment, ReleasePublicPort};
#[cfg(feature = "integration-tests")]
use super::super::replies::marker;
#[cfg(feature = "integration-tests")]
use super::super::store::{
    BumpBinding, IntakeRecord, MemoryReleaseStore, ReleaseLease, ReleaseStore,
};
#[cfg(feature = "integration-tests")]
use super::super::version::VersionRecord;
#[cfg(feature = "integration-tests")]
use super::super::{AttemptState, History, PrepareOpts, ReleaseBackRecord};
use super::test_identity;
#[cfg(feature = "integration-tests")]
use super::{GitFixture, ScriptedPort, fixed_time, run_git, seed_cutover_baseline};
use crate::Error;
use crate::Result;

/// Slice 4c: FORGE-17 and FORGE-12 on the hub, over this module's harness.
mod version;

const REPLY_AUTHOR: &str = "release-app[bot]";
#[cfg(feature = "integration-tests")]
const PUBLIC_ISSUE: u64 = 501;

/// Scripted public API: workflow runs at a commit, comments, and item state.
#[cfg(feature = "integration-tests")]
#[derive(Default)]
struct ScriptedPublic {
    runs: Mutex<Vec<WorkflowRun>>,
    during_runs: Mutex<Option<Box<dyn FnOnce() + Send>>>,
    comments: Mutex<BTreeMap<u64, Vec<PublicComment>>>,
    /// Posts held in flight: (item, body, the time the request was sent).
    held: Mutex<Vec<(u64, String, String)>>,
    hold_next: AtomicUsize,
    next_id: AtomicU64,
    now: Mutex<Option<DateTime<Utc>>>,
    closed: Mutex<BTreeMap<u64, String>>,
    unsupported: AtomicBool,
    posts: AtomicUsize,
}

#[cfg(feature = "integration-tests")]
impl ScriptedPublic {
    fn set_now(&self, t: DateTime<Utc>) {
        *self.now.lock().unwrap() = Some(t);
    }

    fn add_comment(&self, number: u64, author: &str, body: &str, at: &str) -> u64 {
        let id = self.next_id.fetch_add(1, Ordering::SeqCst) + 1;
        self.comments
            .lock()
            .unwrap()
            .entry(number)
            .or_default()
            .push(PublicComment {
                id,
                author: author.into(),
                created_at: at.into(),
                body: body.into(),
            });
        id
    }

    /// Let held posts arrive, each with the time its request was sent.
    fn deliver_held(&self) {
        let held = std::mem::take(&mut *self.held.lock().unwrap());
        for (n, body, at) in held {
            self.add_comment(n, REPLY_AUTHOR, &body, &at);
        }
    }

    fn marked(&self, number: u64) -> Vec<PublicComment> {
        let mark = marker("alpha", number, "released");
        self.comments
            .lock()
            .unwrap()
            .get(&number)
            .map(|v| {
                v.iter()
                    .filter(|c| c.author == REPLY_AUTHOR && c.body.contains(&mark))
                    .cloned()
                    .collect()
            })
            .unwrap_or_default()
    }

    fn green(&self, attempt: &str, r: &str) {
        self.add_run(
            ".github/workflows/ci.yml",
            "push",
            &candidate_branch(attempt),
            r,
            "success",
        );
    }

    fn rerun(&self, conclusion: Option<&str>) {
        let mut runs = self.runs.lock().unwrap();
        let mut run = runs.last().unwrap().clone();
        run.id += 1;
        let job = &mut run.jobs[0];
        job.status = if conclusion.is_some() {
            "completed"
        } else {
            "in_progress"
        }
        .into();
        job.conclusion = conclusion.map(str::to_owned);
        runs.push(run);
    }

    fn add_run(&self, path: &str, event: &str, branch: &str, sha: &str, conclusion: &str) {
        let mut runs = self.runs.lock().unwrap();
        let id = runs.len() as u64 + 1;
        runs.push(WorkflowRun {
            id,
            workflow_path: path.into(),
            event: event.into(),
            head_branch: branch.into(),
            head_sha: sha.into(),
            jobs: vec![JobResult {
                name: "test".into(),
                status: "completed".into(),
                conclusion: Some(conclusion.into()),
            }],
        });
    }
}

#[cfg(feature = "integration-tests")]
impl ReleasePublicPort for ScriptedPublic {
    fn runs_at<'a>(
        &'a self,
        _repo: &'a str,
        commit: &'a str,
    ) -> BoxFuture<'a, Result<Vec<WorkflowRun>>> {
        Box::pin(async move {
            if let Some(arrive) = self.during_runs.lock().unwrap().take() {
                arrive();
            }
            if self.unsupported.load(Ordering::SeqCst) {
                return Err(Error::Unsupported("cannot satisfy: scripted".into()));
            }
            Ok(self
                .runs
                .lock()
                .unwrap()
                .iter()
                .filter(|r| r.head_sha == commit)
                .cloned()
                .collect())
        })
    }

    fn comments<'a>(
        &'a self,
        _repo: &'a str,
        number: u64,
    ) -> BoxFuture<'a, Result<Vec<PublicComment>>> {
        Box::pin(async move {
            Ok(self
                .comments
                .lock()
                .unwrap()
                .get(&number)
                .cloned()
                .unwrap_or_default())
        })
    }

    fn post_comment<'a>(
        &'a self,
        _repo: &'a str,
        number: u64,
        body: &'a str,
    ) -> BoxFuture<'a, Result<()>> {
        Box::pin(async move {
            self.posts.fetch_add(1, Ordering::SeqCst);
            let at = self.now.lock().unwrap().expect("scripted now").to_rfc3339();
            if self
                .hold_next
                .try_update(Ordering::SeqCst, Ordering::SeqCst, |n| n.checked_sub(1))
                .is_ok()
            {
                self.held
                    .lock()
                    .unwrap()
                    .push((number, body.to_string(), at));
                return Err(crate::invalid("scripted: request timed out"));
            }
            self.add_comment(number, REPLY_AUTHOR, body, &at);
            Ok(())
        })
    }

    fn delete_comment<'a>(&'a self, _repo: &'a str, id: u64) -> BoxFuture<'a, Result<()>> {
        Box::pin(async move {
            for list in self.comments.lock().unwrap().values_mut() {
                list.retain(|c| c.id != id);
            }
            Ok(())
        })
    }

    fn item_state<'a>(&'a self, _repo: &'a str, number: u64) -> BoxFuture<'a, Result<ItemState>> {
        Box::pin(async move {
            let closed = self.closed.lock().unwrap().get(&number).cloned();
            Ok(ItemState {
                open: closed.is_none(),
                closed_at: closed,
            })
        })
    }
}

/// Alerts as the hub keeps them: one per message id (deliveries counted separately).
#[derive(Default)]
struct Alerts {
    sent: Mutex<Vec<(String, String)>>,
    #[cfg(feature = "integration-tests")]
    during_alert: Mutex<Option<Box<dyn FnOnce() + Send>>>,
}

impl Alerts {
    /// Distinct alerts the controller sees.
    fn count(&self) -> usize {
        let ids: std::collections::BTreeSet<String> = self
            .sent
            .lock()
            .unwrap()
            .iter()
            .map(|(id, _)| id.clone())
            .collect();
        ids.len()
    }

    fn deliveries(&self) -> usize {
        self.sent.lock().unwrap().len()
    }
}

impl ReleaseAlerts for Alerts {
    fn alert<'a>(
        &'a self,
        _repo: &'a str,
        id: &'a str,
        body: &'a str,
    ) -> BoxFuture<'a, Result<()>> {
        self.sent
            .lock()
            .unwrap()
            .push((id.to_string(), body.to_string()));
        #[cfg(feature = "integration-tests")]
        if let Some(arrive) = self.during_alert.lock().unwrap().take() {
            arrive();
        }
        Box::pin(async { Ok(()) })
    }

    /// The fixture keeps evidence for a day (the hub keeps notes for 14).
    fn evidence_window(&self) -> std::time::Duration {
        std::time::Duration::from_secs(24 * 60 * 60)
    }
}

/// A store that stops the process at one write: before it lands, or just after (PC-10).
#[cfg(feature = "integration-tests")]
#[derive(Default)]
struct CrashStore {
    inner: MemoryReleaseStore,
    writes: AtomicUsize,
    /// Crash at this write number (1-based); 0 never crashes.
    crash_at: AtomicUsize,
    /// Whether the crashing write lands before the stop.
    after: AtomicBool,
    /// A successor takes the lease over right before this write number (1-based; 0 never).
    take_over_at: AtomicUsize,
    version_writes: AtomicUsize,
    version_crash_at: AtomicUsize,
}

#[cfg(feature = "integration-tests")]
impl CrashStore {
    fn arm(&self, at: usize, after: bool) {
        self.writes.store(0, Ordering::SeqCst);
        self.crash_at.store(at, Ordering::SeqCst);
        self.after.store(after, Ordering::SeqCst);
    }
}

#[cfg(feature = "integration-tests")]
impl ReleaseStore for CrashStore {
    fn load_record<'a>(
        &'a self,
        repo: &'a str,
    ) -> BoxFuture<'a, Result<Option<(ReleaseBackRecord, u64)>>> {
        self.inner.load_record(repo)
    }

    fn save_record<'a>(
        &'a self,
        repo: &'a str,
        record: &'a ReleaseBackRecord,
        expected_revision: u64,
    ) -> BoxFuture<'a, Result<u64>> {
        Box::pin(async move {
            let n = self.writes.fetch_add(1, Ordering::SeqCst) + 1;
            if n == self.crash_at.load(Ordering::SeqCst) {
                self.crash_at.store(0, Ordering::SeqCst);
                if self.after.load(Ordering::SeqCst) {
                    self.inner
                        .save_record(repo, record, expected_revision)
                        .await?;
                }
                return Err(crate::invalid("scripted crash"));
            }
            self.inner
                .save_record(repo, record, expected_revision)
                .await
        })
    }

    fn save_record_fenced<'a>(
        &'a self,
        repo: &'a str,
        record: &'a ReleaseBackRecord,
        expected_revision: u64,
        lease: &'a ReleaseLease,
    ) -> BoxFuture<'a, Result<u64>> {
        Box::pin(async move {
            let n = self.writes.fetch_add(1, Ordering::SeqCst) + 1;
            if n == self.take_over_at.load(Ordering::SeqCst) {
                self.take_over_at.store(0, Ordering::SeqCst);
                self.inner.transfer_lease(repo, "successor");
            }
            if n == self.crash_at.load(Ordering::SeqCst) {
                self.crash_at.store(0, Ordering::SeqCst);
                if self.after.load(Ordering::SeqCst) {
                    self.inner
                        .save_record_fenced(repo, record, expected_revision, lease)
                        .await?;
                }
                return Err(crate::invalid("scripted crash"));
            }
            self.inner
                .save_record_fenced(repo, record, expected_revision, lease)
                .await
        })
    }

    fn lease_clock(&self) -> Option<&super::super::store::VirtualLeaseClock> {
        self.inner.lease_clock()
    }

    fn acquire_release_lease<'a>(
        &'a self,
        repo: &'a str,
        holder: &'a str,
        fork_ep: Option<&'a GitEndpoint>,
    ) -> BoxFuture<'a, Result<ReleaseLease>> {
        self.inner.acquire_release_lease(repo, holder, fork_ep)
    }

    fn load_bump<'a>(&'a self, repo: &'a str) -> BoxFuture<'a, Result<Option<BumpBinding>>> {
        self.inner.load_bump(repo)
    }

    fn load_intake<'a>(&'a self, repo: &'a str) -> BoxFuture<'a, Result<Vec<IntakeRecord>>> {
        self.inner.load_intake(repo)
    }

    fn load_version<'a>(
        &'a self,
        repo: &'a str,
    ) -> BoxFuture<'a, Result<Option<(VersionRecord, u64)>>> {
        self.inner.load_version(repo)
    }

    fn save_version_fenced<'a>(
        &'a self,
        repo: &'a str,
        record: &'a VersionRecord,
        expected_revision: u64,
        lease: &'a ReleaseLease,
    ) -> BoxFuture<'a, Result<u64>> {
        self.inner
            .save_version_fenced(repo, record, expected_revision, lease)
    }

    /// Version writes crash at `version_crash_at`, before or (with `after`) after the write.
    fn save_version<'a>(
        &'a self,
        repo: &'a str,
        record: &'a VersionRecord,
        expected_revision: u64,
    ) -> BoxFuture<'a, Result<u64>> {
        Box::pin(async move {
            let n = self.version_writes.fetch_add(1, Ordering::SeqCst) + 1;
            if n == self.version_crash_at.load(Ordering::SeqCst) {
                self.version_crash_at.store(0, Ordering::SeqCst);
                if self.after.load(Ordering::SeqCst) {
                    self.inner
                        .save_version(repo, record, expected_revision)
                        .await?;
                }
                return Err(crate::invalid("scripted crash"));
            }
            self.inner
                .save_version(repo, record, expected_revision)
                .await
        })
    }
}

#[cfg(feature = "integration-tests")]
fn ref_of(fix: &GitFixture, full_ref: &str) -> Option<String> {
    let out = Command::new("git")
        .current_dir(&fix.bare)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", fix.bare.join("no-config"))
        .args(["rev-parse", "--verify", "--quiet", full_ref])
        .output()
        .unwrap();
    out.status
        .success()
        .then(|| String::from_utf8(out.stdout).unwrap().trim().to_string())
}

/// A released-back repository: fork and public bare repositories at a cut-over baseline P,
/// one fork change M that fixes a public issue taken in as forge issue 77.
#[cfg(feature = "integration-tests")]
struct Harness {
    builds: Mutex<crate::builds::Verdict>,
    fork: GitFixture,
    public: GitFixture,
    store: CrashStore,
    fork_port: ScriptedPort,
    public_port: ScriptedPort,
    api: ScriptedPublic,
    alerts: Alerts,
    identity: CommitIdentity,
    fleet: Vec<String>,
    pins: BTreeMap<String, BTreeMap<String, String>>,
    checks: Vec<ReleaseCheck>,
    p: String,
    m: String,
    now: Mutex<DateTime<Utc>>,
    history: Mutex<History>,
}

#[cfg(feature = "integration-tests")]
impl hgl_ai_bus::TickClock for Harness {
    fn now_secs(&self) -> i64 {
        self.now.lock().unwrap().timestamp()
    }
}

#[cfg(feature = "integration-tests")]
impl Harness {
    fn new() -> Self {
        let fork = GitFixture::new("alpha-fork");
        let public = GitFixture::new("alpha-public");
        fork.commit_file("file.txt", "base\n", "initial import");
        let store = CrashStore::default();
        let p = seed_cutover_baseline("alpha", &fork, &public, &store.inner);
        let (m, _) = fork.merge_feature(
            "feat-1",
            &[("file.txt", "one\n", "change 1")],
            "Merge pull request #1 from feat-1\n\nFixes #77",
        );
        store.inner.add_intake(IntakeRecord {
            origin: format!("gh:alpha#{PUBLIC_ISSUE}"),
            repo: "alpha".into(),
            public_number: PUBLIC_ISSUE,
            forge_number: Some(77),
            is_issue: true,
        });
        let h = Self {
            builds: Mutex::new(crate::builds::Verdict::Passed),
            fork_port: ScriptedPort::new([("alpha", fork.url())]),
            public_port: ScriptedPort::new([("alpha", public.url())]),
            fork,
            public,
            store,
            api: ScriptedPublic::default(),
            alerts: Alerts::default(),
            identity: test_identity(),
            fleet: vec!["alpha".into()],
            pins: BTreeMap::new(),
            checks: vec![ReleaseCheck {
                workflow: "ci.yml".into(),
                job: "test".into(),
            }],
            p,
            m,
            now: Mutex::new(fixed_time()),
            history: Mutex::new(History::Full),
        };
        h.api.set_now(fixed_time());
        h
    }

    fn advance(&self, minutes: i64) -> DateTime<Utc> {
        let mut now = self.now.lock().unwrap();
        *now += ChronoDuration::minutes(minutes);
        self.api.set_now(*now);
        *now
    }

    fn pass_opts<'a>(&'a self, holder: &'a str) -> PassOpts<'a> {
        let now = *self.now.lock().unwrap();
        PassOpts {
            builds: &self.builds,
            clock: self,
            expected: None,
            prepare: PrepareOpts {
                repo: "alpha",
                history: *self.history.lock().unwrap(),
                identity: &self.identity,
                now,
                branch: "main",
                fleet_repos: &self.fleet,
                wrapper: "",
                wrapper_pins: &[],
                repo_pins: &self.pins,
                known_owners: &[],
                legacy_archive: None,
            },
            checks: &self.checks,
            reply_author: Some(REPLY_AUTHOR),
            holder,
        }
    }

    async fn pass_as(&self, holder: &str) -> Result<PassOutcome> {
        release_pass(
            &self.fork_port,
            &self.public_port,
            &self.api,
            &self.store,
            &self.alerts,
            &self.pass_opts(holder),
        )
        .await
    }

    async fn pass(&self) -> Result<PassOutcome> {
        self.pass_as("release-test").await
    }

    async fn scheduled(
        &self,
        tick: super::super::schedule::ScheduledTick<'_>,
    ) -> Result<PassOutcome> {
        super::super::promote::pass_with_tick(
            &self.fork_port,
            &self.public_port,
            &self.api,
            &self.store,
            &self.alerts,
            &self.pass_opts("scheduled-release"),
            Some(tick),
        )
        .await
    }

    async fn record(&self) -> ReleaseBackRecord {
        self.store
            .load_record("alpha")
            .await
            .unwrap()
            .map(|(r, _)| r)
            .unwrap_or_default()
    }

    async fn attempt(&self) -> (String, String, AttemptState) {
        let a = self.record().await.attempt.expect("an attempt is stored");
        (a.id, a.release_commit.unwrap(), a.state)
    }

    async fn stop_after_promoting_saved(&self) -> (String, String) {
        self.pass().await.unwrap();
        let (id, r, _) = self.attempt().await;
        self.api.green(&id, &r);
        self.store.arm(1, true);
        let err = self.pass().await.unwrap_err();
        assert!(err.to_string().contains("scripted crash"), "{err}");
        assert_eq!(self.attempt().await.2, AttemptState::Promoting);
        assert_eq!(self.public_main(), self.p, "the update was not sent");
        (id, r)
    }

    async fn close_failed_promotion(&self) -> (String, String) {
        let (id, r) = self.stop_after_promoting_saved().await;
        self.api.rerun(Some("failure"));
        assert!(matches!(
            self.pass().await.unwrap(),
            PassOutcome::Failed { .. }
        ));
        (id, r)
    }

    fn move_main(&self, target: String) -> Box<dyn FnOnce() + Send> {
        let bare = self.public.bare.clone();
        let p = self.p.clone();
        Box::new(move || {
            run_git(&bare, &["update-ref", "refs/heads/main", &target, &p]);
        })
    }

    async fn assert_confirmed_once(&self, id: String, r: String, alerts: usize) {
        let out = self.pass().await.unwrap();
        assert_eq!(
            out,
            PassOutcome::Released {
                attempt: id.clone(),
                release_commit: r.clone(),
            }
        );
        assert_eq!(self.fork_public().as_deref(), Some(r.as_str()));
        assert_eq!(self.candidate(&id), None);
        assert!(matches!(
            self.pass().await.unwrap(),
            PassOutcome::Nothing(_) | PassOutcome::Waiting(_)
        ));
        let rec = self.record().await;
        assert_eq!(rec.confirmed.unwrap().release_commit, r);
        assert!(rec.failures.is_empty());
        assert_eq!(self.alerts.deliveries(), alerts);
        assert_eq!(self.api.posts.load(Ordering::SeqCst), 1);
    }

    fn public_main(&self) -> String {
        ref_of(&self.public, "refs/heads/main").unwrap()
    }

    fn fork_public(&self) -> Option<String> {
        ref_of(&self.fork, "refs/heads/public")
    }

    fn set_fork_public(&self, from: &str, to: &str) {
        run_git(
            &self.fork.bare,
            &["update-ref", "refs/heads/public", to, from],
        );
    }

    fn candidate(&self, attempt: &str) -> Option<String> {
        ref_of(
            &self.public,
            &format!("refs/heads/{}", candidate_branch(attempt)),
        )
    }

    /// `public` never names a commit the public `main` lacks.
    fn assert_public_contained(&self) {
        if let Some(fp) = self.fork_public() {
            assert!(
                self.public.is_ancestor(&fp, &self.public_main()),
                "fork public {fp} is not in public main"
            );
        }
    }
}

#[cfg(feature = "integration-tests")]
#[tokio::test]
async fn green_candidate_promotes_then_moves_public_and_replies_once() {
    let h = Harness::new();
    *h.builds.lock().unwrap() = crate::builds::Verdict::Pending("macos".into());

    // Steps 1 to 5: the attempt is stored, R kept on the fork, the candidate pushed.
    let out = h.pass().await.unwrap();
    assert!(matches!(out, PassOutcome::Waiting(_)), "{out:?}");
    let (id, r, state) = h.attempt().await;
    assert_eq!(state, AttemptState::Checking);
    assert_eq!(
        h.public_main(),
        h.p,
        "main moves only after the checks pass"
    );
    assert_eq!(h.fork_public().as_deref(), Some(h.p.as_str()));
    assert_eq!(
        ref_of(&h.fork, &fork_release_ref(&id)).as_deref(),
        Some(r.as_str())
    );
    assert_eq!(h.candidate(&id).as_deref(), Some(r.as_str()));
    let parents = run_git(&h.public.bare, &["log", "-1", "--format=%P", &r]);
    assert_eq!(parents, format!("{} {}", h.p, h.m));

    // Steps 6 and 7.
    h.api.green(&id, &r);
    assert!(matches!(h.pass().await.unwrap(), PassOutcome::Waiting(_)));
    assert_eq!(h.public_main(), h.p);
    *h.builds.lock().unwrap() = crate::builds::Verdict::Passed;
    h.advance(5);
    let out = h.pass().await.unwrap();
    assert_eq!(
        out,
        PassOutcome::Released {
            attempt: id.clone(),
            release_commit: r.clone()
        }
    );
    assert_eq!(h.public_main(), r);
    assert_eq!(h.fork_public().as_deref(), Some(r.as_str()));
    assert_eq!(h.candidate(&id), None, "the candidate is deleted");
    let rec = h.record().await;
    assert!(rec.attempt.is_none());
    let confirmed = rec.confirmed.unwrap();
    assert_eq!(
        (
            confirmed.release_commit.as_str(),
            confirmed.fork_commit.as_str()
        ),
        (r.as_str(), h.m.as_str())
    );
    assert_eq!(h.api.marked(PUBLIC_ISSUE).len(), 1, "one reply posted");
    assert_eq!(h.alerts.count(), 0);

    // Settled by a scan after the limit; scans continue while the item is open.
    h.advance(5);
    assert!(matches!(h.pass().await.unwrap(), PassOutcome::Nothing(_)));
    assert!(h.record().await.replies[0].settled);
    h.api
        .closed
        .lock()
        .unwrap()
        .insert(PUBLIC_ISSUE, h.advance(1).to_rfc3339());
    h.pass().await.unwrap();
    assert_eq!(
        h.record().await.replies.len(),
        1,
        "the final scan waits a day after the close"
    );
    h.advance(24 * 60 + 1);
    h.pass().await.unwrap();
    assert!(h.record().await.replies.is_empty(), "the final scan ran");
    assert_eq!(h.api.marked(PUBLIC_ISSUE).len(), 1);
    assert_eq!(h.api.posts.load(Ordering::SeqCst), 1);
}

#[cfg(feature = "integration-tests")]
#[tokio::test]
async fn absent_job_deadline_survives_preparation_and_restart_after_push() {
    for crash in [false, true] {
        let h = Harness::new();
        h.advance(120); // 12:00
        let opts = h.pass_opts("first");
        let pushed = h.advance(5);
        if crash {
            // Store prepared, checking and the push intent. Lose the observation of R.
            h.store.arm(4, false);
        }
        let out = release_pass(
            &h.fork_port,
            &h.public_port,
            &h.api,
            &h.store,
            &h.alerts,
            &opts,
        )
        .await;
        let (id, r, state) = h.attempt().await;
        assert_eq!(state, AttemptState::Checking);
        assert_eq!(h.candidate(&id), Some(r));
        let saved = h.record().await.attempt.unwrap();
        assert_eq!(saved.candidate_push_at, Some(pushed.to_rfc3339()));
        if crash {
            assert!(out.unwrap_err().to_string().contains("scripted crash"));
            assert!(saved.candidate_seen_at.is_none());
            h.advance(35); // 12:40
        } else {
            assert!(matches!(out.unwrap(), PassOutcome::Waiting(_)));
            h.advance(25); // 12:30
            assert!(matches!(h.pass().await.unwrap(), PassOutcome::Waiting(_)));
            assert_eq!(h.alerts.deliveries(), 0);
            h.advance(5); // 12:35
        }
        let out = h.pass_as("restart").await.unwrap();
        assert!(
            matches!(&out, PassOutcome::Failed { attempt, reason }
            if attempt == &id && reason.contains("test absent")),
            "{out:?}"
        );
        assert_eq!(h.candidate(&id), None);
        assert!(matches!(h.pass().await.unwrap(), PassOutcome::Waiting(_)));
        assert_eq!(h.public_main(), h.p);
        assert_eq!(h.alerts.deliveries(), 1);
    }
}

#[cfg(feature = "integration-tests")]
#[tokio::test]
async fn retry_after_an_unsent_intent_gives_the_new_push_its_full_window() {
    let h = Harness::new();
    h.store.arm(3, true); // Intent saved, create not sent.
    assert!(
        h.pass()
            .await
            .unwrap_err()
            .to_string()
            .contains("scripted crash")
    );
    let (id, r, _) = h.attempt().await;
    assert_eq!(h.candidate(&id), None);
    let sent = h.advance(40);
    assert!(matches!(h.pass().await.unwrap(), PassOutcome::Waiting(_)));
    assert_eq!(h.candidate(&id).as_ref(), Some(&r));
    assert_eq!(
        h.record().await.attempt.unwrap().candidate_push_at,
        Some(sent.to_rfc3339())
    );
    h.advance(29);
    h.api.green(&id, &r);
    assert!(matches!(
        h.pass().await.unwrap(),
        PassOutcome::Released { .. }
    ));
    assert_eq!(h.public_main(), r);
    assert_eq!(h.alerts.deliveries(), 0);
}

#[cfg(feature = "integration-tests")]
#[tokio::test]
async fn failed_skipped_and_absent_jobs_leave_main_unmoved_and_alert_once() {
    let h = Harness::new();
    let mut seen_r = Vec::new();
    for (round, conclusion) in ["failure", "skipped", "absent"].into_iter().enumerate() {
        let out = h.pass().await.unwrap();
        assert!(
            matches!(out, PassOutcome::Waiting(_)),
            "{conclusion}: {out:?}"
        );
        let (id, r, _) = h.attempt().await;
        assert!(!seen_r.contains(&r), "each attempt makes a new R");
        seen_r.push(r.clone());
        match conclusion {
            "absent" => {
                h.advance(29);
                assert!(matches!(h.pass().await.unwrap(), PassOutcome::Waiting(_)));
                h.advance(1);
            }
            c => h.api.add_run(
                ".github/workflows/ci.yml",
                "push",
                &candidate_branch(&id),
                &r,
                c,
            ),
        }
        let out = h.pass().await.unwrap();
        assert!(
            matches!(&out, PassOutcome::Failed { attempt, .. } if *attempt == id),
            "{conclusion}: {out:?}"
        );
        assert_eq!(h.public_main(), h.p, "{conclusion}: main unmoved");
        assert_eq!(h.fork_public().as_deref(), Some(h.p.as_str()));
        assert_eq!(
            h.candidate(&id),
            None,
            "{conclusion}: the failed candidate is deleted"
        );
        assert_eq!(h.alerts.count(), round + 1, "{conclusion}: one alert");
        assert!(h.record().await.attempt.is_none());
    }
    // The fourth attempt in a day waits, and the hold alerts once.
    assert!(matches!(h.pass().await.unwrap(), PassOutcome::Held(_)));
    assert!(matches!(h.pass().await.unwrap(), PassOutcome::Held(_)));
    assert_eq!(h.alerts.count(), 4);
    assert_eq!(h.public_main(), h.p);

    // A day later, a corrected candidate on the same P releases.
    h.advance(24 * 60);
    assert!(matches!(h.pass().await.unwrap(), PassOutcome::Waiting(_)));
    let (id, r, _) = h.attempt().await;
    assert_eq!(
        run_git(&h.public.bare, &["log", "-1", "--format=%P", &r]),
        format!("{} {}", h.p, h.m)
    );
    h.api.green(&id, &r);
    assert!(matches!(
        h.pass().await.unwrap(),
        PassOutcome::Released { .. }
    ));
    assert_eq!(h.public_main(), r);
    assert!(h.record().await.failures.is_empty() || h.record().await.failures.len() <= 3);
}

#[cfg(feature = "integration-tests")]
#[tokio::test]
async fn green_run_from_another_ref_or_same_named_job_of_another_workflow_does_not_release() {
    let h = Harness::new();
    h.pass().await.unwrap();
    let (id, r, _) = h.attempt().await;
    h.api
        .add_run(".github/workflows/ci.yml", "push", "main", &r, "success");
    h.api.add_run(
        ".github/workflows/lint.yml",
        "push",
        &candidate_branch(&id),
        &r,
        "success",
    );
    h.api.add_run(
        ".github/workflows/ci.yml",
        "workflow_dispatch",
        &candidate_branch(&id),
        &r,
        "success",
    );
    h.advance(10);
    assert!(matches!(h.pass().await.unwrap(), PassOutcome::Waiting(_)));
    assert_eq!(h.public_main(), h.p);
    h.advance(20);
    assert!(matches!(
        h.pass().await.unwrap(),
        PassOutcome::Failed { .. }
    ));
    assert_eq!(h.public_main(), h.p);
    assert_eq!(h.alerts.count(), 1);
}

#[cfg(feature = "integration-tests")]
#[tokio::test]
async fn promoting_retry_fails_once_when_a_newer_run_fails_the_stored_job() {
    let mut h = Harness::new();
    let (id, _) = h.stop_after_promoting_saved().await;
    h.checks.clear();
    h.api.rerun(Some("failure"));
    let out = h.pass().await.unwrap();
    assert_eq!(h.public_main(), h.p);
    assert_eq!(h.fork_public().as_deref(), Some(h.p.as_str()));
    assert!(
        matches!(&out, PassOutcome::Failed { attempt, reason }
            if *attempt == id && reason.contains("ci.yml:test failure")),
        "{out:?}"
    );
    let rec = h.record().await;
    assert!(rec.attempt.is_none());
    assert_eq!(rec.failures.len(), 1);
    assert_eq!(rec.failures[0].id, id);
    assert_eq!(h.candidate(&id), None);
    assert_eq!(h.alerts.deliveries(), 1);
}

#[cfg(feature = "integration-tests")]
#[tokio::test]
async fn promoting_restart_at_p_closes_the_saved_failure_without_retrying() {
    let h = Harness::new();
    let (id, _) = h.stop_after_promoting_saved().await;
    h.api.rerun(Some("failure"));
    h.store.arm(1, true);
    let err = h.pass().await.unwrap_err();
    assert!(err.to_string().contains("scripted crash"), "{err}");
    h.api.rerun(Some("success"));
    let out = h.pass().await.unwrap();
    assert!(matches!(out, PassOutcome::Failed { attempt, .. } if attempt == id));
    assert_eq!(h.public_main(), h.p);
    assert_eq!(h.alerts.deliveries(), 1);
    assert_eq!(h.candidate(&id), None);
}

#[cfg(feature = "integration-tests")]
#[tokio::test]
async fn promoting_recovers_an_update_arriving_during_a_red_rerun() {
    for restart in [false, true] {
        let h = Harness::new();
        let (id, r) = h.stop_after_promoting_saved().await;
        h.api.rerun(Some("failure"));
        *h.api.during_runs.lock().unwrap() = Some(h.move_main(r.clone()));
        if restart {
            h.store.arm(1, true); // Stop after saving the failed verdict, before reconciling main.
            let err = h.pass().await.unwrap_err();
            assert!(err.to_string().contains("scripted crash"), "{err}");
            assert_eq!(h.public_main(), r);
            assert_eq!(h.fork_public().as_deref(), Some(h.p.as_str()));
            let a = h.record().await.attempt.unwrap();
            assert_eq!(a.state, AttemptState::Promoting);
            assert!(a.failure.unwrap().contains("ci.yml:test failure"));
        }
        h.assert_confirmed_once(id, r, 0).await;
    }
}

#[cfg(feature = "integration-tests")]
#[tokio::test]
async fn promoting_recovers_arrival_during_alert_even_after_failed_closure() {
    for restart in [true, false] {
        let h = Harness::new();
        let (id, r) = h.stop_after_promoting_saved().await;
        h.api.rerun(Some("failure"));
        *h.alerts.during_alert.lock().unwrap() = Some(h.move_main(r.clone()));
        if restart {
            h.store.arm(4, true); // Verdict, alert owed, delivered, failed attempt closed.
            let err = h.pass().await.unwrap_err();
            assert!(err.to_string().contains("scripted crash"), "{err}");
            assert_eq!(h.public_main(), r);
            assert_eq!(h.fork_public().as_deref(), Some(h.p.as_str()));
            let rec = h.record().await;
            assert!(rec.attempt.is_none());
            assert_eq!(rec.failures[0].id, id);
            let saved = serde_json::to_vec(&rec).unwrap();
            h.store
                .inner
                .set_record("alpha", serde_json::from_slice(&saved).unwrap());
        }
        h.assert_confirmed_once(id, r, 1).await;
    }
}

#[cfg(feature = "integration-tests")]
#[tokio::test]
async fn promoting_late_recovery_binds_the_tick_before_closing() {
    use super::super::schedule::ScheduledTick;
    use hgl_ai_bus::ScriptedClock;

    let h = Harness::new();
    let (_, r) = h.close_failed_promotion().await;
    h.move_main(r.clone())();
    let now = h.advance(1);
    let clock = ScriptedClock::new(now.timestamp());
    let tick = ScheduledTick::scripted("recover", now, &clock);
    // Confirm, move public, delete candidate, queue replies, close. Stop before tick completion.
    h.store.arm(5, true);
    let err = h.scheduled(tick).await.unwrap_err();
    assert!(err.to_string().contains("scripted crash"), "{err}");
    let closed = h.record().await;
    assert!(closed.attempt.is_none());
    assert_eq!(closed.confirmed.unwrap().release_commit, r);

    let (tip, _) = h.fork.merge_feature(
        "feat-2",
        &[("next.txt", "later\n", "later change")],
        "Merge pull request #2 from feat-2",
    );
    let replay = h.scheduled(tick).await.unwrap();
    assert!(matches!(replay, PassOutcome::Nothing(_)), "{replay:?}");
    assert!(h.record().await.attempt.is_none());
    let later = h.advance(1);
    clock.set(later.timestamp());
    let next = ScheduledTick::scripted("next", later, &clock);
    assert!(matches!(
        h.scheduled(next).await.unwrap(),
        PassOutcome::Waiting(_)
    ));
    assert_eq!(h.record().await.attempt.unwrap().fork_commit, tip);
}

#[cfg(feature = "integration-tests")]
#[tokio::test]
async fn promoting_late_recovery_keeps_a_newer_tick_marker() {
    use super::super::schedule::ScheduledTick;
    use hgl_ai_bus::ScriptedClock;

    let h = Harness::new();
    let (_, r) = h.close_failed_promotion().await;
    let now = h.advance(1);
    let clock = ScriptedClock::new(now.timestamp());
    let older = ScheduledTick::scripted("older", fixed_time(), &clock);
    let newer = ScheduledTick::scripted("newer", now, &clock);
    assert!(matches!(
        h.scheduled(newer).await.unwrap(),
        PassOutcome::Waiting(_)
    ));
    let marker = h.record().await.scheduled_pass.unwrap();
    h.move_main(r.clone())();
    assert!(matches!(
        h.scheduled(older).await.unwrap(),
        PassOutcome::Released { .. }
    ));
    let rec = h.record().await;
    assert_eq!(rec.scheduled_pass.unwrap(), marker);
    assert_eq!(rec.confirmed.unwrap().release_commit, r);
}

#[cfg(feature = "integration-tests")]
#[tokio::test]
async fn promoting_arrived_update_waits_for_fork_public_repair() {
    let h = Harness::new();
    let (id, r) = h.stop_after_promoting_saved().await;
    h.move_main(r.clone())();
    h.set_fork_public(&h.p, &h.m);
    assert!(matches!(h.pass().await.unwrap(), PassOutcome::Stopped(_)));
    assert_eq!(h.attempt().await.2, AttemptState::Promoting);
    assert!(h.record().await.confirmed.is_none());
    h.set_fork_public(&h.m, &h.p);
    h.assert_confirmed_once(id, r, 1).await;
}

#[cfg(feature = "integration-tests")]
#[tokio::test]
async fn promoting_late_arrival_must_match_a_closed_promotion_from_the_current_base() {
    let h = Harness::new();
    let (id, r) = h.close_failed_promotion().await;

    // A different tip after closure must not be adopted.
    h.move_main(h.m.clone())();
    assert!(matches!(h.pass().await.unwrap(), PassOutcome::Stopped(_)));
    assert_eq!(h.public_main(), h.m);
    assert_eq!(h.fork_public().as_deref(), Some(h.p.as_str()));
    assert!(h.record().await.confirmed.is_none());

    // The failure leaves the daily hold, but its push can still beat a new attempt on P.
    run_git(
        &h.public.bare,
        &["update-ref", "refs/heads/main", &h.p, &h.m],
    );
    h.advance(24 * 60 + 1);
    assert!(matches!(h.pass().await.unwrap(), PassOutcome::Waiting(_)));
    let (next, next_r, _) = h.attempt().await;
    assert_ne!(next, id);
    let before = h.record().await;
    let alerts = h.alerts.deliveries();
    h.set_fork_public(&h.p, &h.m);
    h.move_main(r.clone())();
    for _ in 0..2 {
        assert!(matches!(h.pass().await.unwrap(), PassOutcome::Stopped(_)));
        let stopped = h.record().await;
        assert_eq!(stopped.confirmed, before.confirmed);
        assert_eq!(stopped.attempt, before.attempt);
        assert_eq!(stopped.failures, before.failures);
        assert_eq!(stopped.tag_handoffs, before.tag_handoffs);
        assert_eq!(h.candidate(&next), Some(next_r.clone()));
        assert_eq!(h.fork_public().as_deref(), Some(h.m.as_str()));
        assert_eq!(h.public_main(), r);
        assert_eq!(h.alerts.deliveries(), alerts + 1);
    }
    h.set_fork_public(&h.m, &h.p);
    h.assert_confirmed_once(id, r, alerts + 1).await;
    assert_eq!(h.candidate(&next), None);
}

#[cfg(feature = "integration-tests")]
#[tokio::test]
async fn promoting_stops_on_foreign_main_during_a_red_rerun() {
    let h = Harness::new();
    let (id, r) = h.stop_after_promoting_saved().await;
    h.api.rerun(Some("failure"));
    *h.api.during_runs.lock().unwrap() = Some(h.move_main(h.m.clone()));
    for _ in 0..2 {
        assert!(matches!(h.pass().await.unwrap(), PassOutcome::Stopped(_)));
    }
    assert_eq!(h.public_main(), h.m);
    assert_eq!(h.attempt().await.2, AttemptState::Promoting);
    assert_eq!(h.candidate(&id).as_deref(), Some(r.as_str()));
    assert_eq!(h.fork_public().as_deref(), Some(h.p.as_str()));
    assert_eq!(h.alerts.deliveries(), 1);
}

#[cfg(feature = "integration-tests")]
#[tokio::test]
async fn promoting_retry_waits_for_a_pending_rerun_then_releases() {
    let h = Harness::new();
    let (id, r) = h.stop_after_promoting_saved().await;
    h.api.rerun(None);
    let out = h.pass().await.unwrap();
    assert!(
        matches!(&out, PassOutcome::Waiting(why) if why.contains("in_progress")),
        "{out:?}"
    );
    assert_eq!(h.public_main(), h.p);
    assert_eq!(h.attempt().await.2, AttemptState::Promoting);
    assert_eq!(h.candidate(&id).as_deref(), Some(r.as_str()));
    h.api.rerun(Some("success"));
    assert!(matches!(
        h.pass().await.unwrap(),
        PassOutcome::Released { .. }
    ));
    assert_eq!(h.public_main(), r);
    assert_eq!(h.alerts.deliveries(), 0);
}

#[cfg(feature = "integration-tests")]
#[tokio::test]
async fn stopped_in_promoting_with_the_update_lost_or_arrived() {
    for arrived in [false, true] {
        let h = Harness::new();
        let (_, r) = h.stop_after_promoting_saved().await;
        *h.builds.lock().unwrap() = crate::builds::Verdict::Pending("missing receipt".into());
        if arrived {
            // The update reached the public repository; the answer was lost.
            run_git(&h.public.bare, &["update-ref", "refs/heads/main", &r, &h.p]);
            h.api.rerun(Some("failure"));
        } else {
            assert!(matches!(h.pass().await.unwrap(), PassOutcome::Waiting(_)));
            assert_eq!(h.public_main(), h.p);
            *h.builds.lock().unwrap() = crate::builds::Verdict::Passed;
        }
        let out = h.pass().await.unwrap();
        assert!(
            matches!(out, PassOutcome::Released { .. }),
            "arrived={arrived}: {out:?}"
        );
        assert_eq!(h.public_main(), r);
        assert_eq!(h.fork_public().as_deref(), Some(r.as_str()));
        assert_eq!(h.api.marked(PUBLIC_ISSUE).len(), 1);
        assert_eq!(h.alerts.count(), 0);
    }
}

/// PC-10: stopped at each durable write, before it lands and just after, the restart
/// finishes the release once: one R on main, `public` at R, one reply, no alert.
#[cfg(feature = "integration-tests")]
#[tokio::test]
async fn stopped_at_each_step_a_restart_finishes_once() {
    /// Run passes, greening each stored attempt's candidate, until the reply settles.
    async fn run(h: &Harness) -> (usize, Option<(String, String)>) {
        let mut released = 0;
        let mut last = None;
        for _ in 0..10 {
            h.assert_public_contained();
            let rec = h.record().await;
            if rec.attempt.is_none()
                && rec.confirmed.is_some()
                && !rec.replies.is_empty()
                && rec.replies.iter().all(|x| x.settled)
            {
                break;
            }
            if let Some(a) = h.record().await.attempt
                && let Some(r) = &a.release_commit
                && h.api.runs.lock().unwrap().iter().all(|x| &x.head_sha != r)
            {
                h.api.green(&a.id, r);
            }
            match h.pass().await {
                Ok(PassOutcome::Released {
                    attempt,
                    release_commit,
                }) => {
                    released += 1;
                    last = Some((attempt, release_commit));
                }
                Ok(
                    o @ (PassOutcome::Failed { .. }
                    | PassOutcome::Stopped(_)
                    | PassOutcome::Held(_)),
                ) => {
                    panic!("unexpected stop: {o:?}")
                }
                Ok(_) | Err(_) => {}
            }
            h.advance(2);
        }
        (released, last)
    }

    // Count the writes of an uninterrupted release with its reply settled.
    let clean = Harness::new();
    clean.store.arm(0, false);
    assert_eq!(run(&clean).await.0, 1);
    let total = clean.store.writes.load(Ordering::SeqCst);
    assert!(total >= 10, "{total}");

    // The cases are independent; run them side by side (their Git work is subprocesses).
    let mut cases = tokio::task::JoinSet::new();
    for after in [false, true] {
        for at in 1..=total {
            cases.spawn(async move {
                let h = Harness::new();
                h.store.arm(at, after);
                let (released, last) = run(&h).await;
                let ctx = format!("write {at}, after={after}");
                // A stop just after the attempt closes loses the outcome, never the release.
                assert!(released <= 1, "{ctx}");
                let rec = h.record().await;
                let r = rec
                    .confirmed
                    .as_ref()
                    .map(|c| c.release_commit.clone())
                    .unwrap();
                let id = rec
                    .confirmed
                    .as_ref()
                    .and_then(|c| c.attempt_id.clone())
                    .unwrap();
                if let Some((a, rr)) = last {
                    assert_eq!(
                        (a.as_str(), rr.as_str()),
                        (id.as_str(), r.as_str()),
                        "{ctx}"
                    );
                }
                assert_eq!(h.public_main(), r, "{ctx}");
                assert_eq!(h.fork_public().as_deref(), Some(r.as_str()), "{ctx}");
                assert_eq!(h.candidate(&id), None, "{ctx}");
                assert_eq!(h.api.marked(PUBLIC_ISSUE).len(), 1, "{ctx}");
                assert_eq!(h.alerts.count(), 0, "{ctx}");
                let rec = h.record().await;
                assert!(rec.attempt.is_none(), "{ctx}");
                assert!(rec.replies.iter().all(|x| x.settled), "{ctx}");
                assert_eq!(rec.confirmed.unwrap().release_commit, r, "{ctx}");
            });
        }
    }
    while let Some(done) = cases.join_next().await {
        done.unwrap();
    }
}

/// FORGE-11: the first reply request held until after the recovery read: both arrive, and the
/// next pass keeps the older and deletes the newer. Outside text with the marker is ignored.
#[cfg(feature = "integration-tests")]
#[tokio::test]
async fn held_first_reply_request_ends_with_one_reply() {
    let h = Harness::new();
    let mark = marker("alpha", PUBLIC_ISSUE, "released");
    // An outsider copies the marker; it decides nothing and is not deleted (PC-12).
    h.api.add_comment(
        PUBLIC_ISSUE,
        "outsider",
        &format!("spoof {mark}"),
        "2026-12-01T00:00:00Z",
    );
    h.pass().await.unwrap();
    let (id, r, _) = h.attempt().await;
    h.api.green(&id, &r);
    h.api.hold_next.store(1, Ordering::SeqCst);
    let first_sent = *h.now.lock().unwrap();
    assert!(matches!(
        h.pass().await.unwrap(),
        PassOutcome::Released { .. }
    ));
    assert_eq!(
        h.api.marked(PUBLIC_ISSUE).len(),
        0,
        "the first request is held"
    );

    // Within the request's limit nothing is sent again.
    h.advance(0);
    h.pass().await.unwrap();
    assert_eq!(h.api.posts.load(Ordering::SeqCst), 1);

    // After the limit, the recovery read finds nothing and sends again.
    h.advance(2);
    let out = h.pass().await.unwrap();
    assert!(matches!(out, PassOutcome::Waiting(_)), "{out:?}");
    assert_eq!(h.api.posts.load(Ordering::SeqCst), 2);
    assert_eq!(h.api.marked(PUBLIC_ISSUE).len(), 1);

    // The held original arrives with its own (older) time.
    h.api.deliver_held();
    assert_eq!(h.api.marked(PUBLIC_ISSUE).len(), 2);
    h.advance(2);
    h.pass().await.unwrap();
    let left = h.api.marked(PUBLIC_ISSUE);
    assert_eq!(left.len(), 1, "the next pass leaves one reply");
    assert_eq!(
        left[0].created_at,
        first_sent.to_rfc3339(),
        "the older is kept"
    );
    let rec = h.record().await;
    assert_eq!(rec.replies[0].kept, Some(left[0].id));
    assert!(rec.replies[0].settled);
    let all = h
        .api
        .comments
        .lock()
        .unwrap()
        .get(&PUBLIC_ISSUE)
        .cloned()
        .unwrap();
    assert!(
        all.iter().any(|c| c.author == "outsider"),
        "outside text is left alone"
    );
    assert_eq!(h.api.posts.load(Ordering::SeqCst), 2);
}

#[cfg(feature = "integration-tests")]
#[tokio::test]
async fn a_main_that_is_neither_p_nor_r_is_never_forced() {
    // While checking: someone else moved main.
    let h = Harness::new();
    h.pass().await.unwrap();
    let (id, r, _) = h.attempt().await;
    let foreign = h.public.commit_file("other.txt", "x\n", "outside push");
    h.api.green(&id, &r);
    for _ in 0..2 {
        assert!(matches!(h.pass().await.unwrap(), PassOutcome::Stopped(_)));
    }
    assert_eq!(h.public_main(), foreign);
    assert_eq!(h.fork_public().as_deref(), Some(h.p.as_str()));
    assert_eq!(h.alerts.count(), 1, "alerted once");
    assert_eq!(h.attempt().await.2, AttemptState::Checking);

    // Stopped after `confirmed` was stored, then main rewound to P: `public` is not moved.
    let h = Harness::new();
    h.pass().await.unwrap();
    let (id, r, _) = h.attempt().await;
    h.api.green(&id, &r);
    h.store.arm(2, true); // promoting, confirmed: stop after confirmed lands
    assert!(h.pass().await.is_err());
    assert_eq!(h.attempt().await.2, AttemptState::Confirmed);
    run_git(&h.public.bare, &["update-ref", "refs/heads/main", &h.p, &r]);
    for _ in 0..2 {
        assert!(matches!(h.pass().await.unwrap(), PassOutcome::Stopped(_)));
    }
    assert_eq!(h.public_main(), h.p, "main is never forced");
    assert_eq!(
        h.fork_public().as_deref(),
        Some(h.p.as_str()),
        "public never names R"
    );
    assert_eq!(h.alerts.count(), 1);
}

#[cfg(feature = "integration-tests")]
#[tokio::test]
async fn unsupported_checks_and_missing_configuration_stop() {
    let h = Harness::new();
    h.api.unsupported.store(true, Ordering::SeqCst);
    for _ in 0..2 {
        assert!(matches!(h.pass().await.unwrap(), PassOutcome::Stopped(_)));
    }
    assert_eq!(h.alerts.count(), 1);
    assert_eq!(h.public_main(), h.p);

    let mut h = Harness::new();
    h.checks.clear();
    let err = h.pass().await.unwrap_err().to_string();
    assert!(err.contains("checks"), "{err}");
    assert!(h.record().await.attempt.is_none());
}

/// PC-11: two releases race one lease; one attempt is made and both passes end.
#[cfg(feature = "integration-tests")]
#[tokio::test]
async fn two_releases_race_one_lease() {
    let h = Harness::new();
    let (a, b) = tokio::join!(h.pass_as("release-a"), h.pass_as("release-b"));
    // One holds the lease; the other waits for it, or gives up waiting with nothing written.
    let mut waiting = 0;
    for out in [a, b] {
        match out {
            Ok(PassOutcome::Waiting(_)) => waiting += 1,
            Err(Error::Bus(hgl_ai_bus::BusError::Held { .. })) => {}
            other => panic!("unexpected race outcome {other:?}"),
        }
    }
    assert!(waiting >= 1);
    let (id, r, _) = h.attempt().await;
    let candidates = run_git(
        &h.public.bare,
        &["for-each-ref", "--format=%(refname)", "refs/heads/release/"],
    );
    assert_eq!(candidates, format!("refs/heads/{}", candidate_branch(&id)));
    let releases = run_git(
        &h.fork.bare,
        &["for-each-ref", "--format=%(refname)", "refs/release/"],
    );
    assert_eq!(
        releases
            .lines()
            .filter(|l| *l != RELEASE_EPOCH_REF)
            .collect::<Vec<_>>(),
        [fork_release_ref(&id)]
    );
    assert_eq!(h.candidate(&id), Some(r));
}

/// Review 5859 with #857's epoch fence: a holder whose lease is taken over before a write
/// writes nothing more, and the next holder finishes the attempt from what was stored.
#[cfg(feature = "integration-tests")]
#[tokio::test]
async fn a_displaced_holder_writes_nothing_and_the_next_holder_finishes() {
    // Taken over before `promoting` is stored: nothing is sent to main.
    let h = Harness::new();
    h.pass().await.unwrap();
    let (id, r, _) = h.attempt().await;
    h.api.green(&id, &r);
    h.store.arm(0, false);
    h.store.take_over_at.store(1, Ordering::SeqCst);
    let err = h.pass().await.unwrap_err();
    assert!(matches!(err, Error::LeaseLost(_)), "{err}");
    assert_eq!(h.attempt().await.2, AttemptState::Checking);
    assert_eq!(h.public_main(), h.p, "the displaced holder sent no update");
    h.store.inner.expire_lease("alpha");
    assert!(matches!(
        h.pass().await.unwrap(),
        PassOutcome::Released { .. }
    ));
    assert_eq!(h.public_main(), r);

    // Taken over after the update was sent, before `confirmed` is stored: the next holder
    // reads main at R with the attempt `promoting` and confirms without sending again.
    let h = Harness::new();
    h.pass().await.unwrap();
    let (id, r, _) = h.attempt().await;
    h.api.green(&id, &r);
    h.store.arm(0, false);
    h.store.take_over_at.store(2, Ordering::SeqCst);
    let err = h.pass().await.unwrap_err();
    assert!(matches!(err, Error::LeaseLost(_)), "{err}");
    assert_eq!(h.attempt().await.2, AttemptState::Promoting);
    assert_eq!(h.public_main(), r);
    assert_eq!(
        h.fork_public().as_deref(),
        Some(h.p.as_str()),
        "public waits for confirmed"
    );
    h.store.inner.expire_lease("alpha");
    assert!(matches!(
        h.pass().await.unwrap(),
        PassOutcome::Released { .. }
    ));
    assert_eq!(h.fork_public().as_deref(), Some(r.as_str()));
    assert_eq!(h.alerts.count(), 0);
}

/// FORGE-6 and FORGE-16 through the candidate path (#857's squash/full restore): a squash
/// release, the record lost and rebuilt from the trailer on public main, then a full release.
#[cfg(feature = "integration-tests")]
#[tokio::test]
async fn squash_then_record_loss_then_full_through_the_candidate_path() {
    let h = Harness::new();
    let parents = |c: &str| run_git(&h.public.bare, &["log", "-1", "--format=%P", c]);

    *h.history.lock().unwrap() = History::Squash;
    h.pass().await.unwrap();
    let (id1, r1, _) = h.attempt().await;
    assert_eq!(parents(&r1), h.p, "a squash has the one parent P");
    h.api.green(&id1, &r1);
    h.advance(2);
    assert!(matches!(
        h.pass().await.unwrap(),
        PassOutcome::Released { .. }
    ));
    assert_eq!(h.public.tree(&r1), h.fork.tree(&h.m));
    assert!(!h.public.is_ancestor(&h.m, &r1));

    // A fresh tick sees the unchanged, squashed tip and tells the operator how to repair it.
    use super::super::schedule::ScheduledTick;
    use hgl_ai_bus::ScriptedClock;

    *h.history.lock().unwrap() = History::Full;
    let now = h.advance(1);
    let clock = ScriptedClock::new(now.timestamp());
    let tick = ScheduledTick::scripted("release-back-squash", now, &clock);
    let outcome = h.scheduled(tick).await.unwrap();
    let PassOutcome::Stopped(reason) = outcome else {
        panic!("expected a repair notice, got {outcome:?}");
    };
    assert_eq!(
        reason,
        format!(
            "fork commit {} is released but unreachable from public main; \
             run `hgl-ai gh release-back alpha --history full` to restore reachability",
            crate::short(&h.m)
        )
    );
    assert!(h.record().await.attempt.is_none());
    assert_eq!(h.public_main(), r1);

    // The hub's record is lost; the next release rebuilds M-prev from R1's trailer.
    h.store.inner.remove_record("alpha");
    let (m2, _) = h.fork.merge_feature(
        "feat-2",
        &[("file.txt", "two\n", "change 2")],
        "Merge pull request #2 from feat-2",
    );
    h.advance(2);
    assert!(matches!(h.pass().await.unwrap(), PassOutcome::Waiting(_)));
    let a = h.record().await.attempt.unwrap();
    let r2 = a.release_commit.clone().unwrap();
    assert_eq!(
        (a.base_release.as_str(), a.base_fork_commit.as_str()),
        (r1.as_str(), h.m.as_str())
    );
    assert_eq!(
        a.manifest.entries.len(),
        1,
        "nothing of the squash is listed twice"
    );
    assert_eq!(parents(&r2), format!("{r1} {m2}"));
    h.api.green(&a.id, &r2);
    h.advance(2);
    assert!(matches!(
        h.pass().await.unwrap(),
        PassOutcome::Released { .. }
    ));
    assert_eq!(h.public_main(), r2);
    assert_eq!(h.fork_public().as_deref(), Some(r2.as_str()));
    assert!(
        h.public.is_ancestor(&h.m, &r2),
        "the full release restores reachability"
    );
    assert_eq!(h.alerts.count(), 0);
}

/// FORGE-10 (review of #878): the release identity's credential pushes; the public API (check
/// runs, replies) uses the fleet App's token, with no fallback to the release credential.
#[test]
fn release_git_and_public_api_use_separate_credentials() {
    use super::super::port::ReleaseForgePort as _;
    use hgl_ai_config::{Config, Forge, ForgeProfile, ForgeProvider, ReleaseConfig};

    let dir = tempfile::tempdir().unwrap();
    let release_tok = dir.path().join("release.tok");
    let fleet_tok = dir.path().join("fleet.tok");
    std::fs::write(&release_tok, "release-app-secret\n").unwrap();
    std::fs::write(&fleet_tok, "fleet-app-secret\n").unwrap();

    let build = |api_token_file: Option<String>| {
        let mut cfg = Config::new("test-host");
        cfg.github.repos = vec!["alpha".into()];
        cfg.forge = Some(Forge {
            default_profile: Some("public".into()),
            profiles: BTreeMap::from([(
                "public".into(),
                ForgeProfile {
                    provider: ForgeProvider::Github,
                    owner: "acme-public".into(),
                    web_base: "https://public.example.invalid".into(),
                    api_base: "https://api.public.example.invalid".into(),
                    clone_url: "https://public.example.invalid/{owner}/{repo}.git".into(),
                },
            )]),
            repos: BTreeMap::new(),
            ..Default::default()
        });
        cfg.release = Some(ReleaseConfig {
            profile: Some("public".into()),
            identity: Some(test_identity()),
            credentials: BTreeMap::from([(
                "public".into(),
                release_tok.to_str().unwrap().to_string(),
            )]),
            reply_author: Some(REPLY_AUTHOR.into()),
            api_token_file,
            repos: BTreeMap::new(),
        });
        cfg.validate().unwrap();
        let settings = crate::Settings::from_config(&cfg).unwrap();
        super::super::port::providers_from_settings(&settings, None, None)
    };

    let providers = build(Some(fleet_tok.to_str().unwrap().to_string()));
    let git = providers.public.git_endpoint("alpha").unwrap();
    let super::super::git::GitAuth::HttpAuthHeader(header) = git.auth else {
        panic!("release pushes are authenticated");
    };
    let decoded = base64::Engine::decode(
        &base64::engine::general_purpose::STANDARD,
        header.trim_start_matches("Basic "),
    )
    .unwrap();
    assert_eq!(
        String::from_utf8(decoded).unwrap(),
        "x-access-token:release-app-secret"
    );
    let (_, api_token) = providers.public.api_target("alpha").unwrap();
    assert_eq!(api_token, "fleet-app-secret");

    let without = build(None);
    let err = without.public.api_target("alpha").unwrap_err();
    assert!(matches!(err, Error::Auth(_)), "{err}");
    assert!(!err.to_string().contains("secret"));
}

/// Review of #878: the required jobs are stored with the attempt, so a restart with the
/// repository's checks missing from configuration does not promote without a counted job.
#[cfg(feature = "integration-tests")]
#[tokio::test]
async fn a_restart_judges_the_checks_stored_with_the_attempt() {
    let mut h = Harness::new();
    h.pass().await.unwrap();
    assert_eq!(h.record().await.attempt.unwrap().checks, h.checks);
    h.checks.clear();
    h.advance(5);
    assert!(matches!(h.pass().await.unwrap(), PassOutcome::Waiting(_)));
    assert_eq!(h.public_main(), h.p);
    assert_eq!(h.attempt().await.2, AttemptState::Checking);
}

/// Review of #878: recovery stops on a foreign main before cleaning up a failed attempt, and a
/// confirmed attempt needs main at R exactly, before and after `public` moved.
#[cfg(feature = "integration-tests")]
#[tokio::test]
async fn foreign_main_stops_failed_cleanup_and_confirmed_steps() {
    // Failed, stored, then main moved elsewhere: the candidate is kept and nothing closes.
    let h = Harness::new();
    h.pass().await.unwrap();
    let (id, r, _) = h.attempt().await;
    h.api.add_run(
        ".github/workflows/ci.yml",
        "push",
        &candidate_branch(&id),
        &r,
        "failure",
    );
    h.store.arm(1, true); // stop right after `failed` is stored
    assert!(h.pass().await.is_err());
    assert_eq!(h.attempt().await.2, AttemptState::Failed);
    let foreign = h.public.commit_file("other.txt", "x\n", "outside push");
    assert!(matches!(h.pass().await.unwrap(), PassOutcome::Stopped(_)));
    assert_eq!(
        h.candidate(&id).as_deref(),
        Some(r.as_str()),
        "candidate kept"
    );
    assert_eq!(h.attempt().await.2, AttemptState::Failed);
    assert_eq!(h.public_main(), foreign);

    // Confirmed, then main moved to a descendant of R: `public` does not move.
    let h = Harness::new();
    h.pass().await.unwrap();
    let (id, r, _) = h.attempt().await;
    h.api.green(&id, &r);
    h.store.arm(2, true); // promoting, confirmed: stop after confirmed lands
    assert!(h.pass().await.is_err());
    let tree = format!("{r}^{{tree}}");
    let later = run_git(
        &h.public.bare,
        &["commit-tree", &tree, "-p", &r, "-m", "after R"],
    );
    run_git(
        &h.public.bare,
        &["update-ref", "refs/heads/main", &later, &r],
    );
    assert!(matches!(h.pass().await.unwrap(), PassOutcome::Stopped(_)));
    assert_eq!(h.fork_public().as_deref(), Some(h.p.as_str()));

    // Confirmed with `public` already moved, then main rewound: the later steps stop too.
    let h = Harness::new();
    h.pass().await.unwrap();
    let (id, r, _) = h.attempt().await;
    h.api.green(&id, &r);
    h.store.arm(3, true); // promoting, confirmed, public moved: stop after it lands
    assert!(h.pass().await.is_err());
    assert_eq!(h.fork_public().as_deref(), Some(r.as_str()));
    run_git(&h.public.bare, &["update-ref", "refs/heads/main", &h.p, &r]);
    assert!(matches!(h.pass().await.unwrap(), PassOutcome::Stopped(_)));
    assert_eq!(
        h.candidate(&id).as_deref(),
        Some(r.as_str()),
        "no cleanup on a foreign main"
    );
    assert_eq!(h.alerts.count(), 1);
}

/// Review of #878: a stop after the alert was delivered and before it was recorded resends it
/// under the same identity, so the controller sees one alert.
#[cfg(feature = "integration-tests")]
#[tokio::test]
async fn an_alert_delivered_before_a_stop_is_not_raised_twice() {
    let h = Harness::new();
    h.pass().await.unwrap();
    let (id, r, _) = h.attempt().await;
    h.api.add_run(
        ".github/workflows/ci.yml",
        "push",
        &candidate_branch(&id),
        &r,
        "failure",
    );
    // failed (1), the owed alert (2), sent, then its delivery record (3) stops.
    h.store.arm(3, false);
    assert!(h.pass().await.is_err());
    assert_eq!(h.alerts.deliveries(), 1);
    assert!(matches!(
        h.pass().await.unwrap(),
        PassOutcome::Failed { .. }
    ));
    assert_eq!(h.alerts.deliveries(), 2, "resent under its identity");
    assert_eq!(h.alerts.count(), 1, "one alert");
    assert!(h.record().await.alerts_owed.is_empty());

    // Stopped before the send: the next pass sends the owed alert.
    let h = Harness::new();
    h.pass().await.unwrap();
    let (id, r, _) = h.attempt().await;
    h.api.add_run(
        ".github/workflows/ci.yml",
        "push",
        &candidate_branch(&id),
        &r,
        "failure",
    );
    h.store.arm(3, true);
    let _ = h.pass().await;
    assert!(matches!(
        h.pass().await.unwrap(),
        PassOutcome::Failed { .. }
    ));
    assert_eq!(h.alerts.count(), 1);
}

/// Review of #878: a closed item reopened before its final scan goes back to open-item scans.
#[cfg(feature = "integration-tests")]
#[tokio::test]
async fn a_reopened_item_is_scanned_again_and_not_dropped() {
    let h = Harness::new();
    h.pass().await.unwrap();
    let (id, r, _) = h.attempt().await;
    h.api.green(&id, &r);
    assert!(matches!(
        h.pass().await.unwrap(),
        PassOutcome::Released { .. }
    ));
    h.advance(5);
    h.pass().await.unwrap();
    h.api
        .closed
        .lock()
        .unwrap()
        .insert(PUBLIC_ISSUE, h.advance(1).to_rfc3339());
    h.pass().await.unwrap();
    assert!(h.record().await.replies[0].closed_at.is_some());
    h.api.closed.lock().unwrap().remove(&PUBLIC_ISSUE);
    h.advance(1);
    h.pass().await.unwrap();
    assert!(h.record().await.replies[0].closed_at.is_none(), "reopened");
    h.advance(24 * 60 + 5);
    h.pass().await.unwrap();
    assert_eq!(
        h.record().await.replies.len(),
        1,
        "kept while the item is open"
    );
    // A twin that appears while it is open is still removed.
    let body = h.api.marked(PUBLIC_ISSUE)[0].body.clone();
    h.api.add_comment(
        PUBLIC_ISSUE,
        REPLY_AUTHOR,
        &body,
        &h.advance(1).to_rfc3339(),
    );
    h.pass().await.unwrap();
    assert_eq!(h.api.marked(PUBLIC_ISSUE).len(), 1);
}

#[cfg(feature = "integration-tests")]
#[tokio::test]
async fn moved_candidate_survives_closure_and_restart_until_its_own_r_returns() {
    let h = Harness::new();
    h.pass().await.unwrap();
    let (id, r, state) = h.attempt().await;
    assert_eq!(state, AttemptState::Checking);
    let branch = format!("refs/heads/{}", candidate_branch(&id));
    run_git(&h.public.bare, &["update-ref", &branch, &h.p, &r]);
    assert!(matches!(
        h.pass().await.unwrap(),
        PassOutcome::Failed { .. }
    ));
    assert!(h.record().await.attempt.is_none());
    assert_eq!(h.candidate(&id).as_ref(), Some(&h.p));
    assert!(
        h.alerts
            .sent
            .lock()
            .unwrap()
            .iter()
            .any(|(_, body)| body.contains("left in place"))
    );

    h.advance(3 * 24 * 60);
    assert!(matches!(h.pass().await.unwrap(), PassOutcome::Waiting(_)));
    let (active, active_r, _) = h.attempt().await;
    assert!(h.record().await.failures.is_empty());
    assert_eq!(h.candidate(&id).as_ref(), Some(&h.p));
    run_git(&h.public.bare, &["update-ref", &branch, &r, &h.p]);
    assert!(matches!(h.pass().await.unwrap(), PassOutcome::Waiting(_)));
    assert_eq!(h.candidate(&id), None);
    assert_eq!(h.candidate(&active), Some(active_r));
    assert_eq!(h.public_main(), h.p);
}

/// Review of #878: a displaced holder's delayed create-only push that brings a cleaned-up
/// candidate back is deleted again by the next pass.
#[cfg(feature = "integration-tests")]
#[tokio::test]
async fn a_recreated_candidate_is_deleted_again() {
    let h = Harness::new();
    h.pass().await.unwrap();
    let (id, r, _) = h.attempt().await;
    h.api.add_run(
        ".github/workflows/ci.yml",
        "push",
        &candidate_branch(&id),
        &r,
        "failure",
    );
    assert!(matches!(
        h.pass().await.unwrap(),
        PassOutcome::Failed { .. }
    ));
    assert_eq!(h.candidate(&id), None);
    let branch = format!("refs/heads/{}", candidate_branch(&id));
    run_git(&h.public.bare, &["update-ref", &branch, &r]);
    h.advance(1);
    h.pass().await.unwrap();
    assert_eq!(h.candidate(&id), None, "deleted again");
    assert_eq!(h.public_main(), h.p);

    // Review 5956: however late the delayed create arrives, the next pass deletes it, while
    // the active attempt's own candidate stays. Days later the second attempt has failed
    // (its job absent) and a third is checking when the old candidate comes back.
    h.advance(3 * 24 * 60);
    assert!(matches!(
        h.pass().await.unwrap(),
        PassOutcome::Failed { .. }
    ));
    assert!(matches!(h.pass().await.unwrap(), PassOutcome::Waiting(_)));
    let (id3, r3, _) = h.attempt().await;
    run_git(&h.public.bare, &["update-ref", &branch, &r]);
    h.advance(1);
    assert!(matches!(h.pass().await.unwrap(), PassOutcome::Waiting(_)));
    assert_eq!(h.candidate(&id), None, "deleted after days");
    assert_eq!(
        h.candidate(&id3).as_deref(),
        Some(r3.as_str()),
        "the active one stays"
    );
}

/// Review 5956: with a later attempt checking and main foreign, an older candidate brought
/// back at its R is left alone; nothing is deleted on a foreign main.
#[cfg(feature = "integration-tests")]
#[tokio::test]
async fn no_candidate_cleanup_on_a_foreign_main() {
    let h = Harness::new();
    h.pass().await.unwrap();
    let (old_id, old_r, _) = h.attempt().await;
    h.api.add_run(
        ".github/workflows/ci.yml",
        "push",
        &candidate_branch(&old_id),
        &old_r,
        "failure",
    );
    assert!(matches!(
        h.pass().await.unwrap(),
        PassOutcome::Failed { .. }
    ));
    h.advance(1);
    assert!(matches!(h.pass().await.unwrap(), PassOutcome::Waiting(_)));
    let (new_id, new_r, state) = h.attempt().await;
    assert_eq!(state, AttemptState::Checking);
    let old_branch = format!("refs/heads/{}", candidate_branch(&old_id));
    run_git(&h.public.bare, &["update-ref", &old_branch, &old_r]);
    let foreign = h.public.commit_file("other.txt", "x\n", "outside push");
    assert!(matches!(h.pass().await.unwrap(), PassOutcome::Stopped(_)));
    assert_eq!(
        h.candidate(&old_id).as_deref(),
        Some(old_r.as_str()),
        "not deleted"
    );
    assert_eq!(h.candidate(&new_id).as_deref(), Some(new_r.as_str()));
    assert_eq!(h.public_main(), foreign);
}

/// Review 5956: an item reopened and closed again between passes waits a day from its latest
/// closure, and the record stays until that final scan.
#[cfg(feature = "integration-tests")]
#[tokio::test]
async fn a_reclosed_item_waits_a_day_from_its_latest_closure() {
    let h = Harness::new();
    h.pass().await.unwrap();
    let (id, r, _) = h.attempt().await;
    h.api.green(&id, &r);
    assert!(matches!(
        h.pass().await.unwrap(),
        PassOutcome::Released { .. }
    ));
    h.advance(5);
    h.pass().await.unwrap();
    assert!(h.record().await.replies[0].settled);
    // First closure, seen by a pass.
    let first = h.advance(1);
    h.api
        .closed
        .lock()
        .unwrap()
        .insert(PUBLIC_ISSUE, first.to_rfc3339());
    h.pass().await.unwrap();
    // A day later it was reopened and closed again just now, between passes.
    let latest = h.advance(24 * 60 + 1);
    h.api
        .closed
        .lock()
        .unwrap()
        .insert(PUBLIC_ISSUE, latest.to_rfc3339());
    h.pass().await.unwrap();
    let rec = h.record().await;
    assert_eq!(
        rec.replies.len(),
        1,
        "the final scan is a day after the latest closure"
    );
    assert_eq!(
        rec.replies[0].closed_at.as_deref(),
        Some(latest.to_rfc3339().as_str())
    );
    h.advance(24 * 60 + 1);
    h.pass().await.unwrap();
    assert!(
        h.record().await.replies.is_empty(),
        "retired after its final scan"
    );
    assert_eq!(h.api.marked(PUBLIC_ISSUE).len(), 1);
}

/// The watcher uses its lander grant to recover the reservation and dispatch
/// both release builds on the first pass that can push the candidate.
#[cfg(feature = "integration-tests")]
#[tokio::test]
async fn live_watcher_releases_only_a_verified_closed_unmerged_reservation() {
    use super::super::store::BusReleaseStore;
    use hgl_ai_build_client::store::recipe_put;
    use hgl_ai_bus::{Bus, parse_credential};
    use hgl_ai_install::nats::{Auth, render_conf};
    use hgl_ai_install::users::{Registry, Role};
    use hgl_ai_proto::build::{BuildJob, BuilderRecord};
    use hgl_ai_test_hub::HubOptions;

    let mut registry = Registry::default();
    let mut issue = |name, role| {
        parse_credential(&registry.issue(name, role, false).unwrap())
            .unwrap()
            .unwrap()
    };
    let admin = issue("fixture-admin", Role::Admin);
    let watcher = issue("release-watch", Role::Lander);
    let builder = issue("release-builder", Role::Builder);
    let dir = tempfile::tempdir().unwrap();
    let hub = HubOptions::conf(render_conf(
        "127.0.0.1",
        0,
        dir.path(),
        &Auth::Accounts(&registry),
    ))
    .start();
    // Both publishers share a host but sign as distinct hub users.
    let mut publisher = hgl_ai_config::Config::new("release-hub");
    publisher.hub.url = hub.url().into();
    let admin = Bus::connect_configured(&publisher, Some(admin))
        .await
        .unwrap();
    assert_eq!(admin.note_sender().unwrap().as_str(), "fixture-admin");
    admin.provision().await.unwrap();
    let watcher = Bus::connect_configured(&publisher, Some(watcher))
        .await
        .unwrap();
    let mut cfg = hgl_ai_config::Config::new("client");
    cfg.hub.url = hub.url().into();
    cfg.github.repos = vec!["alpha".into()];
    cfg.single_user = Some(hgl_ai_config::SingleUser {
        seat_keys: [(
            hgl_ai_proto::Seat::new("release-watch").unwrap(),
            watcher.nkey_public().unwrap(),
        )]
        .into(),
        ..Default::default()
    });
    let builder = Bus::connect_configured(&cfg, Some(builder)).await.unwrap();
    let owner = BusReleaseStore::new(&admin);
    let store = BusReleaseStore::new(&watcher);
    let h = Harness::new();
    owner
        .save_record("alpha", &h.record().await, 0)
        .await
        .unwrap();
    let mut pending = version::version("2026.12.1", &h.m);
    pending.landed = None;
    pending.rest.insert("name".into(), "alpha".into());
    pending.rest.insert("base".into(), h.m.clone().into());
    pending.rest.insert("head".into(), h.p.clone().into());
    let rev = owner.save_version("alpha", &pending, 0).await.unwrap();
    let recipe = "repo = 'alpha'\n[[step]]\nname = 'suite'\nrun = 'true'\n";
    let (_, recipe_rev) = recipe_put(&admin, recipe, None).await.unwrap();
    let mut inboxes = Vec::new();
    for platform in ["linux", "macos"] {
        let b: BuilderRecord = serde_json::from_value(serde_json::json!({
            "label":platform, "inbox":format!("builder-{platform}"), "platform":platform,
            "executor":"local","reachable":true,"state":"active","slots":1,"busy":0,
            "updated_at":"20261213T080000Z"
        }))
        .unwrap();
        admin.builder_put(&b).await.unwrap();
        inboxes.push(b.inbox);
    }
    let mut opts = h.pass_opts("release-watch");
    opts.builds = &watcher;
    let pass = || {
        release_pass(
            &h.fork_port,
            &h.public_port,
            &h.api,
            &store,
            &h.alerts,
            &opts,
        )
    };
    let branch = format!("release-bump/alpha/2026.12.1/{}", h.m);
    *h.fork_port.closed_version.lock().unwrap() = Some((41, branch.clone(), h.m.clone()));
    assert!(pass().await.unwrap_err().to_string().contains("reserved"));
    *h.fork_port.closed_version.lock().unwrap() = Some((41, branch, h.p.clone()));
    assert!(matches!(pass().await.unwrap(), PassOutcome::Waiting(_)));
    assert_eq!(
        owner.load_version("alpha").await.unwrap(),
        Some((pending, rev))
    );
    let (record, _) = owner.load_record("alpha").await.unwrap().unwrap();
    let attempt = record.attempt.unwrap();
    assert_eq!(attempt.tag, None);
    let r = attempt.release_commit.unwrap();
    assert_eq!(
        ref_of(&h.fork, &fork_release_ref(&attempt.id)),
        Some(r.clone())
    );
    for inbox in inboxes {
        // Single-user intake accepts only the named lander's signature.
        let (notes, _) = builder.read_page(&[inbox], 1, 10).await.unwrap();
        assert_eq!(notes.len(), 1);
        assert_eq!(notes[0].note.sender.as_str(), "release-watch");
        let job: BuildJob = serde_json::from_str(&notes[0].note.body).unwrap();
        job.check(&notes[0].note).unwrap();
        assert!(job.is_release());
        assert_eq!(job.head, r);
        assert_eq!(job.recipe_rev, Some(recipe_rev));
    }
    h.api.green(&attempt.id, &r);
    recipe_put(&admin, recipe, None).await.unwrap();
    let result = pass().await.unwrap();
    assert!(
        matches!(result, PassOutcome::Failed { reason, .. } if reason.contains("recipe changed"))
    );
    assert_eq!(h.public_main(), h.p);
}

#[cfg(feature = "integration-tests")]
#[tokio::test]
async fn live_green_version_waits_for_working_blockers_on_scheduled_and_manual_promotion() {
    use super::super::{promote::pass_with_tick, schedule::ScheduledTick};
    let h = Harness::new();
    h.store
        .save_version("alpha", &version::version("2026.12.1", &h.m), 0)
        .await
        .unwrap();
    assert!(matches!(h.pass().await.unwrap(), PassOutcome::Waiting(_)));
    let (id, r, _) = h.attempt().await;
    *h.fork_port.version_blocked.lock().unwrap() = true;
    h.api.green(&id, &r);
    let now = h.advance(1);
    let clock = hgl_ai_bus::ScriptedClock::new(now.timestamp());
    let tick = ScheduledTick::scripted("version-blocker", now, &clock);
    let err = pass_with_tick(
        &h.fork_port,
        &h.public_port,
        &h.api,
        &h.store,
        &h.alerts,
        &h.pass_opts("scheduled"),
        Some(tick),
    )
    .await
    .unwrap_err();
    assert!(err.to_string().contains("release-blocker"), "{err}");
    assert_eq!(h.public_main(), h.p);
    assert!(
        h.pass()
            .await
            .unwrap_err()
            .to_string()
            .contains("release-blocker")
    );
    assert_eq!(h.public_main(), h.p);
    *h.fork_port.version_blocked.lock().unwrap() = false;
    assert!(matches!(
        h.pass().await.unwrap(),
        PassOutcome::Released { .. }
    ));
    assert_eq!(h.public_main(), r);
}

#[cfg(feature = "integration-tests")]
#[tokio::test]
async fn live_alert_replay_after_the_duplicate_window_sends_one_note() {
    use super::super::promote::BusAlerts;
    let Some(hub) = crate::live_tests::hub() else {
        panic!("nats-server is not on PATH; the release-back integration tier needs it");
    };
    let bus = hgl_ai_bus::Bus::connect_url(hub.url_for_test(), None)
        .await
        .unwrap();
    bus.provision().await.unwrap();
    let js = async_nats::jetstream::new(async_nats::connect(hub.url_for_test()).await.unwrap());
    let stream = js.get_stream(hgl_ai_proto::STREAM_NOTES).await.unwrap();
    let mut config = stream.cached_info().config.clone();
    config.duplicate_window = std::time::Duration::from_millis(100);
    js.update_stream(&config).await.unwrap();

    let settings = crate::Settings::from_config(&hgl_ai_config::Config::new("live")).unwrap();
    let alerts = BusAlerts {
        bus: &bus,
        settings: &settings,
    };
    let id = "release-back.alpha.a1.failed";
    alerts
        .alert("alpha", id, "attempt a1 failed")
        .await
        .unwrap();
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    alerts
        .alert("alpha", id, "attempt a1 failed")
        .await
        .unwrap();

    let (notes, _) = bus.read_note_history_page_with_ids(1, 1000).await.unwrap();
    let sent = notes
        .iter()
        .filter(|(_, msg)| msg.as_deref() == Some(id))
        .count();
    assert_eq!(sent, 1);
}

#[cfg(feature = "integration-tests")]
#[tokio::test]
async fn live_daily_release_tick_and_manual_trigger_recover_without_repeating_a_pass() {
    use std::time::Duration;

    use hgl_ai_bus::scheduler::{BusSchedulerBackend, SchedulerEngine};
    use hgl_ai_bus::timers::TimerStore;
    use hgl_ai_bus::{Bus, BusTickSource, ScriptedClock, TickClock, TickDelivery, TickSubscriber};
    use hgl_ai_proto::timer::{
        DesiredSchedule, SCHEDULE_RELEASE_BACK, Schedule, ScheduleSource, ScheduleSpec, TimerName,
        TriggerRequest, secs_to_stamp,
    };

    use super::super::promote::pass_with_tick;
    use super::super::schedule::{ScheduledTick, dispatch};
    use super::super::store::{BusReleaseStore, bump_key};

    async fn subscriber<'a>(
        bus: &'a Bus,
        clock: &ScriptedClock,
    ) -> TickSubscriber<BusTickSource<'a>, ScriptedClock> {
        TickSubscriber::durable(bus, SCHEDULE_RELEASE_BACK, [SCHEDULE_RELEASE_BACK])
            .await
            .unwrap()
            .with_clock(clock.clone())
    }

    async fn deliver(
        h: &Harness,
        bus: &Bus,
        tick: &TickDelivery,
        clock: &ScriptedClock,
        ack: bool,
    ) -> PassOutcome {
        let run = async |tick: ScheduledTick<'_>| {
            let mut opts = h.pass_opts("scheduled-release");
            opts.prepare.now = DateTime::from_timestamp(clock.now_secs(), 0).unwrap();
            opts.clock = clock;
            pass_with_tick(
                &h.fork_port,
                &h.public_port,
                &h.api,
                &BusReleaseStore::new(bus),
                &h.alerts,
                &opts,
                Some(tick),
            )
            .await
            .unwrap()
        };
        if !ack {
            // Simulate a lost acknowledgement. Request immediate redelivery so the test
            // need not wait on JetStream's real ack timeout.
            let outcome = run(ScheduledTick::from_delivery(tick, clock)).await;
            tick.nak(Duration::ZERO).await.unwrap();
            return outcome;
        }
        let mut outcome = None;
        dispatch(
            tick,
            clock,
            async || Ok(()),
            async |tick| {
                outcome = Some(run(tick).await);
                false
            },
        )
        .await
        .unwrap();
        outcome.unwrap()
    }

    let mut hub = hgl_ai_test_hub::HubOptions::flags()
        .require(true)
        .try_start()
        .expect("release-back integration needs nats-server");
    let bus = Bus::connect_url(hub.url(), None).await.unwrap();
    bus.provision().await.unwrap();
    let h = Harness::new();
    let store = BusReleaseStore::new(&bus);
    store
        .save_record("alpha", &h.record().await, 0)
        .await
        .unwrap();
    let day = 86_400;
    let t = fixed_time().timestamp().div_euclid(day) * day;
    let clock = ScriptedClock::new(t);
    let name = TimerName::new(SCHEDULE_RELEASE_BACK).unwrap();
    let schedules = vec![DesiredSchedule {
        name: name.clone(),
        spec: ScheduleSpec {
            schedule: Schedule::Every {
                period: day,
                offset: 0,
            },
            grace: 300,
            not_after: 600,
        },
        source: ScheduleSource::Config,
        registered_at: None,
    }];
    let mut engine = SchedulerEngine::new("release-scheduler", schedules.clone());
    let mut backend = BusSchedulerBackend::new(
        &bus,
        TimerStore::try_acquire(&bus, "release-scheduler")
            .await
            .unwrap(),
    );
    engine.step(&mut backend, t - 1).await.unwrap();
    engine.step(&mut backend, t).await.unwrap();
    let state = bus.schedule_list().await.unwrap().pop().unwrap();
    assert_eq!(state.name, name);
    assert_eq!(state.last_ran, Some(t));
    assert_eq!(state.next, Some(t + day));
    let watchdog = Duration::from_secs(15);
    let mut watcher = subscriber(&bus, &clock).await;
    let first = watcher.next(watchdog).await.unwrap().unwrap();
    assert!(!first.is_manual());
    run_git(&h.fork.bare, &["update-ref", "refs/heads/main", &h.p]);
    assert!(matches!(
        deliver(&h, &bus, &first, &clock, true).await,
        PassOutcome::Nothing(_)
    ));
    assert!(
        store
            .load_record("alpha")
            .await
            .unwrap()
            .unwrap()
            .0
            .attempt
            .is_none()
    );

    // The version commit has landed, with another fork change above it.
    let tip = h
        .fork
        .commit_file("next.txt", "later\n", "after the bound version");
    let bump = BumpBinding {
        name: None,
        base: None,
        head: None,
        pr: None,
        target: None,
        public_target: None,
        next: "1.2.3".into(),
        tag: "v1.2.3".into(),
        landed: Some(h.m.clone()),
        tree: None,
        release_commit: None,
        done: false,
        superseded: false,
    };
    bus.build_put(&bump_key("alpha"), &serde_json::to_vec(&bump).unwrap())
        .await
        .unwrap();

    clock.set(t + 1);
    bus.schedule_trigger_put(
        &name,
        &TriggerRequest {
            id: "trigger-release-back".into(),
            by: "controller".into(),
            at: secs_to_stamp(t + 1),
        },
    )
    .await
    .unwrap();
    engine.step(&mut backend, t + 1).await.unwrap();
    let manual = watcher.next(watchdog).await.unwrap().unwrap();
    assert!(manual.is_manual());
    let manual_id = manual.event_id().to_owned();
    manual.nak(Duration::ZERO).await.unwrap();
    drop(watcher);
    backend.into_store().release().await.unwrap();

    // The schedule and the unprocessed trigger both survive a JetStream restart.
    hub.restart_graceful();
    let restarted_bus = Bus::connect_url(hub.url(), None).await.unwrap();
    let store = BusReleaseStore::new(&restarted_bus);
    let mut engine = SchedulerEngine::new("release-scheduler-restarted", schedules);
    let mut backend = BusSchedulerBackend::new(
        &restarted_bus,
        TimerStore::try_acquire(&restarted_bus, "release-scheduler-restarted")
            .await
            .unwrap(),
    );
    assert_eq!(
        engine
            .step(&mut backend, t + 1)
            .await
            .unwrap()
            .manual_ticks_published,
        0
    );
    assert_eq!(
        restarted_bus.schedule_list().await.unwrap()[0].next,
        Some(t + day)
    );
    let mut restarted = subscriber(&restarted_bus, &clock).await;
    let manual = restarted.next(watchdog).await.unwrap().unwrap();
    assert_eq!(manual.event_id(), manual_id);
    assert!(matches!(
        deliver(&h, &restarted_bus, &manual, &clock, true).await,
        PassOutcome::Waiting(_)
    ));
    let attempt = store
        .load_record("alpha")
        .await
        .unwrap()
        .unwrap()
        .0
        .attempt
        .unwrap();
    assert_eq!(attempt.fork_commit, h.m);
    assert_ne!(attempt.fork_commit, tip);
    assert_eq!(attempt.history, History::Full);
    let release = attempt.release_commit.unwrap();
    h.api.green(&attempt.id, &release);

    clock.set(t + day);
    engine.step(&mut backend, t + day).await.unwrap();
    let daily = restarted.next(watchdog).await.unwrap().unwrap();
    let daily_id = daily.event_id().to_owned();
    assert!(matches!(
        deliver(&h, &restarted_bus, &daily, &clock, false).await,
        PassOutcome::Released { .. }
    ));
    drop(restarted);
    let mut watcher = subscriber(&restarted_bus, &clock).await;
    let replay = watcher.next(watchdog).await.unwrap().unwrap();
    assert_eq!(replay.event_id(), daily_id);
    assert!(matches!(
        deliver(&h, &restarted_bus, &replay, &clock, true).await,
        PassOutcome::Nothing(_)
    ));
    let (record, _) = store.load_record("alpha").await.unwrap().unwrap();
    assert!(
        record.attempt.is_none(),
        "redelivery did not start a release for the later fork change"
    );
    assert_eq!(record.confirmed.unwrap().fork_commit, h.m);
    assert_eq!(h.public_main(), release);
}

/// Review 5976: the sweep leaves nested branches under the candidate prefix alone; only a ref
/// whose whole suffix is an attempt id is a candidate.
#[cfg(feature = "integration-tests")]
#[tokio::test]
async fn the_sweep_preserves_nested_branches_under_the_candidate_prefix() {
    let h = Harness::new();
    let nested = "refs/heads/release/candidate-tools/docs";
    run_git(&h.public.bare, &["update-ref", nested, &h.p]);
    h.pass().await.unwrap();
    let (id, r, _) = h.attempt().await;
    h.api.green(&id, &r);
    assert!(matches!(
        h.pass().await.unwrap(),
        PassOutcome::Released { .. }
    ));
    assert_eq!(ref_of(&h.public, nested).as_deref(), Some(h.p.as_str()));
    assert_eq!(
        h.candidate(&id),
        None,
        "the attempt's own candidate is cleaned up"
    );
}

/// Review 5976: an owed alert that outlived the sink's delivery evidence is not replayed under
/// its identity; one distinct notice says its delivery cannot be confirmed.
#[cfg(feature = "integration-tests")]
#[tokio::test]
async fn an_owed_alert_past_its_evidence_is_resolved_by_one_labelled_notice() {
    let h = Harness::new();
    h.pass().await.unwrap();
    let (id, r, _) = h.attempt().await;
    h.api.add_run(
        ".github/workflows/ci.yml",
        "push",
        &candidate_branch(&id),
        &r,
        "failure",
    );
    // failed (1), the owed alert (2), sent, then its delivery record (3) stops.
    h.store.arm(3, false);
    assert!(h.pass().await.is_err());
    assert_eq!(h.alerts.deliveries(), 1);
    // The service stays down past the evidence window (a day in this fixture).
    h.advance(24 * 60 + 1);
    let _ = h.pass().await.unwrap();
    let sent = h.alerts.sent.lock().unwrap().clone();
    assert_eq!(sent.len(), 2, "{sent:?}");
    assert_eq!(sent[1].0, format!("{}.unconfirmed", sent[0].0));
    assert!(sent[1].1.contains("cannot be confirmed"), "{}", sent[1].1);
    assert!(h.record().await.alerts_owed.is_empty());
    // A further pass sends nothing more.
    h.advance(1);
    let _ = h.pass().await.unwrap();
    assert_eq!(h.alerts.deliveries(), 2);
}
