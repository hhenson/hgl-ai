use crate::{
    ForgejoForge,
    comparison::Figures,
    http::{Reply, scripted::Scripted},
    provider,
};
use serde_json::{Value, json};
use std::sync::Arc;
const HEAD: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const MAIN: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
const R: &str = "repos/Owner/alpha";
const Q: &str = "stat=false&verification=false&files=false";
fn script() -> Scripted {
    Scripted::new("https://forge.example/api/v1")
}
struct Fx {
    t: Arc<Scripted>,
    f: ForgejoForge,
}

impl Fx {
    async fn compare(&self, base: &str, head: &str) -> crate::Result<Vec<String>> {
        self.f
            .compare_files("alpha", base, head, Figures::default())
            .await
    }

    async fn compare_with(
        &self,
        base: &str,
        head: &str,
        limits: Figures,
    ) -> crate::Result<Vec<String>> {
        self.f.compare_files("alpha", base, head, limits).await
    }
}

fn forgejo(t: Scripted) -> Fx {
    let t = Arc::new(t);
    Fx {
        f: provider(t.clone()),
        t,
    }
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
        "sha": sha, "page": page, "total_count": total, "truncated": entries.len() < total,
        "tree": entries.iter().map(|(path, mode, kind, id)| json!({"path": path, "mode": mode, "type": kind, "sha": id})).collect::<Vec<_>>()
    })
    .to_string()
}

fn sha(c: char) -> String {
    c.to_string().repeat(40)
}

/// Comparisons start at the unique best common ancestor: a branch that merged `main`
/// compares against the merged `main` commit, not its old branch point.
#[tokio::test(start_paused = true)]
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
    let files = fx.compare(MAIN, head).await.unwrap();
    assert_eq!(files, ["docs/a.md", "gone.rs", "new.rs", "run.sh"]);
    assert!(
        !fx.t
            .calls()
            .iter()
            .any(|c| c.contains(&format!("git/trees/{old}"))),
        "the old branch point is not the merge base"
    );

    // `head` already on `main`: nothing changed, no tree read.
    let on_main = forgejo(script().page(&range_url(MAIN, head), "[]", 0, None));
    assert!(on_main.compare(MAIN, head).await.unwrap().is_empty());
    assert_eq!(on_main.t.calls().len(), 1);

    // Not a commit: refused before any request.
    let fx = forgejo(script());
    assert!(fx.compare("main", head).await.is_err());
    assert!(fx.t.calls().is_empty());
}

// v2 forgejo_conformance_exact_parents_and_malformed_entries, capped
// comparison and duplicate directories. Exercise the public comparison
// path so a failed proof cannot turn into a successful empty diff.
fn comparison() -> Scripted {
    script().page(
        &range_url(MAIN, HEAD),
        &json!([commit(HEAD, &[MAIN])]).to_string(),
        1,
        None,
    )
}

#[tokio::test(start_paused = true)]
async fn malformed_parent_or_entry_prevents_a_whole_comparison() {
    let bad = json!([{"sha":HEAD,"parents":[{"sha":MAIN},null]}]);
    let fx = forgejo(script().page(&range_url(MAIN, HEAD), &bad.to_string(), 1, None));
    assert!(matches!(
        fx.compare(MAIN, HEAD).await,
        Err(crate::Error::IncompleteComparison(_))
    ));
    for (path, mode, kind, truncated) in [
        (json!(false), "100644", "blob", false),
        (json!("file"), "100644", "tree", false),
        (json!("file"), "040000", "blob", false),
        (json!("file"), "100755", "commit", false),
        (json!("file"), "100644", "blob", true),
    ] {
        let page = json!({"sha":HEAD,"page":1,"total_count":1,"truncated":truncated,
            "tree":[{"path":path,"mode":mode,"type":kind,"sha":sha('d')}]});
        let fx = forgejo(
            comparison()
                .ok(&tree_url(MAIN, 1, true), &tree(MAIN, 1, 0, &[]))
                .ok(&tree_url(HEAD, 1, true), &page.to_string()),
        );
        assert!(
            matches!(
                fx.compare(MAIN, HEAD).await,
                Err(crate::Error::IncompleteComparison(_))
            ),
            "{page}"
        );
    }
}

