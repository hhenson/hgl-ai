//! The landing check finds the gate's own passes and binds each to the merge tree onto
//! live main (hgl-ai#2553): a gate on an earlier main counts only while its tree is the
//! tree that would land, under one main, one recipe and one decision of the gate.
use super::*;
use crate::land::citations::Verified;
use hgl_ai_proto::build::{Platform, reply_seat, run_key};

async fn check(fx: &Fixture, bus: &Bus, head: &str) -> crate::Result<Verified> {
    fx.run(async {
        let forge = crate::forge::for_repo(&fx.gh, &fx.s, "demo")?;
        Box::pin(crate::land::citations::verify_landing(
            &forge, &fx.s, bus, "demo", 7, head,
        ))
        .await
    })
    .await
}

async fn verify_landing(t: &Rig, head: &str) -> crate::Result<Verified> {
    check(&t.forge(&t.main), &t.r.b, head).await
}

fn advance(t: &mut Rig) -> String {
    git(&t.r.seed, &["checkout", "main"]);
    git(&t.r.seed, &["commit", "--allow-empty", "-m", "advance"]);
    git(&t.r.seed, &["push", "origin", "main"]);
    let earlier = std::mem::replace(&mut t.main, git(&t.r.seed, &["rev-parse", "HEAD"]));
    assert_ne!(t.main, earlier);
    earlier
}

/// The gate job of #7 on main, and its run as a pass of `tree`.
async fn passed(t: &Rig) -> (BuildJob, Summary, String) {
    let report = t.ask("7").await;
    let tree = report.positions[0].tree.clone();
    let job = t.jobs().await.remove(0);
    assert_eq!(job.base.as_ref(), Some(&t.main));
    let mut run = t.run(&job).await;
    run.status = BuildStatus::Pass;
    run.base_sha.clone_from(&job.base);
    run.tree = Some(tree.clone());
    (job, run, tree)
}

/// Record a pass of `run`'s tree as build `id` of verdict `name` on `base`.
async fn record(t: &Rig, job: &BuildJob, run: &Summary, base: &str, name: &str, id: &str) {
    let mut job = job.clone();
    job.base = Some(base.into());
    job.verdict = Some(name.into());
    job.id = id.into();
    job.reply_to = reply_seat(id).unwrap();
    let mut run = run.clone();
    run.id = id.into();
    run.base = Some(base.into());
    run.base_sha = Some(base.into());
    assert!(runs::verdict_put(&t.r.b, &job, &run, None).await.unwrap());
    runs::run_put(&t.r.b, &run).await.unwrap();
}

#[tokio::test]
async fn landing_needs_a_pass_of_the_merge_tree_onto_live_main() {
    let mut t = Rig::manual(false).await;
    let bus = &t.r.b;
    let (job, run, built) = passed(&t).await;

    // No pass yet: refused, naming the tree that would land.
    let err = verify_landing(&t, &t.r.head).await.unwrap_err().to_string();
    assert!(
        err.contains(&format!("tree {built} on main {}", t.main)),
        "{err}"
    );
    assert!(err.contains("no confirmed gate pass"), "{err}");

    runs::verdict_put(bus, &job, &run, None).await.unwrap();
    runs::run_put(bus, &run).await.unwrap();
    let verified = verify_landing(&t, &t.r.head).await.unwrap();
    assert_eq!(verified.tree, built);
    assert!(verified.builds.iter().any(|b| b.starts_with(&job.id)));

    // Main moves without changing the merge tree: the gate's pass still describes it.
    advance(&mut t);
    let verified = verify_landing(&t, &t.r.head).await.unwrap();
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
    let err = verify_landing(&t, &t.r.head).await.unwrap_err().to_string();
    assert!(
        err.contains(&format!("tree {live} on main {}", t.main)),
        "{err}"
    );
    assert!(err.contains("no confirmed gate pass"), "{err}");
    let found = format!("{} {} tree {built}", job.id, run.platform.as_str());
    assert!(err.contains(&found), "{err}");
    t.r.stop().await;
}

#[tokio::test]
async fn landing_holds_one_main_and_one_recipe_throughout() {
    let t = Rig::manual(false).await;
    let bus = &t.r.b;
    let (job, run, _) = passed(&t).await;
    runs::verdict_put(bus, &job, &run, None).await.unwrap();
    runs::run_put(bus, &run).await.unwrap();
    verify_landing(&t, &t.r.head).await.unwrap();

    // Main reads: the first, the binding's and the last. A move at either later read
    // refuses, even to a main whose merge tree is the same. (The moved main is a branch
    // tip, so the Git server still serves both.)
    git(&t.r.seed, &["checkout", "-B", "next", &t.main]);
    git(&t.r.seed, &["commit", "--allow-empty", "-m", "advance"]);
    git(&t.r.seed, &["push", "origin", "next"]);
    let next = git(&t.r.seed, &["rev-parse", "HEAD"]);
    for read in [2, 3] {
        let fx = t.forge(&t.main);
        let moved = next.clone();
        fx.api
            .change_on_read("branches/main", read, move |r| r.main = moved);
        let err = check(&fx, bus, &t.r.head).await.unwrap_err().to_string();
        assert!(err.contains("main moved"), "read {read}: {err}");
        assert!(err.contains(&format!("on main {}", t.main)), "{err}");
    }
    let fx = t.forge(&t.main);
    let moved = next.clone();
    fx.api
        .change_on_read("branches/main", 4, move |r| r.main = moved);
    check(&fx, bus, &t.r.head).await.unwrap();

    // A new recipe has no pass yet: the earlier recipe's pass does not land.
    let text = GATE_RECIPE.replace("time = \"2m\"", "time = \"3m\"");
    let (_, recipe) = runs::recipe_put(bus, &text, None).await.unwrap();
    assert_ne!(Some(recipe), run.recipe_rev);
    let err = verify_landing(&t, &t.r.head).await.unwrap_err().to_string();
    assert!(err.contains("no confirmed gate pass"), "{err}");
    t.r.stop().await;
}

