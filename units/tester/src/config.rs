use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
    time::Duration,
};
/// `resources`: the figures of the step admission rules by the host file
/// (`driver::figures`). An absent one has its default, and a misspelt one is refused.
#[derive(Default, Debug, Clone, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Builder {
    /// Runs at a time. A restart applies a change.
    pub concurrency: u32,
    /// Live override. Without it, use at least one place even on a serial lane.
    pub slots: Option<u32>,
    /// Extra places for short runs alone, used when every ordinary one is taken. 0: none.
    pub short_slots: Option<u32>,
    /// The longest usual time, in minutes, of a run that may take one.
    pub short_minutes: Option<u32>,
    /// Warn a waiting gate after this many seconds when all places are full. 0: off.
    pub short_wait_seconds: Option<u32>,
    /// Warn when a step waits longer than this many minutes for memory that running steps
    /// reserve, and the host is not short of memory. 0: off.
    pub step_memory_wait_minutes: Option<u32>,
    pub step_pool_gib: Option<u32>,
    pub step_reserve_gib: Option<u32>,
    pub step_backfill_seconds: Option<u32>,
    // Accept old host files during rollout. Never publish or apply the retired floor.
    #[serde(rename = "step_min_jobs", skip_serializing)]
    pub _legacy_step_min_jobs: Option<u32>,
    pub step_jobs: Option<u32>,
    #[serde(skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub jobs_by_step: std::collections::BTreeMap<String, u32>,
    pub step_count_percent: Option<u32>,
    pub step_small_mib: Option<u32>,
    pub step_peak_runs: Option<u32>,
    pub step_peak_margin_percent: Option<u32>,
    pub step_peak_margin_mib: Option<u32>,
    pub step_unmeasured_gib: Option<u32>,
    #[serde(rename = "step_cpu_sample_ms", skip_serializing)]
    pub _legacy_step_cpu_sample_ms: Option<u32>,
    #[serde(rename = "step_cpu_burst_ms", skip_serializing)]
    pub _legacy_step_cpu_burst_ms: Option<u32>,
    pub step_poll_ms: Option<u32>,
}
/// What a tester runs: the OS and CPU of the artifacts, as builds name them.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Peer {
    pub platform: String,
    pub arch: String,
}
impl Peer {
    pub fn here() -> Self {
        Self {
            platform: std::env::consts::OS.into(),
            arch: std::env::consts::ARCH.into(),
        }
    }
    /// Whether it runs the tests of `v`, a build or a run.
    pub fn runs(&self, v: &serde_json::Value) -> bool {
        v["platform"] == *self.platform && v["arch"] == *self.arch
    }
}
impl std::fmt::Display for Peer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}-{}", self.platform, self.arch)
    }
}

/// What the result of a failed step shows of its output (hgl-ai#4205).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(default)]
pub struct Failed {
    /// How many failed tests of a step have their reason and last lines beside their name.
    pub failed_tests: u32,
    /// How many lines each one has, and a step whose failed tests are not known. A quarter
    /// are its last ones, or all where no reason is found.
    pub failed_lines: u32,
    /// How much of each line.
    pub failed_line_bytes: u32,
}
impl Default for Failed {
    fn default() -> Self {
        Self {
            failed_tests: 10,
            failed_lines: 40,
            failed_line_bytes: 300,
        }
    }
}
impl Failed {
    fn check(&self) -> Result<(), String> {
        // As many as a result names of one step.
        let most = crate::render::SHOWN as u32;
        if !(1..=most).contains(&self.failed_tests) {
            return Err(format!("failed_tests is not 1 to {most}"));
        }
        if !(1..=1000).contains(&self.failed_lines) {
            return Err("failed_lines is not 1 to 1000".into());
        }
        if !(40..=4096).contains(&self.failed_line_bytes) {
            return Err("failed_line_bytes is not 40 to 4096".into());
        }
        Ok(())
    }
}

const RUSTUP_HOME: &str = "RUSTUP_HOME";
/// Cargo keeps a registry sign-in there.
const CARGO_HOME: &str = "CARGO_HOME";
/// What each step has of its own, or has not so that it follows `HOME`.
const OWN: [&str; 6] = [
    "HOME",
    "TMPDIR",
    "XDG_CONFIG_HOME",
    "XDG_CACHE_HOME",
    "XDG_STATE_HOME",
    "XDG_DATA_HOME",
];

