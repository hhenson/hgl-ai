use std::collections::BTreeMap;
#[cfg(feature = "integration-tests")]
use std::path::{Path, PathBuf};
#[cfg(feature = "integration-tests")]
use std::process::Command;
use std::sync::Mutex;

#[cfg(feature = "integration-tests")]
use chrono::{DateTime, TimeZone, Utc};
use hgl_ai_config::{
    CommitIdentity, Config, Forge, ForgeProfile, ForgeProvider, ForgeRepoOverride, ReleaseConfig,
    ReleaseRepoConfig,
};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

use super::git::GitAuth;
#[cfg(feature = "integration-tests")]
use super::git::GitEndpoint;
#[cfg(feature = "integration-tests")]
use super::port::LocalGitProvider;
#[cfg(feature = "integration-tests")]
use super::port::{BoxFuture, MergedPullRequest, extract_closed_issues, extract_pr_number};
use super::port::{
    ForgejoProvider, GithubProvider, IssueRef, MergeCommitHint, ReleaseForgePort,
    providers_from_settings,
};
#[cfg(feature = "integration-tests")]
use super::store::BusReleaseStore;
#[cfg(feature = "integration-tests")]
use super::store::{BumpBinding, IntakeRecord};
use super::store::{MemoryReleaseStore, ReleaseStore};
#[cfg(feature = "integration-tests")]
use super::{
    ConfirmedRelease, History, Manifest, PrepareOpts, ReleaseBackRecord, clean_title,
    ensure_baseline, plan_dry_run, prepare_release, write_baseline,
};
#[cfg(feature = "integration-tests")]
use crate::Result;
use crate::Settings;
use crate::exec::fake::FakeGh;
#[cfg(feature = "integration-tests")]
use hgl_ai_config::Pin;

mod live_scratch;
mod promote;
mod public;

#[cfg(feature = "integration-tests")]
fn fixed_time() -> DateTime<Utc> {
    Utc.with_ymd_and_hms(2026, 12, 3, 10, 0, 0).unwrap()
}

fn test_identity() -> CommitIdentity {
    CommitIdentity {
        name: "Fleet Release".into(),
        email: "release@example.invalid".into(),
    }
}

/// Local bare + working Git fixture for building fork and public histories.
#[cfg(feature = "integration-tests")]
struct GitFixture {
    _root: tempfile::TempDir,
    bare: PathBuf,
    work: PathBuf,
}

#[cfg(feature = "integration-tests")]
impl GitFixture {
    fn new(name: &str) -> Self {
        let root = tempfile::tempdir().unwrap();
        let bare = root.path().join(format!("{name}.git"));
        let work = root.path().join("work");
        std::fs::create_dir_all(&bare).unwrap();
        std::fs::create_dir_all(&work).unwrap();
        run_git(&bare, &["init", "--bare", "--quiet", "--template="]);
        run_git(&work, &["init", "--quiet", "--template="]);
        run_git(&work, &["checkout", "-qb", "main"]);
        run_git(&work, &["remote", "add", "origin", bare.to_str().unwrap()]);
        Self {
            _root: root,
            bare,
            work,
        }
    }

    /// Create an empty bare repository with no `main` branch.
    fn empty(name: &str) -> Self {
        let root = tempfile::tempdir().unwrap();
        let bare = root.path().join(format!("{name}.git"));
        let work = root.path().join("work");
        std::fs::create_dir_all(&bare).unwrap();
        std::fs::create_dir_all(&work).unwrap();
        run_git(&bare, &["init", "--bare", "--quiet", "--template="]);
        Self {
            _root: root,
            bare,
            work,
        }
    }

    fn url(&self) -> String {
        self.bare.to_str().unwrap().to_string()
    }

    fn commit_file(&self, path: &str, content: &str, msg: &str) -> String {
        let full = self.work.join(path);
        if let Some(parent) = full.parent() {
            std::fs::create_dir_all(parent).unwrap();
        }
        std::fs::write(full, content).unwrap();
        run_git(&self.work, &["add", path]);
        run_git(&self.work, &["commit", "-qm", msg]);
        let sha = run_git(&self.work, &["rev-parse", "HEAD"]);
        run_git(&self.work, &["push", "-q", "origin", "main"]);
        sha
    }

    /// Create a feature branch off `main`, add one or more commits, and merge `--no-ff` into `main`.
    fn merge_feature(
        &self,
        branch: &str,
        commits: &[(&str, &str, &str)],
        merge_msg: &str,
    ) -> (String, Vec<String>) {
        run_git(&self.work, &["checkout", "-qb", branch, "main"]);
        let mut shas = Vec::new();
        for (path, content, msg) in commits {
            let full = self.work.join(path);
            if let Some(parent) = full.parent() {
                std::fs::create_dir_all(parent).unwrap();
            }
            std::fs::write(full, content).unwrap();
            run_git(&self.work, &["add", path]);
            run_git(&self.work, &["commit", "-qm", msg]);
            shas.push(run_git(&self.work, &["rev-parse", "HEAD"]));
        }
        run_git(&self.work, &["checkout", "-q", "main"]);
        run_git(&self.work, &["merge", "--no-ff", "-qm", merge_msg, branch]);
        let merge_sha = run_git(&self.work, &["rev-parse", "HEAD"]);
        run_git(&self.work, &["push", "-q", "origin", "main"]);
        (merge_sha, shas)
    }

    /// Add a gitlink (mode 160000) and optional `.gitmodules` content on a feature branch and merge it.
    fn merge_submodule_pin_raw(
        &self,
        branch: &str,
        sub_path: &str,
        gitmodules: Option<&str>,
        sub_commit: &str,
        merge_msg: &str,
    ) -> String {
        run_git(&self.work, &["checkout", "-qb", branch, "main"]);
        if let Some(gm) = gitmodules {
            std::fs::write(self.work.join(".gitmodules"), gm).unwrap();
            run_git(&self.work, &["add", ".gitmodules"]);
        }
        run_git(
            &self.work,
            &[
                "update-index",
                "--add",
                "--cacheinfo",
                &format!("160000,{sub_commit},{sub_path}"),
            ],
        );
        run_git(&self.work, &["commit", "-qm", &format!("pin {sub_path}")]);
        run_git(&self.work, &["checkout", "-q", "main"]);
        run_git(&self.work, &["merge", "--no-ff", "-qm", merge_msg, branch]);
        let merge_sha = run_git(&self.work, &["rev-parse", "HEAD"]);
        run_git(&self.work, &["push", "-q", "origin", "main"]);
        merge_sha
    }

    fn merge_submodule_pin(
        &self,
        branch: &str,
        sub_path: &str,
        sub_url: &str,
        sub_commit: &str,
        merge_msg: &str,
    ) -> String {
        let gm = format!("[submodule \"{sub_path}\"]\n\tpath = {sub_path}\n\turl = {sub_url}\n");
        self.merge_submodule_pin_raw(branch, sub_path, Some(&gm), sub_commit, merge_msg)
    }

    fn seed_from(&self, other: &GitFixture) {
        run_git(
            &self.bare,
            &[
                "fetch",
                "-q",
                &other.url(),
                "refs/heads/main:refs/heads/main",
            ],
        );
        run_git(&self.work, &["fetch", "-q", "origin", "main"]);
        run_git(&self.work, &["reset", "--hard", "-q", "origin/main"]);
    }

    fn head(&self) -> String {
        run_git(&self.bare, &["rev-parse", "refs/heads/main"])
    }

    fn set_public(&self, rev: &str) {
        run_git(&self.bare, &["update-ref", "refs/heads/public", rev]);
    }

    fn public_ref(&self) -> Option<String> {
        let out = Command::new("git")
            .current_dir(&self.bare)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", self.bare.join("no-config"))
            .args(["rev-parse", "--verify", "--quiet", "refs/heads/public"])
            .output()
            .unwrap();
        if out.status.success() {
            Some(String::from_utf8(out.stdout).unwrap().trim().to_string())
        } else {
            None
        }
    }

    fn tree(&self, rev: &str) -> String {
        run_git(&self.bare, &["rev-parse", &format!("{rev}^{{tree}}")])
    }

    fn is_ancestor(&self, ancestor: &str, descendant: &str) -> bool {
        Command::new("git")
            .current_dir(&self.bare)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", self.bare.join("no-config"))
            .args(["merge-base", "--is-ancestor", ancestor, descendant])
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .unwrap()
            .success()
    }
}

#[cfg(feature = "integration-tests")]
fn run_git(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .current_dir(dir)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", dir.join("no-config"))
        .env("GIT_TERMINAL_PROMPT", "0")
        .args([
            "-c",
            "user.name=Test",
            "-c",
            "user.email=test@example.invalid",
            "-c",
            "commit.gpgSign=false",
        ])
        .args(args)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "git {args:?} failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8(out.stdout).unwrap().trim().to_string()
}

#[cfg(feature = "integration-tests")]
#[tokio::test]
async fn evicted_release_revision_recovers_the_checked_base_not_the_new_import() {
    let fork = GitFixture::new("config");
    let original = include_str!("../../../../release.toml");
    let base = fork.commit_file("release.toml", original, "checked configuration");
    fork.commit_file(
        "release.toml",
        &original.replace("merge = false", "merge = true"),
        "later defaults",
    );
    let endpoint = GitEndpoint::unauthenticated(fork.url());
    let recovered = super::git::ReleaseWorkspace::release_config_at_base(&endpoint, &base)
        .await
        .unwrap();
    assert_eq!(recovered, original);
    assert!(
        super::git::ReleaseWorkspace::release_config_at_base(&endpoint, &"a".repeat(40))
            .await
            .is_err()
    );
}

#[cfg(all(feature = "integration-tests", unix))]
#[tokio::test]
async fn evicted_release_revision_follows_only_in_tree_release_links_at_base() {
    use super::git::ReleaseWorkspace;
    let fork = GitFixture::new("linked-config");
    let link = fork.work.join("release.toml");
    let target = "config/release.toml";
    std::os::unix::fs::symlink(target, &link).unwrap();
    run_git(&fork.work, &["add", "release.toml"]);
    let original = include_str!("../../../../release.toml");
    let base = fork.commit_file(target, original, "checked linked configuration");
    fork.commit_file(target, "later defaults", "change link target contents");
    let endpoint = GitEndpoint::unauthenticated(fork.url());
    let recovered = ReleaseWorkspace::release_config_at_base(&endpoint, &base)
        .await
        .unwrap();
    assert_eq!(recovered, original);

    std::fs::remove_file(&link).unwrap();
    std::os::unix::fs::symlink("../outside.toml", &link).unwrap();
    run_git(&fork.work, &["add", "release.toml"]);
    let outside = fork.commit_file(target, original, "link outside the tree");
    assert!(
        ReleaseWorkspace::release_config_at_base(&endpoint, &outside)
            .await
            .is_err()
    );
}

/// Scripted `ReleaseForgePort` backed by local bare repositories and an in-memory PR table.
#[cfg(feature = "integration-tests")]
struct ScriptedPort {
    version_blocked: Mutex<bool>,
    closed_version: Mutex<Option<(u64, String, String)>>,
    urls: BTreeMap<String, String>,
    prs: Mutex<BTreeMap<(String, String), MergedPullRequest>>,
    strict_prs: bool,
}

#[cfg(feature = "integration-tests")]
impl ScriptedPort {
    fn new(urls: impl IntoIterator<Item = (&'static str, String)>) -> Self {
        Self {
            version_blocked: Mutex::new(false),
            closed_version: Mutex::new(None),
            urls: urls.into_iter().map(|(k, v)| (k.to_string(), v)).collect(),
            prs: Mutex::new(BTreeMap::new()),
            strict_prs: false,
        }
    }

    fn strict(mut self) -> Self {
        self.strict_prs = true;
        self
    }

    fn add_pr(&self, repo: &str, pr: MergedPullRequest) {
        self.prs
            .lock()
            .unwrap()
            .insert((repo.to_string(), pr.merge_commit.clone()), pr);
    }
}

#[cfg(feature = "integration-tests")]
impl ReleaseForgePort for ScriptedPort {
    fn check_version_blockers<'a>(&'a self, _repo: &'a str) -> BoxFuture<'a, Result<()>> {
        Box::pin(async move {
            if *self.version_blocked.lock().unwrap() {
                return Err(crate::invalid("open release-blocker"));
            }
            Ok(())
        })
    }

    fn closed_version_pull<'a>(
        &'a self,
        _repo: &'a str,
        number: u64,
        branch: &'a str,
        head: &'a str,
    ) -> BoxFuture<'a, Result<bool>> {
        Box::pin(async move {
            Ok(self
                .closed_version
                .lock()
                .unwrap()
                .as_ref()
                .is_some_and(|(n, b, h)| *n == number && b == branch && h == head))
        })
    }

    fn git_endpoint(&self, repo: &str) -> Result<GitEndpoint> {
        let url = self
            .urls
            .get(repo)
            .cloned()
            .ok_or_else(|| crate::invalid(format!("unknown test repo {repo}")))?;
        Ok(GitEndpoint::unauthenticated(url))
    }

    fn merged_pull_requests<'a>(
        &'a self,
        repo: &'a str,
        merges: &'a [MergeCommitHint],
    ) -> BoxFuture<'a, Result<BTreeMap<String, MergedPullRequest>>> {
        let mut out = BTreeMap::new();
        let guard = self.prs.lock().unwrap();
        for m in merges {
            if let Some(pr) = guard.get(&(repo.to_string(), m.sha.clone())) {
                out.insert(m.sha.clone(), pr.clone());
            } else if !self.strict_prs {
                out.insert(
                    m.sha.clone(),
                    MergedPullRequest {
                        number: extract_pr_number(repo, &m.subject, &m.message),
                        owner: None,
                        title: m.subject.clone(),
                        body: m.message.clone(),
                        merge_commit: m.sha.clone(),
                        author_seats: Vec::new(),
                        closes_issues: extract_closed_issues(repo, &m.message),
                    },
                );
            }
        }
        Box::pin(async move { Ok(out) })
    }
}

/// Simulate cut-over step 3 (§12.8): seed `public` from `fork`, record baseline `B`, and set
/// fork's `refs/heads/public` to `B`.
#[cfg(feature = "integration-tests")]
fn seed_cutover_baseline(
    repo: &str,
    fork: &GitFixture,
    public: &GitFixture,
    store: &MemoryReleaseStore,
) -> String {
    public.seed_from(fork);
    let b = fork.head();
    fork.set_public(&b);
    store.set_record(repo, ReleaseBackRecord::from_baseline(&b));
    b
}

/// Simulate confirming a prepared release onto the local bare `public` repository, moving fork
/// `refs/heads/public` to `R` (§12.6 step 7), and updating the hub store.
#[cfg(feature = "integration-tests")]
async fn confirm_on_public(
    prepared: &super::PreparedRelease,
    fork: &GitFixture,
    public: &GitFixture,
    store: &MemoryReleaseStore,
) {
    let ep = GitEndpoint::unauthenticated(public.url());
    prepared
        .workspace
        .push_ref(
            &ep,
            &prepared.plan.release_commit,
            "refs/heads/main",
            Some(&prepared.plan.base_release),
        )
        .await
        .unwrap();
    let fork_ep = GitEndpoint::unauthenticated(fork.url());
    prepared
        .workspace
        .push_ref(
            &fork_ep,
            &prepared.plan.release_commit,
            "refs/heads/public",
            fork.public_ref().as_deref().or(Some("")),
        )
        .await
        .unwrap();
    store.set_record(&prepared.plan.repo, prepared.plan.next_record.clone());
}

#[tokio::test]
#[cfg(feature = "integration-tests")]
async fn full_squash_full_trees_reachability_and_conflict_free() {
    let fork = GitFixture::new("alpha-fork");
    let public = GitFixture::new("alpha-public");

    let c0 = fork.commit_file("file.txt", "base\n", "initial import");
    let store = MemoryReleaseStore::new();
    seed_cutover_baseline("alpha", &fork, &public, &store);

    let fork_port = ScriptedPort::new([("alpha", fork.url())]);
    let public_port = ScriptedPort::new([("alpha", public.url())]);
    let id = test_identity();
    let fleet = vec!["alpha".to_string()];
    let repo_pins = BTreeMap::new();
    let opts = |history| PrepareOpts {
        repo: "alpha",
        history,
        identity: &id,
        now: fixed_time(),
        branch: "main",
        fleet_repos: &fleet,
        wrapper: "",
        wrapper_pins: &[],
        repo_pins: &repo_pins,
        known_owners: &[],
        legacy_archive: None,
    };

    // Release 1: full.
    let (m1, f1_commits) = fork.merge_feature(
        "feat-1",
        &[("file.txt", "line1\n", "change 1")],
        "Merge pull request #1 from feat-1",
    );
    let r1 = prepare_release(&fork_port, &public_port, &store, &opts(History::Full))
        .await
        .unwrap();
    assert_eq!(r1.plan.tree, fork.tree(&m1));
    assert_eq!(r1.plan.parents, vec![c0.clone(), m1.clone()]);
    confirm_on_public(&r1, &fork, &public, &store).await;
    assert_eq!(public.tree(&r1.plan.release_commit), fork.tree(&m1));

    // Release 2: squash.
    let (m2, f2_commits) = fork.merge_feature(
        "feat-2",
        &[
            ("file.txt", "line2-a\n", "change 2a"),
            ("file.txt", "line2-b\n", "change 2b"),
        ],
        "Merge pull request #2 from feat-2",
    );
    let r2 = prepare_release(&fork_port, &public_port, &store, &opts(History::Squash))
        .await
        .unwrap();
    assert_eq!(r2.plan.tree, fork.tree(&m2));
    assert_eq!(r2.plan.parents, vec![r1.plan.release_commit.clone()]);
    confirm_on_public(&r2, &fork, &public, &store).await;
    assert_eq!(public.tree(&r2.plan.release_commit), fork.tree(&m2));
    assert!(!public.is_ancestor(&m2, &r2.plan.release_commit));

    // Release 3: full after squash restores all fork commits to reachability.
    let (m3, f3_commits) = fork.merge_feature(
        "feat-3",
        &[("file.txt", "line3-fork-wins\n", "change 3")],
        "Merge pull request #3 from feat-3",
    );
    let r3 = prepare_release(&fork_port, &public_port, &store, &opts(History::Full))
        .await
        .unwrap();
    assert_eq!(r3.plan.tree, fork.tree(&m3));
    assert_eq!(
        r3.plan.parents,
        vec![r2.plan.release_commit.clone(), m3.clone()]
    );
    confirm_on_public(&r3, &fork, &public, &store).await;
    assert_eq!(public.tree(&r3.plan.release_commit), fork.tree(&m3));

    let final_public = public.head();
    for commit in std::iter::once(&c0)
        .chain([&m1, &m2, &m3])
        .chain(f1_commits.iter())
        .chain(f2_commits.iter())
        .chain(f3_commits.iter())
    {
        assert!(
            public.is_ancestor(commit, &final_public),
            "fork commit {commit} must be reachable from third release {final_public}"
        );
    }

    // Divergent conflicting file edit on public still releases cleanly with M's tree.
    let conflict_pub = GitFixture::new("conflict-pub");
    conflict_pub.seed_from(&public);
    let conflict_msg = format!("Conflicting hotfix\n\nFork-Commit: {m3}\n");
    let conflict_p =
        conflict_pub.commit_file("file.txt", "public-conflict-content\n", &conflict_msg);
    let (m4, _) = fork.merge_feature(
        "feat-4",
        &[("file.txt", "fork-conflict-content\n", "change 4")],
        "Merge pull request #4 from feat-4",
    );
    let conflict_pub_port = ScriptedPort::new([("alpha", conflict_pub.url())]);
    let conflict_store = MemoryReleaseStore::new();
    conflict_store.set_record(
        "alpha",
        ReleaseBackRecord {
            confirmed: Some(ConfirmedRelease {
                release_commit: conflict_p.clone(),
                fork_commit: m3.clone(),
                tree: conflict_pub.tree(&conflict_p),
                history: History::Full,
                attempt_id: None,
                tag: None,
                manifest: Manifest::default(),
                confirmed_at: None,
            }),
            ..Default::default()
        },
    );
    let r4 = prepare_release(
        &fork_port,
        &conflict_pub_port,
        &conflict_store,
        &opts(History::Full),
    )
    .await
    .unwrap();
    assert_eq!(r4.plan.base_release, conflict_p);
    assert_eq!(r4.plan.tree, fork.tree(&m4));
    assert_eq!(r4.plan.parents, vec![conflict_p, m4]);
}

#[tokio::test]
#[cfg(feature = "integration-tests")]
async fn two_attempts_same_parents_tree_and_manifest_have_different_commits() {
    let fork = GitFixture::new("beta-fork");
    let public = GitFixture::new("beta-public");
    fork.commit_file("a.txt", "v0\n", "init");
    let store = MemoryReleaseStore::new();
    seed_cutover_baseline("beta", &fork, &public, &store);
    let (m1, _) = fork.merge_feature(
        "feat-1",
        &[("a.txt", "v1\n", "change")],
        "Merge pull request #7 from feat-1",
    );

    let fork_port = ScriptedPort::new([("beta", fork.url())]);
    fork_port.add_pr(
        "beta",
        MergedPullRequest {
            number: Some(7),
            owner: Some("acme".into()),
            title: "Same change".into(),
            body: String::new(),
            merge_commit: m1,
            author_seats: vec!["w17".into()],
            closes_issues: vec![],
        },
    );
    let public_port = ScriptedPort::new([("beta", public.url())]);
    let id = test_identity();
    let fleet = vec!["beta".to_string()];
    let repo_pins = BTreeMap::new();
    let opts = PrepareOpts {
        repo: "beta",
        history: History::Full,
        identity: &id,
        now: fixed_time(),
        branch: "main",
        fleet_repos: &fleet,
        wrapper: "",
        wrapper_pins: &[],
        repo_pins: &repo_pins,
        known_owners: &[],
        legacy_archive: None,
    };

    let p1 = plan_dry_run(&fork_port, &public_port, &store, &opts)
        .await
        .unwrap();
    let p2 = plan_dry_run(&fork_port, &public_port, &store, &opts)
        .await
        .unwrap();

    assert_eq!(p1.parents, p2.parents);
    assert_eq!(p1.tree, p2.tree);
    assert_eq!(p1.manifest, p2.manifest);
    assert_ne!(p1.attempt_id, p2.attempt_id);
    assert_ne!(p1.release_commit, p2.release_commit);
}

#[tokio::test]
#[cfg(feature = "integration-tests")]
async fn squash_then_next_release_and_record_removal_use_fork_commit_trailer() {
    let fork = GitFixture::new("gamma-fork");
    let public = GitFixture::new("gamma-public");
    let c0 = fork.commit_file("a.txt", "0\n", "cutover");
    let store = MemoryReleaseStore::new();
    seed_cutover_baseline("gamma", &fork, &public, &store);

    let (m1, _) = fork.merge_feature(
        "f1",
        &[("a.txt", "1\n", "one")],
        "Merge pull request #10 from f1",
    );
    let fork_port = ScriptedPort::new([("gamma", fork.url())]);
    fork_port.add_pr(
        "gamma",
        MergedPullRequest {
            number: Some(10),
            owner: Some("acme".into()),
            title: "First feature".into(),
            body: "Fixes #101\nCloses #999".into(),
            merge_commit: m1.clone(),
            author_seats: vec!["w17".into()],
            closes_issues: vec![
                IssueRef {
                    owner: None,
                    repo: "gamma".into(),
                    number: 101,
                },
                IssueRef {
                    owner: None,
                    repo: "gamma".into(),
                    number: 999,
                },
            ],
        },
    );
    let public_port = ScriptedPort::new([("gamma", public.url())]);
    store.add_intake(IntakeRecord {
        origin: "gh:gamma#501".into(),
        repo: "gamma".into(),
        public_number: 501,
        forge_number: Some(101),
        is_issue: true,
    });
    store.add_intake(IntakeRecord {
        origin: "gh:gamma#502".into(),
        repo: "gamma".into(),
        public_number: 502,
        forge_number: Some(102),
        is_issue: true,
    });

    let id = test_identity();
    let fleet = vec!["gamma".to_string()];
    let repo_pins = BTreeMap::new();
    let opts = |history| PrepareOpts {
        repo: "gamma",
        history,
        identity: &id,
        now: fixed_time(),
        branch: "main",
        fleet_repos: &fleet,
        wrapper: "",
        wrapper_pins: &[],
        repo_pins: &repo_pins,
        known_owners: &[],
        legacy_archive: None,
    };

    let r1 = prepare_release(&fork_port, &public_port, &store, &opts(History::Squash))
        .await
        .unwrap();
    assert_eq!(r1.plan.base_fork_commit, c0);
    assert_eq!(r1.plan.manifest.entries.len(), 1);
    assert_eq!(r1.plan.manifest.entries[0].pr, Some(10));
    assert_eq!(r1.plan.manifest.fixes_public_issues, vec![501]);
    assert!(r1.plan.message.contains("gamma!10: First feature"));
    assert!(r1.plan.message.contains("Fixes #501"));
    assert!(!r1.plan.message.contains("Fixes #999"));
    assert!(r1.plan.message.contains(&format!("Fork-Commit: {m1}")));
    confirm_on_public(&r1, &fork, &public, &store).await;

    let (m2, _) = fork.merge_feature(
        "f2",
        &[("a.txt", "2\n", "two")],
        "Merge pull request #11 from f2",
    );
    fork_port.add_pr(
        "gamma",
        MergedPullRequest {
            number: Some(11),
            owner: Some("acme".into()),
            title: "Second feature".into(),
            body: "Fixes #102".into(),
            merge_commit: m2.clone(),
            author_seats: vec!["w15".into()],
            closes_issues: vec![IssueRef {
                owner: None,
                repo: "gamma".into(),
                number: 102,
            }],
        },
    );

    let r2 = plan_dry_run(&fork_port, &public_port, &store, &opts(History::Full))
        .await
        .unwrap();
    assert_eq!(r2.base_fork_commit, m1);
    assert_eq!(r2.manifest.entries.len(), 1);
    assert_eq!(r2.manifest.fixes_public_issues, vec![502]);
    assert!(!r2.message.contains("First feature"));
    assert!(!r2.message.contains("Fixes #501"));

    // Record removed: next release takes M-prev from Fork-Commit trailer and repeats nothing!
    store.remove_record("gamma");
    let r2_no_record = plan_dry_run(&fork_port, &public_port, &store, &opts(History::Full))
        .await
        .unwrap();
    assert_eq!(r2_no_record.base_fork_commit, m1);
    assert_eq!(r2_no_record.manifest.entries.len(), 1);
    assert_eq!(r2_no_record.manifest.fixes_public_issues, vec![502]);
    assert!(!r2_no_record.message.contains("First feature"));
    assert!(!r2_no_record.message.contains("Fixes #501"));

    // Record M-prev disagrees with trailer -> error.
    let mut bad_record = r1.plan.next_record.clone();
    bad_record.confirmed.as_mut().unwrap().fork_commit = c0.clone();
    store.set_record("gamma", bad_record);
    let err = plan_dry_run(&fork_port, &public_port, &store, &opts(History::Full))
        .await
        .unwrap_err()
        .to_string();
    assert!(err.contains("disagrees with Fork-Commit trailer"), "{err}");

    // Trailerless public main not contained in fork main -> error.
    let unrelated_pub = GitFixture::new("unrelated-pub");
    let unrelated_sha =
        unrelated_pub.commit_file("other.txt", "x\n", "unrelated commit without trailer");
    let unrelated_port = ScriptedPort::new([("gamma", unrelated_pub.url())]);
    store.remove_record("gamma");
    let err = plan_dry_run(&fork_port, &unrelated_port, &store, &opts(History::Full))
        .await
        .unwrap_err()
        .to_string();
    assert!(err.contains("disagrees with fork public branch"), "{err}");
    // Even if fork `public` pointed at unrelated_sha, restore check rejects uncontained tip.
    run_git(
        &fork.bare,
        &[
            "fetch",
            "-q",
            &unrelated_pub.url(),
            "+refs/heads/main:refs/heads/public",
        ],
    );
    assert_eq!(fork.public_ref().as_deref(), Some(unrelated_sha.as_str()));
    let err = plan_dry_run(&fork_port, &unrelated_port, &store, &opts(History::Full))
        .await
        .unwrap_err()
        .to_string();
    assert!(err.contains("is not contained in fork main"), "{err}");
}

