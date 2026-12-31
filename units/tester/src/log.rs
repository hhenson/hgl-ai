use crate::build::Summary;
use crate::config::Failed;
use crate::parse::xml;
use crate::reason;
use crate::redact::{redact_range, sensitive_ranges};
use anyhow::Context;
use hgl_ai_kit::failure_log::{self, CheckoutPaths, StepExcerpt};
use hgl_ai_kit::redact::credentials;
use serde_json::Value;
use std::borrow::Cow;
use std::io::{self, BufRead, BufReader, Read, Seek, SeekFrom};
use std::ops::Range;
use std::path::{Component, Path};

pub const MAX: u64 = 64 << 10;
// Redaction needs the complete source, including the start of a multiline match.
pub(crate) const MAX_REDACTION_LINE: u64 = 4 << 20;
pub(crate) const CHECKOUT_FILE: &str = "checkout-path";
pub(crate) const MAX_STATUS: u64 = 4 << 20;

// The extra component separator of a real artifact path distinguishes it
// from these opaque references. Resolve only against the local inventory.
const REFERENCE: &str = "artifacts/@";

pub(crate) fn report_reference(path: &str) -> String {
    use sha2::{Digest, Sha256};
    format!("{REFERENCE}{}", hex::encode(Sha256::digest(path)))
}

fn match_report(request: &str, path: &str) -> bool {
    request == path || (request.starts_with(REFERENCE) && report_reference(path) == request)
}

pub fn read(
    dir: &Path,
    summary: &Summary,
    step: Option<&str>,
    bytes: Option<&str>,
) -> Result<Vec<u8>, String> {
    let dir = open_dir(dir).map_err(|e| e.to_string())?;
    read_in(&dir, summary, step, bytes, LogView::Raw).map_err(|e| e.why)
}

/// Read a local excerpt for a shared transcript. The original files stay intact.
pub fn read_redacted(
    dir: &Path,
    summary: &Summary,
    step: Option<&str>,
    bytes: Option<&str>,
) -> Result<Vec<u8>, String> {
    let dir = open_dir(dir).map_err(|e| e.to_string())?;
    read_in(&dir, summary, step, bytes, LogView::Shared).map_err(|e| e.why)
}

/// Read a run under a trusted local root, without following symlinks in the run path.
pub fn read_retained(
    root: &Path,
    run: &Path,
    id: &str,
    host: &str,
    step: Option<&str>,
    bytes: Option<&str>,
) -> Option<Result<Vec<u8>, String>> {
    let dir = below(&open_dir(root).ok()?, run).ok()?;
    read_saved(&dir, id, host, step, bytes)
}

/// The error is a [`NoStep`] where the run has no log of `step`.
pub fn saved_redacted(
    dir: &Path,
    id: &str,
    host: &str,
    step: Option<&str>,
    bytes: Option<&str>,
) -> anyhow::Result<Vec<u8>> {
    let error = anyhow::Error::msg::<String>;
    let dir = open_attempt(dir, id)?;
    // A range that no log can have is told, whatever is left of the log.
    let gone = |why| match byte_range(bytes, 0) {
        Err(e) => error(e),
        Ok(_) => Gone(why).into(),
    };
    let Some(summary) = read_status(&dir, step).map_err(|e| error(e.to_string()))? else {
        let why = "log unavailable".to_owned();
        return Err(match status_gone(&dir) {
            true => gone(why),
            false => error(why),
        });
    };
    if summary.id != id || summary.host != host {
        return Err(error("log unavailable".into()));
    }
    read_in(&dir, &summary, step, bytes, LogView::Shared).map_err(|e| {
        if let Some(missing) = step.and_then(|step| NoStep::of(&summary, step)) {
            return missing.into();
        }
        match e.gone {
            true => gone(e.why),
            false => error(e.why),
        }
    })
}

fn open_attempt(dir: &Path, id: &str) -> anyhow::Result<LogDir> {
    let error = anyhow::Error::msg::<String>;
    let run = if dir.ends_with(id) {
        dir
    } else {
        dir.parent().context("no run directory")?
    };
    anyhow::ensure!(run.ends_with(id), "invalid log directory");
    let parent = run.parent().context("no log parent")?;
    let root = open_dir(parent).map_err(|e| error(e.to_string()))?;
    let relative = dir.strip_prefix(parent)?;
    below(&root, relative).map_err(|e| error(e.to_string()))
}

/// Add excerpts from this attempt's final log inventory to the outgoing note.
pub(crate) fn attach_failure_logs(
    path: &Path,
    id: &str,
    host: &str,
    limits: &Failed,
    body: &mut Value,
) {
    let Ok(dir) = open_attempt(path, id) else {
        return;
    };
    let Ok(Some(summary)) = read_status(&dir, None) else {
        return;
    };
    if summary.id != id || summary.host != host || summary.status != crate::build::BuildStatus::Fail
    {
        return;
    }

    let checkout = (|| {
        let file = open_file(&dir, Path::new(CHECKOUT_FILE)).ok()?;
        if !file.metadata().ok()?.is_file() {
            return None;
        }
        let mut path = String::new();
        file.take(MAX + 1).read_to_string(&mut path).ok()?;
        (path.len() as u64 <= MAX).then_some(path)
    })();
    let fallback = path.join("work/artifacts/pack");
    // Retained checkout files may predate the switch to step-visible paths.
    let checkout = checkout.as_deref().or_else(|| fallback.to_str());
    let checkout = checkout.map(|path| crate::exec::step_path(Path::new(path)));
    let checkout = checkout.as_deref();
    let paths = checkout.and_then(CheckoutPaths::new);
    let rows = match summary.tests.failures.is_empty() {
        true => body.clone(),
        false => Value::Null,
    };
    failure_log::attach_with_priority(body, checkout, |step| {
        if !summary.steps.iter().any(|row| {
            row.name == step && row.status == crate::build::StepStatus::Fail && row.log.is_some()
        }) {
            return None;
        }
        let view = LogView::Excerpt(paths.as_ref());
        let tail = read_in(&dir, &summary, Some(step), None, view).ok()?;
        let priority = reasons(&dir, &summary, &rows, step, limits, paths.as_ref());
        Some(StepExcerpt {
            priority: priority.into_iter().collect(),
            tail,
        })
    });
}

