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

/// Acquire the per-login auth lock without following symlinks.
pub(crate) fn lock(login: &Path) -> io::Result<Lock> {
    let login_fd = openat(CWD, login, DIR, Mode::empty())?;
    let flags =
        OFlags::WRONLY | OFlags::CREATE | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC;
    let lock_fd = openat(&login_fd, LOCK, flags, Mode::RUSR | Mode::WUSR)?;
    if FileType::from_raw_mode(fstat(&lock_fd)?.st_mode as _) != FileType::RegularFile {
        return Err(io::Error::other("invalid login lock"));
    }
    fchmod(&lock_fd, Mode::RUSR | Mode::WUSR)?;
    retry_on_intr(|| flock(&lock_fd, FlockOperation::LockExclusive))?;
    Ok(Lock {
        login: login_fd,
        _file: File::from(lock_fd),
    })
}

/// Atomically install `<login>/auth.json` (mode 0600) and refresh every existing binding's
/// private copy under the per-login lock.
pub(crate) fn install(login: &Path, bytes: &[u8]) -> io::Result<()> {
    if bytes.len() as u64 > LIMIT {
        return Err(io::Error::other("file too long"));
    }
    let held = lock(login)?;
    match statat(&held.login, FILE, AtFlags::SYMLINK_NOFOLLOW) {
        Ok(st) => match FileType::from_raw_mode(st.st_mode as _) {
            FileType::RegularFile => {}
            FileType::Symlink => return Err(io::Error::other("unexpected login link")),
            _ => return Err(io::Error::other("invalid login file")),
        },
        Err(Errno::NOENT) => {}
        Err(e) => return Err(e.into()),
    }
    write_atomic_at(held.login.as_fd(), bytes)?;
    sync_bindings_locked(held.login.as_fd(), login, bytes);
    Ok(())
}

/// Refresh every existing binding's private copy from `<login>/auth.json` under the
/// per-login lock.
pub(crate) fn sync_all(login: &Path) -> io::Result<()> {
    let held = lock(login)?;
    let Some(bytes) = read_login_at(held.login.as_fd())? else {
        return Ok(());
    };
    sync_bindings_locked(held.login.as_fd(), login, &bytes);
    Ok(())
}