/// Findings 2 & 8:
/// - Downstream pinned to already-public commit -> dependency squash IS allowed (even when
///   configured in `repo_pins`/`wrapper_pins`).
/// - Downstream pinned to unreleased commit -> dependency squash is REFUSED.
/// - Downstream pinned to commit omitted by earlier squash -> downstream release is REFUSED
///   until a full release of dependency AT THE SAME FORK TIP repairs reachability (Finding 8).
#[tokio::test]
#[cfg(feature = "integration-tests")]
async fn pins_downstream_public_vs_unreleased_and_same_tip_full_repair() {
    let dep_fork = GitFixture::new("dep-fork");
    let dep_pub = GitFixture::new("dep-public");
    let store = MemoryReleaseStore::new();
    let d0 = dep_fork.commit_file("lib.rs", "v0\n", "dep init");
    seed_cutover_baseline("dep", &dep_fork, &dep_pub, &store);

    let app_fork = GitFixture::new("app-fork");
    let app_pub = GitFixture::new("app-public");
    app_fork.commit_file("main.rs", "v0\n", "app init");
    app_fork.merge_submodule_pin(
        "init-pin",
        "deps/dep",
        &dep_pub.url(),
        &d0,
        "Merge pull request #1 from init-pin",
    );
    seed_cutover_baseline("app", &app_fork, &app_pub, &store);

    // dep lands fork commit d1 while app STILL pins d0 (already on dep_pub!).
    let (d1, _) = dep_fork.merge_feature(
        "dep-feat-1",
        &[("lib.rs", "v1\n", "dep v1")],
        "Merge pull request #2 from dep-feat-1",
    );

    let fork_port = ScriptedPort::new([("dep", dep_fork.url()), ("app", app_fork.url())]);
    let public_port = ScriptedPort::new([("dep", dep_pub.url()), ("app", app_pub.url())]);
    let id = test_identity();
    let fleet = vec!["dep".to_string(), "app".to_string()];
    // Even with explicit config pins declared, squash checks the ACTUAL downstream gitlink SHA!
    let repo_pins = BTreeMap::from([(
        "app".to_string(),
        BTreeMap::from([("deps/dep".to_string(), "dep".to_string())]),
    )]);
    let wrapper_pins = vec![Pin {
        path: "deps/dep".into(),
        repo: Some("dep".into()),
        from: None,
        submodule: None,
    }];
    let opts = |repo: &'static str, history| PrepareOpts {
        repo,
        history,
        identity: &id,
        now: fixed_time(),
        branch: "main",
        fleet_repos: &fleet,
        wrapper: "app",
        wrapper_pins: &wrapper_pins,
        repo_pins: &repo_pins,
        known_owners: &[],
        legacy_archive: None,
    };

    // Finding 2: app pins d0 which IS on dep's confirmed public release -> squash of dep ALLOWED!
    let r_dep_sq = prepare_release(
        &fork_port,
        &public_port,
        &store,
        &opts("dep", History::Squash),
    )
    .await
    .unwrap();
    confirm_on_public(&r_dep_sq, &dep_fork, &dep_pub, &store).await;
    assert!(!dep_pub.is_ancestor(&d1, &r_dep_sq.plan.release_commit));

    // Now app updates its fork pin to d1 (which the earlier squash left unreachable on public!).
    app_fork.merge_submodule_pin(
        "bump-pin-d1",
        "deps/dep",
        &dep_pub.url(),
        &d1,
        "Merge pull request #3 from bump-pin-d1",
    );

    // 1. app release REFUSED because d1 is unreachable from dep's confirmed public squash!
    let err = plan_dry_run(
        &fork_port,
        &public_port,
        &store,
        &opts("app", History::Full),
    )
    .await
    .unwrap_err()
    .to_string();
    assert!(
        err.contains("not reachable from dep's last confirmed release"),
        "{err}"
    );

    // 2. dep squash REFUSED while app pins unreleased d1 (even if dep lands d2).
    let err = plan_dry_run(
        &fork_port,
        &public_port,
        &store,
        &opts("dep", History::Squash),
    )
    .await
    .unwrap_err()
    .to_string();
    assert!(
        err.contains("already released") || err.contains("cannot squash"),
        "{err}"
    );

    // 3. Finding 8: dep runs FULL release at the SAME fork tip d1 (no new fork commit!)
    //    -> ALLOWED with empty manifest; second parent restores d1 to public reachability!
    let r_dep_repair = prepare_release(
        &fork_port,
        &public_port,
        &store,
        &opts("dep", History::Full),
    )
    .await
    .unwrap();
    assert_eq!(r_dep_repair.plan.fork_commit, d1);
    assert_eq!(r_dep_repair.plan.base_fork_commit, d1);
    assert!(r_dep_repair.plan.manifest.entries.is_empty());
    assert_eq!(
        r_dep_repair.plan.parents,
        vec![r_dep_sq.plan.release_commit.clone(), d1.clone()]
    );
    confirm_on_public(&r_dep_repair, &dep_fork, &dep_pub, &store).await;
    assert!(dep_pub.is_ancestor(&d1, &r_dep_repair.plan.release_commit));

    // A second full release at the same tip d1 (already reachable!) is now refused.
    let err = plan_dry_run(
        &fork_port,
        &public_port,
        &store,
        &opts("dep", History::Full),
    )
    .await
    .unwrap_err()
    .to_string();
    assert!(err.contains("already released"), "{err}");

    // 4. Now app release SUCCEEDS because d1 is reachable from r_dep_repair!
    let r_app = plan_dry_run(
        &fork_port,
        &public_port,
        &store,
        &opts("app", History::Full),
    )
    .await
    .unwrap();
    assert_eq!(r_app.checked_pins.len(), 1);
    assert_eq!(r_app.checked_pins[0].commit, d1);
    assert_eq!(
        r_app.checked_pins[0].public_release,
        r_dep_repair.plan.release_commit
    );

    // 5. If dep lands d2 and app pins d2 (unreleased), dep squash REFUSES!
    let (d2, _) = dep_fork.merge_feature(
        "dep-feat-2",
        &[("lib.rs", "v2\n", "dep v2")],
        "Merge pull request #4 from dep-feat-2",
    );
    app_fork.merge_submodule_pin(
        "bump-pin-d2",
        "deps/dep",
        &dep_pub.url(),
        &d2,
        "Merge pull request #5 from bump-pin-d2",
    );
    let err = plan_dry_run(
        &fork_port,
        &public_port,
        &store,
        &opts("dep", History::Squash),
    )
    .await
    .unwrap_err()
    .to_string();
    assert!(
        err.contains("cannot squash dep") && err.contains("not reachable"),
        "{err}"
    );
}

/// Finding 1: incomplete pin inventories (downstream with no fork main, inline comment in
/// `.gitmodules`, or gitlink missing `.gitmodules` entry) MUST be enforced / refused.
#[tokio::test]
#[cfg(feature = "integration-tests")]
async fn incomplete_pin_inventory_and_gitmodules_inline_comment_enforced() {
    let dep_fork = GitFixture::new("dep1-fork");
    let dep_pub = GitFixture::new("dep1-pub");
    let store = MemoryReleaseStore::new();
    dep_fork.commit_file("lib.rs", "v0\n", "init");
    seed_cutover_baseline("dep", &dep_fork, &dep_pub, &store);
    let (d1, _) = dep_fork.merge_feature(
        "d1",
        &[("lib.rs", "v1\n", "v1")],
        "Merge pull request #1 from d1",
    );

    // 1a. Downstream repo exists in fleet_repos with NO fork `main` -> squash MUST refuse!
    let empty_app_fork = GitFixture::empty("empty-app-fork");
    let empty_app_pub = GitFixture::empty("empty-app-pub");
    let fork_port = ScriptedPort::new([("dep", dep_fork.url()), ("app", empty_app_fork.url())]);
    let pub_port = ScriptedPort::new([("dep", dep_pub.url()), ("app", empty_app_pub.url())]);
    let id = test_identity();
    let fleet = vec!["dep".to_string(), "app".to_string()];
    let repo_pins = BTreeMap::new();
    let opts = |repo: &'static str, history| PrepareOpts {
        repo,
        history,
        identity: &id,
        now: fixed_time(),
        branch: "main",
        fleet_repos: &fleet,
        wrapper: "",
        wrapper_pins: &[],
        repo_pins: &repo_pins,
        known_owners: &[],
        legacy_archive: None,
    };
    let err = plan_dry_run(&fork_port, &pub_port, &store, &opts("dep", History::Squash))
        .await
        .unwrap_err()
        .to_string();
    assert!(err.contains("incomplete pin inventory"), "{err}");

    // 1b. Valid Git inline comment in `.gitmodules` path (`path = deps/dep # comment`)
    //     MUST be resolved via Git's own config parser and refuse unpublished pin!
    let app_fork = GitFixture::new("app-comment-fork");
    let app_pub = GitFixture::new("app-comment-pub");
    app_fork.commit_file("main.rs", "v0\n", "init");
    seed_cutover_baseline("app", &app_fork, &app_pub, &store);
    let gm_with_comment = format!(
        "[submodule \"deps/dep\"]\n\tpath = deps/dep # inline git config comment\n\turl = {} ; another comment\n",
        dep_pub.url()
    );
    app_fork.merge_submodule_pin_raw(
        "pin-comment",
        "deps/dep",
        Some(&gm_with_comment),
        &d1,
        "Merge pull request #2 from pin-comment",
    );
    let fork_port2 = ScriptedPort::new([("dep", dep_fork.url()), ("app", app_fork.url())]);
    let pub_port2 = ScriptedPort::new([("dep", dep_pub.url()), ("app", app_pub.url())]);
    let err = plan_dry_run(&fork_port2, &pub_port2, &store, &opts("app", History::Full))
        .await
        .unwrap_err()
        .to_string();
    assert!(
        err.contains("not reachable from dep's last confirmed release"),
        "expected inline-comment .gitmodules pin to be caught, got: {err}"
    );

    // 1c. Gitlink with NO `.gitmodules` entry and NO pin mapping MUST refuse (incomplete inventory).
    let app_bare = GitFixture::new("app-nomod-fork");
    let app_bare_pub = GitFixture::new("app-nomod-pub");
    app_bare.commit_file("main.rs", "v0\n", "init");
    seed_cutover_baseline("app", &app_bare, &app_bare_pub, &store);
    app_bare.merge_submodule_pin_raw(
        "pin-no-gm",
        "deps/unknown",
        None,
        &d1,
        "Merge pull request #3 from pin-no-gm",
    );
    let fork_port3 = ScriptedPort::new([("dep", dep_fork.url()), ("app", app_bare.url())]);
    let pub_port3 = ScriptedPort::new([("dep", dep_pub.url()), ("app", app_bare_pub.url())]);
    let err = plan_dry_run(&fork_port3, &pub_port3, &store, &opts("app", History::Full))
        .await
        .unwrap_err()
        .to_string();
    assert!(err.contains("incomplete pin inventory"), "{err}");
}

/// Finding 3 + FORGE-17: bound version commit stays bound even when an unconfirmed candidate
/// `release_commit` is recorded in `HGL_BUILD/bump.<repo>`.
#[tokio::test]
#[cfg(feature = "integration-tests")]
async fn bound_version_commit_caps_m_until_confirmed_or_superseded() {
    let fork = GitFixture::new("delta-fork");
    let public = GitFixture::new("delta-public");
    let store = MemoryReleaseStore::new();
    fork.commit_file("version.txt", "1.0.0\n", "init");
    seed_cutover_baseline("delta", &fork, &public, &store);

    let (m_ver, _) = fork.merge_feature(
        "bump-2",
        &[("version.txt", "2.0.0\n", "bump to 2.0.0")],
        "Merge pull request #20 from bump-2",
    );
    let (m_after, _) = fork.merge_feature(
        "after-2",
        &[("extra.txt", "post-release\n", "post-version change")],
        "Merge pull request #21 from after-2",
    );

    let fork_port = ScriptedPort::new([("delta", fork.url())]);
    let public_port = ScriptedPort::new([("delta", public.url())]);
    // Finding 3 regression: candidate R is recorded in bump.release_commit, but public is
    // still at P and done/superseded are both false -> MUST keep M bound to m_ver!
    store.set_bump(
        "delta",
        BumpBinding {
            name: None,
            base: None,
            head: None,
            pr: None,
            target: None,
            public_target: None,
            next: "2.0.0".into(),
            tag: "v2.0.0".into(),
            landed: Some(m_ver.clone()),
            tree: Some(fork.tree(&m_ver)),
            release_commit: Some("a".repeat(40)),
            done: false,
            superseded: false,
        },
    );

    let id = test_identity();
    let fleet = vec!["delta".to_string()];
    let repo_pins = BTreeMap::new();
    let opts = |history| PrepareOpts {
        repo: "delta",
        history,
        identity: &id,
        now: fixed_time(),
        branch: "main",
        fleet_repos: &fleet,
        wrapper: "",
        wrapper_pins: &[],
        repo_pins: &repo_pins,
        known_owners: &[],
        legacy_archive: None,
    };

    for history in [History::Full, History::Squash] {
        let plan = plan_dry_run(&fork_port, &public_port, &store, &opts(history))
            .await
            .unwrap();
        assert_eq!(plan.fork_commit, m_ver, "history={history}");
        assert_eq!(plan.tree, fork.tree(&m_ver), "history={history}");
        assert_ne!(plan.tree, fork.tree(&m_after), "history={history}");
        assert_eq!(
            plan.version.as_ref().map(|v| v.version.as_str()),
            Some("2.0.0")
        );
        assert_eq!(plan.manifest.entries.len(), 1);
        assert_eq!(plan.manifest.entries[0].pr, Some(20));
        assert!(!plan.message.contains("delta!21"));
    }

    // Superseded lifts the bar.
    store.set_bump(
        "delta",
        BumpBinding {
            name: None,
            base: None,
            head: None,
            pr: None,
            target: None,
            public_target: None,
            next: "2.0.0".into(),
            tag: "v2.0.0".into(),
            landed: Some(m_ver.clone()),
            tree: Some(fork.tree(&m_ver)),
            release_commit: Some("a".repeat(40)),
            done: false,
            superseded: true,
        },
    );
    let r_superseded = plan_dry_run(&fork_port, &public_port, &store, &opts(History::Full))
        .await
        .unwrap();
    assert_eq!(r_superseded.fork_commit, m_after);
    assert!(r_superseded.version.is_none());

    // Confirm release of m_ver -> bar lifts on confirmation, next release advances to m_after!
    store.set_bump(
        "delta",
        BumpBinding {
            name: None,
            base: None,
            head: None,
            pr: None,
            target: None,
            public_target: None,
            next: "2.0.0".into(),
            tag: "v2.0.0".into(),
            landed: Some(m_ver.clone()),
            tree: Some(fork.tree(&m_ver)),
            release_commit: Some("a".repeat(40)),
            done: false,
            superseded: false,
        },
    );
    let r_ver = prepare_release(&fork_port, &public_port, &store, &opts(History::Full))
        .await
        .unwrap();
    confirm_on_public(&r_ver, &fork, &public, &store).await;
    let r_next = plan_dry_run(&fork_port, &public_port, &store, &opts(History::Full))
        .await
        .unwrap();
    assert_eq!(r_next.fork_commit, m_after);
    assert_eq!(r_next.manifest.entries.len(), 1);
    assert_eq!(r_next.manifest.entries[0].pr, Some(21));
}

/// Finding 6 + title sanitization: cross-repo `Fixes beta!77` / `Fixes org/beta#77` in an
/// `alpha` PR MUST NOT emit `Fixes #<alpha's public issue>`, while `Fixes alpha!77` and
/// `Fixes #77` DO; `[skip ci]`, `skip-checks:`, forged trailers, and bare `#999` in titles
/// are cleaned.
#[tokio::test]
#[cfg(feature = "integration-tests")]
async fn cross_repo_fixes_and_title_sanitization() {
    assert_eq!(clean_title("Fix parser [skip ci]"), "Fix parser");
    assert_eq!(clean_title("[CI SKIP] Add tests [no ci]"), "Add tests");
    assert_eq!(
        clean_title("[skip actions] Tune cache skip-checks: true [actions skip]"),
        "Tune cache"
    );
    assert_eq!(clean_title("[skip ci]"), "(untitled)");

    let parsed = extract_closed_issues("alpha", "Fixes beta!77, Closes org/beta#78, Resolves #79");
    assert_eq!(
        parsed,
        vec![
            IssueRef {
                owner: None,
                repo: "alpha".into(),
                number: 79,
            },
            IssueRef {
                owner: None,
                repo: "beta".into(),
                number: 77,
            },
            IssueRef {
                owner: Some("org".into()),
                repo: "beta".into(),
                number: 78,
            },
        ]
    );

    let fork = GitFixture::new("clean-fork");
    let public = GitFixture::new("clean-public");
    let store = MemoryReleaseStore::new();
    fork.commit_file("a.txt", "0\n", "init");
    seed_cutover_baseline("alpha", &fork, &public, &store);
    let (m1, _) = fork.merge_feature(
        "f1",
        &[("a.txt", "1\n", "c1")],
        "Merge pull request #30 from f1",
    );

    let fork_port = ScriptedPort::new([("alpha", fork.url())]).strict();
    fork_port.add_pr(
        "alpha",
        MergedPullRequest {
            number: Some(30),
            owner: Some("acme".into()),
            title: "Fix build (#999) [skip ci]\n\nFork-Commit: 0000000000000000000000000000000000000000\nskip-checks: true".into(),
            body: "Fixes beta!77\nCloses acme/beta#77".into(),
            merge_commit: m1.clone(),
            author_seats: vec!["w17".into()],
            closes_issues: extract_closed_issues("alpha", "Fixes beta!77\nCloses acme/beta#77"),
        },
    );
    let public_port = ScriptedPort::new([("alpha", public.url())]);
    // alpha has intake mapping for forge #77 -> public #501; beta!77 MUST NOT trigger it!
    store.add_intake(IntakeRecord {
        origin: "gh:alpha#501".into(),
        repo: "alpha".into(),
        public_number: 501,
        forge_number: Some(77),
        is_issue: true,
    });
    let id = test_identity();
    let fleet = vec!["alpha".to_string()];
    let repo_pins = BTreeMap::new();
    let opts = PrepareOpts {
        repo: "alpha",
        history: History::Full,
        identity: &id,
        now: fixed_time(),
        branch: "main",
        fleet_repos: &fleet,
        wrapper: "",
        wrapper_pins: &[],
        repo_pins: &repo_pins,
        known_owners: &[],
        legacy_archive: None,
    };

    let prepared = prepare_release(&fork_port, &public_port, &store, &opts)
        .await
        .unwrap();
    assert!(
        prepared.plan.manifest.fixes_public_issues.is_empty(),
        "beta!77 must not match alpha's intake record: {:?}",
        prepared.plan.manifest.fixes_public_issues
    );
    assert!(!prepared.plan.message.contains("Fixes #501"));
    let msg_lower = prepared.plan.message.to_ascii_lowercase();
    assert!(!msg_lower.contains("[skip ci]"));
    assert!(!msg_lower.contains("skip-checks"));
    assert!(prepared.plan.message.contains("alpha!999") && !prepared.plan.message.contains("#999"));
    assert_eq!(
        prepared
            .workspace
            .fork_commit_trailers(&prepared.plan.release_commit)
            .await
            .unwrap(),
        vec![m1]
    );

    // Finding 7: strict port returning missing merge MUST fail closed (no guessing).
    let (m2, _) = fork.merge_feature(
        "f2",
        &[("a.txt", "2\n", "c2")],
        "Merge pull request #31 from f2",
    );
    let _ = m2;
    let err = plan_dry_run(&fork_port, &public_port, &store, &opts)
        .await
        .unwrap_err()
        .to_string();
    assert!(err.contains("incomplete metadata"), "{err}");
}

/// Finding 4: per-repo named-profile & private credential isolation across distinct hosts,
/// owners, public destination, and URL-only overrides.
#[test]
fn per_repo_profile_and_credential_isolation() {
    let dir = tempfile::tempdir().unwrap();
    let internal_tok = dir.path().join("internal.tok");
    let partner_tok = dir.path().join("partner.tok");
    let public_tok = dir.path().join("public.tok");
    std::fs::write(&internal_tok, "internal-secret\n").unwrap();
    std::fs::write(&partner_tok, "partner-secret\n").unwrap();
    std::fs::write(&public_tok, "public-secret\n").unwrap();

    let mut cfg = Config::new("test-host");
    cfg.github.repos = vec!["alpha".into(), "beta".into(), "gamma".into()];
    cfg.forge = Some(Forge {
        default_profile: Some("internal".into()),
        profiles: BTreeMap::from([
            (
                "internal".into(),
                ForgeProfile {
                    provider: ForgeProvider::Forgejo,
                    owner: "acme-fork".into(),
                    web_base: "https://forge.example.invalid/forge".into(),
                    api_base: "https://forge.example.invalid/forge/api/v1".into(),
                    clone_url: "https://forge.example.invalid/forge/{owner}/{repo}.git".into(),
                },
            ),
            (
                "partner".into(),
                ForgeProfile {
                    provider: ForgeProvider::Github,
                    owner: "partner-org".into(),
                    web_base: "https://ghe.example.invalid".into(),
                    api_base: "https://ghe.example.invalid/api/v3".into(),
                    clone_url: "https://ghe.example.invalid/{owner}/{repo}.git".into(),
                },
            ),
            (
                "public".into(),
                ForgeProfile {
                    provider: ForgeProvider::Github,
                    owner: "acme-public".into(),
                    web_base: "https://public.example.invalid".into(),
                    api_base: "https://api.public.example.invalid".into(),
                    clone_url: "https://public.example.invalid/{owner}/{repo}.git".into(),
                },
            ),
        ]),
        repos: BTreeMap::from([(
            "beta".into(),
            ForgeRepoOverride {
                profile: Some("partner".into()),
                owner: Some("beta-owner".into()),
            },
        )]),
        ..Default::default()
    });
    cfg.release = Some(ReleaseConfig {
        profile: Some("public".into()),
        identity: Some(test_identity()),
        credentials: BTreeMap::from([
            (
                "internal".into(),
                internal_tok.to_str().unwrap().to_string(),
            ),
            ("partner".into(), partner_tok.to_str().unwrap().to_string()),
            ("public".into(), public_tok.to_str().unwrap().to_string()),
        ]),
        reply_author: None,
        api_token_file: None,
        repos: BTreeMap::from([(
            "gamma".into(),
            ReleaseRepoConfig {
                publication_token_file: None,
                fork_url: Some("/srv/bare/gamma.git".into()),
                public_url: None,
                legacy_archive: None,
                pins: BTreeMap::new(),
                checks: Vec::new(),
            },
        )]),
    });
    crate::testutil::name_forgejo_tokens(&mut cfg);
    cfg.validate().unwrap();
    let settings = Settings::from_config(&cfg).unwrap();
    // Verify `#847` landed resolver integration directly: working repos come from
    // `Config::resolve_forge_repos()`, while `release.profile` resolves independently via
    // `Config::resolve_forge_profile("public")` and never leaks into working-repo resolution.
    assert_eq!(
        settings.forge_repos["alpha"],
        cfg.resolve_forge_repo("alpha").unwrap()
    );
    assert_eq!(
        settings.forge_repos["beta"],
        cfg.resolve_forge_repo("beta").unwrap()
    );
    assert_eq!(
        settings.release_profile.as_ref().unwrap(),
        &cfg.resolve_forge_profile("public").unwrap()
    );
    assert_ne!(
        settings.forge_repos["alpha"].profile_id,
        settings.release_profile.as_ref().unwrap().profile_id
    );
    let providers = providers_from_settings(&settings, None, None);

    let alpha_ep = providers.fork.git_endpoint("alpha").unwrap();
    assert_eq!(
        alpha_ep.url,
        "https://forge.example.invalid/forge/acme-fork/alpha.git"
    );
    let beta_ep = providers.fork.git_endpoint("beta").unwrap();
    assert_eq!(
        beta_ep.url,
        "https://ghe.example.invalid/beta-owner/beta.git"
    );
    assert_ne!(
        alpha_ep.auth, beta_ep.auth,
        "beta must use partner credential, never alpha's"
    );

    let pub_alpha = providers.public.git_endpoint("alpha").unwrap();
    assert_eq!(
        pub_alpha.url,
        "https://public.example.invalid/acme-public/alpha.git"
    );
    assert_ne!(pub_alpha.auth, alpha_ep.auth);

    // URL-only override on gamma MUST NOT inherit alpha's internal credential.
    let gamma_ep = providers.fork.git_endpoint("gamma").unwrap();
    assert_eq!(gamma_ep.url, "/srv/bare/gamma.git");
    assert_eq!(gamma_ep.auth, GitAuth::None);
}

