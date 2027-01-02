use super::*;
use crate::lane::scripted::{MAIN, RESTAGED_TIP, Train};

async fn submit(site: &Site, id: &str, unit: &str) {
    site.worker
        .submit(site.h.clone(), gate(site, id, unit))
        .await
        .unwrap();
}

fn gate(site: &Site, id: &str, unit: &str) -> Value {
    gate_at(site, id, unit, MAIN)
}

fn gate_at(site: &Site, id: &str, unit: &str, base: &str) -> Value {
    let mut ask = site.ask(id)["asked"].take();
    ask["request"]["env"]["about"] = json!({"repo":"hgl-ai","issue":12});
    let b = &mut ask["request"]["body"];
    b["purpose"] = "gate".into();
    b["unit"] = unit.into();
    b["base"] = base.into();
    site.worker.initial(site.h.as_ref(), id, ask)
}

async fn compile_site(unit: &'static str, steps: &str, suite_producer: &'static str) -> Site {
    let site = Site::with_unit(unit, steps, None, |_| {}).await;
    fs::write(
        site.root
            .path()
            .join("task/src")
            .join(crate::unit::path(unit, "tests.toml")),
        include_str!("../../../../../../tests.toml")
            .replace("unit = \"repository\"", &format!("unit = \"{unit}\"")),
    )
    .unwrap();
    site.run(move |ws, step, log, _| {
        assert_ne!(step.name, "main-packager");
        if step.name == suite_producer {
            let file = Path::new(&ws.build).join("hgl_ai_checks");
            fs::write(&file, "suite").unwrap();
            let artifact = json!({"reason":"compiler-artifact","target":{"name":"hgl_ai_checks","kind":["lib"]},
                "profile":{"test":true},"executable":file});
            fs::write(log, format!("{artifact}\n")).unwrap();
        }
        Script::pass()
    });
    site
}

async fn kept_compile(
    site: &Site,
    id: &str,
    unit: &str,
    options: impl FnOnce(&mut Value),
) -> Value {
    let until = utc_stamp(site.h.clock().now() + chrono::Duration::hours(1));
    let mut ask = gate(site, id, unit)["asked"].take();
    ask["request"]["env"] = json!({
        "id": format!("ask-{id}"), "kind":"req.builder.run", "v":3, "sender":"lander",
        "time":utc_stamp(site.h.clock().now()), "until":until, "reply":"_INBOX.lander.keep",
        "about":{"repo":"hgl-ai","pr":12,"head":HEAD}
    });
    let body = &mut ask["request"]["body"];
    body["requester"] = "lander".into();
    body["platform"] = "linux".into();
    body["arch"] = site.worker.lane.arch.clone().into();
    body["compile_only"] = json!({"keep":{"stack":id,"until":until}});
    options(body);
    let request = site.worker.initial(site.h.as_ref(), id, ask);
    site.worker.submit(site.h.clone(), request).await.unwrap();
    let row = site.ended(id).await;
    site.worker.drained().await;
    row
}

fn integration_marker(site: &Site, unit: &str) {
    let path = crate::unit::path(unit, "integration.toml");
    fs::write(site.root.path().join("task/src").join(path), "").unwrap();
}

#[tokio::test(start_paused = true)]
async fn integration_only_errors_fail_the_gate_without_running_tests() {
    let site = Site::new(
        r#"
[[step]]
name = "clippy"
run = "cargo clippy --all-targets --locked -- -D warnings"
parser = "cargo"
"#,
    )
    .await;
    // The marker is new in the checkout. The landed build recipe is still plain Clippy.
    integration_marker(&site, "demo");
    site.run(|_, step, _, _| {
        assert_eq!(step.name, "clippy");
        assert_eq!(step.cwd, "units/demo/.");
        assert_eq!(
            step.script,
            "cargo clippy --all-targets --locked -- -D warnings && \
             cargo clippy --bins --test 'integration*' --all-features --locked -- -D warnings"
        );
        StepRun {
            exit: Some(101),
            ..Script::pass()
        }
    });
    submit(&site, FIRST, "demo").await;
    let row = site.ended(FIRST).await;
    site.worker.drained().await;
    assert_eq!(row["status"], "fail", "{row}");
    assert!(
        row["steps"]
            .as_array()
            .unwrap()
            .iter()
            .any(|s| { s["name"] == "clippy" && s["status"] == "fail" })
    );
}

#[tokio::test(start_paused = true)]
async fn ready_lints_integration_even_without_a_lint_in_the_recipe() {
    let site = Site::new("[[step]]\nname='compile'\nrun='true'\n").await;
    integration_marker(&site, "demo");
    site.submit(FIRST).await;
    let row = site.ended(FIRST).await;
    site.worker.drained().await;
    assert_eq!(row["status"], "pass", "{row}");
    assert!(
        row["steps"]
            .as_array()
            .unwrap()
            .iter()
            .any(|s| { s["name"] == "integration-clippy" && s["status"] == "pass" })
    );
}

/// Their steps run in `kit/`, which has no `integration.toml`.
#[tokio::test(start_paused = true)]
async fn the_kit_and_the_contracts_keep_their_plan_and_the_tree_of_the_kit() {
    let steps = "[[step]]\nname='compile'\nrun='true'\n";
    for unit in [crate::unit::KIT, crate::unit::CONTRACTS] {
        let site = Site::with_unit(unit, steps, None, |_| {}).await;
        let tests = crate::unit::path(unit, "tests.toml");
        fs::write(
            site.root.path().join("task/src").join(tests),
            include_str!("../../../../plans/hgl-ai/kit/tests.toml")
                .replace("unit = \"kit\"", &format!("unit = \"{unit}\"")),
        )
        .unwrap();
        let record = gate(&site, FIRST, unit);
        let lane = &site.worker.lane;
        let job = lane.prepare(&record, &[], &Cancel::default()).unwrap();
        let own: Vec<_> = (job.recipe.steps.iter())
            .filter(|s| !crate::lane::reserved_check(s))
            .map(|s| (s.name.as_str(), s.run_for(crate::build::Platform::Linux)))
            .collect();
        assert_eq!(own, [("compile", Some("true"))], "{unit}");
        assert!(job.opts.integration_lint.is_none());
        let asked = site.script.asked.lock().unwrap();
        let kit: Vec<_> = asked
            .iter()
            .filter(|git| git.starts_with("ls-tree HEAD -- kit"))
            .collect();
        assert_eq!(kit, ["ls-tree HEAD -- kit"], "{unit}");
    }
}

#[tokio::test(start_paused = true)]
async fn kept_fallback_preserves_the_landers_build_rows_and_admits_the_pack() {
    let steps = r#"
[[step]]
name = "fmt"
run = "cargo fmt --check"
time = "5s"
cwd = "src"
[[step]]
name = "compile"
run = "cargo test --no-run --message-format=json"
parser = "cargo"
"#;
    let site = compile_site("demo", steps, "compile").await;
    integration_marker(&site, "demo");
    let produce = site.script.run.lock().unwrap().clone().unwrap();
    let commands = Arc::new(Mutex::new(Vec::new()));
    let seen = commands.clone();
    site.run(move |ws, step, log, cancel| {
        if step.name == "fmt" {
            seen.lock()
                .unwrap()
                .push((step.script.clone(), step.cwd.clone(), step.time.as_secs()));
        }
        produce(ws, step, log, cancel)
    });
    let mut quick: Vec<_> = crate::lane::generated_checks("gate")
        .map(|name| format!("checks-{name}"))
        .collect();
    quick.push("fmt".into());
    let row = kept_compile(&site, FIRST, "demo", |body| {
        body["full"] = true.into();
        body["compile_only"]["quick_steps"] = json!(quick);
    })
    .await;
    assert_eq!(row["proof"], "compiled", "{row}");
    assert_eq!(
        *commands.lock().unwrap(),
        [
            (
                "cargo clippy --bins --test 'integration*' --all-features --locked -- -D warnings"
                    .into(),
                "units/demo".into(),
                1800
            ),
            ("cargo fmt --check".into(), "units/demo/src".into(), 5)
        ]
    );
    // The lander expects the built-ins, the recipe's compile step and the pack.
    let expected = [
        "checks-change",
        "checks-contracts",
        "checks-units",
        "checks-literals",
        "fmt",
        "compile",
        "pack",
    ];
    let rows = row["steps"].as_array().unwrap();
    assert_eq!(rows.len(), expected.len());
    for name in expected {
        let mut matches = rows.iter().filter(|s| s["name"] == name);
        let step = matches.next().unwrap();
        assert!(matches.next().is_none());
        assert_eq!(step["status"], "pass");
        if name == "fmt" {
            assert_eq!(step["time_limit_secs"], 5);
        }
        assert!(step["trigger_skip"].is_null() && step["selection"].is_null());
        assert!(step.get("left_for").is_none() && step.get("changed_paths").is_none());
    }
    let tests = fs::read(site.root.path().join("task/src/units/demo/tests.toml")).unwrap();
    let env = &row["asked"]["request"]["env"];
    let gate = json!({
        "env":{"id":"gate-demo","sender":"lander","v":1,"kind":"req.builder.gate",
            "host":row["host"],"time":env["time"],"until":env["until"],
            "reply":"_INBOX.lander.gate","about":env["about"]},
        "body":{"build":FIRST,"unit":"demo","tree":row["tree"],"base_sha":row["base_sha"],
            "stack":FIRST,"platform":row["platform"],"arch":row["arch"],"recipe_rev":row["recipe_rev"],
            "test_rev":crate::digest(&tests),"plan":[{"name":"tiers"}]}
    });
    let gate = Message::decode(
        gate.to_string().as_bytes(),
        hgl_ai_kit::Place::new("REQ", 2),
    )
    .unwrap();
    let answer = site.worker.request(site.h.clone(), &gate).await.unwrap();
    assert_eq!(answer.state, hgl_ai_kit::State::Accepted, "{answer:?}");
}

