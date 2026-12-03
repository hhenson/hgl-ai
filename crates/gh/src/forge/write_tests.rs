//! The GitHub provider against the write half's conformance cases (`write/conformance.rs`),
//! over the scripted executor, plus the requests this provider makes (its own business, so
//! stated here and not in the cases) and the boundary tests of the moved writers.

use std::path::Path;

use serde_json::{Value, json};

use super::conformance::{
    self, BRANCH, BRANCH_HEAD, CHECK, Fact, HEAD, Harness, KEY, MAIN, MERGE_BRANCH, NUMBER, OTHER,
    REPO, Run, sha,
};
use super::{BranchMerge, Forge as _, ForgeWrite, GitlinkCommit};
use crate::exec::fake::FakeGh;
use crate::forge::github::GithubForge;
use crate::guard::Guard;
use crate::testutil::fixture;

pub(crate) const OWNER: &str = "hhenson";

fn pr(head: &str) -> String {
    let mut v: Value = serde_json::from_str(&fixture("pr-open.json")).unwrap();
    v["head"]["sha"] = json!(head);
    v.to_string()
}

fn threads(resolved: bool, comments: &[u64]) -> String {
    let nodes: Vec<Value> = comments
        .iter()
        .map(|id| {
            json!({
                "id": format!("T{id}"),
                "isResolved": resolved,
                "comments": {"nodes": [{"url": format!("https://github.com/{OWNER}/{REPO}/pull/{NUMBER}#discussion_r{id}")}]},
            })
        })
        .collect();
    json!({"data": {"repository": {"pullRequest": {"reviewThreads": {
        "pageInfo": {"hasNextPage": false, "endCursor": null},
        "nodes": nodes,
    }}}}})
    .to_string()
}

/// What the branch holds before a publication, as the scripted forge answers.
fn branch(gh: FakeGh, held: Option<(&str, &str, &str)>, made: &str, fast_forward: bool) -> FakeGh {
    let w = format!("{OWNER}/{REPO}");
    let gh = gh
        .on(
            &format!("{w}/git/commits/{MAIN}"),
            &json!({"tree": {"sha": sha('b')}}).to_string(),
        )
        .on(
            &format!("-X POST repos/{w}/git/trees"),
            &json!({"sha": sha('d')}).to_string(),
        )
        .on(
            &format!("-X POST repos/{w}/git/commits"),
            &json!({"sha": made}).to_string(),
        )
        .on(&format!("-X POST repos/{w}/git/refs"), "{}");
    let gh = if fast_forward {
        gh.on("-X PATCH", "{}")
    } else {
        gh.fail("-X PATCH", "gh: Update is not a fast forward (HTTP 422)")
    };
    match held {
        None => gh.fail("git/ref/heads/", "gh: Not Found (HTTP 404)"),
        Some((tip, parent, tree)) => gh
            .on(
                "git/ref/heads/",
                &json!({"object": {"sha": tip}}).to_string(),
            )
            .on(
                &format!("{w}/git/commits/{tip}"),
                &json!({"parents": [{"sha": parent}], "tree": {"sha": tree}}).to_string(),
            ),
    }
}

fn merging(gh: FakeGh, branch_head: &str, answer: Result<Value, &str>) -> FakeGh {
    let w = format!("{OWNER}/{REPO}");
    let gh = gh.on(
        &format!("git/ref/heads/{MERGE_BRANCH}"),
        &json!({"object": {"sha": branch_head}}).to_string(),
    );
    match answer {
        Ok(v) => gh.on(&format!("-X POST repos/{w}/merges"), &v.to_string()),
        Err(stderr) => gh.fail(&format!("-X POST repos/{w}/merges"), stderr),
    }
}

fn marked(number: u64, pull: bool) -> Value {
    let mut item =
        json!({"number": number, "body": format!("text\n\n<!-- hgl-ai-key:{KEY} -->\n")});
    if pull {
        item["pull_request"] = json!({});
    }
    item
}