/// Findings 5 & 7:
/// - Forgejo exhausts multi-page comments (50 comments on page 1 + `Link: rel="next"` page 2
///   carrying the only author seat) and rejects foreign continuations and missing PRs.
/// - GitHub CLI provider routes explicitly to configured GHE `api_base` (`--hostname ghe.example.invalid`,
///   never a hard-coded host), exhausts paginated comments, rejects foreign continuations, and fails closed
///   on missing PRs.
#[tokio::test]
async fn forgejo_and_github_pagination_host_routing_and_foreign_continuation_guard() {
    let sha = "1".repeat(40);
    let pr_json = serde_json::json!({
        "number": 42,
        "title": "Harden release-back [skip ci]",
        "body": "Fixes #77",
        "merged": true,
        "merged_at": "2026-12-03T09:00:00Z",
        "merge_commit_sha": sha,
    })
    .to_string();
    let page1_comments: Vec<_> = (0..50)
        .map(|i| serde_json::json!({ "body": format!("noise comment {i}") }))
        .collect();
    let page1_json = serde_json::to_string(&page1_comments).unwrap();
    let page2_json = serde_json::json!([
        { "body": "[agy] Ready: alpha#42 at 11111111. Seat w17, family gemini." }
    ])
    .to_string();

    let hints = vec![MergeCommitHint {
        sha: sha.clone(),
        subject: "Merge pull request #42 from feature".into(),
        message: "Merge pull request #42 from feature".into(),
    }];

    // 1. ForgejoProvider with 2-page comments + foreign Link rejection.
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let pr_resp = pr_json.clone();
    let p1_resp = page1_json.clone();
    let p2_resp = page2_json.clone();
    let server = tokio::spawn(async move {
        for i in 0..5 {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut buf = [0u8; 4096];
            let n = stream.read(&mut buf).await.unwrap();
            let req = String::from_utf8_lossy(&buf[..n]);
            assert!(
                req.contains("authorization: token test-forge-secret")
                    || req.contains("Authorization: token test-forge-secret"),
                "missing Forgejo auth header: {req}"
            );
            let (status, extra_header, body) = if i == 0 {
                ("200 OK", String::new(), pr_resp.as_str())
            } else if i == 1 {
                (
                    "200 OK",
                    format!(
                        "Link: <http://{addr}/forge/api/v1/repos/acme/alpha/issues/42/comments?limit=50&page=2>; rel=\"next\"\r\n"
                    ),
                    p1_resp.as_str(),
                )
            } else if i == 2 {
                ("200 OK", String::new(), p2_resp.as_str())
            } else if i == 3 {
                ("200 OK", String::new(), pr_resp.as_str())
            } else {
                // Foreign continuation host MUST be refused!
                (
                    "200 OK",
                    "Link: <https://evil.example.invalid/forge/api/v1/page=2>; rel=\"next\"\r\n"
                        .to_string(),
                    p1_resp.as_str(),
                )
            };
            let reply = format!(
                "HTTP/1.1 {status}\r\nContent-Type: application/json\r\n{extra_header}Content-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            stream.write_all(reply.as_bytes()).await.unwrap();
        }
    });

    let forgejo = ForgejoProvider::new(
        "acme".into(),
        format!("http://{addr}/forge/api/v1"),
        "https://forge.example.invalid/forge/{owner}/{repo}.git".into(),
        Some("test-forge-secret".into()),
    )
    .unwrap();
    let map = forgejo.merged_pull_requests("alpha", &hints).await.unwrap();
    let pr = map.get(&sha).expect("PR 42 resolved");
    assert_eq!(pr.number, Some(42));
    assert_eq!(
        pr.author_seats,
        vec!["w17".to_string()],
        "must read page 2 author seat"
    );
    assert_eq!(
        pr.closes_issues,
        vec![IssueRef {
            owner: None,
            repo: "alpha".into(),
            number: 77,
        }]
    );

    let foreign_err = forgejo
        .merged_pull_requests("alpha", &hints)
        .await
        .unwrap_err()
        .to_string();
    assert!(
        foreign_err.contains("foreign pagination continuation"),
        "{foreign_err}"
    );
    server.await.unwrap();

    // 2. GithubProvider::new_cli routed to GHE host `ghe.example.invalid` (Finding 5):
    //    verifies `--hostname ghe.example.invalid` (never a hard-coded host), multi-page comments,
    //    and foreign continuation refusal.
    let p1_http = format!(
        "HTTP/2 200\r\nLink: <https://ghe.example.invalid/api/v3/repos/acme/alpha/issues/42/comments?per_page=50&page=2>; rel=\"next\"\r\n\r\n{page1_json}"
    );
    let p2_http = format!("HTTP/2 200\r\n\r\n{page2_json}");
    let gh = FakeGh::default()
        .on(
            "--hostname ghe.example.invalid --include -- https://ghe.example.invalid/api/v3/repos/acme/alpha/pulls/42",
            &pr_json,
        )
        .on(
            "--hostname ghe.example.invalid --include -- https://ghe.example.invalid/api/v3/repos/acme/alpha/issues/42/comments?per_page=50&page=2",
            &p2_http,
        )
        .on(
            "--hostname ghe.example.invalid --include -- https://ghe.example.invalid/api/v3/repos/acme/alpha/issues/42/comments?per_page=50",
            &p1_http,
        );
    let calls_probe = GithubProvider::new_cli(
        gh,
        "acme".into(),
        "https://ghe.example.invalid/api/v3".into(),
        "https://ghe.example.invalid/{owner}/{repo}.git".into(),
        None,
    )
    .unwrap();
    let map = calls_probe
        .merged_pull_requests("alpha", &hints)
        .await
        .unwrap();
    let pr = map.get(&sha).unwrap();
    assert_eq!(pr.number, Some(42));
    assert_eq!(pr.author_seats, vec!["w17".to_string()]);

    // Missing PR on GitHub MUST fail closed.
    let empty_gh = FakeGh::default()
        .on("pulls/42", "HTTP/2 404\r\n\r\n{}")
        .on("commits/", "HTTP/2 200\r\n\r\n[]");
    let missing_provider = GithubProvider::new_cli(
        empty_gh,
        "acme".into(),
        "https://ghe.example.invalid/api/v3".into(),
        "https://ghe.example.invalid/{owner}/{repo}.git".into(),
        None,
    )
    .unwrap();
    let err = missing_provider
        .merged_pull_requests("alpha", &hints)
        .await
        .unwrap_err()
        .to_string();
    assert!(err.contains("not found for merge commit"), "{err}");

    // Foreign continuation on GitHub MUST be refused.
    let foreign_http = format!(
        "HTTP/2 200\r\nLink: <https://evil.example.invalid/api/v3/page=2>; rel=\"next\"\r\n\r\n{page1_json}"
    );
    let evil_gh = FakeGh::default()
        .on("pulls/42", &pr_json)
        .on("comments?per_page=50", &foreign_http);
    let evil_provider = GithubProvider::new_cli(
        evil_gh,
        "acme".into(),
        "https://ghe.example.invalid/api/v3".into(),
        "https://ghe.example.invalid/{owner}/{repo}.git".into(),
        None,
    )
    .unwrap();
    let err = evil_provider
        .merged_pull_requests("alpha", &hints)
        .await
        .unwrap_err()
        .to_string();
    assert!(err.contains("foreign pagination continuation"), "{err}");
}

#[cfg(feature = "integration-tests")]
#[tokio::test]
async fn live_nats_bus_store_round_trips_records_bumps_and_intake() {
    let Some(hub) = crate::live_tests::hub() else {
        return;
    };
    let bus = hgl_ai_bus::Bus::connect_url(hub.url_for_test(), None)
        .await
        .unwrap();
    bus.provision().await.unwrap();

    // Break one destination after fencing, just before the lock transfers.
    // The next holder must be able to take both locks on the first attempt.
    let offline = GitFixture::empty("offline");
    let ep = GitEndpoint::unauthenticated(offline.url());
    for (repo, fork, expected) in [
        ("bad-build", None, "reading release epoch"),
        ("bad-fork", Some(&ep), "git ls-remote failed"),
    ] {
        let key = super::store::lease_key(repo);
        let _former = bus.lock_acquire(&key, "first").await.unwrap();
        let failure = BusReleaseStore::new(&bus)
            .take_over_release_lease_with_hooks(
                repo,
                "second",
                "first",
                fork,
                || async {},
                || async {
                    if fork.is_some() {
                        std::fs::rename(&offline.bare, offline.bare.with_extension("away"))
                            .unwrap();
                    } else {
                        bus.build_put(&super::store::epoch_key(repo), b"invalid")
                            .await
                            .unwrap();
                    }
                },
            )
            .await
            .err()
            .expect("post-transfer epoch read must fail");
        assert!(failure.to_string().contains(expected), "{failure}");
        let next = bus.lock_acquire(&key, "next").await.unwrap();
        let claim = bus
            .lock_acquire(&super::store::claim_key(repo), "next")
            .await
            .unwrap();
        assert!(next.release().await.unwrap());
        assert!(claim.release().await.unwrap());
    }

    let fork = GitFixture::new("live-fork");
    let public = GitFixture::new("live-public");
    let c0 = fork.commit_file("x.txt", "0\n", "cutover");
    public.seed_from(&fork);

    let store = BusReleaseStore::new(&bus);
    let fork_port = ScriptedPort::new([("live", fork.url())]);
    let public_port = LocalGitProvider::new(
        "acme".into(),
        public.url(),
        BTreeMap::from([("live".into(), public.url())]),
    );
    // Cut-over step 3 on live NATS JetStream (`HGL_LOCKS` lease + `HGL_BUILD` create-only + fork `public`).
    let baseline_rec = write_baseline(
        &fork_port,
        &public_port,
        &store,
        "live",
        "main",
        &c0,
        "live-test-holder",
    )
    .await
    .unwrap();
    assert_eq!(baseline_rec.baseline.as_deref(), Some(c0.as_str()));
    assert_eq!(fork.public_ref().as_deref(), Some(c0.as_str()));

    let (m1, _) = fork.merge_feature(
        "f1",
        &[("x.txt", "1\n", "one")],
        "Merge pull request #1 from f1",
    );

    store
        .save_intake(&IntakeRecord {
            origin: "gh:live#88".into(),
            repo: "live".into(),
            public_number: 88,
            forge_number: Some(12),
            is_issue: true,
        })
        .await
        .unwrap();

    fork_port.add_pr(
        "live",
        MergedPullRequest {
            number: Some(1),
            owner: Some("acme".into()),
            title: "First live release [skip ci]".into(),
            body: "Fixes #12".into(),
            merge_commit: m1.clone(),
            author_seats: vec!["w17".into()],
            closes_issues: vec![IssueRef {
                owner: None,
                repo: "live".into(),
                number: 12,
            }],
        },
    );

    let id = test_identity();
    let fleet = vec!["live".to_string()];
    let repo_pins = BTreeMap::new();
    let opts = |history| PrepareOpts {
        repo: "live",
        history,
        identity: &id,
        now: fixed_time(),
        branch: "main",
        fleet_repos: &fleet,
        wrapper: "",
        wrapper_pins: &[],
        repo_pins: &repo_pins,
        known_owners: &[],
        legacy_archive: None,
    };

    let r1 = prepare_release(&fork_port, &public_port, &store, &opts(History::Squash))
        .await
        .unwrap();
    assert_eq!(r1.plan.manifest.fixes_public_issues, vec![88]);
    r1.workspace
        .push_ref(
            &GitEndpoint::unauthenticated(public.url()),
            &r1.plan.release_commit,
            "refs/heads/main",
            Some(&r1.plan.base_release),
        )
        .await
        .unwrap();
    r1.workspace
        .push_ref(
            &GitEndpoint::unauthenticated(fork.url()),
            &r1.plan.release_commit,
            "refs/heads/public",
            Some(&c0),
        )
        .await
        .unwrap();
    let (_, cur_rev) = store.load_record("live").await.unwrap().unwrap();
    let rev = store
        .save_record("live", &r1.plan.next_record, cur_rev)
        .await
        .unwrap();
    assert!(rev > cur_rev);
    let loaded = store.load_record("live").await.unwrap().unwrap();
    assert_eq!(loaded.0, r1.plan.next_record);

    // Delete `HGL_BUILD/release-back.live` and verify Fork-Commit trailer recovery on live hub.
    let (m2, _) = fork.merge_feature(
        "f2",
        &[("x.txt", "2\n", "two")],
        "Merge pull request #2 from f2",
    );
    fork_port.add_pr(
        "live",
        MergedPullRequest {
            number: Some(2),
            owner: Some("acme".into()),
            title: "Second live release".into(),
            body: String::new(),
            merge_commit: m2,
            author_seats: vec!["w17".into()],
            closes_issues: vec![],
        },
    );
    store.delete_record("live").await.unwrap();
    assert!(store.load_record("live").await.unwrap().is_none());

    let r2 = plan_dry_run(&fork_port, &public_port, &store, &opts(History::Full))
        .await
        .unwrap();
    assert_eq!(r2.base_fork_commit, m1);
    assert_eq!(r2.manifest.entries.len(), 1);
    assert_eq!(r2.manifest.entries[0].pr, Some(2));
    assert!(r2.manifest.fixes_public_issues.is_empty());
    assert!(!r2.message.contains("Fixes #88"));

    let bump_bytes = serde_json::to_vec(&BumpBinding {
        name: None,
        base: None,
        head: None,
        pr: None,
        target: None,
        public_target: None,
        next: "3.0.0".into(),
        tag: "v3.0.0".into(),
        landed: Some(r2.fork_commit.clone()),
        tree: Some(r2.tree.clone()),
        release_commit: None,
        done: false,
        superseded: false,
    })
    .unwrap();
    bus.build_put("bump.live", &bump_bytes).await.unwrap();
    let loaded_bump = store.load_bump("live").await.unwrap().unwrap();
    assert_eq!(loaded_bump.next, "3.0.0");
    assert_eq!(loaded_bump.landed.as_deref(), Some(r2.fork_commit.as_str()));

    let _: ReleaseBackRecord = r2.next_record;
}

/// R5 round 2 P1 (pins.rs:212): configured wrapper/repo pins MUST resolve BEFORE an
/// unrecognized `.gitmodules` mirror URL is classified as external, and conflicting fleet
/// pin metadata MUST refuse in both releasing and downstream inventories.
#[tokio::test]
#[cfg(feature = "integration-tests")]
async fn wrapper_pin_beats_unknown_mirror_url_and_refuses_conflicts() {
    let dep_fork = GitFixture::new("r2-dep-fork");
    let dep_pub = GitFixture::new("r2-dep-pub");
    let store = MemoryReleaseStore::new();
    dep_fork.commit_file("lib.rs", "v0\n", "init");
    seed_cutover_baseline("dep", &dep_fork, &dep_pub, &store);
    let (d1, _) = dep_fork.merge_feature(
        "d1",
        &[("lib.rs", "v1\n", "v1")],
        "Merge pull request #1 from d1",
    );

    let dep2_fork = GitFixture::new("r2-dep2-fork");
    let dep2_pub = GitFixture::new("r2-dep2-pub");
    dep2_fork.commit_file("other.rs", "v0\n", "init");
    seed_cutover_baseline("dep2", &dep2_fork, &dep2_pub, &store);

    let app_fork = GitFixture::new("r2-app-fork");
    let app_pub = GitFixture::new("r2-app-pub");
    app_fork.commit_file("main.rs", "v0\n", "init");
    seed_cutover_baseline("app", &app_fork, &app_pub, &store);
    // `.gitmodules` points at an unrecognized mirror URL whose repo basename is NOT a fleet repo,
    // while wrapper pins map `deps/dep` -> `dep`.
    app_fork.merge_submodule_pin(
        "mirror-pin",
        "deps/dep",
        "https://mirror.other.invalid/custom/unrecognized-mirror.git",
        &d1,
        "Merge pull request #2 from mirror-pin",
    );

    let fork_port = ScriptedPort::new([
        ("dep", dep_fork.url()),
        ("dep2", dep2_fork.url()),
        ("app", app_fork.url()),
    ]);
    let pub_port = ScriptedPort::new([
        ("dep", dep_pub.url()),
        ("dep2", dep2_pub.url()),
        ("app", app_pub.url()),
    ]);
    let id = test_identity();
    let fleet = vec!["dep".to_string(), "dep2".to_string(), "app".to_string()];
    let repo_pins = BTreeMap::new();
    let wrapper_pins = vec![Pin {
        path: "deps/dep".into(),
        repo: Some("dep".into()),
        from: None,
        submodule: None,
    }];
    let opts = |repo: &'static str, history| PrepareOpts {
        repo,
        history,
        identity: &id,
        now: fixed_time(),
        branch: "main",
        fleet_repos: &fleet,
        wrapper: "app",
        wrapper_pins: &wrapper_pins,
        repo_pins: &repo_pins,
        known_owners: &[],
        legacy_archive: None,
    };

    // Releasing inventory MUST NOT treat `deps/dep` as external; MUST refuse unpublished `d1`.
    let err = plan_dry_run(&fork_port, &pub_port, &store, &opts("app", History::Full))
        .await
        .unwrap_err()
        .to_string();
    assert!(
        err.contains("not reachable from dep's last confirmed release"),
        "wrapper pin with unrecognized mirror URL must fail unpublished check: {err}"
    );

    // Downstream inventory MUST also resolve `deps/dep` as `dep` and refuse squashing `dep`.
    let err = plan_dry_run(&fork_port, &pub_port, &store, &opts("dep", History::Squash))
        .await
        .unwrap_err()
        .to_string();
    assert!(
        err.contains("cannot squash dep") && err.contains("not reachable"),
        "downstream wrapper pin with unrecognized mirror URL must block squash: {err}"
    );

    // Conflicting metadata: `.gitmodules` URL points at fleet repo `dep2` while wrapper pin names `dep`.
    app_fork.merge_submodule_pin(
        "conflict-pin",
        "deps/dep",
        &dep2_pub.url(),
        &d1,
        "Merge pull request #3 from conflict-pin",
    );
    let err = plan_dry_run(&fork_port, &pub_port, &store, &opts("app", History::Full))
        .await
        .unwrap_err()
        .to_string();
    assert!(
        err.contains("conflicting pin metadata"),
        "releasing inventory must refuse conflicting pin metadata: {err}"
    );

    let err = plan_dry_run(&fork_port, &pub_port, &store, &opts("dep", History::Squash))
        .await
        .unwrap_err()
        .to_string();
    assert!(
        err.contains("conflicting pin metadata"),
        "downstream inventory must refuse conflicting pin metadata: {err}"
    );
}

/// R5 round 2 P1 (port.rs:1222): qualified `owner/repo#n` closing references MUST match both
/// owner and repository before joining to local intake; foreign `elsewhere/alpha#77` must never
/// emit public `Fixes #501` for `acme/alpha`.
#[tokio::test]
#[cfg(feature = "integration-tests")]
async fn qualified_owner_issue_refs_require_matching_owner_before_intake_join() {
    let parsed = extract_closed_issues(
        "alpha",
        "Fixes elsewhere/alpha#77, Closes acme/alpha#78, Fixes alpha!79, Resolves #80",
    );
    assert_eq!(
        parsed,
        vec![
            IssueRef {
                owner: None,
                repo: "alpha".into(),
                number: 79,
            },
            IssueRef {
                owner: None,
                repo: "alpha".into(),
                number: 80,
            },
            IssueRef {
                owner: Some("acme".into()),
                repo: "alpha".into(),
                number: 78,
            },
            IssueRef {
                owner: Some("elsewhere".into()),
                repo: "alpha".into(),
                number: 77,
            },
        ]
    );

    let fork = GitFixture::new("owner-join-fork");
    let public = GitFixture::new("owner-join-pub");
    let store = MemoryReleaseStore::new();
    fork.commit_file("a.txt", "0\n", "init");
    seed_cutover_baseline("alpha", &fork, &public, &store);
    let (m1, _) = fork.merge_feature(
        "f1",
        &[("a.txt", "1\n", "c1")],
        "Merge pull request #40 from f1",
    );
    let (m2, _) = fork.merge_feature(
        "f2",
        &[("a.txt", "2\n", "c2")],
        "Merge pull request #41 from f2",
    );

    let fork_port = ScriptedPort::new([("alpha", fork.url())]).strict();
    fork_port.add_pr(
        "alpha",
        MergedPullRequest {
            number: Some(40),
            owner: Some("acme".into()),
            title: "Same-owner and foreign-owner refs".into(),
            body: "Fixes elsewhere/alpha#77\nCloses ACME/alpha#78".into(),
            merge_commit: m1,
            author_seats: vec!["w17".into()],
            closes_issues: extract_closed_issues(
                "alpha",
                "Fixes elsewhere/alpha#77\nCloses ACME/alpha#78",
            ),
        },
    );
    // PR without known owner must fail closed on qualified `acme/alpha#79`.
    fork_port.add_pr(
        "alpha",
        MergedPullRequest {
            number: Some(41),
            owner: None,
            title: "Unknown owner fails closed on qualified ref".into(),
            body: "Fixes acme/alpha#79".into(),
            merge_commit: m2,
            author_seats: vec!["w17".into()],
            closes_issues: extract_closed_issues("alpha", "Fixes acme/alpha#79"),
        },
    );
    let pub_port = ScriptedPort::new([("alpha", public.url())]);
    store.add_intake(IntakeRecord {
        origin: "gh:alpha#501".into(),
        repo: "alpha".into(),
        public_number: 501,
        forge_number: Some(77),
        is_issue: true,
    });
    store.add_intake(IntakeRecord {
        origin: "gh:alpha#502".into(),
        repo: "alpha".into(),
        public_number: 502,
        forge_number: Some(78),
        is_issue: true,
    });
    store.add_intake(IntakeRecord {
        origin: "gh:alpha#503".into(),
        repo: "alpha".into(),
        public_number: 503,
        forge_number: Some(79),
        is_issue: true,
    });

    let id = test_identity();
    let fleet = vec!["alpha".to_string()];
    let repo_pins = BTreeMap::new();
    let opts = PrepareOpts {
        repo: "alpha",
        history: History::Full,
        identity: &id,
        now: fixed_time(),
        branch: "main",
        fleet_repos: &fleet,
        wrapper: "",
        wrapper_pins: &[],
        repo_pins: &repo_pins,
        known_owners: &[],
        legacy_archive: None,
    };

    let plan = plan_dry_run(&fork_port, &pub_port, &store, &opts)
        .await
        .unwrap();
    assert_eq!(plan.manifest.fixes_public_issues, vec![502]);
    assert!(plan.message.contains("Fixes #502"));
    assert!(!plan.message.contains("Fixes #501"));
    assert!(!plan.message.contains("Fixes #503"));
}

/// R5 round 2 P2 (port.rs:646, 748, 258):
/// - Both Forgejo and GitHub (HTTP + CLI) inspect ALL `Link` header fields (handling a `rel="next"`
///   in a second `Link:` header after `rel="prev"`).
/// - An advertised continuation page that returns HTTP 404 FAILS CLOSED in both providers.
#[tokio::test]
async fn multiple_link_headers_and_404_continuation_fail_closed() {
    let sha = "2".repeat(40);
    let pr_json = serde_json::json!({
        "number": 55,
        "title": "Split Link header test",
        "body": "",
        "merged": true,
        "merged_at": "2026-12-03T10:00:00Z",
        "merge_commit_sha": sha,
    })
    .to_string();
    let p1_comments = serde_json::json!([{ "body": "first comment" }]).to_string();
    let p2_comments = serde_json::json!([{ "body": "Author-Seat: w17" }]).to_string();
    let hints = vec![MergeCommitHint {
        sha: sha.clone(),
        subject: "Merge pull request #55 from split-link".into(),
        message: "Merge pull request #55 from split-link".into(),
    }];

    // 1. Forgejo loopback:
    //    Req 0..2: PR 55 -> comments p1 (two separate Link headers: prev, then next) -> p2 (seat w17)
    //    Req 3..5: PR 55 -> comments p1 (Link: next) -> p2 returns 404 (MUST fail closed!)
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let pr_r = pr_json.clone();
    let p1_r = p1_comments.clone();
    let p2_r = p2_comments.clone();
    let forgejo_server = tokio::spawn(async move {
        for i in 0..6 {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut buf = [0u8; 4096];
            let _ = stream.read(&mut buf).await.unwrap();
            let (status, extra, body) = match i {
                0 | 3 => ("200 OK", String::new(), pr_r.as_str()),
                1 | 4 => (
                    "200 OK",
                    format!(
                        "Link: <http://{addr}/forge/api/v1/repos/acme/alpha/issues/55/comments?page=0>; rel=\"prev\"\r\nLink: <http://{addr}/forge/api/v1/repos/acme/alpha/issues/55/comments?page=2>; rel=\"next\"\r\n"
                    ),
                    p1_r.as_str(),
                ),
                2 => ("200 OK", String::new(), p2_r.as_str()),
                _ => ("404 Not Found", String::new(), "{}"),
            };
            let reply = format!(
                "HTTP/1.1 {status}\r\nContent-Type: application/json\r\n{extra}Content-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            stream.write_all(reply.as_bytes()).await.unwrap();
        }
    });

    let forgejo = ForgejoProvider::new(
        "acme".into(),
        format!("http://{addr}/forge/api/v1"),
        "https://forge.example.invalid/forge/{owner}/{repo}.git".into(),
        None,
    )
    .unwrap();
    let map = forgejo.merged_pull_requests("alpha", &hints).await.unwrap();
    assert_eq!(map[&sha].author_seats, vec!["w17".to_string()]);

    let err = forgejo
        .merged_pull_requests("alpha", &hints)
        .await
        .unwrap_err()
        .to_string();
    assert!(
        err.contains("comments page not found (HTTP 404)"),
        "Forgejo 404 continuation must fail closed: {err}"
    );
    forgejo_server.await.unwrap();

    // 2. GitHub HTTP loopback: separate Link headers + 404 continuation failure.
    let gh_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let gh_addr = gh_listener.local_addr().unwrap();
    let pr_r = pr_json.clone();
    let p1_r = p1_comments.clone();
    let p2_r = p2_comments.clone();
    let gh_server = tokio::spawn(async move {
        for i in 0..6 {
            let (mut stream, _) = gh_listener.accept().await.unwrap();
            let mut buf = [0u8; 4096];
            let _ = stream.read(&mut buf).await.unwrap();
            let (status, extra, body) = match i {
                0 | 3 => ("200 OK", String::new(), pr_r.as_str()),
                1 | 4 => (
                    "200 OK",
                    format!(
                        "Link: <http://{gh_addr}/api/v3/repos/acme/alpha/issues/55/comments?page=0>; rel=\"prev\"\r\nLink: <http://{gh_addr}/api/v3/repos/acme/alpha/issues/55/comments?page=2>; rel=\"next\"\r\n"
                    ),
                    p1_r.as_str(),
                ),
                2 => ("200 OK", String::new(), p2_r.as_str()),
                _ => ("404 Not Found", String::new(), "{}"),
            };
            let reply = format!(
                "HTTP/1.1 {status}\r\nContent-Type: application/json\r\n{extra}Content-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            stream.write_all(reply.as_bytes()).await.unwrap();
        }
    });

    let gh_http = GithubProvider::new_http(
        "acme".into(),
        format!("http://{gh_addr}/api/v3"),
        "https://ghe.example.invalid/{owner}/{repo}.git".into(),
        None,
    )
    .unwrap();
    let map = gh_http.merged_pull_requests("alpha", &hints).await.unwrap();
    assert_eq!(map[&sha].author_seats, vec!["w17".to_string()]);

    let err = gh_http
        .merged_pull_requests("alpha", &hints)
        .await
        .unwrap_err()
        .to_string();
    assert!(
        err.contains("comments page not found (HTTP 404)"),
        "GitHub HTTP 404 continuation must fail closed: {err}"
    );
    gh_server.await.unwrap();

    // 3. GitHub CLI (`gh api --include`): separate Link headers + 404 on comments continuation
    //    + 404 on `commits/{sha}/pulls` continuation.
    let split_link_p1 = format!(
        "HTTP/2 200\r\nLink: <https://ghe.example.invalid/api/v3/repos/acme/alpha/issues/55/comments?page=0>; rel=\"prev\"\r\nLink: <https://ghe.example.invalid/api/v3/repos/acme/alpha/issues/55/comments?page=2>; rel=\"next\"\r\n\r\n{p1_comments}"
    );
    let ok_p2 = format!("HTTP/2 200\r\n\r\n{p2_comments}");
    let gh_cli_ok = GithubProvider::new_cli(
        FakeGh::default()
            .on("pulls/55", &pr_json)
            .on("comments?page=2", &ok_p2)
            .on("comments?per_page=50", &split_link_p1),
        "acme".into(),
        "https://ghe.example.invalid/api/v3".into(),
        "https://ghe.example.invalid/{owner}/{repo}.git".into(),
        None,
    )
    .unwrap();
    let map = gh_cli_ok
        .merged_pull_requests("alpha", &hints)
        .await
        .unwrap();
    assert_eq!(map[&sha].author_seats, vec!["w17".to_string()]);

    let gh_cli_404 = GithubProvider::new_cli(
        FakeGh::default()
            .on("pulls/55", &pr_json)
            .on("comments?page=2", "HTTP/2 404\r\n\r\n{}")
            .on("comments?per_page=50", &split_link_p1),
        "acme".into(),
        "https://ghe.example.invalid/api/v3".into(),
        "https://ghe.example.invalid/{owner}/{repo}.git".into(),
        None,
    )
    .unwrap();
    let err = gh_cli_404
        .merged_pull_requests("alpha", &hints)
        .await
        .unwrap_err()
        .to_string();
    assert!(
        err.contains("comments page not found (HTTP 404)"),
        "GitHub CLI 404 comments continuation must fail closed: {err}"
    );

    let commit_pulls_p1 = format!(
        "HTTP/2 200\r\nLink: <https://ghe.example.invalid/api/v3/repos/acme/alpha/commits/{sha}/pulls?page=2>; rel=\"next\"\r\n\r\n[]"
    );
    let gh_cli_commit_404 = GithubProvider::new_cli(
        FakeGh::default()
            .on("pulls?page=2", "HTTP/2 404\r\n\r\n{}")
            .on(
                &format!("commits/{sha}/pulls?per_page=50"),
                &commit_pulls_p1,
            ),
        "acme".into(),
        "https://ghe.example.invalid/api/v3".into(),
        "https://ghe.example.invalid/{owner}/{repo}.git".into(),
        None,
    )
    .unwrap();
    let no_num_hints = vec![MergeCommitHint {
        sha: sha.clone(),
        subject: "Merge branch feature".into(),
        message: "Merge branch feature".into(),
    }];
    let err = gh_cli_commit_404
        .merged_pull_requests("alpha", &no_num_hints)
        .await
        .unwrap_err()
        .to_string();
    assert!(
        err.contains("continuation page not found (HTTP 404)"),
        "GitHub CLI 404 commit-pulls continuation must fail closed: {err}"
    );
}

/// R5 round 2 P2 (port.rs:980): a `fork_url` clone override MUST preserve configured API
/// metadata lookup (never silently degrading to commit-text fallback), and commit-text fallback
/// MUST be restricted to local Git fixtures.
#[tokio::test]
async fn clone_url_override_preserves_api_metadata_and_limits_local_fallback() {
    let sha = "3".repeat(40);
    let pr_json = serde_json::json!({
        "number": 77,
        "title": "Canonical API title",
        "body": "Fixes #9",
        "merged": true,
        "merge_commit_sha": sha,
    })
    .to_string();
    let comments_json = serde_json::json!([{ "body": "Author-Seat: w17" }]).to_string();

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        for i in 0..2 {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut buf = [0u8; 4096];
            let _ = stream.read(&mut buf).await.unwrap();
            let body = if i == 0 {
                pr_json.as_str()
            } else {
                comments_json.as_str()
            };
            let reply = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            stream.write_all(reply.as_bytes()).await.unwrap();
        }
    });

    // 1. Configured Forgejo API profile + remote HTTPS `fork_url` override:
    //    git_endpoint uses the override unauthenticated, while merged_pull_requests MUST hit the API.
    let mut cfg = Config::new("test-host");
    cfg.github.repos = vec!["alpha".into()];
    cfg.forge = Some(Forge {
        default_profile: Some("internal".into()),
        profiles: BTreeMap::from([(
            "internal".into(),
            ForgeProfile {
                provider: ForgeProvider::Forgejo,
                owner: "acme".into(),
                web_base: format!("http://{addr}/forge"),
                api_base: format!("http://{addr}/forge/api/v1"),
                clone_url: format!("http://{addr}/forge/{{owner}}/{{repo}}.git"),
            },
        )]),
        repos: BTreeMap::new(),
        ..Default::default()
    });
    cfg.release = Some(ReleaseConfig {
        profile: None,
        identity: Some(test_identity()),
        credentials: BTreeMap::new(),
        reply_author: None,
        api_token_file: None,
        repos: BTreeMap::from([(
            "alpha".into(),
            ReleaseRepoConfig {
                publication_token_file: None,
                fork_url: Some("https://mirror.example.invalid/acme/alpha.git".into()),
                public_url: None,
                legacy_archive: None,
                pins: BTreeMap::new(),
                checks: Vec::new(),
            },
        )]),
    });
    crate::testutil::name_forgejo_tokens(&mut cfg);
    cfg.validate().unwrap();
    let settings = Settings::from_config(&cfg).unwrap();
    let providers = providers_from_settings(&settings, None, None);

    let ep = providers.fork.git_endpoint("alpha").unwrap();
    assert_eq!(ep.url, "https://mirror.example.invalid/acme/alpha.git");
    assert_eq!(ep.auth, GitAuth::None);

    let hints = vec![MergeCommitHint {
        sha: sha.clone(),
        subject: "Merge pull request #77 from merge-commit-subject".into(),
        message: "Merge pull request #77 from merge-commit-subject".into(),
    }];
    let map = providers
        .fork
        .merged_pull_requests("alpha", &hints)
        .await
        .unwrap();
    let pr = &map[&sha];
    assert_eq!(pr.title, "Canonical API title");
    assert_eq!(pr.owner.as_deref(), Some("acme"));
    assert_eq!(pr.author_seats, vec!["w17".to_string()]);
    server.await.unwrap();

    // 2. Remote HTTPS `fork_url` override WITHOUT a configured `[forge]` API profile MUST fail closed.
    let mut remote_only = Config::new("test-host");
    remote_only.github.repos = vec!["alpha".into()];
    remote_only.release = Some(ReleaseConfig {
        profile: None,
        identity: Some(test_identity()),
        credentials: BTreeMap::new(),
        reply_author: None,
        api_token_file: None,
        repos: BTreeMap::from([(
            "alpha".into(),
            ReleaseRepoConfig {
                publication_token_file: None,
                fork_url: Some("https://mirror.example.invalid/acme/alpha.git".into()),
                public_url: None,
                legacy_archive: None,
                pins: BTreeMap::new(),
                checks: Vec::new(),
            },
        )]),
    });
    let settings_remote = Settings::from_config(&remote_only).unwrap();
    let providers_remote = providers_from_settings(&settings_remote, None, None);
    let err = providers_remote
        .fork
        .merged_pull_requests("alpha", &hints)
        .await
        .unwrap_err()
        .to_string();
    assert!(
        err.contains("requires a configured [forge] API profile"),
        "remote clone URL override without API must fail closed: {err}"
    );

    // 3. Local bare fixture path WITHOUT `[forge]` still permits LocalGitProvider fallback.
    let mut local_only = Config::new("test-host");
    local_only.github.repos = vec!["alpha".into()];
    local_only.release = Some(ReleaseConfig {
        profile: None,
        identity: Some(test_identity()),
        credentials: BTreeMap::new(),
        reply_author: None,
        api_token_file: None,
        repos: BTreeMap::from([(
            "alpha".into(),
            ReleaseRepoConfig {
                publication_token_file: None,
                fork_url: Some("/srv/local-fixture/alpha.git".into()),
                public_url: None,
                legacy_archive: None,
                pins: BTreeMap::new(),
                checks: Vec::new(),
            },
        )]),
    });
    let settings_local = Settings::from_config(&local_only).unwrap();
    let providers_local = providers_from_settings(&settings_local, None, None);
    let local_map = providers_local
        .fork
        .merged_pull_requests("alpha", &hints)
        .await
        .unwrap();
    assert_eq!(
        local_map[&sha].title,
        "Merge pull request #77 from merge-commit-subject"
    );
}

