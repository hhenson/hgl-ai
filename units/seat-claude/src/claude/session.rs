//! The files that Claude Code keeps for a session, one binding's copy at a time.
//! Written new: v2 has no `where`, `forget`, `export` or `import`; its session was a
//! seat's `--resume` and `session_id` (`crates/seats/src/adapter.rs`).
//!
//! A binding's directory (`where`) is the CLI's configuration directory for that
//! binding's runs (`CLAUDE_CONFIG_DIR`). The CLI keeps a session there as
//! `projects/<the cwd, each character not a letter or a digit as ->/<id>.jsonl`. The
//! login's saved credentials are the login directory's: the binding's directory holds a
//! copy (`renewal`), so a binding signs in as its login and keeps no other binding's
//! session.
//! Beside the CLI's files the adaptor keeps the session's tag, `hgl-session.json`: its
//! name (`<model>-[<serves>]`), its id, its model and the CLI's version. That is the
//! session's, under the account's login; nothing of a seat.
//!
//! Of a forgotten binding the transcript alone is kept for a time (hgl-ai#3765), apart from
//! the bindings, so that a person can read it and no run continues it.
//!
//! What #2450's probes of the real CLI settle is open here: that `--resume` finds a session
//! moved into the project directory of the run's cwd. The stand-in of the integration tier
//! behaves as this module expects.

use std::io::{self, Write as _};
use std::os::fd::{AsFd, OwnedFd};
use std::path::{Path, PathBuf};
use std::time::Duration;

use chrono::{DateTime, NaiveDateTime, Utc};
use rustix::fs::{AtFlags, CWD, Mode, OFlags, linkat, mkdirat, openat, renameat, unlinkat};
use rustix::io::Errno;
use rustix::path::Arg;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::{auth, renewal};
use hgl_ai_kit::adaptor::binding::Binding;
use hgl_ai_kit::adaptor::login::{binding_dir, private_dir};
use hgl_ai_kit::adaptor::stamp::sha256_hex;

/// The adaptor's tag of the session a binding's directory keeps.
pub const TAG: &str = "hgl-session.json";
/// The most of a session tag read or written.
pub const MAX_TAG: u64 = 256 * 1024;
/// The most of a bundle read: a session file is text.
pub const MAX_BUNDLE: u64 = 256 << 20;
/// The project directory an import puts a session in, until a run moves it to its cwd's.
const IMPORTED: &str = "imported";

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
    !id.is_empty()
        && id.len() <= 128
        && id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
}

/// The project directory name of `cwd`, as the CLI writes it.
pub fn project_name(cwd: &Path) -> String {
    cwd.to_string_lossy()
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
        .collect()
}

/// The binding's directory, made ready for a run: private, and with a copy of
/// the login's saved credentials.
pub fn prepare(login: &Path, b: &Binding) -> std::io::Result<PathBuf> {
    prepare_by(login, b, || renewal::give(login))
}

/// [`prepare`], with `give` for the copy: who holds the login's lock cannot take it again.
fn prepare_by(
    login: &Path,
    b: &Binding,
    give: impl FnOnce() -> std::io::Result<()>,
) -> std::io::Result<PathBuf> {
    let dir = binding_dir(login, b);
    private_dir(&dir)?;
    if std::fs::symlink_metadata(dir.join(auth::FILE)).is_err() {
        give()?;
    }
    Ok(dir)
}

/// Open a regular file as `options` say, without following a link in its place or
/// blocking on a FIFO.
pub(super) fn open_regular(
    path: &Path,
    options: &mut std::fs::OpenOptions,
) -> std::io::Result<std::fs::File> {
    use std::os::unix::fs::OpenOptionsExt as _;

    let file = options
        .custom_flags(libc::O_NONBLOCK | libc::O_NOFOLLOW)
        .open(path)?;
    if !file.metadata()?.is_file() {
        return Err(std::io::Error::other("expected a regular file"));
    }
    Ok(file)
}

/// Read a regular file ([`open_regular`]), bounded to at most `limit` bytes.
pub(crate) fn read_regular(path: &Path, limit: u64) -> std::io::Result<Vec<u8>> {
    use std::io::Read as _;

    let file = open_regular(path, std::fs::OpenOptions::new().read(true))?;
    if file.metadata()?.len() > limit {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!("over {limit} bytes"),
        ));
    }
    let mut buf = Vec::new();
    file.take(limit + 1).read_to_end(&mut buf)?;
    if buf.len() as u64 > limit {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!("over {limit} bytes"),
        ));
    }
    Ok(buf)
}

fn save(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let tmp = path.with_file_name(format!(".hgl-tmp-{}", uuid::Uuid::new_v4()));
    save_at(CWD, path, &tmp, bytes)
}

fn save_at(dir: impl AsFd, name: &Path, tmp: &Path, bytes: &[u8]) -> io::Result<()> {
    let flags = OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC;
    let mut file = std::fs::File::from(openat(&dir, tmp, flags, Mode::RUSR | Mode::WUSR)?);
    let written = file.write_all(bytes);
    drop(file);
    let saved = written.and_then(|()| renameat(&dir, tmp, &dir, name).map_err(io::Error::from));
    if saved.is_err() {
        let _ = unlinkat(&dir, tmp, AtFlags::empty());
    }
    saved
}

fn encode_tag(tag: &Tag) -> std::io::Result<Vec<u8>> {
    let bytes = serde_json::to_vec(tag)?;
    if bytes.len() as u64 > MAX_TAG {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "session tag is too large",
        ));
    }
    Ok(bytes)
}

pub fn read_tag(dir: &Path) -> Option<Tag> {
    let bytes = read_regular(&dir.join(TAG), MAX_TAG).ok()?;
    let tag: Tag = serde_json::from_slice(&bytes).ok()?;
    (id_ok(&tag.id) && !tag.name.contains(['\r', '\n'])).then_some(tag)
}

pub fn write_tag(dir: &Path, tag: &Tag) -> std::io::Result<()> {
    let bytes = encode_tag(tag)?;
    save(&dir.join(TAG), &bytes)
}

/// The binding's current session, where `session` is its name or id. It comes before the
/// forgotten list: a new session has the name of the one forgotten before it (#3020).
fn current(dir: &Path, session: &str) -> Option<Tag> {
    read_tag(dir).filter(|t| t.name == session || t.id == session)
}

#[cfg(target_os = "linux")]
const DIRECTORY: OFlags = OFlags::DIRECTORY.union(OFlags::CLOEXEC).union(OFlags::PATH);
#[cfg(not(target_os = "linux"))]
const DIRECTORY: OFlags = OFlags::DIRECTORY.union(OFlags::CLOEXEC);

