//! CLI subcommands for `hgl-ai watcher`: `serve`, `check`, `health`, `override`.

use std::fmt::Write as _;

use anyhow::{Result, anyhow};
use hgl_ai_kit::command::{Done, Usage, WithValue};
use hgl_ai_kit::{Check, Hub, way};
use serde_json::{Value, json};

use crate::disk::{self, LARGEST};
use crate::{schema, service};

pub const USAGE: &str = "usage: hgl-ai watcher <serve|check|health|override>";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Action {
    Serve,
    Check,
}

/// Parse the arguments after the optional `watcher` group word (excluding `override`).
pub fn parse(args: &[&str]) -> Result<Action> {
    match args {
        [] | ["serve"] => Ok(Action::Serve),
        ["check"] => Ok(Action::Check),
        _ => Err(Usage(USAGE.into()).into()),
    }
}

/// `hgl-ai watcher health`: what the kit prints for a bare `health`, after the group word.
pub fn health(checks: &[Check]) -> Result<Done> {
    let version = env!("CARGO_PKG_VERSION");
    let value = way::health("watcher", version, checks);
    let mut text = format!("watcher {version}\n");
    for check in checks {
        writeln!(text, "{}", check.line()).expect("string write");
    }
    if way::any_fail(checks) {
        let err = anyhow!("a check failed");
        return Err(WithValue::new(err, value).text(text).into());
    }
    Ok(Done::new(value, text))
}

/// `hgl-ai watcher check`: run every check once and print what a tick would publish,
/// without publishing anything or touching the ledger.
pub async fn run_check(hub: &dyn Hub) -> Result<Done> {
    let (stalls, picture) = service::check_once(hub).await?;
    let bodies: Vec<Value> = stalls.iter().map(|s| s.body.clone()).collect();
    if let Some(stall) = stalls
        .iter()
        .find(|stall| !schema::accepts("evt.watcher.stall.v2", &stall.body))
    {
        return Err(anyhow!("{}: invalid evt.watcher.stall.v2", stall.key));
    }
    let mut text = String::new();
    if stalls.is_empty() {
        text.push_str("fleet healthy\n");
    }
    for stall in &stalls {
        writeln!(text, "{}", stall.summary).expect("string write");
    }
    let trees = picture.tree_sizes();
    if let Some(budget_gb) = picture.rules.limits().target_budget_gb.filter(|&b| b > 0) {
        let over = disk::over_budget(&trees, budget_gb, LARGEST);
        if !over.is_empty() {
            let list: Vec<String> = over
                .iter()
                .map(|(name, bytes)| format!("{name} {}", disk::human_bytes(*bytes)))
                .collect();
            writeln!(
                text,
                "build output over {budget_gb} GB: {}",
                list.join(", ")
            )
            .expect("string write");
        }
    }
    let largest = disk::largest(&trees, LARGEST);
    if !largest.is_empty() && stalls.iter().any(|s| s.body["kind"] == "disk") {
        let list: Vec<String> = largest
            .iter()
            .map(|(name, bytes)| format!("{name} {}", disk::human_bytes(*bytes)))
            .collect();
        writeln!(text, "largest trees: {}", list.join(", ")).expect("string write");
    }
    if stalls.is_empty() {
        return Ok(Done::new(json!(bodies), text));
    }
    let err = anyhow!("{} stall(s) found", stalls.len());
    Err(WithValue::new(err, json!(bodies)).text(text).into())
}
