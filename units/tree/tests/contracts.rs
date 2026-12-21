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
fn release_tests_run_each_tier_with_its_tools() {
    let recipe: serde_json::Value = toml::from_str(include_str!("../tests.toml")).unwrap();
    // Cargo's target names, which the pack keeps. Stable libtest takes no --format=json.
    // The three filters of the library select every case once.
    let expected = [
        ("unit", "tests/hgl_ai_tree --skip integration::", &[][..]),
        ("contracts", "tests/contracts", &["step:unit"]),
        (
            "integration-library",
            "tests/hgl_ai_tree integration:: --skip integration::podman::",
            &["tool:git", "step:contracts"],
        ),
        (
            "integration",
            "tests/integration",
            &["tool:git", "step:contracts"],
        ),
        (
            "integration-podman",
            "tests/hgl_ai_tree integration::podman::",
            &["tool:git", "tool:podman", "step:contracts"],
        ),
    ];
    let steps = recipe["step"].as_array().unwrap();
    assert_eq!(steps.len(), expected.len());
    for (step, (name, run, needs)) in steps.iter().zip(expected) {
        assert_eq!(step["name"], name);
        assert_eq!(step["run"], run, "{name}");
        let found = step["needs"].as_array().cloned().unwrap_or_default();
        assert_eq!(found, needs, "{name}");
        let linux = (name == "integration-podman").then(|| serde_json::json!(["linux"]));
        assert_eq!(step.get("platforms"), linux.as_ref(), "{name}");
    }
}
