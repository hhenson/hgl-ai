use hgl_ai_deploy::{Deploy, Host, Options, Plan, Schemas, proto::HostKeys};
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
    for id in ["doc.deploy.host.v1", "doc.deploy.set.v1"] {
        let (ok, _) = c.examples(id).unwrap();
        assert!(!ok.is_empty());
        for e in ok {
            let mut minimal = e.value.clone();
            if id == "doc.deploy.host.v1" {
                minimal.as_object_mut().unwrap().remove("started_at");
            } else {
                minimal.as_object_mut().unwrap().remove("rehearsal");
            }
            for v in [e.value, minimal] {
                let out = if id == "doc.deploy.host.v1" {
                    json!(serde_json::from_value::<Host>(v).unwrap())
                } else {
                    let out = json!(serde_json::from_value::<Plan>(v.clone()).unwrap());
                    assert_eq!(
                        out["units"]["deploy"]["builds"],
                        v["units"]["deploy"]["builds"]
                    );
                    assert!(out.get("rehearsal").is_none());
                    out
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

#[test]
fn summary_artifacts_total_reader_bad_example_is_refused() {
    let schemas = Schemas::built().unwrap();
    let ok: serde_json::Value = serde_json::from_str(include_str!(
        "../../../contracts/builder/summary.v1.examples/ok/bounded-artifacts.json"
    ))
    .unwrap();
    schemas.check("summary.v1", &ok).unwrap();

    let bad: serde_json::Value = serde_json::from_str(include_str!(
        "../../../contracts/builder/summary.v1.examples/reader-bad/artifacts-total-not-greater.json"
    ))
    .unwrap();
    assert!(schemas.check("summary.v1", &bad).is_err());

    let mut build = bad;
    build["purpose"] = json!("artifact");
    build["unit"] = json!("deploy");
    build["head"] = json!("1111111111111111111111111111111111111111");
    build["base_sha"] = json!("2222222222222222222222222222222222222222");
    build["version"] = json!("1111111111111111111111111111111111111111");
    build["arch"] = json!("x86_64");
    build["recipe_rev"] = json!(1);
    assert!(schemas.check("doc.builder.build.v2", &build).is_err());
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
