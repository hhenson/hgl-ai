use anyhow::Result;
use async_trait::async_trait;
use hgl_ai_builder::service::{Builder, Jobs};
use hgl_ai_kit::{
    Changed, Hub, Message, Override, Reply,
    testing::{contract, player::Contracts},
};
use std::sync::Arc;
#[path = "support/examples.rs"]
mod examples;

// These examples describe separate requests, several for the same id.
// Play the execution side at the acceptance boundary. The integration
// tier runs the actual worker through the same service.
struct Accept;
#[async_trait]
impl Jobs for Accept {
    async fn request(&self, _: Arc<dyn Hub>, _: &Message) -> Result<Reply> {
        Ok(Reply::accepted())
    }
    async fn handle(&self, _: Arc<dyn Hub>, _: &Message) -> Result<()> {
        Ok(())
    }
    async fn way(&self, _: Arc<dyn Hub>, _: &Message, _: &Override) -> Result<Changed> {
        Ok(Changed::default())
    }
}

#[tokio::test(start_paused = true)]
async fn service() {
    let e = examples::Examples::new();
    let manifest = e.manifest();
    let roots = e.roots();
    contract::service(&e.roots(), &manifest, |hub| async move {
        Builder::<Accept>::service(hub)
            .start(Builder::new(Contracts::open(&roots).unwrap(), Accept))
            .await
    })
    .await
    .assert_clean();
}

#[test]
fn recipe() {
    let e = examples::Examples::new();
    let c = Contracts::open(&e.roots()).unwrap();
    let (ok, bad) = c.examples("file.builder.recipe.v1").unwrap();
    for (examples, good) in [(ok, true), (bad, false)] {
        for ex in examples {
            let r = hgl_ai_builder::Recipe::parse(&toml::to_string(&ex.value).unwrap());
            assert_eq!(r.is_ok(), good, "{}: {r:?}", ex.file.display());
        }
    }
}

#[test]
fn commands() {
    let e = examples::Examples::new();
    let manifest = e.manifest();
    contract::command(&e.roots(), &manifest, &hgl_ai_builder::cli::Build).assert_clean();
}

#[cfg(feature = "integration")]
#[test]
fn installed_program_reads_a_unit_recipe() {
    let exe = std::path::Path::new("bin/hgl-ai-builder");
    let exe = if exe.is_file() {
        exe
    } else {
        std::path::Path::new(env!("CARGO_BIN_EXE_hgl-ai-builder"))
    };
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("recipe.toml");
    std::fs::write(&file, include_str!("../recipe.toml")).unwrap();
    let out = std::process::Command::new(exe)
        .args(["build", "recipe"])
        .arg(file)
        .arg("--json")
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    let recipe: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(recipe["unit"], "builder");
    assert_eq!(recipe["step"][2]["name"], "compile");
}
