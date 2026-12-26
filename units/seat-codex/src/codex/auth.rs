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

use hgl_ai_kit::adaptor::binding::Binding;
use hgl_ai_kit::adaptor::stamp::sha256_hex;
use rustix::fs::{
    AtFlags, CWD, Dir, FileType, FlockOperation, Mode, OFlags, fchmod, flock, fstat, openat,
    readlinkat, renameat, statat, unlinkat,
};
use rustix::io::{Errno, retry_on_intr};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

/// The CLI's saved login file inside a login or binding directory.
pub(crate) const FILE: &str = "auth.json";
/// Per-login lock serializing writes to `<login>/auth.json` and binding copies.
const LOCK: &str = ".auth.lock";
/// Marker recording unfinished binding credential propagation (SHA-256 digest and
/// unfinished binding keys only — never credential bytes) for retry on the next
/// `where`, `usage`, or `forget`.
const PENDING: &str = ".auth.pending";
const MAX_PENDING: u64 = 256 * 1024;
const TMP_PREFIX: &str = ".auth.json.";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct Pending {
    digest: String,
    scan_all: bool,
    bindings: Vec<String>,
    #[serde(default)]
    forced: Vec<String>,
    #[serde(default)]
    forced_all: bool,
}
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
    let report = sync_bindings(login_fd, login, bytes, None, false, &[]);
    if report.failures == 0 {
        clear_pending_at(login_fd);
        Ok(())
    } else {
        let summary = report.summary();
        let pending = Pending {
            digest: sha256_hex(bytes),
            scan_all: report.scan_failed,
            bindings: Vec::new(),
            forced: report.failed_bindings,
            forced_all: report.scan_failed && !report.succeeded_any,
        };
        write_pending_at(login_fd, &pending);
        Err(io::Error::other(format!(
            "saved login auth.json, but incomplete binding update: {summary}"
        )))
    }
}

/// Propagate a `<login>/auth.json` refreshed outside `login` (e.g., by `codex app-server`),
/// preserving any binding whose CLI already wrote a strictly newer `last_refresh`.
/// Any prior per-binding `forced` state applies only when `<login>/auth.json` still has
/// the same digest, and unfinished updates remain recorded in `<login>/.auth.pending`.
pub(crate) fn sync_refreshed(login: &Path) -> io::Result<()> {
    let held = lock(login)?;
    let login_fd = held.login.as_fd();
    let Some(bytes) = read_login_at(login_fd)? else {
        clear_pending_at(login_fd);
        return Ok(());
    };
    if !has_token(&bytes) {
        return Ok(());
    }
    let digest = sha256_hex(&bytes);
    let existing = read_pending_at(login_fd)?;
    let same_digest = existing.as_ref().is_some_and(|p| p.digest == digest);
    let forced_all = same_digest && existing.as_ref().is_some_and(|p| p.forced_all);
    let forced_bindings: Vec<String> = if same_digest {
        existing.map(|p| p.forced).unwrap_or_default()
    } else {
        Vec::new()
    };
    let report = sync_bindings(login_fd, login, &bytes, None, !forced_all, &forced_bindings);
    if report.failures == 0 {
        clear_pending_at(login_fd);
        Ok(())
    } else {
        let summary = report.summary();
        let (bindings, forced) =
            split_failed(&report.failed_bindings, forced_all, &forced_bindings);
        let pending = Pending {
            digest,
            scan_all: report.scan_failed,
            bindings,
            forced,
            forced_all: forced_all && report.scan_failed && !report.succeeded_any,
        };
        write_pending_at(login_fd, &pending);
        Err(io::Error::other(summary))
    }
}

/// Retry unfinished binding credential propagation recorded in `<login>/.auth.pending`.
/// Targets only bindings that failed (unless scanning `sessions/` itself failed) and
/// preserves the original target list if opening `sessions/` fails during a targeted retry.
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
    if !has_token(&bytes) {
        return Ok(());
    }
    let digest = sha256_hex(&bytes);
    let same_digest = pending.digest == digest;
    let forced_all = same_digest && pending.forced_all;
    let forced_targets: Vec<String> = if same_digest {
        pending.forced.clone()
    } else {
        Vec::new()
    };
    let mut targets = Vec::new();
    let only = if pending.scan_all {
        None
    } else {
        targets.extend(pending.bindings.iter().cloned());
        targets.extend(pending.forced.iter().cloned());
        targets.sort();
        targets.dedup();
        Some(targets.as_slice())
    };
    let report = sync_bindings(login_fd, login, &bytes, only, !forced_all, &forced_targets);
    if report.failures == 0 {
        clear_pending_at(login_fd);
        Ok(())
    } else {
        let summary = report.summary();
        let updated = if !pending.scan_all && report.sessions_open_failed {
            // Preserve the original targeted list instead of escalating to `scan_all`/`forced_all`.
            if same_digest {
                pending
            } else {
                Pending {
                    digest,
                    scan_all: false,
                    bindings: targets,
                    forced: Vec::new(),
                    forced_all: false,
                }
            }
        } else {
            let (bindings, forced) =
                split_failed(&report.failed_bindings, forced_all, &forced_targets);
            Pending {
                digest,
                scan_all: report.scan_failed,
                bindings,
                forced,
                forced_all: forced_all && report.scan_failed && !report.succeeded_any,
            }
        };
        write_pending_at(login_fd, &updated);
        Err(io::Error::other(summary))
    }
}

