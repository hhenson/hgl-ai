//! The original selectors still define the verdict. Only execution is narrower.
use super::*;
use crate::build::{StepStatus, StepSummary};
use std::collections::BTreeMap;

#[derive(Clone, Debug)]
pub(crate) struct Resume {
    pub rows: BTreeMap<String, StepSummary>,
}

impl Resume {
    pub fn passed(&self, name: &str) -> bool {
        self.rows
            .get(name)
            .is_some_and(|row| row.status == StepStatus::Pass)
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

// Fetch failures and other attempts that never scheduled a step have no
// new evidence. Keep the request and follow their direct links at execution.
pub(crate) fn unscheduled(r: &Value) -> bool {
    r["status"] == "not-run"
        && r["automatic_retry"] == true
        && r["retry_steps"].is_array()
        && r["steps"].as_array().is_some_and(Vec::is_empty)
        && r["ready_rebuild"] != true
        && r["replaced"].is_null()
}

pub(crate) async fn load(h: &dyn Hub, r: &Value, rev: u64) -> Result<Option<Resume>> {
    let Some(left) = r.get("retry_steps") else {
        return Ok(None);
    };
    ensure!(r["automatic_retry"] == true, "unexpected partial retry");
    let mut parent = field(r, "retry_of")?.to_owned();
    let mut seen = BTreeSet::from([field(r, "id")?.to_owned()]);
    loop {
        crate::build::check_build_id(&parent)?;
        ensure!(seen.insert(parent.clone()), "cyclic retry chain");
        let old = h
            .doc_get(&format!("{}{parent}", crate::service::PREFIX))
            .await?
            .context("missing retry source")?
            .value;
        let scope = [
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
            "full",
        ];
        ensure!(
            old["id"] == parent && scope.iter().all(|k| r[k] == old[k]),
            "retry source changed"
        );
        if unscheduled(&old) {
            ensure!(
                old["retry_steps"] == *left
                    && (old["recipe_rev"].is_null() || old["recipe_rev"] == rev),
                "intermediate retry changed"
            );
            parent = field(&old, "retry_of")?.to_owned();
            continue;
        }
        ensure!(
            old["recipe_rev"] == rev && remaining(&old).is_some_and(|names| json!(names) == *left),
            "retry source or recipe changed"
        );
        return Resume::from_run(&old).map(Some);
    }
}

impl Resume {
    pub(crate) fn from_run(old: &Value) -> Result<Self> {
        let mut rows = BTreeMap::new();
        for mut row in serde_json::from_value::<Vec<StepSummary>>(old["steps"].clone())? {
            if row.status == StepStatus::Pass && row.carried_from.is_none() {
                row.carried_from = Some(field(old, "id")?.to_owned());
            }
            rows.insert(row.name.clone(), row);
        }
        Ok(Self { rows })
    }

    // Each retry starts with the original pack. Traverse prerequisites in
    // reverse recipe order, including those behind a read-only intermediary.
    // Recreate any state that the earlier executor did not prove empty.
    pub(crate) fn plan(&self, steps: &mut [(&crate::recipe::Step, crate::selection::StepPlan)]) {
        let mut needed = BTreeSet::new();
        for (step, how) in steps.iter_mut().rev() {
            let input = needed.contains(&step.name);
            how.carried = self.passed(&step.name) && (!input || self.rows[&step.name].unchanged);
            if input || (!how.carried && !how.is_skipped()) {
                for need in step.needs() {
                    if let crate::recipe::Need::Step(name) = need {
                        needed.insert(name);
                    }
                }
            }
        }
    }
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