fn open_mark_parent(at: impl AsFd, name: impl Arg + Copy, create: bool) -> io::Result<OwnedFd> {
    let flags = DIRECTORY | OFlags::NOFOLLOW;
    match openat(&at, name, flags, Mode::empty()) {
        Err(Errno::NOENT) if create => {
            match mkdirat(&at, name, Mode::RWXU) {
                Ok(()) | Err(Errno::EXIST) => {}
                Err(e) => return Err(e.into()),
            }
            openat(&at, name, flags, Mode::empty()).map_err(Into::into)
        }
        result => result.map_err(Into::into),
    }
}

fn open_mark_dir(login: &Path, create: bool) -> io::Result<OwnedFd> {
    let login = open_mark_parent(CWD, login, false)?;
    let sessions = open_mark_parent(&login, "sessions", create)?;
    open_mark_parent(&sessions, ".forgotten", create)
}

fn open_mark(dir: &OwnedFd, key: &str, access: OFlags) -> io::Result<std::fs::File> {
    let flags = access | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC;
    let file = std::fs::File::from(openat(dir, key, flags, Mode::RUSR | Mode::WUSR)?);
    if !file.metadata()?.is_file() {
        return Err(io::Error::other("invalid forgotten mark"));
    }
    Ok(file)
}

/// Whether `session` (a name or an id) was forgotten under this binding. A mark that is no
/// regular file is an error. One that may not be read says nothing: a run's sandbox can
/// deny it.
fn forgotten(login: &Path, b: &Binding, session: &str) -> Result<bool, Refusal> {
    let text = open_mark_dir(login, false)
        .and_then(|dir| open_mark(&dir, &b.key(), OFlags::RDONLY))
        .and_then(io::read_to_string);
    match text {
        Ok(text) => Ok(text.lines().any(|l| l == session)),
        Err(e)
            if matches!(
                e.kind(),
                std::io::ErrorKind::NotFound | std::io::ErrorKind::PermissionDenied
            ) =>
        {
            Ok(false)
        }
        Err(e) => Err(Refusal::io("the forgotten mark", e)),
    }
}

/// The session file of `id` in the binding's directory, in any project directory; an
/// id that is not one ([`id_ok`]) names none.
pub fn find(dir: &Path, id: &str) -> Option<PathBuf> {
    copies(dir, id).into_iter().next()
}

/// Every copy of `id`'s session file in the binding's project directories, in order.
fn copies(dir: &Path, id: &str) -> Vec<PathBuf> {
    if !id_ok(id) {
        return Vec::new();
    }
    let file = format!("{id}.jsonl");
    let Ok(entries) = std::fs::read_dir(dir.join("projects")) else {
        return Vec::new();
    };
    let mut found: Vec<PathBuf> = entries
        .flatten()
        .map(|e| e.path().join(&file))
        .filter(|p| p.is_file())
        .collect();
    found.sort();
    found
}

/// The id to continue for `resume`, a session's name or id; the session file is moved
/// into the project directory of `cwd`, where the CLI looks for it.
pub fn resume(
    login: &Path,
    b: &Binding,
    dir: &Path,
    resume: &str,
    cwd: &Path,
) -> Result<String, Refusal> {
    let tag = current(dir, resume);
    if tag.is_none() && forgotten(login, b, resume)? {
        return Err(Refusal::new("forgotten", "the session was forgotten"));
    }
    let id = tag.map_or_else(|| resume.to_string(), |t| t.id);
    if !id_ok(&id) {
        return Err(Refusal::new("no-session", "not a session's name or id"));
    }
    if let Some(found) = find(dir, &id) {
        let want = dir.join("projects").join(project_name(cwd));
        let to = want.join(format!("{id}.jsonl"));
        if found != to {
            private_dir(&want).map_err(|e| Refusal::io("the session's project", e))?;
            std::fs::rename(&found, &to).map_err(|e| Refusal::io("moving the session", e))?;
        }
    }
    Ok(id)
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
    let dir = binding_dir(login, b);
    let none = || Refusal::new("no-session", "no such session in this binding");
    let tag = match current(&dir, session) {
        Some(tag) => tag,
        None if forgotten(login, b, session)? => {
            return Err(Refusal::new("forgotten", "the session was forgotten"));
        }
        None => return Err(none()),
    };
    let file = find(&dir, &tag.id).ok_or_else(none)?;
    let bytes = read_bounded(&file).map_err(|e| Refusal::io("reading the session", e))?;
    let mut f =
        std::fs::File::create(out).map_err(|e| Refusal::io(&out.display().to_string(), e))?;
    f.write_all(&bytes)
        .map_err(|e| Refusal::io(&out.display().to_string(), e))?;
    let runtime_version = tag
        .runtime_version
        .clone()
        .filter(|s| !s.trim().is_empty())
        .or_else(|| version_of(&bytes))
        .unwrap_or_else(|| "unknown".into());
    Ok(Exported {
        runtime_version,
        bytes: bytes.len() as u64,
        sha256: sha256_hex(&bytes),
        tag,
    })
}

fn read_bounded(p: &Path) -> Result<Vec<u8>, String> {
    read_regular(p, MAX_BUNDLE).map_err(|e| format!("{}: {e}", p.display()))
}

/// The CLI's version that a session file names (`version` of its entries).
fn version_of(bytes: &[u8]) -> Option<String> {
    String::from_utf8_lossy(bytes)
        .lines()
        .filter_map(|l| serde_json::from_str::<Value>(l).ok())
        .find_map(|v| {
            v["version"]
                .as_str()
                .filter(|s| !s.trim().is_empty())
                .map(str::to_string)
        })
}

