//! Bounded access to files named by a builder's run summary.
use base64::{Engine, engine::general_purpose::STANDARD};
use hgl_ai_bus::Bus;
use hgl_ai_proto::build::{Summary, check_build_id, new_build_id, reply_seat};
use hgl_ai_proto::redact::{redact_range, sensitive_ranges};
use hgl_ai_proto::{Kind, Note, Seat};
use serde::{Deserialize, Serialize};
use std::borrow::Cow;
use std::io::{self, Read, Seek, SeekFrom};
use std::ops::Range;
use std::path::{Component, Path};
use std::time::Duration;

use crate::parse::xml;
use crate::store::{self, BuilderResult};

pub const MAX: u64 = 64 << 10;
// Redaction needs the complete source, including the start of a multiline match.
const MAX_REDACTION_SOURCE: u64 = 64 << 20;
pub(crate) const MAX_STATUS: u64 = 4 << 20;
#[derive(Serialize, Deserialize)]
struct Request {
    id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    expected_attempt: Option<u32>,
    step: Option<String>,
    bytes: Option<String>,
    reply: Seat,
}
#[derive(Serialize, Deserialize)]
struct Response {
    data: Option<String>,
    error: Option<String>,
}

pub fn address(label: &str) -> Result<Seat, hgl_ai_proto::ProtoError> {
    Seat::new(format!("logs-{label}"))
}

pub fn read(
    dir: &Path,
    summary: &Summary,
    step: Option<&str>,
    bytes: Option<&str>,
) -> Result<Vec<u8>, String> {
    let dir = open_dir(dir).map_err(|e| e.to_string())?;
    read_in(&dir, summary, step, bytes, false)
}

/// Read a local excerpt for a shared transcript. The original files stay intact.
pub fn read_redacted(
    dir: &Path,
    summary: &Summary,
    step: Option<&str>,
    bytes: Option<&str>,
) -> Result<Vec<u8>, String> {
    let dir = open_dir(dir).map_err(|e| e.to_string())?;
    read_in(&dir, summary, step, bytes, true)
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
    read_saved(&dir, id, host, None, step, bytes)
}

fn read_saved(
    dir: &std::fs::File,
    id: &str,
    host: &str,
    expected_attempt: Option<u32>,
    step: Option<&str>,
    bytes: Option<&str>,
) -> Option<Result<Vec<u8>, String>> {
    let s = log_record(dir)
        .ok()
        .flatten()
        .map(|record| record.summary)
        .filter(|s| s.id == id && s.host == host)
        .filter(|s| expected_attempt.is_none_or(|n| s.attempt == Some(n)))?;
    Some(read_in(dir, &s, step, bytes, false))
}

/// The last progress write can fail after the drained checkpoint lands.
/// Never replace a different delivery, a newer attempt or a final result.
fn log_record(dir: &std::fs::File) -> io::Result<Option<BuilderResult<Summary>>> {
    let current = read_json::<BuilderResult<Summary>>(dir, store::STATUS_FILE)?;
    let Some(backup) = read_json::<BuilderResult<Summary>>(dir, store::INTERRUPTED)
        .ok()
        .flatten()
    else {
        return Ok(current);
    };
    let drained = &backup.summary;
    if backup.delivery.is_some()
        && drained.status == hgl_ai_proto::build::BuildStatus::Running
        && drained.ended_at.is_some()
        && current.as_ref().is_none_or(|record| {
            let s = &record.summary;
            record.delivery == backup.delivery
                && s.id == drained.id
                && s.host == drained.host
                && s.status == hgl_ai_proto::build::BuildStatus::Running
                && (s.attempt < drained.attempt
                    || (s.attempt == drained.attempt && s.ended_at.is_none()))
        })
    {
        return Ok(Some(backup));
    }
    Ok(current)
}

/// Use the same checkpoint for direct local reads and the builder log server.
pub fn local_summary(dir: &Path) -> Option<Summary> {
    Some(log_record(&open_dir(dir).ok()?).ok()??.summary)
}

/// A job can return to a builder after its attempts fell out of the hub
/// window. Save just the locally authorized log names before replacing
/// that delivery's status. These files live and are pruned with the run.
#[derive(Serialize, Deserialize)]
struct LogIndex {
    id: String,
    host: String,
    number: u32,
    names: std::collections::BTreeSet<String>,
}

