//! The Forgejo provider (slice 3a) over a scripted transport: the shared conformance cases
//! of `super::conformance`, run unchanged where they need only reads, and the provider's own
//! contracts (complete lists, merge-base comparisons, masked errors).

use std::sync::Arc;

use base64::Engine as _;

use super::*;
use crate::forge::LabelAction;
use crate::forge::forgejo::ForgejoForge;
use crate::forge::forgejo::transport::scripted::Scripted;

const WEB: &str = "https://forge.example.test/forge";
const API: &str = "https://forge.example.test/forge/api/v1";
const R: &str = "repos/org-alpha/alpha";
const TOKEN: &str = "tok-forgejo-read";
const Q: &str = "stat=false&verification=false&files=false";

fn resolved() -> ResolvedRepo {
    ResolvedRepo::new(
        "alpha",
        ForgeProvider::Forgejo,
        "org-alpha",
        WEB,
        API,
        format!("{WEB}/org-alpha/alpha.git"),
    )
}

struct Fx {
    t: Arc<Scripted>,
    f: ForgejoForge,
    _dir: tempfile::TempDir,
}

fn forgejo(t: Scripted) -> Fx {
    let dir = tempfile::tempdir().unwrap();
    let tok = write_secret_file(dir.path(), "forgejo.tok", TOKEN);
    let t = Arc::new(t);
    let f = ForgejoForge::with_transport(
        t.clone(),
        resolved(),
        RoleCredential {
            role: Some("coordinator".into()),
            token_file: Some(tok),
            landing_token_file: None,
        },
    )
    .unwrap();
    Fx { t, f, _dir: dir }
}

fn script() -> Scripted {
    Scripted::new(API)
}

fn pr(number: u64, head: &str) -> Value {
    json!({
        "number": number, "state": "open", "merged": false, "mergeable": true, "draft": false,
        "merge_commit_sha": null, "title": "A change", "body": "Closes #12",
        "html_url": format!("{WEB}/org-alpha/alpha/pulls/{number}"),
        "head": {"ref": "codex/q7", "sha": head, "repo": {"full_name": "org-alpha/alpha"}},
        "base": {"ref": "main", "sha": MAIN, "repo": {"full_name": "org-alpha/alpha"}},
        "labels": [{"name": "tier-2"}], "user": {"login": "octo"},
        "changed_files": 2, "additions": 3, "deletions": 1, "merged_at": null,
        "merge_base": MAIN
    })
}

fn branch(sha: &str) -> String {
    json!({"name": "main", "commit": {"id": sha}}).to_string()
}

fn commit(sha: &str, parents: &[&str]) -> Value {
    json!({"sha": sha, "parents": parents.iter().map(|p| json!({"sha": p})).collect::<Vec<_>>()})
}

fn range_url(base: &str, head: &str) -> String {
    format!("{R}/commits?sha={head}&not={base}&{Q}&limit=50")
}

/// A limit-one commit count reply whose body agrees with its count.
trait Counted {
    fn counted(self, from: &str, not: &str, n: usize) -> Self;
}

impl Counted for Scripted {
    fn counted(self, from: &str, not: &str, n: usize) -> Self {
        let body = if n == 0 {
            "[]".to_owned()
        } else {
            json!([commit(from, &[])]).to_string()
        };
        self.reply(&count_url(from, not), 200, &body, Some(n), None)
    }
}

fn count_url(from: &str, not: &str) -> String {
    format!("{R}/commits?sha={from}&not={not}&limit=1&{Q}")
}

fn tree_url(sha: &str, page: usize, recursive: bool) -> String {
    format!(
        "{R}/git/trees/{sha}?per_page=1000&page={page}{}",
        if recursive { "&recursive=true" } else { "" }
    )
}

fn tree(sha: &str, page: usize, total: usize, entries: &[(&str, &str, &str, &str)]) -> String {
    json!({
        "sha": sha, "page": page, "total_count": total, "truncated": false,
        "tree": entries.iter().map(|(path, mode, kind, id)| json!({"path": path, "mode": mode, "type": kind, "sha": id})).collect::<Vec<_>>()
    })
    .to_string()
}

fn sha(c: char) -> String {
    c.to_string().repeat(40)
}

// ---------------------------------------------------------------------------------------
// Shared conformance cases (super::conformance), unchanged
// ---------------------------------------------------------------------------------------

/// PC-1 through the port: a moved head is refused at gate entry and at landing before any
/// write; an advanced `main` is refused the same way. A push after an existing owner
/// approval stops at the dismissal, which this slice cannot make, before any merge.
#[tokio::test]
async fn forgejo_conformance_pc1_moved_head_and_base() {
    let target = LandingTarget::from_full("org-alpha/alpha", 7, HEAD).unwrap();
    let gate = forgejo(
        script()
            .ok(&format!("{R}/pulls/7"), &pr(7, OTHER_HEAD).to_string())
            .ok(&format!("{R}/branches/main"), &branch(MAIN))
            .ok(
                &format!("{R}/git/commits/{OTHER_HEAD}?{Q}"),
                &commit(OTHER_HEAD, &[MAIN]).to_string(),
            ),
    );
    // Seen at the first confirmation: no approval exists yet.
    let race_first = forgejo(
        script()
            .page(&format!("{R}/pulls/7/reviews?limit=50"), "[]", 0, None)
            .ok(&format!("{R}/pulls/7"), &pr(7, OTHER_HEAD).to_string())
            .ok(&format!("{R}/branches/main"), &branch(MAIN)),
    );
    conformance::assert_pc1_moved_head_refused(&gate.f, &race_first.f, &target, MAIN, OTHER_HEAD)
        .await;
    // After the owner's approval at HEAD: the predecessor check passes, then the
    // confirmation before merging sees the push and must dismiss the approval.
    let approval = json!([{
        "id": 42, "state": "APPROVED", "dismissed": false, "commit_id": HEAD,
        "body": merge::APPROVAL_BODY, "user": {"login": "org-alpha"}
    }]);
    let race_after = forgejo(
        script()
            .page(
                &format!("{R}/pulls/7/reviews?limit=50"),
                &approval.to_string(),
                1,
                None,
            )
            .page(&format!("{R}/pulls?state=open&limit=50"), "[]", 0, None)
            .ok(&format!("{R}/pulls/7/reviews/42"), &approval[0].to_string())
            .ok(&format!("{R}/pulls/7"), &pr(7, OTHER_HEAD).to_string())
            .ok(&format!("{R}/branches/main"), &branch(MAIN)),
    );
    // NOT THE SHARED CASE (slice 3c): dismissing that stale approval is a landing write, so
    // the provider cannot satisfy it and the landing stops there, before any merge.
    let err = merge::approve_and_merge_with_forge(
        &race_after.f,
        &target,
        MAIN,
        None,
        None,
        tokio::time::Instant::now() + Duration::from_secs(1),
        Duration::from_millis(10),
    )
    .await
    .unwrap_err();
    assert!(
        matches!(err, Error::Unsupported(ref op) if op == "dismiss_landing_approval"),
        "{err}"
    );

    let moved_main = forgejo(
        script()
            .page(&format!("{R}/pulls/7/reviews?limit=50"), "[]", 0, None)
            .ok(&format!("{R}/pulls/7"), &pr(7, HEAD).to_string())
            .ok(&format!("{R}/branches/main"), &branch(MOVED_MAIN)),
    );
    conformance::assert_pc1_moved_base_refused(&moved_main.f, &target, MAIN).await;

    for fx in [&gate, &race_first, &race_after, &moved_main] {
        assert!(fx.t.all_authenticated());
        assert!(
            fx.t.calls()
                .iter()
                .all(|c| !c.contains("/merge") && !c.contains("dismissals")),
            "a moved head or base must reach no landing write: {:?}",
            fx.t.calls()
        );
    }
}

/// Malformed parents never decode or match; a malformed tree entry never waives builds.
#[tokio::test]
async fn forgejo_conformance_exact_parents_and_malformed_entries() {
    let test_merge = sha('4');
    let fx = forgejo(
        script()
            .ok(
                &format!("{R}/git/commits/{test_merge}?{Q}"),
                &json!({"sha": test_merge, "parents": [{"sha": MAIN}, {"sha": HEAD}, null]})
                    .to_string(),
            )
            .page(
                &range_url(MAIN, HEAD),
                &json!([commit(HEAD, &[MAIN])]).to_string(),
                1,
                None,
            )
            .ok(
                &tree_url(MAIN, 1, true),
                &tree(MAIN, 1, 1, &[("docs/guide.md", "100644", "blob", &sha('a'))]),
            )
            .ok(
                &tree_url(HEAD, 1, true),
                &json!({"sha": HEAD, "page": 1, "total_count": 1,
                        "tree": [{"path": false, "mode": "100644", "type": "blob", "sha": sha('b')}]})
                .to_string(),
            ),
    );
    conformance::assert_malformed_parent_refused(&fx.f, "alpha", &test_merge, MAIN, HEAD).await;
    conformance::assert_malformed_previous_filename_keeps_builds(&fx.f, "alpha", MAIN, HEAD).await;
}

