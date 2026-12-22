use serde::{Deserialize, Serialize};
use std::path::PathBuf;
use std::time::Duration;
pub mod lan;
#[derive(Default, Debug, Clone, Deserialize)]
#[serde(default)]
pub struct Builder {
    pub concurrency: u32,
    pub step_pool_gib: Option<u32>,
    pub step_reserve_gib: Option<u32>,
    pub step_backfill_seconds: Option<u32>,
    pub step_peak_margin_percent: Option<u32>,
    /// Share of the running steps' summed growth held back, 0 to 100 (default 25).
    pub step_growth_percent: Option<u32>,
}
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