#[tokio::test(start_paused = true)]
async fn kept_compile_without_a_test_producer_records_an_invalid_request() {
    let site = compile_site(
        "demo",
        r#"
[[step]]
name = "build"
run = "cargo build --locked"
parser = "cargo"
"#,
        "test-programs",
    )
    .await;
    let row = kept_compile(&site, FIRST, "demo", |body| body["full"] = true.into()).await;
    assert_eq!(row["status"], "not-run", "{row}");
    assert_eq!(row["not_run_cause"], "invalid-request", "{row}");
    assert_eq!(
        row["reason"], "recipe: no test executable producer",
        "{row}"
    );
}

#[tokio::test(start_paused = true)]
async fn kept_compile_distinguishes_unreviewed_packers_from_checkout_errors() {
    let steps = r#"
[[step]]
name = "compile"
run = "sh pack.sh"
parser = "cargo"
"#;
    for readable in [false, true] {
        let site = compile_site("demo", steps, "compile").await;
        if readable {
            fs::write(site.root.path().join("task/src/units/demo/pack.sh"), "true").unwrap();
        }
        let row = kept_compile(&site, FIRST, "demo", |body| body["full"] = true.into()).await;
        assert_eq!(row["status"], "not-run", "{row}");
        if readable {
            assert_eq!(row["not_run_cause"], "invalid-request", "{row}");
            assert_eq!(
                row["reason"], "recipe: unreviewed compile script pack.sh of demo",
                "{row}"
            );
        } else {
            assert!(row["not_run_cause"].is_null(), "{row}");
        }
    }
}

#[tokio::test(start_paused = true)]
async fn kept_compile_runs_the_text_of_a_reviewed_packer() {
    let steps = "[[step]]\nname='compile'\nrun='sh pack.sh'\nparser='cargo'\n";
    let reviewed = include_str!("../../../../pack.sh");
    // The list pins each byte, also the last line end, and rejects non-UTF-8 blobs.
    for (bytes, expected_err) in [
        (reviewed.as_bytes(), None),
        (
            reviewed.trim_end().as_bytes(),
            Some("recipe: unreviewed compile script pack.sh of demo"),
        ),
        (
            &[0xff, b'\n'][..],
            Some("recipe: compile script pack.sh of demo is not UTF-8"),
        ),
    ] {
        let site = compile_site("demo", steps, "compile").await;
        fs::write(site.root.path().join("task/src/units/demo/pack.sh"), bytes).unwrap();
        let produce = site.script.run.lock().unwrap().clone().unwrap();
        let ran = Arc::new(Mutex::new(Vec::new()));
        let seen = ran.clone();
        site.run(move |ws, step, log, cancel| {
            if step.name == "compile" {
                seen.lock().unwrap().push(step.script.clone());
            }
            produce(ws, step, log, cancel)
        });
        let row = kept_compile(&site, FIRST, "demo", |body| body["full"] = true.into()).await;
        if let Some(reason) = expected_err {
            assert_eq!(row["not_run_cause"], "invalid-request", "{row}");
            assert_eq!(row["reason"], reason, "{row}");
            assert!(ran.lock().unwrap().is_empty());
        } else {
            assert_eq!(row["proof"], "compiled", "{row}");
            assert_eq!(*ran.lock().unwrap(), [reviewed.trim_end()]);
        }
    }
}

#[tokio::test(start_paused = true)]
async fn kept_compile_rejects_an_approved_omission_of_the_producer() {
    let steps = r#"
[[step]]
name = "compile"
run = "cargo test --no-run --message-format=json"
parser = "cargo"
package = "binary"
[[left_out]]
what = "package"
package = "binary"
by = "owner"
why = "unavailable"
on = "2026-12-01"
"#;
    let site = compile_site("demo", steps, "compile").await;
    let row = kept_compile(&site, FIRST, "demo", |body| body["full"] = true.into()).await;
    assert_eq!(row["status"], "not-run", "{row}");
    assert_eq!(row["not_run_cause"], "invalid-request", "{row}");
    assert_eq!(row["reason"], "recipe: compile step omitted", "{row}");
}

#[tokio::test(start_paused = true)]
async fn kept_full_gates_publish_main_only_build_skips() {
    let steps = r#"
[[step]]
name = "compile"
run = "cargo test --no-run --message-format=json"
parser = "cargo"
[[step]]
name = "main-packager"
on = ["main"]
run = "sh pack.sh"
"#;
    for unit in ["demo", crate::unit::REPOSITORY] {
        let site = compile_site(unit, steps, "compile").await;
        if unit == crate::unit::REPOSITORY {
            integration_marker(&site, unit);
        }
        let quick: Vec<_> = crate::lane::generated_checks("gate")
            .map(|name| format!("checks-{name}"))
            .collect();
        let row = kept_compile(&site, FIRST, unit, |body| {
            body["full"] = true.into();
            body["compile_only"]["quick_steps"] = json!(quick);
        })
        .await;
        assert_eq!(row["proof"], "compiled", "{row}");
        assert!(row["pack_bytes"].as_u64().unwrap() > 0);
        let event = site
            .memory
            .stored()
            .iter()
            .filter(|m| m.subject == BUILT)
            .map(|m| m.decode().unwrap())
            .find(|m| m.body["id"] == FIRST)
            .unwrap();
        assert_eq!(row["compile_only"]["quick_steps"], json!(quick));
        assert_eq!(event.body["steps"], row["steps"]);
        for rows in [&row["steps"], &row["gate_plan"]["build"]] {
            let rows = rows.as_array().unwrap();
            let skip = rows
                .iter()
                .find(|step| step["name"] == "main-packager")
                .unwrap();
            assert_eq!(skip["status"], "skipped");
            assert_eq!(skip["trigger_skip"], "main-only");
            assert!(skip["reason"].is_null());
            assert!(
                rows.iter()
                    .any(|step| step["name"] == "pack" && step["status"] == "pass")
            );
        }
    }
}

#[tokio::test(start_paused = true)]
async fn two_generations_share_compilation_and_neither_starts_tests() {
    let recipe = include_str!("../../../../../../recipe.toml");
    // Site supplies repo and unit.
    let steps = &recipe[recipe.find("[[step]]").unwrap()..];
    let site = compile_site(crate::unit::REPOSITORY, steps, "compile").await;
    for id in [FIRST, SECOND] {
        let row = kept_compile(&site, id, crate::unit::REPOSITORY, |_| {}).await;
        assert_eq!(row["proof"], "compiled", "{row}");
        assert_eq!(row["base_sha"], MAIN);
        assert_eq!(row["planned"], json!(["compile"]));
        assert!(row["pack_bytes"].as_u64().unwrap() > 0);
        assert_eq!(
            row["reused"]["from"].as_str(),
            (id == SECOND).then_some(FIRST)
        );
        let event = site
            .memory
            .stored()
            .iter()
            .filter(|m| m.subject == BUILT)
            .map(|m| m.decode().unwrap())
            .find(|m| m.body["id"] == id)
            .unwrap();
        assert_eq!(event.env.v, 3);
        assert_eq!(event.body["proof"], "compiled");
        assert_eq!(event.body["compile_only"], row["compile_only"]);
        for k in ["test", "test_plan", "tests", "verdict"] {
            assert!(row.get(k).is_none() && event.body.get(k).is_none(), "{k}");
        }
    }
}

/// hgl-ai#8424: a step of the recipe has the checks program without a built-in check.
#[tokio::test(start_paused = true)]
async fn a_quick_recipe_step_alone_has_the_checks_program() {
    use crate::driver::known::CHECKS_ENV;

    let recipe = include_str!("../../../../../../recipe.toml");
    let steps = &recipe[recipe.find("[[step]]").unwrap()..];
    let site = compile_site(crate::unit::REPOSITORY, steps, "compile").await;
    let compile = site.script.run.lock().unwrap().clone().unwrap();
    let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
    let saw = seen.clone();
    site.run(move |ws, step, log, cancel| {
        if step.name == "layers" {
            let program = step.env.iter().find(|(name, _)| name == CHECKS_ENV);
            let path = program.map(|(_, path)| path.clone());
            saw.lock().unwrap().push(path);
        }
        compile(ws, step, log, cancel)
    });
    let row = kept_compile(&site, FIRST, crate::unit::REPOSITORY, |body| {
        body["compile_only"]["quick_steps"] = json!(["layers"]);
    })
    .await;
    assert_eq!(row["proof"], "compiled", "{row}");
    assert_eq!(row["planned"], json!(["layers", "compile"]));
    let seen = seen.lock().unwrap();
    let [Some(checks)] = &seen[..] else {
        panic!("{seen:?}");
    };
    // The build's own copy of the installed one.
    assert!(checks.ends_with("/checks/hgl-ai-checks"), "{checks}");
}

