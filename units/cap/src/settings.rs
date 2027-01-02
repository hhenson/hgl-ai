//! `[cap]` of the host file. `cap` has no service to tell it of a change, so a run
//! reads the file again whenever the setting decides something (hgl-ai#3182).
use hgl_ai_kit::settings::{ConfigError, parse_at, parse_duration};
use serde::{Deserialize, de::DeserializeOwned};
use std::io::{self, Read};
use std::num::NonZeroU32;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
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

#[derive(Default, Deserialize)]
struct ShareSettings {
    /// The CPU weight of all author runs together; a slice without a setting has 100.
    author_cpu_weight: Option<u32>,
}

#[derive(Default, Deserialize)]
struct PlaceSettings {
    /// The directory with the units' protected places, `PLACES/UNIT/bin/UNIT`.
    unit_places: Option<PathBuf>,
}

fn absolute_dir(key: &str, set: Option<PathBuf>) -> Result<Option<PathBuf>, String> {
    if set.as_ref().is_some_and(|path| !path.is_absolute()) {
        return Err(format!("cap.{key} must be an absolute path"));
    }
    Ok(set)
}

/// The `unit_places` that the file has now. A refused file or value names none; `cap
/// health` says why.
pub(crate) fn unit_places(file: Option<&Path>) -> Option<PathBuf> {
    let set = load::<PlaceSettings>(file).ok()?;
    absolute_dir("unit_places", set.unit_places).ok()?
}

#[derive(Default, Deserialize)]
struct ReloadSettings {
    author_weight_recheck: Option<String>,
}

const DEFAULT_AUTHOR_RECHECK: Duration = Duration::from_secs(30);

fn reload_interval(value: Option<&str>) -> Result<Duration, String> {
    match value {
        None => Ok(DEFAULT_AUTHOR_RECHECK),
        Some(text) => parse_duration(text)
            .filter(|d| !d.is_zero())
            .ok_or_else(|| "cap.author_weight_recheck: expected a positive duration".into()),
    }
}

/// A malformed interval leaves the last cadence intact, independently of the weight.
pub(crate) fn author_weight_recheck(file: Option<&Path>) -> Option<Duration> {
    let settings = load::<ReloadSettings>(file).ok()?;
    reload_interval(settings.author_weight_recheck.as_deref()).ok()
}

/// Default `author_cpu_weight`: a quarter of what the builder has.
const DEFAULT_AUTHOR_CPU_WEIGHT: u32 = 25;
/// Default limit on concurrently held `--sockets` calls on Linux.
const DEFAULT_SOCKET_CALLS: u32 = 128;
/// Default `census_limit` on macOS.
const DEFAULT_CENSUS_LIMIT: Duration = Duration::from_secs(60);
/// Default `census_retries` on macOS.
const DEFAULT_CENSUS_RETRIES: u32 = 8;

/// All `[cap]` host settings in force across Linux and macOS.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct CapSettings {
    pub count: crate::host::Count,
    pub total_gib: u32,
    pub count_percent: u32,
    pub reserve_gib: u32,
    pub start_percent: u32,
    pub growth_percent: u32,
    pub growth_largest_percent: u32,
    pub small_mib: u32,
    pub alone_percent: u32,
    pub alone_wait: Duration,
    pub block_for: Duration,
    pub recheck: Duration,
    pub report_every: Duration,
    pub slice_wait: Duration,
    pub held_step_mib: u32,
    pub socket_calls: u32,
    /// `None` when configured as `"0"` (never stop).
    pub census_limit: Option<Duration>,
    pub census_retries: u32,
    pub author_cpu_weight: u32,
    pub author_weight_recheck: Duration,
    /// Used on macOS: lock-file directory for host-wide admission; unset disables it.
    pub shares_dir: Option<PathBuf>,
    /// Used on Linux only.
    pub unit_places: Option<PathBuf>,
}

impl Default for CapSettings {
    fn default() -> Self {
        Self {
            count: crate::host::Count::Size,
            total_gib: 400,
            count_percent: 40,
            reserve_gib: 20,
            start_percent: 25,
            growth_percent: crate::host::DEFAULT_GROWTH_PERCENT,
            growth_largest_percent: crate::host::DEFAULT_GROWTH_LARGEST_PERCENT,
            small_mib: crate::host::DEFAULT_SMALL_MIB,
            alone_percent: crate::host::DEFAULT_ALONE_PERCENT,
            alone_wait: crate::host::DEFAULT_ALONE_WAIT,
            block_for: Duration::from_secs(300),
            recheck: Duration::from_secs(2),
            report_every: Duration::from_secs(60),
            slice_wait: Duration::from_secs(1),
            held_step_mib: crate::host::DEFAULT_HELD_STEP_MIB,
            socket_calls: DEFAULT_SOCKET_CALLS,
            census_limit: Some(DEFAULT_CENSUS_LIMIT),
            census_retries: DEFAULT_CENSUS_RETRIES,
            author_cpu_weight: DEFAULT_AUTHOR_CPU_WEIGHT,
            author_weight_recheck: DEFAULT_AUTHOR_RECHECK,
            shares_dir: None,
            unit_places: None,
        }
    }
}

