use std::collections::BTreeMap;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::process::Command;
use std::sync::Mutex;

use chrono::{DateTime, TimeZone, Utc};
use hgl_ai_config::CommitIdentity;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

use super::git::{GitEndpoint, ReleaseWorkspace};
use super::port::{
    ForgejoProvider, GithubProvider, LocalGitProvider, MergeCommitHint, MergedPullRequest,
    ReleaseForgePort,
};
use super::store::{BumpBinding, BusReleaseStore, IntakeRecord, MemoryReleaseStore, ReleaseStore};
use super::{History, PrepareOpts, ReleaseBackRecord, clean_title, plan_dry_run, prepare_release};
use crate::Result;
use crate::exec::fake::FakeGh;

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
    /// Returns `(merge_sha, branch_commits)`.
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

    /// Add a gitlink (mode 160000) and `.gitmodules` entry on a feature branch and merge it.
    fn merge_submodule_pin(
        &self,
        branch: &str,
        sub_path: &str,
        sub_url: &str,
        sub_commit: &str,
        merge_msg: &str,
    ) -> String {
        run_git(&self.work, &["checkout", "-qb", branch, "main"]);
        let gitmodules =
            format!("[submodule \"{sub_path}\"]\n\tpath = {sub_path}\n\turl = {sub_url}\n");
        std::fs::write(self.work.join(".gitmodules"), gitmodules).unwrap();
        run_git(&self.work, &["add", ".gitmodules"]);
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
}