/// Why the tests of a failed step failed, from its own log and its reports, in at most the
/// lines that one test has for it. A step without a named test is searched whole, and so is
/// one whose reports alone name tests and give no reason.
fn reasons(
    dir: &LogDir,
    summary: &Summary,
    body: &Value,
    step: &str,
    limits: &Failed,
    checkout: Option<&CheckoutPaths<'_>>,
) -> Option<String> {
    let mut files: Vec<(Option<String>, Vec<Range<u64>>)> = Vec::new();
    let mut add = |source: Option<String>, part| match files.iter_mut().find(|f| f.0 == source) {
        Some((_, parts)) => parts.push(part),
        None => files.push((source, vec![part])),
    };
    for f in summary.tests.failures.iter().filter(|f| f.step == step) {
        add(f.source.clone(), f.start..f.end);
    }
    if summary.tests.failures.is_empty() {
        // A status that is too large to read has its failures in the result alone.
        let rows = body["tests"]["failures"].as_array().into_iter().flatten();
        for f in rows.filter(|f| f["step"] == step) {
            if let (Some(start), Some(end)) = (f["start"].as_u64(), f["end"].as_u64()) {
                add(f["source"].as_str().map(str::to_owned), start..end);
            }
        }
    }
    let whole = || (None, std::iter::once(0..u64::MAX).collect());
    let reports = files.iter().all(|(source, _)| source.is_some());
    if files.is_empty() {
        files.push(whole());
    }
    let read = |files: &[(Option<String>, Vec<Range<u64>>)]| {
        let open = |file: usize| open_output(dir, summary, step, files[file].0.as_deref());
        let mut pool = reason::Pool::new(limits);
        for (n, (source, parts)) in files.iter().enumerate() {
            if pool.full() {
                break;
            }
            // A report that is gone or not named by the run leaves the others.
            let Some(file) = open(n) else { continue };
            for part in parts {
                let _ = (&file)
                    .seek(SeekFrom::Start(part.start))
                    .and_then(|_| pool.read(n, &file, part.clone(), source.is_some()));
            }
        }
        let mut lines = Vec::new();
        for (n, wanted) in pool.wanted(files.len()).into_iter().enumerate() {
            if !wanted.is_empty()
                && let Some(file) = open(n)
                && let Ok(shown) =
                    reason::show(file, &wanted, checkout, limits.failed_line_bytes as usize)
            {
                lines.extend(shown.concat());
            }
        }
        (!lines.is_empty()).then(|| lines.join("\n"))
    };
    read(&files).or_else(|| reports.then(|| read(&[whole()])).flatten())
}

/// The log of a step, or one of its reports, by the checks of [`read_in`].
fn open_output(
    dir: &LogDir,
    summary: &Summary,
    step: &str,
    source: Option<&str>,
) -> Option<std::fs::File> {
    let name = source.unwrap_or(step);
    let opened = open_named(dir, summary, name).or_else(|e| {
        // A large inventory gives each report on request alone.
        let asked = source.and_then(|source| read_status(dir, Some(source)).ok()?);
        asked.map_or(Err(e), |summary| open_named(dir, &summary, name))
    });
    opened.ok().map(|(file, _)| file)
}

/// A file that the run has by its records is not there, as while its output is removed.
#[derive(Debug, thiserror::Error)]
#[error("{0}")]
pub(crate) struct Gone(String);

/// Whether a file that [`read_status`] needs is not there.
fn status_gone(dir: &LogDir) -> bool {
    let absent = |e: io::Error| e.kind() == io::ErrorKind::NotFound;
    match open_file(dir, Path::new(crate::store::STATUS_FILE)) {
        Err(e) => absent(e),
        Ok(file) => {
            file.metadata().is_ok_and(|m| m.len() > MAX_STATUS)
                && open_file(dir, Path::new(crate::store::LOG_INDEX)).is_err_and(absent)
        }
    }
}

/// Why [`read_in`] gives no bytes.
struct Unread {
    why: String,
    /// The summary names the file, and it is not there.
    gone: bool,
}

impl From<String> for Unread {
    fn from(why: String) -> Self {
        Self { why, gone: false }
    }
}

impl From<&str> for Unread {
    fn from(why: &str) -> Self {
        why.to_owned().into()
    }
}

/// A step was asked for that has no log. It holds the names that have one.
#[derive(Debug, thiserror::Error)]
#[error("no step of that name has a log, {}", with_log(.0))]
pub(crate) struct NoStep(Vec<String>);

fn with_log(names: &[String]) -> String {
    match names {
        [] => "and no other step has one yet".into(),
        names => format!("these have one: {}", names.join(", ")),
    }
}

impl NoStep {
    /// None where `step` has a log, and for a report: that is named by its path.
    fn of(summary: &Summary, step: &str) -> Option<Self> {
        if step.starts_with("artifacts/") {
            return None;
        }
        let mut names = Vec::new();
        for s in summary.steps.iter().filter(|s| s.log.is_some()) {
            names.push(s.name.clone());
            if s.first_attempt.is_some() {
                names.push(format!("{}@first", s.name));
            }
        }
        (!names.iter().any(|name| name == step)).then_some(Self(names))
    }
}

fn read_saved(
    dir: &LogDir,
    id: &str,
    host: &str,
    step: Option<&str>,
    bytes: Option<&str>,
) -> Option<Result<Vec<u8>, String>> {
    let s = read_status(dir, step)
        .ok()
        .flatten()
        .filter(|s| s.id == id && s.host == host)?;
    Some(read_in(dir, &s, step, bytes, LogView::Raw).map_err(|e| e.why))
}

enum LogView<'a> {
    Raw,
    Shared,
    Excerpt(Option<&'a CheckoutPaths<'a>>),
}

