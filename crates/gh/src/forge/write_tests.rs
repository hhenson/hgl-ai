//! The GitHub provider against the write half's conformance cases (`write/conformance.rs`),
//! over the scripted executor, plus the requests this provider makes (its own business, so
//! stated here and not in the cases) and the boundary tests of the moved writers.

use std::path::Path;

use serde_json::{Value, json};

use super::conformance::{
    self, BRANCH, BRANCH_HEAD, CHECK, Fact, HEAD, Harness, KEY, MAIN, MERGE_BRANCH, NUMBER, OTHER,
    REPO, Run, sha,
};
use super::{BranchMerge, Fence, Forge as _, ForgeWrite, GitlinkCommit, ReviewVerdict};
use crate::exec::fake::FakeGh;
use crate::forge::github::GithubForge;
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

/// The login the scripted forge reports for the writer's own credential.
const WRITER: &str = "hgl-bot";

/// A merge: the branch is read, a temporary branch is made at the expected head, the merge
/// is made on it, the destination is moved to the result (or refused as no fast-forward when
/// `moves` is false) and the temporary branch is removed.
fn merging(gh: FakeGh, branch_head: &str, answer: Result<Value, &str>, moves: bool) -> FakeGh {
    let w = format!("{OWNER}/{REPO}");
    let gh = gh
        .on(
            &format!("git/ref/heads/{MERGE_BRANCH}"),
            &json!({"object": {"sha": branch_head}}).to_string(),
        )
        .on(&format!("-X POST repos/{w}/git/refs"), "{}")
        .on("-X DELETE", "");
    let gh = if moves {
        gh.on("-X PATCH", "{}")
    } else {
        gh.fail("-X PATCH", "gh: Update is not a fast forward (HTTP 422)")
    };
    match answer {
        Ok(v) => gh.on(&format!("-X POST repos/{w}/merges"), &v.to_string()),
        Err(stderr) => gh.fail(&format!("-X POST repos/{w}/merges"), stderr),
    }
}

/// An issue carrying the operation's marker, made by `author`; the marker is on a line of its
/// own unless `quoted`.
fn marked(number: u64, pull: bool, author: &str, quoted: bool) -> Value {
    let body = if quoted {
        format!("see <!-- hgl-ai-key:{KEY} --> in the text")
    } else {
        format!("text\n\n<!-- hgl-ai-key:{KEY} -->\n")
    };
    let mut item = json!({"number": number, "user": {"login": author}, "body": body});
    if pull {
        item["pull_request"] = json!({});
    }
    item
}