fn index_file(number: u32) -> String {
    format!("attempt-{number}.logs.json")
}

pub(crate) fn retain_logs(root: &Path, id: &str, host: &str, delivery: u64) -> io::Result<()> {
    let Some(record) = log_record(&open_dir(root)?)? else {
        return Ok(());
    };
    let s = record.summary;
    if record.delivery == Some(delivery) || s.host != host || s.id != id || s.reused.is_some() {
        return Ok(());
    }
    let current = hgl_ai_build_client::summary::attempt(&s, &s.started_at);
    for a in s.previous_attempts.iter().chain([&current]) {
        if !a.host.is_empty() && a.host != host {
            continue;
        }
        let path = root.join(index_file(a.number));
        if path.try_exists()? {
            continue;
        }
        let mut names = std::collections::BTreeSet::new();
        for step in &a.steps {
            if step.log_bytes.is_some() {
                names.insert(step.name.clone());
            }
            if step.first_log_bytes.is_some() {
                names.insert(format!("{}@first", step.name));
            }
        }
        if !names.is_empty() {
            let index = LogIndex {
                id: id.to_owned(),
                host: host.to_owned(),
                number: a.number,
                names,
            };
            store::write_atomic(&path, &serde_json::to_vec(&index)?)?;
        }
    }
    Ok(())
}

/// The PID file of a legacy foreground build, only if its local status identifies
/// the same invocation as the hub summary.
pub(crate) fn retained_pid(root: &Path, run: &Path, expected: &Summary) -> Option<libc::pid_t> {
    let (saved, pid) = retained_foreground(root, run).ok()??;
    same_foreground(&saved, expected).then_some(pid)
}

pub(crate) fn same_foreground(saved: &Summary, expected: &Summary) -> bool {
    !saved.builder_job
        && saved.id == expected.id
        && saved.host == expected.host
        && saved.platform == expected.platform
        && saved.executor == expected.executor
        && saved.proxy == expected.proxy
        && saved.started_at == expected.started_at
        && saved.repo == expected.repo
        && saved.head == expected.head
        && saved.requester == expected.requester
}

pub(crate) fn retained_foreground(
    root: &Path,
    run: &Path,
) -> io::Result<Option<(Summary, libc::pid_t)>> {
    let Some(dir) = optional_file(open_dir(root).and_then(|root| open_file(&root, run)))? else {
        return Ok(None);
    };
    let Some(saved) = read_status(&dir)? else {
        return Ok(None);
    };
    let Some(pid) = optional_file(open_file(&dir, Path::new("pid")))? else {
        return Ok(None);
    };
    if !pid.metadata()?.is_file() {
        return Ok(None);
    }
    let mut data = Vec::new();
    pid.take(32).read_to_end(&mut data)?;
    Ok(std::str::from_utf8(&data)
        .ok()
        .and_then(|text| text.trim().parse::<libc::pid_t>().ok())
        .filter(|pid| *pid > 0)
        .map(|pid| (saved, pid)))
}

/// Keep the original layout for first attempts and legacy builds. Derive
/// each directory from the number, never from a path in a run record.
pub(crate) fn attempt_dir(root: &Path, number: u32) -> std::path::PathBuf {
    if number > 1 {
        root.join(format!("attempt-{number}"))
    } else {
        root.to_owned()
    }
}

/// The run guard excludes other writers. Never open an existing drive's
/// files for truncation, even if its status was removed or unreadable.
pub(crate) fn reserve_attempt(root: &Path, number: u32) -> io::Result<()> {
    if number > 1 {
        return std::fs::create_dir(attempt_dir(root, number));
    }
    for entry in std::fs::read_dir(root)? {
        let path = entry?.path();
        if path.extension().is_some_and(|ext| ext == "log") || path.ends_with("artifacts") {
            return Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                "first attempt logs exist",
            ));
        }
    }
    std::fs::File::create_new(root.join("attempt-1")).map(drop)
}

fn numbered_attempt(step: Option<&str>) -> Option<u32> {
    step.and_then(|step| step.split_once('/'))
        .and_then(|(prefix, _)| prefix.strip_prefix("attempt-")?.parse::<u32>().ok())
}

