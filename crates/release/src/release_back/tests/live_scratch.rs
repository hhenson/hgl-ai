//! Integration tier (hgl-ai#305): slice 4b against the scratch repository of slice 1d (#828),
//! with FORGE-10's rulesets and the release App installed by the owner.
//!
//! Skipped unless these are set (no value is printed):
//! - `HGL_AI_SCRATCH_GIT_URL`: HTTPS clone URL of the scratch repository
//! - `HGL_AI_SCRATCH_API`, `HGL_AI_SCRATCH_OWNER`, `HGL_AI_SCRATCH_REPO`: its API base and name
//! - `HGL_AI_SCRATCH_RELEASE_TOKEN_FILE`: a release App installation token
//! - `HGL_AI_SCRATCH_COORD_TOKEN_FILE`: a token minted for the coordinator (the fleet App)
//! - `HGL_AI_SCRATCH_CHECK`: `workflow:job` required on candidates
#![cfg(feature = "integration-tests")]

use std::collections::BTreeMap;
use std::time::Duration;

use base64::Engine as _;
use hgl_ai_config::{ForgeProvider, ReleaseCheck, ResolvedRepo};

use super::super::git::{GitAuth, GitEndpoint, ReleaseWorkspace};
use super::super::port::{
    BoxFuture, MergeCommitHint, MergedPullRequest, ReleaseForgePort, read_token_file,
};
use super::super::promote::{PassOpts, PassOutcome, ReleaseAlerts, release_pass};
use super::super::public::GithubPublicProvider;
use super::super::store::MemoryReleaseStore;
use super::super::{History, PrepareOpts, ReleaseBackRecord};
use super::{GitFixture, ScriptedPort, test_identity};
use crate::Result;

struct Scratch {
    url: String,
    api: String,
    owner: String,
    repo: String,
    release_token: String,
    coord_token: String,
    check: ReleaseCheck,
}

fn scratch() -> Option<Scratch> {
    let var = |k: &str| std::env::var(k).ok().filter(|v| !v.trim().is_empty());
    let (workflow, job) = var("HGL_AI_SCRATCH_CHECK")?
        .split_once(':')
        .map(|(w, j)| (w.to_string(), j.to_string()))?;
    let s = Scratch {
        url: var("HGL_AI_SCRATCH_GIT_URL")?,
        api: var("HGL_AI_SCRATCH_API")?,
        owner: var("HGL_AI_SCRATCH_OWNER")?,
        repo: var("HGL_AI_SCRATCH_REPO")?,
        release_token: read_token_file(&var("HGL_AI_SCRATCH_RELEASE_TOKEN_FILE")?).ok()?,
        coord_token: read_token_file(&var("HGL_AI_SCRATCH_COORD_TOKEN_FILE")?).ok()?,
        check: ReleaseCheck { workflow, job },
    };
    Some(s)
}

fn endpoint(url: &str, token: &str) -> GitEndpoint {
    let encoded =
        base64::engine::general_purpose::STANDARD.encode(format!("x-access-token:{token}"));
    GitEndpoint {
        url: url.to_string(),
        auth: GitAuth::HttpAuthHeader(format!("Basic {encoded}")),
    }
}

struct PublicPort(GitEndpoint);

impl ReleaseForgePort for PublicPort {
    fn git_endpoint(&self, _repo: &str) -> Result<GitEndpoint> {
        Ok(self.0.clone())
    }

    fn merged_pull_requests<'a>(
        &'a self,
        _repo: &'a str,
        _merges: &'a [MergeCommitHint],
    ) -> BoxFuture<'a, Result<BTreeMap<String, MergedPullRequest>>> {
        Box::pin(async { Ok(BTreeMap::new()) })
    }
}

struct PrintAlerts;

impl ReleaseAlerts for PrintAlerts {
    fn alert<'a>(
        &'a self,
        repo: &'a str,
        _id: &'a str,
        body: &'a str,
    ) -> BoxFuture<'a, Result<()>> {
        eprintln!("alert {repo}: {body}");
        Box::pin(async { Ok(()) })
    }

    fn evidence_window(&self) -> std::time::Duration {
        hgl_ai_bus::NOTES_MAX_AGE
    }
}