/// The entries of a bundle and its session id; `bad-bundle` where it is not one.
fn entries(bytes: &[u8]) -> Result<(Vec<Value>, String), Refusal> {
    let bad = |why: &str| Refusal::new("bad-bundle", why.to_string());
    let text = std::str::from_utf8(bytes).map_err(|_| bad("the bundle is not UTF-8"))?;
    let mut out = Vec::new();
    let mut id: Option<String> = None;
    for line in text.lines().filter(|l| !l.trim().is_empty()) {
        let v: Value =
            serde_json::from_str(line).map_err(|_| bad("a line of the bundle is not JSON"))?;
        if let Some(s) = v["sessionId"].as_str() {
            match &id {
                None => id = Some(s.to_string()),
                Some(first) if first != s => return Err(bad("the bundle holds two sessions")),
                Some(_) => {}
            }
        }
        out.push(v);
    }
    let id = id.ok_or_else(|| bad("the bundle names no session"))?;
    // The id names a file: an empty one or a path in it is refused.
    if !id_ok(&id) {
        return Err(bad("the bundle's session id is not an id"));
    }
    Ok((out, id))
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
    if level == Level::Full && model != tags_model {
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
            let text = replay(&lines, &new, model);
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
    let encoded_tag = encode_tag(&tag).map_err(|e| Refusal::new("not-accepted", e.to_string()))?;
    // Held to the end, as the `forget` command does: no other command writes the mark between
    // its clearing and its putting back.
    let held = renewal::Held::lock(login).map_err(|e| Refusal::io("the login's lock", e))?;
    // A new copy is not a forgotten one. This comes first: a mark that cannot be cleared
    // refuses the import with no session changed.
    let key = b.key();
    let saved = match open_mark_dir(login, false) {
        Ok(dir) => clear_mark(&dir, &key, &tag).map(|old| old.map(|old| (dir, old))),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    }
    .map_err(|e| Refusal::io("the forgotten mark", e))?;
    let done = install(login, &held, b, &tag, &text, &encoded_tag);
    if let Some((dir, old)) = saved {
        if done.is_ok() {
            let _ = unlinkat(&dir, old.as_str(), AtFlags::empty());
        } else {
            renameat(&dir, old.as_str(), &dir, key.as_str())
                .map_err(|e| Refusal::io("putting the forgotten mark back", e))?;
        }
    }
    done.map(|()| tag)
}

/// Take the lines of `tag`'s session out of the forgotten mark. The result is the mark as
/// it was, under another name beside it, so that putting it back needs no space on the
/// disk. `None`: the mark has no such line and is as it was.
fn clear_mark(dir: &OwnedFd, key: &str, tag: &Tag) -> io::Result<Option<String>> {
    let file = match open_mark(dir, key, OFlags::RDONLY) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        file => file?,
    };
    let text = io::read_to_string(file)?;
    let of_tag = |l: &str| l == tag.name || l == tag.id;
    if !text.lines().any(of_tag) {
        return Ok(None);
    }
    let kept: String = text
        .lines()
        .filter(|l| !of_tag(l))
        .map(|l| format!("{l}\n"))
        .collect();
    let old = format!(".hgl-tmp-{}", uuid::Uuid::new_v4());
    linkat(dir, key, dir, old.as_str(), AtFlags::empty())?;
    let tmp = format!(".hgl-tmp-{}", uuid::Uuid::new_v4());
    if let Err(e) = save_at(dir, Path::new(key), Path::new(&tmp), kept.as_bytes()) {
        let _ = unlinkat(dir, old.as_str(), AtFlags::empty());
        return Err(e);
    }
    Ok(Some(old))
}

/// Write an imported session and its tag into the binding's directory, under the login's
/// lock.
fn install(
    login: &Path,
    held: &renewal::Held,
    b: &Binding,
    tag: &Tag,
    text: &str,
    encoded_tag: &[u8],
) -> Result<(), Refusal> {
    let dir = prepare_by(login, b, || held.give().map(drop))
        .map_err(|e| Refusal::io("the binding's directory", e))?;
    // One copy of a session in a binding: an older one, in any project, is replaced.
    for old in copies(&dir, &tag.id) {
        std::fs::remove_file(&old).map_err(|e| Refusal::io("the older copy", e))?;
    }
    let project = dir.join("projects").join(IMPORTED);
    private_dir(&project).map_err(|e| Refusal::io("the session's project", e))?;
    save(&project.join(format!("{}.jsonl", tag.id)), text.as_bytes())
        .map_err(|e| Refusal::io("writing the session", e))?;
    save(&dir.join(TAG), encoded_tag).map_err(|e| Refusal::io("writing the session's tag", e))
}

/// A new session whose history is the text of the first: each user and assistant entry
/// with its text blocks alone, under the new id and model. Thinking (signed for the first
/// model), tool calls and their results, and every other entry are left out.
pub fn replay(lines: &[Value], id: &str, model: &str) -> String {
    let mut out = String::new();
    let mut parent: Option<String> = None;
    for v in lines {
        let kind = v["type"].as_str();
        if !matches!(kind, Some("user" | "assistant")) {
            continue;
        }
        let role = v
            .pointer("/message/role")
            .and_then(Value::as_str)
            .unwrap_or(kind.unwrap_or("user"));
        let content = &v["message"]["content"];
        let text: Vec<Value> = match content {
            Value::String(s) if !s.trim().is_empty() => vec![json!({"type": "text", "text": s})],
            Value::Array(blocks) => blocks
                .iter()
                .filter(|b| {
                    b["type"] == "text" && b["text"].as_str().is_some_and(|t| !t.trim().is_empty())
                })
                .map(|b| json!({"type": "text", "text": b["text"]}))
                .collect(),
            _ => Vec::new(),
        };
        if text.is_empty() {
            continue;
        }
        let uuid = v["uuid"]
            .as_str()
            .map_or_else(|| uuid::Uuid::new_v4().to_string(), str::to_string);
        let mut message = json!({ "role": role, "content": text });
        if role == "assistant" {
            message["model"] = model.into();
        }
        let mut entry = json!({
            "type": kind,
            "uuid": uuid,
            "parentUuid": parent,
            "sessionId": id,
            "message": message,
        });
        for k in ["timestamp", "cwd", "version", "userType", "isSidechain"] {
            if let Some(x) = v.get(k) {
                entry[k] = x.clone();
            }
        }
        parent = Some(uuid);
        out.push_str(&entry.to_string());
        out.push('\n');
    }
    out
}

/// Where the transcripts of ended tasks are, each in `<binding's key>.<when it ended>`.
fn ended_dir(login: &Path) -> PathBuf {
    login.join("sessions").join(".ended")
}

/// The end of a task in a directory's name, in UTC: `20261223T153856123Z`.
const ENDED: &str = "%Y%m%dT%H%M%S%3fZ";

/// Move the CLI's transcripts out of the binding's directory `dir`, before that goes. A
/// link that a worker left among them could lead a reader to a file it must not see.
fn keep(login: &Path, b: &Binding, dir: &Path, now: DateTime<Utc>) -> std::io::Result<()> {
    let projects = dir.join("projects");
    if !std::fs::symlink_metadata(&projects).is_ok_and(|m| m.is_dir()) {
        return Ok(());
    }
    only_files(&projects)?;
    let to = ended_dir(login).join(format!("{}.{}", b.key(), now.format(ENDED)));
    private_dir(&to)?;
    std::fs::rename(projects, to.join("projects"))
}

/// Remove what is neither a file nor a directory.
fn only_files(dir: &Path) -> std::io::Result<()> {
    for entry in std::fs::read_dir(dir)? {
        let entry = entry?;
        let kind = entry.file_type()?;
        if kind.is_dir() {
            only_files(&entry.path())?;
        } else if !kind.is_file() {
            std::fs::remove_file(entry.path())?;
        }
    }
    Ok(())
}