#[tokio::test(start_paused = true)]
async fn tree_pages_must_complete_without_repeating_directories() {
    let dir = ("docs", "040000", "tree", MAIN);
    let file = ("docs/a.md", "100644", "blob", HEAD);
    // Forgejo reports truncated on both pages, including the final one.
    let first = tree(MAIN, 1, 3, &[dir, file]);
    let pages = || comparison().ok(&tree_url(MAIN, 1, true), &first);
    for bad in [tree(MAIN, 2, 3, &[]), tree(MAIN, 2, 3, &[dir])] {
        let fx = forgejo(pages().ok(&tree_url(MAIN, 2, true), &bad));
        assert!(matches!(
            fx.compare(MAIN, HEAD).await,
            Err(crate::Error::IncompleteComparison(_))
        ));
    }
    let fx = forgejo(
        pages()
            .ok(
                &tree_url(MAIN, 2, true),
                &tree(MAIN, 2, 3, &[("link", "120000", "blob", HEAD)]),
            )
            .ok(
                &tree_url(HEAD, 1, true),
                &tree(HEAD, 1, 1, &[("sub", "160000", "commit", MAIN)]),
            ),
    );
    assert_eq!(
        fx.compare(MAIN, HEAD).await.unwrap(),
        ["docs/a.md", "link", "sub"]
    );
}

#[tokio::test(start_paused = true)]
async fn a_corrupt_reply_is_retryable_and_proves_nothing() {
    let retryable = |result| matches!(result, Err(crate::Error::Response { .. }));
    let two = json!([commit(HEAD, &[&sha('1'), &sha('2')])]).to_string();
    let counted = json!([commit(&sha('1'), &[])]).to_string();
    for (body, count) in [
        (counted.as_str(), None),
        ("<html>Bad gateway</html>", Some(1)),
        ("{}", Some(1)),
    ] {
        let fx = forgejo(script().page(&range_url(MAIN, HEAD), &two, 1, None).reply(
            &count_url(&sha('1'), &sha('2')),
            200,
            body,
            count,
            None,
        ));
        let result = fx.compare(MAIN, HEAD).await;
        assert!(retryable(result), "{body} {count:?}");
    }

    let whole = tree(MAIN, 1, 1, &[("a", "100644", "blob", HEAD)]);
    let without = |field: &str| {
        let mut page: Value = serde_json::from_str(&whole).unwrap();
        page.as_object_mut().unwrap().remove(field);
        page.to_string()
    };
    for body in [
        "<html>Bad gateway</html>".to_owned(),
        whole[..whole.len() - 9].to_owned(),
        without("total_count"),
        without("page"),
        without("sha"),
        without("tree"),
        tree(HEAD, 1, 0, &[]),
        tree(MAIN, 2, 0, &[]),
    ] {
        let fx = forgejo(comparison().ok(&tree_url(MAIN, 1, true), &body));
        let result = fx.compare(MAIN, HEAD).await;
        assert!(retryable(result), "{body}");
    }

    // The first page said that a second one exists.
    let part = tree(MAIN, 1, 2, &[("a", "100644", "blob", HEAD)]);
    let fx = forgejo(comparison().ok(&tree_url(MAIN, 1, true), &part).reply(
        &tree_url(MAIN, 2, true),
        404,
        "",
        None,
        None,
    ));
    let result = fx.compare(MAIN, HEAD).await;
    assert!(retryable(result));
}

fn indexed_sha(tag: u8, index: usize) -> String {
    format!("{tag:02x}{index:038x}")
}

fn query_param<'a>(url: &'a str, key: &str) -> Option<&'a str> {
    let query = url.split_once('?')?.1;
    query.split('&').find_map(|part| part.strip_prefix(key))
}

fn count_calls(fx: &Fx) -> usize {
    let calls = fx.t.calls();
    calls.iter().filter(|c| c.contains("&limit=1&")).count()
}

