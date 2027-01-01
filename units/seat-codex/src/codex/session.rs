//! A binding is one CODEX_HOME. Codex stores its rollout under sessions/YYYY/MM/DD.
//! Its auth.json is a private copy of this login's file (never a symlink). A tag maps
//! the model-level session name to the current thread id, including after import.
//!
//! Of a forgotten binding the rollouts alone are kept for a time (hgl-ai#4125), apart from
//! the bindings, so that a person can read them and no run continues them.

use std::ffi::CString;
use std::fs;
use std::io;
use std::io::{BufRead as _, Read as _, Seek as _, Write as _};
use std::os::fd::{AsFd, BorrowedFd, OwnedFd};
use std::os::unix::fs::{MetadataExt as _, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::time::Duration;

use chrono::{DateTime, NaiveDateTime, Utc};
use rustix::fs::{
    AtFlags, CWD, Dir, FileType, FlockOperation, Mode, OFlags, fchmod, flock, fstat, mkdirat,
    openat, renameat, statat, unlinkat,
};
use rustix::io::{Errno, retry_on_intr};
use rustix::path::Arg;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use hgl_ai_kit::adaptor::binding::Binding;
use hgl_ai_kit::adaptor::login::{binding_dir, forgotten_mark, private_dir};
use hgl_ai_kit::adaptor::stamp::sha256_hex;

/// The adaptor's tag of the session a binding's directory keeps.
pub const TAG: &str = "hgl-session.json";
const IMPORT_TAG: &str = ".hgl-import-tag";
/// The most of a tag file: matches `read_tag`'s reader limit.
pub const MAX_TAG: u64 = super::auth::LIMIT;
// One JSON field containing a hyphenated UUID.
const MAX_STORED_TAG: u64 = MAX_TAG + b",\"import_token\":\"\"".len() as u64 + 36;
/// The most of a bundle read: a session file is text.
pub const MAX_BUNDLE: u64 = 256 << 20;
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Tag {
    pub name: String,
    pub id: String,
    pub model: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub runtime_version: Option<String>,
}

/// Why a session cannot be used, with the contract's code where one says it; a failure
/// of this host's files has none.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Refusal {
    pub code: Option<&'static str>,
    pub error: String,
}

impl Refusal {
    fn new(code: &'static str, error: impl Into<String>) -> Self {
        Refusal {
            code: Some(code),
            error: error.into(),
        }
    }

    /// A failure of this host's files: no code of the contract.
    fn io(what: &str, e: impl std::fmt::Display) -> Self {
        Refusal {
            code: None,
            error: format!("{what}: {e}"),
        }
    }
}

/// A session id as the CLI writes it, and so one file name: 1 to 128 letters, digits,
/// `-` and `_`. Nothing else names a file of a session (no `/`, no `..`).
pub fn id_ok(id: &str) -> bool {
    id.starts_with(|c: char| c.is_ascii_alphanumeric())
        && id.len() <= 128
        && id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
}

fn check_dir(path: &Path) -> io::Result<()> {
    match path.symlink_metadata() {
        Ok(m) if m.is_dir() => Ok(()),
        Ok(_) => Err(io::Error::other("invalid session directory")),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e),
    }
}

// Never let a substituted binding or sessions directory redirect an operation.
// Checks only what a sandboxed turn uses; `forget` checks its own directories outside.
fn checked_dir(login: &Path, b: &Binding) -> io::Result<PathBuf> {
    let dir = binding_dir(login, b);
    for path in [login.join("sessions"), dir.clone()] {
        check_dir(&path)?;
    }
    Ok(dir)
}

// Checked where `forget` runs, outside the turn's sandbox.
fn check_forget_dirs(login: &Path) -> io::Result<()> {
    for name in ["sessions/.forgotten", "sessions/.ended"] {
        step(&format!("checking {name}"), check_dir(&login.join(name)))?;
    }
    Ok(())
}

pub fn prepare(login: &Path, b: &Binding) -> io::Result<PathBuf> {
    let dir = checked_dir(login, b)?;
    private_dir(&dir)?;
    if dir.join("sessions").is_symlink() || dir.join("captures").is_symlink() {
        return Err(io::Error::other("unexpected session link"));
    }
    super::auth::sync_binding(login, &dir)?;
    Ok(dir)
}

/// Prepare a binding directory for `run`. Under OS confinement (Landlock or Seatbelt)
/// where `<login>` itself is denied, accept the binding's pre-populated regular `auth.json`.
/// Outside confinement, sync strictly under `<login>/.auth.lock` and fail closed on errors.
pub fn prepare_for_run(login: &Path, b: &Binding) -> io::Result<PathBuf> {
    let dir = checked_dir(login, b)?;
    private_dir(&dir)?;
    if dir.join("sessions").is_symlink() || dir.join("captures").is_symlink() {
        return Err(io::Error::other("unexpected session link"));
    }
    if super::auth::login_dir_confined(login) {
        super::auth::check_confined_binding(login, &dir)?;
    } else {
        super::auth::sync_binding(login, &dir)?;
    }
    Ok(dir)
}

fn save(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let tmp = path.with_file_name(uuid::Uuid::new_v4().to_string());
    let mut file = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&tmp)?;
    let saved = file.write_all(bytes).and_then(|()| fs::rename(&tmp, path));
    if saved.is_err() {
        let _ = fs::remove_file(tmp);
    }
    saved
}

#[derive(Serialize, Deserialize)]
struct StoredTag {
    #[serde(flatten)]
    tag: Tag,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    import_token: Option<String>,
}

fn read_stored_tag(dir: &Path) -> Option<StoredTag> {
    let bytes = super::auth::read_with_limit(&dir.join(TAG), MAX_STORED_TAG).ok()?;
    let mut stored: StoredTag = serde_json::from_slice(&bytes).ok()?;
    stored.import_token = stored
        .import_token
        .filter(|token| token.len() == 36 && uuid::Uuid::parse_str(token).is_ok());
    if bytes.len() as u64 > MAX_TAG {
        stored.import_token.as_ref()?;
        encode_tag(&stored.tag).ok()?;
    }
    let tag = &stored.tag;
    (id_ok(&tag.id) && !tag.name.contains(['\r', '\n'])).then_some(stored)
}

pub fn read_tag(dir: &Path) -> Option<Tag> {
    read_stored_tag(dir).map(|stored| stored.tag)
}

fn encode_tag(tag: &Tag) -> io::Result<Vec<u8>> {
    let bytes = serde_json::to_vec(tag)?;
    if bytes.len() as u64 > MAX_TAG {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "session tag too large",
        ));
    }
    Ok(bytes)
}

fn encode_stored_tag(tag: &Tag, import_token: Option<String>) -> io::Result<Vec<u8>> {
    let plain = encode_tag(tag)?;
    if import_token.is_none() {
        return Ok(plain);
    }
    let stored = serde_json::to_vec(&StoredTag {
        tag: tag.clone(),
        import_token,
    })?;
    if stored.len() as u64 > MAX_STORED_TAG {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "stored session tag too large",
        ));
    }
    Ok(stored)
}

pub fn write_tag(dir: &Path, tag: &Tag) -> io::Result<()> {
    let import_token = read_stored_tag(dir)
        .filter(|stored| stored.tag.id == tag.id)
        .and_then(|stored| stored.import_token);
    save(&dir.join(TAG), &encode_stored_tag(tag, import_token)?)
}

/// Open a directory for traversal without following links; Linux `O_PATH` needs only search
/// permission.
#[cfg(target_os = "linux")]
const TRAVERSE: OFlags = OFlags::PATH
    .union(OFlags::DIRECTORY)
    .union(OFlags::NOFOLLOW)
    .union(OFlags::CLOEXEC);

#[cfg(not(target_os = "linux"))]
const TRAVERSE: OFlags = DIR;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Forgotten {
    Yes,
    No,
    /// macOS Seatbelt denied reading the forgotten mark (`EPERM`).
    #[cfg(target_os = "macos")]
    Denied,
}

enum Step {
    Dir(OwnedFd),
    Stop(Forgotten),
}

fn open_traverse(at: impl AsFd, name: impl Arg) -> io::Result<Step> {
    match openat(at, name, TRAVERSE, Mode::empty()) {
        Ok(fd) => Ok(Step::Dir(fd)),
        Err(Errno::NOENT) => Ok(Step::Stop(Forgotten::No)),
        #[cfg(target_os = "macos")]
        Err(Errno::PERM) => Ok(Step::Stop(Forgotten::Denied)),
        Err(e) => Err(e.into()),
    }
}

fn pending_key(key: &str) -> String {
    format!(".import-{key}")
}

fn import_tag_key(key: &str) -> String {
    format!(".import-tag-{key}")
}

fn forgotten(login: &Path, b: &Binding, session: &str) -> io::Result<Forgotten> {
    let login_fd = match open_traverse(CWD, login)? {
        Step::Dir(fd) => fd,
        Step::Stop(outcome) => return Ok(outcome),
    };
    let sessions = match open_traverse(&login_fd, "sessions")? {
        Step::Dir(fd) => fd,
        Step::Stop(outcome) => return Ok(outcome),
    };
    let dir = match open_traverse(&sessions, ".forgotten")? {
        Step::Dir(fd) => fd,
        Step::Stop(outcome) => return Ok(outcome),
    };
    let key = b.key();
    let pending = pending_key(&key);
    let staged_tag = import_tag_key(&key);
    let mut file = loop {
        let current = open_mark_at(&dir, &key);
        match open_mark_at(&dir, &pending) {
            Ok(file) => match open_mark_at(&dir, &staged_tag) {
                Ok(_) => break file,
                Err(Errno::NOENT) => {}
                Err(e) => return Err(e.into()),
            },
            Err(Errno::NOENT) => {}
            #[cfg(target_os = "macos")]
            Err(Errno::PERM) => return Ok(Forgotten::Denied),
            Err(e) => return Err(e.into()),
        }
        match current {
            // A rollback can replace the canonical file between the two opens.
            Ok(file) if file.metadata()?.nlink() == 0 => {}
            Ok(file) => break file,
            Err(Errno::NOENT) => return Ok(Forgotten::No),
            #[cfg(target_os = "macos")]
            Err(Errno::PERM) => return Ok(Forgotten::Denied),
            Err(e) => return Err(e.into()),
        }
    };
    if !file.metadata()?.is_file() {
        return Err(io::Error::other("invalid forgotten mark"));
    }
    let mut text = String::new();
    file.read_to_string(&mut text)?;
    Ok(if text.lines().any(|l| l == session) {
        Forgotten::Yes
    } else {
        Forgotten::No
    })
}

fn open_mark_at(dir: &OwnedFd, key: &str) -> Result<fs::File, Errno> {
    let flags = OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC;
    openat(dir, key, flags, Mode::empty()).map(fs::File::from)
}

/// The time and the session id in a rollout's file name.
fn rollout(name: &str) -> Option<(NaiveDateTime, &str)> {
    let name = name.strip_prefix("rollout-")?.strip_suffix(".jsonl")?;
    let (stamp, id) = name.split_at_checked(19)?;
    let id = id.strip_prefix('-').filter(|id| id_ok(id))?;
    let stamp = NaiveDateTime::parse_from_str(stamp, "%Y-%m-%dT%H-%M-%S").ok()?;
    Some((stamp, id))
}

/// Search the dated rollout directories only, without following symlinks.
fn find(dir: &Path, id: &str) -> Option<PathBuf> {
    let root = dir.join("sessions");
    if !id_ok(id) || !root.symlink_metadata().ok()?.is_dir() {
        return None;
    }
    let mut dirs = vec![root];
    for _ in 0..3 {
        dirs = dirs
            .into_iter()
            .filter_map(|d| fs::read_dir(d).ok())
            .flatten()
            .flatten()
            .filter(|e| e.file_type().is_ok_and(|t| t.is_dir()))
            .map(|e| e.path())
            .collect();
    }
    dirs.into_iter()
        .filter_map(|d| fs::read_dir(d).ok())
        .flatten()
        .flatten()
        .find(|e| {
            e.file_type().is_ok_and(|t| t.is_file())
                && e.file_name()
                    .to_str()
                    .and_then(rollout)
                    .is_some_and(|(_, of)| of == id)
        })
        .map(|e| e.path())
}

