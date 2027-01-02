//! `[cap]` of the host file for [`host`](crate::host): when a cap starts its
//! command (hgl-ai#3177). The same table has keys of others, which are left alone.

use std::path::{Path, PathBuf};

use hgl_ai_kit::settings::parse_duration;
use serde::Deserialize;

use super::{
    Count, DEFAULT_ALONE_PERCENT, DEFAULT_GROWTH_LARGEST_PERCENT, DEFAULT_GROWTH_PERCENT,
    DEFAULT_HELD_STEP_MIB, DEFAULT_SMALL_MIB, Settings,
};
use crate::settings::load;

/// When a cap starts its command, from v2's `crates/config/src/cap.rs`.
#[derive(Deserialize)]
#[serde(default)]
struct Admission {
    /// How running shares count: `"size"` (legacy) or `"held"` (section 2).
    count: String,
    /// GiB all running caps of the host may hold together, each counted at
    /// `count_percent` of its size under `count = "size"`, or as a ceiling under `"held"`.
    total_gib: u32,
    count_percent: u32,
    /// GiB of memory that must be available when a cap starts, beside `start_percent` of
    /// its size (`"size"`) or held-back growth plus expectation (`"held"`).
    reserve_gib: u32,
    start_percent: u32,
    /// Share of all running caps' remaining growth held back (`"held"`).
    growth_percent: u32,
    /// Minimum share of the largest running cap's remaining growth held back (`"held"`).
    growth_largest_percent: u32,
    /// Expectation ceiling in MiB that skips the wait line (`"held"`; `0` disables).
    small_mib: u32,
    /// Share of expectation available (beyond `reserve_gib`) to start alone (`"held"`).
    alone_percent: u32,
    /// How long a cap waits alone for available memory before ending 125 (`"held"`).
    alone_wait: String,
    /// How long a waiting cap keeps later ones from starting; `0` lets any that fits start.
    block_for: String,
    /// Time between two checks of a waiting cap.
    recheck: String,
    /// How often a waiting cap says what it waits for.
    report_every: String,
    /// How long the last processes of an ended cap may take to exit before its slice is
    /// left to them.
    slice_wait: String,
    /// MiB held memory must move before a running share updates its name.
    held_step_mib: u32,
}

impl Default for Admission {
    fn default() -> Self {
        Self {
            count: Count::Size.as_str().into(),
            total_gib: 400,
            count_percent: 40,
            reserve_gib: 20,
            start_percent: 25,
            growth_percent: DEFAULT_GROWTH_PERCENT,
            growth_largest_percent: DEFAULT_GROWTH_LARGEST_PERCENT,
            small_mib: DEFAULT_SMALL_MIB,
            alone_percent: DEFAULT_ALONE_PERCENT,
            alone_wait: "30m".into(),
            block_for: "300s".into(),
            recheck: "2s".into(),
            report_every: "1m".into(),
            slice_wait: "1s".into(),
            held_step_mib: DEFAULT_HELD_STEP_MIB,
        }
    }
}

impl Admission {
    fn in_force(&self) -> Result<Settings, String> {
        let count = Count::parse(&self.count)?;
        if self.total_gib == 0 {
            return Err("cap.total_gib must be at least 1".into());
        }
        if !(1..=100).contains(&self.count_percent) {
            return Err("cap.count_percent must be from 1 to 100".into());
        }
        if self.start_percent > 100 {
            return Err("cap.start_percent must be at most 100".into());
        }
        if self.growth_percent > 100 {
            return Err("cap.growth_percent must be at most 100".into());
        }
        if self.growth_largest_percent > 100 {
            return Err("cap.growth_largest_percent must be at most 100".into());
        }
        if !(1..=100).contains(&self.alone_percent) {
            return Err("cap.alone_percent must be from 1 to 100".into());
        }
        if self.held_step_mib == 0 {
            return Err("cap.held_step_mib must be at least 1".into());
        }
        let duration = |key: &str, text: &str, zero: bool| {
            let kind = if zero {
                "duration"
            } else {
                "positive duration"
            };
            parse_duration(text)
                .filter(|d| zero || !d.is_zero())
                .ok_or_else(|| format!("cap.{key}: expected a {kind}"))
        };
        Ok(Settings {
            count,
            total: u64::from(self.total_gib) << 30,
            count_percent: self.count_percent,
            reserve: u64::from(self.reserve_gib) << 30,
            start_percent: self.start_percent,
            growth_percent: self.growth_percent,
            growth_largest_percent: self.growth_largest_percent,
            small: u64::from(self.small_mib) << 20,
            alone_percent: self.alone_percent,
            alone_wait: duration("alone_wait", &self.alone_wait, false)?,
            block_for: duration("block_for", &self.block_for, true)?,
            recheck: duration("recheck", &self.recheck, false)?,
            report_every: duration("report_every", &self.report_every, false)?,
            slice_wait: duration("slice_wait", &self.slice_wait, true)?,
            held_step: u64::from(self.held_step_mib) << 20,
        })
    }
}

