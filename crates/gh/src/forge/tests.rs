use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use hgl_ai_bus::Bus;
use serde_json::{Value, json};

use crate::bot::Comment;
use crate::exec::{Gh, LandingWrite, MergeRequest, Output, fake::FakeGh};
use crate::forge::github::{COMPARE_FILE_LIMIT, GithubForge};
use crate::forge::{
    self, ApprovalOutcome, ChangedFile, CheckRun, CommitMeta, Forge, ForgeProvider, IssueRef,
    LabelHistoryEntry, LandingPullSnapshot, LandingTarget, MergePoll, OpenPrHead, PrFile,
    PullRequest, PullReview, ResolvedRepo, ReviewState, ReviewThread, ReviewThreadComment,
    RoleCredential, TierIssue, TierPullSnapshot,
};
use crate::gate::{self, Kind, Opts};
use crate::land::{self, LandOpts};
use crate::merge::{self, Asked, Merge, PollSchedule, Stop, Submission};
use crate::testutil::{fixture, settings, without_receipts};
use crate::{Error, Result};

const HEAD: &str = "1f461fa77bba922fe81383df4c475feb58b7c233";
const OTHER_HEAD: &str = "2222222222222222222222222222222222222222";
const MAIN: &str = "0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a";
const MOVED_MAIN: &str = "3333333333333333333333333333333333333333";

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
    let port = non_test_source("src/forge.rs");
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
            "src/forge.rs must not contain GitHub-only notion `{forbidden}`"
        );
    }
}

/// Pure in-memory stub implementing [`Forge`] without touching [`Gh`] or JSON.
struct StubForge {
    resolved: ResolvedRepo,
    pr: Mutex<PullRequest>,
    main: Mutex<String>,
    commit_meta: Mutex<Result<Option<CommitMeta>>>,
    commit_parents: Mutex<Result<Vec<String>>>,
    compare_files_res: Mutex<Result<Vec<String>>>,
    compare_changes_res: Mutex<Result<Vec<ChangedFile>>>,
    compare_diff_stats_res: Mutex<Result<Vec<ChangedFile>>>,
    checks_res: Mutex<Result<Vec<CheckRun>>>,
    threads_res: Mutex<Result<Vec<ReviewThread>>>,
    pr_files_res: Mutex<Result<Vec<PrFile>>>,
    landing_pulls: Mutex<Vec<LandingPullSnapshot>>,
    landing_mains: Mutex<Vec<String>>,
    poll_results: Mutex<Vec<Result<MergePoll>>>,
    approved_calls: AtomicUsize,
    dismissed_calls: AtomicUsize,
    merge_calls: AtomicUsize,
    poll_calls: AtomicUsize,
}

impl StubForge {
    fn open_pr(head: &str) -> PullRequest {
        PullRequest {
            number: 7,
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
            merge_commit: None,
            url: "https://forge-a.example.test/prefix-a/org-alpha/alpha/pull/7".into(),
            review_tier: None,
            merged_at: None,
        }
    }

