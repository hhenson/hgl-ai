//! Write-side checks and warnings for flow rules.
use crate::{
    edit, glob,
    redact::single_line,
    schema,
    validate::{map, rows, text},
};
use anyhow::{Result, ensure};
use hgl_ai_kit::hub;
use serde_json::Value;
use std::collections::BTreeSet;

const JOIN: &[&str] = &[
    "pull-request",
    "reviewed",
    "signed",
    "no-finding",
    "merges",
    "no-hold",
];

pub(crate) fn proofs(step: &str) -> Option<impl Iterator<Item = &'static str>> {
    let (base, extra): (&[&str], Option<&str>) = match step {
        "ready" => (&["tested-alone"], None),
        "join" => (JOIN, None),
        "land" => (JOIN, Some("tested")),
        _ => return None,
    };
    Some(base.iter().copied().chain(extra))
}

pub fn check(doc: &Value) -> Result<()> {
    if let Some(flow) = doc.get("flow") {
        ensure!(
            schema::section("flow", flow),
            "invalid flow: expected a list of rows with ids, valid conditions and needs lists"
        );
        ensure!(rows(flow).count() <= 64, "flow allows at most 64 rows");
        let mut ids = BTreeSet::new();
        for row in rows(flow) {
            let id = text(&row["id"]);
            ensure!(ids.insert(id), "flow row {id} appears twice");
            for (key, values) in map(&row["when"]) {
                ensure!(
                    key == "repo",
                    "flow row {id} has unread condition {}",
                    single_line(key, 64)
                );
                ensure!(
                    rows(values).next().is_some(),
                    "flow row {id} condition {key} needs a pattern"
                );
            }
            for (step, spec) in map(&row["steps"]) {
                let Some(proofs) = proofs(step) else {
                    anyhow::bail!("flow row {id} has unread step {}", single_line(step, 64));
                };
                let available: BTreeSet<_> = proofs.collect();
                let mut seen = BTreeSet::new();
                for need in rows(&spec["needs"]).map(text) {
                    ensure!(
                        available.contains(need),
                        "flow row {id} step {step} cannot read proof {need}"
                    );
                    ensure!(
                        seen.insert(need),
                        "flow row {id} step {step} repeats proof {need}"
                    );
                }
            }
        }
    }
    if let Some(lander) = doc.get("lander") {
        ensure!(
            schema::section("lander", lander),
            "invalid lander: batch takes integers from 0 to 64, group_conflict wait or turn, and review_wait takes non-negative integer minutes, by repository"
        );
        for field in ["batch", "group_conflict", "review_wait"] {
            for (repo, _) in map(&lander[field]) {
                ensure!(hub::is_repo(repo), "invalid repository in lander.{field}");
            }
        }
    }
    Ok(())
}

/// The repository globs of every row with a land step. A row without a repository
/// condition covers each one.
pub fn land_globs(doc: &Value) -> Vec<&str> {
    rows(&doc["flow"])
        .filter(|row| row["steps"].get("land").is_some())
        .flat_map(|row| match row["when"].get("repo") {
            None => vec!["*"],
            Some(patterns) => rows(patterns).map(text).collect(),
        })
        .collect()
}

/// Compare content by id so a move alone keeps the row's metadata.
pub fn attribute(old: &Value, doc: &mut Value, event: &Value, base: u64, stamp: &str) {
    let Some(incoming) = doc.get_mut("flow").and_then(Value::as_array_mut) else {
        return;
    };
    let set = edit::attribution(event, base, stamp);
    for row in incoming {
        let prior = rows(&old["flow"]).find(|prior| prior["id"] == row["id"]);
        edit::attribute(row, prior, &set);
    }
}

fn shadows(earlier: &Value, later: &Value, budget: &mut glob::Budget) -> Option<bool> {
    if map(earlier).next().is_none() {
        return Some(true);
    }
    if map(earlier).any(|(key, _)| key != "repo") {
        return Some(false);
    }
    let Some(patterns) = earlier["repo"].as_array().filter(|p| !p.is_empty()) else {
        return Some(false);
    };
    let Some(narrower) = later["repo"].as_array() else {
        return Some(false);
    };
    budget.spend(patterns.len() + narrower.len())?;
    let patterns: Vec<_> = patterns.iter().map(text).collect();
    for pattern in narrower {
        if !glob::covers(&patterns, text(pattern), budget)? {
            return Some(false);
        }
    }
    Some(true)
}

fn consequence(step: &str, need: &str) -> &'static str {
    match (step, need) {
        ("ready", "tested-alone") => {
            "a pushed change can become Ready without its own release test pass"
        }
        ("join", "pull-request") => "a change can join without a pull request",
        ("join", "reviewed") => "unreviewed changes can join the stack",
        ("join", "signed") => "unsigned changes can join the stack",
        ("join", "no-finding") => "a change with an open P0 or P1 can join the stack",
        ("join", "merges") => "joining does not wait for proof that the change merges",
        ("join", "no-hold") => "a held change can join the stack",
        ("land", "pull-request") => "landing does not wait for a pull request",
        ("land", "reviewed") => "changes land that nobody has reviewed",
        ("land", "signed") => "changes can land without sign-off",
        ("land", "no-finding") => "a change with an open P0 or P1 lands",
        ("land", "merges") => "landing does not wait for a separate merge proof",
        ("land", "no-hold") => "a hold stops no landing",
        ("land", "tested") => "nothing is tested before it lands",
        _ => "the step can proceed without this proof",
    }
}

pub fn warnings(flow: &Value) -> Vec<String> {
    warnings_with_budget(flow, glob::Budget::new(1_000_000))
}

fn warnings_with_budget(flow: &Value, mut budget: glob::Budget) -> Vec<String> {
    let mut warnings = Vec::new();
    let mut exhausted = false;
    for (index, row) in rows(flow).enumerate() {
        let id = text(&row["id"]);
        for (step, spec) in map(&row["steps"]) {
            let Some(proofs) = proofs(step) else {
                continue;
            };
            for need in proofs {
                if !rows(&spec["needs"]).any(|n| n == need) {
                    warnings.push(format!(
                        "flow row {id} {step} omits {need}: {}",
                        consequence(step, need)
                    ));
                }
            }
        }
        if exhausted {
            continue;
        }
        for earlier in rows(flow).take(index) {
            match shadows(&earlier["when"], &row["when"], &mut budget) {
                Some(true) => {
                    warnings.push(format!(
                        "flow row {id} is never reached: row {} stands before it",
                        text(&earlier["id"])
                    ));
                    break;
                }
                Some(false) => {}
                None => {
                    warnings.push(format!(
                        "flow shadow checks stopped at row {id}: the diagnostic work limit was reached"
                    ));
                    exhausted = true;
                    break;
                }
            }
        }
    }
    warnings
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn exhausted_shadow_budget_still_reports_omitted_proofs() {
        let stored = json!([
            {"id":"early","when":{"repo":["hgl-*"]},"steps":{}},
            {"id":"later","when":{"repo":["hgl-compiler*"]},"steps":{}},
            {"id":"last","steps":{"ready":{"needs":[]}}}
        ]);
        let warnings = warnings_with_budget(&stored, glob::Budget::new(0));
        assert_eq!(warnings.len(), 2);
        assert!(warnings[0].contains("stopped at row later"));
        assert!(warnings[1].contains("last ready omits tested-alone"));
    }
}
