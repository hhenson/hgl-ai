//! One binding is one CLI home (`HOME = <binding>`, `KIMI_CODE_HOME = <binding>/.kimi-code`).
//! Only the selected session travels.
//!
//! Kimi Code 2.8.1 keeps a session as a directory, `sessions/<workspace>/<id>/`, with its
//! metadata in `state.json` and each agent's record in `agents/<name>/wire.jsonl`
//! (`packages/agent-core-v2`). It finds a session by its id in any workspace, and goes on
//! with it only in the working directory that `state.json` names ([`resume`]). Its indexes
//! (`session_index.jsonl`, `database/`) are derived and stay behind.
//!
//! The levels of a handover await #2450 on the real CLI.

mod bundle;
pub(super) mod transaction;

use super::{auth, kept};
use chrono::{DateTime, NaiveDateTime, Utc};
use hgl_ai_kit::adaptor::{
    binding::{Binding, model_ok},
    login::{self, private_dir},
    stamp::sha256_hex,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{
    fs,
    io::{self, BufRead, Read, Write},
    ops::Deref,
    os::{
        fd::{AsFd, OwnedFd},
        unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt},
    },
    path::{Path, PathBuf},
    time::Duration,
};

pub const TAG: &str = "hgl-session.json";
/// What turns saved and could not clear from the forgotten record: an empty
/// file for each name and id, by its digest, until a command clears them there.
const SAVED: &str = ".hgl-saved";
/// The forgotten record as `where` found it, for a confined turn, which cannot
/// read the record itself.
const CARRIED: &str = ".hgl-forgotten";
/// In a binding whose copy of the login a command has put right. A run needs it to begin. It
/// goes when the login is signed out or changed while a run holds the binding. That it is
/// there proves nothing to the adaptor, since a turn can write it: see `renewal`.
const READY: &str = ".hgl-ready";
/// The most of a session tag read or written (#2735).
pub(super) const MAX_TAG: u64 = 4096;
/// Maximum size of a session bundle.
pub const MAX_BUNDLE: u64 = 256 << 20;

const SESSIONS: &str = ".kimi-code/sessions";
/// The most of a session's metadata read.
const MAX_STATE: u64 = 16 << 20;
/// A session's metadata: without it the CLI knows no session.
const STATE: &str = "state.json";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Tag {
    pub name: String,
    pub id: String,
    pub model: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub runtime_version: Option<String>,
}

impl Tag {
    fn is(&self, entry: &str) -> bool {
        entry == self.name || entry == self.id
    }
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

    fn io(what: &str, e: impl std::fmt::Display) -> Self {
        Refusal {
            code: None,
            error: format!("{what}: {e}"),
        }
    }
}

/// A session id as Kimi writes it (v2 `crates/seats/src/adapter/kimi.rs`):
/// 1 to 128 ASCII letters, digits, `_` and `-`.
pub fn id_ok(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 128
        && id
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || b"_-".contains(&c))
}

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

fn binding_path(login: &Path, path: PathBuf) -> io::Result<PathBuf> {
    local(login, path.strip_prefix(login).unwrap())
}

pub(super) fn directory(login: &Path, b: &Binding) -> io::Result<PathBuf> {
    binding_path(login, login::binding_dir(login, b))
}

/// A binding's directory, held by one command at a time (#2801).
pub struct Held {
    dir: PathBuf,
    lock: Lock,
    _beside: Option<Lock>,
}

impl Deref for Held {
    type Target = Path;
    fn deref(&self) -> &Path {
        &self.dir
    }
}

impl Held {
    fn is_there(&self) -> io::Result<bool> {
        let mine = self.lock.0.metadata()?;
        match self.dir.symlink_metadata() {
            Ok(now) => Ok((now.dev(), now.ino()) == (mine.dev(), mine.ino())),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
            Err(e) => Err(e),
        }
    }

    fn check(&self) -> io::Result<()> {
        if self.is_there()? {
            return Ok(());
        }
        Err(io::Error::other("the binding's directory was replaced"))
    }

    fn write(&self, name: &str, bytes: &[u8]) -> io::Result<()> {
        self.check()?;
        write_at(&self.lock.0, name, bytes)?;
        self.check()
    }

    fn write_over(&self, name: &str, bytes: &[u8]) -> io::Result<()> {
        match self.write(name, bytes) {
            Err(e) if e.kind() == io::ErrorKind::IsADirectory => {
                self.move_aside(name)?;
                self.write(name, bytes)
            }
            written => written,
        }
    }

    fn move_aside(&self, name: &str) -> io::Result<()> {
        let aside = format!("{name}.{}", uuid::Uuid::new_v4());
        Ok(rustix::fs::renameat(
            &self.lock.0,
            name,
            &self.lock.0,
            aside,
        )?)
    }

    fn note_saved(&self, tag: &Tag) -> io::Result<()> {
        use rustix::{
            fs::{Mode, OFlags, chmodat, fchmod, mkdirat, openat},
            io::Errno,
        };
        let at = &self.lock.0;
        let open = || match mkdirat(at, SAVED, Mode::RWXU) {
            Ok(()) | Err(Errno::EXIST) => openat(at, SAVED, DIR, Mode::empty()),
            Err(e) => Err(e),
        };
        self.check()?;
        let notes = match open() {
            Err(Errno::ACCESS) => {
                chmodat(at, SAVED, Mode::RWXU, rustix::fs::AtFlags::empty())?;
                open()?
            }
            Err(Errno::LOOP | Errno::NOTDIR) => {
                self.move_aside(SAVED)?;
                open()?
            }
            notes => notes?,
        };
        fchmod(&notes, Mode::RWXU)?;
        let new = OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::CLOEXEC;
        for entry in [&tag.name, &tag.id] {
            match openat(&notes, note(entry), new, Mode::RUSR | Mode::WUSR) {
                Ok(_) | Err(Errno::EXIST) => {}
                Err(e) => return Err(e.into()),
            }
        }
        self.check()
    }

    fn is_saved(&self, entry: &str) -> bool {
        local(self, &Path::new(SAVED).join(note(entry))).is_ok_and(|p| p.symlink_metadata().is_ok())
    }

    /// Keep a run's capture, as `captures/<uuid>.json`, mode 0600, no links (#2816).
    pub fn write_capture(&self, bytes: &[u8]) -> io::Result<PathBuf> {
        use rustix::{
            fs::{Mode, mkdirat, openat},
            io::Errno,
        };
        const CAPTURES: &str = "captures";
        self.check()?;
        match mkdirat(&self.lock.0, CAPTURES, Mode::RWXU) {
            Ok(()) | Err(Errno::EXIST) => {}
            Err(e) => return Err(e.into()),
        }
        let captures = openat(&self.lock.0, CAPTURES, DIR, Mode::empty())?;
        let name = format!("{}.json", uuid::Uuid::new_v4());
        write_at(&captures, &name, bytes)?;
        self.check()?;
        Ok(self.dir.join(CAPTURES).join(name))
    }
}

fn note(entry: &str) -> String {
    sha256_hex(entry.as_bytes())
}

const DIR: rustix::fs::OFlags = rustix::fs::OFlags::RDONLY
    .union(rustix::fs::OFlags::DIRECTORY)
    .union(rustix::fs::OFlags::NOFOLLOW)
    .union(rustix::fs::OFlags::CLOEXEC);

fn write_at(at: impl AsFd, name: &str, bytes: &[u8]) -> io::Result<()> {
    use rustix::fs::{AtFlags, Mode, OFlags, openat, renameat, unlinkat};
    const NEW: OFlags = OFlags::WRONLY
        .union(OFlags::CREATE)
        .union(OFlags::EXCL)
        .union(OFlags::NOFOLLOW)
        .union(OFlags::CLOEXEC);
    let at = at.as_fd();
    let tmp = format!(".{name}.{}", uuid::Uuid::new_v4());
    let mut file = fs::File::from(openat(at, &tmp, NEW, Mode::RUSR | Mode::WUSR)?);
    let written = file
        .write_all(bytes)
        .and_then(|()| Ok(renameat(at, &tmp, at, name)?));
    if written.is_err() {
        let _ = unlinkat(at, &tmp, AtFlags::empty());
    }
    written
}

