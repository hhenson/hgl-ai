//! Last good adaptor settings. Every command is a process of its own, so a file
//! beside the logins keeps usable values while the host file has a bad one.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::{self, Read as _, Write as _};
use std::os::unix::ffi::OsStrExt as _;
use std::os::unix::fs::{MetadataExt as _, OpenOptionsExt as _};
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde_json::Value;

use super::login::{Logins, canonical_or_missing, plain_absolute, private_dir};

pub const FILE: &str = ".hgl-settings.json";
const LOCK: &str = ".hgl-settings.lock";
const MAX_FILE: u64 = 256 * 1024;
const LONGEST: Duration = Duration::from_secs(100 * 365 * 86_400);

pub type Good = BTreeMap<String, Duration>;

#[derive(Debug, Clone, Default)]
pub struct Kept {
    good: Good,
    positive: BTreeSet<&'static str>,
    bad: BTreeMap<&'static str, String>,
    pub unsure: Option<String>,
}

fn usable(duration: &Duration) -> bool {
    *duration <= LONGEST
}

// new-copy: exception: the four adaptors move to this shared code one by one after hgl-ai#8855.
impl Kept {
    /// Take a duration; zero is allowed.
    // new-copy: exception: the four adaptors move to this shared code one by one after hgl-ai#8855.
    pub fn set(&mut self, name: &'static str, value: Option<&Value>, default: Duration) {
        self.set_with(name, value, default, false);
    }

    /// Take a duration that must be greater than zero.
    pub fn set_positive(&mut self, name: &'static str, value: Option<&Value>, default: Duration) {
        self.positive.insert(name);
        self.set_with(name, value, default, true);
    }

    fn set_with(
        &mut self,
        name: &'static str,
        value: Option<&Value>,
        default: Duration,
        positive: bool,
    ) {
        let parsed = match value {
            None => Some(default),
            Some(Value::String(text)) => crate::settings::parse_duration(text),
            Some(value) => crate::settings::parse_duration(&value.to_string()),
        };
        match parsed.filter(|duration| usable(duration) && (!positive || !duration.is_zero())) {
            Some(duration) => {
                self.good.insert(name.into(), duration);
            }
            None => {
                let value = value.map(Value::to_string).unwrap_or_default();
                let why = if parsed.is_some_and(|duration| positive && duration.is_zero()) {
                    format!("not a positive duration: {value}")
                } else {
                    format!("not a duration: {value}")
                };
                self.bad.insert(name, why);
            }
        }
    }

    pub fn get(&self, name: &str, default: Duration) -> Duration {
        self.good.get(name).copied().unwrap_or(default)
    }

    pub fn good(&self) -> &Good {
        &self.good
    }

    pub fn bad(&self) -> impl Iterator<Item = (&'static str, &str)> {
        self.bad.iter().map(|(name, why)| (*name, why.as_str()))
    }

    pub fn fall_back(&mut self, last: Good) {
        for (name, duration) in last {
            let ok = usable(&duration)
                && (!self.positive.contains(name.as_str()) || !duration.is_zero());
            if self.bad.contains_key(name.as_str()) && ok {
                self.good.entry(name).or_insert(duration);
            }
        }
    }

    pub fn recall(&mut self, logins: &Logins, defaults: &Good) -> bool {
        let Some(dir) = safe_root(logins) else {
            if !self.bad.is_empty() {
                self.unsure = Some("the logins' directory is not safe".into());
            }
            return false;
        };
        self.recall_dir(&dir, defaults)
    }

