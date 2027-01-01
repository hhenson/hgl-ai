//! BUILD-26. The artifact execution owns its inventory, including tests.toml.
//! Neither a different requester nor restating its build changes that input.
use crate::build::{ReuseKind, Reused, Summary};
use chrono::{DateTime, Utc};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
pub fn identity(r: &Value, b: &Value) -> anyhow::Result<String> {
    let mut key = vec![
        b["repo"].clone(),
        b["unit"].clone(),
        b["platform"].clone(),
        b["arch"].clone(),
        b["reused"].get("from").unwrap_or(&b["id"]).clone(),
        r["worktree_trigger"].clone(),
        json!(crate::plan::times(&r["times"])?),
    ];
    // Builds of the same work can leave out other steps, and a result answers for its own.
    if let Some(plan) = crate::plan::test_plan(r, b) {
        let mut rows = plan.as_array().cloned().unwrap_or_default();
        rows.sort_by(|a, b| a["name"].as_str().cmp(&b["name"].as_str()));
        key.push(json!(rows));
    } else if matches!(r["purpose"].as_str(), Some("ready" | "gate")) {
        // Whole recipes can have different scopes, even for identical artifacts.
        key.push(json!({"whole_for":r["purpose"]}));
    }
    if !crate::plan::full(r, b) {
        key.push(json!({"full":false}));
    }
    // A verdict from an unplaced run might have been made on another tester.
    if crate::plan::placed_ready(r, b) {
        key.push(json!({"ready_host":b["host"]}));
    }
    Ok(format!(
        "doc.tester.admit.{}",
        hex::encode(Sha256::digest(json!(key).to_string()))
    ))
}
pub fn answer(mut own: Summary, leader: &Summary, how: ReuseKind, now: DateTime<Utc>) -> Summary {
    own.status = leader.status;
    own.reason = leader.reason.clone();
    own.not_run_cause = leader.not_run_cause;
    own.recipe_rev = leader.recipe_rev;
    own.log_dir = leader.log_dir.clone();
    own.steps = leader.steps.clone();
    own.total_steps = leader.total_steps;
    own.errors = leader.errors.clone();
    own.errors_total = leader.errors_total;
    own.tests = leader.tests.clone();
    own.warnings_total = leader.warnings_total;
    own.warnings = leader.warnings.clone();
    own.reused = Some(Reused {
        from: leader.id.clone(),
        host: leader.host.clone(),
        how,
    });
    own.wall_ms = hgl_ai_kit::clock::parse_stamp(&own.started_at)
        .and_then(|at| u64::try_from((now - at).num_milliseconds()).ok())
        .unwrap_or(0);
    own.ended_at = Some(hgl_ai_kit::clock::utc_stamp(now));
    own
}