#[tokio::test(start_paused = true)]
async fn a_branch_that_merged_main_forty_times_has_a_complete_comparison() {
    const MERGES: usize = 40;
    let mains: Vec<String> = (0..=MERGES).map(|i| indexed_sha(0x10, i)).collect();
    let works: Vec<String> = (0..=MERGES)
        .map(|i| {
            if i == MERGES {
                HEAD.to_owned()
            } else {
                indexed_sha(0x20, i)
            }
        })
        .collect();
    let merges: Vec<String> = (0..=MERGES).map(|i| indexed_sha(0x30, i)).collect();

    // Newest-first branch history: work[0] branches from mains[0], then each
    // merge[k] merges mains[k] into work[k-1], followed by work[k], ending at HEAD.
    let mut commits = Vec::with_capacity(2 * MERGES + 1);
    for k in (1..=MERGES).rev() {
        commits.push(commit(&works[k], &[&merges[k]]));
        commits.push(commit(&merges[k], &[&works[k - 1], &mains[k]]));
    }
    commits.push(commit(&works[0], &[&mains[0]]));

    let make = |reverse_order: bool| {
        let mut range = commits.clone();
        if reverse_order {
            range.reverse();
        }
        let mains = mains.clone();
        let handler = Scripted::handler("https://forge.example/api/v1", move |req| {
            if req.url.contains("/commits?") && req.url.contains("&limit=1&") {
                let from = query_param(req.url, "sha=").unwrap();
                let not = query_param(req.url, "not=").unwrap();
                let i = mains.iter().position(|s| s == from).unwrap();
                let j = mains.iter().position(|s| s == not).unwrap();
                let count = i.saturating_sub(j);
                let body = if count == 0 {
                    "[]".to_owned()
                } else {
                    json!([commit(from, &[])]).to_string()
                };
                let reply = Reply::new(200, body).with_header("x-total-count", count.to_string());
                return Ok(reply);
            }
            if req.url.contains("/commits?") {
                let page = query_param(req.url, "page=")
                    .and_then(|p| p.parse::<usize>().ok())
                    .unwrap_or(1);
                let slice = range.chunks(50).nth(page - 1).unwrap_or_default();
                let body = json!(slice).to_string();
                let reply =
                    Reply::new(200, body).with_header("x-total-count", range.len().to_string());
                return Ok(reply);
            }
            if req.url.contains(&format!("/git/trees/{}", mains[MERGES])) {
                return Ok(Reply::new(200, tree(&mains[MERGES], 1, 0, &[])));
            }
            if req.url.contains(&format!("/git/trees/{HEAD}")) {
                let blob = sha('9');
                let entry = (
                    "units/forge/src/comparison.rs",
                    "100644",
                    "blob",
                    blob.as_str(),
                );
                let body = tree(HEAD, 1, 1, &[entry]);
                return Ok(Reply::new(200, body));
            }
            panic!("unexpected URL: {}", req.url);
        });
        forgejo(handler)
    };

    // Normal newest-first order: one ancestry question per older candidate (40, not 41 x 40).
    let fx = make(false);
    let files = fx.compare(MAIN, HEAD).await.unwrap();
    assert_eq!(files, ["units/forge/src/comparison.rs"]);
    assert_eq!(count_calls(&fx), MERGES);

    // Worst-case order (newest merge last): still complete and linear (at most 2 * 40 questions).
    let rev = make(true);
    let files = rev.compare(MAIN, HEAD).await.unwrap();
    assert_eq!(files, ["units/forge/src/comparison.rs"]);
    let rev_calls = count_calls(&rev);
    assert!(
        rev_calls <= 2 * MERGES,
        "expected linear calls: {rev_calls}"
    );

    // Lowering max_boundary refuses before asking any ancestry question, naming count and limit.
    let tight = make(false);
    let limits = Figures {
        max_boundary: 16,
        ..Figures::default()
    };
    let err = tight.compare_with(MAIN, HEAD, limits).await.unwrap_err();
    let crate::Error::IncompleteComparison(msg) = err else {
        panic!("expected incomplete comparison, got {err:?}");
    };
    assert!(msg.contains("41"), "{msg}");
    assert!(msg.contains("16"), "{msg}");
    assert!(msg.contains("max_boundary"), "{msg}");
    assert_eq!(count_calls(&tight), 0);
}

