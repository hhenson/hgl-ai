//! `hgl-ai coordinator blocked [--repo REPO] [--json]`: list all tasks currently
//! blocked by the coordinator from `doc.coordinator.blocked.*`, including each
//! document's revision for `coordinator override unblock --at REV` (#5533).
//! It reads and never writes.
use crate::{Task, redact};
use anyhow::{Error, Result};
use futures::StreamExt;
use hgl_ai_kit::{
    Doc, Hub,
    command::{self, Done, Usage},
    hub::{is_repo, is_seat, key_token, read_key_token},
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{fmt::Write, io::Read};

const PREFIX: &str = "doc.coordinator.blocked.";
const READS: usize = 64;

pub const USAGE: &str = "usage: hgl-ai coordinator blocked [--repo REPO] [--json]";

/// Filters for `hgl-ai coordinator blocked`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Asked {
    pub repo: Option<String>,
}

/// Validate raw `blocked` arguments before `command::parse` reads any file or
/// collapses repeated global flags (`--json`, `--host-file`, `--request`).
/// Returns `Ok(true)` for a valid `blocked` invocation, `Ok(false)` for any
/// other subcommand, and `Err(Usage)` for invalid `blocked` global flags.
pub fn check_raw(args: &[String]) -> Result<bool> {
    let mut words: Vec<&str> = Vec::new();
    let mut json_count = 0usize;
    let mut host_file_count = 0usize;
    let mut missing_host_file = false;
    let mut has_request = false;
    let mut it = args.iter();
    while let Some(arg) = it.next() {
        let (flag, inline) = match arg.split_once('=') {
            Some((f, v)) => (f, Some(v)),
            None => (arg.as_str(), None),
        };
        match flag {
            "--json" if inline.is_none() => json_count += 1,
            "--host-file" => {
                host_file_count += 1;
                if inline.is_none() && it.next().is_none() {
                    missing_host_file = true;
                }
            }
            "--request" => {
                has_request = true;
                if inline.is_none() {
                    let _ = it.next();
                }
            }
            _ => words.push(arg.as_str()),
        }
    }
    let is_blocked = matches!(
        words.as_slice(),
        ["blocked", ..] | ["coordinator", "blocked", ..]
    );
    if !is_blocked {
        return Ok(false);
    }
    let usage = |why: &str| Error::from(Usage(format!("{why}; {USAGE}")));
    if has_request {
        return Err(usage("no request file is taken"));
    }
    if json_count > 1 {
        return Err(usage("--json is given twice"));
    }
    if host_file_count > 1 {
        return Err(usage("--host-file is given twice"));
    }
    if missing_host_file {
        return Err(usage("--host-file needs a file"));
    }
    Ok(true)
}

/// Parse raw command arguments, validating `blocked` global flags before
/// [`command::parse`] reads any `--request` file or collapses duplicates.
pub fn parse_args(args: &[String], stdin: &mut dyn Read) -> Result<command::Ctx> {
    check_raw(args)?;
    command::parse(args, stdin)
}

/// The filter that the arguments ask for, or none where they ask something else.
/// Fails with [`Usage`] before a file or the hub is read.
pub fn asked(ctx: &command::Ctx) -> Result<Option<Asked>> {
    let args: Vec<&str> = ctx.args.iter().map(String::as_str).collect();
    let (["blocked", rest @ ..] | ["coordinator", "blocked", rest @ ..]) = args.as_slice() else {
        return Ok(None);
    };
    let usage = |why: &str| Error::from(Usage(format!("{why}; {USAGE}")));
    if ctx.request.is_some() {
        return Err(usage("no request file is taken"));
    }
    let mut filter = Asked::default();
    let mut left = rest;
    while let [arg, tail @ ..] = left {
        let (flag, inline) = match arg.split_once('=') {
            Some((f, v)) => (f, Some(v)),
            None => (*arg, None),
        };
        match flag {
            "--repo" => {
                if filter.repo.is_some() {
                    return Err(usage("--repo is given twice"));
                }
                let (value, next) = match inline {
                    Some(value) => (value, tail),
                    None => {
                        let [value, next @ ..] = tail else {
                            return Err(usage("--repo needs a value"));
                        };
                        if value.starts_with("--") {
                            return Err(usage("--repo needs a value"));
                        }
                        (*value, next)
                    }
                };
                if !is_repo(value) {
                    return Err(usage(&format!("invalid repository {value:?}")));
                }
                filter.repo = Some(value.to_owned());
                left = next;
            }
            _ => return Err(usage(&format!("unexpected argument {arg:?}"))),
        }
    }
    Ok(Some(filter))
}

