//! Read-only credential preflight: the `codex` part of v2's `ProbeCredentials`
//! (`crates/usage/src/auth.rs`) for a login's directory. Never start a CLI or request
//! access to a keyring to discover whether a login exists.
//!
//! A run is always under a login: only that directory's saved login counts, never a
//! credential in the adaptor's environment (v2 `ProbeCredentials::login`).

use std::fs::{File, OpenOptions};
use std::io::{self, Read as _, Write as _};
use std::os::fd::{AsFd, BorrowedFd, OwnedFd};
use std::os::unix::ffi::OsStrExt as _;
use std::os::unix::fs::{MetadataExt as _, OpenOptionsExt as _};
use std::path::Path;

use hgl_ai_kit::adaptor::binding::Binding;
use hgl_ai_kit::adaptor::stamp::sha256_hex;
use rustix::fs::{
    AtFlags, CWD, Dir, FileType, FlockOperation, Mode, OFlags, fchmod, flock, fstat, mkdirat,
    openat, readlinkat, renameat, statat, unlinkat,
};
use rustix::io::{Errno, retry_on_intr};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

/// The CLI's saved login file inside a login or binding directory.
pub(crate) const FILE: &str = "auth.json";
/// Per-login lock serializing writes to `<login>/auth.json` and binding copies.
const LOCK: &str = ".auth.lock";
/// Explicit device-login generation metadata (`<login>/.auth.gen`, mode 0600,
/// holding only a unique install ID and SHA-256 digest — never credential bytes).
const GEN: &str = ".auth.gen";
/// Per-binding generation stamp (`<binding>/.hgl-auth-gen`, mode 0600) recording
/// the explicit login install ID already applied to that binding.
const BINDING_GEN: &str = ".hgl-auth-gen";
/// Constant-size marker (`<login>/.auth.pending`, 64-byte SHA-256 digest) present
/// whenever the latest credential propagation was incomplete and must be retried on
/// the next `where`, `usage`, or `forget`.
const PENDING: &str = ".auth.pending";
/// Adaptor-owned staging directory (`<login>/.auth.staging`, mode 0700) holding
/// temporary binding credential files outside `CODEX_HOME` during publication.
const STAGING_DIR: &str = ".auth.staging";
const MAX_META: u64 = 1024;
const TMP_PREFIX: &str = ".auth.json.";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct AuthGen {
    id: String,
    digest: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    prev_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    prev_digest: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct FileIdentity {
    dev: u64,
    ino: u64,
    digest: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct PendingGen {
    id: String,
    staged_tmp: String,
    target_dev: u64,
    target_ino: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    prev_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    prev_file: Option<FileIdentity>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
enum BindingGen {
    Done { id: String },
    Pending(PendingGen),
}

const DIR: OFlags = OFlags::RDONLY
    .union(OFlags::DIRECTORY)
    .union(OFlags::NOFOLLOW)
    .union(OFlags::CLOEXEC);

/// Whether the login's directory holds a saved Codex login.
pub fn present(dir: &Path) -> std::io::Result<bool> {
    Ok(credentials(dir)?.is_some())
}

pub(crate) fn credentials(login: &Path) -> io::Result<Option<Vec<u8>>> {
    match read(&login.join(FILE)) {
        Ok(bytes) => classify_login(Some(bytes)),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    }
}

// An absent file or a tokenless JSON object means signed out. Damage is an
// error: keep existing binding credentials and pending state for recovery.
fn classify_login(bytes: Option<Vec<u8>>) -> io::Result<Option<Vec<u8>>> {
    let Some(bytes) = bytes else {
        return Ok(None);
    };
    let value: Value = serde_json::from_slice(&bytes)
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "invalid login JSON"))?;
    if !value.is_object() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "invalid login JSON",
        ));
    }
    Ok(value_has_token(&value).then_some(bytes))
}

pub(crate) fn has_token(bytes: &[u8]) -> bool {
    serde_json::from_slice::<Value>(bytes).is_ok_and(|value| value_has_token(&value))
}

fn value_has_token(v: &Value) -> bool {
    token(&v["OPENAI_API_KEY"])
        || token(&v["tokens"]["access_token"])
        || token(&v["tokens"]["refresh_token"])
}

fn token(v: &Value) -> bool {
    v.as_str().is_some_and(|s| !s.trim().is_empty())
}

/// Exclusive per-login lock serializing `<login>/auth.json` installs, binding syncs,
/// and binding removals.
pub(crate) struct Lock {
    login: OwnedFd,
    _file: File,
}

fn open_lock_fd(login: &Path) -> io::Result<(OwnedFd, OwnedFd)> {
    let login_fd = openat(CWD, login, DIR, Mode::empty())?;
    let flags =
        OFlags::WRONLY | OFlags::CREATE | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC;
    let lock_fd = openat(&login_fd, LOCK, flags, Mode::RUSR | Mode::WUSR)?;
    if FileType::from_raw_mode(fstat(&lock_fd)?.st_mode as _) != FileType::RegularFile {
        return Err(io::Error::other("invalid login lock"));
    }
    fchmod(&lock_fd, Mode::RUSR | Mode::WUSR)?;
    Ok((login_fd, lock_fd))
}

/// Acquire the per-login auth lock without following symlinks.
pub(crate) fn lock(login: &Path) -> io::Result<Lock> {
    let (login_fd, lock_fd) = open_lock_fd(login)?;
    retry_on_intr(|| flock(&lock_fd, FlockOperation::LockExclusive))?;
    Ok(Lock {
        login: login_fd,
        _file: File::from(lock_fd),
    })
}

/// Whether the current process is denied opening the user-owned `0700` `<login>`
/// directory itself by an OS sandbox (Linux Landlock or macOS Seatbelt).
///
/// Ordinary file permission errors inside `<login>` (such as mode-000 `auth.json` or
/// `.auth.lock`) still allow opening the `0700` `<login>` directory and therefore
/// return `false`, failing closed.
pub(crate) fn login_dir_confined(login: &Path) -> bool {
    let Ok(meta) = std::fs::symlink_metadata(login) else {
        return false;
    };
    // SAFETY: geteuid has no preconditions.
    let uid = unsafe { libc::geteuid() };
    if !meta.is_dir() || meta.uid() != uid || (meta.mode() & 0o7777) != 0o700 {
        return false;
    }
    if !matches!(
        openat(CWD, login, DIR, Mode::empty()),
        Err(Errno::ACCESS | Errno::PERM)
    ) {
        return false;
    }
    process_confined()
}

fn process_confined() -> bool {
    #[cfg(target_os = "linux")]
    {
        // Landlock requires PR_SET_NO_NEW_PRIVS before restricting the process.
        // SAFETY: PR_GET_NO_NEW_PRIVS takes four zero arguments and has no side effects.
        unsafe { libc::prctl(libc::PR_GET_NO_NEW_PRIVS, 0, 0, 0, 0) == 1 }
    }
    #[cfg(target_os = "macos")]
    {
        #[link(name = "sandbox")]
        unsafe extern "C" {
            fn sandbox_check(
                pid: libc::pid_t,
                op: *const libc::c_char,
                kind: libc::c_int,
                ...
            ) -> libc::c_int;
        }
        // SAFETY: null operation and kind 0 queries whether our own PID is sandboxed.
        unsafe { sandbox_check(libc::getpid(), std::ptr::null(), 0) == 1 }
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        false
    }
}

/// Atomically install `<login>/auth.json` (mode 0600) and refresh every existing binding's
/// private copy under the per-login lock.
///
/// If any binding cannot be updated, `<login>/.auth.pending` is recorded so the next
/// `where`, `usage`, `forget`, or `login` retries propagation, and an error is returned
/// so `login` does not silently report complete success.
pub(crate) fn install(login: &Path, bytes: &[u8]) -> io::Result<()> {
    install_with(login, bytes, || {})
}

fn check_regular_or_missing(dir: BorrowedFd<'_>, name: &str, what: &str) -> io::Result<bool> {
    match statat(dir, name, AtFlags::SYMLINK_NOFOLLOW) {
        Ok(st) => match FileType::from_raw_mode(st.st_mode as _) {
            FileType::RegularFile => Ok(true),
            FileType::Symlink => Err(io::Error::other(format!("unexpected {what} link"))),
            _ => Err(io::Error::other(format!("invalid {what}"))),
        },
        Err(Errno::NOENT) => Ok(false),
        Err(e) => Err(e.into()),
    }
}

struct PendingInstall<'a> {
    id: String,
    had_pending: bool,
    staged_file: StagedFile<'a>,
    staged_old_gen: Option<StagedFile<'a>>,
}

fn begin_install<'a>(login_fd: BorrowedFd<'a>, bytes: &[u8]) -> io::Result<PendingInstall<'a>> {
    check_regular_or_missing(login_fd, FILE, "login file")?;
    check_regular_or_missing(login_fd, GEN, "auth generation")?;
    let had_pending = check_regular_or_missing(login_fd, PENDING, "pending marker")?;
    let old_digest = read_login_at(login_fd)?.map(|b| sha256_hex(&b));
    let prev_gen = read_gen_at(login_fd)?;
    let digest = sha256_hex(bytes);
    let active_prev = old_digest
        .as_deref()
        .and_then(|od| prev_gen.as_ref().and_then(|g| matching_gen(g, od)))
        .filter(|&(_, pd)| pd != digest);
    let next_gen = AuthGen {
        id: uuid::Uuid::new_v4().to_string(),
        digest: digest.clone(),
        prev_id: active_prev.map(|(id, _)| id.to_owned()),
        prev_digest: active_prev.map(|(_, d)| d.to_owned()),
    };
    let gen_bytes = serde_json::to_vec(&next_gen).map_err(io::Error::other)?;
    // Stage every file before committing any visible path so quota or write errors
    // leave the previous login and metadata intact, and `.auth.gen` + `.auth.pending`
    // are durable before the new `auth.json` becomes visible.
    let staged_file = StagedFile::new(login_fd, bytes)?;
    let staged_gen = StagedFile::new(login_fd, &gen_bytes)?;
    let staged_pending = StagedFile::new(login_fd, digest.as_bytes())?;
    let staged_old_gen = match prev_gen.as_ref() {
        Some(prev) => {
            let old_bytes = serde_json::to_vec(prev).map_err(io::Error::other)?;
            Some(StagedFile::new(login_fd, &old_bytes)?)
        }
        None => None,
    };
    staged_gen.commit(GEN)?;
    if let Err(e) = staged_pending.commit(PENDING) {
        restore_gen(login_fd, staged_old_gen);
        return Err(e);
    }
    Ok(PendingInstall {
        id: next_gen.id,
        had_pending,
        staged_file,
        staged_old_gen,
    })
}

fn install_with(login: &Path, bytes: &[u8], on_locked: impl FnOnce()) -> io::Result<()> {
    if bytes.len() as u64 > LIMIT {
        return Err(io::Error::other("file too long"));
    }
    let held = lock(login)?;
    on_locked();
    let login_fd = held.login.as_fd();
    let pending = begin_install(login_fd, bytes)?;
    if let Err(e) = pending.staged_file.commit(FILE) {
        if !pending.had_pending {
            clear_pending_at(login_fd);
        }
        restore_gen(login_fd, pending.staged_old_gen);
        return Err(e);
    }
    drop(pending.staged_old_gen);
    let report = sync_bindings(login_fd, login, Some(bytes), Some(pending.id.as_str()));
    if report.failures == 0 {
        if let Err(e) = cleanup_staging_dir_at(login_fd) {
            return Err(io::Error::other(format!(
                "saved login auth.json, but incomplete staging cleanup: {e}"
            )));
        }
        clear_pending_at(login_fd);
        Ok(())
    } else {
        let summary = report.summary();
        Err(io::Error::other(format!(
            "saved login auth.json, but incomplete binding update: {summary}"
        )))
    }
}

/// Propagate a `<login>/auth.json` refreshed outside `login` (e.g., by `codex app-server`),
/// preserving any binding whose CLI already wrote a strictly newer `last_refresh`.
/// Any prior explicit-install generation applies only while `<login>/auth.json` still
/// matches that generation's digest; unfinished updates stay marked in `.auth.pending`.
pub(crate) fn sync_refreshed(login: &Path) -> io::Result<()> {
    sync_login(login, false)
}

/// Retry unfinished binding credential propagation. Signed-out logins also
/// retire binding credentials when no propagation marker has been written.
pub(crate) fn retry_pending(login: &Path) -> io::Result<()> {
    sync_login(login, true)
}

fn sync_login(login: &Path, pending_only: bool) -> io::Result<()> {
    let held = lock(login)?;
    let login_fd = held.login.as_fd();
    let bytes = classify_login(read_login_at(login_fd)?)?;
    if pending_only && bytes.is_some() && !pending_at(login_fd)? {
        return Ok(());
    }
    let digest = sha256_hex(bytes.as_deref().unwrap_or_default());
    let target_id = if bytes.is_some() {
        active_gen_id_at(login_fd, &digest)?
    } else {
        clear_gen_at(login_fd);
        None
    };
    let report = sync_bindings(login_fd, login, bytes.as_deref(), target_id.as_deref());
    let result = if report.failures == 0 {
        cleanup_staging_dir_at(login_fd)
    } else {
        Err(io::Error::other(report.summary()))
    };
    if result.is_ok() {
        clear_pending_at(login_fd);
    } else {
        write_pending_at(login_fd, &digest);
    }
    result
}

/// State of `<login>/.auth.pending` for read-only `health` inspection.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Renewal {
    /// No marker.
    Clean,
    /// A live command holds the login's lock and may still clear the marker.
    Busy,
    /// A renewal ended without updating every binding.
    Incomplete,
}

