//! A binding is one CODEX_HOME. Codex stores its rollout under sessions/YYYY/MM/DD.
//! Its auth.json links only to this login's file. A tag maps the model-level
//! session name to the current thread id, including after import.

use std::fs;
use std::io;
use std::io::Write as _;
use std::os::unix::fs::{OpenOptionsExt, symlink};
use std::path::{Path, PathBuf};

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
                    .and_then(|n| n.strip_prefix("rollout-")?.strip_suffix(".jsonl"))
                    .and_then(|n| n.split_at_checked(19))
                    .is_some_and(|(stamp, rest)| {
                        rest.strip_prefix('-') == Some(id)
                            && chrono::NaiveDateTime::parse_from_str(stamp, "%Y-%m-%dT%H-%M-%S")
                                .is_ok()
                    })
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

/// Remove the binding's copy: its directory, and nothing of another binding. The names
/// it held are noted, so that a forgotten session is not continued. `false`: there was
/// nothing to forget.
pub fn forget(login: &Path, b: &Binding) -> std::io::Result<bool> {
    let dir = checked_dir(login, b)?;
    if std::fs::symlink_metadata(&dir).is_err() {
        return Ok(false);
    }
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
    std::fs::remove_dir_all(&dir)?;
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;

    const BUNDLE: &[u8] = include_bytes!("../../fixtures/codex-rollout.jsonl");

    fn binding() -> Binding {
        Binding::from_value(
            &json!({"seat":{"kind":"worker","role":"impl","repo":"demo","issue":12},"number":1}),
        )
        .unwrap()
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
        assert!(forget(&login, &b).unwrap());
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
        assert!(forget(login, &b).unwrap());
        symlink(&other, &dir).unwrap();
        assert!(prepare(login, &b).is_err());
        assert!(forget(login, &b).is_err());
        assert_eq!(other.read_dir().unwrap().count(), 0);
    }
}
