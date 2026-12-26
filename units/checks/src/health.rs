//! Diagnostic health checks (`hgl-ai checks health [--json]`, `health.v1`).
//!
//! Verifies that `git` is runnable for `change`/`contracts` diffing, the embedded
//! `one-area.tsv` exception table parses cleanly, and the built-in schema and rule
//! self-checks initialize cleanly.

use std::process::{Command as ProcessCommand, Stdio};

use hgl_ai_kit::{
    command::{Command, Ctx, Done, Usage, WithValue},
    testing::{player::Contracts, schema::Schemas},
    way::{self, Check},
};
use serde_json::json;

use crate::schema::{self, Kind};
use crate::{change, literals, options};

const ONE_AREA_TSV: &str = include_str!("../one-area.tsv");
const PROTOCOL_TSV: &str = include_str!("../protocol.tsv");

const HEALTH_USAGE: &str = "usage: hgl-ai checks health [--json]";

const BUILTIN_CONTRACTS: [&str; 6] = [
    "health.v1",
    "cmd.checks.change.v1",
    "cmd.checks.contracts.v1",
    "cmd.checks.units.v1",
    "cmd.checks.literals.v1",
    "cmd.checks.layers.v1",
];

/// Escape control characters and Unicode line separators so displayed probe output
/// stays on a single check line.
fn sanitize(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for ch in text.chars() {
        if ch.is_control() || matches!(ch, '\u{2028}' | '\u{2029}') {
            out.extend(ch.escape_debug());
        } else {
            out.push(ch);
        }
    }
    out
}

fn sanitize_check(mut check: Check) -> Check {
    check.detail = sanitize(&check.detail);
    check.fix = check.fix.map(|f| sanitize(&f));
    check
}

/// Probe the `git` executable via `git --version`.
fn probe_git(ctx: &Ctx) -> Result<String, String> {
    let mut cmd = ProcessCommand::new("git");
    cmd.arg("--version");
    cmd.stdin(Stdio::null());
    if !ctx.env.is_empty() {
        cmd.env_clear().envs(&ctx.env);
    }
    let output = match cmd.output() {
        Ok(out) => out,
        Err(e) => return Err(format!("cannot run git: {e}")),
    };
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let first = stderr.lines().next().unwrap_or_default().trim();
        let why = if first.is_empty() {
            format!("git --version exited with {}", output.status)
        } else {
            format!("git --version failed: {first}")
        };
        return Err(why);
    }
    let stdout = String::from_utf8_lossy(&output.stdout);
    let version = stdout.lines().next().unwrap_or_default().trim();
    if version.is_empty() {
        return Err("git --version produced no output".into());
    }
    Ok(version.to_owned())
}

/// Parse and validate `one-area.tsv`, returning the number of exception rows.
pub(crate) fn parse_one_area(text: &str) -> Result<usize, String> {
    let mut rows = 0usize;
    for (i, row) in text.lines().enumerate() {
        if row.trim().is_empty() || row.starts_with('#') {
            continue;
        }
        let line = i + 1;
        let fields: Vec<&str> = row.split('\t').collect();
        if fields.len() < 2 {
            return Err(format!("one-area.tsv:{line}: need tab-separated paths"));
        }
        for entry in fields {
            if entry.is_empty() || entry.trim() != entry {
                return Err(format!("one-area.tsv:{line}: bad entry {entry:?}"));
            }
            let path = entry.strip_suffix('/').unwrap_or(entry);
            if !change::usable(path) {
                return Err(format!("one-area.tsv:{line}: unusable path {entry:?}"));
            }
        }
        rows += 1;
    }
    Ok(rows)
}

/// Verify built-in contract schemas, embedded `protocol.tsv`, and the schema comparator.
pub(crate) fn probe_schemas(protocol_tsv: &str) -> Result<String, String> {
    let contracts = match Contracts::built() {
        Ok(c) => c,
        Err(e) => return Err(format!("built-in contracts: {e}")),
    };
    let mut schemas = Schemas::built();
    for id in BUILTIN_CONTRACTS {
        let Some(path) = contracts.schema(id) else {
            return Err(format!("missing built-in schema {id}"));
        };
        let problems = schemas.check_words(path);
        if !problems.is_empty() {
            let joined = problems.join("; ");
            return Err(format!("{id}: {joined}"));
        }
    }
    let protocol = match literals::protocol_list(protocol_tsv) {
        Ok(list) => list,
        Err(e) => return Err(format!("protocol.tsv: {e:#}")),
    };
    let base = json!({
        "type": "object",
        "properties": { "ok": { "type": "boolean" } }
    });
    let same = schema::compare(&base, &base);
    if !same.refused.is_empty() || !same.added.is_empty() {
        return Err("schema comparator reported a diff on identical schemas".into());
    }
    let removed = json!({
        "type": "object",
        "properties": {}
    });
    let diff = schema::compare(&base, &removed);
    if !diff.refused.iter().any(|c| c.kind == Kind::FieldRemoved) {
        return Err("schema comparator missed a removed property".into());
    }
    let n = BUILTIN_CONTRACTS.len();
    let p = protocol.len();
    Ok(format!("{n} schemas, {p} protocol literals"))
}

