//! Scripted acceptance for slice 4c on the hub (FORGE-17, FORGE-12; #837).
//!
//! The in-process tests resume from stored release records. Git fixtures also use the scripted public
//! provider for tags, runs, dispatch and verification, and scripted time.

use std::collections::BTreeMap;
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};

use chrono::{DateTime, Duration as ChronoDuration, Utc};
use serde_json::Map;

#[cfg(feature = "integration-tests")]
use super::super::super::History;
use super::super::super::port::BoxFuture;
#[cfg(feature = "integration-tests")]
use super::super::super::promote::PassOutcome;
use super::super::super::store::ReleaseStore;
use super::super::super::version::{
    PublicationProof, ReleaseRun, VersionOpts, VersionOutcome, VersionPublicPort, VersionRecord,
    publish_pass, supersede,
};
#[cfg(feature = "integration-tests")]
use super::super::run_git;
#[cfg(feature = "integration-tests")]
use super::Harness;
use crate::{Result, invalid};

const OWNER: &str = "owner";
const WORKFLOW: &str = "Release";

/// How a scripted dispatch behaves.
#[derive(Clone, Copy, PartialEq)]
enum Dispatch {
    /// The run starts and is seen at once.
    Runs,
    /// The request never arrives.
    LoseRequest,
    /// The run starts, but the answer is lost and the run is seen only after `minutes`.
    LoseAnswer { minutes: i64 },
}

struct Run {
    tag: String,
    commit: String,
    run: ReleaseRun,
    visible_from: DateTime<Utc>,
}

enum TagChange {
    Unchanged,
    Move(String),
    Delete,
}

/// Scripted public provider: tags, runs on a tag's ref, dispatch and verification.
struct ScriptedVersion {
    login: Mutex<String>,
    now: Mutex<DateTime<Utc>>,
    tags: Mutex<BTreeMap<String, String>>,
    pushes: AtomicUsize,
    runs: Mutex<Vec<Run>>,
    dispatch: Mutex<Dispatch>,
    dispatches: Mutex<Vec<(String, String, String)>>,
    verified: Mutex<Vec<String>>,
    on_proof: TagChange,
}

impl ScriptedVersion {
    fn new(now: DateTime<Utc>) -> Self {
        Self {
            login: Mutex::new(OWNER.into()),
            now: Mutex::new(now),
            tags: Mutex::default(),
            pushes: AtomicUsize::new(0),
            runs: Mutex::default(),
            dispatch: Mutex::new(Dispatch::Runs),
            dispatches: Mutex::default(),
            verified: Mutex::default(),
            on_proof: TagChange::Unchanged,
        }
    }

    fn add_run(
        &self,
        tag: &str,
        commit: &str,
        event: &str,
        conclusion: Option<&str>,
        at: DateTime<Utc>,
    ) {
        let mut runs = self.runs.lock().unwrap();
        let id = runs.len() as u64 + 1;
        runs.push(Run {
            tag: tag.into(),
            commit: commit.into(),
            run: ReleaseRun {
                id,
                workflow: WORKFLOW.into(),
                event: event.into(),
                status: if conclusion.is_some() {
                    "completed"
                } else {
                    "in_progress"
                }
                .into(),
                conclusion: conclusion.map(str::to_owned),
            },
            visible_from: at,
        });
    }

    fn dispatched(&self) -> usize {
        self.dispatches.lock().unwrap().len()
    }

    #[cfg(feature = "integration-tests")]
    fn runs_seen(&self) -> usize {
        self.runs.lock().unwrap().len()
    }
}

