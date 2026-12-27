//! One binding is one CLI home (`HOME = <binding>`, `KIMI_CODE_HOME = <binding>/.kimi-code`).
//! Only the selected session travels. The vendor file layout and handover levels await
//! #2450 on the real CLI.

mod transaction;

use super::{auth, kept};
use chrono::{DateTime, NaiveDateTime, Utc};
use hgl_ai_kit::adaptor::{
    binding::{Binding, model_ok},
    login::{self, private_dir},
    stamp::sha256_hex,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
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
/// The most of a session tag read or written (#2735).
pub(super) const MAX_TAG: u64 = 4096;
/// Maximum size of a session bundle.
pub const MAX_BUNDLE: u64 = 256 << 20;

const SESSIONS: &str = ".kimi-code/sessions";
const EXT: &str = "jsonl";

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
    fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(file)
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

/// A login name in the binding, never followed.
enum Entry {
    Absent,
    Link(PathBuf),
    /// A regular file the CLI wrote over or beside a link, as a token refresh
    /// does (#2794, #605). Turn-written: never replaces the native login.
    Written,
}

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

fn binding_entry(at: Option<&OwnedFd>, expected_target: &Path, name: &str) -> io::Result<Entry> {
    use rustix::{
        fs::{AtFlags, FileType, readlinkat, statat},
        io::Errno,
    };
    use std::os::unix::ffi::OsStrExt as _;
    let Some(at) = at else {
        return Ok(Entry::Absent);
    };
    let unexpected = || io::Error::other("unexpected login in binding");
    let mode = match statat(at, name, AtFlags::SYMLINK_NOFOLLOW) {
        Err(Errno::NOENT) => return Ok(Entry::Absent),
        Err(e) => return Err(e.into()),
        Ok(st) => FileType::from_raw_mode(st.st_mode as _),
    };
    match mode {
        FileType::RegularFile => Ok(Entry::Written),
        FileType::Symlink => match readlinkat(at, name, Vec::new()) {
            Ok(link) if link.as_bytes() == expected_target.as_os_str().as_bytes() => Ok(
                Entry::Link(PathBuf::from(std::ffi::OsStr::from_bytes(link.as_bytes()))),
            ),
            _ => Err(unexpected()),
        },
        _ => Err(unexpected()),
    }
}

/// Link the native `.kimi-code/config.toml` and active credential file into the
/// binding's `.kimi-code/` without following symlinks, keeping the native login
/// untouched across turns (#605, #2794). Pass `None` to unlink stale links when
/// signed out (#2806).
pub fn link_login(home: &Path, dir: &Path, cred_file: Option<&str>) -> io::Result<()> {
    use rustix::fs::{AtFlags, Dir, symlinkat, unlinkat};
    let native = home.join(auth::NATIVE);
    if cred_file.is_some() && !auth::safe_login(&native) {
        return Err(io::Error::other("unsafe native login"));
    }
    let kimi_fd = open_dir_chain(dir, Path::new(auth::NATIVE))?;
    let creds_rel = Path::new(auth::NATIVE).join(auth::CREDENTIALS_DIR);
    let creds_fd = open_dir_chain(dir, &creds_rel)?;

    let native_cfg = native.join(auth::CONFIG_FILE);
    relink_one(
        kimi_fd.as_ref(),
        &native_cfg,
        auth::CONFIG_FILE,
        cred_file.is_some(),
    )?;

    if let Some(at) = creds_fd.as_ref() {
        let mut stale = Vec::new();
        for entry in Dir::read_from(at)? {
            let entry = entry?;
            let Ok(name) = entry.file_name().to_str() else {
                continue;
            };
            if name.ends_with(".json") && Some(name) != cred_file {
                stale.push(name.to_owned());
            }
        }
        for name in stale {
            unlinkat(at, &name, AtFlags::empty())?;
        }
    }

    if let Some(name) = cred_file {
        let native_cred = native.join(auth::CREDENTIALS_DIR).join(name);
        if !native_cred.symlink_metadata()?.is_file() {
            return Err(io::Error::other("unsafe login file"));
        }
        match binding_entry(creds_fd.as_ref(), &native_cred, name)? {
            Entry::Link(old) if old == native_cred => {}
            Entry::Absent => {
                let at = creds_fd
                    .as_ref()
                    .ok_or_else(|| io::Error::from(io::ErrorKind::NotFound))?;
                symlinkat(&native_cred, at, name)?;
            }
            Entry::Link(_) | Entry::Written => {
                let at = creds_fd.as_ref().unwrap();
                unlinkat(at, name, AtFlags::empty())?;
                symlinkat(&native_cred, at, name)?;
            }
        }
    }
    Ok(())
}

fn relink_one(at: Option<&OwnedFd>, src: &Path, name: &str, wanted: bool) -> io::Result<()> {
    use rustix::fs::{AtFlags, symlinkat, unlinkat};
    if wanted && !src.symlink_metadata()?.is_file() {
        return Err(io::Error::other("unsafe login file"));
    }
    match binding_entry(at, src, name)? {
        Entry::Absent => {}
        Entry::Link(old) if wanted && old == src => return Ok(()),
        Entry::Link(_) | Entry::Written => unlinkat(at.unwrap(), name, AtFlags::empty())?,
    }
    if wanted {
        let at = at.ok_or_else(|| io::Error::from(io::ErrorKind::NotFound))?;
        symlinkat(src, at, name)?;
    }
    Ok(())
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

pub(super) fn session_file(dir: &Path, id: &str) -> io::Result<PathBuf> {
    if !id_ok(id) {
        return Err(io::Error::other("invalid session id"));
    }
    Ok(local(dir, Path::new(SESSIONS))?.join(format!("{id}.{EXT}")))
}

fn selected(dir: &Path, b: &Binding, session: &str) -> Result<Tag, Refusal> {
    transaction::check(dir).map_err(|e| Refusal::io("session", e))?;
    read_tag(&dir.join(TAG), b)
        .filter(|t| {
            (t.id == session || t.name == session)
                && session_file(dir, &t.id).is_ok_and(|p| {
                    p.symlink_metadata()
                        .is_ok_and(|m| m.is_file() && m.nlink() == 1 && m.len() > 0)
                })
        })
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
    let record = binding_path(login, login::forgotten_mark(login, b)).and_then(fs::File::open);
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
    fs::read_to_string(binding_path(login, login::forgotten_mark(login, b))?)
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

/// The held binding and the id of its `session`, to continue it.
pub fn resume(
    login: &Path,
    b: &Binding,
    session: &str,
    model: &str,
) -> Result<(Held, String), Refusal> {
    let (held, tag) = hold_session(login, b, session)?;
    if tag.model != model {
        return Err(Refusal::new("no-session", "wrong model for this binding"));
    }
    Ok((held, tag.id))
}

pub struct Exported {
    pub tag: Tag,
    pub runtime_version: String,
    pub bytes: u64,
    pub sha256: String,
}

/// Write the binding's session JSONL to `out`. Nothing of the session changes.
pub fn export(login: &Path, b: &Binding, session: &str, out: &Path) -> Result<Exported, Refusal> {
    let (dir, tag) = hold_session(login, b, session)?;
    let bytes = session_file(&dir, &tag.id)
        .and_then(|p| read(&p, MAX_BUNDLE))
        .map_err(|e| Refusal::io("reading session", e))?;
    if bytes.is_empty() {
        return Err(Refusal::new("no-session", "empty session"));
    }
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

/// Parse a Kimi JSONL bundle into its entries and single session id.
fn entries(bytes: &[u8]) -> Result<(Vec<Value>, String), Refusal> {
    let bad = |why: &str| Refusal::new("bad-bundle", why.to_string());
    let text = std::str::from_utf8(bytes).map_err(|_| bad("the bundle is not UTF-8"))?;
    let mut out = Vec::new();
    let mut id: Option<String> = None;
    for line in text.lines().filter(|l| !l.trim().is_empty()) {
        let v: Value =
            serde_json::from_str(line).map_err(|_| bad("a line of the bundle is not JSON"))?;
        if !v.is_object() {
            return Err(bad("a line of the bundle is not a JSON object"));
        }
        if let Some(s) = v["session_id"].as_str() {
            match &id {
                None => id = Some(s.to_owned()),
                Some(first) if first != s => return Err(bad("the bundle holds two sessions")),
                Some(_) => {}
            }
        }
        out.push(v);
    }
    let id = id.ok_or_else(|| bad("the bundle names no session"))?;
    if !id_ok(&id) {
        return Err(bad("the bundle's session id is not an id"));
    }
    Ok((out, id))
}

/// Build a replay JSONL holding only user and assistant text content, dropping
/// reasoning, tool calls, tool outputs, and prior metadata.
fn replay(lines: &[Value], id: &str) -> String {
    let mut out = String::new();
    let mut count = 0usize;
    for v in lines {
        let Some(role) = v["role"].as_str() else {
            continue;
        };
        if !matches!(role, "user" | "assistant") {
            continue;
        }
        let Some(content) = v["content"].as_str().filter(|c| !c.trim().is_empty()) else {
            continue;
        };
        let entry = json!({ "role": role, "content": content });
        out.push_str(&entry.to_string());
        out.push('\n');
        count += 1;
    }
    if count == 0 {
        return String::new();
    }
    let hint = json!({
        "role": "meta",
        "type": "session.resume_hint",
        "session_id": id,
    });
    out.push_str(&hint.to_string());
    out.push('\n');
    out
}

/// Import the bundle `bytes`, exported under `tags_model` and `version`, into
/// the binding's directory under `login`, at `level`, for `model`.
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
    let (id, data) = match level {
        Level::Full if model != tags_model => {
            return Err(Refusal::new(
                "not-accepted",
                "full keeps the session's model; another model is a replay",
            ));
        }
        Level::Full => (id, bytes.to_vec()),
        Level::Replay => {
            let new_id = uuid::Uuid::new_v4().to_string();
            let text = replay(&lines, &new_id);
            if text.is_empty() {
                return Err(Refusal::new(
                    "bad-bundle",
                    "the bundle holds no text of a user or an assistant to replay",
                ));
            }
            (new_id, text.into_bytes())
        }
    };
    let tag = Tag {
        name: b.session_name(model),
        id,
        model: model.into(),
        runtime_version: Some(version.into()),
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
    transaction::install(&dir, &tag.id, &data, &encoded, record, |flag| match &mark {
        Some((path, _)) => fs::rename(flag, path),
        None => fs::remove_file(flag),
    })
    .map_err(saving)?;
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
    let text = match fs::read_to_string(&mark) {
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

fn new_ended(login: &Path, binding: &str, now: DateTime<Utc>) -> io::Result<PathBuf> {
    use std::os::unix::fs::DirBuilderExt as _;
    let ended = ended_dir(login)?;
    private_dir(&ended)?;
    let end = now.format(ENDED);
    let mut to = ended.join(format!("{binding}.{end}"));
    let mut n = 1;
    loop {
        match fs::DirBuilder::new().mode(0o700).create(&to) {
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
                n += 1;
                to = ended.join(format!("{binding}.again-{n}.{end}"));
            }
            made => return made.map(|()| to),
        }
    }
}

fn open_up_at(at: &OwnedFd, name: &std::ffi::OsStr) -> io::Result<()> {
    use std::os::{fd::AsRawFd as _, unix::ffi::OsStrExt as _};
    let name = std::ffi::CString::new(name.as_bytes())?;
    // SAFETY: the descriptor is open and the name is a valid C string.
    let done = unsafe {
        libc::fchmodat(
            at.as_raw_fd(),
            name.as_ptr(),
            0o700,
            libc::AT_SYMLINK_NOFOLLOW,
        )
    };
    if done == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

fn open_sessions(dir: &Held) -> io::Result<Option<OwnedFd>> {
    use rustix::{
        fs::{Mode, fchmod, openat},
        io::Errno,
    };
    let mut at = dir.lock.0.as_fd().try_clone_to_owned()?;
    for name in Path::new(SESSIONS) {
        let open = || openat(&at, name, DIR, Mode::empty());
        let opened = match open() {
            Err(Errno::ACCESS) => {
                if let Err(e) = open_up_at(&at, name) {
                    tracing::warn!("the permissions of the sessions: {e}");
                }
                open()
            }
            opened => opened,
        };
        let next = match opened {
            Err(Errno::NOENT | Errno::LOOP | Errno::NOTDIR) => return Ok(None),
            opened => opened?,
        };
        fchmod(&next, Mode::RWXU)?;
        at = next;
    }
    Ok(Some(at))
}

fn keep(login: &Path, dir: &Held, now: DateTime<Utc>) -> io::Result<()> {
    use rustix::fs::{AtFlags, Dir, FileType, renameat, statat};
    let Some(from) = open_sessions(dir)? else {
        return Ok(());
    };
    let mut files = Vec::new();
    for entry in Dir::read_from(&from)? {
        let entry = entry?;
        let Ok(name) = entry.file_name().to_str() else {
            continue;
        };
        let form = name.split_once('.');
        if !form.is_some_and(|(id, ext)| id_ok(id) && ext == EXT) {
            continue;
        }
        let stat = statat(&from, name, AtFlags::SYMLINK_NOFOLLOW)?;
        if FileType::from_raw_mode(stat.st_mode as _) == FileType::RegularFile && stat.st_nlink == 1
        {
            files.push(name.to_owned());
        }
    }
    if files.is_empty() {
        return Ok(());
    }
    let name = dir.file_name().unwrap().to_string_lossy();
    let _lock = lock_ended(login)?;
    let to = new_ended(login, &name, now)?;
    for name in files {
        let kept = to.join(&name);
        renameat(&from, &name, rustix::fs::CWD, &kept)?;
        let meta = kept.symlink_metadata()?;
        if meta.is_file() && meta.nlink() == 1 {
            fs::set_permissions(&kept, fs::Permissions::from_mode(0o600))?;
        } else {
            transaction::remove(&kept)?;
        }
    }
    let _ = fs::remove_dir(&to);
    Ok(())
}

pub fn expire(login: &Path, keep: Duration, now: DateTime<Utc>) -> io::Result<()> {
    let entries = match fs::read_dir(ended_dir(login)?) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
        entries => entries?,
    };
    let _lock = lock_ended(login)?;
    let mut failed = Ok(());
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

pub fn forget(login: &Path, b: &Binding, now: DateTime<Utc>) -> io::Result<bool> {
    let Some(dir) = hold(login, b)? else {
        return Ok(false);
    };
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
        let mut f = fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&mark)?;
        writeln!(f, "{}\n{}", tag.name, tag.id)?;
    }
    keep(login, &dir, now)?;
    transaction::remove(&dir)?;
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(s: i64) -> DateTime<Utc> {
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

    fn sample_bundle(id: &str) -> Vec<u8> {
        format!(
            concat!(
                "{{\"role\":\"user\",\"content\":\"fix it\"}}\n",
                "{{\"role\":\"assistant\",\"reasoning_content\":\"private\",\"tool_calls\":[{{\"type\":\"function\",\"function\":{{\"name\":\"Bash\",\"arguments\":\"{{}}\"}}}}]}}\n",
                "{{\"role\":\"tool\",\"content\":\"tool output\"}}\n",
                "{{\"role\":\"assistant\",\"content\":\"done\"}}\n",
                "{{\"role\":\"meta\",\"type\":\"session.resume_hint\",\"session_id\":\"{id}\"}}\n"
            ),
            id = id
        )
        .into_bytes()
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
        fs::write(
            session_file(&dir, &tag.id).unwrap(),
            sample_bundle("sess_1"),
        )
        .unwrap();
        save(login, &b1, &dir, &tag).unwrap();
        drop(dir);

        let bundle = login.join("bundle.jsonl");
        let exp = export(login, &b1, &tag.name, &bundle).unwrap();
        assert_eq!(exp.runtime_version, "2.8.1");
        let bytes = fs::read(&bundle).unwrap();
        assert_eq!(exp.sha256, sha256_hex(&bytes));

        // Full import refuses a different model, accepts the same model.
        assert_eq!(
            import(
                login,
                &b2,
                &bytes,
                Level::Full,
                "kimi-code/k3.1-pro",
                "2.8.1",
                "kimi-code/k3"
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
            "kimi-code/k3.1-pro",
            "2.8.1",
            "kimi-code/k3.1-pro",
        )
        .unwrap();
        assert_eq!(full.id, "sess_1");
        assert_eq!(
            resume(login, &b2, &full.name, "kimi-code/k3.1-pro")
                .unwrap()
                .1,
            "sess_1"
        );

        // Item 12 of #2416: replay to another model on the same account.
        let rep = import(
            login,
            &b3,
            &bytes,
            Level::Replay,
            "kimi-code/k3.1-pro",
            "2.8.1",
            "kimi-code/k3",
        )
        .unwrap();
        assert_ne!(rep.id, "sess_1");
        assert_eq!(rep.model, "kimi-code/k3");
        let replayed =
            fs::read_to_string(session_file(&directory(login, &b3).unwrap(), &rep.id).unwrap())
                .unwrap();
        assert!(replayed.contains("\"fix it\"") && replayed.contains("\"done\""));
        assert!(!replayed.contains("private") && !replayed.contains("tool output"));
        assert_eq!(
            resume(login, &b3, &rep.name, "kimi-code/k3").unwrap().1,
            rep.id
        );

        // Forget keeps the transcript under .ended and blocks resume/export.
        assert!(forget(login, &b1, at(0)).unwrap());
        assert!(!forget(login, &b1, at(1)).unwrap());
        assert_eq!(
            resume(login, &b1, "sess_1", "kimi-code/k3.1-pro")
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
        assert!(ended_dir(login).unwrap().read_dir().unwrap().count() == 1);
        expire(login, Duration::from_secs(10), at(5)).unwrap();
        assert!(ended_dir(login).unwrap().read_dir().unwrap().count() == 1);
        expire(login, Duration::from_secs(10), at(10)).unwrap();
        assert!(ended_dir(login).unwrap().read_dir().unwrap().count() == 0);
    }

    /// #605 / #2794: native login survives a turn overwriting the binding's credential file.
    #[test]
    fn link_login_replaces_turn_written_file_without_touching_native_login() {
        let root = tempfile::tempdir().unwrap();
        let home = root.path().join("home");
        let native = home.join(auth::NATIVE);
        let creds = native.join(auth::CREDENTIALS_DIR);
        private_dir(&creds).unwrap();
        let cfg = native.join(auth::CONFIG_FILE);
        fs::write(
            &cfg,
            "[providers.\"managed:kimi-code\".oauth]\nstorage = \"file\"\nkey = \"oauth/kimi-code\"\n",
        )
        .unwrap();
        fs::set_permissions(&cfg, fs::Permissions::from_mode(0o600)).unwrap();
        let cred = creds.join("kimi-code.json");
        fs::write(&cred, r#"{"access_token":"native-token"}"#).unwrap();
        fs::set_permissions(&cred, fs::Permissions::from_mode(0o600)).unwrap();

        let login = root.path().join("login");
        let b = worker(1);
        let dir = prepare(&login, &b).unwrap();
        link_login(&home, &dir, Some("kimi-code.json")).unwrap();
        let link = dir.join(".kimi-code/credentials/kimi-code.json");
        assert!(link.symlink_metadata().unwrap().is_symlink());

        // Simulate a CLI refresh writing a regular file in the binding.
        fs::remove_file(&link).unwrap();
        fs::write(&link, r#"{"access_token":"turn-copy"}"#).unwrap();
        link_login(&home, &dir, Some("kimi-code.json")).unwrap();
        assert!(link.symlink_metadata().unwrap().is_symlink());
        assert_eq!(
            fs::read_to_string(&cred).unwrap(),
            r#"{"access_token":"native-token"}"#
        );

        // Signed out unlinks both config and credential in the binding.
        link_login(&home, &dir, None).unwrap();
        assert!(!link.exists());
        assert!(!dir.join(".kimi-code/config.toml").exists());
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
            "kimi-code/k3.1-pro",
            &huge_version,
            "kimi-code/k3.1-pro",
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
}
