use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

#[cfg(feature = "integration-tests")]
use hgl_ai_bus::Bus;
use serde_json::{Value, json};

use crate::bot::Comment;
use crate::exec::{self, Gh, LandingWrite, MergeRequest, Output, fake::FakeGh};
use crate::forge::github::{APPROVAL_BODY, COMPARE_FILE_LIMIT, GithubForge};
use crate::forge::{
    self, ChangedPath, CheckRun, CommitMeta, DiffFileStat, Forge, ForgeProvider, IssueRef,
    LabelHistoryEntry, LandingAttempt, LandingChecks, LandingPullSnapshot, LandingTarget,
    MergePoll, NoLandingChecks, OpenPrHead, PrFile, PullRequest, PullReview, PullTimes,
    ResolvedRepo, ReviewThread, ReviewThreadComment, RoleCredential, TierIssue, TierPullSnapshot,
};
use crate::gate::{self, Kind, Opts};
use crate::guard::Guard;
#[cfg(feature = "integration-tests")]
use crate::intent::{self, Lander};
#[cfg(feature = "integration-tests")]
use crate::land::{self, LandOpts};
#[cfg(feature = "integration-tests")]
use crate::lock::LandLock;
use crate::merge::{self, Asked, Merge, PollSchedule, Stop, Submission};
#[cfg(feature = "integration-tests")]
use crate::progress::{self, Progress};
use crate::testutil::{fixture, settings, without_receipts};
use crate::tier;
use crate::{Error, Result};

const HEAD: &str = "1f461fa77bba922fe81383df4c475feb58b7c233";
const OTHER_HEAD: &str = "2222222222222222222222222222222222222222";
const MAIN: &str = "0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a";
const MOVED_MAIN: &str = "3333333333333333333333333333333333333333";
const MERGE_SHA: &str = "01e99ea5e46457bac035ca8a2699b6b6575b32ed";

/// Strip `#[cfg(test)] mod tests { ... }` from a source file so static boundary tests
/// check production code only.
fn non_test_source(rel: &str) -> String {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join(rel);
    let src = std::fs::read_to_string(&path)
        .unwrap_or_else(|e| panic!("reading {}: {e}", path.display()));
    let markers = [
        "#[cfg(test)]\nmod tests",
        "#[cfg(test)]\r\nmod tests",
        "#[cfg(all(test, feature = \"integration-tests\"))]\nmod tests",
        "#[cfg(all(test, feature = \"integration-tests\"))]\r\nmod tests",
    ];
    if let Some(idx) = markers.iter().filter_map(|m| src.find(m)).min() {
        src[..idx].to_owned()
    } else {
        src
    }
}

/// Extract production read paths from `src/tier.rs` (excluding `label_ready`, whose label
/// writes are in slice 2c / #831).
fn tier_read_source() -> String {
    let src = non_test_source("src/tier.rs");
    let start = src
        .find("pub(crate) async fn label_ready")
        .expect("label_ready present in tier.rs");
    let end = src
        .find("async fn check_ready_hold")
        .expect("check_ready_hold present in tier.rs");
    format!("{}\n{}", &src[..start], &src[end..])
}

/// Write a temporary mode-0600 credential file for tests.
fn write_secret_file(dir: &Path, name: &str, token: &str) -> PathBuf {
    let path = dir.join(name);
    std::fs::write(&path, format!("{token}\n")).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
    }
    path
}

/// Acceptance (#829): no moved module builds a `gh` argument list, GraphQL query, direct
/// provider constructor, provider-kind branch, HTTP error parse, provider file limit, or
/// hard-coded GitHub URL outside the adapter.
#[test]
fn moved_modules_have_no_gh_args_or_graphql_outside_adapter() {
    let moved_files = [
        "src/gate.rs",
        "src/gate/owner_questions.rs",
        "src/gate/signoff.rs",
        "src/gate/stack.rs",
        "src/land.rs",
        "src/landing.rs",
        "src/merge.rs",
    ];
    let forbidden = [
        "\"repos/",
        "repos/{",
        "reviewThreads",
        "closingIssuesReferences",
        "merge-async",
        "update-branch",
        "exec::get(",
        "exec::get_list(",
        "exec::get_pages(",
        "exec::get_raw(",
        "exec::write(",
        "exec::write_json(",
        "exec::graphql(",
        "exec::graphql_at(",
        "gh_write(",
        "gh_write_json(",
        "MergeRequest::",
        "LandingWrite::",
        "GithubForge::",
        "Adapter::Github",
        "ForgeProvider::Github",
        "ForgeProvider::Forgejo",
        "http_status(",
        "\"HTTP 404",
        "\"HTTP 409",
        "\"HTTP 422",
        "COMPARE_FILE_LIMIT",
        "APPROVAL_BODY",
        "per_page=",
        "https://github.com",
        "https://api.github.com",
    ];
    let mut violations = Vec::new();
    for file in moved_files {
        let body = non_test_source(file);
        for (line_no, line) in body.lines().enumerate() {
            let trimmed = line.trim();
            if trimmed.starts_with("//") {
                continue;
            }
            for needle in forbidden {
                if line.contains(needle) {
                    violations.push(format!("{file}:{}: forbidden `{needle}`", line_no + 1));
                }
            }
        }
    }
    let tier_reads = tier_read_source();
    for (line_no, line) in tier_reads.lines().enumerate() {
        let trimmed = line.trim();
        if trimmed.starts_with("//") {
            continue;
        }
        for needle in forbidden {
            if line.contains(needle) {
                violations.push(format!(
                    "src/tier.rs (reads) line {}: forbidden `{needle}`",
                    line_no + 1
                ));
            }
        }
    }
    assert!(
        violations.is_empty(),
        "moved modules must call Forge instead of building gh/GraphQL/HTTP/provider details:\n{}",
        violations.join("\n")
    );
}

/// Acceptance (#829): the port's types carry no GitHub-only notions or hard-coded hosts.
#[test]
fn forge_port_carries_no_github_only_notions() {
    let port = non_test_source("../forge/src/forge.rs");
    for forbidden in [
        "node_id",
        "endCursor",
        "hasNextPage",
        "supports_graphql",
        "serde_json::Value",
        "https://github.com",
        "https://api.github.com",
    ] {
        assert!(
            !port.contains(forbidden),
            "crates/forge/src/forge.rs must not contain GitHub-only notion `{forbidden}`"
        );
    }
}

/// Finding 3 (re-review): `ReadOnly` must preserve HTTP method enforcement and never
/// misclassify a REST write ending in `/graphql` (or an unverified query) as read-only.
#[tokio::test]
async fn read_only_enforces_http_method_and_verified_graphql_query() {
    let args = |xs: &[&str]| xs.iter().map(|s| (*s).to_owned()).collect::<Vec<_>>();
    // Genuine single-operation GraphQL queries on default `"graphql"` endpoint are allowed
    // (with no `--hostname` or explicit `--hostname github.com`), while binding `--hostname`
    // to another host or repeating `--hostname` is refused.
    assert!(exec::is_read_only(&args(&[
        "api",
        "graphql",
        "--include",
        "-f",
        "query=query ReviewThreads($owner: String!) { viewer { login } }",
    ])));
    assert!(exec::is_read_only(&args(&[
        "api",
        "--hostname",
        "github.com",
        "graphql",
        "-f",
        "query={ viewer { login } }",
    ])));
    assert!(!exec::is_read_only(&args(&[
        "api",
        "--hostname",
        "other.example",
        "graphql",
        "-f",
        "query=query { viewer { login } }",
    ])));
    assert!(!exec::is_read_only(&args(&[
        "api",
        "--hostname=other.example",
        "graphql",
        "-f",
        "query=query { viewer { login } }",
    ])));
    assert!(!exec::is_read_only(&args(&[
        "api",
        "--hostname",
        "github.com",
        "--hostname",
        "other.example",
        "graphql",
        "-f",
        "query=query { viewer { login } }",
    ])));
    // Raw `gh api` GraphQL calls on arbitrary URL path suffixes are refused (resolved
    // non-default GraphQL endpoints must go through `Gh::graphql_read_with_token`).
    assert!(!exec::is_read_only(&args(&[
        "api",
        "https://ghe.example.test/enterprise/api/graphql",
        "--include",
        "-f",
        "query=query { viewer { login } }",
    ])));
    assert!(!exec::is_read_only(&args(&[
        "api",
        "https://ghe.example.test/service/graphql",
        "--include",
        "-f",
        "query=query { viewer { login } }",
    ])));
    // Multi-operation documents, operationName overrides, -F file fields, mutations,
    // subscriptions, unrecognized/attached option forms, duplicate --method, --input,
    // and REST write methods on /graphql paths are all refused.
    assert!(!exec::is_read_only(&args(&[
        "api",
        "graphql",
        "-f",
        "query=mutation { addComment { id } }",
    ])));
    assert!(!exec::is_read_only(&args(&[
        "api",
        "graphql",
        "-f",
        "query=subscription { updates { id } }",
    ])));
    assert!(!exec::is_read_only(&args(&[
        "api",
        "graphql",
        "-f",
        "query=query Read { viewer { login } } mutation Write { deleteRef { id } }",
        "-f",
        "operationName=Write",
    ])));
    assert!(!exec::is_read_only(&args(&[
        "api",
        "graphql",
        "-f",
        "query=query A { viewer { login } } query B { viewer { login } }",
    ])));
    assert!(!exec::is_read_only(&args(&[
        "api",
        "graphql",
        "-f",
        "query=query Read { viewer { login } }",
        "-f",
        "operationName=Read",
    ])));
    assert!(!exec::is_read_only(&args(&[
        "api",
        "graphql",
        "-F",
        "query=@mutation.gql",
    ])));
    assert!(!exec::is_read_only(&args(&[
        "api",
        "-XDELETE",
        "repos/org/repo/contents/graphql",
    ])));
    assert!(!exec::is_read_only(&args(&[
        "api",
        "-fbody=hi",
        "repos/org/repo/issues/1/comments",
    ])));
    assert!(!exec::is_read_only(&args(&[
        "api",
        "-Fbody=hi",
        "repos/org/repo/issues/1/comments",
    ])));
    assert!(!exec::is_read_only(&args(&[
        "api",
        "-X",
        "POST",
        "-X",
        "GET",
        "repos/org/repo/pulls/1",
    ])));
    assert!(!exec::is_read_only(&args(&[
        "api",
        "-X",
        "DELETE",
        "repos/org/repo/contents/graphql",
    ])));
    assert!(!exec::is_read_only(&args(&[
        "api",
        "-X",
        "PUT",
        "https://ghe.example.test/api/v3/repos/org/repo/contents/graphql",
        "-f",
        "content=abc",
    ])));
    assert!(!exec::is_read_only(&args(&[
        "api",
        "https://ghe.example.test/api/v3/repos/org/repo/graphql",
        "-f",
        "query=query { x }",
    ])));
    assert!(!exec::is_read_only(&args(&[
        "api",
        "graphql",
        "--input",
        "-",
        "-f",
        "query=query { x }",
    ])));

    // ReadOnly also refuses any exec call carrying stdin.
    let ro_stdin = exec::ReadOnly(FakeGh::default().on("", "{}"));
    assert!(
        ro_stdin
            .exec(
                args(&["api", "repos/org/repo/pulls/1"]),
                Some(b"{}".to_vec())
            )
            .await
            .is_err()
    );

    // Adapter's own review_threads read on a configured `/service/v3` API base targets
    // `/service/graphql` through `ReadOnly` bound to the resolved endpoint, and succeeds.
    let resolved_service = ResolvedRepo::new(
        "beta",
        ForgeProvider::Github,
        "org-beta",
        "https://ghe.example.test/service",
        "https://ghe.example.test/service/v3",
        "https://ghe.example.test/service/org-beta/beta.git",
    );
    let inner = FakeGh::default().on(
        "https://ghe.example.test/service/graphql",
        r#"{"data":{"repository":{"pullRequest":{"reviewThreads":{"pageInfo":{"hasNextPage":false},"nodes":[]}}}}}"#,
    );
    let ro = exec::ReadOnly(inner);
    let forge =
        GithubForge::from_resolved(&ro, resolved_service.clone(), RoleCredential::default())
            .unwrap();
    let threads = forge.review_threads("beta", 7).await.unwrap();
    assert!(threads.is_empty());

    // ReadOnly::graphql_read_with_token rejects multi-operation queries and operationName vars.
    let ep = exec::GraphqlEndpoint::for_resolved(&resolved_service).unwrap();
    assert!(
        ro.graphql_read_with_token(
            &ep,
            "query A { viewer { login } } mutation B { x }",
            &[],
            None
        )
        .await
        .is_err()
    );
    assert!(
        ro.graphql_read_with_token(
            &ep,
            "query A { viewer { login } }",
            &[("operationName", "A".into())],
            None
        )
        .await
        .is_err()
    );
}

/// Pure in-memory stub implementing [`Forge`] without touching [`Gh`] or JSON.
struct StubForge {
    resolved: ResolvedRepo,
    pr_res: Mutex<Result<PullRequest>>,
    main: Mutex<String>,
    commit_meta: Mutex<Result<Option<CommitMeta>>>,
    commit_parents: Mutex<Result<Vec<String>>>,
    compare_files_res: Mutex<Result<Vec<String>>>,
    compare_changes_res: Mutex<Result<Vec<ChangedPath>>>,
    pull_diff_stats_res: Mutex<Result<Vec<DiffFileStat>>>,
    checks_res: Mutex<Result<Vec<CheckRun>>>,
    threads_res: Mutex<Result<Vec<ReviewThread>>>,
    closing_issues_res: Mutex<Result<Vec<IssueRef>>>,
    pr_files_res: Mutex<Result<Vec<PrFile>>>,
    landing_pulls: Mutex<Vec<LandingPullSnapshot>>,
    landing_mains: Mutex<Vec<String>>,
    submit_merge_res: Mutex<Result<Submission>>,
    poll_results: Mutex<Vec<Result<MergePoll>>>,
    post_comment_res: Mutex<Result<()>>,
    pr_files_calls: AtomicUsize,
    merge_calls: AtomicUsize,
    poll_calls: AtomicUsize,
    write_calls: AtomicUsize,
}

impl StubForge {
    fn open_pr(number: u64, head: &str) -> PullRequest {
        PullRequest {
            number,
            state: "open".into(),
            merged: false,
            mergeable_state: "CLEAN".into(),
            mergeable: Some(true),
            head: head.into(),
            branch: "codex/829-test".into(),
            head_repo: Some("org-alpha/alpha".into()),
            base: "main".into(),
            draft: false,
            title: "Test PR".into(),
            body: String::new(),
            merge_commit: None,
            url: format!("https://forge-a.example.test/prefix-a/org-alpha/alpha/pull/{number}"),
            review_tier: None,
            merged_at: None,
        }
    }

    #[cfg(feature = "integration-tests")]
    fn merged_pr(number: u64, head: &str, merge_commit: &str) -> PullRequest {
        PullRequest {
            state: "closed".into(),
            merged: true,
            merge_commit: Some(merge_commit.into()),
            ..Self::open_pr(number, head)
        }
    }

    fn snapshot(number: u64, head: &str) -> LandingPullSnapshot {
        LandingPullSnapshot {
            number,
            open: true,
            draft: false,
            base: "main".into(),
            head: head.into(),
        }
    }

    fn ready() -> Self {
        Self {
            resolved: ResolvedRepo::new(
                "alpha",
                ForgeProvider::Github,
                "org-alpha",
                "https://forge-a.example.test/prefix-a",
                "https://forge-a.example.test/prefix-a/api/v3",
                "https://forge-a.example.test/prefix-a/org-alpha/alpha.git",
            ),
            pr_res: Mutex::new(Ok(Self::open_pr(7, HEAD))),
            main: Mutex::new(MAIN.into()),
            commit_meta: Mutex::new(Ok(Some(CommitMeta {
                sha: HEAD.into(),
                tree: Some("9".repeat(40)),
                parents: vec![MAIN.into(), HEAD.into()],
            }))),
            commit_parents: Mutex::new(Ok(vec![MAIN.into()])),
            compare_files_res: Mutex::new(Ok(vec!["crates/x/src/lib.rs".into()])),
            compare_changes_res: Mutex::new(Ok(vec![ChangedPath {
                path: "docs/guide.md".into(),
                previous_path: None,
                status: "modified".into(),
            }])),
            pull_diff_stats_res: Mutex::new(Ok(vec![DiffFileStat {
                path: "docs/guide.md".into(),
                previous_path: None,
                status: "modified".into(),
                additions: 1,
                deletions: 0,
            }])),
            checks_res: Mutex::new(Ok(vec![CheckRun {
                id: 1,
                name: "ci".into(),
                status: "completed".into(),
                conclusion: Some("success".into()),
                commit_status: false,
            }])),
            threads_res: Mutex::new(Ok(Vec::new())),
            closing_issues_res: Mutex::new(Ok(Vec::new())),
            pr_files_res: Mutex::new(Ok(vec![PrFile {
                name: "crates/x/src/lib.rs".into(),
                status: "modified".into(),
            }])),
            landing_pulls: Mutex::new(vec![Self::snapshot(7, HEAD), Self::snapshot(7, HEAD)]),
            landing_mains: Mutex::new(vec![MAIN.into(), MAIN.into()]),
            submit_merge_res: Mutex::new(Ok(Submission {
                asked: Asked::Done(Merge::Merged {
                    uuid: Some("stub-uuid-1".into()),
                }),
                failure: None,
            })),
            poll_results: Mutex::new(Vec::new()),
            post_comment_res: Mutex::new(Ok(())),
            pr_files_calls: AtomicUsize::new(0),
            merge_calls: AtomicUsize::new(0),
            poll_calls: AtomicUsize::new(0),
            write_calls: AtomicUsize::new(0),
        }
    }
}

fn clone_err(e: &Error) -> Error {
    match e {
        Error::Unsupported(op) => Error::Unsupported(op.clone()),
        Error::IncompleteComparison(m) => Error::IncompleteComparison(m.clone()),
        Error::TierComparisonLimit => Error::TierComparisonLimit,
        Error::Response { what, msg } => Error::Response {
            what: what.clone(),
            msg: msg.clone(),
        },
        other => Error::Invalid(other.to_string()),
    }
}

impl Forge for StubForge {
    fn commit_url(&self, repo: &str, head: &str) -> String {
        format!(
            "{}/{}/{repo}/commit/{head}",
            self.resolved.web_base, self.resolved.owner
        )
    }

    fn check_url(&self, repo: &str, head: &str, check: &CheckRun) -> String {
        if check.commit_status || check.id == 0 {
            self.commit_url(repo, head)
        } else {
            format!(
                "{}/{}/{repo}/runs/{}",
                self.resolved.web_base, self.resolved.owner, check.id
            )
        }
    }

    fn pr_files_url(&self, repo: &str, number: u64) -> String {
        format!(
            "{}/{}/{repo}/pull/{number}/files",
            self.resolved.web_base, self.resolved.owner
        )
    }

    async fn pull_times(&self, _repo: &str, _number: u64) -> Result<PullTimes> {
        unimplemented!("no test here reads pull request times")
    }

    async fn fetch_pr(&self, _repo: &str, _number: u64) -> Result<PullRequest> {
        match &*self.pr_res.lock().unwrap() {
            Ok(pr) => Ok(pr.clone()),
            Err(e) => Err(clone_err(e)),
        }
    }

    async fn main_head(&self, _repo: &str) -> Result<String> {
        Ok(self.main.lock().unwrap().clone())
    }

    async fn main_head_if_present(&self, _repo: &str) -> Result<Option<String>> {
        Ok(Some(self.main.lock().unwrap().clone()))
    }

    async fn landing_main_head(&self, _repo: &str) -> Result<String> {
        let mut q = self.landing_mains.lock().unwrap();
        if q.len() > 1 {
            Ok(q.remove(0))
        } else {
            Ok(q.first()
                .cloned()
                .unwrap_or_else(|| self.main.lock().unwrap().clone()))
        }
    }

    async fn commit_parents(&self, _repo: &str, _sha: &str) -> Result<Vec<String>> {
        match &*self.commit_parents.lock().unwrap() {
            Ok(v) => Ok(v.clone()),
            Err(e) => Err(clone_err(e)),
        }
    }

    async fn commit_meta(&self, _repo: &str, _sha: &str) -> Result<Option<CommitMeta>> {
        match &*self.commit_meta.lock().unwrap() {
            Ok(v) => Ok(v.clone()),
            Err(e) => Err(clone_err(e)),
        }
    }

    async fn commits_behind(&self, _repo: &str, _head: &str, _base: &str) -> Result<u64> {
        Ok(0)
    }

    async fn compare_files(&self, _repo: &str, _base: &str, _head: &str) -> Result<Vec<String>> {
        match &*self.compare_files_res.lock().unwrap() {
            Ok(v) => Ok(v.clone()),
            Err(e) => Err(clone_err(e)),
        }
    }

    async fn compare_changes(
        &self,
        _repo: &str,
        _base: &str,
        _head: &str,
    ) -> Result<Vec<ChangedPath>> {
        match &*self.compare_changes_res.lock().unwrap() {
            Ok(v) => Ok(v.clone()),
            Err(e) => Err(clone_err(e)),
        }
    }

    async fn pull_patches(
        &self,
        _repo: &str,
        _number: u64,
        _base: &str,
        _head: &str,
    ) -> Result<Vec<forge::FilePatch>> {
        Err(Error::Unsupported("pull_patches".into()))
    }

    async fn pull_diff_stats(
        &self,
        _repo: &str,
        _number: u64,
        _base: &str,
        _head: &str,
    ) -> Result<Vec<DiffFileStat>> {
        match &*self.pull_diff_stats_res.lock().unwrap() {
            Ok(v) => Ok(v.clone()),
            Err(e) => Err(clone_err(e)),
        }
    }

    async fn pr_files(&self, _repo: &str, _number: u64) -> Result<Vec<PrFile>> {
        self.pr_files_calls.fetch_add(1, Ordering::SeqCst);
        match &*self.pr_files_res.lock().unwrap() {
            Ok(v) => Ok(v.clone()),
            Err(e) => Err(clone_err(e)),
        }
    }

    async fn pr_diff(&self, _repo: &str, _number: u64) -> Result<String> {
        Ok("+fn ok() {}\n".into())
    }

    async fn open_pr_heads(&self, _repo: &str) -> Result<Vec<OpenPrHead>> {
        let head = self
            .pr_res
            .lock()
            .unwrap()
            .as_ref()
            .map(|p| p.head.clone())
            .unwrap_or_else(|_| HEAD.into());
        let number = self
            .pr_res
            .lock()
            .unwrap()
            .as_ref()
            .map(|p| p.number)
            .unwrap_or(7);
        Ok(vec![OpenPrHead { number, head }])
    }

    async fn unlanded_commits(
        &self,
        _repo: &str,
        _base: &str,
        head: &str,
    ) -> Result<BTreeSet<String>> {
        Ok(BTreeSet::from([head.to_owned()]))
    }

    async fn is_ancestor(&self, _repo: &str, _ancestor: &str, _descendant: &str) -> Result<bool> {
        Ok(true)
    }

    async fn review_threads(&self, _repo: &str, _number: u64) -> Result<Vec<ReviewThread>> {
        match &*self.threads_res.lock().unwrap() {
            Ok(v) => Ok(v.clone()),
            Err(e) => Err(clone_err(e)),
        }
    }

    async fn commit_checks(&self, _repo: &str, _head: &str) -> Result<Vec<CheckRun>> {
        match &*self.checks_res.lock().unwrap() {
            Ok(v) => Ok(v.clone()),
            Err(e) => Err(clone_err(e)),
        }
    }

    async fn closing_issues(&self, _repo: &str, _number: u64) -> Result<Vec<IssueRef>> {
        match &*self.closing_issues_res.lock().unwrap() {
            Ok(v) => Ok(v.clone()),
            Err(e) => Err(clone_err(e)),
        }
    }

