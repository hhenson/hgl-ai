//! One binding is one CLI home. Only the selected conversation travels.
//! The vendor file layout and handover levels await #2450 on the real CLI.
mod transaction;

use super::auth;
use chrono::{DateTime, NaiveDateTime, Utc};
use hgl_ai_kit::adaptor::{
    binding::{Binding, model_ok},
    kept,
    login::{self, private_dir},
    stamp::sha256_hex,
};
use serde::{Deserialize, Serialize};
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
/// read the record itself. A turn can change it, and so only its own refusals.
const CARRIED: &str = ".hgl-forgotten";
pub(super) const MAX_TAG: u64 = 4096;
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

impl Tag {
    /// Whether a line of the forgotten record is this session's.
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

// Kit keys are always lowercase (`~<mask>` suffix for mixed-case repositories,
// #2765), keeping session directories, locks and forgotten marks distinct even
// on a case-insensitive volume.
fn binding_path(login: &Path, path: PathBuf) -> io::Result<PathBuf> {
    local(login, path.strip_prefix(login).unwrap())
}

pub(super) fn directory(login: &Path, b: &Binding) -> io::Result<PathBuf> {
    binding_path(login, login::binding_dir(login, b))
}

/// A binding's directory, held by one command at a time: a turn to its end,
/// `where`, `export`, `import` and `forget` (#2801). Another command is refused
/// at once, since a turn may hold it for hours.
///
/// Two locks: a file beside the bindings, which stays when the directory is
/// moved or removed, and the directory itself. Cap opens nothing beside the
/// binding to a confined turn, which therefore has the second alone and cannot
/// move the directory.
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
    /// Whether the path still names the held directory.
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

    /// Replace the file `name`. A turn that is still active can move the
    /// directory at any time: the write goes to the held one, never to another
    /// at its path, and is refused if the path no longer names it.
    fn write(&self, name: &str, bytes: &[u8]) -> io::Result<()> {
        self.check()?;
        write_at(&self.lock.0, name, bytes)?;
        self.check()
    }

    /// `write`, also where a turn left a directory at `name`. That stays in the
    /// turn's home under another name: to remove what it has by path could
    /// reach a successor.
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

    /// Note that the session of `tag` is saved, beside what is noted already.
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
            // The turn took the owner's permissions, or has something else there.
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

    /// Whether a turn saved the session of this name or id since the record
    /// was last cleared.
    fn is_saved(&self, entry: &str) -> bool {
        local(self, &Path::new(SAVED).join(note(entry))).is_ok_and(|p| p.symlink_metadata().is_ok())
    }

    /// Keep a run's capture, as `captures/<uuid>.json`, in the same way.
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

/// The file name that notes a session's name or id.
fn note(entry: &str) -> String {
    sha256_hex(entry.as_bytes())
}

/// Open a directory, and not through a link.
const DIR: rustix::fs::OFlags = rustix::fs::OFlags::RDONLY
    .union(rustix::fs::OFlags::DIRECTORY)
    .union(rustix::fs::OFlags::NOFOLLOW)
    .union(rustix::fs::OFlags::CLOEXEC);

/// Replace the file `name` in the open directory `at`, wherever it is by now.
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
    let mut lock = fs::OpenOptions::new();
    lock.write(true).create(true).truncate(false).mode(0o600);
    open_regular(lock, file, "the lock is no regular file")
}

/// Open `file` and never wait for it, as for the other end of a FIFO. Anything but a
/// regular file is refused as `invalid`, and no link is followed.
fn open_regular(
    mut options: fs::OpenOptions,
    file: &Path,
    invalid: &'static str,
) -> io::Result<fs::File> {
    let file = options
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(file)
        .map_err(|e| match e.raw_os_error() {
            // A FIFO that nobody reads, and a link.
            Some(libc::ENXIO | libc::ELOOP) => io::Error::other(invalid),
            _ => e,
        })?;
    if !file.metadata()?.is_file() {
        return Err(io::Error::other(invalid));
    }
    Ok(file)
}

// A process forked meanwhile can still share the descriptor: closing ours
// alone would not unlock.
impl Drop for Lock {
    fn drop(&mut self) {
        let _ = self.0.unlock();
    }
}

/// The lock beside the bindings. `None`: cap keeps this turn from it.
fn lock_beside(login: &Path, b: &Binding) -> io::Result<Option<Lock>> {
    let file = binding_path(login, login.join("sessions/.locks").join(b.key()))?;
    let locks = file.parent().unwrap();
    match private_dir(locks).and_then(|()| open_lock(&file)) {
        Err(e) if kept_out(&e, || locks.symlink_metadata().map(drop)) => Ok(None),
        file => Lock::new(file?).map(Some),
    }
}

/// Whether `e` is cap's refusal. Seatbelt lets mkdir answer that the directory exists,
/// and refuses only the look at it (hgl-ai#5303).
fn kept_out(e: &io::Error, look: impl FnOnce() -> io::Result<()>) -> bool {
    let denied = |e: &io::Error| e.kind() == io::ErrorKind::PermissionDenied;
    denied(e) || e.kind() == io::ErrorKind::AlreadyExists && look().is_err_and(|e| denied(&e))
}

/// Give the owner back the permissions a turn took from a directory.
fn usable(dir: &Path) -> io::Result<()> {
    let meta = dir.symlink_metadata()?;
    if meta.is_dir() && meta.mode() & 0o700 != 0o700 {
        fs::set_permissions(dir, fs::Permissions::from_mode(meta.mode() & 0o777 | 0o700))?;
    }
    Ok(())
}

/// Hold `dir` if it is there. `opened` runs between the open and the lock.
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
        // Forget can have removed the directory since the open. A lock on
        // the removed one excludes nobody from its successor.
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
    /// Until `held` has it.
    beside: Option<Lock>,
    held: Option<Held>,
}

impl Claim {
    pub fn held(&self) -> Option<&Held> {
        self.held.as_ref()
    }

