//! A unit's settings: its own table, `[<unit>]`, of v3's host file and no other.
//!
//! The host file is a file of its own, `hgl-ai/host.toml` in the account's configuration
//! directory, or `HGL_AI_HOST_FILE`: v2's `config.toml` refuses a key it does not know.
//! The loading is v2's (`crates/config/src/lib.rs`): one read, one parse, the path in
//! every error.

use std::ffi::OsString;
use std::ops::RangeInclusive;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::time::Duration;

mod timing;
pub use timing::Timing;
pub(crate) use timing::{RULES as TIMING_RULES, SERVICE_TIMING};

use serde::Deserialize;
use serde::de::DeserializeOwned;

/// Names the host file in place of the default.
pub const HOST_FILE_ENV: &str = "HGL_AI_HOST_FILE";

/// A settings error names the path, the kind of fault and, for the file's syntax, the line
/// and column. Discard the parser's error, which can hold the whole file. For a unit's
/// own table the key at fault may be named, never its value.
#[derive(Debug)]
pub enum ConfigError {
    Read {
        path: PathBuf,
        source: std::io::Error,
    },
    Parse {
        path: PathBuf,
        fault: &'static str,
        /// Line and column, from 1; none where the parser gave no position.
        at: Option<(usize, usize)>,
    },
    Table {
        unit: String,
        path: PathBuf,
        /// The kind of fault, with the key where it is known.
        fault: String,
    },
    Invalid(String),
    NoHome,
}

impl std::fmt::Display for ConfigError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Read { path, source } => write!(f, "reading {}: {source}", path.display()),
            Self::Parse { path, fault, at } => {
                write!(f, "parsing {}: {fault}", path.display())?;
                match at {
                    Some((line, column)) => write!(f, " at line {line}, column {column}"),
                    None => Ok(()),
                }
            }
            Self::Table { unit, path, fault } => {
                write!(f, "[{unit}] of {}: {fault}", path.display())
            }
            Self::Invalid(why) => write!(f, "invalid settings: {why}"),
            Self::NoHome => f.write_str("no home directory"),
        }
    }
}

impl std::error::Error for ConfigError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Read { source, .. } => Some(source),
            _ => None,
        }
    }
}

/// The kind of a syntax fault from the parser's message, in words of ours.
fn parse_kind(message: &str) -> &'static str {
    if message.starts_with("duplicate key") {
        "duplicate key"
    } else if message.contains("string") || message.contains("escape") {
        "invalid string"
    } else if ["number", "integer", "float"]
        .iter()
        .any(|w| message.contains(w))
    {
        "invalid number"
    } else if message.starts_with("invalid") {
        "invalid value"
    } else {
        "not valid TOML"
    }
}

/// Line and column, from 1, of byte `at` of `text`; the column counts characters.
fn position(text: &str, at: usize) -> (usize, usize) {
    let mut at = at.min(text.len());
    while !text.is_char_boundary(at) {
        at -= 1;
    }
    let before = &text[..at];
    let line = before.matches('\n').count() + 1;
    let start = before.rfind('\n').map_or(0, |i| i + 1);
    (line, before[start..].chars().count() + 1)
}

/// A name of plain characters: all that is taken from the parser's text.
fn plain(key: &str, most: usize, dots: bool) -> Option<&str> {
    let ok = |c: char| c.is_ascii_alphanumeric() || c == '_' || c == '-' || (dots && c == '.');
    (!key.is_empty() && key.len() <= most && key.chars().all(ok)).then_some(key)
}

/// The fault of a unit's own table, in words of ours. The `toml` error's text can hold the
/// value, so the only things taken from it are a key, in the plain form that serde quotes
/// it, and the path that it ends with (``in `a.b` ``).
pub(crate) fn table_fault(error: &toml::de::Error) -> String {
    let message = error.message();
    let quoted = |after: &str| {
        let key = message.strip_prefix(after)?.strip_prefix('`')?;
        plain(key.split('`').next()?, 64, false)
    };
    let kind = if let Some(key) = quoted("unknown field ") {
        format!("unknown key `{key}`")
    } else if let Some(key) = quoted("missing field ") {
        format!("missing key `{key}`")
    } else if let Some(key) = quoted("duplicate field ") {
        format!("duplicate key `{key}`")
    } else if message.starts_with("invalid type") {
        "a value of the wrong type".to_owned()
    } else if message.starts_with("invalid value") || message.starts_with("invalid length") {
        "a value out of range".to_owned()
    } else {
        "a value that is not accepted".to_owned()
    };
    let shown = error.to_string();
    let at = shown
        .trim_end()
        .lines()
        .last()
        .and_then(|l| l.strip_prefix("in `")?.strip_suffix('`'))
        .and_then(|k| plain(k, 128, true));
    match at {
        Some(key) => format!("{kind}, in `{key}`"),
        None => kind,
    }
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
        at: source.span().map(|s| position(text, s.start)),
        fault: parse_kind(source.message()),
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
    own.try_into()
        .map_err(|source: toml::de::Error| ConfigError::Table {
            unit: unit.to_owned(),
            path: path.into(),
            fault: table_fault(&source),
        })
}

