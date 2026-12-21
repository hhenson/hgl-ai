//! One binding is one CLI home. Only the selected conversation travels.
//! The vendor file layout and handover levels await #2450 on the real CLI.
mod transaction;

use super::auth;
use hgl_ai_kit::adaptor::{
    binding::{Binding, model_ok},
    login::{self, private_dir},
    stamp::sha256_hex,
};
use serde::{Deserialize, Serialize};
use std::{
    fs,
    io::{self, Read, Write},
    os::unix::fs::{MetadataExt, OpenOptionsExt, symlink},
    path::{Path, PathBuf},
};
pub const TAG: &str = "hgl-session.json";
const MAX_TAG: u64 = 4096;
/// Maximum size of the id and opaque conversation bytes.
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
    !id.is_empty()
        && id.len() <= 128
        && id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
}

const CONVERSATIONS: &str = ".gemini/antigravity-cli/conversations";

/// Reject redirected components before writing or exporting outside cap.
fn local(root: &Path, relative: &Path) -> io::Result<PathBuf> {
    let mut p = root.to_owned();
    for component in relative {
        p.push(component);
        if p.is_symlink() {
            return Err(io::Error::other("redirected session path"));
        }
    }
    Ok(p)
}

// Kit keys start with worker. or topic. Keep the readable lowercase names.
// Put mixed-case keys in a separate namespace with case-stable, bounded names
// even on a case-insensitive volume. Use the same rule for tombstones.
fn binding_path(login: &Path, path: PathBuf) -> io::Result<PathBuf> {
    let key = path.file_name().unwrap().as_encoded_bytes();
    let path = if key.iter().any(u8::is_ascii_uppercase) {
        path.with_file_name(format!("case-{}", sha256_hex(key)))
    } else {
        path
    };
    local(login, path.strip_prefix(login).unwrap())
}

pub(super) fn directory(login: &Path, b: &Binding) -> io::Result<PathBuf> {
    binding_path(login, login::binding_dir(login, b))
}

pub fn prepare(login: &Path, b: &Binding) -> io::Result<PathBuf> {
    let dir = directory(login, b)?;
    transaction::check(&dir)?;
    let conversations = local(&dir, Path::new(CONVERSATIONS))?;
    private_dir(&conversations)?;
    Ok(dir)
}

/// A login name in the binding, never followed.
enum Entry {
    Absent,
    /// One of the links that `link_login` installs.
    Link(PathBuf),
    /// A regular file the CLI wrote over or beside a link, as a token
    /// refresh does (#2794). Turn-written: never a login source.
    Written,
}

fn binding_link(target: &Path, native: &Path, name: &str) -> io::Result<Entry> {
    let path = target.join(name);
    let unexpected = || io::Error::other("unexpected login in binding");
    match path.symlink_metadata() {
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(Entry::Absent),
        Err(e) => Err(e),
        Ok(m) if m.is_file() => Ok(Entry::Written),
        Ok(m) if m.is_symlink() => match path.read_link() {
            Ok(link)
                if link.as_os_str() == native.join(name).as_os_str()
                    || (name == auth::LEGACY && link.as_os_str() == auth::UNIFIED) =>
            {
                Ok(Entry::Link(link))
            }
            _ => Err(unexpected()),
        },
        Ok(_) => Err(unexpected()),
    }
}

/// Under Seatbelt, where has selected the layout before cap grants reads.
/// Inspect links in the binding only. Even metadata on native siblings
/// may be denied. Open the pinned regular files directly with O_NOFOLLOW.
/// A file the CLI wrote in the binding waits for where to remove it.
pub(super) fn prepared_login(native: &Path, dir: &Path) -> io::Result<Option<&'static str>> {
    let target = local(dir, Path::new(auth::NATIVE))?;
    let link = |name| match binding_link(&target, native, name)? {
        Entry::Absent => Ok(None),
        Entry::Link(path) => Ok(Some(path)),
        Entry::Written => Err(io::Error::other(
            "binding login changed, refresh with where",
        )),
    };
    let unified = link(auth::UNIFIED)?;
    let legacy = link(auth::LEGACY)?;
    let sidecar = link(auth::SIDECAR)?;
    let (name, source) = match (unified, legacy, sidecar) {
        (None, None, None) => return Ok(None),
        (Some(file), None, sidecar) => {
            if sidecar.is_some_and(|p| auth::read(&p).is_none()) {
                return Err(io::Error::other("unreadable login sidecar"));
            }
            (auth::UNIFIED, file)
        }
        (None, Some(file), None) if file.is_absolute() => (auth::LEGACY, file),
        (Some(file), Some(alias), None) if alias == Path::new(auth::UNIFIED) => {
            (auth::LEGACY, file)
        }
        _ => return Err(io::Error::other("invalid login links in binding")),
    };
    if !auth::nonblank(&source) {
        return Err(io::Error::other("binding is not signed in"));
    }
    Ok(Some(name))
}

