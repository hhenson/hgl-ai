//! A run of a fixed main (`contracts/README.md`, "Full runs of a fixed main"). The
//! builder's passing record reserves its one run and gives it the whole test plan. The run
//! keeps the event as it came, so its scope and its plan are read from there alone.
use super::*;
use crate::{
    build::{BuildStatus, StepStatus, Summary},
    driver::fixed::Row,
};

pub(crate) const KIND: &str = "main";
pub(crate) const BUILT: u32 = 5;
pub(crate) const ONCE: &str =
    "the handoff of a fixed main authorizes only its own run. Another run needs a new main build";

/// What `main-scope.v1` says of a build, a run and each of their messages.
pub(crate) const SCOPE: [&str; 7] = [
    "purpose", "batch", "repo", "head", "unit", "platform", "arch",
];

pub(crate) fn is(r: &Value) -> bool {
    r["kind"] == KIND
}

/// The body of the built event that the run `r` keeps.
fn built(r: &Value) -> &Value {
    &r["asked"]["event"]["body"]
}

fn same(a: &Value, b: &Value, keys: &[&str]) -> Result<()> {
    match keys.iter().find(|k| a[**k] != b[**k]) {
        Some(k) => anyhow::bail!("{k} of the main run differs from that of its build"),
        None => Ok(()),
    }
}

/// An envelope can leave out its scope. What it states is that of `body`.
fn check_about(about: &Value, body: &Value) -> Result<()> {
    ensure!(
        ["repo", "head"]
            .iter()
            .all(|k| about[*k].is_null() || about[*k] == body[*k]),
        "envelope names another repository or head than its body"
    );
    Ok(())
}

pub(crate) fn rows(r: &Value) -> Result<Vec<Row>> {
    serde_json::from_value(built(r)["handoff"]["test_plan"].clone()).context("invalid test plan")
}

/// The reserved run, as the event `m` of the passing build hands it over.
pub(crate) fn run(h: &dyn Hub, host: &str, m: &Message) -> Result<Value> {
    let b = &m.body;
    let message = m.to_json();
    ensure!(
        m.env.sender == format!("builder.{}", field(b, "host")?),
        "built event is not from the builder that it names"
    );
    check_about(&message["env"]["about"], b)?;
    let id = field(&b["handoff"], "run")?;
    let event = json!({"event":{"env":message["env"],"body":message["body"]}});
    let mut r = initial(h, host, id, KIND, event, b)?;
    for k in ["batch", "ask"] {
        r[k] = b[k].clone();
    }
    r["about"] = json!({"repo":b["repo"],"head":b["head"],"ask":b["ask"]});
    Ok(r)
}

/// What the schema of the builder's record leaves to its reader: it is the build that the
/// operator's request names, and a pass is of the head itself.
pub(crate) fn check_record(b: &Value) -> Result<()> {
    let request = &b["asked"]["request"];
    same(&request["body"], b, &SCOPE)?;
    same(&request["body"], b, &["id"])?;
    check_about(&request["env"]["about"], b)?;
    ensure!(
        request["env"]["id"] == b["ask"],
        "main build answers another ask"
    );
    ensure!(
        b["checkout_sha"].is_null() || b["checkout_sha"] == b["head"],
        "main build is of another commit than its head"
    );
    Ok(())
}

/// Hold the run `r` and its event to the builder's record `b`.
pub(crate) fn check_build(r: &Value, b: &Value) -> Result<()> {
    let event = built(r);
    ensure!(b["status"] == "pass", "build did not pass");
    same(event, b, &SCOPE)?;
    same(
        event,
        b,
        &[
            "id",
            "host",
            "ask",
            "tree",
            "main_head",
            "checkout_sha",
            "recipe_rev",
            "handoff",
            "packed",
        ],
    )?;
    // The record alone can have rows, and it is what the run reads.
    let known = b["resources"].as_array();
    ensure!(
        event["resources"]
            .as_array()
            .into_iter()
            .flatten()
            .all(|row| known.is_some_and(|rows| rows.contains(row))),
        "resources of the main run differ from those of its build"
    );
    Ok(())
}