/// Tell a renewal in progress from one that was left incomplete. Read-only: never waits
/// for the lock, creates it or follows a symlink. Only `health` asks this: whoever holds
/// the lock takes [`pending_at`], which hides no marker.
pub fn renewal_at(login: BorrowedFd<'_>) -> io::Result<Renewal> {
    if !pending_at(login)? {
        return Ok(Renewal::Clean);
    }
    let flags = OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC;
    let lock = match openat(login, LOCK, flags, Mode::empty()) {
        Ok(fd) => fd,
        Err(Errno::NOENT) => return Ok(Renewal::Incomplete),
        Err(e) => return Err(e.into()),
    };
    if FileType::from_raw_mode(fstat(&lock)?.st_mode as _) != FileType::RegularFile {
        return Err(io::Error::other("invalid login lock"));
    }
    match retry_on_intr(|| flock(&lock, FlockOperation::NonBlockingLockShared)) {
        Ok(()) => {}
        Err(Errno::WOULDBLOCK) => return Ok(Renewal::Busy),
        Err(e) => return Err(e.into()),
    }
    // The renewal can have ended well since the first look.
    Ok(if pending_at(login)? {
        Renewal::Incomplete
    } else {
        Renewal::Clean
    })
}

/// Whether `<login>/.auth.pending` is there, whoever holds the lock.
fn pending_at(login: BorrowedFd<'_>) -> io::Result<bool> {
    match statat(login, PENDING, AtFlags::SYMLINK_NOFOLLOW) {
        Ok(_) => Ok(true),
        Err(Errno::NOENT) => Ok(false),
        Err(e) => Err(e.into()),
    }
}

/// Ensure binding directory `dir` holds a private copy of `<login>/auth.json` (never a
/// symlink) under the per-login lock. Always fails closed on permission errors.
pub(crate) fn sync_binding(login: &Path, dir: &Path) -> io::Result<()> {
    let dir_fd = openat(CWD, dir, DIR, Mode::empty())?;
    // Reject redirected symlinks and non-regular files before touching `<login>`.
    let _ = binding_auth_state(dir_fd.as_fd(), login)?;
    let held = lock(login)?;
    let login_fd = held.login.as_fd();
    let Some(bytes) = classify_login(read_login_at(login_fd)?)? else {
        clear_gen_at(login_fd);
        return clear_binding_at(login_fd, dir_fd.as_fd(), login);
    };
    let digest = sha256_hex(&bytes);
    let target_id = active_gen_id_at(login_fd, &digest)?;
    let target = target_id.as_deref();
    update_binding_at(login_fd, dir_fd.as_fd(), login, &bytes, target)
}

fn clear_binding_at(login_fd: BorrowedFd<'_>, dir: BorrowedFd<'_>, login: &Path) -> io::Result<()> {
    binding_auth_state(dir, login)?;
    let stamp = read_binding_gen_at(dir);
    for name in [FILE, BINDING_GEN] {
        match unlinkat(dir, name, AtFlags::empty()) {
            Ok(()) | Err(Errno::NOENT) => {}
            Err(e) => return Err(e.into()),
        }
    }
    let cleanup = stamp.and_then(|stamp| match stamp {
        Some(BindingGen::Pending(pending)) => retire_staged_binding_at(login_fd, &pending),
        _ => Ok(()),
    });
    if let Err(e) = cleanup {
        tracing::warn!("retiring staged credential after sign-out: {e}");
        mark_pending_for_cleanup_at(login_fd);
        return Err(e);
    }
    Ok(())
}