    async fn verified_closing_issues(&self, _repo: &str, _number: u64) -> Result<Vec<IssueRef>> {
        match &*self.closing_issues_res.lock().unwrap() {
            Ok(v) => Ok(v.clone()),
            Err(e) => Err(clone_err(e)),
        }
    }

    async fn issue_labels(&self, _issue: &IssueRef) -> Result<Option<Vec<String>>> {
        Ok(Some(Vec::new()))
    }

    async fn tier_issue(&self, _issue: &IssueRef) -> Result<Option<TierIssue>> {
        Ok(None)
    }

    async fn label_history(
        &self,
        _issue: &IssueRef,
        _label: &str,
    ) -> Result<Vec<LabelHistoryEntry>> {
        Ok(Vec::new())
    }

    async fn tier_pull(&self, _repo: &str, _number: u64) -> Result<TierPullSnapshot> {
        let pr = self
            .pr_res
            .lock()
            .unwrap()
            .as_ref()
            .cloned()
            .unwrap_or_else(|_| Self::open_pr(7, HEAD));
        Ok(TierPullSnapshot {
            head_sha: pr.head.clone(),
            head_branch: pr.branch.clone(),
            head_repo: pr.head_repo.clone(),
            base_sha: self.main.lock().unwrap().clone(),
            base_branch: pr.base.clone(),
            base_repo: self.resolved.full_name(),
            changed_files: 1,
            labels: Vec::new(),
            author: Some("bot".into()),
            number: Some(pr.number),
            open: Some(true),
            draft: Some(false),
            landing_pr: Some(pr),
        })
    }

    async fn is_version_only_bump(
        &self,
        _repo: &str,
        _base: &str,
        _head: &str,
        _branch: &str,
    ) -> Result<bool> {
        Ok(false)
    }

    async fn is_closed_issue(&self, _repo: &str, _number: u64) -> Result<bool> {
        Ok(false)
    }

    async fn issue_comments(&self, _repo: &str, _number: u64) -> Result<Vec<Comment>> {
        Ok(Vec::new())
    }

    async fn review_activity(
        &self,
        _repo: &str,
        _number: u64,
        _reviews: bool,
    ) -> Result<forge::ReviewActivity> {
        Ok(forge::ReviewActivity::default())
    }

    async fn post_comment(&self, _repo: &str, _number: u64, _body: &str) -> Result<()> {
        self.write_calls.fetch_add(1, Ordering::SeqCst);
        match &*self.post_comment_res.lock().unwrap() {
            Ok(()) => Ok(()),
            Err(e) => Err(clone_err(e)),
        }
    }

    async fn update_branch(&self, _repo: &str, _number: u64, _expected_head: &str) -> Result<()> {
        self.write_calls.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }

    async fn latest_owner_review(&self, _target: &LandingTarget) -> Result<Option<PullReview>> {
        Ok(None)
    }

    async fn landing_pull(&self, _target: &LandingTarget) -> Result<LandingPullSnapshot> {
        let mut q = self.landing_pulls.lock().unwrap();
        if q.len() > 1 {
            Ok(q.remove(0))
        } else {
            Ok(q.first().cloned().unwrap_or_else(|| {
                let pr = self
                    .pr_res
                    .lock()
                    .unwrap()
                    .as_ref()
                    .cloned()
                    .unwrap_or_else(|_| Self::open_pr(7, HEAD));
                Self::snapshot(pr.number, &pr.head)
            }))
        }
    }

    async fn landing_merge_ready(
        &self,
        repo: &str,
        pr: &PullRequest,
        main: &str,
        head: &str,
    ) -> Result<bool> {
        if let Some(sha) = pr.merge_commit.as_deref() {
            let Some(meta) = self.commit_meta(repo, sha).await? else {
                return Ok(false);
            };
            return Ok(matches!(
                meta.parents.as_slice(),
                [base, topic] if base == main && topic == head
            ));
        }
        Ok(pr.mergeable == Some(true) && self.landing_main_head(repo).await? == main)
    }

    async fn merge_at_head<C: LandingChecks>(
        &self,
        target: &LandingTarget,
        main: &str,
        guard: Guard<'_>,
        checks: &C,
    ) -> Result<(Submission, LandingAttempt)> {
        if let Some(why) = checks.check_stack().await? {
            return Ok((
                Submission::new(Asked::Done(Merge::Refused { why, stop: None })),
                LandingAttempt::default(),
            ));
        }
        guard.check_hold("confirming the landing target").await?;
        let pr = self.landing_pull(target).await?;
        if pr.number != target.number
            || !pr.open
            || pr.draft
            || pr.base != "main"
            || pr.head != target.head
            || self.landing_main_head(&target.repo).await? != main
        {
            return Err(crate::invalid(
                "pull request or main changed after the gate",
            ));
        }
        guard
            .confirm_lock("approving or merging the gated head")
            .await?;
        if let Some(why) = checks.check_automatic().await? {
            return Ok((
                Submission::new(Asked::Done(Merge::Refused { why, stop: None })),
                LandingAttempt::default(),
            ));
        }
        checks.before_dispatch().await?;
        self.merge_calls.fetch_add(1, Ordering::SeqCst);
        self.write_calls.fetch_add(1, Ordering::SeqCst);
        let sub = match &*self.submit_merge_res.lock().unwrap() {
            Ok(s) => s.clone(),
            Err(e) => return Err(clone_err(e)),
        };
        Ok((sub, LandingAttempt::default()))
    }

    async fn poll_merge(&self, _repo: &str, _number: u64, _request_id: &str) -> Result<MergePoll> {
        self.poll_calls.fetch_add(1, Ordering::SeqCst);
        let mut q = self.poll_results.lock().unwrap();
        if q.is_empty() {
            Ok(MergePoll::InProgress {
                status: "pending".into(),
            })
        } else {
            q.remove(0)
        }
    }

    // Slice 2b entries this stub cannot satisfy: the 2b conformance cases use their own
    // scripted providers (forge/conformance_2b.rs).
    async fn open_pull_evidence(&self, _repo: &str) -> Result<Vec<forge::OpenPullEvidence>> {
        Err(Error::Unsupported("open_pull_evidence".into()))
    }

    async fn head_commit(&self, _repo: &str, _sha: &str) -> Result<Option<forge::HeadCommit>> {
        Err(Error::Unsupported("head_commit".into()))
    }

    async fn issue(&self, _repo: &str, _number: u64) -> Result<Option<forge::IssueSummary>> {
        Err(Error::Unsupported("issue".into()))
    }

    async fn branch_pulls(
        &self,
        _repo: &str,
        _branch: &str,
        _which: forge::BranchPulls,
    ) -> Result<Vec<forge::BranchPull>> {
        Err(Error::Unsupported("branch_pulls".into()))
    }

    async fn open_pulls(&self, _repo: &str) -> Result<Vec<forge::OpenPull>> {
        Err(Error::Unsupported("open_pulls".into()))
    }

    async fn comment_records(
        &self,
        _repo: &str,
        _number: u64,
    ) -> Result<Vec<forge::CommentRecord>> {
        Err(Error::Unsupported("comment_records".into()))
    }

    async fn pull_identity(&self, _repo: &str, _number: u64) -> Result<forge::PullIdentity> {
        Err(Error::Unsupported("pull_identity".into()))
    }

    async fn merged_pulls_holding(
        &self,
        _repo: &str,
        _sha: &str,
    ) -> Result<Vec<forge::MergedPull>> {
        Err(Error::Unsupported("merged_pulls_holding".into()))
    }

    async fn gitlink(&self, _repo: &str, _path: &str, _rev: &str) -> Result<Option<String>> {
        Err(Error::Unsupported("gitlink".into()))
    }

    async fn file_at(
        &self,
        _repo: &str,
        _path: &str,
        _rev: &str,
    ) -> Result<Option<forge::RepoFile>> {
        Err(Error::Unsupported("file_at".into()))
    }

    async fn config_main_head(&self, _repo: &str) -> Result<String> {
        Err(Error::Unsupported("config_main_head".into()))
    }

    async fn config_commit_parents(&self, _repo: &str, _sha: &str) -> Result<Vec<String>> {
        Err(Error::Unsupported("config_commit_parents".into()))
    }

    async fn moved_past(&self, _repo: &str, _merge: &str, _tip: &str) -> Result<bool> {
        Err(Error::Unsupported("moved_past".into()))
    }

    async fn inline_comments(
        &self,
        _repo: &str,
        _number: u64,
    ) -> Result<Vec<forge::InlineComment>> {
        Err(Error::Unsupported("inline_comments".into()))
    }
}

/// Reusable operation-level conformance cases runnable unchanged against any [`Forge`]
/// provider (scripted GitHub today; Forgejo in slices 3a–3c).
mod conformance {
    use super::*;

    /// PC-1: a moved head is refused both at gate entry and between approval and merge,
    /// with stale approval dismissed and zero merge submissions.
    pub(super) async fn assert_pc1_moved_head_refused<F1: Forge, F2: Forge>(
        gate_forge: &F1,
        race_forge: &F2,
        target: &LandingTarget,
        main: &str,
        moved_head: &str,
    ) {
        let s = without_receipts(settings(), &[target.repo.as_str()]);
        let pr = gate_forge
            .fetch_pr(&target.repo, target.number)
            .await
            .unwrap();
        assert_eq!(pr.head, moved_head);
        let out = gate::evaluate_with_forge(
            gate_forge,
            &s,
            None,
            &target.repo,
            target.number,
            &target.head,
            pr,
            &Opts::default(),
            false,
            None,
            None,
        )
        .await
        .unwrap();
        assert_eq!(out.kind(), Kind::Blocked);
        assert!(out.line.contains("head moved"), "{}", out.line);

        let err = merge::approve_and_merge_with_forge(
            race_forge,
            target,
            main,
            None,
            None,
            tokio::time::Instant::now() + Duration::from_secs(1),
            Duration::from_millis(10),
        )
        .await
        .unwrap_err();
        assert!(
            err.to_string().contains("changed after the gate"),
            "unexpected error: {err}"
        );
    }

    /// PC-1: an advancing `main` between approval and merge refuses before submitting a merge.
    pub(super) async fn assert_pc1_moved_base_refused<F: Forge>(
        forge: &F,
        target: &LandingTarget,
        main: &str,
    ) {
        let err = merge::approve_and_merge_with_forge(
            forge,
            target,
            main,
            None,
            None,
            tokio::time::Instant::now() + Duration::from_secs(1),
            Duration::from_millis(10),
        )
        .await
        .unwrap_err();
        assert!(
            err.to_string().contains("changed after the gate"),
            "unexpected error: {err}"
        );
    }

    /// Malformed parents (two valid SHAs followed by a null entry) must never satisfy
    /// `landing_merge_ready` or decode cleanly.
    pub(super) async fn assert_malformed_parent_refused<F: Forge>(
        forge: &F,
        repo: &str,
        commit_sha: &str,
        main: &str,
        head: &str,
    ) {
        assert!(
            forge.commit_meta(repo, commit_sha).await.is_err(),
            "commit_meta must reject malformed parent entries"
        );
        let mut pr = StubForge::open_pr(7, head);
        pr.merge_commit = Some(commit_sha.to_owned());
        assert!(
            !matches!(
                forge.landing_merge_ready(repo, &pr, main, head).await,
                Ok(true)
            ),
            "landing_merge_ready must never accept a commit with a null parent"
        );
    }

    /// A non-string `previous_filename` must never waive local builds.
    pub(super) async fn assert_malformed_previous_filename_keeps_builds<F: Forge>(
        forge: &F,
        repo: &str,
        base: &str,
        head: &str,
    ) {
        let patterns = [regex::Regex::new(r"^docs/").unwrap()];
        let res = gate::skip_local_verdicts_with_forge(forge, repo, base, head, &patterns).await;
        assert!(
            !matches!(res, Ok(true)),
            "malformed previous_filename must not waive local builds: {res:?}"
        );
    }

    /// Complete gate evidence: multi-page statuses are exhausted, null threads error,
    /// capped comparisons return `IncompleteComparison`, and lagging PRs hit `TierComparisonLimit`.
    pub(super) async fn assert_complete_gate_evidence<
        FChecks: Forge,
        FThreads: Forge,
        FFiles: Forge,
        FChanges: Forge,
        FTier: Forge,
    >(
        checks_forge: &FChecks,
        threads_forge: &FThreads,
        capped_files_forge: &FFiles,
        capped_changes_forge: &FChanges,
        tier_limit_forge: &FTier,
        repo: &str,
    ) {
        let checks = checks_forge.commit_checks(repo, HEAD).await.unwrap();
        assert_eq!(checks.len(), 101, "must exhaust status pagination");
        assert!(
            checks.iter().any(|c| c.name == "ctx-101" && c.failed()),
            "page-2 status failure must be visible"
        );

        assert!(
            threads_forge.review_threads(repo, 7).await.is_err(),
            "null reviewThreads.nodes must error instead of returning Ok([])"
        );

        assert!(
            matches!(
                capped_files_forge.compare_files(repo, MAIN, HEAD).await,
                Err(Error::IncompleteComparison(_))
            ),
            "capped compare_files must return IncompleteComparison"
        );

        assert!(
            matches!(
                capped_changes_forge.compare_changes(repo, MAIN, HEAD).await,
                Err(Error::IncompleteComparison(_))
            ),
            "capped compare_changes must return IncompleteComparison"
        );

        assert!(
            tier_limit_forge
                .pull_diff_stats(repo, 7, MOVED_MAIN, HEAD)
                .await
                .is_err(),
            "incomplete pull_diff_stats must return an error, never a partial list"
        );
    }

    /// Incomplete pages and missing pagination metadata must always error:
    /// empty continuation page, short `total_count`, and missing `pageInfo` on threads/issues.
    pub(super) async fn assert_incomplete_pages_rejected<
        FEmptyCont: Forge,
        FShortTotal: Forge,
        FNoThreadPageInfo: Forge,
        FNoIssuePageInfo: Forge,
    >(
        empty_cont_forge: &FEmptyCont,
        short_total_forge: &FShortTotal,
        no_thread_page_info_forge: &FNoThreadPageInfo,
        no_issue_page_info_forge: &FNoIssuePageInfo,
        repo: &str,
    ) {
        assert!(
            empty_cont_forge.commit_checks(repo, HEAD).await.is_err(),
            "empty continuation page on commit status must fail closed"
        );
        assert!(
            short_total_forge.commit_checks(repo, HEAD).await.is_err(),
            "status/check response shorter than total_count must fail closed"
        );
        assert!(
            no_thread_page_info_forge
                .review_threads(repo, 7)
                .await
                .is_err(),
            "review_threads without pageInfo must fail closed"
        );
        assert!(
            no_issue_page_info_forge
                .closing_issues(repo, 7)
                .await
                .is_err(),
            "closing_issues without pageInfo must fail closed"
        );
    }

    /// Foreign-origin or out-of-prefix pagination continuations must error and stop before
    /// issuing a second request.
    pub(super) async fn assert_continuation_rejected<F: Forge>(
        forge: &F,
        repo: &str,
        number: u64,
        calls_made: impl Fn() -> usize,
        label: &str,
    ) {
        assert!(
            forge.pr_files(repo, number).await.is_err(),
            "{label}: continuation must be rejected"
        );
        assert_eq!(
            calls_made(),
            1,
            "{label}: must stop before a second request"
        );
    }

    /// An unsupported `poll_merge` stops immediately (one call, zero retries) while
    /// preserving the operation name and submitted merge UUID.
    pub(super) async fn assert_unsupported_poll_stops_immediately<F: Forge>(
        forge: &F,
        repo: &str,
        number: u64,
        uuid: &str,
    ) {
        let res = merge::poll_on(
            forge,
            None,
            repo,
            number,
            uuid,
            "pending".into(),
            PollSchedule::Ticks(0..3),
        )
        .await;
        match res {
            Merge::Pending {
                uuid: Some(id),
                stop: Some(Stop::Unsupported(op)),
                ..
            } => {
                assert_eq!(id, uuid);
                assert_eq!(op, "poll_merge");
            }
            other => panic!("expected Pending with Stop::Unsupported(poll_merge), got {other:?}"),
        }
    }

    /// Provider-independent live JetStream conformance: an unsupported `fetch_pr` refuses
    /// `merge_locked_with_forge` (x2) and `land_locked_with_forge` (x2) with zero writes and
    /// emits exactly ONE deduplicated controller alert naming `fetch_pr`.
    #[cfg(feature = "integration-tests")]
    pub(super) async fn assert_unsupported_entry_refuses_and_alerts_once<F: Forge>(
        forge: &F,
        bus: &Bus,
        s: &crate::Settings,
        repo: &str,
        number: u64,
        writes_made: impl Fn() -> usize,
    ) {
        let dummy_gh = FakeGh::default();
        let opts = LandOpts {
            timeout: Duration::from_secs(5),
            interval: Duration::from_millis(10),
            sync_pins: false,
            ..LandOpts::default()
        };
        let lock = LandLock::acquire(bus, repo, "conformance-entry", Duration::from_secs(5))
            .await
            .unwrap();
        for _ in 0..2 {
            let err = land::merge_locked_with_forge(
                forge, &dummy_gh, s, bus, repo, number, HEAD, &opts, &lock,
            )
            .await
            .unwrap_err();
            assert!(
                matches!(err, Error::Unsupported(ref op) if op == "fetch_pr"),
                "merge_locked_with_forge must preserve Unsupported(fetch_pr): {err}"
            );
        }
        for _ in 0..2 {
            let err = land::land_locked_with_forge(
                forge, &dummy_gh, s, bus, repo, number, HEAD, &opts, &lock, None,
            )
            .await
            .unwrap_err();
            assert!(
                matches!(err, Error::Unsupported(ref op) if op == "fetch_pr"),
                "land_locked_with_forge must preserve Unsupported(fetch_pr): {err}"
            );
        }
        lock.release().await;
        assert_eq!(writes_made(), 0, "must refuse before any forge write");
        let (notes, _) = bus
            .read_page(std::slice::from_ref(&s.controller), 1, 100)
            .await
            .unwrap();
        let alerts: Vec<_> = notes
            .iter()
            .filter(|n| n.note.body.contains("fetch_pr") && n.note.issue == number)
            .collect();
        assert_eq!(
            alerts.len(),
            1,
            "controller must receive exactly one deduplicated alert for fetch_pr: {notes:?}"
        );
    }

    /// Provider-independent live JetStream conformance: an unsupported `poll_merge` after an
    /// accepted merge stops on the first poll, retains the submitted merge intent in JetStream
    /// for reconciliation, and emits exactly ONE deduplicated controller alert.
    #[cfg(feature = "integration-tests")]
    #[allow(clippy::too_many_arguments)]
    pub(super) async fn assert_unsupported_poll_retains_intent_and_alerts_once<F: Forge>(
        forge: &F,
        bus: &Bus,
        s: &crate::Settings,
        repo: &str,
        number: u64,
        expected_uuid: &str,
        polls_made: impl Fn() -> usize,
    ) {
        let dummy_gh = FakeGh::default();
        let mut opts = LandOpts {
            timeout: Duration::from_secs(5),
            interval: Duration::from_millis(10),
            sync_pins: false,
            ..LandOpts::default()
        };
        opts.gate.merge_poll_ticks = Some(3);
        let lock = LandLock::acquire(bus, repo, "conformance-poll", Duration::from_secs(5))
            .await
            .unwrap();
        let err = land::merge_locked_with_forge(
            forge, &dummy_gh, s, bus, repo, number, HEAD, &opts, &lock,
        )
        .await
        .unwrap_err();
        lock.release().await;
        assert!(
            matches!(err, Error::Unsupported(ref op) if op == "poll_merge"),
            "unsupported poll must preserve Unsupported(poll_merge): {err}"
        );
        assert_eq!(
            polls_made(),
            1,
            "unsupported poll must stop immediately instead of retrying 3 times"
        );
        let saved = progress::read(bus, repo, number)
            .await
            .unwrap()
            .expect("submitted merge intent must be retained for reconciliation");
        assert!(saved.sent, "submitted merge must stay marked sent");
        assert_eq!(saved.uuid.as_deref(), Some(expected_uuid));

        let (notes, _) = bus
            .read_page(std::slice::from_ref(&s.controller), 1, 100)
            .await
            .unwrap();
        let alerts: Vec<_> = notes
            .iter()
            .filter(|n| n.note.body.contains("poll_merge") && n.note.issue == number)
            .collect();
        assert_eq!(
            alerts.len(),
            1,
            "controller must receive exactly one alert for poll_merge: {notes:?}"
        );
    }

    /// Provider-independent live JetStream conformance: an unsupported post-merge operation
    /// (`post_comment`) returns a resumable `Partial` outcome, keeps the merged record with
    /// the outstanding comment step intact, and emits exactly ONE deduplicated alert across
    /// repeated retries.
    #[cfg(feature = "integration-tests")]
    pub(super) async fn assert_unsupported_post_merge_preserves_partial_and_alerts_once<
        F: Forge,
    >(
        forge: &F,
        bus: &Bus,
        s: &crate::Settings,
        repo: &str,
        number: u64,
    ) {
        let dummy_gh = FakeGh::default();
        let opts = LandOpts {
            timeout: Duration::from_secs(5),
            interval: Duration::from_millis(10),
            sync_pins: false,
            notify: false,
            comment: true,
            ..LandOpts::default()
        };
        let lock = LandLock::acquire(bus, repo, "conformance-post-merge", Duration::from_secs(5))
            .await
            .unwrap();
        // Seed a merged landing record where only COMMENT remains so after_merge calls post_comment.
        let mut seeded = Progress::recorded(HEAD, Some(MERGE_SHA)).of(Lander::Controller);
        seeded.branch = Some("codex/829-test".into());
        seeded.mark(progress::LANDED_LOG);
        seeded.mark(progress::MAIN);
        seeded.mark(progress::CONFIG);
        seeded.mark(progress::NOTES);
        seeded.landed_body = Some(format!("[claude] Landed {repo}#{number} at {MERGE_SHA}\n"));
        seeded.task = Some(number);
        intent::change(
            bus,
            &lock,
            repo,
            number,
            &intent::Change::Write(Box::new(seeded)),
        )
        .await
        .unwrap();

        for attempt in 0..2 {
            let landing = land::merge_locked_with_forge(
                forge, &dummy_gh, s, bus, repo, number, HEAD, &opts, &lock,
            )
            .await
            .unwrap_or_else(|e| {
                panic!("attempt {attempt}: post-merge unsupported must preserve Partial, got {e}")
            });
            assert_eq!(
                landing.outcome.kind(),
                Kind::Partial,
                "post-merge unsupported must return Partial: {}",
                landing.outcome.line
            );
            assert!(
                landing.outcome.line.contains("post_comment"),
                "Partial line must report post_comment: {}",
                landing.outcome.line
            );
        }
        lock.release().await;

        let kept = progress::read(bus, repo, number)
            .await
            .unwrap()
            .expect("merged record must stay intact for resume");
        assert_eq!(kept.merge(), Some(MERGE_SHA));
        assert!(
            !kept.has(progress::COMMENT),
            "outstanding comment step must remain unmarked"
        );

        let (notes, _) = bus
            .read_page(std::slice::from_ref(&s.controller), 1, 100)
            .await
            .unwrap();
        let alerts: Vec<_> = notes
            .iter()
            .filter(|n| n.note.body.contains("post_comment") && n.note.issue == number)
            .collect();
        assert_eq!(
            alerts.len(),
            1,
            "controller must receive exactly one deduplicated alert for post_comment: {notes:?}"
        );
    }
}

