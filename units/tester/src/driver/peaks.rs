//! What each step was measured to use in its last runs (hgl-ai#4398). The hub's records
//! of the runs hold it, so neither a restart nor the end of a task loses a peak.
use crate::build::{StepStatus, StepSummary};
use crate::config::{MOST_PEAK_RUNS, Peer};
use serde_json::{Value, json};
use std::collections::BTreeMap;

/// A peak, and the jobs that the step had. 0: not known.
type Measured = (u64, usize);

/// By scope and step, the peak of each run. A run's id starts with its time.
#[derive(Default)]
pub(crate) struct Peaks(BTreeMap<String, BTreeMap<String, BTreeMap<String, Measured>>>);

/// The runs that `run` is measured with. This host runs one platform, so it is not named.
pub(crate) fn scope(run: &Value) -> String {
    json!([run["repo"], run["unit"], run["purpose"]]).to_string()
}

impl Peaks {
    /// The peaks in the records of all runs. One that took over another's result
    /// measured nothing.
    pub fn of(runs: &[Value], here: &Peer) -> Self {
        let mut peaks = Self::default();
        for run in runs {
            let Some(id) = run["id"].as_str() else {
                continue;
            };
            if !run["reused"].is_null() || !here.runs(run) {
                continue;
            }
            let scope = scope(run);
            for row in run["steps"].as_array().into_iter().flatten() {
                if matches!(row["status"].as_str(), Some("pass" | "fail"))
                    && let Some(step) = row["name"].as_str()
                    && let Some(peak) = row["peak_bytes"].as_u64()
                {
                    let jobs = row["jobs"].as_u64().unwrap_or(0) as usize;
                    peaks.add(&scope, step, id, (peak, jobs));
                }
            }
        }
        peaks
    }

    pub fn merge(&mut self, other: Self) {
        for (scope, steps) in other.0 {
            for (step, runs) in steps {
                for (run, peak) in runs {
                    self.add(&scope, &step, &run, peak);
                }
            }
        }
    }

    /// A step that failed used its memory too. One that was stopped did not show its peak.
    pub fn record(&mut self, scope: &str, run: &str, step: &StepSummary) {
        if matches!(step.status, StepStatus::Pass | StepStatus::Fail)
            && let Some(peak) = step.peak_bytes
        {
            self.add(scope, &step.name, run, (peak, step.jobs.unwrap_or(0)));
        }
    }

    fn add(&mut self, scope: &str, step: &str, run: &str, peak: Measured) {
        if peak.0 == 0 {
            return;
        }
        let steps = self.0.entry(scope.into()).or_default();
        let runs = steps.entry(step.into()).or_default();
        let known = runs.entry(run.into()).or_default();
        // The jobs are those of the higher peak.
        *known = peak.max(*known);
        // As many as the setting can ask for.
        if runs.len() > MOST_PEAK_RUNS as usize {
            runs.pop_first();
        }
    }

    /// The last `runs` measured runs.
    pub fn recent(&self, scope: &str, step: &str, runs: u32) -> Vec<Measured> {
        let known = self.0.get(scope).and_then(|steps| steps.get(step));
        let newest = known.into_iter().flat_map(|k| k.values().rev());
        newest.take(runs as usize).copied().collect()
    }
}

#[cfg(test)]
mod tests {
    use super::super::admission::{Client, Host, Permit};
    use super::*;
    use crate::{Step, config::Reserve};
    use std::sync::{Arc, Mutex};

    const GIB: u64 = 1 << 30;

    fn step(name: &str, fields: &str) -> Step {
        let text = format!("repo='demo'\n[[step]]\nname='{name}'\nrun='true'\n{fields}");
        crate::Recipe::parse(&text).unwrap().steps.remove(0)
    }

    /// A pool with settings that the test changes, on a clock that it moves.
    struct Pool {
        host: Arc<Host>,
        set: Arc<Mutex<Reserve>>,
    }