fn checks(runs: Value, statuses: Value) -> FakeGh {
    let count = |v: &Value| v.as_array().map_or(0, Vec::len);
    FakeGh::default()
        .on(
            &format!("commits/{HEAD}/check-runs"),
            &json!({"total_count": count(&runs), "check_runs": runs}).to_string(),
        )
        .on(
            &format!("commits/{HEAD}/status"),
            &json!({"total_count": count(&statuses), "statuses": statuses}).to_string(),
        )
        .on("check-runs/77/rerequest", "{}")
}

/// The scripted forge a fact stands for.
pub(crate) fn scripted(fact: &Fact) -> FakeGh {
    let w = format!("{OWNER}/{REPO}");
    let gh = FakeGh::default();
    let thread_gh = |gh: FakeGh, resolved: bool, ids: &[u64], head: &str| {
        gh.on(
            "/replies",
            &json!({"created_at": "2026-12-03T10:00:00Z"}).to_string(),
        )
        .on(
            "ResolveThread",
            &json!({"data": {"resolveReviewThread": {"thread": {"id": "T55", "isResolved": true}}}})
                .to_string(),
        )
        .on("ThreadIds", &threads(resolved, ids))
        .on(&format!("{w}/pulls/{NUMBER}"), &pr(head))
    };
    let review = |commit: &str| {
        json!({"id": 900, "user": {"login": OWNER}, "state": "APPROVED", "commit_id": commit, "body": "x"})
            .to_string()
    };
    match fact {
        Fact::CommentAccepted(time) => gh.on(
            "-X POST",
            &time.map_or("{}".to_string(), |t| json!({"created_at": t}).to_string()),
        ),
        Fact::CommentRefused => gh.fail("-X POST", "gh: Forbidden (HTTP 403)"),
        Fact::CommentFails => gh.fail("-X POST", "gh: Server Error (HTTP 502)"),
        Fact::LabelsAccepted => gh
            .on("-X POST", "[]")
            .on("-X DELETE", "")
            .on("-X PATCH", "{}"),
        Fact::RepoLabels(names) => gh.on(
            "/labels?per_page=100",
            &Value::Array(names.iter().map(|n| json!({"name": n})).collect()).to_string(),
        ),
        Fact::RepoLabelsMalformed => gh.on("/labels?per_page=100", r#"[{"name":"A"},{"id":2}]"#),
        Fact::PullOpened { number, head } => gh
            .on(
                "-X POST",
                &json!({"number": number, "head": {"sha": head, "ref": BRANCH}}).to_string(),
            )
            .on("-X PATCH", "{}"),
        Fact::PullOpenedWithoutNumber => gh.on(
            "-X POST",
            &json!({"head": {"sha": sha('c'), "ref": BRANCH}}).to_string(),
        ),
        Fact::PullOpenedWithoutHead => gh.on("-X POST", r#"{"number":3}"#),
        Fact::BranchNew { made } => branch(gh, None, made, true),
        Fact::BranchHoldsWanted { tip } => {
            branch(gh, Some((tip, MAIN, &sha('d'))), &sha('e'), true)
        }
        Fact::BranchBehind { made } => {
            branch(gh, Some((&sha('9'), &sha('8'), &sha('c'))), made, true)
        }
        Fact::BranchCannotFastForward { made } => {
            branch(gh, Some((&sha('9'), &sha('8'), &sha('c'))), made, false)
        }
        Fact::BranchMadeNoCommitId => branch(gh, None, "", true),
        Fact::MergeClean { commit } => merging(
            gh,
            BRANCH_HEAD,
            Ok(json!({"sha": commit, "parents": [{"sha": BRANCH_HEAD}, {"sha": sha('9')}]})),
        ),
        Fact::MergeRefused => merging(gh, BRANCH_HEAD, Err("gh: Conflict (HTTP 409)")),
        Fact::MergeDestinationMoved => merging(gh, OTHER, Ok(json!({}))),
        Fact::MergeLandedOnAnotherHead { commit } => merging(
            gh,
            BRANCH_HEAD,
            Ok(json!({"sha": commit, "parents": [{"sha": OTHER}, {"sha": sha('9')}]})),
        ),
        Fact::MergeAnsweredWithoutCommit => merging(gh, BRANCH_HEAD, Ok(json!({"parents": []}))),
        Fact::ThreadOpen => thread_gh(gh, false, &[55], HEAD),
        Fact::ThreadResolved => thread_gh(gh, true, &[55], HEAD),
        Fact::ThreadMissing => thread_gh(gh, false, &[], HEAD),
        Fact::PullHoldsAnotherHead => thread_gh(gh, false, &[55], OTHER).on(
            &format!("-X POST repos/{w}/pulls/{NUMBER}/reviews"),
            &review(OTHER),
        ),
        Fact::ReviewRecorded => gh
            .on(
                &format!("-X POST repos/{w}/pulls/{NUMBER}/reviews"),
                &review(HEAD),
            )
            .on(&format!("{w}/pulls/{NUMBER}"), &pr(HEAD)),
        Fact::ReviewRecordedElsewhere => gh
            .on(
                &format!("-X POST repos/{w}/pulls/{NUMBER}/reviews"),
                &review(OTHER),
            )
            .on(&format!("{w}/pulls/{NUMBER}"), &pr(HEAD)),
        Fact::IssueNew { number } => gh
            .on("issues?state=all", &json!([marked(3, true)]).to_string())
            .on(
                &format!("-X POST repos/{w}/issues"),
                &json!({"number": number}).to_string(),
            ),
        Fact::IssueEarlier { number } => gh.on(
            "issues?state=all",
            &json!([marked(*number, false)]).to_string(),
        ),
        Fact::IssueAnsweredWithoutNumber => gh
            .on("issues?state=all", "[]")
            .on(&format!("-X POST repos/{w}/issues"), "{}"),
        Fact::CheckFinished => checks(
            json!([{"id": 77, "name": CHECK, "status": "completed", "conclusion": "failure"}]),
            json!([]),
        ),
        Fact::CheckRunning => checks(
            json!([{"id": 77, "name": CHECK, "status": "in_progress", "conclusion": null}]),
            json!([]),
        ),
        Fact::CheckIsStatus => checks(
            json!([]),
            json!([{"id": 5, "state": "success", "context": CHECK}]),
        ),
        Fact::CheckMissing => checks(json!([]), json!([])),
    }
}

pub(crate) struct GithubRun {
    pub gh: FakeGh,
}

impl GithubRun {
    fn count(&self, matches: impl Fn(&str) -> bool) -> usize {
        self.gh.calls().iter().filter(|c| matches(c)).count()
    }
}

impl Run for GithubRun {
    type F<'a> = GithubForge<'a, FakeGh>;

    fn forge(&self) -> Self::F<'_> {
        GithubForge::new(&self.gh, OWNER)
    }

    fn writes(&self) -> usize {
        self.count(|c| {
            ["-X POST", "-X PATCH", "-X PUT", "-X DELETE"]
                .iter()
                .any(|m| c.contains(m))
        })
    }

    fn branch_moves(&self) -> usize {
        self.count(|c| c.contains("git/refs") && (c.contains("-X POST") || c.contains("-X PATCH")))
    }

    fn thread(&self) -> String {
        format!("https://github.com/{OWNER}/{REPO}/pull/{NUMBER}#discussion_r55")
    }

    fn foreign_thread(&self) -> String {
        format!("https://github.com/{OWNER}/{REPO}/pull/8#discussion_r55")
    }
}

pub(crate) struct Github;

impl Harness for Github {
    type R = GithubRun;
    fn run(&self, fact: Fact) -> GithubRun {
        GithubRun {
            gh: scripted(&fact),
        }
    }
}

/// The cases a second provider runs unchanged.
#[tokio::test]
async fn the_github_provider_meets_the_write_conformance_cases() {
    conformance::all(&Github).await;
}

fn none() -> Guard<'static> {
    Guard::new(None, None)
}

