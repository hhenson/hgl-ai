//! `[cap]` of the host file. `cap` has no service to tell it of a change, so a run
//! reads the file again whenever the setting decides something (hgl-ai#3182): the
//! `census_*` keys on macOS, the others, for when a cap starts, on Linux (hgl-ai#3177).
use hgl_ai_kit::settings::{ConfigError, parse_at, parse_duration};
use serde::{Deserialize, de::DeserializeOwned};
use std::io::{self, Read};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
#[cfg(any(target_os = "macos", test))]
use std::time::Duration;

#[cfg(any(target_os = "macos", test))]
#[derive(Default, Deserialize)]
struct Settings {
    /// How long a sandboxed macOS command may run without one complete process count
    /// before it is stopped; zero never stops it.
    census_limit: Option<String>,
    /// How many incomplete counts in a row are repeated at once.
    census_retries: Option<u32>,
}

/// When a cap starts its command, from v2's `crates/config/src/cap.rs`.
#[cfg(target_os = "linux")]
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

#[cfg(target_os = "linux")]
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

#[cfg(target_os = "linux")]
impl Admission {
    fn in_force(&self) -> Result<crate::admission::Settings, String> {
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
        Ok(crate::admission::Settings {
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
/// [`Host::native`](crate::admission::Host::native). A file that cannot be read, or has a
/// bad value, gives none, and the reader says so once: caps work without the rest of it.
#[cfg(target_os = "linux")]
pub fn admission(
    file: Option<PathBuf>,
) -> (
    crate::admission::Settings,
    impl Fn() -> Option<crate::admission::Settings>,
) {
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

/// The `census_*` settings in force: the last good ones.
#[cfg(any(target_os = "macos", test))]
pub(crate) struct Census {
    file: Option<PathBuf>,
    limit: Duration,
    retries: u32,
    refused: Option<String>,
}

/// The watchdog reads the file between its counts, so nothing at that path may hold it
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
fn table<T: DeserializeOwned>(file: &Path) -> Result<Option<T>, String> {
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

#[cfg(any(target_os = "macos", test))]
impl Census {
    pub fn new(file: Option<PathBuf>) -> Self {
        Self {
            file,
            limit: Duration::from_secs(60),
            retries: 8,
            refused: None,
        }
    }

    /// The limit (`None` is no limit) and the retries in force now.
    pub fn read(&mut self) -> (Option<Duration>, u32) {
        match self.load() {
            Ok((limit, retries)) => {
                self.limit = limit;
                self.retries = retries;
                self.refused = None;
            }
            Err(why) => self.refused = Some(why),
        }
        let limit = (!self.limit.is_zero()).then_some(self.limit);
        (limit, self.retries)
    }

    fn load(&self) -> Result<(Duration, u32), String> {
        let default = Self::new(None);
        let Some(file) = &self.file else {
            return Ok((default.limit, default.retries));
        };
        let set: Settings = table(file)?.unwrap_or_default();
        let limit = match set.census_limit {
            None => default.limit,
            Some(s) => {
                parse_duration(&s).ok_or_else(|| format!("census_limit {s:?}: use 60s, 5m or 0"))?
            }
        };
        Ok((limit, set.census_retries.unwrap_or(default.retries)))
    }

    /// The values in force, for the message of a run that reached it.
    pub fn text(&self) -> String {
        let (limit, retries) = (self.limit.as_secs(), self.retries);
        let mut text = format!("[cap] census_limit is {limit}s, census_retries {retries}");
        if let Some(why) = &self.refused {
            // Only the first line: the rest of a parse error quotes the file.
            let why = why.lines().next().unwrap_or_default();
            text += &format!(", the last good values; the host file is refused: {why}");
        }
        text
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(target_os = "linux")]
    #[test]
    fn admission_settings_are_read_again_and_a_bad_file_gives_none() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("host.toml");
        let (default, read) = admission(Some(file.clone()));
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
        let total = crate::admission::Settings {
            total: 300 * gib,
            ..default
        };
        assert_eq!(read(), Some(total));
        set(
            "total_gib = 300\nreserve_gib = 0\nstart_percent = 10\nblock_for = \"0\"\n\
             recheck = \"3s\"\nreport_every = \"4m\"\nslice_wait = \"0s\"",
        );
        let all = crate::admission::Settings {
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
                .and_then(|set: Option<Admission>| set.unwrap().in_force())
                .unwrap_err();
            assert!(why.contains(key), "{why}");
        }
        // The lookup fails, which does not say that there is no file.
        assert_eq!(admission(Some(file.join("host.toml"))).1(), None);
        assert_eq!(admission(None).1(), Some(default));
    }

    #[test]
    fn changed_settings_hold_at_the_next_count_and_bad_ones_change_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("host.toml");
        let mut census = Census::new(Some(file.clone()));
        let default = (Some(Duration::from_secs(60)), 8);
        let changed = (Some(Duration::from_secs(300)), 3);
        // No file and no `[cap]` are the defaults.
        assert_eq!(census.read(), default);
        std::fs::write(&file, "[bridge]\n").unwrap();
        assert_eq!(census.read(), default);
        let good = "census_limit = \"5m\"\ncensus_retries = 3";
        std::fs::write(&file, format!("[cap]\n{good}\n")).unwrap();
        assert_eq!(census.read(), changed);
        let shown = "[cap] census_limit is 300s, census_retries 3";
        assert_eq!(census.text(), shown);
        for bad in [
            "census_limit = \"soon\"",
            "census_limit = [",
            "census_limit = 5",
            "census_retries = -1",
        ] {
            std::fs::write(&file, format!("[cap]\n{bad}\n")).unwrap();
            assert_eq!(census.read(), changed, "{bad}");
            let text = census.text();
            let refused = format!("{shown}, the last good values; the host file is refused: ");
            assert!(text.starts_with(&refused) && !text.contains('\n'), "{text}");
        }
        // Without a writer, a plain open of a FIFO would never return.
        std::fs::remove_file(&file).unwrap();
        let path = std::ffi::CString::new(file.to_str().unwrap()).unwrap();
        // SAFETY: mkfifo reads one live NUL-terminated path.
        assert_eq!(unsafe { libc::mkfifo(path.as_ptr(), 0o600) }, 0);
        assert_eq!(census.read(), changed);
        assert!(census.text().contains("the host file is refused: "));
        std::fs::remove_file(&file).unwrap();
        std::fs::write(&file, "[cap]\ncensus_limit = \"0\"\ncensus_retries = 0\n").unwrap();
        assert_eq!(census.read(), (None, 0));
        std::fs::remove_file(&file).unwrap();
        assert_eq!(census.read(), default);
    }
}
