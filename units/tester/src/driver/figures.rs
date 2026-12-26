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

/// Each figure that the rules document can set, with its lowest and highest value there.
pub(crate) const FIGURES: [(&str, u32, u32); 8] = [
    ("step_pool_gib", 0, 65_536),
    ("step_reserve_gib", 0, 65_536),
    ("step_backfill_seconds", 0, u32::MAX),
    ("step_min_jobs", 0, 1024),
    ("step_peak_runs", 0, MOST_PEAK_RUNS),
    // The contract allows more, and leaves this limit to the tester.
    ("step_peak_margin_percent", 0, 1000),
    ("step_peak_margin_mib", 0, 1 << 20),
    // More than its limit no step can use.
    ("step_unmeasured_gib", 1, LIMIT_GIB),
];

/// The builder's figures that `tester` of doc.rules.v2 does not have: the host file alone
/// sets them.
const HOST_FIGURES: [(&str, u32, u32); 3] = [
    ("step_cpu_sample_ms", 100, 60_000),
    ("step_cpu_burst_ms", 10, 60_000),
    ("step_poll_ms", 100, 60_000),
];

fn all() -> impl Iterator<Item = (&'static str, u32, u32)> {
    FIGURES.into_iter().chain(HOST_FIGURES)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Times {
    /// The shortest interval of the average reading of idle cores.
    pub average: Duration,
    /// The same for the recent one: dispatches in one burst share a reading.
    pub recent: Duration,
    /// A run that waits on a pool shared with another process looks again this often for
    /// what that process released.
    pub poll: Duration,
}

impl Default for Times {
    fn default() -> Self {
        Self {
            average: Duration::from_secs(if cfg!(target_os = "macos") { 1 } else { 2 }),
            recent: Duration::from_millis(250),
            poll: Duration::from_secs(1),
        }
    }
}

/// The figures in force, as admission uses them.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Rules {
    /// The pool's size, and the setting that caps it (0: only the reserve does).
    pub total: u64,
    pub pool_gib: u32,
    /// Memory the host keeps outside the pool.
    pub reserve: u64,
    /// How long smaller requests may pass a waiting one. `MAX`: always.
    pub backfill: Duration,
    /// The least jobs of a step without `min_jobs`.
    pub min_jobs: usize,
    /// How many of a step's last measured runs count.
    pub peak_runs: u32,
    /// Added to the highest peak of those runs, in percent of it.
    pub margin: u32,
    /// The least that is added, in bytes.
    pub least_margin: u64,
    /// What a step without a measured run reserves where its recipe sets no `memcap_gb`.
    pub unmeasured: u64,
    pub times: Times,
}