fn sent(gh: &FakeGh) -> Vec<(String, Value)> {
    gh.inputs
        .lock()
        .unwrap()
        .iter()
        .map(|(call, body)| (call.clone(), serde_json::from_str(body).unwrap()))
        .collect()
}

fn pin_commit() -> GitlinkCommit {
    GitlinkCommit {
        branch: BRANCH.into(),
        main: MAIN.into(),
        message: "Pin the compiler".into(),
        gitlinks: vec![
            super::Gitlink {
                path: "hgl-compiler".into(),
                commit: sha('c'),
            },
            super::Gitlink {
                path: "hgl_spec".into(),
                commit: sha('5'),
            },
        ],
    }
}

// ---- the requests this provider makes

#[tokio::test]
async fn comments_travel_as_data_on_standard_input() {
    let run = Github.run(Fact::CommentAccepted(Some("2026-12-03T10:00:00Z")));
    let body = "line one\nline \"two\" `x`";
    run.forge().post_comment(REPO, NUMBER, body).await.unwrap();
    let gh = &run.gh;
    let sent = sent(gh);
    assert!(
        sent[0]
            .0
            .contains(&format!("repos/{OWNER}/{REPO}/issues/{NUMBER}/comments"))
    );
    assert_eq!(sent[0].1, json!({"body": body}));
    assert!(gh.calls().iter().all(|c| !c.contains("line one")));
}