fn statuses(range: std::ops::RangeInclusive<u64>, fail: u64) -> String {
    Value::from(
        range
            .map(|i| {
                json!({"id": i, "context": format!("ctx-{i}"),
                       "status": if i == fail { "failure" } else { "success" }})
            })
            .collect::<Vec<_>>(),
    )
    .to_string()
}

/// Complete evidence: statuses over three pages, a null comment list refused, an incomplete
/// tree listing an incomplete comparison; incomplete pages and missing metadata refused.
#[tokio::test]
async fn forgejo_conformance_complete_and_incomplete_gate_evidence() {
    let st = format!("{R}/commits/{HEAD}/statuses?limit=50");
    let p2 = format!("{API}/{R}/commits/{HEAD}/statuses?limit=50&page=2");
    let p3 = format!("{API}/{R}/commits/{HEAD}/statuses?limit=50&page=3");
    let checks = forgejo(
        script()
            .page(&st, &statuses(1..=50, 0), 101, Some(&p2))
            .page(&p2[API.len() + 1..], &statuses(51..=100, 0), 101, Some(&p3))
            .page(&p3[API.len() + 1..], &statuses(101..=101, 101), 101, None),
    );
    let reviews =
        json!([{"id": 9, "comments_count": 1, "state": "COMMENT", "user": {"login": "r5"}}]);
    let threads = forgejo(
        script()
            .page(
                &format!("{R}/pulls/7/reviews?limit=50"),
                &reviews.to_string(),
                1,
                None,
            )
            .ok(&format!("{R}/pulls/7/reviews/9/comments"), "null"),
    );
    let capped = forgejo(
        script()
            .page(
                &range_url(MAIN, HEAD),
                &json!([commit(HEAD, &[MAIN])]).to_string(),
                1,
                None,
            )
            .ok(
                &tree_url(MAIN, 1, true),
                &tree(MAIN, 1, 3, &[("a", "100644", "blob", &sha('a'))]),
            )
            .ok(&tree_url(MAIN, 2, true), &tree(MAIN, 2, 3, &[])),
    );
    // STUBBED SLOT (#829 comment 28725, item 1): TierComparisonLimit is GitHub's 300-file
    // comparison cap, which Forgejo does not have. Forgejo's `compare_diff_stats` answers
    // from a matching pull request or is `cannot satisfy`
    // (`diff_stats_from_the_matching_pull_request`). The stub fills only that slot.
    let stub = StubForge::ready();
    *stub.compare_diff_stats_res.lock().unwrap() = Err(Error::TierComparisonLimit);
    conformance::assert_complete_gate_evidence(
        &checks.f, &threads.f, &capped.f, &capped.f, &stub, "alpha",
    )
    .await;

    let empty_cont = forgejo(
        script()
            .page(&st, &statuses(1..=50, 0), 60, Some(&p2))
            .page(&p2[API.len() + 1..], "[]", 60, None),
    );
    let short_total = forgejo(script().page(&st, &statuses(1..=2, 0), 3, None));
    let no_count = forgejo(script().ok(&format!("{R}/pulls/7/reviews?limit=50"), "[]"));
    let mut no_body = pr(7, HEAD);
    no_body.as_object_mut().unwrap().remove("body");
    let no_issue_meta = forgejo(script().ok(&format!("{R}/pulls/7"), &no_body.to_string()));
    conformance::assert_incomplete_pages_rejected(
        &empty_cont.f,
        &short_total.f,
        &no_count.f,
        &no_issue_meta.f,
        "alpha",
    )
    .await;
}

/// A continuation to a foreign origin or outside the API base's path stops after one request.
#[tokio::test]
async fn forgejo_conformance_foreign_and_out_of_prefix_continuations_rejected() {
    let files = json!([{"filename": "a.rs", "status": "changed"}]).to_string();
    for (label, next) in [
        (
            "foreign origin",
            "https://evil.example.test/forge/api/v1/repos/org-alpha/alpha/pulls/7/files?page=2",
        ),
        (
            "out of prefix",
            "https://forge.example.test/other/api/v1/repos/org-alpha/alpha/pulls/7/files?page=2",
        ),
        (
            "traversal",
            "https://forge.example.test/forge/api/v1/../../admin?page=2",
        ),
    ] {
        let fx = forgejo(
            script()
                .ok(&format!("{R}/pulls/7"), &pr(7, HEAD).to_string())
                .page(
                    &format!("{R}/pulls/7/files?limit=50"),
                    &files,
                    2,
                    Some(next),
                ),
        );
        // The pull request is read first to bind the pages to its head; the count is of
        // requests for the file list, which must stop at its first page.
        let t = fx.t.clone();
        let file_pages = || t.calls().iter().filter(|c| c.contains("/files")).count();
        conformance::assert_continuation_rejected(&fx.f, "alpha", 7, file_pages, label).await;
        assert_eq!(fx.t.calls().len(), 2, "{label}");
    }
}

#[tokio::test]
async fn forgejo_conformance_unsupported_poll_stops_immediately() {
    let fx = forgejo(script());
    conformance::assert_unsupported_poll_stops_immediately(&fx.f, "alpha", 7, "req-1").await;
    assert!(fx.t.calls().is_empty());
}

/// Live isolated JetStream: an entry the provider cannot meet refuses the landing with no
/// write and one alert; a post-merge write the provider cannot make keeps the resumable
/// partial record and alerts once (FORGE-2).
#[tokio::test]
async fn forgejo_conformance_unsupported_refusals_and_alerts_in_jetstream() {
    let Some(h) = crate::live_tests::hub() else {
        return;
    };
    let bus: Bus = crate::live_tests::bus(&h).await;
    let s = without_receipts(settings(), &["alpha"]);
    let owner = s.owner.clone();
    let res = ResolvedRepo::new(
        "alpha",
        ForgeProvider::Forgejo,
        owner.clone(),
        WEB,
        API,
        format!("{WEB}/{owner}/alpha.git"),
    );
    let mk = |t: Scripted| {
        let dir = tempfile::tempdir().unwrap();
        let tok = write_secret_file(dir.path(), "forgejo.tok", TOKEN);
        let t = Arc::new(t);
        let f = ForgejoForge::with_transport(
            t.clone(),
            res.clone(),
            RoleCredential {
                token_file: Some(tok),
                ..RoleCredential::default()
            },
        )
        .unwrap();
        (t, f, dir)
    };
    let full = format!("repos/{owner}/alpha");

    let (t, entry, _d1) =
        mk(Scripted::new(API).unsupported(&format!("{full}/pulls/301"), "fetch_pr"));
    conformance::assert_unsupported_entry_refuses_and_alerts_once(
        &entry,
        &bus,
        &s,
        "alpha",
        301,
        || t.calls().iter().filter(|c| c.contains("/merge")).count(),
    )
    .await;

    let mut merged = pr(303, HEAD);
    merged["state"] = json!("closed");
    merged["merged"] = json!(true);
    merged["merge_commit_sha"] = json!(MERGE_SHA);
    merged["head"]["repo"]["full_name"] = json!(format!("{owner}/alpha"));
    merged["base"]["repo"]["full_name"] = json!(format!("{owner}/alpha"));
    let (_t, post, _d2) = mk(Scripted::new(API)
        .ok(&format!("{full}/pulls/303"), &merged.to_string())
        .ok(&format!("{full}/branches/main"), &branch(MERGE_SHA))
        .page(
            &format!("{full}/issues/303/comments?limit=50"),
            "[]",
            0,
            None,
        ));
    conformance::assert_unsupported_post_merge_preserves_partial_and_alerts_once(
        &post, &bus, &s, "alpha", 303,
    )
    .await;
}

// ---------------------------------------------------------------------------------------
// The provider's own contracts
// ---------------------------------------------------------------------------------------

#[tokio::test]
async fn reads_are_authenticated_and_refused_without_a_credential() {
    let fx = forgejo(script().ok(&format!("{R}/pulls/7"), &pr(7, HEAD).to_string()));
    let got = fx.f.fetch_pr("alpha", 7).await.unwrap();
    assert_eq!(
        (
            got.head.as_str(),
            got.branch.as_str(),
            got.mergeable_state.as_str()
        ),
        (HEAD, "codex/q7", "CLEAN")
    );
    assert_eq!(got.head_repo.as_deref(), Some("org-alpha/alpha"));
    assert_eq!(got.review_tier, Some(2));
    assert!(fx.t.all_authenticated());
    assert_eq!(fx.f.git_read_token(), Some(TOKEN));

    let t = Arc::new(script().ok(&format!("{R}/pulls/7"), &pr(7, HEAD).to_string()));
    let anon =
        ForgejoForge::with_transport(t.clone(), resolved(), RoleCredential::default()).unwrap();
    assert!(matches!(
        anon.fetch_pr("alpha", 7).await,
        Err(Error::Auth(_))
    ));
    assert!(t.calls().is_empty(), "no request without a credential");
}

