//! Existing builds for the log, artifact, again and override requests.
use anyhow::{Result, ensure};
use hgl_ai_builder::{
    cap::Method,
    exec::{
        Cancel,
        local::Local,
        record::{Container, Record, Records},
    },
    lane::Lane,
    service::{Admin, Worker},
    store,
};
use hgl_ai_kit::{Hub, testing::player::Contracts};
use serde_json::{Value, json};
use std::sync::{Arc, Mutex};
use std::{fs, path::Path};

pub async fn stack(hub: &dyn Hub, root: &Path, c: &Contracts) -> Worker {
    let (asks, _) = c.examples("req.builder.release-pack.v1").unwrap();
    let host = asks[0].value["env"]["host"].as_str().unwrap();
    let cfg = serde_json::from_value(json!({
        "host":host,"root":root,"tree":"unused","checks":"unused","toolchain":"fixture"
    }))
    .unwrap();
    hub.doc_create(
        &format!("doc.builder.control.{host}"),
        json!({"state":"draining"}),
    )
    .await
    .unwrap();
    Worker::new(Lane::for_shell(cfg).await.unwrap())
}

pub async fn seed(hub: &dyn Hub, root: &Path, c: &Contracts) -> Worker {
    let cfg=serde_json::from_value(json!({"host":"host-a","root":root,"tree":"unused","checks":"unused","toolchain":"fixture"})).unwrap();
    // A drained contract worker needs no child launcher or Linux cap probe.
    let mut lane = Lane::for_shell(cfg).await.unwrap();
    // For `settle`: a former start left this command, and nothing proves that it ended.
    let former = root.join("former");
    fs::create_dir_all(&former).unwrap();
    let left = Record {
        nonce: "0f6b1c2d3e4a59687788990a1b2c3d4e".into(),
        what: "step".into(),
        owner: 1,
        container: Container::Session {
            sid: Some(std::process::id()),
            leader: Some(1),
        },
        roots: vec![former.display().to_string()],
        boot: None,
        slice: None,
    };
    drop(Records::new(root.join("records")).create(left).unwrap());
    let local = Local::new(root.to_owned(), Default::default(), Default::default())
        .rust(false)
        .on_host("host-a")
        .recorded_with(Method::Rlimit)
        .unwrap();
    lane.exec = Arc::new(local);
    lane.exec.take_over(&Cancel::default()).unwrap();
    // Exercise admission and replay on a drained worker. No process may
    // run in this tier. The integration test serves a running worker.
    hub.doc_create("doc.builder.control.host-a", json!({"state":"draining"}))
        .await
        .unwrap();
    // For `resume`, and then `retire`.
    hub.doc_create("doc.builder.control.host-b", json!({"state":"draining"}))
        .await
        .unwrap();
    let (examples, _) = c.examples("req.builder.run.v2").unwrap();
    let test_slots: std::collections::BTreeMap<String, u32> = examples
        .iter()
        .filter_map(|e| e.value["body"]["repo"].as_str())
        .map(|repo| (repo.to_owned(), 1))
        .collect();
    let request = |id: &str| {
        examples
            .iter()
            .find(|e| e.value["body"]["id"] == id)
            .unwrap()
            .value
            .clone()
    };
    let (docs, _) = c.examples("doc.builder.build.v2").unwrap();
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
    let replaced = "20261126-101500-6c3d1e";
    let fresh = "20261218-153000-2b9d4f";
    // What v3 of the ways names, as v2 has replaced its own.
    let fresh_v3 = "20261224-064500-4c8e21";
    let artifact_v3 = "20261224-065200-91d3b7";
    let replacement = gate["replaced"]["by"].as_str().unwrap();
    for id in [
        gate_id,
        probe_id,
        clippy_id,
        skipped_id,
        artifact_id,
        replaced,
        replacement,
        fresh,
        fresh_v3,
        artifact_v3,
    ] {
        let mut doc = gate.clone();
        let mut ask = match id {
            i if [replaced, replacement, fresh, fresh_v3].contains(&i) => request(gate_id),
            i if i == skipped_id => request(clippy_id),
            i if [artifact_id, artifact_v3].contains(&i) => request("20261218-171920-5d1a08"),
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
        if id != replaced {
            doc.as_object_mut().unwrap().remove("replaced");
        }
        if id == replacement {
            doc["replaces"] = replaced.into();
        }
        if id == skipped_id || id == clippy_id {
            doc["status"] = "not-run".into();
            doc["reason"] = "ended".into();
        }
        let logs = root.join("logs").join(id);
        fs::create_dir_all(&logs).unwrap();
        fs::write(logs.join("compile@first.log"), "first attempt").unwrap();
        let mut paths = vec![];
        for file in ["bin/hgl-ai-builder", "My Tool", "tests/probe-recipe"] {
            let path = root.join("artifacts").join(id).join("pack").join(file);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, vec![42; 65537]).unwrap();
            paths.push(format!("artifacts/pack/{file}"));
        }
        fs::write(
            root.join("artifacts").join(id).join("@artifacts.txt"),
            format!("{}\n", paths.join("\n")),
        )
        .unwrap();
        for row in doc["steps"].as_array_mut().unwrap() {
            let name = row["name"].as_str().unwrap();
            let log = format!("{name}.log");
            fs::write(logs.join(&log), name).unwrap();
            row["log"] = log.into();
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
    program(hub, root, c).await;
    Worker::new(lane)
        .with_admin(Arc::new(Played::new()))
        .with_test_slots(test_slots)
}

/// The program that the pieces of `req.builder.program` are asked of.
async fn program(hub: &dyn Hub, root: &Path, c: &Contracts) {
    let (docs, _) = c.examples("doc.builder.program.v1").unwrap();
    let kept = docs.iter().find(|e| e.file.ends_with("kept.json")).unwrap();
    let mut doc = kept.value.clone();
    doc["kept"]["host"] = "host-a".into();
    let of = "demo.linux-x86_5f64.demo-check";
    let folder = hex::encode(<sha2::Sha256 as sha2::Digest>::digest(of));
    let dir = root.join("programs").join(folder);
    fs::create_dir_all(&dir).unwrap();
    let size = doc["kept"]["size"].as_u64().unwrap() as usize;
    fs::write(
        dir.join(doc["kept"]["digest"].as_str().unwrap()),
        vec![42; size],
    )
    .unwrap();
    hub.doc_create(&format!("doc.builder.program.{of}"), doc)
        .await
        .unwrap();
}

// The gate task and the operator's idle place are independent.
struct Played(Mutex<std::collections::BTreeSet<&'static str>>);
impl Played {
    fn new() -> Self {
        let idle = ["host-a=hgl-ai=2387", "host-a=demo=12", "host-a=demo=47"];
        Self(Mutex::new(idle.into()))
    }
}
impl Admin for Played {
    fn main_targets(
        &self,
        repo: &str,
        head: &str,
        only: Option<&str>,
    ) -> Result<(String, hgl_ai_builder::request::MainTargets)> {
        ensure!(
            repo == "demo" && only.is_none_or(|name| name == "cli"),
            "unknown main"
        );
        Ok((
            head.into(),
            ["aarch64", "x86_64"]
                .map(|arch| ("cli".into(), "linux".into(), arch.into()))
                .into(),
        ))
    }
    fn remove_place(&self, place: &str, _: &str, _: Option<u64>) -> Result<Value> {
        let mut idle = self.0.lock().unwrap();
        ensure!(idle.remove(place), "unknown place");
        Ok(
            json!({"key":place,"dir":"work/hgl-ai-2387","freed_bytes":4096,
            "deregistered":true,"trees":[],"marked":true}),
        )
    }
    fn refresh(&self, repo: &str, unit: &str) -> Result<()> {
        // Every unit of these examples is the builder but the one of a whole repository.
        ensure!(
            (repo, unit) == ("hgl-ai", "builder") || unit == "repository",
            "unknown unit"
        );
        Ok(())
    }
}

pub async fn fixed(hub: &dyn Hub, root: &Path) -> Worker {
    let cfg=serde_json::from_value(json!({"host":"host-a","root":root,"tree":"unused","checks":"unused","toolchain":"fixture"})).unwrap();
    hub.doc_create("doc.builder.control.host-a", json!({"state":"draining"}))
        .await
        .unwrap();
    Worker::new(Lane::for_shell(cfg).await.unwrap()).with_admin(Arc::new(Played::new()))
}