    impl Pool {
        fn new(gib: u64) -> (Self, impl Fn(u64)) {
            let mut host = Host::new(gib * GIB, 32, true);
            let clock = host.script_clock();
            let set = Arc::new(Mutex::new(Reserve::default()));
            let read = set.clone();
            host.follow(move || *read.lock().unwrap());
            (Self { host, set }, clock)
        }
        fn client(&self) -> Client {
            self.host.build().client(|| {})
        }
        fn ended(&self, run: &str, name: &str, status: StepStatus, peak: u64) {
            let mut row = StepSummary::new(name, status);
            row.peak_bytes = Some(peak);
            self.host.record("gate", run, &row);
        }
        fn reserved(&self, scope: &str, step: &Step) -> u64 {
            ask(&self.client(), scope, step).unwrap().reserved
        }
    }

    fn ask(client: &Client, scope: &str, step: &Step) -> Option<Permit> {
        client.admit(0, scope, step, 1).unwrap()
    }

    #[test]
    fn a_step_reserves_its_highest_measured_peak_and_the_margin() {
        let (pool, _) = Pool::new(48);
        let (plain, capped) = (step("unit", ""), step("unit", "memcap_gb=4"));
        // The first run: the recipe's figure, or the setting's where it has none.
        assert_eq!(pool.reserved("gate", &plain), 32 * GIB);
        assert_eq!(pool.reserved("gate", &capped), 4 * GIB);
        pool.set.lock().unwrap().step_unmeasured_gib = 8;
        assert_eq!(pool.reserved("gate", &plain), 8 * GIB);
        assert_eq!(pool.reserved("gate", &capped), 4 * GIB);

        pool.ended("r01", "unit", StepStatus::Pass, GIB / 2);
        let small = GIB / 2 + (256 << 20);
        assert_eq!(pool.reserved("gate", &plain), small);
        assert_eq!(pool.reserved("gate", &capped), small);
        // Another purpose, or another step, was not measured.
        assert_eq!(pool.reserved("artifact", &plain), 8 * GIB);
        assert_eq!(pool.reserved("gate", &step("other", "")), 8 * GIB);

        // It grew, and failed by it. A step that was stopped tells nothing.
        pool.ended("r02", "unit", StepStatus::Fail, 10 * GIB);
        pool.ended("r03", "unit", StepStatus::Stopped, 20 * GIB);
        assert_eq!(pool.reserved("gate", &plain), 11 * GIB);
        // Never more than its limit, which it cannot pass.
        assert_eq!(pool.reserved("gate", &capped), 4 * GIB);
    }

    /// hgl-ai#4461: a peak says what the jobs of its run used. A run on a busy host has few,
    /// and the next may have many.
    #[test]
    fn a_measured_peak_counts_with_the_jobs_of_its_run() {
        const MIB: u64 = 1 << 20;
        let (pool, _) = Pool::new(48);
        let unit = step("unit", "memcap_gb=32\nmemory_per_job_mib=1024");
        let client = pool.client();
        let grant = |step: &Step| {
            let permit = ask(&client, "gate", step).unwrap();
            (permit.jobs, permit.reserved / MIB)
        };
        let ran = |run: &str, jobs, peak| {
            let mut row = StepSummary::new("unit", StepStatus::Pass);
            (row.peak_bytes, row.jobs) = (Some(peak), jobs);
            pool.host.record("gate", run, &row);
        };
        // Without a measured run, the estimate for each job.
        assert_eq!(grant(&unit), (32, 32 * 1024));
        // The jobs that the measured run did not have add the estimate, up to the limit.
        ran("r01", Some(2), 2 * GIB);
        assert_eq!(grant(&unit), (32, 32 * 1024));
        let few = step(
            "unit",
            "memcap_gb=32\nmemory_per_job_mib=1024\njob_budget_mib=16384",
        );
        assert_eq!(grant(&few), (16, 2048 + 256 + 14 * 1024));
        // With 10 GiB free, it gets as many as fit.
        let held = pool.client().take(38 * GIB, false).unwrap();
        assert_eq!(grant(&unit), (9, 2048 + 256 + 7 * 1024));
        drop(held);
        // The run that asks for the most counts, whichever peak is the highest.
        ran("r02", Some(16), 4 * GIB);
        assert_eq!(grant(&few), (16, 2048 + 256 + 14 * 1024));
        // Once a run had as many jobs, its peak counts, whatever the estimate says.
        pool.set.lock().unwrap().step_peak_runs = 1;
        ran("r03", Some(16), GIB);
        assert_eq!(grant(&few), (16, 1024 + 256));
        // An old record does not say how many: each job adds the estimate.
        ran("r04", None, GIB);
        assert_eq!(grant(&few), (16, 1024 + 256 + 16 * 1024));
        // Without an estimate the peak is all there is to go by.
        let plain = step("unit", "");
        assert_eq!(grant(&plain), (32, 1024 + 256));
    }

