//! `[cap]` of the host file. `cap` has no service to tell it of a change, so a run
//! reads the file again whenever the setting decides something (hgl-ai#3182).
use hgl_ai_kit::settings::{ConfigError, load_from, parse_duration};
use serde::Deserialize;
use std::path::PathBuf;
use std::time::Duration;

#[derive(Default, Deserialize)]
struct Settings {
    census_limit: Option<String>,
}

/// How long a sandboxed macOS command may run without one complete process count
/// before it is stopped.
pub(crate) struct CensusLimit {
    file: Option<PathBuf>,
    /// The last good value; zero never stops the command.
    limit: Duration,
    refused: Option<String>,
}

impl CensusLimit {
    pub fn new(file: Option<PathBuf>) -> Self {
        Self {
            file,
            limit: Duration::from_secs(60),
            refused: None,
        }
    }

    /// The limit in force now. `None` is no limit.
    pub fn read(&mut self) -> Option<Duration> {
        match self.load() {
            Ok(limit) => {
                self.limit = limit;
                self.refused = None;
            }
            Err(why) => self.refused = Some(why),
        }
        (!self.limit.is_zero()).then_some(self.limit)
    }

    fn load(&self) -> Result<Duration, String> {
        let default = Self::new(None).limit;
        let Some(file) = &self.file else {
            return Ok(default);
        };
        let set: Settings = match load_from(file, "cap") {
            Ok(set) => set,
            Err(ConfigError::Read { source, .. })
                if source.kind() == std::io::ErrorKind::NotFound =>
            {
                Settings::default()
            }
            Err(e) => return Err(e.to_string()),
        };
        match set.census_limit {
            None => Ok(default),
            Some(s) => {
                parse_duration(&s).ok_or_else(|| format!("census_limit {s:?}: use 60s, 5m or 0"))
            }
        }
    }

    /// The value in force, for the message of a run that reached it.
    pub fn text(&self) -> String {
        let mut text = format!("[cap] census_limit is {}s", self.limit.as_secs());
        if let Some(why) = &self.refused {
            // Only the first line: the rest of a parse error quotes the file.
            let why = why.lines().next().unwrap_or_default();
            text += &format!(", the last good value; the host file is refused: {why}");
        }
        text
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_changed_limit_holds_at_the_next_count_and_a_bad_one_changes_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("host.toml");
        let mut limit = CensusLimit::new(Some(file.clone()));
        let secs = |n| Some(Duration::from_secs(n));
        // No file and no `[cap]` are the default.
        assert_eq!(limit.read(), secs(60));
        std::fs::write(&file, "[bridge]\n").unwrap();
        assert_eq!(limit.read(), secs(60));
        std::fs::write(&file, "[cap]\ncensus_limit = \"5m\"\n").unwrap();
        assert_eq!(limit.read(), secs(300));
        assert_eq!(limit.text(), "[cap] census_limit is 300s");
        for bad in [
            "census_limit = \"soon\"",
            "census_limit = [",
            "census_limit = 5",
        ] {
            std::fs::write(&file, format!("[cap]\n{bad}\n")).unwrap();
            assert_eq!(limit.read(), secs(300), "{bad}");
            let text = limit.text();
            assert!(text.contains("is 300s, the last good value; the host file is refused: "));
            assert!(!text.contains('\n'), "{text}");
        }
        std::fs::write(&file, "[cap]\ncensus_limit = \"0\"\n").unwrap();
        assert_eq!(limit.read(), None);
        assert_eq!(limit.text(), "[cap] census_limit is 0s");
        std::fs::remove_file(&file).unwrap();
        assert_eq!(limit.read(), secs(60));
    }
}
