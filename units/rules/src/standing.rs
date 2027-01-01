//! The places of a standing role and the margins by which it moves (hgl-ai#7225): what
//! the schema cannot check of `seat[].then` and `standing`.
use crate::validate::{no_new_fault, rows, takes_effort, text};
use anyhow::Result;
use serde_json::Value;
use std::collections::BTreeSet;

/// The margins where `standing` names none, in percent, as its contract has them.
const LEAVE_PCT: f64 = 5.0;
const RETURN_PCT: f64 = 20.0;

/// What is wrong with the places after a row's own. `validate::typed` checks the own place,
/// and that each row is a v3 control seat's. The row's `family` is of its own model only.
fn place_faults(doc: &Value) -> Vec<String> {
    let mut faults = Vec::new();
    for row in rows(&doc["seat"]) {
        let at = format!("seat {}: then names", text(&row["name"]));
        let mut seen = BTreeSet::from([(text(&row["account"]), text(&row["model"]))]);
        for place in rows(&row["then"]) {
            let (account, model) = (text(&place["account"]), text(&place["model"]));
            if doc["models"].get(model).is_none() {
                faults.push(format!("{at} an unknown model: {model}"));
            }
            match doc["accounts"].get(account) {
                None => faults.push(format!("{at} an unknown account: {account}")),
                Some(login) if !takes_effort(&login["runtime"], place.get("effort")) => {
                    faults.push(format!("{at} an invalid kimi effort for {account}"));
                }
                Some(_) => {}
            }
            if !seen.insert((account, model)) {
                faults.push(format!(
                    "{at} a place that the list has already: {account} with {model}"
                ));
            }
        }
    }
    faults
}

fn margin_faults(doc: &Value) -> Vec<String> {
    let pct = |name: &str, default| doc["standing"][name].as_f64().unwrap_or(default);
    let (leave, back) = (pct("leave_pct", LEAVE_PCT), pct("return_pct", RETURN_PCT));
    if back > leave {
        return vec![];
    }
    vec![format!(
        "standing.return_pct ({back}) must be more than standing.leave_pct ({leave})"
    )]
}

pub fn check(doc: &Value, old: &Value) -> Result<()> {
    no_new_fault("seat", place_faults, doc, old)?;
    no_new_fault("standing", margin_faults, doc, old)
}