#[tokio::test(start_paused = true)]
async fn kept_compile_uses_the_activated_roles_and_preserves_gate_selection() {
    use crate::unit::{HOME, REPOSITORY};

    let steps = r#"
[[step]]
name = "clippy"
compile = "check"
parser = "cargo"
paths = ["README.md"]
run = """
prepare-lint
lint
"""
[[step]]
name = "test-programs"
compile = "suites"
parser = "cargo"
needs = ["step:clippy"]
run = """
configure-tests
build-tests
"""
[[step]]
name = "sdk"
compile = "check"
needs = ["sdk:optional"]
on = ["nightly"]
run = "build-sdk"
[[step]]
name = "sanitizer"
on = ["nightly"]
run = "run-sanitizer"
[[step]]
name = "standalone-build"
compile = "build"
run = """
configure-library
build-library
"""
[[step]]
name = "other-platform"
compile = "build"
platforms = ["macos"]
run = "build-macos"
"#;
    for activated_roles in [false, true] {
        let activated = format!("repo='{HOME}'\nunit='{REPOSITORY}'\n{steps}");
        let candidate = if activated_roles {
            steps.replacen("compile = \"check\"", "compile = \"unknown\"", 1)
        } else {
            steps.to_owned()
        };
        let site = compile_site(REPOSITORY, &candidate, "test-programs").await;
        *site.script.main_recipe.lock().unwrap() = Some(if activated_roles {
            activated
        } else {
            activated.replacen("compile = \"check\"\n", "", 1)
        });
        let quick: Vec<_> = crate::lane::generated_checks("gate")
            .map(|name| format!("checks-{name}"))
            .collect();
        let row = kept_compile(&site, FIRST, REPOSITORY, |body| {
            body["full"] = true.into();
            body["compile_only"]["quick_steps"] = json!(quick);
        })
        .await;
        if !activated_roles {
            assert_eq!(row["not_run_cause"], "invalid-request", "{row}");
            assert!(
                row["reason"].as_str().is_some_and(|reason| reason
                    .contains("unknown compile step clippy: recipe step lacks compile")),
                "{row}"
            );
            continue;
        }
        assert_eq!(row["proof"], "compiled", "{row}");
        assert!(row["pack_bytes"].as_u64().unwrap() > 0);
        let ran = |name: &str| {
            row["steps"]
                .as_array()
                .unwrap()
                .iter()
                .any(|step| step["name"] == name && step["status"] == "pass")
        };
        assert!(ran("standalone-build"), "{row}");
        for name in ["sdk", "sanitizer", "other-platform"] {
            assert!(!ran(name), "{row}");
        }
        let build = row["gate_plan"]["build"].as_array().unwrap();
        let proof = |name: &str| build.iter().find(|step| step["name"] == name).unwrap();
        assert_eq!(proof("clippy")["selection"], "full");
        assert_eq!(proof("test-programs")["status"], "pass");
        for name in ["sdk", "sanitizer"] {
            assert_eq!(proof(name)["status"], "skipped");
            assert_eq!(proof(name)["trigger_skip"], "trigger-mismatch");
        }
        assert!(!build.iter().any(|step| step["name"] == "other-platform"));
        assert_eq!(row["gate_plan"]["tests"], json!([{"name":"tiers"}]));
    }
}

#[tokio::test(start_paused = true)]
async fn a_plain_repository_gate_reuses_only_work_on_its_base() {
    use crate::unit::REPOSITORY;

    const RESTAGED: &str = "ffffffffffffffffffffffffffffffffffffffff";
    let site = Site::with_unit(
        REPOSITORY,
        "[[step]]\nname='build'\nrun='true'\non=['nightly','pull-request']\n",
        None,
        |_| {},
    )
    .await;
    fs::write(
        site.root.path().join("task/src/tests.toml"),
        "repo='hgl-ai'\n[[step]]\nname='test'\nrun='true'\non=['nightly','pull-request']\n",
    )
    .unwrap();

    for (id, base, reused) in [
        (FIRST, MAIN, None),
        (SECOND, RESTAGED, None),
        (THIRD, RESTAGED, Some(SECOND)),
    ] {
        *site.script.main.lock().unwrap() = Some(base);
        site.worker
            .submit(site.h.clone(), gate_at(&site, id, REPOSITORY, base))
            .await
            .unwrap();
        let row = site.ended(id).await;
        assert_eq!(row["status"], "pass", "{row}");
        assert_eq!(row["reused"]["from"].as_str(), reused, "{row}");
        assert_eq!(row["base_sha"], base, "{row}");
        assert_eq!(row["compared"], base, "{row}");
        assert_eq!(row["test_plan"], json!([{"name":"test"}]));
        assert!(row["tree"].is_string(), "{row}");
        let first = site.saved(FIRST).await;
        assert_eq!(row["tree"], first["tree"]);
        assert_eq!(row["head"], first["head"]);
        let producer = site.saved(reused.unwrap_or(id)).await;
        assert_eq!(producer["tree"], row["tree"]);
        assert_eq!(producer["base_sha"], base);
        assert_eq!(producer["compared"], base);
        site.worker.drained().await;
    }
}

#[tokio::test(start_paused = true)]
async fn a_ready_omission_in_either_file_cannot_answer_a_gate_on_the_same_tree() {
    use crate::unit::REPOSITORY;

    for build_only in [false, true] {
        let file = |name: &str, train: bool| {
            let mut text = format!("[[step]]\nname='{name}'\nrun='true'\non=['pull-request']\n");
            if train {
                text.push_str("[[step]]\nname='slow'\nrun='true'\non=['train']\n");
            }
            text
        };
        let site = Site::with_unit(REPOSITORY, &file("build", build_only), None, |_| {}).await;
        fs::write(
            site.root.path().join("task/src/tests.toml"),
            format!("repo='hgl-ai'\n{}", file("test", !build_only)),
        )
        .unwrap();

        let mut ask = site.ask(FIRST)["asked"].take();
        ask["request"]["body"]["unit"] = REPOSITORY.into();
        let row = site.worker.initial(site.h.as_ref(), FIRST, ask);
        site.worker.submit(site.h.clone(), row).await.unwrap();
        let ready = site.ended(FIRST).await;
        site.worker.drained().await;
        assert_eq!(ready["status"], "pass", "{ready}");
        assert!(ready["ready_key"].is_null());
        let rows = if build_only { "steps" } else { "test_plan" };
        let slow = |record: &Value| {
            record[rows]
                .as_array()
                .unwrap()
                .iter()
                .find(|row| row["name"] == "slow")
                .unwrap()
                .clone()
        };
        let skipped = slow(&ready);
        assert_eq!(skipped["trigger_skip"], "trigger-mismatch");
        assert_eq!(skipped["left_for"], "train");
        if build_only {
            assert_eq!(skipped["status"], "skipped");
        }

        submit(&site, SECOND, REPOSITORY).await;
        let gate = site.ended(SECOND).await;
        site.worker.drained().await;
        assert_eq!(gate["status"], "pass", "{gate}");
        assert_eq!(gate["tree"], ready["tree"]);
        assert_ne!(gate["work_key"], ready["work_key"]);
        assert!(gate["reused"].is_null(), "{gate}");
        let ran = slow(&gate);
        assert!(ran["left_for"].is_null() && ran["trigger_skip"].is_null());
        if build_only {
            assert_eq!(ran["status"], "pass");
        } else {
            assert_eq!(ran, json!({"name":"slow"}));
        }
    }
}

async fn kit() -> Site {
    let site = Site::with("[[step]]\nname='lint'\nrun='true'\n", |r| r.concurrency = 3).await;
    site.script
        .kit
        .store(true, std::sync::atomic::Ordering::Relaxed);
    let second = site.root.path().join("task/src/units/second");
    fs::create_dir_all(&second).unwrap();
    fs::write(second.join("tests.toml"), "").unwrap();
    site
}

async fn train() -> Site {
    let site = kit().await;
    site.script
        .kit
        .store(false, std::sync::atomic::Ordering::Relaxed);
    *site.script.train.lock().unwrap() = Train::Two;
    site
}

#[tokio::test(start_paused = true)]
async fn two_units_of_the_same_train_build_at_the_tip() {
    share_checkout(train().await).await;
}

#[tokio::test(start_paused = true)]
async fn a_train_refuses_an_unrelated_unit() {
    let site = train().await;
    submit(&site, FIRST, "other").await;
    let row = site.ended(FIRST).await;
    assert_eq!(row["status"], "not-run", "{row}");
    assert_eq!(row["not_run_cause"], "invalid-request", "{row}");
    site.worker.drained().await;
}

