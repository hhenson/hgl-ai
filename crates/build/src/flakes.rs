//! Seven-day step rates (hgl-ai#2068). Before a run leaves the short run list,
//! retain just the outcomes. Build IDs make replay and the overlap between
//! the two stores count once.

use std::collections::BTreeMap;

use chrono::{DateTime, NaiveDate, Utc};
use futures::{StreamExt, TryStreamExt, stream};
use hgl_ai_bus::{Bus, BusError};
use hgl_ai_config::OwnerTimeZone;
use hgl_ai_proto::build::{Platform, StepStatus, Summary, check_build_id, check_repo, run_key};
use hgl_ai_proto::parse_stamp;
use serde::{Deserialize, Serialize};

use crate::recipe::{FlakePolicy, name_ok};
use crate::store::{StoreError, recipe_get};

// Room for yesterday's seven local dates, including a change of offset.
const HOURS: i64 = 24 * 9;
const READ_WIDTH: usize = 16;

#[derive(Debug, Clone, Serialize, Deserialize)]
struct Sample {
    ended: i64,
    repo: String,
    platform: Platform,
    steps: BTreeMap<String, bool>,
}

impl Sample {
    fn of(s: &Summary) -> Option<Self> {
        if !s.status.is_final()
            || s.reused.is_some()
            || check_build_id(&s.id).is_err()
            || check_repo(&s.repo).is_err()
        {
            return None;
        }
        let ended = parse_stamp(s.ended_at.as_deref()?)?.timestamp();
        let steps: BTreeMap<_, _> = s
            .steps
            .iter()
            .filter(|st| {
                matches!(st.status, StepStatus::Pass | StepStatus::Fail) && name_ok(&st.name)
            })
            .map(|st| (st.name.clone(), st.status == StepStatus::Pass && st.flaky))
            .collect();
        (!steps.is_empty()).then(|| Self {
            ended,
            repo: s.repo.clone(),
            platform: s.platform,
            steps,
        })
    }
}

type Samples = BTreeMap<String, Sample>;

fn key(hour: i64) -> String {
    format!("build.flakes.{}", hour.rem_euclid(HOURS))
}

fn decode(value: &str) -> Result<Samples, StoreError> {
    serde_json::from_str(value).map_err(|_| StoreError::Other("invalid step rate records".into()))
}

/// A crash between archival and the revision-checked purge leaves the same
/// ID in both stores. Concurrent trims share an hourly slot.
pub(crate) async fn archive(bus: &Bus, run: &Summary, now: i64) -> Result<(), StoreError> {
    let Some(sample) = Sample::of(run) else {
        return Ok(());
    };
    let hour = sample.ended.div_euclid(3600);
    let current = now.div_euclid(3600);
    if !(current - HOURS + 1..=current).contains(&hour) {
        return Ok(());
    }
    let key = key(hour);
    for _ in 0..16 {
        let entry = bus.state_get(&key).await?;
        let mut samples = entry
            .as_ref()
            .map(|e| decode(&e.value))
            .transpose()?
            .unwrap_or_default();
        if samples.values().any(|s| s.ended.div_euclid(3600) > hour) {
            return Ok(());
        }
        samples.retain(|_, s| s.ended.div_euclid(3600) == hour);
        samples.insert(run.id.clone(), sample.clone());
        let value =
            serde_json::to_string(&samples).map_err(|e| StoreError::Other(e.to_string()))?;
        match bus
            .state_update(&key, &value, entry.map_or(0, |e| e.revision))
            .await
        {
            Ok(_) => return Ok(()),
            Err(BusError::Conflict { .. }) => continue,
            Err(e) => return Err(e.into()),
        }
    }
    Err(StoreError::Other("concurrent step rate updates".into()))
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

pub enum Window {
    LastWeek(DateTime<Utc>),
    ThroughDay(NaiveDate, OwnerTimeZone),
}

impl Window {
    fn contains(&self, ended: i64) -> bool {
        match self {
            Self::LastWeek(now) => {
                (now.timestamp() - 7 * 86400 + 1..=now.timestamp()).contains(&ended)
            }
            Self::ThroughDay(day, zone) => DateTime::from_timestamp(ended, 0)
                .is_some_and(|at| (0..7).contains(&(*day - zone.date(at)).num_days())),
        }
    }
}

fn aggregate(samples: Samples, window: Window, repo: Option<&str>) -> Vec<Rate> {
    let mut rates = BTreeMap::new();
    for sample in samples.into_values() {
        if repo.is_some_and(|r| r != sample.repo)
            || !window.contains(sample.ended)
            || check_repo(&sample.repo).is_err()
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

pub async fn rates(bus: &Bus, repo: Option<&str>, window: Window) -> Result<Vec<Rate>, StoreError> {
    // Read live records first: a concurrent trim archives before removing one.
    let keys = bus.build_keys("run.").await?;
    let mut live = stream::iter(keys.into_iter().map(|key| async move {
        let entry = bus.build_get(&key).await?;
        Ok::<_, BusError>((key, entry))
    }))
    .buffer_unordered(READ_WIDTH);
    let mut samples = Samples::new();
    while let Some((key, entry)) = live.try_next().await? {
        if let Some(entry) = entry
            && let Ok(s) = serde_json::from_slice::<Summary>(&entry.value)
            && key == run_key(&s.id)
            && let Some(sample) = Sample::of(&s)
        {
            samples.insert(s.id, sample);
        }
    }
    let mut archived =
        stream::iter((0..HOURS).map(|hour| async move { bus.state_get(&key(hour)).await }))
            .buffer_unordered(READ_WIDTH);
    while let Some(entry) = archived.try_next().await? {
        if let Some(entry) = entry {
            for (id, sample) in decode(&entry.value)? {
                samples.entry(id).or_insert(sample);
            }
        }
    }
    let mut rates = aggregate(samples, window, repo);
    let mut policies = BTreeMap::new();
    for rate in &mut rates {
        if !policies.contains_key(&rate.repo) {
            let policy = recipe_get(bus, &rate.repo, None)
                .await?
                .and_then(|s| s.recipe.flakes)
                .unwrap_or_default();
            policies.insert(rate.repo.clone(), policy);
        }
        rate.move_to_integration = exceeds(rate, policies[&rate.repo]);
    }
    Ok(rates)
}

#[cfg(test)]
mod tests {
    use super::*;
    use hgl_ai_proto::build::{ReuseKind, Reused, StepSummary};

    #[test]
    fn one_outcome_per_step_and_execution_in_the_window() {
        let mut run = crate::summary::tests::sample();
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
        let sample = Sample::of(&run).unwrap();
        run.reused = Some(Reused {
            from: run.id.clone(),
            host: run.host.clone(),
            how: ReuseKind::Pass,
        });
        assert!(Sample::of(&run).is_none());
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
        let rows = aggregate(samples.clone(), Window::LastWeek(now), Some("demo"));
        assert_eq!(rows.len(), 4);
        for row in rows {
            assert_eq!(row.runs, 1);
            assert_eq!(row.flakes, u64::from(row.step == "unit"));
        }
        let daily = aggregate(
            samples,
            Window::ThroughDay(now.date_naive(), OwnerTimeZone::default()),
            None,
        );
        assert_eq!(daily.len(), 6);
        assert_eq!(daily[0].runs, 2);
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