    pub fn recall_dir(&mut self, dir: &Path, defaults: &Good) -> bool {
        let last = match read(&dir.join(FILE)) {
            Ok(last) => {
                self.fall_back(last.clone());
                last
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => defaults.clone(),
            Err(error) if !self.bad.is_empty() => {
                self.unsure = Some(format!("the last good settings cannot be read: {error}"));
                return false;
            }
            Err(_) => Good::new(),
        };
        self.good
            .iter()
            .any(|(name, duration)| last.get(name) != Some(duration))
    }

    /// Report what would stop a later command from keeping the values, without writing.
    pub fn foresee(&mut self, dir: &Path) {
        self.unsure = foresee(dir, FILE)
            .err()
            .map(|error| format!("the settings cannot be kept: {error}"));
    }

    pub fn foresee_logins(&mut self, logins: &Logins) {
        if let Some(dir) = safe_root(logins) {
            self.foresee(&dir);
        } else {
            self.unsure = Some("the logins' directory is not safe".into());
        }
    }

    pub fn keep(&mut self, dir: &Path, _lock: &Lock) {
        let kept = serde_json::to_vec(&self.good)
            .map_err(io::Error::from)
            .and_then(|bytes| write_atomic(dir, FILE, &bytes));
        if let Err(error) = kept {
            self.unsure = Some(format!("the settings cannot be kept: {error}"));
            tracing::warn!("keeping the settings in {}: {error}", dir.display());
        }
    }
}

pub struct Lock(fs::File);

impl Lock {
    fn wait(file: fs::File) -> io::Result<Self> {
        file.lock()?;
        Ok(Self(file))
    }
}

impl Drop for Lock {
    fn drop(&mut self) {
        let _ = self.0.unlock();
    }
}

fn check_dir_meta(meta: &fs::Metadata) -> bool {
    // SAFETY: geteuid has no preconditions.
    let uid = unsafe { libc::geteuid() };
    meta.is_dir() && meta.uid() == uid && meta.mode() & 0o022 == 0
}

fn safe_lock(meta: &fs::Metadata) -> bool {
    // SAFETY: geteuid has no preconditions.
    let uid = unsafe { libc::geteuid() };
    meta.is_file() && meta.uid() == uid && meta.mode() & 0o022 == 0
}

pub fn open_lock(file: &Path) -> io::Result<fs::File> {
    open_lock_file(file, true)
}

fn open_lock_file(file: &Path, create: bool) -> io::Result<fs::File> {
    let file = fs::OpenOptions::new()
        .write(true)
        .create(create)
        .truncate(false)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(file)?;
    if !safe_lock(&file.metadata()?) {
        return Err(io::Error::other("unsafe kept settings lock file"));
    }
    Ok(file)
}

/// A logins root that is safe for reading and persisting kept settings.
// new-copy: exception: the four adaptors move to this shared code one by one after hgl-ai#8855.
pub fn safe_root(logins: &Logins) -> Option<PathBuf> {
    let clean: PathBuf = logins.root.components().collect();
    if !plain_absolute(&clean) {
        return None;
    }
    match clean.symlink_metadata() {
        Ok(meta) if check_dir_meta(&meta) => {}
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        _ => return None,
    }
    let dir = canonical_or_missing(&clean).ok()?;
    if let Some(native) = logins.native.as_deref() {
        let native = canonical_or_missing(native).ok()?;
        if dir.starts_with(&native) || native.starts_with(&dir) {
            return None;
        }
    }
    Some(clean)
}

pub fn lock(logins: &Logins) -> Option<(PathBuf, Lock)> {
    let dir = safe_root(logins)?;
    let locked = private_dir(&dir)
        .and_then(|()| {
            let meta = dir.symlink_metadata()?;
            if !check_dir_meta(&meta) {
                return Err(io::Error::other("unsafe logins root"));
            }
            open_lock(&dir.join(LOCK))
        })
        .and_then(Lock::wait);
    finish_lock(locked).map(|lock| (dir, lock))
}

pub fn lock_dir(dir: &Path) -> Option<Lock> {
    let locked = private_dir(dir)
        .and_then(|()| open_lock(&dir.join(LOCK)))
        .and_then(Lock::wait);
    finish_lock(locked)
}

fn finish_lock(locked: io::Result<Lock>) -> Option<Lock> {
    match locked {
        Ok(lock) => Some(lock),
        Err(error) => {
            if error.kind() != io::ErrorKind::PermissionDenied {
                tracing::warn!("locking kept settings: {error}");
            }
            None
        }
    }
}

fn access(path: &Path, mode: libc::c_int) -> io::Result<()> {
    let path = std::ffi::CString::new(path.as_os_str().as_bytes())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "a path holds NUL"))?;
    // SAFETY: path is a NUL-terminated string and mode contains only access flags.
    if unsafe { libc::access(path.as_ptr(), mode) } == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

