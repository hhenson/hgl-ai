use hgl_ai_kit::command::{Command, Ctx, Done};
use hgl_ai_tree::command::Tree;
use std::path::{Path, PathBuf};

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
    let unit = Path::new(env!("CARGO_MANIFEST_DIR"));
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
    let report = hgl_ai_kit::testing::contract::command(
        &[unit.join("../../contracts")],
        &unit.join("unit.toml"),
        &ExampleHost(host),
    );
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
