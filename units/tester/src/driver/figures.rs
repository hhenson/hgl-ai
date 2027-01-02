//! Every figure of the step admission rules is a setting (hgl-ai#3191), with the name, the
//! default and the meaning of 0 that the builder gives it: `resources` of the host file,
//! and over it `tester.<figure>.<host>` of the rules document. Both apply to waiting steps
//! while the tester runs.
use crate::{
    Step,
    config::{AfterFailure, Builder, Figures, MAX_AFTER_FAILURE_MINUTES},
};
use serde_json::{Value, json};
use std::time::Duration;

/// The limit of a step without `memcap_gb`.
const LIMIT_GIB: u32 = crate::recipe::DEFAULT_MEMCAP_GB as u32;
pub(super) const MOST_PEAK_RUNS: u32 = 1000;
pub(crate) const SHORT_SLOTS: u32 = 1;
pub(crate) const SHORT_MINUTES: u32 = 6;
pub(crate) const SHORT_WAIT_SECONDS: u32 = 180;

/// Each figure that the rules document can set, with its lowest and highest value there.
pub(crate) const FIGURES: [(&str, u32, u32); 14] = [
    ("step_pool_gib", 0, 65_536),
    ("step_reserve_gib", 0, 65_536),
    ("step_backfill_seconds", 0, u32::MAX),
    ("slots", 1, u32::MAX),
    ("short_slots", 0, 1024),
    ("short_minutes", 0, 1440),
    ("step_jobs", 1, 1024),
    ("step_count_percent", 1, 100),
    ("step_small_mib", 0, 1 << 20),
    ("step_peak_runs", 0, MOST_PEAK_RUNS),
    // The contract allows more, and leaves this limit to the tester.
    ("step_peak_margin_percent", 0, 1000),
    ("step_peak_margin_mib", 0, 1 << 20),
    // More than its limit no step can use.
    ("step_unmeasured_gib", 1, LIMIT_GIB),
    ("step_poll_ms", 100, 60_000),
];

/// Figures set only by the tester host file.
const HOST_FIGURES: [(&str, u32, u32); 2] = [
    ("short_wait_seconds", 0, 86_400),
    ("step_memory_wait_minutes", 0, 1440),
];

fn all() -> impl Iterator<Item = (&'static str, u32, u32)> {
    FIGURES.into_iter().chain(HOST_FIGURES)
}

// The same allowlist selects host overrides, validates restored overrides and
// reports their effective values. Host-file-only fields cannot enter here.
macro_rules! operating_figures {
    ($($name:ident $(.$child:ident)? => $key:literal, $low:expr, $high:expr;)*) => {
        const OPERATING: &[(&str, u32, u32)] = &[$(($key, $low, $high)),*];

        fn apply_operating(out: &mut Figures, set: &Value) -> Result<(), String> {
            $(
                if let Some(value) = set.get($key) {
                    range($key, value, $low, $high)?;
                    out.$name$(.$child)? = value.as_u64().unwrap() as _;
                }
            )*
            Ok(())
        }

        pub(crate) fn report_figures(figures: &Figures, report: &mut Value) {
            $(report[$key] = json!(figures.$name$(.$child)?);)*
        }
    };
}

operating_figures! {
    scratch_memory_gib => "scratch_memory_gib", 0, 65_536;
    scratch_free_gib => "scratch_free_gib", 0, 65_536;
    queue_stall_seconds => "queue_stall_seconds", 0, u32::MAX;
    reuse_seconds => "reuse_seconds", 0, u32::MAX;
    program_names => "program_names", 1, 256;
    artifact_wait_seconds => "artifact_wait_seconds", 1, 3600;
    artifact_tries => "artifact_tries", 1, 100;
    progress_per_minute => "progress_per_minute", 1, u32::MAX;
    progress_wait_seconds => "progress_wait_seconds", 0, 600;
    step_artifacts_mib => "step_artifacts_mib", 0, 1 << 20;
    build_artifacts_gib => "build_artifacts_gib", 1, 1024;
    rules_retry_seconds => "rules_retry_seconds", 1, 3600;
    cpu_weight => "cpu_weight", 1, 10_000;
    peer_grace_seconds => "peer_grace_seconds", 1, 86_400;
    failed.failed_tests => "failed_tests", 1, 20;
    failed.failed_lines => "failed_lines", 1, 1000;
    failed.failed_line_bytes => "failed_line_bytes", 40, 4096;
}