/// PC-4: an error carries the status and a fixed description, never the reply body or token.
#[tokio::test]
async fn errors_are_bounded_and_carry_no_reply_body() {
    for (status, auth) in [(401, true), (403, true), (500, false), (422, false)] {
        let fx = forgejo(script().status(&format!("{R}/pulls/7"), status));
        let e = fx.f.fetch_pr("alpha", 7).await.unwrap_err();
        let text = e.to_string();
        assert_eq!(matches!(e, Error::Auth(_)), auth, "{text}");
        assert!(text.contains(&status.to_string()), "{text}");
        assert!(
            !text.contains("secret-in-body") && !text.contains(TOKEN),
            "{text}"
        );
    }
    let fx = forgejo(script().status(&format!("{R}/pulls/7"), 429));
    assert!(matches!(
        fx.f.fetch_pr("alpha", 7).await,
        Err(Error::RateLimited(_))
    ));
    let fx = forgejo(script().ok(&format!("{R}/pulls/7.diff"), &"+x\n".repeat(1 << 20)));
    // Within the diff limit.
    assert!(fx.f.pr_diff("alpha", 7).await.is_ok());
}

#[tokio::test]
async fn pull_request_reads_fail_on_malformed_fields() {
    for (field, value) in [
        ("mergeable", json!("yes")),
        ("draft", json!("no")),
        ("merge_commit_sha", json!("abc")),
        ("state", json!("merged")),
    ] {
        let mut v = pr(7, HEAD);
        v[field] = value;
        let fx = forgejo(script().ok(&format!("{R}/pulls/7"), &v.to_string()));
        assert!(fx.f.fetch_pr("alpha", 7).await.is_err(), "{field}");
    }
    let mut v = pr(7, HEAD);
    v["mergeable"] = json!(false);
    let fx = forgejo(script().ok(&format!("{R}/pulls/8"), &v.to_string()));
    assert!(
        fx.f.fetch_pr("alpha", 8).await.is_err(),
        "a different number"
    );
    v["number"] = json!(8);
    let fx = forgejo(script().ok(&format!("{R}/pulls/8"), &v.to_string()));
    assert_eq!(
        fx.f.fetch_pr("alpha", 8).await.unwrap().mergeable_state,
        "DIRTY"
    );
    // Architect Q4: not yet computed, and closed or merged, are not known.
    let mut pending = pr(8, HEAD);
    pending["mergeable"] = json!(null);
    let mut merged = pr(8, HEAD);
    merged["state"] = json!("closed");
    merged["merged"] = json!(true);
    merged["mergeable"] = json!(false);
    merged["merge_commit_sha"] = json!(MERGE_SHA);
    for v in [pending, merged] {
        let fx = forgejo(script().ok(&format!("{R}/pulls/8"), &v.to_string()));
        let got = fx.f.fetch_pr("alpha", 8).await.unwrap();
        assert_eq!(
            (got.mergeable, got.mergeable_state.as_str()),
            (None, "UNKNOWN")
        );
    }
}

/// Comparisons start at the unique best common ancestor: a branch that merged `main`
/// compares against the merged `main` commit, not its old branch point.
#[tokio::test]
async fn comparisons_use_the_merge_base_and_exact_trees() {
    let (old, merged_main, b1, merge, head) = (sha('1'), sha('2'), sha('3'), sha('5'), HEAD);
    let range = json!([
        commit(head, &[&merge]),
        commit(&merge, &[&b1, &merged_main]),
        commit(&b1, &[&old]),
    ]);
    let base_tree = tree(
        &merged_main,
        1,
        4,
        &[
            ("docs", "040000", "tree", &sha('d')),
            ("docs/a.md", "100644", "blob", &sha('a')),
            ("gone.rs", "100644", "blob", &sha('b')),
            ("run.sh", "100644", "blob", &sha('c')),
        ],
    );
    let head_tree = tree(
        head,
        1,
        4,
        &[
            ("docs", "040000", "tree", &sha('e')),
            ("docs/a.md", "100644", "blob", &sha('f')),
            ("new.rs", "100644", "blob", &sha('6')),
            ("run.sh", "100755", "blob", &sha('c')),
        ],
    );
    let fx = forgejo(
        script()
            .page(&range_url(MAIN, head), &range.to_string(), 3, None)
            .counted(&old, &merged_main, 0)
            .counted(&merged_main, &old, 7)
            .ok(&tree_url(&merged_main, 1, true), &base_tree)
            .ok(&tree_url(head, 1, true), &head_tree),
    );
    let files = fx.f.compare_files("alpha", MAIN, head).await.unwrap();
    assert_eq!(files, ["docs/a.md", "gone.rs", "new.rs", "run.sh"]);
    let changes = fx.f.compare_changes("alpha", MAIN, head).await.unwrap();
    let statuses: Vec<_> = changes
        .iter()
        .map(|c| (c.path.as_str(), c.status.as_str()))
        .collect();
    assert_eq!(
        statuses,
        [
            ("docs/a.md", "modified"),
            ("gone.rs", "removed"),
            ("new.rs", "added"),
            ("run.sh", "changed")
        ]
    );
    assert!(
        !fx.t
            .calls()
            .iter()
            .any(|c| c.contains(&format!("git/trees/{old}"))),
        "the old branch point is not the merge base"
    );

    // A criss-cross (two best common ancestors) is not a complete comparison.
    let cross = forgejo(
        script()
            .page(&range_url(MAIN, head), &range.to_string(), 3, None)
            .counted(&old, &merged_main, 2)
            .counted(&merged_main, &old, 7),
    );
    assert!(matches!(
        cross.f.compare_files("alpha", MAIN, head).await,
        Err(Error::IncompleteComparison(_))
    ));

    // `head` already on `main`: nothing changed, no tree read.
    let on_main = forgejo(script().page(&range_url(MAIN, head), "[]", 0, None));
    assert!(
        on_main
            .f
            .compare_files("alpha", MAIN, head)
            .await
            .unwrap()
            .is_empty()
    );
    assert_eq!(on_main.t.calls().len(), 1);

    // Not a commit: refused before any request.
    let fx = forgejo(script());
    assert!(fx.f.compare_files("alpha", "main", head).await.is_err());
    assert!(fx.t.calls().is_empty());
}

/// Commit ranges, ancestry and behind counts come from `commits?sha=&not=` with its total.
#[tokio::test]
async fn ranges_ancestry_and_behind_counts() {
    let p2 = format!("{API}/{}&page=2", range_url(MAIN, HEAD));
    let fx = forgejo(
        script()
            .page(
                &range_url(MAIN, HEAD),
                &json!([commit(HEAD, &[&sha('9')])]).to_string(),
                2,
                Some(&p2),
            )
            .page(
                &p2[API.len() + 1..],
                &json!([commit(&sha('9'), &[MAIN])]).to_string(),
                2,
                None,
            )
            .counted(MAIN, HEAD, 0)
            .counted(HEAD, MAIN, 3)
            .status(&count_url(OTHER_HEAD, MAIN), 404),
    );
    let got = fx.f.unlanded_commits("alpha", MAIN, HEAD).await.unwrap();
    assert_eq!(got, BTreeSet::from([HEAD.to_owned(), sha('9')]));
    assert!(fx.f.is_ancestor("alpha", MAIN, HEAD).await.unwrap());
    assert!(!fx.f.is_ancestor("alpha", HEAD, MAIN).await.unwrap());
    assert!(!fx.f.is_ancestor("alpha", OTHER_HEAD, MAIN).await.unwrap());
    assert_eq!(fx.f.commits_behind("alpha", MAIN, HEAD).await.unwrap(), 3);

    // A page that repeats an item is not a complete list.
    let dup = forgejo(
        script()
            .page(
                &range_url(MAIN, HEAD),
                &json!([commit(HEAD, &[MAIN])]).to_string(),
                2,
                Some(&p2),
            )
            .page(
                &p2[API.len() + 1..],
                &json!([commit(HEAD, &[MAIN])]).to_string(),
                2,
                None,
            ),
    );
    assert!(dup.f.unlanded_commits("alpha", MAIN, HEAD).await.is_err());
}

#[tokio::test]
async fn pull_request_files_are_complete_and_match_changed_files() {
    let p2 = format!("{API}/{R}/pulls/7/files?limit=50&page=2");
    let first = json!([{"filename": "a.rs", "status": "changed"}]).to_string();
    let second = json!([{"filename": "b.rs", "status": "deleted"}]).to_string();
    let fx = forgejo(
        script()
            .page(&format!("{R}/pulls/7/files?limit=50"), &first, 2, Some(&p2))
            .page(&p2[API.len() + 1..], &second, 2, None)
            .ok(&format!("{R}/pulls/7"), &pr(7, HEAD).to_string()),
    );
    let files = fx.f.pr_files("alpha", 7).await.unwrap();
    assert_eq!(
        files,
        [
            PrFile {
                name: "a.rs".into(),
                status: "modified".into()
            },
            PrFile {
                name: "b.rs".into(),
                status: "removed".into()
            }
        ]
    );
    let mut three = pr(7, HEAD);
    three["changed_files"] = json!(3);
    let short = forgejo(
        script()
            .page(&format!("{R}/pulls/7/files?limit=50"), &first, 2, Some(&p2))
            .page(&p2[API.len() + 1..], &second, 2, None)
            .ok(&format!("{R}/pulls/7"), &three.to_string()),
    );
    assert!(short.f.pr_files("alpha", 7).await.is_err());

    // r5 5866: one filename on both pages satisfies both counts but is not the list.
    let dup = forgejo(
        script()
            .ok(&format!("{R}/pulls/7"), &pr(7, HEAD).to_string())
            .page(&format!("{R}/pulls/7/files?limit=50"), &first, 2, Some(&p2))
            .page(&p2[API.len() + 1..], &first, 2, None),
    );
    assert!(dup.f.pr_files("alpha", 7).await.is_err());

    // A push between the pages: the pull request read after them names another head.
    let moved = forgejo(
        script()
            .ok(&format!("{R}/pulls/7"), &pr(7, HEAD).to_string())
            .ok(&format!("{R}/pulls/7"), &pr(7, OTHER_HEAD).to_string())
            .page(&format!("{R}/pulls/7/files?limit=50"), &first, 2, Some(&p2))
            .page(&p2[API.len() + 1..], &second, 2, None),
    );
    let e = moved.f.pr_files("alpha", 7).await.unwrap_err();
    assert!(e.to_string().contains("moved"), "{e}");
}

