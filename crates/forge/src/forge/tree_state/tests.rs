//! A fleet of one GitHub repository (`alpha`) and one Forgejo repository (`beta`): each
//! question goes to its repository's own provider, and the other provider's every call
//! fails (hgl-ai#1224).

use std::sync::Arc;

use serde_json::{Value, json};

use super::*;
use crate::exec::fake::FakeGh;
use crate::forge::http::scripted::Scripted;
use crate::forge::test_transport::CURRENT;
use crate::testutil::{FORGEJO_API, json as fixture, on_forgejo, settings};

const HEAD: &str = "1111111111111111111111111111111111111111";
const OTHER: &str = "2222222222222222222222222222222222222222";

/// `alpha` on GitHub, `beta` on Forgejo.
fn fleet(dir: &std::path::Path) -> Settings {
    let mut s = settings();
    s.repos = vec!["alpha".into(), "beta".into()];
    on_forgejo(&mut s, "beta", dir);
    s
}

/// Every GitHub call fails unless a rule answers it.
fn github() -> FakeGh {
    FakeGh::default().fail("", "gh: Not Found (HTTP 404)")
}

fn github_pr(s: &Settings, number: u64, state: &str, merged: bool) -> String {
    let mut pr = fixture("pr-open.json");
    pr["number"] = number.into();
    pr["state"] = state.into();
    pr["merged"] = merged.into();
    pr["head"]["sha"] = HEAD.into();
    pr["head"]["repo"]["full_name"] = s.full("alpha").into();
    pr.to_string()
}

fn forgejo_pr(s: &Settings, number: u64, state: &str, merged: bool) -> Value {
    json!({
        "number": number, "state": state, "merged": merged, "mergeable": false,
        "draft": false, "merge_commit_sha": null, "title": "t", "body": "",
        "head": {"ref": "b", "sha": HEAD, "repo": {"full_name": s.full("beta")}},
        "base": {"ref": "main", "repo": {"full_name": s.full("beta")}},
    })
}

/// Rules ahead of the catch-all failure: the first matching rule answers.
fn answering(rules: &[(String, String)]) -> FakeGh {
    let mut gh = FakeGh::default();
    for (pattern, out) in rules {
        gh = gh.on(pattern, out);
    }
    gh.fail("", "gh: Not Found (HTTP 404)")
}

fn only_alpha(gh: &FakeGh, s: &Settings) {
    let calls = gh.calls();
    assert!(!calls.is_empty());
    let alpha = format!("repos/{}/", s.full("alpha"));
    assert!(calls.iter().all(|c| c.contains(&alpha)), "{calls:?}");
}

fn only_beta(forgejo: &Scripted, s: &Settings) {
    let calls = forgejo.calls();
    assert!(!calls.is_empty());
    let beta = format!("repos/{}/", s.full("beta"));
    assert!(calls.iter().all(|c| c.starts_with(&beta)), "{calls:?}");
}

/// Acceptance: a closed task on each provider reads as closed, the other provider failing
/// every call; issue #5 and pull request #6 of each.
#[tokio::test]
async fn a_closed_task_on_each_provider_is_closed() {
    let dir = tempfile::tempdir().unwrap();
    let s = fleet(dir.path());
    let alpha = s.full("alpha");
    let beta = s.full("beta");
    let gh = answering(&[
        (
            format!("repos/{alpha}/issues/5"),
            json!({"number": 5, "state": "closed"}).to_string(),
        ),
        (
            format!("repos/{alpha}/pulls/6"),
            github_pr(&s, 6, "closed", true),
        ),
    ]);
    let forgejo = Arc::new(
        Scripted::new(FORGEJO_API)
            .ok(
                &format!("repos/{beta}/issues/5"),
                &json!({"number": 5, "state": "closed", "pull_request": null}).to_string(),
            )
            .ok(
                &format!("repos/{beta}/pulls/6"),
                &forgejo_pr(&s, 6, "closed", true).to_string(),
            ),
    );
    CURRENT
        .scope(forgejo.clone(), async {
            for repo in ["alpha", "beta"] {
                assert!(is_closed(&gh, &s, repo, 5, false).await.unwrap(), "{repo}");
                assert!(is_closed(&gh, &s, repo, 6, true).await.unwrap(), "{repo}");
            }
        })
        .await;
    only_alpha(&gh, &s);
    only_beta(&forgejo, &s);
}