/// Load admission `[cap]` settings from `file` using the same rules as [`host_settings`],
/// without printing to stderr.
pub(crate) fn inspect_settings(file: Option<&Path>) -> Result<Settings, String> {
    let Some(file) = file else {
        return Ok(Admission::default().in_force().expect("good defaults"));
    };
    load(Some(file)).and_then(|set: Admission| set.in_force())
}

#[cfg(any(target_os = "macos", test))]
#[derive(Default, Deserialize)]
struct SharesDirRaw {
    /// Directory for lock-file admission shares on macOS; unset disables admission there.
    shares_dir: Option<PathBuf>,
}

/// Outcome of reading `[cap] shares_dir` from the host file.
#[cfg(any(target_os = "macos", test))]
#[derive(Debug, PartialEq, Eq)]
pub enum SharesDir {
    /// Host file existed, was read, and `cap.shares_dir` is set to this absolute path.
    Set(PathBuf),
    /// Host file existed, was read, and `cap.shares_dir` is unset.
    Unset,
    /// Host file path was absent (`None` or `NotFound`).
    Missing,
    /// Reading the host file failed with `PermissionDenied`.
    Denied(String),
    /// Host file was unreadable (other than `NotFound`/`PermissionDenied`) or invalid.
    Invalid(String),
}

/// Read `cap.shares_dir` from `file`, ignoring unrelated `[cap]` keys.
#[cfg(any(target_os = "macos", test))]
pub fn shares_dir(file: Option<&Path>) -> SharesDir {
    let Some(file) = file else {
        return SharesDir::Missing;
    };
    let text = match crate::settings::read_regular(file) {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return SharesDir::Missing,
        Err(source) => {
            let denied = source.kind() == std::io::ErrorKind::PermissionDenied;
            let message = hgl_ai_kit::settings::ConfigError::Read {
                path: file.into(),
                source,
            }
            .to_string();
            return if denied {
                SharesDir::Denied(message)
            } else {
                SharesDir::Invalid(message)
            };
        }
    };
    let set: SharesDirRaw = match hgl_ai_kit::settings::parse_at(&text, file, "cap") {
        Ok(set) => set,
        Err(e) => return SharesDir::Invalid(e.to_string()),
    };
    match set.shares_dir {
        Some(path) if path.is_absolute() => SharesDir::Set(path),
        Some(_) => SharesDir::Invalid("cap.shares_dir must be an absolute path".into()),
        None => SharesDir::Unset,
    }
}

