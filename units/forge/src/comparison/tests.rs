use crate::{ForgejoForge, http::scripted::Scripted, provider};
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
    let files = fx.f.compare_files("alpha", MAIN, head).await.unwrap();
    assert_eq!(files, ["docs/a.md", "gone.rs", "new.rs", "run.sh"]);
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
    assert!(cross.f.compare_files("alpha", MAIN, head).await.is_err());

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
        fx.f.compare_files("alpha", MAIN, HEAD).await,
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
                fx.f.compare_files("alpha", MAIN, HEAD).await,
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
            fx.f.compare_files("alpha", MAIN, HEAD).await,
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
        fx.f.compare_files("alpha", MAIN, HEAD).await.unwrap(),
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
        let result = fx.f.compare_files("alpha", MAIN, HEAD).await;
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
        let result = fx.f.compare_files("alpha", MAIN, HEAD).await;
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
    let result = fx.f.compare_files("alpha", MAIN, HEAD).await;
    assert!(retryable(result));
}