#[tokio::test(start_paused = true)]
async fn an_ordinary_ready_pass_still_answers_the_gate_before_checkout() {
    let site = Site::new("[[step]]\nname='lint'\nrun='true'\n").await;
    site.submit(FIRST).await;
    let ready = site.ended(FIRST).await;
    site.worker.drained().await;
    assert!(ready["ready_key"].is_string(), "{ready}");
    submit(&site, SECOND, "demo").await;
    let gate = site.ended(SECOND).await;
    site.worker.drained().await;
    assert_eq!(gate["reused"]["from"], FIRST, "{gate}");
    assert_eq!(site.script.tree.lock().unwrap().makes.len(), 1);
}

#[tokio::test(start_paused = true)]
async fn a_saved_ready_pass_at_a_batch_tip_answers_neither_gate_route() {
    let site = train().await;
    *site.script.train.lock().unwrap() = Train::Single;
    site.submit(FIRST).await;
    let ready = site.ended(FIRST).await;
    site.worker.drained().await;
    assert_eq!(ready["status"], "pass", "{ready}");
    assert!(ready["ready_key"].is_null(), "{ready}");
    for (id, pr, expected) in [(SECOND, 13, "not-run"), (THIRD, 12, "pass")] {
        let mut asked = gate(&site, id, "demo")["asked"].take();
        asked["request"]["body"]["issue"] = json!(pr);
        asked["request"]["env"]["about"]["issue"] = json!(pr);
        site.script.tree.lock().unwrap().checkout["key"] = format!("host-a=hgl-ai={pr}").into();
        let row = site.worker.initial(site.h.as_ref(), id, asked);
        site.worker.submit(site.h.clone(), row).await.unwrap();
        let gate = site.ended(id).await;
        site.worker.drained().await;
        assert_eq!(gate["status"], expected, "{gate}");
        assert!(gate["reused"].is_null(), "{gate}");
        if pr == 12 {
            assert_ne!(gate["work_key"], ready["work_key"]);
        } else {
            assert_eq!(gate["not_run_cause"], "invalid-request", "{gate}");
        }
    }
}

#[tokio::test(start_paused = true)]
async fn an_incorrect_earlier_merge_refuses_even_the_last_target() {
    let site = train().await;
    *site.script.train.lock().unwrap() = Train::WrongFirstTree;
    submit(&site, FIRST, "second").await;
    let row = site.ended(FIRST).await;
    assert_eq!(row["not_run_cause"], "invalid-request", "{row}");
    site.worker.drained().await;
}

#[tokio::test(start_paused = true)]
async fn a_later_revert_keeps_the_earlier_target_even_when_only_second_remains() {
    let site = train().await;
    *site.script.train.lock().unwrap() = Train::Revert;
    submit(&site, FIRST, "demo").await;
    let row = site.ended(FIRST).await;
    assert_eq!(row["status"], "pass", "{row}");
    site.worker.drained().await;
}

#[tokio::test(start_paused = true)]
async fn a_second_train_tip_with_the_same_tree_cannot_take_the_first_pass() {
    let site = train().await;
    submit(&site, FIRST, "demo").await;
    let first = site.ended(FIRST).await;
    site.worker.drained().await;
    assert_eq!(first["status"], "pass", "{first}");
    *site.script.train.lock().unwrap() = Train::Restaged;
    let mut asked = gate(&site, SECOND, "demo")["asked"].take();
    asked["request"]["body"]["head"] = RESTAGED_TIP.into();
    let row = site.worker.initial(site.h.as_ref(), SECOND, asked);
    site.worker.submit(site.h.clone(), row).await.unwrap();
    let second = site.ended(SECOND).await;
    site.worker.drained().await;
    assert_eq!(second["status"], "pass", "{second}");
    assert_eq!(first["tree"], second["tree"]);
    assert_ne!(first["work_key"], second["work_key"]);
    assert!(second["reused"].is_null(), "{second}");
}

#[tokio::test(start_paused = true)]
async fn kit_units_read_one_checkout_and_the_last_returns_it() {
    share_checkout(kit().await).await;
}

/// hgl-ai#8279: a seed changes the times of sources that a reader could compile by then.
#[tokio::test(start_paused = true)]
async fn a_checkout_is_lent_only_after_its_rust_seed() {
    let site = kit().await;
    let (started, finish) = site.hold_step();
    let go = site
        .hold_phase(&site.script.seeding, FIRST, submit(&site, FIRST, "demo"))
        .await;
    assert!(!site.worker.lane.lends());
    go.send(()).unwrap();
    tokio::select! {
        result = started => result.unwrap(),
        row = site.ended(FIRST) => panic!("first never ran: {row}"),
    }
    assert!(site.worker.lane.lends());
    finish.send(()).unwrap();
    assert_eq!(site.ended(FIRST).await["status"], "pass");
}

async fn share_checkout(site: Site) {
    let (started, mut steps) = tokio::sync::mpsc::unbounded_channel();
    site.run(move |ws, _, _, _| {
        let (go, resume) = oneshot::channel();
        started.send((ws.clone(), go)).unwrap();
        let _ = futures::executor::block_on(resume);
        Script::pass()
    });
    let go = site
        .hold_phase(&site.script.make, FIRST, submit(&site, FIRST, "demo"))
        .await;
    submit(&site, SECOND, "second").await;
    waits_for_owner(&site, SECOND).await;
    assert_eq!(site.worker.slots.available_permits(), 2);
    go.send(()).unwrap();
    let mut running = BTreeMap::new();
    for _ in 0..2 {
        tokio::select! {
            Some((ws, resume)) = steps.recv() => {
                running.insert(ws.tmp.split('/').next_back().unwrap().to_owned(), (ws, resume));
            }
            row = site.ended(FIRST) => panic!("first ended before overlap: {row}"),
            row = site.ended(SECOND) => panic!("second ended before overlap: {row}"),
        }
    }
    let (one, finish_one) = running.remove(FIRST).unwrap();
    let (two, finish_two) = running.remove(SECOND).unwrap();
    assert_eq!(one.src, two.src);
    assert_ne!(one.tmp, two.tmp);
    assert!(!Path::new(&two.build).starts_with(&one.build));
    assert_eq!(site.worker.slots.available_permits(), 1);

    // Neither another merge nor a later life may borrow this checkout.
    for change in ["head", "base", "life", "tree"] {
        let mut r = gate(&site, THIRD, "demo");
        match change {
            "life" => r["asked"]["request"]["body"]["life"] = 2.into(),
            "tree" => r["asked"]["request"]["body"]["tree"] = "other".into(),
            _ => r[change] = "ffffffffffffffffffffffffffffffffffffffff".into(),
        }
        let end = Cancel::default();
        let both = site.worker.slots.for_build(&r, &end);
        assert!(both.now_or_never().is_none(), "{change}");
    }
    finish_one.send(()).unwrap();
    let done = site.ended(FIRST).await;
    assert_eq!(done["status"], "pass", "{done}");
    assert_eq!(done["unit"], "demo");
    assert_eq!(done["head"], HEAD);
    assert_eq!(done["base_sha"], MAIN);
    assert_eq!(done["taking_tree"], true);
    assert!(
        !site
            .worker
            .free_owned(site.h.as_ref(), FIRST)
            .await
            .unwrap()
    );
    assert!(site.script.tree.lock().unwrap().events.is_empty());
    site.worker.quiesce();
    finish_two.send(()).unwrap();
    let done = site.ended(SECOND).await;
    assert_eq!(done["status"], "pass", "{done}");
    assert_eq!(done["unit"], "second");
    assert_eq!(done["head"], HEAD);
    assert_eq!(done["base_sha"], MAIN);
    site.worker.drained().await;
    assert!(site.worker.reserved.lock().unwrap().is_empty());
    assert_retired(&site).await;
    let events = &site.script.tree.lock().unwrap().events;
    assert_eq!(events.len(), 1);
    assert_eq!(events[0]["user"]["build"], FIRST);
    assert_eq!(site.worker.slots.available_permits(), 3);
}

async fn assert_retired(site: &Site) {
    let worker = &site.worker;
    assert!(site.saved(FIRST).await["taking_tree"].is_null());
    assert!(!worker.kept.has(FIRST));
    assert!(!worker.lane.holds(FIRST));
    assert!(worker.lane.returned_owner(FIRST).is_none());
    assert!(!worker.lane.cfg.root.join("live").join(FIRST).exists());
}

async fn granted(site: &Site) -> hgl_ai_kit::hub::memory::Gate {
    site.h
        .doc_create(&key(SECOND), gate(site, SECOND, "second"))
        .await
        .unwrap();
    let claiming = site.memory.gate(&format!("wrote:{}", key(SECOND)));
    site.worker.dispatch(site.h.clone(), SECOND.into());
    claiming.reached().await;
    assert_eq!(site.saved(SECOND).await["status"], "running");
    claiming
}