/// Scripted `FakeGh` wired for a GitHub PC-1 approval-to-merge race (head moved or main moved).
fn github_race_gh(owner: &str, repo: &str, second_head: &str, second_main: &str) -> FakeGh {
    let full = format!("{owner}/{repo}");
    let pr_before = json!({
        "number": 7, "state": "open", "draft": false,
        "base": {"ref": "main"}, "head": {"sha": HEAD}
    })
    .to_string();
    let pr_after = json!({
        "number": 7, "state": "open", "draft": false,
        "base": {"ref": "main"}, "head": {"sha": second_head}
    })
    .to_string();
    let main_before = json!({"object": {"sha": MAIN}}).to_string();
    let main_after = json!({"object": {"sha": second_main}}).to_string();
    let approved = json!({
        "id": 42, "state": "APPROVED", "commit_id": HEAD,
        "body": APPROVAL_BODY, "user": {"login": owner}
    })
    .to_string();
    let dismissed = json!({
        "id": 42, "state": "DISMISSED", "commit_id": HEAD,
        "body": APPROVAL_BODY, "user": {"login": owner}
    })
    .to_string();
    FakeGh::default()
        .on(&format!("repos/{full}/pulls/7/reviews?per_page=100"), "[]")
        .on(&format!("-X POST repos/{full}/pulls/7/reviews"), &approved)
        .on(
            &format!("-X PUT repos/{full}/pulls/7/reviews/42/dismissals"),
            &dismissed,
        )
        .on(&format!("repos/{full}/pulls/7/reviews/42"), &approved)
        .once(&format!("repos/{full}/pulls/7"), &pr_before)
        .on(&format!("repos/{full}/pulls/7"), &pr_after)
        .once(&format!("repos/{full}/git/ref/heads/main"), &main_before)
        .on(&format!("repos/{full}/git/ref/heads/main"), &main_after)
        .on(&format!("repos/{full}/pulls?state=open&per_page=100"), "[]")
}

#[tokio::test]
async fn pc1_moved_head_refused_through_forge_port() {
    // 1. Run against pure in-memory StubForge (no Gh).
    let gate_stub = StubForge::ready();
    *gate_stub.pr_res.lock().unwrap() = Ok(StubForge::open_pr(7, OTHER_HEAD));
    let race_stub = StubForge::ready();
    *race_stub.landing_pulls.lock().unwrap() = vec![StubForge::snapshot(7, OTHER_HEAD)];
    let target = LandingTarget::from_full("org-alpha/alpha", 7, HEAD).unwrap();
    conformance::assert_pc1_moved_head_refused(&gate_stub, &race_stub, &target, MAIN, OTHER_HEAD)
        .await;
    assert_eq!(race_stub.merge_calls.load(Ordering::SeqCst), 0);

    // 2. Run the exact same conformance check against scripted GithubForge over FakeGh.
    let mut pr_moved: Value = serde_json::from_str(&fixture("pr-open.json")).unwrap();
    pr_moved["head"]["sha"] = json!(OTHER_HEAD);
    let gate_gh = FakeGh::default()
        .on("repos/org-alpha/alpha/pulls/7", &pr_moved.to_string())
        .on(
            "repos/org-alpha/alpha/git/ref/heads/main",
            &json!({"object": {"sha": MAIN}}).to_string(),
        )
        .on(
            &format!("repos/org-alpha/alpha/git/commits/{OTHER_HEAD}"),
            &json!({"parents": [{"sha": MAIN}]}).to_string(),
        );
    let race_gh = github_race_gh("org-alpha", "alpha", OTHER_HEAD, MAIN);
    let resolved = ResolvedRepo::new(
        "alpha",
        ForgeProvider::Github,
        "org-alpha",
        "https://github.com",
        "https://api.github.com",
        "https://github.com/org-alpha/alpha.git",
    );
    let gate_github =
        forge::for_resolved(Some(&gate_gh), resolved.clone(), RoleCredential::default()).unwrap();
    let race_github =
        forge::for_resolved(Some(&race_gh), resolved, RoleCredential::default()).unwrap();
    conformance::assert_pc1_moved_head_refused(
        &gate_github,
        &race_github,
        &target,
        MAIN,
        OTHER_HEAD,
    )
    .await;
    assert!(
        race_gh.calls().iter().all(|c| !c.contains("merge-async")),
        "moved head must never submit a merge: {:?}",
        race_gh.calls()
    );
    // GitHub-specific cleanup check: stale gate approval was dismissed on head move.
    assert!(
        race_gh
            .calls()
            .iter()
            .any(|c| c.contains("/reviews/42/dismissals")),
        "GitHub adapter must dismiss stale approval when head moves: {:?}",
        race_gh.calls()
    );
}

#[tokio::test]
async fn pc1_moved_base_refused_through_forge_port() {
    let target = LandingTarget::from_full("org-alpha/alpha", 7, HEAD).unwrap();

    // 1. StubForge
    let stub = StubForge::ready();
    *stub.landing_mains.lock().unwrap() = vec![MOVED_MAIN.into()];
    conformance::assert_pc1_moved_base_refused(&stub, &target, MAIN).await;
    assert_eq!(stub.merge_calls.load(Ordering::SeqCst), 0);

    // 2. Scripted GithubForge over FakeGh
    let gh = github_race_gh("org-alpha", "alpha", HEAD, MOVED_MAIN);
    let resolved = ResolvedRepo::new(
        "alpha",
        ForgeProvider::Github,
        "org-alpha",
        "https://github.com",
        "https://api.github.com",
        "https://github.com/org-alpha/alpha.git",
    );
    let github = forge::for_resolved(Some(&gh), resolved, RoleCredential::default()).unwrap();
    conformance::assert_pc1_moved_base_refused(&github, &target, MAIN).await;
    assert!(
        gh.calls().iter().all(|c| !c.contains("merge-async")),
        "moved base must never submit a merge: {:?}",
        gh.calls()
    );
}

/// Exact parent evidence and malformed `previous_filename` verified via the shared
/// conformance cases against both GithubForge and StubForge.
#[tokio::test]
async fn conformance_exact_parents_and_malformed_previous_filename() {
    let test_merge_sha = "4".repeat(40);
    let gh = FakeGh::default()
        .on(
            &format!("git/commits/{test_merge_sha}"),
            &json!({
                "sha": test_merge_sha,
                "tree": {"sha": "5".repeat(40)},
                "parents": [{"sha": MAIN}, {"sha": HEAD}, null]
            })
            .to_string(),
        )
        .on(
            &format!("compare/{MAIN}...{HEAD}?per_page=1"),
            &json!({
                "files": [{
                    "filename": "docs/guide.md",
                    "status": "modified",
                    "previous_filename": false
                }]
            })
            .to_string(),
        );
    let github = GithubForge::new(&gh, "org-alpha");
    conformance::assert_malformed_parent_refused(&github, "alpha", &test_merge_sha, MAIN, HEAD)
        .await;
    conformance::assert_malformed_previous_filename_keeps_builds(&github, "alpha", MAIN, HEAD)
        .await;

    let stub = StubForge::ready();
    *stub.commit_meta.lock().unwrap() = Err(Error::Response {
        what: "git/commits".into(),
        msg: "malformed parent commit SHA".into(),
    });
    *stub.compare_changes_res.lock().unwrap() = Err(Error::Response {
        what: "comparison".into(),
        msg: "malformed previous_filename".into(),
    });
    conformance::assert_malformed_parent_refused(&stub, "alpha", &test_merge_sha, MAIN, HEAD).await;
    conformance::assert_malformed_previous_filename_keeps_builds(&stub, "alpha", MAIN, HEAD).await;
}

/// Complete gate evidence + incomplete page/pagination rejection verified via shared
/// conformance cases against both scripted GithubForge and StubForge.
#[tokio::test]
async fn conformance_complete_and_incomplete_gate_evidence() {
    // 1. Scripted GithubForge over FakeGh
    let page1_statuses: Vec<Value> = (1..=100)
        .map(|i| json!({"id": i, "context": format!("ctx-{i}"), "state": "success"}))
        .collect();
    let page2_statuses = vec![json!({"id": 101, "context": "ctx-101", "state": "failure"})];
    let page1_resp = format!(
        "HTTP/1.1 200 OK\r\nLink: <https://api.github.com/repos/org-alpha/alpha/commits/{HEAD}/status?per_page=100&page=2>; rel=\"next\"\r\n\r\n{}",
        json!({"total_count": 101, "sha": HEAD, "statuses": page1_statuses})
    );
    let page2_resp = format!(
        "HTTP/1.1 200 OK\r\n\r\n{}",
        json!({"total_count": 101, "sha": HEAD, "statuses": page2_statuses})
    );
    let gh_checks = FakeGh::default()
        .on(
            &format!("commits/{HEAD}/check-runs?per_page=100&filter=all"),
            &json!({"total_count": 0, "check_runs": []}).to_string(),
        )
        .once(&format!("commits/{HEAD}/status?per_page=100"), &page1_resp)
        .on(
            &format!("commits/{HEAD}/status?per_page=100&page=2"),
            &page2_resp,
        );
    let gh_threads = FakeGh::default().on(
        "reviewThreads",
        &json!({"data": {"repository": {"pullRequest": {"reviewThreads": {"pageInfo": {"hasNextPage": false}, "nodes": null}}}}}).to_string(),
    );
    let many: Vec<Value> = (0..COMPARE_FILE_LIMIT)
        .map(|i| json!({"filename": format!("docs/{i}.md"), "status": "modified", "additions": 1, "deletions": 0}))
        .collect();
    let gh_capped = FakeGh::default()
        .on(
            &format!("compare/{MAIN}...{HEAD}"),
            &json!({"files": many}).to_string(),
        )
        .on(
            &format!("compare/{MOVED_MAIN}...{HEAD}?per_page=1"),
            &json!({"files": many}).to_string(),
        );
    let f_checks = GithubForge::new(&gh_checks, "org-alpha");
    let f_threads = GithubForge::new(&gh_threads, "org-alpha");
    let f_capped = GithubForge::new(&gh_capped, "org-alpha");
    conformance::assert_complete_gate_evidence(
        &f_checks, &f_threads, &f_capped, &f_capped, &f_capped, "alpha",
    )
    .await;
    // GitHub-specific 300-file tier cap returns Error::TierComparisonLimit.
    assert!(
        matches!(
            f_capped.pull_diff_stats("alpha", 7, MOVED_MAIN, HEAD).await,
            Err(Error::TierComparisonLimit)
        ),
        "GitHub 300-file cap must return TierComparisonLimit"
    );

    // ReviewThread opaque provider id (FORGE-5 / #831 / #833): decoded when non-empty;
    // missing, null, empty, and non-string IDs all fail closed.
    let gh_thread_id = FakeGh::default().on(
        "reviewThreads",
        &json!({"data": {"repository": {"pullRequest": {"reviewThreads": {
            "pageInfo": {"hasNextPage": false},
            "nodes": [{"id": "PRRT_kwDO_example", "isResolved": false, "comments": {"nodes": []}}]
        }}}}})
        .to_string(),
    );
    let parsed_threads = GithubForge::new(&gh_thread_id, "org-alpha")
        .review_threads("alpha", 7)
        .await
        .unwrap();
    assert_eq!(parsed_threads.len(), 1);
    assert_eq!(parsed_threads[0].id, "PRRT_kwDO_example");
    for (label, node) in [
        (
            "missing id",
            json!({"isResolved": false, "comments": {"nodes": []}}),
        ),
        (
            "null id",
            json!({"id": null, "isResolved": false, "comments": {"nodes": []}}),
        ),
        (
            "empty id",
            json!({"id": "", "isResolved": false, "comments": {"nodes": []}}),
        ),
        (
            "non-string id",
            json!({"id": 12345, "isResolved": false, "comments": {"nodes": []}}),
        ),
    ] {
        let gh_bad_thread_id = FakeGh::default().on(
            "reviewThreads",
            &json!({"data": {"repository": {"pullRequest": {"reviewThreads": {
                "pageInfo": {"hasNextPage": false},
                "nodes": [node]
            }}}}})
            .to_string(),
        );
        assert!(
            GithubForge::new(&gh_bad_thread_id, "org-alpha")
                .review_threads("alpha", 7)
                .await
                .is_err(),
            "{label} on reviewThread must fail closed"
        );
    }

    // Incomplete pages (empty HTTP continuation body, short total_count, missing/null total_count, missing pageInfo)
    let empty_cont_p1 = format!(
        "HTTP/1.1 200 OK\r\nLink: <https://api.github.com/repos/org-alpha/alpha/commits/{HEAD}/status?per_page=100&page=2>; rel=\"next\"\r\n\r\n{}",
        json!({"total_count": 2, "sha": HEAD, "statuses": [{"id": 1, "context": "ctx-1", "state": "success"}]})
    );
    let empty_cont_p2 = "HTTP/1.1 200 OK\r\n\r\n";
    let gh_empty_cont = FakeGh::default()
        .on(
            &format!("commits/{HEAD}/check-runs?per_page=100&filter=all"),
            &json!({"total_count": 0, "check_runs": []}).to_string(),
        )
        .once(
            &format!("commits/{HEAD}/status?per_page=100"),
            &empty_cont_p1,
        )
        .on(
            &format!("commits/{HEAD}/status?per_page=100&page=2"),
            empty_cont_p2,
        );
    let gh_short_total = FakeGh::default()
        .on(
            &format!("commits/{HEAD}/check-runs?per_page=100&filter=all"),
            &json!({"total_count": 2, "check_runs": [{"id": 1, "head_sha": HEAD, "name": "ci", "status": "completed", "conclusion": "success"}]}).to_string(),
        )
        .on(
            &format!("commits/{HEAD}/status?per_page=100"),
            &json!({"total_count": 0, "sha": HEAD, "statuses": []}).to_string(),
        );
    // Missing or null total_count on check-runs or status pages must fail closed even when empty.
    for (checks_body, status_body, label) in [
        (
            json!({"check_runs": []}).to_string(),
            json!({"total_count": 0, "sha": HEAD, "statuses": []}).to_string(),
            "check-runs missing total_count",
        ),
        (
            json!({"total_count": null, "check_runs": []}).to_string(),
            json!({"total_count": 0, "sha": HEAD, "statuses": []}).to_string(),
            "check-runs null total_count",
        ),
        (
            json!({"total_count": 0, "check_runs": []}).to_string(),
            json!({"statuses": []}).to_string(),
            "status missing total_count",
        ),
        (
            json!({"total_count": 0, "check_runs": []}).to_string(),
            json!({"total_count": null, "statuses": []}).to_string(),
            "status null total_count",
        ),
    ] {
        let gh_missing_total = FakeGh::default()
            .on(
                &format!("commits/{HEAD}/check-runs?per_page=100&filter=all"),
                &checks_body,
            )
            .on(&format!("commits/{HEAD}/status?per_page=100"), &status_body);
        assert!(
            GithubForge::new(&gh_missing_total, "org-alpha")
                .commit_checks("alpha", HEAD)
                .await
                .is_err(),
            "{label} must fail closed"
        );
    }
    let gh_no_thread_pi = FakeGh::default().on(
        "reviewThreads",
        &json!({"data": {"repository": {"pullRequest": {"reviewThreads": {"nodes": []}}}}})
            .to_string(),
    );
    let gh_no_issue_pi = FakeGh::default().on(
        "closingIssuesReferences",
        &json!({"data": {"repository": {"pullRequest": {"closingIssuesReferences": {"nodes": []}}}}}).to_string(),
    );
    conformance::assert_incomplete_pages_rejected(
        &GithubForge::new(&gh_empty_cont, "org-alpha"),
        &GithubForge::new(&gh_short_total, "org-alpha"),
        &GithubForge::new(&gh_no_thread_pi, "org-alpha"),
        &GithubForge::new(&gh_no_issue_pi, "org-alpha"),
        "alpha",
    )
    .await;

    // Duplicate provider record IDs across overlapping pages cannot satisfy total_count,
    // contradictory page totals are rejected, and distinct reruns of the same named check
    // are preserved with the latest ID.
    let dup_status_p1 = format!(
        "HTTP/1.1 200 OK\r\nLink: <https://api.github.com/repos/org-alpha/alpha/commits/{HEAD}/status?per_page=100&page=2>; rel=\"next\"\r\n\r\n{}",
        json!({"total_count": 2, "sha": HEAD, "statuses": [{"id": 10, "context": "ci", "state": "success"}]})
    );
    let dup_status_p2 = format!(
        "HTTP/1.1 200 OK\r\n\r\n{}",
        json!({"total_count": 2, "sha": HEAD, "statuses": [{"id": 10, "context": "ci", "state": "success"}]})
    );
    let gh_dup_status = FakeGh::default()
        .on(
            &format!("commits/{HEAD}/check-runs?per_page=100&filter=all"),
            &json!({"total_count": 0, "check_runs": []}).to_string(),
        )
        .once(
            &format!("commits/{HEAD}/status?per_page=100"),
            &dup_status_p1,
        )
        .on(
            &format!("commits/{HEAD}/status?per_page=100&page=2"),
            &dup_status_p2,
        );
    assert!(
        GithubForge::new(&gh_dup_status, "org-alpha")
            .commit_checks("alpha", HEAD)
            .await
            .is_err(),
        "overlapping status pages repeating the same ID must not satisfy total_count=2"
    );

    let dup_check_p1 = format!(
        "HTTP/1.1 200 OK\r\nLink: <https://api.github.com/repos/org-alpha/alpha/commits/{HEAD}/check-runs?per_page=100&filter=all&page=2>; rel=\"next\"\r\n\r\n{}",
        json!({"total_count": 2, "check_runs": [{"id": 20, "head_sha": HEAD, "name": "lint", "status": "completed", "conclusion": "success"}]})
    );
    let dup_check_p2 = format!(
        "HTTP/1.1 200 OK\r\n\r\n{}",
        json!({"total_count": 2, "check_runs": [{"id": 20, "head_sha": HEAD, "name": "lint", "status": "completed", "conclusion": "success"}]})
    );
    let gh_dup_check = FakeGh::default()
        .once(
            &format!("commits/{HEAD}/check-runs?per_page=100&filter=all"),
            &dup_check_p1,
        )
        .on(
            &format!("commits/{HEAD}/check-runs?per_page=100&filter=all&page=2"),
            &dup_check_p2,
        )
        .on(
            &format!("commits/{HEAD}/status?per_page=100"),
            &json!({"total_count": 0, "sha": HEAD, "statuses": []}).to_string(),
        );
    assert!(
        GithubForge::new(&gh_dup_check, "org-alpha")
            .commit_checks("alpha", HEAD)
            .await
            .is_err(),
        "overlapping check-runs pages repeating the same ID must not satisfy total_count=2"
    );

    // Contradictory total_count (total_count=1 with 2 distinct IDs, or mismatched totals across pages).
    let gh_over_total = FakeGh::default()
        .on(
            &format!("commits/{HEAD}/check-runs?per_page=100&filter=all"),
            &json!({"total_count": 1, "check_runs": [
                {"id": 1, "head_sha": HEAD, "name": "ci", "status": "completed", "conclusion": "success"},
                {"id": 2, "head_sha": HEAD, "name": "lint", "status": "completed", "conclusion": "success"}
            ]})
            .to_string(),
        )
        .on(
            &format!("commits/{HEAD}/status?per_page=100"),
            &json!({"total_count": 0, "sha": HEAD, "statuses": []}).to_string(),
        );
    assert!(
        GithubForge::new(&gh_over_total, "org-alpha")
            .commit_checks("alpha", HEAD)
            .await
            .is_err(),
        "contradictory total_count < distinct IDs must be rejected"
    );

    let mismatched_p1 = format!(
        "HTTP/1.1 200 OK\r\nLink: <https://api.github.com/repos/org-alpha/alpha/commits/{HEAD}/status?per_page=100&page=2>; rel=\"next\"\r\n\r\n{}",
        json!({"total_count": 2, "sha": HEAD, "statuses": [{"id": 1, "context": "a", "state": "success"}]})
    );
    let mismatched_p2 = format!(
        "HTTP/1.1 200 OK\r\n\r\n{}",
        json!({"statuses": [{"id": 2, "context": "b", "state": "success"}]})
    );
    let gh_missing_p2_total = FakeGh::default()
        .on(
            &format!("commits/{HEAD}/check-runs?per_page=100&filter=all"),
            &json!({"total_count": 0, "check_runs": []}).to_string(),
        )
        .once(
            &format!("commits/{HEAD}/status?per_page=100"),
            &mismatched_p1,
        )
        .on(
            &format!("commits/{HEAD}/status?per_page=100&page=2"),
            &mismatched_p2,
        );
    assert!(
        GithubForge::new(&gh_missing_p2_total, "org-alpha")
            .commit_checks("alpha", HEAD)
            .await
            .is_err(),
        "page 2 omitting total_count after page 1 declared total_count must be rejected"
    );

    // Distinct reruns of the same named check/status preserve the latest ID and satisfy total_count.
    let gh_reruns = FakeGh::default()
        .on(
            &format!("commits/{HEAD}/check-runs?per_page=100&filter=all"),
            &json!({"total_count": 2, "check_runs": [
                {"id": 10, "head_sha": HEAD, "name": "ci", "status": "completed", "conclusion": "failure"},
                {"id": 11, "head_sha": HEAD, "name": "ci", "status": "completed", "conclusion": "success"}
            ]})
            .to_string(),
        )
        .on(
            &format!("commits/{HEAD}/status?per_page=100"),
            &json!({"total_count": 2, "sha": HEAD, "statuses": [
                {"id": 30, "context": "docs", "state": "failure"},
                {"id": 31, "context": "docs", "state": "success"}
            ]})
            .to_string(),
        );
    let rerun_checks = GithubForge::new(&gh_reruns, "org-alpha")
        .commit_checks("alpha", HEAD)
        .await
        .unwrap();
    assert_eq!(rerun_checks.len(), 2);
    assert!(
        rerun_checks
            .iter()
            .all(|c| c.conclusion.as_deref() == Some("success"))
    );
    assert_eq!(rerun_checks.iter().find(|c| c.name == "ci").unwrap().id, 11);
    assert_eq!(
        rerun_checks.iter().find(|c| c.name == "docs").unwrap().id,
        31
    );

    // 2. StubForge running the exact same conformance cases
    let mut statuses: Vec<CheckRun> = (1..=100)
        .map(|i| CheckRun {
            id: i,
            name: format!("ctx-{i}"),
            status: "completed".into(),
            conclusion: Some("success".into()),
            commit_status: true,
        })
        .collect();
    statuses.push(CheckRun {
        id: 101,
        name: "ctx-101".into(),
        status: "completed".into(),
        conclusion: Some("failure".into()),
        commit_status: true,
    });
    let stub = StubForge::ready();
    *stub.checks_res.lock().unwrap() = Ok(statuses);
    *stub.threads_res.lock().unwrap() = Err(Error::Response {
        what: "review threads".into(),
        msg: "missing reviewThreads.nodes array".into(),
    });
    *stub.compare_files_res.lock().unwrap() = Err(Error::IncompleteComparison("capped".into()));
    *stub.compare_changes_res.lock().unwrap() = Err(Error::IncompleteComparison("capped".into()));
    *stub.pull_diff_stats_res.lock().unwrap() =
        Err(Error::IncompleteComparison("incomplete diff stats".into()));
    conformance::assert_complete_gate_evidence(&stub, &stub, &stub, &stub, &stub, "alpha").await;

    let stub_incomplete = StubForge::ready();
    *stub_incomplete.checks_res.lock().unwrap() = Err(Error::Response {
        what: "commit status".into(),
        msg: "empty response page".into(),
    });
    *stub_incomplete.threads_res.lock().unwrap() = Err(Error::Response {
        what: "review threads".into(),
        msg: "missing reviewThreads.pageInfo".into(),
    });
    *stub_incomplete.closing_issues_res.lock().unwrap() = Err(Error::Response {
        what: "linked issues".into(),
        msg: "missing closingIssuesReferences.pageInfo".into(),
    });
    conformance::assert_incomplete_pages_rejected(
        &stub_incomplete,
        &stub_incomplete,
        &stub_incomplete,
        &stub_incomplete,
        "alpha",
    )
    .await;
}