/// Ensure binding directory `dir` holds a private copy of `<login>/auth.json` (never a
/// symlink). Inside a sandbox where `<login>` cannot be locked (`PermissionDenied`), an
/// existing regular copy in `dir` is accepted as-is.
pub(crate) fn sync_binding(login: &Path, dir: &Path) -> io::Result<()> {
    let dir_fd = openat(CWD, dir, DIR, Mode::empty())?;
    // Check before touching `<login>` so a redirected symlink is refused even inside a sandbox.
    let initial = binding_auth_state(dir_fd.as_fd(), login)?;
    let held = match lock(login) {
        Ok(held) => held,
        Err(e) if e.kind() == io::ErrorKind::PermissionDenied => {
            if initial == BindingAuth::Regular {
                return Ok(());
            }
            return Err(e);
        }
        Err(e) => return Err(e),
    };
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
    if state == BindingAuth::Regular && matches_private_copy(dir_fd.as_fd(), &bytes) {
        return Ok(());
    }
    write_atomic_at(dir_fd.as_fd(), &bytes)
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

fn matches_private_copy(dir: BorrowedFd<'_>, bytes: &[u8]) -> bool {
    let flags = OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC;
    let Ok(fd) = openat(dir, FILE, flags, Mode::empty()) else {
        return false;
    };
    let file = File::from(fd);
    let Ok(meta) = file.metadata() else {
        return false;
    };
    // SAFETY: geteuid has no preconditions.
    let uid = unsafe { libc::geteuid() };
    if !meta.is_file()
        || meta.nlink() != 1
        || meta.uid() != uid
        || (meta.mode() & 0o7777) != 0o600
        || meta.len() != bytes.len() as u64
    {
        return false;
    }
    let mut existing = Vec::with_capacity(bytes.len());
    file.take(LIMIT + 1).read_to_end(&mut existing).is_ok() && existing == bytes
}

fn write_atomic_at(dir: BorrowedFd<'_>, bytes: &[u8]) -> io::Result<()> {
    let tmp = format!("{TMP_PREFIX}{}", uuid::Uuid::new_v4());
    let flags = OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC;
    let fd = openat(dir, tmp.as_str(), flags, Mode::RUSR | Mode::WUSR)?;
    let mut file = File::from(fd);
    let saved = (|| -> io::Result<()> {
        fchmod(&file, Mode::RUSR | Mode::WUSR)?;
        file.write_all(bytes)?;
        file.sync_all()?;
        drop(file);
        renameat(dir, tmp.as_str(), dir, FILE)?;
        Ok(())
    })();
    if saved.is_err() {
        let _ = unlinkat(dir, tmp.as_str(), AtFlags::empty());
    }
    saved
}

fn sync_bindings_locked(login_fd: BorrowedFd<'_>, login: &Path, bytes: &[u8]) {
    let sessions = match openat(login_fd, "sessions", DIR, Mode::empty()) {
        Ok(fd) => fd,
        Err(Errno::NOENT) => return,
        Err(e) => {
            tracing::warn!("updating binding credentials: {e}");
            return;
        }
    };
    let mut names = Vec::new();
    match Dir::read_from(&sessions) {
        Ok(entries) => {
            for entry in entries.flatten() {
                let name = entry.file_name();
                if !name.to_bytes().starts_with(b".") {
                    names.push(name.to_owned());
                }
            }
        }
        Err(e) => {
            tracing::warn!("reading bindings for credential update: {e}");
            return;
        }
    }
    for name in names {
        let dir = match openat(&sessions, name.as_c_str(), DIR, Mode::empty()) {
            Ok(fd) => fd,
            Err(Errno::NOENT | Errno::NOTDIR | Errno::LOOP) => continue,
            Err(e) => {
                tracing::warn!("opening binding for credential update: {e}");
                continue;
            }
        };
        if let Err(e) = update_binding_at(dir.as_fd(), login, bytes) {
            tracing::warn!("updating binding credentials: {e}");
        }
    }
}

fn update_binding_at(dir: BorrowedFd<'_>, login: &Path, bytes: &[u8]) -> io::Result<()> {
    let state = binding_auth_state(dir, login)?;
    if state == BindingAuth::Regular && matches_private_copy(dir, bytes) {
        return Ok(());
    }
    write_atomic_at(dir, bytes)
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
    fn install_writes_private_auth_and_updates_existing_bindings_safely() {
        let d = tempfile::tempdir().unwrap();
        let login = d.path().join("login");
        let sessions = login.join("sessions");
        let b1 = sessions.join("worker.impl.demo.12.1");
        let b2 = sessions.join("worker.impl.demo.12.2");
        let b3 = sessions.join("worker.impl.demo.12.3");
        let b4 = sessions.join("worker.impl.demo.12.4");
        let forgotten = sessions.join(".forgotten");
        let outside = d.path().join("outside");
        for dir in [&b1, &b2, &b3, &b4, &forgotten, &outside] {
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
        fs::create_dir(b4.join(FILE)).unwrap();

        install(&login, new).unwrap();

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
        assert!(b4.join(FILE).is_dir());
        assert!(!forgotten.join(FILE).exists());

        // Symlinked `<login>/auth.json` is refused by install.
        fs::remove_file(login.join(FILE)).unwrap();
        symlink(&victim, login.join(FILE)).unwrap();
        assert!(install(&login, new).is_err());
        assert_eq!(fs::read_to_string(&victim).unwrap(), "untouched");
    }

    #[test]
    fn install_serializes_with_the_per_login_lock() {
        let d = tempfile::tempdir().unwrap();
        let login = d.path().join("login");
        let binding = login.join("sessions/worker.impl.demo.12.1");
        fs::create_dir_all(&binding).unwrap();
        let first = br#"{"tokens":{"access_token":"first"}}"#;
        let second = br#"{"tokens":{"access_token":"second"}}"#;
        install(&login, first).unwrap();

        let held = lock(&login).unwrap();
        let ready = std::sync::Barrier::new(2);
        std::thread::scope(|s| {
            let waiter = s.spawn(|| {
                ready.wait();
                install(&login, second).unwrap();
            });
            ready.wait();
            assert_eq!(fs::read(login.join(FILE)).unwrap(), first);
            assert_eq!(fs::read(binding.join(FILE)).unwrap(), first);
            drop(held);
            waiter.join().unwrap();
        });
        assert_eq!(fs::read(login.join(FILE)).unwrap(), second);
        assert_eq!(fs::read(binding.join(FILE)).unwrap(), second);
    }

    #[test]
    fn sync_binding_handles_sandbox_denial_and_signed_out_logins() {
        let d = tempfile::tempdir().unwrap();
        let login = d.path().join("login");
        let binding = login.join("sessions/worker.impl.demo.12.1");
        fs::create_dir_all(&binding).unwrap();
        let bytes = br#"{"tokens":{"access_token":"fixture"}}"#;
        install(&login, bytes).unwrap();
        assert_eq!(fs::read(binding.join(FILE)).unwrap(), bytes);

        // SAFETY: geteuid has no preconditions.
        if unsafe { libc::geteuid() } != 0 {
            let lock_path = login.join(LOCK);
            let mode = |m| fs::set_permissions(&lock_path, fs::Permissions::from_mode(m)).unwrap();
            mode(0o000);
            assert!(sync_binding(&login, &binding).is_ok());

            // Missing copy cannot succeed when the login is denied.
            fs::remove_file(binding.join(FILE)).unwrap();
            assert!(sync_binding(&login, &binding).is_err());

            // Redirected symlink is refused even when the login is denied.
            symlink(d.path().join("other"), binding.join(FILE)).unwrap();
            assert!(sync_binding(&login, &binding).is_err());
            fs::remove_file(binding.join(FILE)).unwrap();
            mode(0o600);
        }

        // Restoring sync repopulates, and signing out removes the stale copy.
        sync_binding(&login, &binding).unwrap();
        assert_eq!(fs::read(binding.join(FILE)).unwrap(), bytes);
        fs::remove_file(login.join(FILE)).unwrap();
        sync_binding(&login, &binding).unwrap();
        assert!(!binding.join(FILE).exists());
    }
}
