//! hgl-ai#1738: a fleet whose every repository another forge serves starts no `gh`
//! process. The coordinator's pass, the reads of `tier` and the gate, and the dry-run
//! `merge-if-clean` plan run to their end over a scripted Forgejo transport that serves
//! pull request 7, with a `gh` runner that records each run and fails; the test fails when
//! it was asked for one. Scope: unit tests, scripted transport, no hub. The pre-check
//! (which reads the hub) is in `tests::live::forge_routing`, and the bridge's lookups in
//! `hgl-ai`'s `cmd::bridge`.

use std::sync::{Arc, Mutex};

use serde_json::{Value, json};

use crate::coord::{self, CoordOpts};
use crate::exec::{Gh, Output};
use crate::forge::http::scripted::Scripted;
use crate::forge::http::{Method, Reply};
use crate::testutil::{self, FORGEJO_API};
use crate::{Result, Settings, forge, gate, land, tier};

const MAIN: &str = "0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a";
const HEAD: &str = "1111111111111111111111111111111111111111";

/// A `gh` that must not run: each run is recorded and fails.
#[derive(Clone, Default)]
struct NoGh(Arc<Mutex<Vec<String>>>);

impl NoGh {
    fn runs(&self) -> Vec<String> {
        self.0.lock().unwrap().clone()
    }
}

impl Gh for NoGh {
    async fn exec(&self, args: Vec<String>, _stdin: Option<Vec<u8>>) -> Result<Output> {
        self.0.lock().unwrap().push(args.join(" "));
        Err(crate::Error::Auth("gh must not run".into()))
    }
}

fn forge_only(dir: &std::path::Path) -> Settings {
    let mut s = testutil::settings();
    s.repos = vec!["alpha".into()];
    testutil::on_forgejo(&mut s, "alpha", dir);
    assert!(!s.github_serves_any());
    s
}

fn page(items: Vec<Value>) -> Reply {
    let n = items.len();
    Reply::new(200, Value::Array(items).to_string()).with_header("x-total-count", n.to_string())
}

fn pull(full: &str) -> Value {
    json!({
        "id": 7007, "number": 7, "state": "open", "merged": false, "mergeable": true,
        "draft": false, "merge_commit_sha": null, "title": "Fix the retry",
        "body": "Fixes #980.",
        "html_url": format!("https://forge.example.test/{full}/pulls/7"),
        "head": {"ref": "codex/q980-fix", "sha": HEAD, "repo": {"full_name": full}},
        "base": {"ref": "main", "sha": MAIN, "repo": {"full_name": full}},
        "labels": [], "user": {"login": "octo"},
        "changed_files": 1, "additions": 1, "deletions": 0,
        "merged_at": null, "merge_base": MAIN,
        "created_at": "2026-12-06T09:00:00Z", "updated_at": "2026-12-06T09:00:00Z",
    })
}

