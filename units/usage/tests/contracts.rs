//! Contract tests for `units/usage/` against `contracts/`.

use std::{
    fs, io,
    path::{Path, PathBuf},
    sync::Arc,
};

use futures::StreamExt;
use hgl_ai_kit::{
    Ctx, Draft, Handled, Hub, Reply, Unit,
    command::{self as kit_cmd, EXIT_FAIL, WithValue, exit_code_for},
    hub::memory::MemoryHub,
    testing::{contract, hub_process::OwnedDir, schema::Schemas},
};
use hgl_ai_usage::{QuotaRefusal, UsageRecord, UsageService, command, program, schema, spent};
use serde_json::{Value, json};

#[path = "support/inputs.rs"]
mod inputs;
use inputs::CONTRACTS;

const UNITS: [&str; 6] = ["common", "bridge", "forge", "lander", "roles", "usage"];

/// The kit's player reads a directory: the contracts of `UNITS` and the unit's manifest in one.
fn staged() -> OwnedDir {
    let dir = OwnedDir::new("usage-contracts").unwrap();
    let of_units = |name: &str| {
        UNITS
            .iter()
            .any(|unit| name.split('/').next() == Some(unit))
    };
    for (name, text) in CONTRACTS.iter().filter(|(name, _)| of_units(name)) {
        let path = dir.path().join("contracts").join(name);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, text).unwrap();
    }
    fs::write(dir.path().join("unit.toml"), include_str!("../unit.toml")).unwrap();
    dir
}

fn roots(staged: &Path) -> Vec<PathBuf> {
    UNITS.map(|name| staged.join("contracts").join(name)).into()
}

fn example(path: &str) -> Value {
    serde_json::from_str(&CONTRACTS[path]).unwrap()
}

/// Each example in `dir`, by its path.
fn examples(dir: &str) -> impl Iterator<Item = (&'static String, Value)> {
    let found = CONTRACTS
        .iter()
        .filter(move |(name, _)| name.starts_with(dir));
    found.map(|(name, text)| (name, serde_json::from_str(text).unwrap()))
}

#[tokio::test]
async fn service() {
    let reading = example("usage/doc.usage.account.v1.examples/ok/reading.json");
    let dir = staged();
    let unit = dir.path().join("unit.toml");
    contract::service(&roots(dir.path()), &unit, |hub| async move {
        hub.doc_create("doc.usage.account.codex.0a1b2c3d4e5f", reading)
            .await?;
        hgl_ai_usage::start(hub).await
    })
    .await
    .assert_clean();
}

#[test]
fn doc_usage_account_examples_round_trip_and_match_schema() {
    let dir = staged();
    let mut schemas = Schemas::new(&roots(dir.path()));
    let schema = dir
        .path()
        .join("contracts/usage/doc.usage.account.v1.schema.json");
    let mut ok_count = 0;
    for (name, val) in examples("usage/doc.usage.account.v1.examples/ok/") {
        assert!(
            schema::accepts("doc.usage.account.v1", &val),
            "schema.rs rejected {name}"
        );
        let rec: UsageRecord = serde_json::from_value(val).unwrap();
        rec.validate()
            .unwrap_or_else(|e| panic!("validate() rejected {name}: {e}"));
        let back = serde_json::to_value(&rec).unwrap();
        let errors = schemas.validate(&schema, &back);
        assert!(errors.is_empty(), "{name}: {errors:?}");
        ok_count += 1;
    }
    assert!(ok_count > 0);

    let mut bad_count = 0;
    for (name, val) in examples("usage/doc.usage.account.v1.examples/bad/") {
        let accepted = schema::accepts("doc.usage.account.v1", &val)
            && serde_json::from_value::<UsageRecord>(val)
                .ok()
                .is_some_and(|r| r.validate().is_ok());
        assert!(!accepted, "expected rejection for {name}");
        bad_count += 1;
    }
    assert!(bad_count > 0);
}

/// The unit judges what it writes by the schema that is built in.
#[test]
fn doc_usage_seat_examples_are_judged_as_marked() {
    for (dir, fits) in [("ok", true), ("bad", false)] {
        let mut count = 0;
        for (name, val) in examples(&format!("usage/doc.usage.seat.v1.examples/{dir}/")) {
            assert_eq!(schema::accepts("doc.usage.seat.v1", &val), fits, "{name}");
            count += 1;
        }
        assert!(count > 0);
    }
}