/// Shared continuation conformance (foreign origin and out-of-prefix continuation) run
/// unchanged against both scripted GithubForge and StubForge.
#[tokio::test]
async fn conformance_foreign_and_out_of_prefix_continuations_rejected() {
    let resolved_b = ResolvedRepo::new(
        "beta",
        ForgeProvider::Github,
        "org-beta",
        "https://forge-b.example.test/enterprise",
        "https://forge-b.example.test/enterprise/api/v3",
        "https://forge-b.example.test/enterprise/org-beta/beta.git",
    );

    // Scripted GithubForge: foreign origin
    let foreign_p1 = format!(
        "HTTP/1.1 200 OK\r\nLink: <https://evil.example.test/enterprise/api/v3/repos/org-beta/beta/pulls/7/files?page=2>; rel=\"next\"\r\n\r\n{}",
        json!([{"filename": "a.rs", "status": "modified"}])
    );
    let gh_foreign = FakeGh::default().on("pulls/7/files?per_page=100", &foreign_p1);
    let f_foreign = forge::for_resolved(
        Some(&gh_foreign),
        resolved_b.clone(),
        RoleCredential::default(),
    )
    .unwrap();
    conformance::assert_continuation_rejected(
        &f_foreign,
        "beta",
        7,
        || gh_foreign.calls().len(),
        "github foreign origin",
    )
    .await;

    // Scripted GithubForge: same host, wrong path prefix
    let wrong_prefix_p1 = format!(
        "HTTP/1.1 200 OK\r\nLink: <https://forge-b.example.test/other/api/v3/repos/org-beta/beta/pulls/7/files?page=2>; rel=\"next\"\r\n\r\n{}",
        json!([{"filename": "a.rs", "status": "modified"}])
    );
    let gh_wrong_prefix = FakeGh::default().on("pulls/7/files?per_page=100", &wrong_prefix_p1);
    let f_wrong_prefix = forge::for_resolved(
        Some(&gh_wrong_prefix),
        resolved_b,
        RoleCredential::default(),
    )
    .unwrap();
    conformance::assert_continuation_rejected(
        &f_wrong_prefix,
        "beta",
        7,
        || gh_wrong_prefix.calls().len(),
        "github wrong path prefix",
    )
    .await;

    // StubForge running the exact same conformance assertion
    let stub = StubForge::ready();
    *stub.pr_files_res.lock().unwrap() = Err(Error::Response {
        what: "pull request files".into(),
        msg: "continuation outside configured API base".into(),
    });
    conformance::assert_continuation_rejected(
        &stub,
        "beta",
        7,
        || stub.pr_files_calls.load(Ordering::SeqCst),
        "stub foreign continuation",
    )
    .await;
}

/// Finding 2 & 5: two repositories with distinct owners, prefixed web/API bases, and two
/// distinct private mode-0600 role credentials exercised through real gate/tier entry points
/// (including `release.toml` version-only bump verification targeting the configured host,
/// never `github.com`).
#[tokio::test]
async fn two_profiles_distinct_credentials_and_prefixed_bump_reads() {
    let dir = tempfile::tempdir().unwrap();
    let tok_a = write_secret_file(dir.path(), "alpha.tok", "tok-alpha-read");
    let tok_b = write_secret_file(dir.path(), "beta.tok", "tok-beta-read");
    let merge_a = write_secret_file(dir.path(), "alpha-merge.tok", "tok-alpha-merge");
    let merge_b = write_secret_file(dir.path(), "beta-merge.tok", "tok-beta-merge");

    let resolved_a = ResolvedRepo::new(
        "alpha",
        ForgeProvider::Github,
        "org-alpha",
        "https://forge-a.example.test/prefix-a/",
        "https://forge-a.example.test/prefix-a/api/v3/",
        "https://forge-a.example.test/prefix-a/org-alpha/alpha.git",
    );
    let resolved_b = ResolvedRepo::new(
        "beta",
        ForgeProvider::Github,
        "org-beta",
        "https://forge-b.example.test/enterprise",
        "https://forge-b.example.test/enterprise/api/v3",
        "https://forge-b.example.test/enterprise/org-beta/beta.git",
    );
    let resolved_forgejo = ResolvedRepo::new(
        "gamma",
        ForgeProvider::Forgejo,
        "org-gamma",
        "https://forge.example.test/forge",
        "https://forge.example.test/forge/api/v1",
        "https://forge.example.test/forge/org-gamma/gamma.git",
    );
    let cred_a = RoleCredential {
        role: Some("coord-a".into()),
        token_file: Some(tok_a),
        landing_token_file: Some(merge_a),
    };
    let cred_b = RoleCredential {
        role: Some("coord-b".into()),
        token_file: Some(tok_b),
        landing_token_file: Some(merge_b.clone()),
    };
    let debug_cred = format!("{cred_b:?}");
    assert!(
        !debug_cred.contains("beta.tok") && !debug_cred.contains("beta-merge.tok"),
        "RoleCredential Debug must redact token paths: {debug_cred}"
    );

    let mut s = settings();
    // Production Settings::from_config populates resolved_repos for configured fleet repos.
    assert!(
        !s.resolved_repos.is_empty(),
        "Settings::from_config must populate resolved_repos"
    );
    s.resolved_repos.insert("alpha".into(), resolved_a.clone());
    s.resolved_repos.insert("beta".into(), resolved_b.clone());
    s.resolved_repos
        .insert("gamma".into(), resolved_forgejo.clone());
    s.repo_credentials.insert("alpha".into(), cred_a.clone());
    s.repo_credentials.insert("beta".into(), cred_b.clone());
    s.note_authors.push("release-bot".into());

    assert_eq!(s.owner_for("alpha"), "org-alpha");
    assert_eq!(s.owner_for("beta"), "org-beta");
    assert_eq!(s.full("alpha"), "org-alpha/alpha");
    assert_eq!(s.full("beta"), "org-beta/beta");

    // A Forgejo repository gets the Forgejo provider (slice 3a); with no credential
    // configured for it, a read is refused before any request.
    let empty_gh = FakeGh::default();
    let gamma = forge::for_repo(&empty_gh, &s, "gamma").unwrap();
    assert!(matches!(gamma, forge::Adapter::Forgejo(_)));
    assert!(matches!(
        gamma.fetch_pr("gamma", 1).await,
        Err(Error::Auth(_))
    ));

    // Distinct private credentials are loaded into git_read_token() per repository.
    let fa = forge::for_repo(&empty_gh, &s, "alpha").unwrap();
    let fb = forge::for_repo(&empty_gh, &s, "beta").unwrap();
    assert_eq!(fa.git_read_token(), Some("tok-alpha-read"));
    assert_eq!(fb.git_read_token(), Some("tok-beta-read"));
    assert_eq!(
        fa.commit_url("alpha", HEAD),
        format!("https://forge-a.example.test/prefix-a/org-alpha/alpha/commit/{HEAD}")
    );
    assert_eq!(
        fb.pr_files_url("beta", 9),
        "https://forge-b.example.test/enterprise/org-beta/beta/pull/9/files"
    );
    assert_eq!(
        fb.check_url(
            "beta",
            HEAD,
            &CheckRun {
                id: 55,
                name: "ci".into(),
                status: "completed".into(),
                conclusion: Some("failure".into()),
                commit_status: false,
            },
        ),
        "https://forge-b.example.test/enterprise/org-beta/beta/runs/55"
    );

    // Real gate::fetch_pr on alpha uses alpha's prefixed API base AND alpha's private token.
    let open_pr = fixture("pr-open.json");
    let gh_a = FakeGh::default().on(
        "https://forge-a.example.test/prefix-a/api/v3/repos/org-alpha/alpha/pulls/7",
        &open_pr,
    );
    let pr_a = gate::fetch_pr(&gh_a, &s, "alpha", 7).await.unwrap();
    assert_eq!(pr_a.number, 7);
    let tokens_a = gh_a.recorded_tokens();
    assert_eq!(tokens_a.len(), 1);
    assert_eq!(tokens_a[0].1.as_deref(), Some("tok-alpha-read"));
    assert!(
        tokens_a[0]
            .0
            .contains("https://forge-a.example.test/prefix-a/api/v3/repos/org-alpha/alpha/pulls/7")
    );

    // Real tier::evaluate on beta (release-bump PR) reads PR, compare, closingIssues,
    // release.toml, git/trees, and contents/VERSION at beta's prefixed enterprise host
    // (NEVER github.com) AND with beta's distinct private token!
    let encode_content = |text: &str| {
        use base64::Engine as _;
        let encoded = base64::engine::general_purpose::STANDARD.encode(text);
        json!({"type": "file", "encoding": "base64", "content": encoded}).to_string()
    };
    let release_toml = "[[release]]\n[release.version]\nscheme='semver'\ntag='v{version}'\nsources=[{kind='file',path='VERSION'}]\n[release.trigger]\nkind='tag'\ntimeout='1m'\n";
    let bump_branch = format!("release-bump/beta/1.2.4/{MAIN}");
    let beta_pr = json!({
        "number": 7,
        "state": "open",
        "draft": false,
        "user": {"login": "release-bot"},
        "head": {"sha": HEAD, "ref": bump_branch, "repo": {"full_name": "org-beta/beta"}},
        "base": {"sha": MAIN, "ref": "main", "repo": {"full_name": "org-beta/beta"}},
        "changed_files": 1,
        "labels": []
    })
    .to_string();
    let tree_json = |blob_sha: &str| {
        json!({
            "truncated": false,
            "tree": [
                {"path": "VERSION", "type": "blob", "mode": "100644", "sha": blob_sha},
                {"path": "release.toml", "type": "blob", "mode": "100644", "sha": "8".repeat(40)}
            ]
        })
        .to_string()
    };
    let beta_base = "https://forge-b.example.test/enterprise/api/v3/repos/org-beta/beta";
    let gh_b = FakeGh::default()
        .on(&format!("{beta_base}/pulls/7"), &beta_pr)
        .on(&format!("{beta_base}/issues/7/events?per_page=100"), "[]")
        .on(
            &format!("{beta_base}/compare/{MAIN}...{HEAD}?per_page=1"),
            &json!({"files": [{"filename": "VERSION", "status": "modified", "additions": 1, "deletions": 1}]}).to_string(),
        )
        .on(
            "https://forge-b.example.test/enterprise/api/graphql",
            &json!({"data": {"repository": {"pullRequest": {"closingIssuesReferences": {"pageInfo": {"hasNextPage": false}, "nodes": []}}}}}).to_string(),
        )
        .on(&format!("{beta_base}/contents/release.toml?ref={MAIN}"), &encode_content(release_toml))
        .on(&format!("{beta_base}/git/trees/{MAIN}?recursive=1"), &tree_json(&"a".repeat(40)))
        .on(&format!("{beta_base}/git/trees/{HEAD}?recursive=1"), &tree_json(&"b".repeat(40)))
        .on(&format!("{beta_base}/contents/VERSION?ref={MAIN}"), &encode_content("1.2.3\n"))
        .on(&format!("{beta_base}/contents/VERSION?ref={HEAD}"), &encode_content("1.2.4\n"));
    let assessed = tier::evaluate(&gh_b, &s, "beta", 7, HEAD).await.unwrap();
    assert_eq!(
        assessed.tier, 1,
        "version-only bump on enterprise host qualifies as tier 1"
    );
    let tokens_b = gh_b.recorded_tokens();
    assert!(
        tokens_b
            .iter()
            .any(|(args, _)| args.contains("contents/release.toml")
                && args.contains("--hostname forge-b.example.test")),
        "release.toml read must target forge-b.example.test: {tokens_b:?}"
    );
    assert!(
        tokens_b
            .iter()
            .all(|(args, tok)| !args.contains("github.com")
                && tok.as_deref() == Some("tok-beta-read")),
        "every beta call must avoid github.com and use tok-beta-read: {tokens_b:?}"
    );

    // Non-root enterprise API base: tier_issue accepts repository_url under prefixed API base
    // and rejects a mismatched public/foreign API base.
    let gh_issue = FakeGh::default()
        .on(
            &format!("{beta_base}/issues/12"),
            &json!({
                "number": 12,
                "labels": [{"name": "bug"}],
                "repository_url": beta_base
            })
            .to_string(),
        )
        .on(
            &format!("{beta_base}/issues/13"),
            &json!({
                "number": 13,
                "labels": [],
                "repository_url": "https://api.github.com/repos/org-beta/beta"
            })
            .to_string(),
        );
    let adapter_b = forge::for_repo(&gh_issue, &s, "beta").unwrap();
    let ok_issue = adapter_b
        .tier_issue(&IssueRef::new("org-beta/beta", 12))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(ok_issue.full_repo, "org-beta/beta");
    assert_eq!(ok_issue.labels, vec!["bug"]);
    assert!(
        adapter_b
            .tier_issue(&IssueRef::new("org-beta/beta", 13))
            .await
            .is_err()
    );

    // MergeRequest constructed from resolved repo + private credential carries prefixed URL,
    // enterprise host, and private landing credential file.
    let req = MergeRequest::with_resolved(&resolved_b, 7, HEAD, &cred_b).unwrap();
    assert_eq!(req.pull, format!("{beta_base}/pulls/7"));
    assert_eq!(req.hostname, "forge-b.example.test");
    assert_eq!(
        req.credential_file.as_deref(),
        Some(merge_b.to_str().unwrap())
    );

    // Oversized (>4096 bytes) and world-readable credential files are refused with redacted errors.
    let oversized = dir.path().join("oversized-secret-name.tok");
    let big_content = "A".repeat(4097);
    std::fs::write(&oversized, &big_content).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(&oversized, std::fs::Permissions::from_mode(0o600)).unwrap();
    }
    let bad_cred = RoleCredential {
        role: Some("oversized".into()),
        token_file: Some(oversized),
        landing_token_file: None,
    };
    let err = GithubForge::from_resolved(&empty_gh, resolved_a.clone(), bad_cred)
        .err()
        .unwrap();
    assert!(matches!(err, Error::Auth(_)));
    let msg = err.to_string();
    assert!(
        !msg.contains("oversized-secret-name") && !msg.contains("AAAA"),
        "credential error must redact path and contents: {msg}"
    );

    // Non-GitHub adapter construction is decoupled from `Gh` (`for_resolved_http`).
    // Forgejo (slice 3a) is built with no executor; with no credential a read is refused
    // before any request.
    let http =
        forge::for_resolved_http(resolved_forgejo.clone(), RoleCredential::default()).unwrap();
    assert!(matches!(http, forge::Adapter::Forgejo(_)));
    assert!(matches!(
        http.fetch_pr("gamma", 1).await,
        Err(Error::Auth(_))
    ));
    let missing_gh = forge::for_resolved_http(resolved_a.clone(), RoleCredential::default())
        .err()
        .unwrap();
    assert!(missing_gh.to_string().contains("Gh executor"));

    // A FIFO configured as a role credential file must fail promptly without blocking open.
    #[cfg(unix)]
    {
        use std::ffi::CString;
        use std::os::unix::ffi::OsStrExt as _;
        let fifo = dir.path().join("role-fifo.tok");
        let c_path = CString::new(fifo.as_os_str().as_bytes()).unwrap();
        // SAFETY: c_path is a valid NUL-terminated path string.
        assert_eq!(unsafe { libc::mkfifo(c_path.as_ptr(), 0o600) }, 0);
        let fifo_cred = RoleCredential {
            role: Some("fifo".into()),
            token_file: Some(fifo),
            landing_token_file: None,
        };
        let fifo_err = tokio::time::timeout(Duration::from_secs(2), async {
            GithubForge::from_resolved(&empty_gh, resolved_a.clone(), fifo_cred)
        })
        .await
        .expect("opening FIFO credential must not block")
        .err()
        .unwrap();
        assert!(matches!(fifo_err, Error::Auth(_)));
        assert!(!fifo_err.to_string().contains("role-fifo"));
    }
}

/// Real process-launch test with a local recording `gh` executable verifying that ordinary,
/// conditional, bounded, GraphQL, and privileged controller-merge launches select the resolved
/// hostname and populate the matching credential slot (`GH_ENTERPRISE_TOKEN` for enterprise
/// hosts, `GH_TOKEN` for `github.com`, never mixing the two).
#[tokio::test]
async fn real_cli_launches_select_host_and_matching_credential_slot() {
    use std::os::unix::fs::PermissionsExt as _;

    let dir = tempfile::tempdir().unwrap();
    std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
    let log_path = dir.path().join("invocations.log");
    let draft = dir.path().join("gh.draft");
    let program = dir.path().join("gh");
    let script = format!(
        r#"#!/bin/sh
set -eu
classify_slot() {{
  case "${{1:-}}" in
    "") printf 'empty' ;;
    "ent-read-secret") printf 'ent-read' ;;
    "ent-merge-secret") printf 'ent-merge' ;;
    "pub-read-secret") printf 'pub-read' ;;
    "pub-merge-secret") printf 'pub-merge' ;;
    *) printf 'nonempty-other' ;;
  esac
}}
printf 'GH_TOKEN=%s|GH_ENTERPRISE_TOKEN=%s|GITHUB_TOKEN=%s|GITHUB_ENTERPRISE_TOKEN=%s|ARGV=%s\n' \
  "$(classify_slot "${{GH_TOKEN:-}}")" \
  "$(classify_slot "${{GH_ENTERPRISE_TOKEN:-}}")" \
  "$(classify_slot "${{GITHUB_TOKEN:-}}")" \
  "$(classify_slot "${{GITHUB_ENTERPRISE_TOKEN:-}}")" \
  "$(printf '%s' "$*" | tr '\n' ' ')" >> "{log}"
inc=0
inm=""
for arg in "$@"; do
  case "$arg" in
    --include) inc=1 ;;
    If-None-Match:*) inm="$arg" ;;
  esac
done
case "$*" in
  *"/git/ref/heads/main"*)
    if [ -n "$inm" ]; then
      printf 'HTTP/2.0 304 Not Modified\r\nEtag: W/"v1"\r\n\r\n'
      echo 'gh: HTTP 304' >&2
      exit 1
    fi
    [ "$inc" = 1 ] && printf 'HTTP/2.0 200 OK\r\nEtag: W/"v1"\r\n\r\n'
    printf '{{"object":{{"sha":"{main}"}}}}'
    ;;
  *"graphql"*)
    printf 'HTTP/2.0 200 OK\r\n\r\n{{"data":{{"repository":{{"pullRequest":{{"reviewThreads":{{"pageInfo":{{"hasNextPage":false}},"nodes":[]}}}}}}}}}}'
    ;;
  *"/reviews?per_page=100"*)
    printf 'HTTP/2.0 200 OK\r\n\r\n[]'
    ;;
  *"/reviews"*)
    cat >/dev/null
    printf '{{"id":99,"state":"APPROVED","commit_id":"{head}","body":"{approval_body}","user":{{"login":"org-owner"}}}}'
    ;;
  *"/merge-async"*)
    cat >/dev/null
    printf '{{"status":"merged"}}'
    ;;
  *"/pulls/7"*)
    [ "$inc" = 1 ] && printf 'HTTP/2.0 200 OK\r\n\r\n'
    printf '{{"number":7,"state":"open","draft":false,"base":{{"ref":"main"}},"head":{{"sha":"{head}"}}}}'
    ;;
  *)
    printf '{{}}'
    ;;
esac
"#,
        log = log_path.display(),
        main = MAIN,
        head = HEAD,
        approval_body = APPROVAL_BODY,
    );
    std::fs::write(&draft, script).unwrap();
    assert!(
        std::process::Command::new("cp")
            .args([&draft, &program])
            .status()
            .unwrap()
            .success()
    );
    std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o700)).unwrap();

    let ent_tok = dir.path().join("ent-role.tok");
    let ent_merge = dir.path().join("ent-merge.tok");
    let pub_tok = dir.path().join("pub-role.tok");
    let pub_merge = dir.path().join("pub-merge.tok");
    for (p, v) in [
        (&ent_tok, "ent-read-secret"),
        (&ent_merge, "ent-merge-secret"),
        (&pub_tok, "pub-read-secret"),
        (&pub_merge, "pub-merge-secret"),
    ] {
        std::fs::write(p, format!("{v}\n")).unwrap();
        std::fs::set_permissions(p, std::fs::Permissions::from_mode(0o600)).unwrap();
    }

    let gh_cli = exec::GhCli {
        launch: exec::GhLaunch::Unattended,
        program: program.display().to_string(),
        timeout: Duration::from_secs(10),
        scrub_env: vec![
            "GH_TOKEN".into(),
            "GH_ENTERPRISE_TOKEN".into(),
            "GITHUB_TOKEN".into(),
            "GITHUB_ENTERPRISE_TOKEN".into(),
            "GH_HOST".into(),
        ],
        ..exec::GhCli::default()
    };
    struct RootedCli<'a>(&'a exec::GhCli, &'a std::path::Path);
    impl Gh for RootedCli<'_> {
        async fn exec(&self, args: Vec<String>, stdin: Option<Vec<u8>>) -> Result<Output> {
            self.0.exec(args, stdin).await
        }
        async fn exec_with_token(
            &self,
            args: Vec<String>,
            stdin: Option<Vec<u8>>,
            token: Option<&str>,
        ) -> Result<Output> {
            self.0.exec_with_token(args, stdin, token).await
        }
        async fn read_bounded_page(
            &self,
            path: &str,
            include_headers: bool,
            max: usize,
        ) -> Result<String> {
            self.0.read_bounded_page(path, include_headers, max).await
        }
        async fn read_bounded_page_with_token(
            &self,
            path: &str,
            include_headers: bool,
            max: usize,
            token: Option<&str>,
        ) -> Result<String> {
            self.0
                .read_bounded_page_with_token(path, include_headers, max, token)
                .await
        }
        async fn graphql_read_with_token(
            &self,
            endpoint: &exec::GraphqlEndpoint,
            query: &str,
            vars: &[(&str, String)],
            token: Option<&str>,
        ) -> Result<Output> {
            self.0
                .graphql_read_with_token(endpoint, query, vars, token)
                .await
        }
        async fn landing_write(
            &self,
            request: &MergeRequest,
            write: LandingWrite,
        ) -> Result<Output> {
            exec::submit_landing_under(self.0, self.1, request, write).await
        }
    }
    let rooted_cli = RootedCli(&gh_cli, dir.path());

    // 1. Enterprise host with `/service/v3` prefix: main_head (2x for ETag revalidation),
    // landing_main_head (bounded conditional), review_threads (GraphQL), and approve_landing
    // (privileged controller_merge).
    let ent_resolved = ResolvedRepo::new(
        "beta",
        ForgeProvider::Github,
        "org-owner",
        "https://forge-ent.example.test/service",
        "https://forge-ent.example.test/service/v3",
        "https://forge-ent.example.test/service/org-owner/beta.git",
    );
    let ent_cred = RoleCredential {
        role: Some("controller".into()),
        token_file: Some(ent_tok),
        landing_token_file: Some(ent_merge),
    };
    let ent_forge = GithubForge::from_resolved(&rooted_cli, ent_resolved, ent_cred).unwrap();
    assert_eq!(ent_forge.main_head("beta").await.unwrap(), MAIN);
    assert_eq!(ent_forge.main_head("beta").await.unwrap(), MAIN);
    assert_eq!(ent_forge.landing_main_head("beta").await.unwrap(), MAIN);
    assert!(
        ent_forge
            .review_threads("beta", 7)
            .await
            .unwrap()
            .is_empty()
    );
    let target_ent = LandingTarget::from_full("org-owner/beta", 7, HEAD).unwrap();
    let (sub_ent, _) = ent_forge
        .merge_at_head(&target_ent, MAIN, Guard::new(None, None), &NoLandingChecks)
        .await
        .unwrap();
    assert!(matches!(sub_ent.asked, Asked::Done(Merge::Merged { .. })));

    let ent_log = std::fs::read_to_string(&log_path).unwrap();
    let ent_lines: Vec<&str> = ent_log.lines().collect();
    assert!(
        ent_lines.len() >= 6,
        "expected read + approval + merge enterprise launches:\n{ent_log}"
    );
    for (idx, line) in ent_lines.iter().enumerate() {
        assert!(
            line.contains("--hostname forge-ent.example.test")
                && !line.contains("--hostname github.com"),
            "enterprise launch #{idx} must pin --hostname forge-ent.example.test: {line}"
        );
        assert!(
            line.starts_with("GH_TOKEN=empty|GH_ENTERPRISE_TOKEN=ent-")
                && line.contains("|GITHUB_TOKEN=empty|GITHUB_ENTERPRISE_TOKEN=empty|"),
            "enterprise launch #{idx} must populate only GH_ENTERPRISE_TOKEN with empty fallbacks: {line}"
        );
    }
    assert!(
        ent_lines[1].contains("If-None-Match: W/\"v1\""),
        "second main_head must revalidate with ETag: {}",
        ent_lines[1]
    );
    assert!(
        ent_lines.iter().any(|l| {
            l.contains("GH_TOKEN=empty|GH_ENTERPRISE_TOKEN=ent-merge|GITHUB_TOKEN=empty|GITHUB_ENTERPRISE_TOKEN=empty|")
                && l.contains("https://forge-ent.example.test/service/v3/repos/org-owner/beta/pulls/7/reviews")
        }),
        "enterprise approval write must use ent-merge credential:\n{ent_log}"
    );
    assert!(
        ent_lines.iter().any(|l| {
            l.contains("GH_TOKEN=empty|GH_ENTERPRISE_TOKEN=ent-merge|GITHUB_TOKEN=empty|GITHUB_ENTERPRISE_TOKEN=empty|")
                && l.contains("https://forge-ent.example.test/service/v3/repos/org-owner/beta/pulls/7/merge-async")
        }),
        "enterprise merge write must use ent-merge credential:\n{ent_log}"
    );

    // 2. Default github.com host: every launch (including public GraphQL review_threads!)
    // pins `--hostname github.com` and sets only GH_TOKEN (never GH_ENTERPRISE_TOKEN).
    std::fs::write(&log_path, "").unwrap();
    let pub_resolved = ResolvedRepo::from_legacy_github(
        "org-owner",
        "alpha",
        "https://github.com/org-owner/alpha.git",
    );
    let pub_cred = RoleCredential {
        role: Some("controller".into()),
        token_file: Some(pub_tok),
        landing_token_file: Some(pub_merge),
    };
    let pub_forge = GithubForge::from_resolved(&rooted_cli, pub_resolved, pub_cred).unwrap();
    assert_eq!(pub_forge.main_head("alpha").await.unwrap(), MAIN);
    assert_eq!(pub_forge.landing_main_head("alpha").await.unwrap(), MAIN);
    assert!(
        pub_forge
            .review_threads("alpha", 7)
            .await
            .unwrap()
            .is_empty()
    );
    let target_pub = LandingTarget::from_full("org-owner/alpha", 7, HEAD).unwrap();
    let (sub_pub, _) = pub_forge
        .merge_at_head(&target_pub, MAIN, Guard::new(None, None), &NoLandingChecks)
        .await
        .unwrap();
    assert!(matches!(sub_pub.asked, Asked::Done(Merge::Merged { .. })));

    let pub_log = std::fs::read_to_string(&log_path).unwrap();
    let pub_lines: Vec<&str> = pub_log.lines().collect();
    assert!(
        pub_lines.len() >= 5,
        "expected read + GraphQL + approval + merge github.com launches:\n{pub_log}"
    );
    for (idx, line) in pub_lines.iter().enumerate() {
        assert!(
            line.contains("--hostname github.com"),
            "github.com launch #{idx} must pin --hostname github.com (immune to GH_HOST): {line}"
        );
        assert!(
            line.contains(
                "|GH_ENTERPRISE_TOKEN=empty|GITHUB_TOKEN=empty|GITHUB_ENTERPRISE_TOKEN=empty|"
            ),
            "github.com launch #{idx} must leave enterprise and fallback token slots empty: {line}"
        );
    }
    assert!(
        pub_lines.iter().any(|l| {
            l.contains("GH_TOKEN=pub-read|GH_ENTERPRISE_TOKEN=empty|GITHUB_TOKEN=empty|GITHUB_ENTERPRISE_TOKEN=empty|")
                && l.contains("--hostname github.com")
                && l.contains("graphql")
        }),
        "public GraphQL review_threads must pin --hostname github.com with pub-read credential:\n{pub_log}"
    );
    assert!(
        pub_lines.iter().any(|l| {
            l.contains("GH_TOKEN=pub-merge|GH_ENTERPRISE_TOKEN=empty|GITHUB_TOKEN=empty|GITHUB_ENTERPRISE_TOKEN=empty|")
                && l.contains("--hostname github.com")
                && l.contains("repos/org-owner/alpha/pulls/7/merge-async")
        }),
        "github.com merge write must set only GH_TOKEN with pub-merge credential:\n{pub_log}"
    );
}