/// A record restates its event, and once it is judged it has the rows of the plan.
pub(crate) fn check_run(r: &Value) -> Result<()> {
    let event = built(r);
    same(r, event, &SCOPE)?;
    same(r, event, &["tree", "ask"])?;
    ensure!(
        r["id"] == event["handoff"]["run"]
            && r["build"] == event["id"]
            && r["builder"] == event["host"],
        "main run is not the one that its build reserved"
    );
    if matches!(r["status"].as_str(), Some("pass" | "fail" | "skipped")) {
        check_rows(r)?;
    }
    Ok(())
}

fn check_rows(r: &Value) -> Result<()> {
    let plan = rows(r)?;
    let none = Vec::new();
    let steps = r["steps"].as_array().unwrap_or(&none);
    let passed = r["status"] == "pass";
    ensure!(
        (r["status"] == "skipped") != plan.iter().any(Row::planned),
        "a main run is skipped exactly where its plan runs no step"
    );
    let fits = |(step, row): (&Value, &Row)| {
        let status = step["status"].as_str();
        step["name"] == row.name.as_str()
            && match (row.planned(), status) {
                (false, status) => {
                    status == Some("skipped") && step["reason"].as_str() == row.reason.as_deref()
                }
                (true, Some("pass")) => true,
                (true, status) => !passed && !matches!(status, None | Some("running")),
            }
    };
    ensure!(
        steps.len() == plan.len() && steps.iter().zip(&plan).all(fits),
        "result differs from the handoff's test plan"
    );
    Ok(())
}

/// Each row that did not run to its end says why, a skip of the plan in the plan's words.
/// A run without a verdict has no totals.
pub(crate) fn explain(r: &mut Value) {
    let plan = rows(r).unwrap_or_default();
    for step in r["steps"].as_array_mut().into_iter().flatten() {
        let skip = plan
            .iter()
            .find(|row| !row.planned() && step["name"] == row.name.as_str());
        let why = match step["status"].as_str() {
            Some("skipped") if skip.is_some() => skip.and_then(|row| row.reason.as_deref()),
            Some("stopped") if step["reason"].is_null() => Some("the run ended while it ran"),
            Some("skipped" | "not-run") if step["reason"].is_null() => {
                Some("the run ended before it")
            }
            _ => None,
        };
        if let Some(why) = why {
            step["reason"] = why.into();
        }
    }
    if matches!(r["status"].as_str(), Some("not-run" | "stopped")) {
        r.as_object_mut().unwrap().remove("tests");
    }
}

/// Put the result `s`, whose fields `r` has by now, in the words of `evt.tester.verdict.v3`.
/// An error is why it is no verdict.
pub(crate) fn settle(r: &mut Value, s: &Summary) -> Result<()> {
    let judged = matches!(s.status, BuildStatus::Pass | BuildStatus::Fail);
    if s.status == BuildStatus::Pass && !rows(r)?.iter().any(Row::planned) {
        r["status"] = "skipped".into();
        r["reason"] = "no test steps apply to main".into();
    } else if s.status == BuildStatus::Fail {
        let failed = s.steps.iter().filter(|st| st.status == StepStatus::Fail);
        let names: Vec<_> = failed.map(|st| st.name.as_str()).collect();
        if r["reason"].is_null() {
            let text = format!("failed: {}", names.join(", "));
            r["reason"] = crate::redact::cut(text, crate::client::summary::HUB_MESSAGE).into();
        }
    }
    explain(r);
    if !judged {
        return Ok(());
    }
    check_rows(r)?;
    let (mut passed, mut failed, mut skipped, mut unreported) = (0, 0, 0, 0);
    for step in &s.steps {
        // A row can fail before its command started, and then it ran nothing.
        let executed = match step.status {
            StepStatus::Pass => true,
            StepStatus::Fail | StepStatus::Stopped => step.start_offset_ms.is_some(),
            _ => false,
        };
        match &step.tests {
            Some(n) => {
                passed += n.passed;
                failed += n.failed;
                skipped += n.skipped;
            }
            None => unreported += u64::from(executed),
        }
    }
    let failures = &s.tests.failures;
    r["tests"] = json!({"passed":passed,"failed":failed,"skipped":skipped,
        "unreported_steps":unreported});
    if !failures.is_empty() {
        r["tests"]["failures"] = json!(failures);
    }
    Ok(())
}