impl VersionPublicPort for ScriptedVersion {
    fn preflight_tag<'a>(
        &'a self,
        _repo: &'a str,
        record: &'a VersionRecord,
        commit: &'a str,
    ) -> BoxFuture<'a, Result<()>> {
        assert_eq!(record.release_commit.as_deref(), Some(commit));
        Box::pin(async { Ok(()) })
    }

    fn login(&self) -> BoxFuture<'_, Result<String>> {
        Box::pin(async move { Ok(self.login.lock().unwrap().clone()) })
    }

    fn workflows(&self) -> Vec<String> {
        vec![WORKFLOW.into()]
    }

    fn tag_commit<'a>(
        &'a self,
        _repo: &'a str,
        tag: &'a str,
    ) -> BoxFuture<'a, Result<Option<String>>> {
        Box::pin(async move { Ok(self.tags.lock().unwrap().get(tag).cloned()) })
    }

    fn push_tag<'a>(
        &'a self,
        _repo: &'a str,
        tag: &'a str,
        commit: &'a str,
    ) -> BoxFuture<'a, Result<()>> {
        Box::pin(async move {
            self.pushes.fetch_add(1, Ordering::SeqCst);
            let mut tags = self.tags.lock().unwrap();
            if tags.contains_key(tag) {
                return Err(invalid("scripted: the tag exists (create-only)"));
            }
            tags.insert(tag.into(), commit.into());
            drop(tags);
            // A tag push starts the workflow by push, unless the script removes it.
            Ok(())
        })
    }

    fn release_runs<'a>(
        &'a self,
        _repo: &'a str,
        tag: &'a str,
        commit: &'a str,
    ) -> BoxFuture<'a, Result<Vec<ReleaseRun>>> {
        Box::pin(async move {
            // Lets a second pass read the record before the first one writes (PC-11).
            tokio::task::yield_now().await;
            let now = *self.now.lock().unwrap();
            Ok(self
                .runs
                .lock()
                .unwrap()
                .iter()
                .filter(|r| r.tag == tag && r.commit == commit && r.visible_from <= now)
                .map(|r| r.run.clone())
                .collect())
        })
    }

    fn dispatch_release<'a>(
        &'a self,
        _repo: &'a str,
        _workflow: &'a str,
        tag: &'a str,
        intent: &'a str,
        commit: &'a str,
    ) -> BoxFuture<'a, Result<()>> {
        Box::pin(async move {
            self.dispatches
                .lock()
                .unwrap()
                .push((tag.into(), intent.into(), commit.into()));
            let now = *self.now.lock().unwrap();
            match *self.dispatch.lock().unwrap() {
                Dispatch::Runs => {
                    self.add_run(tag, commit, "workflow_dispatch", Some("success"), now);
                    Ok(())
                }
                Dispatch::LoseRequest => Err(invalid("scripted: request lost")),
                Dispatch::LoseAnswer { minutes } => {
                    self.add_run(
                        tag,
                        commit,
                        "workflow_dispatch",
                        Some("success"),
                        now + ChronoDuration::minutes(minutes),
                    );
                    Err(invalid("scripted: answer lost"))
                }
            }
        })
    }

    fn preflight<'a>(&'a self, _: &'a str, record: &'a VersionRecord) -> BoxFuture<'a, Result<()>> {
        Box::pin(async move {
            if record.rest.contains_key("missing_tap_grant") {
                return Err(invalid("missing tap grant"));
            }
            Ok(())
        })
    }

    fn verify_publication<'a>(
        &'a self,
        _repo: &'a str,
        record: &'a VersionRecord,
        commit: &'a str,
        journal: &'a mut dyn crate::release_back::version::TapJournal,
    ) -> BoxFuture<'a, Result<PublicationProof>> {
        Box::pin(async move {
            let (version, tag) = (&record.next, &record.tag);
            self.verified.lock().unwrap().push(commit.into());
            if !record.rest.contains_key("tap_progress.tap") {
                journal
                    .save_tap(
                        "tap_progress.tap".into(),
                        serde_json::json!({"confirmed":true}),
                    )
                    .await
                    .map_err(|_| crate::Error::LandingStopped("incomplete tap landing".into()))?;
            }
            match &self.on_proof {
                TagChange::Unchanged => {}
                TagChange::Move(to) => {
                    self.tags.lock().unwrap().insert(tag.clone(), to.clone());
                }
                TagChange::Delete => {
                    self.tags.lock().unwrap().remove(tag);
                }
            }
            Ok(PublicationProof {
                assets: vec![format!("hgl-ai-{version}.tar.gz at {tag}")],
                taps: vec![format!("tap pull request for {version}")],
            })
        })
    }
}

/// A version release of `next` whose change landed on the fork as `m`.
pub(super) fn version(next: &str, m: &str) -> VersionRecord {
    let mut rest = Map::new();
    // A field the bump journal keeps for itself survives every write.
    rest.insert("pr".into(), serde_json::json!(41));
    VersionRecord {
        next: next.into(),
        tag: next.into(),
        landed: Some(m.into()),
        tree: None,
        release_commit: None,
        done: false,
        superseded: false,
        superseded_at: None,
        superseded_by: None,
        publication: None,
        rest,
    }
}

#[cfg(feature = "integration-tests")]
struct Fixture {
    h: Harness,
    port: ScriptedVersion,
}

#[cfg(feature = "integration-tests")]
impl Fixture {
    fn new() -> Self {
        let h = Harness::new();
        let port = ScriptedVersion::new(*h.now.lock().unwrap());
        Self { h, port }
    }

    async fn record_version(&self, rec: &VersionRecord) {
        let rev = self
            .h
            .store
            .load_version("alpha")
            .await
            .unwrap()
            .map_or(0, |(_, rev)| rev);
        self.h.store.save_version("alpha", rec, rev).await.unwrap();
    }

    async fn version(&self) -> VersionRecord {
        self.h.store.load_version("alpha").await.unwrap().unwrap().0
    }

    fn advance(&self, minutes: i64) {
        let now = self.h.advance(minutes);
        *self.port.now.lock().unwrap() = now;
    }

    async fn publish(&self) -> Result<VersionOutcome> {
        let now = *self.h.now.lock().unwrap();
        let opts = VersionOpts {
            repo: "alpha",
            owner: OWNER,
            holder: "publish-test",
            branch: "main",
            now,
        };
        publish_pass(
            &self.h.fork_port,
            &self.h.public_port,
            &self.h.store,
            &self.port,
            &self.h.alerts,
            &opts,
        )
        .await
    }

