//! Slice 2b's shared per-repository cases (`conformance_2b::cases`, #871) run unchanged
//! against the Forgejo provider over its scripted transport (#832 PR 2).

use super::*;
use crate::forge::conformance_2b::cases;

// The cases' own commits.
const C_HEAD: &str = "1111111111111111111111111111111111111111";
const C_OTHER: &str = "2222222222222222222222222222222222222222";
const C_MAIN: &str = "3333333333333333333333333333333333333333";

fn pull(number: u64, branch: &str, head: &str, repo: &str, extra: Value) -> Value {
    let mut p = json!({
        "number": number, "state": "open", "draft": false, "merged": false,
        "head": {"ref": branch, "sha": head, "repo": {"full_name": repo}},
        "base": {"ref": "main", "repo": {"full_name": "org-alpha/alpha"}},
        "body": "", "html_url": format!("{WEB}/org-alpha/alpha/pulls/{number}")
    });
    if let (Some(p), Value::Object(extra)) = (p.as_object_mut(), extra) {
        p.extend(extra);
    }
    p
}

#[tokio::test]
async fn forgejo_2b_issue_reads_an_item_or_none() {
    let fx = forgejo(
        script()
            .ok(
                &format!("{R}/issues/5"),
                &json!({"number": 5, "state": "open", "pull_request": null,
                        "labels": [{"name": "ready"}]})
                .to_string(),
            )
            .ok(
                &format!("{R}/issues/6"),
                &json!({"number": 6, "state": "open", "pull_request": {"merged": false},
                        "labels": []})
                .to_string(),
            )
            .status(&format!("{R}/issues/7"), 404),
    );
    cases::issue_reads_an_item_or_none(&fx.f).await;
}

#[tokio::test]
async fn forgejo_2b_branch_pulls() {
    let open = json!([
        pull(3, "b", C_HEAD, "org-alpha/alpha", json!({})),
        pull(4, "b", C_OTHER, "org-fork/alpha", json!({})),
    ]);
    let closed = json!([
        pull(
            8,
            "b",
            C_HEAD,
            "org-alpha/alpha",
            json!({"state": "closed", "merged": true})
        ),
        pull(
            9,
            "b",
            C_OTHER,
            "org-alpha/alpha",
            json!({"state": "closed", "merged": false})
        ),
    ]);
    // B1: this repository's pull requests in the asked state.
    let fx = forgejo(
        script()
            .page(
                &format!("{R}/pulls?state=open&limit=50"),
                &open.to_string(),
                2,
                None,
            )
            .page(
                &format!("{R}/pulls?state=closed&limit=50"),
                &closed.to_string(),
                2,
                None,
            ),
    );
    cases::branch_pulls_keep_this_repository_and_the_asked_state(&fx.f).await;

    // B2: two pages, #3 on the second.
    let p2 = format!("{API}/{R}/pulls?state=open&limit=50&page=2");
    let first = json!([pull(10, "other", C_OTHER, "org-alpha/alpha", json!({}))]);
    let second = json!([pull(3, "b", C_HEAD, "org-alpha/alpha", json!({}))]);
    let fx = forgejo(
        script()
            .page(
                &format!("{R}/pulls?state=open&limit=50"),
                &first.to_string(),
                2,
                Some(&p2),
            )
            .page(&p2[API.len() + 1..], &second.to_string(), 2, None),
    );
    cases::branch_pulls_read_every_page(&fx.f).await;

    // B3: the second page fails.
    let fx = forgejo(
        script()
            .page(
                &format!("{R}/pulls?state=open&limit=50"),
                &first.to_string(),
                2,
                Some(&p2),
            )
            .status(&p2[API.len() + 1..], 500),
    );
    cases::branch_pulls_refuse_a_failed_page(&fx.f).await;
}

#[tokio::test]
async fn forgejo_2b_open_pulls() {
    let rows = json!([
        pull(3, "b", C_HEAD, "org-alpha/alpha", json!({})),
        pull(4, "c", C_OTHER, "org-alpha/alpha", json!({"draft": true})),
    ]);
    let fx = forgejo(script().page(
        &format!("{R}/pulls?state=open&limit=50"),
        &rows.to_string(),
        2,
        None,
    ));
    cases::open_pulls_list_every_open_pull(&fx.f).await;

    let mut headless = pull(3, "b", C_HEAD, "org-alpha/alpha", json!({}));
    headless["head"].as_object_mut().unwrap().remove("sha");
    let fx = forgejo(script().page(
        &format!("{R}/pulls?state=open&limit=50"),
        &json!([headless]).to_string(),
        1,
        None,
    ));
    cases::open_pulls_refuse_a_row_without_identity(&fx.f).await;
}

