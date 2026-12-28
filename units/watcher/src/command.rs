//! CLI subcommands for `hgl-ai watcher`: `serve`, `check`, `health`, `override`.

use std::fmt::Write as _;

use anyhow::{Result, anyhow};
use hgl_ai_kit::Hub;
use hgl_ai_kit::command::{self, Ctx, Done, Usage, WithValue};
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

/// `hgl-ai watcher health` as the kit's own `health`: `None` for any other command.
pub fn grouped_health(args: &[String]) -> Option<Ctx> {
    let mut ctx = command::parse_process(args, &mut std::io::empty()).ok()?;
    if ctx.args != ["watcher", "health"] || ctx.request.is_some() {
        return None;
    }
    ctx.args.remove(0);
    Some(ctx)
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