/// Delete the transcripts of the tasks that ended `keep` or longer before `now`. One that
/// cannot be deleted holds up no other.
pub fn expire(login: &Path, keep: Duration, now: DateTime<Utc>) -> std::io::Result<()> {
    let entries = match std::fs::read_dir(ended_dir(login)) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        entries => entries?,
    };
    let mut failed = Ok(());
    for entry in entries {
        let entry = entry?;
        let name = entry.file_name();
        let ended = name
            .to_str()
            .and_then(|n| NaiveDateTime::parse_from_str(n.rsplit('.').next()?, ENDED).ok());
        // An end in the future has no age.
        let age = ended.and_then(|e| (now - e.and_utc()).to_std().ok());
        if age.is_some_and(|age| age >= keep)
            && let Err(e) = renewal::remove(&entry.path())
        {
            failed = Err(e);
        }
    }
    failed
}

/// Remove the binding's copy: its directory, and nothing of another binding. The names
/// it held are noted, so that a forgotten session is not continued, and its transcripts
/// are kept until [`expire`] deletes them. `false`: there was nothing to forget. The caller
/// holds the login's lock ([`renewal::settle`]), as an [`import`] does.
pub fn forget(login: &Path, b: &Binding, now: DateTime<Utc>) -> std::io::Result<bool> {
    // Which step failed, and why: no error of these names a path.
    let failed =
        |what: &'static str| move |e: io::Error| io::Error::new(e.kind(), format!("{what}: {e}"));
    let marks = match open_mark_dir(login, false) {
        Ok(dir) => Some(dir),
        Err(e) if e.kind() == io::ErrorKind::NotFound => None,
        Err(e) => return Err(failed("the forgotten mark")(e)),
    };
    let dir = binding_dir(login, b);
    if std::fs::symlink_metadata(&dir).is_err() {
        return Ok(false);
    }
    let tag = read_tag(&dir);
    let marks = match marks {
        Some(dir) => dir,
        None => open_mark_dir(login, true).map_err(failed("the forgotten mark"))?,
    };
    if let Some(tag) = &tag {
        add_mark(&marks, &b.key(), tag).map_err(failed("the forgotten mark"))?;
    }
    keep(login, b, &dir, now).map_err(failed("keeping the transcripts"))?;
    std::fs::remove_dir_all(&dir).map_err(failed("removing the binding's directory"))?;
    Ok(true)
}

/// Add the lines of `tag`'s session that the forgotten mark does not have, in one step. A
/// [`forget`] that failed after it is tried again and again, and adds nothing more.
fn add_mark(dir: &OwnedFd, key: &str, tag: &Tag) -> io::Result<()> {
    let mut text = match open_mark(dir, key, OFlags::RDONLY) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => String::new(),
        file => io::read_to_string(file?)?,
    };
    let before = text.len();
    for line in [&tag.name, &tag.id] {
        if !text.lines().any(|l| l == line) {
            if !text.is_empty() && !text.ends_with('\n') {
                text.push('\n');
            }
            text.push_str(line);
            text.push('\n');
        }
    }
    if text.len() == before {
        return Ok(());
    }
    let tmp = format!(".hgl-tmp-{}", uuid::Uuid::new_v4());
    save_at(dir, Path::new(key), Path::new(&tmp), text.as_bytes())
}

#[cfg(test)]
mod tests {
    use super::*;
    use hgl_ai_kit::adaptor::binding::session_name;
    use hgl_ai_kit::adaptor::login::forgotten_mark;

    fn binding(n: u64) -> Binding {
        Binding::from_value(&json!({
            "seat": {"kind": "worker", "role": "impl", "repo": "demo", "issue": 12},
            "number": n
        }))
        .unwrap()
    }

    /// `s` seconds after the day that these tests play in began.
    fn at(s: i64) -> DateTime<Utc> {
        let day = DateTime::parse_from_rfc3339("2026-12-23T00:00:00Z").unwrap();
        day.with_timezone(&Utc) + chrono::Duration::seconds(s)
    }

    fn session(dir: &Path, cwd: &str, id: &str, model: &str) {
        let p = dir.join("projects").join(project_name(Path::new(cwd)));
        std::fs::create_dir_all(&p).unwrap();
        let lines = [
            json!({"type": "user", "uuid": "u1", "parentUuid": null, "sessionId": id, "version": "2.1.0",
                   "message": {"role": "user", "content": "do the task"}}),
            json!({"type": "assistant", "uuid": "a1", "parentUuid": "u1", "sessionId": id,
                   "message": {"role": "assistant", "model": model, "content": [
                       {"type": "thinking", "thinking": "secret plan", "signature": "sig"},
                       {"type": "tool_use", "id": "t1", "name": "Bash", "input": {"command": "ls"}},
                       {"type": "text", "text": "done it"}]}}),
            json!({"type": "user", "uuid": "u2", "parentUuid": "a1", "sessionId": id,
                   "message": {"role": "user", "content": [{"type": "tool_result", "tool_use_id": "t1", "content": "x"}]}}),
            json!({"type": "summary", "summary": "s", "leafUuid": "a1"}),
        ];
        let text: String = lines.iter().map(|l| format!("{l}\n")).collect();
        std::fs::write(p.join(format!("{id}.jsonl")), text).unwrap();
        write_tag(
            dir,
            &Tag {
                name: session_name(model, "impl-demo#12"),
                id: id.into(),
                model: model.into(),
                runtime_version: None,
            },
        )
        .unwrap();
    }

    #[test]
    fn the_project_name_is_the_clis() {
        assert_eq!(project_name(Path::new("/w/r-1/src")), "-w-r-1-src");
        assert_eq!(project_name(Path::new("/a.b/c_d")), "-a-b-c-d");
    }

    /// Two bindings of one worker under one login: two directories, each its own copy;
    /// forgetting one leaves the other, and the forgotten one cannot be continued.
    #[test]
    fn two_bindings_keep_two_copies_and_forget_one() {
        let d = tempfile::tempdir().unwrap();
        let login = d.path();
        let (one, two) = (binding(1), binding(2));
        let a = prepare(login, &one).unwrap();
        let b = prepare(login, &two).unwrap();
        assert_ne!(a, b);
        session(&a, "/w/src", "id-1", "claude-opus-5-5");
        session(&b, "/w/src", "id-2", "claude-opus-5-5");
        assert!(find(&a, "id-2").is_none() && find(&b, "id-1").is_none());
        assert!(forget(login, &one, at(0)).unwrap());
        assert!(!a.exists() && find(&b, "id-2").is_some());
        assert!(
            !forget(login, &one, at(1)).unwrap(),
            "forgetting what is gone is done"
        );
        let out = d.path().join("bundle");
        let name = session_name("claude-opus-5-5", "impl-demo#12");
        assert_eq!(
            export(login, &one, &name, &out).unwrap_err().code,
            Some("forgotten")
        );
        let dir = prepare(login, &one).unwrap();
        assert_eq!(
            resume(login, &one, &dir, "id-1", Path::new("/w/src"))
                .unwrap_err()
                .code,
            Some("forgotten")
        );
        // The other binding's copy exports.
        let e = export(login, &two, &name, &out).unwrap();
        assert_eq!(e.tag.id, "id-2");
        assert_eq!(e.runtime_version, "2.1.0");
        assert_eq!(e.bytes, std::fs::metadata(&out).unwrap().len());
        // Review r26 6: a file that cannot be written is this host's failure, no code.
        let nowhere = d.path().join("no/such/dir/bundle");
        assert_eq!(export(login, &two, &name, &nowhere).unwrap_err().code, None);
    }