/// The figures in force, as admission uses them.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Rules {
    /// The pool's size, and the setting that caps it (0: only the reserve does).
    pub total: u64,
    pub pool_gib: u32,
    /// Whether that setting holds the pool at its size, and whether the reserve does.
    /// Both do where they come to the same.
    pub capped: bool,
    pub reserve_binds: bool,
    /// Memory the host keeps outside the pool.
    pub reserve: u64,
    /// How long smaller requests may pass a waiting one. `MAX`: always.
    pub backfill: Duration,
    /// Default job count when the recipe omits it.
    pub jobs: usize,
    pub slots: u32,
    /// Extra places for runs that usually take at most `short_minutes`.
    pub short_slots: u32,
    pub short_minutes: u32,
    pub short_wait_seconds: u32,
    /// How long a step may wait for reserved memory before that is an alarm. 0: for ever.
    pub memory_wait_minutes: u32,
    pub jobs_by_step: std::sync::Arc<std::collections::BTreeMap<String, u32>>,
    pub count_percent: u32,
    pub small: u64,
    /// How many of a step's last measured runs count.
    pub peak_runs: u32,
    /// Added to the highest peak of those runs, in percent of it.
    pub margin: u32,
    /// The least that is added, in bytes.
    pub least_margin: u64,
    /// What a step without a measured run reserves where its recipe sets no `memcap_gb`.
    pub unmeasured: u64,
    /// Interval for checking a memory release by a peer process.
    pub poll: Duration,
}

impl Rules {
    /// A pool of `total` with every other figure at its default.
    pub fn of(total: u64) -> Self {
        Self {
            total,
            pool_gib: 0,
            capped: false,
            reserve_binds: true,
            reserve: 0,
            backfill: Duration::from_secs(120),
            jobs: 8,
            slots: 1,
            short_slots: SHORT_SLOTS,
            short_minutes: SHORT_MINUTES,
            short_wait_seconds: SHORT_WAIT_SECONDS,
            memory_wait_minutes: 5,
            jobs_by_step: Default::default(),
            count_percent: 100,
            small: 1024 << 20,
            peak_runs: 10,
            margin: 10,
            least_margin: 256 << 20,
            unmeasured: u64::from(LIMIT_GIB) << 30,
            poll: Duration::from_secs(1),
        }
    }

    /// The figures that `cfg` sets on a host with `ram` bytes.
    pub fn new(cfg: &Builder, ram: u64) -> Result<Self, String> {
        check(cfg)?;
        let reserve = host_reserve(ram, cfg.step_reserve_gib, cfg!(target_os = "linux"));
        let pool_gib = cfg.step_pool_gib.unwrap_or(0);
        let pool = match pool_gib {
            0 => u64::MAX,
            gib => u64::from(gib) << 30,
        };
        let most = ram.saturating_sub(reserve);
        let total = pool.min(most);
        if total == 0 {
            return Err("step_reserve_gib leaves no memory for steps".into());
        }
        let was = Self::of(total);
        let ms = |set: Option<u32>, was| set.map_or(was, |n| Duration::from_millis(n.into()));
        Ok(Self {
            total,
            pool_gib,
            capped: pool <= most,
            reserve_binds: most <= pool,
            reserve,
            backfill: match cfg.step_backfill_seconds {
                Some(0) => Duration::MAX,
                set => set.map_or(was.backfill, |n| Duration::from_secs(n.into())),
            },
            jobs_by_step: cfg.jobs_by_step.clone().into(),
            slots: cfg.slots.unwrap_or(cfg.concurrency.max(1)),
            short_slots: cfg.short_slots.unwrap_or(was.short_slots),
            short_minutes: cfg.short_minutes.unwrap_or(was.short_minutes),
            short_wait_seconds: cfg.short_wait_seconds.unwrap_or(was.short_wait_seconds),
            memory_wait_minutes: (cfg.step_memory_wait_minutes).unwrap_or(was.memory_wait_minutes),
            jobs: cfg.step_jobs.map_or(was.jobs, |n| n as usize),
            count_percent: cfg.step_count_percent.unwrap_or(was.count_percent),
            small: cfg.step_small_mib.map_or(was.small, |n| u64::from(n) << 20),
            peak_runs: cfg.step_peak_runs.unwrap_or(was.peak_runs),
            margin: cfg.step_peak_margin_percent.unwrap_or(was.margin),
            least_margin: (cfg.step_peak_margin_mib)
                .map_or(was.least_margin, |n| u64::from(n) << 20),
            unmeasured: (cfg.step_unmeasured_gib).map_or(was.unmeasured, |n| u64::from(n) << 30),
            poll: ms(cfg.step_poll_ms, was.poll),
        })
    }