#[tokio::test]
async fn labels_pull_requests_and_renames_go_where_the_provider_puts_them() {
    let run = Github.run(Fact::LabelsAccepted);
    let forge = run.forge();
    forge.add_label(REPO, 7, "tier-2").await.unwrap();
    forge.remove_label(REPO, 7, "tier-1").await.unwrap();
    forge.rename_label(REPO, "codex", "Up next").await.unwrap();
    let calls = run.gh.calls();
    assert!(calls[0].contains(&format!("-X POST repos/{OWNER}/{REPO}/issues/7/labels")));
    assert_eq!(sent(&run.gh)[0].1, json!({"labels": ["tier-2"]}));
    assert!(calls[1].contains(&format!(
        "-X DELETE repos/{OWNER}/{REPO}/issues/7/labels/tier-1"
    )));
    assert!(calls[2].contains(&format!("-X PATCH repos/{OWNER}/{REPO}/labels/codex")));
    assert!(calls[2].ends_with("-f new_name=Up next"));
}

#[tokio::test]
async fn a_draft_is_only_marked_when_asked_and_the_branch_must_be_the_one_opened() {
    for draft in [false, true] {
        let run = Github.run(Fact::PullOpened {
            number: 42,
            head: sha('c'),
        });
        let mut request = super::NewPullRequest {
            title: "Pin".into(),
            body: "body".into(),
            branch: BRANCH.into(),
            base: "main".into(),
            draft,
        };
        run.forge().open_pull_request(REPO, &request).await.unwrap();
        let sent = &sent(&run.gh)[0];
        assert_eq!(sent.1["head"], BRANCH);
        assert_eq!(sent.1.get("draft"), draft.then_some(&json!(true)));
        // The forge opened it for another branch than asked.
        request.branch = "codex/other".into();
        assert!(run.forge().open_pull_request(REPO, &request).await.is_err());
    }
}

#[tokio::test]
async fn a_new_branch_gets_one_commit_on_main_that_sets_only_the_gitlinks() {
    let run = Github.run(Fact::BranchNew { made: sha('e') });
    run.forge()
        .publish_gitlink_commit(REPO, &pin_commit(), &none())
        .await
        .unwrap();
    let sent = sent(&run.gh);
    let by = |needle: &str| {
        sent.iter()
            .find(|(c, _)| c.contains(needle))
            .unwrap()
            .1
            .clone()
    };
    let tree = by("git/trees");
    assert_eq!(tree["base_tree"], sha('b'));
    assert_eq!(
        tree["tree"][1],
        json!({"path": "hgl_spec", "mode": "160000", "type": "commit", "sha": sha('5')})
    );
    assert_eq!(
        by("git/commits"),
        json!({"message": "Pin the compiler", "tree": sha('d'), "parents": [MAIN]})
    );
    assert_eq!(
        by("git/refs"),
        json!({"ref": format!("refs/heads/{BRANCH}"), "sha": sha('e')})
    );
}

