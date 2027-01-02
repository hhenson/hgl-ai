//! Contract tests for `units/console/` against `contracts/`.
use std::{fs, path::PathBuf};

use hgl_ai_console::{feed, schema, way};
use hgl_ai_kit::testing::{contract, hub_process::OwnedDir, schema::Schemas};

#[path = "support/inputs.rs"]
mod inputs;
use inputs::CONTRACTS;

/// The kit's player reads a directory: the contracts and the unit's manifest in one.
fn staged() -> (OwnedDir, Vec<PathBuf>, PathBuf) {
    let dir = OwnedDir::new("console-contracts").unwrap();
    let mut roots = Vec::new();
    for (name, text) in CONTRACTS.iter() {
        let path = dir.path().join("contracts").join(name);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, text).unwrap();
        let root = (dir.path().join("contracts")).join(name.split('/').next().unwrap());
        if root.is_dir() && !roots.contains(&root) {
            roots.push(root);
        }
    }
    let unit = dir.path().join("unit.toml");
    fs::write(&unit, include_str!("../unit.toml")).unwrap();
    (dir, roots, unit)
}

/// "When a version goes" in `contracts/README.md`.
#[test]
fn the_unit_names_at_most_two_versions_of_a_contract() {
    let unit: toml::Table = toml::from_str(include_str!("../unit.toml")).unwrap();
    for list in ["provides", "consumes"] {
        let mut versions = std::collections::BTreeMap::<_, Vec<_>>::new();
        for id in unit[list].as_array().unwrap() {
            let (name, version) = id.as_str().unwrap().rsplit_once('.').unwrap();
            versions.entry(name).or_default().push(version);
        }
        versions.retain(|_, v| v.len() > 2);
        assert!(versions.is_empty(), "{list}: {versions:?}");
    }
}

const HOSTS: &str = "doc.state.host.";

/// Check the published examples, treating rows dropped by the reader as invalid input.
#[tokio::test]
async fn the_documents() {
    let (_dir, roots, unit) = staged();
    let mut report = contract::documents(&roots, &unit, |hub, name| async move {
        let of = |id: &str| name.starts_with(&format!("{}.", id.rsplit_once('.').unwrap().0));
        let common = name
            .contains(".alive.")
            .then_some("alive.v1")
            .or_else(|| name.contains(".wait.").then_some("wait.v1"));
        let doc = hub.doc_get(&name).await.map_err(|e| e.to_string())?;
        let value = doc.ok_or("not there")?.value;
        // A build or a run of a fixed main has its own version.
        let contract = (feed::sources().map(|s| (s.contract, s.contract_of(&value))))
            .chain([(feed::TIMELINE, feed::TIMELINE)])
            .find(|(id, _)| common.map_or_else(|| of(id), |c| *id == c))
            .ok_or("no such document")?
            .1;
        let rows = (contract == "doc.state.usual.v1").then(|| value["rows"].clone());
        // Of two versions: as the page is given it.
        if let Some(hosts) = feed::sources().find(|s| s.of == HOSTS && s.contract == contract) {
            return match hosts.read(value)? {
                Some(_) => Ok(()),
                None => Err("not shown".into()),
            };
        }
        let read = feed::read(contract, value)?;
        if rows.is_some_and(|rows| rows != read["rows"]) {
            return Err("malformed usual rows".into());
        }
        Ok(())
    })
    .await;
    // Bad as v2 and good as v1. No document says its version, so these two are read as v1.
    for file in ["main-with-string-user", "task-with-forged-seat"] {
        let of_v1 = |finding: &String| {
            finding.contains("doc.state.host.v2")
                && finding.contains(&format!("{file}.json: the unit reads "))
        };
        let found = report.findings.len();
        report.findings.retain(|finding| !of_v1(finding));
        assert_eq!(report.findings.len() + 1, found, "{file}");
    }
    report.assert_clean();
    assert!(report.played.len() > 40, "{:?}", report.played);
}