    async fn supersede(&self, v: &str) -> Result<VersionRecord> {
        let now = *self.h.now.lock().unwrap();
        let opts = VersionOpts {
            repo: "alpha",
            owner: OWNER,
            holder: "supersede-test",
            branch: "main",
            now,
        };
        supersede(&self.h.fork_port, &self.h.store, &self.port, &opts, v).await
    }

    /// Drive the release back of the bound version to confirmation; returns R.
    async fn release_back(&self) -> String {
        assert!(matches!(
            self.h.pass().await.unwrap(),
            PassOutcome::Waiting(_)
        ));
        let (id, r, _) = self.h.attempt().await;
        self.h.api.green(&id, &r);
        let out = self.h.pass().await.unwrap();
        assert!(matches!(out, PassOutcome::Released { .. }), "{out:?}");
        r
    }
}

#[cfg(feature = "integration-tests")]
#[tokio::test]
async fn release_pass_honours_the_reservation_and_rechecks_the_requested_version() {
    let f = Fixture::new();
    let m = &f.h.m;
    let mut bump = version("2026.12.1", m);
    let mut redirected = bump.clone();
    redirected.rest.insert(
        "public_target".into(),
        serde_json::json!({"git_digest":"another-destination"}),
    );
    f.record_version(&redirected).await;
    assert!(
        f.h.pass()
            .await
            .unwrap_err()
            .to_string()
            .contains("Git destinations")
    );
    assert!(f.h.record().await.attempt.is_none());
    bump.landed = None;
    f.record_version(&bump).await;
    assert!(
        f.h.pass()
            .await
            .unwrap_err()
            .to_string()
            .contains("reserved")
    );
    assert!(f.h.record().await.attempt.is_none());
    bump.landed = Some(m.clone());
    f.record_version(&bump).await;
    assert!(matches!(
        f.publish().await.unwrap(),
        VersionOutcome::NeedsReleaseBack(_)
    ));
    let mut opts = f.h.pass_opts("bound");
    opts.expected = Some((m, &bump.tag));
    let pass = || {
        super::release_pass(
            &f.h.fork_port,
            &f.h.public_port,
            &f.h.api,
            &f.h.store,
            &f.h.alerts,
            &opts,
        )
    };
    f.supersede(&bump.next).await.unwrap();
    assert!(pass().await.unwrap_err().to_string().contains("changed"));
    let replacement = version("2026.12.2", m);
    f.record_version(&replacement).await;
    assert!(pass().await.unwrap_err().to_string().contains("changed"));
    assert!(f.h.record().await.attempt.is_none());
    assert!(matches!(f.h.pass().await.unwrap(), PassOutcome::Waiting(_)));
    f.record_version(&bump).await;
    assert!(
        pass()
            .await
            .unwrap_err()
            .to_string()
            .contains("different bump")
    );
}

#[tokio::test]
async fn an_unlanded_patch_remains_resumable_after_refused_supersession() {
    use super::super::super::{port::providers_from_settings, store::MemoryReleaseStore};
    use crate::forge::version_only::{Part, Scheme, Source, VersionConfig};

    let opts = VersionOpts {
        repo: "alpha",
        owner: OWNER,
        holder: "supersede-test",
        branch: "main",
        now: DateTime::from_timestamp(1_700_000_000, 0).unwrap(),
    };
    let port = ScriptedVersion::new(opts.now);
    // No fork endpoint configured. Refusal must precede the fork lease.
    let fork = providers_from_settings(&crate::testutil::settings(), None, None).fork;
    let store = MemoryReleaseStore::new();
    let config = VersionConfig {
        source: None,
        scheme: Scheme::Semver,
        tag: "v{version}".into(),
        sources: vec![Source::File {
            path: "VERSION".into(),
        }],
    };
    let patch = || {
        let tags = port.tags.lock().unwrap();
        config
            .next(
                "1.2.3",
                tags.keys().map(String::as_str),
                opts.now.date_naive(),
                Some(Part::Patch),
            )
            .unwrap()
    };
    let plan: VersionRecord = serde_json::from_value(serde_json::json!({
        "name": opts.repo, "base": "a".repeat(40), "current": "1.2.3",
        "next": patch(), "tag": "v1.2.4", "head": null, "pr": null, "landed": null,
        "revision": 1, "created": opts.now, "merge_targets": [], "tag_intent": false, "tagged": false
    })).unwrap();
    let rev = store.save_version(opts.repo, &plan, 0).await.unwrap();
    let result = supersede(&fork, &store, &port, &opts, "1.2.4").await;

    // With main and tags unchanged, this number is still the next patch.
    // The bump must find the original unfinished intent at the same revision.
    assert_eq!(patch(), "1.2.4");
    let saved = store.load_version(opts.repo).await.unwrap().unwrap();
    assert_eq!(saved, (plan, rev));
    let err = result.unwrap_err().to_string();
    assert!(err.contains("has not landed"), "{err}");
}

