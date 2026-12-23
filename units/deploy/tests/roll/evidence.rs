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
        "main-only" | "main-release-only" | "release-only" | "trigger-mismatch" => {
            rows[last]["status"] = json!("skipped");
            rows[last]["trigger_skip"] = json!(how);
        }
        "landed-recipe" => {
            // The builder's test writes this row.
            let build = example(
                "builder/doc.builder.build.v2.examples/ok/gate-step-left-out-by-landed-recipe",
            );
            let mut steps = build["steps"].as_array().unwrap().iter();
            let left_out = steps.find(|row| row["status"] == "skipped").unwrap();
            let name = rows[last]["name"].take();
            rows[last] = left_out.clone();
            rows[last]["name"] = name;
        }
        "without" => {
            rows[last]["status"] = json!("skipped");
            rows[last]["reason"] = json!("left out by the override (without)");
            let name = rows[last]["name"].clone();
            doc["without"] = name;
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
            // An artifact runs the steps for `main`, and release tests have
            // no row for a step that they leave out.
            "main-only",
            "main-release-only",
            "release-only",
            "trigger-mismatch",
            "landed-recipe",
            "without",
        ] {
            // Only a build can say that its recipe or trigger has no such step.
            if builder
                && matches!(
                    how,
                    "release-only" | "trigger-mismatch" | "landed-recipe" | "without"
                )
            {
                continue;
            }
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

// Each record is whole by its own count, but they do not state the same work.
#[tokio::test(start_paused = true)]
async fn a_restatement_names_the_steps_that_its_maker_ran() {
    for builder in [true, false] {
        for how in ["fewer", "twice"] {
            let (f, running) = memory().await;
            f.seed_builder().await;
            let (build, run) = reused(&f, builder, |maker| {
                let rows = maker["steps"].as_array_mut().unwrap();
                let first = rows[0].clone();
                if how == "fewer" && rows.len() > 1 {
                    rows.pop();
                } else if how == "fewer" {
                    // The statement has the one that is left out here.
                    rows[0]["name"] = json!("another");
                } else {
                    rows.push(first);
                }
                maker["total_steps"] = json!(rows.len());
            })
            .await;
            f.result(build).await;
            f.result(run).await;
            let p = f.tick().await;
            assert!(p.flight.is_none(), "builder={builder} {how}");
            let why = p.blocked.unwrap();
            assert!(why.contains("states other steps"), "{builder} {how}: {why}");
            running.stop().await.unwrap();
        }
    }
}

#[tokio::test(start_paused = true)]
async fn a_full_recipe_with_its_own_skips_rolls_to_the_end() {
    for how in ["release-only", "trigger-mismatch", "landed-recipe", "full"] {
        for link in [false, true] {
            let (f, running) = memory().await;
            f.seed_builder().await;
            let (mut build, run) = if link {
                reused(&f, true, |doc| shape(doc, how)).await
            } else {
                fresh_pair(&f).await
            };
            shape(&mut build, how);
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

// A gate has no steps for `main`. The builder states its work for an artifact
// only where both leave out the same steps.
#[tokio::test(start_paused = true)]
async fn the_work_of_a_gate_proves_an_artifact_that_has_the_same_steps() {
    for (how, same) in [
        ("release-only", true),
        ("trigger-mismatch", true),
        ("main-only", false),
        ("main-release-only", false),
    ] {
        let (f, running) = memory().await;
        f.seed_builder().await;
        let (mut build, run) = reused(&f, true, |gate| {
            gate["purpose"] = json!("gate");
            gate.as_object_mut().unwrap().remove("version");
            shape(gate, how);
        })
        .await;
        if same {
            shape(&mut build, how);
        }
        f.result(build).await;
        f.result(run).await;
        let p = f.tick().await;
        assert_eq!(p.flight.is_some(), same, "{how} {:?}", p.blocked);
        if !same {
            let why = p.blocked.unwrap();
            assert_eq!(why, format!("incomplete work at {SOURCE}"), "{how}");
        }
        running.stop().await.unwrap();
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