fn read_in(
    dir: &LogDir,
    summary: &Summary,
    step: Option<&str>,
    bytes: Option<&str>,
    view: LogView<'_>,
) -> Result<Vec<u8>, Unread> {
    let step = match step {
        Some(s) => s,
        None => {
            &summary
                .steps
                .iter()
                .find(|s| s.log.is_some() && !matches!(s.status.as_str(), "pass" | "skipped"))
                .or_else(|| summary.steps.iter().rev().find(|s| s.log.is_some()))
                .ok_or("build has run no step yet")?
                .name
        }
    };
    let (mut f, len) = open_named(dir, summary, step)?;
    let range = byte_range(bytes, len)?;
    let redaction = match view {
        LogView::Raw => None,
        LogView::Shared => Some((None, Keep::Head)),
        LogView::Excerpt(checkout) => Some((checkout, Keep::Tail)),
    };
    if let Some((checkout, keep)) = redaction {
        let input = f.take(len);
        let mut data = Vec::new();
        read_redacted_ranges(
            input,
            &[Span {
                range,
                most: MAX as usize,
                xml: false,
            }],
            checkout,
            keep,
            |_, part| {
                data = part;
            },
        )
        .map_err(|e| e.to_string())?;
        return Ok(data);
    }
    f.seek(SeekFrom::Start(range.start))
        .map_err(|e| e.to_string())?;
    let mut data = Vec::new();
    f.take(range.end - range.start)
        .read_to_end(&mut data)
        .map_err(|e| e.to_string())?;
    Ok(data)
}

/// The log of a step or a report that the summary names, and its length now.
fn open_named(dir: &LogDir, summary: &Summary, step: &str) -> Result<(std::fs::File, u64), Unread> {
    let step = if step.starts_with(REFERENCE) {
        summary
            .steps
            .iter()
            .flat_map(|row| {
                row.artifacts
                    .iter()
                    .chain(row.first_attempt.iter().flat_map(|a| &a.artifacts))
            })
            .find(|path| match_report(step, path))
            .ok_or("unknown report reference")?
            .as_str()
    } else {
        step
    };
    let rel = if let Some(s) = summary
        .steps
        .iter()
        .find(|s| s.name == step && s.log.is_some())
    {
        if !single_component(&s.name) {
            return Err("invalid step name".into());
        }
        format!("{}.log", s.name)
    } else if let Some(name) = step.strip_suffix("@first")
        && single_component(name)
        && summary
            .steps
            .iter()
            .any(|s| s.name == name && s.log.is_some() && s.first_attempt.is_some())
    {
        format!("{name}@first.log")
    } else if summary.steps.iter().any(|s| {
        let named = |stem: &str, artifacts: &[String]| {
            artifacts.iter().any(|a| a == step)
                && Path::new(step)
                    .strip_prefix(Path::new("artifacts").join(stem))
                    .is_ok_and(|p| !p.as_os_str().is_empty())
        };
        single_component(&s.name)
            && match &s.first_attempt {
                Some(first) => {
                    named(&format!("{}@first", s.name), &first.artifacts)
                        // A failed directory rename leaves the first
                        // inventory under its original step prefix.
                        || named(&s.name, &first.artifacts)
                        || named(&s.name, &s.artifacts)
                        || named(&format!("{}@retry", s.name), &s.artifacts)
                }
                None => named(&s.name, &s.artifacts),
            }
    }) {
        step.to_string()
    } else {
        return Err("file is not named by the build summary".into());
    };
    let path = Path::new(&rel);
    if !path.components().all(|c| matches!(c, Component::Normal(_))) {
        return Err("invalid log path".into());
    }
    let f = open_file(dir, path).map_err(|e| Unread {
        gone: e.kind() == io::ErrorKind::NotFound,
        why: e.to_string(),
    })?;
    let metadata = f.metadata().map_err(|e| e.to_string())?;
    if !metadata.is_file() {
        return Err("log is not a regular file".into());
    }
    Ok((f, metadata.len()))
}

/// What stays of a range that is longer than a reader takes.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Keep {
    /// Its first bytes.
    Head,
    /// Its last bytes.
    Tail,
    /// The first bytes of each of its lines.
    Lines,
}

/// A part of an input to mask.
pub(crate) struct Span {
    pub range: Range<u64>,
    /// The most masked bytes to keep of it, or of each of its lines.
    pub most: usize,
    /// Whether the reader decodes its entities. Otherwise they are text.
    pub xml: bool,
}

/// Several parts of one input, in one pass, sorted by their starts. `done` takes each as
/// soon as it is read.
pub(crate) fn redacted_lines(
    input: impl Read,
    parts: &[Span],
    checkout: Option<&CheckoutPaths<'_>>,
    done: impl FnMut(usize, Vec<u8>),
) -> io::Result<()> {
    read_redacted_ranges(input, parts, checkout, Keep::Lines, done)
}

/// A line as text with the same offsets, also where a compiler emits a non-UTF-8 diagnostic.
pub(crate) fn utf8(line: &mut [u8]) -> &str {
    let mut at = 0;
    while let Err(e) = std::str::from_utf8(&line[at..]) {
        at += e.valid_up_to();
        let count = e.error_len().unwrap_or(line.len() - at);
        line[at..at + count].fill(b'?');
        at += count;
    }
    std::str::from_utf8(line).unwrap()
}

