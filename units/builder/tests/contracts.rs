use anyhow::Result;
use async_trait::async_trait;
use hgl_ai_builder::service::{Builder, Jobs, Worker};
#[path = "support/state.rs"]
mod state;
use hgl_ai_kit::{
    Changed, Hub, Message, Override, Reply,
    testing::{contract, player::Contracts},
};
use std::sync::Arc;
#[path = "support/examples.rs"]
mod examples;

// Keep the real worker behind the player. Administrative commands
// that would launch tree and Git use a stand-in in the unit tier.
struct Played(Worker);
#[async_trait]
impl Jobs for Played {
    async fn request(&self, h: Arc<dyn Hub>, m: &Message) -> Result<Reply> {
        self.0.request(h, m).await
    }
    async fn handle(&self, h: Arc<dyn Hub>, m: &Message) -> Result<()> {
        self.0.handle(h, m).await
    }
    async fn way(&self, h: Arc<dyn Hub>, m: &Message, ov: &Override) -> Result<Changed> {
        match ov.way.as_str() {
            "tree-remove" | "recipe" => Ok(Changed {
                before: Some(m.body["item"].clone()),
                ..Default::default()
            }),
            _ => self.0.way(h, m, ov).await,
        }
    }
}

#[tokio::test(start_paused = true)]
async fn service() {
    let e = examples::Examples::new();
    let manifest = e.manifest();
    let roots = e.roots();
    let root = tempfile::tempdir().unwrap();
    let path = root.path().to_path_buf();
    contract::service_with(
        &e.roots(),
        &manifest,
        |_| {},
        |hub| async move {
            let contracts = Contracts::open(&roots).unwrap();
            let worker = state::seed(hub.as_ref(), &path, &contracts).await;
            Builder::<Played>::service(hub)
                .start(Builder::new(contracts, Played(worker)))
                .await
        },
    )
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
