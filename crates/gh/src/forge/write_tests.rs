//! Conformance cases for the write half of the forge port, run over the scripted executor
//! against the GitHub provider (FORGE-2: each entry lands with its cases). A second provider
//! must pass the same expectations; they are stated as results, not as requests.

use std::path::Path;

use serde_json::{Value, json};

use crate::Error;
use crate::exec::fake::FakeGh;
use crate::forge::github::GithubForge;
use crate::forge::{
    BranchMerge, BranchMergeOutcome, CommentOutcome, Forge, ForgeWrite, Gitlink, GitlinkCommit,
    Guarded, NewPullRequest,
};
use crate::guard::Guard;

const OWNER: &str = "hhenson";
const REPO: &str = "hgl-project";

fn sha(c: char) -> String {
    c.to_string().repeat(40)
}

fn inputs(gh: &FakeGh) -> Vec<(String, Value)> {
    gh.inputs
        .lock()
        .unwrap()
        .iter()
        .map(|(call, body)| (call.clone(), serde_json::from_str(body).unwrap()))
        .collect()
}

fn writes(gh: &FakeGh) -> usize {
    gh.calls()
        .iter()
        .filter(|c| {
            ["-X POST", "-X PATCH", "-X PUT", "-X DELETE"]
                .iter()
                .any(|m| c.contains(m))
        })
        .count()
}

// ---- comments

