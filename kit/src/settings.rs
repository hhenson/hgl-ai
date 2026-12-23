//! A unit's settings: its own table, `[<unit>]`, of v3's host file and no other.
//!
//! The host file is a file of its own, `hgl-ai/host.toml` in the account's configuration
//! directory, or `HGL_AI_HOST_FILE`: v2's `config.toml` refuses a key it does not know.
//! The loading is v2's (`crates/config/src/lib.rs`): one read, one parse, the path in
//! every error.

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::time::Duration;

use serde::Deserialize;
use serde::de::DeserializeOwned;

/// Names the host file in place of the default.
pub const HOST_FILE_ENV: &str = "HGL_AI_HOST_FILE";

#[derive(Debug, thiserror::Error)]
pub enum ConfigError {
    #[error("reading {path}: {source}")]
    Read {
        path: PathBuf,
        source: std::io::Error,
    },
    #[error("parsing {path}: {source}")]
    Parse {
        path: PathBuf,
        source: Box<toml::de::Error>,
    },
    #[error("[{unit}] of {path}: {source}")]
    Table {
        unit: String,
        path: PathBuf,
        source: Box<toml::de::Error>,
    },
    #[error("invalid settings: {0}")]
    Invalid(String),
    #[error("no home directory")]
    NoHome,
}

pub type Result<T> = std::result::Result<T, ConfigError>;

/// The host file: `HGL_AI_HOST_FILE`, else `host.toml` in the directory `hgl-ai` of
/// `$XDG_CONFIG_HOME` where that is absolute, else of `$HOME`'s `.config`.
pub fn default_path() -> Result<PathBuf> {
    host_file_from(|key| std::env::var_os(key))
}

pub fn host_file_from(var: impl Fn(&str) -> Option<OsString>) -> Result<PathBuf> {
    let set = |key| var(key).filter(|v| !v.is_empty()).map(PathBuf::from);
    if let Some(p) = set(HOST_FILE_ENV) {
        return Ok(p);
    }
    let config = match set("XDG_CONFIG_HOME").filter(|p| p.is_absolute()) {
        Some(p) => p,
        None => set("HOME").ok_or(ConfigError::NoHome)?.join(".config"),
    };
    Ok(config.join("hgl-ai").join("host.toml"))
}

static NAMED: OnceLock<PathBuf> = OnceLock::new();

/// Keep the host file that the process's command line names; the first one stays.
pub(crate) fn name_process_path(path: &Path) {
    let _ = NAMED.set(path.to_owned());
}

/// The host file of this process: the one its command line named (`--host-file`), else
/// [`default_path`].
pub fn process_path() -> Result<PathBuf> {
    NAMED.get().map_or_else(default_path, |p| Ok(p.clone()))
}

/// Read `[<unit>]` of the host file. A missing table is an empty one: the unit's own
/// defaults decide.
pub fn load<T: DeserializeOwned>(unit: &str) -> Result<T> {
    load_from(&default_path()?, unit)
}

pub fn load_from<T: DeserializeOwned>(path: &Path, unit: &str) -> Result<T> {
    let text = std::fs::read_to_string(path).map_err(|source| ConfigError::Read {
        path: path.into(),
        source,
    })?;
    parse_at(&text, path, unit)
}

/// Parse the host file's text and take `[<unit>]` alone.
pub fn parse_at<T: DeserializeOwned>(text: &str, path: &Path, unit: &str) -> Result<T> {
    let mut table: toml::Table = toml::from_str(text).map_err(|source| ConfigError::Parse {
        path: path.into(),
        source: Box::new(source),
    })?;
    let own = match table.remove(unit) {
        Some(toml::Value::Table(t)) => t,
        Some(_) => {
            return Err(ConfigError::Invalid(format!(
                "[{unit}] of {} is not a table",
                path.display()
            )));
        }
        None => toml::Table::new(),
    };
    own.try_into().map_err(|source| ConfigError::Table {
        unit: unit.to_owned(),
        path: path.into(),
        source: Box::new(source),
    })
}

/// The table of the host file that the kit of every unit reads.
const TABLE: &str = "kit";

/// A wait of `[kit]` of the host file, such as `alive_every`, read again at each use. A bad
/// value keeps the last good one.
pub(crate) struct Every {
    file: Option<PathBuf>,
    key: &'static str,
    /// In seconds, where the file does not say.
    default: u64,
    most: u64,
    /// In force.
    pub(crate) secs: u64,
}

impl Every {
    pub(crate) fn new(file: Option<PathBuf>, key: &'static str, default: u64, most: u64) -> Self {
        Self {
            file,
            key,
            default,
            most,
            secs: default,
        }
    }

    /// Why the file's value is not in force. It names the key and never the value.
    pub(crate) fn reread(&mut self) -> Option<String> {
        match self.read() {
            Ok(secs) => {
                self.secs = secs;
                None
            }
            Err(why) => Some(format!("{why}; in force: {}s", self.secs)),
        }
    }

