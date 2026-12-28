use super::*;
use hgl_ai_kit::{Place, hub::memory::MemoryHub};
use serde_json::json;

mod repository;

macro_rules! fixture {
    ($path:literal) => {
        serde_json::from_str::<Value>(include_str!(concat!(
            "../../../../contracts/",
            $path,
            ".json"
        )))
        .unwrap()
    };
}

/// The contract's row of a step that the landed recipe leaves out, as step `name`.
fn left_out(name: &str) -> Value {
    let build =
        fixture!("builder/doc.builder.build.v2.examples/ok/gate-step-left-out-by-landed-recipe");
    let mut rows = build["steps"].as_array().unwrap().iter();
    let mut row = rows.find(|r| r["status"] == "skipped").unwrap().clone();
    row["name"] = json!(name);
    row
}

// A gate restating a worker's Ready build and its release tests on the same tree.
struct Gate {
    unit: &'static str,
    change: Option<Change>,
    built: Message,
    verdict: Message,
    build: Value,
    run: Value,
    maker: Value,
    tested: Value,
}

impl Gate {
    fn new() -> Self {
        let mut built = Message::decode(
            include_bytes!(
                "../../../../contracts/builder/evt.builder.built.v2.examples/ok/gate.json"
            ),
            Place::new("EVT", 3),
        )
        .unwrap();
        let mut run = fixture!("tester/doc.tester.run.v2.examples/ok/gate");
        let mut maker = fixture!("builder/doc.builder.build.v2.examples/ok/ready-worker");
        let mut tested = fixture!("tester/doc.tester.run.v2.examples/ok/ready-worker");
        for doc in [&mut built.body, &mut run, &mut maker, &mut tested] {
            doc["tree"] = json!("a".repeat(40));
        }
        for doc in [&mut built.body, &mut maker] {
            doc["steps"] = json!([{"name":"fmt","status":"pass"},{"name":"compile","status":"pass"},{"name":"pack","status":"skipped","trigger_skip":"main-only"}]);
        }
        built.body["reused"] = json!({"from":maker["id"],"host":maker["host"],"how":"pass"});
        run["reused"] = json!({"from":tested["id"],"host":tested["host"],"how":"pass"});
        let mut build = built.body.clone();
        let mut ask = fixture!("builder/req.builder.run.v2.examples/ok/gate");
        ask["env"]["about"] = json!(built.env.about);
        for k in ["id", "repo", "head", "unit"] {
            ask["body"][k] = build[k].clone();
        }
        ask["body"]["base"] = build["base_sha"].clone();
        ask["body"]["issue"] = json!(11);
        build["asked"] = json!({"request":ask});
        let mut verdict = built.clone();
        verdict.env.id = "verdict".into();
        verdict.env.sender = "tester".into();
        verdict.env.kind = "evt.tester.verdict".into();
        verdict.env.v = 1;
        verdict.place.seq += 1;
        verdict.body = run.clone();
        verdict.body.as_object_mut().unwrap().remove("asked");
        verdict.body["word"] = json!("pass");
        Self {
            unit: "demo",
            change: None,
            built,
            verdict,
            build,
            run,
            maker,
            tested,
        }
    }

    async fn hub(&self) -> MemoryHub {
        let (hub, _) = MemoryHub::scripted();
        for (owner, kind, value) in [
            ("builder", BUILD, &self.build),
            ("builder", BUILD, &self.maker),
            ("tester", RUN, &self.run),
            ("tester", RUN, &self.tested),
        ] {
            hub.connect(owner)
                .doc_create(&format!("{kind}.{}", string(&value["id"])), value.clone())
                .await
                .unwrap();
        }
        hub
    }

