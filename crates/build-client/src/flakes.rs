//! Seven-day step rates (hgl-ai#2068). Before a run leaves the short run list,
//! retain just the outcomes. Build IDs make replay and the overlap between
//! the two stores count once.

use std::collections::BTreeMap;

use chrono::{DateTime, NaiveDate, Utc};
use futures::{StreamExt, TryStreamExt, stream};
use hgl_ai_bus::{Bus, BusError};
use hgl_ai_config::OwnerTimeZone;
use hgl_ai_proto::build::{
    BuildStatus, Platform, StepStatus, Summary, check_build_id, check_repo, run_key,
};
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
    /// Older archives omitted gate identity, so their matching rows are possible gates.
    #[serde(default)]
    possible_gate: Option<bool>,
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

pub struct ArchivedGateRuns {
    pub ids: Vec<String>,
    pub covers_window: bool,
}

/// Detect potential gate executions already archived by the count-based trim. The archive
/// is absence evidence only: its rows cannot supply durations or authorize a page.
pub async fn archived_gate_ids(
    bus: &Bus,
    after: DateTime<Utc>,
    through: DateTime<Utc>,
    observed_at: DateTime<Utc>,
    include: impl Fn(&str, Platform) -> bool,
) -> Result<ArchivedGateRuns, StoreError> {
    let mut ids = Vec::new();
    let oldest = observed_at.timestamp().div_euclid(3600) - HOURS + 1;
    let last = through.timestamp().div_euclid(3600);
    let first = after.timestamp().div_euclid(3600).max(oldest);
    let mut covers_window = after.timestamp() >= oldest * 3600 - 1;
    for hour in first..=last {
        let mut shard = 0;
        while let (Some(bytes), _) = bus.state_last_bytes(&key(hour, shard)).await? {
            shard += 1;
            let Ok(records) = serde_json::from_slice::<Samples>(&bytes) else {
                covers_window = false;
                continue;
            };
            if generation(&records) != Some(hour) {
                break;
            }
            ids.extend(records.into_iter().filter_map(|(id, row)| {
                (row.possible_gate != Some(false)
                    && row.ended > after.timestamp()
                    && row.ended <= through.timestamp()
                    && include(&row.repo, row.platform))
                .then_some(id)
            }));
        }
    }
    Ok(ArchivedGateRuns {
        ids,
        // The sample timestamps have whole-second precision and the lower bound is exclusive.
        covers_window,
    })
}

type Samples = BTreeMap<String, Sample>;

fn key(hour: i64, shard: usize) -> String {
    let slot = format!("build.flakes.{}", hour.rem_euclid(HOURS));
    if shard == 0 {
        slot
    } else {
        // Only the head rotates in place. A reader holding an old head
        // cannot walk into the next generation's overflow (or vice versa).
        format!("{slot}.{hour}.{shard}")
    }
}

fn decode(value: &str) -> Result<Samples, StoreError> {
    serde_json::from_str(value).map_err(|_| StoreError::Other("invalid step rate records".into()))
}

fn generation(samples: &Samples) -> Option<i64> {
    samples.values().next().map(|s| s.ended.div_euclid(3600))
}

/// Retire overflow before replacing an expired head. Work backwards so
/// even after a crash the remaining keys are discoverable on the next trim.
async fn retire(bus: &Bus, hour: i64) -> Result<(), StoreError> {
    let mut revisions = Vec::new();
    while let Some(entry) = bus.state_get(&key(hour, revisions.len() + 1)).await? {
        revisions.push(entry.revision);
    }
    while let Some(revision) = revisions.pop() {
        bus.state_update(&key(hour, revisions.len() + 1), "", revision)
            .await?;
    }
    Ok(())
}

// Leave room for headers even on a server with a 1 MiB message limit.
const SHARD_BYTES: usize = hgl_ai_bus::MAX_VALUE_BYTES - (64 << 10);

/// None means this shard is full. Shards are contiguous and never shrink
/// within an hour, so concurrent writers can advance without a separate index.
fn append(mut samples: Samples, id: &str, sample: &Sample) -> Result<Option<String>, StoreError> {
    let hour = sample.ended.div_euclid(3600);
    if samples.values().any(|s| s.ended.div_euclid(3600) > hour) {
        return Err(StoreError::Other("step rate slot already rotated".into()));
    }
    samples.retain(|_, s| s.ended.div_euclid(3600) == hour);
    samples.insert(id.to_owned(), sample.clone());
    let value = serde_json::to_string(&samples).map_err(|e| StoreError::Other(e.to_string()))?;
    if value.len() <= SHARD_BYTES {
        Ok(Some(value))
    } else if samples.len() == 1 {
        Err(StoreError::Other("oversized step rate record".into()))
    } else {
        Ok(None)
    }
}

