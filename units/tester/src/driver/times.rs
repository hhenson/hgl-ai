//! Usual duration of each step on this host (hgl-ai#5711). Learned from the hub's
//! records at start and updated as passing steps complete, so neither a restart nor a
//! closed task loses the timings.
use crate::build::{StepStatus, StepSummary};
use crate::config::Peer;
use crate::recipe::Recipe;
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};

/// Recent passing runs kept per step.
const MAX_RUNS: usize = 1000;

/// By scope and step, the `wall_ms` of each passing non-flaky single-execution run.
#[derive(Default, Debug)]
pub(crate) struct StepTimes(BTreeMap<String, BTreeMap<String, BTreeMap<String, u64>>>);

/// Scope for steps declared in a unit's `tests.toml`.
pub(crate) fn unit_scope(run: &Value) -> String {
    json!([run["repo"], run["unit"]]).to_string()
}

/// Scope for build-specific tests (custom builds or named custom runs).
pub(crate) fn build_scope(run: &Value) -> String {
    json!([run["repo"], run["unit"], run["build"]]).to_string()
}

/// Scope under which `run` records completed passing steps. Only whole release-kind runs
/// (`tests.toml` steps alone) feed the unit-wide scope; custom runs may execute ad-hoc
/// packed scripts by name and stay scoped to their build.
pub(crate) fn scope(run: &Value) -> String {
    if run["kind"] == "release" {
        unit_scope(run)
    } else {
        build_scope(run)
    }
}

