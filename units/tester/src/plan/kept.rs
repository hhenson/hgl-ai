use super::*;
use crate::{
    build::{BuildStatus, Platform, StepStatus, Summary, Trigger},
    driver,
    recipe::Recipe,
};
use sha2::{Digest, Sha256};

/// Bind recovery to the handoff and inventory even for a unit whose run
/// carries no test_plan. Ending the original reservation changes neither.
pub(crate) fn gate_stamp(b: &Value) -> String {
    let immutable = json!([
        b["gate"],
        b["compile_only"],
        b["steps"],
        b["reused"],
        b["recipe_rev"],
        b["compared"]
    ]);
    hex::encode(Sha256::digest(immutable.to_string()))
}

pub(super) fn same(r: &Value, b: &Value) -> Result<()> {
    let gate = &b["gate"];
    let event = &r["asked"]["event"];
    ensure!(
        gate.is_object()
            && r["id"] == gate["run"]
            && (r.get("kept_gate").is_none() || r["kept_gate"] == gate_stamp(b))
            && event["kind"] == "evt.builder.built"
            && event["id"] == gate["event"]
            && event["build"] == b["id"]
            && r["build"] == b["id"]
            && r["builder"] == b["host"]
            && [
                "repo", "head", "base_sha", "tree", "platform", "arch", "unit"
            ]
            .iter()
            .all(|k| r[k] == b[k])
            && r["kind"] == "release"
            && r["purpose"] == "gate"
            && r["full"] == true
            && event["worktree_trigger"] == "full"
            && (r["worktree_trigger"].is_null() || r["worktree_trigger"] == "full")
            && selectors(r)?.is_none()
            && times(&r["times"])? == 1,
        "different kept gate"
    );
    let rows = &gate["request"]["body"]["plan"];
    ensure!(
        rows.as_array().is_some_and(|v| !v.is_empty())
            && if b["unit"] == "repository" {
                r["test_plan"] == *rows
            } else {
                r.get("test_plan").is_none()
            },
        "different kept test plan"
    );
    Ok(())
}

pub(crate) fn check_pack(
    r: &Value,
    b: &Value,
    recipe: &Recipe,
    revision: u64,
    opts: &driver::Options,
) -> Result<()> {
    if !crate::lane::landing(r) || b["gate"].is_null() {
        return Ok(());
    }
    let scope = &b["gate"]["request"]["body"];
    ensure!(
        scope["test_rev"] == revision,
        "different packed test recipe"
    );
    let platform = Platform::current().context("unknown tester platform")?;
    let actual = driver::plan(recipe, platform, opts).map_err(anyhow::Error::msg)?;
    let rows: Vec<PlanRow> = serde_json::from_value(scope["plan"].clone())?;
    ensure!(
        rows.len() == actual.rows.len()
            && actual
                .rows
                .iter()
                .zip(&rows)
                .all(|((step, how), row)| row.name == step.name
                    && row.trigger_skip == how.trigger_skip
                    && row.selection.is_none()
                    && row.left_for.is_none()),
        "packed release differs from the admitted plan"
    );
    if b["unit"] == "repository" {
        // A release cut changes the trigger for the whole recipe together.
        let matches = |trigger: Trigger| {
            actual.rows.iter().all(|(step, how)| {
                let train =
                    matches!(trigger, Trigger::PullRequest { .. }) && step.waits_for_train();
                how.trigger_skip
                    == if train {
                        None
                    } else {
                        step.trigger_skip(&trigger)
                    }
            })
        };
        ensure!(
            matches(Trigger::PullRequest {
                base: None,
                full: true
            }) || (recipe.release.is_some() && matches(Trigger::Nightly)),
            "different kept gate trigger"
        );
    }
    Ok(())
}

/// A saved or reused result has to prove the same release as a live one.
pub(crate) fn check_result(r: &Value, b: &Value, s: &Summary) -> Result<()> {
    same(r, b)?;
    let scope = &b["gate"]["request"]["body"];
    let rows: Vec<PlanRow> = serde_json::from_value(scope["plan"].clone())?;
    ensure!(
        s.recipe_rev == scope["test_rev"].as_u64()
            && (s.status != BuildStatus::Fail
                || s.steps.iter().any(|step| step.status == StepStatus::Fail))
            && s.steps.len() == rows.len()
            && s.steps
                .iter()
                .zip(rows)
                .all(|(step, row)| step.name == row.name
                    && step.trigger_skip == row.trigger_skip
                    && step.selection.is_none()
                    && step.changed_paths.is_none()
                    && step.left_for.is_none()
                    && row.selection.is_none()
                    && row.left_for.is_none()
                    && match row.trigger_skip {
                        Some(_) => step.status == StepStatus::Skipped,
                        None if s.status == BuildStatus::Pass => step.status == StepStatus::Pass,
                        // An earlier failure may stop the rest of an ordinary gate.
                        None =>
                            step.status != StepStatus::Running
                                && (step.status != StepStatus::Skipped || step.reason.is_some()),
                    }),
        "result differs from the admitted plan"
    );
    Ok(())
}
