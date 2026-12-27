//! The bridge reads the plain ID in .run.lock. Keep the process snapshot
//! separately and only use it with the matching ID and boot.
use super::{boot, ties};
use anyhow::Result;
use hgl_ai_kit::adaptor::proc::{Since, started};
use std::{fs, path::Path};

pub(super) fn read(path: &Path, run: &str) -> Result<String> {
    match fs::read_to_string(path.with_extension("since")) {
        Ok(text) if text.split_once(':').is_some_and(|(id, _)| id == run) => Ok(text),
        Ok(_) => Ok(run.to_owned()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(run.to_owned()),
        Err(e) => Err(e.into()),
    }
}

pub(super) fn clear(path: &Path) -> Result<()> {
    for file in ["since", ties::FILE] {
        match fs::remove_file(path.with_extension(file)) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => return Err(e.into()),
            _ => {}
        }
    }
    Ok(())
}

/// The newest observed start tick is a lower bound on the launch. Only
/// that tick needs a PID list: an older tick necessarily predates the run.
pub(super) fn encode(run: &str) -> Result<String> {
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
pub(super) fn decode(marker: &str) -> Result<(&str, Option<Since>)> {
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
pub(super) fn older(since: &Since, pid: i32, token: u64) -> bool {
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

#[test]
fn a_snapshot_only_applies_to_the_same_run_and_boot() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("task.run.lock");
    let since = path.with_extension("since");
    assert_eq!(read(&path, "new").unwrap(), "new");
    fs::write(&since, "old:previous:[42,[7]]").unwrap();
    assert_eq!(read(&path, "new").unwrap(), "new");
    assert_eq!(decode(&read(&path, "old").unwrap()).unwrap().0, "");
    fs::write(&since, format!("new:{}:[42,[7]]", boot().unwrap())).unwrap();
    let record = read(&path, "new").unwrap();
    let (id, saved) = decode(&record).unwrap();
    assert_eq!(id, "new");
    assert!(older(&saved.unwrap(), 7, 42));
}
