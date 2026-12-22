//! BUILD-26. The artifact execution owns its inventory, including tests.toml.
//! Neither a different requester nor restating its build changes that input.
use crate::build::{ReuseKind, Reused, Summary};
use chrono::{DateTime, Utc};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
pub fn identity(r: &Value, b: &Value) -> anyhow::Result<String> {
    let key = json!([
        b["repo"],
        b["unit"],
        b["platform"],
        b["arch"],
        b["reused"].get("from").unwrap_or(&b["id"]),
        r["worktree_trigger"],
        crate::plan::times(&r["times"])?
    ]);
    Ok(format!(
        "doc.tester.admit.{}",
        hex::encode(Sha256::digest(key.to_string()))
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