    async fn pass(&self) -> Result<DispatchPass> {
        let hub = self.hub().await;
        let want = Want {
            target: Target {
                repo: "demo",
                issue: 7,
                pr: 11,
                head: string(&self.build["head"]),
                main: string(&self.build["base_sha"]),
            },
            unit: self.unit,
            platform: "linux-x86_64",
            tree: string(&self.build["tree"]),
            build_recipe: 41,
            test_recipe: 7,
            packed: &Default::default(),
            change: self.change.as_ref(),
        };
        want.verdict_state(&hub.connect("lander"), &self.built, &self.verdict)
            .await
    }
}

#[test]
fn no_zero_git_objects_in_gate_or_producer_summaries() {
    let g = Gate::new();
    for (kind, mut row) in [
        (BUILD, g.build),
        (RUN, g.run),
        (BUILD, g.maker),
        (RUN, g.tested),
    ] {
        assert!(complete(kind, &row));
        for field in ["head", "base_sha", "tree", "checkout_sha", "source_head"] {
            row[field] = json!("0".repeat(40));
            assert!(!complete(kind, &row), "{field}");
            row[field] = json!("a".repeat(40));
            assert!(complete(kind, &row), "{field}");
        }
    }
}

/// hgl-ai#3839: the build of one host, tested on another.
#[tokio::test]
async fn a_statement_counts_from_its_unit_on_the_host_that_it_states() {
    let sent = |builder: &str, tester: &str| {
        let mut g = Gate::new();
        g.built.env.sender = builder.into();
        g.verdict.env.sender = tester.into();
        g
    };
    let (build, test) = ("builder.build-a", "tester.test-a");
    // The last two are the history over a change to an identity for each host.
    for (b, t) in [
        ("builder", "tester"),
        (build, test),
        ("builder", test),
        (build, "tester"),
    ] {
        sent(b, t).pass().await.unwrap();
    }
    let error = async |g: Gate| g.pass().await.err().unwrap().to_string();
    for wrong in [
        "tester.build-a",
        "bridge.build-a",
        "builder.",
        "builder.build-b",
        "builder.build-a.x",
        "builder.Build-a",
        "builderx.build-a",
        "builder-build-a",
        "x.builder.build-a",
        "",
    ] {
        assert_eq!(error(sent(wrong, test)).await, "missing build", "{wrong}");
    }
    for wrong in [
        "builder.test-a",
        "tester.build-a",
        "tester.",
        "tester.test-a.x",
    ] {
        assert_eq!(
            error(sent(build, wrong)).await,
            "missing verdict",
            "{wrong}"
        );
    }
    // The run still names the exact build statement, but the build record has
    // moved to a different host since that statement was made.
    let mut g = sent(build, test);
    g.build["host"] = json!("build-b");
    assert_eq!(error(g).await, "event differs from record");
    let mut g = sent(build, "tester.test-b");
    g.verdict.body["host"] = json!("test-b");
    assert!(g.pass().await.is_err());
}

