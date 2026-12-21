use hgl_ai_kit::testing::contract;
use hgl_ai_rules::{RULES, schema};
use serde_json::{Value, json};
use std::{fs, path::Path};

#[tokio::test]
async fn service() {
    // revert.json reads revision 40. Seed a real bucket revision before
    // starting the service. The guarded edits name independent snapshots.
    contract::service(
        &["../../contracts".into()],
        Path::new("unit.toml"),
        |hub| async move {
            let value = json!({"tasks_in_hand":3});
            let mut revision = hub.doc_create(RULES, value.clone()).await?;
            for _ in 1..40 {
                revision = hub.doc_update(RULES, value.clone(), revision).await?;
            }
            assert_eq!(revision.0, 40);
            hgl_ai_rules::start(hub).await
        },
    )
    .await
    .assert_clean()
}

#[test]
fn compiled_schemas_match_every_example() {
    for (unit, id) in [
        ("rules", "doc.rules.v2"),
        ("rules", "req.rules.set.v1"),
        ("rules", "evt.rules.changed.v1"),
        ("bridge", "evt.bridge.account.v1"),
        ("scheduler", "evt.scheduler.tick.v1"),
    ] {
        for (dir, ok) in [("ok", true), ("bad", false)] {
            let root = format!("../../contracts/{unit}/{id}.examples/{dir}");
            let mut count = 0;
            for file in fs::read_dir(root).unwrap() {
                let path = file.unwrap().path();
                if path.extension().is_none_or(|e| e != "json") {
                    continue;
                }
                let v: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
                let value = if id.starts_with("doc.") {
                    &v
                } else {
                    &v["body"]
                };
                assert_eq!(schema::accepts(id, value), ok, "{}", path.display());
                count += 1;
            }
            assert!(count > 0);
        }
    }
}