#[tokio::test]
async fn supersession_requires_both_current_lease_and_version_revision() {
    use super::super::super::store::MemoryReleaseStore;
    let store = MemoryReleaseStore::new();
    let mut rec = version("2026.12.1", &"a".repeat(40));
    let rev = store.save_version("alpha", &rec, 0).await.unwrap();
    let old = store
        .acquire_release_lease("alpha", "old", None)
        .await
        .unwrap();
    old.confirm("superseding the version").await.unwrap();
    let current = store
        .take_over_release_lease("alpha", "new", "old", None)
        .await
        .unwrap();
    rec.done = true;
    rec.superseded = true;
    assert!(matches!(
        store.save_version_fenced("alpha", &rec, rev, &old).await,
        Err(crate::Error::LeaseLost(_))
    ));
    store
        .save_version_fenced("alpha", &rec, rev, &current)
        .await
        .unwrap();
    assert!(matches!(
        store
            .save_version_fenced("alpha", &rec, rev, &current)
            .await,
        Err(crate::Error::Bus(hgl_ai_bus::BusError::Conflict { .. }))
    ));
    current.release().await.unwrap();
}

/// FORGE-17: a change landed after the version change and before its release, in both
/// histories: the tag's tree is the version commit's, and the runs and assets are verified
/// at the release commit.
#[cfg(feature = "integration-tests")]
#[tokio::test]
async fn a_version_release_tags_r_with_m_tree_in_both_histories() {
    for history in [History::Full, History::Squash] {
        let f = Fixture::new();
        *f.h.history.lock().unwrap() = history;
        let m = f.h.m.clone();
        let mut missing = version("2026.12.1", &m);
        missing.rest.insert("missing_tap_grant".into(), true.into());
        f.record_version(&missing).await;
        assert!(
            f.publish()
                .await
                .unwrap_err()
                .to_string()
                .contains("missing tap grant")
        );
        assert_eq!(f.version().await, missing);
        f.record_version(&version("2026.12.1", &m)).await;
        let (after, _) = f.h.fork.merge_feature(
            "after-version",
            &[("later.txt", "later\n", "a later change")],
            "Merge pull request #2 from after-version",
        );

        let out = f.publish().await.unwrap();
        assert!(
            matches!(out, VersionOutcome::NeedsReleaseBack(_)),
            "{history}: {out:?}"
        );
        assert_eq!(
            f.version().await.tree,
            Some(f.h.fork.tree(&m)),
            "M's tree is recorded"
        );
        let r = f.release_back().await;
        assert_eq!(
            f.h.public.tree(&r),
            f.h.fork.tree(&m),
            "{history}: R has M's tree"
        );
        assert_ne!(f.h.public.tree(&r), f.h.fork.tree(&after));
        assert!(
            f.h.record()
                .await
                .tag_handoffs
                .iter()
                .any(|t| t.release_commit == r)
        );

        // The tag goes on R; with no run for 10 min the workflow is started on the tag.
        let out = f.publish().await.unwrap();
        assert!(matches!(out, VersionOutcome::Waiting(_)), "{out:?}");
        assert_eq!(f.port.tags.lock().unwrap().get("2026.12.1"), Some(&r));
        let rec = f.version().await;
        assert_eq!(rec.release_commit.as_deref(), Some(r.as_str()));
        let p = rec.publication.clone().unwrap();
        assert_eq!(p.release_commit, r);
        assert!(p.tag_push_started.is_some() && p.tag_confirmed_at.is_some());
        assert!(
            f.h.record().await.tag_handoffs.is_empty(),
            "the handoff is consumed"
        );
        assert_eq!(rec.rest.get("pr"), Some(&serde_json::json!(41)));
        f.advance(9);
        assert!(matches!(
            f.publish().await.unwrap(),
            VersionOutcome::Waiting(_)
        ));
        assert_eq!(f.port.dispatched(), 0, "runs are listed for 10 min first");
        f.advance(1);
        assert!(matches!(
            f.publish().await.unwrap(),
            VersionOutcome::Waiting(_)
        ));
        let dispatched = f.port.dispatches.lock().unwrap().clone();
        assert_eq!(
            dispatched,
            [("2026.12.1".to_string(), p.id.clone(), r.clone())]
        );

        let out = f.publish().await.unwrap();
        assert!(
            matches!(&out, VersionOutcome::Published { release_commit, .. } if *release_commit == r),
            "{out:?}"
        );
        assert_eq!(
            *f.port.verified.lock().unwrap(),
            std::slice::from_ref(&r),
            "verified at R"
        );
        let rec = f.version().await;
        assert!(rec.done);
        assert_eq!(rec.rest["tap_progress.tap"]["confirmed"], true);
        assert_eq!(rec.publication.unwrap().runs, [1]);
        assert!(matches!(
            f.publish().await.unwrap(),
            VersionOutcome::Nothing(_)
        ));
        assert_eq!(f.port.pushes.load(Ordering::SeqCst), 1);
        assert_eq!(f.h.alerts.count(), 0);

        // The next release back passes the later change, untagged.
        let r2 = f.release_back().await;
        assert_eq!(f.h.public.tree(&r2), f.h.fork.tree(&after));
        assert!(f.h.record().await.tag_handoffs.is_empty());
    }
}