async fn first_running(site: &Site) -> oneshot::Sender<()> {
    let (started, finish) = site.hold_step();
    submit(site, FIRST, "demo").await;
    tokio::select! {
        result = started => result.unwrap(),
        row = site.ended(FIRST) => panic!("first never ran: {row}"),
    }
    finish
}

#[tokio::test(start_paused = true)]
async fn the_last_release_can_win_the_race_with_an_incoming_reader() {
    let site = kit().await;
    let finish = first_running(&site).await;
    let claiming = granted(&site).await;
    finish.send(()).unwrap();
    assert_eq!(site.ended(FIRST).await["status"], "pass");
    site.script.freed.notified().await;
    claiming.open();
    let row = site.ended(SECOND).await;
    assert_eq!(row["status"], "pass", "{row}");
    site.worker.drained().await;
    let users: Vec<_> = site
        .script
        .tree
        .lock()
        .unwrap()
        .events
        .iter()
        .map(|e| e["user"]["build"].as_str().unwrap().to_owned())
        .collect();
    assert_eq!(users, [FIRST, SECOND]);
}

#[tokio::test(start_paused = true)]
async fn an_expired_owner_cannot_return_the_checkout_under_a_reader() {
    let site = kit().await;
    let _held = first_running(&site).await;
    site.clock.advance(chrono::Duration::minutes(5));
    let go = site
        .hold_phase(&site.script.pack, SECOND, submit(&site, SECOND, "second"))
        .await;
    site.clock.advance(chrono::Duration::minutes(10));
    let row = site.ended(FIRST).await;
    assert_eq!(row["status"], "not-run", "{row}");
    site.worker.slots.writer_done(FIRST).await;
    assert!(
        !site
            .worker
            .free_owned(site.h.as_ref(), FIRST)
            .await
            .unwrap()
    );
    assert_eq!(site.script.tree.lock().unwrap().events, [json!("exited")]);
    drop(go);
    let row = site.ended(SECOND).await;
    assert_eq!(row["status"], "pass", "{row}");
    site.worker.drained().await;
    assert_retired(&site).await;
    let events = &site.script.tree.lock().unwrap().events;
    assert_eq!(events.len(), 2, "{events:?}");
    assert_eq!(events[1]["user"]["build"], FIRST);
}

async fn waits_for_owner(site: &Site, id: &str) {
    let rows = site.h.doc_watch(&key(id)).await.unwrap();
    let row = rows
        .filter(|row| {
            let r = &row.as_ref().unwrap().value;
            std::future::ready(!pending(r) || r["reason"].is_string())
        })
        .next()
        .await
        .unwrap()
        .unwrap()
        .value;
    assert_eq!(row["status"], "queued", "{row}");
    assert!(
        field(&row, "reason")
            .unwrap()
            .starts_with(&format!("waits for the checkout of {FIRST} (queue order: ")),
        "{row}"
    );
    assert!(!site.root.path().join("task/tmp").join(id).exists());
}

#[tokio::test(start_paused = true)]
async fn a_granted_reader_must_settle_before_touching_the_checkout() {
    let site = kit().await;
    let finish = first_running(&site).await;
    let claiming = granted(&site).await;
    // No release has run. Even an outstanding grant must check for a lost writer.
    site.script
        .kept
        .store(true, std::sync::atomic::Ordering::Relaxed);
    claiming.open();
    waits_for_owner(&site, SECOND).await;
    assert_eq!(site.worker.slots.available_permits(), 2);
    site.script
        .kept
        .store(false, std::sync::atomic::Ordering::Relaxed);
    finish.send(()).unwrap();
    assert_eq!(site.ended(FIRST).await["status"], "pass");
    assert_eq!(site.ended(SECOND).await["status"], "pass");
    site.worker.drained().await;
}

#[tokio::test(start_paused = true)]
async fn a_failed_settle_withdraws_the_offer_until_the_checkout_is_released() {
    let site = kit().await;
    let finish = first_running(&site).await;
    site.script
        .kept
        .store(true, std::sync::atomic::Ordering::Relaxed);
    finish.send(()).unwrap();
    let ended = site.ended(FIRST).await;
    assert_eq!(ended["taking_tree"], true, "{ended}");
    site.worker.drained().await;
    let late = gate(&site, SECOND, "second");
    let slots = &site.worker.slots;
    assert!(
        slots
            .for_build(&late, &Cancel::default())
            .now_or_never()
            .is_none()
    );
    site.worker.submit(site.h.clone(), late).await.unwrap();
    waits_for_owner(&site, SECOND).await;
    assert_eq!(slots.available_permits(), 3);
    assert!(site.script.tree.lock().unwrap().events.is_empty());
    site.script
        .kept
        .store(false, std::sync::atomic::Ordering::Relaxed);
    site.worker.free_kept(site.h.as_ref(), None).await;
    assert!(site.saved(FIRST).await["taking_tree"].is_null());
    assert_eq!(site.ended(SECOND).await["status"], "pass");
    site.worker.drained().await;
    assert!(site.worker.reserved.lock().unwrap().is_empty());
}

#[tokio::test(start_paused = true)]
async fn a_grant_cannot_survive_the_owners_failed_settle() {
    let site = kit().await;
    let finish = first_running(&site).await;
    let claiming = granted(&site).await;
    site.script
        .kept
        .store(true, std::sync::atomic::Ordering::Relaxed);
    finish.send(()).unwrap();
    assert_eq!(site.ended(FIRST).await["taking_tree"], true);
    claiming.open();
    waits_for_owner(&site, SECOND).await;
    assert!(site.script.tree.lock().unwrap().events.is_empty());
    site.script
        .kept
        .store(false, std::sync::atomic::Ordering::Relaxed);
    site.worker.free_kept(site.h.as_ref(), None).await;
    assert_eq!(site.ended(SECOND).await["status"], "pass");
    site.worker.drained().await;
}

async fn prepare_pair(site: &Site) {
    let worker = &site.worker;
    let slots = &worker.slots;
    let cancel = Cancel::default();
    for (id, unit, reader) in [(FIRST, "demo", false), (SECOND, "second", true)] {
        let r = gate(site, id, unit);
        let (tree, _slot) = slots.for_build(&r, &cancel).await.unwrap();
        assert_eq!(tree.as_ref().unwrap().reader(), reader);
        worker.reserve_checkout(id, tree);
        let job = worker
            .prepare(site.h.as_ref(), &r, &[], &cancel)
            .await
            .unwrap();
        slots.share(&r, worker.lane.share_gate(&r, &job).unwrap());
    }
}

async fn lender(site: &Site, status: &str) -> Value {
    prepare_pair(site).await;
    let mut row = gate(site, FIRST, "demo");
    row["status"] = status.into();
    row["taking_tree"] = true.into();
    site.h.doc_create(&key(FIRST), row.clone()).await.unwrap();
    assert!(site.worker.live.take(FIRST).unwrap());
    row
}

fn active<'a>(worker: &'a Worker, id: &'a str) -> deadline::Active<'a> {
    worker
        .active
        .lock()
        .unwrap()
        .insert(id.into(), Cancel::default());
    deadline::Active(worker, id)
}

#[tokio::test(start_paused = true)]
async fn the_last_reader_drains_only_after_the_lenders_recovery_writer() {
    drain_with_recovery_writer(false).await;
}

#[tokio::test(start_paused = true)]
async fn the_last_reader_waits_for_recovery_while_the_lender_publishes() {
    drain_with_recovery_writer(true).await;
}

async fn kept_lender(site: &Site) -> Value {
    let row = lender(site, "pass").await;
    let worker = &site.worker;
    let lent = worker.lane.release(PLACE, FIRST).unwrap();
    assert_eq!(lent, Outcome::Lent);
    worker.returned(FIRST, lent);
    worker.keep(site.h.as_ref(), &row).await;
    row
}

async fn drain_with_recovery_writer(publishing: bool) {
    let site = kit().await;
    let worker = &site.worker;
    let owner = publishing.then(|| active(worker, FIRST));
    let reader = active(worker, SECOND);
    kept_lender(&site).await;

    // A sweep lost its waiter. Only its blocking writer remains.
    let writer = worker.slots.releasing(FIRST).await.unwrap();
    let recovery = worker.live.recovery(FIRST).unwrap();
    let freed = worker.lane.release(PLACE, SECOND).unwrap();
    assert!(worker.returned(SECOND, freed));
    worker.quiesce();
    let mut finish = std::pin::pin!(async {
        worker.retire_lender(site.h.as_ref(), SECOND).await;
        drop(reader);
    });
    let first_poll = finish.as_mut().now_or_never();
    // Successful publication drops Active without scheduling release_after_stop.
    drop(owner);
    assert!(worker.kept.has(FIRST));
    assert!(worker.drained().now_or_never().is_none());
    assert!(first_poll.is_none());
    drop(recovery);
    drop(writer);
    finish.await;
    worker.drained().await;
    assert_retired(&site).await;
}