#[derive(Deserialize)]
struct RawBlockedDoc {
    task: Task,
    item: String,
    #[serde(default)]
    host: Option<String>,
    #[serde(default)]
    assignment: Option<RawAssignment>,
    #[serde(default)]
    waiver: Option<String>,
    #[serde(default)]
    start: Option<Value>,
    state: String,
    reasons: Vec<RawReason>,
}

#[derive(Deserialize)]
struct RawAssignment {
    seat: String,
    tree_host: String,
    handoff_seq: Value,
    created_at: String,
}

#[derive(Deserialize)]
struct RawReason {
    code: String,
    reference: String,
    since: String,
    detail: String,
    clears: String,
}

#[derive(Serialize)]
struct AssignmentRow {
    seat: String,
    tree_host: String,
    handoff_seq: Option<u64>,
    created_at: String,
}

#[derive(Serialize)]
struct ReasonRow {
    code: String,
    reference: String,
    since: String,
    detail: String,
    clears: String,
}

#[derive(Serialize)]
struct BlockedRow {
    task: Task,
    revision: u64,
    item: String,
    host: Option<String>,
    assignment: Option<AssignmentRow>,
    waiver: Option<String>,
    state: &'static str,
    reasons: Vec<ReasonRow>,
}

#[derive(Serialize)]
struct DocError {
    key: String,
    error: String,
}

fn parse_key(key: &str) -> Option<Task> {
    let rest = key.strip_prefix(PREFIX)?;
    let (repo_tok, issue_str) = rest.split_once('.')?;
    if issue_str.is_empty()
        || issue_str.starts_with(['0', '+'])
        || !issue_str.bytes().all(|b| b.is_ascii_digit())
    {
        return None;
    }
    let repo = read_key_token(repo_tok).ok()?;
    if !is_repo(&repo) {
        return None;
    }
    let issue = issue_str.parse::<u64>().ok().filter(|n| *n > 0)?;
    Some(Task { repo, issue })
}

fn key_matches_repo(key: &str, key_task: Option<&Task>, wanted: &str) -> bool {
    if let Some(task) = key_task {
        return task.repo == wanted;
    }
    let Some(rest) = key.strip_prefix(PREFIX) else {
        return false;
    };
    let Ok(token) = key_token(wanted) else {
        return false;
    };
    rest == token || rest.starts_with(&format!("{token}."))
}

fn is_compact_stamp(s: &str) -> bool {
    let b = s.as_bytes();
    b.len() == 16
        && b[..8].iter().all(u8::is_ascii_digit)
        && b[8] == b'T'
        && b[9..15].iter().all(u8::is_ascii_digit)
        && b[15] == b'Z'
}

fn decode(key_task: Option<Task>, doc: Doc) -> Result<BlockedRow, String> {
    let Some(expected) = key_task else {
        return Err("invalid blocked document key".into());
    };
    let raw: RawBlockedDoc = match serde_json::from_value(doc.value) {
        Ok(raw) => raw,
        Err(e) => return Err(redact::line(&e.to_string())),
    };
    if raw.task != expected {
        return Err("task does not match document key".into());
    }
    if raw.state != "blocked" {
        let got = redact::line(&raw.state);
        return Err(format!("expected state \"blocked\", got {got:?}"));
    }
    let item_len = raw.item.chars().count();
    if item_len == 0 || item_len > 64 {
        return Err("invalid item".into());
    }
    if raw.start.as_ref().is_some_and(|v| !v.is_null()) {
        return Err("start must be null while blocked".into());
    }
    let assignment = match raw.assignment {
        Some(a) => {
            if !is_seat(&a.seat) {
                return Err("invalid assignment seat".into());
            }
            let handoff_seq = if a.handoff_seq.is_null() {
                None
            } else if let Some(seq) = a.handoff_seq.as_u64() {
                Some(seq)
            } else {
                return Err("invalid assignment handoff_seq".into());
            };
            Some(AssignmentRow {
                seat: redact::line(&a.seat),
                tree_host: redact::line(&a.tree_host),
                handoff_seq,
                created_at: redact::line(&a.created_at),
            })
        }
        None => None,
    };
    for r in &raw.reasons {
        if !is_compact_stamp(&r.since) {
            return Err("invalid reason timestamp".into());
        }
    }
    let reasons = raw
        .reasons
        .iter()
        .map(|r| ReasonRow {
            code: redact::line(&r.code),
            reference: redact::line(&r.reference),
            since: redact::line(&r.since),
            detail: redact::line(&r.detail),
            clears: redact::line(&r.clears),
        })
        .collect();
    Ok(BlockedRow {
        task: raw.task,
        revision: doc.revision.0,
        item: redact::line(&raw.item),
        host: raw.host.as_deref().map(redact::line),
        assignment,
        waiver: raw.waiver.as_deref().map(redact::line),
        state: "blocked",
        reasons,
    })
}