pub(super) fn open_regular(path: &Path) -> io::Result<fs::File> {
    let file = fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK | libc::O_NOFOLLOW)
        .open(path)?;
    if !file.metadata()?.is_file() {
        return Err(io::Error::other("expected a regular file"));
    }
    Ok(file)
}

/// The text of a forgotten mark, never through a link or from anything but a regular file.
/// `None`: there is no mark.
fn read_mark(mark: &Path) -> io::Result<Option<String>> {
    let mut file = match open_regular(mark) {
        Ok(file) => file,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e),
    };
    let mut text = String::new();
    file.read_to_string(&mut text)?;
    Ok(Some(text))
}

/// Read the complete session header or fail closed, even when the tail is readable.
pub(super) fn header(file: &mut fs::File, limit: u64) -> io::Result<Value> {
    use std::io::{BufRead as _, BufReader};
    let mut head = Vec::new();
    BufReader::new(file.take(limit + 1)).read_until(b'\n', &mut head)?;
    if head.len() as u64 > limit {
        return Err(io::Error::other("rollout header too large"));
    }
    let mut meta: Value = serde_json::from_slice(&head)?;
    if meta["type"] != "session_meta" || !meta["payload"].is_object() {
        return Err(io::Error::other("invalid rollout header"));
    }
    Ok(meta["payload"].take())
}

fn matches_id(path: &Path, id: &str) -> bool {
    open_regular(path)
        .and_then(|mut f| header(&mut f, MAX_BUNDLE))
        .is_ok_and(|meta| meta["id"] == id)
}

pub fn resume(
    login: &Path,
    b: &Binding,
    dir: &Path,
    session: &str,
    model: &str,
) -> Result<String, Refusal> {
    let checked = checked_dir(login, b).map_err(|e| Refusal::io("binding", e))?;
    if dir == checked
        && let Some(tag) = read_tag(dir)
        && tag.model == model
        && tag.name == b.session_name(model)
        && (tag.name == session || tag.id == session)
        && find(dir, &tag.id).is_some_and(|path| matches_id(&path, &tag.id))
    {
        // A sandboxed turn can resume its own copy even if the login is inaccessible.
        check_staged_tag(dir, session, Some(&tag))?;
        // By its id: the session forgotten before it had the same name (hgl-ai#7496).
        let state = forgotten(login, b, &tag.id);
        match state {
            Ok(Forgotten::Yes) => {
                return Err(Refusal::new("forgotten", "the session was forgotten"));
            }
            Err(e)
                if !matches!(
                    e.raw_os_error(),
                    Some(libc::EACCES | libc::EPERM | libc::ENOTDIR | libc::ELOOP)
                ) =>
            {
                return Err(Refusal::io("binding", e));
            }
            _ => {}
        }
        return Ok(tag.id);
    }
    check_staged_tag(&checked, session, None)?;
    if forgotten(login, b, session).map_err(|e| Refusal::io("binding", e))? == Forgotten::Yes {
        return Err(Refusal::new("forgotten", "the session was forgotten"));
    }
    Err(Refusal::new(
        "no-session",
        "not a session of this binding and model",
    ))
}

/// What `export` gives: the tags' version and model, the bytes and their hash.
#[derive(Debug)]
pub struct Exported {
    pub tag: Tag,
    pub runtime_version: String,
    pub bytes: u64,
    pub sha256: String,
}

/// Write the binding's session `session` (its name or id) to `out`, in the CLI's own
/// form: its session file. Nothing of the session changes.
pub fn export(login: &Path, b: &Binding, session: &str, out: &Path) -> Result<Exported, Refusal> {
    let dir = checked_dir(login, b).map_err(|e| Refusal::io("binding", e))?;
    check_dir(&login.join("sessions/.forgotten")).map_err(|e| Refusal::io("binding", e))?;
    let tag = read_tag(&dir)
        .filter(|t| t.name == b.session_name(&t.model) && (t.name == session || t.id == session));
    check_staged_tag(&dir, session, tag.as_ref())?;
    let file = tag.as_ref().and_then(|t| find(&dir, &t.id));
    // As in `resume`: the name is the current session's only where its rollout is there.
    let marked = match (&tag, &file) {
        (Some(t), Some(file)) if t.id != session && matches_id(file, &t.id) => &t.id,
        _ => session,
    };
    let state = forgotten(login, b, marked).map_err(|e| Refusal::io("binding", e))?;
    if state == Forgotten::Yes {
        return Err(Refusal::new("forgotten", "the session was forgotten"));
    }
    #[cfg(target_os = "macos")]
    if state == Forgotten::Denied {
        return Err(Refusal::io(
            "binding",
            io::Error::from(io::ErrorKind::PermissionDenied),
        ));
    }
    let none = || Refusal::new("no-session", "no such session in this binding");
    let tag = tag.ok_or_else(none)?;
    let file = file.ok_or_else(none)?;
    let bytes = read_bounded(&file).map_err(|e| Refusal::io("reading the session", e))?;

    let (lines, id) = entries(&bytes).map_err(|_| none())?;
    if id != tag.id {
        return Err(none());
    }
    let runtime_version = lines[0]["payload"]["cli_version"]
        .as_str()
        .filter(|s| !s.trim().is_empty())
        .map(String::from)
        .or_else(|| tag.runtime_version.clone())
        .unwrap_or_else(|| "unknown".into());
    // The final component is replaced by rename, so check the actual parent
    // (including symlinks and ..) even when the output does not exist yet.
    let parent = std::path::absolute(out)
        .and_then(|p| p.parent().unwrap_or(&p).canonicalize())
        .map_err(|e| Refusal::io("bundle directory", e))?;
    // Login placement returns the canonical account directory. Protect all
    // accounts, including siblings reached through an alias.
    let root = login
        .parent()
        .ok_or_else(|| Refusal::io("bundle", "missing logins root"))?;
    if parent.starts_with(root) || out.is_symlink() {
        return Err(Refusal::io("bundle", "unsafe output path"));
    }
    let name = out
        .file_name()
        .ok_or_else(|| Refusal::io("bundle", "missing file name"))?;
    save(&parent.join(name), &bytes).map_err(|e| Refusal::io("writing the bundle", e))?;
    Ok(Exported {
        runtime_version,
        bytes: bytes.len() as u64,
        sha256: sha256_hex(&bytes),
        tag,
    })
}

pub fn read_bounded(p: &Path) -> Result<Vec<u8>, String> {
    let f = open_regular(p).map_err(|e| format!("{}: {e}", p.display()))?;
    let mut buf = Vec::new();
    f.take(MAX_BUNDLE + 1)
        .read_to_end(&mut buf)
        .map_err(|e| format!("{}: {e}", p.display()))?;
    if buf.len() as u64 > MAX_BUNDLE {
        return Err(format!("{} is over {MAX_BUNDLE} bytes", p.display()));
    }
    Ok(buf)
}

fn entries(bytes: &[u8]) -> Result<(Vec<Value>, String), Refusal> {
    let bad = || Refusal::new("bad-bundle", "expected one Codex rollout");
    let text = std::str::from_utf8(bytes).map_err(|_| bad())?;
    let mut lines = Vec::new();
    for line in text.lines() {
        if !lines.is_empty() && line.trim().is_empty() {
            continue;
        }
        let v: Value = serde_json::from_str(line).map_err(|_| bad())?;
        if !v["type"].is_string()
            || !v["payload"].is_object()
            || (v["type"] == "session_meta") != lines.is_empty()
        {
            return Err(bad());
        }
        lines.push(v);
    }
    let meta = lines.first().ok_or_else(bad)?;
    let id = meta["payload"]["id"]
        .as_str()
        .filter(|id| id_ok(id))
        .ok_or_else(bad)?
        .to_string();
    Ok((lines, id))
}

/// The level of an import.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Level {
    Full,
    Replay,
}

/// Import the bundle `bytes`, exported under `tags_model` and `version`, into the
/// binding's directory under the new login, at `level`, for `model`. The result is the
/// session's name.
pub fn import(
    login: &Path,
    b: &Binding,
    bytes: &[u8],
    level: Level,
    tags_model: &str,
    version: &str,
    model: &str,
) -> Result<Tag, Refusal> {
    let (lines, id) = entries(bytes)?;
    let time = lines[0]["timestamp"]
        .as_str()
        .and_then(|s| chrono::DateTime::parse_from_rfc3339(s).ok())
        .ok_or_else(|| Refusal::new("bad-bundle", "missing rollout timestamp"))?;
    if level == Level::Full
        && (model != tags_model || lines[0]["payload"].get("model").is_some_and(|m| m != model))
    {
        return Err(Refusal::new(
            "not-accepted",
            "full keeps the session's model; another model is a replay",
        ));
    }
    let (tag, text) = match level {
        Level::Full => {
            let tag = Tag {
                name: b.session_name(tags_model),
                id,
                model: tags_model.into(),
                runtime_version: Some(version.into()),
            };
            (tag, String::from_utf8_lossy(bytes).into_owned())
        }
        Level::Replay => {
            let new = uuid::Uuid::new_v4().to_string();
            let text = replay(&lines, &new, model)?;
            if text.is_empty() {
                return Err(Refusal::new(
                    "bad-bundle",
                    "the bundle holds no text of a user or an assistant to replay",
                ));
            }
            let tag = Tag {
                name: b.session_name(model),
                id: new,
                model: model.into(),
                runtime_version: Some(version.into()),
            };
            (tag, text)
        }
    };
    // Check the serialized tag size before mutating the binding.
    let encoded = encode_tag(&tag).map_err(|e| Refusal::new("not-accepted", e.to_string()))?;
    let dir = checked_dir(login, b).map_err(|e| Refusal::io("the binding's directory", e))?;
    private_dir(&login.join("sessions")).map_err(|e| Refusal::io("the sessions directory", e))?;
    let sessions = open_dir(CWD, login)
        .and_then(|login| open_dir(login, "sessions"))
        .map_err(|e| Refusal::io("the sessions directory", e))?;
    // Use the same lock as forget through installation and any mark restoration.
    let _ending = lock_ending(&sessions).map_err(|e| Refusal::io("the sessions lock", e))?;
    check_dir(&login.join("sessions/.forgotten"))
        .map_err(|e| Refusal::io("the forgotten mark", e))?;
    let mark = forgotten_mark(login, b);
    let pending = mark.with_file_name(pending_key(&b.key()));
    let staged_tag = mark.with_file_name(import_tag_key(&b.key()));
    recover_import(&mark, &pending, &staged_tag, &dir)
        .map_err(|e| Refusal::io("recovering the forgotten mark", e))?;
    let changed = begin_mark_update(&mark, &pending, &staged_tag, &dir, &tag)
        .map_err(|e| Refusal::io("the forgotten mark", e))?;
    let installed = install_import(
        login,
        b,
        &tag,
        &text,
        &encoded,
        time,
        changed.then_some(staged_tag.as_path()),
    );
    if changed {
        if installed.is_ok() {
            let _ = fs::remove_file(&pending);
            let _ = fs::remove_file(dir.join(IMPORT_TAG));
        } else {
            recover_import(&mark, &pending, &staged_tag, &dir)
                .map_err(|e| Refusal::io("restoring the forgotten mark", e))?;
        }
    }
    installed.map(|()| tag)
}

// The protected tag is published by rename to commit. The binding holds a separate
// record for sandboxed readers and cannot affect recovery by dropping that record.
fn begin_mark_update(
    mark: &Path,
    pending: &Path,
    staged_tag: &Path,
    dir: &Path,
    tag: &Tag,
) -> io::Result<bool> {
    let Some(text) = read_mark(mark)? else {
        return Ok(false);
    };
    let mut kept = String::new();
    let mut changed = false;
    for line in text.lines() {
        if line == tag.name || line == tag.id {
            changed = true;
        } else {
            kept.push_str(line);
            kept.push('\n');
        }
    }
    if changed {
        let mut replacement = tempfile::NamedTempFile::new_in(mark.parent().unwrap())?;
        replacement.write_all(kept.as_bytes())?;
        let prior_id = read_tag(dir)
            .filter(|prior| {
                text.lines()
                    .any(|line| line == prior.name || line == prior.id)
            })
            .map(|prior| prior.id);
        let token = uuid::Uuid::new_v4().to_string();
        let encoded = encode_stored_tag(tag, Some(token.clone()))?;
        let guard = serde_json::to_vec(&(&tag.name, &tag.id, prior_id, token))?;
        private_dir(dir)?;
        save(staged_tag, &encoded)?;
        let setup = || {
            save(&dir.join(IMPORT_TAG), &guard)?;
            fs::hard_link(mark, pending)?;
            replacement.persist(mark)?;
            Ok(())
        };
        if let Err(e) = setup() {
            recover_import(mark, pending, staged_tag, dir)?;
            return Err(e);
        }
    }
    Ok(changed)
}