/// Verify that a confined run's binding directory already holds a regular `auth.json`
/// (never a symlink or directory).
pub(crate) fn check_confined_binding(login: &Path, dir: &Path) -> io::Result<()> {
    let dir_fd = openat(CWD, dir, DIR, Mode::empty())?;
    match binding_auth_state(dir_fd.as_fd(), login)? {
        BindingAuth::Regular => Ok(()),
        BindingAuth::Missing | BindingAuth::LegacyLink => {
            Err(io::Error::other("missing binding credentials"))
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BindingAuth {
    Missing,
    Regular,
    /// Legacy symlink pointing directly to `<login>/auth.json` from before private copies.
    LegacyLink,
}

fn binding_auth_state(dir: BorrowedFd<'_>, login: &Path) -> io::Result<BindingAuth> {
    let st = match statat(dir, FILE, AtFlags::SYMLINK_NOFOLLOW) {
        Ok(st) => st,
        Err(Errno::NOENT) => return Ok(BindingAuth::Missing),
        Err(e) => return Err(e.into()),
    };
    match FileType::from_raw_mode(st.st_mode as _) {
        FileType::RegularFile => Ok(BindingAuth::Regular),
        FileType::Symlink => {
            let target = readlinkat(dir, FILE, Vec::new())?;
            if target.as_bytes() == login.join(FILE).as_os_str().as_bytes() {
                Ok(BindingAuth::LegacyLink)
            } else {
                Err(io::Error::other("unexpected binding credentials"))
            }
        }
        _ => Err(io::Error::other("unexpected binding credentials")),
    }
}

fn read_login_at(login: BorrowedFd<'_>) -> io::Result<Option<Vec<u8>>> {
    let st = match statat(login, FILE, AtFlags::SYMLINK_NOFOLLOW) {
        Ok(st) => st,
        Err(Errno::NOENT) => return Ok(None),
        Err(e) => return Err(e.into()),
    };
    if FileType::from_raw_mode(st.st_mode as _) != FileType::RegularFile {
        return Err(io::Error::other("invalid login file"));
    }
    let flags = OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC;
    let file = match openat(login, FILE, flags, Mode::empty()) {
        Ok(fd) => File::from(fd),
        Err(Errno::NOENT) => return Ok(None),
        Err(Errno::LOOP) => return Err(io::Error::other("invalid login file")),
        Err(e) => return Err(e.into()),
    };
    let meta = file.metadata()?;
    if !meta.is_file() || meta.len() > LIMIT {
        return Err(io::Error::other("expected a small regular file"));
    }
    let mut bytes = Vec::new();
    file.take(LIMIT + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > LIMIT {
        return Err(io::Error::other("file too long"));
    }
    Ok(Some(bytes))
}

fn valid_gen_id(s: &str) -> bool {
    uuid::Uuid::parse_str(s).is_ok_and(|u| u.to_string() == s)
}

fn valid_tmp_name(s: &str) -> bool {
    s.strip_prefix(TMP_PREFIX).is_some_and(valid_gen_id)
}

fn valid_digest(s: &str) -> bool {
    s.len() == 64
        && s.bytes()
            .all(|b| b.is_ascii_digit() || matches!(b, b'a'..=b'f'))
}

fn matching_gen<'a>(auth_gen: &'a AuthGen, digest: &str) -> Option<(&'a str, &'a str)> {
    if auth_gen.digest == digest {
        return Some((auth_gen.id.as_str(), auth_gen.digest.as_str()));
    }
    let prev_id = auth_gen.prev_id.as_deref()?;
    let prev_digest = auth_gen.prev_digest.as_deref()?;
    (prev_digest == digest).then_some((prev_id, prev_digest))
}

fn active_gen_id_at(login: BorrowedFd<'_>, digest: &str) -> io::Result<Option<String>> {
    match read_gen_at(login)? {
        Some(g) => match matching_gen(&g, digest) {
            Some((id, _)) => Ok(Some(id.to_owned())),
            None => {
                clear_gen_at(login);
                Ok(None)
            }
        },
        None => Ok(None),
    }
}

fn read_gen_at(login: BorrowedFd<'_>) -> io::Result<Option<AuthGen>> {
    let flags = OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC;
    let file = match openat(login, GEN, flags, Mode::empty()) {
        Ok(fd) => File::from(fd),
        Err(Errno::NOENT) => return Ok(None),
        Err(Errno::LOOP) => return Err(io::Error::other("invalid auth generation")),
        Err(e) => return Err(e.into()),
    };
    let meta = file.metadata()?;
    if !meta.is_file() || meta.len() > MAX_META {
        return Err(io::Error::other("invalid auth generation"));
    }
    let mut bytes = Vec::new();
    file.take(MAX_META + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > MAX_META {
        return Err(io::Error::other("invalid auth generation"));
    }
    let parsed: AuthGen =
        serde_json::from_slice(&bytes).map_err(|_| io::Error::other("invalid auth generation"))?;
    let prev_ok = match (&parsed.prev_id, &parsed.prev_digest) {
        (Some(id), Some(digest)) => valid_gen_id(id) && valid_digest(digest),
        (None, None) => true,
        _ => false,
    };
    if !valid_gen_id(&parsed.id) || !valid_digest(&parsed.digest) || !prev_ok {
        return Err(io::Error::other("invalid auth generation"));
    }
    Ok(Some(parsed))
}

fn open_staging_dir_at(login_fd: BorrowedFd<'_>, create: bool) -> io::Result<Option<OwnedFd>> {
    let created = if create {
        match mkdirat(login_fd, STAGING_DIR, Mode::RWXU) {
            Ok(()) => true,
            Err(Errno::EXIST) => false,
            Err(e) => return Err(e.into()),
        }
    } else {
        false
    };
    let fd = match openat(login_fd, STAGING_DIR, DIR, Mode::empty()) {
        Ok(fd) => fd,
        Err(Errno::NOENT) if !create => return Ok(None),
        Err(Errno::LOOP | Errno::NOTDIR) => {
            return Err(io::Error::other("invalid auth staging directory"));
        }
        Err(e) => return Err(e.into()),
    };
    if created {
        fchmod(&fd, Mode::RWXU)?;
    }
    let st = fstat(&fd)?;
    // SAFETY: geteuid has no preconditions.
    let uid = unsafe { libc::geteuid() };
    if FileType::from_raw_mode(st.st_mode as _) != FileType::Directory
        || st.st_uid != uid
        || (st.st_mode & 0o7777) != 0o700
    {
        return Err(io::Error::other("invalid auth staging directory"));
    }
    Ok(Some(fd))
}

fn verify_staged_if_present(
    staging_fd: BorrowedFd<'_>,
    name: &str,
    target_dev: u64,
    target_ino: u64,
) -> io::Result<bool> {
    match statat(staging_fd, name, AtFlags::SYMLINK_NOFOLLOW) {
        Ok(st) => {
            #[allow(clippy::unnecessary_cast)]
            let matches = FileType::from_raw_mode(st.st_mode as _) == FileType::RegularFile
                && st.st_dev as u64 == target_dev
                && st.st_ino as u64 == target_ino;
            if matches {
                Ok(true)
            } else {
                Err(io::Error::other("unexpected staged credential file"))
            }
        }
        Err(Errno::NOENT) => Ok(false),
        Err(e) => Err(e.into()),
    }
}

fn unlink_staged_if_matching(
    staging_fd: BorrowedFd<'_>,
    name: &str,
    target_dev: u64,
    target_ino: u64,
) -> io::Result<()> {
    if verify_staged_if_present(staging_fd, name, target_dev, target_ino)? {
        match unlinkat(staging_fd, name, AtFlags::empty()) {
            Ok(()) | Err(Errno::NOENT) => {}
            Err(e) => return Err(e.into()),
        }
    }
    Ok(())
}

fn mark_pending_for_cleanup_at(login_fd: BorrowedFd<'_>) {
    if matches!(pending_at(login_fd), Ok(true)) {
        return;
    }
    let digest = match read_login_at(login_fd) {
        Ok(Some(bytes)) => sha256_hex(&bytes),
        _ => sha256_hex(b""),
    };
    write_pending_at(login_fd, &digest);
}

/// Retire any staged credential in `<login>/.auth.staging` referenced by a binding
/// being removed by `forget`, verifying `(dev, ino)` before unlinking. Never blocks
/// removal of a damaged binding; records `.auth.pending` if cleanup fails so a later
/// `where`, `usage`, or `forget` retries it once access is restored.
pub(crate) fn discard_binding_staging(held: &Lock, dir: BorrowedFd<'_>) {
    let login_fd = held.login.as_fd();
    let pending = match read_binding_gen_at(dir) {
        Ok(Some(BindingGen::Pending(p))) => p,
        Ok(_) => return,
        Err(e) => {
            tracing::warn!("reading binding stamp before forget: {e}");
            if !matches!(
                statat(login_fd, STAGING_DIR, AtFlags::SYMLINK_NOFOLLOW),
                Err(Errno::NOENT)
            ) {
                mark_pending_for_cleanup_at(login_fd);
            }
            return;
        }
    };
    if let Err(e) = retire_staged_binding_at(login_fd, &pending) {
        tracing::warn!("retiring staged credential for forgotten binding: {e}");
        mark_pending_for_cleanup_at(login_fd);
    }
}

fn retire_staged_binding_at(login_fd: BorrowedFd<'_>, pending: &PendingGen) -> io::Result<()> {
    let Some(staging) = open_staging_dir_at(login_fd, false)? else {
        return Ok(());
    };
    unlink_staged_if_matching(
        staging.as_fd(),
        &pending.staged_tmp,
        pending.target_dev,
        pending.target_ino,
    )
}

/// Retire orphaned staged credential files left inside the verified private
/// `<login>/.auth.staging` directory (e.g., after a process exit before writing a stamp
/// or after a binding was forgotten). Only called under `.auth.lock` after a zero-failure
/// full sweep (or sign-out), when no binding holds an active `Pending` stamp.
/// Propagates directory, enumeration, stat, and unlink errors so callers retain
/// `.auth.pending` until cleanup completes.
fn cleanup_staging_dir_at(login_fd: BorrowedFd<'_>) -> io::Result<()> {
    let Some(staging) = open_staging_dir_at(login_fd, false)? else {
        return Ok(());
    };
    let entries = Dir::read_from(&staging)?;
    for entry in entries {
        let entry = entry?;
        let Ok(name) = entry.file_name().to_str() else {
            continue;
        };
        if !valid_tmp_name(name) {
            continue;
        }
        let st = match statat(&staging, name, AtFlags::SYMLINK_NOFOLLOW) {
            Ok(st) => st,
            Err(Errno::NOENT) => continue,
            Err(e) => return Err(e.into()),
        };
        if FileType::from_raw_mode(st.st_mode as _) == FileType::RegularFile {
            match unlinkat(&staging, name, AtFlags::empty()) {
                Ok(()) | Err(Errno::NOENT) => {}
                Err(e) => return Err(e.into()),
            }
        }
    }
    Ok(())
}

fn clear_gen_at(login: BorrowedFd<'_>) {
    match unlinkat(login, GEN, AtFlags::empty()) {
        Ok(()) | Err(Errno::NOENT) => {}
        Err(e) => tracing::warn!("clearing auth generation marker: {e}"),
    }
}

fn restore_gen(login: BorrowedFd<'_>, prev: Option<StagedFile<'_>>) {
    match prev {
        Some(rb) => {
            if let Err(e) = rb.commit(GEN) {
                tracing::warn!("restoring auth generation marker: {e}");
            }
        }
        None => clear_gen_at(login),
    }
}

fn encode_binding_gen(stamp: &BindingGen) -> io::Result<Vec<u8>> {
    serde_json::to_vec(stamp).map_err(io::Error::other)
}

fn read_binding_gen_at(dir: BorrowedFd<'_>) -> io::Result<Option<BindingGen>> {
    let st = match statat(dir, BINDING_GEN, AtFlags::SYMLINK_NOFOLLOW) {
        Ok(st) => st,
        Err(Errno::NOENT) => return Ok(None),
        Err(e) => return Err(e.into()),
    };
    if FileType::from_raw_mode(st.st_mode as _) != FileType::RegularFile {
        return Err(io::Error::other("invalid binding auth generation"));
    }
    let flags = OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC;
    let fd = match openat(dir, BINDING_GEN, flags, Mode::empty()) {
        Ok(fd) => fd,
        Err(Errno::NOENT) => return Ok(None),
        Err(Errno::LOOP) => return Err(io::Error::other("invalid binding auth generation")),
        Err(e) => return Err(e.into()),
    };
    let file = File::from(fd);
    let meta = file.metadata()?;
    // SAFETY: geteuid has no preconditions.
    let uid = unsafe { libc::geteuid() };
    if !meta.is_file()
        || meta.nlink() != 1
        || meta.uid() != uid
        || (meta.mode() & 0o7777) != 0o600
        || meta.len() > MAX_META
    {
        return Err(io::Error::other("invalid binding auth generation"));
    }
    let mut bytes = Vec::new();
    file.take(MAX_META + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > MAX_META {
        return Err(io::Error::other("invalid binding auth generation"));
    }
    let parsed: BindingGen = serde_json::from_slice(&bytes)
        .map_err(|_| io::Error::other("invalid binding auth generation"))?;
    let valid = match &parsed {
        BindingGen::Done { id } => valid_gen_id(id),
        BindingGen::Pending(p) => {
            valid_gen_id(&p.id)
                && valid_tmp_name(&p.staged_tmp)
                && p.prev_id.as_deref().is_none_or(valid_gen_id)
                && p.prev_file.as_ref().is_none_or(|f| valid_digest(&f.digest))
        }
    };
    if !valid {
        return Err(io::Error::other("invalid binding auth generation"));
    }
    Ok(Some(parsed))
}

fn file_identity_at(dir: BorrowedFd<'_>, name: &str) -> io::Result<Option<FileIdentity>> {
    let flags = OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC;
    let fd = match openat(dir, name, flags, Mode::empty()) {
        Ok(fd) => fd,
        Err(Errno::NOENT | Errno::LOOP) => return Ok(None),
        Err(e) => return Err(e.into()),
    };
    let file = File::from(fd);
    let meta = file.metadata()?;
    if !meta.is_file() || meta.len() > LIMIT {
        return Ok(None);
    }
    let mut bytes = Vec::with_capacity(meta.len() as usize);
    file.take(LIMIT + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > LIMIT {
        return Ok(None);
    }
    Ok(Some(FileIdentity {
        dev: meta.dev(),
        ino: meta.ino(),
        digest: sha256_hex(&bytes),
    }))
}

struct StaleStaged {
    name: String,
    dev: u64,
    ino: u64,
}

struct ReconciledBinding {
    applied: Option<String>,
    needs_finalize: bool,
    stale_tmp: Option<StaleStaged>,
}

fn reconcile_binding_gen(
    staging_fd: BorrowedFd<'_>,
    dir: BorrowedFd<'_>,
    stamp: Option<&BindingGen>,
) -> io::Result<ReconciledBinding> {
    let p = match stamp {
        None => {
            return Ok(ReconciledBinding {
                applied: None,
                needs_finalize: false,
                stale_tmp: None,
            });
        }
        Some(BindingGen::Done { id }) => {
            return Ok(ReconciledBinding {
                applied: Some(id.clone()),
                needs_finalize: false,
                stale_tmp: None,
            });
        }
        Some(BindingGen::Pending(p)) => p,
    };
    // `staged_tmp` lives in adaptor-owned `<login>/.auth.staging` (outside `CODEX_HOME`,
    // unwritable by running turns). POSIX `renameat(staging_fd, staged_tmp, dir, FILE)`
    // atomically removes it. If it still exists with `(target_dev, target_ino)`, the
    // update was never published.
    if verify_staged_if_present(staging_fd, &p.staged_tmp, p.target_dev, p.target_ino)? {
        return Ok(ReconciledBinding {
            applied: p.prev_id.clone(),
            needs_finalize: p.prev_id.is_some(),
            stale_tmp: Some(StaleStaged {
                name: p.staged_tmp.clone(),
                dev: p.target_dev,
                ino: p.target_ino,
            }),
        });
    }
    match statat(dir, FILE, AtFlags::SYMLINK_NOFOLLOW) {
        Ok(st) if FileType::from_raw_mode(st.st_mode as _) == FileType::RegularFile => {
            #[allow(clippy::unnecessary_cast)]
            let cur_dev = st.st_dev as u64;
            #[allow(clippy::unnecessary_cast)]
            let cur_ino = st.st_ino as u64;
            if cur_dev == p.target_dev && cur_ino == p.target_ino {
                return Ok(ReconciledBinding {
                    applied: Some(p.id.clone()),
                    needs_finalize: true,
                    stale_tmp: None,
                });
            }
            let Some(cur) = file_identity_at(dir, FILE)? else {
                return Err(io::Error::other("ambiguous binding auth generation"));
            };
            if let Some(prev) = &p.prev_file {
                if cur == *prev {
                    return Ok(ReconciledBinding {
                        applied: p.prev_id.clone(),
                        needs_finalize: p.prev_id.is_some(),
                        stale_tmp: None,
                    });
                }
                if (cur.dev == prev.dev && cur.ino == prev.ino) || cur.digest == prev.digest {
                    return Err(io::Error::other("ambiguous binding auth generation"));
                }
            }
            Ok(ReconciledBinding {
                applied: Some(p.id.clone()),
                needs_finalize: true,
                stale_tmp: None,
            })
        }
        Ok(_) | Err(Errno::NOENT) => Ok(ReconciledBinding {
            applied: p.prev_id.clone(),
            needs_finalize: p.prev_id.is_some(),
            stale_tmp: None,
        }),
        Err(e) => Err(e.into()),
    }
}

fn restore_binding_gen(dir: BorrowedFd<'_>, prev: Option<StagedFile<'_>>) -> bool {
    match prev {
        Some(rb) => match rb.commit(BINDING_GEN) {
            Ok(()) => true,
            Err(e) => {
                tracing::warn!("restoring binding auth generation stamp: {e}");
                false
            }
        },
        None => match unlinkat(dir, BINDING_GEN, AtFlags::empty()) {
            Ok(()) | Err(Errno::NOENT) => true,
            Err(e) => {
                tracing::warn!("removing binding auth generation stamp: {e}");
                false
            }
        },
    }
}

fn write_pending_at(login: BorrowedFd<'_>, digest: &str) {
    if let Err(e) = write_file_atomic_at(login, PENDING, digest.as_bytes()) {
        tracing::warn!("recording pending binding update: {e}");
    }
}

fn clear_pending_at(login: BorrowedFd<'_>) {
    match unlinkat(login, PENDING, AtFlags::empty()) {
        Ok(()) | Err(Errno::NOENT) => {}
        Err(e) => tracing::warn!("clearing pending binding marker: {e}"),
    }
}

/// Read `<dir>/auth.json` only when it is already a private (`0600`), unlinked (`nlink == 1`)
/// regular file owned by this user.
fn read_private_copy(dir: BorrowedFd<'_>) -> Option<Vec<u8>> {
    let flags = OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC;
    let fd = openat(dir, FILE, flags, Mode::empty()).ok()?;
    let file = File::from(fd);
    let meta = file.metadata().ok()?;
    // SAFETY: geteuid has no preconditions.
    let uid = unsafe { libc::geteuid() };
    if !meta.is_file()
        || meta.nlink() != 1
        || meta.uid() != uid
        || (meta.mode() & 0o7777) != 0o600
        || meta.len() > LIMIT
    {
        return None;
    }
    let mut existing = Vec::with_capacity(meta.len() as usize);
    file.take(LIMIT + 1).read_to_end(&mut existing).ok()?;
    (existing.len() as u64 <= LIMIT).then_some(existing)
}

/// Whether `binding` holds a valid credential for the same ChatGPT account with a strictly
/// later `last_refresh` timestamp than `login`, or a timestamp when the login lacks one.
fn binding_is_newer(binding: &[u8], login: &[u8]) -> bool {
    if !has_token(binding) {
        return false;
    }
    let (Ok(b), Ok(l)) = (
        serde_json::from_slice::<Value>(binding),
        serde_json::from_slice::<Value>(login),
    ) else {
        return false;
    };
    fn acct(v: &Value) -> Option<&str> {
        v["tokens"]["account_id"]
            .as_str()
            .filter(|s| !s.trim().is_empty())
    }
    let (Some(ba), Some(la)) = (acct(&b), acct(&l)) else {
        return false;
    };
    if ba != la {
        return false;
    }
    let stamp = |v: &Value| {
        v["last_refresh"]
            .as_str()
            .and_then(|s| chrono::DateTime::parse_from_rfc3339(s).ok())
    };
    stamp(&b).is_some_and(|bt| stamp(&l).is_none_or(|lt| bt > lt))
}

struct StagedFile<'a> {
    dir: BorrowedFd<'a>,
    tmp: String,
    dev: u64,
    ino: u64,
    unlink_on_drop: bool,
}

impl<'a> StagedFile<'a> {
    fn new(dir: BorrowedFd<'a>, bytes: &[u8]) -> io::Result<Self> {
        let tmp = format!("{TMP_PREFIX}{}", uuid::Uuid::new_v4());
        let flags =
            OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC;
        let fd = openat(dir, tmp.as_str(), flags, Mode::RUSR | Mode::WUSR)?;
        let mut staged = Self {
            dir,
            tmp,
            dev: 0,
            ino: 0,
            unlink_on_drop: true,
        };
        let mut file = File::from(fd);
        let meta = file.metadata()?;
        staged.dev = meta.dev();
        staged.ino = meta.ino();
        fchmod(&file, Mode::RUSR | Mode::WUSR)?;
        file.write_all(bytes)?;
        file.sync_all()?;
        Ok(staged)
    }

    /// Keep the staged temp file on disk if dropped uncommitted once a `Pending`
    /// stamp references its path for crash reconciliation.
    fn disarm(&mut self) {
        self.unlink_on_drop = false;
    }

    fn commit(mut self, target: &str) -> io::Result<()> {
        self.commit_to(self.dir, target)
    }

    fn commit_to(&mut self, dst_dir: BorrowedFd<'_>, target: &str) -> io::Result<()> {
        renameat(self.dir, self.tmp.as_str(), dst_dir, target)?;
        self.unlink_on_drop = false;
        Ok(())
    }

    fn unlink(mut self) {
        self.unlink_on_drop = false;
        let _ = unlinkat(self.dir, self.tmp.as_str(), AtFlags::empty());
    }
}

impl Drop for StagedFile<'_> {
    fn drop(&mut self) {
        if self.unlink_on_drop {
            let _ = unlinkat(self.dir, self.tmp.as_str(), AtFlags::empty());
        }
    }
}

fn write_file_atomic_at(dir: BorrowedFd<'_>, target: &str, bytes: &[u8]) -> io::Result<()> {
    StagedFile::new(dir, bytes)?.commit(target)
}

/// Whether `name` is an exact binding directory key emitted by `Binding::key` in `kit`:
/// `control.<name>.<n>` or `{worker,topic}.<role_or_name>.<repo>.<issue>.<n>[~<hex>]`.
/// Validates the exact encoded key by reconstructing the `Binding` and checking
/// `binding.key() == name`, excluding dated rollout directories (`2026`), dot-directories,
/// unencoded uppercase repo names, and out-of-range case masks.
pub(super) fn is_binding_key(name: &str) -> bool {
    let candidate = if let Some(rest) = name.strip_prefix("control.") {
        let Some((seat, number)) = rest.split_once('.') else {
            return false;
        };
        let Ok(number) = number.parse::<u64>() else {
            return false;
        };
        json!({ "seat": { "kind": "control", "name": seat }, "number": number })
    } else {
        let (base, mask) = match name.split_once('~') {
            Some((base, hex)) => {
                let Ok(mask) = u128::from_str_radix(hex, 16) else {
                    return false;
                };
                (base, mask)
            }
            None => (name, 0),
        };
        let (kind, rest) = if let Some(r) = base.strip_prefix("worker.") {
            ("worker", r)
        } else if let Some(r) = base.strip_prefix("topic.") {
            ("topic", r)
        } else {
            return false;
        };
        let Some((first, tail)) = rest.split_once('.') else {
            return false;
        };
        let Some((before_num, number)) = tail.rsplit_once('.') else {
            return false;
        };
        let Some((repo_lower, issue)) = before_num.rsplit_once('.') else {
            return false;
        };
        let (Ok(issue), Ok(number)) = (issue.parse::<u64>(), number.parse::<u64>()) else {
            return false;
        };
        if repo_lower.len() > 100 || (mask >> repo_lower.len()) != 0 {
            return false;
        }
        let mut repo_bytes = repo_lower.as_bytes().to_vec();
        let len = repo_bytes.len();
        for (i, b) in repo_bytes.iter_mut().enumerate() {
            if ((mask >> (len - 1 - i)) & 1) == 1 {
                if !b.is_ascii_lowercase() {
                    return false;
                }
                *b = b.to_ascii_uppercase();
            }
        }
        let Ok(repo) = String::from_utf8(repo_bytes) else {
            return false;
        };
        if kind == "worker" {
            json!({
                "seat": { "kind": "worker", "role": first, "repo": repo, "issue": issue },
                "number": number,
            })
        } else {
            json!({
                "seat": { "kind": "topic", "name": first, "repo": repo, "issue": issue },
                "number": number,
            })
        }
    };
    Binding::from_value(&candidate).is_ok_and(|b| b.key() == name)
}

#[derive(Default)]
struct SyncReport {
    failures: usize,
    first_error: Option<String>,
}

impl SyncReport {
    fn record(&mut self, why: String) {
        tracing::warn!("{why}");
        self.failures += 1;
        if self.first_error.is_none() {
            self.first_error = Some(why);
        }
    }

    fn summary(&self) -> String {
        let first = self.first_error.as_deref().unwrap_or("unknown error");
        format!(
            "{} binding update(s) failed (first: {first})",
            self.failures
        )
    }
}

fn sync_bindings(
    login_fd: BorrowedFd<'_>,
    login: &Path,
    bytes: Option<&[u8]>,
    target_id: Option<&str>,
) -> SyncReport {
    let mut report = SyncReport::default();
    let sessions = match openat(login_fd, "sessions", DIR, Mode::empty()) {
        Ok(fd) => fd,
        Err(Errno::NOENT) => return report,
        Err(e) => {
            report.record(format!("opening sessions: {e}"));
            return report;
        }
    };
    let mut names = Vec::new();
    match Dir::read_from(&sessions) {
        Ok(entries) => {
            for entry in entries {
                match entry {
                    Ok(entry) => {
                        if let Ok(name) = entry.file_name().to_str()
                            && is_binding_key(name)
                        {
                            names.push(name.to_owned());
                        }
                    }
                    Err(e) => report.record(format!("reading sessions dir: {e}")),
                }
            }
        }
        Err(e) => {
            report.record(format!("reading sessions: {e}"));
            return report;
        }
    }
    names.sort();
    for name in names {
        let dir = match openat(&sessions, name.as_str(), DIR, Mode::empty()) {
            Ok(fd) => fd,
            Err(Errno::NOENT | Errno::NOTDIR) => continue,
            Err(Errno::LOOP) => {
                report.record("unexpected symlink in sessions directory".into());
                continue;
            }
            Err(e) => {
                report.record(format!("opening binding for credential update: {e}"));
                continue;
            }
        };
        let result = match bytes {
            Some(bytes) => update_binding_at(login_fd, dir.as_fd(), login, bytes, target_id),
            None => clear_binding_at(login_fd, dir.as_fd(), login),
        };
        if let Err(e) = result {
            report.record(format!("updating binding credentials: {e}"));
        }
    }
    report
}

enum BindingUpdate<'a> {
    Done,
    Commit {
        staged_auth: StagedFile<'a>,
        staged_done: StagedFile<'a>,
        staged_rollback: Option<StagedFile<'a>>,
    },
}

fn unlink_stale_tmp(staging_fd: BorrowedFd<'_>, stale: Option<StaleStaged>) {
    if let Some(s) = stale
        && let Err(e) = unlink_staged_if_matching(staging_fd, &s.name, s.dev, s.ino)
    {
        tracing::warn!("removing superseded staged credential: {e}");
    }
}

fn begin_binding_update<'a>(
    login_fd: BorrowedFd<'a>,
    staging_fd: Option<BorrowedFd<'a>>,
    dir: BorrowedFd<'a>,
    login: &Path,
    bytes: &[u8],
    target_id: Option<&str>,
) -> io::Result<BindingUpdate<'a>> {
    let state = binding_auth_state(dir, login)?;
    if fstat(login_fd)?.st_dev != fstat(dir)?.st_dev {
        return Err(io::Error::other(
            "binding directory must be on the same filesystem as login",
        ));
    }
    let existing_stamp = read_binding_gen_at(dir)?;
    let Some(target_id) = target_id else {
        if let Some(BindingGen::Pending(p)) = existing_stamp {
            let has_staged = match staging_fd {
                Some(sfd) => {
                    verify_staged_if_present(sfd, &p.staged_tmp, p.target_dev, p.target_ino)?
                }
                None => false,
            };
            match unlinkat(dir, BINDING_GEN, AtFlags::empty()) {
                Ok(()) | Err(Errno::NOENT) => {}
                Err(e) => return Err(e.into()),
            }
            if let Some(sfd) = staging_fd.filter(|_| has_staged) {
                unlink_staged_if_matching(sfd, &p.staged_tmp, p.target_dev, p.target_ino)?;
            }
        }
        let unchanged = state == BindingAuth::Regular
            && read_private_copy(dir).is_some_and(|b| b == bytes || binding_is_newer(&b, bytes));
        if !unchanged {
            StagedFile::new(dir, bytes)?.commit(FILE)?;
        }
        return Ok(BindingUpdate::Done);
    };

    let Some(staging_fd) = staging_fd else {
        return Err(io::Error::other("missing auth staging directory"));
    };
    if fstat(staging_fd)?.st_dev != fstat(dir)?.st_dev {
        return Err(io::Error::other(
            "binding directory must be on the same filesystem as login",
        ));
    }
    let reconciled = reconcile_binding_gen(staging_fd, dir, existing_stamp.as_ref())?;
    let stamp_id = (reconciled.applied.as_deref() != Some(target_id)).then_some(target_id);
    let force_this = stamp_id.is_some();
    let unchanged = state == BindingAuth::Regular
        && read_private_copy(dir)
            .is_some_and(|ex| ex == bytes || (!force_this && binding_is_newer(&ex, bytes)));

    if unchanged {
        let done_id = match (stamp_id, reconciled.needs_finalize) {
            (Some(id), _) => Some(id),
            (None, true) => reconciled.applied.as_deref(),
            (None, false) => None,
        };
        if let Some(id) = done_id {
            let done_bytes = encode_binding_gen(&BindingGen::Done { id: id.to_owned() })?;
            StagedFile::new(dir, &done_bytes)?.commit(BINDING_GEN)?;
            unlink_stale_tmp(staging_fd, reconciled.stale_tmp);
        }
        return Ok(BindingUpdate::Done);
    }

    let Some(id) = stamp_id else {
        let staged_auth = StagedFile::new(dir, bytes)?;
        let staged_done = if reconciled.needs_finalize {
            match reconciled.applied.as_deref() {
                Some(done_id) => {
                    let b = encode_binding_gen(&BindingGen::Done {
                        id: done_id.to_owned(),
                    })?;
                    Some(StagedFile::new(dir, &b)?)
                }
                None => None,
            }
        } else {
            None
        };
        staged_auth.commit(FILE)?;
        if let Some(done) = staged_done {
            done.commit(BINDING_GEN)?;
            unlink_stale_tmp(staging_fd, reconciled.stale_tmp);
        }
        return Ok(BindingUpdate::Done);
    };

    // Stage auth.json in adaptor-owned `<login>/.auth.staging` (outside `CODEX_HOME`,
    // unwritable by running turns) and record `prev_file` so even external removal of
    // the staged file cannot silently skip an unpublished renewal.
    let prev_file = if state == BindingAuth::Regular {
        file_identity_at(dir, FILE)?
    } else {
        None
    };
    let mut staged_auth = StagedFile::new(staging_fd, bytes)?;
    let pending_bytes = encode_binding_gen(&BindingGen::Pending(PendingGen {
        id: id.to_owned(),
        staged_tmp: staged_auth.tmp.clone(),
        target_dev: staged_auth.dev,
        target_ino: staged_auth.ino,
        prev_id: reconciled.applied.clone(),
        prev_file,
    }))?;
    let done_bytes = encode_binding_gen(&BindingGen::Done { id: id.to_owned() })?;
    let staged_pending = StagedFile::new(dir, &pending_bytes)?;
    let staged_done = StagedFile::new(dir, &done_bytes)?;
    let staged_rollback = match reconciled.applied.as_ref() {
        Some(prev_id) => {
            let b = encode_binding_gen(&BindingGen::Done {
                id: prev_id.clone(),
            })?;
            Some(StagedFile::new(dir, &b)?)
        }
        None => None,
    };
    staged_pending.commit(BINDING_GEN)?;
    staged_auth.disarm();
    unlink_stale_tmp(staging_fd, reconciled.stale_tmp);
    Ok(BindingUpdate::Commit {
        staged_auth,
        staged_done,
        staged_rollback,
    })
}

fn update_binding_at(
    login_fd: BorrowedFd<'_>,
    dir: BorrowedFd<'_>,
    login: &Path,
    bytes: &[u8],
    target_id: Option<&str>,
) -> io::Result<()> {
    let staging = open_staging_dir_at(login_fd, target_id.is_some())?;
    let staging_fd = staging.as_ref().map(AsFd::as_fd);
    let update = begin_binding_update(login_fd, staging_fd, dir, login, bytes, target_id)?;
    let BindingUpdate::Commit {
        mut staged_auth,
        staged_done,
        staged_rollback,
    } = update
    else {
        return Ok(());
    };
    if let Err(e) = staged_auth.commit_to(dir, FILE) {
        if restore_binding_gen(dir, staged_rollback) {
            staged_auth.unlink();
        }
        return Err(e);
    }
    staged_done.commit(BINDING_GEN)
}

/// The largest small file [`read`] accepts, in bytes.
pub(crate) const LIMIT: u64 = 256 * 1024;

/// Read-only inspection of `<dir>/auth.json` for `health`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Status {
    /// `auth.json` is a private regular file owned by this user with a non-blank token.
    SignedIn,
    /// `auth.json` is absent.
    Missing,
    /// `auth.json` is safe and parses as a JSON object, but holds no non-blank token.
    Unsigned,
    /// `auth.json` is a symlink, not a regular file, not owned by this user, or accessible
    /// to group or others.
    Unsafe { detail: String, fix: String },
    /// `auth.json` cannot be inspected, opened, or read, or exceeds [`LIMIT`].
    Unreadable(String),
    /// `auth.json` does not parse as a JSON object.
    Malformed(String),
}

