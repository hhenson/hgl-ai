//! The names of the host's caps: abstract Unix sockets on Linux and `flock` lock files
//! in a directory (used on macOS when `[cap] shares_dir` is set), both dropped by the
//! kernel with their process.
//!
//! New (v2) shares use a new prefix on Linux (`hgl-ai-cap2/`) and a new extension on macOS
//! (`.share`) so older caps running during a roll ignore them instead of failing closed.
//! New caps read both new and legacy names (`hgl-ai-cap/` on Linux, `.lock` on macOS).

use std::any::Any;
use std::fs::{File, OpenOptions, Permissions, TryLockError};
use std::io;
#[cfg(target_os = "linux")]
use std::os::linux::net::SocketAddrExt as _;
use std::os::unix::ffi::OsStrExt as _;
use std::os::unix::fs::{MetadataExt as _, OpenOptionsExt as _, PermissionsExt as _};
#[cfg(target_os = "linux")]
use std::os::unix::net::{SocketAddr, UnixDatagram};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};

use super::entry::is_v2_name;
#[cfg(target_os = "linux")]
use super::entry::next;

/// A name of the host, given back when this is dropped.
pub(super) type Name = Box<dyn Any>;

/// Takes and lists the host's cap names.
pub(super) trait Names {
    /// Takes a name; `AddrInUse` when another holds it.
    fn bind(&self, name: &str) -> io::Result<Name>;
    /// Every name held now.
    fn list(&self) -> io::Result<Vec<String>>;
}

/// Legacy prefix for v1 share names on Linux, read alongside [`PREFIX`] during a roll.
#[cfg(any(target_os = "linux", test))]
pub(super) const OLD_PREFIX: &str = "hgl-ai-cap/";
/// Prefix for v2 share names on Linux.
#[cfg(any(target_os = "linux", test))]
pub(super) const PREFIX: &str = "hgl-ai-cap2/";

/// Suffix of legacy lock files and `gate.lock` in a shares directory.
const LOCK_EXT: &str = ".lock";
/// Suffix of v2 share lock files in a shares directory (ignored by older caps).
const SHARE_EXT: &str = ".share";
/// Persistent lock serializing stale-file cleanup without ever taking `LOCK_EX` on share files.
const GC_LOCK: &str = ".gc.lock";

/// Abstract Unix sockets starting with `prefix` (Linux), optionally also reading a legacy
/// prefix for older caps still running during a roll.
#[cfg(target_os = "linux")]
pub(super) struct Sockets {
    prefix: String,
    legacy: Option<String>,
}

#[cfg(target_os = "linux")]
impl Sockets {
    #[cfg(any(test, feature = "integration"))]
    pub(super) fn new(prefix: impl Into<String>) -> Self {
        Self {
            prefix: prefix.into(),
            legacy: None,
        }
    }

    pub(super) fn native() -> Self {
        Self {
            prefix: PREFIX.into(),
            legacy: Some(OLD_PREFIX.into()),
        }
    }
}

#[cfg(target_os = "linux")]
impl Names for Sockets {
    fn bind(&self, name: &str) -> io::Result<Name> {
        let address = SocketAddr::from_abstract_name(format!("{}{name}", self.prefix))?;
        Ok(Box::new(UnixDatagram::bind_addr(&address)?))
    }

    fn list(&self) -> io::Result<Vec<String>> {
        let table = std::fs::read("/proc/net/unix")?;
        Ok(match &self.legacy {
            Some(legacy) => parse_sockets_with_legacy(&table, &self.prefix, legacy),
            None => parse_sockets(&table, &self.prefix),
        })
    }
}

/// What follows `prefix` in the abstract names of `/proc/net/unix`. Other programs' names
/// may hold any bytes.
#[cfg(any(target_os = "linux", test))]
pub(super) fn parse_sockets(table: &[u8], prefix: &str) -> Vec<String> {
    table
        .split(|b| *b == b'\n')
        .filter_map(|line| {
            let name = line
                .split(|b| *b == b' ')
                .filter(|field| !field.is_empty())
                .nth(7)?;
            let ours = name.strip_prefix(b"@")?.strip_prefix(prefix.as_bytes())?;
            Some(String::from_utf8_lossy(ours).into_owned())
        })
        .collect()
}

/// Parse both new (`prefix`) and legacy (`legacy`) abstract socket names, omitting legacy
/// `gate` so only share entries from the legacy prefix enter.
#[cfg(any(target_os = "linux", test))]
pub(super) fn parse_sockets_with_legacy(table: &[u8], prefix: &str, legacy: &str) -> Vec<String> {
    let mut out = parse_sockets(table, prefix);
    out.extend(
        parse_sockets(table, legacy)
            .into_iter()
            .filter(|name| name != "gate"),
    );
    out
}

