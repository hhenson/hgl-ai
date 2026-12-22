use serde::Deserialize;
use std::time::Duration;
#[derive(Default, Debug, Clone, Deserialize)]
#[serde(default)]
pub struct Builder {
    pub concurrency: u32,
    pub step_pool_gib: Option<u32>,
    pub step_reserve_gib: Option<u32>,
    pub step_backfill_seconds: Option<u32>,
    pub step_peak_margin_percent: Option<u32>,
    /// The least jobs of a step whose recipe sets no `min_jobs`.
    pub step_min_jobs: Option<u32>,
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