impl CapSettings {
    pub(crate) fn summary(&self) -> String {
        let census_limit = self
            .census_limit
            .map_or_else(|| "0".to_owned(), crate::format_duration);
        format!(
            "count={} total_gib={} count_percent={} reserve_gib={} start_percent={} \
             growth_percent={} growth_largest_percent={} small_mib={} alone_percent={} alone_wait={} \
             block_for={} recheck={} report_every={} slice_wait={} held_step_mib={} \
             socket_calls={} census_limit={} census_retries={} \
             author_cpu_weight={} author_weight_recheck={} shares_dir={} unit_places={}",
            self.count.as_str(),
            self.total_gib,
            self.count_percent,
            self.reserve_gib,
            self.start_percent,
            self.growth_percent,
            self.growth_largest_percent,
            self.small_mib,
            self.alone_percent,
            crate::format_duration(self.alone_wait),
            crate::format_duration(self.block_for),
            crate::format_duration(self.recheck),
            crate::format_duration(self.report_every),
            crate::format_duration(self.slice_wait),
            self.held_step_mib,
            self.socket_calls,
            census_limit,
            self.census_retries,
            self.author_cpu_weight,
            crate::format_duration(self.author_weight_recheck),
            self.shares_dir
                .as_deref()
                .map_or_else(|| "none".into(), Path::to_string_lossy),
            self.unit_places
                .as_deref()
                .map_or_else(|| "none".into(), Path::to_string_lossy),
        )
    }
}

#[derive(Deserialize)]
#[serde(default)]
struct RawCapSettings {
    /// setting: size | file | move: host share counting rule ("size" or "held") #7615
    count: String,
    total_gib: u32,
    count_percent: u32,
    reserve_gib: u32,
    start_percent: u32,
    /// setting: 25 | file | move: share of remaining growth held back across running caps #7615
    growth_percent: u32,
    /// setting: 100 | file | move: minimum share of the largest running cap growth held back #7615
    growth_largest_percent: u32,
    /// setting: 1024 | file | move: expectation threshold skipping the wait line (0 disables) #7615
    small_mib: u32,
    /// setting: 50 | file | move: share of expectation available to start alone on the host #7615
    alone_percent: u32,
    /// setting: 30m | file | move: how long a cap waits alone for available memory before failing #7615
    alone_wait: String,
    block_for: String,
    recheck: String,
    report_every: String,
    slice_wait: String,
    /// setting: 64 | file | move: host share held-memory publish step #7615
    held_step_mib: u32,
    socket_calls: Option<NonZeroU32>,
    census_limit: Option<String>,
    census_retries: Option<u32>,
    author_cpu_weight: Option<u32>,
    author_weight_recheck: Option<String>,
    /// setting: none | file | rights: local account or filesystem access
    shares_dir: Option<PathBuf>,
    unit_places: Option<PathBuf>,
}

impl Default for RawCapSettings {
    fn default() -> Self {
        Self {
            count: crate::host::Count::Size.as_str().into(),
            total_gib: 400,
            count_percent: 40,
            reserve_gib: 20,
            start_percent: 25,
            growth_percent: crate::host::DEFAULT_GROWTH_PERCENT,
            growth_largest_percent: crate::host::DEFAULT_GROWTH_LARGEST_PERCENT,
            small_mib: crate::host::DEFAULT_SMALL_MIB,
            alone_percent: crate::host::DEFAULT_ALONE_PERCENT,
            alone_wait: "30m".into(),
            block_for: "300s".into(),
            recheck: "2s".into(),
            report_every: "1m".into(),
            slice_wait: "1s".into(),
            held_step_mib: crate::host::DEFAULT_HELD_STEP_MIB,
            socket_calls: None,
            census_limit: None,
            census_retries: None,
            author_cpu_weight: None,
            author_weight_recheck: None,
            shares_dir: None,
            unit_places: None,
        }
    }
}

impl RawCapSettings {
    fn resolve(self) -> Result<CapSettings, String> {
        let count = crate::host::Count::parse(&self.count)?;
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
        let census_limit = match self.census_limit {
            None => Some(DEFAULT_CENSUS_LIMIT),
            Some(ref s) => {
                let d = duration("census_limit", s, true)?;
                (!d.is_zero()).then_some(d)
            }
        };
        let socket_calls = self
            .socket_calls
            .map_or(DEFAULT_SOCKET_CALLS, NonZeroU32::get);
        Ok(CapSettings {
            count,
            total_gib: self.total_gib,
            count_percent: self.count_percent,
            reserve_gib: self.reserve_gib,
            start_percent: self.start_percent,
            growth_percent: self.growth_percent,
            growth_largest_percent: self.growth_largest_percent,
            small_mib: self.small_mib,
            alone_percent: self.alone_percent,
            alone_wait: duration("alone_wait", &self.alone_wait, false)?,
            block_for: duration("block_for", &self.block_for, true)?,
            recheck: duration("recheck", &self.recheck, false)?,
            report_every: duration("report_every", &self.report_every, false)?,
            slice_wait: duration("slice_wait", &self.slice_wait, true)?,
            held_step_mib: self.held_step_mib,
            socket_calls,
            census_limit,
            census_retries: self.census_retries.unwrap_or(DEFAULT_CENSUS_RETRIES),
            author_cpu_weight: author_weight(self.author_cpu_weight)?,
            author_weight_recheck: reload_interval(self.author_weight_recheck.as_deref())?,
            shares_dir: absolute_dir("shares_dir", self.shares_dir)?,
            unit_places: absolute_dir("unit_places", self.unit_places)?,
        })
    }
}