// Snapshot length bounds a live read. A private-key block can start far
// before the requested bytes. Track it while streaming complete lines.
// A line too large to inspect safely is masked, even across buffers.
fn read_redacted_ranges(
    input: impl Read,
    parts: &[Span],
    checkout: Option<&CheckoutPaths<'_>>,
    keep: Keep,
    mut done: impl FnMut(usize, Vec<u8>),
) -> io::Result<()> {
    let mut reader = BufReader::new(input);
    let mut offset = 0u64;
    let mut outputs: Vec<Option<Vec<u8>>> = vec![Some(Vec::new()); parts.len()];
    // Each part before this one is done.
    let mut next = 0;
    let mut line = Vec::new();
    let mut private = false;
    let mut long = false;
    while next < parts.len() {
        line.clear();
        let n = (&mut reader)
            .take(MAX_REDACTION_LINE)
            .read_until(b'\n', &mut line)?;
        if n == 0 {
            break;
        }
        let end = offset + n as u64;
        let ends_line = line.ends_with(b"\n");
        let continued = n as u64 == MAX_REDACTION_LINE && !ends_line;
        let text = utf8(&mut line);
        let decoded = xml::unescape(text);
        let upper = decoded.to_ascii_uppercase();
        let began = upper.rfind("-----BEGIN ");
        let ended = upper.rfind("-----END ");
        let was_private = private;
        // A marker can span the cut of an overlong line. In doubt,
        // keep masking until the closing marker is visible.
        if continued {
            private = true;
        }
        if began.is_some() || ended.is_some() {
            if began > ended && upper[began.unwrap()..].contains("PRIVATE KEY-----") {
                private = true;
            } else if ended > began && upper[ended.unwrap()..].contains("PRIVATE KEY-----") {
                private = false;
            }
        }
        for (i, Span { range, most, xml }) in parts.iter().enumerate().skip(next) {
            if range.start >= end {
                break;
            }
            let Some(output) = &mut outputs[i] else {
                continue;
            };
            let start = (range.start.saturating_sub(offset) as usize).min(n);
            let stop = range.end.min(end).saturating_sub(offset) as usize;
            if start >= stop {
                if range.end <= end {
                    done(i, std::mem::take(output));
                    outputs[i] = None;
                }
                continue;
            }
            let line_end = stop == n && ends_line;
            let before = output.len();
            if long || continued || was_private {
                if !output.ends_with(b"[redacted]") {
                    output.extend_from_slice(b"[redacted]");
                }
                if !private && line_end {
                    output.push(b'\n');
                }
            } else if let Some(relative) = checkout.and_then(|paths| {
                let relative = paths.repository_line(&decoded);
                match &decoded {
                    Cow::Owned(_) => relative.or_else(|| paths.repository_line(text)),
                    Cow::Borrowed(_) => relative,
                }
            }) {
                // Both original views must pass credential masking before changing offsets.
                let clean = credentials(text) == text && credentials(&decoded) == decoded.as_ref();
                if let Some(paths) = checkout.filter(|_| clean && keep == Keep::Lines) {
                    // A line, or one text of a report's line: it cuts no path.
                    let part = text[start..stop].trim_end_matches('\n');
                    let part = relative_part(paths, part, *xml);
                    output.extend(redacted_excerpt(&part, 0..part.len()));
                    if line_end {
                        output.push(b'\n');
                    }
                } else if clean && start == 0 && stop == n {
                    output.extend(redacted_excerpt(&relative, 0..relative.len()));
                } else {
                    output.extend_from_slice(b"[redacted]");
                    if line_end {
                        output.push(b'\n');
                    }
                }
            } else {
                output.extend(redacted_excerpt(text, start..stop));
            }
            // Compact in batches so expansion cannot crowd out the end of the log.
            match keep {
                Keep::Tail if output.len() > 2 * most => retain_tail(output),
                Keep::Lines => shorten_line(output, before, *most),
                _ => {}
            }
            if range.end <= end || keep == Keep::Head && output.len() >= *most {
                done(i, kept(std::mem::take(output), *most, keep));
                outputs[i] = None;
            }
        }
        while outputs.get(next).is_some_and(Option::is_none) {
            next += 1;
        }
        long = continued;
        offset = end;
    }
    for (i, output) in outputs.into_iter().enumerate() {
        if let Some(output) = output {
            done(i, kept(output, parts[i].most, keep));
        }
    }
    Ok(())
}

/// A text with the paths of the checkout made relative, and its entities still as entities
/// if it is XML. One that is not keeps its text, and is masked if only decoding shows a path.
fn relative_part(paths: &CheckoutPaths<'_>, part: &str, xml: bool) -> String {
    let decoded = xml::unescape(part);
    if xml && let Some(relative) = paths.repository_line(&decoded) {
        return relative
            .replace('&', "&amp;")
            .replace('\n', "&#10;")
            .replace('\r', "&#13;");
    }
    let relative = paths.repository_line(part);
    let relative = relative.unwrap_or_else(|| part.to_owned());
    match paths.repository_line(&xml::unescape(&relative)) {
        Some(_) => "[redacted]".into(),
        None => relative,
    }
}

fn kept(mut output: Vec<u8>, most: usize, keep: Keep) -> Vec<u8> {
    match keep {
        Keep::Head => output.truncate(most),
        Keep::Tail => retain_tail(&mut output),
        Keep::Lines => {}
    }
    output
}

/// Keep the first `most` bytes of the line that starts at `start`, and its line break.
fn shorten_line(output: &mut Vec<u8>, start: usize, most: usize) {
    if output.len() - start <= most {
        return;
    }
    let ended = output.ends_with(b"\n");
    let mut end = start + most;
    while output[end] & 0xc0 == 0x80 {
        end -= 1;
    }
    // The rest of a long log must not stay allocated.
    output.truncate(end);
    output.shrink_to_fit();
    output.extend_from_slice("…".as_bytes());
    if ended {
        output.push(b'\n');
    }
}

fn retain_tail(output: &mut Vec<u8>) {
    let mut start = output.len().saturating_sub(MAX as usize);
    while output.get(start).is_some_and(|byte| byte & 0xc0 == 0x80) {
        start += 1;
    }
    drop(output.drain(..start));
}

fn redacted_excerpt(source: &str, range: Range<usize>) -> Vec<u8> {
    // XML reports can be artifacts or can appear inside a step's log.
    let Cow::Owned(decoded) = xml::unescape(source) else {
        return redact_range(source, range, std::iter::empty());
    };
    let mut original_offset = xml::original_offsets(source);
    let end = range.end;
    let decoded_masks = sensitive_ranges(&decoded)
        .map(|m| original_offset(m.start)..original_offset(m.end))
        .take_while(|m| m.start < end);
    redact_range(source, range, decoded_masks)
}

fn byte_range(bytes: Option<&str>, len: u64) -> Result<Range<u64>, String> {
    let (start, end) = if let Some(r) = bytes {
        let (a, b) = r.split_once('-').ok_or("--bytes START-END")?;
        let a: u64 = a.parse().map_err(|_| "--bytes START-END")?;
        let b: u64 = b.parse().map_err(|_| "--bytes START-END")?;
        (a.min(len), b.min(len).max(a.min(len)))
    } else {
        (len.saturating_sub(MAX), len)
    };
    Ok(start..end.min(start.saturating_add(MAX)))
}

fn single_component(name: &str) -> bool {
    let mut parts = Path::new(name).components();
    matches!(parts.next(), Some(Component::Normal(_)))
        && parts.next().is_none()
        && name != "."
        && !name.contains('/')
}

fn optional_file(file: io::Result<std::fs::File>) -> io::Result<Option<std::fs::File>> {
    match file {
        Ok(file) => Ok(Some(file)),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    }
}