    /// The same with a pool that leaves `scratch` bytes to scratch in memory.
    pub fn without(self, scratch: u64) -> Result<Self, String> {
        match self.total.saturating_sub(scratch) {
            0 => Err("scratch_memory_gib leaves no memory for steps".into()),
            total => Ok(Self { total, ..self }),
        }
    }

    /// A measured `peak` with its margin, counted at `percent`.
    pub fn above(&self, peak: u64, percent: u32) -> u64 {
        let share = peak.saturating_mul(self.margin.into()).div_ceil(100);
        let padded = peak.saturating_add(share.max(self.least_margin));
        (u128::from(padded) * u128::from(percent)).div_ceil(100) as u64
    }

    /// What `step` reserves before its first measured run.
    pub fn unmeasured(&self, step: &Step) -> u64 {
        match step.memcap_gb {
            Some(_) => step.memcap_bytes(),
            None => self.unmeasured.min(self.total),
        }
    }

    /// The figures under their settings' names.
    pub fn report(&self) -> Value {
        let gib = |n: u64| match n % (1 << 30) {
            0 => json!(n >> 30),
            _ => json!((n as f64 / (1u64 << 30) as f64 * 100.0).round() / 100.0),
        };
        let backfill = match self.backfill {
            Duration::MAX => 0,
            bound => bound.as_secs(),
        };
        let mut report = json!({
            "step_pool_gib": self.pool_gib,
            "step_reserve_gib": gib(self.reserve),
            "step_backfill_seconds": backfill,
            "slots": self.slots,
            "short_slots": self.short_slots,
            "short_minutes": self.short_minutes,
            "short_wait_seconds": self.short_wait_seconds,
            "step_memory_wait_minutes": self.memory_wait_minutes,
            "step_jobs": self.jobs,
            "step_count_percent": self.count_percent,
            "step_small_mib": self.small >> 20,
            "step_peak_runs": self.peak_runs,
            "step_peak_margin_percent": self.margin,
            "step_peak_margin_mib": self.least_margin >> 20,
            "step_unmeasured_gib": self.unmeasured >> 30,
            "step_poll_ms": self.poll.as_millis() as u64,
        });
        if !self.jobs_by_step.is_empty() {
            report["jobs_by_step"] = json!(&*self.jobs_by_step);
        }
        report
    }
}

impl std::fmt::Display for Rules {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let report = self.report();
        for (i, (name, ..)) in all().enumerate() {
            let space = if i == 0 { "" } else { " " };
            write!(f, "{space}{name}={}", report[name])?;
        }
        if !self.jobs_by_step.is_empty() {
            write!(f, " jobs_by_step={}", report["jobs_by_step"])?;
        }
        Ok(())
    }
}

/// Memory the host keeps outside the step pool: `step_reserve_gib` where set, so a
/// build-only Mac can give steps nearly all of it (hgl-ai#2364); else 24 GiB on
/// Linux and an eighth of RAM on macOS.
fn host_reserve(ram: u64, configured: Option<u32>, linux: bool) -> u64 {
    match configured {
        Some(gib) => u64::from(gib) << 30,
        None if linux => (24 << 30).min(ram / 4),
        None => ram / 8,
    }
}

fn check(cfg: &Builder) -> Result<(), String> {
    if cfg
        .jobs_by_step
        .iter()
        .any(|(name, n)| !crate::recipe::name_ok(name) || !(1..=1024).contains(n))
    {
        return Err("jobs_by_step requires step names and counts from 1 to 1024".into());
    }
    let set = json!(cfg);
    for (name, low, high) in all() {
        // Host files that were good before these figures had a range must stay so. More
        // than the host's memory is no limit.
        let high = match name {
            "step_pool_gib" | "step_reserve_gib" => u32::MAX,
            _ => high,
        };
        if !set[name].is_null() {
            range(name, &set[name], low, high)?;
        }
    }
    Ok(())
}

