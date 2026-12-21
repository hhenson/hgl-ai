use hgl_ai_kit::command::{Command, Ctx, Done};
use hgl_ai_tree::command::Tree;
use std::path::PathBuf;

struct ExampleHost(PathBuf);

impl Command for ExampleHost {
    fn unit(&self) -> &str {
        Tree.unit()
    }
    fn version(&self) -> &str {
        Tree.version()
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

#[test]
fn command_examples() {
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
fn release_tests_run_the_contracts_before_the_program() {
    let recipe: serde_json::Value = toml::from_str(include_str!("../tests.toml")).unwrap();
    let steps = recipe["step"].as_array().unwrap();
    // Cargo's target names, which the pack keeps. Stable libtest takes no --format=json.
    let runs: Vec<_> = steps
        .iter()
        .map(|step| {
            (
                step["name"].as_str().unwrap(),
                step["run"].as_str().unwrap(),
            )
        })
        .collect();
    assert_eq!(
        runs,
        [
            ("unit", "tests/hgl_ai_tree"),
            ("contracts", "tests/contracts"),
            ("integration", "tests/integration"),
        ]
    );
    for (step, needs) in [
        (0, &["tool:git"][..]),
        (1, &["step:unit"]),
        (2, &["tool:git", "step:contracts"]),
    ] {
        assert_eq!(steps[step]["needs"], serde_json::json!(needs));
    }
}
