use hgl_ai_deploy::{
    Deploy, Host, Options, Plan, RollState, Schemas, UnitConclusion, proto::HostKeys,
};
use hgl_ai_kit::{
    Ctx, Handled, Message, Place, State, Unit,
    hub::memory::MemoryHub,
    testing::{
        contract,
        player::{Contracts, UnitToml},
    },
};
use nkeys::KeyPair;
use serde_json::json;
use std::{
    path::{Path, PathBuf},
    sync::Arc,
};

fn root() -> PathBuf {
    PathBuf::from("../../contracts")
}
fn unit() -> &'static Path {
    Path::new("unit.toml")
}
#[tokio::test(start_paused = true)]
async fn files_and_documents() {
    let schemas = Arc::new(Schemas::built().unwrap());
    contract::files(&[root()], unit(), |id, v| {
        schemas.check(id, v).map_err(|e| e.to_string())
    })
    .assert_clean();
    contract::documents(&[root()], unit(), |h, name| {
        let schemas = schemas.clone();
        async move {
            let id = if name.starts_with("doc.rules.") {
                "doc.rules.v2"
            } else if name.starts_with("doc.builder.") {
                "doc.builder.build.v2"
            } else {
                "doc.tester.run.v2"
            };
            schemas
                .check(id, &h.doc_get(&name).await.unwrap().unwrap().value)
                .map_err(|e| e.to_string())
        }
    })
    .await
    .assert_clean();
}

#[test]
fn deploy_documents_round_trip_through_the_agent_and_service() {
    let mut c = Contracts::open(&[root()]).unwrap();
    for id in [
        "doc.deploy.host.v1",
        "doc.deploy.set.v1",
        "doc.deploy.unit.v1",
    ] {
        let (ok, _) = c.examples(id).unwrap();
        assert!(!ok.is_empty());
        for e in ok {
            let mut variants = vec![e.value.clone()];
            if id == "doc.deploy.host.v1" {
                let mut minimal = e.value.clone();
                minimal.as_object_mut().unwrap().remove("started_at");
                variants.push(minimal);
            } else if id == "doc.deploy.set.v1" {
                let mut minimal = e.value.clone();
                minimal.as_object_mut().unwrap().remove("rehearsal");
                variants.push(minimal);
            }
            for v in variants {
                let out = match id {
                    "doc.deploy.host.v1" => json!(serde_json::from_value::<Host>(v).unwrap()),
                    "doc.deploy.unit.v1" => {
                        json!(serde_json::from_value::<UnitConclusion>(v).unwrap())
                    }
                    _ => {
                        let out = json!(serde_json::from_value::<Plan>(v.clone()).unwrap());
                        assert_eq!(
                            out["units"]["deploy"]["builds"],
                            v["units"]["deploy"]["builds"]
                        );
                        assert!(out.get("rehearsal").is_none());
                        out
                    }
                };
                let errors = c.check_value(id, &out);
                assert!(errors.is_empty(), "{} {errors:?}", e.file.display());
            }
        }
    }
}

// The record of a run does not say its version, so deploy reads each one as
// the second. That must refuse no record that the first version allows.
#[test]
fn the_second_run_record_accepts_the_history_of_the_first() {
    let mut c = Contracts::open(&[root()]).unwrap();
    let (ok, _) = c.examples("doc.tester.run.v1").unwrap();
    assert!(!ok.is_empty());
    for e in ok {
        let errors = c.check_value("doc.tester.run.v2", &e.value);
        assert!(errors.is_empty(), "{} {errors:?}", e.file.display());
    }
}

