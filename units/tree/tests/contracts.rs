use hgl_ai_kit::command::{Command, Ctx, Done};
use hgl_ai_tree::command::Tree;
use serde_json::{Value, json};
use std::path::PathBuf;

struct ExampleHost(PathBuf);

impl Command for ExampleHost {
    fn unit(&self) -> &str {
        Tree.unit()
    }
    fn version(&self) -> &str {
        Tree.version()
    }
    fn checks(&self, ctx: &Ctx) -> Vec<hgl_ai_kit::way::Check> {
        let mut ctx = ctx.clone();
        ctx.host_file = Some(self.0.clone());
        Tree.checks(&ctx)
    }
    fn words(&self, id: &str) -> Vec<String> {
        Tree.words(id)
    }
    fn run(&self, ctx: &Ctx) -> anyhow::Result<Done> {
        let mut ctx = ctx.clone();
        ctx.host_file = Some(self.0.clone());
        Tree.run(&ctx)
    }
}

fn unpack_contracts() -> (tempfile::TempDir, PathBuf, PathBuf) {
    // What the player reads is embedded (build.rs): a tester has no checkout.
    let data = tempfile::tempdir().unwrap();
    let contracts = data.path().join("contracts");
    let files: &[(&str, &[u8])] = include!(concat!(env!("OUT_DIR"), "/examples.rs"));
    for (name, bytes) in files {
        let path = contracts.join(name);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, bytes).unwrap();
    }
    let unit_toml = data.path().join("unit.toml");
    std::fs::write(&unit_toml, include_bytes!("../unit.toml")).unwrap();
    (data, contracts, unit_toml)
}

#[test]
fn command_examples() {
    let (_data, contracts, unit_toml) = unpack_contracts();
    // Never run the examples against the operator's configured work root.
    // Leave Git unavailable here. The integration tier uses a real remote.
    let root = tempfile::tempdir().unwrap();
    let host = root.path().join("host.toml");
    std::fs::create_dir(root.path().join("clones")).unwrap();
    std::fs::write(root.path().join("clones/demo"), "").unwrap();
    std::fs::write(
        &host,
        format!(
            "[tree]\nhost='host-a'\nwork_root='{}'\nclone_url='{{repo}}'\n",
            root.path().display()
        ),
    )
    .unwrap();
    let report =
        hgl_ai_kit::testing::contract::command(&[contracts], &unit_toml, &ExampleHost(host));
    report.assert_clean();
    for cmd in [
        "make.v1",
        "copy.v1",
        "list.v1",
        "remove.v2",
        "set-branch.v1",
        "free.v1",
        "reopen.v1",
        "override.v1",
        "verify-head.v1",
    ] {
        assert!(
            report
                .played
                .iter()
                .any(|p| p.contains(&format!("cmd.tree.{cmd}.examples/ok/")))
        );
    }
}

#[test]
fn free_in_use_matches_the_contract() {
    let (_data, contracts, _) = unpack_contracts();
    let roots = [contracts];
    let root = tempfile::tempdir().unwrap();
    let host = root.path().join("host.toml");
    std::fs::write(
        &host,
        format!(
            "[tree]\nhost='host-a'\nwork_root='{}'\nclone_url='{{repo}}'\n",
            root.path().display()
        ),
    )
    .unwrap();
    let repo = format!("AKIA{}", "0".repeat(16));
    let secret_dir = root.path().join(format!(".tasks/{repo}#12/{repo}#12"));
    let turn_holder = json!({
        "kind": "turn",
        "seat": {
            "kind": "worker",
            "role": "impl",
            "repo": repo,
            "issue": 12
        },
        "turn": format!("20261219T090000Z-host-a-impl-{repo}-12-1-1")
    });
    let build_holder = json!({"kind": "build", "build": "20261219-085000-4c2a19"});
    let run_holder = json!({"kind": "run", "run": "20261219-085100-c0ffee"});
    let caller_build = json!({"kind": "build", "build": "20261219-090500-ab12cd"});
    let caller_turn = json!({
        "kind": "turn",
        "seat": {
            "kind": "worker",
            "role": "impl",
            "repo": "demo",
            "issue": 12
        },
        "turn": "20261219T090000Z-host-a-impl-demo-12-1-1"
    });
    let cases = [
        (
            secret_dir,
            format!("host-a={repo}=12"),
            turn_holder,
            caller_build,
        ),
        (
            root.path().join(".tasks/demo#12/demo#12"),
            "host-a=demo=12".to_owned(),
            build_holder,
            caller_turn.clone(),
        ),
        (
            root.path().join(".tasks/demo#12/demo#12-test"),
            "host-a=demo=12=test".to_owned(),
            run_holder,
            caller_turn,
        ),
    ];
    let argv = ["tree", "free", "--request", "-", "--json"].map(str::to_owned);
    for (dir, key, holder, user) in cases {
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("user.json"), holder.to_string()).unwrap();
        let request = json!({"key": key, "user": user});
        let input = request.to_string();
        let mut out = Vec::new();
        let code = hgl_ai_kit::command::run(
            &ExampleHost(host.clone()),
            &argv,
            &mut input.as_bytes(),
            &mut out,
            &mut std::io::sink(),
        );
        let result: Value = serde_json::from_slice(&out).unwrap();
        assert_eq!((code, &result["code"]), (1, &json!("in-use")), "{result}");
        assert_eq!(result["holder"], holder, "{result}");
        let record = json!({
            "args": ["--request", "-", "--json"],
            "request": request,
            "exit": code,
            "result": result,
        });
        let errors = hgl_ai_kit::testing::contract::check(&roots, "cmd.tree.free.v1", &record);
        assert!(errors.is_empty(), "{key}: {errors:?}\n{record}");
    }
}

