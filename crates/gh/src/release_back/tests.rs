use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Mutex;

use chrono::{DateTime, TimeZone, Utc};
use hgl_ai_config::{
    CommitIdentity, Config, Forge, ForgeProfile, ForgeProvider, ForgeRepoOverride, Pin,
    ReleaseConfig, ReleaseRepoConfig,
};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

use super::git::{GitAuth, GitEndpoint};
use super::port::{
    BoxFuture, ForgejoProvider, GithubProvider, IssueRef, LocalGitProvider, MergeCommitHint,
    MergedPullRequest, ReleaseForgePort, extract_closed_issues, extract_pr_number,
    providers_from_settings,
};
use super::store::{BumpBinding, BusReleaseStore, IntakeRecord, MemoryReleaseStore, ReleaseStore};
use super::{History, PrepareOpts, ReleaseBackRecord, clean_title, plan_dry_run, prepare_release};
use crate::exec::fake::FakeGh;
use crate::{Result, Settings};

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
struct GitFixture {
    _root: tempfile::TempDir,
    bare: PathBuf,
    work: PathBuf,
}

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

/// Scripted `ReleaseForgePort` backed by local bare repositories and an in-memory PR table.
struct ScriptedPort {
    urls: BTreeMap<String, String>,
    prs: Mutex<BTreeMap<(String, String), MergedPullRequest>>,
    strict_prs: bool,
}

