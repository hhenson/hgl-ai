use std::collections::{BTreeSet, VecDeque};
use std::path::Path;
use std::sync::Mutex;
use std::time::Duration;

use hgl_ai_config::ForgeKind;

use super::*;
use crate::exec::fake::FakeGh;
use crate::gate::{self, Kind, Opts};
use crate::land::{self, LandOpts};
use crate::landing::{self, Verdict};
use crate::merge::{self, Asked, Merge, Submission};
use crate::testutil::{fixture, settings, without_receipts};

const HEAD: &str = "1f461fa77bba922fe81383df4c475feb58b7c233";
const OTHER_HEAD: &str = "2a2a2a2a2a2a2a2a2a2a2a2a2a2a2a2a2a2a2a2a";
const MAIN: &str = "0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a";
const MERGE_SHA: &str = "01e99ea5e46457bac035ca8a2699b6b6575b32ed";

/// Strip the `#[cfg(test)]` / `#[cfg(all(test, ...))]` module tail from a source file so
/// boundary assertions check production code only.
fn non_test_source(rel: &str) -> String {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join(rel);
    let src = std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("{}: {e}", path.display()));
    for marker in ["\n#[cfg(test)]\nmod tests", "\n#[cfg(all(test,"] {
        if let Some(pos) = src.find(marker) {
            return src[..pos].to_owned();
        }
    }
    src
}

/// Acceptance check (hgl-ai#829): no moved module builds a `gh` argument list, REST path,
/// GitHub URL, or GraphQL query outside the adapter.
#[test]
fn moved_modules_have_no_gh_args_or_graphql_outside_adapter() {
    let moved = [
        "src/gate.rs",
        "src/gate/owner_questions.rs",
        "src/gate/signoff.rs",
        "src/gate/stack.rs",
        "src/land.rs",
        "src/landing.rs",
        "src/merge.rs",
    ];
    let forbidden = [
        "exec::get",
        "exec::write",
        "exec::graphql",
        "exec::parse_stream",
        "exec::flatten",
        "exec::is_not_found",
        "exec::is_rate_limit_text",
        "exec::is_auth_text",
        "exec::text",
        "exec::Output",
        "exec::LandingWrite",
        "exec::MergeRequest",
        ".read_bounded(",
        ".landing_write(",
        ".gh_write(",
        ".gh_write_json(",
        "repos/{",
        "\"repos/",
        "reviewThreads",
        "closingIssuesReferences",
        "endCursor",
        "pageInfo",
        "query ",
        "https://github.com/",
    ];
    for file in moved {
        let code = non_test_source(file);
        for token in forbidden {
            assert!(
                !code.contains(token),
                "{file} still contains forbidden GitHub/transport token {token:?} outside the adapter"
            );
        }
    }
}

/// Acceptance check (hgl-ai#829): the port interface carries no GitHub-only notions.
#[test]
fn forge_port_carries_no_github_only_notions() {
    let port = non_test_source("src/forge.rs");
    for token in [
        "node_id",
        "nodeId",
        "endCursor",
        "pageInfo",
        "supports_graphql",
        "serde_json::Value",
    ] {
        assert!(
            !port.contains(token),
            "src/forge.rs carries GitHub-only token {token:?}"
        );
    }
}

#[tokio::test]
async fn per_repo_forge_configuration_selects_adapter_and_defaults_to_github() {
    let mut s = settings();
    assert_eq!(s.forge_adapter("alpha"), ForgeKind::Github);
    assert_eq!(s.forge_adapter("beta"), ForgeKind::Github);

    s.forge = ForgeKind::Forgejo;
    s.gates.entry("alpha".into()).or_default().forge = Some(ForgeKind::Github);
    assert_eq!(s.forge_adapter("alpha"), ForgeKind::Github);
    assert_eq!(s.forge_adapter("ALPHA"), ForgeKind::Github);
    assert_eq!(s.forge_adapter("beta"), ForgeKind::Forgejo);

    let gh = FakeGh::default().on("pulls/7", &fixture("pr-open.json"));
    let pr = gate::fetch_pr(&gh, &s, "alpha", 7).await.unwrap();
    assert_eq!(pr.number, 7);
    assert_eq!(pr.head, HEAD);

    let err = gate::fetch_pr(&gh, &s, "beta", 7).await.unwrap_err();
    assert!(
        matches!(err, Error::Unsupported(ref msg) if msg.contains("forgejo")),
        "expected Unsupported for forgejo repo, got {err:?}"
    );
    let assessed = landing::assess(&gh, &s, None, "beta", 7, HEAD).await;
    assert!(
        matches!(assessed.verdict, Verdict::Unread(Error::Unsupported(_))),
        "expected Unread(Unsupported), got {:?}",
        assessed.verdict
    );
    let plan_err = land::plan(&gh, &s, None, "beta", 7, HEAD, &LandOpts::default())
        .await
        .unwrap_err();
    assert!(
        matches!(plan_err, Error::Unsupported(_)),
        "expected Unsupported from land::plan, got {plan_err:?}"
    );
    assert!(
        gh.calls().iter().all(|c| !c.contains("/beta/")),
        "unsupported adapter must not call gh for beta: {:?}",
        gh.calls()
    );
}

