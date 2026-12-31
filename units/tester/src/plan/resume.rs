//! The original selectors still define the verdict. Only execution is narrower.
use super::*;
use crate::build::{StepStatus, Tests};
use std::collections::BTreeMap;

#[derive(Clone, Debug)]
pub(crate) struct Resume {
    pub rows: BTreeMap<String, StepStatus>,
    pub tests: Tests,
}

impl Resume {
    pub fn passed(&self, name: &str) -> bool {
        self.rows.get(name) == Some(&StepStatus::Pass)
    }
}

// A skipped dependent needs another chance too. Only the original plan can
// say which skips are permanent (trigger, train or path selection).
pub(crate) fn remaining(old: &Value) -> Option<Vec<&str>> {
    if old["status"] != "not-run"
        || old["recipe_rev"].as_u64().is_none()
        || !old["build"].is_string()
        || !old["without"].is_null()
        || old["ready_rebuild"] == true
        || old["replaced"].is_object()
        || old["tests"]["failed"].as_u64().unwrap_or(0) != 0
    {
        return None;
    }
    let rows = old["steps"].as_array()?;
    if old["total_steps"]
        .as_u64()
        .is_some_and(|n| n != rows.len() as u64)
    {
        return None;
    }
    let mut passed = false;
    let mut missing = false;
    let mut names = BTreeSet::new();
    let mut left = Vec::new();
    for row in rows {
        let name = row["name"].as_str()?;
        if !row["changed_paths"].is_null() || !names.insert(name) || !crate::recipe::name_ok(name) {
            return None;
        }
        match row["status"].as_str()? {
            "pass" => passed = true,
            "not-run" => {
                missing = true;
                left.push(name);
            }
            "skipped" => {
                if row["trigger_skip"].is_null() && row["selection"] != "unrelated" {
                    left.push(name);
                }
            }
            _ => return None,
        }
    }
    (passed && missing).then_some(left)
}

pub(crate) async fn load(h: &dyn Hub, r: &Value, rev: u64) -> Result<Option<Resume>> {
    let Some(left) = r.get("retry_steps") else {
        return Ok(None);
    };
    let id = field(r, "retry_of")?;
    crate::build::check_build_id(id)?;
    let old = h
        .doc_get(&format!("{}{id}", crate::service::PREFIX))
        .await?
        .context("missing retry source")?
        .value;
    ensure!(
        r["automatic_retry"] == true
            && old["id"] == id
            && old["recipe_rev"] == rev
            && [
                "repo",
                "unit",
                "build",
                "builder",
                "version",
                "base_sha",
                "replaces",
                "head",
                "tree",
                "platform",
                "arch",
                "kind",
                "purpose",
                "asked",
                "times",
                "worktree_trigger",
                "test_plan",
                "full"
            ]
            .iter()
            .all(|k| r[k] == old[k])
            && remaining(&old).is_some_and(|names| json!(names) == *left),
        "retry source or recipe changed"
    );
    let mut rows = BTreeMap::new();
    for row in old["steps"].as_array().context("missing retry steps")? {
        rows.insert(
            field(row, "name")?.to_owned(),
            serde_json::from_value(row["status"].clone())?,
        );
    }
    let tests = old
        .get("tests")
        .cloned()
        .map(serde_json::from_value)
        .transpose()?
        .unwrap_or_default();
    Ok(Some(Resume { rows, tests }))
}

#[test]
fn blocked_dependents_wait_again_and_planned_skips_stay_out() {
    let mut old = json!({"build":"build","recipe_rev":7,"status":"not-run","steps":[
        {"name":"done","status":"pass"},
        {"name":"missing","status":"not-run"},
        {"name":"dependent","status":"skipped","selection":"full"},
        {"name":"train","status":"skipped","trigger_skip":"trigger-mismatch"},
        {"name":"other","status":"skipped","selection":"unrelated"}
    ]});
    assert_eq!(remaining(&old).unwrap(), ["missing", "dependent"]);
    old["steps"][1]["status"] = "fail".into();
    assert_eq!(remaining(&old), None);
    old["steps"][1]["status"] = "not-run".into();
    old["steps"][1]["name"] = "done".into();
    assert_eq!(remaining(&old), None);
}