#[tokio::test]
async fn the_gate_passes_with_the_replacement_build_and_test() -> Result<()> {
    use crate::{landing::Staged, plan, queue::LandAsk};

    let mut g = Gate::new();
    g.direct();
    g.built.env.sender = "builder.build-a".into();
    g.verdict.env.sender = "tester.test-a".into();
    let old_build = g.built.clone();
    g.run["builder"] = json!("build-b");
    g.verdict.body["builder"] = json!("build-b");
    let mut late_test = g.verdict.clone();
    late_test.place.seq = 7;
    let hub = g.hub().await;
    hub.unit("builder", "builder", true);
    hub.unit("tester", "tester", true);
    let lander = hub.connect("lander");

    g.built.env.sender = "builder.build-b".into();
    g.built.env.id = "replacement-build".into();
    g.built.place.seq = 5;
    g.verdict.env.sender = "tester.test-b".into();
    g.verdict.env.id = "replacement-verdict".into();
    g.verdict.place.seq = 6;
    for row in [&mut g.build, &mut g.built.body] {
        row["host"] = json!("build-b");
    }
    for row in [&mut g.run, &mut g.verdict.body] {
        row["host"] = json!("test-b");
        row["builder"] = json!("build-b");
    }
    g.run["asked"]["event"]["id"] = json!(g.built.env.id);
    for (owner, kind, row) in [
        ("builder.build-b", BUILD, &g.build),
        ("tester.test-b", RUN, &g.run),
    ] {
        let key = format!("{kind}.{}", string(&row["id"]));
        let revision = lander.doc_get(&key).await?.unwrap().revision;
        hub.connect(owner)
            .doc_update(&key, row.clone(), revision)
            .await?;
    }

    let ask: LandAsk = serde_json::from_value(json!({
        "repo":"demo","pr":11,"issue":7,"head":g.build["head"],
        "asked_at":"20261218T000000Z","request":"land-11","revision":1
    }))?;
    let staged = Staged {
        pr: ask.pr,
        head: ask.head.clone(),
        main: string(&g.build["base_sha"]).into(),
        tree: string(&g.build["tree"]).into(),
        merge: "d".repeat(40),
    };
    let mut gate = plan::Gate {
        ask: &ask,
        life: None,
        staged: &staged,
        unit: g.unit,
        test_recipe: 7,
        change: None,
        originals: &[],
        after: 0,
        asked: &plan::Asked::new(),
        past: None,
        recorded: None,
    };
    let stale_build = [&old_build, &g.verdict];
    gate.originals = &stale_build;
    assert!(gate.decided(&lander, "linux-x86_64").await?.is_none());
    let stale_test = [&g.built, &late_test];
    gate.originals = &stale_test;
    assert!(gate.decided(&lander, "linux-x86_64").await?.is_none());

    let history = [&old_build, &g.built, &g.verdict, &late_test];
    gate.originals = &history;
    let plan::State::Pass(work) = gate.state(&lander, "linux-x86_64").await? else {
        panic!("the original ask did not advance with the replacement evidence");
    };
    assert_eq!(
        (work.build, work.verdict),
        (g.built.place.seq, g.verdict.place.seq)
    );
    Ok(())
}

#[tokio::test]
async fn producer_must_have_run_the_stated_steps_including_skips() {
    let mut ok = Gate::new();
    ok.maker["steps"][0]["wall_ms"] = json!(15);
    ok.pass().await.unwrap();
    for change in [
        |g: &mut Gate| g.maker["steps"] = json!([{"name":"fmt","status":"pass"}]),
        |g: &mut Gate| g.maker["steps"][1]["name"] = json!("other"),
        |g: &mut Gate| g.maker["steps"][1]["status"] = json!("skipped"),
        |g: &mut Gate| g.maker["steps"][2]["status"] = json!("pass"),
        |g: &mut Gate| g.tested["steps"][0]["name"] = json!("other"),
        |g: &mut Gate| {
            g.tested["steps"]
                .as_array_mut()
                .unwrap()
                .push(json!({"name":"extra","status":"skipped"}))
        },
        |g: &mut Gate| g.tested["asked"]["event"]["steps"] = json!(["unit"]),
    ] {
        let mut g = Gate::new();
        change(&mut g);
        assert!(g.pass().await.is_err());
    }
    let mut g = Gate::new();
    g.maker["purpose"] = json!("iterate");
    g.maker.as_object_mut().unwrap().remove("test");
    let job = &mut g.maker["asked"]["request"]["body"];
    job["purpose"] = json!("iterate");
    job.as_object_mut().unwrap().remove("test");
    job["worktree_trigger"] = json!("manual");
    job["steps"] = json!(["fmt"]);
    assert!(accepts("doc.builder.build.v2", &g.maker));
    assert!(check_build_scope(&g.maker).is_err());
    let job = &mut g.maker["asked"]["request"]["body"];
    job["worktree_trigger"] = json!("full");
    job.as_object_mut().unwrap().remove("steps");
    assert!(check_build_scope(&g.maker).is_err());
}