pub struct Lock(fs::File);

impl Lock {
    fn new(file: fs::File) -> io::Result<Self> {
        file.try_lock().map_err(|e| match e {
            fs::TryLockError::WouldBlock => {
                io::Error::other("the binding is in use by another command")
            }
            fs::TryLockError::Error(e) => e,
        })?;
        Ok(Lock(file))
    }

    pub(super) fn wait(file: fs::File) -> io::Result<Self> {
        file.lock()?;
        Ok(Lock(file))
    }
}

pub(super) fn open_lock(file: &Path) -> io::Result<fs::File> {
    super::renewal::lock_file(file, true)
}

impl Drop for Lock {
    fn drop(&mut self) {
        let _ = self.0.unlock();
    }
}

fn lock_beside(login: &Path, b: &Binding) -> io::Result<Option<Lock>> {
    let file = binding_path(login, login.join("sessions/.locks").join(b.key()))?;
    let locks = file.parent().unwrap();
    match private_dir(locks).and_then(|()| open_lock(&file)) {
        Err(e) if kept_out(&e, || locks.symlink_metadata().map(drop)) => Ok(None),
        file => Lock::new(file?).map(Some),
    }
}

fn kept_out(e: &io::Error, look: impl FnOnce() -> io::Result<()>) -> bool {
    let denied = |e: &io::Error| e.kind() == io::ErrorKind::PermissionDenied;
    denied(e) || e.kind() == io::ErrorKind::AlreadyExists && look().is_err_and(|e| denied(&e))
}

fn usable(dir: &Path) -> io::Result<()> {
    let meta = dir.symlink_metadata()?;
    if meta.is_dir() && meta.mode() & 0o700 != 0o700 {
        fs::set_permissions(dir, fs::Permissions::from_mode(meta.mode() & 0o777 | 0o700))?;
    }
    Ok(())
}

fn hold_dir(
    dir: &Path,
    beside: &mut Option<Lock>,
    mut opened: impl FnMut(),
) -> io::Result<Option<Held>> {
    let open = || {
        fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
            .open(dir)
    };
    loop {
        let file = match open() {
            Err(e) if e.kind() == io::ErrorKind::PermissionDenied => {
                usable(dir)?;
                open()
            }
            file => file,
        };
        let file = match file {
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
            file => file?,
        };
        opened();
        let held = Held {
            dir: dir.into(),
            lock: Lock::new(file)?,
            _beside: None,
        };
        if held.is_there()? {
            usable(dir)?;
            return Ok(Some(Held {
                _beside: beside.take(),
                ..held
            }));
        }
    }
}

/// A binding held by one command, whether or not it has a directory yet.
pub struct Claim {
    dir: PathBuf,
    beside: Option<Lock>,
    held: Option<Held>,
}

impl Claim {
    pub fn held(&self) -> Option<&Held> {
        self.held.as_ref()
    }

    pub fn make(mut self) -> io::Result<Held> {
        loop {
            if let Some(held) = self.held {
                return Ok(held);
            }
            private_dir(&self.dir)?;
            self.held = hold_dir(&self.dir, &mut self.beside, || {})?;
        }
    }
}

pub fn claim(login: &Path, b: &Binding) -> io::Result<Claim> {
    let dir = directory(login, b)?;
    let mut beside = lock_beside(login, b)?;
    let held = hold_dir(&dir, &mut beside, || {})?;
    Ok(Claim { dir, beside, held })
}

fn hold(login: &Path, b: &Binding) -> io::Result<Option<Held>> {
    Ok(claim(login, b)?.held)
}

fn ensure_dirs(dir: &Path) -> io::Result<()> {
    for rel in [
        Path::new(SESSIONS),
        &Path::new(auth::NATIVE).join(auth::CREDENTIALS_DIR),
    ] {
        let mut path = dir.to_owned();
        for name in rel {
            path = local(&path, Path::new(name))?;
            private_dir(&path)?;
            usable(&path)?;
        }
    }
    Ok(())
}

/// Make a held binding ready for a turn.
pub fn ready(held: Held) -> io::Result<Held> {
    transaction::check(&held)?;
    ensure_dirs(&held)?;
    Ok(held)
}

pub fn prepare(login: &Path, b: &Binding) -> io::Result<Held> {
    ready(claim(login, b)?.make()?)
}

/// The directory `relative` of a binding, opened without following a link.
fn open_dir_chain(dir: &Path, relative: &Path) -> io::Result<Option<OwnedFd>> {
    use rustix::{
        fs::{CWD, Mode, openat},
        io::Errno,
    };
    let open = |at: Option<&OwnedFd>, name: &Path| match at {
        Some(fd) => openat(fd, name, DIR, Mode::empty()),
        None => openat(CWD, name, DIR, Mode::empty()),
    };
    let mut fd = None;
    for name in std::iter::once(dir).chain(relative.iter().map(Path::new)) {
        fd = Some(match open(fd.as_ref(), name) {
            Ok(fd) => fd,
            Err(Errno::NOENT) => return Ok(None),
            Err(Errno::LOOP | Errno::NOTDIR) => {
                return Err(io::Error::other("redirected session path"));
            }
            Err(e) => return Err(e.into()),
        });
    }
    Ok(fd)
}

fn credentials(dir: &Path) -> io::Result<Option<OwnedFd>> {
    open_dir_chain(dir, &Path::new(auth::NATIVE).join(auth::CREDENTIALS_DIR))
}

/// The binding's copy of the credential `file`, where it can be read.
pub(super) fn read_credential(dir: &Path, file: &str) -> Option<Vec<u8>> {
    find_credential(dir, file).ok().flatten()
}

/// The same, with a failure told apart from a credential that is not there. What a turn put
/// in its place, as a link, is none.
pub(super) fn find_credential(dir: &Path, file: &str) -> io::Result<Option<Vec<u8>>> {
    find_native(dir, Path::new(auth::CREDENTIALS_DIR), file)
}

/// The binding's `config.toml`.
pub(super) fn read_config(dir: &Path) -> Option<Vec<u8>> {
    find_native(dir, Path::new(""), auth::CONFIG_FILE).ok()?
}

fn find_native(dir: &Path, relative: &Path, file: &str) -> io::Result<Option<Vec<u8>>> {
    use rustix::{
        fs::{Mode, OFlags, openat},
        io::Errno,
    };
    const MOST: u64 = 256 * 1024;
    let relative = Path::new(auth::NATIVE).join(relative);
    let at = match open_dir_chain(dir, &relative) {
        Ok(Some(at)) => at,
        Ok(None) => return Ok(None),
        // Redirected: nothing there is the CLI's.
        Err(e) if e.raw_os_error().is_none() => return Ok(None),
        Err(e) => return Err(e),
    };
    let flags = OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC;
    let opened = match openat(&at, file, flags, Mode::empty()) {
        Ok(opened) => fs::File::from(opened),
        Err(Errno::NOENT | Errno::LOOP | Errno::NXIO) => return Ok(None),
        Err(e) => return Err(e.into()),
    };
    let meta = opened.metadata()?;
    if !meta.is_file() || meta.nlink() != 1 || meta.len() > MOST {
        return Ok(None);
    }
    let mut bytes = Vec::new();
    opened.take(MOST).read_to_end(&mut bytes)?;
    Ok(Some(bytes))
}

/// Hold the binding's directory `dir` while its copy of the login is replaced. An error
/// while a run uses it, `None` where it is gone.
pub(super) fn hold_path(dir: &Path) -> io::Result<Option<Held>> {
    hold_dir(dir, &mut None, || {})
}

/// Whether a run may begin with the copy of the login in the binding. Any doubt is a no.
pub(super) fn is_ready(dir: &Path) -> bool {
    open_session_file(&dir.join(READY)).is_ok()
}

pub(super) fn make_ready(dir: &Held) -> io::Result<()> {
    dir.write_over(READY, b"")
}