impl ScriptedPort {
    fn new(urls: impl IntoIterator<Item = (&'static str, String)>) -> Self {
        Self {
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

impl ReleaseForgePort for ScriptedPort {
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

/// Simulate confirming a prepared release onto the local bare `public` repository and hub store.
async fn confirm_on_public(
    prepared: &super::PreparedRelease,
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
    store.set_record(&prepared.plan.repo, prepared.plan.next_record.clone());
}

#[tokio::test]
async fn full_squash_full_trees_reachability_and_conflict_free() {
    let fork = GitFixture::new("alpha-fork");
    let public = GitFixture::new("alpha-public");

    let c0 = fork.commit_file("file.txt", "base\n", "initial import");
    public.seed_from(&fork);

    let fork_port = ScriptedPort::new([("alpha", fork.url())]);
    let public_port = ScriptedPort::new([("alpha", public.url())]);
    let store = MemoryReleaseStore::new();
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
    confirm_on_public(&r1, &public, &store).await;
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
    confirm_on_public(&r2, &public, &store).await;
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
    confirm_on_public(&r3, &public, &store).await;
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
async fn two_attempts_same_parents_tree_and_manifest_have_different_commits() {
    let fork = GitFixture::new("beta-fork");
    let public = GitFixture::new("beta-public");
    fork.commit_file("a.txt", "v0\n", "init");
    public.seed_from(&fork);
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
    let store = MemoryReleaseStore::new();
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
async fn squash_then_next_release_and_record_removal_use_fork_commit_trailer() {
    let fork = GitFixture::new("gamma-fork");
    let public = GitFixture::new("gamma-public");
    let c0 = fork.commit_file("a.txt", "0\n", "cutover");
    public.seed_from(&fork);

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
    let store = MemoryReleaseStore::new();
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
    confirm_on_public(&r1, &public, &store).await;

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
    unrelated_pub.commit_file("other.txt", "x\n", "unrelated commit without trailer");
    let unrelated_port = ScriptedPort::new([("gamma", unrelated_pub.url())]);
    store.remove_record("gamma");
    let err = plan_dry_run(&fork_port, &unrelated_port, &store, &opts(History::Full))
        .await
        .unwrap_err()
        .to_string();
    assert!(
        err.contains("no Fork-Commit trailer and is not contained in fork main"),
        "{err}"
    );
}

/// Findings 2 & 8:
/// - Downstream pinned to already-public commit -> dependency squash IS allowed (even when
///   configured in `repo_pins`/`wrapper_pins`).
/// - Downstream pinned to unreleased commit -> dependency squash is REFUSED.
/// - Downstream pinned to commit omitted by earlier squash -> downstream release is REFUSED
///   until a full release of dependency AT THE SAME FORK TIP repairs reachability (Finding 8).
#[tokio::test]
async fn pins_downstream_public_vs_unreleased_and_same_tip_full_repair() {
    let dep_fork = GitFixture::new("dep-fork");
    let dep_pub = GitFixture::new("dep-public");
    let d0 = dep_fork.commit_file("lib.rs", "v0\n", "dep init");
    dep_pub.seed_from(&dep_fork);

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
    app_pub.seed_from(&app_fork);

    // dep lands fork commit d1 while app STILL pins d0 (already on dep_pub!).
    let (d1, _) = dep_fork.merge_feature(
        "dep-feat-1",
        &[("lib.rs", "v1\n", "dep v1")],
        "Merge pull request #2 from dep-feat-1",
    );

    let fork_port = ScriptedPort::new([("dep", dep_fork.url()), ("app", app_fork.url())]);
    let public_port = ScriptedPort::new([("dep", dep_pub.url()), ("app", app_pub.url())]);
    let store = MemoryReleaseStore::new();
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
    confirm_on_public(&r_dep_sq, &dep_pub, &store).await;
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
    confirm_on_public(&r_dep_repair, &dep_pub, &store).await;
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
async fn incomplete_pin_inventory_and_gitmodules_inline_comment_enforced() {
    let dep_fork = GitFixture::new("dep1-fork");
    let dep_pub = GitFixture::new("dep1-pub");
    dep_fork.commit_file("lib.rs", "v0\n", "init");
    dep_pub.seed_from(&dep_fork);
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
    let store = MemoryReleaseStore::new();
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
    app_pub.seed_from(&app_fork);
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
    app_bare_pub.seed_from(&app_bare);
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
async fn bound_version_commit_caps_m_until_confirmed_or_superseded() {
    let fork = GitFixture::new("delta-fork");
    let public = GitFixture::new("delta-public");
    fork.commit_file("version.txt", "1.0.0\n", "init");
    public.seed_from(&fork);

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
    let store = MemoryReleaseStore::new();
    // Finding 3 regression: candidate R is recorded in bump.release_commit, but public is
    // still at P and done/superseded are both false -> MUST keep M bound to m_ver!
    store.set_bump(
        "delta",
        BumpBinding {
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
    confirm_on_public(&r_ver, &public, &store).await;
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
    fork.commit_file("a.txt", "0\n", "init");
    public.seed_from(&fork);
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
    let store = MemoryReleaseStore::new();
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
                    owner: Some("acme-fork".into()),
                    web_base: Some("https://forge.example.invalid/forge".into()),
                    api_base: Some("https://forge.example.invalid/forge/api/v1".into()),
                    clone_url: Some(
                        "https://forge.example.invalid/forge/{owner}/{repo}.git".into(),
                    ),
                },
            ),
            (
                "partner".into(),
                ForgeProfile {
                    provider: ForgeProvider::Github,
                    owner: Some("partner-org".into()),
                    web_base: Some("https://ghe.example.invalid".into()),
                    api_base: Some("https://ghe.example.invalid/api/v3".into()),
                    clone_url: Some("https://ghe.example.invalid/{owner}/{repo}.git".into()),
                },
            ),
            (
                "public".into(),
                ForgeProfile {
                    provider: ForgeProvider::Github,
                    owner: Some("acme-public".into()),
                    web_base: Some("https://public.example.invalid".into()),
                    api_base: Some("https://api.public.example.invalid".into()),
                    clone_url: Some("https://public.example.invalid/{owner}/{repo}.git".into()),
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
        repos: BTreeMap::from([(
            "gamma".into(),
            ReleaseRepoConfig {
                fork_url: Some("/srv/bare/gamma.git".into()),
                public_url: None,
                pins: BTreeMap::new(),
                checks: Vec::new(),
            },
        )]),
    });
    cfg.validate().unwrap();
    let settings = Settings::from_config(&cfg).unwrap();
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

#[tokio::test]
async fn live_nats_bus_store_round_trips_records_bumps_and_intake() {
    let Some(hub) = crate::live_tests::hub() else {
        return;
    };
    let bus = hgl_ai_bus::Bus::connect_url(hub.url_for_test(), None)
        .await
        .unwrap();
    bus.provision().await.unwrap();

    let fork = GitFixture::new("live-fork");
    let public = GitFixture::new("live-public");
    fork.commit_file("x.txt", "0\n", "cutover");
    public.seed_from(&fork);
    let (m1, _) = fork.merge_feature(
        "f1",
        &[("x.txt", "1\n", "one")],
        "Merge pull request #1 from f1",
    );

    let store = BusReleaseStore::new(&bus);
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

    let fork_port = ScriptedPort::new([("live", fork.url())]);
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
    let public_port = LocalGitProvider::new(
        "acme".into(),
        public.url(),
        BTreeMap::from([("live".into(), public.url())]),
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
    let rev = store
        .save_record("live", &r1.plan.next_record, 0)
        .await
        .unwrap();
    assert!(rev > 0);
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
async fn wrapper_pin_beats_unknown_mirror_url_and_refuses_conflicts() {
    let dep_fork = GitFixture::new("r2-dep-fork");
    let dep_pub = GitFixture::new("r2-dep-pub");
    dep_fork.commit_file("lib.rs", "v0\n", "init");
    dep_pub.seed_from(&dep_fork);
    let (d1, _) = dep_fork.merge_feature(
        "d1",
        &[("lib.rs", "v1\n", "v1")],
        "Merge pull request #1 from d1",
    );

    let dep2_fork = GitFixture::new("r2-dep2-fork");
    let dep2_pub = GitFixture::new("r2-dep2-pub");
    dep2_fork.commit_file("other.rs", "v0\n", "init");
    dep2_pub.seed_from(&dep2_fork);

    let app_fork = GitFixture::new("r2-app-fork");
    let app_pub = GitFixture::new("r2-app-pub");
    app_fork.commit_file("main.rs", "v0\n", "init");
    app_pub.seed_from(&app_fork);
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
    let store = MemoryReleaseStore::new();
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
    fork.commit_file("a.txt", "0\n", "init");
    public.seed_from(&fork);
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
    let store = MemoryReleaseStore::new();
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
                owner: Some("acme".into()),
                web_base: Some(format!("http://{addr}/forge")),
                api_base: Some(format!("http://{addr}/forge/api/v1")),
                clone_url: Some(format!("http://{addr}/forge/{{owner}}/{{repo}}.git")),
            },
        )]),
        repos: BTreeMap::new(),
    });
    cfg.release = Some(ReleaseConfig {
        profile: None,
        identity: Some(test_identity()),
        credentials: BTreeMap::new(),
        repos: BTreeMap::from([(
            "alpha".into(),
            ReleaseRepoConfig {
                fork_url: Some("https://mirror.example.invalid/acme/alpha.git".into()),
                public_url: None,
                pins: BTreeMap::new(),
                checks: Vec::new(),
            },
        )]),
    });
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
        repos: BTreeMap::from([(
            "alpha".into(),
            ReleaseRepoConfig {
                fork_url: Some("https://mirror.example.invalid/acme/alpha.git".into()),
                public_url: None,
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
        repos: BTreeMap::from([(
            "alpha".into(),
            ReleaseRepoConfig {
                fork_url: Some("/srv/local-fixture/alpha.git".into()),
                public_url: None,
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