    fn snapshot(head: &str) -> LandingPullSnapshot {
        LandingPullSnapshot {
            number: 7,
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
            pr: Mutex::new(Self::open_pr(HEAD)),
            main: Mutex::new(MAIN.into()),
            commit_meta: Mutex::new(Ok(Some(CommitMeta {
                sha: HEAD.into(),
                tree: Some("9".repeat(40)),
                parents: vec![MAIN.into(), HEAD.into()],
            }))),
            commit_parents: Mutex::new(Ok(vec![MAIN.into()])),
            compare_files_res: Mutex::new(Ok(vec!["crates/x/src/lib.rs".into()])),
            compare_changes_res: Mutex::new(Ok(vec![ChangedFile {
                path: "docs/guide.md".into(),
                previous_path: None,
                status: "modified".into(),
                additions: 1,
                deletions: 0,
            }])),
            compare_diff_stats_res: Mutex::new(Ok(vec![ChangedFile {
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
            pr_files_res: Mutex::new(Ok(vec![PrFile {
                name: "crates/x/src/lib.rs".into(),
                status: "modified".into(),
            }])),
            landing_pulls: Mutex::new(vec![Self::snapshot(HEAD), Self::snapshot(HEAD)]),
            landing_mains: Mutex::new(vec![MAIN.into(), MAIN.into()]),
            poll_results: Mutex::new(Vec::new()),
            approved_calls: AtomicUsize::new(0),
            dismissed_calls: AtomicUsize::new(0),
            merge_calls: AtomicUsize::new(0),
            poll_calls: AtomicUsize::new(0),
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

    async fn fetch_pr(&self, _repo: &str, _number: u64) -> Result<PullRequest> {
        Ok(self.pr.lock().unwrap().clone())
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
    ) -> Result<Vec<ChangedFile>> {
        match &*self.compare_changes_res.lock().unwrap() {
            Ok(v) => Ok(v.clone()),
            Err(e) => Err(clone_err(e)),
        }
    }

    async fn compare_diff_stats(
        &self,
        _repo: &str,
        _base: &str,
        _head: &str,
        _expected_files: Option<usize>,
    ) -> Result<Vec<ChangedFile>> {
        match &*self.compare_diff_stats_res.lock().unwrap() {
            Ok(v) => Ok(v.clone()),
            Err(e) => Err(clone_err(e)),
        }
    }

    async fn pr_files(&self, _repo: &str, _number: u64) -> Result<Vec<PrFile>> {
        match &*self.pr_files_res.lock().unwrap() {
            Ok(v) => Ok(v.clone()),
            Err(e) => Err(clone_err(e)),
        }
    }

    async fn pr_diff(&self, _repo: &str, _number: u64) -> Result<String> {
        Ok("+fn ok() {}\n".into())
    }

    async fn open_pr_heads(&self, _repo: &str) -> Result<Vec<OpenPrHead>> {
        Ok(vec![OpenPrHead {
            number: 7,
            head: self.pr.lock().unwrap().head.clone(),
        }])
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
        Ok(Vec::new())
    }

    async fn verified_closing_issues(&self, _repo: &str, _number: u64) -> Result<Vec<IssueRef>> {
        Ok(Vec::new())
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
        let pr = self.pr.lock().unwrap().clone();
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

    async fn post_comment(&self, _repo: &str, _number: u64, _body: &str) -> Result<()> {
        Ok(())
    }

    async fn update_branch(&self, _repo: &str, _number: u64, _expected_head: &str) -> Result<()> {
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
            Ok(q.first()
                .cloned()
                .unwrap_or_else(|| Self::snapshot(&self.pr.lock().unwrap().head)))
        }
    }

    async fn read_review(&self, target: &LandingTarget, review_id: u64) -> Result<PullReview> {
        let dismissed = self.dismissed_calls.load(Ordering::SeqCst) > 0;
        Ok(PullReview {
            id: review_id,
            author: target.owner.clone(),
            state: if dismissed {
                ReviewState::Dismissed
            } else {
                ReviewState::Approved
            },
            commit: Some(target.head.clone()),
            body: merge::APPROVAL_BODY.into(),
        })
    }

    async fn approve_landing(&self, target: &LandingTarget) -> Result<ApprovalOutcome> {
        self.approved_calls.fetch_add(1, Ordering::SeqCst);
        Ok(ApprovalOutcome::Approved(PullReview {
            id: 42,
            author: target.owner.clone(),
            state: ReviewState::Approved,
            commit: Some(target.head.clone()),
            body: merge::APPROVAL_BODY.into(),
        }))
    }

    async fn dismiss_landing_approval(
        &self,
        target: &LandingTarget,
        review_id: u64,
    ) -> Result<Option<PullReview>> {
        self.dismissed_calls.fetch_add(1, Ordering::SeqCst);
        Ok(Some(PullReview {
            id: review_id,
            author: target.owner.clone(),
            state: ReviewState::Dismissed,
            commit: Some(target.head.clone()),
            body: merge::APPROVAL_BODY.into(),
        }))
    }

    async fn submit_merge(&self, _target: &LandingTarget) -> Result<Submission> {
        self.merge_calls.fetch_add(1, Ordering::SeqCst);
        Ok(Submission {
            asked: Asked::Done(Merge::Merged {
                uuid: Some("stub-uuid-1".into()),
            }),
            failure: None,
        })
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
        let s = without_receipts(settings(), &["alpha"]);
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

    /// Finding 1: malformed parents (two valid SHAs followed by a null entry) must never
    /// satisfy `test_merge_matches` or decode cleanly.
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
        assert!(
            !matches!(
                merge::test_merge_matches(forge, repo, Some(commit_sha), main, head).await,
                Ok(true)
            ),
            "test_merge_matches must never accept a commit with a null parent"
        );
    }

    /// Finding 2: a non-string `previous_filename` must never waive local builds.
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

    /// Finding 3: incomplete/malformed gate evidence returns complete pages or an error,
    /// never a silent partial pass.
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
            matches!(
                tier_limit_forge
                    .compare_diff_stats(repo, MOVED_MAIN, HEAD, None)
                    .await,
                Err(Error::TierComparisonLimit)
            ),
            "lagging PR at provider file cap must return TierComparisonLimit"
        );
    }

    /// Finding 4: an unsupported `poll_merge` stops immediately (one call, zero retries)
    /// while preserving the operation name and submitted merge UUID.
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
        "body": merge::APPROVAL_BODY, "user": {"login": owner}
    })
    .to_string();
    let dismissed = json!({
        "id": 42, "state": "DISMISSED", "commit_id": HEAD,
        "body": merge::APPROVAL_BODY, "user": {"login": owner}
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
    *gate_stub.pr.lock().unwrap() = StubForge::open_pr(OTHER_HEAD);
    let race_stub = StubForge::ready();
    *race_stub.landing_pulls.lock().unwrap() =
        vec![StubForge::snapshot(HEAD), StubForge::snapshot(OTHER_HEAD)];
    let target = LandingTarget::from_full("org-alpha/alpha", 7, HEAD).unwrap();
    conformance::assert_pc1_moved_head_refused(&gate_stub, &race_stub, &target, MAIN, OTHER_HEAD)
        .await;
    assert_eq!(race_stub.approved_calls.load(Ordering::SeqCst), 1);
    assert_eq!(race_stub.dismissed_calls.load(Ordering::SeqCst), 1);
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
        forge::for_resolved(&gate_gh, resolved.clone(), RoleCredential::default()).unwrap();
    let race_github = forge::for_resolved(&race_gh, resolved, RoleCredential::default()).unwrap();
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
}

#[tokio::test]
async fn pc1_moved_base_refused_through_forge_port() {
    let target = LandingTarget::from_full("org-alpha/alpha", 7, HEAD).unwrap();

    // 1. StubForge
    let stub = StubForge::ready();
    *stub.landing_mains.lock().unwrap() = vec![MAIN.into(), MOVED_MAIN.into()];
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
    let github = forge::for_resolved(&gh, resolved, RoleCredential::default()).unwrap();
    conformance::assert_pc1_moved_base_refused(&github, &target, MAIN).await;
    assert!(
        gh.calls().iter().all(|c| !c.contains("merge-async")),
        "moved base must never submit a merge: {:?}",
        gh.calls()
    );
}

/// Finding 1 & Finding 2: exact parent evidence and malformed `previous_filename`
/// verified via the shared conformance cases against both GithubForge and StubForge.
#[tokio::test]
async fn conformance_exact_parents_and_malformed_previous_filename() {
    let test_merge_sha = "4".repeat(40);
    // GithubForge with [main, head, null] parents and previous_filename: false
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

    // StubForge running the exact same conformance assertions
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

/// Finding 3: complete gate evidence (paginated 101-context combined status, null
/// reviewThreads.nodes, capped compare_files/compare_changes, tier 300-file limit in provider).
#[tokio::test]
async fn conformance_complete_gate_evidence() {
    // 1. Scripted GithubForge over FakeGh
    let page1_statuses: Vec<Value> = (1..=100)
        .map(|i| json!({"id": i, "context": format!("ctx-{i}"), "state": "success"}))
        .collect();
    let page2_statuses = vec![json!({"id": 101, "context": "ctx-101", "state": "failure"})];
    let page1_resp = format!(
        "HTTP/1.1 200 OK\r\nLink: <https://api.github.com/repos/org-alpha/alpha/commits/{HEAD}/status?per_page=100&page=2>; rel=\"next\"\r\n\r\n{}",
        json!({"statuses": page1_statuses})
    );
    let page2_resp = format!(
        "HTTP/1.1 200 OK\r\n\r\n{}",
        json!({"statuses": page2_statuses})
    );
    let gh_checks = FakeGh::default()
        .on(
            &format!("commits/{HEAD}/check-runs?per_page=100&filter=all"),
            &json!({"check_runs": []}).to_string(),
        )
        .once(&format!("commits/{HEAD}/status?per_page=100"), &page1_resp)
        .on(
            &format!("commits/{HEAD}/status?per_page=100&page=2"),
            &page2_resp,
        );
    let gh_threads = FakeGh::default().on(
        "reviewThreads",
        &json!({"data": {"repository": {"pullRequest": {"reviewThreads": {"nodes": null}}}}})
            .to_string(),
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

    // 2. StubForge running the exact same conformance case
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
    *stub.compare_diff_stats_res.lock().unwrap() = Err(Error::TierComparisonLimit);
    conformance::assert_complete_gate_evidence(&stub, &stub, &stub, &stub, &stub, "alpha").await;
}

/// Finding 5 & 6: two repositories with different owners, prefixed web/API bases, private
/// role credential redaction and propagation, non-root `repository_url` parsing, and
/// prefix-scoped continuation checks (rejecting foreign origins AND wrong prefixes before
/// making a second call).
#[tokio::test]
async fn multi_owner_prefixed_profiles_continuation_scope_and_private_credentials() {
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
    let cred = RoleCredential {
        role: Some("lander".into()),
        token_file: Some(PathBuf::from("/etc/secret/read.tok")),
        landing_token_file: Some(PathBuf::from("/etc/secret/merge.tok")),
    };
    let debug_cred = format!("{cred:?}");
    assert!(
        !debug_cred.contains("/etc/secret") && !debug_cred.contains("merge.tok"),
        "RoleCredential Debug must redact token paths: {debug_cred}"
    );

    let mut s = settings();
    s.resolved_repos.insert("alpha".into(), resolved_a.clone());
    s.resolved_repos.insert("beta".into(), resolved_b.clone());
    s.resolved_repos
        .insert("gamma".into(), resolved_forgejo.clone());
    s.role_credential = cred.clone();

    assert_eq!(s.owner_for("alpha"), "org-alpha");
    assert_eq!(s.owner_for("beta"), "org-beta");
    assert_eq!(s.full("alpha"), "org-alpha/alpha");
    assert_eq!(s.full("beta"), "org-beta/beta");

    // Unsupported provider returns typed Error::Unsupported
    let empty_gh = FakeGh::default();
    let err = forge::for_repo(&empty_gh, &s, "gamma").err().unwrap();
    assert!(matches!(err, Error::Unsupported(ref msg) if msg.contains("forgejo")));

    // Link builders use each repo's resolved web_base and owner (never pinned github.com).
    let fa = forge::for_repo(&empty_gh, &s, "alpha").unwrap();
    let fb = forge::for_repo(&empty_gh, &s, "beta").unwrap();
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

    // Non-root enterprise API base: tier_issue accepts repository_url under the prefixed API
    // base and rejects a mismatched public/foreign API base.
    let gh_b = FakeGh::default()
        .on(
            "https://forge-b.example.test/enterprise/api/v3/repos/org-beta/beta/issues/12",
            &json!({
                "number": 12,
                "labels": [{"name": "bug"}],
                "repository_url": "https://forge-b.example.test/enterprise/api/v3/repos/org-beta/beta"
            })
            .to_string(),
        )
        .on(
            "https://forge-b.example.test/enterprise/api/v3/repos/org-beta/beta/issues/13",
            &json!({
                "number": 13,
                "labels": [],
                "repository_url": "https://api.github.com/repos/org-beta/beta"
            })
            .to_string(),
        );
    let adapter_b = forge::for_repo(&gh_b, &s, "beta").unwrap();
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
            .is_err(),
        "issue repository_url outside configured enterprise api_base must fail"
    );

    // Valid two-page read under the prefixed API base succeeds.
    let p1 = format!(
        "HTTP/1.1 200 OK\r\nLink: <https://forge-b.example.test/enterprise/api/v3/repos/org-beta/beta/pulls/7/files?per_page=100&page=2>; rel=\"next\"\r\n\r\n{}",
        json!([{"filename": "a.rs", "status": "modified"}])
    );
    let p2 = format!(
        "HTTP/1.1 200 OK\r\n\r\n{}",
        json!([{"filename": "b.rs", "status": "added"}])
    );
    let gh_pages = FakeGh::default()
        .once(
            "https://forge-b.example.test/enterprise/api/v3/repos/org-beta/beta/pulls/7/files?per_page=100",
            &p1,
        )
        .on(
            "https://forge-b.example.test/enterprise/api/v3/repos/org-beta/beta/pulls/7/files?per_page=100&page=2",
            &p2,
        );
    let adapter_pages = forge::for_repo(&gh_pages, &s, "beta").unwrap();
    let files = adapter_pages.pr_files("beta", 7).await.unwrap();
    assert_eq!(files.len(), 2);
    assert_eq!(gh_pages.calls().len(), 2);

    // Foreign origin continuation stops before a second call.
    let foreign_p1 = format!(
        "HTTP/1.1 200 OK\r\nLink: <https://evil.example.test/enterprise/api/v3/repos/org-beta/beta/pulls/7/files?page=2>; rel=\"next\"\r\n\r\n{}",
        json!([{"filename": "a.rs", "status": "modified"}])
    );
    let gh_foreign = FakeGh::default().on("pulls/7/files?per_page=100", &foreign_p1);
    let adapter_foreign = forge::for_repo(&gh_foreign, &s, "beta").unwrap();
    assert!(adapter_foreign.pr_files("beta", 7).await.is_err());
    assert_eq!(
        gh_foreign.calls().len(),
        1,
        "foreign continuation must stop before a second call"
    );

    // Same host with wrong path prefix stops before a second call.
    let wrong_prefix_p1 = format!(
        "HTTP/1.1 200 OK\r\nLink: <https://forge-b.example.test/other/api/v3/repos/org-beta/beta/pulls/7/files?page=2>; rel=\"next\"\r\n\r\n{}",
        json!([{"filename": "a.rs", "status": "modified"}])
    );
    let gh_wrong_prefix = FakeGh::default().on("pulls/7/files?per_page=100", &wrong_prefix_p1);
    let adapter_wrong_prefix = forge::for_repo(&gh_wrong_prefix, &s, "beta").unwrap();
    assert!(adapter_wrong_prefix.pr_files("beta", 7).await.is_err());
    assert_eq!(
        gh_wrong_prefix.calls().len(),
        1,
        "out-of-prefix continuation must stop before a second call"
    );

    // MergeRequest constructed from resolved repo + private credential carries prefixed URL,
    // enterprise host, and private landing credential file.
    let req = MergeRequest::with_resolved(&resolved_b, 7, HEAD, &cred).unwrap();
    assert_eq!(
        req.pull,
        "https://forge-b.example.test/enterprise/api/v3/repos/org-beta/beta/pulls/7"
    );
    assert_eq!(req.hostname, "forge-b.example.test");
    assert_eq!(
        req.credential_file.as_deref(),
        Some("/etc/secret/merge.tok")
    );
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
        let joined = args.join(" ");
        if joined.contains(&self.match_arg) {
            self.matched_calls.fetch_add(1, Ordering::SeqCst);
            return Err(Error::Unsupported(self.op_name.clone()));
        }
        if args.iter().any(|a| a == "-X" || a == "--method") && !args.iter().any(|a| a == "GET") {
            self.write_calls.fetch_add(1, Ordering::SeqCst);
        }
        self.inner.exec(args, stdin).await
    }

    async fn landing_write(&self, request: &MergeRequest, write: LandingWrite) -> Result<Output> {
        self.write_calls.fetch_add(1, Ordering::SeqCst);
        self.inner.landing_write(request, write).await
    }
}

/// Finding 4 (unit): unsupported `poll_merge` stops on the first tick across both
/// StubForge and scripted GithubForge (zero retries, preserves op name and UUID).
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

/// Finding 4 (live isolated JetStream):
/// 1. Inject `Unsupported("fetch_pr")` and call `merge_once` twice and `land` twice:
///    all four refuse with `Error::Unsupported("fetch_pr")`, zero forge writes occur,
///    and the controller receives exactly ONE deduplicated alert naming `fetch_pr`.
/// 2. Inject `Unsupported("poll_merge")` after an accepted merge:
///    `poll_merge` runs once (not three times), returns `Error::Unsupported("poll_merge")`,
///    retains the submitted merge intent in JetStream for reconciliation, and emits
///    exactly ONE controller alert naming `poll_merge`.
#[tokio::test]
async fn unsupported_operation_refuses_and_alerts_once_in_jetstream() {
    let Some(h) = crate::live_tests::hub() else {
        return;
    };
    let bus: Bus = crate::live_tests::bus(&h).await;
    let s = without_receipts(settings(), &["alpha"]);

    // Part 1: Unsupported("fetch_pr") across merge_once x2 and land x2.
    let gh = InjectUnsupportedGh::new(FakeGh::default(), "pulls/7", "fetch_pr");
    let opts = LandOpts {
        timeout: Duration::from_secs(5),
        interval: Duration::from_millis(10),
        sync_pins: false,
        ..LandOpts::default()
    };
    for _ in 0..2 {
        let err = land::merge_once(&gh, &s, &bus, "alpha", 7, HEAD, &opts)
            .await
            .unwrap_err();
        assert!(
            matches!(err, Error::Unsupported(ref op) if op == "fetch_pr"),
            "merge_once must preserve Unsupported(fetch_pr): {err}"
        );
    }
    for _ in 0..2 {
        let err = land::land(&gh, &s, &bus, "alpha", 7, HEAD, &opts)
            .await
            .unwrap_err();
        assert!(
            matches!(err, Error::Unsupported(ref op) if op == "fetch_pr"),
            "land must preserve Unsupported(fetch_pr): {err}"
        );
    }
    assert_eq!(
        gh.write_calls.load(Ordering::SeqCst),
        0,
        "must refuse before any forge write"
    );
    let (notes, _) = bus
        .read_page(std::slice::from_ref(&s.controller), 1, 100)
        .await
        .unwrap();
    let fetch_alerts: Vec<_> = notes
        .iter()
        .filter(|n| n.note.body.contains("fetch_pr"))
        .collect();
    assert_eq!(
        fetch_alerts.len(),
        1,
        "controller must receive exactly one deduplicated alert for fetch_pr: {notes:?}"
    );

    // Part 2: Unsupported("poll_merge") after an accepted merge retains the submitted intent,
    // stops on the first poll (not 3), and emits one controller alert naming poll_merge.
    let open_pr = fixture("pr-open.json");
    let full = s.full("alpha");
    let approved = json!({
        "id": 99, "state": "APPROVED", "commit_id": HEAD,
        "body": merge::APPROVAL_BODY, "user": {"login": s.owner}
    })
    .to_string();
    let inner = FakeGh::default()
        .on(
            &format!("repos/{full}/pulls/8 -H Accept: application/vnd.github.v3.diff"),
            "+fn ok() {}\n",
        )
        .on("pulls/8/files", &fixture("pr-files.json"))
        .on("pulls/8/reviews?per_page=100", "[]")
        .on(&format!("-X POST repos/{full}/pulls/8/reviews"), &approved)
        .on(
            &format!("-X PUT repos/{full}/pulls/8/merge-async"),
            &json!({"status": "pending", "details": {"uuid": "poll-uuid-8"}}).to_string(),
        )
        .on("pulls/8/reviews/99", &approved)
        .on(
            &format!("repos/{full}/pulls/8"),
            &open_pr.replace("\"number\": 7", "\"number\": 8"),
        )
        .on(
            &format!("repos/{full}/git/ref/heads/main"),
            &json!({"object": {"sha": MAIN}}).to_string(),
        )
        .on(
            "reviewThreads",
            r#"{"data":{"repository":{"pullRequest":{"reviewThreads":{"nodes":[]}}}}}"#,
        )
        .on(
            &format!("compare/{HEAD}...{MAIN}"),
            &json!({"ahead_by": 0}).to_string(),
        )
        .on("pulls?state=open&per_page=100", "[]")
        .on(
            &format!("commits/{HEAD}/check-runs?per_page=100&filter=all"),
            &json!({"check_runs": []}).to_string(),
        )
        .on(
            &format!("commits/{HEAD}/status?per_page=100"),
            &json!({"statuses": []}).to_string(),
        );
    let poll_gh = InjectUnsupportedGh::new(inner, "merge-async/poll-uuid-8", "poll_merge");
    let mut poll_opts = opts.clone();
    poll_opts.gate.merge_poll_ticks = Some(3);
    let err = land::merge_once(&poll_gh, &s, &bus, "alpha", 8, HEAD, &poll_opts)
        .await
        .unwrap_err();
    assert!(
        matches!(err, Error::Unsupported(ref op) if op == "poll_merge"),
        "unsupported poll must preserve Unsupported(poll_merge): {err}"
    );
    assert_eq!(
        poll_gh.matched_calls.load(Ordering::SeqCst),
        1,
        "unsupported poll must stop immediately instead of retrying 3 times"
    );
    let saved = crate::progress::read(&bus, "alpha", 8)
        .await
        .unwrap()
        .expect("submitted merge intent must be retained for reconciliation");
    assert!(saved.sent, "submitted merge must stay marked sent");
    assert_eq!(saved.uuid.as_deref(), Some("poll-uuid-8"));

    let (notes_after, _) = bus
        .read_page(std::slice::from_ref(&s.controller), 1, 100)
        .await
        .unwrap();
    let poll_alerts: Vec<_> = notes_after
        .iter()
        .filter(|n| n.note.body.contains("poll_merge"))
        .collect();
    assert_eq!(
        poll_alerts.len(),
        1,
        "controller must receive exactly one alert for poll_merge: {notes_after:?}"
    );
}

#[tokio::test]
async fn stub_forge_blocks_unresolved_threads_and_uses_adapter_urls_for_advisory_checks() {
    let stub = StubForge::ready();
    *stub.threads_res.lock().unwrap() = Ok(vec![ReviewThread {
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