impl StepTimes {
    /// Step durations from the hub's records on `host` (`here`). Reused, replaced, and
    /// repeated runs do not count, nor do failed, flaky, or stripped step rows.
    pub fn of<'a>(runs: impl IntoIterator<Item = &'a Value>, host: &str, here: &Peer) -> Self {
        let mut times = Self::default();
        for run in runs {
            let Some(id) = run["id"].as_str() else {
                continue;
            };
            if run["host"] != host
                || !here.runs(run)
                || !run["reused"].is_null()
                || !run["replaced"].is_null()
                || crate::plan::times(&run["times"]).ok() != Some(1)
            {
                continue;
            }
            let scope = scope(run);
            for row in run["steps"].as_array().into_iter().flatten() {
                if row["status"] == "pass"
                    && row["carried_from"].is_null()
                    && row["flaky"] != true
                    && let Some(step) = row["name"].as_str()
                    && let Some(ms) = row["wall_ms"].as_u64()
                {
                    times.add(&scope, step, id, ms);
                }
            }
        }
        times
    }

    pub fn merge(&mut self, other: Self) {
        for (scope, steps) in other.0 {
            for (step, runs) in steps {
                for (run, ms) in runs {
                    self.add(&scope, &step, &run, ms);
                }
            }
        }
    }

    /// Record a passing, non-flaky step from a single-execution run.
    pub fn record(&mut self, scope: &str, run: &str, step: &StepSummary) {
        if step.status == StepStatus::Pass && !step.flaky && step.carried_from.is_none() {
            self.add(scope, &step.name, run, step.wall_ms);
        }
    }

    fn add(&mut self, scope: &str, step: &str, run: &str, ms: u64) {
        let steps = self.0.entry(scope.into()).or_default();
        let runs = steps.entry(step.into()).or_default();
        runs.insert(run.into(), ms);
        if runs.len() > MAX_RUNS {
            runs.pop_first();
        }
    }

    /// Median `wall_ms` of recent passes for `step` in `scope`.
    pub fn usual_ms(&self, scope: &str, step: &str) -> Option<u64> {
        let runs = self.0.get(scope)?.get(step)?;
        let mut values: Vec<u64> = runs.values().copied().collect();
        values.sort_unstable();
        values.get(values.len() / 2).copied()
    }

    /// Usual durations for every step in `recipe` that has a recorded pass, scaled by
    /// `times` for repeated runs. Steps synthesized from `pack/tests/` (`build_only`) and
    /// `purpose == "custom"` builds stay scoped to their own build so unrelated scripts
    /// sharing a name on different builds never share timings.
    pub fn for_recipe(
        &self,
        run: &Value,
        recipe: &Recipe,
        build_only: &BTreeSet<String>,
        times: u32,
    ) -> BTreeMap<String, u64> {
        let factor = u64::from(times.max(1));
        let unit = unit_scope(run);
        let build = build_scope(run);
        let custom_build = run["purpose"] == "custom";
        recipe
            .steps
            .iter()
            .filter_map(|step| {
                let ms = if custom_build || build_only.contains(&step.name) {
                    self.usual_ms(&build, &step.name)
                } else {
                    self.usual_ms(&unit, &step.name)
                        .or_else(|| self.usual_ms(&build, &step.name))
                };
                ms.map(|ms| (step.name.clone(), ms.saturating_mul(factor)))
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn usual_step_time_is_the_median_of_passing_runs_on_this_host() {
        let here = Peer::here();
        let base = |id: &str, ms: u64, change: &dyn Fn(&mut Value)| {
            let mut run = json!({
                "id": id,
                "host": "test-a",
                "repo": "demo",
                "unit": "compiler",
                "kind": "release",
                "purpose": "gate",
                "build": "20261226-010000-aaaaaa",
                "platform": here.platform,
                "arch": here.arch,
                "steps": [
                    {"name": "sdk-plain", "status": "pass", "wall_ms": ms},
                    {"name": "quick", "status": "pass", "wall_ms": 60_000},
                ],
            });
            change(&mut run);
            run
        };
        let runs = [
            base("20261226-010000-000001", 1_800_000, &|_| {}),
            base("20261226-020000-000002", 1_500_000, &|r| {
                r["purpose"] = "artifact".into();
            }),
            base("20261226-030000-000003", 1_200_000, &|r| {
                // Passing steps in a failed run still measure their duration.
                r["status"] = "fail".into();
            }),
            // Excluded: another host, reused, replaced, repeated, flaky, failed, stripped.
            base("20261226-040000-000004", 10, &|r| {
                r["host"] = "test-b".into()
            }),
            base("20261226-050000-000005", 10, &|r| {
                r["reused"] = json!({"from": "20261226-010000-000001"});
            }),
            base("20261226-060000-000006", 10, &|r| {
                r["replaced"] = json!({"by": "20261226-090000-000009"});
            }),
            base("20261226-070000-000007", 10, &|r| r["times"] = 3.into()),
            base("20261226-080000-000008", 10, &|r| {
                r["steps"][0]["flaky"] = true.into();
            }),
            base("20261226-090000-000009", 10, &|r| {
                r["steps"][0]["status"] = "fail".into();
            }),
            base("20261226-100000-000010", 10, &|r| {
                r["steps"][0].as_object_mut().unwrap().remove("wall_ms");
            }),
            base("20261226-100001-000012", 0, &|r| {
                r["steps"] = json!([{"name":"unmeasured","status":"pass","wall_ms":0,"carried_from":"first"}]);
            }),
            // Named custom run on a gate build stays scoped to its build, even with purpose=gate.
            base("20261226-110000-000011", 10, &|r| {
                r["kind"] = "custom".into();
                r["purpose"] = "gate".into();
                r["build"] = "20261226-110000-abcdef".into();
                r["steps"] = json!([{"name": "probe", "status": "pass", "wall_ms": 10}]);
            }),
        ];
        let mut times = StepTimes::of(&runs, "test-a", &here);
        let s = scope(&runs[0]);
        assert_eq!(times.usual_ms(&s, "sdk-plain"), Some(1_500_000));
        assert_eq!(times.usual_ms(&s, "quick"), Some(60_000));
        assert_eq!(times.usual_ms(&s, "probe"), None);
        assert_eq!(times.usual_ms(&s, "unmeasured"), None);

        // Live recording updates future lookups; failed and flaky steps are ignored.
        let mut pass = StepSummary::new("unmeasured", StepStatus::Pass);
        pass.wall_ms = 45_000;
        times.record(&s, "20261226-120000-000012", &pass);
        let mut flaky = StepSummary::new("flaky-only", StepStatus::Pass);
        flaky.wall_ms = 5_000;
        flaky.flaky = true;
        times.record(&s, "20261226-120000-000012", &flaky);
        let mut failed = StepSummary::new("failed-only", StepStatus::Fail);
        failed.wall_ms = 5_000;
        times.record(&s, "20261226-120000-000012", &failed);
        assert_eq!(times.usual_ms(&s, "unmeasured"), Some(45_000));
        assert_eq!(times.usual_ms(&s, "flaky-only"), None);
        assert_eq!(times.usual_ms(&s, "failed-only"), None);

        let recipe = Recipe::parse(
            "repo='demo'\n[[step]]\nname='sdk-plain'\nrun='a'\n\
             [[step]]\nname='quick'\nrun='b'\n[[step]]\nname='probe'\nrun='tests/probe'\n",
        )
        .unwrap();
        let none = BTreeSet::new();
        assert_eq!(
            times.for_recipe(&runs[0], &recipe, &none, 1),
            BTreeMap::from([("quick".into(), 60_000), ("sdk-plain".into(), 1_500_000)])
        );
        assert_eq!(
            times.for_recipe(&runs[0], &recipe, &none, 3),
            BTreeMap::from([("quick".into(), 180_000), ("sdk-plain".into(), 4_500_000)])
        );

        // A synthesized build-only packed test uses timings from the same build only, while a
        // recipe step on another gate build still sees the unit-wide timing.
        let build_only = BTreeSet::from(["probe".into()]);
        let custom = runs.iter().find(|run| run["kind"] == "custom").unwrap();
        assert_eq!(
            times.for_recipe(custom, &recipe, &build_only, 1),
            BTreeMap::from([
                ("probe".into(), 10),
                ("quick".into(), 60_000),
                ("sdk-plain".into(), 1_500_000),
            ])
        );
        let other_gate_custom = json!({
            "repo": "demo",
            "unit": "compiler",
            "kind": "custom",
            "purpose": "gate",
            "build": "20261226-110001-bbbbbb",
        });
        assert_eq!(
            times.for_recipe(&other_gate_custom, &recipe, &build_only, 1),
            BTreeMap::from([("quick".into(), 60_000), ("sdk-plain".into(), 1_500_000)])
        );
        let custom_build = json!({
            "repo": "demo",
            "unit": "compiler",
            "kind": "custom",
            "purpose": "custom",
            "build": "20261226-110001-bbbbbb",
        });
        assert_eq!(
            times.for_recipe(&custom_build, &recipe, &none, 1),
            BTreeMap::new()
        );
    }
}
