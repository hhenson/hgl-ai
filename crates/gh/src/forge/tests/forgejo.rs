//! The Forgejo provider (slice 3a) over a scripted transport: the shared conformance cases
//! of `super::conformance`, run unchanged where they need only reads, and the provider's own
//! contracts (complete lists, merge-base comparisons, masked errors).

use std::sync::Arc;

use base64::Engine as _;

use super::*;
use crate::forge::forgejo::ForgejoForge;
use crate::forge::forgejo::parse_pr as parse_forgejo_pr;
use crate::forge::http::scripted::Scripted;
use crate::forge::{DiffFileStat, LabelAction, ReviewState};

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
    f: ForgejoForge<'static>,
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

/// PC-1, the read half (architect ruling B on #832): a moved head is refused at gate entry
/// through the Forgejo provider over a scripted transport. The landing half, and the shared
/// end-to-end cases, run against a Forgejo over local Git in `forgejo_land` (slice 3c).
#[tokio::test]
async fn forgejo_pc1_moved_head_refused_at_the_gate() {
    let gate = forgejo(
        script()
            .ok(&format!("{R}/pulls/7"), &pr(7, OTHER_HEAD).to_string())
            .ok(&format!("{R}/branches/main"), &branch(MAIN))
            .ok(
                &format!("{R}/git/commits/{OTHER_HEAD}?{Q}"),
                &commit(OTHER_HEAD, &[MAIN]).to_string(),
            ),
    );
    let s = without_receipts(settings(), &["alpha"]);
    let moved = gate.f.fetch_pr("alpha", 7).await.unwrap();
    assert_eq!(moved.head, OTHER_HEAD);
    let out = gate::evaluate_with_forge(
        &gate.f,
        &s,
        None,
        "alpha",
        7,
        HEAD,
        moved,
        &Opts::default(),
        false,
        None,
        None,
    )
    .await
    .unwrap();
    assert_eq!(out.kind(), Kind::Blocked);
    assert!(out.line.contains("head moved"), "{}", out.line);

    assert!(gate.t.all_authenticated());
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

/// One page of Forgejo's combined status at HEAD (latest status per context). As Forgejo
/// v15 does, the body's `total_count` is the page's length; the number of contexts is the
/// `X-Total-Count` header, which [`status_page`] scripts.
fn statuses(range: std::ops::RangeInclusive<u64>, fail: u64) -> String {
    let list: Vec<Value> = range
        .map(|i| {
            json!({"id": i, "context": format!("ctx-{i}"),
                   "status": if i == fail { "failure" } else { "success" }})
        })
        .collect();
    json!({"sha": HEAD, "total_count": list.len(), "statuses": list}).to_string()
}

/// The combined status of a commit with none, past its last page too: `{}`, no header.
const NO_STATUS: &str = r#"{"state":"","sha":"","total_count":0,"statuses":null,"repository":null,"commit_url":"","url":""}"#;

/// Script combined-status page `page` with `body` and the `X-Total-Count` header `total`.
fn status_page(t: Scripted, page: usize, body: &str, total: Option<usize>) -> Scripted {
    t.reply(&status_url(page), 200, body, total, None)
}

fn status_url(page: usize) -> String {
    format!("{R}/commits/{HEAD}/status?limit=50&page={page}")
}

/// r16 F1: Forgejo's combined status counts its contexts only in `X-Total-Count`; the body's
/// `total_count` is the page's length. A failing context past the first page (the oldest
/// sort last) is read; a page of statuses without the header, a header that changes, an
/// empty page before the count, and an empty first page whose body counts statuses (r6) are
/// refused; a commit with no status (`{}`, no header) has none.
#[tokio::test]
async fn forgejo_combined_status_counts_contexts_from_the_header() {
    let paged = forgejo(status_page(
        status_page(script(), 1, &statuses(1..=50, 0), Some(51)),
        2,
        &statuses(51..=51, 51),
        Some(51),
    ));
    let runs = paged.f.commit_checks("alpha", HEAD).await.unwrap();
    assert_eq!(runs.len(), 51);
    assert_eq!(runs[50].name, "ctx-51");
    assert_eq!(runs[50].conclusion.as_deref(), Some("failure"));

    // The live zero-status answer, with no header or a header of 0.
    for header in [None, Some(0)] {
        let none = forgejo(status_page(script(), 1, NO_STATUS, header));
        let runs = none.f.commit_checks("alpha", HEAD).await.unwrap();
        assert!(runs.is_empty(), "{header:?}");
    }

    // r6: an empty first page whose body counts statuses it does not carry, no header.
    let counted = |body: Value| forgejo(status_page(script(), 1, &body.to_string(), None));
    let counted_null = counted(json!({"sha": HEAD, "total_count": 1, "statuses": null}));
    let counted_empty = counted(json!({"sha": HEAD, "total_count": 1, "statuses": []}));
    let malformed_count = counted(json!({"sha": "", "total_count": "0", "statuses": null}));

    let no_header = forgejo(status_page(script(), 1, &statuses(1..=2, 0), None));
    let changed = forgejo(status_page(
        status_page(script(), 1, &statuses(1..=50, 0), Some(51)),
        2,
        &statuses(51..=51, 0),
        Some(52),
    ));
    let early_end = forgejo(status_page(
        status_page(script(), 1, &statuses(1..=50, 0), Some(51)),
        2,
        NO_STATUS,
        None,
    ));
    for (fx, why) in [
        (&counted_null, "empty page before"),
        (&counted_empty, "empty page before"),
        (&malformed_count, "malformed total_count"),
        (&no_header, "no X-Total-Count"),
        (&changed, "X-Total-Count changed"),
        (&early_end, "empty page before"),
    ] {
        let err = fx.f.commit_checks("alpha", HEAD).await.unwrap_err();
        assert!(
            matches!(&err, Error::Response { msg, .. } if msg.contains(why)),
            "{why}: {err:?}"
        );
    }
}

/// Complete evidence: statuses over three pages, a null comment list refused, an incomplete
/// tree listing an incomplete comparison; incomplete pages and missing metadata refused.
#[tokio::test]
async fn forgejo_conformance_complete_and_incomplete_gate_evidence() {
    let checks = forgejo(
        script()
            .reply(&status_url(1), 200, &statuses(1..=50, 0), Some(101), None)
            .reply(&status_url(2), 200, &statuses(51..=100, 0), Some(101), None)
            .reply(
                &status_url(3),
                200,
                &statuses(101..=101, 101),
                Some(101),
                None,
            ),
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
    // The tier slot (#859 at 520a4778): pull_diff_stats against a moved `main` whose merge
    // base differs from the pull request's is incomplete, never a partial list.
    let tier = forgejo(
        script()
            .page(
                &range_url(MOVED_MAIN, HEAD),
                &json!([commit(HEAD, &[&sha('9')])]).to_string(),
                1,
                None,
            )
            .ok(&format!("{R}/pulls/7"), &pr(7, HEAD).to_string())
            .page(
                &format!("{R}/pulls/7/files?limit=50"),
                &json!([
                    {"filename": "a.rs", "status": "changed", "additions": 2, "deletions": 1},
                    {"filename": "b.rs", "status": "added", "additions": 1, "deletions": 0}
                ])
                .to_string(),
                2,
                None,
            ),
    );
    conformance::assert_complete_gate_evidence(
        &checks.f, &threads.f, &capped.f, &capped.f, &tier.f, "alpha",
    )
    .await;
    assert!(matches!(
        tier.f.pull_diff_stats("alpha", 7, MOVED_MAIN, HEAD).await,
        Err(Error::IncompleteComparison(_))
    ));

    let empty_cont = forgejo(status_page(
        status_page(script(), 1, &statuses(1..=50, 0), Some(60)),
        2,
        NO_STATUS,
        None,
    ));
    let short_total = forgejo(status_page(
        status_page(script(), 1, &statuses(1..=2, 0), Some(3)),
        2,
        NO_STATUS,
        None,
    ));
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
#[cfg(feature = "integration-tests")]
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

fn blob(id: &str, bytes: &[u8]) -> String {
    json!({"sha": id, "encoding": "base64", "size": bytes.len(),
           "content": base64::engine::general_purpose::STANDARD.encode(bytes)})
    .to_string()
}

/// One file of a scripted pull request: path, old text, new text, Forgejo's counts.
type PrFileCase<'a> = (&'a str, Option<&'a str>, Option<&'a str>, (u64, u64));

/// A pull request at HEAD with merge base MAIN whose files are `files`: (path, old text,
/// new text, Forgejo's per-file (histogram) counts), with the given totals; compared against
/// a moved `main` that keeps the merge base.
async fn pr_stats(
    files: &[PrFileCase<'_>],
    totals: (u64, u64),
) -> (Result<Vec<DiffFileStat>>, Vec<String>) {
    pr_stats_with(files, totals, None).await
}

fn pr_stats_script(
    files: &[PrFileCase<'_>],
    totals: (u64, u64),
    attributes: Option<&str>,
) -> Scripted {
    let mut p = pr(7, HEAD);
    p["changed_files"] = json!(files.len());
    p["additions"] = json!(totals.0);
    p["deletions"] = json!(totals.1);
    let mut list = Vec::new();
    let (mut before, mut after, mut blobs) = (Vec::new(), Vec::new(), Vec::new());
    for (i, (path, old, new, (a, d))) in files.iter().enumerate() {
        let status = match (old, new) {
            (None, Some(_)) => "added",
            (Some(_), None) => "deleted",
            _ => "changed",
        };
        list.push(json!({"filename": path, "status": status, "additions": a, "deletions": d}));
        let (o, n) = (
            format!("{:040x}", 0x1000 + 2 * i),
            format!("{:040x}", 0x1001 + 2 * i),
        );
        if let Some(t) = old {
            before.push((path.to_string(), o.clone()));
            blobs.push((o, t.to_string()));
        }
        if let Some(t) = new {
            after.push((path.to_string(), n.clone()));
            blobs.push((n, t.to_string()));
        }
    }
    if let Some(text) = attributes {
        let id = format!("{:040x}", 0xa77);
        before.push((".gitattributes".to_owned(), id.clone()));
        after.push((".gitattributes".to_owned(), id.clone()));
        blobs.push((id, text.to_owned()));
    }
    let listing = |at: &str, entries: &[(String, String)]| {
        let e: Vec<(&str, &str, &str, &str)> = entries
            .iter()
            .map(|(p, id)| (p.as_str(), "100644", "blob", id.as_str()))
            .collect();
        tree(at, 1, e.len(), &e)
    };
    let mut s = script()
        .ok(&format!("{R}/pulls/7"), &p.to_string())
        .page(
            &range_url(MOVED_MAIN, HEAD),
            &json!([commit(HEAD, &[MAIN])]).to_string(),
            1,
            None,
        )
        .page(
            &format!("{R}/pulls/7/files?limit=50"),
            &Value::from(list).to_string(),
            files.len(),
            None,
        )
        .ok(&tree_url(MAIN, 1, true), &listing(MAIN, &before))
        .ok(&tree_url(HEAD, 1, true), &listing(HEAD, &after));
    for (id, text) in &blobs {
        s = s.ok(&format!("{R}/git/blobs/{id}"), &blob(id, text.as_bytes()));
    }
    s
}

/// As [`pr_stats`], with an unchanged root `.gitattributes` in both trees.
async fn pr_stats_with(
    files: &[PrFileCase<'_>],
    totals: (u64, u64),
    attributes: Option<&str>,
) -> (Result<Vec<DiffFileStat>>, Vec<String>) {
    let fx = forgejo(pr_stats_script(files, totals, attributes));
    let got = fx.f.pull_diff_stats("alpha", 7, MOVED_MAIN, HEAD).await;
    (got, fx.t.calls())
}

fn counts(files: &[DiffFileStat]) -> Vec<(&str, u64, u64)> {
    files
        .iter()
        .map(|f| (f.path.as_str(), f.additions, f.deletions))
        .collect()
}

/// r5 5948: Forgejo's per-file counts are Git's histogram counts; its totals are Git's
/// default. Per-file errors can cancel in the totals, so each modified file is counted as
/// Git's default diff counts it.
#[tokio::test]
async fn pr_diff_stats_are_git_default_counts_per_file() {
    let lines = |n: usize, tag: &str| (0..n).map(|i| format!("{tag}{i}\n")).collect::<String>();
    let letters = |w: &str| w.chars().map(|c| format!("{c}\n")).collect::<String>();
    let src_old = "old\n".repeat(4) + "common\n" + &"old\n".repeat(4);
    let src_new = "new\n".to_owned() + &"common\n".repeat(4) + "new\n" + &lines(27, "extra");
    let (t_old, t_new) = (letters("ccadaddac"), letters("cacadcdab"));

    // The cancelling pair (Git default 33/9 + 3/3; histogram 32/8 + 4/4; both 36/12).
    let (got, _) = pr_stats(
        &[
            ("src/lib.rs", Some(&src_old), Some(&src_new), (32, 8)),
            ("tests/case.rs", Some(&t_old), Some(&t_new), (4, 4)),
        ],
        (36, 12),
    )
    .await;
    assert_eq!(
        counts(&got.unwrap()),
        [("src/lib.rs", 33, 9), ("tests/case.rs", 3, 3)]
    );

    // Added and removed files keep Forgejo's counts; no blob is read for them.
    let (got, calls) = pr_stats(
        &[
            ("a.rs", None, Some("x\ny\n"), (2, 0)),
            ("b.rs", Some("p\n"), None, (0, 1)),
        ],
        (2, 1),
    )
    .await;
    assert_eq!(counts(&got.unwrap()), [("a.rs", 2, 0), ("b.rs", 0, 1)]);
    assert!(
        !calls.iter().any(|c| c.contains("/git/blobs/")),
        "{calls:?}"
    );

    // One file whose default count cannot be shown exact takes the totals' remainder.
    // 300 reversed lines: a kept-line edit of 598, past the exact bound (Git: 299/299).
    let up = lines(300, "l");
    let down: String = (0..300).rev().map(|i| format!("l{i}\n")).collect();
    let (got, _) = pr_stats(
        &[
            ("big.rs", Some(&up), Some(&down), (299, 299)),
            ("src/lib.rs", Some(&src_old), Some(&src_new), (32, 8)),
        ],
        (332, 308),
    )
    .await;
    assert_eq!(
        counts(&got.unwrap()),
        [("big.rs", 299, 299), ("src/lib.rs", 33, 9)]
    );

    // Two such files cannot be separated: pull_diff_stats refuses naming both files.
    let (got, _) = pr_stats(
        &[
            ("big.rs", Some(&up), Some(&down), (299, 299)),
            ("big2.rs", Some(&up), Some(&down), (299, 299)),
        ],
        (598, 598),
    )
    .await;
    assert!(
        matches!(
            &got,
            Err(Error::IncompleteComparison(why))
                if why.contains("big.rs") && why.contains("big2.rs")
        ),
        "{got:?}"
    );

    // hgl-ai#1990: two large files (>4,000 kept lines each, >16M N*M cells) with edits
    // inside xdiff's exact cost get exact Git default line counts under Myers' search.
    let make_large = |tag: &str| {
        let old: Vec<String> = (0..4500).map(|i| format!("{tag}_line_{i}\n")).collect();
        let mut new = old.clone();
        new[10] = format!("{tag}_top_change\n");
        new.insert(2250, format!("{tag}_mid_insert\n"));
        new[4490] = format!("{tag}_bot_change\n");
        (old.concat(), new.concat())
    };
    let (large_a_old, large_a_new) = make_large("service");
    let (large_b_old, large_b_new) = make_large("jobs");
    let (got, _) = pr_stats(
        &[
            (
                "crates/build/src/service.rs",
                Some(&large_a_old),
                Some(&large_a_new),
                (3, 2),
            ),
            (
                "crates/build/tests/jobs.rs",
                Some(&large_b_old),
                Some(&large_b_new),
                (3, 2),
            ),
        ],
        (6, 4),
    )
    .await;
    assert_eq!(
        counts(&got.unwrap()),
        [
            ("crates/build/src/service.rs", 3, 2),
            ("crates/build/tests/jobs.rs", 3, 2),
        ]
    );

    // Exact counts that do not add up to Git's totals: refused, not adjusted.
    let (got, _) = pr_stats(
        &[("src/lib.rs", Some(&src_old), Some(&src_new), (32, 8))],
        (32, 8),
    )
    .await;
    assert!(
        matches!(got, Err(Error::IncompleteComparison(_))),
        "{got:?}"
    );
}

/// hgl-ai#1990: `pull_tier_diff` preserves proven lower bounds when more than one file
/// lacks exact Git default line counts (or when `.gitattributes` applies alongside an
/// uncounted file), while still refusing inconsistent PR totals.
#[tokio::test]
async fn pr_tier_diff_keeps_proven_bounds_when_multiple_files_lack_default_counts() {
    use crate::forge::LineCountBound;
    let lines = |n: usize, tag: &str| (0..n).map(|i| format!("{tag}{i}\n")).collect::<String>();
    let up = lines(300, "l");
    let down: String = (0..300).rev().map(|i| format!("l{i}\n")).collect();

    // Two files past MAX_EXACT_COST: both carry `AtLeast(511)` plus Git's exact PR total.
    let fx = forgejo(pr_stats_script(
        &[
            ("big.rs", Some(&up), Some(&down), (299, 299)),
            ("big2.rs", Some(&up), Some(&down), (299, 299)),
        ],
        (598, 598),
        None,
    ));
    let diff =
        fx.f.pull_tier_diff("alpha", 7, MOVED_MAIN, HEAD)
            .await
            .unwrap();
    assert_eq!(diff.total_changes, Some(1196));
    assert_eq!(
        diff.files
            .iter()
            .map(|f| (f.path.as_str(), f.counts))
            .collect::<Vec<_>>(),
        vec![
            ("big.rs", LineCountBound::AtLeast(511)),
            ("big2.rs", LineCountBound::AtLeast(511)),
        ]
    );

    // Uncounted file alongside `-diff` attribute: `total_changes` is `None`, bounds preserved.
    let dist = "crates/console/web/dist/** linguist-generated -diff\n";
    let fx = forgejo(pr_stats_script(
        &[
            ("big.rs", Some(&up), Some(&down), (299, 299)),
            (
                "crates/console/web/dist/assets/index.js",
                Some(&lines(41, "a")),
                Some(&lines(41, "b")),
                (41, 41),
            ),
        ],
        (340, 340),
        Some(dist),
    ));
    let diff =
        fx.f.pull_tier_diff("alpha", 7, MOVED_MAIN, HEAD)
            .await
            .unwrap();
    assert_eq!(diff.total_changes, None);
    assert_eq!(
        diff.files
            .iter()
            .map(|f| (f.path.as_str(), f.counts))
            .collect::<Vec<_>>(),
        vec![
            ("big.rs", LineCountBound::AtLeast(511)),
            (
                "crates/console/web/dist/assets/index.js",
                LineCountBound::Exact {
                    additions: 0,
                    deletions: 0,
                }
            ),
        ]
    );

    // Server totals smaller than the proven lower bounds: still refused as inconsistent.
    let fx = forgejo(pr_stats_script(
        &[
            ("big.rs", Some(&up), Some(&down), (299, 299)),
            ("big2.rs", Some(&up), Some(&down), (299, 299)),
        ],
        (100, 100),
        None,
    ));
    assert!(matches!(
        fx.f.pull_tier_diff("alpha", 7, MOVED_MAIN, HEAD).await,
        Err(Error::IncompleteComparison(_))
    ));
}

/// r16 6011: a type change between a blob and a submodule counts the blob's lines on its
/// side and one line for the pointer, as `git diff --numstat` does (blob(3) -> submodule
/// 1/3, submodule -> blob(2) 2/1); a binary blob makes the whole entry binary (0/0).
#[tokio::test]
async fn type_changes_between_blob_and_submodule_count_the_blob() {
    let run = |old_kind: &'static str,
               new_kind: &'static str,
               text: &'static [u8],
               git: (u64, u64)| async move {
        let entry = |kind: &str| {
            if kind == "commit" {
                ("x", "160000", "commit", sha('c'))
            } else {
                ("x", "100644", "blob", sha('b'))
            }
        };
        let (o, n) = (entry(old_kind), entry(new_kind));
        let mut p = pr(7, HEAD);
        p["changed_files"] = json!(1);
        // Forgejo's totals are Git's default; its per-file counts below are not used.
        p["additions"] = json!(git.0);
        p["deletions"] = json!(git.1);
        let fx = forgejo(
            script()
                .ok(&format!("{R}/pulls/7"), &p.to_string())
                .page(
                    &range_url(MOVED_MAIN, HEAD),
                    &json!([commit(HEAD, &[MAIN])]).to_string(),
                    1,
                    None,
                )
                .page(
                    &format!("{R}/pulls/7/files?limit=50"),
                    &json!([{"filename": "x", "status": "changed", "additions": 9, "deletions": 9}])
                        .to_string(),
                    1,
                    None,
                )
                .ok(&tree_url(MAIN, 1, true), &tree(MAIN, 1, 1, &[(o.0, o.1, o.2, &o.3)]))
                .ok(&tree_url(HEAD, 1, true), &tree(HEAD, 1, 1, &[(n.0, n.1, n.2, &n.3)]))
                .ok(&format!("{R}/git/blobs/{}", sha('b')), &blob(&sha('b'), text)),
        );
        let got = fx.f.pull_diff_stats("alpha", 7, MOVED_MAIN, HEAD).await;
        got.map(|f| (f[0].additions, f[0].deletions))
    };
    assert_eq!(
        run("blob", "commit", b"a\nb\nc\n", (1, 3)).await.unwrap(),
        (1, 3)
    );
    assert_eq!(
        run("commit", "blob", b"p\nq\n", (2, 1)).await.unwrap(),
        (2, 1)
    );
    assert_eq!(
        run("blob", "commit", b"a\0b\nc\n", (0, 0)).await.unwrap(),
        (0, 0)
    );
    // The earlier answer for this case (the pointer only, 1/0) does not add up to Git's
    // totals: refused rather than accepted.
    assert!(run("blob", "commit", b"a\nb\nc\n", (1, 0)).await.is_err());
}

/// Forgejo's Git does not apply `.gitattributes` (PR 812 on the live forge: it counted the
/// lines of `-diff` bundles that Git reports as binary), so the `diff` attribute is applied
/// here, and Forgejo's totals are used only where no attribute applies (r5 5891's controls).
#[tokio::test]
async fn pr_diff_stats_apply_the_diff_attribute() {
    let lines = |n: usize, tag: &str| (0..n).map(|i| format!("{tag}{i}\n")).collect::<String>();
    let dist = "crates/console/web/dist/** linguist-generated -diff\n";
    // A `-diff` bundle with 41 lines replaced: binary to Git (Forgejo counts 41/41).
    let (got, _) = pr_stats_with(
        &[(
            "crates/console/web/dist/assets/index.js",
            Some(&lines(41, "a")),
            Some(&lines(41, "b")),
            (41, 41),
        )],
        (41, 41),
        Some(dist),
    )
    .await;
    assert_eq!(
        counts(&got.unwrap()),
        [("crates/console/web/dist/assets/index.js", 0, 0)]
    );
    // `source.dat diff` makes an added NUL-containing file text: 41 lines (Forgejo: 0/0).
    let dat = "\0".to_owned() + &lines(41, "row");
    let (got, _) = pr_stats_with(
        &[("source.dat", None, Some(&dat), (0, 0))],
        (0, 0),
        Some("source.dat diff\n"),
    )
    .await;
    assert_eq!(counts(&got.unwrap()), [("source.dat", 41, 0)]);
    // With an attribute in play the totals are not Git's: no remainder is taken from them.
    let up = lines(300, "l");
    let down: String = (0..300).rev().map(|i| format!("l{i}\n")).collect();
    let (got, _) = pr_stats_with(
        &[
            ("big.rs", Some(&up), Some(&down), (299, 299)),
            (
                "crates/console/web/dist/assets/index.js",
                Some(&lines(41, "a")),
                Some(&lines(41, "b")),
                (41, 41),
            ),
        ],
        (340, 340),
        Some(dist),
    )
    .await;
    assert!(
        matches!(got, Err(Error::IncompleteComparison(_))),
        "{got:?}"
    );
    // r6 6176: Git discards a line with an invalid attribute name (`#` here), so 41 added
    // source lines stay 41/0 and are not taken for binary.
    let src = lines(41, "s");
    let (got, _) = pr_stats_with(
        &[("src/lib.rs", None, Some(&src), (41, 0))],
        (41, 0),
        Some("*.rs -diff # generated\n"),
    )
    .await;
    assert_eq!(counts(&got.unwrap()), [("src/lib.rs", 41, 0)]);
    // r6 6176: Git separates fields at ASCII blanks only, so the NBSP belongs to the
    // pattern, which names another file: `src/lib.rs` stays 41/0.
    let (got, _) = pr_stats_with(
        &[("src/lib.rs", None, Some(&src), (41, 0))],
        (41, 0),
        Some("src/lib.rs\u{a0}copy -diff\n"),
    )
    .await;
    assert_eq!(counts(&got.unwrap()), [("src/lib.rs", 41, 0)]);
    // r6 6214: Git reads a line only up to a NUL, so `-diff` after one does not apply. A
    // NUL-holding `.gitattributes` cannot be reproduced: refused, never 0/0.
    let (got, _) = pr_stats_with(
        &[("src/lib.rs", None, Some(&src), (41, 0))],
        (41, 0),
        Some("*.rs a=x\0 -diff\n"),
    )
    .await;
    assert!(
        matches!(got, Err(Error::IncompleteComparison(_))),
        "{got:?}"
    );
    // A diff driver cannot be reproduced.
    let (got, _) = pr_stats_with(
        &[("a.rs", Some("a\n"), Some("b\n"), (1, 1))],
        (1, 1),
        Some("*.rs diff=rust\n"),
    )
    .await;
    assert!(
        matches!(got, Err(Error::IncompleteComparison(_))),
        "{got:?}"
    );
}

/// r5 5948: for another merge base the comparison is refused before any statistics are
/// read, so the pull request's own (here inconsistent) counts never decide the error.
#[tokio::test]
async fn pr_diff_stats_check_the_comparison_before_reading_statistics() {
    let mut p = pr(7, HEAD);
    p["additions"] = json!(999);
    let fx = forgejo(script().ok(&format!("{R}/pulls/7"), &p.to_string()).page(
        &range_url(MOVED_MAIN, HEAD),
        &json!([commit(HEAD, &[&sha('9')])]).to_string(),
        1,
        None,
    ));
    let got = fx.f.pull_diff_stats("alpha", 7, MOVED_MAIN, HEAD).await;
    assert!(
        matches!(got, Err(Error::IncompleteComparison(_))),
        "{got:?}"
    );
    assert!(
        !fx.t.calls().iter().any(|c| c.contains("/files")),
        "{:?}",
        fx.t.calls()
    );
    // A pull request at another head is refused before the merge base is computed.
    let fx = forgejo(script().ok(&format!("{R}/pulls/7"), &pr(7, OTHER_HEAD).to_string()));
    assert!(
        fx.f.pull_diff_stats("alpha", 7, MOVED_MAIN, HEAD)
            .await
            .is_err()
    );
    assert_eq!(fx.t.calls().len(), 1);
}

/// hgl-ai#1866: a draft reads with the title it was given, without the prefix that marks it.
/// Only a draft's one leading mark is taken off.
#[test]
fn a_draft_title_reads_without_the_wip_prefix() {
    for (draft, raw, read) in [
        (true, "WIP: Batch 1: #2", "Batch 1: #2"),
        (false, "WIP: Batch 1: #2", "WIP: Batch 1: #2"),
        (true, "WIP: WIP: twice", "WIP: twice"),
        (true, "[WIP] another mark", "[WIP] another mark"),
    ] {
        let mut v = pr(7, HEAD);
        v["draft"] = json!(draft);
        v["title"] = json!(raw);
        let got = parse_forgejo_pr(&v).unwrap();
        assert_eq!((got.title.as_str(), got.draft), (read, draft), "{raw}");
    }
}

/// r5 5948: landing readiness reads the live pull request: a cached mergeable flag is not
/// evidence once the pull request moved, became unmergeable, or `main` advanced past the
/// base its mergeability was computed for.
#[tokio::test]
async fn landing_merge_ready_binds_the_live_pull_request() {
    let cached = parse_forgejo_pr(&pr(7, HEAD)).unwrap();
    let ready = |live: Value, main_now: &str| {
        let main_now = main_now.to_owned();
        let cached = cached.clone();
        async move {
            let fx = forgejo(
                script()
                    .ok(&format!("{R}/pulls/7"), &live.to_string())
                    .ok(&format!("{R}/branches/main"), &branch(&main_now)),
            );
            fx.f.landing_merge_ready("alpha", &cached, MAIN, HEAD).await
        }
    };
    // Unchanged pair: ready.
    assert!(ready(pr(7, HEAD), MAIN).await.unwrap());
    // Moved to another head and unmergeable.
    let mut moved = pr(7, OTHER_HEAD);
    moved["mergeable"] = json!(false);
    assert!(!ready(moved, MAIN).await.unwrap());
    // Unmergeable at the same head.
    let mut conflicted = pr(7, HEAD);
    conflicted["mergeable"] = json!(false);
    assert!(!ready(conflicted, MAIN).await.unwrap());
    // `main` advanced: the mergeability shown was computed for the old base.
    assert!(!ready(pr(7, HEAD), MOVED_MAIN).await.unwrap());
    let mut rebased = pr(7, HEAD);
    rebased["base"]["sha"] = json!(MOVED_MAIN);
    assert!(!ready(rebased, MAIN).await.unwrap());
}

/// Ruling A on #832 (and r5 5891): with another merge base Forgejo has no Git line counts,
/// so the comparison is incomplete; no blob is read and nothing is counted here, so Git's
/// diff heuristics and `.gitattributes` are never approximated (tier fails closed).
#[tokio::test]
async fn diff_stats_for_another_merge_base_are_incomplete() {
    let merged = sha('9');
    let fx = forgejo(
        script()
            .page(
                &range_url(MOVED_MAIN, HEAD),
                &json!([commit(HEAD, &[&merged])]).to_string(),
                1,
                None,
            )
            .page(&format!("{R}/pulls/7/files?limit=50"), "[]", 0, None)
            .ok(&format!("{R}/pulls/7"), &{
                let mut p = pr(7, HEAD);
                p["changed_files"] = json!(0);
                p["additions"] = json!(0);
                p["deletions"] = json!(0);
                p.to_string()
            }),
    );
    let got = fx.f.pull_diff_stats("alpha", 7, MOVED_MAIN, HEAD).await;
    assert!(
        matches!(got, Err(Error::IncompleteComparison(_))),
        "{got:?}"
    );
    assert!(
        !fx.t.calls().iter().any(|c| c.contains("/git/blobs/")),
        "{:?}",
        fx.t.calls()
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
async fn owner_history_binds_only_a_unique_publication_by_the_same_reviewer_on_the_pr() {
    let target = LandingTarget::from_full("org-alpha/alpha", 7, HEAD).unwrap();
    let reviews = (1..=6)
        .map(|id| {
            json!({
                "id": id, "user": {"login": "org-alpha"}, "state": "APPROVED",
                "commit_id": HEAD, "submitted_at": "2001-01-01T00:00:00Z"
            })
        })
        .collect::<Vec<_>>();
    let at = "2020-01-01T00:00:00Z";
    let events = json!([
        {"id": 11, "type": "review", "review_id": 1, "user": {"login": "ORG-ALPHA"}, "created_at": at},
        {"id": 12, "type": "review", "review_id": 2, "user": {"login": "other"}, "created_at": at},
        {"id": 13, "type": "comment", "review_id": 3, "user": {"login": "org-alpha"}, "created_at": at},
        {"id": 14, "type": "review", "review_id": 4, "user": {"login": "org-alpha"}, "created_at": at},
        {"id": 15, "type": "review", "review_id": 4, "user": {"login": "org-alpha"}, "created_at": at},
        {"id": 16, "type": "review", "review_id": 5, "user": {"login": "org-alpha"}},
        {"id": 17, "type": "review", "review_id": 99, "user": {"login": "org-alpha"}, "created_at": at}
    ]);
    let fx = forgejo(
        script()
            .page(
                &format!("{R}/pulls/7/reviews?limit=50"),
                &json!(reviews).to_string(),
                6,
                None,
            )
            .page(
                &format!("{R}/issues/7/timeline?limit=50"),
                &events.to_string(),
                7,
                None,
            ),
    );
    let history = fx.f.owner_reviews(&target, true).await.unwrap();
    assert_eq!(history.len(), 6);
    for review in history {
        assert_eq!(
            review.published_at.as_deref(),
            (review.id == 1).then_some(at)
        );
    }
}

#[tokio::test]
async fn owner_history_uses_only_the_first_proven_dismissal_of_each_review() {
    let target = LandingTarget::from_full("org-alpha/alpha", 7, HEAD).unwrap();
    let reviews = (1..=4)
        .map(|id| {
            json!({
                "id":id, "user":{"login":"org-alpha"}, "commit_id":HEAD,
                "state":if id == 4 { "REQUEST_CHANGES" } else { "APPROVED" },
                "dismissed":id != 2
            })
        })
        .collect::<Vec<_>>();
    let events = json!([
        {"id":11,"type":"dismiss_review","review_id":2,"created_at":"1970-01-01T00:00:05Z"},
        {"id":12,"type":"dismiss_review","review_id":2,"created_at":"1970-01-01T00:00:03Z"},
        {"id":13,"type":"dismiss_review","review_id":3,"created_at":"bad"},
        {"id":14,"type":"dismiss_review","review_id":3,"created_at":"1970-01-01T00:00:05Z"},
        {"id":15,"type":"dismiss_review","review_id":4,"created_at":"1970-01-01T00:00:05Z"}
    ]);
    let fx = forgejo(
        script()
            .page(
                &format!("{R}/pulls/7/reviews?limit=50"),
                &json!(reviews).to_string(),
                4,
                None,
            )
            .page(
                &format!("{R}/issues/7/timeline?limit=50"),
                &events.to_string(),
                5,
                None,
            ),
    );
    let history = fx.f.owner_reviews(&target, true).await.unwrap();
    assert_eq!(history[0].decision_at(2), ReviewState::ChangesRequested);
    assert_eq!(history[1].decision_at(2), ReviewState::Dismissed);
    assert_eq!(history[2].state, ReviewState::Approved);
    assert_eq!(history[2].decision_at(2), ReviewState::Approved);
    assert_eq!(history[2].decision_at(3), ReviewState::Dismissed);
    assert_eq!(history[3].decision_at(2), ReviewState::Dismissed);
}

#[tokio::test]
async fn owner_history_replays_owner_decisions_and_possible_bulk_dismissals_in_time_order() {
    let target = LandingTarget::from_full("org-alpha/alpha", 7, HEAD).unwrap();
    let reviews = [8, 5, 7, 9].map(|id| {
        json!({
            "id": id, "user":{"login": if id == 9 { "other" } else { "org-alpha" }},
            "commit_id":HEAD, "state":"APPROVED", "dismissed":id == 8
        })
    });
    let publication = |id, second| {
        json!({
            "id":id, "type":"review", "review_id":id, "user":{"login":"org-alpha"},
            "created_at":format!("1970-01-01T00:00:{second:02}Z")
        })
    };
    let dismissal = |id, review, second| {
        json!({
            "id":id, "type":"dismiss_review", "review_id":review, "user":{"login":"admin"},
            "created_at":format!("1970-01-01T00:00:{second:02}Z")
        })
    };
    // IDs reflect draft creation. A dismissal on another user's review is
    // unrelated, while either dismissal of #8 might have included priors.
    let events = [
        dismissal(14, 8, 12),
        publication(7, 9),
        dismissal(13, 8, 6),
        publication(5, 4),
        dismissal(12, 9, 2),
        publication(8, 1),
    ];
    let fx = forgejo(
        script()
            .page(
                &format!("{R}/pulls/7/reviews?limit=50"),
                &json!(reviews).to_string(),
                4,
                None,
            )
            .page(
                &format!("{R}/issues/7/timeline?limit=50"),
                &json!(events).to_string(),
                6,
                None,
            ),
    );
    let history = fx.f.owner_reviews(&target, true).await.unwrap();
    for (id, until) in [(8, 6), (5, 6), (7, 12)] {
        let review = history.iter().find(|r| r.id == id).unwrap();
        assert_eq!(review.decision_at(until - 1), ReviewState::Approved);
        assert_eq!(review.decision_at(until), ReviewState::Dismissed);
        assert_eq!(crate::merge::approved(review, &target), id != 8);
    }
}

#[tokio::test]
async fn owner_history_cannot_date_a_silent_dismissal_from_an_unbound_repeat() {
    let target = LandingTarget::from_full("org-alpha/alpha", 7, HEAD).unwrap();
    let reviews = [1, 2, 3].map(|id| {
        json!({
            "id":id, "user":{"login":"org-alpha"}, "commit_id":HEAD,
            "state":"APPROVED", "dismissed":id == 1
        })
    });
    let events = json!([
        {"id":10,"type":"review","review_id":1,"user":{"login":"org-alpha"},"created_at":"1970-01-01T00:00:01Z"},
        {"id":11,"type":"review","review_id":2,"user":{"login":"other"},"created_at":"1970-01-01T00:00:05Z"},
        {"id":12,"type":"review","review_id":3,"user":{"login":"org-alpha"},"created_at":"1970-01-01T00:00:01Z"}
    ]);
    let fx = forgejo(
        script()
            .page(
                &format!("{R}/pulls/7/reviews?limit=50"),
                &json!(reviews).to_string(),
                3,
                None,
            )
            .page(
                &format!("{R}/issues/7/timeline?limit=50"),
                &events.to_string(),
                3,
                None,
            ),
    );
    let history = fx.f.owner_reviews(&target, true).await.unwrap();
    assert_eq!(history[2].dismissal.unwrap().first_at, None);
    assert_eq!(history[2].decision_at(3), ReviewState::Dismissed);
}

#[tokio::test]
async fn owner_history_keeps_current_approval_without_a_readable_timeline() {
    let target = LandingTarget::from_full("org-alpha/alpha", 7, HEAD).unwrap();
    let reviews = json!([{
        "id": 1, "user": {"login": "org-alpha"}, "state": "APPROVED",
        "commit_id": HEAD, "submitted_at": "2001-01-01T00:00:00Z"
    }]);
    let fx = forgejo(
        script()
            .page(
                &format!("{R}/pulls/7/reviews?limit=50"),
                &reviews.to_string(),
                1,
                None,
            )
            .status(&format!("{R}/issues/7/timeline?limit=50"), 403),
    );
    let history = fx.f.owner_reviews(&target, true).await.unwrap();
    assert_eq!(history.len(), 1);
    assert!(crate::merge::approved(&history[0], &target));
    assert_eq!(history[0].published_at, None);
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
            .ok(&format!("{R}/pulls/7"), &pr(7, HEAD).to_string())
            .ok(&format!("{R}/branches/main"), &branch(MAIN)),
    );
    let latest = fx.f.latest_owner_review(&target).await.unwrap().unwrap();
    assert_eq!((latest.id, latest.state), (7, ReviewState::Dismissed));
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
    // Forgejo's combined status: the latest status of each context, naming its commit.
    let st = json!({"sha": HEAD, "total_count": 3, "statuses": [
        {"id": 3, "context": "build", "status": "success"},
        {"id": 2, "context": "lint", "status": "pending"},
        {"id": 4, "context": "docs", "status": "warning"}
    ]});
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
            .reply(&status_url(1), 200, &st.to_string(), Some(3), None),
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

/// A landing here is finished when `merge_at_head` answers (slice 3c): there is never an
/// accepted request to poll, and asking makes no request.
#[tokio::test]
async fn there_is_no_merge_to_poll() {
    let fx = forgejo(script());
    let err = fx.f.poll_merge("alpha", 7, "u").await.unwrap_err();
    assert!(
        matches!(err, Error::Unsupported(ref op) if op == "poll_merge"),
        "{err}"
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
/// `HGL_FORGEJO_CLOSES` (an issue the pull request closes), and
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
    // Line counts of the pull request's own diff equal Git's default, file by file (r5 5948).
    // Exact or refused (a large rewrite of two or more modified files), never a wrong count.
    match f.pull_diff_stats(&repo, pr, &base, &head).await {
        Err(Error::IncompleteComparison(why)) => eprintln!("pull_diff_stats refused: {why}"),
        other => {
            let stats = other.unwrap();
            eprintln!("pull_diff_stats answered for {} files", stats.len());
            assert_eq!(stats.len(), tier.changed_files);
            let mut got: Vec<(u64, u64)> =
                stats.iter().map(|s| (s.additions, s.deletions)).collect();
            let mut want: Vec<(u64, u64)> =
                git(&["diff", "--numstat", "-M", &format!("{base}...{head}")])
                    .lines()
                    .map(|l| {
                        let mut cols = l.split('\t');
                        (
                            cols.next().unwrap().parse().unwrap_or(0),
                            cols.next().unwrap().parse().unwrap_or(0),
                        )
                    })
                    .collect();
            got.sort();
            want.sort();
            assert_eq!(got, want);
        }
    }
    // Ruling A: a comparison whose merge base is not the pull request's has no Forgejo line
    // counts: the pull request's head against its own parent, when that is not the merge base.
    let parent = git(&["rev-parse", &format!("{head}^")]).trim().to_owned();
    if parent != merge_base {
        assert!(matches!(
            f.pull_diff_stats(&repo, pr, &parent, &head).await,
            Err(Error::IncompleteComparison(_))
        ));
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

mod two_b;

/// Integration tier (#832 PR 2): the fleet reads (round, backlog, intake, access) of one
/// Forgejo repository, checked against what Git and the forge's own counts say, read apart
/// from the fleet code: `main` and each open pull request's head from `git ls-remote`, the
/// repository's open issue count, and each label's open issue count from a filtered list's
/// `X-Total-Count`. Read-only; the same environment as `live_forgejo_reads_agree_with_git`
/// (`HGL_FORGEJO_WEB`, `_API`, `_OWNER`, `_REPO`, `_TOKEN_FILE`, `_CHECKOUT`, a clone whose
/// `origin` is that repository); skipped when unset.
#[cfg(feature = "integration-tests")]
#[tokio::test]
async fn live_forgejo_fleet_reads_agree_with_git_and_counts() {
    use std::collections::BTreeMap;

    use crate::forge::FleetReads;
    use crate::forge::forgejo::ForgejoFleet;
    use crate::forge::http::{self, Http, Request, Transport};

    let var = |k: &str| std::env::var(k).ok().filter(|v| !v.is_empty());
    let (Some(web), Some(api), Some(owner), Some(repo), Some(token), Some(checkout)) = (
        var("HGL_FORGEJO_WEB"),
        var("HGL_FORGEJO_API"),
        var("HGL_FORGEJO_OWNER"),
        var("HGL_FORGEJO_REPO"),
        var("HGL_FORGEJO_TOKEN_FILE"),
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
        api.clone(),
        String::new(),
    );
    let forge = ForgejoForge::from_resolved(
        resolved,
        RoleCredential {
            token_file: Some(token.clone().into()),
            ..RoleCredential::default()
        },
    )
    .unwrap();
    let mut fleet_settings = settings();
    fleet_settings.repos = vec![repo.clone()];
    let fleet = ForgejoFleet::new(fleet_settings.clone(), vec![(repo.clone(), forge)]);
    fleet.check_access().await.unwrap();
    assert_eq!(fleet.read_resume_at().await, None);

    // Round: `main` and every open pull request's head as Git's refs give them.
    let round = fleet.open_pull_requests().await.unwrap();
    assert!(round.missing.is_empty());
    assert_eq!(round.allowance, crate::table::RateLimit::unmetered());
    let r = round.repo(&repo).unwrap();
    let refs: BTreeMap<String, String> =
        git(&["ls-remote", "origin", "refs/heads/main", "refs/pull/*/head"])
            .lines()
            .filter_map(|l| l.split_once('\t'))
            .map(|(sha, name)| (name.to_owned(), sha.to_owned()))
            .collect();
    assert_eq!(
        r.main.as_deref(),
        refs.get("refs/heads/main").map(String::as_str)
    );
    let pulls = r.pulls.as_ref().unwrap();
    assert!(r.complete && !r.more && r.listed == pulls.len());
    for p in pulls {
        assert_eq!(
            refs.get(&format!("refs/pull/{}/head", p.number)),
            Some(&p.head),
            "#{}",
            p.number
        );
        assert!(p.labels_complete && p.conversation.gap.is_none());
    }
    // The coordinator's `prs` table from this round: one row per open pull request, at
    // the head Git gives, and the read-back of the rendered table is the same table.
    let read = hgl_ai_proto::utc_stamp(chrono::Utc::now());
    let table = crate::table::Table {
        read: read.clone(),
        rate: Some(round.allowance.clone()),
        rows: crate::table::rows(
            &round,
            &fleet_settings.review_bot,
            &fleet_settings.note_authors,
            &fleet_settings.owner,
            &read,
        )
        .into_iter()
        .map(|i| i.row)
        .collect(),
        conflicts: None,
    };
    let text = table.render();
    assert_eq!(crate::table::Table::parse(&text).render(), text);
    let rows: BTreeMap<u64, &str> = table
        .rows
        .iter()
        .map(|row| (row.number, row.head.as_str()))
        .collect();
    assert_eq!(rows.len(), pulls.len());
    for p in pulls {
        assert_eq!(
            rows.get(&p.number).copied(),
            Some(p.head.as_str()),
            "#{}",
            p.number
        );
    }
    eprintln!("round: {} open pull requests", pulls.len());

    // Backlog: the open issue count and each label's, from the forge's own counts.
    let http = Http::new().unwrap();
    let tok = format!("token {}", std::fs::read_to_string(&token).unwrap().trim());
    let base = format!("{}/repos/{owner}/{repo}", api.trim_end_matches('/'));
    let total = |url: String| {
        let (http, tok) = (&http, &tok);
        async move {
            let reply = http
                .send(Request::get(&url, http::JSON, Some(tok), 1 << 20))
                .await
                .unwrap();
            assert_eq!(reply.status, 200, "{url}");
            reply
                .header("x-total-count")
                .unwrap()
                .parse::<u64>()
                .unwrap()
        }
    };
    let now = chrono::Utc::now();
    let reading = fleet.backlog(now).await.unwrap();
    let b = &reading.backlog;
    assert!(reading.missing.is_empty());
    assert_eq!(
        b.open.get(&repo).copied(),
        Some(total(format!("{base}/issues?state=open&type=issues&limit=1")).await)
    );
    // Parity with GitHub's issue counts (r16 L1/T2): open pull requests are not counted.
    // Read apart from the `type=issues` filter: every open item less the open pull requests.
    let items = total(format!("{base}/issues?state=open&limit=1")).await;
    let open_pulls = total(format!("{base}/pulls?state=open&limit=1")).await;
    assert_eq!(open_pulls, pulls.len() as u64);
    assert_eq!(b.open[&repo], items - open_pulls);
    eprintln!("backlog: open issues exclude {open_pulls} open pull requests");
    for ((_, label), n) in &b.labels {
        let query: String = label
            .bytes()
            .map(|c| match c {
                b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' => {
                    (c as char).to_string()
                }
                _ => format!("%{c:02X}"),
            })
            .collect();
        assert_eq!(
            *n,
            total(format!(
                "{base}/issues?state=open&type=issues&labels={query}&limit=1"
            ))
            .await,
            "{label}"
        );
    }
    // The coordinator's `backlog` as published: its open and label lines are the counts
    // checked above.
    let rendered = b.render();
    assert!(
        rendered.contains(&format!("# open {repo} {}\n", b.open[&repo])),
        "{rendered}"
    );
    for ((_, label), n) in &b.labels {
        assert!(
            rendered.contains(&format!("# label {repo} {label} {n}\n")),
            "{label}"
        );
    }
    let sample = &reading.samples[0];
    assert_eq!(
        (sample.repo.as_str(), sample.open),
        (repo.as_str(), b.open[&repo])
    );
    eprintln!(
        "backlog: {} open, {} labels, {} queued, opened {} closed {} today",
        b.open[&repo],
        b.labels.len(),
        b.queue.len(),
        sample.opened,
        sample.closed
    );

    // Intake: a complete answer, every item changed since `from`, each once.
    let from = now - chrono::Duration::days(2);
    let items = fleet.changed_since(from).await.unwrap().items.unwrap();
    let mut seen = BTreeSet::new();
    for item in &items {
        assert!(item.node.updated_at >= from, "#{}", item.node.number);
        assert!(seen.insert(item.node.number), "#{}", item.node.number);
        if matches!(item.kind, crate::intake::ItemKind::Pr) {
            assert!(item.node.head_branch.is_some(), "#{}", item.node.number);
        }
    }
    eprintln!("intake: {} items changed in two days", items.len());
}

#[tokio::test]
async fn idle_intake_inventory_reads_unlabelled_work_and_only_open_dependencies() {
    use crate::forge::{Adapter, IssueRef, intake::Inventory};
    let open = format!("{R}/issues?state=open&type=issues&limit=50");
    let second = format!("{open}&page=2");
    let dep = format!("{R}/issues/1/dependencies?limit=50");
    let fx = forgejo(script()
        .page(&open, r#"[{"number":2,"state":"open","assignees":[{}]}]"#, 2, Some(&format!("{API}/{second}")))
        .page(&second, r#"[{"number":1,"state":"open","labels":[],"assignees":[]}]"#, 2, None)
        .ok(&format!("{dep}&page=1"), r#"[{"id":71,"state":"closed"},{"id":82,"state":"open","repository":{"full_name":"org/other"},"number":12}]"#)
        .ok(&format!("{dep}&page=2"), "[]"));
    let forge = Adapter::<FakeGh>::Forgejo(fx.f);
    let issues = forge.unassigned("alpha").await.unwrap();
    assert_eq!(issues.len(), 1);
    assert_eq!(issues[0].number, 1);
    assert!(issues[0].labels.is_empty());
    assert_eq!(
        forge.pending_dependencies("alpha", 1).await.unwrap(),
        [IssueRef::new("org/other", 12)]
    );
}
