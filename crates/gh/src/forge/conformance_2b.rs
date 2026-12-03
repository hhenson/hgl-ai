//! Slice 2b (#830) conformance: contract cases for the coordinator, train, routing, batch and
//! bridge reads, the boundary that keeps their modules off the transport, and the
//! `cannot satisfy` refusal. `cases` states each entry's contract against the port; a
//! provider's test scripts its own transport to the case's scenario and passes it unchanged.

use std::path::Path;

use serde_json::json;

use crate::Error;
use crate::exec::fake::FakeGh;
use crate::forge::github::GithubForge;
use crate::forge::{self, BranchPulls, FleetReads, Forge, ForgeProvider};

const HEAD: &str = "1111111111111111111111111111111111111111";
const OTHER: &str = "2222222222222222222222222222222222222222";
const MAIN: &str = "3333333333333333333333333333333333333333";

/// The contract of each 2b entry, written against the port only.
pub(crate) mod cases {
    use super::*;

    /// Scenario R1: `alpha` answers with open #1 (head [`HEAD`], label `tier-2`) and #2,
    /// every open pull request listed, `main` at [`MAIN`]; `beta` gives no answer.
    pub(crate) async fn round_lists_each_answer_and_names_the_silent(fleet: &impl FleetReads) {
        let round = fleet.open_pull_requests().await.unwrap();
        assert_eq!(round.missing, ["beta"]);
        assert_eq!(round.repos.len(), 1);
        let alpha = round.repo("alpha").unwrap();
        assert_eq!(alpha.main.as_deref(), Some(MAIN));
        assert!(alpha.complete && !alpha.more);
        let pulls = alpha.pulls.as_ref().unwrap();
        assert_eq!(alpha.listed, pulls.len());
        let numbers: Vec<u64> = pulls.iter().map(|p| p.number).collect();
        assert_eq!(numbers, [1, 2]);
        assert_eq!(pulls[0].head, HEAD);
        assert_eq!(pulls[0].labels, ["tier-2"]);
        assert!(pulls[0].labels_complete);
    }

    /// Scenario R2: a train repository's open pull requests span two pages and the second
    /// read fails. The round is an error, never the first page alone.
    pub(crate) async fn round_refuses_a_page_that_fails(fleet: &impl FleetReads) {
        assert!(fleet.open_pull_requests().await.is_err());
    }

    /// Scenario T1: the repository's open pull request list cannot be read whole.
    pub(crate) async fn open_pull_evidence_refuses_a_partial_list(forge: &impl Forge) {
        assert!(forge.open_pull_evidence("alpha").await.is_err());
    }

    /// Scenario C1: [`HEAD`] is a train merge (two parents, forge-signed, first parent
    /// [`MAIN`]); [`OTHER`] does not exist.
    pub(crate) async fn head_commit_reads_a_commit_or_none(forge: &impl Forge) {
        let commit = forge.head_commit("alpha", HEAD).await.unwrap().unwrap();
        assert_eq!(commit.sha, HEAD);
        assert_eq!(commit.parent_count, Some(2));
        assert_eq!(commit.first_parent.as_deref(), Some(MAIN));
        assert_eq!(commit.signed_by_forge, Some(true));
        assert_eq!(forge.head_commit("alpha", OTHER).await.unwrap(), None);
    }

    /// Scenario I1: issue #5 is open with label `ready`; #6 is a pull request; #7 does not
    /// exist.
    pub(crate) async fn issue_reads_an_item_or_none(forge: &impl Forge) {
        let five = forge.issue("alpha", 5).await.unwrap().unwrap();
        assert_eq!((five.number, five.state.as_str()), (5, "open"));
        assert!(!five.is_pull_request);
        assert_eq!(five.labels, ["ready"]);
        assert!(
            forge
                .issue("alpha", 6)
                .await
                .unwrap()
                .unwrap()
                .is_pull_request
        );
        assert_eq!(forge.issue("alpha", 7).await.unwrap(), None);
    }

