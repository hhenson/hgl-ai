//! #2650. A gate has no asking seat. Reused work keeps its own asker,
//! including the request id frozen in the tester's plan.
use anyhow::{Result, ensure};
use hgl_ai_kit::hub::{self, Envelope};
use serde_json::Value;

pub(super) fn absent(d: &Value) -> bool {
    ["notify", "notify_parts", "ask"]
        .iter()
        .all(|k| d.get(k).is_none())
}

pub(super) fn build(d: &Value, job: &Value) -> Result<()> {
    let env = &d["asked"]["request"]["env"];
    if !matches!(d["purpose"].as_str(), Some("ready" | "iterate")) {
        ensure!(
            absent(d)
                && absent(job)
                && env.get("seat").is_none()
                && env.get("seat_parts").is_none()
                && env["about"].get("ask").is_none(),
            "unexpected build target"
        );
        return Ok(());
    }
    let stamp: Envelope = serde_json::from_value(env.clone())?;
    let about = &env["about"];
    ensure!(
        stamp.check().is_ok()
            && stamp
                .sender
                .strip_prefix("bridge.")
                .is_some_and(hub::is_host)
            && stamp.role.is_some()
            && stamp.kind == "req.builder.run"
            && stamp.v == 2
            && about["repo"] == job["repo"]
            && about["issue"] == job["issue"]
            && about.get("head").is_none_or(|h| h == &job["head"])
            && job.get("notify_parts").is_none(),
        "invalid role build request"
    );
    if let Some(name) = stamp.seat {
        ensure!(
            d["notify"] == name
                && d.get("notify_parts").is_none()
                && job.get("notify").is_none_or(|n| n == &name),
            "wrong control target"
        );
    } else {
        let parts = &env["seat_parts"];
        ensure!(
            stamp.seat_parts.is_some()
                && parts["repo"] == job["repo"]
                && parts["issue"] == job["issue"]
                && d["notify_parts"] == *parts
                && d.get("notify").is_none()
                && job.get("notify").is_none(),
            "wrong worker or topic target"
        );
    }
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
