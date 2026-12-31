//! The unit `repository`: what its plan may leave out, and what still holds.
use super::*;
use crate::{
    builds::repository::plan_agrees,
    landing::Staged,
    plan::{self, State},
    queue::LandAsk,
    tier::MemberPaths,
};

const RELEASE: &str = "[release]\npaths=['docs/releases']\nsteps=['full','mac-full']\n\
                       [[step]]\nname='full'\n[[step]]\nname='mac-full'\n";

fn change(tests: &str, paths: &[&str]) -> Result<Change> {
    Change::of(tests, &paths.iter().map(|p| p.to_string()).collect())
}

/// A member whose merge changes what its branch does.
fn member(paths: &BTreeSet<String>) -> MemberPaths {
    MemberPaths {
        fork: "e".repeat(40),
        branch: paths.clone(),
        merged: paths.clone(),
    }
}

fn by_path(name: &str) -> Value {
    json!({"name":name,"selection":"unrelated"})
}

fn by_on(name: &str) -> Value {
    json!({"name":name,"trigger_skip":"trigger-mismatch"})
}

/// What the tester records for these rows.
fn ran(plan: &Value) -> Value {
    let row = |row: &Value| {
        let mut row = row.clone();
        let runs = row.as_object().unwrap().len() == 1;
        row["status"] = json!(if runs { "pass" } else { "skipped" });
        row
    };
    plan.as_array().unwrap().iter().map(row).collect()
}

impl Gate {
    /// The records of [Gate::new] for a whole repository, without a plan.
    fn whole() -> Self {
        let mut g = Self::new();
        g.unit = "repository";
        g.change = Some(change("", &["src/a"]).unwrap());
        for d in [&mut g.build, &mut g.maker] {
            d["asked"]["request"]["body"]["unit"] = json!("repository");
            d["asked"]["request"]["body"]["full"] = json!(false);
        }
        for d in [&mut g.run, &mut g.tested] {
            d["asked"]["event"]["unit"] = json!("repository");
        }
        g.builds("unit", json!("repository"));
        g.runs("unit", json!("repository"));
        g
    }

    fn planned(plan: Value) -> Self {
        let mut g = Self::whole();
        let full = plan.as_array().unwrap().iter();
        let full = full.clone().all(|row| row.get("selection").is_none());
        g.builds("compared", g.build["base_sha"].clone());
        g.runs("steps", ran(&plan));
        g.runs("full", json!(full));
        // The tester's record holds the plan of its build event, its verdict does not.
        g.run["test_plan"] = plan.clone();
        g.tested["test_plan"] = plan.clone();
        g.builds("test_plan", plan);
        g
    }

    /// In the statement, its record and the work behind it.
    fn builds(&mut self, key: &str, value: Value) {
        for d in [&mut self.built.body, &mut self.build, &mut self.maker] {
            d[key] = value.clone();
        }
    }

    fn runs(&mut self, key: &str, value: Value) {
        for d in [&mut self.verdict.body, &mut self.run, &mut self.tested] {
            d[key] = value.clone();
        }
    }

    fn without(&mut self, key: &str) {
        for d in [&mut self.built.body, &mut self.build, &mut self.maker] {
            d.as_object_mut().unwrap().remove(key);
        }
    }

    async fn refused(&self, why: &str) {
        let e = self.pass().await.expect_err(why).to_string();
        assert!(e.contains(why), "{e}, not {why}");
    }
}

#[tokio::test]
async fn the_train_proves_the_comparison_of_the_actual_work_even_with_no_skips() {
    let mut g = Gate::planned(json!([{"name":"unit"}]));
    let paths = BTreeSet::from(["layers.toml".into(), "docs/b".into()]);
    g.change = Some(
        Change::union("", &[], &member(&paths), &paths)
            .unwrap()
            .for_train("this".into()),
    );
    g.refused("another train").await;
    g.build["asked"]["request"]["env"]["id"] = json!("gate-this-id");
    g.pass().await.unwrap();
    // The gate restates work prepared with A already in its analyser base.
    g.maker["compared"] = json!("f".repeat(40));
    g.refused("against published main").await;
    g.maker["compared"] = g.build["base_sha"].clone();
    g.without("compared");
    g.refused("against published main").await;
}