/// Real process-launch test for `bot_request`: verifies that owner verification, comment/review
/// reads, exact-head PR check, and the eventual comment write all bind to the resolved host and
/// its owner login, preserve owner credentials (never loading coordinator `role_credential` /
/// `repo_credentials` token files, and selecting `GH_ENTERPRISE_TOKEN` vs `GH_TOKEN` when an
/// explicit owner token is given), and refuse non-GitHub forge profiles before any CLI call.
#[cfg(feature = "integration-tests")]
#[tokio::test]
async fn bot_request_binds_host_owner_and_credentials_in_real_cli_launches() {
    use crate::bot_request::{self, Request};
    use std::os::unix::fs::PermissionsExt as _;

    let dir = tempfile::tempdir().unwrap();
    std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
    let log_path = dir.path().join("bot-invocations.log");
    let pull_path = dir.path().join("pull.json");
    std::fs::write(&pull_path, fixture("pr-open.json")).unwrap();
    let draft = dir.path().join("gh.draft");
    let program = dir.path().join("gh");
    let script = format!(
        r#"#!/bin/sh
set -eu
classify_slot() {{
  case "${{1:-}}" in
    "") printf 'empty' ;;
    "owner-pub-secret") printf 'owner-pub' ;;
    "owner-ent-secret") printf 'owner-ent' ;;
    "coord-pub-secret") printf 'coord-pub' ;;
    "coord-ent-secret") printf 'coord-ent' ;;
    *) printf 'nonempty-other' ;;
  esac
}}
printf 'GH_TOKEN=%s|GH_ENTERPRISE_TOKEN=%s|GITHUB_TOKEN=%s|GITHUB_ENTERPRISE_TOKEN=%s|ARGV=%s\n' \
  "$(classify_slot "${{GH_TOKEN:-}}")" \
  "$(classify_slot "${{GH_ENTERPRISE_TOKEN:-}}")" \
  "$(classify_slot "${{GITHUB_TOKEN:-}}")" \
  "$(classify_slot "${{GITHUB_ENTERPRISE_TOKEN:-}}")" \
  "$(printf '%s' "$*" | tr '\n' ' ')" >> "{log}"
case "$*" in
  *"--hostname forge-ent.example.test"*"https://forge-ent.example.test/service/v3/user")
    printf '{{"login":"ent-owner"}}'
    ;;
  *"--hostname github.com"*" user")
    printf '{{"login":"pub-owner"}}'
    ;;
  *"--hostname forge-ent.example.test"*"-X POST"*"https://forge-ent.example.test/service/v3/repos/ent-owner/beta/issues/7/comments"*)
    cat >/dev/null
    printf '{{"created_at":"2026-12-03T15:00:00Z"}}'
    ;;
  *"--hostname github.com"*"-X POST"*"repos/pub-owner/alpha/issues/7/comments"*)
    cat >/dev/null
    printf '{{"created_at":"2026-12-03T15:00:01Z"}}'
    ;;
  *"--hostname forge-ent.example.test"*"https://forge-ent.example.test/service/v3/repos/ent-owner/beta/issues/7/comments?per_page=100"*)
    printf 'HTTP/2.0 200 OK\r\n\r\n[]'
    ;;
  *"--hostname github.com"*"repos/pub-owner/alpha/issues/7/comments?per_page=100"*)
    printf 'HTTP/2.0 200 OK\r\n\r\n[]'
    ;;
  *"--hostname forge-ent.example.test"*"https://forge-ent.example.test/service/v3/repos/ent-owner/beta/pulls/7/reviews?per_page=100"*)
    printf 'HTTP/2.0 200 OK\r\n\r\n[]'
    ;;
  *"--hostname github.com"*"repos/pub-owner/alpha/pulls/7/reviews?per_page=100"*)
    printf 'HTTP/2.0 200 OK\r\n\r\n[]'
    ;;
  *"--hostname forge-ent.example.test"*"https://forge-ent.example.test/service/v3/repos/ent-owner/beta/pulls/7")
    cat "{pull}"
    ;;
  *"--hostname github.com"*"repos/pub-owner/alpha/pulls/7")
    cat "{pull}"
    ;;
  *)
    echo "unexpected gh invocation: $*" >&2
    exit 1
    ;;
esac
"#,
        log = log_path.display(),
        pull = pull_path.display(),
    );
    std::fs::write(&draft, script).unwrap();
    assert!(
        std::process::Command::new("cp")
            .args([&draft, &program])
            .status()
            .unwrap()
            .success()
    );
    std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o700)).unwrap();

    // Seed coordinator role credentials that bot_request must NEVER inject.
    let coord_pub = dir.path().join("coord-pub.tok");
    let coord_ent = dir.path().join("coord-ent.tok");
    for (p, v) in [
        (&coord_pub, "coord-pub-secret"),
        (&coord_ent, "coord-ent-secret"),
    ] {
        std::fs::write(p, format!("{v}\n")).unwrap();
        std::fs::set_permissions(p, std::fs::Permissions::from_mode(0o600)).unwrap();
    }

    let mut s = settings();
    s.owner = "pub-owner".into();
    s.review_bot = "chatgpt-codex-connector".into();
    s.repos = vec!["alpha".into(), "beta".into(), "gamma".into()];
    s.role_credential = RoleCredential {
        role: Some("controller".into()),
        token_file: Some(coord_pub),
        landing_token_file: None,
    };
    s.repo_credentials.insert(
        "beta".into(),
        RoleCredential {
            role: Some("controller".into()),
            token_file: Some(coord_ent),
            landing_token_file: None,
        },
    );
    s.resolved_repos.insert(
        "alpha".into(),
        ResolvedRepo::from_legacy_github(
            "pub-owner",
            "alpha",
            "https://github.com/pub-owner/alpha.git",
        ),
    );
    s.resolved_repos.insert(
        "beta".into(),
        ResolvedRepo::new(
            "beta",
            ForgeProvider::Github,
            "ent-owner",
            "https://forge-ent.example.test/service",
            "https://forge-ent.example.test/service/v3",
            "https://forge-ent.example.test/service/ent-owner/beta.git",
        ),
    );
    s.resolved_repos.insert(
        "gamma".into(),
        ResolvedRepo::new(
            "gamma",
            ForgeProvider::Forgejo,
            "fj-owner",
            "https://forgejo.example.test/forge",
            "https://forgejo.example.test/forge/api/v1",
            "https://forgejo.example.test/forge/fj-owner/gamma.git",
        ),
    );

    let owner_keyring_gh = exec::GhCli {
        launch: exec::GhLaunch::Operator,
        program: program.display().to_string(),
        timeout: Duration::from_secs(10),
        scrub_env: vec![
            "GH_TOKEN".into(),
            "GH_ENTERPRISE_TOKEN".into(),
            "GITHUB_TOKEN".into(),
            "GITHUB_ENTERPRISE_TOKEN".into(),
            "GH_HOST".into(),
        ],
        ..exec::GhCli::default()
    };

    // 1. Enterprise repo `beta` with owner keyring login: verify_owner, check, and (when
    // JetStream is available) full request including POST comment all stay on the enterprise
    // host with empty GH_TOKEN and GH_ENTERPRISE_TOKEN (never leaking coordinator tokens).
    bot_request::verify_owner(&owner_keyring_gh, &s, "beta")
        .await
        .unwrap();
    assert_eq!(
        bot_request::check(&owner_keyring_gh, &s, "beta", 7, HEAD)
            .await
            .unwrap(),
        Request::Needed
    );
    let hub_opt = crate::live_tests::hub();
    if let Some(h) = &hub_opt {
        let bus: Bus = crate::live_tests::bus(h).await;
        assert_eq!(
            bot_request::request(&owner_keyring_gh, &s, &bus, "beta", 7, HEAD)
                .await
                .unwrap(),
            Request::Posted
        );
    }
    let ent_log = std::fs::read_to_string(&log_path).unwrap();
    let ent_lines: Vec<&str> = ent_log.lines().collect();
    assert!(
        ent_lines.len() >= 4,
        "expected enterprise bot_request launches:\n{ent_log}"
    );
    for (idx, line) in ent_lines.iter().enumerate() {
        assert!(
            line.contains("--hostname forge-ent.example.test")
                && !line.contains("--hostname github.com"),
            "enterprise bot launch #{idx} must pin forge-ent.example.test: {line}"
        );
        assert!(
            line.starts_with(
                "GH_TOKEN=empty|GH_ENTERPRISE_TOKEN=empty|GITHUB_TOKEN=empty|GITHUB_ENTERPRISE_TOKEN=empty|"
            ),
            "owner keyring launch #{idx} must leave all credential slots empty: {line}"
        );
    }
    assert!(
        ent_lines
            .iter()
            .any(|l| { l.contains("https://forge-ent.example.test/service/v3/user") }),
        "enterprise verify_owner must query resolved host /user:\n{ent_log}"
    );
    assert!(
        ent_lines.iter().any(|l| {
            l.contains("https://forge-ent.example.test/service/v3/repos/ent-owner/beta/issues/7/comments?per_page=100")
        }),
        "enterprise comment read must use resolved host and owner:\n{ent_log}"
    );
    assert!(
        ent_lines.iter().any(|l| {
            l.contains("https://forge-ent.example.test/service/v3/repos/ent-owner/beta/pulls/7/reviews?per_page=100")
        }),
        "enterprise review read must use resolved host and owner:\n{ent_log}"
    );
    if hub_opt.is_some() {
        assert!(
            ent_lines.iter().any(|l| {
                l.contains("-X POST")
                    && l.contains("https://forge-ent.example.test/service/v3/repos/ent-owner/beta/issues/7/comments")
            }),
            "enterprise comment write must POST to resolved host and owner:\n{ent_log}"
        );
    }

    // 2. Public repo `alpha` with owner keyring login: all launches pin github.com and never
    // leak coordinator tokens.
    std::fs::write(&log_path, "").unwrap();
    bot_request::verify_owner(&owner_keyring_gh, &s, "alpha")
        .await
        .unwrap();
    assert_eq!(
        bot_request::check(&owner_keyring_gh, &s, "alpha", 7, HEAD)
            .await
            .unwrap(),
        Request::Needed
    );
    if let Some(h) = &hub_opt {
        let bus: Bus = crate::live_tests::bus(h).await;
        assert_eq!(
            bot_request::request(&owner_keyring_gh, &s, &bus, "alpha", 7, HEAD)
                .await
                .unwrap(),
            Request::Posted
        );
    }
    let pub_log = std::fs::read_to_string(&log_path).unwrap();
    let pub_lines: Vec<&str> = pub_log.lines().collect();
    assert!(
        pub_lines.len() >= 4,
        "expected public bot_request launches:\n{pub_log}"
    );
    for (idx, line) in pub_lines.iter().enumerate() {
        assert!(
            line.contains("--hostname github.com")
                && !line.contains("--hostname forge-ent.example.test"),
            "public bot launch #{idx} must pin github.com: {line}"
        );
        assert!(
            line.starts_with(
                "GH_TOKEN=empty|GH_ENTERPRISE_TOKEN=empty|GITHUB_TOKEN=empty|GITHUB_ENTERPRISE_TOKEN=empty|"
            ),
            "public owner keyring launch #{idx} must leave all credential slots empty: {line}"
        );
    }

    // 3. Explicit owner credentials must be bound to their issuing host: matching-host
    // credentials select the matching slot; cross-host and unbound tokens are refused before
    // any CLI launch.
    let ent_owner_gh = owner_keyring_gh
        .clone()
        .with_host_token("forge-ent.example.test", "owner-ent-secret");
    let pub_owner_gh = owner_keyring_gh
        .clone()
        .with_host_token("github.com", "owner-pub-secret");

    std::fs::write(&log_path, "").unwrap();
    bot_request::verify_owner(&ent_owner_gh, &s, "beta")
        .await
        .unwrap();
    assert_eq!(
        bot_request::check(&ent_owner_gh, &s, "beta", 7, HEAD)
            .await
            .unwrap(),
        Request::Needed
    );
    let tok_ent_log = std::fs::read_to_string(&log_path).unwrap();
    assert!(
        tok_ent_log.lines().all(|l| {
            l.starts_with(
                "GH_TOKEN=empty|GH_ENTERPRISE_TOKEN=owner-ent|GITHUB_TOKEN=empty|GITHUB_ENTERPRISE_TOKEN=empty|"
            ) && l.contains("--hostname forge-ent.example.test")
        }),
        "enterprise explicit owner token must use GH_ENTERPRISE_TOKEN only:\n{tok_ent_log}"
    );

    std::fs::write(&log_path, "").unwrap();
    bot_request::verify_owner(&pub_owner_gh, &s, "alpha")
        .await
        .unwrap();
    assert_eq!(
        bot_request::check(&pub_owner_gh, &s, "alpha", 7, HEAD)
            .await
            .unwrap(),
        Request::Needed
    );
    let tok_pub_log = std::fs::read_to_string(&log_path).unwrap();
    assert!(
        tok_pub_log.lines().all(|l| {
            l.starts_with(
                "GH_TOKEN=owner-pub|GH_ENTERPRISE_TOKEN=empty|GITHUB_TOKEN=empty|GITHUB_ENTERPRISE_TOKEN=empty|"
            ) && l.contains("--hostname github.com")
        }),
        "public explicit owner token must use GH_TOKEN only:\n{tok_pub_log}"
    );

    // Cross-host reuse and unbound explicit tokens fail closed BEFORE any gh invocation.
    std::fs::write(&log_path, "").unwrap();
    assert!(matches!(
        bot_request::verify_owner(&pub_owner_gh, &s, "beta").await,
        Err(Error::Auth(_))
    ));
    assert!(matches!(
        bot_request::check(&pub_owner_gh, &s, "beta", 7, HEAD).await,
        Err(Error::Auth(_))
    ));
    assert!(matches!(
        bot_request::verify_owner(&ent_owner_gh, &s, "alpha").await,
        Err(Error::Auth(_))
    ));
    assert!(matches!(
        bot_request::check(&ent_owner_gh, &s, "alpha", 7, HEAD).await,
        Err(Error::Auth(_))
    ));
    let mut unbound_owner_gh = owner_keyring_gh.clone();
    unbound_owner_gh.token = Some("owner-pub-secret".into());
    assert!(matches!(
        bot_request::verify_owner(&unbound_owner_gh, &s, "beta").await,
        Err(Error::Auth(_))
    ));
    assert!(matches!(
        bot_request::check(&unbound_owner_gh, &s, "alpha", 7, HEAD).await,
        Err(Error::Auth(_))
    ));
    let refused_log = std::fs::read_to_string(&log_path).unwrap();
    assert!(
        refused_log.is_empty(),
        "host-mismatched or unbound explicit owner tokens must not invoke gh:\n{refused_log}"
    );

    // 4. Owner login mismatch on the resolved enterprise host is rejected.
    let mut wrong_owner_s = s.clone();
    wrong_owner_s.resolved_repos.get_mut("beta").unwrap().owner = "other-owner".into();
    assert!(
        bot_request::verify_owner(&owner_keyring_gh, &wrong_owner_s, "beta")
            .await
            .is_err(),
        "verify_owner must reject a login that does not match the resolved profile owner"
    );

    // 5. Non-GitHub forge profile (`gamma`, Forgejo) is refused BEFORE any CLI invocation.
    std::fs::write(&log_path, "").unwrap();
    assert!(matches!(
        bot_request::verify_owner(&owner_keyring_gh, &s, "gamma").await,
        Err(Error::Unsupported(ref op)) if op == "bot_request"
    ));
    assert!(matches!(
        bot_request::check(&owner_keyring_gh, &s, "gamma", 7, HEAD).await,
        Err(Error::Unsupported(ref op)) if op == "bot_request"
    ));
    if let Some(h) = &hub_opt {
        let bus: Bus = crate::live_tests::bus(h).await;
        assert!(matches!(
            bot_request::request(&owner_keyring_gh, &s, &bus, "gamma", 7, HEAD).await,
            Err(Error::Unsupported(ref op)) if op == "bot_request"
        ));
    }
    let fj_log = std::fs::read_to_string(&log_path).unwrap();
    assert!(
        fj_log.is_empty(),
        "unsupported Forgejo profile must not invoke gh before refusing:\n{fj_log}"
    );
}

/// Real process-launch + live JetStream test exercising the production `bump::execute` entry path
/// and `bump::push_owner_tag` credential/host binding on an enterprise GitHub profile with
/// distinct synthetic owner and fleet credentials.
#[cfg(feature = "integration-tests")]
#[tokio::test]
async fn bump_execute_and_tag_push_bind_resolved_host_owner_and_credentials() {
    use base64::Engine as _;
    use std::os::unix::fs::PermissionsExt as _;

    let release_toml = r#"[[release]]
[release.version]
scheme="semver"
tag="v{version}"
sources=[{kind="file",path="VERSION"}]
[release.trigger]
kind="tag"
workflows=["Ship"]
timeout="10m"
[[release.target]]
name="archive"
kind="github-release"
assets=["beta-{version}.zip"]
checksums="sha256"
"#;
    let version_text = "1.2.3\n";
    let b64 = |text: &str| base64::engine::general_purpose::STANDARD.encode(text.as_bytes());
    let release_content = json!({
        "type": "file",
        "encoding": "base64",
        "content": b64(release_toml),
    })
    .to_string();
    let version_content = json!({
        "type": "file",
        "encoding": "base64",
        "content": b64(version_text),
    })
    .to_string();
    let workflow_text = "name: Ship\non: push\njobs:\n  ship:\n    env:\n      SHIP_TOKEN: ${{ vars.SHIP_TOKEN }}\n      SHIP_KEY: ${{ secrets.SHIP_KEY }}\n";
    let workflow_content = json!({
        "type": "file",
        "encoding": "base64",
        "content": b64(workflow_text),
    })
    .to_string();

    let dir = tempfile::tempdir().unwrap();
    std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
    let log_path = dir.path().join("bump-execute.log");
    let release_json_path = dir.path().join("release.json");
    let version_json_path = dir.path().join("version.json");
    let workflow_json_path = dir.path().join("workflow.json");
    let pull_json_path = dir.path().join("pull.json");
    std::fs::write(&release_json_path, &release_content).unwrap();
    std::fs::write(&version_json_path, &version_content).unwrap();
    std::fs::write(&workflow_json_path, &workflow_content).unwrap();

    let branch = format!("release-bump/beta/1.2.4/{MAIN}");
    let pull_json = json!({
        "number": 7,
        "state": "open",
        "merged": false,
        "mergeable": true,
        "mergeable_state": "clean",
        "draft": false,
        "title": "Release 1.2.4",
        "html_url": "https://forge-ent.example.test/service/ent-owner/beta/pull/7",
        "user": {"login": "fleet-bot"},
        "head": {
            "sha": HEAD,
            "ref": branch,
            "repo": {"full_name": "ent-owner/beta"}
        },
        "base": {
            "sha": MAIN,
            "ref": "main",
            "repo": {"full_name": "ent-owner/beta"}
        },
        "merge_commit_sha": null,
        "labels": [{"name": "tier-1"}]
    })
    .to_string();
    std::fs::write(&pull_json_path, &pull_json).unwrap();

    let draft = dir.path().join("gh.draft");
    let program = dir.path().join("gh");
    let tree_sha = "3333333333333333333333333333333333333333";
    let script = format!(
        r#"#!/bin/sh
set -eu
classify_slot() {{
  case "${{1:-}}" in
    "") printf 'empty' ;;
    "release-ent-owner-tok") printf 'ent-owner' ;;
    "release-ent-fleet-tok") printf 'ent-fleet' ;;
    "release-pub-owner-tok") printf 'pub-owner' ;;
    *) printf 'nonempty-other' ;;
  esac
}}
ent_slot="$(classify_slot "${{GH_ENTERPRISE_TOKEN:-}}")"
printf 'GH_TOKEN=%s|GH_ENTERPRISE_TOKEN=%s|GITHUB_TOKEN=%s|GITHUB_ENTERPRISE_TOKEN=%s|ARGV=%s\n' \
  "$(classify_slot "${{GH_TOKEN:-}}")" \
  "$ent_slot" \
  "$(classify_slot "${{GITHUB_TOKEN:-}}")" \
  "$(classify_slot "${{GITHUB_ENTERPRISE_TOKEN:-}}")" \
  "$(printf '%s' "$*" | tr '\n' ' ')" >> "{log}"
