//! The last good value of a setting, in force while the host file has a bad one
//! (owner, 2026-12-22). Every command is a process of its own, so a file beside
//! the logins keeps them. A confined run cannot read that: `where` copies them
//! into its binding.
use super::session;
use serde_json::Value;
use std::{
    collections::BTreeMap,
    io::{self, Write as _},
    path::Path,
    time::{Duration, Instant},
};

/// No account's name begins with a dot.
pub const FILE: &str = ".hgl-settings.json";

/// Good durations by their setting's name.
pub type Good = BTreeMap<String, Duration>;

/// The settings with a last good value: what the host file has now, or had.
#[derive(Debug, Clone, Default)]
pub struct Kept {
    good: Good,
    /// Why the host file's value is not used, by the setting's name.
    bad: BTreeMap<&'static str, String>,
}

/// Whether a wait of this length has an end.
fn usable(d: &Duration) -> bool {
    Instant::now().checked_add(*d).is_some()
}

impl Kept {
    /// Take the host file's value of `name`: anything but a duration is bad.
    pub fn set(&mut self, name: &'static str, value: Option<&Value>, default: Duration) {
        let parsed = match value {
            None => Some(default),
            Some(Value::String(s)) => hgl_ai_kit::settings::parse_duration(s),
            Some(v) => hgl_ai_kit::settings::parse_duration(&v.to_string()),
        };
        match parsed.filter(usable) {
            Some(d) => {
                self.good.insert(name.into(), d);
            }
            None => {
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

    /// Fall back on the values kept in `dir`, and keep there what is good now.
    /// `defaults` needs no file: a bad value without a last one gives those.
    pub fn keep(&mut self, dir: &Path, defaults: &Good) {
        let file = dir.join(FILE);
        let last = match read(&file) {
            Ok(last) => {
                self.fall_back(last.clone());
                last
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => defaults.clone(),
            // Unread values may still be good: do not lose them for a bad one.
            Err(_) if !self.bad.is_empty() => return,
            Err(_) => Good::new(),
        };
        if self.good.iter().all(|(name, d)| last.get(name) == Some(d)) {
            return;
        }
        // A confined run reads the host file only, and has nothing to keep.
        if let Err(e) = write(dir, &self.good)
            && e.kind() != io::ErrorKind::PermissionDenied
        {
            tracing::warn!("keeping the settings in {}: {e}", file.display());
        }
    }
}

pub fn read(file: &Path) -> io::Result<Good> {
    Ok(serde_json::from_slice(&session::read(
        file,
        session::MAX_TAG,
    )?)?)
}

fn write(dir: &Path, good: &Good) -> io::Result<()> {
    hgl_ai_kit::adaptor::login::private_dir(dir)?;
    let mut tmp = tempfile::NamedTempFile::new_in(dir)?;
    tmp.write_all(&serde_json::to_vec(good)?)?;
    tmp.persist(dir.join(FILE))?;
    Ok(())
}
