use hgl_ai_kit::testing::{contract, hub_process::OwnedDir};
use hgl_ai_rules::{RULES, runbook::revision_key, schema};
use serde_json::{Value, json};
use std::fs;

#[path = "support/inputs.rs"]
mod inputs;
use inputs::CONTRACTS;

/// The kit's player reads a directory: the contracts and the unit's manifest in one.
fn staged() -> OwnedDir {
    let dir = OwnedDir::new("rules-contracts").unwrap();
    for (name, text) in CONTRACTS.iter() {
        let path = dir.path().join("contracts").join(name);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        // An example is never changed, and three name the owner's channel of before
        // hgl-ai#3965. Unit owner has its place.
        let text = match name.starts_with("rules/req.rules.set.v1.examples/ok/")
            || name.starts_with("rules/req.rules.set.v2.examples/ok/")
        {
            true => text.replace(r#""sender": "console""#, r#""sender": "owner""#),
            false => text.clone(),
        };
        fs::write(path, text).unwrap();
    }
    fs::write(dir.path().join("unit.toml"), include_str!("../unit.toml")).unwrap();
    dir
}

#[tokio::test]
async fn service() {
    // Both versions of revert.json read revision 40. Keep its archive
    // available even after the other examples fill the bucket's history.
    let dir = staged();
    contract::service(
        &[dir.path().join("contracts")],
        &dir.path().join("unit.toml"),
        |hub| async move {
            let value = json!({"tasks_in_hand":3});
            let mut revision = hub.doc_create(RULES, value.clone()).await?;
            for _ in 1..40 {
                revision = hub.doc_update(RULES, value.clone(), revision).await?;
            }
            assert_eq!(revision.0, 40);
            hub.doc_create(&revision_key(revision.0), json!({"document":value}))
                .await?;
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
        ("rules", "req.rules.set.v2"),
        ("rules", "evt.rules.changed.v1"),
        ("rules", "evt.rules.changed.v2"),
        ("bridge", "evt.bridge.account.v1"),
        ("scheduler", "evt.scheduler.tick.v1"),
        ("owner", "doc.owner.thread.v1"),
    ] {
        for (dir, ok) in [("ok", true), ("bad", false)] {
            let dir = format!("{unit}/{id}.examples/{dir}/");
            let mut count = 0;
            for (name, text) in CONTRACTS.iter().filter(|(name, _)| name.starts_with(&dir)) {
                let v: Value = serde_json::from_str(text).unwrap();
                let value = if id.starts_with("doc.") {
                    &v
                } else {
                    &v["body"]
                };
                assert_eq!(schema::accepts(id, value), ok, "{name}");
                count += 1;
            }
            assert!(count > 0);
        }
    }
}

#[test]
fn health_output_matches_health_v1_schema() {
    let dir = staged();
    let roots = [dir.path().join("contracts")];
    let cred = dir.path().join("rules.nk");
    fs::write(&cred, "seed").unwrap();
    let host = dir.path().join("host.toml");
    let cred_toml = serde_json::to_string(&cred.display().to_string()).unwrap();
    let config = format!(
        "[rules.hub]\nurl = \"nats://hub.example.invalid:4222\"\ncredential = {cred_toml}\n"
    );
    fs::write(&host, config).unwrap();
    let host_str = host.to_str().unwrap().to_owned();

    let forms: [&[&str]; 2] = [&["rules", "health", "--json"], &["health", "--json"]];
    for words in forms {
        let mut argv = vec!["--host-file".to_owned(), host_str.clone()];
        argv.extend(words.iter().map(|s| (*s).to_owned()));
        let mut out = Vec::new();
        let code = hgl_ai_kit::command::run(
            &hgl_ai_rules::health::Rules,
            &argv,
            &mut std::io::empty(),
            &mut out,
            &mut std::io::sink(),
        );
        assert_eq!(code, 0, "{words:?}");
        let result: Value = serde_json::from_slice(&out).unwrap();
        let errors = contract::check(&roots, "health.v1", &result);
        assert!(errors.is_empty(), "{words:?}: {errors:?}\n{result}");
        assert_eq!(result["unit"], "rules");
    }

    // Bad settings still emit valid health.v1 JSON with exit 1.
    fs::write(&host, "[rules]\n").unwrap();
    let argv = [
        "--host-file".to_owned(),
        host_str,
        "rules".to_owned(),
        "health".to_owned(),
        "--json".to_owned(),
    ];
    let mut out = Vec::new();
    let code = hgl_ai_kit::command::run(
        &hgl_ai_rules::health::Rules,
        &argv,
        &mut std::io::empty(),
        &mut out,
        &mut std::io::sink(),
    );
    assert_eq!(code, 1);
    let result: Value = serde_json::from_slice(&out).unwrap();
    let errors = contract::check(&roots, "health.v1", &result);
    assert!(errors.is_empty(), "{errors:?}\n{result}");
    assert_eq!(result["checks"][0]["name"], "settings");
    assert_eq!(result["checks"][0]["level"], "fail");
}