#[tokio::test(start_paused = true)]
async fn multiple_merge_bases_require_a_best_candidate_on_the_first_parent_line() {
    let (old1, old2, side_a, side_b, newer) = (sha('1'), sha('2'), sha('3'), sha('4'), sha('5'));
    let (w1, w2, w3, w4) = (sha('6'), sha('7'), sha('8'), sha('9'));
    let is_anc = |from: &str, not: &str| -> bool {
        from == not
            || from == sha('1')
            || (from == sha('2') && not != sha('1'))
            || (not == sha('5') && (from == sha('3') || from == sha('4')))
    };

    // Two real maximal common ancestors (`side_a` and `side_b`), plus older shared ancestors.
    let range_two = json!([
        commit(HEAD, &[&w3, &side_b]),
        commit(&w3, &[&w2, &side_a]),
        commit(&w2, &[&w1, &old2]),
        commit(&w1, &[&old1]),
    ]);
    let (root, old, a, b) = (old1.clone(), old2.clone(), side_a.clone(), side_b.clone());
    let handler = Scripted::handler("https://forge.example/api/v1", move |req| {
        if req.url.contains("/commits?") && req.url.contains("&limit=1&") {
            let from = query_param(req.url, "sha=").unwrap();
            let not = query_param(req.url, "not=").unwrap();
            let (count, body) = if is_anc(from, not) {
                (0, "[]".to_owned())
            } else {
                (1, json!([commit(from, &[])]).to_string())
            };
            let reply = Reply::new(200, body).with_header("x-total-count", count.to_string());
            return Ok(reply);
        }
        if req.url.contains("/commits?") {
            let reply = Reply::new(200, range_two.to_string()).with_header("x-total-count", "4");
            return Ok(reply);
        }
        if req.url.contains(&format!("/git/commits/{MAIN}?")) {
            return Ok(Reply::new(200, commit(MAIN, &[&old, &a, &b]).to_string()));
        }
        if req.url.contains(&format!("/git/commits/{old}?")) {
            return Ok(Reply::new(200, commit(&old, &[&root]).to_string()));
        }
        if req.url.contains(&format!("/git/commits/{root}?")) {
            return Ok(Reply::new(200, commit(&root, &[]).to_string()));
        }
        panic!("unexpected URL: {}", req.url);
    });
    let fx = forgejo(handler);
    let err = fx.compare(MAIN, HEAD).await.unwrap_err();
    let crate::Error::IncompleteComparison(msg) = err else {
        panic!("expected incomplete comparison, got {err:?}");
    };
    assert!(msg.contains("first-parent history"), "{msg}");
    assert!(
        msg.contains(&format!("best candidates: {side_a}, {side_b}")),
        "{msg}"
    );
    assert!(msg.contains("send Ready again"), "{msg}");

    // When a newer commit dominates both incomparable sides (even placed last in the range),
    // the unique merge base is still found and proven.
    let range_one = json!([
        commit(HEAD, &[&w4, &side_a]),
        commit(&w4, &[&w3, &side_b]),
        commit(&w3, &[&w2, &old2]),
        commit(&w2, &[&w1, &old1]),
        commit(&w1, &[&newer]),
    ]);
    let handler = Scripted::handler("https://forge.example/api/v1", move |req| {
        if req.url.contains("/commits?") && req.url.contains("&limit=1&") {
            let from = query_param(req.url, "sha=").unwrap();
            let not = query_param(req.url, "not=").unwrap();
            let (count, body) = if is_anc(from, not) {
                (0, "[]".to_owned())
            } else {
                (1, json!([commit(from, &[])]).to_string())
            };
            let reply = Reply::new(200, body).with_header("x-total-count", count.to_string());
            return Ok(reply);
        }
        if req.url.contains("/commits?") {
            let reply = Reply::new(200, range_one.to_string()).with_header("x-total-count", "5");
            return Ok(reply);
        }
        if req.url.contains(&format!("/git/trees/{newer}")) {
            return Ok(Reply::new(200, tree(&newer, 1, 0, &[])));
        }
        if req.url.contains(&format!("/git/trees/{HEAD}")) {
            let body = tree(HEAD, 1, 1, &[("a.rs", "100644", "blob", &sha('f'))]);
            return Ok(Reply::new(200, body));
        }
        panic!("unexpected URL: {}", req.url);
    });
    let fx = forgejo(handler);
    let files = fx.compare(MAIN, HEAD).await.unwrap();
    assert_eq!(files, ["a.rs"]);
}