    /// Its share of the cores is fixed, and what it reserves is not more than the pool.
    #[test]
    fn a_measured_step_of_a_session_reserves_for_the_jobs_it_gets() {
        let mut host = Host::new(24 * GIB, 32, false);
        host.session(8);
        let unit = step("unit", "memcap_gb=20\nmemory_per_job_mib=2048");
        let client = host.build().client(|| {});
        let mut row = StepSummary::new("unit", StepStatus::Pass);
        (row.peak_bytes, row.jobs) = (Some(2 * GIB), Some(4));
        host.record("gate", "r01", &row);
        let held = ask(&client, "gate", &unit).unwrap();
        assert_eq!((held.jobs, held.reserved), (8, 10 * GIB + (256 << 20)));
        // Beside it, only so many jobs fit.
        let beside = ask(&host.build().client(|| {}), "gate", &unit).unwrap();
        assert_eq!((beside.jobs, beside.reserved), (8, 10 * GIB + (256 << 20)));
        drop(held);
        let _other = host.build().client(|| {}).take(8 * GIB, false).unwrap();
        let few = ask(&client, "gate", &unit).unwrap();
        assert_eq!((few.jobs, few.reserved), (5, 4 * GIB + (256 << 20)));
    }

    #[test]
    fn a_high_peak_drops_out_after_the_set_number_of_runs() {
        let (pool, _) = Pool::new(48);
        let unit = step("unit", "");
        pool.set.lock().unwrap().step_peak_runs = 3;
        pool.ended("r01", "unit", StepStatus::Pass, 20 * GIB);
        for run in ["r02", "r03"] {
            pool.ended(run, "unit", StepStatus::Pass, 10 * GIB);
            assert_eq!(pool.reserved("gate", &unit), 22 * GIB);
        }
        // A step that was tried again in its run is one measurement.
        pool.ended("r03", "unit", StepStatus::Pass, 5 * GIB);
        assert_eq!(pool.reserved("gate", &unit), 22 * GIB);
        pool.ended("r04", "unit", StepStatus::Pass, 10 * GIB);
        assert_eq!(pool.reserved("gate", &unit), 11 * GIB);
        // A changed setting counts from the next request, back to the older runs too.
        pool.set.lock().unwrap().step_peak_runs = 4;
        assert_eq!(pool.reserved("gate", &unit), 22 * GIB);
        pool.set.lock().unwrap().step_peak_margin_percent = 50;
        assert_eq!(pool.reserved("gate", &unit), 30 * GIB);
        pool.set.lock().unwrap().step_peak_runs = 0;
        assert_eq!(pool.reserved("gate", &unit), 32 * GIB);
    }

    /// Hosts without step slices, as macOS, reserve what was measured too.
    #[test]
    fn a_measured_step_of_a_session_leaves_the_rest_of_the_pool_to_others() {
        let mut host = Host::new(48 * GIB, 32, false);
        host.session(8);
        let unit = step("unit", "");
        let row = |peak| {
            let mut row = StepSummary::new("unit", StepStatus::Pass);
            row.peak_bytes = Some(peak);
            row
        };
        let client = || host.build().client(|| {});
        assert_eq!(ask(&client(), "gate", &unit).unwrap().reserved, 32 * GIB);
        host.record("gate", "r01", &row(10 * GIB));
        let held: Vec<_> = (0..4).map(|_| ask(&client(), "gate", &unit)).collect();
        assert!(held.iter().flatten().all(|p| p.reserved == 11 * GIB));
        assert_eq!(held.iter().flatten().count(), 4);
        // The limit is the recipe's.
        assert_eq!(held[0].as_ref().unwrap().session_limit(32 * GIB), 32 * GIB);
    }