#[tokio::test(start_paused = true)]
async fn a_sweep_cannot_start_a_late_writer_for_a_retired_lender() {
    const EARLIER: &str = "20261218-163500-4c2a18";
    let site = kit().await;
    let worker = &site.worker;
    let owner = active(worker, FIRST);
    let reader = active(worker, SECOND);
    let mut row = kept_lender(&site).await;
    let place = owner::place(&row);
    row["id"] = EARLIER.into();
    site.h.doc_create(&key(EARLIER), row.clone()).await.unwrap();
    worker.kept.add(&row);

    // The sweep has selected both builds but is still clearing the first.
    let clearing = site.memory.gate(&format!("wrote:{}", key(EARLIER)));
    let mut sweep = Box::pin(worker.free_kept(site.h.as_ref(), Some(&place)));
    tokio::select! {
        () = clearing.reached() => {}
        () = &mut sweep => panic!("sweep missed the earlier build"),
    }
    worker.quiesce();
    assert!(worker.free_owned(site.h.as_ref(), SECOND).await.unwrap());
    drop(reader);
    assert!(!worker.kept.has(FIRST));
    assert!(worker.lane.cfg.root.join("live").join(FIRST).exists());

    // Resume the stale snapshot, then finish publication and cancel the waiter.
    let changes = worker.slots.changes();
    clearing.open();
    let _ = sweep.as_mut().now_or_never();
    drop(owner);
    worker.drained().await;
    drop(sweep);
    worker.slots.writer_done(FIRST).await;
    assert!(!worker.kept.has(EARLIER));
    assert_retired(&site).await;
    assert!(!changes.has_changed().unwrap(), "admitted a stale writer");
}

async fn stop_lender(site: &Site, writer_exited: bool) {
    let row = lender(site, "running").await;
    let worker = &site.worker;
    let owner = active(worker, FIRST);
    let mut writer = Some(worker.writing(&row).unwrap());
    // The build limit drops the waiter before it observes Lent.
    assert_eq!(worker.lane.release(PLACE, FIRST).unwrap(), Outcome::Lent);
    assert!(worker.free_owned(site.h.as_ref(), SECOND).await.unwrap());
    if writer_exited {
        drop(writer.take());
    }
    let d = get(site.h.as_ref(), FIRST).await.unwrap();
    worker
        .finish(site.h.as_ref(), d, Some("build limit"))
        .await
        .unwrap();
    assert_eq!(worker.kept.has(FIRST), !writer_exited);
    worker.release_after_stop(site.h.clone(), FIRST.into());
    let mut others = crate::live::Live::new(&worker.lane.cfg.root)
        .others()
        .unwrap();
    let held = others.builds.pop().unwrap();
    assert_eq!(held.build, FIRST);
    drop(owner);
    drop(writer);
    assert!(held.released().await.unwrap().is_none());
    assert!(worker.reserved.lock().unwrap().is_empty());
    assert_retired(site).await;
}

#[tokio::test(start_paused = true)]
async fn a_stopped_lender_keeps_its_retry_until_the_free_writer_exits() {
    stop_lender(&kit().await, false).await;
}

#[tokio::test(start_paused = true)]
async fn a_stopped_lender_retires_its_reservation_if_the_writer_already_exited() {
    stop_lender(&kit().await, true).await;
}

#[tokio::test(start_paused = true)]
async fn the_last_reader_can_finish_before_the_owner_resumes() {
    let site = kit().await;
    lender(&site, "running").await;
    let worker = &site.worker;
    let mut d = get(site.h.as_ref(), FIRST).await.unwrap();
    let active = active(worker, FIRST);
    let released = worker.lane.release(PLACE, FIRST).unwrap();
    assert_eq!(released, Outcome::Lent);
    assert!(worker.free_owned(site.h.as_ref(), SECOND).await.unwrap());
    assert_eq!(
        site.script.tree.lock().unwrap().events[0]["user"]["build"],
        FIRST
    );
    assert!(!worker.returned(FIRST, released));
    assert!(worker.reserved.lock().unwrap().is_empty());
    // The reader must not race the pending owner's final revision.
    assert_eq!(site.saved(FIRST).await["taking_tree"], true);
    d.value["status"] = "pass".into();
    worker.finish(site.h.as_ref(), d, None).await.unwrap();
    assert!(worker.lane.cfg.root.join("live").join(FIRST).exists());
    drop(active);
    assert_retired(&site).await;
}

#[tokio::test(start_paused = true)]
async fn restart_reclaims_only_the_settled_readers_private_output() {
    let site = kit().await;
    prepare_pair(&site).await;
    site.list_build();
    let scratch = site.root.path().join("task/tmp");
    let output = scratch.join(SECOND).join("build/target");
    fs::write(&output, "private").unwrap();
    let cfg = site.worker.lane.cfg.clone();
    drop(site.worker);
    let next = Worker::new(Lane::new(cfg).await.unwrap());
    site.script
        .kept
        .store(true, std::sync::atomic::Ordering::Relaxed);
    assert!(!next.free_owned(site.h.as_ref(), SECOND).await.unwrap());
    assert!(output.exists());
    site.script
        .kept
        .store(false, std::sync::atomic::Ordering::Relaxed);
    assert!(!next.free_owned(site.h.as_ref(), FIRST).await.unwrap());
    assert!(site.script.tree.lock().unwrap().events.is_empty());
    assert!(next.free_owned(site.h.as_ref(), SECOND).await.unwrap());
    assert!(!scratch.join(SECOND).exists());
    assert!(scratch.join(FIRST).exists());
    assert!(site.script.tree.lock().unwrap().events.is_empty());
    assert!(next.free_owned(site.h.as_ref(), SECOND).await.unwrap());
    assert!(next.free_owned(site.h.as_ref(), FIRST).await.unwrap());
    assert_eq!(site.script.tree.lock().unwrap().events.len(), 1);
}

async fn restart_owner_first(owner_status: &str, reader_status: &str) {
    let mut site = kit().await;
    prepare_pair(&site).await;
    site.list_build();
    for (id, unit, status) in [
        (FIRST, "demo", owner_status),
        (SECOND, "second", reader_status),
    ] {
        let mut r = gate(&site, id, unit);
        r["status"] = status.into();
        r["taking_tree"] = true.into();
        site.h.doc_create(&key(id), r).await.unwrap();
    }
    let scratch = site.root.path().join("task/tmp").join(SECOND);
    let marker = site.worker.lane.cfg.root.join("gate-readers").join(SECOND);
    assert!(scratch.join("build").is_dir() && marker.exists());
    let (sent, seen) = oneshot::channel();
    let script = Arc::downgrade(&site.script);
    *site.script.free.lock().unwrap() = Some(Box::new(move || {
        sent.send((scratch.exists(), marker.exists())).unwrap();
        script.upgrade().unwrap().tree.lock().unwrap().list = Some(json!([]));
    }));
    site.worker = Worker::new(Lane::new(site.worker.lane.cfg.clone()).await.unwrap());
    let owner = site.worker.start(site.h.clone()).await.unwrap();
    site.worker.slots.first_look().await;
    owner.abort();
    assert_eq!(seen.now_or_never(), Some(Ok((false, false))));
    assert_eq!(site.script.tree.lock().unwrap().events.len(), 1);
    assert_retired(&site).await;
    assert!(site.saved(SECOND).await["taking_tree"].is_null());
}

#[tokio::test(start_paused = true)]
async fn listed_owner_stays_until_the_reader_recovers() {
    restart_owner_first("pass", "running").await;
}

#[tokio::test(start_paused = true)]
async fn reconciling_owner_stays_until_the_reader_recovers() {
    restart_owner_first("running", "running").await;
}

#[tokio::test(start_paused = true)]
async fn kept_owner_stays_until_the_reader_recovers() {
    restart_owner_first("pass", "pass").await;
}

#[tokio::test(start_paused = true)]
async fn a_fenced_lender_leaves_without_waiting_for_a_writer() {
    let site = kit().await;
    prepare_pair(&site).await;
    let worker = &site.worker;
    assert!(worker.live.take(FIRST).unwrap());
    worker.fenced.cancel();
    let mut wake = site.h.doc_watch(&owner::late_doc("host-a")).await.unwrap();
    tokio::select! {
        () = worker.leave(site.h.as_ref(), FIRST) => {}
        _ = wake.next() => panic!("lent checkout treated as an unproven writer"),
    }
    assert!(worker.lane.holds(FIRST));
    assert!(site.script.tree.lock().unwrap().events.is_empty());
    worker.quiesce();
    worker.leave(site.h.as_ref(), SECOND).await;
    assert!(!worker.lane.holds(FIRST));
    assert!(!worker.lane.cfg.root.join("live").join(FIRST).exists());
    assert_eq!(site.script.tree.lock().unwrap().events.len(), 1);
}

/// The review of #8382: the look for a Ready result asks the installed checks program for
/// its health. One that hangs is stopped with the build, and counts as its writer until then.
#[tokio::test(start_paused = true)]
async fn a_hanging_health_ends_with_the_gate_that_looks_for_a_ready_result() {
    let site = kit().await;
    let gate = gate(&site, FIRST, "demo");
    let look = site.worker.ready_gate(site.h.as_ref(), &gate);
    stops_as_a_writer(&site, &site.script.health, look).await;
}