/// The table of the host file that the kit of every unit reads.
const TABLE: &str = "kit";

/// A file value and its last usable local setting. Rules only overlay the
/// result of the local read, so removing an override cannot leave it cached.
struct LocalTiming {
    file: Option<PathBuf>,
    key: &'static str,
    default: u64,
    local: u64,
    timing: Option<Timing>,
}

impl LocalTiming {
    fn new(file: Option<PathBuf>, key: &'static str, default: u64) -> Self {
        Self {
            file,
            key,
            default,
            local: default,
            timing: None,
        }
    }

    fn read(
        &mut self,
        parse: impl FnOnce(toml::Value) -> Option<u64>,
        invalid: impl FnOnce(&str) -> String,
    ) -> (u64, Option<String>) {
        let local = kit_value(self.file.as_deref(), self.key).and_then(|value| match value {
            Some(value) => parse(value).ok_or_else(|| invalid(self.key)),
            None => Ok(self.default),
        });
        if let Ok(value) = local {
            self.local = value;
        }
        if let Some(value) = self.timing.as_ref().and_then(|t| t.value(self.key)) {
            return (value, None);
        }
        (self.local, local.err())
    }
}

/// A duration in whole seconds, read again at each use.
pub(crate) struct Every {
    setting: LocalTiming,
    least: u64,
    most: u64,
    pub(crate) secs: u64,
}

impl Every {
    pub(crate) fn new(file: Option<PathBuf>, key: &'static str, default: u64, most: u64) -> Self {
        Self {
            setting: LocalTiming::new(file, key, default),
            least: 1,
            most,
            secs: default,
        }
    }

    /// Refuses a shorter time than this, in whole seconds.
    pub(crate) fn at_least(mut self, secs: u64) -> Self {
        self.least = secs;
        self
    }

    pub(crate) fn with_timing(mut self, timing: Timing) -> Self {
        self.setting.timing = Some(timing);
        self
    }

    /// Why the file's value is not in force. It names the key and never the value.
    pub(crate) fn reread(&mut self) -> Option<String> {
        let (least, most) = (self.least, self.most);
        let (secs, refusal) = self.setting.read(
            |value| {
                value
                    .as_str()
                    .and_then(parse_duration)
                    .map(|d| d.as_secs())
                    .filter(|s| (least..=most).contains(s))
            },
            |key| format!("[kit] {key} is not a duration from {least}s to {most}s"),
        );
        self.secs = secs;
        refusal.map(|why| format!("{why}; in force: {secs}s"))
    }
}

/// A whole number, read again at each use.
pub(crate) struct Count {
    setting: LocalTiming,
    range: RangeInclusive<u64>,
    pub(crate) n: u64,
}

impl Count {
    pub(crate) fn new(
        file: Option<PathBuf>,
        key: &'static str,
        default: u64,
        range: RangeInclusive<u64>,
    ) -> Self {
        Self {
            setting: LocalTiming::new(file, key, default),
            range,
            n: default,
        }
    }

    pub(crate) fn with_timing(mut self, timing: Timing) -> Self {
        self.setting.timing = Some(timing);
        self
    }

    pub(crate) fn reread(&mut self) -> Option<String> {
        let (n, refusal) = self.setting.read(
            |value| {
                value
                    .as_integer()
                    .and_then(|n| u64::try_from(n).ok())
                    .filter(|n| self.range.contains(n))
            },
            |key| {
                format!(
                    "[kit] {key} is not a whole number from {} to {}",
                    self.range.start(),
                    self.range.end()
                )
            },
        );
        self.n = n;
        refusal.map(|why| format!("{why}; in force: {n}"))
    }
}