/// `record.v1`, `doc.usage.model.v1`, and `doc.usage.host.v1` examples match the built-in schemas.
#[test]
fn doc_usage_model_host_and_record_examples_are_judged_as_marked() {
    for id in ["record.v1", "doc.usage.model.v1", "doc.usage.host.v1"] {
        for (dir, fits) in [("ok", true), ("bad", false)] {
            let mut count = 0;
            for (name, val) in examples(&format!("usage/{id}.examples/{dir}/")) {
                assert_eq!(schema::accepts(id, &val), fits, "{id} {name}");
                count += 1;
            }
            assert!(count > 0, "{id} {dir}");
        }
    }
}

#[test]
fn doc_usage_cost_examples_are_judged_as_marked() {
    for (dir, fits) in [("ok", true), ("bad", false)] {
        let mut count = 0;
        for (name, val) in examples(&format!("usage/doc.usage.cost.v1.examples/{dir}/")) {
            assert_eq!(schema::accepts("doc.usage.cost.v1", &val), fits, "{name}");
            count += 1;
        }
        assert!(count > 0);
    }
}

#[test]
fn evt_usage_spent_examples_round_trip_and_match_schema() {
    let dir = staged();
    let mut schemas = Schemas::new(&roots(dir.path()));
    let schema = dir
        .path()
        .join("contracts/usage/evt.usage.spent.v1.schema.json");
    let mut ok_count = 0;
    for (name, val) in examples("usage/evt.usage.spent.v1.examples/ok/") {
        let body = &val["body"];
        assert!(
            schema::accepts("evt.usage.spent.v1", body),
            "schema.rs rejected {name}"
        );
        let refusal: QuotaRefusal = serde_json::from_value(body.clone()).unwrap();
        refusal
            .validate()
            .unwrap_or_else(|e| panic!("validate() rejected {name}: {e}"));
        let back = serde_json::to_value(&refusal).unwrap();
        let errors = schemas.validate(&schema, &back);
        assert!(errors.is_empty(), "{name}: {errors:?}");
        ok_count += 1;
    }
    assert!(ok_count > 0);

    let mut bad_count = 0;
    for (name, val) in examples("usage/evt.usage.spent.v1.examples/bad/") {
        let body = &val["body"];
        let accepted = schema::accepts("evt.usage.spent.v1", body)
            && serde_json::from_value::<QuotaRefusal>(body.clone())
                .ok()
                .is_some_and(|r| r.validate().is_ok());
        assert!(!accepted, "expected rejection for {name}");
        bad_count += 1;
    }
    assert!(bad_count > 0);
}

#[tokio::test]
async fn published_evt_usage_spent_matches_contract_schema() {
    let dir = staged();
    let root = dir.path().join("contracts");
    let mut schemas = Schemas::new(&roots(dir.path()));
    let (bus, _) = MemoryHub::scripted();
    bus.unit("bridge", "bridge", true);
    let bridge = bus.connect("bridge.host-a");
    let usage = bus.connect("usage");
    let ctx = Ctx {
        unit: "usage".into(),
        hub: Arc::new(usage.clone()),
    };
    let svc = UsageService::default();

    let account = example("bridge/evt.bridge.account.v1.examples/ok/spent.json");
    let draft = Draft::new("evt.bridge.account", account["body"].clone());
    bridge.publish(draft.id("acct-1")).await.unwrap();
    let acct_msg = usage.fetch("acct-1").await.unwrap().unwrap();
    assert_eq!(svc.handle(&ctx, &acct_msg).await, Handled::Done);

    let mut turn = example("bridge/evt.bridge.turn.v2.examples/ok/failed.json")["body"].clone();
    turn["outcome"] = json!("quota");
    turn["ending"] = json!({"kind": "allowance-spent"});
    turn["account"] = json!("claude-a");
    let draft = Draft::new("evt.bridge.turn", turn).v(3);
    bridge.publish(draft.id("turn-spent")).await.unwrap();
    let turn_msg = usage.fetch("turn-spent").await.unwrap().unwrap();
    assert_eq!(svc.handle(&ctx, &turn_msg).await, Handled::Done);

    let id = spent::event_id(
        "20261219T120000Z-host-a-impl-demo-16-1-1",
        "20261219T123700Z",
    );
    let published = usage.fetch(&id).await.unwrap().unwrap();
    let wire = published.to_json();
    let env_schema = root.join("common/envelope.v1.schema.json");
    let env_errors = schemas.validate(&env_schema, &wire["env"]);
    assert!(env_errors.is_empty(), "{env_errors:?}");
    let body_schema = root.join("usage/evt.usage.spent.v1.schema.json");
    let body_errors = schemas.validate(&body_schema, &wire["body"]);
    assert!(body_errors.is_empty(), "{body_errors:?}");
}

