//! CLI subcommands for `hgl-ai watcher`: `serve`, `check`, `health`, `override`.

use std::fmt::Write as _;

use anyhow::{Result, anyhow};
use hgl_ai_kit::Hub;
use hgl_ai_kit::command::{self, Command, Ctx, Done, Usage, WithValue};
use serde_json::json;

use crate::disk;
use crate::hub_store::{Absent, Look, Source};
use crate::readers::{self, Placements};
use crate::{schema, service, stall};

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

/// `hgl-ai watcher health`: what the kit's own `health` gives for `cmd`, as its result. The
/// kit's `main` has read the arguments, and it prints this.
pub fn grouped_health(cmd: &dyn Command, ctx: &Ctx) -> Result<Done> {
    if ctx.request.is_some() {
        return Err(Usage("watcher takes no --request".into()).into());
    }
    let args: Vec<String> = ctx.json.then(|| "--json".to_owned()).into_iter().collect();
    let mut bare = ctx.clone();
    bare.args = vec!["health".into()];
    let (mut out, mut err) = (Vec::new(), Vec::new());
    let stdin = &mut std::io::empty();
    let code = command::run_parsed(cmd, &args, Ok(bare), stdin, &mut out, &mut err);
    let text = String::from_utf8(out)?;
    let value = match ctx.json {
        true => serde_json::from_str(&text)?,
        false => json!({}),
    };
    if code == command::EXIT_OK {
        return Ok(Done::new(value, text));
    }
    let err = String::from_utf8(err)?;
    let why = err.trim_end();
    let why = why
        .strip_prefix(&format!("{}: ", cmd.unit()))
        .unwrap_or(why);
    Err(WithValue::new(anyhow!("{why}"), value).text(text).into())
}

/// `hgl-ai watcher check`: run every check once and print what a tick would publish,
/// without publishing anything or touching the ledger.
pub async fn run_check(hub: &dyn Hub) -> Result<Done> {
    run_check_with(hub, &Placements::new(), Err(Absent::Unnamed)).await
}

/// [`run_check`] with what the host file gives.
pub async fn run_check_with(
    hub: &dyn Hub,
    fallback: &Placements,
    store: Source<'_>,
) -> Result<Done> {
    let (stalls, picture) = service::check_once_with(hub, fallback, store).await?;
    let mut bodies = Vec::with_capacity(stalls.len());
    for stall in &stalls {
        let body = stall.body_with_key();
        if !schema::accepts(stall::CONTRACT, &body) {
            return Err(anyhow!("{}: invalid {}", stall.key, stall::CONTRACT));
        }
        bodies.push(body);
    }
    let incomplete = if picture.rules.limits().reader_stopped.is_some()
        && readers::placements_missing(&picture.rules.watcher.placements)
    {
        Some(readers::MISSING_PLACEMENTS.to_owned())
    } else {
        picture.readers.incomplete()
    };
    let sizes = picture.buckets.incomplete();
    let mut text = String::new();
    // A row left out of the disk lists makes the check incomplete, and holds no other check.
    let (trees, tree_faults) = picture.tree_sizes();
    let warnings: Vec<_> = picture.warnings().chain(tree_faults).collect();
    if stalls.is_empty() && incomplete.is_none() && sizes.is_none() && warnings.is_empty() {
        text.push_str("fleet healthy\n");
    }
    for stall in &stalls {
        writeln!(text, "{}", stall.summary).expect("string write");
    }
    if let Look::Off(absent) = picture.hub_store {
        writeln!(text, "the hub's store is not checked: {}", absent.why()).expect("string write");
    }
    let count = picture.rules.watcher.largest as usize;
    if let Some(budget_gb) = picture.rules.limits().target_budget_gb.filter(|&b| b > 0) {
        let over = disk::over_budget(&trees, budget_gb, count);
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
    let largest = disk::largest(&trees, count);
    if !largest.is_empty() && stalls.iter().any(|s| s.body["kind"] == "disk") {
        let list: Vec<String> = largest
            .iter()
            .map(|(name, bytes)| format!("{name} {}", disk::human_bytes(*bytes)))
            .collect();
        writeln!(text, "largest trees: {}", list.join(", ")).expect("string write");
    }
    // Each part that is not complete, as its name in the JSON, its value and its line.
    let mut missing = Vec::new();
    if !warnings.is_empty() {
        let line = format!("incomplete state: {}", warnings.join(", "));
        missing.push(("state_errors", json!(warnings), line));
    }
    if let Some(reason) = incomplete {
        let line = format!("reader stall check incomplete: {reason}");
        missing.push(("reader_check_error", json!(reason), line));
    }
    if let Some(reason) = sizes {
        let line = format!("bucket size check incomplete: {reason}");
        missing.push(("bucket_check_error", json!(reason), line));
    }
    if !missing.is_empty() {
        let mut value = json!({ "stalls": bodies });
        let mut lines = Vec::new();
        for (name, reason, line) in missing {
            value[name] = reason;
            lines.push(line);
        }
        let err = anyhow!("{}", lines.join("; "));
        return Err(WithValue::new(err, value).text(text).into());
    }
    if stalls.is_empty() {
        return Ok(Done::new(json!(bodies), text));
    }
    let err = anyhow!("{} stall(s) found", stalls.len());
    Err(WithValue::new(err, json!(bodies)).text(text).into())
}