#[tokio::test]
async fn an_exempt_change_needs_no_gate_even_with_a_pass_whose_run_is_gone() {
    let t = Rig::manual(false).await;
    let bus = &t.r.b;
    let (job, run, built) = passed(&t).await;
    runs::verdict_put(bus, &job, &run, None).await.unwrap();
    // The pass is retained, its run (queued at dispatch) is not.
    bus.build_del(&run_key(&job.id)).await.unwrap();
    let mut fx = t.forge(&t.main);
    let err = check(&fx, bus, &t.r.head).await.unwrap_err().to_string();
    assert!(err.contains(&format!("unknown build {}", job.id)), "{err}");
    fx.api.set(|r| r.change_file(7, "g.txt", "", "g\n"));
    fx.s.gates.get_mut("demo").unwrap().verdicts_skip_paths = vec![r"^g\.txt$".into()];
    let verified = check(&fx, bus, &t.r.head).await.unwrap();
    assert_eq!(verified.tree, built);
    assert!(
        verified
            .builds
            .iter()
            .any(|b| b.contains("verdicts_skip_paths"))
    );
    t.r.stop().await;
}

#[tokio::test]
async fn a_same_tree_pass_with_a_retained_run_counts_when_another_has_aged_out() {
    let mut t = Rig::manual(false).await;
    let (job, run, _) = passed(&t).await;
    let first = t.main.clone();
    record(&t, &job, &run, &first, t.r.name, "20261219-100000-aaa001").await;
    advance(&mut t);
    let second = t.main.clone();
    record(&t, &job, &run, &second, t.r.name, "20261219-100000-aaa002").await;
    advance(&mut t);
    // Neither pass is for the live pair; both are of its tree. Each in turn loses its run.
    for (gone, kept) in [
        ("20261219-100000-aaa001", "20261219-100000-aaa002"),
        ("20261219-100000-aaa002", "20261219-100000-aaa001"),
    ] {
        let base = if kept.ends_with('1') { &first } else { &second };
        record(&t, &job, &run, base, t.r.name, kept).await;
        t.r.b.build_del(&run_key(gone)).await.unwrap();
        let verified = verify_landing(&t, &t.r.head).await.unwrap();
        assert!(
            verified.builds.iter().any(|b| b.starts_with(kept)),
            "{:?}",
            verified.builds
        );
    }
    t.r.stop().await;
}

#[tokio::test]
async fn a_platform_alias_read_through_a_shared_dispatch_keeps_its_name() {
    use sha2::{Digest, Sha256};
    for (required, built) in [("mac", "macos"), ("macos", "mac")] {
        let t = Rig::manual(false).await;
        let bus = &t.r.b;
        let (job, mut run, _) = passed(&t).await;
        run.platform = Platform::Macos;
        let id = "20261219-100000-bbb001";
        record(&t, &job, &run, &t.main, built, id).await;
        // The exact pair's dispatch names the build under the other spelling.
        let recipe = run.recipe_rev.unwrap();
        let pair = format!("demo {} {} r{recipe} macos", t.r.head, t.main);
        let key = format!("gate.build.{}", hex::encode(&Sha256::digest(pair)[..16]));
        let dispatch = serde_json::json!({
            "asked": {
                "head": t.r.head, "main": t.main, "recipe": recipe, "id": id,
                "builder": run.host, "asks": 1,
            },
            "sent": true, "pr": 7, "name": built, "repo": "demo",
        });
        bus.state_put(&key, &dispatch.to_string()).await.unwrap();
        let mut fx = t.forge(&t.main);
        fx.s.gates.get_mut("demo").unwrap().verdicts = vec![required.into()];
        let verified = check(&fx, bus, &t.r.head)
            .await
            .unwrap_or_else(|e| panic!("{required} through {built}: {e}"));
        assert!(verified.builds.iter().any(|b| b.starts_with(id)));
        t.r.stop().await;
    }
}

/// A second connection, for a hook that writes to the hub during a forge read.
async fn other_bus(t: &Rig) -> Bus {
    Bus::connect_url(&t.r.h.url, None).await.unwrap()
}