/// The page offers each role that a line can be for, and no other.
#[test]
fn the_page_knows_whom_a_line_can_be_for() {
    let model = include_str!("../web/model.js");
    let list = model.split_once("export const FOR = ").unwrap().1;
    let mut page: Vec<String> = serde_json::from_str(list.split_once(';').unwrap().0).unwrap();
    let rules: serde_json::Value =
        serde_json::from_str(&CONTRACTS["rules/doc.rules.v2.schema.json"]).unwrap();
    let line = &rules["properties"]["ways"]["additionalProperties"]["properties"];
    let known = line["roles"]["items"]["enum"].clone();
    let mut known: Vec<String> = serde_json::from_value(known).unwrap();
    page.sort();
    known.sort();
    assert_eq!(page, known);
    assert!(model.contains(&format!("MOST_CHARS = {};", line["text"]["maxLength"])));
}

/// The page has words for each act that unit owner counts, and for no other.
#[test]
fn the_page_knows_each_act_of_the_deputy() {
    let model = include_str!("../web/model.js");
    let list = model.split_once("export const POWERS = {\n").unwrap().1;
    let list = list.split_once("\n};").unwrap().0;
    let page: Vec<&str> = (list.lines())
        .map(|line| line.trim().split_once(':').unwrap().0)
        .collect();
    let acts: serde_json::Value =
        serde_json::from_str(&CONTRACTS["owner/doc.owner.acts.v1.schema.json"]).unwrap();
    let act = &acts["properties"]["rows"]["items"]["properties"]["act"];
    assert_eq!(serde_json::json!(page), act["enum"]);
}

/// The page has words for each cause why an account gets no work, and for no other.
#[test]
fn the_page_knows_each_cause_of_an_account() {
    let model = include_str!("../web/model.js");
    let list = model.split_once("export const CAUSES = {\n").unwrap().1;
    let list = list.split_once("\n};").unwrap().0;
    let page: Vec<&str> = (list.lines())
        .map(|line| line.trim().split_once(':').unwrap().0.trim_matches('"'))
        .collect();
    let schema = &CONTRACTS["coordinator/doc.coordinator.accounts.v1.schema.json"];
    let accounts: serde_json::Value = serde_json::from_str(schema).unwrap();
    let props = &accounts["properties"]["accounts"]["additionalProperties"]["properties"];
    let cause = &props["cause"]["enum"];
    let model_cause = &props["models"]["additionalProperties"]["properties"]["cause"]["enum"];
    assert_eq!(serde_json::json!(page), *cause);
    assert_eq!(serde_json::json!(page), *model_cause);
}

/// The search that is sent for a reader, and what unit owner gives.
#[test]
fn a_search_and_its_result() {
    for id in ["req.owner.find.v1", "find-result.v1"] {
        let mut played = [0, 0];
        for (name, text) in CONTRACTS.iter() {
            let Some(example) = name.strip_prefix(&format!("owner/{id}.examples/")) else {
                continue;
            };
            let good = example.starts_with("ok/");
            let mut value: serde_json::Value = serde_json::from_str(text).unwrap();
            // An example of a request is the whole message.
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

/// Every published `wait.v1` example: `ok` passes, `bad` and `reader-bad` are refused.
#[test]
fn wait_records_match_their_contract() {
    let source = feed::sources()
        .find(|s| s.of == "doc.coordinator.wait.")
        .expect("coordinator wait source");
    let mut played = [0, 0, 0];
    for (name, text) in CONTRACTS.iter() {
        let Some(example) = name.strip_prefix("common/wait.v1.examples/") else {
            continue;
        };
        let value: serde_json::Value = serde_json::from_str(text).unwrap();
        let (good, bucket) = if example.starts_with("ok/") {
            (true, 0)
        } else if example.starts_with("bad/") {
            (false, 1)
        } else if example.starts_with("reader-bad/") {
            (false, 2)
        } else {
            continue;
        };
        assert_eq!(feed::read("wait.v1", value.clone()).is_ok(), good, "{name}");
        assert_eq!(source.read(value).is_ok(), good, "{name}");
        played[bucket] += 1;
    }
    assert!(
        played.iter().all(|n| *n > 0),
        "wait.v1 examples: {played:?}"
    );
}
