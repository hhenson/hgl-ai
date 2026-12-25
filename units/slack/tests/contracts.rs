//! Contract tests for `units/slack/` against `contracts/`.

use std::{fs, path::PathBuf};

use hgl_ai_kit::testing::{contract, hub_process::OwnedDir, schema::Schemas};
use hgl_ai_slack::{read_document, schema, service, settings::Slack, way};

#[path = "support/inputs.rs"]
mod inputs;
use inputs::CONTRACTS;

/// The kit's player reads a directory: the contracts and the unit's manifest in one.
fn staged() -> (OwnedDir, Vec<PathBuf>, PathBuf) {
    let dir = OwnedDir::new("slack-contracts").unwrap();
    let mut roots = Vec::new();
    for (name, text) in CONTRACTS.iter() {
        let path = dir.path().join("contracts").join(name);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, text).unwrap();
        let root = dir
            .path()
            .join("contracts")
            .join(name.split('/').next().unwrap());
        if root.is_dir() && !roots.contains(&root) {
            roots.push(root);
        }
    }
    let unit = dir.path().join("unit.toml");
    fs::write(&unit, include_str!("../unit.toml")).unwrap();
    (dir, roots, unit)
}

fn test_settings() -> Slack {
    toml::from_str(
        "team='TQA'\nchannel='CQA'\nuser='UOWNER'\nhandle='Owner'\n\
         api_base='https://api.example.test'\npermalink_origins=['.example.test']\n",
    )
    .unwrap()
}

/// Every good example of every document that the unit consumes is accepted and every bad
/// one is refused.
#[tokio::test]
async fn the_documents() {
    let (_dir, roots, unit) = staged();
    let report = contract::documents(&roots, &unit, |hub, name| async move {
        let contract = if name.starts_with("doc.owner.thread.") {
            "doc.owner.thread.v1"
        } else if name == "doc.notifier.report" || name.starts_with("doc.notifier.report.") {
            "doc.notifier.report.v1"
        } else if name.starts_with("doc.rules.") {
            "doc.rules.v2"
        } else {
            return Err(format!("no such document {name}"));
        };
        let doc = hub.doc_get(&name).await.map_err(|e| e.to_string())?;
        read_document(contract, &doc.ok_or("not there")?.value)
    })
    .await;
    report.assert_clean();
    assert!(report.played.len() >= 10, "{:?}", report.played);
}

/// The service answers `req.slack.health` and `req.slack.override` and reads only what
/// its `unit.toml` consumes.
#[tokio::test]
async fn the_service_answers_health_and_override() {
    let (_dir, roots, unit) = staged();
    let report = contract::service(&roots, &unit, |hub| async move {
        let (running, _runner) = service::start(hub, test_settings(), None).await?;
        Ok(running)
    })
    .await;
    report.assert_clean();
}

/// Every `ok` and `bad` example of the requests and reply value that the unit consumes
/// matches its compiled-in schema checker.
#[test]
fn requests_and_find_result_match_their_contracts() {
    for id in ["req.owner.answer.v2", "req.owner.find.v1", "find-result.v1"] {
        let mut played = [0, 0];
        for (name, text) in CONTRACTS.iter() {
            let Some(example) = name.strip_prefix(&format!("owner/{id}.examples/")) else {
                continue;
            };
            let good = example.starts_with("ok/");
            let mut value: serde_json::Value = serde_json::from_str(text).unwrap();
            if id.starts_with("req.") {
                value = value["body"].take();
            }
            assert_eq!(schema::accepts(id, &value), good, "{name}");
            played[usize::from(good)] += 1;
        }
        assert!(played.iter().all(|n| *n > 0), "{id}: {played:?}");
    }
}

#[test]
fn the_ways_match_their_contract() {
    let (dir, roots, _) = staged();
    let mut schemas = Schemas::new(&roots);
    let schema = dir.path().join("contracts/common/override.v1.schema.json");
    for way in ["skip", "unskip"] {
        let order = way::parse(&[way, "evt-1", "--thread", "q-1", "--reason", "it is stuck"]);
        let errors = schemas.validate(&schema, order.unwrap().body());
        assert!(errors.is_empty(), "{way}: {errors:?}");
    }
    for bad in [
        &["skip"][..],
        &["skip", "evt-1"],
        &["skip", "evt-1", "--reason", " "],
        &["merge", "evt-1", "--reason", "r"],
        &["skip", "evt-1", "--reason", "r", "--id", "a b"],
    ] {
        assert!(way::parse(bad).is_err(), "{bad:?}");
    }
}