/// Agy uses HOME for both login and sessions (#2453). Only fixed files
/// under the original home can supply the login. Never follow a changed link.
/// Unlink a regular file the CLI wrote in the binding; refuse anything else.
pub fn link_login(home: &Path, dir: &Path, token: Option<&str>) -> io::Result<()> {
    let native = home.join(auth::NATIVE);
    if !auth::safe_login(&native) {
        return Err(io::Error::other("unsafe native login"));
    }
    let alias = token == Some(auth::LEGACY) && auth::migration_alias(&native);
    let target = local(dir, Path::new(auth::NATIVE))?;
    for name in auth::AGY_TOKEN_FILES.into_iter().chain([auth::SIDECAR]) {
        let src = native.join(name);
        let dst = target.join(name);
        let wanted = Some(name) == token
            || (name == auth::UNIFIED && alias)
            || (name == auth::SIDECAR && token == Some(auth::UNIFIED) && src.exists());
        // Reproduce the migration alias locally. Only regular native files
        // ever receive absolute links (and a read grant from cap).
        let link = if alias && name == auth::LEGACY {
            Path::new(auth::UNIFIED)
        } else {
            &src
        };
        if wanted && link.is_absolute() && !src.symlink_metadata()?.is_file() {
            return Err(io::Error::other("unsafe login file"));
        }
        match binding_link(&target, &native, name)? {
            Entry::Absent => {}
            Entry::Link(old) if wanted && old == link => continue,
            // unlink(2) removes the name only, even if it has just changed.
            Entry::Link(_) | Entry::Written => fs::remove_file(&dst)?,
        }
        if wanted {
            symlink(link, &dst)?;
        }
    }
    Ok(())
}

fn open_session_file(file: &Path, max: u64) -> io::Result<io::Take<fs::File>> {
    let file = fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(file)?;
    let meta = file.metadata()?;
    if !meta.is_file() || meta.nlink() != 1 || meta.len() > max {
        return Err(io::Error::other("invalid session file"));
    }
    Ok(file.take(max + 1))
}

fn read(file: &Path, max: u64) -> io::Result<Vec<u8>> {
    let mut bytes = Vec::new();
    open_session_file(file, max)?.read_to_end(&mut bytes)?;
    if bytes.len() as u64 > max {
        return Err(io::Error::other("session too large"));
    }
    Ok(bytes)
}

fn stage(path: &Path, bytes: &[u8]) -> io::Result<tempfile::NamedTempFile> {
    let mut tmp = tempfile::NamedTempFile::new_in(path.parent().unwrap())?;
    tmp.write_all(bytes)?;
    Ok(tmp)
}

fn write(path: &Path, bytes: &[u8]) -> io::Result<()> {
    stage(path, bytes)?.persist(path)?;
    Ok(())
}

fn publish_bundle(out: &Path, mut source: impl Read) -> io::Result<()> {
    let mut tmp = tempfile::NamedTempFile::new_in(out.parent().unwrap_or(Path::new(".")))?;
    io::copy(&mut source, &mut tmp)?;
    tmp.persist_noclobber(out)?;
    Ok(())
}