fn split_failed(
    failed: &[String],
    forced_all: bool,
    forced_targets: &[String],
) -> (Vec<String>, Vec<String>) {
    if forced_all {
        return (Vec::new(), failed.to_vec());
    }
    let mut bindings = Vec::new();
    let mut forced = Vec::new();
    for key in failed {
        if forced_targets.iter().any(|f| f == key) {
            forced.push(key.clone());
        } else {
            bindings.push(key.clone());
        }
    }
    (bindings, forced)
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
    let login_fd = held.login.as_fd();
    let state = binding_auth_state(dir_fd.as_fd(), login)?;
    let Some(bytes) = read_login_at(login_fd)? else {
        if state != BindingAuth::Missing {
            match unlinkat(&dir_fd, FILE, AtFlags::empty()) {
                Ok(()) | Err(Errno::NOENT) => {}
                Err(e) => return Err(e.into()),
            }
        }
        return Ok(());
    };
    let key = dir.file_name().and_then(|n| n.to_str());
    let pending = read_pending_at(login_fd)?;
    let digest = sha256_hex(&bytes);
    let force_this = pending.as_ref().is_some_and(|p| {
        p.digest == digest
            && (p.forced_all || key.is_some_and(|k| p.forced.iter().any(|b| b == k)))
    });
    let unchanged = state == BindingAuth::Regular
        && read_private_copy(dir_fd.as_fd())
            .is_some_and(|ex| ex == bytes || (!force_this && binding_is_newer(&ex, &bytes)));
    if !unchanged {
        write_file_atomic_at(dir_fd.as_fd(), FILE, &bytes)?;
    }
    if let (Some(mut p), Some(k)) = (pending, key) {
        let had = p.bindings.iter().any(|b| b == k) || p.forced.iter().any(|b| b == k);
        if had {
            p.bindings.retain(|b| b != k);
            p.forced.retain(|b| b != k);
            if !p.scan_all && !p.forced_all && p.bindings.is_empty() && p.forced.is_empty() {
                clear_pending_at(login_fd);
            } else {
                write_pending_at(login_fd, &p);
            }
        }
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

fn read_pending_at(login: BorrowedFd<'_>) -> io::Result<Option<Pending>> {
    let flags = OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC;
    let file = match openat(login, PENDING, flags, Mode::empty()) {
        Ok(fd) => File::from(fd),
        Err(Errno::NOENT) => return Ok(None),
        Err(Errno::LOOP) => return Err(io::Error::other("invalid pending marker")),
        Err(e) => return Err(e.into()),
    };
    let meta = file.metadata()?;
    if !meta.is_file() || meta.len() > MAX_PENDING {
        return Err(io::Error::other("invalid pending marker"));
    }
    let mut bytes = Vec::new();
    file.take(MAX_PENDING + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > MAX_PENDING {
        return Err(io::Error::other("invalid pending marker"));
    }
    Ok(Some(serde_json::from_slice(&bytes).unwrap_or(Pending {
        digest: String::new(),
        scan_all: true,
        bindings: Vec::new(),
        forced: Vec::new(),
        forced_all: false,
    })))
}

/// Encode `pending` so the serialized marker is always at most `MAX_PENDING` bytes.
/// If per-binding lists exceed the bound, fall back to a non-forced rescan (`scan_all = true`)
/// while retaining the longest prefix of `forced` that fits (never escalating to `forced_all`).
fn encode_pending(pending: &Pending) -> io::Result<Vec<u8>> {
    let bytes = serde_json::to_vec(pending).map_err(io::Error::other)?;
    if bytes.len() as u64 <= MAX_PENDING {
        return Ok(bytes);
    }
    let mut compact = Pending {
        digest: pending.digest.clone(),
        scan_all: true,
        bindings: Vec::new(),
        forced: pending.forced.clone(),
        forced_all: pending.forced_all,
    };
    let bytes = serde_json::to_vec(&compact).map_err(io::Error::other)?;
    if bytes.len() as u64 <= MAX_PENDING {
        return Ok(bytes);
    }
    let mut lo = 0usize;
    let mut hi = pending.forced.len();
    while lo < hi {
        let mid = (lo + hi).div_ceil(2);
        compact.forced = pending.forced[..mid].to_vec();
        let len = serde_json::to_vec(&compact)
            .map_err(io::Error::other)?
            .len() as u64;
        if len <= MAX_PENDING {
            lo = mid;
        } else {
            hi = mid - 1;
        }
    }
    compact.forced = pending.forced[..lo].to_vec();
    serde_json::to_vec(&compact).map_err(io::Error::other)
}

fn write_pending_at(login: BorrowedFd<'_>, pending: &Pending) {
    match encode_pending(pending) {
        Ok(bytes) => {
            if let Err(e) = write_file_atomic_at(login, PENDING, &bytes) {
                tracing::warn!("recording pending binding update: {e}");
            }
        }
        Err(e) => tracing::warn!("encoding pending binding update: {e}"),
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

/// Whether `name` is an exact binding directory key emitted by `Binding::key` in `kit`:
/// `control.<name>.<n>` or `{worker,topic}.<role_or_name>.<repo>.<issue>.<n>[~<hex>]`.
/// Validates the exact encoded key by reconstructing the `Binding` and checking
/// `binding.key() == name`, excluding dated rollout directories (`2026`), dot-directories,
/// unencoded uppercase repo names, and out-of-range case masks.
fn is_binding_key(name: &str) -> bool {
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
    sessions_open_failed: bool,
    scan_failed: bool,
    succeeded_any: bool,
    failed_bindings: Vec<String>,
    failures: usize,
    first_error: Option<String>,
}

impl SyncReport {
    fn record(&mut self, binding: Option<&str>, why: String) {
        tracing::warn!("{why}");
        self.failures += 1;
        if self.first_error.is_none() {
            self.first_error = Some(why);
        }
        if let Some(name) = binding
            && !self.failed_bindings.iter().any(|b| b == name)
        {
            self.failed_bindings.push(name.to_owned());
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
    bytes: &[u8],
    only_bindings: Option<&[String]>,
    preserve_newer: bool,
    forced_bindings: &[String],
) -> SyncReport {
    let mut report = SyncReport::default();
    let sessions = match openat(login_fd, "sessions", DIR, Mode::empty()) {
        Ok(fd) => fd,
        Err(Errno::NOENT) => return report,
        Err(e) => {
            report.sessions_open_failed = true;
            report.scan_failed = true;
            report.record(None, format!("opening sessions: {e}"));
            return report;
        }
    };
    let names: Vec<String> = match only_bindings {
        Some(list) => list.iter().filter(|n| is_binding_key(n)).cloned().collect(),
        None => {
            let mut found = Vec::new();
            match Dir::read_from(&sessions) {
                Ok(entries) => {
                    for entry in entries {
                        match entry {
                            Ok(entry) => {
                                if let Ok(name) = entry.file_name().to_str()
                                    && is_binding_key(name)
                                {
                                    found.push(name.to_owned());
                                }
                            }
                            Err(e) => {
                                report.scan_failed = true;
                                report.record(None, format!("reading sessions dir: {e}"));
                            }
                        }
                    }
                }
                Err(e) => {
                    report.scan_failed = true;
                    report.record(None, format!("reading sessions: {e}"));
                    return report;
                }
            }
            found.sort();
            found
        }
    };
    for name in names {
        let dir = match openat(&sessions, name.as_str(), DIR, Mode::empty()) {
            Ok(fd) => fd,
            Err(Errno::NOENT | Errno::NOTDIR) => continue,
            Err(Errno::LOOP) => {
                report.record(
                    Some(&name),
                    "unexpected symlink in sessions directory".into(),
                );
                continue;
            }
            Err(e) => {
                report.record(
                    Some(&name),
                    format!("opening binding for credential update: {e}"),
                );
                continue;
            }
        };
        let preserve = preserve_newer && !forced_bindings.iter().any(|b| b == &name);
        match update_binding_at(dir.as_fd(), login, bytes, preserve) {
            Ok(()) => report.succeeded_any = true,
            Err(e) => report.record(Some(&name), format!("updating binding credentials: {e}")),
        }
    }
    report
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

    #[test]
    fn pending_marker_is_bounded_and_recoverable_for_many_failed_bindings() {
        let keys: Vec<String> = (1..=2_500)
            .map(|i| {
                let pad = "a".repeat(90);
                format!("worker.impl.{pad}-{i:05}.12.1")
            })
            .collect();
        let pending = Pending {
            digest: "deadbeef".into(),
            scan_all: false,
            bindings: keys.clone(),
            forced: keys,
            forced_all: false,
        };
        let raw = serde_json::to_vec(&pending).unwrap();
        assert!(raw.len() as u64 > MAX_PENDING);

        let encoded = encode_pending(&pending).unwrap();
        assert!(encoded.len() as u64 <= MAX_PENDING);
        let decoded: Pending = serde_json::from_slice(&encoded).unwrap();
        assert!(decoded.scan_all);
        assert!(!decoded.forced_all);
        assert!(decoded.bindings.is_empty());
        assert!(!decoded.forced.is_empty());
        assert!(decoded.forced.len() < pending.forced.len());
    }

    #[test]
    fn sync_refreshed_respects_digest_and_preserves_per_binding_force() {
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

        // Device install (`t18`) updates `b1` and fails on read-only `b2`.
        let b2_auth = b2.join(FILE);
        fs::write(&b2_auth, t20).unwrap();
        fs::set_permissions(&b2_auth, fs::Permissions::from_mode(0o600)).unwrap();
        fs::set_permissions(&b2, fs::Permissions::from_mode(0o500)).unwrap();
        assert!(install(&login, t18).is_err());

        // Same-digest `sync_refreshed` while `b2` is still read-only retains per-binding force.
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
}