/// R5 review 5822 P1 + #835 Update 6 / §12.8 baseline table:
/// - Row 7: empty record, no fork `public`, no `legacy_archive` -> STOP (writes nothing).
/// - Scratch repo gets baseline from cut-over step 3 (`write_baseline`) and releases with no archive.
/// - Update 4: trailerless public `main` that is a later fork commit (not `B`) ALERTS and releases nothing.
/// - Row 6: legacy bootstrap with `#824` archive + advanced fork writes B & P create-only and creates `public`;
///   wrong public tip, uncontained archive, empty archive, and trailer-bearing public tip each stop and write nothing.
/// - Row 2: interruption between record write and `public` creation finishes `public` without rewriting record.
/// - Row 4: conflicting `public` alerts and overwrites neither record nor `public`.
/// - Row 1: confirmed release never reads archive (even when archive path is gone).
#[tokio::test]
#[cfg(feature = "integration-tests")]
async fn baseline_table_empty_scratch_legacy_archive_and_conflicts() {
    let fork = GitFixture::new("base-fork");
    let public = GitFixture::new("base-public");
    let c0 = fork.commit_file("a.txt", "0\n", "import commit");
    public.seed_from(&fork);
    let (m1, _) = fork.merge_feature(
        "f1",
        &[("a.txt", "1\n", "one")],
        "Merge pull request #1 from f1",
    );

    let fork_port = ScriptedPort::new([("alpha", fork.url())]);
    let pub_port = ScriptedPort::new([("alpha", public.url())]);
    let store = MemoryReleaseStore::new();
    let id = test_identity();
    let fleet = vec!["alpha".to_string()];
    let repo_pins = BTreeMap::new();
    let opts = |archive: Option<&'static str>| PrepareOpts {
        repo: "alpha",
        history: History::Full,
        identity: &id,
        now: fixed_time(),
        branch: "main",
        fleet_repos: &fleet,
        wrapper: "",
        wrapper_pins: &[],
        repo_pins: &repo_pins,
        known_owners: &[],
        legacy_archive: archive,
    };

    // Row 7: empty record, no fork `public`, no `legacy_archive` -> MUST STOP (even though c0 is ancestor of fork!).
    let err = plan_dry_run(&fork_port, &pub_port, &store, &opts(None))
        .await
        .unwrap_err()
        .to_string();
    assert!(err.contains("has no release baseline"), "{err}");
    assert!(store.load_record("alpha").await.unwrap().is_none());
    assert!(fork.public_ref().is_none());

    // Scratch repo: step 3 `write_baseline` writes B and creates fork `public` without any archive.
    let rec = write_baseline(&fork_port, &pub_port, &store, "alpha", "main", &c0, "step3")
        .await
        .unwrap();
    assert_eq!(rec.baseline.as_deref(), Some(c0.as_str()));
    assert_eq!(fork.public_ref().as_deref(), Some(c0.as_str()));
    let plan = plan_dry_run(&fork_port, &pub_port, &store, &opts(None))
        .await
        .unwrap();
    assert_eq!(plan.base_release, c0);
    assert_eq!(plan.base_fork_commit, c0);
    assert_eq!(plan.fork_commit, m1);

    // Update 4: trailerless public `main` that is a LATER fork commit (m1 != B) alerts and releases nothing.
    let advanced_pub = GitFixture::new("base-advanced-pub");
    advanced_pub.seed_from(&fork); // public main is now m1 (trailerless, in fork, but != B)
    let adv_pub_port = ScriptedPort::new([("alpha", advanced_pub.url())]);
    let err = plan_dry_run(&fork_port, &adv_pub_port, &store, &opts(None))
        .await
        .unwrap_err()
        .to_string();
    assert!(err.contains("does not match recorded baseline B"), "{err}");

    // Row 4: conflicting fork `public` (at m1 != B) alerts and overwrites neither record nor `public`.
    fork.set_public(&m1);
    let err = ensure_baseline(&fork_port, &pub_port, &store, "alpha", "main", None, "h1")
        .await
        .unwrap_err()
        .to_string();
    assert!(err.contains("disagrees with fork public branch"), "{err}");
    assert_eq!(fork.public_ref().as_deref(), Some(m1.as_str()));
    assert_eq!(
        store
            .load_record("alpha")
            .await
            .unwrap()
            .unwrap()
            .0
            .baseline
            .as_deref(),
        Some(c0.as_str())
    );

    // Row 6: Legacy bootstrap with #824 archive mirror.
    let leg_fork = GitFixture::new("leg-fork");
    let leg_pub = GitFixture::new("leg-pub");
    let leg_archive = GitFixture::new("leg-archive");
    let a0 = leg_fork.commit_file("x.txt", "0\n", "legacy import");
    leg_pub.seed_from(&leg_fork);
    leg_archive.seed_from(&leg_fork);
    let (lm1, _) = leg_fork.merge_feature(
        "f1",
        &[("x.txt", "1\n", "fork ahead 1")],
        "Merge pull request #1 from f1",
    );
    let leg_fork_port = ScriptedPort::new([("alpha", leg_fork.url())]);
    let leg_pub_port = ScriptedPort::new([("alpha", leg_pub.url())]);
    let leg_store = MemoryReleaseStore::new();

    // 6a. Archive with no refs/heads/main stops and writes nothing.
    let empty_archive = GitFixture::empty("empty-archive");
    let err = ensure_baseline(
        &leg_fork_port,
        &leg_pub_port,
        &leg_store,
        "alpha",
        "main",
        Some(&empty_archive.url()),
        "leg",
    )
    .await
    .unwrap_err()
    .to_string();
    assert!(err.contains("has no refs/heads/main"), "{err}");
    assert!(leg_store.load_record("alpha").await.unwrap().is_none());
    assert!(leg_fork.public_ref().is_none());

    // 6b. Archive commit not contained in fork stops and writes nothing.
    let foreign_archive = GitFixture::new("foreign-archive");
    foreign_archive.commit_file("other.txt", "nope\n", "unrelated");
    let err = ensure_baseline(
        &leg_fork_port,
        &leg_pub_port,
        &leg_store,
        "alpha",
        "main",
        Some(&foreign_archive.url()),
        "leg",
    )
    .await
    .unwrap_err()
    .to_string();
    assert!(err.contains("is not contained in fork main"), "{err}");
    assert!(leg_store.load_record("alpha").await.unwrap().is_none());
    assert!(leg_fork.public_ref().is_none());

    // 6c. Public main != archived commit (e.g. later fork commit) stops and writes nothing.
    let wrong_pub = GitFixture::new("wrong-leg-pub");
    wrong_pub.seed_from(&leg_fork);
    let wrong_pub_port = ScriptedPort::new([("alpha", wrong_pub.url())]);
    let err = ensure_baseline(
        &leg_fork_port,
        &wrong_pub_port,
        &leg_store,
        "alpha",
        "main",
        Some(&leg_archive.url()),
        "leg",
    )
    .await
    .unwrap_err()
    .to_string();
    assert!(err.contains("does not match legacy archive"), "{err}");
    assert!(leg_store.load_record("alpha").await.unwrap().is_none());
    assert!(leg_fork.public_ref().is_none());

    // 6d. Valid legacy bootstrap writes B & P create-only and creates fork `public` at A.
    let st = ensure_baseline(
        &leg_fork_port,
        &leg_pub_port,
        &leg_store,
        "alpha",
        "main",
        Some(&leg_archive.url()),
        "leg",
    )
    .await
    .unwrap();
    assert_eq!(st.base_release, a0);
    assert_eq!(leg_store.write_count("alpha"), 1);
    assert_eq!(leg_fork.public_ref().as_deref(), Some(a0.as_str()));

    // Row 2: Interruption between record write and `public` creation:
    // record already holds B & initial_public, fork `public` absent -> restart creates `public`
    // and writes the record NO second time!
    let mid_fork = GitFixture::new("mid-fork");
    let mid_pub = GitFixture::new("mid-pub");
    let mid_b = mid_fork.commit_file("m.txt", "0\n", "import");
    mid_pub.seed_from(&mid_fork);
    let mid_store = MemoryReleaseStore::new();
    mid_store
        .save_record("alpha", &ReleaseBackRecord::from_baseline(&mid_b), 0)
        .await
        .unwrap();
    assert_eq!(mid_store.write_count("alpha"), 1);
    assert!(mid_fork.public_ref().is_none());
    let mid_fork_port = ScriptedPort::new([("alpha", mid_fork.url())]);
    let mid_pub_port = ScriptedPort::new([("alpha", mid_pub.url())]);
    ensure_baseline(
        &mid_fork_port,
        &mid_pub_port,
        &mid_store,
        "alpha",
        "main",
        None,
        "resume",
    )
    .await
    .unwrap();
    assert_eq!(
        mid_store.write_count("alpha"),
        1,
        "restart after record write must not rewrite record"
    );
    assert_eq!(mid_fork.public_ref().as_deref(), Some(mid_b.as_str()));

    // Row 1: Confirmed release NEVER reads legacy archive, even when archive is missing!
    let r_leg = prepare_release(
        &leg_fork_port,
        &leg_pub_port,
        &leg_store,
        &PrepareOpts {
            legacy_archive: Some("/nonexistent/deleted/archive.git"),
            ..opts(None)
        },
    )
    .await
    .unwrap();
    confirm_on_public(&r_leg, &leg_fork, &leg_pub, &leg_store).await;
    let (_lm2, _) = leg_fork.merge_feature(
        "f2",
        &[("x.txt", "2\n", "fork ahead 2")],
        "Merge pull request #2 from f2",
    );
    let r_leg_2 = plan_dry_run(
        &leg_fork_port,
        &leg_pub_port,
        &leg_store,
        &PrepareOpts {
            legacy_archive: Some("/nonexistent/deleted/archive.git"),
            ..opts(None)
        },
    )
    .await
    .unwrap();
    assert_eq!(r_leg_2.base_fork_commit, lm1);
}

/// R5 review 5822 P1 + #835 Update 6 / §12.8 & §12.9:
/// - Contention: two concurrent processes racing on legacy bootstrap store record once and create `public` once.
/// - Second cut-over after going back: closed record gets newer B (moving `public`), reads no archive,
///   and releases from newer B even though public `main` carries an old `Fork-Commit` trailer.
/// - Record lost in a restore with fork `public` present (Row 5):
///   - With `Fork-Commit` trailer: rebuilds confirmed release (checking tree & ancestry) without archive.
///   - Without trailer: takes B & P from `public` without archive.
#[tokio::test]
#[cfg(feature = "integration-tests")]
async fn baseline_contention_second_cutover_and_restore_cases() {
    use std::sync::Arc;

    // 1. Contention: two concurrent callers racing on legacy bootstrap serialize on the lease,
    //    storing the record ONCE and creating `public` ONCE.
    let fork = GitFixture::new("race-fork");
    let public = GitFixture::new("race-pub");
    let archive = GitFixture::new("race-archive");
    let c0 = fork.commit_file("a.txt", "0\n", "import");
    public.seed_from(&fork);
    archive.seed_from(&fork);
    fork.merge_feature("f1", &[("a.txt", "1\n", "one")], "Merge pull request #1");

    let fork_port = Arc::new(ScriptedPort::new([("alpha", fork.url())]));
    let pub_port = Arc::new(ScriptedPort::new([("alpha", public.url())]));
    let store = Arc::new(MemoryReleaseStore::new());
    let arch_url = archive.url();

    let (r_a, r_b) = tokio::join!(
        ensure_baseline(
            fork_port.as_ref(),
            pub_port.as_ref(),
            store.as_ref(),
            "alpha",
            "main",
            Some(&arch_url),
            "proc-a",
        ),
        ensure_baseline(
            fork_port.as_ref(),
            pub_port.as_ref(),
            store.as_ref(),
            "alpha",
            "main",
            Some(&arch_url),
            "proc-b",
        )
    );
    assert_eq!(r_a.unwrap().base_release, c0);
    assert_eq!(r_b.unwrap().base_release, c0);
    assert_eq!(
        store.write_count("alpha"),
        1,
        "contending callers must write baseline record exactly once"
    );
    assert_eq!(fork.public_ref().as_deref(), Some(c0.as_str()));

    // 2. Second cut-over after going back: public `main` carries an OLD `Fork-Commit` trailer,
    //    record is closed at G, fork `public` is at old c0.
    let gb_fork = GitFixture::new("gb-fork");
    let gb_pub = GitFixture::new("gb-pub");
    let old_c0 = gb_fork.commit_file("f.txt", "0\n", "first import");
    let old_m1 = gb_fork.commit_file("f.txt", "1\n", "old fork commit");
    let g_msg = format!("Old release commit kept on GitHub\n\nFork-Commit: {old_m1}\n");
    let g_commit = gb_fork.commit_file("f.txt", "2\n", &g_msg);
    gb_pub.seed_from(&gb_fork);
    gb_fork.set_public(&old_c0); // stale fork `public` from before going back

    let (new_m, _) = gb_fork.merge_feature(
        "after-cutover-2",
        &[("f.txt", "3\n", "post second cutover")],
        "Merge pull request #9 from after-cutover-2",
    );

    let gb_fork_port = ScriptedPort::new([("alpha", gb_fork.url())]);
    let gb_pub_port = ScriptedPort::new([("alpha", gb_pub.url())]);
    let gb_store = MemoryReleaseStore::new();
    gb_store.set_record("alpha", ReleaseBackRecord::closed(&old_c0));

    let id = test_identity();
    let fleet = vec!["alpha".to_string()];
    let repo_pins = BTreeMap::new();
    let opts = PrepareOpts {
        repo: "alpha",
        history: History::Full,
        identity: &id,
        now: fixed_time(),
        branch: "main",
        fleet_repos: &fleet,
        wrapper: "",
        wrapper_pins: &[],
        repo_pins: &repo_pins,
        known_owners: &[],
        legacy_archive: Some("/nonexistent/archive.git"),
    };

    // Closed record refuses release-back until step 3 writes the newer baseline.
    let err = plan_dry_run(&gb_fork_port, &gb_pub_port, &gb_store, &opts)
        .await
        .unwrap_err()
        .to_string();
    assert!(err.contains("is closed"), "{err}");

    // Cut-over step 3 stores newer B = g_commit and moves fork `public` to g_commit (no archive read).
    write_baseline(
        &gb_fork_port,
        &gb_pub_port,
        &gb_store,
        "alpha",
        "main",
        &g_commit,
        "cutover-2",
    )
    .await
    .unwrap();
    assert_eq!(gb_fork.public_ref().as_deref(), Some(g_commit.as_str()));

    // Next release releases from newer baseline g_commit, NOT old trailer `old_m1`!
    let plan = plan_dry_run(&gb_fork_port, &gb_pub_port, &gb_store, &opts)
        .await
        .unwrap();
    assert_eq!(plan.base_release, g_commit);
    assert_eq!(plan.base_fork_commit, g_commit);
    assert_eq!(plan.fork_commit, new_m);
    assert_eq!(plan.manifest.entries.len(), 1);
    assert_eq!(plan.manifest.entries[0].pr, Some(9));

    // 3. Row 5 restore without trailer: record lost, fork `public` present at trailerless c0 == public_main.
    let res_fork = GitFixture::new("res-fork");
    let res_pub = GitFixture::new("res-pub");
    let rc0 = res_fork.commit_file("r.txt", "0\n", "import");
    res_pub.seed_from(&res_fork);
    res_fork.set_public(&rc0);
    res_fork.merge_feature("f1", &[("r.txt", "1\n", "one")], "Merge pull request #5");

    let res_fork_port = ScriptedPort::new([("alpha", res_fork.url())]);
    let res_pub_port = ScriptedPort::new([("alpha", res_pub.url())]);
    let res_store = MemoryReleaseStore::new();
    let rebuilt = ensure_baseline(
        &res_fork_port,
        &res_pub_port,
        &res_store,
        "alpha",
        "main",
        Some("/nonexistent/archive.git"),
        "restore",
    )
    .await
    .unwrap();
    assert_eq!(rebuilt.base_release, rc0);
    assert_eq!(rebuilt.base_fork_commit, rc0);
    assert_eq!(
        res_store
            .load_record("alpha")
            .await
            .unwrap()
            .unwrap()
            .0
            .baseline
            .as_deref(),
        Some(rc0.as_str())
    );

    // 4. Row 5 restore WITH trailer whose tree disagrees with M-prev's tree MUST alert and stop!
    let bad_tree_fork = GitFixture::new("badtree-fork");
    let bad_tree_pub = GitFixture::new("badtree-pub");
    let bm1 = bad_tree_fork.commit_file("t.txt", "fork-tree\n", "m1");
    bad_tree_pub.seed_from(&bad_tree_fork);
    let bad_r = bad_tree_pub.commit_file(
        "t.txt",
        "tampered-public-tree\n",
        &format!("Bad release\n\nFork-Commit: {bm1}\n"),
    );
    // Copy bad_r into fork's `public` branch so public_main == fork_public, isolating the tree check.
    run_git(
        &bad_tree_fork.bare,
        &[
            "fetch",
            "-q",
            &bad_tree_pub.url(),
            "+refs/heads/main:refs/heads/public",
        ],
    );
    assert_eq!(bad_tree_fork.public_ref().as_deref(), Some(bad_r.as_str()));
    let bt_fork_port = ScriptedPort::new([("alpha", bad_tree_fork.url())]);
    let bt_pub_port = ScriptedPort::new([("alpha", bad_tree_pub.url())]);
    let bt_store = MemoryReleaseStore::new();
    let err = ensure_baseline(
        &bt_fork_port,
        &bt_pub_port,
        &bt_store,
        "alpha",
        "main",
        None,
        "restore-tree",
    )
    .await
    .unwrap_err()
    .to_string();
    assert!(err.contains("disagrees with Fork-Commit trailer"), "{err}");
    assert!(bt_store.load_record("alpha").await.unwrap().is_none());
}

/// R5 review 5822 P2 (port.rs:1038): a validated Forgejo profile with `owner` and `api_base`
/// and `clone_url = None` MUST still resolve API metadata under BOTH local and HTTPS `fork_url`
/// overrides (never degrading to merge-subject fallback or requiring a profile `clone_url`).
#[tokio::test]
async fn api_profile_without_clone_url_preserves_metadata_under_local_and_https_overrides() {
    let sha = "4".repeat(40);
    let pr_json = serde_json::json!({
        "number": 88,
        "title": "Canonical API title without clone_url",
        "body": "Fixes #15",
        "merged": true,
        "merge_commit_sha": sha,
    })
    .to_string();
    let comments_json = serde_json::json!([{ "body": "Author-Seat: w17" }]).to_string();

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        // Two metadata lookups (local override + HTTPS override) -> 2 requests each = 4 total.
        for i in 0..4 {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut buf = [0u8; 4096];
            let _ = stream.read(&mut buf).await.unwrap();
            let body = if i % 2 == 0 {
                pr_json.as_str()
            } else {
                comments_json.as_str()
            };
            let reply = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            stream.write_all(reply.as_bytes()).await.unwrap();
        }
    });

    let hints = vec![MergeCommitHint {
        sha: sha.clone(),
        subject: "Merge pull request #88 from raw-merge-subject".into(),
        message: "Merge pull request #88 from raw-merge-subject".into(),
    }];

    for override_url in [
        "/srv/local-mirror/alpha.git",
        "https://mirror.example.invalid/acme/alpha.git",
    ] {
        let mut cfg = Config::new("test-host");
        cfg.github.repos = vec!["alpha".into()];
        cfg.forge = Some(Forge {
            default_profile: Some("internal".into()),
            profiles: BTreeMap::from([(
                "internal".into(),
                ForgeProfile {
                    provider: ForgeProvider::Forgejo,
                    owner: "acme".into(),
                    web_base: String::new(),
                    api_base: format!("http://{addr}/forge/api/v1"),
                    clone_url: format!("http://{addr}/forge/{{owner}}/{{repo}}.git"),
                },
            )]),
            repos: BTreeMap::new(),
            ..Default::default()
        });
        cfg.release = Some(ReleaseConfig {
            profile: None,
            identity: Some(test_identity()),
            credentials: BTreeMap::new(),
            reply_author: None,
            api_token_file: None,
            repos: BTreeMap::from([(
                "alpha".into(),
                ReleaseRepoConfig {
                    publication_token_file: None,
                    fork_url: Some(override_url.into()),
                    public_url: None,
                    legacy_archive: None,
                    pins: BTreeMap::new(),
                    checks: Vec::new(),
                },
            )]),
        });
        crate::testutil::name_forgejo_tokens(&mut cfg);
        cfg.validate().unwrap();
        let settings = Settings::from_config(&cfg).unwrap();
        let providers = providers_from_settings(&settings, None, None);

        let ep = providers.fork.git_endpoint("alpha").unwrap();
        assert_eq!(ep.url, override_url);
        assert_eq!(ep.auth, GitAuth::None);

        let map = providers
            .fork
            .merged_pull_requests("alpha", &hints)
            .await
            .unwrap();
        let pr = &map[&sha];
        assert_eq!(
            pr.title, "Canonical API title without clone_url",
            "override={override_url}"
        );
        assert_eq!(pr.author_seats, vec!["w17".to_string()]);
    }
    server.await.unwrap();
}

/// R5 review 5822 P2 (port.rs:145 and :180):
/// - Commas inside `<...>` continuation URLs (e.g. cursors) and commas/semicolons inside quoted
///   parameters (`title="a, b; c"`) are parsed without splitting the target.
/// - Two conflicting `rel="next"` targets (or a foreign second `rel="next"` target) combined into
///   ONE `Link` header field fail closed.
#[tokio::test]
async fn link_header_commas_in_target_quoted_params_and_same_field_conflicts() {
    let sha = "5".repeat(40);
    let pr_json = serde_json::json!({
        "number": 91,
        "title": "Link RFC 8288 edge cases",
        "body": "",
        "merged": true,
        "merged_at": "2026-12-03T11:00:00Z",
        "merge_commit_sha": sha,
    })
    .to_string();
    let p1_comments = serde_json::json!([{ "body": "page one" }]).to_string();
    let p2_comments = serde_json::json!([{ "body": "Author-Seat: w17" }]).to_string();
    let hints = vec![MergeCommitHint {
        sha: sha.clone(),
        subject: "Merge pull request #91 from cursor".into(),
        message: "Merge pull request #91 from cursor".into(),
    }];

    // 1. Forgejo loopback:
    //    Run 1 (reqs 0..2): comma inside cursor URL + comma/semicolon inside quoted title param -> succeeds!
    //    Run 2 (reqs 3..4): two different `rel="next"` targets in ONE Link field -> conflict error!
    //    Run 3 (reqs 5..6): valid first `rel="next"` + foreign second `rel="next"` in ONE Link field -> foreign error!
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let pr_r = pr_json.clone();
    let p1_r = p1_comments.clone();
    let p2_r = p2_comments.clone();
    let server = tokio::spawn(async move {
        for i in 0..7 {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut buf = [0u8; 4096];
            let n = stream.read(&mut buf).await.unwrap();
            let req = String::from_utf8_lossy(&buf[..n]);
            let (extra, body) = match i {
                0 | 3 | 5 => (String::new(), pr_r.as_str()),
                1 => (
                    format!(
                        "Link: <http://{addr}/forge/api/v1/repos/acme/alpha/issues/91/comments?cursor=abc,def&page=2>; title=\"a, b; c\"; rel=\"next\"\r\n"
                    ),
                    p1_r.as_str(),
                ),
                2 => {
                    assert!(
                        req.contains("cursor=abc,def&page=2"),
                        "comma cursor must survive Link parsing: {req}"
                    );
                    (String::new(), p2_r.as_str())
                }
                4 => (
                    format!(
                        "Link: <http://{addr}/forge/api/v1/repos/acme/alpha/issues/91/comments?page=2>; rel=\"next\", <http://{addr}/forge/api/v1/repos/acme/alpha/issues/91/comments?page=3>; rel=\"next\"\r\n"
                    ),
                    p1_r.as_str(),
                ),
                _ => (
                    format!(
                        "Link: <http://{addr}/forge/api/v1/repos/acme/alpha/issues/91/comments?page=2>; rel=\"next\", <https://evil.example.invalid/forge/api/v1/p3>; rel=\"next\"\r\n"
                    ),
                    p1_r.as_str(),
                ),
            };
            let reply = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\n{extra}Content-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            stream.write_all(reply.as_bytes()).await.unwrap();
        }
    });

    let forgejo = ForgejoProvider::new(
        "acme".into(),
        format!("http://{addr}/forge/api/v1"),
        "https://forge.example.invalid/forge/{owner}/{repo}.git".into(),
        None,
    )
    .unwrap();

    let map = forgejo.merged_pull_requests("alpha", &hints).await.unwrap();
    assert_eq!(map[&sha].author_seats, vec!["w17".to_string()]);

    let conflict_err = forgejo
        .merged_pull_requests("alpha", &hints)
        .await
        .unwrap_err()
        .to_string();
    assert!(
        conflict_err.contains("conflicting pagination continuation"),
        "expected same-field conflict error: {conflict_err}"
    );

    let foreign_err = forgejo
        .merged_pull_requests("alpha", &hints)
        .await
        .unwrap_err()
        .to_string();
    assert!(
        foreign_err.contains("foreign pagination continuation"),
        "expected same-field foreign error: {foreign_err}"
    );
    server.await.unwrap();

    // 2. GitHub CLI: comma cursor + same-field conflicting `rel="next"`.
    let comma_p1 = format!(
        "HTTP/2 200\r\nLink: <https://ghe.example.invalid/api/v3/repos/acme/alpha/issues/91/comments?cursor=x,y&page=2>; title=\"p, 2\"; rel=\"next\"\r\n\r\n{p1_comments}"
    );
    let ok_p2 = format!("HTTP/2 200\r\n\r\n{p2_comments}");
    let gh_ok = GithubProvider::new_cli(
        FakeGh::default()
            .on("pulls/91", &pr_json)
            .on("cursor=x,y&page=2", &ok_p2)
            .on("comments?per_page=50", &comma_p1),
        "acme".into(),
        "https://ghe.example.invalid/api/v3".into(),
        "https://ghe.example.invalid/{owner}/{repo}.git".into(),
        None,
    )
    .unwrap();
    let map = gh_ok.merged_pull_requests("alpha", &hints).await.unwrap();
    assert_eq!(map[&sha].author_seats, vec!["w17".to_string()]);

    let conflict_p1 = format!(
        "HTTP/2 200\r\nLink: <https://ghe.example.invalid/api/v3/p2>; rel=\"next\", <https://ghe.example.invalid/api/v3/p3>; rel=\"next\"\r\n\r\n{p1_comments}"
    );
    let gh_conflict = GithubProvider::new_cli(
        FakeGh::default()
            .on("pulls/91", &pr_json)
            .on("comments?per_page=50", &conflict_p1),
        "acme".into(),
        "https://ghe.example.invalid/api/v3".into(),
        "https://ghe.example.invalid/{owner}/{repo}.git".into(),
        None,
    )
    .unwrap();
    let err = gh_conflict
        .merged_pull_requests("alpha", &hints)
        .await
        .unwrap_err()
        .to_string();
    assert!(
        err.contains("conflicting pagination continuation"),
        "GitHub CLI same-field conflict must fail: {err}"
    );
}

