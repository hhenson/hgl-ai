//! `hgl-ai coordinator triage [--repo REPO] [--json]`: inspect per-repository
//! triage state from `doc.coordinator.triage.*` (`doc.coordinator.triage.v1`,
//! #5575). It reads and never writes.
use crate::redact;
use anyhow::{Error, Result};
use futures::StreamExt;
use hgl_ai_kit::{
    Doc, Hub,
    command::{self, Done, Usage},
    hub::{is_repo, is_seat, key_token, read_key_token},
};
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::{fmt::Write, io::Read};

const PREFIX: &str = "doc.coordinator.triage.";
const READS: usize = 64;

pub const USAGE: &str = "usage: hgl-ai coordinator triage [--repo REPO] [--json]";

/// Filters for `hgl-ai coordinator triage`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Asked {
    pub repo: Option<String>,
}

/// Validate raw `triage` arguments before `command::parse` reads any file or
/// collapses repeated global flags (`--json`, `--host-file`, `--request`).
/// Returns `Ok(true)` for a valid `triage` invocation, `Ok(false)` for any
/// other subcommand, and `Err(Usage)` for invalid `triage` global flags.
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
    let is_triage = matches!(
        words.as_slice(),
        ["triage", ..] | ["coordinator", "triage", ..]
    );
    if !is_triage {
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

/// Parse raw command arguments, validating `triage` global flags before
/// [`command::parse`] reads any `--request` file or collapses duplicates.
pub fn parse_args(args: &[String], stdin: &mut dyn Read) -> Result<command::Ctx> {
    check_raw(args)?;
    command::parse(args, stdin)
}

/// The filter that the arguments ask for, or none where they ask something else.
/// Fails with [`Usage`] before a file or the hub is read.
pub fn asked(ctx: &command::Ctx) -> Result<Option<Asked>> {
    let args: Vec<&str> = ctx.args.iter().map(String::as_str).collect();
    let (["triage", rest @ ..] | ["coordinator", "triage", rest @ ..]) = args.as_slice() else {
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

/// An optional field of a type: absent is `None`; `null` is not of the type, and is refused.
fn some<'de, D, T>(d: D) -> std::result::Result<Option<T>, D::Error>
where
    D: serde::Deserializer<'de>,
    T: Deserialize<'de>,
{
    T::deserialize(d).map(Some)
}

#[derive(Deserialize)]
struct RawTriageDoc {
    repo: String,
    #[serde(default, deserialize_with = "some")]
    pass: Option<RawPass>,
    opened: Vec<u64>,
}

#[derive(Deserialize)]
struct RawPass {
    note: String,
    #[serde(default, deserialize_with = "some")]
    to: Option<String>,
    cause: String,
    at: String,
    place: u64,
    #[serde(default, deserialize_with = "some")]
    since: Option<String>,
    #[serde(default, deserialize_with = "some")]
    opened: Option<usize>,
    #[serde(default, deserialize_with = "some")]
    ended: Option<RawEnded>,
}

#[derive(Deserialize)]
struct RawEnded {
    at: String,
    how: String,
}

#[derive(Serialize)]
struct EndedRow {
    at: String,
    how: &'static str,
}

#[derive(Serialize)]
struct PassRow {
    note: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    to: Option<String>,
    cause: &'static str,
    at: String,
    place: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    since: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    opened: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    ended: Option<EndedRow>,
}

#[derive(Serialize)]
struct TriageRow {
    repo: String,
    revision: u64,
    state: &'static str,
    in_flight: bool,
    opened_count: usize,
    opened: Vec<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pass: Option<PassRow>,
}

#[derive(Serialize)]
struct DocError {
    key: String,
    error: String,
}

fn parse_key(key: &str) -> Option<String> {
    let repo_tok = key.strip_prefix(PREFIX)?;
    if repo_tok.is_empty() || repo_tok.contains('.') {
        return None;
    }
    let repo = read_key_token(repo_tok).ok()?;
    if !is_repo(&repo) {
        return None;
    }
    Some(repo)
}

fn key_matches_repo(key: &str, key_repo: Option<&str>, wanted: &str) -> bool {
    if let Some(repo) = key_repo {
        return repo == wanted;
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

fn is_note_id(s: &str) -> bool {
    let ok = |c: &u8| c.is_ascii_alphanumeric() || *c == b'_' || *c == b'-';
    let b = s.as_bytes();
    !b.is_empty() && b.len() <= 160 && b.iter().all(ok)
}

fn is_label(s: &str) -> bool {
    let ok = |c: &u8| c.is_ascii_lowercase() || c.is_ascii_digit() || *c == b'-';
    let b = s.as_bytes();
    !b.is_empty() && b.len() <= 32 && b[0].is_ascii_lowercase() && b[1..].iter().all(ok)
}

fn normalize_cause(cause: &str) -> &'static str {
    match cause {
        "daily" => "daily",
        "new-issues" => "new-issues",
        _ => "other",
    }
}

fn normalize_how(how: &str) -> &'static str {
    match how {
        "done" => "done",
        "failed" => "failed",
        "dropped" => "dropped",
        _ => "other",
    }
}

fn decode(key_repo: Option<String>, doc: Doc) -> Result<TriageRow, String> {
    let Some(expected) = key_repo else {
        return Err("invalid triage document key".into());
    };
    let raw: RawTriageDoc = match serde_json::from_value(doc.value) {
        Ok(raw) => raw,
        Err(e) => return Err(redact::line(&e.to_string())),
    };
    if raw.repo != expected {
        return Err("repository does not match document key".into());
    }
    if raw.opened.contains(&0) {
        return Err("invalid issue number 0 in opened".into());
    }
    let mut opened = raw.opened;
    opened.sort_unstable();
    opened.dedup();
    let pass = match raw.pass {
        Some(p) => {
            if !is_note_id(&p.note) {
                return Err("invalid pass note".into());
            }
            if !is_label(&p.cause) {
                return Err("invalid pass cause".into());
            }
            if p.place == 0 {
                return Err("invalid pass place".into());
            }
            if !is_compact_stamp(&p.at) {
                return Err("invalid pass timestamp".into());
            }
            if let Some(since) = &p.since
                && !is_compact_stamp(since)
            {
                return Err("invalid pass since timestamp".into());
            }
            if let Some(to) = &p.to
                && !is_seat(to)
            {
                return Err("invalid pass seat".into());
            }
            let ended = match p.ended {
                Some(e) => {
                    if !is_compact_stamp(&e.at) {
                        return Err("invalid pass ended timestamp".into());
                    }
                    if !is_label(&e.how) {
                        return Err("invalid pass ended outcome".into());
                    }
                    Some(EndedRow {
                        at: redact::line(&e.at),
                        how: normalize_how(&e.how),
                    })
                }
                None => None,
            };
            Some(PassRow {
                note: redact::line(&p.note),
                to: p.to.as_deref().map(redact::line),
                cause: normalize_cause(&p.cause),
                at: redact::line(&p.at),
                place: p.place,
                since: p.since.as_deref().map(redact::line),
                opened: p.opened,
                ended,
            })
        }
        None => None,
    };
    let (state, in_flight) = match &pass {
        None => ("idle", false),
        Some(p) if p.ended.is_none() => ("in-flight", true),
        Some(_) => ("ended", false),
    };
    let opened_count = opened.len();
    Ok(TriageRow {
        repo: redact::line(&raw.repo),
        revision: doc.revision.0,
        state,
        in_flight,
        opened_count,
        opened,
        pass,
    })
}

fn render_table(rows: &[TriageRow]) -> String {
    let mut grid = vec![vec![
        "REPO".to_owned(),
        "STATE".to_owned(),
        "SEAT".to_owned(),
        "TRIGGER".to_owned(),
        "LAST PASS".to_owned(),
        "ENDED".to_owned(),
        "OPENED".to_owned(),
        "NOTE".to_owned(),
    ]];
    for row in rows {
        let (state, seat, trigger, last_pass, ended, note) = match &row.pass {
            None => (
                "idle".to_owned(),
                "-".to_owned(),
                "-".to_owned(),
                "-".to_owned(),
                "-".to_owned(),
                "-".to_owned(),
            ),
            Some(pass) => {
                let (state, ended) = match &pass.ended {
                    None => ("in-flight".to_owned(), "-".to_owned()),
                    Some(end) => (format!("ended ({})", end.how), end.at.clone()),
                };
                let seat = pass.to.clone().unwrap_or_else(|| "-".to_owned());
                (
                    state,
                    seat,
                    pass.cause.to_owned(),
                    pass.at.clone(),
                    ended,
                    pass.note.clone(),
                )
            }
        };
        grid.push(vec![
            row.repo.clone(),
            state,
            seat,
            trigger,
            last_pass,
            ended,
            row.opened_count.to_string(),
            note,
        ]);
    }
    let cols = grid[0].len();
    let widths: Vec<usize> = (0..cols)
        .map(|i| grid.iter().map(|r| r[i].chars().count()).max().unwrap_or(0))
        .collect();
    let mut out = String::new();
    for r in &grid {
        let cells: Vec<String> = r
            .iter()
            .zip(&widths)
            .map(|(c, w)| format!("{c:<w$}"))
            .collect();
        out.push_str(cells.join("  ").trim_end());
        out.push('\n');
    }
    out
}

fn render_text(rows: &[TriageRow], errors: &[DocError], filter: &Asked) -> String {
    let mut out = String::new();
    if rows.is_empty() {
        let _ = match &filter.repo {
            Some(repo) => writeln!(out, "no triage state for {repo}"),
            None => writeln!(out, "no triage state"),
        };
    } else {
        out.push_str(&render_table(rows));
    }
    for err in errors {
        let (key, why) = (&err.key, &err.error);
        let _ = writeln!(out, "warning: unreadable document {key}: {why}");
    }
    out
}

/// Read `doc.coordinator.triage.*` documents, filter according to `filter`,
/// and format both plain text and JSON output.
pub async fn show(hub: &dyn Hub, filter: &Asked) -> Result<Done> {
    let keys = hub.doc_keys(PREFIX).await?;
    let selected: Vec<(String, Option<String>)> = keys
        .into_iter()
        .filter_map(|key| {
            let key_repo = parse_key(&key);
            if let Some(wanted) = &filter.repo
                && !key_matches_repo(&key, key_repo.as_deref(), wanted)
            {
                return None;
            }
            Some((key, key_repo))
        })
        .collect();

    let mut rows = Vec::new();
    let mut errors = Vec::new();
    let mut reads = futures::stream::iter(selected)
        .map(|(key, key_repo)| async move {
            let got = hub.doc_get(&key).await;
            (key, key_repo, got)
        })
        .buffered(READS);
    while let Some((key, key_repo, got)) = reads.next().await {
        match got {
            Ok(None) => {}
            Ok(Some(doc)) if doc.is_deleted() => {}
            Ok(Some(doc)) => match decode(key_repo, doc) {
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

    rows.sort_by(|a, b| a.repo.cmp(&b.repo));
    errors.sort_by(|a, b| a.key.cmp(&b.key).then_with(|| a.error.cmp(&b.error)));
    let text = render_text(&rows, &errors, filter);
    let value = json!({ "triage": rows, "errors": errors });
    Ok(Done::new(value, text))
}
