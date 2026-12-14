//! hgl-ai#1738: a fleet whose every repository another forge serves starts no `gh`
//! process. The coordinator's pass, the reads of `tier` and the gate, and the dry-run
//! `merge-if-clean` plan run to their end over a scripted Forgejo transport that serves
//! pull request 7, with a `gh` runner that records each run and fails; the test fails when
//! it was asked for one. Scripted transport and real Git reads, no hub. The pre-check
//! (which reads the hub) is in `tests::live::forge_routing`, and the bridge's lookups in
//! `hgl-ai`'s `cmd::bridge`.

#[cfg(feature = "integration-tests")]
use crate::coord::{self, CoordOpts};
use crate::gate;
use crate::testutil::forgejo::{Fixture, NoGh};
#[cfg(feature = "integration-tests")]
use crate::{land, tier};
#[cfg(feature = "integration-tests")]
use serde_json::json;

#[cfg(feature = "integration-tests")]
const MAIN: &str = "0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a";
#[cfg(feature = "integration-tests")]
const HEAD: &str = "1111111111111111111111111111111111111111";

#[tokio::test]
#[cfg(feature = "integration-tests")]
async fn no_repository_on_github_means_no_gh_process() {
    let fx = Fixture::new(&["alpha"]);
    let s = &fx.s;
    let gh = &fx.gh;
    fx.api.set(|r| {
        r.main = MAIN.into();
        let p = r.pull(7, HEAD);
        p.branch = Some("codex/q980-fix".into());
        p.title = "Fix the retry".into();
        p.body = Some("Fixes #980.".into());
        p.files
            .push(json!({"filename":"src/a.rs","status":"modified","additions":1,"deletions":0}));
        p.diff = concat!(
            "diff --git a/src/a.rs b/src/a.rs\n--- a/src/a.rs\n+++ b/src/a.rs\n",
            "@@ -1 +1,2 @@\n fn a() {}\n+fn b() {}\n",
        )
        .into();
        r.issue(980).title = "Fix the retry".into();
        for (sha, blob, text) in [
            (MAIN, "b".repeat(40), "fn a() {}\n"),
            (HEAD, "c".repeat(40), "fn a() {}\nfn b() {}\n"),
        ] {
            r.trees.insert(
                sha.into(),
                vec![json!({"path":"src/a.rs","mode":"100644","type":"blob","sha":blob})],
            );
            r.blobs.insert(blob, text.into());
        }
    });
    let mut out = Vec::new();
    let mut failed = Vec::new();
    Box::pin(fx.run(async {
        let opts = CoordOpts {
            once: true,
            dry_run: true,
            interval: coord::MIN_INTERVAL,
        };
        if let Err(e) = coord::run(gh, s, None, &opts, &mut out).await {
            failed.push(format!("coordinator pass: {e}"));
        }
        let a = tier::evaluate(gh, s, "alpha", 7, HEAD).await;
        if let Err(e) = &a {
            failed.push(format!("tier evaluate: {e}"));
        }
        let b = tier::auto_land_block(gh, s, "alpha", 7, HEAD, None, None).await;
        if let Err(e) = &b {
            failed.push(format!("tier auto-land block: {e}"));
        }
        match gate::fetch_pr(gh, s, "alpha", 7).await {
            Ok(pr) => assert_eq!(pr.head, HEAD),
            Err(e) => failed.push(format!("fetch pr: {e}")),
        }
        match gate::main_head(gh, s, "alpha").await {
            Ok(main) => assert_eq!(main, MAIN),
            Err(e) => failed.push(format!("main head: {e}")),
        }
        // `merge-if-clean --dry-run`, as the command runs it.
        let o = land::LandOpts::default();
        let ro = crate::exec::ReadOnly(gh.clone());
        if let Err(e) = land::plan(&ro, s, None, "alpha", 7, HEAD, &o).await {
            failed.push(format!("merge-if-clean plan: {e}"));
        }
    }))
    .await;
    assert!(gh.runs().is_empty(), "{:?}", gh.runs());
    assert!(failed.is_empty(), "{failed:#?}");
    let out = String::from_utf8(out).unwrap();
    assert!(
        out.contains("alpha"),
        "the pass named the repository: {out}"
    );
}

/// A repository GitHub does serve is still asked through `gh`.
#[tokio::test]
async fn a_github_repository_still_runs_gh() {
    let mut fx = Fixture::new(&["alpha"]);
    let s = &mut fx.s;
    s.repos.push("gamma".into());
    assert!(s.github_serves_any());
    let gh = NoGh::default();
    let _ = gate::main_head(&gh, s, "gamma").await;
    assert!(!gh.runs().is_empty());
}