/// Lock files in one directory, held with `flock`.
pub(super) struct Files {
    dir: PathBuf,
}

impl Files {
    pub(super) fn new(dir: impl Into<PathBuf>) -> Self {
        Self { dir: dir.into() }
    }

    /// List live lock files without removing stale ones (for `--dry-run`).
    #[cfg(any(target_os = "macos", test))]
    pub(super) fn list_readonly(&self) -> io::Result<Vec<String>> {
        self.list_with(false)
    }

    /// Acquire the persistent lock at `target` (never unlinked), creating it atomically if
    /// absent. Retries briefly if `WouldBlock` came only from a transient `LOCK_SH` peek.
    fn lock_persistent(&self, target: &Path, label: &str) -> io::Result<Option<FileName>> {
        loop {
            match open_readonly_nofollow(target) {
                Ok(file) => {
                    if !file.metadata()?.is_file() {
                        return Err(io::Error::other(format!("{label} is not a regular file")));
                    }
                    if try_lock_ex(&file)? {
                        return Ok(Some(FileName { file, path: None }));
                    }
                    if try_lock_sh(&file)? {
                        let _ = file.unlock();
                        std::thread::yield_now();
                        continue;
                    }
                    return Ok(None);
                }
                Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                Err(e) => return Err(e),
            }

            let (tmp_path, file) = self.create_temp_locked()?;
            let mut tmp_guard = TempGuard(Some(tmp_path.clone()));
            match std::fs::hard_link(&tmp_path, target) {
                Ok(()) => {
                    tmp_guard.remove();
                    return Ok(Some(FileName { file, path: None }));
                }
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
                Err(e) => return Err(e),
            }
        }
    }

    /// Create and exclusively lock a hidden temporary file in `self.dir`, retrying on
    /// `AlreadyExists` in case a prior SIGKILLed process with a reused PID left one behind.
    fn create_temp_locked(&self) -> io::Result<(PathBuf, File)> {
        let (tmp_path, file) = loop {
            let candidate = self
                .dir
                .join(format!(".tmp.{}.{}", std::process::id(), next_tmp()));
            match OpenOptions::new()
                .read(true)
                .write(true)
                .create_new(true)
                .custom_flags(libc::O_NOFOLLOW)
                .open(&candidate)
            {
                Ok(file) => break (candidate, file),
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
                Err(e) => return Err(e),
            }
        };
        let mut guard = TempGuard(Some(tmp_path.clone()));
        let _ = file.set_permissions(Permissions::from_mode(0o644));
        if !try_lock_ex(&file)? {
            return Err(io::ErrorKind::AddrInUse.into());
        }
        guard.0 = None;
        Ok((tmp_path, file))
    }

    fn list_with(&self, clean_stale: bool) -> io::Result<Vec<String>> {
        let mut live = Vec::new();
        let mut gc: Option<FileName> = None;
        for entry in std::fs::read_dir(&self.dir)? {
            let entry = entry?;
            let file_name = entry.file_name();
            let bytes = file_name.as_bytes();
            if bytes.starts_with(b".") {
                continue;
            }
            let Some(stem_bytes) = strip_share_ext(bytes) else {
                continue;
            };
            let path = entry.path();
            let file = match open_readonly_nofollow(&path) {
                Ok(f) => f,
                Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
                Err(e) => return Err(e),
            };
            if !file.metadata()?.is_file() {
                return Err(io::Error::other(format!(
                    "share entry {:?} is not a regular file",
                    file_name.to_string_lossy()
                )));
            }
            let stem = String::from_utf8_lossy(stem_bytes);
            // Never take LOCK_EX on a share file here: holding LOCK_SH excludes LOCK_EX
            // while still letting concurrent readers see the file as unlocked (stale),
            // and `.gc.lock` ensures at most one cleaner unlinks stale files at a time.
            if try_lock_sh(&file)? {
                if clean_stale && !(bytes.ends_with(LOCK_EXT.as_bytes()) && stem == "gate") {
                    if gc.is_none() {
                        gc = self
                            .lock_persistent(&self.dir.join(GC_LOCK), "share gc lock")
                            .ok()
                            .flatten();
                    }
                    if gc.is_some() && same_inode(&file, &path) {
                        let _ = std::fs::remove_file(&path);
                    }
                }
                let _ = file.unlock();
            } else if same_inode(&file, &path) {
                live.push(decode_stem(&stem));
            }
        }
        Ok(live)
    }
}

