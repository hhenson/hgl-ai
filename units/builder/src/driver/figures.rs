//! Every figure of the step admission rules is a setting (hgl-ai#3128): `resources` of
//! the host file at the start, then `builder.<figure>.<host>` of the rules document,
//! which applies to waiting steps while the builder runs. 0 switches a rule off.
use crate::{build::AdmissionWait, config::Builder, exec::ARTIFACT_LIMIT};
use serde_json::{Value, json};
use std::time::Duration;

/// The limit of a step without `memcap_gb`.
const LIMIT_GIB: u32 = crate::recipe::DEFAULT_MEMCAP_GB as u32;

/// The highest CPU weight that systemd takes.
pub(crate) const MOST_CPU_WEIGHT: u32 = 10_000;

/// Each figure with its lowest and highest value in the rules document.
pub(crate) const FIGURES: [(&str, u32, u32); 25] = [
    ("step_pool_gib", 0, 65_536),
    ("step_reserve_gib", 0, 65_536),
    ("step_idle_min_percent", 1, 100),
    ("step_idle_wait_seconds", 1, u32::MAX),
    ("step_backfill_seconds", 0, u32::MAX),
    ("step_count_percent", 1, 100),
    ("step_small_mib", 0, 1 << 20),
    ("step_small_total_mib", 0, 1 << 20),
    ("step_growth_percent", 0, 100),
    ("step_growth_largest_percent", 0, 100),
    ("step_peak_margin_percent", 0, u32::MAX),
    ("step_peak_margin_mib", 0, 1 << 20),
    // More than its limit no step can use.
    ("step_unmeasured_gib", 1, LIMIT_GIB),
    ("step_peak_runs", 0, 1000),
    ("step_peaks_kept", 0, 1000),
    ("slots", 1, u32::MAX),
    ("step_jobs", 1, 1024),
    ("step_max_parallel", 0, 1024),
    // How often to check a peer for released memory.
    ("step_poll_ms", 100, 60_000),
    ("resource_store_mib", 0, 1 << 20),
    ("step_artifacts_mib", 0, 1 << 20),
    ("step_artifacts_listed", 0, 1 << 20),
    ("step_wait_report_gib", 0, 65_536),
    ("build_cpu_weight", 1, MOST_CPU_WEIGHT),
    ("gate_cpu_weight", 1, MOST_CPU_WEIGHT),
];

/// The figures in force, as admission uses them.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Rules {
    /// The pool's size, and the setting that caps it (0: only the reserve does).
    pub total: u64,
    pub pool_gib: u32,
    /// Memory the host keeps outside the pool.
    pub reserve: u64,
    /// How long a fixed request may wait only on MemAvailable in an idle pool.
    pub idle_wait: Duration,
    /// Required fraction of a whole-pool job estimate for exclusive admission.
    pub idle_min_percent: u32,
    /// How long smaller requests may pass a waiting one. `MAX`: always.
    pub backfill: Duration,
    pub count_percent: u32,
    /// A step that asks at most `small` may pass a request that does not fit after
    /// that, while such steps hold at most `passed` together (hgl-ai#3155).
    pub small: u64,
    pub passed: u64,
    /// Share of the running steps' summed growth held back ([`super::capacity::Growth`]).
    /// The default is as measured for v2 on a full Linux builder on 22 December 2026:
    /// within five minutes running steps together grew by 8% of their summed expected
    /// growth at the median and 21% at p90 (hgl-ai#3066).
    pub growth_percent: u32,
    /// The least held back, as a share of the largest growth of one step.
    pub largest_percent: u32,
    /// Added to the highest of a step's last `peak_runs` measured peaks, in percent of it.
    pub margin: u32,
    /// The least that is added, in bytes.
    pub least_margin: u64,
    pub peak_runs: usize,
    /// What a step without a measured run reserves where its recipe sets no `memcap_gb`.
    pub unmeasured: u64,
    /// The measured runs kept for each step, so that a higher `peak_runs` finds them. Never
    /// fewer than that.
    pub peaks_kept: usize,
    /// Default job count when the recipe omits it.
    pub jobs: usize,
    pub slots: u32,
    pub jobs_by_step: std::sync::Arc<std::collections::BTreeMap<String, u32>>,
    /// Steps that one build runs at a time.
    pub parallel: usize,
    /// Interval for checking a memory release by a peer process.
    pub poll: Duration,
    /// See [`artifacts`]. Admission does not use it.
    pub artifacts: u64,
    /// See [`artifacts_listed`]. Admission does not use it.
    pub artifacts_listed: usize,
    pub resource_store: u64,
    /// How far a memory figure of the pool, in bytes, moves before a
    /// waiting build shows them again ([`Rules::wait_moved`]).
    pub report_bytes: u64,
    /// The CPU weights of a build and of a landing's gate ([`super::weights`]). Admission
    /// does not use them.
    pub build_cpu_weight: u32,
    pub gate_cpu_weight: u32,
}

