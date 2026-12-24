//! A binding is one CODEX_HOME. Codex stores its rollout under sessions/YYYY/MM/DD.
//! Its auth.json links only to this login's file. A tag maps the model-level
//! session name to the current thread id, including after import.
//!
//! Of a forgotten binding the rollouts alone are kept for a time (hgl-ai#4125), apart from
//! the bindings, so that a person can read them and no run continues them.

use std::ffi::CString;
use std::fs;
use std::io;
use std::io::Write as _;
use std::os::fd::{AsFd, OwnedFd};
use std::os::unix::fs::{MetadataExt as _, OpenOptionsExt, symlink};
use std::path::{Path, PathBuf};
use std::time::Duration;

use chrono::{DateTime, NaiveDateTime, Utc};
use rustix::fs::{
    AtFlags, CWD, Dir, FileType, Mode, OFlags, fchmod, mkdirat, openat, renameat, statat, unlinkat,
};
use rustix::io::Errno;
use rustix::path::Arg;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use hgl_ai_kit::adaptor::binding::Binding;
use hgl_ai_kit::adaptor::login::{binding_dir, forgotten_mark, private_dir};
use hgl_ai_kit::adaptor::stamp::sha256_hex;

/// The adaptor's tag of the session a binding's directory keeps.
pub const TAG: &str = "hgl-session.json";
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

// Never let a substituted binding or sessions directory redirect an operation.
fn checked_dir(login: &Path, b: &Binding) -> io::Result<PathBuf> {
    let dir = binding_dir(login, b);
    for path in [
        login.join("sessions"),
        dir.clone(),
        login.join("sessions/.forgotten"),
        ended_dir(login),
    ] {
        match path.symlink_metadata() {
            Ok(m) if m.is_dir() => {}
            Ok(_) => return Err(io::Error::other("invalid session directory")),
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(e),
        }
    }
    Ok(dir)
}