fn strip_share_ext(bytes: &[u8]) -> Option<&[u8]> {
    bytes
        .strip_suffix(SHARE_EXT.as_bytes())
        .or_else(|| bytes.strip_suffix(LOCK_EXT.as_bytes()))
}

impl Names for Files {
    fn bind(&self, name: &str) -> io::Result<Name> {
        let file_name = encode_file(name)?;
        let target = self.dir.join(&file_name);
        if name == "gate" {
            return match self.lock_persistent(&target, "share gate")? {
                Some(held) => Ok(Box::new(held)),
                None => Err(io::ErrorKind::AddrInUse.into()),
            };
        }

        // Create and exclusively lock a hidden temporary file before publishing it at
        // `target`, so a concurrent `list()` never sees a newly created share unlocked.
        let (tmp_path, file) = self.create_temp_locked()?;
        let mut tmp_guard = TempGuard(Some(tmp_path.clone()));

        loop {
            match std::fs::hard_link(&tmp_path, &target) {
                Ok(()) => {
                    tmp_guard.remove();
                    return Ok(Box::new(FileName {
                        file,
                        path: Some(target),
                    }));
                }
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
                    let existing = match open_readonly_nofollow(&target) {
                        Ok(f) => f,
                        Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
                        Err(e) => return Err(e),
                    };
                    if !existing.metadata()?.is_file() {
                        return Err(io::Error::other(format!(
                            "share entry {file_name:?} is not a regular file"
                        )));
                    }
                    if !try_lock_ex(&existing)? {
                        // A transient `LOCK_SH` from `list()` does not mean a live share;
                        // a live holder holds `LOCK_EX`, which blocks `try_lock_sh` too.
                        if try_lock_sh(&existing)? {
                            let _ = existing.unlock();
                            std::thread::yield_now();
                            continue;
                        }
                        return Err(io::ErrorKind::AddrInUse.into());
                    }
                    if same_inode(&existing, &target) {
                        return Ok(Box::new(FileName {
                            file: existing,
                            path: Some(target),
                        }));
                    }
                    let _ = existing.unlock();
                }
                Err(e) => return Err(e),
            }
        }
    }

    fn list(&self) -> io::Result<Vec<String>> {
        self.list_with(true)
    }
}

struct FileName {
    file: File,
    /// `Some` for share files removed on drop; `None` for persistent locks (`gate.lock`, `.gc.lock`).
    path: Option<PathBuf>,
}

impl Drop for FileName {
    fn drop(&mut self) {
        if let Some(path) = &self.path
            && same_inode(&self.file, path)
        {
            let _ = std::fs::remove_file(path);
        }
        let _ = self.file.unlock();
    }
}

struct TempGuard(Option<PathBuf>);

impl TempGuard {
    fn remove(&mut self) {
        if let Some(path) = self.0.take() {
            let _ = std::fs::remove_file(path);
        }
    }
}

impl Drop for TempGuard {
    fn drop(&mut self) {
        self.remove();
    }
}

static NEXT_TMP: AtomicU32 = AtomicU32::new(0);

fn next_tmp() -> u32 {
    NEXT_TMP.fetch_add(1, Ordering::Relaxed)
}

#[cfg(test)]
pub(super) fn peek_tmp() -> u32 {
    NEXT_TMP.load(Ordering::Relaxed)
}

fn open_readonly_nofollow(path: &Path) -> io::Result<File> {
    OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
}

fn same_inode(file: &File, path: &Path) -> bool {
    match (file.metadata(), std::fs::symlink_metadata(path)) {
        (Ok(a), Ok(b)) => a.dev() == b.dev() && a.ino() == b.ino() && b.file_type().is_file(),
        _ => false,
    }
}

fn try_lock_ex(file: &File) -> io::Result<bool> {
    loop {
        match file.try_lock() {
            Ok(()) => return Ok(true),
            Err(TryLockError::WouldBlock) => return Ok(false),
            Err(TryLockError::Error(e)) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(TryLockError::Error(e)) => return Err(e),
        }
    }
}

fn try_lock_sh(file: &File) -> io::Result<bool> {
    loop {
        match file.try_lock_shared() {
            Ok(()) => return Ok(true),
            Err(TryLockError::WouldBlock) => return Ok(false),
            Err(TryLockError::Error(e)) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(TryLockError::Error(e)) => return Err(e),
        }
    }
}