/// hgl-ai#8601: digest, health and execution come from one snapshot of the installed checks
/// program. Neither an update and rollback around health nor a missing source that reappears
/// during health can mix executables or hand a missing copy to a build.
#[tokio::test(start_paused = true)]
async fn an_update_of_the_installed_checks_does_not_reach_a_prepared_build() {
    use crate::driver::known::CHECKS_ENV;
    use crate::lane::scripted::HEAD;
    use crate::unit::HOME;
    let site = kit().await;
    let lane = &site.worker.lane;
    let installed = lane.cfg.checks.clone();
    let gate = gate(&site, FIRST, "demo");
    let prepare = || lane.prepare(&gate, &[], &Cancel::default());
    let outdated = json!({"version": "1 (111111111111)"}).to_string();
    let current = json!({"version": format!("1 ({HEAD:.12})")}).to_string();

    // An update after preparation does not reach the prepared copy.
    fs::write(&installed, &outdated).unwrap();
    let job = prepare().unwrap();
    fs::write(&installed, &current).unwrap();
    let (_, path) = job.opts.env.iter().find(|(k, _)| k == CHECKS_ENV).unwrap();
    assert_eq!(fs::read_to_string(path).unwrap(), outdated);
    assert_eq!(
        job.opts.main.as_ref().unwrap().outdated.as_deref(),
        Some(HEAD)
    );
    assert!(lane.free(&job.tree_key, FIRST).unwrap());

    // Update to current during health and rollback to outdated: both selection and reuse keep
    // the snapshot's digest and outdated version, never treating outdated as current.
    fs::write(&installed, &outdated).unwrap();
    let swap = {
        let installed = installed.clone();
        let current = current.clone();
        move || fs::write(installed, current).unwrap()
    };
    *site.script.health.lock().unwrap() = Some(Box::new(swap));
    let job = prepare().unwrap();
    fs::write(&installed, &outdated).unwrap();
    let main = job.opts.main.as_ref().unwrap();
    assert_eq!(main.outdated.as_deref(), Some(HEAD), "{}", main.judge);
    assert!(main.judge.contains("1 (111111111111)"), "{}", main.judge);
    let (_, path) = job.opts.env.iter().find(|(k, _)| k == CHECKS_ENV).unwrap();
    assert_eq!(fs::read_to_string(path).unwrap(), outdated);
    assert!(lane.free(&job.tree_key, FIRST).unwrap());

    // Ready reuse inspects a snapshot too, so a swap during health still matches the snapshot.
    let swap = {
        let installed = installed.clone();
        let current = current.clone();
        move || fs::write(installed, current).unwrap()
    };
    *site.script.health.lock().unwrap() = Some(Box::new(swap));
    let seen = lane.installed_checks(HOME).unwrap().unwrap();
    fs::write(&installed, &outdated).unwrap();
    assert_eq!(seen, lane.installed_checks(HOME).unwrap().unwrap());

    // The next build after an update sees the current program.
    fs::write(&installed, &current).unwrap();
    let job = prepare().unwrap();
    let main = job.opts.main.as_ref().unwrap();
    assert_eq!(main.outdated, None, "{}", main.judge);
    let (_, path) = job.opts.env.iter().find(|(k, _)| k == CHECKS_ENV).unwrap();
    assert_eq!(fs::read_to_string(path).unwrap(), current);
    assert!(lane.free(&job.tree_key, FIRST).unwrap());

    // A missing source that would reappear during health fails preparation with a host error,
    // never leaving a nonexistent copy for checks change (WrongTarget).
    fs::remove_file(&installed).unwrap();
    let recover = {
        let installed = installed.clone();
        let current = current.clone();
        move || fs::write(installed, current).unwrap()
    };
    *site.script.health.lock().unwrap() = Some(Box::new(recover));
    let why = prepare().err().expect("missing installed checks");
    assert!(!why.is::<crate::lane::WrongTarget>(), "{why:#}");
    assert!(why.to_string().contains("cannot copy"), "{why:#}");
    assert!(lane.installed_checks(HOME).is_err());
    assert!(
        site.worker
            .ready_gate(site.h.as_ref(), &gate)
            .await
            .is_err()
    );

    // With a current landed artifact present and the installed file absent, both Ready and
    // gate prepare with the landed artifact (bypassing reuse instead of failing on copy).
    let landed = crate::lane::Landed {
        version: HEAD.into(),
        build: SECOND.into(),
    };
    let packed = lane
        .cfg
        .root
        .join("artifacts")
        .join(SECOND)
        .join("pack/bin/hgl-ai-checks");
    fs::create_dir_all(packed.parent().unwrap()).unwrap();
    fs::write(&packed, &current).unwrap();
    let mut artifact = record(SECOND, "pass");
    artifact["repo"] = HOME.into();
    artifact["unit"] = "checks".into();
    artifact["purpose"] = "artifact".into();
    artifact["host"] = lane.cfg.host.clone().into();
    artifact["platform"] = lane.exec.platform().as_str().into();
    artifact["arch"] = lane.arch.clone().into();
    artifact["version"] = HEAD.into();
    site.h.doc_create(&key(SECOND), artifact).await.unwrap();
    assert!(
        site.worker
            .ready_gate(site.h.as_ref(), &gate)
            .await
            .unwrap()
            .is_none()
    );
    site.script
        .kit
        .store(false, std::sync::atomic::Ordering::Relaxed);
    let mut ready = gate.clone();
    ready["purpose"] = "ready".into();
    ready["asked"]["request"]["body"]["purpose"] = "ready".into();
    for (req, expect_ready_key) in [(&ready, false), (&gate, false)] {
        let job = lane
            .prepare(req, std::slice::from_ref(&landed), &Cancel::default())
            .unwrap();
        let main = job.opts.main.as_ref().unwrap();
        assert_eq!(main.program.as_ref(), Some(&landed));
        assert_eq!(main.outdated, None);
        assert_eq!(job.ready_key.is_some(), expect_ready_key);
        let (_, path) = job.opts.env.iter().find(|(k, _)| k == CHECKS_ENV).unwrap();
        assert_eq!(fs::read_to_string(path).unwrap(), current);
        assert!(lane.free(&job.tree_key, FIRST).unwrap());
    }

    fs::write(&installed, &current).unwrap();
    let job = prepare().unwrap();
    assert!(lane.free(&job.tree_key, FIRST).unwrap());
}

/// hgl-ai#8061. It was 101 for each build with 12 members, and 297 with 40. Each member
/// changes attributes, by which the next one is merged.
#[tokio::test(start_paused = true)]
async fn the_processes_of_a_preparation_do_not_grow_with_the_group() {
    for members in [1, 12, 40] {
        let site = train().await;
        *site.script.train.lock().unwrap() = Train::Members(members);
        let mut counts = Vec::new();
        for (id, unit) in [(FIRST, "demo"), (SECOND, "demo"), (THIRD, "second")] {
            if members == 1 && unit == "second" {
                continue;
            }
            let mut r = gate(&site, id, unit);
            r["head"] = RESTAGED_TIP.into();
            r["asked"]["request"]["body"]["head"] = RESTAGED_TIP.into();
            site.script.asked.lock().unwrap().clear();
            let lane = &site.worker.lane;
            let job = lane.prepare(&r, &[], &Cancel::default()).unwrap();
            counts.push(site.script.asked.lock().unwrap().len());
            assert!(lane.free(&job.tree_key, id).unwrap());
        }
        // The first one proves the group. A unit's recipe is read from Git once.
        // Each asks twice for the versions of the checks program on main (hgl-ai#8350).
        let expected = [24, 18, 19];
        assert_eq!(counts, expected[..counts.len()], "{members} members");
    }
}

#[tokio::test(start_paused = true)]
async fn the_record_names_the_part_of_the_preparation() {
    let site = train().await;
    let mut updates = site.h.doc_watch(&key(FIRST)).await.unwrap();
    let go = site
        .hold_phase(&site.script.members, FIRST, submit(&site, FIRST, "demo"))
        .await;
    let mut phases = Vec::new();
    while phases
        .last()
        .is_none_or(|last| last != "prepare: 2 members of the group")
    {
        let row = updates.next().await.unwrap().unwrap().value;
        if let Some(phase) = row["phase"].as_str() {
            phases.push(phase.to_owned());
        }
    }
    assert_eq!(phases[0], "prepare: checkout");
    drop(go);
    assert_eq!(site.ended(FIRST).await["status"], "pass");
    site.worker.drained().await;
}

