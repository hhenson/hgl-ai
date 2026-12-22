//! A pass is proof only with every step of the full recipe behind it.
use super::*;

const SOURCE: &str = "20261218-161005-100005";

fn shape(doc: &mut Value, how: &str) {
    let rows = doc["steps"].as_array_mut().unwrap();
    let last = rows.len() - 1;
    match how {
        "empty" => rows.clear(),
        "all-skipped" => {
            for row in rows.iter_mut() {
                row["status"] = json!("skipped");
                row["trigger_skip"] = json!("main-only");
            }
        }
        "unmatched" => {
            rows[last]["status"] = json!("skipped");
            rows[last]["selection"] = json!("unrelated");
        }
        "matched" => rows[last]["selection"] = json!("matched"),
        "narrowed" => rows[last]["changed_paths"] = json!(2),
        "unexplained" => rows[last]["status"] = json!("skipped"),
        "no-base" => {
            rows[last]["status"] = json!("skipped");
            rows[last]["reason"] = json!("iteration build has no comparison base");
        }
        "trigger" => {
            rows[last]["status"] = json!("skipped");
            rows[last]["trigger_skip"] = json!("main-release-only");
        }
        "landed-recipe" => {
            rows[last]["status"] = json!("skipped");
            rows[last]["reason"] = json!("left out by the landed recipe");
        }
        "full" => {
            for row in rows.iter_mut() {
                row["selection"] = json!("full");
            }
        }
        _ => unreachable!(),
    }
    doc["total_steps"] = json!(doc["steps"].as_array().unwrap().len());
}

// The fresh pair, where the build or the run states the work of SOURCE.
async fn reused(f: &Fleet, builder: bool, change: impl FnOnce(&mut Value)) -> (Value, Value) {
    let (unit, kind, id) = if builder {
        ("builder", "build", BUILD)
    } else {
        ("tester", "run", RUN)
    };
    let mut source = f.work(unit, kind, id).await;
    source["id"] = json!(SOURCE);
    let (mut build, mut run) = fresh_pair(f).await;
    let doc = if builder { &mut build } else { &mut run };
    doc["reused"] = json!({"from":SOURCE,"how":"pass","host":source["host"]});
    change(&mut source);
    let key = format!("doc.{unit}.{kind}.{SOURCE}");
    f.hub(unit).doc_create(&key, source).await.unwrap();
    (build, run)
}

#[tokio::test(start_paused = true)]
async fn a_pass_without_the_whole_recipe_behind_it_is_no_proof() {
    for builder in [true, false] {
        for how in [
            "empty",
            "all-skipped",
            "unmatched",
            "matched",
            "narrowed",
            "unexplained",
            "no-base",
        ] {
            for link in [false, true] {
                // The events of an artifact and of a release run have no
                // changed paths. The work that either one states can.
                if how == "narrowed" && !link {
                    continue;
                }
                let (f, running) = memory().await;
                f.seed_builder().await;
                let (build, run) = if link {
                    reused(&f, builder, |doc| shape(doc, how)).await
                } else {
                    let (mut build, mut run) = fresh_pair(&f).await;
                    shape(if builder { &mut build } else { &mut run }, how);
                    (build, run)
                };
                f.result(build).await;
                f.result(run).await;
                let p = f.tick().await;
                let case = format!("builder={builder} {how} link={link} {:?}", p.blocked);
                assert!(p.flight.is_none(), "{case}");
                assert!(p.blocked.unwrap().contains("incomplete work"), "{case}");
                running.stop().await.unwrap();
            }
        }
    }
}

#[tokio::test(start_paused = true)]
async fn a_full_recipe_with_its_own_skips_rolls_to_the_end() {
    for how in ["trigger", "landed-recipe", "full"] {
        for link in [false, true] {
            let (f, running) = memory().await;
            f.seed_builder().await;
            let (mut build, mut run) = if link {
                reused(&f, true, |doc| shape(doc, how)).await
            } else {
                fresh_pair(&f).await
            };
            shape(&mut build, how);
            shape(&mut run, how);
            f.result(build).await;
            f.result(run).await;
            let p = f.tick().await;
            assert!(p.flight.is_some(), "{how} link={link} {:?}", p.blocked);
            let local = Fake::new(false);
            f.apply(&p, &local).await.unwrap();
            assert_eq!(
                *local.calls.lock().unwrap(),
                ["check", "install", "health"],
                "{how} link={link}"
            );
            assert_eq!(f.report().await["units"]["builder"]["installed"], MAIN);
            let p = f.tick().await;
            assert!(p.flight.is_none(), "{how} link={link}");
            running.stop().await.unwrap();
        }
    }
}

#[tokio::test(start_paused = true)]
async fn a_removed_build_is_no_proof() {
    for link in [false, true] {
        let (f, running) = memory().await;
        f.seed_builder().await;
        let (mut build, run) = if link {
            reused(&f, true, |doc| doc["removed"] = json!(true)).await
        } else {
            fresh_pair(&f).await
        };
        if !link {
            build["removed"] = json!(true);
        }
        f.result(build).await;
        f.result(run).await;
        let p = f.tick().await;
        assert!(p.flight.is_none(), "link={link}");
        let maker = if link { SOURCE } else { FRESH_BUILD };
        assert!(
            p.blocked
                .unwrap()
                .contains(&format!("removed builder {maker}")),
            "link={link}"
        );
        running.stop().await.unwrap();
    }
}

#[tokio::test(start_paused = true)]
async fn the_agent_installs_nothing_from_a_build_removed_after_the_order() {
    let (f, running) = memory().await;
    f.seed_builder().await;
    let (build, run) = reused(&f, true, |_| ()).await;
    f.result(build).await;
    f.result(run).await;
    let p = f.tick().await;
    assert!(p.flight.is_some(), "{:?}", p.blocked);
    let h = f.hub("builder");
    let key = format!("doc.builder.build.{SOURCE}");
    let mut d = h.doc_get(&key).await.unwrap().unwrap();
    d.value["removed"] = json!(true);
    h.doc_update(&key, d.value, d.revision).await.unwrap();
    let local = Fake::new(false);
    f.apply(&p, &local).await.unwrap();
    assert!(local.calls.lock().unwrap().is_empty());
    assert_eq!(f.report().await["units"]["builder"]["build"], BASE);
    running.stop().await.unwrap();
}

// The builder marks each ended record of a task that has landed. The files
// stay while an artifact states the maker's work.
#[tokio::test(start_paused = true)]
async fn a_removed_restatement_keeps_the_proof_of_its_maker() {
    let (f, running) = memory().await;
    f.seed_builder().await;
    let (mut build, run) = reused(&f, true, |doc| doc["gone"] = json!(true)).await;
    build["removed"] = json!(true);
    f.result(build).await;
    f.result(run).await;
    let p = f.tick().await;
    assert!(p.flight.is_some(), "{:?}", p.blocked);
    running.stop().await.unwrap();
}