/// R5 P1 (store.rs:297):
/// - On live JetStream with a 1-second lock lifetime, the release lease background refresher
///   keeps the lease live past `max_age` so a second holder cannot steal it while held.
/// - In both `write_baseline` and `ensure_baseline`, if lease ownership transfers before the
///   record or ref write, the displaced writer stops with `Error::LeaseLost` and writes neither
///   the baseline record nor fork `refs/heads/public`.
#[cfg(feature = "integration-tests")]
#[tokio::test]
async fn live_release_lease_renews_past_max_age_and_fences_displaced_writer() {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::Duration;

    use super::store::{ReleaseLease, lease_key};
    use crate::Error;

    // Wrapper store that simulates lease ownership transfer right after lease acquisition
    // (when the baseline flow reads the record after Git fetches, before writing).
    struct DisplacingStore<S> {
        inner: S,
        displace_once: AtomicBool,
        on_displace: Box<dyn Fn() + Send + Sync>,
    }

    impl<S: ReleaseStore> ReleaseStore for DisplacingStore<S> {
        fn load_record<'a>(
            &'a self,
            repo: &'a str,
        ) -> BoxFuture<'a, Result<Option<(ReleaseBackRecord, u64)>>> {
            Box::pin(async move {
                let res = self.inner.load_record(repo).await?;
                if self.displace_once.swap(false, Ordering::SeqCst) {
                    (self.on_displace)();
                }
                Ok(res)
            })
        }

        fn save_record<'a>(
            &'a self,
            repo: &'a str,
            record: &'a ReleaseBackRecord,
            expected_revision: u64,
        ) -> BoxFuture<'a, Result<u64>> {
            ReleaseStore::save_record(&self.inner, repo, record, expected_revision)
        }

        fn save_record_fenced<'a>(
            &'a self,
            repo: &'a str,
            record: &'a ReleaseBackRecord,
            expected_revision: u64,
            lease: &'a ReleaseLease,
        ) -> BoxFuture<'a, Result<u64>> {
            ReleaseStore::save_record_fenced(&self.inner, repo, record, expected_revision, lease)
        }

        fn lease_clock(&self) -> Option<&super::store::VirtualLeaseClock> {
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
    }

    // 1. Deterministic displacement check for both `write_baseline` and `ensure_baseline`.
    for mode in ["write_baseline", "ensure_baseline"] {
        let fork = GitFixture::new(&format!("disp-fork-{mode}"));
        let public = GitFixture::new(&format!("disp-pub-{mode}"));
        let archive = GitFixture::new(&format!("disp-arch-{mode}"));
        let c0 = fork.commit_file("a.txt", "0\n", "import");
        public.seed_from(&fork);
        archive.seed_from(&fork);

        let fork_port = ScriptedPort::new([("alpha", fork.url())]);
        let pub_port = ScriptedPort::new([("alpha", public.url())]);

        // Share the exact same `MemoryReleaseStore` between the wrapper and callback.
        struct SharedMem(Arc<MemoryReleaseStore>);
        impl ReleaseStore for SharedMem {
            fn load_record<'a>(
                &'a self,
                repo: &'a str,
            ) -> BoxFuture<'a, Result<Option<(ReleaseBackRecord, u64)>>> {
                self.0.load_record(repo)
            }
            fn save_record<'a>(
                &'a self,
                repo: &'a str,
                record: &'a ReleaseBackRecord,
                expected_revision: u64,
            ) -> BoxFuture<'a, Result<u64>> {
                self.0.save_record(repo, record, expected_revision)
            }
            fn save_record_fenced<'a>(
                &'a self,
                repo: &'a str,
                record: &'a ReleaseBackRecord,
                expected_revision: u64,
                lease: &'a ReleaseLease,
            ) -> BoxFuture<'a, Result<u64>> {
                self.0
                    .save_record_fenced(repo, record, expected_revision, lease)
            }
            fn lease_clock(&self) -> Option<&super::store::VirtualLeaseClock> {
                self.0.lease_clock()
            }
            fn acquire_release_lease<'a>(
                &'a self,
                repo: &'a str,
                holder: &'a str,
                fork_ep: Option<&'a GitEndpoint>,
            ) -> BoxFuture<'a, Result<ReleaseLease>> {
                self.0.acquire_release_lease(repo, holder, fork_ep)
            }
            fn load_bump<'a>(
                &'a self,
                repo: &'a str,
            ) -> BoxFuture<'a, Result<Option<BumpBinding>>> {
                self.0.load_bump(repo)
            }
            fn load_intake<'a>(
                &'a self,
                repo: &'a str,
            ) -> BoxFuture<'a, Result<Vec<IntakeRecord>>> {
                self.0.load_intake(repo)
            }
        }

        let mem = Arc::new(MemoryReleaseStore::new());
        let mem_cb = Arc::clone(&mem);
        let store = DisplacingStore {
            inner: SharedMem(Arc::clone(&mem)),
            displace_once: AtomicBool::new(true),
            on_displace: Box::new(move || {
                mem_cb.transfer_lease("alpha", "replacement-holder");
            }),
        };

        let err = if mode == "write_baseline" {
            write_baseline(&fork_port, &pub_port, &store, "alpha", "main", &c0, "orig")
                .await
                .unwrap_err()
        } else {
            ensure_baseline(
                &fork_port,
                &pub_port,
                &store,
                "alpha",
                "main",
                Some(&archive.url()),
                "orig",
            )
            .await
            .unwrap_err()
        };
        assert!(
            matches!(err, Error::LeaseLost(_)),
            "{mode}: expected Error::LeaseLost on displaced writer, got {err:?}"
        );
        assert!(
            mem.load_record("alpha").await.unwrap().is_none(),
            "{mode}: displaced writer must not write baseline record"
        );
        assert!(
            fork.public_ref().is_none(),
            "{mode}: displaced writer must not create fork public ref"
        );
    }

    // 2. Live JetStream with `locks_max_age = 1s`:
    //    (a) Background renewal keeps the lease live past 1s so a second holder is refused.
    //    (b) Transferring the live lease via `lock_take_over` fences a paused `write_baseline`
    //        so neither record nor fork `public` is written.
    let Some(hub) = crate::live_tests::hub() else {
        return;
    };
    let bus = hgl_ai_bus::Bus::connect_url(hub.url_for_test(), None)
        .await
        .unwrap();
    bus.provision_with(hgl_ai_bus::ProvisionOptions {
        locks_max_age: Duration::from_secs(1),
    })
    .await
    .unwrap();
    let store = BusReleaseStore::new(&bus);

    let lease = store
        .acquire_release_lease("lease-renew", "holder-1", None)
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(1350)).await;
    assert!(
        matches!(
            bus.lock_acquire(&lease_key("lease-renew"), "holder-2")
                .await,
            Err(hgl_ai_bus::BusError::Held { .. })
        ),
        "refreshed release lease must block a second acquirer past locks_max_age"
    );
    lease.confirm("still held after 1.35s").await.unwrap();
    lease.release().await.unwrap();
    let second = bus
        .lock_acquire(&lease_key("lease-renew"), "holder-2")
        .await
        .unwrap();
    second.release().await.unwrap();

    // Live JetStream lease transfer during `write_baseline` (uses its own default-TTL hub so
    // heavy load never causes an unintended 1s claim expiry during the Git push).
    let Some(hub_disp) = crate::live_tests::hub() else {
        return;
    };
    let bus_disp = hgl_ai_bus::Bus::connect_url(hub_disp.url_for_test(), None)
        .await
        .unwrap();
    bus_disp.provision().await.unwrap();
    let store_disp = BusReleaseStore::new(&bus_disp);

    let fork = GitFixture::new("live-disp-fork");
    let public = GitFixture::new("live-disp-pub");
    let c0 = fork.commit_file("a.txt", "0\n", "import");
    public.seed_from(&fork);
    let fork_port = ScriptedPort::new([("live-disp", fork.url())]);
    let pub_port = ScriptedPort::new([("live-disp", public.url())]);

    struct LiveDisplacingStore<'a> {
        inner: BusReleaseStore<'a>,
        fork_ep: GitEndpoint,
        transferred: AtomicBool,
        replacement: Mutex<Option<ReleaseLease>>,
    }

    impl ReleaseStore for LiveDisplacingStore<'_> {
        fn load_record<'a>(
            &'a self,
            repo: &'a str,
        ) -> BoxFuture<'a, Result<Option<(ReleaseBackRecord, u64)>>> {
            Box::pin(async move {
                let res = self.inner.load_record(repo).await?;
                if !self.transferred.swap(true, Ordering::SeqCst) {
                    let replacement = self
                        .inner
                        .take_over_release_lease(
                            repo,
                            "replacement",
                            "orig-live",
                            Some(&self.fork_ep),
                        )
                        .await
                        .unwrap();
                    *self.replacement.lock().unwrap() = Some(replacement);
                }
                Ok(res)
            })
        }

        fn save_record<'a>(
            &'a self,
            repo: &'a str,
            record: &'a ReleaseBackRecord,
            expected_revision: u64,
        ) -> BoxFuture<'a, Result<u64>> {
            ReleaseStore::save_record(&self.inner, repo, record, expected_revision)
        }

        fn save_record_fenced<'a>(
            &'a self,
            repo: &'a str,
            record: &'a ReleaseBackRecord,
            expected_revision: u64,
            lease: &'a ReleaseLease,
        ) -> BoxFuture<'a, Result<u64>> {
            ReleaseStore::save_record_fenced(&self.inner, repo, record, expected_revision, lease)
        }

        fn lease_clock(&self) -> Option<&super::store::VirtualLeaseClock> {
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
    }

    let live_disp = LiveDisplacingStore {
        inner: BusReleaseStore::new(&bus_disp),
        fork_ep: GitEndpoint::unauthenticated(fork.url()),
        transferred: AtomicBool::new(false),
        replacement: Mutex::new(None),
    };
    let err = write_baseline(
        &fork_port,
        &pub_port,
        &live_disp,
        "live-disp",
        "main",
        &c0,
        "orig-live",
    )
    .await
    .unwrap_err();
    assert!(
        matches!(err, Error::LeaseLost(_)),
        "live displaced write_baseline must fail with Error::LeaseLost, got {err:?}"
    );
    assert!(store_disp.load_record("live-disp").await.unwrap().is_none());
    assert!(fork.public_ref().is_none());
    let rep = live_disp.replacement.lock().unwrap().take();
    if let Some(rep) = rep {
        let _ = rep.release().await;
    }
}

/// R5 P1 (release_back.rs:715) + #835 comment 28633 (interrupted second cut-over):
/// - Closed record at G stops ordinary release operations (`ensure_baseline`, `plan_dry_run`)
///   and alerts on a third `fork public` value without overwriting it.
/// - Interrupt BEFORE the ref write (blocked `refs/heads/public.lock`): persists
///   `pending_public_move { from: Some(G), to: B }`; retry and contending `ensure_baseline`
///   complete the move `G -> B` once and clear `pending_public_move`.
/// - Interrupt AFTER the ref write (`fork public == B` with `pending_public_move` still set):
///   both `ensure_baseline` and `write_baseline` recognize completion and clear `pending_public_move`.
/// - At a third value X (`!= G && != B`), `write_baseline`, `ensure_baseline`, and `plan_dry_run`
///   each alert and preserve X and the record.
#[tokio::test]
#[cfg(feature = "integration-tests")]
async fn second_cutover_resumes_after_blocked_public_ref_and_rejects_unrelated_move() {
    use std::sync::Arc;

    let fork = GitFixture::new("resume-gb-fork");
    let public = GitFixture::new("resume-gb-pub");
    let old_pub = fork.commit_file("f.txt", "0\n", "went back commit G");
    let third_commit = fork.commit_file("f.txt", "1\n", "unrelated third commit X");
    let new_b = fork.commit_file("f.txt", "2\n", "new cut-over baseline B");
    public.seed_from(&fork);
    fork.set_public(&old_pub);
    let (new_m, _) = fork.merge_feature(
        "post-cutover",
        &[("f.txt", "3\n", "post second cutover")],
        "Merge pull request #12 from post-cutover",
    );

    let fork_port = Arc::new(ScriptedPort::new([("alpha", fork.url())]));
    let pub_port = Arc::new(ScriptedPort::new([("alpha", public.url())]));
    let store = Arc::new(MemoryReleaseStore::new());
    store.set_record("alpha", ReleaseBackRecord::closed(&old_pub));

    let id = test_identity();
    let fleet = vec!["alpha".to_string()];
    let repo_pins = BTreeMap::new();
    let opts = PrepareOpts {
        repo: "alpha",
        history: History::Full,
        identity: &id,
        now: fixed_time(),
        branch: "main",
        fleet_repos: &fleet,
        wrapper: "",
        wrapper_pins: &[],
        repo_pins: &repo_pins,
        known_owners: &[],
        legacy_archive: None,
    };

    // 1. Closed record stops ordinary release operations (`plan_dry_run` and `ensure_baseline`).
    let err = plan_dry_run(fork_port.as_ref(), pub_port.as_ref(), store.as_ref(), &opts)
        .await
        .unwrap_err()
        .to_string();
    assert!(err.contains("is closed"), "{err}");
    let err = ensure_baseline(
        fork_port.as_ref(),
        pub_port.as_ref(),
        store.as_ref(),
        "alpha",
        "main",
        None,
        "closed-check",
    )
    .await
    .unwrap_err()
    .to_string();
    assert!(err.contains("is closed"), "{err}");

    // Closed record with fork `public` at a third value X MUST alert and preserve X!
    fork.set_public(&third_commit);
    let err = write_baseline(
        fork_port.as_ref(),
        pub_port.as_ref(),
        store.as_ref(),
        "alpha",
        "main",
        &new_b,
        "closed-third",
    )
    .await
    .unwrap_err()
    .to_string();
    assert!(err.contains("disagrees with closed record"), "{err}");
    assert_eq!(fork.public_ref().as_deref(), Some(third_commit.as_str()));
    fork.set_public(&old_pub);

    // 2. Interrupt BEFORE ref write (block `refs/heads/public.lock`).
    let lock_file = fork.bare.join("refs/heads/public.lock");
    std::fs::write(&lock_file, b"blocked\n").unwrap();
    assert!(
        write_baseline(
            fork_port.as_ref(),
            pub_port.as_ref(),
            store.as_ref(),
            "alpha",
            "main",
            &new_b,
            "attempt-1",
        )
        .await
        .is_err(),
        "blocked refs/heads/public update must fail"
    );
    let (mid_rec, _) = store.load_record("alpha").await.unwrap().unwrap();
    assert_eq!(mid_rec.baseline.as_deref(), Some(new_b.as_str()));
    let pending = mid_rec
        .pending_public_move
        .as_ref()
        .expect("pending_public_move must be persisted");
    assert_eq!(pending.from.as_deref(), Some(old_pub.as_str()));
    assert_eq!(pending.to, new_b);
    assert_eq!(fork.public_ref().as_deref(), Some(old_pub.as_str()));

    // Dry-run previews from B without mutating fork `public` or the record.
    let preview = plan_dry_run(fork_port.as_ref(), pub_port.as_ref(), store.as_ref(), &opts)
        .await
        .unwrap();
    assert_eq!(preview.base_release, new_b);
    assert_eq!(fork.public_ref().as_deref(), Some(old_pub.as_str()));

    // Remove lock and contend `write_baseline` retry against `ensure_baseline` (release-back /
    // going-back): both serialize on the release lease, move G -> B once, and clear pending state!
    std::fs::remove_file(&lock_file).unwrap();
    let (res_step3, res_ensure) = tokio::join!(
        write_baseline(
            fork_port.as_ref(),
            pub_port.as_ref(),
            store.as_ref(),
            "alpha",
            "main",
            &new_b,
            "attempt-2",
        ),
        ensure_baseline(
            fork_port.as_ref(),
            pub_port.as_ref(),
            store.as_ref(),
            "alpha",
            "main",
            None,
            "contending-release",
        )
    );
    assert!(res_step3.unwrap().pending_public_move.is_none());
    assert_eq!(res_ensure.unwrap().base_release, new_b);
    assert_eq!(fork.public_ref().as_deref(), Some(new_b.as_str()));
    let (final_rec, _) = store.load_record("alpha").await.unwrap().unwrap();
    assert!(final_rec.pending_public_move.is_none());

    // Dry-run succeeds from `new_b` to `new_m`!
    let plan = plan_dry_run(fork_port.as_ref(), pub_port.as_ref(), store.as_ref(), &opts)
        .await
        .unwrap();
    assert_eq!(plan.base_release, new_b);
    assert_eq!(plan.fork_commit, new_m);

    // 3. Interrupt AFTER ref write: `fork public` already at B while record still holds
    //    `pending_public_move { from: Some(G), to: B }`. Both `ensure_baseline` and `write_baseline`
    //    recognize completion and clear `pending_public_move`.
    for mode in ["ensure_baseline", "write_baseline"] {
        let mut after_ref = ReleaseBackRecord::from_baseline(&new_b);
        after_ref.pending_public_move = Some(super::PendingPublicMove {
            from: Some(old_pub.clone()),
            to: new_b.clone(),
        });
        store.set_record("alpha", after_ref);
        assert_eq!(fork.public_ref().as_deref(), Some(new_b.as_str()));
        if mode == "ensure_baseline" {
            let st = ensure_baseline(
                fork_port.as_ref(),
                pub_port.as_ref(),
                store.as_ref(),
                "alpha",
                "main",
                None,
                "after-ref-ensure",
            )
            .await
            .unwrap();
            assert_eq!(st.base_release, new_b);
        } else {
            let rec = write_baseline(
                fork_port.as_ref(),
                pub_port.as_ref(),
                store.as_ref(),
                "alpha",
                "main",
                &new_b,
                "after-ref-step3",
            )
            .await
            .unwrap();
            assert!(rec.pending_public_move.is_none());
        }
        assert!(
            store
                .load_record("alpha")
                .await
                .unwrap()
                .unwrap()
                .0
                .pending_public_move
                .is_none(),
            "{mode}: must clear pending_public_move when public is already at B"
        );
        assert_eq!(fork.public_ref().as_deref(), Some(new_b.as_str()));
    }

    // 4. Third value X while `pending_public_move` is set: `write_baseline`, `ensure_baseline`,
    //    and `plan_dry_run` ALL alert and preserve X and the record!
    fork.set_public(&old_pub);
    store.set_record("alpha", ReleaseBackRecord::closed(&old_pub));
    std::fs::write(&lock_file, b"blocked\n").unwrap();
    assert!(
        write_baseline(
            fork_port.as_ref(),
            pub_port.as_ref(),
            store.as_ref(),
            "alpha",
            "main",
            &new_b,
            "attempt-3",
        )
        .await
        .is_err()
    );
    std::fs::remove_file(&lock_file).unwrap();
    fork.set_public(&third_commit);

    for (label, err) in [
        (
            "write_baseline",
            write_baseline(
                fork_port.as_ref(),
                pub_port.as_ref(),
                store.as_ref(),
                "alpha",
                "main",
                &new_b,
                "attempt-4",
            )
            .await
            .unwrap_err()
            .to_string(),
        ),
        (
            "ensure_baseline",
            ensure_baseline(
                fork_port.as_ref(),
                pub_port.as_ref(),
                store.as_ref(),
                "alpha",
                "main",
                None,
                "attempt-4-ensure",
            )
            .await
            .unwrap_err()
            .to_string(),
        ),
        (
            "plan_dry_run",
            plan_dry_run(fork_port.as_ref(), pub_port.as_ref(), store.as_ref(), &opts)
                .await
                .unwrap_err()
                .to_string(),
        ),
    ] {
        assert!(
            err.contains("disagrees with pending second cut-over expected ref"),
            "{label}: {err}"
        );
    }
    assert_eq!(fork.public_ref().as_deref(), Some(third_commit.as_str()));
    assert!(
        store
            .load_record("alpha")
            .await
            .unwrap()
            .unwrap()
            .0
            .pending_public_move
            .is_some(),
        "record must remain untouched on unrelated ref mismatch"
    );
}

/// R5 P1 (release_back.rs:1027): restore with a `Fork-Commit` trailer MUST verify allowed release
/// parent layouts — 1 parent (`squash`) or 2 parents with trailer second (`full`) — and refuse
/// 0-parent (parentless), mismatched 2-parent, or 3-parent commits leaving the record empty.
#[tokio::test]
#[cfg(feature = "integration-tests")]
async fn restore_rejects_invalid_release_parent_layouts_and_accepts_valid_squash_and_full() {
    let fork = GitFixture::new("parent-fork");
    let c0 = fork.commit_file("a.txt", "0\n", "init");
    let (m1, _) = fork.merge_feature(
        "f1",
        &[("a.txt", "1\n", "one")],
        "Merge pull request #1 from f1",
    );
    let extra_branch = fork.commit_file("b.txt", "extra\n", "extra");
    let m1_tree = fork.tree(&m1);
    let msg = format!(
        "Release alpha at {}\n\nFork-Commit: {m1}\n",
        crate::short(&m1)
    );

    // Helper: create a bare public repo with a commit having exact `parents` and `m1_tree`,
    // mirror it to `fork`'s `refs/heads/public`, and run `ensure_baseline` with an empty record.
    let run_restore_case = |label: &str, parents: &[&str]| {
        let public = GitFixture::new(&format!("parent-pub-{label}"));
        public.seed_from(&fork);
        let mut args = vec!["commit-tree", m1_tree.as_str()];
        for p in parents {
            args.push("-p");
            args.push(p);
        }
        args.push("-m");
        args.push(&msg);
        let tip = run_git(&public.bare, &args);
        run_git(&public.bare, &["update-ref", "refs/heads/main", &tip]);
        run_git(
            &fork.bare,
            &[
                "fetch",
                "-q",
                &public.url(),
                "+refs/heads/main:refs/heads/public",
            ],
        );
        (public, tip)
    };

    // 1. Parentless root commit (0 parents) -> MUST FAIL and leave record empty!
    let (pub0, _) = run_restore_case("zero", &[]);
    let fork_port = ScriptedPort::new([("alpha", fork.url())]);
    let store0 = MemoryReleaseStore::new();
    let err = ensure_baseline(
        &fork_port,
        &ScriptedPort::new([("alpha", pub0.url())]),
        &store0,
        "alpha",
        "main",
        None,
        "restore-0",
    )
    .await
    .unwrap_err()
    .to_string();
    assert!(err.contains("invalid release parent layout"), "{err}");
    assert!(store0.load_record("alpha").await.unwrap().is_none());

    // 2. Two parents with WRONG second parent (`[c0, extra_branch]`, second != m1) -> MUST FAIL!
    let (pub_wrong2, _) = run_restore_case("wrong2", &[&c0, &extra_branch]);
    let store_w2 = MemoryReleaseStore::new();
    let err = ensure_baseline(
        &fork_port,
        &ScriptedPort::new([("alpha", pub_wrong2.url())]),
        &store_w2,
        "alpha",
        "main",
        None,
        "restore-w2",
    )
    .await
    .unwrap_err()
    .to_string();
    assert!(err.contains("invalid release parent layout"), "{err}");
    assert!(store_w2.load_record("alpha").await.unwrap().is_none());

    // 3. Three parents (octopus `[c0, m1, extra_branch]`) -> MUST FAIL!
    let (pub3, _) = run_restore_case("three", &[&c0, &m1, &extra_branch]);
    let store3 = MemoryReleaseStore::new();
    let err = ensure_baseline(
        &fork_port,
        &ScriptedPort::new([("alpha", pub3.url())]),
        &store3,
        "alpha",
        "main",
        None,
        "restore-3",
    )
    .await
    .unwrap_err()
    .to_string();
    assert!(err.contains("invalid release parent layout"), "{err}");
    assert!(store3.load_record("alpha").await.unwrap().is_none());

    // 3b. Raw commit with duplicate two parents (`[m1, m1]`) -> MUST FAIL!
    //     (`git commit-tree -p X -p X` deduplicates parents, so construct the raw commit object.)
    let pub_dup = GitFixture::new("parent-pub-dup2");
    pub_dup.seed_from(&fork);
    let raw_dup_commit = format!(
        "tree {m1_tree}\nparent {m1}\nparent {m1}\nauthor Test <test@example.invalid> 0 +0000\ncommitter Test <test@example.invalid> 0 +0000\n\n{msg}"
    );
    let mut hash_cmd = std::process::Command::new("git")
        .current_dir(&pub_dup.bare)
        .args(["hash-object", "-t", "commit", "-w", "--stdin"])
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    {
        use std::io::Write;
        hash_cmd
            .stdin
            .as_mut()
            .unwrap()
            .write_all(raw_dup_commit.as_bytes())
            .unwrap();
    }
    let hash_out = hash_cmd.wait_with_output().unwrap();
    assert!(hash_out.status.success());
    let dup_tip = String::from_utf8(hash_out.stdout)
        .unwrap()
        .trim()
        .to_string();
    run_git(&pub_dup.bare, &["update-ref", "refs/heads/main", &dup_tip]);
    run_git(
        &fork.bare,
        &[
            "fetch",
            "-q",
            &pub_dup.url(),
            "+refs/heads/main:refs/heads/public",
        ],
    );
    let store_dup = MemoryReleaseStore::new();
    let err = ensure_baseline(
        &fork_port,
        &ScriptedPort::new([("alpha", pub_dup.url())]),
        &store_dup,
        "alpha",
        "main",
        None,
        "restore-dup2",
    )
    .await
    .unwrap_err()
    .to_string();
    assert!(err.contains("invalid release parent layout"), "{err}");
    assert!(store_dup.load_record("alpha").await.unwrap().is_none());

    // 4. One parent (`[c0]`) -> valid Squash restore!
    let (pub1, tip1) = run_restore_case("one", &[&c0]);
    let store1 = MemoryReleaseStore::new();
    ensure_baseline(
        &fork_port,
        &ScriptedPort::new([("alpha", pub1.url())]),
        &store1,
        "alpha",
        "main",
        None,
        "restore-1",
    )
    .await
    .unwrap();
    let rec1 = store1.load_record("alpha").await.unwrap().unwrap().0;
    let conf1 = rec1.confirmed.unwrap();
    assert_eq!(conf1.release_commit, tip1);
    assert_eq!(conf1.fork_commit, m1);
    assert_eq!(conf1.history, History::Squash);

    // 5. Two parents (`[c0, m1]`) -> valid Full restore!
    let (pub2, tip2) = run_restore_case("two", &[&c0, &m1]);
    let store2 = MemoryReleaseStore::new();
    ensure_baseline(
        &fork_port,
        &ScriptedPort::new([("alpha", pub2.url())]),
        &store2,
        "alpha",
        "main",
        None,
        "restore-2",
    )
    .await
    .unwrap();
    let rec2 = store2.load_record("alpha").await.unwrap().unwrap().0;
    let conf2 = rec2.confirmed.unwrap();
    assert_eq!(conf2.release_commit, tip2);
    assert_eq!(conf2.fork_commit, m1);
    assert_eq!(conf2.history, History::Full);
}

/// #835 comment 28633 (lost record at an old full release vs genuine current-epoch release):
/// - Genuine current-epoch full release R1 (not an ancestor of fork main): losing the record
///   recovers `ConfirmedRelease { release_commit: R1, fork_commit: m1, history: Full }` and starts
///   the next manifest at `m1`.
/// - Second cut-over at `B = R1` (fork imported from GitHub's `R1`, which still carries Epoch 1's
///   `Fork-Commit: m1` trailer): losing the record before the first new release recovers baseline
///   `B = P = R1` (NOT `M-prev = m1`), so equal tips have nothing outstanding (allowing going back
///   without another release) and the first new release's manifest starts at `R1`, excluding `R1`
///   and Epoch 1's PRs.
#[tokio::test]
#[cfg(feature = "integration-tests")]
async fn lost_record_at_old_full_release_vs_genuine_current_epoch_release() {
    let fork1 = GitFixture::new("epoch1-fork");
    let public = GitFixture::new("epoch-pub");
    let store1 = MemoryReleaseStore::new();
    fork1.commit_file("a.txt", "0\n", "epoch1 cutover");
    seed_cutover_baseline("alpha", &fork1, &public, &store1);

    let (m1, _) = fork1.merge_feature(
        "epoch1-feat",
        &[("a.txt", "1\n", "epoch1 change")],
        "Merge pull request #1 from epoch1-feat",
    );
    let fork1_port = ScriptedPort::new([("alpha", fork1.url())]);
    let pub_port = ScriptedPort::new([("alpha", public.url())]);
    let id = test_identity();
    let fleet = vec!["alpha".to_string()];
    let repo_pins = BTreeMap::new();
    let opts = PrepareOpts {
        repo: "alpha",
        history: History::Full,
        identity: &id,
        now: fixed_time(),
        branch: "main",
        fleet_repos: &fleet,
        wrapper: "",
        wrapper_pins: &[],
        repo_pins: &repo_pins,
        known_owners: &[],
        legacy_archive: None,
    };

    // Epoch 1: genuine FULL release R1 carrying `Fork-Commit: m1` (R1 is NOT on fork1 main).
    let r1_prep = prepare_release(&fork1_port, &pub_port, &store1, &opts)
        .await
        .unwrap();
    let r1_sha = r1_prep.plan.release_commit.clone();
    confirm_on_public(&r1_prep, &fork1, &public, &store1).await;
    assert!(!fork1.is_ancestor(&r1_sha, &fork1.head()));

    // 1. Recovery from genuine current-epoch release R1 after record loss:
    let (m2, _) = fork1.merge_feature(
        "epoch1-feat2",
        &[("a.txt", "2\n", "epoch1 change 2")],
        "Merge pull request #2 from epoch1-feat2",
    );
    store1.remove_record("alpha");
    let st_epoch1 = ensure_baseline(
        &fork1_port,
        &pub_port,
        &store1,
        "alpha",
        "main",
        None,
        "restore-epoch1",
    )
    .await
    .unwrap();
    assert_eq!(st_epoch1.base_release, r1_sha);
    assert_eq!(st_epoch1.base_fork_commit, m1);
    let rec_epoch1 = store1.load_record("alpha").await.unwrap().unwrap().0;
    let conf_epoch1 = rec_epoch1
        .confirmed
        .expect("genuine current-epoch release must rebuild ConfirmedRelease");
    assert_eq!(conf_epoch1.release_commit, r1_sha);
    assert_eq!(conf_epoch1.fork_commit, m1);
    assert_eq!(conf_epoch1.history, History::Full);

    let plan_epoch1 = plan_dry_run(&fork1_port, &pub_port, &store1, &opts)
        .await
        .unwrap();
    assert_eq!(plan_epoch1.fork_commit, m2);
    assert_eq!(plan_epoch1.manifest.entries.len(), 1);
    assert_eq!(plan_epoch1.manifest.entries[0].pr, Some(2));

    // 2. Epoch 2: went back at R1, then cut over AGAIN at B = R1 (fork2 imported from public = R1,
    //    so R1 IS an ancestor of fork2 main while carrying Epoch 1's `Fork-Commit: m1` trailer!).
    let fork2 = GitFixture::new("epoch2-fork");
    fork2.seed_from(&public);
    fork2.set_public(&r1_sha);
    assert_eq!(fork2.head(), r1_sha);
    assert!(fork2.is_ancestor(&r1_sha, &fork2.head()));

    let fork2_port = ScriptedPort::new([("alpha", fork2.url())]);
    let store2 = MemoryReleaseStore::new(); // Record lost before first new release!

    // 2a. Equal tips (`fork2 main == public main == R1`): recovers B = P = R1 as baseline,
    //     NOT `M-prev = m1`, so nothing is outstanding (going back needs no extra release).
    let st_equal = ensure_baseline(
        &fork2_port,
        &pub_port,
        &store2,
        "alpha",
        "main",
        None,
        "restore-epoch2-equal",
    )
    .await
    .unwrap();
    assert_eq!(st_equal.base_release, r1_sha);
    assert_eq!(st_equal.base_fork_commit, r1_sha);
    assert_eq!(st_equal.baseline.as_deref(), Some(r1_sha.as_str()));
    let rec_equal = store2.load_record("alpha").await.unwrap().unwrap().0;
    assert_eq!(rec_equal.baseline.as_deref(), Some(r1_sha.as_str()));
    assert_eq!(rec_equal.initial_public.as_deref(), Some(r1_sha.as_str()));
    assert!(
        rec_equal.confirmed.is_none(),
        "second cut-over restore at old full release must recover baseline, not old confirmed release"
    );

    let err_equal = plan_dry_run(&fork2_port, &pub_port, &store2, &opts)
        .await
        .unwrap_err()
        .to_string();
    assert!(
        err_equal.contains("nothing to release"),
        "equal tips at B = R1 must have nothing outstanding: {err_equal}"
    );

    // 2b. Land a new Epoch 2 change (PR #20) on top of R1, lose the record again before the
    //     first new release: dry-run recovers B = P = R1, starts manifest at R1, excludes old
    //     release R1 and Epoch 1 PR #1, and lists ONLY PR #20!
    let (m20, _) = fork2.merge_feature(
        "epoch2-feat",
        &[("c.txt", "epoch2\n", "epoch2 change")],
        "Merge pull request #20 from epoch2-feat",
    );
    store2.remove_record("alpha");

    let plan_epoch2 = plan_dry_run(&fork2_port, &pub_port, &store2, &opts)
        .await
        .unwrap();
    assert_eq!(plan_epoch2.base_release, r1_sha);
    assert_eq!(plan_epoch2.base_fork_commit, r1_sha);
    assert_eq!(plan_epoch2.fork_commit, m20);
    assert_eq!(plan_epoch2.manifest.from_fork_commit, r1_sha);
    assert_eq!(plan_epoch2.manifest.entries.len(), 1);
    assert_eq!(plan_epoch2.manifest.entries[0].pr, Some(20));
    assert!(!plan_epoch2.message.contains("alpha!1:"));
    assert!(plan_epoch2.message.contains("alpha!20:"));

    // Persisted restore via `ensure_baseline` also writes baseline B = P = R1 (not ConfirmedRelease).
    ensure_baseline(
        &fork2_port,
        &pub_port,
        &store2,
        "alpha",
        "main",
        None,
        "restore-epoch2-ahead",
    )
    .await
    .unwrap();
    let rec_ahead = store2.load_record("alpha").await.unwrap().unwrap().0;
    assert_eq!(rec_ahead.baseline.as_deref(), Some(r1_sha.as_str()));
    assert!(rec_ahead.confirmed.is_none());
}

