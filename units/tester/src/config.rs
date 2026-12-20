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
