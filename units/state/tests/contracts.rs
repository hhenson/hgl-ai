use hgl_ai_kit::testing::contract;
use std::{
    fs,
    path::{Path, PathBuf},
};

fn roots() -> Vec<PathBuf> {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../contracts");
    root.read_dir()
        .unwrap()
        .map(|e| e.unwrap().path())
        .filter(|p| p.is_dir())
        .collect()
}
// The kit plays every example on one hub. Independent turn examples reuse
// NOTE places for unrelated tasks. Stage the contracts with one
// original turn at a time so each gets its own stream and binding history.
fn copy_except(src: &Path, dst: &Path, except: &Path) {
    fs::create_dir_all(dst).unwrap();
    if src == except {
        return;
    }
    for entry in fs::read_dir(src).unwrap() {
        let entry = entry.unwrap();
        let target = dst.join(entry.file_name());
        if entry.path().is_dir() {
            copy_except(&entry.path(), &target, except);
        } else {
            fs::copy(entry.path(), target).unwrap();
        }
    }
}

#[tokio::test]
async fn service() {
    use hgl_ai_kit::testing::hub_process::OwnedDir;
    let dir = OwnedDir::new("state-contracts").unwrap();
    let source = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../contracts");
    let turns = "bridge/evt.bridge.turn.v2.examples/ok";
    let originals = source.join(turns);
    copy_except(&source, dir.path(), &originals);
    let roots = [dir.path().to_owned()];
    let examples = dir.path().join(turns);
    let mut count = 0;
    for entry in fs::read_dir(originals).unwrap() {
        let entry = entry.unwrap();
        if entry.path().extension().is_none_or(|ext| ext != "json") {
            continue;
        }
        let target = examples.join(entry.file_name());
        fs::copy(entry.path(), &target).unwrap();
        contract::service(&roots, Path::new("unit.toml"), hgl_ai_state::start)
            .await
            .assert_clean();
        fs::remove_file(target).unwrap();
        count += 1;
    }
    assert!(count > 0);
}

#[tokio::test]
async fn retention() {
    contract::documents(&roots(), Path::new("unit.toml"), |hub, name| async move {
        hgl_ai_state::command::rules(hub.as_ref(), &name)
            .await
            .map(|_| ())
            .map_err(|e| e.to_string())
    })
    .await
    .assert_clean();
}

// Run the actual fold for each valid event, including combinations of
// optional input fields that the output contracts cannot represent.
#[tokio::test]
async fn projections_satisfy_their_own_schemas() {
    use hgl_ai_kit::{
        Ctx, Handled, Message, Place, Unit, hub::memory::MemoryHub, testing::schema::Schemas,
    };
    use hgl_ai_state::Projector;
    use serde_json::{Value, json};
    use std::{fs, sync::Arc};
    let roots = roots();
    let mut schemas = Schemas::new(&roots);
    let mut events = Vec::new();
    let manifest = include_str!("../unit.toml");
    for root in &roots {
        for dir in root.read_dir().unwrap() {
            let path = dir.unwrap().path();
            let Some(id) = path
                .file_name()
                .unwrap()
                .to_str()
                .unwrap()
                .strip_suffix(".examples")
            else {
                continue;
            };
            if !id.starts_with("evt.") || !manifest.contains(id) {
                continue;
            }
            for f in path.join("ok").read_dir().unwrap() {
                let file = f.unwrap().path();
                if file.extension().is_none_or(|ext| ext != "json") {
                    continue;
                }
                let mut event: Value = serde_json::from_slice(&fs::read(&file).unwrap()).unwrap();
                if file.ends_with("evt.builder.not_run.v1.examples/ok/ended.json") {
                    let mut optional = event.clone();
                    optional["body"].as_object_mut().unwrap().remove("arch");
                    optional["body"]["base_sha"] = json!("c".repeat(40));
                    events.push((file.clone(), optional));
                }
                if file.ends_with("evt.bridge.seat.v1.examples/ok/bound.json") {
                    events.push((file.clone(), event.clone()));
                    event["body"]["profile"] = json!("work_1");
                }
                if id == "evt.bridge.host.v1" {
                    events.push((file.clone(), event.clone()));
                    event["body"]["power"] = json!({"state":"sleeping"});
                }
                events.push((file, event));
            }
        }
    }
    assert!(!events.is_empty());
    for (file, v) in events {
        let (bus, _) = MemoryHub::scripted();
        let c = Ctx {
            unit: "state".into(),
            hub: Arc::new(bus.connect("state")),
        };
        let msg = Message::decode(&serde_json::to_vec(&v).unwrap(), Place::new("EVT", 1)).unwrap();
        assert_eq!(
            Projector::default().handle(&c, &msg).await,
            Handled::Done,
            "{}",
            file.display()
        );
        if file.ends_with("evt.bridge.seat.v1.examples/ok/bound.json") {
            let doc = c
                .hub
                .doc_get("doc.state.seat.worker.impl.demo.12")
                .await
                .unwrap()
                .expect("bound seat");
            assert_eq!(
                doc.value["binding"]["number"],
                v["body"]["binding"]["number"]
            );
            if v["body"]["profile"] == "work_1" {
                assert!(doc.value.get("profile").is_none());
            }
        }
        for name in c.hub.doc_keys("doc.state.").await.unwrap() {
            let kind = name.split('.').nth(2).unwrap();
            if kind == "event" {
                continue;
            }
            let major = if matches!(kind, "thread" | "seat") {
                2
            } else {
                1
            };
            let path = Path::new("../../contracts/state")
                .join(format!("doc.state.{kind}.v{major}.schema.json"));
            let doc = c.hub.doc_get(&name).await.unwrap().unwrap();
            let errors = schemas.validate(&path, &doc.value);
            assert!(
                errors.is_empty(),
                "{} -> {name}: {errors:?}",
                file.display()
            );
        }
    }
}