/// No run begins there until [`make_ready`]. One can be using it now.
pub(super) fn end_ready(dir: &Path) -> io::Result<()> {
    transaction::remove(&dir.join(READY))
}

/// Give the held binding back what a turn took of the permissions on its credential `file`
/// and the directories above. No link is followed, and only a file of this name alone is
/// touched: no run is there to change it in between.
pub(super) fn restore_access(dir: &Held, file: &str) -> io::Result<()> {
    use rustix::{
        fs::{AtFlags, FileType, Mode, fchmod, openat, statat},
        io::Errno,
    };
    let mut at = dir.lock.0.as_fd().try_clone_to_owned()?;
    for name in [auth::NATIVE, auth::CREDENTIALS_DIR] {
        let open = || openat(&at, name, DIR, Mode::empty());
        let next = match open() {
            Err(Errno::ACCESS) => {
                open_up_at(&at, name.as_ref(), 0o700)?;
                open()
            }
            opened => opened,
        };
        at = match next {
            Err(Errno::NOENT | Errno::LOOP | Errno::NOTDIR) => return Ok(()),
            next => next?,
        };
        fchmod(&at, Mode::RWXU)?;
    }
    match statat(&at, file, AtFlags::SYMLINK_NOFOLLOW) {
        Err(Errno::NOENT) => Ok(()),
        Err(e) => Err(e.into()),
        Ok(stat)
            if FileType::from_raw_mode(stat.st_mode as _) == FileType::RegularFile
                && stat.st_nlink == 1
                && !Mode::from_raw_mode(stat.st_mode as _).contains(Mode::RUSR | Mode::WUSR) =>
        {
            open_up_at(&at, file.as_ref(), 0o600)
        }
        Ok(_) => Ok(()),
    }
}

/// Write `name` in the directory `at` in one step, over whatever a turn put there.
fn put_at(at: &OwnedFd, name: &str, bytes: &[u8]) -> io::Result<()> {
    match write_at(at, name, bytes) {
        Err(e) if e.kind() == io::ErrorKind::IsADirectory => {
            let aside = format!("{name}.{}", uuid::Uuid::new_v4());
            rustix::fs::renameat(at, name, at, aside)?;
            write_at(at, name, bytes)
        }
        written => written,
    }
}

/// The name that a credential `file` has after an exchange took it out.
pub(super) fn exchanged(file: &str) -> String {
    format!(".{file}.hgl")
}

/// Give a binding, which a CLI may be using, a new copy of its credential `file`. What that
/// was at this very moment is then under the name [`exchanged`]. `Unsupported`: the file
/// system cannot do that, and nothing is changed.
pub(super) fn exchange_credential(dir: &Path, file: &str, bytes: &[u8]) -> io::Result<()> {
    use rustix::{
        fs::{RenameFlags, renameat_with},
        io::Errno,
    };
    if read_credential(dir, file).is_some_and(|now| now == bytes) {
        return Ok(());
    }
    let missing = || io::Error::from(io::ErrorKind::NotFound);
    let at = credentials(dir)?.ok_or_else(missing)?;
    let part = exchanged(file);
    put_at(&at, &part, bytes)?;
    match renameat_with(&at, &part, &at, file, RenameFlags::EXCHANGE) {
        Ok(()) => Ok(()),
        Err(Errno::INVAL | Errno::NOSYS | Errno::NOTSUP) => {
            drop_exchanged(dir, file)?;
            Err(io::ErrorKind::Unsupported.into())
        }
        Err(e) => Err(e.into()),
    }
}

/// Remove what an exchange took out.
pub(super) fn drop_exchanged(dir: &Path, file: &str) -> io::Result<()> {
    use rustix::{
        fs::{AtFlags, unlinkat},
        io::Errno,
    };
    match credentials(dir).map(|at| at.map(|at| unlinkat(&at, exchanged(file), AtFlags::empty()))) {
        Ok(Some(Err(e))) if e != Errno::NOENT => Err(e.into()),
        // One that a turn redirected gets no copy either.
        _ => Ok(()),
    }
}

/// Give a binding its copy of the login: the configuration, the credential's name and the
/// credential. No other credential stays there, and with `None` no configuration either
/// (#2806). A file that the CLI wrote in their place goes (#2794), a link is not followed.
pub(super) fn place_login(dir: &Path, login: Option<(&[u8], &str, &[u8])>) -> io::Result<()> {
    use rustix::{
        fs::{AtFlags, Dir, unlinkat},
        io::Errno,
    };
    let kimi = open_dir_chain(dir, Path::new(auth::NATIVE))?;
    let credentials = credentials(dir)?;
    if let Some(at) = &credentials {
        let mut stale = Vec::new();
        for entry in Dir::read_from(at)? {
            let entry = entry?;
            let Ok(name) = entry.file_name().to_str() else {
                continue;
            };
            let credential = name.ends_with(".json") || name.ends_with(".json.hgl");
            if credential && login.is_none_or(|(_, file, _)| name != file) {
                stale.push(name.to_owned());
            }
        }
        for name in stale {
            unlinkat(at, &name, AtFlags::empty())?;
        }
    }
    let missing = || io::Error::from(io::ErrorKind::NotFound);
    match login {
        Some((config, file, credential)) => {
            put_at(credentials.as_ref().ok_or_else(missing)?, file, credential)?;
            put_at(
                kimi.as_ref().ok_or_else(missing)?,
                auth::CONFIG_FILE,
                config,
            )
        }
        None => match kimi.map(|at| unlinkat(&at, auth::CONFIG_FILE, AtFlags::empty())) {
            None | Some(Ok(()) | Err(Errno::NOENT)) => Ok(()),
            Some(Err(e)) => Err(e.into()),
        },
    }
}

fn open_session_file(file: &Path) -> io::Result<fs::File> {
    let file = fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(file)?;
    let meta = file.metadata()?;
    if !meta.is_file() || meta.nlink() != 1 {
        return Err(io::Error::other("invalid session file"));
    }
    Ok(file)
}

pub(super) fn read(file: &Path, max: u64) -> io::Result<Vec<u8>> {
    let mut bytes = Vec::new();
    open_session_file(file)?
        .take(max + 1)
        .read_to_end(&mut bytes)?;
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

fn read_tag(file: &Path, b: &Binding) -> Option<Tag> {
    let tag: Tag = serde_json::from_slice(&read(file, MAX_TAG).ok()?).ok()?;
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

/// A workspace's directory name as the CLI writes it: `wd_<slug>_<hash>` or `wm_<uuid>`.
fn workspace_ok(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 128
        && !name.starts_with('.')
        && name
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || b"._-".contains(&c))
}

/// The directory of a session at `place`, `<workspace>/<id>`.
fn session_dir(dir: &Path, place: &str) -> io::Result<PathBuf> {
    let ok = place
        .split_once('/')
        .is_some_and(|(workspace, id)| workspace_ok(workspace) && id_ok(id));
    if !ok {
        return Err(io::Error::other("invalid session id"));
    }
    local(&local(dir, Path::new(SESSIONS))?, Path::new(place))
}

/// The places of session `id` in the binding, in order.
fn places(dir: &Path, id: &str) -> Vec<String> {
    let found = local(dir, Path::new(SESSIONS)).and_then(fs::read_dir);
    let mut places: Vec<_> = found
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|entry| Some(format!("{}/{id}", entry.file_name().to_str()?)))
        .filter(|place| {
            session_dir(dir, place).is_ok_and(|p| {
                p.join(STATE)
                    .symlink_metadata()
                    .is_ok_and(|m| m.is_file() && m.nlink() == 1 && m.len() > 0)
            })
        })
        .collect();
    places.sort();
    places
}

fn selected(dir: &Path, b: &Binding, session: &str) -> Result<Tag, Refusal> {
    transaction::check(dir).map_err(|e| Refusal::io("session", e))?;
    read_tag(&dir.join(TAG), b)
        .filter(|t| (t.id == session || t.name == session) && !places(dir, &t.id).is_empty())
        .ok_or_else(|| Refusal::new("no-session", "not a session of this binding"))
}