    /// Scenario B1: branch `b` has open #3 from this repository and open #4 from a fork; its
    /// closed pull requests are #8 (merged) and #9 (closed unmerged).
    pub(crate) async fn branch_pulls_keep_this_repository_and_the_asked_state(forge: &impl Forge) {
        let open = forge
            .branch_pulls("alpha", "b", BranchPulls::Open)
            .await
            .unwrap();
        let numbers: Vec<u64> = open.iter().map(|p| p.number).collect();
        assert_eq!(numbers, [3]);
        assert_eq!(open[0].head, HEAD);
        let merged = forge
            .branch_pulls("alpha", "b", BranchPulls::Merged)
            .await
            .unwrap();
        let numbers: Vec<u64> = merged.iter().map(|p| p.number).collect();
        assert_eq!(numbers, [8]);
    }

    /// Scenario B2: a branch listing too long to prove absence is refused.
    pub(crate) async fn branch_pulls_refuse_a_truncated_list(forge: &impl Forge) {
        assert!(
            forge
                .branch_pulls("alpha", "b", BranchPulls::Open)
                .await
                .is_err()
        );
    }

    /// Scenario M1: #9 has comments 11 then 12; #10 has a comment the forge gives no id.
    pub(crate) async fn comment_records_are_complete_or_an_error(forge: &impl Forge) {
        let records = forge.comment_records("alpha", 9).await.unwrap();
        let ids: Vec<u64> = records.iter().map(|r| r.id).collect();
        assert_eq!(ids, [11, 12]);
        assert_eq!(records[0].comment.author, "fleet");
        assert!(forge.comment_records("alpha", 10).await.is_err());
    }
}

fn included(body: &serde_json::Value) -> String {
    format!("HTTP/1.1 200 OK\r\n\r\n{body}")
}

fn settings(repos: &[&str]) -> crate::Settings {
    let mut s = crate::testutil::settings();
    s.repos = repos.iter().map(|r| r.to_string()).collect();
    s
}

fn pr_node(number: u64, head: &str, labels: &[&str]) -> serde_json::Value {
    json!({
        "number": number, "isDraft": false, "headRefOid": head, "headRefName": format!("b{number}"),
        "baseRefName": "main", "url": "",
        "labels": {"nodes": labels.iter().map(|l| json!({"name": l})).collect::<Vec<_>>(),
                   "pageInfo": {"hasNextPage": false}},
        "early": {"totalCount": 0, "nodes": []}, "late": {"nodes": []},
    })
}

#[tokio::test]
async fn github_round_lists_each_answer_and_names_the_silent() {
    let s = settings(&["alpha", "beta"]);
    let gh = FakeGh::default().on(
        "query CoordinatorScan",
        &json!({"data": {
            "rateLimit": {"cost": 1, "remaining": 4000, "resetAt": "2100-01-01T00:00:00Z"},
            "r0": {"main": {"target": {"oid": MAIN}}, "pullRequests": {
                "totalCount": 2, "pageInfo": {"hasNextPage": false},
                "nodes": [pr_node(1, HEAD, &["tier-2"]), pr_node(2, OTHER, &[])]}},
            "r1": null,
        }})
        .to_string(),
    );
    cases::round_lists_each_answer_and_names_the_silent(&forge::for_fleet(&gh, &s).unwrap()).await;
}

#[tokio::test]
async fn github_round_refuses_a_page_that_fails() {
    let mut s = settings(&["alpha"]);
    s.gates.entry("alpha".into()).or_default().train = true;
    let gh = FakeGh::default()
        .fail("endCursor=page-one", "gh: Server Error (HTTP 502)")
        .once(
            "query CoordinatorScan",
            &json!({"data": {
                "rateLimit": {"cost": 1, "remaining": 4000, "resetAt": "2100-01-01T00:00:00Z"},
                "r0": {"main": {"target": {"oid": MAIN}}, "pullRequests": {
                    "totalCount": 2, "pageInfo": {"hasNextPage": true, "endCursor": "page-one"},
                    "nodes": [pr_node(1, HEAD, &[])]}},
            }})
            .to_string(),
        );
    cases::round_refuses_a_page_that_fails(&forge::for_fleet(&gh, &s).unwrap()).await;
}

