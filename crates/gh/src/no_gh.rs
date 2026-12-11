//! hgl-ai#1738: a fleet whose every repository another forge serves starts no `gh`
//! process. The coordinator's pass, the reads of `tier` and the gate, and a dry-run
//! `merge-if-clean` run over a scripted Forgejo transport with a `gh` runner that records
//! each run; the test fails when it was asked for one. Scope: unit tests, scripted
//! transport, no hub (the pre-check and the routing round, which need one, are covered
//! by `tests::live::forge_routing`).

use std::sync::{Arc, Mutex};

use crate::coord::{self, CoordOpts};
use crate::exec::{Gh, Output};
use crate::forge::http::scripted::Scripted;
use crate::testutil::{self, FORGEJO_API};
use crate::{Result, Settings, forge, gate, land, tier};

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
    s.repos = vec!["alpha".into(), "beta".into()];
    testutil::on_forgejo(&mut s, "alpha", dir);
    testutil::on_forgejo(&mut s, "beta", dir);
    assert!(!s.github_serves_any());
    s
}

#[tokio::test]
async fn no_repository_on_github_means_no_gh_process() {
    let dir = tempfile::tempdir().unwrap();
    let s = forge_only(dir.path());
    let gh = NoGh::default();
    let forgejo = Arc::new(Scripted::new(FORGEJO_API));
    // The replies are not scripted: each read stops at the forge's refusal, which is the
    // point; none may have gone to `gh` first.
    forge::test_transport::CURRENT
        .scope(forgejo.clone(), async {
            let opts = CoordOpts {
                once: true,
                dry_run: true,
                interval: coord::MIN_INTERVAL,
            };
            let _ = coord::run(&gh, &s, None, &opts, &mut Vec::new()).await;
            for repo in ["alpha", "beta"] {
                let _ = tier::evaluate(&gh, &s, repo, 7, HEAD).await;
                let _ = tier::auto_land_block(&gh, &s, repo, 7, HEAD, None, None).await;
                let _ = gate::fetch_pr(&gh, &s, repo, 7).await;
                let _ = gate::main_head(&gh, &s, repo).await;
                // `merge-if-clean --dry-run`, as the command runs it.
                let o = land::LandOpts::default();
                let ro = crate::exec::ReadOnly(gh.clone());
                let _ = land::plan(&ro, &s, None, repo, 7, HEAD, &o).await;
            }
        })
        .await;
    assert!(gh.runs().is_empty(), "{:?}", gh.runs());
    assert!(!forgejo.calls().is_empty(), "the forge was never asked");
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