/// hgl-ai#2986: what `hgl-ai usage override` sends for each way matches the contract that
/// names it, with the reason, the thread and the id as typed.
#[tokio::test]
async fn override_requests_match_their_contracts() {
    let dir = staged();
    let root = dir.path().join("contracts");
    let mut schemas = Schemas::new(&roots(dir.path()));
    let (bus, _) = MemoryHub::scripted();
    bus.only("req.usage.override", &["operator"]);
    let (op, usage) = (bus.connect("operator"), bus.connect("usage"));
    let mut requests = usage.requests("usage").await.unwrap();
    for (way, item, figures, contract) in [
        (
            "rewrite",
            "codex.0a1b2c3d4e5f",
            "--bucket all 5h 0 20261218T200000Z --bucket all week 40.5 20261221T000000Z",
            "usage/override.usage.v1",
        ),
        ("skip", "evt-1", "", "common/override.v1"),
        ("unskip", "evt-1", "", "common/override.v1"),
    ] {
        let id = format!("ov-{way}");
        let mut args: Vec<String> = ["override", way, item].map(str::to_owned).into();
        args.extend(figures.split_whitespace().map(str::to_owned));
        args.extend(["--thread", "th-1", "--id", &id, "--reason"].map(str::to_owned));
        args.push("the probe read a stale page".into());
        let answer = async {
            let delivery = requests.next().await.unwrap().unwrap();
            let request = delivery.message.clone().unwrap();
            let reply = Reply::refused("not now").body(&request.env.id);
            usage.answer(&request, reply).await.unwrap();
            delivery.ack().await.unwrap();
            request
        };
        let (sent, request) = tokio::join!(command::run(&op, &args), answer);
        assert_eq!((request.env.id.as_str(), request.env.v), (id.as_str(), 1));
        assert_eq!(request.env.sender, "operator");
        assert_eq!(request.body["way"], way);
        assert_eq!(request.body["thread"], "th-1");
        assert_eq!(request.body["reason"], "the probe read a stale page");
        let schema = root.join(format!("{contract}.schema.json"));
        let errors = schemas.validate(&schema, &request.body);
        assert!(errors.is_empty(), "{way}: {errors:?}");
        // A refusal is a failure that gives its reason, and the reply with --json.
        let refused = sent.unwrap_err();
        assert_eq!(exit_code_for(&refused), 1);
        assert!(format!("{refused:#}").contains("refused: not now"));
        let value = &refused.downcast_ref::<WithValue>().unwrap().value;
        assert_eq!(value["state"], "refused");
    }
}

#[test]
fn usage_health_json_matches_health_v1_schema() {
    let dir = staged();
    let mut schemas = Schemas::new(&roots(dir.path()));
    let health_schema = dir.path().join("contracts/common/health.v1.schema.json");

    let cred = dir.path().join("usage.nk");
    fs::write(&cred, "SUAA-placeholder").unwrap();
    let host = dir.path().join("host.toml");
    fs::write(
        &host,
        format!(
            "[usage]\nseat_days = 92\n[usage.hub]\nurl = \"nats://127.0.0.1:1\"\n\
             credential = {cred:?}\n"
        ),
    )
    .unwrap();

    let call = |args: &[&str]| {
        let host_str = host.to_str().unwrap().to_owned();
        let mut argv = vec!["--host-file".to_owned(), host_str];
        argv.extend(args.iter().map(|s| (*s).to_owned()));
        let (mut out, mut err) = (Vec::new(), Vec::new());
        let code = kit_cmd::run(&program::Usage, &argv, &mut io::empty(), &mut out, &mut err);
        (code, String::from_utf8(out).unwrap())
    };

    for args in [
        &["health", "--json"][..],
        &["usage", "health", "--json"][..],
    ] {
        let (code, out) = call(args);
        assert_eq!(code, 0, "{args:?}: {out}");
        let val: Value = serde_json::from_str(&out).unwrap();
        let errors = schemas.validate(&health_schema, &val);
        assert!(errors.is_empty(), "{args:?}: {errors:?}");
    }

    // Failing health output also conforms to health.v1.
    let missing_cred = dir.path().join("missing.nk");
    fs::write(
        &host,
        format!(
            "[usage]\nseat_days = 367\n[usage.hub]\nurl = \"nats://127.0.0.1:1\"\n\
             credential = {missing_cred:?}\n"
        ),
    )
    .unwrap();
    for args in [
        &["health", "--json"][..],
        &["usage", "health", "--json"][..],
    ] {
        let (code, out) = call(args);
        assert_eq!(code, EXIT_FAIL, "{args:?}: {out}");
        let val: Value = serde_json::from_str(&out).unwrap();
        let errors = schemas.validate(&health_schema, &val);
        assert!(errors.is_empty(), "{args:?}: {errors:?}");
    }
}