/// FORGE-12: a run by push or by hand on the tag's ref at R is adopted and nothing is
/// dispatched; a failed run stops and alerts once until a re-run succeeds.
#[cfg(feature = "integration-tests")]
#[tokio::test]
async fn a_run_by_push_is_adopted_and_a_failed_run_alerts_once() {
    let f = Fixture::new();
    f.record_version(&version("2026.12.1", &f.h.m.clone()))
        .await;
    f.publish().await.unwrap();
    let r = f.release_back().await;
    assert!(matches!(
        f.publish().await.unwrap(),
        VersionOutcome::Waiting(_)
    ));
    let now = *f.h.now.lock().unwrap();
    f.port
        .add_run("2026.12.1", &r, "push", Some("failure"), now);
    // A green run at R on another ref is not this tag's.
    f.port.add_run("main", &r, "push", Some("success"), now);
    for _ in 0..2 {
        let out = f.publish().await.unwrap();
        assert!(matches!(out, VersionOutcome::Stopped(_)), "{out:?}");
    }
    assert_eq!(f.h.alerts.count(), 1, "one alert for the failed run");
    f.advance(30);
    assert!(matches!(
        f.publish().await.unwrap(),
        VersionOutcome::Stopped(_)
    ));
    assert_eq!(
        f.port.dispatched(),
        0,
        "a tag with a run is never dispatched"
    );
    // A re-run of the failed job succeeds; the next pass adopts it.
    f.port.runs.lock().unwrap()[0].run.conclusion = Some("success".into());
    let out = f.publish().await.unwrap();
    assert!(matches!(out, VersionOutcome::Published { .. }), "{out:?}");
    assert_eq!(f.port.dispatched(), 0);
}

/// FORGE-12: a dispatch whose request was lost and one whose answer was lost, each with the
/// run invisible at first, end with one run and no failed release.
#[cfg(feature = "integration-tests")]
#[tokio::test]
async fn a_lost_dispatch_request_or_answer_ends_with_one_run() {
    // The request is lost: the next dispatch waits out 10 min of listing.
    let f = Fixture::new();
    f.record_version(&version("2026.12.1", &f.h.m.clone()))
        .await;
    f.publish().await.unwrap();
    let r = f.release_back().await;
    f.publish().await.unwrap();
    f.advance(10);
    *f.port.dispatch.lock().unwrap() = Dispatch::LoseRequest;
    assert!(matches!(
        f.publish().await.unwrap(),
        VersionOutcome::Waiting(_)
    ));
    assert_eq!(f.port.dispatched(), 1);
    *f.port.dispatch.lock().unwrap() = Dispatch::Runs;
    f.advance(9);
    assert!(matches!(
        f.publish().await.unwrap(),
        VersionOutcome::Waiting(_)
    ));
    assert_eq!(f.port.dispatched(), 1, "no second dispatch within 10 min");
    f.advance(1);
    assert!(matches!(
        f.publish().await.unwrap(),
        VersionOutcome::Waiting(_)
    ));
    assert_eq!(f.port.dispatched(), 2);
    assert!(matches!(
        f.publish().await.unwrap(),
        VersionOutcome::Published { .. }
    ));
    assert_eq!((f.port.runs_seen(), f.h.alerts.count()), (1, 0));
    assert_eq!(f.port.tags.lock().unwrap().get("2026.12.1"), Some(&r));

    // The answer is lost and the run is seen 6 min later: it is adopted, not repeated.
    let f = Fixture::new();
    f.record_version(&version("2026.12.1", &f.h.m.clone()))
        .await;
    f.publish().await.unwrap();
    f.release_back().await;
    f.publish().await.unwrap();
    f.advance(10);
    *f.port.dispatch.lock().unwrap() = Dispatch::LoseAnswer { minutes: 6 };
    assert!(matches!(
        f.publish().await.unwrap(),
        VersionOutcome::Waiting(_)
    ));
    for _ in 0..5 {
        f.advance(1);
        assert!(matches!(
            f.publish().await.unwrap(),
            VersionOutcome::Waiting(_)
        ));
    }
    f.advance(1);
    assert!(matches!(
        f.publish().await.unwrap(),
        VersionOutcome::Published { .. }
    ));
    assert_eq!(
        (f.port.dispatched(), f.port.runs_seen(), f.h.alerts.count()),
        (1, 1, 0)
    );
}