fn hold_session(login: &Path, b: &Binding, session: &str) -> Result<(Held, Tag), Refusal> {
    let refused = |dir: Option<&Held>, e| {
        if is_forgotten(login, b, dir, session) {
            Refusal::new("forgotten", "the session was forgotten")
        } else {
            e
        }
    };
    let mut claim = claim(login, b).map_err(|e| Refusal::io("binding", e))?;
    let Some(dir) = claim.held.take() else {
        let none = Refusal::new("no-session", "not a session of this binding");
        return Err(refused(None, none));
    };
    settle(login, b, &dir);
    match selected(&dir, b, session) {
        Ok(tag) => Ok((dir, tag)),
        Err(e) => Err(refused(Some(&dir), e)),
    }
}

fn is_forgotten(login: &Path, b: &Binding, dir: Option<&Held>, session: &str) -> bool {
    if dir.is_some_and(|dir| dir.is_saved(session)) {
        return false;
    }
    let record = binding_path(login, login::forgotten_mark(login, b))
        .and_then(|mark| open_session_file(&mark));
    match (record, dir) {
        (Ok(record), _) => has_line(record, session).unwrap_or(false),
        (Err(e), Some(dir)) if e.kind() == io::ErrorKind::PermissionDenied => {
            open_session_file(&dir.join(CARRIED))
                .and_then(|copy| has_line(copy, session))
                .unwrap_or(false)
        }
        _ => false,
    }
}

fn has_line(text: impl Read, wanted: &str) -> io::Result<bool> {
    let wanted = wanted.as_bytes();
    let mut text = io::BufReader::new(text);
    let mut same = Some(0);
    loop {
        let bytes = text.fill_buf()?;
        if bytes.is_empty() {
            return Ok(same == Some(wanted.len()));
        }
        for byte in bytes {
            if *byte != b'\n' {
                same = same.filter(|n| wanted.get(*n) == Some(byte)).map(|n| n + 1);
            } else if same == Some(wanted.len()) {
                return Ok(true);
            } else {
                same = Some(0);
            }
        }
        let read = bytes.len();
        text.consume(read);
    }
}

fn read_record(login: &Path, b: &Binding) -> io::Result<String> {
    io::read_to_string(open_session_file(&binding_path(
        login,
        login::forgotten_mark(login, b),
    )?)?)
}

pub fn carry_forgotten(login: &Path, b: &Binding, dir: &Held) {
    let carried =
        transaction::remove(&dir.join(CARRIED)).and_then(|()| match read_record(login, b) {
            Ok(text) => dir.write(CARRIED, text.as_bytes()),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(e),
        });
    if let Err(e) = carried {
        tracing::warn!("carrying the forgotten record: {e}");
    }
}

pub fn carry_settings(dir: &Held, root: &Path) {
    let carried = match read(&root.join(kept::FILE), MAX_TAG) {
        Ok(bytes) => dir.write_over(kept::FILE, &bytes),
        Err(e) if e.kind() == io::ErrorKind::NotFound => transaction::remove(&dir.join(kept::FILE)),
        Err(e) => Err(e),
    };
    if let Err(e) = carried {
        tracing::warn!("carrying the settings: {e}");
    }
}

/// The held binding and the id of its `session`, to continue it in `cwd`. The CLI refuses
/// one whose metadata names another directory, so that is set to `cwd` first.
pub fn resume(
    login: &Path,
    b: &Binding,
    session: &str,
    model: &str,
    cwd: &Path,
) -> Result<(Held, String), Refusal> {
    let (held, tag) = hold_session(login, b, session)?;
    if tag.model != model {
        return Err(Refusal::new("no-session", "wrong model for this binding"));
    }
    for place in places(&held, &tag.id) {
        session_dir(&held, &place)
            .and_then(|dir| move_to(&dir, cwd))
            .map_err(|e| Refusal::io("the session's directory", e))?;
    }
    Ok((held, tag.id))
}

/// Have the metadata of the session in `dir` name `cwd` and the places of its agents.
fn move_to(dir: &Path, cwd: &Path) -> io::Result<()> {
    let file = dir.join(STATE);
    let old = read(&file, MAX_STATE)?;
    let mut state: Value = serde_json::from_slice(&old)?;
    let Some(fields) = state.as_object_mut() else {
        return Err(io::Error::other("the session's metadata is no object"));
    };
    let mut changed = false;
    let mut set = |at: &mut Value, to: Value| {
        changed |= *at != to;
        *at = to;
    };
    // Earlier forms of the metadata have the directory under this name.
    let key = if fields.contains_key("cwd") || !fields.contains_key("workDir") {
        "cwd"
    } else {
        "workDir"
    };
    set(
        fields.entry(key).or_insert(Value::Null),
        cwd.to_string_lossy().into(),
    );
    if let Some(agents) = fields.get_mut("agents").and_then(Value::as_object_mut) {
        for (name, agent) in agents {
            if let Some(home) = agent.get_mut("homedir") {
                set(home, dir.join("agents").join(name).to_string_lossy().into());
            }
        }
    }
    if changed {
        write(&file, &serde_json::to_vec_pretty(&state)?)?;
    }
    Ok(())
}

pub struct Exported {
    pub tag: Tag,
    pub runtime_version: String,
    pub bytes: u64,
    pub sha256: String,
}

/// Write the binding's session to `out`, its files in one ([`bundle`]). Nothing of the
/// session changes.
pub fn export(login: &Path, b: &Binding, session: &str, out: &Path) -> Result<Exported, Refusal> {
    let (dir, tag) = hold_session(login, b, session)?;
    let place = places(&dir, &tag.id)
        .into_iter()
        .next()
        .ok_or_else(|| Refusal::new("no-session", "not a session of this binding"))?;
    let bytes = session_dir(&dir, &place)
        .and_then(|from| bundle::pack(&from, &place))
        .map_err(|e| Refusal::io("reading session", e))?;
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

/// What the tags of a bundle say of its session.
pub struct Origin<'a> {
    pub model: &'a str,
    pub version: &'a str,
}

/// Import the bundle `bytes`, exported under `tags`, into
/// the binding's directory under `login`, at `level`, for `model`.
pub fn import(
    login: &Path,
    b: &Binding,
    bytes: &[u8],
    level: Level,
    tags: Origin,
    model: &str,
    now: DateTime<Utc>,
) -> Result<Tag, Refusal> {
    let bad = |why: String| Refusal::new("bad-bundle", why);
    let old = bundle::unpack(bytes).map_err(bad)?;
    let (id, new) = match level {
        Level::Full if model != tags.model => {
            return Err(Refusal::new(
                "not-accepted",
                "full keeps the session's model; another model is a replay",
            ));
        }
        Level::Full => (old.id().to_owned(), old),
        Level::Replay => {
            let id = format!("session_{}", uuid::Uuid::new_v4());
            let new = old.replay(&id, now).map_err(bad)?;
            (id, new)
        }
    };
    let tag = Tag {
        name: b.session_name(model),
        id,
        model: model.into(),
        runtime_version: Some(tags.version.into()),
    };
    // Check the encoded size before modifying the binding (#2735).
    let encoded = encode_tag(&tag).map_err(|e| Refusal::new("not-accepted", e.to_string()))?;
    let saving = |e: io::Error| Refusal::io("saving session", e);
    let dir = claim(login, b).and_then(Claim::make).map_err(saving)?;
    ensure_dirs(&dir).map_err(saving)?;
    transaction::recover(&dir).map_err(saving)?;
    let mark = updated_record(login, b, |entry| tag.is(entry))
        .map_err(|e| Refusal::io("the forgotten mark", e))?;
    let record = mark.as_ref().map_or(&[][..], |(_, text)| text.as_bytes());
    let older = places(&dir, &tag.id);
    let staged = tempfile::tempdir_in(&*dir).map_err(saving)?;
    let session = staged.path().join("session");
    new.write_to(&session).map_err(saving)?;
    transaction::install(
        &dir,
        &new.place,
        &session,
        &encoded,
        record,
        |flag| match &mark {
            Some((path, _)) => fs::rename(flag, path),
            None => fs::remove_file(flag),
        },
    )
    .map_err(saving)?;
    // One copy of a session in a binding.
    for place in older.iter().filter(|place| **place != new.place) {
        if let Err(e) = session_dir(&dir, place).and_then(|old| transaction::remove(&old)) {
            tracing::warn!("an older copy of the session: {e}");
        }
    }
    Ok(tag)
}