/// A crash between archival and the revision-checked purge leaves the same
/// ID in both stores. Concurrent trims share an hourly slot.
pub(crate) async fn archive(bus: &Bus, run: &Summary, now: i64) -> Result<(), StoreError> {
    let Some(sample) = Sample::of(run) else {
        return Ok(());
    };
    let hour = sample.ended.div_euclid(3600);
    let current = now.div_euclid(3600);
    if sample.ended > now {
        return Err(StoreError::Other("run ended after trim began".into()));
    }
    if hour <= current - HOURS {
        return Ok(());
    }
    let mut shard = 0;
    let mut conflicts = 0;
    while conflicts < 16 {
        let key = key(hour, shard);
        let entry = bus.state_get(&key).await?;
        let samples = entry
            .as_ref()
            .map(|e| decode(&e.value))
            .transpose()?
            .unwrap_or_default();
        let expired = generation(&samples).filter(|old| shard == 0 && *old < hour);
        let Some(value) = append(samples, &run.id, &sample)? else {
            shard += 1;
            continue;
        };
        if let Some(old) = expired {
            retire(bus, old).await?;
        }
        match bus
            .state_update(&key, &value, entry.map_or(0, |e| e.revision))
            .await
        {
            Ok(_) => return Ok(()),
            Err(BusError::Conflict { .. }) => conflicts += 1,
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

#[derive(Clone, Copy)]
pub enum Window {
    LastWeek(DateTime<Utc>),
    ThroughDay(NaiveDate, OwnerTimeZone),
}

impl Window {
    /// The first retained hour can be partway through a local date. Only
    /// recommend steps if all seven dates start inside the retained window.
    pub fn covered(&self, now: DateTime<Utc>) -> bool {
        let Self::ThroughDay(day, zone) = self else {
            return true;
        };
        let oldest = (now.timestamp().div_euclid(3600) - HOURS + 1) * 3600;
        DateTime::from_timestamp(oldest - 1, 0).is_some_and(|before| {
            *day <= zone.date(now) && (*day - zone.date(before)).num_days() >= 7
        })
    }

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

pub async fn rates(bus: &Bus, repo: Option<&str>, window: Window) -> Result<Vec<Rate>, StoreError> {
    rates_where(bus, window, |name| repo.is_none_or(|r| r == name)).await
}

pub async fn rates_where(
    bus: &Bus,
    window: Window,
    include: impl Fn(&str) -> bool,
) -> Result<Vec<Rate>, StoreError> {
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
    let mut archived = stream::iter((0..HOURS).map(|slot| async move {
        let Some(head) = bus.state_get(&key(slot, 0)).await? else {
            return Ok::<_, StoreError>(Samples::new());
        };
        let mut records = decode(&head.value)?;
        let Some(hour) = generation(&records) else {
            return Ok(records);
        };
        let start = hour.saturating_mul(3600);
        if !window.contains(start) && !window.contains(start.saturating_add(3599)) {
            return Ok(Samples::new());
        }
        let mut shard = 1;
        while let Some(entry) = bus.state_get(&key(hour, shard)).await? {
            records.extend(decode(&entry.value)?);
            shard += 1;
        }
        Ok::<_, StoreError>(records)
    }))
    .buffer_unordered(READ_WIDTH);
    while let Some(records) = archived.try_next().await? {
        for (id, sample) in records {
            samples.entry(id).or_insert(sample);
        }
    }
    let mut rates = aggregate(samples, window, include);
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
        let rows = aggregate(samples.clone(), Window::LastWeek(now), |repo| {
            repo == "demo"
        });
        assert_eq!(rows.len(), 4);
        for row in rows {
            assert_eq!(row.runs, 1);
            assert_eq!(row.flakes, u64::from(row.step == "unit"));
        }
        let daily = aggregate(
            samples,
            Window::ThroughDay(now.date_naive(), OwnerTimeZone::default()),
            |_| true,
        );
        assert_eq!(daily.len(), 6);
        assert_eq!(daily[0].runs, 2);
    }

    #[test]
    fn a_full_hour_rolls_over_and_a_rotated_hour_is_replaced() {
        let sample = Sample {
            ended: 3600,
            repo: "demo".into(),
            platform: Platform::Linux,
            steps: (0..100).map(|n| (format!("{n:040}"), false)).collect(),
            possible_gate: Some(false),
        };
        let full = (0..250)
            .map(|n| (format!("run{n}"), sample.clone()))
            .collect();
        assert!(append(full, "more", &sample).unwrap().is_none());
        let next = append(Samples::new(), "more", &sample).unwrap().unwrap();
        assert!(next.len() < hgl_ai_bus::MAX_VALUE_BYTES);
        assert_ne!(key(1, 0), key(1, 1));
        assert_eq!(key(1, 0), key(1 + HOURS, 0));
        assert_ne!(key(1, 1), key(1 + HOURS, 1));
        let newer = Sample {
            ended: (1 + HOURS) * 3600,
            ..sample
        };
        let rotated = append(decode(&next).unwrap(), "later", &newer)
            .unwrap()
            .unwrap();
        let records = decode(&rotated).unwrap();
        assert_eq!(records.len(), 1);
        assert!(records.contains_key("later"));
    }

    #[test]
    fn a_partial_first_day_is_outside_archive_coverage() {
        let now = parse_stamp("20261212T120000Z").unwrap();
        let through = |days| {
            Window::ThroughDay(
                now.date_naive() - chrono::Days::new(days),
                OwnerTimeZone::default(),
            )
        };
        assert!(through(1).covered(now));
        assert!(through(2).covered(now));
        assert!(!through(3).covered(now));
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
