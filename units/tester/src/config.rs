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
}
/// The figures that the running service follows. It reads them again from
/// `[tester]` of the host file before each use.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(default)]
pub struct Figures {
    /// How long the builder may take to answer one read of an artifact.
    pub artifact_wait_seconds: u32,
    /// How long a run that has ended waits for its last progress events.
    pub progress_wait_seconds: u32,
}
impl Default for Figures {
    fn default() -> Self {
        Self {
            artifact_wait_seconds: 300,
            progress_wait_seconds: 5,
        }
    }
}
impl Figures {
    pub fn check(&self) -> Result<(), String> {
        if !(1..=3600).contains(&self.artifact_wait_seconds) {
            return Err("artifact_wait_seconds is not 1 to 3600".into());
        }
        if self.progress_wait_seconds > 600 {
            return Err("progress_wait_seconds is not 0 to 600".into());
        }
        Ok(())
    }
}
impl std::fmt::Display for Figures {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let Self {
            artifact_wait_seconds: artifact,
            progress_wait_seconds: progress,
        } = self;
        write!(
            f,
            "artifact_wait_seconds={artifact} progress_wait_seconds={progress}"
        )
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