/// FORGE-17: a version whose check fails every time is superseded by the owner, a seat's
/// request to supersede is refused, the next version releases and the first is never tagged.
#[cfg(feature = "integration-tests")]
#[tokio::test]
async fn the_owner_alone_supersedes_and_the_next_version_releases() {
    let f = Fixture::new();
    let m1 = f.h.m.clone();
    f.record_version(&version("2026.12.1", &m1)).await;
    assert!(matches!(
        f.publish().await.unwrap(),
        VersionOutcome::NeedsReleaseBack(_)
    ));
    // The candidate's check fails.
    assert!(matches!(f.h.pass().await.unwrap(), PassOutcome::Waiting(_)));
    let (id, r, _) = f.h.attempt().await;
    f.h.api.add_run(
        ".github/workflows/ci.yml",
        "push",
        &super::candidate_branch(&id),
        &r,
        "failure",
    );
    assert!(matches!(
        f.h.pass().await.unwrap(),
        PassOutcome::Failed { .. }
    ));

    // A seat's request is refused and changes nothing.
    *f.port.login.lock().unwrap() = "w24-bot".into();
    let before = f.version().await;
    let err = f.supersede("2026.12.1").await.unwrap_err().to_string();
    assert!(err.contains("only the owner"), "{err}");
    assert_eq!(f.version().await, before);
    // Nor may a seat push the tag.
    *f.port.login.lock().unwrap() = OWNER.into();
    let err = f.supersede("2026.12.0").await.unwrap_err().to_string();
    assert!(err.contains("not 2026.12.0"), "{err}");

    let rec = f.supersede("2026.12.1").await.unwrap();
    assert!(rec.superseded && rec.done);
    assert_eq!(rec.superseded_by.as_deref(), Some(OWNER));
    assert!(matches!(
        f.publish().await.unwrap(),
        VersionOutcome::Nothing(_)
    ));

    // The fix and the next version land on the fork; it releases and is tagged at its R.
    let m2 =
        f.h.fork
            .commit_file("file.txt", "fixed\n", "the fix and version 2026.12.2");
    f.record_version(&version("2026.12.2", &m2)).await;
    f.advance(24 * 60);
    assert!(matches!(
        f.publish().await.unwrap(),
        VersionOutcome::NeedsReleaseBack(_)
    ));
    let r2 = f.release_back().await;
    assert_eq!(f.h.public.tree(&r2), f.h.fork.tree(&m2));
    f.publish().await.unwrap();
    f.advance(10);
    f.publish().await.unwrap();
    assert!(matches!(
        f.publish().await.unwrap(),
        VersionOutcome::Published { .. }
    ));
    let tags = f.port.tags.lock().unwrap().clone();
    assert_eq!(tags.get("2026.12.2"), Some(&r2));
    assert!(
        !tags.contains_key("2026.12.1"),
        "the superseded version is never tagged"
    );
}

/// A version whose tag push has started is not superseded; a seat cannot push the tag.
#[cfg(feature = "integration-tests")]
#[tokio::test]
async fn a_tagged_version_is_not_superseded_and_a_seat_cannot_tag() {
    let f = Fixture::new();
    f.record_version(&version("2026.12.1", &f.h.m.clone()))
        .await;
    f.publish().await.unwrap();
    f.release_back().await;
    *f.port.login.lock().unwrap() = "w24-bot".into();
    let err = f.publish().await.unwrap_err().to_string();
    assert!(err.contains("owner's authorised step"), "{err}");
    assert!(f.port.tags.lock().unwrap().is_empty());
    *f.port.login.lock().unwrap() = OWNER.into();
    f.publish().await.unwrap();
    let err = f.supersede("2026.12.1").await.unwrap_err().to_string();
    assert!(err.contains("a tagged version is not superseded"), "{err}");
}

/// A tag naming another commit, or one removed after it was confirmed, is never replaced:
/// the pass stops and alerts once.
#[cfg(feature = "integration-tests")]
#[tokio::test]
async fn a_tag_elsewhere_or_removed_stops_and_alerts_once() {
    let f = Fixture::new();
    f.record_version(&version("2026.12.1", &f.h.m.clone()))
        .await;
    f.publish().await.unwrap();
    f.release_back().await;
    f.port
        .tags
        .lock()
        .unwrap()
        .insert("2026.12.1".into(), f.h.p.clone());
    for _ in 0..2 {
        assert!(matches!(
            f.publish().await.unwrap(),
            VersionOutcome::Stopped(_)
        ));
    }
    assert_eq!(
        (f.h.alerts.count(), f.port.pushes.load(Ordering::SeqCst)),
        (1, 0)
    );

    let f = Fixture::new();
    f.record_version(&version("2026.12.1", &f.h.m.clone()))
        .await;
    f.publish().await.unwrap();
    f.release_back().await;
    f.publish().await.unwrap();
    f.port.tags.lock().unwrap().clear();
    for _ in 0..2 {
        assert!(matches!(
            f.publish().await.unwrap(),
            VersionOutcome::Stopped(_)
        ));
    }
    assert_eq!(
        (f.h.alerts.count(), f.port.pushes.load(Ordering::SeqCst)),
        (1, 1)
    );
}

/// Arm a stop at the `point`-th version write from now, then pass until published.
#[cfg(feature = "integration-tests")]
async fn publish_through_stop(f: &Fixture, point: usize, after: bool) -> String {
    f.h.store.version_writes.store(0, Ordering::SeqCst);
    f.h.store.version_crash_at.store(point, Ordering::SeqCst);
    f.h.store.after.store(after, Ordering::SeqCst);
    for _ in 0..40 {
        match f.publish().await {
            Ok(VersionOutcome::NeedsReleaseBack(_)) => {
                f.release_back().await;
            }
            Ok(VersionOutcome::Published { release_commit, .. }) => return release_commit,
            // Stopped after the last write landed: the record already says published.
            Ok(VersionOutcome::Nothing(_)) if f.version().await.done => {
                return f.version().await.release_commit.unwrap();
            }
            Ok(VersionOutcome::Waiting(_)) | Err(_) => f.advance(5),
            Ok(other) => panic!("point {point} after {after}: {other:?}"),
        }
    }
    panic!("point {point} after {after}: unpublished")
}