fn remove_if_present(path: &Path) -> io::Result<()> {
    match fs::remove_file(path) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        result => result,
    }
}

fn recover_import(mark: &Path, pending: &Path, staged_tag: &Path, dir: &Path) -> io::Result<()> {
    match staged_tag.symlink_metadata() {
        Ok(_) => {
            restore_pending_mark(mark, pending)?;
            fs::remove_file(staged_tag)?;
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => remove_if_present(pending)?,
        Err(e) => return Err(e),
    }
    remove_if_present(&dir.join(IMPORT_TAG))
}

fn check_staged_tag(dir: &Path, session: &str, tag: Option<&Tag>) -> Result<(), Refusal> {
    let bytes = match super::auth::read(&dir.join(IMPORT_TAG)) {
        Ok(bytes) => bytes,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(Refusal::io("reading the pending import", e)),
    };
    let (name, id, prior_id, token): (String, String, Option<String>, String) =
        serde_json::from_slice(&bytes).map_err(|e| Refusal::io("reading the pending import", e))?;
    let matches = match tag {
        Some(tag) => tag.id == id || prior_id.as_deref() == Some(tag.id.as_str()),
        None => name == session || id == session || prior_id.as_deref() == Some(session),
    };
    let published = read_stored_tag(dir).is_some_and(|stored| {
        stored.tag.id == id && stored.import_token.as_deref() == Some(token.as_str())
    });
    if matches && !published {
        return Err(Refusal::new("forgotten", "the session was forgotten"));
    }
    Ok(())
}

fn restore_pending_mark(mark: &Path, pending: &Path) -> io::Result<()> {
    match open_regular(pending) {
        Ok(_) => {}
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e),
    }
    fs::rename(pending, mark)?;
    // If interrupted before replacement, both paths name the same inode and rename is a no-op.
    match fs::remove_file(pending) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        result => result,
    }
}

fn install_import(
    login: &Path,
    b: &Binding,
    tag: &Tag,
    text: &str,
    encoded: &[u8],
    time: DateTime<chrono::FixedOffset>,
    staged: Option<&Path>,
) -> Result<(), Refusal> {
    let dir = prepare(login, b).map_err(|e| Refusal::io("the binding's directory", e))?;

    let mut day = dir.clone();
    for part in ["sessions", "%Y", "%m", "%d"] {
        day.push(time.format(part).to_string());
        if day.is_symlink() {
            return Err(Refusal::io("rollout", "unexpected link"));
        }
        private_dir(&day).map_err(|e| Refusal::io("rollout directory", e))?;
    }
    match find(&dir, &tag.id) {
        Some(path) if matches_id(&path, &tag.id) => save(&path, text.as_bytes()),
        Some(_) => return Err(Refusal::new("bad-bundle", "conflicting rollout id")),
        None => {
            // An exact-name miss can still alias an existing file on a
            // case-insensitive volume. Install without replacing any entry.
            let path = day.join(format!(
                "rollout-{}-{}.jsonl",
                time.format("%Y-%m-%dT%H-%M-%S"),
                tag.id
            ));
            save_new(&day, &path, text.as_bytes())
        }
    }
    .map_err(|e| Refusal::io("writing the session", e))?;
    if let Some(staged) = staged {
        fs::rename(staged, dir.join(TAG))
    } else {
        save(&dir.join(TAG), encoded)
    }
    .map_err(|e| Refusal::io("writing the session's tag", e))
}

fn save_new(day: &Path, path: &Path, bytes: &[u8]) -> io::Result<()> {
    let mut tmp = tempfile::NamedTempFile::new_in(day)?;
    tmp.write_all(bytes)?;
    tmp.persist_noclobber(path)?;
    Ok(())
}

/// Rebuild only user and assistant message text. No source account,
/// tool output, reasoning, instructions or opaque model state travels.
fn replay(lines: &[Value], id: &str, model: &str) -> Result<String, Refusal> {
    let timestamp = &lines[0]["timestamp"];
    let version = lines[0]["payload"]["cli_version"]
        .as_str()
        .filter(|s| super::version_ok(s))
        .ok_or_else(|| Refusal::new("bad-bundle", "invalid CLI version"))?;
    let meta = json!({"timestamp":timestamp,"type":"session_meta","payload":{
        "id":id,"timestamp":timestamp,"cli_version":version,
        "source":"exec","originator":"codex_exec","model":model}});
    let mut out = String::new();
    for v in lines {
        let p = &v["payload"];
        if v["type"] != "response_item" || p["type"] != "message" {
            continue;
        }
        let kind = match p["role"].as_str() {
            Some("user") => "input_text",
            Some("assistant") => "output_text",
            _ => continue,
        };
        let Some(blocks) = p["content"].as_array() else {
            continue;
        };
        let content: Vec<_> = blocks
            .iter()
            .filter(|b| b["type"] == kind)
            .filter_map(|b| b["text"].as_str().filter(|s| !s.trim().is_empty()))
            .map(|text| json!({"type":kind,"text":text}))
            .collect();
        if content.is_empty() {
            continue;
        }
        if out.is_empty() {
            out.push_str(&format!("{meta}\n"));
        }
        let sent = v["timestamp"]
            .as_str()
            .filter(|s| chrono::DateTime::parse_from_rfc3339(s).is_ok())
            .ok_or_else(|| Refusal::new("bad-bundle", "invalid message timestamp"))?;
        let entry = json!({"timestamp":sent,"type":"response_item","payload":{
            "type":"message","role":p["role"],"content":content}});
        out.push_str(&format!("{entry}\n"));
    }
    Ok(out)
}

/// The end of a task in a directory's name, in UTC: `20261223T153856123Z`.
const ENDED: &str = "%Y%m%dT%H%M%S%3fZ";
/// Where `forget` makes a transcript whole before it is among the ended ones, each in
/// `<binding's key>.<a new id>`: beside the bindings, where no turn can write. One `forget`
/// of a login at a time has the lock on it, so what is there is its own or was cut off.
pub(super) const ENDING: &str = ".ending";

/// Open a directory, and not through a link.
const DIR: OFlags = OFlags::RDONLY
    .union(OFlags::DIRECTORY)
    .union(OFlags::NOFOLLOW)
    .union(OFlags::CLOEXEC);

pub(super) fn open_dir(at: impl AsFd, name: impl Arg) -> Result<OwnedFd, Errno> {
    openat(at, name, DIR, Mode::empty())
}

/// Give the owner back the permissions `mode` of `name`, never through a link.
fn restore(at: &OwnedFd, name: impl Arg, mode: Mode) -> Result<(), Errno> {
    // Linux changes no mode by a name without following it, and none by such a handle
    // but through its own name.
    #[cfg(target_os = "linux")]
    {
        use std::os::fd::AsRawFd as _;
        let path = OFlags::PATH | OFlags::NOFOLLOW | OFlags::CLOEXEC;
        let held = openat(at, name, path, Mode::empty())?;
        rustix::fs::chmod(format!("/proc/self/fd/{}", held.as_raw_fd()), mode)
    }
    #[cfg(not(target_os = "linux"))]
    {
        rustix::fs::chmodat(at, name, mode, AtFlags::SYMLINK_NOFOLLOW)
    }
}

/// A directory that a turn could write in, and take the owner's permissions from, made
/// usable; `None` where there is none.
fn turns_dir(at: &OwnedFd, name: impl Arg + Copy) -> io::Result<Option<OwnedFd>> {
    let dir = match open_dir(at, name) {
        Err(Errno::ACCESS) => restore(at, name, Mode::RWXU).and_then(|()| open_dir(at, name)),
        dir => dir,
    };
    match dir {
        Ok(dir) => {
            fchmod(&dir, Mode::RWXU)?;
            Ok(Some(dir))
        }
        Err(Errno::NOENT | Errno::LOOP | Errno::NOTDIR) => Ok(None),
        Err(e) => Err(e.into()),
    }
}

pub(super) fn names(dir: &OwnedFd) -> io::Result<Vec<CString>> {
    let mut names = Vec::new();
    for entry in Dir::read_from(dir)? {
        let name = entry?.file_name().to_owned();
        if !matches!(name.to_bytes(), b"." | b"..") {
            names.push(name);
        }
    }
    Ok(names)
}

/// Whether `name` is a regular file with no second name, as a hard link has.
fn regular(at: &OwnedFd, name: &str) -> io::Result<bool> {
    match statat(at, name, AtFlags::SYMLINK_NOFOLLOW) {
        Ok(st) => Ok(
            FileType::from_raw_mode(st.st_mode as _) == FileType::RegularFile && st.st_nlink == 1,
        ),
        Err(Errno::NOENT) => Ok(false),
        Err(e) => Err(e.into()),
    }
}

/// Open the regular file `name` that a turn left, whatever permissions it took from it.
fn turns_file(at: &OwnedFd, name: &str) -> io::Result<Option<fs::File>> {
    if !regular(at, name)? {
        return Ok(None);
    }
    let read = OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC;
    let open = || openat(at, name, read, Mode::empty());
    let file = match open() {
        Err(Errno::ACCESS) => restore(at, name, Mode::RUSR | Mode::WUSR).and_then(|()| open()),
        file => file,
    };
    let file = match file {
        Ok(file) => fs::File::from(file),
        Err(Errno::NOENT | Errno::LOOP) => return Ok(None),
        Err(e) => return Err(e.into()),
    };
    let meta = file.metadata()?;
    Ok((meta.is_file() && meta.nlink() == 1).then_some(file))
}

/// Whether `file` begins as the rollout of session `id`.
fn genuine(file: &mut fs::File, id: &str) -> io::Result<bool> {
    file.rewind()?;
    match header(file, MAX_BUNDLE) {
        Ok(meta) => Ok(meta["id"] == id),
        // A failure of this host says nothing about the file.
        Err(e) if e.raw_os_error().is_some() => Err(e),
        Err(_) => Ok(false),
    }
}

/// The adaptor's own directory `name`, made if it is not there.
fn own_dir(at: &OwnedFd, name: &str) -> io::Result<OwnedFd> {
    match mkdirat(at, name, Mode::RWXU) {
        Ok(()) | Err(Errno::EXIST) => Ok(open_dir(at, name)?),
        Err(e) => Err(e.into()),
    }
}

fn lock_ending(sessions: &OwnedFd) -> io::Result<OwnedFd> {
    let ending = own_dir(sessions, ENDING)?;
    retry_on_intr(|| flock(&ending, FlockOperation::LockExclusive))?;
    Ok(ending)
}

/// Call `day` with each directory `YYYY/MM/DD` under `at`, and its path.
fn each_day(
    at: &OwnedFd,
    path: &str,
    day: &mut dyn FnMut(&OwnedFd, &str) -> io::Result<()>,
) -> io::Result<()> {
    if path.matches('/').count() == 3 {
        return day(at, path);
    }
    for name in names(at)? {
        if let Ok(part) = name.to_str()
            && let Some(dir) = turns_dir(at, part)?
        {
            each_day(&dir, &format!("{path}{part}/"), day)?;
        }
    }
    Ok(())
}