/// A handoff moves the job, while log files stay on their original builder.
pub fn owner<'a>(summary: &'a Summary, step: Option<&str>) -> &'a str {
    numbered_attempt(step)
        .and_then(|n| summary.previous_attempts.iter().find(|a| a.number == n))
        .filter(|a| !a.host.is_empty() && hgl_ai_proto::build::builder_inbox(&a.host).is_ok())
        .map_or(&summary.host, |a| &a.host)
}

fn read_in(
    dir: &std::fs::File,
    summary: &Summary,
    step: Option<&str>,
    bytes: Option<&str>,
    redact: bool,
) -> Result<Vec<u8>, String> {
    let step = match step {
        Some(s) => s,
        None => {
            &summary
                .steps
                .iter()
                .find(|s| !matches!(s.status.as_str(), "pass" | "skipped"))
                .or(summary.steps.last())
                .ok_or("build has run no step yet")?
                .name
        }
    };
    // An unqualified name always selects the current attempt. Older logs
    // are addressed as attempt-N/STEP or attempt-N/STEP@first.
    let mut number = summary.attempt.unwrap_or(1);
    let rel = if let Some((prefix, name)) = step.split_once('/')
        && let Some(n) = prefix.strip_prefix("attempt-")
    {
        number = n.parse().map_err(|_| "invalid attempt number")?;
        let (stem, first) = name
            .strip_suffix("@first")
            .map_or((name, false), |s| (s, true));
        let current = summary.attempt == Some(number)
            && summary.steps.iter().any(|s| {
                s.name == stem && s.log.is_some() && (!first || s.first_attempt.is_some())
            });
        let prior = summary
            .previous_attempts
            .iter()
            .filter(|a| a.number == number && (a.host.is_empty() || a.host == summary.host))
            .flat_map(|a| &a.steps)
            .any(|s| {
                s.name == stem
                    && if first {
                        s.first_log_bytes.is_some()
                    } else {
                        s.log_bytes.is_some()
                    }
            });
        let retained = || {
            summary.attempt.is_some_and(|n| number < n)
                && read_json::<LogIndex>(dir, &index_file(number))
                    .ok()
                    .flatten()
                    .is_some_and(|index| {
                        index.id == summary.id
                            && index.host == summary.host
                            && index.number == number
                            && index.names.contains(name)
                    })
        };
        if !single_component(stem) || !(current || prior || retained()) {
            return Err("file is not named by the build attempt".into());
        }
        format!("{name}.log")
    } else if let Some(s) = summary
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
                    named(&s.name, &first.artifacts)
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
        return Err("file is not named by the build summary".into());
    };
    let path = Path::new(&rel);
    if !path.components().all(|c| matches!(c, Component::Normal(_))) {
        return Err("invalid log path".into());
    }
    let path = attempt_dir(Path::new(""), number).join(path);
    let mut f = open_file(dir, &path).map_err(|e| e.to_string())?;
    let metadata = f.metadata().map_err(|e| e.to_string())?;
    if !metadata.is_file() {
        return Err("log is not a regular file".into());
    }
    let len = metadata.len();
    let range = byte_range(bytes, len)?;
    if redact {
        if len > MAX_REDACTION_SOURCE {
            return Err("log exceeds the redaction source limit".into());
        }
        let mut source = Vec::new();
        (&mut f)
            .take(len)
            .read_to_end(&mut source)
            .map_err(|e| e.to_string())?;
        if source.len() as u64 != len || f.metadata().map_err(|e| e.to_string())?.len() != len {
            return Err("log size changed during redaction".into());
        }
        let source = std::str::from_utf8(&source).map_err(|_| "log is not UTF-8")?;
        return Ok(redacted_excerpt(
            source,
            range.start as usize..range.end as usize,
        ));
    }
    f.seek(SeekFrom::Start(range.start))
        .map_err(|e| e.to_string())?;
    let mut data = Vec::new();
    f.take(range.end - range.start)
        .read_to_end(&mut data)
        .map_err(|e| e.to_string())?;
    Ok(data)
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

fn is_dependency_log(name: &str) -> bool {
    let log_name =
        |name| crate::exec::fetch::is_fetch_log(name) || crate::exec::toolchain::is_log(name);
    name == "provision-hgraph-sdk.log"
        || log_name(name)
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
    read_json(dir, store::STATUS_FILE)
}