/// Save the turn's session: its tag, and that it is no longer forgotten (#2803).
pub fn save(login: &Path, b: &Binding, dir: &Held, tag: &Tag) -> io::Result<()> {
    let encoded = encode_tag(tag)?;
    dir.write(TAG, &encoded)?;
    if let Err(e) = clear_forgotten(login, b, |entry| tag.is(entry)) {
        if e.kind() != io::ErrorKind::PermissionDenied {
            tracing::warn!("clearing the forgotten mark: {e}");
        }
        dir.note_saved(tag)
            .map_err(|e| io::Error::other(format!("noting that it is not forgotten: {e}")))?;
    }
    Ok(())
}

pub fn settle(login: &Path, b: &Binding, dir: &Held) {
    let notes = dir.join(SAVED);
    if !notes.symlink_metadata().is_ok_and(|m| m.is_dir()) {
        return;
    }
    let settled = usable(&notes)
        .and_then(|()| clear_forgotten(login, b, |entry| dir.is_saved(entry)))
        .and_then(|()| transaction::remove(&notes));
    match settled {
        Err(e) if e.kind() != io::ErrorKind::PermissionDenied => {
            tracing::warn!("clearing the forgotten mark: {e}");
        }
        _ => {}
    }
}

fn clear_forgotten(login: &Path, b: &Binding, saved: impl Fn(&str) -> bool) -> io::Result<()> {
    match updated_record(login, b, saved)? {
        Some((mark, text)) => write(&mark, text.as_bytes()),
        None => Ok(()),
    }
}

fn updated_record(
    login: &Path,
    b: &Binding,
    saved: impl Fn(&str) -> bool,
) -> io::Result<Option<(PathBuf, String)>> {
    let mark = binding_path(login, login::forgotten_mark(login, b))?;
    let text = match open_session_file(&mark).and_then(io::read_to_string) {
        Ok(text) => text,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e),
    };
    let kept: String = text
        .lines()
        .filter(|l| !saved(l))
        .map(|l| format!("{l}\n"))
        .collect();
    if kept == text {
        return Ok(None);
    }
    Ok(Some((mark, kept)))
}

fn ended_dir(login: &Path) -> io::Result<PathBuf> {
    local(login, Path::new("sessions/.ended"))
}

const ENDED: &str = "%Y%m%dT%H%M%S%3fZ";

fn lock_ended(login: &Path) -> io::Result<Lock> {
    let file = local(login, Path::new("sessions/.locks/.ended"))?;
    private_dir(file.parent().unwrap())?;
    Lock::wait(open_lock(&file)?)
}

/// Do `make` with `<parent>/<binding>.<end>`, or with a free name like that.
fn with_free_name(
    parent: &Path,
    binding: &str,
    end: &str,
    make: impl Fn(&Path) -> io::Result<()>,
) -> io::Result<PathBuf> {
    let mut to = parent.join(format!("{binding}.{end}"));
    let mut n = 1;
    loop {
        match make(&to) {
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
                n += 1;
                to = parent.join(format!("{binding}.again-{n}.{end}"));
            }
            made => return made.map(|()| to),
        }
    }
}

/// Clean what was moved to [`ENDING`] and publish it in `.ended`, also what a stopped
/// command left there. No turn can write in either. The caller holds [`lock_ended`].
fn publish_ending(login: &Path) -> io::Result<()> {
    let ending = match fs::read_dir(local(login, Path::new(ENDING))?) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
        ending => ending?,
    };
    let ended = ended_dir(login)?;
    for entry in ending {
        let path = entry?.path();
        let name = path.file_name().and_then(|name| name.to_str());
        let Some((binding, end)) = name.and_then(|name| name.rsplit_once('.')) else {
            continue;
        };
        // A link could lead a reader to what it must not see.
        if !path.symlink_metadata()?.is_dir() || !only_files(&path)? {
            transaction::remove(&path)?;
            continue;
        }
        private_dir(&ended)?;
        with_free_name(&ended, binding, end, |to| {
            // Under the lock nobody else makes it.
            match to.symlink_metadata() {
                Ok(_) => Err(io::ErrorKind::AlreadyExists.into()),
                Err(_) => fs::rename(&path, to),
            }
        })?;
    }
    Ok(())
}

/// Give `name` in `at` the permissions `mode`. A link there is not followed.
fn open_up_at(at: &OwnedFd, name: &std::ffi::OsStr, mode: libc::mode_t) -> io::Result<()> {
    use std::os::{fd::AsRawFd as _, unix::ffi::OsStrExt as _};
    let name = std::ffi::CString::new(name.as_bytes())?;
    // SAFETY: the descriptor is open and the name is a valid C string.
    let done = unsafe {
        libc::fchmodat(
            at.as_raw_fd(),
            name.as_ptr(),
            mode,
            libc::AT_SYMLINK_NOFOLLOW,
        )
    };
    if done == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

/// The CLI's directory of a held binding, whose permissions a turn can have taken.
fn open_native(dir: &Held) -> io::Result<Option<OwnedFd>> {
    use rustix::{
        fs::{Mode, fchmod, openat},
        io::Errno,
    };
    let at = &dir.lock.0;
    let open = || openat(at, auth::NATIVE, DIR, Mode::empty());
    let opened = match open() {
        Err(Errno::ACCESS) => {
            open_up_at(
                &at.as_fd().try_clone_to_owned()?,
                auth::NATIVE.as_ref(),
                0o700,
            )?;
            open()
        }
        opened => opened,
    };
    match opened {
        Err(Errno::NOENT | Errno::LOOP | Errno::NOTDIR) => Ok(None),
        opened => {
            let opened = opened?;
            fchmod(&opened, Mode::RWXU)?;
            Ok(Some(opened))
        }
    }
}

/// Move the CLI's sessions out of the binding, all in one step, so that a stopped command
/// leaves none of them in two places. They are read in `.ended` only once they are clean.
fn keep(login: &Path, dir: &Held, now: DateTime<Utc>) -> io::Result<()> {
    use rustix::{
        fs::{CWD, renameat},
        io::Errno,
    };
    use std::os::unix::fs::DirBuilderExt as _;
    const KEPT: &str = "sessions";
    let _lock = lock_ended(login)?;
    private_dir(&ended_dir(login)?)?;
    publish_ending(login)?;
    let Some(from) = open_native(dir)? else {
        return Ok(());
    };
    let name = dir.file_name().unwrap().to_string_lossy();
    let ending = local(login, Path::new(ENDING))?;
    private_dir(&ending)?;
    let end = now.format(ENDED).to_string();
    let to = with_free_name(&ending, &name, &end, |to| {
        fs::DirBuilder::new().mode(0o700).create(to)
    })?;
    // A directory without its owner's permissions cannot be moved.
    let _ = open_up_at(&from, KEPT.as_ref(), 0o700);
    match renameat(&from, KEPT, CWD, to.join(KEPT)) {
        Ok(()) | Err(Errno::NOENT) => publish_ending(login),
        Err(e) => {
            let _ = fs::remove_dir(&to);
            Err(e.into())
        }
    }
}

/// Remove what is neither a directory nor a file with this one name. Whether any is left.
fn only_files(dir: &Path) -> io::Result<bool> {
    let mut any = false;
    fs::set_permissions(dir, fs::Permissions::from_mode(0o700))?;
    for entry in fs::read_dir(dir)? {
        let path = entry?.path();
        let meta = path.symlink_metadata()?;
        if meta.is_dir() {
            any |= only_files(&path)?;
        } else if meta.is_file() && meta.nlink() == 1 {
            fs::set_permissions(&path, fs::Permissions::from_mode(0o600))?;
            any = true;
        } else {
            fs::remove_file(&path)?;
        }
    }
    Ok(any)
}

pub fn expire(login: &Path, keep: Duration, now: DateTime<Utc>) -> io::Result<()> {
    let is_there = |relative: &str| {
        local(login, Path::new(relative)).is_ok_and(|dir| dir.symlink_metadata().is_ok())
    };
    if !is_there(ENDING) && !is_there("sessions/.ended") {
        return Ok(());
    }
    let _lock = lock_ended(login)?;
    let mut failed = publish_ending(login);
    let entries = match fs::read_dir(ended_dir(login)?) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => return failed,
        entries => entries?,
    };
    for entry in entries {
        let entry = entry?;
        let name = entry.file_name();
        let ended = name
            .to_str()
            .and_then(|n| NaiveDateTime::parse_from_str(n.rsplit('.').next()?, ENDED).ok());
        let age = ended.and_then(|e| (now - e.and_utc()).to_std().ok());
        if age.is_some_and(|age| age >= keep) {
            match transaction::remove(&entry.path()) {
                Err(e) if e.kind() != io::ErrorKind::NotFound => failed = Err(e),
                _ => {}
            }
        }
    }
    failed
}