fn read_index(dir: &LogDir, requested: Option<&str>) -> io::Result<Option<Summary>> {
    let Some(file) = optional_file(open_file(dir, Path::new(crate::store::LOG_INDEX)))? else {
        return Ok(None);
    };
    let meta = file.metadata()?;
    if !meta.is_file() {
        return Ok(None);
    }
    let mut input = BufReader::new(file.take(meta.len()));
    let mut line = Vec::new();
    input
        .by_ref()
        .take(MAX_STATUS + 1)
        .read_until(b'\n', &mut line)?;
    if line.len() as u64 > MAX_STATUS || !line.ends_with(b"\n") {
        return Ok(None);
    }
    let mut summary: Summary = serde_json::from_slice(&line)?;
    if let Some(path) = requested.filter(|s| s.starts_with("artifacts/")) {
        // Restore only the requested entry. read_in still checks the step
        // and attempt prefix and walks every component without following links.
        loop {
            line.clear();
            if input.by_ref().take(8192).read_until(b'\n', &mut line)? == 0 {
                break;
            }
            if !line.ends_with(b"\n") {
                return Ok(None);
            }
            let (i, earlier, name): (usize, bool, String) = serde_json::from_slice(&line)?;
            if match_report(path, &name) {
                let Some(row) = summary.steps.get_mut(i) else {
                    return Ok(None);
                };
                if earlier {
                    let Some(first) = &mut row.first_attempt else {
                        return Ok(None);
                    };
                    first.artifacts.push(name);
                } else {
                    row.artifacts.push(name);
                }
                break;
            }
        }
    }
    Ok(Some(summary))
}

fn read_status(dir: &LogDir, requested: Option<&str>) -> io::Result<Option<Summary>> {
    let Some(file) = optional_file(open_file(dir, Path::new(crate::store::STATUS_FILE)))? else {
        return Ok(None);
    };
    let meta = file.metadata()?;
    if !meta.is_file() {
        return Ok(None);
    }
    if meta.len() > MAX_STATUS {
        return read_index(dir, requested);
    }
    let mut data = Vec::new();
    file.take(MAX_STATUS + 1).read_to_end(&mut data)?;
    if data.len() as u64 > MAX_STATUS {
        return Ok(None);
    }
    Ok(serde_json::from_slice(&data).ok())
}

#[cfg(unix)]
type LogDir = std::fs::File;
#[cfg(windows)]
type LogDir = hgl_ai_kit::windows::Directory;

#[cfg(windows)]
fn open_dir(dir: &Path) -> io::Result<LogDir> {
    LogDir::open(dir, false)
}