/// A Forgejo serving pull request 7 of `full`, one source file changed, no comments,
/// reviews or checks. Requests it does not serve are listed in `unscripted`.
fn forgejo(full: &str, unscripted: Arc<Mutex<Vec<String>>>) -> Scripted {
    let full = full.to_owned();
    Scripted::handler(FORGEJO_API, move |request| {
        let rel = request
            .url
            .strip_prefix(&format!("{FORGEJO_API}/"))
            .unwrap_or(request.url);
        let (path, _) = rel.split_once('?').unwrap_or((rel, ""));
        let repo = format!("repos/{full}");
        let rest = path.strip_prefix(&repo).map(|r| r.trim_start_matches('/'));
        let parts: Vec<&str> = rest.map(|r| r.split('/').collect()).unwrap_or_default();
        Ok(match (request.method, parts.as_slice()) {
            (Method::Get, _) if rel == "user" => {
                Reply::new(200, json!({"login": "octo"}).to_string())
            }
            (Method::Get, ["commits"]) if rel.contains(&format!("sha={HEAD}&not={MAIN}")) => {
                page(vec![json!({"sha": HEAD, "parents": [{"sha": MAIN}]})])
            }
            (Method::Get, ["pulls", "7", "files"]) => page(vec![json!({
                "filename": "src/a.rs", "status": "modified", "additions": 1, "deletions": 0
            })]),
            (Method::Get, ["issues"] | ["issues", _, "timeline"]) => page(Vec::new()),
            (Method::Get, ["issues", n]) => Reply::new(
                200,
                json!({"number": n.parse::<u64>().unwrap_or(0), "state": "open",
                    "title": "Fix the retry", "body": "", "labels": [],
                    "user": {"login": "octo"}, "pull_request": null,
                    "repository": {"full_name": full},
                    "html_url": format!("https://forge.example.test/{full}/issues/{n}")})
                .to_string(),
            ),
            (Method::Get, ["git", "blobs", sha]) => {
                use base64::Engine as _;
                // The blob of `main` has one line, the head's two (one added).
                let text = if sha.starts_with('b') {
                    "fn a() {}\n"
                } else {
                    "fn a() {}\nfn b() {}\n"
                };
                Reply::new(
                    200,
                    json!({"sha": sha, "encoding": "base64", "size": text.len(),
                        "content": base64::engine::general_purpose::STANDARD.encode(text)})
                    .to_string(),
                )
            }
            // One source file in each tree, one line longer at the head.
            (Method::Get, ["git", "trees", sha]) => {
                let blob = if *sha == MAIN { 'b' } else { 'c' };
                Reply::new(
                    200,
                    json!({"sha": sha, "page": 1, "total_count": 1, "truncated": false,
                        "tree": [{"path": "src/a.rs", "mode": "100644", "type": "blob",
                            "sha": blob.to_string().repeat(40)}]})
                    .to_string(),
                )
            }
            (Method::Get, [""]) => Reply::new(200, json!({"full_name": full}).to_string()),
            (Method::Get, ["branches", "main"]) => Reply::new(
                200,
                json!({"name": "main", "commit": {"id": MAIN}}).to_string(),
            ),
            (Method::Get, ["pulls"]) => page(vec![pull(&full)]),
            (Method::Get, ["pulls", "7"]) => Reply::new(200, pull(&full).to_string()),
            (Method::Get, ["pulls", "7", "reviews"]) => page(Vec::new()),
            (Method::Get, ["pulls", "7.diff"]) => Reply::new(
                200,
                "diff --git a/src/a.rs b/src/a.rs\n--- a/src/a.rs\n+++ b/src/a.rs\n@@ -1 +1,2 @@\n fn a() {}\n+fn b() {}\n",
            ),
            (Method::Get, ["commits"]) => page(Vec::new()),
            (Method::Get, ["issues", "7", "comments"]) => page(Vec::new()),
            (Method::Get, ["issues", _, "labels"]) => page(Vec::new()),
            (Method::Get, ["git", "commits", sha]) if *sha == HEAD => Reply::new(
                200,
                json!({"sha": sha, "commit": {"message": "Fix the retry"},
                    "author": {"login": "octo"}, "parents": [{"sha": MAIN}]})
                .to_string(),
            ),
            (Method::Get, ["commits", sha, "status"]) if *sha == HEAD => {
                Reply::new(200, json!({"statuses": [], "total_count": 0}).to_string())
            }
            _ => {
                unscripted.lock().unwrap().push(rel.to_owned());
                Reply::new(599, json!({"unscripted": rel}).to_string())
            }
        })
    })
}

#[tokio::test]
async fn no_repository_on_github_means_no_gh_process() {
    let dir = tempfile::tempdir().unwrap();
    let s = forge_only(dir.path());
    let gh = NoGh::default();
    let unscripted = Arc::new(Mutex::new(Vec::new()));
    let forgejo = Arc::new(forgejo(&s.full("alpha"), unscripted.clone()));
    let mut out = Vec::new();
    let mut failed = Vec::new();
    forge::test_transport::CURRENT
        .scope(forgejo.clone(), async {
            let opts = CoordOpts {
                once: true,
                dry_run: true,
                interval: coord::MIN_INTERVAL,
            };
            if let Err(e) = coord::run(&gh, &s, None, &opts, &mut out).await {
                failed.push(format!("coordinator pass: {e}"));
            }
            let a = tier::evaluate(&gh, &s, "alpha", 7, HEAD).await;
            if let Err(e) = &a {
                failed.push(format!("tier evaluate: {e}"));
            }
            let b = tier::auto_land_block(&gh, &s, "alpha", 7, HEAD, None, None).await;
            if let Err(e) = &b {
                failed.push(format!("tier auto-land block: {e}"));
            }
            match gate::fetch_pr(&gh, &s, "alpha", 7).await {
                Ok(pr) => assert_eq!(pr.head, HEAD),
                Err(e) => failed.push(format!("fetch pr: {e}")),
            }
            match gate::main_head(&gh, &s, "alpha").await {
                Ok(main) => assert_eq!(main, MAIN),
                Err(e) => failed.push(format!("main head: {e}")),
            }
            // `merge-if-clean --dry-run`, as the command runs it.
            let o = land::LandOpts::default();
            let ro = crate::exec::ReadOnly(gh.clone());
            if let Err(e) = land::plan(&ro, &s, None, "alpha", 7, HEAD, &o).await {
                failed.push(format!("merge-if-clean plan: {e}"));
            }
        })
        .await;
    assert!(gh.runs().is_empty(), "{:?}", gh.runs());
    assert!(
        failed.is_empty(),
        "{failed:#?}\nunscripted: {unscripted:#?}"
    );
    let out = String::from_utf8(out).unwrap();
    assert!(
        out.contains("alpha"),
        "the pass named the repository: {out}"
    );
}

/// A repository GitHub does serve is still asked through `gh`.
#[tokio::test]
async fn a_github_repository_still_runs_gh() {
    let dir = tempfile::tempdir().unwrap();
    let mut s = forge_only(dir.path());
    s.repos.push("gamma".into());
    assert!(s.github_serves_any());
    let gh = NoGh::default();
    let _ = gate::main_head(&gh, &s, "gamma").await;
    assert!(!gh.runs().is_empty());
}