#[tokio::test]
async fn github_open_pull_evidence_refuses_a_partial_list() {
    let gh = FakeGh::default().on(
        "query TrainReady",
        &json!({"data": {"rateLimit": {"remaining": 4000}, "r0": null}}).to_string(),
    );
    cases::open_pull_evidence_refuses_a_partial_list(&GithubForge::new(&gh, "org-alpha")).await;
}

#[tokio::test]
async fn github_head_commit_reads_a_commit_or_none() {
    let commit = json!({"data": {"repository": {"object": {
        "oid": HEAD, "messageHeadline": format!("Train merge for #1 (own {OTHER})"),
        "author": {"user": {"login": "fleet"}},
        "signature": {"isValid": true, "wasSignedByGitHub": true},
        "parents": {"totalCount": 2, "nodes": [{"oid": MAIN}]},
    }}}});
    let gh = FakeGh::default()
        .on(
            &format!("oid={OTHER}"),
            r#"{"data":{"repository":{"object":null}}}"#,
        )
        .on("TrainMergeParent", &commit.to_string());
    cases::head_commit_reads_a_commit_or_none(&GithubForge::new(&gh, "org-alpha")).await;
}

#[tokio::test]
async fn github_issue_reads_an_item_or_none() {
    let gh = FakeGh::default()
        .on(
            "issues/5",
            &json!({"number": 5, "state": "open", "title": "t", "labels": [{"name": "ready"}]})
                .to_string(),
        )
        .on(
            "issues/6",
            &json!({"number": 6, "state": "open", "labels": [], "pull_request": {}}).to_string(),
        )
        .fail("issues/7", "gh: Not Found (HTTP 404)");
    cases::issue_reads_an_item_or_none(&GithubForge::new(&gh, "org-alpha")).await;
}

#[tokio::test]
async fn github_branch_pulls_keep_this_repository_and_the_asked_state() {
    let pull = |number: u64, repo: &str, merged_at: serde_json::Value| {
        json!({"number": number, "merged_at": merged_at, "body": "", "base": {"ref": "main"},
            "head": {"ref": "b", "sha": HEAD, "repo": {"full_name": repo}}})
    };
    let gh = FakeGh::default()
        .on(
            "state=open",
            &json!([
                pull(3, "org-alpha/alpha", json!(null)),
                pull(4, "fork/alpha", json!(null))
            ])
            .to_string(),
        )
        .on(
            "state=closed",
            &json!([
                pull(8, "org-alpha/alpha", json!("2026-01-01T00:00:00Z")),
                pull(9, "org-alpha/alpha", json!(null))
            ])
            .to_string(),
        );
    cases::branch_pulls_keep_this_repository_and_the_asked_state(&GithubForge::new(
        &gh,
        "org-alpha",
    ))
    .await;
    let many: Vec<_> = (1..=100)
        .map(|n| json!({"number": n, "head": {"ref": "other", "sha": HEAD, "repo": {"full_name": "org-alpha/alpha"}}}))
        .collect();
    let gh = FakeGh::default().on("state=open", &json!(many).to_string());
    cases::branch_pulls_refuse_a_truncated_list(&GithubForge::new(&gh, "org-alpha")).await;
}

#[tokio::test]
async fn github_comment_records_are_complete_or_an_error() {
    let comment = |id: Option<u64>| {
        let mut c = json!({"user": {"login": "fleet"}, "body": "b",
            "created_at": "2026-01-01T00:00:00Z", "updated_at": "2026-01-01T00:00:00Z"});
        if let Some(id) = id {
            c["id"] = id.into();
        }
        c
    };
    let gh = FakeGh::default()
        .on(
            "issues/9/comments",
            &included(&json!([comment(Some(11)), comment(Some(12))])),
        )
        .on("issues/10/comments", &included(&json!([comment(None)])));
    cases::comment_records_are_complete_or_an_error(&GithubForge::new(&gh, "org-alpha")).await;
}

