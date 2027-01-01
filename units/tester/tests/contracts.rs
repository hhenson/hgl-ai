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
use serde_json::{Value, json};
use std::{fs, path::Path};
#[path = "support/examples.rs"]
mod examples;

fn lane(root: &Path) -> Lane {
    let cfg = serde_json::from_value(json!({"host":"test-a","root":root})).unwrap();
    Lane::with_method(cfg, hgl_ai_tester::cap::Method::Rlimit).unwrap()
}
fn builds_by_id() -> Fixtures {
    let key = |v: &Value| v["id"].as_str().unwrap_or("bad").to_owned();
    Fixtures::new()
        .key_of("doc.builder.build.v2", key)
        .key_of("doc.builder.build.v4", key)
        .key_of("doc.builder.build.v5", key)
}
/// The builder's records, with one for each event that answers a role. The
/// builder writes a build's record first, and the event only restates it.
fn asked_builds(c: &mut Contracts) -> Fixtures {
    let build = "doc.builder.build.v2";
    let mut all = builds_by_id();
    let (records, _) = c.examples(build).unwrap();
    let ready = records
        .iter()
        .find(|e| e.file.ends_with("ready-worker.json"));
    let asked = ready.unwrap().value["asked"].clone();
    for e in &records {
        all = all.doc(build, e.value["id"].as_str().unwrap(), e.value.clone());
    }
    for id in [
        "evt.builder.built.v1",
        "evt.builder.built.v2",
        "evt.builder.built.v4",
    ] {
        for e in c.examples(id).unwrap().0 {
            let (env, body) = (&e.value["env"], &e.value["body"]);
            // No tests follow without `test`, and no seat asked without `ask`.
            if env["about"]["ask"].is_null() || body["test"].is_null() {
                continue;
            }
            let doc = examples::asked_build(&e.value, &asked);
            all = all.doc(build, body["id"].as_str().unwrap(), doc);
        }
    }
    // The record of a fixed main is its event and the operator's request for it.
    let main = "doc.builder.build.v5";
    let (records, _) = c.examples(main).unwrap();
    let asked = records[0].value["asked"].clone();
    for e in c.examples("evt.builder.built.v5").unwrap().0 {
        let mut doc = e.value["body"].clone();
        doc["asked"] = asked.clone();
        let request = &mut doc["asked"]["request"];
        request["env"]["id"] = e.value["body"]["ask"].clone();
        for (k, v) in request["body"].as_object_mut().unwrap() {
            *v = e.value["body"][k].clone();
        }
        all = all.doc(main, e.value["body"]["id"].as_str().unwrap(), doc);
    }
    // The two requests for programs see a real packed recipe whose
    // only suite is unrelated. No process starts in contract playback.
    use base64::{Engine, engine::general_purpose::STANDARD};
    let kept = "doc.builder.build.v4";
    let mut doc = c
        .examples(kept)
        .unwrap()
        .0
        .into_iter()
        .find(|e| e.file.ends_with("compiled-kept.json"))
        .unwrap()
        .value;
    doc["steps"][1]["artifacts"] = json!(["artifacts/pack/tests.toml"]);
    for (k, v) in [
        ("platform", std::env::consts::OS),
        ("arch", std::env::consts::ARCH),
    ] {
        doc[k] = v.into();
        doc["asked"]["request"]["body"][k] = v.into();
    }
    for id in ["20261218-164110-a70101", "20261218-164114-a70105"] {
        doc["id"] = id.into();
        doc["asked"]["request"]["body"]["id"] = id.into();
        all = all.doc(kept, id, doc.clone());
    }
    let recipe = "repo='demo'\n[[step]]\nname='other'\nrun='tests/other'\n";
    all.reply(
        "req.builder.artifact.v1",
        hgl_ai_kit::Reply::value(json!({
            "size":recipe.len(),"mode":420,"data":STANDARD.encode(recipe)
        })),
    )
}
async fn seed(h: &dyn Hub, root: &Path, c: &Contracts) -> Worker {
    let lane = lane(root);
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
/// The builder's records of the set in the example of a rehearsal.
async fn seed_set(h: &dyn Hub, c: &Contracts) {
    let find = |id: &str, name: &str| {
        let (ok, _) = c.examples(id).unwrap();
        let found = ok.into_iter().find(|e| e.file.ends_with(name));
        found.unwrap().value
    };
    let mut doc = find("doc.builder.build.v2", "gate-pass-replaced.json");
    doc.as_object_mut().unwrap().remove("replaced");
    let request = find("req.tester.run.v1", "rehearsal.json");
    for u in request["body"]["set"]["units"].as_array().unwrap() {
        let b = &u["builds"][0];
        for (k, v) in [
            ("id", &b["build"]),
            ("unit", &u["unit"]),
            ("version", &u["version"]),
            ("platform", &b["platform"]),
            ("arch", &b["arch"]),
        ] {
            doc[k] = v.clone();
        }
        let name = format!("doc.builder.build.{}", b["build"].as_str().unwrap());
        h.doc_create(&name, doc.clone()).await.unwrap();
    }
}
#[tokio::test(start_paused = true)]
async fn service() {
    let e = examples::Examples::new();
    let roots = e.roots();
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let builder = std::sync::OnceLock::new();
    let mut report = contract::service_with(
        &e.roots(),
        &e.manifest(),
        |p| {
            p.fixtures = asked_builds(&mut p.contracts);
            let _ = builder.set(p.connect("builder"));
        },
        |hub| async {
            let contracts = Contracts::open(&roots).unwrap();
            seed_set(builder.get().unwrap().as_ref(), &contracts).await;
            let worker = seed(hub.as_ref(), root, &contracts).await;
            Tester::service(hub)
                .start(Tester::new(contracts, worker))
                .await
        },
    )
    .await;
    // The player holds each `doc.tester.run.` to the last version in `provides` alone,
    // and v3 is for a fixed main alone. So those records are held to v3 here.
    let mut contracts = Contracts::open(&roots).unwrap();
    for event in contracts.examples("evt.builder.built.v5").unwrap().0 {
        let Some(run) = event.value["body"]["handoff"]["run"].as_str() else {
            continue;
        };
        let name = format!("doc.tester.run.{run}");
        let doc = builder.get().unwrap().doc_get(&name).await.unwrap();
        let errors = contracts.check_value("doc.tester.run.v3", &doc.unwrap().value);
        assert!(errors.is_empty(), "{name}: {errors:?}");
        report
            .findings
            .retain(|f| !(f.starts_with(&name) && f.contains(": doc.tester.run.v2: ")));
    }
    report.assert_clean();
}
/// The builder's documents reach a run through one reader, whichever way they
/// are found. Of the rules document the tester reads its own section alone, and a bad
/// one of another unit stops nothing: `driver::figures` and `service::resources` test it.
#[tokio::test(start_paused = true)]
async fn build_documents() {
    let e = examples::Examples::new();
    let dir = tempfile::tempdir().unwrap();
    let lane = std::sync::Arc::new(lane(dir.path()));
    let contracts = Contracts::open(&e.roots()).unwrap();
    let contracts = std::sync::Arc::new(std::sync::Mutex::new(contracts));
    contract::documents_with(
        &e.roots(),
        &e.manifest(),
        |p| p.fixtures = builds_by_id(),
        |hub, name| {
            let (lane, contracts) = (lane.clone(), contracts.clone());
            async move {
                let doc = hub.doc_get(&name).await.unwrap().unwrap();
                if !name.starts_with("doc.builder.build.") {
                    let mut contracts = contracts.lock().unwrap();
                    let contract = if name.starts_with("doc.rules.") {
                        "doc.rules.v2"
                    } else if name.starts_with("doc.bridge.load.") {
                        "doc.bridge.load.v1"
                    } else {
                        "doc.lander.cancel.v1"
                    };
                    let errors = contracts.check_value(contract, &doc.value);
                    return errors.is_empty().then_some(()).ok_or(errors.join(", "));
                }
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
    for id in [
        "file.tester.tests.v1",
        "file.tester.tests.v2",
        "file.tester.tests.v3",
    ] {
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
}
#[test]
fn commands() {
    let e = examples::Examples::new();
    contract::command(&e.roots(), &e.manifest(), &hgl_ai_tester::cli::Test).assert_clean()
}