    /// Other keys of the table are not refused: units with newer kits read the same file.
    fn read(&self) -> std::result::Result<u64, String> {
        let Some(file) = &self.file else {
            return Ok(self.default);
        };
        let table: toml::Table = match load_from(file, TABLE) {
            Ok(table) => table,
            Err(ConfigError::Read { source, .. })
                if source.kind() == std::io::ErrorKind::NotFound =>
            {
                return Ok(self.default);
            }
            // The errors' own texts quote the file.
            Err(ConfigError::Read { source, .. }) => {
                return Err(format!("the host file cannot be read: {}", source.kind()));
            }
            Err(ConfigError::Parse { .. }) => return Err("the host file is not TOML".into()),
            Err(_) => return Err("[kit] of the host file is not a table".into()),
        };
        let Some(value) = table.get(self.key) else {
            return Ok(self.default);
        };
        let secs = value.as_str().and_then(parse_duration);
        secs.map(|d| d.as_secs())
            .filter(|s| (1..=self.most).contains(s))
            .ok_or_else(|| {
                let (key, most) = (self.key, self.most);
                format!("[kit] {key} is not a duration from 1s to {most}s")
            })
    }
}

/// How a service reaches the hub: `[<unit>.hub]`, which install writes.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HubSettings {
    pub url: String,
    /// The identity's NKey seed file; `~/` is the home directory.
    pub credential: String,
}

impl HubSettings {
    pub fn credential_path(&self) -> Result<PathBuf> {
        expand(&self.credential)
    }
}

fn home() -> Result<PathBuf> {
    std::env::var_os("HOME")
        .filter(|h| !h.is_empty())
        .map(PathBuf::from)
        .ok_or(ConfigError::NoHome)
}

/// Expand a leading `~/` (or a lone `~`) to `$HOME`.
pub fn expand(p: &str) -> Result<PathBuf> {
    if p == "~" {
        return home();
    }
    match p.strip_prefix("~/") {
        Some(rest) => Ok(home()?.join(rest)),
        None => Ok(PathBuf::from(p)),
    }
}

/// `30s`, `90m`, `2h`, `3d`; a bare number is seconds. v2's, with its `durations` test.
pub fn parse_duration(s: &str) -> Option<Duration> {
    let s = s.trim();
    let (num, unit) = s.split_at(s.find(|c: char| !c.is_ascii_digit()).unwrap_or(s.len()));
    let n: u64 = num.parse().ok()?;
    let mult = match unit {
        "" | "s" => 1,
        "m" => 60,
        "h" => 3600,
        "d" => 86400,
        _ => return None,
    };
    Some(Duration::from_secs(n.checked_mul(mult)?))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Debug, Default, Deserialize, PartialEq)]
    #[serde(deny_unknown_fields)]
    struct Sample {
        #[serde(default)]
        greeting: String,
        hub: Option<HubSettings>,
    }

    const FILE: &str = r#"
[sample]
greeting = "hello"
hub = { url = "nats://hub:4222", credential = "~/.config/hgl-ai/sample.nk" }

[other]
anything = ["is", "not", "read"]
"#;

    #[test]
    fn reads_its_own_table_and_no_other() {
        let s: Sample = parse_at(FILE, Path::new("host.toml"), "sample").unwrap();
        assert_eq!(s.greeting, "hello");
        assert_eq!(s.hub.unwrap().url, "nats://hub:4222");
        let none: Sample = parse_at(FILE, Path::new("host.toml"), "absent").unwrap();
        assert_eq!(none, Sample::default());
    }

    #[test]
    fn an_unknown_key_in_its_table_names_the_file() {
        let e = parse_at::<Sample>("[sample]\ngreting = 1\n", Path::new("h.toml"), "sample")
            .unwrap_err()
            .to_string();
        assert!(e.starts_with("[sample] of h.toml"), "{e}");
        assert!(parse_at::<Sample>("sample = 1", Path::new("h.toml"), "sample").is_err());
        assert!(parse_at::<Sample>("[x", Path::new("h.toml"), "sample").is_err());
    }

    #[test]
    fn the_host_file() {
        let env = |pairs: &'static [(&str, &str)]| {
            move |k: &str| {
                pairs
                    .iter()
                    .find(|(n, _)| *n == k)
                    .map(|(_, v)| OsString::from(v))
            }
        };
        let p = |pairs| host_file_from(env(pairs)).unwrap();
        assert_eq!(
            p(&[("HOME", "/h")]),
            Path::new("/h/.config/hgl-ai/host.toml")
        );
        assert_eq!(
            p(&[("HOME", "/h"), ("XDG_CONFIG_HOME", "/x")]),
            Path::new("/x/hgl-ai/host.toml")
        );
        assert_eq!(
            p(&[("HOME", "/h"), ("XDG_CONFIG_HOME", "rel")]),
            Path::new("/h/.config/hgl-ai/host.toml")
        );
        assert_eq!(p(&[(HOST_FILE_ENV, "/f.toml")]), Path::new("/f.toml"));
        assert!(host_file_from(env(&[])).is_err());
    }

    #[test]
    fn durations() {
        assert_eq!(parse_duration("3d"), Some(Duration::from_secs(259200)));
        assert_eq!(parse_duration("90m"), Some(Duration::from_secs(5400)));
        assert_eq!(parse_duration("45"), Some(Duration::from_secs(45)));
        assert_eq!(parse_duration("2w"), None);
        assert_eq!(parse_duration(""), None);
    }
}
