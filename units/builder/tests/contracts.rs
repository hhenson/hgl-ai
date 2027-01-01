#![cfg(unix)]

use hgl_ai_builder::service::Builder;
#[path = "support/state.rs"]
mod state;
use hgl_ai_kit::testing::{contract, player::Contracts};
#[path = "support/examples.rs"]
mod examples;

#[tokio::test(start_paused = true)]
async fn service() {
    let e = examples::Examples::new();
    // Play every request against its own fixture. The kept gate and its
    // release share an ID, an addressed host and a 24-hour time window.
    for (stack, gate, main) in [
        (false, false, false),
        (true, false, false),
        (true, true, false),
        (false, false, true),
    ] {
        let roots = e.roots();
        let root = tempfile::tempdir().unwrap();
        let path = root.path().to_path_buf();
        let manifest = path.join("unit.toml");
        let mut unit: toml::Table = include_str!("../unit.toml").parse().unwrap();
        // Landing events write artifact records. Play them with the legacy
        // requests, separately from the operator-only main records.
        if main {
            unit.get_mut("consumes")
                .unwrap()
                .as_array_mut()
                .unwrap()
                .retain(|v| v.as_str() != Some("evt.lander.landed.v1"));
        }
        unit.get_mut("provides")
            .unwrap()
            .as_array_mut()
            .unwrap()
            .retain(|v| {
                let id = v.as_str().unwrap();
                // The player selects a single schema per document prefix.
                if id.starts_with("doc.builder.build.") {
                    return main == (id == "doc.builder.build.v5");
                }
                if id == "req.builder.run.v4" {
                    return main;
                }
                if main && (id.starts_with("req.") || id.starts_with("override.")) {
                    return false;
                }
                if id.starts_with("req.") || id.starts_with("override.") {
                    if id == "req.builder.gate.v1" {
                        return gate;
                    }
                    return !gate
                        && stack
                            == matches!(id, "req.builder.run.v3" | "req.builder.release-pack.v1");
                }
                true
            });
        std::fs::write(&manifest, toml::to_string(&unit).unwrap()).unwrap();
        contract::service_with(
            &e.roots(),
            &manifest,
            |player| {
                if stack {
                    player.clock.set("2026-12-18T16:42:00Z".parse().unwrap());
                }
            },
            |hub| async move {
                let contracts = Contracts::open(&roots).unwrap();
                if gate {
                    // Replay the committed handoff. The separate worker tests admit
                    // a real pack with the revision calculated from its bytes.
                    let accepted = include_str!(
                        "../../../contracts/builder/doc.builder.build.v4.examples/ok/gate-accepted.json"
                    );
                    let mut row: serde_json::Value = serde_json::from_str(accepted).unwrap();
                    row["published"] = true.into();
                    let name = format!("doc.builder.build.{}", row["id"].as_str().unwrap());
                    hub.doc_create(&name, row).await.unwrap();
                }
                let worker = if main { state::fixed(hub.as_ref(),&path).await } else if stack {
                    state::stack(hub.as_ref(), &path, &contracts).await
                } else {
                    state::seed(hub.as_ref(), &path, &contracts).await
                };
                let service=Builder::service(hub);
                let service=if main {service.consume(&["evt.coordinator.decision","evt.forge.issue","evt.forge.pr"])} else {service};
                service
                    .start(Builder::new(contracts, worker))
                    .await
            },
        )
        .await
        .assert_clean();
    }
}

#[test]
fn recipe() {
    let e = examples::Examples::new();
    let mut c = Contracts::open(&e.roots()).unwrap();
    for contract in ["file.builder.recipe.v1", "file.builder.recipe.v2"] {
        let (ok, bad) = c.examples(contract).unwrap();
        for (examples, good) in [(ok, true), (bad, false)] {
            for ex in examples {
                if good {
                    let more = c.with_unknown(contract, &ex.value);
                    hgl_ai_builder::Recipe::parse(&toml::to_string(&more).unwrap()).unwrap();
                }
                let r = hgl_ai_builder::Recipe::parse(&toml::to_string(&ex.value).unwrap());
                assert_eq!(r.is_ok(), good, "{}: {r:?}", ex.file.display());
            }
        }
    }
}

/// The plans that this unit holds (docs/recipes.md).
#[test]
fn reviewed_plans() {
    let e = examples::Examples::new();
    let mut c = Contracts::open(&e.roots()).unwrap();
    for text in [
        include_str!("../plans/hgl-ai/kit/recipe.toml"),
        include_str!("../plans/hgl-ai/kit/tests.toml"),
        include_str!("../plans/hgl-ai/contracts/recipe.toml"),
        include_str!("../plans/hgl-ai/contracts/tests.toml"),
        include_str!("../plans/hgl-ai/scheduler/recipe.toml"),
        include_str!("../plans/hgl-ai/scheduler/tests.toml"),
        include_str!("../plans/hgl-ai/slack/recipe.toml"),
        include_str!("../plans/hgl-ai/slack/tests.toml"),
        include_str!("../plans/hgl-ai/seat-kimi/recipe.toml"),
        include_str!("../plans/hgl-ai/seat-kimi/tests.toml"),
        include_str!("../plans/hgl-ai/watcher/recipe.toml"),
        include_str!("../plans/hgl-ai/watcher/tests.toml"),
    ] {
        let plan: serde_json::Value = toml::from_str(text).unwrap();
        let errors = c.check_value("file.builder.recipe.v1", &plan);
        assert!(errors.is_empty(), "{errors:?}\n{text}");
    }
}