/// Inspect `auth.json` inside an already-verified account directory descriptor without
/// spawning the CLI, touching a keyring, or following symlinks.
pub fn inspect_at(dir: BorrowedFd<'_>) -> Status {
    let st = match statat(dir, "auth.json", AtFlags::SYMLINK_NOFOLLOW) {
        Ok(st) => st,
        Err(Errno::NOENT) => return Status::Missing,
        Err(e) => return Status::Unreadable(format!("cannot inspect auth.json: {e}")),
    };
    match FileType::from_raw_mode(st.st_mode as _) {
        FileType::Symlink => {
            return Status::Unsafe {
                detail: "auth.json is a symlink".into(),
                fix: "remove the symlink and sign in again with seat-codex login".into(),
            };
        }
        FileType::RegularFile => {}
        _ => {
            return Status::Unsafe {
                detail: "auth.json is not a regular file".into(),
                fix: "remove the invalid auth.json and sign in again with seat-codex login".into(),
            };
        }
    }
    // SAFETY: geteuid has no preconditions.
    let uid = unsafe { libc::geteuid() };
    if st.st_uid != uid {
        return Status::Unsafe {
            detail: "auth.json is not owned by this user".into(),
            fix: "fix ownership and set mode 0600 on auth.json".into(),
        };
    }
    let mode = st.st_mode & 0o7777;
    if mode & 0o077 != 0 {
        return Status::Unsafe {
            detail: format!("auth.json is accessible to group or others (mode {mode:04o})"),
            fix: "chmod 600 on auth.json".into(),
        };
    }
    if u64::try_from(st.st_size).unwrap_or(u64::MAX) > LIMIT {
        return Status::Unreadable(format!("auth.json exceeds {LIMIT} bytes"));
    }
    let flags = OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC;
    let file = match openat(dir, "auth.json", flags, Mode::empty()) {
        Ok(fd) => File::from(fd),
        Err(Errno::LOOP) => {
            return Status::Unsafe {
                detail: "auth.json is a symlink".into(),
                fix: "remove the symlink and sign in again with seat-codex login".into(),
            };
        }
        Err(e) => return Status::Unreadable(format!("cannot read auth.json: {e}")),
    };
    let fmeta = match file.metadata() {
        Ok(m) => m,
        Err(e) => return Status::Unreadable(format!("cannot inspect open auth.json: {e}")),
    };
    if !fmeta.is_file() || fmeta.uid() != uid || fmeta.mode() & 0o077 != 0 {
        return Status::Unsafe {
            detail: "auth.json changed to an unsafe file".into(),
            fix: "ensure auth.json is a regular file owned by this user with mode 0600".into(),
        };
    }
    if fmeta.len() > LIMIT {
        return Status::Unreadable(format!("auth.json exceeds {LIMIT} bytes"));
    }
    let mut bytes = Vec::new();
    if let Err(e) = file.take(LIMIT + 1).read_to_end(&mut bytes) {
        return Status::Unreadable(format!("cannot read auth.json: {e}"));
    }
    if bytes.len() as u64 > LIMIT {
        return Status::Unreadable(format!("auth.json exceeds {LIMIT} bytes"));
    }
    let v: Value = match serde_json::from_slice(&bytes) {
        Ok(v) => v,
        Err(e) => return Status::Malformed(format!("auth.json is not valid JSON: {e}")),
    };
    if !v.is_object() {
        return Status::Malformed("auth.json is not a JSON object".into());
    }
    if token(&v["OPENAI_API_KEY"])
        || token(&v["tokens"]["access_token"])
        || token(&v["tokens"]["refresh_token"])
    {
        Status::SignedIn
    } else {
        Status::Unsigned
    }
}

pub(crate) fn read(path: &Path) -> std::io::Result<Vec<u8>> {
    read_with_limit(path, LIMIT)
}

