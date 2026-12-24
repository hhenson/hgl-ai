use serde::Deserialize;
use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
    time::Duration,
};
#[derive(Default, Debug, Clone, Deserialize)]
#[serde(default)]
pub struct Builder {
    pub concurrency: u32,
    pub step_pool_gib: Option<u32>,
    pub step_reserve_gib: Option<u32>,
    pub step_backfill_seconds: Option<u32>,
    /// The least jobs of a step whose recipe sets no `min_jobs`.
    pub step_min_jobs: Option<u32>,
    /// How much memory a step reserves. The running service reads these again.
    #[serde(flatten)]
    pub reserve: Reserve,
}

/// What a step reserves in the pool (hgl-ai#4398). Its limit is the recipe's alone.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(default)]
pub struct Reserve {
    /// How many of a step's last measured runs count. 0: none, so each step reserves
    /// what one without a measured run does.
    pub step_peak_runs: u32,
    /// Added to the highest peak of those runs, in percent of it.
    pub step_peak_margin_percent: u32,
    /// The least that is added.
    pub step_peak_margin_mib: u32,
    /// For a step without a measured run whose recipe sets no `memcap_gb`.
    pub step_unmeasured_gib: u32,
}
impl Default for Reserve {
    fn default() -> Self {
        Self {
            step_peak_runs: 10,
            step_peak_margin_percent: 10,
            step_peak_margin_mib: 256,
            step_unmeasured_gib: LIMIT_GIB,
        }
    }
}
/// The limit of a step without `memcap_gb`.
const LIMIT_GIB: u32 = crate::recipe::DEFAULT_MEMCAP_GB as u32;
pub(crate) const MOST_PEAK_RUNS: u32 = 1000;

impl Reserve {
    pub(crate) fn check(&self) -> Result<(), String> {
        for (name, value, least, most) in [
            ("step_peak_runs", self.step_peak_runs, 0, MOST_PEAK_RUNS),
            (
                "step_peak_margin_percent",
                self.step_peak_margin_percent,
                0,
                1000,
            ),
            (
                "step_peak_margin_mib",
                self.step_peak_margin_mib,
                0,
                1 << 20,
            ),
            // More than its limit no step can use.
            (
                "step_unmeasured_gib",
                self.step_unmeasured_gib,
                1,
                LIMIT_GIB,
            ),
        ] {
            if !(least..=most).contains(&value) {
                return Err(format!("resources.{name} is not {least} to {most}"));
            }
        }
        Ok(())
    }
    pub(crate) fn above(&self, peak: u64) -> u64 {
        let share = peak.saturating_mul(self.step_peak_margin_percent.into());
        let least = u64::from(self.step_peak_margin_mib) << 20;
        peak.saturating_add(share.div_ceil(100).max(least))
    }
    pub(crate) fn unmeasured(&self, step: &crate::Step) -> u64 {
        match step.memcap_gb {
            Some(_) => step.memcap_bytes(),
            None => u64::from(self.step_unmeasured_gib) << 30,
        }
    }
}
impl std::fmt::Display for Reserve {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let Self {
            step_peak_runs: runs,
            step_peak_margin_percent: percent,
            step_peak_margin_mib: least,
            step_unmeasured_gib: unmeasured,
        } = self;
        write!(
            f,
            "step_peak_runs={runs} step_peak_margin_percent={percent} \
             step_peak_margin_mib={least} step_unmeasured_gib={unmeasured}"
        )
    }
}

pub(crate) const DEFAULT_MIN_JOBS: u32 = 2;
/// As the builder's setting of the same name (hgl-ai#3128).
const MOST_MIN_JOBS: u32 = 1024;