/// One tag push and one dispatch; every verification was at R; nothing alerted.
#[cfg(feature = "integration-tests")]
fn assert_published_once(f: &Fixture, r: &str, label: &str) {
    assert_eq!(
        f.port
            .tags
            .lock()
            .unwrap()
            .get("2026.12.1")
            .map(String::as_str),
        Some(r)
    );
    assert_eq!(f.port.pushes.load(Ordering::SeqCst), 1, "{label}");
    assert_eq!(f.port.dispatched(), 1, "{label}");
    let verified = f.port.verified.lock().unwrap().clone();
    assert!(
        !verified.is_empty() && verified.iter().all(|v| v == r),
        "{label}"
    );
    assert_eq!(f.h.alerts.count(), 0, "{label}");
}

/// PC-10: stopped before and after each durable write of the publication, a restart
/// publishes once: one tag push, one dispatch, verified at R.
#[cfg(feature = "integration-tests")]
#[tokio::test]
async fn stopped_at_each_publication_write_a_restart_publishes_once() {
    // The writes of M's tree and of R, around the release back and the handoff.
    for point in [1, 2] {
        for after in [false, true] {
            let f = Fixture::new();
            f.record_version(&version("2026.12.1", &f.h.m.clone()))
                .await;
            let r = publish_through_stop(&f, point, after).await;
            assert_published_once(&f, &r, &format!("point {point} after {after}"));
        }
    }
    // The later writes reuse one release: R is stored, then each run starts from there.
    let f = Fixture::new();
    f.record_version(&version("2026.12.1", &f.h.m.clone()))
        .await;
    assert!(matches!(
        f.publish().await.unwrap(),
        VersionOutcome::NeedsReleaseBack(_)
    ));
    let r = f.release_back().await;
    f.h.store.version_writes.store(0, Ordering::SeqCst);
    f.h.store.version_crash_at.store(2, Ordering::SeqCst);
    f.h.store.after.store(false, Ordering::SeqCst);
    assert!(f.publish().await.is_err(), "stopped before the intent");
    let at_r = f.version().await;
    assert_eq!(
        (at_r.release_commit.as_deref(), at_r.publication.is_none()),
        (Some(r.as_str()), true)
    );
    let mut point = 1;
    loop {
        let mut reached = false;
        for after in [false, true] {
            let rev = f.h.store.load_version("alpha").await.unwrap().unwrap().1;
            f.h.store
                .inner
                .save_version("alpha", &at_r, rev)
                .await
                .unwrap();
            f.port.tags.lock().unwrap().clear();
            f.port.runs.lock().unwrap().clear();
            f.port.dispatches.lock().unwrap().clear();
            f.port.verified.lock().unwrap().clear();
            f.port.pushes.store(0, Ordering::SeqCst);
            let got = publish_through_stop(&f, point, after).await;
            assert_eq!(got, r);
            reached |= f.h.store.version_crash_at.load(Ordering::SeqCst) == 0;
            assert_published_once(&f, &r, &format!("later point {point} after {after}"));
        }
        if !reached {
            break;
        }
        point += 1;
    }
    assert!(
        point > 5,
        "intent, tag push, tag, dispatch, run and done were stop points ({point})"
    );
}

/// PC-11: two passes that read the same record before either writes start one dispatch;
/// the second's write is refused by the revision check.
#[cfg(feature = "integration-tests")]
#[tokio::test]
async fn two_passes_race_to_one_dispatch() {
    let f = Fixture::new();
    f.record_version(&version("2026.12.1", &f.h.m.clone()))
        .await;
    f.publish().await.unwrap();
    f.release_back().await;
    assert!(matches!(
        f.publish().await.unwrap(),
        VersionOutcome::Waiting(_)
    ));
    *f.port.dispatch.lock().unwrap() = Dispatch::LoseRequest;
    f.advance(10);
    let (a, b) = tokio::join!(f.publish(), f.publish());
    assert_eq!(f.port.dispatched(), 1, "{a:?} {b:?}");
    assert!(
        a.is_err() != b.is_err(),
        "one write is refused: {a:?} {b:?}"
    );
    assert_eq!(f.version().await.publication.unwrap().dispatches.len(), 1);
}

/// The bound version is released, never a later `main`, even when the history is squashed;
/// the release commit carries only M's trailer (FORGE-16's link back).
#[cfg(feature = "integration-tests")]
#[tokio::test]
async fn release_commit_names_only_m() {
    let f = Fixture::new();
    let m = f.h.m.clone();
    f.record_version(&version("2026.12.1", &m)).await;
    f.publish().await.unwrap();
    let r = f.release_back().await;
    let trailer = run_git(
        &f.h.public.bare,
        &[
            "log",
            "-1",
            "--format=%(trailers:key=Fork-Commit,valueonly)",
            &r,
        ],
    );
    assert_eq!(trailer.trim(), m);
}

