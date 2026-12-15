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
use crate::forge::{ForgeProvider, ResolvedRepo};
use crate::testutil::fixture;

pub(crate) const FLEET_USER: &str = "hhenson";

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
                "comments": {"nodes": [{"url": format!("{}/{FLEET_USER}/{REPO}/pull/{NUMBER}#discussion_r{id}", crate::exec::GITHUB_WEB_BASE)}]},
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
    let w = format!("{FLEET_USER}/{REPO}");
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

/// What the scripted forge does around a merge.
struct Merging {
    /// The destination as first read, and as read after the update was refused.
    first: String,
    later: String,
    /// What the merge request answers.
    answer: Result<Value, String>,
    /// What making the temporary branch answers (the error text of a refusal).
    temp_branch: Result<(), String>,
    /// The temporary branch as read back for ownership: the commit it holds, if it exists.
    temp_holds: Option<String>,
    /// Whether the conditional update of the destination is accepted (else it is refused as a
    /// push whose expected old value no longer holds).
    update_ok: bool,
    /// The update finds the destination already holding the merge.
    up_to_date: bool,
    /// The conditional removal of the temporary branch is refused (it was replaced).
    removal_ok: bool,
}

impl Merging {
    fn clean(commit: &str) -> Merging {
        Merging {
            first: BRANCH_HEAD.into(),
            later: BRANCH_HEAD.into(),
            answer: Ok(
                json!({"sha": commit, "parents": [{"sha": BRANCH_HEAD}, {"sha": sha('9')}]}),
            ),
            temp_branch: Ok(()),
            temp_holds: Some(BRANCH_HEAD.into()),
            update_ok: true,
            up_to_date: false,
            removal_ok: true,
        }
    }