pub(super) fn read_with_limit(path: &Path, limit: u64) -> std::io::Result<Vec<u8>> {
    let mut opts = OpenOptions::new();
    opts.read(true);
    opts.custom_flags(libc::O_NONBLOCK | libc::O_NOFOLLOW);
    let file = opts.open(path)?;
    let meta = file.metadata()?;
    if !meta.is_file() || meta.len() > limit {
        return Err(std::io::Error::other("expected a small regular file"));
    }
    let mut bytes = Vec::new();
    file.take(limit + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > limit {
        return Err(std::io::Error::other("file too long"));
    }
    Ok(bytes)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::os::unix::fs::{PermissionsExt as _, symlink};

    fn try_lock(login: &Path) -> io::Result<Lock> {
        let (login_fd, lock_fd) = open_lock_fd(login)?;
        retry_on_intr(|| flock(&lock_fd, FlockOperation::NonBlockingLockExclusive))?;
        Ok(Lock {
            login: login_fd,
            _file: File::from(lock_fd),
        })
    }

    /// v2's `checks_configured_credentials_and_rechecks_files_after_logout`, the codex
    /// case, and `a_codex_login_reads_only_its_own_directory` for Codex: a login is its
    /// own directory's file, read afresh at each check.
    #[test]
    fn a_login_is_its_directorys_saved_credentials() {
        let d = tempfile::tempdir().unwrap();
        assert!(!present(d.path()).unwrap());
        let path = d.path().join("auth.json");
        fs::write(&path, r#"{"tokens":{"access_token":"  "}}"#).unwrap();
        assert!(!present(d.path()).unwrap(), "a blank token is none");
        fs::write(&path, r#"{"tokens":{"refresh_token":"fixture"}}"#).unwrap();
        assert!(present(d.path()).unwrap());
        fs::write(&path, r#"{"OPENAI_API_KEY":"fixture"}"#).unwrap();
        assert!(present(d.path()).unwrap());
        fs::remove_file(&path).unwrap();
        assert!(!present(d.path()).unwrap());
        fs::write(&path, "not json").unwrap();
        assert_eq!(
            present(d.path()).unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );
    }

    #[test]
    fn signed_out_binding_sync_retires_an_interrupted_update() {
        let d = tempfile::tempdir().unwrap();
        let login = d.path();
        let dir = login.join("sessions/worker.impl.demo.12.1");
        fs::create_dir_all(&dir).unwrap();
        let old = br#"{"OPENAI_API_KEY":"old-fixture"}"#;
        let new = br#"{"OPENAI_API_KEY":"new-fixture"}"#;
        fs::write(dir.join(FILE), old).unwrap();
        let staged_path = {
            let held = lock(login).unwrap();
            let login_fd = held.login.as_fd();
            let binding_fd = openat(CWD, &dir, DIR, Mode::empty()).unwrap();
            let staging = open_staging_dir_at(login_fd, true).unwrap().unwrap();
            let id = uuid::Uuid::new_v4().to_string();
            let update = begin_binding_update(
                login_fd,
                Some(staging.as_fd()),
                binding_fd.as_fd(),
                login,
                new,
                Some(&id),
            )
            .unwrap();
            let BindingUpdate::Commit { staged_auth, .. } = update else {
                panic!("expected binding commit");
            };
            login.join(STAGING_DIR).join(&staged_auth.tmp)
        };

        fs::write(login.join(FILE), b"{}").unwrap();
        assert!(staged_path.is_file());
        assert!(dir.join(BINDING_GEN).is_file());
        assert!(!login.join(PENDING).exists());
        sync_binding(login, &dir).unwrap();
        assert!(!dir.join(FILE).exists());
        assert!(!dir.join(BINDING_GEN).exists());
        assert!(!staged_path.exists());
        assert!(!login.join(PENDING).exists());
    }

    #[test]
    fn binding_sync_paths_share_the_signed_out_and_damaged_login_rule() {
        let d = tempfile::tempdir().unwrap();
        let login = d.path();
        let dir = login.join("sessions/worker.impl.demo.12.1");
        fs::create_dir_all(&dir).unwrap();
        let auth = login.join(FILE);
        let copy = dir.join(FILE);
        let pending = login.join(PENDING);
        let credential = br#"{"OPENAI_API_KEY":"fixture"}"#;
        for sync in [sync_refreshed as fn(&Path) -> io::Result<()>, retry_pending] {
            fs::write(&copy, credential).unwrap();
            fs::write(&pending, sha256_hex(credential)).unwrap();
            fs::write(&auth, b"{").unwrap();
            assert_eq!(sync(login).unwrap_err().kind(), io::ErrorKind::InvalidData);
            assert_eq!(fs::read(&copy).unwrap(), credential);
            assert!(pending.is_file());
            fs::write(&auth, b"{}").unwrap();
            sync(login).unwrap();
            assert!(!copy.exists());
            assert!(!pending.exists());
        }

        fs::write(&copy, credential).unwrap();
        fs::write(&auth, b"null").unwrap();
        assert_eq!(
            sync_binding(login, &dir).unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );
        assert_eq!(fs::read(&copy).unwrap(), credential);
        fs::write(&auth, b"{}").unwrap();
        sync_binding(login, &dir).unwrap();
        assert!(!copy.exists());
    }

    #[test]
    fn binding_key_filter_matches_only_binding_directories() {
        for valid in [
            "worker.impl.demo.12.1",
            "worker.review-final.hgl-ai.5692.2",
            "worker.impl.my.dotted.repo.7.3",
            "worker.impl.demo.12.1~8",
            "topic.designer.hgl-ai.2445.1",
            "topic.triage.demo.1.1~1",
            "control.triage.1",
        ] {
            assert!(is_binding_key(valid), "expected valid: {valid}");
        }
        for invalid in [
            "2026",
            ".forgotten",
            ".ended",
            ".ending",
            "other",
            "worker.impl.Demo.12.1",
            "worker.impl.demo.12.1~10",
            "worker.impl.a-b.12.1~2",
            "worker.impl.demo.12.01",
            "worker.impl.demo.12.0",
            "worker.impl.demo.0.1",
            "worker.impl.Demo.12.1~8",
            "worker.impl.demo.12.1~0",
            "worker.impl.demo.12.1~08",
            "worker.unknown.demo.12.1",
            "control.triage.0",
            "control.Triage.1",
        ] {
            assert!(!is_binding_key(invalid), "expected invalid: {invalid}");
        }
    }

    #[test]
    fn install_surfaces_incomplete_propagation_and_retry_pending_recovers() {
        let d = tempfile::tempdir().unwrap();
        let login = d.path().join("login");
        let sessions = login.join("sessions");
        let b1 = sessions.join("worker.impl.demo.12.1");
        let b2 = sessions.join("worker.impl.demo.12.2");
        let b3 = sessions.join("worker.impl.demo.12.3");
        let b4 = sessions.join("worker.impl.demo.12.4");
        let dated = sessions.join("2026/11/27");
        // Distinct binding numbers avoid colliding with `b1` on case-insensitive volumes.
        let bad_case = sessions.join("worker.impl.Demo.12.99");
        let bad_mask = sessions.join("worker.impl.demo.12.98~10");
        let forgotten = sessions.join(".forgotten");
        let outside = d.path().join("outside");
        for dir in [
            &b1, &b2, &b3, &b4, &dated, &bad_case, &bad_mask, &forgotten, &outside,
        ] {
            fs::create_dir_all(dir).unwrap();
        }
        let old = concat!(
            r#"{"tokens":{"account_id":"acct-1","access_token":"old"},"#,
            r#""last_refresh":"2026-11-27T17:00:00Z"}"#,
        )
        .as_bytes();
        let new = concat!(
            r#"{"tokens":{"account_id":"acct-1","access_token":"new"},"#,
            r#""last_refresh":"2026-11-27T18:00:00Z"}"#,
        )
        .as_bytes();
        let post_install = concat!(
            r#"{"tokens":{"account_id":"acct-1","access_token":"post"},"#,
            r#""last_refresh":"2026-11-27T19:00:00Z"}"#,
        )
        .as_bytes();
        fs::write(login.join(FILE), old).unwrap();
        fs::write(b1.join(FILE), old).unwrap();
        symlink(login.join(FILE), b2.join(FILE)).unwrap();
        let victim = outside.join("victim.json");
        fs::write(&victim, "untouched").unwrap();
        symlink(&victim, b3.join(FILE)).unwrap();
        fs::write(b4.join(FILE), old).unwrap();
        // SAFETY: geteuid has no preconditions.
        let non_root = unsafe { libc::geteuid() } != 0;
        if non_root {
            fs::set_permissions(&b4, fs::Permissions::from_mode(0o500)).unwrap();
        }

        let err = install(&login, new).unwrap_err();
        assert!(
            err.to_string().contains("incomplete binding update"),
            "{err}"
        );
        assert!(login.join(PENDING).is_file());

        let login_meta = fs::symlink_metadata(login.join(FILE)).unwrap();
        assert!(login_meta.is_file());
        assert!(!login_meta.file_type().is_symlink());
        assert_eq!(login_meta.permissions().mode() & 0o777, 0o600);
        assert_eq!(fs::read(login.join(FILE)).unwrap(), new);

        for dir in [&b1, &b2] {
            let meta = fs::symlink_metadata(dir.join(FILE)).unwrap();
            assert!(meta.is_file());
            assert!(!meta.file_type().is_symlink());
            assert_eq!(meta.permissions().mode() & 0o777, 0o600);
            assert_ne!(meta.ino(), login_meta.ino());
            assert_eq!(fs::read(dir.join(FILE)).unwrap(), new);
        }
        assert_eq!(fs::read_to_string(&victim).unwrap(), "untouched");
        assert!(!sessions.join("2026").join(FILE).exists());
        assert!(!bad_case.join(FILE).exists());
        assert!(!bad_mask.join(FILE).exists());
        assert!(!forgotten.join(FILE).exists());

        // Binding `b1` (which already succeeded) refreshes its copy to a later timestamp.
        // Retrying pending work (even if `sessions/` is temporarily unreadable) or calling
        // `sync_binding` on `b1` must preserve it while `b3`/`b4` are still failing.
        let b1_auth = b1.join(FILE);
        fs::write(&b1_auth, post_install).unwrap();
        fs::set_permissions(&b1_auth, fs::Permissions::from_mode(0o600)).unwrap();
        if non_root {
            fs::set_permissions(&sessions, fs::Permissions::from_mode(0o000)).unwrap();
            assert!(retry_pending(&login).is_err());
            fs::set_permissions(&sessions, fs::Permissions::from_mode(0o700)).unwrap();
        }
        assert!(retry_pending(&login).is_err());
        assert_eq!(fs::read(&b1_auth).unwrap(), post_install);
        sync_binding(&login, &b1).unwrap();
        assert_eq!(fs::read(&b1_auth).unwrap(), post_install);

        // Fix the broken bindings and retry pending propagation; `b1` stays preserved.
        fs::remove_file(b3.join(FILE)).unwrap();
        if non_root {
            assert_eq!(fs::read(b4.join(FILE)).unwrap(), old);
            fs::set_permissions(&b4, fs::Permissions::from_mode(0o700)).unwrap();
        }
        retry_pending(&login).unwrap();
        assert!(!login.join(PENDING).exists());
        assert_eq!(fs::read(&b1_auth).unwrap(), post_install);
        assert_eq!(fs::read(b3.join(FILE)).unwrap(), new);
        assert_eq!(fs::read(b4.join(FILE)).unwrap(), new);
        assert!(!sessions.join("2026").join(FILE).exists());

        // Symlinked `<login>/auth.json` is refused by install.
        fs::remove_file(login.join(FILE)).unwrap();
        symlink(&victim, login.join(FILE)).unwrap();
        assert!(install(&login, new).is_err());
        assert_eq!(fs::read_to_string(&victim).unwrap(), "untouched");
    }

    #[test]
    fn install_serializes_with_the_per_login_lock() {
        use std::sync::mpsc;

        let d = tempfile::tempdir().unwrap();
        let login = d.path().join("login");
        let binding = login.join("sessions/worker.impl.demo.12.1");
        fs::create_dir_all(&binding).unwrap();
        let first = br#"{"tokens":{"access_token":"first"}}"#;
        let second = br#"{"tokens":{"access_token":"second"}}"#;

        let mut contended_lock = None;
        let mut blocked_second = false;
        let login = login.as_path();
        std::thread::scope(|s| {
            let (entered_tx, entered_rx) = mpsc::channel();
            let (release_tx, release_rx) = mpsc::channel();
            let (second_tx, second_rx) = mpsc::channel();
            let t1 = s.spawn(move || {
                install_with(login, first, || {
                    let _ = entered_tx.send(());
                    let _ = release_rx.recv();
                })
                .unwrap();
            });
            // Wait until `t1` has acquired `.auth.lock` inside `install_with`.
            entered_rx.recv().unwrap();
            contended_lock = try_lock(login).err().map(|e| e.kind());
            let t2 = s.spawn(move || {
                install_with(login, second, || {
                    let _ = second_tx.send(());
                })
                .unwrap();
            });
            // While `t1` holds `.auth.lock`, `t2` cannot enter its locked section.
            blocked_second = second_rx.try_recv().is_err();
            // Always release `t1` before asserting so a regression never hangs `scope`.
            let _ = release_tx.send(());
            let _ = second_rx.recv();
            t1.join().unwrap();
            t2.join().unwrap();
        });
        assert_eq!(contended_lock, Some(io::ErrorKind::WouldBlock));
        assert!(blocked_second);
        assert_eq!(fs::read(login.join(FILE)).unwrap(), second);
        assert_eq!(fs::read(binding.join(FILE)).unwrap(), second);
    }

    #[test]
    fn a_renewal_is_busy_under_its_lock_and_incomplete_once_abandoned() {
        let d = tempfile::tempdir().unwrap();
        let login = d.path().join("login");
        let binding = login.join("sessions/worker.impl.demo.12.1");
        fs::create_dir_all(&binding).unwrap();
        let first = br#"{"tokens":{"access_token":"first"}}"#;
        let second = br#"{"tokens":{"access_token":"second"}}"#;
        let dir = openat(CWD, &login, DIR, Mode::empty()).unwrap();
        let state = || renewal_at(dir.as_fd()).unwrap();

        assert_eq!(state(), Renewal::Clean);
        assert!(!login.join(LOCK).exists(), "the inspection writes nothing");
        install(&login, first).unwrap();
        assert_eq!(state(), Renewal::Clean);

        // The writer has published its marker and still holds the lock. An inspection that
        // waited for it ends once it is released, and only then is anything asserted.
        let (busy, marked) = std::thread::scope(|s| {
            let held = lock(&login).unwrap();
            let begun = begin_install(held.login.as_fd(), second).unwrap();
            let (tx, rx) = std::sync::mpsc::channel();
            s.spawn(move || tx.send(state()));
            // test-sleeps: exception: guard a hang of an inspection that waits for the lock.
            let busy = rx.recv_timeout(std::time::Duration::from_secs(30));
            let marked = pending_at(dir.as_fd());
            // It goes without finishing.
            drop(begun);
            drop(held);
            (busy, marked)
        });
        assert_eq!(busy, Ok(Renewal::Busy), "the inspection never waits");
        assert!(marked.unwrap(), "a retry sees the marker");
        assert_eq!(state(), Renewal::Incomplete);
        retry_pending(&login).unwrap();
        assert_eq!(state(), Renewal::Clean);

        // A marker without a lock file has no live writer, and a lock that is no regular
        // file tells nothing.
        fs::write(login.join(PENDING), "deadbeef").unwrap();
        fs::remove_file(login.join(LOCK)).unwrap();
        assert_eq!(state(), Renewal::Incomplete);
        symlink(login.join(FILE), login.join(LOCK)).unwrap();
        assert!(renewal_at(dir.as_fd()).is_err());
    }

    #[test]
    fn sync_preserves_newer_binding_refresh_and_fails_closed_on_permission_errors() {
        let d = tempfile::tempdir().unwrap();
        let login = d.path().join("login");
        let binding = login.join("sessions/worker.impl.demo.12.1");
        fs::create_dir_all(&binding).unwrap();
        fs::set_permissions(&login, fs::Permissions::from_mode(0o700)).unwrap();

        let older = concat!(
            r#"{"tokens":{"account_id":"acct-1","access_token":"t1"},"#,
            r#""last_refresh":"2026-11-27T17:00:00Z"}"#,
        )
        .as_bytes();
        let newer = concat!(
            r#"{"tokens":{"account_id":"acct-1","access_token":"t2"},"#,
            r#""last_refresh":"2026-11-27T18:00:00Z"}"#,
        )
        .as_bytes();
        let explicit = br#"{"tokens":{"account_id":"acct-1","access_token":"t3"}}"#;

        install(&login, older).unwrap();
        assert_eq!(fs::read(binding.join(FILE)).unwrap(), older);

        // Simulate a running CLI refreshing its own binding copy with a newer `last_refresh`.
        let b_auth = binding.join(FILE);
        fs::write(&b_auth, newer).unwrap();
        fs::set_permissions(&b_auth, fs::Permissions::from_mode(0o600)).unwrap();

        // Routine `sync_binding` and `sync_refreshed` preserve the newer binding copy.
        sync_binding(&login, &binding).unwrap();
        assert_eq!(fs::read(binding.join(FILE)).unwrap(), newer);
        sync_refreshed(&login).unwrap();
        assert_eq!(fs::read(binding.join(FILE)).unwrap(), newer);

        // Explicit `install` (device renewal) replaces even a newer binding copy.
        install(&login, explicit).unwrap();
        assert_eq!(fs::read(binding.join(FILE)).unwrap(), explicit);

        // SAFETY: geteuid has no preconditions.
        if unsafe { libc::geteuid() } != 0 {
            let lock_path = login.join(LOCK);
            let auth_path = login.join(FILE);
            let mode = |p: &Path, m| {
                fs::set_permissions(p, fs::Permissions::from_mode(m)).unwrap();
            };

            // Mode-000 `.auth.lock` outside confinement is an error, never proof of confinement.
            mode(&lock_path, 0o000);
            assert!(!login_dir_confined(&login));
            assert_eq!(
                sync_binding(&login, &binding).unwrap_err().kind(),
                io::ErrorKind::PermissionDenied
            );
            mode(&auth_path, 0o000);
            assert!(!login_dir_confined(&login));
            mode(&auth_path, 0o600);
            mode(&lock_path, 0o600);
        }

        // Signing out removes the stale binding copy and generation stamp on the next sync.
        fs::remove_file(login.join(FILE)).unwrap();
        sync_binding(&login, &binding).unwrap();
        assert!(!binding.join(FILE).exists());
        assert!(!binding.join(BINDING_GEN).exists());
        assert!(!login.join(GEN).exists());
    }

    #[test]
    fn sessions_mode_0300_where_and_retry_preserve_post_install_refresh() {
        // SAFETY: geteuid has no preconditions.
        if unsafe { libc::geteuid() } == 0 {
            return;
        }
        let d = tempfile::tempdir().unwrap();
        let login = d.path().join("login");
        let sessions = login.join("sessions");
        let b1 = sessions.join("worker.impl.demo.12.1");
        let b2 = sessions.join("worker.impl.demo.12.2");
        fs::create_dir_all(&b1).unwrap();
        fs::create_dir_all(&b2).unwrap();

        let t18 = concat!(
            r#"{"tokens":{"account_id":"acct-1","access_token":"t18"},"#,
            r#""last_refresh":"2026-11-27T18:00:00Z"}"#,
        )
        .as_bytes();
        let t20 = concat!(
            r#"{"tokens":{"account_id":"acct-1","access_token":"t20"},"#,
            r#""last_refresh":"2026-11-27T20:00:00Z"}"#,
        )
        .as_bytes();

        for dir in [&b1, &b2] {
            let p = dir.join(FILE);
            fs::write(&p, t20).unwrap();
            fs::set_permissions(&p, fs::Permissions::from_mode(0o600)).unwrap();
        }
        // `sessions/` mode 0300 blocks enumeration while allowing traversal to `b1`.
        fs::set_permissions(&sessions, fs::Permissions::from_mode(0o300)).unwrap();
        assert!(install(&login, t18).is_err());
        assert!(login.join(PENDING).is_file());

        // `where` for `b1` traverses `sessions/` and applies the explicit renewal to `b1`.
        sync_binding(&login, &b1).unwrap();
        assert_eq!(fs::read(b1.join(FILE)).unwrap(), t18);
        assert!(retry_pending(&login).is_err());

        // `b1` then refreshes to a later same-account timestamp (`t20`).
        let b1_auth = b1.join(FILE);
        fs::write(&b1_auth, t20).unwrap();
        fs::set_permissions(&b1_auth, fs::Permissions::from_mode(0o600)).unwrap();

        // Restoring `sessions/` and retrying preserves `b1`'s newer copy while forcing `b2`.
        fs::set_permissions(&sessions, fs::Permissions::from_mode(0o700)).unwrap();
        retry_pending(&login).unwrap();
        assert_eq!(fs::read(&b1_auth).unwrap(), t20);
        assert_eq!(fs::read(b2.join(FILE)).unwrap(), t18);
        assert!(!login.join(PENDING).exists());
    }

    #[test]
    fn many_failed_bindings_keep_pending_bounded_and_recover_last_target() {
        // SAFETY: geteuid has no preconditions.
        if unsafe { libc::geteuid() } == 0 {
            return;
        }
        let d = tempfile::tempdir().unwrap();
        let login = d.path().join("login");
        let sessions = login.join("sessions");
        fs::create_dir_all(&sessions).unwrap();

        let t18 = concat!(
            r#"{"tokens":{"account_id":"acct-1","access_token":"t18"},"#,
            r#""last_refresh":"2026-11-27T18:00:00Z"}"#,
        )
        .as_bytes();
        let t20 = concat!(
            r#"{"tokens":{"account_id":"acct-1","access_token":"t20"},"#,
            r#""last_refresh":"2026-11-27T20:00:00Z"}"#,
        )
        .as_bytes();

        let pad = "a".repeat(90);
        let mut dirs = Vec::with_capacity(2_500);
        for i in 1..=2_500 {
            let dir = sessions.join(format!("worker.impl.{pad}-{i:05}.12.1"));
            fs::create_dir(&dir).unwrap();
            dirs.push(dir);
        }
        let last = dirs.last().unwrap().clone();
        let last_auth = last.join(FILE);
        fs::write(&last_auth, t20).unwrap();
        fs::set_permissions(&last_auth, fs::Permissions::from_mode(0o600)).unwrap();
        for dir in &dirs {
            fs::set_permissions(dir, fs::Permissions::from_mode(0o500)).unwrap();
        }

        // All 2,500 bindings fail, yet `.auth.pending` stays constant-size (64 bytes).
        assert!(install(&login, t18).is_err());
        let pending_len = fs::metadata(login.join(PENDING)).unwrap().len();
        assert_eq!(pending_len, 64);

        // An unrelated healthy binding still syncs cleanly while `.auth.pending` exists.
        let healthy = sessions.join("control.triage.1");
        fs::create_dir(&healthy).unwrap();
        sync_binding(&login, &healthy).unwrap();
        assert_eq!(fs::read(healthy.join(FILE)).unwrap(), t18);

        // Remove the first 2,499 failed dirs and restore the 2,500th; retry forces `last`
        // to `t18` despite its later `t20` timestamp, and clears `.auth.pending`.
        for dir in &dirs[..2_499] {
            fs::set_permissions(dir, fs::Permissions::from_mode(0o700)).unwrap();
            fs::remove_dir(dir).unwrap();
        }
        fs::set_permissions(&last, fs::Permissions::from_mode(0o700)).unwrap();
        retry_pending(&login).unwrap();
        assert_eq!(fs::read(&last_auth).unwrap(), t18);
        assert!(!login.join(PENDING).exists());
    }

    #[test]
    fn sync_refreshed_respects_digest_and_preserves_per_binding_force() {
        // SAFETY: geteuid has no preconditions.
        if unsafe { libc::geteuid() } == 0 {
            return;
        }
        let d = tempfile::tempdir().unwrap();
        let login = d.path().join("login");
        let sessions = login.join("sessions");
        let b1 = sessions.join("worker.impl.demo.12.1");
        let b2 = sessions.join("worker.impl.demo.12.2");
        fs::create_dir_all(&b1).unwrap();
        fs::create_dir_all(&b2).unwrap();

        let t18 = concat!(
            r#"{"tokens":{"account_id":"acct-1","access_token":"t18"},"#,
            r#""last_refresh":"2026-11-27T18:00:00Z"}"#,
        )
        .as_bytes();
        let t19 = concat!(
            r#"{"tokens":{"account_id":"acct-1","access_token":"t19"},"#,
            r#""last_refresh":"2026-11-27T19:00:00Z"}"#,
        )
        .as_bytes();
        let t20 = concat!(
            r#"{"tokens":{"account_id":"acct-1","access_token":"t20"},"#,
            r#""last_refresh":"2026-11-27T20:00:00Z"}"#,
        )
        .as_bytes();

        // Device install (`t18`) updates `b1` and fails on read-only `b2`.
        let b2_auth = b2.join(FILE);
        fs::write(&b2_auth, t20).unwrap();
        fs::set_permissions(&b2_auth, fs::Permissions::from_mode(0o600)).unwrap();
        fs::set_permissions(&b2, fs::Permissions::from_mode(0o500)).unwrap();
        assert!(install(&login, t18).is_err());

        // Same-digest `sync_refreshed` failing to open `sessions/` retains `b2`'s forced state.
        fs::set_permissions(&sessions, fs::Permissions::from_mode(0o000)).unwrap();
        assert!(sync_refreshed(&login).is_err());
        fs::set_permissions(&sessions, fs::Permissions::from_mode(0o700)).unwrap();
        // Same-digest `sync_refreshed` while `b2` is still read-only also retains forced state.
        assert!(sync_refreshed(&login).is_err());
        fs::set_permissions(&b2, fs::Permissions::from_mode(0o700)).unwrap();
        retry_pending(&login).unwrap();
        assert_eq!(fs::read(&b2_auth).unwrap(), t18);
        assert!(!login.join(PENDING).exists());

        // Now fail a fresh device install (`t18`) on `b2`, then simulate `app-server`
        // refreshing `<login>/auth.json` to a NEW digest (`t19`) while `b2` has `t20`.
        fs::write(&b2_auth, t20).unwrap();
        fs::set_permissions(&b2_auth, fs::Permissions::from_mode(0o600)).unwrap();
        fs::set_permissions(&b2, fs::Permissions::from_mode(0o500)).unwrap();
        assert!(install(&login, t18).is_err());
        fs::set_permissions(&b2, fs::Permissions::from_mode(0o700)).unwrap();
        fs::write(login.join(FILE), t19).unwrap();
        sync_refreshed(&login).unwrap();
        // Stale force from `t18` must not overwrite `b2`'s strictly newer `t20`.
        assert_eq!(fs::read(&b2_auth).unwrap(), t20);
        assert_eq!(fs::read(b1.join(FILE)).unwrap(), t19);
        assert!(!login.join(PENDING).exists());
    }

    #[test]
    fn install_leaves_previous_login_intact_when_metadata_fails() {
        let d = tempfile::tempdir().unwrap();
        let login = d.path().join("login");
        let binding = login.join("sessions/worker.impl.demo.12.1");
        fs::create_dir_all(&binding).unwrap();

        let old = concat!(
            r#"{"tokens":{"account_id":"acct-1","access_token":"old"},"#,
            r#""last_refresh":"2026-11-27T17:00:00Z"}"#,
        )
        .as_bytes();
        let new = concat!(
            r#"{"tokens":{"account_id":"acct-1","access_token":"new"},"#,
            r#""last_refresh":"2026-11-27T18:00:00Z"}"#,
        )
        .as_bytes();
        install(&login, old).unwrap();
        assert!(!login.join(PENDING).exists());

        // Obstructing `.auth.gen` with a directory fails before committing `auth.json`.
        fs::remove_file(login.join(GEN)).unwrap();
        fs::create_dir(login.join(GEN)).unwrap();
        assert!(install(&login, new).is_err());
        assert_eq!(fs::read(login.join(FILE)).unwrap(), old);
        assert_eq!(fs::read(binding.join(FILE)).unwrap(), old);
        assert!(!login.join(PENDING).exists());
        fs::remove_dir(login.join(GEN)).unwrap();

        // Obstructing `.auth.pending` with a directory also leaves the previous login intact.
        fs::create_dir(login.join(PENDING)).unwrap();
        assert!(install(&login, new).is_err());
        assert_eq!(fs::read(login.join(FILE)).unwrap(), old);
        assert_eq!(fs::read(binding.join(FILE)).unwrap(), old);
        fs::remove_dir(login.join(PENDING)).unwrap();

        // Removing the obstruction lets a subsequent install succeed cleanly.
        install(&login, new).unwrap();
        assert_eq!(fs::read(login.join(FILE)).unwrap(), new);
        assert_eq!(fs::read(binding.join(FILE)).unwrap(), new);
        assert!(!login.join(PENDING).exists());
    }

    #[test]
    fn unreadable_and_obstructed_binding_stamp_fail_closed_without_clobbering() {
        // SAFETY: geteuid has no preconditions.
        if unsafe { libc::geteuid() } == 0 {
            return;
        }
        let d = tempfile::tempdir().unwrap();
        let login = d.path().join("login");
        let b1 = login.join("sessions/worker.impl.demo.12.1");
        let b2 = login.join("sessions/worker.impl.demo.12.2");
        let outside = d.path().join("outside");
        for dir in [&b1, &b2, &outside] {
            fs::create_dir_all(dir).unwrap();
        }

        let t18 = concat!(
            r#"{"tokens":{"account_id":"acct-1","access_token":"t18"},"#,
            r#""last_refresh":"2026-11-27T18:00:00Z"}"#,
        )
        .as_bytes();
        let t20 = concat!(
            r#"{"tokens":{"account_id":"acct-1","access_token":"t20"},"#,
            r#""last_refresh":"2026-11-27T20:00:00Z"}"#,
        )
        .as_bytes();

        // Install `t18`, then let `b1` refresh to strictly newer `t20`.
        install(&login, t18).unwrap();
        let b1_auth = b1.join(FILE);
        fs::write(&b1_auth, t20).unwrap();
        fs::set_permissions(&b1_auth, fs::Permissions::from_mode(0o600)).unwrap();

        // Mode-000 `.hgl-auth-gen` while `b1` is writable must fail closed, never clobber `t20`.
        let b1_stamp = b1.join(BINDING_GEN);
        fs::set_permissions(&b1_stamp, fs::Permissions::from_mode(0o000)).unwrap();
        assert_eq!(
            sync_binding(&login, &b1).unwrap_err().kind(),
            io::ErrorKind::PermissionDenied
        );
        assert_eq!(fs::read(&b1_auth).unwrap(), t20);
        assert!(sync_refreshed(&login).is_err());
        assert_eq!(fs::read(&b1_auth).unwrap(), t20);
        assert!(login.join(PENDING).is_file());

        // Restoring readability lets retry clear pending while still preserving `b1`'s `t20`.
        fs::set_permissions(&b1_stamp, fs::Permissions::from_mode(0o600)).unwrap();
        retry_pending(&login).unwrap();
        assert_eq!(fs::read(&b1_auth).unwrap(), t20);
        assert!(!login.join(PENDING).exists());

        // Truncating the valid stamp to its first byte or corrupting its UUID must fail
        // closed without clobbering `b1`'s newer `t20`.
        let saved_stamp = fs::read(&b1_stamp).unwrap();
        fs::write(&b1_stamp, &saved_stamp[..1]).unwrap();
        fs::set_permissions(&b1_stamp, fs::Permissions::from_mode(0o600)).unwrap();
        assert!(sync_binding(&login, &b1).is_err());
        assert_eq!(fs::read(&b1_auth).unwrap(), t20);
        fs::write(&b1_stamp, br#"{"state":"done","id":"not-a-uuid"}"#).unwrap();
        fs::set_permissions(&b1_stamp, fs::Permissions::from_mode(0o600)).unwrap();
        assert!(sync_binding(&login, &b1).is_err());
        assert_eq!(fs::read(&b1_auth).unwrap(), t20);
        fs::write(&b1_stamp, &saved_stamp).unwrap();
        fs::set_permissions(&b1_stamp, fs::Permissions::from_mode(0o600)).unwrap();
        sync_binding(&login, &b1).unwrap();
        assert_eq!(fs::read(&b1_auth).unwrap(), t20);

        // A directory at `b2/.hgl-auth-gen` must fail before exposing `t18` in `b2/auth.json`.
        let b2_auth = b2.join(FILE);
        fs::write(&b2_auth, t20).unwrap();
        fs::set_permissions(&b2_auth, fs::Permissions::from_mode(0o600)).unwrap();
        fs::remove_file(b2.join(BINDING_GEN)).unwrap();
        fs::create_dir(b2.join(BINDING_GEN)).unwrap();
        assert!(install(&login, t18).is_err());
        assert_eq!(fs::read(&b2_auth).unwrap(), t20);
        assert!(sync_binding(&login, &b2).is_err());
        assert_eq!(fs::read(&b2_auth).unwrap(), t20);

        // Removing the directory lets retry apply `t18` and stamp `b2/.hgl-auth-gen`.
        fs::remove_dir(b2.join(BINDING_GEN)).unwrap();
        retry_pending(&login).unwrap();
        assert_eq!(fs::read(&b2_auth).unwrap(), t18);
        assert!(b2.join(BINDING_GEN).is_file());
        assert!(!login.join(PENDING).exists());

        // A symlinked `.hgl-auth-gen` also fails closed without touching its target.
        let victim = outside.join("stamp-victim");
        fs::write(&victim, "untouched").unwrap();
        fs::remove_file(b2.join(BINDING_GEN)).unwrap();
        symlink(&victim, b2.join(BINDING_GEN)).unwrap();
        assert!(sync_binding(&login, &b2).is_err());
        assert_eq!(fs::read_to_string(&victim).unwrap(), "untouched");
    }

    #[test]
    fn interrupted_metadata_commits_reconcile_cleanly_on_retry() {
        // SAFETY: geteuid has no preconditions.
        if unsafe { libc::geteuid() } == 0 {
            return;
        }
        let d = tempfile::tempdir().unwrap();
        let login = d.path().join("login");
        let b1 = login.join("sessions/worker.impl.demo.12.1");
        let b2 = login.join("sessions/worker.impl.demo.12.2");
        fs::create_dir_all(&b1).unwrap();
        fs::create_dir_all(&b2).unwrap();

        let t18 = concat!(
            r#"{"tokens":{"account_id":"acct-1","access_token":"t18"},"#,
            r#""last_refresh":"2026-11-27T18:00:00Z"}"#,
        )
        .as_bytes();
        let t19 = concat!(
            r#"{"tokens":{"account_id":"acct-1","access_token":"t19"},"#,
            r#""last_refresh":"2026-11-27T19:00:00Z"}"#,
        )
        .as_bytes();
        let t20 = concat!(
            r#"{"tokens":{"account_id":"acct-1","access_token":"t20"},"#,
            r#""last_refresh":"2026-11-27T20:00:00Z"}"#,
        )
        .as_bytes();
        let t20_post = concat!(
            r#"{"tokens":{"account_id":"acct-1","access_token":"t20-post"},"#,
            r#""last_refresh":"2026-11-27T20:00:00Z"}"#,
        )
        .as_bytes();
        let t21 = concat!(
            r#"{"tokens":{"account_id":"acct-1","access_token":"t21"},"#,
            r#""last_refresh":"2026-11-27T21:00:00Z"}"#,
        )
        .as_bytes();

        // 1. Start with A (`t18`) pending on read-only `b2` (holding `t20`).
        let b2_auth = b2.join(FILE);
        fs::write(&b2_auth, t20).unwrap();
        fs::set_permissions(&b2_auth, fs::Permissions::from_mode(0o600)).unwrap();
        fs::set_permissions(&b2, fs::Permissions::from_mode(0o500)).unwrap();
        assert!(install(&login, t18).is_err());

        // Unreadable `.auth.gen` fails `install` without modifying `auth.json`.
        let gen_path = login.join(GEN);
        fs::set_permissions(&gen_path, fs::Permissions::from_mode(0o000)).unwrap();
        assert_eq!(
            install(&login, t19).unwrap_err().kind(),
            io::ErrorKind::PermissionDenied
        );
        assert_eq!(fs::read(login.join(FILE)).unwrap(), t18);
        fs::set_permissions(&gen_path, fs::Permissions::from_mode(0o600)).unwrap();

        // Interrupt B (`t19`) and then C (`t21`) after committing metadata but before
        // publishing `auth.json`: A's generation must still be preserved for retry.
        {
            let held = lock(&login).unwrap();
            let _interrupted_b = begin_install(held.login.as_fd(), t19).unwrap();
        }
        {
            let held = lock(&login).unwrap();
            let _interrupted_c = begin_install(held.login.as_fd(), t21).unwrap();
        }
        assert_eq!(fs::read(login.join(FILE)).unwrap(), t18);
        fs::set_permissions(&b2, fs::Permissions::from_mode(0o700)).unwrap();
        retry_pending(&login).unwrap();
        assert_eq!(fs::read(&b2_auth).unwrap(), t18);
        assert!(!login.join(PENDING).exists());

        // 2a. Interrupt a binding update after committing Pending stamp, before auth.json:
        // the unpublished staged file lives in `<login>/.auth.staging` (outside CODEX_HOME),
        // so retry reconciles as unapplied, forces `t18` over `t20`, and removes it.
        fs::write(&b2_auth, t20).unwrap();
        fs::set_permissions(&b2_auth, fs::Permissions::from_mode(0o600)).unwrap();
        fs::set_permissions(&b2, fs::Permissions::from_mode(0o500)).unwrap();
        assert!(install(&login, t18).is_err());
        fs::set_permissions(&b2, fs::Permissions::from_mode(0o700)).unwrap();
        let target_id = {
            let held = lock(&login).unwrap();
            let digest = sha256_hex(t18);
            active_gen_id_at(held.login.as_fd(), &digest)
                .unwrap()
                .unwrap()
        };
        let staged_tmp_path = {
            let held = lock(&login).unwrap();
            let dir_fd = openat(CWD, &b2, DIR, Mode::empty()).unwrap();
            let lfd = held.login.as_fd();
            let staging = open_staging_dir_at(lfd, true).unwrap().unwrap();
            let sfd = Some(staging.as_fd());
            let id = Some(target_id.as_str());
            let update = begin_binding_update(lfd, sfd, dir_fd.as_fd(), &login, t18, id).unwrap();
            let BindingUpdate::Commit { staged_auth, .. } = update else {
                panic!("expected binding commit");
            };
            login.join(STAGING_DIR).join(&staged_auth.tmp)
            // Drop without committing `auth.json` or rolling back (simulating process exit).
        };
        assert!(staged_tmp_path.is_file());
        assert_eq!(fs::read(&b2_auth).unwrap(), t20);
        retry_pending(&login).unwrap();
        assert_eq!(fs::read(&b2_auth).unwrap(), t18);
        assert!(!staged_tmp_path.exists());
        assert!(!login.join(PENDING).exists());

        // 2b. Even if the staged temp file is removed externally before publication while
        // `b2/auth.json` remains untouched (`t20`), `prev_file` proves it was unpublished
        // and retry still forces `t18` over `t20`. If a byte-identical `t20` is renamed onto
        // a different inode after staged removal, reconciliation fails closed as ambiguous
        // instead of silently clearing `.auth.pending`.
        fs::write(&b2_auth, t20).unwrap();
        fs::set_permissions(&b2_auth, fs::Permissions::from_mode(0o600)).unwrap();
        fs::set_permissions(&b2, fs::Permissions::from_mode(0o500)).unwrap();
        assert!(install(&login, t18).is_err());
        fs::set_permissions(&b2, fs::Permissions::from_mode(0o700)).unwrap();
        let target_id = {
            let held = lock(&login).unwrap();
            let digest = sha256_hex(t18);
            active_gen_id_at(held.login.as_fd(), &digest)
                .unwrap()
                .unwrap()
        };
        let staged_tmp_path = {
            let held = lock(&login).unwrap();
            let dir_fd = openat(CWD, &b2, DIR, Mode::empty()).unwrap();
            let lfd = held.login.as_fd();
            let staging = open_staging_dir_at(lfd, true).unwrap().unwrap();
            let sfd = Some(staging.as_fd());
            let id = Some(target_id.as_str());
            let update = begin_binding_update(lfd, sfd, dir_fd.as_fd(), &login, t18, id).unwrap();
            let BindingUpdate::Commit { staged_auth, .. } = update else {
                panic!("expected binding commit");
            };
            login.join(STAGING_DIR).join(&staged_auth.tmp)
        };
        fs::remove_file(&staged_tmp_path).unwrap();
        retry_pending(&login).unwrap();
        assert_eq!(fs::read(&b2_auth).unwrap(), t18);
        assert!(!login.join(PENDING).exists());

        // Byte-identical `t20` renamed onto a new inode after external staged removal.
        fs::write(&b2_auth, t20).unwrap();
        fs::set_permissions(&b2_auth, fs::Permissions::from_mode(0o600)).unwrap();
        fs::set_permissions(&b2, fs::Permissions::from_mode(0o500)).unwrap();
        assert!(install(&login, t18).is_err());
        fs::set_permissions(&b2, fs::Permissions::from_mode(0o700)).unwrap();
        let target_id = {
            let held = lock(&login).unwrap();
            let digest = sha256_hex(t18);
            active_gen_id_at(held.login.as_fd(), &digest)
                .unwrap()
                .unwrap()
        };
        let staged_tmp_path = {
            let held = lock(&login).unwrap();
            let dir_fd = openat(CWD, &b2, DIR, Mode::empty()).unwrap();
            let lfd = held.login.as_fd();
            let staging = open_staging_dir_at(lfd, true).unwrap().unwrap();
            let sfd = Some(staging.as_fd());
            let id = Some(target_id.as_str());
            let update = begin_binding_update(lfd, sfd, dir_fd.as_fd(), &login, t18, id).unwrap();
            let BindingUpdate::Commit { staged_auth, .. } = update else {
                panic!("expected binding commit");
            };
            login.join(STAGING_DIR).join(&staged_auth.tmp)
        };
        fs::remove_file(&staged_tmp_path).unwrap();
        let copy_tmp = b2.join("copy-same-t20.tmp");
        fs::write(&copy_tmp, t20).unwrap();
        fs::set_permissions(&copy_tmp, fs::Permissions::from_mode(0o600)).unwrap();
        fs::rename(&copy_tmp, &b2_auth).unwrap();
        assert!(retry_pending(&login).is_err());
        assert!(login.join(PENDING).is_file());
        assert_eq!(fs::read(&b2_auth).unwrap(), t20);
        // Clearing the ambiguous stamp lets retry complete and apply `t18`.
        fs::remove_file(b2.join(BINDING_GEN)).unwrap();
        retry_pending(&login).unwrap();
        assert_eq!(fs::read(&b2_auth).unwrap(), t18);
        assert!(!login.join(PENDING).exists());

        // 2c. If `app-server` replaces `<login>/auth.json` with a new digest (`t21`) before
        // retry (so no explicit generation is active), `sync_refreshed` verifies identity
        // before unlinking the superseded staged file and retiring the obsolete `Pending`
        // stamp, and refuses to delete an unrelated file at the recorded name.
        fs::write(&b2_auth, t20).unwrap();
        fs::set_permissions(&b2_auth, fs::Permissions::from_mode(0o600)).unwrap();
        fs::set_permissions(&b2, fs::Permissions::from_mode(0o500)).unwrap();
        assert!(install(&login, t18).is_err());
        fs::set_permissions(&b2, fs::Permissions::from_mode(0o700)).unwrap();
        let target_id = {
            let held = lock(&login).unwrap();
            let digest = sha256_hex(t18);
            active_gen_id_at(held.login.as_fd(), &digest)
                .unwrap()
                .unwrap()
        };
        let staged_tmp_path = {
            let held = lock(&login).unwrap();
            let dir_fd = openat(CWD, &b2, DIR, Mode::empty()).unwrap();
            let lfd = held.login.as_fd();
            let staging = open_staging_dir_at(lfd, true).unwrap().unwrap();
            let sfd = Some(staging.as_fd());
            let id = Some(target_id.as_str());
            let update = begin_binding_update(lfd, sfd, dir_fd.as_fd(), &login, t18, id).unwrap();
            let BindingUpdate::Commit { staged_auth, .. } = update else {
                panic!("expected binding commit");
            };
            login.join(STAGING_DIR).join(&staged_auth.tmp)
        };
        assert!(staged_tmp_path.is_file());
        // Replace the staged file with a different inode at the same name: superseded cleanup
        // must fail closed without deleting the unrelated file.
        let other_tmp = login.join(STAGING_DIR).join("other.tmp");
        fs::write(&other_tmp, b"other-staged").unwrap();
        fs::set_permissions(&other_tmp, fs::Permissions::from_mode(0o600)).unwrap();
        fs::rename(&other_tmp, &staged_tmp_path).unwrap();
        fs::write(login.join(FILE), t21).unwrap();
        assert!(sync_refreshed(&login).is_err());
        assert_eq!(fs::read(&staged_tmp_path).unwrap(), b"other-staged");
        // Restore a real superseded Pending update and verify clean retirement.
        fs::remove_file(&staged_tmp_path).unwrap();
        fs::remove_file(b2.join(BINDING_GEN)).unwrap();
        fs::write(&b2_auth, t20).unwrap();
        fs::set_permissions(&b2_auth, fs::Permissions::from_mode(0o600)).unwrap();
        fs::set_permissions(&b2, fs::Permissions::from_mode(0o500)).unwrap();
        assert!(install(&login, t18).is_err());
        fs::set_permissions(&b2, fs::Permissions::from_mode(0o700)).unwrap();
        let target_id = {
            let held = lock(&login).unwrap();
            let digest = sha256_hex(t18);
            active_gen_id_at(held.login.as_fd(), &digest)
                .unwrap()
                .unwrap()
        };
        let staged_tmp_path = {
            let held = lock(&login).unwrap();
            let dir_fd = openat(CWD, &b2, DIR, Mode::empty()).unwrap();
            let lfd = held.login.as_fd();
            let staging = open_staging_dir_at(lfd, true).unwrap().unwrap();
            let sfd = Some(staging.as_fd());
            let id = Some(target_id.as_str());
            let update = begin_binding_update(lfd, sfd, dir_fd.as_fd(), &login, t18, id).unwrap();
            let BindingUpdate::Commit { staged_auth, .. } = update else {
                panic!("expected binding commit");
            };
            login.join(STAGING_DIR).join(&staged_auth.tmp)
        };
        assert!(staged_tmp_path.is_file());
        fs::write(login.join(FILE), t21).unwrap();
        sync_refreshed(&login).unwrap();
        assert_eq!(fs::read(&b2_auth).unwrap(), t21);
        assert!(!staged_tmp_path.exists());
        assert!(!b2.join(BINDING_GEN).exists());
        assert!(!login.join(PENDING).exists());

        // 3a. Interrupt after committing `auth.json`, before committing Done stamp,
        // followed by an IN-PLACE CLI refresh to `t20`: retry sees the staged file was
        // published, preserves `t20`, and promotes `.hgl-auth-gen` to Done.
        let b1_auth = b1.join(FILE);
        fs::write(&b1_auth, t20).unwrap();
        fs::set_permissions(&b1_auth, fs::Permissions::from_mode(0o600)).unwrap();
        fs::set_permissions(&b1, fs::Permissions::from_mode(0o500)).unwrap();
        assert!(install(&login, t18).is_err());
        fs::set_permissions(&b1, fs::Permissions::from_mode(0o700)).unwrap();
        let target_id = {
            let held = lock(&login).unwrap();
            let digest = sha256_hex(t18);
            active_gen_id_at(held.login.as_fd(), &digest)
                .unwrap()
                .unwrap()
        };
        {
            let held = lock(&login).unwrap();
            let dir_fd = openat(CWD, &b1, DIR, Mode::empty()).unwrap();
            let lfd = held.login.as_fd();
            let staging = open_staging_dir_at(lfd, true).unwrap().unwrap();
            let sfd = Some(staging.as_fd());
            let id = Some(target_id.as_str());
            let update = begin_binding_update(lfd, sfd, dir_fd.as_fd(), &login, t18, id).unwrap();
            let BindingUpdate::Commit {
                mut staged_auth, ..
            } = update
            else {
                panic!("expected binding commit");
            };
            staged_auth.commit_to(dir_fd.as_fd(), FILE).unwrap();
            // Drop `staged_done` without committing (simulating exit before phase 3).
        }
        fs::write(&b1_auth, t20).unwrap();
        fs::set_permissions(&b1_auth, fs::Permissions::from_mode(0o600)).unwrap();
        retry_pending(&login).unwrap();
        assert_eq!(fs::read(&b1_auth).unwrap(), t20);
        assert!(!login.join(PENDING).exists());
        let dir_fd = openat(CWD, &b1, DIR, Mode::empty()).unwrap();
        assert_eq!(
            read_binding_gen_at(dir_fd.as_fd()).unwrap(),
            Some(BindingGen::Done { id: target_id })
        );

        // 3b. Interrupt after committing `auth.json`, before committing Done stamp,
        // followed by an ATOMIC RENAME CLI refresh to `t20_post` (new inode, new digest):
        // retry sees the staged file was published, preserves `t20_post`, and promotes
        // `.hgl-auth-gen` to Done.
        fs::write(&b2_auth, t20).unwrap();
        fs::set_permissions(&b2_auth, fs::Permissions::from_mode(0o600)).unwrap();
        fs::set_permissions(&b2, fs::Permissions::from_mode(0o500)).unwrap();
        assert!(install(&login, t18).is_err());
        fs::set_permissions(&b2, fs::Permissions::from_mode(0o700)).unwrap();
        let target_id = {
            let held = lock(&login).unwrap();
            let digest = sha256_hex(t18);
            active_gen_id_at(held.login.as_fd(), &digest)
                .unwrap()
                .unwrap()
        };
        let committed_ino = {
            let held = lock(&login).unwrap();
            let dir_fd = openat(CWD, &b2, DIR, Mode::empty()).unwrap();
            let lfd = held.login.as_fd();
            let staging = open_staging_dir_at(lfd, true).unwrap().unwrap();
            let sfd = Some(staging.as_fd());
            let id = Some(target_id.as_str());
            let update = begin_binding_update(lfd, sfd, dir_fd.as_fd(), &login, t18, id).unwrap();
            let BindingUpdate::Commit {
                mut staged_auth, ..
            } = update
            else {
                panic!("expected binding commit");
            };
            let ino = staged_auth.ino;
            staged_auth.commit_to(dir_fd.as_fd(), FILE).unwrap();
            ino
        };
        let cli_tmp = b2.join("cli-refresh.tmp");
        fs::write(&cli_tmp, t20_post).unwrap();
        fs::set_permissions(&cli_tmp, fs::Permissions::from_mode(0o600)).unwrap();
        fs::rename(&cli_tmp, &b2_auth).unwrap();
        let new_ino = fs::symlink_metadata(&b2_auth).unwrap().ino();
        assert_ne!(new_ino, committed_ino);
        retry_pending(&login).unwrap();
        assert_eq!(fs::read(&b2_auth).unwrap(), t20_post);
        assert!(!login.join(PENDING).exists());
        let dir_fd = openat(CWD, &b2, DIR, Mode::empty()).unwrap();
        assert_eq!(
            read_binding_gen_at(dir_fd.as_fd()).unwrap(),
            Some(BindingGen::Done { id: target_id })
        );

        // 4. Forgetting a binding after a pre-publication interruption immediately retires
        // its staged credential in `<login>/.auth.staging`, and a subsequent zero-failure
        // sweep also retires any unreferenced orphan left after staging before writing a stamp.
        fs::write(&b2_auth, t20).unwrap();
        fs::set_permissions(&b2_auth, fs::Permissions::from_mode(0o600)).unwrap();
        fs::set_permissions(&b2, fs::Permissions::from_mode(0o500)).unwrap();
        assert!(install(&login, t18).is_err());
        fs::set_permissions(&b2, fs::Permissions::from_mode(0o700)).unwrap();
        let target_id = {
            let held = lock(&login).unwrap();
            let digest = sha256_hex(t18);
            active_gen_id_at(held.login.as_fd(), &digest)
                .unwrap()
                .unwrap()
        };
        let staged_tmp_path = {
            let held = lock(&login).unwrap();
            let dir_fd = openat(CWD, &b2, DIR, Mode::empty()).unwrap();
            let lfd = held.login.as_fd();
            let staging = open_staging_dir_at(lfd, true).unwrap().unwrap();
            let sfd = Some(staging.as_fd());
            let id = Some(target_id.as_str());
            let update = begin_binding_update(lfd, sfd, dir_fd.as_fd(), &login, t18, id).unwrap();
            let BindingUpdate::Commit { staged_auth, .. } = update else {
                panic!("expected binding commit");
            };
            login.join(STAGING_DIR).join(&staged_auth.tmp)
        };
        assert!(staged_tmp_path.is_file());
        let b2_binding = Binding::from_value(&json!({
            "seat": { "kind": "worker", "role": "impl", "repo": "demo", "issue": 12 },
            "number": 2,
        }))
        .unwrap();
        let fixed_now = chrono::DateTime::parse_from_rfc3339("2026-12-23T00:00:00Z")
            .unwrap()
            .with_timezone(&chrono::Utc);
        assert!(super::super::session::forget(&login, &b2_binding, false, fixed_now).unwrap());
        assert!(!b2.exists());
        assert!(!staged_tmp_path.exists());
        retry_pending(&login).unwrap();
        assert!(!login.join(PENDING).exists());

        // An unreferenced staged file (simulating exit after staging before writing a stamp)
        // is retired on the next zero-failure sweep under `.auth.lock`.
        let orphan_path = {
            let held = lock(&login).unwrap();
            let staging = open_staging_dir_at(held.login.as_fd(), true)
                .unwrap()
                .unwrap();
            let mut staged = StagedFile::new(staging.as_fd(), t18).unwrap();
            staged.disarm();
            login.join(STAGING_DIR).join(&staged.tmp)
        };
        assert!(orphan_path.is_file());
        sync_refreshed(&login).unwrap();
        assert!(!orphan_path.exists());

        // 5. If `.auth.staging` is mode 000 during `forget` (with `b1` as the only remaining
        // binding), `forget` still removes `b1` and retains `.auth.pending`; `retry_pending`
        // keeps `.auth.pending` while cleanup fails, then removes the orphan and clears
        // `.auth.pending` once `.auth.staging` permissions are restored.
        fs::write(&b1_auth, t20).unwrap();
        fs::set_permissions(&b1_auth, fs::Permissions::from_mode(0o600)).unwrap();
        fs::set_permissions(&b1, fs::Permissions::from_mode(0o500)).unwrap();
        assert!(install(&login, t18).is_err());
        fs::set_permissions(&b1, fs::Permissions::from_mode(0o700)).unwrap();
        let target_id = {
            let held = lock(&login).unwrap();
            let digest = sha256_hex(t18);
            active_gen_id_at(held.login.as_fd(), &digest)
                .unwrap()
                .unwrap()
        };
        let staged_tmp_path = {
            let held = lock(&login).unwrap();
            let dir_fd = openat(CWD, &b1, DIR, Mode::empty()).unwrap();
            let lfd = held.login.as_fd();
            let staging = open_staging_dir_at(lfd, true).unwrap().unwrap();
            let sfd = Some(staging.as_fd());
            let id = Some(target_id.as_str());
            let update = begin_binding_update(lfd, sfd, dir_fd.as_fd(), &login, t18, id).unwrap();
            let BindingUpdate::Commit { staged_auth, .. } = update else {
                panic!("expected binding commit");
            };
            login.join(STAGING_DIR).join(&staged_auth.tmp)
        };
        let staging_dir = login.join(STAGING_DIR);
        fs::set_permissions(&staging_dir, fs::Permissions::from_mode(0o000)).unwrap();
        let b1_binding = Binding::from_value(&json!({
            "seat": { "kind": "worker", "role": "impl", "repo": "demo", "issue": 12 },
            "number": 1,
        }))
        .unwrap();
        assert!(super::super::session::forget(&login, &b1_binding, false, fixed_now).unwrap());
        assert!(!b1.exists());
        assert!(login.join(PENDING).is_file());
        assert!(retry_pending(&login).is_err());
        assert!(login.join(PENDING).is_file());
        fs::set_permissions(&staging_dir, fs::Permissions::from_mode(0o700)).unwrap();
        assert!(staged_tmp_path.is_file());
        retry_pending(&login).unwrap();
        assert!(!staged_tmp_path.exists());
        assert!(!login.join(PENDING).exists());
    }
}