/// What holds where the host file says nothing, and a reader of the file for
/// [`Host::native`](super::Host::native). A file that cannot be read, or has a
/// bad value, gives none, and the reader says so once: caps work without the rest of it.
pub fn host_settings(file: Option<PathBuf>) -> (Settings, impl Fn() -> Option<Settings>) {
    let default = Admission::default().in_force().expect("good defaults");
    let told = std::cell::Cell::new(false);
    let read = move || {
        let Some(file) = &file else {
            return Some(default);
        };
        match load(Some(file)).and_then(|set: Admission| set.in_force()) {
            Ok(settings) => {
                told.set(false);
                Some(settings)
            }
            Err(why) => {
                if !told.replace(true) {
                    eprintln!(
                        "{}: {}: {}; the last good [cap] settings hold, else the defaults",
                        crate::PREFIX,
                        file.display(),
                        why.escape_debug()
                    );
                }
                None
            }
        }
    };
    (default, read)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn the_settings_are_read_again_and_a_bad_file_gives_none() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("host.toml");
        let (default, read) = host_settings(Some(file.clone()));
        let gib = 1 << 30;
        let mib = 1 << 20;
        assert_eq!(default.count, Count::Size);
        assert_eq!((default.total, default.reserve), (400 * gib, 20 * gib));
        assert_eq!((default.count_percent, default.start_percent), (40, 25));
        assert_eq!(
            (default.growth_percent, default.growth_largest_percent),
            (25, 100)
        );
        assert_eq!(default.small, 1024 * mib);
        assert_eq!(default.alone_percent, 50);
        assert_eq!(default.alone_wait, Duration::from_secs(1800));
        assert_eq!(default.block_for, Duration::from_secs(300));
        // No file and no `[cap]` are the defaults, and so is each absent key.
        assert_eq!(read(), Some(default));
        std::fs::write(&file, "[bridge]\n").unwrap();
        assert_eq!(read(), Some(default));
        let set = |line: &str| std::fs::write(&file, format!("[cap]\n{line}\n")).unwrap();
        // The keys of macOS are in the same table.
        set("census_retries = 3\ntotal_gib = 300");
        let total = Settings {
            total: 300 * gib,
            ..default
        };
        assert_eq!(read(), Some(total));
        set(
            "count = \"held\"\ntotal_gib = 300\ncount_percent = 60\nreserve_gib = 0\n\
             start_percent = 10\ngrowth_percent = 30\ngrowth_largest_percent = 80\n\
             small_mib = 0\nalone_percent = 75\nalone_wait = \"15m\"\n\
             block_for = \"0\"\nrecheck = \"3s\"\nreport_every = \"4m\"\n\
             slice_wait = \"0s\"\nheld_step_mib = 128",
        );
        let all = Settings {
            count: Count::Held,
            total: 300 * gib,
            count_percent: 60,
            reserve: 0,
            start_percent: 10,
            growth_percent: 30,
            growth_largest_percent: 80,
            small: 0,
            alone_percent: 75,
            alone_wait: Duration::from_secs(900),
            block_for: Duration::ZERO,
            recheck: Duration::from_secs(3),
            report_every: Duration::from_secs(240),
            slice_wait: Duration::ZERO,
            held_step: 128 * mib,
        };
        assert_eq!(read(), Some(all));
        for (bad, key) in [
            ("count = \"secret-mode\"", "count"),
            ("total_gib = 0", "total_gib"),
            ("count_percent = 0", "count_percent"),
            ("count_percent = 101", "count_percent"),
            ("start_percent = 101", "start_percent"),
            ("growth_percent = 101", "growth_percent"),
            ("growth_largest_percent = 101", "growth_largest_percent"),
            ("alone_percent = 0", "alone_percent"),
            ("alone_percent = 101", "alone_percent"),
            ("alone_wait = \"0s\"", "alone_wait"),
            ("alone_wait = \"soon\"", "alone_wait"),
            ("block_for = \"soon\"", "block_for"),
            ("recheck = \"0s\"", "recheck"),
            ("report_every = \"0\"", "report_every"),
            ("slice_wait = \"1x\"", "slice_wait"),
            ("held_step_mib = 0", "held_step_mib"),
            ("reserve_gib = -1", "[cap]"),
            ("small_mib = -1", "[cap]"),
        ] {
            set(bad);
            assert_eq!(read(), None, "{bad}");
            let why = load(Some(&file))
                .and_then(|set: Admission| set.in_force())
                .unwrap_err();
            assert!(why.contains(key), "{why}");
            // It never repeats the value, which may be anything.
            let why = why.replace(&file.display().to_string(), "");
            for value in ["secret-mode", "soon", "0s", "1x", "101"] {
                assert!(!why.contains(value), "{why}");
            }
        }
        // The lookup fails, which does not say that there is no file.
        assert_eq!(host_settings(Some(file.join("host.toml"))).1(), None);
        assert_eq!(host_settings(None).1(), Some(default));
    }

    #[test]
    fn shares_dir_is_an_absolute_path_or_none() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("host.toml");
        assert_eq!(shares_dir(None), SharesDir::Missing);
        assert_eq!(shares_dir(Some(&file)), SharesDir::Missing);
        std::fs::write(&file, "[bridge]\n").unwrap();
        assert_eq!(shares_dir(Some(&file)), SharesDir::Unset);
        // Unrelated bad keys in [cap] do not affect shares_dir.
        std::fs::write(
            &file,
            "[cap]\nshares_dir = \"/var/run/cap-shares\"\nsocket_calls = 0\n",
        )
        .unwrap();
        assert_eq!(
            shares_dir(Some(&file)),
            SharesDir::Set(PathBuf::from("/var/run/cap-shares"))
        );
        for bad in ["\"relative\"", "\"\"", "5", "["] {
            std::fs::write(&file, format!("[cap]\nshares_dir = {bad}\n")).unwrap();
            assert!(
                matches!(shares_dir(Some(&file)), SharesDir::Invalid(_)),
                "{bad}"
            );
        }
    }
}