// Turn-writable data must be checked before export or copying anything
// into the account's forgotten-session records.
fn read_tag(dir: &Path, b: &Binding) -> Option<Tag> {
    let tag: Tag = serde_json::from_slice(&read(&dir.join(TAG), MAX_TAG).ok()?).ok()?;
    (model_ok(&tag.model) && id_ok(&tag.id) && tag.name == b.session_name(&tag.model))
        .then_some(tag)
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

pub fn write_tag(dir: &Path, tag: &Tag) -> io::Result<()> {
    write(&dir.join(TAG), &encode_tag(tag)?)
}

fn conversation(dir: &Path, id: &str) -> io::Result<PathBuf> {
    if !id_ok(id) {
        return Err(io::Error::other("invalid conversation id"));
    }
    local(dir, &Path::new(CONVERSATIONS).join(format!("{id}.pb")))
}

fn selected(dir: &Path, b: &Binding, session: &str) -> Result<Tag, Refusal> {
    transaction::check(dir).map_err(|e| Refusal::io("session", e))?;
    read_tag(dir, b)
        .filter(|t| {
            (t.id == session || t.name == session)
                && conversation(dir, &t.id).is_ok_and(|p| {
                    p.symlink_metadata()
                        .is_ok_and(|m| m.is_file() && m.nlink() == 1 && m.len() > 0)
                })
        })
        .ok_or_else(|| Refusal::new("no-session", "not a session of this binding"))
}

pub fn resume(login: &Path, b: &Binding, session: &str, model: &str) -> Result<String, Refusal> {
    let dir = directory(login, b).map_err(|e| Refusal::io("binding", e))?;
    let tag = selected(&dir, b, session)?;
    if tag.model != model {
        return Err(Refusal::new("no-session", "wrong model for this binding"));
    }
    Ok(tag.id)
}

pub struct Exported {
    pub tag: Tag,
    pub runtime_version: String,
    pub bytes: u64,
    pub sha256: String,
}

/// Prefix the opaque vendor file with its id to restore its name on import.
pub fn export(login: &Path, b: &Binding, session: &str, out: &Path) -> Result<Exported, Refusal> {
    let dir = directory(login, b).map_err(|e| Refusal::io("binding", e))?;
    let tag = selected(&dir, b, session).map_err(|err| {
        if binding_path(login, login::forgotten_mark(login, b))
            .and_then(fs::read_to_string)
            .is_ok_and(|m| m.lines().any(|s| s == session))
        {
            Refusal::new("forgotten", "the session was forgotten")
        } else {
            err
        }
    })?;
    let mut bytes = format!("{}\n", tag.id).into_bytes();
    let content = conversation(&dir, &tag.id)
        .and_then(|p| read(&p, MAX_BUNDLE - bytes.len() as u64))
        .map_err(|e| Refusal::io("reading conversation", e))?;
    if content.is_empty() {
        return Err(Refusal::new("no-session", "empty conversation"));
    }
    bytes.extend(content);
    publish_bundle(out, bytes.as_slice()).map_err(|e| Refusal::io("writing bundle", e))?;
    Ok(Exported {
        runtime_version: tag
            .runtime_version
            .clone()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| "unknown".into()),
        tag,
        sha256: sha256_hex(&bytes),
        bytes: bytes.len() as u64,
    })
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
    let bad = || Refusal::new("bad-bundle", "invalid conversation bundle");
    let n = bytes.iter().position(|x| *x == b'\n').ok_or_else(bad)?;
    let id = std::str::from_utf8(&bytes[..n]).map_err(|_| bad())?;
    let data = &bytes[n + 1..];
    if !id_ok(id) || data.is_empty() {
        return Err(bad());
    }
    let (id, data) = match level {
        Level::Full if model != tags_model => {
            return Err(Refusal::new(
                "not-accepted",
                "full requires the original model",
            ));
        }
        Level::Full => (id.to_string(), data.to_vec()),
        Level::Replay => {
            // The stand-in exposes messages as text. Refuse opaque records
            // and never copy tool or reasoning fields into a replay.
            let messages: Vec<Message> = serde_json::from_slice(data).map_err(|_| bad())?;
            let text: Vec<_> = messages
                .into_iter()
                .filter(|m| {
                    matches!(m.role.as_str(), "user" | "assistant") && !m.content.trim().is_empty()
                })
                .collect();
            if text.is_empty() {
                return Err(bad());
            }
            (
                uuid::Uuid::new_v4().to_string(),
                serde_json::to_vec(&text).map_err(|_| bad())?,
            )
        }
    };
    let tag = Tag {
        name: b.session_name(model),
        id,
        model: model.into(),
        runtime_version: Some(version.into()),
    };
    // Check the encoded size before replacing even an existing conversation.
    let encoded = encode_tag(&tag).map_err(|e| Refusal::new("not-accepted", e.to_string()))?;
    let saving = |e: io::Error| Refusal::io("saving conversation", e);
    let dir = directory(login, b).map_err(saving)?;
    private_dir(&dir).map_err(saving)?;
    let _lock = transaction::lock_and_recover(&dir).map_err(saving)?;
    prepare(login, b).map_err(saving)?;
    let mark = updated_record(login, b, &tag).map_err(|e| Refusal::io("the forgotten mark", e))?;
    let record = mark.as_ref().map_or(&[][..], |(_, text)| text.as_bytes());
    transaction::install(&dir, &tag.id, &data, &encoded, record, |flag| match &mark {
        Some((path, _)) => fs::rename(flag, path),
        None => fs::remove_file(flag),
    })
    .map_err(saving)?;
    Ok(tag)
}

