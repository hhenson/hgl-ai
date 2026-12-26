//! Read-only credential preflight: the `codex` part of v2's `ProbeCredentials`
//! (`crates/usage/src/auth.rs`) for a login's directory. Never start a CLI or request
//! access to a keyring to discover whether a login exists.
//!
//! A run is always under a login: only that directory's saved login counts, never a
//! credential in the adaptor's environment (v2 `ProbeCredentials::login`).

use std::fs::{File, OpenOptions};
use std::io::{self, Read as _, Write as _};
use std::os::fd::{AsFd as _, BorrowedFd, OwnedFd};
use std::os::unix::ffi::OsStrExt as _;
use std::os::unix::fs::{MetadataExt as _, OpenOptionsExt as _};
use std::path::Path;

use hgl_ai_kit::adaptor::stamp::sha256_hex;
use rustix::fs::{
    AtFlags, CWD, Dir, FileType, FlockOperation, Mode, OFlags, fchmod, flock, fstat, openat,
    readlinkat, renameat, statat, unlinkat,
};
use rustix::io::{Errno, retry_on_intr};
use serde_json::Value;

/// The CLI's saved login file inside a login or binding directory.
pub(crate) const FILE: &str = "auth.json";
/// Per-login lock serializing writes to `<login>/auth.json` and binding copies.
const LOCK: &str = ".auth.lock";
/// Marker recording the SHA-256 digest of a login renewal whose binding propagation
/// was incomplete and must be retried on the next `where`, `usage`, `forget`, or `login`.
const PENDING: &str = ".auth.pending";
const TMP_PREFIX: &str = ".auth.json.";
const DIR: OFlags = OFlags::RDONLY
    .union(OFlags::DIRECTORY)
    .union(OFlags::NOFOLLOW)
    .union(OFlags::CLOEXEC);

/// Whether the login's directory holds a saved Codex login.
pub fn present(dir: &Path) -> std::io::Result<bool> {
    let bytes = match read(&dir.join(FILE)) {
        Ok(bytes) => bytes,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(e) => return Err(e),
    };
    Ok(has_token(&bytes))
}

