//! `[cap]` of the host file. `cap` has no service to tell it of a change, so a run
//! reads the file again whenever the setting decides something (hgl-ai#3182).
#[cfg(any(target_os = "macos", test))]
use hgl_ai_kit::settings::parse_duration;
use hgl_ai_kit::settings::{ConfigError, parse_at};
use serde::{Deserialize, de::DeserializeOwned};
use std::io::{self, Read};
#[cfg(target_os = "linux")]
use std::num::NonZeroU32;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
#[cfg(any(target_os = "macos", test))]
use std::time::Duration;

// Each reader takes its own keys alone, so a bad value of the other's changes nothing.
#[cfg(any(target_os = "macos", test))]
#[derive(Default, Deserialize)]
struct CensusSettings {
    /// How long a sandboxed macOS command may run without one complete process count
    /// before it is stopped; zero never stops it.
    census_limit: Option<String>,
    /// How many incomplete counts in a row are repeated at once.
    census_retries: Option<u32>,
}

#[cfg(target_os = "linux")]
#[derive(Default, Deserialize)]
struct SocketSettings {
    /// How many socket calls of a Linux run with `--sockets` cap holds at once.
    socket_calls: Option<NonZeroU32>,
}

/// The keys of `T` in `[cap]` as the file has them now. No file is an empty one.
pub(crate) fn load<T: Default + DeserializeOwned>(file: Option<&Path>) -> Result<T, String> {
    let Some(file) = file else {
        return Ok(T::default());
    };
    match read_regular(file) {
        Ok(text) => parse_at(&text, file, "cap"),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(T::default()),
        Err(source) => Err(ConfigError::Read {
            path: file.into(),
            source,
        }),
    }
    .map_err(|e| e.to_string())
}

/// What to add to the values in force when the file was refused.
fn last_good(refused: Option<&str>) -> String {
    refused.map_or_else(String::new, |why| {
        // Only the first line: the rest of a parse error quotes the file.
        let why = why.lines().next().unwrap_or_default();
        format!(", the last good values; the host file is refused: {why}")
    })
}

/// The `socket_calls` setting in force: the last good one.
#[cfg(target_os = "linux")]
pub(crate) struct SocketCalls {
    file: Option<PathBuf>,
    limit: u32,
    refused: Option<String>,
}

#[cfg(target_os = "linux")]
impl SocketCalls {
    const DEFAULT: u32 = 128;

    pub fn new(file: Option<PathBuf>) -> Self {
        let mut new = Self {
            file,
            limit: Self::DEFAULT,
            refused: None,
        };
        new.read();
        new
    }

    fn read(&mut self) {
        match load::<SocketSettings>(self.file.as_deref()) {
            Ok(set) => {
                self.limit = set.socket_calls.map_or(Self::DEFAULT, NonZeroU32::get);
                self.refused = None;
            }
            Err(why) => self.refused = Some(why),
        }
    }

    /// Whether one more call may be held beside `held`. Reads the file again only when
    /// the limit it knows is reached: a file read for each call would slow them all.
    pub fn allows(&mut self, held: usize) -> bool {
        if held < self.limit as usize {
            return true;
        }
        self.read();
        held < self.limit as usize
    }

    /// The value in force, for the result of a run that reached it.
    pub fn text(&self) -> String {
        let refused = last_good(self.refused.as_deref());
        format!("[cap] socket_calls is {}{refused}", self.limit)
    }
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
        let set: CensusSettings = load(self.file.as_deref())?;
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
        let refused = last_good(self.refused.as_deref());
        format!("[cap] census_limit is {limit}s, census_retries {retries}{refused}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(target_os = "linux")]
    #[test]
    fn a_changed_socket_limit_holds_once_the_old_one_is_reached() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("host.toml");
        let mut calls = SocketCalls::new(Some(file.clone()));
        assert!(calls.allows(127) && !calls.allows(128));
        assert_eq!(calls.text(), "[cap] socket_calls is 128");
        std::fs::write(&file, "[cap]\nsocket_calls = 200\n").unwrap();
        assert!(calls.allows(128) && !calls.allows(200));
        for bad in ["0", "-1", "\"many\"", "["] {
            std::fs::write(&file, format!("[cap]\nsocket_calls = {bad}\n")).unwrap();
            assert!(calls.allows(199) && !calls.allows(200), "{bad}");
            let text = calls.text();
            let refused = "[cap] socket_calls is 200, the last good values; the host file";
            assert!(text.starts_with(refused) && !text.contains('\n'), "{text}");
        }
        std::fs::write(&file, "[cap]\nsocket_calls = 2\n").unwrap();
        assert!(!calls.allows(200) && !calls.allows(2) && calls.allows(1));
    }

    #[test]
    fn a_bad_value_of_one_reader_leaves_the_others_settings_in_force() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("host.toml");
        let good = "census_limit = \"5m\"\ncensus_retries = 3";
        std::fs::write(&file, format!("[cap]\n{good}\nsocket_calls = 0\n")).unwrap();
        let mut census = Census::new(Some(file.clone()));
        assert_eq!(census.read(), (Some(Duration::from_secs(300)), 3));
        assert_eq!(
            census.text(),
            "[cap] census_limit is 300s, census_retries 3"
        );
        #[cfg(target_os = "linux")]
        for bad in ["census_retries = -1", "census_limit = 5"] {
            std::fs::write(&file, format!("[cap]\n{bad}\nsocket_calls = 2\n")).unwrap();
            let mut calls = SocketCalls::new(Some(file.clone()));
            assert!(calls.allows(1) && !calls.allows(2), "{bad}");
            assert_eq!(calls.text(), "[cap] socket_calls is 2", "{bad}");
        }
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