#[tokio::test]
async fn a_branch_left_behind_is_moved_as_a_fast_forward_never_forced() {
    let run = Github.run(Fact::BranchBehind { made: sha('e') });
    run.forge()
        .publish_gitlink_commit(REPO, &pin_commit(), &none())
        .await
        .unwrap();
    let patch = sent(&run.gh)
        .into_iter()
        .find(|(c, _)| c.contains("-X PATCH") && c.contains("git/refs/heads/"))
        .expect("the branch is moved, not made again");
    assert_eq!(patch.1, json!({"sha": sha('e'), "force": false}));
    assert!(
        !run.gh
            .calls()
            .iter()
            .any(|c| c.contains("-X POST") && c.contains("git/refs"))
    );
}

/// r5's F7 at b8b0ef2b on #257: a branch an earlier attempt made is reused only when its tip
/// is the commit a sync would make: one commit on `main`, only the gitlinks changed.
#[tokio::test]
async fn a_branch_made_earlier_is_reused_only_when_it_is_the_commit_wanted() {
    let tip = sha('f');
    for (parents, tree, reused) in [
        (json!([{"sha": MAIN}]), sha('d'), true),
        (json!([{"sha": MAIN}]), sha('9'), false),
        (json!([{"sha": sha('8')}]), sha('d'), false),
        (json!([{"sha": MAIN}, {"sha": sha('8')}]), sha('d'), false),
    ] {
        let w = format!("{OWNER}/{REPO}");
        let gh = branch(FakeGh::default(), None, &sha('e'), true);
        gh.rules
            .lock()
            .unwrap()
            .retain(|r| !r.0.contains("git/ref/heads/"));
        let gh = gh
            .on(
                "git/ref/heads/",
                &json!({"object": {"sha": tip}}).to_string(),
            )
            .on(
                &format!("{w}/git/commits/{tip}"),
                &json!({"parents": parents, "tree": {"sha": tree}}).to_string(),
            );
        let published = GithubForge::new(&gh, OWNER)
            .publish_gitlink_commit(REPO, &pin_commit(), &none())
            .await
            .unwrap();
        assert_eq!(published.reused, reused);
        assert_eq!(published.head, if reused { tip.clone() } else { sha('e') });
    }
}

#[tokio::test]
async fn a_failure_reading_the_branch_stops_the_publication_before_any_ref_write() {
    let gh = branch(FakeGh::default(), None, &sha('e'), true);
    gh.rules
        .lock()
        .unwrap()
        .retain(|r| !r.0.contains("git/ref/heads/"));
    let gh = gh.fail("git/ref/heads/", "gh: Server Error (HTTP 502)");
    assert!(
        GithubForge::new(&gh, OWNER)
            .publish_gitlink_commit(REPO, &pin_commit(), &none())
            .await
            .is_err()
    );
    assert!(
        !gh.calls()
            .iter()
            .any(|c| c.contains("-X POST") && c.contains("git/refs")),
        "{:?}",
        gh.calls()
    );
}

#[tokio::test]
async fn a_merge_names_both_ends_and_a_rate_limit_is_not_a_refusal() {
    let run = Github.run(Fact::MergeClean { commit: sha('e') });
    run.forge()
        .merge_into_branch(
            REPO,
            &BranchMerge {
                branch: MERGE_BRANCH.into(),
                expected_head: BRANCH_HEAD.into(),
                commit: sha('9'),
                message: "Train merge".into(),
            },
            &none(),
        )
        .await
        .unwrap();
    assert_eq!(
        sent(&run.gh)[0].1,
        json!({"base": MERGE_BRANCH, "head": sha('9'), "commit_message": "Train merge"})
    );
    let gh = merging(
        FakeGh::default(),
        BRANCH_HEAD,
        Err("gh: API rate limit exceeded (HTTP 403)"),
    );
    let e = GithubForge::new(&gh, OWNER)
        .merge_into_branch(
            REPO,
            &BranchMerge {
                branch: MERGE_BRANCH.into(),
                expected_head: BRANCH_HEAD.into(),
                commit: sha('9'),
                message: "m".into(),
            },
            &none(),
        )
        .await
        .unwrap_err();
    assert!(matches!(e, crate::Error::RateLimited(_)), "{e}");
}

