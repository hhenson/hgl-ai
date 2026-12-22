use hgl_ai_kit::{
    Hub,
    testing::{
        contract,
        player::{Contracts, Fixtures},
    },
};
use hgl_ai_tester::{
    lane::Lane,
    service::{Tester, Worker},
    store,
};
use serde_json::json;
use std::{fs, path::Path};
#[path = "support/examples.rs"]
mod examples;

fn lane(root: &Path, contracts: &Path) -> Lane {
    let cfg = serde_json::from_value(
        json!({"host":"test-a","root":root,"tree":"unused","contracts":contracts}),
    )
    .unwrap();
    Lane::with_method(cfg, hgl_ai_tester::cap::Method::Rlimit).unwrap()
}
fn builds_by_id() -> Fixtures {
    Fixtures::new().key_of("doc.builder.build.v2", |v| {
        v["id"].as_str().unwrap_or("bad").into()
    })
}
async fn seed(h: &dyn Hub, root: &Path, c: &Contracts) -> Worker {
    let lane = lane(root, &c.roots()[0]);
    let (docs, _) = c.examples("doc.tester.run.v1").unwrap();
    let gate = docs
        .iter()
        .find(|e| e.file.ends_with("release-replaced.json"))
        .unwrap()
        .value
        .clone();
    for id in [
        "20261218-172233-9c04ee",
        "20261218-174500-3a8c5e",
        "20261218-172240-4b5c6d",
    ] {
        let mut doc = gate.clone();
        if doc["id"] != id {
            doc.as_object_mut().unwrap().remove("replaced");
        }
        doc["id"] = id.into();
        if id.ends_with("4b5c6d") {
            doc["status"] = "not-run".into();
            doc["reason"] = "no tester".into()
        }
        doc["published"] = true.into();
        h.doc_create(&format!("doc.tester.run.{id}"), doc.clone())
            .await
            .unwrap();
        let dir = lane.take(&doc).unwrap();
        fs::write(dir.join("integration.log"), "tests").unwrap();
        doc["steps"][2]["log"] = "integration.log".into();
        store::write_final(&dir, &serde_json::from_value(doc).unwrap()).unwrap();
    }
    Worker::new(lane)
}
#[tokio::test(start_paused = true)]
async fn service() {
    let e = examples::Examples::new();
    let roots = e.roots();
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    contract::service_with(
        &e.roots(),
        &e.manifest(),
        |p| {
            p.fixtures = builds_by_id();
        },
        |hub| async move {
            let contracts = Contracts::open(&roots).unwrap();
            let worker = seed(hub.as_ref(), root, &contracts).await;
            Tester::service(hub)
                .start(Tester::new(contracts, worker))
                .await
        },
    )
    .await
    .assert_clean();
}
/// The builder's documents reach a run through one reader, whichever way they
/// are found.
#[tokio::test(start_paused = true)]
async fn build_documents() {
    let e = examples::Examples::new();
    let dir = tempfile::tempdir().unwrap();
    let lane = std::sync::Arc::new(lane(dir.path(), &e.roots()[0]));
    contract::documents_with(
        &e.roots(),
        &e.manifest(),
        |p| p.fixtures = builds_by_id(),
        |hub, name| {
            let lane = lane.clone();
            async move {
                let doc = hub.doc_get(&name).await.unwrap().unwrap();
                lane.check_build(&name, &doc.value)
                    .map_err(|e| e.to_string())
            }
        },
    )
    .await
    .assert_clean();
}
#[test]
fn recipe() {
    let e = examples::Examples::new();
    let mut c = Contracts::open(&e.roots()).unwrap();
    let id = "file.tester.tests.v1";
    let (ok, bad) = c.examples(id).unwrap();
    for (examples, good) in [(ok, true), (bad, false)] {
        for ex in examples {
            let v = if good {
                c.with_unknown(id, &ex.value)
            } else {
                ex.value
            };
            let r = hgl_ai_tester::Recipe::parse(&toml::to_string(&v).unwrap());
            assert_eq!(r.is_ok(), good, "{}: {r:?}", ex.file.display());
        }
    }
}
#[test]
fn commands() {
    let e = examples::Examples::new();
    contract::command(&e.roots(), &e.manifest(), &hgl_ai_tester::cli::Test).assert_clean()
}

#[cfg(feature = "integration")]
#[test]
fn installed_program_reads_a_unit_recipe() {
    let exe = std::path::Path::new("bin/hgl-ai-tester");
    let exe = if exe.is_file() {
        exe
    } else {
        std::path::Path::new(env!("CARGO_BIN_EXE_hgl-ai-tester"))
    };
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("tests.toml");
    std::fs::write(&file, include_str!("../tests.toml")).unwrap();
    let out = std::process::Command::new(exe)
        .args(["test", "recipe"])
        .arg(file)
        .arg("--json")
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    let recipe: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(recipe["unit"], "tester");
    assert_eq!(recipe["step"][2]["name"], "parsers");
}