#[tokio::test]
async fn a_release_in_the_first_member_still_needs_its_steps_at_the_tip() {
    let mut g = Gate::planned(json!([{"name":"unit"}, by_on("full")]));
    let a = BTreeSet::from(["docs/releases/a".into()]);
    let b = BTreeSet::from(["docs/releases/b".into(), "src/b".into()]);
    let paths = &a | &b;
    g.build["asked"]["request"]["env"]["id"] = json!("gate-this-id");
    g.change = Some(
        Change::union(RELEASE, &[member(&a)], &member(&b), &paths)
            .unwrap()
            .for_train("this".into()),
    );
    g.refused("[release] steps did not pass").await;
}

#[test]
fn ordinary_changes_can_share_a_gate_unless_a_member_edits_the_recipe() {
    let src = BTreeSet::from(["src/a".into()]);
    let earlier = &[member(&src)];
    let docs = BTreeSet::from(["docs/b".into()]);
    Change::union(RELEASE, earlier, &member(&docs), &(&src | &docs)).unwrap();
    for file in ["recipe.toml", "tests.toml"] {
        let edit = BTreeSet::from([file.into()]);
        let both = &src | &edit;
        let recipe = member(&edit);
        let change = Change::union(RELEASE, &[], &recipe, &edit).unwrap();
        assert!(!change.hides_path());
        assert!(Change::union(RELEASE, earlier, &recipe, &both).is_err());
        assert!(Change::union(RELEASE, &[recipe], &member(&src), &both).is_err());
        // Main already holds the edit, so the comparison does not show it. Forge still
        // reads it in the branch.
        let mut landed = member(&both);
        landed.merged.clone_from(&src);
        let change = Change::union(RELEASE, &[], &landed, &src).unwrap();
        assert!(change.hides_path());
        assert!(Change::union(RELEASE, &[member(&docs)], &landed, &(&src | &docs)).is_err());
    }
}

/// hgl-ai#7195
#[test]
fn a_member_joins_when_main_already_holds_one_of_its_edits() {
    let own = BTreeSet::from(["src/b".into()]);
    let mut next = member(&BTreeSet::from(["src/b".into(), "src/shared".into()]));
    next.merged.clone_from(&own);
    let alone = Change::union(RELEASE, &[], &next, &own).unwrap();
    assert!(alone.hides_path());
    let docs = BTreeSet::from(["docs/a".into()]);
    let other = [member(&docs)];
    let both = &own | &docs;
    Change::union(RELEASE, &other, &next, &both).unwrap();
    let earlier = std::slice::from_ref(&next);
    let change = Change::union(RELEASE, earlier, &other[0], &both).unwrap();
    assert!(change.hides_path());
    // An earlier member shows the shared edit to the builder.
    let shared = [member(&next.branch)];
    let change = Change::union(RELEASE, &shared, &next, &next.branch).unwrap();
    assert!(!change.hides_path());
    // What its merge does change has to be in the comparison.
    let err = Change::union(RELEASE, &other, &next, &docs).unwrap_err();
    assert!(err.to_string().contains("omits src/b"), "{err}");
    next.merged.clear();
    let err = Change::union(RELEASE, &other, &next, &docs).unwrap_err();
    assert!(err.to_string().contains("changes nothing"), "{err}");
}

/// The builder did not see src/x, so a step for it can be among those left out.
#[tokio::test]
async fn a_path_that_only_the_branch_shows_needs_every_step() {
    let own = BTreeSet::from(["src/b".into()]);
    let mut next = member(&BTreeSet::from(["src/b".into(), "src/x".into()]));
    next.merged.clone_from(&own);
    for (plan, passes) in [
        (json!([{"name":"unit"}]), true),
        (json!([{"name":"unit"}, by_path("x")]), false),
    ] {
        let mut g = Gate::planned(plan);
        g.build["asked"]["request"]["env"]["id"] = json!("gate-this-id");
        let change = Change::union("", &[], &next, &own).unwrap();
        g.change = Some(change.for_train("this".into()));
        if passes {
            g.pass().await.unwrap();
        } else {
            g.refused("does not show each path").await;
        }
    }
}