    /// hgl-ai#3765, on a played clock: read until its time is up, and gone after it.
    #[test]
    fn a_forgotten_transcript_is_kept_for_its_time_and_not_continued() {
        let d = tempfile::tempdir().unwrap();
        let login = d.path();
        let days = |n: u64| Duration::from_secs(n * 86_400);
        let kept = || {
            let dirs = std::fs::read_dir(ended_dir(login)).unwrap();
            let mut dirs: Vec<_> = dirs.map(|e| e.unwrap().path()).collect();
            dirs.sort();
            dirs
        };
        let one = binding(1);
        let dir = prepare(login, &one).unwrap();
        session(&dir, "/w/src", "id-1", "m");
        let text = std::fs::read(find(&dir, "id-1").unwrap()).unwrap();
        // Nothing else of the binding is kept: not its sign-in, nor what a link leads to.
        std::fs::write(dir.join(auth::FILE), "a sign-in").unwrap();
        let secret = login.join("secret");
        std::fs::write(&secret, "secret").unwrap();
        std::os::unix::fs::symlink(&secret, dir.join("projects/-w-src/link.jsonl")).unwrap();
        assert!(forget(login, &one, at(0)).unwrap());
        let first = kept();
        let name = first[0].file_name().unwrap().to_str().unwrap();
        assert_eq!(name, "worker.impl.demo.12.1.20261223T000000000Z");
        assert_eq!(std::fs::read_dir(&first[0]).unwrap().count(), 1);
        assert_eq!(
            std::fs::read(find(&first[0], "id-1").unwrap()).unwrap(),
            text
        );
        assert!(!first[0].join("projects/-w-src/link.jsonl").exists() && secret.exists());

        // The binding again, ended a day later: a transcript of its own.
        let dir = prepare(login, &one).unwrap();
        let again = resume(login, &one, &dir, "id-1", Path::new("/w/src")).unwrap_err();
        assert_eq!(again.code, Some("forgotten"));
        session(&dir, "/w/src", "id-2", "m");
        assert!(forget(login, &one, at(86_400)).unwrap());
        // One that no session ran in leaves none.
        prepare(login, &binding(2)).unwrap();
        assert!(forget(login, &binding(2), at(86_400)).unwrap());
        assert_eq!(kept().len(), 2);

        let end = 14 * 86_400;
        expire(login, days(14), at(end - 1)).unwrap();
        assert_eq!(kept().len(), 2);
        expire(login, days(14), at(end)).unwrap();
        assert!(kept().len() == 1 && find(&kept()[0], "id-2").is_some());
        // A longer time holds for what is there already, and so does a shorter one.
        expire(login, days(30), at(end + 86_400)).unwrap();
        assert_eq!(kept().len(), 1);
        expire(login, days(14), at(end + 86_400)).unwrap();
        assert!(kept().is_empty());
    }

    /// hgl-ai#7901: a cleanup that fails again and again notes its session once, says which
    /// step failed, and is done once it can be.
    #[test]
    fn a_failed_forget_notes_its_session_once() {
        let d = tempfile::tempdir().unwrap();
        let login = d.path();
        let one = binding(1);
        let dir = prepare(login, &one).unwrap();
        session(&dir, "/w/src", "id-1", "m");
        let mark = forgotten_mark(login, &one);
        private_dir(mark.parent().unwrap()).unwrap();
        // The last line of an earlier session has no end.
        std::fs::write(&mark, "first\nid-0").unwrap();
        std::fs::write(ended_dir(login), "no directory").unwrap();
        let name = session_name("m", "impl-demo#12");
        let noted = format!("first\nid-0\n{name}\nid-1\n");
        for s in 0..3 {
            let e = forget(login, &one, at(s)).unwrap_err().to_string();
            assert!(e.starts_with("keeping the transcripts: "), "{e}");
            assert!(!e.contains(login.to_str().unwrap()), "{e}");
            assert_eq!(std::fs::read_to_string(&mark).unwrap(), noted);
        }
        assert!(find(&dir, "id-1").is_some());

        std::fs::remove_file(ended_dir(login)).unwrap();
        assert!(forget(login, &one, at(3)).unwrap());
        assert!(!dir.exists());
        for session in ["first", "id-0", &name, "id-1"] {
            assert!(forgotten(login, &one, session).unwrap(), "{session}");
        }

        // So does one that cannot open or make the mark's directory, and it changes nothing.
        let dir = prepare(login, &one).unwrap();
        session(&dir, "/w/src", "id-1", "m");
        let (marks, aside) = (mark.parent().unwrap(), login.join("aside"));
        std::fs::rename(marks, &aside).unwrap();
        std::fs::write(marks, "no directory").unwrap();
        let e = forget(login, &one, at(4)).unwrap_err().to_string();
        assert!(e.starts_with("the forgotten mark: "), "{e}");
        assert!(find(&dir, "id-1").is_some());
        std::fs::remove_file(marks).unwrap();
        std::fs::rename(&aside, marks).unwrap();

        // The next session has the same name: its id alone is new.
        let dir = prepare(login, &one).unwrap();
        session(&dir, "/w/src", "id-2", "m");
        assert!(forget(login, &one, at(4)).unwrap());
        let text = std::fs::read_to_string(&mark).unwrap();
        assert_eq!(text, format!("{noted}id-2\n"));
        assert_eq!(
            std::fs::read_dir(mark.parent().unwrap()).unwrap().count(),
            1
        );
    }

    #[test]
    fn a_session_is_moved_to_the_runs_project() {
        let d = tempfile::tempdir().unwrap();
        let b = binding(1);
        let dir = prepare(d.path(), &b).unwrap();
        session(&dir, "/old/src", "id-1", "m");
        let name = session_name("m", "impl-demo#12");
        assert_eq!(
            resume(d.path(), &b, &dir, &name, Path::new("/new/src")).unwrap(),
            "id-1"
        );
        assert!(dir.join("projects/-new-src/id-1.jsonl").is_file());
        assert!(!dir.join("projects/-old-src/id-1.jsonl").exists());
        // An id with no file is the CLI's to refuse.
        assert_eq!(
            resume(d.path(), &b, &dir, "other", Path::new("/new/src")).unwrap(),
            "other"
        );
    }

