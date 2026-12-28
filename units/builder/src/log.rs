use crate::build::{StepStatus, Summary};
use crate::lane::LogLocation;
use crate::parse::xml;
use crate::pieces::{byte_range, masked};
use hgl_ai_kit::failure_log::{self, CheckoutPaths};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::io::{self, BufRead, BufReader, Read, Seek, SeekFrom};
use std::ops::Range;
use std::path::{Component, Path};

pub use crate::pieces::MAX;
// Redaction needs the complete source, including the start of a multiline match.
const MAX_REDACTION_LINE: u64 = 4 << 20;
pub fn read(
    dir: &Path,
    summary: &Summary,
    step: Option<&str>,
    bytes: Option<&str>,
) -> Result<Vec<u8>, String> {
    let dir = open_dir(dir).map_err(|e| e.to_string())?;
    read_in(&dir, summary, step, bytes, false, None)
}

/// Read a local excerpt for a shared transcript. The original files stay intact.
pub fn read_redacted(
    dir: &Path,
    summary: &Summary,
    step: Option<&str>,
    bytes: Option<&str>,
) -> Result<Vec<u8>, String> {
    let dir = open_dir(dir).map_err(|e| e.to_string())?;
    read_in(&dir, summary, step, bytes, true, None)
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
    let dir = open_file(&open_dir(root).ok()?, run).ok()?;
    read_saved(&dir, id, host, step, bytes)
}

pub(crate) fn saved_redacted(
    dir: &Path,
    id: &str,
    host: &str,
    step: Option<&str>,
    bytes: Option<&str>,
) -> Result<Vec<u8>, String> {
    let (dir, summary) = open_saved(dir, id, host)?;
    read_in(&dir, &summary, step, bytes, true, None)
}

fn open_saved(dir: &Path, id: &str, host: &str) -> Result<(std::fs::File, Summary), String> {
    let parent = dir.parent().ok_or("no log parent")?;
    let root = open_dir(parent).map_err(|e| e.to_string())?;
    let dir = open_file(&root, Path::new(id)).map_err(|e| e.to_string())?;
    let summary = read_status(&dir)
        .map_err(|e| e.to_string())?
        .filter(|s| s.id == id && s.host == host)
        .ok_or("log unavailable")?;
    Ok((dir, summary))
}

/// Enrich a failed note from this builder's retained step logs.
pub(crate) fn attach_failure(location: &LogLocation, id: &str, host: &str, body: &mut Value) {
    let Ok((dir, summary)) = open_saved(&location.dir, id, host) else {
        return;
    };
    let checkout = location.checkout.as_deref();
    let paths = checkout.and_then(CheckoutPaths::new);
    let mut tails = BTreeMap::new();
    let mut priority = Vec::new();
    for step in &summary.steps {
        if step.status != StepStatus::Fail
            || step.log.is_none()
            || !single_component(&step.name)
            || !body["steps"]
                .as_array()
                .into_iter()
                .flatten()
                .any(|row| row["name"] == step.name && row["status"] == "fail")
        {
            continue;
        }
        let Ok(file) = open_file(&dir, Path::new(&format!("{}.log", step.name))) else {
            continue;
        };
        let Ok(meta) = file.metadata() else {
            continue;
        };
        if !meta.is_file() {
            continue;
        }
        let mut failure = FailureLines::new(&summary, &step.name);
        let len = meta.len();
        let Ok(tail) = redacted_reader(
            file.take(len),
            len.saturating_sub(MAX)..len,
            paths.as_ref(),
            Some(&mut failure),
        ) else {
            continue;
        };
        let formatter = !failure.diff.is_empty();
        for text in [failure.diagnostics, failure.diff] {
            if !text.is_empty() {
                priority.push(json!({"step": step.name, "message": text.trim_end_matches('\n')}));
            }
        }
        // A formatter suffix can start in a different file's hunk. The priority
        // block has its own header and can be shortened from the end by kit.
        tails.insert(
            step.name.as_str(),
            if formatter { b"\n".to_vec() } else { tail },
        );
    }

    // Give kit the original log lines before the summary messages. Keep the
    // enriched diagnostic list only for excerpt selection.
    let errors = body.get("errors").cloned();
    priority.extend(
        errors
            .as_ref()
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .cloned(),
    );
    body["errors"] = priority.into();
    failure_log::attach(body, checkout, |step| tails.remove(step));
    if let Some(errors) = errors {
        body["errors"] = errors;
    } else {
        body.as_object_mut().unwrap().remove("errors");
    }
}