/// Review 5859 P1 #1 (`release_back.rs:753, :972`):
/// Both committing operations (`HGL_BUILD` record write AND fork Git `refs/heads/public` push)
/// MUST be bound to the lease ownership epoch so an already-dispatched write from a displaced
/// holder cannot succeed across lease transfer — even on an empty destination.
#[cfg(feature = "integration-tests")]
#[tokio::test]
async fn fenced_inflight_record_write_and_atomic_git_push_reject_displaced_holder_on_empty_dest() {
    use super::git::ReleaseWorkspace;
    use super::store::{LeaseIdentity, record_key};
    use crate::Error;

    // Part A: Bare Git atomic epoch-fenced push (`refs/release/epoch` + `refs/heads/public`).
    // Holder 1 installs gen 1 epoch E1, pauses before pushing `refs/heads/public` (absent).
    // Holder 2 takes over and installs gen 2 epoch E2.
    // Holder 1's already-dispatched atomic push MUST fail with `Error::LeaseLost` and leave
    // `refs/heads/public` absent; Holder 1 cannot re-install gen 1 over gen 2; Holder 2 succeeds.
    let fork = GitFixture::new("git-fence-fork");
    let c0 = fork.commit_file("a.txt", "0\n", "import");
    let fork_ep = GitEndpoint::unauthenticated(fork.url());

    let ws1 = ReleaseWorkspace::new().await.unwrap();
    ws1.fetch_branch(&fork_ep, "main", "refs/remotes/fork/main")
        .await
        .unwrap();
    let ws2 = ReleaseWorkspace::new().await.unwrap();
    ws2.fetch_branch(&fork_ep, "main", "refs/remotes/fork/main")
        .await
        .unwrap();

    let id1 = LeaseIdentity {
        holder: "holder-1".into(),
        epoch: 1,
        locks: "test-locks".into(),
        claim_generation: 1,
    };
    let id2 = LeaseIdentity {
        holder: "holder-2".into(),
        epoch: 2,
        locks: "test-locks".into(),
        claim_generation: 2,
    };

    let e1 = ws1.install_fork_epoch(&fork_ep, &id1).await.unwrap();
    let e2 = ws2.install_fork_epoch(&fork_ep, &id2).await.unwrap();
    assert_ne!(e1, e2);

    // Stale Holder 1's already-dispatched atomic push on an empty `refs/heads/public` MUST fail.
    let err = ws1
        .push_ref_fenced(&fork_ep, &c0, "refs/heads/public", "", &id1, &e1)
        .await
        .unwrap_err();
    assert!(
        matches!(err, Error::LeaseLost(_)),
        "displaced atomic push must fail with Error::LeaseLost, got {err:?}"
    );
    assert!(
        fork.public_ref().is_none(),
        "displaced atomic push must leave empty refs/heads/public untouched"
    );

    // Stale Holder 1 attempting to re-install epoch 1 over epoch 2 MUST also be refused.
    let reinstall_err = ws1.install_fork_epoch(&fork_ep, &id1).await.unwrap_err();
    assert!(
        matches!(reinstall_err, Error::LeaseLost(_)),
        "stale epoch 1 install over epoch 2 must fail with Error::LeaseLost, got {reinstall_err:?}"
    );

    // Active Holder 2 succeeds cleanly with E2.
    ws2.push_ref_fenced(&fork_ep, &c0, "refs/heads/public", "", &id2, &e2)
        .await
        .unwrap();
    assert_eq!(fork.public_ref().as_deref(), Some(c0.as_str()));

    // Part B: Live JetStream `HGL_BUILD` fenced publish paused AFTER confirm/snapshot and
    // RIGHT BEFORE JetStream publish while Holder 2 takes over the lease and installs epoch 2.
    let Some(hub) = crate::live_tests::hub() else {
        return;
    };
    let bus = hgl_ai_bus::Bus::connect_url(hub.url_for_test(), None)
        .await
        .unwrap();
    bus.provision().await.unwrap();
    let store = BusReleaseStore::new(&bus);

    let l1 = store
        .acquire_release_lease("fenced-rec", "holder-1", None)
        .await
        .unwrap();
    let mut version: super::version::VersionRecord =
        serde_json::from_value(serde_json::json!({"next":"1.2.3", "tag":"v1.2.3", "landed":c0}))
            .unwrap();
    let bump_rev = store.save_version("fenced-rec", &version, 0).await.unwrap();
    l1.confirm("superseding the version").await.unwrap();
    let fence1 = l1
        .bus_fence()
        .expect("live lease must carry installed HGL_BUILD fence")
        .clone();
    let rec1 = ReleaseBackRecord::from_baseline(&c0);
    let bytes1 = serde_json::to_vec(&rec1).unwrap();
    let rec_key = record_key("fenced-rec");

    let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
    let (resume_tx, resume_rx) = tokio::sync::oneshot::channel();
    let bus_writer = hgl_ai_bus::Bus::connect_url(hub.url_for_test(), None)
        .await
        .unwrap();
    let key_writer = rec_key.clone();
    let mut entered_tx = Some(entered_tx);
    let mut resume_rx = Some(resume_rx);
    let writer_task = tokio::spawn(async move {
        bus_writer
            .release_back_build_fenced_put_with_hook(&fence1, &key_writer, &bytes1, 0, move || {
                let tx = entered_tx.take();
                let rx = resume_rx.take();
                async move {
                    if let Some(tx) = tx {
                        let _ = tx.send(());
                    }
                    if let Some(rx) = rx {
                        let _ = rx.await;
                    }
                }
            })
            .await
    });

    // Wait until Holder 1 has verified its epoch + empty destination and is poised to publish.
    entered_rx.await.unwrap();

    // Holder 2 takes over the lease -> installs epoch 2 in `HGL_BUILD/release-back-epoch.fenced-rec`
    // BEFORE `HGL_LOCKS` transfers.
    let l2 = store
        .take_over_release_lease("fenced-rec", "holder-2", "holder-1", None)
        .await
        .unwrap();

    // Resume Holder 1's in-flight publish -> JetStream MUST reject via `Nats-Expected-Last-Sequence`
    // and return `BusError::LeaseLost` while leaving `HGL_BUILD/release-back.fenced-rec` EMPTY!
    let _ = resume_tx.send(());
    let put_res = writer_task.await.unwrap();
    assert!(
        matches!(put_res, Err(hgl_ai_bus::BusError::LeaseLost { .. })),
        "in-flight fenced publish from displaced holder must fail with LeaseLost, got {put_res:?}"
    );
    assert!(
        store.load_record("fenced-rec").await.unwrap().is_none(),
        "displaced in-flight write must leave empty HGL_BUILD record absent"
    );

    // Holder 2's fenced write succeeds cleanly on the empty destination.
    version.done = true;
    version.superseded = true;
    assert!(matches!(
        store
            .save_version_fenced("fenced-rec", &version, bump_rev, &l1)
            .await,
        Err(Error::LeaseLost(_))
    ));
    let (_, unchanged) = store.load_version("fenced-rec").await.unwrap().unwrap();
    assert_eq!(unchanged, bump_rev);
    store
        .save_version_fenced("fenced-rec", &version, bump_rev, &l2)
        .await
        .unwrap();
    assert!(matches!(
        store
            .save_version_fenced("fenced-rec", &version, bump_rev, &l2)
            .await,
        Err(Error::Bus(hgl_ai_bus::BusError::Conflict { .. }))
    ));

    let rev = store
        .save_record_fenced("fenced-rec", &rec1, 0, &l2)
        .await
        .unwrap();
    assert!(rev > 0);
    assert_eq!(
        store.load_record("fenced-rec").await.unwrap().unwrap().0,
        rec1
    );

    // Holder 1's save_record_fenced is also rejected cleanly.
    let stale_err = store
        .save_record_fenced("fenced-rec", &rec1, rev, &l1)
        .await
        .unwrap_err();
    assert!(
        matches!(stale_err, Error::LeaseLost(_)),
        "stale save_record_fenced must fail with Error::LeaseLost, got {stale_err:?}"
    );

    let _ = l1.release().await;
    let _ = l2.release().await;
}

/// Review 5859 P1 #2 (`release_back.rs:1233`):
/// After a confirmed full release `P`, fast-forwarding fork `main` to `P` and running
/// `prepare_release(History::Squash)` produces a valid 1-parent squash commit `R` with parent `[P]`
/// and `Fork-Commit: P` (while `History::Full` refuses duplicate parents `[P, P]`).
/// Losing the record after publishing `R` MUST restore `ConfirmedRelease { R, P, History::Squash }`.
#[tokio::test]
#[cfg(feature = "integration-tests")]
async fn squash_after_fast_forward_to_full_release_round_trips_through_restore() {
    let fork = GitFixture::new("ff-squash-fork");
    let public = GitFixture::new("ff-squash-pub");
    let store = MemoryReleaseStore::new();
    fork.commit_file("a.txt", "0\n", "cutover");
    seed_cutover_baseline("alpha", &fork, &public, &store);

    let (m1, _) = fork.merge_feature(
        "f1",
        &[("a.txt", "1\n", "feat 1")],
        "Merge pull request #1 from f1",
    );
    let fork_port = ScriptedPort::new([("alpha", fork.url())]);
    let pub_port = ScriptedPort::new([("alpha", public.url())]);
    let id = test_identity();
    let fleet = vec!["alpha".to_string()];
    let repo_pins = BTreeMap::new();
    let opts = |history| PrepareOpts {
        repo: "alpha",
        history,
        identity: &id,
        now: fixed_time(),
        branch: "main",
        fleet_repos: &fleet,
        wrapper: "",
        wrapper_pins: &[],
        repo_pins: &repo_pins,
        known_owners: &[],
        legacy_archive: None,
    };

    // 1. Confirm a full release `P` for `m1`.
    let p_prep = prepare_release(&fork_port, &pub_port, &store, &opts(History::Full))
        .await
        .unwrap();
    let p_sha = p_prep.plan.release_commit.clone();
    assert_eq!(p_prep.plan.fork_commit, m1);
    confirm_on_public(&p_prep, &fork, &public, &store).await;

    // 2. Fast-forward fork `main` to `P` (public's full release commit is a child of `m1`).
    run_git(
        &fork.bare,
        &[
            "fetch",
            "-q",
            &public.url(),
            "+refs/heads/main:refs/heads/main",
        ],
    );
    assert_eq!(fork.head(), p_sha);

    // 3. `History::Full` refuses duplicate parents `[P, P]`.
    let full_err = prepare_release(&fork_port, &pub_port, &store, &opts(History::Full))
        .await
        .err()
        .expect("expected refusal for duplicate full parents [P, P]")
        .to_string();
    assert!(
        full_err.contains("cannot build a two-parent full release"),
        "expected refusal for duplicate full parents [P, P], got: {full_err}"
    );

    // 4. `History::Squash` emits a valid 1-parent squash commit `R` with parent `[P]` and
    //    `Fork-Commit: P` trailer!
    let r_prep = prepare_release(&fork_port, &pub_port, &store, &opts(History::Squash))
        .await
        .unwrap();
    let r_sha = r_prep.plan.release_commit.clone();
    assert_eq!(r_prep.plan.parents, vec![p_sha.clone()]);
    assert_eq!(r_prep.plan.fork_commit, p_sha);
    assert_eq!(
        r_prep.workspace.fork_commit_trailers(&r_sha).await.unwrap(),
        vec![p_sha.clone()]
    );

    // 5. Publish `R` to `public` `main` and `fork` `refs/heads/public`, then lose the record.
    confirm_on_public(&r_prep, &fork, &public, &store).await;
    store.remove_record("alpha");
    assert!(store.load_record("alpha").await.unwrap().is_none());

    // 6. `ensure_baseline` MUST succeed and restore `ConfirmedRelease { R, P, History::Squash }`!
    let restored = ensure_baseline(
        &fork_port,
        &pub_port,
        &store,
        "alpha",
        "main",
        None,
        "restore-ff-squash",
    )
    .await
    .unwrap();
    assert_eq!(restored.base_release, r_sha);
    assert_eq!(restored.base_fork_commit, p_sha);
    let rec = store.load_record("alpha").await.unwrap().unwrap().0;
    let conf = rec.confirmed.expect(
        "restored 1-parent squash with parent == Fork-Commit must rebuild ConfirmedRelease",
    );
    assert_eq!(conf.release_commit, r_sha);
    assert_eq!(conf.fork_commit, p_sha);
    assert_eq!(conf.history, History::Squash);
}

/// Review 5886 P1 (`store.rs:487`, `release_back.rs:760`) & P2 (`release_fence.rs:21`):
/// 1. Disjoint namespaces: `alpha`'s epoch (`HGL_BUILD/release-back-epoch.alpha`) and `e.alpha`'s
///    record (`HGL_BUILD/release-back.e.alpha`) coexist cleanly on live JetStream.
/// 2. Fence-before-transfer on BOTH empty destinations AND existing destinations (with expected
///    prior revision/ref):
///    - Fork `refs/release/epoch` is fenced FIRST while `HGL_LOCKS` still names the old holder;
///      old holder's Git push fails immediately.
///    - `HGL_BUILD/release-back-epoch.<repo>` is fenced SECOND while `HGL_LOCKS` STILL names
///      the old holder; old holder's in-flight `HGL_BUILD` write fails immediately.
///    - `HGL_LOCKS/release-back.<repo>` transfers LAST, so there is ZERO window where `HGL_LOCKS`
///      names the successor while the displaced holder can still commit to either destination.
#[cfg(feature = "integration-tests")]
#[tokio::test]
async fn fence_before_transfer_blocks_empty_and_existing_writes_before_lock_moves_and_disjoint_e_repo()
 {
    use super::git::ReleaseWorkspace;
    use super::store::{epoch_key, lease_key, record_key};
    use crate::Error;

    // Namespace check (pure unit check even if hub unavailable).
    assert_ne!(epoch_key("alpha"), record_key("e.alpha"));

    let Some(hub) = crate::live_tests::hub() else {
        return;
    };
    let bus = hgl_ai_bus::Bus::connect_url(hub.url_for_test(), None)
        .await
        .unwrap();
    bus.provision().await.unwrap();
    let store = BusReleaseStore::new(&bus);

    // 1. Disjoint key namespaces on live JetStream: `alpha` and `e.alpha` both run `write_baseline`
    //    and preserve their distinct schemas and baseline commits without colliding!
    let fork_a = GitFixture::new("disjoint-a-fork");
    let pub_a = GitFixture::new("disjoint-a-pub");
    let ca = fork_a.commit_file("a.txt", "alpha\n", "alpha baseline");
    pub_a.seed_from(&fork_a);

    let fork_ea = GitFixture::new("disjoint-ea-fork");
    let pub_ea = GitFixture::new("disjoint-ea-pub");
    let cea = fork_ea.commit_file("ea.txt", "e-alpha\n", "e.alpha baseline");
    pub_ea.seed_from(&fork_ea);

    let fork_port_ns = ScriptedPort::new([("alpha", fork_a.url()), ("e.alpha", fork_ea.url())]);
    let pub_port_ns = ScriptedPort::new([("alpha", pub_a.url()), ("e.alpha", pub_ea.url())]);

    let rec_a = write_baseline(
        &fork_port_ns,
        &pub_port_ns,
        &store,
        "alpha",
        "main",
        &ca,
        "h-alpha",
    )
    .await
    .unwrap();
    let rec_ea = write_baseline(
        &fork_port_ns,
        &pub_port_ns,
        &store,
        "e.alpha",
        "main",
        &cea,
        "h-e-alpha",
    )
    .await
    .unwrap();
    assert_eq!(rec_a.baseline.as_deref(), Some(ca.as_str()));
    assert_eq!(rec_ea.baseline.as_deref(), Some(cea.as_str()));
    assert_eq!(store.load_record("alpha").await.unwrap().unwrap().0, rec_a);
    assert_eq!(
        store.load_record("e.alpha").await.unwrap().unwrap().0,
        rec_ea
    );

    // 2. Fence-before-transfer on EMPTY destinations (`fbt-empty`):
    //    Inspect `HGL_LOCKS`, fork Git push, and `HGL_BUILD` write at BOTH intermediate hooks
    //    (`after_fork_fence` and `after_build_fence`) BEFORE `HGL_LOCKS` transfers.
    let fork_empty = GitFixture::new("fbt-empty-fork");
    let c0_empty = fork_empty.commit_file("x.txt", "0\n", "init");
    let fork_empty_ep = GitEndpoint::unauthenticated(fork_empty.url());

    let l1_empty = store
        .acquire_release_lease("fbt-empty", "holder-1", Some(&fork_empty_ep))
        .await
        .unwrap();
    let id1_empty = l1_empty.identity().unwrap();
    let e1_empty = l1_empty.fork_epoch().expect("fork epoch pre-installed");
    let fence1_empty = l1_empty.bus_fence().unwrap().clone();
    let ws1_empty = ReleaseWorkspace::new().await.unwrap();
    ws1_empty
        .fetch_branch(&fork_empty_ep, "main", "refs/remotes/fork/main")
        .await
        .unwrap();

    let (fork_hook_tx, fork_hook_rx) = tokio::sync::oneshot::channel();
    let (fork_go_tx, fork_go_rx) = tokio::sync::oneshot::channel();
    let (build_hook_tx, build_hook_rx) = tokio::sync::oneshot::channel();
    let (build_go_tx, build_go_rx) = tokio::sync::oneshot::channel();

    let bus_takeover = hgl_ai_bus::Bus::connect_url(hub.url_for_test(), None)
        .await
        .unwrap();
    let ep_takeover = fork_empty_ep.clone();
    let mut fork_hook_tx = Some(fork_hook_tx);
    let mut fork_go_rx = Some(fork_go_rx);
    let mut build_hook_tx = Some(build_hook_tx);
    let mut build_go_rx = Some(build_go_rx);
    let takeover_task = tokio::spawn(async move {
        let store2 = BusReleaseStore::new(&bus_takeover);
        store2
            .take_over_release_lease_with_hooks(
                "fbt-empty",
                "holder-2",
                "holder-1",
                Some(&ep_takeover),
                move || {
                    let tx = fork_hook_tx.take();
                    let rx = fork_go_rx.take();
                    async move {
                        if let Some(tx) = tx {
                            let _ = tx.send(());
                        }
                        if let Some(rx) = rx {
                            let _ = rx.await;
                        }
                    }
                },
                move || {
                    let tx = build_hook_tx.take();
                    let rx = build_go_rx.take();
                    async move {
                        if let Some(tx) = tx {
                            let _ = tx.send(());
                        }
                        if let Some(rx) = rx {
                            let _ = rx.await;
                        }
                    }
                },
            )
            .await
    });

    // Pause 1: right AFTER fork epoch fenced, BEFORE `HGL_BUILD` fenced and BEFORE `HGL_LOCKS` transferred.
    fork_hook_rx.await.unwrap();
    assert_eq!(
        bus.lock_get(&lease_key("fbt-empty"))
            .await
            .unwrap()
            .unwrap()
            .holder,
        "holder-1",
        "HGL_LOCKS must still name holder-1 before ownership transfer commits"
    );
    let git_err = ws1_empty
        .push_ref_fenced(
            &fork_empty_ep,
            &c0_empty,
            "refs/heads/public",
            "",
            &id1_empty,
            &e1_empty,
        )
        .await
        .unwrap_err();
    assert!(
        matches!(git_err, Error::LeaseLost(_)),
        "old holder's empty-dest Git push must already be fenced before HGL_LOCKS moves: {git_err:?}"
    );
    assert!(fork_empty.public_ref().is_none());

    // Advance to Pause 2: right AFTER `HGL_BUILD` epoch fenced, STILL BEFORE `HGL_LOCKS` transferred.
    let _ = fork_go_tx.send(());
    build_hook_rx.await.unwrap();
    assert_eq!(
        bus.lock_get(&lease_key("fbt-empty"))
            .await
            .unwrap()
            .unwrap()
            .holder,
        "holder-1",
        "HGL_LOCKS must STILL name holder-1 until BOTH destinations are fenced"
    );
    let rec_empty = ReleaseBackRecord::from_baseline(&c0_empty);
    let bytes_empty = serde_json::to_vec(&rec_empty).unwrap();
    let rec_err = bus
        .release_back_build_fenced_put(&fence1_empty, &record_key("fbt-empty"), &bytes_empty, 0)
        .await
        .unwrap_err();
    assert!(
        matches!(rec_err, hgl_ai_bus::BusError::LeaseLost { .. }),
        "old holder's empty-dest HGL_BUILD write must already be fenced before HGL_LOCKS moves: {rec_err:?}"
    );
    assert!(store.load_record("fbt-empty").await.unwrap().is_none());

    // Complete Step 3: `HGL_LOCKS` transfers to holder-2.
    let _ = build_go_tx.send(());
    let l2_empty = takeover_task.await.unwrap().unwrap();
    assert_eq!(
        bus.lock_get(&lease_key("fbt-empty"))
            .await
            .unwrap()
            .unwrap()
            .holder,
        "holder-2"
    );
    // Holder 2 commits cleanly to both empty destinations.
    store
        .save_record_fenced("fbt-empty", &rec_empty, 0, &l2_empty)
        .await
        .unwrap();
    let e2_empty = l2_empty.fork_epoch().unwrap();
    ws1_empty
        .push_ref_fenced(
            &fork_empty_ep,
            &c0_empty,
            "refs/heads/public",
            "",
            &l2_empty.identity().unwrap(),
            &e2_empty,
        )
        .await
        .unwrap();
    assert_eq!(fork_empty.public_ref().as_deref(), Some(c0_empty.as_str()));
    let _ = l1_empty.release().await;
    let _ = l2_empty.release().await;

    // 3. Fence-before-transfer on EXISTING destinations (`fbt-existing`) with matching expected
    //    revision (`rev1`) and expected ref (`c0`): paused in-flight `HGL_BUILD` update AND
    //    bare-Git ref move from holder-1 MUST BOTH fail with `LeaseLost`, preserving `c0`/`rev1`!
    let fork_ex = GitFixture::new("fbt-existing-fork");
    let c0_ex = fork_ex.commit_file("y.txt", "0\n", "v0");
    let c1_ex = fork_ex.commit_file("y.txt", "1\n", "v1");
    let fork_ex_ep = GitEndpoint::unauthenticated(fork_ex.url());

    let l1_ex = store
        .acquire_release_lease("fbt-existing", "holder-1", Some(&fork_ex_ep))
        .await
        .unwrap();
    let rec0 = ReleaseBackRecord::from_baseline(&c0_ex);
    let rev1 = store
        .save_record_fenced("fbt-existing", &rec0, 0, &l1_ex)
        .await
        .unwrap();
    let ws_ex = ReleaseWorkspace::new().await.unwrap();
    ws_ex
        .fetch_branch(&fork_ex_ep, "main", "refs/remotes/fork/main")
        .await
        .unwrap();
    let e1_ex_initial = l1_ex.fork_epoch().unwrap();
    let id1_ex = l1_ex.identity().unwrap();
    let e1_ex_after_c0 = ws_ex
        .push_ref_fenced(
            &fork_ex_ep,
            &c0_ex,
            "refs/heads/public",
            "",
            &id1_ex,
            &e1_ex_initial,
        )
        .await
        .unwrap();
    l1_ex.set_fork_epoch(e1_ex_after_c0.clone());
    assert_eq!(fork_ex.public_ref().as_deref(), Some(c0_ex.as_str()));

    // Pause Holder 1's in-flight update targeting EXISTING `rev1` (`c0 -> c1`).
    let rec1 = ReleaseBackRecord::from_baseline(&c1_ex);
    let bytes_rec1 = serde_json::to_vec(&rec1).unwrap();
    let fence1_ex = l1_ex.bus_fence().unwrap().clone();
    let (ex_entered_tx, ex_entered_rx) = tokio::sync::oneshot::channel();
    let (ex_resume_tx, ex_resume_rx) = tokio::sync::oneshot::channel();
    let bus_ex_writer = hgl_ai_bus::Bus::connect_url(hub.url_for_test(), None)
        .await
        .unwrap();
    let mut ex_entered_tx = Some(ex_entered_tx);
    let mut ex_resume_rx = Some(ex_resume_rx);
    let ex_writer_task = tokio::spawn(async move {
        bus_ex_writer
            .release_back_build_fenced_put_with_hook(
                &fence1_ex,
                &record_key("fbt-existing"),
                &bytes_rec1,
                rev1,
                move || {
                    let tx = ex_entered_tx.take();
                    let rx = ex_resume_rx.take();
                    async move {
                        if let Some(tx) = tx {
                            let _ = tx.send(());
                        }
                        if let Some(rx) = rx {
                            let _ = rx.await;
                        }
                    }
                },
            )
            .await
    });
    ex_entered_rx.await.unwrap();

    // Holder 2 takes over with `Some(&fork_ex_ep)` -> fences fork Git AND `HGL_BUILD` BEFORE
    // `HGL_LOCKS` transfers.
    let l2_ex = store
        .take_over_release_lease("fbt-existing", "holder-2", "holder-1", Some(&fork_ex_ep))
        .await
        .unwrap();

    // Resume Holder 1's in-flight existing-record CAS AND run Holder 1's existing-ref Git push:
    // BOTH MUST fail with `LeaseLost`, leaving BOTH destinations at `c0` / `rev1`!
    let _ = ex_resume_tx.send(());
    let ex_put_res = ex_writer_task.await.unwrap();
    assert!(
        matches!(ex_put_res, Err(hgl_ai_bus::BusError::LeaseLost { .. })),
        "displaced existing-record CAS must fail with LeaseLost, got {ex_put_res:?}"
    );
    let (loaded_rec, loaded_rev) = store.load_record("fbt-existing").await.unwrap().unwrap();
    assert_eq!(loaded_rec, rec0);
    assert_eq!(loaded_rev, rev1);

    let ex_git_err = ws_ex
        .push_ref_fenced(
            &fork_ex_ep,
            &c1_ex,
            "refs/heads/public",
            &c0_ex,
            &id1_ex,
            &e1_ex_after_c0,
        )
        .await
        .unwrap_err();
    assert!(
        matches!(ex_git_err, Error::LeaseLost(_)),
        "displaced existing-ref Git push must fail with LeaseLost, got {ex_git_err:?}"
    );
    assert_eq!(fork_ex.public_ref().as_deref(), Some(c0_ex.as_str()));

    // Holder 2 updates BOTH existing destinations cleanly to `c1`.
    let rev2 = store
        .save_record_fenced("fbt-existing", &rec1, rev1, &l2_ex)
        .await
        .unwrap();
    assert!(rev2 > rev1);
    let e2_ex = l2_ex.fork_epoch().unwrap();
    ws_ex
        .push_ref_fenced(
            &fork_ex_ep,
            &c1_ex,
            "refs/heads/public",
            &c0_ex,
            &l2_ex.identity().unwrap(),
            &e2_ex,
        )
        .await
        .unwrap();
    assert_eq!(fork_ex.public_ref().as_deref(), Some(c1_ex.as_str()));
    assert_eq!(
        store.load_record("fbt-existing").await.unwrap().unwrap().0,
        rec1
    );

    let _ = l1_ex.release().await;
    let _ = l2_ex.release().await;
}