/// The listing a retry reads, the writer's identity, and what creating answers.
fn issues(gh: FakeGh, listed: Value, created: Option<Value>) -> FakeGh {
    let w = format!("{OWNER}/{REPO}");
    let gh = gh
        .on("issues?state=all", &listed.to_string())
        .on("api user", &json!({"login": WRITER}).to_string());
    match created {
        Some(v) => gh.on(&format!("-X POST repos/{w}/issues"), &v.to_string()),
        None => gh,
    }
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
        .on("ReviewThreads", &threads(resolved, ids))
        .on(&format!("{w}/pulls/{NUMBER}"), &pr(head))
    };
    let review = |commit: &str, state: &str| {
        json!({"id": 900, "user": {"login": OWNER}, "state": state, "commit_id": commit, "body": "x"})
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
            true,
        ),
        Fact::MergeRefused => merging(gh, BRANCH_HEAD, Err("gh: Conflict (HTTP 409)"), true),
        Fact::MergeDestinationMoved => merging(gh, OTHER, Ok(json!({})), true),
        Fact::MergeDestinationMovesDuringMerge => merging(
            gh,
            BRANCH_HEAD,
            Ok(json!({"sha": sha('e'), "parents": [{"sha": BRANCH_HEAD}, {"sha": sha('9')}]})),
            false,
        ),
        Fact::MergeAnsweredWithoutCommit => {
            merging(gh, BRANCH_HEAD, Ok(json!({"parents": []})), true)
        }
        Fact::ThreadOpen | Fact::ThreadHeadMovesAfterRead => thread_gh(gh, false, &[55], HEAD),
        Fact::ThreadResolved => thread_gh(gh, true, &[55], HEAD),
        Fact::ThreadMissing => thread_gh(gh, false, &[], HEAD),
        Fact::PullHoldsAnotherHead => thread_gh(gh, false, &[55], OTHER).on(
            &format!("-X POST repos/{w}/pulls/{NUMBER}/reviews"),
            &review(OTHER, "APPROVED"),
        ),
        Fact::ReviewRecorded(verdict) => gh
            .on(
                &format!("-X POST repos/{w}/pulls/{NUMBER}/reviews"),
                &review(
                    HEAD,
                    match verdict {
                        ReviewVerdict::Approve => "APPROVED",
                        ReviewVerdict::RequestChanges => "CHANGES_REQUESTED",
                        ReviewVerdict::Comment => "COMMENTED",
                    },
                ),
            )
            .on(&format!("{w}/pulls/{NUMBER}"), &pr(HEAD)),
        Fact::ReviewRecordedAsApproval => gh
            .on(
                &format!("-X POST repos/{w}/pulls/{NUMBER}/reviews"),
                &review(HEAD, "APPROVED"),
            )
            .on(&format!("{w}/pulls/{NUMBER}"), &pr(HEAD)),
        Fact::ReviewRecordedElsewhere => gh
            .on(
                &format!("-X POST repos/{w}/pulls/{NUMBER}/reviews"),
                &review(OTHER, "APPROVED"),
            )
            .on(&format!("{w}/pulls/{NUMBER}"), &pr(HEAD)),
        Fact::IssueNew { number } => issues(
            gh,
            json!([marked(3, true, WRITER, false)]),
            Some(json!({"number": number})),
        ),
        Fact::IssueEarlier { number } => {
            issues(gh, json!([marked(*number, false, WRITER, false)]), None)
        }
        Fact::IssueEarlierByAnotherAuthor { number } => issues(
            gh,
            json!([marked(*number, false, "stranger", false)]),
            Some(json!({"number": 10})),
        ),
        Fact::IssueQuotingTheMarker { number } => issues(
            gh,
            json!([marked(*number, false, WRITER, true)]),
            Some(json!({"number": 10})),
        ),
        Fact::IssueAnsweredWithoutNumber => issues(gh, json!([]), Some(json!({}))),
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
    /// The scripted forge refuses to move the merge destination.
    refuses_destination: bool,
}

impl GithubRun {
    pub(crate) fn new(fact: &Fact) -> GithubRun {
        GithubRun {
            gh: scripted(fact),
            refuses_destination: matches!(fact, Fact::MergeDestinationMovesDuringMerge),
        }
    }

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

    fn destination_updates(&self) -> usize {
        if self.refuses_destination {
            return 0;
        }
        self.count(|c| {
            c.contains("-X PATCH") && c.contains(&format!("git/refs/heads/{MERGE_BRANCH}"))
        })
    }

    fn thread(&self) -> String {
        "T55".into()
    }

    fn foreign_thread(&self) -> String {
        "T999".into()
    }
}

pub(crate) struct Github;

impl Harness for Github {
    type R = GithubRun;
    fn run(&self, fact: Fact) -> GithubRun {
        GithubRun::new(&fact)
    }
}

/// The cases a second provider runs unchanged.
#[tokio::test]
async fn the_github_provider_meets_the_write_conformance_cases() {
    conformance::all(&Github).await;
}

fn none() -> Fence<'static> {
    Fence::none()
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
async fn a_merge_is_made_on_a_temporary_branch_and_the_destination_is_fast_forwarded() {
    let merge = BranchMerge {
        branch: MERGE_BRANCH.into(),
        expected_head: BRANCH_HEAD.into(),
        commit: sha('9'),
        message: "Train merge".into(),
    };
    let run = Github.run(Fact::MergeClean { commit: sha('e') });
    run.forge()
        .merge_into_branch(REPO, &merge, &none())
        .await
        .unwrap();
    let temp = format!("hgl-merge/{}-{}", &BRANCH_HEAD[..12], &sha('9')[..12]);
    let sent = sent(&run.gh);
    let by = |needle: &str| {
        sent.iter()
            .find(|(c, _)| c.contains(needle))
            .unwrap()
            .1
            .clone()
    };
    // The temporary branch starts at the expected head; the merge is made on it, so its
    // parents are the expected head and the commit whatever the destination does meanwhile.
    assert_eq!(
        by("git/refs --input"),
        json!({"ref": format!("refs/heads/{temp}"), "sha": BRANCH_HEAD})
    );
    assert_eq!(
        by("/merges"),
        json!({"base": temp, "head": sha('9'), "commit_message": "Train merge"})
    );
    // The destination moves only as a fast-forward, never forced; the temporary branch goes.
    assert_eq!(
        by(&format!("git/refs/heads/{MERGE_BRANCH}")),
        json!({"sha": sha('e'), "force": false})
    );
    let calls = run.gh.calls();
    assert!(
        calls.last().unwrap().contains(&format!(
            "-X DELETE repos/{OWNER}/{REPO}/git/refs/heads/{temp}"
        )),
        "{calls:?}"
    );

    // A rate limit is not a refusal, and the temporary branch is still removed.
    let gh = merging(
        FakeGh::default(),
        BRANCH_HEAD,
        Err("gh: API rate limit exceeded (HTTP 403)"),
        true,
    );
    let e = GithubForge::new(&gh, OWNER)
        .merge_into_branch(REPO, &merge, &none())
        .await
        .unwrap_err();
    assert!(matches!(e, crate::Error::RateLimited(_)), "{e}");
    assert!(gh.calls().last().unwrap().contains("-X DELETE"));
}