/// What `forget` moved out of a binding and has not yet cleaned.
pub const ENDING: &str = "sessions/.ending";

#[derive(Debug, Default, PartialEq, Eq)]
pub struct Leftovers {
    pub imports: Vec<String>,
    pub ending: usize,
}

pub fn leftovers(login: &Path) -> io::Result<Leftovers> {
    let entries = |relative: &str| -> io::Result<Vec<fs::DirEntry>> {
        match fs::read_dir(local(login, Path::new(relative))?) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(Vec::new()),
            entries => entries?.collect(),
        }
    };
    let mut found = Leftovers {
        ending: entries(ENDING)?.len(),
        ..Default::default()
    };
    for entry in entries("sessions")? {
        let name = entry.file_name().to_string_lossy().into_owned();
        if name.starts_with('.') || !entry.file_type()?.is_dir() {
            continue;
        }
        let closed = |e: &io::Error| {
            e.kind() == io::ErrorKind::PermissionDenied
                && entry.metadata().is_ok_and(|m| m.mode() & 0o700 != 0o700)
        };
        if transaction::check(&entry.path()).is_err_and(|e| !closed(&e)) {
            found.imports.push(name);
        }
    }
    found.imports.sort();
    Ok(found)
}

/// Forget the binding. `first` is done while no run can use it: an error leaves it there.
pub fn forget(
    login: &Path,
    b: &Binding,
    now: DateTime<Utc>,
    first: impl FnOnce(&Held) -> io::Result<()>,
) -> io::Result<bool> {
    let Some(dir) = hold(login, b)? else {
        return Ok(false);
    };
    first(&dir)?;
    if let Err(e) = transaction::recover(&dir) {
        tracing::warn!("forgetting with an unrecovered import: {e}");
    }
    settle(login, b, &dir);
    let tag = read_tag(&dir.join(TAG), b);
    let mark = binding_path(login, login::forgotten_mark(login, b))?;
    if let Some(parent) = mark.parent() {
        private_dir(parent)?;
    }
    if let Some(tag) = &tag {
        // Only what is missing, or each retry after a failed cleanup adds it (#7901).
        let mut text = match open_session_file(&mark).and_then(io::read_to_string) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => String::new(),
            text => text?,
        };
        let had = text.len();
        for entry in [&tag.name, &tag.id] {
            if !text.lines().any(|line| line == entry) {
                text.push_str(&format!("{entry}\n"));
            }
        }
        if text.len() != had {
            write(&mark, text.as_bytes())?;
        }
    }
    keep(login, &dir, now)?;
    transaction::remove(&dir)?;
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn at_(s: i64) -> DateTime<Utc> {
        let day = DateTime::parse_from_rfc3339("2026-12-23T00:00:00Z").unwrap();
        day.with_timezone(&Utc) + chrono::Duration::seconds(s)
    }

    fn worker(number: u64) -> Binding {
        Binding::from_value(&json!({
            "seat": {"kind": "worker", "role": "impl", "repo": "demo", "issue": 12},
            "number": number,
        }))
        .unwrap()
    }

    /// A session as the CLI keeps it, in the binding `dir`.
    fn session(dir: &Path, id: &str) -> PathBuf {
        let at = dir.join(SESSIONS).join("wd_src_0123456789ab").join(id);
        private_dir(&at.join("agents/main")).unwrap();
        private_dir(&at.join("logs")).unwrap();
        fs::write(at.join("logs/kimi-code.log"), "diagnostics").unwrap();
        fs::write(at.join("image.bin"), [0xff, 0x00, 0x10]).unwrap();
        let state = json!({"id": id, "version": 2, "cwd": "/old/src", "title": "a task",
                           "agents": {"main": {"homedir": "/old/home", "type": "main"}}});
        fs::write(at.join(STATE), state.to_string()).unwrap();
        let text = |text: &str| json!([{"type": "text", "text": text}]);
        let part = |part: Value| {
            json!({"type": "context.append_loop_event", "agentId": "main",
                   "event": {"type": "content.part", "part": part}})
        };
        let wire = [
            json!({"type": "metadata", "protocol_version": "1.5", "created_at": 1}),
            json!({"type": "context.append_message", "message":
                   {"role": "user", "content": text("a reminder"), "toolCalls": [],
                    "origin": {"kind": "injection"}}}),
            json!({"type": "context.append_message", "message":
                   {"role": "user", "content": text("fix it"), "toolCalls": [],
                    "origin": {"kind": "user"}}}),
            part(json!({"type": "think", "think": "private"})),
            json!({"type": "context.append_loop_event", "agentId": "main",
                   "event": {"type": "tool.result", "output": "tool output"}}),
            part(json!({"type": "text", "text": "done"})),
        ];
        let wire: String = wire.iter().map(|line| format!("{line}\n")).collect();
        fs::write(at.join("agents/main/wire.jsonl"), wire).unwrap();
        at
    }

    fn sample_bundle(id: &str) -> Vec<u8> {
        let root = tempfile::tempdir().unwrap();
        let at = session(root.path(), id);
        bundle::pack(&at, &format!("wd_src_0123456789ab/{id}")).unwrap()
    }

    #[test]
    fn export_import_replay_and_forget_keep_transcripts_and_strip_tools() {
        let root = tempfile::tempdir().unwrap();
        let login = root.path();
        let b1 = worker(1);
        let b2 = worker(2);
        let b3 = worker(3);

        let dir = prepare(login, &b1).unwrap();
        let tag = Tag {
            name: b1.session_name("kimi-code/k3.1-pro"),
            id: "sess_1".into(),
            model: "kimi-code/k3.1-pro".into(),
            runtime_version: Some("2.8.1".into()),
        };
        let source = session(&dir, "sess_1");
        save(login, &b1, &dir, &tag).unwrap();
        drop(dir);

        let bundle = login.join("bundle.jsonl");
        let exp = export(login, &b1, &tag.name, &bundle).unwrap();
        assert_eq!(exp.runtime_version, "2.8.1");
        let bytes = fs::read(&bundle).unwrap();
        assert!(!String::from_utf8_lossy(&bytes).contains("diagnostics"));
        assert_eq!(exp.sha256, sha256_hex(&bytes));

        // Full import refuses a different model, accepts the same model.
        assert_eq!(
            import(
                login,
                &b2,
                &bytes,
                Level::Full,
                Origin {
                    model: "kimi-code/k3.1-pro",
                    version: "2.8.1"
                },
                "kimi-code/k3",
                at_(0)
            )
            .unwrap_err()
            .code,
            Some("not-accepted")
        );
        let full = import(
            login,
            &b2,
            &bytes,
            Level::Full,
            Origin {
                model: "kimi-code/k3.1-pro",
                version: "2.8.1",
            },
            "kimi-code/k3.1-pro",
            at_(0),
        )
        .unwrap();
        assert_eq!(full.id, "sess_1");
        assert_eq!(
            resume(
                login,
                &b2,
                &full.name,
                "kimi-code/k3.1-pro",
                Path::new("/new/src")
            )
            .unwrap()
            .1,
            "sess_1"
        );

        let dir2 = directory(login, &b2).unwrap();
        let moved = session_dir(&dir2, &places(&dir2, "sess_1")[0]).unwrap();
        for file in ["agents/main/wire.jsonl", "image.bin"] {
            assert_eq!(
                fs::read(moved.join(file)).unwrap(),
                fs::read(source.join(file)).unwrap()
            );
        }
        // The CLI goes on with a session only where its metadata says that it is.
        let state: Value = serde_json::from_slice(&fs::read(moved.join(STATE)).unwrap()).unwrap();
        assert_eq!(state["cwd"], "/new/src");
        assert_eq!(state["title"], "a task");
        assert_eq!(
            state["agents"]["main"]["homedir"],
            moved.join("agents/main").to_str().unwrap()
        );

        // Item 12 of #2416: replay to another model on the same account.
        let rep = import(
            login,
            &b3,
            &bytes,
            Level::Replay,
            Origin {
                model: "kimi-code/k3.1-pro",
                version: "2.8.1",
            },
            "kimi-code/k3",
            at_(0),
        )
        .unwrap();
        assert_ne!(rep.id, "sess_1");
        assert_eq!(rep.model, "kimi-code/k3");
        let dir3 = directory(login, &b3).unwrap();
        let replayed = fs::read_to_string(
            session_dir(&dir3, &places(&dir3, &rep.id)[0])
                .unwrap()
                .join("agents/main/wire.jsonl"),
        )
        .unwrap();
        assert!(replayed.contains("\"fix it\"") && replayed.contains("\"done\""));
        for left_out in ["private", "tool output", "a reminder"] {
            assert!(!replayed.contains(left_out), "{left_out}");
        }
        assert_eq!(
            resume(login, &b3, &rep.name, "kimi-code/k3", Path::new("/new/src"))
                .unwrap()
                .1,
            rep.id
        );

        // Forget keeps the transcript under .ended and blocks resume/export.
        assert!(forget(login, &b1, at_(0), |_| Ok(())).unwrap());
        assert!(!forget(login, &b1, at_(1), |_| Ok(())).unwrap());
        assert_eq!(
            resume(
                login,
                &b1,
                "sess_1",
                "kimi-code/k3.1-pro",
                Path::new("/new/src")
            )
            .err()
            .unwrap()
            .code,
            Some("forgotten")
        );
        assert_eq!(
            export(login, &b1, "sess_1", &login.join("again"))
                .err()
                .unwrap()
                .code,
            Some("forgotten")
        );
        let ended: Vec<_> = ended_dir(login).unwrap().read_dir().unwrap().collect();
        assert_eq!(ended.len(), 1);
        let kept = ended[0].as_ref().unwrap().path();
        let place = "sessions/wd_src_0123456789ab/sess_1/agents/main/wire.jsonl";
        assert!(kept.join(place).is_file());
        expire(login, Duration::from_secs(10), at_(5)).unwrap();
        assert!(ended_dir(login).unwrap().read_dir().unwrap().count() == 1);
        expire(login, Duration::from_secs(10), at_(10)).unwrap();
        assert!(ended_dir(login).unwrap().read_dir().unwrap().count() == 0);
    }

    /// A binding's copy of the login takes the place of whatever a turn left there, also of
    /// a link out of the binding (#2794), and goes when the login is signed out (#2806).
    #[test]
    fn a_login_is_placed_over_what_a_turn_wrote() {
        let root = tempfile::tempdir().unwrap();
        let outside = root.path().join("outside");
        fs::write(&outside, "another's").unwrap();
        let login = root.path().join("login");
        let dir = prepare(&login, &worker(1)).unwrap();
        let credential = dir.join(".kimi-code/credentials/kimi-code.json");
        let config = dir.join(".kimi-code/config.toml");
        std::os::unix::fs::symlink(&outside, &credential).unwrap();
        private_dir(&config).unwrap();
        fs::write(dir.join(".kimi-code/credentials/old.json"), "{}").unwrap();

        place_login(&dir, Some((b"config", "kimi-code.json", b"copy"))).unwrap();
        assert!(credential.symlink_metadata().unwrap().is_file());
        assert_eq!(fs::read(&credential).unwrap(), b"copy");
        assert_eq!(
            read_credential(&dir, "kimi-code.json").unwrap(),
            b"copy".to_vec()
        );
        assert_eq!(fs::read(&config).unwrap(), b"config");
        assert_eq!(fs::read_to_string(&outside).unwrap(), "another's");
        assert!(!dir.join(".kimi-code/credentials/old.json").exists());

        place_login(&dir, None).unwrap();
        assert!(!credential.exists() && !config.exists());
    }

    /// A turn can link its session to another's files: neither a bundle nor the kept
    /// transcript holds them.
    #[test]
    fn links_in_a_session_are_neither_exported_nor_kept() {
        let root = tempfile::tempdir().unwrap();
        let login = root.path();
        let secret = login.join("secret");
        fs::write(&secret, "not for a reader").unwrap();
        let b = worker(1);
        let dir = prepare(login, &b).unwrap();
        let at = session(&dir, "sess_1");
        std::os::unix::fs::symlink(&secret, at.join("link")).unwrap();
        fs::hard_link(&secret, at.join("second-name")).unwrap();
        let bundle = bundle::pack(&at, "wd_src_0123456789ab/sess_1").unwrap();
        assert!(!String::from_utf8_lossy(&bundle).contains("not for a reader"));
        drop(dir);
        assert!(forget(login, &b, at_(0), |_| Ok(())).unwrap());
        let kept = ended_dir(login)
            .unwrap()
            .read_dir()
            .unwrap()
            .next()
            .unwrap()
            .unwrap()
            .path()
            .join("sessions/wd_src_0123456789ab/sess_1");
        assert!(kept.join(STATE).is_file());
        for name in ["link", "second-name"] {
            assert!(kept.join(name).symlink_metadata().is_err(), "{name}");
        }
        assert_eq!(fs::read_to_string(&secret).unwrap(), "not for a reader");
    }

    /// A credential that is there and cannot be read is not one that is missing.
    #[test]
    fn a_failed_read_is_no_missing_credential() {
        let root = tempfile::tempdir().unwrap();
        let dir = prepare(root.path(), &worker(1)).unwrap();
        assert_eq!(find_credential(&dir, "kimi-code.json").unwrap(), None);
        assert!(find_credential(&dir, &"x".repeat(300)).is_err());
        // A turn can take the permissions of its own files: they are given back.
        let file = dir.join(".kimi-code/credentials/kimi-code.json");
        fs::write(&file, "copy").unwrap();
        let outside = root.path().join("outside");
        fs::write(&outside, "another's").unwrap();
        let mode = |path: &Path| fs::metadata(path).unwrap().mode() & 0o777;
        let close = |path: &Path| {
            fs::set_permissions(path, fs::Permissions::from_mode(0o000)).unwrap();
        };
        close(&file);
        close(file.parent().unwrap());
        // While a run can be there it is an error, and nothing is changed.
        assert!(find_credential(&dir, "kimi-code.json").is_err());
        assert_eq!(mode(file.parent().unwrap()), 0);
        restore_access(&dir, "kimi-code.json").unwrap();
        let found = find_credential(&dir, "kimi-code.json").unwrap();
        assert_eq!(found.as_deref(), Some(&b"copy"[..]));
        // A directory that can be listed and not entered is opened up too.
        fs::set_permissions(file.parent().unwrap(), fs::Permissions::from_mode(0o400)).unwrap();
        restore_access(&dir, "kimi-code.json").unwrap();
        assert!(find_credential(&dir, "kimi-code.json").unwrap().is_some());
        // Nothing outside is touched by a link, of either kind.
        close(&outside);
        fs::remove_file(&file).unwrap();
        std::os::unix::fs::symlink(&outside, &file).unwrap();
        restore_access(&dir, "kimi-code.json").unwrap();
        fs::remove_file(&file).unwrap();
        fs::hard_link(&outside, &file).unwrap();
        restore_access(&dir, "kimi-code.json").unwrap();
        assert_eq!(mode(&outside), 0);
    }

    #[test]
    fn a_bundle_with_a_path_out_of_the_session_is_refused() {
        let good = String::from_utf8(sample_bundle("sess_1")).unwrap();
        assert!(bundle::unpack(good.as_bytes()).is_ok());
        for path in ["../x", "/x", "a/../../x", "", "state.json", "state.json/x"] {
            let bad = format!("{good}{}\n", json!({"path": path, "text": "x"}));
            assert!(bundle::unpack(bad.as_bytes()).is_err(), "{path}");
        }
        for (from, to) in [
            ("\"sess_1\"", "\"../sess\""),
            ("wd_src_0123456789ab", "../.."),
            ("state.json", "other.json"),
            ("wire.jsonl", "other.jsonl"),
            ("\"kimi_session\":1", "\"kimi_session\":2"),
        ] {
            let bad = good.replacen(from, to, 1);
            assert_ne!(bad, good, "{from}");
            assert!(bundle::unpack(bad.as_bytes()).is_err(), "{from}");
        }
    }

    /// A refused import leaves the session that was there.
    #[test]
    fn a_failed_import_restores_the_session_before_it() {
        let root = tempfile::tempdir().unwrap();
        let login = root.path();
        let b = worker(1);
        let model = "kimi-code/k3";
        let import = |id| {
            let bytes = sample_bundle(id);
            import(
                login,
                &b,
                &bytes,
                Level::Full,
                Origin {
                    model,
                    version: "2.8.1",
                },
                model,
                at_(0),
            )
        };
        import("sess_1").unwrap();
        let dir = prepare(login, &b).unwrap();
        let staged = dir.join("staged");
        private_dir(&staged).unwrap();
        fs::write(staged.join(STATE), "new").unwrap();
        let place = places(&dir, "sess_1").remove(0);
        let failed = transaction::install(&dir, &place, &staged, b"{}", b"", |_| {
            Err(io::Error::other("no space"))
        });
        assert!(failed.is_err());
        transaction::check(&dir).unwrap();
        let state = fs::read_to_string(session_dir(&dir, &place).unwrap().join(STATE)).unwrap();
        assert!(state.contains("a task"), "{state}");
        drop(dir);
        import("sess_1").unwrap();
        assert!(resume(login, &b, "sess_1", model, Path::new("/new/src")).is_ok());
    }

    /// #7901: a forget that cannot finish notes its session once, however often it is tried.
    #[test]
    fn a_retried_forget_does_not_grow_its_record() {
        let root = tempfile::tempdir().unwrap();
        let login = root.path();
        let b = worker(1);
        let dir = prepare(login, &b).unwrap();
        session(&dir, "sess_1");
        let tag = Tag {
            name: b.session_name("kimi-code/k3"),
            id: "sess_1".into(),
            model: "kimi-code/k3".into(),
            runtime_version: None,
        };
        save(login, &b, &dir, &tag).unwrap();
        drop(dir);
        // A file where the directory of the ended tasks would be.
        fs::write(login.join("sessions/.ended"), "").unwrap();
        for _ in 0..3 {
            assert!(forget(login, &b, at_(0), |_| Ok(())).is_err());
        }
        let record = fs::read_to_string(login::forgotten_mark(login, &b)).unwrap();
        assert_eq!(record, format!("{}\nsess_1\n", tag.name));
        fs::remove_file(login.join("sessions/.ended")).unwrap();
        assert!(forget(login, &b, at_(0), |_| Ok(())).unwrap());
    }

    /// #7900: what is no regular file in a lock's or the record's place is refused at once.
    #[test]
    fn a_fifo_in_the_place_of_a_lock_blocks_nobody() {
        let root = tempfile::tempdir().unwrap();
        let login = root.path();
        let b = worker(1);
        let fifo = |path: &Path| {
            private_dir(path.parent().unwrap()).unwrap();
            let name = std::ffi::CString::new(path.as_os_str().as_encoded_bytes()).unwrap();
            // SAFETY: the name is a valid C string.
            assert_eq!(unsafe { libc::mkfifo(name.as_ptr(), 0o600) }, 0);
        };
        let lock = login.join("sessions/.locks").join(b.key());
        fifo(&lock);
        assert!(claim(login, &b).is_err());
        fs::remove_file(&lock).unwrap();
        drop(prepare(login, &b).unwrap());
        fifo(&login::forgotten_mark(login, &b));
        assert!(!is_forgotten(login, &b, None, "sess_1"));
        assert!(updated_record(login, &b, |_| true).is_err());
    }

    /// #2735: oversized tag is refused before mutating the binding.
    #[test]
    fn oversized_tag_is_refused_before_import_changes_binding() {
        let root = tempfile::tempdir().unwrap();
        let login = root.path();
        let b = worker(1);
        let bytes = sample_bundle("sess_1");
        let huge_version = "v".repeat(MAX_TAG as usize + 10);
        let err = import(
            login,
            &b,
            &bytes,
            Level::Full,
            Origin {
                model: "kimi-code/k3.1-pro",
                version: &huge_version,
            },
            "kimi-code/k3.1-pro",
            at_(0),
        )
        .unwrap_err();
        assert_eq!(err.code, Some("not-accepted"));
        assert!(!directory(login, &b).unwrap().exists());
    }

    /// #2816: write_capture creates a 0600 regular file without following links.
    #[test]
    fn write_capture_creates_private_file() {
        let root = tempfile::tempdir().unwrap();
        let dir = prepare(root.path(), &worker(1)).unwrap();
        let file = dir.write_capture(br#"{"summary":"ok"}"#).unwrap();
        let meta = file.symlink_metadata().unwrap();
        assert!(meta.is_file());
        assert_eq!(meta.mode() & 0o777, 0o600);
    }

    /// A command stopped between the move and the cleaning: no reader sees the archive until
    /// the next one has taken the links out.
    #[test]
    fn an_interrupted_forget_is_finished_by_the_next_command() {
        for by_forget in [true, false] {
            let root = tempfile::tempdir().unwrap();
            let login = root.path();
            let secret = login.join("secret");
            fs::write(&secret, "not for a reader").unwrap();
            let end = at_(0).format(ENDED).to_string();
            let moved = login
                .join(ENDING)
                .join(format!("worker.impl.demo.12.1.{end}"));
            let at = session(&moved, "sess_1");
            std::os::unix::fs::symlink(&secret, at.join("link")).unwrap();
            let b = worker(1);
            drop(prepare(login, &b).unwrap());
            if by_forget {
                assert!(forget(login, &b, at_(1), |_| Ok(())).unwrap());
            } else {
                expire(login, Duration::from_secs(10), at_(1)).unwrap();
            }
            let kept = ended_dir(login)
                .unwrap()
                .join(format!("worker.impl.demo.12.1.{end}"));
            let at = kept.join(at.strip_prefix(&moved).unwrap());
            assert!(at.join(STATE).is_file());
            assert!(at.join("link").symlink_metadata().is_err());
            assert_eq!(leftovers(login).unwrap(), Leftovers::default());
        }
    }

    /// What has to be saved first and cannot be keeps the binding.
    #[test]
    fn a_binding_stays_where_its_sign_in_cannot_be_saved() {
        let root = tempfile::tempdir().unwrap();
        let login = root.path();
        let b = worker(1);
        let dir = prepare(login, &b).unwrap().to_path_buf();
        let failed = forget(login, &b, at_(0), |held| {
            assert!(claim(login, &b).is_err(), "no run can begin now");
            assert_eq!(**held, *dir);
            Err(io::Error::other("no space"))
        });
        assert!(failed.is_err() && dir.is_dir());
        // Nor does it go while a run uses it.
        let running = claim(login, &b).unwrap();
        assert!(forget(login, &b, at_(0), |_| panic!("not held")).is_err());
        drop(running);
    }
}