#[tokio::test]
async fn a_review_is_recorded_at_the_head_and_a_thread_is_resolved_by_its_node() {
    let run = Github.run(Fact::ReviewRecorded);
    run.forge()
        .submit_review(
            REPO,
            NUMBER,
            HEAD,
            super::ReviewVerdict::RequestChanges,
            "no",
            &none(),
        )
        .await
        .unwrap();
    let review = sent(&run.gh).pop().unwrap();
    assert!(review.0.contains(&format!("pulls/{NUMBER}/reviews")));
    assert_eq!(
        review.1,
        json!({"commit_id": HEAD, "event": "REQUEST_CHANGES", "body": "no"})
    );

    let run = Github.run(Fact::ThreadOpen);
    run.forge()
        .resolve_review_thread(REPO, NUMBER, HEAD, &run.thread(), &none())
        .await
        .unwrap();
    let mutation = run
        .gh
        .calls()
        .into_iter()
        .find(|c| c.contains("ResolveThread"))
        .expect("the mutation");
    assert!(mutation.contains("-X POST"), "{mutation}");
    assert!(mutation.ends_with("-f threadId=T55"), "{mutation}");
    assert!(
        run.gh
            .calls()
            .iter()
            .all(|c| !c.contains("mutation") || c.contains("-X POST")),
        "a mutation is never sent as a read"
    );
}

#[tokio::test]
async fn an_issue_carries_its_key_and_is_found_again_by_it() {
    let run = Github.run(Fact::IssueNew { number: 9 });
    run.forge()
        .create_issue(
            REPO,
            &super::NewIssue {
                key: KEY.into(),
                first_attempt: chrono::Utc::now(),
                title: "t".into(),
                body: "b".into(),
                labels: vec![],
            },
            &none(),
        )
        .await
        .unwrap();
    let made = sent(&run.gh).pop().unwrap();
    assert!(
        made.1["body"]
            .as_str()
            .unwrap()
            .contains(&format!("<!-- hgl-ai-key:{KEY} -->"))
    );
}

// ---- the boundary

/// Production source of `rel` (relative to the crate), without its `#[cfg(test)]` module.
fn production(rel: &str) -> String {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join(rel);
    let src = std::fs::read_to_string(&path)
        .unwrap_or_else(|e| panic!("reading {}: {e}", path.display()));
    let cut = ["#[cfg(test)]\nmod tests", "#[cfg(test)]\nmod "]
        .iter()
        .filter_map(|m| src.find(m))
        .min()
        .unwrap_or(src.len());
    src[..cut].to_owned()
}

/// Acceptance (#831): no moved writer builds a write request outside the provider. Release,
/// `bump` and `tap` stay inside the GitHub provider's remit (FORGE-12) and are not listed.
#[test]
fn moved_writers_build_no_write_requests_outside_the_provider() {
    let moved = [
        "src/bot_request.rs",
        "src/labels.rs",
        "src/pins.rs",
        "src/tier.rs",
        "src/verdict.rs",
        "src/batch/github.rs",
        "src/routing.rs",
        "src/routing/checks.rs",
        "src/train.rs",
    ];
    let forbidden = [
        "exec::write(",
        "exec::write_json(",
        "exec::send_json(",
        "gh_write(",
        "gh_write_json(",
        "\"POST\"",
        "\"PATCH\"",
        "\"PUT\"",
        "\"DELETE\"",
        "/git/refs",
        "/git/trees",
        "/merges",
        "-X POST",
    ];
    let mut violations = Vec::new();
    for file in moved {
        for (n, line) in production(file).lines().enumerate() {
            if line.trim_start().starts_with("//") {
                continue;
            }
            for needle in forbidden {
                if line.contains(needle) {
                    violations.push(format!("{file}:{}: `{needle}`", n + 1));
                }
            }
        }
    }
    assert!(violations.is_empty(), "{violations:#?}");
}

/// The write half names no transport, node id or capability flag (FORGE-2).
#[test]
fn the_write_port_carries_no_provider_notions() {
    let src = production("src/forge/write.rs");
    for needle in [
        "graphql", "GraphQL", "node_id", "REST", "gh api", "-X ", "Value", "flag", "capab",
        "repos/",
    ] {
        let hits: Vec<_> = src
            .lines()
            .filter(|l| !l.trim_start().starts_with("//") && l.contains(needle))
            .collect();
        assert!(hits.is_empty(), "`{needle}` in the write port: {hits:?}");
    }
}
