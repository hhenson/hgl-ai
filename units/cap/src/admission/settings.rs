//! `[cap]` of the host file for [`admission`](crate::admission): when a cap starts its
//! command (hgl-ai#3177). The same table has keys of others, which are left alone.

use std::io::{self, Read};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};

use hgl_ai_kit::settings::{ConfigError, parse_at, parse_duration};
use serde::Deserialize;

use super::Settings;

/// When a cap starts its command, from v2's `crates/config/src/cap.rs`.
#[derive(Deserialize)]
#[serde(default)]
struct Admission {
    /// GiB all running caps of the host may ask for together.
    total_gib: u32,
    /// GiB of memory that must be available when a cap starts, beside `start_percent` of
    /// its size.
    reserve_gib: u32,
    start_percent: u32,
    /// How long a waiting cap keeps later ones from starting; `0` lets any that fits start.
    block_for: String,
    /// Time between two checks of a waiting cap.
    recheck: String,
    /// How often a waiting cap says what it waits for.
    report_every: String,
    /// How long the last processes of an ended cap may take to exit before its slice is
    /// left to them.
    slice_wait: String,
}

impl Default for Admission {
    fn default() -> Self {
        Self {
            total_gib: 400,
            reserve_gib: 20,
            start_percent: 25,
            block_for: "300s".into(),
            recheck: "2s".into(),
            report_every: "1m".into(),
            slice_wait: "1s".into(),
        }
    }
}

impl Admission {
    fn in_force(&self) -> Result<Settings, String> {
        if self.total_gib == 0 {
            return Err("cap.total_gib must be at least 1".into());
        }
        if self.start_percent > 100 {
            return Err(format!(
                "cap.start_percent {}: at most 100",
                self.start_percent
            ));
        }
        let duration = |key: &str, text: &str, zero: bool| {
            let kind = if zero {
                "duration"
            } else {
                "positive duration"
            };
            parse_duration(text)
                .filter(|d| zero || !d.is_zero())
                .ok_or_else(|| format!("cap.{key} {text:?}: expected a {kind}"))
        };
        Ok(Settings {
            total: u64::from(self.total_gib) << 30,
            reserve: u64::from(self.reserve_gib) << 30,
            start_percent: self.start_percent,
            block_for: duration("block_for", &self.block_for, true)?,
            recheck: duration("recheck", &self.recheck, false)?,
            report_every: duration("report_every", &self.report_every, false)?,
            slice_wait: duration("slice_wait", &self.slice_wait, true)?,
        })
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
        let read = table(file).map(Option::unwrap_or_default);
        match read.and_then(|set: Admission| set.in_force()) {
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

/// A waiting cap reads the file between its checks, so nothing at that path may hold it
/// up: opening a FIFO without a writer would block, and a device may never end.
fn read_regular(path: &Path) -> io::Result<String> {
    let mut file = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK)
        .open(path)?;
    if !file.metadata()?.is_file() {
        return Err(io::Error::other("not a regular file"));
    }
    let mut text = String::new();
    file.read_to_string(&mut text)?;
    Ok(text)
}

/// `[cap]` of `file`; `None` where there is no file.
fn table(file: &Path) -> Result<Option<Admission>, String> {
    match read_regular(file) {
        Ok(text) => parse_at(&text, file, "cap").map(Some),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(source) => Err(ConfigError::Read {
            path: file.to_owned(),
            source,
        }),
    }
    .map_err(|e| e.to_string())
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
        assert_eq!((default.total, default.reserve), (400 * gib, 20 * gib));
        assert_eq!(default.start_percent, 25);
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
            "total_gib = 300\nreserve_gib = 0\nstart_percent = 10\nblock_for = \"0\"\n\
             recheck = \"3s\"\nreport_every = \"4m\"\nslice_wait = \"0s\"",
        );
        let all = Settings {
            total: 300 * gib,
            reserve: 0,
            start_percent: 10,
            block_for: Duration::ZERO,
            recheck: Duration::from_secs(3),
            report_every: Duration::from_secs(240),
            slice_wait: Duration::ZERO,
        };
        assert_eq!(read(), Some(all));
        for (bad, key) in [
            ("total_gib = 0", "total_gib"),
            ("start_percent = 101", "start_percent"),
            ("block_for = \"soon\"", "block_for"),
            ("recheck = \"0s\"", "recheck"),
            ("report_every = \"0\"", "report_every"),
            ("slice_wait = \"1x\"", "slice_wait"),
            ("reserve_gib = -1", "[cap]"),
        ] {
            set(bad);
            assert_eq!(read(), None, "{bad}");
            let why = table(&file)
                .and_then(|set| set.unwrap().in_force())
                .unwrap_err();
            assert!(why.contains(key), "{why}");
        }
        // The lookup fails, which does not say that there is no file.
        assert_eq!(host_settings(Some(file.join("host.toml"))).1(), None);
        assert_eq!(host_settings(None).1(), Some(default));
    }
}
