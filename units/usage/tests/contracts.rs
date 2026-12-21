//! Contract tests for `units/usage/` against `contracts/`.

use std::path::{Path, PathBuf};

use hgl_ai_kit::testing::{contract, schema::Schemas};
use hgl_ai_usage::{UsageRecord, schema};
use serde_json::Value;

fn roots() -> Vec<PathBuf> {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../contracts");
    ["common", "bridge", "usage"]
        .into_iter()
        .map(|name| root.join(name))
        .collect()
}

fn example(path: &str) -> Value {
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../contracts")
        .join(path);
    serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap()
}

#[tokio::test]
async fn service() {
    let reading = example("usage/doc.usage.account.v1.examples/ok/reading.json");
    contract::service(&roots(), Path::new("unit.toml"), |hub| async move {
        hub.doc_create("doc.usage.account.codex.0a1b2c3d4e5f", reading)
            .await?;
        hgl_ai_usage::start(hub).await
    })
    .await
    .assert_clean();
}

#[test]
fn doc_usage_account_examples_round_trip_and_match_schema() {
    let roots = roots();
    let mut schemas = Schemas::new(&roots);
    let schema_path = Path::new("../../contracts/usage/doc.usage.account.v1.schema.json");
    let ok_dir = Path::new("../../contracts/usage/doc.usage.account.v1.examples/ok");
    let mut ok_count = 0;
    for entry in std::fs::read_dir(ok_dir).unwrap() {
        let path = entry.unwrap().path();
        if path.extension().is_none_or(|e| e != "json") {
            continue;
        }
        let val: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        assert!(
            schema::accepts("doc.usage.account.v1", &val),
            "schema.rs rejected {}",
            path.display()
        );
        let rec: UsageRecord = serde_json::from_value(val).unwrap();
        rec.validate().unwrap_or_else(|e| {
            panic!("validate() rejected {}: {e}", path.display());
        });
        let back = serde_json::to_value(&rec).unwrap();
        let errors = schemas.validate(schema_path, &back);
        assert!(errors.is_empty(), "{}: {errors:?}", path.display());
        ok_count += 1;
    }
    assert!(ok_count > 0);

    let bad_dir = Path::new("../../contracts/usage/doc.usage.account.v1.examples/bad");
    let mut bad_count = 0;
    for entry in std::fs::read_dir(bad_dir).unwrap() {
        let path = entry.unwrap().path();
        if path.extension().is_none_or(|e| e != "json") {
            continue;
        }
        let val: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        let accepted = schema::accepts("doc.usage.account.v1", &val)
            && serde_json::from_value::<UsageRecord>(val)
                .ok()
                .is_some_and(|r| r.validate().is_ok());
        assert!(!accepted, "expected rejection for {}", path.display());
        bad_count += 1;
    }
    assert!(bad_count > 0);
}