#[tokio::test]
async fn another_gate_with_the_same_tree_cannot_substitute_a_partial_pass() {
    let mut g = Gate::new();
    let build_id = g.maker["id"].clone();
    let run_id = g.tested["id"].clone();
    g.maker = g.build.clone();
    g.maker.as_object_mut().unwrap().remove("reused");
    g.maker["id"] = build_id.clone();
    g.maker["asked"]["request"]["body"]["id"] = build_id.clone();
    g.maker["asked"]["request"]["env"]["id"] = json!("previous-ask");
    g.tested = g.run.clone();
    g.tested.as_object_mut().unwrap().remove("reused");
    g.tested["id"] = run_id;
    g.tested["build"] = build_id.clone();
    g.tested["asked"]["event"]["build"] = build_id;
    g.tested["asked"]["event"]["id"] = json!("previous-built");
    g.pass().await.unwrap();
    g.maker["steps"].as_array_mut().unwrap().truncate(1);
    assert!(g.pass().await.is_err());
}

#[tokio::test]
async fn both_sides_need_executed_work_even_if_all_records_agree() {
    for build in [true, false] {
        for steps in [json!([]), json!([{"name":"only","status":"skipped"}])] {
            let mut g = Gate::new();
            let docs = if build {
                [&mut g.built.body, &mut g.build, &mut g.maker]
            } else {
                [&mut g.verdict.body, &mut g.run, &mut g.tested]
            };
            for doc in docs {
                doc["steps"] = steps.clone();
            }
            assert!(g.pass().await.is_err(), "{build} {steps}");
        }
    }
}

#[tokio::test]
async fn no_gate_target_even_through_old_versions() {
    for v in [1, 2] {
        for field in ["notify", "notify_parts", "both"] {
            for index in 0..6 {
                let mut g = Gate::new();
                g.built.env.v = v;
                let d = match index {
                    0 => &mut g.built.body,
                    1 => &mut g.verdict.body,
                    2 => &mut g.build,
                    3 => &mut g.run,
                    4 => &mut g.run["asked"]["event"],
                    _ => &mut g.build["asked"]["request"]["body"],
                };
                if field != "notify" {
                    d["notify_parts"] = g.maker["notify_parts"].clone();
                }
                if field != "notify_parts" {
                    d["notify"] = json!("control");
                }
                assert!(g.pass().await.is_err(), "v{v} {field} {index}");
            }
        }
    }
    let mut g = Gate::new();
    g.built.env.about.as_mut().unwrap().ask = Some("foreign-ask".into());
    assert!(g.pass().await.is_err());
}

#[tokio::test]
async fn role_reuse_follows_the_asking_seat_and_ask_id() {
    for seat in [
        json!({"kind":"topic","name":"designer","repo":"demo","issue":7}),
        json!("impl-demo-7"),
    ] {
        let mut g = Gate::new();
        let env = &mut g.maker["asked"]["request"]["env"];
        env.as_object_mut().unwrap().remove("seat_parts");
        let (stamp, target) = if seat.is_string() {
            ("seat", "notify")
        } else {
            ("seat_parts", "notify_parts")
        };
        env[stamp] = seat.clone();
        env["role"] = json!("designer");
        for d in [&mut g.maker, &mut g.tested] {
            d.as_object_mut().unwrap().remove("notify_parts");
            d[target] = seat.clone();
        }
        let event = &mut g.tested["asked"]["event"];
        event.as_object_mut().unwrap().remove("notify_parts");
        event[target] = seat;
        g.pass().await.unwrap();
        g.tested["asked"]["event"]["ask"] = json!("some-other-ask");
        assert!(g.pass().await.is_err());
    }
    for change in [
        |g: &mut Gate| g.maker["notify_parts"]["issue"] = json!(8),
        |g: &mut Gate| g.maker["asked"]["request"]["env"]["seat_parts"]["issue"] = json!(8),
        |g: &mut Gate| g.maker["asked"]["request"]["body"]["notify"] = json!("impl-demo-7"),
        |g: &mut Gate| g.tested["notify_parts"]["issue"] = json!(8),
        |g: &mut Gate| g.tested["asked"]["event"]["notify_parts"]["issue"] = json!(8),
        |g: &mut Gate| g.tested["asked"]["event"]["notify"] = json!("impl-demo-7"),
        |g: &mut Gate| g.maker["asked"]["request"]["env"]["sender"] = json!("lander"),
    ] {
        let mut g = Gate::new();
        change(&mut g);
        assert!(g.pass().await.is_err());
    }
}

