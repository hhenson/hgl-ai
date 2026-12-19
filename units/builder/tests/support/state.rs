//! Existing builds for the log, artifact, again and override requests.
use hgl_ai_builder::{lane::Lane, service::Worker, store};
use hgl_ai_kit::{Hub, testing::player::Contracts};
use serde_json::json;
use std::{fs, path::Path};

pub async fn seed(hub: &dyn Hub, root: &Path, c: &Contracts) -> Worker {
    let cfg=serde_json::from_value(json!({"host":"host-a","root":root,"contracts":"unused","tree":"unused","checks":"unused","toolchain":"fixture"})).unwrap();
    let lane = Lane::new(cfg).await.unwrap();
    // Exercise admission and replay on a drained worker. No process may
    // run in this tier. The integration test serves a running worker.
    hub.doc_create("doc.builder.control.host-a", json!({"state":"draining"}))
        .await
        .unwrap();
    let (examples, _) = c.examples("req.builder.run.v1").unwrap();
    let request = |id: &str| {
        examples
            .iter()
            .find(|e| e.value["body"]["id"] == id)
            .unwrap()
            .value
            .clone()
    };
    let (docs, _) = c.examples("doc.builder.build.v1").unwrap();
    let gate = docs
        .iter()
        .find(|e| e.file.ends_with("gate-pass-replaced.json"))
        .unwrap()
        .value
        .clone();
    let gate_id = gate["id"].as_str().unwrap();
    let probe_id = "20261218-181000-77ab10";
    let clippy_id = "20261218-170511-b07e42";
    let skipped_id = "20261218-172959-0c1d2e";
    let artifact_id = "20261218-160000-7a6b5c";
    for id in [gate_id, probe_id, clippy_id, skipped_id, artifact_id] {
        let mut doc = gate.clone();
        let mut ask = match id {
            i if i == skipped_id => request(clippy_id),
            i if i == artifact_id => request("20261218-171920-5d1a08"),
            _ => request(id),
        };
        ask["body"]["id"] = id.into();
        for k in [
            "id", "repo", "issue", "head", "base", "purpose", "unit", "for", "notify",
        ] {
            doc.as_object_mut().unwrap().remove(k);
            if let Some(value) = ask["body"].get(k) {
                doc[k] = value.clone();
            }
        }
        doc["asked"] = json!({"request":ask});
        doc["host"] = "host-a".into();
        // The kit plays the ways before again in unit.toml order.
        // Start with the gate in force. The real fresh request marks
        // it replaced before deploy asks for that build again.
        doc.as_object_mut().unwrap().remove("replaced");
        if id == skipped_id || id == clippy_id {
            doc["status"] = "not-run".into();
            doc["reason"] = "ended".into();
        }
        let logs = root.join("logs").join(id);
        fs::create_dir_all(&logs).unwrap();
        fs::write(logs.join("compile@first.log"), "first attempt").unwrap();
        fs::write(logs.join("clippy.log"), "clippy").unwrap();
        fs::write(logs.join("pack.log"), "pack").unwrap();
        let mut paths = vec![];
        for file in ["bin/hgl-ai-builder", "My Tool", "tests/probe-recipe"] {
            let path = root.join("artifacts").join(id).join("pack").join(file);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, vec![42; 65537]).unwrap();
            paths.push(format!("artifacts/pack/{file}"));
        }
        for row in doc["steps"].as_array_mut().unwrap() {
            row["log"] = format!("{}.log", row["name"].as_str().unwrap()).into();
            if row["name"] == "pack" {
                row["artifacts"] = json!(paths);
            }
        }
        lane.remember_log(id, &logs).unwrap();
        store::write_final(&logs, &serde_json::from_value(doc.clone()).unwrap()).unwrap();
        hub.doc_create(&format!("doc.builder.build.{id}"), doc)
            .await
            .unwrap();
    }
    Worker::new(lane)
}