/// FORGE-2: a provider that cannot satisfy the round's entry refuses the round with no
/// request made; the coordinator publishes nothing from it.
#[tokio::test]
async fn a_round_the_provider_cannot_satisfy_is_refused() {
    let mut s = settings(&["alpha"]);
    let mut resolved = s.resolved_repo("alpha");
    resolved.provider = ForgeProvider::Forgejo;
    s.resolved_repos.insert("alpha".into(), resolved);
    let gh = FakeGh::default();
    let refused = crate::coord::round(&gh, &s).await.unwrap_err();
    assert!(matches!(refused, Error::Unsupported(_)), "{refused}");
    assert!(gh.calls().is_empty(), "{:?}", gh.calls());
}

/// A provider without an allowance never sets `hold` from a round, and never stops paging.
#[test]
fn an_unmetered_allowance_never_holds() {
    use crate::table::{HoldChange, RateLimit, hold_after};
    let unmetered = RateLimit::unmetered();
    assert!(!unmetered.low(1000));
    assert!(unmetered.before_next_page(1000).is_ok());
    assert_eq!(
        hold_after(&unmetered, 1000, None, chrono::Utc::now()),
        HoldChange::Keep
    );
}

/// FORGE-2, FORGE-12: one fleet serves repositories on GitHub and Forgejo. Each provider reads
/// its own subset; while a provider has no fleet reader, the entry is `cannot satisfy` for
/// the fleet before any read, naming the provider and its repositories.
#[tokio::test]
async fn a_mixed_fleet_partitions_by_provider() {
    let mut s = settings(&["alpha", "beta", "gamma"]);
    let mut beta = s.resolved_repo("beta");
    beta.provider = ForgeProvider::Forgejo;
    s.resolved_repos.insert("beta".into(), beta);
    let gh = FakeGh::default();
    let fleet = forge::for_fleet(&gh, &s).unwrap();
    for refused in [
        fleet.open_pull_requests().await.err(),
        fleet.backlog(chrono::Utc::now()).await.err(),
        fleet.changed_since(chrono::Utc::now()).await.err(),
        fleet.check_access().await.err(),
    ] {
        let refused = refused.expect("cannot satisfy");
        assert!(
            matches!(&refused, Error::Unsupported(why) if why.starts_with("provider:forgejo") && why.contains("beta") && !why.contains("alpha")),
            "{refused}"
        );
    }
    assert!(gh.calls().is_empty(), "{:?}", gh.calls());
}

/// Providers' rounds come back as one, in the configured order of the repositories, with
/// the metered allowance.
#[test]
fn rounds_reassemble_in_configured_order() {
    use crate::forge::{RepoRound, Round, merge_rounds};
    use crate::table::RateLimit;
    let order: Vec<String> = ["alpha", "beta", "gamma", "delta"]
        .map(String::from)
        .to_vec();
    let repo = |name: &str| RepoRound {
        repo: name.into(),
        ..RepoRound::default()
    };
    let metered = RateLimit {
        limit: 5000,
        cost: 3,
        remaining: 4000,
        reset_at: "2100-01-01T00:00:00Z".into(),
    };
    let merged = merge_rounds(
        &order,
        vec![
            Round {
                repos: vec![repo("gamma")],
                missing: vec!["delta".into()],
                allowance: RateLimit::unmetered(),
            },
            Round {
                repos: vec![repo("beta"), repo("alpha")],
                missing: Vec::new(),
                allowance: metered.clone(),
            },
        ],
    );
    let names: Vec<&str> = merged.repos.iter().map(|r| r.repo.as_str()).collect();
    assert_eq!(names, ["alpha", "beta", "gamma"]);
    assert_eq!(merged.missing, ["delta"]);
    assert_eq!(merged.allowance, metered);
}