/// Review 5925 P1 #1 (`store.rs:626`, `git.rs:492`):
/// A transition claim that expires while its first fork-epoch push is pending MUST NOT retry
/// against or overwrite a successor claimant's epoch; the winner's record write and public-ref
/// update MUST both succeed.
///
/// The expiry is scripted, not waited out: the test removes the paused claimant's claim with
/// the recovery snapshot API (`Bus::lock_snapshot` + `LockSnapshot::release_unchanged`), which
/// stands in for the bucket TTL and leaves exactly the state an expiry does (the key gone, the
/// holder's next refresh `LeaseLost`, a successor's claim a later generation). The hub keeps its
/// default `locks_max_age`, so no lease can expire under scheduler load (hgl-ai#945).
#[cfg(feature = "integration-tests")]
#[tokio::test]
async fn expired_claim_fork_push_cannot_overwrite_successor_epoch_after_ttl() {
    use super::git::ReleaseWorkspace;
    use super::store::lease_key;
    use crate::Error;

    // 1. Pure-Git claim-generation guard: even if `confirm_claim` succeeds, an older
    //    `claim_generation` MUST refuse to overwrite a successor's `claim_generation`.
    let fork_git = GitFixture::new("claim-gen-git");
    fork_git.commit_file("a.txt", "0\n", "init");
    let fork_git_ep = GitEndpoint::unauthenticated(fork_git.url());
    let ws = ReleaseWorkspace::new().await.unwrap();
    let (winner_sha, _) = ws
        .advance_fork_epoch(&fork_git_ep, "winner", "locks-1", 5, 1, || async { Ok(()) })
        .await
        .unwrap();
    let stale_err = ws
        .advance_fork_epoch(&fork_git_ep, "stale", "locks-1", 4, 1, || async { Ok(()) })
        .await
        .unwrap_err();
    assert!(
        matches!(stale_err, Error::LeaseLost(_)),
        "older claim_generation must fail with Error::LeaseLost, got {stale_err:?}"
    );
    let (cur_sha, _) = ws.read_fork_epoch(&fork_git_ep).await.unwrap().unwrap();
    assert_eq!(
        cur_sha, winner_sha,
        "stale claim must leave winner's fork epoch untouched"
    );

    // 2. Live JetStream: pause Claimant 1's first fork-epoch push, expire its transition claim
    //    deterministically (delete it at its revision, the state a TTL expiry leaves behind),
    //    let Claimant 2 complete takeover on the same fork endpoint, then resume Claimant 1.
    //    Claimant 1 MUST fail with `Error::LeaseLost` without overwriting Claimant 2's fork
    //    epoch, and BOTH Claimant 2's record write AND public-ref push succeed!
    let Some(hub) = crate::live_tests::hub() else {
        return;
    };
    let bus = hgl_ai_bus::Bus::connect_url(hub.url_for_test(), None)
        .await
        .unwrap();
    bus.provision().await.unwrap();
    let store = BusReleaseStore::new(&bus);

    let fork = GitFixture::new("claim-ttl-fork");
    let c0 = fork.commit_file("x.txt", "0\n", "init");
    let fork_ep = GitEndpoint::unauthenticated(fork.url());

    let l0 = store
        .acquire_release_lease("claim-ttl", "holder-0", Some(&fork_ep))
        .await
        .unwrap();

    let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
    let (resume_tx, resume_rx) = tokio::sync::oneshot::channel();
    let bus_c1 = hgl_ai_bus::Bus::connect_url(hub.url_for_test(), None)
        .await
        .unwrap();
    let ep_c1 = fork_ep.clone();
    let mut entered_tx = Some(entered_tx);
    let mut resume_rx = Some(resume_rx);
    let c1_task = tokio::spawn(async move {
        let store1 = BusReleaseStore::new(&bus_c1);
        store1
            .take_over_release_lease_with_push_hook(
                "claim-ttl",
                "claimant-1",
                "holder-0",
                Some(&ep_c1),
                move || {
                    let tx = entered_tx.take();
                    let rx = resume_rx.take();
                    async move {
                        if let Some(tx) = tx {
                            let _ = tx.send(());
                        }
                        if let Some(rx) = rx {
                            let _ = rx.await;
                        }
                    }
                },
            )
            .await
    });

    // Wait until Claimant 1 has acquired the transition claim and is paused right before its
    // first fork-epoch Git push, then remove the claim the way a TTL expiry would: the key
    // gone at the revision Claimant 1 last refreshed, so its next refresh fails `LeaseLost`.
    entered_rx.await.unwrap();
    let claim_snapshot = bus
        .lock_snapshot(&super::store::claim_key("claim-ttl"))
        .await
        .unwrap()
        .expect("claimant-1 holds the transition claim while paused");
    assert!(
        claim_snapshot.release_unchanged().await.unwrap(),
        "the paused transition claim must still be claimant-1's"
    );

    // Claimant 2 acquires the expired transition claim and completes takeover cleanly.
    let l2 = store
        .take_over_release_lease("claim-ttl", "claimant-2", "holder-0", Some(&fork_ep))
        .await
        .unwrap();
    let l2_fork_epoch = l2
        .fork_epoch()
        .expect("winner holds pre-installed fork epoch");

    // Resume Claimant 1's paused push: its original CAS fails, and it MUST NOT retry against
    // Claimant 2's newer claim generation!
    let _ = resume_tx.send(());
    let c1_err = c1_task
        .await
        .unwrap()
        .err()
        .expect("expired claimant-1 takeover must fail");
    assert!(
        matches!(c1_err, Error::LeaseLost(_)),
        "expired claimant-1 must fail with Error::LeaseLost, got {c1_err:?}"
    );

    // `HGL_LOCKS`, `HGL_BUILD`, AND fork `refs/release/epoch` STILL name Claimant 2!
    assert_eq!(
        bus.lock_get(&lease_key("claim-ttl"))
            .await
            .unwrap()
            .unwrap()
            .holder,
        "claimant-2"
    );
    let (cur_fork_sha, _) = ws.read_fork_epoch(&fork_ep).await.unwrap().unwrap();
    assert_eq!(
        cur_fork_sha, l2_fork_epoch,
        "expired claimant-1 must NOT overwrite claimant-2's fork epoch"
    );

    // BOTH Claimant 2's fenced record write AND Claimant 2's fenced public-ref push SUCCEED!
    let rec = ReleaseBackRecord::from_baseline(&c0);
    store
        .save_record_fenced("claim-ttl", &rec, 0, &l2)
        .await
        .unwrap();
    let ws2 = ReleaseWorkspace::new().await.unwrap();
    ws2.fetch_branch(&fork_ep, "main", "refs/remotes/fork/main")
        .await
        .unwrap();
    ws2.push_ref_fenced(
        &fork_ep,
        &c0,
        "refs/heads/public",
        "",
        &l2.identity().unwrap(),
        &l2_fork_epoch,
    )
    .await
    .unwrap();
    assert_eq!(fork.public_ref().as_deref(), Some(c0.as_str()));

    let _ = l0.release().await;
    let _ = l2.release().await;
}

/// Review 5925 P1 #2 (`store.rs:653`):
/// Once a repository has a fork-bound lease, EVERY successor (`take_over_release_lease` AND
/// subsequent `acquire_release_lease` even after release/expiry) MUST pass the bound fork
/// endpoint; `None` or a different fork endpoint is rejected BEFORE mutating `HGL_BUILD` or
/// `HGL_LOCKS`.
#[cfg(feature = "integration-tests")]
#[tokio::test]
async fn fork_bound_lease_rejects_none_or_wrong_fork_across_takeover_and_expiry() {
    use super::git::ReleaseWorkspace;
    use super::store::lease_key;

    let fork = GitFixture::new("bound-fork-primary");
    let other_fork = GitFixture::new("bound-fork-other");
    let c0 = fork.commit_file("a.txt", "0\n", "init");
    let c1 = fork.commit_file("a.txt", "1\n", "v1");
    other_fork.commit_file("b.txt", "0\n", "other");
    let fork_ep = GitEndpoint::unauthenticated(fork.url());
    let other_ep = GitEndpoint::unauthenticated(other_fork.url());

    // 1. In-memory store enforces identical fork binding preservation.
    let mem = MemoryReleaseStore::new();
    let m1 = mem
        .acquire_release_lease("bound-mem", "h1", Some(&fork_ep))
        .await
        .unwrap();
    let err = mem
        .take_over_release_lease("bound-mem", "h2", "h1", None)
        .await
        .err()
        .expect("None takeover of fork-bound memory lease must fail")
        .to_string();
    assert!(err.contains("is bound to a fork endpoint"), "{err}");
    let err = mem
        .take_over_release_lease("bound-mem", "h2", "h1", Some(&other_ep))
        .await
        .err()
        .expect("wrong-fork takeover of fork-bound memory lease must fail")
        .to_string();
    assert!(err.contains("is bound to a fork endpoint"), "{err}");
    m1.release().await.unwrap();
    let err = mem
        .acquire_release_lease("bound-mem", "h2", None)
        .await
        .err()
        .expect("None acquire after fork-bound memory lease must fail")
        .to_string();
    assert!(err.contains("is bound to a fork endpoint"), "{err}");
    let m2 = mem
        .acquire_release_lease("bound-mem", "h2", Some(&fork_ep))
        .await
        .unwrap();
    m2.release().await.unwrap();

    // 2. Live JetStream + bare Git fork binding enforcement across takeover and release.
    let Some(hub) = crate::live_tests::hub() else {
        return;
    };
    let bus = hgl_ai_bus::Bus::connect_url(hub.url_for_test(), None)
        .await
        .unwrap();
    bus.provision().await.unwrap();
    let store = BusReleaseStore::new(&bus);

    let l1 = store
        .acquire_release_lease("fork-bound", "holder-1", Some(&fork_ep))
        .await
        .unwrap();
    let e1 = l1.fork_epoch().unwrap();
    let id1 = l1.identity().unwrap();

    // `None` takeover MUST fail BEFORE mutating `HGL_BUILD` or `HGL_LOCKS`!
    let none_err = store
        .take_over_release_lease("fork-bound", "holder-2", "holder-1", None)
        .await
        .err()
        .expect("takeover with None on fork-bound lease must be refused")
        .to_string();
    assert!(
        none_err.contains("is bound to a fork endpoint"),
        "{none_err}"
    );
    assert_eq!(
        bus.lock_get(&lease_key("fork-bound"))
            .await
            .unwrap()
            .unwrap()
            .holder,
        "holder-1",
        "refused None takeover must leave HGL_LOCKS untouched"
    );

    // Wrong-fork takeover MUST also fail BEFORE mutating `HGL_BUILD` or `HGL_LOCKS`!
    let wrong_err = store
        .take_over_release_lease("fork-bound", "holder-2", "holder-1", Some(&other_ep))
        .await
        .err()
        .expect("takeover with different fork endpoint must be refused")
        .to_string();
    assert!(
        wrong_err.contains("is bound to a fork endpoint"),
        "{wrong_err}"
    );
    assert_eq!(
        bus.lock_get(&lease_key("fork-bound"))
            .await
            .unwrap()
            .unwrap()
            .holder,
        "holder-1"
    );

    // Because both bad takeovers were refused before touching any epoch, Holder 1 still cleanly
    // commits its initial record + public ref.
    let rec0 = ReleaseBackRecord::from_baseline(&c0);
    let rev1 = store
        .save_record_fenced("fork-bound", &rec0, 0, &l1)
        .await
        .unwrap();
    let ws = ReleaseWorkspace::new().await.unwrap();
    ws.fetch_branch(&fork_ep, "main", "refs/remotes/fork/main")
        .await
        .unwrap();
    let e1_after = ws
        .push_ref_fenced(&fork_ep, &c0, "refs/heads/public", "", &id1, &e1)
        .await
        .unwrap();
    assert_eq!(fork.public_ref().as_deref(), Some(c0.as_str()));

    // Takeover WITH the bound fork endpoint succeeds and fences Holder 1 on BOTH `HGL_BUILD`
    // and existing fork `refs/heads/public`!
    let l2 = store
        .take_over_release_lease("fork-bound", "holder-2", "holder-1", Some(&fork_ep))
        .await
        .unwrap();
    let rec1 = ReleaseBackRecord::from_baseline(&c1);
    assert!(matches!(
        store
            .save_record_fenced("fork-bound", &rec1, rev1, &l1)
            .await,
        Err(crate::Error::LeaseLost(_))
    ));
    assert!(matches!(
        ws.push_ref_fenced(&fork_ep, &c1, "refs/heads/public", &c0, &id1, &e1_after)
            .await,
        Err(crate::Error::LeaseLost(_))
    ));
    assert_eq!(fork.public_ref().as_deref(), Some(c0.as_str()));

    // Release l2 (`HGL_LOCKS` is now free): acquiring with `None` or wrong fork MUST STILL fail!
    l2.release().await.unwrap();
    let _ = l1.release().await;
    let reacquire_none = store
        .acquire_release_lease("fork-bound", "holder-3", None)
        .await
        .err()
        .expect("re-acquire with None after fork-bound lease must be refused")
        .to_string();
    assert!(
        reacquire_none.contains("is bound to a fork endpoint"),
        "{reacquire_none}"
    );
    let reacquire_wrong = store
        .acquire_release_lease("fork-bound", "holder-3", Some(&other_ep))
        .await
        .err()
        .expect("re-acquire with wrong fork must be refused")
        .to_string();
    assert!(
        reacquire_wrong.contains("is bound to a fork endpoint"),
        "{reacquire_wrong}"
    );
    assert!(
        bus.lock_get(&lease_key("fork-bound"))
            .await
            .unwrap()
            .is_none(),
        "refused re-acquire must leave HGL_LOCKS empty"
    );

    // Re-acquire WITH the bound fork succeeds cleanly.
    let l3 = store
        .acquire_release_lease("fork-bound", "holder-3", Some(&fork_ep))
        .await
        .unwrap();
    l3.release().await.unwrap();
}

/// Review 5955 P1 #1 (`store.rs:658`), P1 #2 (`store.rs:675`, `release_fence.rs:219`), and
/// P2 (`git.rs:539-542`, `release_fence.rs:168-196`):
/// 1. Transport-specific repository identity: distinct bare repos `Alpha.git`, `alpha.git`, and
///    `alpha` produce distinct fork bindings; a successor passing `alpha.git` against a lease
///    bound to `Alpha.git` is refused without mutating either fork or `HGL_BUILD` / `HGL_LOCKS`.
///    HTTPS paths also preserve case and `.git` while host/default-port fold per RFC 3986.
/// 2. Credential-free durable bindings & diagnostics: URLs with embedded credentials/userinfo,
///    query parameters, or fragments are rejected before acquisition/takeover, and neither
///    secrets nor raw URLs leak into errors or `HGL_BUILD/release-back-epoch.<repo>`.
/// 3. Post-snapshot claim revalidation across `HGL_LOCKS` bucket recreation: deleting and
///    recreating `HGL_LOCKS` between pre-check and destination snapshot (with a successor
///    taking ownership in the new bucket) causes BOTH `advance_fork_epoch` AND
///    `Bus::release_back_epoch_advance` to fail with `LeaseLost` before dispatching their
///    conditional writes, leaving the successor's fork ref and hub epoch untouched.
#[cfg(feature = "integration-tests")]
#[tokio::test]
async fn fork_identity_preserves_case_rejects_credentials_and_revalidates_claim_across_bucket_recreation()
 {
    use super::canonical_fork_identity;
    use super::git::ReleaseWorkspace;
    use super::store::{claim_key, lease_key};
    use crate::Error;

    // 1. Transport-specific repository identity (local case, `.git`, trailing space, symlink+`..`,
    //    SSH absolute vs home-relative roots, `@` in SSH path, and HTTPS).
    let dir = tempfile::tempdir().unwrap();
    // Probe whether the host filesystem is case-sensitive (Linux ext4 vs macOS APFS).
    std::fs::write(dir.path().join("CaseProbe"), b"1").unwrap();
    let fs_is_case_sensitive = !dir.path().join("caseprobe").exists();

    let upper_git = dir.path().join("Alpha.git");
    let lower_git = dir.path().join("alpha.git");
    let lower_plain = dir.path().join("alpha");
    let trailing_space = dir.path().join("alpha ");
    run_git(
        dir.path(),
        &["init", "--bare", "-q", upper_git.to_str().unwrap()],
    );
    if fs_is_case_sensitive {
        run_git(
            dir.path(),
            &["init", "--bare", "-q", lower_git.to_str().unwrap()],
        );
    }
    run_git(
        dir.path(),
        &["init", "--bare", "-q", lower_plain.to_str().unwrap()],
    );
    run_git(
        dir.path(),
        &["init", "--bare", "-q", trailing_space.to_str().unwrap()],
    );

    let id_upper = canonical_fork_identity(upper_git.to_str().unwrap()).unwrap();
    let id_plain = canonical_fork_identity(lower_plain.to_str().unwrap()).unwrap();
    let id_space = canonical_fork_identity(trailing_space.to_str().unwrap()).unwrap();
    let id_upper_file_url =
        canonical_fork_identity(&format!("file://{}", upper_git.display())).unwrap();
    assert_eq!(id_upper, id_upper_file_url);
    assert_ne!(
        id_upper, id_plain,
        "Alpha.git and alpha must have distinct identities on every platform"
    );
    assert_ne!(
        id_plain, id_space,
        "significant trailing space in local path must not be trimmed"
    );
    if fs_is_case_sensitive {
        let id_lower = canonical_fork_identity(lower_git.to_str().unwrap()).unwrap();
        assert_ne!(
            id_upper, id_lower,
            "Alpha.git and alpha.git must have distinct identities on case-sensitive filesystems"
        );
        assert_ne!(
            id_lower, id_plain,
            "alpha.git and alpha must have distinct identities"
        );
    }

    // Review 5985 P1 #2: symlink followed by `..` in local paths vs `file://` URLs.
    #[cfg(unix)]
    {
        let real_parent = dir.path().join("real_parent");
        let real_target = real_parent.join("target_dir");
        let real_repo = real_parent.join("sym.git");
        let sub_dir = dir.path().join("sub_dir");
        let sub_repo = sub_dir.join("sym.git");
        std::fs::create_dir_all(&real_target).unwrap();
        std::fs::create_dir_all(&sub_dir).unwrap();
        run_git(
            dir.path(),
            &["init", "--bare", "-q", real_repo.to_str().unwrap()],
        );
        run_git(
            dir.path(),
            &["init", "--bare", "-q", sub_repo.to_str().unwrap()],
        );
        let symlink = sub_dir.join("link");
        std::os::unix::fs::symlink(&real_target, &symlink).unwrap();

        let via_symlink_path = symlink.join("../sym.git");
        // Plain local path uses POSIX realpath -> resolves to `real_parent/sym.git` (matching Git).
        let id_via_symlink = canonical_fork_identity(via_symlink_path.to_str().unwrap()).unwrap();
        let id_real_repo = canonical_fork_identity(real_repo.to_str().unwrap()).unwrap();
        let id_sub_repo = canonical_fork_identity(sub_repo.to_str().unwrap()).unwrap();
        assert_eq!(id_via_symlink, id_real_repo);
        assert_ne!(id_via_symlink, id_sub_repo);

        // `file://` URL with dot segments MUST be rejected before `Url::parse` can lexically collapse them!
        let file_url_dot = format!("file://{}", via_symlink_path.display());
        assert!(
            canonical_fork_identity(&file_url_dot).is_err(),
            "file:// URL containing dot segments must be rejected: {file_url_dot}"
        );

        // Review 6024 P1 #2: POSIX `file://` URLs with literal or encoded backslashes MUST NOT
        // alias nested directories (where `url` treats `\` as `/` while Git treats `\` literally).
        let bs_repo = dir.path().join(r"a\b.git");
        let nested_dir = dir.path().join("a");
        let nested_repo = nested_dir.join("b.git");
        std::fs::create_dir_all(&nested_dir).unwrap();
        run_git(
            dir.path(),
            &["init", "--bare", "-q", bs_repo.to_str().unwrap()],
        );
        run_git(
            dir.path(),
            &["init", "--bare", "-q", nested_repo.to_str().unwrap()],
        );
        let id_bs_plain = canonical_fork_identity(bs_repo.to_str().unwrap()).unwrap();
        let id_nested_plain = canonical_fork_identity(nested_repo.to_str().unwrap()).unwrap();
        assert_ne!(
            id_bs_plain, id_nested_plain,
            "plain POSIX path with literal backslash must not alias nested directory"
        );
        hgl_ai_bus::validate_fork_binding(&id_bs_plain).unwrap();
        assert!(
            canonical_fork_identity(&format!("file://{}", bs_repo.display())).is_err(),
            "file:// URL containing raw backslash must be rejected"
        );
        assert!(
            canonical_fork_identity(&format!("FILE://{}", bs_repo.display())).is_err(),
            "FILE:// URL containing raw backslash must be rejected"
        );
        assert!(
            canonical_fork_identity(&format!("file://{}/a%5cb.git", dir.path().display())).is_err(),
            "file:// URL containing %5c must be rejected"
        );
        assert!(
            canonical_fork_identity(&format!("file://{}/a%5Cb.git", dir.path().display())).is_err(),
            "file:// URL containing %5C must be rejected"
        );
        assert!(
            canonical_fork_identity(&format!("file://{}/a%2fb.git", dir.path().display())).is_err(),
            "file:// URL containing %2f must be rejected"
        );
        assert!(
            canonical_fork_identity(&format!("file://{}/a%00b.git", dir.path().display())).is_err(),
            "file:// URL containing %00 must be rejected"
        );
    }

    // Review 5985 P1 #1 + Review 6024 P1 #1: SSH absolute (`host:/project/repo`) vs home-relative
    // (`host:project/repo`), tilde equivalence matching Git `connect.c`, percent-encoding rejection
    // in `ssh://`/`git://`, and legal `@` in SSH paths.
    let ssh_rel = canonical_fork_identity("forge.example.invalid:project/repo.git").unwrap();
    let ssh_abs = canonical_fork_identity("forge.example.invalid:/project/repo.git").unwrap();
    let ssh_url = canonical_fork_identity("ssh://forge.example.invalid/project/repo.git").unwrap();
    assert_ne!(
        ssh_rel, ssh_abs,
        "home-relative host:project/repo must not alias absolute host:/project/repo"
    );
    assert_eq!(ssh_abs, ssh_url);

    // Git `connect.c` strips leading `/` before `~` on both `ssh://` and scp, and `~/` aliases `$HOME`.
    let ssh_tilde_user =
        canonical_fork_identity("ssh://forge.example.invalid/~alice/repo.git").unwrap();
    let scp_tilde_user = canonical_fork_identity("forge.example.invalid:~alice/repo.git").unwrap();
    let scp_slash_tilde_user =
        canonical_fork_identity("forge.example.invalid:/~alice/repo.git").unwrap();
    assert_eq!(
        ssh_tilde_user,
        "ssh-rel://forge.example.invalid/~alice/repo.git"
    );
    assert_eq!(ssh_tilde_user, scp_tilde_user);
    assert_eq!(ssh_tilde_user, scp_slash_tilde_user);

    let ssh_home_rel =
        canonical_fork_identity("ssh://forge.example.invalid/~/project/repo.git").unwrap();
    let scp_home_rel = canonical_fork_identity("forge.example.invalid:~/project/repo.git").unwrap();
    let scp_slash_home_rel =
        canonical_fork_identity("forge.example.invalid:/~/project/repo.git").unwrap();
    assert_eq!(ssh_home_rel, ssh_rel);
    assert_eq!(scp_home_rel, ssh_rel);
    assert_eq!(scp_slash_home_rel, ssh_rel);

    // `$HOME/~alice/repo.git` (`~/~alice/...`) must NOT alias `~alice/repo.git`.
    let ssh_home_nested_tilde =
        canonical_fork_identity("ssh://forge.example.invalid/~/~alice/repo.git").unwrap();
    let scp_home_nested_tilde =
        canonical_fork_identity("forge.example.invalid:~/~alice/repo.git").unwrap();
    let scp_slash_home_nested_tilde =
        canonical_fork_identity("forge.example.invalid:/~/~alice/repo.git").unwrap();
    assert_eq!(ssh_home_nested_tilde, scp_home_nested_tilde);
    assert_eq!(ssh_home_nested_tilde, scp_slash_home_nested_tilde);
    assert_ne!(ssh_home_nested_tilde, ssh_tilde_user);

    // Bare tilde / bare `~user` paths without a repository are rejected.
    for bare_tilde in [
        "ssh://forge.example.invalid/~",
        "ssh://forge.example.invalid/~/",
        "forge.example.invalid:~",
        "forge.example.invalid:~/",
        "forge.example.invalid:/~",
        "forge.example.invalid:/~/",
        "ssh://forge.example.invalid/~alice",
        "ssh://forge.example.invalid/~alice/",
        "forge.example.invalid:~alice",
        "forge.example.invalid:/~alice",
    ] {
        assert!(
            canonical_fork_identity(bare_tilde).is_err(),
            "bare tilde SSH path must be rejected: {bare_tilde}"
        );
    }

    // Percent-encoded `ssh://` and `git://` URLs (in authority OR path) are rejected so
    // Git's whole-URL `url_decode` cannot collide with plain hosts, literal scp paths, or `%7e`.
    for pct_url in [
        "ssh://%66orge.example.invalid/repo.git",
        "ssh://forge.example.%69nvalid/org/repo.git",
        "git://%66orge.example.invalid/repo.git",
        "ssh://forge.example.invalid/dir%20a/repo.git",
        "ssh://forge.example.invalid/%7ealice/repo.git",
        "ssh://forge.example.invalid/%7E/repo.git",
        "git://forge.example.invalid/dir%20a/repo.git",
    ] {
        assert!(
            canonical_fork_identity(pct_url).is_err(),
            "percent-encoded ssh/git URL must be rejected: {pct_url}"
        );
    }

    // Review 6059 Residual 2: Git's `connect.c` strips the first byte of scp paths whenever the
    // second byte is `~` (`host:x~alice/repo.git` -> `~alice/repo.git`), and `host::path` invokes
    // a remote helper. Reject ambiguous non-slash second-character `~` and `::` scp forms, while
    // preserving valid non-ambiguous spellings.
    for ambiguous_scp in [
        "forge.example.invalid:x~alice/repo.git",
        "forge.example.invalid:x~/org/repo.git",
        "forge.example.invalid:~~alice/repo.git",
        "forge.example.invalid:a~/repo.git",
        "forge.example.invalid::org/repo.git",
        "forge.example.invalid::/org/repo.git",
    ] {
        assert!(
            canonical_fork_identity(ambiguous_scp).is_err(),
            "ambiguous scp tilde/remote-helper path must be rejected: {ambiguous_scp}"
        );
    }
    let ssh_abs_xtilde =
        canonical_fork_identity("ssh://forge.example.invalid/x~alice/repo.git").unwrap();
    let scp_xytilde = canonical_fork_identity("forge.example.invalid:xy~alice/repo.git").unwrap();
    assert_eq!(
        ssh_abs_xtilde,
        "ssh://forge.example.invalid/x~alice/repo.git"
    );
    assert_eq!(
        scp_xytilde,
        "ssh-rel://forge.example.invalid/xy~alice/repo.git"
    );
    assert_ne!(ssh_abs_xtilde, ssh_tilde_user);
    assert_ne!(scp_xytilde, ssh_tilde_user);

    let scp_literal_pct =
        canonical_fork_identity("forge.example.invalid:/dir%20a/repo.git").unwrap();
    let ssh_literal_space =
        canonical_fork_identity("ssh://forge.example.invalid/dir a/repo.git").unwrap();
    assert_ne!(scp_literal_pct, ssh_literal_space);

    // End-to-end distinctness & validation guards in `write_baseline`:
    // - `ssh://host/~alice/repo.git` vs `host:~alice/repo.git` refused as identical repo.
    // - `ssh://%66orge...` (encoded authority) and `host:x~alice/...` (scp second-char tilde)
    //   refused before locking.
    let mem_store = MemoryReleaseStore::default();
    let same_fork_port = ScriptedPort::new([(
        "tilde-same",
        "ssh://forge.example.invalid/~alice/repo.git".to_string(),
    )]);
    let same_public_port = ScriptedPort::new([(
        "tilde-same",
        "forge.example.invalid:~alice/repo.git".to_string(),
    )]);
    let same_err = write_baseline(
        &same_fork_port,
        &same_public_port,
        &mem_store,
        "tilde-same",
        "main",
        "0123456789abcdef0123456789abcdef01234567",
        "holder-1",
    )
    .await
    .unwrap_err()
    .to_string();
    assert!(
        same_err.contains("must be distinct repositories"),
        "expected distinct-repository error for ssh://~alice vs scp ~alice, got: {same_err}"
    );
    for (repo, bad_fork, pub_url) in [
        (
            "pct-auth",
            "ssh://%66orge.example.invalid/org/repo.git",
            "ssh://forge.example.invalid/org/repo.git",
        ),
        (
            "scp-xtilde",
            "forge.example.invalid:x~alice/repo.git",
            "forge.example.invalid:~alice/repo.git",
        ),
    ] {
        let fp = ScriptedPort::new([(repo, bad_fork.to_string())]);
        let pp = ScriptedPort::new([(repo, pub_url.to_string())]);
        assert!(
            write_baseline(
                &fp,
                &pp,
                &mem_store,
                repo,
                "main",
                "0123456789abcdef0123456789abcdef01234567",
                "holder-1",
            )
            .await
            .is_err(),
            "write_baseline must reject {bad_fork} before locking"
        );
    }

    let ssh_at_path =
        canonical_fork_identity("ssh://forge.example.invalid/org/team@v2/repo.git").unwrap();
    let scp_at_path =
        canonical_fork_identity("forge.example.invalid:org/team@v2/repo.git").unwrap();
    hgl_ai_bus::validate_fork_binding(&ssh_at_path).unwrap();
    hgl_ai_bus::validate_fork_binding(&scp_at_path).unwrap();
    assert_ne!(ssh_at_path, scp_at_path);

    // HTTPS preserves exact path case and `.git`, while folding host & default port.
    assert_eq!(
        canonical_fork_identity("https://FORGE.EXAMPLE.INVALID:443/Org/Alpha.git/").unwrap(),
        canonical_fork_identity("https://forge.example.invalid/Org/Alpha.git").unwrap()
    );
    assert_ne!(
        canonical_fork_identity("https://forge.example.invalid/Org/Alpha.git").unwrap(),
        canonical_fork_identity("https://forge.example.invalid/Org/alpha.git").unwrap()
    );
    assert_ne!(
        canonical_fork_identity("https://forge.example.invalid/Org/alpha.git").unwrap(),
        canonical_fork_identity("https://forge.example.invalid/Org/alpha").unwrap()
    );
    // Ambiguous traversal & relative paths are rejected.
    assert!(canonical_fork_identity("https://forge.example.invalid/org/../other/a.git").is_err());
    assert!(canonical_fork_identity("./relative/alpha.git").is_err());

    // 2. Credential-bearing URLs rejected without leaking secrets into errors or durable state.
    let secret_urls = [
        "https://bot:super-secret-pw@forge.example.invalid/org/alpha.git",
        "https://forge.example.invalid/org/alpha.git?token=top-secret-tok",
        "https://forge.example.invalid/org/alpha.git#frag-secret",
        "ssh://user:ssh-secret@forge.example.invalid/org/alpha.git",
        "git@forge.example.invalid:org/alpha.git",
        "file://user:file-secret@localhost/srv/alpha.git?token=file-tok",
    ];
    for bad in secret_urls {
        let err = canonical_fork_identity(bad).unwrap_err().to_string();
        assert!(
            !err.contains("super-secret-pw")
                && !err.contains("top-secret-tok")
                && !err.contains("frag-secret")
                && !err.contains("ssh-secret")
                && !err.contains("file-secret")
                && !err.contains("file-tok"),
            "error leaked URL secret: {err}"
        );
    }

    let Some(hub) = crate::live_tests::hub() else {
        return;
    };
    let bus = hgl_ai_bus::Bus::connect_url(hub.url_for_test(), None)
        .await
        .unwrap();
    bus.provision().await.unwrap();
    let store = BusReleaseStore::new(&bus);

    // Review 5985 P2 #3 & P2 #4 at durable hub boundary:
    // - Direct `release_back_epoch_advance` rejects non-canonical `file://` URL with userinfo/query.
    // - Direct `release_back_epoch_advance` accepts valid canonical SSH binding with `@` in path.
    let mut direct_claim = bus
        .lock_acquire(&claim_key("direct-binding"), "holder-1")
        .await
        .unwrap();
    assert!(
        bus.release_back_epoch_advance(
            &mut direct_claim,
            "direct-binding",
            "holder-1",
            1,
            None,
            Some("file://user:pass@localhost/srv/repo.git?token=secret"),
        )
        .await
        .is_err(),
        "durable write must reject file:// URL with userinfo/query"
    );
    assert!(
        bus.release_back_epoch_current("direct-binding")
            .await
            .unwrap()
            .is_none()
    );
    bus.release_back_epoch_advance(
        &mut direct_claim,
        "direct-binding",
        "holder-1",
        1,
        None,
        Some(&ssh_at_path),
    )
    .await
    .expect("valid canonical SSH path with `@` must succeed at hub boundary");
    let _ = direct_claim.release().await;

    // Acquire with `Alpha.git`; takeover with `alpha` (unconditional across OSes) AND `alpha.git`
    // (on case-sensitive FS) MUST FAIL, preserving `Alpha.git`!
    let ep_upper = GitEndpoint::unauthenticated(format!("file://{}", upper_git.display()));
    let ep_plain = GitEndpoint::unauthenticated(format!("file://{}", lower_plain.display()));
    let l_upper = store
        .acquire_release_lease("case-id", "holder-1", Some(&ep_upper))
        .await
        .unwrap();
    let ws_check = ReleaseWorkspace::new().await.unwrap();
    let (upper_epoch_before, _) = ws_check.read_fork_epoch(&ep_upper).await.unwrap().unwrap();
    assert!(ws_check.read_fork_epoch(&ep_plain).await.unwrap().is_none());

    let mut wrong_eps = vec![ep_plain.clone()];
    if fs_is_case_sensitive {
        wrong_eps.push(GitEndpoint::unauthenticated(format!(
            "file://{}",
            lower_git.display()
        )));
    }
    for wrong_ep in wrong_eps {
        let mismatch_err = store
            .take_over_release_lease("case-id", "holder-2", "holder-1", Some(&wrong_ep))
            .await
            .err()
            .expect("takeover with distinct repo against Alpha.git binding must fail")
            .to_string();
        assert!(
            mismatch_err.contains("is bound to a fork endpoint"),
            "{mismatch_err}"
        );
        assert!(
            !mismatch_err.contains(upper_git.to_str().unwrap()),
            "mismatch diagnostic must not interpolate bound URL/path: {mismatch_err}"
        );
        assert_eq!(
            bus.lock_get(&lease_key("case-id"))
                .await
                .unwrap()
                .unwrap()
                .holder,
            "holder-1"
        );
        assert_eq!(
            ws_check
                .read_fork_epoch(&ep_upper)
                .await
                .unwrap()
                .unwrap()
                .0,
            upper_epoch_before
        );
        assert!(ws_check.read_fork_epoch(&wrong_ep).await.unwrap().is_none());
    }

    // Credential-bearing URL passed to acquire or takeover fails BEFORE mutating bus/locks.
    let cred_ep = GitEndpoint::unauthenticated(
        "https://bot:super-secret-pw@forge.example.invalid/org/alpha.git",
    );
    let cred_err = store
        .acquire_release_lease("cred-repo", "holder-1", Some(&cred_ep))
        .await
        .err()
        .expect("credential-bearing fork URL must be rejected")
        .to_string();
    assert!(!cred_err.contains("super-secret-pw"), "{cred_err}");
    assert!(
        bus.release_back_epoch_current("cred-repo")
            .await
            .unwrap()
            .is_none()
    );
    assert!(
        bus.lock_get(&lease_key("cred-repo"))
            .await
            .unwrap()
            .is_none()
    );

    let _ = l_upper.release().await;

    // 3a. Bucket recreation during `advance_fork_epoch` (`git.rs:539-542`):
    //     Old claimant holds `claim1` in bucket I1, passes pre-check, then `HGL_LOCKS` is deleted
    //     and recreated as bucket I2 where successor installs `E2 (locks = I2)`. When old claimant
    //     resumes, it reads `E2 (locks = I2)` as its snapshot, then post-snapshot `confirm_claim()`
    //     detects bucket recreation (`I1 != I2`) and aborts BEFORE `git push`, leaving `E2` intact!
    let fork_recreate = GitFixture::new("recreate-git-fork");
    fork_recreate.commit_file("a.txt", "0\n", "init");
    let fork_recreate_ep = GitEndpoint::unauthenticated(fork_recreate.url());

    let claim1 = tokio::sync::Mutex::new(
        bus.lock_acquire(&claim_key("recreate-git"), "old-claimant")
            .await
            .unwrap(),
    );
    let (old_locks_id, old_claim_gen) = {
        let g = claim1.lock().await;
        (g.identity().to_string(), g.generation())
    };
    let (snap_entered_tx, snap_entered_rx) = tokio::sync::oneshot::channel();
    let (snap_go_tx, snap_go_rx) = tokio::sync::oneshot::channel();
    let ep_bg = fork_recreate_ep.clone();
    let mut snap_entered_tx = Some(snap_entered_tx);
    let mut snap_go_rx = Some(snap_go_rx);
    let git_task = tokio::spawn(async move {
        let ws = ReleaseWorkspace::new().await.unwrap();
        ws.advance_fork_epoch_with_hooks(
            &ep_bg,
            "old-claimant",
            &old_locks_id,
            old_claim_gen,
            1,
            || async {
                let mut g = claim1.lock().await;
                g.refresh()
                    .await
                    .map_err(|e| Error::LeaseLost(e.to_string()))
            },
            move || {
                let tx = snap_entered_tx.take();
                let rx = snap_go_rx.take();
                async move {
                    if let Some(tx) = tx {
                        let _ = tx.send(());
                    }
                    if let Some(rx) = rx {
                        let _ = rx.await;
                    }
                }
            },
            || async {},
        )
        .await
    });

    snap_entered_rx.await.unwrap();

    // Delete & recreate `HGL_LOCKS` (brand-new bucket identity I2 != I1) and let successor win.
    let nc = async_nats::connect(hub.url_for_test()).await.unwrap();
    let js = async_nats::jetstream::new(nc);
    js.delete_key_value(hgl_ai_proto::KV_LOCKS).await.unwrap();

    let bus2 = hgl_ai_bus::Bus::connect_url(hub.url_for_test(), None)
        .await
        .unwrap();
    bus2.provision().await.unwrap();
    let store2 = BusReleaseStore::new(&bus2);
    let l_succ = store2
        .acquire_release_lease("recreate-git", "successor", Some(&fork_recreate_ep))
        .await
        .unwrap();
    let succ_fork_epoch = l_succ.fork_epoch().unwrap();

    // Resume old claimant: reads `succ_fork_epoch` (from bucket I2), then post-snapshot
    // `confirm_claim()` fails BEFORE dispatching `git push`, leaving `succ_fork_epoch` untouched!
    let _ = snap_go_tx.send(());
    let old_git_err = git_task
        .await
        .unwrap()
        .expect_err("old claimant must fail after HGL_LOCKS recreation");
    assert!(
        matches!(old_git_err, Error::LeaseLost(_)),
        "expected Error::LeaseLost on bucket recreation, got {old_git_err:?}"
    );
    assert_eq!(
        ws_check
            .read_fork_epoch(&fork_recreate_ep)
            .await
            .unwrap()
            .unwrap()
            .0,
        succ_fork_epoch,
        "post-snapshot revalidation must prevent overwriting successor's fork epoch"
    );
    let _ = l_succ.release().await;

    // 3b. Bucket recreation during `Bus::release_back_epoch_advance` (`release_fence.rs:168-196`):
    //     Old claimant holds `claim2` in bucket I2, passes pre-check, then `HGL_LOCKS` is deleted
    //     and recreated as bucket I3 where successor installs `HGL_BUILD/release-back-epoch.recreate-hub`.
    //     Old claimant resumes, reads successor's snapshot, then post-snapshot `claim.refresh()`
    //     fails BEFORE `publish_build_fenced`, leaving successor's hub epoch untouched!
    let mut hub_claim = bus2
        .lock_acquire(&claim_key("recreate-hub"), "old-hub-claimant")
        .await
        .unwrap();
    let (h_entered_tx, h_entered_rx) = tokio::sync::oneshot::channel();
    let (h_go_tx, h_go_rx) = tokio::sync::oneshot::channel();
    let bus2_bg = hgl_ai_bus::Bus::connect_url(hub.url_for_test(), None)
        .await
        .unwrap();
    let mut h_entered_tx = Some(h_entered_tx);
    let mut h_go_rx = Some(h_go_rx);
    let hub_task = tokio::spawn(async move {
        bus2_bg
            .release_back_epoch_advance_with_hook(
                &mut hub_claim,
                "recreate-hub",
                "old-hub-claimant",
                1,
                None,
                None,
                move || {
                    let tx = h_entered_tx.take();
                    let rx = h_go_rx.take();
                    async move {
                        if let Some(tx) = tx {
                            let _ = tx.send(());
                        }
                        if let Some(rx) = rx {
                            let _ = rx.await;
                        }
                    }
                },
            )
            .await
    });

    h_entered_rx.await.unwrap();

    // Recreate `HGL_LOCKS` again (bucket I3 != I2) and let successor acquire & write hub epoch.
    js.delete_key_value(hgl_ai_proto::KV_LOCKS).await.unwrap();
    let bus3 = hgl_ai_bus::Bus::connect_url(hub.url_for_test(), None)
        .await
        .unwrap();
    bus3.provision().await.unwrap();
    let store3 = BusReleaseStore::new(&bus3);
    let l_hub_succ = store3
        .acquire_release_lease("recreate-hub", "hub-successor", None)
        .await
        .unwrap();
    let succ_hub_epoch = bus3
        .release_back_epoch_current("recreate-hub")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(succ_hub_epoch.holder, "hub-successor");
    // Release the successor's lock so `lock_get` sees `None` and the old claimant MUST actually
    // reach the destination snapshot and be stopped by post-snapshot `claim.refresh()`!
    l_hub_succ.release().await.unwrap();

    // Resume old hub claimant: reads successor's snapshot, then post-snapshot `claim.refresh()`
    // fails with `BusError::LeaseLost` BEFORE publishing, preserving `succ_hub_epoch`!
    let _ = h_go_tx.send(());
    let old_hub_err = hub_task
        .await
        .unwrap()
        .expect_err("old hub claimant must fail after HGL_LOCKS recreation");
    assert!(
        matches!(old_hub_err, hgl_ai_bus::BusError::LeaseLost { .. }),
        "expected BusError::LeaseLost on bucket recreation, got {old_hub_err:?}"
    );
    assert_eq!(
        bus3.release_back_epoch_current("recreate-hub")
            .await
            .unwrap()
            .unwrap(),
        succ_hub_epoch,
        "post-snapshot revalidation must prevent overwriting successor's HGL_BUILD epoch"
    );
}

