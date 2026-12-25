use hgl_ai_builder::service::Builder;
#[path = "support/state.rs"]
mod state;
use hgl_ai_kit::testing::{contract, player::Contracts};
#[path = "support/examples.rs"]
mod examples;

#[tokio::test(start_paused = true)]
async fn service() {
    let e = examples::Examples::new();
    let manifest = e.manifest();
    let roots = e.roots();
    let root = tempfile::tempdir().unwrap();
    let path = root.path().to_path_buf();
    contract::service_with(
        &e.roots(),
        &manifest,
        |_| {},
        |hub| async move {
            let contracts = Contracts::open(&roots).unwrap();
            let worker = state::seed(hub.as_ref(), &path, &contracts).await;
            Builder::service(hub)
                .start(Builder::new(contracts, worker))
                .await
        },
    )
    .await
    .assert_clean();
}

#[test]
fn recipe() {
    let e = examples::Examples::new();
    let mut c = Contracts::open(&e.roots()).unwrap();
    let (ok, bad) = c.examples("file.builder.recipe.v1").unwrap();
    for (examples, good) in [(ok, true), (bad, false)] {
        for ex in examples {
            if good {
                let more = c.with_unknown("file.builder.recipe.v1", &ex.value);
                hgl_ai_builder::Recipe::parse(&toml::to_string(&more).unwrap()).unwrap();
            }
            let r = hgl_ai_builder::Recipe::parse(&toml::to_string(&ex.value).unwrap());
            assert_eq!(r.is_ok(), good, "{}: {r:?}", ex.file.display());
        }
    }
}

/// The plans that this unit holds (README.md).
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

#[cfg(feature = "integration")]
#[test]
fn installed_program_reads_a_unit_recipe() {
    let exe = std::path::Path::new("bin/hgl-ai-builder");
    let exe = if exe.is_file() {
        exe
    } else {
        std::path::Path::new(env!("CARGO_BIN_EXE_hgl-ai-builder"))
    };
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("recipe.toml");
    std::fs::write(&file, include_str!("../recipe.toml")).unwrap();
    let out = std::process::Command::new(exe)
        .args(["build", "recipe"])
        .arg(file)
        .arg("--json")
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    let recipe: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(recipe["unit"], "builder");
    assert_eq!(recipe["step"][2]["name"], "compile");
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
