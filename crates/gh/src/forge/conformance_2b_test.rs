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

    /// Scenario C1: [`HEAD`] is a train merge by `fleet` headed `Train merge for #1 (own
    /// OTHER)`, with two parents, the first [`MAIN`]; [`OTHER`] does not exist. Every
    /// provider reads this.
    pub(crate) async fn head_commit_reads_a_commit_or_none(forge: &impl Forge) {
        let commit = forge.head_commit("alpha", HEAD).await.unwrap().unwrap();
        assert_eq!(commit.sha, HEAD);
        assert_eq!(commit.parent_count, Some(2));
        assert_eq!(commit.first_parent.as_deref(), Some(MAIN));
        assert_eq!(
            commit.headline,
            Some(format!("Train merge for #1 (own {OTHER})"))
        );
        assert_eq!(commit.author.as_deref(), Some("fleet"));
        assert_eq!(forge.head_commit("alpha", OTHER).await.unwrap(), None);
    }

    /// Scenario C2: the C1 merge, made through the forge and signed by it. Applies only where
    /// the provider makes branch merges through the forge (GitHub); not on Forgejo until
    /// #919. Split from C1 by the architect's ruling on #832 (comment 31218), the one
    /// accepted change to #871's suite.
    pub(crate) async fn head_commit_reports_the_forge_signature(forge: &impl Forge) {
        let commit = forge.head_commit("alpha", HEAD).await.unwrap().unwrap();
        assert_eq!(commit.signature_valid, Some(true));
        assert_eq!(commit.signed_by_forge, Some(true));
    }

    /// Scenario I1: issue #5 is open with label `ready`, body `b`, filed by `filer` at
    /// 2026-12-01T08:00:00Z; #6 is a pull request; #7 does not exist.
    pub(crate) async fn issue_reads_an_item_or_none(forge: &impl Forge) {
        let five = forge.issue("alpha", 5).await.unwrap().unwrap();
        assert_eq!((five.number, five.state.as_str()), (5, "open"));
        assert!(!five.is_pull_request);
        assert_eq!(five.labels, ["ready"]);
        assert_eq!(five.body.as_deref(), Some("b"));
        assert_eq!(five.author.as_deref(), Some("filer"));
        assert_eq!(five.created_at.as_deref(), Some("2026-12-01T08:00:00Z"));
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

    /// Scenario B2: branch `b`'s open list spans two pages, the second holding #3; the
    /// whole list is read.
    pub(crate) async fn branch_pulls_read_every_page(forge: &impl Forge) {
        let open = forge
            .branch_pulls("alpha", "b", BranchPulls::Open)
            .await
            .unwrap();
        let numbers: Vec<u64> = open.iter().map(|p| p.number).collect();
        assert_eq!(numbers, [3]);
    }

    /// Scenario B3: the second page of branch `b`'s list fails; no partial answer.
    pub(crate) async fn branch_pulls_refuse_a_failed_page(forge: &impl Forge) {
        assert!(
            forge
                .branch_pulls("alpha", "b", BranchPulls::Open)
                .await
                .is_err()
        );
    }

    /// Scenario H1 (hgl-ai#1224): [`HEAD`] is the final head of merged #8; #9, closed
    /// unmerged, also ends at [`HEAD`]. Only #8 holds it; a short commit id is refused.
    pub(crate) async fn merged_pulls_holding_keep_the_merged(forge: &impl Forge) {
        let pulls = forge.merged_pulls_holding("alpha", HEAD).await.unwrap();
        assert_eq!(
            pulls,
            [forge::MergedPull {
                number: 8,
                head: HEAD.into()
            }]
        );
        assert!(forge.merged_pulls_holding("alpha", "1111").await.is_err());
    }

    /// Scenario H2: the second page of the list fails; no partial answer.
    pub(crate) async fn merged_pulls_holding_refuse_a_failed_page(forge: &impl Forge) {
        assert!(forge.merged_pulls_holding("alpha", HEAD).await.is_err());
    }

    /// Scenario O1: `alpha` has open #3 (branch `b`, head [`HEAD`], this repository, ready)
    /// and open draft #4.
    pub(crate) async fn open_pulls_list_every_open_pull(forge: &impl Forge) {
        let pulls = forge.open_pulls("alpha").await.unwrap();
        let three = pulls.iter().find(|p| p.number == 3).unwrap();
        assert_eq!((three.head.as_str(), three.branch.as_str()), (HEAD, "b"));
        assert_eq!(three.head_repo.as_deref(), Some("org-alpha/alpha"));
        assert!(!three.draft);
        assert!(pulls.iter().find(|p| p.number == 4).unwrap().draft);
    }

    /// Scenario P1: #7 at [`HEAD`] was opened by `fleet` against `org-alpha/alpha`'s `main`.
    pub(crate) async fn pull_identity_names_author_and_base(forge: &impl Forge) {
        let pull = forge.pull_identity("alpha", 7).await.unwrap();
        assert_eq!((pull.pr.number, pull.pr.head.as_str()), (7, HEAD));
        assert_eq!(pull.pr.base, "main");
        assert_eq!(pull.author.as_deref(), Some("fleet"));
        assert_eq!(pull.base_repo.as_deref(), Some("org-alpha/alpha"));
    }

    /// Scenario O2: `alpha`'s open list holds a row with no head; the list is refused.
    pub(crate) async fn open_pulls_refuse_a_row_without_identity(forge: &impl Forge) {
        assert!(forge.open_pulls("alpha").await.is_err());
    }

    /// Scenario P2: asking for #7 returns #8; the answer is refused.
    pub(crate) async fn pull_identity_refuses_another_number(forge: &impl Forge) {
        assert!(forge.pull_identity("alpha", 7).await.is_err());
    }

    /// Scenario A1: the credential acts as `fleet`. The one entry for the writing identity
    /// (#920): the login the writes, a batch's preflight and its push are made as.
    pub(crate) async fn writer_login_names_the_acting_login(forge: &impl forge::ForgeWrite) {
        assert_eq!(forge.writer_login().await.unwrap(), "fleet");
    }

    /// Scenario G1 (slice 2d, #920): at [`HEAD`] of `alpha`, `lib/sub` is a submodule pinned
    /// at [`OTHER`] and `deps/c++` (a configured path may be any Git path) at [`MAIN`],
    /// `README` a file, `gone` absent, and `bad` a submodule without a full commit id.
    pub(crate) async fn gitlink_reads_a_submodule_pin(forge: &impl Forge) {
        assert_eq!(
            forge
                .gitlink("alpha", "lib/sub", HEAD)
                .await
                .unwrap()
                .as_deref(),
            Some(OTHER)
        );
        assert_eq!(forge.gitlink("alpha", "README", HEAD).await.unwrap(), None);
        assert_eq!(forge.gitlink("alpha", "gone", HEAD).await.unwrap(), None);
        assert_eq!(forge.gitlink("alpha", "bad", HEAD).await.unwrap(), None);
        assert_eq!(
            forge
                .gitlink("alpha", "deps/c++", HEAD)
                .await
                .unwrap()
                .as_deref(),
            Some(MAIN)
        );
    }

    /// Scenario G2: a path or revision that could leave the contents read is refused before
    /// any request (the provider's transport is given no route).
    pub(crate) async fn gitlink_refuses_an_unsafe_query(forge: &impl Forge) {
        for (path, rev) in [
            ("../x", HEAD),
            ("lib/../../x", HEAD),
            ("lib/./sub", HEAD),
            ("/abs", HEAD),
            ("lib//sub", HEAD),
            ("lib/sub/", HEAD),
            ("lib\nsub", HEAD),
            ("lib/sub", "main&x=1"),
            ("lib/sub", "a b"),
            ("lib/sub", "a#b"),
        ] {
            assert!(
                forge.gitlink("alpha", path, rev).await.is_err(),
                "{path} {rev}"
            );
        }
    }

    /// Scenario B1 (#926): `main` is at [`MAIN`]; [`HEAD`]'s parents are [`MAIN`] then
    /// [`OTHER`]; [`OTHER`]'s commit reply is larger than [`forge::CONFIG_COMMIT_MAX`].
    pub(crate) async fn config_reads_are_bounded(forge: &impl Forge) {
        assert_eq!(forge.config_main_head("alpha").await.unwrap(), MAIN);
        assert_eq!(
            forge.config_commit_parents("alpha", HEAD).await.unwrap(),
            [MAIN, OTHER]
        );
        let oversize = forge.config_commit_parents("alpha", OTHER).await;
        assert!(
            matches!(oversize, Err(Error::ResponseTooLarge)),
            "{oversize:?}"
        );
    }

    /// Scenario F1 (#926): at [`HEAD`] of `alpha`, `release.toml` is a file holding `x = 1\n`
    /// with blob [`OTHER`], `gone.toml` is absent, `link` a symlink and `bad` a file whose
    /// content is not base64.
    pub(crate) async fn file_at_reads_a_file_or_none(forge: &impl Forge) {
        let file = forge
            .file_at("alpha", "release.toml", HEAD)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(file.blob, OTHER);
        assert_eq!(file.content, b"x = 1\n");
        assert_eq!(
            forge.file_at("alpha", "gone.toml", HEAD).await.unwrap(),
            None
        );
        assert!(forge.file_at("alpha", "link", HEAD).await.is_err());
        assert!(forge.file_at("alpha", "bad", HEAD).await.is_err());
    }

    /// Scenario F2: a path or revision that could leave the contents read is refused before
    /// any request.
    pub(crate) async fn file_at_refuses_an_unsafe_query(forge: &impl Forge) {
        for (path, rev) in [
            ("../x", HEAD),
            ("recipes/../../x", HEAD),
            ("/abs", HEAD),
            ("recipes//a.toml", HEAD),
            ("release.toml", "main&x=1"),
        ] {
            assert!(
                forge.file_at("alpha", path, rev).await.is_err(),
                "{path} {rev}"
            );
        }
    }

    /// Scenario M1 (#926): [`MAIN`] has commits [`HEAD`] lacks; [`OTHER`] has none (it is
    /// behind [`HEAD`]).
    pub(crate) async fn moved_past_says_whether_main_has_more(forge: &impl Forge) {
        assert!(forge.moved_past("alpha", HEAD, MAIN).await.unwrap());
        assert!(!forge.moved_past("alpha", HEAD, OTHER).await.unwrap());
    }

    /// Scenario I1 (#926): #7 has one conversation: `bot` opened it at line 12 of `lib.rs` in
    /// [`HEAD`] at `2026-01-01T00:00:00Z`, and `owner` replied.
    pub(crate) async fn inline_comments_name_the_opening_comment(forge: &impl Forge) {
        let comments = forge.inline_comments("alpha", 7).await.unwrap();
        assert_eq!(comments.len(), 2, "{comments:?}");
        let opening = comments.iter().find(|c| c.author == "bot").unwrap();
        assert!(!opening.reply);
        assert_eq!(opening.commit.as_deref(), Some(HEAD));
        assert_eq!(opening.path.as_deref(), Some("lib.rs"));
        assert_eq!(opening.line, Some(12));
        assert_eq!(opening.created_at.as_deref(), Some("2026-01-01T00:00:00Z"));
        let reply = comments.iter().find(|c| c.author == "owner").unwrap();
        assert!(reply.reply);
    }

    /// Scenario K1: `ok` reports one passing check at [`HEAD`]; `run_elsewhere` a check run
    /// of [`OTHER`]; `status_elsewhere` a status page of [`OTHER`]. Only `ok` answers.
    pub(crate) async fn checks_are_of_the_asked_head(
        ok: &impl Forge,
        run_elsewhere: &impl Forge,
        status_elsewhere: &impl Forge,
    ) {
        let checks = ok.commit_checks("alpha", HEAD).await.unwrap();
        assert!(checks.iter().any(|c| c.name == "ci" && c.passed()));
        assert!(run_elsewhere.commit_checks("alpha", HEAD).await.is_err());
        assert!(status_elsewhere.commit_checks("alpha", HEAD).await.is_err());
    }

    /// Scenario K2: `run_unnamed` reports a run that names no commit; `status_unnamed` a status
    /// page with statuses that names no commit. Neither answers.
    pub(crate) async fn checks_must_name_their_commit(
        run_unnamed: &impl Forge,
        status_unnamed: &impl Forge,
    ) {
        assert!(run_unnamed.commit_checks("alpha", HEAD).await.is_err());
        assert!(status_unnamed.commit_checks("alpha", HEAD).await.is_err());
    }

    /// Scenario T2: the coordinator fixture round (alpha, beta, gamma) renders, read at
    /// `read`, to exactly `expected`.
    pub(crate) async fn round_renders_exactly(
        fleet: &impl FleetReads,
        s: &crate::Settings,
        read: &str,
        expected: &str,
    ) {
        let round = fleet.open_pull_requests().await.unwrap();
        let table = crate::table::Table {
            read: read.into(),
            rate: Some(round.allowance.clone()),
            rows: crate::table::rows(&round, &s.review_bot, &s.note_authors, &s.owner, read)
                .into_iter()
                .map(|i| i.row)
                .collect(),
            conflicts: None,
        };
        assert_eq!(table.render(), expected);
    }

    /// Scenario L1: the backlog fixture (alpha, beta, gamma) at `now` renders to exactly
    /// `expected`.
    pub(crate) async fn backlog_renders_exactly(
        fleet: &impl FleetReads,
        now: chrono::DateTime<chrono::Utc>,
        expected: &str,
    ) {
        let reading = fleet.backlog(now).await.unwrap();
        assert_eq!(reading.backlog.render(), expected);
        assert!(reading.missing.is_empty());
    }

    /// Scenario N1: nothing changed since `from`: a complete, empty answer.
    pub(crate) async fn nothing_changed_is_a_complete_answer(
        fleet: &impl FleetReads,
        from: chrono::DateTime<chrono::Utc>,
    ) {
        let reading = fleet.changed_since(from).await.unwrap();
        assert!(reading.items.is_some_and(|items| items.is_empty()));
    }

    /// Scenario N2: a later page of changes does not advance; no partial answer.
    pub(crate) async fn changes_that_do_not_advance_are_refused(
        fleet: &impl FleetReads,
        from: chrono::DateTime<chrono::Utc>,
    ) {
        assert!(fleet.changed_since(from).await.is_err());
    }

    /// Scenario R3: a refused read may resume at `at`. Applies only where the provider
    /// meters reads (GitHub); an unmetered provider runs U1 instead (architect ruling on
    /// #832, comment 31289).
    pub(crate) async fn read_resume_at_reports_the_reset(
        fleet: &impl FleetReads,
        at: chrono::DateTime<chrono::Utc>,
    ) {
        assert_eq!(fleet.read_resume_at().await, Some(at));
    }

    /// Scenario U1, R3's complement for a provider that meters no reads: `alpha` answers
    /// with nothing open and nothing changed since `now`; every reading reports
    /// [`crate::table::RateLimit::unmetered`] and there is no reset to wait for.
    pub(crate) async fn unmetered_reads_report_no_reset(
        fleet: &impl FleetReads,
        now: chrono::DateTime<chrono::Utc>,
    ) {
        let unmetered = crate::table::RateLimit::unmetered();
        assert_eq!(
            fleet.open_pull_requests().await.unwrap().allowance,
            unmetered
        );
        assert_eq!(fleet.backlog(now).await.unwrap().rate, unmetered);
        assert_eq!(fleet.changed_since(now).await.unwrap().rate, unmetered);
        assert_eq!(fleet.read_resume_at().await, None);
    }

    /// Scenario X1: `allowed` can read the forge; `denied` cannot and says so as `Auth`.
    pub(crate) async fn access_is_checked(allowed: &impl FleetReads, denied: &impl FleetReads) {
        allowed.check_access().await.unwrap();
        assert!(matches!(denied.check_access().await, Err(Error::Auth(_))));
    }

    /// Scenario M1: #9 has comments 11 then 12; #10 has a comment the forge gives no id.
    pub(crate) async fn comment_records_are_complete_or_an_error(forge: &impl Forge) {
        let records = forge.comment_records("alpha", 9).await.unwrap();
        let ids: Vec<u64> = records.iter().map(|r| r.id).collect();
        assert_eq!(ids, [11, 12]);
        assert_eq!(records[0].comment.author, "fleet");
        assert!(forge.comment_records("alpha", 10).await.is_err());
    }

    /// Scenario N3 (ruling 19838): changes come back in the configured order of the
    /// repositories, then by number, whatever order the provider gathers them in.
    pub(crate) async fn changes_follow_the_configured_order(
        fleet: &impl FleetReads,
        from: chrono::DateTime<chrono::Utc>,
        expected: &[(&str, u64)],
    ) {
        let items = fleet.changed_since(from).await.unwrap().items.unwrap();
        let got: Vec<(&str, u64)> = items
            .iter()
            .map(|item| (item.repo.as_str(), item.node.number))
            .collect();
        assert_eq!(got, expected);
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
    let forge = GithubForge::new(&gh, "org-alpha");
    cases::head_commit_reads_a_commit_or_none(&forge).await;
    cases::head_commit_reports_the_forge_signature(&forge).await;
}

#[tokio::test]
async fn github_issue_reads_an_item_or_none() {
    let gh = FakeGh::default()
        .on(
            "issues/5",
            &json!({"number": 5, "state": "open", "title": "t", "labels": [{"name": "ready"}],
                    "body": "b", "user": {"login": "filer"},
                    "created_at": "2026-12-01T08:00:00Z"})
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

/// FORGE-2: a fleet the forge cannot satisfy refuses the round with no request made; the
/// coordinator publishes nothing from it. (Every provider has a fleet reader since #832;
/// what remains is a GitHub fleet across owners.)
#[tokio::test]
async fn a_round_the_provider_cannot_satisfy_is_refused() {
    let mut s = settings(&["alpha"]);
    let mut resolved = s.resolved_repo("alpha");
    resolved.owner = "someone-else".into();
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

/// FORGE-2, FORGE-12: one fleet serves repositories on GitHub and Forgejo, each provider
/// reading its own subset: `alpha` and `gamma` through GitHub, `beta` through its Forgejo
/// profile (here with no read credential, so it refuses as `Auth` without a request). The
/// merged answers are `forge::tests::forgejo::two_b`'s mixed-fleet cases (#832).
#[tokio::test]
async fn a_mixed_fleet_partitions_by_provider() {
    let mut s = settings(&["alpha", "beta", "gamma"]);
    let mut beta = s.resolved_repo("beta");
    beta.provider = ForgeProvider::Forgejo;
    s.resolved_repos.insert("beta".into(), beta);
    let gh = FakeGh::default().on("auth status", "");
    let fleet = forge::for_fleet(&gh, &s).unwrap();
    assert!(gh.calls().is_empty(), "{:?}", gh.calls());
    let refused = fleet.check_access().await.unwrap_err();
    assert!(
        matches!(&refused, Error::Auth(why) if why.contains("no forge read credential")),
        "{refused}"
    );
    assert_eq!(gh.calls().len(), 1, "{:?}", gh.calls());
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
        "../hgl-ai/src/cmd/tree.rs",
        "../forge/src/forge/tree_state.rs",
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

/// Acceptance (#920, slice 2d): no writer refuses a repository for being off the default
/// GitHub (each provider answers, with `cannot satisfy` where it must); the pin sync reads
/// only through the port; and the batch and train Git pushes take the provider's writer
/// credential, never the executor's directly.
#[test]
fn slice_2d_writers_dispatch_to_each_repositorys_provider() {
    let mut violations = Vec::new();
    let guarded = [
        "../forge/src/forge.rs",
        "src/batch.rs",
        "src/batch/github.rs",
        "src/pins.rs",
        "src/routing.rs",
        "src/routing/checks.rs",
        "src/train.rs",
        "src/land.rs",
    ];
    for file in guarded {
        for (n, line) in source(file).lines().enumerate() {
            if line.contains("require_default_profile") {
                violations.push(format!("{file}:{}: a default-profile guard", n + 1));
            }
            if file != "../forge/src/forge.rs" && line.contains("git_write_token()") {
                violations.push(format!("{file}:{}: the executor's push credential", n + 1));
            }
        }
    }
    for needle in [
        "exec::get(",
        "exec::get_pages(",
        "/contents/",
        "/compare/",
        "/pulls?",
        "\"repos/",
        "repos/{",
    ] {
        for (n, line) in source("src/pins.rs").lines().enumerate() {
            if !line.trim().starts_with("//") && line.contains(needle) {
                violations.push(format!("src/pins.rs:{}: `{needle}`", n + 1));
            }
        }
    }
    assert!(violations.is_empty(), "{}", violations.join("\n"));
}

/// r6 5868 item 5: a fleet the forge cannot serve stops the coordinator with `cannot
/// satisfy`, no request, and one controller alert across repeated runs (live JetStream).
/// Since #832 every provider has a fleet reader; the fleet here spans two GitHub owners.
#[cfg(feature = "integration-tests")]
#[tokio::test]
async fn an_unserved_fleet_alerts_the_controller_once() {
    let Some(hub) = crate::live_tests::hub() else {
        return;
    };
    let bus = crate::live_tests::bus(&hub).await;
    let mut s = settings(&["alpha", "unserved-830"]);
    let mut unserved = s.resolved_repo("unserved-830");
    unserved.owner = "someone-else".into();
    s.resolved_repos.insert("unserved-830".into(), unserved);
    let gh = FakeGh::default();
    let opts = crate::coord::CoordOpts {
        once: true,
        dry_run: false,
        interval: crate::coord::MIN_INTERVAL,
    };
    for _ in 0..2 {
        let refused = crate::coord::run(&gh, &s, Some(&bus), &opts, &mut Vec::new())
            .await
            .unwrap_err();
        assert!(matches!(refused, Error::Unsupported(_)), "{refused}");
    }
    assert!(gh.calls().is_empty(), "{:?}", gh.calls());
    let (notes, _) = bus
        .read_page(std::slice::from_ref(&s.controller), 1, 1000)
        .await
        .unwrap();
    let alerts = notes
        .iter()
        .filter(|n| n.note.body.contains("GitHub owners") && n.note.body.contains("unserved-830"))
        .count();
    assert_eq!(alerts, 1);
}

fn branch_page(number: u64, branch: &str) -> serde_json::Value {
    json!({"number": number, "merged_at": null, "body": "", "base": {"ref": "main"},
        "head": {"ref": branch, "sha": HEAD, "repo": {"full_name": "org-alpha/alpha"}}})
}

#[tokio::test]
async fn github_branch_pulls_read_every_page_or_none() {
    let first = format!(
        "HTTP/1.1 200 OK\r\nLink: <https://api.github.com/repositories/1/pulls?page=2>; rel=\"next\"\r\n\r\n{}",
        json!([branch_page(1, "other"), branch_page(2, "other")])
    );
    let gh = FakeGh::default()
        .on("pulls?page=2", &included(&json!([branch_page(3, "b")])))
        .on("state=open", &first);
    cases::branch_pulls_read_every_page(&GithubForge::new(&gh, "org-alpha")).await;
    let gh = FakeGh::default()
        .fail("pulls?page=2", "gh: Server Error (HTTP 502)")
        .on("state=open", &first);
    cases::branch_pulls_refuse_a_failed_page(&GithubForge::new(&gh, "org-alpha")).await;
}

fn commit_pull(number: u64, merged_at: Option<&str>) -> serde_json::Value {
    json!({"number": number, "state": "closed", "merged_at": merged_at,
        "head": {"ref": "b", "sha": HEAD, "repo": {"full_name": "org-alpha/alpha"}}})
}

#[tokio::test]
async fn github_merged_pulls_holding_read_every_page_or_none() {
    let first = format!(
        "HTTP/1.1 200 OK\r\nLink: <https://api.github.com/repositories/1/commits/{HEAD}/pulls?page=2>; rel=\"next\"\r\n\r\n{}",
        json!([commit_pull(9, None)])
    );
    let path = format!("repos/org-alpha/alpha/commits/{HEAD}/pulls?per_page=100");
    let second = json!([commit_pull(8, Some("2026-12-01T08:00:00Z"))]);
    let gh = FakeGh::default()
        .on("pulls?page=2", &included(&second))
        .on(&path, &first);
    cases::merged_pulls_holding_keep_the_merged(&GithubForge::new(&gh, "org-alpha")).await;
    assert!(gh.calls().iter().all(|c| !c.contains("commits/1111/")));
    let gh = FakeGh::default()
        .fail("pulls?page=2", "gh: Server Error (HTTP 502)")
        .on(&path, &first);
    cases::merged_pulls_holding_refuse_a_failed_page(&GithubForge::new(&gh, "org-alpha")).await;
}

#[tokio::test]
async fn github_open_pulls_list_every_open_pull() {
    let pull = |number: u64, draft: bool| {
        json!({"number": number, "state": "open", "draft": draft,
            "head": {"ref": "b", "sha": HEAD, "repo": {"full_name": "org-alpha/alpha"}}})
    };
    let gh = FakeGh::default().on(
        "pulls?state=open&per_page=100",
        &included(&json!([pull(3, false), pull(4, true)])),
    );
    cases::open_pulls_list_every_open_pull(&GithubForge::new(&gh, "org-alpha")).await;
}

#[tokio::test]
async fn github_pull_identity_and_account() {
    let gh = FakeGh::default()
        .on(
            "pulls/7",
            &json!({"number": 7, "state": "open", "merged": false, "merge_commit_sha": null,
                "mergeable": null, "mergeable_state": "unknown", "draft": false,
                "head": {"ref": "b", "sha": HEAD, "repo": {"full_name": "org-alpha/alpha"}},
                "base": {"ref": "main", "repo": {"full_name": "org-alpha/alpha"}},
                "user": {"login": "fleet"}})
            .to_string(),
        )
        .on("user", r#"{"login":"fleet"}"#);
    let forge = GithubForge::new(&gh, "org-alpha");
    cases::pull_identity_names_author_and_base(&forge).await;
    cases::writer_login_names_the_acting_login(&forge).await;
}

#[tokio::test]
async fn github_gitlink() {
    let at = |path: &str| format!("repos/org-alpha/alpha/contents/{path}?ref={HEAD}");
    let gh = FakeGh::default()
        .on(
            &at("lib/sub"),
            &json!({"type": "submodule", "sha": OTHER}).to_string(),
        )
        .on(
            &at("README"),
            &json!({"type": "file", "sha": MAIN}).to_string(),
        )
        .fail(&at("gone"), "gh: Not Found (HTTP 404)")
        .on(
            &at("bad"),
            &json!({"type": "submodule", "sha": ""}).to_string(),
        )
        .on(
            &at("deps/c%2B%2B"),
            &json!({"type": "submodule", "sha": MAIN}).to_string(),
        );
    cases::gitlink_reads_a_submodule_pin(&GithubForge::new(&gh, "org-alpha")).await;
    let gh = FakeGh::default();
    cases::gitlink_refuses_an_unsafe_query(&GithubForge::new(&gh, "org-alpha")).await;
    assert!(gh.calls().is_empty(), "{:?}", gh.calls());
}

/// A commit reply of `sha` larger than [`forge::CONFIG_COMMIT_MAX`].
pub(crate) fn oversize_commit(sha: &str) -> String {
    json!({"sha": sha, "parents": [], "message": "x".repeat(forge::CONFIG_COMMIT_MAX)}).to_string()
}

#[tokio::test]
async fn github_config_reads_keep_their_bounds() {
    let main = json!({"object": {"sha": MAIN}}).to_string();
    let gh = FakeGh::default()
        .on("repos/org-alpha/alpha/git/ref/heads/main", &main)
        .on(
            &format!("repos/org-alpha/alpha/git/commits/{HEAD}"),
            &json!({"sha": HEAD, "parents": [{"sha": MAIN}, {"sha": OTHER}]}).to_string(),
        )
        .on(
            &format!("repos/org-alpha/alpha/git/commits/{OTHER}"),
            &oversize_commit(OTHER),
        );
    cases::config_reads_are_bounded(&GithubForge::new(&gh, "org-alpha")).await;
    // The reference read keeps its 16 KiB bound, below the landing read's.
    let padded = json!({"object": {"sha": MAIN}, "pad": "x".repeat(forge::CONFIG_MAIN_MAX)});
    let gh = FakeGh::default().on(
        "repos/org-alpha/alpha/git/ref/heads/main",
        &padded.to_string(),
    );
    let forge = GithubForge::new(&gh, "org-alpha");
    let refused = forge.config_main_head("alpha").await;
    assert!(
        matches!(refused, Err(Error::ResponseTooLarge)),
        "{refused:?}"
    );
    assert_eq!(forge.landing_main_head("alpha").await.unwrap(), MAIN);
}

#[tokio::test]
async fn github_paths_at_lists_the_files_of_a_whole_tree_only() {
    let node =
        |path: &str, kind: &str| json!({"path": path, "mode": "1", "type": kind, "sha": OTHER});
    for truncated in [false, true] {
        let gh = FakeGh::default().on(
            &format!("repos/org-alpha/alpha/git/trees/{HEAD}?recursive=1"),
            &json!({"truncated": truncated, "tree": [node("a", "tree"), node("a/b.rs", "blob")]})
                .to_string(),
        );
        let forge = GithubForge::new(&gh, "org-alpha");
        let paths = forge.paths_at("alpha", HEAD).await;
        assert_eq!(paths.ok(), (!truncated).then(|| vec!["a/b.rs".to_owned()]));
        assert!(forge.paths_at("alpha", "main").await.is_err());
    }
}

#[tokio::test]
async fn github_file_at_and_moved_past() {
    use base64::{Engine, engine::general_purpose::STANDARD};
    let at = |path: &str| format!("repos/org-alpha/alpha/contents/{path}?ref={HEAD}");
    let gh = FakeGh::default()
        .on(
            &at("release.toml"),
            &json!({"type": "file", "encoding": "base64", "sha": OTHER,
                "content": STANDARD.encode("x = 1\n")})
            .to_string(),
        )
        .fail(&at("gone.toml"), "gh: Not Found (HTTP 404)")
        .on(
            &at("link"),
            &json!({"type": "symlink", "sha": OTHER, "target": "x"}).to_string(),
        )
        .on(
            &at("bad"),
            &json!({"type": "file", "encoding": "base64", "sha": OTHER, "content": "%%"})
                .to_string(),
        )
        .on(
            &format!("compare/{HEAD}...{MAIN}?per_page=1"),
            r#"{"status":"diverged"}"#,
        )
        .on(
            &format!("compare/{HEAD}...{OTHER}?per_page=1"),
            r#"{"status":"behind"}"#,
        );
    let forge = GithubForge::new(&gh, "org-alpha");
    cases::file_at_reads_a_file_or_none(&forge).await;
    cases::moved_past_says_whether_main_has_more(&forge).await;
    let gh = FakeGh::default();
    cases::file_at_refuses_an_unsafe_query(&GithubForge::new(&gh, "org-alpha")).await;
    assert!(gh.calls().is_empty(), "{:?}", gh.calls());
}

#[tokio::test]
async fn github_inline_comments() {
    let gh = FakeGh::default().on(
        "repos/org-alpha/alpha/pulls/7/comments?per_page=100",
        &json!([
            {"id": 1, "user": {"login": "bot"}, "created_at": "2026-01-01T00:00:00Z",
             "original_commit_id": HEAD, "original_line": 12, "path": "lib.rs"},
            {"id": 2, "user": {"login": "owner"}, "created_at": "2026-01-01T00:01:00Z",
             "in_reply_to_id": 1, "original_commit_id": HEAD, "original_line": 12,
             "path": "lib.rs"},
        ])
        .to_string(),
    );
    cases::inline_comments_name_the_opening_comment(&GithubForge::new(&gh, "org-alpha")).await;
}

#[tokio::test]
async fn github_checks_are_of_the_asked_head() {
    let checks = |run_sha: &str, status_sha: &str| {
        FakeGh::default()
            .on(
                "check-runs",
                &included(&json!({"total_count": 1, "check_runs": [{
                    "id": 1, "name": "ci", "head_sha": run_sha,
                    "status": "completed", "conclusion": "success"}]})),
            )
            .on(
                "/status",
                &included(&json!({"sha": status_sha, "total_count": 0, "statuses": []})),
            )
    };
    let (ok, run, status) = (checks(HEAD, HEAD), checks(OTHER, HEAD), checks(HEAD, OTHER));
    cases::checks_are_of_the_asked_head(
        &GithubForge::new(&ok, "org-alpha"),
        &GithubForge::new(&run, "org-alpha"),
        &GithubForge::new(&status, "org-alpha"),
    )
    .await;
    let unnamed_run = FakeGh::default()
        .on(
            "check-runs",
            &included(&json!({"total_count": 1, "check_runs": [{
                "id": 1, "name": "ci", "status": "completed", "conclusion": "success"}]})),
        )
        .on(
            "/status",
            &included(&json!({"sha": HEAD, "total_count": 0, "statuses": []})),
        );
    let unnamed_status = FakeGh::default()
        .on(
            "check-runs",
            &included(&json!({"total_count": 0, "check_runs": []})),
        )
        .on(
            "/status",
            &included(&json!({"total_count": 1, "statuses": [
                {"id": 2, "context": "docs", "state": "success"}]})),
        );
    cases::checks_must_name_their_commit(
        &GithubForge::new(&unnamed_run, "org-alpha"),
        &GithubForge::new(&unnamed_status, "org-alpha"),
    )
    .await;
}

fn fixture_fleet() -> crate::Settings {
    let mut s = settings(&["alpha", "beta", "gamma"]);
    s.review_bot = "chatgpt-codex-connector".into();
    s.note_authors = vec!["octo".into()];
    s
}

#[tokio::test]
async fn github_round_and_backlog_render_exactly() {
    use crate::testutil::fixture;
    let s = fixture_fleet();
    let gh = FakeGh::default()
        .on("query Backlog", &fixture("backlog-batch.json"))
        .on("graphql", &fixture("coord-batch.json"));
    let fleet = forge::for_fleet(&gh, &s).unwrap();
    cases::round_renders_exactly(&fleet, &s, "20260105T120000Z", &fixture("coord-batch.prs")).await;
    let now = crate::table::parse_time("2026-01-05T12:00:00Z").unwrap();
    cases::backlog_renders_exactly(&fleet, now, &fixture("backlog-batch.backlog")).await;
}

#[tokio::test]
async fn github_changes_are_complete_or_refused() {
    let s = settings(&["alpha"]);
    let from = crate::table::parse_time("2026-01-05T12:00:00Z").unwrap();
    let gh = FakeGh::default().on(
        "query Intake",
        &crate::testutil::empty_intake(1).to_string(),
    );
    cases::nothing_changed_is_a_complete_answer(&forge::for_fleet(&gh, &s).unwrap(), from).await;
    let mut stalled = crate::testutil::empty_intake(1);
    stalled["data"]["r0"]["items"]["pageInfo"] = json!({"hasNextPage": true, "endCursor": null});
    let gh = FakeGh::default().on("query Intake", &stalled.to_string());
    cases::changes_that_do_not_advance_are_refused(&forge::for_fleet(&gh, &s).unwrap(), from).await;
}

#[tokio::test]
async fn github_resume_time_and_access() {
    let s = settings(&["alpha"]);
    let gh = FakeGh::default().on(
        "rate_limit",
        r#"{"resources":{"graphql":{"reset":4102444800}}}"#,
    );
    let at = crate::table::parse_time("2100-01-01T00:00:00Z").unwrap();
    cases::read_resume_at_reports_the_reset(&forge::for_fleet(&gh, &s).unwrap(), at).await;
    let allowed = FakeGh::default().on("auth status", "");
    let denied = FakeGh::default().fail("auth status", "You are not logged into any GitHub hosts.");
    cases::access_is_checked(
        &forge::for_fleet(&allowed, &s).unwrap(),
        &forge::for_fleet(&denied, &s).unwrap(),
    )
    .await;
}

/// r6 5868 item 2: the fleet's reads and access check run as the subset's resolved role
/// credential; repositories under different credentials do not share one batch.
#[tokio::test]
async fn fleet_reads_run_as_the_resolved_principal() {
    let dir = tempfile::tempdir().unwrap();
    let token = dir.path().join("coord.token");
    std::fs::write(&token, "coordinator-token\n").unwrap();
    {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(&token, std::fs::Permissions::from_mode(0o600)).unwrap();
    }
    let credential = forge::RoleCredential {
        role: None,
        token_file: Some(token),
        landing_token_file: None,
    };
    let mut s = settings(&["alpha"]);
    s.repo_credentials
        .insert("alpha".into(), credential.clone());
    let gh = FakeGh::default().on("auth status", "").on(
        "query Intake",
        &crate::testutil::empty_intake(1).to_string(),
    );
    let fleet = forge::for_fleet(&gh, &s).unwrap();
    fleet.check_access().await.unwrap();
    fleet
        .changed_since(crate::table::parse_time("2026-01-05T12:00:00Z").unwrap())
        .await
        .unwrap();
    let tokens = gh.recorded_tokens();
    assert_eq!(tokens.len(), 2);
    assert!(
        tokens
            .iter()
            .all(|(_, t)| t.as_deref() == Some("coordinator-token")),
        "{tokens:?}"
    );
    let mut mixed = settings(&["alpha", "beta"]);
    mixed.repo_credentials.insert("alpha".into(), credential);
    assert!(matches!(
        forge::for_fleet(&gh, &mixed).err(),
        Some(Error::Unsupported(_))
    ));
}

/// r6 5868 item 6: a branch PR of unknown base keeps the batch from reporting no draft.
#[tokio::test]
async fn branch_pulls_report_an_unknown_base_as_unknown() {
    let mut pull = branch_page(5, "b");
    pull.as_object_mut().unwrap().remove("base");
    let gh = FakeGh::default().on("state=all", &included(&json!([pull])));
    let found = GithubForge::new(&gh, "org-alpha")
        .branch_pulls("alpha", "b", BranchPulls::Any)
        .await
        .unwrap();
    assert_eq!(found.len(), 1);
    assert_eq!(found[0].base, None);
}

/// r6 5868 item 3: a round with an unreadable or repeated PR is not complete; the train read
/// refuses either, and a page without its page information or one that stops early.
#[tokio::test]
async fn incomplete_pull_evidence_is_never_complete() {
    let s = settings(&["alpha"]);
    let mut headless = pr_node(2, OTHER, &[]);
    headless.as_object_mut().unwrap().remove("headRefOid");
    for (nodes, total) in [
        (json!([pr_node(1, HEAD, &[]), headless.clone()]), 2),
        (json!([pr_node(1, HEAD, &[]), pr_node(1, HEAD, &[])]), 2),
        (json!([pr_node(1, HEAD, &[])]), 2),
    ] {
        let gh = FakeGh::default().on(
            "query CoordinatorScan",
            &json!({"data": {
                "rateLimit": {"cost": 1, "remaining": 4000},
                "r0": {"main": {"target": {"oid": MAIN}}, "pullRequests": {
                    "totalCount": total, "pageInfo": {"hasNextPage": false}, "nodes": nodes}},
            }})
            .to_string(),
        );
        let round = forge::for_fleet(&gh, &s)
            .unwrap()
            .open_pull_requests()
            .await
            .unwrap();
        assert!(!round.repo("alpha").unwrap().complete, "{nodes}");
    }
    let train = |connection: serde_json::Value| {
        FakeGh::default().on(
            "query TrainReady",
            &json!({"data": {"rateLimit": {"remaining": 4000}, "r0": {"pullRequests": connection}}})
                .to_string(),
        )
    };
    let complete = json!({"hasNextPage": false});
    for connection in [
        json!({"pageInfo": complete, "nodes": [pr_node(1, HEAD, &[]), headless]}),
        json!({"pageInfo": complete, "nodes": [pr_node(1, HEAD, &[]), pr_node(1, HEAD, &[])]}),
        json!({"nodes": [pr_node(1, HEAD, &[])]}),
    ] {
        let gh = train(connection.clone());
        cases::open_pull_evidence_refuses_a_partial_list(&GithubForge::new(&gh, "org-alpha")).await;
    }
}

/// r6 5868 item 3: a queue page that promises more without a cursor, or a later page without
/// its repository, refuses the backlog.
#[tokio::test]
async fn an_incomplete_queue_refuses_the_backlog() {
    use crate::testutil::json as fixture_json;
    let s = fixture_fleet();
    let now = crate::table::parse_time("2026-01-05T12:00:00Z").unwrap();
    let mut no_cursor = fixture_json("backlog-batch.json");
    no_cursor["data"]["r0"]["legacyReady"]["pageInfo"] = json!({"hasNextPage": true});
    let gh = FakeGh::default().on("query Backlog", &no_cursor.to_string());
    assert!(
        forge::for_fleet(&gh, &s)
            .unwrap()
            .backlog(now)
            .await
            .is_err()
    );
    let mut more = fixture_json("backlog-batch.json");
    more["data"]["r0"]["legacyReady"]["pageInfo"] =
        json!({"hasNextPage": true, "endCursor": "Y3Vyc29y"});
    let gh = FakeGh::default()
        .on(
            "query=query Page",
            r#"{"data":{"rateLimit":{"cost":1,"remaining":4900},"repository":null}}"#,
        )
        .on("query Backlog", &more.to_string());
    assert!(
        forge::for_fleet(&gh, &s)
            .unwrap()
            .backlog(now)
            .await
            .is_err()
    );
    // r6 5984: a first page without its connection, its issues or its continuation flag.
    for strip in ["nodes", "pageInfo", ""] {
        let mut partial = fixture_json("backlog-batch.json");
        let queue = partial.pointer_mut("/data/r0").unwrap();
        if strip.is_empty() {
            queue.as_object_mut().unwrap().remove("legacyReady");
        } else {
            queue["legacyReady"].as_object_mut().unwrap().remove(strip);
        }
        let gh = FakeGh::default().on("query Backlog", &partial.to_string());
        assert!(
            forge::for_fleet(&gh, &s)
                .unwrap()
                .backlog(now)
                .await
                .is_err(),
            "{strip}"
        );
    }
}

#[tokio::test]
async fn github_changes_follow_the_configured_order() {
    let s = settings(&["zulu", "alpha"]);
    let at = "2026-01-05T12:30:00Z";
    let node = |number: u64| {
        json!({"id": format!("I_{number}"), "number": number, "title": "t",
            "createdAt": at, "updatedAt": at, "author": {"login": "someone"},
            "assignees": {"totalCount": 0}, "labels": {"nodes": []},
            "timelineItems": {"nodes": []}})
    };
    let mut changes = crate::testutil::empty_intake(2);
    // r0, r1: zulu's issues and PRs; r2, r3: alpha's.
    changes["data"]["r0"]["items"]["nodes"] = json!([node(9)]);
    changes["data"]["r2"]["items"]["nodes"] = json!([node(3), node(1)]);
    let gh = FakeGh::default().on("query Intake", &changes.to_string());
    let from = crate::table::parse_time("2026-01-05T12:00:00Z").unwrap();
    cases::changes_follow_the_configured_order(
        &forge::for_fleet(&gh, &s).unwrap(),
        from,
        &[("zulu", 9), ("alpha", 1), ("alpha", 3)],
    )
    .await;
}

/// r6 5984 finding 4: a malformed open row and a pull request read for another number are
/// refused, not skipped or accepted.
#[tokio::test]
async fn github_reads_refuse_malformed_rows_and_other_numbers() {
    let row = |number: u64, sha: Option<&str>| {
        let mut pr = json!({"number": number, "state": "open", "draft": false,
            "head": {"ref": "b", "repo": {"full_name": "org-alpha/alpha"}}});
        if let Some(sha) = sha {
            pr["head"]["sha"] = json!(sha);
        }
        pr
    };
    let gh = FakeGh::default().on(
        "pulls?state=open&per_page=100",
        &included(&json!([row(3, Some(HEAD)), row(4, None)])),
    );
    cases::open_pulls_refuse_a_row_without_identity(&GithubForge::new(&gh, "org-alpha")).await;
    let gh = FakeGh::default().on(
        "pulls/7",
        &json!({"number": 8, "state": "open", "merged": false, "merge_commit_sha": null,
            "mergeable": null, "mergeable_state": "unknown", "draft": false,
            "head": {"ref": "b", "sha": HEAD, "repo": {"full_name": "org-alpha/alpha"}},
            "base": {"ref": "main", "repo": {"full_name": "org-alpha/alpha"}},
            "user": {"login": "fleet"}})
        .to_string(),
    );
    cases::pull_identity_refuses_another_number(&GithubForge::new(&gh, "org-alpha")).await;
}