/// Result of inspecting `[cap]` in a host configuration file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum SettingsLoad {
    /// File existed and `[cap]` validated cleanly.
    Loaded(CapSettings),
    /// File did not exist, so defaults apply.
    Absent(CapSettings),
    /// File could not be read or `[cap]` failed validation.
    Invalid(String),
}

/// Read and validate all `[cap]` keys from `file` without blocking on non-regular files.
pub(crate) fn inspect(file: &Path) -> SettingsLoad {
    let text = match read_regular(file) {
        Ok(text) => text,
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            return SettingsLoad::Absent(CapSettings::default());
        }
        Err(source) => {
            return SettingsLoad::Invalid(
                ConfigError::Read {
                    path: file.into(),
                    source,
                }
                .to_string(),
            );
        }
    };
    match parse_at::<RawCapSettings>(&text, file, "cap")
        .map_err(|e| e.to_string())
        .and_then(RawCapSettings::resolve)
    {
        Ok(settings) => SettingsLoad::Loaded(settings),
        Err(why) => SettingsLoad::Invalid(why),
    }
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

/// The weight to use for this value of the file, in systemd's range.
fn author_weight(set: Option<u32>) -> Result<u32, String> {
    let weight = set.unwrap_or(DEFAULT_AUTHOR_CPU_WEIGHT);
    if !(1..=10_000).contains(&weight) {
        return Err("cap.author_cpu_weight must be from 1 to 10000".into());
    }
    Ok(weight)
}

/// The `author_cpu_weight` that the file has now, or the first line of why it is refused.
pub(crate) fn author_cpu_weight(file: Option<&Path>) -> Result<u32, String> {
    load::<ShareSettings>(file)
        .and_then(|set| author_weight(set.author_cpu_weight))
        // The rest of a parse error quotes the file.
        .map_err(|why| why.lines().next().unwrap_or_default().to_owned())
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
pub(crate) fn read_regular(path: &Path) -> io::Result<String> {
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
    fn unit_places_are_an_absolute_path_or_none() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("host.toml");
        let read = || unit_places(Some(&file));
        assert_eq!(read(), None);
        // A bad value of another reader changes nothing here.
        std::fs::write(
            &file,
            "[cap]\nunit_places = \"/places\"\nsocket_calls = 0\n",
        )
        .unwrap();
        assert_eq!(read(), Some("/places".into()));
        std::fs::write(&file, "[cap]\nunit_places = \"/places\"\n").unwrap();
        let SettingsLoad::Loaded(settings) = inspect(&file) else {
            panic!("refused");
        };
        assert!(settings.summary().ends_with(" unit_places=/places"));
        for bad in ["\"places\"", "\"\"", "5", "["] {
            std::fs::write(&file, format!("[cap]\nunit_places = {bad}\n")).unwrap();
            assert_eq!(read(), None, "{bad}");
            assert!(matches!(inspect(&file), SettingsLoad::Invalid(_)), "{bad}");
        }
        std::fs::write(&file, "[cap]\nshares_dir = \"/shares\"\n").unwrap();
        let SettingsLoad::Loaded(settings) = inspect(&file) else {
            panic!("refused");
        };
        assert!(settings.summary().contains(" shares_dir=/shares "));
        for bad in ["\"shares\"", "\"\"", "5", "["] {
            std::fs::write(&file, format!("[cap]\nshares_dir = {bad}\n")).unwrap();
            assert!(matches!(inspect(&file), SettingsLoad::Invalid(_)), "{bad}");
        }
    }

    #[test]
    fn an_author_weight_is_in_range_or_refused() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("host.toml");
        let read = || author_cpu_weight(Some(&file));
        assert_eq!(read(), Ok(25));
        for good in [1, 60, 10_000] {
            // A bad value of another reader changes nothing here.
            let text = format!("[cap]\nauthor_cpu_weight = {good}\nsocket_calls = 0\n");
            std::fs::write(&file, text).unwrap();
            assert_eq!(read(), Ok(good));
        }
        for bad in ["0", "10001", "-1", "["] {
            std::fs::write(&file, format!("[cap]\nauthor_cpu_weight = {bad}\n")).unwrap();
            let why = read().unwrap_err();
            assert!(!why.is_empty() && !why.contains('\n'), "{bad}: {why}");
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