pub fn prepare(login: &Path, b: &Binding) -> io::Result<PathBuf> {
    let dir = checked_dir(login, b)?;
    private_dir(&dir)?;
    if dir.join("sessions").is_symlink() || dir.join("captures").is_symlink() {
        return Err(io::Error::other("unexpected session link"));
    }
    let link = dir.join("auth.json");
    let source = login.join("auth.json");
    if source.symlink_metadata().is_ok_and(|m| !m.is_file()) {
        return Err(io::Error::other("invalid login file"));
    }
    if let Err(e) = symlink(&source, &link)
        && (e.kind() != io::ErrorKind::AlreadyExists || link.read_link()? != source)
    {
        return Err(io::Error::other("unexpected binding credentials"));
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

pub fn read_tag(dir: &Path) -> Option<Tag> {
    let bytes = super::auth::read(&dir.join(TAG)).ok()?;
    let tag: Tag = serde_json::from_slice(&bytes).ok()?;
    (id_ok(&tag.id) && !tag.name.contains(['\r', '\n'])).then_some(tag)
}

pub fn write_tag(dir: &Path, tag: &Tag) -> io::Result<()> {
    save(&dir.join(TAG), &serde_json::to_vec(tag)?)
}

fn forgotten(login: &Path, b: &Binding, session: &str) -> bool {
    fs::read_to_string(forgotten_mark(login, b)).is_ok_and(|t| t.lines().any(|l| l == session))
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

/// Read the complete session header or fail closed, even when the tail is readable.
pub(super) fn header(file: &mut fs::File, limit: u64) -> io::Result<Value> {
    use std::io::{BufRead as _, BufReader, Read as _};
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
        return Ok(tag.id);
    }
    if forgotten(login, b, session) {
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
    if forgotten(login, b, session)
        && read_tag(&dir).is_none_or(|t| t.name != session && t.id != session)
    {
        return Err(Refusal::new("forgotten", "the session was forgotten"));
    }
    let none = || Refusal::new("no-session", "no such session in this binding");
    let tag = read_tag(&dir)
        .filter(|t| t.name == b.session_name(&t.model) && (t.name == session || t.id == session))
        .ok_or_else(none)?;
    let file = find(&dir, &tag.id).ok_or_else(none)?;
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
    use std::io::Read as _;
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
    write_tag(&dir, &tag).map_err(|e| Refusal::io("writing the session's tag", e))?;
    // A new copy is not a forgotten one.
    let mark = forgotten_mark(login, b);
    if let Ok(text) = std::fs::read_to_string(&mark) {
        let kept: String = text
            .lines()
            .filter(|l| *l != tag.name && *l != tag.id)
            .map(|l| format!("{l}\n"))
            .collect();
        save(&mark, kept.as_bytes()).map_err(|e| Refusal::io("the forgotten mark", e))?;
    }
    Ok(tag)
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

/// Where the transcripts of ended tasks are, each in `<binding's key>.<when it ended>`.
fn ended_dir(login: &Path) -> PathBuf {
    login.join("sessions").join(".ended")
}

/// The end of a task in a directory's name, in UTC: `20261223T153856123Z`.
const ENDED: &str = "%Y%m%dT%H%M%S%3fZ";
/// Where `forget` gathers and checks the rollouts, in the binding's directory: one that is
/// cut off leaves nothing unchecked among the ended ones, and the next goes on with it.
const GATHERED: &str = ".hgl-ended";

/// Open a directory, and not through a link.
const DIR: OFlags = OFlags::RDONLY
    .union(OFlags::DIRECTORY)
    .union(OFlags::NOFOLLOW)
    .union(OFlags::CLOEXEC);

fn open_dir(at: impl AsFd, name: impl Arg) -> Result<OwnedFd, Errno> {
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

fn names(dir: &OwnedFd) -> io::Result<Vec<CString>> {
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

/// Whether the file `name` is the rollout of session `id`. Its owner can read it then.
fn genuine(at: &OwnedFd, name: &str, id: &str) -> io::Result<bool> {
    if !regular(at, name)? {
        return Ok(false);
    }
    let read = OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC;
    let owner = Mode::RUSR | Mode::WUSR;
    let file = match openat(at, name, read, Mode::empty()) {
        Err(Errno::ACCESS) => {
            restore(at, name, owner)?;
            openat(at, name, read, Mode::empty())?
        }
        file => file?,
    };
    let mut file = fs::File::from(file);
    let meta = file.metadata()?;
    if !meta.is_file() || meta.nlink() != 1 {
        return Ok(false);
    }
    fchmod(&file, owner)?;
    match header(&mut file, MAX_BUNDLE) {
        Ok(meta) => Ok(meta["id"] == id),
        // A failure of this host says nothing about the file.
        Err(e) if e.raw_os_error().is_some() => Err(e),
        Err(_) => Ok(false),
    }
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

/// Move the CLI's rollouts out of the binding's directory `home`, before that goes. A turn
/// can write there, so each directory is held open and never reached through a link. What
/// is no rollout could be the sign-in: all are checked in `home`, and only then moved, in
/// one step. The date in a rollout's name is its directory's, so no two have one name.
fn keep(sessions: &OwnedFd, home: &OwnedFd, b: &Binding, now: DateTime<Utc>) -> io::Result<()> {
    let gathered = match turns_dir(home, GATHERED)? {
        Some(dir) => dir,
        None => {
            remove(home, GATHERED)?;
            mkdirat(home, GATHERED, Mode::RWXU)?;
            open_dir(home, GATHERED)?
        }
    };
    if let Some(rollouts) = turns_dir(home, "sessions")? {
        each_day(&rollouts, "", &mut |day, date| {
            for name in names(day)? {
                let Ok(name) = name.to_str() else { continue };
                let dated = rollout(name)
                    .is_some_and(|(stamp, _)| stamp.format("%Y/%m/%d/").to_string() == date);
                if dated && regular(day, name)? {
                    // A rename keeps the time of the last write, by which `usage` finds
                    // the newest.
                    renameat(day, name, &gathered, name)?;
                }
            }
            Ok(())
        })?;
    }
    let mut any = false;
    for name in names(&gathered)? {
        let id = name.to_str().ok().and_then(|n| Some((n, rollout(n)?.1)));
        if let Some((name, id)) = id
            && genuine(&gathered, name, id)?
        {
            any = true;
        } else {
            remove(&gathered, name.as_c_str())?;
        }
    }
    if !any {
        return Ok(());
    }
    match mkdirat(sessions, ".ended", Mode::RWXU) {
        Ok(()) | Err(Errno::EXIST) => {}
        Err(e) => return Err(e.into()),
    }
    let ended = open_dir(sessions, ".ended")?;
    let name = format!("{}.{}", b.key(), now.format(ENDED));
    Ok(renameat(home, GATHERED, &ended, name)?)
}

/// Delete the transcripts of the tasks that ended `keep` or longer before `now`. One that
/// cannot be deleted holds up no other.
pub fn expire(login: &Path, keep: Duration, now: DateTime<Utc>) -> io::Result<()> {
    let sessions = open_dir(CWD, login).and_then(|login| open_dir(login, "sessions"));
    let ended = match sessions.and_then(|sessions| open_dir(sessions, ".ended")) {
        Err(Errno::NOENT) => return Ok(()),
        ended => ended?,
    };
    let mut failed = Ok(());
    for entry in names(&ended)? {
        let at = entry
            .to_str()
            .ok()
            .and_then(|n| NaiveDateTime::parse_from_str(n.rsplit('.').next()?, ENDED).ok());
        // An end in the future has no age.
        let age = at.and_then(|at| (now - at.and_utc()).to_std().ok());
        if age.is_some_and(|age| age >= keep)
            && let Err(e) = remove(&ended, entry.as_c_str())
        {
            failed = Err(e);
        }
    }
    failed
}

/// Remove `name` in the open directory `at`, and what is in it, never through a link and
/// whatever permissions a turn took from the owner.
fn remove(at: &OwnedFd, name: impl Arg + Copy) -> io::Result<()> {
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

/// Remove the binding's copy: its directory, and nothing of another binding. The names
/// it held are noted, so that a forgotten session is not continued. With `kept` its transcripts
/// stay until [`expire`] deletes them. `false`: there was nothing to forget.
pub fn forget(login: &Path, b: &Binding, kept: bool, now: DateTime<Utc>) -> io::Result<bool> {
    let dir = checked_dir(login, b)?;
    if std::fs::symlink_metadata(&dir).is_err() {
        return Ok(false);
    }
    let sessions = open_dir(open_dir(CWD, login)?, "sessions")?;
    let key = b.key();
    // Usable again, before the tag in it is read.
    let Some(home) = turns_dir(&sessions, key.as_str())? else {
        return Ok(false);
    };
    let tag = read_tag(&dir);
    let mark = forgotten_mark(login, b);
    if let Some(parent) = mark.parent() {
        private_dir(parent)?;
    }
    if let Some(tag) = &tag {
        let mut f = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(&mark)?;
        writeln!(f, "{}\n{}", tag.name, tag.id)?;
    }
    if kept {
        keep(&sessions, &home, b, now)?;
    }
    remove(&sessions, key.as_str())?;
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt as _;

    const BUNDLE: &[u8] = include_bytes!("../../fixtures/codex-rollout.jsonl");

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
        fs::write(&secret, "a sign-in").unwrap();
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
        assert_eq!(fs::read_to_string(&secret).unwrap(), "a sign-in");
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

        assert!(forget(login, &b, true, at(1)).unwrap());
        assert!(!dir.exists());
        let kept = ended_dir(login).join("worker.impl.demo.12.1.20261223T000001000Z");
        assert_eq!(kept.read_dir().unwrap().count(), 1);
        let text = fs::read_to_string(kept.join(file.file_name().unwrap())).unwrap();
        assert_eq!(text, bundle("one"));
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
                    assert!(forgotten(login, &b, "one"), "{case}");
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
        let dir = prepare(login, &b).unwrap();
        let link = dir.join("auth.json");
        assert_eq!(link.read_link().unwrap(), login.join("auth.json"));
        let other = login.join("sessions/other");
        private_dir(&other).unwrap();
        fs::remove_file(&link).unwrap();
        symlink(other.join("auth.json"), &link).unwrap();
        assert!(prepare(login, &b).is_err());
        fs::remove_file(link).unwrap();
        symlink(&other, dir.join("sessions")).unwrap();
        assert!(prepare(login, &b).is_err());
        assert!(import(login, &b, BUNDLE, Level::Full, "m", "1", "m").is_err());
        assert!(forget(login, &b, true, at(0)).unwrap());
        symlink(&other, &dir).unwrap();
        assert!(prepare(login, &b).is_err());
        assert!(forget(login, &b, true, at(0)).is_err());
        assert_eq!(other.read_dir().unwrap().count(), 0);
    }
}