    #[test]
    fn three_measured_steps_without_a_cap_run_together() {
        let (pool, _) = Pool::new(48);
        let unit = step("unit", "");
        let clients: Vec<_> = (0..3).map(|_| pool.client()).collect();
        let first = ask(&clients[0], "gate", &unit);
        assert!(first.is_some());
        assert!(ask(&clients[1], "gate", &unit).is_none());
        pool.ended("r01", "unit", StepStatus::Pass, GIB);
        drop(first);
        // The one that waits comes first, and what it asks for has changed too.
        let order = [1, 2, 0].map(|i| ask(&clients[i], "gate", &unit));
        assert!(order.iter().all(Option::is_some));
    }

    #[test]
    fn a_small_step_passes_a_waiting_large_one_which_still_gets_its_turn() {
        let (pool, at) = Pool::new(48);
        let (large, small) = (step("large", "memcap_gb=40"), step("small", "memcap_gb=4"));
        let (first, second, third) = (pool.client(), pool.client(), pool.client());
        let held = ask(&first, "gate", &step("held", "memcap_gb=32")).unwrap();
        at(1);
        assert!(ask(&second, "gate", &large).is_none());
        at(120);
        // `step_backfill_seconds` after the large one began to wait, none passes it.
        let passed = ask(&third, "gate", &small).unwrap();
        drop(passed);
        at(121);
        assert!(ask(&third, "gate", &small).is_none());
        drop(held);
        assert!(ask(&third, "gate", &small).is_none());
        let turn = ask(&second, "gate", &large).unwrap();
        assert!(ask(&third, "gate", &small).is_some());
        drop(turn);
    }

    #[test]
    fn the_records_of_former_runs_give_the_peaks() {
        let here = Peer::here();
        let run = |id: &str, change: &dyn Fn(&mut Value)| {
            let mut run = json!({"id":id,"repo":"demo","unit":"builder","purpose":"gate",
                "platform":here.platform,"arch":here.arch,"steps":[
                    {"name":"unit","status":"pass","peak_bytes":GIB,"jobs":2},
                    {"name":"night","status":"skipped"}]});
            change(&mut run);
            run
        };
        let peak = |run: &mut Value, bytes: u64| run["steps"][0]["peak_bytes"] = bytes.into();
        let runs = [
            run("r01", &|_| {}),
            // A run without a result still measured the steps that ended.
            run("r02", &|r| {
                r["status"] = "not-run".into();
                peak(r, 2 * GIB);
            }),
            run("r03", &|r| {
                r["reused"] = json!({"from":"r01"});
                peak(r, 9 * GIB);
            }),
            run("r04", &|r| {
                r["arch"] = "other".into();
                peak(r, 9 * GIB);
            }),
            run("r05", &|r| {
                r["steps"][0]["status"] = "stopped".into();
                peak(r, 9 * GIB);
            }),
            run("r06", &|r| {
                r["purpose"] = "artifact".into();
                peak(r, 9 * GIB);
            }),
        ];
        let (pool, _) = Pool::new(48);
        let scope = scope(&runs[0]);
        pool.host.learn(Peaks::of(&runs, &here));
        assert_eq!(
            pool.reserved(&scope, &step("unit", "")),
            2 * GIB + (256 << 20)
        );
        assert_eq!(pool.reserved(&scope, &step("night", "")), 32 * GIB);
        // The records have the jobs too.
        let four = "memory_per_job_mib=1024\njob_budget_mib=4096";
        assert_eq!(
            pool.reserved(&scope, &step("unit", four)),
            4 * GIB + (256 << 20)
        );
    }
}
