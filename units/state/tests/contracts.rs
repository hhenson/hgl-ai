use hgl_ai_kit::testing::contract;
use std::{fs, path::PathBuf};

#[path = "support/inputs.rs"]
mod inputs;
#[path = "support/staged.rs"]
mod staged;
use staged::Staged;

fn roots(staged: &Staged) -> Vec<PathBuf> {
    staged
        .contracts()
        .read_dir()
        .unwrap()
        .map(|e| e.unwrap().path())
        .filter(|p| p.is_dir())
        .collect()
}

// The kit plays every example on one hub. Independent turn examples reuse
// NOTE places for unrelated tasks. Stage the contracts with one
// original turn at a time so each gets its own stream and binding history.
#[tokio::test]
async fn service() {
    let turns = ["v2", "v3"].map(|v| format!("bridge/evt.bridge.turn.{v}.examples/ok/"));
    let of = |name: &str| turns.iter().position(|dir| name.starts_with(dir));
    let staged = Staged::new(|name| of(name).is_none());
    let roots = [staged.contracts()];
    for dir in &turns {
        fs::create_dir_all(roots[0].join(dir)).unwrap();
    }
    // The requests to rebuild a thread and a timeline name a task that no
    // example event is about. Open it.
    let events = "forge/evt.forge.issue.v1.examples/ok";
    let opened = &inputs::CONTRACTS[&format!("{events}/opened-with-text.json")];
    let mut opened: serde_json::Value = serde_json::from_str(opened).unwrap();
    opened["env"]["id"] = "issue-2449".into();
    opened["env"]["about"]["repo"] = "hgl-ai".into();
    opened["body"]["number"] = 2449.into();
    fs::write(
        roots[0].join(events).join("opened-2449.json"),
        opened.to_string(),
    )
    .unwrap();
    let mut counts = [0; 2];
    for (name, text) in inputs::CONTRACTS.iter() {
        let Some(version) = of(name).filter(|_| name.ends_with(".json")) else {
            continue;
        };
        let target = roots[0].join(name);
        fs::write(&target, text).unwrap();
        contract::service(&roots, &staged.unit(), hgl_ai_state::start)
            .await
            .assert_clean();
        fs::remove_file(target).unwrap();
        counts[version] += 1;
    }
    assert!(counts.iter().all(|&n| n > 0), "{counts:?}");
}

#[tokio::test]
async fn retention() {
    let staged = Staged::new(|_| true);
    contract::documents(&roots(&staged), &staged.unit(), |hub, name| async move {
        hgl_ai_state::command::rules(hub.as_ref(), &name)
            .await
            .map(|_| ())
            .map_err(|e| e.to_string())
    })
    .await
    .assert_clean();
}

// The tester runs the pack's programs by these lines, on stable Rust.
#[test]
fn release_tests_run_every_packed_program_with_stable_options() {
    let lines = |text: &str| -> Vec<String> {
        text.lines()
            .filter_map(|line| line.strip_prefix("run = "))
            .map(|run| run.trim_matches('"').to_owned())
            .collect()
    };
    assert_eq!(
        lines(include_str!("../tests.toml")),
        [
            "tests/hgl_ai_state",
            "tests/unit",
            "tests/contracts",
            "tests/integration"
        ]
    );
    // The integration tier starts the program that the same step built.
    let compile = lines(include_str!("../recipe.toml")).pop().unwrap();
    assert_eq!(compile, "sh pack.sh");
    let pack = include_str!("../pack.sh");
    for option in [
        "build --release --bins",
        "build test --no-run",
        "--features integration",
    ] {
        assert!(pack.contains(option), "pack.sh: no {option}");
    }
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
    use std::sync::Arc;
    let staged = Staged::new(|_| true);
    let roots = roots(&staged);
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
            let path = staged
                .contracts()
                .join(format!("state/doc.state.{kind}.v{major}.schema.json"));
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