/// Build the `health.v1` check list from explicit probe outcomes.
pub(crate) fn evaluate(
    git: Result<String, String>,
    one_area: Result<usize, String>,
    schemas: Result<String, String>,
) -> Vec<Check> {
    let git_fix = "install git and ensure it is on PATH";
    let git_check = match git {
        Ok(version) => Check::ok("git", version),
        Err(why) => Check::fail("git", why, git_fix),
    };
    let one_area_fix = "fix units/checks/one-area.tsv";
    let one_area_check = match one_area {
        Ok(rows) => Check::ok("one-area", format!("{rows} exception row(s)")),
        Err(why) => Check::fail("one-area", why, one_area_fix),
    };
    let schemas_fix = "rebuild hgl-ai-checks with valid schemas";
    let schemas_check = match schemas {
        Ok(detail) => Check::ok("schemas", detail),
        Err(why) => Check::fail("schemas", why, schemas_fix),
    };
    [git_check, one_area_check, schemas_check]
        .into_iter()
        .map(sanitize_check)
        .collect()
}

/// Collect health checks using a supplied `git` probe outcome.
pub(crate) fn checks_with_git(git: Result<String, String>) -> Vec<Check> {
    let one_area = parse_one_area(ONE_AREA_TSV);
    let schemas = probe_schemas(PROTOCOL_TSV);
    evaluate(git, one_area, schemas)
}

/// Collect live health checks for the `checks` unit.
pub fn checks(ctx: &Ctx) -> Vec<Check> {
    checks_with_git(probe_git(ctx))
}

/// Pre-validate raw CLI arguments for `health` before `kit::command::parse` opens
/// `--request` or `run_parsed` intercepts bare `health`.
pub fn precheck(args: &[String]) -> anyhow::Result<()> {
    let mut saw_request = false;
    let mut missing_host_file = false;
    let mut words: Vec<&str> = Vec::new();
    let mut it = args.iter().peekable();
    while let Some(arg) = it.next() {
        let (flag, inline) = arg
            .split_once('=')
            .map_or((arg.as_str(), None), |(f, v)| (f, Some(v)));
        match flag {
            "--json" if inline.is_none() => {}
            "--host-file" => {
                let value = inline.or_else(|| {
                    it.next_if(|value| !value.starts_with("--"))
                        .map(String::as_str)
                });
                missing_host_file |= value.is_none_or(str::is_empty);
            }
            "--request" => {
                saw_request = true;
                if inline.is_none() {
                    it.next();
                }
            }
            _ => words.push(arg.as_str()),
        }
    }
    let rest = match words.as_slice() {
        ["checks", tail @ ..] => tail,
        other => other,
    };
    if let ["health", extra @ ..] = rest {
        if missing_host_file {
            return Err(Usage("--host-file needs a file".into()).into());
        }
        if saw_request {
            let msg = format!("health takes no --request; {HEALTH_USAGE}");
            return Err(Usage(msg).into());
        }
        if let Some(arg) = extra.first() {
            let msg = format!("unexpected argument {arg:?}; {HEALTH_USAGE}");
            return Err(Usage(msg).into());
        }
    }
    Ok(())
}

/// Render `checks` into a `Done` or `WithValue` matching `hgl_ai_kit::command`'s `health`.
pub(crate) fn render(cmd: &dyn Command, checks: &[Check]) -> anyhow::Result<Done> {
    let value = way::health(cmd.unit(), cmd.version(), checks);
    let lines: Vec<String> = checks.iter().map(Check::line).collect();
    let body = lines.join("\n");
    let text = format!("{} {}\n{body}", cmd.unit(), cmd.version());
    if way::any_fail(checks) {
        let err = anyhow::anyhow!("a check failed");
        return Err(WithValue::new(err, value).text(text).into());
    }
    Ok(Done::new(value, text))
}

/// Run `hgl-ai checks health [--json]` (or direct `health`).
pub fn run(cmd: &dyn Command, ctx: &Ctx) -> anyhow::Result<Done> {
    if ctx.request.is_some() {
        let msg = format!("health takes no --request; {HEALTH_USAGE}");
        return Err(Usage(msg).into());
    }
    let rest = &options::command_args(ctx)[1..];
    if let Some(extra) = rest.first() {
        let msg = format!("unexpected argument {extra:?}; {HEALTH_USAGE}");
        return Err(Usage(msg).into());
    }
    let checks = cmd.checks(ctx);
    render(cmd, &checks)
}