// Player::give_example changes env.id, invalidating the order signature.
// Deliver the original envelope with unknown fields, including its signed id.
#[tokio::test(start_paused = true)]
async fn every_contract_of_the_service() {
    let mut c = Contracts::open(&[root()]).unwrap();
    let u = UnitToml::load(unit()).unwrap();
    let signer = KeyPair::new_user();
    let mut keys = HostKeys {
        install: vec![signer.public_key()],
        ..Default::default()
    };
    keys.install.push(
        c.examples("req.deploy.roll.v1")
            .unwrap()
            .0
            .iter()
            .find_map(|e| e.value["body"]["signer"].as_str())
            .unwrap()
            .into(),
    );
    let options = Options {
        repo: "hgl-ai".into(),
        host: "demo".into(),
        keys,
        manifests: PathBuf::new(),
        taken: None,
        hub: String::new(),
        credential: PathBuf::new(),
        agent: None,
        held: false,
        signer: None,
        installer: None,
        file: None,
    };
    let deploy = Deploy::new(options, signer).unwrap();
    let mut seq = 0;
    for id in u.provides.iter().chain(&u.consumes) {
        let (ok, bad) = c.examples(id).unwrap();
        assert!(!ok.is_empty() && !bad.is_empty());
        for (good, examples) in [(true, ok), (false, bad)] {
            for e in examples {
                let mut v = e.value;
                // An example is never changed, and one names the owner's channel of before
                // hgl-ai#3973. Unit owner has its place.
                if good && id == "req.deploy.roll.v1" && v["env"]["sender"] == "console" {
                    v["env"]["sender"] = json!("owner");
                }
                assert_eq!(c.check(id, &v).is_empty(), good, "{}", e.file.display());
                if !id.starts_with("evt.")
                    && id != "req.deploy.roll.v1"
                    && id != "override.deploy.v1"
                {
                    continue;
                }
                let Ok(mut env) = serde_json::from_value::<hgl_ai_kit::Envelope>(v["env"].clone())
                else {
                    assert!(!good);
                    continue;
                };
                if env.check().is_err() {
                    assert!(!good);
                    continue;
                }
                env.extra.insert("later".into(), json!(1));
                let mut body = v["body"].clone();
                if good {
                    body["later"] = json!(1);
                }
                let (mem, _) = MemoryHub::scripted();
                let ctx = Ctx {
                    unit: "deploy".into(),
                    hub: Arc::new(mem.connect("deploy")),
                };
                seq += 1;
                let m = Message {
                    env,
                    body,
                    place: Place::new("EVT", seq),
                };
                if id == "req.deploy.roll.v1"
                    && let (Some(unit), Some(version)) =
                        (m.body["unit"].as_str(), m.body["version"].as_str())
                {
                    let (mut plan, rev) =
                        hgl_ai_deploy::Plan::load(ctx.hub.as_ref()).await.unwrap();
                    let landed = plan.landed.entry(unit.into()).or_default();
                    landed.insert(version.into(), vec!["linux-x86_64".into()]);
                    plan.save(ctx.hub.as_ref(), rev).await.unwrap();
                }
                let accepted = if id == "req.deploy.roll.v1" {
                    deploy.request(&ctx, &m).await.state == State::Accepted
                } else if id.starts_with("evt.deploy.") || id == "override.deploy.v1" {
                    deploy.schemas.check(id, &m.body).is_ok()
                } else {
                    matches!(deploy.handle(&ctx, &m).await, Handled::Done)
                };
                assert_eq!(accepted, good, "{}", e.file.display());
                if good && id == "req.deploy.roll.v1" && m.body.get("host").is_some() {
                    let (mut plan, rev) =
                        hgl_ai_deploy::Plan::load(ctx.hub.as_ref()).await.unwrap();
                    plan.asks.clear();
                    plan.save(ctx.hub.as_ref(), rev).await.unwrap();
                    assert_eq!(deploy.request(&ctx, &m).await.state, State::Refused);
                    assert!(
                        hgl_ai_deploy::Plan::load(ctx.hub.as_ref())
                            .await
                            .unwrap()
                            .0
                            .asks
                            .is_empty()
                    );
                }
                if let Some(d) = ctx.hub.doc_get("doc.deploy.set").await.unwrap() {
                    assert!(c.check_value("doc.deploy.set.v1", &d.value).is_empty());
                }
                for key in ctx.hub.doc_keys("doc.deploy.unit.").await.unwrap() {
                    let d = ctx.hub.doc_get(&key).await.unwrap().unwrap();
                    let errors = c.check_value("doc.deploy.unit.v1", &d.value);
                    assert!(errors.is_empty(), "{key} {errors:?}");
                }
            }
        }
    }
    for (file, id) in [
        ("unit.toml", "file.unit.v1"),
        ("recipe.toml", "file.builder.recipe.v1"),
        ("tests.toml", "file.tester.tests.v1"),
    ] {
        let v: toml::Value = toml::from_str(&std::fs::read_to_string(file).unwrap()).unwrap();
        let errors = c.check_value(id, &json!(v));
        assert!(errors.is_empty(), "{file} {errors:?}");
    }
}