/// Line counts come from an open pull request with the same head and merge base, checked
/// against its totals; with none, the entry is not satisfied.
#[tokio::test]
async fn diff_stats_from_the_matching_pull_request() {
    let files = json!([
        {"filename": "a.rs", "status": "changed", "additions": 2, "deletions": 1},
        {"filename": "new.rs", "status": "renamed", "previous_filename": "old.rs",
         "additions": 1, "deletions": 0}
    ]);
    let open = json!([pr(9, OTHER_HEAD), pr(7, HEAD)]);
    let base = |s: Scripted| {
        s.page(
            &range_url(MOVED_MAIN, HEAD),
            &json!([commit(HEAD, &[MAIN])]).to_string(),
            1,
            None,
        )
        .page(
            &format!("{R}/pulls?state=open&limit=50"),
            &open.to_string(),
            2,
            None,
        )
        .page(
            &format!("{R}/pulls/7/files?limit=50"),
            &files.to_string(),
            2,
            None,
        )
    };
    let fx = forgejo(base(script()).ok(&format!("{R}/pulls/7"), &pr(7, HEAD).to_string()));
    let got =
        fx.f.compare_diff_stats("alpha", MOVED_MAIN, HEAD, None)
            .await
            .unwrap();
    assert_eq!(
        got[1],
        ChangedFile {
            path: "new.rs".into(),
            previous_path: Some("old.rs".into()),
            status: "renamed".into(),
            additions: 1,
            deletions: 0
        }
    );
    assert_eq!(got[0].status, "modified");

    let mut short = pr(7, HEAD);
    short["additions"] = json!(4);
    let fx = forgejo(base(script()).ok(&format!("{R}/pulls/7"), &short.to_string()));
    assert!(
        fx.f.compare_diff_stats("alpha", MOVED_MAIN, HEAD, None)
            .await
            .is_err()
    );
}

fn blob(id: &str, bytes: &[u8]) -> String {
    json!({"sha": id, "encoding": "base64", "size": bytes.len(),
           "content": base64::engine::general_purpose::STANDARD.encode(bytes)})
    .to_string()
}

/// Architect ruling Q1 / r5 5877: with no open pull request making the same comparison, the
/// line counts come from the merge-base tree diff and the changed files' blobs, as Git
/// counts them, within budgets; past a budget the comparison is incomplete.
#[tokio::test]
async fn diff_stats_without_a_matching_pull_request_count_blobs() {
    let (old_a, new_a, added, bin_old, bin_new, sub_old, sub_new) = (
        sha('a'),
        sha('b'),
        sha('c'),
        sha('d'),
        sha('e'),
        sha('1'),
        sha('2'),
    );
    let base_tree = tree(
        MAIN,
        1,
        3,
        &[
            ("a.rs", "100644", "blob", &old_a),
            ("logo.png", "100644", "blob", &bin_old),
            ("vendor", "160000", "commit", &sub_old),
        ],
    );
    let head_tree = tree(
        HEAD,
        1,
        4,
        &[
            ("a.rs", "100644", "blob", &new_a),
            ("b.rs", "100644", "blob", &added),
            ("logo.png", "100644", "blob", &bin_new),
            ("vendor", "160000", "commit", &sub_new),
        ],
    );
    let setup = |s: Scripted| {
        s.page(
            &range_url(MOVED_MAIN, HEAD),
            &json!([commit(HEAD, &[MAIN])]).to_string(),
            1,
            None,
        )
        .page(&format!("{R}/pulls?state=open&limit=50"), "[]", 0, None)
        .ok(&tree_url(MAIN, 1, true), &base_tree)
        .ok(&tree_url(HEAD, 1, true), &head_tree)
    };
    let fx = forgejo(
        setup(script())
            .ok(
                &format!("{R}/git/blobs/{old_a}"),
                &blob(&old_a, b"one\ntwo\nthree"),
            )
            .ok(
                &format!("{R}/git/blobs/{new_a}"),
                &blob(&new_a, b"one\n2\nthree\nfour\n"),
            )
            .ok(&format!("{R}/git/blobs/{added}"), &blob(&added, b"x\ny\n"))
            .ok(
                &format!("{R}/git/blobs/{bin_old}"),
                &blob(&bin_old, b"\x89PNG\0a\n"),
            )
            .ok(
                &format!("{R}/git/blobs/{bin_new}"),
                &blob(&bin_new, b"\x89PNG\0b\n"),
            ),
    );
    let got =
        fx.f.compare_diff_stats("alpha", MOVED_MAIN, HEAD, None)
            .await
            .unwrap();
    let counts: Vec<_> = got
        .iter()
        .map(|f| (f.path.as_str(), f.status.as_str(), f.additions, f.deletions))
        .collect();
    // `git diff --numstat`: a.rs 3 2 (line 2 and the unterminated last line change, one
    // added), b.rs 2 0, logo.png binary (counted as nothing), vendor 1 1.
    assert_eq!(
        counts,
        [
            ("a.rs", "modified", 3, 2),
            ("b.rs", "added", 2, 0),
            ("logo.png", "modified", 0, 0),
            ("vendor", "modified", 1, 1),
        ]
    );

    // A blob reply naming another blob, or one over the byte budget, is refused.
    let wrong =
        forgejo(setup(script()).ok(&format!("{R}/git/blobs/{old_a}"), &blob(&new_a, b"one\n")));
    assert!(
        wrong
            .f
            .compare_diff_stats("alpha", MOVED_MAIN, HEAD, None)
            .await
            .is_err()
    );
    let big = json!({"sha": old_a, "encoding": "base64", "size": (4u64 << 20) + 1, "content": ""});
    let over = forgejo(setup(script()).ok(&format!("{R}/git/blobs/{old_a}"), &big.to_string()));
    assert!(matches!(
        over.f
            .compare_diff_stats("alpha", MOVED_MAIN, HEAD, None)
            .await,
        Err(Error::IncompleteComparison(_))
    ));
}