#[test]
fn the_last_members_paths_cannot_hide_an_earlier_member() {
    let docs = BTreeSet::from(["docs/b".into()]);
    for path in ["native/a", "docs/releases/a", "tests.toml"] {
        let earlier = BTreeSet::from([path.into()]);
        let err = Change::union(RELEASE, &[member(&earlier)], &member(&docs), &docs).unwrap_err();
        assert!(err.to_string().contains(path), "{err}");
    }
}

#[tokio::test]
async fn work_without_a_plan_proves_a_gate_only_with_every_step() {
    let mut g = Gate::whole();
    g.pass().await.unwrap();
    // A build before the plans made no comparison to choose steps by.
    g.change = Some(change("", &["recipe.toml", "tests.toml"]).unwrap());
    g.pass().await.unwrap();
    g.change = None;
    g.refused("the change was not compared").await;
    for row in [by_path("docs"), by_on("docs")] {
        let mut g = Gate::whole();
        g.runs("steps", ran(&json!([{"name":"unit"}, row])));
        g.refused("the tests differ from their plan").await;
    }
    let mut g = Gate::whole();
    g.runs("full", json!(false));
    g.refused("`full` of the tests").await;
}

#[tokio::test]
async fn same_tree_ready_work_left_for_the_train_cannot_prove_a_gate() {
    let plan = json!([{"name":"unit"}, by_on("sdk")]);
    Gate::planned(plan.clone()).pass().await.unwrap();
    for (kind, key, index) in [
        (BUILD, "steps", 2),
        (BUILD, "test_plan", 1),
        (RUN, "steps", 1),
        (RUN, "test_plan", 1),
    ] {
        let mut g = Gate::planned(plan.clone());
        let ready = if kind == BUILD {
            &mut g.maker
        } else {
            &mut g.tested
        };
        if key == "steps" {
            ready[key][index]["trigger_skip"] = json!("trigger-mismatch");
        }
        ready[key][index]["left_for"] = json!("train");
        g.refused(&format!("incomplete or replaced {kind}")).await;
    }

    let mut g = Gate::planned(json!([{"name":"unit"}, {"name":"sdk"}]));
    g.direct();
    g.pass().await.unwrap();
}

#[test]
fn a_run_and_its_plan_agree_on_work_left_for_the_train() {
    let mut g = Gate::planned(json!([{"name":"unit"}, by_on("sdk")]));
    g.tested.as_object_mut().unwrap().remove("test_plan");
    plan_agrees(&g.tested, &g.maker).unwrap();
    g.maker["test_plan"][1]["left_for"] = json!("train");
    assert!(plan_agrees(&g.tested, &g.maker).is_err());
    g.tested["steps"][1]["left_for"] = json!("train");
    plan_agrees(&g.tested, &g.maker).unwrap();
}

#[tokio::test]
async fn a_run_has_the_rows_of_its_plan_one_for_one() {
    let plan = json!([{"name":"unit"}, by_path("docs"), by_on("full")]);
    Gate::planned(plan.clone()).pass().await.unwrap();
    let mut g = Gate::planned(plan.clone());
    let mut turned = ran(&plan);
    turned.as_array_mut().unwrap().reverse();
    g.runs("steps", turned);
    g.pass().await.unwrap();
    for steps in [
        json!([{"name":"unit"}, by_path("docs")]),
        json!([{"name":"unit"}, by_path("docs"), by_on("full"), {"name":"more"}]),
        json!([{"name":"unit"}, by_path("docs"), {"name":"full"}]),
        json!([{"name":"unit"}, by_path("docs"), by_path("full")]),
        json!([by_on("unit"), by_path("docs"), by_on("full")]),
        json!([{"name":"other"}, by_path("docs"), by_on("full")]),
        json!([{"name":"unit"}, by_path("docs"),
            {"name":"full","trigger_skip":"main-only"}]),
    ] {
        let mut g = Gate::planned(plan.clone());
        g.runs("steps", ran(&steps));
        g.refused("the tests differ from their plan").await;
    }
}

#[tokio::test]
async fn the_full_of_a_run_agrees_with_its_plan() {
    for (row, full) in [(by_path("docs"), false), (by_on("docs"), true)] {
        let mut g = Gate::planned(json!([{"name":"unit"}, row]));
        assert_eq!(g.run["full"], full);
        g.pass().await.unwrap();
        g.runs("full", json!(!full));
        g.refused("`full` of the tests").await;
        // Also where only the verdict says so.
        g.runs("full", json!(full));
        g.verdict.body["full"] = json!(!full);
        g.refused("`full` of the tests").await;
    }
}

