use hgl_ai_kit::{
    Hub,
    testing::{contract, player::message_of},
};
use hgl_ai_state::token;
use serde_json::Value;
use std::{fs, path::PathBuf, sync::Arc};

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

/// What the fold of the turn example `text` must have written on `hub` and has not. The
/// kit checks only the documents that are written.
async fn missing(hub: &dyn Hub, text: &str) -> Vec<String> {
    let turn: Value = serde_json::from_str(text).unwrap();
    let body = &turn["body"];
    let seat = &body["seat"];
    let part = |v: &Value| token(v.as_str().unwrap_or_default());
    let task = seat["issue"]
        .as_u64()
        .map(|issue| format!("{}.{issue}", part(&seat["repo"])));
    let mut keys = vec![format!("host.{}", part(&body["host"]))];
    keys.extend(task.iter().map(|task| format!("task.{task}")));
    // A seat is written once all that its contract requires is known. A broken
    // turn can have none.
    let has = |field: &&str| body[*field].is_string();
    if seat.is_object()
        && ["runtime", "family", "model"].iter().all(has)
        && (seat["kind"] != "worker" || has(&"account"))
    {
        let named = [&seat["kind"], &seat["role"], &seat["name"]];
        let named = named.into_iter().filter(|v| v.is_string()).map(part);
        let address: Vec<_> = named.chain(task.clone()).collect();
        keys.push(format!("seat.{}", address.join(".")));
    }
    let mut missing = Vec::new();
    for key in keys {
        let key = format!("doc.state.{key}");
        if hub.doc_get(&key).await.unwrap().is_none() {
            missing.push(key);
        }
    }
    // Other examples can write the same documents. The row is of a turn, and
    // only one valid turn is played.
    if let Some(task) = task {
        let key = format!("doc.state.timeline.{task}");
        let doc = hub.doc_get(&key).await.unwrap();
        let rows = doc.and_then(|doc| doc.value["rows"].as_array().cloned());
        let is_turn = |row: &Value| row["kind"] == "evt.bridge.turn";
        if !rows.is_some_and(|rows| rows.iter().any(is_turn)) {
            missing.push(format!("{key}: the row of the turn"));
        }
    }
    missing
}

/// Play what is staged and the turn example `name`, on a hub of their own. What is
/// [`missing`] after it is a finding too.
async fn play(staged: &Staged, name: &str, text: &str) -> contract::Report {
    let target = staged.contracts().join(name);
    fs::write(&target, text).unwrap();
    let roots = [staged.contracts()];
    let mut used: Option<Arc<dyn Hub>> = None;
    let mut report = contract::service(&roots, &staged.unit(), |hub| {
        used = Some(hub.clone());
        hgl_ai_state::start(hub)
    })
    .await;
    fs::remove_file(target).unwrap();
    let hub = used.expect("the service was started");
    let missing = missing(hub.as_ref(), text).await;
    let missing = missing.iter().map(|what| format!("{name}: no {what}"));
    report.findings.extend(missing);
    report
}

// The kit plays every example on one hub. Independent turn examples reuse
// NOTE places for unrelated tasks. Stage one original turn at a time so each
// gets its own stream and binding history. The first is played with all other
// examples, and the rest alone: the others need to be played only once.
/// Play each turn example that `edit` gives a text for. The number of each version, and
/// the findings.
async fn play_turns(edit: impl Fn(&str, &str) -> Option<String>) -> ([usize; 2], Vec<String>) {
    let whole = without_turns(|_| true);
    let alone = without_turns(|name| !is_message(name));
    // The requests to rebuild a thread and a timeline name a task that no
    // example event is about. Open it.
    let events = "forge/evt.forge.issue.v1.examples/ok";
    let opened = &inputs::CONTRACTS[&format!("{events}/opened-with-text.json")];
    let mut opened: Value = serde_json::from_str(opened).unwrap();
    opened["env"]["id"] = "issue-2449".into();
    opened["env"]["about"]["repo"] = "hgl-ai".into();
    opened["body"]["number"] = 2449.into();
    fs::write(
        whole.contracts().join(events).join("opened-2449.json"),
        opened.to_string(),
    )
    .unwrap();
    let mut counts = [0; 2];
    let mut findings = Vec::new();
    let turns = inputs::CONTRACTS
        .iter()
        .filter(|(name, _)| turn(name).is_some());
    for (n, (name, text)) in turns.enumerate() {
        let Some(text) = edit(name, text) else {
            continue;
        };
        let first = n == 0;
        let report = play(if first { &whole } else { &alone }, name, &text).await;
        let examples = report.played.iter().filter(|p| p.contains(".examples/"));
        assert_eq!(examples.count() > 1, first, "{name}: {:?}", report.played);
        assert!(report.played.iter().any(|p| p.ends_with(name)), "{name}");
        findings.extend(report.findings);
        counts[turn(name).unwrap()] += 1;
    }
    (counts, findings)
}

#[tokio::test]
async fn service() {
    let (counts, findings) = play_turns(|_, text| Some(text.to_owned())).await;
    assert!(findings.is_empty(), "{findings:#?}");
    assert!(counts.iter().all(|&n| n > 0), "{counts:?}");
}

// `service` with only the last turn of each version, and both broken. Neither is the
// first, so the other examples are not played again.
#[tokio::test]
async fn a_broken_turn_example_that_is_played_alone_is_found() {
    let last = |version| {
        let mut names = inputs::CONTRACTS.keys();
        names.rfind(|name| turn(name) == Some(version)).unwrap()
    };
    let broken = [last(0).as_str(), last(1).as_str()];
    let (counts, findings) = play_turns(|name, text| {
        broken.contains(&name).then(|| {
            let mut turn: Value = serde_json::from_str(text).unwrap();
            turn["body"].as_object_mut().unwrap().remove("seat");
            turn.to_string()
        })
    })
    .await;
    assert_eq!(counts, [1, 1]);
    for name in broken {
        let refused = |f: &String| f.contains(name) && f.contains("Refused");
        assert!(findings.iter().any(refused), "{name}: {findings:#?}");
    }
}

#[tokio::test]
async fn retention() {
    let staged = Staged::new(|_| true);
    contract::documents(&roots(&staged), &staged.unit(), |hub, name| async move {
        let read = if name.starts_with("doc.builder.") {
            let build = hgl_ai_state::builds::record(hub.as_ref(), &name).await;
            build.map(|build| assert!(build.is_some()))
        } else {
            let rules = hgl_ai_state::command::rules(hub.as_ref(), &name).await;
            rules.map(|_| ())
        };
        read.map_err(|e| e.to_string())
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
    use hgl_ai_state::HostVersion;
    for hosts in [HostVersion::V1, HostVersion::V2] {
        projections_satisfy(hosts).await;
    }
}

async fn projections_satisfy(hosts: hgl_ai_state::HostVersion) {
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
            Projector::stating_hosts(hosts).handle(&c, &msg).await,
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
            let major = match kind {
                "thread" | "seat" => 2,
                "host" if hosts == hgl_ai_state::HostVersion::V2 => 2,
                _ => 1,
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