struct FailureLines {
    ranges: Vec<Range<u64>>,
    diagnostics: String,
    diff: String,
    diff_ended: bool,
}

impl FailureLines {
    fn new(summary: &Summary, step: &str) -> Self {
        let mut ranges: Vec<_> = summary
            .errors
            .iter()
            .filter(|row| row.step == step && row.source.is_none())
            .map(|row| row.start..row.end)
            .chain(
                summary
                    .tests
                    .failures
                    .iter()
                    .filter(|row| row.step == step && row.source.is_none())
                    .map(|row| row.start..row.end),
            )
            .filter(|range| !range.is_empty())
            .collect();
        ranges.sort_unstable_by_key(|range| std::cmp::Reverse(range.start));
        Self {
            ranges,
            diagnostics: String::new(),
            diff: String::new(),
            diff_ended: false,
        }
    }

    fn select(&mut self, offset: u64, end: u64, text: &str) -> (bool, bool) {
        while self.ranges.last().is_some_and(|range| range.end <= offset) {
            self.ranges.pop();
        }
        let diagnostic = self.ranges.last().is_some_and(|range| range.start < end);
        let header = text
            .strip_prefix("Diff in ")
            .and_then(|line| line.trim_end().strip_suffix(':')?.rsplit_once(':'))
            .is_some_and(|(_, line)| {
                !line.is_empty() && line.bytes().all(|byte| byte.is_ascii_digit())
            });
        if header && !self.diff.is_empty() {
            self.diff_ended = true;
        }
        (
            diagnostic,
            !self.diff_ended && (header || !self.diff.is_empty()),
        )
    }
}

fn append_line(output: &mut String, rendered: &[u8]) {
    let line = String::from_utf8_lossy(rendered);
    let mut end = line.len().min((MAX as usize).saturating_sub(output.len()));
    while !line.is_char_boundary(end) {
        end -= 1;
    }
    output.push_str(&line[..end]);
}

fn read_saved(
    dir: &std::fs::File,
    id: &str,
    host: &str,
    step: Option<&str>,
    bytes: Option<&str>,
) -> Option<Result<Vec<u8>, String>> {
    let s = read_status(dir)
        .ok()
        .flatten()
        .filter(|s| s.id == id && s.host == host)?;
    Some(read_in(dir, &s, step, bytes, false, None))
}

/// The refusal of a step without a log. A worker has no `status` to find the names.
fn no_such_log(summary: &Summary, step: &str) -> String {
    let mut names = Vec::new();
    for s in &summary.steps {
        if s.log.is_some() && single_component(&s.name) {
            names.push(s.name.clone());
            if s.first_attempt.is_some() {
                names.push(format!("{}@first", s.name));
            }
        }
    }
    if names.is_empty() {
        return format!("no log {step:?}: no step of this build has a log");
    }
    format!(
        "no log {step:?}: the steps with a log are {}",
        names.join(", ")
    )
}