inc=0
for arg in "$@"; do
  [ "$arg" = "--include" ] && inc=1
done
hdr() {{
  [ "$inc" = 1 ] && printf 'HTTP/2.0 200 OK\r\n\r\n'
  return 0
}}
case "$*" in
  *"--hostname forge-ent.example.test"*"https://forge-ent.example.test/service/v3/user")
    hdr
    if [ "$ent_slot" = "ent-owner" ]; then
      printf '{{"login":"ent-owner"}}'
    elif [ "$ent_slot" = "ent-fleet" ]; then
      printf '{{"login":"fleet-bot"}}'
    else
      echo "unexpected token slot on /user" >&2
      exit 1
    fi
    ;;
  *"--hostname forge-ent.example.test"*"https://forge-ent.example.test/service/v3/repos/ent-owner/beta/git/ref/heads/main")
    hdr
    printf '{{"object":{{"sha":"{main}"}}}}'
    ;;
  *"--hostname forge-ent.example.test"*"https://forge-ent.example.test/service/v3/repos/ent-owner/beta/contents/VERSION?ref={main}")
    hdr
    cat "{version_json}"
    ;;
  *"--hostname forge-ent.example.test"*"https://forge-ent.example.test/service/v3/repos/ent-owner/beta/contents/release.toml?ref={main}")
    hdr
    cat "{release_json}"
    ;;
  *"--hostname forge-ent.example.test"*"https://forge-ent.example.test/service/v3/repos/ent-owner/beta/tags?per_page=100")
    hdr
    printf '[]'
    ;;
  *"--hostname forge-ent.example.test"*"https://forge-ent.example.test/service/v3/repos/ent-owner/beta/issues?state=open&labels=release-blocker&per_page=1")
    hdr
    printf '[]'
    ;;
  *"--hostname forge-ent.example.test"*"https://forge-ent.example.test/service/v3/repos/ent-owner/beta/actions/workflows?per_page=100")
    hdr
    printf '{{"workflows":[{{"id":1,"name":"Ship","state":"active","path":".github/workflows/ship.yml"}}]}}'
    ;;
  *"--hostname forge-ent.example.test"*"https://forge-ent.example.test/service/v3/repos/ent-owner/beta/contents/.github/workflows/ship.yml?ref="*)
    hdr
    cat "{workflow_json}"
    ;;
  *"--hostname forge-ent.example.test"*"https://forge-ent.example.test/service/v3/repos/ent-owner/beta/actions/variables?per_page=100")
    hdr
    printf '{{"total_count":1,"variables":[{{"name":"SHIP_TOKEN"}}]}}'
    ;;
  *"--hostname forge-ent.example.test"*"https://forge-ent.example.test/service/v3/repos/ent-owner/beta/actions/secrets?per_page=100")
    hdr
    printf '{{"total_count":1,"secrets":[{{"name":"SHIP_KEY"}}]}}'
    ;;
  *"--hostname forge-ent.example.test"*"https://forge-ent.example.test/service/v3/repos/ent-owner/beta/actions/workflows/1/runs?"*)
    hdr
    printf '{{"workflow_runs":[]}}'
    ;;
  *"--hostname forge-ent.example.test"*"https://forge-ent.example.test/service/v3/repos/ent-owner/beta/git/trees/{main}?recursive=1")
    hdr
    printf '{{"truncated":false,"tree":[{{"path":"VERSION","mode":"100644","type":"blob","sha":"{tree}"}}]}}'
    ;;
  *"--hostname forge-ent.example.test"*"https://forge-ent.example.test/service/v3/repos/ent-owner/beta/git/commits/{main}")
    hdr
    printf '{{"tree":{{"sha":"{tree}"}}}}'
    ;;
  *"--hostname forge-ent.example.test"*"-X POST"*"https://forge-ent.example.test/service/v3/repos/ent-owner/beta/git/trees"*)
    cat >/dev/null
    printf '{{"sha":"{tree}"}}'
    ;;
  *"--hostname forge-ent.example.test"*"-X POST"*"https://forge-ent.example.test/service/v3/repos/ent-owner/beta/git/commits"*)
    cat >/dev/null
    printf '{{"sha":"{head}"}}'
    ;;
  *"--hostname forge-ent.example.test"*"https://forge-ent.example.test/service/v3/repos/ent-owner/beta/git/ref/heads/release-bump/"*)
    hdr
    printf '{{"object":{{"sha":"{head}"}}}}'
    ;;
  *"--hostname forge-ent.example.test"*"https://forge-ent.example.test/service/v3/repos/ent-owner/beta/pulls?head="*)
    hdr
    printf '['
    cat "{pull_json}"
    printf ']'
    ;;
  *"--hostname forge-ent.example.test"*"-X POST"*"https://forge-ent.example.test/service/v3/repos/ent-owner/beta/issues/7/comments"*)
    cat >/dev/null
    printf '{{"created_at":"2026-12-03T16:30:00Z"}}'
    ;;
  *"--hostname forge-ent.example.test"*"https://forge-ent.example.test/service/v3/repos/ent-owner/beta/issues/7/comments?per_page=100"*)
    hdr
    printf '[]'
    ;;
  *"--hostname forge-ent.example.test"*"https://forge-ent.example.test/service/v3/repos/ent-owner/beta/pulls/7/reviews?per_page=100"*)
    hdr
    printf '[]'
    ;;
  *"--hostname forge-ent.example.test"*"https://forge-ent.example.test/service/v3/repos/ent-owner/beta/pulls/7")
    hdr
    cat "{pull_json}"
    ;;
  *)
    echo "unexpected gh invocation: $*" >&2
    exit 1
    ;;
esac
"#,
        log = log_path.display(),
        main = MAIN,
        head = HEAD,
        tree = tree_sha,
        version_json = version_json_path.display(),
        release_json = release_json_path.display(),
        workflow_json = workflow_json_path.display(),
        pull_json = pull_json_path.display(),
    );
    std::fs::write(&draft, script).unwrap();
    assert!(
        std::process::Command::new("cp")
            .args([&draft, &program])
            .status()
            .unwrap()
            .success()
    );
    std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o700)).unwrap();

    let mut s = settings();
    s.owner = "pub-owner".into();
    s.note_authors = vec!["fleet-bot".into()];
    s.review_bot = "chatgpt-codex-connector".into();
    s.repos = vec!["beta".into(), "gamma".into()];
    let ent_resolved = ResolvedRepo::new(
        "beta",
        ForgeProvider::Github,
        "ent-owner",
        "https://forge-ent.example.test/service",
        "https://forge-ent.example.test/service/v3",
        "https://forge-ent.example.test/service/ent-owner/beta.git",
    );
    let fj_resolved = ResolvedRepo::new(
        "gamma",
        ForgeProvider::Forgejo,
        "fj-owner",
        "https://forgejo.example.test/forge",
        "https://forgejo.example.test/forge/api/v1",
        "https://forgejo.example.test/forge/fj-owner/gamma.git",
    );
    s.resolved_repos.insert("beta".into(), ent_resolved.clone());
    s.resolved_repos.insert("gamma".into(), fj_resolved.clone());

    let base_cli = exec::GhCli {
        launch: exec::GhLaunch::Release,
        program: program.display().to_string(),
        timeout: Duration::from_secs(10),
        scrub_env: vec![
            "GH_TOKEN".into(),
            "GH_ENTERPRISE_TOKEN".into(),
            "GITHUB_TOKEN".into(),
            "GITHUB_ENTERPRISE_TOKEN".into(),
            "GH_HOST".into(),
        ],
        ..exec::GhCli::default()
    };
    let ent_owner_gh = base_cli
        .clone()
        .with_host_token("forge-ent.example.test", "release-ent-owner-tok");
    let ent_fleet_gh = base_cli
        .clone()
        .with_host_token("forge-ent.example.test", "release-ent-fleet-tok");
    let pub_owner_gh = base_cli
        .clone()
        .with_host_token("github.com", "release-pub-owner-tok");

    // 1. Tag remote URL resolution & binding refusals (run even without JetStream).
    assert_eq!(
        crate::bump::resolved_git_url(&ent_resolved).unwrap(),
        "https://forge-ent.example.test/service/ent-owner/beta.git"
    );
    let mut ent_empty_web = ent_resolved.clone();
    ent_empty_web.web_base.clear();
    assert_eq!(
        crate::bump::resolved_git_url(&ent_empty_web).unwrap(),
        "https://forge-ent.example.test/service/ent-owner/beta.git"
    );
    for (label, tamper_clone) in [
        (
            "foreign host",
            "https://evil.example.test/service/ent-owner/beta.git",
        ),
        (
            "http scheme",
            "http://forge-ent.example.test/service/ent-owner/beta.git",
        ),
        (
            "different port",
            "https://forge-ent.example.test:8443/service/ent-owner/beta.git",
        ),
        (
            "different owner on same host",
            "https://forge-ent.example.test/service/other-owner/beta.git",
        ),
        (
            "different repo on same host",
            "https://forge-ent.example.test/service/ent-owner/other.git",
        ),
        (
            "userinfo",
            "https://user@forge-ent.example.test/service/ent-owner/beta.git",
        ),
        (
            "traversal",
            "https://forge-ent.example.test/service/ent-owner/../other/beta.git",
        ),
        (
            "query",
            "https://forge-ent.example.test/service/ent-owner/beta.git?x=1",
        ),
    ] {
        let mut tampered = ent_resolved.clone();
        tampered.clone_url = tamper_clone.into();
        assert!(
            crate::bump::resolved_git_url(&tampered).is_err(),
            "resolved_git_url must reject {label}: {tamper_clone}"
        );
    }
    let mut bad_clone = ent_resolved.clone();
    bad_clone.clone_url = "https://evil.example.test/service/ent-owner/beta.git".into();

    assert!(matches!(
        crate::bump::push_owner_tag(
            &pub_owner_gh,
            &ent_resolved,
            "v1.2.4",
            HEAD,
            MAIN,
            Guard::new(None, None),
        )
        .await,
        Err(Error::Auth(_))
    ));
    let mut unbound_gh = base_cli.clone();
    unbound_gh.token = Some("release-ent-owner-tok".into());
    assert!(matches!(
        crate::bump::push_owner_tag(
            &unbound_gh,
            &ent_resolved,
            "v1.2.4",
            HEAD,
            MAIN,
            Guard::new(None, None),
        )
        .await,
        Err(Error::Auth(_))
    ));
    assert!(matches!(
        crate::bump::push_owner_tag(
            &ent_owner_gh,
            &bad_clone,
            "v1.2.4",
            HEAD,
            MAIN,
            Guard::new(None, None),
        )
        .await,
        Err(Error::Invalid(_))
    ));
    assert!(matches!(
        crate::bump::push_owner_tag(
            &ent_owner_gh,
            &fj_resolved,
            "v1.2.4",
            HEAD,
            MAIN,
            Guard::new(None, None),
        )
        .await,
        Err(Error::Unsupported(ref op)) if op == "push_release_tag"
    ));

    // 2. Production `bump::execute` entry path with live isolated JetStream.
    let Some(h) = crate::live_tests::hub() else {
        return;
    };
    let bus: Bus = crate::live_tests::bus(&h).await;
    let cfg_parsed = crate::release::Config::parse("beta", release_toml).unwrap();
    let crate::release::Entry::Sources(release) = cfg_parsed.select("beta", None).unwrap() else {
        panic!("expected release sources");
    };
    let revision = crate::release::import_config(&bus, "beta", release_toml, false)
        .await
        .unwrap()
        .unwrap();
    let make_exec = |repo_name: &'static str| crate::bump::Execution {
        plan: crate::bump::PlanOpts {
            repo: repo_name,
            release,
            revision,
            today: chrono::NaiveDate::from_ymd_opt(2026, 12, 3).unwrap(),
            part: None,
            merge: None,
        },
        interval: Duration::from_millis(10),
    };

    async fn run_bump<G: crate::exec::Gh>(
        gh: &G,
        fleet: &G,
        s: &crate::Settings,
        bus: &Bus,
        opts: crate::bump::Execution<'_>,
        land: impl AsyncFn(u64, &str) -> Result<bool>,
    ) -> Result<crate::bump::Outcome> {
        let repo = opts.plan.repo;
        let hooks = crate::bump::Hooks::new(
            &crate::lock::HubLocks,
            &crate::progress::HubProgress,
            async |guard, pr, head| {
                let checked = crate::guard::Checked::new(gh, guard);
                crate::bot_request::request(&checked, s, bus, repo, pr, head)
                    .await
                    .map(|_| ())
            },
            land,
        );
        Box::pin(crate::bump::execute(gh, fleet, fleet, s, bus, opts, hooks)).await
    }

    // 2a. Cross-host and unbound explicit owner/fleet tokens are refused at `bump::execute` entry
    // with zero gh calls.
    std::fs::write(&log_path, "").unwrap();
    assert!(matches!(
        run_bump(
            &pub_owner_gh,
            &ent_fleet_gh,
            &s,
            &bus,
            make_exec("beta"),
            async |_, _| Ok(false),
        )
        .await,
        Err(Error::Auth(_))
    ));
    let mut unbound_owner = base_cli.clone();
    unbound_owner.token = Some("release-ent-owner-tok".into());
    assert!(matches!(
        run_bump(
            &unbound_owner,
            &ent_fleet_gh,
            &s,
            &bus,
            make_exec("beta"),
            async |_, _| Ok(false),
        )
        .await,
        Err(Error::Auth(_))
    ));
    let mut unbound_fleet = base_cli.clone();
    unbound_fleet.token = Some("release-ent-fleet-tok".into());
    assert!(matches!(
        run_bump(
            &ent_owner_gh,
            &unbound_fleet,
            &s,
            &bus,
            make_exec("beta"),
            async |_, _| Ok(false),
        )
        .await,
        Err(Error::Auth(_))
    ));
    assert!(matches!(
        run_bump(
            &ent_owner_gh,
            &pub_owner_gh,
            &s,
            &bus,
            make_exec("beta"),
            async |_, _| Ok(false),
        )
        .await,
        Err(Error::Auth(_))
    ));
    assert!(
        std::fs::read_to_string(&log_path).unwrap().is_empty(),
        "mismatched or unbound owner/fleet credentials must not spawn gh during bump::execute"
    );

    // 2a-ii. Two-owner control: resolved repo owner in note_authors is excluded consistently by
    // allowed_bump_author (shared by tier.rs and bump/execute.rs).
    let mut two_owner_s = s.clone();
    two_owner_s.note_authors.push("ent-owner".into());
    assert!(!crate::bump::allowed_bump_author(
        "ent-owner",
        "beta",
        &two_owner_s
    ));
    assert!(crate::bump::allowed_bump_author(
        "fleet-bot",
        "beta",
        &two_owner_s
    ));

    // 2a-iii. Durable release journal identity: a completed legacy/other-profile record at the
    // same release name and tip must NOT be returned as a completed release on the new profile,
    // and an unfinished other-profile record must fail closed.
    let prior_done = json!({
        "name": "beta",
        "base": MAIN,
        "current": "1.2.3",
        "next": "1.2.4",
        "tag": "v1.2.4",
        "revision": revision,
        "created": "2026-12-03T12:00:00Z",
        "merge_targets": [],
        "head": HEAD,
        "pr": 99,
        "landed": MAIN,
        "tag_intent": true,
        "tagged": true,
        "status_after": 0,
        "report": {
            "repo": "beta",
            "release": "beta",
            "version": "1.2.4",
            "tag": "v1.2.4",
            "commit": MAIN,
            "pr": 99,
            "assets": [],
            "taps": ["https://github.com/pub-owner/tap/pull/99"]
        },
        "done": true
    });
    let mut prior_unfinished = prior_done.clone();
    prior_unfinished["done"] = json!(false);
    let rev_unfin = bus
        .build_update("bump.beta", prior_unfinished.to_string().as_bytes(), 0)
        .await
        .unwrap();
    let unfin_err = run_bump(
        &ent_owner_gh,
        &ent_fleet_gh,
        &s,
        &bus,
        make_exec("beta"),
        async |_, _| Ok(false),
    )
    .await
    .unwrap_err();
    assert!(
        unfin_err.to_string().contains("different forge profile"),
        "unfinished record from another profile must fail closed, got: {unfin_err}"
    );
    // Replace with completed legacy record at same tip; enterprise execute must NOT return its report.
    bus.build_update("bump.beta", prior_done.to_string().as_bytes(), rev_unfin)
        .await
        .unwrap();
    std::fs::write(&log_path, "").unwrap();

    // 2b. Non-GitHub profile is refused at `bump::execute` entry with zero gh calls.
    assert!(matches!(
        run_bump(
            &ent_owner_gh,
            &ent_fleet_gh,
            &s,
            &bus,
            make_exec("gamma"),
            async |_, _| Ok(false),
        )
        .await,
        Err(Error::Unsupported(ref op)) if op == "bump"
    ));
    assert!(
        std::fs::read_to_string(&log_path).unwrap().is_empty(),
        "Forgejo profile must not spawn gh during bump::execute"
    );

    // 2c. Full production enterprise entry path runs owner(), fleet /user, main_head, plan_snapshot,
    // preflight, prepare, await_landing, and bot_request::request all on forge-ent.example.test.
    let err = run_bump(
        &ent_owner_gh,
        &ent_fleet_gh,
        &s,
        &bus,
        make_exec("beta"),
        async |pr, head| {
            assert_eq!(pr, 7);
            assert_eq!(head, HEAD);
            Err(Error::LandingStopped("stop-after-bot-request".into()))
        },
    )
    .await
    .unwrap_err();
    let exec_log = std::fs::read_to_string(&log_path).unwrap();
    assert!(
        matches!(err, Error::LandingStopped(_)),
        "expected LandingStopped after enterprise bot_request, got {err}\nlog:\n{exec_log}"
    );
    let exec_lines: Vec<&str> = exec_log.lines().collect();
    assert!(
        exec_lines.len() >= 10,
        "expected full enterprise bump::execute sequence:\n{exec_log}"
    );
    for (idx, line) in exec_lines.iter().enumerate() {
        assert!(
            line.contains("--hostname forge-ent.example.test")
                && !line.contains("--hostname github.com"),
            "bump::execute launch #{idx} must pin forge-ent.example.test: {line}"
        );
        assert!(
            line.starts_with("GH_TOKEN=empty|GH_ENTERPRISE_TOKEN=ent-")
                && line.contains("|GITHUB_TOKEN=empty|GITHUB_ENTERPRISE_TOKEN=empty|"),
            "bump::execute launch #{idx} must isolate all credential slots: {line}"
        );
    }
    assert!(
        exec_lines.iter().any(|l| {
            l.starts_with("GH_TOKEN=empty|GH_ENTERPRISE_TOKEN=ent-owner|")
                && l.contains("https://forge-ent.example.test/service/v3/user")
        }),
        "bump::execute owner() must verify on resolved enterprise /user:\n{exec_log}"
    );
    assert!(
        exec_lines.iter().any(|l| {
            l.starts_with("GH_TOKEN=empty|GH_ENTERPRISE_TOKEN=ent-fleet|")
                && l.contains("https://forge-ent.example.test/service/v3/user")
        }),
        "bump::execute fleet login must verify on resolved enterprise /user:\n{exec_log}"
    );
    assert!(
        exec_lines.iter().any(|l| {
            l.starts_with("GH_TOKEN=empty|GH_ENTERPRISE_TOKEN=ent-owner|")
                && l.contains("-X POST")
                && l.contains(
                    "https://forge-ent.example.test/service/v3/repos/ent-owner/beta/issues/7/comments"
                )
        }),
        "bump::execute must reach bot_request comment POST on resolved enterprise host:\n{exec_log}"
    );

    // 3. An unrelated release-back profile cannot override this direct source.
    // Preflight must reach the missing tap grant before creating a PR or tag.
    let tap_release_toml = r#"[[release]]
[release.version]
scheme="semver"
tag="v{version}"
sources=[{kind="file",path="VERSION"}]
[release.trigger]
kind="tag"
workflows=["Ship"]
timeout="10m"
[[release.target]]
name="archive"
kind="github-release"
assets=["beta-{version}.zip"]
checksums="sha256"
[[release.target]]
name="tap"
kind="homebrew-tap"
repo="tap-other"
formula="beta"
flow="workflow-pr"
"#;
    let tap_hub = crate::live_tests::hub().unwrap();
    let tap_bus: Bus = crate::live_tests::bus(&tap_hub).await;
    let tap_rev = crate::release::import_config(&tap_bus, "beta", tap_release_toml, false)
        .await
        .unwrap()
        .unwrap();
    let tap_cfg = crate::release::Config::parse("beta", tap_release_toml).unwrap();
    let crate::release::Entry::Sources(tap_release) = tap_cfg.select("beta", None).unwrap() else {
        panic!("expected release sources");
    };
    let tap_release_content = json!({
        "type": "file",
        "encoding": "base64",
        "content": b64(tap_release_toml),
    })
    .to_string();
    std::fs::write(&release_json_path, &tap_release_content).unwrap();

    for (label, tap_resolved) in [
        (
            "unrelated Forgejo profile",
            ResolvedRepo::new(
                "tap-other",
                ForgeProvider::Forgejo,
                "fj-owner",
                "https://forgejo.example.test/forge",
                "https://forgejo.example.test/forge/api/v1",
                "https://forgejo.example.test/forge/fj-owner/tap-other.git",
            ),
        ),
        (
            "unrelated GitHub profile",
            ResolvedRepo::from_legacy_github(
                "pub-owner",
                "tap-other",
                "https://github.com/pub-owner/tap-other.git",
            ),
        ),
    ] {
        let mut s_tap = s.clone();
        s_tap.tap.repo = "tap-other".into();
        s_tap.release_profile = Some(tap_profile(&tap_resolved));
        std::fs::write(&log_path, "").unwrap();
        let err = run_bump(
            &ent_owner_gh,
            &ent_fleet_gh,
            &s_tap,
            &tap_bus,
            crate::bump::Execution {
                plan: crate::bump::PlanOpts {
                    repo: "beta",
                    release: tap_release,
                    revision: tap_rev,
                    today: chrono::NaiveDate::from_ymd_opt(2026, 12, 3).unwrap(),
                    part: None,
                    merge: None,
                },
                interval: Duration::from_millis(10),
            },
            async |_, _| Ok(false),
        )
        .await
        .unwrap_err();
        assert!(
            err.to_string().contains("api_token_file"),
            "{label} must leave direct tap preflight on the source route, got: {err}"
        );
        let preflight_log = std::fs::read_to_string(&log_path).unwrap();
        assert!(
            !preflight_log.contains("-X POST"),
            "{label} must fail before any write:\n{preflight_log}"
        );
    }
}

#[cfg(feature = "integration-tests")]
fn tap_profile(target: &ResolvedRepo) -> hgl_ai_config::ResolvedProfile {
    hgl_ai_config::ResolvedProfile {
        profile_id: "public".into(),
        provider: target.provider,
        owner: target.owner.clone(),
        web_base: target.web_base.clone(),
        api_base: target.api_base.clone(),
        clone_url: target.clone_url.replace("tap-other", "{repo}"),
        legacy_github: target.legacy_github,
    }
}