    fn script(self, gh: FakeGh) -> FakeGh {
        let w = format!("{FLEET_USER}/{REPO}");
        let dest = format!("git/ref/heads/{MERGE_BRANCH}");
        let tip = |sha: &str| json!({"object": {"sha": sha}}).to_string();
        let gh = gh
            .once(&dest, &tip(&self.first))
            .on(&dest, &tip(&self.later));
        let gh = match &self.temp_holds {
            Some(held) => gh.on("git/ref/heads/hgl-merge/", &tip(held)),
            None => gh.fail("git/ref/heads/hgl-merge/", "gh: Not Found (HTTP 404)"),
        };
        let gh = match &self.temp_branch {
            Ok(()) => gh.on(&format!("-X POST repos/{w}/git/refs"), "{}"),
            Err(stderr) => gh.fail(&format!("-X POST repos/{w}/git/refs"), stderr),
        };
        let gh = if self.update_ok {
            gh.on(
                "git-push-if",
                if self.up_to_date {
                    "=\t[up-to-date]"
                } else {
                    ""
                },
            )
        } else {
            gh.fail("git-push-if", "! [rejected] (stale info)")
        };
        let gh = if self.removal_ok {
            gh.on("git-delete-if", "")
        } else {
            gh.fail("git-delete-if", "! [rejected] (stale info)")
        };
        match self.answer {
            Ok(v) => gh.on(&format!("-X POST repos/{w}/merges"), &v.to_string()),
            Err(stderr) => gh.fail(&format!("-X POST repos/{w}/merges"), &stderr),
        }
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
    let w = format!("{FLEET_USER}/{REPO}");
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
    // The forge names the commit on every run and status page (#830: checks bind to it).
    let mut runs = runs;
    for run in runs.as_array_mut().into_iter().flatten() {
        if run.get("head_sha").is_none() {
            run["head_sha"] = json!(HEAD);
        }
    }
    FakeGh::default()
        .on(
            &format!("commits/{HEAD}/check-runs"),
            &json!({"total_count": count(&runs), "check_runs": runs}).to_string(),
        )
        .on(
            &format!("commits/{HEAD}/status"),
            &json!({"total_count": count(&statuses), "sha": HEAD, "statuses": statuses})
                .to_string(),
        )
        .on("check-runs/77/rerequest", "{}")
}

/// The scripted forge a fact stands for.
pub(crate) fn scripted(fact: &Fact) -> FakeGh {
    let w = format!("{FLEET_USER}/{REPO}");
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
        json!({"id": 900, "user": {"login": FLEET_USER}, "state": state, "commit_id": commit, "body": "x"})
            .to_string()
    };
    match fact {
        Fact::CommentAccepted(time) => gh.on(
            "-X POST",
            &time.map_or("{}".to_string(), |t| json!({"created_at": t}).to_string()),
        ),
        Fact::CommentRefused => gh.fail_included_once("-X POST", 403, "", "Forbidden"),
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
        Fact::MergeClean { commit } => Merging::clean(commit).script(gh),
        Fact::MergeRefused => Merging {
            answer: Err("gh: Conflict (HTTP 409)".into()),
            ..Merging::clean(&sha('e'))
        }
        .script(gh),
        Fact::MergeDestinationMoved => Merging {
            first: OTHER.into(),
            later: OTHER.into(),
            ..Merging::clean(&sha('e'))
        }
        .script(gh),
        // A push after the first read: the destination holds another commit, or has been
        // set back to an ancestor of the expected head, and the conditional update is refused.
        Fact::MergeDestinationMovesDuringMerge => Merging {
            later: OTHER.into(),
            update_ok: false,
            ..Merging::clean(&sha('e'))
        }
        .script(gh),
        Fact::MergeDestinationRewoundDuringMerge => Merging {
            later: sha('1'),
            update_ok: false,
            ..Merging::clean(&sha('e'))
        }
        .script(gh),
        Fact::MergeUpdateFailsDestinationUnchanged => Merging {
            update_ok: false,
            ..Merging::clean(&sha('e'))
        }
        .script(gh),
        Fact::MergeAnsweredWithoutCommit => Merging {
            answer: Ok(json!({"parents": []})),
            ..Merging::clean(&sha('e'))
        }
        .script(gh),
        // Making the temporary branch is refused: nothing was made, nothing to remove.
        Fact::MergeTemporaryBranchForbidden => Merging {
            temp_branch: Err("gh: Forbidden (HTTP 403)".into()),
            ..Merging::clean(&sha('e'))
        }
        .script(gh),
        // A branch under this operation's name that holds something else is not ours.
        Fact::MergeTemporaryBranchIsForeign => Merging {
            temp_branch: Err("gh: Reference already exists (HTTP 422)".into()),
            temp_holds: Some(sha('7')),
            ..Merging::clean(&sha('e'))
        }
        .script(gh)
        .on(
            &format!("git/commits/{}", sha('7')),
            &json!({"parents": [{"sha": sha('6')}], "tree": {"sha": sha('b')}}).to_string(),
        ),
        Fact::MergeDestinationAlreadyHoldsResult => Merging {
            up_to_date: true,
            ..Merging::clean(&sha('e'))
        }
        .script(gh),
        Fact::MergeTemporaryBranchReplacedBeforeRemoval => Merging {
            removal_ok: false,
            ..Merging::clean(&sha('e'))
        }
        .script(gh),
        Fact::MergeNothingLeftBehind => Merging {
            first: sha('e'),
            later: sha('e'),
            temp_holds: None,
            ..Merging::clean(&sha('e'))
        }
        .script(gh),
        Fact::MergeReplayFindsAnotherBranch => Merging {
            first: sha('e'),
            later: sha('e'),
            temp_holds: Some(sha('7')),
            ..Merging::clean(&sha('e'))
        }
        .script(gh)
        .on(
            &format!("git/commits/{}", sha('7')),
            &json!({"parents": [{"sha": sha('6')}], "tree": {"sha": sha('b')}}).to_string(),
        ),
        // A replay after a crash that came after the destination was published.
        Fact::MergeReplayAfterPublication => Merging {
            first: sha('e'),
            later: sha('e'),
            ..Merging::clean(&sha('e'))
        }
        .script(gh),
        Fact::ThreadOpen => thread_gh(gh, false, &[55], HEAD),
        Fact::ThreadHeadMovesAfterWrite => {
            let gh = thread_gh(gh, false, &[55], HEAD);
            let pull = format!("{w}/pulls/{NUMBER}");
            gh.rules
                .lock()
                .unwrap()
                .retain(|(pattern, _, _)| pattern != &pull);
            gh.once(&pull, &pr(HEAD)).on(&pull, &pr(OTHER))
        }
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
        Fact::ReviewRecordedPending => gh
            .on(
                &format!("-X POST repos/{w}/pulls/{NUMBER}/reviews"),
                &review(HEAD, "PENDING"),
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
        Fact::IssueFooterOfAnotherKey { number } => {
            let mut item = marked(*number, false, WRITER, false);
            item["body"] = json!(format!(
                "see:\n<!-- hgl-ai-key:{KEY} -->\n\ntext\n\n<!-- hgl-ai-key:another/key -->\n"
            ));
            issues(gh, json!([item]), Some(json!({"number": 10})))
        }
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
            refuses_destination: matches!(
                fact,
                Fact::MergeDestinationMovesDuringMerge
                    | Fact::MergeDestinationRewoundDuringMerge
                    | Fact::MergeUpdateFailsDestinationUnchanged
                    | Fact::MergeDestinationAlreadyHoldsResult
            ),
        }
    }