impl ScriptedPort {
    fn new(urls: impl IntoIterator<Item = (&'static str, String)>) -> Self {
        Self {
            urls: urls.into_iter().map(|(k, v)| (k.to_string(), v)).collect(),
            prs: Mutex::new(BTreeMap::new()),
        }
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
    ) -> Pin<Box<dyn Future<Output = Result<BTreeMap<String, MergedPullRequest>>> + Send + 'a>>
    {
        let mut out = BTreeMap::new();
        let guard = self.prs.lock().unwrap();
        for m in merges {
            if let Some(pr) = guard.get(&(repo.to_string(), m.sha.clone())) {
                out.insert(m.sha.clone(), pr.clone());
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

    // Introduce a conflicting change directly onto public's tip (keeping Fork-Commit: m2),
    // proving FORGE-6 constructs R directly from M's tree and never fails on a merge conflict.
    let ws_diverge = ReleaseWorkspace::new().await.unwrap();
    let pub_ep = GitEndpoint::unauthenticated(public.url());
    ws_diverge
        .fetch_branch(&pub_ep, "main", "refs/remotes/public/main")
        .await
        .unwrap();
    let conflicting_public = {
        // Modify file.txt differently on a throwaway repo seeded from r2.
        let diverge = GitFixture::new("diverge");
        diverge.seed_from(&public);
        let msg =
            format!("Divergent public edit\n\nFork-Commit: {m2}\nRelease-Attempt: synthetic\n");
        diverge.commit_file("file.txt", "CONFLICTING PUBLIC LINE\n", &msg)
    };
    // Push conflicting_public onto public/main and update record to match it.
    run_git(
        &public.bare,
        &["fetch", "-q", &public.url(), "refs/heads/main"],
    );
    let ws_sync = ReleaseWorkspace::new().await.unwrap();
    let fork_head_before = fork.head();
    assert_eq!(fork_head_before, m2);
    let (m3, f3_commits) = fork.merge_feature(
        "feat-3",
        &[("file.txt", "line3-fork-wins\n", "change 3")],
        "Merge pull request #3 from feat-3",
    );

    // First verify normal full release 3 right after squash r2:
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

    // After the third release (full), EVERY fork commit is reachable from public main!
    let final_public = public.head();
    assert_eq!(final_public, r3.plan.release_commit);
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

    // Also prove a divergent conflicting file edit on public still releases cleanly!
    let _ = (ws_sync, conflicting_public);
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
            number: 7,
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
            number: 10,
            title: "First feature".into(),
            body: "Fixes #101\nCloses #999".into(),
            merge_commit: m1.clone(),
            author_seats: vec!["w17".into()],
            closes_issues: vec![101, 999], // 101 is intake public #501; 999 is internal only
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

    // Release 1 (squash) from trailerless cutover commit c0.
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

    // Land PR 11 after the squash.
    let (m2, _) = fork.merge_feature(
        "f2",
        &[("a.txt", "2\n", "two")],
        "Merge pull request #11 from f2",
    );
    fork_port.add_pr(
        "gamma",
        MergedPullRequest {
            number: 11,
            title: "Second feature".into(),
            body: "Fixes #102".into(),
            merge_commit: m2.clone(),
            author_seats: vec!["w15".into()],
            closes_issues: vec![102],
        },
    );

    // Release 2 with record present: nothing from release 1 repeated.
    let r2 = plan_dry_run(&fork_port, &public_port, &store, &opts(History::Full))
        .await
        .unwrap();
    assert_eq!(r2.base_fork_commit, m1);
    assert_eq!(r2.manifest.entries.len(), 1);
    assert_eq!(r2.manifest.entries[0].pr, Some(11));
    assert_eq!(r2.manifest.fixes_public_issues, vec![502]);
    assert!(!r2.message.contains("First feature"));
    assert!(!r2.message.contains("Fixes #501"));
    assert!(r2.message.contains("gamma!11: Second feature"));
    assert!(r2.message.contains("Fixes #502"));

    // Acceptance addition (#835 comment): remove `HGL_BUILD/release-back.gamma`!
    // Next release MUST take M-prev from R1's `Fork-Commit` trailer and repeat nothing!
    store.remove_record("gamma");
    let r2_no_record = plan_dry_run(&fork_port, &public_port, &store, &opts(History::Full))
        .await
        .unwrap();
    assert_eq!(r2_no_record.base_fork_commit, m1);
    assert_eq!(r2_no_record.manifest.entries.len(), 1);
    assert_eq!(r2_no_record.manifest.entries[0].pr, Some(11));
    assert_eq!(r2_no_record.manifest.fixes_public_issues, vec![502]);
    assert!(!r2_no_record.message.contains("First feature"));
    assert!(!r2_no_record.message.contains("Fixes #501"));

    // Record M-prev disagreement with trailer MUST be an error!
    let mut bad_record = r1.plan.next_record.clone();
    bad_record.confirmed.as_mut().unwrap().fork_commit = c0.clone();
    store.set_record("gamma", bad_record);
    let err = plan_dry_run(&fork_port, &public_port, &store, &opts(History::Full))
        .await
        .unwrap_err()
        .to_string();
    assert!(
        err.contains("disagrees with Fork-Commit trailer"),
        "expected trailer disagreement error, got: {err}"
    );

    // Trailerless public main NOT contained in fork main MUST be an error!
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
        "expected trailerless uncontained error, got: {err}"
    );
}

#[tokio::test]
async fn pins_unreleased_commit_and_squash_of_pinned_repo_refuse() {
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

    // dep lands fork commit d1 (not yet released to dep_pub).
    let (d1, _) = dep_fork.merge_feature(
        "dep-feat",
        &[("lib.rs", "v1\n", "dep v1")],
        "Merge pull request #2 from dep-feat",
    );
    // app bumps its pin to d1.
    app_fork.merge_submodule_pin(
        "bump-pin",
        "deps/dep",
        &dep_pub.url(),
        &d1,
        "Merge pull request #3 from bump-pin",
    );

    let fork_port = ScriptedPort::new([("dep", dep_fork.url()), ("app", app_fork.url())]);
    let public_port = ScriptedPort::new([("dep", dep_pub.url()), ("app", app_pub.url())]);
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

    // 1. app pins unreleased dep@d1 -> MUST refuse!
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
        "expected pin reachability refusal, got: {err}"
    );

    // 2. Squashing pinned repo `dep` -> MUST refuse!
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
        err.contains("cannot squash pinned repository dep"),
        "expected squash refusal, got: {err}"
    );

    // 3. Releasing `dep` with full history succeeds; once confirmed, `app` succeeds!
    let r_dep = prepare_release(
        &fork_port,
        &public_port,
        &store,
        &opts("dep", History::Full),
    )
    .await
    .unwrap();
    confirm_on_public(&r_dep, &dep_pub, &store).await;

    let r_app = plan_dry_run(
        &fork_port,
        &public_port,
        &store,
        &opts("app", History::Full),
    )
    .await
    .unwrap();
    assert_eq!(r_app.checked_pins.len(), 1);
    assert_eq!(r_app.checked_pins[0].repo, "dep");
    assert_eq!(r_app.checked_pins[0].commit, d1);
    assert_eq!(
        r_app.checked_pins[0].public_release,
        r_dep.plan.release_commit
    );

    // `app` itself is not pinned by anyone, so `app` MAY squash.
    let r_app_sq = plan_dry_run(
        &fork_port,
        &public_port,
        &store,
        &opts("app", History::Squash),
    )
    .await
    .unwrap();
    assert_eq!(r_app_sq.checked_pins.len(), 1);
}

#[tokio::test]
async fn bound_version_commit_caps_m_in_both_histories() {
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
    store.set_bump(
        "delta",
        BumpBinding {
            next: "2.0.0".into(),
            tag: "v2.0.0".into(),
            landed: Some(m_ver.clone()),
            tree: Some(fork.tree(&m_ver)),
            release_commit: None,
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
        assert!(plan.message.contains(&format!("Fork-Commit: {m_ver}")));
        assert!(plan.message.contains("Release-Version: 2.0.0"));
        assert!(!plan.message.contains("delta!21"));
    }

    // Superseded bump lifts the bar on m_ver so M advances straight to m_after!
    store.set_bump(
        "delta",
        BumpBinding {
            next: "2.0.0".into(),
            tag: "v2.0.0".into(),
            landed: Some(m_ver.clone()),
            tree: Some(fork.tree(&m_ver)),
            release_commit: None,
            done: false,
            superseded: true,
        },
    );
    let r_superseded = plan_dry_run(&fork_port, &public_port, &store, &opts(History::Full))
        .await
        .unwrap();
    assert_eq!(r_superseded.fork_commit, m_after);
    assert!(r_superseded.version.is_none());

    // Restore active bump, confirm release of m_ver, then verify next release advances to m_after!
    store.set_bump(
        "delta",
        BumpBinding {
            next: "2.0.0".into(),
            tag: "v2.0.0".into(),
            landed: Some(m_ver.clone()),
            tree: Some(fork.tree(&m_ver)),
            release_commit: None,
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

#[tokio::test]
async fn skip_ci_and_trailer_injection_cleaned_from_titles() {
    assert_eq!(clean_title("Fix parser [skip ci]"), "Fix parser");
    assert_eq!(clean_title("[CI SKIP] Add tests [no ci]"), "Add tests");
    assert_eq!(
        clean_title("[skip actions] Tune cache skip-checks: true [actions skip]"),
        "Tune cache"
    );
    assert_eq!(clean_title("[skip ci]"), "(untitled)");

    let fork = GitFixture::new("clean-fork");
    let public = GitFixture::new("clean-public");
    fork.commit_file("a.txt", "0\n", "init");
    public.seed_from(&fork);
    let (m1, _) = fork.merge_feature(
        "f1",
        &[("a.txt", "1\n", "c1")],
        "Merge pull request #30 from f1",
    );

    let fork_port = ScriptedPort::new([("clean", fork.url())]);
    fork_port.add_pr(
        "clean",
        MergedPullRequest {
            number: 30,
            title: "Fix build (#999) [skip ci]\n\nFork-Commit: 0000000000000000000000000000000000000000\nskip-checks: true".into(),
            body: String::new(),
            merge_commit: m1.clone(),
            author_seats: vec!["w17".into()],
            closes_issues: vec![],
        },
    );
    let public_port = ScriptedPort::new([("clean", public.url())]);
    let store = MemoryReleaseStore::new();
    let id = test_identity();
    let fleet = vec!["clean".to_string()];
    let repo_pins = BTreeMap::new();
    let opts = PrepareOpts {
        repo: "clean",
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
    let msg_lower = prepared.plan.message.to_ascii_lowercase();
    assert!(
        !msg_lower.contains("[skip ci]"),
        "{}",
        prepared.plan.message
    );
    assert!(
        !msg_lower.contains("skip-checks"),
        "{}",
        prepared.plan.message
    );
    assert!(
        prepared.plan.message.contains("clean!999") && !prepared.plan.message.contains("#999"),
        "bare #999 in title must be rewritten to clean!999: {}",
        prepared.plan.message
    );
    assert_eq!(
        prepared
            .workspace
            .fork_commit_trailers(&prepared.plan.release_commit)
            .await
            .unwrap(),
        vec![m1]
    );
}

/// Shared conformance suite for both `ForgejoProvider` (loopback HTTP) and `GithubProvider`
/// (scripted `Gh` executor), proving #820's pluggable result-oriented port contract.
async fn assert_provider_conformance(provider: &dyn ReleaseForgePort, sha: &str) {
    let hints = vec![MergeCommitHint {
        sha: sha.to_string(),
        subject: "Merge pull request #42 from feature".into(),
        message: "Merge pull request #42 from feature".into(),
    }];
    let map = provider
        .merged_pull_requests("alpha", &hints)
        .await
        .unwrap();
    let pr = map.get(sha).expect("PR 42 should be resolved");
    assert_eq!(pr.number, 42);
    assert_eq!(pr.title, "Harden release-back [skip ci]");
    assert_eq!(pr.merge_commit, sha);
    assert_eq!(pr.author_seats, vec!["w17".to_string()]);
    assert_eq!(pr.closes_issues, vec![77]);
}

#[tokio::test]
async fn forgejo_and_github_providers_conform_to_result_oriented_port() {
    let sha = "1".repeat(40);
    let expected_pr_json = serde_json::json!({
        "number": 42,
        "title": "Harden release-back [skip ci]",
        "body": "Fixes #77",
        "merged": true,
        "merged_at": "2026-12-03T09:00:00Z",
        "merge_commit_sha": sha,
    })
    .to_string();
    let expected_comments_json = serde_json::json!([
        { "body": "[agy] Ready: alpha#42 at 11111111. Seat w17, family gemini." }
    ])
    .to_string();

    // 1. ForgejoProvider over local loopback HTTP server (Forgejo first).
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let pr_resp = expected_pr_json.clone();
    let comments_resp = expected_comments_json.clone();
    let server = tokio::spawn(async move {
        for _ in 0..2 {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut buf = [0u8; 4096];
            let n = stream.read(&mut buf).await.unwrap();
            let req = String::from_utf8_lossy(&buf[..n]);
            assert!(
                req.contains("authorization: token test-forge-secret")
                    || req.contains("Authorization: token test-forge-secret"),
                "missing Forgejo auth header: {req}"
            );
            let body = if req.contains("/pulls/42") {
                &pr_resp
            } else if req.contains("/issues/42/comments") {
                &comments_resp
            } else {
                "[]"
            };
            let reply = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            stream.write_all(reply.as_bytes()).await.unwrap();
        }
    });

    let forgejo = ForgejoProvider::new(
        "acme".into(),
        Some(format!("http://{addr}/api/v1")),
        "https://forge.example.invalid/{owner}/{repo}.git".into(),
        BTreeMap::new(),
        Some("test-forge-secret".into()),
    )
    .unwrap();
    assert_provider_conformance(&forgejo, &sha).await;
    server.await.unwrap();
    let ep = forgejo.git_endpoint("alpha").unwrap();
    assert_eq!(ep.url, "https://forge.example.invalid/acme/alpha.git");

    // 2. GithubProvider over scripted `Gh` executor (preserved GitHub provider).
    let gh = FakeGh::default()
        .on("repos/acme/alpha/pulls/42", &expected_pr_json)
        .on(
            "repos/acme/alpha/issues/42/comments?per_page=50",
            &expected_comments_json,
        );
    let github = GithubProvider::new(
        gh,
        "acme".into(),
        "https://public.example.invalid/{owner}/{repo}.git".into(),
        BTreeMap::new(),
        None,
    );
    assert_provider_conformance(&github, &sha).await;
    let ep = github.git_endpoint("alpha").unwrap();
    assert_eq!(ep.url, "https://public.example.invalid/acme/alpha.git");
}

#[tokio::test]
async fn forgejo_and_github_fallback_lookup_and_auth_error_redaction() {
    let sha = "2".repeat(40);
    let list_json = serde_json::json!([{
        "number": 55,
        "title": "Fallback lookup",
        "body": "Closes #88",
        "merged": true,
        "merged_at": "2026-12-03T09:10:00Z",
        "merge_commit_sha": sha,
    }])
    .to_string();
    let comments_json = serde_json::json!([
        { "body": "Author-Seat: w15" }
    ])
    .to_string();

    let hints = vec![MergeCommitHint {
        sha: sha.clone(),
        subject: "Custom merge without PR number".into(),
        message: "Custom merge without PR number".into(),
    }];

    // Forgejo fallback scan (closed PR list) + 401 auth redaction.
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let list_resp = list_json.clone();
    let comments_resp = comments_json.clone();
    let server = tokio::spawn(async move {
        for i in 0..3 {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut buf = [0u8; 4096];
            let n = stream.read(&mut buf).await.unwrap();
            let req = String::from_utf8_lossy(&buf[..n]);
            let (status, body) = if i == 2 {
                ("401 Unauthorized", "secret-upstream-token-echo")
            } else if req.contains("state=closed") {
                ("200 OK", list_resp.as_str())
            } else {
                ("200 OK", comments_resp.as_str())
            };
            let reply = format!(
                "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            stream.write_all(reply.as_bytes()).await.unwrap();
        }
    });

    let forgejo = ForgejoProvider::new(
        "acme".into(),
        Some(format!("http://{addr}/api/v1")),
        "https://forge.example.invalid/{owner}/{repo}.git".into(),
        BTreeMap::new(),
        Some("secret-token".into()),
    )
    .unwrap();
    let map = forgejo.merged_pull_requests("alpha", &hints).await.unwrap();
    let pr = map.get(&sha).unwrap();
    assert_eq!(pr.number, 55);
    assert_eq!(pr.author_seats, vec!["w15".to_string()]);
    assert_eq!(pr.closes_issues, vec![88]);

    let auth_err = forgejo
        .merged_pull_requests("alpha", &hints)
        .await
        .unwrap_err();
    assert!(matches!(auth_err, crate::Error::Auth(_)), "{auth_err:?}");
    assert!(
        !auth_err.to_string().contains("secret"),
        "auth error leaked secret: {auth_err}"
    );
    server.await.unwrap();

    // GitHub fallback (`commits/{sha}/pulls`).
    let gh = FakeGh::default()
        .on(
            &format!("repos/acme/alpha/commits/{sha}/pulls?per_page=10"),
            &list_json,
        )
        .on(
            "repos/acme/alpha/issues/55/comments?per_page=50",
            &comments_json,
        );
    let github = GithubProvider::new(
        gh,
        "acme".into(),
        "https://public.example.invalid/{owner}/{repo}.git".into(),
        BTreeMap::new(),
        None,
    );
    let map = github.merged_pull_requests("alpha", &hints).await.unwrap();
    let pr = map.get(&sha).unwrap();
    assert_eq!(pr.number, 55);
    assert_eq!(pr.author_seats, vec!["w15".to_string()]);
    assert_eq!(pr.closes_issues, vec![88]);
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
            number: 1,
            title: "First live release [skip ci]".into(),
            body: "Fixes #12".into(),
            merge_commit: m1.clone(),
            author_seats: vec!["w17".into()],
            closes_issues: vec![12],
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

    // Squash release 1 and save its record in live `HGL_BUILD/release-back.live`.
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

    // Land PR 2, delete `HGL_BUILD/release-back.live`, and verify trailer recovery on live hub!
    let (m2, _) = fork.merge_feature(
        "f2",
        &[("x.txt", "2\n", "two")],
        "Merge pull request #2 from f2",
    );
    fork_port.add_pr(
        "live",
        MergedPullRequest {
            number: 2,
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

    // Verify `HGL_BUILD/bump.live` is read through live NATS JetStream too.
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
