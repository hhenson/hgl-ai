//! The last good value of a setting, in force while the host file has a bad one
//! (owner, 2026-12-22). Every command is a process of its own, so a file beside
//! the logins keeps them. A confined run cannot read that: `where` copies them
//! into its binding.
use super::session::{self, Lock};
use serde_json::Value;
use std::{
    collections::{BTreeMap, BTreeSet},
    io::{self, Write as _},
    path::Path,
    time::Duration,
};

/// No account's name begins with a dot.
pub const FILE: &str = ".hgl-settings.json";
const LOCK: &str = ".hgl-settings.lock";

/// Good durations by their setting's name.
pub type Good = BTreeMap<String, Duration>;

/// The settings with a last good value: what the host file has now, or had.
#[derive(Debug, Clone, Default)]
pub struct Kept {
    good: Good,
    /// Settings whose duration must be greater than zero.
    positive: BTreeSet<&'static str>,
    /// Why the host file's value is not used, by the setting's name.
    bad: BTreeMap<&'static str, String>,
    /// Why the kept values could not be read or replaced, if so: the value in force may
    /// not be the last good one, and nothing is deleted by it.
    pub unsure: Option<String>,
}

/// The longest time that is one: 100 years. Each clock can add that to its time.
const LONGEST: Duration = Duration::from_secs(100 * 365 * 86_400);

/// Whether a wait of this length has an end.
fn usable(d: &Duration) -> bool {
    *d <= LONGEST
}

impl Kept {
    /// Take the host file's value of `name`: anything but a duration is bad.
    pub fn set(&mut self, name: &'static str, value: Option<&Value>, default: Duration) {
        self.set_with(name, value, default, false);
    }

    /// Like [`Self::set`], but zero is bad too.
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
            Some(Value::String(s)) => hgl_ai_kit::settings::parse_duration(s),
            Some(v) => hgl_ai_kit::settings::parse_duration(&v.to_string()),
        };
        match parsed.filter(|d| usable(d) && (!positive || !d.is_zero())) {
            Some(d) => {
                self.good.insert(name.into(), d);
            }
            None => {
                let v = value.map(Value::to_string).unwrap_or_default();
                let why = if parsed.is_some_and(|d| positive && d.is_zero()) {
                    format!("not a positive duration: {v}")
                } else {
                    format!("not a duration: {v}")
                };
                self.bad.insert(name, why);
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
            let ok = usable(&d) && (!self.positive.contains(name.as_str()) || !d.is_zero());
            if self.bad.contains_key(name.as_str()) && ok {
                self.good.entry(name).or_insert(d);
            }
        }
    }

    /// Fall back on the values kept in `dir`. Whether a value that is good now
    /// is still to be kept there: `defaults` need no file, since a bad value
    /// without a last good one gives those.
    pub fn recall(&mut self, dir: &Path, defaults: &Good) -> bool {
        let last = match read(&dir.join(FILE)) {
            Ok(last) => {
                self.fall_back(last.clone());
                last
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => defaults.clone(),
            // Unread values may still be good: do not lose them for a bad one.
            Err(e) if !self.bad.is_empty() => {
                self.unsure = Some(format!("the last good settings cannot be read: {e}"));
                return false;
            }
            Err(_) => Good::new(),
        };
        self.good.iter().any(|(name, d)| last.get(name) != Some(d))
    }

    /// For a reader that keeps nothing: say what would stop the next command from keeping
    /// the values in `dir`, as [`lock`] and [`Kept::keep`] would find it.
    pub fn foresee(&mut self, dir: &Path) {
        use rustix::{
            fs::{Access, access},
            io::Errno,
        };
        let file = dir.join(LOCK);
        let lock = match file.symlink_metadata() {
            Ok(m) if m.is_file() => access(&file, Access::WRITE_OK),
            Ok(_) => Err(Errno::INVAL),
            Err(_) => Ok(()),
        };
        self.unsure = match access(dir, Access::WRITE_OK | Access::EXEC_OK) {
            // The next command makes it.
            Err(Errno::NOENT) => None,
            Err(e) => Some(format!("the settings cannot be kept: {e}")),
            Ok(()) if lock.is_err() => Some("the kept settings cannot be locked".into()),
            Ok(()) if dir.join(FILE).symlink_metadata().is_ok_and(|m| m.is_dir()) => {
                Some("the settings cannot be kept: a directory has the file's name".into())
            }
            Ok(()) => None,
        };
    }

    /// Keep in `dir` what is good now, read under its `lock`.
    pub fn keep(&mut self, dir: &Path, _lock: &Lock) {
        let kept = tempfile::NamedTempFile::new_in(dir).and_then(|mut tmp| {
            tmp.write_all(&serde_json::to_vec(&self.good)?)?;
            Ok(tmp.persist(dir.join(FILE))?)
        });
        if let Err(e) = kept {
            self.unsure = Some(format!("the settings cannot be kept: {e}"));
            tracing::warn!("keeping the settings in {}: {e}", dir.display());
        }
    }
}

/// Wait for the lock on the values kept in `dir`. Its holders only read the
/// host file and write the values. `None`: they cannot be kept, as in a
/// confined run, which reads the host file only.
pub fn lock(dir: &Path) -> Option<Lock> {
    let locked = hgl_ai_kit::adaptor::login::private_dir(dir)
        .and_then(|()| session::open_lock(&dir.join(LOCK)))
        .and_then(Lock::wait);
    match locked {
        Ok(lock) => Some(lock),
        Err(e) => {
            if e.kind() != io::ErrorKind::PermissionDenied {
                tracing::warn!("locking the settings in {}: {e}", dir.display());
            }
            None
        }
    }
}

pub fn read(file: &Path) -> io::Result<Good> {
    Ok(serde_json::from_slice(&session::read(
        file,
        session::MAX_TAG,
    )?)?)
}