fn render_text(rows: &[BlockedRow], errors: &[DocError], filter: &Asked) -> String {
    let mut out = String::new();
    if rows.is_empty() {
        let _ = match &filter.repo {
            Some(repo) => writeln!(out, "no blocked tasks for {repo}"),
            None => writeln!(out, "no blocked tasks"),
        };
    } else {
        for row in rows {
            let mut parts = Vec::new();
            if !row.item.is_empty() {
                parts.push(format!("item {}", row.item));
            }
            if let Some(host) = row.host.as_deref().filter(|h| !h.is_empty()) {
                parts.push(format!("host {host}"));
            }
            if let Some(a) = &row.assignment {
                parts.push(format!("seat {}", a.seat));
            }
            if let Some(waiver) = row.waiver.as_deref().filter(|w| !w.is_empty()) {
                parts.push(format!("waiver {waiver}"));
            }
            let (repo, issue, rev) = (&row.task.repo, row.task.issue, row.revision);
            if parts.is_empty() {
                let _ = writeln!(out, "{repo}#{issue} (rev {rev})");
            } else {
                let meta = parts.join(", ");
                let _ = writeln!(out, "{repo}#{issue} (rev {rev}) {meta}");
            }
            if row.reasons.is_empty() {
                let _ = writeln!(out, "  (no reasons)");
            } else {
                for r in &row.reasons {
                    let ReasonRow {
                        code,
                        reference,
                        since,
                        detail,
                        clears,
                    } = r;
                    let _ = writeln!(
                        out,
                        "  {code} {reference} since {since}: {detail}; clears when: {clears}"
                    );
                }
            }
        }
    }
    for err in errors {
        let (key, why) = (&err.key, &err.error);
        let _ = writeln!(out, "warning: unreadable document {key}: {why}");
    }
    out
}

/// Read all `doc.coordinator.blocked.*` documents, filter according to `filter`,
/// and format both plain text and JSON output.
pub async fn show(hub: &dyn Hub, filter: &Asked) -> Result<Done> {
    let keys = hub.doc_keys(PREFIX).await?;
    let selected: Vec<(String, Option<Task>)> = keys
        .into_iter()
        .filter_map(|key| {
            let key_task = parse_key(&key);
            if let Some(wanted) = &filter.repo
                && !key_matches_repo(&key, key_task.as_ref(), wanted)
            {
                return None;
            }
            Some((key, key_task))
        })
        .collect();

    let mut rows = Vec::new();
    let mut errors = Vec::new();
    let mut reads = futures::stream::iter(selected)
        .map(|(key, key_task)| async move {
            let got = hub.doc_get(&key).await;
            (key, key_task, got)
        })
        .buffered(READS);
    while let Some((key, key_task, got)) = reads.next().await {
        match got {
            Ok(None) => {}
            Ok(Some(doc)) if doc.is_deleted() || doc.value["withdrawn"] == true => {}
            Ok(Some(doc)) => match decode(key_task, doc) {
                Ok(row) => rows.push(row),
                Err(why) => errors.push(DocError {
                    key: redact::line(&key),
                    error: redact::line(&why),
                }),
            },
            Err(e) => errors.push(DocError {
                key: redact::line(&key),
                error: redact::line(&e.to_string()),
            }),
        }
    }

    rows.sort_by(|a, b| a.task.cmp(&b.task));
    errors.sort_by(|a, b| a.key.cmp(&b.key));
    let text = render_text(&rows, &errors, filter);
    let value = json!({ "blocked": rows, "errors": errors });
    Ok(Done::new(value, text))
}
