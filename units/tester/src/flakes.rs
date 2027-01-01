//! Seven-day rates. Run documents stay on the hub, including after task removal.
use crate::{
    build::{BuildStatus, Platform, StepStatus, Summary, check_build_id, check_repo},
    parse_stamp,
    recipe::{FlakePolicy, name_ok},
};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use std::{cmp::Ordering, collections::BTreeMap};
type Samples = BTreeMap<String, Sample>;
#[derive(Debug, Clone, Serialize, Deserialize)]
struct Sample {
    ended: i64,
    repo: String,
    platform: Platform,
    steps: BTreeMap<String, bool>,
    /// Older archives omitted gate identity, so their matching rows are possible gates.
    #[serde(default)]
    possible_gate: Option<bool>,
}

impl Sample {
    fn ended(s: &Summary) -> Option<i64> {
        if !s.status.is_final()
            || s.reused.is_some()
            || check_build_id(&s.id).is_err()
            || check_repo(&s.repo).is_err()
        {
            return None;
        }
        Some(parse_stamp(s.ended_at.as_deref()?)?.timestamp())
    }

    fn of(s: &Summary, ended: i64) -> Option<Self> {
        let steps: BTreeMap<_, _> = s
            .steps
            .iter()
            .filter(|st| {
                st.carried_from.is_none()
                    && matches!(st.status, StepStatus::Pass | StepStatus::Fail)
                    && name_ok(&st.name)
            })
            .map(|st| (st.name.clone(), st.status == StepStatus::Pass && st.flaky))
            .collect();
        let possible_gate = s.builder_job
            && !s.worktree
            && s.base.is_some()
            && s.issue.is_some_and(|issue| issue > 0)
            && matches!(s.status, BuildStatus::Pass | BuildStatus::Fail);
        (possible_gate || !steps.is_empty()).then(|| Self {
            ended,
            repo: s.repo.clone(),
            platform: s.platform,
            steps,
            possible_gate: Some(possible_gate),
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Rate {
    pub repo: String,
    pub platform: Platform,
    pub step: String,
    pub flakes: u64,
    pub runs: u64,
    pub move_to_integration: bool,
}

impl Rate {
    pub fn percent(&self) -> f64 {
        100.0 * self.flakes as f64 / self.runs as f64
    }
}

struct Window(DateTime<Utc>);
impl Window {
    fn contains(&self, ended: i64) -> bool {
        (self.0.timestamp() - 7 * 86400 + 1..=self.0.timestamp()).contains(&ended)
    }
}
/// The rates by `<repo>/<unit>`, those of each in the order of [`by_rate`].
pub type Groups = BTreeMap<String, Vec<Rate>>;

/// The rates of the runs that `counts` takes. A unit's policy is that of its newest run,
/// also where `counts` leaves that run out.
pub fn rates(
    rows: Vec<serde_json::Value>,
    now: DateTime<Utc>,
    counts: impl Fn(&serde_json::Value) -> bool,
) -> anyhow::Result<Groups> {
    let mut units = BTreeMap::<String, Samples>::new();
    let mut latest = BTreeMap::new();
    for r in rows {
        let s: Summary = serde_json::from_value(r.clone())?;
        if let Some(ended) = Sample::ended(&s)
            && Window(now).contains(ended)
        {
            let key = format!("{}/{}", s.repo, r["unit"].as_str().unwrap_or_default());
            let stamp = (ended, s.id.clone());
            if let Some(p) = r.get("flakes")
                && latest.get(&key).is_none_or(|(prev, _)| prev < &stamp)
            {
                let policy: FlakePolicy = serde_json::from_value(p.clone())?;
                latest.insert(key.clone(), (stamp, policy));
            }
            if let Some(sample) = Sample::of(&s, ended) {
                let samples = units.entry(key).or_default();
                if counts(&r) {
                    samples.insert(s.id, sample);
                }
            }
        }
    }
    let mut groups = Groups::new();
    for (unit, samples) in units {
        let policy = latest
            .remove(&unit)
            .map(|(_, policy)| policy)
            .unwrap_or_default();
        let mut rows = aggregate(samples, Window(now), |_| true);
        for rate in &mut rows {
            rate.move_to_integration = exceeds(rate, policy)
        }
        rows.sort_by(|a, b| by_rate((&unit, a), (&unit, b)));
        groups.insert(unit, rows);
    }
    Ok(groups)
}

/// The highest rate first, then by unit, step and platform. Each rate has a run.
fn by_rate((unit_a, a): (&str, &Rate), (unit_b, b): (&str, &Rate)) -> Ordering {
    (b.flakes * a.runs)
        .cmp(&(a.flakes * b.runs))
        .then_with(|| unit_a.cmp(unit_b))
        .then_with(|| a.step.cmp(&b.step))
        .then_with(|| a.platform.cmp(&b.platform))
}

/// The rates of all groups in one line, in the order of [`by_rate`].
pub fn ranked(groups: &Groups) -> Vec<(&str, &Rate)> {
    let mut all: Vec<_> = groups
        .iter()
        .flat_map(|(unit, rates)| rates.iter().map(move |rate| (unit.as_str(), rate)))
        .collect();
    all.sort_by(|a, b| by_rate(*a, *b));
    all
}

/// The first `limit` rates of all groups together, of `step` alone where one is named.
/// A group without a rate is left out.
pub fn narrow(mut groups: Groups, step: Option<&str>, limit: Option<usize>) -> Groups {
    if let Some(step) = step {
        for rates in groups.values_mut() {
            rates.retain(|rate| rate.step == step);
        }
    }
    let mut kept = Groups::new();
    for (unit, rate) in ranked(&groups)
        .into_iter()
        .take(limit.unwrap_or(usize::MAX))
    {
        kept.entry(unit.to_owned()).or_default().push(rate.clone());
    }
    kept
}
fn aggregate(samples: Samples, window: Window, include: impl Fn(&str) -> bool) -> Vec<Rate> {
    let mut rates = BTreeMap::new();
    for sample in samples.into_values() {
        if !window.contains(sample.ended)
            || check_repo(&sample.repo).is_err()
            || !include(&sample.repo)
        {
            continue;
        }
        for (step, flaky) in sample.steps {
            if !name_ok(&step) {
                continue;
            }
            let rate = rates
                .entry((sample.repo.clone(), sample.platform, step.clone()))
                .or_insert_with(|| Rate {
                    repo: sample.repo.clone(),
                    platform: sample.platform,
                    step,
                    flakes: 0,
                    runs: 0,
                    move_to_integration: false,
                });
            rate.runs += 1;
            rate.flakes += u64::from(flaky);
        }
    }
    rates.into_values().collect()
}

fn exceeds(rate: &Rate, policy: FlakePolicy) -> bool {
    rate.runs >= u64::from(policy.min_runs)
        && rate.flakes * 100 > rate.runs * u64::from(policy.percent)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::build::{ReuseKind, Reused, StepSummary};

    #[test]
    fn one_outcome_per_step_and_execution_in_the_window() {
        let mut run: Summary = serde_json::from_value(serde_json::json!({
            "v": 1, "id": "20261127-083000-3fa9c1", "repo": "demo", "host": "lab1", "platform": "linux",
            "executor": "local", "status": "fail", "started_at": "20261127T083000Z", "log_dir": "", "steps": []
        })).unwrap();
        run.ended_at = Some("20261201T080000Z".into());
        let mut flaky = StepSummary::new("unit", StepStatus::Pass);
        flaky.flaky = true;
        run.steps = vec![
            flaky,
            StepSummary::new("lint", StepStatus::Fail),
            StepSummary::new("skip", StepStatus::Skipped),
            StepSummary::new("stop", StepStatus::Stopped),
            StepSummary::new("blocked", StepStatus::NotRun),
        ];
        let sample = Sample::of(&run, Sample::ended(&run).unwrap()).unwrap();
        run.steps[0].carried_from = Some("first".into());
        assert!(
            !Sample::of(&run, sample.ended)
                .unwrap()
                .steps
                .contains_key("unit")
        );
        run.reused = Some(Reused {
            from: run.id.clone(),
            host: run.host.clone(),
            how: ReuseKind::Pass,
        });
        assert!(Sample::ended(&run).is_none());
        let mut samples = Samples::new();
        samples.insert("a".into(), sample.clone());
        samples.insert(
            "b".into(),
            Sample {
                repo: "other".into(),
                ..sample.clone()
            },
        );
        samples.insert(
            "c".into(),
            Sample {
                platform: Platform::Macos,
                ..sample.clone()
            },
        );
        samples.insert(
            "d".into(),
            Sample {
                ended: sample.ended - 7 * 86400,
                ..sample.clone()
            },
        );
        samples.insert(
            "e".into(),
            Sample {
                ended: sample.ended + 1,
                ..sample.clone()
            },
        );
        let now = parse_stamp("20261201T080000Z").unwrap();
        let rows = aggregate(samples.clone(), Window(now), |repo| repo == "demo");
        assert_eq!(rows.len(), 4);
        for row in rows {
            assert_eq!(row.runs, 1);
            assert_eq!(row.flakes, u64::from(row.step == "unit"));
        }
    }
    #[test]
    fn newest_policy_in_window_wins_in_either_order() {
        let row = |id: &str, ended: &str, min: u32| {
            serde_json::json!({
                "v":1,"id":id,"repo":"demo","unit":"demo","host":"lab1","platform":"linux",
                "executor":"local","status":"pass","started_at":ended,"ended_at":ended,"log_dir":"",
                "steps":[{"name":"suite","status":"pass","flaky":true}],
                "flakes":{"percent":5,"min_runs":min}
            })
        };
        let mut rows = vec![
            row("20261201-000000-001100", "20261201T000000Z", 50),
            row("20261217-000000-001101", "20261217T000000Z", 40),
            row("20261218-000000-001102", "20261218T000000Z", 2),
        ];
        let now = parse_stamp("20261218T000000Z").unwrap();
        let first = rates(rows.clone(), now, |_| true).unwrap();
        rows.reverse();
        assert_eq!(first, rates(rows.clone(), now, |_| true).unwrap());
        assert!(first["demo/demo"][0].move_to_integration);
        // The policy is the newest run's also where that run does not count.
        rows.push(row("20261216-000000-001103", "20261216T000000Z", 40));
        let older = |r: &serde_json::Value| r["id"] != "20261218-000000-001102";
        let groups = rates(rows, now, older).unwrap();
        let rate = &groups["demo/demo"][0];
        assert_eq!((rate.runs, rate.move_to_integration), (2, true));
    }

    #[test]
    fn an_entirely_skipped_run_updates_the_policy_without_adding_a_sample() {
        let row = |id: &str, ended: &str, min_runs: u32, steps| {
            serde_json::json!({
                "v":1,"id":id,"repo":"demo","unit":"demo","host":"lab1","platform":"linux",
                "executor":"local","status":"pass","started_at":ended,"ended_at":ended,"log_dir":"",
                "steps":steps,"flakes":{"percent":5,"min_runs":min_runs}
            })
        };
        let older = row(
            "20261217-000000-001101",
            "20261217T000000Z",
            1,
            serde_json::json!([{"name":"suite","status":"pass","flaky":true}]),
        );
        let newer = row(
            "20261218-000000-001102",
            "20261218T000000Z",
            20,
            serde_json::json!([{"name":"suite","status":"skipped","selection":"unrelated"}]),
        );
        let now = parse_stamp("20261218T000000Z").unwrap();
        let groups = rates(vec![older.clone()], now, |_| true).unwrap();
        assert!(groups["demo/demo"][0].move_to_integration);
        for rows in [vec![older.clone(), newer.clone()], vec![newer, older]] {
            let groups = rates(rows, now, |_| true).unwrap();
            let rate = &groups["demo/demo"][0];
            assert_eq!(
                (rate.flakes, rate.runs, rate.move_to_integration),
                (1, 1, false)
            );
        }
    }

    #[test]
    fn flag_only_above_the_recipe_threshold_with_enough_runs() {
        let policy = FlakePolicy::default();
        let mut rate = Rate {
            repo: "demo".into(),
            platform: Platform::Linux,
            step: "test".into(),
            runs: 19,
            flakes: 2,
            move_to_integration: false,
        };
        assert!(!exceeds(&rate, policy));
        rate.runs = 20;
        assert!(exceeds(&rate, policy));
        rate.flakes = 1;
        assert!(!exceeds(&rate, policy));
        let parse = |fields| {
            crate::Recipe::parse(&format!(
                "repo='demo'\nflakes={{ {fields} }}\n[[step]]\nname='test'\nrun='true'"
            ))
        };
        assert!(exceeds(&rate, parse("percent=4").unwrap().flakes.unwrap()));
        assert!(parse("percent=101").is_err());
        assert!(parse("min_runs=0").is_err());
    }
}