#[tokio::test]
async fn packed_artifacts_allow_explicit_false_or_omitted_full() {
    let mut artifact =
        fixture!("builder/doc.builder.build.v2.examples/ok/queued-artifact-from-landed");
    artifact["version"] = artifact["head"].clone();
    artifact["recipe_rev"] = json!(3);
    artifact["status"] = json!("pass");
    artifact["steps"] = json!([{"name":"pack","status":"pass"}]);
    let build = json!({"id":"release","packed":[{"unit":"tester","version":artifact["version"],"build":artifact["id"],"platform":"linux","arch":"x86_64"}]});
    let want = Want {
        target: Target {
            repo: "hgl-ai",
            issue: 11,
            pr: 11,
            head: "",
            main: "",
        },
        unit: "release",
        platform: "linux-x86_64",
        tree: "",
        build_recipe: 1,
        test_recipe: 1,
        packed: &BTreeMap::from([("tester".into(), string(&artifact["version"]).into())]),
        change: None,
    };
    for flag in [None, Some(false), Some(true)] {
        if let Some(full) = flag {
            artifact["asked"]["event"]["body"]["full"] = json!(full);
        }
        let (hub, _) = MemoryHub::scripted();
        hub.connect("builder")
            .doc_create(
                &format!("{BUILD}.{}", string(&artifact["id"])),
                artifact.clone(),
            )
            .await
            .unwrap();
        let result = DispatchPass::default()
            .packed_inputs(&hub.connect("lander"), &want, &build)
            .await;
        assert_eq!(result.is_ok(), flag != Some(true), "{flag:?} {result:?}");
    }
}

#[tokio::test]
async fn result_correlation_is_optional_but_must_name_the_gate_request() {
    for v in [1, 2] {
        for (build, test) in [(true, false), (false, true), (true, true)] {
            let mut g = Gate::new();
            let id = string(&g.build["asked"]["request"]["env"]["id"]).to_owned();
            g.built.env.v = v;
            g.built.env.about.as_mut().unwrap().ask = build.then(|| id.clone());
            g.verdict.env.about.as_mut().unwrap().ask = test.then_some(id);
            g.pass().await.unwrap();
            g.verdict.env.about.as_mut().unwrap().ask = Some("foreign".into());
            assert!(g.pass().await.is_err());
        }
    }
    let mut g = Gate::new();
    g.run["asked"]["event"]["ask"] = g.build["asked"]["request"]["env"]["id"].clone();
    assert!(g.pass().await.is_err());
}

impl Gate {
    fn direct(&mut self) {
        for d in [
            &mut self.build,
            &mut self.run,
            &mut self.built.body,
            &mut self.verdict.body,
        ] {
            d.as_object_mut().unwrap().remove("reused");
        }
    }
}

#[tokio::test]
async fn only_full_steps_and_explained_omissions_prove_a_gate() {
    for build in [true, false] {
        for (valid, row) in [
            (true, json!({"status":"pass","selection":"full"})),
            (
                build,
                json!({"status":"skipped","trigger_skip":"main-only"}),
            ),
            (build, left_out("compile")),
            (false, json!({"status":"skipped","selection":"unrelated"})),
            (
                false,
                json!({"status":"skipped","reason":"left out by the override (without)"}),
            ),
            (false, json!({"status":"skipped"})),
            (false, json!({"status":"pass","selection":"matched"})),
            (
                false,
                json!({"status":"pass","trigger_skip":"release-only"}),
            ),
            (
                false,
                json!({"status":"skipped","selection":"unrelated","trigger_skip":"main-only"}),
            ),
        ] {
            let mut g = Gate::new();
            g.direct();
            let mut step = row;
            step["name"] = json!("compile");
            let pair = if build {
                [&mut g.build, &mut g.built.body]
            } else {
                [&mut g.run, &mut g.verdict.body]
            };
            for d in pair {
                d["steps"] = json!([{"name":"fmt","status":"pass"},step]);
            }
            assert_eq!(g.pass().await.is_ok(), valid, "build={build} {step}");
        }
    }
}