#[tokio::test(start_paused = true)]
async fn configurable_comparison_limits_are_enforced_and_reject_zero() {
    let defaults = Figures::default();
    assert_eq!(defaults.max_boundary, 64);
    assert_eq!(defaults.max_pages, crate::http::MAX_PAGES);
    assert_eq!(defaults.max_page_bytes, crate::MAX_JSON);
    assert_eq!(defaults.max_bytes, crate::MAX_LIST);
    assert!(defaults.valid().is_ok());
    for zero in [
        Figures {
            max_boundary: 0,
            ..defaults
        },
        Figures {
            max_pages: 0,
            ..defaults
        },
        Figures {
            max_page_bytes: 0,
            ..defaults
        },
        Figures {
            max_bytes: 0,
            ..defaults
        },
    ] {
        assert!(zero.valid().is_err(), "{zero:?}");
    }

    // Commit range exceeding max_pages = 1 reports count and pages.
    let fifty: Vec<Value> = (0..50)
        .map(|i| commit(&indexed_sha(0x40, i), &[MAIN]))
        .collect();
    let body = json!(fifty).to_string();
    let fx = forgejo(script().page(&range_url(MAIN, HEAD), &body, 51, None));
    let one_page = Figures {
        max_pages: 1,
        ..defaults
    };
    let err = fx.compare_with(MAIN, HEAD, one_page).await.unwrap_err();
    let crate::Error::PageLimit(why) = err else {
        panic!("expected page limit, got {err:?}");
    };
    assert!(why.contains("50 of 51"), "{why}");
    assert!(why.contains("1 pages"), "{why}");

    // Tree listing exceeding max_pages = 1 reports count and limit.
    let first = tree(MAIN, 1, 2, &[("a.rs", "100644", "blob", HEAD)]);
    let fx = forgejo(comparison().ok(&tree_url(MAIN, 1, true), &first));
    let err = fx.compare_with(MAIN, HEAD, one_page).await.unwrap_err();
    let crate::Error::IncompleteComparison(why) = err else {
        panic!("expected incomplete comparison, got {err:?}");
    };
    assert!(why.contains("max_pages (1"), "{why}");
    assert!(why.contains("1 of 2"), "{why}");

    // Tree listing exceeding max_bytes reports actual bytes and limit.
    let whole = tree(MAIN, 1, 1, &[("a.rs", "100644", "blob", HEAD)]);
    let limit = whole.len() - 1;
    let fx = forgejo(comparison().ok(&tree_url(MAIN, 1, true), &whole));
    let small_tree = Figures {
        max_bytes: limit,
        ..defaults
    };
    let err = fx.compare_with(MAIN, HEAD, small_tree).await.unwrap_err();
    let crate::Error::IncompleteComparison(why) = err else {
        panic!("expected incomplete comparison, got {err:?}");
    };
    assert!(why.contains(&format!("max_bytes ({limit})")), "{why}");
    assert!(why.contains(&whole.len().to_string()), "{why}");

    // Commit range exceeding max_bytes reports accumulated bytes and limit.
    let range_body = json!([commit(HEAD, &[MAIN])]).to_string();
    let fx = forgejo(comparison());
    let tiny = Figures {
        max_bytes: 10,
        ..defaults
    };
    let err = fx.compare_with(MAIN, HEAD, tiny).await.unwrap_err();
    let crate::Error::IncompleteComparison(why) = err else {
        panic!("expected incomplete comparison, got {err:?}");
    };
    assert!(why.contains(&range_body.len().to_string()), "{why}");
    assert!(why.contains("max_bytes (10)"), "{why}");

    // Single commit page exceeding max_page_bytes names max_page_bytes (not max_bytes),
    // and raising max_page_bytes unblocks it.
    let fx = forgejo(comparison());
    let small_page = Figures {
        max_page_bytes: 10,
        ..defaults
    };
    let err = fx.compare_with(MAIN, HEAD, small_page).await.unwrap_err();
    let crate::Error::IncompleteComparison(why) = err else {
        panic!("expected incomplete comparison, got {err:?}");
    };
    assert!(why.contains("max_page_bytes (10)"), "{why}");
    assert!(!why.contains("max_bytes"), "{why}");

    // Ancestry reply exceeding max_page_bytes names max_page_bytes.
    let two = json!([commit(HEAD, &[&sha('1'), &sha('2')])]).to_string();
    let reply_body = json!([commit(&sha('1'), &[])]).to_string();
    let big_reply = format!("{reply_body}{}", " ".repeat(two.len()));
    let fx = forgejo(script().page(&range_url(MAIN, HEAD), &two, 1, None).reply(
        &count_url(&sha('1'), &sha('2')),
        200,
        &big_reply,
        Some(1),
        None,
    ));
    let count_limit = Figures {
        max_page_bytes: two.len(),
        ..defaults
    };
    let err = fx.compare_with(MAIN, HEAD, count_limit).await.unwrap_err();
    let crate::Error::IncompleteComparison(why) = err else {
        panic!("expected incomplete comparison, got {err:?}");
    };
    let expected = format!("max_page_bytes ({})", two.len());
    assert!(why.contains(&expected), "{why}");
    assert!(!why.contains("max_bytes"), "{why}");

    // Tree page exceeding max_page_bytes names max_page_bytes, and raising it succeeds.
    let tree_limit = Figures {
        max_page_bytes: whole.len() - 1,
        ..defaults
    };
    let fx = forgejo(comparison().ok(&tree_url(MAIN, 1, true), &whole));
    let err = fx.compare_with(MAIN, HEAD, tree_limit).await.unwrap_err();
    let crate::Error::IncompleteComparison(why) = err else {
        panic!("expected incomplete comparison, got {err:?}");
    };
    let expected = format!("max_page_bytes ({})", whole.len() - 1);
    assert!(why.contains(&expected), "{why}");
    assert!(!why.contains("max_bytes"), "{why}");

    let empty = tree(HEAD, 1, 0, &[]);
    let fx = forgejo(
        comparison()
            .ok(&tree_url(MAIN, 1, true), &whole)
            .ok(&tree_url(HEAD, 1, true), &empty),
    );
    let enough_page = Figures {
        max_page_bytes: whole.len(),
        ..defaults
    };
    let files = fx.compare_with(MAIN, HEAD, enough_page).await.unwrap();
    assert_eq!(files, ["a.rs"]);
}