impl Rules {
    /// A pool of `total` with every other figure at its default.
    pub fn of(total: u64) -> Self {
        Self {
            total,
            pool_gib: 0,
            reserve: 0,
            backfill: Duration::from_secs(120),
            min_jobs: 2,
            peak_runs: 10,
            margin: 10,
            least_margin: 256 << 20,
            unmeasured: u64::from(LIMIT_GIB) << 30,
            times: Times::default(),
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
        let was = Self::of(total);
        let ms = |set: Option<u32>, was| set.map_or(was, |n| Duration::from_millis(n.into()));
        Ok(Self {
            total,
            pool_gib,
            reserve,
            backfill: match cfg.step_backfill_seconds {
                Some(0) => Duration::MAX,
                set => set.map_or(was.backfill, |n| Duration::from_secs(n.into())),
            },
            min_jobs: cfg.step_min_jobs.map_or(was.min_jobs, |n| n as usize),
            peak_runs: cfg.step_peak_runs.unwrap_or(was.peak_runs),
            margin: cfg.step_peak_margin_percent.unwrap_or(was.margin),
            least_margin: (cfg.step_peak_margin_mib)
                .map_or(was.least_margin, |n| u64::from(n) << 20),
            unmeasured: (cfg.step_unmeasured_gib).map_or(was.unmeasured, |n| u64::from(n) << 30),
            times: Times {
                average: ms(cfg.step_cpu_sample_ms, was.times.average),
                recent: ms(cfg.step_cpu_burst_ms, was.times.recent),
                poll: ms(cfg.step_poll_ms, was.times.poll),
            },
        })
    }

    /// The same with a pool that leaves `scratch` bytes to scratch in memory.
    pub fn without(self, scratch: u64) -> Result<Self, String> {
        match self.total.saturating_sub(scratch) {
            0 => Err("scratch_memory_gib leaves no memory for steps".into()),
            total => Ok(Self { total, ..self }),
        }
    }

    /// A measured `peak` with its margin.
    pub fn above(&self, peak: u64) -> u64 {
        let share = peak.saturating_mul(self.margin.into()).div_ceil(100);
        peak.saturating_add(share.max(self.least_margin))
    }

    /// What `step` reserves before its first measured run.
    pub fn unmeasured(&self, step: &Step) -> u64 {
        match step.memcap_gb {
            Some(_) => step.memcap_bytes(),
            None => self.unmeasured,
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
        json!({
            "step_pool_gib": self.pool_gib,
            "step_reserve_gib": gib(self.reserve),
            "step_backfill_seconds": backfill,
            "step_min_jobs": self.min_jobs,
            "step_peak_runs": self.peak_runs,
            "step_peak_margin_percent": self.margin,
            "step_peak_margin_mib": self.least_margin >> 20,
            "step_unmeasured_gib": self.unmeasured >> 30,
            "step_cpu_sample_ms": self.times.average.as_millis() as u64,
            "step_cpu_burst_ms": self.times.recent.as_millis() as u64,
            "step_poll_ms": self.times.poll.as_millis() as u64,
        })
    }
}

impl std::fmt::Display for Rules {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let report = self.report();
        for (i, (name, ..)) in all().enumerate() {
            let space = if i == 0 { "" } else { " " };
            write!(f, "{space}{name}={}", report[name])?;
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
        if let Some(&(name, low, high)) = FIGURES.iter().find(|(known, ..)| known == name) {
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

/// `file`, the host file's `[tester]` figures, with `after_failure` and
/// `after_failure_minutes` from `set` in their place.
pub(crate) fn over_figures(file: &Figures, set: &Value) -> Result<Figures, String> {
    let mut out = file.clone();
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
    fn every_figure_is_a_setting_with_the_builders_default() {
        let set = json!(Builder::default());
        let names = set.as_object().unwrap().keys().map(String::as_str);
        let mut names: Vec<_> = names.filter(|n| *n != "concurrency").collect();
        let mut known: Vec<_> = all().map(|(name, ..)| name).collect();
        known.sort_unstable();
        names.sort_unstable();
        assert_eq!(names, known);

        let rules = Rules::new(&Builder::default(), RAM).unwrap();
        let sample = if cfg!(target_os = "macos") {
            1000
        } else {
            2000
        };
        let reserve = if cfg!(target_os = "linux") { 24 } else { 16 };
        assert_eq!(rules.total, (128 - reserve) << 30);
        assert_eq!(
            rules.to_string(),
            format!(
                "step_pool_gib=0 step_reserve_gib={reserve} step_backfill_seconds=120 \
                 step_min_jobs=2 step_peak_runs=10 step_peak_margin_percent=10 \
                 step_peak_margin_mib=256 step_unmeasured_gib=32 \
                 step_cpu_sample_ms={sample} step_cpu_burst_ms=250 step_poll_ms=1000"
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
        for (name, low, high) in FIGURES {
            let row = &rows[name]["additionalProperties"];
            assert_eq!(row["minimum"], low, "{name}");
            match name {
                "step_peak_margin_percent" => assert!(row["maximum"].as_u64() > Some(high.into())),
                _ => assert_eq!(row["maximum"], high, "{name}"),
            }
        }
        // Companion `unit:contracts` issue hgl-ai#5714 adds `after_failure` and
        // `after_failure_minutes` to `doc.rules.v2.schema.json` (kept separate under `one-area`);
        // validate both once present without breaking either PR.
        for (name, prop) in rows {
            if FIGURES.iter().any(|(known, ..)| known == name) {
                continue;
            }
            let entry = &prop["additionalProperties"];
            match name.as_str() {
                "after_failure" => {
                    let values: Vec<_> = entry["enum"]
                        .as_array()
                        .unwrap()
                        .iter()
                        .map(|v| v.as_str().unwrap())
                        .collect();
                    assert_eq!(values, AfterFailure::ALL);
                }
                "after_failure_minutes" => {
                    assert_eq!(entry["minimum"], 0);
                    assert_eq!(entry["maximum"], MAX_AFTER_FAILURE_MINUTES);
                }
                other => panic!("doc.rules.v2 has unknown tester figure {other}"),
            }
        }
        for (name, low, high) in HOST_FIGURES {
            assert!(!rows.contains_key(name), "the document sets {name} now");
            let row = &schema["properties"]["builder"]["properties"][name];
            let row = &row["additionalProperties"];
            assert_eq!(
                (&row["minimum"], &row["maximum"]),
                (&json!(low), &json!(high))
            );
        }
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
        for (name, low, high) in HOST_FIGURES {
            for value in [low, high] {
                let rules = Rules::new(&read(&format!("{name}={value}")), RAM).unwrap();
                assert_eq!(rules.report()[name], value, "{name}");
            }
            for bad in [low - 1, high + 1] {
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
        assert_eq!(rules.above(5), 5);
        // The share of a large peak, and at least the set amount of a small one.
        let usual = Rules::of(RAM);
        assert_eq!(usual.above(20 << 30), 22 << 30);
        assert_eq!(usual.above(100 << 20), 356 << 20);
    }

    #[test]
    fn a_bad_value_names_its_figure_and_an_unknown_one_is_told() {
        for bad in [json!(1025), json!(-1), json!("2"), json!(2.5), json!(null)] {
            let why = of_host(Some(&json!({"step_min_jobs":{"h":bad}})), "h").unwrap_err();
            assert!(why.starts_with("step_min_jobs must be from 0 to 1024, not "));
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
            "step_min_jobs":{"x":7}});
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