#[tokio::test]
async fn forgejo_2b_pull_identity_account_and_comments() {
    let mut seven = pr(7, C_HEAD);
    seven["user"] = json!({"login": "fleet"});
    let fx = forgejo(script().ok(&format!("{R}/pulls/7"), &seven.to_string()));
    cases::pull_identity_names_author_and_base(&fx.f).await;

    let mut eight = pr(8, C_HEAD);
    eight["user"] = json!({"login": "fleet"});
    let fx = forgejo(script().ok(&format!("{R}/pulls/7"), &eight.to_string()));
    cases::pull_identity_refuses_another_number(&fx.f).await;

    let fx = forgejo(script().ok("user", &json!({"login": "fleet"}).to_string()));
    cases::account_names_the_acting_login(&fx.f).await;

    let comment = |id: Option<u64>| {
        let mut c = json!({"user": {"login": "fleet"}, "body": "x",
                           "created_at": "2026-12-03T10:00:00Z", "updated_at": "2026-12-03T10:00:00Z"});
        if let Some(id) = id {
            c["id"] = json!(id);
        }
        c
    };
    let fx = forgejo(
        script()
            .page(
                &format!("{R}/issues/9/comments?limit=50"),
                &json!([comment(Some(11)), comment(Some(12))]).to_string(),
                2,
                None,
            )
            .page(
                &format!("{R}/issues/10/comments?limit=50"),
                &json!([comment(None)]).to_string(),
                1,
                None,
            ),
    );
    cases::comment_records_are_complete_or_an_error(&fx.f).await;
}

fn status_page(sha: Option<&str>, ok: bool) -> String {
    let mut page = json!({"total_count": 1, "statuses": [
        {"id": 1, "context": "ci", "status": if ok { "success" } else { "failure" }}
    ]});
    if let Some(sha) = sha {
        page["sha"] = json!(sha);
    }
    page.to_string()
}

/// Forgejo has statuses only, no check runs: the run-side scenarios of K1 and K2 are the
/// same status pages naming another commit or none.
#[tokio::test]
async fn forgejo_2b_checks_name_their_commit() {
    let url = format!("{R}/commits/{C_HEAD}/status?limit=50&page=1");
    let ok = forgejo(script().ok(&url, &status_page(Some(C_HEAD), true)));
    let elsewhere = forgejo(script().ok(&url, &status_page(Some(C_OTHER), true)));
    let elsewhere2 = forgejo(script().ok(&url, &status_page(Some(C_OTHER), true)));
    cases::checks_are_of_the_asked_head(&ok.f, &elsewhere.f, &elsewhere2.f).await;
    let unnamed = forgejo(script().ok(&url, &status_page(None, true)));
    let unnamed2 = forgejo(script().ok(&url, &status_page(None, true)));
    cases::checks_must_name_their_commit(&unnamed.f, &unnamed2.f).await;
}

/// T1: the open list's second page fails; no evidence is returned.
#[tokio::test]
async fn forgejo_2b_open_pull_evidence_refuses_a_partial_list() {
    let p2 = format!("{API}/{R}/pulls?state=open&limit=50&page=2");
    let fx = forgejo(
        script()
            .page(
                &format!("{R}/pulls?state=open&limit=50"),
                &json!([pull(1, "a", C_HEAD, "org-alpha/alpha", json!({}))]).to_string(),
                2,
                Some(&p2),
            )
            .status(&p2[API.len() + 1..], 500),
    );
    cases::open_pull_evidence_refuses_a_partial_list(&fx.f).await;
}

/// C1 (shared, unchanged) for Forgejo. C2 does not apply until #919. A verified,
/// train-headlined head by a note author is still not taken for the train's own merge,
/// because Forgejo cannot say the forge made it (PC-12; architect ruling on #832).
#[tokio::test]
async fn forgejo_2b_head_commit_reads_a_commit_or_none() {
    let commit = |verification: Value| {
        json!({"sha": C_HEAD, "author": {"login": "fleet"},
               "commit": {"message": format!("Train merge for #1 (own {C_OTHER})\n\nbody"),
                          "verification": verification},
               "parents": [{"sha": C_MAIN}, {"sha": "4".repeat(40)}]})
        .to_string()
    };
    let url = format!("{R}/git/commits/{C_HEAD}?stat=false&verification=true&files=false");
    let none = format!("{R}/git/commits/{C_OTHER}?stat=false&verification=true&files=false");
    let unsigned = json!({"verified": false, "reason": "gpg.error.not_signed_commit"});
    let fx = forgejo(script().ok(&url, &commit(unsigned)).status(&none, 404));
    cases::head_commit_reads_a_commit_or_none(&fx.f).await;
    let read = fx.f.head_commit("alpha", C_HEAD).await.unwrap().unwrap();
    assert_eq!(
        (read.signature_valid, read.signed_by_forge),
        (Some(false), None)
    );

    // Verified, train-headlined, by a note author: still not the train's merge.
    let signed = json!({"verified": true, "reason": "", "signer": {"name": "x", "email": "x@x"}});
    let fx = forgejo(script().ok(&url, &commit(signed)));
    let read = fx.f.head_commit("alpha", C_HEAD).await.unwrap().unwrap();
    assert_eq!(
        (read.signature_valid, read.signed_by_forge),
        (Some(true), None)
    );
    let authors = ["fleet".to_owned()];
    assert!(crate::table::TrainMerge::from_head(&read, 1, C_HEAD, &authors).is_none());
    // The same head with the forge's signature would be recognised: the refusal above is
    // the missing forge fact alone.
    let forged = crate::forge::HeadCommit {
        signed_by_forge: Some(true),
        ..read
    };
    assert!(crate::table::TrainMerge::from_head(&forged, 1, C_HEAD, &authors).is_some());
}