#[tokio::test]
async fn a_reused_release_run_must_execute_every_test_step() {
    for skip in [
        json!({"name":"integration","status":"skipped","trigger_skip":"main-only"}),
        left_out("integration"),
    ] {
        let mut g = Gate::new();
        for d in [&mut g.tested, &mut g.run, &mut g.verdict.body] {
            d["steps"].as_array_mut().unwrap().push(skip.clone());
        }
        assert!(g.pass().await.is_err(), "{skip}");
        let (hub, _) = MemoryHub::scripted();
        let id = string(&g.tested["id"]);
        hub.connect("tester")
            .doc_create(&format!("{RUN}.{id}"), g.tested.clone())
            .await
            .unwrap();
        assert!(
            DispatchPass::default()
                .read(&hub.connect("lander"), RUN, id)
                .await
                .is_err()
        );
    }
}

#[tokio::test]
async fn reuse_cannot_rewrite_why_a_step_ran_or_was_skipped() {
    for row in [
        json!({"name":"pack","status":"skipped","selection":"unrelated"}),
        json!({"name":"pack","status":"skipped","trigger_skip":"release-only"}),
        left_out("pack"),
    ] {
        let mut g = Gate::new();
        g.maker["steps"][2] = row;
        assert!(g.pass().await.is_err());
    }
    let mut g = Gate::new();
    g.tested["steps"][0]["selection"] = json!("full");
    assert!(g.pass().await.is_err());
}

fn iterate_producer() -> Gate {
    let mut g = Gate::new();
    g.direct();
    for d in [&mut g.build, &mut g.built.body, &mut g.maker] {
        d["steps"] = json!([{"name":"compile","status":"pass"}]);
    }
    for d in [&mut g.build, &mut g.built.body] {
        d["reused"] = json!({"from":g.maker["id"],"host":g.maker["host"],"how":"pass"});
    }
    g.maker["purpose"] = json!("iterate");
    g.maker.as_object_mut().unwrap().remove("test");
    let job = &mut g.maker["asked"]["request"]["body"];
    job["purpose"] = json!("iterate");
    job.as_object_mut().unwrap().remove("test");
    g
}

/// #6137. A stored gate can name an iterate producer from before the
/// builder separated the keys. Even identical work cannot supply that gate.
#[tokio::test]
async fn a_stored_iterate_producer_cannot_supply_a_gate() {
    let mut g = iterate_producer();
    let refused = async |g: &Gate| {
        assert!(accepts("doc.builder.build.v2", &g.maker));
        assert_eq!(g.pass().await.unwrap_err().to_string(), "wrong build scope");
    };
    refused(&g).await;
    let handoff = json!({"steps":["unit"],"times":3});
    g.maker["asked"]["request"]["body"]["test"] = handoff.clone();
    g.maker["test"] = handoff;
    refused(&g).await;
    for trigger in [
        json!({"pull_request":{"full":false}}),
        json!("workflow_dispatch"),
        json!("nightly"),
        json!("release_tag"),
    ] {
        g.maker["asked"]["request"]["body"]["worktree_trigger"] = trigger;
        refused(&g).await;
    }
}

