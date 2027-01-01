//! The last good value of a wait setting, in force while the host file has a bad or
//! zero one (matching `seat-agy`). Every command is a process of its own, so a file
//! beside the logins keeps them.
use std::{
    collections::BTreeMap,
    fs,
    io::{self, Read as _, Write as _},
    os::unix::fs::{MetadataExt as _, OpenOptionsExt as _},
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

use hgl_ai_kit::adaptor::login::{Logins, canonical_or_missing, plain_absolute, private_dir};
use serde_json::Value;

/// No account's name begins with a dot.
pub const FILE: &str = ".hgl-settings.json";
const LOCK: &str = ".hgl-settings.lock";

/// Good durations by their setting's name.
pub type Good = BTreeMap<String, Duration>;

/// The wait settings with a last good value: what the host file has now, or had.
#[derive(Debug, Clone, Default)]
pub struct Kept {
    good: Good,
    /// Why the host file's value is not used, by the setting's name.
    bad: BTreeMap<&'static str, String>,
}

/// Whether a wait of this length is positive and has an end.
fn usable(d: &Duration) -> bool {
    !d.is_zero() && Instant::now().checked_add(*d).is_some()
}

impl Kept {
    /// Take the host file's value of `name`: anything but a positive duration is bad.
    pub fn set(&mut self, name: &'static str, value: Option<&Value>, default: Duration) {
        let parsed = match value {
            None => Some(default),
            Some(Value::String(s)) => hgl_ai_kit::settings::parse_duration(s),
            Some(v) => hgl_ai_kit::settings::parse_duration(&v.to_string()),
        };
        match parsed {
            Some(d) if d.is_zero() => {
                let v = value.map(Value::to_string).unwrap_or_default();
                self.bad
                    .insert(name, format!("must be greater than 0s: {v}"));
            }
            Some(d) if usable(&d) => {
                self.good.insert(name.into(), d);
            }
            _ => {
                let v = value.map(Value::to_string).unwrap_or_default();
                self.bad.insert(name, format!("not a duration: {v}"));
            }
        }
    }

    /// The value in force: the host file's, the last good one or the default.
    pub fn get(&self, name: &str, default: Duration) -> Duration {
        self.good.get(name).copied().unwrap_or(default)
    }

    pub fn good(&self) -> &Good {
        &self.good
    }

    /// The bad values, with why.
    pub fn bad(&self) -> impl Iterator<Item = (&'static str, &str)> {
        self.bad.iter().map(|(name, why)| (*name, why.as_str()))
    }

    /// Use the values of `last` for bad ones that have none yet.
    pub fn fall_back(&mut self, last: Good) {
        for (name, d) in last {
            if self.bad.contains_key(name.as_str()) && usable(&d) {
                self.good.entry(name).or_insert(d);
            }
        }
    }

    /// Fall back on the values kept in `logins`. Whether a value that is good now
    /// is still to be kept there: `defaults` need no file, since a bad value
    /// without a last good one gives those.
    pub fn recall(&mut self, logins: &Logins, defaults: &Good) -> bool {
        let Some(dir) = safe_root(logins) else {
            return false;
        };
        let last = match read(&dir.join(FILE)) {
            Ok(last) => {
                self.fall_back(last.clone());
                last
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => defaults.clone(),
            // Unread values may still be good: do not lose them for a bad one.
            Err(_) if !self.bad.is_empty() => return false,
            Err(_) => Good::new(),
        };
        self.good.iter().any(|(name, d)| last.get(name) != Some(d))
    }

    /// Keep in `dir` what is good now, read under its `lock`.
    pub fn keep(&self, dir: &Path, _lock: &Lock) {
        let kept = tempfile::NamedTempFile::new_in(dir).and_then(|mut tmp| {
            tmp.write_all(&serde_json::to_vec(&self.good)?)?;
            Ok(tmp.persist(dir.join(FILE))?)
        });
        if let Err(e) = kept {
            tracing::warn!("keeping the settings in {}: {e}", dir.display());
        }
    }
}

pub struct Lock(fs::File);

impl Lock {
    fn wait(file: fs::File) -> io::Result<Self> {
        file.lock()?;
        Ok(Lock(file))
    }
}

// A process forked meanwhile can still share the descriptor: closing ours
// alone would not unlock.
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

pub(super) fn open_lock(file: &Path) -> io::Result<fs::File> {
    let f = fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(file)?;
    if !safe_lock(&f.metadata()?) {
        return Err(io::Error::other("unsafe kept settings lock file"));
    }
    Ok(f)
}

/// The normalized logins root when it is a safe place to read or persist kept settings:
/// plain absolute, separate from the native Codex directory, and (when present) a real
/// directory owned by this user with no group or other write bits.
pub(super) fn safe_root(logins: &Logins) -> Option<PathBuf> {
    let clean: PathBuf = logins.root.components().collect();
    if !plain_absolute(&clean) {
        return None;
    }
    match clean.symlink_metadata() {
        Ok(m) if check_dir_meta(&m) => {}
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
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

/// Wait for the lock on the values kept in `logins`. Its holders only read the
/// host file and write the values. `None`: they cannot be kept.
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
    match locked {
        Ok(lock) => Some((dir, lock)),
        Err(e) => {
            if e.kind() != io::ErrorKind::PermissionDenied {
                tracing::warn!("locking the settings in {}: {e}", dir.display());
            }
            None
        }
    }
}

/// Why [`lock`], or a write of `file` under it, would fail in `logins`; it makes and locks
/// nothing. A root that is not there yet is no obstacle where a command can make it.
pub(super) fn obstacle(logins: &Logins, file: &str) -> Option<String> {
    use rustix::fs::{Access, access};
    let Some(dir) = safe_root(logins) else {
        return Some("the logins' directory is not safe".into());
    };
    // The root, or what is there of the path to it: the rest is made in that.
    for at in dir.ancestors() {
        match at.symlink_metadata() {
            Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
            Err(e) => return Some(format!("the logins' directory: {e}")),
            Ok(_) => {}
        }
        let usable = at.metadata().and_then(|meta| {
            if !meta.is_dir() {
                return Err(io::ErrorKind::NotADirectory.into());
            }
            Ok(access(at, Access::WRITE_OK | Access::EXEC_OK)?)
        });
        match usable {
            Err(e) if at == dir => return Some(format!("the logins' directory: {e}")),
            Err(e) => return Some(format!("the logins' directory cannot be made: {e}")),
            Ok(()) if at == dir => break,
            Ok(()) => return None,
        }
    }
    let lock = dir.join(LOCK);
    match lock.symlink_metadata() {
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        Err(e) => return Some(format!("{LOCK}: {e}")),
        Ok(meta) if !safe_lock(&meta) => return Some(format!("{LOCK} is not a safe file")),
        Ok(_) => {
            if let Err(e) = access(&lock, Access::WRITE_OK) {
                return Some(format!("{LOCK}: {e}"));
            }
        }
    }
    // Any other kind of file gives way to the new one.
    match dir.join(file).symlink_metadata() {
        Ok(meta) if meta.is_dir() => Some(format!("{file} is a directory")),
        _ => None,
    }
}

pub fn read(file: &Path) -> io::Result<Good> {
    Ok(serde_json::from_slice(&read_checked(file)?)?)
}

pub(super) fn read_checked(path: &Path) -> io::Result<Vec<u8>> {
    let file = fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK | libc::O_NOFOLLOW)
        .open(path)?;
    let meta = file.metadata()?;
    // SAFETY: geteuid has no preconditions.
    let uid = unsafe { libc::geteuid() };
    if !meta.is_file()
        || meta.uid() != uid
        || meta.mode() & 0o022 != 0
        || meta.len() > super::auth::LIMIT
    {
        return Err(io::Error::other("unsafe kept settings file"));
    }
    let mut bytes = Vec::new();
    file.take(super::auth::LIMIT + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > super::auth::LIMIT {
        return Err(io::Error::other("file too long"));
    }
    Ok(bytes)
}