/// Activate `text` as the recipe at the `n`th read of `path`.
pub(super) async fn switch_recipe_on_read(
    t: &Rig,
    fx: &Fixture,
    path: &str,
    n: usize,
    text: String,
) {
    let other = other_bus(t).await;
    fx.api.on(
        Method::Get,
        path,
        n,
        Hook::BeforeAsync(Box::pin(async move {
            runs::recipe_put(&other, &text, None).await.unwrap();
        })),
    );
}

#[tokio::test]
async fn a_recipe_activated_during_the_check_refuses_on_either_path() {
    let t = Rig::manual(false).await;
    let bus = &t.r.b;
    let (job, run, _) = passed(&t).await;
    runs::verdict_put(bus, &job, &run, None).await.unwrap();
    runs::run_put(bus, &run).await.unwrap();

    // Gated: the new recipe arrives at the last main read, after the gate's second read.
    let fx = t.forge(&t.main);
    let text = GATE_RECIPE.replace("time = \"2m\"", "time = \"3m\"");
    switch_recipe_on_read(&t, &fx, "branches/main", 3, text).await;
    let err = check(&fx, bus, &t.r.head).await.unwrap_err().to_string();
    assert!(err.contains("recipe changed"), "{err}");

    // Exempt: the path #7 changes becomes a release path while the exempt check runs.
    let exempt = || {
        let mut fx = t.forge(&t.main);
        fx.api.set(|r| r.change_file(7, "g.txt", "", "g\n"));
        fx.s.gates.get_mut("demo").unwrap().verdicts_skip_paths = vec![r"^g\.txt$".into()];
        fx
    };
    check(&exempt(), bus, &t.r.head).await.unwrap();
    let fx = exempt();
    let cut = format!("{GATE_RECIPE}[release]\npaths = [\"g.txt\"]\nsteps = [\"check\"]\n");
    switch_recipe_on_read(&t, &fx, "branches/main", 2, cut).await;
    let err = check(&fx, bus, &t.r.head).await.unwrap_err().to_string();
    assert!(err.contains("recipe changed"), "{err}");
    // Under the cut the exemption gives way to the release gate.
    let err = check(&exempt(), bus, &t.r.head)
        .await
        .unwrap_err()
        .to_string();
    assert!(err.contains("no confirmed gate pass"), "{err}");
    t.r.stop().await;
}

#[tokio::test]
async fn the_selected_pass_must_still_be_offered_on_the_second_read() {
    let mut t = Rig::manual(false).await;
    let (job, run, _) = passed(&t).await;
    let recipe = run.recipe_rev.unwrap();
    let first = t.main.clone();
    record(&t, &job, &run, &first, t.r.name, "20261219-100000-aaa001").await;
    advance(&mut t);
    let second = t.main.clone();
    record(&t, &job, &run, &second, t.r.name, "20261219-100000-aaa002").await;
    advance(&mut t);
    // With both runs retained, the gate's choice is the selected pass.
    let verified = verify_landing(&t, &t.r.head).await.unwrap();
    let (chosen, peer, peer_base) = if verified.builds[0].starts_with("20261219-100000-aaa001") {
        ("20261219-100000-aaa001", "20261219-100000-aaa002", &second)
    } else {
        ("20261219-100000-aaa002", "20261219-100000-aaa001", &first)
    };
    // The chosen pass's run ages out, so its peer is selected and bound. The peer's
    // verdict then goes before the gate is read again: the check refuses.
    t.r.b.build_del(&run_key(chosen)).await.unwrap();
    let fx = t.forge(&t.main);
    let other = other_bus(&t).await;
    let key = hgl_ai_proto::build::verdict_key("demo", 7, t.r.name, &t.r.head, peer_base, recipe);
    fx.api.on(
        Method::Get,
        "pulls/7",
        1,
        Hook::BeforeAsync(Box::pin(async move {
            other.verdict_del(&key).await.unwrap();
        })),
    );
    let err = check(&fx, &t.r.b, &t.r.head).await.unwrap_err().to_string();
    assert!(err.contains("decision changed"), "{err}");
    assert!(err.contains(peer) || err.contains(chosen), "{err}");
    t.r.stop().await;
}

#[tokio::test]
async fn a_discovery_error_still_names_the_tree_and_the_builds() {
    use sha2::{Digest, Sha256};
    let t = Rig::manual(false).await;
    let bus = &t.r.b;
    let (job, run, built) = passed(&t).await;
    let recipe = run.recipe_rev.unwrap();
    let pair = format!(
        "demo {} {} r{recipe} {}",
        t.r.head,
        t.main,
        run.platform.as_str()
    );
    let key = format!("gate.build.{}", hex::encode(&Sha256::digest(pair)[..16]));
    bus.state_put(&key, "not a request").await.unwrap();
    let err = verify_landing(&t, &t.r.head).await.unwrap_err().to_string();
    assert!(err.contains("unreadable gate build request"), "{err}");
    assert!(
        err.contains(&format!("tree {built} on main {}", t.main)),
        "{err}"
    );
    assert!(err.contains(&job.id), "{err}");
    t.r.stop().await;
}