fn read_in(
    dir: &std::fs::File,
    summary: &Summary,
    step: Option<&str>,
    bytes: Option<&str>,
    redact: bool,
    checkout: Option<&CheckoutPaths<'_>>,
) -> Result<Vec<u8>, String> {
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
    } else if let Some(name) = step.strip_suffix("@main")
        && single_component(name)
        && (summary.steps.iter()).any(|s| s.name == name && s.log.is_some())
    {
        // The comparison of a built-in check with main (hgl-ai#4453).
        format!("{name}@main.log")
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
                        || named(&s.name, &s.artifacts)
                        || named(&format!("{}@retry", s.name), &s.artifacts)
                }
                None => named(&s.name, &s.artifacts),
            }
    }) {
        step.to_string()
    } else if is_dependency_log(step) {
        // The dependency fetch's logs, which its error names (hgl-ai#611), and the
        // pinned toolchain install's (hgl-ai#703).
        step.to_string()
    } else {
        return Err(no_such_log(summary, step));
    };
    let path = Path::new(&rel);
    if !path.components().all(|c| matches!(c, Component::Normal(_))) {
        return Err("invalid log path".into());
    }
    let mut f = open_file(dir, path).map_err(|e| e.to_string())?;
    let metadata = f.metadata().map_err(|e| e.to_string())?;
    if !metadata.is_file() {
        return Err("log is not a regular file".into());
    }
    let len = metadata.len();
    let range = byte_range(bytes, len, MAX)?;
    if redact {
        return redacted_reader(f.take(len), range, checkout, None).map_err(|e| e.to_string());
    }
    f.seek(SeekFrom::Start(range.start))
        .map_err(|e| e.to_string())?;
    let mut data = Vec::new();
    f.take(range.end - range.start)
        .read_to_end(&mut data)
        .map_err(|e| e.to_string())?;
    Ok(data)
}