    /// The held directory, made if it is not there.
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

fn conversations(dir: &Path) -> io::Result<()> {
    let mut path = dir.to_owned();
    for name in Path::new(CONVERSATIONS) {
        path = local(&path, Path::new(name))?;
        private_dir(&path)?;
        usable(&path)?;
    }
    Ok(())
}

/// Make a held binding ready for a turn.
pub fn ready(held: Held) -> io::Result<Held> {
    transaction::check(&held)?;
    conversations(&held)?;
    Ok(held)
}

pub fn prepare(login: &Path, b: &Binding) -> io::Result<Held> {
    ready(claim(login, b)?.make()?)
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

/// The binding's login directory, opened one component at a time without
/// following any of them. The turn can replace `.gemini` or `antigravity-cli`
/// with a link at any time: every inspection, unlink and link of a login name
/// goes through this one handle, so none of them can reach the native login.
/// None: the directory is absent, and so is every login name in it.
fn login_dir(dir: &Path) -> io::Result<Option<OwnedFd>> {
    use rustix::{
        fs::{CWD, Mode, openat},
        io::Errno,
    };
    let open = |at: Option<&OwnedFd>, name: &Path| match at {
        Some(fd) => openat(fd, name, DIR, Mode::empty()),
        None => openat(CWD, name, DIR, Mode::empty()),
    };
    let mut fd = None;
    for name in std::iter::once(dir).chain(Path::new(auth::NATIVE).iter().map(Path::new)) {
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

fn binding_link(at: Option<&OwnedFd>, native: &Path, name: &str) -> io::Result<Entry> {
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
            Ok(link)
                if link.as_bytes() == native.join(name).as_os_str().as_bytes()
                    || (name == auth::LEGACY && link.as_bytes() == auth::UNIFIED.as_bytes()) =>
            {
                Ok(Entry::Link(PathBuf::from(std::ffi::OsStr::from_bytes(
                    link.as_bytes(),
                ))))
            }
            _ => Err(unexpected()),
        },
        _ => Err(unexpected()),
    }
}

/// Under Seatbelt, where has selected the layout before cap grants reads.
/// Inspect links in the binding only. Even metadata on native siblings
/// may be denied. Open the pinned regular files directly with O_NOFOLLOW.
/// A file the CLI wrote in the binding waits for where to remove it.
pub(super) fn prepared_login(native: &Path, dir: &Path) -> io::Result<Option<&'static str>> {
    let target = login_dir(dir)?;
    let link = |name| match binding_link(target.as_ref(), native, name)? {
        Entry::Absent => Ok(None),
        Entry::Link(path) => Ok(Some(path)),
        Entry::Written => Err(io::Error::other(
            "binding login changed, refresh with where",
        )),
    };
    let unified = link(auth::UNIFIED)?;
    let legacy = link(auth::LEGACY)?;
    // The CLI uses the unified token only beside the session file. Nobody reads
    // that file, so its mode and size do not matter (#2806). Cap grants its
    // metadata if it is there at the launch. Otherwise Seatbelt denies them, so
    // any error here means that the CLI does not see the file either.
    let sidecar = link(auth::SIDECAR)?;
    let there = |file: &Path| file.symlink_metadata().is_ok();
    let (name, source) = match (unified, legacy, sidecar) {
        (None, None, None) => return Ok(None),
        (Some(file), None, Some(session)) if there(&session) => (auth::UNIFIED, file),
        (Some(_), None, _) => {
            return Err(io::Error::other(
                "binding login changed, refresh with where",
            ));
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
/// Returns the native regular login files outside `dir` that the run has to read.
pub fn link_login(home: &Path, dir: &Path, token: Option<&str>) -> io::Result<Vec<PathBuf>> {
    let native = home.join(auth::NATIVE);
    if !auth::safe_login(&native) {
        return Err(io::Error::other("unsafe native login"));
    }
    relink(&native, login_dir(dir)?.as_ref(), token)
}

/// `link_login` on the pinned login directory `target`.
fn relink(
    native: &Path,
    target: Option<&OwnedFd>,
    token: Option<&str>,
) -> io::Result<Vec<PathBuf>> {
    use rustix::fs::{AtFlags, symlinkat, unlinkat};
    let alias = token == Some(auth::LEGACY) && auth::migration_alias(native);
    let session = token == Some(auth::UNIFIED);
    // Before any link changes: the unified token alone is no login of the CLI.
    if session
        && !native
            .join(auth::SIDECAR)
            .symlink_metadata()
            .is_ok_and(|m| m.is_file())
    {
        return Err(io::Error::other(
            "the login's session file is gone, try again",
        ));
    }
    let mut files = Vec::new();
    for name in auth::AGY_TOKEN_FILES.into_iter().chain([auth::SIDECAR]) {
        let src = native.join(name);
        let wanted = Some(name) == token
            || (name == auth::UNIFIED && alias)
            || (name == auth::SIDECAR && session);
        // Reproduce the migration alias locally. Only regular native files
        // ever receive absolute links (and a read grant from cap).
        let link = if alias && name == auth::LEGACY {
            Path::new(auth::UNIFIED)
        } else {
            &src
        };
        if wanted && link.is_absolute() {
            if !src.symlink_metadata()?.is_file() {
                return Err(io::Error::other("unsafe login file"));
            }
            files.push(src.clone());
        }
        match binding_link(target, native, name)? {
            Entry::Absent => {}
            Entry::Link(old) if wanted && old == link => continue,
            // unlink(2) removes the name only, even if it has just changed.
            Entry::Link(_) | Entry::Written => unlinkat(target.unwrap(), name, AtFlags::empty())?,
        }
        if wanted {
            let at = target.ok_or_else(|| io::Error::from(io::ErrorKind::NotFound))?;
            symlinkat(link, at, name)?;
        }
    }
    Ok(files)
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

// Turn-writable data must be checked before export or copying anything
// into the account's forgotten-session records.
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

/// The forms of a conversation's file: agy 1.6 writes a SQLite database, earlier ones a
/// message (hgl-ai#5313). A database's log has what is not written back yet.
const DB: &str = "db";
const PB: &str = "pb";
const LOG: &str = "db-wal";

/// The file of `id` in the form `form`. Its own name may be anything a turn left there.
/// No reader follows it.
fn conversation_as(dir: &Path, id: &str, form: &str) -> io::Result<PathBuf> {
    if !id_ok(id) {
        return Err(io::Error::other("invalid conversation id"));
    }
    Ok(local(dir, Path::new(CONVERSATIONS))?.join(format!("{id}.{form}")))
}

/// The file of `id`: the database if there is one.
fn conversation(dir: &Path, id: &str) -> io::Result<PathBuf> {
    let db = conversation_as(dir, id, DB)?;
    match db.symlink_metadata() {
        Ok(_) => Ok(db),
        Err(e) if e.kind() == io::ErrorKind::NotFound => conversation_as(dir, id, PB),
        Err(e) => Err(e),
    }
}

/// The form that a conversation with these bytes has.
fn form_of(data: &[u8]) -> &'static str {
    if data.starts_with(b"SQLite format 3\0") {
        DB
    } else {
        PB
    }
}

fn selected(dir: &Path, b: &Binding, session: &str) -> Result<Tag, Refusal> {
    transaction::check(dir).map_err(|e| Refusal::io("session", e))?;
    read_tag(&dir.join(TAG), b)
        .filter(|t| {
            (t.id == session || t.name == session)
                && conversation(dir, &t.id).is_ok_and(|p| {
                    p.symlink_metadata()
                        .is_ok_and(|m| m.is_file() && m.nlink() == 1 && m.len() > 0)
                })
        })
        .ok_or_else(|| Refusal::new("no-session", "not a session of this binding"))
}

/// Hold the binding and select its session. One that is not there may be
/// one that was forgotten.
fn hold_session(login: &Path, b: &Binding, session: &str) -> Result<(Held, Tag), Refusal> {
    hold_session_with(login, b, session, || {})
}

/// `looking` runs just before the record is read for a binding with no directory.
fn hold_session_with(
    login: &Path,
    b: &Binding,
    session: &str,
    looking: impl FnOnce(),
) -> Result<(Held, Tag), Refusal> {
    let refused = |dir: Option<&Held>, e| {
        if is_forgotten(login, b, dir, session) {
            Refusal::new("forgotten", "the session was forgotten")
        } else {
            e
        }
    };
    // Without a directory the claim keeps its lock until the record is read:
    // an import meanwhile would take the session out of it.
    let mut claim = claim(login, b).map_err(|e| Refusal::io("binding", e))?;
    let Some(dir) = claim.held.take() else {
        let none = Refusal::new("no-session", "not a session of this binding");
        looking();
        return Err(refused(None, none));
    };
    settle(login, b, &dir);
    match selected(&dir, b, session) {
        Ok(tag) => Ok((dir, tag)),
        Err(e) => Err(refused(Some(&dir), e)),
    }
}

/// Whether the record names `session`, less what a turn saved since and could
/// not clear there. Cap keeps a confined turn from the record: it reads what
/// `where` carried into the binding.
fn is_forgotten(login: &Path, b: &Binding, dir: Option<&Held>, session: &str) -> bool {
    if dir.is_some_and(|dir| dir.is_saved(session)) {
        return false;
    }
    match (open_record(login, b), dir) {
        (Ok(record), _) => has_line(record, session).unwrap_or(false),
        (Err(e), Some(dir)) if e.kind() == io::ErrorKind::PermissionDenied => {
            open_session_file(&dir.join(CARRIED))
                .and_then(|copy| has_line(copy, session))
                .unwrap_or(false)
        }
        (Err(e), _) => {
            if e.kind() != io::ErrorKind::NotFound {
                tracing::warn!("reading the forgotten record: {e}");
            }
            false
        }
    }
}

/// Whether a line of `text` is `wanted`, in the memory of one buffer: a record
/// has no largest size, and a turn may have written its copy.
fn has_line(text: impl Read, wanted: &str) -> io::Result<bool> {
    let wanted = wanted.as_bytes();
    let mut text = io::BufReader::new(text);
    // How much of `wanted` this line has so far; `None`: it is another line.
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

fn open_record(login: &Path, b: &Binding) -> io::Result<fs::File> {
    let mark = binding_path(login, login::forgotten_mark(login, b))?;
    let mut options = fs::OpenOptions::new();
    options.read(true);
    open_regular(options, &mark, "the forgotten record is no regular file")
}

fn read_record(login: &Path, b: &Binding) -> io::Result<String> {
    io::read_to_string(open_record(login, b)?)
}

/// Add the name and the id of `tag` to the record, in one step and only where they are not
/// there: a forget that fails later comes again. The caller holds the binding.
fn note_forgotten(login: &Path, b: &Binding, tag: &Tag) -> io::Result<()> {
    let mut text = Vec::new();
    match open_record(login, b) {
        Ok(mut record) => {
            record.read_to_end(&mut text)?;
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        Err(e) => return Err(e),
    }
    let before = text.len();
    for entry in [&tag.name, &tag.id] {
        if has_line(text.as_slice(), entry)? {
            continue;
        }
        if text.last().is_some_and(|end| *end != b'\n') {
            text.push(b'\n');
        }
        text.extend_from_slice(entry.as_bytes());
        text.push(b'\n');
    }
    if text.len() == before {
        return Ok(());
    }
    write_record(login, b, &text)
}

/// Replace the record in one step. Its stage has one name for each binding, which the
/// caller holds: what an earlier command left there when it was cut off goes first.
fn write_record(login: &Path, b: &Binding, text: &[u8]) -> io::Result<()> {
    let mark = binding_path(login, login::forgotten_mark(login, b))?;
    private_dir(mark.parent().unwrap())?;
    let staged = staged_record(&mark);
    transaction::remove(&staged)?;
    let written = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&staged)
        .and_then(|mut file| {
            file.write_all(text)?;
            file.sync_all()
        })
        .and_then(|()| fs::rename(&staged, &mark));
    if written.is_err() {
        let _ = transaction::remove(&staged);
    }
    written
}

/// No binding's key begins with a dot.
fn staged_record(mark: &Path) -> PathBuf {
    let key = mark.file_name().unwrap().to_string_lossy();
    mark.with_file_name(format!(".{key}.new"))
}

/// Carry the forgotten record into the held binding, for the confined turn
/// that `where` prepares.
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

/// Carry the last good settings under `root` into the held binding, for the
/// same turn. They are read here, not when the command began: another command
/// may have kept and carried newer ones since.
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

/// Refuse a database whose log has what it does not have yet.
fn written_back(conversation: &Path) -> io::Result<()> {
    if conversation.extension().is_none_or(|form| form != DB) {
        return Ok(());
    }
    match conversation.with_extension(LOG).symlink_metadata() {
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        Ok(m) if m.is_file() && m.len() == 0 => Ok(()),
        Ok(_) => Err(io::Error::other(
            "the conversation is not written back to its file",
        )),
        Err(e) => Err(e),
    }
}

/// Prefix the opaque vendor file with its id to restore its name on import.
pub fn export(login: &Path, b: &Binding, session: &str, out: &Path) -> Result<Exported, Refusal> {
    let (dir, tag) = hold_session(login, b, session)?;
    let mut bytes = format!("{}\n", tag.id).into_bytes();
    let content = conversation(&dir, &tag.id)
        .and_then(|p| {
            written_back(&p)?;
            read(&p, MAX_BUNDLE - bytes.len() as u64)
        })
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
    let dir = claim(login, b).and_then(Claim::make).map_err(saving)?;
    conversations(&dir).map_err(saving)?;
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
        // Cap keeps a confined turn from the record. Leave the entry to the
        // next command, or fail: the session would still count as forgotten.
        if e.kind() != io::ErrorKind::PermissionDenied {
            tracing::warn!("clearing the forgotten mark: {e}");
        }
        dir.note_saved(tag)
            .map_err(|e| io::Error::other(format!("noting that it is not forgotten: {e}")))?;
    }
    Ok(())
}

/// Clear from the record all that turns saved and could not clear, whether or
/// not the sessions are still there. A confined turn leaves the notes.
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
        Some((_, text)) => write_record(login, b, text.as_bytes()),
        None => Ok(()),
    }
}

// Reimport or a new turn restores the saved ids and names, leaving other entries intact.
fn updated_record(
    login: &Path,
    b: &Binding,
    saved: impl Fn(&str) -> bool,
) -> io::Result<Option<(PathBuf, String)>> {
    let mark = binding_path(login, login::forgotten_mark(login, b))?;
    let text = match read_record(login, b) {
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

#[derive(Serialize, Deserialize)]
struct Message {
    role: String,
    content: String,
}

/// Where the transcripts of ended tasks are, each in `<binding's directory>.<its end>`.
fn ended_dir(login: &Path) -> io::Result<PathBuf> {
    local(login, Path::new("sessions/.ended"))
}

/// The end of a task in a directory's name, in UTC: `20261223T153856123Z`.
const ENDED: &str = "%Y%m%dT%H%M%S%3fZ";

/// Where a transcript is put together, among the ended ones and with no end in its name.
/// Only the holder of [`lock_ended`] has it, so one that is there before was cut off, and
/// its binding still has all of it.
const STAGED: &str = ".staged";

/// Held while a transcript moves in and while old ones are deleted, so that a time of
/// `0d` takes none from under its move. No binding's key begins with a dot.
fn lock_ended(login: &Path) -> io::Result<Lock> {
    let file = local(login, Path::new("sessions/.locks/.ended"))?;
    private_dir(file.parent().unwrap())?;
    Lock::wait(open_lock(&file)?)
}

/// Publish what is staged as what ended `now`, under a name that no earlier transcript
/// has: a second one of the same millisecond is `<binding>.again-2.<end>`, with the same
/// time to go. The caller holds [`lock_ended`], so the name stays free.
fn publish_ended(ended: &Path, binding: &str, now: DateTime<Utc>) -> io::Result<PathBuf> {
    let end = now.format(ENDED);
    let mut to = ended.join(format!("{binding}.{end}"));
    let mut n = 1;
    while transaction::there(&to)? {
        n += 1;
        to = ended.join(format!("{binding}.again-{n}.{end}"));
    }
    fs::rename(ended.join(STAGED), &to)?;
    Ok(to)
}

/// Have the names in `dir` outlive a crash of the host.
fn sync_dir(dir: &Path) -> io::Result<()> {
    fs::File::open(dir)?.sync_all()
}

/// Give the owner all permissions on `name` in `at`, and never on what a link there
/// leads to. rustix has no such chmod for Linux; libc's works there and on macOS.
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

/// A directory of the turn's home, opened without following a link, and with the
/// permissions that a turn took from the owner. `None`: there is no directory there.
fn open_turns_dir(at: &OwnedFd, name: &std::ffi::OsStr) -> io::Result<Option<OwnedFd>> {
    use rustix::{
        fs::{Mode, fchmod, openat},
        io::Errno,
    };
    let open = || openat(at, name, DIR, Mode::empty());
    let opened = match open() {
        // The second open tells what is there if this fails, as on a link.
        Err(Errno::ACCESS) => {
            if let Err(e) = open_up_at(at, name) {
                tracing::warn!("the permissions of the conversations: {e}");
            }
            open()
        }
        opened => opened,
    };
    let dir = match opened {
        Err(Errno::NOENT | Errno::LOOP | Errno::NOTDIR) => return Ok(None),
        opened => opened?,
    };
    fchmod(&dir, Mode::RWXU)?;
    Ok(Some(dir))
}

/// The directory `path` of the held binding, as [`open_turns_dir`] opens each part.
fn open_in_home(dir: &Held, path: &Path) -> io::Result<Option<OwnedFd>> {
    let mut at = dir.lock.0.as_fd().try_clone_to_owned()?;
    for name in path {
        let Some(next) = open_turns_dir(&at, name)? else {
            return Ok(None);
        };
        at = next;
    }
    Ok(Some(at))
}

/// Where a forget puts the conversations of a binding, each time in a directory of their
/// own, until they are kept. It is beside the bindings: whatever a process does in the
/// turn's home, the next forget finds what one that failed or was cut off left here.
fn leaving_dir(login: &Path, binding: &str) -> io::Result<PathBuf> {
    local(login, &Path::new("sessions/.leaving").join(binding))
}

/// The start of such a directory's name until all in it is kept.
const LEAVING: &str = "leaving.";
/// And after that, when nothing but its deletion is left.
const KEPT: &str = "kept.";

/// The names in `dir` that start with `start`, in order. One that is not there has none.
fn names_in(dir: &Path, start: &str) -> io::Result<Vec<String>> {
    let entries = match fs::read_dir(dir) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        entries => entries?,
    };
    let mut names = Vec::new();
    for entry in entries {
        let name = entry?.file_name().into_string();
        names.extend(name.ok().filter(|name| name.starts_with(start)));
    }
    names.sort();
    Ok(names)
}

/// Conversation files by name, with what each was like.
type Files = Vec<(String, rustix::fs::Stat)>;

/// Move the conversations out of the held binding, before that goes, and nothing else:
/// it is the turn's whole home. A link among them could lead a reader to a file that it
/// must not see, and a second name can be that of a sign-in.
///
/// They go to [`leaving_dir`] first, where no process that a turn left running finds them
/// by name. One that has a file or a directory open can write all the while. So once all is
/// published, each directory is compared with what was copied of it, also where that is
/// nothing. If they differ, those copies go, and the next forget tries again. Cut off
/// between the publication and this, the next forget keeps a second whole transcript.
fn keep(
    login: &Path,
    dir: &Held,
    now: DateTime<Utc>,
    mut reached: impl FnMut(Step),
) -> io::Result<()> {
    use rustix::fs::{CWD, renameat};
    // The binding's directory name, which also tells keys apart that differ in case.
    let binding = dir.file_name().unwrap().to_string_lossy();
    let leaving = leaving_dir(login, &binding)?;
    let path = Path::new(CONVERSATIONS);
    let conversations = path.file_name().unwrap();
    if let Some(parent) = open_in_home(dir, path.parent().unwrap())?
        && open_turns_dir(&parent, conversations)?.is_some()
    {
        private_dir(&leaving)?;
        let to = leaving.join(format!("{LEAVING}{}", uuid::Uuid::new_v4()));
        renameat(&parent, conversations, CWD, &to)?;
    }
    reached(Step::Detached);
    keep_leaving(login, &binding, now, reached)?;
    // What a process put under the old name meanwhile is the next forget's. The name is
    // looked up again: the directories above it can be others by now.
    match open_in_home(dir, path)? {
        Some(new) if !conversation_files(&new)?.is_empty() => Err(changed()),
        _ => Ok(()),
    }
}

/// Keep all that is in the [`leaving_dir`] of a binding, and delete it there. The caller
/// holds the binding, whether or not that still has a directory.
fn keep_leaving(
    login: &Path,
    binding: &str,
    now: DateTime<Utc>,
    mut reached: impl FnMut(Step),
) -> io::Result<()> {
    use rustix::fs::{CWD, Mode, openat, renameat};
    let leaving = leaving_dir(login, binding)?;
    let names = names_in(&leaving, LEAVING)?;
    if !names.is_empty() {
        let at = openat(CWD, &leaving, DIR, Mode::empty())?;
        let _lock = lock_ended(login)?;
        let mut failed = None;
        let mut published = Vec::new();
        for name in names {
            match publish(login, binding, &at, &name, now, &mut reached) {
                Ok((files, to)) => published.push((name, files, to)),
                Err(e) => {
                    failed.get_or_insert(e);
                }
            }
        }
        for (name, files, to) in published {
            let checked = open_turns_dir(&at, name.as_ref()).and_then(|from| {
                match from {
                    Some(from) => unchanged(&from, &files)?,
                    None if files.is_empty() => {}
                    None => return Err(changed()),
                }
                let kept = format!("{KEPT}{}", uuid::Uuid::new_v4());
                Ok(renameat(&at, &name, &at, kept)?)
            });
            if let Err(e) = checked {
                // All of it is still here, and each retry would add another.
                if let Some(to) = to {
                    let _ = transaction::remove(&to);
                }
                failed.get_or_insert(e);
            }
        }
        if let Some(e) = failed {
            return Err(e);
        }
    }
    for name in names_in(&leaving, KEPT)? {
        transaction::remove(&leaving.join(name))?;
    }
    // Only an empty one goes.
    let _ = fs::remove_dir(&leaving);
    Ok(())
}

/// Publish the conversations in the directory `name` of `at`, and tell what was copied and
/// where that is now. They go together, since a database without its log lacks messages:
/// checked copies are staged, and one rename publishes them. When this returns, they are on
/// the disk. The caller holds [`lock_ended`].
fn publish(
    login: &Path,
    binding: &str,
    at: &OwnedFd,
    name: &str,
    now: DateTime<Utc>,
    reached: &mut impl FnMut(Step),
) -> io::Result<(Files, Option<PathBuf>)> {
    let Some(from) = open_turns_dir(at, name.as_ref())? else {
        return Ok((Vec::new(), None));
    };
    let found = conversation_files(&from)?;
    // The owner's permissions come back first: that changes a file's state.
    for (name, _) in &found {
        open_to_copy(&from, name)?;
    }
    let files = conversation_files(&from)?;
    if !files.iter().map(|f| &f.0).eq(found.iter().map(|f| &f.0)) {
        return Err(changed());
    }
    if files.is_empty() {
        return Ok((files, None));
    }
    reached(Step::Opened);
    let ended = ended_dir(login)?;
    let staged = ended.join(STAGED);
    transaction::remove(&staged)?;
    private_dir(&staged)?;
    let published = (|| {
        // One open at a time: a binding can have more files than a process can open.
        for (name, stat) in &files {
            let file = open_to_copy(&from, name)?;
            if state(&rustix::fs::fstat(&file)?) != state(stat) {
                return Err(changed());
            }
            copy(&file, &staged.join(name))?;
            reached(Step::Copied);
        }
        unchanged(&from, &files)?;
        sync_dir(&staged)?;
        publish_ended(&ended, binding, now)
    })();
    let published = match published {
        Ok(published) => published,
        Err(e) => {
            // It can have filled the disk. The next one to hold the lock tries again.
            let _ = transaction::remove(&staged);
            return Err(e);
        }
    };
    // The second can be new too.
    if let Err(e) = sync_dir(&ended).and_then(|()| sync_dir(ended.parent().unwrap())) {
        let _ = transaction::remove(&published);
        return Err(e);
    }
    reached(Step::Published);
    Ok((files, Some(published)))
}

/// Whether the conversations in `from` are `files` still, and none came, as a log does.
fn unchanged(from: &OwnedFd, files: &[(String, rustix::fs::Stat)]) -> io::Result<()> {
    let now = conversation_files(from)?;
    let same = now.len() == files.len()
        && now
            .iter()
            .zip(files)
            .all(|((a, now), (b, then))| a == b && state(now) == state(then));
    if same { Ok(()) } else { Err(changed()) }
}

/// How far [`keep`] is, for a test that stops it there or changes a file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Step {
    Detached,
    Opened,
    Copied,
    Published,
}

fn changed() -> io::Error {
    io::Error::other("a conversation changed while it was copied")
}

/// What a write to a file, or another file in its place, changes.
fn state(stat: &rustix::fs::Stat) -> impl PartialEq + use<> {
    (
        (stat.st_dev, stat.st_ino, stat.st_mode, stat.st_nlink),
        (stat.st_size, stat.st_mtime, stat.st_mtime_nsec),
        (stat.st_ctime, stat.st_ctime_nsec),
    )
}

/// The files of conversations in `from` that have no second name, by name.
fn conversation_files(from: &OwnedFd) -> io::Result<Files> {
    use rustix::fs::{AtFlags, Dir, FileType, statat};
    let mut files = Vec::new();
    for entry in Dir::read_from(from)? {
        let entry = entry?;
        let Ok(name) = entry.file_name().to_str() else {
            continue;
        };
        let form = name.split_once('.');
        if !form.is_some_and(|(id, form)| id_ok(id) && [DB, PB, LOG].contains(&form)) {
            continue;
        }
        let stat = statat(from, name, AtFlags::SYMLINK_NOFOLLOW)?;
        if FileType::from_raw_mode(stat.st_mode as _) == FileType::RegularFile && stat.st_nlink == 1
        {
            files.push((name.to_owned(), stat));
        }
    }
    files.sort_by(|(a, _), (b, _)| a.cmp(b));
    Ok(files)
}

/// Open the conversation file `name` in `from`. It was a file with this name alone: if it
/// is not now, something writes there.
fn open_to_copy(from: &OwnedFd, name: &str) -> io::Result<fs::File> {
    use rustix::{
        fs::{Mode, OFlags, openat},
        io::Errno,
    };
    let flags = OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC;
    let open = || openat(from, name, flags, Mode::empty());
    let opened = match open() {
        Err(Errno::ACCESS) => {
            open_up_at(from, name.as_ref())?;
            open()
        }
        opened => opened,
    };
    let file = match opened {
        Err(Errno::NOENT | Errno::LOOP) => return Err(changed()),
        opened => fs::File::from(opened?),
    };
    let meta = file.metadata()?;
    if !meta.is_file() || meta.nlink() != 1 {
        return Err(changed());
    }
    Ok(file)
}

/// Copy all of `file` to the new file `to`, with its time.
fn copy(file: &fs::File, to: &Path) -> io::Result<()> {
    let meta = file.metadata()?;
    let mut copy = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(to)?;
    // No more than there is now: a writer could go on for ever.
    if io::copy(&mut file.take(meta.len()), &mut copy)? != meta.len() {
        return Err(changed());
    }
    copy.set_modified(meta.modified()?)?;
    copy.sync_all()
}

/// Delete the transcripts of the tasks that ended `keep` or longer before `now`. One that
/// cannot be deleted holds up no other.
pub fn expire(login: &Path, keep: Duration, now: DateTime<Utc>) -> io::Result<()> {
    let entries = match fs::read_dir(ended_dir(login)?) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
        entries => entries?,
    };
    let _lock = lock_ended(login)?;
    // What a forget that was cut off had staged.
    let mut failed = transaction::remove(&ended_dir(login)?.join(STAGED));
    for entry in entries {
        let entry = entry?;
        let name = entry.file_name();
        let ended = name
            .to_str()
            .and_then(|n| NaiveDateTime::parse_from_str(n.rsplit('.').next()?, ENDED).ok());
        // An end in the future has no age.
        let age = ended.and_then(|e| (now - e.and_utc()).to_std().ok());
        if age.is_some_and(|age| age >= keep) {
            match transaction::remove(&entry.path()) {
                // Another command deleted it before this one had the lock.
                Err(e) if e.kind() != io::ErrorKind::NotFound => failed = Err(e),
                _ => {}
            }
        }
    }
    failed
}

/// Where a `forget` stages a transcript in the layout that seat-codex has. No `forget` of
/// this adaptor writes it, so nothing here would ever clear it.
pub const ENDING: &str = "sessions/.ending";

/// What interrupted commands left under a login.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Leftovers {
    /// The bindings whose import blocks export and turns, by directory name.
    pub imports: Vec<String>,
    /// How many entries [`ENDING`] has.
    pub ending: usize,
}