// Reimport restores this id and name, leaving other entries intact.
fn updated_record(login: &Path, b: &Binding, tag: &Tag) -> io::Result<Option<(PathBuf, String)>> {
    let mark = binding_path(login, login::forgotten_mark(login, b))?;
    let text = match fs::read_to_string(&mark) {
        Ok(text) => text,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e),
    };
    let kept: String = text
        .lines()
        .filter(|l| *l != tag.name && *l != tag.id)
        .map(|l| format!("{l}\n"))
        .collect();
    if kept == text {
        return Ok(None);
    }
    Ok(Some((mark, kept)))
}

#[derive(Serialize, Deserialize)]
struct Message {
    role: String,
    content: String,
}

/// Remove the binding's copy: its directory, and nothing of another binding. The names
/// it held are noted, so that a forgotten session is not continued. `false`: there was
/// nothing to forget.
pub fn forget(login: &Path, b: &Binding) -> std::io::Result<bool> {
    let dir = directory(login, b)?;
    match fs::symlink_metadata(&dir) {
        Ok(_) => {}
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(false),
        Err(e) => return Err(e),
    }
    let _lock = transaction::lock_and_recover(&dir)?;
    let tag = read_tag(&dir, b);
    let mark = binding_path(login, login::forgotten_mark(login, b))?;
    if let Some(parent) = mark.parent() {
        private_dir(parent)?;
    }
    if let Some(tag) = &tag {
        let mut f = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&mark)?;
        writeln!(f, "{}\n{}", tag.name, tag.id)?;
    }
    std::fs::remove_dir_all(&dir)?;
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn failure_after_both_replacements_restores_the_prior_files() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path();
        let data = conversation(dir, "C1").unwrap();
        private_dir(data.parent().unwrap()).unwrap();
        let tag = dir.join(TAG);
        fs::write(&data, "original").unwrap();
        fs::write(&tag, "old tag").unwrap();
        let result = transaction::install(dir, "C1", b"replacement", b"new tag", b"", |_| {
            assert_eq!(fs::read(&data)?, b"replacement");
            assert_eq!(fs::read(&tag)?, b"new tag");
            Err(io::Error::other("mark installation failed"))
        });
        assert_eq!(result.unwrap_err().to_string(), "mark installation failed");
        assert_eq!(fs::read(data).unwrap(), b"original");
        assert_eq!(fs::read(tag).unwrap(), b"old tag");
        assert_eq!(dir.read_dir().unwrap().count(), 2);
    }

    #[test]
    fn failed_restore_blocks_selection_until_recovery_or_retry() {
        let binding = Binding::from_value(&json!({
            "seat":{"kind":"worker","role":"impl","repo":"demo","issue":12},"number":1
        }))
        .unwrap();
        for forgotten in [false, true] {
            let root = tempfile::tempdir().unwrap();
            let login = root.path();
            let full =
                |bytes: &[u8]| import(login, &binding, bytes, Level::Full, "model", "1.6", "model");
            let original = full(b"C1\noriginal").unwrap();
            if forgotten {
                assert!(forget(login, &binding).unwrap());
            }
            let dir = prepare(login, &binding).unwrap();
            let data = conversation(&dir, "C1").unwrap();
            let parent = data.parent().unwrap();
            let moved = dir.join("moved");
            let replacement = Tag {
                runtime_version: Some("1.7".into()),
                ..original.clone()
            };
            let encoded = encode_tag(&replacement).unwrap();
            let result = transaction::install(&dir, "C1", b"new", &encoded, b"", |_| {
                // Obstruct both rename-back and removal, even as a privileged user.
                fs::rename(parent, &moved)?;
                fs::write(parent, b"blocked")?;
                Err(io::Error::other("mark installation failed"))
            });
            assert!(
                result
                    .unwrap_err()
                    .to_string()
                    .contains("Restoring prior session failed")
            );
            fs::remove_file(parent).unwrap();
            fs::rename(moved, parent).unwrap();
            assert_eq!(fs::read(&data).unwrap(), b"new");
            assert_eq!(read_tag(&dir, &binding).unwrap(), replacement);
            let out = login.join("bundle");
            for key in ["C1", &original.name] {
                assert!(resume(login, &binding, key, "model").is_err());
                let err = export(login, &binding, key, &out).err().unwrap();
                assert_eq!(err.code, forgotten.then_some("forgotten"));
                assert!(!out.exists());
            }
            assert!(prepare(login, &binding).is_err());
            if !forgotten {
                let _lock = transaction::lock_and_recover(&dir).unwrap();
                assert_eq!(fs::read(&data).unwrap(), b"original");
                assert_eq!(read_tag(&dir, &binding).unwrap(), original);
            }
            full(b"C1\nretry").unwrap();
            assert_eq!(resume(login, &binding, "C1", "model").unwrap(), "C1");
            export(login, &binding, &original.name, &out).unwrap();
            assert_eq!(fs::read(out).unwrap(), b"C1\nretry");
        }
    }

    #[test]
    fn case_variants_have_separate_homes_and_forget_records() {
        let root = tempfile::tempdir().unwrap();
        let login = root.path();
        for mut seat in [
            json!({"kind":"worker","role":"impl","issue":12}),
            json!({"kind":"topic","name":"design","issue":12}),
        ] {
            let mut binding = |repo: &str| {
                seat["repo"] = repo.into();
                Binding::from_value(&json!({"seat":seat,"number":1})).unwrap()
            };
            let one = binding("demo");
            let two = binding("Demo");
            let a = prepare(login, &one).unwrap();
            let b = prepare(login, &two).unwrap();
            assert!(
                !a.to_string_lossy()
                    .eq_ignore_ascii_case(&b.to_string_lossy())
            );
            assert_ne!(a.metadata().unwrap().ino(), b.metadata().unwrap().ino());
            for (binding, bytes) in [(&one, &b"C1\ndata"[..]), (&two, &b"C2\ndata"[..])] {
                import(login, binding, bytes, Level::Full, "model", "1.6", "model").unwrap();
            }
            assert!(forget(login, &one).unwrap());
            assert!(!a.exists());
            assert_eq!(resume(login, &two, "C2", "model").unwrap(), "C2");
            let code = |binding| {
                export(login, binding, "C1", &login.join("bundle"))
                    .err()
                    .unwrap()
                    .code
            };
            assert_eq!(code(&one), Some("forgotten"));
            assert_eq!(code(&two), Some("no-session"));
        }
    }

    #[test]
    fn a_partial_bundle_can_be_retried_without_replacing_an_existing_one() {
        struct Broken;
        impl Read for Broken {
            fn read(&mut self, _: &mut [u8]) -> io::Result<usize> {
                Err(io::Error::other("injected failure"))
            }
        }
        let root = tempfile::tempdir().unwrap();
        let out = root.path().join("bundle");
        assert!(publish_bundle(&out, (&b"partial"[..]).chain(Broken)).is_err());
        assert_eq!(root.path().read_dir().unwrap().count(), 0);
        publish_bundle(&out, &b"complete"[..]).unwrap();
        assert!(publish_bundle(&out, &b"replacement"[..]).is_err());
        assert_eq!(fs::read(&out).unwrap(), b"complete");
    }
}
