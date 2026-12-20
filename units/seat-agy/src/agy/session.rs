//! One binding is one CLI home. Only the selected conversation travels.
//! The vendor file layout and handover levels await #2450 on the real CLI.
use super::auth;
use hgl_ai_kit::adaptor::{
    binding::Binding,
    login::{binding_dir, forgotten_mark, private_dir},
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

fn directory(login: &Path, b: &Binding) -> io::Result<PathBuf> {
    local(login, binding_dir(login, b).strip_prefix(login).unwrap())
}

pub fn prepare(login: &Path, b: &Binding) -> io::Result<PathBuf> {
    let dir = directory(login, b)?;
    let conversations = local(&dir, Path::new(CONVERSATIONS))?;
    private_dir(&conversations)?;
    Ok(dir)
}

/// Agy uses HOME for both login and sessions (#2453). Only fixed files
/// under the original home can supply the login. Never follow a changed link.
pub fn link_login(home: &Path, dir: &Path) -> io::Result<()> {
    let native = home.join(auth::NATIVE);
    let token = auth::token(&native).ok_or_else(|| io::Error::other("no readable native login"))?;
    let target = local(dir, Path::new(auth::NATIVE))?;
    for name in auth::AGY_TOKEN_FILES.into_iter().chain([auth::SIDECAR]) {
        let src = native.join(name);
        let dst = target.join(name);
        let wanted =
            name == token || (name == auth::SIDECAR && token.ends_with("-unified") && src.exists());
        if wanted && !src.symlink_metadata()?.is_file() {
            return Err(io::Error::other("unsafe login file"));
        }
        if dst.symlink_metadata().is_ok() {
            if dst.read_link().ok().as_deref() != Some(&src) {
                return Err(io::Error::other("unexpected login in binding"));
            }
            if !wanted {
                fs::remove_file(&dst)?;
            }
        } else if wanted {
            symlink(&src, &dst)?;
        }
    }
    Ok(())
}

fn read(file: &Path, max: u64) -> io::Result<Vec<u8>> {
    let file = fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(file)?;
    let meta = file.metadata()?;
    if !meta.is_file() || meta.nlink() != 1 || meta.len() > max {
        return Err(io::Error::other("invalid session file"));
    }
    let mut bytes = Vec::new();
    file.take(max + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > max {
        return Err(io::Error::other("session too large"));
    }
    Ok(bytes)
}

fn write(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let tmp = path.with_extension(uuid::Uuid::new_v4().to_string());
    let mut f = fs::OpenOptions::new()
        .create_new(true)
        .write(true)
        .mode(0o600)
        .open(&tmp)?;
    f.write_all(bytes)?;
    fs::rename(tmp, path)
}

pub fn read_tag(dir: &Path) -> Option<Tag> {
    serde_json::from_slice(&read(&dir.join(TAG), 4096).ok()?).ok()
}

pub fn write_tag(dir: &Path, tag: &Tag) -> io::Result<()> {
    write(&dir.join(TAG), &serde_json::to_vec(tag)?)
}

fn conversation(dir: &Path, id: &str) -> io::Result<PathBuf> {
    if !id_ok(id) {
        return Err(io::Error::other("invalid conversation id"));
    }
    local(dir, &Path::new(CONVERSATIONS).join(format!("{id}.pb")))
}

fn selected(dir: &Path, b: &Binding, session: &str) -> Result<Tag, Refusal> {
    read_tag(dir)
        .filter(|t| {
            t.name == b.session_name(&t.model)
                && (t.id == session || t.name == session)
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
        if local(login, forgotten_mark(login, b).strip_prefix(login).unwrap())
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
    let mut file = fs::OpenOptions::new()
        .create_new(true)
        .write(true)
        .mode(0o600)
        .open(out)
        .map_err(|e| Refusal::io("opening bundle", e))?;
    file.write_all(&bytes)
        .map_err(|e| Refusal::io("writing bundle", e))?;
    Ok(Exported {
        runtime_version: tag
            .runtime_version
            .clone()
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
    let dir = prepare(login, b).map_err(|e| Refusal::io("binding", e))?;
    conversation(&dir, &tag.id)
        .and_then(|file| write(&file, &data))
        .and_then(|()| write_tag(&dir, &tag))
        .map_err(|e| Refusal::io("saving conversation", e))?;
    Ok(tag)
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
    if std::fs::symlink_metadata(&dir).is_err() {
        return Ok(false);
    }
    let tag = read_tag(&dir);
    let mark = local(login, forgotten_mark(login, b).strip_prefix(login).unwrap())?;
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