/// Copy the CLI's rollouts from the binding's directory `home` to the ended ones, before it
/// goes. A turn, or what it left running, can write in `home` at any time: each directory
/// is held open and never reached through a link, and what is kept is a copy that nothing
/// but the adaptor has open, checked as such. What is no rollout could be the sign-in.
fn keep(
    sessions: &OwnedFd,
    ending: &OwnedFd,
    home: &OwnedFd,
    b: &Binding,
    now: DateTime<Utc>,
) -> io::Result<()> {
    let Some(rollouts) = turns_dir(home, "sessions")? else {
        return Ok(());
    };
    let whole = format!("{}.{}", b.key(), uuid::Uuid::new_v4());
    let to = own_dir(ending, &whole)?;
    let kept = each_day(&rollouts, "", &mut |day, date| copy_day(day, date, &to)).and_then(|()| {
        if names(&to)?.is_empty() {
            return Ok(());
        }
        let ended = own_dir(sessions, ".ended")?;
        let name = format!("{}.{}", b.key(), now.format(ENDED));
        renameat(ending, &whole, &ended, name.as_str())?;
        // The new copy is whole: an older one that stays costs room alone, until it expires.
        if let Err(e) = drop_repeated(&ended, &name, &to, b) {
            tracing::warn!("removing an earlier copy of a transcript: {e}");
        }
        Ok(())
    });
    // Nothing is there any more where it was kept.
    let cleared = remove(ending, whole.as_str());
    kept.and(cleared)
}

/// Call `f` with each of `all`. One that fails holds up no other; the last failure is returned.
fn each<T>(all: Vec<T>, mut f: impl FnMut(T) -> io::Result<()>) -> io::Result<()> {
    let mut failed = Ok(());
    for one in all {
        if let Err(e) = f(one) {
            failed = Err(e);
        }
    }
    failed
}

/// Remove from the other ended directories of `b` each rollout that the new one, `to` with
/// the name `new`, holds whole: a `forget` that failed after its copy had kept it before.
fn drop_repeated(ended: &OwnedFd, new: &str, to: &OwnedFd, b: &Binding) -> io::Result<()> {
    let key = b.key();
    each(names(ended)?, |entry| {
        let Ok(name) = entry.to_str() else {
            return Ok(());
        };
        if name == new || name.rsplit_once('.').is_none_or(|(of, _)| of != key) {
            return Ok(());
        }
        let Some(dir) = turns_dir(ended, name)? else {
            return Ok(());
        };
        let dropped = each(names(to)?, |file| {
            if let Ok(file) = file.to_str()
                && let Some(old) = turns_file(&dir, file)?
                && let Some(copy) = turns_file(to, file)?
                && begins_with(copy, old)?
            {
                remove(&dir, file)?;
            }
            Ok(())
        });
        if names(&dir)?.is_empty() {
            remove(ended, name)?;
        }
        dropped
    })
}

/// Whether `file` is `start`, or that and more: a turn can have written on in between.
fn begins_with(file: fs::File, start: fs::File) -> io::Result<bool> {
    let len = start.metadata()?.len();
    if file.metadata()?.len() < len {
        return Ok(false);
    }
    let mut file = io::BufReader::new(file);
    let mut start = io::BufReader::new(start.take(len));
    loop {
        let (a, b) = (file.fill_buf()?, start.fill_buf()?);
        let n = a.len().min(b.len());
        if n == 0 {
            return Ok(b.is_empty());
        }
        if a[..n] != b[..n] {
            return Ok(false);
        }
        file.consume(n);
        start.consume(n);
    }
}

/// Copy the rollouts in the directory `day` of `date` to `to`. The date in a rollout's name
/// is its directory's, so no two have one name.
fn copy_day(day: &OwnedFd, date: &str, to: &OwnedFd) -> io::Result<()> {
    for name in names(day)? {
        let Ok(name) = name.to_str() else { continue };
        let Some((stamp, id)) = rollout(name) else {
            continue;
        };
        if stamp.format("%Y/%m/%d/").to_string() != date {
            continue;
        }
        let Some(mut file) = turns_file(day, name)? else {
            continue;
        };
        if !genuine(&mut file, id)? {
            continue;
        }
        let new = OFlags::RDWR | OFlags::CREATE | OFlags::EXCL | OFlags::CLOEXEC;
        let mut copy = fs::File::from(openat(to, name, new, Mode::RUSR | Mode::WUSR)?);
        let meta = file.metadata()?;
        file.rewind()?;
        // No more than there is now: a writer could go on for ever.
        io::copy(&mut (&mut file).take(meta.len()), &mut copy)?;
        // It can have changed since the check.
        if genuine(&mut copy, id)? {
            // By this time `usage` finds the newest.
            copy.set_modified(meta.modified()?)?;
        } else {
            remove(to, name)?;
        }
    }
    Ok(())
}

/// Remove what a `forget` of this binding left when it was cut off.
fn clear_cut_off(ending: &OwnedFd, b: &Binding) -> io::Result<()> {
    let key = b.key();
    for name in names(ending)? {
        let of = name.to_str().ok().and_then(|n| n.rsplit_once('.'));
        if of.is_some_and(|(of, _)| of == key) {
            remove(ending, name.as_c_str())?;
        }
    }
    Ok(())
}

/// State of `<login>/sessions/.ending/` for read-only `health` inspection.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Ending {
    /// Absent or empty.
    Clean,
    /// A live `forget` holds the exclusive lock on `sessions/.ending/`.
    Busy,
    /// Leftover entries from an interrupted `forget` (no `forget` holds the lock).
    Leftover(usize),
}

/// Inspect `<login>/sessions/.ending/` relative to an already-verified login directory
/// descriptor. Read-only and never follows symlinks.
pub fn ending_at(login: BorrowedFd<'_>, uid: u32) -> io::Result<Ending> {
    let sessions = match open_dir(login, "sessions") {
        Ok(fd) => fd,
        Err(Errno::NOENT) => return Ok(Ending::Clean),
        Err(e) => return Err(e.into()),
    };
    if fstat(&sessions)?.st_uid != uid {
        return Err(io::Error::other(
            "sessions directory is not owned by this user",
        ));
    }
    let ending = match open_dir(&sessions, ENDING) {
        Ok(fd) => fd,
        Err(Errno::NOENT) => return Ok(Ending::Clean),
        Err(e) => return Err(e.into()),
    };
    if fstat(&ending)?.st_uid != uid {
        return Err(io::Error::other(
            "sessions/.ending is not owned by this user",
        ));
    }
    match retry_on_intr(|| flock(&ending, FlockOperation::NonBlockingLockShared)) {
        Ok(()) => {}
        Err(Errno::WOULDBLOCK) => return Ok(Ending::Busy),
        Err(e) => return Err(e.into()),
    }
    let count = names(&ending)?.len();
    Ok(if count == 0 {
        Ending::Clean
    } else {
        Ending::Leftover(count)
    })
}

/// Delete the transcripts of the tasks that ended `keep` or longer before `now`. One that
/// cannot be deleted holds up no other.
pub fn expire(login: &Path, keep: Duration, now: DateTime<Utc>) -> io::Result<()> {
    let sessions = open_dir(CWD, login).and_then(|login| open_dir(login, "sessions"));
    let ended = match sessions.and_then(|sessions| open_dir(sessions, ".ended")) {
        Err(Errno::NOENT) => return Ok(()),
        ended => ended?,
    };
    each(names(&ended)?, |entry| {
        let at = entry
            .to_str()
            .ok()
            .and_then(|n| NaiveDateTime::parse_from_str(n.rsplit('.').next()?, ENDED).ok());
        // An end in the future has no age.
        let age = at.and_then(|at| (now - at.and_utc()).to_std().ok());
        if age.is_some_and(|age| age >= keep) {
            remove(&ended, entry.as_c_str())?;
        }
        Ok(())
    })
}

/// Remove `name` in the open directory `at`, and what is in it, never through a link and
/// whatever permissions a turn took from the owner.
pub(super) fn remove(at: &OwnedFd, name: impl Arg + Copy) -> io::Result<()> {
    let gone = match unlinkat(at, name, AtFlags::empty()) {
        // A directory: Linux and macOS say so in two ways.
        Err(Errno::ISDIR | Errno::PERM) => match turns_dir(at, name)? {
            Some(dir) => {
                for inner in names(&dir)? {
                    remove(&dir, inner.as_c_str())?;
                }
                unlinkat(at, name, AtFlags::REMOVEDIR)
            }
            None => unlinkat(at, name, AtFlags::empty()),
        },
        gone => gone,
    };
    match gone {
        // Another command was first.
        Ok(()) | Err(Errno::NOENT) => Ok(()),
        Err(e) => Err(e.into()),
    }
}

/// Note the session of `tag` in `mark`, whole or not at all. What is noted already is not
/// noted again, however often a `forget` that fails later is repeated. The caller holds the
/// lock of [`lock_ending`].
fn note_forgotten(mark: &Path, tag: &Tag) -> io::Result<()> {
    let old = read_mark(mark)?.unwrap_or_default();
    let mut text = old.clone();
    for line in [&tag.name, &tag.id] {
        if old.lines().any(|l| l == line) {
            continue;
        }
        if !text.is_empty() && !text.ends_with('\n') {
            text.push('\n');
        }
        text.push_str(line);
        text.push('\n');
    }
    if text == old {
        return Ok(());
    }
    save(mark, text.as_bytes())
}

/// Say which step of a `forget` failed, by names within the login alone.
fn step<T>(what: &str, done: io::Result<T>) -> io::Result<T> {
    done.map_err(|e| io::Error::new(e.kind(), format!("{what}: {e}")))
}