/// Resumed journal records must revalidate tap authorization and rendered templates BEFORE
/// creating a PR, landing a PR, setting `tag_intent`, or pushing a release tag.
#[cfg(feature = "integration-tests")]
#[tokio::test]
async fn bump_resume_revalidates_changed_tap_target_before_publication() {
    use base64::Engine as _;
    use std::os::unix::fs::PermissionsExt as _;
    use std::sync::atomic::{AtomicUsize, Ordering};

    let Some(h) = crate::live_tests::hub() else {
        return;
    };
    let bus: Bus = crate::live_tests::bus(&h).await;

    let release_toml = r#"[[release]]
[release.version]
scheme="semver"
tag="v{version}"
sources=[{kind="file",path="VERSION"}]
[release.trigger]
kind="tag"
workflows=["Ship"]
timeout="10m"
[[release.target]]
name="archive"
kind="github-release"
assets=["beta-{version}.zip"]
checksums="sha256"
[[release.target]]
name="tap"
kind="homebrew-tap"
repo="tap-other"
formula="beta"
flow="workflow-pr"
"#;
    let rev = crate::release::import_config(&bus, "beta", release_toml, false)
        .await
        .unwrap()
        .unwrap();
    let cfg_parsed = crate::release::Config::parse("beta", release_toml).unwrap();
    let crate::release::Entry::Sources(release) = cfg_parsed.select("beta", None).unwrap() else {
        panic!("expected release sources");
    };

    let b64 = |text: &str| base64::engine::general_purpose::STANDARD.encode(text.as_bytes());
    let content_blob = |text: &str| {
        json!({
            "type": "file",
            "encoding": "base64",
            "content": b64(text),
        })
        .to_string()
    };

    let dir = tempfile::tempdir().unwrap();
    std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
    let log_path = dir.path().join("resume-bump.log");
    let main_sha_path = dir.path().join("main-sha.txt");
    let release_json_path = dir.path().join("release.json");
    let version_json_path = dir.path().join("version.json");
    let workflow_json_path = dir.path().join("workflow.json");
    let base_tmpl_path = dir.path().join("base-tmpl.json");
    let merged_tmpl_path = dir.path().join("merged-tmpl.json");
    let pull_json_path = dir.path().join("pull.json");

    let merged_sha = "4444444444444444444444444444444444444444";
    let tree_sha = "3333333333333333333333333333333333333333";
    let valid_tmpl = "url \"{{url:beta-1.2.4.zip}}\"\nsha256 \"{{sha256:beta-1.2.4.zip}}\"\n";
    let workflow_text = "name: Ship\non: push\njobs:\n  ship:\n    env:\n      SHIP_TOKEN: ${{ vars.SHIP_TOKEN }}\n      SHIP_KEY: ${{ secrets.SHIP_KEY }}\n";

    std::fs::write(&main_sha_path, MAIN).unwrap();
    std::fs::write(&release_json_path, content_blob(release_toml)).unwrap();
    std::fs::write(&version_json_path, content_blob("1.2.3\n")).unwrap();
    std::fs::write(&workflow_json_path, content_blob(workflow_text)).unwrap();
    std::fs::write(&base_tmpl_path, content_blob(valid_tmpl)).unwrap();
    std::fs::write(&merged_tmpl_path, content_blob(valid_tmpl)).unwrap();

    let branch = format!("release-bump/beta/1.2.4/{MAIN}");
    let open_pull_json = json!({
        "number": 7,
        "state": "open",
        "merged": false,
        "mergeable": true,
        "mergeable_state": "clean",
        "draft": false,
        "title": "Release 1.2.4",
        "html_url": "https://forge-ent.example.test/service/ent-owner/beta/pull/7",
        "user": {"login": "fleet-bot"},
        "head": {
            "sha": HEAD,
            "ref": branch,
            "repo": {"full_name": "ent-owner/beta"}
        },
        "base": {
            "sha": MAIN,
            "ref": "main",
            "repo": {"full_name": "ent-owner/beta"}
        },
        "merge_commit_sha": null,
        "labels": [{"name": "tier-1"}]
    })
    .to_string();
    std::fs::write(&pull_json_path, &open_pull_json).unwrap();

    let draft = dir.path().join("gh.draft");
    let program = dir.path().join("gh");
    let script = format!(
        r#"#!/bin/sh
set -eu
printf '%s\n' "$*" >> "{log}"
hdr() {{
  printf 'HTTP/2 200\r\ncontent-type: application/json\r\n\r\n'
}}
MAIN_SHA="$(cat "{main_sha}")"
case "$*" in
  *"--hostname forge-ent.example.test"*"https://forge-ent.example.test/service/v3/installation/repositories?per_page=2")
    hdr
    if [ "${{GH_ENTERPRISE_TOKEN:-}}" = "fixture-other-owner" ]; then
      printf '{{"total_count":1,"repositories":[{{"full_name":"pub-owner/tap-other"}}]}}'
    else
      test "${{GH_ENTERPRISE_TOKEN:-}}" = "fixture-tap-fleet"
      printf '{{"total_count":1,"repositories":[{{"full_name":"ent-owner/tap-other"}}]}}'
    fi
    ;;
  *"--hostname forge-ent.example.test"*"https://forge-ent.example.test/service/v3/user")
    hdr
    if [ "${{GH_ENTERPRISE_TOKEN:-}}" = "release-ent-owner-tok" ]; then
      printf '{{"login":"ent-owner"}}'
    else
      printf '{{"login":"fleet-bot"}}'
    fi
    ;;
  *"--hostname forge-ent.example.test"*"https://forge-ent.example.test/service/v3/repos/ent-owner/beta/git/ref/heads/main")
    hdr
    printf '{{"object":{{"sha":"%s"}}}}' "$MAIN_SHA"
    ;;
  *"--hostname forge-ent.example.test"*"https://forge-ent.example.test/service/v3/repos/ent-owner/beta/contents/VERSION?ref="*)
    hdr
    cat "{version_json}"
    ;;
  *"--hostname forge-ent.example.test"*"https://forge-ent.example.test/service/v3/repos/ent-owner/beta/contents/release.toml?ref="*)
    hdr
    cat "{release_json}"
    ;;
  *"--hostname forge-ent.example.test"*"https://forge-ent.example.test/service/v3/repos/ent-owner/beta/contents/packaging/beta.rb.tmpl?ref={main}")
    hdr
    cat "{base_tmpl}"
    ;;
  *"--hostname forge-ent.example.test"*"https://forge-ent.example.test/service/v3/repos/ent-owner/beta/contents/packaging/beta.rb.tmpl?ref={merged}")
    hdr
    cat "{merged_tmpl}"
    ;;
  *"--hostname forge-ent.example.test"*"https://forge-ent.example.test/service/v3/repos/ent-owner/beta/tags?per_page=100")
    hdr
    printf '[]'
    ;;
  *"--hostname forge-ent.example.test"*"https://forge-ent.example.test/service/v3/repos/ent-owner/beta/issues?state=open&labels=release-blocker&per_page=1")
    hdr
    printf '[]'
    ;;
  *"--hostname forge-ent.example.test"*"https://forge-ent.example.test/service/v3/repos/ent-owner/beta/actions/workflows?per_page=100")
    hdr
    printf '{{"workflows":[{{"id":1,"name":"Ship","state":"active","path":".github/workflows/ship.yml"}}]}}'
    ;;
  *"--hostname forge-ent.example.test"*"https://forge-ent.example.test/service/v3/repos/ent-owner/beta/contents/.github/workflows/ship.yml?ref="*)
    hdr
    cat "{workflow_json}"
    ;;
  *"--hostname forge-ent.example.test"*"https://forge-ent.example.test/service/v3/repos/ent-owner/beta/actions/variables?per_page=100")
    hdr
    printf '{{"total_count":1,"variables":[{{"name":"SHIP_TOKEN"}}]}}'
    ;;
  *"--hostname forge-ent.example.test"*"https://forge-ent.example.test/service/v3/repos/ent-owner/beta/actions/secrets?per_page=100")
    hdr
    printf '{{"total_count":1,"secrets":[{{"name":"SHIP_KEY"}}]}}'
    ;;
  *"--hostname forge-ent.example.test"*"https://forge-ent.example.test/service/v3/repos/ent-owner/beta/actions/workflows/1/runs?"*)
    hdr
    printf '{{"workflow_runs":[]}}'
    ;;
  *"--hostname forge-ent.example.test"*"https://forge-ent.example.test/service/v3/repos/ent-owner/beta/git/trees/{main}?recursive=1")
    hdr
    printf '{{"truncated":false,"tree":[{{"path":"VERSION","mode":"100644","type":"blob","sha":"{tree}"}}]}}'
    ;;
  *"--hostname forge-ent.example.test"*"https://forge-ent.example.test/service/v3/repos/ent-owner/beta/git/commits/{main}")
    hdr
    printf '{{"tree":{{"sha":"{tree}"}}}}'
    ;;
  *"--hostname forge-ent.example.test"*"-X POST"*"https://forge-ent.example.test/service/v3/repos/ent-owner/beta/git/trees"*)
    cat >/dev/null
    printf '{{"sha":"{tree}"}}'
    ;;
  *"--hostname forge-ent.example.test"*"-X POST"*"https://forge-ent.example.test/service/v3/repos/ent-owner/beta/git/commits"*)
    cat >/dev/null
    printf '{{"sha":"{head}"}}'
    ;;
  *"--hostname forge-ent.example.test"*"https://forge-ent.example.test/service/v3/repos/ent-owner/beta/git/ref/heads/release-bump/"*)
    hdr
    printf '{{"object":{{"sha":"{head}"}}}}'
    ;;
  *"--hostname forge-ent.example.test"*"https://forge-ent.example.test/service/v3/repos/ent-owner/beta/git/ref/tags/v1.2.4")
    echo "gh: Not Found (HTTP 404)" >&2
    exit 1
    ;;
  *"--hostname forge-ent.example.test"*"https://forge-ent.example.test/service/v3/repos/ent-owner/beta/pulls?head="*)
    hdr
    printf '['
    cat "{pull_json}"
    printf ']'
    ;;
  *"--hostname forge-ent.example.test"*"https://forge-ent.example.test/service/v3/repos/ent-owner/beta/pulls/7")
    hdr
    cat "{pull_json}"
    ;;
  *)
    echo "unexpected gh invocation: $*" >&2
    exit 1
    ;;
esac
"#,
        log = log_path.display(),
        main_sha = main_sha_path.display(),
        main = MAIN,
        merged = merged_sha,
        head = HEAD,
        tree = tree_sha,
        version_json = version_json_path.display(),
        release_json = release_json_path.display(),
        workflow_json = workflow_json_path.display(),
        base_tmpl = base_tmpl_path.display(),
        merged_tmpl = merged_tmpl_path.display(),
        pull_json = pull_json_path.display(),
    );
    std::fs::write(&draft, script).unwrap();
    assert!(
        std::process::Command::new("cp")
            .args([&draft, &program])
            .status()
            .unwrap()
            .success()
    );
    std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o700)).unwrap();

    let mut s = settings();
    s.owner = "ent-owner".into();
    s.note_authors = vec!["fleet-bot".into()];
    s.review_bot = String::new();
    s.repos = vec!["beta".into()];
    let ent_source = ResolvedRepo::new(
        "beta",
        ForgeProvider::Github,
        "ent-owner",
        "https://forge-ent.example.test/service",
        "https://forge-ent.example.test/service/v3",
        "https://forge-ent.example.test/service/ent-owner/beta.git",
    );
    s.resolved_repos.insert("beta".into(), ent_source);
    // This unrelated public release-back destination must never receive a
    // direct bump's enterprise grant or determine the tap's owner.
    s.release_profile = Some(tap_profile(&ResolvedRepo::from_legacy_github(
        "pub-owner",
        "tap-other",
        "https://github.com/pub-owner/tap-other.git",
    )));
    s.tap.repo = "tap-other".into();
    let tap_api = tempfile::NamedTempFile::new().unwrap();
    std::fs::write(tap_api.path(), "fixture-tap-fleet").unwrap();
    s.tap.api_token_file = Some(tap_api.path().display().to_string());

    let base_cli = exec::GhCli {
        launch: exec::GhLaunch::Release,
        program: program.display().to_string(),
        timeout: Duration::from_secs(10),
        scrub_env: vec![
            "GH_TOKEN".into(),
            "GH_ENTERPRISE_TOKEN".into(),
            "GITHUB_TOKEN".into(),
            "GITHUB_ENTERPRISE_TOKEN".into(),
            "GH_HOST".into(),
        ],
        ..exec::GhCli::default()
    };
    let ent_owner_gh = base_cli
        .clone()
        .with_host_token("forge-ent.example.test", "release-ent-owner-tok");
    let ent_fleet_gh = base_cli
        .clone()
        .with_host_token("forge-ent.example.test", "release-ent-fleet-tok");

    async fn run_bump<G: crate::exec::Gh>(
        gh: &G,
        fleet: &G,
        s: &crate::Settings,
        bus: &Bus,
        opts: crate::bump::Execution<'_>,
        land: impl AsyncFn(u64, &str) -> Result<bool>,
    ) -> Result<crate::bump::Outcome> {
        let repo = opts.plan.repo;
        let hooks = crate::bump::Hooks::new(
            &crate::lock::HubLocks,
            &crate::progress::HubProgress,
            async |guard, pr, head| {
                let checked = crate::guard::Checked::new(gh, guard);
                crate::bot_request::request(&checked, s, bus, repo, pr, head)
                    .await
                    .map(|_| ())
            },
            land,
        );
        Box::pin(crate::bump::execute(gh, fleet, fleet, s, bus, opts, hooks)).await
    }

    let execution = || crate::bump::Execution {
        plan: crate::bump::PlanOpts {
            repo: "beta",
            release,
            revision: rev,
            today: chrono::NaiveDate::from_ymd_opt(2026, 12, 3).unwrap(),
            part: None,
            merge: None,
        },
        interval: Duration::from_millis(10),
    };
    // Test this before creating a journal. A changed source on resume
    // would fail the journal identity check before reaching tap preflight.
    let mut missing_web = s.clone();
    let source = missing_web.resolved_repos.get_mut("beta").unwrap();
    source.profile_id = "enterprise".into();
    source.web_base.clear();
    let err = run_bump(
        &ent_owner_gh,
        &ent_fleet_gh,
        &missing_web,
        &bus,
        execution(),
        async |_, _| panic!("empty source web_base must block landing"),
    )
    .await
    .unwrap_err();
    assert!(
        err.to_string()
            .contains("web_base on source profile \"enterprise\""),
        "expected the source profile's missing web_base, got: {err}"
    );
    assert!(bus.build_get("bump.beta").await.unwrap().is_none());
    let log = std::fs::read_to_string(&log_path).unwrap();
    assert!(!log.contains("-X POST") && !log.contains("-X PUT"), "{log}");

    // Stage A: Create a real unfinished journal record with a valid same-host tap, then stop
    // before landing the bump PR.
    let err = run_bump(
        &ent_owner_gh,
        &ent_fleet_gh,
        &s,
        &bus,
        execution(),
        async |_, _| Err(Error::Invalid("stop before landing".into())),
    )
    .await
    .unwrap_err();
    assert!(
        err.to_string().contains("stop before landing"),
        "expected initial run to journal and stop in land callback, got: {err}"
    );
    let journal_entry = bus.build_get("bump.beta").await.unwrap().unwrap();
    let journal_val: Value = serde_json::from_slice(&journal_entry.value).unwrap();
    assert_eq!(journal_val["done"], false);
    assert_eq!(journal_val["pr"], 7);
    assert_eq!(journal_val["tag_intent"], false);

    let mut renamed = s.tap.clone();
    renamed.repo = "renamed".into();
    let mut missing = s.tap.clone();
    missing.api_token_file = None;
    let mut wrong_owner = s.tap.clone();
    let other_grant = tempfile::NamedTempFile::new().unwrap();
    std::fs::write(other_grant.path(), "fixture-other-owner").unwrap();
    wrong_owner.api_token_file = Some(other_grant.path().display().to_string());
    let bad_taps = [
        ("github.tap.repo", renamed),
        ("api_token_file", missing),
        (
            "installation grant must select only the configured tap",
            wrong_owner,
        ),
    ];

    for (label, tap) in &bad_taps {
        let mut s_mut = s.clone();
        s_mut.tap = tap.clone();
        std::fs::write(&log_path, "").unwrap();
        let land_calls = AtomicUsize::new(0);
        let err = run_bump(
            &ent_owner_gh,
            &ent_fleet_gh,
            &s_mut,
            &bus,
            crate::bump::Execution {
                plan: crate::bump::PlanOpts {
                    repo: "beta",
                    release,
                    revision: rev,
                    today: chrono::NaiveDate::from_ymd_opt(2026, 12, 3).unwrap(),
                    part: None,
                    merge: None,
                },
                interval: Duration::from_millis(10),
            },
            async |_, _| {
                land_calls.fetch_add(1, Ordering::SeqCst);
                Ok(true)
            },
        )
        .await
        .unwrap_err();
        assert!(
            err.to_string().contains(label),
            "expected {label}, got: {err}"
        );
        assert_eq!(
            land_calls.load(Ordering::SeqCst),
            0,
            "pre-landing resume ({label}) must reject before landing PR"
        );
        let log = std::fs::read_to_string(&log_path).unwrap();
        assert!(
            !log.contains("-X POST") && !log.contains("-X PUT"),
            "pre-landing resume ({label}) must perform zero writes:\n{log}"
        );
    }

    // Previously valid uppercase `.LOCK` tap branch components (both final and intermediate)
    // must remain accepted on resume (matching `git check-ref-format --branch`).
    for ok_branch in ["release/{version}.LOCK", "release.LOCK/{version}"] {
        let upper_lock_toml = format!(
            r#"[[release]]
[release.version]
scheme="semver"
tag="v{{version}}"
sources=[{{kind="file",path="VERSION"}}]
[release.trigger]
kind="tag"
workflows=["Ship"]
timeout="10m"
[[release.target]]
name="archive"
kind="github-release"
assets=["beta-{{version}}.zip"]
checksums="sha256"
[[release.target]]
name="tap"
kind="homebrew-tap"
repo="tap-other"
formula="beta"
flow="workflow-pr"
branch="{ok_branch}"
"#
        );
        let upper_cfg = crate::release::Config::parse("beta", &upper_lock_toml).unwrap();
        let crate::release::Entry::Sources(upper_release) = upper_cfg.select("beta", None).unwrap()
        else {
            panic!("expected release sources");
        };
        let land_calls = AtomicUsize::new(0);
        let err = run_bump(
            &ent_owner_gh,
            &ent_fleet_gh,
            &s,
            &bus,
            crate::bump::Execution {
                plan: crate::bump::PlanOpts {
                    repo: "beta",
                    release: upper_release,
                    revision: rev,
                    today: chrono::NaiveDate::from_ymd_opt(2026, 12, 3).unwrap(),
                    part: None,
                    merge: None,
                },
                interval: Duration::from_millis(10),
            },
            async |_, _| {
                land_calls.fetch_add(1, Ordering::SeqCst);
                Err(Error::Invalid(
                    "reached land with valid .LOCK tap branch".into(),
                ))
            },
        )
        .await
        .unwrap_err();
        assert!(
            err.to_string()
                .contains("reached land with valid .LOCK tap branch"),
            "resumed uppercase .LOCK branch {ok_branch} must pass target validation, got: {err}"
        );
        assert_eq!(
            land_calls.load(Ordering::SeqCst),
            1,
            "resumed uppercase .LOCK branch {ok_branch} must reach landing"
        );
    }

    // Stage B: Advance the unfinished journal to post-landing / pre-tag (`landed: Some(merged)`,
    // `tag_intent: false`, `tagged: false`) and verify changed tap settings and a broken landed
    // template are rejected before setting `tag_intent` or pushing any tag.
    let mut landed_record = journal_val;
    landed_record["landed"] = json!(merged_sha);
    bus.build_update(
        "bump.beta",
        &serde_json::to_vec(&landed_record).unwrap(),
        journal_entry.revision,
    )
    .await
    .unwrap();
    std::fs::write(&main_sha_path, merged_sha).unwrap();
    let merged_pull_json = json!({
        "number": 7,
        "state": "closed",
        "merged": true,
        "merged_at": "2026-12-03T17:00:00Z",
        "mergeable": true,
        "mergeable_state": "clean",
        "draft": false,
        "title": "Release 1.2.4",
        "html_url": "https://forge-ent.example.test/service/ent-owner/beta/pull/7",
        "user": {"login": "fleet-bot"},
        "head": {
            "sha": HEAD,
            "ref": branch,
            "repo": {"full_name": "ent-owner/beta"}
        },
        "base": {
            "sha": MAIN,
            "ref": "main",
            "repo": {"full_name": "ent-owner/beta"}
        },
        "merge_commit_sha": merged_sha,
        "labels": [{"name": "tier-1"}]
    })
    .to_string();
    std::fs::write(&pull_json_path, &merged_pull_json).unwrap();

    for (label, tap) in &bad_taps {
        let mut s_mut = s.clone();
        s_mut.tap = tap.clone();
        std::fs::write(&log_path, "").unwrap();
        let err = run_bump(
            &ent_owner_gh,
            &ent_fleet_gh,
            &s_mut,
            &bus,
            crate::bump::Execution {
                plan: crate::bump::PlanOpts {
                    repo: "beta",
                    release,
                    revision: rev,
                    today: chrono::NaiveDate::from_ymd_opt(2026, 12, 3).unwrap(),
                    part: None,
                    merge: None,
                },
                interval: Duration::from_millis(10),
            },
            async |_, _| Ok(true),
        )
        .await
        .unwrap_err();
        assert!(
            err.to_string().contains(label),
            "expected {label}, got: {err}"
        );
        let after: Value =
            serde_json::from_slice(&bus.build_get("bump.beta").await.unwrap().unwrap().value)
                .unwrap();
        assert_eq!(
            after["tag_intent"], false,
            "pre-tag resume ({label}) must fail before recording tag_intent"
        );
        let log = std::fs::read_to_string(&log_path).unwrap();
        assert!(
            !log.contains("-X POST") && !log.contains("-X PUT"),
            "pre-tag resume ({label}) must perform zero writes:\n{log}"
        );
    }

    // Even with a valid same-host tap, a template regression on the landed commit must be
    // rejected before recording `tag_intent` or pushing a tag.
    std::fs::write(
        &merged_tmpl_path,
        content_blob("url \"{{url:beta-1.2.4.zip}}\"\nsha256 \"{{sha256:beta-1.2.4.zip}}\"\n{{unresolved}}\n"),
    )
    .unwrap();
    std::fs::write(&log_path, "").unwrap();
    let err = run_bump(
        &ent_owner_gh,
        &ent_fleet_gh,
        &s,
        &bus,
        crate::bump::Execution {
            plan: crate::bump::PlanOpts {
                repo: "beta",
                release,
                revision: rev,
                today: chrono::NaiveDate::from_ymd_opt(2026, 12, 3).unwrap(),
                part: None,
                merge: None,
            },
            interval: Duration::from_millis(10),
        },
        async |_, _| Ok(true),
    )
    .await
    .unwrap_err();
    assert!(
        matches!(err, Error::Invalid(_)) && err.to_string().contains("unresolved"),
        "broken landed template on resume must fail closed before tag push, got: {err}"
    );
    let after: Value =
        serde_json::from_slice(&bus.build_get("bump.beta").await.unwrap().unwrap().value).unwrap();
    assert_eq!(after["tag_intent"], false);
    assert_eq!(after["tagged"], false);

    // Stage C: Rendered tap branch components ending in `.lock` (final or intermediate) must be
    // rejected before creating any PR or pushing a release tag on both fresh and resumed paths.
    std::fs::write(&merged_tmpl_path, content_blob(valid_tmpl)).unwrap();
    for bad_branch in ["release/{version}.lock", "release.lock/{version}"] {
        let lock_release_toml = format!(
            r#"[[release]]
[release.version]
scheme="semver"
tag="v{{version}}"
sources=[{{kind="file",path="VERSION"}}]
[release.trigger]
kind="tag"
workflows=["Ship"]
timeout="10m"
[[release.target]]
name="archive"
kind="github-release"
assets=["beta-{{version}}.zip"]
checksums="sha256"
[[release.target]]
name="tap"
kind="homebrew-tap"
repo="tap-other"
formula="beta"
flow="workflow-pr"
branch="{bad_branch}"
"#
        );
        let lock_cfg = crate::release::Config::parse("beta", &lock_release_toml).unwrap();
        let crate::release::Entry::Sources(lock_release) = lock_cfg.select("beta", None).unwrap()
        else {
            panic!("expected release sources");
        };

        // Resumed post-landing / pre-tag path: reject before setting tag_intent or pushing tag.
        std::fs::write(&log_path, "").unwrap();
        let err = run_bump(
            &ent_owner_gh,
            &ent_fleet_gh,
            &s,
            &bus,
            crate::bump::Execution {
                plan: crate::bump::PlanOpts {
                    repo: "beta",
                    release: lock_release,
                    revision: rev,
                    today: chrono::NaiveDate::from_ymd_opt(2026, 12, 3).unwrap(),
                    part: None,
                    merge: None,
                },
                interval: Duration::from_millis(10),
            },
            async |_, _| Ok(true),
        )
        .await
        .unwrap_err();
        assert!(
            matches!(err, Error::Invalid(_)) && err.to_string().contains("invalid tap branch"),
            "resumed pre-tag run must reject .lock tap branch {bad_branch}, got: {err}"
        );
        let after: Value =
            serde_json::from_slice(&bus.build_get("bump.beta").await.unwrap().unwrap().value)
                .unwrap();
        assert_eq!(after["tag_intent"], false);
        assert_eq!(after["tagged"], false);
        let log = std::fs::read_to_string(&log_path).unwrap();
        assert!(
            !log.contains("-X POST") && !log.contains("-X PUT"),
            "resumed .lock tap branch {bad_branch} must perform zero writes:\n{log}"
        );

        // Fresh plan path: reject before journalling, creating a PR, or pushing a tag.
        let lock_hub = crate::live_tests::hub().unwrap();
        let lock_bus: Bus = crate::live_tests::bus(&lock_hub).await;
        let lock_rev = crate::release::import_config(&lock_bus, "beta", &lock_release_toml, false)
            .await
            .unwrap()
            .unwrap();
        std::fs::write(&main_sha_path, MAIN).unwrap();
        std::fs::write(&release_json_path, content_blob(&lock_release_toml)).unwrap();
        std::fs::write(&log_path, "").unwrap();
        let err = run_bump(
            &ent_owner_gh,
            &ent_fleet_gh,
            &s,
            &lock_bus,
            crate::bump::Execution {
                plan: crate::bump::PlanOpts {
                    repo: "beta",
                    release: lock_release,
                    revision: lock_rev,
                    today: chrono::NaiveDate::from_ymd_opt(2026, 12, 3).unwrap(),
                    part: None,
                    merge: None,
                },
                interval: Duration::from_millis(10),
            },
            async |_, _| Ok(true),
        )
        .await
        .unwrap_err();
        assert!(
            matches!(err, Error::Invalid(_)) && err.to_string().contains("invalid tap branch"),
            "fresh run must reject .lock tap branch {bad_branch} before publication, got: {err}"
        );
        assert!(
            lock_bus.build_get("bump.beta").await.unwrap().is_none(),
            "fresh .lock tap branch {bad_branch} must fail before saving journal intent"
        );
        let log = std::fs::read_to_string(&log_path).unwrap();
        assert!(
            !log.contains("-X POST") && !log.contains("-X PUT"),
            "fresh .lock tap branch {bad_branch} must perform zero writes:\n{log}"
        );
        std::fs::write(&main_sha_path, merged_sha).unwrap();
    }
}

