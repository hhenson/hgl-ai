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
    Fixtures::new().key_of("doc.builder.build.v2", |v| {
        v["id"].as_str().unwrap_or("bad").into()
    })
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
    for id in ["evt.builder.built.v1", "evt.builder.built.v2"] {
        for e in c.examples(id).unwrap().0 {
            let (env, body) = (&e.value["env"], &e.value["body"]);
            // No tests follow without `test`, and no seat asked without `ask`.
            if env["about"]["ask"].is_null() || body["test"].is_null() {
                continue;
            }
            let mut doc = body.clone();
            doc["asked"] = asked.clone();
            let request = &mut doc["asked"]["request"];
            request["env"]["id"] = env["about"]["ask"].clone();
            for k in ["repo", "issue", "head"] {
                match &env["about"][k] {
                    Value::Null => drop(request["env"]["about"].as_object_mut().unwrap().remove(k)),
                    v => request["env"]["about"][k] = v.clone(),
                }
            }
            if body["notify_parts"].is_null() {
                let stamp = request["env"].as_object_mut().unwrap();
                stamp.remove("seat_parts");
                stamp.insert("seat".into(), body["notify"].clone());
            } else {
                request["env"]["seat_parts"] = body["notify_parts"].clone();
            }
            for k in [
                "id", "repo", "head", "purpose", "unit", "platform", "arch", "test",
            ] {
                request["body"][k] = body[k].clone();
            }
            request["body"]["issue"] = env["about"]["issue"].clone();
            if !body["for"].is_null() {
                request["body"]["for"] = body["for"].clone();
            }
            all = all.doc(build, body["id"].as_str().unwrap(), doc);
        }
    }
    all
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
    contract::service_with(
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
    .await
    .assert_clean();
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

/// The real program, without the relay of the turn that these tests may run in.
#[cfg(feature = "integration")]
fn installed() -> std::process::Command {
    let exe = std::path::Path::new("bin/hgl-ai-tester");
    let exe = if exe.is_file() {
        exe
    } else {
        std::path::Path::new(env!("CARGO_BIN_EXE_hgl-ai-tester"))
    };
    let mut program = std::process::Command::new(exe);
    program
        .env_remove("HGL_AI_RELAY")
        .env_remove("HGL_AI_NOTE_TOKEN");
    program
}

#[cfg(feature = "integration")]
#[test]
fn installed_program_helps_without_a_host_file_or_a_relay() {
    let dir = tempfile::tempdir().unwrap();
    for flag in ["--help", "-h"] {
        let out = installed()
            .args(["test", flag])
            .env("HGL_AI_HOST_FILE", dir.path().join("missing.toml"))
            .env("HGL_AI_RELAY", "nothing")
            .output()
            .unwrap();
        assert!(out.status.success(), "{out:?}");
        let text = String::from_utf8(out.stdout).unwrap();
        assert!(text.contains("log RUN [--step STEP]"), "{text}");
    }
}

#[cfg(feature = "integration")]
#[test]
fn installed_program_reads_a_unit_recipe() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("tests.toml");
    std::fs::write(&file, include_str!("../tests.toml")).unwrap();
    let out = installed()
        .args(["test", "recipe"])
        .arg(file)
        .arg("--json")
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    let recipe: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(recipe["unit"], "tester");
    let steps = recipe["step"].as_array().unwrap();
    let names: Vec<_> = steps
        .iter()
        .map(|step| step["name"].as_str().unwrap())
        .collect();
    assert_eq!(
        names,
        [
            "engine",
            "contracts",
            "parsers",
            "hub",
            "integration-library"
        ]
    );
    assert_eq!(steps[0]["run"], "tests/hgl_ai_tester --skip integration::");
    assert_eq!(steps[4]["run"], "tests/hgl_ai_tester integration::");

    // The installed release pack also contains the integration-enabled library harness.
    if std::path::Path::new("bin/hgl-ai-tester").is_file() {
        let list = |run: &str| {
            let mut words = run.split_whitespace();
            let out = std::process::Command::new(words.next().unwrap())
                .args(words)
                .arg("--list")
                .output()
                .unwrap();
            assert!(out.status.success(), "{run}: {out:?}");
            String::from_utf8(out.stdout)
                .unwrap()
                .lines()
                .filter_map(|line| line.strip_suffix(": test"))
                .map(str::to_owned)
                .collect::<std::collections::BTreeSet<_>>()
        };
        let all = list("tests/hgl_ai_tester");
        let engine = list(steps[0]["run"].as_str().unwrap());
        let integration = list(steps[4]["run"].as_str().unwrap());
        assert!(!engine.is_empty());
        assert!(!integration.is_empty());
        assert!(engine.is_disjoint(&integration));
        assert_eq!(
            engine
                .union(&integration)
                .cloned()
                .collect::<std::collections::BTreeSet<_>>(),
            all
        );
    }
}