/// Remove the binding's copy: its directory, and nothing of another binding. The names
/// it held are noted, so that a forgotten session is not continued. With `kept` its transcripts
/// stay until [`expire`] deletes them. `false`: there was nothing to forget.
pub fn forget(login: &Path, b: &Binding, kept: bool, now: DateTime<Utc>) -> io::Result<bool> {
    let dir = step("checking the binding's directory", checked_dir(login, b))?;
    check_forget_dirs(login)?;
    if std::fs::symlink_metadata(&dir).is_err() {
        return Ok(false);
    }
    let sessions = open_dir(CWD, login).and_then(|login| open_dir(login, "sessions"));
    let sessions = step("opening sessions", sessions.map_err(Into::into))?;
    let key = b.key();
    // Held to the end. After a wait, another `forget` can have done the work.
    let ending = step("locking sessions/.ending", lock_ending(&sessions))?;
    // Usable again, before the tag in it is read.
    let home = turns_dir(&sessions, key.as_str());
    let Some(home) = step("opening the binding's directory", home)? else {
        return Ok(false);
    };
    let tag = read_tag(&dir);
    let mark = forgotten_mark(login, b);
    if let Some(parent) = mark.parent() {
        step("making sessions/.forgotten", private_dir(parent))?;
    }
    let recovered = recover_import(
        &mark,
        &mark.with_file_name(pending_key(&key)),
        &mark.with_file_name(import_tag_key(&key)),
        &dir,
    );
    step("recovering an interrupted import", recovered)?;
    if let Some(tag) = &tag {
        step(
            "noting the session in sessions/.forgotten",
            note_forgotten(&mark, tag),
        )?;
    }
    step("clearing sessions/.ending", clear_cut_off(&ending, b))?;
    if kept {
        step(
            "keeping the transcript in sessions/.ended",
            keep(&sessions, &ending, &home, b, now),
        )?;
    }
    // Serialize binding removal with login/prepare writing `<binding>/auth.json`.
    // Lock order is strictly `sessions/.ending` -> `.auth.lock`.
    let auth = step("locking the login", super::auth::lock(login))?;
    super::auth::discard_binding_staging(&auth, home.as_fd());
    step(
        "removing the binding's directory",
        remove(&sessions, key.as_str()),
    )?;
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::{PermissionsExt as _, symlink};

    const BUNDLE: &[u8] = include_bytes!("../../fixtures/codex-rollout.jsonl");

    /// Where the transcripts of ended tasks are, each in `<binding's key>.<when it ended>`.
    fn ended_dir(login: &Path) -> PathBuf {
        login.join("sessions").join(".ended")
    }

    fn binding() -> Binding {
        Binding::from_value(
            &json!({"seat":{"kind":"worker","role":"impl","repo":"demo","issue":12},"number":1}),
        )
        .unwrap()
    }

    /// `s` seconds after the day that these tests play in began.
    fn at(s: i64) -> DateTime<Utc> {
        let day = DateTime::parse_from_rfc3339("2026-12-23T00:00:00Z").unwrap();
        day.with_timezone(&Utc) + chrono::Duration::seconds(s)
    }

    #[test]
    fn full_round_trip_preserves_the_rollout_and_forget_removes_only_the_copy() {
        let root = tempfile::tempdir().unwrap();
        let login = root.path().join("logins/login");
        private_dir(&login).unwrap();
        let login = login.canonicalize().unwrap();
        let b = binding();
        let tag = import(&login, &b, BUNDLE, Level::Full, "gpt-5", "0.172.0", "gpt-5").unwrap();
        let dir = binding_dir(&login, &b);
        let out = root.path().join("export");
        let got = export(&login, &b, &tag.name, &out).unwrap();
        assert_eq!(got.sha256, sha256_hex(BUNDLE));
        assert_eq!(got.runtime_version, "0.172.0");
        assert_eq!(fs::read(&out).unwrap(), BUNDLE);
        assert_eq!(
            resume(&login, &b, &dir, &tag.name, "gpt-5").unwrap(),
            tag.id
        );
        let file = find(&dir, &tag.id).unwrap();
        assert!(export(&login, &b, &tag.id, &file).is_err());
        let alias = file
            .parent()
            .unwrap()
            .join("../27")
            .join(file.file_name().unwrap());
        assert!(export(&login, &b, &tag.id, &alias).is_err());
        assert_eq!(fs::read(file).unwrap(), BUNDLE);
        assert!(forget(&login, &b, true, at(0)).unwrap());
        prepare(&login, &b).unwrap();
        assert_eq!(
            export(&login, &b, &tag.id, &out).unwrap_err().code,
            Some("forgotten")
        );
        assert_eq!(
            resume(&login, &b, &dir, &tag.name, "gpt-5")
                .unwrap_err()
                .code,
            Some("forgotten")
        );
        assert_eq!(
            import(&login, &b, BUNDLE, Level::Full, "gpt-5", "0.172.0", "gpt-5").unwrap(),
            tag
        );
        assert_eq!(resume(&login, &b, &dir, &tag.id, "gpt-5").unwrap(), tag.id);
    }

    fn bundle(id: &str) -> String {
        std::str::from_utf8(BUNDLE)
            .unwrap()
            .replace("00000000-0000-4000-8000-000000000002", id)
    }

    /// hgl-ai#4125, on a played clock: read until its time is up, and gone after it.
    #[test]
    fn a_forgotten_transcript_is_kept_for_its_time_and_not_continued() {
        let root = tempfile::tempdir().unwrap();
        let login = root.path();
        let days = |n: u64| Duration::from_secs(n * 86_400);
        let kept = || {
            let dirs = fs::read_dir(ended_dir(login)).unwrap();
            let mut dirs: Vec<_> = dirs.map(|e| e.unwrap().path()).collect();
            dirs.sort();
            dirs
        };
        let names = |dir: &Path| {
            let files = fs::read_dir(dir).unwrap();
            let mut names: Vec<_> = files.map(|e| e.unwrap().file_name()).collect();
            names.sort();
            names
        };
        let load = |b: &Binding, id: &str| {
            import(login, b, bundle(id).as_bytes(), Level::Full, "m", "1", "m").unwrap()
        };
        let b = binding();
        let dir = binding_dir(login, &b);
        let secret = login.join("auth.json");
        let credentials = r#"{"tokens":{"access_token":"fixture"}}"#;
        fs::write(&secret, credentials).unwrap();
        load(&b, "one");
        let rollout_path = find(&dir, "one").unwrap();
        let day = rollout_path.parent().unwrap().to_path_buf();
        // Nothing else that a turn left is kept, nor what a link leads to.
        fs::write(day.join("auth.json"), "a copy").unwrap();
        // Nor what has a rollout's name alone.
        let named = |id: &str| format!("rollout-2026-11-27T17-00-36-{id}.jsonl");
        fs::create_dir(day.join(named("dir"))).unwrap();
        fs::write(
            day.join(named("copy")),
            r#"{"tokens":{"access_token":"x"}}"#,
        )
        .unwrap();
        fs::write(day.join(named("other")), bundle("another")).unwrap();
        symlink(&secret, day.join(named("link"))).unwrap();
        fs::hard_link(&secret, day.join(named("hard"))).unwrap();
        // Nor a second one of that name, under a day that is not its own.
        let wrong = dir.join("sessions/2026/11/28");
        fs::create_dir(&wrong).unwrap();
        let name = rollout_path.file_name().unwrap();
        fs::write(wrong.join(name), format!("{}{{}}\n", bundle("one"))).unwrap();
        symlink(login, dir.join("sessions/2027")).unwrap();
        fs::set_permissions(&rollout_path, fs::Permissions::from_mode(0o000)).unwrap();
        fs::set_permissions(&day, fs::Permissions::from_mode(0o500)).unwrap();
        assert!(forget(login, &b, true, at(0)).unwrap());
        assert!(!dir.exists());
        assert_eq!(fs::read_to_string(&secret).unwrap(), credentials);
        let first = kept();
        let name = first[0].file_name().unwrap().to_str().unwrap();
        assert_eq!(name, "worker.impl.demo.12.1.20261223T000000000Z");
        assert_eq!(names(&first[0]), [rollout_path.file_name().unwrap()]);
        let text = fs::read_to_string(first[0].join(rollout_path.file_name().unwrap())).unwrap();
        assert_eq!(text, bundle("one"));

        // The binding again, ended a day later: a transcript of its own.
        prepare(login, &b).unwrap();
        let again = resume(login, &b, &dir, "one", "m").unwrap_err();
        assert_eq!(again.code, Some("forgotten"));
        load(&b, "two");
        assert!(forget(login, &b, true, at(86_400)).unwrap());
        // One that no session ran in leaves none.
        prepare(login, &b).unwrap();
        assert!(forget(login, &b, true, at(86_401)).unwrap());
        assert_eq!(kept().len(), 2);

        let end = 14 * 86_400;
        expire(login, days(14), at(end - 1)).unwrap();
        assert_eq!(kept().len(), 2);
        expire(login, days(14), at(end)).unwrap();
        assert_eq!(kept().len(), 1);
        assert!(
            names(&kept()[0])[0]
                .to_str()
                .unwrap()
                .ends_with("-two.jsonl")
        );
        // A longer time holds for what is there already, and so does a shorter one.
        expire(login, days(30), at(end + 86_400)).unwrap();
        assert_eq!(kept().len(), 1);
        expire(login, days(14), at(end + 86_400)).unwrap();
        assert!(kept().is_empty());

        // With nothing to be kept, there is never a directory for it.
        load(&b, "three");
        assert!(forget(login, &b, false, at(0)).unwrap());
        assert!(!dir.exists() && kept().is_empty());
    }

    /// A `forget` that is cut off before its last step leaves nothing among the ended ones,
    /// and the next one keeps the rollout and drops what is none.
    #[test]
    fn a_cut_off_forget_leaves_nothing_unchecked_among_the_ended() {
        let root = tempfile::tempdir().unwrap();
        let login = root.path();
        let b = binding();
        import(
            login,
            &b,
            bundle("one").as_bytes(),
            Level::Full,
            "m",
            "1",
            "m",
        )
        .unwrap();
        let dir = binding_dir(login, &b);
        let file = find(&dir, "one").unwrap();
        let copy = file.with_file_name("rollout-2026-11-27T17-00-36-copy.jsonl");
        fs::write(copy, r#"{"tokens":{"access_token":"x"}}"#).unwrap();
        // A transcript of the same time stands in the way of the last step.
        let taken = ended_dir(login).join("worker.impl.demo.12.1.20261223T000000000Z");
        private_dir(&taken).unwrap();
        fs::write(taken.join("other"), "x").unwrap();
        assert!(forget(login, &b, true, at(0)).is_err());
        assert!(dir.exists());
        assert_eq!(ended_dir(login).read_dir().unwrap().count(), 1);
        let ending = login.join("sessions").join(ENDING);
        assert_eq!(ending.read_dir().unwrap().count(), 0);
        // As a process that stops half-way, for this binding and for another.
        let left = ["worker.impl.demo.12.1.x", "worker.impl.demo.12.10.x"].map(|n| ending.join(n));
        for left in &left {
            private_dir(left).unwrap();
            fs::write(left.join("unchecked"), "x").unwrap();
        }

        assert!(forget(login, &b, true, at(1)).unwrap());
        assert!(!dir.exists());
        assert!(!left[0].exists() && left[1].exists());
        let kept = ended_dir(login).join("worker.impl.demo.12.1.20261223T000001000Z");
        assert_eq!(kept.read_dir().unwrap().count(), 1);
        let text = fs::read_to_string(kept.join(file.file_name().unwrap())).unwrap();
        assert_eq!(text, bundle("one"));
    }

    /// hgl-ai#7496: a `forget` that fails after its note says where, and notes nothing twice.
    #[test]
    fn a_repeated_forget_notes_a_session_once() {
        let root = tempfile::tempdir().unwrap();
        let login = root.path();
        let b = binding();
        let text = bundle("one");
        let tag = import(login, &b, text.as_bytes(), Level::Full, "m", "1", "m").unwrap();
        let mark = forgotten_mark(login, &b);
        private_dir(mark.parent().unwrap()).unwrap();
        fs::write(&mark, format!("{}\nold", tag.name)).unwrap();
        // A directory that is not empty has the name of the transcript.
        let taken = ended_dir(login).join("worker.impl.demo.12.1.20261223T000000000Z");
        private_dir(&taken.join("other")).unwrap();
        for _ in 0..3 {
            let why = forget(login, &b, true, at(0)).unwrap_err().to_string();
            assert!(
                why.starts_with("keeping the transcript in sessions/.ended: "),
                "{why}"
            );
            assert!(!why.contains(login.to_str().unwrap()), "{why}");
        }
        let noted = format!("{}\nold\none\n", tag.name);
        assert_eq!(fs::read_to_string(&mark).unwrap(), noted);
        for session in [&tag.name, "old", "one"] {
            assert_eq!(forgotten(login, &b, session).unwrap(), Forgotten::Yes);
        }
        assert!(forget(login, &b, true, at(1)).unwrap());
        assert_eq!(fs::read_to_string(&mark).unwrap(), noted);
    }

    /// hgl-ai#7496: each step of a `forget` that fails has its name in the error.
    #[test]
    fn a_failed_forget_names_its_step() {
        let root = tempfile::tempdir().unwrap();
        let login = root.path();
        let b = binding();
        let text = bundle("one");
        import(login, &b, text.as_bytes(), Level::Full, "m", "1", "m").unwrap();
        let sessions = login.join("sessions");
        // What `import` made.
        fs::remove_dir(sessions.join(ENDING)).unwrap();
        let fails = |step: &str| {
            let why = forget(login, &b, true, at(0)).unwrap_err().to_string();
            assert!(why.starts_with(&format!("{step}: ")), "{step}: {why}");
            assert!(!why.contains(login.to_str().unwrap()), "{why}");
        };
        for (name, step) in [
            (".forgotten", "checking sessions/.forgotten"),
            (".ended", "checking sessions/.ended"),
            (ENDING, "locking sessions/.ending"),
        ] {
            fs::write(sessions.join(name), "x").unwrap();
            fails(step);
            fs::remove_file(sessions.join(name)).unwrap();
        }
        let staged = forgotten_mark(login, &b).with_file_name(import_tag_key(&b.key()));
        private_dir(&staged).unwrap();
        fails("recovering an interrupted import");
        fs::remove_dir(&staged).unwrap();
        let lock = login.join(".auth.lock");
        fs::remove_file(&lock).unwrap();
        fs::create_dir(&lock).unwrap();
        fails("locking the login");
        fs::remove_dir(&lock).unwrap();
        assert!(forget(login, &b, true, at(1)).unwrap());
    }

    /// hgl-ai#8182: an ended directory of another owner, which no test can make, holds up
    /// neither the expiry nor the removal of repeated copies.
    #[test]
    fn one_failure_holds_up_no_other_entry() {
        let mut seen = Vec::new();
        let done = each(vec![1, 2, 3], |n| {
            seen.push(n);
            if n == 1 {
                return Err(Errno::PERM.into());
            }
            Ok(())
        });
        assert_eq!(done.unwrap_err().kind(), io::ErrorKind::PermissionDenied);
        assert_eq!(seen, [1, 2, 3]);
    }

    /// hgl-ai#8182: a `forget` repeated after its copy was made keeps each transcript once,
    /// the newest, and touches no other one of the binding.
    #[test]
    fn a_repeated_forget_keeps_a_transcript_once() {
        let root = tempfile::tempdir().unwrap();
        let login = root.path();
        let b = binding();
        let text = bundle("one");
        import(login, &b, text.as_bytes(), Level::Full, "m", "1", "m").unwrap();
        let file = find(&binding_dir(login, &b), "one").unwrap();
        let name = file.file_name().unwrap();
        let ended = |s: &str| ended_dir(login).join(format!("worker.impl.demo.12.{s}"));
        // Another text under that name, and another binding's.
        let others = [
            ended("1.20261222T000000000Z"),
            ended("10.20261222T000000000Z"),
        ];
        for (other, text) in others.iter().zip(["other", text.as_str()]) {
            private_dir(other).unwrap();
            fs::write(other.join(name), text).unwrap();
        }
        let lock = login.join(".auth.lock");
        fs::remove_file(&lock).unwrap();
        fs::create_dir(&lock).unwrap();
        for s in [0, 1] {
            let why = forget(login, &b, true, at(s)).unwrap_err().to_string();
            assert!(why.starts_with("locking the login: "), "{why}");
            assert_eq!(ended_dir(login).read_dir().unwrap().count(), 3);
        }
        // What a turn left running wrote on.
        let more = format!("{text}{{}}\n");
        fs::write(&file, &more).unwrap();
        fs::remove_dir(&lock).unwrap();
        assert!(forget(login, &b, true, at(2)).unwrap());
        assert_eq!(ended_dir(login).read_dir().unwrap().count(), 3);
        let kept = ended("1.20261223T000002000Z").join(name);
        assert_eq!(fs::read_to_string(kept).unwrap(), more);
        assert!(others.iter().all(|other| other.join(name).exists()));
    }

    /// hgl-ai#7496: a new session has the name of the one forgotten before it, and is found
    /// by it. The old one stays forgotten, and the name too until the new one is there.
    #[test]
    fn a_session_after_a_forget_is_found_by_its_name() {
        let root = tempfile::tempdir().unwrap();
        let login = root.path().canonicalize().unwrap().join("logins/login");
        let login = login.as_path();
        let b = binding();
        let text = bundle("old");
        let old = import(login, &b, text.as_bytes(), Level::Full, "m", "1", "m").unwrap();
        assert!(forget(login, &b, false, at(0)).unwrap());
        let dir = prepare(login, &b).unwrap();
        let fresh = Tag {
            id: "fresh".into(),
            ..old.clone()
        };
        write_tag(&dir, &fresh).unwrap();
        let out = root.path().join("export");
        let codes = |session: &str| {
            [
                resume(login, &b, &dir, session, "m").unwrap_err().code,
                export(login, &b, session, &out).unwrap_err().code,
            ]
        };
        assert_eq!(codes(&fresh.name), [Some("forgotten"); 2]);
        let day = dir.join("sessions/2026/11/27");
        private_dir(&day).unwrap();
        let rollout = day.join("rollout-2026-11-27T17-00-36-fresh.jsonl");
        fs::write(rollout, bundle("fresh")).unwrap();
        for session in [&fresh.name, &fresh.id] {
            assert_eq!(resume(login, &b, &dir, session, "m").unwrap(), "fresh");
            assert_eq!(export(login, &b, session, &out).unwrap().tag, fresh);
        }
        assert_eq!(codes("old"), [Some("forgotten"); 2]);
        // Forgotten in its turn, also while its directory is still there.
        note_forgotten(&forgotten_mark(login, &b), &fresh).unwrap();
        assert_eq!(codes(&fresh.name), [Some("forgotten"); 2]);
    }

    /// A second `forget` of a binding waits for the first, which has a transcript half made,
    /// and then has nothing to do: it takes no file from what the first one published.
    #[test]
    fn a_second_forget_leaves_the_transcript_of_the_first() {
        let root = tempfile::tempdir().unwrap();
        let login = root.path();
        let b = binding();
        let dir = prepare(login, &b).unwrap();
        // The first one, by hand: it has the lock and its files.
        let sessions = open_dir(CWD, login.join("sessions")).unwrap();
        let ending = own_dir(&sessions, ENDING).unwrap();
        flock(&ending, FlockOperation::LockExclusive).unwrap();
        let making = login.join("sessions/.ending/worker.impl.demo.12.1.first");
        private_dir(&making).unwrap();
        fs::write(making.join("rollout"), "x").unwrap();
        let kept = ended_dir(login).join("worker.impl.demo.12.1.20261223T000000000Z");
        std::thread::scope(|s| {
            let second = s.spawn(|| forget(login, &b, true, at(1)));
            private_dir(&ended_dir(login)).unwrap();
            fs::rename(&making, &kept).unwrap();
            fs::remove_dir_all(&dir).unwrap();
            drop(ending);
            assert!(!second.join().unwrap().unwrap());
        });
        assert_eq!(fs::read_to_string(kept.join("rollout")).unwrap(), "x");
        assert_eq!(ended_dir(login).read_dir().unwrap().count(), 1);
    }

    /// Two at once: one does the work, and its transcript stays.
    #[test]
    fn of_two_forgets_at_once_one_keeps_the_transcript() {
        let root = tempfile::tempdir().unwrap();
        let login = root.path();
        let b = binding();
        import(
            login,
            &b,
            bundle("one").as_bytes(),
            Level::Full,
            "m",
            "1",
            "m",
        )
        .unwrap();
        let start = std::sync::Barrier::new(2);
        let done = std::thread::scope(|s| {
            let run = |time| {
                let (start, b) = (&start, &b);
                s.spawn(move || {
                    start.wait();
                    forget(login, b, true, at(time)).unwrap()
                })
            };
            [run(0), run(1)].map(|one| one.join().unwrap())
        });
        assert_eq!(done.iter().filter(|done| **done).count(), 1);
        let ended: Vec<_> = ended_dir(login).read_dir().unwrap().collect();
        assert_eq!(ended.len(), 1);
        let kept = ended[0].as_ref().unwrap().path();
        assert_eq!(kept.read_dir().unwrap().count(), 1);
    }

    /// What a turn left running still has the rollout open, and can put anything under any
    /// name in the binding. Neither reaches what is kept, nor stops the `forget`.
    #[test]
    fn a_writer_in_the_binding_reaches_no_kept_transcript() {
        let root = tempfile::tempdir().unwrap();
        let login = root.path();
        let b = binding();
        import(
            login,
            &b,
            bundle("one").as_bytes(),
            Level::Full,
            "m",
            "1",
            "m",
        )
        .unwrap();
        let dir = binding_dir(login, &b);
        let file = find(&dir, "one").unwrap();
        let name = file.file_name().unwrap();
        // The names that the adaptor uses, or used, taken by directories that are not empty.
        for taken in [".hgl-ended", ".ending", ".ended"] {
            let taken = dir.join(taken).join(name);
            fs::create_dir_all(&taken).unwrap();
            fs::write(taken.join("token"), "x").unwrap();
        }
        let mut writer = fs::OpenOptions::new().append(true).open(&file).unwrap();
        let written = DateTime::parse_from_rfc3339("2026-11-27T18:00:00Z").unwrap();
        writer.set_modified(written.into()).unwrap();
        assert!(forget(login, &b, true, at(0)).unwrap());
        assert!(!dir.exists());
        writer.write_all(b"a sign-in").unwrap();
        let kept = ended_dir(login).join("worker.impl.demo.12.1.20261223T000000000Z");
        assert_eq!(kept.read_dir().unwrap().count(), 1);
        let kept = kept.join(name);
        assert_eq!(fs::read_to_string(&kept).unwrap(), bundle("one"));
        let time = kept.metadata().unwrap().modified().unwrap();
        assert_eq!(DateTime::<Utc>::from(time), written);
    }

    /// Whatever permissions a turn took from the owner, with a transcript kept or not.
    #[test]
    fn permissions_that_a_turn_took_stop_no_forget() {
        for kept in [true, false] {
            for mode in [0o500, 0o300, 0o000] {
                for inner in ["", "sessions", "sessions/2026/11/27", "other"] {
                    let case = format!("{kept} {mode:o} {inner}");
                    let root = tempfile::tempdir().unwrap();
                    let login = root.path();
                    let b = binding();
                    let text = bundle("one");
                    import(login, &b, text.as_bytes(), Level::Full, "m", "1", "m").unwrap();
                    let dir = binding_dir(login, &b);
                    fs::create_dir(dir.join("other")).unwrap();
                    fs::write(dir.join("other/file"), "x").unwrap();
                    fs::set_permissions(dir.join(inner), fs::Permissions::from_mode(mode)).unwrap();
                    assert!(forget(login, &b, kept, at(0)).expect(&case), "{case}");
                    assert!(!dir.exists(), "{case}");
                    let marked = forgotten(login, &b, "one").unwrap();
                    assert_eq!(marked, Forgotten::Yes, "{case}");
                    let ended = ended_dir(login).read_dir().map_or(0, |d| d.count());
                    assert_eq!(ended, usize::from(kept), "{case}");
                }
            }
        }
    }

    /// The permissions come back to the entry itself, never to what a link leads to.
    #[test]
    fn restored_permissions_follow_no_link() {
        let root = tempfile::tempdir().unwrap();
        let secret = root.path().join("secret");
        fs::write(&secret, "x").unwrap();
        fs::set_permissions(&secret, fs::Permissions::from_mode(0o400)).unwrap();
        symlink(&secret, root.path().join("link")).unwrap();
        // macOS gives the link itself the mode; Linux has none for it.
        let at = open_dir(CWD, root.path()).unwrap();
        let _ = restore(&at, "link", Mode::RWXU);
        let mode = || secret.metadata().unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(), 0o400);
        restore(&at, "secret", Mode::RUSR | Mode::WUSR).unwrap();
        assert_eq!(mode(), 0o600);
    }

    #[test]
    fn expiry_deletes_nothing_through_a_link() {
        let root = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let old = "old.20261201T000000000Z";
        let sessions = root.path().join("sessions");
        for archive in [
            outside.path().join(old),
            outside.path().join(".ended").join(old),
        ] {
            private_dir(&archive).unwrap();
        }
        let untouched = || {
            assert!(expire(root.path(), Duration::ZERO, at(0)).is_err());
            assert!(outside.path().join(old).exists());
            assert!(outside.path().join(".ended").join(old).exists());
        };
        symlink(outside.path(), &sessions).unwrap();
        untouched();
        fs::remove_file(&sessions).unwrap();
        private_dir(&sessions).unwrap();
        symlink(outside.path(), sessions.join(".ended")).unwrap();
        untouched();
        // A link among the ended ones goes, and not what it leads to.
        fs::remove_file(sessions.join(".ended")).unwrap();
        private_dir(&sessions.join(".ended")).unwrap();
        symlink(outside.path(), sessions.join(".ended").join(old)).unwrap();
        expire(root.path(), Duration::ZERO, at(0)).unwrap();
        assert!(sessions.join(".ended").read_dir().unwrap().next().is_none());
        assert!(outside.path().join(old).exists());
    }

    #[test]
    fn full_import_and_resume_require_the_exact_rollout_id() {
        let root = tempfile::tempdir().unwrap();
        let login = root.path();
        let b = binding();
        let dir = binding_dir(login, &b);
        let load = |id: &str| import(login, &b, bundle(id).as_bytes(), Level::Full, "m", "1", "m");
        load("x-y").unwrap();
        assert!(find(&dir, "y").is_none());
        let tag = load("y").unwrap();
        assert_eq!(
            fs::read_to_string(find(&dir, "x-y").unwrap()).unwrap(),
            bundle("x-y")
        );
        assert_eq!(resume(login, &b, &dir, &tag.name, "m").unwrap(), "y");
        let path = find(&dir, "y").unwrap();
        fs::write(&path, bundle("other")).unwrap();
        assert!(resume(login, &b, &dir, &tag.name, "m").is_err());
        assert!(load("y").is_err());
        assert_eq!(fs::read_to_string(path).unwrap(), bundle("other"));
    }

    #[test]
    fn a_new_rollout_cannot_replace_an_alias_or_change_the_tag() {
        let root = tempfile::tempdir().unwrap();
        let login = root.path();
        let b = binding();
        let dir = binding_dir(login, &b);
        let load = |id: &str| import(login, &b, bundle(id).as_bytes(), Level::Full, "m", "1", "m");
        let tag = load("Y").unwrap();
        let original = find(&dir, "Y").unwrap();
        let alias = original.with_file_name(
            original
                .file_name()
                .unwrap()
                .to_str()
                .unwrap()
                .replace("-Y.jsonl", "-y.jsonl"),
        );
        // Case-insensitive filesystems already have the collision. Elsewhere
        // create an occupied name that the regular-file search also misses.
        if !alias.exists() {
            symlink(&original, &alias).unwrap();
        }
        assert!(find(&dir, "y").is_none());
        assert!(load("y").is_err());
        assert_eq!(fs::read_to_string(&original).unwrap(), bundle("Y"));
        assert_eq!(fs::read_to_string(&alias).unwrap(), bundle("Y"));
        assert_eq!(read_tag(&dir), Some(tag.clone()));
        assert_eq!(load("Y").unwrap(), tag);
    }

    #[test]
    fn contradictory_models_and_opaque_replay_fields_leave_no_binding() {
        let root = tempfile::tempdir().unwrap();
        let login = root.path();
        let b = binding();
        let text = std::str::from_utf8(BUNDLE).unwrap();
        let wrong = text.replace(r#""source":"exec""#, r#""model":"other""#);
        assert_eq!(
            import(login, &b, wrong.as_bytes(), Level::Full, "m", "1", "m")
                .unwrap_err()
                .code,
            Some("not-accepted")
        );
        for bad in [
            text.replace(r#""0.172.0""#, r#"{"state":true}"#),
            text.replace("0.172.0", "opaque"),
            text.replace(r#""2026-11-27T17:10:00.000Z""#, r#"{"state":true}"#),
            text.replace("2026-11-27T17:10:00.000Z", "invalid"),
        ] {
            assert_eq!(
                import(login, &b, bad.as_bytes(), Level::Replay, "m", "1", "n")
                    .unwrap_err()
                    .code,
                Some("bad-bundle")
            );
        }
        assert!(!binding_dir(login, &b).exists());
    }

    #[test]
    fn invalid_rollouts_leave_no_binding() {
        let root = tempfile::tempdir().unwrap();
        let login = root.path();
        let b = binding();
        let meta = std::str::from_utf8(BUNDLE).unwrap().lines().next().unwrap();
        for bad in [
            "{}".to_string(),
            format!("{meta}\n{meta}"),
            meta.replace("00000000-0000-4000-8000-000000000002", "../other"),
            format!("{meta}\nnull"),
        ] {
            assert_eq!(
                import(login, &b, bad.as_bytes(), Level::Full, "m", "1", "m")
                    .unwrap_err()
                    .code,
                Some("bad-bundle")
            );
        }
        assert_eq!(
            import(login, &b, meta.as_bytes(), Level::Replay, "m", "1", "n")
                .unwrap_err()
                .code,
            Some("bad-bundle")
        );
        assert!(!binding_dir(login, &b).exists());
    }

    #[test]
    fn a_binding_cannot_redirect_credentials_or_rollouts() {
        let root = tempfile::tempdir().unwrap();
        let login = root.path();
        let b = binding();
        let source = login.join("auth.json");
        fs::write(&source, r#"{"tokens":{"access_token":"fixture"}}"#).unwrap();
        let dir = prepare(login, &b).unwrap();
        let copy = dir.join("auth.json");
        let meta = fs::symlink_metadata(&copy).unwrap();
        assert!(meta.is_file());
        assert!(!meta.file_type().is_symlink());
        assert_eq!(meta.permissions().mode() & 0o777, 0o600);
        assert_ne!(meta.ino(), fs::symlink_metadata(&source).unwrap().ino());
        assert_eq!(fs::read(&copy).unwrap(), fs::read(&source).unwrap());

        // A legacy symlink to `<login>/auth.json` is replaced by a private copy.
        fs::remove_file(&copy).unwrap();
        symlink(&source, &copy).unwrap();
        prepare(login, &b).unwrap();
        let upgraded = fs::symlink_metadata(&copy).unwrap();
        assert!(upgraded.is_file());
        assert!(!upgraded.file_type().is_symlink());
        assert_eq!(upgraded.permissions().mode() & 0o777, 0o600);

        let other = login.join("sessions/other");
        private_dir(&other).unwrap();
        fs::remove_file(&copy).unwrap();
        symlink(other.join("auth.json"), &copy).unwrap();
        assert!(prepare(login, &b).is_err());
        fs::remove_file(&copy).unwrap();
        fs::create_dir(&copy).unwrap();
        assert!(prepare(login, &b).is_err());
        fs::remove_dir(&copy).unwrap();
        symlink(&other, dir.join("sessions")).unwrap();
        assert!(prepare(login, &b).is_err());
        assert!(import(login, &b, BUNDLE, Level::Full, "m", "1", "m").is_err());
        assert!(forget(login, &b, true, at(0)).unwrap());
        symlink(&other, &dir).unwrap();
        assert!(prepare(login, &b).is_err());
        assert!(forget(login, &b, true, at(0)).is_err());
        assert_eq!(other.read_dir().unwrap().count(), 0);
    }

    /// hgl-ai#6055: a start checks only `sessions` and its own binding directory, while
    /// `forget` checks `sessions/.forgotten` and `sessions/.ended` outside the sandbox,
    /// a failed `resume` refuses a substituted `.forgotten`, and `import` checks `sessions`
    /// before `.forgotten` and before mutating the binding.
    #[test]
    fn forget_checks_forgotten_and_ended_dirs_while_prepare_and_resume_leave_them_alone() {
        let root = tempfile::tempdir().unwrap();
        let login = root.path();
        let other = root.path().join("other");
        private_dir(&other).unwrap();
        let b = binding();
        let b2 = Binding::from_value(
            &json!({"seat":{"kind":"worker","role":"impl","repo":"demo","issue":12},"number":2}),
        )
        .unwrap();
        fs::write(other.join(b.key()), "missing\n").unwrap();
        let tag = import(login, &b, BUNDLE, Level::Full, "m", "1", "m").unwrap();
        let dir = binding_dir(login, &b);

        for name in [".forgotten", ".ended"] {
            let path = login.join("sessions").join(name);
            symlink(&other, &path).unwrap();
            assert_eq!(prepare(login, &b).unwrap(), dir);
            assert_eq!(resume(login, &b, &dir, &tag.name, "m").unwrap(), tag.id);
            let missed = resume(login, &b, &dir, "missing", "m").unwrap_err();
            if name == ".forgotten" {
                assert_eq!(missed.code, None, "must not follow substituted .forgotten");
                let imp = import(login, &b2, BUNDLE, Level::Full, "m", "1", "m").unwrap_err();
                assert_eq!(imp.code, None);
                assert!(!binding_dir(login, &b2).exists());
            } else {
                assert_eq!(missed.code, Some("no-session"));
            }
            assert!(forget(login, &b, true, at(0)).is_err(), "{name}");
            assert!(dir.exists(), "{name}");
            fs::remove_file(&path).unwrap();
        }
        assert_eq!(other.read_dir().unwrap().count(), 1);
        assert!(forget(login, &b, true, at(0)).unwrap());

        // A symlink at `sessions` is rejected before probing `sessions/.forgotten`.
        let redirected = tempfile::tempdir().unwrap();
        fs::write(other.join(".forgotten"), "not a dir").unwrap();
        symlink(&other, redirected.path().join("sessions")).unwrap();
        let err = import(redirected.path(), &b2, BUNDLE, Level::Full, "m", "1", "m").unwrap_err();
        assert_eq!(err.code, None);
        let why = err.error;
        assert!(why.starts_with("the binding's directory:"), "{why}");
    }

    /// hgl-ai#6066: `import` reads the forgotten mark only from a regular file, and refuses
    /// anything else before it changes the binding. A FIFO does not hold it up.
    #[test]
    fn import_refuses_a_substituted_forgotten_mark_and_keeps_the_other_records() {
        let root = tempfile::tempdir().unwrap();
        let login = root.path();
        let b = binding();
        let mark = forgotten_mark(login, &b);
        private_dir(mark.parent().unwrap()).unwrap();
        let load = || import(login, &b, BUNDLE, Level::Full, "m", "1", "m");
        let refused = |what: &str| {
            let err = load().unwrap_err();
            assert_eq!(err.code, None, "{what}");
            let why = err.error;
            assert!(why.starts_with("the forgotten mark:"), "{what}: {why}");
            assert!(!binding_dir(login, &b).exists(), "{what}");
        };

        let other = login.join("other");
        symlink(&other, &mark).unwrap();
        refused("a link to nothing");
        let name = b.session_name("m");
        fs::write(&other, format!("{name}\n")).unwrap();
        refused("a link to a file");
        assert!(mark.is_symlink());
        assert_eq!(fs::read_to_string(&other).unwrap(), format!("{name}\n"));
        fs::remove_file(&mark).unwrap();

        let fifo = CString::new(mark.to_str().unwrap()).unwrap();
        // SAFETY: `fifo` is a NUL-terminated path that outlives the call.
        assert_eq!(unsafe { libc::mkfifo(fifo.as_ptr(), 0o600) }, 0);
        refused("a FIFO");
        fs::remove_file(&mark).unwrap();

        fs::create_dir(&mark).unwrap();
        refused("a directory");
        fs::remove_dir(&mark).unwrap();

        // No mark: the import makes none.
        let tag = load().unwrap();
        assert!(!mark.exists());
        // A regular one loses the lines of the imported session alone.
        fs::write(&mark, format!("first\n{}\n{}\nlast\n", tag.name, tag.id)).unwrap();
        assert_eq!(load().unwrap(), tag);
        assert_eq!(fs::read_to_string(&mark).unwrap(), "first\nlast\n");
    }

    #[test]
    fn import_keeps_the_old_session_when_the_mark_cannot_be_cleared() {
        // SAFETY: geteuid takes no arguments and has no memory preconditions.
        if unsafe { libc::geteuid() } == 0 {
            return;
        }
        let root = tempfile::tempdir().unwrap();
        let login = root.path();
        let b = binding();
        let tag = import(login, &b, BUNDLE, Level::Full, "m", "1", "m").unwrap();
        let dir = binding_dir(login, &b);
        let rollout = find(&dir, &tag.id).unwrap();
        let mut old = BUNDLE.to_vec();
        old.push(b'\n');
        fs::write(&rollout, &old).unwrap();
        let mark = forgotten_mark(login, &b);
        let marks = mark.parent().unwrap();
        private_dir(marks).unwrap();
        let marked = format!("{}\n{}\n", tag.name, tag.id);
        fs::write(&mark, &marked).unwrap();
        fs::set_permissions(marks, fs::Permissions::from_mode(0o500)).unwrap();

        let result = import(login, &b, BUNDLE, Level::Full, "m", "2", "m");

        fs::set_permissions(marks, fs::Permissions::from_mode(0o700)).unwrap();
        assert!(result.unwrap_err().error.starts_with("the forgotten mark:"));
        assert_eq!(fs::read(&rollout).unwrap(), old);
        assert_eq!(read_tag(&dir), Some(tag));
        assert_eq!(fs::read_to_string(&mark).unwrap(), marked);
    }

    #[test]
    fn import_restores_the_mark_when_installation_fails() {
        let root = tempfile::tempdir().unwrap();
        let login = root.path();
        let b = binding();
        let tag = import(login, &b, BUNDLE, Level::Full, "m", "1", "m").unwrap();
        let dir = binding_dir(login, &b);
        fs::remove_file(dir.join(TAG)).unwrap();
        fs::create_dir(dir.join(TAG)).unwrap();
        let mark = forgotten_mark(login, &b);
        let marks = mark.parent().unwrap();
        private_dir(marks).unwrap();
        let marked = format!("{}\r\nother\n{}", tag.name, tag.id);
        fs::write(&mark, &marked).unwrap();

        let err = import(login, &b, BUNDLE, Level::Full, "m", "2", "m").unwrap_err();

        assert!(err.error.starts_with("writing the session's tag:"));
        assert_eq!(fs::read_to_string(&mark).unwrap(), marked);
        assert_eq!(fs::read_dir(marks).unwrap().count(), 1);
    }

    #[test]
    fn an_interrupted_import_stays_forgotten_until_a_retry_commits() {
        let root = tempfile::tempdir().unwrap();
        let account = root.path().canonicalize().unwrap().join("logins/login");
        let login = account.as_path();
        let b = binding();
        let tag = import(login, &b, BUNDLE, Level::Full, "m", "1", "m").unwrap();
        let dir = binding_dir(login, &b);
        let mark = forgotten_mark(login, &b);
        let pending = mark.with_file_name(pending_key(&b.key()));
        private_dir(mark.parent().unwrap()).unwrap();
        fs::write(&mark, format!("{}\n{}\nother", tag.name, tag.id)).unwrap();
        let incoming = Tag {
            id: "incoming".into(),
            ..tag.clone()
        };
        let staged = mark.with_file_name(import_tag_key(&b.key()));
        assert!(begin_mark_update(&mark, &pending, &staged, &dir, &incoming).unwrap());
        assert_eq!(
            check_staged_tag(&dir, &tag.id, Some(&tag))
                .unwrap_err()
                .code,
            Some("forgotten")
        );
        assert_eq!(
            fs::read_to_string(&mark).unwrap(),
            format!("{}\nother\n", tag.id)
        );

        let old_rollout = find(&dir, &tag.id).unwrap();
        let name = old_rollout.file_name().unwrap().to_str().unwrap();
        let rollout = old_rollout.with_file_name(name.replace(&tag.id, &incoming.id));
        fs::write(&rollout, bundle(&incoming.id)).unwrap();
        assert_eq!(read_tag(&dir), Some(tag.clone()));
        // Even if a matching tag is already present, the staged tag gates both aliases.
        write_tag(&dir, &incoming).unwrap();

        let out = root.path().join("export");
        for session in [&incoming.name, &incoming.id, &tag.id] {
            assert_eq!(
                resume(login, &b, &dir, session, "m").unwrap_err().code,
                Some("forgotten")
            );
            assert_eq!(
                export(login, &b, session, &out).unwrap_err().code,
                Some("forgotten")
            );
        }

        // A fresh run publishes its own tag through write_tag.
        let fresh = Tag {
            id: "fresh".into(),
            ..tag.clone()
        };
        let fresh_rollout = rollout.with_file_name(name.replace(&tag.id, &fresh.id));
        fs::write(fresh_rollout, bundle(&fresh.id)).unwrap();
        write_tag(&dir, &fresh).unwrap();
        assert_eq!(resume(login, &b, &dir, &fresh.id, "m").unwrap(), fresh.id);
        assert_eq!(export(login, &b, &fresh.id, &out).unwrap().tag, fresh);

        fs::remove_file(dir.join(IMPORT_TAG)).unwrap();
        assert_eq!(forgotten(login, &b, &tag.name).unwrap(), Forgotten::Yes);
        recover_import(&mark, &pending, &staged, &dir).unwrap();
        assert_eq!(
            fs::read_to_string(&mark).unwrap(),
            format!("{}\n{}\nother", tag.name, tag.id)
        );

        let imported = import(login, &b, BUNDLE, Level::Replay, "m", "2", "m").unwrap();
        assert!(!pending.exists());
        assert!(!staged.exists());
        assert_eq!(
            fs::read_to_string(&mark).unwrap(),
            format!("{}\nother\n", tag.id)
        );
        assert_eq!(
            resume(login, &b, &dir, &imported.id, "m").unwrap(),
            imported.id
        );
    }

    #[test]
    fn a_published_import_remains_available_after_its_tag_is_rewritten() {
        let root = tempfile::tempdir().unwrap();
        let account = root.path().canonicalize().unwrap().join("logins/login");
        let login = account.as_path();
        let b = binding();
        let mut tag = import(login, &b, BUNDLE, Level::Full, "m", "1", "m").unwrap();
        let dir = binding_dir(login, &b);
        let mark = forgotten_mark(login, &b);
        let pending = mark.with_file_name(pending_key(&b.key()));
        let staged = mark.with_file_name(import_tag_key(&b.key()));
        private_dir(mark.parent().unwrap()).unwrap();
        fs::write(&mark, format!("{}\n{}\n", tag.name, tag.id)).unwrap();
        assert!(begin_mark_update(&mark, &pending, &staged, &dir, &tag).unwrap());
        fs::rename(staged, dir.join(TAG)).unwrap();

        tag.runtime_version = Some("2".into());
        write_tag(&dir, &tag).unwrap();
        assert!(dir.join(IMPORT_TAG).exists());
        assert!(pending.exists());
        assert_eq!(resume(login, &b, &dir, &tag.id, "m").unwrap(), tag.id);
        let out = root.path().join("export");
        assert_eq!(export(login, &b, &tag.id, &out).unwrap().tag, tag);
    }

    /// Search-only (`0100`) `sessions` or `sessions/.forgotten` never turns a `forgotten`
    /// refusal into `no-session`: Linux traverses via `O_PATH`, and macOS surfaces the
    /// directory-read error rather than hiding the mark.
    #[test]
    fn search_only_forgotten_dirs_never_hide_a_forgotten_mark() {
        let root = tempfile::tempdir().unwrap();
        let login = root.path();
        let b = binding();
        let tag = import(login, &b, BUNDLE, Level::Full, "m", "1", "m").unwrap();
        assert!(forget(login, &b, true, at(0)).unwrap());
        let dir = binding_dir(login, &b);
        let out = root.path().join("export");

        for target in [login.join("sessions/.forgotten"), login.join("sessions")] {
            fs::set_permissions(&target, fs::Permissions::from_mode(0o100)).unwrap();
            let res = resume(login, &b, &dir, &tag.name, "m").unwrap_err();
            let exp = export(login, &b, &tag.name, &out).unwrap_err();
            fs::set_permissions(&target, fs::Permissions::from_mode(0o700)).unwrap();
            #[cfg(target_os = "linux")]
            {
                assert_eq!(res.code, Some("forgotten"), "{}", target.display());
                assert_eq!(exp.code, Some("forgotten"), "{}", target.display());
            }
            #[cfg(not(target_os = "linux"))]
            {
                assert_eq!(res.code, None, "{}", target.display());
                assert_eq!(exp.code, None, "{}", target.display());
            }
        }

        // An unreadable (`0000`) mark file is an ordinary access error in both `resume`
        // and `export`, never silently downgraded to `no-session`.
        let mark = forgotten_mark(login, &b);
        fs::set_permissions(&mark, fs::Permissions::from_mode(0o000)).unwrap();
        let res = resume(login, &b, &dir, &tag.name, "m").unwrap_err();
        let exp = export(login, &b, &tag.name, &out).unwrap_err();
        fs::set_permissions(&mark, fs::Permissions::from_mode(0o600)).unwrap();
        assert_eq!(res.code, None);
        assert_eq!(exp.code, None);
    }

    #[test]
    fn oversized_imported_tags_are_refused_without_changing_the_binding() {
        let root = tempfile::tempdir().unwrap();
        let login = root.path().join("logins/login");
        private_dir(&login).unwrap();
        let login = login.canonicalize().unwrap();
        let b = binding();
        let max = MAX_TAG as usize;
        let huge = "v".repeat(max);
        let escaped = "\"".repeat(max / 2);
        let load = |bytes: &[u8], level: Level, version: &str, model: &str| {
            import(&login, &b, bytes, level, "gpt-5", version, model)
        };

        // No prior binding: neither level creates the directory.
        for (level, model) in [(Level::Full, "gpt-5"), (Level::Replay, "gpt-5-mini")] {
            let err = load(BUNDLE, level, &huge, model).unwrap_err();
            assert_eq!(err.code, Some("not-accepted"));
        }
        assert!(!binding_dir(&login, &b).exists());

        // With an existing binding, oversized full and replay imports leave it intact.
        let prior_text = bundle("prior");
        let prior_bytes = prior_text.as_bytes();
        let prior = load(prior_bytes, Level::Full, "0.172.0", "gpt-5").unwrap();
        let dir = binding_dir(&login, &b);
        let tag_bytes = fs::read(dir.join(TAG)).unwrap();
        let prior_file = find(&dir, "prior").unwrap();
        let day = prior_file.parent().unwrap().to_path_buf();
        let out = root.path().join("export");

        let overhead = |id: &str, model: &str| {
            let tag = Tag {
                name: b.session_name(model),
                id: id.into(),
                model: model.into(),
                runtime_version: Some(String::new()),
            };
            serde_json::to_vec(&tag).unwrap().len()
        };
        let full_overhead = overhead("new", "gpt-5");
        let replay_id = uuid::Uuid::new_v4().to_string();
        let replay_overhead = overhead(&replay_id, "gpt-5-mini");
        let full_over = "v".repeat(max - full_overhead + 1);
        let replay_over = "v".repeat(max - replay_overhead + 1);

        let new_text = bundle("new");
        let new_bytes = new_text.as_bytes();
        let alt_text = format!("{prior_text}\n");
        let alt_bytes = alt_text.as_bytes();
        let cases: [(Level, &str, &[u8], &str); 5] = [
            (Level::Full, "gpt-5", new_bytes, &full_over),
            (Level::Full, "gpt-5", new_bytes, &escaped),
            (Level::Full, "gpt-5", alt_bytes, &huge),
            (Level::Replay, "gpt-5-mini", prior_bytes, &replay_over),
            (Level::Replay, "gpt-5-mini", prior_bytes, &escaped),
        ];
        for (level, model, bytes, version) in cases {
            let err = load(bytes, level, version, model).unwrap_err();
            assert_eq!(err.code, Some("not-accepted"));
            assert_eq!(read_tag(&dir), Some(prior.clone()));
            assert_eq!(fs::read(dir.join(TAG)).unwrap(), tag_bytes);
            assert_eq!(fs::read_to_string(&prior_file).unwrap(), prior_text);
            assert!(find(&dir, "new").is_none());
            assert_eq!(day.read_dir().unwrap().count(), 1);
            let id = resume(&login, &b, &dir, &prior.name, "gpt-5").unwrap();
            assert_eq!(id, "prior");
            let exported = export(&login, &b, &prior.name, &out).unwrap();
            assert_eq!(exported.tag, prior);
        }

        // Exact 256 KiB tags succeed and remain readable by read_tag for both levels.
        let full_exact = "v".repeat(max - full_overhead);
        let full = load(new_bytes, Level::Full, &full_exact, "gpt-5").unwrap();
        assert_eq!(fs::metadata(dir.join(TAG)).unwrap().len(), MAX_TAG);
        assert_eq!(read_tag(&dir), Some(full.clone()));
        let id = resume(&login, &b, &dir, &full.name, "gpt-5").unwrap();
        assert_eq!(id, "new");

        let mut small = full.clone();
        small.runtime_version = None;
        let malformed = serde_json::to_vec(&StoredTag {
            tag: small.clone(),
            import_token: Some("invalid".repeat(20)),
        })
        .unwrap();
        fs::write(dir.join(TAG), malformed).unwrap();
        assert_eq!(read_tag(&dir), Some(small));
        write_tag(&dir, &full).unwrap();
        assert_eq!(fs::metadata(dir.join(TAG)).unwrap().len(), MAX_TAG);
        assert_eq!(read_tag(&dir), Some(full.clone()));

        assert!(forget(&login, &b, false, at(0)).unwrap());
        assert_eq!(
            load(new_bytes, Level::Full, &full_exact, "gpt-5").unwrap(),
            full
        );
        assert_eq!(read_tag(&dir), Some(full.clone()));
        write_tag(&dir, &full).unwrap();
        assert_eq!(export(&login, &b, &full.id, &out).unwrap().tag, full);

        let replay_exact = "v".repeat(max - replay_overhead);
        let replayed = load(new_bytes, Level::Replay, &replay_exact, "gpt-5-mini").unwrap();
        assert_eq!(fs::metadata(dir.join(TAG)).unwrap().len(), MAX_TAG);
        assert_eq!(read_tag(&dir), Some(replayed.clone()));
        let id = resume(&login, &b, &dir, &replayed.name, "gpt-5-mini").unwrap();
        assert_eq!(id, replayed.id);
        assert!(forget(&login, &b, false, at(0)).unwrap());
        let reimported = load(new_bytes, Level::Replay, &replay_exact, "gpt-5-mini").unwrap();
        assert_eq!(read_tag(&dir), Some(reimported.clone()));
        assert_eq!(
            export(&login, &b, &reimported.id, &out).unwrap().tag,
            reimported
        );
    }
}