/// Pure in-memory [`Forge`] implementation (no [`Gh`] executor at all) proving that
/// `gate`, `landing`, and `merge` depend only on the functional port.
#[derive(Default)]
struct StubForge {
    prs: Mutex<VecDeque<PullRequest>>,
    landing_pulls: Mutex<VecDeque<LandingPullSnapshot>>,
    main: String,
    threads: Vec<ReviewThread>,
    approvals: Mutex<u32>,
    dismissals: Mutex<Vec<u64>>,
    merges: Mutex<Vec<String>>,
    latest_review: Mutex<Option<PullReview>>,
    stored_review: Mutex<Option<PullReview>>,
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
            branch: "codex/q829-test".into(),
            head_repo: Some("hhenson/alpha".into()),
            base: "main".into(),
            draft: false,
            title: "Test PR".into(),
            merge_commit: None,
            url: "https://forge.example/hhenson/alpha/pulls/7".into(),
            review_tier: None,
            merged_at: None,
        }
    }

    fn merged_pr(head: &str, merge_commit: &str) -> PullRequest {
        PullRequest {
            state: "closed".into(),
            merged: true,
            merge_commit: Some(merge_commit.into()),
            ..Self::open_pr(head)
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
        let mut s = Self {
            main: MAIN.into(),
            ..Self::default()
        };
        s.prs.get_mut().unwrap().push_back(Self::open_pr(HEAD));
        s.prs
            .get_mut()
            .unwrap()
            .push_back(Self::merged_pr(HEAD, MERGE_SHA));
        s.landing_pulls
            .get_mut()
            .unwrap()
            .push_back(Self::snapshot(HEAD));
        s.landing_pulls
            .get_mut()
            .unwrap()
            .push_back(Self::snapshot(HEAD));
        s
    }
}

impl Forge for StubForge {
    fn commit_url(&self, repo: &str, head: &str) -> String {
        format!("https://forge.example/hhenson/{repo}/commit/{head}")
    }

    fn check_url(&self, repo: &str, head: &str, check: &CheckRun) -> String {
        format!(
            "https://forge.example/hhenson/{repo}/commit/{head}/checks/{}",
            check.id
        )
    }

    fn pr_files_url(&self, repo: &str, number: u64) -> String {
        format!("https://forge.example/hhenson/{repo}/pulls/{number}/files")
    }

    async fn fetch_pr(&self, _repo: &str, _number: u64) -> Result<PullRequest> {
        let mut q = self.prs.lock().unwrap();
        if q.len() > 1 {
            Ok(q.pop_front().unwrap())
        } else {
            Ok(q.front().cloned().unwrap_or_else(|| Self::open_pr(HEAD)))
        }
    }

    async fn main_head(&self, _repo: &str) -> Result<String> {
        Ok(self.main.clone())
    }

    async fn main_head_if_present(&self, _repo: &str) -> Result<Option<String>> {
        Ok(Some(self.main.clone()))
    }

    async fn landing_main_head(&self, _repo: &str) -> Result<String> {
        Ok(self.main.clone())
    }

    async fn commit_parents(&self, _repo: &str, _sha: &str) -> Result<Vec<String>> {
        Ok(vec![MAIN.into()])
    }

    async fn commit_meta(&self, _repo: &str, _sha: &str) -> Result<Option<CommitMeta>> {
        Ok(None)
    }

    async fn commits_behind(&self, _repo: &str, _head: &str, _base: &str) -> Result<u64> {
        Ok(0)
    }

    async fn compare_files(&self, _repo: &str, _base: &str, _head: &str) -> Result<FileList> {
        Ok(FileList {
            files: vec!["src/lib.rs".into()],
            whole: true,
        })
    }

