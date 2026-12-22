//! `[cap]` of the host file. `cap` has no service to tell it of a change, so a run
//! reads the file again whenever the setting decides something (hgl-ai#3182).
use hgl_ai_kit::settings::{ConfigError, parse_at, parse_duration};
use serde::Deserialize;
use std::io::{self, Read};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::time::Duration;

#[derive(Default, Deserialize)]
struct Settings {
    /// How long a sandboxed macOS command may run without one complete process count
    /// before it is stopped; zero never stops it.
    census_limit: Option<String>,
    /// How many incomplete counts in a row are repeated at once.
    census_retries: Option<u32>,
}

/// The `census_*` settings in force: the last good ones.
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
        let set: Settings = match read_regular(file) {
            Ok(text) => parse_at(&text, file, "cap"),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(Settings::default()),
            Err(source) => Err(ConfigError::Read {
                path: file.clone(),
                source,
            }),
        }
        .map_err(|e| e.to_string())?;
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