#[cfg(target_os = "linux")]
fn pinned(path: &Path) -> bool {
    let Ok(path) = std::ffi::CString::new(path.as_os_str().as_bytes()) else {
        return false;
    };
    let mut stat: libc::statx = unsafe { std::mem::zeroed() };
    // SAFETY: path is NUL-terminated and stat is valid for writes.
    unsafe {
        libc::statx(
            libc::AT_FDCWD,
            path.as_ptr(),
            libc::AT_SYMLINK_NOFOLLOW,
            0,
            &mut stat,
        ) == 0
            && stat.stx_attributes & (libc::STATX_ATTR_IMMUTABLE | libc::STATX_ATTR_APPEND) as u64
                != 0
    }
}

#[cfg(target_os = "macos")]
fn pinned(path: &Path) -> bool {
    use std::os::macos::fs::MetadataExt as _;

    let pins = libc::UF_IMMUTABLE | libc::UF_APPEND | libc::SF_IMMUTABLE | libc::SF_APPEND;
    path.symlink_metadata()
        .is_ok_and(|meta| meta.st_flags() & pins != 0)
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn pinned(_path: &Path) -> bool {
    false
}

// new-copy: exception: the four adaptors move to this shared code one by one after hgl-ai#8855.
pub fn foresee(dir: &Path, name: &str) -> io::Result<()> {
    let missing = |path: &Path| {
        path.symlink_metadata()
            .is_err_and(|error| error.kind() == io::ErrorKind::NotFound)
    };
    let there = dir.ancestors().find(|path| !missing(path)).unwrap_or(dir);
    if !there.metadata()?.is_dir() {
        return Err(io::ErrorKind::NotADirectory.into());
    }
    let file = dir.join(name);
    for (path, what) in [(dir, "the logins root"), (file.as_path(), "the file")] {
        if pinned(path) {
            let why = format!("{what} is immutable or append-only");
            return Err(io::Error::new(io::ErrorKind::PermissionDenied, why));
        }
    }
    access(there, libc::W_OK | libc::X_OK)?;
    if !missing(dir) {
        match open_lock_file(&dir.join(LOCK), false) {
            Err(error) if error.kind() != io::ErrorKind::NotFound => return Err(error),
            _ => {}
        }
    }
    match file.symlink_metadata() {
        Ok(meta) if meta.is_dir() => Err(io::ErrorKind::IsADirectory.into()),
        _ => Ok(()),
    }
}

pub fn write_atomic(dir: &Path, name: &str, bytes: &[u8]) -> io::Result<()> {
    let temporary = dir.join(format!(".hgl-settings.tmp-{}", uuid::Uuid::new_v4()));
    let mut file = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .custom_flags(libc::O_NOFOLLOW)
        .mode(0o600)
        .open(&temporary)?;
    let written = file.write_all(bytes);
    drop(file);
    if let Err(error) = written {
        let _ = fs::remove_file(&temporary);
        return Err(error);
    }
    if let Err(error) = fs::rename(&temporary, dir.join(name)) {
        let _ = fs::remove_file(&temporary);
        return Err(error);
    }
    Ok(())
}

pub fn read(file: &Path) -> io::Result<Good> {
    Ok(serde_json::from_slice(&read_checked(file)?)?)
}

// new-copy: exception: the four adaptors move to this shared code one by one after hgl-ai#8855.
pub fn read_checked(path: &Path) -> io::Result<Vec<u8>> {
    let file = fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK | libc::O_NOFOLLOW)
        .open(path)?;
    let meta = file.metadata()?;
    // SAFETY: geteuid has no preconditions.
    let uid = unsafe { libc::geteuid() };
    if !meta.is_file() || meta.uid() != uid || meta.mode() & 0o022 != 0 || meta.len() > MAX_FILE {
        return Err(io::Error::other("unsafe kept settings file"));
    }
    let mut bytes = Vec::new();
    file.take(MAX_FILE + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > MAX_FILE {
        return Err(io::Error::other("file too long"));
    }
    Ok(bytes)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::hub_process::OwnedDir;

    #[test]
    fn bad_values_fall_back_and_zero_policy_is_per_setting() {
        let mut kept = Kept::default();
        kept.set(
            "retention",
            Some(&Value::from("0d")),
            Duration::from_secs(14),
        );
        kept.set_positive("wait", Some(&Value::from("0s")), Duration::from_secs(5));
        assert_eq!(kept.get("retention", Duration::ZERO), Duration::ZERO);
        assert_eq!(
            kept.get("wait", Duration::from_secs(5)),
            Duration::from_secs(5)
        );
        assert_eq!(kept.bad().count(), 1);

        let mut last = Good::new();
        last.insert("wait".into(), Duration::from_secs(9));
        last.insert("zero".into(), Duration::ZERO);
        kept.positive.insert("zero");
        kept.bad.insert("zero", "bad".into());
        kept.fall_back(last);
        assert_eq!(kept.get("wait", Duration::ZERO), Duration::from_secs(9));
        assert!(!kept.good.contains_key("zero"));
    }

    #[test]
    fn good_values_are_kept_under_the_logins_lock() {
        let scratch = OwnedDir::new("kit-kept").unwrap();
        let logins = Logins {
            root: scratch.path().join("logins"),
            native: Some(scratch.path().join("native")),
        };
        let defaults = Good::new();
        let mut kept = Kept::default();
        kept.set_positive("wait", Some(&Value::from("9s")), Duration::from_secs(5));
        assert!(kept.recall(&logins, &defaults));
        let (dir, lock) = lock(&logins).unwrap();
        kept.keep(&dir, &lock);
        drop(lock);
        assert_eq!(kept.unsure, None);

        let mut next = Kept::default();
        next.set_positive("wait", Some(&Value::from("bad")), Duration::from_secs(5));
        assert!(!next.recall(&logins, &defaults));
        assert_eq!(next.get("wait", Duration::ZERO), Duration::from_secs(9));
        assert_eq!(next.bad().count(), 1);
        assert!(!dir.join("native").exists());
    }

    #[test]
    fn a_missing_or_unsafe_root_is_not_touched() {
        let scratch = OwnedDir::new("kit-kept-safe").unwrap();
        let relative = Logins {
            root: "relative".into(),
            native: None,
        };
        assert!(safe_root(&relative).is_none());
        assert!(lock(&relative).is_none());

        let overlapping = Logins {
            root: scratch.path().join("native/logins"),
            native: Some(scratch.path().join("native")),
        };
        assert!(safe_root(&overlapping).is_none());
        assert!(lock(&overlapping).is_none());
        assert!(!scratch.path().join("native").exists());
    }

    #[test]
    fn an_unsafe_root_marks_kept_settings_unsure() {
        let relative = Logins {
            root: "relative".into(),
            native: None,
        };
        let mut recalled = Kept::default();
        recalled.set_positive("wait", Some(&Value::from("bad")), Duration::from_secs(5));
        assert!(!recalled.recall(&relative, &Good::new()));
        assert_eq!(
            recalled.unsure.as_deref(),
            Some("the logins' directory is not safe")
        );

        let mut foreseen = Kept::default();
        foreseen.foresee_logins(&relative);
        assert_eq!(
            foreseen.unsure.as_deref(),
            Some("the logins' directory is not safe")
        );
    }

    #[test]
    fn retention_files_share_foresee_and_atomic_write() {
        let scratch = OwnedDir::new("kit-kept-retention").unwrap();
        foresee(scratch.path(), "retention").unwrap();
        write_atomic(scratch.path(), "retention", b"14d").unwrap();
        assert_eq!(
            std::fs::read(scratch.path().join("retention")).unwrap(),
            b"14d"
        );

        std::fs::create_dir(scratch.path().join("directory")).unwrap();
        assert_eq!(
            foresee(scratch.path(), "directory").unwrap_err().kind(),
            io::ErrorKind::IsADirectory
        );
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn foresee_refuses_a_pinned_root_or_file() {
        use std::os::unix::ffi::OsStrExt as _;

        for (pin, on_root) in [
            (libc::UF_IMMUTABLE, false),
            (libc::UF_APPEND, false),
            (libc::UF_IMMUTABLE, true),
            (libc::UF_APPEND, true),
        ] {
            let scratch = OwnedDir::new("kit-kept-pinned").unwrap();
            let file = scratch.path().join("retention");
            std::fs::write(&file, b"14d").unwrap();
            let target = if on_root { scratch.path() } else { &file };
            let name = std::ffi::CString::new(target.as_os_str().as_bytes()).unwrap();
            // SAFETY: name is a valid NUL-terminated path.
            let flag = |flags| unsafe { libc::chflags(name.as_ptr(), flags) };
            assert_eq!(flag(pin), 0);
            let result = foresee(scratch.path(), "retention");
            assert_eq!(flag(0), 0);
            let error = result.unwrap_err();
            assert_eq!(error.kind(), io::ErrorKind::PermissionDenied);
            assert!(error.to_string().contains("immutable or append-only"));
        }
    }
}