/// Default threshold in minutes for starting waiting steps under `finish-running`.
pub const DEFAULT_AFTER_FAILURE_MINUTES: u32 = 5;
/// Upper bound in minutes for `after_failure_minutes`.
pub const MAX_AFTER_FAILURE_MINUTES: u32 = 1440;

/// What a run does after a step fails for good (hgl-ai#5711).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum AfterFailure {
    /// Running steps finish; waiting steps start only if their usual time is at most
    /// `after_failure_minutes`.
    #[default]
    FinishRunning,
    /// Go on with every step, as before hgl-ai#5711.
    GoOn,
    /// Running steps are stopped too, and no waiting step starts.
    Stop,
}

impl AfterFailure {
    pub const ALL: [&'static str; 3] = ["finish-running", "go-on", "stop"];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::FinishRunning => "finish-running",
            Self::GoOn => "go-on",
            Self::Stop => "stop",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "finish-running" => Some(Self::FinishRunning),
            "go-on" => Some(Self::GoOn),
            "stop" => Some(Self::Stop),
            _ => None,
        }
    }
}

impl std::fmt::Display for AfterFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// The figures that the running service follows. It reads them again from
/// `[tester]` of the host file before each use.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(default)]
pub struct Figures {
    pub scratch_free_gib: u32,
    pub scratch_memory_gib: u32,
    pub reuse_seconds: u64,
    pub queue_stall_seconds: u32,
    /// Concurrent diagnostic runs on this host (applied at startup).
    pub program_slots: u32,
    /// Maximum number of programs in one diagnostic request.
    pub program_names: u32,
    /// How long the builder may take to answer one read of an artifact.
    pub artifact_wait_seconds: u32,
    /// How often one read of an artifact is asked for, each time for that long. A builder
    /// whose answer the hub had no room for is there again after it.
    pub artifact_tries: u32,
    /// Ordinary progress events per minute for each run.
    pub progress_per_minute: u32,
    /// How long a run that has ended waits for its last progress events.
    pub progress_wait_seconds: u32,
    /// What the files that one test step leaves may take together. 0: no limit. The
    /// builder's figure of this name is for what a build step leaves.
    pub step_artifacts_mib: u32,
    /// What a run takes of the artifacts of one build.
    pub build_artifacts_gib: u32,
    /// After how long the hub gives a request again that a standby returned.
    pub standby_return_seconds: u32,
    /// How long before the rules document is watched again after its watch ended, and
    /// between two tries to show the step figures in force.
    pub rules_retry_seconds: u32,
    /// What a run does after a step fails for good (overridden by `doc.rules.rules`).
    pub after_failure: AfterFailure,
    /// Longest usual step duration, in minutes, that may still start under
    /// `finish-running` (overridden by `doc.rules.rules`). 0: no waiting step starts.
    pub after_failure_minutes: u32,
    /// The variables that a step takes over from the tester's own environment.
    pub step_env: Vec<String>,
    /// The `RUSTUP_HOME` of a step where the tester's environment has none with toolchains.
    pub rustup_home: Option<String>,
    /// What a result shows of its failed tests.
    #[serde(flatten)]
    pub failed: Failed,
    /// The CPU weight of all steps together, where any other slice has 100. Without slices,
    /// as on macOS, a nice value for each new step.
    pub cpu_weight: u32,
    /// Extra hub seconds after a peer falls silent before taking its claims.
    pub peer_grace_seconds: u32,
    /// The testers on the other hosts, by the host in their hub identity.
    /// They count only where this tester's own identity names its host.
    pub peers: BTreeMap<String, Peer>,
}
impl Default for Figures {
    fn default() -> Self {
        Self {
            scratch_free_gib: 2,
            scratch_memory_gib: 0,
            reuse_seconds: 7 * 24 * 3600,
            queue_stall_seconds: 180,
            program_slots: 2,
            program_names: 32,
            artifact_wait_seconds: 300,
            artifact_tries: 3,
            progress_per_minute: 4,
            progress_wait_seconds: 5,
            step_artifacts_mib: 256,
            build_artifacts_gib: 16,
            standby_return_seconds: 2,
            rules_retry_seconds: 30,
            after_failure: AfterFailure::FinishRunning,
            after_failure_minutes: DEFAULT_AFTER_FAILURE_MINUTES,
            step_env: vec![RUSTUP_HOME.into()],
            rustup_home: None,
            failed: Failed::default(),
            cpu_weight: 100,
            peer_grace_seconds: 300,
            peers: BTreeMap::new(),
        }
    }
}
impl Figures {
    pub fn check(&self) -> Result<(), String> {
        if !(1..=16).contains(&self.program_slots) {
            return Err("program_slots is not 1 to 16".into());
        }
        if !(1..=256).contains(&self.program_names) {
            return Err("program_names is not 1 to 256".into());
        }
        if !(1..=3600).contains(&self.artifact_wait_seconds) {
            return Err("artifact_wait_seconds is not 1 to 3600".into());
        }
        if !(1..=100).contains(&self.artifact_tries) {
            return Err("artifact_tries is not 1 to 100".into());
        }
        if self.progress_per_minute == 0 {
            return Err("progress_per_minute must be positive".into());
        }
        if self.progress_wait_seconds > 600 {
            return Err("progress_wait_seconds is not 0 to 600".into());
        }
        if self.step_artifacts_mib > 1 << 20 {
            return Err("step_artifacts_mib is not 0 to 1048576".into());
        }
        if !(1..=1024).contains(&self.build_artifacts_gib) {
            return Err("build_artifacts_gib is not 1 to 1024".into());
        }
        if !(1..=300).contains(&self.standby_return_seconds) {
            return Err("standby_return_seconds is not 1 to 300".into());
        }
        if !(1..=3600).contains(&self.rules_retry_seconds) {
            return Err("rules_retry_seconds is not 1 to 3600".into());
        }
        if self.after_failure_minutes > MAX_AFTER_FAILURE_MINUTES {
            return Err(format!(
                "after_failure_minutes is not 0 to {MAX_AFTER_FAILURE_MINUTES}"
            ));
        }
        for name in &self.step_env {
            let word = |c: char| c.is_ascii_alphanumeric() || c == '_';
            if name.is_empty() || !name.chars().all(word) {
                return Err("step_env has an invalid name".into());
            }
            if OWN.contains(&name.as_str()) {
                return Err(format!("step_env has {name}, which is never passed on"));
            }
            if name == CARGO_HOME || crate::redact::is_credential(name) {
                return Err(format!("step_env has {name}, which can hold a sign-in"));
            }
        }
        if let Some(dir) = &self.rustup_home
            && !Path::new(dir).is_absolute()
        {
            return Err("rustup_home is not an absolute path".into());
        }
        self.failed.check()?;
        if !(1..=10000).contains(&self.cpu_weight) {
            return Err("cpu_weight is not 1 to 10000".into());
        }
        if !(1..=86400).contains(&self.peer_grace_seconds) {
            return Err("peer_grace_seconds is not 1 to 86400".into());
        }
        for (host, peer) in &self.peers {
            if !hgl_ai_kit::hub::is_host(host) {
                return Err("peers has an invalid host".into());
            }
            // A name that no build has would leave its artifacts untested.
            if !matches!(
                (peer.platform.as_str(), peer.arch.as_str()),
                ("linux" | "macos", "x86_64" | "aarch64") | ("windows", "x86_64")
            ) {
                return Err(format!("peers.{host} has an unknown platform or arch"));
            }
        }
        Ok(())
    }
}
impl Figures {
    /// The toolchain of the steps on this host, for those who ask the running service.
    /// It names no path.
    pub(crate) fn rustup_check(&self, own: impl Fn(&str) -> Option<String>) -> hgl_ai_kit::Check {
        use hgl_ai_kit::Check;
        const NAME: &str = "steps' rustup home";
        if !self.step_env.iter().any(|name| name == RUSTUP_HOME) {
            return Check::ok(NAME, "none, as step_env does not name RUSTUP_HOME");
        }
        let why = match self.taken_over(own) {
            (_, Some(_)) => return Check::ok(NAME, "has toolchains"),
            (taken, None) if taken.iter().any(|(name, _)| name == RUSTUP_HOME) => {
                "has no toolchains directory that the tester can read"
            }
            _ => "none: a step that runs rustup's cargo finds no toolchain",
        };
        Check::warn(
            NAME,
            why,
            "set rustup_home in [tester] of the host file to one with toolchains",
        )
    }
    /// What a step takes over from the tester's environment, which `own` reads, and the
    /// rustup home in it, which the step may then read.
    pub(crate) fn taken_over(
        &self,
        own: impl Fn(&str) -> Option<String>,
    ) -> (Vec<(String, String)>, Option<PathBuf>) {
        let mut taken = Vec::new();
        let mut readable = None;
        for name in &self.step_env {
            let set = own(name).filter(|v| !v.is_empty());
            if name != RUSTUP_HOME {
                taken.extend(set.map(|v| (name.clone(), v)));
                continue;
            }
            // cap takes no link. A directory without toolchains is no rustup home, and
            // could be one that a test must not read.
            let with_toolchains = |dir: &String| {
                let real = Path::new(dir).canonicalize().ok()?;
                let text = real.to_str()?.to_owned();
                real.join("toolchains").is_dir().then_some((text, real))
            };
            // The tester's own comes first, and one that has toolchains before either.
            let homes: Vec<_> = set.into_iter().chain(self.rustup_home.clone()).collect();
            if let Some((dir, real)) = homes.iter().find_map(with_toolchains) {
                taken.push((name.clone(), dir));
                readable = Some(real);
            } else if let Some(dir) = homes.into_iter().next() {
                taken.push((name.clone(), dir));
            }
        }
        (taken, readable)
    }
    pub(crate) fn step_artifacts(&self) -> crate::exec::ArtifactLimit {
        crate::exec::ArtifactLimit(match self.step_artifacts_mib {
            0 => u64::MAX,
            mib => u64::from(mib) << 20,
        })
    }
}
impl std::fmt::Display for Figures {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let Self {
            scratch_free_gib,
            scratch_memory_gib,
            reuse_seconds,
            queue_stall_seconds,
            program_slots,
            program_names,
            artifact_wait_seconds: artifact,
            artifact_tries: tries,
            progress_per_minute,
            progress_wait_seconds: progress,
            step_artifacts_mib: step,
            build_artifacts_gib: build,
            standby_return_seconds: standby,
            rules_retry_seconds: rules,
            after_failure,
            after_failure_minutes,
            step_env,
            rustup_home,
            failed,
            cpu_weight,
            peer_grace_seconds,
            peers,
        } = self;
        let Failed {
            failed_tests: tests,
            failed_lines: lines,
            failed_line_bytes: bytes,
        } = failed;
        let step_env = step_env.join(",");
        // Asked for over the hub, which gets no path of this host.
        let rustup_home = rustup_home.as_ref().map_or("unset", |_| "set");
        write!(
            f,
            "scratch_free_gib={scratch_free_gib} scratch_memory_gib={scratch_memory_gib} \
             reuse_seconds={reuse_seconds} queue_stall_seconds={queue_stall_seconds} \
             program_slots={program_slots} program_names={program_names} artifact_wait_seconds={artifact} artifact_tries={tries} \
             progress_per_minute={progress_per_minute} progress_wait_seconds={progress} \
             step_artifacts_mib={step} build_artifacts_gib={build} \
             standby_return_seconds={standby} rules_retry_seconds={rules} \
             cpu_weight={cpu_weight} peer_grace_seconds={peer_grace_seconds} \
             after_failure={after_failure} after_failure_minutes={after_failure_minutes} \
             step_env={step_env} \
             rustup_home={rustup_home} failed_tests={tests} \
             failed_lines={lines} failed_line_bytes={bytes}"
        )?;
        for (host, peer) in peers {
            write!(f, " peers.{host}={peer}")?;
        }
        Ok(())
    }
}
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