/// The `unit.toml` of each first unit's plan names contracts that there are.
#[test]
fn reviewed_manifests() {
    let e = examples::Examples::new();
    let mut c = Contracts::open(&e.roots()).unwrap();
    for text in [
        include_str!("../plans/hgl-ai/scheduler/unit.toml"),
        include_str!("../plans/hgl-ai/slack/unit.toml"),
        include_str!("../plans/hgl-ai/seat-kimi/unit.toml"),
        include_str!("../plans/hgl-ai/watcher/unit.toml"),
    ] {
        let unit: serde_json::Value = toml::from_str(text).unwrap();
        let errors = c.check_value("file.unit.v1", &unit);
        assert!(errors.is_empty(), "{errors:?}\n{text}");
        for key in ["provides", "consumes"] {
            for id in unit[key].as_array().unwrap() {
                let (ok, _) = c.examples(id.as_str().unwrap()).unwrap();
                assert!(!ok.is_empty(), "{} {key} {id}", unit["name"]);
            }
        }
    }
}

#[test]
fn step_and_release_files() {
    let e = examples::Examples::new();
    let mut c = Contracts::open(&e.roots()).unwrap();
    for id in ["step.v1", "file.release.release.v1"] {
        let (ok, bad) = c.examples(id).unwrap();
        for (examples, good) in [(ok, true), (bad, false)] {
            for ex in examples {
                let value = if good {
                    c.with_unknown(id, &ex.value)
                } else {
                    ex.value
                };
                if id == "step.v1" {
                    let recipe = serde_json::json!({"repo":"demo","unit":"demo","step":[value],
                        "git":[{"name":"fixtures","repo":"demo","rev":"1".repeat(40)}],
                        "source":[{"name":"date","url":"https://example.org/date.tar.gz","sha256":"a".repeat(64)}]});
                    let r = hgl_ai_builder::Recipe::parse(&toml::to_string(&recipe).unwrap());
                    assert_eq!(r.is_ok(), good, "{} {r:?}", ex.file.display());
                } else {
                    let problems = c.check(id, &value);
                    assert_eq!(
                        problems.is_empty(),
                        good,
                        "{} {problems:?}",
                        ex.file.display()
                    );
                    if good {
                        let _: serde_json::Value =
                            toml::from_str(&toml::to_string(&value).unwrap()).unwrap();
                    }
                }
            }
        }
    }
}

#[test]
fn commands() {
    let e = examples::Examples::new();
    let manifest = e.manifest();
    contract::command(&e.roots(), &manifest, &hgl_ai_builder::cli::Build).assert_clean();
}

// The service player checks the reply. Check the evidence each of
// the builder's own ways supplies for the kit's override record too.
#[tokio::test(start_paused = true)]
async fn override_records_describe_the_effect() {
    use hgl_ai_kit::{Ctx, Message, Override, Place, Unit, WayOutcome, testing::player::Player};
    let examples = examples::Examples::new();
    let roots = examples.roots();
    let player = Player::new(&roots).unwrap();
    let ctx = Ctx {
        unit: "builder".into(),
        hub: player.connect("builder"),
    };
    let root = tempfile::tempdir().unwrap();
    let worker = state::seed(ctx.hub.as_ref(), root.path(), &player.contracts).await;
    let mut ways = Vec::new();
    for v in [2, 3] {
        let id = format!("override.builder.v{v}");
        for mut ex in player.contracts.examples(&id).unwrap().0 {
            // An example of v3 can have the id of one of v2.
            ex.value["env"]["id"] = format!("v{v}-{}", ways.len()).into();
            ways.push(ex);
        }
    }
    let builder = Builder::new(player.contracts, worker);
    for (i, ex) in ways.into_iter().enumerate() {
        let msg = Message::decode(
            &serde_json::to_vec(&ex.value).unwrap(),
            Place::new("REQ", i as u64 + 1),
        )
        .unwrap();
        let ov: Override = serde_json::from_value(msg.body.clone()).unwrap();
        ov.check().unwrap();
        if matches!(ov.way.as_str(), "skip" | "unskip") {
            continue;
        }
        let changed = match builder.way(&ctx, &msg, &ov).await {
            WayOutcome::Done(c) => c,
            WayOutcome::Refused(reason) => panic!("{} refused: {reason}", ov.way),
        };
        changed.check().unwrap();
        let id = &msg.body["item"]["id"];
        if ov.way == "settle" {
            assert!(changed.set_aside[0].contains(id.as_str().unwrap()));
            continue;
        }
        let after = changed.after.unwrap();
        match ov.way.as_str() {
            "tree-remove" => {
                assert_eq!(&after["key"], id);
                assert_eq!(after["marked"], true);
                assert_eq!(after["deregistered"], true);
            }
            "end" => assert_eq!(after["status"], "not-run"),
            "recipe" => assert_eq!(&after["unit"], id),
            "retire" | "resume" => {
                let states = match ov.way.as_str() {
                    "retire" => ("active", "retired"),
                    _ => ("draining", "active"),
                };
                let before = changed.before.unwrap();
                assert_eq!(before["state"], states.0);
                assert_eq!(after["state"], states.1);
                let key = format!("doc.builder.control.{}", id.as_str().unwrap());
                let control = ctx.hub.doc_get(&key).await.unwrap().unwrap();
                assert_eq!(control.value, after);
                assert_eq!(changed.revision, Some(control.revision.0));
            }
            "fresh" | "without" => {
                let key = format!("doc.builder.build.{}", after["id"].as_str().unwrap());
                let build = ctx.hub.doc_get(&key).await.unwrap().unwrap();
                if ov.way == "fresh" {
                    assert_eq!(&build.value["replaces"], id);
                    assert_eq!(changed.set_aside, ["reuse"]);
                } else {
                    assert_eq!(build.value["without"], msg.body["value"]);
                    assert_eq!(changed.set_aside, [msg.body["value"].as_str().unwrap()]);
                }
            }
            other => panic!("unexpected way {other}"),
        }
    }
}