/// r5 5891: the blob fallback gives Git's default counts or refuses, and applies the
/// path's `diff` attribute from both trees. These are r5's three controls.
#[tokio::test]
async fn blob_counts_follow_git_default_diff_and_diff_attributes() {
    // One changed file `path` (old blob `o`, new blob `n`, either absent) beside a
    // `.gitattributes` with `attrs_before` / `attrs_after` (None: no file), compared with
    // no matching open pull request.
    async fn stats(
        path: &str,
        old: Option<&[u8]>,
        new: Option<&[u8]>,
        attrs_before: Option<&str>,
        attrs_after: Option<&str>,
    ) -> Result<Vec<ChangedFile>> {
        let (o, n, ga) = (sha('a'), sha('b'), sha('c'));
        // An unchanged `.gitattributes` keeps its blob.
        let gb = if attrs_before == attrs_after {
            ga.clone()
        } else {
            sha('d')
        };
        let listing = |at: &str, file: Option<&String>, attrs: Option<&String>| {
            let mut e: Vec<(&str, &str, &str, &str)> = Vec::new();
            if let Some(id) = attrs {
                e.push((".gitattributes", "100644", "blob", id));
            }
            if let Some(id) = file {
                e.push((path, "100644", "blob", id));
            }
            tree(at, 1, e.len(), &e)
        };
        let mut s = script()
            .page(
                &range_url(MOVED_MAIN, HEAD),
                &json!([commit(HEAD, &[MAIN])]).to_string(),
                1,
                None,
            )
            .page(&format!("{R}/pulls?state=open&limit=50"), "[]", 0, None)
            .ok(
                &tree_url(MAIN, 1, true),
                &listing(MAIN, old.map(|_| &o), attrs_before.map(|_| &ga)),
            )
            .ok(
                &tree_url(HEAD, 1, true),
                &listing(HEAD, new.map(|_| &n), attrs_after.map(|_| &gb)),
            );
        for (id, bytes) in [
            (&o, old),
            (&n, new),
            (&ga, attrs_before.map(str::as_bytes)),
            (&gb, attrs_after.map(str::as_bytes)),
        ] {
            if let Some(bytes) = bytes {
                s = s.ok(&format!("{R}/git/blobs/{id}"), &blob(id, bytes));
            }
        }
        let files = forgejo(s)
            .f
            .compare_diff_stats("alpha", MOVED_MAIN, HEAD, None)
            .await?;
        Ok(files.into_iter().filter(|f| f.path == path).collect())
    }
    let lines = |n: usize, tag: &str| (0..n).map(|i| format!("{tag}{i}\n")).collect::<String>();

    // Control 1: repeated lines where Git's default diff (33/9) is not minimal (32/8):
    // Git's own discards are reproduced, so the count is Git's.
    let old = "old\n".repeat(4) + "common\n" + &"old\n".repeat(4);
    let new = "new\n".to_owned() + &"common\n".repeat(4) + "new\n" + &lines(27, "extra");
    let got = stats(
        "src/a.rs",
        Some(old.as_bytes()),
        Some(new.as_bytes()),
        None,
        None,
    )
    .await
    .unwrap();
    assert_eq!((got[0].additions, got[0].deletions), (33, 9));
    // A kept-line edit of 256 or more cannot be shown equal to Git's: refused.
    let up = lines(200, "l");
    let down: String = (0..200).rev().map(|i| format!("l{i}\n")).collect();
    let got = stats(
        "src/b.rs",
        Some(up.as_bytes()),
        Some(down.as_bytes()),
        None,
        None,
    )
    .await;
    assert!(
        matches!(got, Err(Error::IncompleteComparison(_))),
        "{got:?}"
    );

    // Control 2: `source.dat diff` makes an added NUL-containing file text: 41 lines.
    let dat = "\0".to_owned() + &lines(41, "row");
    let attrs = "source.dat diff\n";
    let got = stats(
        "source.dat",
        None,
        Some(dat.as_bytes()),
        Some(attrs),
        Some(attrs),
    )
    .await
    .unwrap();
    assert_eq!((got[0].additions, got[0].deletions), (41, 0));

    // Control 3: this repository's `crates/console/web/dist/** ... -diff` makes a bundle
    // binary: replacing 41 text lines counts nothing.
    let dist = "crates/console/web/dist/** linguist-generated -diff\n";
    let got = stats(
        "crates/console/web/dist/assets/index.js",
        Some(lines(41, "a").as_bytes()),
        Some(lines(41, "b").as_bytes()),
        Some(dist),
        Some(dist),
    )
    .await
    .unwrap();
    assert_eq!((got[0].additions, got[0].deletions), (0, 0));

    // The attribute differs between the two trees: which one the forge applies is not known.
    let got = stats(
        "source.dat",
        Some(b"a\n"),
        Some(b"b\n"),
        Some("source.dat -diff\n"),
        Some("source.dat diff\n"),
    )
    .await;
    assert!(
        matches!(got, Err(Error::IncompleteComparison(_))),
        "{got:?}"
    );
    // A diff driver cannot be reproduced.
    let driver = "*.rs diff=rust\n";
    let got = stats(
        "a.rs",
        Some(b"a\n"),
        Some(b"b\n"),
        Some(driver),
        Some(driver),
    )
    .await;
    assert!(
        matches!(got, Err(Error::IncompleteComparison(_))),
        "{got:?}"
    );
}

#[tokio::test]
async fn issues_labels_history_and_closing_references() {
    let issue = json!({
        "number": 12, "state": "closed", "pull_request": null,
        "labels": [{"name": "risk-high"}], "repository": {"full_name": "org-alpha/alpha"}
    });
    let timeline = json!([
        {"id": 1, "type": "comment", "body": "hi", "created_at": "2026-12-03T10:00:00+04:00"},
        {"id": 2, "type": "label", "body": "1", "label": {"name": "Risk-High"},
         "user": {"login": "hhenson"}, "created_at": "2026-12-03T11:52:28+04:00"},
        {"id": 3, "type": "label", "body": "", "label": {"name": "risk-high"},
         "user": {"login": "octo"}, "created_at": "2026-12-03T12:00:00Z"},
        {"id": 4, "type": "label", "body": "1", "label": {"name": "ready"},
         "user": {"login": "octo"}, "created_at": "2026-12-03T12:00:00Z"}
    ]);
    let fx = forgejo(
        script()
            .ok(&format!("{R}/issues/12"), &issue.to_string())
            .ok(
                &format!("{R}/issues/12/labels"),
                &json!([{"name": "risk-high"}]).to_string(),
            )
            .status(&format!("{R}/issues/13/labels"), 404)
            .status(&format!("{R}/issues/13"), 404)
            .page(
                &format!("{R}/issues/12/timeline?limit=50"),
                &timeline.to_string(),
                4,
                None,
            ),
    );
    let key = IssueRef::new("org-alpha/alpha", 12);
    let missing = IssueRef::new("org-alpha/alpha", 13);
    assert_eq!(
        fx.f.issue_labels(&key).await.unwrap(),
        Some(vec!["risk-high".to_string()])
    );
    assert_eq!(fx.f.issue_labels(&missing).await.unwrap(), None);
    assert_eq!(fx.f.tier_issue(&missing).await.unwrap(), None);
    let tier = fx.f.tier_issue(&key).await.unwrap().unwrap();
    assert!(!tier.is_pull_request && tier.labels == ["risk-high"]);
    assert!(fx.f.is_closed_issue("alpha", 12).await.unwrap());
    let history = fx.f.label_history(&key, "risk-high").await.unwrap();
    let got: Vec<_> = history
        .iter()
        .map(|h| (h.id, h.action, h.actor.as_deref()))
        .collect();
    assert_eq!(
        got,
        [
            (2, LabelAction::Added, Some("hhenson")),
            (3, LabelAction::Removed, Some("octo"))
        ]
    );
    assert_eq!(history[0].at.to_rfc3339(), "2026-12-03T07:52:28+00:00");
}

fn xref(id: u64, action: &str, repo: &str, number: u64) -> Value {
    json!({"id": id, "type": "pull_ref", "ref_action": action,
           "ref_issue": {"number": number, "repository": {"full_name": repo}}})
}

/// The closing set is what Forgejo resolves on merge (r5 5866): references from the title,
/// description, comments and code comments, decided by the last close or reopen action
/// Forgejo recorded from this pull request on each issue.
#[tokio::test]
async fn closing_issues_are_the_references_forgejo_recorded() {
    let mut p = pr(7, HEAD);
    p["title"] = json!("Closes #41");
    p["body"] = json!("Plain text; see #50 and org-beta/beta#4.");
    let me = "org-alpha/alpha";
    let page = |s: Scripted, rel: &str, events: Value| {
        let n = events.as_array().unwrap().len();
        s.page(rel, &events.to_string(), n, None)
    };
    let mut s = script()
        .ok(&format!("{R}/pulls/7"), &p.to_string())
        .page(
            &format!("{R}/issues/7/comments?limit=50"),
            &json!([{"id": 1, "body": "fixes #60"}]).to_string(),
            1,
            None,
        )
        .page(
            &format!("{R}/pulls/7/reviews?limit=50"),
            &json!([{"id": 10, "comments_count": 1}]).to_string(),
            1,
            None,
        )
        .ok(
            &format!("{R}/pulls/7/reviews/10/comments"),
            &json!([{"id": 200, "body": "resolves #70", "path": "a.rs", "position": 1, "original_position": 0}])
                .to_string(),
        )
        .status(&format!("{R}/issues/4/timeline?limit=50"), 404);
    // Title reference, closed by this pull request (another one's action does not count).
    s = page(
        s,
        &format!("{R}/issues/41/timeline?limit=50"),
        json!([
            xref(99, "closes", me, 8),
            xref(100, "closes", me, 7),
            xref(101, "none", me, 8)
        ]),
    );
    // A plain mention.
    s = page(
        s,
        &format!("{R}/issues/50/timeline?limit=50"),
        json!([xref(102, "none", me, 7)]),
    );
    // Another repository, closed from this pull request.
    s = page(
        s,
        "repos/org-beta/beta/issues/4/timeline?limit=50",
        json!([xref(5, "closes", me, 7)]),
    );
    // A keyword Forgejo did not honour (no permission): recorded as no action.
    s = page(
        s,
        &format!("{R}/issues/60/timeline?limit=50"),
        json!([xref(103, "none", me, 7)]),
    );
    // Closed, then reopened later: the last action decides.
    s = page(
        s,
        &format!("{R}/issues/70/timeline?limit=50"),
        json!([xref(109, "reopens", me, 7), xref(104, "closes", me, 7)]),
    );
    let fx = forgejo(s);
    let closing = fx.f.closing_issues("alpha", 7).await.unwrap();
    assert_eq!(
        closing,
        [IssueRef::new(me, 41), IssueRef::new("org-beta/beta", 4)]
    );
    assert_eq!(
        fx.f.verified_closing_issues("alpha", 7).await.unwrap(),
        closing
    );
    assert!(fx.t.all_authenticated());

    // Too many candidates cannot be shown complete: the named refusal.
    let mut many = pr(7, HEAD);
    many["body"] = json!(
        (1..=65)
            .map(|n| format!("#{}", n + 100))
            .collect::<Vec<_>>()
            .join(" ")
    );
    let fx = forgejo(
        script()
            .ok(&format!("{R}/pulls/7"), &many.to_string())
            .page(&format!("{R}/issues/7/comments?limit=50"), "[]", 0, None)
            .page(&format!("{R}/pulls/7/reviews?limit=50"), "[]", 0, None),
    );
    assert!(matches!(
        fx.f.verified_closing_issues("alpha", 7).await,
        Err(Error::Unsupported(op)) if op == "verified_closing_issues"
    ));
}