pub(super) fn above(peak: u64, margin: u32, least_margin: u64) -> u64 {
    let share = peak.saturating_mul(margin.into()).div_ceil(100);
    peak.saturating_add(share.max(least_margin))
}

impl Rules {
    /// A pool of `total` with every other figure at its default.
    pub fn of(total: u64) -> Self {
        Self {
            total,
            pool_gib: 0,
            reserve: 0,
            idle_min_percent: 50,
            idle_wait: Duration::from_secs(30 * 60),
            backfill: Duration::from_secs(120),
            count_percent: 100,
            small: 1 << 30,
            passed: 4 << 30,
            growth_percent: 25,
            largest_percent: 100,
            margin: 10,
            least_margin: 256 << 20,
            unmeasured: u64::from(LIMIT_GIB) << 30,
            peak_runs: 10,
            peaks_kept: 50,
            jobs: 8,
            slots: 1,
            jobs_by_step: Default::default(),
            parallel: 8,
            poll: Duration::from_secs(1),
            artifacts: ARTIFACT_LIMIT,
            artifacts_listed: crate::build::DEFAULT_ARTIFACTS_LISTED,
            resource_store: resource_store(&Builder::default()),
            report_bytes: 4 << 30,
            // systemd's own default. All author runs together have 25 (hgl-ai#6632).
            build_cpu_weight: 100,
            gate_cpu_weight: 400,
        }
    }