#[test]
fn release_tests_run_each_tier_with_its_tools() {
    let recipe: serde_json::Value = toml::from_str(include_str!("../tests.toml")).unwrap();
    // Cargo's target names, which the pack keeps. Stable libtest takes no --format=json.
    let expected = [
        ("unit", "tests/hgl_ai_tree", &[][..]),
        ("contracts", "tests/contracts", &["step:unit"]),
    ];
    let steps = recipe["step"].as_array().unwrap();
    assert_eq!(steps.len(), expected.len());
    for (step, (name, run, needs)) in steps.iter().zip(expected) {
        assert_eq!(step["name"], name);
        assert_eq!(step["run"], run, "{name}");
        let found = step["needs"].as_array().cloned().unwrap_or_default();
        assert_eq!(found, needs, "{name}");
        assert_eq!(step.get("platforms"), None, "{name}");
    }
}

#[test]
fn health_output_matches_health_v1_schema() {
    let (_data, contracts, _) = unpack_contracts();
    let roots = [contracts];
    let root = tempfile::tempdir().unwrap();
    let work = root.path().join("work");
    std::fs::create_dir(&work).unwrap();
    let host = root.path().join("host.toml");
    let config = format!(
        "[tree]\nhost='host-a'\nwork_root='{}'\nclone_url='{{repo}}'\n",
        work.display()
    );
    std::fs::write(&host, config).unwrap();

    for argv in [
        ["tree", "health", "--json"].map(str::to_owned).to_vec(),
        ["health", "--json"].map(str::to_owned).to_vec(),
    ] {
        let mut out = Vec::new();
        let _code = hgl_ai_kit::command::run(
            &ExampleHost(host.clone()),
            &argv,
            &mut std::io::empty(),
            &mut out,
            &mut std::io::sink(),
        );
        let result: Value = serde_json::from_slice(&out).unwrap();
        let errors = hgl_ai_kit::testing::contract::check(&roots, "health.v1", &result);
        assert!(errors.is_empty(), "{argv:?}: {errors:?}\n{result}");
        assert_eq!(result["unit"], "tree");
        let checks = result["checks"].as_array().unwrap();
        let by_name = |name: &str| checks.iter().find(|c| c["name"] == name).unwrap();
        assert_eq!(by_name("settings")["level"], "ok");
        assert_eq!(by_name("work-root")["level"], "ok");
        assert_eq!(by_name("locks")["level"], "ok");
    }

    // Bad settings still produce valid health.v1 JSON with exit 1.
    std::fs::write(&host, "[tree]\nhost='bad host'\n").unwrap();
    let mut out = Vec::new();
    let argv = ["tree", "health", "--json"].map(str::to_owned);
    let code = hgl_ai_kit::command::run(
        &ExampleHost(host),
        &argv,
        &mut std::io::empty(),
        &mut out,
        &mut std::io::sink(),
    );
    assert_eq!(code, 1);
    let result: Value = serde_json::from_slice(&out).unwrap();
    let errors = hgl_ai_kit::testing::contract::check(&roots, "health.v1", &result);
    assert!(errors.is_empty(), "{errors:?}\n{result}");
    assert_eq!(result["checks"][0]["name"], "settings");
    assert_eq!(result["checks"][0]["level"], "fail");
}

