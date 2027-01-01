//! #2650. A gate has no asking seat. Reused work keeps its own asker,
//! including the request id frozen in the tester's plan.
use anyhow::{Result, ensure};
use hgl_ai_kit::ready;
use serde_json::Value;

pub(super) fn absent(d: &Value) -> bool {
    ["notify", "notify_parts", "ask"]
        .iter()
        .all(|k| d.get(k).is_none())
}

pub(super) fn build(d: &Value, job: &Value) -> Result<()> {
    if d["purpose"] == "ready" {
        return ready::check_target(d);
    }
    let env = &d["asked"]["request"]["env"];
    ensure!(
        absent(d)
            && absent(job)
            && env.get("seat").is_none()
            && env.get("seat_parts").is_none()
            && env["about"].get("ask").is_none(),
        "unexpected build target"
    );
    Ok(())
}

/// The build document's address has already been checked against its bridge stamp.
/// A v1 summary may leave the address solely in the plan.
pub(super) fn ready_run(run: &Value, build: &Value) -> Result<()> {
    let plan = &run["asked"]["event"];
    let matches = |d: &Value| {
        ["notify", "notify_parts"]
            .iter()
            .all(|k| d.get(k) == build.get(k))
    };
    ensure!(
        plan["ask"] == build["asked"]["request"]["env"]["id"]
            && matches(plan)
            && (absent(run) || matches(run)),
        "release tests for a different asker"
    );
    Ok(())
}