fn read_json<T: serde::de::DeserializeOwned>(
    dir: &std::fs::File,
    name: &str,
) -> io::Result<Option<T>> {
    let Some(file) = optional_file(open_file(dir, Path::new(name)))? else {
        return Ok(None);
    };
    let meta = file.metadata()?;
    if !meta.is_file() || meta.len() > MAX_STATUS {
        return Ok(None);
    }
    let mut data = Vec::new();
    file.take(MAX_STATUS + 1).read_to_end(&mut data)?;
    if data.len() as u64 > MAX_STATUS {
        return Ok(None);
    }
    Ok(serde_json::from_slice(&data).ok())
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

/// Validate and decode a log reply on the ordinary `hgl.notes.r-<id>` path.
/// Log replies carry no build-result authority and must arrive as `Kind::Note` from
/// `logs-<label>` with decoded bytes bounded by [`MAX`].
pub fn parse_response(response: &Note, expected_sender: &Seat) -> Result<Vec<u8>, String> {
    if response.sender != *expected_sender {
        return Err("unexpected log response sender".into());
    }
    if response.kind != Kind::Note {
        return Err("unexpected log response kind".into());
    }
    let response: Response = serde_json::from_str(&response.body).map_err(|e| e.to_string())?;
    match response.data {
        Some(data) => {
            let max_encoded = (MAX as usize).div_ceil(3) * 4;
            if data.len() > max_encoded {
                return Err(format!("log response exceeds {MAX} byte limit"));
            }
            let decoded = STANDARD.decode(data).map_err(|e| e.to_string())?;
            if decoded.len() as u64 > MAX {
                return Err(format!("log response exceeds {MAX} byte limit"));
            }
            Ok(decoded)
        }
        None => Err(response
            .error
            .unwrap_or_else(|| "invalid log response".into())),
    }
}

/// Request a log without a hub attempt, using the original wire format.
pub async fn request(
    bus: &Bus,
    sender: Seat,
    label: &str,
    id: &str,
    step: Option<String>,
    bytes: Option<String>,
) -> Result<Vec<u8>, String> {
    request_for_attempt(bus, sender, label, id, None, step, bytes).await
}

/// Pin unnumbered reads to the attempt observed on the hub.
pub async fn request_for_attempt(
    bus: &Bus,
    sender: Seat,
    label: &str,
    id: &str,
    current_attempt: Option<u32>,
    step: Option<String>,
    bytes: Option<String>,
) -> Result<Vec<u8>, String> {
    let reply = reply_seat(&new_build_id()).map_err(|e| e.to_string())?;
    let req = Request {
        id: id.into(),
        // A returning builder can still have the previous visit on disk.
        // Explicit attempt paths already select their own retained record.
        expected_attempt: current_attempt.filter(|_| numbered_attempt(step.as_deref()).is_none()),
        step,
        bytes,
        reply: reply.clone(),
    };
    let dest = address(label).map_err(|e| e.to_string())?;
    let note = Note::new(
        sender,
        dest.clone(),
        Kind::Note,
        serde_json::to_string(&req).map_err(|e| e.to_string())?,
    );
    bus.send(&note).await.map_err(|e| e.to_string())?;
    let response = bus
        .reply_wait(&reply, Duration::from_secs(15))
        .await
        .map_err(|e| e.to_string())?
        .ok_or("builder did not answer the log request")?;
    parse_response(&response, &dest)
}

pub async fn serve(
    bus: std::sync::Arc<Bus>,
    lane: std::sync::Arc<crate::service::Lane>,
    mut stop: tokio::sync::watch::Receiver<bool>,
) -> Result<(), String> {
    let addr = address(&lane.label).map_err(|e| e.to_string())?;
    let mut inbox = bus.inbox(&addr).await.map_err(|e| e.to_string())?;
    while !*stop.borrow() {
        let got = tokio::select! { r = inbox.fetch(1, Duration::from_secs(2)) => r, _ = stop.changed() => continue };
        let deliveries = match got {
            Ok(d) => d,
            Err(e) => {
                tracing::warn!(builder = %lane.label, "reading the log inbox: {e}");
                tokio::select! { _ = tokio::time::sleep(Duration::from_secs(2)) => {}, _ = stop.changed() => {} }
                continue;
            }
        };
        for d in deliveries {
            if d.note.recipient != addr || d.note.kind != Kind::Note {
                let _ = d.ack().await;
                continue;
            }
            let req: Request = match serde_json::from_str(d.note.body.trim()) {
                Ok(r) => r,
                Err(_) => {
                    let _ = d.term().await;
                    continue;
                }
            };
            if check_build_id(&req.id).is_err()
                || !req.reply.as_str().starts_with("r-")
                || check_build_id(&req.reply.as_str()[2..]).is_err()
            {
                let _ = d.term().await;
                continue;
            }
            let result = open_dir(&lane.logs.join(&req.id))
                .ok()
                .and_then(|dir| {
                    read_saved(
                        &dir,
                        &req.id,
                        &lane.label,
                        req.expected_attempt,
                        req.step.as_deref(),
                        req.bytes.as_deref(),
                    )
                })
                .unwrap_or_else(|| Err("build log is unavailable".into()));
            let response = match result {
                Ok(data) => Response {
                    data: Some(STANDARD.encode(data)),
                    error: None,
                },
                Err(error) => Response {
                    data: None,
                    error: Some(error),
                },
            };
            let note = Note::new(
                addr.clone(),
                req.reply,
                Kind::Note,
                serde_json::to_string(&response).unwrap(),
            );
            if bus.send(&note).await.is_ok() {
                let _ = d.ack().await;
            } else {
                let _ = d.nak(Duration::from_secs(2)).await;
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use hgl_ai_proto::build::{StepStatus, StepSummary};

    fn summary() -> Summary {
        serde_json::from_value(serde_json::json!({
            "v": 1, "id": "id", "repo": "repo", "host": "host", "platform": "linux",
            "executor": "local", "status": "pass", "started_at": "now", "log_dir": "", "steps": []
        }))
        .unwrap()
    }

    #[test]
    fn reservations_never_reuse_an_occupied_attempt() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::write(root.join("legacy.log"), "saved").unwrap();
        assert!(reserve_attempt(root, 1).is_err());
        reserve_attempt(root, 2).unwrap();
        assert!(reserve_attempt(root, 2).is_err());
        assert_eq!(std::fs::read(root.join("legacy.log")).unwrap(), b"saved");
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
        std::fs::write(&status, vec![b' '; MAX_STATUS as usize + 1]).unwrap();
        assert!(read_status(&fd).unwrap().is_none());
        std::fs::write(&status, serde_json::to_vec(&summary()).unwrap()).unwrap();
        assert!(read_status(&fd).unwrap().is_some());
    }

    #[test]
    fn parse_response_enforces_sender_kind_and_byte_limit() {
        let dest = address("lab1").unwrap();
        let reply = reply_seat("20261207-120000-abcdef").unwrap();
        let ok_body = serde_json::to_string(&Response {
            data: Some(STANDARD.encode(b"hello log\n")),
            error: None,
        })
        .unwrap();
        let ok_note = Note::new(dest.clone(), reply.clone(), Kind::Note, ok_body.clone());
        assert_eq!(parse_response(&ok_note, &dest).unwrap(), b"hello log\n");

        let err_body = serde_json::to_string(&Response {
            data: None,
            error: Some("build log is unavailable".into()),
        })
        .unwrap();
        let err_note = Note::new(dest.clone(), reply.clone(), Kind::Note, err_body);
        assert_eq!(
            parse_response(&err_note, &dest).unwrap_err(),
            "build log is unavailable"
        );

        // Wrong sender (builder-lab1 instead of logs-lab1) rejected
        let wrong_sender = Note::new(
            Seat::new("builder-lab1").unwrap(),
            reply.clone(),
            Kind::Note,
            ok_body.clone(),
        );
        assert!(parse_response(&wrong_sender, &dest).is_err());

        // Wrong kind (Kind::Receipt) rejected
        let wrong_kind = Note::new(dest.clone(), reply.clone(), Kind::Receipt, ok_body);
        assert!(parse_response(&wrong_kind, &dest).is_err());

        // Over-limit bytes (> MAX) rejected
        let big = serde_json::to_string(&Response {
            data: Some(STANDARD.encode(vec![b'x'; MAX as usize + 1])),
            error: None,
        })
        .unwrap();
        let big_note = Note::new(dest.clone(), reply, Kind::Note, big);
        assert!(parse_response(&big_note, &dest).is_err());
    }
}