#[test]
fn set_branch_in_use_and_bad_request_match_the_contract() {
    let (_data, contracts, _) = unpack_contracts();
    let roots = [contracts];
    let root = tempfile::tempdir().unwrap();
    let host = root.path().join("host.toml");
    std::fs::write(
        &host,
        format!(
            "[tree]\nhost='host-a'\nwork_root='{}'\nclone_url='{{repo}}'\n",
            root.path().display()
        ),
    )
    .unwrap();
    let dir = root.path().join(".tasks/demo#12/demo#12");
    std::fs::create_dir_all(&dir).unwrap();
    let holder = json!({
        "kind": "turn",
        "seat": {
            "kind": "worker",
            "role": "review",
            "repo": "demo",
            "issue": 12
        },
        "turn": "20270102T101400Z-host-a-review-demo-12-1-1"
    });
    std::fs::write(dir.join("user.json"), holder.to_string()).unwrap();

    let caller = json!({
        "kind": "turn",
        "seat": {
            "kind": "worker",
            "role": "impl",
            "repo": "demo",
            "issue": 12
        },
        "turn": "20270102T101500Z-host-a-impl-demo-12-1-2"
    });
    let request = json!({
        "key": "host-a=demo=12",
        "branch": "v3/q12-task",
        "user": caller,
    });
    let input = request.to_string();
    let argv = ["tree", "set-branch", "--request", "-", "--json"].map(str::to_owned);
    let mut out = Vec::new();
    let code = hgl_ai_kit::command::run(
        &ExampleHost(host.clone()),
        &argv,
        &mut input.as_bytes(),
        &mut out,
        &mut std::io::sink(),
    );
    let result: Value = serde_json::from_slice(&out).unwrap();
    assert_eq!((code, &result["code"]), (1, &json!("in-use")), "{result}");
    assert_eq!(result["holder"], holder, "{result}");
    let record = json!({
        "args": ["--request", "-", "--json"],
        "request": request,
        "exit": code,
        "result": result,
    });
    let errors = hgl_ai_kit::testing::contract::check(&roots, "cmd.tree.set-branch.v1", &record);
    assert!(errors.is_empty(), "{errors:?}\n{record}");

    // Direct CLI form when held also returns `in-use` + `holder` matching the contract.
    let direct_argv = [
        "tree",
        "set-branch",
        "host-a=demo=12",
        "v3/q12-task",
        "--json",
    ]
    .map(str::to_owned);
    let mut direct_out = Vec::new();
    let direct_code = hgl_ai_kit::command::run(
        &ExampleHost(host),
        &direct_argv,
        &mut std::io::empty(),
        &mut direct_out,
        &mut std::io::sink(),
    );
    let direct_result: Value = serde_json::from_slice(&direct_out).unwrap();
    assert_eq!(
        (direct_code, &direct_result["code"]),
        (1, &json!("in-use")),
        "{direct_result}"
    );
    assert_eq!(direct_result["holder"], holder, "{direct_result}");
    let direct_record = json!({
        "args": ["host-a=demo=12", "v3/q12-task", "--json"],
        "exit": direct_code,
        "result": direct_result,
    });
    let errors =
        hgl_ai_kit::testing::contract::check(&roots, "cmd.tree.set-branch.v1", &direct_record);
    assert!(errors.is_empty(), "{errors:?}\n{direct_record}");
}

#[test]
fn reopen_with_branch_matches_the_contract() {
    let (_data, contracts, _) = unpack_contracts();
    let roots = [contracts];
    let root = tempfile::tempdir().unwrap();
    let host = root.path().join("host.toml");
    std::fs::write(
        &host,
        format!(
            "[tree]\nhost='host-a'\nwork_root='{}'\nclone_url='{{repo}}'\n",
            root.path().display()
        ),
    )
    .unwrap();
    let tasks = root.path().join(".tasks");
    std::fs::create_dir_all(&tasks).unwrap();
    std::fs::write(
        tasks.join(".removed-demo-12"),
        json!({
            "result": {"key": "host-a=demo=12", "branch": "q12-assign", "salvage": null},
            "old": null,
            "life": 120345,
            "unknown": false,
            "opened": [],
            "saved": [],
            "files": []
        })
        .to_string(),
    )
    .unwrap();
    std::fs::write(
        tasks.join(".life-demo-12"),
        json!({"life": 120345}).to_string(),
    )
    .unwrap();

    let args = [
        "host-a=demo=12",
        "--reason",
        "hgl-ai#4308 was opened again",
        "--branch",
        "v3/q12-task",
        "--json",
    ];
    let mut argv = vec!["tree".to_owned(), "reopen".to_owned()];
    argv.extend(args.iter().map(|s| (*s).to_owned()));
    let mut out = Vec::new();
    let code = hgl_ai_kit::command::run(
        &ExampleHost(host),
        &argv,
        &mut std::io::empty(),
        &mut out,
        &mut std::io::sink(),
    );
    let result: Value = serde_json::from_slice(&out).unwrap();
    assert_eq!(code, 0, "{result}");
    assert_eq!(result["branch"], "v3/q12-task", "{result}");
    assert_eq!(result["life"], 120345, "{result}");
    let record = json!({
        "args": args,
        "exit": code,
        "result": result,
    });
    let errors = hgl_ai_kit::testing::contract::check(&roots, "cmd.tree.reopen.v1", &record);
    assert!(errors.is_empty(), "{errors:?}\n{record}");
}
