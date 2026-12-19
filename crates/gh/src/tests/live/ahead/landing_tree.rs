//! The landing check finds the gate's own passes and binds each to the merge tree onto
//! live main (hgl-ai#2553): a gate on an earlier main counts only while its tree is the
//! tree that would land.
use super::*;

async fn verify_landing(t: &Rig, pr: u64, head: &str) -> crate::Result<Verified> {
    let fx = t.forge(&t.main);
    fx.run(async {
        let forge = crate::forge::for_repo(&fx.gh, &fx.s, "demo")?;
        Box::pin(crate::land::citations::verify_landing(
            &forge, &fx.s, &t.r.b, "demo", pr, head,
        ))
        .await
    })
    .await
}

use crate::land::citations::Verified;

#[tokio::test]
async fn landing_needs_a_pass_of_the_merge_tree_onto_live_main() {
    let mut t = Rig::manual(false).await;
    let bus = &t.r.b;
    let report = t.ask("7").await;
    let built = report.positions[0].tree.clone();
    let job = t.jobs().await.remove(0);
    assert_eq!(job.base.as_ref(), Some(&t.main));

    // No pass yet: refused, naming the tree that would land.
    let err = verify_landing(&t, 7, &t.r.head)
        .await
        .unwrap_err()
        .to_string();
    assert!(err.contains(&format!("tree {built}")), "{err}");
    assert!(err.contains("missing gate verdict"), "{err}");

    let mut run = t.run(&job).await;
    run.status = BuildStatus::Pass;
    run.base_sha.clone_from(&job.base);
    run.tree = Some(built.clone());
    runs::verdict_put(bus, &job, &run, None).await.unwrap();
    runs::run_put(bus, &run).await.unwrap();
    let verified = verify_landing(&t, 7, &t.r.head).await.unwrap();
    assert_eq!(verified.tree, built);
    assert!(verified.builds.iter().any(|b| b.starts_with(&job.id)));

    // Main moves without changing the merge tree: the gate's pass still describes it.
    git(&t.r.seed, &["checkout", "main"]);
    git(&t.r.seed, &["commit", "--allow-empty", "-m", "advance"]);
    git(&t.r.seed, &["push", "origin", "main"]);
    let earlier = t.main.clone();
    t.main = git(&t.r.seed, &["rev-parse", "HEAD"]);
    assert_ne!(t.main, earlier);
    let verified = verify_landing(&t, 7, &t.r.head).await.unwrap();
    assert_eq!(verified.main, t.main);
    assert_eq!(verified.tree, built);
    assert!(verified.builds.iter().any(|b| b.starts_with(&job.id)));

    // Another change lands first and the merge tree differs: the gate on the earlier main
    // no longer counts. The refusal names the live tree and the build it found.
    t.main = t.land(&t.main, &t.c);
    let live = git(
        &t.r.seed,
        &["merge-tree", "--write-tree", &t.main, &t.r.head],
    );
    assert_ne!(live, built);
    let err = verify_landing(&t, 7, &t.r.head)
        .await
        .unwrap_err()
        .to_string();
    assert!(
        err.contains(&format!("tree {live} on main {}", t.main)),
        "{err}"
    );
    assert!(err.contains("missing gate verdict"), "{err}");
    let found = format!("{} {} tree {built}", job.id, run.platform.as_str());
    assert!(err.contains(&found), "{err}");
    t.r.stop().await;
}