#[tokio::test]
async fn resume_publication_without_replacing_tags_or_repeating_alerts() {
    use super::super::super::{port::LocalGitProvider, store::MemoryReleaseStore};
    let now = DateTime::from_timestamp(1_700_000_000, 0).unwrap();
    let opts = VersionOpts {
        repo: "alpha",
        owner: OWNER,
        holder: "test",
        branch: "main",
        now,
    };
    let unused = LocalGitProvider::new(OWNER.into(), String::new(), BTreeMap::new());
    let r = "c".repeat(40);
    let s = "d".repeat(40);
    for (initial, on_proof, expected) in [
        (&s, TagChange::Unchanged, Some(&s)),
        (&r, TagChange::Move(s.clone()), Some(&s)),
        (&r, TagChange::Delete, None),
        (&r, TagChange::Unchanged, Some(&r)),
    ] {
        let alerts = super::Alerts::default();
        let store = MemoryReleaseStore::new();
        let mut rec = version("2026.12.1", &"a".repeat(40));
        rec.tree = Some("b".repeat(40));
        rec.release_commit = Some(r.clone());
        store.save_version("alpha", &rec, 0).await.unwrap();
        let mut port = ScriptedVersion::new(now);
        port.on_proof = on_proof;
        port.tags
            .lock()
            .unwrap()
            .insert(rec.tag.clone(), initial.clone());
        port.add_run(&rec.tag, &r, "push", Some("success"), now);
        let resume = || publish_pass(&unused, &unused, &store, &port, &alerts, &opts);
        let first = resume().await.unwrap();
        let saved = store.load_version("alpha").await.unwrap().unwrap().0;
        let publication = saved.publication.as_ref().unwrap();
        if expected != Some(&r) {
            assert!(matches!(first, VersionOutcome::Stopped(_)), "{first:?}");
            assert_eq!(alerts.deliveries(), 1);
            assert_eq!(resume().await.unwrap(), first);
            assert_eq!((alerts.count(), alerts.deliveries()), (1, 1));
            assert!(!saved.done);
            assert!(publication.published_at.is_none());
            assert!(publication.assets.is_empty() && publication.taps.is_empty());
        } else {
            assert!(matches!(first, VersionOutcome::Published { .. }));
            assert!(matches!(
                resume().await.unwrap(),
                VersionOutcome::Nothing(_)
            ));
            assert!(saved.done && publication.published_at.is_some());
            assert_eq!(alerts.count(), 0);
        }
        assert_eq!(store.load_version("alpha").await.unwrap().unwrap().0, saved);
        if initial == &r {
            assert_eq!(
                port.verified.lock().unwrap().as_slice(),
                std::slice::from_ref(&r)
            );
            assert_eq!(saved.rest["tap_progress.tap"]["confirmed"], true);
        } else {
            assert!(port.verified.lock().unwrap().is_empty());
        }
        assert_eq!(port.tags.lock().unwrap().get(&rec.tag), expected);
        assert_eq!(port.pushes.load(Ordering::SeqCst), 0);
        assert_eq!(port.dispatched(), 0);
    }
}

#[tokio::test]
async fn resume_publication_after_losing_the_dispatch_request_or_answer() {
    use super::super::super::{port::LocalGitProvider, store::MemoryReleaseStore};
    let now = DateTime::from_timestamp(1_700_000_000, 0).unwrap();
    let unused = LocalGitProvider::new(OWNER.into(), String::new(), BTreeMap::new());
    for lost in [Dispatch::LoseRequest, Dispatch::LoseAnswer { minutes: 0 }] {
        let store = MemoryReleaseStore::new();
        let alerts = super::Alerts::default();
        let port = ScriptedVersion::new(now);
        let mut rec = version("2026.12.1", &"a".repeat(40));
        rec.tree = Some("b".repeat(40));
        rec.release_commit = Some("c".repeat(40));
        store.save_version("alpha", &rec, 0).await.unwrap();
        let resume = async |time| {
            *port.now.lock().unwrap() = time;
            let opts = VersionOpts {
                repo: "alpha",
                owner: OWNER,
                holder: "test",
                branch: "main",
                now: time,
            };
            publish_pass(&unused, &unused, &store, &port, &alerts, &opts)
                .await
                .unwrap()
        };
        assert!(matches!(resume(now).await, VersionOutcome::Waiting(_)));
        *port.dispatch.lock().unwrap() = lost;
        let later = now + ChronoDuration::hours(1);
        assert!(matches!(resume(later).await, VersionOutcome::Waiting(_)));
        *port.dispatch.lock().unwrap() = Dispatch::Runs;
        let restart = later + ChronoDuration::hours(1);
        if lost == Dispatch::LoseRequest {
            assert!(matches!(resume(restart).await, VersionOutcome::Waiting(_)));
        }
        assert!(matches!(
            resume(restart).await,
            VersionOutcome::Published { .. }
        ));
        assert_eq!(
            port.dispatched(),
            if lost == Dispatch::LoseRequest { 2 } else { 1 }
        );
        assert_eq!(port.pushes.load(Ordering::SeqCst), 1);
        assert_eq!(alerts.deliveries(), 0);
    }
}