    /// The #2416 ruling, item 12, at the files: a session replayed to another model of the
    /// same runtime keeps the text alone, under a new id and the new model.
    #[test]
    fn a_replay_keeps_the_text_for_the_new_model() {
        let d = tempfile::tempdir().unwrap();
        let login = d.path();
        let a = prepare(login, &binding(1)).unwrap();
        session(&a, "/w/src", "id-1", "claude-opus-5-5");
        let bytes = std::fs::read(find(&a, "id-1").unwrap()).unwrap();
        let tag = import(
            login,
            &binding(2),
            &bytes,
            Level::Replay,
            "claude-opus-5-5",
            "2.1.0",
            "claude-sonnet-5-5",
        )
        .unwrap();
        assert_eq!(tag.name, "claude-sonnet-5-5-[impl-demo#12]");
        assert_ne!(tag.id, "id-1");
        let b = binding_dir(login, &binding(2));
        let text = std::fs::read_to_string(find(&b, &tag.id).unwrap()).unwrap();
        assert!(
            !text.contains("secret plan") && !text.contains("tool_use"),
            "{text}"
        );
        assert!(
            !text.contains("id-1") && !text.contains("claude-opus-5-5"),
            "{text}"
        );
        let lines: Vec<Value> = text
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        assert_eq!(lines.len(), 2, "{text}");
        assert_eq!(lines[1]["message"]["model"], "claude-sonnet-5-5");
        assert_eq!(lines[1]["parentUuid"], lines[0]["uuid"]);
        assert_eq!(lines[1]["message"]["content"][0]["text"], "done it");
        // At full the session is as it was, and only for its own model.
        let full = import(
            login,
            &binding(3),
            &bytes,
            Level::Full,
            "claude-opus-5-5",
            "2.1.0",
            "claude-opus-5-5",
        )
        .unwrap();
        assert_eq!(full.id, "id-1");
        let c = binding_dir(login, &binding(3));
        assert_eq!(std::fs::read(find(&c, "id-1").unwrap()).unwrap(), bytes);
        let other = import(
            login,
            &binding(4),
            &bytes,
            Level::Full,
            "claude-opus-5-5",
            "2.1.0",
            "claude-sonnet-5-5",
        );
        assert_eq!(other.unwrap_err().code, Some("not-accepted"));
    }

    #[test]
    fn a_bundle_that_is_not_one_is_refused() {
        let d = tempfile::tempdir().unwrap();
        for bad in [
            &b"not json\n"[..],
            b"{\"type\":\"user\"}\n",
            b"{\"sessionId\":\"a\"}\n{\"sessionId\":\"b\"}\n",
            b"{\"sessionId\":\"../x\"}\n",
            b"{\"sessionId\":\"\"}\n",
            b"\xff\n",
        ] {
            let e = import(d.path(), &binding(1), bad, Level::Full, "m", "1", "m").unwrap_err();
            assert_eq!(
                e.code,
                Some("bad-bundle"),
                "{}",
                String::from_utf8_lossy(bad)
            );
        }
    }

    /// Review r26 2: a `--resume` that is not one file name never reaches outside the
    /// binding's projects, and another binding's session stays where it is.
    #[test]
    fn a_resume_that_is_a_path_is_refused() {
        let d = tempfile::tempdir().unwrap();
        let login = d.path();
        let (one, two) = (binding(1), binding(2));
        let a = prepare(login, &one).unwrap();
        let b = prepare(login, &two).unwrap();
        session(&b, "/w/src", "id-2", "claude-opus-5-5");
        let theirs = b.join("projects").join(project_name(Path::new("/w/src")));
        for bad in [
            "../../worker.impl.demo.12.2/projects/-w-src/id-2",
            "../id-2",
            "",
            "a/b",
        ] {
            assert!(find(&a, bad).is_none(), "{bad}");
            let e = resume(login, &one, &a, bad, Path::new("/w/src")).unwrap_err();
            assert_eq!(e.code, Some("no-session"), "{bad}");
        }
        assert!(theirs.join("id-2.jsonl").is_file());
        assert!(!a.join("projects").exists());
    }

    /// Review r26 3: an import keeps the forgotten mark's lines whole, and one copy of a
    /// session in a binding.
    #[test]
    fn a_reimport_keeps_one_copy_and_the_forgotten_lines_whole() {
        let d = tempfile::tempdir().unwrap();
        let login = d.path();
        let one = binding(1);
        let first = prepare(login, &one).unwrap();
        session(&first, "/w/src", "id-1", "claude-opus-5-5");
        let bundle = std::fs::read(find(&first, "id-1").unwrap()).unwrap();
        assert!(forget(login, &one, at(0)).unwrap());
        // Imported again, then continued in a cwd: the copy moves out of `imported`.
        let m = "claude-opus-5-5";
        import(login, &one, &bundle, Level::Full, m, "2.1.0", m).unwrap();
        let dir = binding_dir(login, &one);
        resume(login, &one, &dir, "id-1", Path::new("/w/src")).unwrap();
        import(login, &one, &bundle, Level::Full, m, "2.1.0", m).unwrap();
        assert_eq!(copies(&dir, "id-1").len(), 1, "{:?}", copies(&dir, "id-1"));
        // The import cleared the name it holds again; forgetting it again marks it.
        assert!(!forgotten(login, &one, &session_name(m, "impl-demo#12")).unwrap());
        assert!(forget(login, &one, at(1)).unwrap());
        let mark = std::fs::read_to_string(forgotten_mark(login, &one)).unwrap();
        assert!(mark.ends_with('\n'));
        assert_eq!(
            mark.lines().collect::<Vec<_>>(),
            [session_name(m, "impl-demo#12").as_str(), "id-1"]
        );
        assert!(forgotten(login, &one, "id-1").unwrap());
        assert!(forgotten(login, &one, &session_name(m, "impl-demo#12")).unwrap());
    }

    fn forgotten_fixture(login: &Path, one: &Binding) -> (PathBuf, Vec<u8>) {
        let dir = prepare(login, one).unwrap();
        session(&dir, "/w/src", "id-1", "m");
        let bundle = std::fs::read(find(&dir, "id-1").unwrap()).unwrap();
        private_dir(forgotten_mark(login, one).parent().unwrap()).unwrap();
        (dir, bundle)
    }

    fn assert_forgotten_refused(
        login: &Path,
        one: &Binding,
        target: &Binding,
        dir: &Path,
        bundle: &[u8],
        what: &str,
    ) {
        let target_dir = binding_dir(login, target);
        let target_existed = target_dir.exists();
        let no_code = |e: Refusal| {
            assert_eq!(e.code, None, "{what}");
            assert!(e.error.starts_with("the forgotten mark:"), "{what}: {e:?}");
        };
        let out = login.join("bundle");
        no_code(resume(login, one, dir, "old", Path::new("/w/src")).unwrap_err());
        no_code(export(login, one, "old", &out).unwrap_err());
        no_code(import(login, target, bundle, Level::Full, "m", "1", "m").unwrap_err());
        assert!(forget(login, one, at(0)).is_err(), "{what}");
        assert!(!out.exists(), "{what}");
        assert_eq!(target_dir.exists(), target_existed, "{what}");
        assert_eq!(
            std::fs::read(find(dir, "id-1").unwrap()).unwrap(),
            bundle,
            "{what}"
        );
    }