fn range(name: &str, value: &Value, low: u32, high: u32) -> Result<(), String> {
    let good = |n| (u64::from(low)..=u64::from(high)).contains(&n);
    if value.as_u64().is_some_and(good) {
        return Ok(());
    }
    Err(format!(
        "{name} must be from {low} to {high}, not {}",
        shown(value)
    ))
}

fn shown(value: &Value) -> String {
    crate::redact::single_line(&value.to_string(), 40)
}

/// What the rules document's `tester` section sets for `host`, by figure, and the names
/// there that this version does not know. What is there in another shape, null too, is an
/// error, and never the same as absent.
pub(crate) fn of_host(section: Option<&Value>, host: &str) -> Result<(Value, Vec<String>), String> {
    let (mut set, mut unknown) = (json!({}), Vec::new());
    let Some(section) = section else {
        return Ok((set, unknown));
    };
    let Some(rows) = section.as_object() else {
        return Err(format!(
            "tester must be a table of figures, not {}",
            shown(section)
        ));
    };
    for (name, hosts) in rows {
        if matches!(
            name.as_str(),
            "step_min_jobs"
                | "step_cpu_sample_ms"
                | "step_cpu_burst_ms"
                | "step_wait_report_cores"
                | "step_sdk_jobs"
        ) {
            continue;
        }
        if name == "jobs_by_step" {
            let hosts = hosts
                .as_object()
                .ok_or("jobs_by_step must be a table by host")?;
            if let Some(value) = hosts.get(host) {
                set[name] = value.clone();
            }
            continue;
        }
        if let Some(&(name, low, high)) = FIGURES
            .iter()
            .chain(OPERATING)
            .find(|(known, ..)| known == name)
        {
            let Some(hosts) = hosts.as_object() else {
                return Err(format!(
                    "{name} must have a value for each host, not {}",
                    shown(hosts)
                ));
            };
            if let Some(value) = hosts.get(host) {
                range(name, value, low, high)?;
                set[name] = value.clone();
            }
            continue;
        }
        match name.as_str() {
            "after_failure" => {
                let Some(hosts) = hosts.as_object() else {
                    return Err(format!(
                        "after_failure must have a value for each host, not {}",
                        shown(hosts)
                    ));
                };
                if let Some(value) = hosts.get(host) {
                    parse_after_failure(value)?;
                    set["after_failure"] = value.clone();
                }
            }
            "after_failure_minutes" => {
                let Some(hosts) = hosts.as_object() else {
                    return Err(format!(
                        "after_failure_minutes must have a value for each host, not {}",
                        shown(hosts)
                    ));
                };
                if let Some(value) = hosts.get(host) {
                    range("after_failure_minutes", value, 0, MAX_AFTER_FAILURE_MINUTES)?;
                    set["after_failure_minutes"] = value.clone();
                }
            }
            _ => {
                if !hosts[host].is_null() {
                    unknown.push(crate::redact::single_line(name, 40));
                }
            }
        }
    }
    Ok((set, unknown))
}

fn parse_after_failure(value: &Value) -> Result<AfterFailure, String> {
    value.as_str().and_then(AfterFailure::parse).ok_or_else(|| {
        format!(
            "after_failure must be finish-running, go-on or stop, not {}",
            shown(value)
        )
    })
}

/// The host figures with the operating and failure overrides in place.
pub(crate) fn over_figures(file: &Figures, set: &Value) -> Result<Figures, String> {
    let mut out = file.clone();
    apply_operating(&mut out, set)?;
    if let Some(value) = set.get("after_failure") {
        out.after_failure = parse_after_failure(value)?;
    }
    if let Some(value) = set.get("after_failure_minutes") {
        range("after_failure_minutes", value, 0, MAX_AFTER_FAILURE_MINUTES)?;
        out.after_failure_minutes = value.as_u64().unwrap() as u32;
    }
    Ok(out)
}