/// Conversations are grouped by file and line across reviews, complete, and unresolved
/// until the provider's thread record exists (FORGE-5, slice 3b).
#[tokio::test]
async fn review_threads_are_complete_conversations() {
    let reviews = json!([
        {"id": 10, "comments_count": 2, "state": "REQUEST_CHANGES", "user": {"login": "r5"}},
        {"id": 11, "comments_count": 0, "state": "COMMENT", "user": {"login": "r5"}},
        {"id": 12, "comments_count": 1, "state": "COMMENT", "user": {"login": "w10"}}
    ]);
    let c = |id: u64, path: &str, pos: u64, old: u64, who: &str, body: &str| {
        json!({"id": id, "path": path, "position": pos, "original_position": old,
               "user": {"login": who}, "body": body, "commit_id": HEAD,
               "original_commit_id": MAIN, "resolver": {"login": "anyone"}})
    };
    let fx = forgejo(
        script()
            .page(
                &format!("{R}/pulls/7/reviews?limit=50"),
                &reviews.to_string(),
                3,
                None,
            )
            .ok(
                &format!("{R}/pulls/7/reviews/10/comments"),
                &json!([
                    c(100, "a.rs", 3, 0, "r5", "**P1** bug"),
                    c(101, "a.rs", 0, 3, "r5", "old side")
                ])
                .to_string(),
            )
            .ok(
                &format!("{R}/pulls/7/reviews/12/comments"),
                &json!([c(102, "a.rs", 3, 0, "w10", "Fixed")]).to_string(),
            ),
    );
    let threads = fx.f.review_threads("alpha", 7).await.unwrap();
    assert_eq!(threads.len(), 2);
    assert!(
        threads.iter().all(|t| !t.resolved),
        "a forge-side resolver is not the record"
    );
    let first = threads
        .iter()
        .filter_map(|t| t.first_comment.as_ref())
        .find(|c| c.body == "**P1** bug")
        .unwrap();
    assert_eq!(first.author.as_deref(), Some("r5"));
    assert_eq!(first.commit.as_deref(), Some(MAIN));
    assert_eq!(
        first.discussion_url.as_deref(),
        Some(format!("{WEB}/org-alpha/alpha/pulls/7/files#issuecomment-100").as_str())
    );
    assert!(!fx.t.calls().iter().any(|u| u.contains("reviews/11/")));

    // A review whose comments differ from its count is not complete.
    let short = forgejo(
        script()
            .page(
                &format!("{R}/pulls/7/reviews?limit=50"),
                &json!([{"id": 10, "comments_count": 2}]).to_string(),
                1,
                None,
            )
            .ok(
                &format!("{R}/pulls/7/reviews/10/comments"),
                &json!([c(100, "a.rs", 3, 0, "r5", "x")]).to_string(),
            ),
    );
    assert!(short.f.review_threads("alpha", 7).await.is_err());
}

#[tokio::test]
async fn landing_reads_reviews_and_snapshots() {
    let target = LandingTarget::from_full("org-alpha/alpha", 7, HEAD).unwrap();
    let reviews = json!([
        {"id": 5, "state": "APPROVED", "dismissed": false, "commit_id": HEAD, "body": "", "user": {"login": "org-alpha"}},
        {"id": 7, "state": "APPROVED", "dismissed": true, "commit_id": HEAD, "body": "", "user": {"login": "ORG-ALPHA"}},
        {"id": 6, "state": "REQUEST_CHANGES", "dismissed": false, "commit_id": HEAD, "body": "", "user": {"login": "org-alpha"}},
        {"id": 8, "state": "COMMENT", "dismissed": false, "commit_id": HEAD, "body": "", "user": {"login": "org-alpha"}},
        {"id": 9, "state": "APPROVED", "dismissed": false, "commit_id": HEAD, "body": "", "user": {"login": "r5"}}
    ]);
    let fx = forgejo(
        script()
            .page(
                &format!("{R}/pulls/7/reviews?limit=50"),
                &reviews.to_string(),
                5,
                None,
            )
            .ok(&format!("{R}/pulls/7/reviews/6"), &reviews[2].to_string())
            .ok(&format!("{R}/pulls/7"), &pr(7, HEAD).to_string())
            .ok(&format!("{R}/branches/main"), &branch(MAIN)),
    );
    let latest = fx.f.latest_owner_review(&target).await.unwrap().unwrap();
    assert_eq!((latest.id, latest.state), (7, ReviewState::Dismissed));
    let six = fx.f.read_review(&target, 6).await.unwrap();
    assert_eq!(six.state, ReviewState::ChangesRequested);
    let snap = fx.f.landing_pull(&target).await.unwrap();
    assert_eq!(
        (
            snap.number,
            snap.open,
            snap.draft,
            snap.base.as_str(),
            snap.head.as_str()
        ),
        (7, true, false, "main", HEAD)
    );
    assert_eq!(fx.f.landing_main_head("alpha").await.unwrap(), MAIN);
    let tier = fx.f.tier_pull("alpha", 7).await.unwrap();
    assert_eq!(
        (
            tier.base_sha.as_str(),
            tier.changed_files,
            tier.author.as_deref()
        ),
        (MAIN, 2, Some("octo"))
    );
    assert!(tier.landing_pr.is_some());
}

/// Commit metadata names the commit's real tree: Git's ID of its root listing.
#[tokio::test]
async fn commit_meta_hashes_the_root_tree() {
    let c = sha('7');
    let root = [
        ("README.md", "100644", "blob", sha('1')),
        ("src", "040000", "tree", sha('2')),
        ("src-run.sh", "100755", "blob", sha('3')),
        ("link", "120000", "blob", sha('4')),
        ("vendor", "160000", "commit", sha('5')),
    ];
    let entries: Vec<_> = root
        .iter()
        .map(|(p, m, k, s)| (*p, *m, *k, s.as_str()))
        .collect();
    let fx = forgejo(
        script()
            .ok(
                &format!("{R}/git/commits/{c}?{Q}"),
                &json!({"sha": c, "commit": {"tree": {"sha": c}}, "parents": [{"sha": MAIN}, {"sha": HEAD}]})
                    .to_string(),
            )
            .ok(&tree_url(&c, 1, false), &tree(&c, 1, 5, &entries))
            .status(&format!("{R}/git/commits/{OTHER_HEAD}?{Q}"), 404),
    );
    let meta = fx.f.commit_meta("alpha", &c).await.unwrap().unwrap();
    // `git mktree --missing` of the same five entries.
    assert_eq!(
        meta.tree.as_deref(),
        Some("88d5e0b54963f23b11ea658ec44a85e6f7dd6aaa")
    );
    assert_eq!(meta.parents, [MAIN, HEAD]);
    assert_eq!(fx.f.commit_meta("alpha", OTHER_HEAD).await.unwrap(), None);
}

#[tokio::test]
async fn open_heads_comments_and_checks() {
    let heads =
        json!([{"number": 7, "head": {"sha": HEAD}}, {"number": 9, "head": {"sha": OTHER_HEAD}}]);
    let comments = json!([{"id": 1, "user": {"login": "octo"}, "body": "Ready", "created_at": "t", "updated_at": "u"}]);
    let st = json!([
        {"id": 1, "context": "build", "status": "failure"},
        {"id": 3, "context": "build", "status": "success"},
        {"id": 2, "context": "lint", "status": "pending"},
        {"id": 4, "context": "docs", "status": "warning"}
    ]);
    let fx = forgejo(
        script()
            .page(
                &format!("{R}/pulls?state=open&limit=50"),
                &heads.to_string(),
                2,
                None,
            )
            .page(
                &format!("{R}/issues/7/comments?limit=50"),
                &comments.to_string(),
                1,
                None,
            )
            .page(
                &format!("{R}/commits/{HEAD}/statuses?limit=50"),
                &st.to_string(),
                4,
                None,
            ),
    );
    let open = fx.f.open_pr_heads("alpha").await.unwrap();
    assert_eq!(open.iter().map(|p| p.number).collect::<Vec<_>>(), [7, 9]);
    let got = fx.f.issue_comments("alpha", 7).await.unwrap();
    assert_eq!(
        (got[0].author.as_str(), got[0].body.as_str()),
        ("octo", "Ready")
    );
    let checks = fx.f.commit_checks("alpha", HEAD).await.unwrap();
    let by: Vec<_> = checks
        .iter()
        .map(|c| (c.name.as_str(), c.passed(), c.failed()))
        .collect();
    assert_eq!(
        by,
        [
            ("build", true, false),
            ("lint", false, false),
            ("docs", false, false)
        ]
    );
    assert!(checks.iter().all(CheckRun::is_commit_status));
}