pub(crate) fn has_token(bytes: &[u8]) -> bool {
    let v: Value = serde_json::from_slice(bytes).unwrap_or(Value::Null);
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

fn install_with(login: &Path, bytes: &[u8], on_locked: impl FnOnce()) -> io::Result<()> {
    if bytes.len() as u64 > LIMIT {
        return Err(io::Error::other("file too long"));
    }
    let held = lock(login)?;
    on_locked();
    match statat(&held.login, FILE, AtFlags::SYMLINK_NOFOLLOW) {
        Ok(st) => match FileType::from_raw_mode(st.st_mode as _) {
            FileType::RegularFile => {}
            FileType::Symlink => return Err(io::Error::other("unexpected login link")),
            _ => return Err(io::Error::other("invalid login file")),
        },
        Err(Errno::NOENT) => {}
        Err(e) => return Err(e.into()),
    }
    let login_fd = held.login.as_fd();
    write_file_atomic_at(login_fd, FILE, bytes)?;
    match sync_bindings_locked(login_fd, login, bytes, false) {
        Ok(()) => {
            clear_pending_at(login_fd);
            Ok(())
        }
        Err(e) => {
            let digest = sha256_hex(bytes);
            if let Err(pe) = write_file_atomic_at(login_fd, PENDING, digest.as_bytes()) {
                tracing::warn!("recording pending binding update: {pe}");
            }
            Err(io::Error::other(format!(
                "saved login auth.json, but incomplete binding update: {e}"
            )))
        }
    }
}

/// Propagate a `<login>/auth.json` refreshed outside `login` (e.g., by `codex app-server`),
/// preserving any binding whose CLI already wrote a strictly newer `last_refresh`.
pub(crate) fn sync_refreshed(login: &Path) -> io::Result<()> {
    let held = lock(login)?;
    let login_fd = held.login.as_fd();
    let Some(bytes) = read_login_at(login_fd)? else {
        clear_pending_at(login_fd);
        return Ok(());
    };
    let pending = read_pending_at(login_fd)?;
    let force = pending
        .as_deref()
        .is_some_and(|d| d == sha256_hex(&bytes).as_bytes());
    sync_bindings_locked(login_fd, login, &bytes, !force)?;
    if pending.is_some() {
        clear_pending_at(login_fd);
    }
    Ok(())
}

/// Retry binding credential propagation if a prior `install` left `<login>/.auth.pending`.
/// No-op when no retry is pending.
pub(crate) fn retry_pending(login: &Path) -> io::Result<()> {
    let held = lock(login)?;
    let login_fd = held.login.as_fd();
    let Some(pending) = read_pending_at(login_fd)? else {
        return Ok(());
    };
    let Some(bytes) = read_login_at(login_fd)? else {
        clear_pending_at(login_fd);
        return Ok(());
    };
    let preserve = pending.as_slice() != sha256_hex(&bytes).as_bytes();
    sync_bindings_locked(login_fd, login, &bytes, preserve)?;
    clear_pending_at(login_fd);
    Ok(())
}

/// Read-only inspection of `<login>/.auth.pending` for `health`.
pub fn pending_at(login: BorrowedFd<'_>) -> io::Result<bool> {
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
    let state = binding_auth_state(dir_fd.as_fd(), login)?;
    let Some(bytes) = read_login_at(held.login.as_fd())? else {
        if state != BindingAuth::Missing {
            match unlinkat(&dir_fd, FILE, AtFlags::empty()) {
                Ok(()) | Err(Errno::NOENT) => {}
                Err(e) => return Err(e.into()),
            }
        }
        return Ok(());
    };
    let force_pending = read_pending_at(held.login.as_fd())?
        .as_deref()
        .is_some_and(|d| d == sha256_hex(&bytes).as_bytes());
    if state == BindingAuth::Regular
        && let Some(existing) = read_private_copy(dir_fd.as_fd())
        && (existing == bytes || (!force_pending && binding_is_newer(&existing, &bytes)))
    {
        return Ok(());
    }
    write_file_atomic_at(dir_fd.as_fd(), FILE, &bytes)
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

fn read_pending_at(login: BorrowedFd<'_>) -> io::Result<Option<Vec<u8>>> {
    let flags = OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC;
    let file = match openat(login, PENDING, flags, Mode::empty()) {
        Ok(fd) => File::from(fd),
        Err(Errno::NOENT) => return Ok(None),
        Err(Errno::LOOP) => return Err(io::Error::other("invalid pending marker")),
        Err(e) => return Err(e.into()),
    };
    let meta = file.metadata()?;
    if !meta.is_file() || meta.len() > 256 {
        return Err(io::Error::other("invalid pending marker"));
    }
    let mut bytes = Vec::new();
    file.take(257).read_to_end(&mut bytes)?;
    if bytes.len() > 256 {
        return Err(io::Error::other("invalid pending marker"));
    }
    Ok(Some(bytes.trim_ascii().to_vec()))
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
/// later `last_refresh` timestamp than `login`.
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
    matches!((stamp(&b), stamp(&l)), (Some(bt), Some(lt)) if bt > lt)
}

fn write_file_atomic_at(dir: BorrowedFd<'_>, target: &str, bytes: &[u8]) -> io::Result<()> {
    let tmp = format!("{TMP_PREFIX}{}", uuid::Uuid::new_v4());
    let flags = OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC;
    let fd = openat(dir, tmp.as_str(), flags, Mode::RUSR | Mode::WUSR)?;
    let mut file = File::from(fd);
    let saved = (|| -> io::Result<()> {
        fchmod(&file, Mode::RUSR | Mode::WUSR)?;
        file.write_all(bytes)?;
        file.sync_all()?;
        drop(file);
        renameat(dir, tmp.as_str(), dir, target)?;
        Ok(())
    })();
    if saved.is_err() {
        let _ = unlinkat(dir, tmp.as_str(), AtFlags::empty());
    }
    saved
}

/// Whether `name` has the shape of a binding directory key (`Binding::key` in `kit`):
/// `control.<name>.<n>` or `{worker,topic}.<role_or_name>.<repo>.<issue>.<n>[~<hex>]`.
/// Dated rollout directories (`2026`) and dot-directories (`.forgotten`, `.ended`, `.ending`)
/// are excluded so credentials are never written outside a real binding.
fn is_binding_key(name: &str) -> bool {
    let pos_u64 = |s: &str| {
        !s.is_empty()
            && !s.starts_with('0')
            && s.bytes().all(|b| b.is_ascii_digit())
            && s.parse::<u64>().is_ok_and(|n| n >= 1)
    };
    let name_ok = |s: &str| {
        let mut chars = s.chars();
        chars
            .next()
            .is_some_and(|c| c.is_ascii_lowercase() || c.is_ascii_digit())
            && s.len() <= 32
            && chars.all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_' || c == '-')
    };
    let role_ok = |s: &str| {
        matches!(s, "impl" | "review" | "debug" | "test" | "pin")
            || s.strip_prefix("review-").is_some_and(|stage| {
                let mut chars = stage.chars();
                chars.next().is_some_and(|c| c.is_ascii_lowercase())
                    && stage.len() <= 31
                    && chars.all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
            })
    };
    let repo_ok = |s: &str| {
        let word = |c: char| c.is_ascii_alphanumeric() || c == '_' || c == '-';
        let mut chars = s.chars();
        chars.next().is_some_and(word) && s.len() <= 100 && chars.all(|c| word(c) || c == '.')
    };

    if let Some(rest) = name.strip_prefix("control.") {
        let Some((seat, number)) = rest.split_once('.') else {
            return false;
        };
        return name_ok(seat) && pos_u64(number);
    }
    let (base, has_case_suffix) = match name.split_once('~') {
        Some((base, hex)) => {
            if hex.is_empty()
                || hex.starts_with('0')
                || !hex
                    .bytes()
                    .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
                || u128::from_str_radix(hex, 16)
                    .ok()
                    .is_none_or(|mask| mask == 0)
            {
                return false;
            }
            (base, true)
        }
        None => (name, false),
    };
    let (is_worker, rest) = if let Some(r) = base.strip_prefix("worker.") {
        (true, r)
    } else if let Some(r) = base.strip_prefix("topic.") {
        (false, r)
    } else {
        return false;
    };
    let Some((first, tail)) = rest.split_once('.') else {
        return false;
    };
    if is_worker {
        if !role_ok(first) {
            return false;
        }
    } else if !name_ok(first) {
        return false;
    }
    let Some((before_num, number)) = tail.rsplit_once('.') else {
        return false;
    };
    let Some((repo, issue)) = before_num.rsplit_once('.') else {
        return false;
    };
    if has_case_suffix && repo.bytes().any(|b| b.is_ascii_uppercase()) {
        return false;
    }
    repo_ok(repo) && pos_u64(issue) && pos_u64(number)
}

fn sync_bindings_locked(
    login_fd: BorrowedFd<'_>,
    login: &Path,
    bytes: &[u8],
    preserve_newer: bool,
) -> io::Result<()> {
    let sessions = match openat(login_fd, "sessions", DIR, Mode::empty()) {
        Ok(fd) => fd,
        Err(Errno::NOENT) => return Ok(()),
        Err(e) => return Err(io::Error::other(format!("opening sessions: {e}"))),
    };
    let mut names = Vec::new();
    let mut failures = 0usize;
    let mut first_error: Option<String> = None;
    let mut record = |why: String| {
        tracing::warn!("{why}");
        failures += 1;
        if first_error.is_none() {
            first_error = Some(why);
        }
    };
    match Dir::read_from(&sessions) {
        Ok(entries) => {
            for entry in entries {
                match entry {
                    Ok(entry) => {
                        let name = entry.file_name();
                        if name.to_str().is_ok_and(is_binding_key) {
                            names.push(name.to_owned());
                        }
                    }
                    Err(e) => record(format!("reading sessions directory: {e}")),
                }
            }
        }
        Err(e) => return Err(io::Error::other(format!("reading sessions: {e}"))),
    }
    for name in names {
        let dir = match openat(&sessions, name.as_c_str(), DIR, Mode::empty()) {
            Ok(fd) => fd,
            Err(Errno::NOENT | Errno::NOTDIR) => continue,
            Err(Errno::LOOP) => {
                record("unexpected symlink in sessions directory".into());
                continue;
            }
            Err(e) => {
                record(format!("opening binding for credential update: {e}"));
                continue;
            }
        };
        if let Err(e) = update_binding_at(dir.as_fd(), login, bytes, preserve_newer) {
            record(format!("updating binding credentials: {e}"));
        }
    }
    if let Some(first) = first_error {
        Err(io::Error::other(format!(
            "{failures} binding update(s) failed (first: {first})"
        )))
    } else {
        Ok(())
    }
}

fn update_binding_at(
    dir: BorrowedFd<'_>,
    login: &Path,
    bytes: &[u8],
    preserve_newer: bool,
) -> io::Result<()> {
    let state = binding_auth_state(dir, login)?;
    if state == BindingAuth::Regular
        && let Some(existing) = read_private_copy(dir)
        && (existing == bytes || (preserve_newer && binding_is_newer(&existing, bytes)))
    {
        return Ok(());
    }
    write_file_atomic_at(dir, FILE, bytes)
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
    let mut opts = OpenOptions::new();
    opts.read(true);
    opts.custom_flags(libc::O_NONBLOCK | libc::O_NOFOLLOW);
    let file = opts.open(path)?;
    let meta = file.metadata()?;
    if !meta.is_file() || meta.len() > LIMIT {
        return Err(std::io::Error::other("expected a small regular file"));
    }
    let mut bytes = Vec::new();
    file.take(LIMIT + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > LIMIT {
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
        assert!(!present(d.path()).unwrap());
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
        let forgotten = sessions.join(".forgotten");
        let outside = d.path().join("outside");
        for dir in [&b1, &b2, &b3, &b4, &dated, &forgotten, &outside] {
            fs::create_dir_all(dir).unwrap();
        }
        let old = br#"{"tokens":{"access_token":"old"}}"#;
        let new = br#"{"tokens":{"access_token":"new"}}"#;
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
        assert!(!forgotten.join(FILE).exists());

        // Fix the broken bindings and retry pending propagation.
        fs::remove_file(b3.join(FILE)).unwrap();
        if non_root {
            assert_eq!(fs::read(b4.join(FILE)).unwrap(), old);
            fs::set_permissions(&b4, fs::Permissions::from_mode(0o700)).unwrap();
        }
        retry_pending(&login).unwrap();
        assert!(!login.join(PENDING).exists());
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

        let (entered_tx, entered_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        let (second_tx, second_rx) = mpsc::channel();

        let login = login.as_path();
        std::thread::scope(|s| {
            let t1 = s.spawn(move || {
                install_with(login, first, || {
                    entered_tx.send(()).unwrap();
                    release_rx.recv().unwrap();
                })
                .unwrap();
            });
            // Wait until `t1` has acquired `.auth.lock` inside `install_with`.
            entered_rx.recv().unwrap();
            assert_eq!(
                try_lock(login).err().map(|e| e.kind()),
                Some(io::ErrorKind::WouldBlock)
            );
            let t2 = s.spawn(move || {
                install_with(login, second, || {
                    second_tx.send(()).unwrap();
                })
                .unwrap();
            });
            // While `t1` holds `.auth.lock`, `t2` cannot enter its locked section.
            assert!(second_rx.try_recv().is_err());
            release_tx.send(()).unwrap();
            second_rx.recv().unwrap();
            t1.join().unwrap();
            t2.join().unwrap();
        });
        assert_eq!(fs::read(login.join(FILE)).unwrap(), second);
        assert_eq!(fs::read(binding.join(FILE)).unwrap(), second);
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

        // Signing out removes the stale binding copy on the next sync.
        fs::remove_file(login.join(FILE)).unwrap();
        sync_binding(&login, &binding).unwrap();
        assert!(!binding.join(FILE).exists());
    }
}