#[test]
fn the_limits_and_waits_are_settings() {
    let read = |text: &str| toml::from_str::<Figures>(text).unwrap();
    for (text, step, build) in [
        ("", 256 << 20, 16),
        (
            "step_artifacts_mib=1\nbuild_artifacts_gib=1024",
            1 << 20,
            1024,
        ),
        ("step_artifacts_mib=0", u64::MAX, 16),
        ("step_artifacts_mib=1048576", 1 << 40, 16),
    ] {
        let figures = read(text);
        figures.check().unwrap();
        assert_eq!(figures.step_artifacts().0, step, "{text}");
        assert_eq!(figures.build_artifacts_gib, build, "{text}");
    }
    assert!(
        read("")
            .to_string()
            .contains(" step_artifacts_mib=256 build_artifacts_gib=16 standby_return_seconds=2")
    );
    let shown = |text| read(text).to_string();
    assert!(shown("").contains(" cpu_weight=100 "));
    read("cpu_weight=10000").check().unwrap();
    let default = " failed_tests=10 failed_lines=40 failed_line_bytes=300";
    assert!(shown("").ends_with(default), "{}", shown(""));
    let text = "failed_tests=20\nfailed_lines=1\nfailed_line_bytes=4096";
    read(text).check().unwrap();
    assert!(shown(text).ends_with(" failed_tests=20 failed_lines=1 failed_line_bytes=4096"));
    for (text, name) in [
        ("program_slots=0", "program_slots"),
        ("program_slots=17", "program_slots"),
        ("program_names=0", "program_names"),
        ("program_names=257", "program_names"),
        ("step_artifacts_mib=1048577", "step_artifacts_mib"),
        ("build_artifacts_gib=0", "build_artifacts_gib"),
        ("build_artifacts_gib=1025", "build_artifacts_gib"),
        ("standby_return_seconds=0", "standby_return_seconds"),
        ("standby_return_seconds=301", "standby_return_seconds"),
        ("cpu_weight=0", "cpu_weight"),
        ("cpu_weight=10001", "cpu_weight"),
        ("progress_per_minute=0", "progress_per_minute"),
        ("peer_grace_seconds=0", "peer_grace_seconds"),
        ("peer_grace_seconds=86401", "peer_grace_seconds"),
        ("rules_retry_seconds=0", "rules_retry_seconds"),
        ("rules_retry_seconds=3601", "rules_retry_seconds"),
        ("failed_tests=0", "failed_tests"),
        ("failed_tests=21", "failed_tests"),
        ("failed_lines=0", "failed_lines"),
        ("failed_lines=1001", "failed_lines"),
        ("failed_line_bytes=39", "failed_line_bytes"),
        ("failed_line_bytes=4097", "failed_line_bytes"),
        ("after_failure_minutes=1441", "after_failure_minutes"),
    ] {
        assert!(read(text).check().unwrap_err().starts_with(name), "{text}");
    }
    assert!(
        read("")
            .to_string()
            .contains(" after_failure=finish-running after_failure_minutes=5 ")
    );
    for (text, mode, mins) in [
        (
            "after_failure='finish-running'\nafter_failure_minutes=0",
            AfterFailure::FinishRunning,
            0,
        ),
        (
            "after_failure='go-on'\nafter_failure_minutes=1440",
            AfterFailure::GoOn,
            1440,
        ),
        (
            "after_failure='stop'\nafter_failure_minutes=12",
            AfterFailure::Stop,
            12,
        ),
    ] {
        let figures = read(text);
        figures.check().unwrap();
        assert_eq!(figures.after_failure, mode, "{text}");
        assert_eq!(figures.after_failure_minutes, mins, "{text}");
    }
    assert!(toml::from_str::<Figures>("after_failure='keep-going'").is_err());
}