#[tokio::test]
async fn worker_role_and_binding_are_part_of_the_original_ask() {
    for (worker, role) in [
        ("impl", "implementor"),
        ("test", "test-writer"),
        ("debug", "debugger"),
        ("review", "reviewer"),
        ("review-final", "reviewer"),
        ("pin", "pin-updater"),
    ] {
        let mut g = Gate::new();
        g.maker["notify_parts"]["role"] = json!(worker);
        g.tested["notify_parts"]["role"] = json!(worker);
        g.tested["asked"]["event"]["notify_parts"]["role"] = json!(worker);
        let env = &mut g.maker["asked"]["request"]["env"];
        env["seat_parts"]["role"] = json!(worker);
        env["role"] = json!(role);
        if worker == "pin" {
            env.as_object_mut().unwrap().remove("account");
            env.as_object_mut().unwrap().remove("model");
        }
        g.pass().await.unwrap();
        g.maker["asked"]["request"]["env"]["role"] = json!(if worker == "impl" {
            "reviewer"
        } else {
            "implementor"
        });
        assert!(g.pass().await.is_err(), "{worker}");
    }
    let mut g = Gate::new();
    let env = g.maker["asked"]["request"]["env"].as_object_mut().unwrap();
    env.remove("account");
    env.remove("model");
    assert!(g.pass().await.is_err());
}

fn landed_artifact(maker: &Value, version: &str) -> Value {
    let mut a = fixture!("builder/doc.builder.build.v2.examples/ok/queued-artifact-from-landed");
    for k in [
        "repo",
        "unit",
        "host",
        "tree",
        "steps",
        "status",
        "recipe_rev",
    ] {
        a[k] = maker[k].clone();
    }
    a["version"] = json!(version);
    a["reused"] = json!({"from":maker["id"],"host":maker["host"],"how":"pass"});
    for k in ["repo", "unit"] {
        a["asked"]["event"]["body"][k] = a[k].clone();
    }
    a["asked"]["event"]["body"]["cold"] = json!(false);
    a
}

async fn packed_proof(id: &Value, version: &str, docs: &[&Value]) -> Result<DispatchPass> {
    let (hub, _) = MemoryHub::scripted();
    let builder = hub.connect("builder");
    for d in docs {
        builder
            .doc_create(&format!("{BUILD}.{}", string(&d["id"])), (*d).clone())
            .await
            .unwrap();
    }
    let build = json!({"id":"release","host":"build-a","packed":[{"unit":"demo","version":version,"build":id,"platform":"linux","arch":"x86_64"}]});
    let want = Want {
        target: Target {
            repo: "demo",
            issue: 11,
            pr: 11,
            head: "",
            main: "",
        },
        unit: "release",
        platform: "linux-x86_64",
        tree: "",
        build_recipe: 1,
        test_recipe: 1,
        packed: &BTreeMap::from([("demo".into(), version.into())]),
        change: None,
    };
    let mut proof = DispatchPass::default();
    proof
        .packed_inputs(&hub.connect("lander"), &want, &build)
        .await?;
    Ok(proof)
}

#[tokio::test]
async fn packed_work_id_requires_a_current_landed_artifact_and_its_producer() {
    let mut gate = Gate::new();
    gate.direct();
    let version = "c".repeat(40);
    for maker in [&gate.build, &gate.maker] {
        let artifact = landed_artifact(maker, &version);
        assert_ne!(artifact["head"], version);
        assert_ne!(artifact["head"], maker["head"]);
        assert_ne!(artifact["base_sha"], maker["base_sha"]);
        let work = &maker["id"];
        for id in [work, &artifact["id"]] {
            let pass = packed_proof(id, &version, &[maker, &artifact])
                .await
                .unwrap();
            assert_eq!(pass.records.len(), 2);
            for doc in [maker, &artifact] {
                assert!(
                    pass.records
                        .contains_key(&format!("{BUILD}.{}", string(&doc["id"])))
                );
            }
            for replaced in [0, 1] {
                let mut docs = [maker.clone(), artifact.clone()];
                docs[replaced]["replaced"] = json!({"by":"20261218-190000-1f2e3d"});
                assert!(
                    packed_proof(id, &version, &[&docs[0], &docs[1]])
                        .await
                        .is_err()
                );
            }
        }
        assert!(packed_proof(work, &version, &[maker]).await.is_err());
        for (path, val) in [
            ("/version", json!("b".repeat(40))),
            ("/base_sha", json!("b".repeat(40))),
            ("/tree", json!("b".repeat(40))),
            ("/host", json!("different")),
            ("/reused/from", json!("20261218-190000-1f2e3d")),
        ] {
            let mut wrong = artifact.clone();
            *wrong.pointer_mut(path).unwrap() = val;
            assert!(
                packed_proof(work, &version, &[maker, &wrong])
                    .await
                    .is_err(),
                "{path}"
            );
        }
    }
}