/// Shared `#847` resolver integration: `Settings::from_config` consumes
/// `Config::resolve_forge_repos()`, preserves `profile_id` and `legacy_github`, maps legacy
/// empty `api_base`/`web_base` through GitHub defaults, and allows named profiles with empty
/// `web_base` (disabling public links cleanly across `GithubForge` URL builders).
#[tokio::test]
async fn settings_from_config_wires_shared_resolver_and_empty_web_base() {
    let mut cfg = hgl_ai_config::Config::new("fixture-host");
    cfg.github.repos = vec!["alpha".into(), "beta".into(), "gamma".into()];
    cfg.forge = Some(hgl_ai_config::Forge {
        default_profile: Some("ent".into()),
        profiles: [
            (
                "ent".into(),
                hgl_ai_config::ForgeProfile {
                    provider: ForgeProvider::Github,
                    owner: "ent-owner".into(),
                    web_base: String::new(),
                    api_base: "https://forge-ent.example.test/service/v3".into(),
                    clone_url: "https://forge-ent.example.test/service/{owner}/{repo}.git".into(),
                },
            ),
            (
                "fj".into(),
                hgl_ai_config::ForgeProfile {
                    provider: ForgeProvider::Forgejo,
                    owner: "fj-owner".into(),
                    web_base: "https://forgejo.example.test/forge".into(),
                    api_base: "https://forgejo.example.test/forge/api/v1".into(),
                    clone_url: "https://forgejo.example.test/forge/{owner}/{repo}.git".into(),
                },
            ),
        ]
        .into_iter()
        .collect(),
        repos: [(
            "gamma".into(),
            hgl_ai_config::ForgeRepoOverride {
                profile: Some("fj".into()),
                owner: Some("fj-override".into()),
            },
        )]
        .into_iter()
        .collect(),
        ..Default::default()
    });

    crate::testutil::name_forgejo_tokens(&mut cfg);
    let s = crate::Settings::from_config(&cfg).unwrap();
    let ent = s.resolved_repo("alpha");
    assert_eq!(ent.profile_id, "ent");
    assert_eq!(ent.provider, ForgeProvider::Github);
    assert_eq!(ent.owner, "ent-owner");
    assert_eq!(ent.web_base, "");
    assert_eq!(ent.api_base, "https://forge-ent.example.test/service/v3");
    assert!(!ent.legacy_github);

    let fj = s.resolved_repo("gamma");
    assert_eq!(fj.profile_id, "fj");
    assert_eq!(fj.provider, ForgeProvider::Forgejo);
    assert_eq!(fj.owner, "fj-override");
    assert_eq!(fj.web_base, "https://forgejo.example.test/forge");

    // Empty web_base disables public links without failing GithubForge construction.
    let gh = FakeGh::default().on(
        "reviewThreads",
        &json!({"data":{"repository":{"pullRequest":{"reviewThreads":{
            "pageInfo":{"hasNextPage":false},
            "nodes":[{
                "id":"PRRT_1",
                "isResolved":false,
                "comments":{"nodes":[{
                    "author":{"login":"reviewer","__typename":"User"},
                    "url":"https://forge-ent.example.test/service/ent-owner/alpha/pull/7#discussion_r42",
                    "body":"check",
                    "originalCommit":{"oid":HEAD}
                }]}
            }]
        }}}}})
        .to_string(),
    );
    let forge = GithubForge::from_resolved(&gh, ent, RoleCredential::default()).unwrap();
    assert_eq!(forge.commit_url("alpha", HEAD), "");
    assert_eq!(forge.pr_files_url("alpha", 7), "");
    let check = CheckRun {
        id: 11,
        name: "ci".into(),
        status: "completed".into(),
        conclusion: Some("failure".into()),
        commit_status: false,
    };
    assert_eq!(forge.check_url("alpha", HEAD, &check), "");
    let threads = forge.review_threads("alpha", 7).await.unwrap();
    assert_eq!(threads.len(), 1);
    assert_eq!(
        threads[0].first_comment.as_ref().unwrap().discussion_url,
        None
    );

    // Legacy `[github]` config (no `[forge]`) resolves via legacy_github defaults.
    let mut legacy_cfg = hgl_ai_config::Config::new("fixture-host");
    legacy_cfg.github.owner = "legacy-owner".into();
    legacy_cfg.github.repos = vec!["alpha".into()];
    let legacy_s = crate::Settings::from_config(&legacy_cfg).unwrap();
    let legacy = legacy_s.resolved_repo("alpha");
    assert!(legacy.legacy_github);
    assert_eq!(legacy.api_base, exec::GITHUB_API_BASE);
    assert_eq!(legacy.web_base, exec::GITHUB_WEB_BASE);
}

/// A Gh runner that returns `Error::Unsupported(op)` for matching requests and counts writes.
struct InjectUnsupportedGh {
    inner: FakeGh,
    match_arg: String,
    op_name: String,
    matched_calls: AtomicUsize,
    write_calls: AtomicUsize,
}

impl InjectUnsupportedGh {
    fn new(inner: FakeGh, match_arg: &str, op_name: &str) -> Self {
        Self {
            inner,
            match_arg: match_arg.to_owned(),
            op_name: op_name.to_owned(),
            matched_calls: AtomicUsize::new(0),
            write_calls: AtomicUsize::new(0),
        }
    }
}

impl Gh for InjectUnsupportedGh {
    async fn exec(&self, args: Vec<String>, stdin: Option<Vec<u8>>) -> Result<Output> {
        self.exec_with_token(args, stdin, None).await
    }

    async fn exec_with_token(
        &self,
        args: Vec<String>,
        stdin: Option<Vec<u8>>,
        token: Option<&str>,
    ) -> Result<Output> {
        let joined = args.join(" ");
        if joined.contains(&self.match_arg) {
            self.matched_calls.fetch_add(1, Ordering::SeqCst);
            return Err(Error::Unsupported(self.op_name.clone()));
        }
        if args.iter().any(|a| a == "-X" || a == "--method") && !args.iter().any(|a| a == "GET") {
            self.write_calls.fetch_add(1, Ordering::SeqCst);
        }
        self.inner.exec_with_token(args, stdin, token).await
    }

    async fn landing_write(&self, request: &MergeRequest, write: LandingWrite) -> Result<Output> {
        self.write_calls.fetch_add(1, Ordering::SeqCst);
        self.inner.landing_write(request, write).await
    }
}

/// Unsupported `poll_merge` stops on the first tick across both StubForge and scripted
/// GithubForge (zero retries, preserves op name and UUID).
#[tokio::test]
async fn conformance_unsupported_poll_stops_immediately() {
    let stub = StubForge::ready();
    *stub.poll_results.lock().unwrap() = vec![Err(Error::Unsupported("poll_merge".into()))];
    conformance::assert_unsupported_poll_stops_immediately(&stub, "alpha", 7, "req-1").await;
    assert_eq!(
        stub.poll_calls.load(Ordering::SeqCst),
        1,
        "unsupported poll must not retry"
    );

    let gh = InjectUnsupportedGh::new(FakeGh::default(), "merge-async/req-1", "poll_merge");
    let github = GithubForge::new(&gh, "org-alpha");
    conformance::assert_unsupported_poll_stops_immediately(&github, "alpha", 7, "req-1").await;
    assert_eq!(
        gh.matched_calls.load(Ordering::SeqCst),
        1,
        "scripted GitHub unsupported poll must not retry"
    );
}

/// Provider-independent live isolated JetStream conformance tests run unchanged against
/// BOTH scripted `GithubForge` AND `StubForge`:
/// 1. `Unsupported("fetch_pr")` refuses `merge_locked_with_forge` (x2) and
///    `land_locked_with_forge` (x2), zero forge writes, 1 deduplicated alert.
/// 2. `Unsupported("poll_merge")` after an accepted merge stops after 1 poll (not 3),
///    retains submitted merge intent in JetStream, and emits 1 deduplicated alert.
/// 3. `Unsupported("post_comment")` after merge preserves `Kind::Partial` and the merged
///    resumable record (with `COMMENT` unmarked) and emits 1 deduplicated alert across retries.
#[cfg(feature = "integration-tests")]
#[tokio::test]
async fn conformance_unsupported_refusals_and_alerts_in_jetstream() {
    let Some(h) = crate::live_tests::hub() else {
        return;
    };
    let bus: Bus = crate::live_tests::bus(&h).await;
    let s = without_receipts(settings(), &["alpha"]);

    // --- 1. StubForge ---
    let stub_entry = StubForge::ready();
    *stub_entry.pr_res.lock().unwrap() = Err(Error::Unsupported("fetch_pr".into()));
    conformance::assert_unsupported_entry_refuses_and_alerts_once(
        &stub_entry,
        &bus,
        &s,
        "alpha",
        101,
        || stub_entry.write_calls.load(Ordering::SeqCst),
    )
    .await;

    let stub_poll = StubForge::ready();
    *stub_poll.pr_res.lock().unwrap() = Ok(StubForge::open_pr(102, HEAD));
    *stub_poll.landing_pulls.lock().unwrap() = vec![
        StubForge::snapshot(102, HEAD),
        StubForge::snapshot(102, HEAD),
    ];
    *stub_poll.submit_merge_res.lock().unwrap() = Ok(Submission {
        asked: Asked::Accepted {
            uuid: "stub-poll-102".into(),
            last: "pending".into(),
        },
        failure: None,
    });
    *stub_poll.poll_results.lock().unwrap() = vec![Err(Error::Unsupported("poll_merge".into()))];
    conformance::assert_unsupported_poll_retains_intent_and_alerts_once(
        &stub_poll,
        &bus,
        &s,
        "alpha",
        102,
        "stub-poll-102",
        || stub_poll.poll_calls.load(Ordering::SeqCst),
    )
    .await;

    let stub_post = StubForge::ready();
    *stub_post.pr_res.lock().unwrap() = Ok(StubForge::merged_pr(103, HEAD, MERGE_SHA));
    *stub_post.post_comment_res.lock().unwrap() = Err(Error::Unsupported("post_comment".into()));
    conformance::assert_unsupported_post_merge_preserves_partial_and_alerts_once(
        &stub_post, &bus, &s, "alpha", 103,
    )
    .await;

    // --- 2. Scripted GithubForge over FakeGh (running the exact same conformance functions) ---
    let gh_entry = InjectUnsupportedGh::new(FakeGh::default(), "pulls/201", "fetch_pr");
    let github_entry = forge::for_repo(&gh_entry, &s, "alpha").unwrap();
    conformance::assert_unsupported_entry_refuses_and_alerts_once(
        &github_entry,
        &bus,
        &s,
        "alpha",
        201,
        || gh_entry.write_calls.load(Ordering::SeqCst),
    )
    .await;

    let open_pr = fixture("pr-open.json");
    let full = s.full("alpha");
    let approved = json!({
        "id": 99, "state": "APPROVED", "commit_id": HEAD,
        "body": APPROVAL_BODY, "user": {"login": s.owner}
    })
    .to_string();
    let inner_poll = FakeGh::default()
        .on(
            &format!("repos/{full}/pulls/202 -H Accept: application/vnd.github.v3.diff"),
            "+fn ok() {}\n",
        )
        .on("pulls/202/files", &fixture("pr-files.json"))
        .on("pulls/202/reviews?per_page=100", "[]")
        .on(&format!("-X POST repos/{full}/pulls/202/reviews"), &approved)
        .on(
            &format!("-X PUT repos/{full}/pulls/202/merge-async"),
            &json!({"status": "pending", "details": {"uuid": "gh-poll-202"}}).to_string(),
        )
        .on("pulls/202/reviews/99", &approved)
        .on(
            &format!("repos/{full}/pulls/202"),
            &open_pr.replace("\"number\": 7", "\"number\": 202"),
        )
        .on(
            &format!("repos/{full}/git/ref/heads/main"),
            &json!({"object": {"sha": MAIN}}).to_string(),
        )
        .on(
            "reviewThreads",
            r#"{"data":{"repository":{"pullRequest":{"reviewThreads":{"pageInfo":{"hasNextPage":false},"nodes":[]}}}}}"#,
        )
        .on(
            &format!("compare/{HEAD}...{MAIN}"),
            &json!({"ahead_by": 0}).to_string(),
        )
        .on("pulls?state=open&per_page=100", "[]")
        .on(
            &format!("commits/{HEAD}/check-runs?per_page=100&filter=all"),
            &json!({"total_count": 0, "check_runs": []}).to_string(),
        )
        .on(
            &format!("commits/{HEAD}/status?per_page=100"),
            &json!({"total_count": 0, "sha": HEAD, "statuses": []}).to_string(),
        );
    let gh_poll = InjectUnsupportedGh::new(inner_poll, "merge-async/gh-poll-202", "poll_merge");
    let github_poll = forge::for_repo(&gh_poll, &s, "alpha").unwrap();
    conformance::assert_unsupported_poll_retains_intent_and_alerts_once(
        &github_poll,
        &bus,
        &s,
        "alpha",
        202,
        "gh-poll-202",
        || gh_poll.matched_calls.load(Ordering::SeqCst),
    )
    .await;

    let merged_pr = fixture("pr-merged.json").replace("\"number\": 7", "\"number\": 203");
    let inner_post = FakeGh::default()
        .on(&format!("repos/{full}/pulls/203"), &merged_pr)
        .on(
            &format!("repos/{full}/issues/203/comments?per_page=100"),
            "[]",
        );
    let gh_post = InjectUnsupportedGh::new(
        inner_post,
        &format!("-X POST repos/{full}/issues/203/comments"),
        "post_comment",
    );
    let github_post = forge::for_repo(&gh_post, &s, "alpha").unwrap();
    conformance::assert_unsupported_post_merge_preserves_partial_and_alerts_once(
        &github_post,
        &bus,
        &s,
        "alpha",
        203,
    )
    .await;
}

#[tokio::test]
async fn stub_forge_blocks_unresolved_threads_and_uses_adapter_urls_for_advisory_checks() {
    let stub = StubForge::ready();
    *stub.threads_res.lock().unwrap() = Ok(vec![ReviewThread {
        id: "thread-1".into(),
        resolved: false,
        first_comment: Some(ReviewThreadComment {
            author: Some("reviewer".into()),
            author_is_bot: false,
            body: "fix this".into(),
            commit: Some(HEAD.into()),
            discussion_url: Some(
                "https://forge-a.example.test/prefix-a/org-alpha/alpha/pull/7#discussion_r99"
                    .into(),
            ),
        }),
        seen: None,
    }]);
    let s = without_receipts(settings(), &["alpha"]);
    let pr = stub.fetch_pr("alpha", 7).await.unwrap();
    let blocked = gate::evaluate_with_forge(
        &stub,
        &s,
        None,
        "alpha",
        7,
        HEAD,
        pr,
        &Opts::default(),
        false,
        None,
        None,
    )
    .await
    .unwrap();
    assert_eq!(blocked.kind(), Kind::Blocked);
    assert!(
        blocked.line.contains("unresolved threads"),
        "{}",
        blocked.line
    );

    let check = CheckRun {
        id: 77,
        name: "hosted-ci".into(),
        status: "completed".into(),
        conclusion: Some("failure".into()),
        commit_status: false,
    };
    assert_eq!(
        stub.check_url("alpha", HEAD, &check),
        "https://forge-a.example.test/prefix-a/org-alpha/alpha/runs/77"
    );
    assert_eq!(
        stub.commit_url("alpha", HEAD),
        format!("https://forge-a.example.test/prefix-a/org-alpha/alpha/commit/{HEAD}")
    );
}

mod forgejo;
mod forgejo_land;
mod forgejo_live_write;
mod forgejo_write;

// #1782: preserve mixed-case application on GitHub until Forgejo can resolve the ID (#1837).
#[tokio::test]
async fn github_renames_mixed_case_legacy_objects() {
    let mut s = settings();
    s.repos = vec!["demo".into()];
    s.work_labels.insert(
        "demo".into(),
        serde_json::from_str(r#"{"ready":"Up next"}"#).unwrap(),
    );
    let list = "/labels?per_page=100";
    for apply in [false, true] {
        let gh = FakeGh::default()
            .on(
                list,
                r#"[{"name":"CODEX"},{"name":"priority"},{"name":"codex-ready"}]"#,
            )
            .on("-X PATCH", "{}");
        let plan = crate::labels::migrate(&gh, &s, "demo", apply)
            .await
            .unwrap();
        assert_eq!(
            plan.iter()
                .map(|r| (r.from, r.to.as_str()))
                .collect::<Vec<_>>(),
            [("codex", "Up next"), ("codex-ready", "pr-ready")]
        );
        let calls = gh.calls();
        assert_eq!(calls.len(), if apply { 3 } else { 1 });
        if apply {
            assert!(calls[1].ends_with("/labels/codex -f new_name=Up next"));
            assert!(calls[2].ends_with("/labels/codex-ready -f new_name=pr-ready"));
        }
    }
    let gh = FakeGh::default().on(list, r#"[{"name":"Up next"},{"name":"pr-ready"}]"#);
    assert!(
        crate::labels::migrate(&gh, &s, "demo", true)
            .await
            .unwrap()
            .is_empty()
    );
    assert_eq!(gh.calls().len(), 1);
}

// #1782: the GitHub provider rejects a malformed success body (#1838).
#[tokio::test]
async fn github_refuses_a_truncated_comment_answer() {
    let s = settings();
    let gh = FakeGh::default()
        .once("issues/7/comments?", "[]")
        .on("-X POST", "{\"id\":");
    let post = async |gh: &_| {
        let forge = GithubForge::new(gh, &s.owner);
        crate::verdict::post_once(&forge, &s, "alpha", 7, "Approved", HEAD, "Approved").await
    };
    assert!(
        matches!(post(&gh).await, Err(Error::Response { what, .. }) if what.ends_with("issues/7/comments"))
    );
    let sent = gh.sent_bodies("issues/7/comments");
    assert_eq!(sent.len(), 1);
    assert!(sent[0].contains(&format!("hgl-ai-op:Approved:alpha#7:{HEAD}")));
    let persisted = json!([{"user":{"login":s.note_authors[0]}, "body":sent[0]}]);
    let gh = gh.on("issues/7/comments?", &persisted.to_string());
    post(&gh).await.unwrap();
    assert_eq!(gh.sent_bodies("issues/7/comments"), sent);
}

// #1782: a missing continuation is an error, unlike a missing branch guess (#1839).
#[tokio::test]
async fn github_refuses_a_missing_second_issue_labels_page() {
    let next = "https://api.github.com/repos/hhenson/alpha/issues/980/labels?page=2";
    let closing = json!({"data":{"repository":{"pullRequest":{"closingIssuesReferences":{
        "nodes":[], "pageInfo":{"hasNextPage":false}
    }}}}});
    let gh = FakeGh::default()
        .on("closingIssuesReferences", &closing.to_string())
        .on("issues/7/labels?", "[]")
        .fail(next, "gh: Not Found (HTTP 404)")
        .on(
            "issues/980/labels?",
            &format!("HTTP/2 200\nLink: <{next}>; rel=\"next\"\n\n[]"),
        );
    let forge = GithubForge::new(&gh, "hhenson");
    assert!(
        forge
            .issue_labels(&IssueRef::new("hhenson/alpha", 980))
            .await
            .is_err()
    );
    #[cfg(feature = "integration-tests")]
    {
        let Some(h) = crate::live_tests::hub() else {
            return;
        };
        let bus = crate::live_tests::bus(&h).await;
        let s = settings();
        let pr = gate::Pr::from_rest(&crate::testutil::json("pr-open.json")).unwrap();
        // Only the branch names 980. Its first page may be absent, its second may not.
        let err = gate::check_owner_questions(
            &forge,
            &s,
            Some(&bus),
            "alpha",
            &pr,
            &["needs-owner".into()],
            None,
        )
        .await
        .unwrap_err();
        assert!(
            err.to_string().contains("reading owner-question labels"),
            "{err}"
        );
        assert_eq!(
            gh.calls().iter().filter(|call| call.contains(next)).count(),
            2
        );
    }
}