#[tokio::test]
async fn writes_and_landing_are_not_satisfied_in_this_slice() {
    let fx = forgejo(script());
    let target = LandingTarget::from_full("org-alpha/alpha", 7, HEAD).unwrap();
    let names = [
        fx.f.post_comment("alpha", 7, "x").await.unwrap_err(),
        fx.f.update_branch("alpha", 7, HEAD).await.unwrap_err(),
        fx.f.approve_landing(&target).await.unwrap_err(),
        fx.f.dismiss_landing_approval(&target, 1).await.unwrap_err(),
        fx.f.submit_merge(&target).await.unwrap_err(),
        fx.f.poll_merge("alpha", 7, "u").await.unwrap_err(),
    ];
    let names: Vec<_> = names
        .iter()
        .map(|e| match e {
            Error::Unsupported(op) => op.as_str(),
            other => panic!("expected cannot satisfy, got {other}"),
        })
        .collect();
    assert_eq!(
        names,
        [
            "post_comment",
            "update_branch",
            "approve_landing",
            "dismiss_landing_approval",
            "submit_merge",
            "poll_merge"
        ]
    );
    assert!(fx.t.calls().is_empty());
}

/// In one fleet a repository configured to Forgejo is served by its own provider, with its
/// own links and credential, beside a GitHub one.
#[tokio::test]
async fn configuration_selects_the_forgejo_provider() {
    let dir = tempfile::tempdir().unwrap();
    let tok = write_secret_file(dir.path(), "gamma.tok", "tok-gamma");
    let mut s = settings();
    s.resolved_repos.insert(
        "gamma".into(),
        ResolvedRepo::new(
            "gamma",
            ForgeProvider::Forgejo,
            "org-gamma",
            WEB,
            API,
            format!("{WEB}/org-gamma/gamma.git"),
        ),
    );
    s.repo_credentials.insert(
        "gamma".into(),
        RoleCredential {
            role: Some("coordinator".into()),
            token_file: Some(tok),
            landing_token_file: None,
        },
    );
    let gh = FakeGh::default();
    let f = forge::for_repo(&gh, &s, "gamma").unwrap();
    assert!(matches!(f, forge::Adapter::Forgejo(_)));
    assert_eq!(f.git_read_token(), Some("tok-gamma"));
    assert_eq!(
        f.commit_url("gamma", HEAD),
        format!("{WEB}/org-gamma/gamma/commit/{HEAD}")
    );
    assert_eq!(
        f.pr_files_url("gamma", 9),
        format!("{WEB}/org-gamma/gamma/pulls/9/files")
    );
    assert!(matches!(
        forge::for_repo(&gh, &s, "alpha").unwrap(),
        forge::Adapter::Github(_)
    ));
}

/// The tier-one bump check through Forgejo's trees and contents: only the exact version
/// edit with an unchanged mode and no other change qualifies (as `bump`'s GitHub case).
#[tokio::test]
async fn version_only_bump_through_forgejo_reads() {
    let config = "[[release]]\n[release.version]\nscheme='semver'\ntag='v{version}'\nsources=[{kind='file',path='VERSION'}]\n[release.trigger]\nkind='tag'\ntimeout='1m'";
    let file = |text: &str| {
        json!({"type": "file", "encoding": "base64",
               "content": base64::engine::general_purpose::STANDARD.encode(text)})
        .to_string()
    };
    let (base, head) = (MAIN, MOVED_MAIN);
    let branch = format!("release-bump/alpha/1.2.4/{base}");
    for (new_mode, new_content, extra, allowed) in [
        ("100644", "1.2.4\n", false, true),
        ("100755", "1.2.4\n", false, false),
        ("100644", "1.2.4\nrun()\n", false, false),
        ("100644", "1.2.4\n", true, false),
    ] {
        let other = if extra { sha('e') } else { sha('d') };
        let fx = forgejo(
            script()
                .ok(
                    &format!("{R}/contents/release.toml?ref={base}"),
                    &file(config),
                )
                .ok(
                    &tree_url(base, 1, true),
                    &tree(
                        base,
                        1,
                        2,
                        &[
                            ("VERSION", "100644", "blob", &sha('a')),
                            ("other", "100644", "blob", &sha('d')),
                        ],
                    ),
                )
                .ok(
                    &tree_url(head, 1, true),
                    &tree(
                        head,
                        1,
                        2,
                        &[
                            ("VERSION", new_mode, "blob", &sha('b')),
                            ("other", "100644", "blob", &other),
                        ],
                    ),
                )
                .ok(
                    &format!("{R}/contents/VERSION?ref={base}"),
                    &file("1.2.3\n"),
                )
                .ok(
                    &format!("{R}/contents/VERSION?ref={head}"),
                    &file(new_content),
                ),
        );
        assert_eq!(
            fx.f.is_version_only_bump("alpha", base, head, &branch)
                .await
                .unwrap(),
            allowed,
            "{new_mode} {new_content:?} {extra}"
        );
    }
}

/// r5 5866: replies that repeat, disagree or are partial are refused, not counted as read.
#[tokio::test]
async fn repeated_disagreeing_and_partial_replies_are_refused() {
    // One comment ID twice satisfies comments_count=2 but is one finding read.
    let c = json!({"id": 100, "path": "a.rs", "position": 3, "original_position": 0,
                   "user": {"login": "r5"}, "body": "**P1**"});
    let threads = forgejo(
        script()
            .page(
                &format!("{R}/pulls/7/reviews?limit=50"),
                &json!([{"id": 10, "comments_count": 2}]).to_string(),
                1,
                None,
            )
            .ok(
                &format!("{R}/pulls/7/reviews/10/comments"),
                &json!([c, c]).to_string(),
            ),
    );
    assert!(threads.f.review_threads("alpha", 7).await.is_err());
    // ... and across two reviews.
    let across = forgejo(
        script()
            .page(
                &format!("{R}/pulls/7/reviews?limit=50"),
                &json!([{"id": 10, "comments_count": 1}, {"id": 11, "comments_count": 1}])
                    .to_string(),
                2,
                None,
            )
            .ok(
                &format!("{R}/pulls/7/reviews/10/comments"),
                &json!([c]).to_string(),
            )
            .ok(
                &format!("{R}/pulls/7/reviews/11/comments"),
                &json!([c]).to_string(),
            ),
    );
    assert!(across.f.review_threads("alpha", 7).await.is_err());

    // A directory repeated on the second tree page takes the place of the last entry.
    let tree_dup = forgejo(
        script()
            .page(
                &range_url(MAIN, HEAD),
                &json!([commit(HEAD, &[MAIN])]).to_string(),
                1,
                None,
            )
            .ok(
                &format!("{R}/git/trees/{MAIN}?per_page=1000&page=1&recursive=true"),
                &tree(
                    MAIN,
                    1,
                    3,
                    &[
                        ("docs", "040000", "tree", &sha('d')),
                        ("docs/a.md", "100644", "blob", &sha('a')),
                    ],
                ),
            )
            .ok(
                &format!("{R}/git/trees/{MAIN}?per_page=1000&page=2&recursive=true"),
                &tree(MAIN, 2, 3, &[("docs", "040000", "tree", &sha('d'))]),
            ),
    );
    assert!(matches!(
        tree_dup.f.compare_files("alpha", MAIN, HEAD).await,
        Err(Error::IncompleteComparison(_))
    ));
    // ... also in a root listing hashed for commit metadata.
    let c7 = sha('7');
    let root_dup = forgejo(
        script()
            .ok(
                &format!("{R}/git/commits/{c7}?{Q}"),
                &json!({"sha": c7, "parents": [{"sha": MAIN}]}).to_string(),
            )
            .ok(
                &tree_url(&c7, 1, false),
                &tree(
                    &c7,
                    1,
                    2,
                    &[
                        ("a", "100644", "blob", &sha('1')),
                        ("a", "100644", "blob", &sha('2')),
                    ],
                ),
            ),
    );
    assert!(root_dup.f.commit_meta("alpha", &c7).await.is_err());

    // A zero count with a commit on the page is not "no commits".
    let zero = forgejo(script().reply(
        &count_url(HEAD, MAIN),
        200,
        &json!([commit(HEAD, &[])]).to_string(),
        Some(0),
        None,
    ));
    assert!(zero.f.is_ancestor("alpha", HEAD, MAIN).await.is_err());
    // A positive count with an empty page disagrees too.
    let empty = forgejo(script().reply(&count_url(MAIN, HEAD), 200, "[]", Some(3), None));
    assert!(empty.f.commits_behind("alpha", HEAD, MAIN).await.is_err());

    // A commit reply that names another commit does not supply its parents.
    let other = forgejo(script().ok(
        &format!("{R}/git/commits/{HEAD}?{Q}"),
        &commit(OTHER_HEAD, &[MAIN]).to_string(),
    ));
    assert!(other.f.commit_parents("alpha", HEAD).await.is_err());
    assert!(other.f.commit_meta("alpha", HEAD).await.is_err());

    // r5 5877: a tree page naming another object does not answer for the requested one.
    let c8 = sha('8');
    let other_tree = forgejo(
        script()
            .ok(
                &format!("{R}/git/commits/{c8}?{Q}"),
                &json!({"sha": c8, "parents": [{"sha": MAIN}]}).to_string(),
            )
            .ok(
                &tree_url(&c8, 1, false),
                &tree(&sha('9'), 1, 1, &[("a", "100644", "blob", &sha('1'))]),
            ),
    );
    assert!(other_tree.f.commit_meta("alpha", &c8).await.is_err());

    // r5 5877: a closing action whose source cannot be identified refuses the read.
    let mut p41 = pr(7, HEAD);
    p41["title"] = json!("Closes #41");
    p41["body"] = json!("");
    let anonymous = forgejo(
        script()
            .ok(&format!("{R}/pulls/7"), &p41.to_string())
            .page(&format!("{R}/issues/7/comments?limit=50"), "[]", 0, None)
            .page(&format!("{R}/pulls/7/reviews?limit=50"), "[]", 0, None)
            .page(
                &format!("{R}/issues/41/timeline?limit=50"),
                &json!([{"id": 1, "type": "pull_ref", "ref_action": "closes",
                         "ref_issue": {"number": 7}}])
                .to_string(),
                1,
                None,
            ),
    );
    assert!(
        anonymous
            .f
            .verified_closing_issues("alpha", 7)
            .await
            .is_err()
    );

    // Partial content is not the diff.
    let partial = forgejo(script().reply(
        &format!("{R}/pulls/7.diff"),
        206,
        "diff --git a/a b/a\n+x\n",
        None,
        None,
    ));
    let e = partial.f.pr_diff("alpha", 7).await.unwrap_err();
    assert!(e.to_string().contains("206"), "{e}");
}