    /// Serial lanes use the same job policy without any memory figures.
    pub(crate) fn unpooled(cfg: &Builder) -> Self {
        let defaults = Self::of(0);
        Self {
            jobs_by_step: cfg.jobs_by_step.clone().into(),
            slots: cfg.slots.unwrap_or(cfg.concurrency.max(1)),
            jobs: cfg.step_jobs.map_or(defaults.jobs, |n| n as usize),
            ..defaults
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
        let total = pool.min(ram.saturating_sub(reserve));
        if total == 0 {
            return Err("step_reserve_gib leaves no memory for steps".into());
        }
        let was = Self {
            total,
            ..Self::unpooled(cfg)
        };
        let ms = |set: Option<u32>, was| set.map_or(was, |n| Duration::from_millis(n.into()));
        let mib = |set: Option<u32>, was| set.map_or(was, |n| u64::from(n) << 20);
        // 0 sets no limit.
        let most = |set: Option<u32>, was| match set {
            Some(0) => usize::MAX,
            set => set.map_or(was, |n| n as usize),
        };
        let runs = |set: Option<u32>, was| set.map_or(was, |n| n as usize);
        let peak_runs = runs(cfg.step_peak_runs, was.peak_runs);
        Ok(Self {
            total,
            pool_gib,
            reserve,
            idle_min_percent: cfg.step_idle_min_percent.unwrap_or(was.idle_min_percent),
            idle_wait: cfg
                .step_idle_wait_seconds
                .map_or(was.idle_wait, |n| Duration::from_secs(n.into())),
            backfill: match cfg.step_backfill_seconds {
                Some(0) => Duration::MAX,
                set => set.map_or(was.backfill, |n| Duration::from_secs(n.into())),
            },
            count_percent: cfg.step_count_percent.unwrap_or(was.count_percent),
            small: mib(cfg.step_small_mib, was.small),
            passed: mib(cfg.step_small_total_mib, was.passed),
            growth_percent: cfg.step_growth_percent.unwrap_or(was.growth_percent),
            largest_percent: (cfg.step_growth_largest_percent).unwrap_or(was.largest_percent),
            margin: cfg.step_peak_margin_percent.unwrap_or(was.margin),
            least_margin: mib(cfg.step_peak_margin_mib, was.least_margin),
            unmeasured: (cfg.step_unmeasured_gib).map_or(was.unmeasured, |n| u64::from(n) << 30),
            peak_runs,
            peaks_kept: runs(cfg.step_peaks_kept, was.peaks_kept).max(peak_runs),
            jobs_by_step: was.jobs_by_step,
            jobs: was.jobs,
            slots: was.slots,
            parallel: most(cfg.step_max_parallel, was.parallel),
            poll: ms(cfg.step_poll_ms, was.poll),
            artifacts: artifacts(cfg)?,
            artifacts_listed: artifacts_listed(cfg)?,
            resource_store: resource_store(cfg),
            report_bytes: (cfg.step_wait_report_gib)
                .map_or(was.report_bytes, |n| u64::from(n) << 30),
            build_cpu_weight: cfg.build_cpu_weight.unwrap_or(was.build_cpu_weight),
            gate_cpu_weight: cfg.gate_cpu_weight.unwrap_or(was.gate_cpu_weight),
        })
    }

    /// Whether a build whose record shows the wait `shown` writes `new`: what holds the
    /// step changed, or a figure moved far enough, so that a long wait does not rewrite
    /// the record at each look. One that did not move never counts, also with 0.
    pub fn wait_moved(&self, new: Option<&AdmissionWait>, shown: Option<&AdmissionWait>) -> bool {
        let (new, old) = match (new, shown) {
            (Some(new), Some(old)) => (new, old),
            (new, old) => return new.is_some() != old.is_some(),
        };
        // A figure that appears or goes away is a change too.
        let far = |a: Option<u64>, b: Option<u64>, least: u64| match (a, b) {
            (Some(a), Some(b)) => a.abs_diff(b) >= least.max(1),
            (a, b) => a.is_some() != b.is_some(),
        };
        let bytes = |a, b| far(a, b, self.report_bytes);
        new.jobs != old.jobs
            || new.other_jobs != old.other_jobs
            || new.held_jobs != old.held_jobs
            || new.step != old.step
            || new.reason != old.reason
            || new.request_bytes != old.request_bytes
            || new.pool_bytes != old.pool_bytes
            || new.ahead_bytes != old.ahead_bytes
            || new.unread_steps != old.unread_steps
            || bytes(new.charged_bytes, old.charged_bytes)
            || bytes(new.resident_bytes, old.resident_bytes)
            || bytes(new.available_bytes, old.available_bytes)
    }

    /// The figures under their settings' names.
    pub fn report(&self) -> Value {
        let whole = |n: u64, unit: u64| match n % unit {
            0 => json!(n / unit),
            _ => json!((n as f64 / unit as f64 * 100.0).round() / 100.0),
        };
        let off = |n: usize| if n == usize::MAX { 0 } else { n };
        let backfill = match self.backfill {
            Duration::MAX => 0,
            bound => bound.as_secs(),
        };
        let mut report = json!({
            "step_pool_gib": self.pool_gib,
            "step_reserve_gib": whole(self.reserve, 1 << 30),
            "step_idle_min_percent": self.idle_min_percent,
            "step_idle_wait_seconds": self.idle_wait.as_secs(),
            "step_backfill_seconds": backfill,
            "step_count_percent": self.count_percent,
            "step_small_mib": self.small >> 20,
            "step_small_total_mib": self.passed >> 20,
            "step_growth_percent": self.growth_percent,
            "step_growth_largest_percent": self.largest_percent,
            "step_peak_margin_percent": self.margin,
            "step_peak_margin_mib": self.least_margin >> 20,
            "step_unmeasured_gib": self.unmeasured >> 30,
            "step_peak_runs": self.peak_runs,
            "step_peaks_kept": self.peaks_kept,
            "slots": self.slots,
            "step_jobs": self.jobs,
            "step_max_parallel": off(self.parallel),
            "step_poll_ms": self.poll.as_millis() as u64,
            "resource_store_mib": artifacts_mib(self.resource_store),
            "step_artifacts_mib": artifacts_mib(self.artifacts),
            "step_artifacts_listed": artifacts_listed_setting(self.artifacts_listed),
            "step_wait_report_gib": self.report_bytes >> 30,
            "build_cpu_weight": self.build_cpu_weight,
            "gate_cpu_weight": self.gate_cpu_weight,
        });
        if !self.jobs_by_step.is_empty() {
            report["jobs_by_step"] = json!(&*self.jobs_by_step);
        }
        report
    }
}

/// What the artifacts of one step may take together, in bytes (hgl-ai#3897). `MAX`: no
/// limit. A lane without a step pool has this figure too.
pub(crate) fn artifacts(cfg: &Builder) -> Result<u64, String> {
    check(cfg)?;
    Ok(match cfg.step_artifacts_mib {
        None => ARTIFACT_LIMIT,
        Some(0) => u64::MAX,
        Some(mib) => u64::from(mib) << 20,
    })
}

/// How many artifact paths each step and failed attempt lists in hub records (hgl-ai#8916).
/// `usize::MAX`: no cut (setting `0`).
pub(crate) fn artifacts_listed(cfg: &Builder) -> Result<usize, String> {
    check(cfg)?;
    Ok(match cfg.step_artifacts_listed {
        None => crate::build::DEFAULT_ARTIFACTS_LISTED,
        Some(0) => usize::MAX,
        Some(n) => n as usize,
    })
}

/// That limit as its setting has it (`0` means no cut).
pub(crate) fn artifacts_listed_setting(limit: usize) -> usize {
    if limit == usize::MAX { 0 } else { limit }
}

pub(crate) fn resource_store(cfg: &Builder) -> u64 {
    match cfg.resource_store_mib.unwrap_or(1024) {
        0 => u64::MAX,
        mib => u64::from(mib) << 20,
    }
}

/// That limit as its setting has it.
pub(crate) fn artifacts_mib(bytes: u64) -> u64 {
    if bytes == u64::MAX { 0 } else { bytes >> 20 }
}

/// Memory the host keeps outside the step pool: `step_reserve_gib` where set, so a
/// build-only Mac can give steps nearly all of it (hgl-ai#2364); else 24 GiB on
/// Linux and an eighth of RAM on macOS.
pub(super) fn host_reserve(ram: u64, configured: Option<u32>, linux: bool) -> u64 {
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
    for (name, low, high) in FIGURES {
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
    value.to_string().chars().take(40).collect()
}

/// `start` with the figures that the rules document's `builder` section has for `host`,
/// and the names there that this version does not know. What is absent is as the start has
/// it. What is there in another shape is an error, and never the same as absent.
pub(crate) fn live(
    start: &Builder,
    section: &Value,
    host: &str,
) -> Result<(Builder, Vec<String>), String> {
    let mut set = json!(start);
    let mut unknown = Vec::new();
    if !section.is_object() && !section.is_null() {
        return Err(format!(
            "builder must be a table of figures, not {}",
            shown(section)
        ));
    }
    for (name, hosts) in section.as_object().into_iter().flatten() {
        if crate::operating::NAMES.contains(&name.as_str())
            || matches!(
                name.as_str(),
                "test_slots"
                    | "queue_order"
                    | "queue_wait_minutes"
                    | "step_min_jobs"
                    | "step_cpu_sample_ms"
                    | "step_cpu_burst_ms"
                    | "step_wait_report_cores"
                    | "step_sdk_jobs"
            )
        {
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
        let Some(&(name, low, high)) = FIGURES.iter().find(|(known, ..)| known == name) else {
            if !hosts[host].is_null() {
                unknown.push(crate::redact::single_line(name, 40));
            }
            continue;
        };
        let Some(hosts) = hosts.as_object() else {
            return Err(format!(
                "{name} must have a value for each host, not {}",
                shown(hosts)
            ));
        };
        let Some(value) = hosts.get(host) else {
            continue;
        };
        range(name, value, low, high)?;
        set[name] = value.clone();
    }
    let set = serde_json::from_value(set).map_err(|e| e.to_string())?;
    Ok((set, unknown))
}

/// The figures of `section` for `host` alone, by name.
pub(crate) fn of_host(section: &Value, host: &str) -> Value {
    let set = FIGURES.iter().filter_map(|(name, ..)| {
        let value = section.get(name)?.get(host)?;
        Some(((*name).to_owned(), value.clone()))
    });
    let mut result = Value::Object(set.collect());
    for name in [
        "jobs_by_step",
        "test_slots",
        "queue_order",
        "queue_wait_minutes",
    ]
    .into_iter()
    .chain(crate::operating::NAMES)
    {
        if let Some(value) = section.get(name).and_then(|v| v.get(host)) {
            result[name] = value.clone();
        }
    }
    result
}

/// The section that sets for `host` what [`of_host`] gave.
pub(crate) fn section_of(set: &Value, host: &str) -> Value {
    let hosts = set.as_object().into_iter().flatten();
    let section = hosts.map(|(name, value)| (name.clone(), json!({host:value})));
    Value::Object(section.collect())
}

#[cfg(test)]
mod tests {
    use super::*;
    const RAM: u64 = 128 << 30;

    #[test]
    fn retired_job_floor_is_read_but_never_applied() {
        let file: Builder = toml::from_str("step_min_jobs=16").unwrap();
        assert!(json!(file).get("step_min_jobs").is_none());
        let section = json!({"step_min_jobs":{"a":8}});
        let (cfg, unknown) = live(&file, &section, "a").unwrap();
        assert!(unknown.is_empty());
        assert_eq!(Rules::new(&cfg, RAM).unwrap().jobs, 8);
    }

    #[test]
    fn default_and_named_job_counts_are_clamped_to_the_host() {
        let mut cfg = Builder {
            step_jobs: Some(9),
            ..Default::default()
        };
        let recipe =
            crate::Recipe::parse("repo='demo'\n[[step]]\nname='test'\nrun='true'").unwrap();
        let jobs = |cfg: &Builder| Rules::new(cfg, RAM).unwrap().jobs_for(&recipe.steps[0], 8);
        assert_eq!(jobs(&cfg), Ok(8));
        cfg.jobs_by_step.insert("test".into(), 10);
        assert_eq!(jobs(&cfg), Ok(8));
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
        let (cfg, unknown) = live(&Builder::default(), &section, "a").unwrap();
        assert_eq!(of_host(&section, "a"), json!({"jobs_by_step":{"test":12}}));
        assert!(unknown.is_empty());
        let rules = Rules::new(&cfg, RAM).unwrap();
        assert_eq!(rules.report()["jobs_by_step"]["test"], 12);
    }

    #[test]
    fn every_figure_is_a_setting_with_todays_value_as_its_default() {
        let set = json!(Builder::default());
        let mut names: Vec<_> = set
            .as_object()
            .unwrap()
            .keys()
            .map(String::as_str)
            .collect();
        names.retain(|n| *n != "concurrency");
        let mut known = FIGURES.map(|(name, ..)| name);
        known.sort_unstable();
        names.sort_unstable();
        assert_eq!(names, known);

        let cfg = Builder::default();
        let rules = Rules::new(&cfg, RAM).unwrap();
        let reserve = if cfg!(target_os = "linux") { 24 } else { 16 };
        assert_eq!(rules.total, (128 - reserve) << 30);
        assert_eq!(
            rules.report(),
            json!({"step_pool_gib":0,"step_reserve_gib":reserve,"step_backfill_seconds":120,"step_idle_wait_seconds":1800,"step_idle_min_percent":50,
                "step_count_percent":100,"step_small_mib":1024,"step_small_total_mib":4096,"step_growth_percent":25,
                "step_growth_largest_percent":100,
                "step_peak_margin_percent":10,"step_peak_margin_mib":256,"step_unmeasured_gib":32,
                "step_peak_runs":10,"step_peaks_kept":50,"slots":1,"step_jobs":8,
                "step_max_parallel":8,
                "step_poll_ms":1000,"step_artifacts_mib":256,"step_artifacts_listed":20,"resource_store_mib":1024,
                "step_wait_report_gib":4,"build_cpu_weight":100,"gate_cpu_weight":400})
        );
    }

    #[test]
    fn each_figure_can_be_set_and_zero_switches_its_rule_off() {
        for (name, low, high) in FIGURES {
            for value in [low, high] {
                let section = json!({name:{"host-a":value,"host-b":"other"}});
                let (cfg, unknown) = live(&Builder::default(), &section, "host-a").unwrap();
                assert!(unknown.is_empty());
                // As many runs are kept as are used.
                let value = match name {
                    "step_peaks_kept" => value.max(10),
                    _ => value,
                };
                // A reserve of the highest value leaves nothing, which is refused.
                match Rules::new(&cfg, RAM) {
                    Ok(rules) => assert_eq!(rules.report()[name], value, "{name}"),
                    Err(why) => assert!(name == "step_reserve_gib" && value == high, "{why}"),
                }
            }
        }
        let zero = FIGURES.map(|(name, low, _)| (name.to_owned(), json!({"host-a":low})));
        let section = Value::Object(zero.into_iter().collect());
        let (cfg, _) = live(&Builder::default(), &section, "host-a").unwrap();
        let rules = Rules::new(&cfg, RAM).unwrap();
        assert_eq!((rules.total, rules.reserve), (RAM, 0));
        assert_eq!(rules.backfill, Duration::MAX);
        assert_eq!(
            (
                rules.small,
                rules.passed,
                above(5, rules.margin, rules.least_margin)
            ),
            (0, 0, 5)
        );
        assert_eq!(rules.parallel, usize::MAX);
        assert_eq!(rules.artifacts, u64::MAX);
        assert_eq!(rules.artifacts_listed, usize::MAX);
        // The share of a large peak, and at least the set amount of a small one.
        let usual = Rules::of(RAM);
        assert_eq!(above(20 << 30, usual.margin, usual.least_margin), 22 << 30);
        assert_eq!(
            above(100 << 20, usual.margin, usual.least_margin),
            356 << 20
        );
        let more = Builder {
            step_peak_runs: Some(80),
            ..Default::default()
        };
        assert_eq!(Rules::new(&more, RAM).unwrap().peaks_kept, 80);
    }

    #[test]
    fn a_bad_value_names_its_figure_and_an_unknown_one_is_told() {
        let start = Builder {
            step_backfill_seconds: Some(60),
            ..Default::default()
        };
        for bad in [json!(101), json!(-1), json!("25"), json!(2.5), json!([])] {
            let why = live(&start, &json!({"step_growth_percent":{"h":bad}}), "h").unwrap_err();
            assert!(why.starts_with("step_growth_percent must be from 0 to 100, not "));
        }
        let bad = Builder {
            step_poll_ms: Some(0),
            ..start.clone()
        };
        let why = Rules::new(&bad, RAM).unwrap_err();
        assert_eq!(why, "step_poll_ms must be from 100 to 60000, not 0");
        // Another shape is not the same as no value, which would bring the start's back.
        for bad in [
            json!(40),
            json!([]),
            json!("off"),
            json!({"step_pool_gib":40}),
            json!({"step_pool_gib":null}),
            json!({"step_pool_gib":{"h":null}}),
        ] {
            assert!(live(&start, &bad, "h").is_err(), "{bad}");
        }
        // In the host file a misspelt one is refused, as in v2.
        assert!(serde_json::from_value::<Builder>(json!({"step_growht_percent":1})).is_err());
        // The start's own values stay where the document names none for this host.
        let section = json!({"step_later":{"h":1},"concurrency":{"h":9},"step_jobs":{"x":7},
            "author_steps":{"h":{"demo":[]}},"author_step_slots":{"h":{"demo":0}}});
        let (cfg, unknown) = live(&start, &section, "h").unwrap();
        assert_eq!(json!(cfg), json!(start));
        assert_eq!(unknown, ["concurrency", "step_later"]);
        assert_eq!(
            json!(live(&start, &Value::Null, "h").unwrap().0),
            json!(start)
        );
    }

    /// Such a host file started before the figures had ranges.
    #[test]
    fn a_host_file_may_name_more_memory_than_the_live_range() {
        let start = Builder {
            step_pool_gib: Some(u32::MAX),
            ..Default::default()
        };
        let none = Rules::new(&Builder::default(), RAM).unwrap();
        assert_eq!(Rules::new(&start, RAM).unwrap().total, none.total);
        let (cfg, _) = live(&start, &json!({"step_jobs":{"h":3}}), "h").unwrap();
        assert_eq!(Rules::new(&cfg, RAM).unwrap().jobs, 3);
        let section = json!({"step_pool_gib":{"h":u32::MAX}});
        assert!(live(&start, &section, "h").is_err());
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