/// hgl-ai#8460: a library under `libs/<name>/` builds with `cwd` in `libs/<name>/` and packs
/// its compiled test programs and `libs/<name>/tests.toml`.
#[tokio::test(start_paused = true)]
async fn a_library_on_main_builds_and_packs_from_libs() {
    let steps = "[[step]]\nname='compile'\nrun='cargo test --locked --no-run --message-format=json'\nparser='cargo'\n";
    let site = Site::with_lib("recipe", steps, |_| {}).await;
    let tests_toml =
        "repo='hgl-ai'\nunit='recipe'\n[[step]]\nname='unit'\nrun='tests/hgl_ai_recipe'\n";
    fs::write(
        site.root.path().join("task/src/libs/recipe/tests.toml"),
        tests_toml,
    )
    .unwrap();
    site.run(|ws, step, log, _| {
        assert_eq!(step.name, "compile");
        assert_eq!(step.cwd, "libs/recipe/.");
        let file = Path::new(&ws.build).join("hgl_ai_recipe");
        fs::write(&file, "suite").unwrap();
        let artifact = json!({
            "reason": "compiler-artifact",
            "target": {"name": "hgl_ai_recipe", "kind": ["lib"]},
            "profile": {"test": true},
            "executable": file
        });
        fs::write(log, format!("{artifact}\n")).unwrap();
        Script::pass()
    });
    submit(&site, FIRST, "recipe").await;
    let row = site.ended(FIRST).await;
    site.worker.drained().await;
    assert_eq!(row["status"], "pass", "{row}");
    let pack = site
        .worker
        .lane
        .cfg
        .root
        .join("artifacts")
        .join(FIRST)
        .join("pack");
    assert_eq!(
        fs::read_to_string(pack.join("tests.toml")).unwrap(),
        tests_toml
    );
    assert!(pack.join("tests/hgl_ai_recipe").is_file());
}

/// hgl-ai#8460: a first library not on `main` yet is prepared from its reviewed plan with
/// `lib.toml`, and any mismatch in `libs/<name>/` is refused.
#[tokio::test(start_paused = true)]
async fn a_first_library_uses_its_reviewed_plan_with_lib_toml() {
    let steps = "[[step]]\nname='compile'\nrun='true'\n";
    let site = Site::with_lib("recipe", steps, |_| {}).await;
    let lib_toml = "name='recipe'\njob='reads recipes'\nplatforms=['linux-x86_64','linux-arm64','macos-arm64']\nusers=[]\n";
    let recipe_toml = format!("repo='hgl-ai'\nunit='recipe'\n{steps}");
    let tests_toml =
        "repo='hgl-ai'\nunit='recipe'\n[[step]]\nname='unit'\nrun='tests/hgl_ai_recipe'\n";
    let mut plan_files = BTreeMap::new();
    plan_files.insert("lib.toml".into(), lib_toml.into());
    plan_files.insert("recipe.toml".into(), recipe_toml.clone());
    plan_files.insert("tests.toml".into(), tests_toml.into());
    let mut head_files = plan_files.clone();
    head_files.insert("src/lib.rs".into(), "pub fn ok() {}\n".into());
    // Replace script flags on a fresh Site using the same helper setup.
    let mut cfg = site.worker.lane.cfg.clone();
    let script = Arc::new(Script {
        recipe: recipe_toml,
        unit: Some("recipe"),
        is_lib: true,
        not_on_main: true,
        plan_files: std::sync::Mutex::new(plan_files),
        head_files: std::sync::Mutex::new(head_files),
        ..Default::default()
    });
    *script.tree.lock().unwrap() = crate::lane::scripted::Tree {
        checkout: site.script.tree.lock().unwrap().checkout.clone(),
        list: Some(json!([])),
        ..Default::default()
    };
    cfg.script = Some(script.clone());
    let lane = crate::lane::Lane::new(cfg).await.unwrap();
    let record = gate(&site, FIRST, "recipe");
    let job = lane.prepare(&record, &[], &Cancel::default()).unwrap();
    assert!(job.reviewed.is_some());
    assert_eq!(job.dir, "libs/recipe");
    let compile = job
        .recipe
        .steps
        .iter()
        .find(|s| s.name == "compile")
        .unwrap();
    assert_eq!(compile.cwd, "libs/recipe/.");
    lane.free(&job.tree_key, FIRST).unwrap();

    // Altering libs/recipe/lib.toml in HEAD breaks the reviewed plan check.
    script.head_files.lock().unwrap().insert(
        "lib.toml".into(),
        "name='recipe'\nusers=['builder']\n".into(),
    );
    let why = lane
        .prepare(&record, &[], &Cancel::default())
        .err()
        .unwrap()
        .to_string();
    assert!(
        why.contains("libs/recipe/lib.toml is not the reviewed one"),
        "{why}"
    );
}

/// hgl-ai#8460: a change to `libs/<name>/` admits gate builds for direct library users and
/// transitive unit users listed in `lib.toml`, and refuses unrelated units.
#[tokio::test(start_paused = true)]
async fn a_library_change_gates_direct_and_transitive_users_and_refuses_others() {
    let steps = "[[step]]\nname='compile'\nrun='true'\n";
    let setup = |site: &Site| {
        *site.script.areas_override.lock().unwrap() = Some(vec!["libs/recipe".into()]);
        *site.script.diff_override.lock().unwrap() = Some("M\0libs/recipe/src/lib.rs\0".into());
        let mut manifests = site.script.lib_manifests.lock().unwrap();
        manifests.insert(
            "libs/recipe/lib.toml".into(),
            "name='recipe'\njob='r'\nplatforms=['linux-x86_64']\nusers=['engine']\n".into(),
        );
        manifests.insert(
            "libs/engine/lib.toml".into(),
            "name='engine'\njob='e'\nplatforms=['linux-x86_64']\nusers=['demo']\n".into(),
        );
    };

    // Transitive unit user `demo` (via `engine`) passes gate target check.
    let unit_site = Site::with_unit("demo", steps, None, |_| {}).await;
    setup(&unit_site);
    submit(&unit_site, FIRST, "demo").await;
    let row = unit_site.ended(FIRST).await;
    unit_site.worker.drained().await;
    assert_eq!(row["status"], "pass", "{row}");

    // Direct library user `engine` passes gate target check.
    let lib_site = Site::with_lib("engine", steps, |_| {}).await;
    setup(&lib_site);
    submit(&lib_site, SECOND, "engine").await;
    let row = lib_site.ended(SECOND).await;
    lib_site.worker.drained().await;
    assert_eq!(row["status"], "pass", "{row}");

    // Unrelated unit `second` is refused.
    let other_site = Site::with_unit("second", steps, None, |_| {}).await;
    setup(&other_site);
    submit(&other_site, THIRD, "second").await;
    let row = other_site.ended(THIRD).await;
    other_site.worker.drained().await;
    assert_eq!(row["status"], "not-run", "{row}");
    assert_eq!(row["not_run_cause"], "invalid-request", "{row}");
    assert_eq!(row["reason"], "the change is one of recipe, not of second");
}

/// hgl-ai#8460: inventory reads `libs/<name>/recipe.toml` and `libs/<name>/tests.toml`
/// from `placement_sources` during placement and named-test view selection.
#[tokio::test(start_paused = true)]
async fn inventory_resolves_library_recipe_and_named_tests() {
    use crate::placement::BuilderRecord;

    let site = Site::with_lib("recipe", "[[step]]\nname='compile'\nrun='true'\n", |_| {}).await;
    let src = site.root.path().join("task/src");
    fs::write(
        src.join("libs/recipe/tests.toml"),
        "repo='hgl-ai'\nunit='recipe'\n[[step]]\nname='check'\nrun='sh scripts/check.sh'\n",
    )
    .unwrap();
    fs::create_dir_all(src.join("libs/recipe/scripts")).unwrap();
    fs::write(src.join("libs/recipe/scripts/check.sh"), "true\n").unwrap();

    let mut cfg = site.worker.lane.cfg.clone();
    cfg.placement_sources
        .insert("hgl-ai".into(), src.to_str().unwrap().into());
    let mut lane = crate::lane::Lane::new(cfg).await.unwrap();
    lane.arch = "x86_64".into();
    let worker = Worker::new(lane);

    let b = json!({
        "repo": "hgl-ai",
        "unit": "recipe",
        "head": HEAD,
        "base": MAIN,
        "purpose": "gate",
    });
    let data = worker.placement_data(site.h.as_ref(), &b).await.unwrap();
    let recipe = data.recipe.expect("resolved libs/recipe/recipe.toml");
    assert_eq!(recipe.unit.as_deref(), Some("recipe"));

    let plan = crate::placement::sdk::Plan::default();
    let row: BuilderRecord = serde_json::from_value(json!({
        "label": "host-a",
        "platform": "linux",
        "arch": "x86_64",
        "executor": "local",
        "state": "active",
        "reachable": true,
        "busy": 0,
        "slots": 1
    }))
    .unwrap();
    let iterate = json!({
        "repo": "hgl-ai",
        "unit": "recipe",
        "head": HEAD,
        "purpose": "iterate",
        "test": {"steps": ["check"]}
    });
    let views = worker
        .named_views(&iterate, Some("bridge.host-a"), &recipe, &plan, &[row])
        .await
        .unwrap();
    assert_eq!(views.len(), 1);
    let (_, chosen_plan) = views[0]
        .chosen
        .as_ref()
        .expect("resolved libs/recipe/tests.toml");
    assert!(!chosen_plan.provisional);
}