#[tokio::test(start_paused = true)]
async fn service_rounds_write_valid_unit_conclusions() {
    use hgl_ai_kit::{Envelope, Hub};

    let mut c = Contracts::open(&[root()]).unwrap();
    let signer = KeyPair::new_user();
    let options = Options {
        repo: "hgl-ai".into(),
        host: "demo".into(),
        keys: HostKeys {
            install: vec![signer.public_key()],
            ..Default::default()
        },
        manifests: PathBuf::new(),
        taken: None,
        hub: String::new(),
        credential: PathBuf::new(),
        agent: None,
        held: false,
        signer: None,
        installer: None,
        file: None,
    };
    let deploy = Deploy::new(options, signer).unwrap();
    let (mem, _clock) = MemoryHub::scripted();
    let hub: Arc<dyn Hub> = Arc::new(mem.connect("deploy"));
    let ctx = Ctx {
        unit: "deploy".into(),
        hub: hub.clone(),
    };
    mem.connect("rules")
        .doc_create("doc.rules.rules", json!({}))
        .await
        .unwrap();

    let v1 = "4c5d6e7f8091a2b3c4d5e6f708192a3b4c5d6e7f";
    let v2 = "a1b2c3d4e5f60718293a4b5c6d7e8f9012345678";
    let b1 = "20270102-110000-111111";
    let b2 = "20270102-120000-222222";
    let at = "20270102T120000Z";
    let mut seq = 0u64;

    let host_doc = |units: serde_json::Value| {
        json!({
            "running_version": "0.1.0",
            "updated_at": at,
            "platform": "linux-x86_64",
            "units": units,
        })
    };
    let unit_rec = |installed: &str, build: &str, state: &str, reason: Option<&str>| {
        let mut rec = json!({
            "installed": installed,
            "build": build,
            "last_round": at,
            "state": state,
            "failed": {},
            "seconds": {},
            "since_us": 0,
        });
        if let Some(why) = reason {
            rec["reason"] = json!(why);
        }
        rec
    };

    // Host reports: bridge already on v1, tester on v1, watcher with no wanted version.
    let host_a = host_doc(json!({
        "bridge": unit_rec(v1, b1, "idle", None),
        "tester": unit_rec(v1, b1, "idle", None),
        "watcher": unit_rec(v1, b1, "idle", None),
    }));
    hub.doc_create("doc.deploy.host.host-a", host_a)
        .await
        .unwrap();

    let make_env = |id: String, kind: &str, sender: &str, head: Option<&str>| -> Envelope {
        let mut env = json!({
            "id": id,
            "kind": kind,
            "v": 1,
            "time": at,
            "sender": sender,
        });
        if let Some(head) = head {
            env["about"] = json!({ "repo": "hgl-ai", "head": head });
        }
        serde_json::from_value(env).unwrap()
    };

    // Land v1 (bridge + tester), then v2 (tester) on top of v1.
    for (id, prev, head, units) in [
        (
            "land-1",
            None,
            v1,
            json!([
                {"unit": "bridge", "platforms": ["linux-x86_64"]},
                {"unit": "tester", "platforms": ["linux-x86_64"]},
            ]),
        ),
        (
            "land-2",
            Some(v1),
            v2,
            json!([{"unit": "tester", "platforms": ["linux-x86_64"]}]),
        ),
    ] {
        seq += 1;
        let mut merge = json!({ "merge_commit": head, "resulting_main": head });
        if let Some(prev) = prev {
            merge["previous_main"] = json!(prev);
        }
        let landed = Message {
            env: make_env(id.into(), "evt.lander.landed", "lander", Some(head)),
            body: json!({ "merge": merge, "units": units, "mark": "followed" }),
            place: Place::new("EVT", seq),
        };
        assert!(matches!(deploy.handle(&ctx, &landed).await, Handled::Done));
    }

    let send_tick = |seq: &mut u64| {
        *seq += 1;
        Message {
            env: make_env(
                format!("tick-{}", *seq),
                "evt.scheduler.tick",
                "scheduler",
                None,
            ),
            body: json!({
                "schedule": "watch",
                "seq": *seq,
                "due": at,
                "not_after": "20270102T120500Z",
            }),
            place: Place::new("EVT", *seq),
        }
    };

    let m = send_tick(&mut seq);
    assert!(matches!(deploy.handle(&ctx, &m).await, Handled::Done));

    for key in hub.doc_keys("doc.deploy.unit.").await.unwrap() {
        let d = hub.doc_get(&key).await.unwrap().unwrap();
        let errors = c.check_value("doc.deploy.unit.v1", &d.value);
        assert!(errors.is_empty(), "{key} {errors:?}: {}", d.value);
    }

    let bridge: UnitConclusion = serde_json::from_value(
        hub.doc_get("doc.deploy.unit.bridge")
            .await
            .unwrap()
            .unwrap()
            .value,
    )
    .unwrap();
    assert_eq!(bridge.state, RollState::Rolled);
    assert_eq!(bridge.wanted.as_deref(), Some(v1));
    assert_eq!(bridge.hosts["host-a"].state, RollState::Rolled);

    let tester: UnitConclusion = serde_json::from_value(
        hub.doc_get("doc.deploy.unit.tester")
            .await
            .unwrap()
            .unwrap()
            .value,
    )
    .unwrap();
    assert_eq!(tester.state, RollState::Waiting);
    assert_eq!(tester.wanted.as_deref(), Some(v2));
    assert!(
        tester
            .reason
            .as_deref()
            .is_some_and(|r| r.contains("waiting for artifact"))
    );

    let watcher: UnitConclusion = serde_json::from_value(
        hub.doc_get("doc.deploy.unit.watcher")
            .await
            .unwrap()
            .unwrap()
            .value,
    )
    .unwrap();
    assert_eq!(watcher.state, RollState::Waiting);
    assert!(watcher.wanted.is_none());

    // Now simulate a failed build for tester (stalled) and a broken active flight for bridge (blocked).
    let mut built_body = c
        .examples("evt.builder.built.v1")
        .unwrap()
        .0
        .into_iter()
        .find(|e| e.file.ends_with("release-pass-unit.json"))
        .unwrap()
        .value["body"]
        .clone();
    built_body["id"] = json!(b2);
    built_body["purpose"] = json!("artifact");
    built_body["unit"] = json!("tester");
    built_body["head"] = json!(v2);
    built_body["version"] = json!(v2);
    built_body["status"] = json!("fail");
    let failed_build = Message {
        env: make_env(
            "built-fail-1".into(),
            "evt.builder.built",
            "builder",
            Some(v2),
        ),
        body: built_body,
        place: Place::new("EVT", seq + 1),
    };
    seq += 1;
    assert!(matches!(
        deploy.handle(&ctx, &failed_build).await,
        Handled::Done
    ));
    let (mut plan_after, rev_after) = Plan::load(hub.as_ref()).await.unwrap();
    plan_after.flight = Some(hgl_ai_deploy::flight::Flight {
        signed: hgl_ai_deploy::proto::SignedOrder {
            order: hgl_ai_deploy::proto::Order {
                id: "order-0001-a1b2c3".into(),
                operation: hgl_ai_deploy::proto::Operation {
                    unit: "bridge".into(),
                    host: "host-a".into(),
                    version: v2.into(),
                    prior: v1.into(),
                    build: b2.into(),
                },
            },
            signer: "signer".into(),
            signature: "signature".into(),
        },
        prior_build: b1.into(),
        platform: "linux-x86_64".into(),
        without: vec![],
        force: None,
        request: None,
        proof: None,
        blocked: None,
    });
    plan_after.save(hub.as_ref(), rev_after).await.unwrap();

    // Active healthy flight -> bridge is rolling.
    let m = send_tick(&mut seq);
    assert!(matches!(deploy.handle(&ctx, &m).await, Handled::Done));
    let bridge_val = hub
        .doc_get("doc.deploy.unit.bridge")
        .await
        .unwrap()
        .unwrap()
        .value;
    assert!(c.check_value("doc.deploy.unit.v1", &bridge_val).is_empty());
    let bridge: UnitConclusion = serde_json::from_value(bridge_val).unwrap();
    assert_eq!(bridge.state, RollState::Rolling);
    assert_eq!(bridge.order.as_deref(), Some("order-0001-a1b2c3"));
    assert_eq!(bridge.hosts["host-a"].state, RollState::Rolling);

    // Mark bridge broken on host-a -> bridge becomes blocked with `end` way.
    let host_doc_cur = hub
        .doc_get("doc.deploy.host.host-a")
        .await
        .unwrap()
        .unwrap();
    let broken_host = host_doc(json!({
        "bridge": unit_rec(v1, b1, "broken", Some("switch failed")),
        "tester": unit_rec(v1, b1, "idle", None),
        "watcher": unit_rec(v1, b1, "idle", None),
    }));
    hub.doc_update("doc.deploy.host.host-a", broken_host, host_doc_cur.revision)
        .await
        .unwrap();
    let m = send_tick(&mut seq);
    assert!(matches!(deploy.handle(&ctx, &m).await, Handled::Done));
    let bridge_val = hub
        .doc_get("doc.deploy.unit.bridge")
        .await
        .unwrap()
        .unwrap()
        .value;
    assert!(c.check_value("doc.deploy.unit.v1", &bridge_val).is_empty());
    let bridge: UnitConclusion = serde_json::from_value(bridge_val).unwrap();
    assert_eq!(bridge.state, RollState::Blocked);
    assert_eq!(bridge.order.as_deref(), Some("order-0001-a1b2c3"));
    assert!(
        bridge
            .way
            .as_deref()
            .is_some_and(|w| w.contains("override end order-0001-a1b2c3"))
    );

    // Clear the flight so tester runs admission and becomes stalled on the failed build.
    let (mut plan_clear, rev_clear) = Plan::load(hub.as_ref()).await.unwrap();
    plan_clear.flight = None;
    plan_clear.save(hub.as_ref(), rev_clear).await.unwrap();
    let host_doc_cur = hub
        .doc_get("doc.deploy.host.host-a")
        .await
        .unwrap()
        .unwrap();
    let healed_host = host_doc(json!({
        "bridge": unit_rec(v1, b1, "idle", None),
        "tester": unit_rec(v1, b1, "idle", None),
    }));
    hub.doc_update("doc.deploy.host.host-a", healed_host, host_doc_cur.revision)
        .await
        .unwrap();
    let m = send_tick(&mut seq);
    assert!(matches!(deploy.handle(&ctx, &m).await, Handled::Done));
    for key in hub.doc_keys("doc.deploy.unit.").await.unwrap() {
        let d = hub.doc_get(&key).await.unwrap().unwrap();
        let errors = c.check_value("doc.deploy.unit.v1", &d.value);
        assert!(errors.is_empty(), "{key} {errors:?}: {}", d.value);
    }
    let tester: UnitConclusion = serde_json::from_value(
        hub.doc_get("doc.deploy.unit.tester")
            .await
            .unwrap()
            .unwrap()
            .value,
    )
    .unwrap();
    assert_eq!(tester.state, RollState::Stalled);
    assert!(
        tester
            .reason
            .as_deref()
            .is_some_and(|r| r.contains("failed"))
    );
    // Watcher was removed from host-a and had no wanted version -> its document is retired.
    assert!(
        hub.doc_get("doc.deploy.unit.watcher")
            .await
            .unwrap()
            .is_none()
    );
}