    async fn compare_changes(&self, _repo: &str, _base: &str, _head: &str) -> Result<ChangedFiles> {
        Ok(ChangedFiles {
            files: Vec::new(),
            complete: true,
        })
    }

    async fn compare_diff_stats(
        &self,
        _repo: &str,
        _base: &str,
        _head: &str,
    ) -> Result<Vec<ChangedFile>> {
        Ok(Vec::new())
    }

    async fn pr_files(&self, _repo: &str, _number: u64) -> Result<Vec<PrFile>> {
        Ok(vec![PrFile {
            name: "src/lib.rs".into(),
            status: "modified".into(),
        }])
    }

    async fn pr_diff(&self, _repo: &str, _number: u64) -> Result<String> {
        Ok("+fn ok() {}\n".into())
    }

    async fn open_pr_heads(&self, _repo: &str) -> Result<Vec<OpenPrHead>> {
        Ok(vec![OpenPrHead {
            number: 7,
            head: HEAD.into(),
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
        Ok(self.threads.clone())
    }

    async fn commit_checks(&self, _repo: &str, _head: &str) -> Result<Vec<CheckRun>> {
        Ok(Vec::new())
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
        Err(Error::Unsupported("stub".into()))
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
        Ok(self.latest_review.lock().unwrap().clone())
    }

    async fn landing_pull(&self, _target: &LandingTarget) -> Result<LandingPullSnapshot> {
        let mut q = self.landing_pulls.lock().unwrap();
        if q.len() > 1 {
            Ok(q.pop_front().unwrap())
        } else {
            Ok(q.front().cloned().unwrap_or_else(|| Self::snapshot(HEAD)))
        }
    }

    async fn read_review(&self, _target: &LandingTarget, _review_id: u64) -> Result<PullReview> {
        self.stored_review
            .lock()
            .unwrap()
            .clone()
            .ok_or_else(|| crate::invalid("no review"))
    }

    async fn approve_landing(&self, target: &LandingTarget) -> Result<ApprovalOutcome> {
        *self.approvals.lock().unwrap() += 1;
        let review = PullReview {
            id: 42,
            author: target.owner.clone(),
            state: ReviewState::Approved,
            commit: Some(target.head.clone()),
            body: merge::APPROVAL_BODY.into(),
        };
        *self.stored_review.lock().unwrap() = Some(review.clone());
        Ok(ApprovalOutcome::Approved(review))
    }

    async fn dismiss_landing_approval(
        &self,
        target: &LandingTarget,
        review_id: u64,
    ) -> Result<Option<PullReview>> {
        self.dismissals.lock().unwrap().push(review_id);
        let dismissed = PullReview {
            id: review_id,
            author: target.owner.clone(),
            state: ReviewState::Dismissed,
            commit: Some(target.head.clone()),
            body: merge::APPROVAL_BODY.into(),
        };
        *self.stored_review.lock().unwrap() = Some(dismissed.clone());
        Ok(Some(dismissed))
    }

    async fn submit_merge(&self, target: &LandingTarget) -> Result<Submission> {
        self.merges.lock().unwrap().push(target.head.clone());
        Ok(Submission {
            asked: Asked::Done(Merge::Merged { uuid: None }),
            failure: None,
        })
    }

    async fn poll_merge(&self, _repo: &str, _number: u64, _request_id: &str) -> Result<MergePoll> {
        Ok(MergePoll::Done(Merge::Merged { uuid: None }))
    }
}

#[tokio::test]
async fn stub_forge_drives_landing_and_gate_without_gh() {
    let s = without_receipts(settings(), &["alpha"]);
    let stub = StubForge::ready();

    let assessed = landing::assess_with_forge(&stub, None, "alpha", 7, HEAD).await;
    let Verdict::Merge(pr) = assessed.verdict else {
        panic!("expected Verdict::Merge, got {:?}", assessed.verdict);
    };
    let merged = gate::evaluate_with_forge(
        &stub,
        &s,
        None,
        "alpha",
        7,
        HEAD,
        pr,
        &Opts::default(),
        true,
        None,
        None,
    )
    .await
    .unwrap();
    assert_eq!(merged.kind(), Kind::Merged, "{}", merged.line);
    assert_eq!(merged.merge_commit(), Some(MERGE_SHA));
    assert_eq!(*stub.approvals.lock().unwrap(), 1);
    assert_eq!(stub.merges.lock().unwrap().as_slice(), [HEAD]);
}

/// PC-1 proof over the forge port: a moved head is refused both at the gate and between
/// approval and merge (dismissing the stale approval and making no merge write).
#[tokio::test]
async fn pc1_moved_head_refused_through_forge_port() {
    let s = without_receipts(settings(), &["alpha"]);

    // 1. Moved head at gate entry is blocked with zero writes.
    let stub = StubForge::ready();
    let moved_pr = StubForge::open_pr(OTHER_HEAD);
    let outcome = gate::evaluate_with_forge(
        &stub,
        &s,
        None,
        "alpha",
        7,
        HEAD,
        moved_pr,
        &Opts::default(),
        true,
        None,
        None,
    )
    .await
    .unwrap();
    assert_eq!(outcome.kind(), Kind::Blocked, "{}", outcome.line);
    assert!(outcome.line.contains("head moved"), "{}", outcome.line);
    assert_eq!(*stub.approvals.lock().unwrap(), 0);
    assert!(stub.merges.lock().unwrap().is_empty());

    // 2. Intervening push after approval: confirm_target refuses, dismisses stale approval,
    // and never submits the merge.
    let stub = StubForge {
        main: MAIN.into(),
        landing_pulls: Mutex::new(VecDeque::from([
            StubForge::snapshot(HEAD),
            StubForge::snapshot(OTHER_HEAD),
        ])),
        ..StubForge::default()
    };
    let target = LandingTarget::new(&s, "alpha", 7, HEAD).unwrap();
    let err = merge::approve_and_merge_with_forge(
        &stub,
        &target,
        MAIN,
        None,
        None,
        tokio::time::Instant::now() + Duration::from_secs(5),
        Duration::ZERO,
    )
    .await
    .unwrap_err();
    assert!(
        err.to_string().contains("changed after the gate"),
        "unexpected error: {err}"
    );
    assert_eq!(*stub.approvals.lock().unwrap(), 1);
    assert_eq!(stub.dismissals.lock().unwrap().as_slice(), [42]);
    assert!(stub.merges.lock().unwrap().is_empty());
}

#[tokio::test]
async fn stub_forge_blocks_unresolved_threads_and_uses_adapter_urls_for_advisory_checks() {
    let mut s = without_receipts(settings(), &["alpha"]);

    // 1. Unresolved non-bot thread blocks with zero writes.
    let mut stub = StubForge::ready();
    stub.threads = vec![ReviewThread {
        resolved: false,
        first_comment: Some(ReviewThreadComment {
            author: Some("reviewer".into()),
            author_is_bot: false,
            body: "Please fix".into(),
            commit: Some(HEAD.into()),
            discussion_url: None,
        }),
    }];
    let outcome = gate::evaluate_with_forge(
        &stub,
        &s,
        None,
        "alpha",
        7,
        HEAD,
        StubForge::open_pr(HEAD),
        &Opts::default(),
        true,
        None,
        None,
    )
    .await
    .unwrap();
    assert_eq!(outcome.kind(), Kind::Blocked, "{}", outcome.line);
    assert!(
        outcome.line.contains("unresolved threads"),
        "{}",
        outcome.line
    );
    assert_eq!(*stub.approvals.lock().unwrap(), 0);
    assert!(stub.merges.lock().unwrap().is_empty());

    // 2. Hosted-advisory report derives links from the Forge adapter, not hard-coded github.com.
    let gate_cfg = s.gates.entry("alpha".into()).or_default();
    gate_cfg.hosted = hgl_ai_config::github::HostedChecks::Advisory;
    gate_cfg.checks = vec!["ci-lint".into(), "ci-missing".into()];
    gate_cfg.verdicts = vec!["linux".into()];
    let rules = s.gate_rules("alpha");
    let facts = gate::Facts {
        pr: StubForge::open_pr(HEAD),
        checks: Some(vec![CheckRun {
            id: 99,
            name: "ci-lint".into(),
            status: "completed".into(),
            conclusion: Some("failure".into()),
            commit_status: false,
        }]),
        ..gate::Facts::default()
    };
    let report = gate::advisory_report(&facts, &rules, &stub, "alpha").unwrap();
    assert!(
        report.contains(&format!(
            "https://forge.example/hhenson/alpha/commit/{HEAD}/checks/99"
        )),
        "{report}"
    );
    assert!(
        report.contains(&format!(
            "https://forge.example/hhenson/alpha/commit/{HEAD}"
        )),
        "{report}"
    );
    assert!(!report.contains("github.com"), "{report}");
}