/// A short linked page then a full unlinked one: the page-number fallback counts every page
/// fetched, so it asks for page 3, not page 2 again (#1116 r6). Both Forgejo loops: the
/// closed pull request scan and the comment read.
#[tokio::test]
async fn forgejo_fallback_after_a_linked_short_page_asks_for_the_next_page_number() {
    use std::sync::Arc;

    let sha = "c".repeat(40);
    let api = "/forge/api/v1/repos/acme/alpha";
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let seen: Arc<Mutex<Vec<String>>> = Arc::default();
    let log = seen.clone();
    let pr = |number: u64, merged: bool, sha: Option<&str>| {
        serde_json::json!({
            "number": number,
            "title": format!("PR {number}"),
            "merged": merged,
            "merge_commit_sha": sha,
        })
    };
    let comment = |body: &str| serde_json::json!({ "body": body });
    let unmerged =
        |from: u64| -> Vec<_> { (from..from + 50).map(|n| pr(n, false, None)).collect() };
    let pulls =
        |page: u32| format!("{api}/pulls?state=closed&sort=recentupdate&limit=50&page={page}");
    let comments = |page: u32| format!("{api}/issues/42/comments?limit=50&page={page}");
    let routes: Vec<(String, Option<String>, String)> = vec![
        (
            pulls(1),
            Some(pulls(2)),
            serde_json::json!([pr(7, false, None)]).to_string(),
        ),
        (pulls(2), None, serde_json::json!(unmerged(100)).to_string()),
        (
            pulls(3),
            None,
            serde_json::json!([pr(42, true, Some(&sha))]).to_string(),
        ),
        (
            comments(1),
            Some(comments(2)),
            serde_json::json!([comment("first")]).to_string(),
        ),
        (
            comments(2),
            None,
            serde_json::json!(
                (0..50)
                    .map(|i| comment(&format!("noise {i}")))
                    .collect::<Vec<_>>()
            )
            .to_string(),
        ),
        (
            comments(3),
            None,
            serde_json::json!([comment(
                "[agy] Ready: alpha#42 at 11111111. Seat w17, family gemini."
            )])
            .to_string(),
        ),
    ];
    tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            let mut buf = Vec::new();
            let mut chunk = [0u8; 4096];
            while !buf.windows(4).any(|w| w == b"\r\n\r\n") {
                let n = stream.read(&mut chunk).await.unwrap_or(0);
                if n == 0 {
                    break;
                }
                buf.extend_from_slice(&chunk[..n]);
            }
            let head = String::from_utf8_lossy(&buf).to_string();
            let path = head.split(' ').nth(1).unwrap_or_default().to_owned();
            log.lock().unwrap().push(path.clone());
            let reply = match routes.iter().find(|(p, _, _)| *p == path) {
                Some((_, link, body)) => {
                    let link = link
                        .as_ref()
                        .map(|l| format!("Link: <http://{addr}{l}>; rel=\"next\"\r\n"))
                        .unwrap_or_default();
                    format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\n{link}Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    )
                }
                None => {
                    "HTTP/1.1 404 Not Found\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}"
                        .to_owned()
                }
            };
            let _ = stream.write_all(reply.as_bytes()).await;
        }
    });

    let forgejo = ForgejoProvider::new(
        "acme".into(),
        format!("http://{addr}/forge/api/v1"),
        "https://forge.example.invalid/forge/{owner}/{repo}.git".into(),
        Some("test-forge-secret".into()),
    )
    .unwrap();
    // No pull request number in the subject: the closed pull request scan finds it.
    let hints = vec![MergeCommitHint {
        sha: sha.clone(),
        subject: "Release alpha".into(),
        message: "Release alpha".into(),
    }];
    let map = forgejo.merged_pull_requests("alpha", &hints).await.unwrap();
    let found = map.get(&sha).expect("PR 42 found on page 3");
    assert_eq!(found.number, Some(42));
    assert_eq!(found.author_seats, vec!["w17".to_string()]);
    assert_eq!(
        *seen.lock().unwrap(),
        [
            pulls(1),
            pulls(2),
            pulls(3),
            comments(1),
            comments(2),
            comments(3)
        ],
        "each page is asked for once, in order"
    );
}

/// Virtual lease time decouples `acquire_release_lease_waiting` from wall-clock elapsed time on
/// `MemoryReleaseStore`, while still enforcing `LEASE_WAIT_TIMEOUT` when the virtual lease clock
/// advances past it (hgl-ai#1281).
#[tokio::test(start_paused = true)]
async fn virtual_lease_clock_waits_for_slow_holder_and_times_out_when_lease_clock_expires() {
    use std::sync::Arc;
    use std::time::Duration;

    use super::LEASE_WAIT_TIMEOUT;
    use super::store::acquire_release_lease_waiting;
    use crate::Error;

    let store = Arc::new(MemoryReleaseStore::new());

    // 1. Holder `proc-a` holds the lease across a wall-clock jump far exceeding `LEASE_WAIT_TIMEOUT`:
    //    `proc-b` keeps waiting as long as virtual lease time stays below 5s, and acquires once
    //    `proc-a` releases.
    let held_a = store
        .acquire_release_lease("alpha", "proc-a", None)
        .await
        .unwrap();
    let store_b = Arc::clone(&store);
    let waiter_b = tokio::spawn(async move {
        acquire_release_lease_waiting(
            store_b.as_ref(),
            "alpha",
            "proc-b",
            None,
            LEASE_WAIT_TIMEOUT,
        )
        .await
    });
    tokio::task::yield_now().await;
    assert!(!waiter_b.is_finished());

    tokio::time::advance(Duration::from_secs(60)).await;
    tokio::task::yield_now().await;
    assert!(
        !waiter_b.is_finished(),
        "wall-clock advance must not time out virtual-lease-clock contention"
    );

    store.advance_lease_time(Duration::from_secs(4));
    tokio::task::yield_now().await;
    assert!(
        !waiter_b.is_finished(),
        "virtual lease time below LEASE_WAIT_TIMEOUT must keep waiting"
    );

    held_a.release().await.unwrap();
    let lease_b = waiter_b.await.unwrap().unwrap();
    assert_eq!(lease_b.identity().unwrap().holder, "proc-b");
    lease_b.release().await.unwrap();

    // 2. When virtual lease time reaches `LEASE_WAIT_TIMEOUT` while `attempt-2` still holds the
    //    lease, `acquire_release_lease_waiting` returns `BusError::Held` with holder `attempt-2`.
    let held_2 = store
        .acquire_release_lease("alpha", "attempt-2", None)
        .await
        .unwrap();
    let store_c = Arc::clone(&store);
    let waiter_c = tokio::spawn(async move {
        acquire_release_lease_waiting(
            store_c.as_ref(),
            "alpha",
            "contending-release",
            None,
            LEASE_WAIT_TIMEOUT,
        )
        .await
    });
    tokio::task::yield_now().await;
    assert!(!waiter_c.is_finished());

    store.advance_lease_time(LEASE_WAIT_TIMEOUT);
    let err = match waiter_c.await.unwrap() {
        Ok(_) => panic!("expired virtual lease wait must fail with Held"),
        Err(err) => err,
    };
    assert!(
        matches!(
            err,
            Error::Bus(hgl_ai_bus::BusError::Held { ref holder, .. }) if holder == "attempt-2"
        ),
        "expected Held(attempt-2), got {err:?}"
    );
    held_2.release().await.unwrap();
}

/// Reproduces the contention failure mechanism for both `ensure_baseline` (`proc-a`) and
/// `write_baseline`/`ensure_baseline` (`attempt-2`): pausing the active holder after lease
/// acquisition while advancing virtual lease time up to (but under) `LEASE_WAIT_TIMEOUT`, then
/// letting it finish and release so the waiting caller succeeds cleanly (hgl-ai#1281).
#[tokio::test]
#[cfg(feature = "integration-tests")]
async fn lease_contention_survives_slow_active_holder_in_baseline_and_cutover() {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::Duration;

    use tokio::sync::Notify;

    use super::store::{ReleaseLease, VirtualLeaseClock};

    struct SlowHolderStore {
        inner: Arc<MemoryReleaseStore>,
        pause_load: AtomicBool,
        holder_is_paused: AtomicBool,
        holder_paused: Notify,
        release_holder: Notify,
        saw_contender: Notify,
        contender_waiting: AtomicBool,
    }

    impl SlowHolderStore {
        fn new(inner: Arc<MemoryReleaseStore>) -> Self {
            Self {
                inner,
                pause_load: AtomicBool::new(true),
                holder_is_paused: AtomicBool::new(false),
                holder_paused: Notify::new(),
                release_holder: Notify::new(),
                saw_contender: Notify::new(),
                contender_waiting: AtomicBool::new(false),
            }
        }

        async fn wait_until_paused_and_contended(&self, mem: &MemoryReleaseStore) {
            loop {
                let paused = self.holder_paused.notified();
                tokio::pin!(paused);
                paused.as_mut().enable();
                if self.holder_is_paused.load(Ordering::SeqCst) {
                    break;
                }
                paused.await;
            }
            loop {
                let saw = self.saw_contender.notified();
                tokio::pin!(saw);
                saw.as_mut().enable();
                if self.contender_waiting.load(Ordering::SeqCst) {
                    break;
                }
                saw.await;
            }
            mem.advance_lease_time(Duration::from_secs(4));
            tokio::task::yield_now().await;
            self.release_holder.notify_waiters();
        }
    }

    impl ReleaseStore for SlowHolderStore {
        fn lease_clock(&self) -> Option<&VirtualLeaseClock> {
            self.inner.lease_clock()
        }

        fn load_record<'a>(
            &'a self,
            repo: &'a str,
        ) -> BoxFuture<'a, Result<Option<(ReleaseBackRecord, u64)>>> {
            Box::pin(async move {
                if self.pause_load.swap(false, Ordering::SeqCst) {
                    let release = self.release_holder.notified();
                    tokio::pin!(release);
                    release.as_mut().enable();
                    self.holder_is_paused.store(true, Ordering::SeqCst);
                    self.holder_paused.notify_waiters();
                    release.await;
                }
                self.inner.load_record(repo).await
            })
        }

        fn save_record<'a>(
            &'a self,
            repo: &'a str,
            record: &'a ReleaseBackRecord,
            expected_revision: u64,
        ) -> BoxFuture<'a, Result<u64>> {
            ReleaseStore::save_record(self.inner.as_ref(), repo, record, expected_revision)
        }

        fn save_record_fenced<'a>(
            &'a self,
            repo: &'a str,
            record: &'a ReleaseBackRecord,
            expected_revision: u64,
            lease: &'a ReleaseLease,
        ) -> BoxFuture<'a, Result<u64>> {
            ReleaseStore::save_record_fenced(
                self.inner.as_ref(),
                repo,
                record,
                expected_revision,
                lease,
            )
        }

        fn acquire_release_lease<'a>(
            &'a self,
            repo: &'a str,
            holder: &'a str,
            fork_ep: Option<&'a GitEndpoint>,
        ) -> BoxFuture<'a, Result<ReleaseLease>> {
            Box::pin(async move {
                let res = self
                    .inner
                    .acquire_release_lease(repo, holder, fork_ep)
                    .await;
                if matches!(
                    res,
                    Err(crate::Error::Bus(hgl_ai_bus::BusError::Held { .. }))
                ) {
                    self.contender_waiting.store(true, Ordering::SeqCst);
                    self.saw_contender.notify_waiters();
                }
                res
            })
        }

        fn load_bump<'a>(&'a self, repo: &'a str) -> BoxFuture<'a, Result<Option<BumpBinding>>> {
            self.inner.load_bump(repo)
        }

        fn load_intake<'a>(&'a self, repo: &'a str) -> BoxFuture<'a, Result<Vec<IntakeRecord>>> {
            self.inner.load_intake(repo)
        }
    }

    // 1. `ensure_baseline` contention (`proc-a` paused while holding the lease, `proc-b` waits).
    let fork = GitFixture::new("slow-race-fork");
    let public = GitFixture::new("slow-race-pub");
    let archive = GitFixture::new("slow-race-archive");
    let c0 = fork.commit_file("a.txt", "0\n", "import");
    public.seed_from(&fork);
    archive.seed_from(&fork);
    fork.merge_feature("f1", &[("a.txt", "1\n", "one")], "Merge pull request #1");

    let fork_port = Arc::new(ScriptedPort::new([("alpha", fork.url())]));
    let pub_port = Arc::new(ScriptedPort::new([("alpha", public.url())]));
    let mem = Arc::new(MemoryReleaseStore::new());
    let store = Arc::new(SlowHolderStore::new(Arc::clone(&mem)));
    let arch_url = archive.url();

    let (r_a, r_b, ()) = tokio::join!(
        ensure_baseline(
            fork_port.as_ref(),
            pub_port.as_ref(),
            store.as_ref(),
            "alpha",
            "main",
            Some(&arch_url),
            "proc-a",
        ),
        ensure_baseline(
            fork_port.as_ref(),
            pub_port.as_ref(),
            store.as_ref(),
            "alpha",
            "main",
            Some(&arch_url),
            "proc-b",
        ),
        store.wait_until_paused_and_contended(mem.as_ref())
    );
    assert_eq!(r_a.unwrap().base_release, c0);
    assert_eq!(r_b.unwrap().base_release, c0);
    assert_eq!(mem.write_count("alpha"), 1);

    // 2. Second cutover contention (`attempt-2` paused while holding the lease, `contending-release` waits).
    let fork2 = GitFixture::new("slow-cutover-fork");
    let pub2 = GitFixture::new("slow-cutover-pub");
    let old_pub = fork2.commit_file("f.txt", "0\n", "went back commit G");
    let new_b = fork2.commit_file("f.txt", "1\n", "new cut-over baseline B");
    pub2.seed_from(&fork2);
    fork2.set_public(&old_pub);
    let fork_port2 = Arc::new(ScriptedPort::new([("alpha", fork2.url())]));
    let pub_port2 = Arc::new(ScriptedPort::new([("alpha", pub2.url())]));
    let mem2 = Arc::new(MemoryReleaseStore::new());
    let mut pending_rec = ReleaseBackRecord::from_baseline(&new_b);
    pending_rec.pending_public_move = Some(super::PendingPublicMove {
        from: Some(old_pub),
        to: new_b.clone(),
    });
    mem2.set_record("alpha", pending_rec);
    let store2 = Arc::new(SlowHolderStore::new(Arc::clone(&mem2)));

    let (res_step3, res_ensure, ()) = tokio::join!(
        write_baseline(
            fork_port2.as_ref(),
            pub_port2.as_ref(),
            store2.as_ref(),
            "alpha",
            "main",
            &new_b,
            "attempt-2",
        ),
        ensure_baseline(
            fork_port2.as_ref(),
            pub_port2.as_ref(),
            store2.as_ref(),
            "alpha",
            "main",
            None,
            "contending-release",
        ),
        store2.wait_until_paused_and_contended(mem2.as_ref())
    );
    assert!(res_step3.unwrap().pending_public_move.is_none());
    assert_eq!(res_ensure.unwrap().base_release, new_b);
    assert_eq!(fork2.public_ref().as_deref(), Some(new_b.as_str()));
}
