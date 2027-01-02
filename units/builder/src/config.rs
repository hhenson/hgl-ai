use serde::{Deserialize, Serialize};
#[cfg(unix)]
use std::path::PathBuf;
use std::time::Duration;
pub mod lan;
/// `resources`: the figures of the step admission rules at the builder's start
/// (`driver::figures`). An absent one has its default, and a misspelt one is refused.
#[derive(Default, Debug, Clone, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Builder {
    /// Builds at a time. A restart applies a change.
    pub concurrency: u32,
    /// Live override. Without it, use at least one place even on a serial lane.
    pub slots: Option<u32>,
    pub step_pool_gib: Option<u32>,
    pub step_reserve_gib: Option<u32>,
    pub step_idle_min_percent: Option<u32>,
    pub step_idle_wait_seconds: Option<u32>,
    pub step_backfill_seconds: Option<u32>,
    pub step_count_percent: Option<u32>,
    pub step_small_mib: Option<u32>,
    pub step_small_total_mib: Option<u32>,
    pub step_growth_percent: Option<u32>,
    pub step_growth_largest_percent: Option<u32>,
    pub step_peak_margin_percent: Option<u32>,
    pub step_peak_margin_mib: Option<u32>,
    pub step_unmeasured_gib: Option<u32>,
    pub step_peak_runs: Option<u32>,
    pub step_peaks_kept: Option<u32>,
    // Accept old host files during rollout. Never publish or apply the retired floor.
    #[serde(rename = "step_min_jobs", skip_serializing)]
    pub _legacy_step_min_jobs: Option<u32>,
    pub step_jobs: Option<u32>,
    #[serde(skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub jobs_by_step: std::collections::BTreeMap<String, u32>,
    #[serde(rename = "step_sdk_jobs", skip_serializing)]
    pub _legacy_step_sdk_jobs: Option<u32>,
    pub step_max_parallel: Option<u32>,
    #[serde(rename = "step_cpu_sample_ms", skip_serializing)]
    pub _legacy_step_cpu_sample_ms: Option<u32>,
    #[serde(rename = "step_cpu_burst_ms", skip_serializing)]
    pub _legacy_step_cpu_burst_ms: Option<u32>,
    pub step_poll_ms: Option<u32>,
    pub step_artifacts_mib: Option<u32>,
    /// setting: 20 | no | rules: fallback for builder.step_artifacts_listed
    pub step_artifacts_listed: Option<u32>,
    pub resource_store_mib: Option<u32>,
    pub step_wait_report_gib: Option<u32>,
    #[serde(rename = "step_wait_report_cores", skip_serializing)]
    pub _legacy_step_wait_report_cores: Option<u32>,
    pub build_cpu_weight: Option<u32>,
    pub gate_cpu_weight: Option<u32>,
}
#[cfg(unix)]
pub fn expand(s: &str) -> std::io::Result<PathBuf> {
    match s.strip_prefix("~/") {
        Some(p) => Ok(crate::cache::service_home()?.join(p)),
        None => Ok(s.into()),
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
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CommitIdentity {
    pub name: String,
    pub email: String,
}

impl CommitIdentity {
    /// Per-command Git author and committer configuration for local commits.
    pub fn git_commit_config(&self) -> [String; 10] {
        [
            "-c".into(),
            format!("author.name={}", self.name),
            "-c".into(),
            format!("author.email={}", self.email),
            "-c".into(),
            format!("committer.name={}", self.name),
            "-c".into(),
            format!("committer.email={}", self.email),
            "-c".into(),
            "commit.gpgsign=false".into(),
        ]
    }
}