#[tokio::test(start_paused = true)]
async fn train_comparison_keeps_changes_from_both_branch_versions() {
    let (main_before_train, v1, author_merge) = (sha('1'), sha('2'), sha('3'));
    let range = json!([
        commit(HEAD, &[&author_merge]),
        commit(&author_merge, &[&v1, &main_before_train]),
    ]);
    let fx = forgejo(
        script()
            .page(&range_url(MAIN, HEAD), &range.to_string(), 2, None)
            .counted(&v1, &main_before_train, 1)
            .counted(&main_before_train, &v1, 1)
            .counted(&main_before_train, &v1, 1)
            .ok(
                &format!("{R}/git/commits/{MAIN}?{Q}"),
                &commit(MAIN, &[&main_before_train, &v1]).to_string(),
            )
            .ok(
                &tree_url(&main_before_train, 1, true),
                &tree(&main_before_train, 1, 0, &[]),
            )
            .ok(
                &tree_url(HEAD, 1, true),
                &tree(
                    HEAD,
                    1,
                    2,
                    &[
                        ("landed", "100644", "blob", &sha('4')),
                        ("later", "100644", "blob", &sha('5')),
                    ],
                ),
            ),
    );
    assert_eq!(fx.compare(MAIN, HEAD).await.unwrap(), ["landed", "later"]);
    assert_eq!(count_calls(&fx), 3);
}

#[tokio::test(start_paused = true)]
async fn first_parent_walk_limits_keep_the_candidates_and_recovery_advice() {
    let (a, b, parent) = (sha('1'), sha('2'), sha('3'));
    let row = commit(MAIN, &[&parent, &a, &b]).to_string();
    let defaults = Figures::default();
    for (field, limits) in [
        (
            "max_pages",
            Figures {
                max_pages: 1,
                ..defaults
            },
        ),
        (
            "max_page_bytes",
            Figures {
                max_page_bytes: row.len() - 1,
                ..defaults
            },
        ),
        (
            "max_bytes",
            Figures {
                max_bytes: row.len() - 1,
                ..defaults
            },
        ),
    ] {
        let fx = forgejo(script().ok(&format!("{R}/git/commits/{MAIN}?{Q}"), &row));
        let err =
            fx.f.first_parent_merge_base(R, MAIN, &[&a, &b], limits)
                .await
                .unwrap_err();
        let crate::Error::IncompleteComparison(why) = err else {
            panic!("expected incomplete comparison, got {err:?}");
        };
        assert!(why.contains(field), "{why}");
        assert!(why.contains("send Ready again"), "{why}");
        assert!(
            why.contains(&format!("boundary candidates: {a}, {b}")),
            "{why}"
        );
    }
}

#[tokio::test(start_paused = true)]
async fn malformed_first_parent_commit_parents_are_retryable() {
    let (a, b) = (sha('1'), sha('2'));
    for row in [
        json!({"sha": MAIN}),
        json!({"sha": MAIN, "parents": [null]}),
    ] {
        let fx = forgejo(script().ok(&format!("{R}/git/commits/{MAIN}?{Q}"), &row.to_string()));
        assert!(matches!(
            fx.f.first_parent_merge_base(R, MAIN, &[&a, &b], Figures::default())
                .await,
            Err(crate::Error::Response { .. })
        ));
    }
}