/// A provider that cannot answer is an error (the caller keeps the tree); open is open.
#[tokio::test]
async fn no_answer_is_an_error_and_open_is_open() {
    let dir = tempfile::tempdir().unwrap();
    let s = fleet(dir.path());
    let beta = s.full("beta");
    let forgejo = Arc::new(
        Scripted::new(FORGEJO_API)
            .status(&format!("repos/{beta}/issues/5"), 500)
            .status(&format!("repos/{beta}/issues/7"), 404)
            .ok(
                &format!("repos/{beta}/pulls/6"),
                &forgejo_pr(&s, 6, "open", false).to_string(),
            ),
    );
    let gh = github();
    CURRENT
        .scope(forgejo.clone(), async {
            assert!(is_closed(&gh, &s, "alpha", 5, false).await.is_err());
            assert!(is_closed(&gh, &s, "alpha", 6, true).await.is_err());
            assert!(is_closed(&gh, &s, "beta", 5, false).await.is_err());
            assert!(is_closed(&gh, &s, "beta", 7, false).await.is_err());
            assert!(!is_closed(&gh, &s, "beta", 6, true).await.unwrap());
            assert!(pull_state(&gh, &s, "alpha", 6).await.is_err());
            assert!(merged_pulls_holding(&gh, &s, "alpha", HEAD).await.is_err());
        })
        .await;
    only_alpha(&gh, &s);
    only_beta(&forgejo, &s);
}

/// The clean-only removal's reads, on each provider: a pull request's state and the merged
/// pull requests holding a commit.
#[tokio::test]
async fn pull_reads_on_each_provider() {
    let dir = tempfile::tempdir().unwrap();
    let s = fleet(dir.path());
    let alpha = s.full("alpha");
    let beta = s.full("beta");
    let commit_pull = |number: u64, merged_at: Option<&str>| json!({"number": number, "merged_at": merged_at, "head": {"sha": HEAD}});
    let gh = answering(&[
        (
            format!("repos/{alpha}/commits/{HEAD}/pulls?per_page=100"),
            format!(
                "HTTP/1.1 200 OK\r\n\r\n{}",
                json!([
                    commit_pull(8, Some("2026-12-01T08:00:00Z")),
                    commit_pull(9, None)
                ])
            ),
        ),
        (
            format!("repos/{alpha}/pulls/8"),
            github_pr(&s, 8, "closed", true),
        ),
        (
            format!("repos/{alpha}/pulls/9"),
            github_pr(&s, 9, "closed", false),
        ),
        (
            format!("repos/{alpha}/pulls/10"),
            github_pr(&s, 10, "open", false),
        ),
    ]);
    let mut other = forgejo_pr(&s, 7, "closed", true);
    other["head"]["sha"] = OTHER.into();
    let closed = json!([
        other,
        forgejo_pr(&s, 8, "closed", true),
        forgejo_pr(&s, 9, "closed", false),
    ]);
    let forgejo = Arc::new(
        Scripted::new(FORGEJO_API)
            .page(
                &format!("repos/{beta}/pulls?state=closed&limit=50"),
                &closed.to_string(),
                3,
                None,
            )
            .ok(
                &format!("repos/{beta}/pulls/8"),
                &forgejo_pr(&s, 8, "closed", true).to_string(),
            )
            .ok(
                &format!("repos/{beta}/pulls/9"),
                &forgejo_pr(&s, 9, "closed", false).to_string(),
            )
            .ok(
                &format!("repos/{beta}/pulls/10"),
                &forgejo_pr(&s, 10, "open", false).to_string(),
            ),
    );
    let merged = PullState::Merged { head: HEAD.into() };
    CURRENT
        .scope(forgejo.clone(), async {
            for repo in ["alpha", "beta"] {
                let pulls = merged_pulls_holding(&gh, &s, repo, HEAD).await.unwrap();
                let want = MergedPull {
                    number: 8,
                    head: HEAD.into(),
                };
                assert_eq!(pulls, [want], "{repo}");
                assert_eq!(pull_state(&gh, &s, repo, 8).await.unwrap(), merged);
                assert_eq!(
                    pull_state(&gh, &s, repo, 9).await.unwrap(),
                    PullState::Closed
                );
                assert_eq!(
                    pull_state(&gh, &s, repo, 10).await.unwrap(),
                    PullState::Open
                );
            }
        })
        .await;
    only_alpha(&gh, &s);
    only_beta(&forgejo, &s);
}
