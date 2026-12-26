//! Linux run lock shared by roles and bridge. Only the ID goes in the environment.
use super::proc::{Since, started};
use anyhow::{Context as _, Result};

fn boot() -> Result<String> {
    crate::way::boot_id().context("no boot id")
}

/// The newest observed start tick is a lower bound on the launch. Only
/// that tick needs a PID list: an older tick necessarily predates the run.
pub fn encode(run: &str) -> Result<String> {
    let mut since = Since {
        tick: 0,
        before: Default::default(),
    };
    for entry in std::fs::read_dir("/proc")? {
        let Some(pid) = entry?.file_name().to_str().and_then(|s| s.parse().ok()) else {
            continue;
        };
        let Some(tick) = started(pid) else { continue };
        if tick > since.tick {
            since.tick = tick;
            since.before.clear();
        }
        if tick == since.tick {
            since.before.insert(pid);
        }
    }
    let snapshot = serde_json::to_string(&(since.tick, since.before))?;
    Ok(format!("{run}:{}:{snapshot}", boot()?))
}

/// A previous boot has no surviving processes. Legacy locks contain just the ID.
pub fn decode(marker: &str) -> Result<(&str, Option<Since>)> {
    let Some((run, rest)) = marker.split_once(':') else {
        return Ok((marker, None)); // Legacy ID.
    };
    if let Some((session, snapshot)) = rest.split_once(':') {
        if session != boot()? {
            return Ok(("", None));
        }
        let (tick, before) = serde_json::from_str(snapshot)?;
        return Ok((run, Some(Since { tick, before })));
    }
    Ok((run, None))
}

/// Whether the process was already there before launch.
pub fn older(since: &Since, pid: i32, token: u64) -> bool {
    token < since.tick || (token == since.tick && since.before.contains(&pid))
}

#[test]
fn only_processes_already_seen_are_excluded_in_the_launch_tick() {
    let since = Since {
        tick: 42,
        before: [7].into(),
    };
    assert!(older(&since, 8, 41));
    assert!(older(&since, 7, 42));
    assert!(!older(&since, 8, 42));
    assert!(!older(&since, 7, 43));
}