#[cfg(windows)]
fn below(dir: &LogDir, path: &Path) -> io::Result<LogDir> {
    hgl_ai_kit::windows::validate(path)?;
    if !path.is_relative() {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    open_dir(&dir.path().join(path))
}

#[cfg(windows)]
fn open_file(dir: &LogDir, path: &Path) -> io::Result<std::fs::File> {
    let invalid = || io::Error::other("invalid log path");
    let parent = below(dir, path.parent().ok_or_else(invalid)?)?;
    parent.snapshot(
        path.file_name()
            .and_then(|s| s.to_str())
            .ok_or_else(invalid)?,
    )
}

#[cfg(unix)]
use open_file as below;

#[cfg(unix)]
fn open_dir(dir: &Path) -> std::io::Result<std::fs::File> {
    use std::os::unix::fs::OpenOptionsExt;
    std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
        .open(dir)
}

// Resolve each component under a held directory descriptor; never follow a symlink,
// even if a build replaces one while a request is being served.
#[cfg(unix)]
fn open_file(dir: &LogDir, path: &Path) -> std::io::Result<std::fs::File> {
    use std::ffi::CString;
    use std::os::fd::{AsRawFd, FromRawFd};
    use std::os::unix::ffi::OsStrExt;
    let mut current = dir.try_clone()?;
    let mut parts = path.components().peekable();
    while let Some(part) = parts.next() {
        let Component::Normal(name) = part else {
            return Err(std::io::Error::other("invalid path"));
        };
        let name =
            CString::new(name.as_bytes()).map_err(|_| std::io::Error::other("invalid path"))?;
        let flags = libc::O_RDONLY
            | libc::O_NOFOLLOW
            | libc::O_CLOEXEC
            | libc::O_NONBLOCK
            | if parts.peek().is_some() {
                libc::O_DIRECTORY
            } else {
                0
            };
        // SAFETY: the directory descriptor and NUL-terminated name stay live for openat.
        let fd = unsafe { libc::openat(current.as_raw_fd(), name.as_ptr(), flags) };
        if fd < 0 {
            return Err(std::io::Error::last_os_error());
        }
        // SAFETY: openat returned a new owned descriptor.
        current = unsafe { std::fs::File::from_raw_fd(fd) };
    }
    Ok(current)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::build::{StepStatus, StepSummary};

    fn summary() -> Summary {
        serde_json::from_value(serde_json::json!({
            "v": 1, "id": "id", "repo": "repo", "host": "host", "platform": "linux",
            "executor": "local", "status": "pass", "started_at": "now", "log_dir": "", "steps": []
        }))
        .unwrap()
    }

    #[test]
    fn failure_excerpts_use_step_paths_for_default_and_recorded_packs() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().canonicalize().unwrap().join("id");
        std::fs::create_dir(&dir).unwrap();
        let mut s = summary();
        s.status = crate::build::BuildStatus::Fail;
        let mut row = StepSummary::new("suite", StepStatus::Fail);
        row.log = Some("suite.log".into());
        s.steps.push(row);
        crate::store::write_final(&dir, &s).unwrap();

        let fallback = dir.join("work/artifacts/pack");
        let scratch = root.path().canonicalize().unwrap().join("scratch/pack");
        for (pack, recorded) in [(&fallback, false), (&scratch, true)] {
            let stored = pack.to_str().unwrap();
            if recorded {
                std::fs::write(dir.join(CHECKOUT_FILE), stored).unwrap();
            }
            #[cfg(windows)]
            let visible = stored.strip_prefix(r"\\?\").unwrap();
            #[cfg(unix)]
            let visible = stored;
            let separator = std::path::MAIN_SEPARATOR;
            let diagnostic = format!("Diff in {visible}{separator}suite.rs:17:");
            let sibling = format!("Diff in {visible}-other{separator}suite.rs:18:");
            std::fs::write(dir.join("suite.log"), format!("{diagnostic}\n{sibling}\n")).unwrap();
            let mut body = serde_json::to_value(&s).unwrap();
            body["errors"] = serde_json::json!([{"step": "suite", "message": diagnostic}]);
            attach_failure_logs(&dir, "id", "host", &Failed::default(), &mut body);
            assert_eq!(
                body["failure_logs"][0]["text"],
                "Diff in suite.rs:17:\nDiff in suite.rs:17:\n[redacted]\n"
            );
        }
    }

    /// hgl-ai#7234
    #[test]
    fn an_excerpt_starts_with_the_reasons_of_its_step() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().canonicalize().unwrap().join("id");
        std::fs::create_dir(&dir).unwrap();
        let pack = dir.join("work/artifacts/pack");
        let error = format!("{}: error: token=hunter2", pack.join("a.cpp:3:5").display());
        let place = format!("{}: error: no x", pack.join("b.cpp:3:5").display());
        let head = format!("{place}\n\n{error}\n\n");
        let log = format!("{head}{}the end\n", "warning: unused\n".repeat(9000));
        std::fs::write(dir.join("suite.log"), &log).unwrap();
        // One step names no test, and of the other the failed test is not at the error.
        for (named, want) in [
            (false, "b.cpp:3:5: error: no x\n[redacted]\n"),
            (true, "why\n"),
        ] {
            let mut s = summary();
            s.status = crate::build::BuildStatus::Fail;
            let mut row = StepSummary::new("suite", StepStatus::Fail);
            row.log = Some("suite.log".into());
            s.steps.push(row);
            if named {
                s.tests.failures.push(crate::build::TestFailure {
                    step: "suite".into(),
                    name: "t".into(),
                    message: "why".into(),
                    start: head.len() as u64,
                    end: log.len() as u64,
                    source: None,
                });
            }
            crate::store::write_final(&dir, &s).unwrap();
            let mut body = serde_json::to_value(&s).unwrap();
            attach_failure_logs(&dir, "id", "host", &Failed::default(), &mut body);
            let text = body["failure_logs"][0]["text"].as_str().unwrap();
            assert!(text.starts_with(want), "{}", &text[..200]);
            assert_eq!(text.contains("no x"), !named);
            assert!(text.ends_with("the end\n") && !text.contains("hunter2"));
        }
    }

    /// hgl-ai#7234: also where the status is too large to hold the failures.
    #[test]
    fn an_excerpt_has_the_reasons_of_a_report() {
        for (names, reason, want) in [
            (1, "panicked", "thread 'a' panicked at a.rs:1:1:\nwhy "),
            (40_000, "panicked", "thread 'a' panicked at a.rs:1:1:\nwhy "),
            // A report that is gone leaves the step's log.
            (1, "gone", "error: of the log\n"),
        ] {
            let root = tempfile::tempdir().unwrap();
            let dir = root.path().canonicalize().unwrap().join("id");
            let report = "artifacts/suite/result.xml";
            std::fs::create_dir_all(dir.join("artifacts/suite")).unwrap();
            let head = "<testcase name=\"b\"/>\n";
            let text = format!(
                "{head}<testcase name=\"a\">\n<failure>thread 'a' panicked at a.rs:1:1:\nwhy token=hunter2\n</failure></testcase>"
            );
            if reason != "gone" {
                std::fs::write(dir.join(report), &text).unwrap();
            }
            let log = format!("error: of the log\n\n{}", "passed\n".repeat(9000));
            std::fs::write(dir.join("suite.log"), log).unwrap();
            let mut s = summary();
            s.status = crate::build::BuildStatus::Fail;
            let mut row = StepSummary::new("suite", StepStatus::Fail);
            row.log = Some("suite.log".into());
            let other = |n| format!("artifacts/suite/{n:0100}.xml");
            row.artifacts = (1..names).map(other).collect();
            row.artifacts.push(report.into());
            s.steps.push(row);
            s.tests.failures.push(crate::build::TestFailure {
                step: "suite".into(),
                name: "a".into(),
                message: "clipped".into(),
                start: head.len() as u64,
                end: text.len() as u64,
                source: Some(report.into()),
            });
            crate::store::write_final(&dir, &s).unwrap();
            assert_eq!(names > 1, dir.join(crate::store::LOG_INDEX).exists());
            let mut body = serde_json::to_value(crate::summary::bounded(&s)).unwrap();
            attach_failure_logs(&dir, "id", "host", &Failed::default(), &mut body);
            let text = body["failure_logs"][0]["text"].as_str().unwrap();
            assert!(text.contains(want), "{}", &text[..200]);
            assert!(text.find(want) < text.find("clipped"));
            assert!(!text.contains("hunter2"));
        }
    }

    /// hgl-ai#7234: the path of a report's text is made relative, and no other shown.
    #[cfg(unix)]
    #[test]
    fn a_text_of_a_reports_line_keeps_its_relative_path() {
        let checkout = ["/", "home", "/fixture/checkout"].concat();
        let paths = CheckoutPaths::new(&checkout).unwrap();
        let text = format!("{checkout}/a.cpp:3: no x");
        let line = format!("<failure file=\"{checkout}/b.cpp\" message=\"{text}\"/>\n");
        let read = |line: &str, text: &str, xml| {
            let start = line.find(text).unwrap() as u64;
            let range = start..start + text.len() as u64;
            let wanted = [reason::Wanted::Lines { range, xml }];
            let shown = reason::show(line.as_bytes(), &wanted, Some(&paths), 300).unwrap();
            shown.concat().join("|")
        };
        let of = |line: &str, text: &str| read(line, text, true);
        assert_eq!(of(&line, &text), "a.cpp:3: no x");
        let secret = line.replace("no x", "password=hunter2");
        let text = text.replace("no x", "password=hunter2");
        assert_eq!(of(&secret, &text), "[redacted]");
        // Entities are decoded once in XML, and are text in a `CDATA` section and in a log.
        let text = format!("{checkout}/a.cpp:3: &lt; &amp;lt;&#10;b");
        let line = format!("<failure><![CDATA[{text}]]></failure>\n");
        assert_eq!(read(&line, &text, true), "a.cpp:3: < &lt; b");
        let raw = "a.cpp:3: &lt; &amp;lt;&#10;b";
        assert_eq!(read(&line, &text, false), raw);
        let whole = format!("{text}\n");
        assert_eq!(read(&whole, &whole, false), raw);
        // A path that only decoding shows.
        let hidden = text.replace('/', "&#47;");
        let line = line.replace(&text, &hidden);
        assert_eq!(read(&line, &hidden, true), "a.cpp:3: < &lt; b");
        assert_eq!(read(&line, &hidden, false), "[redacted]");
    }

    /// hgl-ai#7234: so that what takes it holds no more than it needs.
    #[test]
    fn a_part_is_given_away_before_the_next_one_is_read() {
        struct Counted<'a>(&'a [u8], &'a std::cell::Cell<usize>);
        impl Read for Counted<'_> {
            fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
                let n = self.0.read(out)?;
                self.1.set(self.1.get() + n);
                Ok(n)
            }
        }
        let line = format!("{}\n", "x".repeat(100 << 10));
        let log = line.repeat(5);
        let part = |range, most| Span {
            range,
            most,
            xml: false,
        };
        let of = |n: usize| {
            let start = (n * line.len()) as u64;
            part(start..start + line.len() as u64, usize::MAX)
        };
        // The second part starts in the first one and goes on after it.
        let all = 0..2 * line.len() as u64;
        let parts = [of(0), part(all, 10), of(3)];
        let read = std::cell::Cell::new(0);
        let mut seen = Vec::new();
        redacted_lines(Counted(log.as_bytes(), &read), &parts, None, |n, masked| {
            seen.push((n, masked.len(), read.get().div_ceil(line.len())));
        })
        .unwrap();
        let long = line.len();
        assert_eq!(seen, [(0, long, 2), (1, 2 * 14, 3), (2, long, 5)]);
    }

    #[test]
    fn oversized_inventory_keeps_log_and_report_ranges_readable() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("id");
        let mut s = summary();
        let mut row = StepSummary::new("suite", StepStatus::Fail);
        row.log = Some("suite.log".into());
        row.artifacts = (1..=1000)
            .flat_map(|n| (0..39).map(move |i| format!("artifacts/suite/{n}/0/{i:080}.xml")))
            .collect();
        let report = row.artifacts.last().unwrap().clone();
        s.steps.push(row);
        std::fs::create_dir_all(dir.join(&report).parent().unwrap()).unwrap();
        std::fs::write(dir.join(&report), b"test report").unwrap();
        std::fs::write(dir.join("suite.log"), b"test output").unwrap();
        std::fs::write(dir.join("artifacts/suite/other"), b"not in inventory").unwrap();
        crate::store::write_final(&dir, &s).unwrap();
        assert!(
            dir.join(crate::store::STATUS_FILE)
                .metadata()
                .unwrap()
                .len()
                > MAX_STATUS
        );
        let excerpt = |step: &str| saved_redacted(&dir, "id", "host", Some(step), Some("5-11"));
        assert_eq!(excerpt("suite").unwrap(), b"output");
        assert_eq!(excerpt(&report).unwrap(), b"report");
        assert_eq!(excerpt(&report_reference(&report)).unwrap(), b"report");
        assert!(excerpt(&report_reference("artifacts/suite/other")).is_err());
        assert!(excerpt("artifacts/suite/other").is_err());
    }

    #[test]
    fn a_missing_step_names_the_logs_of_the_run_and_of_no_other_directory() {
        let base = tempfile::tempdir().unwrap();
        let task = base.path().join("task");
        let dir = task.join("id");
        std::fs::create_dir_all(&dir).unwrap();
        let mut s = summary();
        let mut row = StepSummary::new("suite", StepStatus::Pass);
        row.log = Some("suite.log".into());
        row.first_attempt = Some(Box::new(crate::build::FailedAttempt {
            exit: Some(1),
            reason: None,
            wall_ms: 1,
            log_bytes: 0,
            errors: 0,
            warnings: 0,
            artifacts: Vec::new(),
        }));
        s.steps.push(row);
        crate::store::write_final(&dir, &s).unwrap();
        let ask = |task: &Path, step: &str| {
            saved_redacted(&task.join("id"), "id", "host", Some(step), None).unwrap_err()
        };
        let missing = ask(&task, "other");
        assert!(missing.is::<NoStep>());
        assert_eq!(
            missing.to_string(),
            "no step of that name has a log, these have one: suite, suite@first"
        );
        assert!(!ask(&task, "artifacts/other/report").is::<NoStep>());
        // The same run, id and host, behind a link in place of the task's directory.
        #[cfg(unix)]
        {
            let link = base.path().join("link");
            std::os::unix::fs::symlink(&task, &link).unwrap();
            let refused = ask(&link, "other");
            assert!(!refused.is::<NoStep>(), "{refused}");
            assert!(!refused.to_string().contains("suite"), "{refused}");
        }
    }

    #[test]
    fn untrusted_summary_cannot_expand_file_access() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("artifacts/check")).unwrap();
        std::fs::write(dir.path().join("artifacts/check/report"), b"ok").unwrap();
        std::fs::write(dir.path().join("secret"), b"secret").unwrap();
        let mut s = summary();
        let mut step = StepSummary::new("check", StepStatus::Pass);
        step.log = Some("ignored".into());
        step.artifacts = vec![
            "artifacts/check/report".into(),
            "secret".into(),
            "artifacts/other/report".into(),
        ];
        s.steps.push(step);
        assert_eq!(
            read(dir.path(), &s, Some("artifacts/check/report"), None).unwrap(),
            b"ok"
        );
        assert!(read(dir.path(), &s, Some("secret"), None).is_err());
        assert!(read(dir.path(), &s, Some("artifacts/other/report"), None).is_err());
        assert!(
            read(
                dir.path(),
                &s,
                Some(&report_reference("artifacts/other/report")),
                None
            )
            .is_err()
        );
        s.steps[0].name = "nested/step".into();
        assert!(read(dir.path(), &s, Some("nested/step"), None).is_err());
    }

    #[test]
    fn redacted_report_range_masks_secrets_at_both_slice_boundaries() {
        let dir = tempfile::tempdir().unwrap();
        let name = "artifacts/check/report.xml";
        std::fs::create_dir_all(dir.path().join("artifacts/check")).unwrap();
        let report = concat!(
            "<testsuite><testcase name=\"check\"><failure>",
            "password=HEAD_SENTINEL assertion failed token=END_SENTINEL",
            "</failure></testcase></testsuite>"
        );
        std::fs::write(dir.path().join(name), report).unwrap();
        let mut s = summary();
        let mut step = StepSummary::new("check", StepStatus::Fail);
        step.artifacts.push(name.into());
        s.steps.push(step);
        let start = report.find("HEAD_SENTINEL").unwrap() + 5;
        let end = report.find("END_SENTINEL").unwrap() + 5;
        let range = format!("{start}-{end}");
        let excerpt = read_redacted(dir.path(), &s, Some(name), Some(&range)).unwrap();
        assert_eq!(excerpt, b"[redacted] assertion failed [redacted]");
        let raw = read(dir.path(), &s, Some(name), Some(&range)).unwrap();
        assert_eq!(raw, report.as_bytes()[start..end]);
    }

    #[test]
    fn redacted_junit_attribute_masks_full_diagnostic_and_inner_slices() {
        let dir = tempfile::tempdir().unwrap();
        let name = "artifacts/check/report.xml";
        std::fs::create_dir_all(dir.path().join("artifacts/check")).unwrap();
        let report = concat!(
            "<testsuite name=\"setup &amp; check\">",
            "<testcase name=\"check\"><failure message=\"",
            "visible password=&quot;REVIEW_ONLY_SAMPLE WIDER_MARKER&quot; and ",
            "t&#111;ken=&#x27;NUMERIC&#x1F4A0;&amp;MARKER EXTRA&#39; assertion",
            "\"/></testcase></testsuite>"
        );
        std::fs::write(dir.path().join(name), report).unwrap();
        let mut s = summary();
        let mut step = StepSummary::new("check", StepStatus::Fail);
        step.artifacts.push(name.into());
        s.steps.push(step);
        let parsed = crate::parse::parse(
            crate::recipe::ParserKind::Junit,
            b"",
            None,
            &crate::parse::Reports {
                files: vec![(name.into(), report.as_bytes())],
            },
        );
        let failure = &parsed.tests[0];
        let range = format!("{}-{}", failure.start, failure.end);
        let excerpt = read_redacted(dir.path(), &s, Some(name), Some(&range)).unwrap();
        assert_eq!(
            excerpt,
            b"<testcase name=\"check\"><failure message=\"visible [redacted] and [redacted] assertion\"/></testcase>"
        );

        for marker in ["REVIEW_ONLY_SAMPLE", "WIDER_MARKER", "&#x1F4A0;", "EXTRA"] {
            let start = report.find(marker).unwrap() + 1;
            let end = start + 3;
            let range = format!("{start}-{end}");
            let excerpt = read_redacted(dir.path(), &s, Some(name), Some(&range)).unwrap();
            assert_eq!(excerpt, b"[redacted]");
            let raw = read(dir.path(), &s, Some(name), Some(&range)).unwrap();
            assert_eq!(raw, report.as_bytes()[start..end]);
        }
    }

    /// hgl-ai#3460: a full read and a read that starts inside the value.
    #[test]
    fn redacted_step_log_hides_every_shared_case() {
        let dir = tempfile::tempdir().unwrap();
        let mut s = summary();
        let mut step = StepSummary::new("check", StepStatus::Fail);
        step.log = Some("check.log".into());
        s.steps.push(step);
        let cases: serde_json::Value =
            serde_json::from_str(include_str!("../../../kit/tests/fixtures/redaction.json"))
                .unwrap();
        for (kind, case) in ["inline", "whole"].iter().flat_map(|kind| {
            cases[kind]
                .as_array()
                .unwrap()
                .iter()
                .map(move |c| (kind, c))
        }) {
            let log = format!("env: A=1 {}\nB=2, end\n", case["text"].as_str().unwrap());
            std::fs::write(dir.path().join("check.log"), &log).unwrap();
            let read = |range: Range<usize>| {
                let range = format!("{}-{}", range.start, range.end);
                let part = read_redacted(dir.path(), &s, Some("check"), Some(&range)).unwrap();
                String::from_utf8(part).unwrap()
            };
            let full = read(0..log.len());
            if *kind == "inline" {
                let masked = case["masked"].as_str().unwrap();
                assert_eq!(full, format!("env: A=1 {masked}\nB=2, end\n"));
            }
            for secret in case["secret"].as_array().into_iter().flatten() {
                let secret = secret.as_str().unwrap();
                assert!(!full.contains(secret), "{full}");
                let start = log.find(secret).unwrap();
                assert_eq!(read(start + 1..start + secret.len()), "[redacted]", "{log}");
                assert!(
                    read(start + 1..log.len()).starts_with("[redacted]"),
                    "{log}"
                );
            }
        }
    }

    #[test]
    fn redacted_step_tail_masks_private_key_continued_from_before_the_tail() {
        let dir = tempfile::tempdir().unwrap();
        let log = format!(
            "-----BEGIN PRIVATE KEY-----\n{}-----END PRIVATE KEY-----\nassertion failed password=TAIL_SENTINEL\n",
            "PRIVATE_KEY_SENTINEL\n".repeat(500)
        );
        std::fs::write(dir.path().join("check.log"), &log).unwrap();
        let mut s = summary();
        let mut step = StepSummary::new("check", StepStatus::Fail);
        step.log = Some("check.log".into());
        s.steps.push(step);
        // CI asks for the last 8 KiB, starting inside the private key block.
        let range = format!("{}-{}", log.len() - 8192, log.len());
        let excerpt = read_redacted(dir.path(), &s, Some("check"), Some(&range)).unwrap();
        assert_eq!(excerpt, b"[redacted]\nassertion failed [redacted]\n");
    }

    /// hgl-ai#611: a build the fetch stopped has no step; its error names the fetch log.
    #[cfg(unix)]
    #[test]
    fn status_must_be_a_bounded_regular_file_without_symlinks() {
        let dir = tempfile::tempdir().unwrap();
        let fd = open_dir(dir.path()).unwrap();
        let status = dir.path().join(crate::store::STATUS_FILE);
        let other = dir.path().join("other");
        std::fs::write(&other, serde_json::to_vec(&summary()).unwrap()).unwrap();
        std::os::unix::fs::symlink(&other, &status).unwrap();
        assert!(read_status(&fd, None).is_err());
        std::fs::remove_file(&status).unwrap();
        std::fs::write(&status, vec![b' '; MAX_STATUS as usize + 1]).unwrap();
        assert!(read_status(&fd, None).unwrap().is_none());
        std::fs::write(&status, serde_json::to_vec(&summary()).unwrap()).unwrap();
        assert!(read_status(&fd, None).unwrap().is_some());
    }
}
