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

pub(crate) fn failed(r: &Value) -> bool {
    r["status"] == "fail"
        || r["compacted_failure"] == true
        || r["tests"]["failed"].as_u64().is_some_and(|n| n > 0)
        || r["steps"]
            .as_array()
            .is_some_and(|rows| rows.iter().any(|row| row["status"] == "fail"))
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
        || failed(old)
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
        && !failed(r)
        && r.get("compacted_failure").is_none()
        && r["total_steps"].as_u64().unwrap_or(0) == 0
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

    // A regenerated input can differ. Recheck every consumer, even one
    // that wrote nothing. A newly due consumer may need other inputs too.
    pub(crate) fn plan(&self, steps: &mut [(&crate::recipe::Step, crate::selection::StepPlan)]) {
        let mut indices = BTreeMap::new();
        let mut inputs = vec![Vec::new(); steps.len()];
        let mut consumers = vec![Vec::new(); steps.len()];
        let mut pending = Vec::new();
        for (i, (step, how)) in steps.iter().enumerate() {
            // Only the frozen plan excludes a node. A runnable step that
            // was blocked in the previous attempt still needs its inputs.
            if how.is_skipped() {
                continue;
            }
            indices.insert(step.name.as_str(), i);
            for need in step.needs() {
                if let crate::recipe::Need::Step(name) = need
                    && let Some(&dep) = indices.get(name.as_str())
                {
                    inputs[i].push(dep);
                    consumers[dep].push(i);
                }
            }
            if !self.passed(&step.name) {
                pending.push((i, true));
            }
        }

        // Visit each direction at most once. A read-only prerequisite
        // still exposes its own inputs to downstream work.
        let mut needed = vec![false; steps.len()];
        let mut rerun = vec![false; steps.len()];
        while let Some((i, changed_input)) = pending.pop() {
            if !needed[i] {
                needed[i] = true;
                pending.extend(inputs[i].iter().map(|&dep| (dep, false)));
            }
            if !rerun[i] && (changed_input || !self.rows[&steps[i].0.name].unchanged) {
                rerun[i] = true;
                pending.extend(consumers[i].iter().map(|&next| (next, true)));
            }
        }
        for ((step, how), due) in steps.iter_mut().zip(rerun) {
            how.carried = !due && self.passed(&step.name);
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