#[tokio::test]
async fn a_comment_is_posted_once_with_the_time_the_forge_gave() {
    let gh = FakeGh::default().on("-X POST", r#"{"id":9,"created_at":"2026-12-03T10:00:00Z"}"#);
    let forge = GithubForge::new(&gh, OWNER);
    let body = "line one\nline \"two\" `x`";
    let posted = forge.post_comment(REPO, 7, body).await.unwrap();
    assert_eq!(posted.created_at.as_deref(), Some("2026-12-03T10:00:00Z"));
    assert_eq!(writes(&gh), 1);
    let sent = inputs(&gh);
    assert!(
        sent[0]
            .0
            .contains(&format!("repos/{OWNER}/{REPO}/issues/7/comments"))
    );
    // The text travels as data on standard input, not in the argument list.
    assert_eq!(sent[0].1, json!({"body": body}));
    assert!(gh.calls().iter().all(|c| !c.contains("line one")));
    // A forge that reports no time gives none; the caller decides what that means.
    let gh = FakeGh::default().on("-X POST", "{}");
    let posted = GithubForge::new(&gh, OWNER)
        .post_comment(REPO, 7, "x")
        .await
        .unwrap();
    assert_eq!(posted.created_at, None);
}

#[tokio::test]
async fn a_declined_comment_writes_nothing_and_any_other_failure_is_an_error() {
    for refusal in ["gh: Forbidden (HTTP 403)", "gh: Not Found (HTTP 404)"] {
        let gh = FakeGh::default().fail("-X POST", refusal);
        let outcome = GithubForge::new(&gh, OWNER)
            .post_comment_unless_declined(REPO, 7, "findings")
            .await
            .unwrap();
        assert_eq!(outcome, CommentOutcome::Declined, "{refusal}");
        assert_eq!(writes(&gh), 1, "one attempt, no retry");
    }
    for failure in [
        "gh: Server Error (HTTP 502)",
        "gh: Unprocessable (HTTP 422)",
    ] {
        let gh = FakeGh::default().fail("-X POST", failure);
        let e = GithubForge::new(&gh, OWNER)
            .post_comment_unless_declined(REPO, 7, "findings")
            .await
            .unwrap_err();
        assert!(matches!(e, Error::Command { .. }), "{failure}: {e}");
    }
    let gh = FakeGh::default().on("-X POST", r#"{"created_at":"2026-12-03T10:00:00Z"}"#);
    let outcome = GithubForge::new(&gh, OWNER)
        .post_comment_unless_declined(REPO, 7, "findings")
        .await
        .unwrap();
    assert!(matches!(outcome, CommentOutcome::Posted(p) if p.created_at.is_some()));
}

// ---- labels

#[tokio::test]
async fn a_label_is_added_and_removed_by_name() {
    let gh = FakeGh::default().on("-X POST", "[]").on("-X DELETE", "");
    let forge = GithubForge::new(&gh, OWNER);
    forge.add_label(REPO, 7, "tier-2").await.unwrap();
    forge.remove_label(REPO, 7, "tier-1").await.unwrap();
    let calls = gh.calls();
    assert!(calls[0].contains(&format!("-X POST repos/{OWNER}/{REPO}/issues/7/labels")));
    assert_eq!(inputs(&gh)[0].1, json!({"labels": ["tier-2"]}));
    assert!(calls[1].contains(&format!(
        "-X DELETE repos/{OWNER}/{REPO}/issues/7/labels/tier-1"
    )));
}

#[tokio::test]
async fn a_label_name_that_changes_the_request_is_refused_before_any_call() {
    let gh = FakeGh::default();
    let forge = GithubForge::new(&gh, OWNER);
    for bad in ["", "a/b", "a?b", "a#b", "a%2Fb", "..", ".", "a\nb", "a\\b"] {
        assert!(forge.remove_label(REPO, 7, bad).await.is_err(), "{bad:?}");
        assert!(forge.add_label(REPO, 7, bad).await.is_err(), "{bad:?}");
        assert!(forge.rename_label(REPO, bad, "x").await.is_err(), "{bad:?}");
    }
    assert!(gh.calls().is_empty(), "{:?}", gh.calls());
}

#[tokio::test]
async fn every_label_of_a_repository_or_an_error() {
    let gh = FakeGh::default().on("/labels?per_page=100", r#"[{"name":"A"},{"name":"b c"}]"#);
    let names = GithubForge::new(&gh, OWNER)
        .repo_label_names(REPO)
        .await
        .unwrap();
    assert_eq!(names, ["A", "b c"]);
    let gh = FakeGh::default().on("/labels?per_page=100", r#"[{"name":"A"},{"id":2}]"#);
    assert!(
        GithubForge::new(&gh, OWNER)
            .repo_label_names(REPO)
            .await
            .is_err()
    );
    let gh = FakeGh::default().on("/labels?per_page=100", r#"{"message":"nope"}"#);
    assert!(
        GithubForge::new(&gh, OWNER)
            .repo_label_names(REPO)
            .await
            .is_err()
    );
}

#[tokio::test]
async fn a_label_is_renamed_in_place() {
    let gh = FakeGh::default().on("-X PATCH", "{}");
    GithubForge::new(&gh, OWNER)
        .rename_label(REPO, "codex", "Up next")
        .await
        .unwrap();
    let calls = gh.calls();
    assert_eq!(calls.len(), 1);
    assert!(calls[0].contains(&format!("-X PATCH repos/{OWNER}/{REPO}/labels/codex")));
    assert!(calls[0].ends_with("-f new_name=Up next"));
}

// ---- pull requests

fn request(draft: bool) -> NewPullRequest {
    NewPullRequest {
        title: "Pin".into(),
        body: "body".into(),
        branch: "codex/pins-x".into(),
        base: "main".into(),
        draft,
    }
}

#[tokio::test]
async fn a_pull_request_is_opened_and_its_number_returned() {
    for draft in [false, true] {
        let gh = FakeGh::default().on("-X POST", r#"{"number":42}"#);
        let n = GithubForge::new(&gh, OWNER)
            .open_pull_request(REPO, &request(draft))
            .await
            .unwrap();
        assert_eq!(n, 42);
        let sent = &inputs(&gh)[0];
        assert!(
            sent.0
                .contains(&format!("-X POST repos/{OWNER}/{REPO}/pulls"))
        );
        assert_eq!(sent.1["head"], "codex/pins-x");
        assert_eq!(sent.1["base"], "main");
        assert_eq!(sent.1.get("draft"), draft.then_some(&json!(true)));
    }
}

#[tokio::test]
async fn a_pull_request_without_a_number_is_not_opened_as_far_as_the_caller_knows() {
    for answer in ["{}", r#"{"number":0}"#, r#"{"number":"7"}"#] {
        let gh = FakeGh::default().on("-X POST", answer);
        let e = GithubForge::new(&gh, OWNER)
            .open_pull_request(REPO, &request(false))
            .await
            .unwrap_err();
        assert!(matches!(e, Error::Response { .. }), "{answer}: {e}");
    }
}

#[tokio::test]
async fn a_pull_request_is_retitled() {
    let gh = FakeGh::default().on("-X PATCH", "{}");
    GithubForge::new(&gh, OWNER)
        .retitle_pull_request(REPO, 9, "Batch 1: #2")
        .await
        .unwrap();
    let sent = &inputs(&gh)[0];
    assert!(
        sent.0
            .contains(&format!("-X PATCH repos/{OWNER}/{REPO}/pulls/9"))
    );
    assert_eq!(sent.1, json!({"title": "Batch 1: #2"}));
}

// ---- the branch commit

fn pin_commit() -> GitlinkCommit {
    GitlinkCommit {
        branch: "codex/pins-compiler-cccccccc".into(),
        main: sha('a'),
        message: "Pin the compiler".into(),
        gitlinks: vec![
            Gitlink {
                path: "hgl-compiler".into(),
                commit: sha('c'),
            },
            Gitlink {
                path: "hgl_spec".into(),
                commit: sha('5'),
            },
        ],
    }
}

fn commit_script(tip: Option<(&str, Value, &str)>) -> FakeGh {
    let w = format!("{OWNER}/{REPO}");
    let main = sha('a');
    let gh = FakeGh::default()
        .on(
            &format!("{w}/git/commits/{main}"),
            &json!({"tree": {"sha": sha('b')}}).to_string(),
        )
        .on(
            "-X POST repos/hhenson/hgl-project/git/trees",
            &json!({"sha": sha('d')}).to_string(),
        );
    match tip {
        Some((tip, parents, tree)) => gh
            .on(
                "git/ref/heads/",
                &json!({"object": {"sha": tip}}).to_string(),
            )
            .on(
                &format!("{w}/git/commits/{tip}"),
                &json!({"parents": parents, "tree": {"sha": tree}}).to_string(),
            ),
        None => gh.fail("git/ref/heads/", "gh: Not Found (HTTP 404)"),
    }
}

#[tokio::test]
async fn a_new_branch_gets_one_commit_on_main_that_sets_only_the_gitlinks() {
    let gh = commit_script(None)
        .on(
            "-X POST repos/hhenson/hgl-project/git/commits",
            &json!({"sha": sha('e')}).to_string(),
        )
        .on("-X POST repos/hhenson/hgl-project/git/refs", "{}");
    let published = GithubForge::new(&gh, OWNER)
        .publish_gitlink_commit(REPO, &pin_commit())
        .await
        .unwrap();
    assert_eq!(published.head, sha('e'));
    assert!(!published.reused);
    let sent = inputs(&gh);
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
        json!({"message": "Pin the compiler", "tree": sha('d'), "parents": [sha('a')]})
    );
    assert_eq!(
        by("git/refs"),
        json!({"ref": "refs/heads/codex/pins-compiler-cccccccc", "sha": sha('e')})
    );
}

/// r5's F7 at b8b0ef2b on #257: a branch an earlier attempt made (its pull request's
/// creation failed) is reused when its tip is the commit a sync would make: one commit on
/// `main`, only the gitlinks changed, each at the commit wanted. Anything else is not.
#[tokio::test]
async fn a_branch_made_earlier_is_reused_only_when_it_is_the_commit_wanted() {
    let tip = sha('f');
    let tree = sha('d');
    for (parents, actual_tree, reused) in [
        (json!([{"sha": sha('a')}]), tree.clone(), true),
        (json!([{"sha": sha('a')}]), sha('9'), false),
        (json!([{"sha": sha('8')}]), tree.clone(), false),
        (
            json!([{"sha": sha('a')}, {"sha": sha('8')}]),
            tree.clone(),
            false,
        ),
    ] {
        let gh = commit_script(Some((&tip, parents, &actual_tree)))
            .on(
                "-X POST repos/hhenson/hgl-project/git/commits",
                &json!({"sha": sha('e')}).to_string(),
            )
            .on("-X PATCH", "{}");
        let published = GithubForge::new(&gh, OWNER)
            .publish_gitlink_commit(REPO, &pin_commit())
            .await
            .unwrap();
        assert_eq!(published.reused, reused);
        assert_eq!(published.head, if reused { tip.clone() } else { sha('e') });
        let made = gh
            .calls()
            .iter()
            .any(|c| c.contains("-X POST") && c.contains("git/commits"));
        assert_eq!(made, !reused, "a reused branch makes no commit");
    }
}

#[tokio::test]
async fn a_branch_left_behind_is_moved_as_a_fast_forward_never_forced() {
    let moved = commit_script(Some((&sha('f'), json!([{"sha": sha('8')}]), &sha('9'))))
        .on(
            "-X POST repos/hhenson/hgl-project/git/commits",
            &json!({"sha": sha('e')}).to_string(),
        )
        .on("-X PATCH", "{}");
    GithubForge::new(&moved, OWNER)
        .publish_gitlink_commit(REPO, &pin_commit())
        .await
        .unwrap();
    let patch = inputs(&moved)
        .into_iter()
        .find(|(c, _)| c.contains("-X PATCH") && c.contains("git/refs/heads/"))
        .expect("the branch is moved, not made again");
    assert_eq!(patch.1, json!({"sha": sha('e'), "force": false}));
    assert!(!moved.calls().iter().any(|c| c.contains("git/refs ")));
    // One that does not fast-forward (a newer tip): refused, not overwritten.
    let newer = commit_script(Some((&sha('f'), json!([{"sha": sha('8')}]), &sha('9'))))
        .on(
            "-X POST repos/hhenson/hgl-project/git/commits",
            &json!({"sha": sha('e')}).to_string(),
        )
        .fail("-X PATCH", "gh: Update is not a fast forward (HTTP 422)");
    let e = GithubForge::new(&newer, OWNER)
        .publish_gitlink_commit(REPO, &pin_commit())
        .await
        .unwrap_err();
    assert!(e.to_string().contains("does not fast-forward"), "{e}");
    assert!(!newer.calls().iter().any(|c| c.contains("git/refs ")));
}

#[tokio::test]
async fn a_failure_reading_the_branch_stops_the_publication_before_any_ref_write() {
    let gh = commit_script(None).on(
        "-X POST repos/hhenson/hgl-project/git/commits",
        &json!({"sha": sha('e')}).to_string(),
    );
    // The branch read fails with something other than "not there".
    gh.rules
        .lock()
        .unwrap()
        .retain(|r| !r.0.contains("git/ref/heads/"));
    let gh = gh.fail("git/ref/heads/", "gh: Server Error (HTTP 502)");
    assert!(
        GithubForge::new(&gh, OWNER)
            .publish_gitlink_commit(REPO, &pin_commit())
            .await
            .is_err()
    );
    assert!(
        !gh.calls()
            .iter()
            .any(|c| c.contains("-X POST") && (c.contains("git/commits") || c.contains("git/refs"))),
        "{:?}",
        gh.calls()
    );
}

// ---- the branch merge

fn merge_of() -> BranchMerge {
    BranchMerge {
        branch: "codex/q1-x".into(),
        commit: sha('a'),
        message: "Train merge".into(),
    }
}

#[tokio::test]
async fn a_commit_is_merged_into_a_branch_and_the_merge_commit_returned() {
    let gh = FakeGh::default().on("-X POST", &json!({"sha": sha('e')}).to_string());
    let outcome = GithubForge::new(&gh, OWNER)
        .merge_into_branch(REPO, &merge_of())
        .await
        .unwrap();
    assert_eq!(outcome, BranchMergeOutcome::Merged { commit: sha('e') });
    let sent = &inputs(&gh)[0];
    assert!(
        sent.0
            .contains(&format!("-X POST repos/{OWNER}/{REPO}/merges"))
    );
    assert_eq!(
        sent.1,
        json!({"base": "codex/q1-x", "head": sha('a'), "commit_message": "Train merge"})
    );
}

#[tokio::test]
async fn a_refused_branch_merge_writes_nothing_and_a_broken_answer_is_an_error() {
    for refusal in [
        "gh: Not Found (HTTP 404)",
        "gh: Conflict (HTTP 409)",
        "gh: Unprocessable (HTTP 422)",
    ] {
        let gh = FakeGh::default().fail("-X POST", refusal);
        let outcome = GithubForge::new(&gh, OWNER)
            .merge_into_branch(REPO, &merge_of())
            .await
            .unwrap();
        assert_eq!(outcome, BranchMergeOutcome::Refused, "{refusal}");
        assert_eq!(writes(&gh), 1);
    }
    // Already contained: an empty answer.
    let gh = FakeGh::default().on("-X POST", "");
    assert_eq!(
        GithubForge::new(&gh, OWNER)
            .merge_into_branch(REPO, &merge_of())
            .await
            .unwrap(),
        BranchMergeOutcome::Refused
    );
    for broken in ["not json", "{}", r#"{"sha":"short"}"#] {
        let gh = FakeGh::default().on("-X POST", broken);
        assert!(
            GithubForge::new(&gh, OWNER)
                .merge_into_branch(REPO, &merge_of())
                .await
                .is_err(),
            "{broken}"
        );
    }
    let gh = FakeGh::default().fail("-X POST", "gh: Server Error (HTTP 502)");
    assert!(
        GithubForge::new(&gh, OWNER)
            .merge_into_branch(REPO, &merge_of())
            .await
            .is_err()
    );
    let gh = FakeGh::default().fail("-X POST", "gh: API rate limit exceeded (HTTP 403)");
    let e = GithubForge::new(&gh, OWNER)
        .merge_into_branch(REPO, &merge_of())
        .await
        .unwrap_err();
    assert!(matches!(e, Error::RateLimited(_)), "{e}");
}

// ---- who may call, and the guard

/// A forge with a held GitHub writes nothing: every write entry checks the hold right
/// before it. (Scripted: no hub here; the hub-backed case is in `live_tests::forge_write`.)
#[tokio::test]
async fn an_unguarded_hub_less_guard_passes_every_write_through() {
    let gh = FakeGh::default().on("-X POST", r#"{"number":3,"created_at":"x"}"#);
    let forge = GithubForge::new(&gh, OWNER);
    let guarded = Guarded::new(&forge, Guard::new(None, None));
    guarded
        .open_pull_request(REPO, &request(false))
        .await
        .unwrap();
    assert_eq!(writes(&gh), 1);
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