#[cfg(unix)]
#[test]
fn a_step_takes_over_only_the_variables_that_the_settings_name() {
    let read = |text: &str| toml::from_str::<Figures>(text).unwrap();
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    let real = root.join("rustup");
    std::fs::create_dir_all(real.join("toolchains")).unwrap();
    let link = root.join("link");
    std::os::unix::fs::symlink(&real, &link).unwrap();
    let real_text = real.to_str().unwrap();
    let pair = |name: &str, value: &str| (name.to_owned(), value.to_owned());
    // The tester's own environment, with or without a rustup home.
    let own = |rustup: Option<&Path>| {
        let rustup = rustup.map(|p| p.to_str().unwrap().to_owned());
        move |name: &str| match name {
            "RUSTUP_HOME" => rustup.clone(),
            "CARGO_HOME" | "HOME" | "OTHER" => Some(name.to_lowercase()),
            _ => None,
        }
    };
    let named = format!("rustup_home={real_text:?}");

    let (taken, readable) = read("").taken_over(own(Some(&link)));
    assert_eq!(taken, [pair("RUSTUP_HOME", real_text)]);
    assert_eq!(readable.as_ref(), Some(&real));
    // The tester's own comes before the one of the settings, if it has toolchains.
    let other = root.join("other");
    std::fs::create_dir_all(other.join("toolchains")).unwrap();
    let (taken, readable) = read(&named).taken_over(own(Some(&other)));
    assert_eq!(taken, [pair("RUSTUP_HOME", other.to_str().unwrap())]);
    assert_eq!(readable.as_ref(), Some(&other));
    let (taken, readable) = read(&named).taken_over(own(Some(&root)));
    assert_eq!(taken, [pair("RUSTUP_HOME", real_text)]);
    assert_eq!(readable.as_ref(), Some(&real));
    let neither = format!("rustup_home={:?}", root.join("absent"));
    for text in ["", neither.as_str()] {
        let (taken, readable) = read(text).taken_over(own(Some(&root)));
        assert_eq!(taken, [pair("RUSTUP_HOME", root.to_str().unwrap())]);
        assert_eq!(readable, None, "it has no toolchains");
    }
    for unset in [None, Some(Path::new(""))] {
        let (taken, readable) = read(&named).taken_over(own(unset));
        assert_eq!(taken, [pair("RUSTUP_HOME", real_text)]);
        assert_eq!(readable.as_ref(), Some(&real));
        assert_eq!(read("").taken_over(own(unset)), (vec![], None));
    }
    let shown = |text: &str, rustup: Option<&Path>| {
        let line = read(text).rustup_check(own(rustup)).line();
        assert!(!line.contains(root.to_str().unwrap()), "{line}");
        line
    };
    for (text, rustup, ok, says) in [
        ("", Some(real.as_path()), true, "has toolchains"),
        (named.as_str(), None, true, "has toolchains"),
        (named.as_str(), Some(root.as_path()), true, "has toolchains"),
        ("", Some(root.as_path()), false, "no toolchains directory"),
        ("", None, false, "finds no toolchain"),
        ("step_env=[]", None, true, "does not name RUSTUP_HOME"),
    ] {
        let line = shown(text, rustup);
        assert_eq!(line.starts_with("ok"), ok, "{line}");
        assert!(line.contains(says), "{line}");
    }
    for good in ["TOKENIZERS_PARALLELISM", "SECRETS_DIR", "RANDOM_SEED"] {
        read(&format!("step_env=['{good}']")).check().unwrap();
    }
    let list = read(&format!("step_env=['OTHER','ABSENT']\n{named}"));
    list.check().unwrap();
    let want = (vec![pair("OTHER", "other")], None);
    assert_eq!(list.taken_over(own(Some(&real))), want);

    let shown = list.to_string();
    assert!(shown.contains(" step_env=OTHER,ABSENT rustup_home=set "));
    assert!(!shown.contains(real_text), "{shown}");
    for bad in [
        "step_env=['HOME']",
        "step_env=['XDG_CONFIG_HOME']",
        "step_env=['CARGO_HOME']",
        "step_env=['CARGO_REGISTRY_TOKEN']",
        "step_env=['OTHER','NPM_CONFIG_PASSWORD']",
        "step_env=['cloud_api_key']",
        "step_env=['AWS_SECRET_ACCESS_KEY']",
        "step_env=['A=B']",
        "step_env=['']",
        "rustup_home='.rustup'",
    ] {
        let why = read(bad).check().unwrap_err();
        assert!(why.starts_with(bad.split('=').next().unwrap()), "{why}");
    }
}

#[test]
fn a_peer_has_a_host_a_platform_and_a_processor_that_builds_name() {
    let read = |text: &str| {
        let figures: Figures = toml::from_str(text).map_err(|e| e.to_string())?;
        figures.check().map(|()| figures.to_string())
    };
    assert!(!read("").unwrap().contains("peers"));
    let good = read("[peers.test-b]\nplatform='macos'\narch='aarch64'\n").unwrap();
    assert!(good.ends_with(" peers.test-b=macos-aarch64"), "{good}");
    assert!(read("[peers.test-b]\nplatform='windows'\narch='x86_64'\n").is_ok());
    for bad in [
        "[peers.test-b]\nplatform='windows'\narch='aarch64'\n",
        "[peers.test-b]\nplatform='darwin'\narch='aarch64'\n",
        "[peers.test-b]\nplatform='macos'\narch='arm64'\n",
        "[peers.\"test.b\"]\nplatform='macos'\narch='aarch64'\n",
        "[peers.test-b]\nplatform='macos'\n",
    ] {
        read(bad).unwrap_err();
    }
}
