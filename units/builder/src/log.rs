use crate::build::{StepStatus, Summary};
use crate::lane::LogLocation;
use crate::parse::xml;
use crate::pieces::{byte_range, masked, readable};
use hgl_ai_kit::failure_log::{self, CheckoutPaths};
use serde_json::Value;
use std::collections::HashSet;
use std::io::{self, BufRead, BufReader, Read, Seek, SeekFrom};
use std::ops::Range;
use std::path::{Component, Path};

pub use crate::pieces::MAX;
// Redaction needs the complete source, including the start of a multiline match.
const MAX_REDACTION_LINE: u64 = crate::pieces::stream::WINDOW as u64;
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
    failure_log::attach(body, checkout, |step| {
        if !summary
            .steps
            .iter()
            .any(|row| row.name == step && row.status == StepStatus::Fail && row.log.is_some())
        {
            return None;
        }
        read_in(&dir, &summary, Some(step), None, true, paths.as_ref()).ok()
    });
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
        return redacted_reader(f.take(len), range, checkout).map_err(|e| e.to_string());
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
) -> io::Result<Vec<u8>> {
    let mut reader = BufReader::new(input);
    let mut offset = 0u64;
    let mut output = Vec::new();
    let mut line = Vec::new();
    let mut keys = crate::pieces::stream::Keys::default();
    let mut long = false;
    while offset < range.end && output.len() < MAX as usize {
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
        let text = readable(&mut line);
        // Withholding the current line does not imply a key spans the next one.
        let was_private = keys.open();
        keys.advance(text);
        if start < stop {
            if long || continued || was_private {
                if !output.ends_with(b"[redacted]") {
                    output.extend_from_slice(b"[redacted]");
                }
                if !keys.open() && text.as_bytes()[stop - 1] == b'\n' {
                    output.push(b'\n');
                }
            } else if start == 0
                && stop == n
                && let Some(relative) = checkout.and_then(|paths| paths.repository_line(text))
                && {
                    let decoded = xml::unescape(text);
                    crate::redact::credentials(&decoded) == decoded
                }
            {
                output.extend(masked(&relative).excerpt(0..relative.len()));
            } else {
                output.extend(masked(text).excerpt(start..stop));
            }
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

pub(crate) fn open_dir(dir: &Path) -> std::io::Result<std::fs::File> {
    use std::os::unix::fs::OpenOptionsExt;
    std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
        .open(dir)
}

// Resolve each component under a held directory descriptor; never follow a symlink,
// even if a build replaces one while a request is being served.
pub(crate) fn open_file(dir: &std::fs::File, path: &Path) -> std::io::Result<std::fs::File> {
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

/// Upper bound on reading `artifacts/@artifacts.txt` into memory.
pub const MAX_INVENTORY_BYTES: u64 = 64 << 20;

/// Parse an open `@artifacts.txt` file into the exact set of listed artifact paths.
pub(crate) fn parse_inventory_file(file: &mut std::fs::File) -> anyhow::Result<HashSet<String>> {
    let meta = file.metadata()?;
    anyhow::ensure!(meta.is_file(), "artifact inventory is not a regular file");
    anyhow::ensure!(
        meta.len() <= MAX_INVENTORY_BYTES,
        "artifact inventory exceeds size limit"
    );
    let mut bytes = Vec::new();
    file.take(MAX_INVENTORY_BYTES + 1).read_to_end(&mut bytes)?;
    anyhow::ensure!(
        bytes.len() as u64 <= MAX_INVENTORY_BYTES,
        "artifact inventory exceeds size limit"
    );
    let text =
        String::from_utf8(bytes).map_err(|_| anyhow::anyhow!("artifact inventory is not UTF-8"))?;
    let mut paths = HashSet::new();
    for line in text.lines() {
        anyhow::ensure!(
            !line.is_empty() && !line.contains('\r'),
            "invalid artifact inventory line"
        );
        paths.insert(line.to_owned());
    }
    Ok(paths)
}

/// Read `<root>/artifacts/<id>/@artifacts.txt` without following symlinks.
/// Returns `Ok(None)` when the file is absent (older build without inventory file).
pub fn read_artifact_inventory(root: &Path, id: &str) -> anyhow::Result<Option<HashSet<String>>> {
    crate::build::check_build_id(id)?;
    let dir = match open_dir(root.components().as_path()) {
        Ok(dir) => dir,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e.into()),
    };
    let relative = Path::new("artifacts").join(id).join("@artifacts.txt");
    let Some(mut file) = optional_file(open_file(&dir, &relative))? else {
        return Ok(None);
    };
    Ok(Some(parse_inventory_file(&mut file)?))
}

fn summary_has_cut_artifacts(s: &Summary) -> bool {
    s.steps.iter().any(|row| {
        row.artifacts_total.is_some()
            || row
                .first_attempt
                .as_ref()
                .is_some_and(|first| first.artifacts_total.is_some())
    })
}

/// Both forms of req.builder.artifact walk from the configured builder root.
/// Serves `artifacts/@artifacts.txt`, any path standing in it (or in the summary
/// for an older build without the inventory file), and any made/taken resource.
pub fn artifact(
    root: &Path,
    s: &Summary,
    step: &str,
    bytes: Option<&str>,
    local: bool,
    large: bool,
    #[cfg(test)] before_read: Option<Box<dyn FnOnce() + Send>>,
) -> anyhow::Result<serde_json::Value> {
    let inventory = if s.status == crate::build::BuildStatus::Pass {
        read_artifact_inventory(root, &s.id)?
    } else {
        None
    };
    artifact_with_inventory(
        root,
        s,
        inventory.as_ref(),
        step,
        bytes,
        local,
        large,
        #[cfg(test)]
        before_read,
    )
}

/// Like [`artifact`], reusing a previously loaded `@artifacts.txt` set.
#[allow(clippy::too_many_arguments)]
pub(crate) fn artifact_with_inventory(
    root: &Path,
    s: &Summary,
    inventory: Option<&HashSet<String>>,
    step: &str,
    bytes: Option<&str>,
    local: bool,
    large: bool,
    #[cfg(test)] before_read: Option<Box<dyn FnOnce() + Send>>,
) -> anyhow::Result<serde_json::Value> {
    use std::os::unix::fs::MetadataExt;
    anyhow::ensure!(
        s.status == crate::build::BuildStatus::Pass,
        "no such artifact"
    );
    let path = step
        .strip_prefix("artifacts/")
        .ok_or_else(|| anyhow::anyhow!("invalid artifact"))?;
    anyhow::ensure!(
        !step.contains(['\n', '\r']) && path.split('/').all(|s| !matches!(s, "" | "." | "..")),
        "invalid artifact"
    );
    let is_inventory = step == crate::build::ARTIFACT_INVENTORY;
    let is_resource = s.resources.iter().any(|row| match &row.result {
        crate::build::ResourceResult::Made { artifact, .. }
        | crate::build::ResourceResult::Taken { artifact, .. } => artifact == step,
        crate::build::ResourceResult::Missing => false,
    });
    let in_inventory = match inventory {
        Some(paths) => paths.contains(step),
        None if summary_has_cut_artifacts(s) => false,
        None => s.steps.iter().any(|row| {
            row.artifacts.iter().any(|a| a == step)
                || row
                    .first_attempt
                    .as_ref()
                    .is_some_and(|first| first.artifacts.iter().any(|a| a == step))
        }),
    };
    anyhow::ensure!(
        is_inventory || is_resource || in_inventory,
        "no such artifact"
    );
    crate::build::check_build_id(&s.id)?;
    let relative = Path::new("artifacts").join(&s.id).join(path);
    // A trailing slash would make O_NOFOLLOW miss the root's final name.
    let dir = open_dir(root.components().as_path())?;
    let file = open_file(&dir, &relative)?;
    let meta = file.metadata()?;
    anyhow::ensure!(meta.is_file(), "not a file");
    let mode = meta.mode() & 0o777;
    // At 756 KiB, base64 leaves 16 KiB in a 1 MiB message for the envelope and reply fields.
    let limit = if large { 756 << 10 } else { MAX };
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
    #[cfg(test)]
    if let Some(before_read) = before_read {
        before_read();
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

    #[test]
    fn long_lines_hide_only_the_line_and_any_key_they_open() {
        for (marker, hidden) in [
            ("", false),
            ("-----BEGIN PRIVATE KEY-----", true),
            ("-----BEGIN&#32;PRIVATE KEY-----", true),
        ] {
            let pad = "x".repeat(MAX_REDACTION_LINE as usize - 12);
            let log = format!(
                "{pad}{marker}more ordinary text\nbody\n-----END PRIVATE KEY-----\nerror\n"
            );
            let tail =
                redacted_reader(log.as_bytes(), pad.len() as u64..log.len() as u64, None).unwrap();
            let tail = String::from_utf8(tail).unwrap();
            assert_eq!(tail.contains("body"), !hidden);
            assert!(tail.ends_with("error\n"));
            assert!(!tail.contains("ordinary"));
        }
    }

    fn summary() -> Summary {
        serde_json::from_value(serde_json::json!({
            "v": 1, "id": "id", "repo": "repo", "host": "host", "platform": "linux",
            "executor": "local", "status": "pass", "started_at": "now", "log_dir": "", "steps": []
        }))
        .unwrap()
    }

    #[test]
    fn a_resource_is_served_only_from_the_build_that_lists_it() {
        use crate::build::{ResourceResult, ResourceRow};
        let dir = tempfile::tempdir().unwrap();
        let mut s = summary();
        s.id = "20261201-090000-abcdef".into();
        let name = "artifacts/@resource/lib/plain.tar";
        let path = dir
            .path()
            .join("artifacts")
            .join(&s.id)
            .join("@resource/lib");
        std::fs::create_dir_all(&path).unwrap();
        std::fs::write(path.join("plain.tar"), b"abc").unwrap();
        let get = |s: &Summary| artifact(dir.path(), s, name, None, false, false, None);
        let mut row = ResourceRow {
            name: "lib".into(),
            mode: "plain".into(),
            key: "a".repeat(64),
            result: ResourceResult::Missing,
        };
        s.resources.push(row.clone());
        assert!(get(&s).is_err());
        for result in [
            ResourceResult::Made {
                artifact: name.into(),
                digest: "b".repeat(64),
            },
            ResourceResult::Taken {
                artifact: name.into(),
                digest: "b".repeat(64),
            },
        ] {
            row.result = result;
            s.resources[0] = row.clone();
            let json = serde_json::to_value(&s).unwrap();
            assert_eq!(json["resources"][0]["artifact"], name);
            assert_eq!(
                get(&serde_json::from_value(json).unwrap()).unwrap()["data"],
                "YWJj"
            );
        }
        s.id = "20261201-090000-000000".into();
        assert!(get(&s).is_err());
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
            "@fetch-tool_1-release-fast.log",
            "fetch-git-compiler/secret",
            "@fetch-tool-.log",
            "@fetch-tool!-plain.log",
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
            "@fetch-tool_1-release-fast.log",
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
            "@fetch-tool-../secret.log",
            "x/fetch-cargo.log",
            "fetch-git-compiler/secret",
            "@fetch-tool-.log",
            "@fetch-tool!-plain.log",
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

    /// hgl-ai#8916, hgl-ai#8918: req.builder.artifact serves `artifacts/@artifacts.txt`,
    /// any path listed in it (including past-the-cut and `@first/`), refuses unlisted files,
    /// and falls back to the summary for old builds without `@artifacts.txt`.
    #[test]
    fn artifact_serves_complete_inventory_cut_paths_and_failed_attempts() {
        use crate::build::{ARTIFACT_INVENTORY, FailedAttempt};
        use base64::Engine;

        let dir = tempfile::tempdir().unwrap();
        let mut s = summary();
        s.id = "20270102-104346-20f2be".into();
        let base = dir.path().join("artifacts").join(&s.id);
        std::fs::create_dir_all(base.join("pack")).unwrap();
        std::fs::create_dir_all(base.join("check@first")).unwrap();
        std::fs::write(base.join("pack/a.txt"), b"first").unwrap();
        std::fs::write(base.join("pack/tests.toml"), b"recipe").unwrap();
        std::fs::write(base.join("check@first/partial.xml"), b"failed-attempt").unwrap();
        std::fs::write(base.join("pack/secret"), b"unlisted").unwrap();

        let listed = [
            "artifacts/check@first/partial.xml",
            "artifacts/pack/a.txt",
            "artifacts/pack/tests.toml",
        ];
        let inv_text = format!("{}\n", listed.join("\n"));
        std::fs::write(base.join("@artifacts.txt"), &inv_text).unwrap();

        let mut step = StepSummary::new("pack", StepStatus::Pass);
        step.artifacts = vec!["artifacts/pack/a.txt".into()];
        step.artifacts_total = Some(2);
        step.first_attempt = Some(Box::new(FailedAttempt {
            exit: Some(1),
            reason: None,
            wall_ms: 1,
            log_bytes: 0,
            errors: 1,
            warnings: 0,
            artifacts: Vec::new(),
            artifacts_total: Some(1),
        }));
        s.steps.push(step);

        let decode = |reply: &Value| {
            base64::engine::general_purpose::STANDARD
                .decode(reply["data"].as_str().unwrap())
                .unwrap()
        };

        // Serves @artifacts.txt both as bytes and as a local offer.
        let inv_reply = artifact(
            dir.path(),
            &s,
            ARTIFACT_INVENTORY,
            Some("0-65536"),
            false,
            false,
            None,
        )
        .unwrap();
        assert_eq!(decode(&inv_reply), inv_text.as_bytes());
        let offer = artifact(
            dir.path(),
            &s,
            ARTIFACT_INVENTORY,
            Some("0-65536"),
            true,
            false,
            None,
        )
        .unwrap();
        assert_eq!(offer["path"], base.join("@artifacts.txt").to_str().unwrap());

        // Serves a path past the cut and a failed attempt's @first/ artifact.
        let past_cut = artifact(
            dir.path(),
            &s,
            "artifacts/pack/tests.toml",
            None,
            false,
            false,
            None,
        )
        .unwrap();
        assert_eq!(decode(&past_cut), b"recipe");
        let failed = artifact(
            dir.path(),
            &s,
            "artifacts/check@first/partial.xml",
            None,
            false,
            false,
            None,
        )
        .unwrap();
        assert_eq!(decode(&failed), b"failed-attempt");

        // Refuses an unlisted file that exists on disk.
        assert!(
            artifact(
                dir.path(),
                &s,
                "artifacts/pack/secret",
                None,
                false,
                false,
                None
            )
            .is_err()
        );

        // If @artifacts.txt is missing on a cut build, refuse requests.
        std::fs::remove_file(base.join("@artifacts.txt")).unwrap();
        assert!(artifact(dir.path(), &s, ARTIFACT_INVENTORY, None, false, false, None).is_err());
        assert!(
            artifact(
                dir.path(),
                &s,
                "artifacts/pack/a.txt",
                None,
                false,
                false,
                None
            )
            .is_err()
        );

        // Old build without @artifacts.txt and without artifacts_total falls back to summary.
        s.steps[0].artifacts_total = None;
        s.steps[0].first_attempt = None;
        let legacy = artifact(
            dir.path(),
            &s,
            "artifacts/pack/a.txt",
            None,
            false,
            false,
            None,
        )
        .unwrap();
        assert_eq!(decode(&legacy), b"first");
        assert!(
            artifact(
                dir.path(),
                &s,
                "artifacts/pack/tests.toml",
                None,
                false,
                false,
                None
            )
            .is_err()
        );
        assert!(artifact(dir.path(), &s, ARTIFACT_INVENTORY, None, false, false, None).is_err());
    }
}