/// Look for [`Leftovers`]. It only reads, and takes no lock: a lock would refuse a command
/// that starts meanwhile. So an import that runs now can be among them. A binding whose own
/// permissions a turn took is not: the next command gives them back before it looks.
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
        // No binding's key begins with a dot.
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

/// Remove the binding's copy: its directory, and nothing of another binding. The names
/// it held are noted, so that a forgotten session is not continued, and its conversations
/// are kept until [`expire`] deletes them. `false`: there was nothing to forget.
pub fn forget(login: &Path, b: &Binding, now: DateTime<Utc>) -> std::io::Result<bool> {
    // Which step failed, for the operator: the bridge tries again and again.
    let failed =
        |step: &'static str| move |e: io::Error| io::Error::new(e.kind(), format!("{step}: {e}"));
    let keeping = "keeping the transcript";
    let mut claim = claim(login, b)?;
    let Some(dir) = claim.held.take() else {
        // A forget that failed can have left its conversations, and the binding be gone.
        let left = leaving_dir(login, &b.key())?.symlink_metadata().is_ok();
        keep_leaving(login, &b.key(), now, |_| {}).map_err(failed(keeping))?;
        return Ok(left);
    };
    // The directory goes whatever a turn left in it. Recovery only finds the
    // name of the prior session.
    if let Err(e) = transaction::recover(&dir) {
        tracing::warn!("forgetting with an unrecovered import: {e}");
    }
    settle(login, b, &dir);
    if let Some(tag) = read_tag(&dir.join(TAG), b) {
        note_forgotten(login, b, &tag).map_err(failed("noting what is forgotten"))?;
    }
    keep(login, &dir, now, |_| {}).map_err(failed(keeping))?;
    // By its path: what has that by now can be another directory.
    dir.check()
        .and_then(|()| transaction::remove(&dir))
        .map_err(failed("removing the binding"))?;
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// `s` seconds after the day that these tests play in began.
    fn at(s: i64) -> DateTime<Utc> {
        let day = DateTime::parse_from_rfc3339("2026-12-23T00:00:00Z").unwrap();
        day.with_timezone(&Utc) + chrono::Duration::seconds(s)
    }

    fn forget(login: &Path, b: &Binding) -> io::Result<bool> {
        super::forget(login, b, at(0))
    }

    #[test]
    fn only_a_refused_look_makes_an_existing_directory_a_refusal() {
        let no = || Err(io::ErrorKind::PermissionDenied.into());
        let exists = io::ErrorKind::AlreadyExists.into();
        assert!(kept_out(&exists, no));
        assert!(!kept_out(&exists, || Ok(())));
        assert!(!kept_out(&io::ErrorKind::NotFound.into(), no));
        assert!(kept_out(&io::ErrorKind::PermissionDenied.into(), || Ok(())));
    }

    integration_case!();

    /// The directories of the kept transcripts, by name.
    fn ended(login: &Path) -> Vec<PathBuf> {
        let dirs = ended_dir(login).unwrap().read_dir();
        let mut dirs: Vec<_> = dirs
            .into_iter()
            .flatten()
            .map(|e| e.unwrap().path())
            .collect();
        dirs.sort();
        dirs
    }

    /// #4655, on a played clock: read until its time is up, and gone after it.
    #[test]
    fn a_forgotten_transcript_is_kept_for_its_time_and_not_continued() {
        let root = tempfile::tempdir().unwrap();
        let login = root.path();
        let days = |n: u64| Duration::from_secs(n * 86_400);
        let b = worker();
        import_as(login, b"C1\nfirst").unwrap();
        let dir = directory(login, &b).unwrap();
        // Nothing else of the turn's home is kept, whatever name it has.
        let secret = login.join("secret");
        fs::write(&secret, "secret").unwrap();
        fs::write(dir.join(auth::NATIVE).join(auth::UNIFIED), "a sign-in").unwrap();
        let conversations = dir.join(CONVERSATIONS);
        fs::write(conversations.join(auth::UNIFIED), "a sign-in").unwrap();
        fs::write(conversations.join("cache.bin"), "cache").unwrap();
        fs::create_dir(conversations.join("D1.pb")).unwrap();
        std::os::unix::fs::symlink(&secret, conversations.join("L1.pb")).unwrap();
        fs::hard_link(&secret, conversations.join("H1.pb")).unwrap();
        // Two names of one file, both here.
        fs::write(conversations.join("T1.pb"), "twice").unwrap();
        fs::hard_link(conversations.join("T1.pb"), conversations.join("T2.pb")).unwrap();
        // An earlier conversation of the task is one too.
        let earlier = conversations.join("C0.pb");
        fs::write(&earlier, "earlier").unwrap();
        fs::set_permissions(&earlier, fs::Permissions::from_mode(0o000)).unwrap();
        assert!(forget(login, &b).unwrap());
        assert!(!dir.exists());
        let first = ended(login);
        let name = first[0].file_name().unwrap().to_str().unwrap();
        assert_eq!(name, "worker.impl.demo.12.1.20261223T000000000Z");
        assert_eq!(first[0].read_dir().unwrap().count(), 2);
        assert_eq!(fs::read(first[0].join("C1.pb")).unwrap(), b"first");
        assert_eq!(fs::read(first[0].join("C0.pb")).unwrap(), b"earlier");
        assert_eq!(fs::read(&secret).unwrap(), b"secret");
        let again = resume(login, &b, "C1", "model").err().unwrap();
        assert_eq!(again.code, Some("forgotten"));

        // The binding again, ended a day later: a transcript of its own.
        import_as(login, b"C1\nsecond").unwrap();
        assert!(super::forget(login, &b, at(86_400)).unwrap());
        // One that no session ran in leaves none.
        drop(prepare(login, &b).unwrap());
        assert!(super::forget(login, &b, at(90_000)).unwrap());
        assert_eq!(ended(login).len(), 2);

        let end = 14 * 86_400;
        expire(login, days(14), at(end - 1)).unwrap();
        assert_eq!(ended(login).len(), 2);
        expire(login, days(14), at(end)).unwrap();
        let left = ended(login);
        assert_eq!(left.len(), 1);
        assert_eq!(fs::read(left[0].join("C1.pb")).unwrap(), b"second");
        // A longer time holds for what is there already, and so does a shorter one.
        expire(login, days(30), at(end + 86_400)).unwrap();
        assert_eq!(ended(login).len(), 1);
        expire(login, days(14), at(end + 86_400)).unwrap();
        assert!(ended(login).is_empty());
    }

    /// #7900: a database and its log are one transcript, wherever a forget is cut off.
    #[test]
    fn a_forget_that_is_cut_off_splits_no_transcript() {
        let root = tempfile::tempdir().unwrap();
        let login = root.path();
        let b = worker();
        let files = [
            ("C1.db", &b"SQLite format 3\0data"[..]),
            ("C1.db-wal", b"log"),
        ];
        let whole = |dir: &Path| {
            assert_eq!(dir.read_dir().unwrap().count(), files.len());
            for (name, bytes) in files {
                assert_eq!(fs::read(dir.join(name)).unwrap(), bytes, "{name}");
            }
        };
        // The step to stop at, and how often it is reached by then.
        for (stop, times) in [
            (Step::Detached, 1),
            (Step::Copied, 1),
            (Step::Copied, 2),
            (Step::Published, 1),
        ] {
            import_as(login, b"C1\nSQLite format 3\0data").unwrap();
            let held = prepare(login, &b).unwrap();
            fs::write(held.join(CONVERSATIONS).join("C1.db-wal"), "log").unwrap();
            stopped(|| {
                let mut left = times;
                keep(login, &held, at(0), |step| {
                    left -= i32::from(step == stop);
                    assert!(left > 0, "stopped");
                })
            });
            whole(&leaving(&held)[0]);
            drop(held);
            let found = ended(login);
            let published = usize::from(stop == Step::Published);
            match stop {
                Step::Published => whole(&found[0]),
                Step::Detached => assert!(found.is_empty()),
                _ => assert!(found[0].ends_with(STAGED)),
            }
            // Whoever is next clears what was staged, and nothing else.
            if times == 1 {
                expire(login, Duration::from_secs(60), at(1)).unwrap();
                assert_eq!(ended(login).len(), published);
            }
            assert!(super::forget(login, &b, at(2)).unwrap());
            let kept = ended(login);
            assert_eq!(kept.len(), 1 + published);
            kept.iter().for_each(|dir| whole(dir));
            expire(login, Duration::ZERO, at(2)).unwrap();
            assert!(ended(login).is_empty());
        }
    }

    /// As a process that stops in `keep`.
    fn stopped(keep: impl FnOnce() -> io::Result<()>) {
        let keep = std::panic::AssertUnwindSafe(keep);
        assert!(std::panic::catch_unwind(keep).is_err());
    }

    /// The conversations that a forget took from the binding and has not kept.
    fn leaving(binding: &Path) -> Vec<PathBuf> {
        let name = binding.file_name().unwrap();
        let dir = binding.with_file_name(".leaving").join(name);
        let names = names_in(&dir, LEAVING).unwrap();
        names.iter().map(|name| dir.join(name)).collect()
    }

    /// The contents of all kept files, in order.
    fn texts(login: &Path) -> Vec<String> {
        let files = ended(login)
            .into_iter()
            .flat_map(|dir| dir.read_dir().unwrap());
        let mut texts: Vec<_> = files
            .map(|file| fs::read_to_string(file.unwrap().path()).unwrap())
            .collect();
        texts.sort();
        texts
    }

    /// A process can replace the directories above the conversations at any time.
    #[test]
    fn a_replaced_parent_hides_no_conversation_from_a_forget() {
        for (name, when, cut_off) in [
            ("between two forgets", Step::Detached, true),
            ("during one", Step::Published, false),
        ] {
            let root = tempfile::tempdir().unwrap();
            let login = root.path();
            let b = worker();
            import_as(login, b"C1\ndata").unwrap();
            let held = prepare(login, &b).unwrap();
            let conversations = held.join(CONVERSATIONS);
            let replace = || {
                let parent = conversations.parent().unwrap();
                fs::rename(parent, held.join("moved")).unwrap();
                fs::create_dir_all(&conversations).unwrap();
                fs::write(conversations.join("C2.pb"), "new").unwrap();
            };
            let forget_once = || {
                keep(login, &held, at(0), |step| {
                    if step == when {
                        assert!(!cut_off, "stopped");
                        replace();
                    }
                })
            };
            if cut_off {
                stopped(forget_once);
                replace();
            } else {
                forget_once().expect_err(name);
            }
            drop(held);
            assert!(super::forget(login, &b, at(1)).unwrap(), "{name}");
            assert_eq!(texts(login), ["data", "new"], "{name}");
        }
    }

    /// A turn without a sandbox can move the binding's directory too.
    #[test]
    fn what_a_forget_left_is_kept_without_the_binding() {
        let root = tempfile::tempdir().unwrap();
        let login = root.path();
        let b = worker();
        import_as(login, b"C1\ndata").unwrap();
        let held = prepare(login, &b).unwrap();
        stopped(|| keep(login, &held, at(0), |_| panic!("stopped")));
        fs::remove_dir_all(&*held).unwrap();
        drop(held);
        assert!(super::forget(login, &b, at(1)).unwrap());
        assert_eq!(texts(login), ["data"]);
        assert!(!super::forget(login, &b, at(2)).unwrap());
    }

    /// A process that has an empty directory open can still write a conversation there.
    #[test]
    fn a_conversation_in_a_directory_that_was_empty_is_kept() {
        let root = tempfile::tempdir().unwrap();
        let login = root.path();
        let b = worker();
        let held = prepare(login, &b).unwrap();
        stopped(|| keep(login, &held, at(0), |_| panic!("stopped")));
        let empty = leaving(&held).remove(0);
        drop(held);
        import_as(login, b"C1\ndata").unwrap();
        let held = prepare(login, &b).unwrap();
        let refused = keep(login, &held, at(1), |step| {
            if step == Step::Published {
                fs::write(empty.join("C2.pb"), "new").unwrap();
            }
        });
        assert!(refused.unwrap_err().to_string().contains("changed"));
        // The other one is kept, and not again.
        assert_eq!(texts(login), ["data"]);
        drop(held);
        assert!(super::forget(login, &b, at(2)).unwrap());
        assert_eq!(texts(login), ["data", "new"]);
        // Nothing of the binding is left beside it.
        let name = login::binding_dir(login, &b);
        let name = name.file_name().unwrap().to_str().unwrap();
        assert!(!leaving_dir(login, name).unwrap().exists());
    }

    /// A forget that fails once the transcript is kept does not keep it again.
    #[test]
    fn a_kept_transcript_is_not_kept_again() {
        let root = tempfile::tempdir().unwrap();
        let login = root.path();
        let b = worker();
        import_as(login, b"C1\ndata").unwrap();
        let held = prepare(login, &b).unwrap();
        keep(login, &held, at(0), |_| {}).unwrap();
        drop(held);
        assert!(super::forget(login, &b, at(1)).unwrap());
        assert_eq!(ended(login).len(), 1);
    }

    /// A process that a turn left running can write until the directory goes.
    #[test]
    fn a_transcript_that_changes_while_it_is_copied_is_not_published() {
        type Change = fn(&Path);
        let cases: [(&str, Step, Change); 8] = [
            ("cut short", Step::Opened, |dir| {
                fs::write(dir.join("C1.db-wal"), "l").unwrap()
            }),
            ("gone", Step::Opened, |dir| {
                fs::remove_file(dir.join("C1.db-wal")).unwrap()
            }),
            ("a link", Step::Opened, |dir| {
                fs::remove_file(dir.join("C1.db-wal")).unwrap();
                std::os::unix::fs::symlink("C1.db", dir.join("C1.db-wal")).unwrap();
            }),
            ("another file", Step::Copied, |dir| {
                fs::write(dir.join("new"), "log").unwrap();
                fs::rename(dir.join("new"), dir.join("C1.db-wal")).unwrap();
            }),
            ("longer", Step::Copied, |dir| {
                fs::write(dir.join("C1.db-wal"), "log and more").unwrap()
            }),
            ("a file more", Step::Copied, |dir| {
                fs::write(dir.join("C2.db-wal"), "log").unwrap()
            }),
            ("longer once it is published", Step::Published, |dir| {
                fs::write(dir.join("C1.db-wal"), "log and more").unwrap()
            }),
            ("another directory", Step::Published, |dir| {
                fs::rename(dir, dir.with_file_name("moved")).unwrap();
                fs::create_dir(dir).unwrap();
                fs::write(dir.join("C1.db"), "another").unwrap();
            }),
        ];
        for (name, when, change) in cases {
            let root = tempfile::tempdir().unwrap();
            let login = root.path();
            let b = worker();
            import_as(login, b"C1\nSQLite format 3\0data").unwrap();
            let held = prepare(login, &b).unwrap();
            fs::write(held.join(CONVERSATIONS).join("C1.db-wal"), "log").unwrap();
            let refused = keep(login, &held, at(0), |step| {
                if step == when {
                    change(&leaving(&held)[0]);
                }
            });
            assert_eq!(
                refused.expect_err(name).to_string(),
                "a conversation changed while it was copied",
                "{name}"
            );
            assert!(ended(login).is_empty(), "{name}");
            assert!(leaving(&held)[0].join("C1.db").exists(), "{name}");
            drop(held);
            assert!(forget(login, &b).unwrap(), "{name}");
            assert_eq!(ended(login).len(), 1, "{name}");
        }
    }

    /// A writer that has a file open needs no name. What it adds before the conversations
    /// are kept is in what the next forget keeps, however this one ended.
    #[test]
    fn a_write_while_a_forget_ends_early_is_kept_by_the_next() {
        for (name, cut_off, taken_again) in [
            ("refused", false, false),
            ("cut off", true, false),
            ("refused, and the name is taken", false, true),
            ("cut off, and the name is taken", true, true),
        ] {
            let root = tempfile::tempdir().unwrap();
            let login = root.path();
            let b = worker();
            import_as(login, b"C1\ndata").unwrap();
            let held = prepare(login, &b).unwrap();
            let conversations = held.join(CONVERSATIONS);
            let file = conversations.join("C1.pb");
            let mut writer = fs::OpenOptions::new().append(true).open(file).unwrap();
            let ends = || {
                keep(login, &held, at(0), |step| {
                    if step != Step::Published {
                        return;
                    }
                    writer.write_all(b", late").unwrap();
                    if taken_again {
                        fs::create_dir(&conversations).unwrap();
                        fs::write(conversations.join("C2.pb"), "new").unwrap();
                    }
                    assert!(!cut_off, "stopped");
                })
            };
            if cut_off {
                stopped(ends);
            } else {
                let error = { ends }().expect_err(name).to_string();
                assert!(error.contains("changed"), "{name}: {error}");
            }
            // Only one that was cut off leaves what it published.
            assert_eq!(ended(login).len(), usize::from(cut_off), "{name}");
            drop(held);
            assert!(super::forget(login, &b, at(1)).unwrap(), "{name}");
            let mut expected = vec!["data, late"];
            if cut_off {
                expected.insert(0, "data");
            }
            if taken_again {
                expected.push("new");
            }
            assert_eq!(texts(login), expected, "{name}");
        }
    }

    /// One that is written under the old name during a forget is not deleted with the rest.
    #[test]
    fn a_conversation_that_comes_during_a_forget_is_kept_by_the_next() {
        let root = tempfile::tempdir().unwrap();
        let login = root.path();
        let b = worker();
        import_as(login, b"C1\ndata").unwrap();
        let held = prepare(login, &b).unwrap();
        let conversations = held.join(CONVERSATIONS);
        let refused = keep(login, &held, at(0), |step| {
            if step == Step::Published {
                fs::create_dir(&conversations).unwrap();
                fs::write(conversations.join("C2.pb"), "new").unwrap();
            }
        });
        assert!(refused.unwrap_err().to_string().contains("changed"));
        drop(held);
        assert!(super::forget(login, &b, at(1)).unwrap());
        let kept = ended(login);
        assert_eq!(kept.len(), 2);
        assert_eq!(fs::read(kept[0].join("C1.pb")).unwrap(), b"data");
        assert_eq!(fs::read(kept[1].join("C2.pb")).unwrap(), b"new");
    }

    /// A second end in the same millisecond replaces no transcript.
    #[test]
    fn ends_at_one_time_keep_a_transcript_each() {
        let root = tempfile::tempdir().unwrap();
        let login = root.path();
        for text in ["C1\nfirst", "C1\nsecond", "C1\nthird"] {
            import_as(login, text.as_bytes()).unwrap();
            assert!(forget(login, &worker()).unwrap());
        }
        let mut kept: Vec<_> = ended(login)
            .iter()
            .map(|dir| fs::read_to_string(dir.join("C1.pb")).unwrap())
            .collect();
        kept.sort();
        assert_eq!(kept, ["first", "second", "third"]);
        // All have the same time to go.
        let time = Duration::from_secs(60);
        expire(login, time, at(59)).unwrap();
        assert_eq!(ended(login).len(), 3);
        expire(login, time, at(60)).unwrap();
        assert!(ended(login).is_empty());
    }

    /// With a time of `0d`, a command that deletes never fails a forget.
    #[test]
    fn deleting_waits_for_a_transcript_that_moves_in() {
        let root = tempfile::tempdir().unwrap();
        let login = root.path();
        std::thread::scope(|s| {
            s.spawn(|| {
                for _ in 0..200 {
                    expire(login, Duration::ZERO, at(60)).unwrap();
                }
            });
            for _ in 0..50 {
                import_as(login, b"C1\ndata").unwrap();
                assert!(forget(login, &worker()).unwrap());
            }
        });
        expire(login, Duration::ZERO, at(60)).unwrap();
        assert!(ended(login).is_empty());
    }

    /// The repair of a directory's permissions stops at a link in its place.
    #[test]
    fn permissions_are_given_back_to_a_directory_and_not_through_a_link() {
        let root = tempfile::tempdir().unwrap();
        let at = OwnedFd::from(fs::File::open(root.path()).unwrap());
        let mode = |name: &str| root.path().join(name).metadata().unwrap().mode() & 0o777;
        for name in ["taken", "outside"] {
            let dir = root.path().join(name);
            fs::create_dir(&dir).unwrap();
            fs::set_permissions(dir, fs::Permissions::from_mode(0o500)).unwrap();
        }
        std::os::unix::fs::symlink("outside", root.path().join("link")).unwrap();
        open_up_at(&at, "taken".as_ref()).unwrap();
        // An error on Linux; on macOS the link's own permissions change.
        let _ = open_up_at(&at, "link".as_ref());
        assert_eq!((mode("taken"), mode("outside")), (0o700, 0o500));
    }

    /// A turn can put a link in the place of any parent of its conversations.
    #[test]
    fn a_redirected_conversation_directory_leaves_no_transcript() {
        for parent in [".gemini", ".gemini/antigravity-cli", CONVERSATIONS] {
            let root = tempfile::tempdir().unwrap();
            let login = root.path();
            import_as(login, b"C1\ndata").unwrap();
            let dir = directory(login, &worker()).unwrap();
            let outside = login.join("outside");
            fs::rename(dir.join(parent), &outside).unwrap();
            std::os::unix::fs::symlink(&outside, dir.join(parent)).unwrap();
            assert!(forget(login, &worker()).unwrap(), "{parent}");
            assert!(!dir.exists() && ended(login).is_empty(), "{parent}");
            let rest = Path::new(CONVERSATIONS).strip_prefix(parent).unwrap();
            let file = outside.join(rest).join("C1.pb");
            assert_eq!(fs::read(file).unwrap(), b"data", "{parent}");
        }
    }

    #[test]
    fn a_database_is_a_conversation_like_a_message_file() {
        let root = tempfile::tempdir().unwrap();
        let login = root.path();
        let b = worker();
        let bundle = b"C1\nSQLite format 3\0first";
        import_as(login, bundle).unwrap();
        let dir = directory(login, &b).unwrap();
        let file = dir.join(CONVERSATIONS).join("C1.db");
        assert_eq!(fs::read(&file).unwrap(), bundle[3..]);
        // What a turn left in the earlier form does not hide it.
        fs::write(file.with_extension(PB), "earlier").unwrap();
        assert_eq!(conversation(&dir, "C1").unwrap(), file);
        assert_eq!(resume(login, &b, "C1", "model").ok().unwrap().1, "C1");
        let out = login.join("bundle");
        export(login, &b, "C1", &out).ok().unwrap();
        assert_eq!(fs::read(&out).unwrap(), bundle);
        let log = file.with_extension(LOG);
        fs::write(&log, "").unwrap();
        export(login, &b, "C1", &login.join("empty log"))
            .ok()
            .unwrap();
        fs::write(&log, "not written back").unwrap();
        let refused = export(login, &b, "C1", &login.join("later")).err().unwrap();
        assert!(refused.error.contains("not written back"));

        fs::write(file.with_extension("db-shm"), "shared memory").unwrap();
        assert!(forget(login, &b).unwrap());
        let mut kept: Vec<_> = ended(login)[0]
            .read_dir()
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect();
        kept.sort();
        assert_eq!(kept, ["C1.db", "C1.db-wal", "C1.pb"]);
    }

    /// Whatever a turn left under a name of the conversation, an import replaces it: a
    /// database would hide a message file, and an old log would change a new database.
    #[test]
    fn an_import_replaces_every_file_of_its_conversation() {
        let leave: [fn(&Path); 3] = [
            |p| fs::write(p, "left").unwrap(),
            |p| std::os::unix::fs::symlink("/", p).unwrap(),
            |p| {
                fs::create_dir_all(p.join("in")).unwrap();
                fs::set_permissions(p, fs::Permissions::from_mode(0o000)).unwrap();
            },
        ];
        for bundle in [&b"C1\nSQLite format 3\0new"[..], b"C1\nnew"] {
            for leave in leave {
                let root = tempfile::tempdir().unwrap();
                let login = root.path();
                let b = worker();
                import_as(login, b"C1\nfirst").unwrap();
                let dir = directory(login, &b).unwrap();
                let conversations = dir.join(CONVERSATIONS);
                for form in [PB, DB, LOG, "db-shm"] {
                    let file = conversations.join(format!("C1.{form}"));
                    transaction::remove(&file).unwrap();
                    leave(&file);
                }
                import_as(login, bundle).unwrap();
                assert_eq!(conversations.read_dir().unwrap().count(), 1);
                let out = login.join("bundle");
                export(login, &b, "C1", &out).ok().unwrap();
                assert_eq!(fs::read(&out).unwrap(), bundle);
            }
        }
    }

    #[test]
    fn a_failed_import_restores_the_prior_database() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path();
        // The longest id that there is.
        let id = "C".repeat(128);
        let file = |form| conversation_as(dir, &id, form).unwrap();
        private_dir(file(DB).parent().unwrap()).unwrap();
        fs::write(file(DB), "original").unwrap();
        fs::write(file(LOG), "its log").unwrap();
        for new in [&b"SQLite format 3\0new"[..], b"new"] {
            let result = transaction::install(dir, &id, new, b"new tag", b"", |_| {
                assert_eq!(fs::read(file(form_of(new)))?, new);
                assert!(!file(LOG).exists());
                Err(io::Error::other("mark installation failed"))
            });
            assert_eq!(result.unwrap_err().to_string(), "mark installation failed");
            assert_eq!(fs::read(file(DB)).unwrap(), b"original");
            assert_eq!(fs::read(file(LOG)).unwrap(), b"its log");
            assert!(!file(PB).exists() && !dir.join(TAG).exists());
        }
    }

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
            let dir = prepare(login, &binding).unwrap().to_path_buf();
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
            assert_eq!(read_tag(&dir.join(TAG), &binding).unwrap(), replacement);
            let out = login.join("bundle");
            for key in ["C1", &original.name] {
                assert!(resume(login, &binding, key, "model").is_err());
                let err = export(login, &binding, key, &out).err().unwrap();
                assert_eq!(err.code, forgotten.then_some("forgotten"));
                assert!(!out.exists());
            }
            assert!(prepare(login, &binding).is_err());
            if !forgotten {
                transaction::recover(&dir).unwrap();
                assert_eq!(fs::read(&data).unwrap(), b"original");
                assert_eq!(read_tag(&dir.join(TAG), &binding).unwrap(), original);
            }
            full(b"C1\nretry").unwrap();
            assert_eq!(resume(login, &binding, "C1", "model").unwrap().1, "C1");
            export(login, &binding, &original.name, &out).unwrap();
            assert_eq!(fs::read(out).unwrap(), b"C1\nretry");
        }
    }

    fn worker() -> Binding {
        Binding::from_value(&json!({
            "seat":{"kind":"worker","role":"impl","repo":"demo","issue":12},"number":1
        }))
        .unwrap()
    }

    fn import_as(login: &Path, bytes: &[u8]) -> Result<Tag, Refusal> {
        import(
            login,
            &worker(),
            bytes,
            Level::Full,
            "model",
            "1.6",
            "model",
        )
    }

    /// #2801: a turn has the binding as its HOME and can leave anything in it.
    #[test]
    fn what_a_turn_left_in_the_binding_never_wedges_import_or_forget() {
        use std::os::unix::fs::symlink;
        let outside = tempfile::tempdir().unwrap();
        let kept = outside.path().join("kept");
        fs::write(&kept, "kept").unwrap();
        let locked = |dir: &Path| {
            fs::create_dir_all(dir.join("inner")).unwrap();
            fs::write(dir.join("inner/file"), "x").unwrap();
            for d in [&dir.join("inner"), dir] {
                fs::set_permissions(d, fs::Permissions::from_mode(0o000)).unwrap();
            }
        };
        let record = |dir: &Path, id: &str| {
            fs::create_dir(dir.join(".hgl-import")).unwrap();
            fs::write(dir.join(".hgl-import/pending"), "").unwrap();
            fs::write(dir.join(".hgl-import/id"), id).unwrap();
        };
        let work = |dir: &Path| dir.join(".hgl-import");
        let retag = |dir: &Path| {
            fs::remove_file(dir.join(TAG)).unwrap();
            dir.join(TAG)
        };
        type Leave<'a> = &'a dyn Fn(&Path);
        let bare = |dir: &Path, mode| {
            fs::set_permissions(dir, fs::Permissions::from_mode(mode)).unwrap();
        };
        let cases: [(&str, Leave); 17] = [
            ("binding is unreadable", &|d| bare(d, 0o300)),
            ("binding is locked", &|d| bare(d, 0o000)),
            ("binding is read-only", &|d| bare(d, 0o500)),
            ("conversations are read-only", &|d| {
                bare(&d.join(CONVERSATIONS), 0o500)
            }),
            ("vendor directory is locked", &|d| {
                bare(&d.join(".gemini"), 0o000)
            }),
            ("conversation is a link", &|d| {
                let file = conversation(d, "C1").unwrap();
                fs::remove_file(&file).unwrap();
                symlink(&kept, file).unwrap();
            }),
            ("record without an id", &|d| {
                fs::create_dir_all(work(d).join("pending")).unwrap()
            }),
            ("record of a path", &|d| record(d, "../../other")),
            ("record with a directory for a backup", &|d| {
                record(d, "C1");
                locked(&work(d).join("data"));
            }),
            ("record is a file", &|d| fs::write(work(d), "x").unwrap()),
            ("record is a link", &|d| {
                symlink(outside.path(), work(d)).unwrap()
            }),
            ("record is locked", &|d| locked(&work(d))),
            ("tag is a link", &|d| symlink(&kept, retag(d)).unwrap()),
            ("tag is a directory", &|d| locked(&retag(d))),
            ("tag is oversized", &|d| {
                fs::write(retag(d), vec![b' '; MAX_TAG as usize + 1]).unwrap()
            }),
            ("tag has a second name", &|d| {
                fs::hard_link(d.join(TAG), d.join("second")).unwrap()
            }),
            ("conversation is a directory", &|d| {
                let file = conversation(d, "C1").unwrap();
                fs::remove_file(&file).unwrap();
                locked(&file);
            }),
        ];
        for (name, leave) in cases {
            for forgets in [true, false] {
                let root = tempfile::tempdir().unwrap();
                let login = root.path();
                import_as(login, b"C1\noriginal").unwrap();
                let dir = directory(login, &worker()).unwrap();
                leave(&dir);
                if forgets {
                    assert!(forget(login, &worker()).expect(name), "{name}");
                    assert!(!dir.exists(), "{name}");
                    // What else a turn left does not cost the transcript.
                    let found = ended(login);
                    if ["conversation is a link", "conversation is a directory"].contains(&name) {
                        assert!(found.is_empty(), "{name}");
                    } else {
                        let text = fs::read(found[0].join("C1.pb")).expect(name);
                        assert_eq!(text, b"original", "{name}");
                    }
                } else {
                    import_as(login, b"C1\nnew").expect(name);
                    let out = login.join("bundle");
                    export(login, &worker(), "C1", &out).expect(name);
                    assert_eq!(fs::read(out).unwrap(), b"C1\nnew", "{name}");
                    assert!(!work(&dir).exists(), "{name}");
                }
                assert_eq!(fs::read(&kept).unwrap(), b"kept", "{name}");
                assert_eq!(outside.path().read_dir().unwrap().count(), 1, "{name}");
            }
        }
    }

    /// A failed restore is not a turn's forgery: its backups and flag stay.
    #[test]
    fn a_genuine_record_survives_a_failed_recovery() {
        let root = tempfile::tempdir().unwrap();
        let login = root.path();
        import_as(login, b"C1\noriginal").unwrap();
        let dir = directory(login, &worker()).unwrap();
        let data = conversation(&dir, "C1").unwrap();
        let parent = data.parent().unwrap();
        let moved = dir.join("moved");
        // As a process that stops after both replacements.
        let tag = fs::read(dir.join(TAG)).unwrap();
        let stopped = std::panic::catch_unwind(|| {
            transaction::install(&dir, "C1", b"new", &tag, b"", |_| panic!("stopped"))
        });
        assert!(stopped.is_err());
        assert_eq!(fs::read(&data).unwrap(), b"new");
        // A file in the way fails the restore even for a privileged user.
        fs::rename(parent, &moved).unwrap();
        fs::write(parent, "blocked").unwrap();
        for _ in 0..2 {
            assert!(transaction::recover(&dir).is_err());
            assert!(import_as(login, b"C1\nretry").is_err());
            assert!(transaction::check(&dir).is_err(), "still pending");
        }
        fs::remove_file(parent).unwrap();
        fs::rename(moved, parent).unwrap();
        let out = login.join("bundle");
        assert!(export(login, &worker(), "C1", &out).is_err());
        transaction::recover(&dir).unwrap();
        export(login, &worker(), "C1", &out).unwrap();
        assert_eq!(fs::read(out).unwrap(), b"C1\noriginal");
    }

    /// A turn can take the owner's permissions from a genuine record too: it
    /// is restored, not taken for a malformed one.
    #[test]
    fn a_genuine_record_that_became_unreadable_is_restored() {
        let root = tempfile::tempdir().unwrap();
        let login = root.path();
        import_as(login, b"C1\noriginal").unwrap();
        let dir = directory(login, &worker()).unwrap();
        let tag = fs::read(dir.join(TAG)).unwrap();
        let stopped = std::panic::catch_unwind(|| {
            transaction::install(&dir, "C1", b"new", &tag, b"", |_| panic!("stopped"))
        });
        assert!(stopped.is_err());
        for name in ["id", "data", "tag", "pending"] {
            let file = dir.join(".hgl-import").join(name);
            fs::set_permissions(file, fs::Permissions::from_mode(0o000)).unwrap();
        }
        transaction::recover(&dir).unwrap();
        let out = login.join("bundle");
        export(login, &worker(), "C1", &out).unwrap();
        assert_eq!(fs::read(out).unwrap(), b"C1\noriginal");
        assert_eq!(fs::read(dir.join(TAG)).unwrap(), tag);
    }

    /// The writes of a turn follow the held directory, whatever has its path.
    #[test]
    fn a_write_never_reaches_the_successor_of_a_moved_binding() {
        let root = tempfile::tempdir().unwrap();
        let login = root.path();
        let held = prepare(login, &worker()).unwrap();
        let moved = login.join("moved");
        fs::rename(&*held, &moved).unwrap();
        private_dir(&held).unwrap();
        // As a move between the check of the path and the write.
        write_at(&held.lock.0, TAG, b"tag").unwrap();
        assert_eq!(fs::read(moved.join(TAG)).unwrap(), b"tag");
        assert!(held.write(TAG, b"other").is_err());
        assert!(held.write_capture(b"{}").is_err());
        assert_eq!(fs::read(moved.join(TAG)).unwrap(), b"tag");
        assert_eq!(held.read_dir().unwrap().count(), 0);
        // A failed write leaves no temporary file.
        fs::create_dir(moved.join("taken")).unwrap();
        let before = moved.read_dir().unwrap().count();
        assert!(write_at(&held.lock.0, "taken", b"x").is_err());
        assert_eq!(moved.read_dir().unwrap().count(), before);
    }

    /// #2816: captures are written privately (0600) and never through a symlink.
    #[test]
    fn captures_are_private_and_never_follow_symlinks() {
        let root = tempfile::tempdir().unwrap();
        let login = root.path();
        let held = prepare(login, &worker()).unwrap();
        let file = held.write_capture(br#"{"summary":"ok"}"#).unwrap();
        let meta = file.symlink_metadata().unwrap();
        assert!(meta.is_file());
        assert_eq!(meta.mode() & 0o777, 0o600);
        assert_eq!(fs::read(&file).unwrap(), br#"{"summary":"ok"}"#);

        let outside = tempfile::tempdir().unwrap();
        let captures = held.join("captures");
        fs::remove_dir_all(&captures).unwrap();
        std::os::unix::fs::symlink(outside.path(), &captures).unwrap();
        assert!(held.write_capture(br#"{"summary":"no"}"#).is_err());
        assert_eq!(outside.path().read_dir().unwrap().count(), 0);
    }

    /// The record can be read and not replaced: what a turn saved meanwhile is
    /// not forgotten, although its entry is still there.
    #[test]
    fn a_saved_session_is_not_forgotten_in_a_record_that_cannot_change() {
        let root = tempfile::tempdir().unwrap();
        let login = root.path();
        let b = worker();
        let [_, first, second] = ["C0", "C1", "C2"].map(|id| {
            let tag = import_as(login, format!("{id}\ndata").as_bytes()).unwrap();
            assert!(forget(login, &b).unwrap());
            tag
        });
        let held = prepare(login, &b).unwrap();
        let mark = binding_path(login, login::forgotten_mark(login, &b)).unwrap();
        let records = mark.parent().unwrap();
        let mode = |mode| fs::set_permissions(records, fs::Permissions::from_mode(mode)).unwrap();
        mode(0o500);
        // A later save keeps the note of an earlier one.
        for tag in [&first, &second, &first] {
            save(login, &b, &held, tag).unwrap();
        }
        // Both sessions are lost before the record can change.
        fs::remove_file(held.join(TAG)).unwrap();
        drop(held);
        let code = |session: &str| {
            let out = login.join("bundle");
            export(login, &b, session, &out).err().unwrap().code
        };
        let sessions = ["C0", "C1", "C2", &first.name];
        let found = sessions.map(code);
        mode(0o700);
        let expected = ["forgotten", "no-session", "no-session", "no-session"].map(Some);
        assert_eq!(found, expected);
        // Then every noted entry goes, and the notes with them.
        assert_eq!(sessions.map(code), expected);
        assert_eq!(fs::read_to_string(&mark).unwrap(), "C0\n");
        assert!(!directory(login, &b).unwrap().join(SAVED).exists());
    }

    /// The lock is kept while the record is read for a binding with no directory.
    #[test]
    fn a_refusal_without_a_directory_holds_the_binding_to_its_end() {
        let root = tempfile::tempdir().unwrap();
        let login = root.path();
        let b = worker();
        import_as(login, b"C1\ndata").unwrap();
        assert!(forget(login, &b).unwrap());
        let mut other = None;
        let refused = hold_session_with(login, &b, "C1", || {
            other = claim(login, &b).err().map(|e| e.to_string());
        });
        assert_eq!(refused.err().unwrap().code, Some("forgotten"));
        assert!(other.unwrap().contains("in use by another command"));
    }

    fn fifo(path: &Path) {
        private_dir(path.parent().unwrap()).unwrap();
        let name = std::ffi::CString::new(path.to_str().unwrap()).unwrap();
        // SAFETY: the name is a valid C string.
        assert_eq!(unsafe { libc::mkfifo(name.as_ptr(), 0o600) }, 0);
    }

    /// #7900: an open of a FIFO waits for its other end, before any lock is tried.
    #[test]
    fn a_lock_that_is_no_file_is_refused_at_once() {
        let root = tempfile::tempdir().unwrap();
        let login = root.path();
        let b = worker();
        let lock = login.join("sessions/.locks").join(b.key());
        fifo(&lock);
        let refused = || claim(login, &b).err().unwrap().to_string();
        assert_eq!(refused(), "the lock is no regular file");
        // With a reader the open succeeds.
        let reader = fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NONBLOCK)
            .open(&lock)
            .unwrap();
        assert_eq!(refused(), "the lock is no regular file");
        drop(reader);
        fs::remove_file(&lock).unwrap();
        std::os::unix::fs::symlink("elsewhere", &lock).unwrap();
        let refused = open_lock(&lock).unwrap_err().to_string();
        assert_eq!(refused, "the lock is no regular file");
        assert!(!lock.with_file_name("elsewhere").exists());
    }

    #[test]
    fn a_forgotten_record_that_is_no_file_holds_up_no_command() {
        let root = tempfile::tempdir().unwrap();
        let login = root.path();
        let b = worker();
        let mark = login::forgotten_mark(login, &b);
        fifo(&mark);
        let out = login.join("bundle");
        let refused = export(login, &b, "C1", &out).err().unwrap();
        assert_eq!(refused.code, Some("no-session"));
        let refused = import_as(login, b"C1\ndata").unwrap_err().error;
        assert!(refused.contains("no regular file"), "{refused}");
        fs::remove_file(&mark).unwrap();
        import_as(login, b"C1\ndata").unwrap();
        fifo(&mark);
        carry_forgotten(login, &b, &prepare(login, &b).unwrap());
        let refused = forget(login, &b).unwrap_err().to_string();
        assert_eq!(
            refused,
            "noting what is forgotten: the forgotten record is no regular file"
        );
        fs::remove_file(&mark).unwrap();
        assert!(forget(login, &b).unwrap());
    }

    /// #7900: the bridge asks again for a forget that failed.
    #[test]
    fn a_forget_that_fails_again_and_again_notes_its_session_once() {
        let root = tempfile::tempdir().unwrap();
        let login = root.path();
        let b = worker();
        let tag = import_as(login, b"C1\ndata").unwrap();
        // An earlier session, in a line that was cut off before its end.
        let mark = login::forgotten_mark(login, &b);
        private_dir(mark.parent().unwrap()).unwrap();
        fs::write(&mark, "C0").unwrap();
        // What a forget left that was cut off before it replaced the record.
        fs::write(staged_record(&mark), "C").unwrap();
        // A file in the way, also for a privileged user.
        let ended = ended_dir(login).unwrap();
        fs::write(&ended, "").unwrap();
        let noted = format!("C0\n{}\nC1\n", tag.name);
        for _ in 0..3 {
            let error = forget(login, &b).unwrap_err().to_string();
            assert!(error.starts_with("keeping the transcript: "), "{error}");
            assert!(!error.contains(login.to_str().unwrap()), "{error}");
            assert_eq!(fs::read_to_string(&mark).unwrap(), noted);
            assert_eq!(mark.parent().unwrap().read_dir().unwrap().count(), 1);
        }
        fs::remove_file(&ended).unwrap();
        assert!(forget(login, &b).unwrap());
        assert_eq!(fs::read_to_string(&mark).unwrap(), noted);
        for session in ["C0", "C1", &tag.name] {
            let refused = resume(login, &b, session, "model").err().unwrap();
            assert_eq!(refused.code, Some("forgotten"), "{session}");
        }
    }

    #[test]
    fn a_line_is_found_whole_in_a_record_of_any_size() {
        let long = "x".repeat(1 << 21);
        let text = format!("C10\n{long}C1\nxC1\n\nC2\nC\nC3");
        for (wanted, expected) in [
            ("C10", true),
            ("C2", true),
            ("C3", true),
            ("C1", false),
            ("x", false),
            ("C30", false),
        ] {
            assert_eq!(
                has_line(text.as_bytes(), wanted).unwrap(),
                expected,
                "{wanted}"
            );
        }
    }

    /// A save that cannot clear the record notes that, whatever has the name.
    #[test]
    fn a_save_leaves_its_note_whatever_has_the_name() {
        let root = tempfile::tempdir().unwrap();
        let login = root.path();
        let b = worker();
        let tag = import_as(login, b"C1\noriginal").unwrap();
        let held = prepare(login, &b).unwrap();
        // A directory in the record's place fails its read.
        let mark = binding_path(login, login::forgotten_mark(login, &b)).unwrap();
        private_dir(&mark).unwrap();
        let saved = || {
            save(login, &b, &held, &tag).unwrap();
            assert!(held.is_saved("C1") && held.is_saved(&tag.name) && !held.is_saved("C2"));
        };
        saved();
        let notes = held.join(SAVED);
        for mode in [0o000, 0o500] {
            fs::set_permissions(&notes, fs::Permissions::from_mode(mode)).unwrap();
            saved();
        }
        // Anything but a directory moves aside, and a link is not followed.
        let outside = tempfile::tempdir().unwrap();
        fs::remove_dir_all(&notes).unwrap();
        fs::write(&notes, "kept").unwrap();
        saved();
        fs::remove_dir_all(&notes).unwrap();
        std::os::unix::fs::symlink(outside.path(), &notes).unwrap();
        assert!(!held.is_saved("C1"));
        saved();
        assert_eq!(outside.path().read_dir().unwrap().count(), 0);
        let aside = |entry: io::Result<fs::DirEntry>| fs::read(entry.unwrap().path()).ok();
        let kept = held.read_dir().unwrap().filter_map(aside);
        assert!(kept.into_iter().any(|bytes| bytes == b"kept"));
    }

    /// The lock beside the bindings outlives a directory that a turn moved.
    #[test]
    fn a_moved_binding_stays_held_and_takes_no_writes() {
        let root = tempfile::tempdir().unwrap();
        let login = root.path();
        let b = worker();
        let tag = import_as(login, b"C1\noriginal").unwrap();
        let held = prepare(login, &b).unwrap();
        fs::rename(&*held, login.join("moved")).unwrap();
        for busy in [prepare(login, &b).err(), forget(login, &b).err()] {
            assert!(busy.unwrap().to_string().contains("in use"));
        }
        private_dir(&held).unwrap();
        let error = save(login, &b, &held, &tag).unwrap_err().to_string();
        assert_eq!(error, "the binding's directory was replaced");
        assert_eq!(held.read_dir().unwrap().count(), 0);
        drop(held);
        drop(prepare(login, &b).unwrap());
    }

    /// #2801: one command at a time holds a binding.
    #[test]
    fn a_held_binding_refuses_every_other_command() {
        let root = tempfile::tempdir().unwrap();
        let login = root.path();
        let b = worker();
        import_as(login, b"C1\noriginal").unwrap();
        let held = prepare(login, &b).unwrap();
        let out = login.join("bundle");
        for error in [
            prepare(login, &b).err().unwrap().to_string(),
            forget(login, &b).unwrap_err().to_string(),
            import_as(login, b"C1\nnew").unwrap_err().error,
            export(login, &b, "C1", &out).err().unwrap().error,
            resume(login, &b, "C1", "model").err().unwrap().error,
        ] {
            assert!(error.contains("in use by another command"), "{error}");
        }
        assert!(!out.exists());
        assert_eq!(
            fs::read(conversation(&held, "C1").unwrap()).unwrap(),
            b"original"
        );
        // Another binding under the login is free.
        let other = Binding::from_value(&json!({
            "seat":{"kind":"worker","role":"impl","repo":"demo","issue":12},"number":2
        }))
        .unwrap();
        drop(prepare(login, &other).unwrap());
        drop(held);
        export(login, &b, "C1", &out).unwrap();
        assert!(forget(login, &b).unwrap());
    }

    /// Forget removes the directory that carries the lock. A command that had
    /// already opened it must not take the lock of the removed one.
    #[test]
    fn a_lock_on_a_removed_binding_moves_to_its_successor() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("binding");
        for again in [true, false] {
            private_dir(&dir).unwrap();
            let mut opens = 0;
            let held = hold_dir(&dir, &mut None, || {
                opens += 1;
                if opens == 1 {
                    // Keep the removed inode's number from being used again.
                    fs::rename(&dir, root.path().join(format!("removed-{again}"))).unwrap();
                    if again {
                        private_dir(&dir).unwrap();
                    }
                }
            })
            .unwrap();
            assert_eq!(held.is_some(), again);
            if let Some(held) = held {
                assert_eq!(
                    held.lock.0.metadata().unwrap().ino(),
                    dir.metadata().unwrap().ino()
                );
                assert!(hold_dir(&dir, &mut None, || {}).is_err());
                drop(held);
                fs::remove_dir(&dir).unwrap();
            }
        }
    }

    /// #2803: resume says what export says, and a new session is not forgotten.
    #[test]
    fn a_forgotten_session_is_told_until_the_binding_has_it_again() {
        let root = tempfile::tempdir().unwrap();
        let login = root.path();
        let b = worker();
        let name = b.session_name("model");
        let code = |session: &str| {
            let resumed = resume(login, &b, session, "model").err().unwrap().code;
            let out = login.join("bundle");
            let exported = export(login, &b, session, &out).err().unwrap().code;
            assert_eq!(resumed, exported);
            resumed
        };
        for id in ["C0", "C1"] {
            import_as(login, format!("{id}\ndata").as_bytes()).unwrap();
            assert!(forget(login, &b).unwrap());
        }
        for session in ["C0", "C1", &name] {
            assert_eq!(code(session), Some("forgotten"));
        }
        assert_eq!(code("C2"), Some("no-session"));
        // A confined turn saved C1 but could not clear the record. The next
        // command that can does, although the session is gone again.
        let dir = prepare(login, &b).unwrap();
        let tag = Tag {
            name: name.clone(),
            id: "C1".into(),
            model: "model".into(),
            runtime_version: None,
        };
        dir.note_saved(&tag).unwrap();
        drop(dir);
        for (session, expected) in [
            ("C0", "forgotten"),
            ("C1", "no-session"),
            (&name, "no-session"),
        ] {
            assert_eq!(code(session), Some(expected));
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
            let a = prepare(login, &one).unwrap().to_path_buf();
            let b = prepare(login, &two).unwrap().to_path_buf();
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
            assert_eq!(resume(login, &two, "C2", "model").unwrap().1, "C2");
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

    /// #2794 review: the turn can replace a parent of the binding's login
    /// names with a link to the native login once where has checked it.
    /// Where inspects, unlinks and links only in the directory it pinned, so
    /// the native token survives. A link already there is refused.
    #[test]
    fn a_parent_replaced_after_pinning_never_reaches_the_native_login() {
        use std::os::unix::fs::symlink;
        let root = tempfile::tempdir().unwrap();
        let home = root.path().join("home");
        let native = home.join(auth::NATIVE);
        private_dir(&native).unwrap();
        let token = native.join(auth::UNIFIED);
        for file in [&token, &native.join(auth::SIDECAR)] {
            fs::write(file, "native").unwrap();
            fs::set_permissions(file, fs::Permissions::from_mode(0o600)).unwrap();
        }
        let dir = root.path().join("binding");
        let target = dir.join(auth::NATIVE);
        private_dir(&target).unwrap();
        let aside = dir.join("aside");
        for (parent, moved) in [
            (".gemini", aside.join("antigravity-cli")),
            (auth::NATIVE, aside.clone()),
        ] {
            let swapped = dir.join(parent);
            // The CLI wrote a file in the binding, and where pins its directory.
            let _ = fs::remove_file(target.join(auth::UNIFIED));
            fs::write(target.join(auth::UNIFIED), "refreshed").unwrap();
            let pinned = login_dir(&dir).unwrap();
            // Then the turn moves the parent and links its name to the native one.
            fs::rename(&swapped, &aside).unwrap();
            symlink(home.join(parent), &swapped).unwrap();
            let through = target.join(auth::UNIFIED).symlink_metadata().unwrap();
            assert!(through.is_file(), "the native token now looks turn-written");
            relink(&native, pinned.as_ref(), Some(auth::UNIFIED)).unwrap();
            assert_eq!(fs::read(&token).unwrap(), b"native", "{parent}");
            assert!(token.symlink_metadata().unwrap().is_file());
            assert_eq!(fs::read_link(moved.join(auth::UNIFIED)).unwrap(), token);
            // A later where or Seatbelt turn refuses the redirected parent.
            let err = link_login(&home, &dir, Some(auth::UNIFIED)).unwrap_err();
            assert_eq!(err.to_string(), "redirected session path");
            let err = prepared_login(&native, &dir).unwrap_err();
            assert_eq!(err.to_string(), "redirected session path");
            assert_eq!(fs::read(&token).unwrap(), b"native");
            fs::remove_file(&swapped).unwrap();
            fs::rename(&aside, &swapped).unwrap();
        }
    }

    #[test]
    fn link_login_returns_only_regular_native_login_files() {
        use std::os::unix::fs::symlink;
        let root = tempfile::tempdir().unwrap();
        let home = root.path().canonicalize().unwrap().join("home");
        let native = home.join(auth::NATIVE);
        private_dir(&native).unwrap();
        let put = |name: &str| {
            let p = native.join(name);
            fs::write(&p, "fixture").unwrap();
            fs::set_permissions(&p, fs::Permissions::from_mode(0o600)).unwrap();
            p
        };
        let unified = put(auth::UNIFIED);
        let sidecar = put(auth::SIDECAR);
        let dir = root.path().canonicalize().unwrap().join("binding");
        private_dir(&dir.join(auth::NATIVE)).unwrap();

        // Unified layout names both the unified token and its sidecar, also when already linked.
        let expected = vec![unified.clone(), sidecar.clone()];
        assert_eq!(
            link_login(&home, &dir, Some(auth::UNIFIED)).unwrap(),
            expected
        );
        assert_eq!(
            link_login(&home, &dir, Some(auth::UNIFIED)).unwrap(),
            expected
        );

        // Migration alias: legacy link is binding-local; only the regular unified file is named.
        symlink(auth::UNIFIED, native.join(auth::LEGACY)).unwrap();
        assert_eq!(
            link_login(&home, &dir, Some(auth::LEGACY)).unwrap(),
            vec![unified.clone()]
        );
        assert_eq!(
            link_login(&home, &dir, Some(auth::LEGACY)).unwrap(),
            vec![unified]
        );
        fs::remove_file(native.join(auth::LEGACY)).unwrap();

        // Plain legacy layout names only the legacy token.
        let legacy = put(auth::LEGACY);
        assert_eq!(
            link_login(&home, &dir, Some(auth::LEGACY)).unwrap(),
            vec![legacy]
        );

        // Clearing links names no files.
        assert!(link_login(&home, &dir, None).unwrap().is_empty());
    }
}