/// Encode a logical cap name into a single flat filename (`.share` for v2 shares so older
/// caps ignore them; `.lock` for `gate` and legacy names).
pub(super) fn encode_file(name: &str) -> io::Result<String> {
    if name.is_empty() || name.contains('\0') {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "invalid cap share name",
        ));
    }
    let ext = if is_v2_name(name) {
        SHARE_EXT
    } else {
        LOCK_EXT
    };
    let mut out = String::with_capacity(name.len() + ext.len());
    for (i, ch) in name.char_indices() {
        match ch {
            '%' => out.push_str("%25"),
            '/' => out.push_str("%2f"),
            '.' if i == 0 => out.push_str("%2e"),
            _ => out.push(ch),
        }
    }
    out.push_str(ext);
    Ok(out)
}

/// Decode a `.lock` or `.share` filename stem back to a logical cap name.
/// Malformed percent-escapes keep the stem unchanged so `Entry::parse` fails closed.
pub(super) fn decode_stem(stem: &str) -> String {
    let bytes = stem.as_bytes();
    let mut out = String::with_capacity(stem.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            if i + 2 >= bytes.len() {
                return stem.to_owned();
            }
            let hi = bytes[i + 1].to_ascii_lowercase();
            let lo = bytes[i + 2].to_ascii_lowercase();
            let ch = match (hi, lo) {
                (b'2', b'5') => '%',
                (b'2', b'f') => '/',
                (b'2', b'e') => '.',
                _ => return stem.to_owned(),
            };
            out.push(ch);
            i += 3;
        } else {
            let s = &stem[i..];
            let ch = s.chars().next().expect("non-empty UTF-8 slice");
            out.push(ch);
            i += ch.len_utf8();
        }
    }
    out
}

/// Canonicalize `dir`, or its deepest existing ancestor when `dir` does not exist yet.
/// On macOS this resolves `/var` -> `/private/var` and avoids querying `sandbox_check`
/// on a nonexistent path (which can report a false denial under an allowed directory).
#[cfg(any(target_os = "macos", test))]
pub(super) fn existing_canonical(dir: &Path) -> io::Result<PathBuf> {
    let mut cur = dir;
    loop {
        match std::fs::canonicalize(cur) {
            Ok(base) => return Ok(base),
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                cur = cur.parent().ok_or(e)?;
            }
            Err(e) => return Err(e),
        }
    }
}

/// Whether this process is in a cap's sandbox, whose filter refuses it every name.
#[cfg(target_os = "linux")]
pub fn confined() -> bool {
    let filtered = std::fs::read_to_string("/proc/self/status")
        .is_ok_and(|text| text.lines().any(|l| l == "Seccomp:\t2"));
    let name = format!("hgl-ai-cap-probe/{}/{}", std::process::id(), next());
    filtered
        && SocketAddr::from_abstract_name(name)
            .and_then(|address| UnixDatagram::bind_addr(&address))
            .is_err_and(|e| e.kind() == io::ErrorKind::PermissionDenied)
}

/// Whether this process is inside a Seatbelt sandbox on macOS.
#[cfg(target_os = "macos")]
pub fn confined() -> bool {
    crate::seatbelt::probe::is_confined().unwrap_or(false)
}

/// Outer cap admission state inherited through a macOS Seatbelt profile.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SandboxAdmission {
    /// Not confined, or confined without a cap admission marker.
    None,
    /// Outer cap ran on a host with `[cap] shares_dir` unset.
    Unset,
    /// Outer cap holds a host share for this sandbox.
    Held,
}

/// Query the kernel-inherited Seatbelt admission marker on macOS.
#[cfg(target_os = "macos")]
pub fn sandbox_admission() -> SandboxAdmission {
    use crate::seatbelt::{ADMISSION_HELD_MARKER, ADMISSION_UNSET_MARKER, probe};
    use std::ffi::CString;

    if !confined() {
        return SandboxAdmission::None;
    }
    let allowed = |marker: &str| {
        CString::new(marker)
            .ok()
            .is_some_and(|name| matches!(probe::denies_service(&name), Ok(false)))
    };
    if allowed(ADMISSION_HELD_MARKER) {
        SandboxAdmission::Held
    } else if allowed(ADMISSION_UNSET_MARKER) {
        SandboxAdmission::Unset
    } else {
        SandboxAdmission::None
    }
}

/// Whether this process is in a macOS Seatbelt sandbox that denies access to `dir`.
#[cfg(target_os = "macos")]
pub fn confined_in(dir: &Path) -> bool {
    if !confined() {
        return false;
    }
    match existing_canonical(dir) {
        Ok(canon) => {
            crate::seatbelt::probe::denies_path(c"file-write-create", &canon).unwrap_or(true)
                || crate::seatbelt::probe::denies_path(c"file-read-data", &canon).unwrap_or(true)
        }
        Err(e) if e.kind() == io::ErrorKind::PermissionDenied => true,
        Err(_) => false,
    }
}