/// The value of `key` in `[kit]` of the host file. `None`: the file does not say. Other
/// keys of the table are not refused: units with newer kits read the same file.
fn kit_value(file: Option<&Path>, key: &str) -> std::result::Result<Option<toml::Value>, String> {
    let Some(file) = file else {
        return Ok(None);
    };
    match load_from::<toml::Table>(file, TABLE) {
        Ok(mut table) => Ok(table.remove(key)),
        Err(ConfigError::Read { source, .. }) if source.kind() == std::io::ErrorKind::NotFound => {
            Ok(None)
        }
        // The errors' own texts quote the file.
        Err(ConfigError::Read { source, .. }) => {
            Err(format!("the host file cannot be read: {}", source.kind()))
        }
        Err(ConfigError::Parse { .. }) => Err("the host file is not TOML".into()),
        Err(_) => Err("[kit] of the host file is not a table".into()),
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

    /// Every way to print an error: its text, its debug form and its chain.
    fn everything(e: &ConfigError) -> String {
        let mut all = format!("{e} {e:?} {e:#}");
        let mut next = std::error::Error::source(e);
        while let Some(s) = next {
            all += &format!(" {s} {s:?}");
            next = s.source();
        }
        all
    }

    #[test]
    fn a_syntax_error_names_the_line_and_column_and_no_text_of_the_file() {
        for text in [
            "[other]\nok = 1\nbroken line SECRETMARK\n",
            "[other]\nkey = \"SECRETMARK\nnext = 1\n",
            "[other]\nkey = 1\nkey = \"SECRETMARK\"\n",
            "[other]\nn = 12SECRETMARK\n",
            "\u{e9}\u{e9} = [SECRETMARK\n",
        ] {
            let e = parse_at::<Sample>(text, Path::new("h.toml"), "sample").unwrap_err();
            let shown = everything(&e);
            assert!(!shown.contains("SECRETMARK"), "{text:?}: {shown}");
            let ConfigError::Parse { path: _, fault, at } = &e else {
                panic!("{e:?}")
            };
            let (line, column) = at.expect("a position");
            assert!(
                e.to_string()
                    .starts_with(&format!("parsing h.toml: {fault}")),
                "{e}"
            );
            assert!(
                e.to_string()
                    .ends_with(&format!("at line {line}, column {column}")),
                "{e}"
            );
        }
        let e = parse_at::<Sample>("[a]\nx = 1\ny y\n", Path::new("h.toml"), "sample");
        let ConfigError::Parse { at, .. } = e.unwrap_err() else {
            panic!()
        };
        assert_eq!(at.map(|(line, _)| line), Some(3));
    }

    #[test]
    fn a_fault_of_its_own_table_names_the_key_and_never_the_value() {
        let broken = |text: &str| {
            let e = parse_at::<Sample>(text, Path::new("h.toml"), "sample").unwrap_err();
            let ConfigError::Table { unit, path, fault } = &e else {
                panic!("{e:?}")
            };
            assert_eq!(unit, "sample");
            assert_eq!(path, Path::new("h.toml"));
            assert!(!fault.is_empty());
            assert!(!everything(&e).contains("SECRETMARK"), "{text:?}: {e:?}");
            e.to_string()
        };
        let shown = broken("[sample]\ngreeting = 7\n");
        assert_eq!(
            shown,
            "[sample] of h.toml: a value of the wrong type, in `greeting`"
        );
        assert_eq!(
            broken("[sample]\nhub = \"SECRETMARK\"\n"),
            "[sample] of h.toml: a value of the wrong type, in `hub`"
        );
        assert_eq!(
            broken("[sample.hub]\nurl = 1\ncredential = \"SECRETMARK\"\n"),
            "[sample] of h.toml: a value of the wrong type, in `hub.url`"
        );
        assert_eq!(
            broken("[sample.hub]\nurl = \"SECRETMARK\"\n"),
            "[sample] of h.toml: missing key `credential`, in `hub`"
        );
        assert_eq!(
            broken("[sample]\ngreting = \"SECRETMARK\"\n"),
            "[sample] of h.toml: unknown key `greting`"
        );
    }

    #[test]
    fn the_wrong_value_of_a_mistyped_key_is_not_printed() {
        // A key may be named; the value never.
        let e = parse_at::<Sample>(
            "[sample]\ngreeting = 4\n[sample.hub]\nurl = \"SECRETMARK\"\ncredential = 5\n",
            Path::new("h.toml"),
            "sample",
        )
        .unwrap_err();
        assert!(!everything(&e).contains("SECRETMARK"), "{e}");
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
        const CONFIG: &str = if cfg!(windows) { "C:/x" } else { "/x" };
        assert_eq!(
            p(&[("HOME", "/h"), ("XDG_CONFIG_HOME", CONFIG)]),
            Path::new(CONFIG).join("hgl-ai/host.toml")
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