#[tokio::test]
async fn a_leftover_temporary_branch_is_replaced_not_reused() {
    let w = format!("{OWNER}/{REPO}");
    let gh = FakeGh::default()
        .on(
            &format!("git/ref/heads/{MERGE_BRANCH}"),
            &json!({"object": {"sha": BRANCH_HEAD}}).to_string(),
        )
        .push_fail_once(
            &format!("-X POST repos/{w}/git/refs"),
            "gh: Reference already exists (HTTP 422)",
        )
        .on(&format!("-X POST repos/{w}/git/refs"), "{}")
        .on("-X DELETE", "")
        .on("-X PATCH", "{}")
        .on(
            &format!("-X POST repos/{w}/merges"),
            &json!({"sha": sha('e'), "parents": [{"sha": BRANCH_HEAD}, {"sha": sha('9')}]})
                .to_string(),
        );
    let outcome = GithubForge::new(&gh, OWNER)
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
        .unwrap();
    assert!(matches!(outcome, super::BranchMergeOutcome::Merged { .. }));
    let calls = gh.calls();
    let deleted = calls.iter().position(|c| c.contains("-X DELETE")).unwrap();
    let made_again = calls
        .iter()
        .rposition(|c| c.contains("-X POST") && c.contains("git/refs"))
        .unwrap();
    assert!(deleted < made_again, "{calls:?}");
}

#[tokio::test]
async fn a_review_is_recorded_at_the_head_with_the_verdict_asked() {
    let run = Github.run(Fact::ReviewRecorded(super::ReviewVerdict::RequestChanges));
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
}

/// GitHub cannot hold the head at a thread mutation, so it says so before any call.
#[tokio::test]
async fn thread_mutations_are_refused_before_any_request_on_github() {
    let run = Github.run(Fact::ThreadOpen);
    let calls_before = run.gh.calls().len();
    let r = run
        .forge()
        .resolve_review_thread(REPO, NUMBER, HEAD, &run.thread(), &none())
        .await;
    assert!(matches!(r, Err(crate::Error::Unsupported(_))), "{r:?}");
    let r = run
        .forge()
        .reply_to_review_thread(REPO, NUMBER, HEAD, &run.thread(), "x", &none())
        .await;
    assert!(matches!(r, Err(crate::Error::Unsupported(_))), "{r:?}");
    assert_eq!(run.gh.calls().len(), calls_before);
}

#[tokio::test]
async fn an_issue_carries_its_key_and_is_found_again_only_by_its_writer() {
    let new = super::NewIssue {
        key: KEY.into(),
        first_attempt: chrono::Utc::now(),
        title: "t".into(),
        body: "b".into(),
        labels: vec![],
    };
    let run = Github.run(Fact::IssueNew { number: 9 });
    run.forge().create_issue(REPO, &new, &none()).await.unwrap();
    let made = sent(&run.gh).pop().unwrap();
    assert!(
        made.1["body"]
            .as_str()
            .unwrap()
            .lines()
            .any(|line| line == format!("<!-- hgl-ai-key:{KEY} -->"))
    );
    // The writer's own listing is read with the same credential the issue is made with.
    assert!(run.gh.calls().iter().any(|c| c.ends_with("api user")));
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