/// FORGE-4 / FORGE-10: a token minted for the coordinator cannot update `main` or a candidate.
#[tokio::test]
async fn coordinator_token_cannot_update_main_or_a_candidate() {
    let Some(s) = scratch() else {
        eprintln!("skipped: the scratch repository of #828 is not configured");
        return;
    };
    let release = endpoint(&s.url, &s.release_token);
    let coord = endpoint(&s.url, &s.coord_token);
    let ws = ReleaseWorkspace::new().await.unwrap();
    let main = ws
        .fetch_branch(&release, "main", "refs/remotes/public/main")
        .await
        .unwrap()
        .expect("scratch main");
    let tree = ws.tree_of(&main).await.unwrap();
    let probe = ws
        .commit_tree(
            &tree,
            &[&main],
            "probe\n",
            &test_identity(),
            chrono::Utc::now(),
        )
        .await
        .unwrap();
    let branch = format!("refs/heads/release/candidate-probe-{}", &probe[..12]);
    assert!(
        ws.push_ref(&coord, &probe, &branch, Some(""))
            .await
            .is_err(),
        "coordinator created a candidate"
    );
    assert!(
        ws.push_ref(&coord, &probe, "refs/heads/main", Some(&main))
            .await
            .is_err(),
        "coordinator moved main"
    );
    ws.push_ref(&release, &probe, &branch, Some(""))
        .await
        .unwrap();
    assert!(
        ws.delete_ref(&coord, &branch, &probe).await.is_err(),
        "coordinator deleted a candidate"
    );
    ws.delete_ref(&release, &branch, &probe).await.unwrap();
    assert_eq!(
        ws.remote_ref(&release, "refs/heads/main")
            .await
            .unwrap()
            .as_deref(),
        Some(main.as_str())
    );
}

/// One release back against the scratch repository: candidate, hosted check, promotion.
#[tokio::test]
async fn one_release_pass_against_the_scratch_repository() {
    let Some(s) = scratch() else {
        eprintln!("skipped: the scratch repository of #828 is not configured");
        return;
    };
    let release = endpoint(&s.url, &s.release_token);
    let public_mirror = GitFixture::empty("scratch-mirror");
    let ws = ReleaseWorkspace::new().await.unwrap();
    let main = ws
        .fetch_branch(&release, "main", "refs/remotes/public/main")
        .await
        .unwrap()
        .expect("scratch main");
    ws.push_ref(
        &GitEndpoint::unauthenticated(public_mirror.url()),
        &main,
        "refs/heads/main",
        None,
    )
    .await
    .unwrap();
    // The fork starts at the scratch main (cut-over step 3, baseline B), then lands one change.
    let store = MemoryReleaseStore::new();
    let fork = GitFixture::new("scratch-fork");
    fork.seed_from(&public_mirror);
    fork.set_public(&main);
    store.set_record(&s.repo, ReleaseBackRecord::from_baseline(&main));
    fork.merge_feature(
        "probe",
        &[(
            "release-back-probe.txt",
            &format!("{}\n", chrono::Utc::now().timestamp()),
            "probe",
        )],
        "Merge pull request #1 from probe",
    );
    let fork_port = ScriptedPort::new([(
        Box::leak(s.repo.clone().into_boxed_str()) as &str,
        fork.url(),
    )]);
    let public_port = PublicPort(release);
    let api = GithubPublicProvider::new(
        &ResolvedRepo {
            repo: s.repo.clone(),
            profile_id: "scratch".into(),
            provider: ForgeProvider::Github,
            owner: s.owner.clone(),
            web_base: String::new(),
            api_base: s.api.clone(),
            clone_url: String::new(),
            legacy_github: false,
        },
        Some(s.coord_token.clone()),
    )
    .unwrap();
    let id = test_identity();
    let fleet = vec![s.repo.clone()];
    let pins = BTreeMap::new();
    let checks = vec![s.check.clone()];
    let builds = std::sync::Mutex::new(crate::builds::Verdict::Passed);
    let deadline = std::time::Instant::now() + Duration::from_secs(40 * 60);
    loop {
        let opts = PassOpts {
            builds: &builds,
            clock: &hgl_ai_bus::UtcClock,
            expected: None,
            prepare: PrepareOpts {
                repo: &s.repo,
                history: History::Full,
                identity: &id,
                now: chrono::Utc::now(),
                branch: "main",
                fleet_repos: &fleet,
                wrapper: "",
                wrapper_pins: &[],
                repo_pins: &pins,
                known_owners: &[],
                legacy_archive: None,
            },
            checks: &checks,
            reply_author: None,
            holder: "scratch-integration",
        };
        match release_pass(&fork_port, &public_port, &api, &store, &PrintAlerts, &opts)
            .await
            .unwrap()
        {
            PassOutcome::Released { release_commit, .. } => {
                let now_main = ws
                    .remote_ref(&public_port.0, "refs/heads/main")
                    .await
                    .unwrap();
                assert_eq!(now_main.as_deref(), Some(release_commit.as_str()));
                return;
            }
            PassOutcome::Waiting(why) if std::time::Instant::now() < deadline => {
                eprintln!("waiting: {why}");
                tokio::time::sleep(Duration::from_secs(30)).await;
            }
            other => panic!("scratch release ended {other:?}"),
        }
    }
}