    fn count(&self, matches: impl Fn(&str) -> bool) -> usize {
        self.gh.calls().iter().filter(|c| matches(c)).count()
    }
}

impl Run for GithubRun {
    type F<'a> = GithubForge<'a, FakeGh>;

    fn forge(&self) -> Self::F<'_> {
        GithubForge::new(&self.gh, FLEET_USER)
    }

    fn writes(&self) -> usize {
        self.count(|c| {
            ["-X POST", "-X PATCH", "-X PUT", "-X DELETE", "git-push-if"]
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
        self.count(|c| c.starts_with("git-push-if"))
    }

    fn removals(&self) -> usize {
        self.count(|c| c.starts_with("git-delete-if"))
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
                path: "libs/alpha".into(),
                commit: sha('c'),
            },
            super::Gitlink {
                path: "libs/beta".into(),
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
    assert!(sent[0].0.contains(&format!(
        "repos/{FLEET_USER}/{REPO}/issues/{NUMBER}/comments"
    )));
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
    assert!(calls[0].contains(&format!(
        "-X POST repos/{FLEET_USER}/{REPO}/issues/7/labels"
    )));
    assert_eq!(sent(&run.gh)[0].1, json!({"labels": ["tier-2"]}));
    assert!(calls[1].contains(&format!(
        "-X DELETE repos/{FLEET_USER}/{REPO}/issues/7/labels/tier-1"
    )));
    assert!(calls[2].contains(&format!("-X PATCH repos/{FLEET_USER}/{REPO}/labels/codex")));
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
        json!({"path": "libs/beta", "mode": "160000", "type": "commit", "sha": sha('5')})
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
        let w = format!("{FLEET_USER}/{REPO}");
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
        let published = GithubForge::new(&gh, FLEET_USER)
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
        GithubForge::new(&gh, FLEET_USER)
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
async fn a_merge_is_made_on_the_operations_own_branch_and_the_destination_updated_conditionally() {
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
    let temp = GithubForge::<FakeGh>::merge_temp_branch(&merge);
    assert!(temp.starts_with("hgl-merge/"), "{temp}");
    let sent = sent(&run.gh);
    let by = |needle: &str| {
        sent.iter()
            .find(|(c, _)| c.contains(needle))
            .unwrap()
            .1
            .clone()
    };
    // The temporary branch starts at the expected head, so the merge made on it has the
    // expected head and the commit as parents whatever the destination does meanwhile.
    assert_eq!(
        by("git/refs --input"),
        json!({"ref": format!("refs/heads/{temp}"), "sha": BRANCH_HEAD})
    );
    assert_eq!(
        by("/merges"),
        json!({"base": temp, "head": sha('9'), "commit_message": "Train merge"})
    );
    // The destination is updated by a push that names the head it must still hold.
    let calls = run.gh.calls();
    assert!(
        calls
            .iter()
            .any(|c| *c == format!("git-push-if {MERGE_BRANCH} {} {BRANCH_HEAD}", sha('e'))),
        "{calls:?}"
    );
    assert!(
        !calls.iter().any(|c| c.contains("-X PATCH")),
        "the destination is never moved by an unconditional request: {calls:?}"
    );
    // The temporary branch is removed by a push that names the commit it was seen to hold.
    assert_eq!(
        calls.last().unwrap(),
        &format!("git-delete-if {temp} {BRANCH_HEAD}")
    );
    assert!(
        !calls.iter().any(|c| c.contains("-X DELETE")),
        "no unconditional removal: {calls:?}"
    );

    // A rate limit is not a refusal.
    let gh = Merging {
        answer: Err("gh: API rate limit exceeded (HTTP 403)".into()),
        ..Merging::clean(&sha('e'))
    }
    .script(FakeGh::default());
    let e = GithubForge::new(&gh, FLEET_USER)
        .merge_into_branch(REPO, &merge, &none())
        .await
        .unwrap_err();
    assert!(matches!(e, crate::Error::RateLimited(_)), "{e}");
}

/// A branch an earlier attempt of this very operation left is adopted, not deleted and made
/// again: it is removed only after the destination was updated.
#[tokio::test]
async fn a_leftover_branch_of_this_operation_is_adopted_and_removed_after_the_update() {
    let gh = Merging {
        temp_branch: Err("gh: Reference already exists (HTTP 422)".into()),
        ..Merging::clean(&sha('e'))
    }
    .script(FakeGh::default());
    let outcome = GithubForge::new(&gh, FLEET_USER)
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
    let pushed = calls
        .iter()
        .position(|c| c.starts_with("git-push-if"))
        .unwrap();
    let removed: Vec<usize> = calls
        .iter()
        .enumerate()
        .filter(|(_, c)| c.starts_with("git-delete-if"))
        .map(|(i, _)| i)
        .collect();
    assert_eq!(removed.len(), 1, "{calls:?}");
    assert!(removed[0] > pushed, "{calls:?}");
}

/// Two destinations merging the same pair never share a temporary branch, and a retry of one
/// operation finds its own.
#[test]
fn the_temporary_branch_belongs_to_the_destination_and_the_pair() {
    let merge = |branch: &str, expected: &str| BranchMerge {
        branch: branch.into(),
        expected_head: expected.into(),
        commit: sha('9'),
        message: "m".into(),
    };
    let name = |m: &BranchMerge| GithubForge::<FakeGh>::merge_temp_branch(m);
    let a = merge("codex/a", BRANCH_HEAD);
    assert_eq!(name(&a), name(&merge("codex/a", BRANCH_HEAD)));
    assert_ne!(name(&a), name(&merge("codex/b", BRANCH_HEAD)));
    assert_ne!(name(&a), name(&merge("codex/a", &sha('4'))));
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

/// GitHub resolves the provider thread ID and replies to its opening comment, then confirms
/// the head after each write.
#[tokio::test]
async fn thread_mutations_resolve_and_reply_on_github() {
    let run = Github.run(Fact::ThreadOpen);
    run.forge()
        .resolve_review_thread(REPO, NUMBER, HEAD, &run.thread(), &none())
        .await
        .unwrap();
    run.forge()
        .reply_to_review_thread(REPO, NUMBER, HEAD, &run.thread(), "x", &none())
        .await
        .unwrap();
    let calls = run.gh.calls();
    let resolved = calls
        .iter()
        .position(|c| c.contains("ResolveThread"))
        .unwrap();
    assert!(calls[resolved].contains("threadId=T55"), "{calls:?}");
    assert!(
        calls[resolved + 1].contains(&format!("{FLEET_USER}/{REPO}/pulls/{NUMBER}")),
        "the head is read immediately after the mutation: {calls:?}"
    );
    let replied = calls.iter().position(|c| c.contains("/replies")).unwrap();
    assert!(
        calls[replied + 1].contains(&format!("{FLEET_USER}/{REPO}/pulls/{NUMBER}")),
        "the head is read immediately after the reply: {calls:?}"
    );
    let reply = sent(&run.gh).pop().unwrap();
    assert_eq!(reply.1, json!({"body": "x"}));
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

/// Slice 2d (#920): a Git push of a repository's branch is made as its provider's writer, the
/// principal of the API writes: the repository's own credential, or the executor's at the
/// default API. A remote, profile or provider it cannot push as is `cannot satisfy`.
#[test]
fn a_push_is_made_as_the_repository_providers_writer() {
    use crate::forge::push_credential;
    use crate::testutil::{PROFILE_TOKEN, on_forgejo, on_second_github_profile};
    let dir = tempfile::tempdir().unwrap();
    let gh = FakeGh::default();
    let mut s = crate::testutil::settings();
    let own = format!("https://github.com/{}.git", s.full(REPO));
    assert_eq!(push_credential(&gh, &s, REPO, &own).unwrap(), None);
    // A local rehearsal path has no forge principal: the executor's.
    assert_eq!(
        push_credential(&gh, &s, REPO, "/srv/rehearsal").unwrap(),
        None
    );
    let unsupported = |r: crate::Result<Option<String>>| {
        assert!(matches!(r, Err(crate::Error::Unsupported(_))), "{r:?}");
    };
    unsupported(push_credential(
        &gh,
        &s,
        REPO,
        "https://github.com/someone/else.git",
    ));
    unsupported(push_credential(
        &gh,
        &s,
        REPO,
        &format!("git@github.com:{}.git", s.full(REPO)),
    ));

    on_second_github_profile(&mut s, REPO, dir.path());
    let profile = format!(
        "{}/{}/{REPO}",
        crate::testutil::PROFILE_WEB,
        s.owner_for(REPO)
    );
    for url in [format!("{profile}.git"), profile.clone()] {
        assert_eq!(
            push_credential(&gh, &s, REPO, &url).unwrap().as_deref(),
            Some(PROFILE_TOKEN),
            "{url}"
        );
    }
    unsupported(push_credential(&gh, &s, REPO, &own));

    // R6 on #983: an installation path differing only by case may be another installation
    // behind a case-sensitive proxy: refused. The origin and `owner/repo` are not
    // case-sensitive.
    let mut installed = s.clone();
    {
        let r = installed
            .resolved_repos
            .get_mut(&installed.repo_name(REPO))
            .unwrap();
        r.web_base = format!("{}/Service", crate::testutil::PROFILE_WEB);
        r.api_base = format!("{}/Service/api/v3", crate::testutil::PROFILE_WEB);
        r.clone_url = String::new();
    }
    let owner = installed.owner_for(REPO).to_owned();
    let at = |prefix: &str, owner: &str| format!("{prefix}/{owner}/{REPO}.git");
    assert_eq!(
        push_credential(
            &gh,
            &installed,
            REPO,
            &at("https://ghe.example/Service", &owner)
        )
        .unwrap()
        .as_deref(),
        Some(PROFILE_TOKEN)
    );
    assert_eq!(
        push_credential(
            &gh,
            &installed,
            REPO,
            &at("https://GHE.example/Service", &owner.to_ascii_uppercase())
        )
        .unwrap()
        .as_deref(),
        Some(PROFILE_TOKEN)
    );
    for prefix in ["https://ghe.example/service", "https://ghe.example/SERVICE"] {
        unsupported(push_credential(&gh, &installed, REPO, &at(prefix, &owner)));
    }

    // Without its own credential the profile's principal is unknown: no push.
    s.repo_credentials.clear();
    unsupported(push_credential(&gh, &s, REPO, &format!("{profile}.git")));

    let mut s = crate::testutil::settings();
    on_forgejo(&mut s, REPO, dir.path());
    let url = s.resolved_repo(REPO).clone_url;
    unsupported(push_credential(&gh, &s, REPO, &url));
    assert!(gh.calls().is_empty(), "{:?}", gh.calls());
}

/// The pin sync's plan for the slice 2d tests: the wrapper pins `left` (followed from the
/// compiler, at `c`) at `b`, so a dry run would open a pin pull request.
fn stale_pin(s: &mut crate::Settings) -> (String, String) {
    let mut pin = s.pins[0].clone();
    pin.path = "left".into();
    pin.from = None;
    pin.submodule = None;
    s.pins = vec![pin.clone()];
    (
        s.wrapper.clone(),
        pin.repo.clone().expect("a followed repository"),
    )
}

/// Slice 2d (#920): a pin sync reads and plans on each repository's own provider, the
/// wrapper's and the followed repository's, on a second GitHub profile (its API, with its
/// own credential) and on Forgejo; nothing is refused for being off the default GitHub.
#[tokio::test]
async fn a_pin_sync_reaches_each_repositorys_provider() {
    use crate::forge::http::scripted::Scripted;
    use crate::testutil::{FORGEJO_API, PROFILE_API, PROFILE_TOKEN};
    let at = |c: char| c.to_string().repeat(40);
    let git_ref = |c: char| json!({"object": {"sha": at(c)}}).to_string();
    let sub = |c: char| json!({"type": "submodule", "sha": at(c)}).to_string();
    let base = {
        let mut s = crate::testutil::settings();
        stale_pin(&mut s);
        s
    };
    let (wrapper, followed) = stale_pin(&mut base.clone());
    for which in [wrapper.clone(), followed.clone()] {
        let dir = tempfile::tempdir().unwrap();
        let mut s = base.clone();
        crate::testutil::on_second_github_profile(&mut s, &which, dir.path());
        let gh = FakeGh::default()
            .on(&format!("{followed}/git/ref/heads/main"), &git_ref('c'))
            .on(&format!("{wrapper}/git/ref/heads/main"), &git_ref('a'))
            .on(
                &format!("{wrapper}/contents/left?ref={}", at('a')),
                &sub('b'),
            )
            .on(&format!("{wrapper}/pulls?head="), "[]");
        let r = crate::pins::sync(&gh, &s, None, &Default::default(), true)
            .await
            .unwrap();
        assert!(matches!(r, crate::pins::Synced::Would(_)), "{which}: {r:?}");
        let theirs: Vec<_> = gh
            .recorded_tokens()
            .into_iter()
            .filter(|(c, _)| c.contains(&format!("/{which}/")))
            .collect();
        assert!(!theirs.is_empty(), "{which}");
        for (call, token) in &theirs {
            assert!(call.contains(PROFILE_API), "{which}: {call}");
            assert_eq!(token.as_deref(), Some(PROFILE_TOKEN), "{which}: {call}");
        }
        assert!(
            gh.calls()
                .iter()
                .filter(|c| c.contains(PROFILE_API))
                .all(|c| c.contains(&format!("/{which}/"))),
            "{which}: {:?}",
            gh.calls()
        );
    }

    // On Forgejo: the reads of that repository go to the Forgejo provider (unscripted here,
    // so the sync stops there with its error) and none to GitHub.
    for which in [wrapper.clone(), followed.clone()] {
        let dir = tempfile::tempdir().unwrap();
        let mut s = base.clone();
        crate::testutil::on_forgejo(&mut s, &which, dir.path());
        let gh = FakeGh::default()
            .on(&format!("{followed}/git/ref/heads/main"), &git_ref('c'))
            .on(&format!("{wrapper}/git/ref/heads/main"), &git_ref('a'));
        let forgejo = std::sync::Arc::new(Scripted::new(FORGEJO_API));
        let r = crate::forge::test_transport::CURRENT
            .scope(
                forgejo.clone(),
                crate::pins::sync(&gh, &s, None, &Default::default(), true),
            )
            .await;
        assert!(
            !matches!(r, Err(crate::Error::Unsupported(_))),
            "{which}: {:?}",
            r.err()
        );
        let owner = s.owner_for(&which).to_owned();
        let asked = forgejo.calls();
        assert!(!asked.is_empty(), "{which}");
        assert!(
            asked
                .iter()
                .all(|u| u.starts_with(&format!("repos/{owner}/{which}/"))),
            "{which}: {asked:?}"
        );
        assert!(forgejo.all_authenticated());
        assert!(
            gh.calls()
                .iter()
                .all(|c| !c.contains(&format!("/{which}/"))),
            "{which}: {:?}",
            gh.calls()
        );
    }
}

/// A branch update goes to the HTTPS remote of the profile's own origin, owner and
/// repository, as a release tag push does, and to no other.
#[test]
fn a_branch_update_goes_only_to_the_profiles_own_repository() {
    let gh = FakeGh::default();
    let default = GithubForge::new(&gh, FLEET_USER);
    assert_eq!(
        default.git_url(REPO).unwrap(),
        format!("{}/{FLEET_USER}/{REPO}.git", crate::exec::GITHUB_WEB_BASE)
    );
    let resolved = |web: &str, api: &str| {
        GithubForge::from_resolved(
            &gh,
            ResolvedRepo::new(
                REPO,
                ForgeProvider::Github,
                FLEET_USER,
                web,
                api,
                String::new(),
            ),
            crate::forge::RoleCredential::default(),
        )
        .unwrap()
    };
    let ghe = resolved("https://ghe.example", "https://ghe.example/api/v3");
    assert_eq!(
        ghe.git_url(REPO).unwrap(),
        format!("https://ghe.example/{FLEET_USER}/{REPO}.git")
    );
    // Not HTTPS, or a web base on another origin than the API's: refused.
    assert!(
        resolved("http://ghe.example", "https://ghe.example/api/v3")
            .git_url(REPO)
            .is_err()
    );
    assert!(
        resolved("https://other.example", "https://ghe.example/api/v3")
            .git_url(REPO)
            .is_err()
    );
}

/// Review 6032: the destination push and the removal of the temporary branch go to the
/// remote of the profile's own repository, not to a default one. The scripted executor
/// records the remote of each conditional update.
#[tokio::test]
async fn the_push_and_the_removal_go_to_the_profiles_own_remote() {
    let merge = BranchMerge {
        branch: MERGE_BRANCH.into(),
        expected_head: BRANCH_HEAD.into(),
        commit: sha('9'),
        message: "m".into(),
    };
    // The default profile.
    let run = Github.run(Fact::MergeClean { commit: sha('e') });
    run.forge()
        .merge_into_branch(REPO, &merge, &none())
        .await
        .unwrap();
    let own = format!("{}/{FLEET_USER}/{REPO}.git", crate::exec::GITHUB_WEB_BASE);
    assert_eq!(*run.gh.remotes.lock().unwrap(), [own.clone(), own]);

    // An enterprise profile: the requests are made against its API base, and both updates
    // go to its own origin, owner and repository.
    for web_base in ["https://ghe.example", ""] {
        let tip = |sha: &str| json!({"object": {"sha": sha}}).to_string();
        let gh = FakeGh::default()
            .on(&format!("git/ref/heads/{MERGE_BRANCH}"), &tip(BRANCH_HEAD))
            .on("git/ref/heads/hgl-merge/", &tip(BRANCH_HEAD))
            .on("git/refs --input", "{}")
            .on(
                "/merges --input",
                &json!({"sha": sha('e'), "parents": [{"sha": BRANCH_HEAD}, {"sha": sha('9')}]})
                    .to_string(),
            )
            .on("git-push-if", "")
            .on("git-delete-if", "");
        let forge = GithubForge::from_resolved(
            &gh,
            ResolvedRepo::new(
                REPO,
                ForgeProvider::Github,
                FLEET_USER,
                web_base,
                "https://ghe.example/api/v3",
                String::new(),
            ),
            crate::forge::RoleCredential::default(),
        )
        .unwrap();
        forge
            .merge_into_branch(REPO, &merge, &none())
            .await
            .unwrap();
        let own = format!("https://ghe.example/{FLEET_USER}/{REPO}.git");
        assert_eq!(
            *gh.remotes.lock().unwrap(),
            [own.clone(), own],
            "web base {web_base:?}"
        );
    }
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
    let src = production("../forge/src/forge/write.rs");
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