    /// hgl-ai#6108: what is no regular file in place of the forgotten mark is refused by
    /// every command that uses the mark, at once and with nothing changed.
    #[test]
    fn a_substituted_forgotten_mark_is_refused_and_changes_nothing() {
        use std::os::unix::fs::OpenOptionsExt as _;

        let d = tempfile::tempdir().unwrap();
        let login = d.path();
        let (one, new) = (binding(1), binding(2));
        let (dir, bundle) = forgotten_fixture(login, &one);
        let refused = |what| assert_forgotten_refused(login, &one, &new, &dir, &bundle, what);
        let marks = [forgotten_mark(login, &one), forgotten_mark(login, &new)];
        let clear = || marks.iter().for_each(|m| std::fs::remove_file(m).unwrap());

        let other = login.join("other");
        for m in &marks {
            std::os::unix::fs::symlink(&other, m).unwrap();
        }
        refused("a link");
        assert!(!other.exists(), "the append made the link's target");
        clear();

        for m in &marks {
            let raw = std::ffi::CString::new(m.to_str().unwrap()).unwrap();
            // SAFETY: `raw` is a live NUL-terminated path in the test's temporary directory.
            assert_eq!(unsafe { libc::mkfifo(raw.as_ptr(), 0o600) }, 0);
        }
        refused("a FIFO");
        // With a reader the append's open succeeds: the kind of file alone refuses it.
        let _reader = std::fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NONBLOCK)
            .open(&marks[0])
            .unwrap();
        refused("a FIFO with a reader");
    }

    #[test]
    fn a_symlink_in_the_forgotten_mark_parents_is_refused() {
        for parent in ["sessions", "sessions/.forgotten"] {
            let d = tempfile::tempdir().unwrap();
            let login = d.path();
            let one = binding(1);
            let (dir, bundle) = forgotten_fixture(login, &one);
            let mark = forgotten_mark(login, &one);
            std::fs::write(&mark, "old\nid-1\n").unwrap();

            let parent = login.join(parent);
            let outside = login.join("outside");
            std::fs::rename(&parent, &outside).unwrap();
            std::os::unix::fs::symlink(&outside, &parent).unwrap();

            assert_forgotten_refused(login, &one, &one, &dir, &bundle, "a linked parent");

            let outside_mark = outside.join(mark.strip_prefix(&parent).unwrap());
            assert_eq!(
                std::fs::read_to_string(outside_mark).unwrap(),
                "old\nid-1\n"
            );
        }
    }

    #[test]
    fn resume_can_continue_when_the_forgotten_mark_is_unreadable() {
        use std::os::unix::fs::PermissionsExt as _;

        // SAFETY: geteuid has no preconditions.
        if unsafe { libc::geteuid() } == 0 {
            return;
        }
        let d = tempfile::tempdir().unwrap();
        let login = d.path();
        let one = binding(1);
        let dir = prepare(login, &one).unwrap();
        let mark = forgotten_mark(login, &one);
        private_dir(mark.parent().unwrap()).unwrap();
        std::fs::write(&mark, "id-1\n").unwrap();
        std::fs::set_permissions(&mark, std::fs::Permissions::from_mode(0o000)).unwrap();

        assert_eq!(
            resume(login, &one, &dir, "id-1", Path::new("/w/src")).unwrap(),
            "id-1"
        );
    }

    /// Review of hgl-ai#6115: what is no regular file in place of the login's lock refuses an
    /// import at once, and a link there makes no file.
    #[test]
    fn a_substituted_login_lock_refuses_an_import() {
        let d = tempfile::tempdir().unwrap();
        let login = d.path();
        let one = binding(1);
        let lock = login.join(".renewal.lock");
        let bundle = br#"{"sessionId":"id-1"}"#;
        let load = || import(login, &one, bundle, Level::Full, "m", "1", "m");
        let refused = |what: &str| {
            let e = load().unwrap_err();
            assert!(e.error.starts_with("the login's lock:"), "{what}: {e:?}");
            assert!(!binding_dir(login, &one).exists(), "{what}");
            std::fs::remove_file(&lock).unwrap();
        };

        let raw = std::ffi::CString::new(lock.to_str().unwrap()).unwrap();
        // SAFETY: `raw` is a live NUL-terminated path in the test's temporary directory.
        assert_eq!(unsafe { libc::mkfifo(raw.as_ptr(), 0o600) }, 0);
        refused("a FIFO");
        let other = login.join("other");
        std::os::unix::fs::symlink(&other, &lock).unwrap();
        refused("a link");
        assert!(!other.exists());

        load().unwrap();
        assert!(lock.is_file());
    }

    /// Review of hgl-ai#6115: a mark that can be read and not replaced refuses the import
    /// before the older copy of the session goes.
    #[test]
    fn an_import_that_cannot_clear_the_mark_changes_no_session() {
        use std::os::unix::fs::PermissionsExt as _;

        // SAFETY: geteuid has no preconditions.
        if unsafe { libc::geteuid() } == 0 {
            // The mode below does not hold root back.
            return;
        }
        let d = tempfile::tempdir().unwrap();
        let login = d.path();
        let one = binding(1);
        let dir = prepare(login, &one).unwrap();
        session(&dir, "/w/src", "id-1", "m");
        let (tag, file) = (read_tag(&dir), find(&dir, "id-1").unwrap());
        let bundle = std::fs::read(&file).unwrap();
        let mark = forgotten_mark(login, &one);
        let marks = mark.parent().unwrap();
        private_dir(marks).unwrap();
        std::fs::write(&mark, "first\nid-1\n").unwrap();
        let load = || import(login, &one, &bundle, Level::Full, "m", "2", "m");
        let mode = |m| std::fs::set_permissions(marks, std::fs::Permissions::from_mode(m)).unwrap();

        mode(0o500);
        let refused = load();
        mode(0o700);
        let e = refused.unwrap_err();
        assert!(e.error.starts_with("the forgotten mark:"), "{e:?}");
        assert_eq!(read_tag(&dir), tag);
        assert_eq!(copies(&dir, "id-1"), [file]);
        assert_eq!(std::fs::read_to_string(&mark).unwrap(), "first\nid-1\n");
    }

    /// Review of hgl-ai#6115: an import that fails at its first or its last write leaves the
    /// session forgotten. Only one that is done clears the mark.
    #[test]
    fn a_failed_import_keeps_the_forgotten_mark() {
        let d = tempfile::tempdir().unwrap();
        let login = d.path();
        let one = binding(1);
        let dir = binding_dir(login, &one);
        let mark = forgotten_mark(login, &one);
        let marks = mark.parent().unwrap();
        private_dir(marks).unwrap();
        std::fs::write(&mark, "first\nid-1\n").unwrap();
        let bundle = br#"{"sessionId":"id-1"}"#;
        let load = || import(login, &one, bundle, Level::Full, "m", "1", "m");
        let holds = |text: &str| {
            assert_eq!(std::fs::read_to_string(&mark).unwrap(), text);
            assert_eq!(std::fs::read_dir(marks).unwrap().count(), 1);
        };

        std::fs::write(&dir, "no directory").unwrap();
        let e = load().unwrap_err();
        assert!(e.error.starts_with("the binding's directory:"), "{e:?}");
        holds("first\nid-1\n");
        std::fs::remove_file(&dir).unwrap();

        std::fs::create_dir_all(dir.join(TAG)).unwrap();
        let e = load().unwrap_err();
        assert!(e.error.starts_with("writing the session's tag:"), "{e:?}");
        holds("first\nid-1\n");
        assert!(forgotten(login, &one, "id-1").unwrap());
        std::fs::remove_dir(dir.join(TAG)).unwrap();

        load().unwrap();
        holds("first\n");
    }

    /// Review r26 6 and 7: a refused import leaves no binding directory, and a replay
    /// with no text to carry is refused.
    #[test]
    fn a_refused_import_leaves_nothing() {
        let d = tempfile::tempdir().unwrap();
        let login = d.path();
        let one = binding(1);
        let bundle = br#"{"type":"user","sessionId":"id-1","message":{"role":"user","content":[{"type":"tool_result","content":"x"}]}}
"#;
        let e = import(login, &one, bundle, Level::Full, "m-a", "1", "m-b").unwrap_err();
        assert_eq!(e.code, Some("not-accepted"));
        let e = import(login, &one, bundle, Level::Replay, "m-a", "1", "m-b").unwrap_err();
        assert_eq!(e.code, Some("bad-bundle"));
        assert!(!binding_dir(login, &one).exists());
    }

    #[test]
    fn save_replaces_a_file_in_a_write_search_only_directory() {
        use std::os::unix::fs::PermissionsExt as _;

        let d = tempfile::tempdir().unwrap();
        let dir = d.path();
        let path = dir.join(TAG);
        std::fs::write(&path, "old").unwrap();
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o300)).unwrap();
        let saved = save(&path, b"new");
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700)).unwrap();

        saved.unwrap();
        assert_eq!(std::fs::read(path).unwrap(), b"new");
    }

    #[test]
    fn write_tag_and_read_tag_are_atomic_private_and_bounded() {
        use std::os::unix::ffi::OsStrExt as _;
        use std::os::unix::fs::{PermissionsExt as _, symlink};

        let d = tempfile::tempdir().unwrap();
        let dir = d.path();
        let outside = dir.join("outside.txt");
        std::fs::write(&outside, "keep").unwrap();
        // A pre-existing symlink at the old fixed `.tmp` name is ignored.
        symlink(&outside, dir.join(format!("{TAG}.tmp"))).unwrap();

        let tag = Tag {
            name: session_name("claude-opus-5-5", "impl-demo#12"),
            id: "id-1".into(),
            model: "claude-opus-5-5".into(),
            runtime_version: Some("2.1.0".into()),
        };
        write_tag(dir, &tag).unwrap();
        assert_eq!(std::fs::read_to_string(&outside).unwrap(), "keep");
        let meta = std::fs::symlink_metadata(dir.join(TAG)).unwrap();
        assert_eq!(meta.permissions().mode() & 0o777, 0o600);
        assert_eq!(read_tag(dir), Some(tag.clone()));

        // Oversized writes fail and leave the existing tag intact.
        let huge = Tag {
            runtime_version: Some("v".repeat(MAX_TAG as usize)),
            ..tag.clone()
        };
        assert!(write_tag(dir, &huge).is_err());
        assert_eq!(read_tag(dir), Some(tag.clone()));

        // `read_tag` refuses oversized files, symlinks, FIFOs, and malformed tags.
        let valid_json = serde_json::to_vec(&tag).unwrap();
        let target = dir.join("target.json");
        std::fs::write(&target, &valid_json).unwrap();
        std::fs::remove_file(dir.join(TAG)).unwrap();
        symlink(&target, dir.join(TAG)).unwrap();
        assert_eq!(read_tag(dir), None);

        std::fs::remove_file(dir.join(TAG)).unwrap();
        let fifo = dir.join(TAG);
        let raw = std::ffi::CString::new(fifo.as_os_str().as_bytes()).unwrap();
        // SAFETY: `raw` is a live NUL-terminated path in the test's temporary directory.
        assert_eq!(unsafe { libc::mkfifo(raw.as_ptr(), 0o600) }, 0);
        assert_eq!(read_tag(dir), None);

        std::fs::remove_file(dir.join(TAG)).unwrap();
        let f = std::fs::File::create(dir.join(TAG)).unwrap();
        f.set_len(MAX_TAG + 1).unwrap();
        assert_eq!(read_tag(dir), None);

        for bad in [
            Tag {
                id: "../escape".into(),
                ..tag.clone()
            },
            Tag {
                name: "m-[impl]\nextra".into(),
                ..tag
            },
        ] {
            std::fs::write(dir.join(TAG), serde_json::to_vec(&bad).unwrap()).unwrap();
            assert_eq!(read_tag(dir), None);
        }
    }

    #[test]
    fn an_oversized_import_tag_preserves_the_prior_binding() {
        let d = tempfile::tempdir().unwrap();
        let login = d.path();
        let one = binding(1);
        let dir = prepare(login, &one).unwrap();
        session(&dir, "/w/src", "id-1", "claude-opus-5-5");
        let original_tag = read_tag(&dir).unwrap();
        let original_bytes = std::fs::read(find(&dir, "id-1").unwrap()).unwrap();

        let huge_version = "v".repeat(MAX_TAG as usize);
        for level in [Level::Full, Level::Replay] {
            let err = import(
                login,
                &one,
                &original_bytes,
                level,
                "claude-opus-5-5",
                &huge_version,
                "claude-opus-5-5",
            )
            .unwrap_err();
            assert_eq!(err.code, Some("not-accepted"));
            assert_eq!(read_tag(&dir), Some(original_tag.clone()));
            let kept = find(&dir, "id-1").unwrap();
            assert_eq!(std::fs::read(kept).unwrap(), original_bytes);
        }

        // A fresh binding is not even created when the tag is oversized.
        let two = binding(2);
        let err = import(
            login,
            &two,
            &original_bytes,
            Level::Full,
            "claude-opus-5-5",
            &huge_version,
            "claude-opus-5-5",
        )
        .unwrap_err();
        assert_eq!(err.code, Some("not-accepted"));
        assert!(!binding_dir(login, &two).exists());
    }
}