/// Integration tier (hgl-ai#305): the read entries against a real Forgejo, checked against
/// a local clone of the same repository. Read-only. Configured by the environment only, so
/// no host, owner or credential path is in a tracked file; skipped when unset:
/// `HGL_FORGEJO_WEB`, `HGL_FORGEJO_API`, `HGL_FORGEJO_OWNER`, `HGL_FORGEJO_REPO`,
/// `HGL_FORGEJO_TOKEN_FILE` (mode 0600), `HGL_FORGEJO_PR` (an open pull request),
/// `HGL_FORGEJO_THREADS_PR` (one with code comments), `HGL_FORGEJO_LABELLED_ISSUE`,
/// `HGL_FORGEJO_CLOSES` (an issue the pull request closes), `HGL_FORGEJO_STATS_BASE` and
/// `HGL_FORGEJO_STATS_HEAD` (a comparison no open pull request makes), and
/// `HGL_FORGEJO_CHECKOUT` (a clone holding both commits of the pull request).
#[cfg(feature = "integration-tests")]
#[tokio::test]
async fn live_forgejo_reads_agree_with_git() {
    let var = |k: &str| std::env::var(k).ok().filter(|v| !v.is_empty());
    let (Some(web), Some(api), Some(owner), Some(repo), Some(token), Some(pr), Some(checkout)) = (
        var("HGL_FORGEJO_WEB"),
        var("HGL_FORGEJO_API"),
        var("HGL_FORGEJO_OWNER"),
        var("HGL_FORGEJO_REPO"),
        var("HGL_FORGEJO_TOKEN_FILE"),
        var("HGL_FORGEJO_PR").and_then(|n| n.parse::<u64>().ok()),
        var("HGL_FORGEJO_CHECKOUT"),
    ) else {
        eprintln!("skipped: HGL_FORGEJO_* is not set");
        return;
    };
    let git = |args: &[&str]| {
        let out = std::process::Command::new("git")
            .arg("-C")
            .arg(&checkout)
            .args(args)
            .output()
            .unwrap();
        assert!(out.status.success(), "git {args:?}");
        String::from_utf8(out.stdout).unwrap()
    };
    let resolved = ResolvedRepo::new(
        repo.clone(),
        ForgeProvider::Forgejo,
        owner.clone(),
        web,
        api,
        String::new(),
    );
    let f = ForgejoForge::from_resolved(
        resolved,
        RoleCredential {
            token_file: Some(token.into()),
            ..RoleCredential::default()
        },
    )
    .unwrap();

    let p = f.fetch_pr(&repo, pr).await.unwrap();
    let tier = f.tier_pull(&repo, pr).await.unwrap();
    assert_eq!(
        (tier.head_sha.as_str(), tier.number),
        (p.head.as_str(), Some(pr))
    );
    let (base, head) = (tier.base_sha.clone(), p.head.clone());
    let main = f.main_head(&repo).await.unwrap();
    assert_eq!(f.landing_main_head(&repo).await.unwrap(), main);

    let lines = |t: String| -> Vec<String> { t.lines().map(str::to_owned).collect() };
    let mut want = lines(git(&[
        "diff",
        "--no-renames",
        "--name-only",
        &format!("{base}...{head}"),
    ]));
    want.sort();
    want.dedup();
    assert_eq!(f.compare_files(&repo, &base, &head).await.unwrap(), want);
    let commits: BTreeSet<String> = lines(git(&["rev-list", &format!("{base}..{head}")]))
        .into_iter()
        .collect();
    assert_eq!(
        f.unlanded_commits(&repo, &base, &head).await.unwrap(),
        commits
    );
    let merge_base = git(&["merge-base", &base, &head]).trim().to_owned();
    assert!(f.is_ancestor(&repo, &merge_base, &head).await.unwrap());
    assert_eq!(
        f.commits_behind(&repo, &head, &base).await.unwrap(),
        git(&["rev-list", "--count", &format!("{head}..{base}")])
            .trim()
            .parse::<u64>()
            .unwrap()
    );
    let meta = f.commit_meta(&repo, &head).await.unwrap().unwrap();
    assert_eq!(
        meta.tree.unwrap(),
        git(&["rev-parse", &format!("{head}^{{tree}}")]).trim()
    );
    let parents: Vec<String> = git(&["rev-list", "--parents", "-n1", &head])
        .split_whitespace()
        .skip(1)
        .map(str::to_owned)
        .collect();
    assert_eq!(meta.parents, parents);

    assert_eq!(
        f.pr_files(&repo, pr).await.unwrap().len(),
        tier.changed_files
    );
    assert!(f.pr_diff(&repo, pr).await.unwrap().contains("diff --git"));
    assert!(
        f.open_pr_heads(&repo)
            .await
            .unwrap()
            .iter()
            .any(|o| o.number == pr && o.head == head)
    );
    f.commit_checks(&repo, &head).await.unwrap();
    f.issue_comments(&repo, pr).await.unwrap();
    let closing = f.verified_closing_issues(&repo, pr).await.unwrap();
    assert_eq!(f.closing_issues(&repo, pr).await.unwrap(), closing);
    if let Some(n) = var("HGL_FORGEJO_CLOSES").and_then(|n| n.parse().ok()) {
        assert!(
            closing.contains(&IssueRef::new(format!("{owner}/{repo}"), n)),
            "{closing:?}"
        );
    }
    // Line counts from the pull request's own diff agree with Git's.
    let stats = f
        .compare_diff_stats(&repo, &base, &head, None)
        .await
        .unwrap();
    assert_eq!(stats.len(), tier.changed_files);
    let (mut adds, mut dels) = (0u64, 0u64);
    for l in git(&["diff", "--numstat", "-M", &format!("{base}...{head}")]).lines() {
        let mut cols = l.split('\t');
        adds += cols.next().unwrap().parse::<u64>().unwrap_or(0);
        dels += cols.next().unwrap().parse::<u64>().unwrap_or(0);
    }
    assert_eq!(
        (
            stats.iter().map(|s| s.additions).sum::<u64>(),
            stats.iter().map(|s| s.deletions).sum::<u64>()
        ),
        (adds, dels)
    );
    // Ruling Q1: line counts from blobs, per file, against `git diff --numstat`.
    if let (Some(b), Some(h)) = (var("HGL_FORGEJO_STATS_BASE"), var("HGL_FORGEJO_STATS_HEAD")) {
        let got: Vec<(String, u64, u64)> = f
            .compare_diff_stats(&repo, &b, &h, None)
            .await
            .unwrap()
            .into_iter()
            .map(|c| (c.path, c.additions, c.deletions))
            .collect();
        let mut want: Vec<(String, u64, u64)> =
            git(&["diff", "--numstat", "--no-renames", &format!("{b}...{h}")])
                .lines()
                .map(|l| {
                    let c: Vec<&str> = l.splitn(3, '\t').collect();
                    (
                        c[2].to_owned(),
                        c[0].parse().unwrap_or(0),
                        c[1].parse().unwrap_or(0),
                    )
                })
                .collect();
        want.sort();
        assert!(!want.is_empty());
        assert_eq!(got, want);
    }
    let target = LandingTarget::from_full(&format!("{owner}/{repo}"), pr, &head).unwrap();
    assert_eq!(f.landing_pull(&target).await.unwrap().head, head);
    f.latest_owner_review(&target).await.unwrap();
    if let Some(n) = var("HGL_FORGEJO_THREADS_PR").and_then(|n| n.parse().ok()) {
        assert!(!f.review_threads(&repo, n).await.unwrap().is_empty());
    }
    if let Some(n) = var("HGL_FORGEJO_LABELLED_ISSUE").and_then(|n| n.parse().ok()) {
        let issue = IssueRef::new(format!("{owner}/{repo}"), n);
        let labels = f.issue_labels(&issue).await.unwrap().unwrap();
        let tier_issue = f.tier_issue(&issue).await.unwrap().unwrap();
        assert_eq!(tier_issue.labels, labels);
        for label in &labels {
            assert!(
                !f.label_history(&issue, label).await.unwrap().is_empty(),
                "{label}"
            );
        }
    }
}