/// The fleet's batched read serves one owner on one API; any other repository is refused.
#[test]
fn a_fleet_across_owners_is_refused() {
    let mut s = settings(&["alpha", "beta"]);
    let mut beta = s.resolved_repo("beta");
    beta.owner = "someone-else".into();
    s.resolved_repos.insert("beta".into(), beta);
    let gh = FakeGh::default();
    assert!(matches!(
        forge::for_fleet(&gh, &s).err(),
        Some(Error::Unsupported(_))
    ));
}

/// Web links come from the repository's resolved forge, never a literal host.
#[test]
fn links_follow_the_resolved_web_base() {
    let mut s = settings(&["alpha"]);
    let mut alpha = s.resolved_repo("alpha");
    alpha.web_base = "https://forge.example.test/prefix".into();
    s.resolved_repos.insert("alpha".into(), alpha);
    let owner = s.owner_for("alpha").to_owned();
    assert_eq!(
        forge::issue_url(&s, "alpha", 7),
        format!("https://forge.example.test/prefix/{owner}/alpha/issues/7")
    );
    assert_eq!(
        forge::pr_files_url(&s, "alpha", 8),
        format!("https://forge.example.test/prefix/{owner}/alpha/pull/8/files")
    );
}

fn source(rel: &str) -> String {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join(rel);
    let src = std::fs::read_to_string(&path)
        .unwrap_or_else(|e| panic!("reading {}: {e}", path.display()));
    match src.find("#[cfg(test)]\nmod tests") {
        Some(end) => src[..end].to_owned(),
        None => src,
    }
}

/// Acceptance (#830): the 2b modules build no `gh` read, GraphQL query, cursor or allowance
/// outside the provider. Files whose writes move in #831 are checked for reads only.
#[test]
fn slice_2b_modules_read_only_through_the_port() {
    let reads = [
        "exec::get(",
        "exec::get_list(",
        "exec::get_pages(",
        "exec::get_raw(",
        "exec::graphql(",
        "exec::graphql_pages(",
        "exec::graphql_at(",
        "exec::text(",
        "read_bounded",
        "per_page=",
        "pageInfo",
        "endCursor",
        "rateLimit",
        "headRefOid",
        "query ",
        "\"data\"",
        "/comments?",
        "/pulls?",
        "git/commits/",
        "compare/",
        "https://github.com",
        "exec::check_auth(",
    ];
    let writes = [
        "exec::write(",
        "exec::write_json(",
        "exec::send_json(",
        "\"repos/",
        "repos/{",
    ];
    let clean = [
        "src/coord.rs",
        "src/coord/alerts.rs",
        "src/coord/conflicts.rs",
        "src/coord/harvest.rs",
        "src/coord/idle.rs",
        "src/coord/tiers.rs",
        "src/backlog.rs",
        "src/intake.rs",
        "src/pipeline.rs",
        "src/table.rs",
        "src/train/ahead.rs",
        "src/train/front.rs",
        // train/history.rs is git transport (fetch, push, credentials), not a forge read.
        "src/batch.rs",
        "src/batch/git.rs",
        "src/batch/receipts.rs",
        "src/routing/events.rs",
        "src/routing/watchdog.rs",
        "src/routing/worker.rs",
        "../hgl-ai/src/cmd/bridge.rs",
    ];
    // Their remaining `repos/` paths are writes, moved by #831.
    let reads_only = [
        "src/train.rs",
        "src/routing.rs",
        "src/routing/checks.rs",
        "src/batch/github.rs",
    ];
    let mut violations = Vec::new();
    for (file, needles) in clean
        .iter()
        .map(|f| (*f, reads.iter().chain(writes.iter()).collect::<Vec<_>>()))
        .chain(reads_only.iter().map(|f| (*f, reads.iter().collect())))
    {
        for (line_no, line) in source(file).lines().enumerate() {
            if line.trim().starts_with("//") {
                continue;
            }
            for needle in &needles {
                if line.contains(**needle) {
                    violations.push(format!("{file}:{}: `{needle}`", line_no + 1));
                }
            }
        }
    }
    assert!(
        violations.is_empty(),
        "2b modules must read through the forge port:\n{}",
        violations.join("\n")
    );
}