// Snapshot length bounds a live read. A private-key block can start far
// before the requested bytes. Track it while streaming complete lines.
// A line too large to inspect safely is masked, even across buffers.
fn redacted_reader(
    input: impl Read,
    range: Range<u64>,
    checkout: Option<&CheckoutPaths<'_>>,
    mut failure: Option<&mut FailureLines>,
) -> io::Result<Vec<u8>> {
    let mut reader = BufReader::new(input);
    let mut offset = 0u64;
    let mut output = Vec::new();
    let mut line = Vec::new();
    let mut private = false;
    let mut long = false;
    while offset < range.end && (failure.is_some() || output.len() < MAX as usize) {
        line.clear();
        let n = (&mut reader)
            .take(MAX_REDACTION_LINE)
            .read_until(b'\n', &mut line)?;
        if n == 0 {
            break;
        }
        let end = offset + n as u64;
        let start = (range.start.saturating_sub(offset) as usize).min(n);
        let stop = (range.end.min(end) - offset) as usize;
        let continued = n as u64 == MAX_REDACTION_LINE && !line.ends_with(b"\n");
        // Preserve byte offsets when a compiler emits a non-UTF-8 diagnostic.
        let mut at = 0;
        while let Err(e) = std::str::from_utf8(&line[at..]) {
            at += e.valid_up_to();
            let count = e.error_len().unwrap_or(line.len() - at);
            line[at..at + count].fill(b'?');
            at += count;
        }
        let text = std::str::from_utf8(&line).unwrap();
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
        let render = |start: usize, stop: usize, output: &mut Vec<u8>| {
            if long || continued || was_private {
                if !output.ends_with(b"[redacted]") {
                    output.extend_from_slice(b"[redacted]");
                }
                if !private && line[stop - 1] == b'\n' {
                    output.push(b'\n');
                }
            } else if start == 0
                && stop == n
                && let Some(relative) = checkout.and_then(|paths| paths.repository_line(text))
                && crate::redact::credentials(&decoded) == decoded
            {
                output.extend(masked(&relative).excerpt(0..relative.len()));
            } else {
                output.extend(masked(text).excerpt(start..stop));
            }
        };
        if let Some(failure) = failure.as_deref_mut() {
            let (diagnostic, diff) = failure.select(offset, end, text);
            let diagnostic = diagnostic && failure.diagnostics.len() < MAX as usize;
            let diff = diff && failure.diff.len() < MAX as usize;
            if diagnostic || diff {
                let mut rendered = Vec::new();
                render(0, n, &mut rendered);
                if diagnostic {
                    append_line(&mut failure.diagnostics, &rendered);
                }
                if diff {
                    append_line(&mut failure.diff, &rendered);
                }
            }
        }
        if start < stop && output.len() < MAX as usize {
            render(start, stop, &mut output);
        }
        long = continued;
        offset = end;
    }
    output.truncate(MAX as usize);
    Ok(output)
}
fn is_dependency_log(name: &str) -> bool {
    let log_name =
        |name| crate::exec::fetch::is_fetch_log(name) || crate::exec::toolchain::is_log(name);
    matches!(
        name,
        "provision-hgraph-sdk.log" | "provision-hgraph-deps.log" | crate::lane::pins::LOG
    ) || log_name(name)
        || name
            .strip_prefix("fetch-git-")
            .and_then(|rest| rest.split_once('/'))
            .is_some_and(|(dep, log)| crate::recipe::source_name_ok(dep) && log_name(log))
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

fn read_status(dir: &std::fs::File) -> io::Result<Option<Summary>> {
    let Some(mut file) = optional_file(open_file(dir, Path::new(crate::store::STATUS_FILE)))?
    else {
        return Ok(None);
    };
    crate::pieces::read_status(&mut file)
}

fn open_dir(dir: &Path) -> std::io::Result<std::fs::File> {
    use std::os::unix::fs::OpenOptionsExt;
    std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
        .open(dir)
}

// Resolve each component under a held directory descriptor; never follow a symlink,
// even if a build replaces one while a request is being served.
fn open_file(dir: &std::fs::File, path: &Path) -> std::io::Result<std::fs::File> {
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

/// Both forms of req.builder.artifact walk from the configured builder root.
/// Only the final declared inventory can be fetched.
pub fn artifact(
    root: &Path,
    s: &Summary,
    step: &str,
    bytes: Option<&str>,
    local: bool,
    large: bool,
) -> anyhow::Result<serde_json::Value> {
    use std::os::unix::fs::MetadataExt;
    anyhow::ensure!(
        s.status == crate::build::BuildStatus::Pass
            && s.steps
                .iter()
                .any(|row| row.artifacts.iter().any(|a| a == step)),
        "no such artifact"
    );
    let path = step
        .strip_prefix("artifacts/")
        .ok_or_else(|| anyhow::anyhow!("invalid artifact"))?;
    anyhow::ensure!(
        path.split('/').all(|s| !matches!(s, "" | "." | "..")),
        "invalid artifact"
    );
    crate::build::check_build_id(&s.id)?;
    let relative = Path::new("artifacts").join(&s.id).join(path);
    // A trailing slash would make O_NOFOLLOW miss the root's final name.
    let dir = open_dir(root.components().as_path())?;
    let file = open_file(&dir, &relative)?;
    let meta = file.metadata()?;
    anyhow::ensure!(meta.is_file(), "not a file");
    let mode = meta.mode() & 0o777;
    let limit = if large { 512 << 10 } else { MAX };
    // Clamping to an empty file would turn every offset into zero.
    if local
        && let Some(bytes) = bytes
        && let (0, _) = crate::pieces::requested_range(bytes).map_err(anyhow::Error::msg)?
        && let Some(path) = root.join(relative).to_str()
        && offer_matches(Path::new(path), &meta)
    {
        return Ok(serde_json::json!({
            "path":path,"size":meta.len(),"mode":mode,"dev":meta.dev(),"ino":meta.ino()
        }));
    }
    crate::pieces::reply(file, bytes, Some(mode), limit)
}

// The tester must be able to open the exact absolute name without links,
// including above the configured root. If the name changed, keep serving
// pieces from the descriptor we already hold.
fn offer_matches(path: &Path, expected: &std::fs::Metadata) -> bool {
    use rustix::fs::{Mode, OFlags};
    use std::os::unix::fs::MetadataExt;

    if !path.is_absolute() || path.components().any(|c| c == Component::ParentDir) {
        return false;
    }
    let flags = OFlags::RDONLY | OFlags::NONBLOCK | OFlags::CLOEXEC;
    #[cfg(target_os = "linux")]
    let fd = rustix::fs::openat2(
        rustix::fs::CWD,
        path,
        flags,
        Mode::empty(),
        rustix::fs::ResolveFlags::NO_SYMLINKS,
    );
    #[cfg(target_os = "macos")]
    let fd = rustix::fs::open(path, flags | OFlags::NOFOLLOW_ANY, Mode::empty());
    fd.is_ok_and(|fd| {
        std::fs::File::from(fd)
            .metadata()
            .is_ok_and(|m| m.dev() == expected.dev() && m.ino() == expected.ino())
    })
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
    /// The cases are the kit's own, so this unit keeps no copy of them.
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
    #[test]
    fn the_fetch_logs_are_readable_and_nothing_beside_them() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join("fetch-git-compiler")).unwrap();
        for name in [
            "fetch-npm-0.log",
            "fetch-npm-0-offline.log",
            "fetch-cargo.log",
            "fetch-prepare.log",
            "fetch-npm-0.log.bak",
            "fetch-other.log",
            "@pins.txt",
            "secret",
            "rustup-list.log",
            "rustup-components.log",
            "rustup-targets.log",
            "rustup-install.log",
            "rustup-other.log",
            "rustup-install.log.bak",
            "fetch-git-compiler/fetch-cargo.log",
            "fetch-git-compiler/rustup-install.log",
            "fetch-git-compiler/secret",
        ] {
            std::fs::write(dir.path().join(name), name).unwrap();
        }
        let s = summary();
        for name in [
            "fetch-npm-0.log",
            "fetch-npm-0-offline.log",
            "fetch-cargo.log",
            "fetch-prepare.log",
            "@pins.txt",
            "rustup-list.log",
            "rustup-components.log",
            "rustup-targets.log",
            "rustup-install.log",
            "fetch-git-compiler/fetch-cargo.log",
            "fetch-git-compiler/rustup-install.log",
        ] {
            assert_eq!(
                read(dir.path(), &s, Some(name), None).unwrap(),
                name.as_bytes()
            );
        }
        for name in [
            "fetch-npm-0.log.bak",
            "fetch-other.log",
            "secret",
            "rustup-other.log",
            "rustup-install.log.bak",
            "../rustup-install.log",
            "../fetch-cargo.log",
            "x/fetch-cargo.log",
            "fetch-git-compiler/secret",
            "fetch-git-compiler/../rustup-install.log",
        ] {
            assert!(read(dir.path(), &s, Some(name), None).is_err(), "{name}");
        }
        std::fs::remove_file(dir.path().join("fetch-cargo.log")).unwrap();
        std::os::unix::fs::symlink(
            dir.path().join("secret"),
            dir.path().join("fetch-cargo.log"),
        )
        .unwrap();
        assert!(read(dir.path(), &s, Some("fetch-cargo.log"), None).is_err());
    }

    #[test]
    fn status_must_be_a_bounded_regular_file_without_symlinks() {
        let dir = tempfile::tempdir().unwrap();
        let fd = open_dir(dir.path()).unwrap();
        let status = dir.path().join(crate::store::STATUS_FILE);
        let other = dir.path().join("other");
        std::fs::write(&other, serde_json::to_vec(&summary()).unwrap()).unwrap();
        std::os::unix::fs::symlink(&other, &status).unwrap();
        assert!(read_status(&fd).is_err());
        std::fs::remove_file(&status).unwrap();
        std::fs::write(&status, vec![b' '; crate::pieces::MAX_STATUS as usize + 1]).unwrap();
        assert!(read_status(&fd).unwrap().is_none());
        std::fs::write(&status, serde_json::to_vec(&summary()).unwrap()).unwrap();
        assert!(read_status(&fd).unwrap().is_some());
    }
}
