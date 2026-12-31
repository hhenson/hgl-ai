use hgl_ai_kit::testing::{contract, player::message_of};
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

const TURNS: [&str; 2] = [
    "bridge/evt.bridge.turn.v2.examples/ok/",
    "bridge/evt.bridge.turn.v3.examples/ok/",
];

/// Which of [`TURNS`] the file `name` is an example of.
fn turn(name: &str) -> Option<usize> {
    TURNS
        .iter()
        .position(|dir| name.starts_with(dir) && name.ends_with(".json"))
}

/// Whether the file `name` is an example of a message, which the player gives to the
/// unit. The others are values, such as the documents that the unit reads.
fn is_message(name: &str) -> bool {
    name.split('/')
        .find_map(|dir| dir.strip_suffix(".examples"))
        .is_some_and(|id| message_of(id).is_some())
}

/// The contracts with the files that `keep` accepts, and no valid turn.
fn without_turns(keep: impl Fn(&str) -> bool) -> Staged {
    let staged = Staged::new(|name| turn(name).is_none() && keep(name));
    for dir in TURNS {
        fs::create_dir_all(staged.contracts().join(dir)).unwrap();
    }
    staged
}

/// Play what is staged and the turn example `name`, on a hub of their own.
async fn play(staged: &Staged, name: &str, text: &str) -> contract::Report {
    let target = staged.contracts().join(name);
    fs::write(&target, text).unwrap();
    let roots = [staged.contracts()];
    let report = contract::service(&roots, &staged.unit(), hgl_ai_state::start).await;
    fs::remove_file(target).unwrap();
    report
}

// The kit plays every example on one hub. Independent turn examples reuse
// NOTE places for unrelated tasks. Stage one original turn at a time so each
// gets its own stream and binding history. The first is played with all other
// examples, and the rest alone: the others need to be played only once.
#[tokio::test]
async fn service() {
    let whole = without_turns(|_| true);
    let alone = without_turns(|name| !is_message(name));
    // The requests to rebuild a thread and a timeline name a task that no
    // example event is about. Open it.
    let events = "forge/evt.forge.issue.v1.examples/ok";
    let opened = &inputs::CONTRACTS[&format!("{events}/opened-with-text.json")];
    let mut opened: serde_json::Value = serde_json::from_str(opened).unwrap();
    opened["env"]["id"] = "issue-2449".into();
    opened["env"]["about"]["repo"] = "hgl-ai".into();
    opened["body"]["number"] = 2449.into();
    fs::write(
        whole.contracts().join(events).join("opened-2449.json"),
        opened.to_string(),
    )
    .unwrap();
    let mut counts = [0; 2];
    for (name, text) in inputs::CONTRACTS.iter() {
        let Some(version) = turn(name) else {
            continue;
        };
        let first = counts == [0; 2];
        let report = play(if first { &whole } else { &alone }, name, text).await;
        report.assert_clean();
        let examples = report.played.iter().filter(|p| p.contains(".examples/"));
        assert_eq!(examples.count() > 1, first, "{name}: {:?}", report.played);
        assert!(report.played.iter().any(|p| p.ends_with(name)), "{name}");
        counts[version] += 1;
    }
    assert!(counts.iter().all(|&n| n > 0), "{counts:?}");
}

// A turn that is played alone is still judged. The last of each version is
// never the one that is played with all others.
#[tokio::test]
async fn a_broken_turn_example_that_is_played_alone_is_found() {
    let alone = without_turns(|name| !is_message(name));
    for version in 0..TURNS.len() {
        let mut files = inputs::CONTRACTS.iter();
        let last = files.rfind(|(name, _)| turn(name) == Some(version));
        let (name, text) = last.unwrap();
        play(&alone, name, text).await.assert_clean();
        let mut broken: serde_json::Value = serde_json::from_str(text).unwrap();
        broken["body"].as_object_mut().unwrap().remove("seat");
        let findings = play(&alone, name, &broken.to_string()).await.findings;
        assert!(
            findings.iter().any(|f| f.contains(name.as_str())),
            "{name}: {findings:?}"
        );
    }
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
        ["tests/hgl_ai_state", "tests/unit", "tests/contracts"]
    );
    let compile = lines(include_str!("../recipe.toml")).pop().unwrap();
    assert_eq!(compile, "sh pack.sh");
    let pack = include_str!("../pack.sh");
    assert!(!pack.contains("integration"));
    for option in ["build --release --bins", "build test --no-run"] {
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