impl Builder {
    pub(crate) fn min_jobs(&self) -> std::io::Result<u32> {
        let jobs = self.step_min_jobs.unwrap_or(DEFAULT_MIN_JOBS);
        if jobs > MOST_MIN_JOBS {
            return Err(std::io::Error::other(format!(
                "resources.step_min_jobs must be from 0 to {MOST_MIN_JOBS}, not {jobs}"
            )));
        }
        Ok(jobs)
    }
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
    /// How many failed tests of a step have the end of their output beside their name.
    pub failed_tests: u32,
    /// How many of its last lines each one has, and a step whose failed tests are not known.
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

/// The figures that the running service follows. It reads them again from
/// `[tester]` of the host file before each use.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(default)]
pub struct Figures {
    /// How long the builder may take to answer one read of an artifact.
    pub artifact_wait_seconds: u32,
    /// How often one read of an artifact is asked for, each time for that long. A builder
    /// whose answer the hub had no room for is there again after it.
    pub artifact_tries: u32,
    /// How long a run that has ended waits for its last progress events.
    pub progress_wait_seconds: u32,
    /// What the files that one test step leaves may take together. 0: no limit. The
    /// builder's figure of this name is for what a build step leaves.
    pub step_artifacts_mib: u32,
    /// What a run takes of the artifacts of one build.
    pub build_artifacts_gib: u32,
    /// After how long the hub gives a request again that a standby returned.
    pub standby_return_seconds: u32,
    /// The variables that a step takes over from the tester's own environment.
    pub step_env: Vec<String>,
    /// The `RUSTUP_HOME` of a step where the tester's environment has none with toolchains.
    pub rustup_home: Option<String>,
    /// What a result shows of its failed tests.
    #[serde(flatten)]
    pub failed: Failed,
    /// The testers on the other hosts, by the host in their hub identity.
    /// They count only where this tester's own identity names its host.
    pub peers: BTreeMap<String, Peer>,
}
impl Default for Figures {
    fn default() -> Self {
        Self {
            artifact_wait_seconds: 300,
            artifact_tries: 3,
            progress_wait_seconds: 5,
            step_artifacts_mib: 256,
            build_artifacts_gib: 16,
            standby_return_seconds: 2,
            step_env: vec![RUSTUP_HOME.into()],
            rustup_home: None,
            failed: Failed::default(),
            peers: BTreeMap::new(),
        }
    }
}
impl Figures {
    pub fn check(&self) -> Result<(), String> {
        if !(1..=3600).contains(&self.artifact_wait_seconds) {
            return Err("artifact_wait_seconds is not 1 to 3600".into());
        }
        if !(1..=100).contains(&self.artifact_tries) {
            return Err("artifact_tries is not 1 to 100".into());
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
        for (host, peer) in &self.peers {
            if !hgl_ai_kit::hub::is_host(host) {
                return Err("peers has an invalid host".into());
            }
            // A name that no build has would leave its artifacts untested.
            if !matches!(peer.platform.as_str(), "linux" | "macos")
                || !matches!(peer.arch.as_str(), "x86_64" | "aarch64")
            {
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
            artifact_wait_seconds: artifact,
            artifact_tries: tries,
            progress_wait_seconds: progress,
            step_artifacts_mib: step,
            build_artifacts_gib: build,
            standby_return_seconds: standby,
            step_env,
            rustup_home,
            failed,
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
            "artifact_wait_seconds={artifact} artifact_tries={tries} \
             progress_wait_seconds={progress} \
             step_artifacts_mib={step} build_artifacts_gib={build} \
             standby_return_seconds={standby} step_env={step_env} \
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
fn the_least_jobs_of_a_step_are_a_setting() {
    let read = |text: &str| toml::from_str::<Builder>(text).unwrap().min_jobs();
    assert_eq!(read("").unwrap(), 2);
    for jobs in [0, 1, 6, 1024] {
        assert_eq!(read(&format!("step_min_jobs={jobs}")).unwrap(), jobs);
    }
    let refused = read("step_min_jobs=1025").unwrap_err().to_string();
    assert!(refused.contains("resources.step_min_jobs"), "{refused}");
}

#[test]
fn what_a_step_reserves_is_a_setting() {
    let read = |text: &str| toml::from_str::<Builder>(text).unwrap().reserve;
    read("").check().unwrap();
    assert_eq!(
        read("").to_string(),
        "step_peak_runs=10 step_peak_margin_percent=10 step_peak_margin_mib=256 \
         step_unmeasured_gib=32"
    );
    // The share of a large peak, and at least the set amount of a small one.
    assert_eq!(read("").above(20 << 30), 22 << 30);
    assert_eq!(read("").above(100 << 20), 356 << 20);
    for (name, good, bad) in [
        ("step_peak_runs", &[0, 1, 1000][..], &[1001][..]),
        ("step_peak_margin_percent", &[0, 1000], &[1001]),
        ("step_peak_margin_mib", &[0, 1 << 20], &[(1 << 20) + 1]),
        ("step_unmeasured_gib", &[1, 32], &[0, 33]),
    ] {
        for value in good {
            let set = read(&format!("{name}={value}"));
            set.check().unwrap();
            assert!(set.to_string().contains(&format!("{name}={value}")));
        }
        for value in bad {
            let why = read(&format!("{name}={value}")).check().unwrap_err();
            assert!(why.starts_with(&format!("resources.{name}")), "{why}");
        }
    }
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
    let default = " failed_tests=10 failed_lines=40 failed_line_bytes=300";
    assert!(shown("").ends_with(default), "{}", shown(""));
    let text = "failed_tests=20\nfailed_lines=1\nfailed_line_bytes=4096";
    read(text).check().unwrap();
    assert!(shown(text).ends_with(" failed_tests=20 failed_lines=1 failed_line_bytes=4096"));
    for (text, name) in [
        ("step_artifacts_mib=1048577", "step_artifacts_mib"),
        ("build_artifacts_gib=0", "build_artifacts_gib"),
        ("build_artifacts_gib=1025", "build_artifacts_gib"),
        ("standby_return_seconds=0", "standby_return_seconds"),
        ("standby_return_seconds=301", "standby_return_seconds"),
        ("failed_tests=0", "failed_tests"),
        ("failed_tests=21", "failed_tests"),
        ("failed_lines=0", "failed_lines"),
        ("failed_lines=1001", "failed_lines"),
        ("failed_line_bytes=39", "failed_line_bytes"),
        ("failed_line_bytes=4097", "failed_line_bytes"),
    ] {
        assert!(read(text).check().unwrap_err().starts_with(name), "{text}");
    }
}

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
    for bad in [
        "[peers.test-b]\nplatform='darwin'\narch='aarch64'\n",
        "[peers.test-b]\nplatform='macos'\narch='arm64'\n",
        "[peers.\"test.b\"]\nplatform='macos'\narch='aarch64'\n",
        "[peers.test-b]\nplatform='macos'\n",
    ] {
        read(bad).unwrap_err();
    }
}