#[tokio::test]
async fn a_plan_can_leave_out_every_step_and_no_step_can_be_missing() {
    let mut g = Gate::planned(json!([by_path("unit"), by_on("full")]));
    g.pass().await.unwrap();
    // A change of a file that no step reads: no build step ran either.
    let out = json!([{"name":"compile","status":"skipped","selection":"unrelated"}]);
    g.builds("steps", out);
    g.pass().await.unwrap();
    g.without("test_plan");
    assert!(g.pass().await.is_err());
    for empty in [true, false] {
        let mut g = Gate::planned(json!([]));
        if empty {
            g.builds("steps", json!([]));
        }
        assert!(g.pass().await.is_err());
    }
}

#[tokio::test]
async fn a_name_twice_in_a_plan_fails_the_proof() {
    let g = Gate::planned(json!([{"name":"unit"}, {"name":"unit"}]));
    g.refused("names a step twice").await;
}

async fn requires_staged_comparison(gate: &impl Fn() -> Gate, why: &str) {
    let old = json!("e".repeat(40));
    gate().pass().await.unwrap();
    let mut g = gate();
    g.maker["compared"] = old.clone();
    g.refused(why).await;
    let mut g = gate();
    for d in [&mut g.built.body, &mut g.build] {
        d["compared"] = old.clone();
    }
    g.refused(why).await;
    let mut g = gate();
    g.without("compared");
    g.refused(why).await;
}

#[tokio::test]
async fn a_path_leaves_out_a_step_only_by_a_comparison_with_the_staged_main() {
    let build_step = json!([{"name":"compile","status":"pass","selection":"matched"},
        {"name":"docs","status":"skipped","selection":"unrelated"}]);
    for by_test in [true, false] {
        let gate = || {
            let row = if by_test {
                by_path("docs")
            } else {
                by_on("docs")
            };
            let mut g = Gate::planned(json!([{"name":"unit"}, row]));
            if !by_test {
                g.builds("steps", build_step.clone());
            }
            g
        };
        requires_staged_comparison(&gate, "a comparison with another commit").await;
        for file in ["recipe.toml", "tests.toml"] {
            let mut g = gate();
            g.change = Some(change("", &["src/a", file]).unwrap());
            g.refused("touches a recipe file").await;
        }
        let mut g = gate();
        g.change = Some(change("", &["docs/recipe.toml"]).unwrap());
        g.pass().await.unwrap();
    }
    // No path left out a step, so what it was compared with is nothing here.
    let mut g = Gate::planned(json!([{"name":"unit"}, by_on("full")]));
    g.builds("compared", json!("e".repeat(40)));
    g.pass().await.unwrap();
}

#[tokio::test]
async fn the_event_cannot_name_another_plan_than_its_record() {
    for (key, value) in [
        ("compared", json!("e".repeat(40))),
        ("test_plan", json!([{"name":"unit"}])),
    ] {
        let mut g = Gate::planned(json!([{"name":"unit"}, by_on("full")]));
        g.build[key] = value;
        g.refused("event differs from record").await;
    }
}

#[tokio::test]
async fn a_record_of_tests_holds_the_plan_of_its_build_or_none() {
    let plan = json!([{"name":"unit"}, by_on("full")]);
    let mut g = Gate::planned(plan.clone());
    g.pass().await.unwrap();
    for d in [&mut g.run, &mut g.tested] {
        d.as_object_mut().unwrap().remove("test_plan");
    }
    g.pass().await.unwrap();
    let other = json!([{"name":"unit"}]);
    let mut g = Gate::planned(plan.clone());
    g.run["test_plan"] = other.clone();
    g.refused("the plan of another build").await;
    let mut g = Gate::planned(plan.clone());
    g.tested["test_plan"] = other;
    g.refused("the plan of another build").await;
    let mut g = Gate::planned(plan.clone());
    g.verdict.body["test_plan"] = plan;
    g.refused("event differs from record").await;
}