/// `file`, the host file's figures, with those of `set` in their place.
pub(crate) fn over(file: &Builder, set: &Value) -> Result<Builder, String> {
    let mut both = json!(file);
    if let Some(value) = set.get("jobs_by_step") {
        both["jobs_by_step"] = value.clone();
    }
    for (name, ..) in FIGURES {
        if let Some(value) = set.get(name) {
            both[name] = value.clone();
        }
    }
    serde_json::from_value(both).map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    const RAM: u64 = 128 << 30;

    fn read(text: &str) -> Builder {
        toml::from_str(text).unwrap()
    }

    #[test]
    fn retired_job_floor_is_read_but_never_applied() {
        let file: Builder = toml::from_str("step_min_jobs=16").unwrap();
        assert!(json!(file).get("step_min_jobs").is_none());
        let section = json!({"step_min_jobs":{"a":8}});
        let (set, unknown) = of_host(Some(&section), "a").unwrap();
        let cfg = over(&file, &set).unwrap();
        assert!(unknown.is_empty());
        assert_eq!(Rules::new(&cfg, RAM).unwrap().jobs, 8);
    }

    #[test]
    fn invalid_step_overrides_are_refused() {
        for (name, count) in [("bad name", 4), ("compile", 0), ("compile", 1025)] {
            let mut cfg = Builder::default();
            cfg.jobs_by_step.insert(name.into(), count);
            let error = Rules::new(&cfg, RAM).unwrap_err();
            assert!(error.contains("jobs_by_step"), "{error}");
        }
    }

    #[test]
    fn named_job_counts_are_selected_by_host() {
        let section = json!({"jobs_by_step":{"a":{"test":12},"b":{"test":4}}});
        let (set, unknown) = of_host(Some(&section), "a").unwrap();
        let cfg = over(&Builder::default(), &set).unwrap();
        assert!(unknown.is_empty());
        let rules = Rules::new(&cfg, RAM).unwrap();
        assert_eq!(rules.report()["jobs_by_step"]["test"], 12);
    }

    #[test]
    fn every_figure_is_a_setting_with_the_builders_default() {
        let set = json!(Builder::default());
        let names = set.as_object().unwrap().keys().map(String::as_str);
        let mut names: Vec<_> = names.filter(|n| *n != "concurrency").collect();
        let mut known: Vec<_> = all().map(|(name, ..)| name).collect();
        known.sort_unstable();
        names.sort_unstable();
        assert_eq!(names, known);

        let rules = Rules::new(&Builder::default(), RAM).unwrap();
        let reserve = if cfg!(target_os = "linux") { 24 } else { 16 };
        assert_eq!(rules.total, (128 - reserve) << 30);
        assert_eq!(
            rules.to_string(),
            format!(
                "step_pool_gib=0 step_reserve_gib={reserve} step_backfill_seconds=120 \
                 slots=1 short_slots=1 short_minutes=6 step_jobs=8 step_count_percent=100 step_small_mib=1024 step_peak_runs=10 step_peak_margin_percent=10 \
                 step_peak_margin_mib=256 step_unmeasured_gib=32 \
                 step_poll_ms=1000 short_wait_seconds=180 step_memory_wait_minutes=5"
            )
        );
        // A misspelt one is refused, as in the builder's host file.
        assert!(toml::from_str::<Builder>("step_min_job=1").is_err());
    }

    /// The document that sets them says the same of each.
    #[test]
    fn the_figures_are_those_of_the_rules_contract() {
        let schema: Value = serde_json::from_str(include_str!(
            "../../../../contracts/rules/doc.rules.v2.schema.json"
        ))
        .unwrap();
        let rows = schema["properties"]["tester"]["properties"].as_object();
        let rows = rows.unwrap();
        // The contract can add settings before this reader implements them.
        // Check the bounds of every figure we consume.
        for (name, low, high) in FIGURES.into_iter().chain(OPERATING.iter().copied()) {
            // The contract gets these two in a change of its own (hgl-ai#6528).
            if matches!(name, "short_slots" | "short_minutes") && !rows.contains_key(name) {
                continue;
            }
            let row = &rows[name]["additionalProperties"];
            assert_eq!(row["minimum"], low, "{name}");
            match name {
                "step_peak_margin_percent" => assert!(row["maximum"].as_u64() > Some(high.into())),
                _ => assert_eq!(row["maximum"], high, "{name}"),
            }
        }
        // Companion `unit:contracts` issue hgl-ai#5714 adds `after_failure` and
        // `after_failure_minutes` to `doc.rules.v2.schema.json`; validate both once present.
        if let Some(prop) = rows.get("after_failure") {
            let values: Vec<_> = prop["additionalProperties"]["enum"]
                .as_array()
                .unwrap()
                .iter()
                .map(|v| v.as_str().unwrap())
                .collect();
            assert_eq!(values, AfterFailure::ALL);
        }
        if let Some(prop) = rows.get("after_failure_minutes") {
            let entry = &prop["additionalProperties"];
            assert_eq!(entry["minimum"], 0);
            assert_eq!(entry["maximum"], MAX_AFTER_FAILURE_MINUTES);
        }
        let poll =
            &schema["properties"]["builder"]["properties"]["step_poll_ms"]["additionalProperties"];
        assert_eq!(poll["minimum"], 100, "builder.step_poll_ms");
        assert_eq!(poll["maximum"], 60_000, "builder.step_poll_ms");
    }

    #[test]
    fn after_failure_figures_are_set_per_host_and_validated() {
        for mode in AfterFailure::ALL {
            let section = json!({
                "after_failure": {"host-a": mode, "host-b": "bad"},
                "after_failure_minutes": {"host-a": 10, "host-b": "bad"},
            });
            let (set, unknown) = of_host(Some(&section), "host-a").unwrap();
            assert!(unknown.is_empty());
            assert_eq!(
                set,
                json!({"after_failure": mode, "after_failure_minutes": 10})
            );
            let merged = over_figures(&Figures::default(), &set).unwrap();
            assert_eq!(merged.after_failure.as_str(), mode);
            assert_eq!(merged.after_failure_minutes, 10);
        }
        for mins in [0u32, 1440] {
            let section = json!({"after_failure_minutes": {"h": mins}});
            let (set, _) = of_host(Some(&section), "h").unwrap();
            let merged = over_figures(&Figures::default(), &set).unwrap();
            assert_eq!(merged.after_failure_minutes, mins);
        }
        for bad in [json!("keep-going"), json!(1), json!(null), json!(true)] {
            let section = json!({"after_failure": {"h": bad}});
            let why = of_host(Some(&section), "h").unwrap_err();
            assert!(
                why.starts_with("after_failure must be finish-running, go-on or stop, not "),
                "{why}"
            );
        }
        for bad in [json!(1441), json!(-1), json!("5"), json!(null)] {
            let section = json!({"after_failure_minutes": {"h": bad}});
            let why = of_host(Some(&section), "h").unwrap_err();
            assert!(
                why.starts_with("after_failure_minutes must be from 0 to 1440, not "),
                "{why}"
            );
        }
        for bad in [
            json!({"after_failure": "stop"}),
            json!({"after_failure_minutes": 5}),
        ] {
            assert!(of_host(Some(&bad), "h").is_err(), "{bad}");
        }
    }

    #[test]
    fn the_host_file_sets_the_times_of_the_readings() {
        for (name, low, high) in HOST_FIGURES
            .into_iter()
            .chain([("step_poll_ms", 100, 60_000)])
        {
            for value in [low, high] {
                let rules = Rules::new(&read(&format!("{name}={value}")), RAM).unwrap();
                assert_eq!(rules.report()[name], value, "{name}");
            }
            for bad in [low.checked_sub(1), high.checked_add(1)]
                .into_iter()
                .flatten()
            {
                let why = Rules::new(&read(&format!("{name}={bad}")), RAM).unwrap_err();
                assert!(why.starts_with(name), "{why}");
            }
        }
    }

    #[test]
    fn each_figure_can_be_set_for_a_host_and_zero_switches_its_rule_off() {
        for (name, low, high) in FIGURES {
            for value in [low, high] {
                let section = json!({name:{"host-a":value,"host-b":"other"}});
                let (set, unknown) = of_host(Some(&section), "host-a").unwrap();
                assert_eq!((&set, unknown.len()), (&json!({name:value}), 0));
                // A reserve of the highest value leaves nothing, which is refused.
                match Rules::new(&over(&Builder::default(), &set).unwrap(), RAM) {
                    Ok(rules) => assert_eq!(rules.report()[name], value, "{name}"),
                    Err(why) => assert!(name == "step_reserve_gib" && value == high, "{why}"),
                }
            }
        }
        let off = read(
            "step_pool_gib=0\nstep_reserve_gib=0\nstep_backfill_seconds=0\n\
             step_peak_margin_percent=0\nstep_peak_margin_mib=0",
        );
        let rules = Rules::new(&off, RAM).unwrap();
        assert_eq!((rules.total, rules.backfill), (RAM, Duration::MAX));
        assert_eq!(rules.above(5, 100), 5);
        // The share of a large peak, and at least the set amount of a small one.
        let usual = Rules::of(RAM);
        assert_eq!(usual.above(20 << 30, 100), 22 << 30);
        assert_eq!(usual.above(100 << 20, 100), 356 << 20);
        assert_eq!(usual.above(20 << 30, 50), 11 << 30);
    }

    #[test]
    fn standby_delay_uses_the_host_file() {
        let section = json!({"standby_return_seconds":{"h":20}});
        let (set, unknown) = of_host(Some(&section), "h").unwrap();
        assert_eq!(set, json!({}));
        assert_eq!(unknown, ["standby_return_seconds"]);

        let file: Figures = toml::from_str("standby_return_seconds = 7").unwrap();
        let restored = over_figures(&file, &json!({"standby_return_seconds":20})).unwrap();
        assert_eq!(restored.standby_return_seconds, 7);
    }

    #[test]
    fn a_bad_value_names_its_figure_and_an_unknown_one_is_told() {
        for bad in [json!(1025), json!(-1), json!("2"), json!(2.5), json!(null)] {
            let why = of_host(Some(&json!({"step_jobs":{"h":bad}})), "h").unwrap_err();
            assert!(why.starts_with("step_jobs must be from 1 to 1024, not "));
        }
        // Another shape is not the same as no value, which would bring the file's back.
        for bad in [
            json!(null),
            json!(40),
            json!([]),
            json!({"step_pool_gib":40}),
        ] {
            assert!(of_host(Some(&bad), "h").is_err(), "{bad}");
        }
        let section = json!({"step_later":{"h":1},"step_small_mib":{"x":1},
            "step_jobs":{"x":7}});
        let (set, unknown) = of_host(Some(&section), "h").unwrap();
        assert_eq!((set, unknown), (json!({}), vec!["step_later".to_owned()]));
        assert_eq!(of_host(None, "h").unwrap().0, json!({}));

        // The host file may name more memory than the document, and nothing else.
        let most = u32::MAX;
        let large = Rules::new(&read(&format!("step_pool_gib={most}")), RAM).unwrap();
        assert_eq!(large.total, Rules::new(&read(""), RAM).unwrap().total);
        for bad in ["step_peak_runs=1001", "step_unmeasured_gib=0"] {
            let why = Rules::new(&read(bad), RAM).unwrap_err();
            assert!(why.starts_with(bad.split('=').next().unwrap()), "{why}");
        }
    }

    #[test]
    fn the_pool_is_held_by_its_own_size_by_the_reserve_or_by_both() {
        for (pool, held) in [
            (0, (false, true)),
            (47, (true, false)),
            (48, (true, true)),
            (49, (false, true)),
        ] {
            let file = read(&format!("step_reserve_gib=16\nstep_pool_gib={pool}"));
            let rules = Rules::new(&file, 64 << 30).unwrap();
            assert_eq!((rules.capped, rules.reserve_binds), held, "{pool}");
        }
    }

    #[test]
    fn a_configured_reserve_applies_on_macos_too() {
        let ram = 256 << 30;
        // A configured reserve wins on either platform; the defaults differ.
        assert_eq!(host_reserve(ram, Some(16), false), 16 << 30);
        assert_eq!(host_reserve(ram, None, false), 32 << 30);
        assert_eq!(host_reserve(16 << 30, None, true), 4 << 30);
        assert_eq!(host_reserve(ram, None, true), 24 << 30);
        assert_eq!(host_reserve(ram, Some(12), true), 12 << 30);
    }
}