#[tokio::test]
async fn packed_artifact_needs_a_landing_or_an_operator_request_for_that_commit() {
    let mut g = Gate::new();
    g.direct();
    let maker = &g.build;
    let version = "d".repeat(40);
    let landed = landed_artifact(maker, &version);
    let mut operator = landed.clone();
    let mut request = fixture!("builder/req.builder.run.v2.examples/ok/artifact-cold");
    request["body"] = landed["asked"]["event"]["body"].clone();
    operator["asked"] = json!({"request":request});
    for id in [&maker["id"], &landed["id"]] {
        let version = version.as_str();
        let check = |d: Value| async move { packed_proof(id, version, &[maker, &d]).await };
        check(landed.clone()).await.unwrap();
        check(operator.clone()).await.unwrap();
        let mut targeted = operator.clone();
        targeted["asked"]["request"]["env"]["about"] =
            json!({"repo":landed["repo"],"head":landed["head"]});
        check(targeted.clone()).await.unwrap();
        for (source, path, value) in [
            (&landed, "/asked/event/kind", json!("evt.lander.refused")),
            (&targeted, "/asked/request/env/sender", json!("tester")),
            (
                &targeted,
                "/asked/request/env/kind",
                json!("req.tester.run"),
            ),
            (&targeted, "/asked/request/env/v", json!(1)),
            (&targeted, "/asked/request/env/about/repo", json!("other")),
            (
                &targeted,
                "/asked/request/env/about/head",
                json!("b".repeat(40)),
            ),
        ] {
            let mut wrong = source.clone();
            *wrong.pointer_mut(path).unwrap() = value;
            assert!(check(wrong).await.is_err(), "{id} {path}");
        }
    }
}

#[tokio::test]
async fn release_work_requires_the_release_units_request() {
    let mut g = iterate_producer();
    g.maker["purpose"] = json!("release");
    g.maker.as_object_mut().unwrap().remove("notify_parts");
    let mut request = fixture!("builder/req.builder.run.v2.examples/ok/release-unit");
    for field in ["head", "unit", "repo", "id"] {
        request["body"][field] = g.maker[field].clone();
    }
    g.maker["asked"] = json!({"request":request});
    g.pass().await.unwrap();
    request["env"]["about"] = json!({"repo":"demo","head":g.maker["head"]});
    g.maker["asked"]["request"] = request.clone();
    g.pass().await.unwrap();
    for (field, value) in [
        ("sender", json!("operator")),
        ("kind", json!("req.builder.cancel")),
        ("v", json!(1)),
        ("about", json!({"repo":"other","head":g.maker["head"]})),
        ("about", json!({"repo":"demo","head":"b".repeat(40)})),
        ("about", json!({"repo":"demo"})),
    ] {
        let mut wrong = request.clone();
        wrong["env"][field] = value;
        g.maker["asked"]["request"] = wrong;
        assert!(g.pass().await.is_err(), "{field}");
    }
    for kind in ["evt.lander.refused", "evt.lander.landed"] {
        g.maker["asked"] = json!({"event":{"kind":kind,"id":"unrelated","body":request["body"]}});
        assert!(accepts("doc.builder.build.v2", &g.maker));
        assert!(g.pass().await.is_err(), "{kind}");
    }
}