#[tokio::test]
async fn a_build_step_of_a_repository_can_say_which_paths_chose_it() {
    for (valid, row) in [
        (true, json!({"status":"pass","selection":"matched"})),
        (true, json!({"status":"pass","selection":"required"})),
        (true, json!({"status":"pass","selection":"nightly"})),
        (true, json!({"status":"skipped","selection":"unrelated"})),
        (
            false,
            json!({"status":"pass","selection":"matched","changed_paths":1}),
        ),
        (false, json!({"status":"pass","selection":"unrelated"})),
        (false, json!({"status":"skipped","selection":"matched"})),
        (
            false,
            json!({"status":"skipped","selection":"unrelated","changed_paths":0}),
        ),
        (
            false,
            json!({"status":"skipped","selection":"unrelated","trigger_skip":"main-only"}),
        ),
        (
            false,
            json!({"status":"skipped","selection":"unrelated","reason":"stopped"}),
        ),
        (false, json!({"status":"skipped"})),
    ] {
        let mut row = row;
        row["name"] = json!("docs");
        let steps = json!([{"name":"compile","status":"pass"}, row]);
        let mut g = Gate::planned(json!([{"name":"unit"}]));
        g.builds("steps", steps.clone());
        assert_eq!(g.pass().await.is_ok(), valid, "{row}");
        // For every other unit a path leaves out nothing, whatever the build says.
        let mut g = Gate::new();
        g.builds("compared", g.build["base_sha"].clone());
        g.builds("test_plan", json!([{"name":"unit"}]));
        g.pass().await.unwrap();
        g.builds("steps", steps);
        assert!(g.pass().await.is_err(), "{row}");
    }
    let mut g = Gate::new();
    g.builds("compared", g.build["base_sha"].clone());
    g.builds("test_plan", json!([{"name":"unit"}, by_on("full")]));
    g.runs("steps", ran(&json!([{"name":"unit"}, by_on("full")])));
    assert!(g.pass().await.is_err());
    // Nor may the gate of another unit be asked for less than every step.
    let mut g = Gate::new();
    g.build["asked"]["request"]["body"]["full"] = json!(false);
    g.refused("wrong build scope").await;
}

#[tokio::test]
async fn a_build_step_of_a_repository_can_be_left_out_by_the_landed_recipe() {
    let mut row = left_out("docs");
    let mut g = Gate::planned(json!([{"name":"unit"}]));
    g.builds("steps", json!([{"name":"compile","status":"pass"}, row]));
    g.pass().await.unwrap();
    row["reason"] = json!("stopped");
    g.builds("steps", json!([{"name":"compile","status":"pass"}, row]));
    assert!(g.pass().await.is_err());
}

#[tokio::test]
async fn a_trigger_skip_needs_a_proven_comparison_for_an_ordinary_change_with_release_paths() {
    let why = "a trigger may have left out a pull-request step";
    for by_test in [false, true] {
        let gate = || {
            let mut g = if by_test {
                Gate::planned(json!([{"name":"unit"}, by_on("pr")]))
            } else {
                let mut g = Gate::planned(json!([{"name":"unit"}]));
                g.builds(
                    "steps",
                    json!([{"name":"compile","status":"pass"},
                        {"name":"pr","status":"skipped","trigger_skip":"trigger-mismatch"}]),
                );
                g
            };
            g.change = Some(change(RELEASE, &["src/a"]).unwrap());
            g
        };
        requires_staged_comparison(&gate, why).await;
        let mut g = gate();
        g.without("compared");
        g.change = Some(change("", &["src/a"]).unwrap());
        g.pass().await.unwrap();
    }

    let mut g = Gate::planned(json!([{"name":"unit"},
        {"name":"publish","trigger_skip":"release-only"}]));
    g.change = Some(change(RELEASE, &["src/a"]).unwrap());
    g.without("compared");
    g.pass().await.unwrap();
}

#[tokio::test]
async fn a_release_cut_is_proved_by_its_steps_and_not_by_the_comparison() {
    let cut = &["docs/releases/1.md"];
    let gate = |plan: Value, compared: bool, paths: &[&str]| {
        let mut g = Gate::planned(plan);
        g.change = Some(change(RELEASE, paths).unwrap());
        if !compared {
            g.without("compared");
        }
        g
    };
    for compared in [true, false] {
        let out = json!([{"name":"unit"}, by_on("full")]);
        let g = gate(out.clone(), compared, cut);
        g.refused("[release] steps did not pass").await;
        // The same plan is right for a change of no release path.
        for other in ["docs/releases-old.md", "docs"] {
            gate(out.clone(), true, &[other]).pass().await.unwrap();
        }
        // `mac-full` has no row on this platform.
        let all = json!([{"name":"unit"}, {"name":"full"}]);
        gate(all, compared, cut).pass().await.unwrap();
        let none = gate(json!([{"name":"unit"}]), compared, cut);
        none.refused("no step of [release]").await;
    }
    let one = json!([{"name":"full"}, by_on("mac-full")]);
    let g = gate(one, true, cut);
    g.refused("[release] steps did not pass").await;
    let g = gate(json!([{"name":"unit"}, by_path("full")]), true, cut);
    g.refused("[release] steps did not pass").await;
    let mut g = Gate::whole();
    g.change = Some(change(RELEASE, cut).unwrap());
    g.runs("steps", ran(&json!([{"name":"unit"}, {"name":"full"}])));
    g.refused("a release cut without a test plan").await;
}

#[test]
fn a_release_table_that_cannot_be_read_is_no_change_at_all() {
    let steps = "[[step]]\nname='full'\n";
    for table in [
        "[release]\n",
        "[release]\npaths='docs'\nsteps=['full']\n",
        "[release]\npaths=[]\nsteps=['full']\n",
        "[release]\npaths=['docs']\nsteps=[]\n",
        "[release]\npaths=['docs']\nsteps=['other']\n",
        "[release]\npaths=['docs/**']\nsteps=['full']\n",
        "[release]\npaths=['docs/']\nsteps=['full']\n",
        "[release]\npaths=['../docs']\nsteps=['full']\n",
        "[release",
    ] {
        let e = change(&format!("{table}{steps}"), &["src/a"]).unwrap_err();
        assert!(e.to_string().contains("cannot be read"), "{table}: {e}");
    }
    change(steps, &["src/a"]).unwrap();
}

/// Whoever asked for the statement, the work behind it was compared with an
/// older main.
#[tokio::test]
async fn a_ready_build_compared_behind_the_staged_main_is_not_used() {
    for behind in [false, true] {
        let mut g = Gate::planned(json!([{"name":"unit"}, by_path("docs")]));
        if behind {
            g.maker["compared"] = json!("e".repeat(40));
        }
        assert_eq!(g.maker["purpose"], "ready");
        let ask: LandAsk = serde_json::from_value(json!({"repo":"demo","pr":11,"issue":7,
            "head":g.build["head"],"asked_at":"20261218T000000Z","request":"land-1",
            "revision":1}))
        .unwrap();
        let staged = Staged {
            pr: 11,
            main: string(&g.build["base_sha"]).into(),
            head: ask.head.clone(),
            tree: string(&g.build["tree"]).into(),
            merge: "d".repeat(40),
        };
        let gate = plan::Gate {
            ask: &ask,
            // The pass names none, and counts all the same.
            life: Some(57),
            staged: &staged,
            unit: g.unit,
            test_recipe: 7,
            change: g.change.as_ref(),
            originals: &[&g.built, &g.verdict],
            after: 0,
            visit: None,
            moved: None,
            asked: &Default::default(),
            past: None,
            recorded: None,
        };
        let hub = g.hub().await.connect("lander");
        match gate.state(&hub, "linux-x86_64").await.unwrap() {
            State::Pass(work) => assert!(!behind && work.build == g.built.place.seq),
            State::Open(request) => {
                assert!(behind);
                assert_eq!(request.body["full"], false);
                assert!(accepts("req.builder.run.v2", &request.body));
            }
            State::Unheard(request) => panic!("{:?}", request.id),
            State::Held(id) | State::Building(id) | State::Testing(id) => panic!("{id}"),
        }
        // A record that the hub does not give refutes no pass (hgl-ai#3325).
        let unread = g.hub().await;
        unread.reads("lander", &["doc.tester.>".into()]);
        let unread = unread.connect("lander");
        let state = gate.state(&unread, "linux-x86_64").await;
        let e = state.err().unwrap();
        assert_eq!(e.to_string(), "a pass of this gate is unread");
    }
}
